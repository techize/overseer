# Overseer

A macOS app (GPUI GUI plus a background daemon) for hosting Claude Code sessions.
The daemon owns up to seven Claude Code sessions (S0 to S6). The app shows them,
and quitting or closing the app never stops a session.

## Getting started

### What Overseer is

S0 is the coordinator session: it reads your sprint, reads each candidate
ticket in full through `get_item_detail` before it proposes a plan, and relays
requests. S1 to S6 are worker sessions, one per ticket, each in its own git
worktree. The board shows the sessions, your sprint tickets by Jira status, and
open pull requests. Sessions keep running when you close the app.

**Get status** in the S0 panel asks every running worker for a short status at
once. The panel lists one line per slot as the answers arrive: the answer,
`waiting...`, or for a paused slot its last report. These answers are not typed
into S0.

### Requirements

- macOS 13 or later.
- Xcode command line tools: `xcode-select --install`. The full Xcode app is not needed.
- Rust through rustup. `make install` installs it for you if it is missing (it asks first).
- Claude Code (`claude` on your `PATH`).
- An Atlassian API token with scopes (create one at
  https://id.atlassian.com/manage-profile/security/api-tokens, "Create API token
  with scopes") for Jira Software, with `read:jira-work`,
  `read:sprint:jira-software` and `read:board-scope:jira-software`.
- Optional, for the Open PRs panel: a second Atlassian API token with scopes,
  this one for Bitbucket, with `read:repository:bitbucket` and
  `read:pullrequest:bitbucket`. See "Pull requests from Bitbucket" below.
- Optional: `bd` (beads) for task tracking. `bb` (the Bitbucket CLI) is no
  longer needed for pull requests. See "What each optional tool adds" below.

### Install

```
git clone https://github.com/techize/overseer.git
cd overseer
make install
```

This builds the app, puts it in `~/Applications/Overseer.app` and starts the
background daemon. Details are under Install below.

### First run

Create `~/.config/overseer/config.toml` (the folder may not exist yet; create it)
with your own site, email and board:

```toml
jira_site = "demo.atlassian.net"
jira_email = "demo@example.test"
jira_board = "1"
```

`jira_board` is optional. The board id is the number in the board's URL
(`.../boards/1`). With it, the sprint name and dates come from Jira.

Restart the daemon (`overseer ctl restart`), open the app, then press `Cmd+,`
for Settings. In the Jira group, type your API token into the "Jira token" row
and Save. The token goes into the macOS Keychain (service `overseer-jira`,
account = your `jira_email`). It is never written to `config.toml` or the logs.
You can instead set `ATLASSIAN_API_TOKEN` in your shell environment.

Overseer removes `ATLASSIAN_API_TOKEN` and `BITBUCKET_API_TOKEN` from every
session's environment. Sessions still run as you, though, so a session can read
either token from the Keychain with `security find-generic-password`. Overseer
does not block that read.

If you change `jira_email` in Settings, restart the daemon before saving the
token, since the token is stored under the email the running daemon has.

When `jira_site` is set Overseer uses the Jira API. With it empty it falls back
to the `acli` command, and without `acli` installed the board says
`acli not found: set jira_site`. Set `jira_site` (the API needs no `acli`). `ticket_pattern`, when left empty, is built
from your Jira project keys. `user_name` defaults to the first word of your
macOS full name.

### Pull requests from Bitbucket

The Open PRs panel reads Bitbucket's REST API with its own token, so `bb` is
optional.

1. At https://id.atlassian.com/manage-profile/security/api-tokens choose
   "Create API token with scopes", pick the Bitbucket app, and give it
   `read:repository:bitbucket` and `read:pullrequest:bitbucket`. A scoped token
   covers one app, so this is a separate token from the Jira one.
2. In Settings, type it into the "Bitbucket token" row (under the Bitbucket
   heading, after the Jira group) and Save. It goes into the Keychain with
   service `overseer-bitbucket` and your `jira_email` as the account. You can
   instead set `BITBUCKET_API_TOKEN` in your shell environment.
3. Tell Overseer which repos to watch, in `config.toml`:

```toml
pr_workspace = "demo-ws"
```

or list clones with `pr_repos = ["~/Repos/demo-api"]`; each folder's Bitbucket
remote (`https://bitbucket.org/demo-ws/demo-api.git`,
`git@bitbucket.org:demo-ws/demo-api.git` or
`ssh://git@bitbucket.org/demo-ws/demo-api.git`) names the repo: `origin`, or
the first remote on Bitbucket when `origin` is not. Restart the daemon.

With no Bitbucket token saved, the PR source runs `pr_command` (`bb`) as
before.

With a token, each PR row shows where it stands on review: `approved 2H`
(2 human approvals, or 1 human and 1 AI, and no request for changes),
`waiting 1H` (not enough yet), or `changes requested`. Approved PRs sort to
the top, and the panel heading counts them, for example
`OPEN PRS · 11 · 2 approved · 8 waiting · 1 changes requested`. The author's
own approval does not count. Name the AI reviewer accounts in
`ai_reviewers`. `bb` does not report approvals, so without a token the rows
show no state and the panel says `Approvals unknown`. The panel lists every
open PR and scrolls when they do not fit.

### The notes folder

Overseer keeps journals, session notes and sprint files in a notes folder
(`notes_dir`, also accepted as `brain_dir`).

- Overseer owns a notes folder only when it holds the `.overseer-notes` marker.
  It reads any other folder, such as an existing vault, but never creates sprint
  or ticket folders there.
- It creates and marks a folder itself in one case: when `notes_dir` is unset
  and `~/Repos/2ndBrain` does not exist, it uses `~/OverseerNotes`, creating it
  if needed. It then adds the marker, a `Sprints/` folder and its own local git
  history (one starting commit, no push), and turns on the notes writer, which
  writes the journal and session notes and, with `jira_board` set, the sprint
  and ticket folders.
- If `~/OverseerNotes` already holds other files and no marker, Overseer leaves
  it alone, turns the notes writer off and shows a banner at the top of the
  board (and a notice in S0's panel) that names the folder and says how to fix
  it: set `notes_dir` to another folder, or move that one aside, then restart
  the daemon. Until then the beads source says `beads not set up here` rather
  than failing, and sessions are not asked to keep a `CURRENT_SESSION.md`
  inside that folder.
- When git has no `user.name` or `user.email` set, Overseer writes them into
  the owned folder's own git config (your `user_name` and `overseer@localhost`),
  so its commits work on a machine with no git identity.
- Each session gets its own session note. After a `/clear` in a slot, the new
  session is told its note is the next `-partN` name (`...-part2.md`, then
  `-part3.md`), so it never rewrites the earlier session's log.
- Deleting the marker stops Overseer writing sprint and ticket folders there at
  the next sync, without a restart.
- A folder Overseer marked stays owned if you later set `notes_dir` to it
  explicitly, for example after moving it.
- With `jira_board` set, Overseer keeps
  `Sprints/sprint-<slug>/<KEY>-<slug>/ticket.md` in the notes folder, one per
  ticket, in step with Jira. `ticket.md` is the only file it writes there, so
  your own notes in a ticket folder are left alone.
- With the notes writer on, Overseer is the only committer in the notes folder.
  Sessions commit with the `commit_2ndbrain` tool, and the session hook denies
  `git add`, `commit`, `push`, `pull`, `merge`, `checkout` and the other
  commands that change the folder. Commands that only read are allowed, so a
  session can check how the folder stands: `status`, `log`, `diff`, `show`
  (including `show <rev>:<path>`), `blame`, `rev-parse`, `rev-list`,
  `merge-base`, `merge-tree`, `ls-files`, `ls-tree`, `cat-file`,
  `for-each-ref`, `show-ref`, `describe`, `name-rev`, `shortlog`, `grep`,
  `reflog` (not `expire` or `delete`), `branch` and `remote -v` with their
  listing flags, and `fetch` (not with a refspec such as `main:main`, or `-u`).
- Every 10 minutes the writer fetches the folder and counts it against its
  upstream. The notes list at the bottom of the board (hover or click the
  strip) shows `Remote: 3 ahead, 0 behind at 09:41; last push 09:12`, with any
  fetch error. When the folder has commits on both sides the strip turns orange
  and reads `Notes: 65 ahead, 4 behind its remote`. `overseer ctl brain` prints
  the same counts and the last push.
- When the remote rejects a push, the writer fetches and merges the remote
  into the folder, then pushes again. Sessions can ask for the same with the
  `sync_2ndbrain` tool (or you with `overseer ctl notes-sync`). The merge:
  - sets aside files git is told to skip (`git update-index --skip-worktree`,
    for example Obsidian Git's `data.json`) and puts this machine's copy back
    afterwards;
  - stashes uncommitted edits and puts them back;
  - settles a conflict in a file `notes_merge_ours` names (default
    `06-Daily/`, `Sessions/` and `CURRENT_SESSION.md`) with this folder's
    copy, and in one `notes_merge_theirs` names (default none) with the
    remote's. An entry ending in `/` covers a folder; any other matches the
    path or the file name;
  - stops on any other conflict and changes nothing, and the strip says which
    files conflict.
- If the merge makes a file more than 30% and more than 20 lines shorter, it
  stays committed in the folder but nothing is pushed, and the strip reads
  `Notes push held: notes.md went from 40 to 3 lines in the merge`, naming the
  commit from before the merge. Check the file. If it lost text, the
  `restore_2ndbrain_file` tool (or `overseer ctl notes-restore <path> <rev>`)
  puts back the copy from that commit and commits it. Then
  `sync_2ndbrain` with `confirm` (or `overseer ctl notes-sync --confirm`)
  pushes. The hold outlasts a daemon restart.
- When a slot's session ends, Overseer reads the session logs that slot wrote
  during the run (`session_logs`, default `Sessions/<date>-s<n>-*.md` and the
  same name under `Sessions/<yyyy>/<mm>-<Month>/`). When a log has no
  `**Time**` header, no end time, no `outcome` or no `highlights`, when the
  logs' times do not cover the run to within 15 minutes, or when no log was
  written, the slot's panel gets a notice such as
  `Session log check for S2 (08:06-16:24): ... has no outcome or highlights`,
  and S0 gets the same text as a relay so it can follow up. Runs shorter than
  `session_log_min_mins` (default 15) are not checked. With the notes writer
  on, each run's real start and end are also appended, one JSON line per run,
  to `slot_runs` (default `Sessions/Runs/<date>-runs.jsonl`) and committed, so
  a session index can fill in missing or short times. Set `session_logs` to
  `[]` to turn the check off, or `slot_runs` to `""` to stop the record.
  The check runs again every 5 minutes, and the notice goes once the logs
  cover the run.
- A `/clear` starts a new stretch of work in the same session. When the slot
  had worked at least `session_log_min_mins` before it, Overseer checks that
  stretch's logs as above and tells the slot to write a part log for what
  comes next (`Sessions/<date>-s<n>-<topic>-part2.md`), leaving earlier
  logs' `**Time**` lines alone. Each stretch, from its first prompt, tool call
  or turn end to its last, is also appended to `slot_runs` as an
  `"kind":"activity"` line, so a session index can flag work no log covers.
  A daemon restart loses the start of the stretch open at the time. Every
  range on a `**Time**` line counts (`08:02 - 10:35, 10:46 - 12:15`); parts
  in brackets or naming idle time, a break or lunch are skipped.
- With the notes writer on, Overseer also keeps the whole of each session, so
  you can check months later what a slot did and why, even when its own note
  is thin. When a session ends (the slot exits or is stopped, and also when a
  `/clear` starts a new session in the slot) it renders that session's Claude
  Code transcript to markdown and commits it next to the session note, at
  `session_transcript` (default
  `Sessions/{yyyy}/{mm}-{Month}/{yyyy}-{mm}-{dd}-{slot}-{label}-transcript.md`,
  the same placeholders as `session_note`, filled for the run's start). It
  holds every prompt, reply, thinking block, tool call (name and input) and
  tool result, each with its local time; a tool call or result longer than 200
  lines or 20,000 bytes is cut, with a line saying how much. Subagents' own
  transcripts, which Claude Code keeps beside the session's, follow under a
  `## Subagent:` heading each. A later session in the slot after a `/clear`
  gets `-part2`, `-part3`, and an existing file is never overwritten. Runs
  shorter than `session_log_min_mins` are not saved, as they are not checked.
  The file's frontmatter has `type: session-transcript`, and the session-log
  check skips such files even where `session_logs` matches them. Set
  `session_transcript` to `""` to stop saving transcripts.
- Each worker's role asks it to add a detailed journal entry with
  `append_journal` when its ticket is done, and in any case before it ends:
  what it did, why (each decision and its reason), the outcome, ticket and PR
  links, and links to its session note and transcript (the role names the
  transcript file). Overseer records when each slot last added an entry. When
  a worker's session ends and it added none during the run, Overseer adds one
  itself to today's journal under `## Work Log`, headed
  `### S2 demo-api, 09:00-10:30 (written by Overseer)`: the slot, label, times,
  the tickets it held, its reports, the approvals it asked for and how they
  went, and links to its session note and transcripts. The slot's panel gets
  a notice (`Journal check for S2 (09:00-10:30): ...`) and S0 the same text as
  a relay. S0 is not held to this, and runs shorter than
  `session_log_min_mins` are not checked.

### What each optional tool adds

- `bb` (Bitbucket CLI): only needed when no Bitbucket token is saved. Then the
  Open PRs panel runs `bb` instead of calling the Bitbucket API. With neither,
  the panel shows the error from `bb`.
- `bd` (beads): the task list sessions read and write, shown on the board.
  In a notes folder Overseer owns, a missing `bd` shows as `beads not set up
  here`. In a folder Overseer doesn't own, a missing `bd` shows as a source
  error (`bd not found`). Either way sessions and the Jira board still work.

### Troubleshooting

- Token rejected. The board says `Jira token rejected (401): check the token and
  its scopes` (or 403). Make sure the token is a scoped one with the three
  scopes above, that `jira_email` is the account that created it, and that
  `jira_site` is the site host only, such as `demo.atlassian.net`.
- No tickets. The default `jql` is `sprint in openSprints() AND assignee =
  currentUser() ORDER BY priority DESC`. Check you have an open sprint with
  tickets assigned to you, run the JQL in Jira's search, and check `jira_board`
  is a board of that sprint. If Jira returns none after a poll that had some,
  Overseer keeps the last list once and says so.
- Keychain prompt. Overseer saves the token with `security`, which puts
  `security` on the item's access list, so its own reads get no prompt. A
  token added another way (for example in Keychain Access) is not on that
  list yet, and macOS asks whether `security` may use it. Enter your login
  password and choose Always Allow: that adds `security` to the item's list,
  as if Overseer had saved it. Allow works only once, so every poll would ask
  again. If the prompt is left unanswered the source says
  `Keychain did not answer`. Unlock your login keychain and wait for the next
  poll, or use `ATLASSIAN_API_TOKEN` instead. The PR source still reads PRs
  with `pr_command` (`bb`) meanwhile and says so.
- Bitbucket token rejected. The PR source says `Bitbucket token rejected (401):
  check the token and its scopes` (or 403). Make sure the token was made for
  the Bitbucket app with `read:repository:bitbucket` and
  `read:pullrequest:bitbucket`, and that `jira_email` is the account that
  created it.
- `no Bitbucket remote`. A `pr_repos` folder with no remote on
  `bitbucket.org` cannot be read through the API. Add a Bitbucket remote, or
  poll it through `pr_workspace` instead.
- `Notes: N ahead, M behind its remote`. The notes folder and its remote both
  have commits the other lacks, so a push is rejected until they are merged.
  This usually means another writer (Obsidian Git, a sync script, another
  machine) pushed while this machine was not pushing (`push = false`) or its
  pushes failed. Run `overseer ctl notes-sync` to merge and push. To see
  first whether the merge would conflict, run `git -C <notes folder>
  merge-tree --write-tree --name-only HEAD @{u}`.
- `Notes push needs you: merge would conflict in <files>; nothing was
  changed`. Those files changed on both sides and no `notes_merge_ours` or
  `notes_merge_theirs` entry covers them. Merge by hand in the notes folder
  (`git merge @{u}`, fix the files, commit), or name the files in one of those
  keys, then run `overseer ctl notes-sync`.
- `Notes push held: ...`. See the notes folder section above: check the file
  the message names, restore it if it lost text, then
  `overseer ctl notes-sync --confirm`.
- Token status in Settings. Each token row says `set` (in the Keychain),
  `set (environment)` (only the environment variable holds one), `not set`, or
  `unknown (Keychain did not answer)` when the Keychain is locked or waiting on
  a prompt.
- Notifications not showing. Allow Overseer in System Settings > Notifications,
  and check Focus is not hiding them.

## Install (no admin rights needed)

You need the Xcode Command Line Tools (`xcode-select --install`). The full
Xcode app is not needed: GPUI is built with `runtime_shaders`.

```
git clone https://github.com/techize/overseer.git ~/overseer
cd ~/overseer
make install
```

`make install` runs `scripts/install.sh`, which:

1. installs Rust for your user if `cargo` is neither on your `PATH` nor in
   `~/.cargo/bin` (see below),
2. builds the release binary (`cargo build --release -p overseer`),
3. assembles `~/Applications/Overseer.app` with `scripts/bundle.sh` and signs it
   ad hoc (`codesign --sign -`),
4. links `~/.local/bin/overseer` to the binary inside the app,
5. installs the LaunchAgent `uk.co.techize.overseer`
   (`~/Library/LaunchAgents/uk.co.techize.overseer.plist`), which runs the
   daemon, and starts the daemon if it is not running.

It ends with a summary naming the app, the link, the agent's label and where
the logs go.

### Rust

If Rust is missing, `make install` installs it through rustup into `~/.cargo`
and `~/.rustup`, with no admin rights:

```
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --no-modify-path --profile minimal --default-toolchain none
```

Because this downloads and runs a script, you are asked first. Without a
terminal (for example from another script) `make install` stops and prints that
command instead; run it yourself, or run `OVERSEER_INSTALL_RUST=1 make install`
to let the installer do it. `rust-toolchain.toml` picks the toolchain.
`--no-modify-path` means your shell files are left alone: add `~/.cargo/bin` to
your `PATH` if you want to run `cargo` yourself.

### Environment

Sessions start with your login shell's environment: when the daemon starts it
runs `$SHELL -l -i -c` once to read it, so variables from your shell rc files
(`PATH`, `LANG`, proxies, `AWS_*`, `ANTHROPIC_*` and so on) reach Claude.
Variables that belong to a running Claude Code session (`CLAUDECODE`,
`CLAUDE_CODE_SESSION_*` and the like) are removed, and each session gets
`OVERSEER_SLOT=S<n>`. If the shell fails or takes more than 5 s, sessions get
the daemon's own environment instead and `daemon.log` says so. The agent also
records the `PATH` of the shell you ran `make install` from, which the daemon
itself uses (for example to find `claude` in `/opt/homebrew/bin`). If you
change your shell setup, run `overseer ctl restart` to pick it up; if you move
`claude`, run `make install` again.

Open Overseer from `~/Applications` in Finder or with
`open ~/Applications/Overseer.app`. Put `~/.local/bin` on your `PATH` to use the
`overseer` command.

### An isolated home

With `OVERSEER_HOME` set, the install is kept apart from the default one:

- its agent's label is `uk.co.techize.overseer-home-<hash of the path>` and its
  plist lives in `$OVERSEER_HOME/agent`, not in `~/Library/LaunchAgents`,
- the app goes to `$OVERSEER_HOME/Applications/Overseer.app` and the link to
  `$OVERSEER_HOME/bin/overseer`, not `~/Applications` and `~/.local/bin`,
- its logs go to `$OVERSEER_HOME/logs`.

So installing or uninstalling it never replaces, removes or stops the default
app and agent. `OVERSEER_APP_DIR` and `OVERSEER_LINK_DIR` choose other folders
for the app and the link, with or without `OVERSEER_HOME`. Run such an app with
`OVERSEER_HOME` set, as the summary shows; opening it from Finder would start
it without, against the default home. Its agent is not loaded at login.

Only the install is kept apart. With `OVERSEER_HOME` set and `OVERSEER_CONFIG`
unset, the daemon reads the default config file, `~/.config/overseer/config.toml`,
and Settings writes to it, so that is your real config. Set `OVERSEER_CONFIG`
(and `OVERSEER_TARGETS`) as well for a fully isolated home.

## Upgrading

```
git pull && make install
```

Running sessions are kept. Each session runs under its own small holder
process, so restarting the daemon does not end it: the new daemon reattaches
and the session goes on. The one exception is the first upgrade to a build with
holders: sessions started before it have no holder, so they end this one last
time. Each comes back on the board as resumable, and `r` on its card resumes
it. To bring them all back at once, use the board header's Resume all button
(shown while any slot is resumable) or `overseer ctl resume-all`: each slot
keeps its label and items, and the reply names each slot, with the reason for
any that could not start (it stays resumable). When such sessions are running, `make install` says which ones would end
and asks before it restarts the daemon; without a terminal it keeps the daemon.
With only held sessions or none running it restarts without asking, and when
the build has not changed it restarts nothing.

A kept session's Overseer tools follow the upgrade: after its next Overseer
tool call, once the daemon runs the new build, the session's `overseer mcp`
restarts itself onto that build and tells Claude Code its tool list changed.

- `make install YES=1` restarts without asking, even with sessions running.
- `make install NO_RESTART=1` always keeps the running daemon.

A kept daemon goes on running the old build until you restart it with
`overseer ctl restart`. `overseer ctl version` shows the app's build and the
running daemon's, and says when they differ.

## Uninstall

```
make uninstall
```

This runs `scripts/uninstall.sh`, which ends every running session (they come
back as resumable if you install again; any it cannot end are named and
`holders/` is kept), stops the daemon, removes the LaunchAgent, the `~/.local/bin/overseer` link and
`~/Applications/Overseer.app`. It leaves the state dir
`~/Library/Application Support/Overseer/` and the logs in place; delete those by
hand if you want them gone. With `OVERSEER_HOME` set it removes that home's
agent, app and link instead, and leaves `$OVERSEER_HOME` and the default
install in place.

## Daemon

- `overseer ctl status` lists the slots. Any `overseer ctl` or `overseer attach`
  command (or opening the app) starts the daemon if it is not running.
- `overseer ctl version` shows the app's version and build and the running
  daemon's, without starting one.
- `overseer ctl restart` restarts the daemon. Sessions kept by a holder survive
  it; any that would end (started before holders) come back as resumable, and
  you are asked first on a terminal. `overseer ctl restart --yes` restarts
  without asking.
- `overseer ctl stop-all` ends every session, held ones included, and stops the
  daemon. The sessions come back as resumable under the next daemon. It fails,
  naming them, if a session cannot be ended. `make uninstall` runs it.
- `overseer ctl shutdown` stops the daemon; held sessions keep running under
  their holders. The daemon then stays down until the next `overseer ctl` or `overseer attach` command or app
  launch starts it again. launchd only restarts it by itself if it crashes.
- Logs live in `~/Library/Logs/Overseer/` (`$OVERSEER_HOME/logs` for an isolated
  home): `daemon.log` (the daemon's own log), `daemon.out.log` and
  `daemon.err.log` (its stdout and stderr under launchd) and `gui.log` (the
  app). Set `RUST_LOG` (for example `RUST_LOG=debug`) to change the level; the
  default is `info`.

## Settings

`Cmd+,` (or Overseer > Settings in the menu) opens the Settings view. It shows
`config.toml`, the file the daemon reads: `$OVERSEER_CONFIG` when set, else
`~/.config/overseer/config.toml`. The app reads its terminal and editor keys
from the same file. Each key says whether its value comes from the file or is
the default; `Reset` takes a key out of the file so the default applies again.
Lists are typed as comma-separated items. `Cmd+S` saves, `Esc` closes (with
unsaved edits the first `Esc` only warns).

- Terminal keys (`terminal.font_family`, `terminal.font_size`,
  `terminal.background`, `terminal.foreground`) and `editor.name` apply in the
  app at once, open terminals included.
- Every other key is the daemon's and applies after it restarts; the view marks
  such a key `restart needed` until then. Restart the daemon in the view asks
  first when sessions without a holder would end (it names them; each comes
  back as resumable), and restarts without asking when none would, then runs `overseer ctl restart --yes`.
- The Jira token and Bitbucket token rows send a token to the daemon, which
  stores it in the Keychain. They show only whether a token is found, never
  the token itself.
- Read-only here: `brain_writer` (it has a setup checklist), `jira_command`,
  `bd_command` and `sync_command` (a typo in one of these turns a source
  off), `eod_index_command`, `eod_split_command`, `eod_target_arg` and
  `terminal.ansi` (the 16 colours). Change them in `config.toml`; Open opens
  each file that exists in your text editor. `targets.toml` is shown with the
  number of patterns the daemon read from it.

The daemon writes the file, not the app: it keeps your comments, key order and
any keys it does not know, and checks the result still loads. Editing the file
by hand while Settings is open is safe: Save refuses to write over a file that
changed since the view read it, and says to close and reopen Settings.

The About block shows the app's build and the running daemon's, and says when
they differ.

### Outward actions

| Key | Default | Meaning |
|-----|---------|---------|
| `outward_actions` | `Bash(acli jira workitem comment create*)`, `Bash(acli jira workitem comment update*)`, `Bash(acli jira workitem comment delete*)`, `Bash(acli jira workitem transition*)`, `Bash(acli jira workitem create*)`, `Bash(acli jira workitem edit*)`, `Bash(acli jira workitem assign*)`, `Bash(bb pr create*)`, `Bash(bb pr update*)`, `Bash(bb pr merge*)`, `Bash(bb pr approve*)`, `Bash(bb pr decline*)`, `mcp__*slack*__slack_send_message`, `mcp__*slack*__slack_schedule_message` | Commands and tools that send something out, in Claude Code's rule syntax: `Bash(prefix*)` matches one command of a Bash line by its start, and a tool name may use `*`. In worker slots (S1 to S6) they run only after you approve them on the board, and then without a second prompt; S0 and sessions outside Overseer are not changed. Reads such as `acli jira workitem view` are never touched. A `bb` command is matched however it is spelled: `pullrequest` is the same as `pr`, global flags such as `--workspace` and `--repository` may come before the subcommand, an approved `bb` command may run with its flags in another order, and `--help` is a read. |

The check keeps a cooperating slot on track; it is not a sandbox. If the
daemon is down or does not answer, an outward action is refused rather than
let through.

### S0 answers

| Key | Default | Meaning |
|-----|---------|---------|
| `s0_answer_secs` | `600` | Seconds S0 has to answer a blocking ask once it was typed into S0, before the ask comes to you. Twice that for one that does not block. 60 to 7200. |
| `s0_ask_secs` | `1200` | Seconds a blocking ask may wait for S0 in all, from when it was asked, so a busy S0 does not hold it. Twice that for one that does not block. 60 to 7200. |

## Jira and notes keys

These live in `config.toml`, and most show in Settings (Jira group, and Notes
group for the notes keys). They apply after a daemon restart.

| Key | Default | Meaning |
|-----|---------|---------|
| `jira_site` | `""` | Your site host, such as `demo.atlassian.net`. Set: the Jira API is used. Empty: `jira_command` (`acli`) is used. |
| `jira_email` | `""` | The account that owns the token; also the Keychain account name. |
| `jira_board` | `""` | Optional board id. With it, sprint name and dates come from Jira and `Sprints/sprint-<slug>/<KEY>-<slug>/ticket.md` is kept in the notes folder. |
| `jira_cloud_id` | `""` | Optional. Looked up from `jira_site` when empty. |
| `jql` | open sprints, assigned to you | The ticket query. |
| `ticket_pattern` | `""` | Empty: built from your Jira project keys, as `(DEMO|OPS)-\d+`. |
| `user_name` | first word of your macOS full name | The name used in prompts and messages. |
| `notes_dir` (alias `brain_dir`) | `~/Repos/2ndBrain` if it exists, else `~/OverseerNotes` | The notes folder. Overseer owns a folder only when it holds the `.overseer-notes` marker; it creates one itself only for the default `~/OverseerNotes`. |
| `eod_index_command` | `["python3", "Claude/tools/session-index.py"]` | End of day: the command, run in the notes folder, that rebuilds the session index. Cleared for an Overseer-owned folder. |
| `eod_split_command` | `["python3", "Claude/tools/day-minutes.py", "--date", "{date}", "--out", "{out}"]` | End of day: the command, run in the notes folder, that splits the day's minutes across tickets and writes them to `{out}`. Cleared for an Overseer-owned folder. Empty turns End of day off. |
| `eod_time_log` | `06-Daily/{yyyy}/{mm}-{Month}/{yyyy}-{mm}-{dd}-time-log.md` | End of day: where the day's time log is written, under the notes folder. |
| `eod_allocation_file` | `~/.jira-clockify/allocations/{yyyy}-{mm}-{dd}.json` | End of day: where the approved allocation file is written. Empty skips the allocation file. |
| `eod_target_arg` | `["--target", "{hours}"]` | End of day: added to the split command when the day's target changes; `{hours}` is the target in hours (`9`, `8.75`). Not cleared for an owned folder. |

The tokens are not config keys. Set them in Settings (Keychain) or in the
environment:

| Token | Keychain service (account = `jira_email`) | Environment variable | Scopes |
|-------|-------------------------------------------|----------------------|--------|
| Jira | `overseer-jira` | `ATLASSIAN_API_TOKEN` | `read:jira-work`, `read:sprint:jira-software`, `read:board-scope:jira-software` |
| Bitbucket | `overseer-bitbucket` | `BITBUCKET_API_TOKEN` | `read:repository:bitbucket`, `read:pullrequest:bitbucket` |

## Sprint board and open PRs

The board shows a sprint kanban under the session cards and an Open PRs panel
at the top right. All of these keys live in `config.toml` and apply after a
daemon restart.

Sprint stages. Each ticket lands in one column by its Jira status. Six keys
list the status names for a column (matched case-insensitively, after
trimming):

| Key | Default |
|-----|---------|
| `stage_todo` | Backlog, Prioritised Backlog, To Do |
| `stage_blocked` | Blocked, Waiting, On Hold |
| `stage_next` | Next, Selected for Development |
| `stage_in_progress` | In Progress, In Review, Code Review, Review |
| `stage_to_be_tested` | To Be Tested, Testing, In Testing, QA |
| `stage_done` | Done, Closed, Resolved |

- A status in none of the lists lands in In progress and the card shows the
  raw Jira status (for example `Ready for Release`).
- If a status is in more than one list, the first matching list wins, in the
  order Todo, Blocked, Next, In progress, To be tested, Done.
- After you edit a stage list and restart the daemon, a ticket whose status now
  maps to a different stage starts its time in stage from the restart.
- A ticket stays in its Jira column whether or not it has an open PR.
- The old keys `stage_waiting`, `stage_testing` and `stage_in_review` still
  load: the first two fill `stage_blocked` and `stage_to_be_tested` when the
  new key is absent, and the review names are added to In progress.
- Click a session card, or press Cmd+0 to Cmd+6, to open that session over the
  board. Cmd+Esc, the x button, or a click outside the panel closes it.
- Cmd+K, or the Cmd+K button in the board's header, opens the command
  palette from the board or a session, the terminal included. It lists the
  common moves: open a slot, message a running slot, open a slot's ticket
  folder or any open PR, go to the next waiting item, the Locks view, and
  file a bug report. Type to filter (fuzzy, on slot names, labels, ticket
  keys, branches and PR titles), Up and Down to move, Enter or a click to
  run, Esc to close. A bug report asks what happened, runs
  `overseer ctl bug-report` (with the slot's screen when you picked one) and
  opens the file it writes, to read before posting.
- End of day, in the board's header or the palette, opens today's draft. It
  says `Running the checks...` while the daemon runs the session index and
  the split script, then shows the problems (a click opens the log file or
  goes to the slot), the minutes per ticket, and the hours per epic with the
  hours `from sessions` beside each. The day's target and each epic's hours
  have - and + buttons that move them a quarter hour; changing the target
  runs the split again for it. Approve is on only when the hours make the
  target and the split worked. It writes the day's time log and allocation
  file (asking first if they exist) and shows the `jc push` command to copy;
  nothing is sent anywhere. Run again rebuilds the draft, asking first when
  you have changed the hours. Esc or Close closes it.
- Under each session card's title is one line with the ticket, the branch,
  its open PRs with their CI state, and `72% to compact`: how close the
  session is to auto-compact, as its status line reports it (Claude Code
  2.1.336 and later count it against the auto-compact window, so 100% is
  when compaction runs). Hover it for the tokens in the context and the
  window, such as `143K of 1M tokens`. It turns amber at `compact_warn_pct`
  (85 by default, 50 to 99, in the Sessions group of Settings) and red at
  95%. Before a session's first status line update it shows `ctx 42%`
  instead, estimated from the token counts in its transcript, taking the
  window to be 200K tokens until a session uses more, then 1M; the colours
  are the same.
- When a running session's status line first reaches `compact_warn_pct`,
  Overseer queues it one note: update your session note and report your
  progress now, before it compacts. The courier types it in only while the
  session is idle, never while it works or waits at a prompt. Each
  compaction starts a new session in the slot and arms the note again, so
  it comes once per compaction.
- A session that waits says why on its card, the first that applies:
  `Waiting on your yes` (a question or permission prompt is open),
  `Waiting on lock deploy:prod (S3 holds it, 12m)` (queued for a target
  another session holds, with how long it has waited), or
  `Waiting on review: demo-api #7` (a PR for a ticket it owns is open and
  not approved, or its approvals are not known). The line goes when the
  session works again. The header counts them: `waiting: 1 on your yes, 2
  on a lock`.
- The conversation pane on the right of the board shows the selected slot's
  conversation and the prompt it waits on as buttons (a plan is approved in
  the session). With the pane shown, a click selects a card and a double click
  or Enter opens it; hidden, a click opens it as before. In the reply box
  Enter sends, Shift+Enter starts a new line, and Esc stops a working slot or
  otherwise goes back to the board. Tab selects the next slot waiting on you;
  Cmd+\ hides or shows the pane. The terminal stays the source of truth: a
  send to a slot that moved on is refused (`S2 moved on, not sent`). A prompt
  open before a daemon restart is answered in the session.
- The `WAITING ON YOU` panel at the top of the board lists what waits on you,
  oldest first, one row per session: sessions that need you, sessions that
  finished with a report that asks you something (a `?`, or one that starts
  `blocked` or `question`; a plain `done` is news, not a wait), stuck
  relays, today's notices, and pull requests with a failed build, changes
  requested or new comments. It also nudges stalled work: a session idle for
  `stall_idle_mins` (30) with uncommitted changes in its folder (never the
  notes folder, which Overseer commits itself), a pull
  request with no push, comment or build change for `pr_quiet_hours` (24),
  and a slot whose branch is more than `behind_main_commits` (20) commits
  behind the remote's main branch as last fetched (Overseer never fetches).
  Each is off at `0` and clears when its condition does. A new session in a
  slot (not a resume) clears its notices, except session-log ones, and a
  key that answers a permission prompt in the terminal or the pane ends that
  slot's wait at once. The Dock icon shows
  the count. Click a session row to open
  it; a pull request row opens the PR and marks it seen, as clicking it in the
  Open PRs panel does. The x on a hovered row dismisses it, also from the
  Dock count, until it changes: a new occurrence or a new text brings it
  back. `overseer ctl attention` prints the same list (`--json` for scripts,
  `--all` to list dismissed rows too).
- The `NEEDS YOU` list under it shows the drafts slots
  asked you to approve with the `request_approval` tool before an
  outward-facing write (a ticket comment, a chat message, a merge, a deploy
  step): slot, age, title, then `To:` (where it goes), `Notifies:` (who is
  notified) and the exact commands the slot will run, with `{text}` where
  the approved text goes, then the draft (click a long one to see it all).
  Check the commands: they are what runs, so a wrong ticket key or an extra
  reviewer shows there. Approve, Skip, or Edit to change the text and Send
  it; the row leaves at once and the answer is typed into that slot as a
  relay. An approved command then runs in that worker slot with no second
  prompt, once, within 15 minutes of the slot reading the answer, and its
  timeline says `Ran approved #7: DEMO-12 comment`. An outward action (see
  `outward_actions` below) a worker runs without an approval is refused and
  the worker is told to put it on the board. The approved text is written
  to `approvals/<id>.txt` in the state folder, readable only by you, and
  the command reads it from there, so your edits are what goes out. Until the slot
  takes it (a working slot gets it when its turn ends), a line under the
  list says so: `S4: Approved: ... Queued 1m: session is working`. A slot whose session ends drops its requests.
  `overseer ctl approvals` lists them, `overseer ctl approve <id>` (with
  `--edit <text>`) and `overseer ctl skip <id>` answer them.
- S0 answers first (#244). A worker asks S0 with the `ask_s0` tool (what
  next, which approach, missing context, ownership) instead of waiting in
  its terminal. S0 answers with `answer_slot`, naming its source in one
  line, and the answer is typed into the slot. When only you can decide,
  when the sources disagree, or when the ask is about scope (Jira
  sub-tickets or acceptance criteria), S0 sends it on with
  `escalate_to_user`: it shows in the same list as one row with the slot,
  the ticket, what the slot needs, what S0 checked and S0's default.
  Reply types your answer in (tick `S0 should look here` to send it to S0
  as a pointer instead; not for a scope ask, which S0 cannot answer), Go
  with yours takes S0's default, and on an idle pickup Leave idle types
  nothing in and leaves the slot be until it next does something. An ask S0
  does not answer in time (`s0_answer_secs` after it was typed into S0,
  or `s0_ask_secs` after it was asked, twice that for an ask that does not
  block) and every ask while S0 is not running comes to you the same way.
  These rows count in the Dock badge but not in the panel above.
  `overseer ctl ask list` prints the open asks and those with you (`--json`
  for scripts), `overseer ctl ask answer <id> <text>` answers one as you,
  even while it is still with S0, and `overseer ctl ask dismiss <id>` closes
  an idle pickup or a context ask with nothing typed in, as Leave idle does.
  S0 may also answer an idle pickup or a context ask with `notify_session`
  to the slot; its message is the answer and is logged as one.
- Every ticket a slot starts on begins with ten kickoff steps (ownership,
  outside context, prep, done checks, outward actions, targets, scope, go,
  In Progress, worktree), shown on the slot card as `kickoff 3/10 prep`.
  It runs in a detached worktree at the remote's main branch, or on the
  ticket's branch when one exists, and Overseer asks S0 for outside
  context (Slack threads, meeting notes, the journal, the ticket's
  comments) as it starts. At step 8 the slot calls `request_go` and its
  kickoff card joins the list: the plan, how it will check it is done,
  the approvals it expects, its targets (held or queued), any split, and
  the In Progress move with its exact commands and comment. Go approves
  the move and puts the worktree on the ticket's branch (the next free
  name when it is taken); Edit comment does the same with your text; Go,
  keep in To Do skips the move; Steer sends the slot back to step 8 with
  a line from you; Cancel kickoff drops the card, its move and any unused
  passes. A slot with an unfinished kickoff takes no new plan entry until
  it finishes or S0 cancels it with `cancel_kickoff`, and its `git push`
  is refused until go. A kickoff is cancelled when the slot's session
  ends or a plan entry starts the slot afresh.
- A worker that ends its turn and stays idle for a minute, with nothing
  waiting on anyone, is picked up: Overseer asks S0 why, with the slot's
  last message, its last progress and its kickoff step. S0 steers it,
  hands out new work, leaves it idle on purpose, or sends it on to you.
  A slot picked up three times in 30 minutes without new progress comes
  to you as off track. Each card says why its slot is idle, for example
  `waiting on S0 (ask #7, 2m)` or `done, PR #44 up`; while S0 holds it the
  badge says `Waiting on S0` rather than `Your turn`.
- The `S0 DECISIONS` section below the list folds open to every answer S0 (or
  you) gave today, newest first: time, slot, question, answer, source and
  who answered. Overrule sends a correction to the slot and marks the
  line; it is off for a slot that has ended.
- The `Today` panel sits below it and folds to one line, `Today: no gaps`
  or `Today: 2 gaps`, with a line per session naming its gaps' times. Click
  the line to open one bar per session on a shared
  time axis: green is covered by a session log, red is a stretch of more
  than 10 minutes with no log entry (only once the stretch has ended), grey
  is time not logged yet, in a stretch still running or one too short to
  need a log, and a thin line is a
  long wait for you, which is not counted as work. A session carried over
  from yesterday starts at midnight, and its time before the first logged
  work of the day counts as a wait, not a gap. S0, the coordinator, keeps no
  session note, so its time is never a gap and it gets no session-log
  notices. Hover a bar for its times
  and the log that covers it; click a row to open that session. The panel
  is hidden until a session has run today. `overseer ctl timeline` prints
  the same day as text.
- `overseer ctl eod` prints the end-of-day draft (`--target <hours>` for a
  long day, `--json` for scripts).
- Claude slots report their cost, tokens and active time to the daemon over
  OpenTelemetry, on a local port only. `overseer ctl usage` prints them per
  day and per ticket (`--days <n>`, default 7). The end-of-day draft lists
  today's cost per ticket, and once the sprint start is known each sprint
  card shows the ticket's cost since then, with active minutes and tokens in
  its hover card. If your own environment or
  Claude settings already set up telemetry, Overseer leaves it alone; the
  Settings switch `slot_telemetry` turns it off.
- When a slot's session ends (it exits, is stopped, or you decline to resume
  it), Overseer releases every item it owned and logs it, and drops a status
  request it never answered. The next plan or ticket click finds those items
  free. A resumable slot keeps its items until you resume or decline it.
- A worker session's panel has an Owns box listing the items it owns. Each row
  shows the key and status, then the title on up to two lines. Click the row
  (not Release) to open the item's detail in place of the panel boxes, with
  Back, the key and Refresh at the top. The detail is fetched when you open it
  and cached in the daemon for 5 minutes per key; Refresh skips the cache,
  keeps the text on screen and shows `Refreshing...`. A body longer than 40
  lines shows its first 40, and Show all appears only then. If a fetch fails,
  the last good copy stays and the error shows in orange above it; with no
  good copy, the error shows along with the cached fields and the first
  paragraph of the item folder's `00-PROJECT-OVERVIEW.md`. Sessions,
  including S0, get the same lookup from the `get_item_detail` MCP tool (`key`,
  and `refresh` to skip the cache).
- Click a ticket card to open its session, or to start one in a free slot.
  Cmd+click opens its ticket folder, and hovering shows its details. A click
  on a Done card still opens its folder. A PR row with a session chip opens
  that session, and Cmd+click on any PR row opens it in the browser.
- Drag a ticket card onto a free slot's card (S1 to S6, with no session) to
  start it there in its own worktree. A confirm card shows the repo (Left and
  Right pick another from `pr_repos` and the repos slots work in; the last one
  used comes first), the branch (`demo-12-short-title`, with `-2` and so on
  when that name or its folder is taken), the worktree path under
  `worktree_root` and the brief. Nothing happens until Start; Cancel or Esc
  leaves the board as it was. A busy slot refuses the drop and the status
  line says why ("S2 is running DEMO-7"). The brief comes from
  `roles/start.md` in the state folder, which you can edit; it tells the
  session to read the full ticket, description and acceptance criteria,
  before it starts.
- A running session waiting for its next prompt shows Your turn. The header
  counts the `WAITING ON YOU` rows, so the two agree: prompts and questions
  as "1 need you", the rest as "2 your turn".
- The header ends with each work source, its count and the time of its last
  good read (`jira 12 14:02 · beads 133 14:05`), so a stale source shows. A
  source whose last read failed says why and since when its items are from
  (`jira: HTTP 401 (last 13:40)`), and the line turns orange. The daemon reads
  each source on its own timer (`jira_poll_secs`, `beads_poll_secs`,
  `pr_poll_secs`); Refresh beside the line reads them all now and shows
  `Refreshing...` until they are done.
- Pace needs `sprint_start` (a date like `2026-11-09`) and `sprint_days`
  (default 10). Without `sprint_start` the pace marker and the pace warning
  are hidden. The kanban is hidden when there are no sprint tickets.

PRs from Bitbucket. With a Bitbucket token saved (see "Pull requests from
Bitbucket" above), the PR source calls `https://api.bitbucket.org/2.0/`
itself: each `pr_repos` folder's Bitbucket remote names its repo, and
`pr_workspace` lists the workspace's repos. `pr_command` and
`pr_repos_command` are then not used. Without a token, the PR source runs
`bb` once in each folder listed in `pr_repos`, so each folder must be a clone
`bb` understands (for example `~/Repos/demo-api` and `~/Repos/demo-web`).

| Key | Default | Meaning |
|-----|---------|---------|
| `pr_repos` | `[]` | Repo folders to poll. Empty turns the PR source off. |
| `pr_command` | `bb pullrequest list --state open --output json` | Command run in each repo folder when no Bitbucket token is saved. |
| `pr_poll_secs` | `300` | Seconds between polls. |
| `pr_author` | `""` | Empty shows every open PR in those repos; otherwise only that author's. |
| `ai_reviewers` | `[]` | Bitbucket accounts (nickname, display name, account id or uuid) whose approvals count as AI reviews. Anyone else counts as human. |
| `pr_workspace` | `""` | A Bitbucket workspace whose repos are found and polled. Empty turns this off. |
| `pr_project` | `""` | Only repos in this Bitbucket project key. Empty means the whole workspace. |
| `pr_active_days` | `30` | Only repos updated in this many days are polled. `0` polls every repo. |
| `pr_repos_command` | `bb repo list --workspace {workspace} --output json` | Lists the workspace's repos when no Bitbucket token is saved; `{workspace}` is replaced by `pr_workspace`. |

A PR links to a ticket when its title or branch name matches `ticket_pattern`
(for example `DEMO-12` in `DEMO-12-fix-login`). If one repo fails, the
other repos' PRs still show and the PR source message names the failing repo.

Whole workspace. Instead of listing folders, set `pr_workspace` (for example
`demo-ws`) and the daemon finds the repos itself. It lists the workspace's
repos (through the API, or by running `pr_repos_command` without a token),
keeps the repos updated in the last `pr_active_days` days (a repo with no
update time is kept), and reads each one's open PRs: through the API, or by
running `pr_command` with `--repository demo-ws/<repo>` added, from `/`, so no
clone is needed. Set `pr_project` to list only that project's repos (without a
token, `--project <key>` is added to the repo list). The repo list is read
again once an hour; if a read fails, the last good list is kept and the PR
source message shows `repos: <error>`. `pr_repos` and `pr_workspace` can both
be set: repos from both are polled, and a folder whose name matches a
workspace repo is polled once, from the folder. The PR source is off only when
both are empty.

This costs one Bitbucket call per active repo per poll, plus one repo list an
hour, and Bitbucket limits API calls per hour. With many active repos, raise
`pr_poll_secs` or set `pr_project` (or lower `pr_active_days`).

## Emergency fallback: `overseer attach`

If the app will not open, you can still reach a session from any terminal:

```
overseer attach 3
```

This mirrors S3 in the current terminal. Press `Ctrl-]` to detach; the session
keeps running.

## Development

```
make build
make test
make lint
cargo run -p overseer
```

Tests run against a temporary `OVERSEER_HOME`, so they never touch the installed
daemon.

To ship a round of pull requests:

```
scripts/ship.sh --install 81 82
```

It merges each PR at the commit its checks ran on and deletes its branch,
stopping at the first one that is not open, has checks failing or still
running, or conflicts with `main` (it names those left to ship). With
`--install` it then puts the checkout on `main` (a worktree only, never the
main checkout), runs the workspace tests and, when they pass, installs.

When the hosted macOS runners are slow to pick up a job, run CI's checks on
this Mac instead:

```
scripts/local-ci.sh 81
```

It checks out the PR's head commit in a throwaway worktree, runs the steps in
`.github/workflows/ci.yml` (fmt, clippy, the workspace tests) and posts the
result to that commit as the `local-ci` status. `--no-post` only runs them.
The output goes to a log it names at the end.
