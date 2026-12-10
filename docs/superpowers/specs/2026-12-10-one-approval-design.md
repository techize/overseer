# One approval for outward actions (#242)

## Why

Things that need the user arrive in two places. A slot puts a draft (for example a Jira comment) on the board with `request_approval`. The user approves it. The slot then runs `acli jira workitem comment create`, and Claude Code asks again inside the slot, because the user's `~/.claude/settings.json` has an `ask` rule for that command. The user always says yes to that second ask. They have already read and approved the text, and the second ask is what sends them from slot to slot.

What the user checks on an outward action is its scope: the right message, to the right place, notifying the right people, at the right level of detail. They check that once, on the board.

This is the first step toward "one place to work" from the 10 December working-model analysis. Later steps are separate designs:
- commits stop asking and the slot checks them for humanness itself,
- the board is grouped by state,
- a live activity feed per slot.

## Goals

- An approval on the board is the only approval. The slot runs the approved action with no second prompt in the slot.
- An outward action that was not approved does not run. It is refused, with a reason that tells the slot to put it on the board.
- The approved text is what goes out, including the user's edits.
- Each approval row shows **where it goes** and **who it notifies**, as well as the text.
- The user's settings files stay untouched. Sessions outside Overseer keep asking as they do today.

## Non-goals

- Commits, pushes to feature branches, and the work-commit and work-pr approval rules. These come in the next design.
- Grouping the board by state, and an activity feed.
- Overseer running outward commands itself (approach B, not picked).
- Stopping a slot that works around the guard on purpose (an outward call hidden in a script or `bash -c`). The guard keeps a cooperative slot on track; it is not a sandbox.

## Anti-goals

- **Anything goes out that the user did not approve.** That includes a different text, another ticket, or an extra mention. A pass that is too loose is worse than today's double ask.
- **A pass that stays usable.** Each approval allows exactly one action, once, for a short time.
- **Blocking reads.** `acli ... view`, `search` and `list`, and Slack reads, are never touched.
- **Silent failure.** If the daemon is down or slow, an outward action is refused, never let through.

## Approaches considered

- **A. The slot runs it, and Overseer answers the second prompt (picked).** A `PermissionRequest` hook answers Claude Code's ask-rule prompt when the command matches an unused approval.
  - Tested on 10 December 2026 on Claude Code 2.1.337 in auto mode. With an `ask` rule on `Bash(echo overseer-spike:*)` and a `PermissionRequest` hook returning `{"decision":{"behavior":"allow"}}`, the command ran with no prompt.
  - The control run, without the hook, showed the prompt and held the command.
  - Unattended slots (`denyInsteadOfPrompting`) were tested the same day. Without the hook the call was denied; with it, it ran.
  - A `PreToolUse` "allow" does not work. The docs say ask rules still prompt whatever `PreToolUse` returns.
- **B. Overseer runs the approved command.** This doesn't depend on hook behaviour. The cost is that the daemon becomes the poster to Jira and Bitbucket, and errors have to be passed back to the slot. Not picked.
- **C. Remove the ask rule from the user's settings.** This would change sessions outside Overseer. Ruled out.

## Design

### Outward actions

An outward action is a tool call that matches a configured pattern. Config key `outward_actions` is a list, editable in Settings. Defaults:

| Pattern | What it is |
|---|---|
| `Bash(acli jira workitem comment create*)` | Jira comment |
| `Bash(acli jira workitem comment update*)` | edit a Jira comment |
| `Bash(acli jira workitem comment delete*)` | delete a Jira comment |
| `Bash(acli jira workitem transition*)` | Jira transition |
| `Bash(acli jira workitem create*)` | new Jira item |
| `Bash(acli jira workitem edit*)` | edit a Jira item |
| `Bash(acli jira workitem assign*)` | assign a Jira item |
| `Bash(bb pr create*)` | Bitbucket PR (adds reviewers) |
| `Bash(bb pr merge*)` | merge |
| `Bash(bb pr approve*)` | approve a PR |
| `Bash(bb pr decline*)` | decline a PR |
| `mcp__*slack*__slack_send_message` | Slack message (not a draft) |
| `mcp__*slack*__slack_schedule_message` | scheduled Slack message |

Patterns use Claude Code's own rule syntax, so the user can copy them from their settings. The builder can pick the matching code, but it must behave like Claude Code's prefix matching for `Bash(...)` and glob for tool names.

### Asking: `request_approval` gains three fields (`commands` optional)

- `target`: where it goes, in one line. For example "DEMO-12 comment", "#team-platform", or "demo-api PR into main".
- `notify`: who is notified, in one line. For example "watchers of DEMO-12", "@alex, @sam", or "reviewers: alex, sam". It may be empty when nobody is notified.
- `commands`: optional, up to 3. These are the exact commands the slot will run, so a comment and a transition can be approved together. For an MCP tool, give its name and the input JSON.
  - An approval without `commands` works as today: it is relayed and gets no pass. Deploy steps and plans use it this way.
  - The daemon refuses a request whose `commands` match no `outward_actions` pattern. It also refuses one with a draft but no `{text_file}`. The draft text is not written into it. Instead it references the approval's text file, `{text_file}` (below), for example `acli jira workitem comment create --key DEMO-12 --body-file {text_file}`.

