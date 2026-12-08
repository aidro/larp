//! What this PC does next: reads the board (issue and PR labels and the
//! agents' comments), picks the most urgent item it may do, and claims it.

use anyhow::Result;
use serde::Serialize;
use serde_json::Value;

use super::github::Gh;
use super::merge::{self, Ci};
use super::station::Station;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Agent {
    Triage,
    Planner,
    Worker,
    TestAuthor,
    Reviewer,
    StationRun,
    Analyst,
    ReleaseWriter,
    Merge,
}

impl Agent {
    /// The `.claude/agents/<name>.md` file name (AI agents) or the xtask
    /// command (`station-run`, `merge`).
    pub fn name(&self) -> &'static str {
        match self {
            Agent::Triage => "triage",
            Agent::Planner => "planner",
            Agent::Worker => "worker",
            Agent::TestAuthor => "test-author",
            Agent::Reviewer => "reviewer",
            Agent::StationRun => "station-run",
            Agent::Analyst => "analyst",
            Agent::ReleaseWriter => "release-writer",
            Agent::Merge => "merge",
        }
    }

    /// Whether Claude does this job (else an xtask command does).
    pub fn is_ai(&self) -> bool {
        !matches!(self, Agent::StationRun | Agent::Merge)
    }

    /// The AI agents, for checks that each has its file.
    // Used by the agent-file checks and run loop (plan Tasks 6 and 7).
    #[allow(dead_code)]
    pub const AI: &[Agent] = &[
        Agent::Triage,
        Agent::Planner,
        Agent::Worker,
        Agent::TestAuthor,
        Agent::Reviewer,
        Agent::Analyst,
        Agent::ReleaseWriter,
    ];
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Kind {
    Issue,
    Pr,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Job {
    pub agent: Agent,
    pub number: u64,
    pub kind: Kind,
    pub prompt: String,
}

/// One issue or PR as the router sees it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Item {
    pub number: u64,
    pub is_pr: bool,
    pub labels: Vec<String>,
    /// Unix seconds.
    pub updated_at: u64,
    pub ci_failed: bool,
    /// CI has not finished on the head (or has not started).
    pub ci_pending: bool,
    /// PRs: the head branch and the base branch.
    pub head_ref: String,
    pub base_ref: String,
    /// PRs: the newest station report for the head commit, if any.
    pub head_report: Option<merge::Station>,
    /// PRs: an analyst comment came after that report.
    pub analysed: bool,
    /// Comments by marker: `<!-- agent:<name> -->` (or `<!-- agent:<name> …`).
    pub worker_comments: u32,
    pub reviewer_comments: u32,
    pub station_comments: u32,
    pub analyst_comments: u32,
    /// The agents of the failed runs on this item (`<!-- agent:attempt:<name> -->`
    /// comments, posted by `release-claim --failed`).
    /// `(agent, status labels at the time)`: only those made under the item's
    /// current statuses count, so a new status starts the count again.
    pub failed_attempts: Vec<(String, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Next {
    Job(Job),
    /// Out of budget: label it `status:needs-human`.
    Escalate {
        number: u64,
        why: String,
    },
    Idle,
}

impl Item {
    /// The item's `status:` labels but the claim, sorted, joined with commas.
    pub fn status_key(&self) -> String {
        status_key(self.labels.iter().map(String::as_str))
    }

    fn has(&self, label: &str) -> bool {
        self.labels.iter().any(|l| l == label)
    }
}

/// What an item needs next, before budgets and claims: the priority rank
/// (lower first) and the agent. `None` when agents leave it alone.
fn want(i: &Item, station: &Station) -> Option<(u8, Agent)> {
    if i.has("status:needs-human") || i.has("status:needs-info") {
        return None;
    }
    // Ready but CI still running: the merge would only wait.
    if i.has("status:ready-to-merge") && i.ci_pending {
        return None;
    }
    // One station run per head: a report for it ends the run's job (the
    // staging PR's failed run is retried; station-run drops the label on a pass).
    let run_due = i.is_pr
        && i.has("needs-e2e")
        && match i.head_report {
            None => true,
            Some(r) => i.base_ref == "staging" && r == merge::Station::Failed,
        };
    let w = if i.has("status:ready-to-merge") && !i.ci_failed {
        (0, Agent::Merge)
    } else if i.is_pr && i.has("by:agent") && i.ci_failed {
        (1, Agent::Worker)
    } else if i.has("status:changes-requested") {
        (2, Agent::Worker)
    } else if run_due {
        if !station.is_station {
            return None;
        }
        (3, Agent::StationRun)
    } else if i.is_pr && i.head_report.is_some() && !i.analysed {
        (4, Agent::Analyst)
    } else if i.has("status:needs-review") {
        (5, Agent::Reviewer)
    } else if i.has("status:needs-tests") {
        (6, Agent::TestAuthor)
    } else if i.has("status:ready") {
        (7, Agent::Worker)
    } else if i.has("status:needs-plan") {
        (8, Agent::Planner)
    } else if i.has("status:new")
        || (!i.is_pr
            && !i
                .labels
                .iter()
                .any(|l| l.starts_with("status:") && l != "status:in-progress"))
    {
        // An issue opened without a template has no status yet: it is new.
        // One whose only status is a claim gets here only when the claim has
        // expired (`pick` skips fresh ones): its run died, so it is new again.
        (9, Agent::Triage)
    } else {
        return None;
    };
    Some(w)
}

/// Why the item is out of budget for this agent, if it is.
fn exhausted(i: &Item, agent: Agent, station: &Station) -> Option<String> {
    let b = &station.budgets;
    let failed = i
        .failed_attempts
        .iter()
        .filter(|(a, st)| a == agent.name() && *st == i.status_key())
        .count();
    if failed >= usize::try_from(b.worker_attempts).unwrap_or(usize::MAX) {
        return Some(format!(
            "{failed} runs of the {} agent changed nothing or failed",
            agent.name()
        ));
    }
    match agent {
        Agent::Worker
            if i.has("status:changes-requested") && i.reviewer_comments >= b.review_rounds =>
        {
            Some(format!(
                "{} review rounds without agreement",
                i.reviewer_comments
            ))
        }
        Agent::Worker if i.has("status:ready") && i.worker_comments >= b.worker_attempts => {
            Some(format!(
                "{} worker attempts without a PR that passed",
                i.worker_comments
            ))
        }
        _ => None,
    }
}

/// The most urgent item this station may do (pure). An item another station
/// claimed less than `claim_hours` ago is skipped.
pub fn pick(items: &[Item], station: &Station, now: u64, good_point: bool) -> Next {
    let claim_secs = u64::from(station.budgets.claim_hours) * 3600;
    // Issues an open PR is for (its `<type>/<n>-` branch): the PR carries them now.
    let with_pr: Vec<u64> = items
        .iter()
        .filter(|i| i.is_pr)
        .filter_map(|i| merge::linked_issue(&i.head_ref))
        .collect();
    let best = items
        .iter()
        .filter(|i| i.is_pr || !with_pr.contains(&i.number))
        .filter(|i| !(i.has("status:in-progress") && now.saturating_sub(i.updated_at) < claim_secs))
        .filter_map(|i| want(i, station).map(|(rank, agent)| (rank, i, agent)))
        .min_by_key(|(rank, i, _)| (*rank, i.number));
    let Some((_, i, agent)) = best else {
        return match good_point {
            true => Next::Job(Job {
                agent: Agent::ReleaseWriter,
                number: 0,
                kind: Kind::Pr,
                prompt: "A good point is reached: write the staging PR. Follow .claude/agents/release-writer.md and CLAUDE.md.".into(),
            }),
            false => Next::Idle,
        };
    };
    if let Some(why) = exhausted(i, agent, station) {
        return Next::Escalate {
            number: i.number,
            why,
        };
    }
    let (kind, what) = if i.is_pr {
        (Kind::Pr, "PR")
    } else {
        (Kind::Issue, "issue")
    };
    let prompt = match agent.is_ai() {
        true => format!(
            "Work on {what} #{}. Follow .claude/agents/{}.md and CLAUDE.md.",
            i.number,
            agent.name()
        ),
        false => format!("cargo xtask agents {} {}", agent.name(), i.number),
    };
    Next::Job(Job {
        agent,
        number: i.number,
        kind,
        prompt,
    })
}

/// Whether a comment starts with `<name>`'s marker: `<!-- agent:<name> -->`
/// or one with fields (`<!-- agent:<name> sha=… -->`).
fn marked(body: &str, name: &str) -> bool {
    body.trim_start()
        .strip_prefix("<!-- agent:")
        .and_then(|r| r.strip_prefix(name))
        .is_some_and(|r| r.starts_with(' '))
}

/// Counts the comments that start with `<name>`'s marker.
fn count_marked(comments: &Value, name: &str) -> u32 {
    let n = comments
        .as_array()
        .into_iter()
        .flatten()
        .filter(|c| c["body"].as_str().is_some_and(|b| marked(b, name)))
        .count();
    u32::try_from(n).unwrap_or(u32::MAX)
}

/// The newest station report for `head` and whether an analyst comment
/// follows it (comments are in posting order).
fn head_report(comments: &Value, head: &str) -> (Option<merge::Station>, bool) {
    if head.is_empty() {
        return (None, false);
    }
    let marker = merge::station_marker(head);
    let bodies: Vec<&str> = comments
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|c| c["body"].as_str())
        .collect();
    let Some(at) = bodies
        .iter()
        .rposition(|b| b.lines().next().map(str::trim_end) == Some(marker.as_str()))
    else {
        return (None, false);
    };
    let verdict = merge::station_verdict(&serde_json::json!([{ "body": bodies[at] }]), head);
    let analysed = bodies[at + 1..].iter().any(|b| marked(b, "analyst"));
    (Some(verdict), analysed)
}

/// The sorted `status:` labels but the claim, joined with commas.
fn status_key<'a>(labels: impl Iterator<Item = &'a str>) -> String {
    let mut v: Vec<&str> = labels
        .filter(|l| l.starts_with("status:") && *l != "status:in-progress")
        .collect();
    v.sort_unstable();
    v.join(",")
}

