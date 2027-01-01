# Security model

What slskrd protects, how, and what it deliberately does not do. Written to be checked
against the code: every claim below is implemented in `src/webauth.rs`, `src/api.rs`,
`src/config.rs` or the deploy scripts named in the text.

## Three separate secrets

| Secret | Lives in | Used by | Can be rotated |
| --- | --- | --- | --- |
| Soulseek account (`username`/`password`) | `/etc/slskrd/env` (`SLSKRD_*`) | the daemon, to join the network | edit env + restart |
| Web admin (`web_username`/`web_password`, or the built-in `admin`/`admin`) | `<state_dir>/web_auth.json` (argon2id hash, 0600) | people in the browser | Settings → credentials |
| API keys (`api_token` + `[api_keys.*]`) | config/env, rotated file `<state_dir>/api_token` (0600) | Soulbeet, MCP, scripts | Settings → rotate |

They never substitute for each other: the web password is not the Soulseek password, and
an API key cannot sign into the web UI's admin actions (see below).

## Controls implemented

- **Password storage** — argon2id with a random 16-byte salt; no plaintext password is
  written anywhere. Changing it rewrites `web_auth.json` atomically (tmp + rename, 0600).
- **Sessions** — random uuid v4 identifiers held in memory,
  `Set-Cookie: slskrd_session=<uuid>; HttpOnly; SameSite=Strict; Path=/; Max-Age=2592000` (30 days), plus `Secure` when the
  request arrived over the HTTPS listener (the flag follows the transport, so a plain-HTTP
  listener keeps working; browsers would otherwise refuse to store the cookie). No token in
  `localStorage`; a restart invalidates every session. All `Cookie` headers and duplicate names
  are checked — a planted cookie with the same name cannot shadow the real one.
- **Sign-in throttling** — 5 consecutive failures → `429` with `Retry-After`, the pause
  doubles from 5 s up to 300 s; counters are kept globally and per client IP.
- **Session-only administration** — changing web credentials, revealing or rotating the
  API key require the browser session cookie. Every API key, administrator included, gets
  `403 session_required`. This is what keeps a leaked machine token from becoming a full
  takeover.
- **Second factor (TOTP, optional)** — RFC 6238 with a 160-bit secret, SHA-1 HMAC and a
  ±1 step (30 s) window; codes are compared in constant time. The secret lives in
  `web_auth.json` as base32 and is never shown again; ten backup codes are stored as
  argon2id hashes and burned one by one. Turning it on requires an existing credentials
  file (not `admin/admin`), confirming a code, and it revokes every other session;
  turning it off requires a live code. `POST /api/login` without a code answers
  `totp_required` regardless of the password, so password enumeration learns nothing;
  a wrong password and a wrong code give the same `bad_credentials`. `reset-password`
  over SSH clears the factor — a lost phone must not lock the recovery path.
- **API key roles** — `read_only` (default for `[api_keys.*]`) allows reading and ordering
  downloads, plus finishing what it started: stopping/removing its own searches
  (`PUT`/`DELETE /api/v0/searches/{id}`) and cancelling a single download
  (`DELETE /api/v0/transfers/downloads/{user}/{id}`). File deletes, queue control, peer bans,
  credentials and key management return `403 forbidden_for_read_only_key`. Optional `cidr`
  limits a key to source networks. Keys are compared in constant time.
- **Safe defaults** — `http_bind` defaults to loopback; binding to a non-loopback address
  without any key is refused at startup, and so is a non-loopback bind while the web
  login still uses the built-in `admin`/`admin` pair (set `web_password` or
  `SLSKRD_WEB_PASSWORD`); `/healthz` is the only unauthenticated API route besides
  `/api/session|login|logout`.
- **Response headers** — `Content-Security-Policy` (no external scripts, `frame-ancestors
  'none'`), `X-Frame-Options: DENY`, `X-Content-Type-Options: nosniff`,
  `Referrer-Policy: no-referrer`, `Cache-Control: no-store` on auth and key routes.
- **Optional TLS** — `https_bind` + PEM certificate/key, `ring` crypto provider, TLS 1.2+
  only; requesting HTTPS without certificates is a startup error.
- **Dependency audit** — CI job `cargo audit` (rustsec) fails the build on known
  advisories; `Cargo.lock` is committed and builds use `--locked`.
- **Secrets never logged** — passwords and keys are not written to the journal;
  `reset-password` prints the temporary password to stdout only.
- **File modes** — `web_auth.json`, `api_token`, `/etc/slskrd/env` are 0600.

## Deliberate omissions

| Not done | Why |
| --- | --- |
| Multi-user accounts / roles in the UI | One operator per daemon. Machines get keys with roles instead. |
| Encrypted config | Encryption without an external KMS key is theatre; 0600 + environment variables is the honest boundary. |
| Password recovery by e-mail / security questions | No mail server, and recovery questions are weaker than shell access. `slskrd reset-password` over SSH is the recovery path. |
| CSRF tokens | `SameSite=Strict` cookies plus JSON-only request bodies already block cross-site form posts; a token would add state without a threat to stop. |
| HSTS / forced HTTPS redirect | Only meaningful when TLS is enabled in the daemon; the reference deployment terminates TLS in front. |

## Threat model

In scope:

- A network peer (Soulseek) — untrusted data only: search results, folder listings,
  transfer metadata. Parsed defensively, bounded by timeouts; nothing from the network is
  executed. Files are written in exactly two places: `download_dir` (default delivery, one
  isolated `<id>/` directory per transfer) and — only for v0 orders that carry
  `options.destination` — the staging root `v0_download_dir`, under a
  `land_in_destination`-validated relative path. Both are configured by the operator;
  a client can never name a path outside the staging root.
- A client on the same LAN/tailnet without credentials — sees only `/`, `/healthz`,
  `/api/session`, `/api/login`, `/api/logout`; everything else needs a key or session.
- A leaked `read_only` key — can search, order and cancel downloads, cannot delete files,
  reconfigure or take over the admin account.
- A leaked `api_token` — full API access, but cannot change web credentials or key
  management; rotate the key if it leaks.

Out of scope:

- Root on the host. Whoever has it can read `web_auth.json` and `/etc/slskrd/env`, replace
  the binary, or reset the password. That is the intended root of trust.
- Someone who already holds a valid browser session (stolen cookie or unlocked laptop) —
  revoke it by changing the password, which drops all other sessions.

## Deployment checklist

1. `http_bind` stays `127.0.0.1:5030` and access goes through Tailscale or a reverse proxy;
   or set `api_token` and bind TLS with certificates you trust.
2. First sign-in: change `admin`/`admin` in Settings before the port is reachable by
   anything else. The daemon refuses to start on a non-loopback bind while that default
   pair is still active, so an exposed instance cannot be taken over during the gap.
3. Give Soulbeet and the MCP server `read_only` keys with a CIDR if they live on a known
   network.
4. Keep `/etc/slskrd/env` and `<state_dir>/web_auth.json` out of world-readable backups.
5. After upgrading, check `cargo audit` in CI is still green and review the release notes.

## Incident response

| Situation | Action |
| --- | --- |
| API key leaked | Settings → rotate; update every client (401 until then) |
| `read_only` key leaked | remove its `[api_keys.*]` block from the config, restart |
| Web password leaked | Settings → change password (revokes all other sessions) |
| Web password lost | `slskrd reset-password` over SSH, sign in with the printed password, set a new pair |
| Suspicious peer behaviour | Peers tab → ban, or `POST /api/peers/{user}/ban` |
| Host compromised | Treat all secrets as burned: rotate the Soulseek password, API keys, web pair; restore from a backup predating the compromise |
