# One Approval Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** An approval on the board is the only approval: a worker slot runs the approved outward command with no second prompt, and an outward command without an approval is refused.

**Architecture:** A new `outward` module in the daemon parses the `outward_actions` patterns and matches Bash segments and MCP tool calls. `request_approval` gains `target`, `notify` and `commands`; approving writes the final text to `<state dir>/approvals/<id>.txt` and, in the same transaction as the relay, creates one pass per command in a new ledger table. The `PreToolUse` guard arms a matching pass (or denies), the `PermissionRequest` hook answers `allow` for an armed pass, and `PostToolUse` / `PostToolUseFailure` / `PermissionDenied` use or free it. Launch writes the patterns into each worker's slot dir so the hook can fail closed without the daemon.

**Tech Stack:** Rust, rusqlite ledger, serde proto, Claude Code hooks, gpui GUI.

**Spec:** docs/superpowers/specs/2026-12-10-one-approval-design.md

## Global Constraints

- No em dashes anywhere: code, comments, role text, README, commit messages.
- Public repo: invented names only (`DEMO-12`, `demo-api`, `example.test`, `#team-demo`, `alex`, `sam`).
- Tests never run the real `claude`, `acli`, `bb` or `security` binaries and never reach the real daemon (daemon tests use `start_daemon_with(temp_socket(), ..)` and box stubs).
- Build and test with `CARGO_TARGET_DIR=~/overseer/target`.
- Each commit message ends with a `Refs #242` line, then `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.
- Merge gate: `scripts/local-ci.sh` (fmt, clippy `-D warnings`, tests). Run `cargo fmt --all` and `cargo clippy --all-targets -- -D warnings` before each commit.
- Old proto peers must still parse: every new field carries `#[serde(default)]`.
- The user's own Claude settings files are never written.
- Pass lifetime: 15 minutes (900 s) from the relay's delivery. Arm window: 60 s.
- Default `outward_actions`, verbatim: `Bash(acli jira workitem comment create*)`, `Bash(acli jira workitem transition*)`, `Bash(acli jira workitem create*)`, `Bash(bb pr create*)`, `Bash(bb pr merge*)`, `mcp__*slack*__slack_send_message*`.

## Review Focus

