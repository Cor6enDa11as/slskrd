#!/usr/bin/env python3
"""Смоук MCP-адаптера: настоящие вызовы инструментов против живого slskrd.

Зачем это отдельно от unit-тестов: схемы и типы можно проверить без демона,
а формы ответов и коды ошибок — нельзя. Ровно так уже находились дефекты,
которые проходили `cargo test` и `tsc --noEmit`: 403 у роли `read_only`,
«пир не ответил» вместо 503, потерянный id на долгом `fetch`.

Как запускать (нужен собранный `mcp/dist/index.js` и токен демона):

    export SLSKRD_URL=http://127.0.0.1:5030
    export SLSKRD_API_TOKEN=$(cat /path/to/api_token)
    python3 scripts/mcp-smoke.py            # локальная сборка
    python3 scripts/mcp-smoke.py --image ghcr.io/cor6enda11as/slskrd-mcp:latest

Токен читается из окружения; если задан `MCP_ENV_FILE`, он передаётся
контейнеру через `--env-file` и в argv не попадает.

Проверяется: обнаружение 23 инструментов, статистика, поиск, список
загрузок, поведение на неизвестном id, заказ файла, ожидание до
терминального исхода и отмена. Заказ делается на самом маленьком хите,
чтобы не тянуть гигабайты; после прогона запись остаётся у демона —
удаляйте её, если библиотека не должна пополняться.
"""

from __future__ import annotations

import json
import os
import subprocess
import sys
import tempfile
import threading
import time

TOOLS = 23
DEFAULT_URL = "http://127.0.0.1:5030"
# ⛔ `readline` без дедлайна висел до внешнего kill CI, если адаптер или
# демон перестали отвечать (зависший SSE-поиск). Таймаут на вызов.
CALL_TIMEOUT_S = 120.0
# Сколько ждать штатного завершения после закрытия stdin.
GRACE_S = 30.0


