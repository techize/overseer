# S0 answers first, and the ticket kickoff

Status: design for step 2 of the run model (`2026-12-10-run-model-design.md`). Builds on step 1, one approval for outward actions (`2026-12-10-one-approval-design.md`, #242), which is merged.

## Why

When a slot needs guidance today, it stops and waits for the user. The question sits in the slot's terminal, or in a `report_progress` line that the attention queue turns into a "needs you" item after two minutes. The user then reads the slot, finds the context (a Slack thread, a meeting note, the ticket's comments) and types the answer in by hand. Most of these questions are "what next" or "which approach", and S0 could answer them from the ticket, the board, the other slots and the notes folder.

Picking up a ticket has the same cost. Today a dropped ticket gets a worktree, a branch and a short brief (`roles/start.md`): read the ticket, say what you plan, check it against the acceptance criteria. Ownership in Jira, outside context, the done checks, the outward actions and the shared targets are all left to the slot, or to the user when the slot asks.

The user agreed on 10 December that:
- slots ask S0 first, and S0 answers straight away;
- every S0 answer goes in a decisions log on the board, with an Overrule button;
- what S0 can't settle becomes one item for the user: what the slot needs, what S0 checked, and what S0 would do by default;
- outward actions and scope changes always go to the user;
- every ticket goes through the same 10 kickoff steps before work on the fix starts.

This design covers both halves. The dashboard (step 3) is a separate design. Here we only define the data it will need, plus the smallest board UI that lets the user answer an escalation, read the log, overrule, and say go on a kickoff.

## Goals

- A slot with a question asks S0 with a typed tool, never the user directly. S0 answers it with a typed tool.
- Every S0 answer is a record: the slot, the ticket, the question, the answer and its source. It shows in a decisions log on the board, and the user can overrule any line.
- What S0 can't settle reaches the user once, as one item: need, what S0 checked, S0's default. The user answers with a reply, a pointer, or "go with yours".
- No slot waits forever on S0. An ask S0 doesn't answer in time goes to the user by itself.
- Scope changes and outward actions always reach the user. A scope ask can't be answered by S0, and an outward action still needs a board approval (#242).
- Every ticket a slot starts on runs the 10 kickoff steps. The slot reports which step it is on. The kickoff ends in one item on the board, and the In Progress move is one approval.
- The daemon keeps what the dashboard will need: the kickoff step per slot, open asks, the decisions log, and S0's last answer per slot.

## Non-goals

- The dashboard layout: the "Needs you" queue, the "Off track" strip, the slot grid and the detail panel (step 3).
- Commits stop asking (the next outward-action step).
- Turning repeated overrules into rules. The log keeps them so a later step can.
- S0 starting, stopping or assigning slots by any new route. Plans stay as they are.
- Changing `/prep-backlog` itself. It is the user's command. The slot runs it as it is, with the Overseer notes rules on top (see "Step 3" below).
- Stopping a slot that works around the tools on purpose. As in #242, the tools keep a cooperative slot on track; they are not a sandbox.

## Anti-goals

