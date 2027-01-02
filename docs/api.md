# HTTP API reference

Base URL: `http://127.0.0.1:5030` unless you changed `http_bind` (or the `https_bind`
with TLS). Errors carry `{"error": "<human text>", "code": "<machine code>"}`.
Not every answer is JSON: `GET /metrics` is Prometheus text, the search and event
streams are `text/event-stream`, and the `204` answers carry the status line alone —
the body is empty there. Version: 0.12.23.

Machine-readable contract: [`openapi.json`](openapi.json) — OpenAPI 3.1 for every route,
including the slskd-compatible `/api/v0` layer. CI (`OpenAPI drift`) fails when a route in
`src/api.rs` has no entry there, when a `.route(` call cannot be parsed, or when
`info.version` diverges from `Cargo.toml`. It compares **(path, method) pairs and the version
only** — request/response *schemas* are not verified, so a body shape can still drift; the
pair set and the version, however, cannot go stale silently.

## Authentication

Two kinds of credential, checked in this order:

1. `Authorization: Bearer <key>` or `X-API-Key: <key>` — machine key (primary
   administrator token or `[api_keys.*]` with its role).
2. Cookie `slskrd_session` (HttpOnly, SameSite=Strict) — issued by `POST /api/login`,
   carries administrator rights.

| Access | Routes |
| --- | --- |
| public | `GET /`, `GET /healthz`, `GET /api/session`, `POST /api/login`, `POST /api/logout` |
| session only (403 to any key) | `POST /api/credentials`, `GET /api/apikey`, `POST /api/apikey/rotate` |
| `read_only` key | every `GET` except `GET /api/apikey`, plus `POST /api/searches`, `/api/fetch`, `/api/downloads`, `/api/v0/searches`, `/api/v0/transfers/downloads/batches`, `/api/v0/transfers/downloads/{user}`, `/api/users/{name}/folder-order`, `/api/v0/users/{user}/directory`, `PUT`/`DELETE /api/v0/searches/{id}`, `DELETE /api/v0/transfers/downloads/{user}/{id}` |
| administrator | everything else |

A `read_only` key hitting a mutating route gets `403 forbidden_for_read_only_key` **before**
any session check: the gate decides the role first, the handler only afterwards. So
`POST /api/credentials` with a `read_only` key answers `forbidden_for_read_only_key`, not
`session_required` — the session rule applies to administrator keys (and to `GET /api/apikey`,
which the gate lets through and the handler refuses).
When no key is configured at all (loopback development), the gate is open — that is the
documented "local owner" mode, refused for non-loopback binds.

## Session and web administration

| Method | Path | Purpose |
| --- | --- | --- |
| POST | `/api/login` | `{username, password, code?}` → `204` + cookie. `code` is the TOTP step when the second factor is on; without it the answer is `401 totp_required` whatever the password is. No API-key exchange: machine keys cannot mint a session |
| POST | `/api/logout` | `204`, clears the cookie and drops the session |
| GET | `/api/session` | `{authenticated, username, suggested_username, default_password, totp_enabled}` |
| POST | `/api/totp/init` | session only: `{secret, uri}` — base32 secret and an `otpauth://` URI. The UI shows **no QR picture** (its CSP forbids external images): paste the secret into the authenticator or open the link on the phone |
| POST | `/api/totp/confirm` | session only: `{code}` → `{ok, backup_codes}` — binds the secret and shows ten one-time codes |
| POST | `/api/totp/disable` | session only: `{code}` → `204` — a live TOTP or backup code is required |
| GET | `/api/settings` | version, uptime, Soulseek login (no password), dirs, ports, `api_key_set`, `machine_keys`, `default_password` |
| POST | `/api/credentials` | `{current_password, username, password}` → `204`; revokes other sessions |
| GET | `/api/apikey` | `{apiKey}` — the primary key, revealed to the session |
| POST | `/api/apikey/rotate` | issues a new primary key, writes `<state_dir>/api_token`, old one dies |

`POST /api/login` answers `429 login_throttled` with `retry_after` after repeated failures,
`401 bad_credentials` on a wrong pair.

## Status and diagnostics

