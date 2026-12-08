//! The labels that hold the workflow's state (docs/agents/workflow.md).

use anyhow::Result;

use super::github::Gh;

/// `(name, colour, description)`. Station labels `station:<id>` are made on
/// demand.
pub const LABELS: &[(&str, &str, &str)] = &[
    ("status:new", "ededed", "Not triaged yet"),
    ("status:ready", "0e8a16", "Triaged; a worker may take it"),
    (
        "status:needs-plan",
        "c5def5",
        "Needs the planner's plan first",
    ),
    (
        "status:needs-info",
        "fbca04",
        "Waiting for information from the reporter",
    ),
    (
        "status:needs-human",
        "b60205",
        "Agents stopped; a person decides",
    ),
    ("status:in-progress", "1d76db", "A station has claimed it"),
    (
        "status:needs-tests",
        "5319e7",
        "Draft PR waits for the test author",
    ),
    ("status:needs-review", "5319e7", "Waits for the reviewer"),
    (
        "status:changes-requested",
        "d93f0b",
        "Reviewer asked for changes",
    ),
    ("needs-e2e", "006b75", "Needs a hardware run on a station"),
    (
        "status:ready-to-merge",
        "0e8a16",
        "Checks passed; the merge script may merge into agents/next",
    ),
    ("type:build-break", "b60205", "Does not build or CI is red"),
    (
        "type:api-gap",
        "fef2c0",
        "A platform API the title needs is missing",
    ),
    ("type:rendering", "f9d0c4", "Wrong picture"),
    ("type:input", "fef2c0", "Controller, keyboard or mouse"),
    ("type:perf", "c2e0c6", "Frame time or memory"),
    ("type:crash", "b60205", "Crash, TDR or out of memory"),
    ("type:feature", "a2eeef", "New capability"),
    ("by:agent", "bfdadc", "Opened by an agent"),
];

/// Creates missing labels and updates changed ones; never deletes. Returns
/// how many it created or changed.
pub fn sync_labels(gh: &dyn Gh) -> Result<usize> {
    let have = gh.json(&[
        "label",
        "list",
        "--limit",
        "500",
        "--json",
        "name,color,description",
    ])?;
    let have = have.as_array().cloned().unwrap_or_default();
    let mut changed = 0;
    for &(name, color, desc) in LABELS {
        let found = have.iter().find(|l| l["name"].as_str() == Some(name));
        let verb = match found {
            None => "create",
            Some(l)
                if !l["color"]
                    .as_str()
                    .unwrap_or("")
                    .eq_ignore_ascii_case(color)
                    || l["description"].as_str() != Some(desc) =>
            {
                "edit"
            }
            Some(_) => continue,
        };
        gh.run(&["label", verb, name, "--color", color, "--description", desc])?;
        changed += 1;
    }
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::agents::github::FakeGh;

    fn listed(labels: &[(&str, &str, &str)]) -> serde_json::Value {
        json!(
            labels
                .iter()
                .map(|(n, c, d)| json!({"name": n, "color": c, "description": d}))
                .collect::<Vec<_>>()
        )
    }

    #[test]
    fn has_the_workflow_labels() {
        let names: Vec<&str> = LABELS.iter().map(|l| l.0).collect();
        assert_eq!(names.len(), 19);
        for n in [
            "status:new",
            "status:ready-to-merge",
            "needs-e2e",
            "type:feature",
            "by:agent",
            "status:changes-requested",
        ] {
            assert!(names.contains(&n), "{n}");
        }
    }

    #[test]
    fn sync_creates_missing() {
        let gh = FakeGh::default().answer("label list", json!([]));
        assert_eq!(sync_labels(&gh).unwrap(), 19);
        assert_eq!(gh.calls_starting("label create").len(), 19);
    }

    #[test]
    fn sync_is_idempotent() {
        let gh = FakeGh::default().answer("label list", listed(LABELS));
        assert_eq!(sync_labels(&gh).unwrap(), 0);
        assert_eq!(gh.calls.borrow().len(), 1, "only the listing");
    }

    #[test]
    fn sync_updates_changed() {
        let mut changed: Vec<(&str, &str, &str)> = LABELS.to_vec();
        changed[0].1 = "000000";
        let gh = FakeGh::default().answer("label list", listed(&changed));
        assert_eq!(sync_labels(&gh).unwrap(), 1);
        assert_eq!(
            gh.calls_starting(&format!("label edit {}", LABELS[0].0))
                .len(),
            1
        );
    }

    #[test]
    fn sync_never_deletes() {
        let mut more: Vec<(&str, &str, &str)> = LABELS.to_vec();
        more.push(("bug", "d73a4a", "Something isn't working"));
        let gh = FakeGh::default().answer("label list", listed(&more));
        sync_labels(&gh).unwrap();
        assert!(gh.calls_starting("label delete").is_empty());
    }
}
