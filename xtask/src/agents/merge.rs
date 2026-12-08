//! The merge gate: the only code that merges, only into `agents/next`, only
//! by squash. Run by `run.ps1` for `merge` jobs, never by an AI session.
//!
//! It trusts nothing an agent can set alone: the reviewer's approval is a
//! comment bound to the head commit (the guard lets only the reviewer post
//! it), the station run is a report bound to the head commit (only the
//! station runner posts it), and whether a station run is needed is read
//! from the diff as well as from the `needs-e2e` label.

use std::path::PathBuf;

use anyhow::{Context, Result};
use serde_json::Value;

use super::github::Gh;
use super::guard;

/// The one branch agent PRs merge into.
pub const BASE: &str = "agents/next";
/// The gate's message when the PR's head lacks the base's head.
pub const BEHIND: &str = "the branch is behind agents/next";
/// `agents merge`'s exit code when the PR is waiting (CI running, the branch
/// was just updated, or it went back to the reviewer or the station): not a
/// failed attempt.
pub const WAIT: i32 = 5;

const CHANGES_REQUESTED: &str = "status:changes-requested";
const NEEDS_E2E: &str = "needs-e2e";
const NEEDS_HUMAN: &str = "status:needs-human";
const NEEDS_REVIEW: &str = "status:needs-review";
const READY_TO_MERGE: &str = "status:ready-to-merge";
const BY_AGENT: &str = "by:agent";

/// The crates a station run exercises (as in `.claude/agents/reviewer.md`):
/// a diff outside their tests needs a passing station run on its head.
pub const RUNTIME_CRATES: &[&str] = &[
    "crates/larp-loader/",
    "crates/larp-hle/",
    "crates/larp-gpu/",
    "crates/larp-shader/",
    "crates/larp-pipeline/",
    "crates/larp-game/",
    "crates/larp-formats/",
    "apps/larp/",
];

/// Besides [`guard::GUARD_PATHS`], what only people merge: CI (the gate
/// trusts its result) and the agents' own definitions and tool lists.
const HUMAN_PATHS: &[&str] = &[".github/", ".claude/"];

/// The compare API lists at most this many files; a diff that reaches it may
/// hide more, so it is not checked but handed to a person.
const COMPARE_FILE_LIMIT: usize = 300;

/// CI's state on the PR's head.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ci {
    Green,
    Pending,
    Failed,
}

/// The reviewer's verdict on the head commit, from its marker comments
/// ([`reviewer_marker`]); the `status:changes-requested` label also asks for
/// changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Review {
    Approved,
    NotReviewed,
    ChangesRequested,
}

/// The latest station-run report (`<!-- agent:station-run -->` comment).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Station {
    NotRun,
    Passed,
    Failed,
}

#[derive(Debug, Clone)]
pub struct PrState {
    pub base: String,
    pub head_sha: String,
    /// The head branch's name.
    pub head_ref: String,
    /// The PR's head contains the head of `agents/next`.
    pub contains_base_head: bool,
    pub ci: Ci,
    pub review: Review,
    pub needs_e2e: bool,
    pub station: Station,
    /// Every path the PR changes (both sides of a rename), from the diff.
    pub changed: Vec<String>,
    /// The compare API listed as many files as it can: more may be hidden.
    pub changed_truncated: bool,
    /// Labelled `by:agent`, or opened by someone other than the account
    /// the agents run as.
    pub author_ok: bool,
}

/// Why the gate stops.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stop {
    /// Not a failure: the branch is behind (it is updated), CI is running.
    Wait(String),
    /// The head moved since the reviewer approved it: back to the reviewer.
    Rereview(String),
    /// The diff needs a passing station run on its head that it lacks.
    NeedsStation(String),
    /// Only a person merges this one: it is labelled `status:needs-human`.
    Human(String),
    /// Not mergeable as it stands (a failed attempt).
    Fail(String),
}

/// Whether `path` (repository-relative, `/`-separated) is a guard path or
/// another file only people merge.
pub fn is_human_path(path: &str) -> bool {
    let p = path.trim_start_matches("./").to_ascii_lowercase();
    guard::GUARD_PATHS
        .iter()
        .chain(HUMAN_PATHS)
        .map(|g| g.to_ascii_lowercase())
        .any(|g| match g.strip_suffix('/') {
            Some(dir) => p == dir || p.starts_with(&g),
            None => p == g,
        })
}

