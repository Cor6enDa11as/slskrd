# Changelog

Human-readable history. Releases also carry generated GitHub notes; this file keeps the
"what changed and why it matters" view. Newest first.

## 0.12.33

- Download folders are named after the track: `download_dir/<track> [<id8>]` instead of a bare
  UUID, so the file manager shows what was downloaded. The 8-char id suffix stays unique, a
  `.slskrd-transfer` marker inside the folder records the full id, and legacy UUID folders are
  still recognised (resume, salvage, delete, queue positions).
- Shipped systemd unit and compose example no longer set `MemoryHigh` (it counts page cache, so a
  large FLAC download throttled writes with ~8 MB of real usage) and raise `MemoryMax` to 1G, since
  a 250 MB anon spike has been observed and 256M was too tight.

## 0.12.32

- `read_only` API keys may stop/delete their own searches (`PUT`/`DELETE /api/v0/searches/{id}`) and
  cancel a single download (`DELETE /api/v0/transfers/downloads/{user}/{id}`). Soulbeet, which the
  docs recommend a `read_only` key to, sends all three and got `403 forbidden_for_read_only_key`:
  searches piled up and cancel did not work.

## 0.12.31

- Webhook outbox cap is now fair between receivers: when the queue exceeds 5000 entries, the oldest
  entry of the receiver holding the most events is dropped first. The global "drop the oldest"
  evicted events still waiting for a live endpoint whenever a dead one hoarded a backlog.

## 0.12.30

- Webhook outbox: a corrupt file that could not be moved aside used to leave `degraded` unset, and the
  first `append` overwrote it — undelivered events were lost. The quarantine failure now blocks writes
  and is visible in `/api/status`.
- Non-UTF-8 garbage in the outbox is quarantined like any other unparsable file instead of blocking
  writes forever (`InvalidData` was treated as "unreadable").
- `WebhookOutbox::flush()` retries a failed write; the engine sweep calls it, so an event that did not
  reach disk is persisted once the disk recovers, without waiting for the next queue change.
- `pending()` prunes stale entries: the 7-day TTL used to apply only on load/append.
- `OutboxDurability.dropped` counts entries dropped by age or the entry cap, visible in `/api/status`.
- Existing outbox files with wider permissions are narrowed to `0600` on load.
- Only one outbox replay thread runs at a time: a second sweep over a running replay sent the same
  events in parallel.
- `OutboxEntry.attempts` is documented as the retry budget it actually is, not as a spent-attempt count.

## 0.12.29

- `WebhookOutbox::append` returns `AppendOutcome { id, durable }`: the engine learns when a
  webhook event did not reach disk (`webhook.outbox.not_durable`) instead of assuming it was saved.
- Tests: v0 refusal branches now assert their codes (400 `text_too_long`, 400 `invalid_id`,
  415 on `text/plain`, 403 `forbidden_for_read_only_key`).

## 0.12.28

- `/api/status` and `/api/webhooks` report the webhook outbox: `{pending, durable, degraded,
  last_error}`. A failed write used to appear only in the journal, so the status looked healthy
  while undelivered events would not survive a restart.

## 0.12.27

- `POST /api/downloads/delete` no longer removes files unless asked: the `files` flag **defaulted to
  `true` for a list of ids** (`!all`), so `{"ids":[…]}` deleted the download directories too. A
  client that relied on the old default must now pass `files: true` explicitly.

## 0.12.26

- The live-search stream no longer clones the whole hit vector on every tick: `hit_count()` and
  `is_done()` answer without copying, and the snapshot is taken only when the number of hits
  changed (a broad search was copying tens of megabytes per second to learn that nothing moved).
  The deadline is still checked on every tick, so a dead runner closes the stream instead of
  holding a live-search slot.

## 0.12.25

- `endedAt` of records written by older daemons (no stamp yet) no longer moves on every poll:
  the fallback is the creation time instead of "now".

## 0.12.24

- v0 transfers carry **real** timestamps: `startedAt` is the moment the transfer entered
  `running` (not the moment it was queued) and `endedAt` is stamped once at the terminal
  outcome (it used to be "now", so a finished transfer kept ending on every poll). Records
  written by older daemons keep the previous fallback.

## 0.12.23

- Webhook outbox: a corrupt queue file is quarantined instead of being overwritten with an empty one;
  an unreadable file blocks writes instead of erasing it; `persist()` is serialised (io mutex, snapshot
  after the lock), uses a unique temp name and fsyncs the directory; the file is 0600 and `Debug` no
  longer prints the URL (it usually carries the token); `prune()` only writes when something changed.
- Track key: a leading track number is stripped only together with its separator (numeric titles such
  as "1979" and "505" no longer collide, "99 Luftballons" stays a title), case folding is Unicode
  ("Группа Крови" == "группа крови"), the key is never empty, and the tests use the shipped function
  instead of a copy.
- Gates: `check-unsafe.py` fails on an empty tree, strips strings/comments, counts `unsafe {` blocks
  and requires `// SAFETY:` next to the block; `openapi-drift.py` fails when a `.route(` call cannot be
  parsed and compares path shapes instead of parameter names; `compose-smoke.sh` uses a per-run image
  tag and checks the actual uid.

## 0.12.22

