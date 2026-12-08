//! The one way the automation reaches GitHub: the `gh` CLI, behind a trait so
//! tests use a fake.

#[cfg(test)]
use std::cell::RefCell;

use anyhow::{Context, Result};
use serde_json::Value;

pub trait Gh {
    /// Runs `gh <args>` and parses its stdout as JSON.
    fn json(&self, args: &[&str]) -> Result<Value>;
    /// Runs `gh <args>` for its effect.
    fn run(&self, args: &[&str]) -> Result<()>;
}

/// The real `gh`.
pub struct RealGh;

impl Gh for RealGh {
    fn json(&self, args: &[&str]) -> Result<Value> {
        let out = std::process::Command::new("gh")
            .args(args)
            .output()
            .context("running gh (is it installed?)")?;
        anyhow::ensure!(
            out.status.success(),
            "gh {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
        serde_json::from_slice(&out.stdout)
            .with_context(|| format!("gh {}: not JSON", args.join(" ")))
    }

    fn run(&self, args: &[&str]) -> Result<()> {
        let out = std::process::Command::new("gh")
            .args(args)
            .output()
            .context("running gh (is it installed?)")?;
        anyhow::ensure!(
            out.status.success(),
            "gh {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
        Ok(())
    }
}

/// Reads through the real `gh`, prints what it would change instead of
/// changing it: for showing a person what a command will do first.
pub struct DryGh;

impl Gh for DryGh {
    fn json(&self, args: &[&str]) -> Result<Value> {
        RealGh.json(args)
    }

    fn run(&self, args: &[&str]) -> Result<()> {
        println!(
            "would run: gh {}",
            args.iter()
                .map(|a| if a.contains(' ') {
                    format!("\"{a}\"")
                } else {
                    a.to_string()
                })
                .collect::<Vec<_>>()
                .join(" ")
        );
        Ok(())
    }
}

/// A test double: canned JSON per argument prefix, and a record of every call.
#[cfg(test)]
#[derive(Default)]
pub struct FakeGh {
    /// `(prefix of the joined args, answer)`; the first match answers. An
    /// answer of `Value::Null` is an error (as `gh` failing).
    pub answers: Vec<(String, Value)>,
    pub calls: RefCell<Vec<String>>,
    /// `run` fails (as `gh` exiting non-zero) for joined args starting with one of these.
    pub failing: Vec<String>,
}

#[cfg(test)]
impl FakeGh {
    pub fn answer(mut self, prefix: &str, v: Value) -> Self {
        self.answers.push((prefix.to_string(), v));
        self
    }

    pub fn failing(mut self, prefix: &str) -> Self {
        self.failing.push(prefix.to_string());
        self
    }

    /// The calls whose joined args start with `prefix`.
    pub fn calls_starting(&self, prefix: &str) -> Vec<String> {
        self.calls
            .borrow()
            .iter()
            .filter(|c| c.starts_with(prefix))
            .cloned()
            .collect()
    }
}

#[cfg(test)]
impl Gh for FakeGh {
    fn json(&self, args: &[&str]) -> Result<Value> {
        let joined = args.join(" ");
        self.calls.borrow_mut().push(joined.clone());
        match self
            .answers
            .iter()
            .find(|(p, _)| joined.starts_with(p.as_str()))
        {
            Some((_, Value::Null)) | None => anyhow::bail!("fake gh: no answer for `{joined}`"),
            Some((_, v)) => Ok(v.clone()),
        }
    }

    fn run(&self, args: &[&str]) -> Result<()> {
        let joined = args.join(" ");
        self.calls.borrow_mut().push(joined.clone());
        anyhow::ensure!(
            !self.failing.iter().any(|p| joined.starts_with(p.as_str())),
            "fake gh: `{joined}` fails"
        );
        Ok(())
    }
}

/// The repository this fork comes from. The agents never work there: what
/// is worth sending upstream, a person sends by hand.
const UPSTREAM: &str = "larpcity/larp";

/// `owner/name` of the repository `gh` sees from the current folder (run.ps1
/// pins it with `GH_REPO`, since `gh` prefers a remote named `upstream`).
pub fn repo_name(gh: &dyn Gh) -> Result<String> {
    let v = gh.json(&["repo", "view", "--json", "nameWithOwner"])?;
    let name = v["nameWithOwner"]
        .as_str()
        .map(str::to_string)
        .context("gh repo view gave no nameWithOwner")?;
    anyhow::ensure!(
        !name.eq_ignore_ascii_case(UPSTREAM),
        "gh points at {UPSTREAM}, the upstream project; the agents work only in the fork (set GH_REPO)"
    );
    Ok(name)
}

#[test]
fn refuses_the_upstream_repository() {
    let view = "repo view --json nameWithOwner";
    let gh = FakeGh::default().answer(view, serde_json::json!({"nameWithOwner": "LarpCity/larp"}));
    assert!(repo_name(&gh).is_err());
    let gh = FakeGh::default().answer(view, serde_json::json!({"nameWithOwner": "me/larp"}));
    assert_eq!(repo_name(&gh).unwrap(), "me/larp");
}
