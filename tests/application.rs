//! A Laravel for Rust application served on the socket.

#![cfg(unix)]

mod support;

use laravel::Application;
use laravel::config::Env;
use laravel::foundation::ApplicationBuilder;
use laravel::http::Request;
use unix_socket::UnixSocket;

use support::ShortDir;

/// An application with a route that answers with the client's address.
fn application() -> ApplicationBuilder {
    Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_routing(|routing, _| {
            routing.api(|route| {
                route.get("/ip", async |request: Request| request.ip().to_string());
            });
        })
}

/// Listen on a socket in `dir` as `run` would for `laravel serve`.
fn listen(dir: &ShortDir) -> UnixSocket {
    let env = Env::from_iter([("SERVER_SOCKET", dir.socket().to_string_lossy().into_owned())]);
    UnixSocket::from_args(&["serve"], &env).unwrap().unwrap()
}

/// Serve the application on its configured address.
fn serve(application: Application) {
    let server = &application.config().server;
    let address = format!("{}:{}", server.host, server.port);
    tokio::spawn(async move { application.serve(address).await });
}

async fn ip(dir: &ShortDir, forwarded_for: Option<&str>) -> String {
    let (status, body) = support::request(&dir.socket(), "GET", "/api/ip", forwarded_for, "").await;
    assert!(status.contains("200"), "{status}: {body}");
    body
}

#[tokio::test(flavor = "multi_thread")]
async fn the_application_serves_on_the_socket_and_sees_the_client() {
    let dir = ShortDir::new();
    let socket = listen(&dir);

    let application = socket.configure(application()).try_create().unwrap();
    let server = &application.config().server;
    assert_eq!(server.host, "127.0.0.1");
    assert_eq!(server.port, socket.server().port());
    serve(application);

    // The proxy's `X-Forwarded-For` names the client.
    assert_eq!(ip(&dir, Some("203.0.113.7")).await, "203.0.113.7");
    assert_eq!(ip(&dir, None).await, "127.0.0.1");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_application_keeps_the_proxies_it_trusts() {
    let dir = ShortDir::new();
    let socket = listen(&dir);

    let builder = application()
        .with_config(|config, _| config.app.name = "Bookings".into())
        .with_middleware(|middleware, _| {
            middleware.trust_proxies(["10.0.0.0/8"]);
        });
    let application = socket.configure(builder).try_create().unwrap();
    assert_eq!(application.config().app.name, "Bookings");
    serve(application);

    // 10.0.0.2 is a proxy the application trusts, so the client is the address before it.
    assert_eq!(ip(&dir, Some("203.0.113.7, 10.0.0.2")).await, "203.0.113.7");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_application_that_trusts_every_proxy_still_does() {
    let dir = ShortDir::new();
    let socket = listen(&dir);

    let builder = application().with_middleware(|middleware, _| {
        middleware.trust_proxies(["*"]);
    });
    serve(socket.configure(builder).try_create().unwrap());

    // With `*`, only the calling proxy is trusted, so the client is the last address it reports.
    assert_eq!(ip(&dir, Some("198.51.100.1, 203.0.113.7")).await, "203.0.113.7");
}

#[tokio::test(flavor = "multi_thread")]
async fn without_the_trusted_proxy_the_header_is_ignored() {
    let dir = ShortDir::new();
    let socket = listen(&dir);

    // Pointed at the server, as `configure` does, but without trusting the proxy.
    let server = socket.server();
    let builder = application().with_config(move |config, _| {
        config.server.host = server.ip().to_string();
        config.server.port = server.port();
    });
    serve(builder.try_create().unwrap());

    assert_eq!(ip(&dir, Some("203.0.113.7")).await, "127.0.0.1");
}

#[test]
fn without_a_socket_the_application_serves_on_tcp() {
    for env in [
        Env::from_iter([("APP_NAME", "Bookings")]),
        Env::from_iter([("SERVER_SOCKET", "")]),
    ] {
        assert!(UnixSocket::from_args(&["serve"], &env).unwrap().is_none());
    }
}

#[test]
fn other_commands_never_listen() {
    let dir = ShortDir::new();
    let env = Env::from_iter([("SERVER_SOCKET", dir.socket().to_string_lossy().into_owned())]);

    for args in [
        &["migrate"][..],
        &["queue:work"],
        &["serve", "--port", "9000"],
        &["serve", "--host=0.0.0.0"],
        &["serve", "--help"],
    ] {
        assert!(UnixSocket::from_args(args, &env).unwrap().is_none(), "{args:?}");
        assert!(!dir.socket().exists(), "{args:?}");
    }
}

#[test]
fn a_bad_mode_stops_listening() {
    let dir = ShortDir::new();
    let env = Env::from_iter([
        ("SERVER_SOCKET", dir.socket().to_string_lossy().into_owned()),
        ("SERVER_SOCKET_MODE", "rw-rw----".to_owned()),
    ]);

    let error = UnixSocket::from_args(&["serve"], &env).unwrap_err();
    assert!(error.to_string().contains("SERVER_SOCKET_MODE"), "{error}");
    assert!(!dir.socket().exists());
}

#[test]
fn the_mode_comes_from_the_environment() {
    use std::os::unix::fs::PermissionsExt;

    let dir = ShortDir::new();
    let env = Env::from_iter([
        ("SERVER_SOCKET", dir.socket().to_string_lossy().into_owned()),
        ("SERVER_SOCKET_MODE", "0660".to_owned()),
    ]);

    let _socket = UnixSocket::from_args::<&str>(&[], &env).unwrap().unwrap();
    let mode = std::fs::metadata(dir.socket()).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o660);
}
