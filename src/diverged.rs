use std::path::Path;
use std::process::Command;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

/// What the daemon does with a clean clone whose branch has commits of its
/// own and is behind its upstream: a fast-forward is refused, so without this
/// the clone stays behind and is never brought up to date.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default)]
pub struct DivergedConfig {
    /// Rebase a diverged clone onto its upstream. Off leaves it as it is.
    pub enabled: bool,
    /// Hours since the newest local-only commit before the clone is touched,
    /// so a commit an agent is about to push is never rewritten under it.
    pub min_age_hours: u64,
    /// When the rebase conflicts and every local-only commit changes only
    /// `flake.lock`, drop them: a lock bump is remade by its own command, and
    /// the upstream has moved the lock since.
    pub drop_lock_bumps: bool,
}

impl Default for DivergedConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            min_age_hours: 24,
            drop_lock_bumps: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Settled {
    Rebased,
    DroppedLockBumps { commits: Vec<String> },
}

impl Settled {
    pub(crate) fn describe(&self) -> String {
        match self {
            Self::Rebased => "rebased onto its upstream".to_string(),
            Self::DroppedLockBumps { commits } => {
                format!("dropped stale flake.lock bumps {}", commits.join(" "))
            }
        }
    }
}

/// What the daemon does with a clone that has uncommitted changes and is
/// behind its upstream with no commits of its own.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default)]
pub struct DirtyConfig {
    /// Fast-forward beneath the uncommitted changes. git refuses when the
    /// upstream touches a changed path, and then the clone is left as it is.
    pub fast_forward: bool,
    /// Minutes since the newest changed path was written, so a tree an agent
    /// is editing now is never moved under it.
    pub min_idle_minutes: u64,
    /// When the fast-forward is refused and every changed path is a lock file
    /// named here, set the changes aside under `refs/tend/set-aside/<time>`
    /// and fast-forward: a lock is remade by its own command, and the upstream
    /// has moved it since.
    pub set_aside_locks: Vec<String>,
}

impl Default for DirtyConfig {
    fn default() -> Self {
        Self {
            fast_forward: true,
            min_idle_minutes: 30,
            set_aside_locks: [
                "flake.lock",
                "Cargo.lock",
                "Cargo.gen.lock",
                "Bluefile.lock",
                "Chart.lock",
            ]
            .map(String::from)
            .to_vec(),
        }
    }
}

fn shared() -> &'static Mutex<(DivergedConfig, DirtyConfig)> {
    static SHARED: OnceLock<Mutex<(DivergedConfig, DirtyConfig)>> = OnceLock::new();
    SHARED.get_or_init(Mutex::default)
}

