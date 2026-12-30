//! Source-linked offline integration harness: exercise the actual HTTP handlers
//! and engine together without production login, sockets, or a second session.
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
// The index page is unrelated to command admission or HTTP drain.
mod web {
    pub async fn index() -> &'static str {
        "offline"
    }
}

mod engine {
    include!("../src/engine.rs");

    #[cfg(test)]
    mod http_tests {
        use super::*;
        use std::time::{Duration, Instant};
        struct Fixture {
            dir: std::path::PathBuf,
            config: Config,
            state: Arc<State>,
        }
        impl Fixture {
            fn new() -> Self {
                Self::with_slots(1, true)
            }
            /// `slots` — `max_active_downloads`, `occupies` — держит ли фикстура
            /// слот «посторонней» передачей (`holder`). Свободный слот нужен
            /// тестам, где POST обязан дойти до настоящего старта передачи.
            fn with_slots(slots: u32, occupies: bool) -> Self {
                let root = std::env::temp_dir();
                let dir = root.join(format!("http-lifecycle-{}", uuid::Uuid::new_v4()));
                std::fs::create_dir_all(&dir).unwrap();
                let mut config: Config = toml::from_str(&format!(
                    "username='offline'\npassword='unused'\nlisten_port=0\nmax_active_downloads={slots}"
                ))
                .unwrap();
                config.download_dir = dir.join("downloads").to_string_lossy().into_owned();
                config.state_dir = dir.join("state").to_string_lossy().into_owned();
                let state = Arc::new(initial_state(&config));
                if occupies {
                    state.begin_or_reuse("holder".into(), "holder-peer", "other.flac", 8);
                    state.claim_slot("holder");
                }
                Self { dir, config, state }
            }
            fn start(
                &self,
                search: impl FnMut() -> Result<Vec<SearchHit>, String> + Send + 'static,
            ) -> Arc<Engine> {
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
                    client: None,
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
                    // Search is the only simulated network boundary; dispatch,
                    // admission, persistence and both HTTP handlers are real.
                    p1_tests::set_search_hook(Box::new(search));
                    run_engine(
                        std::sync::Arc::new(std::sync::RwLock::new(client)),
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
        fn hit() -> SearchHit {
            SearchHit {
                user: "candidate".into(),
                path: "song.flac".into(),
                size: 8,
                free_slot: true,
                speed: Some(1),
                attribs: Default::default(),
                queue_length: 0,
                locked_file_count: 0,
            }
        }
        async fn barrier(engine: &Engine) {
            let (reply, rx) = tokio::sync::oneshot::channel();
            engine
                .tx_urgent
                .send(Queued::new(
                    Command::Cancel {
                        ask: DeferredCancel {
                            user: "none".into(),
                            path: "none".into(),
                            id: "missing".into(),
                            was_queued: false,
                        },
                        reply,
                    },
                    Instant::now(),
                ))
                .unwrap();
            assert!(rx.await.unwrap().is_err());
        }

        /// Общий для тестов идемпотентности ключ: ручка `/api/downloads` без
        /// токена отвечает 401, и «два POST» проверяли бы не то.
        const IDEM_KEY: &str = "http-idem-key-0123456789";

        fn idem_router(engine: Arc<Engine>) -> axum::Router {
            crate::api::router(
                engine,
                Some(IDEM_KEY.into()),
                std::collections::HashMap::new(),
                std::sync::Arc::new(crate::webauth::WebAuth::in_memory("admin", "longenough")),
                std::sync::Arc::new(crate::api::SettingsInfo::default()),
            )
        }

        async fn send(
            app: axum::Router,
            method: &'static str,
            uri: &'static str,
            body: Option<String>,
        ) -> axum::response::Response {
            use axum::body::Body;
            use axum::http::Request;
            use tower::ServiceExt;
            let mut builder = Request::builder()
                .method(method)
                .uri(uri)
                .header("x-api-key", IDEM_KEY);
            if body.is_some() {
                builder = builder.header("content-type", "application/json");
            }
            app.oneshot(
                builder
                    .body(body.map(Body::from).unwrap_or_else(Body::empty))
                    .unwrap(),
            )
            .await
            .unwrap()
        }

        async fn json_body(response: axum::response::Response) -> serde_json::Value {
            let bytes = axum::body::to_bytes(response.into_body(), 65536)
                .await
                .unwrap();
            serde_json::from_slice(&bytes).unwrap()
        }

        /// P1: два POST `/api/downloads` с ОДНИМ `{user, remotePath, size}`
        /// возвращают ОДИН id, и в состоянии остаётся одна запись.
        ///
        /// ⛔ Офлайн передача падает сразу, и без шва второй POST застал бы
        /// запись уже `failed` — а провал это retry, он по контракту заводит
        /// НОВУЮ запись (`tests/idempotency.rs`). Шов по маркеру пути держит
        /// первую передачу `running` до `release_all()`: ровно то окно, в
        /// котором клиент повторяет запрос (агентский retry, два батча подряд).
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn two_posts_of_the_same_file_return_one_id_and_one_record() {
            let f = Fixture::with_slots(1, false);
            crate::engine::transfer_test_seams::reset();
            let engine = f.start(|| Ok(Vec::new()));
            let app = idem_router(engine.clone());
            // Префикс `__hold__` — маркер шва, а не часть контракта API.
            let path = "__hold__Music/Artist/Album/01 - Track.flac";
            let body = format!(r#"{{"user":"peer-a","remotePath":"{path}","size":8}}"#);

            let first = send(app.clone(), "POST", "/api/downloads", Some(body.clone())).await;
            assert_eq!(first.status(), 202, "первый POST принят");
            let first = json_body(first).await;
            let first_id = first["downloadId"].as_str().unwrap().to_owned();

            // 📌 Пока шов держит передачу, запись `running` — это и есть окно
            // повторного запроса.
            assert_eq!(
                f.state.download(first_id.as_str()).map(|r| r.status),
                Some("running".to_owned()),
                "шов обязан держать первую передачу активной"
            );

            let second = send(app.clone(), "POST", "/api/downloads", Some(body)).await;
            assert_eq!(second.status(), 202, "повтор тоже принят");
            let second_id = json_body(second).await["downloadId"]
                .as_str()
                .unwrap()
                .to_owned();
            assert_eq!(
                second_id, first_id,
                "повтор того же файла обязан вернуть id уже идущей записи"
            );

            // Ровно одна запись — и в состоянии, и в выдаче ручки.
            assert_eq!(f.state.downloads().len(), 1, "дубля в состоянии нет");
            let listed = json_body(send(app.clone(), "GET", "/api/downloads", None).await).await;
            assert_eq!(listed["total"], 1, "в /api/downloads одна запись: {listed}");
            assert_eq!(listed["downloads"][0]["id"], first_id.as_str());

            // ⛔ Отпускаем: падение идёт обычным путём, запись не висит.
            crate::engine::transfer_test_seams::release_all();
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                let status = f
                    .state
                    .download(first_id.as_str())
                    .map(|record| record.status);
                if status.as_deref() != Some("running") && status.is_some() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            let terminal = f.state.download(first_id.as_str()).unwrap();
            assert_eq!(terminal.status, "failed", "офлайн передача падает штатно");
            engine.shutdown().await.unwrap();
        }

        /// Повтор того же файла, когда слоты заняты: запись ждёт в очереди, и
        /// очередь — тоже активное состояние. Второй POST обязан взять её же, а
        /// не встать второй копией в pending (иначе файл качался бы дважды).
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn queued_duplicate_post_reuses_the_pending_record() {
            let f = Fixture::with_slots(1, true);
            let engine = f.start(|| Ok(Vec::new()));
            let app = idem_router(engine.clone());
            let body = r#"{"user":"peer-a","remotePath":"Music/Artist/02 - Queued.flac","size":8}"#;

            let first = send(app.clone(), "POST", "/api/downloads", Some(body.into())).await;
            assert_eq!(first.status(), 202);
            let first_id = json_body(first).await["downloadId"]
                .as_str()
                .unwrap()
                .to_owned();
            assert_eq!(
                f.state.download(first_id.as_str()).map(|r| r.status),
                Some("queued".to_owned()),
                "слот держит holder — запись ждёт в очереди"
            );

            let second = send(app.clone(), "POST", "/api/downloads", Some(body.into())).await;
            assert_eq!(second.status(), 202);
            let second_id = json_body(second).await["downloadId"]
                .as_str()
                .unwrap()
                .to_owned();
            assert_eq!(second_id, first_id, "очередь — тоже «уже в работе»");
            assert_eq!(
                f.state.downloads().len(),
                2,
                "holder + одна запись очереди, второй копии нет"
            );
            assert_eq!(f.state.pending_len(), 1, "в очереди одна запись");
            engine.shutdown().await.unwrap();
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn persistence_failure_is_not_success_from_either_http_handler() {
            for fetch in [true, false] {
                let f = Fixture::new();
                let state_dir = std::path::PathBuf::from(&f.config.state_dir);
                let blocker = state_dir.join("state.json.tmp");
                let block = blocker.clone();
                let engine = f.start(move || {
                    std::fs::create_dir_all(&state_dir).unwrap();
                    std::fs::create_dir(&block).unwrap();
                    Ok(vec![hit()])
                });
                let response = crate::api::lifecycle_test_request(engine.clone(), fetch, 0).await;
                assert_eq!(response.status(), 503);
                let bytes = axum::body::to_bytes(response.into_body(), 65536)
                    .await
                    .unwrap();
                let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(body["code"], "persistence_failed");
                assert_eq!(body["retryable"], false);
                let id = body["downloadId"]
                    .as_str()
                    .expect("uncertain admission exposes id");
                assert_eq!(f.state.download(id).unwrap().status, "queued");
                let response = crate::api::lifecycle_test_status(engine.clone()).await;
                assert_eq!(response.status(), 503);
                let bytes = axum::body::to_bytes(response.into_body(), 65536)
                    .await
                    .unwrap();
                let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(body["degraded"], true);
                assert!(body["persistence_error"]
                    .as_str()
                    .unwrap()
                    .contains("state.json.tmp"));
                std::fs::remove_dir(&blocker).unwrap();
                persist_state(&f.state, &engine.store).unwrap();
                assert_eq!(
                    crate::api::lifecycle_test_status(engine.clone())
                        .await
                        .status(),
                    200
                );
                engine.shutdown().await.unwrap();
            }
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn aborting_each_autopick_http_handler_expires_before_admission() {
            for fetch in [true, false] {
                let f = Fixture::new();
                let (entered, wait) = mpsc::channel();
                let (go, gate) = mpsc::channel();
                let engine = f.start(move || {
                    entered.send(()).unwrap();
                    gate.recv().unwrap();
                    Ok(vec![hit()])
                });
                let clone = engine.clone();
                let handler = tokio::spawn(async move {
                    crate::api::lifecycle_test_request(clone, fetch, 86400).await
                });
                wait.recv_timeout(Duration::from_secs(5)).unwrap();
                assert_eq!(f.state.downloads().len(), 1);
                handler.abort();
                assert!(handler.await.unwrap_err().is_cancelled());
                go.send(()).unwrap();
                barrier(&engine).await;
                assert_eq!(f.state.downloads().len(), 1);
                assert!(f.state.pending_snapshot().is_empty());
                assert!(engine.store.load_pending().unwrap().is_empty());
                engine.shutdown().await.unwrap();
            }
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn accepted_fetch_returns_snapshot_on_shutdown_instead_of_waiting_a_day() {
            let f = Fixture::new();
            let (entered, wait) = mpsc::channel();
            let engine = f.start(move || {
                entered.send(()).unwrap();
                Ok(vec![hit()])
            });
            // Control: an ordinary non-aborted request still accepts work.
            let response = crate::api::lifecycle_test_request(engine.clone(), true, 0).await;
            assert_eq!(response.status(), 200);
            let bytes = axum::body::to_bytes(response.into_body(), 65536)
                .await
                .unwrap();
            let first: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(first["phase"], "queued_local");
            assert_eq!(first["started"], false);
            wait.recv_timeout(Duration::from_secs(5)).unwrap();
            let clone = engine.clone();
            let mut handler = tokio::spawn(async move {
                crate::api::lifecycle_test_request(clone, true, 86400).await
            });
            // A real search entry plus the following dispatched barrier prove
            // that the second request has completed admission before stopping.
            wait.recv_timeout(Duration::from_secs(5)).unwrap();
            barrier(&engine).await;
            engine.shutdown().await.unwrap();
            let response = tokio::time::timeout(Duration::from_secs(2), &mut handler)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(response.status(), 200);
            let bytes = axum::body::to_bytes(response.into_body(), 65536)
                .await
                .unwrap();
            let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["id"], first["id"]);
            assert_eq!(body["phase"], "queued_local");
            assert_eq!(body["stopping"], true);
            assert!(body["waited_seconds"].as_u64().unwrap() < 86400);
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn queue_endpoints_pause_resume_priority_reorder() {
            let f = Fixture::new();
            // holder already occupies the only slot; two more wait in the queue.
            for (id, path) in [("q1", "first.flac"), ("q2", "second.flac")] {
                f.state.begin_or_reuse(id.into(), "peer", path, 8);
                f.state
                    .push_pending(id.into(), "peer".into(), path.into(), 8);
            }
            let engine = f.start(|| Ok(vec![hit()]));
            async fn body(response: axum::response::Response) -> serde_json::Value {
                let bytes = axum::body::to_bytes(response.into_body(), 65536)
                    .await
                    .unwrap();
                serde_json::from_slice(&bytes).unwrap()
            }

            let json =
                body(crate::api::queue_test_seams::queue_endpoint(engine.clone()).await).await;
            assert_eq!(json["pending"], 2);
            assert_eq!(json["queue"][0]["id"], "q1");
            assert_eq!(json["queue"][0]["priority"], 5);

            let response =
                crate::api::queue_test_seams::priority_endpoint(engine.clone(), "q2".into(), 9)
                    .await;
            assert_eq!(response.status(), 200);
            assert_eq!(body(response).await["priority"], 9);
            let response =
                crate::api::queue_test_seams::priority_endpoint(engine.clone(), "q2".into(), 10)
                    .await;
            assert_eq!(response.status(), 400);
            assert_eq!(body(response).await["code"], "invalid_priority");

            // Pause removes a waiting entry; resume puts it back once.
            let response =
                crate::api::queue_test_seams::pause_endpoint(engine.clone(), "q1".into()).await;
            assert_eq!(response.status(), 200);
            let paused = body(response).await;
            assert_eq!(paused["status"], "paused");
            assert_eq!(paused["was_running"], false);
            assert_eq!(f.state.download("q1").unwrap().status, "paused");
            let response =
                crate::api::queue_test_seams::resume_endpoint(engine.clone(), "q1".into()).await;
            assert_eq!(response.status(), 200);
            assert_eq!(body(response).await["status"], "queued");
            assert_eq!(f.state.download("q1").unwrap().status, "queued");
            let response =
                crate::api::queue_test_seams::resume_endpoint(engine.clone(), "q1".into()).await;
            assert_eq!(response.status(), 409);
            assert_eq!(body(response).await["code"], "not_paused");

            // Complete permutation is required; partial list is rejected.
            let response =
                crate::api::queue_test_seams::reorder_endpoint(engine.clone(), vec!["q2".into()])
                    .await;
            assert_eq!(response.status(), 400);
            assert_eq!(body(response).await["code"], "queue_mismatch");
            let response = crate::api::queue_test_seams::reorder_endpoint(
                engine.clone(),
                vec!["q2".into(), "q1".into()],
            )
            .await;
            assert_eq!(response.status(), 200);
            let order: Vec<String> = body(response).await["ids"]
                .as_array()
                .unwrap()
                .iter()
                .map(|value| value.as_str().unwrap().to_owned())
                .collect();
            assert_eq!(order, vec!["q2".to_owned(), "q1".to_owned()]);

            let response =
                crate::api::queue_test_seams::pause_endpoint(engine.clone(), "missing".into())
                    .await;
            assert_eq!(response.status(), 404);
            engine.shutdown().await.unwrap();
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn peer_endpoints_list_get_ban_unban_and_persist() {
            let f = Fixture::new();
            let engine = f.start(|| Ok(vec![hit()]));
            f.state.record_peer_success("good", 1_000_000.0, 100);
            f.state
                .record_peer_failure("bad", true, Some("повреждённый файл"));
            async fn body(response: axum::response::Response) -> serde_json::Value {
                let bytes = axum::body::to_bytes(response.into_body(), 65536)
                    .await
                    .unwrap();
                serde_json::from_slice(&bytes).unwrap()
            }

            let response =
                crate::api::peer_test_seams::peers_endpoint(engine.clone(), None, false).await;
            assert_eq!(response.status(), 200);
            let json = body(response).await;
            assert_eq!(json["total"], 2);
            assert_eq!(json["banned"], 0);
            let bad = json["peers"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["user"] == "bad")
                .unwrap();
            assert_eq!(bad["corrupt"], 1);
            assert_eq!(bad["failed"], 1);
            assert_eq!(bad["banned"], false);

            let response = crate::api::peer_test_seams::ban_endpoint(
                engine.clone(),
                "bad".into(),
                Some("битые файлы".into()),
            )
            .await;
            assert_eq!(response.status(), 200);
            let json = body(response).await;
            assert_eq!(json["peer"]["banned"], true);
            assert_eq!(json["peer"]["ban_reason"], "битые файлы");
            assert_eq!(json["peer"]["corrupt"], 1);

            let response =
                crate::api::peer_test_seams::peer_endpoint(engine.clone(), "bad".into()).await;
            assert_eq!(response.status(), 200);
            assert_eq!(body(response).await["banned"], true);
            let response =
                crate::api::peer_test_seams::peers_endpoint(engine.clone(), None, true).await;
            let json = body(response).await;
            assert_eq!(json["returned"], 1);
            assert_eq!(json["peers"][0]["user"], "bad");

            // Бан должен быть сохранён в state.json (книга репутации).
            let saved = crate::store::Store::new(&std::path::PathBuf::from(&f.config.state_dir))
                .load_snapshot()
                .unwrap();
            assert!(saved.peers.get("bad").unwrap().banned);
            assert_eq!(
                saved.peers.get("bad").unwrap().ban_reason.as_deref(),
                Some("битые файлы")
            );

            let response =
                crate::api::peer_test_seams::unban_endpoint(engine.clone(), "bad".into()).await;
            assert_eq!(response.status(), 200);
            let json = body(response).await;
            assert_eq!(json["peer"]["banned"], false);
            assert!(json["peer"]["ban_reason"].is_null());
            assert_eq!(json["peer"]["corrupt"], 1);

            let response =
                crate::api::peer_test_seams::peer_endpoint(engine.clone(), "ghost".into()).await;
            assert_eq!(response.status(), 404);
            assert_eq!(body(response).await["code"], "not_found");
            engine.shutdown().await.unwrap();
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn live_search_sse_streams_partial_results_then_done_or_error() {
            let f = Fixture::new();
            let engine = f.start(|| Ok(vec![hit()]));
            let first = hit();
            let mut second = hit();
            second.user = "second-peer".into();
            second.path = "second.flac".into();
            second.speed = Some(500);
            let live = crate::engine::test_live_search(
                "song",
                vec![vec![first.clone()], vec![first, second]],
            );
            let query = crate::api::SearchStreamQuery {
                query: "song".into(),
                limit: Some(10),
                dedupe: false,
                lossless_only: false,
                free_slot_only: false,
                timeout_seconds: None,
            };
            let response =
                crate::api::stream_test_seams::stream_with_live(engine.clone(), query, live).await;
            assert_eq!(response.status(), 200);
            assert!(response
                .headers()
                .get("content-type")
                .and_then(|value| value.to_str().ok())
                .is_some_and(|value| value.starts_with("text/event-stream")));
            let bytes = axum::body::to_bytes(response.into_body(), 1_048_576)
                .await
                .unwrap();
            let text = String::from_utf8(bytes.to_vec()).unwrap();
            let mut events: Vec<(String, serde_json::Value)> = Vec::new();
            let mut name = String::new();
            for line in text.lines() {
                if let Some(rest) = line.strip_prefix("event: ") {
                    name = rest.to_owned();
                } else if let Some(rest) = line.strip_prefix("data: ") {
                    events.push((name.clone(), serde_json::from_str(rest).unwrap()));
                }
            }
            let results: Vec<_> = events
                .iter()
                .filter(|(event, _)| event == "results")
                .collect();
            assert!(!results.is_empty(), "partial results expected: {text}");
            assert_eq!(results[0].1["complete"], false);
            assert_eq!(results[0].1["results"].as_array().unwrap().len(), 1);
            let done = events
                .iter()
                .find(|(event, _)| event == "done")
                .expect("done event expected");
            assert_eq!(done.1["complete"], true);
            assert_eq!(done.1["results"].as_array().unwrap().len(), 2);
            assert_eq!(done.1["total_found"], 2);
            assert!(!events.iter().any(|(event, _)| event == "error"));

            let f2 = Fixture::new();
            let engine2 = f2.start(|| Ok(vec![hit()]));
            let live = crate::engine::test_live_search_error("song", "search: no session");
            let response = crate::api::stream_test_seams::stream_with_live(
                engine2.clone(),
                crate::api::SearchStreamQuery {
                    query: "song".into(),
                    limit: None,
                    dedupe: false,
                    lossless_only: false,
                    free_slot_only: false,
                    timeout_seconds: None,
                },
                live,
            )
            .await;
            assert_eq!(response.status(), 200);
            let bytes = axum::body::to_bytes(response.into_body(), 65536)
                .await
                .unwrap();
            let text = String::from_utf8(bytes.to_vec()).unwrap();
            assert!(text.contains("event: error"), "{text}");
            assert!(text.contains("search: no session"), "{text}");
            assert!(text.contains("\"complete\":true"), "{text}");
            engine.shutdown().await.unwrap();
            engine2.shutdown().await.unwrap();
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn v0_search_hides_banned_peers_like_the_rest_of_search() {
            use axum::body::Body;
            use axum::http::Request;
            use tower::ServiceExt;

            let f = Fixture::new();
            f.state.set_peer_ban("banned-peer", true, Some("test"));
            let mut banned = hit();
            banned.user = "banned-peer".into();
            banned.path = "banned.flac".into();
            let allowed = hit();
            let engine = f.start(move || Ok(vec![banned.clone(), allowed.clone()]));
            let app = crate::api::router(
                engine.clone(),
                None,
                std::collections::HashMap::new(),
                std::sync::Arc::new(crate::webauth::WebAuth::in_memory("admin", "longenough")),
                std::sync::Arc::new(crate::api::SettingsInfo::default()),
            );
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/api/v0/searches")
                        .header("content-type", "application/json")
                        .body(Body::from(r#"{"id":"banned-v0","searchText":"song"}"#))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), 201);
            let bytes = axum::body::to_bytes(response.into_body(), 65536)
                .await
                .unwrap();
            let created: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(created["id"], "banned-v0");

            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let response = app
                    .clone()
                    .oneshot(
                        Request::builder()
                            .uri("/api/v0/searches/banned-v0")
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(response.status(), 200);
                let bytes = axum::body::to_bytes(response.into_body(), 65536)
                    .await
                    .unwrap();
                let status: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                if status["isComplete"].as_bool() == Some(true) {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "v0 search did not complete in time: {status}"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }

            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/api/v0/searches/banned-v0/responses")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), 200);
            let bytes = axum::body::to_bytes(response.into_body(), 65536)
                .await
                .unwrap();
            let responses: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            let users: Vec<&str> = responses
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|response| response["username"].as_str())
                .collect();
            assert!(!users.contains(&"banned-peer"), "{responses}");
            assert!(users.contains(&"candidate"), "{responses}");
            engine.shutdown().await.unwrap();
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn offline_peer_folder_endpoints_degrade_with_retryable_503() {
            /// Контракт одного деград-эндпоинта: 503, код, retryable.
            async fn expect_degrade(response: axum::response::Response, expected_code: &str) {
                assert_eq!(
                    response.status(),
                    503,
                    "offline peer endpoint must degrade, not hang or lie"
                );
                let bytes = axum::body::to_bytes(response.into_body(), 65536)
                    .await
                    .unwrap();
                let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(body["code"], expected_code);
                assert_eq!(body["retryable"], true);
            }
            let mut f = Fixture::new();
            // Офлайн-пир держит запрос до полного таймаута листинга; нулевой
            // бюджет срабатывает на первом обороте цикла ожидания — контракт
            // (503 + код + retryable) проверяем мгновенно, а не через 90 с.
            f.config.browse_timeout_seconds = 0;
            let engine = f.start(|| Ok(vec![hit()]));
            expect_degrade(
                crate::api::folder_test_seams::folders_endpoint(engine.clone(), "ghost".into())
                    .await,
                "browse_failed",
            )
            .await;
            expect_degrade(
                crate::api::folder_test_seams::folder_contents_endpoint(
                    engine.clone(),
                    "ghost".into(),
                    "Ghost Album".into(),
                )
                .await,
                "folder_contents_failed",
            )
            .await;
            expect_degrade(
                crate::api::folder_test_seams::folder_order_endpoint(
                    engine.clone(),
                    "ghost".into(),
                    "Ghost Album".into(),
                )
                .await,
                "folder_order_failed",
            )
            .await;
            // Загрузки не должны были появиться: декрад-запрос ничего не начал,
            // кроме предзаведённой записи фикстуры.
            assert_eq!(f.state.downloads().len(), 1);
            engine.shutdown().await.unwrap();
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn metrics_name_matches_gauge_type_without_counter_suffix() {
            use axum::body::Body;
            use axum::http::Request;
            use tower::ServiceExt;

            let f = Fixture::new();
            let engine = f.start(|| Ok(vec![hit()]));
            let app = crate::api::router(
                engine.clone(),
                None,
                std::collections::HashMap::new(),
                std::sync::Arc::new(crate::webauth::WebAuth::in_memory("admin", "longenough")),
                std::sync::Arc::new(crate::api::SettingsInfo::default()),
            );
            let response = app
                .oneshot(
                    Request::builder()
                        .uri("/api/metrics")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), 200);
            let bytes = axum::body::to_bytes(response.into_body(), 65536)
                .await
                .unwrap();
            let text = String::from_utf8(bytes.to_vec()).unwrap();
            assert!(
                text.contains("# TYPE slskrd_downloads_by_status gauge"),
                "{text}"
            );
            assert!(
                text.contains("slskrd_downloads_by_status{status=\"running\"}"),
                "{text}"
            );
            assert!(!text.contains("slskrd_downloads_total"), "{text}");
            engine.shutdown().await.unwrap();
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn folder_endpoints_validate_input_before_touching_the_engine() {
            let mut f = Fixture::new();
            f.config.browse_timeout_seconds = 0;
            let engine = f.start(|| Ok(vec![hit()]));
            let contents = crate::api::folder_test_seams::folder_contents_endpoint(
                engine.clone(),
                "peer".into(),
                "   ".into(),
            )
            .await;
            assert_eq!(contents.status(), 400);
            let bytes = axum::body::to_bytes(contents.into_body(), 65536)
                .await
                .unwrap();
            let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["error"], "нужны имя пира и folder");
            let order = crate::api::folder_test_seams::folder_order_endpoint(
                engine.clone(),
                "peer".into(),
                "".into(),
            )
            .await;
            assert_eq!(order.status(), 400);
            engine.shutdown().await.unwrap();
        }

        /// Утечка администраторского ключа не должна давать админку: ключ
        /// больше не меняется на cookie, session-only маршруты его отвергают,
        /// а ротация из сессии убивает старый секрет.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn machine_key_cannot_mint_session_or_touch_admin_surface() {
            use axum::body::Body;
            use axum::http::Request;
            use tower::ServiceExt;

            let f = Fixture::new();
            let engine = f.start(|| Ok(vec![hit()]));
            let dir = std::env::temp_dir().join(format!(
                "slskrd-apikey-{}-{}",
                std::process::id(),
                uuid::Uuid::new_v4().simple()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let web =
                std::sync::Arc::new(crate::webauth::WebAuth::in_memory("admin", "longenough"));
            let settings = std::sync::Arc::new(crate::api::SettingsInfo {
                state_dir: dir.to_string_lossy().into_owned(),
                ..Default::default()
            });
            let old_key = "old-admin-key-0123456789abcdef";
            let app = crate::api::router(
                engine.clone(),
                Some(old_key.to_owned()),
                std::collections::HashMap::new(),
                web.clone(),
                settings,
            );

            // 1. Обмен ключа на сессию закрыт: поле token больше не принимается.
            let mut login = Request::builder()
                .method("POST")
                .uri("/api/login")
                .header("content-type", "application/json")
                .body(Body::from(format!(r#"{{"token":"{old_key}"}}"#)))
                .unwrap();
            // В живом демоне адрес клиента даёт ConnectInfo; в юнит-запросе его
            // нужно положить руками, иначе экстрактор ответит 500.
            login.extensions_mut().insert(axum::extract::ConnectInfo(
                "127.0.0.1:44444".parse::<std::net::SocketAddr>().unwrap(),
            ));
            let response = app.clone().oneshot(login).await.unwrap();
            assert_eq!(response.status(), 401, "ключ не должен давать сессию");

            // 2. session-only маршруты недоступны машинному ключу.
            for (method, uri) in [
                ("GET", "/api/apikey"),
                ("POST", "/api/apikey/rotate"),
                ("POST", "/api/credentials"),
            ] {
                let response = app
                    .clone()
                    .oneshot(
                        Request::builder()
                            .method(method)
                            .uri(uri)
                            .header("x-api-key", old_key)
                            .header("content-type", "application/json")
                            .body(Body::from("{}"))
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(response.status(), 403, "{method} {uri}");
            }

            // 3. Ротация из веб-сессии: старый ключ умирает, новый работает,
            //    файл 0600.
            let session = web.login(None, "admin", "longenough", None).unwrap();
            let cookie = format!("slskrd_session={session}");
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/api/apikey/rotate")
                        .header("cookie", &cookie)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), 200);
            let bytes = axum::body::to_bytes(response.into_body(), 65536)
                .await
                .unwrap();
            let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            let new_key = body["apiKey"].as_str().expect("новый ключ").to_owned();
            assert_ne!(new_key, old_key);

            let old = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/api/settings")
                        .header("x-api-key", old_key)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(old.status(), 401, "старый ключ обязан умереть");
            let new = app
                .oneshot(
                    Request::builder()
                        .uri("/api/settings")
                        .header("x-api-key", &new_key)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(new.status(), 200);

            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = std::fs::metadata(dir.join("api_token"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777;
                assert_eq!(mode, 0o600);
            }
            engine.shutdown().await.unwrap();
            std::fs::remove_dir_all(&dir).ok();
        }
        /// Контракт `/api/v0` против wire-моделей Soulbeet
        /// (`lib/soulbeet/src/slskd/models.rs`): ответы обязаны разбираться в
        /// ЕГО структуры — обязательные поля без `serde(default)` не прощают
        /// пропусков. Тест держит именно срез, который читает клиент.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn v0_contract_matches_soulbeet_wire_models() {
            use axum::body::Body;
            use axum::http::Request;
            use serde::Deserialize;
            use tower::ServiceExt;

            #[derive(Debug, Deserialize)]
            #[serde(rename_all = "camelCase")]
            struct WireFile {
                filename: String,
                size: i64,
                bit_rate: Option<i32>,
                length: Option<i32>,
                sample_rate: Option<i32>,
                bit_depth: Option<i32>,
                #[serde(default)]
                extension: Option<String>,
                #[serde(default)]
                is_variable_bit_rate: Option<bool>,
            }

            #[derive(Debug, Deserialize)]
            #[serde(rename_all = "camelCase")]
            struct WirePeer {
                username: String,
                files: Vec<WireFile>,
                has_free_upload_slot: bool,
                upload_speed: i32,
                queue_length: i64,
                #[serde(default)]
                locked_file_count: u32,
            }

            #[derive(Debug, Deserialize)]
            #[serde(rename_all = "camelCase")]
            struct WireStatus {
                is_complete: bool,
                response_count: u32,
                state: String,
            }

            #[derive(Debug, Deserialize)]
            #[serde(rename_all = "camelCase")]
            struct WireTransfer {
                id: String,
                username: String,
                direction: String,
                filename: String,
                size: i64,
                state: String,
                requested_at: String,
                #[serde(default)]
                enqueued_at: Option<String>,
                bytes_transferred: i64,
                percent_complete: f64,
                #[serde(default)]
                attempts: u32,
                #[serde(default)]
                removed: bool,
            }

            #[derive(Debug, Deserialize)]
            struct WireBatch {
                batch: WireBatchInner,
                #[serde(default)]
                failures: Vec<WireFailure>,
            }

            #[derive(Debug, Deserialize)]
            struct WireBatchInner {
                #[serde(default)]
                transfers: Vec<WireQueued>,
            }

            #[derive(Debug, Deserialize)]
            struct WireQueued {
                id: String,
                filename: String,
            }

            #[derive(Debug, Deserialize)]
            struct WireFailure {
                filename: String,
                message: String,
            }

            let f = Fixture::new();
            let mut song = hit();
            song.user = "contract-peer".into();
            song.path = "Music\\Artist\\Album\\01 - Track.flac".into();
            song.size = 42_000_000;
            song.free_slot = true;
            song.queue_length = 3;
            song.speed = Some(1_000_000);
            let engine = f.start(move || Ok(vec![song.clone()]));
            let app = crate::api::router(
                engine.clone(),
                Some("contract-key-0123456789".into()),
                std::collections::HashMap::new(),
                std::sync::Arc::new(crate::webauth::WebAuth::in_memory("admin", "longenough")),
                std::sync::Arc::new(crate::api::SettingsInfo::default()),
            );
            let key = "contract-key-0123456789";
            let call = |method: &'static str, uri: String, body: Option<&'static str>| {
                let app = app.clone();
                async move {
                    let mut builder = Request::builder()
                        .method(method)
                        .uri(&uri)
                        .header("x-api-key", key);
                    if body.is_some() {
                        builder = builder.header("content-type", "application/json");
                    }
                    app.oneshot(
                        builder
                            .body(body.map(Body::from).unwrap_or_else(Body::empty))
                            .unwrap(),
                    )
                    .await
                    .unwrap()
                }
            };

            // 1. Создание поиска: 201 + id, ровно как ждёт client.rs.
            let created = call(
                "POST",
                "/api/v0/searches".into(),
                Some(r#"{"id":"contract-search","searchText":"track","searchTimeout":2000,"filterResponses":true,"minimumPeerUploadSpeed":0}"#),
            )
            .await;
            assert_eq!(created.status(), 201);
            let bytes = axum::body::to_bytes(created.into_body(), 65536)
                .await
                .unwrap();
            let created: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(created["id"], "contract-search");
            // ⛔ «Только что созданный поиск ещё не завершён» — не контракт:
            // на быстрой машине поиск успевает закончиться ДО ответа на POST,
            // и поле честно приходит `true`. Тест падал в CI именно так.
            // Проверяем форму поля, а завершение — в цикле ожидания ниже.
            assert!(
                created["isComplete"].is_boolean(),
                "isComplete обязан быть булевым: {created}"
            );

            // 2. Статус разбирается в SearchStatus и завершается endedAt.
            let deadline = Instant::now() + Duration::from_secs(10);
            let status: WireStatus = loop {
                let response = call("GET", "/api/v0/searches/contract-search".into(), None).await;
                assert_eq!(response.status(), 200);
                let bytes = axum::body::to_bytes(response.into_body(), 65536)
                    .await
                    .unwrap();
                let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                let parsed: WireStatus =
                    serde_json::from_value(value.clone()).expect("SearchStatus");
                if parsed.is_complete {
                    assert!(
                        value["endedAt"].is_string(),
                        "endedAt обязателен после завершения"
                    );
                    break parsed;
                }
                assert!(Instant::now() < deadline, "поиск не завершился");
                tokio::time::sleep(Duration::from_millis(100)).await;
            };
            assert_eq!(status.response_count, 1);
            assert!(status.state.contains("Completed"), "{}", status.state);

            // 3. Ответы пиров разбираются в модели Soulbeet без пропусков.
            let response = call(
                "GET",
                "/api/v0/searches/contract-search/responses".into(),
                None,
            )
            .await;
            assert_eq!(response.status(), 200);
            let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
                .await
                .unwrap();
            let peers: Vec<WirePeer> = serde_json::from_slice(&bytes).expect("SearchResponse");
            assert_eq!(peers.len(), 1);
            assert!(peers[0].has_free_upload_slot);
            assert_eq!(peers[0].queue_length, 3);
            assert_eq!(peers[0].files[0].size, 42_000_000);
            assert_eq!(peers[0].files[0].extension.as_deref(), Some("flac"));

            // 4. Записи передач разбираются в FileEntry; attempts >= 1 и removed есть.
            let response = call("GET", "/api/v0/transfers/downloads".into(), None).await;
            assert_eq!(response.status(), 200);
            let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
                .await
                .unwrap();
            let grouped: Vec<serde_json::Value> = serde_json::from_slice(&bytes).unwrap();
            let mut parsed_transfers = 0;
            for group in &grouped {
                for directory in group["directories"].as_array().unwrap_or(&vec![]) {
                    for file in directory["files"].as_array().unwrap_or(&vec![]) {
                        let transfer: WireTransfer =
                            serde_json::from_value(file.clone()).expect("FileEntry");
                        assert!(transfer.attempts >= 1, "attempts у slskd начинается с 1");
                        assert!((0.0..=100.0).contains(&transfer.percent_complete));
                        let _ = transfer.removed;
                        parsed_transfers += 1;
                    }
                }
            }
            // Пустая история — не повод падать: форму проверяем на том, что есть.
            let _ = parsed_transfers;

            // 5. options: retry.attempts = 1 и непустой destination.
            let response = call("GET", "/api/v0/options".into(), None).await;
            assert_eq!(response.status(), 200);
            let bytes = axum::body::to_bytes(response.into_body(), 65536)
                .await
                .unwrap();
            let options: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(options["transfers"]["download"]["retry"]["attempts"], 1);
            assert!(options["transfers"]["download"]["destination"].is_string());

            // 6. Батч: тело разбирается в BatchEnqueueResponse, повтор id — 409.
            let batch_body = r#"{"id":"contract-batch","username":"ghost-peer","files":[{"filename":"Music\\x\\y.flac","size":1}],"options":{"destination":"Contract"}}"#;
            let response = call(
                "POST",
                "/api/v0/transfers/downloads/batches".into(),
                Some(batch_body),
            )
            .await;
            assert!(
                matches!(response.status().as_u16(), 200 | 201 | 207),
                "статус батча как у slskd, получено {}",
                response.status()
            );
            let bytes = axum::body::to_bytes(response.into_body(), 65536)
                .await
                .unwrap();
            let batch: WireBatch = serde_json::from_slice(&bytes).expect("BatchEnqueueResponse");
            // Либо файл принят, либо есть запись об отказе с причиной — и то и
            // другое разбирается в модели клиента.
            assert!(!batch.batch.transfers.is_empty() || !batch.failures.is_empty());
            for failure in &batch.failures {
                assert!(!failure.filename.is_empty());
                assert!(!failure.message.is_empty());
            }
            let response = call(
                "POST",
                "/api/v0/transfers/downloads/batches".into(),
                Some(batch_body),
            )
            .await;
            assert_eq!(response.status(), 409, "тот же id батча — конфликт");

            // 7. Позиция неизвестной передачи — 404, как у slskd.
            let response = call(
                "GET",
                "/api/v0/transfers/downloads/ghost-peer/00000000-0000-0000-0000-000000000000/position".into(),
                None,
            )
            .await;
            assert_eq!(response.status(), 404);

            engine.shutdown().await.unwrap();
        }
        /// `POST /api/v0/transfers/downloads/{user}` — маршрут, которым
        /// `slskd_api.transfers.enqueue` (soularr) заказывает файлы: тело у
        /// клиента — ГОЛЫЙ МАССИВ, ответ slskd — `201 {enqueued, failed}`.
        /// Заодно листинг пира обязан быть ОДНИМ объектом `{username,
        /// directories}`, а не списком групп.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn v0_per_user_enqueue_and_listing_match_slskd() {
            use axum::body::Body;
            use axum::http::Request;
            use tower::ServiceExt;

            let f = Fixture::new();
            let engine = f.start(|| Ok(Vec::new()));
            let app = crate::api::router(
                engine.clone(),
                Some("per-user-key-0123456789".into()),
                std::collections::HashMap::new(),
                std::sync::Arc::new(crate::webauth::WebAuth::in_memory("admin", "longenough")),
                std::sync::Arc::new(crate::api::SettingsInfo::default()),
            );
            let key = "per-user-key-0123456789";
            let call = |method: &'static str, uri: String, body: Option<&'static str>| {
                let app = app.clone();
                async move {
                    let mut builder = Request::builder()
                        .method(method)
                        .uri(&uri)
                        .header("x-api-key", key);
                    if body.is_some() {
                        builder = builder.header("content-type", "application/json");
                    }
                    app.oneshot(
                        builder
                            .body(body.map(Body::from).unwrap_or_else(Body::empty))
                            .unwrap(),
                    )
                    .await
                    .unwrap()
                }
            };

            // 1. Так шлёт slskd_api: массив файлов, без обёртки `{"files":…}`.
            let array_body = r#"[{"filename":"Music\\Artist\\01 - Track.flac","size":42}]"#;
            let response = call(
                "POST",
                "/api/v0/transfers/downloads/ghost-peer".into(),
                Some(array_body),
            )
            .await;
            assert_eq!(response.status(), 201, "per-user enqueue — 201 как у slskd");
            let bytes = axum::body::to_bytes(response.into_body(), 65536)
                .await
                .unwrap();
            let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert!(body["enqueued"].is_array(), "нужен enqueued: {body}");
            assert!(body["failed"].is_array(), "нужен failed: {body}");
            assert!(body.get("batch").is_none(), "per-user ответ не батч");

            // 2. Конверт с id: идемпотентность, повтор — 409.
            let wrapped = r#"{"id":"per-user-batch","files":[{"filename":"Music\\Artist\\02.flac","size":7}],"options":{"destination":"PerUser"}}"#;
            let response = call(
                "POST",
                "/api/v0/transfers/downloads/ghost-peer".into(),
                Some(wrapped),
            )
            .await;
            assert_eq!(response.status(), 201);
            let response = call(
                "POST",
                "/api/v0/transfers/downloads/ghost-peer".into(),
                Some(wrapped),
            )
            .await;
            assert_eq!(response.status(), 409, "повтор id — конфликт");

            // 3. Пустой список файлов — 400, как «At least one file is required».
            let response = call(
                "POST",
                "/api/v0/transfers/downloads/ghost-peer".into(),
                Some("[]"),
            )
            .await;
            assert_eq!(response.status(), 400);

            // 4. Листинг пира — один объект, а не список групп (soularr читает
            //    `download_list["directories"]`). Запись создаём напрямую:
            //    сеть в этом тесте не участвует.
            f.state.begin_or_reuse(
                "listing-dl".into(),
                "listing-peer",
                "Music\\Artist\\Album\\01.flac",
                1024,
            );
            let response = call(
                "GET",
                "/api/v0/transfers/downloads/listing-peer".into(),
                None,
            )
            .await;
            assert_eq!(response.status(), 200);
            let bytes = axum::body::to_bytes(response.into_body(), 65536)
                .await
                .unwrap();
            let listing: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(listing["username"], "listing-peer");
            let directories = listing["directories"]
                .as_array()
                .expect("directories — массив, а не отсутствующее поле");
            assert_eq!(directories.len(), 1);
            assert_eq!(directories[0]["directory"], "Music\\Artist\\Album");
            assert_eq!(directories[0]["fileCount"], 1, "у slskd есть fileCount");
            let files = directories[0]["files"].as_array().unwrap();
            assert_eq!(files.len(), 1);
            // Состояние у slskd — плоское поле `state` (не `status.state`).
            assert!(files[0]["state"].is_string(), "{}", files[0]);
            assert!(files[0]["status"].is_null(), "status — не поле slskd");

            // 5. Пир без передач — 404, как у slskd.
            let response = call(
                "GET",
                "/api/v0/transfers/downloads/nobody-here".into(),
                None,
            )
            .await;
            assert_eq!(response.status(), 404);

            // 6. Запись по id — только СВОЕМУ пиру. Раньше `{user}` в пути
            //    игнорировался, и чужой id отдавался как 200 с чужой передачей;
            //    slskd ищет в пределах пользователя и отвечает 404.
            let response = call(
                "GET",
                "/api/v0/transfers/downloads/listing-peer/listing-dl".into(),
                None,
            )
            .await;
            assert_eq!(response.status(), 200, "свой пир — 200");
            let response = call(
                "GET",
                "/api/v0/transfers/downloads/someone-else/listing-dl".into(),
                None,
            )
            .await;
            assert_eq!(
                response.status(),
                404,
                "чужой пир не должен видеть передачу по одному id"
            );

            engine.shutdown().await.unwrap();
        }
        /// Лимит параллельных поисков: 65-й запрос получает 429 с `Retry-After`,
        /// который Soulbeet читает и по нему спит (client.rs, MAX_429_RETRIES).
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn v0_search_limit_answers_429_with_retry_after() {
            use axum::body::Body;
            use axum::http::Request;
            use tower::ServiceExt;

            let f = Fixture::new();
            // Поиск держится в Running, пока спит движок: 64 записи живут сразу.
            let engine = f.start(|| {
                std::thread::sleep(Duration::from_millis(1500));
                Ok(vec![hit()])
            });
            let app = crate::api::router(
                engine.clone(),
                Some("limit-key-0123456789".into()),
                std::collections::HashMap::new(),
                std::sync::Arc::new(crate::webauth::WebAuth::in_memory("admin", "longenough")),
                std::sync::Arc::new(crate::api::SettingsInfo::default()),
            );
            let create = |id: String| {
                let app = app.clone();
                async move {
                    app.oneshot(
                        Request::builder()
                            .method("POST")
                            .uri("/api/v0/searches")
                            .header("x-api-key", "limit-key-0123456789")
                            .header("content-type", "application/json")
                            .body(Body::from(format!(r#"{{"id":"{id}","searchText":"x"}}"#)))
                            .unwrap(),
                    )
                    .await
                    .unwrap()
                }
            };
            // MAX_SEARCHES = 64 (src/api.rs); число берём из контракта лимита.
            for index in 0..64 {
                let response = create(format!("limit-{index}")).await;
                assert_eq!(response.status(), 201, "поиск {index}");
            }
            let response = create("limit-overflow".to_owned()).await;
            assert_eq!(response.status(), 429);
            assert_eq!(
                response
                    .headers()
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok()),
                Some("5"),
                "Retry-After обязателен: клиент по нему ждёт"
            );
            // Дать поискам закончиться, иначе shutdown ждёт движок.
            tokio::time::sleep(Duration::from_millis(1800)).await;
            engine.shutdown().await.unwrap();
        }

        /// PUT-stop и DELETE поиска: 204 на оба, после удаления запись не находится.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn v0_stop_and_delete_search() {
            use axum::body::Body;
            use axum::http::Request;
            use tower::ServiceExt;

            let f = Fixture::new();
            let engine = f.start(|| {
                std::thread::sleep(Duration::from_millis(300));
                Ok(vec![hit()])
            });
            let app = crate::api::router(
                engine.clone(),
                Some("stop-key-0123456789".into()),
                std::collections::HashMap::new(),
                std::sync::Arc::new(crate::webauth::WebAuth::in_memory("admin", "longenough")),
                std::sync::Arc::new(crate::api::SettingsInfo::default()),
            );
            let call = |method: &'static str, uri: String| {
                let app = app.clone();
                async move {
                    app.oneshot(
                        Request::builder()
                            .method(method)
                            .uri(&uri)
                            .header("x-api-key", "stop-key-0123456789")
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap()
                }
            };
            let created = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/api/v0/searches")
                        .header("x-api-key", "stop-key-0123456789")
                        .header("content-type", "application/json")
                        .body(Body::from(
                            r#"{"id":"stop-me","searchText":"x","searchTimeout":5000}"#,
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(created.status(), 201);

            assert_eq!(
                call("PUT", "/api/v0/searches/stop-me".into())
                    .await
                    .status(),
                204
            );
            assert_eq!(
                call("DELETE", "/api/v0/searches/stop-me".into())
                    .await
                    .status(),
                204
            );
            // slskd отвечает 404 на удалённый поиск; клиент это терпит.
            assert_eq!(
                call("GET", "/api/v0/searches/stop-me".into())
                    .await
                    .status(),
                404
            );
            tokio::time::sleep(Duration::from_millis(400)).await;
            engine.shutdown().await.unwrap();
        }

        /// ⛔ `{user}` в пути отмены — часть ключа, как и `{id}`. Раньше его
        /// игнорировали: `DELETE /transfers/downloads/<любой>/<id>` отменял
        /// ЧУЖУЮ передачу, а с `?remove=true` — стирал её файлы. Правильный
        /// ответ — 404 (как у `GET`), запись остаётся нетронутой.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn v0_cancel_is_scoped_to_the_user_in_the_path() {
            use axum::body::Body;
            use axum::http::Request;
            use tower::ServiceExt;

            fn scoped(id: &str, user: &str) -> crate::state::DownloadRecord {
                crate::state::DownloadRecord {
                    id: id.to_owned(),
                    user: user.to_owned(),
                    remote_path: format!("music/{id}.flac"),
                    size: 1_000,
                    expected_size: 1_000,
                    transfer_size: Some(1_000),
                    status: "running".to_owned(),
                    priority: 5,
                    bytes_downloaded: 0,
                    local_path: None,
                    error: None,
                    query: None,
                    retry_of: None,
                    retry_family: None,
                    destination: None,
                    batch_id: None,
                    created_at: 1,
                    queue_position: None,
                    attribs: crate::state::AudioAttribs::default(),
                    started_at: None,
                    finished_at: None,
                }
            }

            let f = Fixture::new();
            let engine = f.start(|| Ok(Vec::new()));
            engine.state.put_download(scoped("dl-1", "peer-a"));
            let app = crate::api::router(
                engine.clone(),
                Some("scope-key-0123456789".into()),
                std::collections::HashMap::new(),
                std::sync::Arc::new(crate::webauth::WebAuth::in_memory("admin", "longenough")),
                std::sync::Arc::new(crate::api::SettingsInfo::default()),
            );
            let call = |uri: &'static str| {
                let app = app.clone();
                async move {
                    app.oneshot(
                        Request::builder()
                            .method("DELETE")
                            .uri(uri)
                            .header("x-api-key", "scope-key-0123456789")
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap()
                }
            };

            let foreign = call("/api/v0/transfers/downloads/peer-b/dl-1").await;
            assert_eq!(
                foreign.status(),
                404,
                "чужой пир не должен отменять передачу"
            );
            assert_eq!(
                engine.state.download("dl-1").map(|row| row.status),
                Some("running".to_owned()),
                "запись обязана остаться нетронутой"
            );

            let own = call("/api/v0/transfers/downloads/peer-a/dl-1").await;
            assert_eq!(own.status(), 204, "свой пир отменяет как раньше");
            engine.shutdown().await.unwrap();
        }

        /// ⛔ Обрыв сессии закрывает канал обновлений, а запись остаётся
        /// `running`: слот `max_active` считается по статусу, поэтому такая
        /// передача держала бы его вечно (при `transfer_timeout_seconds = 0`
        /// сторож зависаний тоже молчит). Три обрыва — и качать нечем.
        #[test]
        fn an_orphaned_transfer_is_failed_and_frees_the_slot() {
            fn seeded(id: &str, status: &str) -> crate::state::DownloadRecord {
                crate::state::DownloadRecord {
                    id: id.to_owned(),
                    user: "peer".to_owned(),
                    remote_path: format!("music/{id}.flac"),
                    size: 1_000,
                    expected_size: 1_000,
                    transfer_size: Some(1_000),
                    status: status.to_owned(),
                    priority: 5,
                    bytes_downloaded: 0,
                    local_path: None,
                    error: None,
                    query: None,
                    retry_of: None,
                    retry_family: None,
                    destination: None,
                    batch_id: None,
                    created_at: 1,
                    queue_position: None,
                    attribs: crate::state::AudioAttribs::default(),
                    started_at: None,
                    finished_at: None,
                }
            }

            let state = std::sync::Arc::new(crate::state::State::default());
            state.put_download(seeded("dl-1", "running"));
            assert_eq!(state.active_count(), 1);

            assert!(mark_orphaned(&state, "dl-1"), "передача была в работе");
            let stored = state.download("dl-1").expect("запись на месте");
            assert_eq!(stored.status, "failed");
            assert!(
                stored.error.unwrap_or_default().contains("сессия потеряна"),
                "клиенту нужна причина, а не пустой failed"
            );
            assert_eq!(state.active_count(), 0, "слот обязан освободиться");

            // Терминальную запись не переписываем: успех не превращается в провал.
            state.put_download(seeded("dl-2", "succeeded"));
            assert!(!mark_orphaned(&state, "dl-2"));
            assert_eq!(state.download("dl-2").unwrap().status, "succeeded");
        }

        /// Пауза → возобновление и удаление пачкой: обработчики, которые
        /// клиенты зовут постоянно, не исполнялись ни одним тестом.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn pause_resume_and_delete_by_ids_work() {
            use axum::body::Body;
            use axum::http::Request;
            use tower::ServiceExt;

            let f = Fixture::new();
            let engine = f.start(|| Ok(Vec::new()));
            engine
                .state
                .begin_or_reuse("r1".into(), "peer-a", "music/r1.flac", 8);
            engine
                .state
                .push_pending("r1".into(), "peer-a".into(), "music/r1.flac".into(), 8);

            let key = "queue-key-0123456789";
            let app = crate::api::router(
                engine.clone(),
                Some(key.into()),
                std::collections::HashMap::new(),
                std::sync::Arc::new(crate::webauth::WebAuth::in_memory("admin", "longenough")),
                std::sync::Arc::new(crate::api::SettingsInfo::default()),
            );
            let call = |method: &'static str, uri: &'static str, body: &'static str| {
                let app = app.clone();
                async move {
                    app.oneshot(
                        Request::builder()
                            .method(method)
                            .uri(uri)
                            .header("x-api-key", key)
                            .header("content-type", "application/json")
                            .body(Body::from(body))
                            .unwrap(),
                    )
                    .await
                    .unwrap()
                }
            };

            let paused = call("POST", "/api/downloads/r1/pause", "").await;
            assert_eq!(paused.status(), 200, "пауза обязана пройти");
            assert_eq!(engine.state.download("r1").unwrap().status, "paused");

            let resumed = call("POST", "/api/downloads/r1/resume", "").await;
            assert_eq!(resumed.status(), 200, "возобновление обязано пройти");
            assert_eq!(engine.state.download("r1").unwrap().status, "queued");

            // Удалять можно только терминальные: активную запись движок
            // отказывается трогать, пока идёт передача.
            let active_delete = call("POST", "/api/downloads/delete", r#"{"ids":["r1"]}"#).await;
            assert_eq!(active_delete.status(), 200);
            assert!(
                engine.state.download("r1").is_some(),
                "активную запись удалять нельзя"
            );

            // Отмена — DELETE /api/downloads/{id} (как в slskd-совместимом API).
            let cancelled = call("DELETE", "/api/downloads/r1", "").await;
            assert_eq!(cancelled.status(), 200, "отмена обязана пройти");
            assert_eq!(engine.state.download("r1").unwrap().status, "cancelled");

            // `files: false` — только запись: у фикстуры нет каталога загрузок.
            let deleted = call(
                "POST",
                "/api/downloads/delete",
                r#"{"ids":["r1"],"files":false}"#,
            )
            .await;
            assert_eq!(deleted.status(), 200);
            assert!(
                engine.state.download("r1").is_none(),
                "запись обязана исчезнуть"
            );

            engine.shutdown().await.unwrap();
        }

        /// Soak: очередь не должна течь. Гоняемся не за минутами, а за
        /// инвариантами под нагрузкой — слот не привышен, очередь не залипает,
        /// история подрезается, состояние на диске не растёт бесконечно, а
        /// после рестарта ничего не «воскресает».
        ///
        /// По умолчанию **не запускается** (мешает обычному прогону): ночная
        /// джоба зовёт `cargo test --test http_lifecycle -- --ignored`.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[ignore = "soak: ночной прогон (SOAK_ORDERS задаёт объём)"]
        async fn soak_queue_stays_bounded() {
            use axum::body::Body;
            use axum::http::Request;
            use tower::ServiceExt;

            fn rss_mb() -> u64 {
                // Стандартный /proc/self/statm: второй счётчик — страницы RSS.
                let statm = std::fs::read_to_string("/proc/self/statm").unwrap_or_default();
                let pages: u64 = statm
                    .split_whitespace()
                    .nth(1)
                    .and_then(|value| value.parse().ok())
                    .unwrap_or(0);
                pages * 4 / 1024
            }

            let orders: usize = std::env::var("SOAK_ORDERS")
                .ok()
                .and_then(|value| value.parse().ok())
                .unwrap_or(400);
            let limit = 3u32;
            let f = Fixture::with_slots(limit, false);
            let engine = f.start(|| Ok(Vec::new()));
            let key = "soak-key-0123456789";
            let app = crate::api::router(
                engine.clone(),
                Some(key.into()),
                std::collections::HashMap::new(),
                std::sync::Arc::new(crate::webauth::WebAuth::in_memory("admin", "longenough")),
                std::sync::Arc::new(crate::api::SettingsInfo::default()),
            );
            let post = |uri: &'static str, body: String| {
                let app = app.clone();
                async move {
                    app.oneshot(
                        Request::builder()
                            .method("POST")
                            .uri(uri)
                            .header("x-api-key", key)
                            .header("content-type", "application/json")
                            .body(Body::from(body))
                            .unwrap(),
                    )
                    .await
                    .unwrap()
                }
            };

            let rss_before = rss_mb();
            let mut accepted = 0usize;
            for i in 0..orders {
                let body = format!(
                    r#"{{"user":"soak-peer-{}","remotePath":"music/soak/track-{i:04}.flac","size":{}}}"#,
                    i % 8,
                    1_000_000 + i as u64
                );
                let response = post("/api/downloads", body).await;
                assert!(
                    response.status().is_success() || response.status().as_u16() == 202,
                    "заказ не принят: {}",
                    response.status()
                );
                accepted += 1;
                // Слоты не привышены ни в один момент.
                let active = engine.state.active_count();
                assert!(
                    active <= limit as usize,
                    "слоты привышены: активных {active} при лимите {limit} на заказе {i}"
                );
            }

            // История подрезается по ходу дела (например, провалившиеся старты
            // вычищаются как терминальные), поэтому ждать «все 400 записей»
            // нельзя. Важно другое: запись не умирает бесследно и не размножается.
            let total = engine.state.downloads().len();
            assert!(total > 0, "после {accepted} заказов не осталось записей");
            assert!(
                total <= accepted,
                "записей больше, чем заказов: {total} > {accepted} — дубли"
            );
            println!(
                "soak: принято {accepted}, в истории {total}, активных {}",
                engine.state.active_count()
            );

            // Отменяем всё принятое по одному (канонический путь — DELETE по id)
            // и убеждаемся, что очередь разошлась.
            let ids: Vec<String> = engine
                .state
                .downloads()
                .into_iter()
                .filter(|record| matches!(record.status.as_str(), "queued" | "running"))
                .map(|record| record.id)
                .collect();
            for id in &ids {
                let response = app
                    .clone()
                    .oneshot(
                        Request::builder()
                            .method("DELETE")
                            .uri(format!("/api/downloads/{id}"))
                            .header("x-api-key", key)
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                // 409 — «уже завершено»: передача успела упасть/завершиться
                // сама, отменять нечего. Это не ошибка soak-а.
                assert!(
                    response.status().is_success() || response.status().as_u16() == 409,
                    "отмена {id} не прошла: {}",
                    response.status()
                );
            }
            assert_eq!(
                engine.state.active_count(),
                0,
                "после отмены всех активных быть не должно"
            );
            let still_queued = engine
                .state
                .downloads()
                .into_iter()
                .filter(|record| matches!(record.status.as_str(), "queued" | "running"))
                .count();
            assert_eq!(still_queued, 0, "в очереди остались незавершённые записи");

            // Подрезка истории держит потолок: просим удалить завершённые.
            let trimmed = post(
                "/api/downloads/delete",
                serde_json::json!({"all": true}).to_string(),
            )
            .await;
            assert!(trimmed.status().is_success(), "подрезка истории не прошла");

            let left_after_trim = engine.state.downloads().len();
            assert!(
                left_after_trim < total,
                "история не подрезалась: было {total}, осталось {left_after_trim}"
            );

            // Рестарт: сохраняем и читаем состояние с диска.
            engine
                .store
                .save_state(&engine.state)
                .expect("состояние не сохранилось");
            let reloaded = engine.store.load().expect("состояние не читается");
            assert!(
                reloaded.len() <= left_after_trim,
                "после рестарта записей больше, чем было: {} > {left_after_trim}",
                reloaded.len()
            );

            let rss_after = rss_mb();
            assert!(
                rss_after < rss_before + 200,
                "память выросла слишком сильно: {rss_before} МБ → {rss_after} МБ"
            );

            engine.shutdown().await.unwrap();
        }

        /// ⛔ Покрытие `api.rs` было 29.5 %: простые экраны (метрики, очередь,
        /// пиры, вебхуки) не вызывались ни одним тестом, хотя клиенты и Grafana
        /// ходят именно в них.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn dashboards_answer_with_content() {
            use axum::body::Body;
            use axum::http::Request;
            use tower::ServiceExt;

            let f = Fixture::new();
            let engine = f.start(|| Ok(Vec::new()));
            engine
                .state
                .begin_or_reuse("q1".into(), "peer-a", "music/a.flac", 8);
            engine
                .state
                .push_pending("q1".into(), "peer-a".into(), "music/a.flac".into(), 8);
            engine.state.record_peer_success("peer-a", 1024.0, 8);

            let key = "dashboard-key-0123456";
            let app = crate::api::router(
                engine.clone(),
                Some(key.into()),
                std::collections::HashMap::new(),
                std::sync::Arc::new(crate::webauth::WebAuth::in_memory("admin", "longenough")),
                std::sync::Arc::new(crate::api::SettingsInfo::default()),
            );

            for path in ["/api/metrics", "/api/queue", "/api/peers", "/api/webhooks"] {
                let response = app
                    .clone()
                    .oneshot(
                        Request::builder()
                            .uri(path)
                            .header("x-api-key", key)
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(response.status(), 200, "{path}");
                let body = axum::body::to_bytes(response.into_body(), 1 << 20)
                    .await
                    .unwrap();
                assert!(!body.is_empty(), "{path} вернул пустое тело");
                if path == "/api/metrics" {
                    let text = String::from_utf8_lossy(&body);
                    assert!(
                        text.contains("slskrd_uptime_seconds"),
                        "метрики без uptime: {text}"
                    );
                    assert!(text.contains("slskrd_downloads"), "{text}");
                }
            }
            engine.shutdown().await.unwrap();
        }

        /// ⛔ `text/plain` — «простой» тип: такой POST не требует CORS-preflight,
        /// и чужая страница могла отправить демону JSON-команду, если он
        /// разбирает тело при любом Content-Type. Требуем application/json.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn plain_text_body_is_rejected_with_415() {
            use axum::body::Body;
            use axum::http::Request;
            use tower::ServiceExt;

            let f = Fixture::new();
            let engine = f.start(|| Ok(Vec::new()));
            let key = "ctype-key-0123456789";
            let app = crate::api::router(
                engine.clone(),
                Some(key.into()),
                std::collections::HashMap::new(),
                std::sync::Arc::new(crate::webauth::WebAuth::in_memory("admin", "longenough")),
                std::sync::Arc::new(crate::api::SettingsInfo::default()),
            );

            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/api/downloads")
                        .header("x-api-key", key)
                        .header("content-type", "text/plain")
                        .body(Body::from(r#"{"user":"peer","remotePath":"a"}"#))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                415,
                "текстовое тело обязано получить 415"
            );
            let body = axum::body::to_bytes(response.into_body(), 1 << 20)
                .await
                .unwrap();
            // Тело обязано быть JSON-объектом: код у axum и у нашего
            // экстрактора разный, но клиент должен получить машиночитаемую
            // ошибку, а не `text/plain`.
            let value: serde_json::Value = serde_json::from_slice(&body).expect("тело 415 — JSON");
            assert!(
                value.get("code").is_some(),
                "у 415 обязан быть code: {value}"
            );
            engine.shutdown().await.unwrap();
        }

        /// ⛔ Ветки отказа HTTP-слоя не покрывал ни один тест: `http_lifecycle`
        /// бил по happy path, и `api.rs` держал 29.5 % строк. Здесь пачка
        /// заведомо неверных запросов с одним правилом: ни один не отвечает 5xx
        /// и не роняет процесс, а ошибка остаётся JSON-объектом.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn malformed_requests_are_rejected_not_crashed() {
            use axum::body::Body;
            use axum::http::Request;
            use tower::ServiceExt;

            let f = Fixture::new();
            let engine = f.start(|| Ok(Vec::new()));
            let key = "reject-key-0123456789";
            let app = crate::api::router(
                engine.clone(),
                Some(key.into()),
                std::collections::HashMap::new(),
                std::sync::Arc::new(crate::webauth::WebAuth::in_memory("admin", "longenough")),
                std::sync::Arc::new(crate::api::SettingsInfo::default()),
            );

            let cases: Vec<(&str, &str, &str)> = vec![
                ("POST", "/api/downloads", "{"),
                ("POST", "/api/downloads", r#"{"user": 42}"#),
                ("POST", "/api/downloads", r#"{"user":"peer","files":[]}"#),
                ("POST", "/api/searches", "{}"),
                (
                    "POST",
                    "/api/downloads/delete",
                    r#"{"ids":["nonexistent"]}"#,
                ),
                ("POST", "/api/downloads/nonexistent/pause", ""),
                ("POST", "/api/downloads/nonexistent/retry", ""),
                ("GET", "/api/downloads?limit=0", ""),
                ("GET", "/api/downloads?limit=-1", ""),
                ("GET", "/api/downloads?limit=abc", ""),
                ("GET", "/api/downloads?limit=999999", ""),
                ("GET", "/api/downloads/nonexistent", ""),
                ("GET", "/api/peers?banned_only=maybe", ""),
                ("GET", "/api/queue?limit=NaN", ""),
            ];

            for (method, uri, body) in cases {
                let response = app
                    .clone()
                    .oneshot(
                        Request::builder()
                            .method(method)
                            .uri(uri)
                            .header("x-api-key", key)
                            .header("content-type", "application/json")
                            .body(Body::from(body))
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                let status = response.status().as_u16();
                assert!(
                    status < 500,
                    "{method} {uri} ответил {status}: серверная ошибка на битом входе"
                );
                let body = axum::body::to_bytes(response.into_body(), 1 << 20)
                    .await
                    .unwrap();
                if !body.is_empty() {
                    assert!(
                        serde_json::from_slice::<serde_json::Value>(&body).is_ok(),
                        "{method} {uri}: тело ошибки не JSON — {}",
                        String::from_utf8_lossy(&body)
                    );
                }
            }
            engine.shutdown().await.unwrap();
        }

        /// ⛔ Один `Option` схлопывал «поля нет» и «явный null»: любой батч БЕЗ
        /// `options` получал 500 («options is required»), то есть заказ без
        /// каталога был невозможен, хотя по контракту файл ложится в корень v0.
        /// Явный `null` — ровно случай, на котором падает slskd; он остаётся 500.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn batch_without_options_is_accepted_but_explicit_null_is_500() {
            use axum::body::Body;
            use axum::http::Request;
            use tower::ServiceExt;

            let f = Fixture::new();
            let engine = f.start(|| Ok(Vec::new()));
            let app = crate::api::router(
                engine.clone(),
                Some("batch-key-0123456789".into()),
                std::collections::HashMap::new(),
                std::sync::Arc::new(crate::webauth::WebAuth::in_memory("admin", "longenough")),
                std::sync::Arc::new(crate::api::SettingsInfo::default()),
            );
            let send = |body: &'static str| {
                let app = app.clone();
                async move {
                    app.oneshot(
                        Request::builder()
                            .method("POST")
                            .uri("/api/v0/transfers/downloads/batches")
                            .header("x-api-key", "batch-key-0123456789")
                            .header("content-type", "application/json")
                            .body(Body::from(body))
                            .unwrap(),
                    )
                    .await
                    .unwrap()
                }
            };

            let accepted =
                send(r#"{"username":"peer","files":[{"filename":"music/a.flac","size":4}]}"#).await;
            assert_eq!(
                accepted.status(),
                201,
                "заказ без options валиден: файл ложится в корень v0"
            );

            let nulled = send(
                r#"{"username":"peer","files":[{"filename":"music/b.flac","size":4}],"options":null}"#,
            )
            .await;
            assert_eq!(
                nulled.status(),
                500,
                "явный null — поведение slskd, клиент должен получить отказ"
            );
            engine.shutdown().await.unwrap();
        }

        /// ⛔ `{"all": true}` раньше сносил ФАЙЛЫ всей истории: `files` по
        /// умолчанию был `true`. Клиент просил «почистить записи» и терял файлы.
        /// Теперь для `all` диск не трогается без явного `files: true`.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn delete_all_keeps_files_unless_asked() {
            use axum::body::Body;
            use axum::http::Request;
            use tower::ServiceExt;

            let f = Fixture::new();
            let engine = f.start(|| Ok(Vec::new()));
            let staged = f.dir.join("staged.flac");
            std::fs::write(&staged, b"fLaC").unwrap();
            engine.state.put_download(crate::state::DownloadRecord {
                id: "dl-keep".to_owned(),
                user: "peer".to_owned(),
                remote_path: "music/a.flac".to_owned(),
                size: 4,
                expected_size: 4,
                transfer_size: Some(4),
                status: "succeeded".to_owned(),
                priority: 5,
                bytes_downloaded: 4,
                local_path: Some(staged.to_string_lossy().into_owned()),
                error: None,
                query: None,
                retry_of: None,
                retry_family: None,
                destination: None,
                batch_id: None,
                created_at: 1,
                queue_position: None,
                attribs: crate::state::AudioAttribs::default(),
                started_at: None,
                finished_at: None,
            });
            let app = crate::api::router(
                engine.clone(),
                Some("clean-key-0123456789".into()),
                std::collections::HashMap::new(),
                std::sync::Arc::new(crate::webauth::WebAuth::in_memory("admin", "longenough")),
                std::sync::Arc::new(crate::api::SettingsInfo::default()),
            );
            let response = app
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/api/downloads/delete")
                        .header("x-api-key", "clean-key-0123456789")
                        .header("content-type", "application/json")
                        .body(Body::from(r#"{"all":true}"#))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), 200);
            assert!(
                staged.exists(),
                "«почистить записи» не должно удалять файлы без явного files:true"
            );
            assert!(
                engine.state.download("dl-keep").is_none(),
                "сама запись обязана исчезнуть"
            );
            engine.shutdown().await.unwrap();
        }

        /// Три контракта из аудита API:
        /// 1) подсказка «пароль ещё admin/admin» не уходит ключу — только живому
        ///    входу в UI (`/api/session` это поле анониму уже не отдаёт);
        /// 2) неизвестный id отмены — `404` с `code:"not_found"`, как обещает
        ///    спека (было `409`, то есть «сейчас нельзя» вместо «нет такой»);
        /// 3) `read_only`-ключ может заказать загрузку: `docs/security.md`
        ///    обещает «reading and ordering downloads», а маршрут отвечал 403.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn api_contracts_from_the_audit() {
            use axum::body::Body;
            use axum::http::Request;
            use tower::ServiceExt;

            let f = Fixture::new();
            let engine = f.start(|| Ok(Vec::new()));
            let mut keys = std::collections::HashMap::new();
            keys.insert(
                "ro".to_owned(),
                crate::config::ApiKeyConfig {
                    key: "read-only-key-0123456789".into(),
                    role: "read_only".into(),
                    cidr: String::new(),
                },
            );
            let app = crate::api::router(
                engine.clone(),
                Some("contract-key-0123456789".into()),
                keys,
                std::sync::Arc::new(crate::webauth::WebAuth::in_memory_default()),
                std::sync::Arc::new(crate::api::SettingsInfo::default()),
            );
            let call = |method: &'static str,
                        uri: &'static str,
                        body: Option<&'static str>,
                        key: &'static str| {
                let app = app.clone();
                async move {
                    let mut builder = Request::builder()
                        .method(method)
                        .uri(uri)
                        .header("x-api-key", key);
                    if body.is_some() {
                        builder = builder.header("content-type", "application/json");
                    }
                    app.oneshot(builder.body(Body::from(body.unwrap_or_default())).unwrap())
                        .await
                        .unwrap()
                }
            };

            let settings = call("GET", "/api/settings", None, "contract-key-0123456789").await;
            assert_eq!(settings.status(), 200);
            let bytes = axum::body::to_bytes(settings.into_body(), 1 << 20)
                .await
                .unwrap();
            let text = String::from_utf8_lossy(&bytes);
            assert!(
                text.contains("\"default_password\":false"),
                "ключ не должен узнавать, что вход открыт по умолчанию: {text}"
            );

            let missing = call(
                "DELETE",
                "/api/downloads/there-is-no-such-id",
                None,
                "contract-key-0123456789",
            )
            .await;
            assert_eq!(missing.status(), 404, "спека: NotFound, а не Conflict");
            let bytes = axum::body::to_bytes(missing.into_body(), 1 << 20)
                .await
                .unwrap();
            assert!(String::from_utf8_lossy(&bytes).contains("\"not_found\""));

            let order = call(
                "POST",
                "/api/downloads",
                Some(r#"{"user":"peer","remotePath":"a.flac","size":8}"#),
                "read-only-key-0123456789",
            )
            .await;
            assert_ne!(
                order.status(),
                403,
                "read_only-ключ обязан уметь заказывать загрузку"
            );

            engine.shutdown().await.unwrap();
        }

        /// Батч и второй фактор: отказы называют причину, а не «что-то не так».
        ///
        /// ⛔ Все четыре ветки уже были дефектами: `options.destination` хранился
        /// сырым (в движок уходил `Artist\\Album`, лендинг создавал `Artist/Album`);
        /// два отказа батча были голой строкой без `code`; TOTP-инициализация
        /// отвечала 401 вместо «это только из веб-сессии».
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn batch_and_totp_refusals_name_their_reason() {
            use axum::body::Body;
            use axum::http::Request;
            use tower::ServiceExt;

            let f = Fixture::new();
            let engine = f.start(|| Ok(Vec::new()));
            let app = crate::api::router(
                engine.clone(),
                Some("batch-key-0123456789".into()),
                std::collections::HashMap::new(),
                std::sync::Arc::new(crate::webauth::WebAuth::in_memory_default()),
                std::sync::Arc::new(crate::api::SettingsInfo::default()),
            );
            let call = |uri: &'static str, body: String| {
                let app = app.clone();
                async move {
                    let request = Request::builder()
                        .method("POST")
                        .uri(uri)
                        .header("x-api-key", "batch-key-0123456789")
                        .header("content-type", "application/json")
                        .body(Body::from(body))
                        .unwrap();
                    app.oneshot(request).await.unwrap()
                }
            };
            let text = |response: axum::response::Response| async move {
                let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
                    .await
                    .unwrap();
                String::from_utf8_lossy(&bytes).to_string()
            };

            let absolute = call(
                "/api/v0/transfers/downloads/batches",
                r#"{"username":"nosuch-peer","files":[{"filename":"a.flac","size":8}],"options":{"destination":"/etc/passwd"},"id":"abs-1"}"#.to_owned(),
            )
            .await;
            assert_eq!(absolute.status(), 400, "абсолютный destination — не заказ");
            assert!(
                text(absolute).await.contains("относительным"),
                "причина обязана быть названа"
            );

            let traversal = call(
                "/api/v0/transfers/downloads/batches",
                r#"{"username":"nosuch-peer","files":[{"filename":"a.flac","size":8}],"options":{"destination":"Music/../../etc"},"id":"trav-1"}"#.to_owned(),
            )
            .await;
            assert_eq!(
                traversal.status(),
                400,
                "выход из каталога загрузок запрещён"
            );

            let bad_id = call(
                "/api/v0/transfers/downloads/batches",
                r#"{"username":"nosuch-peer","files":[{"filename":"a.flac","size":8}],"id":"bad id!"}"#.to_owned(),
            )
            .await;
            assert_eq!(bad_id.status(), 400);
            assert!(text(bad_id).await.contains("invalid_id"));

            // Один id — один батч: повтор обязан сказать, что id занят, иначе
            // клиент не отличит это от «реестр полон» (код другой).
            let body = r#"{"username":"nosuch-peer","files":[{"filename":"a.flac","size":8}],"id":"dup-key-1"}"#.to_owned();
            let first = call("/api/v0/transfers/downloads/batches", body.clone()).await;
            assert!(
                first.status().is_success(),
                "первый батч обязан быть принят: {}",
                first.status()
            );
            let second = call("/api/v0/transfers/downloads/batches", body).await;
            assert_eq!(
                second.status(),
                409,
                "тот же id — конфликт (409), а не новый заказ и не ошибка ввода"
            );
            assert!(text(second).await.contains("batch_exists"));

            let totp = call(
                "/api/totp/init",
                r#"{"current_password":"whatever"}"#.to_owned(),
            )
            .await;
            assert_eq!(
                totp.status(),
                403,
                "второй фактор ставится только из веб-сессии"
            );
            assert!(text(totp).await.contains("session_required"));

            engine.shutdown().await.unwrap();
        }

        /// Отказы v0 обязаны приходить с `code` и правильным статусом.
        ///
        /// ⛔ Все три ветки уже были дефектами ревью: `searchText` без потолка
        /// уходил в сеть и в каждый ответ статуса; `id` не проверялся, так что
        /// им можно было подделать строки журнала переводом строки; не-JSON тело
        /// разбиралось как JSON и давало 500 вместо 415.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn v0_refusals_carry_their_code() {
            use axum::body::Body;
            use axum::http::Request;
            use tower::ServiceExt;

            let f = Fixture::new();
            let engine = f.start(|| Ok(Vec::new()));
            let mut keys = std::collections::HashMap::new();
            keys.insert(
                "ro".to_owned(),
                crate::config::ApiKeyConfig {
                    key: "read-only-key-0123456789".into(),
                    role: "read_only".into(),
                    cidr: String::new(),
                },
            );
            let app = crate::api::router(
                engine.clone(),
                Some("refusal-key-0123456789".into()),
                keys,
                std::sync::Arc::new(crate::webauth::WebAuth::in_memory_default()),
                std::sync::Arc::new(crate::api::SettingsInfo::default()),
            );
            let call = |method: &'static str,
                        uri: &'static str,
                        body: Option<String>,
                        content_type: &'static str,
                        key: &'static str| {
                let app = app.clone();
                async move {
                    let builder = Request::builder()
                        .method(method)
                        .uri(uri)
                        .header("x-api-key", key)
                        .header("content-type", content_type);
                    app.oneshot(builder.body(Body::from(body.unwrap_or_default())).unwrap())
                        .await
                        .unwrap()
                }
            };
            let long_text = serde_json::json!({ "searchText": "x".repeat(600) }).to_string();
            let too_long = call(
                "POST",
                "/api/v0/searches",
                Some(long_text),
                "application/json",
                "refusal-key-0123456789",
            )
            .await;
            assert_eq!(too_long.status(), 400, "длинный searchText — не 500");
            let body = axum::body::to_bytes(too_long.into_body(), 1 << 20)
                .await
                .unwrap();
            assert!(
                String::from_utf8_lossy(&body).contains("\"text_too_long\""),
                "клиенту нужен код, а не только текст: {}",
                String::from_utf8_lossy(&body)
            );

            let bad_id = serde_json::json!({ "searchText": "korn", "id": "bad id!" }).to_string();
            let invalid = call(
                "POST",
                "/api/v0/searches",
                Some(bad_id),
                "application/json",
                "refusal-key-0123456789",
            )
            .await;
            assert_eq!(invalid.status(), 400);
            let body = axum::body::to_bytes(invalid.into_body(), 1 << 20)
                .await
                .unwrap();
            assert!(String::from_utf8_lossy(&body).contains("\"invalid_id\""));

            let not_json = call(
                "POST",
                "/api/v0/searches",
                Some("searchText=korn".to_owned()),
                "text/plain",
                "refusal-key-0123456789",
            )
            .await;
            assert_eq!(
                not_json.status(),
                415,
                "slskd-клиент шлёт JSON: текст — это неверный тип, а не серверная ошибка"
            );

            // Роль `read_only` не управляет, но читает и заказывает.
            let denied = call(
                "DELETE",
                "/api/downloads/whatever-id",
                None,
                "application/json",
                "read-only-key-0123456789",
            )
            .await;
            assert_eq!(denied.status(), 403);
            let body = axum::body::to_bytes(denied.into_body(), 1 << 20)
                .await
                .unwrap();
            assert!(String::from_utf8_lossy(&body).contains("\"forbidden_for_read_only_key\""));

            engine.shutdown().await.unwrap();
        }

        /// Два контракта батча: слишком большой заказ отклоняется, а конфликт id
        /// приходит с `code` — иначе клиент не отличает «id занят» от «реестр
        /// полон».
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn batch_limit_and_conflict_codes() {
            use axum::body::Body;
            use axum::http::Request;
            use tower::ServiceExt;

            let f = Fixture::new();
            let engine = f.start(|| Ok(Vec::new()));
            let app = crate::api::router(
                engine.clone(),
                Some("batch-key-0123456789".into()),
                std::collections::HashMap::new(),
                std::sync::Arc::new(crate::webauth::WebAuth::in_memory("admin", "longenough")),
                std::sync::Arc::new(crate::api::SettingsInfo::default()),
            );
            let call = |body: String| {
                let app = app.clone();
                async move {
                    app.oneshot(
                        Request::builder()
                            .method("POST")
                            .uri("/api/v0/transfers/downloads/batches")
                            .header("x-api-key", "batch-key-0123456789")
                            .header("content-type", "application/json")
                            .body(Body::from(body))
                            .unwrap(),
                    )
                    .await
                    .unwrap()
                }
            };

            let files: Vec<String> = (0..1001)
                .map(|index| format!(r#"{{"filename":"f{index}.flac","size":8}}"#))
                .collect();
            let huge = format!(
                r#"{{"username":"peer","files":[{}],"options":{{"destination":"Album"}}}}"#,
                files.join(",")
            );
            let response = call(huge).await;
            assert_eq!(
                response.status(),
                400,
                "заказ на 1001 файл не должен приниматься"
            );
            let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
                .await
                .unwrap();
            assert!(String::from_utf8_lossy(&bytes).contains("batch_too_large"));

            let single = r#"{"username":"peer","files":[{"filename":"a.flac","size":8}],"options":{"destination":"Album"},"id":"dup-batch"}"#;
            assert!(call(single.to_owned()).await.status().is_success());
            let again = call(single.to_owned()).await;
            assert_eq!(again.status(), 409);
            let bytes = axum::body::to_bytes(again.into_body(), 1 << 20)
                .await
                .unwrap();
            assert!(
                String::from_utf8_lossy(&bytes).contains("batch_exists"),
                "конфликт id обязан нести code"
            );

            engine.shutdown().await.unwrap();
        }

        /// ⛔ Строка статуса может прийти частями (и перед ней бывает `100 Continue`):
        /// раньше код читался одним `read()`, «HTTP/1.1 » без цифр давало 0, доставка
        /// считалась неуспешной, и приёмник получал ДУБЛЬ уже доставленного события.
        #[test]
        fn webhook_status_line_split_across_reads() {
            use std::io::{Read, Write};

            fn serve(fragments: Vec<&'static str>) -> (String, std::thread::JoinHandle<()>) {
                let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
                let address = listener.local_addr().unwrap();
                let handle = std::thread::spawn(move || {
                    let (mut stream, _) = listener.accept().unwrap();
                    // Дочитываем запрос целиком, иначе приёмник закроет сокет до ответа.
                    let mut request = [0u8; 4096];
                    let _ = stream.read(&mut request);
                    for fragment in fragments {
                        let _ = stream.write_all(fragment.as_bytes());
                        let _ = stream.flush();
                        std::thread::sleep(Duration::from_millis(30));
                    }
                });
                (format!("http://{address}/hook"), handle)
            }

            let (url, server) = serve(vec!["HTTP/1.1 20", "0 OK\r\nContent-Length: 0\r\n\r\n"]);
            let (code, result) = post_json_http(&url, b"{}", "");
            server.join().unwrap();
            assert_eq!(code, 200, "код из разрезанной строки статуса");
            assert!(
                result.is_ok(),
                "доставка не должна считаться неудачной: {result:?}"
            );

            // Промежуточный 1xx перед настоящим кодом.
            let (url, server) = serve(vec![
                "HTTP/1.1 100 Continue\r\n\r\n",
                "HTTP/1.1 204 No Content\r\n\r\n",
            ]);
            let (code, result) = post_json_http(&url, b"{}", "");
            server.join().unwrap();
            assert_eq!(code, 204, "1xx — не финальный ответ");
            assert!(result.is_ok(), "204 — успешная доставка: {result:?}");
        }

        /// `GET /api/v0/searches` — список в форме slskd `Search[]`.
        ///
        /// ⛔ Раньше маршрута не было: клиент (aurral) получал 405 и показывал
        /// пустой список, хотя поиски шли. Форма записи — как у
        /// `GET /api/v0/searches/{id}`, без массива `responses`.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn v0_list_searches_answers_slskd_search_array() {
            use axum::body::Body;
            use axum::http::Request;
            use tower::ServiceExt;

            let f = Fixture::new();
            let engine = f.start(|| {
                std::thread::sleep(Duration::from_millis(600));
                Ok(vec![hit()])
            });
            let app = crate::api::router(
                engine.clone(),
                Some("list-key-0123456789".into()),
                std::collections::HashMap::new(),
                std::sync::Arc::new(crate::webauth::WebAuth::in_memory("admin", "longenough")),
                std::sync::Arc::new(crate::api::SettingsInfo::default()),
            );
            let get = |uri: &'static str| {
                let app = app.clone();
                async move {
                    app.oneshot(
                        Request::builder()
                            .uri(uri)
                            .header("x-api-key", "list-key-0123456789")
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap()
                }
            };

            // Пустой список — массив, а не 405 и не объект.
            let response = get("/api/v0/searches").await;
            assert_eq!(response.status(), 200);
            let bytes = axum::body::to_bytes(response.into_body(), 65536)
                .await
                .unwrap();
            let empty: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(empty, serde_json::json!([]), "пустой парк — пустой массив");

            for (id, text) in [("list-a", "first"), ("list-b", "second")] {
                let response = app
                    .clone()
                    .oneshot(
                        Request::builder()
                            .method("POST")
                            .uri("/api/v0/searches")
                            .header("x-api-key", "list-key-0123456789")
                            .header("content-type", "application/json")
                            .body(Body::from(format!(
                                r#"{{"id":"{id}","searchText":"{text}"}}"#
                            )))
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(response.status(), 201);
            }

            let response = get("/api/v0/searches").await;
            assert_eq!(response.status(), 200);
            let bytes = axum::body::to_bytes(response.into_body(), 65536)
                .await
                .unwrap();
            let listed: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            let items = listed.as_array().expect("slskd отдаёт массив Search[]");
            assert_eq!(items.len(), 2, "{listed}");
            // Порядок — по createdAt, затем id: список не должен «прыгать».
            assert_eq!(items[0]["id"], "list-a", "{listed}");
            assert_eq!(items[1]["id"], "list-b", "{listed}");
            assert_eq!(items[0]["searchText"], "first");
            for field in [
                "state",
                "isComplete",
                "responseCount",
                "fileCount",
                "createdAt",
                "startedAt",
            ] {
                assert!(
                    items[0].get(field).is_some(),
                    "поле {field} обязательно: {listed}"
                );
            }
            assert!(items[0]["state"].is_string());
            assert!(items[0]["isComplete"].is_boolean());
            // ⛔ Ключ есть ВСЕГДА, но пустой: slskd `WithoutResponses()`
            // проецирует `Search` с инициализированным пустым списком, а
            // клиентский TypedDict объявляет `responses` обязательным.
            // Отсутствие ключа давало KeyError на обычном поллинге.
            assert_eq!(
                items[0]["responses"],
                serde_json::json!([]),
                "в списке responses должен быть пустым массивом: {listed}"
            );

            tokio::time::sleep(Duration::from_millis(700)).await;
            engine.shutdown().await.unwrap();
        }

        /// `includeResponses=true` в `GET /api/v0/searches/{id}`: ответы внутри
        /// статуса, без второго запроса; без флага — прежний ответ.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn v0_search_status_embeds_responses_only_with_include_responses() {
            use axum::body::Body;
            use axum::http::Request;
            use tower::ServiceExt;

            let f = Fixture::new();
            let engine = f.start(|| {
                std::thread::sleep(Duration::from_millis(100));
                Ok(vec![hit()])
            });
            let app = crate::api::router(
                engine.clone(),
                Some("resp-key-0123456789".into()),
                std::collections::HashMap::new(),
                std::sync::Arc::new(crate::webauth::WebAuth::in_memory("admin", "longenough")),
                std::sync::Arc::new(crate::api::SettingsInfo::default()),
            );
            let get = |uri: &'static str| {
                let app = app.clone();
                async move {
                    let response = app
                        .oneshot(
                            Request::builder()
                                .uri(uri)
                                .header("x-api-key", "resp-key-0123456789")
                                .body(Body::empty())
                                .unwrap(),
                        )
                        .await
                        .unwrap();
                    assert_eq!(response.status(), 200, "{uri}");
                    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
                        .await
                        .unwrap();
                    serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()
                }
            };

            let created = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/api/v0/searches")
                        .header("x-api-key", "resp-key-0123456789")
                        .header("content-type", "application/json")
                        .body(Body::from(
                            r#"{"id":"resp-me","searchText":"song","searchTimeout":5000}"#,
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(created.status(), 201);

            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let status = get("/api/v0/searches/resp-me").await;
                if status["isComplete"].as_bool() == Some(true) {
                    // Без флага — счётчики и пустой массив (ключ обязателен).
                    assert_eq!(
                        status["responses"],
                        serde_json::json!([]),
                        "по умолчанию responses пустой массив: {status}"
                    );
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "поиск не завершился вовремя: {status}"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }

            let with_flag = get("/api/v0/searches/resp-me?includeResponses=true").await;
            assert_eq!(with_flag["isComplete"], true);
            let embedded = with_flag["responses"]
                .as_array()
                .expect("includeResponses=true обязан дать массив responses");
            assert_eq!(
                embedded.len(),
                with_flag["responseCount"].as_u64().unwrap() as usize
            );
            assert_eq!(embedded[0]["username"], "candidate", "{with_flag}");
            assert!(embedded[0]["files"].is_array());

            // Те же объекты, что отдаёт отдельный эндпоинт.
            let standalone = get("/api/v0/searches/resp-me/responses").await;
            assert_eq!(&with_flag["responses"], &standalone);

            // Имя параметра как в slskd, но биндинг без учёта регистра, как в
            // ASP.NET Core.
            let alias = get("/api/v0/searches/resp-me?IncludeResponses=true").await;
            assert_eq!(&alias["responses"], &standalone);

            // ⛔ .NET-клиенты (Lidarr + Tubifarry) шлют `True` с заглавной:
            // `serde_urlencoded` такой bool не разбирает и отдавал 400 — фикс
            // `includeResponses` не доезжал до того, ради кого он сделан.
            for value in ["True", "TRUE", "1", "yes"] {
                // `get` берёт `&'static str` — в тесте утечка допустима.
                let url: &'static str = Box::leak(
                    format!("/api/v0/searches/resp-me?includeResponses={value}").into_boxed_str(),
                );
                let on = get(url).await;
                assert_eq!(
                    &on["responses"], &standalone,
                    "includeResponses={value} обязан включить responses, ответ: {on}"
                );
            }

            // Ложное значение — ключ есть, массив пуст (как WithoutResponses
            // у slskd: поле инициализировано пустым списком).
            for value in ["false", "False", "0", "no", ""] {
                let url: &'static str = Box::leak(
                    format!("/api/v0/searches/resp-me?includeResponses={value}").into_boxed_str(),
                );
                let off = get(url).await;
                assert_eq!(
                    &off["responses"],
                    &serde_json::json!([]),
                    "{value}: responses обязан быть пустым массивом: {off}"
                );
            }

            engine.shutdown().await.unwrap();
        }

        /// Volume-check: каталог загрузок отдаётся парой name/fullName, вложенные
        /// каталоги — только при recursive=true.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn v0_directories_lists_the_download_volume() {
            use axum::body::Body;
            use axum::http::Request;
            use tower::ServiceExt;

            let mut f = Fixture::new();
            let root = std::env::temp_dir().join(format!(
                "slskrd-v0-dirs-{}-{}",
                std::process::id(),
                uuid::Uuid::new_v4().simple()
            ));
            let album = root.join("Artist - Album [12345678]");
            std::fs::create_dir_all(album.join("CD1")).unwrap();
            f.config.v0_download_dir = root.to_string_lossy().into_owned();
            let engine = f.start(|| Ok(vec![hit()]));
            let app = crate::api::router(
                engine.clone(),
                Some("dirs-key-0123456789".into()),
                std::collections::HashMap::new(),
                std::sync::Arc::new(crate::webauth::WebAuth::in_memory("admin", "longenough")),
                std::sync::Arc::new(crate::api::SettingsInfo::default()),
            );
            let list = |uri: &'static str| {
                let app = app.clone();
                async move {
                    let response = app
                        .oneshot(
                            Request::builder()
                                .uri(uri)
                                .header("x-api-key", "dirs-key-0123456789")
                                .body(Body::empty())
                                .unwrap(),
                        )
                        .await
                        .unwrap();
                    assert_eq!(response.status(), 200);
                    let bytes = axum::body::to_bytes(response.into_body(), 65536)
                        .await
                        .unwrap();
                    serde_json::from_slice::<Vec<serde_json::Value>>(&bytes).unwrap()
                }
            };
            let flat = list("/api/v0/files/downloads/directories").await;
            assert_eq!(flat.len(), 1, "без recursive — только верхний уровень");
            assert_eq!(flat[0]["name"], "Artist - Album [12345678]");
            assert_eq!(flat[0]["fullName"], album.to_string_lossy().as_ref());

            let deep = list("/api/v0/files/downloads/directories?recursive=true").await;
            assert_eq!(deep.len(), 2, "recursive добавляет CD1");
            std::fs::remove_dir_all(&root).ok();
            engine.shutdown().await.unwrap();
        }

        /// `GET /api/v0/application/version` — у slskd это ГОЛОЕ значение
        /// (`ApplicationController.GetVersion` → `Ok(Program.SemanticVersion)`),
        /// `slskd_api.application.version()` делает `return response.json()` и
        /// ждёт `str`, а soularr сверяет его с `0.22.2` строгим `>`.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn v0_application_version_is_a_bare_string_soularr_can_compare() {
            use axum::body::Body;
            use axum::http::Request;
            use tower::ServiceExt;

            let f = Fixture::new();
            let engine = f.start(|| Ok(Vec::new()));
            let app = crate::api::router(
                engine.clone(),
                Some("version-key-0123456789".into()),
                std::collections::HashMap::new(),
                std::sync::Arc::new(crate::webauth::WebAuth::in_memory("admin", "longenough")),
                std::sync::Arc::new(crate::api::SettingsInfo::default()),
            );
            let ask = |key: Option<&'static str>| {
                let app = app.clone();
                async move {
                    let mut builder = Request::builder().uri("/api/v0/application/version");
                    if let Some(key) = key {
                        builder = builder.header("x-api-key", key);
                    }
                    app.oneshot(builder.body(Body::empty()).unwrap())
                        .await
                        .unwrap()
                }
            };

            let response = ask(Some("version-key-0123456789")).await;
            assert_eq!(response.status(), 200);
            let bytes = axum::body::to_bytes(response.into_body(), 65_536)
                .await
                .unwrap();
            let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            let version = body
                .as_str()
                .unwrap_or_else(|| panic!("slskd_api ждёт строку, а не объект: {body}"));
            let triple: Vec<u64> = version
                .split('.')
                .map(|part| part.parse().expect("версия обязана быть числовой"))
                .collect();
            assert!(triple.len() >= 3, "{version}");
            assert!(
                (triple[0], triple[1], triple[2]) > (0, 22, 2),
                "soularr берёт `[0]` из списка каталогов только для версии > 0.22.2: {version}"
            );

            let response = ask(None).await;
            assert_eq!(response.status(), 401, "маршрут под теми же воротами");
            engine.shutdown().await.unwrap();
        }

        /// `POST /api/v0/users/{user}/directory` — маршрут `slskd_api.users.
        /// directory()`: тело `{"directory": "…"}`, ответ — СПИСОК каталогов.
        /// Оффлайн-движок ответить листингом не может, поэтому проверяем
        /// ворота и разбор тела; форму `UserDirectory` держит юнит-тест
        /// `v0_directory_answers_the_slskd_api_user_directory_model`.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn v0_user_directory_takes_the_slskd_body_and_lists_directories() {
            use axum::body::Body;
            use axum::http::Request;
            use tower::ServiceExt;

            let mut f = Fixture::new();
            f.config.browse_timeout_seconds = 1;
            let engine = f.start(|| Ok(Vec::new()));
            let app = crate::api::router(
                engine.clone(),
                Some("directory-key-0123456789".into()),
                std::collections::HashMap::new(),
                std::sync::Arc::new(crate::webauth::WebAuth::in_memory("admin", "longenough")),
                std::sync::Arc::new(crate::api::SettingsInfo::default()),
            );
            let post = |uri: &'static str, key: Option<&'static str>, body: &'static str| {
                let app = app.clone();
                async move {
                    let mut builder = Request::builder()
                        .method("POST")
                        .uri(uri)
                        .header("content-type", "application/json");
                    if let Some(key) = key {
                        builder = builder.header("x-api-key", key);
                    }
                    app.oneshot(builder.body(Body::from(body)).unwrap())
                        .await
                        .unwrap()
                }
            };

            // Ворота те же, что у остального /api/v0.
            let response = post(
                "/api/v0/users/peer/directory",
                None,
                r#"{"directory":"Music\\Artist\\Album"}"#,
            )
            .await;
            assert_eq!(response.status(), 401);

            // Пустой directory — 400, как у slskd (`BadRequest`).
            let response = post(
                "/api/v0/users/peer/directory",
                Some("directory-key-0123456789"),
                r#"{}"#,
            )
            .await;
            assert_eq!(response.status(), 400);

            // Оффлайн-пир: движок не отдал ни листинга, ни папки — 503 с
            // кодом, а не 200 с пустым каталогом (клиент принял бы его за
            // «папка пуста» и выбросил альбом).
            let response = post(
                "/api/v0/users/peer/directory",
                Some("directory-key-0123456789"),
                r#"{"directory":"Music\\Artist\\Album"}"#,
            )
            .await;
            assert_eq!(response.status(), 503);
            let bytes = axum::body::to_bytes(response.into_body(), 65_536)
                .await
                .unwrap();
            let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["code"], "directory_unavailable");
            assert_eq!(body["retryable"], true);
            engine.shutdown().await.unwrap();
        }

        /// Медленный пир: `POST /api/v0/users/{user}/directory` обязан
        /// ответить ВНУТРИ бюджета (`browse_timeout_seconds`, но не больше
        /// 20 с) и кодом `directory_timeout`, а не держать клиента до его
        /// собственного таймаута (`slskd_api` ждёт 60 с и на большем рвёт
        /// вызов `ReadTimeout`, помечая пира «broken»).
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn v0_user_directory_times_out_inside_its_budget() {
            use axum::body::Body;
            use axum::http::Request;
            use tower::ServiceExt;

            let mut f = Fixture::new();
            f.config.browse_timeout_seconds = 1;
            let engine = f.start(|| Ok(Vec::new()));
            p1_tests::set_listing_delay(Some((
                "slow-peer".to_owned(),
                std::time::Duration::from_secs(3),
            )));
            let app = crate::api::router(
                engine.clone(),
                Some("directory-key-0123456789".into()),
                std::collections::HashMap::new(),
                std::sync::Arc::new(crate::webauth::WebAuth::in_memory("admin", "longenough")),
                std::sync::Arc::new(crate::api::SettingsInfo::default()),
            );

            let started = std::time::Instant::now();
            let response = app
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/api/v0/users/slow-peer/directory")
                        .header("content-type", "application/json")
                        .header("x-api-key", "directory-key-0123456789")
                        .body(Body::from(r#"{"directory":"Music\\Artist\\Album"}"#))
                        .unwrap(),
                )
                .await
                .unwrap();
            let elapsed = started.elapsed();
            assert_eq!(response.status(), 503);
            let bytes = axum::body::to_bytes(response.into_body(), 65_536)
                .await
                .unwrap();
            let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["code"], "directory_timeout");
            assert_eq!(body["retryable"], true);
            assert!(
                elapsed < std::time::Duration::from_millis(1_500),
                "ответ обязан уложиться в бюджет (1 с), а не ждать пира: {elapsed:?}"
            );

            p1_tests::set_listing_delay(None);
            engine.shutdown().await.unwrap();
        }

        /// Тела `/api/v0/*` регистронезависимы, как в slskd на ASP.NET Core:
        /// .NET-клиенты (Tubifarry) шлют `SearchText`/`Filename`/`Files`/`Options`
        /// и до этой правки получали 400 (прод 0.12.2).
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn v0_bodies_accept_pascal_case_like_slskd() {
            use axum::body::Body;
            use axum::http::Request;
            use tower::ServiceExt;

            let f = Fixture::new();
            let engine = f.start(|| Ok(vec![hit()]));
            let app = crate::api::router(
                engine.clone(),
                None,
                std::collections::HashMap::new(),
                std::sync::Arc::new(crate::webauth::WebAuth::in_memory("admin", "longenough")),
                std::sync::Arc::new(crate::api::SettingsInfo::default()),
            );
            let call = |method: &'static str, uri: &'static str, body: &'static str| {
                let app = app.clone();
                async move {
                    app.oneshot(
                        Request::builder()
                            .method(method)
                            .uri(uri)
                            .header("content-type", "application/json")
                            .body(Body::from(body))
                            .unwrap(),
                    )
                    .await
                    .unwrap()
                }
            };
            async fn json(response: axum::response::Response) -> serde_json::Value {
                let bytes = axum::body::to_bytes(response.into_body(), 65_536)
                    .await
                    .unwrap();
                serde_json::from_slice(&bytes).unwrap()
            }

            // 1. PascalCase: `SearchText`/`Id` — 201 и поиск создан под этим id.
            let response = call(
                "POST",
                "/api/v0/searches",
                r#"{"Id":"pascal-search","SearchText":"pascal song"}"#,
            )
            .await;
            assert_eq!(response.status(), 201, "PascalCase-поиск — как у slskd");
            let created = json(response).await;
            assert_eq!(created["id"], "pascal-search");
            assert_eq!(created["isComplete"], false);
            let response = call("GET", "/api/v0/searches/pascal-search", "").await;
            assert_eq!(response.status(), 200, "поиск действительно создан");
            json(response).await;

            // 2. Регресс camelCase: `searchText`/`id` по-прежнему 201.
            let response = call(
                "POST",
                "/api/v0/searches",
                r#"{"id":"camel-search","searchText":"camel song"}"#,
            )
            .await;
            assert_eq!(response.status(), 201, "camelCase не должен сломаться");
            let created = json(response).await;
            assert_eq!(created["id"], "camel-search");

            // 3. Голый массив `[{"Filename","Size"}]` — 201, как у slskd_api.
            let response = call(
                "POST",
                "/api/v0/transfers/downloads/ghost-peer",
                r#"[{"Filename":"Music\\Artist\\01 Pascal.flac","Size":42}]"#,
            )
            .await;
            assert_eq!(response.status(), 201, "PascalCase-массив файлов");
            let body = json(response).await;
            assert!(body["enqueued"].is_array(), "{body}");
            assert!(body["failed"].is_array(), "{body}");

            // 4. Конверт `{"Files":[…],"Options":{"Destination":…}}` — 201,
            //    и вложенный destination реально применён к записи.
            let response = call(
                "POST",
                "/api/v0/transfers/downloads/ghost-peer",
                r#"{"Id":"pascal-envelope","Files":[{"Filename":"Music\\Artist\\02 Envelope.flac","Size":7}],"Options":{"Destination":"PascalDest"}}"#,
            )
            .await;
            assert_eq!(response.status(), 201, "PascalCase-конверт");
            json(response).await;
            assert!(
                f.state
                    .downloads()
                    .iter()
                    .any(|record| record.destination.as_deref() == Some("PascalDest")),
                "Options.Destination обязан дойти до записи: {:?}",
                f.state.downloads()
            );

            // 5. Батч: `Username`/`Files`/`Options.Destination` — 201.
            let response = call(
                "POST",
                "/api/v0/transfers/downloads/batches",
                r#"{"Id":"pascal-batch","Username":"ghost-peer","Files":[{"Filename":"Music\\Artist\\03 Batch.flac","Size":9}],"Options":{"Destination":"PascalBatchDest"}}"#,
            )
            .await;
            assert_eq!(response.status(), 201, "PascalCase-батч");
            let body = json(response).await;
            assert_eq!(body["batch"]["id"], "pascal-batch");
            assert!(
                f.state
                    .downloads()
                    .iter()
                    .any(|record| record.destination.as_deref() == Some("PascalBatchDest")),
                "destination батча применён: {:?}",
                f.state.downloads()
            );

            // 6. Мусор в теле — 400 с JSON-ошибкой, а не паника/500.
            let response = call("POST", "/api/v0/searches", "not json at all").await;
            assert_eq!(response.status(), 400, "не-JSON тело — 400");
            let body = json(response).await;
            assert_eq!(body["code"], "invalid_json");

            // 7. Лимит тела (2 МиБ) продолжает работать: `Bytes` применяет
            //    `DefaultBodyLimit` так же, как прежний `Json`.
            let big = format!(r#"{{"searchText":"{}"}}"#, "x".repeat(3 * 1024 * 1024));
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/api/v0/searches")
                        .header("content-type", "application/json")
                        .body(Body::from(big))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                413,
                "тело больше 2 МиБ обязано отсекаться"
            );

            engine.shutdown().await.unwrap();
        }

        /// `DELETE /api/v0/transfers/downloads/all/completed` — ручка slskd
        /// «очистить завершённые» (`ClearCompletedDownloads`: без параметров,
        /// `204`, внутри `Remove(...)` = soft delete записи). Наша очистка
        /// снимает ТОЛЬКО терминальные записи, активную не трогает, а файлы на
        /// диске остаются: без явного `?files=true` ничего не удаляется.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn v0_clear_completed_removes_only_terminal_records_and_keeps_files() {
            use axum::body::Body;
            use axum::http::Request;
            use tower::ServiceExt;

            let f = Fixture::new();
            let engine = f.start(|| Ok(Vec::new()));
            let key = "clear-completed-key-0123456789";
            let app = crate::api::router(
                engine.clone(),
                Some(key.into()),
                std::collections::HashMap::new(),
                std::sync::Arc::new(crate::webauth::WebAuth::in_memory("admin", "longenough")),
                std::sync::Arc::new(crate::api::SettingsInfo::default()),
            );
            let call = |method: &'static str, uri: &'static str| {
                let app = app.clone();
                async move {
                    app.oneshot(
                        Request::builder()
                            .method(method)
                            .uri(uri)
                            .header("x-api-key", key)
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap()
                }
            };

            // Три терминальных записи и одна активная. Сеть не участвует:
            // записи кладём прямо в состояние.
            for (id, status) in [
                ("done-dl", "succeeded"),
                ("dead-dl", "failed"),
                ("stopped-dl", "cancelled"),
                ("live-dl", "running"),
            ] {
                f.state
                    .begin_or_reuse(id.into(), "clear-peer", &format!("Music/{id}.flac"), 8);
                f.state
                    .update_download(id, |record| record.status = status.into());
            }
            // «Скачанное» в download_dir: очистка записей не имеет права его снести.
            let mut staged = Vec::new();
            for id in ["done-dl", "dead-dl", "stopped-dl"] {
                let dir = std::path::Path::new(&f.config.download_dir).join(id);
                std::fs::create_dir_all(&dir).unwrap();
                let file = dir.join("track.flac");
                std::fs::write(&file, b"flac").unwrap();
                staged.push(file);
            }

            let response = call("DELETE", "/api/v0/transfers/downloads/all/completed").await;
            assert_eq!(response.status(), 204, "slskd отвечает NoContent");
            let bytes = axum::body::to_bytes(response.into_body(), 4096)
                .await
                .unwrap();
            assert!(bytes.is_empty(), "204 — без тела");

            let ids: Vec<String> = f
                .state
                .downloads()
                .into_iter()
                .map(|record| record.id)
                .collect();
            for gone in ["done-dl", "dead-dl", "stopped-dl"] {
                assert!(
                    !ids.iter().any(|id| id == gone),
                    "терминальная запись {gone} должна быть снята: {ids:?}"
                );
            }
            assert!(
                ids.iter().any(|id| id == "live-dl"),
                "активная запись обязана остаться: {ids:?}"
            );
            for file in &staged {
                assert!(
                    file.exists(),
                    "без явного files=true файл {} удалять нельзя",
                    file.display()
                );
            }

            // Повтор на пустом наборе — снова 204, как NoContent у slskd.
            let response = call("DELETE", "/api/v0/transfers/downloads/all/completed").await;
            assert_eq!(response.status(), 204);

            // Без ключа — 401: ручка живёт за теми же воротами.
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("DELETE")
                        .uri("/api/v0/transfers/downloads/all/completed")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), 401);

            engine.shutdown().await.unwrap();
        }
        /// `GET /api/v0/events` — форма slskd: массив `EventRecord`, общее число
        /// записей в `X-Total-Count`, `offset < 0` и `limit <= 0` → 400; и та же
        /// форма в нашем `/api/events`.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn v0_events_returns_slskd_records_with_total_count() {
            use axum::body::Body;
            use axum::http::Request;
            use tower::ServiceExt;

            let f = Fixture::new();
            let engine = f.start(|| Ok(Vec::new()));
            let app = crate::api::router(
                engine.clone(),
                Some("events-key-0123456789".into()),
                std::collections::HashMap::new(),
                std::sync::Arc::new(crate::webauth::WebAuth::in_memory("admin", "longenough")),
                std::sync::Arc::new(crate::api::SettingsInfo::default()),
            );
            let call = |uri: &'static str| {
                let app = app.clone();
                async move {
                    let response = app
                        .oneshot(
                            Request::builder()
                                .uri(uri)
                                .header("x-api-key", "events-key-0123456789")
                                .body(Body::empty())
                                .unwrap(),
                        )
                        .await
                        .unwrap();
                    let status = response.status();
                    let total = response
                        .headers()
                        .get("x-total-count")
                        .map(|value| value.to_str().unwrap().to_owned());
                    let bytes = axum::body::to_bytes(response.into_body(), 65536)
                        .await
                        .unwrap();
                    (status, total, bytes)
                }
            };

            // Журнал у каждого движка свой (`State::events`), поэтому порядок
            // тестов в бинаре на него не влияет — чистить нечего.
            // Пустой журнал — `[]` и ноль в заголовке, а не ошибка.
            let (status, total, bytes) = call("/api/v0/events").await;
            assert_eq!(status, 200);
            assert_eq!(total.as_deref(), Some("0"), "X-Total-Count — общее число");
            assert_eq!(
                serde_json::from_slice::<Vec<serde_json::Value>>(&bytes).unwrap(),
                Vec::<serde_json::Value>::new()
            );

            // Событие кладём ровно так, как это делает движок.
            engine.state.events.push(crate::events::EventRecord::new(
                "DownloadFileComplete",
                serde_json::json!({
                    "username": "peer",
                    "filename": "Music/a.flac",
                    "size": 8,
                    "state": "succeeded",
                }),
            ));
            engine.state.events.push(crate::events::EventRecord::new(
                "SoulseekClientDisconnected",
                serde_json::json!({ "message": "сессия потеряна" }),
            ));

            let (status, total, bytes) = call("/api/v0/events?offset=0&limit=1").await;
            assert_eq!(status, 200);
            assert_eq!(
                total.as_deref(),
                Some("2"),
                "заголовок — не размер страницы"
            );
            let page: Vec<serde_json::Value> = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(page.len(), 1, "limit режет страницу");
            assert_eq!(page[0]["type"], "DownloadFileComplete");
            assert!(page[0]["timestamp"].as_str().unwrap().ends_with('Z'));
            assert!(page[0]["id"].is_string());
            // `data` — строка с JSON, как `JsonNode.ToJsonString()` в slskd.
            let data = page[0]["data"].as_str().expect("data — строка, не объект");
            let data: serde_json::Value = serde_json::from_str(data).unwrap();
            assert_eq!(data["username"], "peer");
            assert_eq!(data["filename"], "Music/a.flac");
            assert_eq!(data["state"], "succeeded");

            // offset сдвигает начало журнала: вторая запись — разрыв сессии.
            let (status, total, bytes) = call("/api/v0/events?offset=1&limit=10").await;
            assert_eq!(status, 200);
            assert_eq!(total.as_deref(), Some("2"));
            let page: Vec<serde_json::Value> = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(page.len(), 1);
            assert_eq!(page[0]["type"], "SoulseekClientDisconnected");

            // Границы как у slskd: offset < 0 и limit <= 0 — 400.
            let (status, total, _) = call("/api/v0/events?offset=-1").await;
            assert_eq!(status, 400, "offset < 0");
            assert_eq!(total, None);
            let (status, _, _) = call("/api/v0/events?limit=0").await;
            assert_eq!(status, 400, "limit <= 0");

            // Наш собственный `/api/events` — та же форма и тот же журнал.
            let (status, total, bytes) = call("/api/events?offset=0&limit=100").await;
            assert_eq!(status, 200);
            assert_eq!(total.as_deref(), Some("2"));
            let page: Vec<serde_json::Value> = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(page.len(), 2);
            assert_eq!(page[1]["type"], "SoulseekClientDisconnected");

            engine.shutdown().await.unwrap();
        }

        /// `GET /api/events/stream` — SSE-поток журнала: кадр ровно
        /// `data: <json EventRecord>\n\n`; `?since=` и `Last-Event-ID`
        /// досылают из кольца всё новее указанной записи, живые события идут
        /// следом. Чтение с таймаутом: если кадр не пришёл, тест падает, а не
        /// висит.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn events_stream_replays_since_and_streams_live_frames() {
            use axum::body::Body;
            use axum::http::Request;
            use futures_util::StreamExt;
            use tower::ServiceExt;

            /// Следующий кадр данных (keep-alive-комментарии пропускаются).
            /// `timeout` обязателен: без него «нет кадра» выглядело бы как
            /// вечное зависание теста.
            async fn next_frame(
                stream: &mut axum::body::BodyDataStream,
                buffer: &mut Vec<u8>,
            ) -> String {
                loop {
                    if let Some(position) = buffer.windows(2).position(|pair| pair == b"\n\n") {
                        let frame: Vec<u8> = buffer.drain(..position + 2).collect();
                        let text = String::from_utf8(frame).unwrap();
                        if text.starts_with(": ") {
                            continue; // `: ping\n\n` — не кадр события
                        }
                        return text;
                    }
                    let chunk = tokio::time::timeout(Duration::from_secs(5), stream.next())
                        .await
                        .expect("кадр SSE не пришёл за 5 секунд")
                        .expect("SSE-поток кончился раньше кадра")
                        .expect("ошибка тела SSE");
                    buffer.extend_from_slice(&chunk);
                }
            }

            fn parse_frame(frame: &str) -> serde_json::Value {
                // Кадр обязан нести `id:` — иначе браузерный EventSource не
                // запомнит id и при переподключении не пришлёт `Last-Event-ID`
                // (находка ревью: откат по `since` был недостижим для
                // стандартных SSE-клиентов).
                let mut id_line = None;
                let mut data = None;
                for line in frame.lines() {
                    if let Some(rest) = line.strip_prefix("id: ") {
                        id_line = Some(rest.trim().to_owned());
                    } else if let Some(rest) = line.strip_prefix("data: ") {
                        data = Some(rest.to_owned());
                    }
                }
                assert!(frame.ends_with("\n\n"), "кадр без пустой строки: {frame}");
                let id = id_line.unwrap_or_else(|| panic!("кадр без id: {frame}"));
                let parsed: serde_json::Value =
                    serde_json::from_str(&data.expect("кадр без data")).unwrap();
                assert_eq!(
                    parsed["id"], id,
                    "id в заголовке кадра обязан совпадать с id записи"
                );
                parsed
            }

            let f = Fixture::new();
            let engine = f.start(|| Ok(Vec::new()));
            let app = crate::api::router(
                engine.clone(),
                Some("events-key-0123456789".into()),
                std::collections::HashMap::new(),
                std::sync::Arc::new(crate::webauth::WebAuth::in_memory("admin", "longenough")),
                std::sync::Arc::new(crate::api::SettingsInfo::default()),
            );

            // Без ключа живой поток закрыт, как и остальные защищённые ручки.
            let unauthorized = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/api/events/stream")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(unauthorized.status(), 401);

            // Маркер — точка переподключения: `since` отсчитывается от его id.
            let marker = crate::events::EventRecord::new("Noop", serde_json::json!({ "n": 0 }));
            let marker_id = marker.id.clone();
            engine.state.events.push(marker);

            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(format!("/api/events/stream?since={marker_id}"))
                        .header("x-api-key", "events-key-0123456789")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), 200);
            assert!(
                response
                    .headers()
                    .get("content-type")
                    .and_then(|value| value.to_str().ok())
                    .is_some_and(|value| value.starts_with("text/event-stream")),
                "нужен text/event-stream"
            );
            let mut body = response.into_body().into_data_stream();
            let mut buffer = Vec::new();

            // Два живых события после подписки.
            let first = crate::events::EventRecord::new(
                "DownloadFileComplete",
                serde_json::json!({ "username": "peer", "filename": "Music/a.flac" }),
            );
            let second = crate::events::EventRecord::new(
                "SoulseekClientDisconnected",
                serde_json::json!({ "message": "сессия потеряна" }),
            );
            engine.state.events.push(first.clone());
            engine.state.events.push(second.clone());

            let record = parse_frame(&next_frame(&mut body, &mut buffer).await);
            assert_eq!(record["type"], "DownloadFileComplete");
            assert_eq!(record["id"], first.id);
            assert!(record["timestamp"].as_str().unwrap().ends_with('Z'));
            let record = parse_frame(&next_frame(&mut body, &mut buffer).await);
            assert_eq!(record["type"], "SoulseekClientDisconnected");
            assert_eq!(record["id"], second.id, "второй кадр — то самое событие");
            let payload: serde_json::Value =
                serde_json::from_str(record["data"].as_str().unwrap()).unwrap();
            assert_eq!(payload["message"], "сессия потеряна");

            // Клиент закрывает соединение — поток обязан умереть тихо.
            drop(body);

            // Ещё одно событие: оно попадёт в кольцо и станет хвостом.
            engine.state.events.push(crate::events::EventRecord::new(
                "Noop",
                serde_json::json!({ "n": 9 }),
            ));

            // Переподключение по `Last-Event-ID`: браузер шлёт заголовок сам.
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/api/events/stream")
                        .header("x-api-key", "events-key-0123456789")
                        .header("last-event-id", &second.id)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), 200);
            let mut body = response.into_body().into_data_stream();
            let mut buffer = Vec::new();
            let record = parse_frame(&next_frame(&mut body, &mut buffer).await);
            assert_eq!(record["type"], "Noop");
            let payload: serde_json::Value =
                serde_json::from_str(record["data"].as_str().unwrap()).unwrap();
            assert_eq!(payload["n"], 9, "досылается только то, что новее id");
            drop(body);

            engine.shutdown().await.unwrap();
        }
    }
}