- `placeInQueue` in the v0 transfer projection is the real queue position instead of always `null`.
- MCP adapter: responses are capped at 48 KB with `truncated`/`hint`; the event stream normalises CRLF,
  stops at `done` and always releases the socket; `noteCall` has a timeout; `wait_for_download` survives
  transient poll failures and no longer calls a live id "not found" from a single snapshot; a single call
  is capped below the 300 s fetch header limit so a long `slskrd_fetch` cannot lose its download id;
  `all: true` with `ids` is rejected; peer names `.`/`..` are rejected.
- CI: actions pinned by commit SHA, release gated on version/tests before publishing, per-job token
  permissions, `persist-credentials: false` on build checkouts, split GHA cache scopes.

## 0.12.21

- A batch order now survives the client disconnecting mid-way: the work runs in its own task and
  always reaches `finish_batch`, so retrying the same id gets `409` instead of starting a second
  copy of transfers that already exist.
- A persistence failure inside a batch answers `503 persist_failed` with the report of what was
  created, instead of `201`; per-file failures carry `code`/`retryable` instead of a bare string.
- A cancelled `POST /api/v0/searches` leaves the permit queue immediately instead of staying
  `InProgress` behind every pending search.
- The event stream closes on subscriber lag (the client reconnects with `Last-Event-ID`) rather
  than silently skipping records.
- An empty direct directory listing outranks the browse timeout: a genuinely empty folder is no
  longer reported as `directory_timeout`.
- `searchText` is capped at 512 characters.

## 0.12.20

- `minimumPeerUploadSpeed` never reached the speed filter: the field had no camelCase alias, so
  the threshold was silently ignored — the fix that claimed to honour it was dead on the wire.
- `searchTimeout` is capped at 60 s and a panicking search task now finishes as
  `Completed, Errored` instead of staying `Running` forever (one permit, 64 such records, and
  every search answers 429 until a restart).
- Client-supplied search and batch ids are validated (≤128, `[A-Za-z0-9._-]`): an id of almost a
  megabyte was cloned into every response and persisted in every history record.
- `DELETE .../transfers/downloads/{user}/{id}?remove=true` cancels a paused transfer and reports a
  persistence failure as 503 instead of answering 204 over a live record.
- Directory listing runs in `spawn_blocking` and stops at 5000 entries; `/api/events` clamps
  `limit` to 1000.

## 0.12.19

- `GET /api/v0/users/{username}/browse` and `/api/users/{name}/folders` used the admin
  `browse_timeout_seconds`, which is measured in minutes: a peer that never answered kept the
  HTTP request open past any client timeout. Both use the 20 s listing budget now, the same one
  `POST .../directory` has always used.

## 0.12.18

The first pass of an independent review over the whole HTTP layer (`src/api.rs`, 6.9k lines, three
packages, three reviewers each). Two authentication holes and a compatibility regression were
among the findings.

**Security**

- An empty key in `[api_keys.*]` was accepted as a valid key: `X-Api-Key:` with no value matched
  it. Such keys are no longer loaded, and an empty header is not a presented secret.
- A CIDR that failed to parse silently widened access: unparseable parts were skipped and an
  empty network list means "from anywhere". The key is now rejected instead.
- The no-keys mode (loopback convenience) did not check the peer address; requests from outside
  are refused now.
- Webhook URLs leak their channel secret (Discord/Slack) to a `read_only` key; the secret part is
  masked unless the caller has full access.
- `text/plain` was parsed as JSON by the v0 extractor, so a cross-site simple request could post
  commands; `application/json` is required now (415 otherwise).
- argon2 ran on the runtime thread: parallel logins (the endpoint is unauthenticated) blocked the
  whole HTTP layer. Moved to `spawn_blocking` behind a semaphore; also for credential and TOTP
  changes.
- Key rotation wrote the file and swapped memory as two unrelated steps, so a failure left disk
  and memory disagreeing. It is serialised and rolled back now.
- `/api/totp/*` answered without `no-store`.

**Compatibility (`/api/v0`)**

- `GET /api/v0/users/{username}/browse` was missing entirely; it now returns slskd's
  `UserRootDir` object (`directories`, `directoryCount`, `lockedDirectories`,
  `lockedDirectoryCount`) — a bare array would break `slskd_api.users.browse()`.
- `loggedIn`/`isConnected`/`isLoggedIn` were hardcoded `true`; they follow the session state
  now, `isAdmin` follows the key role, and the reported version is the v0 one.
- Batch ids older than the TTL still answered `409 batch_exists`; the TTL is applied first.
- `minUploadSpeed` filtered after the 20k file cap, so slow peers answering first could crowd
  out every fast one.
- `folder-order` reported "no audio files" for a folder where the peer refused every file; that
  is a retryable `503 folder_order_failed` now.
- Search timeouts and `/api/fetch` waits are clamped (600 s) instead of accepting `u64::MAX`.

**Correctness**

- Batch delete kept failing whole requests on a single persistence error; the report is now
  partial and carries `persistence_failed`.
- `fetch` and `retry` classified every failure as permanent; both use the shared classifier now.
- Peers in the ban list were still reachable through the v1 folder routes.
- `esc()` in the UI escapes the apostrophe, deferred row updates are applied on release, TOTP
  backup codes survive a reload, and a rotated API key is no longer erased by the settings load.
