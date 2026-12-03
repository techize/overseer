//! OSC 7501, Claude Code's program status protocol.
//!
//! Claude Code asks once at startup whether the terminal speaks it, with
//! `ESC ] 7501 ; ? ST`, and gives up for the whole session unless the reply
//! (an OSC 7501 whose data starts with `?`) comes within 2000 ms and before
//! the reply to its device attributes query. Once answered it writes its
//! state into the output as `ESC ] 7501 ; state=...:kind=...:msg=... ST`:
//! `idle`, `working`, `blocked` (with a kind: permission, question or auth),
//! `done`, `error` and `clear`.
//!
//! [`Scanner`] finds these sequences in a byte stream split anywhere. The
//! PTY's reader answers the probe with [`PROBE_REPLY`] before the output goes
//! anywhere else, so the reply always beats the attached terminal's answer to
//! the device attributes query. The daemon parses the states with [`parse`].

use base64::Engine;

/// The reply to `ESC ] 7501 ; ?`.
pub const PROBE_REPLY: &[u8] = b"\x1b]7501;?\x1b\\";

const ESC: u8 = 0x1b;
const BEL: u8 = 0x07;
const CAN: u8 = 0x18;
const SUB: u8 = 0x1a;
/// The OSC number and separator every sequence of ours starts with.
const PREFIX: &[u8] = b"7501;";
/// Longest OSC 7501 body kept; a longer one is dropped.
const MAX_BODY: usize = 2048;

/// One OSC 7501 sequence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Seen {
    /// The probe, `ESC ] 7501 ; ?`.
    Probe,
    /// A status report: the data after `7501;`.
    Status(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum State {
    #[default]
    Ground,
    Esc,
    Osc,
    OscEsc,
}

/// Finds OSC 7501 sequences in a stream that may be split anywhere,
/// including inside a sequence.
#[derive(Debug, Default)]
pub struct Scanner {
    state: State,
    body: Vec<u8>,
    /// The OSC under way is not ours or has grown too long.
    skip: bool,
}

impl Scanner {
    /// Feeds `bytes` and calls `seen` for each complete OSC 7501 sequence,
    /// in order.
    pub fn feed(&mut self, bytes: &[u8], mut seen: impl FnMut(Seen)) {
        for &b in bytes {
            self.step(b, &mut seen);
        }
    }

    fn step(&mut self, b: u8, seen: &mut impl FnMut(Seen)) {
        match self.state {
            State::Ground => {
                if b == ESC {
                    self.state = State::Esc;
                }
            }
            State::Esc => {
                self.state = match b {
                    b']' => {
                        self.body.clear();
                        self.skip = false;
                        State::Osc
                    }
                    ESC => State::Esc,
                    _ => State::Ground,
                };
            }
            State::Osc => match b {
                BEL => {
                    self.finish(seen);
                    self.state = State::Ground;
                }
                ESC => self.state = State::OscEsc,
                CAN | SUB => self.state = State::Ground,
                _ => self.push(b),
            },
            State::OscEsc => {
                // ESC ends the string whatever follows; ESC \ is the proper
                // terminator, anything else starts a new escape.
                self.finish(seen);
                self.state = State::Ground;
                if b != b'\\' {
                    self.state = State::Esc;
                    self.step(b, seen);
                }
            }
        }
    }

    fn push(&mut self, b: u8) {
        if self.skip {
            return;
        }
        let at = self.body.len();
        if (at < PREFIX.len() && PREFIX[at] != b) || at >= MAX_BODY {
            self.skip = true;
            self.body.clear();
            return;
        }
        self.body.push(b);
    }

    fn finish(&mut self, seen: &mut impl FnMut(Seen)) {
        if self.skip || self.body.len() < PREFIX.len() {
            return;
        }
        let data = &self.body[PREFIX.len()..];
        if data.first() == Some(&b'?') {
            seen(Seen::Probe);
        } else {
            seen(Seen::Status(String::from_utf8_lossy(data).into_owned()));
        }
        self.body.clear();
    }
}

/// A parsed status report.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Status {
    pub state: String,
    pub kind: Option<String>,
    pub progress: Option<u8>,
    pub title: Option<String>,
    pub msg: Option<String>,
    pub id: Option<String>,
}

