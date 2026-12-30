//! Бюджет памяти/CPU/задержек при больших очередях и долгом аптайме.
//!
//! ROADMAP «Оптимизация»: «Память/CPU/задержки при больших очередях и долгом
//! аптайме». Здесь это измерение, а не рассуждение: числа читаются из `/proc`
//! вокруг реальных операций состояния и реальных HTTP-хендлеров
//! (`/api/downloads`, `/api/stats`), без логина и сокетов.
//!
//! Что меряется на 1000 / 5000 / 20000 записях:
//!
//! * `VmRSS` и `VmHWM` из `/proc/self/status` — резидентная память и её пик;
//! * `utime+stime` из `/proc/self/stat` (тики → секунды через
//!   `sysconf(_SC_CLK_TCK)`) — процессорное время;
//! * время постановки N записей и время ответа `/api/downloads` и `/api/stats`
//!   (p50 и максимум по нескольким прогонам).
//!
//! Офлайн-границы. Сетевой слой `soulseek-rs` не участвует: движок создаётся
//! без потока-воркера (как в `tests/session_recovery.rs`), потому что нужны
//! только `State`, `Engine::stats`/`diagnostics` и роутер. Очередь и история
//! живут в `State` независимо от сети и передачи.
//!
//! ⛔ Почему замеры идут в ДОЧЕРНЕМ процессе. `/proc/self/status` описывает
//! процесс, а `cargo test` гоняет тесты одного таргета параллельно в ОДНОМ
//! процессе: RSS, снятый в общем процессе, содержит аллокации соседних тестов
//! (наблюдалось «+33 MiB за 100 опросов» там, где утечки нет). Поэтому гейт
//! (`queue_budget_in_an_isolated_process`) запускает этот же бинарь с
//! `--exact queue_budget_child`, и все замеры с ассертами живут в ребёнке, где
//! `/proc` относится только к измеряемому коду. Тот же приём, что у
//! `store::tests::crash_writer_child`.
//!
//! Два пути записи проверяются отдельно, потому что по стоимости они разные:
//!
//! * `State::begin_or_reuse` (`src/state.rs`) — приём загрузки в
//!   очередь (`/api/fetch`, `/api/v0`): один линейный поиск дубликата;
//! * `State::put_download` (`src/state.rs`) — запись/обновление истории:
//!   `normalize_retry_family` идёт по обратному индексу семейств ретраев
//!   (`RetryIndex`), поэтому вставка касается только своего семейства.
//!   Бюджет ROADMAP — 10 000 записей за ≤ 100 мс; до индекса это был полный
//!   проход по истории на каждую запись (4000 записей ≈ 20 с, квадрат —
//!   `put_download_scales_linearly_with_history_length`).
//!
//! ⚠ Пороги сознательно широкие: ассерт ловит порядок величины (утечку/квадрат),
//! а не 20 % разницы между машинами CI. Числа печатаются через `eprintln!`,
//! чтобы их можно было вставить в PR без пересчёта.
#![allow(
    dead_code,
    clippy::type_complexity,
    clippy::too_many_arguments,
    clippy::ptr_arg,
    clippy::explicit_counter_loop
)]
extern crate self as slskrd;
#[path = "../src/api.rs"]
mod api;
#[path = "../src/audio.rs"]
mod audio;
#[path = "../src/config.rs"]
pub mod config;
#[path = "../src/events.rs"]
pub mod events;
#[path = "../src/partial_identity.rs"]
pub mod partial_identity;
#[path = "../src/slskd_dest.rs"]
pub mod slskd_dest;
#[path = "../src/state.rs"]
pub mod state;
#[path = "../src/store.rs"]
pub mod store;
#[path = "../src/totp.rs"]
pub mod totp;
#[path = "../src/track.rs"]
pub mod track;
#[path = "../src/webauth.rs"]
pub mod webauth;
#[path = "../src/webhook_outbox.rs"]
pub mod webhook_outbox;
// Индексная страница к бюджету очереди отношения не имеет.
mod web {
    pub async fn index() -> &'static str {
        "offline"
    }
}

mod engine {
    include!("../src/engine.rs");

    #[cfg(test)]
    mod queue_budget_tests {
        use super::*;
        use std::time::{Duration, Instant};

        const KEY: &str = "queue-budget-key-0123456789";

        /// Метка «я — дочерний процесс замера».
        const CHILD_ENV: &str = "SLSKRD_QUEUE_BUDGET_CHILD";
        /// Ступени роста очереди для ребёнка: `1000,5000` или `1000,5000,20000`.
        const STAGES_ENV: &str = "SLSKRD_QUEUE_BUDGET_STAGES";
        /// Имя теста-ребёнка для `--exact`.
        const CHILD_TEST: &str = "engine::queue_budget_tests::queue_budget_child";

        /// Бюджет записи истории (ROADMAP): 10 000 записей через `put_download`.
        const PUT_DOWNLOAD_BUDGET_RECORDS: usize = 10_000;
        /// Предел времени на весь этот объём.
        const PUT_DOWNLOAD_BUDGET: Duration = Duration::from_millis(100);

