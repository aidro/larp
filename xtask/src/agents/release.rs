//! Release: when a good point is reached, gather the facts the release writer
//! needs, check that every scenario passed on a station at `agents/next`'s
//! head, and open or update the one staging PR. Run by `run.ps1`, never by an
//! AI.
//!
//! Where station reports for `agents/next`'s head live: the staging PR's head
//! is `agents/next`, so `station-run` on the open staging PR reports exactly
//! that sha. With no open staging PR the newest PR merged into `agents/next`
//! is read instead (its comments are all the release has).

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::{Context, Result, ensure};
use serde::Serialize;
use serde_json::{Value, json};

use super::github::{Gh, RealGh, repo_name};
use super::merge::{self, station_marker};
use super::report::{self, RunReport, SKIPPED};
use super::scenario;
use super::station::{self, Budgets};
use super::station_run;

const NEXT: &str = "agents/next";
const STAGING: &str = "staging";
/// `agents release`'s exit code when this is not a good point to release.
pub const NOT_READY: i32 = 4;
const NEEDS_E2E: &str = "needs-e2e";
const MARKER: &str = "<!-- agent:release-writer -->";
/// The release writer's PR text: first line the title, then the body.
const PR_FILE: &str = "staging-pr.md";
/// The staging PR's sections (the spec's "What the staging PR contains").
pub const SECTIONS: [&str; 9] = [
    "Summary",
    "Features",
    "Fixes",
    "Contributions",
    "Hardware results",
    "Switch changes",
    "Known issues and regressions",
    "Roadmap",
    "Checks",
];

/// A good point: enough merges, a feature or a milestone closed, or forced.
pub fn good_point(
    merged_since: u32,
    feature_closed: bool,
    milestone_closed: bool,
    forced: bool,
    budgets: &Budgets,
) -> bool {
    merged_since >= budgets.good_point_merges || feature_closed || milestone_closed || forced
}

#[derive(Debug, Default, PartialEq, Eq, Serialize)]
pub struct SwitchDiff {
    pub added: Vec<String>,
    pub removed: Vec<String>,
}

/// The `LARP_*` names that appear in `head_sources` and not in
/// `base_sources` (added), and the other way round (removed).
pub fn switch_diff(base_sources: &[String], head_sources: &[String]) -> SwitchDiff {
    let all = |s: &[String]| {
        s.iter()
            .flat_map(|t| crate::switches::names(t))
            .collect::<BTreeSet<_>>()
    };
    let (base, head) = (all(base_sources), all(head_sources));
    SwitchDiff {
        added: head.difference(&base).cloned().collect(),
        removed: base.difference(&head).cloned().collect(),
    }
}

fn text(v: &Value) -> String {
    v.as_str().unwrap_or_default().to_string()
}

fn labels(v: &Value) -> Vec<String> {
    v["labels"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|l| l["name"].as_str().map(str::to_string))
        .collect()
}

fn list(gh: &dyn Gh, args: &[&str]) -> Result<Vec<Value>> {
    Ok(gh.json(args)?.as_array().cloned().unwrap_or_default())
}

/// The newest merge into `staging` (RFC 3339, so strings order by time), or
/// empty when there never was one.
fn last_staging_merge(gh: &dyn Gh) -> Result<String> {
    Ok(list(
        gh,
        &[
            "pr", "list", "--state", "merged", "--base", STAGING, "--limit", "20", "--json",
            "mergedAt",
        ],
    )?
    .iter()
    .map(|p| text(&p["mergedAt"]))
    .max()
    .unwrap_or_default())
}

fn merged_since(gh: &dyn Gh, since: &str) -> Result<Vec<Value>> {
    let mut prs = list(
        gh,
        &[
            "pr",
            "list",
            "--state",
            "merged",
            "--base",
            NEXT,
            "--limit",
            "200",
            "--json",
            "number,title,labels,author,mergedAt,body",
        ],
    )?;
    prs.retain(|p| text(&p["mergedAt"]).as_str() > since);
    Ok(prs)
}

fn closed_since(gh: &dyn Gh, since: &str) -> Result<Vec<Value>> {
    let mut issues = list(
        gh,
        &[
            "issue",
            "list",
            "--state",
            "closed",
            "--limit",
            "200",
            "--json",
            "number,title,labels,closedAt",
        ],
    )?;
    issues.retain(|i| text(&i["closedAt"]).as_str() > since);
    Ok(issues)
}

