//! The socket and the forwarding of its connections to the server.

use std::io;
use std::net::SocketAddr;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener as StdUnixListener, UnixStream as StdUnixStream};
use std::path::{Path, PathBuf};
use std::thread::JoinHandle;
use std::time::Duration;

use tokio::net::{TcpStream, UnixListener, UnixStream};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::oneshot;

/// The longest socket path every Unix-like system accepts: macOS and the BSDs leave room for 103
/// bytes, and Linux for 107.
const MAX_PATH: usize = 103;

/// How long a connection waits for the server to start listening, as it does while the
/// application boots.
const DIAL_TIMEOUT: Duration = Duration::from_secs(10);

/// A unix domain socket whose connections are forwarded to the application's server on a loopback
/// TCP address.
///
/// The socket stops accepting connections when the process gets `SIGINT` or `SIGTERM`, as the
/// server does, and is removed then. Dropping the `UnixSocket` removes it too, unless another
/// process has already replaced it with its own. Connections already forwarded carry on until
/// either side closes them or the `UnixSocket` is dropped.
#[derive(Debug)]
pub struct UnixSocket {
    path: PathBuf,
    server: SocketAddr,
    stop: Option<oneshot::Sender<()>>,
    forwarding: Option<JoinHandle<()>>,
}

impl UnixSocket {
    /// Listen on the unix domain socket at `path` and forward each connection to `server`, a TCP
    /// address such as `127.0.0.1:8000`. With a `mode`, such as `0o660`, the socket gets those
    /// permissions. Without one, the process's umask decides.
    ///
    /// A socket left behind by a process that stopped without removing it is replaced.
    ///
    /// # Errors
    ///
    /// Fails, without removing anything, when another process listens on the socket or when
    /// something other than a socket is at `path`. Also fails when the path is empty, names a
    /// Linux abstract socket (it starts with `@`), is too long, or is in a directory that doesn't
    /// exist.
    pub fn forward(path: impl AsRef<Path>, mode: Option<u32>, server: SocketAddr) -> io::Result<Self> {
        let path = path.as_ref();
        if path.as_os_str().is_empty() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "the socket path is empty"));
        }
        if path.as_os_str().as_encoded_bytes().starts_with(b"@") {
            // Linux reads such a path as an abstract socket, which has no file for permissions to
            // protect.
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "the socket path `{}` starts with @, which names an abstract socket: use a file path, such as \
                     /run/app/server.sock",
                    path.display()
                ),
            ));
        }
        // The socket is removed when forwarding stops, which may be after the process has changed
        // directory.
        let path = std::path::absolute(path)?;

        remove_stale(&path)?;
        let listener = StdUnixListener::bind(&path).map_err(|error| bind_error(&path, error))?;
        let file = std::fs::symlink_metadata(&path)?;
        let identity = (file.dev(), file.ino());

        if let Some(mode) = mode
            && let Err(error) = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode))
        {
            drop(listener);
            remove_if_ours(&path, identity);
            return Err(io::Error::new(
                error.kind(),
                format!("failed to set the permissions of `{}`: {error}", path.display()),
            ));
        }
        listener.set_nonblocking(true)?;

        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
        let (stop, stopped) = oneshot::channel();
        let socket_path = path.clone();
        let forwarding = std::thread::Builder::new()
            .name("unix-socket".into())
            .spawn(move || runtime.block_on(forward(listener, socket_path, identity, server, stopped)))?;

        Ok(Self {
            path,
            server,
            stop: Some(stop),
            forwarding: Some(forwarding),
        })
    }

    /// The socket's absolute path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The TCP address the socket forwards connections to.
    #[must_use]
    pub fn server(&self) -> SocketAddr {
        self.server
    }
}

impl Drop for UnixSocket {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(forwarding) = self.forwarding.take() {
            let _ = forwarding.join();
        }
    }
}