| Method | Path | Purpose |
| --- | --- | --- |
| GET | `/api/status` | version, uptime, active/pending/total, `last_error`, persistence degradation, and `webhook_outbox` — `{pending, durable, degraded, last_error, dropped}`: how many undelivered events wait, whether they are actually on disk, and how many were dropped by age or the entry cap |
| GET | `/api/stats` | counters: searches, transfers, bytes, peers, slots |
| GET | `/api/diagnostics` | failures by code, recent failures, top failing peers, search/session/persistence detail |
| GET | `/api/metrics` | Prometheus text format |
| GET | `/api/webhooks` | configured endpoints and outcomes, delivery attempts, receiver token flag, last deliveries (URL, outcome, HTTP code, attempts, time), process counters, and `outbox` (same durability block as `/api/status`; a failing write means events live in memory only). Delivery counters are cumulative and survive restarts (stored in `state.json`) |
| GET | `/api/events` | event log page (`?offset=0&limit=100`), same shape as `/api/v0/events` |
| GET | `/api/events/stream` | SSE: live events, `?since=<id>` / `Last-Event-ID` replays the ring tail |
| GET | `/api/config` | effective non-secret configuration |

## Downloads and queue

| Method | Path | Body / query | Purpose |
| --- | --- | --- | --- |
| GET | `/api/downloads` | `?limit=1..10000` | list, newest last (`created_at`, then id) |
| POST | `/api/downloads` | `{user, remotePath, size, attribs?}` | order one file |
| GET | `/api/downloads/{id}` | — | one record |
| DELETE | `/api/downloads/{id}` | — | cancel (`200` with `outcome`, or `already_finished`) |
| POST | `/api/downloads/{id}/retry` | — | retry with the next candidate peer |
| POST | `/api/downloads/{id}/pause` | — | pause, `.part` kept |
| POST | `/api/downloads/{id}/resume` | — | back to the queue |
| POST | `/api/downloads/{id}/priority` | `{priority: 0..9}` | higher starts earlier |
| POST | `/api/downloads/cancel` | `{id}` or `{ids:[…]}` | cancel without the path parameter |
| POST | `/api/downloads/delete` | `{ids:[…], files?}` or `{all:true, status?, files?}` | delete records; **`files` defaults to `false`** — deleting directories requires an explicit `files:true`, which removes the transfer directory `<track> [<id8>]` (v0 files under `v0_download_dir/<destination>` are NOT touched) |
| GET | `/api/queue` | — | pending order with priorities |
| POST | `/api/queue/reorder` | `{ids:[…]}` | full reorder inside the queue |

## Search and peer libraries

| Method | Path | Body / query | Purpose |
| --- | --- | --- | --- |
| POST | `/api/searches` | `{query, limit?, dedupe?, lossless_only?, free_slot_only?, timeout_seconds?}` | blocking search; `limit` (1..`MAX_SEARCH_LIMIT`) trims and ranks server-side. The answer carries `matched_after_filters` and `truncated` alongside the hits — read them instead of guessing why the list is short |
| GET | `/api/searches/stream` | `?query=…&limit=…&dedupe=…&lossless_only=…` | SSE: `results` events then `done`; max 4 concurrent |
| POST | `/api/fetch` | `{query, lossless?, wait_seconds?}` | search and order the best match in one call |
| GET | `/api/users/{name}/folders` | `?folder=…` | browse a peer's shares |
| GET | `/api/users/{name}/folders/contents` | `?folder=…` | files in one folder |
| POST | `/api/users/{name}/folder-order` | `{folder}` | queue a whole folder |
| GET | `/api/peers` | `?limit=…&banned_only=…` | peer reputation |
| GET | `/api/peers/{user}` | — | one peer |
| POST/DELETE | `/api/peers/{user}/ban` | `{reason}` | ban / unban |

Silent peers produce `503 browse_failed`, `folder_contents_failed` or `folder_order_failed`
with `retryable: true`.

## Uploads (our side of the network)

| Method | Path | Purpose |
| --- | --- | --- |
| GET | `/api/uploads` | who downloads from us, queue positions, speed |
| DELETE | `/api/uploads?username=…&filename=…&remove=true` | cancel an upload; `remove=true` drops the record |

## slskd-compatible layer (`/api/v0`)

The subset Soulbeet needs. Same auth as `/api/*` (key or session), same key.

Request keys here are **case-insensitive**, as in slskd (ASP.NET Core binds JSON that
way): `{"SearchText": …}`, `{"Filename": …, "Size": …}` and `{"Files": …, "Options":
{"Destination": …}}` are accepted exactly like their camelCase spellings. Only the first
letter is lowered (`SearchText` → `searchText`), so `apiKey` keeps its shape. Our own
`/api/*` stays strict: there the keys must be camelCase as documented.

