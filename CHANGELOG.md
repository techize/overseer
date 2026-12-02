# Changelog

## 1.0.0 (2026-12-02)

The first release. Overseer is a macOS app, a GPUI window plus a background
daemon, for running and watching Claude Code sessions.

### Sessions

- The daemon runs up to seven Claude Code sessions. S0 is the coordinator and
  S1 to S6 are workers, one per ticket, each in its own git worktree.
- Each session runs under its own holder process. Quitting the app, or
  restarting or upgrading the daemon, does not end it.
- A session that did end comes back on the board as resumable, and `r`
  resumes it.
- `overseer attach N` mirrors a session in any terminal if the app will not
  open.

### The board

- Session cards, a sprint kanban by Jira status, and an Open PRs panel that
  reads Bitbucket.
- PR rows show approvals and mark a PR `ready` when it has enough of them.
- The conversation pane shows a selected session's conversation. You can reply
  to it and answer its questions from there.
- The re-entry card on each slot sums up what the session did since you last
  looked: files edited, commands run, environments touched, side agents'
  remarks, the session's own progress report and a short Haiku summary. It is
  kept across daemon restarts.

### Settings and setup

- Settings (`Cmd+,`) edits `config.toml`, the file the daemon reads. The Jira
  and Bitbucket tokens are saved in the macOS Keychain.
- A notes folder for journals, session notes and sprint files, with its own
  local git history when Overseer creates it.
- `make install` builds the app and installs the daemon as a LaunchAgent.
  It works without admin rights and offers to install Rust if it is missing.
- `overseer ctl` covers status, version, restart, shutdown, stop-all, card and
  events.