class Server:
    """Stdio-транспорт MCP: одно сообщение — одна строка JSON."""

    def __init__(self, image: str | None) -> None:
        self.next_id = 0
        self.timed_out = False
        # ⛔ `stderr=PIPE` без читателя: 64 КиБ логов заполняли пайп, ребёнок
        # блокировался на записи и не отвечал в stdout — deadlock двух пайпов.
        # Логи идут в файл, хвост печатается только при падении.
        self.stderr_log = tempfile.TemporaryFile()
        if image:
            argv = ["docker", "run", "-i", "--rm", "--network", "host"]
            if env_file := os.environ.get("MCP_ENV_FILE"):
                argv += ["--env-file", env_file]
            elif os.environ.get("SLSKRD_API_TOKEN"):
                # Без `=` docker берёт значение из окружения клиента: токен не
                # попадает в argv. ⛔ Без этого контейнер шёл без токена и
                # смоук краснел на исправной системе каскадом 401.
                argv += ["-e", "SLSKRD_API_TOKEN"]
            else:
                raise SystemExit(
                    "--image: нет SLSKRD_API_TOKEN в окружении и не задан MCP_ENV_FILE — "
                    "адаптер в контейнере получит 401"
                )
            argv += ["-e", f"SLSKRD_URL={os.environ.get('SLSKRD_URL', DEFAULT_URL)}", image]
        else:
            dist = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "mcp", "dist", "index.js")
            if not os.path.exists(dist):
                raise SystemExit(f"нет сборки адаптера: {dist} (соберите: cd mcp && npm run build)")
            argv = ["node", dist]
        self.proc = subprocess.Popen(
            argv,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=self.stderr_log,
            text=True,
            bufsize=1,
            env={**os.environ},
        )
        if not (self.proc.stdin and self.proc.stdout):
            raise SystemExit("не удалось открыть stdio-каналы процесса MCP")
        self.stdin = self.proc.stdin
        self.stdout = self.proc.stdout

    def stderr_tail(self, limit: int = 600) -> str:
        try:
            self.stderr_log.seek(0)
            data = self.stderr_log.read()
        except (OSError, ValueError):
            return ""
        return data.decode("utf-8", "replace")[-limit:] if isinstance(data, bytes) else data[-limit:]

    def send(self, method: str, params: dict | None = None) -> dict:
        self.next_id += 1
        message = {"jsonrpc": "2.0", "id": self.next_id, "method": method}
        if params is not None:
            message["params"] = params
        self.stdin.write(json.dumps(message) + "\n")
        self.stdin.flush()
        # Сторож на вызов: убивает адаптер, иначе висящий `readline` держит
        # весь смоук до job-timeout без единой строки диагностики.
        watchdog = threading.Timer(CALL_TIMEOUT_S, self._abandon)
        watchdog.daemon = True
        watchdog.start()
        try:
            while True:
                line = self.stdout.readline()
                if not line:
                    reason = "по таймауту" if self.timed_out else "поток закрыт"
                    raise RuntimeError(f"{method}: {reason}; stderr: {self.stderr_tail()}")
                try:
                    payload = json.loads(line)
                except json.JSONDecodeError:
                    continue
                if payload.get("id") == self.next_id:
                    if "error" in payload:
                        raise RuntimeError(f"{method}: {payload['error']}")
                    return payload["result"]
        finally:
            watchdog.cancel()

    def _abandon(self) -> None:
        self.timed_out = True
        self.proc.kill()

    def call(self, tool: str, arguments: dict) -> tuple[bool, dict]:
        result = self.send("tools/call", {"name": tool, "arguments": arguments})
        content = result.get("content") or []
        text = content[0].get("text", "") if content else ""
        try:
            body = json.loads(text)
        except json.JSONDecodeError:
            body = {"raw": text[:600]}
        return bool(result.get("isError")), body

    def close(self) -> None:
        """Закрыть stdin и дать адаптеру завершиться; зависшего — убить."""
        try:
            self.stdin.close()
        except OSError:
            pass
        try:
            self.proc.wait(timeout=GRACE_S)
        except subprocess.TimeoutExpired:
            # ⛔ `wait(30)` после успешных проверок бросил TimeoutExpired и
            # уронил уже зелёный прогон.
            self.proc.kill()
            self.proc.wait(timeout=5)
        self.stderr_log.close()


