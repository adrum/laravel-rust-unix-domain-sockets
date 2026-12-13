//! A termination signal, in a test binary of its own so it closes no other test's socket.

#![cfg(unix)]

mod support;

use std::time::{Duration, Instant};

use unix_socket::UnixSocket;

use support::ShortDir;

#[test]
fn a_termination_signal_removes_the_socket() {
    let dir = ShortDir::new();
    let socket = UnixSocket::forward(dir.socket(), None, support::unused_address()).unwrap();
    // Give the forwarding thread time to listen for signals.
    std::thread::sleep(Duration::from_millis(200));

    let status = std::process::Command::new("kill")
        .args(["-TERM", &std::process::id().to_string()])
        .status()
        .unwrap();
    assert!(status.success());

    let deadline = Instant::now() + Duration::from_secs(5);
    while dir.socket().exists() {
        assert!(Instant::now() < deadline, "the socket is still there after SIGTERM");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(std::os::unix::net::UnixStream::connect(dir.socket()).is_err());
    drop(socket);
}
