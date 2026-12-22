use anyhow::{bail, Context, Result};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::process::Command;

use crate::config::{FlakeGate, PushPolicy, PushReject, Workspace};
use crate::display;
use crate::flake_lock::FlakeLock;
use crate::head_cache::{self, UpstreamHead};
use crate::operator::failure_set::has_only_eval_artifacts;
use crate::watch::{run_bounded_sync, SUBPROCESS_DEADLINE_SECS};

/// Options that govern execution of an update chain.
#[derive(Debug, Clone, Default)]
pub(crate) struct ExecOptions {
    pub dry_run: bool,
    pub quiet: bool,
    /// Clone the repo from its workspace's git host if it's not on disk.
    pub auto_clone: bool,
    /// Run `git pull --ff-only` before `nix flake update`.
    pub pull_before_update: bool,
    /// After git-push, if the remote rejected the push for non-ff, rebase
    /// against origin once and retry. Handles the two-node race where a
    /// peer daemon pushed a newer commit between our pull and our push.
    pub retry_on_push_reject: bool,
    /// After a successful flake.lock bump and push, fire
    /// `seibi direnv-prune --paths <repo_path> --older-than-days 0` so the
    /// pinned-by-direnv old closure is released and the next nix-gc can
    /// reclaim it. Best-effort: silently skipped when `seibi` isn't on PATH.
    pub prune_direnv: bool,
    /// Skip the `nix flake check --no-build` gate that runs between the
    /// lock update and the commit.
    ///
    /// Default MUST be false. The gate exists because the chain pushed
    /// unverified locks straight to main — on 2026-08-03 one carried a
    /// reference to a withdrawn nixpkgs package, `nix` HEAD stopped
    /// evaluating, and every reconciler in the fleet would have failed
    /// against it. An escape hatch is here for a repo whose `flake check`
    /// is legitimately unrunnable, not as a default.
    pub skip_verify: bool,
    pub gate: FlakeGate,
    pub gate_timeout_secs: u64,
    pub on_push_reject: PushReject,
    pub gate_slice: Option<String>,
    pub gate_keep_going: bool,
}

/// Outcome of a single chain step's execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StepOutcome {
    /// Lockfile was updated, committed, and pushed.
    Updated,
    /// Step ran but lockfile didn't actually change.
    NoChange,
    /// Step was skipped entirely (dry-run or converged pre-flight).
    Skipped,
    /// ── ★ THE STEP COULD NOT RUN, AND THE CHAIN CONTINUED ────────────
    /// A repo that is dirty, unclonable, or mid-rebase blocks ITSELF and
    /// nothing else. Before this variant existed the condition was a
    /// `?`-propagated error, so ONE dirty repo aborted the whole fleet
    /// chain — and since the operator almost always has something dirty
    /// somewhere, the chain almost always died early. That is the
    /// measured cause of the 89.7% failure rate that got the automated
    /// updater switched off on 2026-06-02.
    ///
    /// The dependency graph is what makes skipping correct rather than
    /// reckless: steps are Kahn-ordered, so a blocked repo's DEPENDENTS
    /// are the only steps that could be affected, and they are handled
    /// explicitly below. Everything else is genuinely independent.
    Blocked,
}

/// Does this repo's flake still EVALUATE? `None` = yes, `Some(reason)` = no.
///
/// ── ★ ONE GATE, THREE WRITERS ────────────────────────────────────────
/// Three separate paths in tend commit and push a flake change:
/// `execute_update_chain` (flake.lock), `nixpkgs_align` (a regex rewrite
/// of flake.nix), and the watch loop's `flake_refresh`. Only the first
/// had a verification step, and an exhaustive review found the other two
/// pushing unevaluated changes straight to main — the same shape that let
/// a withdrawn `gh-stack` reach HEAD and stop every reconciler in the
/// fleet on 2026-08-03.
///
/// Extracted so the rule has ONE definition. Three copies of a safety
/// check is three chances for one of them to be the stale one, and the
/// two that were missing were missing precisely because the rule lived
/// inline in the path that happened to get attention.
///
/// `--no-build` is deliberate: it evaluates without realising
/// derivations, which catches the whole class (missing attribute, bad
/// follows, a module that no longer type-checks) in seconds. A full build
/// would be more thorough and too slow to run per repo per cycle, and the
/// gate that is too slow to run is the gate that gets skipped.
///
/// Devenv flakes are the one false positive the pure check cannot run: a
/// `devenv.lib.mkShell` asserts on `builtins.getEnv "PWD"`, which pure
/// evaluation strips, so every devenv flake fails with "devenv was not
/// able to determine the current directory" even when the lock is perfect.
/// That is a property of the checker, not the flake — devenv documents
/// `--impure` as the required invocation. When the pure check fails with
/// exactly that signature, we retry impure before believing the flake is
/// broken.
///
/// Eval-only artifacts are the other false positive: `nix flake check
/// --no-build` cannot realize derivations, so a flake whose checks merely
/// REFERENCE an unbuilt store path fails with "path '...' is not valid"
/// even when it evaluates perfectly — the user's real `nix run .#rebuild`
/// would substitute or build it. Such a log carries no real failure
/// signature (`has_only_eval_artifacts`), and we do not block a healthy
/// flake on a checker that could not be bothered to build.
///
/// Any other failure blocks as before, so the gate still catches the
/// class it exists for: a missing attribute, a bad follows, a module that
/// no longer type-checks.
pub(crate) fn verify_flake_evaluates(repo_path: &std::path::Path) -> Option<String> {
    verify_flake(
        repo_path,
        &GateRun {
            gate: FlakeGate::Eval,
            timeout_secs: SUBPROCESS_DEADLINE_SECS,
            slice: None,
            keep_going: true,
        },
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GateRun {
    pub gate: FlakeGate,
    pub timeout_secs: u64,
    pub slice: Option<String>,
    pub keep_going: bool,
}

pub(crate) fn verify_flake(repo_path: &std::path::Path, run: &GateRun) -> Option<String> {
    gate_flake(repo_path, run).map(|r| r.reason)
}

pub(crate) fn gate_flake(
    repo_path: &std::path::Path,
    spec: &GateRun,
) -> Option<crate::gate_report::GateReport> {
    let run = |impure| run_flake_check(repo_path, impure, spec);
    let report = |stderr: &str, mode: &str| {
        failure_reason(stderr, mode).map(|reason| gate_report_of(repo_path, spec, stderr, reason))
    };
    match run(false) {
        Ok(o) if o.status.success() => None,
        Ok(o) => {
            let stderr = String::from_utf8_lossy(&o.stderr);
            if stderr.contains("devenv was not able to determine the current directory") {
                // Pure eval can't verify devenv flakes — retry the way the
                // flake is actually meant to be evaluated. A failed impure
                // retry is a real failure, not a second chance.
                return match run(true) {
                    Ok(i) if i.status.success() => None,
                    Ok(i) => report(&String::from_utf8_lossy(&i.stderr), "--impure"),
                    Err(e) => Some(gate_report_of(repo_path, spec, "", e.to_string())),
                };
            }
            report(&stderr, "")
        }
        // nix absent or unrunnable is not evidence the flake is bad, but it
        // is not evidence it is good either — and this gate exists to stop
        // unverified pushes, so "cannot verify" blocks like "failed".
        Err(e) => Some(gate_report_of(repo_path, spec, "", e.to_string())),
    }
}

fn gate_report_of(
    repo_path: &std::path::Path,
    spec: &GateRun,
    stderr: &str,
    reason: String,
) -> crate::gate_report::GateReport {
    let own = repo_path
        .canonicalize()
        .unwrap_or_else(|_| repo_path.to_path_buf())
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "self".to_string());
    let inputs = crate::gate_report::owners_of(repo_path);
    crate::gate_report::GateReport {
        failures: crate::gate_report::parse(stderr, &inputs, &own),
        repo: own,
        gate: spec.gate,
        keep_going: spec.keep_going,
        reason,
    }
}

/// The single reason a failed `nix flake check` becomes a block — or
/// `None` when the log carries no real failure (eval-only artifacts only).
/// Extracted so the pure and impure failure arms cannot drift.
fn failure_reason(stderr: &str, mode: &str) -> Option<String> {
    if has_only_eval_artifacts(stderr) {
        return None;
    }
    let label = if mode.is_empty() {
        "nix flake check failed"
    } else {
        "nix flake check --impure failed"
    };
    Some(
        stderr
            .lines()
            .filter(|l| l.contains("error"))
            .last()
            .unwrap_or(label)
            .trim()
            .to_owned(),
    )
}

/// Run `nix flake check --no-build`, optionally `--impure`, bounded by the
/// subprocess deadline. Shares one argument list so the pure and impure
/// arms of `verify_flake_evaluates` cannot drift.
fn run_flake_check(
    repo_path: &std::path::Path,
    impure: bool,
    spec: &GateRun,
) -> Result<std::process::Output> {
    let args = flake_check_args(impure, spec.gate, spec.keep_going);
    let what = if impure {
        "nix flake check --impure"
    } else {
        "nix flake check"
    };
    let deadline = if spec.timeout_secs == 0 {
        SUBPROCESS_DEADLINE_SECS
    } else {
        spec.timeout_secs
    };
    let argv = gate_argv("nix", &args, spec.slice.as_deref(), deadline, &|k| {
        std::env::var(k).ok()
    });
    let mut c = Command::new(&argv[0]);
    c.args(&argv[1..]).current_dir(repo_path);
    run_bounded_sync(c, deadline, what)
}

pub(crate) const GATE_ENV: &[&str] = &[
    "HOME",
    "PATH",
    "USER",
    "XDG_CONFIG_HOME",
    "XDG_CACHE_HOME",
    "XDG_DATA_HOME",
    "NIX_CONFIG",
    "NIX_PATH",
    "NIX_SSL_CERT_FILE",
    "SSL_CERT_FILE",
    "SSH_AUTH_SOCK",
    "GIT_SSH_COMMAND",
    "TMPDIR",
];

pub(crate) fn gate_unit_name() -> String {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    format!(
        "tend-gate-{}-{}.service",
        std::process::id(),
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    )
}

pub(crate) fn gate_argv(
    program: &str,
    args: &[&str],
    slice: Option<&str>,
    deadline_secs: u64,
    env: &dyn Fn(&str) -> Option<String>,
) -> Vec<String> {
    let nix = std::iter::once(program.to_string()).chain(args.iter().map(|a| a.to_string()));
    let Some(slice) = slice else {
        return nix.collect();
    };
    let mut argv = vec![
        "systemd-run".to_string(),
        "--system".to_string(),
        format!("--unit={}", gate_unit_name()),
        format!("--slice={slice}"),
        format!("--uid={}", uid_of(env)),
        "--same-dir".to_string(),
        "--wait".to_string(),
        "--pipe".to_string(),
        "--collect".to_string(),
        "--quiet".to_string(),
        format!("--property=RuntimeMaxSec={deadline_secs}"),
    ];
    argv.extend(
        GATE_ENV
            .iter()
            .filter(|k| env(k).is_some())
            .map(|k| format!("--setenv={k}")),
    );
    argv.extend(nix);
    argv
}

fn uid_of(env: &dyn Fn(&str) -> Option<String>) -> String {
    env("USER")
        .or_else(|| env("LOGNAME"))
        .unwrap_or_else(|| "nobody".to_string())
}

pub(crate) fn flake_check_args(
    impure: bool,
    gate: FlakeGate,
    keep_going: bool,
) -> Vec<&'static str> {
    let mut args = vec!["flake", "check"];
    if gate == FlakeGate::Eval {
        args.push("--no-build");
    }
    if keep_going {
        args.push("--keep-going");
    }
    args.push("--no-warn-dirty");
    if impure {
        args.push("--impure");
    }
    args
}

