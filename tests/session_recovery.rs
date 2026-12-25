//! Офлайн-проверка устойчивости сессии: что slskrd считает и показывает при
//! потере соединения с сервером и что именно возвращается в норму после
//! восстановления.
//!
//! ROADMAP: «`session_drops`, переподключения и деградация сессии под
//! нестабильной сетью». Здесь это факты из кода, а не рассуждение:
//!
//! * единственная точка инкремента — `State::record_session_drop`
//!   (`src/state.rs:916-920`), вызывается ровно один раз из `supervise_session`
//!   (`src/engine.rs:3568`) под охраной `client.session_loss().is_some()`
//!   (`src/engine.rs:3561-3563`);
//! * «восстановление» — это `client.connect()` + `client.login() == Ok(true)`,
//!   после которого движок пишет `session.reconnected` и снимает `last_error`
//!   (`src/engine.rs:3569-3574`); счётчик при этом НЕ обнуляется — он за всю
//!   жизнь процесса (`src/state.rs:604-607`);
//! * `degraded` — это ТОЛЬКО здоровье хранилища (`src/api.rs:1347-1350`,
//!   `src/api.rs:1498`), сессия на него не влияет.
//!
//! Граница офлайна. Потеря сессии выставляется библиотекой внутри актора
//! сервера (`SessionWatch::record` в `soulseek-rs-lib`), публичного сеттера у
//! `Client` нет, а `supervise_session` на реальной потере делает `connect` +
//! `login` и при отказе завершает процесс (`std::process::exit(3)`,
//! `src/engine.rs:3575-3587`) — в тестовом бинаре это убило бы весь прогон.
//! Поэтому офлайн проверяется всё, что наблюдаемо без сети: контракт счётчика
//! (+1 за событие, монотонность, отсутствие ложных срабатываний), отражение в
//! `/api/metrics`, `/api/stats`, `/api/diagnostics`, `/api/status`, связь
//! `degraded` с хранилищем и снятие `last_error` шагом восстановления. Ветка
//! `session_loss() == Some(_)` требует тестового шва — см. отчёт.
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
// Индексная страница к сессии отношения не имеет.
mod web {
    pub async fn index() -> &'static str {
        "offline"
    }
}

mod engine {
    include!("../src/engine.rs");

    #[cfg(test)]
    mod session_recovery_tests {
        use super::*;
        use std::time::{Duration, Instant};

        struct Fixture {
            dir: std::path::PathBuf,
            config: Config,
            state: Arc<State>,
        }

        impl Fixture {
            fn new() -> Self {
                let dir =
                    std::env::temp_dir().join(format!("session-recovery-{}", uuid::Uuid::new_v4()));
                std::fs::create_dir_all(&dir).unwrap();
                let mut config: Config =
                    toml::from_str("username='offline'\npassword='unused'\nlisten_port=0").unwrap();
                config.download_dir = dir.join("downloads").to_string_lossy().into_owned();
                config.state_dir = dir.join("state").to_string_lossy().into_owned();
                let state = Arc::new(initial_state(&config));
                Self { dir, config, state }
            }

            /// Движок без потока-воркера: нужны только реальные `diagnostics`,
            /// `stats` и HTTP-хендлеры, сокеты и логин не участвуют.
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

            /// Движок с настоящим циклом `run_engine` — для проверки, что в
            /// живой петле без потерь счётчик не дёргается.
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

        const KEY: &str = "session-key-0123456789";

        fn app(engine: Arc<Engine>) -> axum::Router {
            crate::api::router(
                engine,
                Some(KEY.to_owned()),
                std::collections::HashMap::new(),
                std::sync::Arc::new(crate::webauth::WebAuth::in_memory("admin", "longenough")),
                std::sync::Arc::new(crate::api::SettingsInfo::default()),
            )
        }

        async fn get(engine: Arc<Engine>, uri: &str) -> (u16, String) {
            use axum::body::Body;
            use axum::http::Request;
            use tower::ServiceExt;
            let response = app(engine)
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
            let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
                .await
                .unwrap();
            (status, String::from_utf8_lossy(&bytes).into_owned())
        }

        /// Значение из Prometheus-текста: `name value` без меток.
        fn metric(text: &str, name: &str) -> Option<u64> {
            text.lines()
                .find_map(|line| line.strip_prefix(&format!("{name} ")))
                .and_then(|value| value.trim().parse::<u64>().ok())
        }

