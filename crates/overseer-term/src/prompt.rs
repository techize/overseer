//! Reading Claude Code's input box from a screen snapshot.
//!
//! Whether the box is empty, holds text the user typed, or cannot be found
//! (a permission or question dialog replaces it). The daemon's courier
//! reads it before typing a relay; the terminal view reads it before
//! passing on a key that would act on an empty prompt (#186). Pure and best
//! effort, tuned to Claude Code 2.1's prompt; anything it does not
//! understand reads as `NotFound`.
//!
//! It cannot detect: a placeholder drawn without the dim attribute (reads as
//! `Typed`), input that is only spaces or one character under the cursor
//! (reads as `Empty`), text hidden in vim normal mode or scrolled out of a
//! box taller than the screen, and a layout change in a future Claude Code
//! (reads as `NotFound`).

use crate::Snapshot;

const RULE: char = '\u{2500}';
const BORDER: char = '\u{2502}';

/// What the input box holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputBox {
    Empty,
    Typed,
    NotFound,
}

fn row_cells(snap: &Snapshot, row: usize) -> &[crate::Cell] {
    &snap.cells[row * snap.cols..(row + 1) * snap.cols]
}

/// A rule row: at least half the width is `─`, and the row starts or
/// ends with one, so a session name may sit at either end of it however
/// long it is (#102). Prose and table borders (`├──┤`) do not start
/// with a bare `─`.
fn is_rule(snap: &Snapshot, row: usize) -> bool {
    let cells = row_cells(snap, row);
    let rules = cells.iter().filter(|c| c.ch == RULE).count();
    let mut shown = cells.iter().map(|c| c.ch).filter(|c| !c.is_whitespace());
    let first = shown.next();
    let last = shown.next_back().or(first);
    rules * 2 >= snap.cols && (first == Some(RULE) || last == Some(RULE))
}

/// The column just after the prompt mark (`>` or `❯`, after blanks and an
/// optional `│`) on this row, if it starts with one.
fn after_prompt_mark(cells: &[crate::Cell]) -> Option<usize> {
    let mut i = 0;
    let skip_blanks = |i: &mut usize| {
        while *i < cells.len() && cells[*i].ch.is_whitespace() {
            *i += 1;
        }
    };
    skip_blanks(&mut i);
    if i < cells.len() && cells[i].ch == BORDER {
        i += 1;
        skip_blanks(&mut i);
    }
    match cells.get(i) {
        Some(c) if c.ch == '>' || c.ch == '\u{276F}' => Some(i + 1),
        _ => None,
    }
}

/// Classify Claude Code's input box on `snap`. The box is the rows after
/// a rule that start with the prompt mark, up to the next rule. Claude
/// Code may draw no rule under it (#102); the box then ends at the first
/// blank row.
pub fn input_box(snap: &Snapshot) -> InputBox {
    let mut rules = (0..snap.rows).rev().filter(|&r| is_rule(snap, r));
    let Some(last) = rules.next() else {
        return InputBox::NotFound;
    };
    let starts_box = |rule: usize| {
        let first = rule + 1;
        let start = (first < snap.rows)
            .then(|| after_prompt_mark(row_cells(snap, first)))
            .flatten()?;
        Some((first, start))
    };
    let blank = |row: usize| row_cells(snap, row).iter().all(|c| c.ch.is_whitespace());
    let (first, start, lower) = if let Some((first, start)) = starts_box(last) {
        let end = (first + 1..snap.rows)
            .find(|&r| blank(r))
            .unwrap_or(snap.rows);
        (first, start, end)
    } else {
        match rules.next().and_then(starts_box) {
            Some((first, start)) if first < last => (first, start, last),
            _ => return InputBox::NotFound,
        }
    };
    let in_box = || {
        (first..lower).flat_map(move |row| {
            let from = if row == first { start } else { 0 };
            (from..snap.cols).map(move |col| (row, col))
        })
    };
    let cell = |(row, col): (usize, usize)| &snap.cells[row * snap.cols + col];
    // The cursor's cell never counts as text: on an empty box Claude Code
    // can draw its cursor as an inverse, non-dim cell over the first
    // placeholder character. That is the terminal cursor's cell, or else
    // the box's only inverse cell; several inverse cells are text.
    let terminal_cursor = snap
        .cursor
        .visible
        .then_some((snap.cursor.row, snap.cursor.col));
    let mut inverse = in_box().filter(|&at| cell(at).inverse);
    let drawn_cursor = match (inverse.next(), inverse.next()) {
        (Some(only), None) => Some(only),
        _ => None,
    };
    let typed = in_box()
        .filter(|&at| Some(at) != terminal_cursor && Some(at) != drawn_cursor)
        .map(cell)
        .any(|c| !c.dim && !c.ch.is_whitespace() && c.ch != BORDER);
    if typed {
        InputBox::Typed
    } else {
        InputBox::Empty
    }
}
