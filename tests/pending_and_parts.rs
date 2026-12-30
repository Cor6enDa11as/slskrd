//! Очередь ожидания переживает рестарт; `.part` от обрывов вычищаются.

use slskrd::state::{DownloadRecord, State};

fn record(id: &str, status: &str) -> DownloadRecord {
    DownloadRecord {
        id: id.to_owned(),
        user: "peer".to_owned(),
        remote_path: format!("music/{id}.flac"),
        size: 10,
        expected_size: 10,
        transfer_size: Some(10),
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
        attribs: slskrd::state::AudioAttribs::default(),
        started_at: None,
        finished_at: None,
    }
}

fn temp_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "slskrd-pending-{}-{name}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn pending_survives_a_restart() {
    let dir = temp_dir("restart");
    let state = State::default();
    state.put_download(record("a", "queued"));
    state.put_download(record("b", "running"));
    state.push_pending("a".into(), "peer".into(), "music/a.flac".into(), 10);
    state.push_pending("b".into(), "peer".into(), "music/b.flac".into(), 10);

    let store = slskrd::store::Store::new(&dir);
    store.save_state(&state).unwrap();

    // «Рестарт»: новый демон читает тот же каталог.
    let fresh_store = slskrd::store::Store::new(&dir);
    let mut fresh = State::default();
    for saved in fresh_store.load().unwrap() {
        fresh.put_download(saved);
    }
    let restored = fresh.restore_pending(fresh_store.load_pending().unwrap());

    assert_eq!(restored, 2, "обе ожидающие загрузки должны вернуться");
    assert_eq!(fresh.pending_len(), 2);
    assert_eq!(
        fresh.download("b").unwrap().status,
        "queued",
        "running после падения не может остаться running"
    );
}

#[test]
fn finished_downloads_are_not_restored_into_the_queue() {
    let dir = temp_dir("finished");
    let state = State::default();
    state.put_download(record("done", "succeeded"));
    state.push_pending("done".into(), "peer".into(), "music/done.flac".into(), 10);

    let store = slskrd::store::Store::new(&dir);
    store.save_state(&state).unwrap();

    let mut fresh = State::default();
    for saved in store.load().unwrap() {
        fresh.put_download(saved);
    }
    let restored = fresh.restore_pending(store.load_pending().unwrap());

    assert_eq!(restored, 0, "завершённую загрузку в очередь не возвращаем");
    assert_eq!(fresh.pending_len(), 0);
}

#[test]
fn interrupted_transfers_are_marked_failed() {
    let mut state = State::default();
    state.put_download(record("dead", "running"));
    state.put_download(record("alive", "running"));
    state.push_pending("alive".into(), "peer".into(), "music/alive.flac".into(), 10);
    // ⛔ `queued` без элемента в очереди — заготовка, прерванная остановкой:
    // до правки такая запись висела в `queued` навсегда (живой прогон).
    state.put_download(record("orphan", "queued"));
    state.put_download(record("queued-ok", "queued"));
    state.push_pending(
        "queued-ok".into(),
        "peer".into(),
        "music/queued-ok.flac".into(),
        10,
    );
    // ⛔ Терминальные записи трогать нельзя: живьём рестарт переметил ВСЮ
    // историю в `failed`, и успешные теряли `succeeded` вместе с путём.
    state.put_download(record("done", "succeeded"));
    state.put_download(record("cancelled", "cancelled"));
    state.put_download(record("old-fail", "failed"));

    let failed = state.fail_interrupted();

    let statuses: Vec<_> = ["dead", "alive", "orphan", "queued-ok"]
        .iter()
        .map(|id| (id.to_string(), state.download(id).map(|r| r.status)))
        .collect();
    assert_eq!(failed, 2, "состояния после старта: {statuses:?}");
    assert_eq!(
        state.download("queued-ok").unwrap().status,
        "queued",
        "запись с элементом в очереди восстанавливается, а не убивается"
    );
    assert_eq!(state.download("dead").unwrap().status, "failed");
    assert_eq!(
        state.download("alive").unwrap().status,
        "running",
        "элемент в очереди есть — запись восстанавливается как была"
    );
    // Статус `failed` у старого провала законен — проверяем, что к нему НЕ
    // дописали причину рестарта, и что терминальные не переехали.
    for finished in ["done", "cancelled", "old-fail"] {
        let error = state.download(finished).unwrap().error.unwrap_or_default();
        assert!(
            !error.contains("прервано"),
            "терминальная запись {finished} перезаписана рестартом: {error}"
        );
    }
    assert_eq!(state.download("done").unwrap().status, "succeeded");
    assert_eq!(state.download("cancelled").unwrap().status, "cancelled");
    assert_eq!(
        state.download("orphan").unwrap().status,
        "failed",
        "заготовка в queued не должна висеть вечно"
    );
}

