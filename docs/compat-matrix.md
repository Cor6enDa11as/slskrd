# Compatibility matrix — real consumers against `/api/v0`

A contract is only as good as the consumer that exercises it. This page records runs of
actual slskd clients against `slskrd`'s slskd-compatible layer, with the raw response codes
and counts, so "compatible" is a measurement rather than a claim.

Run 2026-12-25 against **slskrd 0.12.0** (prod instance, DietPi, `127.0.0.1:5030`) with
**soularr** (image `mrusse08/soularr:latest`, unmodified upstream code) driven by a real
**Lidarr** (`lscr.io/linuxserver/lidarr:latest`) in the same compose project. A logging
proxy on `127.0.0.1:5031` recorded every request the client made.

## Matrix

| Consumer | Scenario | Endpoint | Result |
| --- | --- | --- | --- |
| soularr | start a search | `POST /api/v0/searches` | **201**, `id` returned |
| soularr | poll search state | `GET /api/v0/searches/{id}` | **200**, `InProgress` → `Completed, TimedOut` |
| soularr | read results | `GET /api/v0/searches/{id}/responses` | **200**, list of responses: **84 responses / 816 files** |
| soularr | drop the search | `DELETE /api/v0/searches/{id}` | **204** |
| soularr | peer presence | `GET /api/v0/users/{name}/status` | **200**, `{"presence":"Away"}` |
| soularr | browse a peer | `GET /api/v0/users/{name}/folders` | **200**, 10 files in the album folder |
| soularr | **enqueue files (native route)** | `POST /api/v0/transfers/downloads/{user}` | ❌ **405 Method Not Allowed** |
| soularr | enqueue files (batch route) | `POST /api/v0/transfers/downloads/batches` | **201**, body `{batch, failures}`, 10 transfers |
| soularr | poll transfers | `GET /api/v0/transfers/downloads` | **200**, 46 groups; `batchId`, `state`, `size` all present |
| soularr | per-user transfers | `GET /api/v0/transfers/downloads/{user}` | **200**, `[{username, directories:[{directory, files:[…]}]}]` |

### Downloads really complete

The ten files of the test album were ordered through the batch route and followed to a
terminal state: `Completed, Succeeded` for **10 of 10**, each record `bytes_downloaded`
equal to the vendor size, and every file present on disk with the same size:

```
succeeded  10217764 B  …/compat-test/Bola/Soup/01 - Glink.mp3
succeeded   9358239 B  …/compat-test/Bola/Soup/04 - Forcasa 1.mp3
succeeded   6947659 B  …/compat-test/Bola/Soup/05 - Forcasa 2.mp3
succeeded  11311149 B  …/compat-test/Bola/Soup/02 - Versivo.mp3
succeeded   8308111 B  …/compat-test/Bola/Soup/03 - W.I.K..mp3
succeeded   7792773 B  …/compat-test/Bola/Soup/06 - Forcasa 3.mp3
succeeded   9223241 B  …/compat-test/Bola/Soup/09 - Aguilla.mp3
succeeded  13711696 B  …/compat-test/Bola/Soup/08 - Amnion.mp3
succeeded  15285941 B  …/compat-test/Bola/Soup/10 - Whoblo.mp3
succeeded   8282410 B  …/compat-test/Bola/Soup/07 - Pendulus.mp3
```

Staging was honoured: files landed under the requested destination `compat-test/…` inside the
configured download root, exactly as a v0 client expects.

## Gaps

### `POST /api/v0/transfers/downloads/{username}` is not implemented (405)

soularr does not build URLs itself — it uses the generated `slskd_api` client and calls
`slskd.transfers.enqueue(username=…, files=…)`, which the client maps to a per-user POST:

```python
# slskd_api/apis/transfers.py
self.api_url + "/transfers/downloads/" + quote(username)    # body: {"files": [{"filename", "size"}]}
```

`soularr.py` line 599: `enqueue = slskd.transfers.enqueue(username=username, files=files)`.
`slskrd` exposes that path for `GET` only, so the call answers `405 Method Not Allowed`
(verified by hand: `curl -X POST …/api/v0/transfers/downloads/nobody` → **405**). A consumer
has two options: switch to `POST /api/v0/transfers/downloads/batches` (what this run used to
finish the downloads) or rewrite the request — a shim did exactly that for this matrix, which
is why the enqueue row above is split in two.

Fix path: implement the per-user POST as a thin adapter over the existing batch enqueue (one
batch id per request, `destination` from the body or the configured default). Until then,
"drop-in for soularr" is **not** true — only "soularr works after a one-line rewrite".

### Response shapes of the per-user listing — needs a spec check

The same client also had to adapt two shapes of `GET /api/v0/transfers/downloads/{user}`:
`slskd_api` expects one object (`{username, directories}`) while `slskrd` answers with a list
of groups, and it reads a file's state from `status.state` while `slskrd` sends `state`.
Both adaptations were small enough to make the run work, but they were written by the harness,
not verified against slskd's own OpenAPI — so treat them as **suspected** mismatches until
compared with the real spec (`slskd/docs/openapi`), and fix together with the 405 above.


## How the run was made

```yaml
# /root/compat-test/compose.yaml (trimmed)
services:
  lidarr:                       # real Lidarr: the source soularr reads from
    image: lscr.io/linuxserver/lidarr:latest
    ports: ["18686:8686"]
    volumes: ["./lidarr/config:/config", "./music:/music"]
  soularr:                      # unmodified upstream consumer
    image: mrusse08/soularr:latest
    network_mode: host          # slskrd listens on 127.0.0.1 only
    volumes: ["./soularr:/data"]
```

* Lidarr was configured through its REST API (root folder, quality profile, one artist,
  `RefreshArtist`), then soularr pointed at slskrd via `config.ini` (`host_url`,
  `api_key` from `/root/.slskrd_api_token`).
* A logging proxy recorded each request/response pair (`probe.out`); the same requests were
  replayed by hand with `curl` to confirm the codes without the proxy in the path.
* Downloads were ordered with `destination = compat-test` so the run could not touch the
  library.

### `remove=true` leaves succeeded files in place (deliberate)

`DELETE /api/v0/transfers/downloads/{user}/{id}?remove=true` removes the transfer record and,
for unfinished transfers, the partial files. A transfer that already **succeeded** keeps its
file in the staging directory — the code says so on purpose
(`src/api.rs`, `v0_cancel_download`): the client owns the staging volume and the deletion is
its job. Verified during the cleanup of this run: ten `succeeded` records were deleted with
`files: true`, the records disappeared, and the files stayed on disk.

If a consumer relies on slskd removing finished files through this call, it will leak disk
space. Decide before calling: either delete the file yourself, or use the file's path from
`GET /api/v0/transfers/downloads`.

## Limitations of this run

- **One consumer.** soularr only. Tubifarry (Lidarr plugin) and `aurral` are not covered yet.
- **Rewrite shim for enqueue.** Ten of ten downloads completed through the batch route; the
  native per-user route failed with 405, so soularr as-is would not have finished them.
- **File types.** The test album is MP3 — the run proves transport and staging, not the
  audio-quality policy (FLAC preference is enforced by `slskrd`'s own ranking, not by v0).
- **Not exercised:** uploads endpoints (consumers do not call them), `POST /api/v0/searches`
  throttling under load, and multi-user concurrency.