/// Accept connections until the process is told to stop, remove the socket, then keep the
/// connections in progress going until the `UnixSocket` is dropped.
async fn forward(
    listener: StdUnixListener,
    path: PathBuf,
    identity: (u64, u64),
    server: SocketAddr,
    mut stopped: oneshot::Receiver<()>,
) {
    let listener = match UnixListener::from_std(listener) {
        Ok(listener) => listener,
        Err(error) => {
            eprintln!("unix socket: failed to listen on `{}`: {error}", path.display());
            remove_if_ours(&path, identity);
            return;
        }
    };
    let mut interrupt = signal(SignalKind::interrupt()).ok();
    let mut terminate = signal(SignalKind::terminate()).ok();

    let dropped = loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((client, _)) => {
                    tokio::spawn(connect(client, server));
                }
                // Such as too many open files: wait for some to close.
                Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
            },
            _ = &mut stopped => break true,
            Some(()) = recv(&mut interrupt) => break false,
            Some(()) = recv(&mut terminate) => break false,
        }
    };

    drop(listener);
    remove_if_ours(&path, identity);
    if !dropped {
        let _ = stopped.await;
    }
}

async fn recv(signal: &mut Option<tokio::signal::unix::Signal>) -> Option<()> {
    match signal {
        Some(signal) => signal.recv().await,
        None => std::future::pending().await,
    }
}

/// Copy a connection on the socket to the server and back.
async fn connect(mut client: UnixStream, server: SocketAddr) {
    let mut upstream = match dial(server).await {
        Ok(upstream) => upstream,
        Err(error) => {
            eprintln!("unix socket: failed to reach the server at {server}: {error}");
            return;
        }
    };
    let _ = upstream.set_nodelay(true);
    let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
}

/// Connect to the server, waiting for it to start listening.
async fn dial(server: SocketAddr) -> io::Result<TcpStream> {
    let deadline = tokio::time::Instant::now() + DIAL_TIMEOUT;
    loop {
        match tokio::time::timeout(Duration::from_secs(1), TcpStream::connect(server)).await {
            Ok(Ok(stream)) => return Ok(stream),
            Ok(Err(error)) if tokio::time::Instant::now() >= deadline => return Err(error),
            Err(_) if tokio::time::Instant::now() >= deadline => {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "connecting timed out"));
            }
            _ => tokio::time::sleep(Duration::from_millis(50)).await,
        }
    }
}

/// Remove the socket at `path` if no process listens on it, such as one a crashed server left
/// behind.
fn remove_stale(path: &Path) -> io::Result<()> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if !metadata.file_type().is_socket() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("`{}` already exists and isn't a socket", path.display()),
        ));
    }

    match StdUnixStream::connect(path) {
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            format!("another process is already listening on `{}`", path.display()),
        )),
        // Something else removed it in the meantime.
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => match std::fs::remove_file(path) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        },
        // A process too busy to accept, or a socket this process may not open, isn't known to be
        // stale, so it stays.
        Err(error) => Err(io::Error::new(
            error.kind(),
            format!(
                "failed to check whether a process is listening on `{}`: {error}",
                path.display()
            ),
        )),
    }
}

/// Remove the socket at `path`, unless another process has replaced it with its own.
fn remove_if_ours(path: &Path, identity: (u64, u64)) {
    if let Ok(current) = std::fs::symlink_metadata(path)
        && (current.dev(), current.ino()) == identity
    {
        let _ = std::fs::remove_file(path);
    }
}

/// Explain the usual reasons a socket can't be created at `path`.
fn bind_error(path: &Path, error: io::Error) -> io::Error {
    let length = path.as_os_str().len();
    if length > MAX_PATH && error.kind() == io::ErrorKind::InvalidInput {
        return io::Error::new(
            error.kind(),
            format!(
                "the socket path `{}` is {length} bytes long, but socket paths are limited to {MAX_PATH}",
                path.display()
            ),
        );
    }
    if error.kind() == io::ErrorKind::NotFound {
        let directory = path.parent().unwrap_or(path);
        return io::Error::new(
            error.kind(),
            format!("the directory `{}` doesn't exist", directory.display()),
        );
    }
    error
}
