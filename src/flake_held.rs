use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::config::FlakeGate;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct HeldBump {
    pub workspace: String,
    pub repo: String,
    pub inputs: Vec<String>,
    pub gate: FlakeGate,
    pub reason: String,
    pub held_unix: u64,
    #[serde(default)]
    pub failures: Vec<crate::gate_report::GateFailure>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct HeldSet {
    pub held: BTreeMap<String, HeldBump>,
}

pub(crate) fn default_path() -> PathBuf {
    crate::cache::tend_cache_root()
        .join("flake")
        .join("held.json")
}

pub(crate) fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn key(workspace: &str, repo: &str) -> String {
    [workspace, "/", repo].concat()
}

#[must_use]
pub(crate) fn read(path: &Path) -> HeldSet {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn write(path: &Path, set: &HeldSet) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension(["json.", &std::process::id().to_string(), ".tmp"].concat());
    std::fs::write(&tmp, serde_json::to_vec_pretty(set)?)?;
    std::fs::rename(&tmp, path)
}

pub(crate) fn record(path: &Path, bump: HeldBump) {
    let mut set = read(path);
    set.held.insert(key(&bump.workspace, &bump.repo), bump);
    if let Err(e) = write(path, &set) {
        eprintln!("flake held: cannot write {}: {e}", path.display());
    }
}

pub(crate) fn clear(path: &Path, workspace: &str, repo: &str) {
    let mut set = read(path);
    if set.held.remove(&key(workspace, repo)).is_some() {
        if let Err(e) = write(path, &set) {
            eprintln!("flake held: cannot write {}: {e}", path.display());
        }
    }
}

#[must_use]
pub(crate) fn lines(set: &HeldSet) -> Vec<String> {
    set.held
        .values()
        .flat_map(|b| {
            let gate = crate::gate_report::gate_name(b.gate);
            std::iter::once([
                "held ",
                &b.workspace,
                "/",
                &b.repo,
                " (",
                &b.inputs.join(" "),
                ") gate=",
                gate,
                ": ",
                &b.reason,
            ]
            .concat())
            .chain(crate::gate_report::failure_lines(&b.failures))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bump(repo: &str) -> HeldBump {
        HeldBump {
            workspace: "pleme-io".into(),
            repo: repo.into(),
            inputs: vec!["substrate".into()],
            gate: FlakeGate::Build,
            reason: "error: check failed".into(),
            held_unix: 1,
            failures: Vec::new(),
        }
    }

    #[test]
    fn a_failed_gate_is_held_until_the_repo_passes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("flake").join("held.json");
        assert!(read(&path).held.is_empty());
        record(&path, bump("blackmatter"));
        record(&path, bump("nix"));
        let set = read(&path);
        assert_eq!(set.held.len(), 2);
        assert_eq!(set.held["pleme-io/nix"], bump("nix"));
        assert_eq!(
            lines(&set)[0],
            "held pleme-io/blackmatter (substrate) gate=build: error: check failed"
        );
        clear(&path, "pleme-io", "nix");
        assert!(lines(&read(&path)).iter().all(|l| l.starts_with("held ")));
        let set = read(&path);
        assert_eq!(
            set.held.keys().collect::<Vec<_>>(),
            vec!["pleme-io/blackmatter"]
        );
    }

    #[test]
    fn a_held_bump_lists_every_failure_by_owning_input() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("held.json");
        let failure = |input: &str, drv: &str| crate::gate_report::GateFailure {
            input: input.into(),
            derivation: drv.into(),
            first_error: ["error: ", drv, " is broken"].concat(),
        };
        record(
            &path,
            HeldBump {
                failures: vec![
                    failure("rubrica", "rubrica-0.2.0"),
                    failure("kakehashi", "kakehashi-0.3.1"),
                    failure("nix", "blue-check"),
                ],
                ..bump("nix")
            },
        );
        assert_eq!(
            lines(&read(&path)),
            vec![
                "held pleme-io/nix (substrate) gate=build: error: check failed",
                "  kakehashi: kakehashi-0.3.1: error: kakehashi-0.3.1 is broken",
                "  nix: blue-check: error: blue-check is broken",
                "  rubrica: rubrica-0.2.0: error: rubrica-0.2.0 is broken",
            ]
        );
    }

    #[test]
    fn a_held_record_written_before_failures_existed_still_reads() {
        let old = r#"{"held":{"pleme-io/nix":{"workspace":"pleme-io","repo":"nix","inputs":["blue"],"gate":"build","reason":"r","held_unix":1}}}"#;
        let set: HeldSet = serde_json::from_str(old).unwrap();
        assert!(set.held["pleme-io/nix"].failures.is_empty());
    }
}
