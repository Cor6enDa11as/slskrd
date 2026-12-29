# Architecture

How the daemon is put together, where to add a feature, and which invariants must not be
broken. Code references are to `src/` at 0.12.23.

## Crates and modules

One package, two targets. `src/lib.rs` declares the reusable modules; `src/main.rs` declares
the same ones plus the HTTP-facing modules. This duplication is deliberate — integration
tests link the modules through `#[path]`, and `id`-based code must refer to them as
`crate::state`, never `slskrd::state`, because the binary tree has no second name.

| Module | Crate | Responsibility |
| --- | --- | --- |
| `config` | lib | TOML + environment parsing, validation, defaults |
| `engine` | lib | background worker, queues, search/transfer orchestration, `Config` access |
| `state` | lib | in-memory model: downloads, pending queue, peer book, bans, counters |
| `store` | lib | atomic `state.json` snapshots, recovery, migrations |
| `partial_identity` | lib | `.part` manifest: which peer/path/size produced a partial file |
| `slskd_dest` | lib | mapping of `/api/v0` batches into `<v0_download_dir>/<destination>` |
| `audio`, `track` | lib | audio metadata/tag helpers for folder orders |
| `events` | lib | ring buffer + broadcast channel behind `/api/v0/events` and its SSE stream |
| `totp` | bin | RFC 6238 second factor, backup codes, replay protection |
| `webhook_outbox` | lib | durable queue of terminal outcomes for the webhook sender (survives restarts) |
| `engine_control` | bin | pause/resume/cancel/priority/reorder commands against the engine |
| `api` | bin | axum router, auth gate, all HTTP/v0 handlers |
| `webauth` | bin | web credentials, argon2id, sessions, password reset, file writers |
| `web` | bin | the embedded single-file UI (`web/index.html` via `include_str!`) |

### Dependency features

Every feature in `Cargo.toml` must point at code that uses it; `default-features = false`
is the norm, not the exception.

| Crate | Features | Why exactly these |
| --- | --- | --- |
| `tokio` | `rt-multi-thread`, `macros`, `net`, `signal`, `time`, `sync` | runtime + `#[tokio::main]`/`#[tokio::test]`, `TcpListener` in `main`, `ctrl_c`, `sleep`/`timeout`, `oneshot`. No `fs`/`process` code exists. |
| `axum` | `json`, `http1`, `query`, `tokio` | the router returns JSON, serves HTTP/1, uses `Query<...>` extractors. |
| `tracing` | `std` | no `#[instrument]`, no `log` backend — `attributes`/`log` would be dead weight. |
| `tracing-subscriber` | `fmt`, `env-filter` | `fmt()` + `EnvFilter::try_from_default_env`. |
| `argon2` | `alloc`, `password-hash` | salts come from `Uuid::new_v4()` (OS RNG), so `rand` is unused. |
| `toml` | `parse` | config is only read (`from_str`), never written. |
| `rustls` | `ring`, `std`, `tls12` | no `logging`: nothing installs a `log` backend, so those records were dropped. |

## Request path

```
HTTP (axum) ──► token_gate (KeyStore: role + CIDR, or session cookie)
           ──► security_headers (CSP, XFO, no-store on auth routes)
           ──► handler (authorized() second line)
           ──► Engine: SyncSender<Queued> (urgent for downloads, normal for searches)
           ──► worker thread ──► soulseek-rs client ──► State + Store snapshot
```

- Two bounded `sync_channel`s (`tx_urgent`, `tx_normal`) feed a single worker thread; a
  full channel is back-pressure, not an error.
- `max_active_downloads` (default 3) gates concurrency; the rest waits in `State::pending`.
- Priority `0..=9` (default 5) decides which pending download starts next; ties are FIFO,
  and `POST /api/queue/reorder` rewrites the order inside a priority.
- Transfers are admitted with `openat`/`flock` on the destination file — hence the Unix-only
  `compile_error!` in both crates.

## Persistence

- `Store` writes `<state_dir>/state.json` through a temp file + `fsync` + `rename`, so a
  crash leaves either the old or the new snapshot, never a torn one. A failed commit is
  reported to the client as `503 persistence_failed` with the download id, and `/api/status`
  shows `degraded`.
- The pre-0.12 `downloads.json` / `pending.json` pair is read once, when `state.json` does not
  exist yet, and nothing is written on that read. Once a canonical generation is committed,
  both files are renamed to `*.migrated` (content kept, not deleted): otherwise a later loss of
  `state.json` — manual delete, partial restore from a backup — would silently resurrect the
  pre-migration queue and drop the peer book. To fall back by hand, stop the daemon and rename
  `downloads.json.migrated` / `pending.json.migrated` back.
- History, queue and peer reputation are captured under one state lock (`State::full_snapshot`),
  so a saved generation never mixes an outcome with a reputation recorded for a different one.