- Prometheus label values are escaped; `_total` series are declared `counter`.
- The `isComplete` assertion in the v0 contract test no longer assumes a search is still running
  when the POST returns (it can finish first).

## 0.12.17

**Web interface**

- `esc()` now escapes the apostrophe: the replacement entry existed in the map, but `'` was
  missing from the regex class, so it passed through untouched.
- Rows are no longer rebuilt while the pointer is down over a table (the "pause" button could
  become "cancel" between mousedown and mouseup); deferred structural updates are applied on
  release, and `dlInteraction` no longer sticks when the button is released outside the window.
- The TOTP backup-codes panel survives a state reload (a language switch used to hide it for
  good), and the TOTP password/secret/URI are cleared as soon as they are no longer needed.
- `clearSensitiveDom()` wipes the revealed API key, the TOTP secret and codes, the password
  field, tables and the selection on logout.
- A freshly rotated API key is no longer erased by the settings reload, so the value shown is
  the value in use.
- Polling is a single chain (`scheduleTick` + `tickTimer`): logout cancels the timer and bumps
  the generation, so a second login cannot start a parallel chain.
- `/api/peers` responses carry a generation counter: a slow answer for the previous filter can
  no longer overwrite the current list.
- Uploads and search results are not rebuilt under the pointer; `searchBest` restores its state
  from data instead of unblocking unconditionally.
- `confirm()` before changing web credentials and before cancelling an active upload.
- `data-size` goes through `esc()`; `otpauth://` is checked before becoming a link; the peer's
  path separator is preserved when ordering a file; "copy" no longer copies the "not set"
  placeholder; percentages and peer success rate are finite-checked.

**Engine**

- `delete` with `files: true` treats a missing download root as "nothing to remove" instead of
  failing and keeping the record in history.

**Tooling**

- Coverage gate no longer drops the `src/*.rs` copies compiled into `tests/`, and prints the
  measured file list.
- `manifest` fuzz target (transfer admission manifest); nightly `fuzz` and `soak` workflows.
- Guard test for `esc()` runs the real function in node instead of matching a substring.

## 0.12.16

**Security and startup**

- A non-loopback bind with the built-in `admin`/`admin` web login is refused at startup
  (set `web_password` or `SLSKRD_WEB_PASSWORD`); previously only a warning was logged.
- SIGTERM is handled like SIGINT, so `systemctl stop` runs the real shutdown instead of
  killing the process. `axum::serve` errors now exit non-zero, `shutdown` is not called twice.
- Ports are bound **before** the engine starts: a second instance no longer logs into
  Soulseek (kicking the first session) and only then dies on a busy port.
- The `api_token` file is read strictly (only `NotFound` falls back), `api_token` and
  `[api_keys]` secrets must be 16..255 printable ASCII and are stored trimmed,
  `webhook_urls` need a real host, `#![deny_unknown_fields]` rejects typos such as
  `cidrs` that silently dropped a CIDR restriction, and TOML parse errors no longer print
  the offending line (which could contain a secret).
- `is_loopback_bind` resolves names and uses `IpAddr::is_loopback`, so `127.0.0.2` is
  loopback and a `localhost` that resolves elsewhere is not.

**Engine and state**

- Starting a transfer is allowed only from `queued` (`SlotOutcome::Started/Deferred/
  NotStartable`): a cancelled or paused record no longer comes back to life when a slot
  frees up. Deletion is refused while finalization holds the record.
- Retries inherit `destination` and `batch_id`, and the reuse key matches `begin_or_reuse`
  (trimmed user/path plus destination).
- `restore_pending` no longer resumes paused downloads after a restart; `queue_position`
  is cleared on pause and cancel; `PercentComplete` is clamped to 100.
- `peer_rank` uses one scale (unknown speed is a named constant, not zero), the corrupt
  penalty is a share rather than a count, and a newcomer now gets the same Laplace prior.
- `classify_download_error` recognises `timed out` (os error 110, reqwest) and lowercases
  Cyrillic; a filename containing `state` no longer becomes `persistence`.
- `noticed`/`finalizing` are cleaned on record removal and trimming; deleting the
  successful retry allows downloading the track again.
- `normalize_destination` is idempotent (found by fuzzing): a destination like
  `.␌␌␌\␌k:-` used to produce `k:-`, which the same function rejected on the next pass.

**v0 API**

- `options: null` answers 500 (as slskd) while a missing `options` is a valid order landing
  in the v0 root; an empty `destination` is no longer a 400.
- `Queued, Locally` / `Queued, Remotely` / `InProgress` reflect reality: the local slot
  wait and the peer's queue were swapped.

**Tooling**

- Coverage gate in CI (`cargo-llvm-cov`, floor 58 %, currently 62.1 % of `src/` lines).
- `cargo-fuzz` targets for `state.json`, `webhook-outbox.json`, `destination` and base32,
  run nightly.
- Nightly queue soak test (slots, history trimming, restart, RSS) and an `unsafe` audit
  requiring a SAFETY comment on every block (budget 19).

## 0.12.15

**Webhooks**

