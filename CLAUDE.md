# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

This is a fork of [larpcity/larp](https://github.com/larpcity/larp) with an agent loop on top. larp's own rules are in [AGENTS.md](AGENTS.md) and [CONTRIBUTING.md](CONTRIBUTING.md); they apply here in full. This file adds what the fork needs.

## The fork and upstream

- `origin` is this fork; `upstream` is larpcity/larp. Every issue, PR, label and comment of the agent loop is in the fork.
- **Sessions only read upstream.** `gh issue view`, `gh issue list`, `gh pr list`, `gh pr view`, `gh search` and `gh api -X GET` with `-R larpcity/larp` are fine and expected (to find prior work before doing it twice). Nothing is written there: no comment, issue, PR, label or reaction. What is worth sending upstream, a person sends by hand. The guard blocks writes that name larpcity/larp, and `run.ps1` pins `GH_REPO` to the fork, because `gh` prefers a remote named `upstream`.
- larp's backlog is issue `#2714` (open issues grouped into fixes) and `#2704` (PRs to review or rebase) on larpcity/larp. Read them before choosing or planning work.
- `main` follows upstream's `main`. A person brings upstream in when they choose.

## If you were asked to follow this repo's instructions

Run these two commands, in this order, from the repository root:

```powershell
powershell -ExecutionPolicy Bypass -File scripts/agents/setup.ps1
powershell -ExecutionPolicy Bypass -File scripts/agents/run.ps1
```

- `setup.ps1` is one-time: it checks the `gh` and `claude` logins, creates the labels (safe to repeat), and writes this PC's `station.toml` (game path, runtime folder, hardware, station id).
- `run.ps1` is the loop: it asks GitHub for work by label, picks the most urgent item this PC may do, starts the right agent from `.claude/agents/` on it, and repeats until nothing is left, then stops. It resets its checkout before every job, so it runs in a worktree of its own (see "The guard").
- If a login is missing, tell the human the exact command to run (`gh auth login` or `claude`, whichever the script named) and stop. Do not try to log in for them.

The labels and the state machine are explained in [docs/agents/workflow.md](docs/agents/workflow.md); what comes next is in [docs/roadmap.md](docs/roadmap.md).

## The portability rule

> Instructions, agent definitions, scripts, test scenarios and CI live in the
> repository. Anything about one PC lives in the gitignored `station.toml`,
> which `scripts/agents/setup.ps1` writes on each machine: the game path, the
> hardware and the station id. Never write a path, user name or hardware model
> into a tracked file. Every test result records the hardware it came from,
> and speed is only ever compared on the same PC.

The one place hardware is named is [docs/tested-setups.md](docs/tested-setups.md), a table written from station reports.

## Game data

Nothing from the game is ever stored in this repository or posted to GitHub: no assets, shader dumps, decompiled code, extracted tables, screenshots, captures or strings from the executable (larp's AGENTS.md section 1 says the same). **A PR or issue comment is publishing**, the same as a commit. Reports posted there are text only, hold no game strings, and show user-profile paths as `~`. Logs and screenshots stay on the PC (`agent-runs/logs/`, larp's `logs/`).

## Protected branches and branch flow

Never push to, commit on, check out for writing, or force-push `main`, `staging` or `agents/next`. Only `cargo xtask agents merge` merges, only into `agents/next`, only by squash; no AI runs `gh pr merge`. A guard hook (`.claude/settings.json`) blocks these commands, so do not look for a way around it; if a task seems to need one, comment on the issue and set `status:needs-human`.

```
upstream main ──(a person syncs)──▶ main ──(starting point)──▶ agents/next ◀── <type>/<issue>-<slug>   (script merges)
                                                                    │
                                                                    └── PR at each good point ──▶ staging   (human merges)
                                                                                                      │
                                                         a person sends what is worth it upstream, by hand, as its own PR
```

### The guard

Every Claude session here runs `.claude/settings.json`'s hook before each Bash, PowerShell, Edit and Write call. It calls `agent-runs/bin/xtask-guard.exe` (built by `run.ps1` from `origin/agents/next`, outside any branch's files), falls back to `scripts/agents/guard-hook.sh`, and blocks the call when neither is there. It blocks, for everyone: pushes to and changes of the protected branches, force pushes, merges, approvals, GraphQL mutations, and any `gh` write that names larpcity/larp. For loop agents (`run.ps1` sets `VICTORY_AGENT=1` and the agent's name in `VICTORY_AGENT_NAME`; the names are kept from the tool's first home) it also blocks: edits to the guard, `xtask/`, the root `Cargo.toml`, `Cargo.lock`, `rust-toolchain.toml`, `.cargo/`, `.githooks/`, `scripts/agents/` and `station.toml`; `git switch`/`git checkout` except `-c <type>/<n>-<slug> origin/agents/next` or an existing `<type>/<n>-<slug>` branch; pushes of anything but the current agent branch, and deletes; deleting or moving issues and labels; and the station runner's and the reviewer's markers. The merge gate hands a PR that changes those files, `.github/` or `.claude/` to a person.