- `.part` files carry a manifest (`partial_identity`) of peer, remote path and size; on
  restart the engine restores resumable downloads and marks orphans `failed` instead of
  silently overwriting them. The manifest is staged through a temp file named after the
  basename, removed under the same per-basename lock before creation, so a `SIGKILL` between
  create and `rename` cannot block that download with `EEXIST` for good.

  This is not theory: a real download was killed with `SIGKILL` mid-transfer on the
  production daemon (0.12.6). At the moment of the kill the record stood at
  **3,108,968 of 17,107,282 bytes**; after `systemd` brought the daemon back the same record
  reported `InProgress / transferring` and **4,291,400 bytes** — i.e. it resumed from the
  partial file rather than restarting from zero — and finished at
  `Completed, Succeeded` with all **17,107,282 bytes**. State and `.part` survived intact,
  `degraded` stayed `false`, and the sidecars (`.soulseek-<hash>.resume`, `.lock`) were
  reused. Evidence: `/root/work/evidence/kill-mid-download.json` on the host that ran it.

  A second live run covered the **paused** case with `max_active_downloads = 1`: one transfer was
  paused at **4,276,000 bytes**, another was mid-flight at **18,771,256**, then `SIGKILL`. After the
  restart the paused record was still `Paused` with exactly the same byte count, and the running
  one continued to **23,040,032 bytes** — past its pre-kill offset, not from zero — before ending
  `Completed, Errored` on the peer side. No panics, `state.json` intact (151 records). The
  queued/paused/running trio *after a kill* is also pinned by `tests/resume_after_kill.rs`, so the
  live run is about real offsets, not about record shapes.
  Evidence: `/root/work/evidence/restart-trio.json`.
- A **write error** on the transfer path never escalates to a daemon failure: the transfer is
  marked `Completed, Errored` with `phase: failed` and the OS error in plain words, the journal
  records `download.failed` with `reason_code: "disk"`, and state keeps the rest of the history.
  Verified live (0.12.8) by pointing `download_dir` at an 8 MiB tmpfs and downloading a 17 MB
  file: the record stopped at **8,246,142 of 17,107,282 bytes** with
  `File write error: No space left on device (os error 28)`, the daemon stayed `active`,
  `degraded` stayed `false`, `state.json` still parsed with all 149 records, and there was not a
  single panic in the journal. The partial file was not promoted to a finished one.
  Evidence: `/root/work/evidence/enospc-live.json` on the host that ran it.
- `web_auth.json` and `api_token` are separate 0600 files, written atomically by
  `webauth::persist_to` / `webauth::write_private_file` (unique tmp, `create_new`, `O_NOFOLLOW`,
  0600, fsync of file and directory). A failed directory fsync is an error, not a warning: the
  alternative is a password change reported as saved and lost on power loss, which would make a
  missing `web_auth.json` look like a first run (`admin`/`admin`).
- Writers of `web_auth.json` (the daemon and the `slskrd reset-password` CLI) serialize through
  an interprocess `flock` on `<state_dir>/web_auth.lock` around "compare the file stamp → write",
  so an emergency reset cannot be silently overwritten by a password change that was verified
  against the old secret.
