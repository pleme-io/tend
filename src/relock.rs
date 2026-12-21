//! `tend relock`: rewrite each flake.lock commit in the push range to its
//! parent's lock plus the update its message names (`nix flake update a b`,
//! the names ending at the first `;` or `(`; no clause runs `nix flake lock`).
//! The nix pre-push gate (`lib/flake-gate/backwards.b`) refuses a lock commit
//! that is not that reproduction and names this verb as the repair. It fetches
//! the upstream first; a range that holds a merge commit, or a branch that
//! fell behind its upstream, is replayed linearly onto the upstream, merges
//! dropped, so one run always leaves a branch the gate accepts.

use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};
use std::process::Command;

pub(crate) fn named_inputs(message: &str) -> Option<Vec<String>> {
    let (_, rest) = message.split_once("nix flake update")?;
    let line = rest.lines().next().unwrap_or("");
    let head = line.split([';', '(']).next().unwrap_or("");
    Some(
        head.split_whitespace()
            .map(|w| w.split(',').next().unwrap_or("").to_string())
            .filter(|w| !w.is_empty())
            .collect(),
    )
}

pub(crate) fn nix_args(names: Option<&[String]>) -> Vec<String> {
    match names {
        None => vec!["flake".into(), "lock".into()],
        Some(names) => ["flake", "update"]
            .iter()
            .map(|s| s.to_string())
            .chain(names.iter().cloned())
            .collect(),
    }
}

pub(crate) trait Locker {
    fn relock(&self, dir: &Path, names: Option<&[String]>) -> Result<()>;
}

pub(crate) struct NixLocker;

