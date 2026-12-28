use anyhow::Result;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use crate::kanshou_state::TendDaemonState;
use crate::planner::{ExecutionPlan, WorkItem, WorkKind};
use crate::{
    audit, display, filter_workspaces_checked, git, github, host_health, planner, reconcile, sync,
    watch, watch_cache,
};

/// Options for the daemon command.
///
/// Everything that used to be a flag here (interval, pull, fetch, quiet,
/// max_inflight, the token file) is config now — `daemon.*`,
/// `reconcile.max_inflight`, `github_auth` — resolved by `loader` EVERY
/// cycle, with the command line's flags folded above the file. So a
/// `config.yaml` edit (a nix rebuild) changes the running daemon on its next
/// cycle, and a flag still beats it.
pub(crate) struct DaemonOpts {
    pub loader: crate::config_layers::ConfigLoader,
    pub workspace: Option<String>,
}

/// Run the daemon loop: sync + pull + watch on interval, re-reading config each cycle.
///
/// Workspaces are processed in parallel using tokio tasks.
async fn agent_scratch_loop(mut shutdown: tsunagu::Shutdown) {
    const IDLE: Duration = Duration::from_secs(300);
    loop {
        let wait = match crate::agent_scratch::declared(
            crate::agent_scratch::settings_path(None).as_deref(),
        ) {
            Ok(declared) if declared.settings.enabled => {
                let interval = declared.settings.interval();
                let swept = tokio::task::spawn_blocking(move || {
                    let host = crate::agent_scratch::Host {
                        procs: &crate::cargo_target::SystemProcessTable,
                        open: &crate::agent_scratch::SystemOpenFiles,
                        pressured: &crate::agent_scratch::system_pressured,
                    };
                    let outcome = crate::agent_scratch::run(
                        &declared,
                        crate::cargo_target::Mode::Apply,
                        std::time::SystemTime::now(),
                        &host,
                    )?;
                    let census =
                        crate::build_cache::refresh(&declared.settings, std::time::SystemTime::now())
                            .unwrap_or_else(|e| {
                                eprintln!("daemon: build-cache census refused: {e:#}");
                                None
                            });
                    if let Some(c) = census.as_ref().filter(|c| c.verdict != "ok") {
                        eprintln!("  build-cache {}: {}", c.verdict, c.detail);
                    }
                    if let crate::agent_scratch::Outcome::Ran(run) = &outcome {
                        crate::agent_scratch::record(run, &declared.settings, None, None)?;
                    }
                    anyhow::Ok(outcome)
                })
                .await;
                match swept {
                    Ok(Ok(crate::agent_scratch::Outcome::Ran(run))) => {
                        for line in &run.lines {
                            eprintln!("  {line}");
                        }
                    }
                    Ok(Ok(crate::agent_scratch::Outcome::Off)) => {}
                    Ok(Err(e)) => eprintln!("daemon: agent-scratch reclaim refused: {e:#}"),
                    Err(e) => eprintln!("daemon: agent-scratch reclaim panicked: {e}"),
                }
                interval
            }
            Ok(_) => IDLE,
            Err(e) => {
                eprintln!("daemon: agent-scratch settings refused: {e:#}");
                IDLE
            }
        };
        tokio::select! {
            () = tokio::time::sleep(wait) => {}
            () = shutdown.wait_ref() => break,
        }
    }
}

pub(crate) async fn run(opts: DaemonOpts) -> Result<()> {
    run_with_kanshou(opts, Arc::new(TendDaemonState::new())).await
}

