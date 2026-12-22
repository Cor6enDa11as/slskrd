# slskrd

[![CI](https://github.com/Cor6enDa11as/slskrd/actions/workflows/ci.yml/badge.svg)](https://github.com/Cor6enDa11as/slskrd/actions/workflows/ci.yml)
[![license: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

**English** · [Русский](README.ru.md)

A compact, session-resilient **Soulseek daemon with an HTTP API**, written in Rust on top
of [`soulseek-rs-lib`](https://github.com/michel/soulseek-rs) (MIT, © Michel de Graaf).

The Soulseek protocol lives in the library. `slskrd` adds the operational layer around
it: configuration, persistent download state, a priority queue with peer auto-picking,
peer reputation and bans, an HTTP/SSE API, a built-in status page, and an optional
[MCP adapter](mcp/README.md) for agent workflows.

> **Status: Beta.** It runs in a personal production setup and has automated Rust and
> MCP checks in CI, but the API is intentionally small and may change before 1.0.
> **Unix only** — transfer admission relies on POSIX primitives (`openat`, `flock`).

![slskrd dashboard](docs/screenshots/downloads.png)

![slskrd live search](docs/screenshots/search.png)

![slskrd peer reputation](docs/screenshots/peers.png)

## What it can do

- **Search the network.** Blocking JSON search (`POST /api/searches`) and live SSE
  search (`GET /api/searches/stream`) with filters for lossless, free slots and
  deduplication. Up to **4** live searches run at once; a fifth gets
  `429 too_many_live_searches`.
- **Download with auto-picking.** A request without a peer searches the network, prefers
  lossless candidates, ranks by free slot, speed, quality and peer history, and moves on
  to the next candidate when a peer fails. A known peer/path download is also a single
  call.
- **One-call fetch.** `POST /api/fetch` searches and starts a download in one request,
  returning the final file or a download id to poll.
- **Queue control.** Priorities `0..=9` (higher starts earlier), full reorder inside a
  priority, pause/resume without losing `.part` files, retry a failed download from
  another peer, and configurable priority.
- **Peer reputation and bans.** Attempts, successes, failures, corrupt files, last error
  and average speed are kept across restarts. Banned peers are skipped by auto-pick and
  hidden from search.
- **Browse peer libraries.** Full directory tree, files in one folder, and queueing a
  whole folder/album in one call. Silent peers degrade to a retryable `503` instead of
  hanging forever.
- **slskd-compatible API.** `/api/v0` covers the subset used by Soulbeet and similar
  slskd 0.26 clients.
- **Crash-aware persistence.** A versioned `state.json` snapshot with atomic replace +
  fsync, migration from legacy files, degradation reporting, and resumable `.part` files
  identified by a peer/path/size manifest.
- **Operations built in.** TOML config, environment-based secrets, a dark/light status
  page at `/`, Prometheus metrics at `/api/metrics`, upload listing/cancel, and HTTP
  webhooks on terminal download states.

## Why another Soulseek daemon?

Self-hosted Soulseek clients already exist (`slskd`, `slskr`). Three practical problems
drove this one:

- **Dead sessions were silent.** The daemon kept answering `/api/status` while searches
  returned zero results. `slskrd` supervises the session, reconnects, and exits for
  systemd to restart if the server refuses re-login.
- **Peer actor threads accumulated.** The library keeps a thread per peer that answered a
  search until its idle window expires; hundreds of peers per search can exhaust thread
  limits. `slskrd` tracks peers and re-requests them lazily so stale actors retire. See
  [Resource usage](#resource-usage-measured) for measurements, including the temporary
  spike during live searches.
- **Auto-picking was missing.** `POST /api/downloads` without `user` searches, prefers
  lossless files, ranks candidates and retries another peer when a transfer fails.

## Quick start

### Docker / Compose

A published multi-arch image (`amd64`/`arm64`) is available on GHCR, with a built-in
`HEALTHCHECK` against `/healthz`:

```bash
docker pull ghcr.io/cor6enda11as/slskrd:latest
```

Or build locally from the `Dockerfile`:

```bash
cd examples
cp slskrd.env .env                  # set SLSKRD_PASSWORD, SLSKRD_API_TOKEN
cp slskrd.docker.toml slskrd.toml   # set username, share_dirs, paths
docker compose up -d --build
```

The image runs as an unprivileged `slskrd` user (uid 10001). Mount
`/srv/slskrd/downloads`, `/var/lib/slskrd` and your music folder. Inside the
container the API binds `0.0.0.0:5030`; publish the port on host loopback only and
keep `SLSKRD_API_TOKEN` set. A ready-made stack with Soulbeet and Navidrome is in
`examples/compose.soulbeet.yaml` (see [Running with Soulbeet](#running-with-soulbeet)).

```bash
docker build -t slskrd:local .
docker run --rm --env-file examples/slskrd.env \
  -p 127.0.0.1:5030:5030 \
  -v "$PWD/examples/slskrd.docker.toml:/etc/slskrd/slskrd.toml:ro" \
  -v slskrd-state:/var/lib/slskrd \
  -v slskrd-downloads:/srv/slskrd/downloads \
  slskrd:local
```

### Pre-built binary

[Releases](https://github.com/Cor6enDa11as/slskrd/releases) publish static `musl`
binaries for `x86_64` and `aarch64`, plus `SHA256SUMS`:

```bash
curl -fLO https://github.com/Cor6enDa11as/slskrd/releases/latest/download/slskrd-x86_64-unknown-linux-musl
curl -fLO https://github.com/Cor6enDa11as/slskrd/releases/latest/download/SHA256SUMS
sha256sum -c SHA256SUMS --ignore-missing
sudo install -m 0755 slskrd-x86_64-unknown-linux-musl /usr/local/bin/slskrd
sudo ./deploy/install.sh --binary /usr/local/bin/slskrd   # unit + config templates
```

### systemd service

```bash
cargo build --release --locked
sudo ./deploy/install.sh
sudoedit /etc/slskrd/slskrd.toml /etc/slskrd/env   # username, paths, password, token
sudo systemctl start slskrd
```

`deploy/install.sh` installs the binary to `/usr/local/bin/slskrd`, installs the
`deploy/slskrd.service` unit, creates `/etc/slskrd/slskrd.toml` and `/etc/slskrd/env`
(mode `0600`) from `examples/` if missing, and enables the unit. It does not start the
service while the config still has placeholder values. Pass `--binary /path/to/slskrd`
to use an existing binary.

The shipped unit applies guard rails (`MemoryMax=256M`, `TasksMax=256`,
`LimitNOFILE=8192`) and restarts on failure. The password and API token are read from
`/etc/slskrd/env`, not stored in the unit file.

### Build from source

```bash
cargo build --release --locked          # binary: target/release/slskrd
SLSKRD_PASSWORD='...' ./target/release/slskrd /etc/slskrd/slskrd.toml
```

## Configuration

Use absolute paths. A minimal config:

```toml
# /etc/slskrd/slskrd.toml
http_bind = "127.0.0.1:5030"
listen_port = 2234
username = "your-soulseek-login"
download_dir = "/var/lib/slskrd/downloads"
state_dir = "/var/lib/slskrd"
share_dirs = ["/srv/music"]
max_active_downloads = 3
```

Secrets can come from the environment (`SLSKRD_USERNAME`, `SLSKRD_PASSWORD`,
`SLSKRD_API_TOKEN`) or the config file; environment values are used when the matching
field is empty. Prefer the environment for the password and API token.

Logging uses `tracing` to stderr/journald; `RUST_LOG` sets the filter (default `info`).
Set `SLSKRD_LOG_FORMAT=json` for newline-delimited JSON events for development,
including `event`, `download_id`, `peer`, `reason_code` and `error` fields.

| Key | Default | Notes |
|-----|---------|-------|
| `http_bind` | `127.0.0.1:5030` | API listen address. Default is loopback-only. |
| `server_address` | `server.slsknet.org:2416` | Soulseek server as `host:port`. |
| `listen_port` | `2234` | Local peer listening port. |
| `username` | — | Soulseek login; or `SLSKRD_USERNAME`. |
| `password` | — | Soulseek password; or `SLSKRD_PASSWORD`. Prefer the environment. |
| `download_dir` | `/var/lib/slskrd/downloads` | Finished files and in-progress `.part` files. |
| `state_dir` | `/var/lib/slskrd` | Directory containing `state.json`. |
| `share_dirs` | `[]` | Folders shared with the network. |
| `api_token` | — | Bearer / `X-Api-Key` token; or `SLSKRD_API_TOKEN`. **Required** when `http_bind` is not loopback. |
| `max_active_downloads` | `3` | Number of transfers that may run at once. |
| `transfer_timeout_seconds` | `300` | Progress/transfer budget before a transfer is stopped. |
| `remote_queue_timeout_seconds` | `1800` | Separate wait budget while queued at a peer; `0` disables it. |
| `search_timeout_seconds` | `15` | Default search window. |
| `browse_timeout_seconds` | `90` | Wait for a peer's browse/listing response. |
| `v0_download_dir` | `download_dir` | Staging root for `/api/v0` batches: `<root>/<destination>/<basename>`. Point it at the client's `DOWNLOAD_PATH`. |
| `webhook_urls` | `[]` | HTTP endpoints that receive a JSON POST on terminal download outcomes. `http://` only. |

## Usage examples

All examples assume `http_bind = "127.0.0.1:5030"`. If `api_token` is set, add
`-H "Authorization: Bearer $SLSKRD_API_TOKEN"` (or `-H "X-Api-Key: $SLSKRD_API_TOKEN"`).

```bash
# Blocking search
curl -s -X POST localhost:5030/api/searches \
  -H 'Content-Type: application/json' \
  -d '{"query":"korn","limit":20,"lossless_only":true}'

# Live search: partial results as peers answer (SSE)
curl -N -H "Accept: text/event-stream" \
  'localhost:5030/api/searches/stream?query=korn&limit=20&timeout_seconds=10'

# Find and download in one call (prefers lossless; final path or id to poll)
curl -s -X POST localhost:5030/api/fetch \
  -H 'Content-Type: application/json' \
  -d '{"query":"Korn Blind","lossless":true,"wait_seconds":30}'

# Auto-pick a peer by search
curl -s -X POST localhost:5030/api/downloads \
  -H 'Content-Type: application/json' \
  -d '{"remotePath":"Korn Blind","want_lossless":true}'

# Download from a known peer
curl -s -X POST localhost:5030/api/downloads \
  -H 'Content-Type: application/json' \
  -d '{"user":"somepeer","remotePath":"music\\\\Korn\\\\Korn - 01 - Blind.flac"}'

# Browse a peer, inspect a folder, order the whole album
curl -s localhost:5030/api/users/somepeer/folders
curl -s 'localhost:5030/api/users/somepeer/folders/contents?folder=music%5CKorn%5CKorn'
curl -s -X POST localhost:5030/api/users/somepeer/folder-order \
  -H 'Content-Type: application/json' \
  -d '{"folder":"music\\\\Korn\\\\Korn"}'

# Pause / resume / raise priority
curl -s -X POST localhost:5030/api/downloads/<id>/pause
curl -s -X POST localhost:5030/api/downloads/<id>/resume
curl -s -X POST localhost:5030/api/downloads/<id>/priority \
  -H 'Content-Type: application/json' -d '{"priority":9}'

# Ban a peer
curl -s -X POST localhost:5030/api/peers/somepeer/ban \
  -H 'Content-Type: application/json' -d '{"reason":"corrupt files"}'
```

### Queue and peer behaviour

- Priority is `0..=9`; higher priorities start first, FIFO inside the same priority.
  `POST /api/queue/reorder` accepts the full current set of waiting ids and changes order
  inside one priority layer.
- Pause keeps the partial file and releases the active slot. Resume returns the same id
  to the waiting queue and continues from the existing partial.
- Cancelling a queued, paused or running download marks it `cancelled` and sends the
  configured webhook exactly once. Finished records cannot be cancelled.
- Bans keep historical peer statistics. Banned peers are excluded from auto-pick, retry
  and search results; an explicit download from a banned peer is still possible.
- Retry of a failed download preserves the original format and searches for the same
  track, preferring another peer and the same size/quality.

## HTTP API

All API responses are JSON except SSE (`/api/searches/stream`), Prometheus metrics
(`/api/metrics`) and the HTML page at `/`. When `api_token` is set, every `/api/*`
request needs `Authorization: Bearer <token>` or `X-Api-Key: <token>`.

| Method | Path | Purpose |
|--------|------|---------|
| GET | `/healthz` | Unauthenticated liveness probe for container healthchecks |
| GET | `/api/status` | Version, active/pending counts, last error, persistence degradation |
| GET | `/api/stats` | Uptime, threads, memory, queue, history counters and failure-code breakdown |
| GET | `/api/diagnostics` | Development diagnostics: failure codes, recent failures, top failing peers, retry/search/session counters |
| GET | `/api/config` | Effective config without secrets |
| GET | `/api/metrics` | Prometheus text exposition |
| POST | `/api/searches` | `{"query":"...", "limit":50, "dedupe":false, "lossless_only":false, "free_slot_only":false}` — blocking network search |
| GET | `/api/searches/stream?query=...` | SSE live search: `event: results` (`complete:false`) then `event: done` (`complete:true`) or `event: error`. Accepts `limit`, `dedupe`, `lossless_only`, `free_slot_only`, `timeout_seconds`. Max 4 concurrent streams. |
| POST | `/api/fetch` | `{"query":"...", "lossless":true, "wait_seconds":30}` — find and start a download in one call |
| POST | `/api/downloads` | Explicit peer/path: `{"user":"...", "remotePath":"...", "size":0, "attribs":{...}}`; or auto-pick: `{"remotePath":"...", "want_lossless":true}` |
| GET | `/api/downloads` | Download history; records include `attribs` when known from the peer |
| GET | `/api/downloads/{id}` | One download record |
| DELETE | `/api/downloads/{id}` | Cancel a running/queued/paused download (terminal records are refused) |
| POST | `/api/downloads/cancel` | `{"id":"..."}` — same cancellation outcome |
| DELETE | `/api/downloads/{id}?files=true` | Delete a finished record; `files=false` keeps its download directory |
| POST | `/api/downloads/delete` | `{"ids":[...]}` or `{"all":true,"status":"failed"}` — batch delete records (and directories unless `files:false`) |
| POST | `/api/downloads/{id}/retry` | Retry a failed download with another peer |
| POST | `/api/downloads/{id}/pause` | Pause a queued/running download, keeping the partial file and freeing the slot |
| POST | `/api/downloads/{id}/resume` | Return a paused download to the waiting queue under the same id |
| POST | `/api/downloads/{id}/priority` | `{"priority":5}` — queue priority `0..=9` (higher starts earlier, default 5) |
| GET | `/api/queue` | Waiting queue in order: id, peer, path, size, priority, position |
| POST | `/api/queue/reorder` | `{"ids":[...]}` — full permutation of waiting ids (FIFO within one priority) |
| GET | `/api/peers` | Peer reputation book (`?limit=200&banned_only=true`) |
| GET | `/api/peers/{user}` | One peer's statistics and ban status |
| POST | `/api/peers/{user}/ban` | `{"reason":"..."}` — ban a peer; keeps stats, skipped by auto-pick/retry, hidden in search |
| DELETE | `/api/peers/{user}/ban` | Unban a peer |
| GET | `/api/users/{name}/folders` | Full directory tree of a peer's browse listing with counts and total bytes |
| GET | `/api/users/{name}/folders/contents?folder=` | Files in one folder with size and peer-declared audio attributes |
| POST | `/api/users/{name}/folder-order` | `{"folder":"..."}` — queue every audio file in the folder |
| GET | `/api/uploads` | Current uploads from shared folders |
| DELETE | `/api/uploads?username=&filename=&remove=` | Stop an upload (`remove=false`) or remove its record (`remove=true`) |

Browse-family calls wait up to `browse_timeout_seconds` (default 90) and answer
`503 {"code":"browse_failed"|"folder_contents_failed"|"folder_order_failed", "retryable":true}`
when the peer stays silent. `folder-order` is partial-success by design: the reply
contains `ordered`, `already_active`, `failed` counters and created download ids. A folder
with no audio files returns `400 {"code":"no_audio_files","retryable":false}`.

### Webhooks

If `webhook_urls` is non-empty, a terminal download (`succeeded`, `failed` or `cancelled`)
sends an HTTP POST with a JSON body:

```json
{
  "event": "download_finished",
  "status": "cancelled",
  "id": "...",
  "user": "...",
  "remote_path": "...",
  "bytes_downloaded": 0,
  "size": 0,
  "local_path": null,
  "error": "..."
}
```

Only `http://` endpoints are supported directly; use a local proxy for HTTPS. A failed
connect is bounded to 5 seconds so an unreachable receiver cannot block engine threads.

### Metrics

`GET /api/metrics` exposes Prometheus gauges without extra dependencies:
`slskrd_uptime_seconds`, `slskrd_active_downloads`, `slskrd_max_active_downloads`,
`slskrd_pending_downloads`, `slskrd_history_total`, `slskrd_degraded`, and
`slskrd_downloads_by_status{status="..."}`.

## slskd-compatible API (`/api/v0`)

Clients written for [slskd](https://github.com/slskd/slskd), including
[Soulbeet](https://github.com/terry90/soulbeet), can point at `slskrd`. Paths,
`X-API-Key` authentication and JSON documents follow slskd 0.26; the key is the same
`api_token` or `SLSKRD_API_TOKEN`.

```toml
# Where /api/v0 batches stage files: <v0_download_dir>/<destination>/<basename>.
# Point this at the folder the client mounts as DOWNLOAD_PATH; empty means download_dir.
v0_download_dir = "/srv/slskd-staging"
```

| Method | Path | Purpose |
|--------|------|---------|
| GET | `/api/v0/session` | Health check and API-key validation |
| GET | `/api/v0/application` | Server state (`isConnected`, `isLoggedIn`) |
| GET | `/api/v0/options` | `directories.downloads`, `transfers.download.retry.attempts` |
| GET | `/api/v0/files/downloads/directories?recursive=false` | Download directory listing |
| POST | `/api/v0/searches` | `{"searchText":"..."}` → `201 {"id":"..."}` (asynchronous) |
| GET | `/api/v0/searches/{id}` | `isComplete`, `state`, `responseCount` |
| GET | `/api/v0/searches/{id}/responses` | Peer-grouped files in slskd shape |
| PUT | `/api/v0/searches/{id}` | Stop the search |
| DELETE | `/api/v0/searches/{id}` | Forget the search |
| POST | `/api/v0/transfers/downloads/batches` | Idempotent batch enqueue (`id` from the client; repeat → `409`) |
| GET | `/api/v0/transfers/downloads` | Transfers grouped by peer and directory |
| GET | `/api/v0/transfers/downloads/{user}` | One peer's transfers (`404` when none) |
| GET | `/api/v0/transfers/downloads/{user}/{id}` | One transfer record |
| DELETE | `/api/v0/transfers/downloads/{user}/{id}?remove=` | Cancel (and optionally remove the record) |
| GET | `/api/v0/transfers/downloads/{user}/{id}/position` | Peer queue place as a JSON number; `404` when not known |
| GET | `/api/v0/users/{username}/status` | `{"presence":"Online"}` |

### Running with Soulbeet

Soulbeet's compose stack normally includes slskd; slskrd replaces it without changing
Soulbeet:

1. Put `examples/slskrd.soulbeet.toml` next to your compose file and set the Soulseek
   username. `v0_download_dir` (`/downloads` in the example) must be the same physical
   folder Soulbeet mounts as `DOWNLOAD_PATH`; the folder must be writable by slskrd's
   uid 10001 (`chown -R 10001:10001 downloads`).
2. Put `SLSKRD_PASSWORD` and `SLSKRD_API_TOKEN` in `.env`. Soulbeet needs
   `SLSKD_URL=http://slskrd:5030` and `SLSKD_API_KEY=<the same token>`.
3. Start `examples/compose.soulbeet.yaml` (Soulbeet + Navidrome + slskrd), or swap the
   `slskd` service for `slskrd` in an existing Soulbeet stack.

If Soulbeet already used slskd, `SLSKD_URL`/`SLSKD_API_KEY` are bootstrapped into its
database only when absent — change the old connection in Settings > Connections as well,
or update it there directly. `GET /api/v0/options` reports `retry.attempts: 1`, search
responses carry `queueLength`/`lockedFileCount`, and a peer replying only with locked
files is returned as a response with empty `files` and a non-zero `lockedFileCount`.

## Shared paths and audio metadata

Shared roots with equal names receive unique numbered suffixes; natural names such as
`music (2)` are reserved so generated suffixes cannot shadow them. Paths advertised to
peers use backslashes between components. A literal backslash inside a filesystem name is
escaped as `%5C`, and a literal percent sign as `%25`. Other valid UTF-8 characters keep
their spelling. Browse listings and transfer requests use the same advertised path and
lookup does not percent-decode it.

This affects advertised paths containing percent signs or literal backslashes and may
change generated suffixes in conflicting root sets; saved old paths for those files need
to be refreshed. Lossy conversion of non-UTF-8 names remains a limitation.

## Persistence and recovery

`state_dir/state.json` is the authoritative snapshot: version 1 stores `downloads`,
`pending` and the peer reputation book together. A save writes a temporary file,
synchronizes its contents, renames it over the snapshot, then synchronizes the containing
directory. A failed write, rename or synchronization is an error, not a successful
durable commit. These guarantees require a local filesystem/storage stack that honors
file and directory synchronization. Run only one daemon per `state_dir`.

If `state.json` does not exist, startup reads the legacy `downloads.json` (an array or a
`downloads` wrapper) and `pending.json`, then migrates to the single snapshot. Legacy
files remain untouched but are no longer updated or authoritative after migration.
Back up the whole state directory before upgrading or downgrading.

Malformed, unreadable or unsupported-version state aborts startup before any snapshot is
rewritten; preserve the original files for manual recovery. Queue recovery rejects
missing/terminal records and mismatching peer/path/size tuples.

Runtime save failures are logged with the failing path and exposed by `GET /api/status`
as HTTP `503` with `degraded: true` and `persistence_error`. Background persistence is
retried before queue dispatch; new transfers are not started while that retry fails.
Request-side failures return `persistence_failed` instead of success; when supplied,
inspect `downloadId` rather than blindly resubmitting.

### Interrupted downloads and partial files

Startup can return an unfinished download to the pending queue under its original id,
peer, remote path and per-download directory when an identified, regular, nonempty
`.part` is shorter than the recorded transfer size. Progress is rebuilt from the actual
partial length, not a stale byte counter. Terminal history is not revived, and recovered
partials are protected from startup's stale-file cleanup. Missing, unsafe or unusable
partials leave interrupted transfers explicitly failed; recovery never guesses a file by
basename.

The vendor's partial filename includes the transfer size, which a peer can correct when
offering the file. A separate identity manifest binds the full peer/path and accepted
size before the offset is sent or payload is written. This lets recovery identify the
partial even when the daemon snapshot contains the earlier size. Invalid or foreign
manifests do not enable a fallback to another partial. Older partials without a manifest
require the exact saved `transfer_size` identity. Keep the download directory, including
hidden identity files, together with the state directory when backing up or moving
unfinished transfers.

Partial contents themselves are not authenticated by the manifest checksum. Offline
loopback tests cover real dispatch and nonzero wire offsets, and fault-injected stale
snapshots exercise the corrected-size recovery boundary. These are not a live
external-peer SIGKILL test or proof of survival through power loss.

## Resource usage (measured)

Measured on the test host on **18 Dec 2026**, `slskrd v0.4.2` (static `aarch64` musl
binary, 3.09 MB), on DietPi with an Amlogic S905X3 (4 cores, aarch64), with 148 history
records and no active transfers:

| Scenario | Process memory (PSS/RSS) | Threads | CPU |
|---|---|---|---|
| Idle, 60 s (31 samples) | mean **7.8 MiB**, median 8.0 MiB, range 7.1–8.5 MiB; anonymous PSS 4.9–6.3 MiB | 17–30 | 0.053 core average (5.3% of one core) |
| 4 concurrent live SSE searches, 10 s, ~1.2 MB JSON/SSE (50 results each) | peak **17.3 MiB** | peak **1,020**; back to 9–11 within ~3 minutes | 0.36 core average during the 10 s (35.9% of one core) |
| systemd cgroup on the same run | peak **55.7 MiB**; idle current ~10–11 MiB | — | — |

Method: PSS/RSS from `/proc/<pid>/smaps_rollup`, threads and `VmHWM` from
`/proc/<pid>/status`, CPU from `/proc/<pid>/stat`; the load was four simultaneous
`GET /api/searches/stream?...&timeout_seconds=10` requests for real queries. The cgroup
peak includes kernel/socket/page-cache accounting in addition to the process's own PSS.
During a live search the upstream library creates short-lived peer actor threads; the
daemon retires them after the peer idle window, so the 1,020-thread figure is a
**transient peak**, not a steady state. This is not a download-throughput benchmark. A
deployment running many parallel searches should keep `TasksMax` above the peak (the
repository unit's example value is 256; adjust it for your workload).

## Security

- `http_bind` defaults to loopback (`127.0.0.1:5030`).
- Set `api_token` (or `SLSKRD_API_TOKEN`) to require a bearer token on `/api/*`.
- **Binding to a non-loopback address without `api_token` is refused at startup.**
- Put the Soulseek password and API token in the environment, not world-readable files;
  `deploy/install.sh` writes `/etc/slskrd/env` with mode `0600`.
- The web UI **starts with `admin`/`admin`**, the same first-run pair slskd ships:
  sign in and change the username and password on the **Settings** tab. Until you do, the
  UI shows a red warning and the daemon logs one at startup — anyone who can reach the
  daemon could open it. Changed credentials are stored as an `argon2id` hash in
  `<state_dir>/web_auth.json` (mode `0600`); no plaintext password is written.
- `web_username`/`web_password` (or `SLSKRD_WEB_USERNAME`/`SLSKRD_WEB_PASSWORD`) still
  work as an initial override for scripted installs; once credentials are changed in the
  UI, the stored hash wins.
- **HTTPS** is optional and off by default: set `https_bind` (for example
  `0.0.0.0:5031`) plus `https_cert`/`https_key` (PEM) and the daemon serves both
  listeners — plain HTTP on `http_bind`, TLS on `https_bind`. A missing certificate with a
  set `https_bind` is a startup error, not a silent downgrade. When TLS is already
  terminated by Tailscale, nginx or Caddy, leave `https_bind` empty.
- **Forgot the password?** `sudo slskrd reset-password /etc/slskrd/slskrd.toml` writes a
  one-time password for `admin` (hashed, 0600) and prints it once to stdout; restart the
  daemon and change it in Settings. Nothing is emailed, no recovery questions.
- **Machine API keys with roles.** The primary `api_token` is an administrator key. Extra
  keys live in the config and are `read_only` by default:
  ```toml
  [api_keys.soulbeet]
  key  = "<16-255 chars>"
  role = "read_only"          # or "administrator"
  cidr = "192.168.1.0/24"     # optional, comma-separated
  ```
  A `read_only` key may read (`GET`) and order downloads (search, `/api/fetch`, the
  `/api/v0` search/batch calls) but cannot delete files, touch the queue or change
  credentials — a leaked client token cannot take over the daemon. Changing the web
  credentials and rotating/revealing the API key are **session-only** (browser cookie),
  never available to any API key.
- Sign-in returns an `HttpOnly`, `SameSite=Strict` session cookie (30 days, in memory:
  a daemon restart asks again). Failed attempts are throttled with a growing pause.
- API clients (Soulbeet, MCP, scripts) keep using the bearer token / `X-API-Key`
  unchanged; `/api/session`, `/api/login`, `/api/logout` and `/api/setup` are the only
  unauthenticated endpoints (setup additionally requires the API key, see above).
- The UI follows the system theme (`prefers-color-scheme`, live updates) with a manual
  light/dark override, and speaks Russian or English — the browser language wins, the
  RU/EN button switches instantly.
- Webhooks are HTTP only. Keep webhook receivers on trusted networks or behind your own
  local HTTPS proxy.

## Development and checks

```bash
cargo fmt --all --check
cargo clippy --all-targets --all-features --locked -- -D warnings
cargo test --all-targets --locked
cargo build --release --locked
```

CI runs `Rust checks` (formatting of changed files, Clippy with `-D warnings`, tests,
release build), `MSRV 1.91`, and `MCP adapter checks`. The optional agent adapter is
documented in [mcp/README.md](mcp/README.md); an agent-facing workflow map (HTTP and
MCP, error semantics, Soulbeet pairing) is in [docs/agent-guide.md](docs/agent-guide.md).

## Status and limitations

**Beta.** The daemon runs in a personal production setup, but the API surface is
intentionally small and interfaces may change before 1.0. Known limits are documented in
the relevant sections above: Unix only, the slskd-compatible API covers a subset,
temporary peer-thread spikes during concurrent searches, no live SIGKILL/power-loss proof
yet, and no manifest checksum for partial contents.

## Authors

- **Dima** ([@Cor6enDa11as](https://github.com/Cor6enDa11as)) — author, maintainer
- **Hermes Agent** ([Nous Research](https://nousresearch.com)) — co-developer

## License

MIT. See [LICENSE](LICENSE) and [THIRD_PARTY_LICENSES.md](THIRD_PARTY_LICENSES.md).

`slskrd` depends on [`soulseek-rs-lib`](https://github.com/michel/soulseek-rs) by Michel
de Graaf, also MIT licensed.
