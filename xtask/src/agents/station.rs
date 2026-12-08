//! `station.toml`: what the agent automation knows about this PC. Written by
//! `cargo xtask agents station`, gitignored, never copied between PCs.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// The file's name, at the repository root.
pub const FILE: &str = "station.toml";

/// The hardware a run happened on. Detected on every run, never typed in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Fingerprint {
    pub cpu: String,
    pub gpu: String,
    pub vram_mb: u64,
    pub ram_mb: u64,
    pub driver: String,
    pub windows_build: String,
}

impl Fingerprint {
    /// A short id of these fields: the first 12 hex digits of their BLAKE3.
    pub fn id(&self) -> String {
        let text = [
            self.cpu.as_str(),
            self.gpu.as_str(),
            &self.vram_mb.to_string(),
            &self.ram_mb.to_string(),
            self.driver.as_str(),
            self.windows_build.as_str(),
        ]
        .join("\n");
        blake3::hash(text.as_bytes()).to_hex()[..12].to_string()
    }
}

/// Limits that keep agents from looping or burning usage.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Budgets {
    pub review_rounds: u32,
    pub worker_attempts: u32,
    pub claim_hours: u32,
    pub good_point_merges: u32,
}

impl Default for Budgets {
    fn default() -> Self {
        Budgets {
            review_rounds: 3,
            worker_attempts: 2,
            claim_hours: 6,
            good_point_merges: 10,
        }
    }
}

fn default_rustflags() -> String {
    "-C target-cpu=native".into()
}

/// This PC as the automation sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Station {
    pub id: String,
    pub game_dir: Option<PathBuf>,
    /// Not used yet: VIctory has no save-loading switch, so scenarios run
    /// without a save. Kept because station.toml already carries it.
    pub save_path: Option<PathBuf>,
    /// A frame capture for the replay scenario (`victory replay <capture>`);
    /// per PC, so never in a scenario file.
    #[serde(default)]
    pub replay_capture: Option<PathBuf>,
    /// The redistributable runtime files a source build of larp needs beside
    /// `larp.exe` (`D3D12\`, `dlss\`, optionally `fsr\`): the `bin` folder of
    /// a FULL release package, or a folder laid out the same way. Per PC.
    #[serde(default)]
    pub runtime_dir: Option<PathBuf>,
    pub is_station: bool,
    /// `RUSTFLAGS` for builds on this PC: tuned for its own CPU, while the
    /// tracked `.cargo/config.toml` stays portable.
    #[serde(default = "default_rustflags")]
    pub rustflags: String,
    pub fingerprint: Fingerprint,
    #[serde(default)]
    pub budgets: Budgets,
}

impl Station {
    /// `st-` and 8 random hex digits: never a user or machine name.
    pub fn new_id() -> String {
        static COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let mut h = blake3::Hasher::new();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        h.update(&nanos.to_le_bytes());
        h.update(&std::process::id().to_le_bytes());
        h.update(
            &COUNT
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                .to_le_bytes(),
        );
        format!("st-{}", &h.finalize().to_hex()[..8])
    }
}

/// The station file under `root`, if there is one.
pub fn load(root: &Path) -> Result<Option<Station>> {
    let path = root.join(FILE);
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    toml::from_str(&text)
        .map(Some)
        .with_context(|| format!("parsing {}", path.display()))
}

/// Writes the station file under `root`.
pub fn save(root: &Path, s: &Station) -> Result<()> {
    let path = root.join(FILE);
    let text = format!(
        "# This PC, for the agent automation. Written by `cargo xtask agents station`;\n\
         # gitignored, never copied to another PC.\n\n{}",
        toml::to_string(s).context("writing station.toml")?
    );
    std::fs::write(&path, text).with_context(|| format!("writing {}", path.display()))
}

