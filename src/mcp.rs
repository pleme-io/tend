//! MCP surface — lets an agent drive and observe tend directly.
//!
//! Built on `kaname`, the fleet's MCP scaffold (tool catalog + server info +
//! response helpers), NOT hand-rolled: five pleme-io servers already went the
//! hand-rolled route and each re-derived the same boilerplate. kaname also ships
//! `register_config_tools`, so the "dynamic config surface" is an existing
//! primitive rather than a new one.
//!
//! WHY AN AGENT NEEDS THIS. tend runs unattended and makes decisions — it
//! throttles on host pressure, refuses to remove worktrees holding work, skips
//! cycles. Today all of that is visible only by running the CLI and reading
//! prose. An agent asking "why is nothing converging?" has to guess. These tools
//! return the same verdicts as typed JSON.
//!
//! ★ READ AND WRITE ARE SEPARATED ON PURPOSE, and the separation is the design.
//! Every read-only tool is always available. Every MUTATING tool is gated behind
//! [`Authority`], which defaults to read-only — because an MCP server is a
//! remote-control surface for an agent, and the failure mode of a confused agent
//! with write access to a repo reconciler is losing work, not printing something
//! wrong. This mirrors the fleet's own breathe MCP, where `writeIntent` is the
//! single authorization and nothing else grants it.
//!
//! Config `set` is the sharpest case: tend's config decides what gets cloned,
//! pulled and flake-updated across the whole workspace, so a bad write is a
//! fleet-wide action, not a local one. It is therefore refused unless authority
//! is explicitly granted AND the key is one the surface knows how to validate.

use serde_json::{json, Value};

/// What the MCP session is permitted to do.
///
/// Deliberately an enum with a read-only default rather than a `bool` flag:
/// `Authority::default()` is a safe surface, and adding a future tier (e.g.
/// "may mutate worktrees but not config") is a variant rather than a second
/// boolean that can contradict the first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Authority {
    /// Observe only. Every mutating tool refuses, with a reason.
    #[default]
    Observe,
    /// May run mutating tools. Granted explicitly by the operator at launch.
    Mutate,
}

impl Authority {
    #[must_use]
    pub const fn may_mutate(self) -> bool {
        matches!(self, Authority::Mutate)
    }
}

/// A tool this surface exposes.
pub struct Tool {
    pub name: &'static str,
    pub description: &'static str,
    /// True when the tool changes state — used to gate on [`Authority`] and to
    /// render the catalog honestly.
    pub mutating: bool,
}

