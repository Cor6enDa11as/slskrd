# Руководство администратора

Всё, что нужно после `systemctl start slskrd`: вход, смена пароля, машинные ключи, TLS,
бэкапы и диагностика. Установка и полный справочник по конфигу — в
[README.ru.md](../README.ru.md).

English version: [admin-guide.md](admin-guide.md).

## Основы сервиса

```bash
systemctl status slskrd          # состояние, последние строки лога
systemctl restart slskrd         # нужен после правки slskrd.toml
journalctl -u slskrd -f          # живой лог (JSON-строки при SLSKRD_LOG_FORMAT=json)
```

Демон принимает один позиционный аргумент — путь к конфигу (по умолчанию
`/etc/slskrd/slskrd.toml`):

```bash
slskrd /etc/slskrd/slskrd.toml
```

Секреты держите в окружении, а не в TOML: `/etc/slskrd/env` читается systemd-юнитом и
содержит `SLSKRD_USERNAME`, `SLSKRD_PASSWORD`, `SLSKRD_API_TOKEN`, `SLSKRD_WEB_USERNAME`,
`SLSKRD_WEB_PASSWORD` (режим 0600).

## Лимиты ресурсов

В поставляемом юните (`deploy/slskrd.service`) стоят гардрейлы, а не тюнинг: утечка должна
упираться в потолок, а не ронять машину.

| Лимит | Значение | Зачем |
| --- | --- | --- |
| `MemoryMax` | 1 ГБ | в простое ~5 МБ, но 30.12.2026 был реальный всплеск **250 МБ anon** (OOM-kill по cgroup), так что 1 ГБ — стоп-кран с запасом ×4, а не рабочий лимит |
| ~~`MemoryHigh`~~ | не задан | ⛔ считает и **файловый кэш**: при закачке FLAC cgroup держал ~170 МБ кэша при ~8 МБ anon, и High=192 МБ сработал 3352 раза, притормаживая запись — не ставьте его ниже ожидаемого кэша |
| `TasksMax` | 4096 | ⛔ **поток на каждое соединение с пиром** (стек 256 КиБ): один широкий поиск дал **361 поток**. Это пол для систем с необычно низкими дефолтами, а не ручка тюнинга — прежнее значение 256 было в 16 раз ниже дефолта дистрибутива и заставляло поиск тихо терять пиров |
| `LimitNOFILE` | 65536 | по дескриптору на соединение, с запасом |

Поднимайте `TasksMax` и `LimitNOFILE`, если много параллельных передач и большая шара. В Docker
те же гардрейлы — `mem_limit`, `memswap_limit`, `pids_limit` (см. `examples/compose.yaml`).
Текущие значения видны в `GET /api/metrics` как `slskrd_threads` и `slskrd_rss_bytes`.

## Вход в веб-морду

1. Откройте морду (`http://127.0.0.1:5030/`, либо через Tailscale/прокси — см.
   [security.md](security.md)).
2. Первый запуск: `admin` / `admin`. Пока действует стандартная пара, в шапке висит
   красная кнопка `admin/admin — сменить`, а при каждом старте в лог пишется WARN.
3. **Настройки** → «Логин и пароль веб-морды»: текущий пароль, новый логин, новый пароль
   (от 8 символов), повтор → **Сохранить**. Текущая сессия остаётся, все остальные
   отзываются. Креды хранятся хешем argon2id в `<state_dir>/web_auth.json` (0600).
4. Сессии живут в памяти (30 дней). После рестарта демона пароль спрашивается снова —
   так и задумано: рестарт = повторный вход, никакого долгоживущего токена в базе.

## Забыли пароль

```bash
sudo slskrd reset-password /etc/slskrd/slskrd.toml
# напечатает: Новый пароль веб-морды: <32 hex-символа>
```

**Рестарт не нужен.** Демон перечитывает `web_auth.json` при следующем входе, живые сессии
снимаются самим Reset, незавершённый TOTP снимается (тесты
`reset_takes_effect_without_restart`, `reset_kills_live_sessions`).

Команда читает из TOML только `state_dir`, записывает одноразовый хеш для `admin` и печатает
пароль **один раз** в stdout (в журнал он не попадает). Войдите им и смените пару в
«Настройках». Восстановления по e-mail и кнопки сброса в UI нет сознательно: корень доверия —
доступ к шеллу на хосте.

## Двухфакторный вход (TOTP)

RFC 6238: 6 цифр, шаг 30 с, допуск ±1 шаг, 160-бит секрет. Ничего не уходит с хоста: секрет
хранится в `<state_dir>/web_auth.json` (0600), коды считает любое приложение-аутентификатор
(Aegis, 1Password, KeePassXC, Google Authenticator).

«Настройки» → *Двухфакторный вход*:

1. **Включить** (нужен текущий пароль) → панель показывает base32-секрет и ссылку
   `otpauth://`. QR-кода нет: CSP запрещает внешние скрипты, кодировщик не вшит — вводите
   секрет в приложение или открывайте ссылку.