/// The `(agent, status)` in `<!-- agent:attempt:<name> status=<labels> -->`
/// comments.
fn failed_attempts(comments: &Value) -> Vec<(String, String)> {
    const PREFIX: &str = "<!-- agent:attempt:";
    comments
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|c| {
            let rest = c["body"].as_str()?.trim_start().strip_prefix(PREFIX)?;
            let (agent, status) = rest.split(" -->").next()?.split_once(" status=")?;
            Some((agent.to_string(), status.to_string()))
        })
        .collect()
}

/// Parses `gh issue list` / `gh pr list` JSON (with `comments`).
pub fn items_from_json(v: &Value, is_pr: bool) -> Vec<Item> {
    v.as_array()
        .into_iter()
        .flatten()
        .filter_map(|e| {
            let c = &e["comments"];
            let head = e["headRefOid"].as_str().unwrap_or_default();
            let (report, analysed) = head_report(c, head);
            Some(Item {
                number: e["number"].as_u64()?,
                is_pr,
                labels: e["labels"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|l| l["name"].as_str().map(str::to_string))
                    .collect(),
                updated_at: e["updatedAt"].as_str().and_then(unix_seconds).unwrap_or(0),
                ci_failed: e["statusCheckRollup"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|s| {
                        matches!(
                            s["conclusion"].as_str(),
                            Some(
                                "FAILURE" | "ERROR" | "TIMED_OUT" | "CANCELLED" | "ACTION_REQUIRED"
                            )
                        )
                    }),
                ci_pending: is_pr && merge::ci_state(&e["statusCheckRollup"]) == Ci::Pending,
                head_ref: e["headRefName"].as_str().unwrap_or_default().into(),
                base_ref: e["baseRefName"].as_str().unwrap_or_default().into(),
                head_report: report,
                analysed,
                worker_comments: count_marked(c, "worker"),
                reviewer_comments: count_marked(c, "reviewer"),
                station_comments: count_marked(c, "station-run"),
                analyst_comments: count_marked(c, "analyst"),
                failed_attempts: failed_attempts(c),
            })
        })
        .collect()
}