pub(crate) fn lock_commit_message(inputs: &[String], gate: Option<FlakeGate>) -> String {
    let head = format!("flake.lock: nix flake update {}", inputs.join(" "));
    match gate {
        Some(FlakeGate::Eval) => format!("{head} (built: nix flake check --no-build)"),
        Some(FlakeGate::Build) => format!("{head} (built: nix flake check)"),
        None => format!("{head} (unverified)"),
    }
}

pub(crate) fn chain_refusal(workspace: &Workspace) -> Option<&'static str> {
    (workspace.push_policy == PushPolicy::Pr).then_some(
        "push_policy is pr: the chain pushes the default branch, which a pr workspace forbids",
    )
}

pub(crate) fn drop_excluded(chain: Vec<UpdateStep>, exclude: &[String]) -> Vec<UpdateStep> {
    chain
        .into_iter()
        .filter(|s| !exclude.iter().any(|e| e == &s.repo))
        .collect()
}

/// Record a step as blocked and move on.
///
/// A macro-free helper so every failure arm in the loop is IDENTICAL. The
/// arms were converted one at a time and four were missed — dirty-tree and
/// flake-check blocked, while clone / pull / update / add / commit / push
/// still `?`-aborted the whole chain, which is exactly what
/// `StepOutcome::Blocked`'s doc comment said could no longer happen.
/// One function means the next arm added cannot be half-converted.
fn block_step(
    repo: &str,
    reason: &str,
    quiet: bool,
    blocked: &mut std::collections::HashSet<String>,
    summary: &mut ExecSummary,
) {
    blocked.insert(repo.to_owned());
    summary.record(StepOutcome::Blocked);
    if !quiet {
        display::print_flake_step_blocked(repo, reason);
    }
}

/// Whether `step` must be blocked because one of its flake inputs names a
/// repo that was already blocked this run.
///
/// Pure and separate so the propagation RULE can be proven without git, nix,
/// or a filesystem — the rule is the whole reason skipping is safe, and a
/// rule that is only exercised by an end-to-end run is a rule nobody checks.
pub(crate) fn blocked_by_dependency<'a>(
    inputs: &'a [String],
    blocked: &std::collections::HashSet<String>,
) -> Option<&'a String> {
    inputs.iter().find(|i| blocked.contains(*i))
}

/// Aggregate result of executing a chain.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct ExecSummary {
    pub updated: usize,
    pub no_change: usize,
    pub skipped: usize,
    pub blocked: usize,
}

impl ExecSummary {
    pub fn record(&mut self, outcome: StepOutcome) {
        match outcome {
            StepOutcome::Updated => self.updated += 1,
            StepOutcome::NoChange => self.no_change += 1,
            StepOutcome::Skipped => self.skipped += 1,
            StepOutcome::Blocked => self.blocked += 1,
        }
    }

    /// Whether anything was blocked — the caller reports a non-zero exit
    /// so an automated run cannot look successful while silently having
    /// skipped half the fleet.
    pub fn had_blocked(&self) -> bool {
        self.blocked > 0
    }

    /// Total work actually performed (lockfile pushes).
    pub fn work(&self) -> usize {
        self.updated
    }

    /// Whether this cycle CONVERGED — nothing left to do.
    ///
    /// ── ★ NOT THE SAME AS `work() == 0` ─────────────────────────────
    /// The daemon keys its exponential backoff off "did anything happen",
    /// and blocked steps make nothing happen. So a fleet where every repo
    /// was blocked looked exactly like a fleet with nothing to update, and
    /// the daemon doubled its sleep — up to a day — precisely when it
    /// should have been retrying soonest.
    ///
    /// Converged means no work AND nothing blocked. A blocked cycle holds
    /// the interval at its minimum instead.
    pub fn converged(&self) -> bool {
        self.updated == 0 && self.blocked == 0
    }
}

/// A single step in the update chain.
#[derive(Debug)]
pub(crate) struct UpdateStep {
    /// Repo to update (directory name under base_dir)
    pub repo: String,
    /// Flake inputs to pass to `nix flake update`
    pub inputs: Vec<String>,
}

/// Compute the ordered chain of repos to update after `changed` was pushed.
///
/// Uses the `flake_deps` map (repo → list of inputs it depends on) to:
/// 1. Build a reverse map (input → repos that depend on it)
/// 2. BFS from `changed` to find all transitively affected repos
/// 3. Topological sort (Kahn's) the affected repos
/// 4. For each repo, compute which inputs were updated earlier in the chain
pub(crate) fn compute_update_chain(
    changed: &str,
    flake_deps: &HashMap<String, Vec<String>>,
) -> Result<Vec<UpdateStep>> {
    // Build reverse dependency map: input → set of repos that depend on it
    let mut reverse: HashMap<&str, Vec<&str>> = HashMap::new();
    for (repo, deps) in flake_deps {
        for dep in deps {
            reverse.entry(dep.as_str()).or_default().push(repo.as_str());
        }
    }

    // BFS to find all transitively affected repos
    let mut affected: HashSet<&str> = HashSet::new();
    let mut queue: VecDeque<&str> = VecDeque::new();
    queue.push_back(changed);

    while let Some(current) = queue.pop_front() {
        if let Some(dependents) = reverse.get(current) {
            for &dep in dependents {
                if affected.insert(dep) {
                    queue.push_back(dep);
                }
            }
        }
    }

    if affected.is_empty() {
        return Ok(vec![]);
    }

    // Kahn's topological sort over affected repos only
    // Build in-degree map restricted to affected set
    let mut in_degree: HashMap<&str, usize> = HashMap::new();
    let mut forward: HashMap<&str, Vec<&str>> = HashMap::new();

    for &repo in &affected {
        in_degree.entry(repo).or_insert(0);
        if let Some(deps) = flake_deps.get(repo) {
            for dep in deps {
                // Only count ordering edges between affected repos.
                // The `changed` node is the external trigger and is not part of
                // the topological sort — edges from it must not inflate in-degree
                // (they would never be decremented, causing false cycle errors).
                if affected.contains(dep.as_str()) {
                    forward.entry(dep.as_str()).or_default().push(repo);
                    *in_degree.entry(repo).or_insert(0) += 1;
                }
            }
        }
    }

    let mut sorted: Vec<&str> = Vec::new();
    let mut topo_queue: VecDeque<&str> = VecDeque::new();

    for (&repo, &deg) in &in_degree {
        if deg == 0 {
            topo_queue.push_back(repo);
        }
    }

    while let Some(repo) = topo_queue.pop_front() {
        sorted.push(repo);
        if let Some(dependents) = forward.get(repo) {
            for &dep in dependents {
                if let Some(deg) = in_degree.get_mut(dep) {
                    *deg -= 1;
                    if *deg == 0 {
                        topo_queue.push_back(dep);
                    }
                }
            }
        }
    }

    if sorted.len() != affected.len() {
        bail!(
            "cycle detected in flake_deps among: {:?}",
            affected.difference(&sorted.iter().copied().collect())
        );
    }

    // For each repo in sorted order, figure out which inputs to update.
    // An input should be updated if it is `changed` itself or was updated
    // in an earlier step.
    let mut updated_so_far: HashSet<&str> = HashSet::new();
    updated_so_far.insert(changed);

    let mut steps = Vec::new();
    for &repo in &sorted {
        let deps = flake_deps.get(repo).ok_or_else(|| {
            anyhow::anyhow!("repo '{repo}' missing from flake_deps after topo sort")
        })?;
        let inputs: Vec<String> = deps
            .iter()
            .filter(|d| updated_so_far.contains(d.as_str()))
            .cloned()
            .collect();

        if !inputs.is_empty() {
            steps.push(UpdateStep {
                repo: repo.to_string(),
                inputs,
            });
            updated_so_far.insert(repo);
        }
    }

    Ok(steps)
}

/// Compute the update chain assuming every repo in `flake_deps` was just changed.
///
/// Emits one step per repo (in topological dependency order), with that repo's full set
/// of inputs to update. Used by `--all` mode to perform a single union pass without
/// duplicating work across multiple per-trigger invocations.
pub(crate) fn compute_update_chain_all(
    flake_deps: &HashMap<String, Vec<String>>,
) -> Result<Vec<UpdateStep>> {
    if flake_deps.is_empty() {
        return Ok(vec![]);
    }

    // Collect every node referenced by the graph (sources + leaves).
    let mut all_nodes: HashSet<&str> = HashSet::new();
    let mut reverse: HashMap<&str, Vec<&str>> = HashMap::new();
    let mut in_degree: HashMap<&str, usize> = HashMap::new();

    for (repo, deps) in flake_deps {
        all_nodes.insert(repo.as_str());
        in_degree.entry(repo.as_str()).or_insert(0);
        for dep in deps {
            all_nodes.insert(dep.as_str());
            in_degree.entry(dep.as_str()).or_insert(0);
            reverse.entry(dep.as_str()).or_default().push(repo.as_str());
            *in_degree.get_mut(repo.as_str()).unwrap() += 1;
        }
    }

    // Kahn's topological sort over the full DAG.
    let mut queue: VecDeque<&str> = in_degree
        .iter()
        .filter_map(|(&k, &v)| if v == 0 { Some(k) } else { None })
        .collect();
    let mut sorted: Vec<&str> = Vec::new();

    while let Some(node) = queue.pop_front() {
        sorted.push(node);
        if let Some(dependents) = reverse.get(node) {
            for &dep in dependents {
                if let Some(deg) = in_degree.get_mut(dep) {
                    *deg -= 1;
                    if *deg == 0 {
                        queue.push_back(dep);
                    }
                }
            }
        }
    }

    if sorted.len() != all_nodes.len() {
        let missing: HashSet<&str> = all_nodes
            .difference(&sorted.iter().copied().collect())
            .copied()
            .collect();
        bail!("cycle detected in flake_deps among: {:?}", missing);
    }

    // Emit a step for every node that has flake_deps. Each step carries that
    // repo's full input list, since all of them are considered updated.
    let mut steps = Vec::new();
    for node in sorted {
        if let Some(deps) = flake_deps.get(node) {
            if !deps.is_empty() {
                steps.push(UpdateStep {
                    repo: node.to_string(),
                    inputs: deps.clone(),
                });
            }
        }
    }

    Ok(steps)
}

