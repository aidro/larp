//! The agent automation: `cargo xtask agents <command>`. See
//! `docs/superpowers/specs/2026-11-27-agent-automation-design.md`.

pub mod bootstrap;
#[cfg(test)]
mod docs_check;
pub mod github;
pub mod guard;
pub mod labels;
pub mod merge;
pub mod release;
pub mod report;
pub mod route;
pub mod scenario;
pub mod station;
pub mod station_run;
pub mod tools;

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use clap::Subcommand;
use github::Gh as _;

#[derive(Subcommand)]
pub enum Cmd {
    /// Create or show this PC's `station.toml`; with `--refresh`, read the
    /// hardware again (done on every run).
    Station {
        #[arg(long)]
        refresh: bool,
        /// The game's folder (else `LARP_GAME_DIR`, else the one already in
        /// `station.toml`).
        #[arg(long)]
        game_dir: Option<PathBuf>,
        /// The folder with larp's runtime files (`D3D12\`, `dlss\`, `fsr\`),
        /// such as a FULL release package's `bin` (else the one already in
        /// `station.toml`).
        #[arg(long)]
        runtime_dir: Option<PathBuf>,
    },
    /// The `--allowedTools` value for an AI agent's headless run (from its
    /// `.claude/agents/<agent>.md`).
    AllowedTools { agent: String },
    /// Claude Code's PreToolUse hook (see `scripts/agents/guard-hook.sh`).
    Guard,
    /// Git's pre-push hook (see `.githooks/pre-push`); git passes the remote
    /// and its URL.
    PrePush {
        remote: Option<String>,
        url: Option<String>,
    },
    /// One-time GitHub setup by an admin: labels, the `agents/next` and
    /// `staging` branches, rulesets. `--dry-run` prints the changes only.
    BootstrapRepo {
        #[arg(long)]
        dry_run: bool,
    },
    /// Merge a PR into `agents/next` if the gate passes (run by `run.ps1`,
    /// never by an AI); updates a stale branch instead, or says why not.
    /// Exit code 5: the PR waits (CI, an update, the reviewer or a station
    /// run), not a failure.
    Merge { pr: u64 },
    /// Succeeds only if `git diff --name-only <base>..<head>` is test code only.
    TestOnly { range: String },
    /// Run the scenarios on a PR's head (and on `agents/next`'s, unless this
    /// hardware has a cached base) and post the report as a PR comment (run by
    /// `run.ps1`, never by an AI). Stations only.
    StationRun {
        /// The PR; not with --local.
        #[arg(required_unless_present = "local", conflicts_with = "local")]
        pr: Option<u64>,
        /// The current checkout's HEAD: no worktree, no base, nothing posted.
        #[arg(long)]
        local: bool,
        /// Print the report instead of posting it.
        #[arg(long)]
        dry_run: bool,
    },
    /// At a good point: write `agent-runs/release-facts.json` and check that
    /// every scenario passed on a station at `agents/next`'s head (exit code
    /// 4: not ready, said on the open staging PR). With `--publish`: open or
    /// update the staging PR from `agent-runs/staging-pr.md`. Run by
    /// `run.ps1`, never by an AI.
    Release {
        #[arg(long)]
        publish: bool,
    },
    /// Take this station's claim off an item when its job is done (run by
    /// `run.ps1`, never by an AI). With `--failed <agent>` the run also counts
    /// as a failed attempt against the `worker_attempts` budget.
    ReleaseClaim {
        number: u64,
        #[arg(long)]
        failed: Option<String>,
    },
    /// Print what a job can change on an item (its labels but the claim's, its
    /// comment and review counts) as one line; `run.ps1` compares it before
    /// and after a run. Read-only.
    Snapshot {
        number: u64,
        #[arg(long)]
        pr: bool,
    },
    /// Pick and claim this PC's next job; prints it as JSON. Exit code 3:
    /// nothing to do.
    Next {
        /// Treat this as a good point (`run.ps1 -Release`).
        #[arg(long)]
        release: bool,
        /// Only read: print the job without claiming it, and say what would
        /// be escalated instead of labelling it.
        #[arg(long)]
        dry_run: bool,
    },
}

/// `next`'s exit code when there is no work.
pub const NO_WORK: i32 = 3;

fn next_cmd(root: &Path, release: bool, dry_run: bool) -> Result<()> {
    let station =
        station::load(root)?.context("no station.toml: run scripts/agents/setup.ps1 first")?;
    let gh = github::RealGh;
    let repo = github::repo_name(&gh)?;
    let mut items = route::items_from_json(
        &gh.json(&[
            "issue",
            "list",
            "--state",
            "open",
            "--limit",
            "200",
            "--json",
            "number,labels,updatedAt,comments",
        ])?,
        false,
    );
    items.extend(route::items_from_json(
        &gh.json(&[
            "pr",
            "list",
            "--state",
            "open",
            "--limit",
            "200",
            "--json",
            "number,labels,updatedAt,isDraft,headRefName,headRefOid,baseRefName,statusCheckRollup,comments",
        ])?,
        true,
    ));
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let good_point = release::good_point_now(&gh, &repo, &station.budgets, release)?;
    match route::select_job(&gh, &repo, items, &station, now, good_point, dry_run)? {
        Some(job) => {
            println!("{}", serde_json::to_string(&job)?);
            Ok(())
        }
        None => std::process::exit(NO_WORK),
    }
}