def main(argv: list[str]) -> int:
    image = None
    if "--image" in argv:
        index = argv.index("--image")
        # ⛔ `argv[index + 1]` без проверки давал IndexError вместо внятной
        # ошибки, когда тег забыли.
        if index + 1 >= len(argv) or not argv[index + 1].strip():
            raise SystemExit("--image требует тег образа: --image ghcr.io/…:tag")
        image = argv[index + 1]

    checks: list[tuple[str, bool, str]] = []
    server = Server(image)
    try:
        init = server.send(
            "initialize",
            {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "slskrd-smoke", "version": "1"},
            },
        )
        server.stdin.write(json.dumps({"jsonrpc": "2.0", "method": "notifications/initialized"}) + "\n")
        server.stdin.flush()
        checks.append(("initialize", True, str(init.get("protocolVersion"))))

        tools = sorted(tool["name"] for tool in server.send("tools/list", {})["tools"])
        checks.append(("tools/list", len(tools) == TOOLS, f"{len(tools)} инструментов"))

        started = time.time()
        is_error, stats = server.call("slskrd_stats", {})
        checks.append(
            (
                "slskrd_stats",
                not is_error and stats.get("ok") is True,
                f"version={stats.get('version')} total={stats.get('total_downloads')} "
                f"peers={stats.get('peers_total')} {time.time() - started:.1f}s",
            )
        )

        started = time.time()
        is_error, search = server.call("slskrd_search", {"query": "Korn Blind", "limit": 3})
        results = search.get("results") or []
        checks.append(
            (
                "slskrd_search",
                not is_error and bool(results),
                f"{len(results)} хитов из {search.get('total_found')}, "
                f"truncated={search.get('truncated')}, {time.time() - started:.1f}s",
            )
        )

        # SSE-ветка: тот же поиск, но через поток. В юнит-тестах она проверена,
        # живьём — никогда, хотя автоматизация ходит именно так.
        started = time.time()
        is_error, live = server.call("slskrd_search_live", {"query": "Korn Blind", "limit": 3})
        live_results = live.get("results") or []
        checks.append(
            (
                "slskrd_search_live",
                not is_error and bool(live_results),
                f"{len(live_results)} хитов, updates={live.get('updates')}, {time.time() - started:.1f}s",
            )
        )

        is_error, downloads = server.call("slskrd_downloads", {"limit": 5})
        checks.append(("slskrd_downloads", not is_error and downloads.get("ok") is True,
                       f"returned={downloads.get('returned')}"))

        # Неизвестный id — ошибка с ЯВНЫМ кодом: ⛔ `bool(code)` пропускал 500/401
        # и прятал регресс таксономии.
        is_error, missing = server.call("slskrd_wait_for_download", {"id": "smoke-not-a-real-id", "timeout_seconds": 3})
        checks.append(
            (
                "wait_for_download(unknown id)",
                is_error and missing.get("code") == "not_found",
                f"isError={is_error} code={missing.get('code')}",
            )
        )

        is_error, cancel = server.call("slskrd_cancel", {"id": "smoke-not-a-real-id"})
        checks.append(
            (
                "cancel(unknown id)",
                is_error and cancel.get("code") == "not_found",
                f"code={cancel.get('code')}",
            )
        )

        # Заказ: самый маленький хит из поиска.
        order_id = None
        detail = "нет хитов для заказа"
        hits = [row for row in results if row.get("user") and row.get("path")]
        if hits:
            hit = min(hits, key=lambda row: row.get("size") or 0)
            is_error, order = server.call(
                "slskrd_download",
                {"user": hit["user"], "path": hit["path"], "size": hit.get("size") or 0},
            )
            order_id = order.get("downloadId") or order.get("id")
            detail = f"{hit['user']}: id={order_id} size={hit.get('size')}"
        checks.append(("slskrd_download", order_id is not None, detail))

        if order_id:
            is_error, waited = server.call("slskrd_wait_for_download", {"id": order_id, "timeout_seconds": 30})
            # ⛔ `not is_error` валил смоук на легальном таймауте чужой очереди, а
            # `bool(code)` пропускал 500. Терминальный исход ИЛИ явный таймаут —
            # оба нормальны; ошибка адаптера и `not_found` — провал.
            checks.append(
                (
                    "wait_for_download(real id)",
                    not is_error and waited.get("status") in {"completed", "timeout"},
                    f"status={waited.get('status')} code={waited.get('code')}",
                )
            )
            # Завершённую загрузку демон отменять не даёт — 409 not_cancellable это
            # правильное поведение, а не дефект. ⛔ Раньше проходил ЛЮБОЙ код,
            # включая 500: регресс обработчика отмены оставался зелёным.
            is_error, cancelled = server.call("slskrd_cancel", {"id": order_id})
            cancelled_ok = (not is_error and cancelled.get("ok") is True) or (
                is_error and cancelled.get("code") == "not_cancellable"
            )
            checks.append(
                (
                    "cancel(real id)",
                    cancelled_ok,
                    f"isError={is_error} status={cancelled.get('status')} code={cancelled.get('code')}",
                )
            )

    finally:
        # ⛔ Исключение в середине прогона оставляло адаптер жить: `close()` не
        # был в `finally`.
        server.close()

    failed = [name for name, ok, _ in checks if not ok]
    for name, ok, detail in checks:
        print(f"{'OK  ' if ok else 'FAIL'} {name}: {detail}")
    print(f"\nитог: {len(checks) - len(failed)}/{len(checks)}")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