/// The one open PR `agents/next` -> `staging`, if any.
fn open_staging_pr(gh: &dyn Gh) -> Result<Option<Value>> {
    Ok(list(
        gh,
        &[
            "pr",
            "list",
            "--base",
            STAGING,
            "--head",
            NEXT,
            "--state",
            "open",
            "--json",
            "number,updatedAt,headRefOid,isDraft,labels,comments",
        ],
    )?
    .into_iter()
    .next())
}

/// What the router calls: is this a good point now? Merges and closed issues
/// count from the last merge into `staging`; with a staging PR already open,
/// only activity after its last update does.
pub fn good_point_now(gh: &dyn Gh, repo: &str, budgets: &Budgets, forced: bool) -> Result<bool> {
    if forced {
        return Ok(true);
    }
    let since = last_staging_merge(gh)?;
    let merged = merged_since(gh, &since)?;
    let closed = closed_since(gh, &since)?;
    let feature_closed = closed
        .iter()
        .any(|i| labels(i).iter().any(|l| l == "type:feature"));
    let milestones = list(
        gh,
        &[
            "api",
            &format!("repos/{repo}/milestones?state=closed&per_page=30"),
        ],
    )?;
    let milestone_closed = milestones
        .iter()
        .any(|m| text(&m["closed_at"]).as_str() > since.as_str());
    let count = u32::try_from(merged.len()).unwrap_or(u32::MAX);
    if !good_point(count, feature_closed, milestone_closed, false, budgets) {
        return Ok(false);
    }
    if let Some(pr) = open_staging_pr(gh)? {
        // A draft the loop opened waits for a station run (`needs-e2e`);
        // once the run is done the release looks at it again.
        if pr["isDraft"].as_bool() == Some(true) && !labels(&pr).iter().any(|l| l == NEEDS_E2E) {
            return Ok(true);
        }
        let updated = text(&pr["updatedAt"]);
        let newest = merged
            .iter()
            .map(|p| text(&p["mergedAt"]))
            .chain(closed.iter().map(|i| text(&i["closedAt"])))
            .max()
            .unwrap_or_default();
        if newest <= updated {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The reports in one station comment (as `report::to_markdown` writes it).
fn parse_station_comment(body: &str, sha: &str) -> Vec<RunReport> {
    let fp = body
        .lines()
        .find_map(|l| Some(l.split_once("hardware `")?.1.split_once('`')?.0))
        .unwrap_or_default();
    let ms = |c: &str| c.parse::<f64>().ok();
    body.lines()
        .filter(|l| l.starts_with('|'))
        .filter_map(|l| {
            let c: Vec<&str> = l
                .trim()
                .trim_matches('|')
                .split('|')
                .map(str::trim)
                .collect();
            if c.len() < 4 || c[0] == "scenario" || c[0].starts_with("---") {
                return None;
            }
            let has = |w: &str| c[1].contains(w);
            Some(RunReport {
                scenario: c[0].into(),
                fingerprint_id: fp.into(),
                commit: sha.into(),
                exit_code: 0,
                crashed: has("crash"),
                tdr: has("TDR"),
                out_of_memory: has("out of memory"),
                frame_ms_median: ms(c[2]),
                frame_ms_p95: ms(c[3]),
                notes: if c[1] == "skipped" {
                    vec![format!("{SKIPPED} not run on this hardware")]
                } else {
                    vec![]
                },
            })
        })
        .collect()
}

fn ran_ok(r: &RunReport) -> bool {
    !(r.crashed || r.tdr || r.out_of_memory || report::is_skipped(r))
}

#[derive(Debug, Serialize)]
pub struct MergedPr {
    pub number: u64,
    pub title: String,
    pub labels: Vec<String>,
    pub author: String,
    /// The `station:<id>` label, if a station tested it.
    pub station: Option<String>,
    pub merged_at: String,
}

#[derive(Debug, Serialize)]
pub struct IssueFact {
    pub number: u64,
    pub title: String,
    pub labels: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct ReleaseFacts {
    pub head_sha: String,
    pub staging_pr: Option<u64>,
    pub last_staging_merge: Option<String>,
    pub merged: Vec<MergedPr>,
    pub closed_issues: Vec<IssueFact>,
    /// The newest station report on the head, per fingerprint.
    pub station_reports: Vec<RunReport>,
    pub missing_scenarios: Vec<String>,
    pub switch_diff: SwitchDiff,
    /// Open issues the merged PRs mention.
    pub open_issues_touched: Vec<IssueFact>,
    /// The loop's own bookkeeping, not for the writer.
    #[serde(skip)]
    pub staging_labels: Vec<String>,
    #[serde(skip)]
    pub head_reported: bool,
    #[serde(skip)]
    pub marked_comments: Vec<String>,
}

impl ReleaseFacts {
    /// Why this is not ready for staging: a scenario no station passed on the head.
    pub fn refusal(&self) -> Option<String> {
        (!self.missing_scenarios.is_empty()).then(|| {
            format!(
                "no single station has passed {} on `{NEXT}` at {} (waiting for a station run)",
                self.missing_scenarios.join(", "),
                self.head_sha.chars().take(12).collect::<String>()
            )
        })
    }
}

/// `#123` mentions in `text`.
fn mentions(text: &str) -> BTreeSet<u64> {
    text.split('#')
        .skip(1)
        .filter_map(|t| {
            let d: String = t.chars().take_while(char::is_ascii_digit).collect();
            d.parse().ok()
        })
        .collect()
}

fn issue_fact(v: &Value) -> Option<IssueFact> {
    Some(IssueFact {
        number: v["number"].as_u64()?,
        title: text(&v["title"]),
        labels: labels(v),
    })
}

/// Gathers what the release writer needs. `scenarios`: the scenario names
/// every station must have passed; `sources(ref)`: the text of the `VICTORY_*`
/// lines in `*.rs` and `*.md` at a git ref.
pub fn release_facts(
    gh: &dyn Gh,
    scenarios: &[String],
    sources: &dyn Fn(&str) -> Result<String>,
) -> Result<ReleaseFacts> {
    let repo = repo_name(gh)?;
    let since = last_staging_merge(gh)?;
    let merged = merged_since(gh, &since)?;
    let closed = closed_since(gh, &since)?;
    let open_pr = open_staging_pr(gh)?;
    // The staging PR's head is `agents/next`'s, so its station reports are
    // bound to the right sha. With no PR there are no reports yet.
    let (head_sha, comments) = match &open_pr {
        Some(pr) => (text(&pr["headRefOid"]), pr["comments"].clone()),
        None => (
            text(&gh.json(&["api", &format!("repos/{repo}/commits/{NEXT}")])?["sha"]),
            json!([]),
        ),
    };
    ensure!(!head_sha.is_empty(), "no head sha for {NEXT}");

    let marker = station_marker(&head_sha);
    let mut latest: BTreeMap<String, Vec<RunReport>> = BTreeMap::new();
    let mut passed: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut head_reported = false;
    let mut marked_comments = Vec::new();
    for c in comments.as_array().into_iter().flatten() {
        let body = text(&c["body"]);
        if body.trim_start().starts_with(MARKER) {
            marked_comments.push(body.clone());
        }
        if body.lines().next().map(str::trim_end) != Some(marker.as_str()) {
            continue;
        }
        head_reported = true;
        let reports = parse_station_comment(&body, &head_sha);
        if merge::station_verdict(&json!([c]), &head_sha) == merge::Station::Passed
            && let Some(fp) = reports.first().map(|r| r.fingerprint_id.clone())
        {
            passed.entry(fp).or_default().extend(
                reports
                    .iter()
                    .filter(|r| ran_ok(r))
                    .map(|r| r.scenario.clone()),
            );
        }
        if let Some(fp) = reports.first().map(|r| r.fingerprint_id.clone()) {
            latest.insert(fp, reports);
        }
    }
    // One station must have passed every scenario: judged per fingerprint,
    // never pooled. The missing list is the closest station's.
    let missing_scenarios = passed
        .values()
        .map(|p| {
            scenarios
                .iter()
                .filter(|s| !p.contains(*s))
                .cloned()
                .collect::<Vec<_>>()
        })
        .min_by_key(Vec::len)
        .unwrap_or_else(|| scenarios.to_vec());

    let mentioned: BTreeSet<u64> = merged
        .iter()
        .flat_map(|p| mentions(&format!("{} {}", text(&p["title"]), text(&p["body"]))))
        .collect();
    let open_issues_touched = list(
        gh,
        &[
            "issue",
            "list",
            "--state",
            "open",
            "--limit",
            "200",
            "--json",
            "number,title,labels",
        ],
    )?
    .iter()
    .filter(|i| i["number"].as_u64().is_some_and(|n| mentioned.contains(&n)))
    .filter_map(issue_fact)
    .collect();

    Ok(ReleaseFacts {
        staging_pr: open_pr.as_ref().and_then(|p| p["number"].as_u64()),
        head_sha,
        last_staging_merge: Some(since).filter(|s| !s.is_empty()),
        merged: merged
            .iter()
            .filter_map(|p| {
                let l = labels(p);
                Some(MergedPr {
                    number: p["number"].as_u64()?,
                    title: text(&p["title"]),
                    station: l.iter().find(|x| x.starts_with("station:")).cloned(),
                    labels: l,
                    author: text(&p["author"]["login"]),
                    merged_at: text(&p["mergedAt"]),
                })
            })
            .collect(),
        closed_issues: closed.iter().filter_map(issue_fact).collect(),
        station_reports: latest.into_values().flatten().collect(),
        missing_scenarios,
        switch_diff: switch_diff(
            &[sources(&format!("origin/{STAGING}"))?],
            &[sources(&format!("origin/{NEXT}"))?],
        ),
        open_issues_touched,
        staging_labels: open_pr.as_ref().map(labels).unwrap_or_default(),
        head_reported,
        marked_comments,
    })
}

const NOT_RECORDED: &str = "not recorded";

/// The new text of `docs/tested-setups.md`: one row per fingerprint. A report
/// replaces the row of its fingerprint (the later commit of two wins); other
/// rows, and the text around the table, are kept. A fingerprint the table
/// does not know yet gets a row whose hardware columns say "not recorded" (a
/// run report holds only the fingerprint's id).
pub fn tested_setups_rows(reports: &[RunReport], existing: &str) -> String {
    let mut newest: BTreeMap<&str, Vec<&RunReport>> = BTreeMap::new();
    for r in reports {
        let group = newest.entry(r.fingerprint_id.as_str()).or_default();
        if group.last().is_some_and(|l| l.commit != r.commit) {
            group.clear();
        }
        group.push(r);
    }
    let cells = |l: &str| -> Vec<String> {
        l.trim()
            .trim_matches('|')
            .split('|')
            .map(|c| c.trim().to_string())
            .collect()
    };
    let columns = existing
        .lines()
        .find(|l| l.starts_with("| CPU"))
        .map_or(10, |l| cells(l).len());
    let row = |fp: &str, old: Option<Vec<String>>, group: &[&RunReport]| -> String {
        let mut c = old.unwrap_or_else(|| vec![NOT_RECORDED.to_string(); columns]);
        let timed = group.iter().find(|r| r.frame_ms_median.is_some());
        let bad = group.iter().any(|r| !report::is_skipped(r) && !ran_ok(r));
        c[6] = group[0].commit.chars().take(12).collect();
        c[7] = if bad { "fail" } else { "pass" }.into();
        c[8] = timed.map_or(NOT_RECORDED.into(), |r| {
            format!(
                "{:.1} / {:.1}",
                r.frame_ms_median.unwrap_or_default(),
                r.frame_ms_p95.unwrap_or_default()
            )
        });
        c[9] = fp.into();
        format!("| {} |", c.join(" | "))
    };
    let mut done = BTreeSet::new();
    let mut out: Vec<String> = Vec::new();
    for l in existing.lines() {
        let c = cells(l);
        let is_row =
            l.starts_with('|') && c.len() == columns && c[0] != "CPU" && !c[0].starts_with("---");
        match is_row.then(|| newest.get(c[9].as_str())).flatten() {
            Some(group) => {
                done.insert(c[9].clone());
                out.push(row(&c[9].clone(), Some(c), group));
            }
            None => out.push(l.to_string()),
        }
    }
    let at = out
        .iter()
        .rposition(|l| l.starts_with('|'))
        .map_or(out.len(), |i| i + 1);
    let fresh: Vec<String> = newest
        .iter()
        .filter(|(fp, _)| !done.contains(**fp))
        .map(|(fp, g)| row(fp, None, g))
        .collect();
    out.splice(at..at, fresh);
    out.join("\n") + "\n"
}

/// The gate's side effects, then its verdict: `Some(reason)` when this is not
/// ready. With no staging PR a draft is opened (label `needs-e2e`) so a
/// station run can report on `agents/next`'s head; with one, the reason is
/// said once on it, and `needs-e2e` is put back when the head has no report.
pub fn gate(
    gh: &dyn Gh,
    facts: &ReleaseFacts,
    fingerprint: Option<&str>,
) -> Result<Option<String>> {
    let Some(n) = facts.staging_pr else {
        gh.run(&[
            "pr",
            "create",
            "--draft",
            "--base",
            STAGING,
            "--head",
            NEXT,
            "--label",
            NEEDS_E2E,
            "--title",
            "chore: staging batch (waiting for a station run)",
            "--body",
            &format!(
                "{MARKER}
Placeholder: a station run on `{NEXT}` comes first, then the release writer fills this in."
            ),
        ])?;
        return Ok(Some(
            "opened a draft staging PR; waiting for a station run".into(),
        ));
    };
    let Some(why) = facts.refusal() else {
        return Ok(None);
    };
    let by = fingerprint.map_or(String::new(), |f| {
        format!(
            "

station {f}"
        )
    });
    let body = format!(
        "{MARKER}
Not ready for staging: {why}.{by}"
    );
    if !facts
        .marked_comments
        .iter()
        .any(|c| c.trim_end() == body.trim_end())
    {
        gh.run(&["pr", "comment", &n.to_string(), "--body", &body])?;
    }
    if !facts.head_reported && !facts.staging_labels.iter().any(|l| l == NEEDS_E2E) {
        gh.run(&["pr", "edit", &n.to_string(), "--add-label", NEEDS_E2E])?;
    }
    Ok(Some(why))
}

/// Opens the staging PR, or edits the open one: never a second.
pub fn publish_pr(gh: &dyn Gh, title: &str, body_file: &str) -> Result<String> {
    match open_staging_pr(gh)? {
        Some(pr) => {
            let n = pr["number"].as_u64().context("the open PR has no number")?;
            gh.run(&[
                "pr",
                "edit",
                &n.to_string(),
                "--title",
                title,
                "--body-file",
                body_file,
            ])?;
            if pr["isDraft"].as_bool() == Some(true) {
                gh.run(&["pr", "ready", &n.to_string()])?;
            }
            Ok(format!("updated the open staging PR #{n}"))
        }
        None => {
            gh.run(&[
                "pr",
                "create",
                "--base",
                STAGING,
                "--head",
                NEXT,
                "--title",
                title,
                "--body-file",
                body_file,
            ])?;
            Ok(format!("opened the staging PR {NEXT} -> {STAGING}"))
        }
    }
}

/// Splits the writer's file into title and body and checks the nine sections.
fn split_pr_text(file: &str) -> Result<(String, String)> {
    let (title, body) = file.split_once('\n').unwrap_or((file, ""));
    let title = title.trim().trim_start_matches('#').trim();
    ensure!(
        !title.is_empty(),
        "the first line of {PR_FILE} is the title"
    );
    for s in SECTIONS {
        ensure!(
            body.lines()
                .any(|l| l.trim_start_matches('#').trim().trim_matches('*') == s),
            "{PR_FILE} has no `{s}` section"
        );
    }
    Ok((title.to_string(), body.trim_start().to_string()))
}

fn git_sources(root: &Path, git_ref: &str) -> Result<String> {
    let out = std::process::Command::new("git")
        .args([
            "grep", "-h", "-e", "VICTORY_", git_ref, "--", "*.rs", "*.md",
        ])
        .current_dir(root)
        .output()
        .context("running git")?;
    // Exit 1: no match.
    ensure!(
        out.status.success() || out.status.code() == Some(1),
        "git grep {git_ref}: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Takes away the writer's text from an earlier release, so `--publish`
/// only ever sends what this run's writer wrote.
fn clear_old_pr_text(runs: &Path) -> Result<()> {
    for f in [PR_FILE, "staging-pr-body.md"] {
        match std::fs::remove_file(runs.join(f)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(e).with_context(|| format!("removing the old agent-runs/{f}"));
            }
            _ => {}
        }
    }
    Ok(())
}

/// `agents release` (facts, then the gate) or `agents release --publish`.
pub fn run(root: &Path, publish: bool) -> Result<()> {
    let st = station::load(root)?;
    let subs = st.as_ref().map_or_else(
        || report::Redactions::new(vec![]),
        |s| station_run::redactions(root, s),
    );
    let redact = |t: &str| t.lines().map(|l| subs.apply(l) + "\n").collect::<String>();
    let runs = root.join("agent-runs");
    std::fs::create_dir_all(&runs)?;
    let gh = RealGh;
    if publish {
        let file = std::fs::read_to_string(runs.join(PR_FILE))
            .with_context(|| format!("the release writer left no agent-runs/{PR_FILE}"))?;
        let (title, body) = split_pr_text(&redact(&file))?;
        let out = runs.join("staging-pr-body.md");
        std::fs::write(&out, body)?;
        println!("{}", publish_pr(&gh, &title, &out.to_string_lossy())?);
        return Ok(());
    }
    clear_old_pr_text(&runs)?;
    let names: Vec<String> = scenario::load_dir(&root.join("scripts/agents/scenarios"))?
        .into_iter()
        .map(|s| s.name)
        .collect();
    let facts = release_facts(&gh, &names, &|r| git_sources(root, r))?;
    std::fs::write(
        runs.join("release-facts.json"),
        redact(&serde_json::to_string_pretty(&facts)?),
    )?;
    let existing = std::fs::read_to_string(root.join("docs/tested-setups.md"))?;
    std::fs::write(
        runs.join("tested-setups.md"),
        tested_setups_rows(&facts.station_reports, &existing),
    )?;
    let fp = st.as_ref().map(|s| s.fingerprint.id());
    if let Some(why) = gate(&gh, &facts, fp.as_deref())? {
        eprintln!("not ready for staging: {why}");
        std::process::exit(NOT_READY);
    }
    println!("release facts written to agent-runs/release-facts.json");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::github::FakeGh;

    /// Minor (final review): an old staging-pr.md is never published again.
    #[test]
    fn facts_step_clears_the_old_pr_text() {
        let dir = std::env::temp_dir().join(format!("release-old-pr-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(PR_FILE), "# old\n").unwrap();
        std::fs::write(dir.join("staging-pr-body.md"), "old").unwrap();
        clear_old_pr_text(&dir).unwrap();
        assert!(!dir.join(PR_FILE).exists() && !dir.join("staging-pr-body.md").exists());
        // Nothing there is fine too.
        clear_old_pr_text(&dir).unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

    fn rep(scenario: &str, fp: &str, crashed: bool) -> RunReport {
        RunReport {
            scenario: scenario.into(),
            fingerprint_id: fp.into(),
            commit: SHA.into(),
            exit_code: 0,
            crashed,
            tdr: false,
            out_of_memory: false,
            frame_ms_median: Some(7.0),
            frame_ms_p95: Some(9.5),
            notes: vec![],
        }
    }

    fn names(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    fn fake(open_pr: Value, station_comments: Value) -> FakeGh {
        FakeGh::default()
            .answer("repo view", json!({"nameWithOwner": "o/r"}))
            .answer("pr list --state merged --base staging", json!([]))
            .answer(
                "pr list --state merged --base agents/next",
                json!([{"number": 5, "title": "fix: x (#3)", "body": "", "mergedAt": "2026-11-27T10:00:00Z",
                        "author": {"login": "sam"}, "labels": [{"name": "station:ab"}]}]),
            )
            .answer("issue list --state closed", json!([]))
            .answer(
                "issue list --state open",
                json!([{"number": 3, "title": "t", "labels": []}]),
            )
            .answer("pr list --base staging", open_pr)
            .answer("api repos/o/r/commits/agents/next", json!({"sha": SHA}))
            .answer("pr view 5", json!({"comments": station_comments}))
    }

    fn open(comments: Value) -> Value {
        json!([{"number": 9, "updatedAt": "x", "headRefOid": SHA, "comments": comments}])
    }

    fn no_sources(_: &str) -> Result<String> {
        Ok(String::new())
    }

    fn comment(reports: &[RunReport]) -> Value {
        json!({"body": report::to_markdown(SHA, reports, &[])})
    }

    #[test]
    fn good_point_at_ten_merges() {
        assert!(good_point(10, false, false, false, &Budgets::default()));
    }

    #[test]
    fn no_good_point_at_nine() {
        assert!(!good_point(9, false, false, false, &Budgets::default()));
    }

    #[test]
    fn forced_is_good_point() {
        assert!(good_point(0, false, false, true, &Budgets::default()));
        assert!(good_point(0, true, false, false, &Budgets::default()));
        assert!(good_point(0, false, true, false, &Budgets::default()));
        let gh = FakeGh::default();
        assert!(good_point_now(&gh, "o/r", &Budgets::default(), true).unwrap());
        assert!(gh.calls.borrow().is_empty());
    }

    #[test]
    fn switch_diff_finds_added_and_removed() {
        let d = switch_diff(
            &names(&["a LARP_OLD b LARP_KEEP"]),
            &names(&["LARP_KEEP and LARP_NEW"]),
        );
        assert_eq!(d.added, ["LARP_NEW"]);
        assert_eq!(d.removed, ["LARP_OLD"]);
    }

    #[test]
    fn release_refuses_without_station_pass() {
        let gh = fake(open(json!([])), json!([]));
        let f = release_facts(&gh, &names(&["boot-to-menu"]), &no_sources).unwrap();
        assert_eq!(f.missing_scenarios, ["boot-to-menu"]);
        assert!(f.refusal().unwrap().contains("boot-to-menu"));
        assert_eq!(f.staging_pr, Some(9));
        // A failing report does not count either.
        let bad = comment(&[rep("boot-to-menu", "fp1", true)]);
        let gh = fake(open(json!([bad])), json!([]));
        let f = release_facts(&gh, &names(&["boot-to-menu"]), &no_sources).unwrap();
        assert!(f.refusal().is_some());
    }

    #[test]
    fn release_ready_when_one_station_passed_every_scenario() {
        let good = comment(&[
            rep("boot-to-menu", "fp1", false),
            rep("replay", "fp1", false),
        ]);
        let gh = fake(open(json!([good])), json!([]));
        let f = release_facts(&gh, &names(&["boot-to-menu", "replay"]), &no_sources).unwrap();
        assert!(f.refusal().is_none(), "{:?}", f.missing_scenarios);
        assert_eq!(f.station_reports.len(), 2);
        assert_eq!(f.merged[0].station.as_deref(), Some("station:ab"));
        assert_eq!(f.open_issues_touched[0].number, 3);
        assert_eq!(gate(&gh, &f, None).unwrap(), None);
        assert!(gh.calls_starting("pr create").is_empty());
    }

    #[test]
    fn pass_is_per_fingerprint_not_pooled() {
        let a = comment(&[rep("boot-to-menu", "fp1", false)]);
        let b = comment(&[rep("replay", "fp2", false)]);
        let gh = fake(open(json!([a, b])), json!([]));
        let f = release_facts(&gh, &names(&["boot-to-menu", "replay"]), &no_sources).unwrap();
        assert_eq!(f.missing_scenarios.len(), 1, "{:?}", f.missing_scenarios);
        assert!(f.refusal().is_some());
    }

    #[test]
    fn draft_created_when_none_open_and_not_twice() {
        let gh = fake(json!([]), json!([]));
        let f = release_facts(&gh, &names(&["boot-to-menu"]), &no_sources).unwrap();
        let why = gate(&gh, &f, None).unwrap().unwrap();
        assert!(why.contains("waiting for a station run"));
        let c = gh.calls_starting("pr create");
        assert_eq!(c.len(), 1);
        assert!(c[0].contains("--draft") && c[0].contains("--base staging"));
        assert!(c[0].contains("--label needs-e2e"));
        // Once it is open, the next run makes no second one.
        let gh = fake(open(json!([])), json!([]));
        let f = release_facts(&gh, &names(&["boot-to-menu"]), &no_sources).unwrap();
        gate(&gh, &f, None).unwrap();
        assert!(gh.calls_starting("pr create").is_empty());
    }

    #[test]
    fn head_moved_readds_needs_e2e() {
        // A report for another sha does not count: the head has none.
        let old = json!({"body": report::to_markdown(
            "ffffffffffffffffffffffffffffffffffffffff", &[rep("boot-to-menu", "fp1", false)], &[])});
        let gh = fake(open(json!([old])), json!([]));
        let f = release_facts(&gh, &names(&["boot-to-menu"]), &no_sources).unwrap();
        gate(&gh, &f, None).unwrap();
        assert_eq!(
            gh.calls_starting("pr edit 9 --add-label needs-e2e").len(),
            1
        );
        // A failing report on the head itself does not ask for another run.
        let bad = comment(&[rep("boot-to-menu", "fp1", true)]);
        let gh = fake(open(json!([bad])), json!([]));
        let f = release_facts(&gh, &names(&["boot-to-menu"]), &no_sources).unwrap();
        gate(&gh, &f, None).unwrap();
        assert!(gh.calls_starting("pr edit").is_empty());
    }

    #[test]
    fn reason_comment_posted_once() {
        let gh = fake(open(json!([])), json!([]));
        let f = release_facts(&gh, &names(&["boot-to-menu"]), &no_sources).unwrap();
        gate(&gh, &f, Some("abc")).unwrap();
        let posted = gh.calls_starting("pr comment 9");
        assert_eq!(posted.len(), 1);
        assert!(posted[0].contains("<!-- agent:release-writer -->"));
        // The same reason is already on the PR: nothing is posted again.
        let body = posted[0].split("--body ").nth(1).unwrap().to_string();
        let gh = fake(open(json!([{"body": body}])), json!([]));
        let f = release_facts(&gh, &names(&["boot-to-menu"]), &no_sources).unwrap();
        gate(&gh, &f, Some("abc")).unwrap();
        assert!(gh.calls_starting("pr comment").is_empty());
    }

    #[test]
    fn one_open_staging_pr() {
        let gh = fake(open(json!([])), json!([]));
        publish_pr(&gh, "feat: batch", "body.md").unwrap();
        assert_eq!(gh.calls_starting("pr edit 9").len(), 1);
        assert!(gh.calls_starting("pr create").is_empty());
        // A draft is marked ready.
        let gh = fake(
            json!([{"number": 9, "isDraft": true, "headRefOid": SHA, "comments": []}]),
            json!([]),
        );
        publish_pr(&gh, "feat: batch", "body.md").unwrap();
        assert_eq!(gh.calls_starting("pr ready 9").len(), 1);
        let gh = fake(json!([]), json!([]));
        publish_pr(&gh, "feat: batch", "body.md").unwrap();
        assert_eq!(
            gh.calls_starting("pr create --base staging --head agents/next")
                .len(),
            1
        );
    }

    #[test]
    fn pr_text_needs_the_nine_sections() {
        let body: String = SECTIONS
            .iter()
            .map(|s| format!("## {s}\n\nx\n\n"))
            .collect();
        let (t, b) = split_pr_text(&format!("feat: batch\n\n{body}")).unwrap();
        assert_eq!(t, "feat: batch");
        assert!(b.starts_with("## Summary"));
        assert!(split_pr_text("feat: batch\n\n## Summary\n").is_err());
    }

    const TABLE: &str = "# T\n\n| CPU | GPU (VRAM) | RAM | driver | Windows | console profile | last commit tested | result | median / p95 ms | fingerprint |\n|---|---|---|---|---|---|---|---|---|---|\n| c1 | g1 | 8 GB | d | w | p | old | pass | 1.0 / 2.0 | fp1 |\n| c0 | g0 | 8 GB | d | w | p | not recorded | reported | not recorded | |\n\nAfter.\n";

    #[test]
    fn tested_setups_replaces_same_fingerprint_keeps_others() {
        let out = tested_setups_rows(
            &[
                rep("boot-to-menu", "fp1", false),
                rep("boot-to-menu", "fp2", true),
            ],
            TABLE,
        );
        let rows: Vec<&str> = out
            .lines()
            .filter(|l| l.starts_with("| c") || l.contains("fp2"))
            .collect();
        assert_eq!(
            rows[0],
            "| c1 | g1 | 8 GB | d | w | p | 0123456789ab | pass | 7.0 / 9.5 | fp1 |"
        );
        assert!(rows[1].starts_with("| c0 | g0 |"), "{out}");
        assert!(
            rows[2].contains("fail") && rows[2].ends_with("| fp2 |"),
            "{out}"
        );
        assert_eq!(out.lines().next(), TABLE.lines().next());
        assert!(out.contains("| CPU | GPU (VRAM) |"));
        assert!(out.ends_with("\nAfter.\n"));
        assert_eq!(out.matches("fp1").count(), 1);
    }
}
