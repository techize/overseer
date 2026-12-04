//! Reading Claude Code's input box from a slot's screen.
//!
//! The courier must know, before typing a relay, whether the input box is
//! empty, holds text the user typed, or cannot be found. The box itself is
//! read by [`overseer_term::prompt`]; a relay waits on anything but `Empty`.

use overseer_term::{Snapshot, TermBridge, TermModes};

pub use overseer_term::prompt::{input_box, InputBox};

/// Replay output bytes into a fresh grid. Only right for a whole stream:
/// replaying a wrapped ring loses rows drawn before its oldest byte.
pub fn screen_of(snapshot_bytes: &[u8], cols: u16, rows: u16) -> (Snapshot, TermModes) {
    let mut bridge = TermBridge::new(cols as usize, rows as usize, 0);
    bridge.feed(snapshot_bytes);
    (bridge.snapshot(), bridge.modes())
}

fn row_cells(snap: &Snapshot, row: usize) -> &[overseer_term::Cell] {
    &snap.cells[row * snap.cols..(row + 1) * snap.cols]
}

/// Older Claude Code ends its working line with this.
const WORKING_HINT: &str = "esc to interrupt";

/// Whether `snap` shows Claude Code's working line anywhere, so a turn is
/// running even if no hook has said so yet. The line is a word ending in an
/// ellipsis and a running time, `✻ Churning… (4s · ↓ 323 tokens)`; a
/// finished turn reads `✻ Brewed for 6s · done`, with no ellipsis.
pub fn shows_working(snap: &Snapshot) -> bool {
    (0..snap.rows).any(|row| {
        let line: String = row_cells(snap, row).iter().map(|c| c.ch).collect();
        line.contains(WORKING_HINT)
            || line.match_indices("\u{2026} (").any(|(at, m)| {
                line[at + m.len()..]
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_digit())
            })
    })
}

