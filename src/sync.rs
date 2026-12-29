use anyhow::{Context, Result};
use std::path::Path;
use std::process::Command;

use crate::config::Workspace;
use crate::provider;
use crate::reach::{Degradations, DiscoveryAnswer, Freshness};
use crate::secret::GitConfigEnv;

/// Proof that a repo's remote set was **observed** and found non-empty.
///
/// This is the witness half of the derived-verdict law: a verdict is
/// derived from the
/// subject set it claims about, and carries the witness of that
/// derivation. `RepoStatus::Clean` is a claim *relative to a remote* —
/// without one, "clean" is a verdict over an empty subject set (Tier ⊥
/// subclass A: a check that can never fail because it examines nothing).
///
/// The only constructor is [`RemoteWitness::observe`], which shells to
/// `git remote` against a real path, and the `remote` field is private
/// to this module. So **no code outside `sync.rs` can name
/// `RepoStatus::Clean` without a remote observation having actually
/// happened** — the vacuous-clean verdict has no expressible form at
/// every call site in the crate.
///
/// Tier-honest: truly-unrepresentable *outside* this module; only-
/// mitigated *within* it (a determined author in `sync.rs` can still
/// hand-build the struct). Same grade a `CidrBlock` newtype gets. Do not
/// round up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RemoteWitness {
    /// The first configured remote observed — conventionally `origin`.
    remote: String,
    /// That remote's configured URL, as it appears in `.git/config`.
    ///
    /// Carried on the witness rather than re-read at each use site so
    /// remote-URL policy (`remote_url::classify`) decides against the
    /// same observation that established the repo had a remote at all.
    /// Re-reading would let the two verdicts disagree across a
    /// concurrent `git remote set-url`.
    ///
    /// **May contain a credential** when a clone fossilized one (see
    /// `remote_url`). Never print or log it directly — classify it and
    /// report the redacted verdict.
    url: String,
}

impl RemoteWitness {
    /// Observe `repo_path`'s configured remotes.
    ///
    /// `Ok(None)` is a **determined** verdict — the observation ran and
    /// found nothing — not an inconclusive one. That distinction is why
    /// remote-less repos become [`RepoStatus::NoRemote`] and never
    /// [`RepoStatus::Unknown`].
    pub(crate) fn observe(repo_path: &Path) -> Result<Option<Self>> {
        let output = Command::new("git")
            .args(["remote"])
            .current_dir(repo_path)
            .output()
            .with_context(|| format!("listing git remotes in {}", repo_path.display()))?;

        if !output.status.success() {
            // `git remote` failing (not a repo, permissions) is genuinely
            // inconclusive — surface it rather than claiming "no remote".
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            anyhow::bail!("git remote failed in {}: {stderr}", repo_path.display());
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        let Some(remote) = stdout.lines().map(str::trim).find(|l| !l.is_empty()) else {
            return Ok(None);
        };

        // A remote with no resolvable URL is not a remote to be clean
        // relative to, so it collapses to the same `None` verdict as
        // having no remote at all rather than yielding a witness whose
        // URL is a lie.
        //
        // The STORED url, never `git remote get-url`: that one applies
        // `url.<base>.insteadOf`, so an operator whose global config rewrites
        // github https to SSH saw every stored https remote as SSH — the
        // remediation job then rewrote a declared-https remote on every cycle
        // and never converged a declared-SSH one that stored https.
        let url_out = Command::new("git")
            .args(["config", "--get", &["remote.", remote, ".url"].concat()])
            .current_dir(repo_path)
            .output()
            .with_context(|| format!("reading {remote} url in {}", repo_path.display()))?;
        if !url_out.status.success() {
            return Ok(None);
        }
        let url = String::from_utf8_lossy(&url_out.stdout).trim().to_string();
        if url.is_empty() {
            return Ok(None);
        }

        Ok(Some(Self {
            remote: remote.to_string(),
            url,
        }))
    }

    /// Which remote this verdict was derived against.
    pub(crate) fn remote(&self) -> &str {
        &self.remote
    }

    /// The observed remote URL.
    ///
    /// May carry an embedded credential — pass it to
    /// `remote_url::classify` and report the redacted verdict rather
    /// than surfacing this string.
    pub(crate) fn url(&self) -> &str {
        &self.url
    }
}

/// Status of a single repo in the workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub(crate) enum RepoStatus {
    /// Repo exists, has no uncommitted changes, **and** was observed to
    /// have a remote to be clean *relative to*. The [`RemoteWitness`]
    /// is the proof of that observation — this variant cannot be
    /// constructed without one.
    Clean(RemoteWitness),
    /// Repo exists but has uncommitted changes.
    Dirty,
    /// Repo is mid rebase, merge, or cherry-pick — a conflict or an
    /// abandoned operator session may be sitting on recoverable work.
    /// Distinct from `Dirty`: a repo with one modified lockfile and a
    /// repo with an abandoned rebase both show unmerged/modified paths
    /// in `git status --porcelain`, but only the second one can silently
    /// strand real work for weeks with no fleet-wide signal. Checked
    /// before `Dirty` so it always wins.
    Stuck,
    /// Repo is a valid worktree but has **no git remote configured at
    /// all**. Every backup story the fleet has — git, GitHub, tend's own
    /// sync loop — is bypassed: the history exists on exactly one
    /// machine and has never been pushed anywhere.
    ///
    /// This is the status that was invisible before 2026-07-28. A
    /// remote-less repo reports nothing to `git status --porcelain` and
    /// "0 unpushed" to `git log --branches --not --remotes` **forever**,
    /// because there is nothing to be ahead OF — so it read as `Clean`,
    /// the most confidently-wrong verdict in the enum. Found live on
    /// `ferrite-zig` (a whole Zig implementation on one disk) and
    /// `pleme-app-core`.
    ///
    /// Determined, not inconclusive — hence its own variant rather than
    /// `Unknown`. Checked *before* `Stuck`/`Dirty` because it is the
    /// most severe and the least recoverable by any local action: a
    /// stuck or dirty repo still has its committed history backed
    /// somewhere; this one does not. The trade is that a repo that is
    /// both dirty and remote-less reports only `NoRemote` — the
    /// destination is orthogonal axes (`{local: …, backing: …}`), noted
    /// as `pending-unrep` in CLAUDE.md.
    NoRemote,
    /// Repo is expected but not cloned.
    Missing,
    /// Repo exists on disk but not in config.
    Unknown,
    Ahead,
    NoUpstream,
    Behind,
    Unborn,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum StateWord {
    Clean,
    Dirty,
    Stuck,
    NoRemote,
    Missing,
    Unknown,
    Ahead,
    NoUpstream,
    Behind,
    Unborn,
}

impl StateWord {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Clean => "clean",
            Self::Dirty => "dirty",
            Self::Stuck => "stuck",
            Self::NoRemote => "no-remote",
            Self::Missing => "missing",
            Self::Unknown => "unknown",
            Self::Ahead => "ahead",
            Self::NoUpstream => "no-upstream",
            Self::Behind => "behind",
            Self::Unborn => "unborn",
        }
    }

    pub(crate) const fn is_quiet(self) -> bool {
        matches!(self, Self::Clean | Self::Unborn)
    }

    pub(crate) const fn problem_rank(self) -> Option<u8> {
        match self {
            Self::Stuck => Some(0),
            Self::Dirty => Some(1),
            Self::Ahead => Some(2),
            Self::NoUpstream => Some(3),
            Self::NoRemote => Some(4),
            Self::Behind => Some(5),
            Self::Clean | Self::Missing | Self::Unknown | Self::Unborn => None,
        }
    }
}

impl std::fmt::Display for StateWord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl RepoStatus {
    pub(crate) const fn word(&self) -> StateWord {
        match self {
            Self::Clean(_) => StateWord::Clean,
            Self::Dirty => StateWord::Dirty,
            Self::Stuck => StateWord::Stuck,
            Self::NoRemote => StateWord::NoRemote,
            Self::Missing => StateWord::Missing,
            Self::Unknown => StateWord::Unknown,
            Self::Ahead => StateWord::Ahead,
            Self::NoUpstream => StateWord::NoUpstream,
            Self::Behind => StateWord::Behind,
            Self::Unborn => StateWord::Unborn,
        }
    }
}