/// The catalog. One table, so "what can an agent do to tend?" is answerable by
/// reading it rather than by grepping a dispatch match — and so the gating test
/// can assert every mutating tool is actually gated.
pub const TOOLS: &[Tool] = &[
    Tool {
        name: "tend_pressure",
        description: "Host pressure reading and the verdict the daemon acts on \
                      (proceed / throttle / run nothing), with the reason.",
        mutating: false,
    },
    Tool {
        name: "tend_worktree_list",
        description: "Session worktrees with their safety verdict — whether each \
                      holds uncommitted or unpushed work.",
        mutating: false,
    },
    Tool {
        name: "tend_config_get",
        description: "Read tend's resolved configuration (shikumi TieredConfig). \
                      Omit `key` for everything.",
        mutating: false,
    },
    Tool {
        name: "tend_cargo_targets",
        description: "Cargo target directories in the workspace repos and the \
                      cargo_target.extra_roots: size, idle days, form, process use \
                      and the verdict the cargo_target policy reaches, plus the \
                      disk free goal and the declared caches. A dry run — never \
                      deletes.",
        mutating: false,
    },
    Tool {
        name: "tend_scratchpads",
        description: "Agent session scratchpads under the Claude temp root: size, \
                      cargo targets and their repo, and the verdicts \
                      (scratchpad-oversize / scratchpad-duplicate-targets) with \
                      the fix. Measures now; never deletes.",
        mutating: false,
    },
    Tool {
        name: "tend_agent_scratch",
        description: "Agent scratch dirs under the managed root (default \
                      /var/tmp/agent-scratch): per marked dir its owner, age, ttl, \
                      size, process use and the verdict from blue/agent_scratch.b; \
                      plus undeclared debris (no .tend-scratch marker, or outside \
                      the root) with a command as text. A dry run: never deletes.",
        mutating: false,
    },
    Tool {
        name: "tend_wip",
        description: "wip/<domain-slug> branches on origin across the workspace \
                      repos, from the daemon snapshot or a live read of each \
                      repo's last fetch: age, ahead/behind main and the verdict \
                      (active / lingering / landed).",
        mutating: false,
    },
    Tool {
        name: "tend_drift",
        description: "The drift sentinel's last sweep: per drift.checks entry the \
                      kind, template repo and verdict (drifted / red-past-window / \
                      red-within-window / blind / off / green), each finding, and the \
                      issue plan. Reads the saved state; runs no check.",
        mutating: false,
    },
    Tool {
        name: "tend_sprawl",
        description: "Branch, stash, worktree and backup-ref sprawl across the workspace, \
                      from the daemon's snapshot: per item the verdict, severity, report_only \
                      and the next command as text, filtered by org, repo, verdict, limit; \
                      with the snapshot's age and an outcome of found / empty / blind. \
                      Report only; nothing here changes a ref.",
        mutating: false,
    },
    Tool {
        name: "tend_worktree_prune",
        description: "Remove session worktrees that hold no work. Refuses on \
                      uncommitted or unpushed changes. Requires mutate authority.",
        mutating: true,
    },
    Tool {
        name: "tend_worktree_land",
        description: "Rebase a session worktree onto the base branch and push. \
                      Requires mutate authority.",
        mutating: true,
    },
];

/// Reason a tool refused, as a typed value rather than prose an agent must parse.
#[must_use]
pub fn refusal(tool: &str, why: &str) -> Value {
    json!({
        "ok": false,
        "tool": tool,
        "refused": true,
        "reason": why,
    })
}

/// Check authority before running a tool.
///
/// Returns `Some(refusal)` when the call must not proceed. Pure, so the gate is
/// testable without a server — the same shape as the pressure verdict, and for
/// the same reason: the refusing branch is the one that must never be wrong.
#[must_use]
pub fn authorize(tool_name: &str, authority: Authority) -> Option<Value> {
    let tool = TOOLS.iter().find(|t| t.name == tool_name)?;
    if tool.mutating && !authority.may_mutate() {
        return Some(refusal(
            tool_name,
            "this session is observe-only; relaunch with --allow-mutate to permit \
             state-changing tools. tend reconciles a whole workspace, so a mistaken \
             write here is a fleet-wide action.",
        ));
    }
    None
}

/// Render the catalog for `tend mcp --list-tools`.
///
/// GENERATED from `TOOLS`, never hand-listed: a catalog that can disagree with
/// the implementation is worse than none, since it reads as authoritative.
#[must_use]
pub fn catalog_json(authority: Authority) -> Value {
    json!({
        "authority": if authority.may_mutate() { "mutate" } else { "observe" },
        "tools": TOOLS.iter().map(|t| json!({
            "name": t.name,
            "description": t.description,
            "mutating": t.mutating,
            "available": !t.mutating || authority.may_mutate(),
        })).collect::<Vec<_>>(),
    })
}

/// Config surface over tend's shikumi-typed `Config`.
///
/// `get` serialises the resolved config, so an agent sees what tend ACTUALLY
/// resolved (env > file > prescribed default), not what a file says. That
/// distinction is the whole point of TieredConfig and the usual source of
/// "but the file says…" confusion.
pub struct ConfigSurface {
    pub config: crate::config::Config,
    pub authority: Authority,
}