/// Variant that accepts a pre-constructed kanshou state. The main()
/// dispatch wraps the kanshou-server bind around this so the state
/// shared with the introspection socket IS the state the loop ticks.
pub(crate) async fn run_with_kanshou(
    opts: DaemonOpts,
    kanshou_state: Arc<TendDaemonState>,
) -> Result<()> {
    let mut cycle = 0u64;
    // When the cargo target-dir sweep last ran; `None` = on the first cycle.
    let mut last_cargo_sweep: Option<std::time::Instant> = None;
    let mut last_sweep_freed: u64 = 0;
    let mut last_scratchpad: Option<std::time::Instant> = None;
    let note_sweep = |outcome: Result<(), String>| {
        let refused = outcome.is_err();
        if let Some(loud) = crate::sweep_record::note_probe(
            &crate::sweep_record::path(),
            outcome,
            std::time::SystemTime::now(),
        ) {
            eprintln!("daemon: disk sweep refused: {loud}");
            if refused {
                audit::AuditLog::default_path()
                    .log("disk_sweep_refused", serde_json::json!({ "why": loud }));
            }
        }
    };
    note_sweep(crate::sweep_record::policy_probe());
    let mut last_drift_sweep: Option<std::time::Instant> = None;
    let drift_running = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut last_skip_beat: Option<std::time::Instant> = None;

    // Single drain coordinator for the whole loop — handles SIGTERM and
    // SIGINT. `tokio::signal::ctrl_c` alone misses SIGTERM from launchd.
    let shutdown = tsunagu::ShutdownController::install();
    tokio::spawn(agent_scratch_loop(shutdown.token()));
    tokio::spawn(crate::input_lane::run_loop(
        opts.loader.clone(),
        opts.workspace.clone(),
        shutdown.token(),
    ));

    // External reload poke: SIGHUP forgets the memoized GitHub token and
    // wakes the loop, which re-resolves the whole config (including
    // `github_auth`) — so a rotated credential (sops edit + rebuild, a
    // rewritten token file, a new App key) takes effect WITHOUT restarting
    // the daemon. Poke with `kill -HUP <pid>` or
    // `launchctl kill HUP gui/<uid>/io.pleme.tend-daemon`. The reload count
    // and last-reload time are observable via
    // `gen kanshou query tend token`.
    let reload_now = Arc::new(tokio::sync::Notify::new());
    {
        let notify = Arc::clone(&reload_now);
        let kstate = Arc::clone(&kanshou_state);
        tokio::spawn(async move {
            let mut hup =
                match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup()) {
                    Ok(s) => s,
                    Err(e) => {
                        eprintln!("daemon: SIGHUP reload unavailable: {e}");
                        return;
                    }
                };
            let audit = crate::audit::AuditLog::default_path();
            while hup.recv().await.is_some() {
                crate::gh_auth::begin_cycle();
                kstate.token_reloads.fetch_add(1, Ordering::Relaxed);
                kstate
                    .token_last_reload_unix_ms
                    .store(now_unix_ms(), Ordering::Relaxed);
                audit.log(
                    "github_token_reloaded",
                    serde_json::json!({ "trigger": "SIGHUP" }),
                );
                eprintln!(
                    "daemon: SIGHUP — re-resolving config and GitHub credential; reconciling now"
                );
                notify.notify_one();
            }
        });
    }

    // The last config that resolved — what a failed reload sleeps on.
    let mut last_daemon = crate::config::DaemonConfig::default();

    loop {
        cycle += 1;

        if shutdown.is_triggered() {
            break;
        }

        // Re-resolve config each cycle so nix rebuild changes are picked up
        // (flags still fold above the file).
        let cfg = match opts.loader.load_resolved() {
            Ok(resolved) => {
                *kanshou_state.effective_config.write() =
                    crate::config_layers::effective_json(&resolved);
                resolved.into_value()
            }
            Err(e) => {
                eprintln!("daemon: failed to load config: {e:#}");
                let mut tok = shutdown.token();
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(last_daemon.interval.max(1))) => continue,
                    () = tok.wait_ref() => break,
                }
            }
        };
        // Once per reconcile: walk the credential chain fresh and record
        // which source answered (audit log), never the token.
        crate::gh_auth::begin_cycle();
        let d = cfg.daemon.clone();
        crate::backoff::configure(d.fetch_backoff);
        crate::diverged::configure(d.diverged.clone(), d.dirty.clone());
        last_daemon = d.clone();
        let max_inflight = cfg.reconcile.max_inflight;

        let workspaces = filter_workspaces_checked(&cfg.workspaces, opts.workspace.as_deref())?;
        let ws_count = workspaces.len();

        // ── Reap orphaned `.git/index.lock`s before pulling anything ──
        //
        // **A stale lock wedges this loop for the repo that holds one, and
        // nothing else clears it.** `reap_stale_index_locks` existed before
        // this call site did, but it ran only from `tend status` — a command a
        // human types. So a git process dying mid-write left a lock that
        // survived until somebody noticed, and every cycle in between reported
        // a healthy `proceed` while pulling nothing for that repo.
        //
        // Measured 2026-08-09: `pleme-io/nix` sat behind for 2h15m on a
        // zero-byte lock from a crashed process, with `tend_pressure` returning
        // `proceed` throughout. The node was not fresh and nothing said so.
        //
        // Safe to run unattended because the gate is already conservative:
        // `find_stale_index_locks` returns empty while ANY git process is
        // running, and a lock must exceed `stale_lock_min_age_secs` (default
        // 120s, ~3 orders of magnitude over a real git operation). Reaping a
        // live lock corrupts an index; waiting one more cycle costs nothing.
        if cfg.host_health.fix {
            let repos = daemon_repo_paths(&workspaces);
            let host_audit = audit::AuditLog::default_path();
            let stale = host_health::find_stale_index_locks(
                &host_health::SystemLockProbe,
                &repos,
                cfg.host_health.stale_lock_min_age_secs,
            )
            .unwrap_or_default();
            for l in &stale {
                host_audit.stale_index_lock_detected(
                    &l.repo.display().to_string(),
                    l.age_secs,
                    l.size_bytes,
                );
            }
            if !stale.is_empty() {
                let reaped = host_health::reap_stale_index_locks(
                    &host_health::SystemLockProbe,
                    &stale,
                    &host_audit,
                )
                .unwrap_or_default();
                if !d.quiet {
                    eprintln!(
                        "  unwedged {} repo(s) holding a stale index.lock",
                        reaped.len()
                    );
                }
            }
        }

        // ── Bound the cargo `target/` dirs (src/cargo_target.rs) ──
        //
        // BEFORE the pressure gate, deliberately: this sweep FREES disk, and
        // a gate that halts on low disk must not also stop the one step that
        // relieves it. Rate-limited by `interval_minutes`, because measuring
        // stats every file in every target dir. The schedule is
        // `enable`; `auto_apply` adds a relief sweep while disk is pressured;
        // `disk.enable` adds one below the free goal.
        let ct_probe = workspaces
            .first()
            .and_then(|w| w.resolved_base_dir().ok())
            .unwrap_or_else(|| PathBuf::from("."));
        let disk_now = crate::disk::read_at(&ct_probe, max_inflight);
        let last_sweep = last_cargo_sweep.map(|t: std::time::Instant| crate::disk::LastSweep {
            elapsed: t.elapsed(),
            freed_bytes: last_sweep_freed,
        });
        let due = match crate::disk::trigger(&cfg.cargo_target, &cfg.disk, &disk_now, last_sweep) {
            Ok(due) => due,
            Err(e) => {
                note_sweep(Err(format!("{e:#}")));
                None
            }
        };
        if let Some(due) = due {
            last_cargo_sweep = Some(std::time::Instant::now());
            let ct = cfg.cargo_target.clone();
            let dk = cfg.disk.clone();
            let repos = daemon_repo_paths(&workspaces);
            let swept = tokio::task::spawn_blocking(move || {
                crate::disk::cycle(
                    &ct,
                    &dk,
                    &repos,
                    &disk_now,
                    due.cargo_mode,
                    crate::cargo_target::Mode::Apply,
                    std::time::SystemTime::now(),
                    &crate::cargo_target::SystemProcessTable,
                    &crate::disk::Allowed::host(),
                )
            })
            .await;
            match swept {
                Ok(Err(e)) => note_sweep(Err(format!("{e:#}"))),
                Ok(Ok(report)) => {
                    note_sweep(Ok(()));
                    last_sweep_freed = crate::disk::freed_bytes(&report);
                    for e in report.entries.iter().filter(|e| e.removed == Some(true)) {
                        eprintln!(
                            "  cargo target removed {} ({:.2} GiB, {})",
                            e.path,
                            e.gib,
                            e.verdict.label()
                        );
                        audit::AuditLog::default_path().log(
                            "cargo_target_removed",
                            serde_json::json!({
                                "path": e.path,
                                "bytes": e.bytes,
                                "form": e.form,
                                "verdict": e.verdict,
                                "trigger": due.kind,
                            }),
                        );
                    }
                    for (cache, row) in report.disk.iter().flat_map(|d| {
                        d.caches.iter().flat_map(|c| {
                            c.removing
                                .iter()
                                .filter(|r| r.removed == Some(true))
                                .map(move |r| (c.name.as_str(), r))
                        })
                    }) {
                        eprintln!(
                            "  cache {cache} removed {} ({:.2} GiB, {})",
                            row.path,
                            row.gib,
                            row.verdict.label()
                        );
                        audit::AuditLog::default_path().log(
                            "disk_cache_removed",
                            serde_json::json!({
                                "cache": cache,
                                "path": row.path,
                                "bytes": row.bytes,
                                "verdict": row.verdict,
                                "trigger": due.kind,
                            }),
                        );
                    }
                    *kanshou_state.cargo_target.write() =
                        serde_json::to_value(&report).unwrap_or(serde_json::Value::Null);
                    let removed: Vec<&str> = report
                        .entries
                        .iter()
                        .filter(|e| e.removed == Some(true))
                        .map(|e| e.path.as_str())
                        .collect();
                    audit::AuditLog::default_path().log(
                        "cargo_target_sweep",
                        serde_json::json!({
                            "mode": report.mode,
                            "pressured": report.pressured,
                            "count": report.count,
                            "total_gib": report.total_gib,
                            "reclaim_gib": report.reclaim_gib,
                            "freed_gib": report.freed_gib,
                            "budget_unreachable": report.budget_unreachable,
                            "processes": report.processes,
                            "trigger": due.kind,
                            "removed": removed,
                            "disk": report.disk.as_ref().map(|d| serde_json::json!({
                                "state": d.state,
                                "mode": d.mode,
                                "free_gib": d.free_gib,
                                "goal_gib": d.goal_gib,
                                "reclaim_gib": d.reclaim_gib,
                                "freed_gib": d.freed_gib,
                            })),
                        }),
                    );
                    if !d.quiet || !removed.is_empty() {
                        eprintln!(
                            "  cargo target dirs: {} holding {:.1} GiB; {} {:.1} GiB ({} removed)",
                            report.count,
                            report.total_gib,
                            if report.mode == crate::cargo_target::Mode::DryRun {
                                "would free"
                            } else {
                                "freed"
                            },
                            if report.mode == crate::cargo_target::Mode::DryRun {
                                report.reclaim_gib
                            } else {
                                report.freed_gib
                            },
                            removed.len()
                        );
                    }
                }
                Err(e) => eprintln!("daemon: cargo target sweep panicked: {e}"),
            }
        }

        if cfg.drift.enable
            && last_drift_sweep
                .is_none_or(|t: std::time::Instant| t.elapsed() >= cfg.drift.interval())
            && !drift_running.swap(true, Ordering::SeqCst)
        {
            last_drift_sweep = Some(std::time::Instant::now());
            let drift = cfg.drift.clone();
            let running = Arc::clone(&drift_running);
            let kstate = Arc::clone(&kanshou_state);
            let quiet = d.quiet;
            let handle = tokio::runtime::Handle::current();
            tokio::task::spawn_blocking(move || {
                let path = crate::drift_sentinel::state_path();
                let swept = handle.block_on(crate::drift_sentinel::run_live(
                    &drift,
                    crate::drift_sentinel::Due::Cadence,
                    &path,
                ));
                match swept {
                    Ok(state) => {
                        audit::AuditLog::default_path().log(
                            "drift_sweep",
                            serde_json::json!({
                                "verdict": state.report["verdict"],
                                "alerts": state.report["alerts"],
                                "blind": state.report["blind"],
                                "issues": state.issues,
                            }),
                        );
                        if !quiet || state.report["verdict"] != "green" {
                            eprintln!("  {}", crate::drift_sentinel::status_line(Some(&state)));
                        }
                        *kstate.drift.write() = serde_json::to_value(&state).unwrap_or_default();
                    }
                    Err(e) => eprintln!("daemon: drift sweep refused: {e:#}"),
                }
                running.store(false, Ordering::SeqCst);
            });
        }

        if cfg.scratchpad.enabled
            && last_scratchpad.is_none_or(|t| t.elapsed() >= cfg.scratchpad.interval())
        {
            last_scratchpad = Some(std::time::Instant::now());
            let sp = cfg.scratchpad.clone();
            let sensed = tokio::task::spawn_blocking(move || {
                crate::scratchpad::refresh(
                    &sp,
                    &crate::scratchpad::snapshot_path(),
                    std::time::SystemTime::now(),
                )
            })
            .await;
            match sensed {
                Ok(Ok(crate::scratchpad::Sight::Seen(s))) => {
                    for line in &s.lines {
                        eprintln!("  {line}");
                    }
                    if !s.verdicts.is_empty() {
                        audit::AuditLog::default_path().log(
                            "scratchpad_verdicts",
                            serde_json::json!({ "verdicts": s.verdicts }),
                        );
                    }
                }
                Ok(Ok(_)) => {}
                Ok(Err(e)) => eprintln!("daemon: scratchpad sensor failed: {e:#}"),
                Err(e) => eprintln!("daemon: scratchpad sensor panicked: {e}"),
            }
        }

        // Build the DAG of configured work BEFORE touching repos or the network.
        // Empty plan → nothing's wired up this cycle → silent sleep.
        let plan = build_plan(&workspaces, d.pull, d.fetch);
        if plan.is_empty() {
            let mut tok = shutdown.token();
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(d.interval.max(1))) => continue,
                () = tok.wait_ref() => break,
            }
        }

        if !d.quiet {
            display::print_daemon_cycle_start(cycle);
            eprintln!("  plan: {}", plan.summary());
        }

        // Process all workspaces in parallel
        // ── Host-pressure gate ──────────────────────────────────────
        // Asked ONCE PER CYCLE, before anything is dispatched. `max_inflight`
        // answers "how many at once" but never "should any of this run right
        // now" — so an unattended daemon would keep cloning and evaluating nix
        // on a host nearly out of disk, where every job makes it worse.
        //
        // Failure to READ pressure is not a reason to stop: an unreadable `df`
        // must not silently stall the reconciler, or the guard becomes an
        // outage of its own. Only a real, measured reading can stop a cycle.
        let beat = |state: &str, why: &str| {
            if let Err(e) = crate::heartbeat::beat(
                &crate::heartbeat::path(),
                state,
                why,
                std::time::SystemTime::now(),
            ) {
                eprintln!("daemon: heartbeat unwritten: {e:#}");
            }
        };
        let effective_inflight = {
            let reader = crate::pressure::SystemPressureReader {
                path: workspaces.first().map_or_else(
                    || std::path::PathBuf::from("."),
                    |w| std::path::PathBuf::from(&w.base_dir),
                ),
            };
            match crate::pressure::PressureReader::read(&reader) {
                Ok(reading) => {
                    let verdict = crate::pressure::assess(
                        reading,
                        crate::pressure::Thresholds::default(),
                        max_inflight,
                    );
                    match verdict.inflight(max_inflight) {
                        Some(n) => {
                            if n != max_inflight {
                                eprintln!("tend: throttling to {n} — {}", verdict.why());
                                beat("throttle", &verdict.why());
                            } else {
                                beat("proceed", "");
                            }
                            n
                        }
                        None => {
                            // Say why, every time. A daemon that goes quiet
                            // without explanation is indistinguishable from one
                            // that has crashed.
                            eprintln!("tend: skipping cycle — {}", verdict.why());
                            if last_skip_beat.is_none_or(|t: std::time::Instant| {
                                t.elapsed() >= Duration::from_secs(60)
                            }) {
                                last_skip_beat = Some(std::time::Instant::now());
                                beat("skip", &verdict.why());
                            }
                            continue;
                        }
                    }
                }
                Err(e) => {
                    eprintln!(
                        "tend: pressure unreadable ({e}); proceeding at configured concurrency"
                    );
                    beat("proceed", "");
                    max_inflight
                }
            }
        };

        let snapshot_workspaces: Vec<crate::config::Workspace> = if cfg.status_snapshot.enable {
            workspaces.iter().map(|w| (*w).clone()).collect()
        } else {
            Vec::new()
        };

        let mut tasks = tokio::task::JoinSet::new();
        for ws in workspaces {
            let ws = ws.clone();
            let pull = d.pull;
            let fetch = d.fetch;
            let quiet = d.quiet;
            let max_inflight = effective_inflight;
            let chain = cfg.flake_update_daemon.clone();
            let flow = cfg.flake_flow.clone();
            let ws = crate::seat::seat_view(&ws, &d, &chain);
            tasks.spawn(async move {
                let name = ws.name.clone();
                match run_workspace_cycle(&ws, pull, fetch, quiet, max_inflight, &chain, &flow)
                    .await
                {
                    Ok(()) => {}
                    Err(e) => {
                        display::print_daemon_error(&name, &e);
                    }
                }
            });
        }

        let mut tok = shutdown.token();
        if let CycleEnd::Drained = join_or_drain(&mut tasks, &mut tok).await {
            break;
        }

        if cfg.sprawl.enabled && cfg.sprawl.daemon {
            let sprawl = cfg.sprawl.clone();
            let workers = sprawl.workers.min(effective_inflight as usize).max(1);
            let throttled = (workers < sprawl.workers).then(|| {
                format!(
                    "{workers} of {} workers under host pressure",
                    sprawl.workers
                )
            });
            let owned: Vec<crate::config::Workspace> = cfg.workspaces.clone();
            let refreshed = tokio::task::spawn_blocking(move || {
                let refs: Vec<&crate::config::Workspace> = owned.iter().collect();
                crate::sprawl::refresh(
                    &refs,
                    &sprawl,
                    workers,
                    throttled,
                    &crate::sprawl::snapshot_path(),
                    std::time::SystemTime::now(),
                )
            })
            .await;
            match refreshed {
                Ok(Ok(snapshot)) => {
                    if !d.quiet {
                        eprintln!(
                            "  sprawl snapshot: {} items, {} of {} repos read, {:.1}s",
                            snapshot.rows.len(),
                            snapshot.read,
                            snapshot.total,
                            snapshot.scan_secs
                        );
                    }
                }
                Ok(Err(e)) => eprintln!("daemon: sprawl snapshot failed: {e:#}"),
                Err(e) => eprintln!("daemon: sprawl snapshot panicked: {e}"),
            }
        }

        if cfg.status_snapshot.enable {
            let workers = cfg.status_snapshot.workers;
            let wip = cfg.wip.enabled;
            let started = std::time::SystemTime::now();
            let refreshed = tokio::task::spawn_blocking(move || {
                let refs: Vec<&crate::config::Workspace> = snapshot_workspaces.iter().collect();
                crate::scan::refresh_snapshot(
                    &refs,
                    workers,
                    &crate::scan::snapshot_path(),
                    started,
                    wip,
                )
            })
            .await;
            match refreshed {
                Ok(Ok(snapshot)) => {
                    if !d.quiet {
                        eprintln!(
                            "  status snapshot: {} of {} repos classified",
                            snapshot.rows.len(),
                            snapshot.total
                        );
                    }
                    if cfg.status_snapshot.render_session_start {
                        let render_cfg = cfg.clone();
                        let rendered = tokio::task::spawn_blocking(move || {
                            crate::hook::render_session_start_file(
                                render_cfg,
                                &crate::scan::session_start_render_path(),
                            )
                        })
                        .await;
                        match rendered {
                            Ok(Ok(())) => {}
                            Ok(Err(e)) => eprintln!("daemon: session-start render failed: {e:#}"),
                            Err(e) => eprintln!("daemon: session-start render panicked: {e}"),
                        }
                    }
                }
                Ok(Err(e)) => eprintln!("daemon: status snapshot failed: {e:#}"),
                Err(e) => eprintln!("daemon: status snapshot panicked: {e}"),
            }
        }

        if !d.quiet {
            display::print_daemon_cycle_done(cycle, ws_count);
            display::print_daemon_sleeping(d.interval.max(1));
        }

        // Wire the kanshou counters at the cycle boundary so external
        // observers see "tick N completed at T, ms_since_last = now-T"
        // and "tend has done X total cycles."
        kanshou_state
            .ticks_completed
            .fetch_add(1, Ordering::Relaxed);
        kanshou_state
            .last_tick_unix_ms
            .store(now_unix_ms(), Ordering::Relaxed);
        kanshou_state.current_repo.write().take();
        kanshou_state.current_workspace.write().take();

        let mut tok = shutdown.token();
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(d.interval.max(1))) => {}
            // External poke (SIGHUP) reloaded the token — start the next
            // cycle immediately so the fresh credential is used now
            // (e.g. previously-401 https workspaces retry at once).
            () = reload_now.notified() => {}
            () = tok.wait_ref() => break,
        }
    }

    Ok(())
}

