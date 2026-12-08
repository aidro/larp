//! Repository maintenance. Run with `cargo xtask <command>`.

mod agents;
mod conventional;
mod policy;
mod switches;

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "xtask")]
struct Cli {
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Enforce the asset policy: the repository holds only small text files
    /// we wrote. Checks tracked and untracked-but-not-ignored files.
    Policy {
        /// Check only what is staged for commit (used by the pre-commit hook).
        #[arg(long)]
        staged: bool,
    },
    /// Point git at .githooks/ so every commit runs the policy check.
    InstallHooks,
    /// Check a commit message file (used by the commit-msg hook).
    CommitMsg { file: PathBuf },
    /// Check a PR title (used by CI).
    CheckTitle { title: String },
    /// Check a branch name (used by CI).
    CheckBranch { name: String },
    /// Print the branch name for an issue: `<kind>/<issue>-<slug>`.
    BranchName {
        kind: String,
        issue: u64,
        title: String,
    },
    /// The agent automation (see CLAUDE.md).
    Agents {
        #[command(subcommand)]
        cmd: agents::Cmd,
    },
}

fn main() -> Result<()> {
    let root = workspace_root();
    match Cli::parse().command {
        Cmd::Policy { staged } => policy::run(&root, staged),
        Cmd::InstallHooks => {
            let status = Command::new("git")
                .args(["config", "core.hooksPath", ".githooks"])
                .current_dir(&root)
                .status()
                .context("running git")?;
            anyhow::ensure!(
                status.success(),
                "git config failed (is this a git repository?)"
            );
            println!(
                "hooks installed: commits now run `cargo xtask policy --staged` and check their message"
            );
            Ok(())
        }
        Cmd::CommitMsg { file } => {
            let text = std::fs::read_to_string(&file)
                .with_context(|| format!("reading {}", file.display()))?;
            let first = text
                .lines()
                .find(|l| !l.starts_with('#') && !l.trim().is_empty())
                .unwrap_or("");
            conventional_result("commit message", conventional::check_message(first))
        }
        Cmd::CheckTitle { title } => {
            conventional_result("PR title", conventional::check_message(&title))
        }
        Cmd::CheckBranch { name } => {
            conventional_result("branch name", conventional::check_branch(&name))
        }
        Cmd::Agents { cmd } => agents::run(&root, cmd),
        Cmd::BranchName { kind, issue, title } => {
            let name = conventional::branch_name(&kind, issue, &title);
            conventional_result("branch name", conventional::check_branch(&name))?;
            println!("{name}");
            Ok(())
        }
    }
}

fn conventional_result(what: &str, r: Result<(), String>) -> Result<()> {
    r.map_err(|e| {
        anyhow::anyhow!("{what} is not conventional: {e} (see CLAUDE.md, \"Commits and branches\")")
    })
}

/// The repository xtask works on: `XTASK_ROOT` when set (run.ps1 sets it,
/// since its prebuilt binary is built in a checkout of its own), else the
/// workspace this binary was built from.
fn workspace_root() -> PathBuf {
    if let Some(r) = std::env::var_os("XTASK_ROOT").filter(|r| !r.is_empty()) {
        return r.into();
    }
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask lives in the workspace")
        .into()
}
