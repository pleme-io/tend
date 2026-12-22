use colored::Colorize;

use crate::reach::DiscoveryAnswer;
use crate::sync::{PullSummary, RepoEntry, RepoFacts, RepoStatus, StateWord};
use crate::watch;

/// One machine-readable `tend status --json` row — the typed contract
/// izumi's `tend-repos` board source parses (`state` is the lowercase
/// status word; `path` is the on-disk working copy, empty when the repo is
/// missing so consumers know there is no cwd to land in yet).
#[derive(Debug, serde::Serialize)]
pub(crate) struct StatusJsonRow {
    pub name: String,
    pub path: String,
    pub state: String,
    /// The remote a `clean` verdict was derived against — the machine-
    /// readable projection of `RepoStatus::Clean`'s `RemoteWitness`.
    /// `None` for every other state, so a consumer can never read
    /// `state: "clean"` without also being able to see *what it was
    /// clean relative to*. `state: "no-remote"` is the case this exists
    /// to make visible.
    pub clean_against_remote: Option<String>,
    /// Why a whole workspace is missing from this listing, on the synthetic
    /// row that stands for it. `None` on every real repo row.
    ///
    /// ADDITIVE and `Option`, deliberately: izumi parses this array and its
    /// `RepoRow` fields are `#[serde(default)]`, so a new optional field is
    /// invisible to the existing consumer while a renamed or removed one
    /// would silently blank every row. Add fields here; never change them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unreachable_because: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ahead: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub behind: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dirty_count: Option<usize>,
}

impl StatusJsonRow {
    /// A row standing for a whole workspace we could not see.
    ///
    /// ── ★ WHY A SYNTHETIC ROW AND NOT A SHORTER ARRAY ───────────────────
    /// `tend status --json` is a FLAT array, so a workspace that fails
    /// discovery would otherwise contribute nothing and the output would be
    /// silently short — indistinguishable from that workspace having no
    /// repos. izumi's `tend_repos.rs` states the contract this would break:
    /// "a failed/absent tend run is Unavailable(Error) … so a tooling blip
    /// never reads as 'every repo clean'". Going quiet here would flip a live
    /// board from honestly-unavailable to confidently-wrong.
    ///
    /// A row makes the blindness DATA. And it lands loudly with no change to
    /// izumi: its `TendRepoState` parses any unrecognised state to
    /// `Unrecognized`, which ranks `High` and "announces itself at the top of
    /// the board instead of sinking into the quiet bucket" — a vocabulary it
    /// grew for exactly this situation.
    ///
    /// `state` is the kotae outcome word (`refused` / `blind`), so the JSON
    /// and the human table cannot disagree about what happened. `path` is
    /// empty because there is no directory to land in, matching the existing
    /// convention for `missing`.
    pub(crate) fn unreachable(workspace: &str, answer: &DiscoveryAnswer<()>) -> Self {
        Self {
            name: format!("{workspace} (workspace)"),
            path: String::new(),
            state: answer.outcome().to_owned(),
            clean_against_remote: None,
            unreachable_because: answer.because().map(ToOwned::to_owned),
            ahead: None,
            behind: None,
            dirty_count: None,
        }
    }

    pub(crate) fn is_quiet(&self) -> bool {
        self.state == StateWord::Clean.as_str() || self.state == StateWord::Unborn.as_str()
    }

    pub(crate) fn new(entry: &RepoEntry, base_dir: &std::path::Path) -> Self {
        let path = if matches!(entry.status, RepoStatus::Missing) {
            String::new()
        } else {
            base_dir.join(&entry.name).to_string_lossy().into_owned()
        };
        let clean_against_remote = match &entry.status {
            RepoStatus::Clean(witness) => Some(witness.remote().to_string()),
            _ => None,
        };
        Self {
            name: entry.name.clone(),
            path,
            state: entry.status.to_string(),
            clean_against_remote,
            unreachable_because: None,
            ahead: entry.facts.ahead,
            behind: entry.facts.behind,
            dirty_count: entry.facts.dirty_count,
        }
    }
}