2. Введите текущий код → **Подтвердить**. Десять резервных кодов показываются **один раз**,
   на диске только их argon2id-хеши. Потеряли список — кодов нет; путь восстановления —
   `reset-password`, он снимает TOTP вместе с паролем.
3. Вход становится двухшаговым: пароль, затем шесть цифр или один резервный код (сгорает
   при использовании). Неверный пароль и неверный код отвечают одинаково `bad_credentials`;
   повторные неверные коды троттлятся тем же счётчиком по IP, что и пароли.
4. **Выключить** — только по живому коду; один пароль фактор не снимает.

TOTP привязывается только к реальному файлу кред: на встроенном `admin`/`admin` API
отказывает (`slskrd reset-password` — обратный путь, если секрет или приложение потеряны; он
печатает, что TOTP снят).

## Машинные API-ключи

Люди входят cookie-сессией; скрипты, Soulbeet и MCP-сервер используют ключи.

| Ключ | Где задаётся | Роль |
| --- | --- | --- |
| `api_token` (`SLSKRD_API_TOKEN`) | конфиг/env, ротация в «Настройках» | администратор |
| `[api_keys.<имя>]` | только конфиг | `read_only` (по умолчанию) или `administrator` |

```toml
# /etc/slskrd/slskrd.toml
[api_keys.soulbeet]
key  = "0123456789abcdef0123456789abcdef"   # 16..255 символов, уникальный
role = "read_only"                          # read_only | administrator
cidr = "192.168.1.0/24,10.0.0.0/8"           # необязательно; пусто = любой адрес
```

Клиент передаёт ключ как `X-API-Key: <ключ>` или `Authorization: Bearer <ключ>`

`read_only` может:

- `GET` что угодно (status, stats, diagnostics, downloads, peers, settings, чтение `/api/v0`);
- `POST /api/searches`, `/api/fetch`, `/api/downloads`, `/api/v0/searches`,
  `/api/v0/transfers/downloads/batches`, `/api/v0/transfers/downloads/{user}`,
  `/api/users/{name}/folder-order`, `/api/v0/users/{user}/directory` — читать каталог пира и
  заказывать файл или папку: в этом и состоит «читать и заказывать» для этой роли;
- `PUT`/`DELETE /api/v0/searches/{id}` и `DELETE /api/v0/transfers/downloads/{user}/{id}` —
  остановить или убрать свой поиск и отменить одну свою загрузку: так клиент (Soulbeet)
  завершает цикл, который сам начал.

`read_only` **не может** удалять файлы, повторять/паузить загрузки, менять порядок
очереди, банить пиров и трогать креды/ключи — на это `403 forbidden_for_read_only_key`.

CIDR сверяется с адресом TCP-пира. За обратным прокси это адрес прокси, поэтому в такой
схеме ограничение по сети делайте на прокси.

### Ротация администраторского ключа

«Настройки» → «API-ключ» → **Перегенерировать**. Новый ключ пишется в
`<state_dir>/api_token` (0600) и действует сразу, без рестарта; старый умирает. Файл важнее
`api_token` в конфиге и `SLSKRD_API_TOKEN`; удалите файл и перезапустите, чтобы вернуться к
конфигу.

После ротации обновите Soulbeet, MCP-сервер и все скрипты — до этого они получают `401`.
Браузер не страдает (cookie-сессия).

### Чего API-ключ не может никогда

`POST /api/credentials`, `GET /api/apikey` и `POST /api/apikey/rotate` — **только из
сессии**: любой ключ, включая администраторский, получает `403 session_required`. Утечка
ключа не даёт захватить веб-админа.

## HTTPS

TLS — опция, по умолчанию выключен. Две рабочие схемы:

1. **TLS терминируется спереди** (Tailscale Serve/Funnel, nginx, Caddy, Traefik): оставьте
   `http_bind = "127.0.0.1:5030"` и `https_bind` пустым. Так сделано на эталонном хосте —
   Tailscale выдаёт валидный сертификат и ограничивает доступ tailnet'ом.
2. **TLS в самом демоне** (обычная локалка без прокси):

```toml
https_bind = "0.0.0.0:5031"
https_cert = "/etc/slskrd/tls/fullchain.pem"
https_key  = "/etc/slskrd/tls/privkey.pem"
```

PEM-файлы читаются при старте; `https_bind` без `https_cert`/`https_key` — ошибка валидации
конфига (код 2), нечитаемые PEM — код 7; тихого отката на HTTP нет. Оба листенера работают
одновременно, автоматического редиректа нет — если нужен только HTTPS, привяжите HTTP к
loopback.

Источники сертификата: `tailscale cert <имя>`, `certbot certonly` / Caddy для публичных
имён, `openssl req -x509 …` для лаборатории (браузер будет ругаться). Крипто-провайдер —
`ring`, только TLS 1.2/1.3.

