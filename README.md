# slskrd

[![CI](https://github.com/Cor6enDa11as/slskrd/actions/workflows/ci.yml/badge.svg)](https://github.com/Cor6enDa11as/slskrd/actions/workflows/ci.yml)
[![license: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

**English** · [Русский](README.ru.md)

**A headless Soulseek daemon in Rust that speaks the slskd HTTP API** — the download engine
behind your automation (Lidarr-style tooling, agents, cron jobs, your own scripts), not
another desktop client. One static binary for arm64 and x86_64, MIT-licensed, no runtime
dependencies; a restart — including a `SIGKILL` — does not lose the queue or re-download
finished bytes.

The protocol itself lives in [`soulseek-rs-lib`](https://github.com/michel/soulseek-rs)
(MIT, © Michel de Graaf). `slskrd` is the operational layer on top: download queue, state on
disk, HTTP API, status page, and an optional [MCP adapter](mcp/README.md).

Measured on a production daemon (v0.12.8, aarch64, 4 cores / 3.6 GB): **4.9 MB RSS idle,
15.5 MB peak under a wide search, 9–11 threads idle**. The static musl binary is **under
6 MB** (enforced as a CI gate), built from **130 crates** in `Cargo.lock` — no .NET, no Node.
Unix only.

## What works today

- **Search.** Plain (`POST /api/searches`) and live over SSE (`GET /api/searches/stream`)
  with lossless / free-slot filters and deduplication; up to 4 searches at once.
- **One call instead of two.** `POST /api/fetch` finds *and* starts a download, returning
  either the local path or an id to poll.
- **Peer autopick.** Ranking by lossless, free slot, speed, quality and peer history, with
  automatic fallback to the next candidate when a peer fails.
- **Queue.** Priorities `0..=9`, reordering within a priority, pause that keeps the `.part`
  file, resume under the same id, retry from a different peer.
- **Peer reputation and bans.** Attempts, successes, failures, corrupt files and speed
  persist across restarts; banned peers drop out of autopick and search.
- **Peer browsing.** Full directory tree, folder contents, and one-call album/folder
  ordering; a silent peer yields a retryable `503` instead of hanging forever.
- **Surviving a restart.** `state.json` is written atomically (tmp + fsync + rename + fsync
  of the directory); unfinished downloads return to the queue via a peer/path/size manifest
  rather than by file name, and downloads continue **from the byte offset** they reached.
  Verified against a real `SIGKILL`.
- **slskd-compatible `/api/v0` — 19 paths / 24 operations** (the daemon as a whole serves
  60 paths / 70 operations), held in place by an `OpenAPI drift` CI gate. The count is the
  surface actually implemented, not the size of slskd's own API. Asynchronous searches and responses, idempotent batches,
  transfers, queue position, presence, event log.
- **Event log and live stream.** `GET /api/v0/events` serves a paged log (`offset`/`limit`,
  `X-Total-Count`); `GET /api/events/stream` pushes the same events as SSE.
- **MCP adapter** ([23 tools](mcp/README.md)) for agents: search, fetch, folder download,
  queue control, peer reputation — including `slskrd_wait_for_download`, which blocks until
  the transfer finishes instead of making the agent poll.
- **Operations.** TOTP login with backup codes, API keys with roles and CIDR allow-lists,
  TLS listener, webhooks on download outcome, Prometheus metrics, JSON logs, diagnostics.

## Quick start

```bash
# prebuilt image (amd64/arm64, healthcheck)
docker pull ghcr.io/cor6enda11as/slskrd:latest

# or the static binary
curl -fLO https://github.com/Cor6enDa11as/slskrd/releases/latest/download/slskrd-x86_64-unknown-linux-musl
sudo install -m 0755 slskrd-x86_64-unknown-linux-musl /usr/local/bin/slskrd
sudo ./deploy/install.sh --binary /usr/local/bin/slskrd
sudoedit /etc/slskrd/slskrd.toml /etc/slskrd/env
sudo systemctl start slskrd
```

On arm64 swap the asset name for `slskrd-aarch64-unknown-linux-musl`. A compose stack is in
[`examples/compose.yaml`](examples/compose.yaml); the unit file is
[`deploy/slskrd.service`](deploy/slskrd.service).

Minimal config:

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

## slskd compatibility, measured

Compat with a `v0` API means little until a real client drives it end to end. Three do, and
each run is recorded with status codes and counts in
[docs/compat-matrix.md](docs/compat-matrix.md):


| Client | What was run | Result |
| --- | --- | --- |
| **soularr** (unmodified upstream) + real Lidarr | Full cycle: search → pick → enqueue → download | **10 of 10 files, 468 MB**, all records `completed/succeeded` |
| **aurral** (music server) | Connect, search, responses, enqueue, transfers, clear completed, event log | Every route it calls works — **except `PUT /api/v0/shares`** (managed-shares mode only) |
| **Tubifarry** (Lidarr plugin) | Indexer search from Lidarr | **196 releases** returned and parsed by Lidarr |
No promises beyond that: the Tubifarry *download-client* half is not verified, and the gaps
that remain are listed in the matrix rather than hidden.

## Container smoke test (one command)

```bash
bash scripts/compose-smoke.sh    # needs docker + compose v2; ~5 min on a 4-core runner
```

It proves the container path this README promises, not just that `cargo build`
works: the image builds from the repository `Dockerfile`, runs as the
unprivileged `slskrd` user (uid 10001) and keeps its `/healthz` healthcheck;
`slskrd reset-password` works inside the container against the mounted config
and writes a `0600` `web_auth.json` into the state volume; and
`docker compose -f examples/compose.yaml up` with `restart: no` reaches the
documented failure mode without a Soulseek session — exit code 3, `"движок не стартовал"` in the log, `state.json` already persisted, no restart loop. The run
gets its own project name, port and volumes, and a `trap` removes all of it.

Not covered, honestly: `/api/status`, `/api/metrics`, `/` and the rest of the
HTTP API. The daemon binds HTTP only after a successful Soulseek login
(`src/main.rs`), so those need real credentials and stay with the Rust test
suite. The same script runs in CI as the `Compose smoke` job.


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
- **`/api/v0` is a subset of slskd**, not the whole API. Chat, rooms and the full route set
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
crate budget), `MSRV 1.91`, `MCP adapter checks`, `OpenAPI drift`, `cargo audit`,
`Compose smoke` (the container path, one command).

## License

MIT — see [LICENSE](LICENSE) and [THIRD_PARTY_LICENSES.md](THIRD_PARTY_LICENSES.md). The
[`soulseek-rs-lib`](https://github.com/michel/soulseek-rs) dependency is MIT as well.

Built by Dima ([@Cor6enDa11as](https://github.com/Cor6enDa11as)), with Hermes Agent
([Nous Research](https://nousresearch.com)) as co-developer.