`run.ps1` runs in a worktree of its own (`git worktree add --detach ..\larp-agent-loop origin/agents/next`), never in a checkout a person works in: before every job it puts that checkout back at `origin/agents/next` with `git reset --hard` and `git clean -fd` (ignored files such as `station.toml` and `agent-runs/` stay), and it stops when there is no work.

Comments from loop agents: write long comments to `agent-runs/<agent>-<n>.md` (gitignored) and post them with `--body-file agent-runs/<agent>-<n>.md`; `--body-file -` (stdin) is blocked, because its text cannot be checked.

**What it does not stop (accepted risk).** Agents run under the owner's account, so the guard and the tool lists are the only limits, and the guard prevents accidents rather than being a security boundary. `cargo build`, `cargo test` and the station run execute code an agent wrote as the same Windows user, with the owner's GitHub and Claude credentials in reach, and the Read tool is not limited. Keep secrets you do not want an agent to reach off this PC's account.

## Build and test

larp's CI, which every PR passes before it leaves draft:

```powershell
cargo test --workspace --locked
cargo test -p larp-gpu --lib legacy_windows_blobs_are_ignored_and_incomplete_identity_reuses_only_memory
cargo check --workspace --features diagnostics --locked
cargo test -p larp-shader --features diagnostics --locked
cargo build --release -p larp --locked
```

The agent tooling is its own crate outside larp's workspace: `cargo xtask <command>` (alias in `.cargo/config.toml`), tested with `cargo test --manifest-path xtask/Cargo.toml` and `cargo clippy --manifest-path xtask/Cargo.toml --all-targets -- -D warnings`.

To run a source build in place, `target\release\` needs `D3D12\` and `dlss\` beside `larp.exe` (README, "Running a source build in place"); the station runner copies them from `runtime_dir` in `station.toml`.

## Commits and branches

Conventional Commits for every commit and every PR title (squash merges use the title): `<type>(<scope>)!: <summary>`.

- Types: `feat`, `fix`, `perf`, `refactor`, `test`, `docs`, `ci`, `build`, `chore`, `revert`.
- Scope is optional and lowercase (a crate name without `larp-`, `xtask`, `agents`, `scripts`). The summary starts lowercase, has no trailing full stop, and the whole first line is at most 72 characters.

Branch names are `<type>/<slug>`; agent branches are `<type>/<issue>-<slug>` and start from `agents/next`.

## What a change needs (larp's rules)

- One focused change per PR, linked to an issue with a reproduction, log evidence or a profiled hotspot.
- No new `LARP_*` switch unless the PR says how it becomes the default or goes away.
- Perf, shader and GPU changes carry before/after numbers measured on the same PC.
- A regression test for every fix.
- The PR body names its `goal:*`, its cache impact (`Cache: NONE`, `PARTIAL` or `FULL`) and its net cost.
- larp's hard invariants (AGENTS.md section 1) hold.

## How agents report

Every comment an agent posts on an issue or PR starts with `<!-- agent:<name> -->` (for example `<!-- agent:reviewer -->`) and ends with the station fingerprint id. The router reads these markers to know who has spoken. Two markers carry a commit: the station runner's report (`<!-- agent:station-run sha=<head> -->`) and the reviewer's verdict (`<!-- agent:reviewer sha=<head> verdict=approve -->` or `verdict=changes`); the merge gate trusts only those for the PR's current head, and the guard lets no other agent post them.

**The claim and the station id.** Before an agent starts, the loop claims the item for this PC: `status:in-progress` and `station:<id>` on it are that claim. The loop passes the station id and the hardware id in the prompt and as `VICTORY_STATION_ID` and `VICTORY_HARDWARE_ID`. When the job ends the loop releases the claim. A run that changes no label and posts no comment counts as a failed attempt; after `worker_attempts` of them the item goes to `status:needs-human`.