- Events are queued on disk (`<state_dir>/webhook-outbox.json`) before the first attempt; an
  undelivered event survives a restart and is re-sent once at startup (7 days / 5000 records cap).
  Delivery is now at-least-once — deduplicate on `id` + `status`, see `docs/webhooks.md`.
- The response status line is read to `\r\n` (bounded, 5 s) and interim `1xx` answers are skipped. A
  single 64-byte `read()` used to report code `20` or `0` for a fragmented reply, which retried an
  already-delivered event.

**Engine**

- The live (SSE) search has an absolute deadline (`budget + 10 s`): if the runner thread dies without
  setting `done`, the stream closes with `search_failed` instead of holding a live-search slot forever.
- Folder orders start one file per engine pass instead of the whole album inside one pass, so a slow
  peer no longer stalls the download queue, the stall watchdog and cancellation for the length of the
  order.
- Searches run in their own thread (max two at a time); reconnect cancels live searches instead of
  blocking on the client write lock; a watcher whose channel closes marks the transfer `failed` and
  frees its slot; the stall watchdog emits the terminal webhook exactly once.

**HTTP API**

- `DELETE /api/v0/transfers/downloads/{user}/{id}` honours `{user}`; `DELETE /api/downloads/{id}`
  answers `404 not_found`; `read_only` keys may order downloads and folder orders; `/api/settings`
  hides the default-password hint from API keys; batches are capped at 1000 files and the `409`
  carries `code` (`batch_exists` / `batch_registry_full`); the spec for `GET /api/downloads` and
  `GET /api/peers` documents the object they return.

**MCP adapter**

- Daemon-unreachable errors are recognised (`error.cause.code`), the status is checked before the body
  is parsed, unknown ids fail fast in `slskrd_wait`, an empty `user` is refused in `slskrd_download`,
  `slskrd_stats` takes `version` from `/api/status`, and the search window is capped at 60 s.

## 0.12.14

Fixes from the post-release audits of the MCP adapter, the REST layer and the engine.

**Engine**

- The download watcher no longer leaves a transfer `running` when its update channel closes (session
  loss): it becomes `failed` with a reason and releases its `max_active` slot, which used to stay taken
  forever with `transfer_timeout_seconds = 0`.
- The stall watchdog now emits the terminal webhook and `download.complete`; before, a watchdog-killed
  transfer was the only terminal outcome nobody was told about. A one-shot claim per record keeps the
  watcher from also sending a second identical event.
- Reconnect cancels live searches instead of blocking on the client write lock they hold for the whole
  SSE stream; the session recovers in seconds instead of after the search.
- Searches run in their own thread (at most two at a time) instead of inside the engine loop, which used
  to stand still for the whole search (up to 300 s with a large window).

**HTTP API**

- `DELETE /api/v0/transfers/downloads/{user}/{id}` honours `{user}`: any key could cancel another peer's
  transfer and, with `?remove=true`, delete its files.
- `DELETE /api/downloads/{id}` answers `404 not_found` for an unknown id, as the spec says; it used to
  return `409`, which reads as "not now" instead of "no such record".
- `POST /api/downloads` and `POST /api/users/{}/folder-order` accept `read_only` keys: the documented
  "reading and ordering downloads" role got `403`, so the default MCP key could not order anything.
- `/api/settings` no longer returns the "still the default password" hint to API keys (only to a live UI
  session); it told any automation that `admin/admin` works.
- A batch is capped at 1000 files (`400 batch_too_large` with `limit`); the request body ceiling allowed
  hundreds of thousands of records, which bloated `state.json` and the response.
- Batch `409` distinguishes `batch_exists` from `batch_registry_full` and is no longer a bare string.
- The spec for `GET /api/downloads` and `GET /api/peers` describes the object they return (with
  `total`/`returned`/`truncated`) instead of an array.

**MCP adapter**

- `failure()` reads `error.cause.code`, so `ECONNREFUSED`/`ENOTFOUND`/`ECONNRESET` become
  `daemon_unreachable` with a retry hint instead of `code:"error", retryable:false`.
- Status is checked before the body is parsed: axum's text/plain `422`/`404` no longer masquerades as
  `bad_response`, and the status plus the raw body survive.
- `slskrd_wait`: unknown ids fail immediately (`not_found`) instead of polling for the full timeout;
  `slskrd_download` refuses an empty `user` (the daemon would silently switch to autopick, ignoring `size`);
  `slskrd_stats` takes `version`/`degraded` from `/api/status`; the search window is capped at 60 s.

## 0.12.13

Security hardening after the v3-B (auth) and v3-C (v0 staging) review rounds.

**Web authentication**

- `argon2` and the credential-file `fsync` no longer run under the state lock that every cookie
  request takes: `init_totp`, `confirm_totp`, `disable_totp` and the TOTP login path now capture a
  snapshot, hash outside, then publish. Previously a single password attempt stalled the whole API.
- Code use is applied to a copy of the stored record: a failed durable write can no longer burn a
  backup code or advance `totp_last_step` in memory while the file still holds the old value.
- `disable_totp` now consumes the code the same way login does (step advance / backup-code removal):
  a code observed during login can no longer turn the second factor off inside the ±1 window.
- `confirm_totp` goes through the same `check_code` path as login (so "123 456" works, the secret
  length is validated) and records the accepted step, so the confirming code cannot be replayed for
  a session.
