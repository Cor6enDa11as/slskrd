# Agent guide — slskrd

This guide is for AI agents driving slskrd directly (HTTP API) or through the MCP
adapter ([mcp/README.md](../mcp/README.md)). It is a map of the intended workflow, not
a substitute for the API reference in [README.md](../README.md).

## One login, one daemon

slskrd is a single daemon for the Soulseek account. Do not start a second instance or
run one-off commands against the network outside it: a second login evicts the first.
Everything below goes through the running daemon's HTTP API.

## The short path: fetch

When the goal is «get this track», use `POST /api/fetch` (MCP: `slskrd_fetch`):

```json
{"query": "Korn Blind", "lossless": true, "wait_seconds": 30}
```

It searches, picks the best peer by free slot, speed and reputation, starts the
download and waits. Answers one of:

- `{"state":"done","path":"...","size":...}` — the file is on disk and verified;
- `{"state":"pending","id":"...","next":"...","poll_after_seconds":...}` — poll
  `GET /api/downloads/{id}` (MCP: `slskrd_download_status`) until terminal;
- `409 {"code":"no_candidates"|"fetch_failed"|"transfer_failed","retryable":...}` —
  `no_candidates` means changing the query is needed; `transfer_failed` carries the
  `id`; `slskrd_retry` picks another peer without repeating the network search.

Terminal states are **all three**: `Completed, Succeeded`, `Completed, Errored`,
`Completed, Cancelled`. Do not keep polling a cancelled transfer.

## The manual path: search → pick → download

1. `POST /api/searches` (MCP `slskrd_search`) returns the best candidates after
   filtering, dedupe and ranking; `limit` means «how many of the best», not «cut the
   first N». Read `matched_after_filters`/`truncated` to know what was left out.
2. To start one candidate: `POST /api/downloads` with `{"user","remotePath","size"}`
   (`size` matters: without it the length check is disabled and a truncated file can
   look complete). MCP: `slskrd_download`.
3. A whole album folder: `GET /api/users/{name}/folders` → `GET
   /api/users/{name}/folders/contents?folder=...` → `POST /api/users/{name}/folder-order`
   (MCP: `slskrd_user_folders`, `slskrd_folder_contents`, `slskrd_download_folder`).

## Errors are decisions

Every API error is `{error, code, retryable}` (MCP adds `ok:false`):

- `retryable:true` — wait and retry (`peer_overwhelmed`, `rate_limited`, `timeout`,
  `daemon_unreachable`, `429` with `Retry-After`).
- `retryable:false` — change strategy or stop (`no_candidates`, `bad_request`,
  `unauthorized`, `not_found`).

`/api/peers` exposes the reputation book: failed or corrupt peers are penalised and
banned peers are excluded from autopick, retry and search results.

## Soulbeet

Soulbeet drives the daemon through the slskd-compatible `/api/v0/*` layer with the same
`api_token` (`SLSKRD_API_TOKEN` in its compose file as `SLSKD_API_KEY`). Its MCP server
decides *what* to acquire; slskrd's MCP is the low-level way to search, fetch, inspect
peers and diagnostics. A ready-to-run stack is in
[examples/compose.soulbeet.yaml](../examples/compose.soulbeet.yaml).

## Machine-readable checks

- `GET /healthz` — unauthenticated liveness (`{"status":"ok"}`).
- `GET /api/status` — version, counts, last error, persistence state.
- `GET /api/diagnostics` — failure codes, recent failures, top failing peers.
- `GET /api/metrics` — Prometheus exposition.
