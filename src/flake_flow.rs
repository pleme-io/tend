use std::collections::{BTreeSet, HashMap};
use std::sync::mpsc;
use std::sync::{Condvar, Mutex};

use crate::config::{FlakeFlowConfig, FlakeGate};
use crate::flake::{lock_commit_message, ExecSummary, StepOutcome, UpdateStep};
use crate::pressure::{assess, Reading, Thresholds};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum WorkKind {
    Fetch,
    Build,
}

impl WorkKind {
    pub(crate) const fn key(self) -> &'static str {
        match self {
            Self::Fetch => "fetch",
            Self::Build => "build",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Parent {
    pub index: usize,
    pub repo: String,
    pub inputs: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PlannedStep {
    pub repo: String,
    pub inputs: Vec<String>,
    pub level: usize,
    pub parents: Vec<Parent>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct FlowPlan {
    pub steps: Vec<PlannedStep>,
}

impl FlowPlan {
    pub(crate) fn build(
        chain: Vec<UpdateStep>,
        deps: &HashMap<String, Vec<String>>,
        names: impl Fn(&str, &str) -> Vec<String>,
    ) -> Self {
        let repos: Vec<String> = chain.iter().map(|s| s.repo.clone()).collect();
        let edges: Vec<Vec<usize>> = chain
            .iter()
            .map(|s| {
                let mut ps: Vec<usize> = deps
                    .get(&s.repo)
                    .into_iter()
                    .flatten()
                    .filter_map(|d| repos.iter().position(|r| r == d))
                    .collect();
                ps.sort_unstable();
                ps.dedup();
                ps
            })
            .collect();
        let mut level = vec![0usize; chain.len()];
        for _ in 0..chain.len() {
            let mut moved = false;
            for (i, ps) in edges.iter().enumerate() {
                let want = ps.iter().map(|&p| level[p] + 1).max().unwrap_or(0);
                if want > level[i] && want <= chain.len() {
                    level[i] = want;
                    moved = true;
                }
            }
            if !moved {
                break;
            }
        }
        let mut order: Vec<usize> = (0..chain.len()).collect();
        order.sort_by(|&a, &b| level[a].cmp(&level[b]).then_with(|| repos[a].cmp(&repos[b])));
        let rank: HashMap<usize, usize> = order.iter().enumerate().map(|(r, &i)| (i, r)).collect();
        let steps = order
            .iter()
            .map(|&i| {
                let s = &chain[i];
                let mut parents: Vec<Parent> = edges[i]
                    .iter()
                    .map(|&p| {
                        let named = names(&s.repo, &repos[p]);
                        Parent {
                            index: rank[&p],
                            repo: repos[p].clone(),
                            inputs: s
                                .inputs
                                .iter()
                                .filter(|inp| named.contains(inp) || **inp == repos[p])
                                .cloned()
                                .collect(),
                        }
                    })
                    .collect();
                parents.sort_by_key(|p| p.index);
                PlannedStep {
                    repo: s.repo.clone(),
                    inputs: s.inputs.clone(),
                    level: level[i],
                    parents,
                }
            })
            .collect();
        Self { steps }
    }

    pub(crate) fn levels(&self) -> Vec<Vec<&PlannedStep>> {
        let mut out: Vec<Vec<&PlannedStep>> = Vec::new();
        for s in &self.steps {
            if out.len() <= s.level {
                out.resize_with(s.level + 1, Vec::new);
            }
            out[s.level].push(s);
        }
        out
    }

    fn children(&self) -> Vec<Vec<usize>> {
        let mut out = vec![Vec::new(); self.steps.len()];
        for (i, s) in self.steps.iter().enumerate() {
            for p in &s.parents {
                out[p.index].push(i);
            }
        }
        out
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Fetched {
    Ready,
    DryRun,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Published {
    Pushed,
    NoChange,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Fix {
    Rerun,
    Relock,
    Upstream,
}

#[derive(Debug)]
pub(crate) struct StepError {
    pub cause: String,
    pub fix: Fix,
}

impl StepError {
    pub(crate) fn rerun(e: &anyhow::Error) -> Self {
        Self {
            cause: first_line(&format!("{e:#}")),
            fix: Fix::Rerun,
        }
    }

    pub(crate) fn relock(e: &anyhow::Error) -> Self {
        Self {
            cause: first_line(&format!("{e:#}")),
            fix: Fix::Relock,
        }
    }
}

fn first_line(s: &str) -> String {
    s.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("failed")
        .to_owned()
}

pub(crate) trait StepRunner: Sync {
    fn fetch(&self, repo: &str, inputs: &[String]) -> Result<Fetched, StepError>;
    fn gate(&self, repo: &str, inputs: &[String]) -> Result<(), StepError>;
    fn publish(&self, repo: &str, inputs: &[String], message: &str) -> Result<Published, StepError>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Settled {
    Updated,
    NoChange,
    Skipped(String),
    Blocked { cause: String, fix: Fix },
}

impl Settled {
    const fn outcome(&self) -> StepOutcome {
        match self {
            Self::Updated => StepOutcome::Updated,
            Self::NoChange => StepOutcome::NoChange,
            Self::Skipped(_) => StepOutcome::Skipped,
            Self::Blocked { .. } => StepOutcome::Blocked,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Dropped {
    pub parent: String,
    pub inputs: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StepReport {
    pub repo: String,
    pub level: usize,
    pub ran: Vec<String>,
    pub dropped: Vec<Dropped>,
    pub message: Option<String>,
    pub settled: Settled,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct FlowReport {
    pub steps: Vec<StepReport>,
}

impl FlowReport {
    pub(crate) fn summary(&self) -> ExecSummary {
        let mut s = ExecSummary::default();
        for r in &self.steps {
            s.record(r.settled.outcome());
        }
        s
    }

    pub(crate) fn blocked(&self) -> impl Iterator<Item = &StepReport> {
        self.steps
            .iter()
            .filter(|r| matches!(r.settled, Settled::Blocked { .. }))
    }

    pub(crate) fn lines(&self) -> Vec<String> {
        self.steps
            .iter()
            .map(|r| {
                let mut line = String::new();
                line.push_str("L");
                line.push_str(&r.level.to_string());
                line.push(' ');
                line.push_str(&r.repo);
                line.push_str(": ");
                match &r.settled {
                    Settled::Updated => line.push_str("done (pushed)"),
                    Settled::NoChange => line.push_str("done (lock unchanged)"),
                    Settled::Skipped(why) => {
                        line.push_str("skipped (");
                        line.push_str(why);
                        line.push(')');
                    }
                    Settled::Blocked { cause, .. } => {
                        line.push_str("blocked (");
                        line.push_str(cause);
                        line.push(')');
                    }
                }
                if !r.dropped.is_empty() && !matches!(r.settled, Settled::Blocked { .. }) {
                    line.push_str("; ran for ");
                    line.push_str(&r.ran.join(" "));
                    line.push_str(" without ");
                    let names: Vec<String> = r
                        .dropped
                        .iter()
                        .map(|d| [d.inputs.join(" "), " (".into(), d.parent.clone(), " blocked)".into()].concat())
                        .collect();
                    line.push_str(&names.join(", "));
                }
                line
            })
            .collect()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Limits {
    pub fetch: u32,
    pub build: u32,
}

impl Limits {
    pub(crate) const SERIAL: Self = Self { fetch: 1, build: 1 };

    pub(crate) fn declared(cfg: &FlakeFlowConfig) -> anyhow::Result<Self> {
        for (kind, n) in [
            (WorkKind::Fetch, cfg.fetch.max_concurrency),
            (WorkKind::Build, cfg.build.max_concurrency),
        ] {
            if n == 0 {
                anyhow::bail!(
                    "flake_flow.{}.max_concurrency: 0 is below 1; a kind that may never run would stall every plan",
                    kind.key()
                );
            }
        }
        Ok(Self {
            fetch: cfg.fetch.max_concurrency,
            build: cfg.build.max_concurrency,
        })
    }

    pub(crate) fn under(self, reading: Option<Reading>, t: Thresholds) -> (Self, Vec<String>) {
        let Some(reading) = reading else {
            return (self, Vec::new());
        };
        let mut why = Vec::new();
        let mut scaled = |kind: WorkKind, declared: u32| {
            let verdict = assess(reading, t, declared);
            let n = scale(declared, verdict.inflight(declared));
            if n != declared {
                why.push([kind.key(), ": ", &declared.to_string(), " -> ", &n.to_string(), " (", verdict.why(), ")"].concat());
            }
            n
        };
        let fetch = scaled(WorkKind::Fetch, self.fetch);
        let build = scaled(WorkKind::Build, self.build);
        (Self { fetch, build }, why)
    }

    const fn inflight(self) -> u32 {
        if self.fetch > self.build {
            self.fetch
        } else {
            self.build
        }
    }
}

pub(crate) fn limits_for(
    flow: &FlakeFlowConfig,
    base_dir: &std::path::Path,
    quiet: bool,
) -> anyhow::Result<Limits> {
    let declared = Limits::declared(flow)?;
    if !flow.pressure_scaling {
        return Ok(declared);
    }
    let reader = crate::pressure::SystemPressureReader {
        path: base_dir.to_path_buf(),
    };
    let reading = crate::pressure::PressureReader::read(&reader).ok();
    let (limits, why) = declared.under(reading, Thresholds::default());
    if !quiet {
        for w in &why {
            println!("  pressure: {w}");
        }
    }
    Ok(limits)
}

pub(crate) fn scale(declared: u32, afforded: Option<u32>) -> u32 {
    afforded.map_or(1, |n| n.min(declared)).max(1)
}

struct Slots {
    free: Mutex<u32>,
    cv: Condvar,
}

struct Permit<'a>(&'a Slots);

impl Slots {
    fn new(n: u32) -> Self {
        Self {
            free: Mutex::new(n.max(1)),
            cv: Condvar::new(),
        }
    }

    fn take(&self) -> Permit<'_> {
        let mut free = self.free.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        while *free == 0 {
            free = self.cv.wait(free).unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        *free -= 1;
        Permit(self)
    }
}

impl Drop for Permit<'_> {
    fn drop(&mut self) {
        let mut free = self.0.free.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        *free += 1;
        self.0.cv.notify_one();
    }
}

pub(crate) trait Observer: Sync {
    fn started(&self, _index: usize, _step: &PlannedStep, _inputs: &[String], _dropped: &[Dropped]) {}
    fn settled(&self, _index: usize, _report: &StepReport) {}
}

pub(crate) struct Quiet;
impl Observer for Quiet {}

pub(crate) struct Printer {
    pub total: usize,
}

impl Observer for Printer {
    fn started(&self, index: usize, step: &PlannedStep, inputs: &[String], dropped: &[Dropped]) {
        crate::display::print_flake_step_start(index + 1, self.total, &step.repo, inputs);
        for d in dropped {
            crate::display::print_flake_step_partial(&step.repo, &d.inputs, &d.parent);
        }
    }

    fn settled(&self, _index: usize, r: &StepReport) {
        match &r.settled {
            Settled::Updated => crate::display::print_flake_step_done(&r.repo),
            Settled::NoChange => crate::display::print_flake_step_no_changes(&r.repo),
            Settled::Skipped(_) => crate::display::print_flake_step_dry_run(),
            Settled::Blocked { cause, .. } => crate::display::print_flake_step_blocked(&r.repo, cause),
        }
    }
}

fn admit(step: &PlannedStep, done: &[Option<StepReport>]) -> (Vec<String>, Vec<Dropped>, Option<String>) {
    let mut dropped = Vec::new();
    let mut causes = Vec::new();
    for p in &step.parents {
        if let Some(StepReport {
            settled: Settled::Blocked { cause, .. },
            ..
        }) = &done[p.index]
        {
            dropped.push(Dropped {
                parent: p.repo.clone(),
                inputs: p.inputs.clone(),
            });
            causes.push([p.repo.as_str(), " blocked: ", cause].concat());
        }
    }
    let ran: Vec<String> = step
        .inputs
        .iter()
        .filter(|i| !dropped.iter().any(|d| d.inputs.contains(i)))
        .cloned()
        .collect();
    let refusal = ran
        .is_empty()
        .then(|| ["every input it locks comes from a blocked step (", &causes.join("; "), ")"].concat());
    (ran, dropped, refusal)
}

fn run_step(
    step: &PlannedStep,
    ran: Vec<String>,
    dropped: Vec<Dropped>,
    runner: &dyn StepRunner,
    fetch: &Slots,
    build: &Slots,
    gate: Option<FlakeGate>,
) -> StepReport {
    let report = |message: Option<String>, settled: Settled| StepReport {
        repo: step.repo.clone(),
        level: step.level,
        ran: ran.clone(),
        dropped: dropped.clone(),
        message,
        settled,
    };
    let blocked = |e: StepError| Settled::Blocked {
        cause: e.cause,
        fix: e.fix,
    };
    let fetched = {
        let _p = fetch.take();
        runner.fetch(&step.repo, &ran)
    };
    match fetched {
        Err(e) => return report(None, blocked(e)),
        Ok(Fetched::DryRun) => return report(None, Settled::Skipped("dry-run".into())),
        Ok(Fetched::Ready) => {}
    }
    let gated = {
        let _p = build.take();
        runner.gate(&step.repo, &ran)
    };
    if let Err(e) = gated {
        return report(None, blocked(e));
    }
    let message = lock_commit_message(&ran, gate);
    let published = {
        let _p = fetch.take();
        runner.publish(&step.repo, &ran, &message)
    };
    match published {
        Ok(Published::Pushed) => report(Some(message), Settled::Updated),
        Ok(Published::NoChange) => report(None, Settled::NoChange),
        Err(e) => report(Some(message), blocked(e)),
    }
}

pub(crate) fn run(
    plan: &FlowPlan,
    runner: &dyn StepRunner,
    limits: Limits,
    gate: Option<FlakeGate>,
    observer: &dyn Observer,
) -> FlowReport {
    let n = plan.steps.len();
    let children = plan.children();
    let mut waiting: Vec<usize> = plan.steps.iter().map(|s| s.parents.len()).collect();
    let mut done: Vec<Option<StepReport>> = vec![None; n];
    let mut ready: BTreeSet<usize> = (0..n).filter(|&i| waiting[i] == 0).collect();
    let fetch = Slots::new(limits.fetch);
    let build = Slots::new(limits.build);
    let cap = limits.inflight().max(1) as usize;
    let (tx, rx) = mpsc::channel::<(usize, StepReport)>();
    std::thread::scope(|scope| {
        let mut inflight = 0usize;
        loop {
            while inflight < cap {
                let Some(i) = ready.pop_first() else { break };
                let step = &plan.steps[i];
                let (ran, dropped, refusal) = admit(step, &done);
                if let Some(cause) = refusal {
                    let r = StepReport {
                        repo: step.repo.clone(),
                        level: step.level,
                        ran: Vec::new(),
                        dropped,
                        message: None,
                        settled: Settled::Blocked {
                            cause,
                            fix: Fix::Upstream,
                        },
                    };
                    observer.settled(i, &r);
                    for &c in &children[i] {
                        waiting[c] -= 1;
                        if waiting[c] == 0 {
                            ready.insert(c);
                        }
                    }
                    done[i] = Some(r);
                    continue;
                }
                observer.started(i, step, &ran, &dropped);
                let tx = tx.clone();
                let (fetch, build) = (&fetch, &build);
                scope.spawn(move || {
                    let r = run_step(step, ran, dropped, runner, fetch, build, gate);
                    let _ = tx.send((i, r));
                });
                inflight += 1;
            }
            if inflight == 0 {
                break;
            }
            let Ok((i, r)) = rx.recv() else { break };
            inflight -= 1;
            observer.settled(i, &r);
            for &c in &children[i] {
                waiting[c] -= 1;
                if waiting[c] == 0 {
                    ready.insert(c);
                }
            }
            done[i] = Some(r);
        }
    });
    FlowReport {
        steps: done.into_iter().flatten().collect(),
    }
}

pub(crate) fn refuse_all(plan: &FlowPlan, why: &str) -> FlowReport {
    FlowReport {
        steps: plan
            .steps
            .iter()
            .map(|s| StepReport {
                repo: s.repo.clone(),
                level: s.level,
                ran: Vec::new(),
                dropped: Vec::new(),
                message: None,
                settled: Settled::Blocked {
                    cause: why.to_owned(),
                    fix: Fix::Rerun,
                },
            })
            .collect(),
    }
}

pub(crate) fn default_beat_path() -> std::path::PathBuf {
    crate::cache::tend_cache_root()
        .join("daemon")
        .join("flake-update-beat.json")
}

pub(crate) fn beat_path(flow: &FlakeFlowConfig) -> std::path::PathBuf {
    flow.beat_path.clone().unwrap_or_else(default_beat_path)
}

pub(crate) fn rerun_command(workspace: &str, changed: Option<&str>) -> String {
    match changed {
        Some(repo) => ["tend flake-update --changed ", repo, " --workspace ", workspace].concat(),
        None => ["tend flake-update --all --workspace ", workspace].concat(),
    }
}

pub(crate) struct Run<'a> {
    pub rerun: String,
    pub report: &'a FlowReport,
}

fn clip(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        return s.to_owned();
    }
    let mut out: String = s.chars().take(n.saturating_sub(1)).collect();
    out.push('…');
    out
}

pub(crate) fn verdict(runs: &[Run<'_>]) -> (&'static str, String) {
    let mut named = Vec::new();
    let (mut steps, mut blocked, mut held) = (0usize, 0usize, 0usize);
    for run in runs {
        steps += run.report.steps.len();
        for r in run.report.blocked() {
            blocked += 1;
            let Settled::Blocked { cause, fix } = &r.settled else {
                continue;
            };
            let cause = clip(cause, 120);
            match fix {
                Fix::Upstream => held += 1,
                Fix::Relock => named.push([&r.repo, ": ", &cause, " → tend relock ", &r.repo].concat()),
                Fix::Rerun => named.push([&r.repo, ": ", &cause, " → ", &run.rerun].concat()),
            }
        }
    }
    if blocked == 0 {
        return ("ok", [&steps.to_string(), " step(s) done or skipped"].concat());
    }
    let mut why = [&blocked.to_string(), " blocked: "].concat();
    why.push_str(&named.join("; "));
    if held > 0 {
        why.push_str("; ");
        why.push_str(&held.to_string());
        why.push_str(" held behind it");
    }
    ("blocked", why)
}

pub(crate) fn beat_runs(
    path: &std::path::Path,
    runs: &[(String, FlowReport)],
    changed: Option<&str>,
    failed: Option<&anyhow::Error>,
) {
    if let Some(e) = failed {
        let why = [
            "run failed before every step settled: ",
            &clip(&first_line(&format!("{e:#}")), 120),
            " → rerun tend flake-update",
        ]
        .concat();
        if let Err(e) = crate::heartbeat::beat(path, "blocked", &why, std::time::SystemTime::now()) {
            eprintln!("flake-update: beat unwritten at {}: {e:#}", path.display());
        }
        return;
    }
    let owned: Vec<Run<'_>> = runs
        .iter()
        .map(|(ws, report)| Run {
            rerun: rerun_command(ws, changed),
            report,
        })
        .collect();
    write_beat(path, &owned);
}

pub(crate) fn write_beat(path: &std::path::Path, runs: &[Run<'_>]) {
    let (state, why) = verdict(runs);
    if let Err(e) = crate::heartbeat::beat(path, state, &why, std::time::SystemTime::now()) {
        eprintln!("flake-update: beat unwritten at {}: {e:#}", path.display());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn step(repo: &str, inputs: &[&str]) -> UpdateStep {
        UpdateStep {
            repo: repo.into(),
            inputs: inputs.iter().map(|s| (*s).to_owned()).collect(),
        }
    }

    fn deps() -> HashMap<String, Vec<String>> {
        let mut d: HashMap<String, Vec<String>> = HashMap::new();
        for (r, ds) in [
            ("helmworks", vec!["pangea-operator"]),
            ("bidama-shiryou", vec!["pangea-operator"]),
            ("mathscape-history", vec!["helmworks"]),
            ("caligo", vec!["helmworks"]),
            ("lilitu", vec!["helmworks"]),
            ("helmworks-pleme", vec!["helmworks"]),
            ("helmworks-vector", vec!["helmworks"]),
            ("helmworks-akeyless", vec!["helmworks"]),
            ("mathscape", vec!["helmworks"]),
            (
                "nix",
                vec!["caligo", "helmworks", "helmworks-pleme", "mathscape", "pangea-operator"],
            ),
        ] {
            d.insert(r.into(), ds.into_iter().map(str::to_owned).collect());
        }
        d
    }

    fn names(repo: &str, dep: &str) -> Vec<String> {
        match (repo, dep) {
            ("nix", "helmworks") => vec!["helmworks-src".into()],
            ("nix", "helmworks-pleme") => vec!["helmworks-pleme-src".into()],
            ("nix", "pangea-operator") => vec!["pangea-operator".into(), "pangea-operator-src".into()],
            (_, d) => vec![d.to_owned()],
        }
    }

    fn chain() -> Vec<UpdateStep> {
        vec![
            step("helmworks", &["pangea-operator"]),
            step("bidama-shiryou", &["pangea-operator"]),
            step("mathscape-history", &["helmworks"]),
            step("caligo", &["helmworks"]),
            step("lilitu", &["helmworks"]),
            step("helmworks-pleme", &["helmworks"]),
            step("helmworks-vector", &["helmworks"]),
            step("helmworks-akeyless", &["helmworks"]),
            step("mathscape", &["helmworks"]),
            step(
                "nix",
                &["caligo", "helmworks-src", "helmworks-pleme-src", "mathscape", "pangea-operator", "pangea-operator-src"],
            ),
        ]
    }

    #[derive(Default)]
    struct Fake {
        fail_fetch: HashSet<String>,
        events: Mutex<Vec<(usize, String, &'static str)>>,
        seq: AtomicUsize,
        messages: Mutex<Vec<(String, String)>>,
        live: AtomicUsize,
        peak: AtomicUsize,
    }

    impl Fake {
        fn failing(repos: &[&str]) -> Self {
            Self {
                fail_fetch: repos.iter().map(|s| (*s).to_owned()).collect(),
                ..Self::default()
            }
        }

        fn note(&self, repo: &str, what: &'static str) {
            let n = self.seq.fetch_add(1, Ordering::SeqCst);
            self.events.lock().unwrap().push((n, repo.to_owned(), what));
        }

        fn nap(repo: &str) {
            let ms = 2 + (repo.bytes().map(u64::from).sum::<u64>() % 7) * 3;
            std::thread::sleep(std::time::Duration::from_millis(ms));
        }

        fn first(&self, repo: &str, what: &str) -> Option<usize> {
            self.events
                .lock()
                .unwrap()
                .iter()
                .find(|(_, r, w)| r == repo && *w == what)
                .map(|(n, _, _)| *n)
        }
    }

    impl StepRunner for Fake {
        fn fetch(&self, repo: &str, _inputs: &[String]) -> Result<Fetched, StepError> {
            self.note(repo, "start");
            let now = self.live.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak.fetch_max(now, Ordering::SeqCst);
            Self::nap(repo);
            self.live.fetch_sub(1, Ordering::SeqCst);
            if self.fail_fetch.contains(repo) {
                self.note(repo, "settle");
                return Err(StepError::rerun(&anyhow::anyhow!(
                    "running nix flake update in {repo}: nix flake update exceeded its 1800s deadline and was killed"
                )));
            }
            Ok(Fetched::Ready)
        }

        fn gate(&self, repo: &str, _inputs: &[String]) -> Result<(), StepError> {
            Self::nap(repo);
            Ok(())
        }

        fn publish(&self, repo: &str, _inputs: &[String], message: &str) -> Result<Published, StepError> {
            self.messages.lock().unwrap().push((repo.to_owned(), message.to_owned()));
            self.note(repo, "settle");
            Ok(Published::Pushed)
        }
    }

    fn plan() -> FlowPlan {
        FlowPlan::build(chain(), &deps(), names)
    }

    fn wide() -> Limits {
        Limits { fetch: 4, build: 2 }
    }

    #[test]
    fn a_failing_middle_step_does_not_stop_an_independent_leaf() {
        let fake = Fake::failing(&["mathscape-history"]);
        let report = run(&plan(), &fake, Limits::SERIAL, Some(FlakeGate::Eval), &Quiet);
        let by: HashMap<&str, &StepReport> = report.steps.iter().map(|r| (r.repo.as_str(), r)).collect();
        assert_eq!(report.steps.len(), 10, "every planned step settles: {:?}", report.lines());
        assert!(matches!(by["mathscape-history"].settled, Settled::Blocked { .. }));
        assert_eq!(by["nix"].settled, Settled::Updated);
        assert_eq!(by["mathscape"].settled, Settled::Updated);
        assert_eq!(report.summary().blocked, 1);
        assert!(report.summary().had_blocked());
    }

    #[test]
    fn a_blocked_parent_blocks_only_its_descendants_and_names_the_cause() {
        let fake = Fake::failing(&["helmworks"]);
        let report = run(&plan(), &fake, wide(), Some(FlakeGate::Eval), &Quiet);
        let by: HashMap<&str, &StepReport> = report.steps.iter().map(|r| (r.repo.as_str(), r)).collect();
        for child in ["caligo", "lilitu", "mathscape", "mathscape-history", "helmworks-pleme"] {
            match &by[child].settled {
                Settled::Blocked { cause, .. } => {
                    assert!(cause.contains("helmworks blocked"), "{child}: {cause}");
                    assert!(cause.contains("1800s deadline"), "{child}: {cause}");
                }
                other => panic!("{child} must be blocked, got {other:?}"),
            }
        }
        assert_eq!(by["bidama-shiryou"].settled, Settled::Updated);
        assert_eq!(by["nix"].settled, Settled::Updated);
        assert_eq!(by["nix"].ran, vec!["pangea-operator".to_owned(), "pangea-operator-src".to_owned()]);
        assert_eq!(
            by["nix"].message.as_deref(),
            Some("flake.lock: nix flake update pangea-operator pangea-operator-src (built: nix flake check --no-build)")
        );
    }

    #[test]
    fn a_child_never_starts_before_its_parent_settles() {
        for limits in [Limits::SERIAL, wide(), Limits { fetch: 16, build: 16 }] {
            let fake = Fake::default();
            let p = plan();
            run(&p, &fake, limits, Some(FlakeGate::Eval), &Quiet);
            for s in &p.steps {
                let start = fake.first(&s.repo, "start").expect("ran");
                for parent in &s.parents {
                    let settle = fake.first(&parent.repo, "settle").expect("settled");
                    assert!(settle < start, "{} started before {} settled ({limits:?})", s.repo, parent.repo);
                }
            }
        }
    }

    #[test]
    fn independent_steps_run_concurrently_up_to_the_fetch_limit() {
        let fake = Fake::default();
        run(&plan(), &fake, wide(), Some(FlakeGate::Eval), &Quiet);
        let peak = fake.peak.load(Ordering::SeqCst);
        assert!(peak > 1 && peak <= 4, "peak fetch concurrency {peak}");
        let serial = Fake::default();
        run(&plan(), &serial, Limits::SERIAL, Some(FlakeGate::Eval), &Quiet);
        assert_eq!(serial.peak.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn concurrency_and_input_order_never_change_the_plan_or_the_commits() {
        let mut reversed = chain();
        reversed.reverse();
        let a = FlowPlan::build(chain(), &deps(), names);
        let b = FlowPlan::build(reversed, &deps(), names);
        assert_eq!(a, b, "the plan depends on the order the graph was walked");
        let levels: Vec<Vec<&str>> = a.levels().iter().map(|l| l.iter().map(|s| s.repo.as_str()).collect()).collect();
        assert_eq!(
            levels,
            vec![
                vec!["bidama-shiryou", "helmworks"],
                vec!["caligo", "helmworks-akeyless", "helmworks-pleme", "helmworks-vector", "lilitu", "mathscape", "mathscape-history"],
                vec!["nix"],
            ]
        );
        for failing in [vec![], vec!["mathscape-history"], vec!["helmworks"]] {
            let one = Fake::failing(&failing);
            let many = Fake::failing(&failing);
            let r1 = run(&a, &one, Limits::SERIAL, Some(FlakeGate::Eval), &Quiet);
            let rn = run(&b, &many, Limits { fetch: 8, build: 8 }, Some(FlakeGate::Eval), &Quiet);
            assert_eq!(r1, rn);
            assert_eq!(r1.lines(), rn.lines());
            let mut m1 = one.messages.into_inner().unwrap();
            let mut mn = many.messages.into_inner().unwrap();
            m1.sort();
            mn.sort();
            assert_eq!(m1, mn);
        }
    }

    fn reading(load_per_cpu: f64, disk_free_gib: f64) -> Reading {
        Reading {
            disk_free_gib,
            disk_total_gib: 1000.0,
            load_per_cpu: Some(load_per_cpu),
            fd_ratio: Some(0.1),
        }
    }

    #[test]
    fn pressure_scales_each_kind_down_and_never_to_zero() {
        let declared = Limits { fetch: 8, build: 4 };
        let (calm, why) = declared.under(Some(reading(0.1, 900.0)), Thresholds::default());
        assert_eq!(calm, declared);
        assert!(why.is_empty());
        let (busy, why) = declared.under(Some(reading(50.0, 900.0)), Thresholds::default());
        assert_eq!(busy, Limits { fetch: 2, build: 1 });
        assert_eq!(why.len(), 2, "{why:?}");
        let (full, _) = declared.under(Some(reading(0.1, 1.0)), Thresholds::default());
        assert_eq!(full, Limits::SERIAL, "a halt verdict clamps to one, never zero");
        let (blind, _) = declared.under(None, Thresholds::default());
        assert_eq!(blind, declared);
        assert_eq!(scale(8, Some(4)), 4);
        assert_eq!(scale(8, Some(0)), 1);
        assert_eq!(scale(8, None), 1);
        assert_eq!(scale(2, Some(16)), 2);
    }

    #[test]
    fn a_zero_kind_budget_is_refused_naming_its_key() {
        let mut cfg = FlakeFlowConfig::default();
        cfg.build.max_concurrency = 0;
        let err = Limits::declared(&cfg).unwrap_err().to_string();
        assert!(err.contains("flake_flow.build.max_concurrency"), "{err}");
    }

    fn beat_of(path: &std::path::Path) -> crate::heartbeat::Heartbeat {
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    #[test]
    fn a_run_with_a_blocked_step_beats_blocked_and_names_it_with_its_fix() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("daemon").join("flake-update-beat.json");
        let fake = Fake::failing(&["mathscape-history"]);
        let report = run(&plan(), &fake, wide(), Some(FlakeGate::Eval), &Quiet);
        write_beat(
            &path,
            &[Run {
                rerun: rerun_command("pleme-io", Some("pangea-operator")),
                report: &report,
            }],
        );
        let beat = beat_of(&path);
        assert_eq!(beat.state, "blocked");
        assert_eq!(beat.pid, std::process::id());
        assert!(beat.why.starts_with("1 blocked: mathscape-history: "), "{}", beat.why);
        assert!(beat.why.contains("1800s deadline"), "{}", beat.why);
        assert!(
            beat.why
                .ends_with("→ tend flake-update --changed pangea-operator --workspace pleme-io"),
            "{}",
            beat.why
        );
        assert!(!beat.why.contains('\n'));
    }

    #[test]
    fn a_held_descendant_is_counted_and_a_local_commit_names_relock() {
        let fake = Fake::failing(&["helmworks"]);
        let report = run(&plan(), &fake, wide(), Some(FlakeGate::Eval), &Quiet);
        let (state, why) = verdict(&[Run {
            rerun: rerun_command("pleme-io", None),
            report: &report,
        }]);
        assert_eq!(state, "blocked");
        assert!(why.starts_with("8 blocked: helmworks: "), "{why}");
        assert!(why.contains("→ tend flake-update --all --workspace pleme-io"), "{why}");
        assert!(why.ends_with("; 7 held behind it"), "{why}");
        assert!(why.chars().count() < 300, "{} chars: {why}", why.chars().count());
        let mut relock = report.clone();
        relock.steps[0].settled = Settled::Blocked {
            cause: "push failed (commit is local, next run retries): rejected".into(),
            fix: Fix::Relock,
        };
        let (_, why) = verdict(&[Run {
            rerun: rerun_command("pleme-io", None),
            report: &relock,
        }]);
        assert!(why.contains("→ tend relock bidama-shiryou"), "{why}");
    }

    #[test]
    fn a_clean_run_beats_ok() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("beat.json");
        let fake = Fake::default();
        let report = run(&plan(), &fake, wide(), Some(FlakeGate::Eval), &Quiet);
        write_beat(
            &path,
            &[Run {
                rerun: rerun_command("pleme-io", Some("pangea-operator")),
                report: &report,
            }],
        );
        let beat = beat_of(&path);
        assert_eq!(beat.state, "ok");
        assert_eq!(beat.why, "10 step(s) done or skipped");
    }

    #[test]
    fn the_beat_path_is_a_typed_override_with_the_cache_default() {
        let mut cfg = FlakeFlowConfig::default();
        assert!(beat_path(&cfg).ends_with("daemon/flake-update-beat.json"));
        cfg.beat_path = Some("/elsewhere/beat.json".into());
        assert_eq!(beat_path(&cfg), std::path::PathBuf::from("/elsewhere/beat.json"));
    }
}