pub(crate) fn configure(diverged: DivergedConfig, dirty: DirtyConfig) {
    *shared().lock() = (diverged, dirty);
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

pub(crate) fn settle(repo: &Path) -> Option<Settled> {
    let policy = shared().lock().0.clone();
    settle_with(repo, &policy, now_secs())
}

pub(crate) fn fast_forward_dirty(repo: &Path) -> bool {
    let policy = shared().lock().1.clone();
    fast_forward_dirty_with(repo, &policy, now_secs())
}

pub(crate) fn fast_forward_dirty_with(repo: &Path, policy: &DirtyConfig, now: u64) -> bool {
    if !policy.fast_forward
        || git_out(repo, &["rev-list", "--count", "HEAD..@{u}"]).as_deref() == Some("0")
        || git_out(repo, &["rev-list", "--count", "@{u}..HEAD"]).as_deref() != Some("0")
    {
        return false;
    }
    let Ok(status) = Command::new("git")
        .args(["status", "--porcelain=v1", "-z", "--untracked-files=all"])
        .current_dir(repo)
        .output()
    else {
        return false;
    };
    let listing = String::from_utf8_lossy(&status.stdout);
    let paths: Vec<&str> = listing
        .split('\0')
        .filter(|e| e.len() > 3)
        .map(|e| &e[3..])
        .collect();
    let newest = paths
        .iter()
        .filter_map(|p| std::fs::symlink_metadata(repo.join(p)).ok())
        .filter_map(|m| m.modified().ok())
        .filter_map(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .max()
        .unwrap_or(0);
    if now.saturating_sub(newest) < policy.min_idle_minutes.saturating_mul(60) {
        return false;
    }
    git_ok(repo, &["merge", "--ff-only", "--quiet", "@{u}"])
        || set_aside_locks_then_fast_forward(repo, policy, &paths, now)
}

fn set_aside_locks_then_fast_forward(
    repo: &Path,
    policy: &DirtyConfig,
    paths: &[&str],
    now: u64,
) -> bool {
    let is_lock = |p: &&str| {
        let name = p.rsplit('/').next().unwrap_or(p);
        policy.set_aside_locks.iter().any(|l| l == name)
    };
    if paths.is_empty() || !paths.iter().all(is_lock) {
        return false;
    }
    let mut push = vec!["stash", "push", "--quiet", "--include-untracked", "-m", "tend: lock edits set aside for the upstream", "--"];
    push.extend(paths.iter().copied());
    if !git_ok(repo, &push) {
        return false;
    }
    let aside = format!("refs/tend/set-aside/{now}");
    if !git_ok(repo, &["update-ref", &aside, "refs/stash"]) {
        git_ok(repo, &["stash", "pop", "--quiet"]);
        return false;
    }
    git_ok(repo, &["stash", "drop", "--quiet"]);
    if git_ok(repo, &["merge", "--ff-only", "--quiet", "@{u}"]) {
        return true;
    }
    git_ok(repo, &["stash", "apply", "--quiet", &aside]);
    false
}

fn git_out(repo: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .args(args)
        .current_dir(repo)
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn git_ok(repo: &Path, args: &[&str]) -> bool {
    Command::new("git")
        .args(args)
        .current_dir(repo)
        .output()
        .is_ok_and(|o| o.status.success())
}

pub(crate) fn settle_with(repo: &Path, policy: &DivergedConfig, now: u64) -> Option<Settled> {
    if !policy.enabled {
        return None;
    }
    let newest: u64 = git_out(repo, &["log", "-1", "--format=%ct", "@{u}..HEAD"])?
        .parse()
        .ok()?;
    if now.saturating_sub(newest) < policy.min_age_hours.saturating_mul(3600) {
        return None;
    }
    if git_ok(repo, &["-c", "core.hooksPath=/dev/null", "rebase", "--quiet", "@{u}"]) {
        return Some(Settled::Rebased);
    }
    git_ok(repo, &["rebase", "--abort"]);
    if !policy.drop_lock_bumps {
        return None;
    }
    let files = git_out(repo, &["log", "--format=", "--name-only", "@{u}..HEAD"])?;
    let mut touched = files.lines().filter(|l| !l.is_empty()).peekable();
    touched.peek()?;
    if !touched.all(|f| f == "flake.lock") {
        return None;
    }
    let commits: Vec<String> = git_out(repo, &["rev-list", "@{u}..HEAD"])?
        .lines()
        .map(|s| s.chars().take(12).collect())
        .collect();
    git_ok(repo, &["reset", "--quiet", "--hard", "@{u}"])
        .then_some(Settled::DroppedLockBumps { commits })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn git(repo: &Path, args: &[&str]) {
        let status = Command::new("git")
            .args(args)
            .current_dir(repo)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed in {}", repo.display());
    }

    fn write_commit(repo: &Path, file: &str, content: &str, msg: &str) {
        std::fs::write(repo.join(file), content).unwrap();
        git(repo, &["add", "."]);
        git(repo, &["commit", "-q", "--no-verify", "-m", msg]);
    }

    fn head(repo: &Path) -> String {
        git_out(repo, &["rev-parse", "HEAD"]).unwrap()
    }

    fn upstream(repo: &Path) -> String {
        git_out(repo, &["rev-parse", "@{u}"]).unwrap()
    }

    fn configure_identity(repo: &Path) {
        git(repo, &["config", "user.email", "t@t"]);
        git(repo, &["config", "user.name", "t"]);
        git(repo, &["config", "commit.gpgsign", "false"]);
    }

    fn fixture(name: &str) -> (PathBuf, PathBuf, PathBuf) {
        let tmp = std::env::temp_dir().join(format!("tend-diverged-{name}-{}", std::process::id()));
        std::fs::remove_dir_all(&tmp).ok();
        std::fs::create_dir_all(&tmp).unwrap();
        let upstream = tmp.join("upstream.git");
        git(&tmp, &["init", "-q", "--bare", "-b", "main", upstream.to_str().unwrap()]);
        let seed = tmp.join("seed");
        git(&tmp, &["clone", "-q", upstream.to_str().unwrap(), "seed"]);
        configure_identity(&seed);
        write_commit(&seed, "flake.lock", "{\"v\": 1}\n", "seed");
        write_commit(&seed, "a", "1\n", "seed a");
        git(&seed, &["push", "-q", "origin", "main"]);
        git(&tmp, &["clone", "-q", upstream.to_str().unwrap(), "subject"]);
        let subject = tmp.join("subject");
        configure_identity(&subject);
        (tmp, subject, seed)
    }

    fn diverge(subject: &Path, pusher: &Path, file: &str, ours: &str, theirs: &str) {
        write_commit(pusher, file, theirs, "theirs");
        git(pusher, &["push", "-q", "origin", "main"]);
        write_commit(subject, file, ours, "ours");
        git(subject, &["fetch", "-q"]);
    }

    fn stale() -> DivergedConfig {
        DivergedConfig {
            min_age_hours: 0,
            ..DivergedConfig::default()
        }
    }

    fn later() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 10
    }

    #[test]
    fn a_stale_divergence_that_rebases_cleanly_is_rebased_onto_its_upstream() {
        let (tmp, subject, pusher) = fixture("rebase");
        write_commit(&pusher, "b", "2\n", "theirs");
        git(&pusher, &["push", "-q", "origin", "main"]);
        write_commit(&subject, "c", "3\n", "ours");
        git(&subject, &["fetch", "-q"]);
        assert_eq!(settle_with(&subject, &stale(), later()), Some(Settled::Rebased));
        assert_eq!(
            git_out(&subject, &["rev-list", "--count", "HEAD..@{u}"]).unwrap(),
            "0"
        );
        assert!(subject.join("c").exists() && subject.join("b").exists());
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn a_stale_lock_bump_that_conflicts_is_dropped_for_the_upstream() {
        let (tmp, subject, pusher) = fixture("lock");
        diverge(&subject, &pusher, "flake.lock", "{\"v\": 2}\n", "{\"v\": 3}\n");
        let settled = settle_with(&subject, &stale(), later());
        assert!(
            matches!(settled, Some(Settled::DroppedLockBumps { ref commits }) if commits.len() == 1),
            "{settled:?}"
        );
        assert_eq!(head(&subject), upstream(&subject));
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn a_conflicting_commit_that_is_not_a_lock_bump_is_kept() {
        let (tmp, subject, pusher) = fixture("keep");
        diverge(&subject, &pusher, "a", "ours\n", "theirs\n");
        let before = head(&subject);
        assert_eq!(settle_with(&subject, &stale(), later()), None);
        assert_eq!(head(&subject), before);
        assert!(!subject.join(".git/rebase-merge").exists());
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn a_fresh_divergence_and_a_disabled_policy_are_left_alone() {
        let (tmp, subject, pusher) = fixture("fresh");
        diverge(&subject, &pusher, "flake.lock", "{\"v\": 2}\n", "{\"v\": 3}\n");
        let before = head(&subject);
        assert_eq!(
            settle_with(&subject, &DivergedConfig::default(), later()),
            None
        );
        let off = DivergedConfig {
            enabled: false,
            ..stale()
        };
        assert_eq!(settle_with(&subject, &off, later()), None);
        assert_eq!(head(&subject), before);
        std::fs::remove_dir_all(&tmp).ok();
    }

    fn behind_with_a_local_edit(name: &str, upstream_file: &str) -> (PathBuf, PathBuf, String) {
        let (tmp, subject, pusher) = fixture(name);
        write_commit(&pusher, upstream_file, "theirs\n", "theirs");
        git(&pusher, &["push", "-q", "origin", "main"]);
        git(&subject, &["fetch", "-q"]);
        std::fs::write(subject.join("a"), "local edit\n").unwrap();
        std::fs::write(subject.join("scratch"), "new\n").unwrap();
        let before = head(&subject);
        (tmp, subject, before)
    }

    fn idle() -> u64 {
        later() + 3600
    }

    #[test]
    fn an_idle_dirty_clone_is_fast_forwarded_beneath_its_changes() {
        let (tmp, subject, _) = behind_with_a_local_edit("dirty-ff", "b");
        assert!(fast_forward_dirty_with(&subject, &DirtyConfig::default(), idle()));
        assert_eq!(head(&subject), upstream(&subject));
        assert_eq!(std::fs::read_to_string(subject.join("a")).unwrap(), "local edit\n");
        assert!(subject.join("scratch").exists() && subject.join("b").exists());
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn an_upstream_change_to_an_edited_path_leaves_the_clone_alone() {
        let (tmp, subject, before) = behind_with_a_local_edit("dirty-clash", "a");
        assert!(!fast_forward_dirty_with(&subject, &DirtyConfig::default(), idle()));
        assert_eq!(head(&subject), before);
        assert_eq!(std::fs::read_to_string(subject.join("a")).unwrap(), "local edit\n");
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn a_fresh_edit_an_off_switch_and_a_local_commit_leave_the_clone_alone() {
        let (tmp, subject, before) = behind_with_a_local_edit("dirty-hold", "b");
        assert!(!fast_forward_dirty_with(&subject, &DirtyConfig::default(), later()));
        let off = DirtyConfig {
            fast_forward: false,
            ..DirtyConfig::default()
        };
        assert!(!fast_forward_dirty_with(&subject, &off, idle()));
        assert_eq!(head(&subject), before);
        write_commit(&subject, "c", "3\n", "ours");
        std::fs::write(subject.join("a"), "edit again\n").unwrap();
        let ahead = head(&subject);
        assert!(!fast_forward_dirty_with(&subject, &DirtyConfig::default(), idle()));
        assert_eq!(head(&subject), ahead);
        std::fs::remove_dir_all(&tmp).ok();
    }

    fn set_aside_refs(repo: &Path) -> Vec<String> {
        git_out(repo, &["for-each-ref", "--format=%(refname)", "refs/tend/set-aside"])
            .unwrap_or_default()
            .lines()
            .map(String::from)
            .collect()
    }

    #[test]
    fn a_stale_lock_edit_is_set_aside_and_the_clone_fast_forwarded() {
        let (tmp, subject, pusher) = fixture("lock-aside");
        write_commit(&pusher, "flake.lock", "{\"v\": 3}\n", "theirs");
        std::fs::create_dir_all(pusher.join("chart")).unwrap();
        write_commit(&pusher, "chart/Chart.lock", "theirs\n", "chart lock");
        git(&pusher, &["push", "-q", "origin", "main"]);
        git(&subject, &["fetch", "-q"]);
        std::fs::write(subject.join("flake.lock"), "{\"v\": 2}\n").unwrap();
        git(&subject, &["add", "flake.lock"]);
        std::fs::create_dir_all(subject.join("chart")).unwrap();
        std::fs::write(subject.join("chart/Chart.lock"), "ours\n").unwrap();
        assert!(fast_forward_dirty_with(&subject, &DirtyConfig::default(), idle()));
        assert_eq!(head(&subject), upstream(&subject));
        assert_eq!(git_out(&subject, &["status", "--porcelain"]).unwrap(), "");
        let aside = set_aside_refs(&subject);
        assert_eq!(aside.len(), 1, "{aside:?}");
        let kept = git_out(&subject, &["show", &format!("{}:flake.lock", aside[0])]).unwrap();
        assert_eq!(kept, "{\"v\": 2}");
        assert_eq!(git_out(&subject, &["stash", "list"]).unwrap(), "");
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn a_lock_edit_beside_another_edit_is_not_set_aside() {
        let (tmp, subject, pusher) = fixture("lock-mixed");
        write_commit(&pusher, "flake.lock", "{\"v\": 3}\n", "theirs");
        git(&pusher, &["push", "-q", "origin", "main"]);
        git(&subject, &["fetch", "-q"]);
        std::fs::write(subject.join("flake.lock"), "{\"v\": 2}\n").unwrap();
        std::fs::write(subject.join("a"), "work\n").unwrap();
        let before = head(&subject);
        assert!(!fast_forward_dirty_with(&subject, &DirtyConfig::default(), idle()));
        assert_eq!(head(&subject), before);
        assert_eq!(std::fs::read_to_string(subject.join("flake.lock")).unwrap(), "{\"v\": 2}\n");
        assert!(set_aside_refs(&subject).is_empty());
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn a_dirty_or_diverged_clone_is_fetched_by_the_pull() {
        let (tmp, subject, pusher) = fixture("fetch");
        std::fs::write(subject.join("a"), "edited\n").unwrap();
        write_commit(&pusher, "b", "2\n", "theirs");
        git(&pusher, &["push", "-q", "origin", "main"]);
        assert_eq!(
            crate::sync::pull_one_repo(&subject, true, "s").unwrap(),
            crate::sync::PullOutcome::DirtySkipped
        );
        assert_eq!(upstream(&subject), head(&pusher), "a dirty clone was not fetched");
        git(&subject, &["checkout", "-q", "--", "a"]);
        write_commit(&subject, "c", "3\n", "ours");
        write_commit(&pusher, "d", "4\n", "theirs again");
        git(&pusher, &["push", "-q", "origin", "main"]);
        let _ = crate::sync::pull_one_repo(&subject, true, "s").unwrap();
        assert_eq!(upstream(&subject), head(&pusher), "a diverged clone was not fetched");
        std::fs::remove_dir_all(&tmp).ok();
    }
}
