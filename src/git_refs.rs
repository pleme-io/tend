//! Ref reads over the git protocol: a repository's default-branch HEAD and
//! its latest tag from one `git ls-remote`, which spends none of the GitHub
//! REST quota.
//!
//! The REST path (`/repos/{o}/{r}` + `/git/ref/heads/{b}` + `/tags`) costs
//! three requests per repository per watch cycle against the shared
//! 5000/h token; `git ls-remote --symref <url> HEAD refs/tags/*` answers
//! both questions in one quota-free round trip. The REST path stays as the
//! configured-off variant [`RefSource::Api`].

use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::secret::GitConfigEnv;

/// Where tend reads a repository's HEAD and latest tag from.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "kebab-case")]
pub enum RefSource {
    /// `git ls-remote` against the forge: no REST quota spent.
    #[default]
    Git,
    /// The GitHub REST API: three requests per repository per read.
    Api,
}

/// The `github_reads:` block: how tend reads GitHub state that has a
/// quota-free path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default)]
pub struct GithubReadsConfig {
    /// Where HEAD and latest-tag reads go (watch, flake input watches,
    /// the head cache, file-watch change gating). `git` (default) spends
    /// no REST quota; `api` is the REST path, kept as the off variant.
    pub refs: RefSource,
    /// The git remote base a ref read is sent to: `<base>/<org>/<repo>.git`.
    pub git_base: String,
    /// Seconds one `git ls-remote` may run before the read is a failure.
    pub ls_remote_timeout_secs: u64,
    /// Org repository discovery (which has no git path) sends each page
    /// with `If-None-Match`, so an unchanged page answers `304` and spends
    /// no quota. `false` lists every page unconditionally, the off variant.
    pub discovery_conditional: bool,
}

impl Default for GithubReadsConfig {
    fn default() -> Self {
        Self {
            refs: RefSource::Git,
            git_base: "https://github.com".to_owned(),
            ls_remote_timeout_secs: 60,
            discovery_conditional: true,
        }
    }
}

static INSTALLED: Mutex<Option<GithubReadsConfig>> = Mutex::new(None);

/// Install the resolved `github_reads` config for this process. Called by
/// the one config load path, beside the credential chain.
pub(crate) fn install(cfg: &GithubReadsConfig) {
    *INSTALLED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(cfg.clone());
}

/// The installed `github_reads` config, or its default when none was loaded.
pub(crate) fn installed() -> GithubReadsConfig {
    INSTALLED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
        .unwrap_or_default()
}

/// What one `ls-remote` answered.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RemoteRefs {
    /// The commit HEAD points at (the default branch tip).
    pub head: Option<String>,
    /// The branch HEAD is a symref to, when the server says.
    pub head_branch: Option<String>,
    /// The highest tag by version order, without `refs/tags/`.
    pub latest_tag: Option<String>,
}

/// Parse `git ls-remote --symref <url> HEAD refs/tags/*` output.
#[must_use]
pub fn parse_ls_remote(out: &str) -> RemoteRefs {
    let mut refs = RemoteRefs::default();
    let mut tags: Vec<&str> = Vec::new();
    for line in out.lines() {
        let Some((left, name)) = line.split_once('\t') else {
            continue;
        };
        if let Some(target) = left.strip_prefix("ref: ") {
            if name == "HEAD" {
                refs.head_branch = Some(
                    target
                        .strip_prefix("refs/heads/")
                        .unwrap_or(target)
                        .to_owned(),
                );
            }
            continue;
        }
        if name == "HEAD" {
            refs.head = Some(left.trim().to_owned());
        } else if let Some(tag) = name.strip_prefix("refs/tags/") {
            if !tag.ends_with("^{}") {
                tags.push(tag);
            }
        }
    }
    refs.latest_tag = tags
        .into_iter()
        .max_by(|a, b| version_cmp(a, b))
        .map(str::to_owned);
    refs
}