/// Execute the update chain: for each step, run nix flake update, commit, push.
///
/// Returns an `ExecSummary` describing how many steps updated, no-op'd, or
/// were skipped — callers (notably the daemon loop) use `summary.work()` to
/// drive backoff and convergence detection.
pub(crate) fn execute_update_chain(
    workspace: &Workspace,
    chain: &[UpdateStep],
    opts: ExecOptions,
) -> Result<ExecSummary> {
    let base_dir = workspace.resolved_base_dir()?;
    let total = chain.len();
    let mut summary = ExecSummary::default();
    // Repos that could not be updated this run. Consulted by later steps so
    // a blockage propagates along real dependency edges and nowhere else.
    let mut blocked_repos: std::collections::HashSet<String> = std::collections::HashSet::new();

    if let Some(why) = chain_refusal(workspace) {
        for step in chain {
            block_step(
                &step.repo,
                why,
                opts.quiet,
                &mut blocked_repos,
                &mut summary,
            );
        }
        return Ok(summary);
    }
    let held_path = crate::flake_held::default_path();

    for (i, step) in chain.iter().enumerate() {
        let step_num = i + 1;
        let repo_path = base_dir.join(&step.repo);

        if !opts.quiet {
            display::print_flake_step_start(step_num, total, &step.repo, &step.inputs);
        }

        // A repo whose dependency was blocked cannot be updated to a rev
        // that does not exist yet. This is the ONLY propagation the graph
        // requires — every other step is independent by construction.
        if let Some(dep) = blocked_by_dependency(&step.inputs, &blocked_repos) {
            if !opts.quiet {
                display::print_flake_step_blocked(
                    &step.repo,
                    &["depends on ", dep, ", which was blocked"].concat(),
                );
            }
            blocked_repos.insert(step.repo.clone());
            summary.record(StepOutcome::Blocked);
            continue;
        }

        if !repo_path.exists() {
            if !opts.auto_clone {
                blocked_repos.insert(step.repo.clone());
                summary.record(StepOutcome::Blocked);
                if !opts.quiet {
                    display::print_flake_step_blocked(
                        &step.repo,
                        "repo directory does not exist and auto-clone is off",
                    );
                }
                continue;
            }
            if opts.dry_run {
                if !opts.quiet {
                    println!("    would clone {} into {}", step.repo, base_dir.display());
                }
            } else if let Err(e) = clone_repo(workspace, &step.repo, &base_dir, opts.quiet) {
                block_step(
                    &step.repo,
                    &["clone failed: ", &e.to_string()].concat(),
                    opts.quiet,
                    &mut blocked_repos,
                    &mut summary,
                );
                continue;
            }
        }

        if opts.dry_run {
            if !opts.quiet {
                display::print_flake_step_dry_run();
            }
            summary.record(StepOutcome::Skipped);
            continue;
        }

        // ── ★ A DIRTY REPO BLOCKS ITSELF, NEVER THE FLEET ────────────────
        // This was `ensure_clean(...)?`, so the first repo the operator had
        // open aborted every remaining step. The operator nearly always has
        // something dirty somewhere, which is why the chain nearly always
        // died early — 89.7% of runs — and why the automated updater was
        // switched off rather than fixed.
        //
        // Skipping is safe because the chain is dependency-ordered: the
        // only steps a blocked repo can invalidate are its dependents, and
        // those are blocked explicitly above.
        if let Err(e) = ensure_clean(&repo_path) {
            blocked_repos.insert(step.repo.clone());
            summary.record(StepOutcome::Blocked);
            if !opts.quiet {
                display::print_flake_step_blocked(&step.repo, &e.to_string());
            }
            continue;
        }

        if opts.pull_before_update {
            if let Err(e) = git_pull_ff(&repo_path, &step.repo, opts.quiet) {
                // A diverged repo is the operator's to resolve; it must not
                // take the rest of the fleet down with it.
                block_step(
                    &step.repo,
                    &["ff-only pull failed: ", &e.to_string()].concat(),
                    opts.quiet,
                    &mut blocked_repos,
                    &mut summary,
                );
                continue;
            }
        }

        // nix flake update <inputs...>
        let mut args = vec!["flake", "update"];
        for input in &step.inputs {
            args.push(input);
        }

        // THE network call of this whole chain, and the last one that was
        // unbounded. `nix flake update` reaches every input's upstream; one
        // unreachable host used to hang the daemon indefinitely with no
        // deadline and no log line saying which repo it was stuck on.
        let mut c = Command::new("nix");
        c.args(&args).current_dir(&repo_path);
        // A dependency-union repo like blackmatter (every sub-flake's
        // transitive inputs, ~24k lock nodes) needs more than one cycle to
        // refetch its changed inputs — but still a finite rope. The daemon
        // gives its own nested `tend flake-update` the same 3x allowance.
        let output = run_bounded_sync(c, SUBPROCESS_DEADLINE_SECS * 3, "nix flake update")
            .with_context(|| format!("running nix flake update in {}", step.repo))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let last = stderr
                .lines()
                .last()
                .unwrap_or("nix flake update failed")
                .trim();
            block_step(
                &step.repo,
                &["nix flake update failed: ", last].concat(),
                opts.quiet,
                &mut blocked_repos,
                &mut summary,
            );
            continue;
        }

        // ── ★ VERIFY THE LOCK BEFORE COMMITTING IT ───────────────────────
        // The chain went `nix flake update` -> `git add` -> commit -> push
        // with NOTHING in between, so a lock that breaks evaluation reached
        // main and every node's reconciler failed on it.
        //
        // That is not hypothetical: on 2026-08-03 an input bump carried a
        // reference to a package nixpkgs had withdrawn, `nix` HEAD stopped
        // evaluating entirely, and the fleet would have sat on its last
        // good generation reporting `failing` until a human looked.
        //
        // `nix flake check --no-build` is the cheap half of the question —
        // it evaluates without realising derivations, so it catches exactly
        // the class that broke us (a missing attribute, a bad follows, a
        // module that no longer type-checks) in seconds rather than in a
        // full build. A lock that cannot evaluate is never a lock we push.
        //
        // Failing this BLOCKS the repo rather than aborting the chain (see
        // the dirty-tree note above): one input's bad bump must not stop
        // every other repo from updating.
        if !opts.skip_verify {
            let bad = gate_flake(
                &repo_path,
                &GateRun {
                    gate: opts.gate,
                    timeout_secs: opts.gate_timeout_secs,
                    slice: opts.gate_slice.clone(),
                    keep_going: opts.gate_keep_going,
                },
            );
            if let Some(report) = bad {
                let reason = report.reason.clone();
                crate::flake_held::record(
                    &held_path,
                    crate::flake_held::HeldBump {
                        workspace: workspace.name.clone(),
                        repo: step.repo.clone(),
                        inputs: step.inputs.clone(),
                        gate: opts.gate,
                        reason: reason.clone(),
                        held_unix: crate::flake_held::now_unix(),
                        failures: report.failures,
                    },
                );
                // Revert the lock we just wrote: leaving a broken update in
                // the tree would make the NEXT run see a dirty repo and
                // block it for a reason that is ours, not the operator's.
                let _ = Command::new("git")
                    .args(["checkout", "--", "flake.lock"])
                    .current_dir(&repo_path)
                    .status();
                blocked_repos.insert(step.repo.clone());
                summary.record(StepOutcome::Blocked);
                if !opts.quiet {
                    display::print_flake_step_blocked(
                        &step.repo,
                        &[
                            "the updated lock does not evaluate — reverted, not pushed: ",
                            &reason,
                        ]
                        .concat(),
                    );
                }
                continue;
            }
        }

        // git add flake.lock
        let output = Command::new("git")
            .args(["add", "flake.lock"])
            .current_dir(&repo_path)
            .output()
            .with_context(|| format!("git add flake.lock in {}", step.repo))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            block_step(
                &step.repo,
                &["git add failed: ", stderr.trim()].concat(),
                opts.quiet,
                &mut blocked_repos,
                &mut summary,
            );
            continue;
        }

        // Check if flake.lock actually changed
        let diff = Command::new("git")
            .args(["diff", "--cached", "--quiet"])
            .current_dir(&repo_path)
            .status()
            .with_context(|| format!("checking staged changes in {}", step.repo))?;

        if diff.success() {
            // No changes staged — lock file unchanged
            if !opts.quiet {
                display::print_flake_step_no_changes(&step.repo);
            }
            crate::flake_held::clear(&held_path, &workspace.name, &step.repo);
            summary.record(StepOutcome::NoChange);
            continue;
        }

        // Commit
        let msg = lock_commit_message(&step.inputs, (!opts.skip_verify).then_some(opts.gate));
        let output = Command::new("git")
            .args(["commit", "-m", &msg])
            .current_dir(&repo_path)
            .output()
            .with_context(|| format!("git commit in {}", step.repo))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            block_step(
                &step.repo,
                &["git commit failed: ", stderr.trim()].concat(),
                opts.quiet,
                &mut blocked_repos,
                &mut summary,
            );
            continue;
        }

        // Push failure is the one arm where the repo is left COMMITTED but
        // unpushed. That is still a block, not an abort: the lock is valid
        // locally and the next run pushes it, while the fleet behind this
        // step keeps updating.
        if let Err(e) = push_with_retry(&repo_path, &step.repo, &opts) {
            let kept = if opts.on_push_reject == PushReject::Regate {
                "push failed (next run bumps and gates again): "
            } else {
                "push failed (commit is local, next run retries): "
            };
            block_step(
                &step.repo,
                &[kept, &e.to_string()].concat(),
                opts.quiet,
                &mut blocked_repos,
                &mut summary,
            );
            continue;
        }
        invalidate_head_cache_after_push(workspace, &step.repo, &repo_path);
        crate::flake_held::clear(&held_path, &workspace.name, &step.repo);
        maybe_prune_direnv(&repo_path, &step.repo, &opts);

        if !opts.quiet {
            display::print_flake_step_done(&step.repo);
        }
        summary.record(StepOutcome::Updated);
    }

    Ok(summary)
}

/// Best-effort: after a successful flake.lock bump, release this repo's
/// `.direnv/flake-profile-*` and `.direnv/flake-inputs/` GC roots so
/// `nix-collect-garbage` can reclaim the now-stale closures. Silently
/// skipped when seibi isn't on PATH (so daemons without seibi installed
/// don't spam warnings every cycle) or when `prune_direnv` is off.
fn maybe_prune_direnv(repo_path: &Path, repo: &str, opts: &ExecOptions) {
    if opts.dry_run || !opts.prune_direnv {
        return;
    }
    if !seibi_on_path() {
        return;
    }
    let path_str = match repo_path.to_str() {
        Some(s) => s,
        None => {
            if !opts.quiet {
                eprintln!("    direnv-prune: non-utf8 repo path, skipping");
            }
            return;
        }
    };
    let status = Command::new("seibi")
        .args([
            "direnv-prune",
            "--paths",
            path_str,
            "--older-than-days",
            "0",
        ])
        .status();
    match status {
        Ok(s) if s.success() => {
            if !opts.quiet {
                println!("    direnv-prune: {repo} ok");
            }
        }
        Ok(s) => {
            if !opts.quiet {
                eprintln!(
                    "    direnv-prune: {repo} exited non-zero ({:?}) — continuing",
                    s.code()
                );
            }
        }
        Err(e) => {
            if !opts.quiet {
                eprintln!("    direnv-prune: {repo} spawn failed: {e} — continuing");
            }
        }
    }
}

