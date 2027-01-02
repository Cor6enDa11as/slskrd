# Administration guide

Everything an operator needs after `systemctl start slskrd`: how to sign in, change
credentials, manage machine keys, enable TLS, back up, and diagnose the daemon.
Installation and the full configuration reference live in [README.md](../README.md).

Russian version: [admin-guide.ru.md](admin-guide.ru.md).

## Service basics

```bash
systemctl status slskrd          # state, last log lines
systemctl restart slskrd         # required after changing slskrd.toml
journalctl -u slskrd -f          # live log (JSON lines when SLSKRD_LOG_FORMAT=json)
```

The daemon takes one positional argument — the config path (default
`/etc/slskrd/slskrd.toml`):

```bash
slskrd /etc/slskrd/slskrd.toml
```

Secrets belong in the environment, not in the TOML: `/etc/slskrd/env` is loaded by the
systemd unit and holds `SLSKRD_USERNAME`, `SLSKRD_PASSWORD`, `SLSKRD_API_TOKEN`,
`SLSKRD_WEB_USERNAME`, `SLSKRD_WEB_PASSWORD` (mode 0600).

## Resource limits

The shipped unit (`deploy/slskrd.service`) sets guard rails, not tuning: a leak should hit a
ceiling instead of taking the machine down.

| Limit | Value | Why |
| --- | --- | --- |
| `MemoryMax` | 1 GB | idle ~5 MB, but a real **250 MB anon spike** was caught by a cgroup OOM-kill on 30.12.2026, so 1 GB is a stop-cran with 4× head room, not a working limit |
| ~~`MemoryHigh`~~ | not set | ⛔ it counts the **page cache**: FLAC downloads kept the cgroup at ~170 MB of cache with ~8 MB anon, and 192 MB High fired 3352 times, throttling writes — never set it below the cache you expect |
| `TasksMax` | 4096 | ⛔ **one thread per peer connection** (256 KiB stack each): a single wide search measured **361 threads**. This is a floor for systems with unusually low defaults, not a tuning knob — the value shipped before (256) was 16× below the distro default and made searches silently lose peers |
| `LimitNOFILE` | 65536 | one descriptor per peer connection, with head room |

Raise `TasksMax` and `LimitNOFILE` if you run many parallel transfers on a busy share. In
Docker the memory ceiling maps to `mem_limit`/`memswap_limit` and the thread floor to
`pids_limit` (see `examples/compose.yaml`) — but `LimitNOFILE` has **no** compose equivalent:
the container inherits the host's default. On a share with thousands of queued connections
raise it on the daemon side (`ulimits.nofile` is not set by the example). Current values are exposed for monitoring as `slskrd_threads` and
`slskrd_rss_bytes` in `GET /api/metrics`.

## Web sign-in

1. Open the UI (`http://127.0.0.1:5030/`, or through Tailscale/proxy — see
   [security.md](security.md)).
2. First run: `admin` / `admin`. While the default pair is active the header shows a red
   `admin/admin — change it` button and every start logs a WARN.
3. **Settings** → *Web username and password*: current password, new login, new password
   (8+ characters), repeat → **Save**. The current session survives; every other session is
   revoked. Credentials are stored as an argon2id hash in
   `<state_dir>/web_auth.json` (mode 0600).
4. Sessions are in memory (30 days). A daemon restart asks for the password again.

Sessions live in memory on purpose: restart = re-authentication, no long-lived token in a
database.

### Forgot the password

```bash
sudo slskrd reset-password /etc/slskrd/slskrd.toml
# prints: Новый пароль веб-морды: <32 hex characters>
```

**No restart.** The daemon re-reads `web_auth.json` on the next login, live sessions die with
the reset, and a pending TOTP is removed (`tests/http_lifecycle.rs::reset_takes_effect_without_restart`,
`reset_kills_live_sessions`).

The command reads only `state_dir` from the TOML, writes a one-time argon2id hash for
`admin` and prints the password **once** to stdout (never to the journal). Sign in with it
and change the pair in Settings. There is no e-mail recovery and no reset button in the UI
by design — shell access to the host is the root of trust.

## Two-factor sign-in (TOTP)

RFC 6238: 6 digits, 30-second step, ±1 step tolerance, 160-bit secret. Nothing leaves the
host — the secret lives in `<state_dir>/web_auth.json` (mode 0600) and codes are computed
locally by any authenticator app (Aegis, 1Password, KeePassXC, Google Authenticator).

Settings → *Two-factor sign-in*:

1. **Enable** (current password required) → the panel shows a base32 secret and an
   `otpauth://` link. There is no QR code: the UI runs under a CSP that forbids external
   scripts and no encoder is bundled, so type the secret into the app or open the link.
2. Enter the current code → **Confirm**. Ten backup codes are shown **once**; only argon2id
   hashes are stored. Lose the list and the codes are gone — recovery is `reset-password`,
   which removes TOTP together with the password.