- **S0 silently changes scope.** S0 must not tell a slot to add work, drop an acceptance criterion, split the ticket or take on a neighbouring ticket. A `scope` ask can only be escalated. A scope change S0 makes anyway shows in the log, where the user can overrule it.
- **A slot waits forever on a dead or busy S0.** Every ask has a deadline. When S0 is not running, the ask goes to the user at once. When S0 exits with asks open, they all go to the user.
- **The user is asked twice.** One ask gives at most one user item. A pointer goes back to S0, and S0 then has to answer: it may not escalate the same ask again. Once the user answers, the item is gone and the slot gets the answer.
- **S0 becomes a bottleneck when six slots ask at once.** Each slot has at most one open ask. The courier already pastes every pending relay into S0 in one go when it is idle. S0 answers blocking asks first and hands long searches to background agents. The deadline catches what's left.
- **S0 answers off the record.** While a slot has an open ask, S0's `notify_session` to that slot is refused, with a note to use `answer_slot`. Answers can't bypass the log.
- **An S0 answer authorises an outward action.** Only a board approval creates a pass (#242), so whatever S0 says, the guard still denies an unapproved post.
- **Kickoff as ceremony.** Steps that don't apply (Jira steps for a bead, a split for a one-slot ticket) are marked skipped in one line, not acted out.

## What exists today

- **S0's role text** is `roles/coordinator.md` (plus `kickoff.md`, S0's first prompt, from `launch.rs` `kickoff_prompt`). S0 plans with `get_board`, `get_work_items`, `get_item_detail` and `propose_plan`. It may message slots with `notify_session` "only to answer a worker or pass on a message".
- **Worker role text** is `roles/worker.md`. A worker "may message S0 at any time with `notify_session`", with one message waiting at a time (`relay::may_send`). It answers status requests with `report_progress`, and asks for outward actions with `request_approval`.
- **Relays** (`relay/mod.rs`, `relay/courier.rs`) are queued in the ledger's `relays` table and typed into a session when it is idle, all pending ones in one paste. `delivered_at` records when.
- **`report_progress`** writes a `reports` row and answers a pending `request_status` (`coord/mod.rs`). Status rounds (#238) mark whether the user or S0 asked.
- **`request_approval`** (#224, #242) stores an `approvals` row with `target`, `notify` and up to 3 `commands`. `decide_approval` writes the text file, makes passes and relays the answer. `session_ended` drops a dead slot's approvals.
- **The attention queue** (`attention.rs`) derives `AttentionItem`s from daemon state. `AttentionKind` has a `#[serde(other)] Other`, so new kinds don't break older clients.
- **The board** in the GUI: the sprint board (`sprint_view.rs`), ticket detail, the approval list (`approval_view.rs`), the attention list (`attention_view.rs`), the plan view, the status round (`status_round.rs`) and the conversation pane (`conversation_pane.rs`), which answers a slot's open prompt.
- **Starting a user's slot on a ticket.** The user drops a ticket on a free slot. `PrepareStart` (`coord/start.rs`) picks the repo and a branch from `branch_slug`, then shows a confirm card (`start_card.rs`) with the brief from `roles/start.md`. `StartTicket` runs it as a one-slot plan through `run_slot`: assign the owner, create the worktree at `<worktree_root>/<repo>-<branch>` (default root `~/Repos/.worktrees`), and start the session with the brief. S0's plans go through the same `run_slot`, with `roles/assignment.md`. `ctl start` starts a bare slot with a prompt.
- **Ownership** (`work/ownership.rs`) refuses an item another slot owns. `ItemDetail` has the body, notes, dependencies, children and PRs, but no Jira assignee or issue links.
- **MCP tools** are listed in `crates/overseer/src/mcp.rs` (19 today, with a test that counts them).
- **The ledger** is at schema version 21 (V21 added approval `target`, `notify`, `commands` and the `passes` table).
- **`/prep-backlog`** is the user's command (`~/.claude/commands/prep-backlog.md`). It takes an optional ticket key, otherwise it picks the highest-priority To Do ticket itself. It pulls the notes folder, bootstraps the project folder and env beads, investigates, finds the root cause, drafts the fix locally with a draft PR description and runbook, commits and pushes the notes folder, prints a review block, and stops. It never pushes a work repo or opens a PR. The `backlog-prep` skill it calls is not on this machine.
- **S0's MCP servers.** Slots start with `--mcp-config` (Overseer's server) and no `--strict-mcp-config`, so the user's own MCP servers should load as well. Whether S0 on the work laptop actually has the Slack and Krisp tools is an assumption to verify.

## Approaches considered

- **A. Typed tools with daemon-held records (picked).** Slots get `ask_s0`. S0 gets `answer_slot` and `escalate_to_user`. The user answers with board requests. The daemon stores every ask with its state, relays the question and the answer, runs the deadline, and derives the log and the attention items from the same rows.
  - The log is complete by construction, because the answer only reaches the slot through the record.
  - Overrule, "go with yours" and pointers need a stable id, and the record is that id.
  - The deadline and the dead-S0 case need the daemon to know an ask is open. Text can't tell it that.
  - The cost is three new tools and a table. That's the same shape as `request_approval`, which has worked.
- **B. Plain `notify_session` text with a convention.** Slots write `ASK: ...`, S0 replies `DECISION: ... / SOURCE: ...`, and the daemon parses the relays. No new tools. Not picked:
  - A reply that misses the convention is an answer with no log line, which breaks the user's one hard rule for this step.
  - Matching an answer to its question is a guess when two asks are open.
  - Escalation fields (need, checked, default) parsed out of prose will drift.
- **C. A fresh headless S0 per question.** Each ask runs a short `claude -p` with S0's role and context, so six asks are answered in parallel. Not picked:
  - It loses S0's running picture of the board and of earlier answers, which is the reason to ask S0 at all.
  - It adds sessions beyond the 6 plus S0 limit.
  - It doubles the MCP and permission setup.
  - S0 can still get most of the parallelism inside A by handing searches to background agents.

## Design

### Asks: the record

New ledger table `asks` (schema version 22):

| Column | What |
|---|---|
| `id` | the ask number, shown as `ask #n` |
| `slot`, `item` | who asked, and the ticket or bead it is about (may be empty) |
| `kind` | `next`, `approach`, `context`, `ownership` or `scope` |
| `question` | the slot's text, up to 2000 characters |
| `blocking` | 1 when the slot can't go on without the answer |
| `at`, `relay`, `delivered_at` | when it was asked, the relay to S0, and when that relay was typed in |
| `state` | `open`, `answered`, `escalated`, `settled`, `withdrawn` |
| `answer`, `source`, `answered_at`, `answered_by` | the answer, where it came from, when, and `s0`, `user` or `default` |
| `need`, `checked`, `default_answer`, `escalated_at`, `escalated_why` | the user item's fields; `escalated_why` is `s0`, `scope`, `no_s0` or `timeout` |
| `reply_kind`, `reply` | the user's answer: `answer`, `pointer` or `go_with_yours` |
| `overruled_at`, `overrule` | the user's correction, if any |

`answered` means S0 answered and the slot has it. `settled` means the user answered (directly, or through S0 after a pointer). The decisions log is the `answered` and `settled` rows, newest first.

### Slot side: `ask_s0`

`ask_s0 { question, kind, blocking, item? }` replies `ask #n is with S0; the answer will be typed in here`.

- Refused while the slot has an open or escalated ask: "ask #m is still open; wait for it". So there is at most one ask per slot, at most six in all.
- Refused for S0 itself.
- When S0 is not running, the ask is escalated straight away, with `escalated_why = no_s0`. The checked line reads "S0 is not running" and the default is empty.
- Otherwise the daemon queues a relay to S0: `S3 asks (ask #7, DEMO-12, approach, blocking): <question>. Answer with answer_slot or escalate_to_user.`

`worker.md` gains these rules:
- Questions about what to do next, which approach, missing context or ownership go to S0 with `ask_s0`. Don't ask in the terminal, and don't use `notify_session` for them.
- A change of scope (adding or dropping work, changing acceptance criteria, splitting the ticket, taking on another ticket) is asked with `kind: scope`. S0 can't answer it; it goes to the user.
- With `blocking: false`, carry on with other work. Answers are typed in when you are idle.
- An answer from S0 never covers an outward action. Those still go through `request_approval`.
- `notify_session` to S0 stays for housekeeping only: asking it to resend, re-plan, or hand out new work.

### S0 side: `answer_slot` and `escalate_to_user`

`answer_slot { ask, answer, source }` answers one ask.
- `source` is one line, for example "ticket description", "#platform thread, 9 Dec", "2pm call notes", "S2 is on demo-api main" or "my judgement".
- The daemon relays `S0 answers ask #7: <answer> (source: <source>)` to the slot, marks the row `answered`, and adds a log line.
- Refused for `kind: scope`: "scope changes go to the user; use escalate_to_user".
- Refused for an ask already escalated by timeout. Instead, the answer is stored as the item's default if the item has none yet. The reply says so.

`escalate_to_user { ask, need, checked, default }` turns an ask into one user item.
- `need` is one line: what the slot needs.
- `checked` is up to 5 short lines: what S0 looked at and found.
- `default` is what S0 would do. It is required unless the kind is `scope` and S0 has no view.
- Refused if this ask was already escalated once. After a pointer, S0 must answer.
- The daemon tells the slot `ask #7 is with the user`, so the slot knows not to expect S0.

`coordinator.md` gains an "Answering slots" section:
1. Asks come first, before planning rounds. Answer blocking asks first, oldest first.
2. Answer from the ticket (`get_item_detail`), the board, the other slots' work and reports, and the notes folder history (journal, session notes, ticket folders).
3. When context is missing, look before you escalate: Slack threads and meeting notes that mention the ticket key, the Krisp transcripts, the journal, and the ticket's comments. Give each search to a background agent when it will take more than a minute, so the other asks don't wait.
4. Escalate only when the answer depends on something only the user knows, when the sources disagree, or when the kind is `scope`. Always give a default.
5. Never answer a slot with `notify_session` while it has an open ask (the daemon refuses it).
6. Never decide scope, and never approve or promise an outward action.

`notify_session` from S0 to a slot with an open ask is refused, with the message "S3 has ask #7 open; answer it with answer_slot". `request_status` is unaffected.

### The user side: escalations

An escalated ask is one board item (a new `AttentionKind::S0Ask`). It shows:
- the slot, the ticket key and the age;
- **Needs:** the `need` line;
- **S0 checked:** the `checked` lines;
- **S0's default:** the default, or "none".

It has three ways to answer (new request `AnswerAsk { id, reply }`):
- **Go with yours.** The default goes to the slot as `The user says go with S0's default for ask #7: <default>`. The row is `settled`, with `answered_by = default`. It is disabled when there is no default.
- **Reply** with an answer. The text goes to the slot as the answer. The row is `settled`, with `answered_by = user`. S0 gets a one-line FYI so its picture stays current.
- **Pointer** (a toggle on the reply box: "S0 should look here"). The text goes to S0 as `The user points to: <text>. Follow it and answer ask #7 with answer_slot.` The row goes back to `open` with a new deadline, and `escalate_to_user` is now refused for it.

The item leaves the board as soon as one answer is in. A second click finds nothing waiting, as with approvals.

### Deadlines

- A blocking ask that is still open 10 minutes after its relay was delivered to S0, or 20 minutes after it was asked (whichever comes first), is escalated with `escalated_why = timeout`. The checked line reads "S0 did not answer in time". The second limit covers an S0 that stays busy, so the relay is never delivered.
- A non-blocking ask gets twice those limits.
- When S0's session ends (`session_ended(0)`), every open ask is escalated with `no_s0`.
- When a slot's session ends, its open and escalated asks are `withdrawn` and leave the board, the same as its approvals.
- A pointer restarts the clock. A timeout after a pointer escalates again: the user is told that S0 didn't follow the pointer, and this is the one case where an ask reaches the user a second time.

The numbers are config keys (`s0_answer_secs`, `s0_ask_secs`), editable in Settings.

### Overrule

Every log line has **Overrule**. It opens a one-line box, and sends the new request `OverruleAsk { id, text }`:
- The slot gets `The user overrules S0's answer to ask #7: <text>`.
- S0 gets the same line, so it doesn't repeat the answer.
- The row keeps the original answer, and gains `overruled_at` and `overrule`.
- Overruling is allowed while the slot's session is alive. After that the button is disabled with "S3 has ended".

### The kickoff

The kickoff replaces today's start brief (`roles/start.md`) and the assignment brief (`roles/assignment.md`). Both now say: before any work on the fix, run the kickoff steps in order and report each one. The full step list goes in a new role file, `roles/kickoff_steps.md`, appended to both briefs, so the user can edit it like the other templates. (`roles/kickoff.md` stays S0's first prompt.)

