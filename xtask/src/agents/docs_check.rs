//! Checks on the instruction files agents and people read: each agent has
//! its definition, `CLAUDE.md` carries the portability rule, the workflow
//! doc names only labels that exist, and no tracked file holds a user path.

use super::labels::LABELS;
use super::route::Agent;

/// The portability rule, as the design spec words it.
const PORTABILITY_RULE: &str = "Instructions, agent definitions, scripts, test scenarios and CI live in the \
repository. Anything about one PC lives in the gitignored `station.toml`, \
which `scripts/agents/setup.ps1` writes on each machine: the game path, the \
hardware and the station id. Never write a path, user name or hardware model \
into a tracked file. Every test result records the hardware it came from, \
and speed is only ever compared on the same PC.";

fn read(path: &str) -> String {
    let full = crate::workspace_root().join(path);
    std::fs::read_to_string(&full).unwrap_or_else(|e| panic!("reading {path}: {e}"))
}

/// Text with every run of whitespace as one space, so line wrapping does not
/// matter.
fn flat(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[test]
fn every_agent_has_a_file() {
    for agent in Agent::AI {
        let name = agent.name();
        let text = read(&format!(".claude/agents/{name}.md"));
        let front = text
            .strip_prefix("---")
            .and_then(|t| t.split("\n---").next())
            .unwrap_or_else(|| panic!("{name}.md has no frontmatter"));
        let field = |key: &str| {
            front
                .lines()
                .find_map(|l| l.strip_prefix(key))
                .map(|v| v.trim().to_string())
        };
        assert_eq!(field("name:").as_deref(), Some(name), "{name}.md `name:`");
        assert!(
            field("tools:").is_some_and(|t| !t.is_empty()),
            "{name}.md has no `tools:` line"
        );
        assert!(
            field("description:").is_some(),
            "{name}.md has no description"
        );
    }
}

#[test]
fn claude_md_has_portability_rule() {
    let text = read("CLAUDE.md");
    assert!(
        text.starts_with(
            "# CLAUDE.md\n\nThis file provides guidance to Claude Code (claude.ai/code) when working with code in this repository."
        ),
        "CLAUDE.md must start with the standard heading"
    );
    assert!(
        flat(&unquoted(&text)).contains(&flat(PORTABILITY_RULE)),
        "CLAUDE.md lacks the portability rule word for word"
    );
}

#[test]
fn workflow_labels_exist() {
    let text = read("docs/agents/workflow.md");
    let known: Vec<&str> = LABELS.iter().map(|l| l.0).collect();
    let mut seen = 0;
    for word in text.split(|c: char| !(c.is_ascii_alphanumeric() || c == ':' || c == '-')) {
        if word.starts_with("status:") || word.starts_with("type:") {
            seen += 1;
            assert!(
                known.contains(&word),
                "workflow.md names unknown label `{word}`"
            );
        }
    }
    assert!(seen > 0, "workflow.md names no labels");
}

#[test]
fn cargo_config_is_portable() {
    let text = read(".cargo/config.toml");
    for (at, _) in text.match_indices("target-cpu=") {
        let value: String = text[at + "target-cpu=".len()..]
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
            .collect();
        // Comments may mention other values as examples; only the setting counts.
        let line_start = text[..at].rfind('\n').map_or(0, |i| i + 1);
        if text[line_start..at].trim_start().starts_with('#') {
            continue;
        }
        assert_eq!(value, "x86-64-v3", ".cargo/config.toml must stay portable");
    }
}

#[test]
fn tested_setups_has_columns() {
    let text = read("docs/tested-setups.md");
    let header = "| CPU | GPU (VRAM) | RAM | driver | Windows | console profile | last commit tested | result | median / p95 ms | fingerprint |";
    assert!(
        text.lines().any(|l| l.trim() == header),
        "docs/tested-setups.md lacks the header row"
    );
}

#[test]
fn no_user_paths_tracked() {
    // Placeholders and test fixtures name no real user.
    const OK: &[&str] = &["<name>", "u", "..", "~"];
    let root = crate::workspace_root();
    let files = crate::policy::list_files(&root, false).unwrap();
    for path in files {
        // Only the fork's own files: larp's tree is upstream's.
        let own = [
            "xtask/",
            "scripts/agents/",
            "docs/agents/",
            ".claude/",
            "CLAUDE.md",
            "docs/tested-setups.md",
        ];
        if !own.iter().any(|o| path.replace('\\', "/").starts_with(o)) {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(root.join(&path)) else {
            continue;
        };
        for line in text.lines() {
            let lower = line.to_ascii_lowercase();
            let mut rest = lower.as_str();
            let marker = format!("c:{0}users{0}", char::from(92u8));
            while let Some(at) = rest.find(&marker) {
                rest = &rest[at + marker.len()..];
                let name: String = rest
                    .chars()
                    .take_while(|c| !matches!(c, '\\' | '/' | '`' | '"' | '\'' | ' ' | ')'))
                    .collect();
                assert!(
                    OK.contains(&name.as_str()),
                    "{path} names a user path: {line}"
                );
            }
        }
    }
}

/// The text without Markdown quote markers at line starts.
fn unquoted(text: &str) -> String {
    text.lines()
        .map(|l| l.strip_prefix("> ").unwrap_or(l))
        .collect::<Vec<_>>()
        .join("\n")
}
