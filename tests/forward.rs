//! The socket and its forwarding, with a plain HTTP server behind it.

#![cfg(unix)]

mod support;

use std::io::ErrorKind;
use std::net::SocketAddr;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::time::Duration;

use laravel::axum::extract::ConnectInfo;
use laravel::axum::http::HeaderMap;
use laravel::axum::routing::{get, post};
use laravel::axum::{self, Router};
use unix_socket::UnixSocket;

use support::ShortDir;

/// Serve a router that answers `/` with the peer's address and `X-Forwarded-For`, and echoes the
/// body of a `POST /`.
async fn server() -> SocketAddr {
    let router = Router::new()
        .route(
            "/",
            get(async |ConnectInfo(peer): ConnectInfo<SocketAddr>, headers: HeaderMap| {
                let forwarded = headers
                    .get("x-forwarded-for")
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or_default()
                    .to_owned();
                format!("{} {forwarded}", peer.ip())
            }),
        )
        .route("/", post(async |body: String| body));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router.into_make_service_with_connect_info::<SocketAddr>())
            .await
            .unwrap();
    });
    address
}

#[tokio::test]
async fn requests_reach_the_server_from_loopback() {
    let dir = ShortDir::new();
    let server = server().await;
    let socket = UnixSocket::forward(dir.socket(), None, server).unwrap();

    assert_eq!(socket.path(), dir.socket());
    assert_eq!(socket.server(), server);
    // The server sees the forwarder's loopback address, and the header the proxy sent comes
    // through untouched.
    assert_eq!(
        support::get(&dir.socket(), Some("203.0.113.7")).await,
        "127.0.0.1 203.0.113.7"
    );
}

#[tokio::test]
async fn large_bodies_go_both_ways() {
    let dir = ShortDir::new();
    let _socket = UnixSocket::forward(dir.socket(), None, server().await).unwrap();

    let body = "laravel ".repeat(1 << 17);
    let (status, echoed) = support::request(&dir.socket(), "POST", "/", None, &body).await;
    assert!(status.contains("200"), "{status}");
    assert_eq!(echoed.len(), body.len());
    assert_eq!(echoed, body);
}

#[tokio::test]
async fn connections_wait_for_the_server_to_start() {
    let dir = ShortDir::new();
    let address = support::unused_address();
    let _socket = UnixSocket::forward(dir.socket(), None, address).unwrap();

    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        let listener = tokio::net::TcpListener::bind(address).await.unwrap();
        let router = Router::new().route("/", get(async || "booted"));
        axum::serve(listener, router).await.unwrap();
    });

    assert_eq!(support::get(&dir.socket(), None).await, "booted");
}

#[test]
fn a_mode_sets_the_sockets_permissions() {
    let dir = ShortDir::new();
    let _socket = UnixSocket::forward(dir.socket(), Some(0o660), support::unused_address()).unwrap();

    let metadata = std::fs::metadata(dir.socket()).unwrap();
    assert!(metadata.file_type().is_socket());
    assert_eq!(metadata.permissions().mode() & 0o777, 0o660);
}

#[tokio::test]
async fn a_stale_socket_is_replaced() {
    let dir = ShortDir::new();
    // As a process that crashed would, leave the socket behind.
    drop(std::os::unix::net::UnixListener::bind(dir.socket()).unwrap());
    assert!(dir.socket().exists());

    let _socket = UnixSocket::forward(dir.socket(), None, server().await).unwrap();
    assert_eq!(support::get(&dir.socket(), None).await, "127.0.0.1 ");
}

#[test]
fn a_socket_in_use_is_left_alone() {
    let dir = ShortDir::new();
    let _live = std::os::unix::net::UnixListener::bind(dir.socket()).unwrap();

    let error = UnixSocket::forward(dir.socket(), None, support::unused_address()).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::AddrInUse, "{error}");
    assert!(dir.socket().exists());
}

#[test]
fn a_path_that_isnt_a_socket_is_left_alone() {
    let dir = ShortDir::new();
    std::fs::write(dir.socket(), "keep me").unwrap();

    let error = UnixSocket::forward(dir.socket(), None, support::unused_address()).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::AlreadyExists, "{error}");
    assert_eq!(std::fs::read_to_string(dir.socket()).unwrap(), "keep me");
}

#[test]
fn bad_paths_are_explained() {
    let dir = ShortDir::new();
    let long = dir.path().join(format!("{}.sock", "s".repeat(120)));
    let missing = dir.path().join("missing").join("app.sock");

    for (path, message) in [
        (std::path::PathBuf::new(), "empty"),
        ("@app".into(), "abstract"),
        (long, "limited to"),
        (missing, "doesn't exist"),
    ] {
        let error = UnixSocket::forward(&path, None, support::unused_address()).unwrap_err();
        assert!(error.to_string().contains(message), "{}: {error}", path.display());
    }
}

#[test]
fn dropping_removes_the_socket() {
    let dir = ShortDir::new();
    let socket = UnixSocket::forward(dir.socket(), None, support::unused_address()).unwrap();
    assert!(dir.socket().exists());

    drop(socket);
    assert!(!dir.socket().exists());
}

#[test]
fn dropping_keeps_a_socket_that_replaced_it() {
    let dir = ShortDir::new();
    let socket = UnixSocket::forward(dir.socket(), None, support::unused_address()).unwrap();

    // A newer process took the path over, as a restart that didn't wait would.
    std::fs::remove_file(dir.socket()).unwrap();
    let _newer = std::os::unix::net::UnixListener::bind(dir.socket()).unwrap();

    drop(socket);
    assert!(dir.socket().exists());
}