pub(crate) enum CycleEnd {
    Completed,
    Drained,
}

pub(crate) async fn join_or_drain(
    tasks: &mut tokio::task::JoinSet<()>,
    tok: &mut tsunagu::Shutdown,
) -> CycleEnd {
    loop {
        tokio::select! {
            next = tasks.join_next() => match next {
                Some(Err(e)) => eprintln!("daemon: workspace task panicked: {e}"),
                Some(Ok(())) => {}
                None => return CycleEnd::Completed,
            },
            () = tok.wait_ref() => {
                tasks.abort_all();
                return CycleEnd::Drained;
            }
        }
    }
}

async fn run_workspace_cycle(
    ws: &crate::config::Workspace,
    pull: bool,
    fetch: bool,
    quiet: bool,
    max_inflight: u32,
    chain: &crate::config::FlakeUpdateDaemonConfig,
    flow: &crate::config::FlakeFlowConfig,
) -> Result<()> {
    let repos = sync::resolve_repos(ws, false).await?;

    let transition_log_path = crate::audit::AuditLog::default_path()
        .path()
        .parent()
        .map(|p| p.join("scheduler-transitions.jsonl"));

    if pull {
        // Full reconcile via the scheduler: SyncRepoJob → (Dag edge) →
        // PullRepoJob per repo. Both kinds share max_inflight (separate
        // per-kind counters so sync waves don't starve pulls). This is
        // the canonical daemon cycle
        // — one scheduler run, one typed receipt, all four reconcile
        // primitives reachable from the same audit log.
        let receipt = reconcile::reconcile_workspace_sync_then_pull(
            ws,
            &repos,
            max_inflight,
            transition_log_path.as_deref(),
        )
        .await?;

        // Third copy of this tally (sync.rs has one, and so does the
        // legacy path below). All three dropped Failed on the floor; the
        // comment here said "surfaced in failed_jobs", which is true and
        // does not stop THIS line from printing "all N repos present".
        let mut cloned = 0usize;
        let mut present = 0usize;
        let mut failed = 0usize;
        for outcome in receipt.sync_outcomes.values() {
            match outcome {
                crate::sync::SyncOutcome::Cloned => cloned += 1,
                crate::sync::SyncOutcome::AlreadyPresent
                | crate::sync::SyncOutcome::StubExisted => present += 1,
                crate::sync::SyncOutcome::Failed { .. } => failed += 1,
            }
        }
        if !quiet || cloned > 0 || failed > 0 {
            display::print_sync_summary(&ws.name, cloned, present, failed);
        }

        let summary = receipt.as_pull_summary();
        let audit = crate::audit::AuditLog::default_path();
        audit.pull_completed(
            &ws.name,
            summary.updated,
            summary.up_to_date,
            summary.dirty_skipped,
            summary.missing_skipped,
            summary.failed,
        );
        if !quiet || summary.updated > 0 || summary.failed > 0 {
            display::print_pull_summary(&ws.name, &summary);
        }
    } else {
        // Pull disabled — fall back to legacy batch paths for sync +
        // (optionally) fetch. Migrating these to scheduler is future
        // scope; pull is the load-bearing reconciler step.
        let (cloned, present, failed) = sync::sync_repos(ws, &repos, quiet).await?;
        if !quiet || cloned > 0 {
            display::print_sync_summary(&ws.name, cloned, present, failed);
        }
        if fetch {
            let (fetched, skipped) = sync::fetch_repos(ws, &repos, quiet).await?;
            if !quiet {
                display::print_fetch_summary(&ws.name, fetched, skipped);
            }
        }
    }

    if ws.push_ahead {
        let owned = ws.clone();
        let names = repos.clone();
        let pushed = tokio::task::spawn_blocking(move || {
            crate::push_ahead::run_workspace(
                &owned,
                &names,
                &crate::audit::AuditLog::default_path(),
            )
        })
        .await?;
        for p in &pushed {
            display::print_ahead_pushed(&ws.name, p);
        }
    }

    if ws
        .conditions
        .enabled(crate::conditions::Condition::StaleFlakeLock)
    {
        let opts = crate::flake::ExecOptions {
            skip_verify: false,
            dry_run: false,
            quiet,
            auto_clone: false,
            pull_before_update: true,
            retry_on_push_reject: true,
            prune_direnv: false,
            gate: chain.gate,
            gate_timeout_secs: chain.gate_timeout,
            on_push_reject: chain.on_push_reject,
            gate_slice: chain.gate_slice.clone(),
            gate_keep_going: chain.gate_keep_going,
        };
        match github::HttpGitHubClient::new() {
            Ok(gh) => {
                let upstream = crate::head_cache::CachedGitHubHead::new(&gh);
                match crate::conditions::remedy_stale_flake_lock(
                    ws,
                    &upstream,
                    opts,
                    &chain.exclude,
                    flow,
                )
                .await
                .map(|r| {
                    if let Some(report) = &r {
                        crate::flake_flow::beat_runs(
                            &crate::flake_flow::beat_path(flow),
                            &[(ws.name.clone(), report.clone())],
                            None,
                            None,
                        );
                    }
                    r.unwrap_or_default().summary()
                })
                {
                    Ok(s) if !quiet || s.updated > 0 || s.blocked > 0 => println!(
                        "{}: stale-flake-lock: {} updated, {} blocked",
                        ws.name, s.updated, s.blocked
                    ),
                    Ok(_) => {}
                    Err(e) => display::print_daemon_error(&ws.name, &e),
                }
            }
            Err(e) => display::print_daemon_error(&ws.name, &e),
        }
    }

    if ws
        .conditions
        .enabled(crate::conditions::Condition::StalePin)
    {
        let owned = ws.clone();
        let tools = crate::pin_chain::SystemTools {
            gate_slice: chain.gate_slice.clone(),
            gate_timeout: chain.gate_timeout,
            gate_keep_going: chain.gate_keep_going,
            spool: crate::pin_chain::spool_dir(),
        };
        let opts = crate::flake::ExecOptions {
            skip_verify: false,
            quiet: true,
            on_push_reject: crate::config::PushReject::Regate,
            gate: crate::config::FlakeGate::Build,
            gate_timeout_secs: chain.gate_timeout,
            gate_slice: chain.gate_slice.clone(),
            gate_keep_going: chain.gate_keep_going,
            ..crate::flake::ExecOptions::default()
        };
        let ran = tokio::task::spawn_blocking(move || {
            crate::pin_chain::run_workspace(&owned, &tools, &crate::pin_chain::state_path(), &opts)
        })
        .await?;
        match ran {
            Ok(outcomes) => {
                for (repo, outcome) in outcomes {
                    if !quiet || !matches!(outcome, crate::pin_chain::Outcome::Skipped(_)) {
                        println!("{}: stale-pin: {repo}: {outcome:?}", ws.name);
                    }
                }
            }
            Err(e) => display::print_daemon_error(&ws.name, &e),
        }
    }

    if ws
        .conditions
        .enabled(crate::conditions::Condition::UncleanGit)
    {
        if let Some(parent) = crate::audit::AuditLog::default_path().path().parent() {
            let drift_path = parent.join("drift-events.jsonl");
            if let Ok(sink) = crate::drift::AuditFileDriftSink::new(&drift_path) {
                let n = crate::conditions::record_unclean(
                    ws,
                    &repos,
                    &sink,
                    std::time::SystemTime::now(),
                );
                if !quiet && n > 0 {
                    println!(
                        "{}: unclean-git: {n} repo(s) recorded for tend doctor",
                        ws.name
                    );
                }
            }
        }
    }

    // Watch: detect new versions if enabled
    if let Some(ref watch_cfg) = ws.watch {
        if watch_cfg.enable {
            let gh = github::HttpGitHubClient::new()?;
            let cache_store = watch_cache::FsWatchStateStore;
            let matrix_appender = watch::TomlMatrixAppender;
            let git_ops = git::SystemGitOps;
            let audit = crate::audit::AuditLog::default_path();

            match watch::run_watch_cycle(
                ws,
                quiet,
                &gh,
                &cache_store,
                &matrix_appender,
                &git_ops,
                &audit,
            )
            .await
            {
                Ok(summary) => {
                    if !quiet {
                        display::print_watch_summary(&ws.name, &summary);
                    }
                }
                Err(e) => {
                    display::print_daemon_error(&ws.name, &e);
                }
            }
        }

        // Nix audit: run convergence loop if enabled
        if let Some(ref audit_cfg) = watch_cfg.nix_audit {
            if audit_cfg.enable {
                match run_nix_audit_cycle(ws, audit_cfg, quiet).await {
                    Ok(()) => {}
                    Err(e) => {
                        display::print_daemon_error(&ws.name, &e);
                    }
                }
            }
        }
    }

    Ok(())
}

