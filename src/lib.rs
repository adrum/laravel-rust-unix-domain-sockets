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

use std::net::Ipv4Addr;
use std::process::ExitCode;

use laravel::config::Env;
use laravel::foundation::ApplicationBuilder;

#[cfg(unix)]
mod application;
#[cfg(unix)]
mod forward;

#[cfg(unix)]
pub use forward::UnixSocket;

/// The address the forwarded connections come from.
#[cfg(unix)]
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
}
