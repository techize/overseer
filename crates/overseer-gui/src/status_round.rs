//! The coordinator panel's status round: one line per slot after the user
//! asks every running slot for a status at once (#238).

use overseer_proto::{slot_name, CoordView, Report, ReportKind, SlotId, SlotInfo, SlotState};

/// One slot's line in the status section.
#[derive(Debug, Clone, PartialEq)]
pub struct StatusRow {
    pub slot: SlotId,
    pub text: String,
    /// Still due an answer, shown muted.
    pub waiting: bool,
}

/// The section's title (`Status, asked 14:05`) and one row for each slot
/// S1 to S6 that is not empty; `None` before the first round.
///
/// A running slot shows its newest report since the round, or `waiting...`
/// while its request is open. A paused or exited slot is not asked, so it
/// shows its last report and when it said it.
pub fn rows(
    view: &CoordView,
    slots: &[SlotInfo],
    clock: impl Fn(i64) -> String,
) -> Option<(String, Vec<StatusRow>)> {
    let round = view.status_round?;
    let rows = slots
        .iter()
        .filter(|s| s.id != 0 && s.state != SlotState::Empty)
        .map(|s| {
            let newest = view
                .reports_for(s.id)
                .find(|r| r.kind == ReportKind::Report);
            let answer = newest.filter(|r| r.at >= round);
            let asked = view.status_asked.iter().any(|(id, _)| *id == s.id);
            let (text, waiting) = match (answer, &s.state) {
                (Some(r), _) => (one_line(r), false),
                (None, SlotState::Running { .. }) if asked => ("waiting...".to_string(), true),
                (None, SlotState::Running { .. }) => ("no answer".to_string(), false),
                (None, _) => match newest {
                    Some(r) => (
                        format!("paused, last said {}: {}", clock(r.at), one_line(r)),
                        false,
                    ),
                    None => ("paused, no report yet".to_string(), false),
                },
            };
            StatusRow {
                slot: s.id,
                text: format!("{}  {text}", slot_name(s.id)),
                waiting,
            }
        })
        .collect();
    Some((format!("Status, asked {}", clock(round)), rows))
}

/// A report on one line: its lines joined by two spaces.
fn one_line(r: &Report) -> String {
    r.text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("  ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hhmm(t: i64) -> String {
        format!("{:02}:{:02}", t / 60, t % 60)
    }

    fn slot(id: SlotId, state: SlotState) -> SlotInfo {
        SlotInfo {
            id,
            label: String::new(),
            cwd: None,
            command: None,
            state,
            cols: 80,
            rows: 24,
            activity: None,
            session_note: None,
            held: false,
            usage: None,
        }
    }

    fn running(id: SlotId) -> SlotInfo {
        slot(id, SlotState::Running { pid: 1, since: 0 })
    }

    fn paused(id: SlotId) -> SlotInfo {
        slot(
            id,
            SlotState::Resumable {
                session_id: "s".into(),
                at: 0,
            },
        )
    }

    fn report(id: i64, slot: SlotId, at: i64, text: &str) -> Report {
        Report {
            id,
            at,
            slot,
            kind: ReportKind::Report,
            text: text.into(),
        }
    }

    fn view(round: Option<i64>, asked: &[SlotId], reports: Vec<Report>) -> CoordView {
        CoordView {
            summary: None,
            plans: Vec::new(),
            reports,
            status_asked: asked.iter().map(|&s| (s, round.unwrap_or(0))).collect(),
            status_round: round,
            approvals: Vec::new(),
            asks: Vec::new(),
            kickoffs: Vec::new(),
            slots: Vec::new(),
        }
    }

    fn texts(rows: &[StatusRow]) -> Vec<&str> {
        rows.iter().map(|r| r.text.as_str()).collect()
    }

    #[test]
    fn no_round_no_section() {
        assert_eq!(rows(&view(None, &[], vec![]), &[running(1)], hhmm), None);
    }

    #[test]
    fn rows_by_state() {
        let slots = [
            running(0),
            running(1),
            running(2),
            paused(3),
            slot(4, SlotState::Empty),
            paused(5),
        ];
        let v = view(
            Some(100),
            &[2],
            vec![
                report(1, 1, 120, "doing: a\nnext: b"),
                report(2, 3, 50, "b"),
                report(3, 0, 120, "s0 says"),
            ],
        );
        let (title, rows) = rows(&v, &slots, hhmm).unwrap();
        assert_eq!(title, "Status, asked 01:40");
        assert_eq!(
            texts(&rows),
            vec![
                "S1  doing: a  next: b",
                "S2  waiting...",
                "S3  paused, last said 00:50: b",
                "S5  paused, no report yet",
            ]
        );
        let waiting: Vec<bool> = rows.iter().map(|r| r.waiting).collect();
        assert_eq!(waiting, vec![false, true, false, false]);
    }

    #[test]
    fn old_report_is_not_an_answer() {
        let v = view(Some(100), &[1], vec![report(1, 1, 90, "old")]);
        let (_, rows) = rows(&v, &[running(1)], hhmm).unwrap();
        assert_eq!(texts(&rows), vec!["S1  waiting..."]);
    }

    #[test]
    fn the_newest_answer_wins() {
        let v = view(
            Some(100),
            &[],
            vec![report(1, 1, 110, "first"), report(2, 1, 130, "second")],
        );
        let (_, rows) = rows(&v, &[running(1)], hhmm).unwrap();
        assert_eq!(texts(&rows), vec!["S1  second"]);
    }

    #[test]
    fn stopped_mid_round_is_paused() {
        let stopped = slot(
            2,
            SlotState::Exited {
                code: Some(0),
                at: 110,
            },
        );
        let v = view(Some(100), &[], vec![report(1, 2, 40, "was testing")]);
        let (_, rows) = rows(&v, &[stopped], hhmm).unwrap();
        assert_eq!(
            texts(&rows),
            vec!["S2  paused, last said 00:40: was testing"]
        );
    }

    #[test]
    fn started_after_the_round_has_no_answer() {
        let v = view(Some(100), &[], vec![]);
        let (_, rows) = rows(&v, &[running(6)], hhmm).unwrap();
        assert_eq!(texts(&rows), vec!["S6  no answer"]);
    }
}