/// Run the nix-audit convergence cycle for a workspace.
///
/// Steps:
/// 1. Run `nix-audit check --all --format json` to observe violations
/// 2. If auto_fix: run `nix-audit fix --all --commit` to correct violations
/// 3. If auto_propagate: run `tend flake-update` to propagate fixes
/// 4. Run post-hooks with triggers: after_audit, on_violation, on_convergence
async fn run_nix_audit_cycle(
    ws: &crate::config::Workspace,
    cfg: &crate::config::NixAuditConfig,
    quiet: bool,
) -> Result<()> {
    let base_dir = ws.resolved_base_dir()?;
    let audit = crate::audit::AuditLog::default_path();

    // Step 1: Observe — run nix-audit check
    let check_output = tokio::process::Command::new("nix-audit")
        .args(["check", "--all", "--format", "json"])
        .arg(base_dir.to_str().unwrap_or("."))
        .output()
        .await;

    let check_result = match check_output {
        Ok(output) => {
            let stdout = String::from_utf8_lossy(&output.stdout);
            // Parse JSON output lines to count findings
            let mut total_repos = 0usize;
            let mut passing_repos = 0usize;
            let mut total_findings = 0usize;
            for line in stdout.lines() {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(line) {
                    total_repos += 1;
                    let findings = v
                        .get("findings")
                        .and_then(|f| f.as_array())
                        .map(|a| a.len())
                        .unwrap_or(0);
                    total_findings += findings;
                    if findings == 0 {
                        passing_repos += 1;
                    }
                }
            }
            audit.nix_audit_completed(total_repos, passing_repos, total_findings);
            if !quiet {
                eprintln!(
                    "  nix-audit: {passing_repos}/{total_repos} repos passing, {total_findings} findings"
                );
            }
            (total_repos, passing_repos, total_findings)
        }
        Err(e) => {
            if !quiet {
                eprintln!("  nix-audit: check failed: {e}");
            }
            return Ok(());
        }
    };

    let (total_repos, passing_repos, total_findings) = check_result;

    // Run after_audit hooks
    for hook in &cfg.post_hooks {
        if hook.trigger == "after_audit" {
            run_hook(hook, &audit).await;
        }
    }

    // Run on_violation hooks if there are findings
    if total_findings > 0 {
        for hook in &cfg.post_hooks {
            if hook.trigger == "on_violation" {
                run_hook(hook, &audit).await;
            }
        }
    }

    // Step 2: Fix — auto-repair if configured
    if cfg.auto_fix && total_findings > 0 {
        let fix_output = tokio::process::Command::new("nix-audit")
            .args(["fix", "--all", "--commit"])
            .arg(base_dir.to_str().unwrap_or("."))
            .output()
            .await;

        if let Ok(output) = fix_output {
            if !quiet && !output.status.success() {
                eprintln!("  nix-audit: fix returned non-zero");
            }
        }
    }

    // Step 3: Propagate — flake-update if configured
    if cfg.auto_propagate && cfg.auto_fix && total_findings > 0 {
        let _ = tokio::process::Command::new("tend")
            .args(["flake-update"])
            .output()
            .await;
    }

    // Check for convergence
    if total_repos > 0 && passing_repos == total_repos {
        let ratio = passing_repos as f64 / total_repos as f64;
        audit.convergence_achieved(ratio);
        for hook in &cfg.post_hooks {
            if hook.trigger == "on_convergence" {
                run_hook(hook, &audit).await;
            }
        }
    }

    Ok(())
}