**Progress.** `report_progress` gains an optional `step` (1 to 10) and `step_state` (`doing`, `done`, `skipped`, `blocked`). The daemon keeps the latest per slot in a new table `kickoffs`:
- slot and item
- current step, its state and since when
- the plan
- the done checks, as a JSON list
- the expected approvals, as a JSON list
- the targets, as a JSON list
- the proposed split, if any
- the In Progress approval id
- state: `running`, `waiting_go`, `go`, `steered` or `done`
- when it started and when the user decided

The existing `reports` row is written too, so the timeline is unchanged.

**The steps, and who does what:**

1. **Check ownership (slot).** Overseer already refuses an item another slot owns. The slot reads `get_item_detail`, which gains `assignee` and `links` (key, relation and status of each linked ticket) from the Jira fetch. If the assignee is someone other than the user, or a linked or duplicate ticket is in progress or owned by a slot, the slot asks S0 with `kind: ownership` and `blocking: true`. S0 answers when the facts settle it (for example "the duplicate DEMO-9 is closed"). It escalates when taking the ticket means taking it from a person.
2. **Gather outside context (S0).** When a kickoff starts, the daemon files a `context` ask on the slot's behalf (non-blocking, with the ticket key), so S0 starts searching while the slot does step 1. S0 answers with what it found and where: thread links, meeting dates, decisions. If it finds nothing, the answer says what it searched. The slot waits for it at the end of step 2 until the ask's deadline, then goes on and notes "no outside context". On a timeout this ask is withdrawn, not escalated: missing context alone is not worth a user item.
3. **Run `/prep-backlog <KEY>` (slot).** Always with the key, so it never picks a ticket itself. The brief tells the slot that Overseer's notes rules win over the command's own notes steps: no `git pull`, `commit` or `push` in the notes folder (the hook denies them anyway). Use `commit_2ndbrain` and `sync_2ndbrain`, and `append_journal` for the journal. Prep's draft fix goes in the slot's worktree (see "The worktree" below). Prep's review block becomes the plan for step 8. It does not stop the slot.
4. **Define done as checks (slot).** Turn each acceptance criterion into one check the slot runs itself, with the exact command (a test, a `kubectl get`, a curl to uat), what passing looks like, and the criterion it covers. A criterion with no check is listed as "checked by the user".
5. **List the outward actions (slot).** Each expected approval: what it is, the target, the notify line. For example "PR into main, demo-api, reviewers: team default" or "deploy note, #platform".
6. **Find the shared targets (slot).** List the repos, ArgoCD apps and environments it will write to. Check them with `list_targets`. Then `claim_target` the ones needed first, or join their queue now.
7. **Check scope (slot).** If the ticket is more than one slot's run, propose a split (sub-tickets or beads, each a line). A split is a scope change, so it is never done here. It goes on the kickoff item for the user. Creating a Jira sub-ticket is also an outward action.
8. **Kickoff item (slot, then user).** The slot calls the new tool `request_go` with the plan, the checks, the approvals, the targets and the split. With the same call it asks for the step 9 approval (`move_commands` and `move_comment`, checked exactly like `request_approval` commands). The daemon stores both, and the board shows one kickoff item (see below). The slot waits.
9. **Move to In Progress (user, one approval).** The three commands from step 8 run as one approval with passes (#242), for example:
   - `acli jira workitem assign --key DEMO-12 --assignee @me`
   - `acli jira workitem transition --key DEMO-12 --status "In Progress"`
   - `acli jira workitem comment create --key DEMO-12 --body-file {text_file}`

   The slot runs them after go. A bead has no step 9, and it is marked skipped.
10. **Set up the worktree (daemon, then slot).** On go, the daemon creates the feature branch named after the ticket in the slot's worktree (below). The slot checks that the draft fix is on it and starts the fix.

After step 10 the kickoff row is `done`, and the slot works until it needs S0 (`ask_s0`) or the user (`request_approval`, or an escalated ask).

**The worktree.** The agreed order puts the worktree last, but prep (step 3) drafts the fix on disk. Today's start already creates the worktree before the session starts. So:
- the daemon still creates it at start, at `<worktree_root>/<repo>-<branch>`, but **detached** at the remote's main branch, with no branch. Nothing in it can be pushed. Prep investigates and drafts there.
- on go, the daemon runs `git switch -c <branch>` in it, using the name `PrepareStart` already picked (`branch_slug`, for example `demo-12-fix-timeout`). The draft carries over.
- on steer, nothing is created. The slot reworks the plan and calls `request_go` again.

If the user wants the worktree to wait for go, see question 1.

**The kickoff item on the board** (new `AttentionKind::Kickoff`) shows:
- slot, ticket and age
- the plan (first lines, opens in full)
- the done checks
- the expected approvals
- the targets, with held or queued marked
- the proposed split, if any
- the In Progress approval, shown like an approval row: To, Notifies, the 3 commands, and the comment draft

Buttons:
- **Go.** Approves the In Progress approval, which makes its passes, and tells the slot to go. The daemon makes the branch.
- **Edit comment.** The same as Edit on an approval.
- **Steer.** A text box. The text goes to the slot, nothing is approved, and the kickoff goes back to `running` at step 8.
- **Go, keep in To Do.** Says go but skips the Jira move (the approval is skipped and makes no pass), for a ticket the user doesn't want moved yet.

A proposed split is shown, but Go never applies it. The slot carries it out as later approvals and `ask_s0` scope asks, each of which the user sees.

**Starts that skip the drop card.** `ctl start` with a bare prompt starts no kickoff (it has no ticket). A kickoff is cancelled when the slot's session ends or a new plan entry starts the slot afresh, so a resumed session has no kickoff row. A plan entry from S0 for a running slot relays the kickoff steps to it like any kickoff.

### Data for the dashboard (step 3)

`CoordView` gains:
- `asks`: every open and escalated ask, and today's answered, settled and overruled ones. Each has id, slot, item, kind, question, blocking, state, answer, source, `answered_by`, the escalation fields, reply and overrule, and times.
- `kickoffs`: one per slot with a kickoff. Each has item, step, step state and since, state, plan, checks, approvals, targets, split, the move approval id, and times.
- per slot, `last_decision`: the id of the newest answered or settled ask, for the tile's "S0's last decision" line.

The state badge's "waiting on S0" is derived: the slot has an open blocking ask. The progress bar's "steps done of steps planned" can use the kickoff step until done, then the done checks.

### Minimal board UI (this step)

- **Escalations and kickoff items** go in the approval list area of the board, oldest first, beside approvals. They're all "needs you", and step 3 moves them into the queue.
- **The decisions log** is a collapsible section under the approval list, closed by default with a count ("S0 decisions today: 9"). Each line shows the time, the slot, the ticket, the question (cut to one line), the answer, the source, and Overrule. Overruled lines show the correction under them.
- **The slot header** on the board shows the kickoff step while one is running, for example `S3 DEMO-12 · kickoff 3/10 prep`.
- No new pane. The conversation pane is unchanged, and still answers a slot's own permission and question prompts.

### Proto and MCP

- New requests:
  - `AskS0`
  - `AnswerSlot`
  - `EscalateToUser`
  - `RequestGo`
  - `AnswerAsk { id, reply }` (`reply` is `Answer(text)`, `Pointer(text)` or `GoWithYours`)
  - `OverruleAsk { id, text }`
  - `DecideKickoff { slot, decision }` (`decision` is `Go`, `GoKeepStage`, `Steer(text)` or `EditComment(text)`)
- `ReportProgress` gains `step` and `step_state` (both `serde(default)`).
- `ItemDetail` gains `assignee` and `links` (`serde(default)`).
- New `AttentionKind`s: `S0Ask` and `Kickoff`. Older clients read them as `Other` and leave them out.
- MCP tools: `ask_s0` and `request_go` for slots. `answer_slot`, `escalate_to_user` and `cancel_kickoff` for S0, refused from any other slot (`coordinator_only`). The tool-count test goes from 19 to 24.

## Failure cases

- **S0 is not running when a slot asks.** The ask goes to the user at once, with "S0 is not running".
- **S0 exits with asks open.** They are all escalated with `no_s0`. Kickoff context asks are withdrawn instead.
- **S0 is busy with a long planning round.** Relays wait while it works. The 20-minute limit from asking escalates a blocking ask anyway.
- **Six slots ask at once.** At most six asks are open. They arrive in S0 in one paste. S0 answers blocking ones first. Any left at the deadline reach the user, each once.
- **S0 answers late, after a timeout.** The answer becomes the item's default if it has none. The user can click "go with yours".
- **S0 answers a scope ask.** Refused. It has to escalate.
- **S0 tries `notify_session` to a slot with an open ask.** Refused, with a pointer to `answer_slot`.
- **The user answers twice (two windows).** The first answer settles the row. The second gets "ask #7 is not waiting".
- **The slot ends while its ask is with the user.** The ask is withdrawn and leaves the board.
- **The daemon restarts.** Asks and kickoffs are in the ledger. Deadlines are recomputed from the stored times. A relay that was queued and not delivered is still queued.
- **Prep fails or stops early.** The slot reports step 3 `blocked` and asks S0 with `kind: next`.
- **The kickoff's In Progress commands are refused** at `request_go` (not outward, or a bad `{text_file}`). `request_go` fails with the same reason `request_approval` gives, and nothing goes on the board.
- **`acli` fails on one of the three move commands after go.** As in #242, that pass is used. The slot asks again with `request_approval` for what didn't happen. The kickoff stays `go`.
- **The branch name was taken between drop and go.** The daemon picks the next free suffix with `unique_branch`, and tells the slot the name.
- **The Jira assignee or links can't be fetched.** `ItemDetail.error` says so. The slot treats step 1 as unknown and asks S0 with `kind: ownership`.

## Testing

- **Ledger:** V21 to V22 migration with old rows kept; ask state changes; deadline queries; the kickoff upsert.
- **Coord unit tests (the `rig()` pattern in `coord/mod.rs`):**
  - one open ask per slot
  - S0 not running escalates
  - a scope ask can't be answered
  - escalate once only, and a pointer reopens the ask and blocks a second escalation
  - go with yours needs a default
  - an overrule relays to the slot and to S0
  - `notify_session` to a slot with an open ask is refused
  - session end withdraws or escalates
  - a timeout escalates, and a late answer becomes the default
- **Kickoff:**
  - `request_go` checks the move commands as #242 does
  - Go makes passes and the branch
  - Go, keep in To Do makes no pass
  - Steer goes back to step 8
  - a bead skips step 9
- **Attention:** `S0Ask` and `Kickoff` items appear and clear. Older clients ignore the new kinds (serde `Other`).
- **MCP:** the tool list and the argument checks for the four new tools.
- **GUI, pure functions as in `approval_view.rs`:** escalation rows, log lines with overrule state, the kickoff card's lines, the slot header step text.
- No test runs the real `claude`, `acli`, Slack or Krisp.

## Builder checks

- **S0's Slack and Krisp access on the work laptop.** Start S0 under Overseer there and confirm the Slack search and Krisp meeting tools are listed. If they aren't, `coordinator.md`'s search step falls back to the journal and the ticket comments, and S0's context answers say Slack and meetings weren't searched.
- **`/prep-backlog` under a slot.** Run it on a test ticket in a slot on the work laptop. Confirm that:
  - it accepts the key;
  - its notes-folder commits are denied by the hook and done through `commit_2ndbrain` instead;
  - its draft lands in the detached worktree, not in the main checkout.

  The `backlog-prep` skill it calls was not available to read for this design.
- **Jira fields.** Confirm the Jira fetch in `work/jira_api.rs` can ask for `assignee` and `issuelinks` without a second call per ticket.
- **acli flags.** Confirm `acli jira workitem assign` accepts `@me` (or find the user's account id from the existing Jira email setting).

## Left to the builder

- The exact relay wording, and the tool descriptions.
- The deadline defaults (10 and 20 minutes are the starting point).
- How many log lines the board keeps (today's, or the last N).
- Where the log and kickoff cards sit, within the approval list area.
- The text of `roles/kickoff_steps.md`, following the steps above.
- Whether S0's FYI after a direct user reply is a relay or only a `get_board` field.
- How links count as "in flight" (stage In Progress or Review, or owned by a slot).

## Questions for the user

1. **When is the worktree made?** Prep drafts the fix on disk at step 3, before the agreed step 10. The design makes a detached worktree at start (nothing pushable) and creates the ticket branch in it on go. Is that acceptable, or must nothing be created in the repo until you say go? Then prep would have to draft into the ticket folder as a patch.
2. **One click for go and the In Progress move?** The design puts the step 9 approval on the kickoff card, so Go approves both, with "Go, keep in To Do" as the alternative. Or do you want them as two separate items?
3. **Is splitting into local beads a scope change?** The design treats every split as scope, so it goes to you. If local beads under the same ticket are fine without you, S0 could approve those, and only Jira sub-tickets and changes to acceptance criteria would come to you.
4. **What happens when S0 doesn't answer in time?** The design escalates a blocking ask to you after 10 minutes. Would you rather the slot carry on with its own stated best guess, logged like an S0 answer so you can overrule it, and only come to you if it can't?

## Builder check rulings

These answers to the builder check are design calls. They hold unless the user overrules them.

1. **Open asks:** the limit is one *blocking* ask per slot. The daemon files a `context` ask at kickoff that doesn't block the slot, and it doesn't count toward the limit.
2. **Existing ticket branch:** if the ticket's branch already exists, the worktree checks it out as it is and prep runs on it, so earlier work isn't hidden. Only a new ticket starts fresh from main. Nothing is pushed before Go in either case, because pushes are held back until approval.
3. **Kickoffs:** one kickoff per slot, keyed on the slot's first work item. Its branch name comes from that item's key. Other items in the same plan entry are listed on the kickoff card and move with it. The `kickoffs` row stores the key, branch, repo and path, so Go still works after a daemon restart.
4. **New plan entry for a running slot:** refused while that slot has an unfinished kickoff. S0 has to finish or cancel the kickoff first: S0 cancels with the `cancel_kickoff` tool, the user with Cancel kickoff on the kickoff card. Cancel withdraws the kickoff's pending In Progress move approval and any unused passes, and tells the slot to stop the kickoff steps. A kickoff is also cancelled on its own when the slot's session ends or a new plan entry starts the slot afresh.
5. **Asks and the relay limit:** asks are their own relay kind and don't count toward `notify_session`'s one-waiting-message limit. A slot can have one open ask and one housekeeping message at the same time.

## Answers to the questions for the user

The user took the recommended answer on all four (10 December 2026):

1. Prep drafts its fix in a worktree that can't push anything, before Go.
2. One Go on the kickoff card also approves the In Progress move: assign, transition and the "picked up" comment.
3. Only Jira-visible changes count as scope changes that need the user: sub-tickets and acceptance criteria. Splitting work into local beads doesn't.
4. If S0 doesn't answer within 10 minutes, the ask comes to the user.

## Idle-slot pickup (added 10 December 2026)

The user's main reason for opening a slot on the work laptop is to find out why it is idle and then steer it. A slot that ends its turn without asking anyone is not covered by `ask_s0`, so the daemon asks on the slot's behalf.

- **Trigger.** A worker slot (S1 to S6) ends its turn (the `Stop` hook) and stays idle for 60 seconds with no relay waiting to be typed in. "Waiting on someone" stops the trigger, which means any of these:
  - an open blocking ask
  - an approval or pass for the slot
  - a kickoff card waiting for Go
  - an open escalation
  - an `AskUserQuestion` or permission prompt showing
- **What S0 gets.** The daemon files an `idle` ask for the slot. It isn't blocking, and the daemon files it, so it doesn't count toward the one-blocking-ask limit. It carries:
  - the first 20 lines of the slot's last assistant message
  - the slot's last `report_progress`
  - its kickoff step
  - its work item
- **What S0 does.** S0 answers it like any ask. An `answer_slot` steers the slot, and the steer goes in the decisions log with Overrule. If S0 can't decide, it uses `escalate_to_user`, with the usual need / what S0 checked / S0's default.
- **Finished slots.** If the slot reports it is done (its PR is up, or its last progress starts with `done:`), S0 is still told. S0 then hands out the next work or leaves the slot idle on purpose. S0 records the "idle on purpose" choice with `answer_slot` and no text to send, so the slot isn't picked up again until it next does something.
- **Loop guard.** If one slot is picked up idle 3 times in 30 minutes with no new `report_progress` between pickups, the next pickup goes to the user as off track, not to S0.
- **Board.** Each slot shows a one-line idle reason, worked out by the daemon. Examples:
  - "waiting on S0 (idle pickup, 2m)"
  - "waiting on you: approval #7"
  - "asked a question"
  - "done, PR #44 up"
  - "ended turn: <first line of its last message>"

  This goes into the slot data that the dashboard step will use. Until then, it shows on the existing slot card.
- **Not for S0.** S0 itself is never picked up.