/// Whether `path` is runtime code a station run exercises (not its tests).
pub fn is_runtime_path(path: &str) -> bool {
    RUNTIME_CRATES.iter().any(|c| path.starts_with(c)) && !is_test_path(path)
}

/// OK to merge, or why not.
pub fn gate(pr: &PrState) -> Result<(), Stop> {
    if pr.base != BASE {
        return Err(Stop::Fail(format!("the base is {}, not {BASE}", pr.base)));
    }
    if pr.changed_truncated {
        return Err(Stop::Human(format!(
            "the diff lists {COMPARE_FILE_LIMIT} files or more, too many to check"
        )));
    }
    let human: Vec<&str> = pr
        .changed
        .iter()
        .map(String::as_str)
        .filter(|p| is_human_path(p))
        .collect();
    if !human.is_empty() {
        return Err(Stop::Human(format!(
            "it changes files only people merge: {}",
            human.join(", ")
        )));
    }
    if !pr.author_ok {
        return Err(Stop::Human(format!(
            "it has no {BY_AGENT} label but was opened by the account the agents run as"
        )));
    }
    if !pr.contains_base_head {
        return Err(Stop::Wait(BEHIND.into()));
    }
    match pr.ci {
        Ci::Green => {}
        Ci::Pending => {
            return Err(Stop::Wait(format!(
                "CI has not finished on {}",
                pr.head_sha
            )));
        }
        Ci::Failed => return Err(Stop::Fail(format!("CI failed on {}", pr.head_sha))),
    }
    match pr.review {
        Review::Approved => {}
        Review::ChangesRequested => {
            return Err(Stop::Fail("the reviewer asked for changes".into()));
        }
        Review::NotReviewed => {
            return Err(Stop::Rereview(format!(
                "the reviewer has not approved the head {}",
                pr.head_sha
            )));
        }
    }
    let runtime = pr.changed.iter().any(|p| is_runtime_path(p));
    if pr.needs_e2e || runtime {
        match pr.station {
            Station::Passed => {}
            Station::Failed => {
                return Err(Stop::Fail(format!(
                    "the station run on {} failed",
                    pr.head_sha
                )));
            }
            Station::NotRun => {
                return Err(Stop::NeedsStation(format!(
                    "no passing station run on {}{}",
                    pr.head_sha,
                    if runtime {
                        " (it changes runtime crates)"
                    } else {
                        ""
                    }
                )));
            }
        }
    }
    Ok(())
}

fn failed(c: &Value) -> bool {
    matches!(
        c["conclusion"].as_str(),
        Some(
            "FAILURE" | "ERROR" | "TIMED_OUT" | "CANCELLED" | "ACTION_REQUIRED" | "STARTUP_FAILURE"
        )
    ) || matches!(c["state"].as_str(), Some("FAILURE" | "ERROR"))
}

fn passed(c: &Value) -> bool {
    matches!(
        c["conclusion"].as_str(),
        Some("SUCCESS" | "NEUTRAL" | "SKIPPED")
    ) || c["state"].as_str() == Some("SUCCESS")
}

/// CI's state from a `statusCheckRollup`: any failure fails, all passed is
/// green, anything else (none yet, running, unknown) is pending.
pub fn ci_state(rollup: &Value) -> Ci {
    let checks: Vec<&Value> = rollup.as_array().into_iter().flatten().collect();
    if checks.iter().any(|c| failed(c)) {
        Ci::Failed
    } else if !checks.is_empty() && checks.iter().all(|c| passed(c)) {
        Ci::Green
    } else {
        Ci::Pending
    }
}

/// The issue an agent branch `<type>/<n>-<slug>` is for.
pub fn linked_issue(head_ref: &str) -> Option<u64> {
    if !guard::is_agent_branch(head_ref) {
        return None;
    }
    head_ref.split_once('/')?.1.split_once('-')?.0.parse().ok()
}