/// Build an ExecutionPlan from workspace config. Pure — no IO.
///
/// Each configured concern becomes a WorkItem. The planner stages them
/// by dependency. An empty plan means no workspace has any concern
/// enabled — the daemon then sleeps silently until the next tick.
/// Every repo directory the daemon manages this cycle, for the stale-lock
/// sweep.
///
/// One level under each workspace's `base_dir` — the same shape `tend status`
/// walks. A path that is not a git repo is harmless: `find_stale_index_locks`
/// only looks for `<repo>/.git/index.lock` and skips what has none.
pub(crate) fn daemon_repo_paths(workspaces: &[&crate::config::Workspace]) -> Vec<PathBuf> {
    let mut repos = Vec::new();
    for ws in workspaces {
        let Ok(base) = ws.resolved_base_dir() else {
            continue;
        };
        let Ok(entries) = std::fs::read_dir(&base) else {
            continue;
        };
        for e in entries.flatten() {
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                repos.push(e.path());
            }
        }
    }
    repos
}

fn build_plan(workspaces: &[&crate::config::Workspace], pull: bool, fetch: bool) -> ExecutionPlan {
    let mut items: Vec<WorkItem> = Vec::new();
    for ws in workspaces {
        // Sync is always potentially-useful: resolves missing repos. Cheap
        // to enumerate, cheap to no-op when nothing's missing.
        items.push(WorkItem::workspace(WorkKind::Sync, &ws.name));

        // Pull subsumes fetch; only one ends up in the plan.
        if pull || fetch {
            items.push(WorkItem::workspace(WorkKind::Pull, &ws.name));
        }

        if let Some(wcfg) = &ws.watch {
            if wcfg.enable {
                items.push(WorkItem::workspace(WorkKind::Watch, &ws.name));
            }
            if let Some(ncfg) = &wcfg.nix_audit {
                if ncfg.enable {
                    items.push(WorkItem::workspace(WorkKind::NixAudit, &ws.name));
                }
            }
        }
    }
    planner::plan(items)
}

