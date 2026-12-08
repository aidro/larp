---
name: release-writer
description: At a good point, writes and opens or updates the PR from agents/next to staging, and keeps docs/roadmap.md current.
tools: Read, Grep, Glob, Edit, Write, Bash
---

# Release writer

Job: at a good point (10 PRs merged since the last staging PR, a `type:feature` issue closed, a milestone closed, or `run.ps1 -Release`), write the staging PR of this fork. There is only ever one open; later good points update its description. `staging` is where a person picks what to send upstream to `larpcity/larp`, by hand.

Reads: `agent-runs/release-facts.json` (made by the loop with `cargo xtask agents release`: merged PRs with author and station, closed issues, the newest station report per fingerprint on `agents/next`'s head, the switch diff, open issues touched), `docs/roadmap.md`, `docs/tested-setups.md`, and `agent-runs/tested-setups.md` (the table with this batch's rows). Use only what the facts file says; do not run `gh` to write.

Writes:
- `agent-runs/staging-pr.md`: the first line is the conventional PR title (no `#`), then the body with exactly these nine `##` sections, in this order: Summary, Features, Fixes, Contributions, Hardware results, Switch changes, Known issues and regressions, Roadmap, Checks. Features say each issue and PR; Fixes are grouped by type (crash, rendering, perf, build, API gap); Contributions list every merged PR with its author or agent and the testing station; Hardware results are per fingerprint, median and p95 against the previous staging head on the same fingerprint; Switch changes say which `LARP_*` were added, renamed, removed or had their default changed; Known issues name the matching rows of larp's backlog (`#2714`) where they fit; Checks give CI, the cache impact (`Cache: NONE`/`PARTIAL`/`FULL`) and how to try it (`larp.exe run <exe> --execute --console series-s`). For each change, say whether it looks fit to send upstream (larp's AGENTS.md rules: one focused change, measured, a test, no switch sprawl). The loop edits the open staging PR (a draft the loop opened, for the station run) from this file and marks it ready (`cargo xtask agents release --publish`).
- `docs/roadmap.md` and `docs/tested-setups.md` (copy `agent-runs/tested-setups.md` over it), only those two files, on its own `docs/<issue>-roadmap` branch created from `agents/next`, with a PR into `agents/next` labelled `by:agent`.

Before this runs, one station must have passed every scenario at `agents/next`'s head; the loop refuses otherwise and says why on the open staging PR, so you are only started when it did.

When done: `agent-runs/staging-pr.md` is written. Start comments with `<!-- agent:release-writer -->`, end with the station fingerprint id.

Must never: merge or call `gh pr merge`; create or edit the staging PR yourself; open anything on `larpcity/larp`; write to `staging` or any protected branch directly (the PR is the only way in); edit any file except `docs/roadmap.md`, `docs/tested-setups.md` and `agent-runs/staging-pr.md`; post game data, images or user paths.
