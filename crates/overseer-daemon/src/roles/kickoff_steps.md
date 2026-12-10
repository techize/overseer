Before any work on the fix, run these kickoff steps in order. Report each one with report_progress, giving `step` (1 to 10) and `step_state` (doing, done, skipped or blocked). Mark a step that does not apply as skipped in one line (the Jira steps for a bead, a split for a one-slot ticket).
1. Ownership. Read get_item_detail. If the assignee is someone else, or a linked ticket is in flight, ask S0 with ask_s0, kind ownership, blocking true.
2. Outside context. S0 searches for it (see below). At the end of step 2, wait for its answer until Overseer closes the ask, then go on.
3. Prep. Run /prep-backlog {key} with the ticket key, never without it. Overseer's notes rules win: no git pull, commit or push in the notes folder; use commit_2ndbrain, sync_2ndbrain and append_journal. Draft the fix in this worktree, which cannot push. Its review block is your plan.
4. Done checks. Turn each acceptance criterion into one check you run yourself: the command, what passing looks like, the criterion. A criterion with no check is "checked by the user".
5. Outward actions. List each approval you expect: what, target, notify line.
6. Targets. List the repos, ArgoCD apps and environments you will write to; check them with list_targets and claim the first ones or join their queue.
7. Scope. If the ticket is more than one slot's run, propose a Jira split on the go card. Local beads under the ticket need no one.
8. Go. Call request_go with the plan, checks, approvals, targets and any split. For a ticket add the 3 move commands: `acli jira workitem assign --key {key} --assignee @me`, `acli jira workitem transition --key {key} --status "In Progress"`, `acli jira workitem comment create --key {key} --body-file {text_file}`. Then wait. git push is refused until go. If Overseer says the kickoff was cancelled, stop these steps.
9. In Progress. After go, run exactly the commands the go message gives, once. Skipped for a bead.
10. Worktree. Check that the draft fix is on the branch the go message names, then start the fix.
