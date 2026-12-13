//! Serve a [Laravel for Rust](https://laravel.com/rust) application on a unix domain socket, for a
//! reverse proxy on the same machine such as nginx or Caddy.

#[cfg(unix)]
mod forward;

#[cfg(unix)]
pub use forward::UnixSocket;
