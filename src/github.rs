use anyhow::Result;
use async_trait::async_trait;

/// Trait abstracting GitHub API interactions for testability.
///
/// Production code uses `HttpGitHubClient`, which delegates to todoku's GitHub client.
/// Tests can substitute a mock that returns predetermined responses.
#[async_trait]
pub trait GitHubClient: Send + Sync {
    /// Get the HEAD commit SHA for a repo.
    async fn get_repo_head(&self, org: &str, repo: &str) -> Result<String>;

    /// Get the latest tag for a repo (returns None if no tags).
    async fn get_latest_tag(&self, org: &str, repo: &str) -> Result<Option<String>>;

    /// Detect the primary language of a repo.
    async fn detect_repo_language(&self, org: &str, repo: &str) -> Result<Option<String>>;

    /// Get the git blob SHA, size, and download URL for a file in a repo.
    /// Uses: GET /repos/{org}/{repo}/contents/{path}
    async fn get_file_sha(
        &self,
        org: &str,
        repo: &str,
        path: &str,
    ) -> Result<(String, u64, String)>;

    /// True when [`Self::get_repo_head`] spends no REST quota, so a caller
    /// may gate a quota-spending read on a HEAD change.
    fn refs_are_free(&self) -> bool {
        false
    }
}

/// Real implementation backed by todoku's GitHub client.
pub struct HttpGitHubClient {
    inner: todoku::GitHubClient,
    refs: Option<crate::git_refs::GitRefReader>,
}

impl HttpGitHubClient {
    /// Authenticated by the configured `github_auth` chain, resolved now.
    /// Construct one per cycle/command — an App installation token is
    /// short-lived, and the chain memoizes, so this is cheap.
    pub fn new() -> Result<Self> {
        let inner = crate::gh_auth::credentials().todoku_client(crate::provider::GITHUB_API)?;
        Ok(Self::with_reads(inner, &crate::git_refs::installed()))
    }

    /// A client whose ref reads follow `reads`: over git when
    /// `reads.refs` is `git`, over REST when it is `api`.
    #[must_use]
    pub fn with_reads(
        inner: todoku::GitHubClient,
        reads: &crate::git_refs::GithubReadsConfig,
    ) -> Self {
        let refs = match reads.refs {
            crate::git_refs::RefSource::Git => Some(crate::git_refs::GitRefReader::new(reads)),
            crate::git_refs::RefSource::Api => None,
        };
        Self { inner, refs }
    }
}

#[async_trait]
impl GitHubClient for HttpGitHubClient {
    async fn get_repo_head(&self, org: &str, repo: &str) -> Result<String> {
        use todoku::GitHubApi;
        if let Some(reader) = &self.refs {
            return reader
                .refs(org, repo)
                .await?
                .head
                .ok_or_else(|| anyhow::anyhow!("{org}/{repo}: no HEAD advertised"));
        }
        Ok(self.inner.get_repo_head(org, repo).await?)
    }

    async fn get_latest_tag(&self, org: &str, repo: &str) -> Result<Option<String>> {
        use todoku::GitHubApi;
        if let Some(reader) = &self.refs {
            return Ok(reader.refs(org, repo).await?.latest_tag);
        }
        Ok(self.inner.get_latest_tag(org, repo).await?)
    }

    fn refs_are_free(&self) -> bool {
        self.refs.is_some()
    }

    async fn detect_repo_language(&self, org: &str, repo: &str) -> Result<Option<String>> {
        use todoku::GitHubApi;
        Ok(self.inner.get_primary_language(org, repo).await?)
    }

    async fn get_file_sha(
        &self,
        org: &str,
        repo: &str,
        path: &str,
    ) -> Result<(String, u64, String)> {
        use todoku::GitHubApi;
        let info = self.inner.get_file_info(org, repo, path).await?;
        Ok((info.sha, info.size, info.download_url))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git_refs::{GithubReadsConfig, RefSource};

    fn dead_api() -> todoku::GitHubClient {
        todoku::GitHubClient::from_client(
            todoku::HttpClient::builder()
                .base_url("http://127.0.0.1:9")
                .retry(todoku::RetryPolicy {
                    max_retries: 0,
                    ..todoku::RetryPolicy::default()
                })
                .build()
                .unwrap(),
        )
    }

    fn git(dir: &std::path::Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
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
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    #[tokio::test]
    async fn the_default_client_reads_head_and_tag_over_git_and_never_asks_the_api() {
        let tmp = tempfile::tempdir().unwrap();
        let work = tmp.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        git(&work, &["init", "-q", "-b", "main"]);
        git(&work, &["commit", "-q", "--allow-empty", "-m", "a"]);
        git(&work, &["tag", "v1.2.0"]);
        let head = git(&work, &["rev-parse", "HEAD"]);
        std::fs::create_dir_all(tmp.path().join("org")).unwrap();
        git(
            tmp.path(),
            &["clone", "-q", "--bare", "work", "org/repo.git"],
        );

        let client = HttpGitHubClient::with_reads(
            dead_api(),
            &GithubReadsConfig {
                git_base: tmp.path().to_str().unwrap().to_owned(),
                ..GithubReadsConfig::default()
            },
        );
        assert!(client.refs_are_free());
        assert_eq!(client.get_repo_head("org", "repo").await.unwrap(), head);
        assert_eq!(
            client
                .get_latest_tag("org", "repo")
                .await
                .unwrap()
                .as_deref(),
            Some("v1.2.0")
        );
    }

    #[tokio::test]
    async fn the_api_variant_reads_refs_over_rest() {
        let client = HttpGitHubClient::with_reads(
            dead_api(),
            &GithubReadsConfig {
                refs: RefSource::Api,
                ..GithubReadsConfig::default()
            },
        );
        assert!(!client.refs_are_free());
        assert!(client.get_repo_head("org", "repo").await.is_err());
    }
}
