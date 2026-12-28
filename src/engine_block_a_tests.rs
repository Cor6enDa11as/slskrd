use super::*;
use crate::state::SlotOutcome;

fn config() -> Config {
    toml::from_str("username = 'offline-test'\npassword = 'unused'\nmax_active_downloads = 1")
        .unwrap()
}
fn queued(state: &State) {
    state.begin_or_reuse("id".into(), "peer", "song.flac", 8);
    state.push_pending("id".into(), "peer".into(), "song.flac".into(), 8);
}
fn assert_pending(state: &State) {
    assert_eq!(state.download("id").unwrap().status, "queued");
    assert_eq!(state.pending_snapshot().len(), 1);
}

#[test]
fn remote_queue_snapshot_requires_confirmed_position_and_matching_transfer() {
    let state = State::default();
    queued(&state);
    state.claim_slot("id");
    state.note_progress("id", 0);
    std::thread::sleep(std::time::Duration::from_millis(1100));
    assert_eq!(state.stalled_running(1).unwrap(), vec!["id"]);
    let (sender, _rx) = mpsc::channel();
    let mut download = soulseek_rs::types::Download {
        username: "peer".into(),
        filename: "song.flac".into(),
        token: 1,
        size: 8,
        download_directory: "/downloads/id".into(),
        status: DownloadStatus::Queued,
        sender,
        queue_position: None,
        metadata: Default::default(),
    };
    observe_remote_queue(&state, &download);
    assert_eq!(state.stalled_running(1).unwrap(), vec!["id"]);
    download.queue_position = Some(7);
    download.download_directory = "/downloads/old-id".into();
    observe_remote_queue(&state, &download);
    download.download_directory = "/downloads/id".into();
    download.username = "wrong-peer".into();
    observe_remote_queue(&state, &download);
    assert_eq!(state.stalled_running(1).unwrap(), vec!["id"]);
    // Only a confirmed matching snapshot switches the watchdog budget.
    download.username = "peer".into();
    observe_remote_queue(&state, &download);
    assert!(state.stalled_running(1).is_none());
    assert!(state.expired_remote_queues(0).is_empty());
    // Positive bytes end remote waiting; the normal byte watchdog takes over.
    state.note_progress("id", 1);
    assert!(state.expired_remote_queues(1).is_empty());
}

#[test]
fn configured_limit_is_applied_before_any_work() {
    let config = config();
    let state = initial_state(&config);
    assert_eq!(state.max_active(), 1);
    state.begin_or_reuse("one".into(), "a", "a", 8);
    state.begin_or_reuse("two".into(), "b", "b", 8);
    assert!(matches!(state.claim_slot("one"), SlotOutcome::Started));
    assert!(matches!(state.claim_slot("two"), SlotOutcome::Deferred(_)));
    assert_eq!(state.download("two").unwrap().status, "queued");
}

#[tokio::test]
async fn refused_cancel_does_not_remove_work() {
    let (tx_urgent, rx_urgent) = mpsc::sync_channel(1);
    let (tx_normal, _rx_normal) = mpsc::sync_channel(1);
    tx_urgent
        .send(Queued::new(
            Command::Shutdown {
                reply: tokio::sync::oneshot::channel().0,
            },
            std::time::Instant::now(),
        ))
        .unwrap();
    let config = config();
    let client = Client::with_settings(ClientSettings::new(
        config.username.clone(),
        config.password.clone(),
    ));
    let state = Arc::new(initial_state(&config));
    queued(&state);
    let engine = Engine {
        tx_urgent,
        tx_normal,
        state: state.clone(),
        config,
        store: Store::new(&std::env::temp_dir().join("unused-store-no-writes")),
        cancel: client.cancel_handle(),
        client: None,
        live_searches: Default::default(),
        control: Arc::new(WorkerControl::default()),
        worker: std::sync::Mutex::new(None),
        started_at: std::time::Instant::now(),
    };
    assert!(engine
        .cancel("id")
        .await
        .unwrap_err()
        .contains("переполнена"));
    assert_pending(&state);
    drop(rx_urgent);
    assert!(engine
        .cancel("id")
        .await
        .unwrap_err()
        .contains("остановлен"));
    assert_pending(&state);
}

#[tokio::test]
async fn stale_cancel_does_not_remove_work() {
    let state = State::default();
    queued(&state);
    let (reply, rx) = tokio::sync::oneshot::channel();
    reject_stale(
        Command::Cancel {
            ask: DeferredCancel {
                id: "id".into(),
                user: "peer".into(),
                path: "song.flac".into(),
                was_queued: true,
            },
            reply,
        },
        std::time::Duration::from_secs(301),
    );
    assert!(rx.await.unwrap().is_err());
    assert_pending(&state);
}

#[test]
fn worker_cancel_atomically_removes_pending() {
    let state = State::default();
    queued(&state);
    assert_eq!(
        state.cancel_and_dequeue("id", "cancel".into()),
        (CancelOutcome::Cancelled, true)
    );
    assert_eq!(state.download("id").unwrap().status, "cancelled");
    assert!(state.pending_snapshot().is_empty());
    assert_eq!(
        state.cancel_and_dequeue("id", "late".into()),
        (CancelOutcome::AlreadyFinished, false)
    );
    assert_eq!(
        state.download("id").unwrap().error.as_deref(),
        Some("cancel")
    );
}

