//! Offline regressions exercising the real worker, dispatch, search and start.
use super::*;
use std::cell::RefCell;
use std::time::{Duration, Instant};

#[path = "engine_claude_integration_tests.rs"]
mod integration_tests;

thread_local! {
    static SEARCH: RefCell<Option<Box<dyn FnMut() -> Result<Vec<SearchHit>, String>>>> = RefCell::new(None);
    static START: RefCell<Option<Box<dyn FnMut()>>> = RefCell::new(None);
}
/// Мок медленного пира: листинг от этого пира «висит» столько-то.
/// Глобальный, а не thread_local: ставится из потока теста, читается в потоке
/// движка (`before_listing`). Привязан к имени пира, чтобы не тормозить
/// остальные тесты, идущие параллельно в том же бинарнике.
static LISTING_DELAY: std::sync::Mutex<Option<(String, Duration)>> = std::sync::Mutex::new(None);
#[allow(dead_code)] // ставится из tests/http_lifecycle.rs, не из lib-тестов
pub(super) fn set_listing_delay(peer: Option<(String, Duration)>) {
    *LISTING_DELAY.lock().unwrap_or_else(|p| p.into_inner()) = peer;
}
pub(super) fn before_listing(user: &str) {
    let delay = LISTING_DELAY
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()
        .filter(|(peer, _)| peer == user)
        .map(|(_, delay)| *delay);
    if let Some(delay) = delay {
        std::thread::sleep(delay);
    }
}
pub(super) fn set_search_hook(hook: Box<dyn FnMut() -> Result<Vec<SearchHit>, String>>) {
    SEARCH.with(|slot| *slot.borrow_mut() = Some(hook));
}

/// Моки поиска, видимые ЛЮБОМУ потоку и привязанные к строке запроса: обычный
/// поиск теперь исполняется в отдельном потоке (`slskrd-search`), а
/// `thread_local`-хук там не виден. Привязка к запросу не даёт тестам,
/// идущим параллельно в одном процессе, перехватывать чужие поиски.
/// `Send` обязателен — замыкание живёт в другом потоке.
type GlobalHook = Box<dyn FnMut() -> Result<Vec<SearchHit>, String> + Send>;
static GLOBAL_SEARCH: std::sync::Mutex<Vec<(String, GlobalHook)>> =
    std::sync::Mutex::new(Vec::new());

pub(super) fn set_global_search_hook(query: &str, hook: GlobalHook) {
    let mut slots = GLOBAL_SEARCH.lock().unwrap_or_else(|p| p.into_inner());
    slots.retain(|(existing, _)| existing != query);
    slots.push((query.to_owned(), hook));
}

pub(super) fn clear_global_search_hook(query: &str) {
    let mut slots = GLOBAL_SEARCH.lock().unwrap_or_else(|p| p.into_inner());
    slots.retain(|(existing, _)| existing != query);
}

/// Мок забирается из списка на время вызова: медленный мок одного запроса не
/// держит замок, пока другой запрос ищет свой.
pub(super) fn global_search(query: &str) -> Option<Result<Vec<SearchHit>, String>> {
    let mut hook = {
        let mut slots = GLOBAL_SEARCH.lock().unwrap_or_else(|p| p.into_inner());
        let index = slots.iter().position(|(existing, _)| existing == query)?;
        slots.remove(index).1
    };
    let result = hook();
    let mut slots = GLOBAL_SEARCH.lock().unwrap_or_else(|p| p.into_inner());
    slots.push((query.to_owned(), hook));
    Some(result)
}
pub(super) fn mock_search() -> Option<Result<Vec<SearchHit>, String>> {
    SEARCH.with(|hook| hook.borrow_mut().as_mut().map(|f| f()))
}