/// Reads the PR's state through `gh`.
pub fn pr_state(gh: &dyn Gh, repo: &str, number: u64) -> Result<PrState> {
    let v = gh.json(&[
        "pr",
        "view",
        &number.to_string(),
        "--json",
        "baseRefName,headRefOid,headRefName,labels,comments,statusCheckRollup,author",
    ])?;
    let base = v["baseRefName"].as_str().context("no baseRefName")?;
    let head = v["headRefOid"].as_str().context("no headRefOid")?;
    let has = |l: &str| {
        v["labels"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|x| x["name"].as_str() == Some(l))
    };
    let cmp = gh.json(&["api", &format!("repos/{repo}/compare/{BASE}...{head}")])?;
    let files = cmp["files"].as_array().cloned().unwrap_or_default();
    let mut changed: Vec<String> = Vec::new();
    for f in &files {
        for k in ["filename", "previous_filename"] {
            if let Some(p) = f[k].as_str() {
                changed.push(p.to_string());
            }
        }
    }
    let agents_login = gh.json(&["api", "user"])?["login"]
        .as_str()
        .context("gh api user gave no login")?
        .to_string();
    let author = v["author"]["login"].as_str().unwrap_or_default();
    let review = match review_verdict(&v["comments"], head) {
        _ if has(CHANGES_REQUESTED) => Review::ChangesRequested,
        r => r,
    };
    Ok(PrState {
        base: base.into(),
        head_sha: head.into(),
        head_ref: v["headRefName"].as_str().unwrap_or_default().into(),
        contains_base_head: cmp["behind_by"].as_u64() == Some(0),
        ci: ci_state(&v["statusCheckRollup"]),
        review,
        needs_e2e: has(NEEDS_E2E),
        station: station_verdict(&v["comments"], head),
        changed,
        changed_truncated: files.len() >= COMPARE_FILE_LIMIT,
        author_ok: has(BY_AGENT)
            || (!author.is_empty() && !author.eq_ignore_ascii_case(&agents_login)),
    })
}

/// The first line of a station-run report for the PR head `sha`; the station
/// runner's reporter writes it, the gate reads it. Followed by a line of its
/// own: `RESULT: PASS` or `RESULT: FAIL`.
pub fn station_marker(sha: &str) -> String {
    format!("<!-- agent:station-run sha={sha} -->")
}

/// The first line of the reviewer's verdict on the PR head `sha`: `approve`
/// or `changes`. The gate merges only with an approval of the current head;
/// the guard lets no agent but the reviewer post it.
pub fn reviewer_marker(sha: &str, approve: bool) -> String {
    format!(
        "<!-- agent:reviewer sha={sha} verdict={} -->",
        if approve { "approve" } else { "changes" }
    )
}

/// The newest reviewer verdict on exactly `head` decides; none (or only
/// verdicts on other commits) is not reviewed.
pub(crate) fn review_verdict(comments: &Value, head: &str) -> Review {
    let approve = reviewer_marker(head, true);
    let changes = reviewer_marker(head, false);
    comments
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|c| c["body"].as_str()?.lines().next().map(str::trim))
        .rfind(|l| *l == approve || *l == changes)
        .map_or(Review::NotReviewed, |l| match l == approve {
            true => Review::Approved,
            false => Review::ChangesRequested,
        })
}

/// The newest comment that begins with the marker for exactly `head` decides:
/// a `RESULT: PASS` line (and no `RESULT: FAIL` line) passes, else it fails;
/// none is not run. Reports for another sha, or without a sha, do not count.
pub(crate) fn station_verdict(comments: &Value, head: &str) -> Station {
    let marker = station_marker(head);
    comments
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|c| c["body"].as_str())
        .rfind(|b| b.lines().next().map(str::trim_end) == Some(marker.as_str()))
        .map_or(Station::NotRun, |b| {
            let has = |l: &str| b.lines().any(|x| x.trim_end() == l);
            if has("RESULT: PASS") && !has("RESULT: FAIL") {
                Station::Passed
            } else {
                Station::Failed
            }
        })
}

/// What `agents merge` did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Merged (and the linked issue closed).
    Merged(String),
    /// Nothing failed; the PR waits (exit [`WAIT`]).
    Wait(String),
    /// Handed to a person (`status:needs-human`).
    Human(String),
}

fn note(gh: &dyn Gh, n: &str, text: &str) -> Result<()> {
    gh.run(&[
        "pr",
        "comment",
        n,
        "--body",
        &format!("<!-- agent:merge -->\n{text}"),
    ])
}

