//! Офлайн-проверка устойчивости сессии: что slskrd считает и показывает при
//! потере соединения с сервером и что именно возвращается в норму после
//! восстановления.
//!
//! ROADMAP: «`session_drops`, переподключения и деградация сессии под
//! нестабильной сетью». Здесь это факты из кода, а не рассуждение:
//!
//! * единственная точка инкремента — `State::record_session_drop`
//!   (`src/state.rs`), вызывается ровно один раз из `supervise_session`
//!   (`src/engine.rs`) под охраной `session_loss(..).is_some()`;
//! * «восстановление» — это `client.connect()` + `client.login() == Ok(true)`,
//!   после которого движок пишет `session.reconnected` и снимает ТОЛЬКО
//!   ошибку сессии (`State::clear_session_error`); чужие `last_error`
//!   (хранилище, поиск) остаются. Счётчик при этом НЕ обнуляется — он за всю
//!   жизнь процесса (`src/state.rs`);
//! * `degraded` — это ТОЛЬКО здоровье хранилища (`persistence_error` в
//!   `src/api.rs`), сессия на него не влияет;
//! * `/api/status` отдаёт `session_drops` и `session_loss` (причина потери
//!   прямо сейчас или `null`) — видимость вместо нового 503.
//!
//! Граница офлайна. Потеря сессии выставляется библиотекой внутри актора
//! сервера (`SessionWatch::record` в `soulseek-rs-lib`), публичного сеттера у
//! `Client` нет, а `supervise_session` на реальной потере делает `connect` +
//! `login` и при отказе завершает процесс (`std::process::exit(3)`) — в
//! тестовом бинаре это убило бы весь прогон. Поэтому полный путь идёт через
//! `engine::session_test_seams` (`force_loss` + `reconnect_ok`): шов подменяет
//! факт потери и исход переподключения, а выход из процесса отключает только
//! пока взведён. Прод-поведение шов не меняет — он `cfg(test)`, а состояние
//! шва потоколокальное: тесты одного таргета (`cargo test`) идут параллельными
//! нитями, и общий на процесс флаг потери из одного теста видел бы движок
//! другого (ровно этот флейк и починен).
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

        /// Хранилище рядом с состоянием: сторожу сессии оно нужно, чтобы
        /// сохранить состояние перед `exit(3)` при отказе в логине.
        fn fixture_store(config: &Config) -> Store {
            Store::new(&std::path::PathBuf::from(&config.state_dir))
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
            assert_eq!(
                status["session_drops"].as_u64(),
                Some(5),
                "/api/status обязан отдавать счётчик потерь: {body}"
            );
            assert!(
                status.get("session_loss").is_some(),
                "/api/status обязан отдавать состояние сессии: {body}"
            );
            assert_eq!(
                status["session_loss"],
                serde_json::Value::Null,
                "сессия жива — потери прямо сейчас нет: {body}"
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

        /// Ошибка сессии снимается восстановлением, а ЧУЖАЯ ошибка (хранилище)
        /// остаётся: `src/engine.rs` на удачном логине зовёт `clear_session_error`,
        /// а не `set_error(None)`.
        #[test]
        fn recovery_clears_session_error_and_keeps_foreign_errors() {
            let f = Fixture::new();
            let engine = f.engine();
            f.state.set_error(Some("state.json не записался".into()));
            f.state
                .set_session_error("сессия потеряна: соединение оборвалось".to_owned());
            f.state.record_session_drop();

            let diagnostics = engine.diagnostics();
            assert_eq!(
                diagnostics["session"]["last_error"].as_str(),
                Some("сессия потеряна: соединение оборвалось"),
                "пока сессия потеряна, last_error объясняет молчание сети"
            );
            assert_eq!(diagnostics["session"]["drops"].as_u64(), Some(1));

            // Ровно то, что делает `supervise_session` после удачного логина.
            f.state.clear_session_error();

            let diagnostics = engine.diagnostics();
            assert_eq!(
                diagnostics["session"]["last_error"].as_str(),
                Some("state.json не записался"),
                "восстановление сессии не смеет стирать чужую ошибку"
            );
            assert_eq!(
                diagnostics["session"]["drops"].as_u64(),
                Some(1),
                "восстановление не обнуляет счётчик потерь"
            );
            assert_eq!(f.state.session_error(), None);
            assert_eq!(engine.stats()["session_drops"].as_u64(), Some(1));
            assert_eq!(
                engine.persistence_error(),
                None,
                "хранилище здесь здорово: ошибка в last_error — из прошлого"
            );
        }

        /// Собирает имена `event`-полей из tracing: так видно, что
        /// `session.reconnected` действительно опубликован, а не «должен был».
        #[derive(Clone, Default)]
        struct EventNames(std::sync::Arc<std::sync::Mutex<Vec<String>>>);

        impl EventNames {
            fn snapshot(&self) -> Vec<String> {
                self.0.lock().unwrap_or_else(|p| p.into_inner()).clone()
            }
        }

        /// Минимальный подписчик: только имя `event`-поля, без вывода в stdout.
        impl tracing::Subscriber for EventNames {
            fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
                true
            }

            fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
                tracing::span::Id::from_u64(1)
            }

            fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

            fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {
            }

            fn event(&self, event: &tracing::Event<'_>) {
                use tracing::field::{Field, Visit};
                struct Name(Option<String>);
                impl Visit for Name {
                    fn record_str(&mut self, field: &Field, value: &str) {
                        if field.name() == "event" {
                            self.0 = Some(value.to_owned());
                        }
                    }
                    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
                        if field.name() == "event" && self.0.is_none() {
                            self.0 = Some(format!("{value:?}"));
                        }
                    }
                }
                let mut name = Name(None);
                event.record(&mut name);
                if let Some(name) = name.0 {
                    self.0.lock().unwrap_or_else(|p| p.into_inner()).push(name);
                }
            }

            fn enter(&self, _span: &tracing::span::Id) {}

            fn exit(&self, _span: &tracing::span::Id) {}
        }

        /// Полный путь через шов — оба исхода подряд в ОДНОМ тесте.
        ///
        /// Шов уже потоколокальный (`engine::session_test_seams`), поэтому чужой
        /// тест его не видит и `reset()` одного не стирает `force_loss`
        /// другого. Но сценарии всё равно живут в одном тесте: они пишут в один
        /// и тот же шов по очереди, а `reset()` между ними делает состояние
        /// явным — так тест читается как последовательность, а не как набор
        /// независимых заявок на общую подмену.
        ///
        /// ⚠️ Флейвор рантайма обязан остаться `current_thread` (умолчание):
        /// шов потоколокальный, а между взводом и проверкой есть `await`
        /// (`/api/status`). На `multi_thread` задача могла бы сменить нить и
        /// увидеть пустой шов.
        ///
        /// Сценарий 1 (отказ): процесс не выходит, потеря видна, drops учтён.
        /// Сценарий 2 (успех): drops+1, `session.reconnected` опубликован,
        /// состояние вернулось в норму, `degraded` остался про хранилище.
        #[tokio::test]
        async fn loss_and_recovery_through_the_seam_cover_both_outcomes() {
            use super::session_test_seams as seams;
            let f = Fixture::new();
            let engine = f.engine();
            let mut client = Client::with_settings(ClientSettings::new("offline", "unused"));

            // --- Сценарий 0: логин занял второй клиент ---
            // ⛔ Мгновенный перелогин устраивал пинг-понг вытеснений: сторож
            // обязан НЕ переподключаться сразу, а назвать причину.
            seams::force_loss(SessionLoss::Displaced);
            seams::reconnect_ok();
            supervise_session(&mut client, &f.state, &fixture_store(&f.config));
            seams::reset();

            assert_eq!(
                f.state.session_drops(),
                1,
                "потеря учитывается до попытки переподключения"
            );
            assert!(
                f.state
                    .session_error()
                    .is_some_and(|error| error.contains("другой")),
                "причина потери обязана остаться в состоянии: {:?}",
                f.state.session_error()
            );

            // --- Сценарий 1: соединение оборвалось, вход отклонён ---
            seams::force_loss(SessionLoss::Disconnected);
            seams::reconnect_rejected();
            supervise_session(&mut client, &f.state, &fixture_store(&f.config));
            seams::reset();

            assert_eq!(f.state.session_drops(), 2, "вторая потеря — +1");

            // --- Сценарий 2: потеря → reconnect → восстановление ---
            seams::force_loss(SessionLoss::Disconnected);
            seams::reconnect_ok();
            // «Потеря прямо сейчас» видна тем же полем, что отдаёт /api/status.
            assert_eq!(
                engine.session_loss(),
                Some("disconnected"),
                "шов обязан выставлять ровно ту потерю, что видит сторож"
            );
            assert_eq!(
                f.state.session_drops(),
                2,
                "две потери уже исторические (Displaced и отказ входа)"
            );
            // То же видно и снаружи: /api/status честно показывает потерю, но
            // 503 при этом не вводится — он остаётся за хранилищем.
            let (code, body) = get(engine.clone(), "/api/status").await;
            assert_eq!(code, 200, "потеря сессии — не повод для 503: {body}");
            let status: serde_json::Value = serde_json::from_str(&body).unwrap();
            assert_eq!(status["session_drops"].as_u64(), Some(2));
            assert_eq!(status["session_loss"], serde_json::json!("disconnected"));
            assert_eq!(status["degraded"], serde_json::json!(false));

            let names = EventNames::default();
            tracing::subscriber::with_default(names.clone(), || {
                supervise_session(&mut client, &f.state, &fixture_store(&f.config))
            });
            seams::reset();

            assert_eq!(
                f.state.session_drops(),
                3,
                "вторая потеря — ровно +1 к счётчику"
            );
            assert!(
                names.snapshot().iter().any(|n| n == "session.reconnected"),
                "событие восстановления обязано быть опубликовано: {:?}",
                names.snapshot()
            );
            // Состояние вернулось в норму: причина снята, потеря больше не видна.
            assert_eq!(f.state.session_error(), None);
            assert_eq!(f.state.last_error(), None);
            assert_eq!(engine.session_loss(), None);
            assert_eq!(
                f.state.session_drops(),
                3,
                "счётчик остаётся историческим и после восстановления"
            );
            assert_eq!(engine.persistence_error(), None);

            let (code, body) = get(engine, "/api/status").await;
            assert_eq!(code, 200, "{body}");
            let status: serde_json::Value = serde_json::from_str(&body).unwrap();
            assert_eq!(status["session_drops"].as_u64(), Some(3));
            assert_eq!(
                status["session_loss"],
                serde_json::Value::Null,
                "после восстановления потери нет: {body}"
            );
            assert_eq!(status["degraded"], serde_json::json!(false));
            assert_eq!(status["last_error"], serde_json::Value::Null);
        }

        /// Охрана единственной точки инкремента: живая сессия — ноль записей.
        ///
        /// `supervise_session` выходит на первой строке, если потери нет
        /// (`src/engine.rs`), поэтому повторные вызовы на живой сессии не
        /// двигают ни счётчик, ни `last_error`. Ветка с реальной потерей
        /// проходится только через шов (`session_test_seams`) — здесь его нет
        /// специально: проверяется именно охрана «потери нет — не считаем».
        #[test]
        fn a_live_session_records_no_drops_at_all() {
            let state = Arc::new(State::default());
            let mut client = Client::with_settings(ClientSettings::new("offline", "unused"));
            assert!(
                client.session_loss().is_none(),
                "у клиента без логина потери нет — иначе ветка ниже не про охрану"
            );

            let store = Store::new(&std::env::temp_dir().join("session-recovery-live"));
            for _ in 0..3 {
                supervise_session(&mut client, &state, &store);
            }
            assert_eq!(
                state.session_drops(),
                0,
                "живая сессия не должна накручивать счётчик"
            );
            assert_eq!(state.last_error(), None);
        }

        /// Живая петля движка без потерь: счётчик остаётся нулевым.
        ///
        /// Ждём не «достаточно миллисекунд», а двух состоявшихся витков петли:
        /// каждый виток — это и есть проверка сессии (`session_loss`), которая
        /// при потере инкрементит счётчик. Опрос с шагом 10 мс и дедлайном:
        /// под нагрузкой тест подождёт дольше, но не позеленеет вслепую и не
        /// упадёт от того, что петля не успела дойти до проверки.
        ///
        /// Шов (`session_test_seams`) потоколокальный, поэтому петля в своей
        /// нити видит только прод-поведение — потерь, взведённых соседним
        /// тестом, для неё не существует.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn engine_loop_without_loss_keeps_the_counter_at_zero() {
            use super::session_test_seams as seams;
            let f = Fixture::new();
            let engine = f.start();
            let baseline = seams::engine_passes();
            let deadline = Instant::now() + Duration::from_secs(30);
            while seams::engine_passes() < baseline + 2 {
                assert!(
                    Instant::now() < deadline,
                    "петля движка не сделала двух витков за 30 с"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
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
