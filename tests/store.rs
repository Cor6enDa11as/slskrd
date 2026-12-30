//! Store: история загрузок на диске.
//!
//! Главное свойство — падение посреди записи не оставляет битого файла,
//! и старый формат читается.

use slskrd::state::{DownloadRecord, State};
use slskrd::store::Store;

fn record(id: &str, status: &str) -> DownloadRecord {
    DownloadRecord {
        id: id.to_owned(),
        user: "peer".to_owned(),
        remote_path: format!("music/{id}.flac"),
        size: 42,
        expected_size: 42,
        transfer_size: Some(42),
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

/// Harness-only "replace history" helper.
///
/// `Store::save(&[DownloadRecord])` был убран: он смешивал мгновение вызывающего
/// с очередью, прочитанной с диска, и в `src/` не имел ни одного вызова. Тесты
/// держат ту же семантику (история заменяется, очередь и книга репутации —
/// сохраняются) уже поверх публичного API.
trait SaveHistory {
    fn save(&self, records: &[DownloadRecord]) -> std::io::Result<()>;
}

impl SaveHistory for Store {
    fn save(&self, records: &[DownloadRecord]) -> std::io::Result<()> {
        let snapshot = self.load_snapshot()?;
        let state = State::default();
        state.restore_peers(snapshot.peers);
        for (id, user, remote_path, size) in snapshot.pending {
            state.push_pending(id, user, remote_path, size);
        }
        for record in records {
            state.put_download(record.clone());
        }
        self.save_state(&state)
    }
}

fn temp_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "slskrd-store-{}-{name}-{:?}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn save_and_load_round_trip() {
    let dir = temp_dir("roundtrip");
    let store = Store::new(&dir);
    store
        .save(&[record("a", "succeeded"), record("b", "failed")])
        .unwrap();

    let loaded = Store::new(&dir).load().unwrap();
    assert_eq!(loaded.len(), 2);
    assert_eq!(loaded[0].id, "a");
    assert_eq!(loaded[1].status, "failed");
}

#[test]
fn missing_file_is_empty_history_not_an_error() {
    let dir = temp_dir("missing");
    assert!(Store::new(&dir).load().unwrap().is_empty());
}

#[test]
fn corrupt_file_is_an_error_and_untouched() {
    let dir = temp_dir("corrupt");
    std::fs::write(dir.join("downloads.json"), "{не json").unwrap();
    assert!(Store::new(&dir).load().is_err());
    assert_eq!(
        std::fs::read_to_string(dir.join("downloads.json")).unwrap(),
        "{не json"
    );
}

#[test]
fn old_wrapped_format_is_still_read() {
    // Первые версии писали не массив, а объект {"downloads": [...]}.
    let dir = temp_dir("old-format");
    let wrapped = r#"{"downloads":[{"id":"legacy","user":"p","remote_path":"x.flac",
        "size":7,"status":"succeeded","bytes_downloaded":7,"local_path":null,
        "error":null,"created_at":5}]}"#;
    std::fs::write(dir.join("downloads.json"), wrapped).unwrap();

    let loaded = Store::new(&dir).load().unwrap();
    assert_eq!(loaded.len(), 1, "старая история не должна теряться");
    assert_eq!(loaded[0].id, "legacy");
    assert_eq!(loaded[0].size, 7);
}

#[test]
fn no_temporary_file_is_left_behind() {
    let dir = temp_dir("tmpfile");
    let store = Store::new(&dir);
    store.save(&[record("a", "succeeded")]).unwrap();

    let leftovers: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| name != "state.json")
        .collect();
    assert!(leftovers.is_empty(), "остались файлы: {leftovers:?}");
}

#[test]
fn saving_twice_replaces_history() {
    let dir = temp_dir("twice");
    let store = Store::new(&dir);
    store
        .save(&[record("a", "succeeded"), record("b", "succeeded")])
        .unwrap();
    store.save(&[record("c", "succeeded")]).unwrap();

    let loaded = Store::new(&dir).load().unwrap();
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded[0].id, "c");
}