- A request without a code (the first step of the two-step login form) refunds its pre-registered
  failure: the pre-registration that stops parallel argon2 bursts stays, but an unverified request
  no longer consumes the owner's five attempts.
- Concurrent expensive checks are capped (`MAX_CONCURRENT_HASHES`); one login with a 10-character
  "code" used to cost up to 11 argon2 hashes with no ceiling.
- Credential writers (daemon and `slskrd reset-password`) serialise through an interprocess `flock`
  on `<state_dir>/web_auth.lock`, so an emergency reset can no longer be silently overwritten by a
  password change verified against the old secret. A failed directory `fsync` is now an error
  instead of a warning — the alternative was a password change reported as saved and lost on power
  loss, which would make a missing `web_auth.json` look like a first run (`admin`/`admin`).
- Sign-in throttling keys on the canonical address: IPv4 clients on a dual-stack listener used to
  collapse into `::`, sharing one bucket and blocking the owner. Expired pauses are pruned on every
  registration and eviction picks the pause closest to expiry.
- All `Cookie` headers and duplicate names are checked (HTTP/2 may split them); a planted
  same-named cookie can no longer shadow the real session, and logout ends every valid one.
- The session cookie is marked `Secure` when the request arrived over the HTTPS listener — the flag
  follows the transport, so the plain-HTTP listener keeps working.
- TOTP core: HMAC from `ring`, canonical `base32` only (padding at the tail, zero spare bits),
  `digits` guarded in `hotp` (10^10 does not fit `u32`).

**v0 staging**

- The landing walks `destination` with `openat`/`mkdirat` + `O_NOFOLLOW` from a root descriptor and
  publishes with `renameat2(RENAME_NOREPLACE)` (`linkat` as fallback): a symlink planted inside the
  client-writable tree can no longer become the write or `chmod` target, directories are never
  created outside the root, and no empty or half-written file ever appears under the final name.
- Directories are `0755` and the file `0644`, owned by the owner of the v0 root (the client) instead
  of world-writable `0777` with `root:root` files; legacy `0777` directories are repaired on the next
  landing.
- `destination` normalisation is idempotent (each component is trimmed), `ticks_copy` fits
  `NAME_MAX`, and the parent directory is `fsync`ed before the record is declared `succeeded`.
- A v0 enqueue without `destination` now means "root of v0" (like slskd), not "leave the file in the
  daemon's internal directory".

## 0.12.12

Durability review of `store.rs` + `partial_identity.rs` (four confirmed findings).

- History, queue and peer reputation are captured under **one** state lock
  (`State::full_snapshot()`). `save_state` used to call `persistence_snapshot()` and
  `peer_snapshot()` separately, so a committed generation could pair "download X still running"
  with a peer table that already recorded X's failure — the type's own "one coherent generation"
  contract was not upheld by its only producer.
- `Store::save(&[DownloadRecord])` is gone. It wrote a slice the caller had captured before the
  writer lock next to a queue read from disk (two different instants in one snapshot), it was never
  called from the daemon — only from tests — and as a "reset" it could never recover: with a
  corrupt `state.json` it re-entered the loader and failed forever.
- The pre-0.12 `downloads.json` / `pending.json` pair is now retired (renamed to `*.migrated`,
  contents kept) as soon as a canonical generation is committed. Before, the fallback stayed armed
  forever: losing `state.json` — an operator delete, a partial restore from a backup — silently
  resurrected the pre-migration queue and dropped the whole peer book, which is exactly what the
  "no silent fallback on canonical state" rule exists to prevent.
- The admission manifest is staged through a temp file named after the basename and any leftover
  is unlinked under the same per-basename lock before creation. The old name
  `.soulseek-identity-{pid}-{seq}.tmp` was reproducible across restarts (pid namespaces reuse
  pids), so a `SIGKILL` between create and `rename` could refuse that download with
  `durable admission: File exists` on every attempt until someone deleted the file by hand.

`docs/architecture.md` (Persistence) documents the retirement and the manual rollback.

## 0.12.11

Fourth review round, full admission path.

- A record that turns terminal (or paused) while the peer is being resolved no longer gets a live
  vendor transfer. The state is re-read before `client.download`, and the watcher exits when
  `update_active` refuses — previously the transfer ran with no owner: real concurrency above
  `max_active_downloads`, a file left in `transfer_dir`, and a second terminal event plus webhook
  for the same id.
- A vendor start failure goes through `fail_start` instead of writing `failed` directly, so a
  cancelled download stays cancelled instead of being reported as a peer failure — which the retry
  machinery would then treat as retryable.
- The "live paused" adoption now matches on the transfer directory, which carries the record id.
  Before, a stale paused entry belonging to a cancelled record could be adopted by a new record for
  the same peer+file, leaving it `running` at zero bytes forever while holding a slot.

## 0.12.10

Third review round (full admission path: `start_download_claimed`, `pump_queue`, state primitives).

- Re-enqueuing a paused download resumes it. `paused` is in the reuse set, but `pause` had already
  taken the record off the queue and released its slot, so the repeat request answered 202/201 with
  an id that could never progress — the client polled `paused` forever.
