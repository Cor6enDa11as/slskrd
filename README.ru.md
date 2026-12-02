# slskrd

Небольшой демон Soulseek с HTTP API на Rust. Аналог slskd по назначению:
сидит фоном, делится файлами, держит загрузки и отдаёт состояние по HTTP,
чтобы с ним могла говорить любая внешняя программа.

Транспорт целиком взят из крейта **`soulseek-rs-lib`** (MIT, © Michel de Graaf) —
протокол Soulseek реализован там. Этот проект — надстройка: конфигурация,
состояние, очередь с автоподбором пира, HTTP API и встроенная страница статуса.

## Возможности

- поиск файлов в сети (`POST /api/searches`);
- загрузка с указанием пира или **автоподбором** лучшего кандидата;
- очевидное состояние каждой загрузки и прогресс;
- отмена загрузки;
- встроенная страница статуса на `/` — без сборки фронтенда;
- API-ключ, конфиг в TOML, пароль через переменную окружения;
- лёгкий: около 16 МБ резидентной памяти, два потока tokio.

## Сборка

```bash
cargo build --release
# бинарник: target/release/slskrd (~2.4 МБ)
```

## Запуск

```bash
# /etc/slskrd/slskrd.toml
cat > /etc/slskrd/slskrd.toml <<'EOF'
http_bind = "127.0.0.1:5030"
server_address = "server.slsknet.org:2416"
listen_port = 2234
username = "твой_логин"
download_dir = "/var/lib/slskrd/downloads"
share_dirs = ["/mnt/ssd/dietpi_userdata/Music"]
max_active_downloads = 3
EOF

export SLSKRD_PASSWORD='...'
slskrd /etc/slskrd/slskrd.toml
```

## API

Все ответы — JSON. Если задан `SLSKRD_API_TOKEN`, нужен заголовок
`Authorization: Bearer <token>` или `X-Api-Key`.

| Метод | Путь | Что делает |
|-------|------|------------|
| GET | `/api/status` | версия, число активных загрузок, последняя ошибка |
| GET | `/api/config` | конфиг без секретов |
| POST | `/api/searches` | `{"query": "..."}` → список файлов |
| POST | `/api/downloads` | `{"user": "...", "remotePath": "...", "size": 0}` |
| POST | `/api/downloads` | `{"remotePath": "korn freak on a leash", "want_lossless": true}` — автоподбор пира |
| GET | `/api/downloads` | все загрузки |
| GET | `/api/downloads/{id}` | одна загрузка |
| DELETE | `/api/downloads/{id}` | отменить |

Пример:

```bash
curl -X POST localhost:5030/api/downloads \
  -H 'Content-Type: application/json' \
  -d '{"remotePath":"korn freak on a leash","want_lossless":true}'
# {"downloadId":"8e668cc1-..."}
```

## Лицензия

MIT. Движок распространяется под MIT — см. `THIRD_PARTY_LICENSES.md`.