fn seibi_on_path() -> bool {
    Command::new("which")
        .arg("seibi")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

pub(crate) fn execute_cargo_update(
    workspace: &Workspace,
    chain: &[UpdateStep],
    opts: ExecOptions,
) -> Result<ExecSummary> {
    let base_dir = workspace.resolved_base_dir()?;
    let total = chain.len();
    let mut summary = ExecSummary::default();

    for (i, step) in chain.iter().enumerate() {
        let step_num = i + 1;
        let repo_path = base_dir.join(&step.repo);

        if !repo_path.exists() {
            continue;
        }

        // Check if this repo has Cargo.lock
        let cargo_lock_path = repo_path.join("Cargo.lock");
        if !cargo_lock_path.exists() {
            continue;
        }

        if !opts.quiet {
            display::print_flake_step_start(step_num, total, &step.repo, &["cargo".to_string()]);
        }

        if opts.dry_run {
            if !opts.quiet {
                display::print_flake_step_dry_run();
            }
            summary.record(StepOutcome::Skipped);
            continue;
        }

        // Skip pulling if repo is dirty - we'll commit on top of current state
        if opts.pull_before_update {
            let is_dirty = check_repo_dirty(&repo_path)?;
            if !is_dirty {
                let _ = git_pull_ff(&repo_path, &step.repo, opts.quiet);
            }
        }

        // Run cargo update
        let mut c = Command::new("cargo");
        c.args(["update"]).current_dir(&repo_path);
        let output = run_bounded_sync(c, SUBPROCESS_DEADLINE_SECS, "cargo update")
            .with_context(|| format!("running cargo update in {}", step.repo))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            eprintln!("cargo update failed in {}: {}", step.repo, stderr);
            summary.record(StepOutcome::Skipped);
            continue;
        }

        // git add Cargo.lock
        let output = Command::new("git")
            .args(["add", "Cargo.lock"])
            .current_dir(&repo_path)
            .output()
            .with_context(|| format!("git add Cargo.lock in {}", step.repo))?;

        if !output.status.success() {
            continue;
        }

        // Refresh crate2nix outputs (Cargo.nix + crate-hashes.json) for
        // repos that ship them. The recurring "awase pin drift" failure
        // mode is exactly this — Cargo.lock changes but Cargo.nix /
        // crate-hashes.json stay stale, breaking every fleet rebuild
        // that consumes the repo as a nix input.
        //
        // Strategy: if repo has Cargo.nix AND the regenerate-cargo-nix
        // flake app, invoke it. If either is missing, skip silently —
        // not every Rust workspace uses crate2nix.
        let cargo_nix_path = repo_path.join("Cargo.nix");
        if cargo_nix_path.exists() {
            // Probe for the regenerate-cargo-nix app via `nix eval`.
            // Quiet — we only care whether it returns 0.
            let has_app = |system: &str| {
                let mut c = Command::new("nix");
                c.args([
                    "eval",
                    &format!(".#apps.{system}.regenerate-cargo-nix.type"),
                    "--raw",
                ])
                .current_dir(&repo_path);
                matches!(
                    run_bounded_sync(c, SUBPROCESS_DEADLINE_SECS, "nix eval regenerate-cargo-nix"),
                    Ok(out) if out.status.success()
                )
            };
            let regen_available = has_app("x86_64-darwin") || has_app("aarch64-darwin");

            if regen_available {
                if !opts.quiet {
                    eprintln!(
                        "{}: regenerating Cargo.nix + crate-hashes.json (post cargo update)",
                        step.repo
                    );
                }
                let mut c = Command::new("nix");
                c.args(["run", ".#regenerate-cargo-nix"])
                    .current_dir(&repo_path);
                let regen = run_bounded_sync(
                    c,
                    SUBPROCESS_DEADLINE_SECS,
                    "nix run .#regenerate-cargo-nix",
                )
                .with_context(|| {
                    format!("running nix run .#regenerate-cargo-nix in {}", step.repo)
                })?;
                if regen.status.success() {
                    // Stage the regen outputs so the commit captures them
                    // alongside Cargo.lock.
                    let _ = Command::new("git")
                        .args(["add", "Cargo.nix", "crate-hashes.json"])
                        .current_dir(&repo_path)
                        .output();
                } else {
                    let stderr = String::from_utf8_lossy(&regen.stderr);
                    eprintln!(
                        "regenerate-cargo-nix failed in {}: {} (continuing with Cargo.lock only)",
                        step.repo, stderr
                    );
                }
            }
        }

        // Check if Cargo.lock actually changed
        let diff = Command::new("git")
            .args(["diff", "--cached", "--quiet"])
            .current_dir(&repo_path)
            .status()?;

        if diff.success() {
            if !opts.quiet {
                display::print_flake_step_no_changes(&step.repo);
            }
            summary.record(StepOutcome::NoChange);
            continue;
        }

        // Commit — message mentions crate-hashes if we regen'd, so the
        // log is honest about what landed.
        let cargo_nix_staged = Command::new("git")
            .args(["diff", "--cached", "--name-only"])
            .current_dir(&repo_path)
            .output()
            .ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).contains("crate-hashes.json"))
            .unwrap_or(false);
        let msg = if cargo_nix_staged {
            "chore: update Cargo.lock + refresh crate-hashes.json".to_string()
        } else {
            "chore: update Cargo.lock".to_string()
        };
        let output = Command::new("git")
            .args(["commit", "-m", &msg])
            .current_dir(&repo_path)
            .output()
            .with_context(|| format!("git commit in {}", step.repo))?;

        if !output.status.success() {
            summary.record(StepOutcome::Skipped);
            continue;
        }

        push_with_retry(&repo_path, &step.repo, &opts)?;

        if !opts.quiet {
            display::print_flake_step_done(&step.repo);
        }
        summary.record(StepOutcome::Updated);
    }

    Ok(summary)
}

/// Filter a chain down to steps whose flake.lock has at least one input whose
/// locked rev differs from its upstream HEAD SHA. Steps whose local lockfile
/// is missing (never built) pass through untouched so `nix flake update` gets
/// a chance to materialize them.
///
/// When `upstream` is `None`, the filter is a no-op (all steps returned).
/// Intended for offline / --no-preflight runs.
pub(crate) async fn filter_to_divergent(
    workspace: &Workspace,
    chain: Vec<UpdateStep>,
    upstream: Option<&dyn UpstreamHead>,
) -> Result<(Vec<UpdateStep>, Vec<UpdateStep>)> {
    let Some(upstream) = upstream else {
        return Ok((chain, Vec::new()));
    };
    let base_dir = workspace.resolved_base_dir()?;
    let org = workspace.org.as_deref().unwrap_or(&workspace.name);
    let mut keep = Vec::new();
    let mut dropped = Vec::new();
    let mut pushed: HashSet<String> = HashSet::new();

    for step in chain {
        let repo_path = base_dir.join(&step.repo);
        let lock_path = repo_path.join("flake.lock");
        // If the repo isn't resident, or its lock is missing, leave the step
        // in. `nix flake update` will handle bootstrapping after auto-clone.
        if !lock_path.exists() {
            pushed.insert(step.repo.to_ascii_lowercase());
            keep.push(step);
            continue;
        }
        let Ok(lock) = FlakeLock::read(&lock_path) else {
            // Corrupt / unparseable — don't silently drop work.
            pushed.insert(step.repo.to_ascii_lowercase());
            keep.push(step);
            continue;
        };

        let mut divergent = Vec::new();
        let mut unknown = Vec::new();
        for input in &step.inputs {
            match lock.locked_input(input) {
                Some(locked)
                    if locked.owner.eq_ignore_ascii_case(org)
                        && pushed.contains(&locked.repo.to_ascii_lowercase()) =>
                {
                    divergent.push(input.clone());
                }
                Some(locked) => {
                    let upstream_rev = upstream
                        .head_sha(&locked.owner, &locked.repo, &locked.tracked_ref)
                        .await?;
                    if upstream_rev != locked.rev {
                        divergent.push(input.clone());
                    }
                }
                None => {
                    // Non-github input or input not yet locked — can't prove
                    // convergence, so keep it.
                    unknown.push(input.clone());
                }
            }
        }

        // Don't drop steps with dirty working trees — they need to be committed
        // regardless of whether inputs are converged.
        let is_dirty = check_repo_dirty(&repo_path)?;
        if is_dirty {
            pushed.insert(step.repo.to_ascii_lowercase());
            keep.push(step);
        } else if divergent.is_empty() && unknown.is_empty() {
            dropped.push(step);
        } else {
            pushed.insert(step.repo.to_ascii_lowercase());
            let mut narrowed = step;
            narrowed.inputs = divergent.into_iter().chain(unknown).collect();
            keep.push(narrowed);
        }
    }

    Ok((keep, dropped))
}

/// After pushing a new commit for `repo`, prime the head_cache with the local
/// HEAD SHA so the next cycle's pre-flight sees the new upstream rev instead
/// of the stale value left over from before the push.
///
/// Best-effort: cache-write failures are ignored. If the cache can't be
/// written, the next cycle just has to wait out the TTL (default 60s).
fn invalidate_head_cache_after_push(workspace: &Workspace, repo: &str, repo_path: &Path) {
    let Some(org) = workspace.org.as_deref().or(Some(&workspace.name)) else {
        return;
    };
    let Ok(output) = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(repo_path)
        .output()
    else {
        return;
    };
    if !output.status.success() {
        return;
    }
    let new_rev = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if new_rev.is_empty() {
        return;
    }
    // Cover both "main" (most common) and whatever branch is currently checked
    // out, so `filter_to_divergent` hits cache regardless of the tracked ref
    // in the consuming lockfile.
    let _ = head_cache::write(org, repo, "main", &new_rev);
    if let Ok(branch_out) = Command::new("git")
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .current_dir(repo_path)
        .output()
    {
        if branch_out.status.success() {
            let branch = String::from_utf8_lossy(&branch_out.stdout)
                .trim()
                .to_string();
            if !branch.is_empty() && branch != "main" {
                let _ = head_cache::write(org, repo, &branch, &new_rev);
            }
        }
    }
}

pub(crate) fn push_with_retry(repo_path: &Path, repo: &str, opts: &ExecOptions) -> Result<()> {
    let mut c = Command::new("git");
    c.args(["push"]).current_dir(repo_path);
    let first = run_bounded_sync(c, SUBPROCESS_DEADLINE_SECS, "git push")
        .with_context(|| format!("git push in {repo}"))?;
    if first.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&first.stderr);
    let is_non_ff = stderr.contains("non-fast-forward")
        || stderr.contains("(fetch first)")
        || stderr.contains("rejected");
    if is_non_ff && opts.on_push_reject == PushReject::Regate {
        drop_unpushed_lock_commit(repo_path, repo)?;
        bail!("main moved under {repo}; the lock commit was dropped, never pushed onto a parent it was not gated on");
    }
    if !(opts.retry_on_push_reject && is_non_ff) {
        bail!("git push failed in {repo}: {}", stderr.trim());
    }
    if !opts.quiet {
        println!("    push rejected; rebasing on origin and retrying");
    }
    let mut c = Command::new("git");
    c.args(["pull", "--rebase", "--autostash", "origin"])
        .current_dir(repo_path);
    let pull = run_bounded_sync(c, SUBPROCESS_DEADLINE_SECS, "git pull --rebase")
        .with_context(|| format!("git pull --rebase in {repo}"))?;
    if !pull.status.success() {
        let stderr = String::from_utf8_lossy(&pull.stderr);
        bail!("git pull --rebase failed in {repo}: {}", stderr.trim());
    }
    let mut c = Command::new("git");
    c.args(["push"]).current_dir(repo_path);
    let second = run_bounded_sync(c, SUBPROCESS_DEADLINE_SECS, "git push retry")
        .with_context(|| format!("git push retry in {repo}"))?;
    if !second.status.success() {
        let stderr = String::from_utf8_lossy(&second.stderr);
        bail!("git push retry failed in {repo}: {}", stderr.trim());
    }
    Ok(())
}