#[test]
fn save_state_takes_a_snapshot() {
    let dir = temp_dir("state");
    let state = State::default();
    state.put_download(record("a", "running"));
    state.put_download(record("b", "succeeded"));

    let store = Store::new(&dir);
    store.save_state(&state).unwrap();

    let loaded = Store::new(&dir).load().unwrap();
    assert_eq!(
        loaded.len(),
        2,
        "в снимок попадают все записи, включая активные"
    );
}

#[test]
fn save_state_preserves_both_collections_and_clears_them_when_empty() {
    let dir = temp_dir("both-files").join("new-state-dir");
    let store = Store::new(&dir);
    let state = State::default();
    state.put_download(record("b", "queued"));
    state.put_download(record("a", "succeeded"));
    state.push_pending(
        "b".to_owned(),
        "peer".to_owned(),
        "music/b.flac".to_owned(),
        42,
    );
    store.save_state(&state).unwrap();

    let fresh = Store::new(&dir);
    let loaded = fresh.load().unwrap();
    assert_eq!(
        loaded.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
        ["a", "b"]
    );
    assert_eq!(
        fresh.load_pending().unwrap(),
        vec![(
            "b".to_owned(),
            "peer".to_owned(),
            "music/b.flac".to_owned(),
            42,
        )]
    );
    let json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join("state.json")).unwrap()).unwrap();
    assert_eq!(json["version"], 1);
    assert!(json["downloads"].is_array());
    assert!(json["pending"].is_array());
    assert!(!dir.join("downloads.json").exists());
    assert!(!dir.join("pending.json").exists());
    store.save_state(&State::default()).unwrap();
    let snapshot = store.load_snapshot().unwrap();
    assert!(snapshot.downloads.is_empty());
    assert!(snapshot.pending.is_empty());
}

#[test]
fn peer_reputation_round_trips_and_survives_history_save() {
    let dir = temp_dir("peers");
    let store = Store::new(&dir);
    let state = State::default();
    state.record_peer_success("good", 1_500_000.0, 4096);
    state.record_peer_failure("bad", true, Some("повреждённый файл"));
    state.set_peer_ban("bad", true, Some("битые файлы"));
    store.save_state(&state).unwrap();

    let snapshot = Store::new(&dir).load_snapshot().unwrap();
    let good = snapshot.peers.get("good").unwrap();
    assert_eq!(good.succeeded, 1);
    assert_eq!(good.bytes_ok, 4096);
    assert!((good.avg_speed_bps - 1_500_000.0).abs() < 1.0);
    let bad = snapshot.peers.get("bad").unwrap();
    assert_eq!(bad.corrupt, 1);
    assert!(bad.banned);
    assert_eq!(bad.ban_reason.as_deref(), Some("битые файлы"));

    // save(&records) заменяет историю, но книгу репутации не должен терять.
    store.save(&[record("new", "succeeded")]).unwrap();
    let snapshot = Store::new(&dir).load_snapshot().unwrap();
    assert!(snapshot.peers.contains_key("bad"));
    assert!(snapshot.peers.contains_key("good"));
}

#[test]
fn legacy_state_without_peers_loads_with_empty_book() {
    let dir = temp_dir("no-peers");
    std::fs::write(
        dir.join("state.json"),
        r#"{"version":1,"downloads":[],"pending":[]}"#,
    )
    .unwrap();
    let snapshot = Store::new(&dir).load_snapshot().unwrap();
    assert!(snapshot.peers.is_empty());
}

#[test]
fn missing_pending_is_empty_but_corrupt_pending_is_an_error() {
    let dir = temp_dir("bad-pending");
    let store = Store::new(&dir);
    assert!(store.load_pending().unwrap().is_empty());
    for contents in ["not json", "{}", "[[\"id\",\"peer\",\"file\"]]"] {
        std::fs::write(dir.join("pending.json"), contents).unwrap();
        assert!(store.load_pending().is_err());
    }
}