- A resumed record adopts `destination`/`batch_id`/`attribs` from the request that resumed it,
  filling only the empty fields. Without this, a repeat with a batch downloaded into the default
  directory while the client waited for its staging folder.
- Whitespace normalisation moved from the engine into the reuse-key comparison. Trimming the peer
  path in the engine broke the vendor key (`get_all_downloads`/`resume_download`/`remove_download`)
  for a real filename with a trailing space, which would silently drop a live paused watcher.
- `GET /api/v0/transfers/downloads/{user}/{id}` is scoped to the user in the path. Previously one
  id was enough to get another peer's transfer with 200, where slskd answers 404.

## 0.12.9

Findings from an external review of 0.12.6-0.12.8, verified against the code and against
slskd's sources rather than taken on trust.

- `GET /api/v0/events?after=<id>` — cursor paging. `offset` over an evicting ring is not a
  cursor: every `pop_front` shifts all indices, so a client paging `0..100`, `100..200` lost
  the records that got evicted in between. An evicted cursor replays from the start instead of
  silently skipping. `offset` remains, documented as unstable.
- Event publication happens under the ring lock. Previously `drop(records)` came before
  `send`, so two concurrent publishers could produce ring order [A, B] and channel order
  B, A — and `since(id)`, defined by ring position, then either lost A or delivered B twice.
- Reuse key includes the destination directory. Two batches staging the same peer file into
  different folders used to collapse into one record: the second client got `201` with an id
  whose file lands elsewhere.
- `user` and `remote_path` are trimmed where the reuse key is taken; validation trimmed but
  admission did not, so a trailing space produced a second transfer of the same file.
- Test seam fixes (`transfer_test_seams`): no `true` for a park that did not happen, no
  counter underflow when `reset()` races a waking thread, `reset()` waits for `parked == 0`.
- `responses` is always present in search status and list responses — `[]` unless
  `includeResponses` is set. slskd's `WithoutResponses()` projects `Search` with its
  initialised empty list, and the client TypedDict marks the field required.

## 0.12.8

- `GET /api/events/stream` — the event log as Server-Sent Events (`data: <EventRecord>\n\n`).
  `?since=<id>` or `Last-Event-ID` replays what the ring still holds, so a reconnect loses
  nothing; a lagging subscriber skips the tail instead of dropping the stream; `: ping` every
  15 s keeps proxies from closing an idle connection.
- MCP: `slskrd_wait_for_download` blocks until the given downloads are terminal, with
  `timeout_seconds` (default 300, max 900). A timeout answers `status: "timeout"` with the
  current byte counts instead of an error, so an agent can decide to wait, cancel or retry.

## 0.12.7

- `GET /api/v0/events?offset&limit` — the slskd event log: an `EventRecord` array
  (`{timestamp, type, data, id}`, `data` is a JSON *string*) plus `X-Total-Count` with the total
  number of records; `offset < 0` and `limit <= 0` answer `400`. `GET /api/events` exposes the
  same log in our own API for agents. This was the last route aurral silently skipped.
- The log is a 1000-record ring inside `State` (not a process global) so several engines can
  live in one test binary without sharing counters. Published events: `DownloadFileComplete`
  (`succeeded`/`failed`) and `SoulseekClientConnected`/`Disconnected`.

## 0.12.6

- `GET /api/v0/searches/{id}?includeResponses=True` no longer answers `400`: the flag is parsed
  by us instead of serde's `bool`, which only accepts lowercase. ASP.NET binds it
  case-insensitively and .NET clients send `True` — Lidarr's Tubifarry indexer got a `400`
  instead of the responses it needs, so the fix from 0.12.5 never reached the client it was
  written for. Accepted as true: `true`, `True`, `TRUE`, `1`, `yes`, `on`.
- Tests: `tests/session_loss_live.rs` — a real socket break through a proxy (no test seam):
  drop noticed in ~515 ms, reconnect in ~356 ms, `session_drops` stays at 1, no false loss.

## 0.12.5

- `GET /api/v0/searches` — the list of searches (slskd's `Search[]`, without `responses`,
  ordered like slskd). Clients used to get `405` and show an empty list.
- `GET /api/v0/searches/{id}?includeResponses=true` embeds the `responses` array; the query
  key is accepted in camelCase and PascalCase, because ASP.NET binds it case-insensitively.
  This is what Lidarr's Tubifarry indexer needs: without it `SlskdIndexerParser` throws
  `NullReferenceException` and 78 real releases turn into `[]`.
- `DELETE /api/v0/transfers/downloads/all/completed` — clears terminal records only
  (`succeeded|failed|cancelled`); active transfers stay. slskd implements this as a soft
  delete and never touches files, so files stay on disk unless `?files=true` is passed
  explicitly (our extension, still bounded to `download_dir`).

## 0.12.4

- `POST /api/v0/users/{user}/directory`: `files[].filename` is the file name only, as the peer
  reports it. soularr (and `slskd_api`) prepends the directory itself
  (`soularr.py:700`), so the full path we returned doubled into
  `music\Bola\Soup\music\Bola\Soup\01.flac`, transfers ended as `Completed, Errored` and
  soularr concluded "did not report N of N enqueued files". The directory stays in `name`.

## 0.12.3