| Method | Path | Purpose |
| --- | --- | --- |
| GET | `/api/v0/session` | `{id, loggedIn}` (always logged in when authorized) |
| GET | `/api/v0/application` | version and server info |
| GET | `/api/v0/application/version` | bare JSON string, as slskd: the `/api/v0` shape version (≥ `0.22.3`, so `slskd_api`/soularr picks the list branch); own slskrd version stays in `/api/v0/application` |
| GET | `/api/v0/options` | options object |
| GET | `/api/v0/events` | event log as slskd `EventRecord[]`: `?offset=0&limit=100`, total records in the `X-Total-Count` header, `400` when `offset < 0` or `limit <= 0` |
| GET | `/api/v0/files/downloads/directories` | staging directories under `v0_download_dir` |
| POST | `/api/v0/searches` | `{id, searchText}` → create search |
| GET | `/api/v0/searches` | all searches as slskd `Search[]` (`id, searchText, state, fileCount, responseCount, createdAt, startedAt, endedAt, isComplete`); no `responses` — as slskd's `ListAsync` (`WithoutResponses()`) |
| GET/PUT/DELETE | `/api/v0/searches/{id}` | status / stop / delete; stop and delete are allowed for a `read_only` key (a client stops and cleans up its own searches); `?includeResponses=true` embeds the `responses` array (same objects as `/responses`), off by default so polling stays small |
| GET | `/api/v0/searches/{id}/responses` | `{id, responses:[{username, files:[…], queueLength, lockedFileCount}]}` |
| GET | `/api/v0/transfers/downloads` | all downloads grouped by user |
| POST | `/api/v0/transfers/downloads/batches` | order a batch (`{id, files}`) — allowed for `read_only` |
| POST | `/api/v0/transfers/downloads/{user}` | order files from one peer — slskd body is a bare `[{filename,size}]`; answers `201 {enqueued, failed}`; allowed for `read_only` |
| GET | `/api/v0/transfers/downloads/{user}` | one peer's downloads as `{username, directories:[{directory, fileCount, files}]}` (`404` if none) |
| DELETE | `/api/v0/transfers/downloads/all/completed` | slskd "clear completed": `204`, removes only terminal records (`succeeded`/`failed`/`cancelled`); active ones and files stay — `?files=true` is our extension that also deletes the transfer directory `<track> [<id8>]` |
| GET/DELETE | `/api/v0/transfers/downloads/{user}/{id}` | one transfer / cancel it; cancel is allowed for a `read_only` key (a client cancels its own download) |
| GET | `/api/v0/transfers/downloads/{user}/{id}/position` | remote queue position |
| GET | `/api/v0/users/{name}/status` | `Online` / `Away` / `Offline` via the network |
| GET | `/api/v0/users/{name}/browse` | the peer's whole listing as slskd's `UserRootDir`: `{directories:[{name, fileCount, files}], directoryCount, lockedDirectories, lockedDirectoryCount}` — an object, not a bare array, because `slskd_api.users.browse()` parses it that way; `404` if blacklisted, `503 browse_failed` (`retryable`) if the peer does not answer |
| GET | `/api/v0/users/{name}/browse/status` | as in slskd: `404` when no browse is in progress (progress is not tracked) |
| POST | `/api/v0/users/{user}/directory` | `{directory}` → `[{name, fileCount, files:[{filename, size, code, extension, attributes}]}]` as `slskd_api.users.directory()` expects; `404` if the peer is blacklisted, `503 directory_unavailable` if the peer returns no listing, `503 directory_timeout` (`retryable`) if the peer does not answer within the budget (`browse_timeout_seconds`, capped at 20 s — below the 60 s `slskd_api` client timeout) |

Batched files land in `<v0_download_dir>/<destination>/<basename>`, so the client mounts
`v0_download_dir` as its `DOWNLOAD_PATH` (see `examples/compose.soulbeet.yaml`).

### Events (`/api/v0/events`)

One `EventRecord` per line of the log, exactly as slskd serializes it
(`src/slskd/Events/Types/EventRecord.cs`):

```json
{"timestamp":"2026-12-26T10:11:12.345Z","type":"DownloadFileComplete",
 "data":"{\"username\":\"peer\",\"filename\":\"Music/a.flac\",\"size\":8388608,\"state\":\"succeeded\"}",
 "id":"0d0f4c1e-6f5e-4b0f-9d7e-5c3b2a1f0e9d"}
```

