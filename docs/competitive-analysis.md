# Конкурентный анализ — Soulseek-поле и место slskrd

> **Архивный снимок.** Числа и «нет/есть» ниже относятся к ревизии, указанной в шапке
> (2026-12-25, 0.11.0), и с тех пор изменились: появился machine-readable `openapi.json`
> (OpenAPI 3.1, CI-джоба «OpenAPI drift» держит его в паре с маршрутами), `/api/v0` вырос до
> 19 путей / 24 операций, SSE есть и у лога событий (`/api/events/stream`), MCP-реестр — 23
> инструмента, совместимость подтверждена тремя потребителями (soularr, aurral, Tubifarry), а не
> только Soulbeet. Читать как исторический срез, не как текущее состояние.

Снимок: **2026-12-25**. Источники: GitHub (`gh search repos` — 27 запросов: 9 ключевых слов,
4 темы, 10 языковых фильтров, 4 добивки), `crates.io` (8 попаданий), Docker Hub (182 образа).
Через фильтры прошёл **801** уникальный репозиторий; после отсева архивных и заглушек осталось 537,
из них протокол Soulseek реально реализуют **~62** проекта (клиенты, демоны, библиотеки, CLI, две
серверные реализации), и **24** — потребители/обёртки: они работают не с протоколом, а с HTTP-API
другого клиента.

Оговорки методики: `last_commit` — это `pushedAt`, а не дата коммита; `has_http_api`/`daemon` для
большинства выведены из README (код проверен только у sockseek и orf); выдача `gh search` ограничена
100 результатами на запрос, поэтому 801 — **нижняя граница**, а не перепись; npm/PyPI/NuGet/Codeberg
не обходились.

## 1. Настоящие конкуренты (клиенты, демоны, библиотеки)

| проект | язык | лицензия | ★ | тип | HTTP API | демон |
|---|---|---|---|---|---|---|
| slskd/slskd | C# | AGPL-3.0 | 4486 | daemon | REST + SignalR, Swagger | да |
| nicotine-plus | Python | GPL-3.0 | 3306 | client-gui | нет | нет |
| fiso64/sockseek | C# | AGPL-3.0 | 1227 | daemon | свой API + `openapi.json` | да |
| jackBonadies/SeekerAndroid | C# | GPL-3.0 | 785 | client-gui | нет | нет |
| jpdillingham/Soulseek.NET | C# | GPL-3.0 | 233 | library | нет | нет |
| f-hj/slsk-client | TypeScript | MIT | 214 | library | нет | нет |
| aeyoll/soulseek-cli | JS | MIT | 196 | cli | нет | нет |
| eLvErDe/museek-plus | Python | — | 162 | daemon | свой протокол | да (мертв с 2022) |
| kushiemoon-dev/FLACidal | TS | MIT | 139 | client-gui | нет | нет |
| **michel/soulseek-rs** | **Rust** | **MIT** | **114** | cli+daemon | **нет HTTP** (raw TCP) | да |
| JurgenR/aioslsk | Python | GPL-3.0 | 68 | library | нет | нет |
| soulfind-dev/soulfind | D | GPL-3.0 | 50 | **сервер сети** | нет | да |
| **snapetech-org/slskr** | **Rust** | **AGPL-3.0** | **26** | **daemon + web** | **`/api/v0` + OpenAPI + WS** | **да** |
| **aronkv/crabseek** | **Rust** | MIT | 17 | cli (TUI) | нет | нет |
| **shroom00/slsk-rs** | **Rust** | GPL-3.0 | 15 | cli (TUI, WIP) | нет | нет |
| **oknozor/vessel** | **Rust** | — | 14 | daemon | write-only REST | да (мертв с 2022) |
| **M0Rf30/orf** | **Rust** | GPL-3.0 | 2 | desktop + daemon | slskd `api/v0` + свой REST/WS | да |
| **carnager/karma** | **Rust** | GPL-3.0 | 0 | daemon + web | HTTP/WS | да |
| **calliah333/slskr** | **Rust** | AGPL-3.0 | 0 | daemon | встроенный WASM web UI | да |

## 2. Rust-ландшафт (был пропущен в первом отчёте)

- **`michel/soulseek-rs` (114★, MIT)** — TUI + CLI + daemon на raw TCP, без HTTP API; наша
  зависимость `soulseek-rs-lib` 22.0.0 (~4.6k скачиваний).
- **`snapetech-org/slskr` (26★, AGPL)** — daemon + встроенный веб-UI + версионированный `/api/v0`,
  **OpenAPI и WebSocket**, bearer/X-API-Key. Прямой конкурент связки «демон + веб + API».
- **`M0Rf30/orf` (2★, GPL)** — gpui-клиент и `orfd`, который **говорит на slskd `api/v0`** и отдаёт
  свой REST+WS: конкурент именно по совместимости со slskd-API.