#[test]
fn cloned_state_saves_never_mix_history_and_queue_generations() {
    use std::sync::{Arc, Barrier};

    const WRITERS: usize = 6;
    const ROUNDS: usize = 24;
    let dir = temp_dir("concurrent-state");
    let store = Store::new(&dir);
    let barrier = Arc::new(Barrier::new(WRITERS + 1));
    let mut workers = Vec::new();
    for writer in 0..WRITERS {
        let store = store.clone();
        let barrier = barrier.clone();
        workers.push(std::thread::spawn(move || {
            let state = State::default();
            for index in 0..16 {
                let id = format!("writer-{writer}-{index:02}");
                let download = record(&id, "queued");
                state.push_pending(
                    id,
                    download.user.clone(),
                    download.remote_path.clone(),
                    download.size,
                );
                state.put_download(download);
            }
            for _ in 0..ROUNDS {
                barrier.wait();
                store.save_state(&state).unwrap();
                barrier.wait();
                barrier.wait();
            }
        }));
    }
    let mut mismatched_rounds = Vec::new();
    for round in 0..ROUNDS {
        barrier.wait();
        barrier.wait();
        // All writers finished this round and cannot start another until the
        // read completes, so an inconsistent pair cannot be blamed on a reader.
        let snapshot = store.load_snapshot().unwrap();
        let records = snapshot.downloads;
        let pending = snapshot.pending;
        let matching = records.len() == 16
            && pending.len() == 16
            && records.iter().zip(&pending).all(|(record, entry)| {
                record.id == entry.0
                    && record.user == entry.1
                    && record.remote_path == entry.2
                    && record.size == entry.3
            });
        if !matching {
            mismatched_rounds.push(round);
        }
        barrier.wait();
    }
    for worker in workers {
        worker.join().unwrap();
    }
    assert!(
        mismatched_rounds.is_empty(),
        "mixed snapshots in rounds {mismatched_rounds:?}"
    );
    assert!(std::fs::read_dir(&dir).unwrap().all(|e| !e
        .unwrap()
        .file_name()
        .to_string_lossy()
        .ends_with(".tmp")));
}

#[test]
fn cloned_public_saves_do_not_collide_on_the_temporary_file() {
    use std::sync::{Arc, Barrier};

    const WRITERS: usize = 8;
    let dir = temp_dir("concurrent-save");
    let store = Store::new(&dir);
    let barrier = Arc::new(Barrier::new(WRITERS));
    let workers: Vec<_> = (0..WRITERS)
        .map(|writer| {
            let store = store.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                let mut download = record(&writer.to_string(), "succeeded");
                download.remote_path = writer.to_string().repeat(16_384);
                barrier.wait();
                for _ in 0..24 {
                    store.save(std::slice::from_ref(&download)).unwrap();
                }
            })
        })
        .collect();
    for worker in workers {
        worker.join().unwrap();
    }
    let loaded = store.load().unwrap();
    assert_eq!(loaded.len(), 1, "a complete JSON snapshot must remain");
    assert_eq!(loaded[0].remote_path, loaded[0].id.repeat(16_384));
    assert!(!dir.join("downloads.json.tmp").exists());
}

#[test]
fn canonical_errors_never_fall_back_or_get_overwritten_by_save() {
    for contents in [
        "{bad",
        r#"{"version":2,"downloads":[],"pending":[]}"#,
        r#"{"version":1,"downloads":[]}"#,
    ] {
        let dir = temp_dir("canonical-error");
        std::fs::write(dir.join("downloads.json"), "[]").unwrap();
        std::fs::write(dir.join("state.json"), contents).unwrap();
        let store = Store::new(&dir);
        assert!(store.load_snapshot().is_err());
        assert!(store.save(&[]).is_err());
        assert_eq!(
            std::fs::read_to_string(dir.join("state.json")).unwrap(),
            contents
        );
        // Ошибка ЧТЕНИЯ больше не выдаётся за ошибку записи: сброс через
        // save_state — отдельное, явное действие, а не побочный эффект save.
        assert!(store.health_error().is_none());
    }
}