3. Sign-in becomes two steps: password, then the six-digit code or one backup code (burned
   on use). A wrong password and a wrong code answer the same `bad_credentials`; repeated
   wrong codes are throttled by the same per-IP counter as passwords.
4. **Disable** requires a live code — a bare password does not turn the factor off.

TOTP attaches only to a real credentials file: on the built-in `admin`/`admin` the API
refuses (`slskrd reset-password` is the way back if the secret or the app is lost; it
prints that TOTP was removed).

## Machine API keys

Humans sign in with a cookie session; scripts, Soulbeet and the MCP server use API keys.

| Key | Where | Role |
| --- | --- | --- |
| `api_token` (`SLSKRD_API_TOKEN`) | config / env, rotatable in Settings | administrator |
| `[api_keys.<name>]` | config only | `read_only` (default) or `administrator` |

```toml
# /etc/slskrd/slskrd.toml
[api_keys.soulbeet]
key  = "0123456789abcdef0123456789abcdef"   # 16..255 characters, unique
role = "read_only"                          # read_only | administrator
cidr = "192.168.1.0/24,10.0.0.0/8"           # optional; empty = any address
```

Client sends the key as `X-API-Key: <key>` or `Authorization: Bearer <key>`.

`read_only` may:

- `GET` anything (status, stats, diagnostics, downloads, peers, settings, `/api/v0` reads);
- `POST /api/searches`, `/api/fetch`, `/api/downloads`, `/api/v0/searches`,
  `/api/v0/transfers/downloads/batches`, `/api/v0/transfers/downloads/{user}`,
  `/api/users/{name}/folder-order` and `/api/v0/users/{user}/directory` — i.e. reading a peer's
  listing and ordering a file or a folder is what "read and order" means for this role;
- `PUT`/`DELETE /api/v0/searches/{id}` and `DELETE /api/v0/transfers/downloads/{user}/{id}` —
  stop or clean up its own search and cancel one of its own downloads: that is how a client
  (Soulbeet does) finishes the cycle it started.

`read_only` may **not** delete files, retry/pause downloads, reorder the queue, ban
peers, or touch credentials/keys — those answer `403 forbidden_for_read_only_key`.

CIDR is matched against the TCP peer address. Behind a reverse proxy that address is the
proxy, so CIDR restrictions belong on the proxy in that setup.

### Rotate the administrator key

Settings → *API key (Soulbeet, MCP, scripts)* → **Rotate**. The new key is written to
`<state_dir>/api_token` (0600), takes effect immediately (no restart), the old key dies.
The file wins over `api_token` in the config and `SLSKRD_API_TOKEN`; delete the file and
restart to fall back to the config.

After rotating, update Soulbeet, the MCP server and every script — they get `401` until
they use the new key. Browsers are unaffected (cookie session).

### What an API key can never do

`POST /api/credentials`, `GET /api/apikey` and `POST /api/apikey/rotate` are
**session-only**: they answer `403 session_required` to every key, administrator included.
Order matters: the gate decides the role **before** the handler, so a `read_only` key on such a
route gets `403 forbidden_for_read_only_key`, while an administrator key gets
`session_required` — the session rule is what stops a leaked admin key here.
A leaked key cannot take over the web admin account.

## HTTPS

TLS is optional and off by default. Two valid deployments:

1. **TLS terminated in front** (Tailscale Serve/Funnel, nginx, Caddy, Traefik): keep
   `http_bind = "127.0.0.1:5030"` and leave `https_bind` empty. This is what the reference
   host does — Tailscale issues a valid certificate and restricts access to the tailnet.
2. **TLS in the daemon** (plain LAN, no proxy):

```toml
https_bind = "0.0.0.0:5031"
https_cert = "/etc/slskrd/tls/fullchain.pem"
https_key  = "/etc/slskrd/tls/privkey.pem"
```

The PEM files are read at startup; `https_bind` without `https_cert`/`https_key` is a
config validation error (exit code 2), and unreadable PEM files exit with code 7 — never a
silent fallback to HTTP.

Exit codes, all of them from `src/main.rs`:

| Code | Meaning |
| --- | --- |
| 0 | clean exit (`reset-password` succeeded, or a one-shot subcommand finished) |
| 2 | configuration refused: bad TOML, non-loopback bind without a key, default `admin/admin` on an exposed bind |
| 3 | engine could not start (no Soulseek session, placeholders not edited) — the unit does **not** restart on it |
| 4 | `http_bind` could not be taken (address in use or permission) |
| 6 | `reset-password` failed, or the rotated-token file is unreadable at startup |
| 7 | `https_bind` trouble: unreadable PEM material or the TLS listener could not be bound | Both listeners run side by
side — plain HTTP on `http_bind`, TLS on `https_bind`; there is no automatic redirect, so
bind HTTP to loopback if you want HTTPS only.

