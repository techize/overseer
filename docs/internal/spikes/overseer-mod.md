# Spike: an Overseer mod for richer session state (#187)

Claude Code mods are plugins with a hooks module that runs inside the
session. This note records what an Overseer mod could report, what it
would cost, and the decision. The prototype is in
[`overseer-mod/`](overseer-mod/): a manifest, a hooks module and a test,
checked with `claude plugin validate` and `claude plugin test` on Claude
Code 2.1.335. It was not loaded into a live slot.

## How the prototype works

- **Loading.** Overseer would add `--plugin-dir <state dir>/overseer-mod`
  to each Claude slot's argv, beside `--settings` and
  `--append-system-prompt-file`. `--plugin-dir` loads the folder for that
  session only; a non-interactive session loads it fresh.
- **Where it sends.** The mod reads `OVERSEER_MOD_URL` with `$.env.get`
  and posts JSON there with `$.http.fetch`. Without the variable it sends
  nothing, so a slot behaves the same with or without the mod. The daemon's
  OTel receiver (#184) is already a small HTTP/1.1 server on 127.0.0.1, so
  a `POST /v1/overseer` route there would be the endpoint. The daemon's own
  Unix socket speaks Overseer's framed protocol, not HTTP, so
  `$.http.fetch` with `socketPath` would need a second listener.
- **Which slot.** `$.env.get("OVERSEER_SLOT")` and `OVERSEER_RUN` work in a
  mod, so the slot and run come with each post. `$.session.info()` has no
  session id; the transcript path is sent as well.
- **What it sends.** `session.state` (`busy`, `waiting` with `waitingFor`,
  `idle`), and on the main loop's `turn.complete` the reason, the duration
  and `$.session.usage().promptCache.expiresAt`.

## What it would add, against what Overseer already has

| Detail | From the mod | Overseer today |
|---|---|---|
| Waiting on a permission prompt or a question | `waitingFor` | OSC 7501 `blocked` (permission, question, auth), Notification and PermissionRequest hooks |
| Waiting on a dialog, a goal proposal, a sandbox request or a worker request | `waitingFor` | Not told apart: the slot shows as waiting or working |
| Turn ended, and why | `turn.complete` reason: answer, aborted, refusal, error | Stop, StopFailure and Interrupt (with who stopped it) hooks; a refusal is not told apart |
| `/clear` and `/resume` | `session.load` | SessionStart `source` (#211) |
| Tool calls | `tool.run` | PreToolUse and PostToolUse hooks |
| Cost, tokens, context window, rate limits | `$.session.usage()` | Status line feed (#182) and OTel (#184) |
| Prompt cache expiry | `promptCache.expiresAt` | Nothing |

The only figure Overseer cannot get today is when the prompt cache
expires, which would let an idle slot's card say whether nudging it now
is cheap. The extra `waitingFor` kinds come next; the rest repeat what the
hooks, OSC 7501, the status line and OTel already report.

## What it would cost

- **It can be switched off.** An organization's `allowManagedModsOnly`
  stops a person's mods loading, and Team and Enterprise logins can load a
  guard that skips some user-mod hooks. Overseer has to work fully without
  it, so every figure it gives is extra, never relied on.
- **It runs as code in every slot.** A mod is not sandboxed: the module
  runs with the session's reach (network, files through `$`). Overseer
  would be shipping code into every Claude session it starts.
- **The API moves.** The mod API changes almost every release (the
  prototype's own first draft failed validation on a rule about passing
  `$`). A mod pinned to one Claude Code version needs checking on each.
- **More to keep.** A second HTTP route, a mod folder written per install,
  an argv flag, and tests run with `claude plugin test`, which the Rust
  suite cannot run (tests never run the real `claude`).

## Decision

Don't carry the mod now. OSC 7501, the hooks, the status line feed and
OTel already give the board what it shows, and the mod's main new figure,
prompt cache expiry, does not justify shipping code into every session
with an API that moves every release.

Look again if either of these comes up:

- the board wants a "cache warm for N min" hint on idle slots, and no
  other source (the status line feed, OTel) carries the expiry;
- sessions often wait on a sandbox request, a worker request or a goal
  proposal, and the board shows them as working.

The prototype stays in `overseer-mod/` as the starting point.