pub(crate) fn facts_note(facts: &RepoFacts) -> String {
    let mut parts = Vec::new();
    if let Some(n) = facts.dirty_count.filter(|n| *n > 0) {
        parts.push(format!("{n} changed"));
    }
    match (facts.ahead, facts.behind) {
        (Some(a), Some(b)) if a > 0 && b > 0 => parts.push(format!("ahead {a}, behind {b}")),
        (Some(a), Some(_)) if a > 0 => parts.push(format!("ahead {a}")),
        (Some(_), Some(b)) if b > 0 => parts.push(format!("behind {b}")),
        (Some(a), None) if a > 0 => parts.push(format!("{a} on no remote")),
        _ => {}
    }
    if let Some(branch) = &facts.branch {
        parts.push(format!("on {branch}"));
    }
    parts.join(", ")
}

pub(crate) fn print_status(workspace_name: &str, entries: &[RepoEntry], problems_only: bool) {
    let count = |word: StateWord| entries.iter().filter(|e| e.status.word() == word).count();

    println!("{}", format!("workspace: {workspace_name}").bold());
    println!();

    for entry in entries {
        if problems_only && entry.status.word().is_quiet() {
            continue;
        }
        let icon = match &entry.status {
            RepoStatus::Clean(_) => "ok".green().to_string(),
            RepoStatus::Dirty => "!!".yellow().to_string(),
            RepoStatus::Stuck => "RB".red().bold().to_string(),
            // Loudest marker in the table: an unbacked repo is the one
            // state no local action can fix and the one tend used to
            // call "ok".
            RepoStatus::NoRemote => "!R".red().bold().to_string(),
            RepoStatus::Missing => "--".red().to_string(),
            RepoStatus::Unknown => "??".cyan().to_string(),
            RepoStatus::Ahead => "^^".yellow().bold().to_string(),
            RepoStatus::NoUpstream => "!U".yellow().bold().to_string(),
            RepoStatus::Behind => "vv".cyan().to_string(),
            RepoStatus::Unborn => "()".dimmed().to_string(),
        };
        let note = match &entry.status {
            RepoStatus::NoRemote => "  <- history exists on this machine only"
                .red()
                .bold()
                .to_string(),
            _ => match facts_note(&entry.facts) {
                n if n.is_empty() => String::new(),
                n => format!("  ({n})"),
            },
        };
        println!("  [{icon}] {:<40} {}{note}", entry.name, entry.status);
    }

    println!();
    println!(
        "  {} clean, {} dirty, {} ahead, {} no-upstream, {} behind, {} unborn, {} stuck, {} no-remote, {} missing, {} unknown",
        count(StateWord::Clean).to_string().green(),
        count(StateWord::Dirty).to_string().yellow(),
        count(StateWord::Ahead).to_string().yellow().bold(),
        count(StateWord::NoUpstream).to_string().yellow().bold(),
        count(StateWord::Behind).to_string().cyan(),
        count(StateWord::Unborn).to_string().dimmed(),
        count(StateWord::Stuck).to_string().red().bold(),
        count(StateWord::NoRemote).to_string().red().bold(),
        count(StateWord::Missing).to_string().red(),
        count(StateWord::Unknown).to_string().cyan(),
    );
}

/// Print sync summary — cloned / already-present / FAILED.
///
/// ── ★ "all N repos present" WAS A CLAIM ABOUT REPOS NOT ON DISK ──────
/// Failed clones counted toward neither bucket, so a workspace where every
/// clone failed arrived here as `cloned = 0` and printed an affirmative
/// completeness claim. The failure count is printed unconditionally when
/// non-zero, and the all-present line now requires that nothing failed —
/// "nothing needed cloning" and "nothing COULD be cloned" were the same
/// sentence.
pub(crate) fn print_sync_summary(
    workspace_name: &str,
    cloned: usize,
    present: usize,
    failed: usize,
) {
    if cloned == 0 && failed == 0 {
        println!("{}: all {} repos present", workspace_name.bold(), present);
        return;
    }
    let mut parts = Vec::new();
    if cloned > 0 {
        parts.push(format!("cloned {}", cloned.to_string().green()));
    }
    if present > 0 {
        parts.push(format!("{present} already present"));
    }
    if failed > 0 {
        parts.push(format!("{} FAILED", failed.to_string().red().bold()));
    }
    println!("{}: {}", workspace_name.bold(), parts.join(", "));
}