/// `2026-11-27T16:40:00Z` (or with fractional seconds) as Unix seconds.
pub fn unix_seconds(rfc3339: &str) -> Option<u64> {
    let s = rfc3339.trim();
    let num = |r: std::ops::Range<usize>| s.get(r)?.parse::<i64>().ok();
    if s.len() < 20 || s.as_bytes()[4] != b'-' || s.as_bytes()[10] != b'T' || !s.ends_with('Z') {
        return None;
    }
    let (y, m, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (hh, mm, ss) = (num(11..13)?, num(14..16)?, num(17..19)?);
    // Days from 1970-01-01 (Howard Hinnant's days_from_civil).
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    u64::try_from(days * 86_400 + hh * 3600 + mm * 60 + ss).ok()
}

/// Picks the next job and claims it; out-of-budget items are labelled
/// `status:needs-human` on the way. With `dry_run` nothing is written: the
/// job is not claimed and escalations are only printed. `None`: nothing to do.
pub fn select_job(
    gh: &dyn Gh,
    repo: &str,
    mut items: Vec<Item>,
    station: &Station,
    now: u64,
    release: bool,
    dry_run: bool,
) -> Result<Option<Job>> {
    loop {
        match pick(&items, station, now, release) {
            Next::Idle => return Ok(None),
            Next::Escalate { number, why } => {
                if dry_run {
                    eprintln!("dry run: would escalate #{number} to status:needs-human: {why}");
                } else {
                    gh.run(&[
                        "api",
                        "-X",
                        "POST",
                        &format!("repos/{repo}/issues/{number}/labels"),
                        "-f",
                        "labels[]=status:needs-human",
                    ])?;
                    gh.run(&[
                        "issue",
                        "comment",
                        &number.to_string(),
                        "--body",
                        &format!(
                            "<!-- agent:router -->
Agents stopped here: {why}. A person decides the next step."
                        ),
                    ])?;
                }
                items.retain(|i| i.number != number);
            }
            Next::Job(job) => {
                if dry_run || job.number == 0 || claim(gh, repo, job.number, station, now)? {
                    return Ok(Some(job));
                }
                items.retain(|i| i.number != job.number);
            }
        }
    }
}

/// Labels the item `station:<id>` and `status:in-progress`, then reads its
/// label history. A `station:*` label of another station older than
/// `claim_hours` is a dead claim: it is taken off first. If another station
/// with a live claim labelled it first, takes its own label off and returns
/// false.
pub fn claim(gh: &dyn Gh, repo: &str, number: u64, station: &Station, now: u64) -> Result<bool> {
    let mine = format!("station:{}", station.id);
    gh.run(&[
        "label",
        "create",
        &mine,
        "--color",
        "c5def5",
        "--description",
        "Claimed by this station",
        "--force",
    ])?;
    gh.run(&[
        "api",
        "-X",
        "POST",
        &format!("repos/{repo}/issues/{number}/labels"),
        "-f",
        &format!("labels[]={mine}"),
        "-f",
        "labels[]=status:in-progress",
    ])?;
    let present: Vec<String> = gh
        .json(&["api", &format!("repos/{repo}/issues/{number}/labels")])?
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|l| l["name"].as_str().map(str::to_string))
        .collect();
    let events = gh.json(&[
        "api",
        &format!("repos/{repo}/issues/{number}/events"),
        "--paginate",
    ])?;
    // The latest time each station label still on the item was added.
    let mut added: Vec<(u64, String)> = Vec::new();
    for e in events
        .as_array()
        .into_iter()
        .flatten()
        .filter(|e| e["event"] == "labeled")
    {
        let Some(name) = e["label"]["name"]
            .as_str()
            .filter(|n| n.starts_with("station:") && present.iter().any(|p| p == n))
        else {
            continue;
        };
        let at = e["created_at"]
            .as_str()
            .and_then(unix_seconds)
            .unwrap_or(u64::MAX);
        match added.iter_mut().find(|(_, n)| n == name) {
            Some(slot) => slot.0 = slot.0.max(at),
            None => added.push((at, name.to_string())),
        }
    }
    // A claim that expired is taken over: its label goes, so it cannot win.
    let claim_secs = u64::from(station.budgets.claim_hours) * 3600;
    let stale: Vec<String> = added
        .iter()
        .filter(|(at, n)| *n != mine && now.saturating_sub(*at) >= claim_secs)
        .map(|(_, n)| n.clone())
        .collect();
    for n in &stale {
        // Another station may have removed it already (a 404): then it is gone all the same.
        if let Err(e) = gh.run(&[
            "api",
            "-X",
            "DELETE",
            &format!("repos/{repo}/issues/{number}/labels/{n}"),
        ]) {
            eprintln!("could not remove the expired claim {n} on #{number} (gone already?): {e}");
        }
    }
    added.retain(|(_, n)| !stale.contains(n));
    let first = added
        .iter()
        .min_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)))
        .map(|(_, n)| n.clone());
    match first {
        Some(f) if f != mine => {
            gh.run(&[
                "api",
                "-X",
                "DELETE",
                &format!("repos/{repo}/issues/{number}/labels/{mine}"),
            ])?;
            Ok(false)
        }
        _ => Ok(true),
    }
}

