# Status round: one click for every slot's status

## Why

The user wants a quick overview of where every slot is, without opening or
asking each slot in turn.

## Goals

- A **Get status** button in the coordinator (S0) panel asks every running
  slot (S1 to S6) for a short status in one go.
- The panel shows one line per slot, filling in as answers arrive, in each
  slot's own words.

## Non-goals

- S0 does not write a digest of the answers. The summary box stays S0's own.
- Paused (resumable) or exited slots are not woken up to answer.
- No new `ctl` command.

## Anti-goals

- Spending S0's turns: a round the user started must not type each answer
  into S0.
- A list that looks finished while answers are still due.

## Approaches

1. **Slots answer directly (picked by the user).** The daemon asks each
   running slot with the existing status request; the answers are progress
   reports, and the panel lists them. Quick, works when S0 is busy or not
   running, and shows the slots' own words.
2. **S0 writes a digest.** The button tells S0 to ask everyone and rewrite
   the summary. One paragraph, but slower, depends on S0 being free, and can
   blur what a slot said.
3. **Both.** The daemon asks, then S0 summarises once all have answered. More
   moving parts for little gain over 1.

## What exists today

- `request_status` (coordinator or user) records a pending request in
  `status_requests` and relays "S0 asks for a short status..." to the slot.
- The slot answers with `report_progress`, which saves a report, clears the
  request, and relays "Sn reports: ..." to S0 when S0 is live.
- `CoordView` carries `status_asked` and the reports.

## Design

- **Daemon.** A new request, `RequestStatusAll`, from the user only. For each
  slot S1 to S6 with a running session it asks as `request_status` does. It
  records the round's start time and returns how many slots it asked.
  `CoordView` gains `status_round: Option<i64>`.
- **Who asked.** A status request remembers whether the user or S0 asked. The
  answer is relayed to S0 only when S0 asked.
- **Panel.** The S0 panel gets a **Get status** button and, once a round has
  run, a "Status, asked 14:05" section. It has one row for each slot that
  isn't empty:
  - **Answered:** its newest report since the round started.
  - **Running, no answer yet:** `waiting...`.
  - **Paused or exited:** `paused`, with its last report and the report's
    time (`paused, last said 11:20: ...`), or `no report yet`.
  - The section stays until the next round. Clicking the button again starts
    a new round.

## Left to the builder

- Where the button and section sit in the panel, and their styling, following
  the panel's existing look.
- Where the round time is stored in the ledger.