#[test]
fn watcher_updates_cannot_revive_or_rewrite_any_terminal_record() {
    for terminal in ["cancelled", "failed", "succeeded"] {
        let state = State::default();
        queued(&state);
        state.update_download("id", |r| {
            r.status = terminal.into();
            r.error = Some("original".into());
        });
        for status in ["running", "failed", "cancelled"] {
            assert!(!state.update_active("id", |r| {
                r.status = status.into();
                r.error = Some("late event".into());
            }));
        }
        let r = state.download("id").unwrap();
        assert_eq!(r.status, terminal);
        assert_eq!(r.error.as_deref(), Some("original"));
    }
}

#[test]
fn watcher_updates_active_record_but_not_finalizing() {
    let state = State::default();
    queued(&state);
    assert!(state.update_active("id", |r| r.status = "running".into()));
    assert!(state.begin_finalization("id").is_some());
    assert!(!state.update_active("id", |r| r.status = "failed".into()));
    assert_eq!(
        state.cancel_and_dequeue("id", "late cancel".into()).0,
        CancelOutcome::AlreadyFinished
    );
    state.end_finalization("id");
    assert!(state.update_active("id", |r| {
        r.status = "failed".into();
        r.error = Some("actual failure".into());
    }));
}

/// ⛔ Переиспользование приостановленной записи обязано её возобновить.
///
/// `paused` входит в набор статусов, которые «переиспользуются», но `pause`
/// снимает запись с очереди и освобождает слот. Без возобновления повторный
/// запрос возвращал 202/201 на загрузку, которая не двинется никогда.
#[test]
fn reuse_of_a_paused_download_resumes_it() {
    let state = State::default();
    queued(&state);
    assert!(matches!(
        state.pause_download("id"),
        crate::state::PauseOutcome::Paused { .. }
    ));
    assert_eq!(state.download("id").unwrap().status, "paused");

    assert!(
        reuse_existing_download(&state, "id"),
        "приостановленная запись должна вернуться в очередь"
    );
    assert_eq!(
        state.download("id").unwrap().status,
        "queued",
        "после переиспользования запись снова в очереди"
    );
    assert!(
        state.pending_snapshot().iter().any(|(id, ..)| id == "id"),
        "и она стоит в pending, иначе слот её не подберёт"
    );

    // Второй повтор — уже нечего возобновлять: false, но запись не ломается.
    assert!(!reuse_existing_download(&state, "id"));
    assert_eq!(state.download("id").unwrap().status, "queued");
}

#[test]
fn reuse_of_a_queued_download_does_nothing() {
    let state = State::default();
    queued(&state);
    assert!(!reuse_existing_download(&state, "id"));
    assert_eq!(state.download("id").unwrap().status, "queued");
}

/// Возобновлённая запись получает пустые `destination`/`batch_id` из запроса,
/// но НЕ затирает уже свои. Иначе повтор с батчем клал файл в каталог по
/// умолчанию, а клиент искал его в стейджинге.
#[test]
fn adopted_reuse_metadata_fills_only_empty_fields() {
    let state = State::default();
    state.begin_or_reuse_in("id".into(), "peer", "song.flac", 8, None);
    assert!(matches!(
        state.pause_download("id"),
        crate::state::PauseOutcome::Paused { .. }
    ));
    assert!(reuse_existing_download(&state, "id"));

    let attribs = AudioAttribs::default();
    adopt_reuse_metadata(&state, "id", Some("/staging/x"), Some("batch-1"), &attribs);
    let record = state.download("id").expect("запись на месте");
    assert_eq!(record.destination.as_deref(), Some("/staging/x"));
    assert_eq!(record.batch_id.as_deref(), Some("batch-1"));

    // Чужие значения не перезаписываем.
    adopt_reuse_metadata(&state, "id", Some("/other"), Some("batch-2"), &attribs);
    let record = state.download("id").expect("запись на месте");
    assert_eq!(record.destination.as_deref(), Some("/staging/x"));
    assert_eq!(record.batch_id.as_deref(), Some("batch-1"));
}

/// ⛔ Отказ старта передачи через `fail_start` не затирает `cancelled`:
/// отмена — терминальный статус пользователя, а не «провал пира», и она не
/// должна ни уходить в вебхуки как failure, ни становиться retryable.
#[test]
fn fail_start_does_not_overwrite_a_cancelled_record() {
    let state = State::default();
    let store = Store::new(&std::env::temp_dir().join("slskrd-fail-start-cancelled"));
    queued(&state);
    assert!(
        state
            .cancel_and_dequeue("id", "пользователь отменил".into())
            .0
            == crate::state::CancelOutcome::Cancelled
    );
    fail_start(
        &state,
        &store,
        "id",
        "не удалось начать передачу: peer offline",
    );
    let record = state.download("id").expect("запись на месте");
    assert_eq!(record.status, "cancelled", "отмена остаётся отменой");
}
