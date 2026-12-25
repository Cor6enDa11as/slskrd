# slskrd

[![CI](https://github.com/Cor6enDa11as/slskrd/actions/workflows/ci.yml/badge.svg)](https://github.com/Cor6enDa11as/slskrd/actions/workflows/ci.yml)
[![license: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

[English](README.md) · **Русский**

Soulseek-демон на Rust с HTTP API. Сам протокол живёт в
[`soulseek-rs-lib`](https://github.com/michel/soulseek-rs) (MIT, © Michel de Graaf);
`slskrd` — это операционный слой вокруг неё: очередь загрузок, состояние на диске,
HTTP API, страница статуса и необязательный [MCP-адаптер](mcp/README.md).

Замеры на рабочем демоне (v0.10.3, aarch64, аптайм 2.5 суток): **RSS 17.7 МБ, 9 потоков**,
статический бинарь 4.6 МБ, без .NET и Node. Только Unix.

## Что уже работает

- **Поиск:** обычный (`POST /api/searches`) и живой через SSE
  (`GET /api/searches/stream`) — фильтры lossless / свободный слот / дедупликация,
  до 4 поисков одновременно.
- **Один вызов вместо двух:** `POST /api/fetch` — найти и начать загрузку, вернуть путь
  или id для опроса.
- **Автоподбор пира:** ранжирование по lossless, свободному слоту, скорости, качеству и
  истории пира; при провале — следующий кандидат.
- **Очередь:** приоритеты `0..=9`, перестановка внутри приоритета, пауза с сохранением
  `.part`, возобновление под тем же id, повтор с другого пира.
- **Репутация и баны пиров:** попытки, успехи, провалы, битые файлы и скорость хранятся
  между рестартами; забаненные пиры исключаются из автоподбора и поиска.
- **Обзор чужой библиотеки:** дерево каталогов, содержимое папки и заказ папки/альбома
  одним вызовом; молчащий пир даёт retryable `503`, а не вечное ожидание.
- **Переживание рестарта:** `state.json` пишется атомарно (tmp + fsync + rename + fsync
  каталога); незавершённые загрузки возвращаются в очередь по манифесту peer/path/size,
  а не «по имени файла».
- **slskd-совместимый API `/api/v0`** — 13 маршрутов в объёме, который использует
  Soulbeet: асинхронные поиски и responses, идемпотентные батчи, transfers, position,
  presence. Проверено в работе: 148 загрузок через Soulbeet.
- **Эксплуатация:** TOTP-вход с резервными кодами, API-ключи с ролями и CIDR,
  TLS-листенер, вебхуки на исход загрузки, метрики Prometheus, JSON-логи, диагностика.

## Быстрый старт

```bash
# готовый образ (amd64/arm64, со healthcheck)
docker pull ghcr.io/cor6enda11as/slskrd:latest

# или статический бинарь
curl -fLO https://github.com/Cor6enDa11as/slskrd/releases/latest/download/slskrd-aarch64-unknown-linux-musl
sudo install -m 0755 slskrd-aarch64-unknown-linux-musl /usr/local/bin/slskrd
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

Пароль и API-токен держать в `/etc/slskrd/env` (`SLSKRD_PASSWORD`, `SLSKRD_API_TOKEN`), а не
в TOML. Страница статуса — на `/`, вход по умолчанию `admin`/`admin`, меняется в
«Настройках». Полный список ключей конфига — [руководство администратора](docs/admin-guide.ru.md).

## Связка с Soulbeet

Soulbeet работает с slskrd без изменений: `SLSKD_URL=http://slskrd:5030`,
`SLSKD_API_KEY=<api_token>`, а `v0_download_dir` должен указывать на тот же каталог, который
Soulbeet монтирует как `DOWNLOAD_PATH`. Готовый стек — `examples/compose.soulbeet.yaml`.

## Документация

- [Руководство администратора](docs/admin-guide.ru.md) · [English](docs/admin-guide.md)
- [Безопасность](docs/security.md) — три секрета, что проверяется, что осознанно нет
- [HTTP API](docs/api.md) — маршруты, права, коды ошибок, примеры curl
- [Архитектура](docs/architecture.md) — модули, очередь, персистентность, инварианты
- [Агентские сценарии](docs/agent-guide.md) · [Вебхуки](docs/webhooks.md) · [CHANGELOG](CHANGELOG.md)
- [План работ](ROADMAP.md)

## Ограничения (честно)

- **Только Unix** — приём передач опирается на `openat`/`flock`.
- **`/api/v0` — подмножество slskd**, а не весь его API: чата, комнат и полного набора
  ручек там нет и не планируется.
- **Протокол наследуется от `soulseek-rs-lib`:** locked-файлы, firewalled-child и
  отсутствие обфускации — ограничения библиотеки; исправляются PR-ами в апстрим, не здесь.
- **Один аккаунт Soulseek:** второй вход тем же логином вытесняет демон.
- **Гарантии — про kill процесса, не про отключение питания.** Содержимое `.part`
  манифестом не хешируется: целостность дают TCP и финальная проверка файла.
- При параллельных поисках библиотека кратковременно поднимает потоки пиров (4 SSE-поиска
  → до ~14 потоков у демона); они гасятся после idle-окна.

## Разработка

```bash
cargo fmt --all --check
cargo clippy --all-targets --all-features --locked -- -D warnings
cargo test --all-targets --locked
```

CI: `Rust checks` (fmt, clippy `-D warnings`, тесты, release-сборка), `MSRV 1.91`,
`MCP adapter checks`, `cargo audit`.

## Лицензия

MIT — см. [LICENSE](LICENSE) и [THIRD_PARTY_LICENSES.md](THIRD_PARTY_LICENSES.md).
Зависимость [`soulseek-rs-lib`](https://github.com/michel/soulseek-rs) — тоже MIT.

Автор — Дима ([@Cor6enDa11as](https://github.com/Cor6enDa11as)), соавтор разработки —
Hermes Agent ([Nous Research](https://nousresearch.com)).