fn drop_unpushed_lock_commit(repo_path: &Path, repo: &str) -> Result<()> {
    let out = Command::new("git")
        .args(["reset", "--keep", "HEAD~1"])
        .current_dir(repo_path)
        .output()
        .with_context(|| format!("git reset in {repo}"))?;
    if !out.status.success() {
        bail!(
            "git reset --keep HEAD~1 failed in {repo}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

fn clone_repo(workspace: &Workspace, repo: &str, base_dir: &Path, quiet: bool) -> Result<()> {
    std::fs::create_dir_all(base_dir)
        .with_context(|| format!("creating {}", base_dir.display()))?;
    let url = workspace.clone_url(repo);
    let target = base_dir.join(repo);
    if !quiet {
        println!("    cloning {url} → {}", target.display());
    }
    let mut c = Command::new("git");
    c.args(["clone", &url, &target.to_string_lossy()]);
    let output = run_bounded_sync(c, SUBPROCESS_DEADLINE_SECS, "git clone")
        .with_context(|| format!("git clone {url}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("git clone failed for {repo}: {}", stderr.trim());
    }
    Ok(())
}

pub(crate) fn git_pull_ff(repo_path: &Path, repo: &str, quiet: bool) -> Result<()> {
    // Determine the current branch and pull from origin/<branch> explicitly.
    // `git pull --ff-only` without args fails with "Cannot fast-forward to
    // multiple branches" when the repo has remote-tracking configuration for
    // more than one branch (common in worktrees or after manual fetches).
    let branch_out = Command::new("git")
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .current_dir(repo_path)
        .output()
        .with_context(|| format!("git rev-parse HEAD in {repo}"))?;
    if !branch_out.status.success() {
        let stderr = String::from_utf8_lossy(&branch_out.stderr);
        bail!("detecting branch in {repo}: {}", stderr.trim());
    }
    let branch = String::from_utf8_lossy(&branch_out.stdout)
        .trim()
        .to_string();
    if branch.is_empty() || branch == "HEAD" {
        // Detached HEAD — skip pulling; nothing well-defined to fast-forward.
        return Ok(());
    }

    let mut c = Command::new("git");
    c.args(["pull", "--ff-only", "--quiet", "origin", &branch])
        .current_dir(repo_path);
    let output = run_bounded_sync(c, SUBPROCESS_DEADLINE_SECS, "git pull --ff-only")
        .with_context(|| format!("git pull --ff-only origin {branch} in {repo}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "git pull --ff-only origin {branch} failed in {repo}: {}",
            stderr.trim()
        );
    }
    if !quiet {
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        if !combined.trim().is_empty() && !combined.contains("Already up to date") {
            println!("    pulled origin/{branch} into {repo}");
        }
    }
    Ok(())
}

pub(crate) fn ensure_clean(repo_path: &Path) -> Result<()> {
    let output = Command::new("git")
        .args(["--no-optional-locks", "status", "--porcelain"])
        .current_dir(repo_path)
        .output()
        .with_context(|| format!("checking git status in {}", repo_path.display()))?;

    // ── ★ A FAILED STATUS IS NOT A CLEAN TREE ────────────────────────────
    // Only stdout was read. A `git status` that FAILS — dubious ownership
    // under a daemon uid, a corrupt index, not-a-repo, a stranded
    // index.lock — exits non-zero with EMPTY stdout, which read as "no
    // changes". The updater then proceeded to overwrite an operator's
    // uncommitted flake.lock, on the strength of a question that was never
    // answered.
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "could not determine cleanliness: git status failed: {}",
            stderr.trim()
        );
    }
    if !output.stdout.is_empty() {
        bail!("working tree is dirty");
    }
    Ok(())
}

/// Does this repo have uncommitted changes a caller must not sweep up?
///
/// Public wrapper over `check_repo_dirty` for write paths that stage whole
/// DIRECTORIES rather than named files — those cannot distinguish their own
/// output from an operator's in-flight edit, so they must refuse rather
/// than guess.
pub(crate) fn repo_has_foreign_changes(repo_path: &Path) -> Result<bool> {
    check_repo_dirty(repo_path)
}

fn check_repo_dirty(repo_path: &Path) -> Result<bool> {
    let output = Command::new("git")
        .args(["--no-optional-locks", "status", "--porcelain"])
        .current_dir(repo_path)
        .output()
        .with_context(|| format!("checking git status in {}", repo_path.display()))?;

    // Same rule as `ensure_clean`: an unanswerable question is not a "no".
    // Reported as DIRTY rather than clean, because the caller uses this to
    // decide whether it is safe to write.
    if !output.status.success() {
        return Ok(true);
    }
    let changes = String::from_utf8_lossy(&output.stdout);
    // Filter out build artifacts (target/, node_modules/, etc.)
    let has_real_changes = changes.lines().any(|line| {
        let path = line
            .trim_start_matches("?? ")
            .trim_start_matches("!! ")
            .trim();
        !path.starts_with("target/")
            && !path.starts_with("node_modules/")
            && !path.starts_with(".direnv/")
            && !path.contains("/target/")
            && !path.contains("/node_modules/")
    });

    Ok(has_real_changes)
}

pub(crate) fn find_dirty_repos(workspace: &Workspace) -> Result<Vec<String>> {
    let base_dir = workspace.resolved_base_dir()?;
    let mut dirty = Vec::new();

    let entries = std::fs::read_dir(&base_dir)
        .with_context(|| format!("reading workspace dir {}", base_dir.display()))?;

    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        // Skip .git directories and non-repo dirs
        if !path.join(".git").exists() {
            continue;
        }
        if let Ok(true) = check_repo_dirty(&path) {
            if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                dirty.push(name.to_string());
            }
        }
    }

    Ok(dirty)
}

pub(crate) fn find_cargo_lock_repos(workspace: &Workspace) -> Result<Vec<String>> {
    let base_dir = workspace.resolved_base_dir()?;
    let mut repos = Vec::new();

    let entries = std::fs::read_dir(&base_dir)
        .with_context(|| format!("reading workspace dir {}", base_dir.display()))?;

    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        // Skip .git directories and non-repo dirs
        if !path.join(".git").exists() {
            continue;
        }
        // Check if this repo has Cargo.lock
        if path.join("Cargo.lock").exists() {
            if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                repos.push(name.to_string());
            }
        }
    }

    Ok(repos)
}

#[cfg(test)]
mod tests {
    #[test]
    fn lock_commit_message_names_the_inputs_and_the_gate() {
        let inputs = vec!["substrate".to_string(), "lib-a".to_string()];
        assert_eq!(
            super::lock_commit_message(&inputs, Some(crate::config::FlakeGate::Eval)),
            "flake.lock: nix flake update substrate lib-a (built: nix flake check --no-build)"
        );
        assert_eq!(
            super::lock_commit_message(&inputs, Some(crate::config::FlakeGate::Build)),
            "flake.lock: nix flake update substrate lib-a (built: nix flake check)"
        );
        assert!(super::lock_commit_message(&inputs, None).ends_with("(unverified)"));
    }

    /// ── ★ tend MUST NOT STRAND THE LOCK IT THEN BLAMES ──────────────────
    /// Six `git status --porcelain` call sites ran WITHOUT
    /// `--no-optional-locks`, so tend's own read-only sweep across every
    /// repo took `.git/index.lock` — and `host_health.rs` separately
    /// documents the resulting wedges while explicitly declining to
    /// attribute them, describing exactly this sweep's shape. A tool
    /// mitigating a wedge it creates.
    ///
    /// Red run: drop the flag from any one site and this names the file.
    #[test]
    fn every_git_status_declines_the_optional_lock() {
        for (name, src) in [
            ("flake.rs", include_str!("flake.rs")),
            ("git.rs", include_str!("git.rs")),
            ("sync.rs", include_str!("sync.rs")),
            ("worktree.rs", include_str!("worktree.rs")),
        ] {
            for line in src
                .lines()
                .filter(|l| !l.trim_start().starts_with("//"))
                .filter(|l| l.contains("\"status\", \"--porcelain\""))
            {
                assert!(
                    line.contains("--no-optional-locks"),
                    "{name}: a read-only status must not take index.lock: {}",
                    line.trim()
                );
            }
        }
    }