#[test]
fn canonical_read_error_does_not_fall_back() {
    let dir = temp_dir("read-error");
    std::fs::write(dir.join("downloads.json"), "[]").unwrap();
    std::fs::create_dir(dir.join("state.json")).unwrap();
    assert!(Store::new(&dir).load_snapshot().is_err());
}

#[test]
fn legacy_read_error_does_not_default() {
    for name in ["downloads.json", "pending.json"] {
        let dir = temp_dir("legacy-read-error");
        std::fs::create_dir(dir.join(name)).unwrap();
        assert!(Store::new(&dir).load_snapshot().is_err());
    }
}

#[test]
fn nonempty_legacy_queue_requires_history() {
    let dir = temp_dir("orphan-queue");
    std::fs::write(dir.join("pending.json"), r#"[["id","peer","file",42]]"#).unwrap();
    assert!(Store::new(&dir).load_snapshot().is_err());
}

#[test]
fn migration_preserves_queue_and_retires_legacy_files() {
    let dir = temp_dir("migration");
    let history = serde_json::to_string(&[record("queued", "queued")]).unwrap();
    let pending = r#"[["queued","peer","music/queued.flac",42]]"#;
    std::fs::write(dir.join("downloads.json"), &history).unwrap();
    std::fs::write(dir.join("pending.json"), pending).unwrap();
    let store = Store::new(&dir);
    assert_eq!(store.load_snapshot().unwrap().pending[0].0, "queued");
    assert!(!dir.join("state.json").exists(), "load must be read-only");
    store.save(&[record("queued", "queued")]).unwrap();
    assert_eq!(
        Store::new(&dir).load_snapshot().unwrap().pending[0].0,
        "queued"
    );
    // Каноническое поколение на диске — пара старого формата выведена из
    // эксплуатации. Иначе потеря state.json (удаление, частичный откат из
    // бэкапа) воскресила бы до-миграционную очередь и потеряла книгу пиров.
    for name in ["downloads.json", "pending.json"] {
        assert!(!dir.join(name).exists(), "{name} должен быть выведен");
        assert!(
            dir.join(format!("{name}.migrated")).exists(),
            "{name}.migrated должен остаться для отката"
        );
    }
    assert_eq!(
        std::fs::read_to_string(dir.join("downloads.json.migrated")).unwrap(),
        history,
        "содержимое старой истории не теряется"
    );
    std::fs::remove_file(dir.join("state.json")).unwrap();
    let after_loss = Store::new(&dir).load_snapshot().unwrap();
    assert!(
        after_loss.downloads.is_empty() && after_loss.pending.is_empty(),
        "старая очередь не должна воскресать"
    );
}

#[test]
fn actual_write_error_is_returned_shared_and_sticky_until_success() {
    let dir = temp_dir("write-error");
    let store = Store::new(&dir);
    let clone = store.clone();
    std::fs::create_dir(dir.join("state.json")).unwrap();
    let error = store.save_state(&State::default()).unwrap_err();
    assert!(error.to_string().contains("state.json"));
    assert_eq!(store.health_error(), clone.health_error());
    assert!(clone.health_error().is_some());
    assert!(clone.load_snapshot().is_err());
    assert!(clone.health_error().is_some());
    std::fs::remove_dir(dir.join("state.json")).unwrap();
    clone.save(&[]).unwrap();
    assert!(store.health_error().is_none());
}

#[test]
fn an_interrupted_temporary_file_is_never_read_as_canonical_state() {
    // Оборванная запись живёт только в state.json.tmp; читатель обязан её
    // игнорировать, иначе «диск кончился» подменит состояние полу-JSON'ом.
    let dir = temp_dir("partial-tmp");
    let store = Store::new(&dir);
    std::fs::write(
        dir.join("state.json.tmp"),
        r#"{"version":1,"downloads":[{"id":"half"#,
    )
    .unwrap();

    assert!(
        store.load().unwrap().is_empty(),
        "полуфайл не должен читаться"
    );
    store.save(&[record("a", "succeeded")]).unwrap();
    assert!(
        !dir.join("state.json.tmp").exists(),
        "мусор должен исчезнуть"
    );
    assert_eq!(Store::new(&dir).load().unwrap()[0].id, "a");

    // Уже сохранённое поколение тоже не перебивается мусором рядом.
    std::fs::write(
        dir.join("state.json.tmp"),
        "{\"version\":1,\"downloads\":[{",
    )
    .unwrap();
    let loaded = Store::new(&dir).load().unwrap();
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded[0].id, "a");
    assert!(Store::new(&dir).health_error().is_none());
}