- `cd demo-api && bb pr create ...` where the approved command is `bb pr create ...`: the segment matches and the pass arms (test in Task 4).
- The state dir has a space (`Application Support`): `{text_file}` is filled with a single-quoted path, and the filled command still equals its segment text (test in Task 1).
- A Jira error after the command ran (Bash exits non-zero, Claude Code may send `PostToolUseFailure`, not `PostToolUse`): the pass is used, a second run is denied (test in Task 4).
- A slow daemon when `PostToolUse` arrives: today's 50 ms hook budget would lose the event and the pass would come back after 60 s; outward tools get the 1 s budget (test in Task 5).
- An approval whose relay was dropped (the slot's session ended before delivery) never gives a usable pass (test in Task 2).

---

### Task 1: Outward patterns, config key and matcher

**Files:**
- Create: `crates/overseer-daemon/src/outward.rs` (patterns, planned commands, slot file)
- Modify: `crates/overseer-daemon/src/lib.rs` (`pub mod outward;`)
- Modify: `crates/overseer-daemon/src/config.rs` (field, default, load, tests)
- Modify: `crates/overseer-daemon/src/settings.rs` (entry in `SESSIONS`)

**Interfaces:**
- Consumes: `crate::locks::targets::segments(command: &str, cwd: &Path) -> Vec<Segment>` (`Segment.text`).
- Produces:
  - `pub const DEFAULT_OUTWARD: [&str; 6]`, `pub const TEXT_FILE: &str = "{text_file}";`
  - `pub enum Pattern { Bash { prefix: String, exact: bool }, Tool { glob: String } }`, `Pattern::parse(s: &str) -> Option<Pattern>`
  - `#[derive(Debug, Clone, Default)] pub struct Outward { patterns: Vec<Pattern> }` with `Outward::new(list: &[String]) -> Outward` (unparsable entries skipped with a `tracing::warn!`), `is_empty(&self) -> bool`, `bash_hits(&self, command: &str, cwd: &Path) -> Vec<String>` (the trimmed `Segment.text` of each matching segment), `tool_matches(&self, tool: &str) -> bool`, `hook_matcher(&self) -> Option<String>` (regex alternation of the tool globs, `None` when there are none).
  - `#[derive(Debug, Clone, PartialEq)] pub enum Planned { Bash { command: String }, Tool { tool: String, input: serde_json::Value } }`, `parse_command(s: &str) -> Result<Planned, String>`, `Planned::fill(&self, path: &Path, text: &str) -> Planned`, `Planned::uses_text(&self) -> bool`.
  - `slot_file(state_dir: &Path, slot: SlotId) -> PathBuf` (`<state>/slots/S3/outward.json`), `write_slot_file(state_dir, slot, list: &[String]) -> io::Result<()>`, `read_slot_file(state_dir, slot) -> Outward` (missing or bad file gives an empty `Outward`).
  - `Config.outward_actions: Vec<String>`, defaulting to `DEFAULT_OUTWARD`.

Matching rules (builder's choice, made here): `Bash(x*)` and `Bash(x:*)` are a prefix match of the segment text on `x`; `Bash(x)` with no star is equality. A tool glob's `*` matches any run of characters and the glob must match the whole name. `parse_command`: a string whose first word starts with `mcp__` and whose rest parses as a JSON object is `Tool`; anything else is `Bash` (trimmed). `fill` replaces `{text_file}` in a Bash command with the path single-quoted for a POSIX shell (`'` becomes `'\''`), and in a `Tool` input replaces every string value equal to `{text_file}` with `text`. `hook_matcher` turns `mcp__*slack*__slack_send_message*` into `mcp__.*slack.*__slack_send_message.*`, escaping regex characters other than `*`.

- [ ] **Step 1: Write the failing tests** in `outward.rs`:
  - `defaults_match_the_writes_and_not_the_reads`: with `Outward::new(&DEFAULT_OUTWARD..)`, `bash_hits("acli jira workitem comment create --key DEMO-12 --body-file x", cwd)` has one hit; `acli jira workitem view DEMO-12`, `acli jira workitem search ...`, `bb pr list` have none.
  - `a_chained_command_hits_its_segment`: `bash_hits("cd demo-api && bb pr create --title t", cwd) == ["bb pr create --title t"]`.
  - `tool_globs_match_whole_names`: `tool_matches("mcp__claude_ai_slack__slack_send_message")` true; `mcp__claude_ai_slack__slack_read_channel` false; `Bash` false.
  - `hook_matcher_is_a_regex_of_the_tool_globs`: defaults give `Some("mcp__.*slack.*__slack_send_message.*")`; Bash-only list gives `None`.
  - `parse_command_tells_bash_from_a_tool`: `mcp__x__slack_send_message {"channel_id":"C1","message":"{text_file}"}` is `Tool`; `bb pr merge 12` is `Bash`; `mcp__x {bad` is `Bash`.
  - `fill_quotes_a_path_with_a_space`: `Bash { "acli jira workitem comment create --key DEMO-12 --body-file {text_file}" }.fill("/h/Application Support/Overseer/approvals/7.txt", "Fixed.")` gives `... --body-file '/h/Application Support/Overseer/approvals/7.txt'`, and `bash_hits` of that filled command returns exactly that command.
  - `fill_puts_the_text_into_a_tool_input`: the `message` value becomes `Fixed.`; `channel_id` is unchanged.
  - `slot_file_round_trips`: write then read in a temp dir gives the same matches; a missing file reads as empty.
  - config: `outward_actions_default_and_load` (default list equals `DEFAULT_OUTWARD`; a TOML list replaces it); settings: the existing every-key tests cover the new key once it is listed.
- [ ] **Step 2: Run and see them fail**: `CARGO_TARGET_DIR=~/overseer/target cargo test -p overseer-daemon outward`
- [ ] **Step 3: Implement** the module, the `Config` field (next to `workers_unattended`), and a `daemon_note("outward_actions", SESSIONS, SettingKind::List, ..)` with the note: "Commands and tools that send something out (a Jira comment, a PR, a Slack message). In worker slots they run only after you approve them on the board, and then without a second prompt. Uses Claude Code's rule syntax."
- [ ] **Step 4: Run** `CARGO_TARGET_DIR=~/overseer/target cargo test -p overseer-daemon outward config settings`: PASS.
- [ ] **Step 5: Commit** `Add the outward_actions setting and its matcher`

### Task 2: Proto fields and ledger v21 with passes

**Files:**
- Modify: `crates/overseer-proto/src/msg.rs` (`Approval`, `Request::RequestApproval`, round-trip tests)
- Modify: `crates/overseer-daemon/src/ledger.rs` (`V21_SCHEMA`, `VERSION = 21`, approval and pass functions, tests)
- Modify: `crates/overseer/src/ctl.rs`, `crates/overseer-gui/src/approval_view.rs` test helper, `crates/overseer-daemon/tests/server.rs` `ask_approval` (literals only)

**Interfaces:**
- Produces (proto): `Approval` gains `#[serde(default)] target: String`, `notify: String`, `commands: Vec<String>` (as the slot gave them, `{text_file}` unfilled). `Request::RequestApproval` gains the same three, `#[serde(default)]`.
- Produces (ledger):
  - `pub const PASS_SECS: i64 = 900; pub const ARMED_SECS: i64 = 60;`
  - `pub struct NewApproval<'a> { pub slot: SlotId, pub title: &'a str, pub kind: &'a str, pub draft: &'a str, pub target: &'a str, pub notify: &'a str, pub commands: &'a [String] }`; `add_approval(&self, a: &NewApproval, now: i64) -> Result<i64>` (replaces the 5-argument form).
  - `#[derive(Debug, Clone, PartialEq)] pub struct Pass { pub id: i64, pub approval: i64, pub slot: SlotId, pub tool: String, pub command: String, pub label: String }` (`tool` is `Bash` or the MCP tool name; `command` is the filled Bash text or the filled input as JSON; `label` is the approval's target, else its title).
  - `pub(crate) fn add_passes_on(conn: &Connection, approval: i64, slot: SlotId, relay: i64, passes: &[(String, String)]) -> Result<()>`
  - `usable_passes(&self, slot, tool: &str, now) -> Result<Vec<Pass>>`: unused, its relay delivered and `delivered_at + PASS_SECS > now`, and not armed or armed at or before `now - ARMED_SECS`.
  - `arm_pass(&self, id, tool_use_id: Option<&str>, now) -> Result<bool>` (a conditional `UPDATE`; false when someone armed or used it first).
  - `armed_passes(&self, slot, tool: &str, now) -> Result<Vec<Pass>>`: unused, armed after `now - ARMED_SECS`.
  - `use_pass(&self, slot, tool_use_id: &str, now) -> Result<Vec<Pass>>` (the passes it used), `disarm_pass(&self, slot, tool_use_id: &str) -> Result<usize>`.

Ruling: the 15 minutes are computed from the linked relay's `delivered_at` (join on `relays`), not stored as `expires_at`. That is null until delivery as the spec asks, needs no courier change, and also covers relays shown through `take_stale`.

V21: `ALTER TABLE approvals ADD COLUMN target TEXT NOT NULL DEFAULT ''; ALTER TABLE approvals ADD COLUMN notify TEXT NOT NULL DEFAULT ''; ALTER TABLE approvals ADD COLUMN commands TEXT NOT NULL DEFAULT '[]'; CREATE TABLE IF NOT EXISTS passes (id INTEGER PRIMARY KEY, approval INTEGER NOT NULL, slot INTEGER NOT NULL, tool TEXT NOT NULL, command TEXT NOT NULL, relay INTEGER NOT NULL, armed_at INTEGER, armed_tool_use TEXT, used_at INTEGER); CREATE INDEX IF NOT EXISTS passes_slot ON passes (slot, used_at)`. `commands` is a JSON array.

- [ ] **Step 1: Write the failing tests**
  - proto: the request round-trip list gains a `RequestApproval` with `target: "DEMO-12 comment"`, `notify: "watchers of DEMO-12"`, two commands; `{"type":"RequestApproval","slot":2,"title":"t","draft":"d"}` still parses with empty fields.
  - ledger `approvals_keep_target_notify_and_commands`: `pending_approvals()[0]` has the three fields back.
  - ledger `v21_gives_old_approvals_empty_fields`: a file at version 20 with one approval row opens at `VERSION`, the row has `target == ""`, `commands == []`.
  - ledger `a_pass_is_usable_only_after_delivery_and_for_15_minutes`: queue a relay (via `queue_kind_on` in a transaction), add a pass; `usable_passes(3, "Bash", 100)` is empty; mark the relay delivered at 100; usable at 100 and 999; empty at 1000; another slot sees none.
  - ledger `a_dropped_relay_never_gives_a_pass`: relay dropped, `usable_passes` empty at any time.
  - ledger `arming_uses_and_freeing`: `arm_pass(id, Some("t1"), 200)` true, a second `arm_pass` at 210 false, `usable_passes` at 210 empty, `armed_passes` at 210 has it; `disarm_pass(3, "t1")` frees it; arm again, `use_pass(3, "t1", 220)` returns it with its `label`; then `usable_passes` and `armed_passes` are empty at 230 and at 400.
  - ledger `an_armed_pass_with_no_answer_frees_after_60s`: armed at 200, usable again at 260.
- [ ] **Step 2: Run and see them fail**: `CARGO_TARGET_DIR=~/overseer/target cargo test -p overseer-daemon -p overseer-proto approval pass v21`
- [ ] **Step 3: Implement** the schema step (add `(21, V21_SCHEMA)` to `migrate`'s array and its length), the functions, and update every `Approval { .. }` literal and `add_approval` caller.
- [ ] **Step 4: Run** `CARGO_TARGET_DIR=~/overseer/target cargo test -p overseer-daemon -p overseer-proto`: PASS.
- [ ] **Step 5: Commit** `Store approval targets and one-use passes in the ledger`

### Task 3: request_approval fields, the text file and passes on approve

**Files:**
- Modify: `crates/overseer-daemon/src/coord/mod.rs` (`CoordService::new`, `request_approval`, `decide_approval`, `approval_relay`, `tell_as`, tests)
- Modify: `crates/overseer-daemon/src/server.rs` (construction, `RequestApproval` arm)
- Modify: `crates/overseer/src/mcp.rs` (`request_approval` schema and plan, its test)
- Test: `crates/overseer-daemon/tests/server.rs`

**Interfaces:**
- Consumes: `Outward`, `parse_command`, `Planned::fill`, `TEXT_FILE` (Task 1); `NewApproval`, `add_passes_on` (Task 2).
- Produces:
  - `CoordService::new(ledger, events, user, approvals_dir: PathBuf, outward: Outward) -> Arc<Self>`; server passes `state_dir.join("approvals")` and `Outward::new(&cfg.settings.outward_actions)`.
  - `pub struct ApprovalAsk { pub title: String, pub kind: String, pub draft: String, pub target: String, pub notify: String, pub commands: Vec<String> }`; `request_approval(&self, slot, ask: &ApprovalAsk, now) -> Response`.
  - `pub const MAX_COMMANDS: usize = 3;` `tell_as` returns `anyhow::Result<i64>` (the relay id).
  - `pub fn approval_relay(id, title, decision, filled: &[String], path: Option<&Path>) -> String`.
  - `CoordService::text_path(&self, id: i64) -> PathBuf` (`<approvals_dir>/<id>.txt`).

Validation (rulings): `target` and `notify` are trimmed, one line, at most 200 characters, `notify` may be empty. With `commands`: at most 3; each must be one segment (`segments()` gives exactly one) or a `Tool`; each must match `outward` (Bash through `bash_hits`, Tool through `tool_matches`); a non-empty draft needs at least one command using `{text_file}`; the draft may be empty (a merge has no text). Without `commands`, the draft is required as today. Refusals: `command N does not match any outward action`, `give at most 3 commands`, `command N runs more than one command; give each one on its own`, `the draft is not used: reference it in a command as {text_file}`.

On approve or edit with commands: write the final text (the edit when edited) to `text_path(id)` with the dir at 0700 and the file at 0600, then in one `locks.change` transaction queue the relay and `add_passes_on` with each command filled. A write or ledger failure reopens the approval, as today. Skip writes nothing and creates no pass. Approvals without commands keep today's relay text exactly.

Relay wording (builder's choice, made here), approve: `Approved: {title} (#{id}). The text is in {path}. Run exactly this, once:\n{cmd1}\n{cmd2}`; edit: `Approved with changes: {title} (#{id}). The edited text is in {path}. Run exactly this, once:\n...`. With no draft the `The text is in` sentence is left out.

- [ ] **Step 1: Write the failing tests**
  - coord `commands_must_be_outward_actions`: `bb pr list` refused with `command 1 does not match any outward action`; four commands refused; `cd x && bb pr create` refused as more than one command; a draft with no `{text_file}` command refused.
  - coord `an_ask_without_commands_works_as_today`: returns `approval #1 is on the board; wait for the answer`.
  - coord `approving_writes_the_text_and_makes_passes`: ask with `acli jira workitem comment create --key DEMO-12 --body-file {text_file}` and draft `Fixed.`; `decide_approval(1, Edit { "Fixed in demo-api." })`; the file holds `Fixed in demo-api.` with mode 0600; the pending relay names the path and the filled command; one pass exists for slot 3 (usable once its relay is marked delivered).
  - coord `skip_makes_no_pass_and_no_file`.
  - mcp: the tool schema lists `target`, `notify` and `commands` (array of strings, `maxItems` 3); `tool_plan` carries them into `Request::RequestApproval`; `target` and `notify` are required, `commands` optional.
  - server `approved_commands_come_back_filled`: through the socket, ask with a command and draft, approve, the stub reads a relay containing `Run exactly this, once:` and a quoted path ending `approvals/1.txt`.
- [ ] **Step 2: Run and see them fail**: `CARGO_TARGET_DIR=~/overseer/target cargo test -p overseer-daemon -p overseer approval`
- [ ] **Step 3: Implement** as above. The MCP descriptions: `target` "Where it goes, in one line: DEMO-12 comment, #team-demo, demo-api PR into main."; `notify` "Who is notified, in one line, or empty."; `commands` "Up to 3 exact commands you will run after approval, with {text_file} where the approved text goes. For an MCP tool: its name, a space, then the input JSON."
- [ ] **Step 4: Run** `CARGO_TARGET_DIR=~/overseer/target cargo test -p overseer-daemon -p overseer`: PASS.
- [ ] **Step 5: Commit** `Approve outward commands with a target, a notify line and a text file`

### Task 4: Pass checks in the daemon

**Files:**
- Modify: `crates/overseer-proto/src/msg.rs` (`Request::CheckTool`, `Request::AnswerPermission`, `Response::Permission`, `HookKind::PostToolUseFailure`)
- Modify: `crates/overseer-daemon/src/coord/mod.rs` (check, answer, hook)
- Modify: `crates/overseer-daemon/src/server.rs` (`CheckBash` frame, new arms, `Request::Hook` arm)
- Test: `crates/overseer-daemon/tests/server.rs`

**Interfaces:**
- Consumes: Task 1 matcher, Task 2 pass functions.
- Produces (proto):
  - `Request::CheckTool { slot: SlotId, tool: String, #[serde(default)] tool_use_id: Option<String>, input: serde_json::Value }`, answered with `Response::Verdict`.
  - `Request::AnswerPermission { slot: SlotId, tool: String, input: serde_json::Value, #[serde(default)] cwd: Option<PathBuf> }`, answered with `Response::Permission { allow: bool }`.
  - `HookKind::PostToolUseFailure`.
- Produces (coord):
  - `pub enum Call { Bash { command: String, cwd: PathBuf }, Tool { tool: String, input: serde_json::Value } }`
  - `pub enum OutwardVerdict { NotOutward, Armed, Deny(String) }`
  - `pub const NOT_APPROVED: &str = "This is an outward action. Put it on the board with request_approval (title, target, notify, commands, draft) and wait for the answer. Do not ask in the terminal.";`
  - `check_outward(&self, slot, call: &Call, tool_use_id: Option<&str>, now) -> OutwardVerdict`
  - `answer_permission(&self, slot, call: &Call, now) -> bool`
  - `pass_hook(&self, ev: &HookEvent, now)`

Rules: S0 is never checked (`NotOutward`), see Task 6. For Bash, every outward segment needs its own usable pass whose `command` equals it; all are armed or the call is denied (ruling: a call with two outward segments needs two approved commands). For a tool, the input equals `serde_json::from_str(&pass.command)` as a `Value`. `dangerouslyDisableSandbox` is never part of the compare (only `command` is read). `answer_permission` is true only when `armed_passes` holds a pass equal to the call. `pass_hook`: `PostToolUse` and `PostToolUseFailure` with a `tool_use_id` call `use_pass`, and each used pass adds a timeline line `Ran approved #{approval}: {label}` (`add_report(slot, ReportKind::State, ..)`) and announces; `PermissionDenied` calls `disarm_pass`. In the server's `CheckBash` frame the outward check runs first: a deny answers at once and goes through `note_guard_refusal`; `Armed` and `NotOutward` go on to the brain and lock checks.

- [ ] **Step 1: Write the failing tests**
  - coord `unapproved_outward_is_denied_and_reads_pass`: `check_outward(3, Bash "acli jira workitem comment create --key DEMO-12 --body-file x")` is `Deny(NOT_APPROVED)`; `acli jira workitem view DEMO-12` is `NotOutward`; S0 is `NotOutward`.
  - coord `an_approved_command_arms_once`: approve, mark the relay delivered, `check_outward` is `Armed`; `answer_permission` true; a second `check_outward` within 60 s is `Deny`; `pass_hook(PostToolUse, tool_use_id t1)` uses it; after that `check_outward` is `Deny` and the slot's reports end with `Ran approved #1: DEMO-12 comment`.
  - coord `a_chained_command_still_matches`: `cd demo-api && bb pr create --title t` arms the pass for `bb pr create --title t`.
  - coord `a_changed_command_is_denied`: `--key DEMO-13` instead of `DEMO-12` is `Deny`; `answer_permission` false.
  - coord `a_failed_run_still_uses_the_pass`: `pass_hook(PostToolUseFailure, t1)` uses it.
  - coord `a_denied_call_costs_nothing`: arm, `pass_hook(PermissionDenied, t1)`, `check_outward` arms again.
  - coord `the_pass_expires_15_minutes_after_delivery`: delivered at 100, `check_outward` at 1000 is `Deny`.
  - coord `a_slack_tool_matches_its_input_with_the_text`: command `mcp__demo_slack__slack_send_message {"channel_id":"C1","message":"{text_file}"}`, draft `Hi`; `CheckTool` with `{"message":"Hi","channel_id":"C1"}` arms; with `"message":"Hello"` denies.
  - server `approve_check_and_permission_through_the_socket`: start a stub slot, ask, approve, wait for the relay to be pasted, `CheckBash` returns `Verdict { deny: None, .. }`, `AnswerPermission` returns `Permission { allow: true }`, a `PostToolUse` hook with the same `tool_use_id`, then `CheckBash` returns a deny with `NOT_APPROVED`.
  - server `unapproved_and_skipped_are_denied`: no ask, `CheckBash` denies; ask then skip, `CheckBash` denies and `AnswerPermission` is `allow: false`.
  - proto round trips for the two requests and `Permission`.
- [ ] **Step 2: Run and see them fail**: `CARGO_TARGET_DIR=~/overseer/target cargo test -p overseer-daemon -p overseer-proto outward pass permission`
- [ ] **Step 3: Implement** as above; give `PostToolUseFailure` the same treatment as `PostToolUse` nowhere else (activity and claims ignore it).
- [ ] **Step 4: Run** `CARGO_TARGET_DIR=~/overseer/target cargo test -p overseer-daemon -p overseer-proto`: PASS.
- [ ] **Step 5: Commit** `Check outward actions against approval passes`

### Task 5: Hook changes

**Files:**
- Modify: `crates/overseer/src/hook.rs` (`kind`, `parse_pre_tool_use`, `outcome_json`, `pre_tool_use`, `run`, new PermissionRequest path, tests)

**Interfaces:**
- Consumes: `outward::read_slot_file`, `Outward::bash_hits`, `Outward::tool_matches` (Task 1); `Request::CheckTool`, `Request::AnswerPermission`, `Response::Permission`, `HookKind::PostToolUseFailure` (Task 4).
- Produces:
  - `pub const OUTWARD_UNCHECKED: &str = "Overseer's daemon did not answer, so this outward action could not be checked against your approvals and was not run. Retry in a moment. Do not ask in the terminal and do not work around this check.";`
  - `parse_pre_tool_use` returns `Request::CheckTool` for a tool named `mcp__*` other than `mcp__overseer__*`.
  - `pub fn is_outward(req: &Request, outward: &Outward) -> bool` (Bash through `bash_hits` with the request's cwd, `CheckTool` through `tool_matches`).
  - `outcome_json(outcome: &CheckOutcome, input: Option<&Value>, outward: bool) -> Option<String>`: `Down` denies with `DAEMON_DOWN`; `NoAnswer` denies with `OUTWARD_UNCHECKED` when outward, else `None`; a `Verdict` as today; any other answer (an older daemon's error for `CheckTool`) denies with `OUTWARD_UNCHECKED` when outward.
  - `pub fn permission_allow_json() -> String` giving `{"hookSpecificOutput":{"hookEventName":"PermissionRequest","decision":{"behavior":"allow"}}}`.
  - `pub fn permission_json(answer: &Response) -> Option<String>`: `Some(permission_allow_json())` only for `Permission { allow: true }`.
  - `fn deliver_within(ev: &HookEvent, outward: &Outward) -> Duration`: `CHECK_WITHIN` for `PostToolUse`, `PostToolUseFailure` and `PermissionDenied` of an outward call, else `DELIVER_WITHIN`.

Ruling: the allow JSON uses Claude Code's documented `hookSpecificOutput` wrapper around the spike's `{"decision":{"behavior":"allow"}}`. Before merging, the builder repeats the spec's manual spike once with the built binary in a scratch slot (an `ask` rule on `Bash(echo overseer-spike:*)`), never in a test. A missing `outward.json` (a slot started before this change) gives an empty `Outward`, so that slot behaves as today. For `PermissionRequest` the hook first asks `AnswerPermission` within `CHECK_WITHIN` when the call is outward and prints the allow JSON if given, then sends the observe-only `Hook` event as today; anything else prints nothing. Bash `PostToolUse` input for `deliver_within` is read from `tool_input.command` and `cwd` in stdin, not from the 80-char `detail`.

- [ ] **Step 1: Write the failing tests**
  - `kind_reads_post_tool_use_failure`: `parse_hook("PostToolUseFailure", "S2", ..)` has `event == HookKind::PostToolUseFailure` and its `tool_use_id`.
  - `pre_tool_use_checks_mcp_tools_but_not_overseers`: `mcp__demo_slack__slack_send_message` gives `CheckTool` with `tool_input` as `input`; `mcp__overseer__report_progress` gives `None`.
  - `outward_calls_fail_closed`: `outcome_json(&NoAnswer, None, true)` is `deny_json(OUTWARD_UNCHECKED)`; `outcome_json(&NoAnswer, None, false)` is `None`; `Down` denies with `DAEMON_DOWN` either way; `Answer(Error{..})` with `outward: true` denies.
  - `permission_allow_is_claude_codes_shape`: parsed JSON has `hookSpecificOutput.hookEventName == "PermissionRequest"` and `hookSpecificOutput.decision.behavior == "allow"`; `permission_json(&Permission { allow: false })` is `None`.
  - `is_outward_reads_the_slot_patterns`: with the defaults, `CheckBash` of `bb pr merge 4` is outward and `bb pr view 4` is not.
  - `outward_post_tool_use_waits_longer`: `deliver_within` is `CHECK_WITHIN` for an outward `PostToolUse`, `DELIVER_WITHIN` for `ls`.
- [ ] **Step 2: Run and see them fail**: `CARGO_TARGET_DIR=~/overseer/target cargo test -p overseer hook`
- [ ] **Step 3: Implement** as above; `pre_tool_use` reads the slot file with `paths::state_dir()` and the slot from `OVERSEER_SLOT`.
- [ ] **Step 4: Run** `CARGO_TARGET_DIR=~/overseer/target cargo test -p overseer`: PASS.
- [ ] **Step 5: Commit** `Answer the second prompt for approved outward actions in the hook`

### Task 6: Launch settings and the guard matcher

**Files:**
- Modify: `crates/overseer-daemon/src/launch.rs` (`RoleDirs`, `HOOK_EVENTS`, `hook_shapes`, `settings_json`, `write_slot_files`, tests)
- Modify: `crates/overseer-daemon/src/server.rs` (fill `RoleDirs.outward_actions`)

**Interfaces:**
- Consumes: `Outward::hook_matcher`, `write_slot_file` (Task 1).
- Produces: `RoleDirs.outward_actions: Vec<String>`; `HOOK_EVENTS: [&str; 15]` with `PostToolUseFailure` (observe, matcher `*`, timeout 2); `hook_shapes(event, guard_matcher: &str)`; `fn guard_matcher(slot: SlotId, outward: &Outward) -> String` (`GUARDED_TOOLS` for S0 or no tool globs, else `GUARDED_TOOLS|<hook_matcher>`).

Rulings: workers only. S1 to S6 get `outward.json` with the configured list and the wider guard matcher; S0 gets an empty list and today's matcher, so the coordinator and the user typing in it are unchanged. The guard entry keeps `onFailure: "block"` and timeout 5, so a crashed hook fails closed for MCP outward tools too. `PermissionRequest` keeps matcher `*` and timeout 2 (the hook's own budget is 1 s).

- [ ] **Step 1: Write the failing tests**
  - `a_worker_guard_covers_the_outward_tools`: S3's `PreToolUse[0].matcher == "Bash|Edit|Write|MultiEdit|NotebookEdit|mcp__.*slack.*__slack_send_message.*"` with `onFailure == "block"`; S0's is `GUARDED_TOOLS`.
  - `outward_json_is_written_for_workers_only`: `read_slot_file(dir, 3)` matches `bb pr create x`; `read_slot_file(dir, 0)` is empty.
  - Update the hook-shape table test and `only_the_guard_blocks_when_its_hook_fails` for the new event and matcher; `PostToolUseFailure` is `*` with timeout 2.
- [ ] **Step 2: Run and see them fail**: `CARGO_TARGET_DIR=~/overseer/target cargo test -p overseer-daemon launch`
- [ ] **Step 3: Implement**; `settings_json` gains `outward: &Outward`.
- [ ] **Step 4: Run** `CARGO_TARGET_DIR=~/overseer/target cargo test -p overseer-daemon`: PASS.
- [ ] **Step 5: Commit** `Write outward patterns and the wider guard into worker settings`

### Task 7: Board row lines

**Files:**
- Modify: `crates/overseer-gui/src/approval_view.rs` (`Row`, `rows`, `render_approvals`, tests)

**Interfaces:**
- Consumes: `Approval.target`, `Approval.notify`, `Approval.commands` (Task 2).
- Produces: `Row` gains `to: Option<String>` (`To: DEMO-12 comment`), `notifies: Option<String>` (`Notifies: watchers of DEMO-12`), `commands: Vec<String>` (`{text_file}` shown as `{text}`). Empty fields give `None` or an empty list.

- [ ] **Step 1: Write the failing tests**
  - `rows_show_where_it_goes_and_who_it_notifies`: an approval with target `DEMO-12 comment`, notify `watchers of DEMO-12` and command `acli jira workitem comment create --key DEMO-12 --body-file {text_file}` gives `to == Some("To: DEMO-12 comment")`, `notifies == Some("Notifies: watchers of DEMO-12")`, `commands == ["acli jira workitem comment create --key DEMO-12 --body-file {text}"]`.
  - `an_old_approval_has_no_extra_lines`: empty fields give `None`, `None`, `[]`, and the draft preview is unchanged.
- [ ] **Step 2: Run and see them fail**: `CARGO_TARGET_DIR=~/overseer/target cargo test -p overseer-gui approval_view`
- [ ] **Step 3: Implement** `rows`, and in `render_approvals` under the title: the two lines in `colors::MUTED`, then each command in `colors::MUTED` with the mono font the terminal panes use, before the draft. The queued-answer lines are untouched.
- [ ] **Step 4: Run** `CARGO_TARGET_DIR=~/overseer/target cargo clippy --all-targets -- -D warnings` and `cargo test -p overseer-gui`: PASS.
- [ ] **Step 5: Commit** `Show where an approval goes, who it notifies and its commands`

### Task 8: Worker role text and README

**Files:**
- Modify: `crates/overseer-daemon/src/roles/worker.md`
- Create: `crates/overseer-daemon/tests/fixtures/roles-before-outward/worker.md` (a copy of the current default, before editing)
- Modify: `crates/overseer-daemon/src/launch.rs` (`PREVIOUS_WORKER` gains the old hash, test)
- Modify: `README.md` (the approvals paragraph, the config table)

**Interfaces:**
- Consumes: the tool fields of Task 3 and the relay wording.

- [ ] **Step 1: Write the failing test** `launch::tests::a_worker_role_from_before_outward_is_upgraded`, in the shape of the phase-3 one: `PREVIOUS_WORKER.contains(&text_hash(BEFORE_OUTWARD_WORKER))`, and an unedited old `worker.md` is replaced by the new default.
- [ ] **Step 2: Run and see it fail**: `CARGO_TARGET_DIR=~/overseer/target cargo test -p overseer-daemon before_outward`
- [ ] **Step 3: Edit** `worker.md`: replace the `request_approval` bullet with three bullets: (1) before an outward action (a ticket comment or transition, a new ticket, a PR, a merge, a chat message, a deploy step) call `request_approval` with `title`, `target` (where it goes), `notify` (who is notified, or empty), the exact `commands` you will run with `{text_file}` where the text goes, and the `draft`; (2) after approval run exactly the command Overseer types back, with the path filled in, once; if it fails, ask again on the board; (3) never ask in the terminal for an outward action, and if Overseer denies one, put it on the board. Add the fixture's hash to `PREVIOUS_WORKER` with a comment `// before outward actions`. README: in the approvals paragraph add the `To:` / `Notifies:` / command lines and that an approved command runs with no second prompt in worker slots while an unapproved one is refused; add an `outward_actions` row to the config table with the six defaults.
- [ ] **Step 4: Run the merge gate**: `CARGO_TARGET_DIR=~/overseer/target cargo fmt --all -- --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test`: all PASS; `grep -rn $'\u2014'` over the changed files finds nothing.
- [ ] **Step 5: Commit** `Tell workers to put outward actions on the board`

---

## Self-review notes

- Spec coverage: patterns and Settings (T1), fields and schema bump (T2), text file, passes, skip, edit, validation, relay (T3), matching, arm, use, free, expiry, restart survival through the ledger, timeline line (T4), fail closed, PermissionRequest answer, observing kept (T5), slot settings dir and matcher (T6), board lines (T7), role text and docs (T8).
- The acli `--body-file` check from the spec is a manual builder check, not a test: if the user's acli lacks it, the role text example uses `"$(cat {text_file})"`, which `fill` and the segment compare handle unchanged.
