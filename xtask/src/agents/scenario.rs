//! Hardware test scenarios: `scripts/agents/scenarios/*.toml`. They hold
//! switches only; per-PC values (paths) come from `station.toml`.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result};
use serde::Deserialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ScenarioKind {
    /// Run until the first rendered frame, then stop the title.
    Boot,
    /// Run for the whole time, then stop the title.
    StandStill,
    /// `victory replay <capture> --loops 5`.
    Replay,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Scenario {
    pub name: String,
    pub kind: ScenarioKind,
    /// The time limit; the title is killed when it runs out.
    pub seconds: u32,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

/// Every `*.toml` in `dir`, by file name.
pub fn load_dir(dir: &Path) -> Result<Vec<Scenario>> {
    let mut files: Vec<_> = std::fs::read_dir(dir)
        .with_context(|| format!("reading {}", dir.display()))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "toml"))
        .collect();
    files.sort();
    files
        .iter()
        .map(|p| {
            let text =
                std::fs::read_to_string(p).with_context(|| format!("reading {}", p.display()))?;
            toml::from_str(&text).with_context(|| format!("parsing {}", p.display()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir() -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../scripts/agents/scenarios")
    }

    #[test]
    fn scenarios_load() {
        let all = load_dir(&dir()).unwrap();
        let names: Vec<_> = all.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["boot-to-menu", "stand-still"]);
        assert!(all.iter().all(|s| s.seconds > 0));
    }

    #[test]
    fn scenarios_have_no_paths() {
        for s in load_dir(&dir()).unwrap() {
            for (k, v) in &s.env {
                assert!(
                    !v.contains(":\\") && !v.contains("\\\\") && !v.contains(":/"),
                    "{}: {k} holds a path",
                    s.name
                );
            }
        }
    }
}