#[test]
fn recovered_partial_is_queued_once_and_keeps_vendor_size_identity() {
    let state = State::default();
    let mut saved = record("resume", "running");
    saved.size = 40;
    saved.expected_size = 100;
    saved.transfer_size = Some(100);
    state.put_download(saved);

    assert_eq!(state.restore_partials(&[("resume".into(), 100, 40)]), 1);
    assert_eq!(state.restore_partials(&[("resume".into(), 100, 40)]), 0);
    assert_eq!(
        state.pending_snapshot(),
        vec![(
            "resume".into(),
            "peer".into(),
            "music/resume.flac".into(),
            40
        )]
    );
    let restored = state.download("resume").unwrap();
    assert_eq!(restored.status, "queued");
    assert_eq!(restored.transfer_size, Some(100));
}

#[test]
fn partial_recovery_does_not_revive_terminal_record() {
    let state = State::default();
    state.put_download(record("done", "failed"));
    assert_eq!(state.restore_partials(&[("done".into(), 10, 5)]), 0);
    assert!(state.pending_snapshot().is_empty());
}

#[test]
fn stale_part_files_are_removed_and_fresh_ones_kept() {
    let dir = temp_dir("parts");
    // Свежий .part — его могут ещё докачивать, не трогаем.
    std::fs::write(dir.join("now.flac.1234.part"), b"x").unwrap();
    let old = dir.join("old.flac.5678.part");
    std::fs::write(&old, b"x").unwrap();
    // Состарить файл. ⛔ Не через `touch -d "3 days ago"`: busybox-touch (pmOS,
    // Alpine) такого формата не понимает, команда молча падала, файл оставался
    // свежим, и тест «старый .part удаляется» не проверял ничего.
    let aged = std::time::SystemTime::now() - std::time::Duration::from_secs(3 * 86_400);
    std::fs::File::options()
        .write(true)
        .open(&old)
        .expect("открыть .part для старения")
        .set_modified(aged)
        .expect("выставить mtime в прошлое");

    let removed = slskrd::engine::clean_stale_parts(dir.to_str().unwrap(), 86_400);

    assert_eq!(removed, 1);
    assert!(!old.exists(), "старый .part должен быть удалён");
    assert!(dir.join("now.flac.1234.part").exists(), "свежий не трогаем");
}

#[test]
fn nested_transfer_parts_are_cleaned_without_following_directory_symlinks() {
    let dir = temp_dir("nested-parts");
    let external = temp_dir("external-parts");
    let transfer = dir.join("transfer-id");
    std::fs::create_dir_all(&transfer).unwrap();
    let old = transfer.join("song.flac.123.part");
    let outside = external.join("outside.part");
    let ready = transfer.join("song.flac");
    for path in [&old, &outside, &ready] {
        std::fs::write(path, b"data").unwrap();
        let file = std::fs::File::options().write(true).open(path).unwrap();
        file.set_times(std::fs::FileTimes::new().set_modified(
            std::time::SystemTime::now() - std::time::Duration::from_secs(3 * 86400),
        ))
        .unwrap();
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(&external, dir.join("external-link")).unwrap();
    assert_eq!(
        slskrd::engine::clean_stale_parts(dir.to_str().unwrap(), 86400),
        1
    );
    assert!(!old.exists());
    assert!(outside.exists());
    assert!(ready.exists());
    std::fs::remove_dir_all(dir).unwrap();
    std::fs::remove_dir_all(external).unwrap();
}

#[test]
fn plain_files_are_never_touched() {
    let dir = temp_dir("plain");
    let file = dir.join("track.flac");
    std::fs::write(&file, b"x").unwrap();
    let _ = std::process::Command::new("touch")
        .args(["-d", "10 days ago"])
        .arg(&file)
        .status();

    let removed = slskrd::engine::clean_stale_parts(dir.to_str().unwrap(), 86_400);

    assert_eq!(removed, 0);
    assert!(file.exists(), "готовый файл не мусор");
}