/// Взведён ли ПАРАМЕТРНЫЙ (thread_local) хук: такие тесты гоняют петлю в своём
/// потоке, и поиск обязан исполняться там же, иначе мок не виден.
pub(super) fn local_search_hook_installed() -> bool {
    SEARCH.with(|slot| slot.borrow().is_some())
}
pub(super) fn set_start_hook(hook: Option<Box<dyn FnMut()>>) {
    START.with(|slot| *slot.borrow_mut() = hook);
}
pub(super) fn before_start() {
    START.with(|hook| {
        if let Some(f) = hook.borrow_mut().as_mut() {
            f();
        }
    });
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
struct Fixture {
    config: Config,
    state: Arc<State>,
    store: Store,
    dir: std::path::PathBuf,
}
impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir();
        let dir = root.join(format!("engine-p1-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut config: Config = toml::from_str(
            "username='offline-test'\npassword='unused'\nlisten_port=0\nmax_active_downloads=1",
        )
        .unwrap();
        config.download_dir = dir.join("downloads").to_string_lossy().into_owned();
        config.state_dir = dir.join("state").to_string_lossy().into_owned();
        Self {
            state: Arc::new(initial_state(&config)),
            store: Store::new(&dir.join("state")),
            config,
            dir,
        }
    }
    fn occupy(&self) {
        self.state
            .begin_or_reuse("holder".into(), "holder-peer", "other.flac", 8);
        self.state.claim_slot("holder");
    }
    fn client(&self) -> Client {
        Client::with_settings(ClientSettings::new(
            self.config.username.clone(),
            self.config.password.clone(),
        ))
    }
    fn engine(
        &self,
        capacity: usize,
    ) -> (
        Engine,
        mpsc::Receiver<Queued>,
        mpsc::Receiver<Queued>,
        Client,
    ) {
        let (tx_urgent, urgent) = mpsc::sync_channel(capacity);
        let (tx_normal, normal) = mpsc::sync_channel(capacity);
        let client = self.client();
        (
            Engine {
                tx_urgent,
                tx_normal,
                state: self.state.clone(),
                config: self.config.clone(),
                store: self.store.clone(),
                cancel: client.cancel_handle(),
                client: None,
                live_searches: Default::default(),
                control: Arc::new(WorkerControl::default()),
                worker: Default::default(),
                started_at: Instant::now(),
            },
            urgent,
            normal,
            client,
        )
    }
    fn spawn(
        &self,
        engine: &Engine,
        urgent: mpsc::Receiver<Queued>,
        normal: mpsc::Receiver<Queued>,
        client: Client,
        search_hook: Option<Box<dyn FnMut() -> Result<Vec<SearchHit>, String> + Send>>,
        start_hook: Option<Box<dyn FnMut() + Send>>,
    ) {
        let state = self.state.clone();
        let store = self.store.clone();
        let config = self.config.clone();
        let control = engine.control.clone();
        let worker = std::thread::spawn(move || {
            if let Some(hook) = search_hook {
                set_search_hook(hook as Box<dyn FnMut() -> Result<Vec<SearchHit>, String>>);
            }
            START.with(|hook| *hook.borrow_mut() = start_hook.map(|h| h as Box<dyn FnMut()>));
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
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}
fn queued_best(deadline: Instant) -> (Queued, Caller, mpsc::Receiver<Result<String, String>>) {
    let (reply, rx) = mpsc::channel();
    let mut queued = Queued::new(
        Command::DownloadBest {
            query: "song".into(),
            want_lossless: true,
            avoid: vec![],
            reply,
        },
        Instant::now(),
    );
    queued.request = Request::new(deadline);
    let caller = Caller(queued.request.clone());
    (queued, caller, rx)
}
async fn dispatch_barrier(engine: &Engine) {
    // A real dispatched command after the operation under test proves the
    // worker has completed that operation before shutdown can mask a bug.
    let (reply, rx) = tokio::sync::oneshot::channel();
    engine
        .tx_urgent
        .send(Queued::new(
            Command::Cancel {
                ask: DeferredCancel {
                    id: "missing".into(),
                    user: "none".into(),
                    path: "none".into(),
                    was_queued: false,
                },
                reply,
            },
            Instant::now(),
        ))
        .unwrap();
    assert!(rx.await.unwrap().is_err());
}
fn wait_until(deadline: Instant) {
    // No arbitrary race sleeps: do not release the search/start until the
    // absolute deadline has definitely passed, even on a heavily loaded host.
    std::thread::sleep(deadline.saturating_duration_since(Instant::now()));
    assert!(Instant::now() >= deadline);
}

#[tokio::test]
async fn full_urgent_queue_cannot_lose_shutdown_or_start_pending() {
    let f = Fixture::new();
    f.state
        .begin_or_reuse("pending".into(), "peer", "song.flac", 8);
    f.state
        .push_pending("pending".into(), "peer".into(), "song.flac".into(), 8);
    let (engine, urgent, normal, client) = f.engine(1);
    let (queued, _caller, rx) = queued_best(Instant::now() + Duration::from_secs(10));
    engine.tx_urgent.try_send(queued).unwrap();
    let (ready, wait) = mpsc::channel();
    let (go, gate) = mpsc::channel();
    let control = engine.control.clone();
    let state = f.state.clone();
    let config = f.config.clone();
    let store = f.store.clone();
    let worker = std::thread::spawn(move || {
        ready.send(()).unwrap();
        gate.recv().unwrap();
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
    wait.recv_timeout(Duration::from_secs(5)).unwrap();
    // Poll the actual public shutdown future: flag set, queue remains full,
    // cancellation must not occur before worker termination.
    let shutdown = engine.shutdown();
    tokio::pin!(shutdown);
    assert!(
        tokio::time::timeout(Duration::from_millis(20), &mut shutdown)
            .await
            .is_err()
    );
    assert!(engine.control.check().is_err());
    assert!(!engine.cancel.is_cancelled());
    go.send(()).unwrap();
    shutdown.await.unwrap();
    assert!(engine.cancel.is_cancelled());
    assert!(engine.worker.lock().unwrap().is_none());
    assert!(rx.recv().is_err());
    assert_eq!(f.state.download("pending").unwrap().status, "queued");
    assert_eq!(f.store.load_pending().unwrap().len(), 1);
    assert!(engine
        .download_best("late".into(), true)
        .unwrap_err()
        .contains("остановлен"));
    assert!(engine.search("late".into()).await.is_err());
    assert!(engine
        .download("peer".into(), "late.flac".into(), 8)
        .await
        .is_err());
    assert!(engine.retry("pending".into()).await.is_err());
    assert!(engine.cancel("pending").await.is_err());
}

#[tokio::test]
async fn stale_shutdown_exits_worker_instead_of_acknowledging_discard() {
    let f = Fixture::new();
    f.occupy();
    let (engine, urgent, normal, client) = f.engine(2);
    let (reply, ack) = tokio::sync::oneshot::channel();
    engine
        .tx_urgent
        .send(Queued::new(
            Command::Shutdown { reply },
            Instant::now() - Duration::from_secs(301),
        ))
        .unwrap();
    let (queued, _caller, rx) = queued_best(Instant::now() + Duration::from_secs(10));
    engine.tx_urgent.send(queued).unwrap();
    f.spawn(
        &engine,
        urgent,
        normal,
        client,
        Some(Box::new(|| panic!("search after Shutdown"))),
        None,
    );
    ack.await.unwrap();
    engine.shutdown().await.unwrap(); // JoinHandle, not ack, proves actual exit
    assert!(rx.recv().is_err());
    assert_eq!(f.state.downloads().len(), 1);
}

#[tokio::test]
async fn shutdown_during_search_blocks_start_and_subsequent_commands() {
    let f = Fixture::new();
    f.occupy();
    let (engine, urgent, normal, client) = f.engine(2);
    let (entered, wait) = mpsc::channel();
    let (go, gate) = mpsc::channel();
    f.spawn(
        &engine,
        urgent,
        normal,
        client,
        Some(Box::new(move || {
            entered.send(()).unwrap();
            gate.recv().unwrap();
            Ok(vec![hit()])
        })),
        Some(Box::new(|| panic!("start after stop"))),
    );
    let (queued, caller, rx) = queued_best(Instant::now() + Duration::from_secs(10));
    engine.tx_urgent.send(queued).unwrap();
    wait.recv_timeout(Duration::from_secs(5)).unwrap();
    engine.request_shutdown();
    let (late, _late_caller, late_rx) = queued_best(Instant::now() + Duration::from_secs(10));
    engine.tx_urgent.send(late).unwrap();
    go.send(()).unwrap();
    assert!(caller.wait_sync(rx).unwrap_err().contains("остановлен"));
    engine.shutdown().await.unwrap();
    assert!(late_rx.recv().is_err());
    assert_eq!(f.state.downloads().len(), 1);
    assert!(f.state.pending_snapshot().is_empty());
}

#[tokio::test]
async fn deadline_before_dispatch_does_not_even_search() {
    let f = Fixture::new();
    f.occupy();
    let (engine, urgent, normal, client) = f.engine(1);
    let (queued, _caller, rx) = queued_best(Instant::now() - Duration::from_secs(1));
    engine.tx_urgent.send(queued).unwrap();
    f.spawn(
        &engine,
        urgent,
        normal,
        client,
        Some(Box::new(|| panic!("expired search"))),
        None,
    );
    assert!(rx.recv_timeout(Duration::from_secs(2)).unwrap().is_err());
    engine.shutdown().await.unwrap();
    assert_eq!(f.state.downloads().len(), 1);
}

#[tokio::test]
async fn deadline_after_slow_search_blocks_real_start_even_without_caller_poll() {
    let f = Fixture::new();
    f.occupy();
    let (engine, urgent, normal, client) = f.engine(1);
    let (entered, wait) = mpsc::channel();
    let (go, gate) = mpsc::channel();
    f.spawn(
        &engine,
        urgent,
        normal,
        client,
        Some(Box::new(move || {
            entered.send(()).unwrap();
            gate.recv().unwrap();
            Ok(vec![hit()])
        })),
        Some(Box::new(|| panic!("expired start"))),
    );
    let deadline = Instant::now() + Duration::from_secs(1);
    let (queued, _caller, rx) = queued_best(deadline);
    engine.tx_urgent.send(queued).unwrap();
    wait.recv_timeout(Duration::from_secs(5)).unwrap();
    wait_until(deadline);
    go.send(()).unwrap();
    assert!(rx
        .recv_timeout(Duration::from_secs(2))
        .unwrap()
        .unwrap_err()
        .contains("срок"));
    engine.shutdown().await.unwrap();
    assert_eq!(f.state.downloads().len(), 1);
}

#[tokio::test]
async fn caller_expiration_wins_during_slow_search() {
    let f = Fixture::new();
    f.occupy();
    let (engine, urgent, normal, client) = f.engine(1);
    let (entered, wait) = mpsc::channel();
    let (go, gate) = mpsc::channel();
    f.spawn(
        &engine,
        urgent,
        normal,
        client,
        Some(Box::new(move || {
            entered.send(()).unwrap();
            gate.recv().unwrap();
            Ok(vec![hit()])
        })),
        Some(Box::new(|| panic!("start after caller expiration"))),
    );
    let (queued, caller, rx) = queued_best(Instant::now() + Duration::from_secs(1));
    engine.tx_urgent.send(queued).unwrap();
    wait.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(caller.wait_sync(rx).unwrap_err().contains("срок"));
    go.send(()).unwrap();
    dispatch_barrier(&engine).await;
    engine.shutdown().await.unwrap();
    assert_eq!(f.state.downloads().len(), 1);
}

#[tokio::test]
async fn acceptance_wins_caller_deadline_and_returns_persisted_id() {
    let f = Fixture::new();
    f.occupy();
    let (engine, urgent, normal, client) = f.engine(1);
    let (entered, wait) = mpsc::channel();
    let (go, gate) = mpsc::channel();
    f.spawn(
        &engine,
        urgent,
        normal,
        client,
        Some(Box::new(|| Ok(vec![hit()]))),
        Some(Box::new(move || {
            entered.send(()).unwrap();
            gate.recv().unwrap();
        })),
    );
    let deadline = Instant::now() + Duration::from_secs(1);
    let (queued, caller, rx) = queued_best(deadline);
    engine.tx_urgent.send(queued).unwrap();
    wait.recv_timeout(Duration::from_secs(5)).unwrap();
    wait_until(deadline);
    assert!(!caller.0.expire(), "acceptance has already won atomically");
    let waiter = std::thread::spawn(move || caller.wait_sync(rx));
    go.send(()).unwrap();
    let id = waiter.join().unwrap().unwrap();
    assert_eq!(f.state.download(&id).unwrap().status, "queued");
    assert!(f.store.load().unwrap().iter().any(|r| r.id == id));
    assert_eq!(f.store.load_pending().unwrap()[0].0, id);
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn auto_pick_persists_audio_attribs_in_record() {
    let f = Fixture::new();
    f.occupy();
    let (engine, urgent, normal, client) = f.engine(1);
    let rich = SearchHit {
        user: "candidate".into(),
        path: "song.flac".into(),
        size: 8,
        free_slot: true,
        speed: Some(1),
        attribs: AudioAttribs {
            bitrate: Some(1028),
            duration: Some(268),
            vbr: Some(false),
            sample_rate: Some(44_100),
            bit_depth: Some(16),
        },
        queue_length: 0,
        locked_file_count: 0,
    };
    f.spawn(
        &engine,
        urgent,
        normal,
        client,
        Some(Box::new(move || Ok(vec![rich.clone()]))),
        None,
    );
    let id = engine.download_best("song".into(), true).unwrap();
    let record = f.state.download(&id).unwrap();
    assert_eq!(record.status, "queued");
    assert_eq!(
        record.attribs,
        AudioAttribs {
            bitrate: Some(1028),
            duration: Some(268),
            vbr: Some(false),
            sample_rate: Some(44_100),
            bit_depth: Some(16),
        }
    );
    let saved = f.store.load().unwrap();
    let persisted = saved.iter().find(|r| r.id == id).unwrap();
    assert_eq!(persisted.attribs.duration, Some(268));
    assert_eq!(persisted.attribs.bitrate, Some(1028));
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn auto_pick_skips_banned_and_failing_peers_for_reliable_history() {
    let f = Fixture::new();
    f.occupy();
    f.state.set_peer_ban("banned", true, Some("test"));
    f.state.record_peer_failure("failing", true, Some("битый"));
    f.state.record_peer_success("reliable", 2_000_000.0, 8);
    f.state.record_peer_success("reliable", 2_000_000.0, 8);
    let (engine, urgent, normal, client) = f.engine(1);
    let mut banned = hit();
    banned.user = "banned".into();
    banned.speed = Some(9_000_000);
    let mut failing = hit();
    failing.user = "failing".into();
    failing.speed = Some(8_000_000);
    let mut reliable = hit();
    reliable.user = "reliable".into();
    reliable.speed = Some(1_000_000);
    f.spawn(
        &engine,
        urgent,
        normal,
        client,
        Some(Box::new(move || {
            Ok(vec![banned.clone(), failing.clone(), reliable.clone()])
        })),
        None,
    );
    let id = engine.download_best("song".into(), true).unwrap();
    let record = f.state.download(&id).unwrap();
    assert_eq!(record.user, "reliable");
    assert_eq!(record.status, "queued");
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn async_caller_acceptance_waits_for_actual_result_after_deadline() {
    let deadline = Instant::now() + Duration::from_millis(20);
    let caller = Caller(Request::new(deadline));
    let control = WorkerControl::default();
    let operation = Operation {
        control: &control,
        request: Some(&caller.0),
    };
    drop(operation.accept().unwrap());
    let (reply, rx) = tokio::sync::oneshot::channel();
    wait_until(deadline);
    let wait = caller.wait(rx);
    tokio::pin!(wait);
    assert!(tokio::time::timeout(Duration::from_millis(20), &mut wait)
        .await
        .is_err());
    reply.send(Ok("actual-id")).unwrap();
    assert_eq!(wait.await.unwrap(), "actual-id");
}

#[tokio::test]
async fn dropped_async_caller_expires_before_worker_side_effects() {
    let f = Fixture::new();
    f.occupy();
    let (engine, urgent, normal, client) = f.engine(1);
    // Poll and cancel the actual public future before any worker can accept.
    assert!(tokio::time::timeout(
        Duration::from_millis(10),
        engine.download("candidate".into(), "song.flac".into(), 8)
    )
    .await
    .is_err());
    f.spawn(
        &engine,
        urgent,
        normal,
        client,
        None,
        Some(Box::new(|| panic!("start after dropped caller"))),
    );
    dispatch_barrier(&engine).await;
    engine.shutdown().await.unwrap();
    assert_eq!(f.state.downloads().len(), 1);
}

#[tokio::test]
async fn shutdown_timeout_is_explicit_and_does_not_cancel_live_worker() {
    let f = Fixture::new();
    let (engine, urgent, normal, client) = f.engine(1);
    let (go, gate) = mpsc::channel();
    let control = engine.control.clone();
    let state = f.state.clone();
    let store = f.store.clone();
    let config = f.config.clone();
    let worker = std::thread::spawn(move || {
        gate.recv().unwrap();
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
    let error = engine
        .shutdown_until(tokio::time::Instant::now())
        .await
        .unwrap_err();
    assert!(error.contains("ещё работает"));
    assert!(!engine.cancel.is_cancelled());
    assert!(engine.worker.lock().unwrap().is_some());
    go.send(()).unwrap();
    engine.shutdown().await.unwrap();
    assert!(engine.cancel.is_cancelled());
}

#[test]
fn expiration_and_actual_start_admission_are_atomic_under_race() {
    use std::sync::Barrier;
    for _ in 0..32 {
        let f = Fixture::new();
        f.occupy();
        let request = Request::new(Instant::now() + Duration::from_secs(10));
        let gate = Arc::new(Barrier::new(3));
        let worker_request = request.clone();
        let worker_gate = gate.clone();
        let state = f.state.clone();
        let config = f.config.clone();
        let store = f.store.clone();
        let client = f.client();
        let worker = std::thread::spawn(move || {
            let control = WorkerControl::default();
            let operation = Operation {
                control: &control,
                request: Some(&worker_request),
            };
            worker_gate.wait();
            start_download(
                &client,
                &state,
                &store,
                &config,
                "candidate",
                "song.flac",
                8,
                AudioAttribs::default(),
                None,
                None,
                false,
                &operation,
            )
        });
        let expire_gate = gate.clone();
        let expire = std::thread::spawn(move || {
            expire_gate.wait();
            request.expire()
        });
        gate.wait();
        let expired = expire.join().unwrap();
        let result = worker.join().unwrap();
        if expired {
            assert!(result.is_err());
            assert_eq!(f.state.downloads().len(), 1);
            assert!(f.state.pending_snapshot().is_empty());
        } else {
            let id = result.unwrap();
            assert_eq!(f.state.download(&id).unwrap().status, "queued");
            assert_eq!(f.store.load_pending().unwrap()[0].0, id);
        }
    }
}

#[test]
fn shutdown_at_final_start_barrier_never_calls_vendor_download() {
    let f = Fixture::new();
    let client = f.client();
    let control = Arc::new(WorkerControl::default());
    let stop = control.clone();
    START.with(|hook| *hook.borrow_mut() = Some(Box::new(move || stop.stop())));
    let operation = Operation {
        control: &control,
        request: None,
    };
    let result = start_download(
        &client,
        &f.state,
        &f.store,
        &f.config,
        "candidate",
        "song.flac",
        8,
        AudioAttribs::default(),
        None,
        None,
        false,
        &operation,
    );
    START.with(|hook| *hook.borrow_mut() = None);
    assert!(result.unwrap_err().contains("остановлен"));
    assert!(client.get_all_downloads().is_empty());
    let records = f.state.downloads();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].status, "failed");
}

#[test]
fn pump_restores_pending_if_shutdown_wins_at_final_start_barrier() {
    let f = Fixture::new();
    let client = f.client();
    f.state
        .begin_or_reuse("pending".into(), "peer", "song.flac", 8);
    f.state
        .push_pending("pending".into(), "peer".into(), "song.flac".into(), 8);
    let control = Arc::new(WorkerControl::default());
    let stop = control.clone();
    START.with(|hook| *hook.borrow_mut() = Some(Box::new(move || stop.stop())));
    let operation = Operation {
        control: &control,
        request: None,
    };
    pump_queue(&client, &f.state, &f.store, &f.config, &operation);
    START.with(|hook| *hook.borrow_mut() = None);
    assert!(client.get_all_downloads().is_empty());
    assert_eq!(f.state.download("pending").unwrap().status, "queued");
    assert_eq!(f.store.load_pending().unwrap()[0].0, "pending");
}

#[tokio::test]
async fn retry_slow_search_cannot_start_after_absolute_deadline() {
    let f = Fixture::new();
    f.state
        .begin_or_reuse("failed".into(), "old-peer", "song.flac", 8);
    f.state
        .update_download("failed", |r| r.status = "failed".into());
    let (engine, urgent, normal, client) = f.engine(1);
    let (entered, wait) = mpsc::channel();
    let (go, gate) = mpsc::channel();
    f.spawn(
        &engine,
        urgent,
        normal,
        client,
        Some(Box::new(move || {
            entered.send(()).unwrap();
            gate.recv().unwrap();
            Ok(vec![hit()])
        })),
        Some(Box::new(|| panic!("retry start after expiration"))),
    );
    let (reply, rx) = tokio::sync::oneshot::channel();
    let mut queued = Queued::new(
        Command::Retry {
            id: "failed".into(),
            reply,
        },
        Instant::now(),
    );
    queued.request = Request::new(Instant::now() + Duration::from_secs(1));
    let caller = Caller(queued.request.clone());
    engine.tx_urgent.send(queued).unwrap();
    wait.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(caller.wait(rx).await.unwrap_err().contains("срок"));
    go.send(()).unwrap();
    dispatch_barrier(&engine).await;
    engine.shutdown().await.unwrap();
    assert_eq!(f.state.downloads().len(), 1);
    assert_eq!(f.state.download("failed").unwrap().status, "failed");
}

#[test]
fn peer_speed_is_bytes_per_second_not_kilobits() {
    // A typical peer: 2.5 MB/s stays 2.5 MB/s (it was multiplied by 125 before).
    assert_eq!(peer_speed_bytes(2_500_000), Some(2_500_000));
    // Fast peers (> 10 MB/s) are real and must not be dropped as implausible.
    assert_eq!(peer_speed_bytes(40_000_000), Some(40_000_000));
    // 0 means the peer did not report a speed.
    assert_eq!(peer_speed_bytes(0), None);
    // Values above 10 Gbit/s are garbage and stay hidden.
    assert_eq!(peer_speed_bytes(u32::MAX), None);
}

#[test]
fn duration_outliers_are_vetoed_when_most_peers_agree() {
    let mk = |user: &str,
              duration: Option<u32>,
              sample_rate: Option<u32>,
              bit_depth: Option<u32>| SearchHit {
        user: user.into(),
        path: "shared/song.flac".into(),
        size: 100,
        free_slot: true,
        speed: Some(1_000_000),
        attribs: crate::state::AudioAttribs {
            duration,
            sample_rate,
            bit_depth,
            ..Default::default()
        },
        queue_length: 0,
        locked_file_count: 0,
    };
    // Три пира согласны (200 с), один — live-версия на 420 с. Медиана 200.
    let hits = vec![
        mk("a", Some(200), Some(44_100), Some(16)),
        mk("b", Some(201), Some(44_100), Some(16)),
        mk("c", Some(199), Some(44_100), Some(16)),
        mk("live", Some(420), Some(44_100), Some(16)),
    ];
    let kept = veto_duration_outliers(hits);
    assert_eq!(kept.len(), 3);
    assert!(kept.iter().all(|h| h.user != "live"));

    // Неизвестная длительность не отсеивается: «нет данных» != «другая версия».
    let hits = vec![
        mk("a", Some(200), None, None),
        mk("b", Some(200), None, None),
        mk("c", Some(200), None, None),
        mk("unknown", None, None, None),
        mk("cut", Some(150), None, None),
    ];
    let kept = veto_duration_outliers(hits);
    assert_eq!(kept.len(), 4);
    assert!(kept.iter().any(|h| h.user == "unknown"));
    assert!(kept.iter().all(|h| h.user != "cut"));
}

#[test]
fn duration_outliers_are_vetoed_within_each_track_not_across_a_broad_query() {
    let mk = |user: &str, path: &str, duration: u32| SearchHit {
        user: user.into(),
        path: path.into(),
        size: 100,
        free_slot: true,
        speed: Some(1_000_000),
        attribs: crate::state::AudioAttribs {
            duration: Some(duration),
            sample_rate: Some(44_100),
            bit_depth: Some(16),
            ..Default::default()
        },
        queue_length: 0,
        locked_file_count: 0,
    };
    // Широкий запрос «Korn»: два разных трека с разной длительностью.
    // Общая медиана (≈300 с) отсеяла бы оба; внутри трека каждый остаётся.
    let hits = vec![
        mk("a1", "shared\\Korn\\01 - Blind.flac", 200),
        mk("a2", "shared\\Korn\\01 - Blind.flac", 201),
        mk("a3", "shared\\Korn\\01 - Blind.flac", 199),
        mk("b1", "shared\\Korn\\02 - Clown.flac", 420),
        mk("b2", "shared\\Korn\\02 - Clown.flac", 421),
        mk("b3", "shared\\Korn\\02 - Clown.flac", 419),
        mk("live", "shared\\Korn\\01 - Blind.flac", 500),
    ];
    let kept = veto_duration_outliers(hits);
    assert_eq!(
        kept.len(),
        6,
        "both tracks survive, only the outlier is gone"
    );
    assert!(kept.iter().all(|h| h.user != "live"));
    assert!(kept.iter().any(|h| h.user == "a1"));
    assert!(kept.iter().any(|h| h.user == "b1"));
}

#[test]
fn cd_quality_is_preferred_over_hires() {
    let attribs = crate::state::AudioAttribs::default();
    assert!(
        attribs.is_cd_quality(),
        "неизвестные атрибуты = CD-качество"
    );
    let cd = crate::state::AudioAttribs {
        sample_rate: Some(44_100),
        bit_depth: Some(16),
        ..Default::default()
    };
    let hires = crate::state::AudioAttribs {
        sample_rate: Some(96_000),
        bit_depth: Some(24),
        ..Default::default()
    };
    assert!(cd.is_cd_quality());
    assert!(!hires.is_cd_quality());
}

fn webhook_receiver() -> (String, mpsc::Receiver<String>, std::thread::JoinHandle<()>) {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = mpsc::channel();
    let receiver = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let mut request = String::new();
                    let mut body_len: Option<usize> = None;
                    let mut buf = [0u8; 2048];
                    loop {
                        let read = match stream.read(&mut buf) {
                            Ok(0) => break,
                            Ok(read) => read,
                            Err(_) => break,
                        };
                        request.push_str(&String::from_utf8_lossy(&buf[..read]));
                        if let Some((head, body)) = request.split_once("\r\n\r\n") {
                            let len = *body_len.get_or_insert_with(|| {
                                head.lines()
                                    .find_map(|line| {
                                        let (name, value) = line.split_once(':')?;
                                        if name.eq_ignore_ascii_case("content-length") {
                                            value.trim().parse::<usize>().ok()
                                        } else {
                                            None
                                        }
                                    })
                                    .unwrap_or(0)
                            });
                            if body.len() >= len {
                                break;
                            }
                        }
                    }
                    let _ = stream.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                    let _ = tx.send(request);
                    return;
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    if Instant::now() >= deadline {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => return,
            }
        }
    });
    (format!("http://{addr}/hook"), rx, receiver)
}

#[test]
fn queued_start_failure_sends_failed_webhook_and_marks_record_failed() {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = mpsc::channel();
    let receiver = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let mut request = String::new();
                    let mut body_len: Option<usize> = None;
                    let mut buf = [0u8; 2048];
                    loop {
                        let read = match stream.read(&mut buf) {
                            Ok(0) => break,
                            Ok(read) => read,
                            Err(_) => break,
                        };
                        request.push_str(&String::from_utf8_lossy(&buf[..read]));
                        if let Some((head, body)) = request.split_once("\r\n\r\n") {
                            let len = *body_len.get_or_insert_with(|| {
                                head.lines()
                                    .find_map(|line| {
                                        let (name, value) = line.split_once(':')?;
                                        if name.eq_ignore_ascii_case("content-length") {
                                            value.trim().parse::<usize>().ok()
                                        } else {
                                            None
                                        }
                                    })
                                    .unwrap_or(0)
                            });
                            if body.len() >= len {
                                break;
                            }
                        }
                    }
                    let _ = stream.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                    let _ = tx.send(request);
                    return;
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    if Instant::now() >= deadline {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => return,
            }
        }
    });

    let mut f = Fixture::new();
    f.config.webhook_urls = vec![format!("http://{addr}/hook")];
    f.state
        .begin_or_reuse("queued-fail".into(), "peer", "song.flac", 8);
    f.state
        .push_pending("queued-fail".into(), "peer".into(), "song.flac".into(), 8);
    // A regular file where the download directory should be makes the queued
    // start fail deterministically, before any watcher exists.
    std::fs::write(&f.config.download_dir, b"not a directory").unwrap();
    let client = f.client();
    let control = WorkerControl::default();
    let operation = Operation {
        control: &control,
        request: None,
    };
    pump_queue(&client, &f.state, &f.store, &f.config, &operation);

    let record = f.state.download("queued-fail").unwrap();
    assert_eq!(record.status, "failed");
    assert!(record
        .error
        .as_deref()
        .is_some_and(|error| error.contains("каталог загрузок")));
    let request = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("failed queued start must deliver a webhook");
    receiver.join().unwrap();
    assert!(request.starts_with("POST /hook HTTP/1.1"), "{request}");
    assert!(
        request.contains("\"event\":\"download_finished\""),
        "{request}"
    );
    assert!(request.contains("\"status\":\"failed\""), "{request}");
    assert!(request.contains("\"id\":\"queued-fail\""), "{request}");
}

#[test]
fn cancelling_queued_or_paused_download_sends_cancelled_webhook() {
    for paused in [false, true] {
        let (url, rx, receiver) = webhook_receiver();
        let mut f = Fixture::new();
        f.config.webhook_urls = vec![url];
        let id = if paused {
            "paused-cancel"
        } else {
            "queued-cancel"
        };
        f.state.begin_or_reuse(id.into(), "peer", "song.flac", 8);
        if paused {
            assert!(matches!(
                f.state.pause_download(id),
                PauseOutcome::Paused { was_running: false }
            ));
        } else {
            f.state
                .push_pending(id.into(), "peer".into(), "song.flac".into(), 8);
        }
        let ask = DeferredCancel {
            user: "peer".into(),
            path: "song.flac".into(),
            id: id.into(),
            was_queued: !paused,
        };
        let client = f.client();
        cancel_download(&client, &f.state, &f.store, &f.config, &ask).expect("cancel must succeed");
        assert_eq!(f.state.download(id).unwrap().status, "cancelled");
        let request = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("queued/paused cancel must deliver a cancelled webhook");
        receiver.join().unwrap();
        assert!(
            request.contains("\"status\":\"cancelled\""),
            "paused={paused}: {request}"
        );
        assert!(
            request.contains(&format!("\"id\":\"{id}\"")),
            "paused={paused}: {request}"
        );
    }
}

/// Приёмник, отвечающий заданными кодами по порядку: так проверяется повтор
/// после 5xx (`webhook_attempts`).
fn webhook_receiver_with_codes(
    codes: &[u16],
) -> (String, mpsc::Receiver<String>, std::thread::JoinHandle<()>) {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = mpsc::channel();
    let codes = codes.to_vec();
    let receiver = std::thread::spawn(move || {
        for code in codes {
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut accepted = None;
            while Instant::now() < deadline {
                match listener.accept() {
                    Ok((stream, _)) => {
                        accepted = Some(stream);
                        break;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => return,
                }
            }
            let Some(mut stream) = accepted else {
                return;
            };
            let _ = stream.set_nonblocking(false);
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let mut request = String::new();
            let mut body_len: Option<usize> = None;
            let mut buf = [0u8; 2048];
            loop {
                let read = match stream.read(&mut buf) {
                    Ok(0) => break,
                    Ok(read) => read,
                    Err(_) => break,
                };
                request.push_str(&String::from_utf8_lossy(&buf[..read]));
                if let Some((head, body)) = request.split_once("\r\n\r\n") {
                    let len = *body_len.get_or_insert_with(|| {
                        head.lines()
                            .find_map(|line| {
                                let (name, value) = line.split_once(':')?;
                                if name.eq_ignore_ascii_case("content-length") {
                                    value.trim().parse::<usize>().ok()
                                } else {
                                    None
                                }
                            })
                            .unwrap_or(0)
                    });
                    if body.len() >= len {
                        break;
                    }
                }
            }
            let reason = if (200..300).contains(&code) {
                "OK"
            } else {
                "Service Unavailable"
            };
            let _ = stream.write_all(
                format!(
                    "HTTP/1.1 {code} {reason}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                )
                .as_bytes(),
            );
            let _ = tx.send(request);
        }
    });
    (format!("http://{addr}/hook"), rx, receiver)
}

/// Дождаться первой записи журнала доставок: потоки доставки отдельные, и
/// тест обязан увидеть итог, а не гонку с ним.
fn wait_for_webhook_journal(state: &State, within: Duration) -> Vec<crate::state::WebhookDelivery> {
    let started = Instant::now();
    loop {
        let entries = state.webhooks.entries();
        if !entries.is_empty() || started.elapsed() >= within {
            return entries;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Отменить загрузку, которая стоит в очереди: этот путь точно шлёт webhook.
fn cancel_queued(f: &Fixture, id: &str) {
    let ask = DeferredCancel {
        user: "peer".into(),
        path: "song.flac".into(),
        id: id.into(),
        was_queued: true,
    };
    let client = f.client();
    cancel_download(&client, &f.state, &f.store, &f.config, &ask).expect("cancel must succeed");
}

#[test]
fn webhook_retries_a_5xx_and_the_journal_shows_the_delivery() {
    let (url, rx, receiver) = webhook_receiver_with_codes(&[503, 200]);
    let mut f = Fixture::new();
    f.config.webhook_urls = vec![url];
    f.config.webhook_attempts = 2;
    f.state
        .begin_or_reuse("retry-hook".into(), "peer", "song.flac", 8);
    f.state
        .push_pending("retry-hook".into(), "peer".into(), "song.flac".into(), 8);
    cancel_queued(&f, "retry-hook");

    let first = rx
        .recv_timeout(Duration::from_secs(10))
        .expect("первая попытка обязана дойти");
    let second = rx
        .recv_timeout(Duration::from_secs(10))
        .expect("повтор после 503 обязан дойти");
    receiver.join().unwrap();
    assert!(first.contains("\"status\":\"cancelled\""), "{first}");
    assert_eq!(first, second, "повтор отправляет тот же payload");

    let entries = wait_for_webhook_journal(&f.state, Duration::from_secs(5));
    assert_eq!(entries.len(), 1, "одна доставка — одна строка журнала");
    let delivery = &entries[0];
    assert!(delivery.ok, "503 затем 200 — доставлено: {delivery:?}");
    assert_eq!(delivery.attempts, 2, "код 503 не считается доставкой");
    assert_eq!(delivery.http_code, 200);
    assert_eq!(delivery.status, "cancelled");
    assert_eq!(delivery.download_id, "retry-hook");
    assert_eq!(f.state.webhooks.counters(), (1, 0));
}

#[test]
fn webhook_event_filter_leaves_unconfigured_outcomes_undelivered() {
    let (url, rx, receiver) = webhook_receiver();
    let mut f = Fixture::new();
    f.config.webhook_urls = vec![url];
    f.config.webhook_events = vec!["failed".to_owned()];
    f.state
        .begin_or_reuse("filtered-hook".into(), "peer", "song.flac", 8);
    f.state
        .push_pending("filtered-hook".into(), "peer".into(), "song.flac".into(), 8);
    cancel_queued(&f, "filtered-hook");

    assert!(
        rx.recv_timeout(Duration::from_millis(500)).is_err(),
        "cancelled не подписан — приёмник не должен получить запрос"
    );
    drop(receiver);
    assert!(
        f.state.webhooks.entries().is_empty(),
        "не отправляли — журнал пуст, а не «доставка не удалась»"
    );
}

#[test]
fn webhook_token_rides_as_a_header() {
    let (url, rx, receiver) = webhook_receiver();
    let mut f = Fixture::new();
    f.config.webhook_urls = vec![url];
    f.config.webhook_token = "receiver-secret".to_owned();
    f.state
        .begin_or_reuse("token-hook".into(), "peer", "song.flac", 8);
    f.state
        .push_pending("token-hook".into(), "peer".into(), "song.flac".into(), 8);
    cancel_queued(&f, "token-hook");

    let request = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("webhook обязан дойти");
    receiver.join().unwrap();
    assert!(
        request.contains("X-Slskrd-Token: receiver-secret"),
        "{request}"
    );
    assert!(request.contains("\"status\":\"cancelled\""), "{request}");
}

#[test]
fn unreachable_receiver_is_journaled_as_failure() {
    // Порт, который точно никто не слушает: биндим и сразу закрываем.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let mut f = Fixture::new();
    f.config.webhook_urls = vec![format!("http://{addr}/hook")];
    f.config.webhook_attempts = 1;
    f.state
        .begin_or_reuse("dead-hook".into(), "peer", "song.flac", 8);
    f.state
        .push_pending("dead-hook".into(), "peer".into(), "song.flac".into(), 8);
    cancel_queued(&f, "dead-hook");

    let entries = wait_for_webhook_journal(&f.state, Duration::from_secs(5));
    assert_eq!(entries.len(), 1, "провал доставки тоже строка журнала");
    assert!(!entries[0].ok);
    assert_eq!(entries[0].http_code, 0, "соединение не дошло");
    assert_eq!(f.state.webhooks.counters(), (1, 1));
}

fn live_shared_for_test() -> LiveSearchShared {
    LiveSearchShared {
        query: "song".into(),
        hits: Arc::new(std::sync::Mutex::new(Vec::new())),
        done: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        error: Arc::new(std::sync::Mutex::new(None)),
        cancel: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        deadline: std::time::Instant::now() + Duration::from_secs(30),
    }
}

#[test]
fn live_search_final_result_is_not_duplicated_by_a_late_poller() {
    let first = hit();
    let mut second = hit();
    second.user = "second-peer".into();
    second.path = "second.flac".into();

    let shared = live_shared_for_test();
    assert!(
        append_live_hits(&shared, vec![first.clone()]),
        "poller appends before the final result"
    );
    publish_live_result(&shared, Ok(vec![first.clone(), second.clone()]));
    let hits = shared
        .hits
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    assert_eq!(hits.len(), 2);
    assert!(shared.done.load(std::sync::atomic::Ordering::Acquire));
    assert!(
        !append_live_hits(&shared, vec![first.clone(), second.clone()]),
        "poller must not append after done is published"
    );
    let hits = shared
        .hits
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0].user, "candidate");
    assert_eq!(hits[1].user, "second-peer");

    // Race both operations with a barrier many times: either the poller appends
    // before the final publish (which replaces the list), or it sees `done`
    // under the hits lock and refuses. The final list must stay exact.
    for _ in 0..100 {
        let shared = live_shared_for_test();
        let final_hits = vec![first.clone(), second.clone()];
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let poller_shared = shared.clone();
        let poller_barrier = barrier.clone();
        let poller_hits = final_hits.clone();
        let poller = std::thread::spawn(move || {
            poller_barrier.wait();
            let _ = append_live_hits(&poller_shared, poller_hits);
        });
        barrier.wait();
        publish_live_result(&shared, Ok(final_hits));
        poller.join().unwrap();
        let hits = shared
            .hits
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        assert_eq!(hits.len(), 2, "late poller duplicated the final result");
        assert_eq!(hits[0].user, "candidate");
        assert_eq!(hits[1].user, "second-peer");
    }

    let error_shared = live_shared_for_test();
    publish_live_result(&error_shared, Err("no session".into()));
    assert!(error_shared.done.load(std::sync::atomic::Ordering::Acquire));
    let error = error_shared
        .error
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    assert_eq!(error.as_deref(), Some("search: no session"));
}

#[test]
fn live_searches_are_bounded_and_release_slots_on_drop() {
    let f = Fixture::new();
    let (mut engine, _urgent, _normal, _client) = f.engine(4);
    engine.client = Some(Arc::new(std::sync::RwLock::new(f.client())));
    let timeout = Some(Duration::from_millis(10));
    let mut live = Vec::new();
    for _ in 0..MAX_LIVE_SEARCHES {
        live.push(
            engine
                .start_live_search("song".into(), timeout)
                .expect("slot below the limit"),
        );
    }
    assert!(matches!(
        engine.start_live_search("song".into(), timeout),
        Err(LiveSearchStartError::TooMany { limit }) if limit == MAX_LIVE_SEARCHES
    ));
    live.pop();
    let one = engine
        .start_live_search("song".into(), timeout)
        .expect("dropped SSE handle must release its slot");
    drop(one);
    drop(live);
    assert_eq!(
        engine
            .live_searches
            .load(std::sync::atomic::Ordering::Acquire),
        0
    );
}

#[test]
fn webhook_connect_timeout_bounds_unreachable_address() {
    let started = Instant::now();
    let result = connect_http_stream("192.0.2.1:81", Duration::from_millis(200));
    let elapsed = started.elapsed();
    assert!(result.is_err(), "unreachable address must fail");
    assert!(
        elapsed < Duration::from_secs(2),
        "connect must obey its timeout, took {elapsed:?}"
    );

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let stream = connect_http_stream(&addr, Duration::from_secs(1))
        .expect("local listener must be reachable");
    drop(stream);
    drop(listener);
}

fn search_result(
    user: &str,
    files: Vec<soulseek_rs::File>,
    locked: Vec<soulseek_rs::File>,
) -> SearchResult {
    SearchResult {
        token: 7,
        files,
        slots: 1,
        speed: 2_000,
        username: user.into(),
        queue_length: 5,
        locked_files: locked,
    }
}

fn search_file(name: &str) -> soulseek_rs::File {
    soulseek_rs::File {
        username: "peer_locked".into(),
        name: name.into(),
        size: 1234,
        attribs: Default::default(),
    }
}

#[test]
fn convert_response_reports_peer_with_only_locked_files() {
    let converted = convert_response(search_result(
        "peer_locked",
        vec![],
        vec![
            search_file("private\\01.flac"),
            search_file("private\\02.flac"),
        ],
    ));
    assert!(converted.hits.is_empty());
    let peer = converted
        .locked_peer
        .expect("peer with only locked files must be reported to /api/v0");
    assert_eq!(peer.user, "peer_locked");
    assert_eq!(peer.locked_file_count, 2);
    assert_eq!(peer.queue_length, 5);
    assert!(peer.free_slot, "slots=1 means a free upload slot");
    assert_eq!(peer.speed, Some(2_000), "speed is already bytes/s");
}

#[test]
fn convert_response_keeps_peer_metadata_on_audio_hits() {
    let converted = convert_response(search_result(
        "peer_locked",
        vec![search_file("music\\song.flac")],
        vec![search_file("private\\01.flac")],
    ));
    assert_eq!(converted.hits.len(), 1);
    assert_eq!(converted.hits[0].queue_length, 5);
    assert_eq!(converted.hits[0].locked_file_count, 1);
    assert!(
        converted.locked_peer.is_none(),
        "a peer with audio hits is grouped from its hits, not as locked-only"
    );
}

#[test]
fn merge_locked_peer_takes_the_maximum_of_duplicate_replies() {
    let mut peers = Vec::new();
    merge_locked_peer(
        &mut peers,
        SearchLockedPeer {
            user: "peer_locked".into(),
            free_slot: false,
            speed: Some(100),
            queue_length: 2,
            locked_file_count: 1,
        },
    );
    merge_locked_peer(
        &mut peers,
        SearchLockedPeer {
            user: "peer_locked".into(),
            free_slot: true,
            speed: Some(300),
            queue_length: 9,
            locked_file_count: 4,
        },
    );
    assert_eq!(peers.len(), 1);
    assert!(peers[0].free_slot);
    assert_eq!(peers[0].speed, Some(300));
    assert_eq!(peers[0].queue_length, 9);
    assert_eq!(peers[0].locked_file_count, 4);
}

/// ⛔ `done` выставляет поток раннера. Если он упал, флаг не встанет никогда, и SSE
/// висел бы вечно, держа слот живых поисков. Абсолютный дедлайн закрывает стрим.
#[test]
fn a_live_search_expires_without_its_runner() {
    // Раннер не запускаем вовсе — это и есть «упал, не выставив done».
    let live = LiveSearch::with_deadline(
        "query".to_owned(),
        std::time::Instant::now() + Duration::from_millis(50),
    );
    assert!(!live.expired(), "до дедлайна поиск ещё живой");
    std::thread::sleep(Duration::from_millis(90));
    assert!(live.expired(), "после дедлайна стрим обязан закрыться");
    let (_, done, _) = live.snapshot();
    assert!(
        !done,
        "дедлайн не подменяет флаг `done` — стрим закрывает потребитель"
    );
}

/// ⛔ Событие сначала ложится на диск, и только успешная доставка его вычёркивает:
/// рестарт между исходом и отправкой раньше терял событие навсегда.
#[test]
fn a_failed_webhook_stays_in_the_outbox() {
    use std::io::{Read, Write};

    fn receiver(code: &'static str) -> (String, std::thread::JoinHandle<()>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0u8; 8192];
            let _ = stream.read(&mut request);
            let response = format!("HTTP/1.1 {code} X\r\nContent-Length: 0\r\n\r\n");
            let _ = stream.write_all(response.as_bytes());
        });
        (format!("http://{address}/hook"), handle)
    }

    fn record() -> DownloadRecord {
        DownloadRecord {
            id: "dl-webhook".to_owned(),
            user: "peer".to_owned(),
            remote_path: "music/a.flac".to_owned(),
            size: 8,
            expected_size: 8,
            transfer_size: Some(8),
            status: "failed".to_owned(),
            priority: 5,
            bytes_downloaded: 0,
            local_path: None,
            error: Some("провал".to_owned()),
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

    fn wait_empty(outbox: &crate::webhook_outbox::WebhookOutbox) -> bool {
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if outbox.is_empty() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }

    let dir = std::env::temp_dir().join(format!("outbox-wire-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();

    // Приёмник ответил 2xx — событие вычёркивается.
    let (url, server) = receiver("200 OK");
    let outbox = std::sync::Arc::new(crate::webhook_outbox::WebhookOutbox::load(
        dir.to_str().unwrap(),
    ));
    let webhooks = crate::config::WebhookConfig {
        urls: vec![url],
        events: Vec::new(),
        attempts: 1,
        token: String::new(),
    };
    dispatch_webhooks(
        std::sync::Arc::new(crate::state::WebhookJournal::default()),
        &outbox,
        &webhooks,
        &record(),
    );
    server.join().unwrap();
    assert!(
        wait_empty(&outbox),
        "доставленное событие обязано исчезнуть из очереди"
    );

    // Приёмник ответил 5xx — событие остаётся и переживёт рестарт.
    let (url, server) = receiver("500 Boom");
    let webhooks = crate::config::WebhookConfig {
        urls: vec![url],
        events: Vec::new(),
        attempts: 1,
        token: String::new(),
    };
    dispatch_webhooks(
        std::sync::Arc::new(crate::state::WebhookJournal::default()),
        &outbox,
        &webhooks,
        &record(),
    );
    server.join().unwrap();
    // Не ждём «пусто»: наоборот, событие должно остаться.
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(outbox.len(), 1, "недоставленное остаётся в очереди");
    assert_eq!(
        crate::webhook_outbox::WebhookOutbox::load(dir.to_str().unwrap()).len(),
        1,
        "и переживает рестарт"
    );

    std::fs::remove_dir_all(&dir).unwrap();
}

/// ⛔ Заказ папки растянут по виткам: один старт файла за шаг. Раньше весь альбом
/// запускался внутри одного витка и держал очередь загрузок, проверку зависаний и
/// отмены на всё время заказа.
#[test]
fn folder_order_starts_one_file_per_step() {
    fn file(name: &str) -> FolderFile {
        FolderFile {
            name: name.to_owned(),
            size: 8,
            bitrate_kbps: None,
            duration_seconds: None,
            vbr: None,
            bit_depth: None,
            sample_rate_hz: None,
        }
    }

    let f = Fixture::new();
    let client = f.client();
    let control = Arc::new(WorkerControl::default());
    let listing = FolderEntry {
        name: "Album".to_owned(),
        files: vec![file("a.flac"), file("b.flac"), file("c.flac")],
    };
    let (reply, mut answers) = tokio::sync::oneshot::channel();
    let mut job = FolderJob::new("peer".to_owned(), "Album".to_owned(), listing, reply);

    // Три файла — три шага, и только четвёртый закрывает заказ.
    for expected in 1..=3 {
        assert!(
            !job.step(&client, &f.state, &f.store, &f.config, &control),
            "шаг {expected} не должен закрывать заказ"
        );
        assert_eq!(job.order.audio_files, expected, "за шаг — ровно один файл");
    }
    // До последнего шага ответа нет: клиент не должен получить итог раньше
    // времени (иначе он считает заказ завершённым, пока файлы ещё стартуют).
    assert!(
        answers.try_recv().is_err(),
        "ответ не должен уходить до последнего файла"
    );
    assert!(
        job.step(&client, &f.state, &f.store, &f.config, &control),
        "после последнего файла заказ закрывается"
    );
    let result = answers.try_recv().expect("ответ обязан уйти");
    // Исход зависит от вендора (офлайн он может и принять в очередь), важно, что
    // все три файла учтены РОВНО по разу.
    let order = match result {
        Ok(order) => order,
        Err(_) => job.order.clone(),
    };
    assert_eq!(order.audio_files, 3);
    assert_eq!(
        order.ordered + order.already_active + order.failed,
        3,
        "каждый файл учтён один раз"
    );
}

/// ⛔ Поиск больше не исполняется в петле движка: раньше он держал `read`-замок
/// клиента и останавливал очередь загрузок, проверку зависаний и отмены на всё
/// время поиска (до 300 с при большом окне). Тест доказывает, что следующая
/// команда обслуживается, пока поиск ещё идёт.
#[test]
fn a_slow_search_does_not_hold_the_engine_loop() {
    let f = Fixture::new();
    let query = format!("slow-block-{}", uuid::Uuid::new_v4());
    set_global_search_hook(
        &query,
        Box::new(|| {
            std::thread::sleep(Duration::from_millis(1200));
            Ok(vec![hit()])
        }),
    );
    let (engine, urgent, normal, client) = f.engine(8);
    f.spawn(&engine, urgent, normal, client, None, None);

    let (slow_tx, slow_rx) = tokio::sync::oneshot::channel();
    engine
        .tx_normal
        .send(Queued::new(
            Command::Search {
                query: query.clone(),
                timeout: None,
                cancel: None,
                reply: slow_tx,
            },
            Instant::now(),
        ))
        .unwrap();
    // Дать петле забрать команду и поднять поток поиска.
    std::thread::sleep(Duration::from_millis(150));

    let (fast_tx, fast_rx) = tokio::sync::oneshot::channel();
    engine
        .tx_urgent
        .send(Queued::new(
            Command::Cancel {
                ask: DeferredCancel {
                    id: "missing".into(),
                    user: "none".into(),
                    path: "none".into(),
                    was_queued: false,
                },
                reply: fast_tx,
            },
            Instant::now(),
        ))
        .unwrap();

    let started = Instant::now();
    let fast = fast_rx
        .blocking_recv()
        .expect("петля обязана ответить, пока поиск идёт");
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_millis(1000),
        "петля ждала поиск {elapsed:?} вместо того, чтобы обслужить команду"
    );
    assert!(
        fast.is_err(),
        "отмена несуществующей записи — ошибка, как раньше"
    );

    // И сам поиск всё-таки доходит до ответа.
    let slow = slow_rx.blocking_recv().expect("поиск обязан ответить");
    assert!(slow.is_ok(), "поиск вернул {slow:?}");

    clear_global_search_hook(&query);
    engine.control.stop();
    std::thread::sleep(Duration::from_millis(100));
}
