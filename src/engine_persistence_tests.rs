//! Actual startup/admission persistence, without a Soulseek login or network.
use super::*;

struct Fixture {
    dir: std::path::PathBuf,
    config: Config,
}
impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir();
        let dir = root.join(format!("persistence-engine-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("state")).unwrap();
        let mut config: Config = toml::from_str(
            "username='offline'\npassword='unused'\nlisten_port=0\nmax_active_downloads=1",
        )
        .unwrap();
        config.state_dir = dir.join("state").to_string_lossy().into_owned();
        config.download_dir = dir.join("downloads").to_string_lossy().into_owned();
        Self { dir, config }
    }
    fn path(&self, name: &str) -> std::path::PathBuf {
        self.dir.join("state").join(name)
    }
    fn store(&self) -> Store {
        Store::new(std::path::Path::new(&self.config.state_dir))
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[tokio::test]
async fn startup_preserves_corrupt_legacy_pair_without_connecting() {
    for broken in ["downloads.json", "pending.json"] {
        let f = Fixture::new();
        for name in ["downloads.json", "pending.json"] {
            std::fs::write(f.path(name), b"[]").unwrap();
        }
        std::fs::write(f.path(broken), b"{broken evidence").unwrap();
        let error = match Engine::start(f.config.clone()).await {
            Ok(_) => panic!("corrupt startup accepted"),
            Err(e) => e,
        };
        assert!(error.contains(broken), "{error}");
        assert_eq!(std::fs::read(f.path(broken)).unwrap(), b"{broken evidence");
        assert!(!f.path("state.json").exists());
    }
}

#[tokio::test]
async fn startup_rejects_corrupt_or_future_canonical_without_legacy_fallback() {
    for bytes in [
        b"{broken".as_slice(),
        b"{\"version\":999,\"downloads\":[],\"pending\":[]}".as_slice(),
    ] {
        let f = Fixture::new();
        std::fs::write(f.path("state.json"), bytes).unwrap();
        std::fs::write(f.path("downloads.json"), b"[]").unwrap();
        let error = match Engine::start(f.config.clone()).await {
            Ok(_) => panic!("invalid canonical accepted"),
            Err(e) => e,
        };
        assert!(error.contains("state.json"), "{error}");
        assert_eq!(std::fs::read(f.path("state.json")).unwrap(), bytes);
    }
}

#[tokio::test]
async fn startup_durable_save_failure_aborts_before_client_connect() {
    let f = Fixture::new();
    // A directory at the temporary filename causes deterministic I/O failure,
    // even when tests are run as root (chmod would not do that).
    std::fs::create_dir(f.path("state.json.tmp")).unwrap();
    let error = match Engine::start(f.config.clone()).await {
        Ok(_) => panic!("failed save accepted"),
        Err(e) => e,
    };
    assert!(error.starts_with("состояние не сохранено:"), "{error}");
    assert!(!f.path("state.json").exists());
}

#[test]
fn queued_admission_returns_storage_error_with_id_and_recovers_pair() {
    let f = Fixture::new();
    let state = Arc::new(initial_state(&f.config));
    state.begin_or_reuse("holder".into(), "busy", "busy.flac", 8);
    state.claim_slot("holder");
    let store = f.store();
    store.save_state(&state).unwrap();
    std::fs::create_dir(f.path("state.json.tmp")).unwrap();
    let client = Client::with_settings(ClientSettings::new("offline", "unused"));
    let control = WorkerControl::default();
    let operation = Operation {
        control: &control,
        request: None,
    };
    let error = start_download(
        &client,
        &state,
        &store,
        &f.config,
        "peer",
        "song.flac",
        8,
        crate::state::AudioAttribs::default(),
        None,
        None,
        false,
        &operation,
    )
    .unwrap_err();
    assert!(error.starts_with("состояние не сохранено:"), "{error}");
    let id = error.rsplit_once("; downloadId=").unwrap().1;
    assert_eq!(state.download(id).unwrap().status, "queued");
    assert!(store.health_error().is_some());
    assert_eq!(store.load_snapshot().unwrap().downloads.len(), 1);
    std::fs::remove_dir(f.path("state.json.tmp")).unwrap();
    persist_state(&state, &store).unwrap();
    assert!(store.health_error().is_none());
    let saved = store.load_snapshot().unwrap();
    assert_eq!(saved.pending.len(), 1);
    assert_eq!(saved.pending[0].0, id);
    assert!(saved
        .downloads
        .iter()
        .any(|r| r.id == id && r.status == "queued"));
}

#[test]
fn failed_pretransfer_commit_releases_slot_without_vendor_start() {
    let f = Fixture::new();
    let state = Arc::new(initial_state(&f.config));
    let store = f.store();
    std::fs::create_dir(f.path("state.json.tmp")).unwrap();
    let client = Client::with_settings(ClientSettings::new("offline", "unused"));
    let control = WorkerControl::default();
    let operation = Operation {
        control: &control,
        request: None,
    };
    let error = start_download(
        &client,
        &state,
        &store,
        &f.config,
        "peer",
        "song.flac",
        8,
        crate::state::AudioAttribs::default(),
        None,
        None,
        false,
        &operation,
    )
    .unwrap_err();
    assert!(error.starts_with("состояние не сохранено:"), "{error}");
    assert_eq!(state.active_count(), 0);
    assert_eq!(state.downloads().len(), 1);
    assert_eq!(state.downloads()[0].status, "failed");
    assert!(!std::path::Path::new(&f.config.download_dir).exists());
    assert!(store.health_error().is_some());
}

#[test]
fn storage_failure_after_queue_pop_restores_fifo_and_stops_dispatch() {
    struct ClearHook;
    impl Drop for ClearHook {
        fn drop(&mut self) {
            p1_tests::set_start_hook(None);
        }
    }
    let f = Fixture::new();
    let state = Arc::new(initial_state(&f.config));
    for id in ["first", "second"] {
        state.begin_or_reuse(id.into(), "peer", &format!("{id}.flac"), 8);
        state.push_pending(id.into(), "peer".into(), format!("{id}.flac"), 8);
    }
    let store = f.store();
    store.save_state(&state).unwrap();
    let blocker = f.path("state.json.tmp");
    let block = blocker.clone();
    p1_tests::set_start_hook(Some(Box::new(move || std::fs::create_dir(&block).unwrap())));
    let _clear = ClearHook;
    let client = Client::with_settings(ClientSettings::new("offline", "unused"));
    let control = WorkerControl::default();
    let operation = Operation {
        control: &control,
        request: None,
    };
    pump_queue(&client, &state, &store, &f.config, &operation);
    assert_eq!(
        state
            .pending_snapshot()
            .iter()
            .map(|e| e.0.as_str())
            .collect::<Vec<_>>(),
        ["first", "second"]
    );
    assert_eq!(state.active_count(), 0);
    assert!(state.downloads().iter().all(|r| r.status == "queued"));
    assert!(store.health_error().is_some());
    assert!(!std::path::Path::new(&f.config.download_dir).exists());
    std::fs::remove_dir(blocker).unwrap();
    persist_state(&state, &store).unwrap();
    assert_eq!(store.load_snapshot().unwrap().pending[0].0, "first");
}

#[test]
fn queue_rollback_does_not_revive_unrelated_terminal_results() {
    let state = State::default();
    for status in ["succeeded", "cancelled", "failed"] {
        state.begin_or_reuse(status.into(), "peer", &format!("{status}.flac"), 8);
        state.update_download(status, |r| {
            r.status = status.into();
            r.error = Some("other outcome".into());
        });
        assert!(!state.requeue_unstarted_front(status, "движок остановлен"));
        assert_eq!(state.download(status).unwrap().status, status);
    }
    assert!(state.pending_snapshot().is_empty());
}

#[test]
fn degraded_queue_does_not_pop_or_start_pending_work() {
    let f = Fixture::new();
    let state = Arc::new(initial_state(&f.config));
    state.begin_or_reuse("queued".into(), "peer", "song.flac", 8);
    state.push_pending("queued".into(), "peer".into(), "song.flac".into(), 8);
    let store = f.store();
    std::fs::create_dir(f.path("state.json.tmp")).unwrap();
    assert!(persist_state(&state, &store).is_err());
    let client = Client::with_settings(ClientSettings::new("offline", "unused"));
    let control = WorkerControl::default();
    let operation = Operation {
        control: &control,
        request: None,
    };
    pump_queue(&client, &state, &store, &f.config, &operation);
    assert_eq!(state.pending_snapshot().len(), 1);
    assert_eq!(state.download("queued").unwrap().status, "queued");
    assert_eq!(state.active_count(), 0);
}
