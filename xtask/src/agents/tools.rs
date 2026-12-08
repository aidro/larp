//! The tools each AI agent may use in a headless run (`claude -p`): its own
//! `tools:` list in `.claude/agents/<name>.md`, with Bash narrowed to the
//! commands the workflow needs. Anything else is refused, not prompted
//! (`run.ps1` runs Claude with `--permission-mode dontAsk`).

use std::path::Path;

use anyhow::{Context, Result};

/// Bash patterns every agent with Bash gets: reading, checking, the issue and
/// PR commands. Cargo is limited to what cannot rewrite tracked files (the
/// guard also blocks `--fix`); `gh pr` to the subcommands the workflow uses
/// (the guard blocks `--approve`). The guard hook still checks every command.
const BASH_READ: &[&str] = &[
    "cargo test:*",
    "cargo check:*",
    "cargo build:*",
    "cargo clippy:*",
    "git status:*",
    "git diff:*",
    "git log:*",
    "git show:*",
    "git fetch:*",
    "gh issue:*",
    "gh pr view:*",
    "gh pr diff:*",
    "gh pr list:*",
    "gh pr checks:*",
    "gh pr comment:*",
    "gh pr review:*",
    "gh label:*",
    "gh api:*",
];

/// Added only for agents that can edit files: they are the ones that commit.
const BASH_WRITE: &[&str] = &[
    "cargo:*",
    "gh pr create:*",
    "gh pr edit:*",
    "gh pr ready:*",
    "git switch:*",
    "git add:*",
    "git commit:*",
    "git push:*",
];

/// The `tools:` names in an agent file's frontmatter.
fn frontmatter_tools(text: &str) -> Option<Vec<String>> {
    let body = text.trim_start_matches('\u{feff}').replace("\r\n", "\n");
    let rest = body.strip_prefix("---\n")?;
    let front = &rest[..rest.find("\n---")?];
    let line = front.lines().find_map(|l| l.strip_prefix("tools:"))?;
    Some(
        line.split(',')
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
            .collect(),
    )
}

/// The `--allowedTools` value for an agent's frontmatter text.
pub fn allowed_tools_for(text: &str) -> Result<String> {
    let tools = frontmatter_tools(text).context("the agent file has no `tools:` frontmatter")?;
    // `Write` alone is scratch files (long comment bodies): no commits.
    let can_edit = tools.iter().any(|t| t == "Edit");
    let mut out = Vec::new();
    for t in &tools {
        if t == "Bash" {
            out.extend(BASH_READ.iter().map(|p| format!("Bash({p})")));
            if can_edit {
                out.extend(BASH_WRITE.iter().map(|p| format!("Bash({p})")));
            }
        } else if t == "Write" && !can_edit {
            // Claude Code scopes file writes by path only through Edit rules
            // (gitignore style; a Write(path) rule is ignored, checked live); the
            // guard also blocks these agents' writes outside `agent-runs/`.
            out.push("Edit(agent-runs/*.md)".to_string());
        } else {
            out.push(t.clone());
        }
    }
    Ok(out.join(","))
}

/// `cargo xtask agents allowed-tools <agent>`.
pub fn run(root: &Path, agent: &str) -> Result<()> {
    anyhow::ensure!(
        agent.chars().all(|c| c.is_ascii_lowercase() || c == '-'),
        "not an agent name: {agent}"
    );
    let file = root.join(".claude/agents").join(format!("{agent}.md"));
    let text =
        std::fs::read_to_string(&file).with_context(|| format!("reading {}", file.display()))?;
    println!("{}", allowed_tools_for(&text)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::route::Agent;

    fn root() -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .to_path_buf()
    }

    fn for_agent(a: Agent) -> Vec<String> {
        let text = std::fs::read_to_string(root().join(format!(".claude/agents/{}.md", a.name())))
            .unwrap();
        allowed_tools_for(&text)
            .unwrap()
            .split(',')
            .map(str::to_string)
            .collect()
    }

    #[test]
    fn only_editing_agents_commit_and_push() {
        for a in Agent::AI {
            let tools = for_agent(*a);
            let text =
                std::fs::read_to_string(root().join(format!(".claude/agents/{}.md", a.name())))
                    .unwrap();
            let listed = frontmatter_tools(&text).unwrap();
            let edits = listed.iter().any(|t| t == "Edit");
            assert_eq!(tools.contains(&"Edit".to_string()), edits);
            // Write is whole for editors; the rest get an Edit rule scoped to agent-runs/.
            let write = if edits {
                "Write"
            } else {
                "Edit(agent-runs/*.md)"
            };
            assert_eq!(
                tools.contains(&write.to_string()),
                listed.contains(&"Write".to_string()),
                "{}",
                a.name()
            );
            assert!(!tools.contains(&"Write".to_string()) || edits);
            for p in ["git add:*", "git commit:*", "git push:*", "git switch:*"] {
                assert_eq!(
                    tools.contains(&format!("Bash({p})")),
                    edits,
                    "{} {p}",
                    a.name()
                );
            }
            assert!(
                tools.contains(&"Bash(cargo test:*)".to_string()),
                "{}",
                a.name()
            );
            // Nobody gets all of `gh pr` (merge) or `gh api`-free approvals.
            assert!(
                !tools.contains(&"Bash(gh pr:*)".to_string()),
                "{}",
                a.name()
            );
            // Only editors get the broad cargo (fmt, fix, add).
            assert_eq!(
                tools.contains(&"Bash(cargo:*)".to_string()),
                edits,
                "{}",
                a.name()
            );
            assert_eq!(
                tools.contains(&"Bash(gh pr create:*)".to_string()),
                edits,
                "{}",
                a.name()
            );
            assert!(
                !tools.iter().any(|t| t == "Bash"),
                "bare Bash for {}",
                a.name()
            );
        }
    }

    #[test]
    fn reviewer_cannot_edit_or_commit_worker_can() {
        let r = for_agent(Agent::Reviewer);
        assert!(!r.iter().any(|t| t == "Edit" || t.contains("git commit")));
        let w = for_agent(Agent::Worker);
        assert!(w.contains(&"Edit".to_string()) && w.contains(&"Bash(git commit:*)".to_string()));
    }

    #[test]
    fn missing_frontmatter_is_an_error() {
        assert!(allowed_tools_for("# no frontmatter").is_err());
    }
}
