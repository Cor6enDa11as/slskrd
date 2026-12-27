//! Live-check бюджета потоков: 4 параллельных SSE-поиска (потолок
//! `MAX_LIVE_SEARCHES`) не должны оставлять за собой потоки.
//!
//! ROADMAP обещает «пик потоков при 4 параллельных SSE-поисках (~1000 потоков,
//! возврат за ~3 мин)». Здесь это не рассуждение, а измерение: число потоков
//! процесса читается из `/proc/self/task` до старта, в пике (сэмплер раз в
//! 1 мс) и после закрытия всех стримов.
//!
//! Что именно воспроизводится офлайн (как в `tests/http_lifecycle.rs`):
//! реальные HTTP-хендлеры (`crate::api`) и реальный движок, без логина и
//! сокетов. Сетевой слой библиотеки (`soulseek_rs`) заменён: у клиента нет
//! сессии, поэтому поиск завершается ошибкой, а удерживаемый сценарий питается
//! от `engine::test_live_search`. Потоки-акторы пиров (главный источник «~1000»)
//! офлайн не создаются — их потолок задаётся `Client::set_max_peers(MAX_PEERS)`.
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
// Индексная страница к бюджету потоков отношения не имеет.
mod web {
    pub async fn index() -> &'static str {
        "offline"
    }
}

mod engine {
    include!("../src/engine.rs");

    #[cfg(test)]
    mod thread_budget_tests {
        use super::*;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};
        use std::time::{Duration, Instant};

        /// Сколько потоков живёт в процессе прямо сейчас.
        ///
        /// Пустой ответ означает, что `/proc` недоступен (не Linux) — тест
        /// тогда честно пропускается, а не зеленеет на нуле.
        fn thread_snapshot() -> Vec<(u32, String)> {
            let mut threads = Vec::new();
            let Ok(dir) = std::fs::read_dir("/proc/self/task") else {
                return threads;
            };
            for entry in dir.flatten() {
                let Ok(tid) = entry.file_name().to_string_lossy().parse::<u32>() else {
                    continue;
                };
                let comm = std::fs::read_to_string(entry.path().join("comm")).unwrap_or_default();
                threads.push((tid, comm.trim_end().to_owned()));
            }
            threads
        }

        fn thread_count() -> usize {
            thread_snapshot().len()
        }

        /// Сэмплер пика: читает `/proc/self/task` раз в 1 мс до `stop`.
        ///
        /// Свой поток сэмплера тоже попадает в счёт (и в базовое значение, и в
        /// пик только если базовое снято при работающем сэмплере). Здесь
        /// базовое снимается ДО сэмплера, поэтому пик завышен на 1 — в
        /// безопасную сторону.
        struct Sampler {
            stop: Arc<AtomicBool>,
            peak: Arc<AtomicUsize>,
            peak_names: Arc<Mutex<Vec<String>>>,
            handle: Option<std::thread::JoinHandle<()>>,
        }

        impl Sampler {
            fn start() -> Self {
                let stop = Arc::new(AtomicBool::new(false));
                let peak = Arc::new(AtomicUsize::new(0));
                let peak_names = Arc::new(Mutex::new(Vec::new()));
                let thread_stop = stop.clone();
                let thread_peak = peak.clone();
                let thread_names = peak_names.clone();
                let handle = std::thread::Builder::new()
                    .name("thread-budget-sampler".to_owned())
                    .spawn(move || {
                        while !thread_stop.load(Ordering::Acquire) {
                            let snapshot = thread_snapshot();
                            let count = snapshot.len();
                            if count > thread_peak.load(Ordering::Acquire) {
                                thread_peak.store(count, Ordering::Release);
                                *thread_names.lock().unwrap_or_else(|p| p.into_inner()) =
                                    snapshot.into_iter().map(|(_, name)| name).collect();
                            }
                            std::thread::sleep(Duration::from_millis(1));
                        }
                    })
                    .expect("spawn sampler");
                Self {
                    stop,
                    peak,
                    peak_names,
                    handle: Some(handle),
                }
            }

            fn stop(mut self) -> (usize, Vec<String>) {
                self.stop.store(true, Ordering::Release);
                if let Some(handle) = self.handle.take() {
                    let _ = handle.join();
                }
                let peak = self.peak.load(Ordering::Acquire);
                let names = self
                    .peak_names
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clone();
                (peak, names)
            }
        }

        struct Fixture {
            dir: std::path::PathBuf,
            config: Config,
            state: Arc<State>,
        }