- `POST /api/v0/users/{user}/directory` now answers inside a fixed budget
  (`LISTING_BUDGET_CAP = 20 s`, also passed down to the engine as
  `browse_within` / `folder_contents_within`). The first try is `folder_contents`
  (peer code 36: one directory per round-trip), the full `browse` is only a fallback.
  Exceeding the budget answers `503 {"code":"directory_timeout","retryable":true}`.
  Why it matters: soularr's client waits 60 s and aborted with `ReadTimeout`, marking
  peers "broken" before they could be used (see `docs/compat-matrix.md`).
- Compatibility matrix extended with two more real consumers: **aurral** (12 routes
  verified, 4 silently degraded) and **Tubifarry** (plugin loads, indexer test passes,
  full cycle blocked by Lidarr's own metadata 403).

## 0.12.2

- Two routes that the `slskd_api` 0.2.4 client (used by soularr) calls and we answered `404`:
  - `GET /api/v0/application/version` — a bare JSON string as slskd returns. Until our own
    version reaches the route-shape floor (`0.22.3`) it reports that floor, because clients
    branch on `slskd_version_check("0.22.2")` to decide whether `users/{u}/directory` is a
    list or a single object. Own version stays in `/api/v0/application`.
  - `POST /api/v0/users/{username}/directory` `{"directory": "…"}` — one directory of a peer
    in slskd's `Directory` shape (`name`, `fileCount`, `files[]` with full backslash paths,
    `extension`, `code`, `isLocked`, `attributeCount`, `attributes` pairs). Served from the
    existing browse path, banned peer answers `404` like slskd.

## 0.12.1

- **slskd compatibility gap closed:** `POST /api/v0/transfers/downloads/{username}` — the
  obsolete route soularr actually calls through `slskd_api.transfers.enqueue`. Body is a bare
  array `[{"filename","size"}]` like slskd's `IEnumerable<QueueDownloadRequest>`; answer is
  `201 {"enqueued":[…],"failed":[…]}`. Before this, soularr's native enqueue got `405` and
  needed a rewrite shim (see `docs/compat-matrix.md`).
- `GET /api/v0/transfers/downloads/{username}` returns one `UserResponse` object
  (`{username, directories}`) as slskd does, not a list of groups; directories carry
  `fileCount`. The list form stays on `GET /api/v0/transfers/downloads`.
- `read_only` API keys may enqueue per-user downloads (same class of action as batches).
- Dependency audit: 134 → 130 packages in `Cargo.lock`, no new crates, no upgrades —
  unused features dropped (`rustls/logging`, `toml` parse-only, `tracing` without
  attributes/log bridge, `argon2` without `rand`).
- CI now gates three road-map budgets: release binary ≤ 6 MiB, ≤ 140 packages in
  `Cargo.lock`, and startup to `/api/status` ≤ 1 s (measured ~270–390 ms).
- Tests: ENOSPC on every write stage, and resume after `SIGKILL` (queue, pause, partial
  file) are pinned by integration tests.

## 0.12.0

- History writes no longer cost O(n²): retry families are looked up through a
  reverse edge index instead of scanning the whole history on every record
  (10 000 records: 95 ms in a debug build, per-record cost flat; was 4 000 = 20.8 s).
  `trim_history` and `save_state` also stop re-normalising families when there is
  nothing to normalise (trim of 8 000 records: 787 ms → 68 ms).
- `docs/openapi.json`: OpenAPI 3.1 description of all 52 routes (60 path+method
  pairs, 13 of them `/api/v0`), with a CI job that fails when a route is added
  without the spec or when `info.version` diverges from `Cargo.toml`.
- Idempotency of repeat downloads is pinned by tests: an active/queued/paused
  record is reused (same id, progress kept), terminal outcomes start a new one.
  `batchId` of a reused record stays unchanged — same as slskd, which answers
  "Skipped: Already in progress" and never rewrites existing records.
- `tests/queue_budget.rs`: the history-write budget is a real gate (per-record
  cost must not grow with history) instead of an absolute millisecond number
  that depended on the build profile.

## 0.10.3

- Request body limit: 2 MiB. A JSON body is parsed into memory whole, so one
  oversized request could take the daemon down.
- HSTS (`max-age=15552000`) on every response: ignored over plain HTTP,
  remembered behind TLS.
- `/api/metrics` carries `slskrd_mcp_tool_calls_total` and
  `slskrd_mcp_tool_errors_total` per MCP tool; a dead tool is an absent series.

## 0.10.2

- `POST /api/mcp/calls` and `GET /api/mcp/calls`: the MCP adapter reports every
  tool call, the daemon keeps per-tool counters (calls, errors, last use). The
  point is measurability — tools nobody calls are visible instead of assumed.
  Counters live with the process, like `session_drops`.
- `slskrd-mcp` 0.10.2 (tracks the daemon release) reports calls best-effort: an
  unreachable daemon never breaks the tool itself.

## 0.10.1

Security review of 0.10.0 (independent model, two rounds). No new features.

- Fixed: `https_bind` outside loopback without any key passed the "no unauthenticated
  exposure" guard, which only looked at `http_bind`.
- Fixed: `POST /api/login` exchanged the administrator machine key for a session, so a
  leaked key still reached session-only operations (credential change, key reveal,
  rotation). The exchange is gone from the API and the UI.