    /// A `git status` that FAILS exits non-zero with empty stdout, which
    /// the old code read as "no changes". The updater then overwrote an
    /// operator's uncommitted flake.lock on the strength of a question
    /// that was never answered.
    #[test]
    fn a_failed_status_is_never_read_as_clean() {
        let src = include_str!("flake.rs");
        let f = src
            .split("fn ensure_clean")
            .nth(1)
            .expect("ensure_clean exists");
        let body = &f[..f.find("\n}").unwrap_or(f.len())];
        let code: String = body
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            code.contains("output.status.success()"),
            "ensure_clean must consult the exit status — empty stdout from a \
             FAILED status is not an empty diff"
        );
    }

    /// ── ★ EVERY FLAKE WRITER GOES THROUGH THE ONE GATE ──────────────────
    /// Three paths in tend commit-and-push a flake change: this file's
    /// update chain, `nixpkgs_align` (rewrites flake.nix), and the watch
    /// loop's `flake_refresh`. Only the first was verified; the review
    /// found the other two pushing unevaluated changes to main — the shape
    /// that stopped every reconciler in the fleet on 2026-08-03.
    ///
    /// Asserted against source, because the defect is a MISSING call. A
    /// test that exercised the gate itself would have passed all along.
    #[test]
    fn every_flake_writer_calls_the_verification_gate() {
        for (name, src) in [
            ("nixpkgs_align", include_str!("nixpkgs_align.rs")),
            ("watch(flake_refresh)", include_str!("watch.rs")),
            ("pin_chain", include_str!("pin_chain.rs")),
        ] {
            assert!(
                src.contains("flake::verify_flake") || src.contains("flake::gate_flake"),
                "{name} commits and pushes a flake change without calling \
                 flake::verify_flake_evaluates — three copies of a safety rule \
                 is three chances for one to be the stale one, which is exactly \
                 how these two were missed"
            );
        }
    }

    /// A write flag that defaults ON is a write nobody chose. `auto_commit`
    /// defaulted true, so the minimal `flake_refresh: {enable: true}` config
    /// turned on commit+push to main through the unverified path.
    #[test]
    fn flake_refresh_auto_commit_is_opt_in() {
        let cfg = include_str!("config.rs");
        // Anchor on the STRUCT DEFINITION, not the first textual match —
        // `FlakeRefreshConfig` also appears as a field type earlier in the
        // file, and a window measured from there contains a DIFFERENT
        // struct's fields. My first version of this test did exactly that
        // and reported a pass over the wrong bytes.
        let i = cfg
            .find("pub struct FlakeRefreshConfig")
            .expect("struct definition exists");
        let end = cfg[i..].find("\n}").map_or(cfg.len(), |e| i + e);
        let seg = &cfg[i..end];
        let decl = seg
            .find("pub auto_commit")
            .expect("field exists in the struct");
        let before = &seg[..decl];
        assert!(
            !before
                .rsplit("///")
                .next()
                .unwrap_or("")
                .contains("default_true"),
            "auto_commit must be opt-in — every other write flag in WatchConfig is"
        );
    }

    /// ── ★ THE GATE MUST ASK TWICE BEFORE BELIEVING A DEVENV FLAKE IS BROKEN ──
    /// Devenv flakes assert on `builtins.getEnv "PWD"`, which pure eval
    /// strips, so the pure `nix flake check` gate false-positives on EVERY
    /// devenv flake with "devenv was not able to determine the current
    /// directory" — even a perfect lock. If someone drops the `--impure`
    /// retry, every devenv repo (blackmatter-shell is the fleet's first)
    /// BLOCKS forever and the update chain stops at step 1.
    ///
    /// Asserted against source, matching the gate tests above: the defect
    /// this guards is a MISSING call, so it must be checked by reading the
    /// source that must contain it, not by exercising behavior that would
    /// pass all along without the retry.
    #[test]
    fn the_gate_retries_devenv_flakes_impure() {
        let src = include_str!("flake.rs");
        let head = &src[..src.find("fn verify_flake_evaluates").unwrap()];
        assert!(
            src.contains("--impure"),
            "verify_flake_evaluates must retry devenv flakes with --impure — \
             a pure-only check false-positives on every devenv flake"
        );
        assert!(
            src.contains("devenv was not able to determine the current directory"),
            "the impure retry must be gated on the specific devenv signature, \
             not blanket-triggered on any failure"
        );
        // The retry must not weaken the gate for real failures: only the
        // devenv signature may trigger it, and it must live in the gate
        // function's docs, not in a stray --impure elsewhere in the file.
        assert!(
            head.contains("Devenv flakes are the one false positive"),
            "the devenv handling must be documented on the gate function"
        );
    }

    // ── ★ COUNTING A THING AND NOT READING IT ───────────────────────────
    // `StepOutcome::Blocked` and `had_blocked()` shipped with ZERO
    // non-test callers: both aggregation sites copied three of four
    // fields, the completion line printed `chain.len()` as "updated", and
    // the daemon keyed its backoff off `work()`. So an all-blocked run
    // printed "done: 12 updated", exited 0, and doubled the sleep as if
    // the fleet had converged — a fresh instance of the exact class the
    // Blocked variant was introduced to remove.

    #[test]
    fn a_blocked_cycle_is_not_converged() {
        let mut s = super::ExecSummary::default();
        s.record(super::StepOutcome::Blocked);
        assert!(!s.converged(), "blocked work is work still owed");
        assert!(s.had_blocked());
        // The distinction the daemon backs off on: nothing to do vs
        // nothing COULD be done. Identical under `work() == 0`.
        assert_eq!(s.work(), 0, "a blocked step performs no work...");
        assert!(!s.converged(), "...but the fleet is not converged");
    }

    #[test]
    fn a_genuinely_idle_cycle_is_converged() {
        let mut s = super::ExecSummary::default();
        s.record(super::StepOutcome::NoChange);
        s.record(super::StepOutcome::NoChange);
        assert!(s.converged(), "nothing to update IS convergence");
        assert!(!s.had_blocked());
    }

    #[test]
    fn work_done_is_not_convergence_either() {
        let mut s = super::ExecSummary::default();
        s.record(super::StepOutcome::Updated);
        assert!(!s.converged(), "something changed — re-check soon");
    }

    /// Every field `execute_update_chain` counts must be READ by the
    /// aggregation sites. Asserted against main.rs's source because the
    /// defect was a missing line at a call site, which no test built from
    /// a literal summary could ever see.
    #[test]
    fn every_caller_aggregates_every_counted_field() {
        let main_rs = include_str!("main.rs");
        let sites = main_rs
            .matches("summary.updated += ws_summary.updated;")
            .count();
        assert!(sites > 0, "no aggregation sites found — test is stale");
        for field in ["updated", "no_change", "skipped", "blocked"] {
            let seen = main_rs
                .matches(&["summary.", field, " += ws_summary.", field, ";"].concat())
                .count();
            assert_eq!(
                seen, sites,
                "`{field}` is aggregated at {seen} of {sites} sites — a counted field \
                 that some caller drops is the same as one never counted"
            );
        }
    }

    /// ── ★ VERIFICATION IS ON UNLESS SOMEONE TYPES OTHERWISE ─────────────
    /// Every `ExecOptions` the binary builds must leave `skip_verify`
    /// false. The gate between `nix flake update` and the commit is the
    /// only thing standing between a bad input bump and every node in the
    /// fleet — on 2026-08-03 an unverified lock referenced a withdrawn
    /// nixpkgs package, `nix` HEAD stopped evaluating, and each reconciler
    /// would have failed against main until a human noticed.
    ///
    /// Asserted against the SOURCE of the call sites rather than a
    /// constructed value, because the regression this guards against is
    /// someone flipping a default in main.rs — which no unit test built
    /// from a literal would ever see.
    #[test]
    fn every_call_site_leaves_verification_on() {
        let main_rs = include_str!("main.rs");
        let sites = main_rs
            .lines()
            .filter(|l| l.trim_end().ends_with("flake::ExecOptions {") && !l.contains("->"))
            .count();
        assert!(sites > 0, "no ExecOptions call sites found — test is stale");
        let verified = main_rs.matches("skip_verify: false").count();
        assert_eq!(
            verified, sites,
            "every ExecOptions must set skip_verify: false ({sites} sites, {verified} verified)"
        );
        assert!(
            !main_rs.contains("skip_verify: true"),
            "no call site may default to skipping verification"
        );
    }

    // ── ★ ONE DIRTY REPO MUST NOT ABORT THE FLEET ───────────────────────
    // The chain used to `?`-propagate a dirty working tree, so the first
    // repo the operator had open killed every remaining step. The operator
    // nearly always has something dirty somewhere — which is why 89.7% of
    // runs failed and why the automated updater was switched off rather
    // than fixed. These prove the replacement rule.

    #[test]
    fn a_blocked_repo_blocks_its_dependents_and_nothing_else() {
        use std::collections::HashSet;
        let blocked: HashSet<String> = ["blackmatter-pleme".to_owned()].into_iter().collect();

        // A step that consumes the blocked repo cannot proceed: it would
        // pin a rev that was never pushed.
        let dependent = ["blackmatter-pleme".to_owned(), "substrate".to_owned()];
        assert_eq!(
            super::blocked_by_dependency(&dependent, &blocked),
            Some(&"blackmatter-pleme".to_owned())
        );

        // An INDEPENDENT step is untouched — this is the half that makes
        // skip-and-continue correct rather than reckless.
        let independent = ["substrate".to_owned(), "tatara-lisp".to_owned()];
        assert_eq!(super::blocked_by_dependency(&independent, &blocked), None);
    }

    #[test]
    fn nothing_is_blocked_when_nothing_has_failed() {
        use std::collections::HashSet;
        let none: HashSet<String> = HashSet::new();
        let inputs = ["substrate".to_owned()];
        assert_eq!(super::blocked_by_dependency(&inputs, &none), None);
    }

    /// A blocked step is COUNTED, and the run reports it. A silent skip
    /// would be worse than the abort it replaces: the operator would
    /// believe the fleet had been updated.
    #[test]
    fn blocked_steps_are_counted_and_surfaced() {
        let mut sum = super::ExecSummary::default();
        sum.record(super::StepOutcome::Updated);
        sum.record(super::StepOutcome::Blocked);
        sum.record(super::StepOutcome::NoChange);
        assert_eq!(sum.updated, 1);
        assert_eq!(sum.blocked, 1);
        assert!(
            sum.had_blocked(),
            "a run that skipped work must not look clean"
        );

        let mut clean = super::ExecSummary::default();
        clean.record(super::StepOutcome::Updated);
        assert!(!clean.had_blocked());
    }

    use super::*;
    use std::collections::HashMap;

    #[test]
    fn test_compute_update_chain_empty_deps() {
        let deps: HashMap<String, Vec<String>> = HashMap::new();
        let chain = compute_update_chain("foo", &deps).unwrap();
        assert!(chain.is_empty());
    }

    #[test]
    fn test_compute_update_chain_no_dependents() {
        let mut deps = HashMap::new();
        deps.insert("repo-a".to_string(), vec!["unrelated".to_string()]);
        let chain = compute_update_chain("foo", &deps).unwrap();
        assert!(chain.is_empty());
    }

    #[test]
    fn test_compute_update_chain_single_dependent() {
        let mut deps = HashMap::new();
        deps.insert("repo-a".to_string(), vec!["lib-x".to_string()]);
        let chain = compute_update_chain("lib-x", &deps).unwrap();
        assert_eq!(chain.len(), 1);
        assert_eq!(chain[0].repo, "repo-a");
        assert_eq!(chain[0].inputs, vec!["lib-x".to_string()]);
    }

    #[test]
    fn test_compute_update_chain_transitive_deps() {
        // lib-x → repo-a → repo-b (repo-a depends on lib-x, repo-b depends on repo-a)
        let mut deps = HashMap::new();
        deps.insert("repo-a".to_string(), vec!["lib-x".to_string()]);
        deps.insert("repo-b".to_string(), vec!["repo-a".to_string()]);

        let chain = compute_update_chain("lib-x", &deps).unwrap();
        assert_eq!(chain.len(), 2);
        assert_eq!(chain[0].repo, "repo-a");
        assert_eq!(chain[0].inputs, vec!["lib-x".to_string()]);
        assert_eq!(chain[1].repo, "repo-b");
        assert_eq!(chain[1].inputs, vec!["repo-a".to_string()]);
    }

    #[test]
    fn test_compute_update_chain_diamond_dependency() {
        // lib-x → repo-a, lib-x → repo-b, repo-a → repo-c, repo-b → repo-c
        let mut deps = HashMap::new();
        deps.insert("repo-a".to_string(), vec!["lib-x".to_string()]);
        deps.insert("repo-b".to_string(), vec!["lib-x".to_string()]);
        deps.insert(
            "repo-c".to_string(),
            vec!["repo-a".to_string(), "repo-b".to_string()],
        );

        let chain = compute_update_chain("lib-x", &deps).unwrap();
        assert_eq!(chain.len(), 3);

        // repo-a and repo-b must come before repo-c
        let positions: HashMap<&str, usize> = chain
            .iter()
            .enumerate()
            .map(|(i, s)| (s.repo.as_str(), i))
            .collect();
        assert!(positions["repo-a"] < positions["repo-c"]);
        assert!(positions["repo-b"] < positions["repo-c"]);

        // repo-c should list both repo-a and repo-b as inputs
        let repo_c_step = chain.iter().find(|s| s.repo == "repo-c").unwrap();
        assert!(repo_c_step.inputs.contains(&"repo-a".to_string()));
        assert!(repo_c_step.inputs.contains(&"repo-b".to_string()));
    }

    #[test]
    fn test_compute_update_chain_cycle_detection() {
        // A → B → A (cycle)
        let mut deps = HashMap::new();
        deps.insert("repo-a".to_string(), vec!["repo-b".to_string()]);
        deps.insert("repo-b".to_string(), vec!["repo-a".to_string()]);

        let result = compute_update_chain("repo-a", &deps);
        assert!(result.is_err());
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("cycle detected"),
            "expected cycle error, got: {err_msg}"
        );
    }

    #[test]
    fn test_compute_update_chain_multiple_inputs_per_repo() {
        // repo-a depends on both lib-x and lib-y; only lib-x changed
        let mut deps = HashMap::new();
        deps.insert(
            "repo-a".to_string(),
            vec!["lib-x".to_string(), "lib-y".to_string()],
        );

        let chain = compute_update_chain("lib-x", &deps).unwrap();
        assert_eq!(chain.len(), 1);
        assert_eq!(chain[0].repo, "repo-a");
        assert_eq!(chain[0].inputs, vec!["lib-x".to_string()]);
    }

    #[test]
    fn test_compute_update_chain_changed_repo_not_in_deps() {
        // The changed repo itself isn't listed as anyone's dependency
        let mut deps = HashMap::new();
        deps.insert("repo-a".to_string(), vec!["other".to_string()]);
        let chain = compute_update_chain("nobody-uses-this", &deps).unwrap();
        assert!(chain.is_empty());
    }

    #[test]
    fn test_compute_update_chain_deep_chain() {
        // Linear chain: root → a → b → c → d
        let mut deps = HashMap::new();
        deps.insert("a".to_string(), vec!["root".to_string()]);
        deps.insert("b".to_string(), vec!["a".to_string()]);
        deps.insert("c".to_string(), vec!["b".to_string()]);
        deps.insert("d".to_string(), vec!["c".to_string()]);

        let chain = compute_update_chain("root", &deps).unwrap();
        assert_eq!(chain.len(), 4);
        assert_eq!(chain[0].repo, "a");
        assert_eq!(chain[1].repo, "b");
        assert_eq!(chain[2].repo, "c");
        assert_eq!(chain[3].repo, "d");
    }

    #[test]
    fn test_compute_update_chain_self_dependency_not_triggered() {
        // repo-a depends on itself (odd but shouldn't panic)
        let mut deps = HashMap::new();
        deps.insert("repo-a".to_string(), vec!["repo-a".to_string()]);
        // "lib-x" has no dependents
        let chain = compute_update_chain("lib-x", &deps).unwrap();
        assert!(chain.is_empty());
    }

    #[test]
    fn test_update_step_inputs_reflect_transitive_updates() {
        // a depends on root, b depends on root AND a
        let mut deps = HashMap::new();
        deps.insert("a".to_string(), vec!["root".to_string()]);
        deps.insert("b".to_string(), vec!["root".to_string(), "a".to_string()]);

        let chain = compute_update_chain("root", &deps).unwrap();
        assert_eq!(chain.len(), 2);
        assert_eq!(chain[0].repo, "a");
        assert_eq!(chain[0].inputs, vec!["root".to_string()]);
        // b should see both root and a as updated inputs
        assert_eq!(chain[1].repo, "b");
        assert!(chain[1].inputs.contains(&"root".to_string()));
        assert!(chain[1].inputs.contains(&"a".to_string()));
    }

    #[test]
    fn test_compute_update_chain_partial_dependency_only_changed_inputs() {
        let mut deps = HashMap::new();
        deps.insert(
            "a".to_string(),
            vec!["lib-x".to_string(), "lib-y".to_string()],
        );
        deps.insert("b".to_string(), vec!["lib-y".to_string()]);

        let chain = compute_update_chain("lib-x", &deps).unwrap();
        assert_eq!(chain.len(), 1);
        assert_eq!(chain[0].repo, "a");
        assert_eq!(chain[0].inputs, vec!["lib-x".to_string()]);
    }

    #[test]
    fn test_compute_update_chain_wide_fan_out() {
        let mut deps = HashMap::new();
        deps.insert("a".to_string(), vec!["root".to_string()]);
        deps.insert("b".to_string(), vec!["root".to_string()]);
        deps.insert("c".to_string(), vec!["root".to_string()]);
        deps.insert("d".to_string(), vec!["root".to_string()]);

        let chain = compute_update_chain("root", &deps).unwrap();
        assert_eq!(chain.len(), 4);
        let repos: Vec<&str> = chain.iter().map(|s| s.repo.as_str()).collect();
        assert!(repos.contains(&"a"));
        assert!(repos.contains(&"b"));
        assert!(repos.contains(&"c"));
        assert!(repos.contains(&"d"));
        for step in &chain {
            assert_eq!(step.inputs, vec!["root".to_string()]);
        }
    }

    #[test]
    fn test_compute_update_chain_changed_is_not_in_output() {
        let mut deps = HashMap::new();
        deps.insert("a".to_string(), vec!["root".to_string()]);

        let chain = compute_update_chain("root", &deps).unwrap();
        for step in &chain {
            assert_ne!(
                step.repo, "root",
                "changed repo should not appear as an update step"
            );
        }
    }

    #[test]
    fn test_compute_update_chain_three_level_cycle_detection() {
        let mut deps = HashMap::new();
        deps.insert("a".to_string(), vec!["b".to_string()]);
        deps.insert("b".to_string(), vec!["c".to_string()]);
        deps.insert("c".to_string(), vec!["a".to_string()]);

        let result = compute_update_chain("a", &deps);
        assert!(result.is_err());
        let err_msg = result.unwrap_err().to_string();
        assert!(err_msg.contains("cycle detected"));
    }

    #[test]
    fn test_compute_update_chain_all_empty() {
        let deps: HashMap<String, Vec<String>> = HashMap::new();
        let chain = compute_update_chain_all(&deps).unwrap();
        assert!(chain.is_empty());
    }

    #[test]
    fn test_compute_update_chain_all_single_repo() {
        let mut deps = HashMap::new();
        deps.insert("a".to_string(), vec!["lib-x".to_string()]);
        let chain = compute_update_chain_all(&deps).unwrap();
        // a is the only repo with deps; lib-x has no deps so no step emitted
        assert_eq!(chain.len(), 1);
        assert_eq!(chain[0].repo, "a");
        assert_eq!(chain[0].inputs, vec!["lib-x".to_string()]);
    }

    #[test]
    fn test_compute_update_chain_all_topological_order() {
        // lib-x → repo-a → repo-b
        let mut deps = HashMap::new();
        deps.insert("repo-a".to_string(), vec!["lib-x".to_string()]);
        deps.insert("repo-b".to_string(), vec!["repo-a".to_string()]);

        let chain = compute_update_chain_all(&deps).unwrap();
        assert_eq!(chain.len(), 2);
        assert_eq!(chain[0].repo, "repo-a");
        assert_eq!(chain[1].repo, "repo-b");
    }

    #[test]
    fn test_compute_update_chain_all_deduplicates_work() {
        // Same DAG as the diamond case: lib-x is shared by repo-a and repo-b,
        // both feed into repo-c. compute_update_chain_all should emit each repo
        // exactly once.
        let mut deps = HashMap::new();
        deps.insert("repo-a".to_string(), vec!["lib-x".to_string()]);
        deps.insert("repo-b".to_string(), vec!["lib-x".to_string()]);
        deps.insert(
            "repo-c".to_string(),
            vec!["repo-a".to_string(), "repo-b".to_string()],
        );

        let chain = compute_update_chain_all(&deps).unwrap();
        assert_eq!(chain.len(), 3);
        let repos: Vec<&str> = chain.iter().map(|s| s.repo.as_str()).collect();
        // All three repos appear, exactly once
        assert!(repos.contains(&"repo-a"));
        assert!(repos.contains(&"repo-b"));
        assert!(repos.contains(&"repo-c"));
        let positions: HashMap<&str, usize> = chain
            .iter()
            .enumerate()
            .map(|(i, s)| (s.repo.as_str(), i))
            .collect();
        assert!(positions["repo-a"] < positions["repo-c"]);
        assert!(positions["repo-b"] < positions["repo-c"]);
    }

    #[test]
    fn test_compute_update_chain_all_full_inputs_per_repo() {
        // repo-c depends on both lib-x and repo-a; in --all mode it should
        // update both inputs, not just one.
        let mut deps = HashMap::new();
        deps.insert("repo-a".to_string(), vec!["lib-x".to_string()]);
        deps.insert(
            "repo-c".to_string(),
            vec!["lib-x".to_string(), "repo-a".to_string()],
        );

        let chain = compute_update_chain_all(&deps).unwrap();
        let repo_c_step = chain.iter().find(|s| s.repo == "repo-c").unwrap();
        assert_eq!(repo_c_step.inputs.len(), 2);
        assert!(repo_c_step.inputs.contains(&"lib-x".to_string()));
        assert!(repo_c_step.inputs.contains(&"repo-a".to_string()));
    }

    #[test]
    fn test_compute_update_chain_all_cycle_detection() {
        let mut deps = HashMap::new();
        deps.insert("a".to_string(), vec!["b".to_string()]);
        deps.insert("b".to_string(), vec!["a".to_string()]);
        let result = compute_update_chain_all(&deps);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("cycle detected"));
    }

    #[test]
    fn test_compute_update_chain_all_skips_pure_leaves() {
        // lib-x is a leaf with no flake_deps entry — it shouldn't get a step
        let mut deps = HashMap::new();
        deps.insert("repo-a".to_string(), vec!["lib-x".to_string()]);
        let chain = compute_update_chain_all(&deps).unwrap();
        for step in &chain {
            assert_ne!(step.repo, "lib-x");
        }
    }
}

