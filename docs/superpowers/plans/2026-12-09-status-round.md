# Status Round Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A Get status button in the S0 panel asks every running slot for a status at once and lists the answers in the panel.

**Architecture:** The daemon gets a user-only `RequestStatusAll` request that reuses `CoordService::request_status` per running slot, records who asked and when the round started, and exposes the round time in `CoordView`. The GUI derives one row per non-empty slot from `CoordView` and the slot states, in a pure function, and renders them under the summary.

**Tech Stack:** Rust, rusqlite ledger, serde proto, gpui GUI.

**Spec:** docs/superpowers/specs/2026-12-09-status-round-design.md

## Global Constraints

- Public repo: invented names only, no em dashes, no emojis in commits.
- A round the user started must not relay answers into S0; a request S0 made still does.
- Paused (resumable) and exited slots are never woken.
- Old proto peers must still parse: new fields carry `#[serde(default)]`.

## Review Focus

- A slot that answered before this round: its older report must not show as this round's answer (rows use reports at or after `status_round`).
- S0 asks a slot after the user's round asked it: the request becomes S0's, so the answer reaches S0.
- No slot running: the button reports "No slot is running" and records no round.
- A slot that stops mid-round: it shows as paused with its last report, not `waiting...`.
- Ledger files from version 19 migrate with existing status requests kept as S0's.

---

### Task 1: Daemon and proto

**Files:**
- Modify: `crates/overseer-proto/src/msg.rs` (Request, CoordView, its tests)
- Modify: `crates/overseer-daemon/src/ledger.rs` (V20, ask_status, answer_status, round time)
- Modify: `crates/overseer-daemon/src/coord/mod.rs` (request_status, report, request_status_all, view)
- Modify: `crates/overseer-daemon/src/server.rs` (dispatch, poke list)
- Modify: `crates/overseer/src/ctl.rs`, `crates/overseer-gui/src/*.rs` only where `CoordView` is built literally

**Interfaces:**
- Produces: `Request::RequestStatusAll` (no fields; the user only, like `DropRelays` with `from: None`).
- Produces: `CoordView.status_round: Option<i64>` with `#[serde(default)]`.
- Produces: `Ledger::ask_status(&self, slot, now, by_user: bool) -> Result<Option<i64>>`, `Ledger::answer_status(&self, slot) -> Result<Option<bool>>` (`Some(by_user)` when one was pending), `Ledger::set_status_round(&self, now)`, `Ledger::status_round(&self) -> Result<Option<i64>>`.
- Produces: `CoordService::request_status_all(&self, running: &[SlotId], locks, now) -> Response`.

- [ ] **Step 1: Write failing tests**
  - ledger: `status_requests_remember_who_asked`: `ask_status(3,100,true)`, `answer_status(3)` is `Some(true)`; `ask_status(4,100,false)`, `answer_status(4)` is `Some(false)`; `answer_status(5)` is `None`.
  - ledger: `status_round_round_trips`: `status_round()` is `None`, after `set_status_round(50)` it is `Some(50)`.
  - ledger: migration from 19 keeps a pending request as S0's (`by_user` 0).
  - coord: `asking_all_asks_each_running_slot`: running `[1,4]` returns text `Asked S1 and S4 for a status.`, `status_asked` holds 1 and 4, the view's `status_round` is `Some(now)`, and each slot has a pending relay starting `The user asks for a short status.`
  - coord: `asking_all_with_none_running` returns text `No slot is running.` and leaves `status_round` `None`.
  - coord: `answers_to_the_user_skip_s0`: after `request_status_all(&[2])`, `report(2, "x", true, ..)` relays nothing to S0; after `request_status(Some(0), 2, true, ..)`, the same report relays `S2 reports: x`.
- [ ] **Step 2: Run them and see them fail**: `CARGO_TARGET_DIR=~/overseer/target cargo test -p overseer-daemon -- status`
- [ ] **Step 3: Implement**
  - V20: `ALTER TABLE status_requests ADD COLUMN by_user INTEGER NOT NULL DEFAULT 0; CREATE TABLE IF NOT EXISTS status_round (id INTEGER PRIMARY KEY CHECK (id = 1), at INTEGER NOT NULL)`; `VERSION = 20`.
  - `request_status` gains `by_user: bool` (true for `from == None`); the relay text starts `The user asks` when by_user, else `S0 asks`. A repeat ask replaces `by_user` with the newest asker.
  - `report` relays to S0 only when `answer_status` gave `Some(false)`.
  - `request_status_all` asks each slot through `request_status(None, ..)`, lists the slots it asked (`S1`, `S1 and S4`, `S1, S2 and S4`), sets the round time when at least one was asked.
  - server: `RequestStatusAll` builds the running list from `manager.list()` for slots 1..=6, and joins the poke list.
- [ ] **Step 4: Run the daemon and proto tests**: `CARGO_TARGET_DIR=~/overseer/target cargo test -p overseer-daemon -p overseer-proto` passes.
- [ ] **Step 5: Commit** `Ask every running slot for a status at once`

### Task 2: GUI button and status section

**Files:**
- Create: `crates/overseer-gui/src/status_round.rs` (rows, tests)
- Modify: `crates/overseer-gui/src/lib.rs`, `board.rs` (render), `app.rs` (`ask_all_status`)
- Modify: `README.md` (one line on the button)

**Interfaces:**
- Consumes: `CoordView.status_round`, `CoordView.status_asked`, `CoordView::reports_for`, `SlotInfo.state`.
- Produces: `pub struct StatusRow { pub slot: SlotId, pub text: String, pub waiting: bool }` and `pub fn rows(view: &CoordView, slots: &[SlotInfo], clock: impl Fn(i64) -> String) -> Option<(String, Vec<StatusRow>)>`, the title being `Status, asked 14:05`; `None` when no round has run.

- [ ] **Step 1: Write failing tests** in `status_round.rs`:
  - `no_round_no_section`: `status_round: None` gives `None`.
  - `rows_by_state`: round at 100; S1 running with report at 120 `doing: a` gives `S1  doing: a`; S2 running, asked, no report since 100 gives `S2  waiting...` with `waiting: true`; S3 resumable with report at 50 `b` gives `S3  paused, last said 00:50: b`; S5 resumable with no report gives `S5  paused, no report yet`; empty S4 and S0 give no row.
  - `old_report_is_not_an_answer`: S1 running, report at 90 only, gives `waiting...`.
  - `stopped_mid_round_is_paused`: S2 exited after being asked, report at 40, gives `paused, last said ...`.
- [ ] **Step 2: Run and see them fail**: `CARGO_TARGET_DIR=~/overseer/target cargo test -p overseer-gui status_round`
- [ ] **Step 3: Implement** `rows` (multi-line reports join with `  `), `OverseerApp::ask_all_status` (clears status, sends `Request::RequestStatusAll`), and in the S0 panel a small **Get status** button in the panel style of the strip's Drop button, then the section: muted title, one truncated `text_xs` line per row, `waiting...` rows muted.
- [ ] **Step 4: Run the full check**: `CARGO_TARGET_DIR=~/overseer/target cargo clippy --all-targets -- -D warnings` and `cargo test` pass.
- [ ] **Step 5: Commit** `Show every slot's status in the S0 panel`
