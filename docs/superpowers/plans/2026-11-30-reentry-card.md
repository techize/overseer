# Re-entry Card Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Show, per slot, what happened since the user last looked: facts, the session's self-report, and a two-line Haiku summary.

**Architecture:** The daemon records per-slot facts (edits, commands) from PostToolUse hooks in memory, remembers when the user last looked at each slot in the ledger, and assembles a `ReentryCard` on request. A Haiku summary is produced by `claude -p --model claude-haiku-5-5` with no tools, at most one run per slot, and pushed to the GUI as an event. The GUI draws the card between the conversation pane's header and body and adds one line to each waiting-list row.

**Tech Stack:** Rust workspace (overseer-daemon, overseer-proto, overseer-gui on gpui), sqlite ledger, tokio.

**Spec:** `docs/superpowers/specs/2026-11-30-reentry-card-design.md`

**Code map:** the research notes the plan relies on are summarised inline; paths are relative to `crates/`.

## Global Constraints

- Public repo: invented names only in code, tests and docs (DEMO-n, demo-api, example.test).
- No em dashes in any text, code comments included. No emojis in commits.
- Haiku runs through `claude -p --model claude-haiku-5-5`, using the user's existing Claude Code sign-in. Overseer never handles an API key.
- Haiku: 30 second timeout, at most one run per slot at a time, two lines at most, labelled `Haiku` and timestamped.
- Facts never come from a model.
- Commits end with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.
- Run `touch crates/*/src/lib.rs` before full clippy and test runs; the shared target dir is `~/overseer/target`, never clean it.

## Rulings (decisions the spec left to the builder)

- Facts live in daemon memory, capped at 500 per slot. A daemon restart starts them over. Cheap, and the card is about the last stretch of work.
- Side-agent remarks: nothing in Overseer records them today (subagent hook events are dropped at `manager.rs:868`). Left out of this plan; the card has no side-agent row yet. Follow-up issue.
- "Last looked" is stored in a new ledger table `slot_seen`, written when the user switches away from a slot in the conversation pane or hides the pane. Opening a slot therefore shows everything since the previous visit.
- Environments: a small read-only classifier over the command line, only for commands whose first word is `kubectl`, `helm`, `argocd`, `terraform`, `tofu`, `aws` or `scalr`, so `cargo test` never counts as TEST.
- A command counts as applied when `locks::targets::write_segments(line, Path::new("/"))` is non-empty.
- The facts card shows for any slot with facts since last looked; the Haiku line is only produced for slots waiting on the user (spec non-goal).
- Haiku input: the fact list plus the last 6 user/assistant transcript entries, each cut to 600 chars.

## Review Focus

- A slot with no facts since last looked: no card, no empty box.
- A self-report older than the session start (previous run) must not show.
- `claude` missing from the login PATH, or a run that fails or hangs: no Haiku line, no error banner, nothing retried in a loop.
- A slot that keeps flipping in and out of waiting must not start overlapping Haiku runs.
- Long or multi-line Haiku output is cut to two lines.

---

### Task 1: Facts recorder and environment classifier

**Files:**
- Create: `overseer-daemon/src/reentry/mod.rs`, `overseer-daemon/src/reentry/facts.rs`, `overseer-daemon/src/reentry/envs.rs`
- Modify: `overseer-daemon/src/lib.rs` (add `pub mod reentry;`)

**Interfaces:**
- Produces (facts.rs):
  - `pub enum FactKind { Edited(String), Ran(String) }`
  - `pub struct Fact { pub at: i64, pub kind: FactKind }`
  - `pub struct Facts` with `pub fn new() -> Self`, `pub fn record(&mut self, slot: SlotId, at: i64, ev: &HookEvent)`, `pub fn since(&self, slot: SlotId, at: i64) -> Vec<Fact>`, `pub fn last_at(&self, slot: SlotId) -> Option<i64>`, `pub fn clear(&mut self, slot: SlotId)`.
- Produces (envs.rs): `pub fn envs_in(line: &str) -> Vec<EnvName>` and `pub fn is_write(line: &str) -> bool`. `EnvName` is defined in overseer-proto in Task 2; for this task define it in proto now (`pub enum EnvName { Test, Uat, Prod }`, serde, Copy, Ord) so later tasks share it.

