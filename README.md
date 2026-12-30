# slskrd

[![CI](https://github.com/Cor6enDa11as/slskrd/actions/workflows/ci.yml/badge.svg)](https://github.com/Cor6enDa11as/slskrd/actions/workflows/ci.yml)
[![license: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

**English** · [Русский](README.ru.md)

**A headless Soulseek daemon in Rust whose HTTP API is a drop-in for slskd's `/api/v0`** — the
download engine behind your automation (Lidarr-style tooling, agents, cron, your own scripts),
not another desktop client. Start it with `docker compose -f examples/compose.yaml up -d --build`
after the two files in [Quickstart](#quickstart-three-commands).

One static musl binary for arm64/x86_64 (MIT, no runtime dependencies, **sub-6 MB** CI-gated,
**4.9 MB RSS idle**), measured against four real clients — soularr, aurral, Tubifarry and
Soulbeet, with runs logged in [docs/compat-matrix.md](docs/compat-matrix.md) — and an
[MCP adapter](mcp/README.md) with **23 tools**, so an agent searches and downloads without
implementing the protocol or polling. A restart, including `SIGKILL`, keeps the queue and
resumes unfinished downloads from the byte offset they reached.

The protocol itself lives in [`soulseek-rs-lib`](https://github.com/michel/soulseek-rs)
(MIT, © Michel de Graaf). `slskrd` is the operational layer on top: download queue, state on
disk, HTTP API, status page, and an optional [MCP adapter](mcp/README.md).

## Quickstart: three commands

The daemon enforces two things itself, not through compose: a non-loopback bind without an API
token is refused (`src/config.rs`), and a non-loopback bind while the web login is still
`admin`/`admin` exits with code 2 (`src/main.rs`, `web_auth.default_password_exposed`). The
container binds `0.0.0.0`, so [`examples/compose.yaml`](examples/compose.yaml) makes both
requirements explicit with `:?` instead of failing silently in the container log.

```bash
# 1. secrets + config: SLSKRD_PASSWORD, SLSKRD_API_TOKEN, SLSKRD_WEB_USERNAME/PASSWORD
cp examples/slskrd.env examples/.env && cp examples/slskrd.docker.toml examples/slskrd.toml  # edit username
# 2. build and run
docker compose -f examples/compose.yaml up -d --build
# 3. one-time web login inside the container (takes effect without a restart)
docker exec -it <container> slskrd reset-password /etc/slskrd/slskrd.toml
```

The third command prints a 32-hex temporary password for `admin`; sign in at
`http://127.0.0.1:5030/` and set your own pair in Settings. It writes
`<state_dir>/web_auth.json` (0600), which wins over `SLSKRD_WEB_*` on the next login — so it is
also the recovery path when the pair is lost or TOTP has to be removed. `<container>` comes from
`docker compose ps`. Secrets belong in `.env`, not in the TOML; both requirements above are
enforced by the daemon, and a container without them either refuses to start or exits with code
2. The API is published on host loopback only; put a reverse proxy in front if it must be
reachable from other machines.

### Outside Docker

```bash
# static binary (amd64; on arm64 use slskrd-aarch64-unknown-linux-musl)
curl -fLO https://github.com/Cor6enDa11as/slskrd/releases/latest/download/slskrd-x86_64-unknown-linux-musl
sudo install -m 0755 slskrd-x86_64-unknown-linux-musl /usr/local/bin/slskrd
sudo ./deploy/install.sh --binary /usr/local/bin/slskrd
sudoedit /etc/slskrd/slskrd.toml /etc/slskrd/env
sudo systemctl start slskrd
```

The unit file is [`deploy/slskrd.service`](deploy/slskrd.service). Minimal config:

```toml
http_bind = "127.0.0.1:5030"
listen_port = 2234
username = "your-soulseek-login"
download_dir = "/var/lib/slskrd/downloads"
state_dir = "/var/lib/slskrd"
share_dirs = ["/srv/music"]
```

Keep the password and API token in `/etc/slskrd/env` (`SLSKRD_PASSWORD`, `SLSKRD_API_TOKEN`)
rather than in the TOML. The status page is at `/`; the default login is `admin`/`admin` —
change it in Settings. Full key reference: [docs/admin-guide.md](docs/admin-guide.md).

## What works, what does not

| Capability | Today |
| --- | --- |
| Search — plain (`POST /api/searches`) and live over SSE (`GET /api/searches/stream`), lossless / free-slot filters, dedup, 4 at once | ✅ |
| Order a file, a batch or a whole folder; peer autopick ranked by lossless, slot, speed, quality and history, with fallback | ✅ |
| Cancel, retry, pause/resume under the same id, priorities `0..=9`, queue reorder | ✅ |
| Peer browsing (full tree, folder contents, one-call album/folder order) and reputation with bans | ✅ |
| slskd-compatible `/api/v0` — **19 paths / 24 operations**, held by the `OpenAPI drift` gate | ✅ drop-in for soularr, aurral, Tubifarry and Soulbeet |
| Event log (`GET /api/v0/events`) and the same events as SSE (`GET /api/events/stream`) | ✅ |
| Crash-safe state: atomic `state.json`, resume from the byte offset after `SIGKILL` | ✅ |
| Webhooks, Prometheus metrics, JSON logs, diagnostics; TOTP with backup codes, API-key roles with CIDR, TLS listener | ✅ |
| MCP adapter for agents ([23 tools](mcp/README.md)) | ✅ |
| `PUT /api/v0/shares` (managed-shares mode) | ❌ out of scope |
| Chat, rooms, private messages | ❌ not planned |
| The rest of slskd's API "just in case" | ❌ subset only, on purpose |
| Web UI beyond the owner's main screens | ❌ frozen: a working owner interface, no new tabs ([ROADMAP](ROADMAP.md)) |

The `v0` count is the surface actually implemented, not the size of slskd's own API; the daemon
as a whole serves 60 paths / 70 operations, all listed in [`docs/api.md`](docs/api.md) and
[`docs/openapi.json`](docs/openapi.json).

## slskd compatibility, measured

Compat with a `v0` API means little until a real client drives it end to end. Three have, and
each run is recorded with status codes and counts in
[docs/compat-matrix.md](docs/compat-matrix.md):

| Client | What was run | Result |
| --- | --- | --- |
| **soularr** (unmodified upstream) + real Lidarr | Full cycle: search → pick → enqueue → download | **10 of 10 files, 468 MB**, all records `completed/succeeded` |
| **aurral** (music server) | Connect, search, responses, enqueue, transfers, clear completed, event log | Every route it calls works — **except `PUT /api/v0/shares`** (managed-shares mode only) |
| **Tubifarry** (Lidarr plugin) | Indexer search from Lidarr | **196 releases** returned and parsed by Lidarr |

A fourth consumer, **Soulbeet**, needs no shim either: it talks to the same `v0` routes through
`SLSKD_URL` and `SLSKD_API_KEY`, and a ready-made stack ships as
[`examples/compose.soulbeet.yaml`](examples/compose.soulbeet.yaml).

No promises beyond that: the Tubifarry *download-client* half is not verified, and the gaps
that remain are listed in the matrix rather than hidden.

## For agents

The [MCP adapter](mcp/README.md) is a thin stdio server over the same HTTP API: **23 tools**
covering search (`slskrd_search`, `slskrd_search_live`), fetch, status, folder download, queue
control and peer reputation. Tool names and semantics are frozen
([ROADMAP](ROADMAP.md)), and `slskrd_wait_for_download` blocks until the transfer finishes —
the agent does not poll. Capabilities and request/response shapes are in
[`docs/agent-guide.md`](docs/agent-guide.md); the API contract itself is in
[`docs/openapi.json`](docs/openapi.json).

## How it is verified

- **411 tests** in the Rust suite, plus `fmt`, `clippy -D warnings` and a release build in
  `Rust checks`; a **coverage floor of 58%** of `src/` in its own CI job.
- **Gates that would otherwise be slogans**: `OpenAPI drift` (routes vs `docs/openapi.json`),
  the `unsafe`-block budget, the 6 MiB binary budget and the crate budget, `MSRV 1.91`,
  `cargo audit`, `MCP adapter checks`.
- **Fuzzing and a nightly soak**: parsers of `state.json`, webhook outbox, `destination`,
  base32 TOTP and the download manifest; queue under load, cancellations, history trimming,
  restart and RSS (`.github/workflows/fuzz.yml`, `soak.yml`).
- **A live production daemon**: one host, about a month of uptime and **144 downloads** behind
  it; RSS 4.9 MB idle and 15.5 MB peak measured on the same 4-core / 3.6 GB box, and a real
  `SIGKILL` resumed downloads from the byte offset.
- **The container path**: `bash scripts/compose-smoke.sh` builds the image and proves the
  documented behaviour instead of just `cargo build` (see below).

## Container smoke test (one command)

```bash
bash scripts/compose-smoke.sh    # needs docker + compose v2; ~5 min on a 4-core runner
```

It proves the container path this README promises, not just that `cargo build` works: the image
builds from the repository `Dockerfile`, runs as the unprivileged `slskrd` user (uid 10001) and
keeps its `/healthz` healthcheck; `slskrd reset-password` works inside the container against the
mounted config and writes a `0600` `web_auth.json` into the state volume; and
`docker compose -f examples/compose.yaml up` with `restart: no` reaches the documented failure
mode without a Soulseek session — exit code 3, `"движок не стартовал"` in the log, `state.json`
already persisted, no restart loop. The run gets its own project name, port and volumes, and a
`trap` removes all of it.

Not covered, honestly: `/api/status`, `/api/metrics`, `/` and the rest of the HTTP API. The
daemon binds HTTP only after a successful Soulseek login (`src/main.rs`), so those need real
credentials and stay with the Rust test suite. The same script runs in CI as the `Compose smoke`
job.

## Wiring it into Soulbeet

Soulbeet talks to slskrd unchanged: `SLSKD_URL=http://slskrd:5030`,
`SLSKD_API_KEY=<api_token>`, and `v0_download_dir` pointing at the same directory Soulbeet
mounts as `DOWNLOAD_PATH`. Ready-made stack: `examples/compose.soulbeet.yaml`.

## Documentation

- [Administrator guide](docs/admin-guide.md) · [по-русски](docs/admin-guide.ru.md)
- [Security](docs/security.md) — three secrets, what is checked, what deliberately is not
- [HTTP API](docs/api.md) — routes, permissions, error codes, curl examples
- [Architecture](docs/architecture.md) — modules, queue, persistence, invariants
- [Agent workflows](docs/agent-guide.md) · [Webhooks](docs/webhooks.md) · [CHANGELOG](CHANGELOG.md)
- [MCP adapter](mcp/README.md) · [Roadmap](ROADMAP.md)

## Limitations (honestly)

- **Unix only** — receiving transfers relies on `openat`/`flock`.
- **`/api/v0` is a subset of slskd**, not the whole API — see the table above; chat and rooms
  are not there and are not planned.
- **The protocol comes from `soulseek-rs-lib`**: locked files, firewalled-child and the
  absence of obfuscation are library limitations; they get fixed upstream, not here.
- **One Soulseek account.** A second login with the same credentials evicts the daemon.
- **Guarantees cover a killed process, not a power cut.** `.part` contents are not hashed by
  the manifest: integrity comes from TCP and the final file check.
- Concurrent searches temporarily raise the peer-thread count well above the idle baseline;
  those threads are reaped after an idle window.

## Development

```bash
cargo fmt --all --check
cargo clippy --all-targets --all-features --locked -- -D warnings
cargo test --all-targets --locked
```

CI: `Rust checks` (fmt, clippy `-D warnings`, tests, release build, binary-size budget,
crate budget), `Coverage` (58% floor), `MSRV 1.91`, `MCP adapter checks`, `OpenAPI drift`,
`cargo audit`, `Compose smoke` (the container path, one command), and the nightly `cargo-fuzz`
and `Soak` workflows.

## License

MIT — see [LICENSE](LICENSE) and [THIRD_PARTY_LICENSES.md](THIRD_PARTY_LICENSES.md). The
[`soulseek-rs-lib`](https://github.com/michel/soulseek-rs) dependency is MIT as well.

Built by Dima ([@Cor6enDa11as](https://github.com/Cor6enDa11as)), with Hermes Agent
([Nous Research](https://nousresearch.com)) as co-developer.