        impl Fixture {
            fn new() -> Self {
                let dir =
                    std::env::temp_dir().join(format!("thread-budget-{}", uuid::Uuid::new_v4()));
                std::fs::create_dir_all(&dir).unwrap();
                let mut config: Config =
                    toml::from_str("username='offline'\npassword='unused'\nlisten_port=0\n")
                        .unwrap();
                config.download_dir = dir.join("downloads").to_string_lossy().into_owned();
                config.state_dir = dir.join("state").to_string_lossy().into_owned();
                let state = Arc::new(initial_state(&config));
                Self { dir, config, state }
            }

            /// Движок с РЕАЛЬНЫМ клиентом библиотеки (без сессии): настоящий
            /// `start_live_search` поднимает свои два потока и упирается в
            /// отсутствие сессии — ровно то, что нужно для бюджета потоков.
            fn start(&self) -> Arc<Engine> {
                let (tx_urgent, urgent) = mpsc::sync_channel(4);
                let (tx_normal, normal) = mpsc::sync_channel(4);
                let client = Client::with_settings(ClientSettings::new("offline", "unused"));
                let engine = Arc::new(Engine {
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
                });
                let state = self.state.clone();
                let config = self.config.clone();
                let store = engine.store.clone();
                let control = engine.control.clone();
                let worker = std::thread::spawn(move || {
                    run_engine(
                        std::sync::Arc::new(std::sync::RwLock::new(Client::with_settings(
                            ClientSettings::new("offline", "unused"),
                        ))),
                        urgent,
                        normal,
                        state,
                        store,
                        config,
                        control,
                    );
                });
                *engine.worker.lock().unwrap() = Some(worker);
                engine
            }
        }

        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.dir);
            }
        }

        fn hit(user: &str, path: &str) -> SearchHit {
            SearchHit {
                user: user.into(),
                path: path.into(),
                size: 8,
                free_slot: true,
                speed: Some(1),
                attribs: Default::default(),
                queue_length: 0,
                locked_file_count: 0,
            }
        }

        fn query(text: &str) -> crate::api::SearchStreamQuery {
            crate::api::SearchStreamQuery {
                query: text.into(),
                limit: Some(10),
                dedupe: false,
                lossless_only: false,
                free_slot_only: false,
                timeout_seconds: None,
            }
        }

        fn body_text(bytes: &[u8]) -> String {
            String::from_utf8_lossy(bytes).into_owned()
        }

        /// Ждём возврата к базовому уровню. Возвращает (сколько стало, сколько ждали).
        async fn wait_for_baseline(base: usize, slack: usize) -> (usize, Duration) {
            let started = Instant::now();
            loop {
                let now = thread_count();
                if now <= base + slack {
                    return (now, started.elapsed());
                }
                if started.elapsed() >= Duration::from_secs(60) {
                    return (now, started.elapsed());
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }

        /// Главный live-check: 4 одновременных SSE-поиска, пик и возврат.
        ///
        /// Фаза 1 — настоящий путь: HTTP-роут `/api/searches/stream` →
        /// `Engine::start_live_search` (2 потока на поиск) → SSE. Сессии нет,
        /// поэтому стрим заканчивается событием ошибки — потоки поиска при этом
        /// реальные.
        ///
        /// Фаза 2 — удержание: 4 стрима одновременно живут ~1 с (источник
        /// `test_live_search`), чтобы пик был не мгновенным, а устойчивым.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn four_concurrent_sse_searches_return_threads_to_baseline() {
            if thread_snapshot().is_empty() {
                eprintln!("thread-budget: /proc/self/task недоступен, замер пропущен");
                return;
            }
            let f = Fixture::new();
            let engine = f.start();

            // Воркер движка и рантайм уже живут — это и есть база.
            let base = thread_count();
            eprintln!("thread-budget: baseline={base}");

            // ---- Фаза 1: настоящий путь /api/searches/stream ----
            let app = crate::api::router(
                engine.clone(),
                Some("budget-key-0123456789".into()),
                std::collections::HashMap::new(),
                std::sync::Arc::new(crate::webauth::WebAuth::in_memory("admin", "longenough")),
                std::sync::Arc::new(crate::api::SettingsInfo::default()),
            );
            let sampler = Sampler::start();
            let mut requests = Vec::new();
            for index in 0..4 {
                let app = app.clone();
                requests.push(tokio::spawn(async move {
                    use axum::body::Body;
                    use axum::http::Request;
                    use tower::ServiceExt;
                    let response = app
                        .oneshot(
                            Request::builder()
                                .uri(format!("/api/searches/stream?query=song-{index}&limit=10"))
                                .header("x-api-key", "budget-key-0123456789")
                                .body(Body::empty())
                                .unwrap(),
                        )
                        .await
                        .unwrap();
                    let status = response.status();
                    let event_stream = response
                        .headers()
                        .get("content-type")
                        .and_then(|value| value.to_str().ok())
                        .is_some_and(|value| value.starts_with("text/event-stream"));
                    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
                        .await
                        .unwrap();
                    (status, event_stream, body_text(&bytes))
                }));
            }
            let mut real_bodies = Vec::new();
            for request in requests {
                real_bodies.push(request.await.unwrap());
            }
            let (peak_real, real_names) = sampler.stop();
            for (status, event_stream, body) in &real_bodies {
                assert_eq!(*status, 200, "SSE-роут должен отвечать 200: {body}");
                assert!(*event_stream, "content-type обязан быть text/event-stream");
                assert!(body.contains("event: "), "пустой SSE-поток: {body}");
            }
            eprintln!(
                "thread-budget: peak_real_path={peak_real} (+1 поток сэмплера), live-search потоков в пике: {}",
                real_names
                    .iter()
                    .filter(|name| name.starts_with("slskrd-live"))
                    .count()
            );
            assert_eq!(
                engine.active_live_searches(),
                0,
                "все живые поиски обязаны освободить слот"
            );

            // ---- Фаза 2: 4 стрима, удерживаемых одновременно ~1 с ----
            let sampler = Sampler::start();
            let mut streams = Vec::new();
            for index in 0..4 {
                let stages = vec![
                    vec![hit(&format!("peer-{index}"), &format!("one-{index}.flac"))],
                    vec![hit(&format!("peer-{index}"), &format!("two-{index}.flac"))],
                    vec![hit(
                        &format!("peer-{index}"),
                        &format!("three-{index}.flac"),
                    )],
                    vec![hit(&format!("peer-{index}"), &format!("four-{index}.flac"))],
                    vec![hit(&format!("peer-{index}"), &format!("five-{index}.flac"))],
                    vec![hit(&format!("peer-{index}"), &format!("six-{index}.flac"))],
                ];
                let engine = engine.clone();
                let query = query(&format!("song-{index}"));
                streams.push(tokio::spawn(async move {
                    let live = crate::engine::test_live_search(&query.query, stages);
                    let response =
                        crate::api::stream_test_seams::stream_with_live(engine, query, live).await;
                    assert_eq!(response.status(), 200);
                    let bytes = tokio::time::timeout(
                        Duration::from_secs(30),
                        axum::body::to_bytes(response.into_body(), 1 << 20),
                    )
                    .await
                    .expect("SSE-поток не закрылся за 30 с")
                    .unwrap();
                    body_text(&bytes)
                }));
            }
            let mut held_bodies = Vec::new();
            for stream in streams {
                held_bodies.push(stream.await.unwrap());
            }
            let (peak_held, held_names) = sampler.stop();
            for body in &held_bodies {
                assert!(
                    body.contains("event: done"),
                    "нет финального события: {body}"
                );
            }
            eprintln!(
                "thread-budget: peak_sustained={peak_held} (+1 поток сэмплера), потоки в пике: {held_names:?}"
            );
            assert_eq!(
                engine.active_live_searches(),
                0,
                "после закрытия стримов счётчик живых поисков обязан быть нулём"
            );

            // ---- Возврат к базе ----
            let (final_count, waited) = wait_for_baseline(base, 8).await;
            let leftovers: Vec<String> = thread_snapshot()
                .into_iter()
                .map(|(_, name)| name)
                .filter(|name| name.starts_with("slskrd-live"))
                .collect();
            eprintln!(
                "thread-budget: final={final_count} baseline={base} return={waited:?} \
                 (peak_real_path={peak_real}, peak_sustained={peak_held})"
            );

            engine.shutdown().await.unwrap();
            assert!(
                leftovers.is_empty(),
                "потоки живого поиска пережили все стримы: {leftovers:?}"
            );
            assert!(
                final_count <= base + 8,
                "потоки не вернулись к базе: base={base}, final={final_count}, ждали {waited:?}"
            );
            assert!(
                waited <= Duration::from_secs(60),
                "возврат к базе занял {waited:?} > 60 с (base={base}, final={final_count})"
            );
        }
    }
}