`record` keeps only `HookKind::PostToolUse` events with no `agent_id`; tools `Edit`, `Write`, `MultiEdit`, `NotebookEdit` become `Edited(detail)`, `Bash` becomes `Ran(detail)`; everything else and events with no detail are ignored. Cap 500 per slot, oldest dropped.

- [ ] **Step 1: Write the failing tests** in `facts.rs` and `envs.rs`:
  - `records_edits_and_commands_only`: an Edit, a Bash, a Read and a PreToolUse Bash for slot 3; `since(3, 0)` returns exactly `[Edited("charts/demo-api/values-uat.yaml"), Ran("kubectl top pods -n demo --context demo-uat")]`.
  - `ignores_side_agent_events`: a PostToolUse Edit with `agent_id: Some(..)` is not recorded.
  - `since_is_strict_and_capped`: 510 records, `since(slot, 0).len() == 500`; a fact at `at == t` is not returned by `since(slot, t)`.
  - `envs_only_from_infra_commands`: `envs_in("cargo test -p demo") == []`, `envs_in("kubectl --context demo-uat top pods") == [Uat]`, `envs_in("argocd app diff demo-api-prod") == [Prod]`, `envs_in("helm diff upgrade demo-api ./chart -f values-test.yaml") == [Test]`, `envs_in("kubectl get pods") == []`, `"production"` maps to `Prod`.
  - `writes_follow_the_lock_matcher`: `is_write("argocd app sync demo-api-uat")` true, `is_write("argocd app diff demo-api-uat")` false.
- [ ] **Step 2:** `cargo test -p overseer-daemon reentry` fails (module missing).
- [ ] **Step 3:** Implement. `envs_in` splits the line on characters that are not ASCII alphanumeric and matches tokens case-insensitively (`test`, `uat`, `prod`, `production`), deduped and sorted.
- [ ] **Step 4:** Tests pass.
- [ ] **Step 5:** Commit "Record what each slot edits and runs".

### Task 2: Card assembly, last-looked and the protocol

**Files:**
- Modify: `overseer-proto/src/msg.rs` (types, `Request`, `Response`, `Event`, round-trip tests near :2006 and :2266)
- Modify: `overseer-daemon/src/ledger.rs` (V15 `slot_seen`, `VERSION = 15`)
- Modify: `overseer-daemon/src/reentry/mod.rs` (card builder), `overseer-daemon/src/server.rs` (`apply_hook` at :1981 feeds `Facts::record`; handle the new requests; read-only list near :1564 if it applies)

**Interfaces:**
- Produces (proto):
  - `pub struct RanCommand { pub line: String, pub envs: Vec<EnvName>, pub write: bool }`
  - `pub struct Stamped { pub text: String, pub at: i64 }`
  - `pub struct SelfReport { pub text: String, pub at: i64, pub stale: u32 }` where `stale` is the number of facts after `at`.
  - `pub struct ReentryCard { pub slot: SlotId, pub since: i64, pub edited: Vec<String>, pub ran: Vec<RanCommand>, pub self_report: Option<SelfReport>, pub haiku: Option<Stamped> }`
  - `Request::Reentry { slot: SlotId }` answered by `Response::Reentry(Option<ReentryCard>)`; `Request::MarkSeen { slot: SlotId }` answered by `Response::Ok` (use the existing unit reply).
  - `Event::ReentryChanged(ReentryCard)`.
- Produces (ledger): `pub fn set_slot_seen(&self, slot: SlotId, at: i64) -> Result<()>`, `pub fn slot_seen(&self, slot: SlotId) -> Result<Option<i64>>`.
- Produces (reentry): `pub fn build_card(slot: SlotId, since: i64, facts: &[Fact], report: Option<&Report>, haiku: Option<Stamped>) -> Option<ReentryCard>`; returns `None` when `facts` is empty and there is no report newer than `since`.

`since` is `slot_seen(slot)` or, if none, the slot's session start. `edited` is deduped keeping the latest position, each shown as its last three path components. `ran` keeps the latest 8 commands, newest last. The self-report is the newest `ReportKind::Report` since the session start (the rule `CoordView::last_report` uses at msg.rs:1261).