        /// Одно событие потери — ровно +1, и счётчик только растёт.
        ///
        /// Это контракт `record_session_drop` (`src/state.rs:916-920`):
        /// `fetch_add(1) + 1`. Счётчик не персистится и не обнуляется при
        /// восстановлении, поэтому «было и прошло» видно без grep'а журнала.
        #[test]
        fn one_loss_adds_exactly_one_and_the_counter_only_grows() {
            let state = State::default();
            assert_eq!(state.session_drops(), 0, "новый процесс начинает с нуля");

            assert_eq!(state.record_session_drop(), 1, "первая потеря");
            assert_eq!(state.session_drops(), 1);

            assert_eq!(state.record_session_drop(), 2, "вторая потеря");
            assert_eq!(state.record_session_drop(), 3, "третья потеря");
            assert_eq!(
                state.session_drops(),
                3,
                "три события — три единицы, ни больше ни меньше"
            );

            // «Восстановление» не обнуляет историю: счётчик живёт с процессом.
            state.set_error(None);
            assert_eq!(state.session_drops(), 3);
        }

        /// Диагностика и статистика показывают ровно то же число, что счётчик.
        #[test]
        fn diagnostics_and_stats_agree_with_the_counter() {
            let f = Fixture::new();
            let engine = f.engine();
            for expected in 1..=4 {
                assert_eq!(f.state.record_session_drop(), expected);
            }

            let diagnostics = engine.diagnostics();
            assert_eq!(diagnostics["session"]["drops"].as_u64(), Some(4));
            assert_eq!(
                diagnostics["session"]["last_error"].as_str(),
                None,
                "потеря сессии сама по себе last_error не выставляет"
            );
            assert_eq!(engine.stats()["session_drops"].as_u64(), Some(4));
            assert_eq!(
                engine.stats()["last_error"].as_str(),
                None,
                "stats берёт тот же last_error состояния"
            );
            assert_eq!(f.state.session_drops(), 4);
        }

        /// `/api/metrics` отдаёт `slskrd_session_drops_total`, `degraded` же
        /// следует ТОЛЬКО за хранилищем: сессия на него не влияет.
        ///
        /// Это и есть ассерт на «деградацию»: `slskrd_degraded` =
        /// `persistence_error().is_some()` (`src/api.rs:1347-1350`), а
        /// `/api/status.degraded` — то же самое (`src/api.rs:1498`). Пять
        /// потерь сессии и битое хранилище — разные состояния, и второе
        /// проверяется отдельно через реальный отказ записи.
        #[tokio::test]
        async fn metrics_render_session_drops_and_degraded_tracks_persistence_only() {
            let f = Fixture::new();
            let engine = f.engine();
            for _ in 0..5 {
                f.state.record_session_drop();
            }

            let (code, body) = get(engine.clone(), "/api/metrics").await;
            assert_eq!(code, 200, "метрики обязаны отвечать: {body}");
            assert_eq!(
                metric(&body, "slskrd_session_drops_total"),
                Some(5),
                "метрика расходится со счётчиком: {body}"
            );
            assert_eq!(
                metric(&body, "slskrd_degraded"),
                Some(0),
                "потеря сессии не делает демон degraded по метрике"
            );

            let (code, body) = get(engine.clone(), "/api/status").await;
            assert_eq!(code, 200);
            let status: serde_json::Value = serde_json::from_str(&body).unwrap();
            assert_eq!(status["degraded"], serde_json::json!(false));
            assert_eq!(status["last_error"], serde_json::Value::Null);
            assert!(
                status.get("session_drops").is_none(),
                "факт: в /api/status счётчика потерь нет — он только в \
                 /api/diagnostics, /api/stats и метриках (src/api.rs:1489-1500)"
            );

            // Ломаем хранилище честным способом: каталог на месте временного файла.
            std::fs::create_dir_all(&f.config.state_dir).unwrap();
            std::fs::create_dir(f.dir.join("state").join("state.json.tmp")).unwrap();
            let store = engine.store.clone();
            assert!(persist_state(&f.state, &store).is_err());
            assert!(
                store.health_error().is_some(),
                "отказ записи обязан оставить след в здоровье хранилища"
            );

            let (code, body) = get(engine.clone(), "/api/metrics").await;
            assert_eq!(code, 200);
            assert_eq!(
                metric(&body, "slskrd_degraded"),
                Some(1),
                "degraded обязан подняться на отказе хранилища: {body}"
            );
            assert_eq!(
                metric(&body, "slskrd_session_drops_total"),
                Some(5),
                "счётчик потерь не зависит от хранилища: {body}"
            );

            let (code, body) = get(engine.clone(), "/api/status").await;
            assert_eq!(code, 503, "degraded-статус отдаётся как 503: {body}");
            let status: serde_json::Value = serde_json::from_str(&body).unwrap();
            assert_eq!(status["degraded"], serde_json::json!(true));
            assert!(status["persistence_error"].is_string());

            // Лечим — и «нормальное» состояние возвращается: degraded 0.
            std::fs::remove_dir(f.dir.join("state").join("state.json.tmp")).unwrap();
            persist_state(&f.state, &store).unwrap();
            assert!(store.health_error().is_none());
            let (code, body) = get(engine.clone(), "/api/metrics").await;
            assert_eq!(code, 200);
            assert_eq!(metric(&body, "slskrd_degraded"), Some(0), "{body}");
            let (code, _) = get(engine, "/api/status").await;
            assert_eq!(code, 200, "после починки хранилища статус снова 200");
        }

