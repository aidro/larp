//! `agents station-run`: builds a PR's head, runs the scenarios on this PC
//! (a hardware station) and posts the report. Run by `run.ps1`, never by an AI.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};

use super::GAME_EXE;
use super::github::{Gh, RealGh};
use super::merge;
use super::report::{self, RunReport, SKIPPED};
use super::scenario::{self, Scenario, ScenarioKind};
use super::station::{self, Station};

/// The branch the base report is made on.
const BASE_BRANCH: &str = "agents/next";
const POLL: Duration = Duration::from_millis(500);
/// Settings the run keeps from the environment: where files are, as in
/// `scripts/play.ps1`.
const KEPT: [&str; 6] = [
    "LARP_GAME_DIR",
    "LARP_CACHE_DIR",
    "LARP_DATA_DIR",
    "LARP_DLSS_PATH",
    "LARP_FSR_PATH",
    "LARP_SHADER_REPLACE",
];

fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .context("running git")?;
    ensure!(
        out.status.success(),
        "git {}: {}",
        args.join(" "),
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// A checkout of one commit under `agent-runs/`, removed when dropped.
struct Worktree {
    root: PathBuf,
    path: PathBuf,
}

impl Worktree {
    fn add(root: &Path, name: &str, sha: &str) -> Result<Worktree> {
        let path = root.join("agent-runs").join(name);
        if path.exists() {
            let _ = git(
                root,
                &["worktree", "remove", "--force", &path.to_string_lossy()],
            );
            let _ = std::fs::remove_dir_all(&path);
        }
        git(
            root,
            &["worktree", "add", "--detach", &path.to_string_lossy(), sha],
        )?;
        Ok(Worktree {
            root: root.to_path_buf(),
            path,
        })
    }
}

impl Drop for Worktree {
    fn drop(&mut self) {
        let _ = git(
            &self.root,
            &[
                "worktree",
                "remove",
                "--force",
                &self.path.to_string_lossy(),
            ],
        );
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// Where release builds go: the caller's `CARGO_TARGET_DIR`, else a folder
/// kept between runs so each does not build from scratch.
fn target_dir(root: &Path) -> PathBuf {
    std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| root.join("agent-runs").join("target"))
}

fn build(root: &Path, dir: &Path, st: &Station, diagnostics: bool) -> Result<PathBuf> {
    let target = target_dir(root);
    let mut cmd = Command::new("cargo");
    cmd.args(["build", "--release", "--locked", "-p", "larp"])
        .current_dir(dir)
        .env("CARGO_TARGET_DIR", &target);
    if diagnostics {
        cmd.args(["--features", "diagnostics"]);
    }
    if !st.rustflags.is_empty() {
        cmd.env("RUSTFLAGS", &st.rustflags);
    }
    eprintln!("building {} ...", dir.display());
    let out = cmd.output().context("running cargo build")?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let tail: Vec<&str> = err.lines().rev().take(25).collect();
        bail!(
            "the build failed:\n{}",
            tail.into_iter().rev().collect::<Vec<_>>().join("\n")
        );
    }
    let release = target.join("release");
    place_runtime(st, &release)?;
    Ok(release.join("larp.exe"))
}

/// The runtime folders a source build needs beside `larp.exe` (README,
/// "Running a source build in place"), copied from `runtime_dir`. Without
/// `D3D12\` larp runs on Windows' own D3D12 runtime, so a run without it
/// measures something other than what players run.
fn place_runtime(st: &Station, release: &Path) -> Result<()> {
    let Some(from) = &st.runtime_dir else {
        eprintln!("station.toml has no runtime_dir: larp runs without D3D12\\ and dlss\\");
        return Ok(());
    };
    for name in ["D3D12", "dlss", "fsr"] {
        let src = from.join(name);
        if !src.is_dir() {
            continue;
        }
        let dst = release.join(name);
        std::fs::create_dir_all(&dst)?;
        for entry in std::fs::read_dir(&src)? {
            let entry = entry?;
            if entry.file_type()?.is_file() {
                std::fs::copy(entry.path(), dst.join(entry.file_name()))
                    .with_context(|| format!("copying {}", entry.path().display()))?;
            }
        }
    }
    Ok(())
}

/// Ends the process and everything it started.
fn kill_tree(child: &mut std::process::Child) {
    let _ = Command::new("taskkill")
        .args(["/PID", &child.id().to_string(), "/T", "/F"])
        .output();
    let _ = child.kill();
    let _ = child.wait();
}

fn skipped(sc: &Scenario, fp_id: &str, sha: &str, why: &str) -> RunReport {
    RunReport {
        scenario: sc.name.clone(),
        fingerprint_id: fp_id.into(),
        commit: sha.into(),
        exit_code: 0,
        crashed: false,
        tdr: false,
        out_of_memory: false,
        frame_ms_median: None,
        frame_ms_p95: None,
        notes: vec![format!("{SKIPPED} {why}")],
    }
}

fn run_scenario(
    victory: &Path,
    wt: &Path,
    logs: &Path,
    st: &Station,
    sc: &Scenario,
    subs: &report::Redactions,
    sha: &str,
) -> Result<RunReport> {
    let fp_id = st.fingerprint.id();
    let game_dir = st
        .game_dir
        .as_ref()
        .context("station.toml has no game_dir")?;
    let mut cmd = Command::new(victory);
    match sc.kind {
        ScenarioKind::Replay => {
            let Some(capture) = &st.replay_capture else {
                return Ok(skipped(
                    sc,
                    &fp_id,
                    sha,
                    "no replay_capture in station.toml",
                ));
            };
            cmd.arg("replay").arg(capture).args(["--loops", "5"]);
        }
        _ => {
            cmd.arg("run").arg(game_dir.join(GAME_EXE)).args([
                "--execute",
                "--console",
                "series-s",
            ]);
        }
    }
    for (k, _) in std::env::vars().filter(|(k, _)| k.starts_with("LARP_")) {
        if !KEPT.contains(&k.as_str()) {
            cmd.env_remove(k);
        }
    }
    // A build with its own CARGO_TARGET_DIR finds its replacement shaders
    // only when named (troubleshooting-and-crashes.md, section D).
    if let Some(target) = victory.parent().and_then(Path::parent) {
        cmd.env("LARP_SHADER_REPLACE", target.join("shader-replace"));
    }
    cmd.envs(&sc.env)
        .env("LARP_GAME_DIR", game_dir)
        .env("NO_COLOR", "1")
        .current_dir(wt);
    std::fs::create_dir_all(logs)?;
    let log = logs.join(format!("{}-{}.log", &sha[..12.min(sha.len())], sc.name));
    let file = std::fs::File::create(&log).context("creating the run log")?;
    cmd.stdout(Stdio::from(file.try_clone()?))
        .stderr(Stdio::from(file));
    eprintln!("running {} (up to {} s) ...", sc.name, sc.seconds);
    let started = Instant::now();
    let limit = Duration::from_secs(sc.seconds.into());
    let mut child = cmd.spawn().context("starting larp")?;

    enum End {
        Exited(i32),
        /// Stopped by the runner: the first frame was seen (Boot).
        Menu,
        TimedOut,
    }
    let read = || String::from_utf8_lossy(&std::fs::read(&log).unwrap_or_default()).into_owned();
    let end = loop {
        if let Some(status) = child.try_wait()? {
            break End::Exited(status.code().unwrap_or(-1));
        }
        if sc.kind == ScenarioKind::Boot && read().lines().any(report::is_frame_line) {
            kill_tree(&mut child);
            break End::Menu;
        }
        if started.elapsed() >= limit {
            kill_tree(&mut child);
            break End::TimedOut;
        }
        std::thread::sleep(POLL);
    };
    let secs = started.elapsed().as_secs();
    let text = read();
    std::fs::write(
        log.with_extension("redacted.log"),
        report::redact(&text, subs),
    )?;
    let mut r = report::parse_log(&text, &sc.name, &st.fingerprint, sha);
    r.notes = r.notes.iter().map(|n| subs.apply(n)).collect();
    match (&end, sc.kind) {
        (End::Menu, _) => report::boot_summary(&mut r, secs),
        (End::TimedOut, ScenarioKind::StandStill) => {}
        (End::TimedOut, _) => {
            r.crashed = true;
            r.notes
                .push(format!("no first frame / no end within {} s", sc.seconds));
        }
        (End::Exited(0), ScenarioKind::Replay) => r.exit_code = 0,
        (End::Exited(code), _) => {
            report::apply_exit_code(&mut r, *code);
            r.crashed = true;
            r.notes.push(format!(
                "the process ended by itself after {secs} s (exit {:#x})",
                *code as u32
            ));
        }
    }
    if matches!(sc.kind, ScenarioKind::Boot | ScenarioKind::StandStill)
        && r.frame_ms_median.is_none()
        && !r.crashed
        && !matches!(end, End::Menu)
    {
        r.crashed = true;
        r.notes.push("no frame lines in the log".into());
    }
    Ok(r)
}

fn run_all(
    root: &Path,
    dir: &Path,
    st: &Station,
    scenarios: &[Scenario],
    sha: &str,
) -> Result<Vec<RunReport>> {
    let diagnostics = st.replay_capture.is_some();
    let victory = build(root, dir, st, diagnostics)?;
    let logs = root.join("agent-runs").join("logs");
    let subs = redactions(root, st);
    scenarios
        .iter()
        .map(|sc| run_scenario(&victory, dir, &logs, st, sc, &subs, sha))
        .collect()
}

/// The base report for `agents/next`'s head on this hardware: cached, else
/// run now.
fn base_reports(root: &Path, st: &Station, scenarios: &[Scenario]) -> Result<Vec<RunReport>> {
    git(root, &["fetch", "origin", BASE_BRANCH])?;
    let sha = git(root, &["rev-parse", "FETCH_HEAD"])?;
    let cache =
        root.join("agent-runs")
            .join(format!("base-{}-{}.json", st.fingerprint.id(), &sha[..12]));
    if let Ok(text) = std::fs::read_to_string(&cache)
        && let Ok(reports) = serde_json::from_str(&text)
    {
        return Ok(reports);
    }
    let wt = Worktree::add(root, "wt-base", &sha)?;
    let reports = run_all(root, &wt.path, st, scenarios, &sha)?;
    std::fs::write(&cache, serde_json::to_string_pretty(&reports)?)?;
    Ok(reports)
}

/// `agents station-run <pr>` or `--local`.
pub fn run(root: &Path, pr: Option<u64>, local: bool, dry_run: bool) -> Result<()> {
    let st = station::load(root)?.context("no station.toml: run scripts/agents/setup.ps1 first")?;
    ensure!(
        st.is_station,
        "this PC is not a hardware station (no game found; see `cargo xtask agents station`)"
    );
    let scenarios = scenario::load_dir(&root.join("scripts/agents/scenarios"))?;
    // The hardware is read again on every run.
    let st = Station {
        fingerprint: station::detect_fingerprint()?,
        ..st
    };
    std::fs::create_dir_all(root.join("agent-runs"))?;

    let (sha, reports, base) = match (pr, local) {
        (_, true) => {
            let sha = git(root, &["rev-parse", "HEAD"])?;
            let reports = run_all(root, root, &st, &scenarios, &sha)?;
            (sha, reports, Vec::new())
        }
        (Some(n), false) => {
            let v = RealGh.json(&["pr", "view", &n.to_string(), "--json", "headRefOid"])?;
            let sha = v["headRefOid"]
                .as_str()
                .context("gh pr view gave no headRefOid")?
                .to_string();
            git(root, &["fetch", "origin", &format!("pull/{n}/head")])?;
            let reports = {
                let wt = Worktree::add(root, &format!("wt-pr{n}"), &sha)?;
                run_all(root, &wt.path, &st, &scenarios, &sha)?
            };
            let base = base_reports(root, &st, &scenarios)?;
            (sha, reports, base)
        }
        (None, false) => bail!("give a PR number, or --local"),
    };
    let md = report::to_markdown(&sha, &reports, &base);
    if dry_run || local {
        print!("{md}");
        return Ok(());
    }
    let file = root
        .join("agent-runs")
        .join(format!("report-{}.md", &sha[..12]));
    std::fs::write(&file, &md)?;
    let n = pr.context("a PR number")?.to_string();
    RealGh.run(&["pr", "comment", &n, "--body-file", &file.to_string_lossy()])?;
    println!("posted the report on #{n}");
    staging_follow_up(&RealGh, &n, &md, &sha)
}

/// On the staging PR a PASSED report ends the run's job: the release looks at
/// it next, and the `needs-e2e` label would only schedule the same run again.
/// A FAILED one keeps the label and fails this command, so the run is retried
/// and counted as a failed attempt (the router escalates after the budget).
fn staging_follow_up(gh: &dyn Gh, n: &str, md: &str, sha: &str) -> Result<()> {
    let base = gh.json(&["pr", "view", n, "--json", "baseRefName"])?;
    if base["baseRefName"].as_str() != Some("staging") {
        return Ok(());
    }
    if merge::station_verdict(&serde_json::json!([{ "body": md }]), sha) == merge::Station::Passed {
        gh.run(&["pr", "edit", n, "--remove-label", "needs-e2e"])
    } else {
        bail!("the station run on the staging PR #{n} failed; the label stays so it is retried")
    }
}

/// What reports must not show: this PC's profile and user name, the game
/// folder, the repository and the build folder.
pub(super) fn redactions(root: &Path, st: &Station) -> report::Redactions {
    use report::Sub;
    let mut subs = vec![
        Sub::path(root.to_string_lossy(), "<repo>"),
        Sub::path(target_dir(root).to_string_lossy(), "<target>"),
    ];
    if let Some(g) = &st.game_dir {
        subs.push(Sub::path(g.to_string_lossy(), "<game>"));
    }
    for var in ["USERPROFILE", "HOME", "LOCALAPPDATA", "APPDATA", "TEMP"] {
        if let Some(v) = std::env::var_os(var) {
            subs.push(Sub::path(v.to_string_lossy(), "~"));
        }
    }
    if let Some(v) = std::env::var_os("USERNAME") {
        subs.push(Sub::name(v.to_string_lossy(), "~"));
    }
    report::Redactions::new(subs)
}

#[cfg(test)]
mod staging_tests {
    use super::*;
    use crate::agents::github::FakeGh;
    use serde_json::json;

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

    fn md(result: &str) -> String {
        format!(
            "{}
RESULT: {result}
",
            merge::station_marker(SHA)
        )
    }

    fn gh(base: &str) -> FakeGh {
        FakeGh::default().answer("pr view 9", json!({ "baseRefName": base }))
    }

    #[test]
    fn staging_pass_removes_the_label() {
        let g = gh("staging");
        staging_follow_up(&g, "9", &md("PASS"), SHA).unwrap();
        assert_eq!(
            g.calls_starting("pr edit 9 --remove-label needs-e2e").len(),
            1
        );
    }

    #[test]
    fn staging_fail_keeps_the_label_and_fails_the_run() {
        let g = gh("staging");
        assert!(staging_follow_up(&g, "9", &md("FAIL"), SHA).is_err());
        assert!(g.calls_starting("pr edit").is_empty());
    }

    #[test]
    fn other_prs_keep_their_label_either_way() {
        for r in ["PASS", "FAIL"] {
            let g = gh("agents/next");
            staging_follow_up(&g, "9", &md(r), SHA).unwrap();
            assert!(g.calls_starting("pr edit").is_empty());
        }
    }
}