## Бэкапы и откат

```bash
D=/mnt/ssd/dietpi_userdata/slskrd-backup-$(date +%F)
mkdir -p "$D"
cp -a /usr/local/bin/slskrd          "$D/"
cp -a /var/lib/slskrd/state.json     "$D/"
cp -a /etc/slskrd/slskrd.toml        "$D/"
cp -a /etc/slskrd/env                "$D/"      # содержит секреты
```

`state.json` хранит загрузки, очередь, репутацию пиров и баны; `.part`-файлы в
`download_dir` докачиваются по манифесту «пир/путь/размер». `web_auth.json` и `api_token`
восстанавливать из старого бэкапа не нужно — это вернёт старые креды.

Откат: остановить сервис, вернуть прежний бинарник через `install -m 0755`, восстановить
`state.json`/конфиг/env, `systemctl start slskrd`.

## Обновления

```bash
cd /tmp && mkdir -p rel && cd rel
curl -sSLO https://github.com/Cor6enDa11as/slskrd/releases/download/vX.Y.Z/SHA256SUMS
curl -sSLO https://github.com/Cor6enDa11as/slskrd/releases/download/vX.Y.Z/slskrd-aarch64-unknown-linux-musl
grep aarch64 SHA256SUMS | sha256sum -c -
install -m 0755 slskrd-aarch64-unknown-linux-musl /usr/local/bin/slskrd
systemctl restart slskrd && curl -s http://127.0.0.1:5030/healthz
```

Сначала бэкап (см. выше). Для того же тега публикуется `x86_64-unknown-linux-musl`, а
`ghcr.io/cor6enda11as/slskrd:latest` — multi-arch контейнер.

## Вебхуки

Терминальные исходы (`succeeded`, `failed`, `cancelled`) можно получать пуш-запросом вместо
опроса: `webhook_urls`, `webhook_events`, `webhook_attempts` (1..10, линейный бэкофф с
потолком 2 с) и `webhook_token` → заголовок `X-Slskrd-Token`. Последние 50 доставок и
счётчики по адресам — `GET /api/webhooks`; в Prometheus
`slskrd_webhook_deliveries_total` / `slskrd_webhook_failures_total`. Формат тел и случай
«файл из очереди так и не начался» — [webhooks.md](webhooks.md).

## Диагностика

| Проверка | Команда | Что показывает |
| --- | --- | --- |
| Живость | `curl -s localhost:5030/healthz` | процесс принимает HTTP, без авторизации |
| Версия, счётчики | `curl -s -H "X-API-Key: $K" localhost:5030/api/status` | версия, аптайм, активные/в очереди, последняя ошибка, деградация персистенции |
| Итоги | `…/api/stats` | поиски, байты, пиры, слоты |
| Почему не качает | `…/api/diagnostics` | `failures_by_code`, последние сбои, худшие пиры, счётчики поиска/сессии/персистенции |
| Prometheus | `…/api/metrics` | метрики под тем же ключом |
| Настройки | `…/api/settings` | пути, порты, `api_key_set`, `machine_keys`, `default_password` |
| Логи | `journalctl -u slskrd -n 200` | JSON-события: `web_auth.*`, `api_key.rotated`, поиски/трансферы |

`/api/*` требует ключ или cookie; `/healthz` и `/` — нет.

### Частые ошибки

| Ответ | Что значит / что делать |
| --- | --- |
| `401 unauthorized` | нет/неверный ключ или истекла сессия — войдите или используйте валидный ключ |
| `403 session_required` | попытка сменить креды/ключ через API-ключ — делайте это в браузере |
| `403 forbidden_for_read_only_key` | ключ `read_only`; нужен администраторский или действие в UI |
| `429 login_throttled` | 5 неудачных входов; подождите `retry_after` секунд (5 с, ×2 до 300 с) |
| `429 too_many_live_searches` | больше 4 одновременных SSE-поисков; дождитесь завершения |
| `503 persistence_failed` | сбой записи `state.json` (диск/права); id загрузки в теле ответа |
| `503 browse_failed` / `folder_contents_failed` / `folder_order_failed` | пир замолчал; повторите или увеличьте `browse_timeout_seconds` |
| `400 duplicate_id` | одинаковый id дважды в `/api/queue/reorder` |
| Баннер про стандартный пароль не исчезает | `default_password: true` — смените пару в «Настройках» |

## Гигиена

- Смените `admin`/`admin` до того, как порт станет доступен кому-то ещё.
- `/etc/slskrd/env` держите 0600; секретам не место в `slskrd.toml`.
- Для Soulbeet и MCP-сервера — ключ `read_only`.
- Если контейнер со старым ключом выведен из эксплуатации или ключ утёк — ротируйте.
- После правки конфига — рестарт. `reset-password` рестарта не требует: демон замечает
  новый `web_auth.json` и отзывает живые сессии при следующем входе.
