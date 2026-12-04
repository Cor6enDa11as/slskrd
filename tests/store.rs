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
