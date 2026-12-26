use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value as Json};

use crate::agent_scratch::{expand, write_atomic, Settings};
use crate::cargo_target::{
    discover_skipping, int, walk_tree, Admission, CargoTargetDir, NotCargoTarget,
};

pub(crate) const POLICY_SOURCE: &str = include_str!("../blue/build_cache.b");
const SHOWN: &str = "build_cache.b";
const ADMISSION: Admission = Admission { untagged: true };

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Kind {
    CargoTarget,
    NamedCache,
}

impl Kind {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::CargoTarget => "cargo-target",
            Self::NamedCache => "named-cache",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Found {
    pub path: PathBuf,
    pub kind: Kind,
    pub bytes: u64,
    pub idle_secs: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Census {
    pub at_unix: u64,
    pub found: Vec<Found>,
    pub unread: Vec<PathBuf>,
    pub verdict: String,
    pub detail: String,
}

impl Census {
    #[must_use]
    pub fn total_bytes(&self) -> u64 {
        self.found.iter().map(|f| f.bytes).sum()
    }
}

enum Root {
    Absent,
    Unread(PathBuf),
    Seen(PathBuf),
}

fn root_of(path: &Path) -> Root {
    match std::fs::metadata(path) {
        Ok(m) if m.is_dir() => {
            let real = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
            if std::fs::read_dir(&real).is_ok() {
                Root::Seen(real)
            } else {
                Root::Unread(real)
            }
        }
        Ok(_) => Root::Absent,
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            Root::Unread(path.to_path_buf())
        }
        Err(_) => Root::Absent,
    }
}

fn children(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir)
        .map(|es| es.flatten().map(|e| e.path()).collect())
        .unwrap_or_default()
}

fn measured(path: &Path, kind: Kind, now: SystemTime) -> Option<Found> {
    let facts = walk_tree(path, &mut |_, _, _| {}).ok()?;
    Some(Found {
        path: path.to_path_buf(),
        kind,
        bytes: facts.bytes,
        idle_secs: now.duration_since(facts.newest).map_or(0, |d| d.as_secs()),
    })
}

fn cargo_dirs(roots: &[PathBuf], depth: u32, skip: &[String]) -> Vec<PathBuf> {
    let found = discover_skipping(roots, depth, ADMISSION, skip);
    let mut dirs: Vec<PathBuf> = found
        .dirs
        .iter()
        .map(|(_, d)| d.path().to_path_buf())
        .collect();
    for (path, why) in &found.refused {
        if *why == NotCargoTarget::NoCachedirTag {
            dirs.extend(
                children(path)
                    .into_iter()
                    .filter(|c| CargoTargetDir::recognize(c, ADMISSION).is_ok()),
            );
        }
    }
    dirs.sort();
    dirs.dedup();
    dirs
}

pub fn census(s: &Settings, now: SystemTime) -> Result<Census> {
    let mut unread = Vec::new();
    let mut roots: Vec<PathBuf> = Vec::new();
    for r in &s.build_cache_roots {
        match root_of(&expand(r)) {
            Root::Absent => {}
            Root::Unread(p) => unread.push(p),
            Root::Seen(p) if !roots.contains(&p) => roots.push(p),
            Root::Seen(_) => {}
        }
    }
    let depth = u32::try_from(s.build_cache_depth).unwrap_or(u32::MAX);
    let mut found: Vec<Found> = cargo_dirs(&roots, depth, &s.build_cache_skip)
        .iter()
        .filter_map(|d| measured(d, Kind::CargoTarget, now))
        .collect();
    for p in &s.build_cache_paths {
        match root_of(&expand(p)) {
            Root::Seen(c) if !children(&c).is_empty() && !found.iter().any(|f| f.path == c) => {
                found.extend(measured(&c, Kind::NamedCache, now));
            }
            Root::Unread(c) => unread.push(c),
            _ => {}
        }
    }
    found.sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.path.cmp(&b.path)));
    unread.sort();
    unread.dedup();
    let (verdict, detail) = judged(&found, &unread)?;
    Ok(Census {
        at_unix: crate::heartbeat::unix(now),
        found,
        unread,
        verdict,
        detail,
    })
}

fn judged(found: &[Found], unread: &[PathBuf]) -> Result<(String, String)> {
    let rows: Vec<Json> = found
        .iter()
        .map(|f| {
            json!({
                "path": f.path.display().to_string(),
                "kind": f.kind.label(),
                "bytes": int(f.bytes),
                "idle_secs": int(f.idle_secs),
            })
        })
        .collect();
    let unread: Vec<String> = unread.iter().map(|p| p.display().to_string()).collect();
    let out = crate::blue_policy::call(
        POLICY_SOURCE,
        SHOWN,
        "beat",
        &[Json::Array(rows), json!(unread)],
    )?;
    match (out["verdict"].as_str(), out["detail"].as_str()) {
        (Some(v), Some(d)) => Ok((v.to_owned(), d.to_owned())),
        _ => Err(anyhow!("{SHOWN}: beat() answered {out}")),
    }
}

pub(crate) fn snapshot_path() -> PathBuf {
    crate::cache::tend_cache_root()
        .join("daemon")
        .join("build-cache.json")
}

