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
        status: status.to_owned(),
        bytes_downloaded: 0,
        local_path: None,
        error: None,
        query: None,
        retry_of: None,
        retry_family: None,
        created_at: 1,
    }
}

fn temp_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "slskrd-store-{}-{name}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn save_and_load_round_trip() {
    let dir = temp_dir("roundtrip");
    let store = Store::new(&dir);
    store.save(&[record("a", "succeeded"), record("b", "failed")]);

    let loaded = Store::new(&dir).load();
    assert_eq!(loaded.len(), 2);
    assert_eq!(loaded[0].id, "a");
    assert_eq!(loaded[1].status, "failed");
}

#[test]
fn missing_file_is_empty_history_not_an_error() {
    let dir = temp_dir("missing");
    assert!(Store::new(&dir).load().is_empty());
}

#[test]
fn corrupt_file_does_not_panic() {
    let dir = temp_dir("corrupt");
    std::fs::write(dir.join("downloads.json"), "{не json").unwrap();
    assert!(
        Store::new(&dir).load().is_empty(),
        "битый файл — это пустая история, а не падение демона"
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

    let loaded = Store::new(&dir).load();
    assert_eq!(loaded.len(), 1, "старая история не должна теряться");
    assert_eq!(loaded[0].id, "legacy");
    assert_eq!(loaded[0].size, 7);
}

#[test]
fn no_temporary_file_is_left_behind() {
    let dir = temp_dir("tmpfile");
    let store = Store::new(&dir);
    store.save(&[record("a", "succeeded")]);

    let leftovers: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| name != "downloads.json")
        .collect();
    assert!(leftovers.is_empty(), "остались файлы: {leftovers:?}");
}

#[test]
fn saving_twice_replaces_history() {
    let dir = temp_dir("twice");
    let store = Store::new(&dir);
    store.save(&[record("a", "succeeded"), record("b", "succeeded")]);
    store.save(&[record("c", "succeeded")]);

    let loaded = Store::new(&dir).load();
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
    store.save_state(&state);

    let loaded = Store::new(&dir).load();
    assert_eq!(loaded.len(), 2, "в снимок попадают все записи, включая активные");
}

#[test]
fn save_state_preserves_both_files_and_clears_them_when_empty() {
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
    store.save_state(&state);

    let fresh = Store::new(&dir);
    let loaded = fresh.load();
    assert_eq!(
        loaded.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
        ["a", "b"]
    );
    assert_eq!(
        fresh.load_pending(),
        vec![(
            "b".to_owned(),
            "peer".to_owned(),
            "music/b.flac".to_owned(),
            42,
        )]
    );
    assert!(serde_json::from_str::<serde_json::Value>(
        &std::fs::read_to_string(dir.join("downloads.json")).unwrap()
    )
    .unwrap()
    .is_array());
    assert!(!dir.join("downloads.json.tmp").exists());
    assert!(!dir.join("pending.json.tmp").exists());

    store.save_state(&State::default());
    assert_eq!(
        std::fs::read_to_string(dir.join("downloads.json")).unwrap(),
        "[]"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("pending.json")).unwrap(),
        "[]"
    );
}

#[test]
fn missing_or_corrupt_pending_file_is_an_empty_queue() {
    let dir = temp_dir("bad-pending");
    let store = Store::new(&dir);
    assert!(store.load_pending().is_empty());
    for contents in ["not json", "{}", "[[\"id\",\"peer\",\"file\"]]"] {
        std::fs::write(dir.join("pending.json"), contents).unwrap();
        assert!(store.load_pending().is_empty());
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
                store.save_state(&state);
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
        let records = store.load();
        let pending = store.load_pending();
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
    assert!(!dir.join("downloads.json.tmp").exists());
    assert!(!dir.join("pending.json.tmp").exists());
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
                    store.save(std::slice::from_ref(&download));
                }
            })
        })
        .collect();
    for worker in workers {
        worker.join().unwrap();
    }
    let loaded = store.load();
    assert_eq!(loaded.len(), 1, "a complete JSON snapshot must remain");
    assert_eq!(loaded[0].remote_path, loaded[0].id.repeat(16_384));
    assert!(!dir.join("downloads.json.tmp").exists());
}