/// Print the full list of repos in a workspace.
pub(crate) fn print_repo_list(workspace_name: &str, repos: &[String]) {
    println!("{} ({} repos):", workspace_name.bold(), repos.len());
    for repo in repos {
        println!("  {repo}");
    }
}

/// Print discovered repos for a GitHub org.
pub(crate) fn print_discover_results(org: &str, repos: &[String]) {
    println!(
        "discovered {} repos in {}:",
        repos.len().to_string().green(),
        org.bold()
    );
    for repo in repos {
        println!("  {repo}");
    }
}

/// Print daemon cycle start banner with timestamp.
pub(crate) fn print_daemon_cycle_start(cycle: u64) {
    let now = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
    println!(
        "[{}] {} cycle {}",
        now,
        "daemon:".bold(),
        cycle.to_string().cyan()
    );
}

/// Print daemon cycle completion with workspace count.
pub(crate) fn print_daemon_cycle_done(cycle: u64, workspaces: usize) {
    let now = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
    println!(
        "[{}] {} cycle {} done ({} workspaces)",
        now,
        "daemon:".bold(),
        cycle,
        workspaces.to_string().green()
    );
}

/// Print pull summary (updated, up-to-date, dirty-skipped, etc.).
pub(crate) fn print_pull_summary(workspace_name: &str, summary: &PullSummary) {
    println!(
        "{}: {} updated, {} up-to-date, {} dirty skipped, {} no-remote, {} empty, {} not pullable, {} backed off, {} missing, {} failed, {} not reached",
        workspace_name.bold(),
        summary.updated.to_string().green(),
        summary.up_to_date.to_string().cyan(),
        summary.dirty_skipped.to_string().yellow(),
        summary.no_remote_skipped.to_string().red().bold(),
        summary.empty_skipped.to_string().yellow(),
        summary.unpullable_skipped.to_string().yellow(),
        summary.backed_off.to_string().yellow(),
        summary.missing_skipped.to_string().red(),
        summary.failed.to_string().red(),
        summary.not_reached.to_string().yellow(),
    );
}

pub(crate) fn print_ahead_pushed(workspace_name: &str, pushed: &crate::push_ahead::Pushed) {
    match &pushed.result {
        Ok(()) => println!(
            "{}: pushed {} {} ({} ahead) to {}",
            workspace_name.bold(),
            pushed.repo,
            pushed.plan.branch,
            pushed.plan.ahead,
            pushed.plan.remote,
        ),
        Err(e) => eprintln!(
            "{}: push of {} {} {}: {e}",
            workspace_name.bold(),
            pushed.repo,
            pushed.plan.branch,
            "FAILED".red().bold(),
        ),
    }
}

/// Print fetch summary (fetched vs skipped counts).
pub(crate) fn print_fetch_summary(workspace_name: &str, fetched: usize, skipped: usize) {
    if fetched == 0 && skipped == 0 {
        return;
    }
    println!(
        "{}: fetched {}, skipped {}",
        workspace_name.bold(),
        fetched.to_string().green(),
        skipped.to_string().yellow(),
    );
}

/// Print a daemon-level error for a workspace.
pub(crate) fn print_daemon_error(workspace_name: &str, err: &anyhow::Error) {
    let now = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
    eprintln!(
        "[{}] {}: {} {}",
        now,
        "error".red().bold(),
        workspace_name,
        err
    );
}

/// Print daemon sleep interval.
pub(crate) fn print_daemon_sleeping(interval: u64) {
    let now = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
    println!("[{}] {} sleeping {}s", now, "daemon:".bold(), interval);
}