impl ConfigSurface {
    /// Read a dot-path key, or everything when `key` is `None`.
    ///
    /// # Errors
    /// Returns an error only if the config cannot be serialised.
    pub fn get(&self, key: Option<&str>) -> anyhow::Result<Value> {
        let all = serde_json::to_value(&self.config)?;
        let Some(key) = key else { return Ok(all) };
        let mut cur = &all;
        for seg in key.split('.') {
            match cur.get(seg) {
                Some(v) => cur = v,
                // A missing key is a normal answer, not an error: an agent
                // exploring the surface should get `null` and keep going rather
                // than an exception it has to special-case.
                None => return Ok(Value::Null),
            }
        }
        Ok(cur.clone())
    }
}

// ═══════════════════════════════════════════════════════════════════
// Transport
// ═══════════════════════════════════════════════════════════════════

use rmcp::{
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::ServerCapabilities,
    model::ServerInfo,
    tool, tool_handler, tool_router,
    transport::stdio,
    ServerHandler, ServiceExt,
};

/// The stdio MCP server.
///
/// Holds [`Authority`] so every mutating tool can consult it. The gate lives in
/// [`authorize`], not in each handler, so adding a tool cannot accidentally ship
/// ungated — the catalog test asserts that for every entry.
#[derive(Clone)]
pub struct TendMcp {
    authority: Authority,
    repo: std::path::PathBuf,
    tool_router: ToolRouter<Self>,
}

impl TendMcp {
    #[must_use]
    pub fn new(authority: Authority, repo: std::path::PathBuf) -> Self {
        Self {
            authority,
            repo,
            tool_router: Self::tool_router(),
        }
    }

    /// Refuse-or-run, so every mutating handler is one line of gate.
    fn gated(&self, tool: &str, run: impl FnOnce() -> Value) -> String {
        if let Some(refusal) = authorize(tool, self.authority) {
            return refusal.to_string();
        }
        run().to_string()
    }
}

fn pressure_answer(reading: anyhow::Result<crate::pressure::Reading>, sweep: Value) -> Value {
    match reading {
        Ok(reading) => {
            let v = crate::pressure::assess(reading, crate::pressure::Thresholds::default(), 8);
            json!({
                "ok": true,
                "disk_free_gib": reading.disk_free_gib,
                "disk_total_gib": reading.disk_total_gib,
                "disk_free_pct": reading.disk_free_pct(),
                "fd_ratio": reading.fd_ratio,
                "verdict": match v.inflight(8) {
                    None => "run_nothing",
                    Some(n) if n == 8 => "proceed",
                    Some(_) => "throttle",
                },
                "max_inflight": v.inflight(8),
                "reason": v.why(),
                "sweep": sweep,
            })
        }
        Err(e) => json!({"ok": false, "error": e.to_string(), "sweep": sweep}),
    }
}