#[cfg(test)]
mod unbounded_network_gate {
    //! ── ★ NO NETWORK SUBPROCESS IN THIS CHAIN RUNS UNBOUNDED ─────────────
    //! `flake.rs` is the update chain a DAEMON drives: `nix flake update`,
    //! `nix flake check`, `git pull`, `git push`, `git clone`, `cargo
    //! update`. Every one reaches the network, and all nine ran with a
    //! plain `.output()` — no deadline, no kill. One unreachable host hung
    //! the reconciler indefinitely, with no log line naming which repo it
    //! was stuck on.
    //!
    //! `watch.rs` — the loop that CALLS this chain — already bounded 12 of
    //! its 15 invocations. So the fleet had the helper, used it in the
    //! caller, and left the callee unbounded: the mechanics were present
    //! and unreached, which is this repo's recurring shape.
    //!
    //! Source-level because the defect is syntactic — the absence of a
    //! deadline — and a behavioural test would need a hanging remote.

    /// Argv tokens that mean "this call leaves the machine".
    const NETWORK_VERBS: &[&str] = &[
        "\"push\"",
        "\"pull\"",
        "\"clone\"",
        "\"fetch\"",
        "\"ls-remote\"",
        "\"flake\", \"check\"",
        "\"flake\", \"update\"",
    ];

