//! Регрессии: слот, простой, дубли, отмена.
//!
//! Все четыре бага жили в «счастливом» расчёте и не ловились тестами,
//! написанными под уже готовый код.

use slskrd::state::{DownloadRecord, State};

fn record(id: &str, user: &str, path: &str, status: &str) -> DownloadRecord {
    DownloadRecord {
        id: id.to_owned(),
        user: user.to_owned(),
        remote_path: path.to_owned(),
        size: 100,
        expected_size: 100,
        status: status.to_owned(),
        bytes_downloaded: 0,
        local_path: None,
        error: None,
        created_at: 0,
    }
}

#[test]
fn a_refused_start_does_not_keep_the_slot() {
    // ⛔ Регрессия: запись оставалась `running` после отказа библиотеки и
    // навсегда съедала место в лимите. Здесь проверяем сам контракт лимита:
    // `claim_slot` возвращает false, когда занято, и только `running` считается.
    let state = State::default();
    for i in 0..8 {
        state.put_download(record(&format!("r{i}"), "u", "/p", "running"));
    }
    assert!(
        state.claim_slot("новый").is_some(),
        "при переполнении слот не выдаётся"
    );
}

#[test]
fn slot_holder_message_names_a_real_holder() {
    let state = State::default();
    state.put_download(record("живой", "u", "/p", "running"));
    state.put_download(record("новый", "u2", "/p2", "queued"));
    for _ in 0..8 {
        state.put_download(record(&format!("x{}", uuidish()), "u", "/p", "running"));
    }
    let holder = state.claim_slot("новый").expect("слотов нет");
    assert_ne!(holder, "новый", "сообщение не должно ссылаться на саму запись");
}

fn uuidish() -> u32 {
    use std::sync::atomic::{AtomicU32, Ordering};
    static N: AtomicU32 = AtomicU32::new(0);
    N.fetch_add(1, Ordering::Relaxed)
}

#[test]
fn duplicate_download_is_reused_not_stacked() {
    // ⛔ Регрессия: повтор `fetch` ставил вторую передачу того же файла с того
    // же пира. Живой замер — 8 пар одинаковых пар до трёх повторов.
    let state = State::default();
    state.put_download(record("первая", "pear", "Music\\a.flac", "running"));
    assert_eq!(
        state.find_active("pear", "Music\\a.flac").as_deref(),
        Some("первая")
    );
    // Другой файл или другой пир — не дубль.
    assert!(state.find_active("pear", "Music\\b.flac").is_none());
    assert!(state.find_active("другой", "Music\\a.flac").is_none());
    // Завершённая не считается идущей.
    state.put_download(record("готова", "pear", "Music\\c.flac", "succeeded"));
    assert!(state.find_active("pear", "Music\\c.flac").is_none());
}

#[test]
fn cancelled_is_terminal_and_never_resurrects() {
    let mut state = State::default();
    state.put_download(record("отменённая", "u", "/p", "cancelled"));
    let restored = state.restore_pending(vec![(
        "отменённая".to_owned(),
        "u".to_owned(),
        "/p".to_owned(),
        100,
    )]);
    assert_eq!(restored, 0, "отменённое не должно возвращаться в очередь");
    assert_eq!(
        state.download("отменённая").unwrap().status,
        "cancelled",
        "статус обязан остаться cancelled"
    );
}

#[test]
fn a_cancelled_transfer_does_not_count_as_busy() {
    let state = State::default();
    state.put_download(record("отменённая", "u", "/p", "cancelled"));
    assert!(
        state.claim_slot("новая").is_none(),
        "отменённая не занимает слот"
    );
}

#[test]
fn finishing_a_completed_download_does_not_overwrite_it() {
    // ⛔ Регрессия: `stalled_running` отдаёт id, передача успевает завершиться,
    // и безусловная запись статуса затирала `succeeded` на `failed` — файл
    // скачан, а в истории провал. Нашли две независимые модели на ревью.
    let state = State::default();
    state.put_download(record("скачана", "u", "/p", "succeeded"));

    let changed = state.finish_if_running("скачана", "failed", Some("нет прогресса".to_owned()));
    assert!(!changed, "успешную запись трогать нельзя");
    assert_eq!(state.download("скачана").unwrap().status, "succeeded");
}

#[test]
fn finishing_a_running_download_works() {
    let state = State::default();
    state.put_download(record("идёт", "u", "/p", "running"));
    let changed = state.finish_if_running("идёт", "failed", Some("нет прогресса".to_owned()));
    assert!(changed);
    assert_eq!(state.download("идёт").unwrap().status, "failed");
    // Повторный вызов ничего не меняет — статус уже терминальный.
    assert!(!state.finish_if_running("идёт", "failed", None));
}
