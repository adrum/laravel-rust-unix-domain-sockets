//! Serve a [Laravel for Rust](https://laravel.com/rust) application on a unix domain socket, for a
//! reverse proxy on the same machine such as nginx or Caddy.
//!
//! Set `SERVER_SOCKET` to the socket's path, and `SERVER_SOCKET_MODE` to its permissions in octal
//! if the proxy runs as another user, then pass the application to [`run`] in `main`:
//!
//! ```no_run
//! use std::process::ExitCode;
//!
//! # mod app { pub fn configure() -> laravel::foundation::ApplicationBuilder { laravel::Application::configure() } }
//! fn main() -> ExitCode {
//!     unix_socket::run(app::configure())
//! }
//! ```
//!
//! When `SERVER_SOCKET` is unset, or the command isn't `serve`, [`run`] does what
//! [`ApplicationBuilder::run`] does, so the application serves on `SERVER_HOST` and `SERVER_PORT`
//! as usual.
//!
//! Laravel for Rust 0.3 serves on TCP only, and the parts of its server that make serving correct,
//! such as ticks, the connection limit and the graceful shutdown, aren't public. So rather than
//! serve the application itself, this crate lets the framework serve on a free port on
//! `127.0.0.1` and forwards each connection on the socket to it. The application sees every
//! request come from `127.0.0.1`, which [`run`] trusts as a proxy, so the client's address comes
//! from the `X-Forwarded-For` header the proxy sends.

use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::process::ExitCode;

use laravel::axum::extract::ConnectInfo;
use laravel::axum::http::Request;
use laravel::config::Env;
use laravel::foundation::ApplicationBuilder;
use laravel::http::MiddlewareConfig;

#[cfg(unix)]
mod forward;

#[cfg(unix)]
pub use forward::UnixSocket;

/// The address the forwarded connections come from.
const LOOPBACK: Ipv4Addr = Ipv4Addr::LOCALHOST;

/// Build the application and run the command on the command line, as [`ApplicationBuilder::run`]
/// does. When the command serves the application and `SERVER_SOCKET` is set, the application
/// serves on that unix domain socket instead of `SERVER_HOST` and `SERVER_PORT`, and trusts the
/// forwarded headers of the proxy that connects to it.
///
/// `run` removes the socket when the server stops. If listening on the socket fails, `run` prints
/// why and returns a failing exit code.
#[must_use = "return the exit code from `main`"]
pub fn run(builder: ApplicationBuilder) -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    #[cfg(unix)]
    match UnixSocket::from_args(&args, &Env::from_process()) {
        Ok(Some(socket)) => {
            println!(
                "Listening on `unix:{}`, which forwards to the server below.",
                socket.path().display()
            );
            let code = socket.configure(builder).run();
            drop(socket);
            code
        }
        Ok(None) => builder.run(),
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
    #[cfg(not(unix))]
    {
        if serving(&args) && Env::from_process().get::<String>("SERVER_SOCKET").is_some() {
            eprintln!("serving on a unix domain socket needs a Unix-like system, such as Linux or macOS");
            return ExitCode::FAILURE;
        }
        builder.run()
    }
}

#[cfg(unix)]
impl UnixSocket {
    /// Start listening on `SERVER_SOCKET` when the process's command line serves the application:
    /// no command, or `serve` without `--host` or `--port`. It reads `SERVER_SOCKET` and
    /// `SERVER_SOCKET_MODE` from the process environment and the `.env` file, and returns `None`
    /// when the application shouldn't serve on a socket.
    ///
    /// Pass the application to [`configure`](Self::configure) before building it, and keep the
    /// `UnixSocket` until the application stops. [`run`] does both.
    ///
    /// # Errors
    ///
    /// Fails when `SERVER_SOCKET_MODE` isn't octal permissions, or when the socket can't listen, as
    /// [`forward`](Self::forward) explains.
    pub fn from_env() -> io::Result<Option<Self>> {
        let args: Vec<String> = std::env::args().skip(1).collect();
        Self::from_args(&args, &Env::from_process())
    }

    /// Start listening on `SERVER_SOCKET` from `env` when `args`, the command line without the
    /// program's name, serve the application, as [`from_env`](Self::from_env) does.
    ///
    /// # Errors
    ///
    /// Fails as [`from_env`](Self::from_env) does.
    pub fn from_args<S: AsRef<str>>(args: &[S], env: &Env) -> io::Result<Option<Self>> {
        let Some(path) = env.get::<String>("SERVER_SOCKET") else {
            return Ok(None);
        };
        if !serving(args) {
            return Ok(None);
        }

        let mode = match env.get::<String>("SERVER_SOCKET_MODE") {
            Some(value) => Some(parse_mode(&value).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("`SERVER_SOCKET_MODE` is set to `{value}`, which isn't octal permissions, such as `660`"),
                )
            })?),
            None => None,
        };

        Self::forward(path, mode, free_port()?).map(Some)
    }

    /// Point the application's server at the address the socket forwards to, and trust the
    /// forwarded headers of the proxy that connects to the socket.
    ///
    /// The changes run after the application's own [`with_config`](ApplicationBuilder::with_config)
    /// and [`with_middleware`](ApplicationBuilder::with_middleware) callbacks, so an application
    /// that trusts its own proxies keeps them, with `127.0.0.1` added.
    pub fn configure(&self, builder: ApplicationBuilder) -> ApplicationBuilder {
        let server = self.server();
        builder
            .with_config(move |config, _| {
                config.server.host = server.ip().to_string();
                config.server.port = server.port();
            })
            .with_middleware(|middleware, config| trust_loopback(middleware, config.app.laravel_cloud))
    }
}