/// The screen as text, trailing blanks and blank rows dropped, then what
/// the courier reads from it: for a bug report.
pub fn describe(snap: &Snapshot) -> String {
    let rows: Vec<String> = (0..snap.rows)
        .map(|row| {
            let line: String = row_cells(snap, row).iter().map(|c| c.ch).collect();
            line.trim_end().to_string()
        })
        .collect();
    let used = rows
        .iter()
        .rposition(|r| !r.is_empty())
        .map_or(0, |i| i + 1);
    let mut out = rows[..used].join("\n");
    let input = match input_box(snap) {
        InputBox::Empty => "empty",
        InputBox::Typed => "typed",
        InputBox::NotFound => "not found",
    };
    let working = if shows_working(snap) {
        "shown"
    } else {
        "not shown"
    };
    let cursor = if snap.cursor.visible { "" } else { ", hidden" };
    out.push_str(&format!(
        "\n-- {}x{}, input box: {input}, working line: {working}, cursor at row {} col {}{cursor}",
        snap.cols, snap.rows, snap.cursor.row, snap.cursor.col
    ));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const COLS: u16 = 60;
    const ROWS: u16 = 12;

    fn rule(cols: usize) -> String {
        "\u{2500}".repeat(cols)
    }

    /// Output lines joined the way a PTY sends them, from a cleared screen.
    fn draw(lines: &[String]) -> Vec<u8> {
        let mut s = String::from("\x1b[2J\x1b[H");
        s.push_str(&lines.join("\r\n"));
        s.into_bytes()
    }

    fn box_with(input_lines: &[&str], cols: usize) -> Vec<u8> {
        let mut lines = vec!["Working on DEMO-12 in demo-api".to_string(), String::new()];
        lines.push(rule(cols));
        lines.extend(input_lines.iter().map(|l| l.to_string()));
        lines.push(rule(cols));
        lines.push("  ? for shortcuts".to_string());
        draw(&lines)
    }

    fn classify(bytes: &[u8], cols: u16) -> InputBox {
        let (snap, _) = screen_of(bytes, cols, ROWS);
        input_box(&snap)
    }

    #[test]
    fn describe_gives_the_text_and_what_the_courier_reads() {
        let bytes = box_with(&["\u{276F} DEMO-12 next"], COLS as usize);
        let (snap, _) = screen_of(&bytes, COLS, ROWS);
        let text = describe(&snap);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "Working on DEMO-12 in demo-api");
        assert_eq!(lines[1], "");
        assert_eq!(lines[3], "\u{276F} DEMO-12 next");
        assert_eq!(lines[5], "  ? for shortcuts");
        assert!(
            lines[6].starts_with(
                "-- 60x12, input box: typed, working line: not shown, cursor at row 5"
            ),
            "{text}"
        );
        assert_eq!(lines.len(), 7, "blank rows are dropped: {text}");
    }

    #[test]
    fn empty_box_with_dim_placeholder_is_empty() {
        let bytes = box_with(
            &["\u{276F} \x1b[2mTry \"fix the failing test\"\x1b[0m"],
            COLS as usize,
        );
        assert_eq!(classify(&bytes, COLS), InputBox::Empty);
    }

    #[test]
    fn empty_box_with_an_inverse_cursor_over_the_placeholder_is_empty() {
        let bytes = box_with(
            &["\u{276F} \x1b[7mT\x1b[0m\x1b[2mry \"fix the failing test\"\x1b[0m"],
            COLS as usize,
        );
        assert_eq!(classify(&bytes, COLS), InputBox::Empty);
    }

    #[test]
    fn typed_text_with_an_inverse_cursor_is_typed() {
        // After the text, on a blank cell.
        let bytes = box_with(&["\u{276F} run the tests\x1b[7m \x1b[0m"], COLS as usize);
        assert_eq!(classify(&bytes, COLS), InputBox::Typed);
        // Moved back over a character of the draft.
        let bytes = box_with(&["\u{276F} run the \x1b[7mt\x1b[0mests"], COLS as usize);
        assert_eq!(classify(&bytes, COLS), InputBox::Typed);
    }

    #[test]
    fn the_terminal_cursor_cell_is_not_text() {
        // The cursor is put back over a non-dim first placeholder letter.
        let mut bytes = box_with(&["\u{276F} T\x1b[2mry something\x1b[0m"], COLS as usize);
        bytes.extend_from_slice(b"\x1b[4;3H");
        assert_eq!(classify(&bytes, COLS), InputBox::Empty);
    }

    #[test]
    fn several_inverse_cells_are_text() {
        let bytes = box_with(&["\u{276F} \x1b[7mab\x1b[0m"], COLS as usize);
        assert_eq!(classify(&bytes, COLS), InputBox::Typed);
    }

    #[test]
    fn typed_text_is_typed() {
        let bytes = box_with(&["> run the demo-api tests"], COLS as usize);
        assert_eq!(classify(&bytes, COLS), InputBox::Typed);
    }

    #[test]
    fn second_line_text_is_typed() {
        let bytes = box_with(&["\u{276F}", "  second line of a draft"], COLS as usize);
        assert_eq!(classify(&bytes, COLS), InputBox::Typed);
    }

    #[test]
    fn bordered_empty_box_is_empty() {
        let bytes = box_with(
            &["\u{2502} > \x1b[2mhint\x1b[0m                    \u{2502}"],
            COLS as usize,
        );
        assert_eq!(classify(&bytes, COLS), InputBox::Empty);
    }

    #[test]
    fn claude_2_1_259_layout_is_found() {
        // As a live 80x24 slot draws it: a session name in the top rule, a
        // no-break space after the mark, then vim mode and a status line.
        let cols = 80;
        let titled = format!("{} DEMO-12 api check \u{2500}", rule(cols - 20));
        let mut lines = vec![
            "\u{273B} Churned for 2s \u{00B7} done 4:23 PM".to_string(),
            String::new(),
        ];
        lines.push(titled);
        lines.push("\u{276F}\u{00A0}\x1b[2mTry \"edit <filepath> to...\"\x1b[0m".to_string());
        lines.push(rule(cols));
        lines.push("  -- INSERT -- \u{23F5}\u{23F5} auto mode on (shift+tab to cycle)".to_string());
        lines.push("  Ctx: 0K/200K (0%) \u{2591}\u{2591}\u{2591} | Sun 15 Nov 16:20".to_string());
        assert_eq!(classify(&draw(&lines), cols as u16), InputBox::Empty);
        lines[3] = "\u{276F}\u{00A0}run the demo-api tests".to_string();
        assert_eq!(classify(&draw(&lines), cols as u16), InputBox::Typed);
    }

    #[test]
    fn a_long_session_name_in_the_top_rule_is_found() {
        // #102: a 180-column slot with a long name; the name leaves less
        // than four fifths of the row as rule.
        let cols = 180;
        let name = " S2 DEMO-12364 demo-api check, split the logs and three fixes ";
        let titled = format!("{}{name}", rule(cols - name.chars().count()));
        let mut lines = vec![
            "\u{273B} Brewed for 1m 41s \u{00B7} done 2:50 PM".to_string(),
            String::new(),
        ];
        lines.push(titled);
        lines.push("\u{276F}\u{00A0}".to_string());
        lines.push(rule(cols));
        lines.push("  -- INSERT -- \u{23F5}\u{23F5} auto mode on (shift+tab to cycle)".to_string());
        assert_eq!(classify(&draw(&lines), cols as u16), InputBox::Empty);
        lines[3] = "\u{276F}\u{00A0}run the demo-api tests".to_string();
        assert_eq!(classify(&draw(&lines), cols as u16), InputBox::Typed);
    }

    #[test]
    fn a_box_with_no_rule_below_is_found() {
        // #102: with background shells running, the box has a titled rule
        // above the prompt and none below; a blank row, then the status.
        let cols = 180;
        let name = " S3 DEMO-12364 demo-api check, split + 3 fixes";
        let titled = format!("{}{name}", rule(cols - name.chars().count()));
        let mut lines = vec![
            "\u{276F} yes to close".to_string(),
            String::new(),
            "  \u{23BF}  Interrupted \u{00B7} What should Claude do instead?".to_string(),
            String::new(),
        ];
        lines.push(titled);
        lines.push("\u{276F} ".to_string());
        lines.push(String::new());
        lines.push("  Ctx: 149K/1000K (14%) | Wed 25 Nov 15:02 | +131/-10".to_string());
        lines.push(
            "  \u{23F5}\u{23F5} auto mode on \u{00B7} 2 shells \u{00B7} \u{2193} to manage"
                .to_string(),
        );
        assert_eq!(classify(&draw(&lines), cols as u16), InputBox::Empty);
        lines[5] = "\u{276F} close as did not recur".to_string();
        assert_eq!(classify(&draw(&lines), cols as u16), InputBox::Typed);
        // A second line of input, before the blank row, is input too.
        lines[5] = "\u{276F} ".to_string();
        lines[6] = "  and the second line".to_string();
        lines.insert(7, String::new());
        assert_eq!(classify(&draw(&lines), cols as u16), InputBox::Typed);
    }

    #[test]
    fn a_dialog_under_a_titled_rule_is_not_found() {
        let cols = 120;
        let name = " S3 DEMO-12 demo-api";
        let mut lines = vec![format!("{}{name}", rule(cols - name.chars().count()))];
        lines.push("Bash command".to_string());
        lines.push("  kubectl apply -f demo-api.yaml".to_string());
        lines.push("\u{276F} 1. Yes".to_string());
        lines.push("  2. No".to_string());
        assert_eq!(classify(&draw(&lines), cols as u16), InputBox::NotFound);
    }

    #[test]
    fn the_working_line_shows_a_running_turn() {
        let mut lines = vec![
            "\u{273B} Pondering\u{2026} (3s \u{00B7} esc to interrupt)".to_string(),
            String::new(),
        ];
        lines.push(rule(COLS as usize));
        lines.push("\u{276F} ".to_string());
        lines.push(rule(COLS as usize));
        let (snap, _) = screen_of(&draw(&lines), COLS, ROWS);
        assert!(shows_working(&snap));
        // Claude Code 2.1.259 has no `esc to interrupt`.
        lines[0] = "\u{273B} Churning\u{2026} (4s \u{00B7} \u{2193} 323 tokens)".to_string();
        let (snap, _) = screen_of(&draw(&lines), COLS, ROWS);
        assert!(shows_working(&snap));
        // A finished turn, or an ellipsis in prose, is not working.
        lines[0] = "\u{273B} Brewed for 6s \u{00B7} done 9:21 AM".to_string();
        lines[1] = "Creating the file\u{2026} (then pushing)".to_string();
        let (snap, _) = screen_of(&draw(&lines), COLS, ROWS);
        assert!(!shows_working(&snap));
        let (snap, _) = screen_of(&box_with(&["\u{276F} "], COLS as usize), COLS, ROWS);
        assert!(!shows_working(&snap));
    }

    #[test]
    fn permission_dialog_is_not_found() {
        let bytes = draw(&[
            "Bash command".to_string(),
            "  kubectl apply -f demo-api.yaml".to_string(),
            String::new(),
            "Do you want to proceed?".to_string(),
            "\u{276F} 1. Yes".to_string(),
            "  2. Yes, and don't ask again".to_string(),
            "  3. No, and tell Claude what to do differently".to_string(),
        ]);
        assert_eq!(classify(&bytes, COLS), InputBox::NotFound);
    }

    #[test]
    fn no_rules_is_not_found() {
        let bytes = draw(&["> hello".to_string(), "  ? for shortcuts".to_string()]);
        assert_eq!(classify(&bytes, COLS), InputBox::NotFound);
    }

    #[test]
    fn rules_without_prompt_mark_is_not_found() {
        let bytes = box_with(&["just some text"], COLS as usize);
        assert_eq!(classify(&bytes, COLS), InputBox::NotFound);
    }

    #[test]
    fn narrow_terminal_still_found() {
        let bytes = box_with(&["\u{276F} \x1b[2mTry something\x1b[0m"], 40);
        assert_eq!(classify(&bytes, 40), InputBox::Empty);
        let bytes = box_with(&["\u{276F} hello there"], 40);
        assert_eq!(classify(&bytes, 40), InputBox::Typed);
    }

    #[test]
    fn replay_follows_bracketed_paste_mode() {
        let (_, modes) = screen_of(b"\x1b[?2004h", COLS, ROWS);
        assert!(modes.bracketed_paste);
        let (_, modes) = screen_of(b"hello", COLS, ROWS);
        assert!(!modes.bracketed_paste);
    }
}
