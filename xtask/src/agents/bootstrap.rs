//! `cargo xtask agents bootstrap-repo`: the one-time GitHub setup an admin
//! runs: labels, the `agents/next` and `staging` branches, and the rulesets.

use anyhow::{Context, Result};
use serde_json::{Value, json};

use super::github::Gh;

/// The branch `agents/next` and `staging` start from.
pub const START: &str = "main";
/// The branches this creates when absent.
pub const BRANCHES: &[&str] = &["agents/next", "staging"];

/// The CI job every protected branch's pull requests must pass.
const CHECK: &str = "check";

fn ruleset(name: &str, include: &[&str], approvals: u32) -> Value {
    json!({
        "name": name,
        "target": "branch",
        "enforcement": "active",
        "conditions": {"ref_name": {"include": include, "exclude": []}},
        "rules": [
            {"type": "deletion"},
            {"type": "non_fast_forward"},
            {"type": "pull_request", "parameters": {
                "required_approving_review_count": approvals,
                "dismiss_stale_reviews_on_push": false,
                "require_code_owner_review": false,
                "require_last_push_approval": false,
                "required_review_thread_resolution": false
            }},
            {"type": "required_status_checks", "parameters": {
                "strict_required_status_checks_policy": false,
                "required_status_checks": [{"context": CHECK}]
            }}
        ]
    })
}

/// The rulesets, by name, as GitHub's API takes them. `humans-only`: a pull
/// request with a person's approval and green CI, no force push, no
/// deletion. `agents-next`: the same without the approval (the merge script
/// merges there once its own checks pass).
pub fn rulesets() -> Vec<Value> {
    vec![
        ruleset("humans-only", &["refs/heads/main", "refs/heads/staging"], 1),
        ruleset("agents-next", &["refs/heads/agents/next"], 0),
    ]
}

/// Creates the branches that are absent, from [`START`]. Returns the created.
pub fn ensure_branches(gh: &dyn Gh, repo: &str) -> Result<Vec<String>> {
    let refs = gh.json(&["api", &format!("repos/{repo}/git/matching-refs/heads/")])?;
    let names: Vec<String> = refs
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| {
            r["ref"]
                .as_str()?
                .strip_prefix("refs/heads/")
                .map(str::to_string)
        })
        .collect();
    anyhow::ensure!(
        names.iter().any(|n| n == START),
        "the branch {START} is not on GitHub; it is where agents/next and staging start"
    );
    let mut created = Vec::new();
    let missing: Vec<&str> = BRANCHES
        .iter()
        .copied()
        .filter(|b| !names.iter().any(|n| n == b))
        .collect();
    if missing.is_empty() {
        return Ok(created);
    }
    let start = gh.json(&["api", &format!("repos/{repo}/git/ref/heads/{START}")])?;
    let sha = start["object"]["sha"]
        .as_str()
        .context("no sha for the start branch")?
        .to_string();
    for b in missing {
        gh.run(&[
            "api",
            "-X",
            "POST",
            &format!("repos/{repo}/git/refs"),
            "-f",
            &format!("ref=refs/heads/{b}"),
            "-f",
            &format!("sha={sha}"),
        ])?;
        created.push(b.to_string());
    }
    Ok(created)
}