- [ ] **Step 1: Failing tests.**
  - ledger `slot_seen_round_trips_and_migrates`: a V14 file opens, `slot_seen(3)` is `None`, after `set_slot_seen(3, 100)` it is `Some(100)`, a second set overwrites.
  - reentry `card_is_none_without_facts_or_report`.
  - reentry `card_dedupes_edits_and_marks_stale_report`: two edits of `/w/demo/charts/demo-api/values-uat.yaml` and one of `values-prod.yaml`, report at t=50, one Bash at t=60: `edited == ["charts/demo-api/values-uat.yaml", "charts/demo-api/values-prod.yaml"]` in last-edit order, `self_report.stale == 1`.
  - reentry `report_from_previous_run_is_dropped`.
  - proto round-trip for `Request::Reentry`, `Request::MarkSeen`, `Response::Reentry(Some(..))`, `Event::ReentryChanged`; add `"ReentryChanged"` to the event-name list at :1525.
- [ ] **Step 2:** Tests fail.
- [ ] **Step 3:** Implement; the server answers `Reentry` from `Facts`, the ledger and the last Haiku summary held in the service (Task 3 fills it; until then `None`). `MarkSeen` writes `now`.
- [ ] **Step 4:** `cargo test -p overseer-proto -p overseer-daemon` passes.
- [ ] **Step 5:** Commit "Build a re-entry card from a slot's facts and report".

### Task 3: Haiku summary

**Files:**
- Create: `overseer-daemon/src/reentry/haiku.rs`, `overseer-daemon/src/reentry/haiku_prompt.md`
- Modify: `overseer-daemon/src/config.rs`, `overseer-daemon/src/settings.rs`, `overseer-daemon/src/server.rs`, `overseer-daemon/src/launch.rs` (generalise `twg_on_path` into `pub fn find_on_path(vars: &[(OsString, OsString)], name: &str) -> Option<PathBuf>`; `twg_on_path` calls it)

**Interfaces:**
- Consumes: `brain::run_program(program, args, cwd, limit, stdin, env)` (brain/mod.rs:1916); the BaseEnv pattern at eod.rs:573 plus `env::for_session`.
- Produces: `pub struct HaikuRunner { pub program: PathBuf, pub limit: Duration }`, `pub async fn summarise(&self, input: &str, env: &[(OsString, OsString)]) -> Option<String>`; `pub fn haiku_input(card: &ReentryCard, turns: &[ConvEntry]) -> String`; `pub fn clip_two_lines(out: &str) -> Option<String>`.
- Config: `pub reentry_haiku: bool`, default `true`. Settings row next to twg (settings.rs:216): `daemon_note("reentry_haiku", JIRA, SettingKind::Bool, "Add a two-line Haiku summary to the re-entry card of a slot waiting on you", |c| SettingValue::Bool(c.reentry_haiku))`. Group: use the group the conversation settings use if one fits better than JIRA.

Arguments, exactly: `["-p", "--model", "claude-haiku-5-5", "--tools", "", "--strict-mcp-config", "--setting-sources", "", "--no-session-persistence", "--output-format", "text"]`, prompt on stdin, cwd the daemon's data directory, limit 30 s. `clip_two_lines` trims, drops empty lines, keeps the first two, cuts each to 200 chars, `None` if nothing is left. Non-zero exit, timeout or `claude` not found: `None`, logged once per slot per run at info level.

Triggers: when a slot's activity becomes `NeedsYou` or a prompt appears, and when `Request::Reentry` comes for a waiting slot whose newest fact is after its last summary. A `HashSet<SlotId>` of runs in flight stops overlap. When a run finishes the server stores the `Stamped` and emits `Event::ReentryChanged`.

`haiku_prompt.md` tells the model it is summarising an engineer's coding session for that engineer, to write at most two short lines on what was done and what the session now wants, to use only the facts and turns given, and not to guess.

- [ ] **Step 1: Failing tests** (fake `claude` scripts written to a tempdir, made executable):
  - `summarise_reads_stdout`: a script that prints two lines returns them.
  - `summarise_times_out`: a script that sleeps 5 s with `limit` 200 ms returns `None` within 2 s.
  - `summarise_passes_no_tools`: a script that echoes its args; output contains `--tools` followed by an empty argument and `claude-haiku-5-5`.
  - `clip_two_lines_cuts`: four lines in, two out; whitespace-only gives `None`.
  - `haiku_input_has_facts_and_last_six_turns`.
  - `one_run_per_slot`: starting a second run for a slot in flight is refused.
  - config test: `reentry_haiku` defaults true and `reentry_haiku = false` loads false; `catalogue_daemon_keys_are_config_fields` still passes.