        // ---------- чтение /proc ----------

        /// Поле из `/proc/self/status` в килобайтах (`VmRSS`, `VmHWM`).
        fn status_kb(field: &str) -> Option<u64> {
            let text = std::fs::read_to_string("/proc/self/status").ok()?;
            text.lines()
                .find_map(|line| line.strip_prefix(&format!("{field}:")))
                .and_then(|rest| rest.split_whitespace().next())
                .and_then(|value| value.parse::<u64>().ok())
        }

        /// `utime + stime` в тиках: поля 14 и 15 `/proc/self/stat`.
        ///
        /// Разбор идёт от последней `)`: поле `comm` может содержать пробелы и
        /// скобки, поэтому `split_whitespace()` по всей строке сдвигается.
        fn cpu_ticks() -> Option<u64> {
            let text = std::fs::read_to_string("/proc/self/stat").ok()?;
            let close = text.rfind(')')?;
            let rest = text.get(close + 1..)?;
            let fields: Vec<&str> = rest.split_whitespace().collect();
            // rest[0] — state (поле 3), значит utime = 11, stime = 12.
            let utime = fields.get(11)?.parse::<u64>().ok()?;
            let stime = fields.get(12)?.parse::<u64>().ok()?;
            Some(utime + stime)
        }

        fn clock_ticks_per_second() -> u64 {
            // SAFETY: `sysconf` без побочных эффектов; при отказе — обычные 100.
            let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
            if ticks > 0 {
                ticks as u64
            } else {
                100
            }
        }

        fn ticks_to_ms(ticks: u64) -> f64 {
            ticks as f64 * 1000.0 / clock_ticks_per_second() as f64
        }

        #[derive(Clone, Copy, Debug)]
        struct Sample {
            rss_kb: u64,
            hwm_kb: u64,
            cpu_ticks: u64,
        }

        fn sample() -> Option<Sample> {
            Some(Sample {
                rss_kb: status_kb("VmRSS")?,
                hwm_kb: status_kb("VmHWM").unwrap_or(0),
                cpu_ticks: cpu_ticks()?,
            })
        }

        /// Замер без `/proc` бессмыслен: честно пропускаем, а не зеленеем на нуле.
        fn proc_available() -> bool {
            if sample().is_none() {
                eprintln!("queue-budget: /proc недоступен, замер пропущен");
                return false;
            }
            true
        }

        // ---------- стенд ----------

        struct Fixture {
            dir: std::path::PathBuf,
            config: Config,
            state: Arc<State>,
        }

        impl Fixture {
            fn new() -> Self {
                let dir =
                    std::env::temp_dir().join(format!("queue-budget-{}", uuid::Uuid::new_v4()));
                std::fs::create_dir_all(&dir).unwrap();
                let mut config: Config =
                    toml::from_str("username='offline'\npassword='unused'\nlisten_port=0").unwrap();
                config.download_dir = dir.join("downloads").to_string_lossy().into_owned();
                config.state_dir = dir.join("state").to_string_lossy().into_owned();
                let state = Arc::new(initial_state(&config));
                Self { dir, config, state }
            }

