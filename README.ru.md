# slskrd

[![CI](https://github.com/Cor6enDa11as/slskrd/actions/workflows/ci.yml/badge.svg)](https://github.com/Cor6enDa11as/slskrd/actions/workflows/ci.yml)
[![license: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

[English](README.md) · **Русский**

**Headless-демон Soulseek на Rust, говорящий на HTTP API slskd** — движок загрузок для
автоматизации (тулинг в духе Lidarr, агенты, cron, свои скрипты), а не ещё один десктопный
клиент. Один статический бинарь под arm64 и x86_64, лицензия MIT, без рантайм-зависимостей;
рестарт — в том числе `SIGKILL` — не теряет очередь и не перекачивает уже скачанное.

Сам протокол живёт в [`soulseek-rs-lib`](https://github.com/michel/soulseek-rs) (MIT,
© Michel de Graaf). `slskrd` — операционный слой поверх неё: очередь загрузок, состояние на
диске, HTTP API, страница статуса и необязательный [MCP-адаптер](mcp/README.md).

Замерено на рабочем демоне (v0.12.8, aarch64, 4 ядра / 3,6 ГБ): **RSS 4,9 МБ в простое,
пик 15,5 МБ под широким поиском, 9–11 потоков в простое**. Статический musl-бинарь —
**меньше 6 МБ** (гейт в CI), собран из **130 крейтов** в `Cargo.lock`; без .NET и Node.
Только Unix.

## Что уже работает

- **Поиск.** Обычный (`POST /api/searches`) и живой через SSE (`GET /api/searches/stream`)
  с фильтрами lossless / свободный слот и дедупликацией; до 4 поисков одновременно.
- **Один вызов вместо двух.** `POST /api/fetch` находит **и** начинает загрузку, возвращая
  либо локальный путь, либо id для опроса.
- **Автоподбор пира.** Ранжирование по lossless, свободному слоту, скорости, качеству и
  истории пира, с автоматическим переходом к следующему кандидату при провале.
- **Очередь.** Приоритеты `0..=9`, перестановка внутри приоритета, пауза с сохранением
  `.part`, возобновление под тем же id, повтор с другого пира.
- **Репутация и баны пиров.** Попытки, успехи, провалы, битые файлы и скорость переживают
  рестарт; забаненные пиры выпадают из автоподбора и поиска.
- **Обзор чужой библиотеки.** Полное дерево каталогов, содержимое папки и заказ
  папки/альбома одним вызовом; молчащий пир даёт retryable `503`, а не вечное ожидание.
- **Переживание рестарта.** `state.json` пишется атомарно (tmp + fsync + rename + fsync
  каталога); незавершённые загрузки возвращаются в очередь по манифесту peer/path/size, а не
  «по имени файла», и докачиваются **с того же оффсета**. Проверено живьём на `SIGKILL`.
- **slskd-совместимый `/api/v0` — 58 путей / 68 операций**, зафиксировано гейтом
  `OpenAPI drift` в CI. Асинхронные поиски и responses, идемпотентные батчи, transfers,
  позиция в очереди, presence, журнал событий.
- **Журнал событий и живой поток.** `GET /api/v0/events` отдаёт журнал с постраничной
  выдачей (`offset`/`limit`, `X-Total-Count`); `GET /api/events/stream` пушит те же события
  через SSE.
- **MCP-адаптер** ([23 инструмента](mcp/README.md)) для агентов: поиск, fetch, заказ папки,
  управление очередью, репутация пиров — включая `slskrd_wait_for_download`, который ждёт
  завершения передачи вместо опроса из агента.
- **Эксплуатация.** TOTP-вход с резервными кодами, API-ключи с ролями и CIDR-списками, TLS-листенер, вебхуки на исход загрузки, метрики Prometheus, JSON-логи, диагностика.

## Быстрый старт

```bash
# готовый образ (amd64/arm64, со healthcheck)
docker pull ghcr.io/cor6enda11as/slskrd:latest

# или статический бинарь
curl -fLO https://github.com/Cor6enDa11as/slskrd/releases/latest/download/slskrd-x86_64-unknown-linux-musl
sudo install -m 0755 slskrd-x86_64-unknown-linux-musl /usr/local/bin/slskrd
sudo ./deploy/install.sh --binary /usr/local/bin/slskrd
sudoedit /etc/slskrd/slskrd.toml /etc/slskrd/env
sudo systemctl start slskrd
```

На arm64 имя ассета — `slskrd-aarch64-unknown-linux-musl`. Готовый compose-стек —
[`examples/compose.yaml`](examples/compose.yaml), unit-файл —
[`deploy/slskrd.service`](deploy/slskrd.service).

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
«Настройках». Полный список ключей — [руководство администратора](docs/admin-guide.ru.md).

## Совместимость со slskd — измеренная

Совместимость с `v0`-API мало что значит, пока её не прогонит живой клиент. Прогнали три,
каждый прогон записан со кодами ответов и счётчиками в
[docs/compat-matrix.md](docs/compat-matrix.md):

| Клиент | Что прогоняли | Результат |
| --- | --- | --- |
| **soularr** (немодифицированный upstream) + настоящий Lidarr | Полный цикл: поиск → выбор → постановка → загрузка | **10 из 10 файлов, 468 МБ**, все записи `completed/succeeded` |
| **aurral** (музыкальный сервер) | Подключение, поиск, responses, постановка, transfers, очистка завершённых, журнал событий | Все вызываемые им ручки работают — **кроме `PUT /api/v0/shares`** (только режим managed-shares) |
| **Tubifarry** (плагин Lidarr) | Поиск через indexer из Lidarr | **196 релизов**, которые Lidarr разобрал |

Больше обещаний нет: половина Tubifarry «download client» не проверена, а оставшиеся пробелы
перечислены в матрице, а не спрятаны.

## Связка с Soulbeet

Soulbeet работает с slskrd без изменений: `SLSKD_URL=http://slskrd:5030`,
`SLSKD_API_KEY=<api_token>`, а `v0_download_dir` указывает на тот же каталог, который
Soulbeet монтирует как `DOWNLOAD_PATH`. Готовый стек — `examples/compose.soulbeet.yaml`.

## Проверка контейнерного пути (одна команда)

```bash
bash scripts/compose-smoke.sh    # нужны docker + compose v2; ~5 мин на 4-ядерном раннере
```

Проверяется именно тот путь, который обещает README, а не только `cargo build`: образ
собирается из репозиторного `Dockerfile`, внутри работают непривилегированный пользователь
`slskrd` (uid 10001) и `/healthz`-healthcheck; `slskrd reset-password` в контейнере пишет
`web_auth.json` с режимом `0600` в том состояния; а `docker compose -f examples/compose.yaml up`
с `restart: no` доходит до задокументированного отказа без сессии Soulseek — код выхода 3,
«движок не стартовал» в логе, `state.json` уже записан, цикла рестартов нет. Прогон получает
своё имя проекта, порт и тома, `trap` убирает всё за собой.

Честно о непроверенном: `/api/status`, `/api/metrics`, `/` и остальной HTTP API — демон
поднимает HTTP только после успешного логина (`src/main.rs`), поэтому эти ручки остаются за
Rust-тестами. Тот же скрипт гоняется в CI джобой `Compose smoke`.

## Документация

- [Руководство администратора](docs/admin-guide.ru.md) · [English](docs/admin-guide.md)
- [Безопасность](docs/security.md) — три секрета, что проверяется, что осознанно нет
- [HTTP API](docs/api.md) — маршруты, права, коды ошибок, примеры curl
- [Архитектура](docs/architecture.md) — модули, очередь, персистентность, инварианты
- [Агентские сценарии](docs/agent-guide.md) · [Вебхуки](docs/webhooks.md) · [CHANGELOG](CHANGELOG.md)
- [MCP-адаптер](mcp/README.md) · [План работ](ROADMAP.md)

## Ограничения (честно)

- **Только Unix** — приём передач опирается на `openat`/`flock`.
- **`/api/v0` — подмножество slskd**, а не весь его API: чата, комнат и полного набора
  ручек там нет и не планируется.
- **Протокол наследуется от `soulseek-rs-lib`:** locked-файлы, firewalled-child и
  отсутствие обфускации — ограничения библиотеки; исправляются PR-ами в апстрим, не здесь.
- **Один аккаунт Soulseek:** второй вход тем же логином вытесняет демон.
- **Гарантии — про kill процесса, не про отключение питания.** Содержимое `.part`
  манифестом не хешируется: целостность дают TCP и финальная проверка файла.
- При параллельных поисках число потоков пиров кратковременно растёт заметно выше
  idle-базы; после idle-окна они гасятся.

## Разработка

```bash
cargo fmt --all --check
cargo clippy --all-targets --all-features --locked -- -D warnings
cargo test --all-targets --locked
```

CI: `Rust checks` (fmt, clippy `-D warnings`, тесты, release-сборка, бюджет размера бинаря,
бюджет крейтов), `MSRV 1.91`, `MCP adapter checks`, `OpenAPI drift`, `cargo audit`.

## Лицензия

MIT — см. [LICENSE](LICENSE) и [THIRD_PARTY_LICENSES.md](THIRD_PARTY_LICENSES.md).
Зависимость [`soulseek-rs-lib`](https://github.com/michel/soulseek-rs) — тоже MIT.

Автор — Дима ([@Cor6enDa11as](https://github.com/Cor6enDa11as)), соавтор разработки —
Hermes Agent ([Nous Research](https://nousresearch.com)).