pub(crate) fn print_flake_plan(
    workspace_name: &str,
    changed: &str,
    plan: &crate::flake_flow::FlowPlan,
) {
    println!("{}", format!("workspace: {workspace_name}").bold());
    println!("  changed: {}", changed.cyan());
    let levels = plan.levels();
    println!(
        "  plan ({} steps, {} levels):",
        plan.steps.len().to_string().green(),
        levels.len()
    );
    for (n, level) in levels.iter().enumerate() {
        println!("    level {n}:");
        for step in level {
            let after: Vec<&str> = step.parents.iter().map(|p| p.repo.as_str()).collect();
            if after.is_empty() {
                println!(
                    "      {} → nix flake update {}",
                    step.repo.bold(),
                    step.inputs.join(" ")
                );
            } else {
                println!(
                    "      {} → nix flake update {}  (after {})",
                    step.repo.bold(),
                    step.inputs.join(" "),
                    after.join(", ")
                );
            }
        }
    }
    println!();
}

pub(crate) fn print_flake_step_partial(repo: &str, inputs: &[String], parent: &str) {
    println!(
        "  [{}] {} runs without {} ({} blocked)",
        "~~".yellow(),
        repo,
        inputs.join(" "),
        parent
    );
}

pub(crate) fn print_flow_report(workspace_name: &str, report: &crate::flake_flow::FlowReport) {
    println!("\n  {} per step:", workspace_name.bold());
    for line in report.lines() {
        println!("    {line}");
    }
}

/// Print a flake update step starting.
pub(crate) fn print_flake_step_start(step: usize, total: usize, repo: &str, inputs: &[String]) {
    println!(
        "  [{}/{}] {} nix flake update {}",
        step,
        total,
        repo.bold(),
        inputs.join(" ")
    );
}

/// Print a successful flake update step.
pub(crate) fn print_flake_step_done(repo: &str) {
    println!("  [{}] {} committed and pushed", "ok".green(), repo);
}

/// Print a dry-run skip indicator.
pub(crate) fn print_flake_step_dry_run() {
    println!("  [{}] (dry-run, skipped)", ">>".yellow());
}

/// Print a step the chain stepped OVER, with the reason.
///
/// Deliberately loud (`!!`, yellow) and deliberately not fatal: the whole
/// point is that the run continues, so this line is the only record that a
/// repo was left behind. A silent skip would be worse than the abort it
/// replaces — the operator would believe the fleet was updated.
pub(crate) fn print_flake_step_blocked(repo: &str, why: &str) {
    println!("  [{}] {} BLOCKED — {}", "!!".yellow(), repo, why);
}

/// Print indicator that flake.lock was unchanged.
pub(crate) fn print_flake_step_no_changes(repo: &str) {
    println!("  [{}] {} flake.lock unchanged", "==".cyan(), repo);
}

/// Print chain completion summary.
///
/// ── ★ PRINT WHAT WAS MEASURED, NOT WHAT WAS ATTEMPTED ────────────────
/// The caller used to pass `chain.len()` — the number of steps TRIED — into
/// a parameter named `updated`, so blocked, unchanged and skipped steps all
/// rendered as updates. A run in which every repo was blocked printed
/// "done: 12 updated".
///
/// `blocked` is printed even when zero updates happened, because "no repos
/// needed updating" and "no repo could be updated" are opposite facts that
/// looked identical on this line.
pub(crate) fn print_flake_chain_complete(updated: usize, blocked: usize) {
    if updated == 0 && blocked == 0 {
        println!("\n  {}", "no repos needed updating".cyan());
    } else {
        let mut line = String::new();
        if updated > 0 {
            line.push_str(&updated.to_string().green().to_string());
            line.push_str(" updated");
        }
        if blocked > 0 {
            if !line.is_empty() {
                line.push_str(", ");
            }
            line.push_str(&blocked.to_string().yellow().to_string());
            line.push_str(" BLOCKED");
        }
        println!("\n  {} {}", "done:".green().bold(), line);
    }
}