impl Locker for NixLocker {
    fn relock(&self, dir: &Path, names: Option<&[String]>) -> Result<()> {
        let args = nix_args(names);
        let mut cmd = Command::new("nix");
        cmd.args(&args).current_dir(dir);
        let out = crate::watch::run_bounded_sync(
            cmd,
            crate::watch::SUBPROCESS_DEADLINE_SECS * 3,
            "nix flake update",
        )
        .with_context(|| format!("nix {}", args.join(" ")))?;
        if !out.status.success() {
            bail!(
                "nix {} failed: {}",
                args.join(" "),
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(())
    }
}

#[derive(Default)]
pub(crate) struct Git {
    pub envs: Vec<(String, String)>,
}

impl Git {
    fn run(&self, dir: &Path, args: &[&str]) -> Result<std::process::Output> {
        Command::new("git")
            .args(args)
            .current_dir(dir)
            .envs(self.envs.iter().map(|(k, v)| (k.as_str(), v.as_str())))
            .output()
            .with_context(|| format!("git {}", args.join(" ")))
    }

    fn out(&self, dir: &Path, args: &[&str]) -> Result<String> {
        let o = self.run(dir, args)?;
        if !o.status.success() {
            bail!(
                "git {} failed: {}",
                args.join(" "),
                String::from_utf8_lossy(&o.stderr).trim()
            );
        }
        Ok(String::from_utf8_lossy(&o.stdout).trim().to_string())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Relocked {
    pub old: String,
    pub new: String,
    pub command: String,
    pub changed: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RelockReport {
    pub head_before: String,
    pub head_after: String,
    pub relocked: Vec<Relocked>,
    pub applied: bool,
}

pub(crate) struct RelockOpts {
    pub repo: PathBuf,
    pub commit: Option<String>,
    pub dry_run: bool,
}

fn touches_lock(git: &Git, repo: &Path, commit: &str) -> Result<bool> {
    let files = git.out(
        repo,
        &["diff-tree", "--no-commit-id", "--name-only", "-r", commit],
    )?;
    Ok(files.lines().any(|f| f == "flake.lock"))
}

pub(crate) fn relock(opts: &RelockOpts, git: &Git, locker: &dyn Locker) -> Result<RelockReport> {
    let repo = git.out(&opts.repo, &["rev-parse", "--show-toplevel"])?;
    let repo = PathBuf::from(repo);
    if !git.out(&repo, &["status", "--porcelain"])?.is_empty() {
        bail!(
            "{} has uncommitted changes; commit or stash them first",
            repo.display()
        );
    }
    let head = git.out(&repo, &["rev-parse", "HEAD"])?;
    git.out(&repo, &["symbolic-ref", "-q", "HEAD"])
        .context("relock rewrites a branch; HEAD is detached")?;
    let upstream = git
        .out(&repo, &["rev-parse", "--abbrev-ref", "@{upstream}"])
        .context("relock reads the push range as @{upstream}..HEAD; this branch has no upstream")?;
    if let Some((remote, _)) = upstream.split_once('/') {
        git.out(&repo, &["fetch", "--quiet", remote])?;
    }
    let base = git.out(&repo, &["rev-parse", "@{upstream}"])?;
    let range = format!("{base}..{head}");
    let merges = !git
        .out(&repo, &["rev-list", "--merges", &range])?
        .is_empty();
    let behind = !git
        .run(&repo, &["merge-base", "--is-ancestor", &base, &head])?
        .status
        .success();
    let linearize = merges || behind;
    let commits: Vec<String> = git
        .out(&repo, &["rev-list", "--reverse", "--no-merges", &range])?
        .lines()
        .map(str::to_string)
        .collect();
    let targets: Vec<String> = match &opts.commit {
        Some(c) => {
            let full = git.out(
                &repo,
                &["rev-parse", "--verify", &format!("{c}^{{commit}}")],
            )?;
            if !commits.contains(&full) {
                bail!("{c} is not in the push range {range}");
            }
            vec![full]
        }
        None => commits
            .iter()
            .filter(|c| touches_lock(git, &repo, c).unwrap_or(false))
            .cloned()
            .collect(),
    };
    let (onto, first) = if linearize {
        (base.clone(), 0)
    } else {
        let Some(first) = commits.iter().position(|c| targets.contains(c)) else {
            return Ok(RelockReport {
                head_before: head.clone(),
                head_after: head,
                relocked: vec![],
                applied: false,
            });
        };
        (format!("{}^", commits[first]), first)
    };

    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let tree = std::env::temp_dir().join(format!("tend-relock-{}-{nanos}", std::process::id()));
    let tree_s = tree.to_string_lossy().to_string();
    git.out(
        &repo,
        &["worktree", "add", "--detach", "--quiet", &tree_s, &onto],
    )?;
    let replayed = replay(git, locker, &tree, &commits[first..], &targets);
    let _ = git.run(&repo, &["worktree", "remove", "--force", &tree_s]);
    let (head_after, relocked) = replayed?;

    let applied = !opts.dry_run;
    if applied {
        let now = git.out(&repo, &["rev-parse", "HEAD"])?;
        if now != head {
            bail!("HEAD moved from {head} to {now} during relock; nothing was rewritten");
        }
        git.out(&repo, &["reset", "--keep", &head_after])?;
    }
    Ok(RelockReport {
        head_before: head,
        head_after,
        relocked,
        applied,
    })
}

fn replay(
    git: &Git,
    locker: &dyn Locker,
    tree: &Path,
    commits: &[String],
    targets: &[String],
) -> Result<(String, Vec<Relocked>)> {
    let mut relocked = Vec::new();
    for c in commits {
        let picked = git.run(tree, &["cherry-pick", "--no-commit", c])?;
        let target = targets.contains(c);
        if target {
            let parent_lock = git.out(tree, &["show", "HEAD:flake.lock"])?;
            std::fs::write(tree.join("flake.lock"), format!("{parent_lock}\n"))
                .context("writing the parent lock")?;
            let message = git.out(tree, &["log", "-1", "--format=%B", c])?;
            let names = named_inputs(&message);
            locker.relock(tree, names.as_deref())?;
            git.out(tree, &["add", "flake.lock"])?;
        }
        let unmerged = git.out(tree, &["diff", "--name-only", "--diff-filter=U"])?;
        if !unmerged.is_empty() {
            let _ = git.run(tree, &["cherry-pick", "--abort"]);
            bail!(
                "replaying {c} left conflicts outside flake.lock: {}",
                unmerged.lines().collect::<Vec<_>>().join(" ")
            );
        }
        if !picked.status.success() && !target {
            bail!(
                "replaying {c} failed: {}",
                String::from_utf8_lossy(&picked.stderr).trim()
            );
        }
        git.out(tree, &["commit", "--quiet", "--allow-empty", "-C", c])?;
        if target {
            let new = git.out(tree, &["rev-parse", "HEAD"])?;
            let names = named_inputs(&git.out(tree, &["log", "-1", "--format=%B", c])?);
            let changed = git.out(tree, &["rev-parse", &format!("{c}:flake.lock")])?
                != git.out(tree, &["rev-parse", "HEAD:flake.lock"])?;
            relocked.push(Relocked {
                old: c.clone(),
                new,
                command: format!("nix {}", nix_args(names.as_deref()).join(" ")),
                changed,
            });
        }
    }
    Ok((git.out(tree, &["rev-parse", "HEAD"])?, relocked))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::FlakeGate;
    use crate::test_support::git as tgit;

    fn fixture(name: &str) -> String {
        std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/relock")
                .join(name),
        )
        .unwrap()
    }

    struct Newest;

    impl Locker for Newest {
        fn relock(&self, dir: &Path, names: Option<&[String]>) -> Result<()> {
            let path = dir.join("flake.lock");
            let mut lock: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&path)?)?;
            let newest: serde_json::Value = serde_json::from_str(&fixture("newest.json"))?;
            for name in names.unwrap_or(&[]) {
                lock["nodes"][name.as_str()]["locked"] = newest[name.as_str()].clone();
            }
            std::fs::write(&path, serde_json::to_string_pretty(&lock)? + "\n")?;
            Ok(())
        }
    }

    fn isolated() -> Git {
        Git {
            envs: [
                ("GIT_CONFIG_GLOBAL", "/dev/null"),
                ("GIT_CONFIG_NOSYSTEM", "1"),
                ("GIT_AUTHOR_NAME", "t"),
                ("GIT_AUTHOR_EMAIL", "t@t"),
                ("GIT_COMMITTER_NAME", "t"),
                ("GIT_COMMITTER_EMAIL", "t@t"),
            ]
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        }
    }

    fn commit_lock(dir: &Path, lock: &str, message: &str) {
        std::fs::write(dir.join("flake.lock"), fixture(lock)).unwrap();
        tgit(dir, &["add", "flake.lock"]);
        tgit(dir, &["commit", "-q", "-m", message]);
    }

    fn lock_at(dir: &Path, rev: &str) -> serde_json::Value {
        serde_json::from_str(&tgit(dir, &["show", &format!("{rev}:flake.lock")])).unwrap()
    }

    fn rev_of(lock: &serde_json::Value, input: &str) -> String {
        lock["nodes"][input]["locked"]["rev"]
            .as_str()
            .unwrap()
            .to_string()
    }

    fn repo_on_main() -> (tempfile::TempDir, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let origin = root.path().join("origin.git");
        let work = root.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        tgit(
            root.path(),
            &[
                "init",
                "-q",
                "--bare",
                "-b",
                "main",
                origin.to_str().unwrap(),
            ],
        );
        tgit(&work, &["init", "-q", "-b", "main"]);
        std::fs::write(work.join("flake.nix"), fixture("flake.nix")).unwrap();
        tgit(&work, &["add", "flake.nix"]);
        commit_lock(&work, "base.lock", "flake: a and b");
        commit_lock(
            &work,
            "main.lock",
            "flake.lock: nix flake update b (built: nix flake check)",
        );
        tgit(
            &work,
            &["remote", "add", "origin", origin.to_str().unwrap()],
        );
        tgit(&work, &["push", "-q", "-u", "origin", "main"]);
        (root, work)
    }

    #[test]
    fn every_tend_lock_writer_names_its_inputs_the_way_the_gate_reads_them() {
        let inputs = vec!["tend".to_string(), "blackmatter-tend".to_string()];
        for gate in [Some(FlakeGate::Eval), Some(FlakeGate::Build), None] {
            let msg = crate::flake::lock_commit_message(&inputs, gate);
            assert_eq!(named_inputs(&msg), Some(inputs.clone()), "{msg}");
        }
        assert_eq!(
            named_inputs(&crate::flake::lock_commit_message(
                &["blue".to_string()],
                None
            )),
            Some(vec!["blue".to_string()])
        );
        assert_eq!(
            named_inputs(&crate::config::FlakeRefreshConfig::default().commit_message),
            Some(vec![])
        );
    }

    #[test]
    fn a_hand_message_and_a_message_with_no_clause() {
        assert_eq!(
            named_inputs("flake.lock: nix flake update blue pangea-operator/bidama-shiryou rubrica; bidama-sodan follows blue"),
            Some(vec!["blue".into(), "pangea-operator/bidama-shiryou".into(), "rubrica".into()])
        );
        assert_eq!(named_inputs("flake.lock: nix flake update"), Some(vec![]));
        assert_eq!(
            named_inputs("flake.lock: nix flake update a, b"),
            Some(vec!["a".into(), "b".into()])
        );
        assert_eq!(named_inputs("tikkun.b lists shuugou's group_by"), None);
        assert_eq!(nix_args(None), vec!["flake", "lock"]);
        assert_eq!(
            nix_args(Some(&["a".to_string()])),
            vec!["flake", "update", "a"]
        );
    }

    #[test]
    fn a_rebased_lock_commit_that_carries_an_older_base_is_rewritten_from_its_parent() {
        let (_root, work) = repo_on_main();
        commit_lock(
            &work,
            "stale.lock",
            "flake.lock: nix flake update a (built: nix flake check)",
        );
        tgit(
            &work,
            &["commit", "-q", "--allow-empty", "-m", "after the lock"],
        );
        assert_eq!(rev_of(&lock_at(&work, "HEAD"), "b"), "b1");

        let report = relock(
            &RelockOpts {
                repo: work.clone(),
                commit: None,
                dry_run: false,
            },
            &isolated(),
            &Newest,
        )
        .unwrap();

        assert!(report.applied);
        assert_eq!(report.relocked.len(), 1);
        assert!(report.relocked[0].changed);
        assert_eq!(report.relocked[0].command, "nix flake update a");
        let lock = lock_at(&work, "HEAD");
        assert_eq!(rev_of(&lock, "a"), "a2");
        assert_eq!(rev_of(&lock, "b"), "b2");
        assert_eq!(tgit(&work, &["log", "-1", "--format=%s"]), "after the lock");
        assert_eq!(
            tgit(&work, &["log", "-1", "--format=%s", "HEAD^"]),
            "flake.lock: nix flake update a (built: nix flake check)"
        );
        assert_eq!(tgit(&work, &["rev-parse", "HEAD"]), report.head_after);
    }

    #[test]
    fn a_clean_nix_flake_update_commit_is_kept_as_it_is() {
        let (_root, work) = repo_on_main();
        commit_lock(
            &work,
            "clean.lock",
            "flake.lock: nix flake update a (built: nix flake check)",
        );
        let report = relock(
            &RelockOpts {
                repo: work.clone(),
                commit: None,
                dry_run: false,
            },
            &isolated(),
            &Newest,
        )
        .unwrap();
        assert_eq!(report.relocked.len(), 1);
        assert!(!report.relocked[0].changed);
        assert_eq!(
            tgit(&work, &["rev-parse", "HEAD:flake.lock"]),
            tgit(
                &work,
                &["rev-parse", &format!("{}:flake.lock", report.head_before)]
            )
        );
    }

    #[test]
    fn a_dry_run_and_a_range_with_no_lock_commit_write_nothing() {
        let (_root, work) = repo_on_main();
        tgit(
            &work,
            &["commit", "-q", "--allow-empty", "-m", "no lock here"],
        );
        let none = relock(
            &RelockOpts {
                repo: work.clone(),
                commit: None,
                dry_run: false,
            },
            &isolated(),
            &Newest,
        )
        .unwrap();
        assert!(none.relocked.is_empty());
        commit_lock(&work, "stale.lock", "flake.lock: nix flake update a");
        let head = tgit(&work, &["rev-parse", "HEAD"]);
        let dry = relock(
            &RelockOpts {
                repo: work.clone(),
                commit: None,
                dry_run: true,
            },
            &isolated(),
            &Newest,
        )
        .unwrap();
        assert!(!dry.applied);
        assert!(dry.relocked[0].changed);
        assert_eq!(tgit(&work, &["rev-parse", "HEAD"]), head);
    }

    fn advance_origin(root: &Path, file: &str) {
        let other = root.join(format!("other-{file}"));
        tgit(
            root,
            &[
                "clone",
                "-q",
                root.join("origin.git").to_str().unwrap(),
                other.to_str().unwrap(),
            ],
        );
        std::fs::write(other.join(file), "x").unwrap();
        tgit(&other, &["add", file]);
        tgit(
            &other,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-q",
                "-m",
                "upstream moved",
            ],
        );
        tgit(&other, &["push", "-q", "origin", "main"]);
    }

    fn linear_on_origin(work: &Path) {
        assert_eq!(
            tgit(work, &["rev-list", "--merges", "@{upstream}..HEAD"]),
            ""
        );
        assert_eq!(
            tgit(work, &["rev-parse", "HEAD^"]),
            tgit(work, &["rev-parse", "@{upstream}"])
        );
        assert_eq!(
            tgit(work, &["log", "-1", "--format=%s"]),
            "flake.lock: nix flake update a"
        );
        let lock = lock_at(work, "HEAD");
        assert_eq!(rev_of(&lock, "a"), "a2");
        assert_eq!(
            rev_of(&lock, "b"),
            rev_of(&lock_at(work, "@{upstream}"), "b")
        );
    }

    #[test]
    fn a_push_range_with_a_merge_is_replayed_linearly_onto_the_upstream() {
        let (root, work) = repo_on_main();
        commit_lock(&work, "stale.lock", "flake.lock: nix flake update a");
        advance_origin(root.path(), "upstream-file");
        tgit(&work, &["fetch", "-q", "origin"]);
        tgit(
            &work,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "merge",
                "-q",
                "--no-edit",
                "origin/main",
            ],
        );
        assert_ne!(
            tgit(&work, &["rev-list", "--merges", "@{upstream}..HEAD"]),
            ""
        );

        let report = relock(
            &RelockOpts {
                repo: work.clone(),
                commit: None,
                dry_run: false,
            },
            &isolated(),
            &Newest,
        )
        .unwrap();

        assert!(report.applied);
        assert_eq!(report.relocked.len(), 1);
        linear_on_origin(&work);
        assert!(work.join("upstream-file").exists());
    }

    #[test]
    fn a_branch_behind_its_upstream_is_fetched_and_replayed_onto_it() {
        let (root, work) = repo_on_main();
        commit_lock(&work, "stale.lock", "flake.lock: nix flake update a");
        advance_origin(root.path(), "upstream-file");

        relock(
            &RelockOpts {
                repo: work.clone(),
                commit: None,
                dry_run: false,
            },
            &isolated(),
            &Newest,
        )
        .unwrap();

        linear_on_origin(&work);
    }

    #[test]
    fn a_dirty_tree_is_refused() {
        let (_root, work) = repo_on_main();
        std::fs::write(work.join("scratch"), "x").unwrap();
        let err = relock(
            &RelockOpts {
                repo: work.clone(),
                commit: None,
                dry_run: false,
            },
            &isolated(),
            &Newest,
        )
        .unwrap_err();
        assert!(err.to_string().contains("uncommitted"), "{err}");
    }
}
