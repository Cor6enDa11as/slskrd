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
| soularr | browse a peer | `GET /api/users/{name}/folders` (our own route) | **200**, 10 files in the album folder |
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

## Status after the 0.12.0 run (updated 2026-12-29, slskrd 0.12.18)

The run above is a snapshot of **0.12.0**. Four of the gaps it found are closed; the table is
kept as-is on purpose, because a compatibility log that gets silently rewritten is worthless.

| Gap from the run | Today | Where |
| --- | --- | --- |
| `POST /api/v0/transfers/downloads/{user}` → 405 | **201**, per-user enqueue works |  |
| `GET .../downloads/{user}` returned a bare array | `{username, directories:[…]}` | `v0_user_downloads` |
| `files[].filename` carried the full path | file name only; the client joins it with the directory | `slskd_user_file` |
| `GET /api/v0/searches` and `?includeResponses=True` absent | both present (query name is case-sensitive on purpose: `includeResponses`) | `v0_searches` |
| Browse went through our own `/api/users/{name}/folders` | `GET /api/v0/users/{username}/browse` added — slskd's own route, slskd's own `Directory[]` shape | `v0_user_browse` |
| — | `POST .../downloads/{user}` answers `201 {enqueued, failed}`, as slskd does. Divergence: slskd throttles this route to one concurrent request with `429`; we do not throttle | `v0_enqueue_user` |

Still open, deliberately: `PUT /api/v0/shares` (managed-slskd mode only) and the chat/rooms
part of the API — see the summary at the bottom of this file.

## Gaps (as measured on 0.12.0)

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

## Run 3 — soularr with no shim at all (2026-12-26, slskrd 0.12.4)

The monitoring proxy and the request-rewriting shim are gone: the stock
`mrusse08/soularr:latest` image talks to the daemon directly, Lidarr is seeded from a SQL
fixture (its metadata backend is behind a 403), and the album is ordered for real.

```
Found match from user: gamepak for 10 tracks! Track attributes: flac
Average sequence match ratio: 0.887
POST /api/v0/transfers/downloads/gamepak                  → 201
GET  /api/v0/transfers/downloads/gamepak/{id}  ×10        → 200   (soularr tracks each file)
```

Result: **10 of 10 files downloaded** — 10 `.flac` written into the daemon's download
directory (468 MB total), records `completed/succeeded`, `did not report N of N enqueued
files` never printed. soularr's own monitor then waits for Lidarr to import, which is a
Lidarr-side step, not an API one.

Three defects were found and fixed by this run, in order:

| # | Symptom | Cause | Fix |
| --- | --- | --- | --- |
| 1 | `ReadTimeout` on `POST /users/{u}/directory`, peers marked broken | handler did `browse` then `folder_contents`, each with its own network timeout | 0.12.3: 20 s budget, `folder_contents` first, `503 directory_timeout` (PR #114) |
| 2 | `POST /transfers/downloads/{user}` → 405 | route existed for `GET` only | 0.12.1: route added, body is a bare array like slskd (PR #109) |
| 3 | `did not report 10 of 10 enqueued files`, transfers `Completed, Errored` with doubled paths | `files[].filename` was the full path; soularr prepends `file_dir` itself (`soularr.py:700`) | 0.12.4: leaf name only (PR #118) |

**Config note (not an API gap):** soularr's `[Slskd] download_dir` must point at the *same*
directory as the daemon's `download_dir`; in this run they differed, so soularr waited for
files it could not see while the daemon had already written them.

## Limitations of this run

- **Three consumers, all exercised.** soularr end-to-end (10/10 files, 0.12.4), aurral (12 routes,
  gaps closed in 0.12.5), Tubifarry indexer in Lidarr (196 releases, 0.12.6).
- **Rewrite shim for enqueue.** Ten of ten downloads completed through the batch route; the
  native per-user route failed with 405, so soularr as-is would not have finished them.
- **File types.** The test album is MP3 — the run proves transport and staging, not the
  audio-quality policy (FLAC preference is enforced by `slskrd`'s own ranking, not by v0).
- **Not exercised:** uploads endpoints (consumers do not call them), `POST /api/v0/searches`
  throttling under load, and multi-user concurrency.

## aurral (2026-12-25, slskrd 0.12.1–0.12.2; gaps revisited on 0.12.5)

[aurral](https://github.com/lklynet/aurral) is a full music server (own library, Subsonic
API, flows/playlists) that uses slskd as its downloader. Run: aurral image `:latest`
(v3.5.2) in its own compose project on DietPi, pointed at the prod daemon; a logging proxy
recorded traffic.

**What aurral itself sent** during the run: `GET /api/v0/application` and
`GET /api/v0/options` only — connection test and download-path read (both `200`,
`server.isLoggedIn` used, `directories.downloads` read). Search/enqueue live in the
playlist/"flows" download pipeline, which needs a populated library first; those contracts
were exercised with the exact request bodies aurral builds (`buildSearchRequestBody`,
`enqueueBatch`) instead of clicking through its UI.

| Endpoint aurral calls | Result |
| --- | --- |
| `GET /application` | **200** — `server.isLoggedIn`, `server.state`, version |
| `GET /options` | **200** — `directories.downloads` |
| `POST /searches` (`id`, `searchText`, `searchTimeout`) | **201**, `id` / `isComplete` / `responseCount` / `fileCount` |
| `GET /searches/{id}?includeResponses=true` | **200**, but **no `responses` array** — counts only; aurral falls back to the next route |
| `GET /searches/{id}/responses` | **200** — 497 responses / 6906 files; `files[].filename,size,bitRate,length,sampleRate,bitDepth,extension,hasFreeUploadSlot,queueLength,uploadSpeed` all present |
| `POST /transfers/downloads/{user}` | **201** `{"enqueued":[…],"failed":[]}` — works since 0.12.1 |
| `GET /transfers/downloads` | **200** — array of `{username, directories:[{directory,fileCount,files}]}` |
| `GET /transfers/downloads/{user}` | **200** — single object (fixed in 0.12.1) |
| `GET /transfers/downloads/{user}/{id}` | **200** — `state`, `size`, `bytesTransferred`, `placeInQueue` |
| `PUT /searches/{id}` (stop) | **204** |
| `DELETE /searches/{id}` | **204**, repeat answers `404` (same as slskd) |
| `DELETE /transfers/downloads/{user}/{id}?remove=true` | not exercised (destructive on real transfers) |

### What aurral has to work around (all silent)

Updated after 0.12.5 — three of the four gaps are closed:

| Missing route | Before 0.12.5 | Now | What aurral does |
| --- | --- | --- | --- |
| `GET /api/v0/searches` (list searches) | **405** | **200** — `Search[]` without `responses`, ordered by creation | receives the list instead of `[]` |
| `GET /searches/{id}?includeResponses=true` | counts only | **200** with the `responses` array (also accepts `IncludeResponses`); default stays counts-only | no extra round-trip to `/responses` |
| `DELETE /api/v0/transfers/downloads/all/completed` | **404** | **204** — clears terminal records only, files untouched unless `?files=true` (our extension) | "clear completed" works |
| `GET /api/v0/events` (event log) | **404** | **200** — `EventRecord[]` (0.12.7), `X-Total-Count`, `offset`/`limit`; `data` is a JSON string | `getEvents()` gets real records |
| `PUT /api/v0/shares` (managed shares) | **404** | **404** | only used in managed-slskd mode |

That was the last functional gap: since 0.12.7 aurral connects, searches, reads results and
their responses, enqueues, clears completed transfers **and reads the event log**. The only
route still absent is `PUT /api/v0/shares`, which aurral uses only in managed-slskd mode
(out of scope: we do not manage other people's shares).

### Notes

- `GET /searches/{id}?includeResponses=true` without the `responses` array costs aurral an
  extra round-trip to `/responses`; slskd embeds the array on that flag — worth matching.
- aurral sends `X-API-KEY`; `slskrd` accepts it (header names are case-insensitive and the
  gate reads `X-Api-Key`).

## Tubifarry (2026-12-26, slskrd 0.12.6 — indexer path works)

[Tubifarry](https://github.com/TypNull/Tubifarry) is a Lidarr plugin (C#, `2.4.0.1 develop`)
that turns slskd into a Lidarr **indexer + download client** (`SlskdIndexer`,
`SlskdDownloadManager`).

Run 1 (2026-12-25, 0.12.2) established that the plugin loads and that the indexer connection
test passes; the album search itself was blocked by Lidarr's metadata backend
(`api.lidarr.audio` → **403 Cloudflare**), so nothing behind the indexer was exercised.

Runs 2 and 3 used a SQL fixture instead of the metadata backend (`/root/work/harness3/lidarr-fixture.sql`,
one wanted album, tracks named like the real files, `Label`/`Country` as JSON arrays) and got
all the way to a real interactive search:

| Step | 0.12.5 (before) | 0.12.6 (now) |
| --- | --- | --- |
| Plugin loaded, `GET /api/v1/plugin` | yes, `Tubifarry 2.4.0.1` | yes |
| Indexer created, `POST /api/v1/indexer` | **201** | **201** |
| Indexer test, `POST /api/v1/indexer/test` | **200** | **200** |
| Search through `slskrd` | works: `searchCompleted`, `responseCount=81`, `fileCount=780` | works |
| `GET /api/v0/searches/{id}?includeResponses=True` (what the parser calls) | **400** — `serde`'s `bool` only accepts lowercase, Tubifarry sends `True` | **200** with the `responses` array |
| **`GET /api/v1/release?artistId=1&albumId=1`** | **200, 0 releases** — `SlskdIndexerParser` throws `NullReferenceException` on the missing array | **200, 196 releases in 4m18s** |

Sample releases returned on 0.12.6 (title carries the peer, size matches the album):

```
Radiohead - OK Computer d (1997) [FLAC 16bit/44.1kHz] [👤 no4vick_2 ]   guid=1_Slskd-no4vick_2-…   size=373369421
Radiohead - OK Computer 01 (1997) [FLAC 16bit/44.1kHz] [👤 helper3797 ]                             size=212969867
```

So the **indexer half of Tubifarry is proven**: Lidarr searches through `slskrd` and parses the
results into releases. Two defects were found and fixed along the way — PascalCase JSON bodies
(0.12.4) and the case-sensitive `includeResponses` query flag (0.12.6); without the second one
the parser never saw a single response.

**Environment note:** `slskrd` listens on `127.0.0.1:5030` only, so Lidarr had to run with
`network_mode: host` to reach it — a deployment detail, not an API one.

### Not verified

- The download-client half (`SlskdDownloadManager`): Lidarr refuses to create the client
  (`POST /api/v1/downloadclient` → **400** `requires element of type Object, but target element
  has type String`) and a grab answers `500 SoulseekDownloadProtocol Download client isn't
  configured yet`. That is Lidarr/Tubifarry's own configuration surface, not a `slskd` route —
  the transfers path itself is already proven by the soularr runs.