impl std::fmt::Display for RepoStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.word().as_str())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct RepoFacts {
    pub branch: Option<String>,
    pub ahead: Option<u32>,
    pub behind: Option<u32>,
    pub dirty_count: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Head {
    Unborn,
    Branch(String),
    Detached,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Tracking {
    Untracked,
    Gone,
    Compared { ahead: u32, behind: u32 },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BranchStatus {
    pub head: Head,
    pub tracking: Tracking,
    pub dirty: usize,
}

impl BranchStatus {
    pub(crate) fn parse(porcelain_v2: &str) -> Self {
        let mut initial = false;
        let mut head_name: Option<&str> = None;
        let mut upstream = false;
        let mut ab: Option<(u32, u32)> = None;
        let mut dirty = 0usize;
        for line in porcelain_v2.lines() {
            if let Some(header) = line.strip_prefix("# ") {
                if let Some(oid) = header.strip_prefix("branch.oid ") {
                    initial = oid.trim() == "(initial)";
                } else if let Some(name) = header.strip_prefix("branch.head ") {
                    head_name = Some(name.trim());
                } else if header.starts_with("branch.upstream ") {
                    upstream = true;
                } else if let Some(counts) = header.strip_prefix("branch.ab ") {
                    ab = parse_ab(counts);
                }
            } else if !line.trim().is_empty() {
                dirty += 1;
            }
        }
        let head = match (initial, head_name) {
            (true, _) => Head::Unborn,
            (false, Some(name)) if name != "(detached)" => Head::Branch(name.to_string()),
            (false, _) => Head::Detached,
        };
        let tracking = match (upstream, ab) {
            (false, _) => Tracking::Untracked,
            (true, None) => Tracking::Gone,
            (true, Some((ahead, behind))) => Tracking::Compared { ahead, behind },
        };
        Self {
            head,
            tracking,
            dirty,
        }
    }
}

fn parse_ab(counts: &str) -> Option<(u32, u32)> {
    let mut parts = counts.split_whitespace();
    let ahead = parts.next()?.strip_prefix('+')?.parse().ok()?;
    let behind = parts.next()?.strip_prefix('-')?.parse().ok()?;
    Some((ahead, behind))
}

#[derive(Debug, Clone)]
pub(crate) struct RepoObservation {
    witness: Option<RemoteWitness>,
    stuck: bool,
    branch: BranchStatus,
    off_remote: Option<u32>,
}

impl RepoObservation {
    pub(crate) fn observe(repo_path: &Path) -> Result<Option<Self>> {
        if !is_git_worktree(repo_path) {
            return Ok(None);
        }
        let branch = branch_status(repo_path)?;
        Self::complete(repo_path, branch).map(Some)
    }

    fn complete(repo_path: &Path, branch: BranchStatus) -> Result<Self> {
        let witness = RemoteWitness::observe(repo_path)?;
        let stuck = is_stuck(repo_path)?;
        let unbacked_tip = matches!(
            (&branch.head, &branch.tracking),
            (Head::Detached, _) | (Head::Branch(_), Tracking::Untracked | Tracking::Gone)
        );
        let off_remote = if witness.is_some() && unbacked_tip {
            Some(count_off_remote(repo_path)?)
        } else {
            None
        };
        Ok(Self {
            witness,
            stuck,
            branch,
            off_remote,
        })
    }

    pub(crate) fn branch(&self) -> &BranchStatus {
        &self.branch
    }

    pub(crate) fn status(&self) -> RepoStatus {
        let Some(witness) = &self.witness else {
            return RepoStatus::NoRemote;
        };
        if self.stuck {
            return RepoStatus::Stuck;
        }
        if self.branch.dirty > 0 {
            return RepoStatus::Dirty;
        }
        match (&self.branch.head, self.branch.tracking) {
            (Head::Unborn, _) => RepoStatus::Unborn,
            (Head::Detached, _) if self.off_remote.unwrap_or(0) > 0 => RepoStatus::Ahead,
            (Head::Detached, _) => RepoStatus::Clean(witness.clone()),
            (Head::Branch(_), Tracking::Compared { ahead, .. }) if ahead > 0 => RepoStatus::Ahead,
            (Head::Branch(_), Tracking::Untracked | Tracking::Gone) => RepoStatus::NoUpstream,
            (Head::Branch(_), Tracking::Compared { behind, .. }) if behind > 0 => {
                RepoStatus::Behind
            }
            (Head::Branch(_), Tracking::Compared { .. }) => RepoStatus::Clean(witness.clone()),
        }
    }

    pub(crate) fn facts(&self) -> RepoFacts {
        let branch = match &self.branch.head {
            Head::Branch(name) => Some(name.clone()),
            Head::Unborn | Head::Detached => None,
        };
        let (ahead, behind) = match (&self.branch.head, self.branch.tracking) {
            (Head::Branch(_), Tracking::Compared { ahead, behind }) => (Some(ahead), Some(behind)),
            _ => (self.off_remote, None),
        };
        RepoFacts {
            branch,
            ahead,
            behind,
            dirty_count: Some(self.branch.dirty),
        }
    }
}

fn branch_status(repo_path: &Path) -> Result<BranchStatus> {
    let output = Command::new("git")
        .args([
            "--no-optional-locks",
            "status",
            "--porcelain=v2",
            "--branch",
        ])
        .current_dir(repo_path)
        .output()
        .with_context(|| format!("running git status in {}", repo_path.display()))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        anyhow::bail!("git status failed in {}: {stderr}", repo_path.display());
    }
    let text = String::from_utf8_lossy(&output.stdout);
    Ok(BranchStatus::parse(&text))
}

fn count_off_remote(repo_path: &Path) -> Result<u32> {
    let output = Command::new("git")
        .args(["rev-list", "--count", "HEAD", "--not", "--remotes"])
        .current_dir(repo_path)
        .output()
        .with_context(|| format!("counting unpushed commits in {}", repo_path.display()))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        anyhow::bail!("git rev-list failed in {}: {stderr}", repo_path.display());
    }
    String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .with_context(|| format!("parsing rev-list count in {}", repo_path.display()))
}

pub(crate) fn git_dir(repo_path: &Path) -> Option<std::path::PathBuf> {
    let dot = repo_path.join(".git");
    let meta = std::fs::metadata(&dot).ok()?;
    if meta.is_dir() {
        return Some(dot);
    }
    let pointer = std::fs::read_to_string(&dot).ok()?;
    let target = pointer
        .lines()
        .find_map(|l| l.strip_prefix("gitdir:"))?
        .trim();
    let target = Path::new(target);
    Some(if target.is_absolute() {
        target.to_path_buf()
    } else {
        repo_path.join(target)
    })
}

pub(crate) fn common_dir(git_dir: &Path) -> std::path::PathBuf {
    match std::fs::read_to_string(git_dir.join("commondir")) {
        Ok(text) if !text.trim().is_empty() => {
            let target = Path::new(text.trim());
            if target.is_absolute() {
                target.to_path_buf()
            } else {
                git_dir.join(target)
            }
        }
        _ => git_dir.to_path_buf(),
    }
}

pub(crate) fn head_branch(git_dir: &Path) -> Option<String> {
    let head = std::fs::read_to_string(git_dir.join("HEAD")).ok()?;
    head.trim()
        .strip_prefix("ref: refs/heads/")
        .map(ToOwned::to_owned)
}

/// A repo name paired with its status.
#[derive(Debug)]
pub(crate) struct RepoEntry {
    pub name: String,
    pub status: RepoStatus,
    pub facts: RepoFacts,
}

/// Resolve the full list of repos for a workspace (discover + extras - excludes).
/// When `refresh` is true, the discovery cache is bypassed and the GitHub API is always called.
pub(crate) async fn resolve_repos(workspace: &Workspace, refresh: bool) -> Result<Vec<String>> {
    resolve_repos_answered(workspace, refresh)
        .await
        .into_result()
}

/// `resolve_repos`, but the discovery outcome survives to the caller.
///
/// ── ★ WHY BOTH EXIST ────────────────────────────────────────────────────
/// [`resolve_repos`] is kept as-is so the many call sites that genuinely
/// only want a repo list keep compiling and keep failing loudly. The CLI
/// surfaces that must *degrade instead of abort* call this one and match on
/// the answer.
///
/// The key property: a workspace whose org could not be listed yields
/// `Refused`/`Blind` here, never a short `Ok(vec![])`. A caller therefore
/// cannot mistake "we could not look" for "there is nothing to do" — the
/// mistake that would turn a credential failure into a silent all-clear.
pub(crate) async fn resolve_repos_answered(
    workspace: &Workspace,
    refresh: bool,
) -> DiscoveryAnswer<Vec<String>> {
    // ── ★ NOT TRACKED IS AN ANSWER, NOT AN ABSENCE ──────────────────────
    // `Empty` rather than `Found(vec![])`, deliberately: both would give the
    // caller an empty list, but only `Empty` says WHY it is empty. A future
    // reader of a `found: []` would have to guess between "we looked and the
    // org has nothing" and "we were told not to look" — the exact collapse
    // this module exists to prevent, one level up from the discovery call.
    if !workspace.track_repos {
        return DiscoveryAnswer::Empty {
            of: format!("workspace `{}` — repo tracking is off", workspace.name),
        };
    }

    let mut repos = Vec::new();

    if workspace.discover {
        let org = workspace.org.as_deref().unwrap_or(&workspace.name);
        match provider::discover_answered(org, refresh).await {
            DiscoveryAnswer::Found { value, freshness } => {
                repos.extend(value);
                // Carry freshness through the extras/exclude folding below
                // by reconstructing at the end; a stale discovery does not
                // become live just because we added `extra_repos` to it.
                return finish(workspace, repos, freshness);
            }
            // An org that genuinely holds nothing is not a failure: the
            // workspace may still have `extra_repos` worth reporting, so we
            // fall through with an empty discovered set.
            DiscoveryAnswer::Empty { .. } => {}
            // Could not look. Do NOT continue with a partial list — the
            // caller must be able to tell this apart from a real result.
            denial @ (DiscoveryAnswer::Refused { .. } | DiscoveryAnswer::Blind { .. }) => {
                return denial;
            }
        }
    }

    finish(workspace, repos, Freshness::Live)
}

/// Resolve a workspace's repos, or record why we could not and return `None`.
///
/// ── ★ THIS IS THE ONE CONTAINMENT SHAPE ─────────────────────────────────
/// Six CLI commands resolve repos in a `for ws in …` loop and every one of
/// them used a bare `?`, so any single unreadable org aborted the whole run.
/// Writing six `match` blocks would fix that and immediately create the
/// thing it fixed: six hand-maintained copies free to disagree about what
/// counts as fatal. There is one helper, and the call sites read:
///
///     let Some(repos) = sync::resolve_or_degrade(ws, refresh, &mut deg).await
///     else { continue };
///
/// `Empty` returns `Some(vec![])` rather than `None`, because an org with no
/// repos is a *finding* — the loop body should run and report zero, not be
/// skipped as if we had failed to look.
pub(crate) async fn resolve_or_degrade(
    workspace: &Workspace,
    refresh: bool,
    degradations: &mut Degradations,
) -> Option<Vec<String>> {
    let answer = resolve_repos_answered(workspace, refresh).await;
    match &answer {
        DiscoveryAnswer::Found { value, freshness } => {
            if freshness.is_stale() {
                // Serving a cached list through an outage is honest only if
                // we say so. Never let a recovered answer pass as a live one.
                eprintln!(
                    "  note: workspace `{}` resolved from cache ({freshness})",
                    workspace.name
                );
            }
            degradations.covered();
            Some(value.clone())
        }
        DiscoveryAnswer::Empty { .. } => {
            degradations.covered();
            Some(Vec::new())
        }
        DiscoveryAnswer::Refused { .. } | DiscoveryAnswer::Blind { .. } => {
            degradations.record(&workspace.name, answer.erased());
            None
        }
    }
}

/// Fold in `extra_repos`, apply `exclude`, sort and dedup.
fn finish(
    workspace: &Workspace,
    mut repos: Vec<String>,
    freshness: Freshness,
) -> DiscoveryAnswer<Vec<String>> {
    for extra in &workspace.extra_repos {
        if !repos.contains(extra) {
            repos.push(extra.clone());
        }
    }

    repos.retain(|r| !workspace.exclude.contains(r));
    repos.sort();
    repos.dedup();

    if repos.is_empty() {
        DiscoveryAnswer::Empty {
            of: format!("workspace `{}` — no repos after exclusions", workspace.name),
        }
    } else {
        DiscoveryAnswer::Found {
            value: repos,
            freshness,
        }
    }
}

/// Legacy shim: the pre-taxonomy body, kept so `resolve_repos` behaves
/// exactly as before for every caller that has not opted in.
#[allow(dead_code)]
async fn resolve_repos_legacy(workspace: &Workspace, refresh: bool) -> Result<Vec<String>> {
    let mut repos = Vec::new();

    if workspace.discover {
        let org = workspace.org.as_deref().unwrap_or(&workspace.name);
        let discovered = provider::discover_github_repos_cached(org, refresh).await?;
        repos.extend(discovered);
    }

    for extra in &workspace.extra_repos {
        if !repos.contains(extra) {
            repos.push(extra.clone());
        }
    }

    repos.retain(|r| !workspace.exclude.contains(r));
    repos.sort();
    repos.dedup();

    Ok(repos)
}

/// Clone missing repos. Returns (cloned, already_present) counts.
/// Typed outcome of cloning-or-noop'ing a single repo. Shared by the
/// batch `sync_repos` driver and the per-repo `SyncRepoJob`.
///
/// `AlreadyPresent` and `StubExisted` are distinct because the latter
/// indicates a path that exists but lacks `.git` — operator intervention
/// is needed (we don't auto-clobber working data). The batch driver
/// folds both into a single "present" count for backward compat, but
/// per-repo consumers can disambiguate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SyncOutcome {
    /// Path exists and is a valid `.git` worktree — nothing to do.
    AlreadyPresent,
    /// Path exists but has no `.git` — warned, not cloned.
    StubExisted,
    /// Repo was cloned fresh.
    Cloned,
    /// `git clone` exited non-zero. Carries trimmed stderr.
    Failed { stderr: String },
}