/// `agents merge <pr>`. Returns what it did; an error is a failed attempt.
pub fn merge(gh: &dyn Gh, repo: &str, number: u64) -> Result<Outcome> {
    let pr = pr_state(gh, repo, number)?;
    let n = number.to_string();
    match gate(&pr) {
        Err(Stop::Wait(why)) if why == BEHIND => {
            gh.run(&["pr", "update-branch", &n])?;
            Ok(Outcome::Wait(
                "updated the branch from agents/next; CI reruns".into(),
            ))
        }
        Err(Stop::Wait(why)) => Ok(Outcome::Wait(why)),
        Err(Stop::Rereview(why)) => {
            gh.run(&[
                "pr",
                "edit",
                &n,
                "--remove-label",
                READY_TO_MERGE,
                "--add-label",
                NEEDS_REVIEW,
            ])?;
            note(gh, &n, &format!("Back to the reviewer: {why}."))?;
            Ok(Outcome::Wait(format!("back to the reviewer: {why}")))
        }
        Err(Stop::NeedsStation(why)) => {
            gh.run(&[
                "pr",
                "edit",
                &n,
                "--remove-label",
                READY_TO_MERGE,
                "--add-label",
                NEEDS_E2E,
            ])?;
            note(gh, &n, &format!("Waiting for a station run: {why}."))?;
            Ok(Outcome::Wait(format!("waiting for a station run: {why}")))
        }
        Err(Stop::Human(why)) => {
            gh.run(&[
                "pr",
                "edit",
                &n,
                "--remove-label",
                READY_TO_MERGE,
                "--add-label",
                NEEDS_HUMAN,
            ])?;
            note(
                gh,
                &n,
                &format!("Not merged: {why}. A person decides the next step."),
            )?;
            Ok(Outcome::Human(why))
        }
        Err(Stop::Fail(why)) => anyhow::bail!("not merged: {why}"),
        Ok(()) => {
            gh.run(&["pr", "ready", &n])?;
            gh.run(&[
                "pr",
                "merge",
                &n,
                "--squash",
                "--match-head-commit",
                &pr.head_sha,
            ])?;
            let mut done = format!("squash-merged #{number} into {BASE}");
            if let Some(issue) = linked_issue(&pr.head_ref) {
                // The merge stands either way; a failed close is only said.
                match gh.run(&[
                    "issue",
                    "close",
                    &issue.to_string(),
                    "--reason",
                    "completed",
                    "--comment",
                    &format!("<!-- agent:merge -->\nDone in #{number} (merged into {BASE})."),
                ]) {
                    Ok(()) => done.push_str(&format!("; closed #{issue}")),
                    Err(e) => done.push_str(&format!("; could not close #{issue}: {e}")),
                }
            }
            Ok(Outcome::Merged(done))
        }
    }
}

/// OK when every path is test code: under `crates/*/tests/`, `tests/`, or a
/// file named `tests.rs`; else the offenders.
pub fn test_only(changed: &[PathBuf]) -> Result<(), Vec<PathBuf>> {
    let bad: Vec<PathBuf> = changed
        .iter()
        .filter(|p| !is_test_path(&p.to_string_lossy().replace('\\', "/")))
        .cloned()
        .collect();
    if bad.is_empty() { Ok(()) } else { Err(bad) }
}

fn is_test_path(p: &str) -> bool {
    let parts: Vec<&str> = p.split('/').collect();
    parts.first() == Some(&"tests")
        || (parts.len() >= 3 && parts[0] == "crates" && parts[2] == "tests")
        || parts.last() == Some(&"tests.rs")
}

/// `--no-renames`: a move out of `src/` into `tests/` must list the old path
/// too (it deleted production code).
fn diff_args(range: &str) -> [&str; 4] {
    ["diff", "--name-only", "--no-renames", range]
}

