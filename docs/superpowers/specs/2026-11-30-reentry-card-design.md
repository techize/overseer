# Re-entry card design

## Intent

The user works several slots at once. Before answering a slot's question they read its last few entries and check which files were edited, not what the edits were. Then they add what they know about the systems and decide whether it is safe or whether they need to ask more. The slow part is switching contexts in their head: when they move to a slot they have to remember what it is doing and what it did last.

The re-entry card puts that on screen. It shows what happened in a slot since the user last looked, so they can pick the slot back up without rereading its transcript.

## Goals

- Facts first. The card's base is a factual list built from what Overseer already records: files edited (names only), commands run, environments touched, side-agent remarks, and the current Ask.
- A summary on top, from two sources the user can tell apart:
  - the session's own "doing / next" self-report;
  - an independent two-line summary from a cheap model (Claude Haiku 5.5).
- It shows where the user re-enters a slot: at the top of the conversation pane and on each entry in the waiting list.

## Non-goals

- Diffs. The card names files, the way the user reviews today.
- Summaries for slots that are not waiting on the user.
- Using the Haiku summary for anything automated. It is for the user's eyes only.

## Anti-goals

- A summary that reads like a fact. Haiku and self-report lines are always labelled and timestamped, and the facts never come from a model.
- Overseer handling an API key.
- A summary run that can act, call tools, or look like a slot to the rest of Overseer.

## Constraints

- Public repo: invented names only in code, tests and docs.
- No em dashes in any text.
- Haiku runs through `claude -p --model claude-haiku-5-5`, using the user's existing Claude Code sign-in.

## Approaches considered

1. **Facts only.** Cheapest and always right, but the user still has to piece the story together from a list.
2. **Session self-report only.** Free, but the session reports on itself, can go stale, and is skipped when a session forgets.
3. **Facts plus self-report plus an independent Haiku summary (chosen).** The user asked for both summaries. Each checks the other: when the session's account and Haiku's account of the same facts disagree, that is a signal to look closer.

Running Haiku through the Anthropic API directly was ruled out because it needs a key Overseer would have to store.

## Decided

Card layout, top to bottom:

```
S3  DEMO-412  Rightsize demo-api requests          asking 2m
Haiku    Lowered UAT CPU requests to p95 of 14 days; now wants
         a scoped UAT sync to test before touching prod.      (09:58)
Session  "UAT values done, syncing to verify"          (09:52, stale: 2 edits since)
Since you looked (09:40)
  edited   charts/demo-api/values-uat.yaml, values-prod.yaml
  ran      kubectl top (uat), argocd app diff demo-api-uat
  touched  UAT
  applied  argocd app sync demo-api-uat
  side agent  reviewer: "prod limit below p99 on Mondays"
Asking  Sync demo-api-uat (scoped)?
```

- **"Since you looked"** starts at the last time the user had that slot open in the conversation pane for at least 3 seconds; slots passed over while moving the selection do not count. A slot the user has never opened starts at the slot's start.
- **Touched and applied** cover every command since the last look, not only the ones listed. `touched` names the environments (TEST, UAT, PROD) that infrastructure commands named; `applied` lists the commands the lock matcher sees write to a shared target. Each line shows only when there is something to show; the card never claims that nothing was applied.
- **Self-report:** the worker role asks each session to call `report_progress` with "doing / next" before it asks the user anything. The card marks the line stale when edits or commands came after it.
- **Haiku runs:** when a slot starts waiting on the user, and when the user opens a slot that has new activity since its last summary. At most one run per slot at a time, a 30 second timeout. On failure or timeout the card shows the facts and the self-report, with no Haiku line.
- **Haiku input:** the factual list plus the last few transcript turns, never the whole transcript. No tools, and outside Overseer's hooks and role.
- **Haiku output:** two lines at most, labelled Haiku and timestamped.
- A setting turns the Haiku line off.

## Left to the builder

- Where the facts are collected (daemon or GUI) and how they are stored.
- How "last looked" is recorded and persisted.
- The exact prompt sent to Haiku and how many transcript turns go in.
- Card styling within the existing panes.