/// Creates or updates each ruleset of [`rulesets`]; `body_file` is where a
/// ruleset's JSON is written for `gh api --input`.
pub fn ensure_rulesets(gh: &dyn Gh, repo: &str, body_file: &std::path::Path) -> Result<()> {
    let existing = gh.json(&["api", &format!("repos/{repo}/rulesets")])?;
    let body_path = body_file.to_string_lossy().to_string();
    for r in rulesets() {
        let name = r["name"].as_str().unwrap_or_default();
        std::fs::write(body_file, serde_json::to_vec_pretty(&r)?)
            .with_context(|| format!("writing {body_path}"))?;
        let id = existing
            .as_array()
            .into_iter()
            .flatten()
            .find(|e| e["name"].as_str() == Some(name))
            .and_then(|e| e["id"].as_u64());
        match id {
            Some(id) => gh.run(&[
                "api",
                "-X",
                "PUT",
                &format!("repos/{repo}/rulesets/{id}"),
                "--input",
                &body_path,
            ])?,
            None => gh.run(&[
                "api",
                "-X",
                "POST",
                &format!("repos/{repo}/rulesets"),
                "--input",
                &body_path,
            ])?,
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::agents::github::FakeGh;

    const R: &str = "o/r";

    #[test]
    fn bootstrap_skips_existing_branches() {
        let gh = FakeGh::default()
            .answer("api repos/o/r/git/matching-refs/heads/", json!([{"ref": "refs/heads/agents/next"}, {"ref": "refs/heads/staging"}, {"ref": "refs/heads/main"}]));
        assert!(ensure_branches(&gh, R).unwrap().is_empty());
        assert!(
            gh.calls_starting("api -X POST repos/o/r/git/refs")
                .is_empty()
        );
    }

    #[test]
    fn bootstrap_creates_absent_branches_from_start() {
        let gh = FakeGh::default()
            .answer(
                "api repos/o/r/git/matching-refs/heads/",
                json!([{"ref": "refs/heads/main"}]),
            )
            .answer(
                "api repos/o/r/git/ref/heads/main",
                json!({"object": {"sha": "abc123"}}),
            );
        assert_eq!(
            ensure_branches(&gh, R).unwrap(),
            vec!["agents/next".to_string(), "staging".to_string()]
        );
        let posts = gh.calls_starting("api -X POST repos/o/r/git/refs");
        assert_eq!(posts.len(), 2);
        assert!(
            posts[0].contains("ref=refs/heads/agents/next") && posts[0].contains("sha=abc123"),
            "{}",
            posts[0]
        );
    }

    #[test]
    fn bootstrap_refuses_without_start_branch() {
        let gh = FakeGh::default().answer(
            "api repos/o/r/git/matching-refs/heads/",
            json!([{"ref": "refs/heads/main"}]),
        );
        assert!(ensure_branches(&gh, R).is_err());
    }

    #[test]
    fn rulesets_cover_the_protected_branches() {
        let rs = rulesets();
        let names: Vec<&str> = rs.iter().map(|r| r["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["humans-only", "agents-next"]);
        let include = |i: usize| {
            rs[i]["conditions"]["ref_name"]["include"]
                .as_array()
                .unwrap()
                .clone()
        };
        assert_eq!(
            include(0),
            json!(["refs/heads/main", "refs/heads/staging"])
                .as_array()
                .unwrap()
                .clone()
        );
        assert_eq!(
            include(1),
            json!(["refs/heads/agents/next"])
                .as_array()
                .unwrap()
                .clone()
        );
        let types = |i: usize| {
            rs[i]["rules"]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| r["type"].as_str().unwrap().to_string())
                .collect::<Vec<_>>()
        };
        for t in [
            "deletion",
            "non_fast_forward",
            "pull_request",
            "required_status_checks",
        ] {
            assert!(
                types(0).contains(&t.to_string()) && types(1).contains(&t.to_string()),
                "{t}"
            );
        }
        let approvals = |i: usize| {
            rs[i]["rules"]
                .as_array()
                .unwrap()
                .iter()
                .find(|r| r["type"] == "pull_request")
                .unwrap()["parameters"]["required_approving_review_count"]
                .clone()
        };
        assert_eq!((approvals(0), approvals(1)), (json!(1), json!(0)));
    }

    #[test]
    fn ruleset_updated_not_duplicated() {
        let dir = tempfile::tempdir().unwrap();
        let gh = FakeGh::default().answer(
            "api repos/o/r/rulesets",
            json!([{"id": 42, "name": "humans-only"}]),
        );
        ensure_rulesets(&gh, R, &dir.path().join("body.json")).unwrap();
        assert_eq!(
            gh.calls_starting("api -X PUT repos/o/r/rulesets/42").len(),
            1
        );
        let posts = gh.calls_starting("api -X POST repos/o/r/rulesets");
        assert_eq!(posts.len(), 1, "only agents-next is new: {posts:?}");
    }
}
