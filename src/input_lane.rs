use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{bail, Context, Result};

use crate::config::{Config, FlakeInputMode, InputLane, Workspace};
use crate::watch::{parse_flake_lock_input, run_bounded_sync, SUBPROCESS_DEADLINE_SECS};

const IDLE: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Lane {
    pub name: String,
    pub repo_url: String,
    pub upstream_url: Option<String>,
    pub input: String,
    pub mode: FlakeInputMode,
    pub dir: PathBuf,
    pub slice: Option<String>,
    pub cfg: InputLane,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Settled {
    Current { rev: String },
    Pushed { from: String, to: String },
}

impl Settled {
    fn line(&self) -> String {
        match self {
            Self::Current { rev } => ["current at ", short(rev)].concat(),
            Self::Pushed { from, to } => ["pushed ", short(from), " -> ", short(to)].concat(),
        }
    }
}

pub(crate) trait LaneTools {
    fn upstream_head(&self, url: &str) -> Result<String>;
    fn update(&self, dir: &Path, input: &str) -> Result<()>;
    fn gate(&self, lane: &Lane) -> Result<()>;
}

pub(crate) struct SystemTools;

impl LaneTools for SystemTools {
    fn upstream_head(&self, url: &str) -> Result<String> {
        let mut c = Command::new("git");
        c.args(["ls-remote", url, "HEAD"])
            .env("GIT_TERMINAL_PROMPT", "0");
        let out = checked(c, SUBPROCESS_DEADLINE_SECS, "git ls-remote")?;
        String::from_utf8_lossy(&out.stdout)
            .split_whitespace()
            .next()
            .map(str::to_owned)
            .with_context(|| ["no HEAD at ", url].concat())
    }

    fn update(&self, dir: &Path, input: &str) -> Result<()> {
        let mut c = Command::new("nix");
        c.args(["flake", "update", "--refresh", input])
            .current_dir(dir);
        checked(c, SUBPROCESS_DEADLINE_SECS * 3, "nix flake update").map(drop)
    }

    fn gate(&self, lane: &Lane) -> Result<()> {
        for args in gate_commands(&lane.cfg) {
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            let argv = crate::flake::gate_argv(
                "nix",
                &args,
                lane.slice.as_deref(),
                lane.cfg.gate_timeout,
                &|k| std::env::var(k).ok(),
            );
            let mut c = Command::new(&argv[0]);
            c.args(&argv[1..]).current_dir(&lane.dir);
            checked(c, lane.cfg.gate_timeout, &["nix ", &args.join(" ")].concat())?;
        }
        Ok(())
    }
}

pub(crate) fn gate_commands(cfg: &InputLane) -> Vec<Vec<String>> {
    let own = |xs: &[&str]| xs.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
    let mut out: Vec<Vec<String>> = cfg
        .eval
        .iter()
        .map(|i| {
            let mut a = own(&["eval", "--quiet", "--raw", "--inputs-from", "."]);
            a.push([i, ".drvPath"].concat());
            a
        })
        .collect();
    if !cfg.build.is_empty() {
        let mut a = own(&["build", "--quiet", "--no-link", "--inputs-from", "."]);
        a.extend(cfg.build.iter().cloned());
        out.push(a);
    }
    out
}

pub(crate) fn commit_message(lane: &Lane) -> String {
    let proof: Vec<String> = [("nix eval ", &lane.cfg.eval), ("nix build ", &lane.cfg.build)]
        .into_iter()
        .filter(|(_, xs)| !xs.is_empty())
        .map(|(verb, xs)| [verb, &xs.join(" ")].concat())
        .collect();
    [
        "flake.lock: nix flake update ",
        &lane.input,
        " (built: ",
        &proof.join(", "),
        ")",
    ]
    .concat()
}

pub(crate) fn lanes_of(cfg: &Config, only: Option<&str>, root: &Path) -> Vec<Lane> {
    if !cfg.daemon.lock_writes {
        return Vec::new();
    }
    cfg.workspaces
        .iter()
        .filter(|ws| only.is_none_or(|o| o == ws.name))
        .flat_map(|ws| lanes_in(ws, cfg.flake_update_daemon.gate_slice.as_ref(), root))
        .collect()
}

fn lanes_in(ws: &Workspace, slice: Option<&String>, root: &Path) -> Vec<Lane> {
    if ws.push_policy == crate::config::PushPolicy::Pr {
        return Vec::new();
    }
    ws.watch
        .iter()
        .filter(|w| w.enable)
        .flat_map(|w| &w.flake_input_watches)
        .filter(|f| f.lane.enable)
        .map(|f| Lane {
            name: [&ws.name, "/", &f.repo, " ", &f.input].concat(),
            repo_url: ws.clone_url(&f.repo),
            upstream_url: f.upstream.as_deref().map(github_url),
            input: f.input.clone(),
            mode: f.mode.clone(),
            dir: root.join(&ws.name).join(&f.repo).join(&f.input),
            slice: slice.cloned(),
            cfg: f.lane.clone(),
        })
        .collect()
}

fn github_url(owner_repo: &str) -> String {
    ["https://github.com/", owner_repo].concat()
}

pub(crate) fn run_lane(lane: &Lane, tools: &dyn LaneTools) -> Result<Settled> {
    if lane.mode != FlakeInputMode::Commits {
        bail!("a lane follows commits; mode tags is not supported");
    }
    if lane.cfg.build.is_empty() && lane.cfg.eval.is_empty() {
        bail!("the lane names no build or eval installable, so nothing would gate the push");
    }
    let mut rejected = String::new();
    for _ in 0..lane.cfg.attempts.max(1) {
        sync_clone(lane)?;
        let lock = lane.dir.join("flake.lock");
        let (from, owner, repo) = parse_flake_lock_input(&lock, &lane.input)?;
        let upstream = lane
            .upstream_url
            .clone()
            .unwrap_or_else(|| github_url(&[&owner, "/", &repo].concat()));
        let head = tools.upstream_head(&upstream)?;
        if from == head {
            return Ok(Settled::Current { rev: from });
        }
        tools.update(&lane.dir, &lane.input)?;
        let (to, _, _) = parse_flake_lock_input(&lock, &lane.input)?;
        if to == from {
            bail!(
                "upstream is at {} but nix flake update left the lock at {}",
                short(&head),
                short(&from)
            );
        }
        tools.gate(lane)?;
        git(&lane.dir, &["add", "flake.lock"])?;
        git(&lane.dir, &["commit", "-q", "-m", &commit_message(lane)])?;
        let mut push = git_command(&lane.dir, &["push", "-q", "origin", "HEAD"]);
        push.env("LC_ALL", "C");
        let out = run_bounded_sync(push, SUBPROCESS_DEADLINE_SECS, "git push")?;
        if out.status.success() {
            return Ok(Settled::Pushed { from, to });
        }
        rejected = last_line(&out.stderr);
        let stderr = String::from_utf8_lossy(&out.stderr);
        if !(stderr.contains("non-fast-forward") || stderr.contains("fetch first")) {
            bail!("git push failed: {}", stderr.trim());
        }
    }
    bail!(
        "the branch moved under the push {} time(s): {rejected}",
        lane.cfg.attempts.max(1)
    )
}

fn sync_clone(lane: &Lane) -> Result<()> {
    if !lane.dir.join(".git").exists() {
        let parent = lane.dir.parent().context("the lane clone has no parent")?;
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
        let mut c = Command::new("git");
        c.args(["clone", "-q", &lane.repo_url])
            .arg(&lane.dir)
            .env("GIT_TERMINAL_PROMPT", "0");
        checked(c, SUBPROCESS_DEADLINE_SECS * 3, "git clone")?;
    }
    git(&lane.dir, &["fetch", "-q", "origin"])?;
    git(&lane.dir, &["reset", "-q", "--hard", "@{upstream}"])
}

fn git_command(dir: &Path, args: &[&str]) -> Command {
    let mut c = Command::new("git");
    c.args(args)
        .current_dir(dir)
        .env("GIT_TERMINAL_PROMPT", "0");
    c
}

fn git(dir: &Path, args: &[&str]) -> Result<()> {
    let what = ["git ", args.first().copied().unwrap_or("")].concat();
    checked(git_command(dir, args), SUBPROCESS_DEADLINE_SECS, &what).map(drop)
}

fn checked(c: Command, secs: u64, what: &str) -> Result<Output> {
    let out = run_bounded_sync(c, secs, what)?;
    if !out.status.success() {
        bail!("{what} failed: {}", last_line(&out.stderr));
    }
    Ok(out)
}

fn last_line(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    let error = lines.clone().filter(|l| l.contains("error")).last();
    error.or_else(|| lines.next_back()).unwrap_or("no output").to_owned()
}

fn short(rev: &str) -> &str {
    rev.get(..12).unwrap_or(rev)
}

pub(crate) fn clone_root() -> PathBuf {
    crate::cache::tend_cache_root().join("lanes")
}

pub(crate) fn beat_path() -> PathBuf {
    crate::cache::tend_cache_root()
        .join("daemon")
        .join("input-lane-beat.json")
}

pub(crate) fn verdict(results: &HashMap<String, Result<Settled, String>>) -> (&'static str, String) {
    let mut rows: Vec<(&String, &Result<Settled, String>)> = results.iter().collect();
    rows.sort_by_key(|(name, _)| *name);
    let failed: Vec<String> = rows
        .iter()
        .filter_map(|(name, r)| r.as_ref().err().map(|e| [name.as_str(), ": ", e].concat()))
        .collect();
    if !failed.is_empty() {
        return (
            "blocked",
            [&failed.join("; "), " → tend input-lane"].concat(),
        );
    }
    let settled: Vec<String> = rows
        .iter()
        .filter_map(|(name, r)| r.as_ref().ok().map(|s| [name.as_str(), ": ", &s.line()].concat()))
        .collect();
    ("ok", settled.join("; "))
}

fn beat(results: &HashMap<String, Result<Settled, String>>) {
    let (state, why) = verdict(results);
    if let Err(e) = crate::heartbeat::beat(&beat_path(), state, &why, SystemTime::now()) {
        eprintln!("input-lane: beat unwritten: {e:#}");
    }
}

fn settle(lane: &Lane, tools: &dyn LaneTools) -> Result<Settled, String> {
    let settled = run_lane(lane, tools).map_err(|e| format!("{e:#}"));
    let (outcome, detail) = match &settled {
        Ok(s) => ("ok", s.line()),
        Err(e) => ("blocked", e.clone()),
    };
    if !matches!(settled, Ok(Settled::Current { .. })) {
        eprintln!("input-lane: {}: {detail}", lane.name);
        crate::audit::AuditLog::default_path().log(
            "input_lane",
            serde_json::json!({ "lane": lane.name, "outcome": outcome, "detail": detail }),
        );
    }
    settled
}

pub(crate) fn run_once(cfg: &Config, only: Option<&str>) -> Result<Vec<String>> {
    if !cfg.daemon.lock_writes {
        bail!("this host writes no locks (daemon.lock_writes is false); run it on the host that does");
    }
    let results: HashMap<String, Result<Settled, String>> = lanes_of(cfg, only, &clone_root())
        .iter()
        .map(|l| (l.name.clone(), settle(l, &SystemTools)))
        .collect();
    if results.is_empty() {
        return Ok(vec!["no input lane is enabled".to_owned()]);
    }
    beat(&results);
    let (state, why) = verdict(&results);
    if state != "ok" {
        bail!("{why}");
    }
    Ok(why.split("; ").map(str::to_owned).collect())
}

pub(crate) fn due(lane: &Lane, last: &HashMap<String, Instant>, now: Instant) -> bool {
    last.get(&lane.name)
        .is_none_or(|t| now.duration_since(*t) >= Duration::from_secs(lane.cfg.interval))
}

fn halted() -> Option<String> {
    let reader = crate::pressure::SystemPressureReader {
        path: crate::cache::tend_cache_root(),
    };
    let reading = crate::pressure::PressureReader::read(&reader).ok()?;
    let verdict =
        crate::pressure::assess(reading, crate::pressure::Thresholds::default(), 1);
    verdict
        .inflight(1)
        .is_none()
        .then(|| verdict.why().to_owned())
}

pub(crate) async fn run_loop(
    loader: crate::config_layers::ConfigLoader,
    only: Option<String>,
    mut shutdown: tsunagu::Shutdown,
) {
    let mut last: HashMap<String, Instant> = HashMap::new();
    let mut results: HashMap<String, Result<Settled, String>> = HashMap::new();
    loop {
        match loader.load() {
            Ok(cfg) => {
                let lanes = lanes_of(&cfg, only.as_deref(), &clone_root());
                results.retain(|name, _| lanes.iter().any(|l| &l.name == name));
                for lane in lanes {
                    if !due(&lane, &last, Instant::now()) {
                        continue;
                    }
                    last.insert(lane.name.clone(), Instant::now());
                    let name = lane.name.clone();
                    let ran = tokio::task::spawn_blocking(move || match halted() {
                        Some(why) => Err(["host pressure: ", &why].concat()),
                        None => settle(&lane, &SystemTools),
                    })
                    .await
                    .unwrap_or_else(|e| Err(format!("the lane panicked: {e}")));
                    results.insert(name, ran);
                    beat(&results);
                }
            }
            Err(e) => eprintln!("input-lane: config refused: {e:#}"),
        }
        tokio::select! {
            () = tokio::time::sleep(IDLE) => {}
            () = shutdown.wait_ref() => break,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    const OLD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const NEW: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn lock(rev: &str) -> String {
        serde_json::json!({
            "nodes": {
                "root": { "inputs": { "claude-code": "claude-code" } },
                "claude-code": { "locked": { "rev": rev, "owner": "sadjow", "repo": "claude-code-nix" } }
            },
            "root": "root"
        })
        .to_string()
    }

    fn sh(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    struct Field {
        _tmp: tempfile::TempDir,
        origin: PathBuf,
        peer: PathBuf,
        lane: Lane,
    }

    fn field() -> Field {
        let tmp = tempfile::TempDir::new().unwrap();
        let origin = tmp.path().join("origin.git");
        let peer = tmp.path().join("peer");
        sh(
            tmp.path(),
            &["init", "-q", "--bare", "-b", "main", origin.to_str().unwrap()],
        );
        sh(
            tmp.path(),
            &["clone", "-q", origin.to_str().unwrap(), peer.to_str().unwrap()],
        );
        sh(&peer, &["checkout", "-q", "-B", "main"]);
        std::fs::write(peer.join("flake.lock"), lock(OLD)).unwrap();
        sh(&peer, &["add", "."]);
        sh(&peer, &["commit", "-q", "-m", "seed"]);
        sh(&peer, &["push", "-q", "-u", "origin", "main"]);
        let dir = tmp.path().join("lanes/clone");
        std::fs::create_dir_all(dir.parent().unwrap()).unwrap();
        sh(
            tmp.path(),
            &["clone", "-q", origin.to_str().unwrap(), dir.to_str().unwrap()],
        );
        sh(&dir, &["config", "user.name", "t"]);
        sh(&dir, &["config", "user.email", "t@t"]);
        sh(&dir, &["config", "commit.gpgsign", "false"]);
        let lane = Lane {
            name: "w/nix claude-code".into(),
            repo_url: origin.to_str().unwrap().into(),
            upstream_url: None,
            input: "claude-code".into(),
            mode: FlakeInputMode::Commits,
            dir,
            slice: None,
            cfg: InputLane {
                enable: true,
                build: vec!["claude-code#claude-code".into()],
                eval: vec!["claude-code#packages.aarch64-darwin.claude-code".into()],
                ..InputLane::default()
            },
        };
        Field {
            _tmp: tmp,
            origin,
            peer,
            lane,
        }
    }

    impl Field {
        fn head_lock(&self) -> String {
            sh(&self.origin, &["show", "main:flake.lock"])
        }
        fn commits(&self) -> usize {
            sh(&self.origin, &["rev-list", "--count", "main"])
                .parse()
                .unwrap()
        }
    }

    struct Fake<'a> {
        head: &'a str,
        moves_to: &'a str,
        gate: Result<(), &'a str>,
        races: Cell<usize>,
        gated: Cell<usize>,
        asked: RefCell<Vec<String>>,
        peer: Option<&'a Path>,
    }

    impl<'a> Fake<'a> {
        fn to(head: &'a str) -> Self {
            Self {
                head,
                moves_to: head,
                gate: Ok(()),
                races: Cell::new(0),
                gated: Cell::new(0),
                asked: RefCell::new(Vec::new()),
                peer: None,
            }
        }
    }

    impl LaneTools for Fake<'_> {
        fn upstream_head(&self, url: &str) -> Result<String> {
            self.asked.borrow_mut().push(url.to_owned());
            Ok(self.head.to_owned())
        }
        fn update(&self, dir: &Path, _: &str) -> Result<()> {
            std::fs::write(dir.join("flake.lock"), lock(self.moves_to))?;
            Ok(())
        }
        fn gate(&self, _: &Lane) -> Result<()> {
            self.gated.set(self.gated.get() + 1);
            if let (Some(peer), true) = (self.peer, self.races.get() > 0) {
                self.races.set(self.races.get() - 1);
                sh(peer, &["pull", "-q", "--ff-only"]);
                sh(peer, &["commit", "-q", "--allow-empty", "-m", "peer"]);
                sh(peer, &["push", "-q"]);
            }
            self.gate.map_err(|e| anyhow::anyhow!(e.to_owned()))
        }
    }

    #[test]
    fn a_stale_input_is_bumped_gated_and_pushed() {
        let f = field();
        let tools = Fake::to(NEW);
        let settled = run_lane(&f.lane, &tools).unwrap();
        assert_eq!(
            settled,
            Settled::Pushed {
                from: OLD.into(),
                to: NEW.into()
            }
        );
        assert!(f.head_lock().contains(NEW));
        assert_eq!(tools.gated.get(), 1);
        assert_eq!(
            *tools.asked.borrow(),
            ["https://github.com/sadjow/claude-code-nix"]
        );
        let message = sh(&f.origin, &["log", "-1", "--format=%s", "main"]);
        assert_eq!(
            crate::relock::named_inputs(&message),
            Some(vec!["claude-code".to_owned()])
        );
    }

    #[test]
    fn a_current_input_writes_nothing() {
        let f = field();
        let tools = Fake::to(OLD);
        assert_eq!(
            run_lane(&f.lane, &tools).unwrap(),
            Settled::Current { rev: OLD.into() }
        );
        assert_eq!((f.commits(), tools.gated.get()), (1, 0));
    }

    #[test]
    fn a_failed_gate_pushes_nothing_and_the_next_look_starts_clean() {
        let f = field();
        let red = Fake {
            gate: Err("does not build"),
            ..Fake::to(NEW)
        };
        let e = run_lane(&f.lane, &red).unwrap_err().to_string();
        assert!(e.contains("does not build"), "{e}");
        assert_eq!(f.commits(), 1);
        assert!(run_lane(&f.lane, &Fake::to(NEW)).is_ok());
        assert_eq!(f.commits(), 2);
    }

    #[test]
    fn a_branch_that_moves_under_the_push_is_gated_again_on_its_new_head() {
        let f = field();
        let tools = Fake {
            races: Cell::new(1),
            peer: Some(&f.peer),
            ..Fake::to(NEW)
        };
        run_lane(&f.lane, &tools).unwrap();
        assert_eq!(tools.gated.get(), 2);
        assert_eq!(f.commits(), 3);
        assert!(f.head_lock().contains(NEW));
    }

    #[test]
    fn a_branch_that_never_holds_still_gives_up_after_its_attempts() {
        let f = field();
        let tools = Fake {
            races: Cell::new(99),
            peer: Some(&f.peer),
            ..Fake::to(NEW)
        };
        let e = run_lane(&f.lane, &tools).unwrap_err().to_string();
        assert!(e.contains("3 time(s)"), "{e}");
        assert_eq!(tools.gated.get(), 3);
        assert!(f.head_lock().contains(OLD));
    }

    #[test]
    fn an_update_that_moves_nothing_is_an_error_not_current() {
        let f = field();
        let tools = Fake {
            moves_to: OLD,
            ..Fake::to(NEW)
        };
        let e = run_lane(&f.lane, &tools).unwrap_err().to_string();
        assert!(e.contains("left the lock at"), "{e}");
    }

    #[test]
    fn a_lane_without_a_gate_is_refused() {
        let mut f = field();
        f.lane.cfg.build.clear();
        f.lane.cfg.eval.clear();
        assert!(run_lane(&f.lane, &Fake::to(NEW)).is_err());
        assert_eq!(f.commits(), 1);
    }

    #[test]
    fn the_gate_resolves_every_installable_through_the_bumped_lock() {
        let f = field();
        assert_eq!(
            gate_commands(&f.lane.cfg),
            [
                vec![
                    "eval",
                    "--quiet",
                    "--raw",
                    "--inputs-from",
                    ".",
                    "claude-code#packages.aarch64-darwin.claude-code.drvPath"
                ],
                vec![
                    "build",
                    "--quiet",
                    "--no-link",
                    "--inputs-from",
                    ".",
                    "claude-code#claude-code"
                ],
            ]
        );
    }

    fn config(lock_writes: bool, enable: bool, policy: &str) -> Config {
        let mut cfg: Config = serde_json::from_value(serde_json::json!({
            "workspaces": [{
                "name": "pleme-io",
                "base_dir": "/tmp/pleme-io",
                "push_policy": policy,
                "watch": {
                    "enable": true,
                    "flake_input_watches": [{
                        "name": "claude-code",
                        "repo": "nix",
                        "input": "claude-code",
                        "upstream": "sadjow/claude-code-nix",
                        "lane": { "enable": enable, "build": ["claude-code#claude-code"] }
                    }]
                }
            }]
        }))
        .unwrap();
        cfg.daemon.lock_writes = lock_writes;
        cfg
    }

    #[test]
    fn only_the_lock_writer_runs_an_enabled_lane() {
        let count = |w, e, p| lanes_of(&config(w, e, p), None, Path::new("/c")).len();
        assert_eq!(count(true, true, "main"), 1);
        assert_eq!(count(false, true, "main"), 0);
        assert_eq!(count(true, false, "main"), 0);
        assert_eq!(count(true, true, "pr"), 0);
        let cfg = config(true, true, "main");
        assert!(lanes_of(&cfg, Some("other"), Path::new("/c")).is_empty());
        let lane = lanes_of(&cfg, None, Path::new("/c")).remove(0);
        assert_eq!(lane.dir, Path::new("/c/pleme-io/nix/claude-code"));
    }

    #[test]
    fn a_lane_is_due_once_per_interval() {
        let f = field();
        let t0 = Instant::now();
        let mut last = HashMap::new();
        assert!(due(&f.lane, &last, t0));
        last.insert(f.lane.name.clone(), t0);
        assert!(!due(&f.lane, &last, t0 + Duration::from_secs(599)));
        assert!(due(&f.lane, &last, t0 + Duration::from_secs(600)));
    }

    #[test]
    fn one_blocked_lane_blocks_the_beat_and_names_the_command() {
        let mut results = HashMap::new();
        results.insert("a".to_owned(), Ok(Settled::Current { rev: OLD.into() }));
        assert_eq!(verdict(&results).0, "ok");
        results.insert("b".to_owned(), Err("does not build".to_owned()));
        let (state, why) = verdict(&results);
        assert_eq!(state, "blocked");
        assert_eq!(why, "b: does not build → tend input-lane");
    }
}
