use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::config::{FlakeGate, Workspace};
use crate::flake::{self, ExecOptions};
use crate::watch::run_bounded_sync;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum LockKind {
    Bluefile,
    Cargo,
}

impl LockKind {
    pub(crate) const fn file(self) -> &'static str {
        match self {
            LockKind::Bluefile => "Bluefile.lock",
            LockKind::Cargo => "Cargo.lock",
        }
    }

    pub(crate) const fn command(self) -> &'static str {
        match self {
            LockKind::Bluefile => "blue lock .",
            LockKind::Cargo => "cargo update -p",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) struct Pin {
    pub library: String,
    pub kind: LockKind,
    pub rev: String,
    pub package: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) struct Moved {
    pub library: String,
    pub kind: LockKind,
    pub from: String,
    pub to: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) enum Level {
    L0,
    L1,
    L2,
    L3,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Held {
    pub workspace: String,
    pub repo: String,
    pub level: Level,
    pub stale: bool,
    pub moved: Vec<Moved>,
    pub first_error: String,
    pub held_unix: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PinState {
    pub held: BTreeMap<String, Held>,
    pub ratchet: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct WorkOrder {
    pub kind: String,
    pub subject: String,
    pub workspace: String,
    pub repo: String,
    pub moved: Vec<Moved>,
    pub first_error: String,
    pub tried: Vec<Level>,
    pub opened_unix: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Outcome {
    Skipped(String),
    Landed(Level),
    Held(Level),
}

pub(crate) trait PinTools {
    fn relock(&self, repo: &Path, kind: LockKind, lagging: &[Pin]) -> Result<()>;
    fn fix(&self, repo: &Path) -> Result<()>;
    fn gate(&self, repo: &Path) -> Option<String>;
    fn gate_name(&self) -> String;
    fn hand_off(&self, order: &WorkOrder) -> Result<()>;
}

pub(crate) fn repo_of_url(url: &str, owner: &str) -> Option<String> {
    let rest = url
        .strip_prefix("github:")
        .or_else(|| url.strip_prefix("git+https://github.com/"))
        .or_else(|| url.strip_prefix("https://github.com/"))
        .or_else(|| url.strip_prefix("git+ssh://git@github.com/"))?;
    let rest = rest.split(['?', '#']).next()?;
    let mut parts = rest.split('/');
    let who = parts.next()?;
    let repo = parts.next()?.trim_end_matches(".git");
    (who == owner && !repo.is_empty()).then(|| repo.to_string())
}

pub(crate) fn bluefile_pins(lock: &str, owner: &str) -> Vec<Pin> {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(lock) else {
        return Vec::new();
    };
    let Some(sources) = v.get("sources").and_then(|s| s.as_object()) else {
        return Vec::new();
    };
    sources
        .values()
        .filter_map(|s| {
            let library = repo_of_url(s.get("url")?.as_str()?, owner)?;
            let rev = s.get("rev")?.as_str()?.to_string();
            Some(Pin {
                library,
                kind: LockKind::Bluefile,
                rev,
                package: None,
            })
        })
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

pub(crate) fn cargo_pins(lock: &str, owner: &str) -> Vec<Pin> {
    let Ok(v) = lock.parse::<toml::Table>() else {
        return Vec::new();
    };
    let Some(pkgs) = v.get("package").and_then(|p| p.as_array()) else {
        return Vec::new();
    };
    pkgs.iter()
        .filter_map(|p| {
            let source = p.get("source")?.as_str()?.strip_prefix("git+")?;
            let (url, rev) = source.split_once('#')?;
            Some(Pin {
                library: repo_of_url(url, owner)?,
                kind: LockKind::Cargo,
                rev: rev.to_string(),
                package: Some(p.get("name")?.as_str()?.to_string()),
            })
        })
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

pub(crate) fn pins_of(repo_dir: &Path, owner: &str) -> Vec<Pin> {
    let read = |f: &str| std::fs::read_to_string(repo_dir.join(f)).ok();
    let mut pins = read("Bluefile.lock")
        .map(|l| bluefile_pins(&l, owner))
        .unwrap_or_default();
    pins.extend(
        read("Cargo.lock")
            .map(|l| cargo_pins(&l, owner))
            .unwrap_or_default(),
    );
    pins
}

pub(crate) fn registry_edges(consumers_json: &str) -> Vec<(String, String)> {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(consumers_json) else {
        return Vec::new();
    };
    v.get("consumers")
        .and_then(|c| c.as_array())
        .into_iter()
        .flatten()
        .filter_map(|c| {
            let name = c.get("name")?.as_str()?;
            let pins_blue = c
                .get("pins")?
                .as_array()?
                .iter()
                .any(|p| p.get("kind").and_then(|k| k.as_str()) != Some("setup"));
            pins_blue.then(|| ("blue".to_string(), name.to_string()))
        })
        .collect()
}

#[derive(Debug, Clone, Default)]
pub(crate) struct PinGraph {
    pub pins: BTreeMap<String, Vec<Pin>>,
    pub after: BTreeMap<String, BTreeSet<String>>,
}

impl PinGraph {
    pub(crate) fn derive(base: &Path, repos: &[String], owner: &str) -> Self {
        let mut g = PinGraph::default();
        for repo in repos {
            let pins = pins_of(&base.join(repo), owner);
            if pins.is_empty() {
                continue;
            }
            let libs = pins.iter().map(|p| p.library.clone()).filter(|l| l != repo);
            g.after.entry(repo.clone()).or_default().extend(libs);
            g.pins.insert(repo.clone(), pins);
        }
        g
    }

    pub(crate) fn with_edges(mut self, edges: impl IntoIterator<Item = (String, String)>) -> Self {
        for (library, consumer) in edges {
            if library != consumer {
                self.after.entry(consumer).or_default().insert(library);
            }
        }
        self
    }

    pub(crate) fn order(&self) -> Vec<String> {
        let mut nodes: BTreeSet<String> = self.after.keys().cloned().collect();
        nodes.extend(self.after.values().flatten().cloned());
        nodes.extend(self.pins.keys().cloned());
        let mut waiting: BTreeMap<String, BTreeSet<String>> = nodes
            .iter()
            .map(|n| (n.clone(), self.after.get(n).cloned().unwrap_or_default()))
            .collect();
        let mut out = Vec::new();
        while !waiting.is_empty() {
            let ready: Vec<String> = waiting
                .iter()
                .filter(|(_, deps)| deps.is_empty())
                .map(|(n, _)| n.clone())
                .collect();
            let take = if ready.is_empty() {
                vec![waiting.keys().next().cloned().unwrap_or_default()]
            } else {
                ready
            };
            for n in take {
                waiting.remove(&n);
                for deps in waiting.values_mut() {
                    deps.remove(&n);
                }
                out.push(n);
            }
        }
        out.retain(|n| self.pins.contains_key(n));
        out
    }
}

pub(crate) fn head_of(repo_dir: &Path) -> Option<String> {
    [
        "refs/remotes/origin/HEAD",
        "refs/remotes/origin/main",
        "refs/remotes/origin/master",
    ]
    .iter()
    .find_map(|r| {
        let out = Command::new("git")
            .args(["rev-parse", "--verify", "--quiet", r])
            .current_dir(repo_dir)
            .output()
            .ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
    })
}

pub(crate) fn lagging(pins: &[Pin], head: &dyn Fn(&str) -> Option<String>) -> Vec<(Pin, String)> {
    pins.iter()
        .filter_map(|p| {
            let h = head(&p.library)?;
            (h != p.rev).then(|| (p.clone(), h))
        })
        .collect()
}

pub(crate) fn state_path() -> PathBuf {
    crate::cache::tend_cache_root()
        .join("pins")
        .join("state.json")
}

pub(crate) fn spool_dir() -> PathBuf {
    crate::cache::tend_cache_root()
        .join("pins")
        .join("workorders")
}

#[must_use]
pub(crate) fn read_state(path: &Path) -> PinState {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn write_json<T: Serialize>(path: &Path, value: &T) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension(["json.", &std::process::id().to_string(), ".tmp"].concat());
    std::fs::write(&tmp, serde_json::to_vec_pretty(value)?)?;
    std::fs::rename(&tmp, path)
}

impl PinState {
    pub(crate) fn stale_count(&self) -> usize {
        self.held.values().filter(|h| h.stale).count()
    }

    pub(crate) fn tighten(&mut self) {
        let n = self.stale_count();
        self.ratchet = Some(self.ratchet.map_or(n, |r| r.min(n)));
    }

    pub(crate) fn over_ratchet(&self) -> bool {
        self.ratchet.is_some_and(|r| self.stale_count() > r)
    }

    pub(crate) fn lines(&self) -> Vec<String> {
        let mark = if self.over_ratchet() { "❌" } else { "✅" };
        let mut out = vec![format!(
            "{mark} stale-pin: {} (ratchet {})",
            self.stale_count(),
            self.ratchet.map_or("unset".to_string(), |r| r.to_string())
        )];
        out.extend(self.held.values().map(|h| {
            let class = if h.stale { "stale-pin" } else { "held-relock" };
            let moved: Vec<String> = h
                .moved
                .iter()
                .map(|m| format!("{} {}..{}", m.library, short(&m.from), short(&m.to)))
                .collect();
            format!(
                "{class} {}/{} {:?} ({}): {}",
                h.workspace,
                h.repo,
                h.level,
                moved.join(", "),
                h.first_error
            )
        }));
        out
    }
}

fn short(rev: &str) -> &str {
    rev.get(..7).unwrap_or(rev)
}

fn key(workspace: &str, repo: &str) -> String {
    [workspace, "/", repo].concat()
}

fn git_out(dir: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .with_context(|| format!("git {args:?}"))?;
    if !out.status.success() {
        bail!(
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn discard(dir: &Path) -> Result<()> {
    git_out(dir, &["reset", "--hard", "--quiet", "HEAD"]).map(|_| ())
}

fn commit_message(moved: &[Moved], level: Level, gate: &str) -> String {
    let kinds: BTreeSet<LockKind> = moved.iter().map(|m| m.kind).collect();
    let files: Vec<&str> = kinds.iter().map(|k| k.file()).collect();
    let commands: Vec<&str> = kinds.iter().map(|k| k.command()).collect();
    let fix = if level == Level::L1 {
        "; blue check --fix"
    } else {
        ""
    };
    let moves: Vec<String> = moved
        .iter()
        .map(|m| format!("{} {}..{}", m.library, short(&m.from), short(&m.to)))
        .collect();
    format!(
        "{}: {}{fix} moves {} (built: {gate})",
        files.join(", "),
        commands.join(", "),
        moves.join(", ")
    )
}

fn commit_and_push(dir: &Path, repo: &str, msg: &str, opts: &ExecOptions) -> Result<()> {
    git_out(dir, &["add", "-u"])?;
    git_out(dir, &["commit", "--quiet", "-m", msg])?;
    flake::push_with_retry(dir, repo, opts)
}

fn changed(dir: &Path) -> Result<bool> {
    Ok(!git_out(
        dir,
        &[
            "--no-optional-locks",
            "status",
            "--porcelain",
            "--untracked-files=no",
        ],
    )?
    .is_empty())
}

fn rung(
    dir: &Path,
    lag: &[(Pin, String)],
    tools: &dyn PinTools,
    fix: bool,
) -> std::result::Result<bool, String> {
    let kinds: BTreeSet<LockKind> = lag.iter().map(|(p, _)| p.kind).collect();
    for kind in kinds {
        let pins: Vec<Pin> = lag
            .iter()
            .filter(|(p, _)| p.kind == kind)
            .map(|(p, _)| p.clone())
            .collect();
        tools
            .relock(dir, kind, &pins)
            .map_err(|e| format!("{}: {e:#}", kind.command()))?;
    }
    if fix {
        tools
            .fix(dir)
            .map_err(|e| format!("blue check --fix: {e:#}"))?;
    }
    if !changed(dir).map_err(|e| e.to_string())? {
        return Ok(false);
    }
    match tools.gate(dir) {
        None => Ok(true),
        Some(e) => Err(e),
    }
}

pub(crate) fn run_consumer(
    ws: &Workspace,
    repo: &str,
    dir: &Path,
    lag: &[(Pin, String)],
    tools: &dyn PinTools,
    state: &mut PinState,
    opts: &ExecOptions,
) -> Outcome {
    let moved: Vec<Moved> = lag
        .iter()
        .map(|(p, to)| Moved {
            library: p.library.clone(),
            kind: p.kind,
            from: p.rev.clone(),
            to: to.clone(),
        })
        .collect();
    let k = key(&ws.name, repo);
    if let Some(h) = state.held.get(&k) {
        if h.moved == moved {
            return Outcome::Held(h.level);
        }
    }
    if let Err(e) = flake::ensure_clean(dir) {
        return Outcome::Skipped(format!("{e:#}"));
    }
    if let Err(e) = flake::git_pull_ff(dir, repo, true) {
        return Outcome::Skipped(format!("{e:#}"));
    }
    let mut first_error = String::new();
    for (level, fix) in [(Level::L0, false), (Level::L1, true)] {
        match rung(dir, lag, tools, fix) {
            Ok(true) => {
                let msg = commit_message(&moved, level, &tools.gate_name());
                return match commit_and_push(dir, repo, &msg, opts) {
                    Ok(()) => {
                        state.held.remove(&k);
                        Outcome::Landed(level)
                    }
                    Err(e) => {
                        let _ = discard(dir);
                        Outcome::Skipped(format!("{e:#}"))
                    }
                };
            }
            Ok(false) => {
                state.held.remove(&k);
                return Outcome::Skipped("the relock moved nothing".to_string());
            }
            Err(e) => {
                let _ = discard(dir);
                if first_error.is_empty() {
                    first_error = e;
                }
            }
        }
    }
    let stale = tools.gate(dir).is_some();
    let order = WorkOrder {
        kind: "stale-pin".to_string(),
        subject: format!("factory.workorder.opened.stale-pin-{repo}"),
        workspace: ws.name.clone(),
        repo: repo.to_string(),
        moved: moved.clone(),
        first_error: first_error.clone(),
        tried: vec![Level::L0, Level::L1],
        opened_unix: crate::flake_held::now_unix(),
    };
    let level = if tools.hand_off(&order).is_ok() {
        Level::L2
    } else {
        Level::L3
    };
    state.held.insert(
        k,
        Held {
            workspace: ws.name.clone(),
            repo: repo.to_string(),
            level,
            stale,
            moved,
            first_error,
            held_unix: order.opened_unix,
        },
    );
    Outcome::Held(level)
}

pub(crate) fn chain_refusal(ws: &Workspace) -> Option<&'static str> {
    flake::chain_refusal(ws).or_else(|| {
        (!ws.push_ahead)
            .then_some("the pin chain pushes main, and this workspace does not push ahead")
    })
}

pub(crate) fn run_workspace(
    ws: &Workspace,
    tools: &dyn PinTools,
    state_file: &Path,
    opts: &ExecOptions,
) -> Result<Vec<(String, Outcome)>> {
    if chain_refusal(ws).is_some() {
        return Ok(Vec::new());
    }
    let base = ws.resolved_base_dir()?;
    let owner = ws.org.clone().unwrap_or_else(|| ws.name.clone());
    let repos: Vec<String> = std::fs::read_dir(&base)?
        .filter_map(|e| e.ok())
        .filter(|e| e.path().join(".git").exists())
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    let registry = std::fs::read_to_string(base.join("blue").join("gen").join("consumers.json"))
        .map(|j| registry_edges(&j))
        .unwrap_or_default();
    let flake_edges: Vec<(String, String)> = crate::flake_graph::FlakeGraph::for_workspace(ws)
        .map(|(g, _)| {
            g.deps()
                .iter()
                .flat_map(|(repo, deps)| deps.iter().map(|d| (d.clone(), repo.clone())))
                .collect()
        })
        .unwrap_or_default();
    let graph = PinGraph::derive(&base, &repos, &owner)
        .with_edges(registry)
        .with_edges(flake_edges);
    let mut state = read_state(state_file);
    let mut out = Vec::new();
    for repo in graph.order() {
        let dir = base.join(&repo);
        let pins = pins_of(&dir, &owner);
        let lag = lagging(&pins, &|lib| head_of(&base.join(lib)));
        if lag.is_empty() {
            state.held.remove(&key(&ws.name, &repo));
            continue;
        }
        let outcome = run_consumer(ws, &repo, &dir, &lag, tools, &mut state, opts);
        out.push((repo, outcome));
    }
    state.tighten();
    write_json(state_file, &state)?;
    Ok(out)
}

pub(crate) struct SystemTools {
    pub gate_slice: Option<String>,
    pub gate_timeout: u64,
    pub gate_keep_going: bool,
    pub spool: PathBuf,
}

impl SystemTools {
    fn run(
        &self,
        dir: &Path,
        program: &str,
        args: &[&str],
        secs: u64,
    ) -> Result<std::process::Output> {
        let argv = flake::gate_argv(
            program,
            args,
            self.gate_slice.as_deref(),
            secs,
            dir,
            &|k| std::env::var(k).ok(),
        );
        let mut c = Command::new(&argv[0]);
        c.args(&argv[1..]).current_dir(dir).env("PWD", dir);
        run_bounded_sync(c, secs, program)
    }
}

fn first_error_line(out: &std::process::Output, label: &str) -> String {
    let text = [
        String::from_utf8_lossy(&out.stderr),
        String::from_utf8_lossy(&out.stdout),
    ]
    .concat();
    text.lines()
        .find(|l| l.contains("error") || l.contains("❌") || l.contains(" B0"))
        .or_else(|| text.lines().find(|l| !l.trim().is_empty()))
        .unwrap_or(label)
        .trim()
        .to_string()
}

impl PinTools for SystemTools {
    fn relock(&self, repo: &Path, kind: LockKind, lagging: &[Pin]) -> Result<()> {
        let outs = match kind {
            LockKind::Bluefile => {
                let mut c = Command::new("blue");
                c.args(["lock", "."]).current_dir(repo);
                vec![run_bounded_sync(
                    c,
                    crate::watch::SUBPROCESS_DEADLINE_SECS,
                    "blue lock",
                )?]
            }
            LockKind::Cargo => {
                let mut outs = Vec::new();
                let packages: BTreeSet<&str> = lagging
                    .iter()
                    .filter_map(|p| p.package.as_deref())
                    .collect();
                for p in packages {
                    let mut c = Command::new("cargo");
                    c.args(["update", "-p", p]).current_dir(repo);
                    outs.push(run_bounded_sync(
                        c,
                        crate::watch::SUBPROCESS_DEADLINE_SECS,
                        "cargo update",
                    )?);
                }
                outs
            }
        };
        match outs.iter().find(|o| !o.status.success()) {
            Some(o) => bail!("{}", first_error_line(o, kind.command())),
            None => Ok(()),
        }
    }

    fn fix(&self, repo: &Path) -> Result<()> {
        let files = git_out(repo, &["ls-files", "*.b"])?;
        for f in files.lines().filter(|l| !l.is_empty()) {
            let mut c = Command::new("blue");
            c.args(["check", "--fix", f]).current_dir(repo);
            run_bounded_sync(
                c,
                crate::watch::SUBPROCESS_DEADLINE_SECS,
                "blue check --fix",
            )?;
        }
        Ok(())
    }

    fn gate(&self, repo: &Path) -> Option<String> {
        if repo.join("Bluefile").exists() {
            match self.run(
                repo,
                "blue",
                &["test", "--stage", "ci", "."],
                self.gate_timeout,
            ) {
                Ok(o) if o.status.success() => {}
                Ok(o) => return Some(first_error_line(&o, "blue test --stage ci failed")),
                Err(e) => return Some(format!("{e:#}")),
            }
        }
        if repo.join("flake.nix").exists() {
            return flake::verify_flake(
                repo,
                &flake::GateRun {
                    gate: FlakeGate::Build,
                    timeout_secs: self.gate_timeout,
                    slice: self.gate_slice.clone(),
                    keep_going: self.gate_keep_going,
                },
            );
        }
        None
    }

    fn gate_name(&self) -> String {
        "blue test --stage ci, nix flake check".to_string()
    }

    fn hand_off(&self, order: &WorkOrder) -> Result<()> {
        let name = format!(
            "{}-{}-{}.json",
            order.opened_unix, order.workspace, order.repo
        );
        write_json(&self.spool.join(name), order).context("spooling the work order")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::git;
    use std::cell::RefCell;

    const OWNER: &str = "pleme-io";

    #[test]
    fn a_bluefile_lock_pins_each_owned_source() {
        let lock = r#"{"schema":1,"sources":{
            "houshi":{"url":"github:pleme-io/bidama-houshi","rev":"aaa"},
            "far":{"url":"github:other/x","rev":"bbb"}}}"#;
        assert_eq!(
            bluefile_pins(lock, OWNER),
            vec![Pin {
                library: "bidama-houshi".into(),
                kind: LockKind::Bluefile,
                rev: "aaa".into(),
                package: None
            }]
        );
    }

    #[test]
    fn a_cargo_lock_pins_each_owned_git_source() {
        let lock = r#"
[[package]]
name = "kyohi"
version = "0.1.0"
source = "git+https://github.com/pleme-io/blue?branch=main#abc123"

[[package]]
name = "serde"
version = "1.0.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
"#;
        assert_eq!(
            cargo_pins(lock, OWNER),
            vec![Pin {
                library: "blue".into(),
                kind: LockKind::Cargo,
                rev: "abc123".into(),
                package: Some("kyohi".into())
            }]
        );
    }

    #[test]
    fn the_wave_relocks_libraries_before_their_consumers() {
        let mut g = PinGraph::default();
        let pin = |l: &str| Pin {
            library: l.into(),
            kind: LockKind::Bluefile,
            rev: "r".into(),
            package: None,
        };
        g.pins.insert("rubrica".into(), vec![pin("bidama-houshi")]);
        g.pins
            .insert("bidama-houshi".into(), vec![pin("bidama-kyohi")]);
        g.after
            .insert("rubrica".into(), ["bidama-houshi".to_string()].into());
        g.after
            .insert("bidama-houshi".into(), ["bidama-kyohi".to_string()].into());
        let consumers = r#"{"consumers":[{"name":"bidama-kyohi","pins":[{"kind":"flake","node":"blue","rev":"x"}]},
                                         {"name":"actions","pins":[{"kind":"setup","rev":"main"}]}]}"#;
        let g = g.with_edges(registry_edges(consumers));
        assert_eq!(g.order(), vec!["bidama-houshi", "rubrica"]);
        assert_eq!(
            g.after.get("bidama-kyohi"),
            Some(&["blue".to_string()].into())
        );
        assert!(!g.after.contains_key("actions"));
    }

    struct Fixture {
        _tmp: tempfile::TempDir,
        base: PathBuf,
        lib_origin: PathBuf,
        consumer_origin: PathBuf,
        old: String,
    }

    fn commit(dir: &Path, file: &str, body: &str, msg: &str) -> String {
        std::fs::write(dir.join(file), body).unwrap();
        git(dir, &["add", file]);
        git(dir, &["commit", "-q", "-m", msg]);
        git(dir, &["rev-parse", "HEAD"])
    }

    fn lock_body(rev: &str) -> String {
        format!(
            r#"{{"schema":1,"sources":{{"houshi":{{"url":"github:pleme-io/bidama-houshi","rev":"{rev}"}}}}}}"#
        )
    }

    fn clone(origin: &Path, at: &Path) {
        git(
            at.parent().unwrap(),
            &[
                "clone",
                "-q",
                origin.to_str().unwrap(),
                at.to_str().unwrap(),
            ],
        );
        git(at, &["config", "user.name", "t"]);
        git(at, &["config", "user.email", "t@t"]);
    }

    fn fixture(library_fixed: bool) -> Fixture {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let base = root.join("pleme-io");
        std::fs::create_dir_all(&base).unwrap();
        let lib_origin = root.join("houshi.git");
        let consumer_origin = root.join("rubrica.git");
        for o in [&lib_origin, &consumer_origin] {
            git(
                &root,
                &["init", "-q", "--bare", "-b", "main", o.to_str().unwrap()],
            );
        }
        let seed = root.join("seed-lib");
        git(&root, &["init", "-q", "-b", "main", seed.to_str().unwrap()]);
        git(&seed, &["config", "user.name", "t"]);
        git(&seed, &["config", "user.email", "t@t"]);
        let old = commit(&seed, "houshi.b", "def stamp = kyohi::why\n", "old head");
        let body = if library_fixed {
            "def stamp = kyohi::second\n"
        } else {
            "def stamp = kyohi::why\ndef more = 1\n"
        };
        commit(&seed, "houshi.b", body, "new head");
        git(&seed, &["push", "-q", lib_origin.to_str().unwrap(), "main"]);

        let seed = root.join("seed-consumer");
        git(&root, &["init", "-q", "-b", "main", seed.to_str().unwrap()]);
        git(&seed, &["config", "user.name", "t"]);
        git(&seed, &["config", "user.email", "t@t"]);
        commit(&seed, "Bluefile.lock", &lock_body(&old), "pin the old head");
        git(
            &seed,
            &["push", "-q", consumer_origin.to_str().unwrap(), "main"],
        );

        clone(&lib_origin, &base.join("bidama-houshi"));
        clone(&consumer_origin, &base.join("rubrica"));
        Fixture {
            _tmp: tmp,
            base,
            lib_origin,
            consumer_origin,
            old,
        }
    }

    struct RetiredWords {
        lib: PathBuf,
        orders: RefCell<Vec<WorkOrder>>,
    }

    impl PinTools for RetiredWords {
        fn relock(&self, repo: &Path, _kind: LockKind, _lagging: &[Pin]) -> Result<()> {
            let head = head_of(&self.lib).unwrap();
            std::fs::write(repo.join("Bluefile.lock"), lock_body(&head))?;
            Ok(())
        }
        fn fix(&self, _repo: &Path) -> Result<()> {
            Ok(())
        }
        fn gate(&self, repo: &Path) -> Option<String> {
            let lock = std::fs::read_to_string(repo.join("Bluefile.lock")).ok()?;
            let pin = bluefile_pins(&lock, OWNER).pop()?;
            let src = git(&self.lib, &["show", &format!("{}:houshi.b", pin.rev)]);
            src.contains("kyohi::why").then(|| {
                "error[B0011]: kyohi::why is retired; its successor is kyohi::second".to_string()
            })
        }
        fn gate_name(&self) -> String {
            "retired-word check".into()
        }
        fn hand_off(&self, order: &WorkOrder) -> Result<()> {
            self.orders.borrow_mut().push(order.clone());
            Ok(())
        }
    }

    fn workspace(base: &Path, push_policy: &str) -> Workspace {
        serde_yaml_ng::from_str(&format!(
            "name: pleme-io\nbase_dir: {}\npush_ahead: true\npush_policy: {push_policy}\n",
            base.display()
        ))
        .unwrap()
    }

    fn opts() -> ExecOptions {
        ExecOptions {
            quiet: true,
            on_push_reject: crate::config::PushReject::Regate,
            ..ExecOptions::default()
        }
    }

    #[test]
    fn a_consumer_pinned_to_a_head_that_used_a_retired_word_is_relocked_and_pushed() {
        let f = fixture(true);
        let tools = RetiredWords {
            lib: f.base.join("bidama-houshi"),
            orders: RefCell::new(Vec::new()),
        };
        assert!(tools.gate(&f.base.join("rubrica")).is_some());
        let state_file = f.base.join("state.json");
        let out = run_workspace(&workspace(&f.base, "main"), &tools, &state_file, &opts()).unwrap();
        assert_eq!(
            out,
            vec![("rubrica".to_string(), Outcome::Landed(Level::L0))]
        );
        let new_head = git(&f.lib_origin, &["rev-parse", "main"]);
        let pushed = git(&f.consumer_origin, &["show", "main:Bluefile.lock"]);
        assert!(pushed.contains(&new_head), "{pushed}");
        assert!(!pushed.contains(&f.old));
        let subject = git(&f.consumer_origin, &["log", "-1", "--format=%s", "main"]);
        assert!(
            subject.starts_with("Bluefile.lock: blue lock . moves bidama-houshi"),
            "{subject}"
        );
        let state = read_state(&state_file);
        assert_eq!(state.stale_count(), 0);
        assert!(tools.orders.borrow().is_empty());
    }

    #[test]
    fn a_relock_that_stays_red_is_handed_off_and_counted_as_a_stale_pin() {
        let f = fixture(false);
        let tools = RetiredWords {
            lib: f.base.join("bidama-houshi"),
            orders: RefCell::new(Vec::new()),
        };
        let before = git(&f.consumer_origin, &["rev-parse", "main"]);
        let state_file = f.base.join("state.json");
        let ws = workspace(&f.base, "main");
        let out = run_workspace(&ws, &tools, &state_file, &opts()).unwrap();
        assert_eq!(out, vec![("rubrica".to_string(), Outcome::Held(Level::L2))]);
        assert_eq!(git(&f.consumer_origin, &["rev-parse", "main"]), before);
        let state = read_state(&state_file);
        assert_eq!(state.stale_count(), 1);
        assert_eq!(state.ratchet, Some(1));
        let held = state.held.values().next().unwrap();
        assert!(held.first_error.contains("kyohi::why is retired"));
        let orders = tools.orders.borrow();
        assert_eq!(orders.len(), 1);
        assert_eq!(
            orders[0].subject,
            "factory.workorder.opened.stale-pin-rubrica"
        );
        assert_eq!(orders[0].tried, vec![Level::L0, Level::L1]);
        drop(orders);
        let again = run_workspace(&ws, &tools, &state_file, &opts()).unwrap();
        assert_eq!(
            again,
            vec![("rubrica".to_string(), Outcome::Held(Level::L2))]
        );
        assert_eq!(tools.orders.borrow().len(), 1);
    }

    #[test]
    fn a_pr_workspace_runs_no_pin_chain() {
        let f = fixture(true);
        let tools = RetiredWords {
            lib: f.base.join("bidama-houshi"),
            orders: RefCell::new(Vec::new()),
        };
        let before = git(&f.consumer_origin, &["rev-parse", "main"]);
        let out = run_workspace(
            &workspace(&f.base, "pr"),
            &tools,
            &f.base.join("state.json"),
            &opts(),
        )
        .unwrap();
        assert!(out.is_empty());
        assert_eq!(git(&f.consumer_origin, &["rev-parse", "main"]), before);
    }

    #[test]
    fn the_stale_pin_count_is_a_ratchet() {
        let held = |stale| Held {
            workspace: "w".into(),
            repo: "r".into(),
            level: Level::L3,
            stale,
            moved: Vec::new(),
            first_error: String::new(),
            held_unix: 0,
        };
        let mut s = PinState::default();
        s.held.insert("w/a".into(), held(true));
        s.held.insert("w/b".into(), held(true));
        s.tighten();
        assert_eq!(s.ratchet, Some(2));
        s.held.remove("w/b");
        s.tighten();
        assert_eq!(s.ratchet, Some(1));
        s.held.insert("w/c".into(), held(true));
        assert!(s.over_ratchet());
        assert!(s.lines()[0].starts_with("❌ stale-pin: 2 (ratchet 1)"));
    }
}
