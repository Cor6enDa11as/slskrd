#!/usr/bin/env python3
"""Minimal slskrd webhook receiver (stdlib only).

Purpose: live-check slskrd webhook delivery — token header, at-least-once retry,
and the durable outbox. No dependencies, no state beyond an append-only log.

Endpoints
    POST /hook   accepts an event; verifies X-Slskrd-Token against the token file,
                 appends one JSON line to the log, answers 200.
                 In "slow" mode (flag file present) the first request answers 500
                 and consumes the flag, so slskrd retries it — at-least-once check.
    GET  /health returns request counters (for evidence).

Environment / defaults
    SLSKRD_HOOK_TOKEN_FILE  /etc/slskrd/webhook-receiver.token   (0600, never argv)
    SLSKRD_HOOK_LOG         /var/log/slskrd-webhook.log          (created 0600)
    SLSKRD_HOOK_SLOW_FLAG   /var/lib/slskrd-webhook-receiver/slow-once
    SLSKRD_HOOK_BIND        127.0.0.1:9123

Log line fields: ts, seq (per download id, counted in-process), download_id,
status, user, remote_path, local_path, bytes_downloaded, size, error,
token_ok, slow_mode, responded, body.
"""

import json
import os
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

TOKEN_FILE = os.environ.get("SLSKRD_HOOK_TOKEN_FILE", "/etc/slskrd/webhook-receiver.token")
LOG_PATH = os.environ.get("SLSKRD_HOOK_LOG", "/var/log/slskrd-webhook.log")
SLOW_FLAG = os.environ.get("SLSKRD_HOOK_SLOW_FLAG", "/var/lib/slskrd-webhook-receiver/slow-once")
BIND = os.environ.get("SLSKRD_HOOK_BIND", "127.0.0.1:9123")

_lock = threading.Lock()
_seen = {}  # download id -> number of requests received (attempts as the receiver sees them)
_counters = {"requests": 0, "accepted": 0, "token_rejected": 0, "slow_500": 0}


def read_token():
    """Token lives in a file (0600) so it never lands in argv, env dumps or ps."""
    try:
        with open(TOKEN_FILE, "r", encoding="utf-8") as fh:
            return fh.read().strip()
    except OSError as exc:
        print(f"cannot read token file {TOKEN_FILE}: {exc}", file=sys.stderr)
        return ""


def append_log(record):
    """One JSON line per request; file is created 0600 and never widened."""
    line = json.dumps(record, ensure_ascii=False, sort_keys=True) + "\n"
    fd = os.open(LOG_PATH, os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o600)
    try:
        os.write(fd, line.encode("utf-8"))
    finally:
        os.close(fd)


class Hook(BaseHTTPRequestHandler):
    server_version = "slskrd-webhook-receiver/1.0"
    protocol_version = "HTTP/1.1"

    def _reply(self, code, payload=None):
        body = json.dumps(payload if payload is not None else {}).encode("utf-8")
        try:
            self.send_response(code)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
        except (BrokenPipeError, ConnectionResetError):
            # slskrd reads the status line and may close before the body is read;
            # the event is already journalled above, so a dead socket is not an error.
            pass

    def do_GET(self):  # noqa: N802 - http.server API
        if self.path.split("?")[0] != "/health":
            self._reply(404, {"error": "not_found"})
            return
        with _lock:
            counters = dict(_counters)
            counters["per_download"] = dict(_seen)
        self._reply(200, counters)

    def do_POST(self):  # noqa: N802 - http.server API
        raw = self.rfile.read(int(self.headers.get("Content-Length") or 0))
        try:
            body = json.loads(raw.decode("utf-8"))
        except (UnicodeDecodeError, json.JSONDecodeError):
            body = {"_unparsed": raw.decode("utf-8", "replace")}

        supplied = self.headers.get("X-Slskrd-Token") or ""
        expected = read_token()
        token_ok = bool(expected) and supplied == expected

        download_id = str(body.get("id") or "")
        with _lock:
            _counters["requests"] += 1
            seq = _seen.get(download_id, 0) + 1
            _seen[download_id] = seq

        slow = os.path.exists(SLOW_FLAG)
        if slow:
            # Consume the flag: exactly one forced 500, then we accept normally.
            try:
                os.unlink(SLOW_FLAG)
            except OSError:
                pass

        if not token_ok:
            code = 401
        else:
            code = 500 if slow else 200

        record = {
            "ts": time.strftime("%Y-%m-%dT%H:%M:%S%z"),
            "ts_unix": int(time.time()),
            "seq": seq,
            "download_id": download_id,
            "status": body.get("status"),
            "user": body.get("user"),
            "remote_path": body.get("remote_path"),
            "local_path": body.get("local_path"),
            "bytes_downloaded": body.get("bytes_downloaded"),
            "size": body.get("size"),
            "error": body.get("error"),
            "token_ok": token_ok,
            "slow_mode": slow,
            "responded": code,
            "body": body,
        }
        append_log(record)

        with _lock:
            if token_ok and not slow:
                _counters["accepted"] += 1
            elif not token_ok:
                _counters["token_rejected"] += 1
            else:
                _counters["slow_500"] += 1

        self._reply(code, {"ok": code == 200, "seq": seq})

    def log_message(self, format, *args):  # keep stdout quiet; the log file is the record
        pass


def main():
    host, _, port = BIND.partition(":")
    if not os.path.exists(LOG_PATH):
        fd = os.open(LOG_PATH, os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o600)
        os.close(fd)
    server = ThreadingHTTPServer((host, int(port)), Hook)
    server.daemon_threads = True
    print(f"listening on {BIND}; token file {TOKEN_FILE}; log {LOG_PATH}", file=sys.stderr)
    server.serve_forever()


if __name__ == "__main__":
    main()
