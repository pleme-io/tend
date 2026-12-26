use std::path::Path;

pub fn git(dir: &Path, args: &[&str]) -> String {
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

pub fn allocated_blob(path: &Path, bytes: usize) {
    use std::os::unix::fs::MetadataExt;
    let mut x = 0x9E37_79B9_7F4A_7C15_u64;
    let body: Vec<u8> = (0..bytes)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x.to_le_bytes()[3]
        })
        .collect();
    std::fs::write(path, body).unwrap();
    std::fs::File::open(path).unwrap().sync_all().unwrap();
    let until = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while std::fs::metadata(path).unwrap().blocks() * 512 < bytes as u64 {
        assert!(
            std::time::Instant::now() < until,
            "{}: the disk never counted {bytes} bytes",
            path.display()
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

pub fn dead_api() -> todoku::GitHubClient {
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

pub fn response(status: &str, content_type: &str, body: &[u8]) -> Vec<u8> {
    let mut out = format!(
        "HTTP/1.1 {status}\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    out.extend_from_slice(body);
    out
}

pub async fn serve<F>(answer: F) -> String
where
    F: Fn(&str) -> Vec<u8> + Send + Sync + 'static,
{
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
            let _ = sock.write_all(&answer(&req)).await;
        }
    });
    format!("http://{addr}")
}