- `/api/v0` staging: batches copy/land under `<v0_download_dir>/<destination>/<basename>` so
  a client can mount that directory as its `DOWNLOAD_PATH`. The landing walks the destination with
  `openat`/`mkdirat` + `O_NOFOLLOW` from a root descriptor (a symlink component is an error, never
  followed), reserves the name with `O_EXCL` and keeps that descriptor until the file is published —
  so a symlink planted inside the client-writable tree can never become the write or `chmod` target.
  Directories are `0755` and the file `0644`, both owned by the owner of the v0 root (the client):
  the client can read and remove staged files, any other local uid cannot (previously the album
  directory was `0777`, which made replacing a staged file — and the placeholder — a matter of
  anyone's `unlink`). The parent directory is `fsync`ed before a record is declared `succeeded`.

## Events

`State::events` is a process-wide `EventLog`: a 1000-record ring plus a 256-slot
`tokio::sync::broadcast` channel. `push` writes the ring first and then publishes, so a client
that reconnects with `?since=<id>` finds the record in the ring and a live subscriber gets it
from the channel; there is also no window where a record is in the channel but not yet in the
ring. `GET /api/events/stream` (our API only — slskd has no SSE) drips the ring tail and then
the channel as `data: <json EventRecord>` frames with a `: ping` keep-alive every 15 s. A
lagging subscriber sees `Lagged`, drops the gap and continues instead of ending the stream; the
stream itself is a body stream, so a client disconnect just drops it and leaves no task behind.

## Performance on weak hardware

The P2 budget — four SSE subscribers plus a queue on a 4-core box — was measured on the
production daemon (0.12.8, 4 cores / 3.6 GB, Navidrome and the DC client resident, load
average ~0.9) with `/root/work/perf_profile.py`: 30 timed requests per endpoint per phase,
each on a fresh connection and timed through the full body read, `/proc/<pid>` sampled
5–17 times per phase for `VmRSS`, `Threads` and the fd table. Nothing was reconfigured,
restarted or transferred.

| Scenario | RSS | Threads | fds | `/api/status` p95 | `/api/downloads` p95 | Verdict |
| --- | --- | --- | --- | --- | --- | --- |
| idle | 6.1 MB | 9–14 | 14–19 | 6.5 ms | 21.4 ms | baseline |
| 4 × `GET /api/events/stream` | 6.3 MB | 12–16 | 21–25 | 5.5 ms | 16.1 ms | +170 KB, +8 fds, no thread per subscriber |
| 4 SSE + 8 queue admissions | 6.3 MB | 14–20 | 21–28 | 6.6 ms | 32.2 ms | +120 KB, fan-out stays flat |
| search peak (earlier run) | 15.5 MB | 361 | 352 | — | — | threads come from fan-out, not from subscribers |

Each of the four streams received the same 12 frames once the 8 admissions fired, so the
broadcast fan-out is per-connection state: an attached client costs a socket and a task, not
a thread. An idle subscriber receives only the `: ping` keep-alive every 15 s until an event
exists, which is why the four-stream phase moves RSS and fds but almost nothing else.

Two honest limits. The 8 queue admissions used a nonexistent peer (accepted `202`, failed on
the missing peer), so `pending` never left `0` and `max_active_downloads = 3` was never
saturated — that row prices admission and the failure path, not eight concurrent transfers.
And at 5–20 ms per request, single-sample noise on four cores is larger than the phase-to-phase
delta; only the admission cost separates cleanly.

**Where the narrow point is:** not the SSE fan-out but the admission path — one
`POST /api/downloads` costs ~0.2 s p50 (183 ms idle, 202 ms with four subscribers attached)
because the engine resolves the peer before it answers `202`, while four streams together add
under 200 KB and no measurable latency. Evidence: `/root/work/evidence/perf-profile.json` on
the host that ran it.

## Invariants

1. **Truncate after sorting.** Limits are applied after ordering and keep the head (best
   first). Slicing before sorting ships the worst N to agents.
2. **One credential check.** A presented secret is matched by `KeyStore::role_for`;
   handlers call `authorized()` as a second line, never a second implementation.
3. **Session-only administration.** Credentials and API-key reveal/rotation require the
   cookie session; no key path may reach them.
4. **`read_only` allowlist.** New mutating routes are denied to read-only keys by default;
   adding one to `readonly_allows` is an explicit decision.
5. **No secrets in logs or `localStorage`.** Passwords and keys are never serialized into
   events; the UI holds a cookie, nothing else.
6. **Config pairs are applied whole.** `web_username` without `web_password` must not rename
   the built-in admin.
7. **Pinned upstream.** `soulseek-rs-lib` is pinned to a git revision until the needed
   protocol fixes reach crates.io; bump it deliberately and re-run the protocol tests.

## Adding a feature

The project policy is: **API → UI → MCP → guard test.**

1. Handler in `src/api.rs`, registered in `protected` (or `public_api` only for auth
   bootstrap routes), with `authorized()`/`session_only()` as required.
2. Tab or control in `web/index.html`; strings go into the `I18N` dictionary (RU + EN) and
   static labels use `data-i18n`; add a marker assertion to the relevant `src/web.rs` guard
   test.
3. MCP tool in `mcp/src` with an honest description; destructive operations behind an
   explicit flag (`files:true`).
4. Tests: unit tests next to the code, integration tests in `tests/` where the engine is
   exercised offline.

## Build, test, release

- Development machines and CI build with Rust 1.91+; the production host never compiles —
  only `rustfmt` is allowed there.
- CI (`ci.yml`): formatting of changed files, `cargo clippy --all-targets --locked -D
  warnings`, `cargo test --all-targets --locked`, release build, MSRV 1.91 check, MCP
  adapter typecheck/build, and `cargo audit` (rustsec).
- `release.yml` builds `aarch64`/`x86_64` musl binaries plus `SHA256SUMS` for a `v*` tag;
  `docker.yml` publishes the multi-arch GHCR image.
- Deploy: back up binary/state/config/env, verify the asset against `SHA256SUMS`,
  `install -m 0755`, restart, check `/healthz`, `/api/status` and the UI sign-in. Never
  rotate or reset credentials on production just to test — do it with a temporary key and
  remove it afterwards.

## Test seams worth knowing

- `tests/http_lifecycle.rs` includes `src/api.rs` and friends via `#[path]`, so every new
  binary module must be declared there too, and `api::router(...)` call sites must be
  updated.
- `ApiState` construction seams need `keys: crate::api::KeyStore::default()`,
  `web: crate::api::test_web()` and `settings: crate::api::test_settings()`.
- Gate tests build their own `KeyStore` and drive `token_gate` directly; sessions come from
  `WebAuth::in_memory(...)`.
- `transfer_test_seams` (in `src/engine.rs`, `cfg(test)`) parks a transfer when `remotePath`
  starts with `__hold__`, until `release_all()` or a hard 30 s timeout. It is keyed on the
  path marker, not a global switch: cargo runs one target's tests in parallel, and a global
  "hold everything" flag would park other tests' transfers (the `session_recovery` flake
  came from exactly that kind of global state). It keeps the record `running` so
  `tests/http_lifecycle.rs` can prove that two `POST /api/downloads` calls for the same
  `{user, remotePath, size}` return one id — offline the transfer otherwise fails between
  the two requests, and a failed record is a retry, i.e. a new id.