/// Настоящий ENOSPC, без инъекции: крошечный tmpfs заполняется записью.
/// Без CAP_SYS_ADMIN (обычный CI-раннер) тест честно пропускается.
#[cfg(target_os = "linux")]
#[test]
fn real_enospc_keeps_the_previous_generation_and_recovers() {
    struct Mounted(std::path::PathBuf);
    impl Drop for Mounted {
        fn drop(&mut self) {
            let _ = std::process::Command::new("umount").arg(&self.0).status();
        }
    }

    let root = temp_dir("enospc");
    let tiny = root.join("tiny");
    std::fs::create_dir(&tiny).unwrap();
    let mounted = std::process::Command::new("mount")
        .args(["-t", "tmpfs", "-o", "size=64k", "tmpfs"])
        .arg(&tiny)
        .status()
        .unwrap_or_else(|e| panic!("mount не запускается: {e}"));
    if !mounted.success() {
        eprintln!("пропуск: нет прав на tmpfs (нужен CAP_SYS_ADMIN)");
        let _ = std::fs::remove_dir_all(&root);
        return;
    }
    let tiny = Mounted(tiny);

    let store = Store::new(&tiny.0);
    store.save(&[record("old", "succeeded")]).unwrap();
    let committed = std::fs::read(tiny.0.join("state.json")).unwrap();

    let mut huge = record("new", "succeeded");
    huge.remote_path = "x".repeat(256 * 1024);
    let error = store.save(std::slice::from_ref(&huge)).unwrap_err();
    assert_eq!(
        error.kind(),
        std::io::ErrorKind::StorageFull,
        "ожидался ENOSPC, получено: {error}"
    );

    assert_eq!(
        std::fs::read(tiny.0.join("state.json")).unwrap(),
        committed,
        "неудачная запись не должна трогать сохранённое поколение"
    );
    assert!(
        !tiny.0.join("state.json.tmp").exists(),
        "остался state.json.tmp"
    );
    assert!(store.health_error().is_some(), "ошибка обязана быть видна");
    assert_eq!(Store::new(&tiny.0).load().unwrap()[0].id, "old");

    // Освободившееся место (tmp удалён) — следующая запись снова проходит.
    store.save(&[record("small", "succeeded")]).unwrap();
    assert!(store.health_error().is_none());
    assert_eq!(Store::new(&tiny.0).load().unwrap()[0].id, "small");
}

#[test]
fn stale_temporary_file_is_replaced_but_directory_blocker_is_an_error() {
    let dir = temp_dir("stale-tmp");
    let store = Store::new(&dir);
    std::fs::write(dir.join("state.json.tmp"), "interrupted partial write").unwrap();
    store.save(&[record("old", "succeeded")]).unwrap();
    assert!(!dir.join("state.json.tmp").exists());
    std::fs::create_dir(dir.join("state.json.tmp")).unwrap();
    assert!(store.save(&[record("new", "succeeded")]).is_err());
    assert!(store.health_error().is_some());
    assert_eq!(store.load().unwrap()[0].id, "old");
    assert!(dir.join("state.json.tmp").is_dir());
}
