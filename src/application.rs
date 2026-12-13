//! Reading the socket's settings, and pointing the application at it.

use std::io;
use std::net::SocketAddr;

use laravel::axum::extract::ConnectInfo;
use laravel::axum::http::{HeaderValue, Request};
use laravel::config::Env;
use laravel::foundation::ApplicationBuilder;
use laravel::http::MiddlewareConfig;

use crate::{LOOPBACK, UnixSocket, serving};

impl UnixSocket {
    /// Start listening on `SERVER_SOCKET` when the process's command line serves the application:
    /// no command, or `serve` without `--host` or `--port`. It reads `SERVER_SOCKET` and
    /// `SERVER_SOCKET_MODE` from the process environment and the `.env` file, and returns `None`
    /// when the application shouldn't serve on a socket.
    ///
    /// Pass the application to [`configure`](Self::configure) before building it, and keep the
    /// `UnixSocket` until the application stops. [`run`](crate::run) does both.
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
    request
        .headers_mut()
        .insert("x-forwarded-for", HeaderValue::from_static("203.0.113.7"));
    middleware
        .proxies
        .clone()
        .on_laravel_cloud(laravel_cloud)
        .apply(&mut request);
    request.headers().contains_key("x-forwarded-for")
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