/// Add `127.0.0.1` to the trusted proxies, unless they already trust it.
///
/// The framework doesn't export the type of the trusted proxies, only the field that holds them
/// and a way to replace them. So this asks the proxies whether they trust `127.0.0.1`, and when
/// they don't, replaces them with the networks they hold and `127.0.0.1`.
fn trust_loopback(middleware: &mut MiddlewareConfig, laravel_cloud: bool) {
    if trusts_loopback(middleware, laravel_cloud) {
        return;
    }

    let current = format!("{:?}", middleware.proxies);
    let mut proxies: Vec<String> = match current.as_str() {
        "Unset" => Vec::new(),
        other => match other
            .strip_prefix("Networks([")
            .and_then(|list| list.strip_suffix("])"))
        {
            Some(list) => list
                .split(',')
                .map(str::trim)
                .filter(|proxy| !proxy.is_empty())
                .map(str::to_owned)
                .collect(),
            None => {
                eprintln!(
                    "unix socket: can't add 127.0.0.1 to the trusted proxies {current}: trust it yourself with \
                     `middleware.trust_proxies`"
                );
                return;
            }
        },
    };
    proxies.push(LOOPBACK.to_string());

    if let Err(error) = middleware.try_trust_proxies(&proxies) {
        eprintln!("unix socket: can't add 127.0.0.1 to the trusted proxies: {error}");
    }
}

/// Whether the trusted proxies believe a forwarded header from `127.0.0.1`. The proxies remove
/// the forwarded headers of every peer they don't trust.
fn trusts_loopback(middleware: &MiddlewareConfig, laravel_cloud: bool) -> bool {
    let mut request = Request::new(());
    request
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from((LOOPBACK, 0))));
    request.headers_mut().insert(
        "x-forwarded-for",
        laravel::axum::http::HeaderValue::from_static("203.0.113.7"),
    );
    middleware
        .proxies
        .clone()
        .on_laravel_cloud(laravel_cloud)
        .apply(&mut request);
    request.headers().contains_key("x-forwarded-for")
}

/// Whether `args` run the `serve` command on the configured address: no command, or `serve`,
/// without `--host` or `--port`. A command line that asks for help doesn't serve.
fn serving<S: AsRef<str>>(args: &[S]) -> bool {
    let mut command = false;
    for arg in args {
        let arg = arg.as_ref();
        if !arg.starts_with('-') {
            if command {
                continue;
            }
            if arg != "serve" {
                return false;
            }
            command = true;
            continue;
        }

        let name = arg.trim_start_matches('-');
        let name = name.split_once('=').map_or(name, |(name, _)| name);
        if matches!(name, "host" | "port" | "h" | "help") {
            return false;
        }
    }
    true
}

/// Read permissions in octal, such as `660`, `0660` or `0o660`.
fn parse_mode(value: &str) -> Option<u32> {
    let value = value.trim();
    let digits = value.strip_prefix("0o").unwrap_or(value);
    match u32::from_str_radix(digits, 8) {
        Ok(mode) if (1..=0o777).contains(&mode) => Some(mode),
        _ => None,
    }
}

/// A free address on `127.0.0.1` for the server.
fn free_port() -> io::Result<SocketAddr> {
    std::net::TcpListener::bind((LOOPBACK, 0))?.local_addr()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serving_is_no_command_or_serve_on_the_configured_address() {
        let cases: &[(&[&str], bool)] = &[
            (&[], true),
            (&["serve"], true),
            (&["-v"], true),
            (&["serve", "-vv"], true),
            (&["--quiet", "serve"], true),
            (&["serve", "--port", "9000"], false),
            (&["serve", "--port=9000"], false),
            (&["serve", "--host", "0.0.0.0"], false),
            (&["serve", "-h"], false),
            (&["serve", "--help"], false),
            (&["help", "serve"], false),
            (&["migrate"], false),
            (&["queue:work"], false),
        ];
        for (args, want) in cases {
            assert_eq!(serving(args), *want, "serving({args:?})");
        }
    }

    #[test]
    fn modes_are_octal_permissions() {
        assert_eq!(parse_mode("660"), Some(0o660));
        assert_eq!(parse_mode("0660"), Some(0o660));
        assert_eq!(parse_mode("0o600"), Some(0o600));
        assert_eq!(parse_mode(" 777 "), Some(0o777));
        for value in ["", "0", "1000", "rw", "9", "-660"] {
            assert_eq!(parse_mode(value), None, "parse_mode({value:?})");
        }
    }
}
