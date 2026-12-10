# Run model: slots run a ticket, S0 answers, the board shows it all (draft)

Status: decisions agreed with the user on 10 December 2026. Not yet a full design. Step 1 has its own design (`2026-12-10-one-approval-design.md`). Steps 2 and 3 each get a design doc built from this one.

## Why

The user flits from slot to slot. They approve some things on the board and others inside a slot, and they relay context by hand. They want to keep the human in the loop without slowing the loop down.

That matches Anthropic's current guidance and Lauren Tan's practice. Fewer, typed stops. The human sits at the start, at the end and at one-way doors. One view by state. Repeated corrections become rules. The full analysis is in the session notes folder as `2026-12-10-working-model-analysis.md`.

Limit: never more than 6 working sessions (S1 to S6), plus S0.

## How a ticket runs

1. **Start.** The user picks an item on the board (Jira, bead or other) and hands it to a slot.
2. **Run.** The slot works the ticket through on its own. The user can look in and steer from a prompt box, but mostly moves on.
3. **Escalate to S0 first.** When the slot needs guidance, it asks S0, not the user.
4. **Outward actions come to the user.** Posting, notifying, merging and deploying go to the user as one approval each, on the board (step 1).

## Step 1: one approval for outward actions

See `2026-12-10-one-approval-design.md`. It is ready for the user's review.

## Step 2: S0 answers first

- **S0 answers "what next" and "which approach" straight away.** It uses the ticket, the sprint board, the other slots' work and 2ndBrain history.
- **When context is missing, S0 looks before it asks.** It checks Slack threads about the ticket, meeting notes and transcripts (Krisp, the 2ndBrain journal) and the ticket's comments.
  - Assumed: S0 has the same Slack and meeting MCPs as the user's own sessions on the work laptop. Verify this.
- **Every S0 answer goes in an S0 decisions log on the board.** Each line shows the slot, the question, the answer and the reason or source (for example "found in the #platform thread"). An **Overrule** button lets the user send a correction to the slot. The user said: answer straight away, with a log they can overrule.
- **What S0 can't settle becomes one item for the user.** It says what the slot needs, what S0 already checked, and what S0 would do by default. The user can reply with an answer, with a pointer ("it's in the 2pm call notes", "see the #platform thread"), or with "go with yours". S0 follows the pointer and answers the slot.
- **These always go to the user:** outward actions (step 1) and changes of scope.

## Step 3: the dashboard

What the user wants from a glance: which slot needs me next, whether anything is going wrong, and what is happening.

The user picked **layout A with layout B's detail panel**. The mockups were shown in the session on 10 December.

- **Top: a "Needs you" queue,** oldest first, with `n` for next. It holds approvals (with target and notify) and S0 escalations (with S0's default and a Reply box).
- **Then an "Off track" strip.** Examples: the same test failing repeatedly, or no progress for a long time. The thresholds are left to the design.
- **Then a grid of the six slots.** Each tile shows:
  - the slot
  - a state badge: working, needs you, off track, waiting on S0, review, idle
  - the ticket key and title
  - a progress bar (steps done of steps planned)
  - what it is doing now
  - S0's last decision for it
- **The S0 decisions log,** each line with Overrule.
- **Clicking a tile opens the detail panel:**
  - the ticket description
  - a summary of the comments
  - progress (done, now, next)
  - a live feed of tool calls, one line each
  - a steer box

Existing pieces to build on: the attention queue (#83), the conversation pane (#92), ticket detail, the re-entry card, the status round (#238) and the approval list.

## Order

1. One approval (designed).
2. S0 answers first.
3. The dashboard.

Steps 2 and 3 each need a full design with a builder check before planning.
