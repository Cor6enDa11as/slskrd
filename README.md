# slskrd

A small, session-resilient Soulseek daemon with an HTTP API, written in Rust on top of
[`soulseek-rs-lib`](https://github.com/michel/soulseek-rs) (MIT, © Michel de Graaf).

The Soulseek protocol lives entirely in the library. This project is the thin layer around
it: configuration, download state, a queue with peer auto-picking, an HTTP API and a
built-in status page.

## Why another one?

Self-hosted Soulseek clients already exist (`slskd`, `slskr`). Three things drove this one:

- **It does not lose the session silently.** A dead session is the most common failure: the
  daemon keeps answering `/api/status` while searches return zero results without an error.
  `slskrd` supervises the session, reconnects, and falls back to a full restart when the
  server refuses a re-login.
- **It does not leak peer actor threads.** The library spawns a thread per peer that answered
  a search and holds it until the idle window expires. Left alone, a long-running daemon
  grows past 1500 threads within a day, then fails to spawn more (`EAGAIN`) and starts losing
  peers and the session. `slskrd` tracks those peers and re-requests them lazily, which
  retires the stale actors — measured 1067 → 29 threads in about three minutes, zero `EAGAIN`.
- **Peer auto-picking.** `POST /api/downloads` without a `user` searches the network, prefers
  lossless files, ranks candidates by free slot and speed, and moves on to the next candidate
  when a peer does not deliver.

## Features

- search the network (`POST /api/searches`)
- download from a given peer or by auto-picking (`POST /api/downloads`)
- per-download state and progress, cancel (`DELETE /api/downloads/:id`)
- browse a peer's shared folders and queue a whole album in one call
  (`GET /api/users/:name/folders`, `POST /api/users/:name/folder-order` — a peer
  without a free browse answer degrades to a retryable 503 instead of hanging forever)
- history and pending queue survive restarts (one versioned `state.json` snapshot)
- built-in status page at `/` — no frontend build step
- TOML config; password and API token from the environment
- small footprint: tens of MB resident, two tokio workers

## Installation

Several ways to run the daemon; pick one. All of them need a config file and the
Soulseek password in the environment (or in the config).

### Docker / Compose

```bash
docker build -t slskrd:local .
# or use the example compose file (loopback-only API port, config and secrets via .env):
cd examples
cp slskrd.env .env                  # set SLSKRD_PASSWORD, SLSKRD_API_TOKEN
cp slskrd.docker.toml slskrd.toml   # set username, share_dirs, paths
docker compose up -d --build
```

The image is multi-arch (builds for amd64 and arm64 via buildx) and runs as an
unprivileged `slskrd` user; mount `/srv/slskrd/downloads`, `/var/lib/slskrd` and
your shared music folder. Inside the container the API binds `0.0.0.0:5030` so
publish the port on host loopback only and keep `SLSKRD_API_TOKEN` set.

### systemd service

```bash
cargo build --release --locked
sudo ./deploy/install.sh
sudoedit /etc/slskrd/slskrd.toml /etc/slskrd/env   # username, paths, password
sudo systemctl start slskrd
```

`deploy/install.sh` copies the binary to `/usr/local/bin/slskrd`, installs
`deploy/slskrd.service` to `/etc/systemd/system/`, creates `/etc/slskrd/slskrd.toml`
and `/etc/slskrd/env` (0600) from `examples/` if missing, and enables the unit. It
does not start the service while the config still has placeholder values. To use a
pre-built binary instead of a local build, pass `--binary /path/to/slskrd`.

The unit sets guard rails (`MemoryMax=256M`, `TasksMax=256`, `LimitNOFILE=8192`)
and restarts on failure. The password is read from `/etc/slskrd/env`
(`SLSKRD_PASSWORD`), never from the unit file.

### Pre-built binary

[Releases](https://github.com/Cor6enDa11as/slskrd/releases) publish static
`musl` binaries for `x86_64` and `aarch64` plus `SHA256SUMS` — one file, no
toolchain needed:

```bash
curl -fLO https://github.com/Cor6enDa11as/slskrd/releases/latest/download/slskrd-x86_64-unknown-linux-musl
curl -fLO https://github.com/Cor6enDa11as/slskrd/releases/latest/download/SHA256SUMS
sha256sum -c SHA256SUMS --ignore-missing
sudo install -m 0755 slskrd-x86_64-unknown-linux-musl /usr/local/bin/slskrd
sudo ./deploy/install.sh --binary /usr/local/bin/slskrd   # unit + config templates
```

### From source (manual)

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

```bash
export SLSKRD_PASSWORD='...'     # or put the password in the config file
cargo build --release            # binary: target/release/slskrd (~2.4 MB)
./target/release/slskrd /etc/slskrd/slskrd.toml
```

```bash
# search
curl -s -X POST localhost:5030/api/searches \
  -H 'Content-Type: application/json' -d '{"query":"korn"}' | head -c 300

# download with auto-picking (lossless preferred)
curl -s -X POST localhost:5030/api/downloads \
  -H 'Content-Type: application/json' -d '{"remotePath":"Korn Blind","want_lossless":true}'

# download from a known peer
curl -s -X POST localhost:5030/api/downloads \
  -H 'Content-Type: application/json' \
  -d '{"user":"somepeer","remotePath":"music\\Korn\\Korn - 01 - Blind.flac"}'

# browse a peer's catalog, inspect one folder, queue the whole album
curl -s localhost:5030/api/users/somepeer/folders
curl -s 'localhost:5030/api/users/somepeer/folders/contents?folder=music\Korn\Korn'
curl -s -X POST localhost:5030/api/users/somepeer/folder-order \
  -H 'Content-Type: application/json' -d '{"folder":"music\\Korn\\Korn"}'
```

## API

All responses are JSON. When `api_token` is set (or `SLSKRD_API_TOKEN` in the environment),
every API call needs `Authorization: Bearer <token>` or `X-Api-Key: <token>`.

| Method | Path | Purpose |
|--------|------|---------|
| GET | `/api/status` | version, active downloads, last error |
| GET | `/api/config` | config without secrets |
| POST | `/api/searches` | `{"query": "..."}` → matching files (blocking until the search window ends) |
| GET | `/api/searches/stream?query=...` | Server-Sent Events: `event: results` (`complete:false`) as peers answer, then `event: done` (`complete:true`) or `event: error`; same `limit`/`dedupe`/`lossless_only`/`free_slot_only`/`timeout_seconds` filters |
| POST | `/api/downloads` | `{"user": "...", "remotePath": "...", "size": 0, "attribs": {...}}` |
| POST | `/api/downloads` | `{"remotePath": "korn freak on a leash", "want_lossless": true}` — auto-pick a peer |
| GET | `/api/downloads` | all downloads (each record carries `attribs`: bitrate/duration/vbr/sample_rate/bit_depth from the peer when known) |
| GET | `/api/downloads/{id}` | one download |
| DELETE | `/api/downloads/{id}` | cancel an active download (finished records are refused) |
| DELETE | `/api/downloads/{id}?files=true` | delete a finished record; `files=false` keeps the download directory |
| POST | `/api/downloads/{id}/pause` | pause a queued/running download (keeps the partial; frees the slot) |
| POST | `/api/downloads/{id}/resume` | return a paused download to the waiting queue (same id, continues the partial) |
| POST | `/api/downloads/{id}/priority` | `{"priority": 5}` — queue priority 0..=9 (higher starts earlier, default 5) |
| GET | `/api/queue` | waiting queue in order (id, peer, path, priority, position) |
| POST | `/api/queue/reorder` | `{"ids": [...]}` — full permutation of waiting ids (FIFO inside one priority) |
| GET | `/api/peers` | peer reputation book (`?limit=200&banned_only=true`); autopick ranks by success rate, corrupt count and average speed |
| GET | `/api/peers/{user}` | one peer's statistics and ban status |
| POST | `/api/peers/{user}/ban` | `{"reason": "..."}` — ban a peer (keeps stats; skipped by autopick/retry, hidden in search) |
| DELETE | `/api/peers/{user}/ban` | unban a peer |
| POST | `/api/downloads/delete` | `{"ids": [...]}` or `{"all": true, "status": "failed"}` — batch delete records (and their directories unless `files:false`) |
| GET | `/api/users/{name}/folders` | peer catalog: every directory of the browse listing (full tree), file counts, total bytes |
| GET | `/api/users/{name}/folders/contents?folder=` | one folder's files (name, size, bitrate/duration/vbr/sample rate/bit depth) |
| POST | `/api/users/{name}/folder-order` | `{"folder": "..."}` — queue every audio file of the folder |

Browse-family calls wait for the peer until `browse_timeout_seconds` (default 90) and
answer `503 {"code": "browse_failed"|"folder_contents_failed"|"folder_order_failed",
"retryable": true}` when it stays silent. `folder-order` with a working peer is partial
success by design: the reply carries `ordered` / `already_active` / `failed` counters
and the ids of the downloads it created. A folder whose listing holds no audio files
(empty listing, covers/cues only) answers `400 {"code": "no_audio_files",
"retryable": false}` — repeating the same order will not help.

## slskd-compatible API (`/api/v0`)

Clients written for [slskd](https://github.com/slskd/slskd) — Soulbeet and other
`/api/v0` consumers — can point at slskrd instead of slskd. Paths, `X-API-Key`
authentication and JSON documents follow slskd 0.26; the key is the same
`api_token` (or `SLSKRD_API_TOKEN`) as our own API.

```toml
# where /api/v0 batches stage their files: <v0_download_dir>/<destination>/<basename>.
# Point it at the folder the client mounts as its downloads path (Soulbeet's
# DOWNLOAD_PATH); empty means download_dir.
v0_download_dir = "/srv/slskd-staging"
```

| Method | Path | Purpose |
|--------|------|---------|
| GET | `/api/v0/session` | health check + API-key validation |
| GET | `/api/v0/application` | server state (`isConnected`, `isLoggedIn`) |
| GET | `/api/v0/options` | `directories.downloads`, `transfers.download.retry.attempts` |
| GET | `/api/v0/files/downloads/directories?recursive=false` | download-dir listing |
| POST | `/api/v0/searches` | `{"searchText": "..."}` → `201 {"id": "..."}` (asynchronous) |
| GET | `/api/v0/searches/{id}` | `isComplete`, `state`, `responseCount` |
| GET | `/api/v0/searches/{id}/responses` | peer-grouped files (slskd shape) |
| PUT | `/api/v0/searches/{id}` | stop the search |
| DELETE | `/api/v0/searches/{id}` | forget the search |
| POST | `/api/v0/transfers/downloads/batches` | idempotent batch enqueue (`id` from the client; repeat → `409`) |
| GET | `/api/v0/transfers/downloads` | every transfer, grouped by peer and directory |
| GET | `/api/v0/transfers/downloads/{user}` | one peer's transfers (`404` when it has none) |
| GET | `/api/v0/transfers/downloads/{user}/{id}` | one transfer record |
| DELETE | `/api/v0/transfers/downloads/{user}/{id}?remove=` | cancel (and remove the record) |
| GET | `/api/v0/transfers/downloads/{user}/{id}/position` | peer queue place; `404` = unknown |
| GET | `/api/v0/users/{username}/status` | `{"presence": "Online"}` |

Behaviour that differs from a real slskd, stated plainly:

- searches are backed by one engine worker, so they run one at a time; each search
  completes with `state: "Completed, TimedOut"` when the network window closes;
- transfers are not retried inside one transfer: a failed one ends immediately as
  `Completed, Errored`, and `options` advertises `transfers.download.retry.attempts = 1`
  so the client sees the failure at once and can pick another source;
- the peer's queue position is not tracked, so the `position` endpoint answers `404`
  ("source gave no place") instead of inventing a number;
- `users/{username}/status` answers `Online`: presence is not tracked, and a busy or
  offline peer shows up as a failed batch with its reason, which is what the client's
  failover needs;
- audio attributes in search responses (`bitRate`, `length`, `sampleRate`, `bitDepth`)
  are `null` for now — the client tolerates that and falls back to the extension.

## Shared paths and audio metadata

Shared roots with equal names receive unique numbered suffixes; natural names such as
`music (2)` are reserved so generated suffixes cannot shadow them. Paths advertised to
peers use backslashes between components. A literal backslash inside a filesystem name
is escaped as `%5C`, and a literal percent sign as `%25`. Other valid UTF-8 characters
keep their spelling. Browse listings and transfer requests use the same advertised path;
lookup does not percent-decode it.

This changes advertised paths containing percent signs or literal backslashes, and may
change generated suffixes in conflicting root sets. Saved old paths for those files need
to be refreshed. Search matches the advertised path, so literal searches for the original
special-character spelling may differ. Lossy conversion of non-UTF-8 names remains a
limitation. MP3 metadata probing includes frame headers at the final four-byte position
of its read buffer and safely rejects truncated headers.

## Persistence and recovery

`state_dir/state.json` is the authoritative snapshot: version 1 stores `downloads`
and `pending` together. A save writes a temporary file, synchronizes its contents,
renames it over the snapshot, then synchronizes the containing directory. A failed
write, rename or synchronization is an error, not a successful durable commit.
These guarantees require a local filesystem/storage stack that honors file and
directory synchronization. Run only one daemon per `state_dir`; the save lock is
shared between clones in one process, not between independent processes.

If `state.json` does not exist, startup reads the legacy `downloads.json` (an array
or a `downloads` wrapper) and `pending.json`, then migrates to the single snapshot.
Legacy files remain untouched, but are no longer updated or authoritative after
migration. Back up the whole state directory before upgrading or downgrading;
running an older binary against migrated state would read stale legacy files.

Malformed, unreadable or unsupported-version state aborts startup before any
snapshot is rewritten. Preserve the original files for manual recovery; startup
does not silently replace damaged history with an empty array. Queue recovery
rejects missing/terminal records and mismatching peer/path/size tuples.

Runtime save failures are logged with the failing path and exposed by
`GET /api/status` as HTTP 503 with `degraded: true` and `persistence_error`.
Background persistence is retried before queue dispatch; new transfers are not
started while that retry fails. Request-side failures return `persistence_failed`
instead of success. Such an operation may already exist in memory or on disk;
when supplied, inspect `downloadId` rather than blindly resubmitting it.

### Interrupted downloads and partial files

Startup can return an unfinished download to the pending queue under its original
ID, peer, remote path and per-download directory when an identified, regular,
nonempty `.part` is shorter than the recorded transfer size. Progress is rebuilt
from the actual partial length, not a stale byte counter. Terminal history is not
revived, and recovered partials are protected from startup's stale-file cleanup.
Missing, unsafe or unusable partials leave interrupted transfers explicitly failed;
recovery does not guess a file by basename or silently substitute a fresh download.

The vendor's partial filename includes the transfer size, which a peer can correct
when offering the file. A separate identity manifest binds the full peer/path and
accepted size before the offset is sent or payload is written. This lets recovery
identify the partial even when the daemon snapshot still contains the earlier
size. Invalid or foreign manifests do not enable a fallback to another partial.
Older partials without a manifest require the exact saved `transfer_size` identity.
Keep the download directory, including hidden identity files, together with the
state directory when backing up or moving unfinished transfers.

**Platform: Unix only.** Transfer admission uses POSIX primitives (`openat`,
`flock`, `getdents`-style directory access), so the crate refuses to compile on
non-Unix targets with an explicit `compile_error!` instead of pretending to
support them. Partial contents themselves are not authenticated by the manifest
checksum.

Offline loopback tests cover real dispatch and nonzero wire offsets; fault-injected
stale snapshots exercise the corrected-size recovery boundary. These tests are
not a live external-peer SIGKILL test or proof of survival through power loss.
The current recovery path does not infer success from a full-size partial or a
final file whose completion was not committed to the daemon snapshot.

## Security

- `http_bind` defaults to loopback (`127.0.0.1`).
- Set `api_token` to require a bearer token.
- **Binding to a non-loopback address without `api_token` is refused at startup.**

## Status

**Beta.** The daemon runs in a personal production setup for weeks at a time. The repository
contains automated Rust and MCP checks, including a GitHub Actions CI workflow, but the API
surface is intentionally small and interfaces may change before 1.0.

## License

MIT. See `LICENSE` and `THIRD_PARTY_LICENSES.md`.