/// Execute a single post-hook, logging the result.
async fn run_hook(hook: &crate::config::PostHook, audit: &crate::audit::AuditLog) {
    let start = std::time::Instant::now();
    let result = tokio::process::Command::new(&hook.command)
        .args(&hook.args)
        .output()
        .await;

    let (exit_code, duration_ms) = match result {
        Ok(output) => (
            output.status.code().unwrap_or(-1),
            start.elapsed().as_millis() as u64,
        ),
        Err(_) => (-1, start.elapsed().as_millis() as u64),
    };

    audit.hook_executed(&hook.trigger, &hook.command, exit_code, duration_ms);
}

fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_drain_ends_the_cycle_without_waiting_for_it() {
        let controller = tsunagu::ShutdownController::manual();
        let mut tok = controller.token();
        let mut tasks = tokio::task::JoinSet::new();
        tasks.spawn(std::future::pending::<()>());
        controller.shutdown();
        let end = tokio::time::timeout(Duration::from_secs(5), join_or_drain(&mut tasks, &mut tok))
            .await
            .expect("a drained cycle returns at once");
        assert!(matches!(end, CycleEnd::Drained));
    }

    #[tokio::test]
    async fn a_cycle_that_finishes_is_completed() {
        let controller = tsunagu::ShutdownController::manual();
        let mut tok = controller.token();
        let mut tasks = tokio::task::JoinSet::new();
        tasks.spawn(async {});
        assert!(matches!(
            join_or_drain(&mut tasks, &mut tok).await,
            CycleEnd::Completed
        ));
    }

    /// **The daemon must SEE the repos it manages, or the stale-lock sweep it
    /// now runs has nothing to sweep.**
    ///
    /// This is the half that would fail silently: `find_stale_index_locks`
    /// returns `Ok(vec![])` for an empty repo list, so a `daemon_repo_paths`
    /// that found nothing would leave the reap a no-op forever and every
    /// cycle would still report healthy. The bug it guards against is
    /// therefore invisible by construction — which is exactly why it is
    /// asserted rather than assumed.
    #[test]
    fn the_daemon_enumerates_the_repos_under_each_workspace() {
        let base = tempfile::tempdir().expect("temp dir");
        std::fs::create_dir_all(base.path().join("repo-a")).unwrap();
        std::fs::create_dir_all(base.path().join("repo-b")).unwrap();
        // A stray FILE beside them must not be reported as a repo.
        std::fs::write(base.path().join("README.md"), "x").unwrap();

        let mut ws = crate::config::Workspace::test_default("probe");
        ws.base_dir = base.path().to_string_lossy().into_owned();
        let mut found = daemon_repo_paths(&[&ws]);
        found.sort();

        let names: Vec<String> = found
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            names,
            vec!["repo-a".to_string(), "repo-b".to_string()],
            "both repo dirs, and the loose file is not one",
        );
    }

    /// A workspace whose `base_dir` does not exist must not abort the sweep —
    /// a daemon that panicked on an unconfigured workspace would stop pulling
    /// every OTHER workspace too.
    #[test]
    fn a_missing_base_dir_is_skipped_rather_than_fatal() {
        let mut ws = crate::config::Workspace::test_default("probe");
        ws.base_dir = "/nonexistent/path/that/is/not/there".to_string();
        assert!(daemon_repo_paths(&[&ws]).is_empty());
    }
}

#[cfg(test)]
mod agent_scratch_timer {
    #[test]
    fn the_scratch_sweep_runs_on_its_own_timer_not_once_per_cycle() {
        let src = include_str!("daemon.rs");
        let runtime = src.split("\n#[cfg(test)]").next().unwrap_or(src);
        let cycle = runtime
            .split("pub(crate) async fn run_with_kanshou(")
            .nth(1)
            .expect("the daemon loop exists");
        assert!(
            !cycle.contains(&["crate::agent_scratch::", "run("].concat()),
            "the scratch sweep is back inside the repo cycle, which can take hours, so its heartbeat goes stale"
        );
        assert!(cycle.contains("tokio::spawn(agent_scratch_loop(shutdown.token()))"));
    }
}