/// Takes this station's claim off an item when its job is done. The claim
/// never removed the item's own status label, so that is what is left (none:
/// an issue triage picks up again). With `failed` (the agent's name) the run
/// also counts as a failed attempt: a comment the router counts against the
/// `worker_attempts` budget, after which it escalates.
pub fn release(
    gh: &dyn Gh,
    repo: &str,
    number: u64,
    station: &Station,
    failed: Option<&str>,
) -> Result<()> {
    for l in [
        format!("station:{}", station.id),
        "status:in-progress".to_string(),
    ] {
        // Already gone is fine.
        let _ = gh.run(&[
            "api",
            "-X",
            "DELETE",
            &format!("repos/{repo}/issues/{number}/labels/{l}"),
        ]);
    }
    if let Some(agent) = failed {
        let present = gh.json(&["api", &format!("repos/{repo}/issues/{number}/labels")])?;
        let status = status_key(
            present
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|l| l["name"].as_str()),
        );
        gh.run(&[
            "issue",
            "comment",
            &number.to_string(),
            "--body",
            &format!(
                "<!-- agent:attempt:{agent} status={status} -->\nThe {agent} run on this item changed nothing or failed; the claim is released."
            ),
        ])?;
    }
    Ok(())
}

/// What a job can change on an item, as one line: its labels (but the
/// claim's) and its comment, review and head counts. The same before and
/// after a run means the agent did nothing.
pub fn snapshot(gh: &dyn Gh, number: u64, is_pr: bool) -> Result<String> {
    let n = number.to_string();
    let v = if is_pr {
        gh.json(&[
            "pr",
            "view",
            &n,
            "--json",
            "labels,comments,reviews,headRefOid",
        ])?
    } else {
        gh.json(&["issue", "view", &n, "--json", "labels,comments"])?
    };
    let mut labels: Vec<&str> = v["labels"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|l| l["name"].as_str())
        .filter(|l| *l != "status:in-progress" && !l.starts_with("station:"))
        .collect();
    labels.sort_unstable();
    let count = |k: &str| v[k].as_array().map_or(0, Vec::len);
    Ok(format!(
        "labels={} comments={} reviews={} head={}",
        labels.join(","),
        count("comments"),
        count("reviews"),
        v["headRefOid"].as_str().unwrap_or("")
    ))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::agents::github::FakeGh;
    use crate::agents::station::{Budgets, Fingerprint};

    const HOUR: u64 = 3600;
    const NOW: u64 = 1_800_000_000;

    fn station(is_station: bool) -> Station {
        Station {
            id: "st-aaaaaaaa".into(),
            game_dir: None,
            save_path: None,
            replay_capture: None,
            runtime_dir: None,
            is_station,
            rustflags: String::new(),
            fingerprint: Fingerprint::default(),
            budgets: Budgets::default(),
        }
    }

    fn item(number: u64, labels: &[&str]) -> Item {
        Item {
            number,
            labels: labels.iter().map(|l| l.to_string()).collect(),
            updated_at: NOW - 60,
            ..Default::default()
        }
    }

    fn job(n: &Next) -> (Agent, u64) {
        match n {
            Next::Job(j) => (j.agent, j.number),
            other => panic!("expected a job, got {other:?}"),
        }
    }

    #[test]
    fn names_match_agent_files() {
        assert_eq!(Agent::TestAuthor.name(), "test-author");
        assert_eq!(Agent::ReleaseWriter.name(), "release-writer");
        assert!(Agent::Worker.is_ai() && !Agent::Merge.is_ai() && !Agent::StationRun.is_ai());
    }

    #[test]
    fn ready_to_merge_beats_new() {
        let items = [
            item(1, &["status:new"]),
            Item {
                is_pr: true,
                ..item(2, &["status:ready-to-merge"])
            },
        ];
        assert_eq!(
            job(&pick(&items, &station(false), NOW, false)),
            (Agent::Merge, 2)
        );
    }

    #[test]
    fn priority_order() {
        let pr = |n, l: &[&str]| Item {
            is_pr: true,
            ..item(n, l)
        };
        let items = [
            item(10, &["status:new"]),
            item(11, &["status:needs-plan"]),
            item(12, &["status:ready"]),
            pr(13, &["status:needs-tests"]),
            pr(14, &["status:needs-review"]),
            Item {
                head_report: Some(merge::Station::Passed),
                ..pr(15, &[])
            },
            pr(16, &["needs-e2e"]),
            pr(17, &["status:changes-requested"]),
            Item {
                ci_failed: true,
                ..pr(18, &["by:agent"])
            },
            pr(19, &["status:ready-to-merge"]),
        ];
        let want = [
            (Agent::Merge, 19),
            (Agent::Worker, 18),
            (Agent::Worker, 17),
            (Agent::StationRun, 16),
            (Agent::Analyst, 15),
            (Agent::Reviewer, 14),
            (Agent::TestAuthor, 13),
            (Agent::Worker, 12),
            (Agent::Planner, 11),
            (Agent::Triage, 10),
        ];
        for k in 0..want.len() {
            let left = &items[..items.len() - k];
            assert_eq!(
                job(&pick(left, &station(true), NOW, false)),
                want[k],
                "with {} items",
                left.len()
            );
        }
    }

    #[test]
    fn good_point_comes_last() {
        assert_eq!(pick(&[], &station(false), NOW, false), Next::Idle);
        assert!(matches!(
            pick(&[], &station(false), NOW, true),
            Next::Job(Job {
                agent: Agent::ReleaseWriter,
                ..
            })
        ));
        let items = [item(1, &["status:new"])];
        assert_eq!(
            job(&pick(&items, &station(false), NOW, true)),
            (Agent::Triage, 1)
        );
    }

    #[test]
    fn non_station_skips_e2e() {
        let items = [Item {
            is_pr: true,
            ..item(5, &["needs-e2e"])
        }];
        assert_eq!(pick(&items, &station(false), NOW, false), Next::Idle);
    }

    #[test]
    fn station_takes_e2e() {
        let items = [Item {
            is_pr: true,
            ..item(5, &["needs-e2e"])
        }];
        assert_eq!(
            job(&pick(&items, &station(true), NOW, false)),
            (Agent::StationRun, 5)
        );
    }

    #[test]
    fn stale_claim_is_free() {
        let items = [Item {
            updated_at: NOW - 7 * HOUR,
            ..item(
                3,
                &["status:ready", "status:in-progress", "station:st-bbbbbbbb"],
            )
        }];
        assert_eq!(
            job(&pick(&items, &station(false), NOW, false)),
            (Agent::Worker, 3)
        );
    }

    #[test]
    fn fresh_claim_is_skipped() {
        let items = [Item {
            updated_at: NOW - HOUR,
            ..item(
                3,
                &["status:ready", "status:in-progress", "station:st-bbbbbbbb"],
            )
        }];
        assert_eq!(pick(&items, &station(false), NOW, false), Next::Idle);
    }

    #[test]
    fn review_rounds_exhausted_goes_to_human() {
        let items = [Item {
            is_pr: true,
            reviewer_comments: 3,
            ..item(4, &["status:changes-requested"])
        }];
        assert!(matches!(
            pick(&items, &station(false), NOW, false),
            Next::Escalate { number: 4, .. }
        ));
    }

    #[test]
    fn worker_attempts_exhausted_goes_to_human() {
        let items = [Item {
            worker_comments: 2,
            ..item(6, &["status:ready"])
        }];
        assert!(matches!(
            pick(&items, &station(false), NOW, false),
            Next::Escalate { number: 6, .. }
        ));
    }

    #[test]
    fn expired_claim_without_status_goes_to_triage_again() {
        let claimed = |age| Item {
            updated_at: NOW - age,
            ..item(1, &["status:in-progress", "station:st-bbbbbbbb"])
        };
        assert_eq!(
            job(&pick(&[claimed(7 * HOUR)], &station(false), NOW, false)),
            (Agent::Triage, 1)
        );
        assert_eq!(
            pick(&[claimed(HOUR)], &station(false), NOW, false),
            Next::Idle
        );
        // A PR with only a claim is not triaged.
        let pr = Item {
            is_pr: true,
            ..claimed(7 * HOUR)
        };
        assert_eq!(pick(&[pr], &station(false), NOW, false), Next::Idle);
    }

    #[test]
    fn failed_attempts_escalate_after_the_budget() {
        let failed = |n: usize, agent: &str| Item {
            failed_attempts: vec![(agent.to_string(), String::new()); n],
            ..item(1, &[])
        };
        assert_eq!(
            job(&pick(&[failed(1, "triage")], &station(false), NOW, false)),
            (Agent::Triage, 1)
        );
        assert!(matches!(
            pick(&[failed(2, "triage")], &station(false), NOW, false),
            Next::Escalate { number: 1, .. }
        ));
        // Another agent's failures do not count.
        assert_eq!(
            job(&pick(&[failed(2, "planner")], &station(false), NOW, false)),
            (Agent::Triage, 1)
        );
    }

    #[test]
    fn a_new_status_resets_the_failed_attempts() {
        let item = |labels: &[&str]| Item {
            failed_attempts: vec![("worker".to_string(), "status:ready".to_string()); 2],
            ..item(1, labels)
        };
        // Same status: out of budget.
        assert!(matches!(
            pick(&[item(&["status:ready"])], &station(false), NOW, false),
            Next::Escalate { .. }
        ));
        // The status moved on and came back as a different set: a fresh count.
        assert_eq!(
            job(&pick(
                &[item(&["status:ready", "status:needs-plan"])],
                &station(false),
                NOW,
                false
            )),
            (Agent::Worker, 1)
        );
    }

    #[test]
    fn parses_failed_attempt_comments() {
        let v = json!([{"number": 3, "labels": [], "updatedAt": "2026-11-27T16:40:05Z",
        "comments": [
            {"body": "<!-- agent:attempt:triage status=status:ready -->\nchanged nothing"},
            {"body": "<!-- agent:triage -->\nok"}
        ]}]);
        assert_eq!(
            items_from_json(&v, false)[0].failed_attempts,
            [("triage".to_string(), "status:ready".to_string())]
        );
    }

    #[test]
    fn release_removes_the_claim_and_counts_a_failure_only_when_asked() {
        let gh = FakeGh::default();
        release(&gh, "o/r", 5, &station(false), None).unwrap();
        assert_eq!(gh.calls_starting("api -X DELETE").len(), 2);
        assert!(gh.calls_starting("issue comment").is_empty());
        let gh = FakeGh::default().answer(
            "api repos/o/r/issues/5/labels",
            json!([{"name": "status:ready"}, {"name": "status:in-progress"}, {"name": "bug"}]),
        );
        release(&gh, "o/r", 5, &station(false), Some("triage")).unwrap();
        let c = gh.calls_starting("issue comment 5");
        assert_eq!(c.len(), 1);
        assert!(
            c[0].contains("<!-- agent:attempt:triage status=status:ready -->"),
            "{c:?}"
        );
    }

    #[test]
    fn snapshot_ignores_the_claim_and_sees_labels_and_comments() {
        let with = |labels: &[&str], comments: usize| {
            FakeGh::default().answer(
                "issue view 1",
                json!({
                    "labels": labels.iter().map(|l| json!({"name": l})).collect::<Vec<_>>(),
                    "comments": vec![json!({}); comments],
                }),
            )
        };
        let a = snapshot(
            &with(&["bug", "status:in-progress", "station:st-a"], 0),
            1,
            false,
        )
        .unwrap();
        assert_eq!(a, snapshot(&with(&["bug"], 0), 1, false).unwrap());
        assert_ne!(
            a,
            snapshot(&with(&["bug", "status:ready"], 0), 1, false).unwrap()
        );
        assert_ne!(a, snapshot(&with(&["bug"], 1), 1, false).unwrap());
    }

    #[test]
    fn human_items_are_left_alone() {
        let items = [
            item(7, &["status:new", "status:needs-human"]),
            item(8, &["status:needs-info"]),
        ];
        assert_eq!(pick(&items, &station(false), NOW, false), Next::Idle);
    }

    #[test]
    fn issue_without_status_goes_to_triage_but_a_plain_pr_does_not() {
        let Next::Job(j) = pick(&[item(1, &[])], &station(false), NOW, false) else {
            panic!()
        };
        assert_eq!(j.agent, Agent::Triage);
        let pr = Item {
            is_pr: true,
            ..item(2, &[])
        };
        assert_eq!(pick(&[pr], &station(false), NOW, false), Next::Idle);
    }

    fn pr_list(head: &str, base: &str, labels: &[&str], comments: Value, ci: &str) -> Vec<Item> {
        items_from_json(
            &json!([{
                "number": 20,
                "labels": labels.iter().map(|l| json!({"name": l})).collect::<Vec<_>>(),
                "updatedAt": "2026-11-27T16:40:05Z",
                "headRefName": "fix/12-tile-slack",
                "headRefOid": head,
                "baseRefName": base,
                "statusCheckRollup": [{"conclusion": ci}],
                "comments": comments,
            }]),
            true,
        )
    }

    fn report(sha: &str, result: &str) -> Value {
        json!({"body": format!("{}\nRESULT: {result}", crate::agents::merge::station_marker(sha))})
    }

    /// C2 (final review): a station run is scheduled only while the head has
    /// no report; the analyst only while the head's report has no analysis
    /// after it.
    #[test]
    fn station_run_once_per_head_then_the_analyst() {
        let st = station(true);
        let next = |comments: Value| {
            pick(
                &pr_list("abc", "agents/next", &["needs-e2e"], comments, "SUCCESS"),
                &st,
                NOW,
                false,
            )
        };
        assert_eq!(job(&next(json!([]))), (Agent::StationRun, 20));
        // A report for an older head does not count.
        assert_eq!(
            job(&next(json!([report("old", "PASS")]))),
            (Agent::StationRun, 20)
        );
        // The head's report: the analyst, once.
        assert_eq!(
            job(&next(json!([report("abc", "FAIL")]))),
            (Agent::Analyst, 20)
        );
        assert_eq!(
            next(json!([
                report("abc", "FAIL"),
                {"body": "<!-- agent:analyst -->\nreal fault"}
            ])),
            Next::Idle
        );
        // An analysis of an older report does not cover a newer one.
        assert_eq!(
            job(&next(json!([
                {"body": "<!-- agent:analyst -->\nold"},
                report("abc", "PASS")
            ]))),
            (Agent::Analyst, 20)
        );
        let items = pr_list(
            "abc",
            "agents/next",
            &[],
            json!([report("abc", "PASS")]),
            "SUCCESS",
        );
        assert_eq!(items[0].station_comments, 1, "counted by prefix");
        // A PC without the game leaves the run to a station but still analyses.
        assert_eq!(
            pick(
                &pr_list("abc", "agents/next", &["needs-e2e"], json!([]), "SUCCESS"),
                &station(false),
                NOW,
                false
            ),
            Next::Idle
        );
        assert_eq!(
            job(&pick(
                &pr_list(
                    "abc",
                    "agents/next",
                    &["needs-e2e"],
                    json!([report("abc", "PASS")]),
                    "SUCCESS"
                ),
                &station(false),
                NOW,
                false
            )),
            (Agent::Analyst, 20)
        );
    }

    /// The staging PR's failed run is retried (station-run removes its label
    /// only on a pass); the attempts budget bounds it.
    #[test]
    fn a_failed_staging_run_is_retried() {
        let items = pr_list(
            "abc",
            "staging",
            &["needs-e2e"],
            json!([report("abc", "FAIL"), {"body": "<!-- agent:analyst -->\nx"}]),
            "SUCCESS",
        );
        assert_eq!(
            job(&pick(&items, &station(true), NOW, false)),
            (Agent::StationRun, 20)
        );
    }

    /// I4: a PR ready to merge waits for its checks without a merge job.
    #[test]
    fn ready_pr_with_pending_checks_is_skipped() {
        let items = pr_list(
            "abc",
            "agents/next",
            &["status:ready-to-merge"],
            json!([]),
            "IN_PROGRESS",
        );
        assert!(items[0].ci_pending);
        assert_eq!(pick(&items, &station(false), NOW, false), Next::Idle);
        let items = pr_list(
            "abc",
            "agents/next",
            &["status:ready-to-merge"],
            json!([]),
            "SUCCESS",
        );
        assert_eq!(
            job(&pick(&items, &station(false), NOW, false)),
            (Agent::Merge, 20)
        );
        // Red CI on an agent PR goes to the worker, not to a merge that fails.
        let items = pr_list(
            "abc",
            "agents/next",
            &["status:ready-to-merge", "by:agent"],
            json!([]),
            "FAILURE",
        );
        assert_eq!(
            job(&pick(&items, &station(false), NOW, false)),
            (Agent::Worker, 20)
        );
    }

    /// I5: an issue with an open PR on its `<type>/<n>-` branch is the PR's
    /// business, not a second worker's.
    #[test]
    fn issue_with_an_open_pr_is_skipped() {
        // The PR (for #12) waits for a person, so it has no job of its own.
        let mut items = pr_list(
            "abc",
            "agents/next",
            &["status:needs-human"],
            json!([]),
            "SUCCESS",
        );
        items.push(item(12, &["status:ready"]));
        assert_eq!(pick(&items, &station(false), NOW, false), Next::Idle);
        items.push(item(13, &["status:ready"]));
        assert_eq!(
            job(&pick(&items, &station(false), NOW, false)),
            (Agent::Worker, 13)
        );
    }

    #[test]
    fn no_work_is_none() {
        assert_eq!(pick(&[], &station(true), NOW, false), Next::Idle);
    }

    #[test]
    fn prompt_names_item_and_agent_file() {
        let Next::Job(j) = pick(&[item(12, &["status:ready"])], &station(false), NOW, false) else {
            panic!()
        };
        assert_eq!(
            j.prompt,
            "Work on issue #12. Follow .claude/agents/worker.md and CLAUDE.md."
        );
    }

    #[test]
    fn parses_times() {
        assert_eq!(unix_seconds("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(unix_seconds("2026-11-27T16:40:05Z"), Some(1_795_797_605));
        assert_eq!(unix_seconds("2000-02-29T00:00:00Z"), Some(951_782_400));
        assert_eq!(unix_seconds("nonsense"), None);
    }

    #[test]
    fn parses_gh_json() {
        let v = json!([{
            "number": 9,
            "labels": [{"name": "status:needs-review"}, {"name": "by:agent"}],
            "updatedAt": "2026-11-27T16:40:05Z",
            "statusCheckRollup": [{"conclusion": "SUCCESS"}, {"conclusion": "FAILURE"}],
            "comments": [
                {"body": "<!-- agent:worker -->\nDid it."},
                {"body": "<!-- agent:reviewer -->\nLooks off."},
                {"body": "<!-- agent:reviewer -->\nStill off."},
                {"body": "a person"}
            ]
        }]);
        let items = items_from_json(&v, true);
        assert_eq!(items.len(), 1);
        let i = &items[0];
        assert_eq!(
            (i.number, i.is_pr, i.updated_at, i.ci_failed),
            (9, true, 1_795_797_605, true)
        );
        assert_eq!(i.labels, ["status:needs-review", "by:agent"]);
        assert_eq!(
            (
                i.worker_comments,
                i.reviewer_comments,
                i.station_comments,
                i.analyst_comments
            ),
            (1, 2, 0, 0)
        );
    }

    fn events(labels: &[(&str, &str)]) -> Value {
        json!(
            labels
                .iter()
                .map(|(l, at)| json!({"event": "labeled", "label": {"name": l}, "created_at": at}))
                .collect::<Vec<_>>()
        )
    }

    #[test]
    fn dry_run_writes_nothing() {
        let gh = FakeGh::default();
        let items = vec![
            Item {
                worker_comments: 2,
                ..item(6, &["status:ready"])
            },
            item(5, &["status:ready"]),
        ];
        let job = select_job(&gh, "o/r", items, &station(false), NOW, false, true)
            .unwrap()
            .unwrap();
        assert_eq!(job.number, 5);
        assert!(gh.calls.borrow().is_empty(), "{:?}", gh.calls.borrow());
    }

    /// Just after the events the claim tests use (2026-11-27 10:00 UTC).
    const CLAIM_NOW: u64 = 1_795_773_600 + 60;

    fn claim_gh(other_at: &str) -> FakeGh {
        FakeGh::default()
            .answer(
                "api repos/o/r/issues/5/events",
                events(&[
                    ("station:st-bbbbbbbb", other_at),
                    ("station:st-aaaaaaaa", "2026-11-27T10:00:00Z"),
                ]),
            )
            .answer(
                "api repos/o/r/issues/5/labels",
                json!([{"name": "station:st-bbbbbbbb"}, {"name": "station:st-aaaaaaaa"}, {"name": "status:in-progress"}]),
            )
    }

    #[test]
    fn expired_claim_of_another_station_is_taken_over() {
        let gh = claim_gh("2026-11-27T02:00:00Z");
        assert!(claim(&gh, "o/r", 5, &station(false), CLAIM_NOW).unwrap());
        assert_eq!(
            gh.calls_starting("api -X DELETE repos/o/r/issues/5/labels/station:st-bbbbbbbb")
                .len(),
            1
        );
        assert!(
            gh.calls_starting("api -X DELETE repos/o/r/issues/5/labels/station:st-aaaaaaaa")
                .is_empty()
        );
    }

    #[test]
    fn a_failed_delete_of_the_expired_label_does_not_abort_the_claim() {
        let gh = claim_gh("2026-11-27T02:00:00Z")
            .failing("api -X DELETE repos/o/r/issues/5/labels/station:st-bbbbbbbb");
        assert!(claim(&gh, "o/r", 5, &station(false), CLAIM_NOW).unwrap());
        // Our own label stays.
        assert!(
            gh.calls_starting("api -X DELETE repos/o/r/issues/5/labels/station:st-aaaaaaaa")
                .is_empty()
        );
    }

    #[test]
    fn live_claim_of_another_station_still_wins() {
        let gh = claim_gh("2026-11-27T09:00:00Z");
        assert!(!claim(&gh, "o/r", 5, &station(false), CLAIM_NOW).unwrap());
        assert!(
            gh.calls_starting("api -X DELETE repos/o/r/issues/5/labels/station:st-bbbbbbbb")
                .is_empty()
        );
        assert_eq!(
            gh.calls_starting("api -X DELETE repos/o/r/issues/5/labels/station:st-aaaaaaaa")
                .len(),
            1
        );
    }

    #[test]
    fn claim_won_when_first() {
        let gh = FakeGh::default()
            .answer(
                "api repos/o/r/issues/5/events",
                events(&[("station:st-aaaaaaaa", "2026-11-27T10:00:00Z")]),
            )
            .answer(
                "api repos/o/r/issues/5/labels",
                json!([{"name": "station:st-aaaaaaaa"}, {"name": "status:in-progress"}]),
            );
        assert!(claim(&gh, "o/r", 5, &station(false), CLAIM_NOW).unwrap());
        assert_eq!(
            gh.calls_starting("api -X POST repos/o/r/issues/5/labels")
                .len(),
            1
        );
        assert!(gh.calls_starting("api -X DELETE").is_empty());
    }

    #[test]
    fn claim_lost_to_older_station() {
        let gh = FakeGh::default()
            .answer(
                "api repos/o/r/issues/5/events",
                events(&[("station:st-bbbbbbbb", "2026-11-27T09:59:59Z"), ("station:st-aaaaaaaa", "2026-11-27T10:00:00Z")]),
            )
            .answer(
                "api repos/o/r/issues/5/labels",
                json!([{"name": "station:st-bbbbbbbb"}, {"name": "station:st-aaaaaaaa"}, {"name": "status:in-progress"}]),
            );
        assert!(!claim(&gh, "o/r", 5, &station(false), CLAIM_NOW).unwrap());
        assert_eq!(
            gh.calls_starting("api -X DELETE repos/o/r/issues/5/labels/station:st-aaaaaaaa")
                .len(),
            1
        );
    }
}
