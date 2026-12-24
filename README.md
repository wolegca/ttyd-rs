# ttyd-rs

A Rust rewrite of [ttyd](https://github.com/tsl0922/ttyd) — Share your terminal over the web using WebSocket.

**Status**: Production-ready
**Platform**: Linux only

![ttyd-rs screenshot](docs/img/screenshot.png)

## Features

- **Web Terminal**: Full xterm.js terminal in the browser via WebSocket
- **Security**: Basic/Token auth, rate limiting, input validation, audit logging
- **File Transfer**: HTTP upload/download with streaming, size limits, overwrite protection
- **Session Management**: Isolated / shared modes, auto-cleanup, REST API
- **Configuration**: TOML config file + CLI arguments with validation

## Quick Start

```bash
# Build and run
cargo build --release

# Auth with a password on the command line (plaintext, logged with a warning)
./target/release/ttyd-rs --auth --username admin --password secret

# Recommended: store an Argon2id hash instead of the plaintext password
printf 'secret\n' | ./target/release/ttyd-rs --hash-password
# → $argon2id$v=19$m=19456,t=2,p=1$... — put this in config.toml (or --password)

# Or use a config file
ttyd-rs --config config.toml
```

Then open `http://localhost:7681` in your browser.

## Installation

### Debian / Ubuntu package

Release builds also provide a Debian package. Install it with `dpkg -i` (or
`apt install ./ttyd-rs_*.deb`):

```bash
sudo apt install ./ttyd-rs_*.deb
```

The package installs `/usr/bin/ttyd-rs`, a safe localhost-only configuration
at `/etc/ttyd-rs/config.toml`, and the `ttyd-rs.service` systemd unit. A
dedicated `ttyd-rs` system user and state directory are created, and the unit
is enabled during installation. Review the configuration, add authentication
before changing `bind` to a non-loopback address, then start or restart it:

```bash
sudoedit /etc/ttyd-rs/config.toml
sudo systemctl restart ttyd-rs
systemctl status ttyd-rs
```

The configuration is a dpkg conffile (`root:ttyd-rs`, mode 0640), so local
edits are preserved across upgrades. An annotated reference is installed at
`/usr/share/doc/ttyd-rs/config.example.toml`. Generate an Argon2id password
hash with `printf 'secret\n' | ttyd-rs --hash-password`, add it to `[auth]`
in `/etc/ttyd-rs/config.toml`, then `sudo systemctl restart ttyd-rs`.

Audit logging can be enabled in the same file:

```toml
[audit]
enabled = true
log_file = "/var/log/ttyd-rs/audit.log"
```

The unit grants write access to `/var/log/ttyd-rs`, and `--check-config`
(run as `ExecStartPre` before every start) verifies the audit file is
writable. The audit log is not rotated automatically — use logrotate with
`copytruncate` if it is enabled long-term.

### From source

Requires Linux and a Rust toolchain (edition 2024; see `rust-version` in
`Cargo.toml`):

```bash
cargo build --release
sudo install -m 0755 target/release/ttyd-rs /usr/local/bin/ttyd-rs
ttyd-rs --help
```

For a systemd-managed install without the package, adapt
[packaging/ttyd-rs.service](packaging/ttyd-rs.service): create the `ttyd-rs`
system user and `/var/lib/ttyd-rs` state directory, keep the
`ExecStartPre=... --check-config` line so bad config edits fail before the
service starts, and keep `LogsDirectory=ttyd-rs` if you enable file audit
logging at `/var/log/ttyd-rs/audit.log`.

### Reverse proxy (nginx)

TLS is not built in; terminate HTTPS in nginx (or Caddy) and keep ttyd-rs
bound to localhost. An annotated example is shipped with the package at
`/usr/share/doc/ttyd-rs/nginx.example.conf` (repository:
[nginx.example.conf](nginx.example.conf)). Copy it to
`/etc/nginx/sites-available/`, edit the domain and certificate paths, then
symlink it into `sites-enabled` and run `nginx -t`.

Key points:

- Set `trust_proxy = true` in `config.toml`; otherwise `X-Real-IP` is ignored
  and rate limiting / audit logs only see `127.0.0.1`. Only enable it when
  nginx is the only path to the service (`bind = "127.0.0.1:7681"`).
- Match nginx's `client_max_body_size` to `file_transfer.max_upload_size`
  (default 100 MB; nginx's default 1 MB would reject larger uploads with 413).
- Forward WebSocket upgrades (`proxy_http_version 1.1`, `Upgrade`,
  `Connection $connection_upgrade`) and keep `proxy_read_timeout` /
  `proxy_send_timeout` well above the 90 s WebSocket heartbeat timeout.
- `X-Real-IP` must come from an unforgeable value: the example uses
  `$remote_addr`. If Cloudflare sits in front of nginx, do not trust an
  inbound `CF-Connecting-IP` from arbitrary peers — use `set_real_ip_from`
  for Cloudflare's ranges and `real_ip_header CF-Connecting-IP`, and ideally
  restrict the origin to Cloudflare as well.
- The example's certificate paths are placeholders: `nginx -t` fails until
  you point them at real files.

### Basic Usage

```bash
# Defaults: localhost:7681, bash shell, no auth (file transfer must be disabled)
ttyd-rs

# Custom port and shell
ttyd-rs -p 8080 -s /bin/zsh

# Shared session mode
ttyd-rs --session-mode shared-ro

# Full options
ttyd-rs --help
```

## Configuration

See [config.example.toml](config.example.toml) for a complete annotated example.

```toml
# Minimal config
bind = "127.0.0.1:7681"
command = ["bash", "-l"]

[auth]
method = "basic"
username = "admin"
# Argon2id hash (recommended) — see Quick Start above for how to generate one
password = "$argon2id$v=19$m=19456,t=2,p=1$<salt>$<hash>"
# Plaintext also works, but logs a startup warning:
# password = "changeme"
#
# Note: any value starting with `$argon2id$` is treated as a pre-hashed
# credential (validated at startup), so a literal plaintext password that
# happens to begin with that prefix is not supported.

[file_transfer]
enabled = true
```

Config files are *partial*: any omitted top-level table (`[auth]`, `[session]`,
`[validation]`, `[rate_limit]`, `[audit]`, ...) and any omitted field inside them
falls back to the built-in default (same defaults the CLI uses). So a file with
just `bind` and `command` works. Unknown top-level fields and sections, however,
are rejected at startup — a typo like `[file_tranfer]` fails loudly instead of
being silently ignored. Caveat: strictness currently applies only to the
top level, so an unrecognized key *nested inside* a table (for example
`reconect_windwo` under `[session]`) is still silently ignored.
Note that file transfer is enabled by default,
so a config with no `[auth]` will refuse to start unless you disable
`[file_transfer]` — add auth or set `[file_transfer] enabled = false`.
An unauthenticated terminal is also refused on non-loopback addresses unless
you explicitly set `allow_unauthenticated = true` for a trusted reverse proxy
that enforces authentication.

CLI arguments override config file values. Run `ttyd-rs --help` for all options.
Notable behaviors:

- Without `--config`, the binary also looks for a `config.toml` next to itself,
  and falls back to built-in defaults when neither is present.
- `--auth` replaces the whole `[auth]` table (as basic auth using
  `--username`/`--password`); those two flags require `--auth` on their own.
- `--bind` accepts a bare IP (`127.0.0.1`, `::1`) or an explicit `ip:port`
  socket address; combined with `--port`, the explicit socket address wins.
- `--shell` honors shell-style quoting/escaping, e.g. `-s 'bash -c "echo hi"'`.
- `--session-mode` accepts both spellings: `shared-ro`/`shared-rw` and
  `shared_readonly`/`shared_readwrite`.
- `--no-file-transfer` turns off the upload/download/list endpoints, which is
  the quickest way to satisfy the unauthenticated-file-transfer safety check.
- `--audit-file` requires `--audit`; using it alone is an error.
- `--trust-proxy` and `--allow-unauthenticated` accept explicit values
  (`--flag=true|false`), so the CLI can override the config file in either
  direction; the bare flag means `true`.
- `--log-level` accepts bare level names (`trace`, `debug`, `info`, `warn`,
  `error`, `off`, case-insensitive) or EnvFilter directives (e.g.
  `ttyd_rs=debug`); invalid values are rejected at startup. The effective
  filter resolves as `--log-level` → `RUST_LOG` → config `log_level`.

Validate a configuration without starting the server (like `nginx -t`):

```bash
ttyd-rs -t --config /etc/ttyd-rs/config.toml   # exit 0 = valid
```

## Security

- **Always enable authentication** in production
- **Public binds require authentication by default**; only use
  `allow_unauthenticated = true` when a trusted reverse proxy is the enforced
  authentication boundary
- **Store the password as an Argon2id hash** — see [Quick Start](#quick-start) for generation; plaintext triggers a startup warning
- **Use a reverse proxy** (nginx/Caddy) for HTTPS — TLS is not built-in; see
  [Reverse proxy (nginx)](#reverse-proxy-nginx)
- **Bind to localhost** and use SSH tunneling, or configure firewall rules
- **Keep the config file private** — it may hold auth secrets; the packaged
  file is `root:ttyd-rs` mode 0640 (a token is stored in plaintext, a basic
  password as an Argon2id hash)
- **Enable audit logging** and monitor for suspicious activity
- **Set appropriate timeouts** — default session timeout is 1 hour

Full deployment checklist: [docs/PROJECT_STATUS.md → Deployment Recommendations](docs/PROJECT_STATUS.md#deployment-recommendations).

## Comparison with Original ttyd

| Feature | ttyd (C) | ttyd-rs (Rust) |
|---------|----------|----------------|
| Memory Safety | ⚠️ Manual | ✅ Guaranteed |
| Async I/O | libev | tokio |
| Security | Basic | Enhanced (auth, rate limiting, audit) |
| Session Management | Single | Multi-mode (isolated/shared) |
| API | Limited | Full REST API |
| Configuration | CLI only | CLI + TOML |
| File Transfer | ❌ | ✅ HTTP upload/download + WS file listing |
| Platform | Cross-platform | Unix-only (intentional) |

## Documentation

| Document | Description |
|----------|-------------|
| [CLAUDE.md](CLAUDE.md) | Developer guide: build commands, architecture, code style, project structure |
| [docs/PROJECT_STATUS.md](docs/PROJECT_STATUS.md) | Technical reference: features, API, security, known issues, production readiness |
| [docs/ROADMAP.md](docs/ROADMAP.md) | Roadmap: milestones, future plans, performance targets |
| [docs/PROTOCOL.md](docs/PROTOCOL.md) | WebSocket protocol specification |
| [config.example.toml](config.example.toml) | Annotated configuration example |
| [nginx.example.conf](nginx.example.conf) | Annotated nginx reverse proxy example |

## License

GNU AFFERO GENERAL PUBLIC LICENSE

## Contributing

1. Check existing issues or create one
2. Fork the repository
3. Create a feature branch
4. Ensure `cargo test` passes and `cargo clippy -- -D warnings` is clean
5. Submit a pull request

## Acknowledgments

- Original [ttyd](https://github.com/tsl0922/ttyd) by tsl0922
- [xterm.js](https://github.com/xtermjs/xterm.js) terminal emulator
- The Rust community for excellent async ecosystem

---

**Built with ❤️ in Rust**