- [ ] **Step 2:** Tests fail.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** Tests pass.
- [ ] **Step 5:** Commit "Summarise a waiting slot with Haiku".

### Task 4: Worker role asks for a self-report before asking

**Files:**
- Modify: `overseer-daemon/src/roles/worker.md`, `overseer-daemon/src/launch.rs` (`PREVIOUS_WORKER`, :31-57)
- Create: `overseer-daemon/tests/fixtures/roles-<next>/worker.md` (copy of the current file from `git show HEAD:crates/overseer-daemon/src/roles/worker.md`)

Add to the worker role, where `report_progress` is described: "Before you ask the user anything, call `report_progress` with `doing: <what you are doing> / next: <what comes next>`, so they can pick up where you are."

- [ ] **Step 1:** Add the upgrade test like the one at launch.rs ~:1254: the previous worker text on disk is replaced by the new one.
- [ ] **Step 2:** It fails.
- [ ] **Step 3:** Change the wording and add the old text's `text_hash` to `PREVIOUS_WORKER` with a dated comment.
- [ ] **Step 4:** `cargo test -p overseer-daemon launch` passes, including `roles_have_no_em_dashes`.
- [ ] **Step 5:** Commit "Ask workers for a doing/next report before they ask".

### Task 5: The card in the GUI

**Files:**
- Create: `overseer-gui/src/reentry_card.rs`
- Modify: `overseer-gui/src/conversation_pane.rs` (render between `.child(header)` and `.child(body)`, ~:515), `overseer-gui/src/attention_view.rs` (`Row` at :15, `render_attention` at :155), `overseer-gui/src/app.rs` (`select` at :1152: request the card, send `MarkSeen` for the slot being left; send `MarkSeen` when the pane is hidden; handle `Event::ReentryChanged`)

**Interfaces:**
- Consumes: `ReentryCard`, `Request::Reentry`, `Request::MarkSeen`, `Event::ReentryChanged` from Task 2.
- Produces: `pub enum CardLine { Haiku { text: String, at: String }, Session { text: String, at: String, stale: u32 }, Since(String), Edited(String), Ran(String), Touched(String) }` and `pub fn card_lines(card: &ReentryCard, now: i64) -> Vec<CardLine>`; `pub fn row_hint(card: &ReentryCard) -> Option<String>` (the Haiku text, else the self-report text, first line only).

Copy, exactly: labels `Haiku`, `Session`, `Since you looked (HH:MM)`, `edited`, `ran`, `touched`; stale suffix `stale: N edits since` (`1 edit since` for one; "edits" counts all facts); touched text is the sorted env names joined with `, ` plus `, nothing applied` when no command is a write, or `, applied` otherwise; no `touched` line when no env was seen. The existing prompt (Ask) stays where it is drawn today. Times use the local clock in `HH:MM`, as elsewhere in the pane.

- [ ] **Step 1: Failing tests** in `reentry_card.rs`:
  - `lines_follow_the_spec_order` using the spec's DEMO-412 example: Haiku, Session (stale 2), Since, edited, ran, touched `UAT, nothing applied`.
  - `no_haiku_line_without_summary`, `no_touched_line_without_envs`, `one_edit_since_is_singular`.
  - `row_hint_prefers_haiku`.
- [ ] **Step 2:** Tests fail.
- [ ] **Step 3:** Implement the model, then the rendering in the pane and the second line on waiting-list rows, styled with the pane's existing muted text colours. The Haiku and Session labels use a distinct colour from the facts.
- [ ] **Step 4:** `cargo test -p overseer-gui` passes.
- [ ] **Step 5:** Commit "Show the re-entry card in the conversation pane and waiting list".

### Task 6: Whole-workspace check

- [ ] `touch crates/*/src/lib.rs && cargo clippy --workspace --all-targets -- -D warnings` (background) is clean.
- [ ] `cargo test --workspace` (background) is all ok.
- [ ] `grep -rnP '\x{2014}' crates docs/superpowers/plans/2026-11-30-reentry-card.md` finds nothing new.