- Fixed: an unreadable or corrupt `web_auth.json` was treated as a first run and silently
  re-enabled `admin/admin`. Only a missing file is a first run now; anything else refuses
  startup, and a file that breaks at runtime denies sign-in until repaired.
- Fixed: `slskrd reset-password` left the running daemon on the old hash, so the old
  password kept working. Credentials are re-read when the file changes; a reset also
  revokes live sessions.
- Fixed: sign-in throttling had a global counter that never decayed (five wrong passwords
  from anywhere locked the owner out indefinitely) and an unbounded per-address map.
  Throttling is per address, pruned, with a hard cap and oldest-first eviction.
- Fixed: Argon2 verification and credential file writes ran under the auth mutex, so login
  bursts stalled every cookie-authenticated request. Hashing and the write are outside it.
- Fixed: keys with `cidr` answered 401 on every handler because the second-line check lost
  the peer address; the gate remains the place where the network is enforced.
- Fixed: a password of eight spaces passed the policy.
- Fixed: constant-time comparison truncated the length difference to one byte, so a
  password padded with 256 NUL bytes compared equal.
- Fixed: `api_key_set` in `/api/settings` ignored a rotated key; `/api/session` told
  anonymous clients that the default password was active.
- Fixed: rotation reported success when the in-memory swap failed; a poisoned key lock
  failed open; TLS listener bind errors were logged while the daemon kept serving plain
  HTTP; secret temp files could inherit a stale 0644 mode.
- Tests: positive CIDR case, session-beats-read-only-key, key-cannot-mint-session,
  session-only 403s, rotation kills the old key, corrupt/removed credentials file, reset
  without restart, NUL padding, duplicate and colliding keys, exposed https bind.

## 0.10.0 — 2026-12-22

- **API key roles.** Extra machine keys can be declared in the TOML with
  `role = "read_only" | "administrator"` and an optional `cidr`. `read_only` may read and
  order downloads but not delete, reorder the queue, ban peers or touch credentials.
- **Session-only administration.** Changing web credentials and revealing/rotating the API
  key now require the browser session; any API key gets `403 session_required`. A leaked
  machine token can no longer take over the web admin.
- Machine key count in Settings; CIDR validated at startup; tests for the role matrix.

## 0.9.1 — 2026-12-22

- Fixed `slskrd reset-password` exiting with code 2 on systemd hosts: the subcommand now
  reads only `state_dir` and never requires the Soulseek credentials that live in the
  service environment.

## 0.9.0 — 2026-12-22

- Optional HTTPS listener (`https_bind` + PEM `https_cert`/`https_key`, ring provider);
  missing certificates are a startup error.
- `slskrd reset-password <config>`: one-time password for `admin`, printed once.
- API key reveal/rotate from Settings (`/api/apikey`, `/api/apikey/rotate`), effective
  without a restart; the rotated key is stored in `<state_dir>/api_token` (0600).
- Changing the web password revokes other sessions.
- Per-IP login throttling on top of the global counter.
- Security headers on every response (CSP, `X-Frame-Options`, `nosniff`,
  `Referrer-Policy`, `no-store` on auth routes).
- CI: `cargo audit` job; `serde_json` bumped past three advisories.

## 0.8.1 — 2026-12-22

- A `web_username` without `web_password` no longer renames the built-in admin; it used to
  break password change with a misleading 401.

## 0.8.0 — 2026-12-22

- First sign-in with `admin`/`admin` and a Settings tab to change the pair
  (argon2id hash in `<state_dir>/web_auth.json`).
- Settings shows version, uptime, Soulseek login (without password), paths, ports and the
  API key state.
- Warning banner and log line while the default password is active.

## 0.7.1 — 2026-12-22

- Fixed: `SLSKRD_WEB_USERNAME`/`SLSKRD_WEB_PASSWORD` were not read by the config loader.

## 0.7.0 — 2026-12-22

- Web sign-in moved to config/env credentials, slskd-style; the first-run wizard and
  `/api/setup` were removed. A missing password still produced a generated one, so the page
  was never open.

## 0.6.1 — 2026-12-22

- The first-run wizard accepts an API key explicitly, so a clean browser can finish setup;
  a short Soulseek password is explained instead of a generic 400.

## 0.6.0 — 2026-12-22

- Web sign-in with cookie sessions (HttpOnly, SameSite=Strict, 30 days, in memory).
- `/api/session`, `/api/login`, `/api/logout`, `/api/setup`; the gate accepts Bearer **or**
  the session cookie, so Soulbeet and MCP keep working.
- RU/EN interface with browser-language default and instant switching; theme follows
  `prefers-color-scheme` with a manual override.
- One-time migration of the old `localStorage` token.

## 0.5.0 — 2026-12-19

- `GET /api/diagnostics`, extended `/api/stats` and `/api/metrics`, error classification,
  JSON log format, dev-data and latency timers.

## 0.4.0 – 0.4.2 — 2026-12-18

- First public releases: Soulseek daemon with HTTP API, downloads with auto-pick, queue
  priorities and pause/resume, peer reputation and bans, peer browsing, crash-aware
  persistence and resumable partials.
- slskd-compatible `/api/v0` subset used by Soulbeet; GHCR image and compose examples
  followed in the same series.