`data` is a **JSON string**, not a nested object: slskd stores `JsonNode.ToJsonString()` and
clients parse it a second time. Service fields (`id`, `timestamp`, `type`, `data`) are stripped
from the body, keys inside `data` are camelCase. Types currently published:
`DownloadFileComplete` (file reached `succeeded` or `failed`; `state` carries which) and
`SoulseekClientDisconnected` / `SoulseekClientConnected` (session lost / restored, with
`message`). The journal is process-wide and bounded: a 1000-record ring, oldest evicted first,
so `X-Total-Count` never exceeds 1000 and the daemon's memory does not grow with uptime.

### Live events (`/api/events/stream`, our API only)

`GET /api/events/stream` is the same journal as Server-Sent Events; slskd has no SSE, so
`/api/v0/*` is untouched. Each frame is exactly `data: <json EventRecord>` followed by a blank
line, so a client parses the payload with the same code as a page item. `?since=<id>` (or the
`Last-Event-ID` header an `EventSource` sends on reconnect) first replays everything newer than
that record from the ring and then continues with live events; an unknown or already-evicted id
returns the whole ring, so a reconnect is at-least-once rather than lossy. A subscriber that
falls more than 256 records behind gets `RecvError::Lagged`, skips the gap and keeps streaming.
A `: ping` comment every 15 s keeps proxies from closing an idle connection; dropping the
connection on the client side ends the stream (the stream task lives in the response body, no
spawned tasks to leak).

## Error codes

Generated from `src/api.rs` (53 distinct values, plus the `directory_timeout` /
`directory_unavailable` / `no_candidates` branches built from a variable):

`aborted`, `already_paused`, `bad_credentials`, `bad_current_password`, `bad_request`,
`bad_totp_code`, `batch_too_large`, `browse_failed`, `cancelled`, `credentials_required`,
`delete_failed`, `directory_timeout`, `directory_unavailable`, `duplicate_id`,
`enqueue_failed`, `folder_contents_failed`, `folder_order_failed`,
`forbidden_for_read_only_key`, `internal`, `invalid_filename`, `invalid_id`, `invalid_json`,
`invalid_priority`, `invalid_request`, `listing_failed`, `login_throttled`, `no_audio_files`,
`no_candidates`, `not_failed`, `not_found`, `not_pausable`, `not_paused`, `password_too_short`,
`pause_failed`, `peer_ban_failed`, `peer_unban_failed`, `persist_failed`,
`persistence_failed`, `priority_failed`, `queue_mismatch`, `removed`, `reorder_failed`,
`resume_failed`, `search_failed`, `session_required`, `text_too_long`,
`too_many_live_searches`, `totp_required`, `totp_storage`, `totp_throttled`,
`transfer_failed`, `unauthorized`, `unknown_id`, `unsupported_media_type`,
`uploads_unavailable`, `username_required`.

There is **no `fetch_failed`**: a failed fetch answers `search_failed`, `transfer_failed` or
`no_candidates` depending on the stage. `rate_limited`, `timeout` and `daemon_unreachable` are
**MCP adapter** codes (`mcp/src/index.ts`), not API codes — see `docs/agent-guide.md`.

Statuses: `400` validation, `401` missing/bad credential, `403` role or session rule,
`404` unknown id/user, `409` conflict, `422` malformed body, `429` throttling or search
limit, `503` retryable peer/persistence failure.

## Examples

```bash
# After `POST /api/apikey/rotate` the daemon writes the new key to `<state_dir>/api_token`;
# during install it also lands in /etc/slskrd/env. /root/.slskrd_api_token is NOT a path the
# daemon reads — it is only a convenience copy some hosts keep.
KEY=$(cat /var/lib/slskrd/api_token 2>/dev/null || grep -o 'SLSKRD_API_TOKEN=.*' /etc/slskrd/env | cut -d= -f2)

# health, status
curl -s localhost:5030/healthz
curl -s -H "X-API-Key: $KEY" localhost:5030/api/status

# sign in and reuse the cookie
curl -s -c /tmp/cj -X POST -H 'content-type: application/json' \
     -d '{"username":"admin","password":"admin"}' localhost:5030/api/login
curl -s -b /tmp/cj localhost:5030/api/settings

# one-off download
curl -s -H "X-API-Key: $KEY" -X POST -H 'content-type: application/json' \
     -d '{"user":"peer","remotePath":"Music/Artist/Album/01.flac","size":35000000}' \
     localhost:5030/api/downloads

# live search (SSE)
curl -sN -H "X-API-Key: $KEY" \
     'localhost:5030/api/searches/stream?query=album&limit=50&dedupe=true&lossless_only=true'
```

The MCP adapter (`mcp/`) wraps the same operations for agents; `docs/agent-guide.md`
maps them to workflows.