        /// Шаг восстановления (`state.set_error(None)`, `src/engine.rs:3573`)
        /// снимает `last_error`, но не трогает историю потерь.
        #[test]
        fn recovery_clears_last_error_and_keeps_drop_history() {
            let f = Fixture::new();
            let engine = f.engine();
            f.state.set_error(Some("соединение потеряно".into()));
            f.state.record_session_drop();

            let diagnostics = engine.diagnostics();
            assert_eq!(
                diagnostics["session"]["last_error"].as_str(),
                Some("соединение потеряно")
            );
            assert_eq!(diagnostics["session"]["drops"].as_u64(), Some(1));

            // Ровно то, что делает `supervise_session` после удачного логина.
            f.state.set_error(None);

            let diagnostics = engine.diagnostics();
            assert_eq!(diagnostics["session"]["last_error"].as_str(), None);
            assert_eq!(
                diagnostics["session"]["drops"].as_u64(),
                Some(1),
                "восстановление не обнуляет счётчик потерь"
            );
            assert_eq!(engine.stats()["session_drops"].as_u64(), Some(1));
            assert_eq!(
                engine.persistence_error(),
                None,
                "«нормальное» по коду = last_error снят, хранилище здорово, \
                 счётчик остался историческим"
            );
        }

        /// Охрана единственной точки инкремента: живая сессия — ноль записей.
        ///
        /// `supervise_session` выходит на первой строке, если потери нет
        /// (`src/engine.rs:3561-3563`), поэтому повторные вызовы на живой
        /// сессии не двигают ни счётчик, ни `last_error`. Ветку с реальной
        /// потерей офлайн не пройти: `session_loss()` выставляет только актор
        /// библиотеки, а на отказе `connect`/`login` движок делает
        /// `std::process::exit(3)`.
        #[test]
        fn a_live_session_records_no_drops_at_all() {
            let state = Arc::new(State::default());
            let mut client = Client::with_settings(ClientSettings::new("offline", "unused"));
            assert!(
                client.session_loss().is_none(),
                "у клиента без логина потери нет — иначе ветка ниже не про охрану"
            );

            for _ in 0..3 {
                supervise_session(&mut client, &state);
            }
            assert_eq!(
                state.session_drops(),
                0,
                "живая сессия не должна накручивать счётчик"
            );
            assert_eq!(state.last_error(), None);
        }

        /// Живая петля движка без потерь: счётчик остаётся нулевым.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn engine_loop_without_loss_keeps_the_counter_at_zero() {
            let f = Fixture::new();
            let engine = f.start();
            tokio::time::sleep(Duration::from_millis(1200)).await;
            assert_eq!(
                f.state.session_drops(),
                0,
                "ложное срабатывание: движок без потерь записал разрыв"
            );
            assert_eq!(f.state.last_error(), None);
            engine.shutdown().await.unwrap();
            assert_eq!(
                f.state.session_drops(),
                0,
                "остановка движка тоже не является потерей сессии"
            );
        }
    }
}