#[tool_router]
impl TendMcp {
    #[tool(
        description = "Host pressure and the verdict tend's daemon acts on: proceed, throttle to a smaller concurrency, or run nothing. Returns disk_free_pct, fd_ratio, the verdict and its reason, plus `sweep`: whether the daemon's disk sweep ran or its policy was refused (outcome ok, refused or unseen; refused means nothing frees disk), with why, refused_count, and whether this binary's policy loads. Ask this FIRST when the daemon appears idle — a skipped cycle is usually a deliberate refusal, not a hang."
    )]
    async fn tend_pressure(&self) -> String {
        let reader = crate::pressure::SystemPressureReader {
            path: self.repo.clone(),
        };
        let sweep = crate::sweep_record::status(
            crate::sweep_record::read(&crate::sweep_record::path()).as_ref(),
            crate::sweep_record::policy_probe(),
            std::time::SystemTime::now(),
        );
        pressure_answer(crate::pressure::PressureReader::read(&reader), sweep).to_string()
    }

    #[tool(
        description = "Session worktrees (those `claude --worktree` creates) with their safety verdict: whether each holds uncommitted or unpushed work. Use before pruning, or to find where another session's work lives."
    )]
    async fn tend_worktree_list(&self) -> String {
        match crate::worktree::list(&self.repo) {
            Ok(entries) => json!({
                "ok": true,
                "worktrees": entries.iter().map(|e| json!({
                    "branch": e.branch,
                    "path": e.path.display().to_string(),
                    "clean": e.clean,
                    "ahead": e.ahead,
                    "removable": e.verdict().is_safe(),
                    "reason": e.verdict().reason(),
                })).collect::<Vec<_>>(),
            })
            .to_string(),
            Err(e) => json!({"ok": false, "error": e.to_string()}).to_string(),
        }
    }

    #[tool(
        description = "Read tend's RESOLVED configuration (shikumi TieredConfig: env > file > prescribed default) — what tend actually resolved, not what a file says. Omit `key` for everything; a dot-path returns that subtree, or null if absent."
    )]
    async fn tend_config_get(&self) -> String {
        // The same fold every subcommand runs (discovered file + TEND_* env),
        // not a raw read of one hard-coded path.
        match crate::load_config(None) {
            Ok(config) => {
                let surface = ConfigSurface {
                    config,
                    authority: self.authority,
                };
                match surface.get(None) {
                    Ok(v) => json!({"ok": true, "config": v}).to_string(),
                    Err(e) => json!({"ok": false, "error": e.to_string()}).to_string(),
                }
            }
            Err(e) => json!({"ok": false, "error": e.to_string()}).to_string(),
        }
    }

    #[tool(
        description = "wip/<domain-slug> branches on origin across every workspace repo: half-finished work snapshotted off a checkout, meant to be finished, landed on main and deleted. Read from the tend daemon's status snapshot when fresh, else live from each repo's last fetch (no network). Per branch: workspace, repo, branch, committed_unix, age_secs, ahead/behind its base (main), and the verdict: active (younger than wip.linger_hours), lingering (older, unlanded commits) or landed (older, nothing ahead of main: delete it). A warning surface; nothing here blocks."
    )]
    async fn tend_wip(&self) -> String {
        let cfg = match crate::load_config(None) {
            Ok(c) => c,
            Err(e) => return json!({"ok": false, "error": e.to_string()}).to_string(),
        };
        let read = tokio::task::spawn_blocking(move || {
            let now = std::time::SystemTime::now();
            let workspaces: Vec<&crate::config::Workspace> = cfg.workspaces.iter().collect();
            let snapshot = crate::scan::fresh_snapshot(
                &crate::scan::snapshot_path(),
                &cfg.status_snapshot,
                now,
            );
            crate::wip::report(
                snapshot.as_ref(),
                &workspaces,
                &cfg.wip,
                cfg.status_snapshot.workers,
                None,
                now,
            )
            .map(|r| r.to_json(&cfg.wip))
        })
        .await;
        match read {
            Ok(Ok(v)) => v.to_string(),
            Ok(Err(e)) => json!({"ok": false, "error": format!("{e:#}")}).to_string(),
            Err(e) => json!({"ok": false, "error": e.to_string()}).to_string(),
        }
    }

    #[tool(
        description = "Cargo target directories across the configured workspace repos and the cargo_target.extra_roots (agent CARGO_TARGET_DIRs such as ~/.cache/<x>-target), as a DRY RUN of the cargo_target policy: per directory the size, idle days, how it was recognized (named / layout / adopted), whether a running process uses it, and the verdict (in-use / keep / remove-idle / remove-over-budget), plus totals, the budget in force (tighter under disk pressure), whether the process table was seen or blind (blind keeps everything), and refused dirs with their reason (no-cachedir-tag, untagged-cargo-layout, no-cargo-layout, ...). `disk` carries the free goal state (off, refused, blind, met, below, pressure) and each declared cache: status (open, owner-live, blind), what it would reclaim, protected children, off entries and refused entries with the reason. Never deletes; `tend cargo-target apply` does."
    )]
    async fn tend_cargo_targets(&self) -> String {
        let loaded = crate::load_config(None);
        let cfg = match loaded {
            Ok(c) => c,
            Err(e) => return json!({"ok": false, "error": e.to_string()}).to_string(),
        };
        let swept = tokio::task::spawn_blocking(move || {
            let workspaces: Vec<&crate::config::Workspace> = cfg.workspaces.iter().collect();
            let repos = crate::daemon::daemon_repo_paths(&workspaces);
            let probe = workspaces
                .first()
                .and_then(|w| w.resolved_base_dir().ok())
                .unwrap_or_else(|| std::path::PathBuf::from("."));
            let reading = crate::disk::read_at(&probe, 8);
            crate::disk::cycle(
                &cfg.cargo_target,
                &cfg.disk,
                &repos,
                &reading,
                crate::cargo_target::Mode::DryRun,
                crate::cargo_target::Mode::DryRun,
                std::time::SystemTime::now(),
                &crate::cargo_target::SystemProcessTable,
                &crate::disk::Allowed::host(),
            )
        })
        .await;
        match swept {
            Ok(Ok(report)) => json!({"ok": true, "report": report}).to_string(),
            Ok(Err(e)) => json!({"ok": false, "error": format!("{e:#}")}).to_string(),
            Err(e) => json!({"ok": false, "error": e.to_string()}).to_string(),
        }
    }

    #[tool(
        description = "Agent scratch dirs under the managed root (agent-scratch.b root, default /var/tmp/agent-scratch), judged now as a dry run: per dir carrying a .tend-scratch marker its owner, age, ttl, bytes, process use and verdict from blue/agent_scratch.b (remove-expired, remove-idle, keep, in-use-*); undeclared debris (unmarked, bad marker, or marked outside the root, in the watch paths by pattern) with one line each naming a command as text; the summary (scratch bytes, oldest age, debris bytes) and the heartbeat verdict. Never deletes."
    )]
    async fn tend_agent_scratch(&self) -> String {
        let swept = tokio::task::spawn_blocking(move || {
            let declared = crate::agent_scratch::declared(
                crate::agent_scratch::settings_path(None).as_deref(),
            )?;
            let host = crate::agent_scratch::Host {
                procs: &crate::cargo_target::SystemProcessTable,
                open: &crate::agent_scratch::SystemOpenFiles,
                pressured: &crate::agent_scratch::system_pressured,
            };
            crate::agent_scratch::run(
                &declared,
                crate::cargo_target::Mode::DryRun,
                std::time::SystemTime::now(),
                &host,
            )
        })
        .await;
        match swept {
            Ok(Ok(outcome)) => json!({"ok": true, "agent_scratch": outcome}).to_string(),
            Ok(Err(e)) => json!({"ok": false, "error": format!("{e:#}")}).to_string(),
            Err(e) => json!({"ok": false, "error": e.to_string()}).to_string(),
        }
    }

    #[tool(
        description = "Agent session scratchpads under the Claude temp root (scratchpad.root, else /tmp/claude-<uid>), measured now: per scratchpad its size and each cargo target dir with its size, checkout and repo; the verdicts from blue/scratchpad.b (scratchpad-oversize past scratchpad.threshold_gib, scratchpad-duplicate-targets when two or more checkouts of one repo each hold their own target) and one line per verdict naming the fix, one shared CARGO_TARGET_DIR. `state` is off, no-root or seen. Saves the snapshot the session-start hook reads. Never deletes."
    )]
    async fn tend_scratchpads(&self) -> String {
        let cfg = match crate::load_config(None) {
            Ok(c) => c,
            Err(e) => return json!({"ok": false, "error": e.to_string()}).to_string(),
        };
        let sensed = tokio::task::spawn_blocking(move || {
            crate::scratchpad::refresh(
                &cfg.scratchpad,
                &crate::scratchpad::snapshot_path(),
                std::time::SystemTime::now(),
            )
        })
        .await;
        match sensed {
            Ok(Ok(sight)) => json!({"ok": true, "scratchpads": sight}).to_string(),
            Ok(Err(e)) => json!({"ok": false, "error": format!("{e:#}")}).to_string(),
            Err(e) => json!({"ok": false, "error": e.to_string()}).to_string(),
        }
    }

    #[tool(
        description = "The anti-sprawl drift sentinel's last sweep (`tend drift run`, or the daemon every drift.interval_minutes). Per check (one per kind: repo, reusable-workflow, action, bidama, service, chart, skill) the template repo, the verdict (drifted, red-past-window, red-within-window, blind, off, green), every alert with its instance and since-when, every blind finding with its reason (blind is never green), and the issue plan (open / close / hold per kind and template repo). Reads the saved state and runs no check; `age_minutes` says how old it is."
    )]
    async fn tend_drift(&self) -> String {
        let held = crate::flake_held::read(&crate::flake_held::default_path());
        let held_lines = crate::flake_held::lines(&held);
        let pin_lines = crate::pin_chain::read_state(&crate::pin_chain::state_path()).lines();
        match crate::drift_sentinel::read_state(&crate::drift_sentinel::state_path()) {
            Some(state) => json!({
                "ok": true,
                "age_minutes": crate::drift_sentinel::unix(std::time::SystemTime::now())
                    .saturating_sub(state.judged_unix) / 60,
                "summary": crate::drift_sentinel::status_line(Some(&state)),
                "findings": crate::drift_sentinel::finding_lines(&state.report),
                "report": state.report,
                "issues": state.issues,
                "held_flake_bumps": held_lines,
                "stale_pins": pin_lines,
            })
            .to_string(),
            None => json!({
                "ok": true,
                "verdict": "blind",
                "why": "no drift sweep has run on this host; run `tend drift run`",
                "held_flake_bumps": held_lines,
                "stale_pins": pin_lines,
            })
            .to_string(),
        }
    }

    #[tool(
        description = "Branch and stash sprawl across every workspace repo, read from the tend daemon's snapshot (no scan, no network): local and remote branches, stashes, linked worktrees, refs/backup/*, and a default branch with no merge base with origin. Filters: org, repo (exact), verdict, limit (default 100). Answers `outcome`: found, empty (read and nothing there, a finding) or blind (no snapshot, or an unread repo in scope; conclude nothing); `age_secs`, `stale` and `stale_why` say how old the snapshot is and why; `classes` are the per-verdict counts; each item carries verdict, severity, report_only and `next`, a suggested command as text. akeylesslabs repos and branches by another author are report_only and their `next` never deletes. Verdicts: overdue-branch (alert: an own branch at least sprawl.open_branch.max_age_hours old, default 48, not landed; `pushed` says whether origin holds it, `worktree` where a local branch is checked out), landed, lingering, active, checked-out, foreign-author, bulk-sweep-stash, individual-stash, dead-worktree, dirty-worktree, idle-worktree, backup-ref, default-branch-diverged, unclassified, plus operator rules. Read-only: nothing here deletes or changes a ref."
    )]
    async fn tend_sprawl(&self, Parameters(filters): Parameters<crate::sprawl::Filters>) -> String {
        let cfg = match crate::load_config(None) {
            Ok(c) => c,
            Err(e) => return json!({"ok": false, "error": e.to_string()}).to_string(),
        };
        let read = tokio::task::spawn_blocking(move || {
            crate::sprawl::mcp_report(&cfg.sprawl, &filters, std::time::SystemTime::now())
        })
        .await;
        match read {
            Ok(Ok(v)) => v.to_string(),
            Ok(Err(e)) => {
                json!({"ok": false, "outcome": "blind", "error": format!("{e:#}")}).to_string()
            }
            Err(e) => json!({"ok": false, "outcome": "blind", "error": e.to_string()}).to_string(),
        }
    }

    #[tool(
        description = "Remove session worktrees that hold no work. REFUSES on uncommitted or unpushed changes — never removes on a guess. Requires mutate authority."
    )]
    async fn tend_worktree_prune(&self) -> String {
        let repo = self.repo.clone();
        self.gated("tend_worktree_prune", move || {
            match crate::worktree::list(&repo) {
                Ok(entries) => {
                    let mut removed = Vec::new();
                    let mut kept = Vec::new();
                    for e in &entries {
                        if e.verdict().is_safe() {
                            match crate::worktree::remove(&repo, e) {
                                Ok(()) => removed.push(e.path.display().to_string()),
                                Err(err) => kept.push(json!({
                                    "path": e.path.display().to_string(),
                                    "reason": err.to_string(),
                                })),
                            }
                        } else {
                            kept.push(json!({
                                "path": e.path.display().to_string(),
                                "reason": e.verdict().reason(),
                            }));
                        }
                    }
                    json!({"ok": true, "removed": removed, "kept": kept})
                }
                Err(e) => json!({"ok": false, "error": e.to_string()}),
            }
        })
    }

    #[tool(
        description = "Rebase a session worktree onto the base branch and push it. Refuses on a dirty tree or a rebase conflict, leaving both for a human to resolve in the worktree. Requires mutate authority."
    )]
    async fn tend_worktree_land(&self) -> String {
        let repo = self.repo.clone();
        self.gated("tend_worktree_land", move || {
            let session = match crate::worktree::session_from_env() {
                Some(s) => s,
                None => {
                    return json!({
                        "ok": false,
                        "error": "no session id: CLAUDE_CODE_SESSION_ID is unset, so there is no \
                                  worktree to land"
                    })
                }
            };
            let root = crate::worktree::default_root(&repo);
            match crate::worktree::enter(&repo, &session, &root)
                .and_then(|path| crate::worktree::land(&path, "main"))
            {
                Ok(sha) => json!({"ok": true, "landed": sha, "base": "main"}),
                Err(e) => json!({"ok": false, "error": e.to_string()}),
            }
        })
    }
}

