//! Org repository listing with conditional requests.
//!
//! Listing an org's repositories has no git path, so it stays on the REST
//! API, but every page is sent with `If-None-Match: <the ETag it last
//! answered>`. GitHub answers an unchanged page `304 Not Modified`, which an
//! authenticated request is not charged for, and the page is served from
//! the copy stored beside the discovery cache. A `200` replaces the copy.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

const PER_PAGE: usize = 100;

/// One listed repository: what discovery reads from a page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ListedRepo {
    pub name: String,
    #[serde(default)]
    pub archived: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredPage {
    etag: String,
    repos: Vec<ListedRepo>,
}

/// The ETag and body of every page last answered, keyed by page URL.
#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct EtagPages {
    pages: BTreeMap<String, StoredPage>,
}

impl EtagPages {
    /// The stored pages at `path`; empty when absent or unreadable.
    pub(crate) fn load(path: &Path) -> Self {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub(crate) fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(path, serde_json::to_vec(self)?)
    }
}

/// Where an org's page ETags are stored.
pub(crate) fn etag_path(org: &str) -> PathBuf {
    crate::cache::tend_cache_root()
        .join("discovery")
        .join(format!("{org}.etag.json"))
}

/// What one listing cost.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ListingCost {
    /// Pages answered `200`: charged against the quota.
    pub fresh: u32,
    /// Pages answered `304`: not charged.
    pub not_modified: u32,
}

/// A conditional REST lister against `base` (`https://api.github.com`).
pub(crate) struct ConditionalLister {
    http: reqwest::Client,
    base: String,
    token: Option<String>,
}

impl ConditionalLister {
    pub(crate) fn new(base: &str, token: Option<String>) -> Result<Self, todoku::TodokuError> {
        let http = reqwest::Client::builder()
            .user_agent("tend")
            .timeout(std::time::Duration::from_secs(30))
            .build()?;
        Ok(Self {
            http,
            base: base.trim_end_matches('/').to_owned(),
            token,
        })
    }

    /// Every repository of `owner` under `segment` (`orgs` or `users`),
    /// each page asked conditionally against `pages`.
    pub(crate) async fn list(
        &self,
        segment: &str,
        owner: &str,
        pages: &mut EtagPages,
        cost: &mut ListingCost,
    ) -> Result<Vec<ListedRepo>, todoku::TodokuError> {
        let mut all = Vec::new();
        for page in 1u32.. {
            let url = format!(
                "{}/{segment}/{owner}/repos?per_page={PER_PAGE}&type=all&page={page}",
                self.base
            );
            let mut req = self
                .http
                .get(&url)
                .header(reqwest::header::ACCEPT, "application/vnd.github+json");
            if let Some(t) = &self.token {
                req = req.bearer_auth(t);
            }
            if let Some(stored) = pages.pages.get(&url) {
                req = req.header(reqwest::header::IF_NONE_MATCH, &stored.etag);
            }
            let resp = req.send().await?;
            let status = resp.status().as_u16();
            let repos = if status == 304 {
                cost.not_modified += 1;
                pages
                    .pages
                    .get(&url)
                    .map(|p| p.repos.clone())
                    .unwrap_or_default()
            } else if (200..300).contains(&status) {
                cost.fresh += 1;
                let etag = resp
                    .headers()
                    .get(reqwest::header::ETAG)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned);
                let repos: Vec<ListedRepo> = resp.json().await?;
                match etag {
                    Some(etag) => {
                        pages.pages.insert(
                            url.clone(),
                            StoredPage {
                                etag,
                                repos: repos.clone(),
                            },
                        );
                    }
                    None => {
                        pages.pages.remove(&url);
                    }
                }
                repos
            } else {
                let body = resp.text().await.unwrap_or_default();
                return Err(todoku::TodokuError::Http { status, body });
            };
            let short = repos.len() < PER_PAGE;
            all.extend(repos);
            if short {
                break;
            }
        }
        Ok(all)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    async fn mock(fresh: Arc<AtomicUsize>, not_modified: Arc<AtomicUsize>) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                let mut buf = vec![0u8; 8192];
                let mut n = 0;
                while !buf[..n].windows(4).any(|w| w == b"\r\n\r\n") {
                    match sock.read(&mut buf[n..]).await {
                        Ok(0) | Err(_) => break,
                        Ok(k) => n += k,
                    }
                }
                let req = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
                let resp = if req.contains("if-none-match: \"e1\"") {
                    not_modified.fetch_add(1, Ordering::SeqCst);
                    "HTTP/1.1 304 Not Modified\r\netag: \"e1\"\r\nconnection: close\r\n\r\n"
                        .to_owned()
                } else {
                    fresh.fetch_add(1, Ordering::SeqCst);
                    let body = r#"[{"name":"b","archived":true},{"name":"a"}]"#;
                    format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\netag: \"e1\"\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    )
                };
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn an_unchanged_page_is_asked_conditionally_and_served_from_the_stored_copy() {
        let fresh = Arc::new(AtomicUsize::new(0));
        let not_modified = Arc::new(AtomicUsize::new(0));
        let base = mock(fresh.clone(), not_modified.clone()).await;
        let lister = ConditionalLister::new(&base, Some("t".into())).unwrap();
        let mut pages = EtagPages::default();

        let mut cost = ListingCost::default();
        let first = lister
            .list("orgs", "o", &mut pages, &mut cost)
            .await
            .unwrap();
        assert_eq!(
            cost,
            ListingCost {
                fresh: 1,
                not_modified: 0
            }
        );

        let mut cost = ListingCost::default();
        let second = lister
            .list("orgs", "o", &mut pages, &mut cost)
            .await
            .unwrap();
        assert_eq!(
            cost,
            ListingCost {
                fresh: 0,
                not_modified: 1
            }
        );
        assert_eq!(first, second);
        assert_eq!(second.len(), 2);
        assert_eq!(fresh.load(Ordering::SeqCst), 1);
        assert_eq!(not_modified.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn stored_etags_survive_a_save_and_load() {
        let fresh = Arc::new(AtomicUsize::new(0));
        let not_modified = Arc::new(AtomicUsize::new(0));
        let base = mock(fresh.clone(), not_modified.clone()).await;
        let lister = ConditionalLister::new(&base, None).unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("o.etag.json");

        let mut pages = EtagPages::load(&path);
        lister
            .list("orgs", "o", &mut pages, &mut ListingCost::default())
            .await
            .unwrap();
        pages.save(&path).unwrap();

        let mut pages = EtagPages::load(&path);
        lister
            .list("orgs", "o", &mut pages, &mut ListingCost::default())
            .await
            .unwrap();
        assert_eq!(fresh.load(Ordering::SeqCst), 1);
        assert_eq!(not_modified.load(Ordering::SeqCst), 1);
    }
}
