# Unix domain sockets for Laravel for Rust

Serve a [Laravel for Rust](https://laravel.com/rust) application on a unix domain socket instead of a TCP port, with one line in `main`.

## Why

When a reverse proxy such as nginx or Caddy runs on the same machine as the application, a unix domain socket is a better link between them than a port on `127.0.0.1`:

- **No ports to hand out.** Each application gets a file path, such as `/run/example-app/server.sock`, so several applications on one machine never fight over port numbers.
- **File permissions decide who connects.** Only users the socket's permissions allow can reach the application. Nothing on the network can, even by mistake.
- **Less overhead.** A socket skips the TCP stack.

Laravel for Rust 0.3 serves on TCP only. This crate adds the socket without changing how the framework serves.

## Install

```shell
cargo add laravel-rust-unix-domain-sockets
```

In `src/main.rs`, pass the application to `unix_socket::run` instead of calling `run` on it:

```rust
use std::process::ExitCode;

fn main() -> ExitCode {
    unix_socket::run(app::configure())
}
```

That's all. With `SERVER_SOCKET` unset, `unix_socket::run` does exactly what `app::configure().run()` does, so the same binary serves on TCP in development and on a socket in production.

## Configuration

| Variable | Default | Description |
| --- | --- | --- |
| `SERVER_SOCKET` | unset | The socket's path, such as `/run/example-app/server.sock`. Unset or empty, the application serves on `SERVER_HOST` and `SERVER_PORT` as usual. |
| `SERVER_SOCKET_MODE` | unset | The socket's permissions in octal, such as `660`, `0660` or `0o660`. Unset, the process's umask decides, which usually leaves only the application's own user able to connect. |

Both are read from the process environment and the `.env` file, the process environment first, as the framework reads its own variables.

```dotenv
SERVER_SOCKET=/run/example-app/server.sock
SERVER_SOCKET_MODE=660
```

The socket is used when the command serves the application: no command, or `serve`. `serve --host` and `serve --port` still listen where they're told, and every other command, such as `migrate` or `queue:work`, never touches the socket.

When the server starts, it prints the socket next to the framework's usual line:

```text
Listening on `unix:/run/example-app/server.sock`, which forwards to the server below.
Server running at `http://127.0.0.1:52817`. Press Ctrl+C to stop.
```

## How it works

Laravel for Rust 0.3 listens on TCP only, and what makes its server correct, such as ticks, `SERVER_MAX_CONNECTIONS`, `SERVER_IDLE_TIMEOUT` and the graceful shutdown that gives requests `SERVER_SHUTDOWN_TIMEOUT` to finish, isn't public. Rather than serve the application itself and lose those, the crate:

1. Picks a free port on `127.0.0.1` and points the framework's server at it through `with_config`.
2. Listens on `SERVER_SOCKET` and copies each connection to that port and back, byte for byte, so streaming responses, uploads and keep-alive work as they do over TCP. The copying runs on a thread and a small Tokio runtime of its own, since the framework builds its runtime inside `run`.
3. Trusts `127.0.0.1` as a proxy through `with_middleware`, so the client's address comes from the proxy's `X-Forwarded-For` header (see below).

The socket's life follows the server's:

- **Stale sockets.** A socket left behind by a process that crashed is replaced on start. A socket another process still listens on is left alone, and the application stops with an error, so a second copy can't take over a running one. Neither is a path that isn't a socket: the application refuses to start rather than delete a file.
- **Startup.** The socket listens before the application finishes booting. A connection that arrives in the meantime waits up to 10 seconds for the server.
- **Shutdown.** On `SIGINT` or `SIGTERM`, the socket stops accepting new connections and is removed while the server finishes the requests in progress. When the application exits, the socket is removed too, unless a newer process has already replaced it with its own.

## The proxy

### nginx

```nginx
upstream example_app {
    server unix:/run/example-app/server.sock;
    keepalive 16;
}

server {
    listen 443 ssl;
    server_name example.com;

    location / {
        proxy_pass http://example_app;
        proxy_http_version 1.1;
        proxy_set_header Connection "";
        proxy_set_header Host $host;
        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
        proxy_set_header X-Forwarded-Proto $scheme;
        proxy_set_header X-Forwarded-Host $host;
    }
}
```

nginx keeps idle upstream connections for 60 seconds by default, under the server's `SERVER_IDLE_TIMEOUT` of 75, so it never reuses a connection the server has closed.

### Caddy

```caddyfile
example.com {
	reverse_proxy unix//run/example-app/server.sock
}
```

Caddy sends `X-Forwarded-For`, `X-Forwarded-Proto` and `X-Forwarded-Host` on its own.

## Trusted proxies and X-Forwarded-For

Every request reaches the application from `127.0.0.1`, the address the socket forwards from. Laravel for Rust trusts no proxies by default, so without help, `request.ip()` would be `127.0.0.1` for every visitor and HTTPS requests would look like HTTP.

`unix_socket::run` adds `127.0.0.1` to the trusted proxies. It runs after the application's own `with_middleware` callbacks, so:

- An application that trusts no proxies trusts `127.0.0.1`.
- An application that trusts others, such as `10.0.0.0/8` for a load balancer in front of nginx, keeps them and trusts `127.0.0.1` as well. The client is then the last address in `X-Forwarded-For` that isn't a trusted proxy.
- An application that already trusts `127.0.0.1`, a network that contains it, or `*` is left as it is.

With `X-Forwarded-For` trusted, the framework also believes `X-Forwarded-Proto` and `X-Forwarded-Host`, so `request.is_secure()` and generated URLs follow what the visitor used.

The headers are trusted from whatever connects to the socket, so let only the proxy connect: that's what `SERVER_SOCKET_MODE` and the socket directory's permissions are for. The framework's server also listens on its loopback port, which any process on the machine can reach, as it could reach a server on `SERVER_PORT`. On a machine shared with users you don't trust, keep that in mind.

Nothing changes when `SERVER_SOCKET` is unset: the trusted proxies stay as the application sets them.

## Permissions

A client needs write permission on the socket to connect, and search (`x`) permission on every directory above it. When the proxy runs as another user, such as `www-data` for nginx or `caddy` for Caddy, put both users in one group and let the group connect:

```shell
sudo install -d -o example-app -g www-data -m 750 /run/example-app
```

```dotenv
SERVER_SOCKET=/run/example-app/server.sock
SERVER_SOCKET_MODE=660
```

Under systemd, `RuntimeDirectory=` creates the directory on each start, since `/run` is emptied on boot:

```ini
[Service]
User=example-app
Group=www-data
RuntimeDirectory=example-app
RuntimeDirectoryMode=0750
Environment=SERVER_SOCKET=/run/example-app/server.sock
Environment=SERVER_SOCKET_MODE=660
ExecStart=/srv/example-app/app
```

## A custom main

`unix_socket::run` is a few lines over `UnixSocket`, which a `main` that needs more control can use itself:

```rust
use std::process::ExitCode;

use unix_socket::UnixSocket;

fn main() -> ExitCode {
    // `None` when the command doesn't serve on a socket.
    let socket = match UnixSocket::from_env() {
        Ok(socket) => socket,
        Err(error) => {
            eprintln!("{error}");
            return ExitCode::FAILURE;
        }
    };

    let builder = match &socket {
        Some(socket) => socket.configure(app::configure()),
        None => app::configure(),
    };
    let code = builder.run();
    drop(socket); // removes the socket
    code
}
```

`UnixSocket::from_env` reads the process environment and `.env`. To read another environment, such as one an application passes to `replace_env`, use `UnixSocket::from_args(&args, &env)`. `UnixSocket::forward(path, mode, address)` is the forwarder on its own, for any TCP server.

## Testing

The crate's tests serve on a temporary socket and check that requests reach the server over it, including large bodies; that the socket gets `SERVER_SOCKET_MODE`; that a stale socket is replaced while a live one or a regular file is refused; that the socket is removed when dropped and on `SIGTERM`, but not when another process replaced it; that a real Laravel for Rust application sees the client from `X-Forwarded-For` while keeping the proxies it trusts; and that without `SERVER_SOCKET`, or for any other command, nothing changes.

```shell
cargo test --all-features
```

To check a running application by hand:

```shell
curl --unix-socket /run/example-app/server.sock -H 'X-Forwarded-For: 203.0.113.7' http://localhost/
```

## Platforms

Unix-like systems only: Linux, macOS and the BSDs. The crate builds everywhere, and on other systems `unix_socket::run` is the builder's own `run` until `SERVER_SOCKET` is set, when it stops with an error. `UnixSocket` exists only on Unix-like systems.

- A socket path is limited to 103 bytes, which macOS's long temporary directories can exceed. Prefer a short path such as `/run/example-app/server.sock`.
- Paths starting with `@`, which Linux reads as abstract sockets, are refused: they have no file for permissions to protect.

## Versions

The minor version follows the Laravel for Rust minor it supports: 0.3 is for `laravel-rust` 0.3.

## License

MIT. See [LICENSE](LICENSE).
