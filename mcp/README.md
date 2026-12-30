# slskrd-mcp

MCP server that exposes [`slskrd`](../README.md) — a Soulseek download daemon — as
agent tools.

The server is a thin adapter: it holds no state, speaks MCP over stdio and calls the
daemon's HTTP API. Point it at a running daemon and an agent can search the network and
download files without implementing the protocol or polling logic.

## Checking it against a real daemon

Unit tests and `tsc --noEmit` cannot see response shapes or error codes — several real
defects (403 for the `read_only` role, "peer did not answer" instead of 503, a lost id on a
slow `fetch`) compiled and type-checked cleanly. Run the smoke script against a live daemon:

```bash
export SLSKRD_URL=http://127.0.0.1:5030
export SLSKRD_API_TOKEN=$(cat /path/to/api_token)
python3 scripts/mcp-smoke.py                       # local build (mcp/dist/index.js)
python3 scripts/mcp-smoke.py --image ghcr.io/cor6enda11as/slskrd-mcp:latest
```

It checks discovery (23 tools), stats, search, the download list, unknown-id error shapes,
ordering the smallest hit, waiting for a terminal status and cancelling. The order is a real
transfer — delete the record afterwards if the library should not grow.

## Tools

`slskrd_search`, `slskrd_fetch`, `slskrd_download_status`, `slskrd_wait_for_download`,
`slskrd_downloads`, `slskrd_cancel`, `slskrd_user_folders`, `slskrd_folder_contents`,
`slskrd_peers` and `slskrd_stats` cover the normal agent loop. The remaining tools are for
finer control.

### Search and download

| Tool | What it does |
|---|---|
| `slskrd_search` | Best candidates only (10 by default), filtered/deduped/ranked before the cut |
| `slskrd_search_live` | Same results via `/api/searches/stream` SSE; returns final snapshot plus how many partial updates arrived |
| `slskrd_fetch` | Find **and** download in one call; waits, or returns an id to poll |
| `slskrd_download` | Download a specific peer/path you picked yourself (pass `size` too when you have it) |
| `slskrd_download_status` | State, bytes, percentage, error for one download |
| `slskrd_wait_for_download` | Block until `id`/`ids` finish (or `timeout_seconds`): `status: completed` or `timeout` with current states |
| `slskrd_downloads` | Recent downloads, optionally only the active ones |
| `slskrd_cancel` | Cancel a queued or running download |
| `slskrd_retry` | Re-run a failed download by searching again and picking a different peer |

### Peer folders

| Tool | What it does |
|---|---|
| `slskrd_user_folders` | Every directory of the peer's browse listing (full tree, not only top level) with file counts and sizes |
| `slskrd_folder_contents` | Files of one folder: name, size, peer-declared bitrate/duration |
| `slskrd_download_folder` | Queue every audio file of one folder; answers ordered/already_active/failed counters |

### Queue control and diagnostics

| Tool | What it does |
|---|---|
| `slskrd_queue` | Waiting downloads in FIFO order with priority and position |
| `slskrd_queue_reorder` | Set the pending queue order to exactly `ids` (full permutation) |
| `slskrd_pause` | Pause a queued/running download, keeping the partial file and freeing the slot |
| `slskrd_resume` | Return a paused download to the waiting queue under the same id |
| `slskrd_set_priority` | Set a download's queue priority `0..=9` (default 5) |
| `slskrd_stats` | Uptime, threads, memory, queue and history counters |
| `slskrd_peers` | Peer reputation book: attempts, failures, corrupt count, speed, ban state |
| `slskrd_peer_stats` | Statistics and ban status of one peer |

### Reputation and cleanup (use with care)

| Tool | What it does |
|---|---|
| `slskrd_ban_peer` | Ban a peer from autopick/retry and hide its files in search (reversible) |
| `slskrd_unban_peer` | Remove a peer from the ban list; history stays |
| `slskrd_delete_downloads` | Delete finished records: `ids` or `all:true` (optionally by `status`). Records only by default — pass `files:true` to remove their directories; queued/running transfers are refused |

Every failure is `{ok:false, error, code, retryable}` — retry a `retryable` error, change
strategy otherwise.

## Configuration

| Variable | Default | Meaning |
|---|---|---|
| `SLSKRD_URL` | `http://127.0.0.1:5030` | Daemon HTTP endpoint |
| `SLSKRD_API_TOKEN` | — | Sent as `Authorization: Bearer` when the daemon requires one |

## Install

Three ways, same adapter; pick the one that matches how the daemon is deployed.

**Docker** (daemon in a container or on the same host):

```bash
docker run -i --rm \
  -e SLSKRD_URL=http://127.0.0.1:5030 \
  -e SLSKRD_API_TOKEN="$(cat /var/lib/slskrd/api_token)" \
  ghcr.io/cor6enda11as/slskrd-mcp:latest
```

`-i` is required: MCP speaks JSON-RPC over stdio.

**Tarball from the GitHub release** (daemon installed as a binary/systemd unit):

```bash
gh release download v0.10.1 -R Cor6enDa11as/slskrd -p 'slskrd-mcp-*.tgz'
mkdir -p /opt/slskrd-mcp && tar -xzf slskrd-mcp-0.10.1.tgz -C /opt/slskrd-mcp
cd /opt/slskrd-mcp/package && npm install --omit=dev
node dist/index.js
```

**npm** (once the package is published):

```bash
npx -y slskrd-mcp
```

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