/// Parses the data of a status report (`state=blocked:kind=permission:...`).
/// `title` and `msg` are base64; a value that does not decode is kept as it
/// is. `None` without a `state`.
pub fn parse(data: &str) -> Option<Status> {
    let mut s = Status::default();
    for field in data.split(':') {
        let Some((k, v)) = field.split_once('=') else {
            continue;
        };
        match k {
            "state" => s.state = v.to_string(),
            "kind" => s.kind = Some(v.to_string()),
            "progress" => s.progress = v.parse().ok(),
            "title" => s.title = Some(decode(v)),
            "msg" => s.msg = Some(decode(v)),
            "id" => s.id = Some(v.to_string()),
            _ => {}
        }
    }
    (!s.state.is_empty()).then_some(s)
}

fn decode(v: &str) -> String {
    base64::engine::general_purpose::STANDARD
        .decode(v)
        .ok()
        .and_then(|b| String::from_utf8(b).ok())
        .unwrap_or_else(|| v.to_string())
}

impl std::fmt::Display for Status {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "state={}", self.state)?;
        if let Some(k) = &self.kind {
            write!(f, " kind={k}")?;
        }
        if let Some(p) = self.progress {
            write!(f, " progress={p}")?;
        }
        if let Some(id) = &self.id {
            write!(f, " id={id}")?;
        }
        if let Some(t) = &self.title {
            write!(f, " title={t:?}")?;
        }
        if let Some(m) = &self.msg {
            write!(f, " msg={m:?}")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all(chunks: &[&[u8]]) -> Vec<Seen> {
        let mut s = Scanner::default();
        let mut out = Vec::new();
        for c in chunks {
            s.feed(c, |x| out.push(x));
        }
        out
    }

    #[test]
    fn the_probe_is_seen_with_either_terminator() {
        assert_eq!(all(&[b"\x1b]7501;?\x1b\\"]), [Seen::Probe]);
        assert_eq!(all(&[b"\x1b]7501;?\x07"]), [Seen::Probe]);
    }

    #[test]
    fn a_probe_split_anywhere_is_seen_once() {
        let probe = b"ab\x1b]7501;?\x1b\\\x1b[c";
        for cut in 0..probe.len() {
            let (a, b) = probe.split_at(cut);
            assert_eq!(all(&[a, b]), [Seen::Probe], "cut at {cut}");
        }
    }

    #[test]
    fn status_reports_come_out_in_order() {
        let out = all(&[b"x\x1b]7501;state=working\x07y\x1b]7501;state=idle\x1b\\"]);
        assert_eq!(
            out,
            [
                Seen::Status("state=working".into()),
                Seen::Status("state=idle".into())
            ]
        );
    }

    #[test]
    fn other_oscs_and_near_misses_are_ignored() {
        assert!(all(&[b"\x1b]0;title\x07\x1b]75011;?\x07\x1b]750;?\x07"]).is_empty());
        assert!(all(&[b"\x1b]7501\x07"]).is_empty());
        // Cancelled midway.
        assert!(all(&[b"\x1b]7501;?\x18"]).is_empty());
    }

    #[test]
    fn an_esc_that_is_not_st_ends_the_string_and_starts_a_sequence() {
        let out = all(&[b"\x1b]7501;state=done\x1b]7501;?\x07"]);
        assert_eq!(out, [Seen::Status("state=done".into()), Seen::Probe]);
    }

    #[test]
    fn an_overlong_body_is_dropped_and_the_next_one_is_seen() {
        let mut long = b"\x1b]7501;state=".to_vec();
        long.extend(std::iter::repeat_n(b'a', MAX_BODY + 10));
        long.extend(b"\x07\x1b]7501;?\x07");
        assert_eq!(all(&[&long]), [Seen::Probe]);
    }

    #[test]
    fn parse_reads_the_fields_and_decodes_text() {
        let msg = base64::engine::general_purpose::STANDARD.encode("Allow Bash?");
        let s = parse(&format!(
            "state=blocked:kind=permission:progress=40:msg={msg}"
        ))
        .unwrap();
        assert_eq!(s.state, "blocked");
        assert_eq!(s.kind.as_deref(), Some("permission"));
        assert_eq!(s.progress, Some(40));
        assert_eq!(s.msg.as_deref(), Some("Allow Bash?"));
        assert_eq!(
            s.to_string(),
            "state=blocked kind=permission progress=40 msg=\"Allow Bash?\""
        );
    }

    #[test]
    fn parse_keeps_text_that_is_not_base64_and_needs_a_state() {
        assert_eq!(
            parse("state=idle:msg=not*b64").unwrap().msg.as_deref(),
            Some("not*b64")
        );
        assert_eq!(parse("kind=auth"), None);
        assert_eq!(parse("state=clear:id=7").unwrap().id.as_deref(), Some("7"));
    }
}