/// Version order over tag names: digit runs compare as numbers, the rest
/// as text, a leading `v` ignored, so `v1.10.0` > `v1.9.3` > `1.9.3-rc1`
/// is decided by the numbers first.
#[must_use]
pub fn version_cmp(a: &str, b: &str) -> Ordering {
    let strip = |s: &str| s.strip_prefix('v').unwrap_or(s).to_owned();
    let (sa, sb) = (strip(a), strip(b));
    let (ca, cb) = (chunks(&sa), chunks(&sb));
    for (x, y) in ca.iter().zip(cb.iter()) {
        let ord = match (x, y) {
            (Chunk::Num(m), Chunk::Num(n)) => m.cmp(n),
            (Chunk::Num(_), Chunk::Text(_)) => Ordering::Greater,
            (Chunk::Text(_), Chunk::Num(_)) => Ordering::Less,
            (Chunk::Text(s), Chunk::Text(t)) => s.cmp(t),
        };
        if ord != Ordering::Equal {
            return ord;
        }
    }
    match ca.len().cmp(&cb.len()) {
        Ordering::Equal => a.cmp(b),
        Ordering::Greater => match ca.get(cb.len()) {
            Some(Chunk::Text(t)) if t.starts_with('-') => Ordering::Less,
            _ => Ordering::Greater,
        },
        Ordering::Less => match cb.get(ca.len()) {
            Some(Chunk::Text(t)) if t.starts_with('-') => Ordering::Greater,
            _ => Ordering::Less,
        },
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Chunk {
    Num(u128),
    Text(String),
}

fn chunks(s: &str) -> Vec<Chunk> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut digits = false;
    for ch in s.chars() {
        let d = ch.is_ascii_digit();
        if !cur.is_empty() && d != digits {
            out.push(chunk(&cur, digits));
            cur.clear();
        }
        digits = d;
        cur.push(ch);
    }
    if !cur.is_empty() {
        out.push(chunk(&cur, digits));
    }
    out
}

fn chunk(s: &str, digits: bool) -> Chunk {
    if digits {
        s.parse()
            .map_or_else(|_| Chunk::Text(s.to_owned()), Chunk::Num)
    } else {
        Chunk::Text(s.to_owned())
    }
}

/// Run `git ls-remote --symref <url> HEAD refs/tags/*` with no prompt: no
/// terminal prompt, no credential helper, ssh in batch mode. `auth` carries
/// the token for an https remote through the environment, never argv.
pub async fn ls_remote(url: &str, auth: &GitConfigEnv, timeout: Duration) -> Result<RemoteRefs> {
    let mut cmd = tokio::process::Command::new("git");
    cmd.args([
        "-c",
        "credential.helper=",
        "ls-remote",
        "--symref",
        url,
        "HEAD",
        "refs/tags/*",
    ])
    .env("GIT_TERMINAL_PROMPT", "0")
    .env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes")
    .stdin(std::process::Stdio::null())
    .kill_on_drop(true);
    auth.apply_async(&mut cmd);
    let out = tokio::time::timeout(timeout, cmd.output())
        .await
        .with_context(|| format!("git ls-remote {url}: timed out after {timeout:?}"))?
        .with_context(|| format!("git ls-remote {url}: spawn"))?;
    if !out.status.success() {
        anyhow::bail!(
            "git ls-remote {url}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let refs = parse_ls_remote(&String::from_utf8_lossy(&out.stdout));
    if refs.head.is_none() {
        anyhow::bail!("git ls-remote {url}: no HEAD advertised");
    }
    Ok(refs)
}

/// Ref reads over git for one process lifetime (one daemon cycle or one
/// command): each repository is asked once, and its HEAD and latest tag are
/// both served from that one answer.
pub struct GitRefReader {
    base: String,
    timeout: Duration,
    memo: tokio::sync::Mutex<HashMap<String, RemoteRefs>>,
}

impl GitRefReader {
    #[must_use]
    pub fn new(cfg: &GithubReadsConfig) -> Self {
        Self {
            base: cfg.git_base.trim_end_matches('/').to_owned(),
            timeout: Duration::from_secs(cfg.ls_remote_timeout_secs.max(1)),
            memo: tokio::sync::Mutex::new(HashMap::new()),
        }
    }

    /// The remote a read for `org/repo` is sent to.
    #[must_use]
    pub fn url(&self, org: &str, repo: &str) -> String {
        format!("{}/{org}/{repo}.git", self.base)
    }

    /// HEAD and latest tag of `org/repo`, asked once per reader.
    pub async fn refs(&self, org: &str, repo: &str) -> Result<RemoteRefs> {
        let url = self.url(org, repo);
        let mut memo = self.memo.lock().await;
        if let Some(hit) = memo.get(&url) {
            return Ok(hit.clone());
        }
        let auth = if url.starts_with("https://github.com/") {
            crate::gh_auth::token().map_or_else(GitConfigEnv::new, |t| crate::gh_auth::git_auth(&t))
        } else {
            GitConfigEnv::new()
        };
        let refs = ls_remote(&url, &auth, self.timeout).await?;
        memo.insert(url, refs.clone());
        Ok(refs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OUT: &str = "ref: refs/heads/main\tHEAD\n\
        1111111111111111111111111111111111111111\tHEAD\n\
        2222222222222222222222222222222222222222\trefs/tags/v1.9.3\n\
        3333333333333333333333333333333333333333\trefs/tags/v1.10.0\n\
        4444444444444444444444444444444444444444\trefs/tags/v1.10.0^{}\n\
        5555555555555555555555555555555555555555\trefs/tags/v1.10.0-rc1\n";

    #[test]
    fn ls_remote_output_gives_head_branch_and_highest_tag() {
        let refs = parse_ls_remote(OUT);
        assert_eq!(
            refs.head.as_deref(),
            Some("1111111111111111111111111111111111111111")
        );
        assert_eq!(refs.head_branch.as_deref(), Some("main"));
        assert_eq!(refs.latest_tag.as_deref(), Some("v1.10.0"));
    }

    #[test]
    fn empty_ls_remote_output_has_no_head_and_no_tag() {
        assert_eq!(parse_ls_remote(""), RemoteRefs::default());
    }

    #[test]
    fn version_order_is_numeric_and_puts_prereleases_first() {
        assert_eq!(version_cmp("v1.10.0", "v1.9.3"), Ordering::Greater);
        assert_eq!(version_cmp("1.10.0-rc1", "1.10.0"), Ordering::Less);
        assert_eq!(version_cmp("v2", "v1.99"), Ordering::Greater);
        assert_eq!(version_cmp("1.0.0", "v1.0.0"), Ordering::Less);
    }

    #[test]
    fn the_default_ref_source_is_git() {
        assert_eq!(GithubReadsConfig::default().refs, RefSource::Git);
    }

    fn git(dir: &std::path::Path, args: &[&str]) {
        let st = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .output()
            .unwrap();
        assert!(st.status.success(), "git {args:?}: {st:?}");
    }

    fn rev(dir: &std::path::Path) -> String {
        let out = std::process::Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(dir)
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    #[tokio::test]
    async fn a_reader_answers_head_and_latest_tag_from_a_git_remote() {
        let tmp = tempfile::tempdir().unwrap();
        let work = tmp.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        git(&work, &["init", "-q", "-b", "trunk"]);
        git(&work, &["commit", "-q", "--allow-empty", "-m", "a"]);
        git(&work, &["tag", "v0.9.0"]);
        git(&work, &["commit", "-q", "--allow-empty", "-m", "b"]);
        git(&work, &["tag", "-a", "v0.10.0", "-m", "x"]);
        git(&work, &["commit", "-q", "--allow-empty", "-m", "c"]);
        let head = rev(&work);
        let remote = tmp.path().join("org");
        std::fs::create_dir_all(&remote).unwrap();
        git(
            tmp.path(),
            &[
                "clone",
                "-q",
                "--bare",
                work.to_str().unwrap(),
                remote.join("repo.git").to_str().unwrap(),
            ],
        );

        let reader = GitRefReader::new(&GithubReadsConfig {
            git_base: tmp.path().to_str().unwrap().to_owned(),
            ..GithubReadsConfig::default()
        });
        let refs = reader.refs("org", "repo").await.unwrap();
        assert_eq!(refs.head.as_deref(), Some(head.as_str()));
        assert_eq!(refs.head_branch.as_deref(), Some("trunk"));
        assert_eq!(refs.latest_tag.as_deref(), Some("v0.10.0"));
    }

    #[tokio::test]
    async fn a_missing_remote_is_an_error_not_an_empty_answer() {
        let tmp = tempfile::tempdir().unwrap();
        let reader = GitRefReader::new(&GithubReadsConfig {
            git_base: tmp.path().to_str().unwrap().to_owned(),
            ..GithubReadsConfig::default()
        });
        assert!(reader.refs("org", "absent").await.is_err());
    }
}
