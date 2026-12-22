# slskrd

[![CI](https://github.com/Cor6enDa11as/slskrd/actions/workflows/ci.yml/badge.svg)](https://github.com/Cor6enDa11as/slskrd/actions/workflows/ci.yml)
[![license: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

[English](README.md) · **Русский**

Компактный демон **Soulseek с HTTP API**, устойчивый к обрывам сессии, на Rust поверх
[`soulseek-rs-lib`](https://github.com/michel/soulseek-rs) (MIT, © Michel de Graaf).

Сам протокол Soulseek живёт в библиотеке. `slskrd` добавляет вокруг неё эксплуатационный
слой: конфигурацию, постоянное состояние загрузок, очередь с приоритетами и автоподбором
пиров, репутацию и баны пиров, HTTP/SSE API, встроенную веб-страницу статуса и
опциональный [MCP-адаптер](mcp/README.md) для агентских сценариев.

> **Статус: Beta.** Демон работает в личной production-эксплуатации, в CI есть
> автоматические проверки Rust и MCP, но API намеренно небольшой и может меняться до 1.0.
> **Только Unix** — admission передач опирается на POSIX-примитивы (`openat`, `flock`).

![Панель загрузок slskrd](docs/screenshots/downloads.png)

![Живой поиск slskrd](docs/screenshots/search.png)

![Репутация пиров slskrd](docs/screenshots/peers.png)

## Что умеет

- **Поиск по сети.** Блокирующий JSON-поиск (`POST /api/searches`) и живой SSE-поиск
  (`GET /api/searches/stream`) с фильтрами lossless, свободных слотов и дедупликации.
  Одновременно работают до **4** живых поисков; пятый получает
  `429 too_many_live_searches`.
- **Загрузка с автоподбором.** Запрос без указания пира ищет по сети, предпочитает
  lossless-кандидатов, ранжирует по свободному слоту, скорости, качеству и истории пира
  и переходит к следующему кандидату, если пир не отдал файл. Загрузка с известного пира
  и пути — тоже один запрос.
- **Fetch в один вызов.** `POST /api/fetch` ищет и запускает загрузку одним запросом,
  возвращая готовый путь или id загрузки для опроса.
- **Управление очередью.** Приоритеты `0..=9` (больше — раньше), полная перестановка
  внутри приоритета, пауза/возобновление без потери `.part`-файлов, повтор проваленной
  загрузки с другим пиром.
- **Репутация и баны пиров.** Попытки, успехи, провалы, битые файлы, последняя ошибка и
  средняя скорость переживают перезапуск. Забаненные пиры не попадают в автоподбор и
  скрываются из поиска.
- **Просмотр библиотек пиров.** Полное дерево каталогов, файлы одной папки и заказ всей
  папки/альбома одним вызовом. Молчащие пиры дают retryable `503`, а не бесконечное
  ожидание.
- **slskd-совместимый API.** `/api/v0` покрывает подмножество, нужное Soulbeet и похожим
  клиентам slskd 0.26.
- **Устойчивость к сбоям.** Версионированный снимок `state.json` с атомарной заменой и
  fsync, миграция со старых файлов, сообщение о деградации и докачка `.part`-файлов по
  манифесту «пир/путь/размер».
- **Эксплуатация из коробки.** TOML-конфиг, секреты через окружение, тёмная/светлая
  страница статуса на `/`, метрики Prometheus на `/api/metrics`, список/отмена отдач и
  HTTP-webhook при терминальном исходе загрузки.

## Зачем ещё один демон Soulseek

Self-hosted клиенты Soulseek уже есть (`slskd`, `slskr`). Этот проект вырос из трёх
практических проблем:

- **Мёртвая сессия молчала.** Демон продолжал отвечать на `/api/status`, а поиск отдавал
  ноль результатов без ошибки. `slskrd` следит за сессией, переподключается и завершает
  процесс, чтобы systemd перезапустил его, если сервер отказал в повторном логине.
- **Копились потоки peer-акторов.** Библиотека держит поток на каждого пира, ответившего
  на поиск, пока не истечёт idle-окно; сотни пиров на поиск могут исчерпать лимит
  потоков. `slskrd` отслеживает пиров и лениво запрашивает их повторно, чтобы устаревшие
  акторы завершались. Замеры, включая временный пик при живом поиске, — в разделе
  [Потребление ресурсов](#потребление-ресурсов-замеры).
- **Не хватало автоподбора.** `POST /api/downloads` без `user` ищет, предпочитает
  lossless, ранжирует кандидатов и пробует другого пира при провале передачи.

## Быстрый старт

### Docker / Compose

```bash
cd examples
cp slskrd.env .env                  # задать SLSKRD_PASSWORD, SLSKRD_API_TOKEN
cp slskrd.docker.toml slskrd.toml   # задать username, share_dirs, пути
docker compose up -d --build
```

Образ собирается из `Dockerfile`, работает от непривилегированного пользователя `slskrd`;
через buildx его можно собрать для `amd64`/`arm64`. Монтируйте `/srv/slskrd/downloads`,
`/var/lib/slskrd` и папку с музыкой. Внутри контейнера API слушает `0.0.0.0:5030`,
поэтому публикуйте порт только на loopback хоста и оставляйте `SLSKRD_API_TOKEN`
заданным.

```bash
docker build -t slskrd:local .
docker run --rm --env-file examples/slskrd.env \
  -p 127.0.0.1:5030:5030 \
  -v "$PWD/examples/slskrd.docker.toml:/etc/slskrd/slskrd.toml:ro" \
  -v slskrd-state:/var/lib/slskrd \
  -v slskrd-downloads:/srv/slskrd/downloads \
  slskrd:local
```

### Готовый бинарник

В [релизах](https://github.com/Cor6enDa11as/slskrd/releases) публикуются статические
`musl`-бинарники для `x86_64` и `aarch64` и `SHA256SUMS`:

```bash
curl -fLO https://github.com/Cor6enDa11as/slskrd/releases/latest/download/slskrd-x86_64-unknown-linux-musl
curl -fLO https://github.com/Cor6enDa11as/slskrd/releases/latest/download/SHA256SUMS
sha256sum -c SHA256SUMS --ignore-missing
sudo install -m 0755 slskrd-x86_64-unknown-linux-musl /usr/local/bin/slskrd
sudo ./deploy/install.sh --binary /usr/local/bin/slskrd   # unit + шаблоны конфига
```

### Сервис systemd

```bash
cargo build --release --locked
sudo ./deploy/install.sh
sudoedit /etc/slskrd/slskrd.toml /etc/slskrd/env   # username, пути, пароль, токен
sudo systemctl start slskrd
```

`deploy/install.sh` ставит бинарник в `/usr/local/bin/slskrd`, устанавливает unit
`deploy/slskrd.service`, создаёт из `examples/` файлы `/etc/slskrd/slskrd.toml` и
`/etc/slskrd/env` (режим `0600`), если их нет, и включает unit. Он не запускает сервис,
пока в конфиге остались placeholder-значения. Для готового бинарника передайте
`--binary /path/to/slskrd`.

Штатный unit задаёт ограничения (`MemoryMax=256M`, `TasksMax=256`, `LimitNOFILE=8192`) и
перезапускает сервис при падении. Пароль и API-токен читаются из `/etc/slskrd/env`, а не
хранятся в unit-файле.

### Сборка из исходников

```bash
cargo build --release --locked          # бинарник: target/release/slskrd
SLSKRD_PASSWORD='...' ./target/release/slskrd /etc/slskrd/slskrd.toml
```

## Конфигурация

Используйте абсолютные пути. Минимальный конфиг:

```toml
# /etc/slskrd/slskrd.toml
http_bind = "127.0.0.1:5030"
listen_port = 2234
username = "your-soulseek-login"
download_dir = "/var/lib/slskrd/downloads"
state_dir = "/var/lib/slskrd"
share_dirs = ["/srv/music"]
max_active_downloads = 3
```

Секреты можно задать через окружение (`SLSKRD_USERNAME`, `SLSKRD_PASSWORD`,
`SLSKRD_API_TOKEN`) или в конфиге; значение из окружения используется, если поле в
конфиге пустое. Пароль и API-токен лучше держать в окружении.

Логи пишутся через `tracing` в stderr/journald; `RUST_LOG` задаёт фильтр (по умолчанию
`info`). `SLSKRD_LOG_FORMAT=json` включает построчные JSON-события для разработки —
с полями `event`, `download_id`, `peer`, `reason_code`, `error`.

| Ключ | По умолчанию | Описание |
|------|--------------|----------|
| `http_bind` | `127.0.0.1:5030` | Адрес HTTP API. По умолчанию только loopback. |
| `server_address` | `server.slsknet.org:2416` | Сервер Soulseek в формате `host:port`. |
| `listen_port` | `2234` | Локальный порт для пиров. |
| `username` | — | Логин Soulseek; или `SLSKRD_USERNAME`. |
| `password` | — | Пароль Soulseek; или `SLSKRD_PASSWORD`. Лучше через окружение. |
| `download_dir` | `/var/lib/slskrd/downloads` | Готовые файлы и незавершённые `.part`. |
| `state_dir` | `/var/lib/slskrd` | Каталог с `state.json`. |
| `share_dirs` | `[]` | Папки, расшариваемые в сеть. |
| `api_token` | — | Токен для `Bearer` / `X-Api-Key`; или `SLSKRD_API_TOKEN`. **Обязателен**, если `http_bind` не loopback. |
| `max_active_downloads` | `3` | Сколько передач может идти одновременно. |
| `transfer_timeout_seconds` | `300` | Бюджет передачи/прогресса до остановки. |
| `remote_queue_timeout_seconds` | `1800` | Отдельный бюджет ожидания в очереди у пира; `0` отключает его. |
| `search_timeout_seconds` | `15` | Окно поиска по умолчанию. |
| `browse_timeout_seconds` | `90` | Ожидание листинга/содержимого папки от пира. |
| `v0_download_dir` | `download_dir` | Корень стейджинга `/api/v0`: `<root>/<destination>/<basename>`. Укажите путь, который клиент монтирует как `DOWNLOAD_PATH`. |
| `webhook_urls` | `[]` | HTTP-endpoint'ы, получающие JSON POST при терминальном исходе загрузки. Только `http://`. |

## Примеры использования

Все примеры предполагают `http_bind = "127.0.0.1:5030"`. Если задан `api_token`, добавьте
`-H "Authorization: Bearer $SLSKRD_API_TOKEN"` (или `-H "X-Api-Key: $SLSKRD_API_TOKEN"`).

```bash
# Блокирующий поиск
curl -s -X POST localhost:5030/api/searches \
  -H 'Content-Type: application/json' \
  -d '{"query":"korn","limit":20,"lossless_only":true}'

# Живой поиск: частичные результаты по мере ответов пиров (SSE)
curl -N -H "Accept: text/event-stream" \
  'localhost:5030/api/searches/stream?query=korn&limit=20&timeout_seconds=10'

# Найти и скачать одним вызовом (lossless предпочтительно; готовый путь или id для опроса)
curl -s -X POST localhost:5030/api/fetch \
  -H 'Content-Type: application/json' \
  -d '{"query":"Korn Blind","lossless":true,"wait_seconds":30}'

# Автоподбор пира по поиску
curl -s -X POST localhost:5030/api/downloads \
  -H 'Content-Type: application/json' \
  -d '{"remotePath":"Korn Blind","want_lossless":true}'

# Загрузка с известного пира
curl -s -X POST localhost:5030/api/downloads \
  -H 'Content-Type: application/json' \
  -d '{"user":"somepeer","remotePath":"music\\\\Korn\\\\Korn - 01 - Blind.flac"}'

# Просмотр пира, содержимое папки, заказ всего альбома
curl -s localhost:5030/api/users/somepeer/folders
curl -s 'localhost:5030/api/users/somepeer/folders/contents?folder=music%5CKorn%5CKorn'
curl -s -X POST localhost:5030/api/users/somepeer/folder-order \
  -H 'Content-Type: application/json' \
  -d '{"folder":"music\\\\Korn\\\\Korn"}'

# Пауза / возобновление / повышение приоритета
curl -s -X POST localhost:5030/api/downloads/<id>/pause
curl -s -X POST localhost:5030/api/downloads/<id>/resume
curl -s -X POST localhost:5030/api/downloads/<id>/priority \
  -H 'Content-Type: application/json' -d '{"priority":9}'

# Бан пира
curl -s -X POST localhost:5030/api/peers/somepeer/ban \
  -H 'Content-Type: application/json' -d '{"reason":"corrupt files"}'
```

### Поведение очереди и пиров

- Приоритет — `0..=9`; больший приоритет стартует раньше, внутри одного приоритета —
  FIFO. `POST /api/queue/reorder` принимает полный текущий набор ожидающих id и меняет
  порядок внутри слоя приоритета.
- Пауза сохраняет `.part`-файл и освобождает активный слот. Возобновление возвращает тот
  же id в очередь и продолжает с существующего partial.
- Отмена загрузки в очереди, на паузе или активной помечает её `cancelled` и ровно один раз
  отправляет настроенный webhook. Завершённые записи отменить нельзя.
- Бан сохраняет историю статистики пира. Забаненные пиры исключаются из автоподбора,
  retry и выдачи поиска; явная загрузка с забаненного пира всё ещё возможна.
- Повтор проваленной загрузки сохраняет исходный формат и ищет тот же трек, предпочитая
  другого пира и тот же размер/качество.

## HTTP API

Все ответы API — JSON, кроме SSE (`/api/searches/stream`), метрик Prometheus
(`/api/metrics`) и HTML-страницы на `/`. Если задан `api_token`, каждый запрос к
`/api/*` требует `Authorization: Bearer <token>` или `X-Api-Key: <token>`.

| Метод | Путь | Назначение |
|-------|------|------------|
| GET | `/api/status` | Версия, число активных/ожидающих, последняя ошибка, деградация сохранения |
| GET | `/api/stats` | Uptime, потоки, память, счётчики очереди, истории и коды ошибок |
| GET | `/api/diagnostics` | Диагностика для разработки: коды ошибок, последние failed-загрузки, топ проблемных пиров, retry/поиск/сессия |
| GET | `/api/config` | Эффективный конфиг без секретов |
| GET | `/api/metrics` | Метрики в текстовом формате Prometheus |
| POST | `/api/searches` | `{"query":"...", "limit":50, "dedupe":false, "lossless_only":false, "free_slot_only":false}` — блокирующий поиск по сети |
| GET | `/api/searches/stream?query=...` | Живой SSE-поиск: `event: results` (`complete:false`), затем `event: done` (`complete:true`) или `event: error`. Принимает `limit`, `dedupe`, `lossless_only`, `free_slot_only`, `timeout_seconds`. Не более 4 потоков одновременно. |
| POST | `/api/fetch` | `{"query":"...", "lossless":true, "wait_seconds":30}` — найти и запустить загрузку одним вызовом |
| POST | `/api/downloads` | Явный пир/путь: `{"user":"...", "remotePath":"...", "size":0, "attribs":{...}}`; или автоподбор: `{"remotePath":"...", "want_lossless":true}` |
| GET | `/api/downloads` | История загрузок; записи содержат `attribs`, если они известны от пира |
| GET | `/api/downloads/{id}` | Одна запись загрузки |
| DELETE | `/api/downloads/{id}` | Отменить running/queued/paused загрузку (терминальные записи отклоняются) |
| POST | `/api/downloads/cancel` | `{"id":"..."}` — тот же исход отмены |
| DELETE | `/api/downloads/{id}?files=true` | Удалить завершённую запись; `files=false` оставляет каталог загрузки |
| POST | `/api/downloads/delete` | `{"ids":[...]}` или `{"all":true,"status":"failed"}` — пакетное удаление записей (и каталогов, если не `files:false`) |
| POST | `/api/downloads/{id}/retry` | Повторить проваленную загрузку с другим пиром |
| POST | `/api/downloads/{id}/pause` | Пауза queued/running загрузки с сохранением partial и освобождением слота |
| POST | `/api/downloads/{id}/resume` | Вернуть paused-загрузку в очередь под тем же id |
| POST | `/api/downloads/{id}/priority` | `{"priority":5}` — приоритет очереди `0..=9` (больше — раньше, по умолчанию 5) |
| GET | `/api/queue` | Очередь ожидания по порядку: id, пир, путь, размер, приоритет, позиция |
| POST | `/api/queue/reorder` | `{"ids":[...]}` — полная перестановка ожидающих id (FIFO внутри приоритета) |
| GET | `/api/peers` | Книга репутации пиров (`?limit=200&banned_only=true`) |
| GET | `/api/peers/{user}` | Статистика и статус бана одного пира |
| POST | `/api/peers/{user}/ban` | `{"reason":"..."}` — забанить пира; статистика сохраняется, он исключается из автоподбора/retry и поиска |
| DELETE | `/api/peers/{user}/ban` | Разбанить пира |
| GET | `/api/users/{name}/folders` | Полное дерево каталогов browse-листинга пира с количеством файлов и байтами |
| GET | `/api/users/{name}/folders/contents?folder=` | Файлы одной папки с размером и заявленными пиром аудио-атрибутами |
| POST | `/api/users/{name}/folder-order` | `{"folder":"..."}` — поставить в очередь все аудиофайлы папки |
| GET | `/api/uploads` | Текущие отдачи из расшаренных папок |
| DELETE | `/api/uploads?username=&filename=&remove=` | Остановить отдачу (`remove=false`) или удалить её запись (`remove=true`) |

Семейство browse-вызовов ждёт пира до `browse_timeout_seconds` (по умолчанию 90) и
отвечает `503 {"code":"browse_failed"|"folder_contents_failed"|"folder_order_failed", "retryable":true}`,
если пир молчит. `folder-order` по замыслу частично успешен: в ответе есть счётчики
`ordered`, `already_active`, `failed` и id созданных загрузок. Папка без аудиофайлов
возвращает `400 {"code":"no_audio_files","retryable":false}`.

### Webhooks

Если `webhook_urls` не пуст, терминальный исход загрузки (`succeeded`, `failed` или
`cancelled`) отправляет HTTP POST с JSON-телом:

```json
{
  "event": "download_finished",
  "status": "cancelled",
  "id": "...",
  "user": "...",
  "remote_path": "...",
  "bytes_downloaded": 0,
  "size": 0,
  "local_path": null,
  "error": "..."
}
```

Напрямую поддерживаются только `http://` endpoints; для HTTPS поставьте локальный прокси.
Неудачное подключение ограничено 5 секундами, чтобы недоступный приёмник не блокировал
потоки движка.

### Метрики

`GET /api/metrics` отдаёт gauge-метрики Prometheus без дополнительных зависимостей:
`slskrd_uptime_seconds`, `slskrd_active_downloads`, `slskrd_max_active_downloads`,
`slskrd_pending_downloads`, `slskrd_history_total`, `slskrd_degraded` и
`slskrd_downloads_by_status{status="..."}`.

## slskd-совместимый API (`/api/v0`)

Клиенты для [slskd](https://github.com/slskd/slskd), включая
[Soulbeet](https://github.com/terry90/soulbeet), могут обращаться к `slskrd`. Пути,
аутентификация через `X-API-Key` и JSON-документы соответствуют slskd 0.26; ключ — тот
же `api_token` или `SLSKRD_API_TOKEN`.

```toml
# Куда /api/v0 batches кладут файлы: <v0_download_dir>/<destination>/<basename>.
# Укажите папку, которую клиент монтирует как DOWNLOAD_PATH; пусто — download_dir.
v0_download_dir = "/srv/slskd-staging"
```

| Метод | Путь | Назначение |
|-------|------|------------|
| GET | `/api/v0/session` | Проверка здоровья и API-ключа |
| GET | `/api/v0/application` | Состояние сервера (`isConnected`, `isLoggedIn`) |
| GET | `/api/v0/options` | `directories.downloads`, `transfers.download.retry.attempts` |
| GET | `/api/v0/files/downloads/directories?recursive=false` | Листинг каталога загрузок |
| POST | `/api/v0/searches` | `{"searchText":"..."}` → `201 {"id":"..."}` (асинхронно) |
| GET | `/api/v0/searches/{id}` | `isComplete`, `state`, `responseCount` |
| GET | `/api/v0/searches/{id}/responses` | Файлы, сгруппированные по пирам, в форме slskd |
| PUT | `/api/v0/searches/{id}` | Остановить поиск |
| DELETE | `/api/v0/searches/{id}` | Забыть поиск |
| POST | `/api/v0/transfers/downloads/batches` | Идемпотентная постановка батча (`id` от клиента; повтор → `409`) |
| GET | `/api/v0/transfers/downloads` | Передачи, сгруппированные по пирам и каталогам |
| GET | `/api/v0/transfers/downloads/{user}` | Передачи одного пира (`404`, если их нет) |
| GET | `/api/v0/transfers/downloads/{user}/{id}` | Одна запись передачи |
| DELETE | `/api/v0/transfers/downloads/{user}/{id}?remove=` | Отменить (и при желании удалить запись) |
| GET | `/api/v0/transfers/downloads/{user}/{id}/position` | Позиция в очереди пира числом; `404`, если неизвестна |
| GET | `/api/v0/users/{username}/status` | `{"presence":"Online"}` |

## Общие пути и метаданные

Расшаренные корни с одинаковыми именами получают уникальные числовые суффиксы; обычные
имена вроде `music (2)` зарезервированы, чтобы сгенерированный суффикс не перекрыл их.
Пути, объявляемые пирам, используют обратные слеши между компонентами. Литеральный
обратный слеш в имени файловой системы экранируется как `%5C`, а литеральный процент —
как `%25`. Остальные корректные UTF-8 символы сохраняют написание. Browse-листинги и
запросы передач используют тот же объявляемый путь, и поиск по нему не выполняет
percent-decode.

Это меняет объявляемые пути с процентами или обратными слешами и может менять
сгенерированные суффиксы в конфликтующих наборах корней; старые сохранённые пути таких
файлов нужно обновить. Потеря при конвертации не-UTF-8 имён остаётся ограничением.

## Сохранение и восстановление

`state_dir/state.json` — авторитетный снимок: версия 1 хранит вместе `downloads`,
`pending` и книгу репутации пиров. Сохранение пишет временный файл, синхронизирует его
содержимое, переименовывает поверх снимка и затем синхронизирует каталог. Ошибка записи,
переименования или синхронизации — это ошибка, а не успешный долговечный commit. Эти
гарантии требуют локальной файловой системы/стека, соблюдающего синхронизацию файлов и
каталогов. Запускайте только один демон на `state_dir`.

Если `state.json` не существует, при старте читаются legacy-файлы `downloads.json`
(массив или обёртка `downloads`) и `pending.json`, после чего данные мигрируют в единый
снимок. Старые файлы остаются нетронутыми, но после миграции больше не обновляются и не
являются авторитетными. Перед обновлением или откатом сделайте бэкап всего каталога
состояния.

Повреждённое, нечитаемое или неподдерживаемой версии состояние прерывает запуск до
перезаписи любого снимка; сохраните исходные файлы для ручного восстановления.
Восстановление очереди отклоняет отсутствующие/терминальные записи и несовпадающие
кортежи «пир/путь/размер».

Ошибки сохранения во время работы логируются с путём и видны в `GET /api/status` как
HTTP `503` с `degraded: true` и `persistence_error`. Фоновое сохранение повторяется до
диспетчеризации очереди; новые передачи не стартуют, пока повтор не удался. Ошибки на
стороне запроса возвращают `persistence_failed` вместо успеха; если поле `downloadId`
передано, проверяйте его, а не отправляйте запрос вслепую повторно.

### Прерванные загрузки и partial-файлы

При старте незавершённая загрузка может вернуться в очередь ожидания с исходными id,
пиром, удалённым путём и отдельным каталогом, если найден опознанный обычный непустой
`.part` короче записанного размера передачи. Прогресс восстанавливается по фактической
длине partial, а не по устаревшему счётчику байт. Терминальная история не оживляется, а
восстановленные partial защищены от чистки устаревших файлов при старте. Отсутствующие,
небезопасные или непригодные partial оставляют прерванные передачи явно проваленными;
восстановление никогда не угадывает файл по basename.

Имя partial-файла у библиотеки включает размер передачи, который пир может исправить в
офферате. Отдельный манифест идентичности привязывает полный «пир/путь» и принятый
размер до отправки offset или записи payload. Это позволяет опознать partial, даже если
снимок демона ещё содержит прежний размер. Невалидные или чужие манифесты не дают
откатиться на другой partial. Старые partial без манифеста требуют точно сохранённой
идентичности `transfer_size`. При бэкапе или переносе незавершённых передач храните
каталог загрузок (включая скрытые файлы идентичности) вместе с каталогом состояния.

Содержимое partial не аутентифицируется контрольной суммой манифеста. Офлайн loopback-
тесты покрывают реальную диспетчеризацию и ненулевые wire-offset; тесты с внедрёнными
устаревшими снимками проверяют границу восстановления с исправленным размером. Это не
живой тест SIGKILL внешнего пира и не доказательство выживания при потере питания.

## Потребление ресурсов (замеры)

Замерено на тестовом хосте **18 декабря 2026**, `slskrd v0.4.2` (статический `aarch64`
musl-бинарник, 3.09 МБ), DietPi с Amlogic S905X3 (4 ядра, aarch64), 148 записей истории
и без активных передач:

| Сценарий | Память процесса (PSS/RSS) | Потоки | CPU |
|---|---|---|---|
| Простой, 60 с (31 замер) | среднее **7.8 MiB**, медиана 8.0 MiB, диапазон 7.1–8.5 MiB; анонимный PSS 4.9–6.3 MiB | 17–30 | в среднем 0.053 ядра (5.3% одного ядра) |
| 4 одновременных живых SSE-поиска, 10 с, ~1.2 МБ JSON/SSE (по 50 результатов) | пик **17.3 MiB** | пик **1 020**; через ~3 минуты снова 9–11 | в среднем 0.36 ядра за 10 с (35.9% одного ядра) |
| systemd cgroup за тот же прогон | пик **55.7 MiB**; текущий простой ~10–11 MiB | — | — |

Методика: PSS/RSS из `/proc/<pid>/smaps_rollup`, потоки и `VmHWM` из `/proc/<pid>/status`,
CPU из `/proc/<pid>/stat`; нагрузка — четыре одновременных
`GET /api/searches/stream?...&timeout_seconds=10` с реальными запросами. Пик cgroup
включает kernel/socket/page-cache, а не только PSS процесса. Во время живого поиска
апстрим-библиотека создаёт короткоживущие потоки peer-акторов; демон/библиотека
освобождают их после idle-окна пира, поэтому 1 020 потоков — **временный пик**, а не
устойчивое состояние. Это не бенчмарк пропускной способности загрузок. При развёртывании
с множеством параллельных поисков держите `TasksMax` выше пика (в примере unit в
репозитории стоит 256; подстройте под нагрузку).

## Безопасность

- `http_bind` по умолчанию — loopback (`127.0.0.1:5030`).
- Задайте `api_token` (или `SLSKRD_API_TOKEN`), чтобы требовать bearer-токен на `/api/*`.
- **Запуск с не-loopback `http_bind` без `api_token` запрещён при старте.**
- Пароль Soulseek и API-токен держите в окружении, а не в читаемых всем файлах;
  `deploy/install.sh` создаёт `/etc/slskrd/env` с режимом `0600`.
- Веб-морда **начинает с `admin`/`admin`** — та же пара первого запуска, что у slskd:
  войдите и смените логин с паролем на вкладке **«Настройки»**. Пока это не сделано, UI
  показывает красное предупреждение, а демон пишет его в лог при старте: морду может
  открыть любой, кто дотянется до демона. Сменённые креды хранятся хешем `argon2id` в
  `<state_dir>/web_auth.json` (режим `0600`), пароль в открытом виде не пишется.
- `web_username`/`web_password` (или `SLSKRD_WEB_USERNAME`/`SLSKRD_WEB_PASSWORD`) остаются
  как начальный override для скриптовых установок; после смены в UI действует хеш из файла.
- **HTTPS** — по желанию и по умолчанию выключен: задайте `https_bind` (например
  `0.0.0.0:5031`) и `https_cert`/`https_key` (PEM) — демон поднимет оба листенера: HTTP на
  `http_bind` и TLS на `https_bind`. Пустой сертификат при заданном `https_bind` — ошибка
  старта, а не тихий откат на HTTP. Если TLS уже терминирует Tailscale, nginx или Caddy,
  `https_bind` оставьте пустым.
- **Забыли пароль?** `sudo slskrd reset-password /etc/slskrd/slskrd.toml` запишет
  одноразовый пароль для `admin` (хешем, 0600) и один раз напечатает его в stdout;
  перезапустите демон и смените пароль в «Настройках».
- **Машинные API-ключи с ролями.** Основной `api_token` — администраторский. Дополнительные
  ключи живут в конфиге и по умолчанию `read_only`:
  ```toml
  [api_keys.soulbeet]
  key  = "<16-255 символов>"
  role = "read_only"          # или "administrator"
  cidr = "192.168.1.0/24"     # необязательно, через запятую
  ```
  Ключ `read_only` умеет читать (`GET`) и заказывать загрузки (поиск, `/api/fetch`,
  `/api/v0` поиск/батч), но не удаляет файлы, не трогает очередь и не меняет креды —
  утечка клиентского токена не даёт захватить демон. Смена веб-кредов и
  просмотр/ротация API-ключа доступны **только из веб-сессии** (cookie), никакому ключу.
- Вход выдаёт cookie сессии (`HttpOnly`, `SameSite=Strict`, 30 дней, в памяти: после
  рестарта демона пароль спрашивается снова). Неудачные попытки притормаживаются.
- API-клиенты (Soulbeet, MCP, скрипты) продолжают работать по bearer-токену /
  `X-API-Key` без изменений; без аутентификации доступны только `/api/session`,
  `/api/login`, `/api/logout` и `/api/setup` (последний, как сказано, требует ключ).
- Тема морды по умолчанию — как в системе (`prefers-color-scheme`, с живым обновлением),
  ручной override light/dark; язык — русский или английский, по языку браузера, кнопка
  RU/EN переключает без перезагрузки.
- Webhooks работают только по HTTP. Держите приёмники в доверенной сети или за своим
  локальным HTTPS-прокси.

## Разработка и проверки

```bash
cargo fmt --all --check
cargo clippy --all-targets --all-features --locked -- -D warnings
cargo test --all-targets --locked
cargo build --release --locked
```

CI запускает `Rust checks` (форматирование изменённых файлов, Clippy с `-D warnings`,
тесты, release-сборка), `MSRV 1.91` и `MCP adapter checks`. Опциональный агентский адаптер
описан в [mcp/README.md](mcp/README.md).

## Статус и ограничения

**Beta.** Демон работает в личной production-эксплуатации, но API намеренно небольшой и
интерфейсы могут меняться до 1.0. Известные ограничения описаны в соответствующих
разделах выше: только Unix, slskd-совместимый API покрывает подмножество, временные пики
peer-потоков при параллельных поисках, пока нет живого теста SIGKILL/потери питания и нет
контрольной суммы манифеста для содержимого partial.

## Авторы

- **Дима** ([@Cor6enDa11as](https://github.com/Cor6enDa11as)) — автор, мейнтейнер
- **Hermes Agent** ([Nous Research](https://nousresearch.com)) — соразработчик

## Лицензия

MIT. См. [LICENSE](LICENSE) и [THIRD_PARTY_LICENSES.md](THIRD_PARTY_LICENSES.md).

`slskrd` зависит от [`soulseek-rs-lib`](https://github.com/michel/soulseek-rs) Мишеля де
Граафа (Michel de Graaf), также под MIT.
