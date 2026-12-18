# slskrd-mcp

MCP server that exposes [`slskrd`](../README.md) — a Soulseek download daemon — as
agent tools.

The server is a thin adapter: it holds no state, speaks MCP over stdio and calls the
daemon's HTTP API. Point it at a running daemon and an agent can search the network and
download files without implementing the protocol or polling logic.

## Tools

| Tool | What it does |
|---|---|
| `slskrd_search` | Best candidates only (10 by default), sorted by free slot and peer speed |
| `slskrd_search_live` | Same results via `/api/searches/stream` SSE; returns final snapshot plus how many partial updates arrived |
| `slskrd_fetch` | Find **and** download in one call; waits, or returns an id to poll |
| `slskrd_download` | Download a specific peer/path you picked yourself |
| `slskrd_download_status` | State, bytes, percentage, error for one download |
| `slskrd_downloads` | Recent downloads, optionally only the active ones |
| `slskrd_user_folders` | Every directory of the peer's browse listing (full tree, not only top level) with file counts and sizes |
| `slskrd_folder_contents` | Files of one folder: name, size, peer-declared bitrate/duration |
| `slskrd_download_folder` | Queue every audio file of one folder; answers ordered/already_active/failed counters |
| `slskrd_cancel` | Cancel a queued or running download |
| `slskrd_delete_downloads` | Delete finished records: `ids` or `all:true` (optionally by `status`), their directories removed unless `files:false` |
| `slskrd_retry` | Re-run a failed download by searching again and picking a different peer |
| `slskrd_stats` | Uptime, threads, memory, queue and history counters |

Every failure is `{ok:false, error, code, retryable}` — retry a `retryable` error, change
strategy otherwise.

## Configuration

| Variable | Default | Meaning |
|---|---|---|
| `SLSKRD_URL` | `http://127.0.0.1:5030` | Daemon HTTP endpoint |
| `SLSKRD_API_TOKEN` | — | Sent as `Authorization: Bearer` when the daemon requires one |

## Build

```bash
npm install
npm run build      # dist/index.js
node dist/index.js # speaks MCP over stdio
```

## Registration (example: Hermes Agent)

```yaml
mcp_servers:
  slskrd:
    command: node
    args: [/path/to/slskrd-mcp/dist/index.js]
    env:
      SLSKRD_URL: http://127.0.0.1:5030
      SLSKRD_API_TOKEN: ${SLSKRD_API_TOKEN}
    enabled: true
```

Any MCP client works the same way: it launches the command and talks JSON-RPC over stdio.

## Why `fetch` exists

A naive flow is search → parse thousands of rows → pick a peer → start → poll. That is
where agents burn context and hang. `slskrd_fetch` collapses it to one call and answers
`{state:"done", path, size}` — or `{state:"pending", id, next, poll_after_seconds}` if the
transfer outlived the wait.

## License

MIT.
