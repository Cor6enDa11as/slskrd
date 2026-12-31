# Webhooks

`slskrd` is a pull service: clients order downloads and poll `/api/v0`/`/api/downloads`.
A webhook turns the terminal outcome of a download into a push, so a receiver does not
have to poll at all — one HTTP POST per outcome instead of a loop.

## When an event fires

At least once per terminal outcome, for every configured endpoint — the queue retries until an
endpoint accepts the event, so a receiver that answers slowly can see the same `id` twice:

| `status` | Meaning |
| --- | --- |
| `succeeded` | The file landed on disk and passed the size/format gate. |
| `failed` | The transfer ended without a valid file (`error` says why). |
| `cancelled` | A user cancelled it (queued, paused or running). |

Queued records that never start because the peer refuses the transfer are reported as
`failed` — the subscriber would otherwise wait forever for an event that never comes.

Intermediate states (`queued`, `running`, `paused`) do not fire events.

## Payload

`POST` with `Content-Type: application/json`:

```json
{
  "event": "download_finished",
  "status": "succeeded",
  "id": "3f2c…",
  "user": "peer_name",
  "remote_path": "music\\Artist\\Album\\01 Track.flac",
  "bytes_downloaded": 34117244,
  "size": 34117244,
  "local_path": "/var/lib/slskrd/downloads/<download id>/01 Track.flac",
  "error": null,
  "timestamp": 1798535700
}
```

`timestamp` is Unix seconds (UTC) of the delivery attempt, not of the transfer end —
the two differ only when retries are involved. `local_path` is `null` for
`failed`/`cancelled`, `error` is `null` for `succeeded`. For `/api/v0` batches the
staging path (`v0_download_dir/<destination>/…`) is the one reported.

## Configuration

```toml
webhook_urls = ["http://127.0.0.1:9000/hook"]
webhook_events = ["failed", "cancelled"]   # empty = all three
webhook_attempts = 3                       # 1..10, including the first try
webhook_token = "receiver-secret"          # or SLSKRD_WEBHOOK_TOKEN
```

- Only `http://` endpoints are accepted. For HTTPS, put a local reverse proxy in front
  of the receiver: the daemon deliberately does not carry a TLS client.
- `webhook_events` names are validated at startup. A typo (`"done"`) refuses to start
  instead of silently filtering everything out.
- `webhook_attempts` is per event and endpoint. Retries use linear backoff
  (200 ms × attempt, capped at 2 s); each attempt has a 5 s connect/read/write budget.

## Receiver verification

With `webhook_token` set, every request carries:

```
X-Slskrd-Token: receiver-secret
```

The token is plain text, not an HMAC signature: the body is not bound to the secret,
so a receiver should treat the endpoint as "internal network only" and compare the
token to its own copy. Empty `webhook_token` sends no header — the receiver cannot
tell our events from anyone else's.

## Delivery semantics

- One thread per event and endpoint: an unreachable receiver cannot block the engine.
- A 2xx answer counts as delivered; anything else is retried up to `webhook_attempts`.
- Every delivery — successful or not — is recorded in the in-process journal, the last
  `50` entries. The journal is not persisted: after a restart it is empty, and the
  counters start from zero.
- Events are queued on disk **before** the first attempt: `<state_dir>/webhook-outbox.json`.
  A successful delivery is removed from the queue; an undelivered one survives a restart
  and is re-sent once at startup (previous-run attempts are not repeated in the new run).
  Entries older than 7 days are dropped with a warning; beyond 5000 records the oldest entry of
  the receiver holding the most events is dropped first, so a dead endpoint's backlog cannot
  evict events still waiting for a live one. The count of dropped entries is reported as
  `webhook_outbox.dropped` in `/api/status`.
- Delivery is therefore at-least-once: a receiver may see the same event twice if the
  daemon dies after the receiver processed it but before the 2xx was read. Deduplicate on
  `id` + `status`.

## Observability

`GET /api/webhooks`:

```json
{
  "urls": ["http://127.0.0.1:9000/hook"],
  "events": ["failed", "cancelled"],
  "attempts": 3,
  "token_set": true,
  "deliveries_total": 12,
  "failures_total": 1,
  "deliveries": [
    {
      "url": "http://127.0.0.1:9000/hook",
      "event": "download_finished",
      "status": "succeeded",
      "download_id": "3f2c…",
      "http_code": 200,
      "attempts": 1,
      "ok": true,
      "at": "2026-12-24T09:15:00Z"
    }
  ]
}
```

`deliveries` is newest-first. Metrics add
`slskrd_webhook_deliveries_total` and `slskrd_webhook_failures_total`
(`failures` counts deliveries that exhausted their attempts).

## Minimal receiver

```python
import json
from http.server import BaseHTTPRequestHandler, HTTPServer

TOKEN = "receiver-secret"

class Hook(BaseHTTPRequestHandler):
    def do_POST(self):
        if self.headers.get("X-Slskrd-Token") != TOKEN:
            self.send_response(403); self.end_headers(); return
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        print(body["status"], body["id"], body["local_path"])
        self.send_response(204); self.end_headers()

HTTPServer(("127.0.0.1", 9000), Hook).serve_forever()
```

A receiver should answer fast (a 2xx): slow handlers are what retries waste time on.

## Tests that pin this contract

`engine_p1_tests.rs`: retry after `503` reaching `200` with one journal row,
`webhook_events` filter leaving unfiltered outcomes undelivered, `X-Slskrd-Token`
arriving as a header, an unreachable receiver journalled as a failure, plus the
existing completed/failed/cancelled delivery tests. `config.rs` tests pin the
startup validation (http-only URLs, known outcome names, `1..10` attempts).
