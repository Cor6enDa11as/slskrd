# slskrd

[![CI](https://github.com/Cor6enDa11as/slskrd/actions/workflows/ci.yml/badge.svg)](https://github.com/Cor6enDa11as/slskrd/actions/workflows/ci.yml)
[![license: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

**English** · [Русский](README.ru.md)

Soulseek-демон на Rust с HTTP API. Протокол живёт в
[`soulseek-rs-lib`](https://github.com/michel/soulseek-rs) (MIT, © Michel de Graaf);
`slskrd` — операционный слой вокруг неё: очередь загрузок, состояние на диске, HTTP API,
страница статуса и необязательный [MCP-адаптер](mcp/README.md).

Замерено на рабочем демоне (v0.10.3, aarch64, 2.5 суток аптайма): **RSS 17.7 МБ,
9 потоков**, статический бинарь 4.6 МБ, без .NET и Node. Unix only.

## Что уже работает

- **Поиск.** Обычный (`POST /api/searches`) и живой SSE (`GET /api/searches/stream`) с
  фильтрами lossless / free slot / дедупликация; до 4 потоков одновременно.
- **Один вызов вместо двух.** `POST /api/fetch` — найти и начать загрузку, вернуть путь
  или id для опроса.
- **Автоподбор пира.** Ранжирование по lossless, свободному слоту, скорости, качеству и
  истории пира; при провале — следующий кандидат.
- **Очередь.** Приоритеты `0..=9`, перестановка внутри приоритета, пауза с сохранением
  `.part`, resume под тем же id, повтор с другого пира.
- **Репутация и баны пиров.** Попытки, успехи, провалы, битые файлы и скорость хранятся
  между рестартами; забаненные исключаются из автоподбора и поиска.
- **Обзор папок пира.** Дерево, содержимое папки, заказ папки/альбома одним вызовом;
  молчащий пир даёт retryable `503`, а не вечное ожидание.
- **Переживание рестарта.** `state.json` пишется атомарно (tmp + fsync + rename + fsync
  каталога); незавершённые загрузки возвращаются в очередь по манифесту peer/path/size,
  а не «по имени файла».
- **slskd-совместимый API `/api/v0`** — 13 маршрутов в объёме, который использует
  Soulbeet: асинхронные поиски и responses, идемпотентные батчи, transfers, position,
  presence. Проверено в работе — 148 загрузок через Soulbeet.
- **Эксплуатация.** TOTP-вход с резервными кодами, API-ключи с ролями и CIDR,
  TLS-листенер, вебхуки на исход загрузки, Prometheus-метрики, JSON-логи, диагностика.

## Быстрый старт

```bash
# готовый образ (amd64/arm64, healthcheck)
docker pull ghcr.io/cor6enda11as/slskrd:latest

# или статический бинарь
curl -fLO https://github.com/Cor6enDa11as/slskrd/releases/latest/download/slskrd-x86_64-unknown-linux-musl
sudo install -m 0755 slskrd-x86_64-unknown-linux-musl /usr/local/bin/slskrd
sudo ./deploy/install.sh --binary /usr/local/bin/slskrd
sudoedit /etc/slskrd/slskrd.toml /etc/slskrd/env
sudo systemctl start slskrd
```

Минимальный конфиг:

```toml
http_bind = "127.0.0.1:5030"
listen_port = 2234
username = "your-soulseek-login"
download_dir = "/var/lib/slskrd/downloads"
state_dir = "/var/lib/slskrd"
share_dirs = ["/srv/music"]
```

Пароль и API-токен держать в `/etc/slskrd/env` (`SLSKRD_PASSWORD`, `SLSKRD_API_TOKEN`), а
не в TOML. Страница статуса — на `/`; вход по умолчанию `admin`/`admin`, меняется в
«Настройках». Полный список ключей — [docs/admin-guide.md](docs/admin-guide.md).

## Связка с Soulbeet

Soulbeet работает с slskrd без изменений: `SLSKD_URL=http://slskrd:5030`,
`SLSKD_API_KEY=<api_token>`, а `v0_download_dir` указывает на тот же каталог, который
Soulbeet монтирует как `DOWNLOAD_PATH`. Готовый стек — `examples/compose.soulbeet.yaml`.

## Container smoke test (one command)

```bash
bash scripts/compose-smoke.sh    # needs docker + compose v2; ~5 min on a 4-core runner
```

It proves the container path this README promises, not just that `cargo build`
works: the image builds from the repository `Dockerfile`, runs as the
unprivileged `slskrd` user (uid 10001) and keeps its `/healthz` healthcheck;
`slskrd reset-password` works inside the container against the mounted config
and writes a `0600` `web_auth.json` into the state volume; and
`docker compose -f examples/compose.yaml up` with `restart: no` reaches the
documented failure mode without a Soulseek session — exit code 3, `движок не
стартовал` in the log, `state.json` already persisted, no restart loop. The run
gets its own project name, port and volumes, and a `trap` removes all of it.

Not covered, honestly: `/api/status`, `/api/metrics`, `/` and the rest of the
HTTP API. The daemon binds HTTP only after a successful Soulseek login
(`src/main.rs`), so those need real credentials and stay with the Rust test
suite. The same script runs in CI as the `Compose smoke` job.

## Документация

- [Руководство администратора](docs/admin-guide.md) · [по-русски](docs/admin-guide.ru.md)
- [Безопасность](docs/security.md) — три секрета, что проверяется, что осознанно нет
- [HTTP API](docs/api.md) — маршруты, права, коды ошибок, примеры curl
- [Архитектура](docs/architecture.md) — модули, очередь, персистентность, инварианты
- [Агентские сценарии](docs/agent-guide.md) · [Вебхуки](docs/webhooks.md) · [CHANGELOG](CHANGELOG.md)
- [План работ](ROADMAP.md)

## Ограничения (честно)

- **Unix only** — приём передач опирается на `openat`/`flock`.
- **`/api/v0` — подмножество slskd**, а не весь его API. Чата, комнат и полного набора
  ручек там нет и не планируется.
- **Протокол наследуется от `soulseek-rs-lib`**: locked-файлы, firewalled-child и
  отсутствие обфускации — ограничения библиотеки; чинятся PR-ами в апстрим, не здесь.
- **Один аккаунт Soulseek.** Второй вход тем же логином вытесняет демон.
- **Гарантии — про kill процесса, не про отключение питания.** Содержимое `.part`
  манифестом не хешируется: целостность дают TCP и финальная проверка файла.
- При параллельных поисках библиотека кратковременно поднимает потоки пиров (4 SSE-поиска
  → до ~14 потоков у демона), они гасятся после idle-окна.

## Разработка

```bash
cargo fmt --all --check
cargo clippy --all-targets --all-features --locked -- -D warnings
cargo test --all-targets --locked
```

CI: `Rust checks` (fmt, clippy `-D warnings`, тесты, release-сборка), `MSRV 1.91`,
`MCP adapter checks`, `cargo audit`, `Compose smoke` (контейнерный путь одной командой).

## Лицензия

MIT — см. [LICENSE](LICENSE) и [THIRD_PARTY_LICENSES.md](THIRD_PARTY_LICENSES.md).
Зависимость [`soulseek-rs-lib`](https://github.com/michel/soulseek-rs) — тоже MIT.

Автор — Дима ([@Cor6enDa11as](https://github.com/Cor6enDa11as)), соавтор разработки —
Hermes Agent ([Nous Research](https://nousresearch.com)).