pub fn run(root: &Path, cmd: Cmd) -> Result<()> {
    match cmd {
        Cmd::Station {
            refresh,
            game_dir,
            runtime_dir,
        } => station_cmd(root, refresh, game_dir, runtime_dir),
        Cmd::AllowedTools { agent } => tools::run(root, &agent),
        Cmd::Guard => guard_cmd(root),
        Cmd::PrePush { .. } => pre_push_cmd(),
        Cmd::Merge { pr } => {
            let gh = github::RealGh;
            let repo = github::repo_name(&gh)?;
            match merge::merge(&gh, &repo, pr)? {
                merge::Outcome::Merged(done) => println!("{done}"),
                merge::Outcome::Human(why) => {
                    println!("not merged, handed to a person (status:needs-human): {why}")
                }
                merge::Outcome::Wait(why) => {
                    println!("waiting: {why}");
                    std::process::exit(merge::WAIT);
                }
            }
            Ok(())
        }
        Cmd::StationRun { pr, local, dry_run } => station_run::run(root, pr, local, dry_run),
        Cmd::TestOnly { range } => merge::test_only_range(&range),
        Cmd::Release { publish } => release::run(root, publish),
        Cmd::Next { release, dry_run } => next_cmd(root, release, dry_run),
        Cmd::ReleaseClaim { number, failed } => {
            let station = station::load(root)?
                .context("no station.toml: run scripts/agents/setup.ps1 first")?;
            let gh = github::RealGh;
            let repo = github::repo_name(&gh)?;
            route::release(&gh, &repo, number, &station, failed.as_deref())
        }
        Cmd::Snapshot { number, pr } => {
            println!("{}", route::snapshot(&github::RealGh, number, pr)?);
            Ok(())
        }
        Cmd::BootstrapRepo { dry_run } => {
            let gh: &dyn github::Gh = if dry_run {
                &github::DryGh
            } else {
                &github::RealGh
            };
            let repo = github::repo_name(gh)?;
            println!(
                "{}repository {repo}",
                if dry_run {
                    "dry run: nothing is changed; "
                } else {
                    ""
                }
            );
            let labels = labels::sync_labels(gh)?;
            println!("labels: {labels} to create or update");
            let branches = bootstrap::ensure_branches(gh, &repo)?;
            println!(
                "branches from {}: {}",
                bootstrap::START,
                if branches.is_empty() {
                    "all present".into()
                } else {
                    branches.join(", ")
                }
            );
            let body = root.join("agent-runs").join("ruleset.json");
            std::fs::create_dir_all(body.parent().unwrap())?;
            bootstrap::ensure_rulesets(gh, &repo, &body)?;
            for r in bootstrap::rulesets() {
                println!(
                    "ruleset {}: {}",
                    r["name"],
                    serde_json::to_string(&r["conditions"]["ref_name"]["include"])?
                );
            }
            Ok(())
        }
    }
}

/// The `PreToolUse` hook: Claude Code's JSON on stdin; exit 2 with the reason
/// on stderr blocks the tool call.
fn guard_cmd(build_root: &Path) -> Result<()> {
    let mut input = String::new();
    std::io::Read::read_to_string(&mut std::io::stdin(), &mut input)
        .context("reading the hook's input")?;
    let v: serde_json::Value = serde_json::from_str(&input).context("parsing the hook's input")?;
    let verdict = guard_verdict(&v, build_root);
    if let guard::Verdict::Block(why) = verdict {
        eprintln!("blocked by the guard: {why}");
        std::process::exit(2);
    }
    Ok(())
}