pub(crate) fn beat_path() -> PathBuf {
    crate::cache::tend_cache_root()
        .join("daemon")
        .join("build-cache-beat.json")
}

#[must_use]
pub fn latest() -> Option<Census> {
    std::fs::read(snapshot_path())
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
}

#[must_use]
pub fn beat_json(census: Option<&Census>, at_unix: u64, poll_seconds: u64) -> Json {
    match census {
        Some(c) => json!({
            "at_unix_ms": int(at_unix.saturating_mul(1000)),
            "phase": "resolved",
            "outcome": "census",
            "poll_seconds": int(poll_seconds),
            "verdict": c.verdict,
            "detail": c.detail,
            "count": c.found.len(),
            "bytes": int(c.total_bytes()),
            "unread": c.unread.len(),
            "census_at_unix": int(c.at_unix),
        }),
        None => json!({
            "at_unix_ms": int(at_unix.saturating_mul(1000)),
            "phase": "resolved",
            "outcome": "off",
            "poll_seconds": int(poll_seconds),
            "verdict": "ok",
            "detail": "the build cache census is configured off (build_cache_enabled false)",
        }),
    }
}

fn label(v: &str) -> String {
    v.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

#[must_use]
pub fn textfile(c: &Census) -> String {
    let gauge = |name: &str, help: &str| format!("# HELP {name} {help}\n# TYPE {name} gauge\n");
    let per = |name: &str, help: &str, value: &dyn Fn(&Found) -> u64| {
        let mut out = gauge(name, help);
        for f in &c.found {
            out.push_str(&format!(
                "{name}{{path=\"{}\",kind=\"{}\"}} {}\n",
                label(&f.path.display().to_string()),
                f.kind.label(),
                value(f)
            ));
        }
        out
    };
    let one = |name: &str, help: &str, value: u64| format!("{}{name} {value}\n", gauge(name, help));
    [
        per(
            "tend_build_cache_bytes",
            "Bytes held by one non-nix build cache (a cargo target dir or a named cache).",
            &|f| f.bytes,
        ),
        per(
            "tend_build_cache_idle_seconds",
            "Seconds since anything in that cache was written.",
            &|f| f.idle_secs,
        ),
        one(
            "tend_build_cache_count",
            "Non-nix build caches the last census found.",
            c.found.len() as u64,
        ),
        one(
            "tend_build_cache_total_bytes",
            "Bytes held by every non-nix build cache together.",
            c.total_bytes(),
        ),
        one(
            "tend_build_cache_unread_roots",
            "Census roots or named caches the census could not read.",
            c.unread.len() as u64,
        ),
        one(
            "tend_build_cache_last_census_timestamp_seconds",
            "When the last census finished.",
            c.at_unix,
        ),
    ]
    .concat()
}

pub fn refresh(s: &Settings, now: SystemTime) -> Result<Option<Census>> {
    let at = crate::heartbeat::unix(now);
    let poll = s.interval_minutes.saturating_mul(60);
    let census = if s.build_cache_enabled {
        let due = s.build_cache_interval_minutes.saturating_mul(60);
        let census = match latest() {
            Some(c) if at.saturating_sub(c.at_unix) < due && c.at_unix <= at => c,
            _ => {
                let c = census(s, now)?;
                write_atomic(&snapshot_path(), &serde_json::to_vec(&c)?)?;
                c
            }
        };
        Some(census)
    } else {
        None
    };
    write_atomic(
        &beat_path(),
        &serde_json::to_vec(&beat_json(census.as_ref(), at, poll))?,
    )?;
    Ok(census)
}

pub fn print(c: &Census) {
    for f in &c.found {
        println!(
            "{:>8.2} GiB  idle {:>6}  {:<12}  {}",
            crate::cargo_target::to_gib(f.bytes),
            idle(f.idle_secs),
            f.kind.label(),
            f.path.display()
        );
    }
    for p in &c.unread {
        println!("unread: {}", p.display());
    }
    println!("build-cache {}: {}", c.verdict, c.detail);
}

fn idle(secs: u64) -> String {
    match secs {
        s if s < 3600 => format!("{}m", s / 60),
        s if s < 48 * 3600 => format!("{}h", s / 3600),
        s => format!("{}d", s / 86400),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn settings(roots: &[&Path], paths: &[&Path]) -> Settings {
        let mut s = crate::agent_scratch::declared(None).unwrap().settings;
        s.build_cache_roots = roots.iter().map(|p| p.display().to_string()).collect();
        s.build_cache_paths = paths.iter().map(|p| p.display().to_string()).collect();
        s
    }

    fn cargo_target(dir: &Path) {
        std::fs::create_dir_all(dir.join("debug/.fingerprint")).unwrap();
        std::fs::write(
            dir.join("CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc55\n# This file is a cache directory tag created by cargo.\n",
        )
        .unwrap();
        std::fs::write(dir.join(".rustc_info.json"), r#"{"rustc_fingerprint":1}"#).unwrap();
        crate::test_support::allocated_blob(&dir.join("debug/blob"), 64 * 1024);
    }

    #[test]
    fn a_target_dir_under_a_root_is_found_and_fails_the_beat() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().canonicalize().unwrap();
        cargo_target(&home.join("code/github/pleme-io/blue/target"));
        let c = census(&settings(&[&home], &[]), SystemTime::now()).unwrap();
        assert_eq!(c.found.len(), 1);
        assert_eq!(c.found[0].path, home.join("code/github/pleme-io/blue/target"));
        assert_eq!(c.found[0].kind, Kind::CargoTarget);
        assert!(c.found[0].bytes >= 64 * 1024);
        assert_eq!(c.verdict, "failed");
        assert!(c.detail.contains("code/github/pleme-io/blue/target (cargo-target"));
    }

    #[test]
    fn an_untagged_target_and_a_rust_analyzer_dir_are_found() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().canonicalize().unwrap();
        let untagged = home.join("a/target");
        cargo_target(&untagged);
        std::fs::remove_file(untagged.join("CACHEDIR.TAG")).unwrap();
        let ra = home.join("b/target/rust-analyzer");
        cargo_target(&ra);
        let c = census(&settings(&[&home], &[]), SystemTime::now()).unwrap();
        let paths: Vec<&Path> = c.found.iter().map(|f| f.path.as_path()).collect();
        assert!(paths.contains(&untagged.as_path()));
        assert!(paths.contains(&ra.as_path()));
    }

    #[test]
    fn a_source_folder_named_target_and_a_skipped_tree_are_not_caches() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().canonicalize().unwrap();
        std::fs::create_dir_all(home.join("caixa-cc/src/target/arch")).unwrap();
        std::fs::write(home.join("caixa-cc/src/target/mod.rs"), "").unwrap();
        cargo_target(&home.join("Library/x/target"));
        let c = census(&settings(&[&home], &[]), SystemTime::now()).unwrap();
        assert!(c.found.is_empty(), "{:?}", c.found);
        assert_eq!(c.verdict, "ok");
    }

    #[test]
    fn a_named_cache_with_content_is_found_and_an_empty_one_is_not() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().canonicalize().unwrap();
        let sccache = home.join(".cache/sccache");
        std::fs::create_dir_all(sccache.join("a")).unwrap();
        std::fs::write(sccache.join("a/obj"), vec![1u8; 4096]).unwrap();
        let empty = home.join(".cargo/target");
        std::fs::create_dir_all(&empty).unwrap();
        let c = census(&settings(&[], &[&sccache, &empty]), SystemTime::now()).unwrap();
        assert_eq!(c.found.len(), 1);
        assert_eq!(c.found[0].path, sccache);
        assert_eq!(c.found[0].kind, Kind::NamedCache);
    }

    #[test]
    fn idle_time_comes_from_the_newest_write() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().canonicalize().unwrap();
        cargo_target(&home.join("r/target"));
        let later = SystemTime::now() + Duration::from_secs(3 * 86400);
        let c = census(&settings(&[&home], &[]), later).unwrap();
        assert!(c.found[0].idle_secs >= 3 * 86400 - 60);
        assert!(c.detail.contains("idle 3d"), "{}", c.detail);
    }

    #[test]
    fn the_textfile_names_each_cache_by_path_and_kind() {
        let c = Census {
            at_unix: 1_700_000_000,
            found: vec![Found {
                path: PathBuf::from("/home/luis/code/x/target"),
                kind: Kind::CargoTarget,
                bytes: 5_000,
                idle_secs: 90,
            }],
            unread: vec![PathBuf::from("/root")],
            verdict: "failed".into(),
            detail: String::new(),
        };
        let t = textfile(&c);
        assert!(t.contains(
            "tend_build_cache_bytes{path=\"/home/luis/code/x/target\",kind=\"cargo-target\"} 5000\n"
        ));
        assert!(t.contains(
            "tend_build_cache_idle_seconds{path=\"/home/luis/code/x/target\",kind=\"cargo-target\"} 90\n"
        ));
        assert!(t.contains("tend_build_cache_count 1\n"));
        assert!(t.contains("tend_build_cache_unread_roots 1\n"));
        assert!(t.contains("tend_build_cache_last_census_timestamp_seconds 1700000000\n"));
    }

    #[test]
    fn a_label_value_is_escaped() {
        assert_eq!(label("a\"b\\c\nd"), "a\\\"b\\\\c\\nd");
    }

    #[test]
    fn the_beat_is_ok_when_the_census_is_configured_off() {
        let b = beat_json(None, 10, 900);
        assert_eq!(b["verdict"], "ok");
        assert_eq!(b["outcome"], "off");
        assert_eq!(b["at_unix_ms"], 10_000);
    }

    #[test]
    fn the_beat_carries_the_census_verdict_and_detail() {
        let c = Census {
            at_unix: 5,
            found: Vec::new(),
            unread: Vec::new(),
            verdict: "failed".into(),
            detail: "d".into(),
        };
        let b = beat_json(Some(&c), 10, 900);
        assert_eq!(b["verdict"], "failed");
        assert_eq!(b["detail"], "d");
        assert_eq!(b["poll_seconds"], 900);
    }
}