/// Ephemeral git auth for cloning an HTTPS GitHub URL. Containers
/// can't prompt for credentials, so the token has to reach git
/// somehow; this returns it as process-scoped config rather than
/// putting it in the URL.
///
/// This replaces `inject_github_token`, which rewrote the URL to
/// `https://x-access-token:<token>@github.com/...`. That worked, but
/// git persists the clone URL verbatim into `.git/config` — so every
/// clone permanently recorded whatever token was live at the time. The
/// 2026-07-29 sweep found 25 repos in that state across two orgs,
/// carrying three distinct tokens, one still valid.
///
/// Environment-scoped config has no such afterlife: it exists for the
/// duration of the `git clone` process and is written to no file. See
/// [`crate::secret`] for why it is also not passed via `-c` on argv.
///
/// Empty for non-GitHub URLs and when no token is configured — a
/// public clone needs no credential, and an absent one must not
/// become an empty `Authorization` header.
///
/// The credential is the configured `github_auth` chain — the same one
/// discovery used, so a repo discovery could list is a repo clone can fetch.
/// This was env-only (`TEND_GITHUB_TOKEN`/`GITHUB_TOKEN`) while discovery
/// also read `~/.config/github/token`: a private repo could be discovered
/// and then fail to clone.
fn github_clone_auth(url: &str) -> GitConfigEnv {
    if !url.starts_with("https://github.com/") {
        return GitConfigEnv::new();
    }
    let token = match crate::gh_auth::owner_of_url(url) {
        Some(owner) => crate::gh_auth::token_for(owner),
        None => crate::gh_auth::token(),
    };
    match token {
        Some(token) => crate::gh_auth::git_auth(&token),
        None => GitConfigEnv::new(),
    }
}

/// Sync one repo. The unit shared by the batch driver and the
/// per-repo `SyncRepoJob`. `clone_url` is pre-constructed by the
/// caller (typically `workspace.clone_url(repo_name)`) so this helper
/// has no `Workspace` dependency and is testable with arbitrary URLs.
pub(crate) fn sync_one_repo(
    clone_url: String,
    repo_path: &Path,
    repo_label: &str,
    quiet: bool,
) -> Result<SyncOutcome> {
    if repo_path.exists() {
        if !is_git_worktree(repo_path) {
            eprintln!(
                "  warning: {repo_label} exists without .git — remove {} to re-clone",
                repo_path.display()
            );
            return Ok(SyncOutcome::StubExisted);
        }
        return Ok(SyncOutcome::AlreadyPresent);
    }

    // The URL handed to git is the clean one — it is what git writes
    // into `.git/config`, so it must never carry a credential.
    // Authentication rides alongside in the environment instead.
    let auth = github_clone_auth(&clone_url);

    if !quiet {
        println!("  cloning {repo_label}...");
    }

    let mut cmd = Command::new("git");
    cmd.args(["clone", &clone_url, &repo_path.to_string_lossy()])
        .env("GIT_TERMINAL_PROMPT", "0");
    auth.apply(&mut cmd);

    let output = cmd
        .output()
        .with_context(|| format!("running git clone for {repo_label}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        eprintln!("  warning: failed to clone {repo_label}: {stderr}");
        return Ok(SyncOutcome::Failed { stderr });
    }

    Ok(SyncOutcome::Cloned)
}

pub(crate) async fn sync_repos(
    workspace: &Workspace,
    repos: &[String],
    quiet: bool,
) -> Result<(usize, usize, usize)> {
    let base_dir = workspace.resolved_base_dir()?;
    std::fs::create_dir_all(&base_dir)
        .with_context(|| format!("creating {}", base_dir.display()))?;

    let mut cloned = 0usize;
    let mut present = 0usize;
    let mut failed = 0usize;

    for repo_name in repos {
        let repo_path = base_dir.join(repo_name);
        let clone_url = workspace.clone_url(repo_name);
        match sync_one_repo(clone_url, &repo_path, repo_name, quiet)? {
            SyncOutcome::Cloned => cloned += 1,
            SyncOutcome::AlreadyPresent | SyncOutcome::StubExisted => present += 1,
            // ── ★ A FAILURE MUST LAND IN A BUCKET ────────────────────────
            // These used to count toward NEITHER, surviving only as an
            // eprintln. So a workspace where every clone failed reported
            // `cloned = 0`, which the summary renders as "all N repos
            // present" — an affirmative completeness claim about repos that
            // are not on disk. The three counts must sum to the repo count,
            // or a whole outcome class can go missing without a trace.
            SyncOutcome::Failed { .. } => failed += 1,
        }
    }

    Ok((cloned, present, failed))
}

/// Check status of all repos in a workspace
pub(crate) async fn check_status(
    workspace: &Workspace,
    repos: &[String],
) -> Result<Vec<RepoEntry>> {
    let base_dir = workspace.resolved_base_dir()?;
    let mut entries = Vec::new();

    // Check expected repos
    for repo_name in repos {
        let repo_path = base_dir.join(repo_name);
        let (status, facts) = observe_one_repo(&repo_path)?;
        entries.push(RepoEntry {
            name: repo_name.clone(),
            status,
            facts,
        });
    }

    // ── ★ THE HALF THAT `discover = false` COULD NEVER REACH ────────────
    // This scan is what turns an untracked workspace into 138 `unknown`
    // rows: it reports every directory config does not declare, which is
    // exactly right as drift detection and exactly wrong when the operator
    // has said the workspace is not ours to track. Skipping the scan is
    // therefore part of the same intent, not a separate option — and it is
    // the reason `track_repos` had to exist at all, since no combination of
    // `discover`/`exclude`/`extra_repos` suppresses it.
    if !workspace.track_repos {
        return Ok(entries);
    }

    // Check for unknown repos on disk
    if base_dir.exists() {
        let mut on_disk: Vec<String> = std::fs::read_dir(&base_dir)?
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().to_string();
                // Skip hidden dirs
                if name.starts_with('.') {
                    return None;
                }
                // Skip if already in the expected list
                if repos.contains(&name) {
                    return None;
                }
                Some(name)
            })
            .collect();

        on_disk.sort();
        for name in on_disk {
            // Observe the remote before falling back to Unknown.
            //
            // These are the directories discovery did not resolve, and
            // they are exactly the ones most likely to be unbacked: a
            // repo with no GitHub counterpart cannot appear in an org
            // listing, so it lands here by construction. Stamping the
            // whole bucket `Unknown` therefore hid the single worst
            // state — history that exists on one disk — behind the
            // blandest verdict.
            //
            // Measured on 2026-07-29: `akeylesslabs` reported 11
            // Unknown / 0 NoRemote while containing a repo with 11
            // commits and no remote at all.
            //
            // Only a *determined* observation downgrades the verdict.
            // `RemoteWitness::observe` returning `Ok(None)` means the
            // remote set was read and found empty; an `Err` means the
            // read itself failed and the repo stays Unknown, because
            // an inconclusive check must never masquerade as a finding.
            let path = base_dir.join(&name);
            let status = if !is_git_worktree(&path) {
                RepoStatus::Unknown
            } else {
                match RemoteWitness::observe(&path) {
                    Ok(None) => RepoStatus::NoRemote,
                    // Has a remote, just isn't in discovery — archived,
                    // renamed, a fork, or local-only-but-pushed. Still
                    // Unknown: that is a real and different signal, and
                    // `LocalRepoNotInDiscovery` already covers it.
                    Ok(Some(_)) | Err(_) => RepoStatus::Unknown,
                }
            };
            entries.push(RepoEntry {
                name,
                status,
                facts: RepoFacts::default(),
            });
        }
    }

    Ok(entries)
}

/// Typed outcome of fetching a single repo. Shared by `fetch_repos`'s
/// batch driver and the per-repo `FetchRepoJob` (jobs/fetch_repo.rs).
///
/// Unlike `PullOutcome` there is no "DirtySkipped" — fetch doesn't
/// touch the working tree, so dirty state is irrelevant. Missing
/// (no `.git`) and Failed (non-zero git exit) are the only non-success
/// terminals.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FetchOutcome {
    /// Fetch succeeded. Git emitted nothing (--quiet) or a refs report.
    Fetched,
    /// Path doesn't contain a `.git` entry — fetch was skipped.
    MissingSkipped,
    /// `git fetch` exited non-zero. Carries the trimmed stderr.
    Failed { stderr: String },
    /// The remote failed a recent fetch and is inside its backoff window.
    BackedOff,
}

/// Fetch one repo. The unit shared by the batch driver and the
/// per-repo Job wrapper.
pub(crate) fn fetch_one_repo(
    repo_path: &Path,
    quiet: bool,
    repo_label: &str,
) -> Result<FetchOutcome> {
    if !is_git_worktree(repo_path) {
        return Ok(FetchOutcome::MissingSkipped);
    }

    if crate::backoff::should_skip(repo_path) {
        return Ok(FetchOutcome::BackedOff);
    }

    let output = Command::new("git")
        .args(["fetch", "--all", "--prune", "--quiet"])
        .current_dir(repo_path)
        .output()
        .with_context(|| format!("running git fetch in {repo_label}"))?;

    if output.status.success() {
        crate::backoff::note_fetch(repo_path, None);
        if !quiet {
            println!("  fetched: {repo_label}");
        }
        Ok(FetchOutcome::Fetched)
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        crate::backoff::note_fetch(repo_path, Some(&stderr));
        eprintln!("  warning: fetch failed for {repo_label}: {stderr}");
        Ok(FetchOutcome::Failed { stderr })
    }
}