/// Reads this PC's hardware through Windows' own tools. The GPU is the
/// adapter with the most dedicated memory (the registry's 64-bit size, since
/// `Win32_VideoController.AdapterRAM` stops at 4 GB).
pub fn detect_fingerprint() -> Result<Fingerprint> {
    const SCRIPT: &str = r#"
$ErrorActionPreference = 'Stop'
$cpu = (Get-CimInstance Win32_Processor | Select-Object -First 1).Name
$key = 'HKLM:\SYSTEM\CurrentControlSet\Control\Class\{4d36e968-e325-11ce-bfc1-08002be10318}'
$best = Get-ChildItem $key -ErrorAction SilentlyContinue | ForEach-Object { Get-ItemProperty $_.PSPath -ErrorAction SilentlyContinue } |
  Where-Object { $_.'HardwareInformation.qwMemorySize' } | Sort-Object { [uint64]$_.'HardwareInformation.qwMemorySize' } -Descending | Select-Object -First 1
"cpu=$cpu"
"gpu=$($best.DriverDesc)"
"vram_bytes=$([uint64]$best.'HardwareInformation.qwMemorySize')"
"driver=$($best.DriverVersion)"
"ram_bytes=$((Get-CimInstance Win32_ComputerSystem).TotalPhysicalMemory)"
"windows_build=$((Get-CimInstance Win32_OperatingSystem).BuildNumber)"
"#;
    let out = std::process::Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", SCRIPT])
        .output()
        .context("running powershell to read the hardware")?;
    anyhow::ensure!(
        out.status.success(),
        "hardware detection failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    parse_detected(&String::from_utf8_lossy(&out.stdout))
}

/// Parses the `key=value` lines [`detect_fingerprint`]'s script prints.
fn parse_detected(text: &str) -> Result<Fingerprint> {
    let map: std::collections::HashMap<&str, &str> = text
        .lines()
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.trim(), v.trim()))
        .collect();
    let get = |k: &str| {
        map.get(k)
            .copied()
            .filter(|v| !v.is_empty())
            .with_context(|| format!("hardware detection gave no {k}"))
    };
    let mb = |k: &str| -> Result<u64> {
        Ok(get(k)?
            .parse::<u64>()
            .with_context(|| format!("{k} is not a number"))?
            / (1024 * 1024))
    };
    Ok(Fingerprint {
        cpu: get("cpu")?.to_string(),
        gpu: get("gpu")?.to_string(),
        vram_mb: mb("vram_bytes")?,
        ram_mb: mb("ram_bytes")?,
        driver: get("driver")?.to_string(),
        windows_build: get("windows_build")?.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Station {
        Station {
            id: "st-0123abcd".into(),
            game_dir: Some(PathBuf::from(r"E:\g\leo")),
            save_path: None,
            replay_capture: None,
            runtime_dir: None,
            is_station: true,
            rustflags: "-C target-cpu=native".into(),
            fingerprint: Fingerprint {
                cpu: "Some CPU".into(),
                gpu: "Some GPU".into(),
                vram_mb: 16384,
                ram_mb: 32768,
                driver: "32.0.1".into(),
                windows_build: "26200".into(),
            },
            budgets: Budgets::default(),
        }
    }

    #[test]
    fn roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        save(dir.path(), &sample()).unwrap();
        assert_eq!(load(dir.path()).unwrap(), Some(sample()));
    }

    #[test]
    fn missing_file_is_none() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(load(dir.path()).unwrap(), None);
    }

    /// A station file with only what every version has: the rest defaults.
    fn minimal(dir: &Path) {
        std::fs::write(
            dir.join(FILE),
            "id = \"st-0123abcd\"\nis_station = false\n\n[fingerprint]\ncpu = \"c\"\ngpu = \"g\"\nvram_mb = 1\nram_mb = 1\ndriver = \"d\"\nwindows_build = \"w\"\n",
        )
        .unwrap();
    }

    #[test]
    fn budgets_default_when_absent() {
        let dir = tempfile::tempdir().unwrap();
        minimal(dir.path());
        let b = load(dir.path()).unwrap().unwrap().budgets;
        assert_eq!(
            (
                b.review_rounds,
                b.worker_attempts,
                b.claim_hours,
                b.good_point_merges
            ),
            (3, 2, 6, 10)
        );
    }

    #[test]
    fn rustflags_default_native() {
        let dir = tempfile::tempdir().unwrap();
        minimal(dir.path());
        assert_eq!(
            load(dir.path()).unwrap().unwrap().rustflags,
            "-C target-cpu=native"
        );
    }

    #[test]
    fn id_has_no_user_name() {
        let id = Station::new_id();
        assert_eq!(id.len(), 11, "{id}");
        assert!(id.starts_with("st-"), "{id}");
        assert!(
            id[3..]
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()),
            "{id}"
        );
        assert_ne!(Station::new_id(), Station::new_id());
    }

    #[test]
    fn parses_detection_output() {
        let out = "cpu=Intel(R) Core(TM) i7-10700 CPU @ 2.90GHz  \r\ngpu=AMD Radeon RX 7800 XT\r\nvram_bytes=17163091968\r\ndriver=32.0.21001.9024\r\nram_bytes=34359738368\r\nwindows_build=26200\r\n";
        let f = parse_detected(out).unwrap();
        assert_eq!(f.cpu, "Intel(R) Core(TM) i7-10700 CPU @ 2.90GHz");
        assert_eq!(f.gpu, "AMD Radeon RX 7800 XT");
        assert_eq!((f.vram_mb, f.ram_mb), (16368, 32768));
        assert_eq!(
            (f.driver.as_str(), f.windows_build.as_str()),
            ("32.0.21001.9024", "26200")
        );
        assert!(
            parse_detected("cpu=x\n").is_err(),
            "missing fields are an error"
        );
    }

    #[test]
    fn fingerprint_id_stable() {
        let a = sample().fingerprint;
        assert_eq!(a.id().len(), 12);
        assert_eq!(a.id(), a.clone().id());
        let b = Fingerprint {
            driver: "32.0.2".into(),
            ..a.clone()
        };
        assert_ne!(a.id(), b.id());
    }
}