The worker role text (`roles/worker.md`) changes to:
1. describe these fields,
2. say that after approval the slot runs exactly the command it gave, with `{text_file}` replaced by the path Overseer sends back,
3. say it must never ask in the terminal for an outward action.

The ledger stores the new fields. That's a schema version bump, and old rows get empty fields.

### The approved text file

When the user approves (or edits), the daemon writes the final text to `<state dir>/approvals/<id>.txt`, readable only by the user. The edited text replaces the draft. The relay to the slot names the path and repeats the command with the path filled in.

The text then reaches the CLI byte for byte, so Overseer can check what goes out without parsing the CLI's arguments.

**Builder check:** confirm that `acli jira workitem comment create` takes the body from a file (a `--body-file` flag or similar) on the user's acli version. If it doesn't, the command uses `"$(cat <path>)"`, which the matcher accepts as a reference to the file. `bb pr create` likewise needs its description from a file or `$(cat ...)`.

### Passes

Approving (or editing) creates one **pass** per command in the ledger:
- the approval id and slot
- the exact command with the path filled in
- `expires_at` = 15 minutes after the approval's relay is **delivered** to the slot. Relays wait for the slot to be idle, so the time starts then. It is null until delivery.
- `used_at` = null

Skip creates none.

A command **matches** a pass when:
- it comes from the pass's slot,
- one segment of the command, split with the daemon's quote-aware `segments()` (`locks/targets.rs`) so `cd repo && bb pr create ...` is caught, equals the pass's command after trimming whitespace,
- the sandbox-retry flag (`dangerouslyDisableSandbox`) is ignored when comparing, and
- for MCP tools, the tool name is equal and the input JSON is equal, with the text field compared to the file's contents.

There's no fuzzy match. If the slot changes the command, it has to ask again.

### The hooks

**`PreToolUse`** (the existing guard, which already sees Bash and blocks on failure) also matches the slot's MCP tools that fit an `outward_actions` pattern. For an outward action:
- **An unused, unexpired pass matches:** mark it **armed** now and return no decision. Claude Code then either runs the command or, if an ask rule matches, raises `PermissionRequest`. The pass becomes **used** on `PostToolUse` for that command, success or failure, because the command ran. An armed pass stays armed until its call ends or its 15 minutes run out, however long the command runs, so no new call can use it. A `PermissionDenied`, or a deny by the guard's own later checks (locks, notes writer) for that call, returns it to unused. A call that never ran doesn't cost an approval. The outward check arms the pass only for a call those checks then let through. An outward call's end that a slow daemon did not answer in time is spooled like an event no daemon heard.
- **No pass matches:** deny with a reason. For example: "This is an outward action. Put it on the board with request_approval (title, target, notify, command, draft) and wait for the answer. Do not ask in the terminal."
- **The daemon is down or does not answer in time:** deny for outward actions (fail closed). Other calls keep today's behaviour: deny when down, allow when slow. So that the hook can tell outward calls apart without the daemon, the daemon writes the `outward_actions` patterns into the slot's settings dir at launch, and the hook reads them there.
- The guard's matcher grows from `Bash|Edit|Write|MultiEdit|NotebookEdit` to also cover the MCP tool patterns in `outward_actions`.

**`PermissionRequest`** changes from observe-only to answering for outward actions:
- **A pass for this slot and exact command is armed:** answer `{"decision":{"behavior":"allow"}}`.
- **Anything else, or no daemon answer within the hook timeout:** print nothing, so the user sees Claude Code's prompt as today.

The PermissionRequest input has no `tool_use_id`, so the link to PreToolUse is the slot, the exact command and the 60-second window. The existing observing of PermissionRequest, for activity and the attention list, carries on for every call.

### The board

The approval row shows more lines under the title, muted:
- `To: DEMO-12 comment`
- `Notifies: watchers of DEMO-12`
- the exact command or commands, in the mono font, with the text path shortened to `{text}`. The slot writes `target` and `notify`, but the command is what actually runs. Showing it lets the user catch a wrong ticket key or an extra reviewer.

The draft preview is unchanged. The queued-answer lines (#235) are unchanged.

When the slot runs the approved action, the approval is already off the board. The event goes on the slot's timeline as "Ran approved #7: DEMO-12 comment".

### Failure cases

- **The pass expires 15 min after delivery:** the next attempt is denied and the slot asks again. A pass is never stretched.
- **The slot runs the command twice:** the second run is denied.
- **The CLI fails after running,** for example a Jira error. The pass is used, and the slot asks again on the board, because the user can't tell from outside whether anything went out.
- **The user edits the text:** the file holds the edit, and the command is unchanged because it references the file.
- **The daemon restarts between approval and use:** passes are in the ledger, so they survive.

## Testing

- Unit tests: pattern matching, pass create, use, expire and reuse, the PreToolUse verdicts and the PermissionRequest answer.
- Daemon tests through the socket: approve, then check, then the permission answer; unapproved is denied; skip gives no pass.
- Hook output JSON for PermissionRequest allow.
- No test runs the real `claude` or `acli`.

## Left to the builder

- The exact matcher code.
- Where `outward_actions` lives in Settings.
- The relay wording.
- How the timeline names the event.