- **`carnager/karma` (0★)**, **`calliah333/slskr` (0★)** — демоны с API и веб-UI, только начатые.
- `oknozor/vessel` (14★) умер в 2022; `crabseek` (17★) и `slsk-rs` (15★) — только TUI, без API.
- Библиотеки: `reseek-rs/soulseek-client` (Apache-2.0), `PixelMelt/libsoulseek`, `kpfromer`, `xvilo` —
  все без демона. В crates.io всего 5 реальных крейтов по теме, ни один не отдаёт HTTP-демон.

Вывод: **Rust-ниша не пуста, но без лидера** — четыре живых демона с API, максимум 26 звёзд.

## 3. Экосистема — где на самом деле рынок

24 проекта работают **через HTTP-API другого клиента**, и почти все — через slskd:
`lklynet/aurral` (2933★, 159 ссылок на его API), `TypNull/Tubifarry` (1126★, плагин Lidarr),
`terry90/soulbeet` (1046★), `mrusse/soularr` (1034★), `iuliandita/digarr` (352★), `winters27/octo`
(351★, 59 ссылок), `realies/soulseek-docker` (302★, упаковка официального Qt-клиента),
`jjdenhertog/spotify-to-plex` (252★), `llehouerou/waves` (185★), `gavndev/codetta` (144★),
`allquiet-hub/Lidarr.Plugin.Slskd` (67★), `synthseek`, `deepcrate`, `transmule`, `slskd-python-api`,
`naviseerr`, `crate`, `music-seeker` и другие.

Это и есть рынок: **люди не выбирают клиент — они подключают свои сервисы к slskd-API**. Поэтому наш
слой `/api/v0` (13 маршрутов) — стратегический актив, а не украшение.

## 4. Наше состояние (из кода)

slskrd 0.11.0, Rust 1.91, MIT: 25 файлов `src/`, 21 631 строка, 353 теста, 4 CI-джобы.
53 маршрута (38 своих + 13 slskd-совместимых), 22 MCP-инструмента (core 8 / advanced 14), TLS (ring),
TOTP + 10 резервных кодов, ключи с ролями и CIDR, вебхуки, 20+ Prometheus-серий, crash-safe state,
resume по манифесту, отдельная идентичность `.part`, GHCR amd64/arm64, musl-бинарники, npm `slskrd-mcp`.

## 5. Сильные и слабые стороны — по фактам

**Сильнее:**
- **MCP среди клиентов — только у нас.** У soulbeet MCP есть, но он потребитель, а не клиент.
- **MIT** против AGPL у slskd, sockseek, `slskr`, `karma`, `calliah333/slskr` — для встраивания в
  закрытый продукт AGPL стоп-фактор.
- **Нет рантайма:** статический musl-бинарник против .NET/Python у конкурентов.
- **Безопасность по умолчанию:** отказ на non-loopback без кредов, TOTP с резервными кодами, роли
  ключей и CIDR — у slskd 2FA в таком виде нет.
- **Тесты и наблюдаемость:** 353 теста, MSRV-джоба, cargo audit, метрики, вебхуки, `diagnostics`.

**Слабее:**
- **Аудитория — 0 ★** при 4486 у slskd и двух десятках интеграций вокруг его API.
- **Нет OpenAPI/спеки;** `docs/api.md` и `architecture.md` подписаны «0.10.x», `CHANGELOG` отстал.
- **O(n²) на истории загрузок:** 4000 записей — 20.8 с; `trim_history(200)` на 20 000 — экстраполяция
  ~14 минут.
- **Совместимость со slskd-API проверена только на Soulbeet,** а не на 2–3 реальных потребителях.
- Нет GUI/мобильных, нет чата/PM, нет готового `*arr`-рецепта.

## 6. Стратегия

Воевать с slskd за «ещё один headless-демон» бессмысленно: 4.5k звёзд и вся экосистема там.
Но связка **«slskd-совместимость + MIT + агентский MCP + отсутствие рантайма»** не занята никем,
а Rust-демоны с API — четыре проекта с максимум 26 звёздами.

Порядок работ, если цель — внешние пользователи:
1. **OpenAPI-спека** и актуализация `docs/api.md`, `architecture.md`, `CHANGELOG` — входной билет.
2. **Снять O(n²)** — иначе большие библиотеки не наш кейс.
3. **Проверить `/api/v0` на 2–3 реальных потребителях** (soulbeet есть; добавить soularr и
   Lidarr-плагин или aurral) — это превращает «совместимость по документации» в проверенный факт и
   открывает те самые 24 проекта.
4. **Усилить MCP** (стабильные схемы, документация для агентов).
5. **Позиционирование в README:** не «замена slskd», а «headless-ядро для агентов и автоматизации,
   совместимое с slskd-API».

Критерий остановки: если после пунктов 1–3 за ~2 недели не появилось ни одного внешнего пользователя,
проект фиксируется как личный инструмент (эту роль он уже выполняет) — дальше только поддержка, без
гонки за звёздами.
