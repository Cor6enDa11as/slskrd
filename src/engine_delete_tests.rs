//! Удаление загрузок: каталог стирается только внутри download_dir,
//! запись забывается целиком (история, прогресс, очередь).
use super::*;
use std::fs;

fn scratch(label: &str) -> std::path::PathBuf {
    let base = std::env::var_os("BH_AGENT_WORKSPACE")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let path = base.join(format!("slskrd-delete-{label}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&path);
    fs::create_dir_all(&path).unwrap();
    fs::canonicalize(path).unwrap()
}

fn record(id: &str, status: &str) -> crate::state::DownloadRecord {
    crate::state::DownloadRecord {
        id: id.to_owned(),
        user: "peer".to_owned(),
        remote_path: format!("music/{id}.flac"),
        size: 10,
        expected_size: 10,
        transfer_size: Some(10),
        status: status.to_owned(),
        bytes_downloaded: 0,
        local_path: None,
        error: None,
        query: None,
        retry_of: None,
        retry_family: None,
        destination: None,
        batch_id: None,
        created_at: 1,
    }
}

#[test]
fn removes_only_the_directory_inside_the_download_root() {
    let root = scratch("inside");
    let id = "c0ffee00-0000-0000-0000-000000000001";
    let dir = root.join(id);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("track.flac"), b"x").unwrap();

    assert_eq!(
        remove_download_dir(root.to_str().unwrap(), id).unwrap(),
        true
    );
    assert!(!dir.exists(), "каталог загрузки обязан исчезнуть");
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn missing_directory_is_not_an_error_but_nothing_is_removed() {
    let root = scratch("missing");
    assert_eq!(
        remove_download_dir(root.to_str().unwrap(), "no-such-id").unwrap(),
        false
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn traversal_and_separators_are_refused() {
    let root = scratch("refuse");
    for bad in ["", ".", "..", "../outside", "a/b", "a\\b"] {
        assert!(
            remove_download_dir(root.to_str().unwrap(), bad).is_err(),
            "{bad:?} обязан быть отвергнут"
        );
    }
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn symlink_pointing_outside_is_not_followed() {
    let root = scratch("symlink");
    let outside = scratch("outside-target");
    fs::write(outside.join("keep.txt"), b"keep").unwrap();
    let id = "11111111-2222-3333-4444-555555555555";
    std::os::unix::fs::symlink(&outside, root.join(id)).unwrap();

    assert_eq!(
        remove_download_dir(root.to_str().unwrap(), id).unwrap(),
        false
    );
    assert!(
        outside.join("keep.txt").exists(),
        "файлы вне download_dir трогать нельзя"
    );
    let _ = fs::remove_dir_all(&root);
    let _ = fs::remove_dir_all(&outside);
}

#[test]
fn forget_download_clears_history_progress_and_queue() {
    let state = State::default();
    state.put_download(record("keep", "succeeded"));
    state.put_download(record("gone", "failed"));
    state.note_progress("gone", 5);
    state.note_remote_queued("gone");
    state.push_pending(
        "gone".to_owned(),
        "peer".to_owned(),
        "music/gone.flac".to_owned(),
        10,
    );

    let removed = state.forget_download("gone").expect("record existed");
    assert_eq!(removed.status, "failed");
    assert!(state.download("gone").is_none());
    assert!(state.download("keep").is_some());
    assert!(!state.pending_snapshot().iter().any(|(id, ..)| id == "gone"));
    // Повторное забывание — None, а не паника.
    assert!(state.forget_download("gone").is_none());
}
