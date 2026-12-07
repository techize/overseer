# Spike: Claude Code's built-in messaging for coordinator to worker (#188)

Claude Code sessions on one machine can message each other with the
`ListAgents` and `SendMessage` tools, addressed by `--name`. Overseer names
slots `S<n> <label>` and, since #176, writes `crossSessionInbound: accept`
into every slot's settings. This note compares the built-in path with
Overseer's courier for S0 to worker messages and records the decision.

It is drawn from the Claude Code docs (cross-session messaging, the tools
reference and the settings reference, as of 2.1.337) and from Overseer's
relay code. No message was sent between live slots.

## What the built-in path does

- **Delivery.** A message arrives as plain text, and the receiving Claude
  is told it came from another session. A working session reads it between
  tool calls; an idle one starts a new turn. A message cannot answer a
  permission prompt, and a slash command in it is not run. Held messages
  show as "Waiting to be delivered".
- **Who may send.** `crossSessionInbound` is `accept`, `hold` or `refuse`,
  with no list of allowed senders. Any session of the same OS user on the
  machine can reach any slot that accepts.
- **Limits.** A receiver holds at most 100 messages and queues at most 50;
  bursts are throttled per sender. There is no overall cap on messages sent
  without a user prompt.
- **`notify_when_idle`.** The sender gets one notice when the watched
  session next finishes a turn with nothing queued, or exits; at once if it
  is already idle. Only a main conversation can ask, and it lapses after 12
  hours.
- **Transport.** A Unix socket per session, named in
  `CLAUDE_CODE_MESSAGING_SOCKET` with a token. Only the first auth line is
  documented; the message format is not, and nothing calls it stable.
- **In the transcript.** Not documented: no record type or sender field a
  reader could rely on.

## Against the courier

| | Courier (`notify_session`, relays) | Built-in `SendMessage` |
|---|---|---|
| When it lands | When the slot is idle and its input box is empty; one paste for all pending relays | Between tool calls mid-turn, or starts a turn when idle |
| Who may send | S0 and the user always; a worker only to answer, or one waiting message to S0 | Any same-user session, while the slot accepts |
| Record | In the ledger, with sender, `reply_to` and delivery time | None Overseer can read |
| Board | Waiting relays show on the slot and can be dropped | Invisible to Overseer |
| Failure modes | Depends on finding the input box on screen; logs why a relay waits | Depends on the inbox socket; held messages wait silently |

The built-in path wins on one thing: a correction from S0 reaches a
working slot between tool calls instead of after its turn ends, and
without typing into the terminal. Everything Overseer relies on to keep
the team in order is the courier's: who may message whom, the record, the
board's view of what is waiting, and the reply thread.

## Decision

S0 keeps the courier for messages to workers. Built-in messages would
bypass the sending rules and leave the board blind, and the transcript and
wire formats are undocumented, so Overseer could not even show them after
the fact.

Look again if any of these change:

- the transcript records cross-session messages in a documented form, so
  Overseer can show and log them;
- `crossSessionInbound` gains a sender allow list, so a slot can take
  messages from S0 alone;
- courier deliveries often wait on a working slot when a mid-turn
  correction would have helped.

## Found on the way

`crossSessionInbound: accept` (#176) already lets any session of the same
user message any slot, workers included, outside the courier's rules. The
worker role does not tell workers to avoid `SendMessage`. Whether slots
should `hold` instead, or the role should rule it out, is a separate
question from this spike.