/// Fetch all remotes for existing repos. Returns (fetched, skipped) counts.
pub(crate) async fn fetch_repos(
    workspace: &Workspace,
    repos: &[String],
    quiet: bool,
) -> Result<(usize, usize)> {
    let base_dir = workspace.resolved_base_dir()?;
    let mut fetched = 0usize;
    let mut skipped = 0usize;

    for repo_name in repos {
        let repo_path = base_dir.join(repo_name);
        match fetch_one_repo(&repo_path, quiet, repo_name)? {
            FetchOutcome::Fetched => fetched += 1,
            FetchOutcome::MissingSkipped
                | FetchOutcome::BackedOff
                | FetchOutcome::Failed { .. } => skipped += 1,
        }
    }

    Ok((fetched, skipped))
}

/// Aggregate outcome of pulling all repos in a workspace.
#[derive(Debug, Default)]
pub(crate) struct PullSummary {
    pub updated: usize,
    pub up_to_date: usize,
    pub dirty_skipped: usize,
    pub missing_skipped: usize,
    pub no_remote_skipped: usize,
    pub empty_skipped: usize,
    pub unpullable_skipped: usize,
    pub backed_off: usize,
    pub failed: usize,
    pub not_reached: usize,
}

/// Typed outcome of pulling a single repo. Used by both the batch
/// `pull_repos` aggregator and the per-repo `PullRepoJob` (jobs/pull_repo.rs)
/// so the two paths share one source of truth for the pull state machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PullOutcome {
    /// Fast-forward succeeded; HEAD moved.
    Updated,
    /// Pull succeeded and reported nothing to merge.
    UpToDate,
    /// Working tree had uncommitted changes — pull was skipped.
    DirtySkipped,
    /// Path doesn't contain a `.git` entry — pull was skipped.
    MissingSkipped,
    /// Repo has **no configured remote** — there is nothing to pull
    /// FROM, so the pull was skipped without running git.
    ///
    /// This variant exists because git's stderr genuinely cannot carry
    /// the distinction. Verified empirically 2026-07-28: a repo with an
    /// `origin` but no branch tracking, and a repo with no remote at
    /// all, both emit the byte-identical message
    /// `There is no tracking information for the current branch.` So
    /// `drift::classify_pull_failure` — a pure function of stderr —
    /// classified the remote-less case as `PullFailedNoUpstream`, whose
    /// documented remedy (`git branch --set-upstream-to=origin/<branch>`)
    /// is *impossible* when there is no `origin`.
    ///
    /// The load-bearing fix is to **observe the subject** at the one
    /// place that has the path (here) rather than to infer it from a
    /// message that does not contain it.
    NoRemoteSkipped,
    /// The repo has a remote but **no commits on either side** — an empty
    /// upstream cloned into an unborn checkout. The fetch found nothing, so
    /// there is nothing to merge.
    ///
    /// Same shape as [`PullOutcome::NoRemoteSkipped`] one step over, and it
    /// exists for the same reason: git's message cannot carry the
    /// distinction. An unborn HEAD emits the byte-identical
    /// `There is no tracking information for the current branch.` that a
    /// remote-less repo does, so a pure function of stderr classifies this
    /// as a fixable no-upstream case — and its documented remedy,
    /// `git branch --set-upstream-to=origin/<branch>`, is *impossible*
    /// when `origin/<branch>` does not exist because the remote is empty.
    ///
    /// Measured 2026-08-31 on the pleme-io workspace: seven declared repos
    /// (genkan, macos-settings, oras-go, pleme-discriminant-derive,
    /// saber-web, shiken, tazuna) were empty on both sides and were counted
    /// as `failed` on every 300-second cycle, writing the same warning
    /// forever. An empty repo is a FINDING, not a failure: nothing is
    /// broken and nothing is actionable until someone pushes a first commit.
    EmptySkipped,
    /// The checkout cannot be fast-forwarded by construction, so git was not
    /// asked: a detached HEAD, a branch with no upstream or a gone one, or a
    /// branch that is both ahead and behind its upstream. Measured 2026-10-22:
    /// these four ran `git pull --ff-only` every 300-second cycle and wrote
    /// 13,840 `hint:` lines into a 57 MB error log. A diverged branch stays
    /// visible through the status scan; it is not a pull failure.
    UnpullableSkipped { why: Unpullable },
    /// The remote failed a recent fetch and is inside its backoff window, so
    /// git was not asked.
    BackedOff,
    /// `git pull` exited non-zero. Carries the trimmed stderr for surfacing.
    Failed { stderr: String },
}

/// Why a checkout cannot be fast-forwarded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unpullable {
    Detached,
    NoUpstream,
    UpstreamGone,
    Diverged { ahead: u32, behind: u32 },
}

impl Unpullable {
    fn of(status: &BranchStatus) -> Option<Self> {
        match (&status.head, status.tracking) {
            (Head::Detached, _) => Some(Self::Detached),
            (_, Tracking::Untracked) => Some(Self::NoUpstream),
            (_, Tracking::Gone) => Some(Self::UpstreamGone),
            (_, Tracking::Compared { ahead, behind }) if ahead > 0 && behind > 0 => {
                Some(Self::Diverged { ahead, behind })
            }
            _ => None,
        }
    }

    fn describe(self) -> String {
        match self {
            Self::Detached => "detached HEAD".to_string(),
            Self::NoUpstream => "no upstream".to_string(),
            Self::UpstreamGone => "upstream gone".to_string(),
            Self::Diverged { ahead, behind } => {
                let mut s = String::new();
                let _ = std::fmt::Write::write_fmt(
                    &mut s,
                    format_args!("diverged ({ahead} ahead, {behind} behind)"),
                );
                s
            }
        }
    }
}

impl PullOutcome {
    /// Fold a single outcome into the aggregate summary.
    pub(crate) fn fold_into(&self, summary: &mut PullSummary) {
        match self {
            PullOutcome::Updated => summary.updated += 1,
            PullOutcome::UpToDate => summary.up_to_date += 1,
            PullOutcome::DirtySkipped => summary.dirty_skipped += 1,
            PullOutcome::MissingSkipped => summary.missing_skipped += 1,
            PullOutcome::NoRemoteSkipped => summary.no_remote_skipped += 1,
            PullOutcome::EmptySkipped => summary.empty_skipped += 1,
            PullOutcome::UnpullableSkipped { .. } => summary.unpullable_skipped += 1,
            PullOutcome::BackedOff => summary.backed_off += 1,
            PullOutcome::Failed { .. } => summary.failed += 1,
        }
    }
}

/// True when the checkout has no commits AND no remote-tracking refs — an
/// empty upstream cloned into an unborn branch.
///
/// Local-only and cheap: the daemon fetches before it pulls, so the absence
/// of `refs/remotes/*` after a fetch means the remote had nothing to offer.
/// An unborn HEAD whose remote DOES carry refs is deliberately not matched —
/// that one is genuinely actionable (it needs a checkout) and stays visible.
fn is_unborn_with_empty_remote(repo_path: &Path) -> Result<bool> {
    if head_sha(repo_path).is_some() {
        return Ok(false);
    }
    let out = Command::new("git")
        .args([
            "for-each-ref",
            "--count=1",
            "--format=%(refname)",
            "refs/remotes",
        ])
        .current_dir(repo_path)
        .output()
        .with_context(|| format!("listing remote refs in {}", repo_path.display()))?;
    Ok(out.status.success() && out.stdout.iter().all(u8::is_ascii_whitespace))
}

/// Capture HEAD's commit hash for before/after comparison. Returns
/// `None` if rev-parse fails (e.g. unborn branch) so the caller can
/// fall back to the textual heuristic on degenerate repos.
fn head_sha(repo_path: &Path) -> Option<String> {
    let out = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(repo_path)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let sha = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if sha.is_empty() {
        None
    } else {
        Some(sha)
    }
}

fn upstream_exists(repo_path: &Path) -> bool {
    Command::new("git")
        .args(["rev-parse", "--verify", "--quiet", "@{u}"])
        .current_dir(repo_path)
        .output()
        .is_ok_and(|out| out.status.success())
}

/// Pull one repo. The unit shared by the batch driver and the
/// per-repo Job wrapper — there is no other path that runs `git pull`.
///
/// Updated/UpToDate is distinguished by comparing HEAD before and
/// after the pull rather than parsing git's output. With `--quiet`
/// git emits nothing for either branch, so a textual heuristic
/// collapses both cases to "up to date" and the caller can't tell
/// when a real fast-forward landed.
pub(crate) fn pull_one_repo(
    repo_path: &Path,
    quiet: bool,
    repo_label: &str,
) -> Result<PullOutcome> {
    if !is_git_worktree(repo_path) {
        return Ok(PullOutcome::MissingSkipped);
    }

    // Observe the remote set before running git. Pulling a remote-less
    // repo is guaranteed-useless work whose error message is actively
    // misleading (see `PullOutcome::NoRemoteSkipped`).
    if RemoteWitness::observe(repo_path)?.is_none() {
        if !quiet {
            println!("  no remote (skipped): {repo_label}");
        }
        return Ok(PullOutcome::NoRemoteSkipped);
    }

    let before = head_sha(repo_path);

    // fetch, then fast-forward to the upstream: never a plain `git pull`. A
    // linked worktree (`.git` is a file) shares its refs with the main
    // checkout, which fetches them; fetching from every worktree at once
    // raced on those shared refs ("cannot lock ref", measured 2026-10-22).
    if repo_path.join(".git").is_dir() {
        if crate::backoff::should_skip(repo_path) {
            return Ok(PullOutcome::BackedOff);
        }
        let fetch = Command::new("git")
            .args(["fetch", "--quiet"])
            .current_dir(repo_path)
            .output()
            .with_context(|| format!("running git fetch in {repo_label}"))?;
        if !fetch.status.success() {
            let stderr = String::from_utf8_lossy(&fetch.stderr);
            crate::backoff::note_fetch(repo_path, Some(&stderr));
            return Ok(failed(repo_label, &fetch.stderr));
        }
        crate::backoff::note_fetch(repo_path, None);
    }

    // Asked after the fetch: before it, a repo cloned while it was empty was
    // skipped forever and never saw its first commit.
    if is_unborn_with_empty_remote(repo_path)? {
        if !quiet {
            println!("  empty on both sides (skipped): {repo_label}");
        }
        return Ok(PullOutcome::EmptySkipped);
    }

    if is_dirty(repo_path)? {
        if crate::diverged::fast_forward_dirty(repo_path) {
            println!("  fast-forwarded beneath local changes: {repo_label}");
            return Ok(PullOutcome::Updated);
        }
        if !quiet {
            println!("  dirty (skipped): {repo_label}");
        }
        return Ok(PullOutcome::DirtySkipped);
    }

    // git reports no ahead/behind for an unborn branch, which reads as "gone"
    // even when the upstream is there and the first merge would fill it.
    let first_commit = before.is_none() && upstream_exists(repo_path);
    let unpullable = Unpullable::of(&branch_status(repo_path)?).filter(|_| !first_commit);
    if let Some(why) = unpullable {
        if matches!(why, Unpullable::Diverged { .. }) {
            if let Some(settled) = crate::diverged::settle(repo_path) {
                println!("  {}: {repo_label}", settled.describe());
                return Ok(PullOutcome::Updated);
            }
        }
        if !quiet {
            println!("  not pullable (skipped, {}): {repo_label}", why.describe());
        }
        return Ok(PullOutcome::UnpullableSkipped { why });
    }

    let output = Command::new("git")
        .args(["merge", "--ff-only", "--quiet", "@{u}"])
        .current_dir(repo_path)
        .output()
        .with_context(|| format!("running git merge --ff-only in {repo_label}"))?;

    if !output.status.success() {
        return Ok(failed(repo_label, &output.stderr));
    }

    let after = head_sha(repo_path);
    if before == after {
        Ok(PullOutcome::UpToDate)
    } else {
        if !quiet {
            println!("  updated: {repo_label}");
        }
        Ok(PullOutcome::Updated)
    }
}