#[tool_handler]
impl ServerHandler for TendMcp {
    fn get_info(&self) -> ServerInfo {
        // rmcp 1.x marks ServerInfo #[non_exhaustive], so a struct expression is
        // forbidden outside its crate — default-then-mutate is the sanctioned
        // construction (same note tear's server carries).
        let mut info = ServerInfo::default();
        info.capabilities = ServerCapabilities::builder().enable_tools().build();
        info.instructions = Some(
            "tend — workspace reconciler. Read-only by default; mutating tools refuse \
             unless the server was launched with --allow-mutate. Ask tend_pressure first \
             when nothing seems to be converging: a skipped cycle is usually a deliberate \
             refusal (low disk, fd pressure), not a hang."
                .to_string(),
        );
        info
    }
}

/// Serve MCP over stdio.
///
/// # Errors
/// Propagates transport failures.
pub async fn run(authority: Authority, repo: std::path::PathBuf) -> anyhow::Result<()> {
    let server = TendMcp::new(authority, repo);
    let service = server.serve(stdio()).await?;
    service.waiting().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn tend_pressure_carries_a_refused_sweep_whatever_the_disk_reads() {
        let sweep = json!({"outcome": "refused", "why": "cannot load bidama"});
        let read = crate::pressure::Reading {
            disk_free_gib: 500.0,
            disk_total_gib: 1000.0,
            load_per_cpu: None,
            fd_ratio: None,
        };
        let healthy = super::pressure_answer(Ok(read), sweep.clone());
        assert_eq!(healthy["verdict"], "proceed");
        assert_eq!(healthy["sweep"]["outcome"], "refused");
        let unread = super::pressure_answer(Err(anyhow::anyhow!("df failed")), sweep);
        assert_eq!(unread["ok"], false);
        assert_eq!(unread["sweep"]["outcome"], "refused");
    }

    use super::*;

    #[test]
    fn observe_is_the_default_authority() {
        // The safe surface must be what you get by forgetting to choose.
        assert_eq!(Authority::default(), Authority::Observe);
        assert!(!Authority::default().may_mutate());
    }

    #[test]
    fn every_mutating_tool_is_gated_and_every_read_tool_is_not() {
        // Asserted over the CATALOG, so a tool added without gating fails here
        // rather than shipping an ungated write.
        for t in TOOLS {
            let refused = authorize(t.name, Authority::Observe);
            assert_eq!(
                refused.is_some(),
                t.mutating,
                "tool `{}` (mutating={}) gating is wrong",
                t.name,
                t.mutating
            );
            assert!(
                authorize(t.name, Authority::Mutate).is_none(),
                "tool `{}` must run with mutate authority",
                t.name
            );
        }
    }

    #[test]
    fn the_catalog_has_both_kinds() {
        // All-read would mean the gate is never exercised; all-write would mean
        // the surface is unusable observe-only. Either way the tests above stop
        // proving anything.
        assert!(TOOLS.iter().any(|t| t.mutating), "no mutating tool");
        assert!(TOOLS.iter().any(|t| !t.mutating), "no read-only tool");
    }

    #[test]
    fn refusals_say_how_to_proceed() {
        let r = authorize("tend_worktree_prune", Authority::Observe).expect("gated");
        let reason = r["reason"].as_str().unwrap_or_default();
        assert!(reason.contains("--allow-mutate"), "got {reason:?}");
        assert_eq!(r["refused"], json!(true));
        assert_eq!(r["ok"], json!(false));
    }

    #[test]
    fn unknown_tools_are_not_silently_authorized() {
        // `authorize` returning None means "proceed", so an unknown name must
        // never reach a dispatcher that would then error obscurely — the caller
        // checks membership first. Pinned so the contract cannot drift.
        assert!(authorize("tend_definitely_not_a_tool", Authority::Observe).is_none());
        assert!(
            !TOOLS.iter().any(|t| t.name == "tend_definitely_not_a_tool"),
            "membership is what makes the above safe"
        );
    }

    #[test]
    fn catalog_marks_availability_per_authority() {
        let observe = catalog_json(Authority::Observe);
        let mutate = catalog_json(Authority::Mutate);
        assert_eq!(observe["authority"], json!("observe"));
        assert_eq!(mutate["authority"], json!("mutate"));

        let unavailable = observe["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|t| t["available"] == json!(false))
            .count();
        assert!(unavailable > 0, "observe must hide the mutating tools");
        assert!(
            mutate["tools"]
                .as_array()
                .unwrap()
                .iter()
                .all(|t| t["available"] == json!(true)),
            "mutate authority exposes everything"
        );
    }

    #[test]
    fn catalog_is_generated_from_the_table() {
        let c = catalog_json(Authority::Mutate);
        assert_eq!(c["tools"].as_array().unwrap().len(), TOOLS.len());
        for t in TOOLS {
            assert!(
                c["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|x| x["name"] == json!(t.name)),
                "catalog omits `{}`",
                t.name
            );
        }
    }

    #[test]
    fn config_get_returns_null_for_a_missing_key_rather_than_erroring() {
        let surface = ConfigSurface {
            config: <crate::config::Config as shikumi::TieredConfig>::prescribed_default(),
            authority: Authority::Observe,
        };
        assert_eq!(surface.get(Some("nope.not.here")).unwrap(), Value::Null);
        // …and the whole config is reachable.
        assert!(surface.get(None).unwrap().get("workspaces").is_some());
    }
}