/// Print watch cycle summary.
pub(crate) fn print_watch_summary(workspace_name: &str, summary: &watch::WatchSummary) {
    if summary.new_versions == 0
        && summary.file_changes == 0
        && summary.flake_input_updates == 0
        && summary.flake_refreshed == 0
    {
        println!(
            "{}: watched {} repos, no new versions",
            workspace_name.bold(),
            summary.checked,
        );
    } else {
        let mut parts = Vec::new();
        if summary.new_versions > 0 {
            parts.push(format!(
                "{} new versions",
                summary.new_versions.to_string().green()
            ));
        }
        if summary.file_changes > 0 {
            parts.push(format!(
                "{} file changes",
                summary.file_changes.to_string().green()
            ));
        }
        if summary.flake_input_updates > 0 {
            parts.push(format!(
                "{} flake input updates",
                summary.flake_input_updates.to_string().green()
            ));
        }
        if summary.flake_refreshed > 0 {
            parts.push(format!(
                "{} flake refreshed",
                summary.flake_refreshed.to_string().green()
            ));
        }
        println!(
            "{}: watched {} repos, {} detected",
            workspace_name.bold(),
            summary.checked,
            parts.join(", "),
        );
    }
    if summary.errors > 0 {
        println!("  {} repos had errors", summary.errors.to_string().yellow(),);
    }
}

/// Print a flake refresh skip with reason.
pub(crate) fn print_flake_refresh_skip(repo: &str, reason: &str) {
    println!("  [{}] {} ({})", "--".cyan(), repo, reason,);
}

/// Print a successful flake refresh.
pub(crate) fn print_flake_refresh_updated(repo: &str) {
    println!("  [{}] {} refreshed and pushed", "ok".green(), repo.bold());
}

/// Print indicator that flake.lock was unchanged after refresh.
pub(crate) fn print_flake_refresh_no_changes(repo: &str) {
    println!("  [{}] {} flake.lock unchanged", "==".cyan(), repo);
}

/// Print a flake refresh error.
pub(crate) fn print_flake_refresh_error(repo: &str, err: &str) {
    eprintln!("  [{}] {} {}", "!!".red(), repo, err,);
}

/// Print a newly detected version.
pub(crate) fn print_watch_new_version(repo: &str, version: &str, tag: &str) {
    println!(
        "  [{}] {} {} (tag: {})",
        "new".green(),
        repo.bold(),
        version,
        tag,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(status: RepoStatus, facts: RepoFacts) -> RepoEntry {
        RepoEntry {
            name: "tend".into(),
            status,
            facts,
        }
    }

    #[test]
    fn the_status_row_keeps_every_existing_key_and_adds_counts_only_when_measured() {
        let ahead = entry(
            RepoStatus::Ahead,
            RepoFacts {
                branch: Some("main".into()),
                ahead: Some(2),
                behind: Some(0),
                dirty_count: Some(0),
            },
        );
        let row = StatusJsonRow::new(&ahead, std::path::Path::new("/w"));
        let json = serde_json::to_value(&row).unwrap();
        assert_eq!(json["name"], "tend");
        assert_eq!(json["path"], "/w/tend");
        assert_eq!(json["state"], "ahead");
        assert!(json
            .as_object()
            .unwrap()
            .contains_key("clean_against_remote"));
        assert_eq!(json["ahead"], 2);
        assert_eq!(json["behind"], 0);
        assert_eq!(json["dirty_count"], 0);
        assert!(!row.is_quiet());

        let missing = StatusJsonRow::new(
            &entry(RepoStatus::Missing, RepoFacts::default()),
            std::path::Path::new("/w"),
        );
        let json = serde_json::to_value(&missing).unwrap();
        assert_eq!(json["path"], "");
        for absent in ["ahead", "behind", "dirty_count", "unreachable_because"] {
            assert!(
                json.get(absent).is_none(),
                "{absent} must be omitted: {json}"
            );
        }

        let unborn = StatusJsonRow::new(
            &entry(RepoStatus::Unborn, RepoFacts::default()),
            std::path::Path::new("/w"),
        );
        assert!(unborn.is_quiet(), "--problems hides unborn");
    }

    #[test]
    fn the_human_note_names_counts_and_branch() {
        let note = facts_note(&RepoFacts {
            branch: Some("feat".into()),
            ahead: Some(3),
            behind: None,
            dirty_count: Some(2),
        });
        assert_eq!(note, "2 changed, 3 on no remote, on feat");
        let diverged = facts_note(&RepoFacts {
            branch: Some("main".into()),
            ahead: Some(1),
            behind: Some(4),
            dirty_count: Some(0),
        });
        assert_eq!(diverged, "ahead 1, behind 4, on main");
    }
}
