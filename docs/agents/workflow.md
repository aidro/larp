# Agent workflow

For humans: what the labels mean and how work moves. The same board serves every contributor's PC; GitHub issues, labels and pull requests are the state. Rules for agents are in [CLAUDE.md](../../CLAUDE.md); the design is in `docs/superpowers/specs/2026-11-27-agent-automation-design.md`.

## Labels

| Label | Meaning |
|---|---|
| `status:new` | Not triaged yet |
| `status:ready` | Triaged; a worker may take it |
| `status:needs-plan` | Needs the planner's plan first |
| `status:needs-info` | Waiting for information from the reporter |
| `status:needs-human` | Agents stopped; a person decides |
| `status:in-progress` | A station has claimed it (with `station:<id>`) |
| `status:needs-tests` | Draft PR waits for the test author |
| `status:needs-review` | Waits for the reviewer |
| `status:changes-requested` | Reviewer asked for changes |
| `needs-e2e` | Needs a hardware run on a station |
| `status:ready-to-merge` | Checks passed; the merge script may merge into `agents/next` |
| `type:build-break`, `type:api-gap`, `type:rendering`, `type:input`, `type:perf`, `type:crash`, `type:feature` | What kind of work it is, set by triage |
| `by:agent` | PR opened by an agent |

## State machine

```
issue opened ─▶ status:new
   triage ─▶ one type label (see above)
          ─▶ status:ready | status:needs-plan | status:needs-info | status:needs-human
needs-plan ─▶ planner posts plan ─▶ status:ready
ready ─▶ worker claims (assigns itself, station:<id>, status:in-progress)
      ─▶ branch from origin/agents/next, change, cargo test + clippy + xtask policy ─▶ draft PR
      ─▶ PR: status:needs-tests; issue: off status:ready, left alone while the PR is open
needs-tests ─▶ test author ─▶ status:needs-review     (CI runs on every push)
needs-review ─▶ reviewer ─▶ verdict=changes ─▶ worker (max 3 rounds, then needs-human)
                        └▶ verdict=approve on the head ─▶ needs-e2e if runtime crates changed, else ready-to-merge
needs-e2e ─▶ station runner on a PC with the game, once per head commit ─▶ analyst summary
          ─▶ ready-to-merge | back to worker | needs-human
ready-to-merge ─▶ merge script squashes it into agents/next and closes the issue
               (waits while CI runs; back to the reviewer if the head moved since its verdict;
                back to the station if runtime crates changed and the head has no passing run;
                needs-human if it changes the guard, xtask, root build files, .github or .claude)
good point ─▶ release writer opens or updates the PR agents/next ─▶ staging
staging PR ─▶ a human merges it
```

A claim (`status:in-progress` plus `station:<id>`) expires after 6 hours without activity and is released. Limits: 3 review rounds, 2 worker attempts per issue; after that the item goes to `status:needs-human`.

## Limits and accepted risk

The repository has no GitHub rulesets and the agents run under the owner's account, so the guard (CLAUDE.md, "The guard"), the agents' tool lists and the merge gate are the only limits. What they do not stop, and is accepted:

- `cargo build`, `cargo test` and the station run execute code agents wrote (an agent PR's head, too) as the same Windows user, with the owner's GitHub and Claude credentials in reach.
- The Read tool is not limited: a session can read files outside the repository, credentials included.

Keep anything an agent must not reach off the account the loop runs as. `run.ps1` runs in a worktree of its own and resets it to `origin/agents/next` before every job.

## What a person does

- Merge the staging PR, and any PR the merge script handed over because it changes the guard, `xtask/`, the root build files, `.github/` or `.claude/`.
- Answer `status:needs-human` items: say what to do on the issue, then set `status:ready` (or close it).
- Answer `status:needs-info` items when you are the reporter.

## Who does what

| Step | Who |
|---|---|
| triage, plan, work, write tests, review, analyse, release PR | AI agents (`.claude/agents/`) |
| station run (build, scenarios, text report) | `cargo xtask agents` on a PC with the game |
| merge into `agents/next` | `cargo xtask agents merge` (a script, not an AI) |
| merge into `staging` or `main`; send anything to larpcity/larp | people |
