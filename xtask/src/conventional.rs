//! Conventional Commits for commit messages and PR titles, and branch names
//! with the same type prefix, so people and agents all work the same way.
//! <https://www.conventionalcommits.org/en/v1.0.0/>

/// The commit and branch types this repository uses.
pub const TYPES: &[&str] = &[
    "feat", "fix", "perf", "refactor", "test", "docs", "ci", "build", "chore", "revert",
];

const MAX_LINE: usize = 72;
const MAX_BRANCH_TAIL: usize = 40;

/// Checks a commit message's first line (or a PR title):
/// `<type>(<scope>)!: <summary>`, scope optional and lowercase, summary
/// starting lowercase, no trailing full stop, the line at most 72 characters.
/// Lines git writes itself (`Merge …`, `Revert "…"`) pass.
pub fn check_message(first_line: &str) -> Result<(), String> {
    let line = first_line.trim_end();
    if line.starts_with("Merge ") || line.starts_with("Revert \"") {
        return Ok(());
    }
    let hint = "expected `<type>(<scope>): <summary>`, e.g. `fix(gpu): keep tile slack`";
    if line.chars().count() > MAX_LINE {
        return Err(format!(
            "the first line is longer than {MAX_LINE} characters"
        ));
    }
    let (head, summary) = line.split_once(": ").ok_or_else(|| hint.to_string())?;
    let head = head.strip_suffix('!').unwrap_or(head);
    let (kind, scope) = match head.split_once('(') {
        Some((k, rest)) => (
            k,
            Some(rest.strip_suffix(')').ok_or_else(|| hint.to_string())?),
        ),
        None => (head, None),
    };
    if !TYPES.contains(&kind) {
        return Err(format!(
            "unknown type `{kind}`; use one of {}",
            TYPES.join(", ")
        ));
    }
    if let Some(s) = scope
        && (s.is_empty()
            || !s
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'))
    {
        return Err(format!(
            "scope `{s}` must be lowercase letters, digits or `-`"
        ));
    }
    let first = summary
        .chars()
        .next()
        .ok_or_else(|| "the summary is empty".to_string())?;
    if first.is_whitespace() {
        return Err("the summary is empty".into());
    }
    if first.is_uppercase() {
        return Err("the summary starts lowercase".into());
    }
    if summary.ends_with('.') {
        return Err("the summary has no trailing full stop".into());
    }
    Ok(())
}

/// Checks a branch name: `<type>/<slug>` with a lowercase `a-z0-9-` slug, or
/// one of the shared branches (`main`, `staging`, `agents/next`, `Sam_*`,
/// `Damian_*`).
pub fn check_branch(name: &str) -> Result<(), String> {
    if matches!(name, "main" | "staging" | "agents/next")
        || name.starts_with("Sam_")
        || name.starts_with("Damian_")
    {
        return Ok(());
    }
    let hint = format!(
        "expected `<type>/<slug>`, e.g. `fix/12-tile-slack`; types: {}",
        TYPES.join(", ")
    );
    let (kind, slug) = name.split_once('/').ok_or_else(|| hint.clone())?;
    if !TYPES.contains(&kind) {
        return Err(hint);
    }
    if slug.is_empty()
        || !slug
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        return Err(format!(
            "slug `{slug}` must be lowercase letters, digits or `-`"
        ));
    }
    Ok(())
}

/// `<kind>/<issue>-<slug>`, with `<issue>-<slug>` at most 40 characters, cut
/// at a `-`.
pub fn branch_name(kind: &str, issue: u64, title: &str) -> String {
    let mut slug = String::new();
    for c in title.chars().flat_map(char::to_lowercase) {
        if c.is_ascii_alphanumeric() {
            slug.push(c);
        } else if !slug.is_empty() && !slug.ends_with('-') {
            slug.push('-');
        }
    }
    let mut tail = format!("{issue}-{}", slug.trim_end_matches('-'));
    if tail.len() > MAX_BRANCH_TAIL {
        let cut = tail[..=MAX_BRANCH_TAIL]
            .rfind('-')
            .unwrap_or(MAX_BRANCH_TAIL);
        tail.truncate(cut);
    }
    format!("{kind}/{}", tail.trim_end_matches('-'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_conventional_messages() {
        for m in [
            "feat(gpu): add host pool",
            "fix!: drop old ring",
            "docs: add roadmap",
            "feat(agents)!: new router",
        ] {
            assert_eq!(check_message(m), Ok(()), "{m}");
        }
    }

    #[test]
    fn accepts_git_merge_and_revert_lines() {
        assert_eq!(
            check_message("Merge branch 'agents/next' into fix/12-x"),
            Ok(())
        );
        assert_eq!(check_message("Revert \"feat: add pool\""), Ok(()));
    }

    #[test]
    fn rejects_bad_messages() {
        let long = format!("feat: {}", "a".repeat(67));
        assert_eq!(long.len(), 73);
        for m in [
            "Added stuff",
            "feat: Add pool",
            "feat: add pool.",
            "feature: add pool",
            "feat(GPU): x",
            "feat:add pool",
            "feat: ",
            long.as_str(),
        ] {
            assert!(check_message(m).is_err(), "{m}");
        }
    }

    #[test]
    fn accepts_72_characters() {
        let line = format!("feat: {}", "a".repeat(66));
        assert_eq!(line.len(), 72);
        assert_eq!(check_message(&line), Ok(()));
    }

    #[test]
    fn checks_branch_names() {
        for b in [
            "fix/12-tile-slack",
            "perf/buffer-pools",
            "docs/agent-automation",
            "Sam_Belobug",
            "Damian_x",
            "main",
            "staging",
            "agents/next",
        ] {
            assert_eq!(check_branch(b), Ok(()), "{b}");
        }
        for b in [
            "plan/agent-automation",
            "Fix/12",
            "fix/Tile",
            "fix/",
            "feature/x",
            "random",
        ] {
            assert!(check_branch(b).is_err(), "{b}");
        }
    }

    #[test]
    fn builds_branch_names() {
        assert_eq!(
            branch_name("fix", 12, "Tile slack starves under VRAM pressure!"),
            "fix/12-tile-slack-starves-under-vram"
        );
        assert_eq!(branch_name("docs", 3, "  Roadmap  "), "docs/3-roadmap");
        assert_eq!(
            check_branch(&branch_name("feat", 7, "Ünïcode & spaces")),
            Ok(())
        );
    }
}