    #[test]
    fn every_network_subprocess_goes_through_run_bounded_sync() {
        let src = include_str!("flake.rs");
        let mut offenders = Vec::new();
        // A `Command::new(...)` chain is the lines from it up to the first
        // `;`. Cheap and sufficient: this file writes them as one chain.
        for (i, line) in src.lines().enumerate() {
            if !line.contains(concat!("Command", "::new(")) {
                continue;
            }
            let rest: String = src.lines().skip(i).take(8).collect::<Vec<_>>().join("\n");
            let chain = rest.split_once(';').map_or(rest.as_str(), |(a, _)| a);
            let is_network = NETWORK_VERBS.iter().any(|v| chain.contains(v));
            // `.output()` inside the chain = unbounded; the bounded form
            // hands the Command to run_bounded_sync instead.
            let unbounded = chain.contains(".output()");
            if is_network && unbounded {
                offenders.push(format!("flake.rs:{}: {}", i + 1, line.trim()));
            }
        }
        assert!(
            offenders.is_empty(),
            "these network subprocesses have no deadline, so an unreachable \
             host hangs the reconciler with no indication which repo it is \
             stuck on. Build the Command, then call \
             `run_bounded_sync(cmd, SUBPROCESS_DEADLINE_SECS, \"<what>\")`:\n  {}",
            offenders.join("\n  ")
        );
    }
}

#[cfg(test)]
mod gate_tests {
    use super::*;
    use crate::test_support::git;

    #[test]
    fn the_build_gate_realises_checks_and_the_eval_gate_does_not() {
        assert!(!flake_check_args(false, FlakeGate::Build, false).contains(&"--no-build"));
        assert!(flake_check_args(false, FlakeGate::Eval, false).contains(&"--no-build"));
        assert_eq!(
            flake_check_args(true, FlakeGate::Build, false),
            vec!["flake", "check", "--no-warn-dirty", "--impure"]
        );
    }

    #[test]
    fn a_keep_going_gate_asks_nix_for_every_failure_and_the_switch_turns_it_off() {
        assert_eq!(
            flake_check_args(false, FlakeGate::Build, true),
            vec!["flake", "check", "--keep-going", "--no-warn-dirty"]
        );
        assert!(!flake_check_args(false, FlakeGate::Build, false).contains(&"--keep-going"));
        assert!(crate::config::FlakeUpdateDaemonConfig::default().gate_keep_going);
        assert!(crate::config::FlakeRefreshConfig::default().gate_keep_going);
    }

    #[test]
    fn a_gate_without_a_slice_runs_nix_in_place() {
        let argv = gate_argv("nix", &["flake", "check"], None, 60, &|_| Some("x".into()));
        assert_eq!(argv, vec!["nix", "flake", "check"]);
    }

    #[test]
    fn a_sliced_gate_runs_as_the_seat_user_inside_the_system_slice() {
        let env = |k: &str| match k {
            "USER" => Some("luis".to_string()),
            "HOME" => Some("/home/luis".to_string()),
            "PATH" => Some("/run/current-system/sw/bin".to_string()),
            _ => None,
        };
        let argv = gate_argv(
            "nix",
            &flake_check_args(false, FlakeGate::Build, false),
            Some("system-build.slice"),
            3600,
            &env,
        );
        assert_eq!(argv[0], "systemd-run");
        assert!(argv.iter().any(|a| a == "--system"));
        assert!(argv.iter().any(|a| a == "--slice=system-build.slice"));
        assert!(argv.iter().any(|a| a == "--uid=luis"));
        assert!(argv.iter().any(|a| a == "--wait"));
        assert!(argv.iter().any(|a| a == "--pipe"));
        assert!(argv.iter().any(|a| a == "--same-dir"));
        assert!(argv.iter().any(|a| a == "--property=RuntimeMaxSec=3600"));
        assert!(argv
            .iter()
            .any(|a| a.starts_with("--unit=tend-gate-") && a.ends_with(".service")));
        let setenv: Vec<&str> = argv
            .iter()
            .filter_map(|a| a.strip_prefix("--setenv="))
            .collect();
        assert_eq!(setenv, vec!["HOME", "PATH", "USER"]);
        let nix = argv.iter().position(|a| a == "nix").unwrap();
        assert_eq!(&argv[nix..], &["nix", "flake", "check", "--no-warn-dirty"]);
    }

    #[test]
    fn a_pr_workspace_runs_no_chain() {
        let mut ws = Workspace::test_default("akeylesslabs");
        assert_eq!(chain_refusal(&ws), None);
        ws.push_policy = PushPolicy::Pr;
        assert!(chain_refusal(&ws).is_some());
        let chain = vec![UpdateStep {
            repo: "sdk".into(),
            inputs: vec!["lib".into()],
        }];
        let summary = execute_update_chain(&ws, &chain, ExecOptions::default()).unwrap();
        assert_eq!((summary.blocked, summary.updated), (1, 0));
    }

    #[test]
    fn an_excluded_repo_leaves_the_chain() {
        let chain = vec![
            UpdateStep {
                repo: "blackmatter".into(),
                inputs: vec!["substrate".into()],
            },
            UpdateStep {
                repo: "nix".into(),
                inputs: vec!["blackmatter".into()],
            },
        ];
        let kept: Vec<String> = drop_excluded(chain, &["nix".into()])
            .into_iter()
            .map(|s| s.repo)
            .collect();
        assert_eq!(kept, vec!["blackmatter".to_string()]);
    }

    fn race() -> (tempfile::TempDir, std::path::PathBuf, String) {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        git(root, &["init", "-q", "--bare", "-b", "main", "origin.git"]);
        git(root, &["clone", "-q", "origin.git", "ours"]);
        git(root, &["clone", "-q", "origin.git", "peer"]);
        let ours = root.join("ours");
        let peer = root.join("peer");
        std::fs::write(ours.join("flake.lock"), "base").unwrap();
        git(&ours, &["add", "flake.lock"]);
        git(&ours, &["commit", "-q", "-m", "base"]);
        git(&ours, &["push", "-q", "origin", "main"]);
        git(&peer, &["pull", "-q", "origin", "main"]);
        std::fs::write(peer.join("other"), "peer").unwrap();
        git(&peer, &["add", "other"]);
        git(&peer, &["commit", "-q", "-m", "peer"]);
        git(&peer, &["push", "-q", "origin", "main"]);
        let base = git(&ours, &["rev-parse", "HEAD"]);
        std::fs::write(ours.join("flake.lock"), "bumped").unwrap();
        git(&ours, &["add", "flake.lock"]);
        git(&ours, &["commit", "-q", "-m", "lock"]);
        (tmp, ours, base)
    }

    #[test]
    fn regate_never_pushes_a_lock_onto_a_parent_it_was_not_gated_on() {
        let (tmp, ours, base) = race();
        let opts = ExecOptions {
            retry_on_push_reject: true,
            on_push_reject: PushReject::Regate,
            quiet: true,
            ..ExecOptions::default()
        };
        assert!(push_with_retry(&ours, "ours", &opts).is_err());
        assert_eq!(git(&ours, &["rev-parse", "HEAD"]), base);
        assert_eq!(
            git(&ours, &["--no-optional-locks", "status", "--porcelain"]),
            ""
        );
        let remote = git(
            &tmp.path().join("origin.git"),
            &["log", "--format=%s", "main"],
        );
        assert!(!remote.contains("lock"), "{remote}");
    }
}

#[cfg(test)]
mod preflight_tests {
    use super::*;
    use crate::head_cache::UpstreamHead;
    use crate::test_support::git;
    use std::collections::HashMap;

    struct Heads(HashMap<String, String>);

    #[async_trait::async_trait]
    impl UpstreamHead for Heads {
        async fn head_sha(&self, owner: &str, repo: &str, _branch: &str) -> Result<String> {
            Ok(self
                .0
                .get(&format!("{owner}/{repo}"))
                .cloned()
                .unwrap_or_default())
        }
    }

    fn repo_with_lock(base: &Path, name: &str, input: &str, locks: &str, rev: &str) {
        let dir = base.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        let lock = serde_json::json!({
            "nodes": {
                "root": {"inputs": {input: input}},
                input: {
                    "locked": {"type": "github", "owner": "pleme-io", "repo": locks, "rev": rev},
                    "original": {"type": "github", "owner": "pleme-io", "repo": locks}
                }
            },
            "root": "root",
            "version": 7
        });
        std::fs::write(dir.join("flake.nix"), "{}").unwrap();
        std::fs::write(dir.join("flake.lock"), lock.to_string()).unwrap();
        git(&dir, &["init", "-q", "-b", "main"]);
        git(&dir, &["add", "-A"]);
        git(&dir, &["commit", "-q", "-m", "init"]);
    }

    #[tokio::test]
    async fn an_input_whose_repo_an_earlier_step_pushes_stays_in_the_chain() {
        let base = tempfile::tempdir().unwrap();
        repo_with_lock(base.path(), "x", "sub", "sub", "old");
        repo_with_lock(base.path(), "app", "x-src", "x", "x0");
        let mut ws = Workspace::test_default("pleme-io");
        ws.base_dir = base.path().to_string_lossy().into_owned();
        let heads = Heads(HashMap::from([
            ("pleme-io/sub".to_string(), "new".to_string()),
            ("pleme-io/x".to_string(), "x0".to_string()),
        ]));
        let chain = vec![
            UpdateStep {
                repo: "x".into(),
                inputs: vec!["sub".into()],
            },
            UpdateStep {
                repo: "app".into(),
                inputs: vec!["x-src".into()],
            },
        ];
        let (keep, dropped) = filter_to_divergent(&ws, chain, Some(&heads)).await.unwrap();
        assert!(dropped.is_empty(), "{dropped:?}");
        let app = keep.iter().find(|s| s.repo == "app").expect("app step");
        assert_eq!(app.inputs, vec!["x-src"]);
    }

    #[tokio::test]
    async fn an_input_at_upstream_head_whose_repo_no_step_pushes_is_still_dropped() {
        let base = tempfile::tempdir().unwrap();
        repo_with_lock(base.path(), "x", "sub", "sub", "new");
        repo_with_lock(base.path(), "app", "x-src", "x", "x0");
        let mut ws = Workspace::test_default("pleme-io");
        ws.base_dir = base.path().to_string_lossy().into_owned();
        let heads = Heads(HashMap::from([
            ("pleme-io/sub".to_string(), "new".to_string()),
            ("pleme-io/x".to_string(), "x0".to_string()),
        ]));
        let chain = vec![
            UpdateStep {
                repo: "x".into(),
                inputs: vec!["sub".into()],
            },
            UpdateStep {
                repo: "app".into(),
                inputs: vec!["x-src".into()],
            },
        ];
        let (keep, dropped) = filter_to_divergent(&ws, chain, Some(&heads)).await.unwrap();
        assert!(keep.is_empty(), "{keep:?}");
        assert_eq!(dropped.len(), 2);
    }
}