/// `agents test-only <base>..<head>`.
pub fn test_only_range(range: &str) -> Result<()> {
    let out = std::process::Command::new("git")
        .args(diff_args(range))
        .output()
        .context("running git diff")?;
    anyhow::ensure!(
        out.status.success(),
        "git diff {range}: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    );
    let files: Vec<PathBuf> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| !l.is_empty())
        .map(PathBuf::from)
        .collect();
    match test_only(&files) {
        Ok(()) => {
            println!("only test code changed ({} files)", files.len());
            Ok(())
        }
        Err(bad) => {
            for p in &bad {
                eprintln!("not test code: {}", p.display());
            }
            anyhow::bail!("{} file(s) outside tests", bad.len())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::github::FakeGh;
    use serde_json::json;

    const HEAD: &str = "abc";

    fn green() -> PrState {
        PrState {
            base: BASE.into(),
            head_sha: HEAD.into(),
            head_ref: "fix/12-tile-slack".into(),
            contains_base_head: true,
            ci: Ci::Green,
            review: Review::Approved,
            needs_e2e: false,
            station: Station::NotRun,
            changed: vec!["docs/roadmap.md".into()],
            changed_truncated: false,
            author_ok: true,
        }
    }

    fn approval() -> Value {
        json!({ "body": format!("{}\nLooks right.", reviewer_marker(HEAD, true)) })
    }

    /// `gh pr view` for an agent PR: approved on its head unless `comments`
    /// says otherwise.
    fn pr_json(base: &str, labels: &[&str], conclusion: &str) -> Value {
        json!({
            "baseRefName": base,
            "headRefOid": HEAD,
            "headRefName": "fix/12-tile-slack",
            "author": {"login": "owner"},
            "labels": labels.iter().map(|l| json!({"name": l})).collect::<Vec<_>>(),
            "comments": [approval()],
            "statusCheckRollup": [{"conclusion": conclusion}],
        })
    }

    /// The fake gh: the PR, the account the agents run as (`owner`), and the
    /// compare of the PR's head (behind by `behind`, changing `files`).
    fn fake(pr: Value, behind: u64, files: &[&str]) -> FakeGh {
        FakeGh::default()
            .answer("pr view", pr)
            .answer("api user", json!({"login": "owner"}))
            .answer(
                "api",
                json!({
                    "behind_by": behind,
                    "files": files.iter().map(|f| json!({"filename": f})).collect::<Vec<_>>(),
                }),
            )
    }

    #[test]
    fn test_only_accepts_tests_paths() {
        let p = PathBuf::from;
        assert!(
            test_only(&[
                p("crates/larp-gpu/tests/a.rs"),
                p("tests/x/y.rs"),
                p("crates/larp-hle/src/tests.rs"),
                p("crates\\victory-gpu\\tests\\b.rs"),
            ])
            .is_ok()
        );
    }

    #[test]
    fn test_only_rejects_src() {
        let bad = test_only(&[
            PathBuf::from("crates/larp-gpu/tests/a.rs"),
            PathBuf::from("crates/larp-gpu/src/host.rs"),
        ])
        .unwrap_err();
        assert_eq!(bad, vec![PathBuf::from("crates/larp-gpu/src/host.rs")]);
    }

    #[test]
    fn gate_rejects_base_not_agents_next() {
        let pr = PrState {
            base: "staging".into(),
            ..green()
        };
        assert!(matches!(gate(&pr), Err(Stop::Fail(w)) if w.contains("staging")));
    }

    #[test]
    fn stale_branch_not_merged() {
        let pr = PrState {
            contains_base_head: false,
            ..green()
        };
        assert_eq!(gate(&pr), Err(Stop::Wait(BEHIND.into())));
        let gh = fake(
            pr_json("agents/next", &[READY_TO_MERGE, BY_AGENT], "SUCCESS"),
            2,
            &["docs/a.md"],
        );
        assert!(matches!(merge(&gh, "o/r", 5).unwrap(), Outcome::Wait(_)));
        assert_eq!(gh.calls_starting("pr update-branch 5").len(), 1);
        assert!(gh.calls_starting("pr merge").is_empty());
        assert!(gh.calls_starting("pr ready").is_empty());
    }

    /// I4: CI still running is a wait, not a failure, and touches nothing.
    #[test]
    fn pending_ci_waits_and_red_ci_fails() {
        assert!(matches!(
            gate(&PrState {
                ci: Ci::Pending,
                ..green()
            }),
            Err(Stop::Wait(_))
        ));
        assert!(matches!(
            gate(&PrState {
                ci: Ci::Failed,
                ..green()
            }),
            Err(Stop::Fail(_))
        ));
        let gh = fake(
            pr_json("agents/next", &[READY_TO_MERGE, BY_AGENT], "IN_PROGRESS"),
            0,
            &["docs/a.md"],
        );
        assert!(matches!(merge(&gh, "o/r", 5).unwrap(), Outcome::Wait(_)));
        assert!(
            gh.calls_starting("pr ")
                .iter()
                .all(|c| c.starts_with("pr view"))
        );
    }

    #[test]
    fn gate_requires_e2e_when_labelled() {
        let mut pr = PrState {
            needs_e2e: true,
            ..green()
        };
        assert!(matches!(gate(&pr), Err(Stop::NeedsStation(_))));
        pr.station = Station::Failed;
        assert!(matches!(gate(&pr), Err(Stop::Fail(_))));
        pr.station = Station::Passed;
        assert!(gate(&pr).is_ok());
    }

    /// I1: a runtime crate in the diff needs the station run whether or not
    /// the label is there; its tests alone do not.
    #[test]
    fn runtime_diff_needs_a_station_run_without_the_label() {
        let pr = PrState {
            changed: vec!["crates/larp-gpu/src/host.rs".into()],
            ..green()
        };
        assert!(matches!(gate(&pr), Err(Stop::NeedsStation(_))));
        assert!(
            gate(&PrState {
                station: Station::Passed,
                ..pr.clone()
            })
            .is_ok()
        );
        let tests_only = PrState {
            changed: vec!["crates/larp-gpu/tests/host.rs".into()],
            ..green()
        };
        assert!(gate(&tests_only).is_ok());
        // The merge script puts the label back and waits; no merge.
        let gh = fake(
            pr_json("agents/next", &[READY_TO_MERGE, BY_AGENT], "SUCCESS"),
            0,
            &["crates/larp-gpu/src/host.rs"],
        );
        assert!(matches!(merge(&gh, "o/r", 5).unwrap(), Outcome::Wait(_)));
        assert_eq!(
            gh.calls_starting(
                "pr edit 5 --remove-label status:ready-to-merge --add-label needs-e2e"
            )
            .len(),
            1
        );
        assert!(gh.calls_starting("pr merge").is_empty());
    }

    /// I1: the approval is the reviewer's comment for exactly this head.
    #[test]
    fn approval_is_bound_to_the_head() {
        let with = |comments: Value| review_verdict(&comments, HEAD);
        assert_eq!(with(json!([])), Review::NotReviewed);
        assert_eq!(
            with(json!([{ "body": reviewer_marker("def", true) }])),
            Review::NotReviewed,
            "another commit's approval"
        );
        assert_eq!(
            with(json!([{ "body": "<!-- agent:reviewer -->\nlooks fine" }])),
            Review::NotReviewed
        );
        assert_eq!(
            with(json!([{ "body": format!("hi\n{}", reviewer_marker(HEAD, true)) }])),
            Review::NotReviewed,
            "not the first line"
        );
        assert_eq!(with(json!([approval()])), Review::Approved);
        assert_eq!(
            with(json!([approval(), { "body": reviewer_marker(HEAD, false) }])),
            Review::ChangesRequested
        );
        assert_eq!(
            with(json!([{ "body": reviewer_marker(HEAD, false) }, approval()])),
            Review::Approved
        );
        // The label alone is not an approval: back to the reviewer.
        let mut v = pr_json("agents/next", &[READY_TO_MERGE, BY_AGENT], "SUCCESS");
        v["comments"] = json!([{ "body": reviewer_marker("old", true) }]);
        let gh = fake(v, 0, &["docs/a.md"]);
        assert!(matches!(merge(&gh, "o/r", 5).unwrap(), Outcome::Wait(_)));
        assert_eq!(
            gh.calls_starting(
                "pr edit 5 --remove-label status:ready-to-merge --add-label status:needs-review"
            )
            .len(),
            1
        );
        assert!(gh.calls_starting("pr merge").is_empty());
    }

    #[test]
    fn gate_rejects_changes_requested() {
        let pr = PrState {
            review: Review::ChangesRequested,
            ..green()
        };
        assert!(matches!(gate(&pr), Err(Stop::Fail(_))));
    }

    #[test]
    fn gate_passes_when_all_green() {
        assert!(gate(&green()).is_ok());
    }

    /// I1: the guard, xtask, the root build files, CI and the agents' own
    /// files are merged by people.
    #[test]
    fn guard_and_build_files_go_to_a_person() {
        for f in [
            "xtask/src/policy.rs",
            "xtask/src/agents/guard.rs",
            "Cargo.toml",
            "Cargo.lock",
            "rust-toolchain.toml",
            "scripts/agents/run.ps1",
            ".githooks/pre-push",
            ".claude/settings.json",
            ".claude/agents/worker.md",
            ".github/workflows/ci.yml",
            ".cargo/config.toml",
        ] {
            let pr = PrState {
                changed: vec!["docs/a.md".into(), f.into()],
                ..green()
            };
            assert!(matches!(gate(&pr), Err(Stop::Human(_))), "{f}");
        }
        for f in [
            "crates/larp-gpu/Cargo.toml",
            "docs/agents/workflow.md",
            "CLAUDE.md",
        ] {
            assert!(!is_human_path(f), "{f}");
        }
        let gh = fake(
            pr_json("agents/next", &[READY_TO_MERGE, BY_AGENT], "SUCCESS"),
            0,
            &["crates/larp-gpu/src/a.rs", "Cargo.lock"],
        );
        assert!(matches!(merge(&gh, "o/r", 5).unwrap(), Outcome::Human(_)));
        assert_eq!(
            gh.calls_starting(
                "pr edit 5 --remove-label status:ready-to-merge --add-label status:needs-human"
            )
            .len(),
            1
        );
        assert!(gh.calls_starting("pr merge").is_empty());
        // A renamed guard file counts by its old name too.
        let gh = FakeGh::default()
            .answer(
                "pr view",
                pr_json("agents/next", &[READY_TO_MERGE, BY_AGENT], "SUCCESS"),
            )
            .answer("api user", json!({"login": "owner"}))
            .answer(
                "api",
                json!({"behind_by": 0, "files": [{"filename": "docs/x.rs", "previous_filename": "xtask/src/main.rs"}]}),
            );
        assert!(
            pr_state(&gh, "o/r", 5)
                .unwrap()
                .changed
                .iter()
                .any(|p| p == "xtask/src/main.rs")
        );
    }

    #[test]
    fn a_diff_too_long_to_list_goes_to_a_person() {
        let files: Vec<String> = (0..COMPARE_FILE_LIMIT)
            .map(|i| format!("docs/{i}.md"))
            .collect();
        let files: Vec<&str> = files.iter().map(String::as_str).collect();
        let gh = fake(
            pr_json("agents/next", &[READY_TO_MERGE, BY_AGENT], "SUCCESS"),
            0,
            &files,
        );
        assert!(matches!(merge(&gh, "o/r", 5).unwrap(), Outcome::Human(_)));
    }

    /// I1: an agent PR is labelled `by:agent`; without it, only a PR from
    /// someone other than the agents' account is merged.
    #[test]
    fn author_must_be_labelled_agent_or_another_person() {
        let gh = fake(
            pr_json("agents/next", &[READY_TO_MERGE], "SUCCESS"),
            0,
            &["docs/a.md"],
        );
        assert!(matches!(merge(&gh, "o/r", 5).unwrap(), Outcome::Human(_)));
        assert!(gh.calls_starting("pr merge").is_empty());
        let mut v = pr_json("agents/next", &[READY_TO_MERGE], "SUCCESS");
        v["author"] = json!({"login": "someone-else"});
        let gh = fake(v, 0, &["docs/a.md"]);
        assert!(matches!(merge(&gh, "o/r", 5).unwrap(), Outcome::Merged(_)));
    }

    /// I5: the merge closes the issue the agent branch is for.
    #[test]
    fn merge_squashes_with_head_pinned_and_closes_the_issue() {
        let gh = fake(
            pr_json("agents/next", &[READY_TO_MERGE, BY_AGENT], "SUCCESS"),
            0,
            &["docs/a.md"],
        );
        assert!(matches!(merge(&gh, "o/r", 5).unwrap(), Outcome::Merged(_)));
        assert_eq!(gh.calls_starting("pr ready 5").len(), 1);
        assert_eq!(
            gh.calls_starting("pr merge 5 --squash --match-head-commit abc")
                .len(),
            1
        );
        assert_eq!(
            gh.calls_starting("issue close 12 --reason completed").len(),
            1
        );
        assert_eq!(linked_issue("fix/12-tile-slack"), Some(12));
        assert_eq!(linked_issue("Sam_Belobug"), None);
        assert_eq!(linked_issue("docs/agent-automation"), None);
    }

    #[test]
    fn merge_refuses_wrong_base_and_changes_requested() {
        let gh = fake(
            pr_json("staging", &[BY_AGENT], "SUCCESS"),
            3,
            &["docs/a.md"],
        );
        assert!(merge(&gh, "o/r", 5).is_err());
        assert!(gh.calls_starting("pr update-branch").is_empty());
        assert!(gh.calls_starting("pr merge").is_empty());
        let gh = fake(
            pr_json(
                "agents/next",
                &[READY_TO_MERGE, CHANGES_REQUESTED, BY_AGENT],
                "SUCCESS",
            ),
            0,
            &["docs/a.md"],
        );
        assert!(merge(&gh, "o/r", 5).is_err());
        assert!(gh.calls_starting("pr merge").is_empty());
    }

    #[test]
    fn label_names_exist() {
        let known = |l: &str| crate::agents::labels::LABELS.iter().any(|x| x.0 == l);
        for l in [
            CHANGES_REQUESTED,
            NEEDS_E2E,
            NEEDS_HUMAN,
            NEEDS_REVIEW,
            READY_TO_MERGE,
            BY_AGENT,
        ] {
            assert!(known(l), "{l}");
        }
    }

    #[test]
    fn station_verdict_uses_newest_report_for_this_head() {
        let m = station_marker("abc");
        let c = json!([
            {"body": format!("{m}\nRESULT: FAIL")},
            {"body": format!("{m}\nRESULT: PASS")},
        ]);
        assert_eq!(station_verdict(&c, "abc"), Station::Passed);
        let c = json!([
            {"body": format!("{m}\nRESULT: PASS")},
            {"body": format!("{m}\nRESULT: FAIL")},
        ]);
        assert_eq!(station_verdict(&c, "abc"), Station::Failed);
        assert_eq!(station_verdict(&json!([]), "abc"), Station::NotRun);
    }

    #[test]
    fn station_verdict_rejects_forgeries() {
        let m = station_marker("abc");
        let forged = |body: String| station_verdict(&json!([{ "body": body }]), "abc");
        // another head's report
        assert_eq!(
            forged(format!("{}\nRESULT: PASS", station_marker("def"))),
            Station::NotRun
        );
        // the old marker, without a sha
        assert_eq!(
            forged("<!-- agent:station-run -->\nRESULT: PASS".into()),
            Station::NotRun
        );
        // a FAIL report quoting PASS
        assert_eq!(
            forged(format!(
                "{m}\nRESULT: FAIL\n> earlier: RESULT: PASS (stale)"
            )),
            Station::Failed
        );
        assert_eq!(forged(format!("{m}\nnot RESULT: PASS")), Station::Failed);
        // the marker is not the first line
        assert_eq!(forged(format!("hello\n{m}\nRESULT: PASS")), Station::NotRun);
        // PASS and FAIL both present
        assert_eq!(
            forged(format!("{m}\nRESULT: PASS\nRESULT: FAIL")),
            Station::Failed
        );
    }

    #[test]
    fn unknown_or_unfinished_ci_is_not_green() {
        for c in [
            json!({"conclusion": "SOMETHING_NEW"}),
            json!({"conclusion": ""}),
            json!({"status": "IN_PROGRESS"}),
            json!({"state": "PENDING"}),
        ] {
            let mut v = pr_json("agents/next", &[READY_TO_MERGE, BY_AGENT], "SUCCESS");
            v["statusCheckRollup"] = json!([{"conclusion": "SUCCESS"}, c]);
            let gh = fake(v, 0, &[]);
            assert_ne!(pr_state(&gh, "o/r", 5).unwrap().ci, Ci::Green);
        }
        assert_eq!(ci_state(&json!([])), Ci::Pending);
    }

    #[test]
    fn diff_lists_both_sides_of_a_move() {
        assert!(diff_args("a..b").contains(&"--no-renames"));
        let dir = std::env::temp_dir().join(format!("merge-rename-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("crates/x/src")).unwrap();
        std::fs::create_dir_all(dir.join("crates/x/tests")).unwrap();
        let git = |args: &[&str]| {
            let ok = std::process::Command::new("git")
                .args([
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@t",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .current_dir(&dir)
                .status()
                .unwrap()
                .success();
            assert!(ok, "git {args:?}");
        };
        git(&["init", "-q"]);
        std::fs::write(
            dir.join("crates/x/src/host.rs"),
            "fn host() { 1 }\n".repeat(20),
        )
        .unwrap();
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "a", "--no-verify"]);
        git(&["mv", "crates/x/src/host.rs", "crates/x/tests/host.rs"]);
        git(&["commit", "-q", "-m", "b", "--no-verify"]);
        let out = std::process::Command::new("git")
            .args(diff_args("HEAD~1..HEAD"))
            .current_dir(&dir)
            .output()
            .unwrap();
        let files: Vec<PathBuf> = String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(PathBuf::from)
            .collect();
        assert_eq!(
            test_only(&files).unwrap_err(),
            vec![PathBuf::from("crates/x/src/host.rs")]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
