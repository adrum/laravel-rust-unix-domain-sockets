//! Helpers shared by the tests.

#![allow(dead_code)]

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;

/// A temporary directory short enough for a socket path, which macOS limits to 104 bytes. The
/// system's temporary directory is often longer there.
pub struct ShortDir(PathBuf);

impl ShortDir {
    pub fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let name = format!("sock-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
        let dir = PathBuf::from("/tmp").join(name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    pub fn socket(&self) -> PathBuf {
        self.0.join("app.sock")
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for ShortDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Send a request over the socket at `path`, as a proxy that sends `forwarded_for` in
/// `X-Forwarded-For` would, and return the response's status line and body.
pub async fn request(
    path: &Path,
    method: &str,
    uri: &str,
    forwarded_for: Option<&str>,
    body: &str,
) -> (String, String) {
    let mut stream = UnixStream::connect(path).await.unwrap();
    let mut head = format!(
        "{method} {uri} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Length: {}\r\n",
        body.len()
    );
    if let Some(forwarded_for) = forwarded_for {
        head.push_str(&format!("X-Forwarded-For: {forwarded_for}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).await.unwrap();
    stream.write_all(body.as_bytes()).await.unwrap();

    let mut response = Vec::new();
    stream.read_to_end(&mut response).await.unwrap();
    let response = String::from_utf8_lossy(&response).into_owned();
    let (head, body) = response.split_once("\r\n\r\n").unwrap_or((&response, ""));
    let status = head.lines().next().unwrap_or_default().to_owned();
    (status, body.to_owned())
}

/// `GET /` over the socket at `path`, returning the body.
pub async fn get(path: &Path, forwarded_for: Option<&str>) -> String {
    request(path, "GET", "/", forwarded_for, "").await.1
}

/// An address on `127.0.0.1` that nothing listens on.
pub fn unused_address() -> SocketAddr {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
}