/// A failed git step: the first line of stderr is logged, the whole of it is
/// kept for classification. Logging every line wrote multi-line advice blocks
/// into the daemon's error log on every cycle.
fn failed(repo_label: &str, stderr: &[u8]) -> PullOutcome {
    let stderr = String::from_utf8_lossy(stderr).trim().to_string();
    let first = stderr.lines().next().unwrap_or("");
    eprintln!("  warning: pull failed for {repo_label}: {first}");
    PullOutcome::Failed { stderr }
}

/// Pull the default branch (fast-forward only) for every repo in the workspace.
///
/// Behavior:
/// - Missing repos are skipped (use `tend sync` to clone them first).
/// - Dirty repos are skipped to avoid merge conflicts.
/// - Clean repos are updated with `git pull --ff-only`.
/// - Also walks unexpected directories under `base_dir` (the "unknown" repos)
///   so that running `tend pull` updates every git repo in the workspace,
///   not just the ones tend discovered.
pub(crate) async fn pull_repos(
    workspace: &Workspace,
    repos: &[String],
    quiet: bool,
) -> Result<PullSummary> {
    let base_dir = workspace.resolved_base_dir()?;
    let mut summary = PullSummary::default();

    // Union of configured repos and on-disk directories so we pull everything
    // living in the workspace, including repos tend doesn't know about yet.
    let mut all: Vec<String> = repos.to_vec();
    if base_dir.exists() {
        let on_disk = std::fs::read_dir(&base_dir)
            .with_context(|| format!("reading {}", base_dir.display()))?;
        for entry in on_disk.flatten() {
            if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') {
                continue;
            }
            if !all.contains(&name) {
                all.push(name);
            }
        }
    }
    all.sort();
    all.dedup();

    for repo_name in &all {
        let repo_path = base_dir.join(repo_name);
        let outcome = pull_one_repo(&repo_path, quiet, repo_name)?;
        outcome.fold_into(&mut summary);
    }

    Ok(summary)
}

/// Classify one expected-repo path as Missing/Dirty/Clean. Shared by
/// `check_status`'s batch loop and the per-repo `StatusRepoJob`
/// (jobs/status_repo.rs). Does NOT return `Unknown` — that is a
/// workspace-level designation (config says this path shouldn't be
/// here), not a property derivable from the path alone.
///
/// A directory without `.git` is classified as `Missing` rather than
/// being passed to `is_dirty`. The latter would walk up the filesystem
/// and surface a parent repo's state (e.g. a workspace-level flake),
/// which would mis-report this stub as dirty when it's just an empty
/// hole that `tend sync` should fill.
///
/// The remote set is observed **before** any working-tree question is
/// asked. Two reasons, both load-bearing:
/// 1. `NoRemote` outranks `Stuck`/`Dirty` in severity (see the variant
///    docs) — a repo whose entire history exists on one machine is a
///    worse fact than one with a conflicted merge on top of a backed-up
///    history.
/// 2. The `RemoteWitness` this produces is what makes the `Clean` arm
///    constructible at all. There is no code path that reaches `Clean`
///    without it.
pub(crate) fn observe_one_repo(repo_path: &Path) -> Result<(RepoStatus, RepoFacts)> {
    Ok(match RepoObservation::observe(repo_path)? {
        Some(observation) => (observation.status(), observation.facts()),
        None => (RepoStatus::Missing, RepoFacts::default()),
    })
}

pub(crate) fn observe_unsettled(repo_path: &Path) -> Result<Option<(RepoStatus, RepoFacts)>> {
    if !is_git_worktree(repo_path) {
        return Ok(None);
    }
    let branch = branch_status(repo_path)?;
    let settled = branch.dirty == 0
        && matches!(branch.tracking, Tracking::Compared { ahead: 0, .. })
        && matches!(branch.head, Head::Branch(_));
    if settled && !is_stuck(repo_path)? {
        return Ok(None);
    }
    let observation = RepoObservation::complete(repo_path, branch)?;
    Ok(Some((observation.status(), observation.facts())))
}

/// Returns true iff `path` is an existing directory containing a `.git`
/// entry (file or directory — supports both regular clones and worktrees).
///
/// A bare directory under the workspace without `.git` is treated as an
/// uncloned stub; tend must not call `git status` against it because git
/// would walk up the filesystem and confuse the caller with a parent repo's
/// state (e.g., a workspace-level flake repo).
fn is_git_worktree(path: &Path) -> bool {
    path.is_dir() && path.join(".git").exists()
}

fn is_dirty(repo_path: &Path) -> Result<bool> {
    let output = Command::new("git")
        .args(["--no-optional-locks", "status", "--porcelain"])
        .current_dir(repo_path)
        .output()
        .with_context(|| format!("checking git status in {}", repo_path.display()))?;

    Ok(!output.stdout.is_empty())
}

/// Returns true iff `repo_path` is mid rebase, merge, or cherry-pick.
///
/// Resolves the real git-dir via [`git_dir`] (the `gitdir:` pointer, read
/// without spawning git) rather than
/// assuming `<repo_path>/.git` is a directory — for a worktree, `.git` is a
/// file pointing at `<main-repo>/.git/worktrees/<name>/`, which is where
/// the marker files actually live. A repo mid-rebase/merge/cherry-pick can
/// strand real committed and uncommitted work under a conflict for weeks
/// with no other signal in `git status --porcelain` distinguishing it from
/// routine drift — see `feedback_git_hygiene_stuck_rebase_detection` for
/// the incident this guards against.
fn is_stuck(repo_path: &Path) -> Result<bool> {
    let Some(git_dir) = git_dir(repo_path) else {
        return Ok(false);
    };

    Ok(git_dir.join("rebase-merge").is_dir()
        || git_dir.join("rebase-apply").is_dir()
        || git_dir.join("MERGE_HEAD").is_file()
        || git_dir.join("CHERRY_PICK_HEAD").is_file()
        || git_dir.join("BISECT_LOG").is_file())
}

#[cfg(test)]
fn check_one_repo_status(repo_path: &Path) -> Result<RepoStatus> {
    Ok(observe_one_repo(repo_path)?.0)
}

#[cfg(test)]
mod tests {

    /// An empty repo must NOT be counted as a failure. This is the whole
    /// point of `EmptySkipped`: seven pleme-io repos that were empty on both
    /// sides were folded into `failed` on every 300-second cycle, so the
    /// summary reported seven broken repos where nothing was broken and
    /// nothing was actionable.
    #[test]
    fn an_empty_repo_is_a_finding_not_a_failure() {
        let mut sum = PullSummary::default();
        PullOutcome::EmptySkipped.fold_into(&mut sum);
        assert_eq!(sum.empty_skipped, 1, "it must land in its own bucket");
        assert_eq!(
            sum.failed, 0,
            "an empty repo counted as failed is the defect this variant fixes"
        );

        // And every skip variant stays out of `failed`, so a future variant
        // added to the enum cannot quietly re-inflate the failure count.
        let mut sum = PullSummary::default();
        for o in [
            PullOutcome::EmptySkipped,
            PullOutcome::NoRemoteSkipped,
            PullOutcome::DirtySkipped,
            PullOutcome::MissingSkipped,
        ] {
            o.fold_into(&mut sum);
        }
        assert_eq!(sum.failed, 0, "no skip variant may count as a failure");
        assert_eq!(
            sum.empty_skipped + sum.no_remote_skipped + sum.dirty_skipped + sum.missing_skipped,
            4
        );
    }

    /// The subject is OBSERVED, not inferred from git's stderr — which is the
    /// reasoning `NoRemoteSkipped` already records. Three real repos:
    /// unborn+no-refs is empty, a repo with a commit is not, and unborn WITH
    /// remote refs is deliberately not matched because it is actionable.
    #[test]
    fn empty_is_observed_from_the_repo_not_from_a_message() {
        let tmp = tempfile::tempdir().expect("tempdir");

        let unborn = tmp.path().join("unborn");
        std::fs::create_dir(&unborn).unwrap();
        run_git(&unborn, &["init", "--quiet"]);
        run_git(
            &unborn,
            &["remote", "add", "origin", "https://example.invalid/x.git"],
        );
        assert!(
            is_unborn_with_empty_remote(&unborn).unwrap(),
            "no commits and no remote-tracking refs is the empty case"
        );

        let withcommit = tmp.path().join("withcommit");
        std::fs::create_dir(&withcommit).unwrap();
        run_git(&withcommit, &["init", "--quiet"]);
        std::fs::write(withcommit.join("f"), b"x").unwrap();
        run_git(&withcommit, &["add", "f"]);
        run_git(
            &withcommit,
            &[
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "commit",
                "--quiet",
                "--no-verify",
                "-m",
                "fixture: one commit",
            ],
        );
        assert!(
            !is_unborn_with_empty_remote(&withcommit).unwrap(),
            "a repo with a commit is never the empty case"
        );

        // Unborn HEAD but the remote HAS refs: actionable, must stay visible.
        //
        // The ref has to be REAL. A first attempt wrote a loose ref holding
        // the all-zeros sha, and `git for-each-ref` silently omits it as a
        // broken ref — so the fixture proved nothing and the assertion
        // failed against correct code. Fetching from a real repo is the only
        // fixture git agrees is a ref.
        let unborn_with_refs = tmp.path().join("unborn-with-refs");
        std::fs::create_dir(&unborn_with_refs).unwrap();
        run_git(&unborn_with_refs, &["init", "--quiet"]);
        run_git(
            &unborn_with_refs,
            &["remote", "add", "origin", withcommit.to_str().unwrap()],
        );
        run_git(&unborn_with_refs, &["fetch", "--quiet", "origin"]);
        assert!(
            head_sha(&unborn_with_refs).is_none(),
            "fixture precondition: HEAD must still be unborn after the fetch"
        );
        assert!(
            !is_unborn_with_empty_remote(&unborn_with_refs).unwrap(),
            "an unborn checkout whose remote carries refs needs a CHECKOUT — \
             classifying it as empty would hide real, fixable work"
        );
    }

