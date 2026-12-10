use anyhow::{Context, Result};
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

    async fn get_public_head(&self, org: &str, repo: &str) -> Result<String> {
        anyhow::bail!("{org}/{repo}: this client has no public read path")
    }

    async fn get_public_file(
        &self,
        org: &str,
        repo: &str,
        rev: &str,
        path: &str,
    ) -> Result<(String, Vec<u8>)> {
        anyhow::bail!("{org}/{repo}@{rev}:{path}: this client has no public read path")
    }
}

#[must_use]
pub fn blob_sha(bytes: &[u8]) -> String {
    use sha1::{Digest, Sha1};
    let mut h = Sha1::new();
    h.update(format!("blob {}\0", bytes.len()).as_bytes());
    h.update(bytes);
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// Real implementation backed by todoku's GitHub client.
pub struct HttpGitHubClient {
    inner: todoku::GitHubClient,
    refs: Option<crate::git_refs::GitRefReader>,
    public: crate::git_refs::GitRefReader,
    raw_base: String,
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
        Self {
            inner,
            refs,
            public: crate::git_refs::GitRefReader::new(reads),
            raw_base: reads.raw_base.trim_end_matches('/').to_owned(),
        }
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

    async fn get_public_head(&self, org: &str, repo: &str) -> Result<String> {
        self.public.anonymous_head(org, repo).await
    }

    async fn get_public_file(
        &self,
        org: &str,
        repo: &str,
        rev: &str,
        path: &str,
    ) -> Result<(String, Vec<u8>)> {
        let url = format!(
            "{}/{org}/{repo}/{rev}/{}",
            self.raw_base,
            path.trim_start_matches('/')
        );
        let resp = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(300))
            .build()?
            .get(&url)
            .send()
            .await
            .with_context(|| format!("GET {url}"))?;
        let status = resp.status();
        if !status.is_success() {
            anyhow::bail!("GET {url}: {status}");
        }
        let bytes = resp
            .bytes()
            .await
            .with_context(|| format!("reading body from {url}"))?
            .to_vec();
        Ok((blob_sha(&bytes), bytes))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::git_refs::{GithubReadsConfig, RefSource};

    use crate::test_support::{dead_api, git};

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

    #[test]
    fn a_blob_sha_is_the_one_git_records() {
        assert_eq!(
            blob_sha(b"hello\n"),
            "ce013625030ba8dba906f756967f9e9ca394464a"
        );
        assert_eq!(blob_sha(b""), "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391");
    }

    fn public_fixture(body: &'static [u8]) -> (tempfile::TempDir, String) {
        let tmp = tempfile::tempdir().unwrap();
        let work = tmp.path().join("work");
        std::fs::create_dir_all(work.join("api")).unwrap();
        git(&work, &["init", "-q", "-b", "main"]);
        std::fs::write(work.join("api/spec.yaml"), body).unwrap();
        git(&work, &["add", "."]);
        git(&work, &["commit", "-q", "-m", "a"]);
        let head = git(&work, &["rev-parse", "HEAD"]);
        std::fs::create_dir_all(tmp.path().join("acme")).unwrap();
        git(
            tmp.path(),
            &["clone", "-q", "--bare", "work", "acme/spec-repo.git"],
        );
        (tmp, head)
    }

    pub(crate) async fn public_client(
        body: &'static [u8],
    ) -> (tempfile::TempDir, String, HttpGitHubClient) {
        let (tmp, head) = public_fixture(body);
        let want = format!("get /acme/spec-repo/{head}/api/spec.yaml ");
        let raw = crate::test_support::serve(move |req| {
            if req.starts_with(&want) && !req.contains("authorization:") {
                crate::test_support::response("200 OK", "text/plain", body)
            } else {
                crate::test_support::response("404 Not Found", "text/plain", b"404: Not Found")
            }
        })
        .await;
        let client = HttpGitHubClient::with_reads(
            dead_api(),
            &GithubReadsConfig {
                git_base: tmp.path().to_str().unwrap().to_owned(),
                raw_base: raw,
                ..GithubReadsConfig::default()
            },
        );
        (tmp, head, client)
    }

    #[tokio::test]
    async fn a_public_read_hashes_the_bytes_it_fetched_without_the_api() {
        let (tmp, head, client) = public_client(b"openapi: 3.0.0\n").await;
        assert_eq!(
            client.get_public_head("acme", "spec-repo").await.unwrap(),
            head
        );
        let (sha, bytes) = client
            .get_public_file("acme", "spec-repo", &head, "api/spec.yaml")
            .await
            .unwrap();
        assert_eq!(bytes, b"openapi: 3.0.0\n");
        let work = tmp.path().join("work");
        assert_eq!(sha, git(&work, &["rev-parse", "HEAD:api/spec.yaml"]));
    }

    #[tokio::test]
    async fn a_public_read_that_is_not_2xx_is_an_error_not_a_body() {
        let (_tmp, head, client) = public_client(b"x").await;
        let err = client
            .get_public_file("acme", "spec-repo", &head, "api/absent.yaml")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("404"), "{err}");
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