/// The guard's verdict on one hook input. Fails closed: input it cannot read
/// is blocked.
fn guard_verdict(v: &serde_json::Value, build_root: &Path) -> guard::Verdict {
    let closed = |why: &str| guard::Verdict::Block(format!("{why}; blocked to be safe"));
    // The session's project, not where this binary was built (worktrees).
    let root = std::env::var_os("CLAUDE_PROJECT_DIR")
        .map(PathBuf::from)
        .or_else(|| v["cwd"].as_str().map(PathBuf::from))
        .unwrap_or_else(|| build_root.to_path_buf());
    let Some(tool) = v["tool_name"].as_str() else {
        return closed("the hook input names no tool");
    };
    let ti = &v["tool_input"];
    let station = match station::load(&root) {
        Ok(s) => s,
        Err(_) => return closed("station.toml does not parse (run scripts/agents/setup.ps1)"),
    };
    let appdata = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
    let home = std::env::var_os("USERPROFILE").map(PathBuf::from);
    match tool {
        "Bash" | "PowerShell" => {
            let Some(cmd) = ti["command"].as_str() else {
                return closed("the command is missing");
            };
            let current = std::process::Command::new("git")
                .args(["rev-parse", "--abbrev-ref", "HEAD"])
                .current_dir(&root)
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
            // Unknown branch: judged as if protected.
            let current = current.unwrap_or_else(|| "main".into());
            let name = std::env::var("VICTORY_AGENT_NAME").ok();
            let ctx = guard::Ctx {
                agent: std::env::var_os("VICTORY_AGENT").is_some_and(|v| v == "1"),
                name: name.as_deref(),
                current: &current,
                repo: &root,
                game_dir: station.as_ref().and_then(|s| s.game_dir.as_deref()),
                appdata: appdata.as_deref(),
                home: home.as_deref(),
            };
            guard::check_command(cmd, &ctx)
        }
        "Edit" | "Write" | "MultiEdit" | "NotebookEdit" => {
            let Some(path) = ti["file_path"]
                .as_str()
                .or_else(|| ti["notebook_path"].as_str())
            else {
                return closed("the file path is missing");
            };
            guard::check_write(Path::new(path), &root, station.as_ref())
        }
        _ => guard::Verdict::Allow,
    }
}

/// Git's `pre-push` hook (`.githooks/pre-push`): checks the refs git resolved.
/// Enforced only inside Claude Code sessions (`CLAUDECODE`); people push as
/// they always have, with GitHub's rulesets as their limit.
fn pre_push_cmd() -> Result<()> {
    if std::env::var_os("CLAUDECODE").is_none() {
        return Ok(());
    }
    let mut input = String::new();
    std::io::Read::read_to_string(&mut std::io::stdin(), &mut input)
        .context("reading git's pre-push input")?;
    let is_ancestor = |a: &str, b: &str| {
        std::process::Command::new("git")
            .args(["merge-base", "--is-ancestor", a, b])
            .status()
            .is_ok_and(|s| s.success())
    };
    let agent = std::env::var_os("VICTORY_AGENT").is_some_and(|v| v == "1");
    if let guard::Verdict::Block(why) = guard::check_push_lines(&input, is_ancestor, agent) {
        eprintln!("blocked by the guard: {why}");
        std::process::exit(1);
    }
    Ok(())
}

/// The game's executable; its presence makes a PC a hardware station.
const GAME_EXE: &str = "game_scarlett_master.exe";

fn station_cmd(
    root: &Path,
    refresh: bool,
    game_dir: Option<PathBuf>,
    runtime_dir: Option<PathBuf>,
) -> Result<()> {
    let old = station::load(root)?;
    let s = match (old, refresh || game_dir.is_some() || runtime_dir.is_some()) {
        (Some(s), false) => s,
        (old, _) => {
            let game_dir = game_dir
                .or_else(|| std::env::var_os("LARP_GAME_DIR").map(PathBuf::from))
                .or_else(|| old.as_ref().and_then(|s| s.game_dir.clone()));
            let is_station = game_dir
                .as_ref()
                .is_some_and(|d| d.join(GAME_EXE).is_file());
            let s = station::Station {
                id: old
                    .as_ref()
                    .map_or_else(station::Station::new_id, |s| s.id.clone()),
                game_dir,
                save_path: old.as_ref().and_then(|s| s.save_path.clone()),
                replay_capture: old.as_ref().and_then(|s| s.replay_capture.clone()),
                runtime_dir: runtime_dir
                    .or_else(|| old.as_ref().and_then(|s| s.runtime_dir.clone())),
                is_station,
                rustflags: old
                    .as_ref()
                    .map_or_else(|| "-C target-cpu=native".into(), |s| s.rustflags.clone()),
                fingerprint: station::detect_fingerprint()?,
                budgets: old.map(|s| s.budgets).unwrap_or_default(),
            };
            station::save(root, &s)?;
            s
        }
    };
    let f = &s.fingerprint;
    println!("station {} (hardware {})", s.id, f.id());
    println!(
        "  {} | {} ({} MB) | {} MB RAM | driver {} | Windows build {}",
        f.cpu, f.gpu, f.vram_mb, f.ram_mb, f.driver, f.windows_build
    );
    match &s.game_dir {
        Some(d) if s.is_station => println!("  hardware station: yes (game in {})", d.display()),
        Some(d) => println!(
            "  hardware station: no ({GAME_EXE} not found in {})",
            d.display()
        ),
        None => println!("  hardware station: no (no game folder; pass --game-dir)"),
    }
    Ok(())
}