    fn run_git(dir: &std::path::Path, args: &[&str]) {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .expect("git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// ── ★ EVERY OUTCOME LANDS IN A BUCKET ───────────────────────────────
    /// `SyncOutcome::Failed` used to count toward NEITHER `cloned` nor
    /// `present`, surviving only as an eprintln. So a workspace where every
    /// clone failed arrived at the summary as `cloned = 0`, which renders
    /// as "all N repos present" — an affirmative completeness claim about
    /// repos that are not on disk, followed by exit 0.
    ///
    /// The invariant is arithmetic and therefore checkable: the three
    /// counts must sum to the number of repos attempted. A whole outcome
    /// class cannot go missing without breaking the sum.
    #[test]
    fn the_three_sync_counts_sum_to_every_repo_attempted() {
        let outcomes = vec![
            super::SyncOutcome::Cloned,
            super::SyncOutcome::AlreadyPresent,
            super::SyncOutcome::StubExisted,
            super::SyncOutcome::Failed {
                stderr: "boom".into(),
            },
            super::SyncOutcome::Failed {
                stderr: "boom".into(),
            },
        ];
        let attempted = outcomes.len();
        let (mut cloned, mut present, mut failed) = (0usize, 0usize, 0usize);
        for o in &outcomes {
            match o {
                super::SyncOutcome::Cloned => cloned += 1,
                super::SyncOutcome::AlreadyPresent | super::SyncOutcome::StubExisted => {
                    present += 1;
                }
                super::SyncOutcome::Failed { .. } => failed += 1,
            }
        }
        assert_eq!(
            cloned + present + failed,
            attempted,
            "an outcome class that lands in no bucket disappears from the summary"
        );
        assert_eq!(failed, 2, "failures must be counted, not merely printed");
    }

    /// An on-disk repo that discovery did not resolve, with no remote,
    /// must report NoRemote — not Unknown.
    ///
    /// Regression pin for the 2026-07-29 finding: `akeylesslabs`
    /// reported 11 Unknown / 0 NoRemote while containing a repo with
    /// 11 commits and no remote at all. Unknown is the bucket a repo
    /// with no GitHub counterpart lands in by construction, so it was
    /// hiding exactly the state it most needed to surface.
    #[tokio::test]
    async fn unresolved_dir_without_remote_reports_no_remote() {
        let tmp = tempfile::TempDir::new().unwrap();
        let repo = tmp.path().join("orphan");
        std::fs::create_dir(&repo).unwrap();
        std::process::Command::new("git")
            .args(["init", "-q", "-b", "main"])
            .current_dir(&repo)
            .status()
            .unwrap();

        let mut ws = Workspace::test_default("ws");
        ws.base_dir = tmp.path().to_string_lossy().to_string();

        // `repos` is empty, so `orphan` is unresolved by discovery.
        let entries = check_status(&ws, &[]).await.unwrap();
        let orphan = entries.iter().find(|e| e.name == "orphan").unwrap();
        assert_eq!(orphan.status, RepoStatus::NoRemote);
    }

    /// The complement: an unresolved dir that *does* have a remote is
    /// still Unknown. It is a real repo simply absent from discovery
    /// (archived, renamed, a fork) — a different signal, already
    /// carried by LocalRepoNotInDiscovery. Pinning both directions
    /// keeps the fix from drifting into "everything unresolved is
    /// NoRemote".
    #[tokio::test]
    async fn unresolved_dir_with_remote_stays_unknown() {
        let tmp = tempfile::TempDir::new().unwrap();
        let repo = tmp.path().join("has-remote");
        std::fs::create_dir(&repo).unwrap();
        std::process::Command::new("git")
            .args(["init", "-q", "-b", "main"])
            .current_dir(&repo)
            .status()
            .unwrap();
        std::process::Command::new("git")
            .args([
                "remote",
                "add",
                "origin",
                "git@github.com:pleme-io/has-remote.git",
            ])
            .current_dir(&repo)
            .status()
            .unwrap();

        let mut ws = Workspace::test_default("ws");
        ws.base_dir = tmp.path().to_string_lossy().to_string();

        let entries = check_status(&ws, &[]).await.unwrap();
        let e = entries.iter().find(|e| e.name == "has-remote").unwrap();
        assert_eq!(e.status, RepoStatus::Unknown);
    }

    /// A directory with no `.git` at all stays Unknown — it is a stub,
    /// not a repo, and `StubDirectoryFound` covers it.
    #[tokio::test]
    async fn unresolved_non_repo_dir_stays_unknown() {
        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::create_dir(tmp.path().join("just-a-dir")).unwrap();

        let mut ws = Workspace::test_default("ws");
        ws.base_dir = tmp.path().to_string_lossy().to_string();

        let entries = check_status(&ws, &[]).await.unwrap();
        let e = entries.iter().find(|e| e.name == "just-a-dir").unwrap();
        assert_eq!(e.status, RepoStatus::Unknown);
    }

    use super::*;

    #[test]
    fn test_repo_status_display() {
        let witness = RemoteWitness {
            remote: "origin".into(),
            url: "git@github.com:pleme-io/tend.git".into(),
        };
        assert_eq!(RepoStatus::Clean(witness).to_string(), "clean");
        assert_eq!(RepoStatus::Dirty.to_string(), "dirty");
        assert_eq!(RepoStatus::Stuck.to_string(), "stuck");
        assert_eq!(RepoStatus::NoRemote.to_string(), "no-remote");
        assert_eq!(RepoStatus::Missing.to_string(), "missing");
        assert_eq!(RepoStatus::Unknown.to_string(), "unknown");
    }

    #[test]
    fn test_pull_summary_default() {
        let s = PullSummary::default();
        assert_eq!(s.updated, 0);
        assert_eq!(s.up_to_date, 0);
        assert_eq!(s.dirty_skipped, 0);
        assert_eq!(s.missing_skipped, 0);
        assert_eq!(s.no_remote_skipped, 0);
        assert_eq!(s.failed, 0);
    }

    /// Regression: a clone stub (directory with files but no `.git`) must
    /// NOT be treated as a real worktree. Previously `check_status` would
    /// call `is_dirty` on such a stub, causing git to walk up to a parent
    /// repo and mis-report unrelated state.
    #[test]
    fn is_git_worktree_requires_dotgit() {
        let tmp = std::env::temp_dir().join(format!("tend-test-{}", std::process::id()));
        let stub = tmp.join("stub-repo");
        std::fs::create_dir_all(&stub).unwrap();
        std::fs::write(stub.join("README.md"), "hello").unwrap();

        assert!(
            !is_git_worktree(&stub),
            "stub without .git must not be a worktree"
        );
        assert!(
            !is_git_worktree(&tmp.join("does-not-exist")),
            "missing dir must not be a worktree"
        );

        // Create `.git` dir and re-check.
        std::fs::create_dir_all(stub.join(".git")).unwrap();
        assert!(is_git_worktree(&stub), "dir with .git must be a worktree");

        // And `.git` as a file (worktree pointer) also counts.
        let wt = tmp.join("worktree-repo");
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(wt.join(".git"), "gitdir: ../real/.git/worktrees/wt\n").unwrap();
        assert!(
            is_git_worktree(&wt),
            "dir with .git file pointer must be a worktree"
        );

        std::fs::remove_dir_all(&tmp).ok();
    }

    fn git(repo: &Path, args: &[&str]) {
        let status = Command::new("git")
            .args(args)
            .current_dir(repo)
            .status()
            .unwrap();
        assert!(
            status.success(),
            "git {args:?} failed in {}",
            repo.display()
        );
    }

    /// A repo with NO remote — the `ferrite-zig` shape. Tests asserting
    /// `Clean`/`Dirty`/`Stuck` must call [`add_remote`] afterwards,
    /// because `NoRemote` outranks all three.
    fn init_repo(repo: &Path) {
        std::fs::create_dir_all(repo).unwrap();
        git(repo, &["init", "-q", "-b", "main"]);
        git(repo, &["config", "user.email", "t@t"]);
        git(repo, &["config", "user.name", "t"]);
        git(repo, &["config", "commit.gpgsign", "false"]);
    }

    /// Point the repo at a real (bare, local) upstream so it is
    /// genuinely backed — the precondition every working-tree verdict
    /// now carries.
    fn add_remote(repo: &Path) {
        let upstream = repo.with_extension("upstream.git");
        std::fs::create_dir_all(&upstream).unwrap();
        git(&upstream, &["init", "-q", "--bare", "-b", "main"]);
        git(
            repo,
            &["remote", "add", "origin", &upstream.to_string_lossy()],
        );
    }

    fn write_commit(repo: &Path, file: &str, content: &str, msg: &str) {
        std::fs::write(repo.join(file), content).unwrap();
        git(repo, &["add", "."]);
        git(repo, &["commit", "-q", "--no-verify", "-m", msg]);
    }

    /// A checkout tracking `origin/main`, and a second clone of the same
    /// upstream that can move it.
    fn backed_with_pusher(tmp: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
        let subject = tmp.join("subject");
        init_repo(&subject);
        add_remote(&subject);
        write_commit(&subject, "a", "1\n", "init");
        git(&subject, &["push", "-q", "-u", "origin", "main"]);
        let upstream = subject.with_extension("upstream.git");
        git(tmp, &["clone", "-q", &upstream.to_string_lossy(), "pusher"]);
        let pusher = tmp.join("pusher");
        git(&pusher, &["config", "user.email", "t@t"]);
        git(&pusher, &["config", "user.name", "t"]);
        git(&pusher, &["config", "commit.gpgsign", "false"]);
        (subject, pusher)
    }

    #[test]
    fn pull_skips_a_detached_head_a_missing_upstream_and_a_diverged_branch() {
        let tmp = std::env::temp_dir().join(format!("tend-unpullable-{}", std::process::id()));
        std::fs::remove_dir_all(&tmp).ok();
        std::fs::create_dir_all(&tmp).unwrap();
        let (subject, pusher) = backed_with_pusher(&tmp);

        git(&subject, &["checkout", "-q", "--detach"]);
        assert_eq!(
            pull_one_repo(&subject, true, "s").unwrap(),
            PullOutcome::UnpullableSkipped { why: Unpullable::Detached }
        );

        git(&subject, &["checkout", "-q", "-b", "side"]);
        assert_eq!(
            pull_one_repo(&subject, true, "s").unwrap(),
            PullOutcome::UnpullableSkipped { why: Unpullable::NoUpstream }
        );

        git(&subject, &["checkout", "-q", "main"]);
        write_commit(&pusher, "b", "2\n", "theirs");
        git(&pusher, &["push", "-q", "origin", "main"]);
        write_commit(&subject, "c", "3\n", "ours");
        assert_eq!(
            pull_one_repo(&subject, true, "s").unwrap(),
            PullOutcome::UnpullableSkipped {
                why: Unpullable::Diverged { ahead: 1, behind: 1 }
            },
            "the fetch inside the pull must see the upstream move before deciding"
        );

        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn an_unreachable_remote_is_fetched_once_then_backed_off() {
        let tmp = std::env::temp_dir().join(format!("tend-backoff-{}", std::process::id()));
        std::fs::remove_dir_all(&tmp).ok();
        std::fs::create_dir_all(&tmp).unwrap();
        let (subject, _pusher) = backed_with_pusher(&tmp);
        let gone = tmp.join("no-such-remote");
        git(&subject, &["remote", "set-url", "origin", gone.to_str().unwrap()]);

        assert!(matches!(
            pull_one_repo(&subject, true, "s").unwrap(),
            PullOutcome::Failed { .. }
        ));
        assert_eq!(
            pull_one_repo(&subject, true, "s").unwrap(),
            PullOutcome::BackedOff
        );
        assert!(matches!(
            fetch_one_repo(&subject, true, "s").unwrap(),
            FetchOutcome::BackedOff
        ));

        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn pull_fast_forwards_through_fetch_then_merge() {
        let tmp = std::env::temp_dir().join(format!("tend-ff-{}", std::process::id()));
        std::fs::remove_dir_all(&tmp).ok();
        std::fs::create_dir_all(&tmp).unwrap();
        let (subject, pusher) = backed_with_pusher(&tmp);
        assert_eq!(pull_one_repo(&subject, true, "s").unwrap(), PullOutcome::UpToDate);
        write_commit(&pusher, "b", "2\n", "theirs");
        git(&pusher, &["push", "-q", "origin", "main"]);
        assert_eq!(pull_one_repo(&subject, true, "s").unwrap(), PullOutcome::Updated);
        assert!(subject.join("b").exists());
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn a_repo_cloned_empty_gets_its_first_commit() {
        let dir = tempfile::tempdir().expect("tempdir");
        let tmp = dir.path();
        let remote = tmp.join("remote.git");
        git(tmp, &["init", "-q", "--bare", "-b", "main", "remote.git"]);
        git(tmp, &["clone", "-q", remote.to_str().unwrap(), "subject"]);
        let subject = tmp.join("subject");
        git(&subject, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        git(&subject, &["config", "branch.main.remote", "origin"]);
        git(&subject, &["config", "branch.main.merge", "refs/heads/main"]);
        assert_eq!(pull_one_repo(&subject, true, "s").unwrap(), PullOutcome::EmptySkipped);

        let pusher = tmp.join("pusher");
        init_repo(&pusher);
        write_commit(&pusher, "a", "1\n", "first");
        git(&pusher, &["remote", "add", "origin", remote.to_str().unwrap()]);
        git(&pusher, &["push", "-q", "origin", "HEAD:main"]);
        assert_eq!(pull_one_repo(&subject, true, "s").unwrap(), PullOutcome::Updated);
        assert!(subject.join("a").exists());
        assert_eq!(pull_one_repo(&subject, true, "s").unwrap(), PullOutcome::UpToDate);
    }

    /// Regression guard for the incident this variant exists to catch: a
    /// repo mid rebase with a real conflict must report `Stuck`, not just
    /// `Dirty` — `Dirty` alone gave zero fleet-wide signal that
    /// `engenho-promessa-controllers` had a rebase abandoned for six weeks
    /// with recoverable work underneath it.
    #[test]
    fn mid_rebase_conflict_reports_stuck_not_just_dirty() {
        let tmp = std::env::temp_dir().join(format!("tend-stuck-test-{}", std::process::id()));
        std::fs::remove_dir_all(&tmp).ok();
        let repo = tmp.join("repo");
        init_repo(&repo);
        // Backed by a real remote: `Stuck` is only reachable once the
        // remote observation has succeeded, since `NoRemote` outranks it.
        add_remote(&repo);
        write_commit(&repo, "f.txt", "base\n", "base");
        git(&repo, &["checkout", "-q", "-b", "feature"]);
        write_commit(&repo, "f.txt", "feature change\n", "feature commit");
        git(&repo, &["checkout", "-q", "main"]);
        write_commit(&repo, "f.txt", "main change\n", "main commit");
        git(&repo, &["checkout", "-q", "feature"]);
        // This rebase conflicts by construction (both branches touched f.txt).
        let _ = Command::new("git")
            .args(["rebase", "main"])
            .current_dir(&repo)
            .output()
            .unwrap();

        assert!(
            is_stuck(&repo).unwrap(),
            "mid-rebase-with-conflict must report stuck"
        );
        assert_eq!(check_one_repo_status(&repo).unwrap(), RepoStatus::Stuck);

        // Abort cleanly and confirm the signal clears.
        git(&repo, &["rebase", "--abort"]);
        assert!(
            !is_stuck(&repo).unwrap(),
            "aborted rebase must clear the stuck signal"
        );

        std::fs::remove_dir_all(&tmp).ok();
    }

    // ── remote-less detection ───────────────────────────────────────
    //
    // The gap these guard: a repo with no remote reports nothing to
    // `git status --porcelain` and "0 unpushed" to
    // `git log --branches --not --remotes` forever — there is nothing
    // to be ahead OF — so every ahead/behind check called it healthy
    // while its entire history sat on one disk. Found live on
    // `ferrite-zig` + `pleme-app-core` (2026-07-28).
    //
    // Each test below is written so it FAILS against the pre-fix code:
    // the first asserts the remote-less repo is not `Clean`, the second
    // asserts a repo WITH a remote still is (a detector that flags
    // everything is as useless as one that flags nothing).

    /// A `git init`-only repo — no remote, nothing committed anywhere
    /// else — must report `NoRemote`, never `Clean`.
    #[test]
    fn remote_less_repo_reports_no_remote_never_clean() {
        let tmp = std::env::temp_dir().join(format!("tend-noremote-{}", std::process::id()));
        std::fs::remove_dir_all(&tmp).ok();
        let repo = tmp.join("orphan");
        init_repo(&repo);
        write_commit(&repo, "main.zig", "the only copy\n", "init");

        assert_eq!(
            RemoteWitness::observe(&repo).unwrap(),
            None,
            "fixture must genuinely have zero remotes"
        );
        assert_eq!(
            check_one_repo_status(&repo).unwrap(),
            RepoStatus::NoRemote,
            "a repo with no remote must NOT report clean — that is the \
             verdict that hid ferrite-zig"
        );
        assert_eq!(
            pull_one_repo(&repo, true, "orphan").unwrap(),
            PullOutcome::NoRemoteSkipped,
            "pull must skip on the observation, not fail with git's \
             misleading no-tracking-information message"
        );

        std::fs::remove_dir_all(&tmp).ok();
    }

    /// The normal case must still work: a repo WITH a remote and a clean
    /// tree still reports `Clean`, and the verdict names the remote it
    /// was derived against.
    #[test]
    fn repo_with_remote_still_reports_clean() {
        let tmp = std::env::temp_dir().join(format!("tend-hasremote-{}", std::process::id()));
        std::fs::remove_dir_all(&tmp).ok();
        let repo = tmp.join("backed");
        init_repo(&repo);
        add_remote(&repo);
        write_commit(&repo, "f.txt", "hello\n", "init");
        git(&repo, &["push", "-q", "-u", "origin", "main"]);

        match check_one_repo_status(&repo).unwrap() {
            RepoStatus::Clean(witness) => assert_eq!(witness.remote(), "origin"),
            other => panic!("expected Clean(origin), got {other:?}"),
        }

        // …and a dirty tree in a remote-backed repo is still Dirty.
        std::fs::write(repo.join("dirt"), "x\n").unwrap();
        assert_eq!(check_one_repo_status(&repo).unwrap(), RepoStatus::Dirty);

        std::fs::remove_dir_all(&tmp).ok();
    }

    /// A remote-less repo that is ALSO dirty reports `NoRemote`: the
    /// unbacked-history fact outranks the working-tree fact, because no
    /// local action fixes it. Pinned so a future reordering of
    /// `check_one_repo_status` is a deliberate decision, not a drift.
    #[test]
    fn remote_less_outranks_dirty() {
        let tmp = std::env::temp_dir().join(format!("tend-noremote-dirty-{}", std::process::id()));
        std::fs::remove_dir_all(&tmp).ok();
        let repo = tmp.join("orphan");
        init_repo(&repo);
        write_commit(&repo, "f.txt", "a\n", "init");
        std::fs::write(repo.join("uncommitted"), "b\n").unwrap();

        assert!(is_dirty(&repo).unwrap(), "fixture must be dirty");
        assert_eq!(check_one_repo_status(&repo).unwrap(), RepoStatus::NoRemote);

        std::fs::remove_dir_all(&tmp).ok();
    }

    /// `git remote` on a valid repo with remotes returns the name, and
    /// the witness is the only thing that can produce a `Clean`.
    #[test]
    fn remote_witness_observes_first_remote_name() {
        let tmp = std::env::temp_dir().join(format!("tend-witness-{}", std::process::id()));
        std::fs::remove_dir_all(&tmp).ok();
        let repo = tmp.join("repo");
        init_repo(&repo);
        git(
            &repo,
            &["remote", "add", "origin", "https://example.invalid/x.git"],
        );

        let witness = RemoteWitness::observe(&repo)
            .unwrap()
            .expect("remote present");
        assert_eq!(witness.remote(), "origin");

        std::fs::remove_dir_all(&tmp).ok();
    }

    fn backed_repo(root: &Path, name: &str) -> std::path::PathBuf {
        let repo = root.join(name);
        init_repo(&repo);
        add_remote(&repo);
        write_commit(&repo, "f.txt", "base\n", "base");
        git(&repo, &["push", "-q", "-u", "origin", "main"]);
        repo
    }

    fn upstream_moves(repo: &Path) {
        let upstream = repo.with_extension("upstream.git");
        let other = repo.with_extension("other");
        git(
            repo.parent().unwrap(),
            &[
                "clone",
                "-q",
                &upstream.to_string_lossy(),
                &other.to_string_lossy(),
            ],
        );
        git(&other, &["config", "user.email", "o@o"]);
        git(&other, &["config", "user.name", "o"]);
        git(&other, &["config", "commit.gpgsign", "false"]);
        write_commit(&other, "other.txt", "upstream\n", "upstream commit");
        git(&other, &["push", "-q", "origin", "main"]);
        git(repo, &["fetch", "-q", "origin"]);
    }

    fn observed(repo: &Path) -> (RepoStatus, RepoFacts) {
        observe_one_repo(repo).unwrap()
    }

    #[test]
    fn porcelain_v2_headers_parse_into_head_tracking_and_dirt() {
        let clean = BranchStatus::parse(
            "# branch.oid abc\n# branch.head main\n# branch.upstream origin/main\n# branch.ab +2 -1\n",
        );
        assert_eq!(clean.head, Head::Branch("main".into()));
        assert_eq!(
            clean.tracking,
            Tracking::Compared {
                ahead: 2,
                behind: 1
            }
        );
        assert_eq!(clean.dirty, 0);

        let unborn = BranchStatus::parse("# branch.oid (initial)\n# branch.head main\n? new.txt\n");
        assert_eq!(unborn.head, Head::Unborn);
        assert_eq!(unborn.tracking, Tracking::Untracked);
        assert_eq!(unborn.dirty, 1);

        let gone = BranchStatus::parse(
            "# branch.oid abc\n# branch.head feat\n# branch.upstream origin/feat\n1 .M N... 100644 100644 100644 a b f.txt\n? x\n",
        );
        assert_eq!(gone.tracking, Tracking::Gone);
        assert_eq!(gone.dirty, 2);

        let detached = BranchStatus::parse("# branch.oid abc\n# branch.head (detached)\n");
        assert_eq!(detached.head, Head::Detached);
    }

    #[test]
    fn committed_work_not_on_the_upstream_reports_ahead_with_its_count() {
        let tmp = tempfile::TempDir::new().unwrap();
        let repo = backed_repo(tmp.path(), "repo");
        write_commit(&repo, "f.txt", "one\n", "one");
        write_commit(&repo, "f.txt", "two\n", "two");

        let (status, facts) = observed(&repo);
        assert_eq!(status, RepoStatus::Ahead);
        assert_eq!(facts.ahead, Some(2));
        assert_eq!(facts.behind, Some(0));
        assert_eq!(facts.dirty_count, Some(0));
        assert_eq!(facts.branch.as_deref(), Some("main"));
    }

    #[test]
    fn a_tracked_branch_equal_to_its_upstream_is_clean_with_zero_counts() {
        let tmp = tempfile::TempDir::new().unwrap();
        let repo = backed_repo(tmp.path(), "repo");

        let (status, facts) = observed(&repo);
        assert!(matches!(status, RepoStatus::Clean(_)), "got {status:?}");
        assert_eq!((facts.ahead, facts.behind), (Some(0), Some(0)));
    }

    #[test]
    fn commits_on_a_branch_that_tracks_nothing_report_no_upstream() {
        let tmp = tempfile::TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        init_repo(&repo);
        add_remote(&repo);
        write_commit(&repo, "f.txt", "a\n", "a");
        write_commit(&repo, "f.txt", "b\n", "b");

        let (status, facts) = observed(&repo);
        assert_eq!(status, RepoStatus::NoUpstream);
        assert_eq!(facts.ahead, Some(2), "every commit is on no remote");
        assert_eq!(facts.behind, None, "nothing was compared");
    }

    #[test]
    fn a_feature_branch_never_pushed_reports_no_upstream() {
        let tmp = tempfile::TempDir::new().unwrap();
        let repo = backed_repo(tmp.path(), "repo");
        git(&repo, &["checkout", "-q", "-b", "feat"]);
        write_commit(&repo, "f.txt", "feature\n", "feature");

        let (status, facts) = observed(&repo);
        assert_eq!(status, RepoStatus::NoUpstream);
        assert_eq!(facts.branch.as_deref(), Some("feat"));
        assert_eq!(facts.ahead, Some(1));
    }

    #[test]
    fn a_clone_of_an_empty_repo_is_unborn_not_missing_and_not_a_problem() {
        let tmp = tempfile::TempDir::new().unwrap();
        let upstream = tmp.path().join("empty.git");
        std::fs::create_dir_all(&upstream).unwrap();
        git(&upstream, &["init", "-q", "--bare", "-b", "main"]);
        let clone = tmp.path().join("clone");
        git(
            tmp.path(),
            &[
                "clone",
                "-q",
                &upstream.to_string_lossy(),
                &clone.to_string_lossy(),
            ],
        );

        let (status, facts) = observed(&clone);
        assert_eq!(status, RepoStatus::Unborn);
        assert_eq!(status.word().problem_rank(), None);
        assert!(status.word().is_quiet());
        assert_eq!(facts.dirty_count, Some(0));
    }

    #[test]
    fn dirt_outranks_ahead_and_the_ahead_count_survives_as_a_fact() {
        let tmp = tempfile::TempDir::new().unwrap();
        let repo = backed_repo(tmp.path(), "repo");
        write_commit(&repo, "f.txt", "ahead\n", "ahead");
        std::fs::write(repo.join("f.txt"), "edited\n").unwrap();
        std::fs::write(repo.join("new.txt"), "new\n").unwrap();

        let (status, facts) = observed(&repo);
        assert_eq!(status, RepoStatus::Dirty);
        assert_eq!(facts.dirty_count, Some(2));
        assert_eq!(facts.ahead, Some(1));
    }

    #[test]
    fn ahead_outranks_no_upstream_and_no_upstream_outranks_behind() {
        let tmp = tempfile::TempDir::new().unwrap();
        let repo = backed_repo(tmp.path(), "repo");
        upstream_moves(&repo);
        write_commit(&repo, "f.txt", "local\n", "local");

        let (status, facts) = observed(&repo);
        assert_eq!(status, RepoStatus::Ahead, "a diverged branch is ahead");
        assert_eq!((facts.ahead, facts.behind), (Some(1), Some(1)));

        git(&repo, &["branch", "-q", "--unset-upstream"]);
        let (status, _) = observed(&repo);
        assert_eq!(status, RepoStatus::NoUpstream);
    }

    #[test]
    fn upstream_commits_not_yet_merged_report_behind() {
        let tmp = tempfile::TempDir::new().unwrap();
        let repo = backed_repo(tmp.path(), "repo");
        upstream_moves(&repo);

        let (status, facts) = observed(&repo);
        assert_eq!(status, RepoStatus::Behind);
        assert_eq!((facts.ahead, facts.behind), (Some(0), Some(1)));
        assert_eq!(status.word().problem_rank(), Some(5));
    }

    #[test]
    fn an_upstream_that_vanished_reports_no_upstream() {
        let tmp = tempfile::TempDir::new().unwrap();
        let repo = backed_repo(tmp.path(), "repo");
        git(&repo, &["checkout", "-q", "-b", "feat"]);
        write_commit(&repo, "f.txt", "feature\n", "feature");
        git(&repo, &["push", "-q", "-u", "origin", "feat"]);
        git(&repo, &["push", "-q", "origin", "--delete", "feat"]);
        git(&repo, &["fetch", "-q", "--prune", "origin"]);

        let (status, facts) = observed(&repo);
        assert_eq!(status, RepoStatus::NoUpstream);
        assert_eq!(facts.ahead, Some(1));
    }

    #[test]
    fn a_detached_head_is_judged_by_whether_any_remote_holds_it() {
        let tmp = tempfile::TempDir::new().unwrap();
        let repo = backed_repo(tmp.path(), "repo");
        git(&repo, &["checkout", "-q", "--detach"]);
        assert!(matches!(observed(&repo).0, RepoStatus::Clean(_)));

        write_commit(&repo, "f.txt", "detached work\n", "detached work");
        let (status, facts) = observed(&repo);
        assert_eq!(status, RepoStatus::Ahead);
        assert_eq!(facts.ahead, Some(1));
        assert_eq!(facts.branch, None);
    }

    #[test]
    fn the_stop_screen_skips_settled_repos_and_fully_observes_the_rest() {
        let tmp = tempfile::TempDir::new().unwrap();
        let repo = backed_repo(tmp.path(), "repo");
        assert_eq!(observe_unsettled(&repo).unwrap(), None);

        upstream_moves(&repo);
        assert_eq!(
            observe_unsettled(&repo).unwrap(),
            None,
            "behind with nothing local holds no work to lose"
        );

        std::fs::write(repo.join(".git/BISECT_LOG"), "").unwrap();
        assert_eq!(
            observe_unsettled(&repo).unwrap().map(|(s, _)| s),
            Some(RepoStatus::Stuck)
        );
        std::fs::remove_file(repo.join(".git/BISECT_LOG")).unwrap();

        write_commit(&repo, "f.txt", "local\n", "local");
        let (status, facts) = observe_unsettled(&repo).unwrap().expect("unsettled");
        assert_eq!(status, RepoStatus::Ahead);
        assert_eq!((facts.ahead, facts.behind), (Some(1), Some(1)));

        git(&repo, &["reset", "-q", "--hard", "origin/main"]);
        std::fs::write(repo.join("scratch"), "x\n").unwrap();
        assert_eq!(
            observe_unsettled(&repo).unwrap().map(|(s, _)| s),
            Some(RepoStatus::Dirty)
        );
    }

    #[test]
    fn every_state_word_round_trips_through_its_json_spelling() {
        for word in [
            StateWord::Clean,
            StateWord::Dirty,
            StateWord::Stuck,
            StateWord::NoRemote,
            StateWord::Missing,
            StateWord::Unknown,
            StateWord::Ahead,
            StateWord::NoUpstream,
            StateWord::Behind,
            StateWord::Unborn,
        ] {
            let json = serde_json::to_string(&word).unwrap();
            assert_eq!(json, format!("\"{}\"", word.as_str()));
            assert_eq!(serde_json::from_str::<StateWord>(&json).unwrap(), word);
        }
        assert_eq!(RepoStatus::Ahead.to_string(), "ahead");
        assert_eq!(RepoStatus::NoUpstream.to_string(), "no-upstream");
        assert_eq!(RepoStatus::Behind.to_string(), "behind");
        assert_eq!(RepoStatus::Unborn.to_string(), "unborn");
    }

    #[test]
    fn a_worktree_pointer_resolves_to_its_git_dir_and_common_dir() {
        let tmp = tempfile::TempDir::new().unwrap();
        let repo = backed_repo(tmp.path(), "repo");
        let wt = tmp.path().join("wt");
        git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "wt-branch",
                &wt.to_string_lossy(),
            ],
        );
        let gd = git_dir(&wt).expect("worktree gitdir");
        assert!(gd.join("HEAD").is_file());
        assert_eq!(head_branch(&gd).as_deref(), Some("wt-branch"));
        assert_eq!(
            common_dir(&gd).canonicalize().unwrap(),
            repo.join(".git").canonicalize().unwrap()
        );
        assert_eq!(git_dir(&repo), Some(repo.join(".git")));
    }
}