Certificate sources: `tailscale cert <name>` for a tailnet name, `certbot certonly` /
Caddy for public names, `openssl req -x509 …` for a lab (browser warning expected). The
crypto provider is `ring`; TLS 1.2/1.3 only.

## Backups and rollback

```bash
D=/mnt/ssd/dietpi_userdata/slskrd-backup-$(date +%F)
mkdir -p "$D"
cp -a /usr/local/bin/slskrd          "$D/"
cp -a /var/lib/slskrd/state.json     "$D/"
cp -a /etc/slskrd/slskrd.toml        "$D/"
cp -a /etc/slskrd/env                "$D/"      # contains secrets
```

`state.json` holds downloads, queue, peer reputation and bans; `.part` files in
`download_dir` are resumable via the peer/path/size manifest. `web_auth.json` and
`api_token` are regenerable and should not be restored from a stale backup unless you
want the old credentials back.

Rollback: stop the service, put the previous binary back with `install -m 0755`, restore
`state.json`/config/env, `systemctl start slskrd`.

## Upgrades

```bash
cd /tmp && mkdir -p rel && cd rel
curl -sSLO https://github.com/Cor6enDa11as/slskrd/releases/download/vX.Y.Z/SHA256SUMS
curl -sSLO https://github.com/Cor6enDa11as/slskrd/releases/download/vX.Y.Z/slskrd-aarch64-unknown-linux-musl
grep aarch64 SHA256SUMS | sha256sum -c -
install -m 0755 slskrd-aarch64-unknown-linux-musl /usr/local/bin/slskrd
systemctl restart slskrd && curl -s http://127.0.0.1:5030/healthz
```

Back up first (previous section). `x86_64-unknown-linux-musl` is published for the same
tag; `ghcr.io/cor6enda11as/slskrd:latest` is a multi-arch container image.

## Webhooks

Terminal outcomes (`succeeded`, `failed`, `cancelled`) can be pushed to an HTTP endpoint
instead of polled: `webhook_urls`, `webhook_events`, `webhook_attempts` (1..10, linear
backoff capped at 2 s) and `webhook_token` → header `X-Slskrd-Token`. The last 50
deliveries and per-endpoint counters are in `GET /api/webhooks`; Prometheus series are
`slskrd_webhook_deliveries_total` / `slskrd_webhook_failures_total`. Payloads and the
"queued file never started" case: [webhooks.md](webhooks.md).

## Diagnostics

| Check | Command | What it tells you |
| --- | --- | --- |
| Liveness | `curl -s localhost:5030/healthz` | process accepts HTTP, no auth |
| Version, counters | `curl -s -H "X-API-Key: $K" localhost:5030/api/status` | version, uptime, active/pending, last error, persistence state |
| Totals | `…/api/stats` | searches, bytes, peers, slots |
| Why downloads fail | `…/api/diagnostics` | `failures_by_code`, recent failures, top failing peers, search/session/persistence counters |
| Prometheus | `…/api/metrics` | metrics with the same key |
| Settings view | `…/api/settings` | paths, ports, `api_key_set`, `machine_keys`, `default_password` |
| Logs | `journalctl -u slskrd -n 200` | JSON events: `web_auth.*`, `api_key.rotated`, engine search/transfer events |

`/api/*` requires a key or a session cookie; four routes are public on purpose and need
neither: `/`, `/healthz`, `GET /api/session`, `POST /api/login` and `POST /api/logout` (the
last two are how the cookie is obtained and dropped).

### Common errors

| Response | Meaning / fix |
| --- | --- |
| `401 unauthorized` | no/invalid key or expired session; sign in or use a valid key |
| `403 session_required` | tried credentials/key management with an API key — use the browser UI |
| `403 forbidden_for_read_only_key` | the key is `read_only`; use an administrator key or do it in the UI |
| `429 login_throttled` | 5 failed sign-ins; wait `retry_after` seconds (5 s doubling to 300 s) |
| `429 too_many_live_searches` | more than 4 concurrent SSE searches; wait for one to finish |
| `503 persistence_failed` | `state.json` commit failed (disk/permissions); the download id is in the body |
| `503 browse_failed` / `folder_contents_failed` / `folder_order_failed` | peer went silent; retry, or raise `browse_timeout_seconds` |
| `400 duplicate_id` | the same id appears twice in `/api/queue/reorder` |
| UI shows the setup banner forever | `default_password: true` — change the pair in Settings |

## Housekeeping

- Change `admin`/`admin` before the port is reachable by anything but you.
- Keep `/etc/slskrd/env` 0600; do not put secrets in `slskrd.toml`.
- Prefer a `read_only` key for Soulbeet and the MCP server.
- Rotate the administrator key if a container with the old one is retired or leaked.
- Restart after config edits. `reset-password` needs no restart: the daemon notices the
  new `web_auth.json` and revokes existing sessions on the next sign-in.