            /// Движок без потока-воркера: нужны только `stats`/`diagnostics` и
            /// HTTP-хендлеры, сеть и логин не участвуют.
            fn engine(&self) -> Arc<Engine> {
                let (tx_urgent, _urgent) = mpsc::sync_channel(4);
                let (tx_normal, _normal) = mpsc::sync_channel(4);
                let client = Client::with_settings(ClientSettings::new("offline", "unused"));
                Arc::new(Engine {
                    tx_urgent,
                    tx_normal,
                    state: self.state.clone(),
                    config: self.config.clone(),
                    store: Store::new(&std::path::PathBuf::from(&self.config.state_dir)),
                    cancel: client.cancel_handle(),
                    client: Some(Arc::new(std::sync::RwLock::new(client))),
                    live_searches: Default::default(),
                    control: Arc::new(WorkerControl::default()),
                    worker: Default::default(),
                    started_at: Instant::now(),
                })
            }
        }

        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.dir);
            }
        }

        fn app(engine: Arc<Engine>) -> axum::Router {
            crate::api::router(
                engine,
                Some(KEY.to_owned()),
                std::collections::HashMap::new(),
                std::sync::Arc::new(crate::webauth::WebAuth::in_memory("admin", "longenough")),
                std::sync::Arc::new(crate::api::SettingsInfo::default()),
            )
        }

        /// Пути пира той формы, что приходит из поиска: длинные, с вложенностью.
        fn peer_path(index: usize) -> String {
            format!(
                "music\\Artist {:03}\\2004 - Album {:03}\\{:02} Some Long Title.flac",
                index % 512,
                index % 512,
                index % 24 + 1
            )
        }

        /// Постановка в очередь реальным путём приёма (`begin_or_reuse`).
        ///
        /// Пир уникален на запись: `begin_or_reuse` схлопывает дубликаты по
        /// (user, remote_path), иначе рост очереди остановился бы сам.
        fn queue(state: &State, index: usize) -> String {
            let id = uuid::Uuid::new_v4().to_string();
            let user = format!("peer-{index:06}");
            let path = peer_path(index);
            match state.begin_or_reuse(id, &user, &path, 32 * 1024 * 1024 + index as u64) {
                BeginOutcome::Created(id) => id,
                BeginOutcome::Existing(id) => panic!("неожиданный дубликат {id} на записи {index}"),
            }
        }

        /// Запись истории в форме `/api/fetch` — для `put_download`.
        fn record(index: usize) -> DownloadRecord {
            DownloadRecord {
                id: uuid::Uuid::new_v4().to_string(),
                user: format!("peer-{index:06}"),
                remote_path: peer_path(index),
                size: 32 * 1024 * 1024 + index as u64,
                expected_size: 32 * 1024 * 1024,
                transfer_size: Some(32 * 1024 * 1024),
                status: "queued".to_owned(),
                priority: 5,
                bytes_downloaded: 0,
                local_path: Some(format!("/tmp/queue-budget/{index}/file.flac")),
                error: None,
                created_at: 1_766_000_000 + index as u64,
                query: Some(format!("artist album {:03}", index % 512)),
                queue_position: Some((index % 300) as u32),
                attribs: AudioAttribs {
                    bitrate: Some(1024),
                    duration: Some(240),
                    vbr: Some(false),
                    sample_rate: Some(44_100),
                    bit_depth: Some(16),
                },
                retry_of: None,
                retry_family: None,
                destination: None,
                batch_id: None,
                started_at: None,
                finished_at: None,
            }
        }

        /// `GET` через реальный роутер: статус и тело.
        async fn get(app: axum::Router, uri: &str) -> (u16, String) {
            use axum::body::Body;
            use axum::http::Request;
            use tower::ServiceExt;
            let response = app
                .oneshot(
                    Request::builder()
                        .uri(uri)
                        .header("x-api-key", KEY)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = response.status().as_u16();
            let bytes = axum::body::to_bytes(response.into_body(), 1 << 26)
                .await
                .unwrap();
            (status, String::from_utf8_lossy(&bytes).into_owned())
        }

        /// Задержка ответа: p50 и максимум по `runs` прогонам.
        async fn latency(app: axum::Router, uri: &str, runs: usize) -> (Duration, Duration) {
            let mut samples = Vec::with_capacity(runs);
            for _ in 0..runs {
                let started = Instant::now();
                let (status, body) = get(app.clone(), uri).await;
                samples.push(started.elapsed());
                assert_eq!(status, 200, "{uri} обязан отвечать 200: {body}");
            }
            samples.sort_unstable();
            let p50 = samples[samples.len() / 2];
            let max = *samples.last().unwrap();
            (p50, max)
        }

        // ---------- замеры ----------

        /// Память/CPU/задержки на ступенях роста очереди.
        ///
        /// Записи добавляются ступенями в ОДНОМ процессе: это и есть «долгий
        /// аптайм», а не несколько независимых стартов. После каждой ступени
        /// снимаются RSS/HWM/CPU и задержки `GET /api/downloads?limit=50` и
        /// `GET /api/stats` — то, что реально дёргает морда и агент.
        async fn measure_stages(stages: &[usize]) {
            if !proc_available() {
                return;
            }
            let f = Fixture::new();
            let engine = f.engine();
            let app = app(engine.clone());

            // Прогрев: первый ответ аллоцирует буферы роутера, а сам стенд —
            // рантайм, сокеты каналов и `Store`. База снимается ПОСЛЕ этого,
            // иначе в «память на запись» попали бы они, а не записи.
            let (status, _) = get(app.clone(), "/api/downloads?limit=50").await;
            assert_eq!(status, 200);
            let base = sample().expect("/proc/self/status читается");

            let mut total = 0usize;
            let mut previous = base;
            for stage in stages.iter().copied() {
                let insert_started = Instant::now();
                for index in total..stage {
                    queue(&f.state, index);
                }
                let insert = insert_started.elapsed();
                let added = stage - total;
                total = stage;

                let after = sample().expect("/proc/self/status читается");
                assert_eq!(
                    f.state.downloads().len(),
                    stage,
                    "в истории должно быть ровно {stage} записей"
                );
                assert_eq!(
                    f.state.pending_len(),
                    0,
                    "begin_or_reuse сам очередь не наполняет — pending пуст"
                );

                let (downloads_p50, downloads_max) =
                    latency(app.clone(), "/api/downloads?limit=50", 5).await;
                let (stats_p50, stats_max) = latency(app.clone(), "/api/stats", 5).await;

                let rss_growth_kb = after.rss_kb.saturating_sub(previous.rss_kb);
                let cpu_ticks = after.cpu_ticks.saturating_sub(previous.cpu_ticks);
                let from_base =
                    (after.rss_kb.saturating_sub(base.rss_kb)) as f64 * 1024.0 / stage as f64;
                // Маргинальная стоимость записи на этой ступени: не зависит от
                // того, сколько мусора накопилось в аллокаторе до неё.
                let marginal = rss_growth_kb as f64 * 1024.0 / added as f64;
                let insert_us = insert.as_secs_f64() * 1e6 / added as f64;
                let cpu_ms = ticks_to_ms(cpu_ticks);
                let cpu_per_record_us = cpu_ms * 1000.0 / added as f64;
                eprintln!(
                    "queue-budget: n={stage} +{added} записей | insert={insert:?} \
                     ({insert_us:.2} µs/запись) | VmRSS {base_kb}→{rss_kb} KiB (ступень \
                     +{rss_growth_kb} KiB = {marginal:.0} B/запись, от базы {from_base:.0} \
                     B/запись) | VmHWM {hwm_kb} KiB | CPU {cpu_ms:.2} ms ступени \
                     ({cpu_per_record_us:.2} µs/запись) | /api/downloads p50={downloads_p50:?} \
                     max={downloads_max:?} | /api/stats p50={stats_p50:?} max={stats_max:?}",
                    base_kb = base.rss_kb,
                    rss_kb = after.rss_kb,
                    hwm_kb = after.hwm_kb,
                );

                // Консервативные потолки: ловят порядок величины, не машину CI.
                // 4 KiB на запись — с запасом в разы от фактического размера
                // записи (~950 B полезных + оверхед HashMap/аллокатора).
                assert!(
                    marginal < 4096.0,
                    "память на запись {marginal:.0} B при n={stage}: больше 4 KiB/запись — \
                     это уже не «история», а утечка"
                );
                assert!(
                    insert <= Duration::from_secs(60),
                    "постановка {added} записей заняла {insert:?} — очередь встала"
                );
                // 50 записей в ответе: две секунды означали бы квадратичный
                // проход по всей истории, а не сериализацию страницы.
                assert!(
                    downloads_max <= Duration::from_secs(2),
                    "GET /api/downloads?limit=50 при n={stage} отвечал {downloads_max:?}"
                );
                assert!(
                    stats_max <= Duration::from_secs(2),
                    "GET /api/stats при n={stage} отвечал {stats_max:?}"
                );
                assert!(
                    f.state.active_count() == 0,
                    "записи в статусе queued не должны считаться активными"
                );
                previous = after;
            }

            // Отдельно — самая тяжёлая страница: limit=10000 заставляет
            // сериализовать половину истории. Один прогон, без ассерта по
            // времени: важно напечатать факт.
            let started = Instant::now();
            let (status, body) = get(app.clone(), "/api/downloads?limit=10000").await;
            let wide = started.elapsed();
            assert_eq!(status, 200);
            let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
            eprintln!(
                "queue-budget: n={total} GET /api/downloads?limit=10000 → {wide:?}, {} байт, \
                 returned={} total={}",
                body.len(),
                parsed["returned"],
                parsed["total"]
            );
            assert_eq!(parsed["total"].as_u64(), Some(total as u64));

            let final_sample = sample().expect("/proc/self/status читается");
            eprintln!(
                "queue-budget: итог n={} VmRSS={} KiB VmHWM={} KiB (база {} KiB)",
                total, final_sample.rss_kb, final_sample.hwm_kb, base.rss_kb
            );

            let (status, body) = get(app, "/api/stats").await;
            assert_eq!(status, 200);
            let stats: serde_json::Value = serde_json::from_str(&body).unwrap();
            assert_eq!(stats["total_downloads"].as_u64(), Some(total as u64));
            assert_eq!(
                stats["rss_bytes"].as_u64().map(|value| value > 0),
                Some(true),
                "stats обязан отдавать реальный RSS: {body}"
            );
        }

        /// Память на запись НЕ растёт с длиной истории.
        ///
        /// Дешёвая проверка «линейности»: сравнить прирост RSS на запись при
        /// 1000 и при 5000. Утечка на запись или квадрат в структуре данных
        /// даст рост в разы; нормальный `HashMap` — те же байты.
        fn measure_rss_per_record() {
            if !proc_available() {
                return;
            }
            let base = sample().expect("/proc/self/status читается");
            let state = State::default();
            let mut marks = Vec::new();
            // Сквозной счётчик: `begin_or_reuse` схлопывает дубликаты по
            // (user, remote_path), поэтому индексы не должны повторяться.
            let mut next = 0usize;
            for stage in [1000usize, 5000] {
                for _ in 0..stage {
                    queue(&state, next);
                    next += 1;
                }
                let now = sample().expect("/proc/self/status читается");
                let per_record =
                    (now.rss_kb.saturating_sub(base.rss_kb)) as f64 * 1024.0 / stage as f64;
                eprintln!(
                    "queue-budget: n={stage} VmRSS={} KiB, {per_record:.0} B/запись",
                    now.rss_kb
                );
                marks.push((stage, per_record));
            }
            let (_, small) = marks[0];
            let (_, large) = marks[1];
            // Допуск ×2 плюс 64 KiB на служебный рост аллокатора: этого хватает,
            // чтобы не падать от фрагментации, и мало, чтобы пропустить утечку.
            let allowed = small * 2.0 + 65_536.0;
            assert!(
                large <= allowed,
                "память на запись выросла с {small:.0} B (n=1000) до {large:.0} B (n=5000): \
                 история нелинейна"
            );
        }

        /// Долгий аптайм: повторные `/api/stats` и `/api/downloads` не копят память.
        ///
        /// `Engine::diagnostics` клонирует всю историю (`State::downloads` →
        /// `Vec<_>` с клонами записей), а `stats` клонирует её второй раз ради
        /// `.len()`, поэтому именно повторные опросы — кандидат в «течёт по
        /// чуть-чуть». Проверяем: 100 пар опросов на 1000 записях.
        async fn measure_poll_leak() {
            if !proc_available() {
                return;
            }
            let f = Fixture::new();
            let engine = f.engine();
            let app = app(engine);
            for index in 0..1000 {
                queue(&f.state, index);
            }
            // Прогрев и стабилизация аллокатора.
            for _ in 0..10 {
                let (status, _) = get(app.clone(), "/api/stats").await;
                assert_eq!(status, 200);
            }
            let before = sample().expect("/proc/self/status читается");
            let started = Instant::now();
            let mut worst = Duration::ZERO;
            for _ in 0..100 {
                let tick = Instant::now();
                let (status, _) = get(app.clone(), "/api/stats").await;
                assert_eq!(status, 200);
                let (status, _) = get(app.clone(), "/api/downloads?limit=50").await;
                assert_eq!(status, 200);
                worst = worst.max(tick.elapsed());
            }
            let elapsed = started.elapsed();
            let after = sample().expect("/proc/self/status читается");
            let growth_kb = after.rss_kb.saturating_sub(before.rss_kb);
            let per_poll = growth_kb as f64 * 1024.0 / 100.0;
            eprintln!(
                "queue-budget: 100×(stats+downloads) на 1000 записей: {elapsed:?} \
                 ({pair_ms:.2} ms на пару), худшая пара {worst:?}, VmRSS {before_kb}→{after_kb} KiB \
                 (рост {growth_kb} KiB, {per_poll:.0} B на пару опросов)",
                pair_ms = elapsed.as_secs_f64() * 1000.0 / 100.0,
                before_kb = before.rss_kb,
                after_kb = after.rss_kb,
            );
            // 8 KiB на пару опросов — с запасом; утечка клонированной истории
            // (1000 × ~950 B ≈ 0.9 MiB за опрос) не пройдёт.
            assert!(
                per_poll < 8192.0,
                "опросы статуса копят {per_poll:.0} B каждый — это утечка"
            );
            // Аллокатор держит освобождённое, поэтому RSS может не упасть, но
            // пик не должен удрать относительно рабочего набора.
            assert!(
                after.hwm_kb <= before.hwm_kb + 32 * 1024,
                "VmHWM вырос с {} до {} KiB за 100 пар опросов",
                before.hwm_kb,
                after.hwm_kb
            );
        }

        /// Срез истории держит память в узде при долгом аптайме.
        ///
        /// В проде движок зовёт `State::trim_history(200)` после каждой
        /// терминальной загрузки (`src/engine.rs:656`, `2952`, `2958`).
        /// Проверяем, что после 1000 завершённых записей и среза остаётся
        /// ровно 200 — то есть память упирается в потолок, а не растёт с аптаймом.
        ///
        /// 1000, а не 20000: `trim_history` зовёт `normalize_retry_families`
        /// (`src/state.rs:840`), а тот сканирует все записи на каждую — квадрат,
        /// который на 20 000 в отладочной сборке идёт ~14 минут (замер в
        /// `trim_history_cost_grows_quadratically_with_history_length`).
        fn measure_trim_plateau() {
            if !proc_available() {
                return;
            }
            let base = sample().expect("/proc/self/status читается");
            let state = State::default();
            for index in 0..1000 {
                let id = queue(&state, index);
                // Терминальный статус без перезаписи записи: update_download O(1).
                state.update_download(&id, |record| record.status = "succeeded".to_owned());
            }
            let before_trim = sample().expect("/proc/self/status читается");
            assert_eq!(state.downloads().len(), 1000);

            let trim_started = Instant::now();
            state.trim_history(200);
            let trim = trim_started.elapsed();
            let retained = state.downloads().len();
            let after_trim = sample().expect("/proc/self/status читается");
            eprintln!(
                "queue-budget: 1000 завершённых → trim_history(200) за {trim:?}: осталось \
                 {retained}, VmRSS {a}→{b} KiB, VmHWM {ha}→{hb} KiB",
                a = before_trim.rss_kb,
                b = after_trim.rss_kb,
                ha = before_trim.hwm_kb,
                hb = after_trim.hwm_kb,
            );
            assert_eq!(retained, 200, "срез обязан оставить ровно 200 записей");

            // Вторая волна: потолок держится, память не возвращается к росту.
            for index in 0..30 {
                let id = queue(&state, index);
                state.update_download(&id, |record| record.status = "succeeded".to_owned());
                state.trim_history(200);
            }
            let steady = sample().expect("/proc/self/status читается");
            assert_eq!(state.downloads().len(), 200, "вторая волна раздула историю");
            eprintln!(
                "queue-budget: +30 с trim после каждой: осталось 200, VmRSS={} KiB \
                 (база {} KiB, после первого среза {} KiB)",
                steady.rss_kb, base.rss_kb, after_trim.rss_kb
            );
            assert!(
                steady.rss_kb < after_trim.rss_kb + 64 * 1024,
                "память выросла на {:+} KiB при постоянном числе записей",
                steady.rss_kb as i64 - after_trim.rss_kb as i64
            );
        }

        // ---------- бюджет записи истории ----------

        /// Ориентир из ROADMAP: 10 000 записей ≤ 100 мс.
        ///
        /// ⚠️ Число относится к release-сборке. CI (и этот харнесс) гоняет
        /// debug, где `put_download` стоит ~14 µs/запись, то есть ~140 мс на
        /// 10 000, — при том что стоимость записи от длины истории уже НЕ
        /// зависит. Поэтому гейтом служит постоянство стоимости записи, а не
        /// абсолютное время: признак O(n²) не зависит от профиля сборки.
        const PUT_DOWNLOAD_REFERENCE: Duration = Duration::from_millis(100);
        /// База сравнения стоимости записи («мало/много»).
        const PUT_DOWNLOAD_SMALL: usize = 2_500;
        /// Потолок-страховка на debug-сборку: 10 000 записей за 2 с.
        /// Квадрат прежней реализации дал бы на этом объёме ~2 минуты.
        const PUT_DOWNLOAD_CEILING: Duration = Duration::from_secs(2);

        /// Записать `count` независимых записей истории и вернуть время и срез.
        ///
        /// Записи готовятся ДО замера: `record` создаёт uuid (getrandom) и
        /// строки — это стоимость приёма загрузки, а не записи истории.
        fn put_download_run(count: usize) -> (Duration, Vec<DownloadRecord>) {
            let state = State::default();
            let records: Vec<DownloadRecord> = (0..count).map(record).collect();
            let started = Instant::now();
            for item in records {
                state.put_download(item);
            }
            let elapsed = started.elapsed();
            (elapsed, state.downloads())
        }

        /// Гейт `put_download`: стоимость записи не должна расти с историей.
        ///
        /// ⛔ До индекса семейств ретраев (`RetryIndex`) каждая запись проходила
        /// ВСЮ историю: `normalize_retry_family` → `retry_family_members` циклом
        /// до неподвижной точки. Замер прежнего кода (PR #90): 1000 → 2000 →
        /// 4000 записей = 1.23 с → 4.87 с → 20.04 с.
        ///
        /// Замер идёт в дочернем процессе (гейт `queue_budget_in_an_isolated_process`),
        /// поэтому числа не зависят от параллельных тестов.
        fn measure_put_download_budget() {
            if !proc_available() {
                return;
            }
            let (small_elapsed, small_stored) = put_download_run(PUT_DOWNLOAD_SMALL);
            let (large_elapsed, stored) = put_download_run(PUT_DOWNLOAD_BUDGET_RECORDS);
            let small_per = small_elapsed.as_secs_f64() * 1e6 / PUT_DOWNLOAD_SMALL as f64;
            let large_per = large_elapsed.as_secs_f64() * 1e6 / PUT_DOWNLOAD_BUDGET_RECORDS as f64;
            eprintln!(
                "queue-budget: put_download ×{n}: {elapsed:?} ({per:.2} µs/запись); \
                 ×{small_n}: {small:?} ({small_per:.2} µs/запись); \
                 ориентир release {reference:?} на {n} записей, потолок debug {ceiling:?}",
                n = PUT_DOWNLOAD_BUDGET_RECORDS,
                elapsed = large_elapsed,
                per = large_per,
                small_n = PUT_DOWNLOAD_SMALL,
                small = small_elapsed,
                reference = PUT_DOWNLOAD_REFERENCE,
                ceiling = PUT_DOWNLOAD_CEILING,
            );
            assert_eq!(
                small_stored.len(),
                PUT_DOWNLOAD_SMALL,
                "put_download обязан сохранить все записи"
            );
            assert_eq!(
                stored.len(),
                PUT_DOWNLOAD_BUDGET_RECORDS,
                "put_download обязан сохранить все записи"
            );
            // Дешёвая запись не должна достигаться склейкой истории в одно
            // семейство: независимые загрузки (retry_of = None) остаются
            // семейством из себя самих.
            for sampled in stored.iter().step_by(997) {
                let family = sampled
                    .retry_family
                    .as_ref()
                    .expect("put_download нормализует семейство");
                assert_eq!(
                    family.root_id, sampled.id,
                    "независимая запись попала в чужое семейство ретраев"
                );
                assert_eq!(
                    family.attempted_peers.as_slice(),
                    std::slice::from_ref(&sampled.user)
                );
            }
            assert!(
                large_per <= small_per * 2.0,
                "стоимость записи растёт с длиной истории: {small_per:.2} µs/запись на \
                 {small_n} → {large_per:.2} µs/запись на {n} (квадрат вместо линейного): \
                 put_download снова проходит всю историю",
                small_n = PUT_DOWNLOAD_SMALL,
                n = PUT_DOWNLOAD_BUDGET_RECORDS,
            );
            assert!(
                large_elapsed <= PUT_DOWNLOAD_CEILING,
                "запись {n} записей истории заняла {elapsed:?} — потолок debug {ceiling:?}",
                n = PUT_DOWNLOAD_BUDGET_RECORDS,
                elapsed = large_elapsed,
                ceiling = PUT_DOWNLOAD_CEILING,
            );
        }

        // ---------- изолированный процесс замера ----------

        /// Всё, что меряется, — в одном ребёнке, чтобы `/proc` был только его.
        async fn measure_everything(stages: &[usize]) {
            measure_put_download_budget();
            measure_stages(stages).await;
            measure_rss_per_record();
            measure_poll_leak().await;
            measure_trim_plateau();
        }

        /// Тело ребёнка: работает только процесс с `SLSKRD_QUEUE_BUDGET_STAGES`.
        #[test]
        fn queue_budget_child() {
            let Some(stages) = std::env::var(STAGES_ENV).ok() else {
                // Обычный прогон таргета: замер идёт в отдельном процессе,
                // здесь делать нечего.
                return;
            };
            assert_eq!(
                std::env::var(CHILD_ENV).as_deref(),
                Ok("1"),
                "{CHILD_ENV} обязан быть выставлен вместе со ступенями"
            );
            let stages: Vec<usize> = stages
                .split(',')
                .filter_map(|part| part.trim().parse::<usize>().ok())
                .collect();
            assert!(!stages.is_empty(), "пустой список ступеней в {STAGES_ENV}");
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .expect("tokio runtime");
            runtime.block_on(measure_everything(&stages));
        }

        /// Запустить замер в отдельном процессе и отдать его вывод в `--nocapture`.
        ///
        /// Родитель только перезапускает бинарь: все ассерты живут в ребёнке,
        /// где показания `/proc` относятся ровно к измеряемому коду. Паника
        /// ребёнка возвращается как провал родителя с его сообщением.
        fn run_isolated(stages: &str) {
            let exe = std::env::current_exe().expect("путь тестового бинаря");
            let output = std::process::Command::new(&exe)
                .args(["--exact", CHILD_TEST, "--nocapture", "--test-threads=1"])
                .env(CHILD_ENV, "1")
                .env(STAGES_ENV, stages)
                .output()
                .expect("запуск дочернего процесса замера");
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            for line in stdout.lines().chain(stderr.lines()) {
                eprintln!("{line}");
            }
            assert!(
                output.status.success(),
                "дочерний замер (ступени {stages}) упал: {stderr}"
            );
        }

        /// Гейт CI: 1000 и 5000 записей, полный замер, ~10 с.
        ///
        /// 20 000 в гейт не входят: сам приём 20 000 записей стоит ~28 с
        /// отладочной сборки (`State::begin_or_reuse` сканирует историю на
        /// каждый вызов — квадрат, см. отчёт PR), а таргет не должен удлинять
        /// CI. Меряется отдельным `#[ignore]`-тестом ниже.
        #[test]
        fn queue_budget_in_an_isolated_process() {
            if !proc_available() {
                return;
            }
            run_isolated("1000,5000");
        }

        /// То же на 20 000 записей — вручную, не в CI.
        ///
        /// Запуск: `cargo test --test queue_budget -- --ignored --nocapture`.
        /// Числа этого теста — источник «20 000» в отчёте PR.
        #[test]
        #[ignore = "приём 20000 записей ~28 с в debug (квадрат в State::begin_or_reuse)"]
        fn queue_budget_at_20000_in_an_isolated_process() {
            if !proc_available() {
                return;
            }
            run_isolated("1000,5000,20000");
        }

        // ---------- масштабирование записи (медленно, вручную) ----------

        /// ДИАГНОСТИКА, не гейт: `put_download` при росте истории.
        ///
        /// Печатает время ступени и µs/запись, чтобы числа из PR можно было
        /// перепроверить, и проверяет, что стоимость записи не растёт с историей
        /// (ориентир ROADMAP «10 000 ≤ 100 мс» относится к release-сборке; здесь
        /// debug, поэтому абсолютный потолок — `PUT_DOWNLOAD_CEILING`).
        ///
        /// ⛔ Замер ДО фикса (полный проход `normalize_retry_family` по всей
        /// истории на каждую запись): 1000 → 2000 → 4000 = 1.23 с → 4.87 с →
        /// 20.04 с, то есть ×4 на удвоение — квадрат. После индекса семейств
        /// (`RetryIndex`) стоимость записи от длины истории не зависит.
        ///
        /// `#[ignore]`: 40 000 записей в отладочной сборке — секунды, в CI это
        /// лишнее (гейт меряет 10 000 в изолированном процессе).
        #[test]
        #[ignore = "масштабирование put_download до 40000: медленно, запускать вручную"]
        fn put_download_scales_linearly_with_history_length() {
            let mut costs = Vec::new();
            for stage in [1000usize, 2000, 4000, 10_000, 40_000] {
                let state = State::default();
                let started = Instant::now();
                for index in 0..stage {
                    state.put_download(record(index));
                }
                let elapsed = started.elapsed();
                let per_record = elapsed.as_secs_f64() * 1e6 / stage as f64;
                eprintln!(
                    "queue-budget: put_download ×{stage}: {elapsed:?} ({per_record:.2} µs/запись)"
                );
                assert_eq!(state.downloads().len(), stage);
                costs.push((stage, elapsed, per_record));
            }
            let (smallest, _, first) = costs[0];
            let (largest, _, last) = *costs.last().unwrap();
            // Квадрат дал бы рост стоимости записи в десятки раз (замер до
            // фикса: 1226 → 5010 µs/запись на 1000 → 4000, ×4). Допуск ×3 —
            // порядок величины, а не 20 % разницы между машинами.
            assert!(
                last <= first * 3.0,
                "запись истории дорожает с её длиной: {first:.2} µs/запись на {smallest} → \
                 {last:.2} µs/запись на {largest}"
            );
            let (_, ten_thousand, _) = costs
                .iter()
                .copied()
                .find(|(stage, ..)| *stage == PUT_DOWNLOAD_BUDGET_RECORDS)
                .expect("ступень 10000 в списке");
            assert!(
                ten_thousand <= PUT_DOWNLOAD_CEILING,
                "put_download ×{} занял {ten_thousand:?} — потолок debug {PUT_DOWNLOAD_CEILING:?}",
                PUT_DOWNLOAD_BUDGET_RECORDS
            );
        }

        /// ДИАГНОСТИКА, не гейт: `trim_history` тоже квадратичен по истории.
        ///
        /// `trim_history` (`src/state.rs:835-860`) первым делом зовёт
        /// `normalize_retry_families` (`src/state.rs:750-761`), который для
        /// каждой записи запускает полный проход `normalize_retry_family`.
        /// В проде это терпимо, пока завершённых записей ~200 (срез после
        /// каждой загрузки), но очередь из тысяч незавершённых не подрезается
        /// вовсе (срез трогает только `succeeded|failed|cancelled`), и каждая
        /// завершённая загрузка платит квадрат по всей очереди.
        ///
        /// `#[ignore]`: доказательство, не гейт.
        #[test]
        #[ignore = "доказательство квадратичного trim_history: запускать вручную"]
        fn trim_history_cost_grows_quadratically_with_history_length() {
            let mut costs = Vec::new();
            for stage in [500usize, 1000, 2000, 4000, 8000] {
                let state = State::default();
                for index in 0..stage {
                    let id = queue(&state, index);
                    state.update_download(&id, |live| live.status = "succeeded".to_owned());
                }
                let started = Instant::now();
                state.trim_history(200);
                let elapsed = started.elapsed();
                // Второй прогон на том же объёме, но с уже разобранными
                // семействами: гейт `families_complete` пропускает нормализацию.
                let ready = State::default();
                for index in 0..stage {
                    let id = queue(&ready, index);
                    ready.update_download(&id, |live| live.status = "succeeded".to_owned());
                }
                let _ = ready.persistence_snapshot();
                let warm_started = Instant::now();
                ready.trim_history(200);
                let warm = warm_started.elapsed();
                eprintln!(
                    "queue-budget: trim_history(200) при n={stage}: {elapsed:?} (холодно, с \
                     нормализацией) / {warm:?} (семейства готовы) — {:.0} / {:.0} µs/запись",
                    elapsed.as_secs_f64() * 1e6 / stage as f64,
                    warm.as_secs_f64() * 1e6 / stage as f64
                );
                costs.push((stage, elapsed.as_secs_f64()));
            }
            for pair in costs.windows(2) {
                let (n1, t1) = pair[0];
                let (n2, t2) = pair[1];
                eprintln!(
                    "queue-budget: trim_history {n1}→{n2}: время ×{ratio:.2} (линейно = 2.0)",
                    ratio = t2 / t1
                );
            }
        }
    }
}
