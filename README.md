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
- history survives restarts (`downloads.json`, atomic writes)
- built-in status page at `/` — no frontend build step
- TOML config; password and API token from the environment
- small footprint: tens of MB resident, two tokio workers

## Quick start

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
```

## API

All responses are JSON. When `api_token` is set (or `SLSKRD_API_TOKEN` in the environment),
every API call needs `Authorization: Bearer <token>` or `X-Api-Key: <token>`.

| Method | Path | Purpose |
|--------|------|---------|
| GET | `/api/status` | version, active downloads, last error |
| GET | `/api/config` | config without secrets |
| POST | `/api/searches` | `{"query": "..."}` → matching files |
| POST | `/api/downloads` | `{"user": "...", "remotePath": "...", "size": 0}` |
| POST | `/api/downloads` | `{"remotePath": "korn freak on a leash", "want_lossless": true}` — auto-pick a peer |
| GET | `/api/downloads` | all downloads |
| GET | `/api/downloads/{id}` | one download |
| DELETE | `/api/downloads/{id}` | cancel |

## Security

- `http_bind` defaults to loopback (`127.0.0.1`).
- Set `api_token` to require a bearer token.
- **Binding to a non-loopback address without `api_token` is refused at startup.**

## Status

**Beta.** The daemon runs in a personal production setup for weeks at a time, but there is
no automated test suite yet and the API surface is intentionally small. Interfaces may change
before 1.0.

## License

MIT. See `LICENSE` and `THIRD_PARTY_LICENSES.md`.
