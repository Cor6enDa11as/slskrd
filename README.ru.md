# slskrd

[![CI](https://github.com/Cor6enDa11as/slskrd/actions/workflows/ci.yml/badge.svg)](https://github.com/Cor6enDa11as/slskrd/actions/workflows/ci.yml)
[![license: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

[English](README.md) · **Русский**

**Headless-демон Soulseek на Rust, чей HTTP API — drop-in для `/api/v0` slskd** — движок
загрузок для автоматизации (тулинг в духе Lidarr, агенты, cron, свои скрипты), а не ещё один
десктопный клиент. Запуск: `docker compose -f examples/compose.yaml up -d --build` после двух
файлов из [«Быстрого старта»](#быстрый-старт-три-команды).

Один статический musl-бинарь под arm64/x86_64 (MIT, без рантайм-зависимостей, **меньше 6 МБ**
по гейту CI, **RSS 4,9 МБ в простое**), совместимость измерена на четырёх живых клиентах —
soularr, aurral, Tubifarry и Soulbeet, прогоны записаны в
[docs/compat-matrix.md](docs/compat-matrix.md) — и [MCP-адаптер](mcp/README.md) с
**23 инструментами**: агент ищет и скачивает без реализации протокола и без опроса. Рестарт,
включая `SIGKILL`, сохраняет очередь и докачивает незавершённое с того же байтового оффсета.

Сам протокол живёт в [`soulseek-rs-lib`](https://github.com/michel/soulseek-rs) (MIT,
© Michel de Graaf). `slskrd` — операционный слой поверх неё: очередь загрузок, состояние на
диске, HTTP API, страница статуса и необязательный [MCP-адаптер](mcp/README.md).

## Быстрый старт: три команды

Демон сам требует две вещи, а не compose: на внешнем бинде без API-токена он отказывается
стартовать (`src/config.rs`), а на внешнем бинде со стандартной парой `admin`/`admin` —
падает с кодом 2 (`src/main.rs`, `web_auth.default_password_exposed`). Контейнер слушает
`0.0.0.0`, поэтому [`examples/compose.yaml`](examples/compose.yaml) требует оба значения
явно, через `:?`, вместо тихого отказа в логе контейнера.

```bash
# 1. секреты и конфиг: SLSKRD_PASSWORD, SLSKRD_API_TOKEN, SLSKRD_WEB_USERNAME/PASSWORD
cp examples/slskrd.env examples/.env && cp examples/slskrd.docker.toml examples/slskrd.toml  # поправьте username
# 2. сборка и запуск
docker compose -f examples/compose.yaml up -d --build
# 3. одноразовый веб-вход внутри контейнера (действует без рестарта)
docker exec -it <container> slskrd reset-password /etc/slskrd/slskrd.toml
```

Третья команда печатает одноразовый 32-символьный hex-пароль для `admin`; войдите на
`http://127.0.0.1:5030/` и задайте свою пару в «Настройках». Она пишет
`<state_dir>/web_auth.json` (0600), который на следующем входе важнее `SLSKRD_WEB_*` — поэтому
это и путь восстановления, если пара потеряна или нужно снять TOTP. `<container>` берётся из
`docker compose ps`. Секреты держать в `.env`, а не в TOML; оба требования выше проверяет сам
демон, и контейнер без них либо не стартует, либо падает с кодом 2. API публикуется только на
loopback хоста; если он нужен другим машинам — ставьте реверс-прокси.

### Без Docker

```bash
# статический бинарь (amd64; на arm64 — slskrd-aarch64-unknown-linux-musl)
curl -fLO https://github.com/Cor6enDa11as/slskrd/releases/latest/download/slskrd-x86_64-unknown-linux-musl
sudo install -m 0755 slskrd-x86_64-unknown-linux-musl /usr/local/bin/slskrd
sudo ./deploy/install.sh --binary /usr/local/bin/slskrd
sudoedit /etc/slskrd/slskrd.toml /etc/slskrd/env
sudo systemctl start slskrd
```

Unit-файл — [`deploy/slskrd.service`](deploy/slskrd.service). Минимальный конфиг:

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

## Что готово, чего нет

| Возможность | Сейчас |
| --- | --- |
| Поиск — обычный (`POST /api/searches`) и живой через SSE (`GET /api/searches/stream`), фильтры lossless / свободный слот, дедупликация, 4 одновременно | ✅ |
| Заказ файла, батча или целой папки; автоподбор пира по lossless, слоту, скорости, качеству и истории, с переходом к следующему | ✅ |
| Отмена, повтор, пауза/возобновление под тем же id, приоритеты `0..=9`, перестановка очереди | ✅ |
| Обзор чужой библиотеки (полное дерево, содержимое папки, заказ альбома/папки одним вызовом) и репутация с банами | ✅ |
| slskd-совместимый `/api/v0` — **19 путей / 24 операции**, зафиксировано гейтом `OpenAPI drift` | ✅ drop-in для soularr, aurral, Tubifarry и Soulbeet |
| Журнал событий (`GET /api/v0/events`) и те же события через SSE (`GET /api/events/stream`) | ✅ |
| Crash-safe состояние: атомарный `state.json`, докачка с оффсета после `SIGKILL` | ✅ |
| Вебхуки, метрики Prometheus, JSON-логи, диагностика; TOTP с резервными кодами, роли API-ключей с CIDR, TLS-листенер | ✅ |
| MCP-адаптер для агентов ([23 инструмента](mcp/README.md)) | ✅ |
| `PUT /api/v0/shares` (режим managed-shares) | ❌ вне скоупа |
| Чат, комнаты, личные сообщения | ❌ не планируется |
| Остальной API slskd «на всякий случай» | ❌ только подмножество, осознанно |
| Веб-морда шире основных экранов владельца | ❌ заморожена: рабочий интерфейс, новых вкладок нет ([ROADMAP](ROADMAP.md)) |

Число путей `v0` — это реально реализованная поверхность, а не размер API slskd; весь демон
отдаёт 60 путей / 70 операций, они перечислены в [`docs/api.md`](docs/api.md) и
[`docs/openapi.json`](docs/openapi.json).

## Совместимость со slskd — измеренная

Совместимость с `v0`-API мало что значит, пока её не прогонит живой клиент. Три прогнали,
каждый прогон записан с кодами ответов и счётчиками в
[docs/compat-matrix.md](docs/compat-matrix.md):

| Клиент | Что прогоняли | Результат |
| --- | --- | --- |
| **soularr** (немодифицированный upstream) + настоящий Lidarr | Полный цикл: поиск → выбор → постановка → загрузка | **10 из 10 файлов, 468 МБ**, все записи `completed/succeeded` |
| **aurral** (музыкальный сервер) | Подключение, поиск, responses, постановка, transfers, очистка завершённых, журнал событий | Все вызываемые им ручки работают — **кроме `PUT /api/v0/shares`** (только режим managed-shares) |
| **Tubifarry** (плагин Lidarr) | Поиск через indexer из Lidarr | **196 релизов**, которые Lidarr разобрал |

Четвёртому потребителю, **Soulbeet**, шим тоже не нужен: он работает с теми же `v0`-ручками
через `SLSKD_URL` и `SLSKD_API_KEY`, а готовый стек лежит в
[`examples/compose.soulbeet.yaml`](examples/compose.soulbeet.yaml).

Больше обещаний нет: половина Tubifarry «download client» не проверена, а оставшиеся пробелы
перечислены в матрице, а не спрятаны.

## Для агентов

[MCP-адаптер](mcp/README.md) — тонкий stdio-сервер над тем же HTTP API: **23 инструмента**
для поиска (`slskrd_search`, `slskrd_search_live`), fetch, статуса, заказа папки, управления
очередью и репутации пиров. Имена и семантика инструментов заморожены
([ROADMAP](ROADMAP.md)), а `slskrd_wait_for_download` блокируется до завершения передачи —
агенту не нужен поллинг. Возможности и формы запросов/ответов — в
[`docs/agent-guide.md`](docs/agent-guide.md); сам контракт — в
[`docs/openapi.json`](docs/openapi.json).

## Как это проверено

- **411 тестов** в Rust-наборе плюс `fmt`, `clippy -D warnings` и release-сборка в
  `Rust checks`; **порог покрытия 58%** по `src/` — отдельной CI-джобой.
- **Гейты, которые иначе остались бы лозунгами**: `OpenAPI drift` (маршруты против
  `docs/openapi.json`), бюджет `unsafe`-блоков, бюджет бинаря 6 МиБ, бюджет крейтов,
  `MSRV 1.91`, `cargo audit`, `MCP adapter checks`.
- **Фаззинг и ночной soak**: парсеры `state.json`, очереди вебхуков, `destination`, base32
  TOTP и манифеста загрузки; очередь под нагрузкой, отмены, подрезка истории, рестарт и RSS
  (`.github/workflows/fuzz.yml`, `soak.yml`).
- **Живой прод**: один хост, около месяца аптайма и **144 загрузки** за ним; RSS 4,9 МБ в
  простое и пик 15,5 МБ замерены на той же 4-ядерной / 3,6 ГБ машине, а реальный `SIGKILL`
  продолжил загрузки с байтового оффсета.
- **Контейнерный путь**: `bash scripts/compose-smoke.sh` собирает образ и проверяет
  задокументированное поведение, а не просто `cargo build` (см. ниже).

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

## Связка с Soulbeet

Soulbeet работает с slskrd без изменений: `SLSKD_URL=http://slskrd:5030`,
`SLSKD_API_KEY=<api_token>`, а `v0_download_dir` указывает на тот же каталог, который
Soulbeet монтирует как `DOWNLOAD_PATH`. Готовый стек — `examples/compose.soulbeet.yaml`.

## Документация

- [Руководство администратора](docs/admin-guide.ru.md) · [English](docs/admin-guide.md)
- [Безопасность](docs/security.md) — три секрета, что проверяется, что осознанно нет
- [HTTP API](docs/api.md) — маршруты, права, коды ошибок, примеры curl
- [Архитектура](docs/architecture.md) — модули, очередь, персистентность, инварианты
- [Агентские сценарии](docs/agent-guide.md) · [Вебхуки](docs/webhooks.md) · [CHANGELOG](CHANGELOG.md)
- [MCP-адаптер](mcp/README.md) · [План работ](ROADMAP.md)

## Ограничения (честно)

- **Только Unix** — приём передач опирается на `openat`/`flock`.
- **`/api/v0` — подмножество slskd**, а не весь его API (см. таблицу выше); чата и комнат
  там нет и не планируется.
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
бюджет крейтов), `Coverage` (порог 58%), `MSRV 1.91`, `MCP adapter checks`, `OpenAPI drift`,
`cargo audit`, `Compose smoke` (контейнерный путь, одна команда), а также ночные workflow
`cargo-fuzz` и `Soak`.

## Лицензия

MIT — см. [LICENSE](LICENSE) и [THIRD_PARTY_LICENSES.md](THIRD_PARTY_LICENSES.md).
Зависимость [`soulseek-rs-lib`](https://github.com/michel/soulseek-rs) — тоже MIT.

Автор — Дима ([@Cor6enDa11as](https://github.com/Cor6enDa11as)), соавтор разработки —
Hermes Agent ([Nous Research](https://nousresearch.com)).
