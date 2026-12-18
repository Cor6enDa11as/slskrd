//! State: история загрузок, очередь слотов, счётчики.
//!
//! Здесь нет сети: модуль — чистая структура в памяти плюс несколько правил,
//! которые легко нарушить незаметно (и которые мы уже нарушили однажды).

use slskrd::state::{DownloadRecord, State};

fn record(id: &str, status: &str, created_at: u64) -> DownloadRecord {
    DownloadRecord {
        id: id.to_owned(),
        user: "peer".to_owned(),
        remote_path: format!("music/{id}.flac"),
        size: 1_000,
        expected_size: 1_000,
        transfer_size: Some(1_000),
        status: status.to_owned(),
        bytes_downloaded: 0,
        local_path: None,
        error: None,
        query: None,
        retry_of: None,
        retry_family: None,
        destination: None,
        batch_id: None,
        created_at,
        queue_position: None,
        attribs: slskrd::state::AudioAttribs::default(),
    }
}

#[test]
fn put_and_get_a_download() {
    let state = State::default();
    state.put_download(record("a", "queued", 1));

    let stored = state.download("a").expect("запись должна найтись");
    assert_eq!(stored.status, "queued");
    assert!(state.download("missing").is_none());
}

#[test]
fn update_returns_value_from_the_same_lock() {
    let state = State::default();
    state.put_download(record("a", "running", 1));

    let seen = state.update_download_with("a", |r| {
        r.bytes_downloaded = 512;
        r.bytes_downloaded
    });
    assert_eq!(seen, Some(512));
    assert_eq!(state.download("a").unwrap().bytes_downloaded, 512);

    // Неизвестный id не паникует и не создаёт запись.
    assert_eq!(state.update_download_with("nope", |r| r.size), None);
}

#[test]
fn trim_keeps_unfinished_and_drops_oldest_finished() {
    let state = State::default();
    // Три завершённые с разным временем и одна живая.
    state.put_download(record("old", "succeeded", 10));
    state.put_download(record("mid", "failed", 20));
    state.put_download(record("new", "succeeded", 30));
    state.put_download(record("live", "running", 5)); // время старше, но живая

    state.trim_history(2);

    // Всего было 4, держим 2: ушли самые старые ЗАВЕРШЁННЫЕ (old, mid).
    assert!(
        state.download("live").is_some(),
        "незавершённую трогать нельзя"
    );
    assert!(state.download("new").is_some());
    assert!(state.download("old").is_none());
    assert!(state.download("mid").is_none());
}

#[test]
fn trim_does_nothing_when_under_limit() {
    let state = State::default();
    state.put_download(record("a", "succeeded", 1));
    state.put_download(record("b", "succeeded", 2));
    state.trim_history(10);
    assert_eq!(state.downloads().len(), 2);
}

#[test]
fn active_count_counts_only_running() {
    let state = State::default();
    state.put_download(record("q", "queued", 1));
    state.put_download(record("r1", "running", 2));
    state.put_download(record("r2", "running", 3));
    state.put_download(record("done", "succeeded", 4));

    assert_eq!(state.active_count(), 2, "слот занимает только running");
}

#[test]
fn pending_respects_the_slot_limit() {
    let state = State::default();
    state.set_max_active(2);
    state.put_download(record("r1", "running", 1));
    state.put_download(record("r2", "running", 2));

    // Записи очереди существуют в истории сразу (start_download создаёт их
    // до постановки) — тест повторяет реальный порядок.
    state.put_download(record("p1", "queued", 3));
    state.put_download(record("p2", "queued", 4));
    state.push_pending("p1".into(), "peer".into(), "a.flac".into(), 10);
    state.push_pending("p2".into(), "peer".into(), "b.flac".into(), 20);

    // Оба слота заняты — ничего не выдаём и очередь не теряем.
    assert!(state.take_pending_for_slot().is_none());
    assert_eq!(state.pending_len(), 2);

    // Слот освободился — выдаём ПО ОДНОМУ, в порядке постановки.
    state.update_download("r1", |r| r.status = "succeeded".into());
    let first = state.take_pending_for_slot().expect("должен выдать");
    assert_eq!(first.0, "p1");
    assert!(
        state.take_pending_for_slot().is_none(),
        "второй слот ещё занят"
    );

    state.update_download("r2", |r| r.status = "failed".into());
    let second = state.take_pending_for_slot().expect("должен выдать");
    assert_eq!(second.0, "p2");
    assert_eq!(state.pending_len(), 0);
}

#[test]
fn taking_from_the_queue_consumes_the_slot_immediately() {
    // ⛔ Иначе два соседних вызова pump_queue видят «running ещё нет»
    // и выдают по загрузке каждый: лимит 3 превращается в 4-5.
    let state = State::default();
    state.set_max_active(1);
    state.push_pending("p1".into(), "peer".into(), "a.flac".into(), 10);
    state.put_download(record("p1", "queued", 1));

    assert!(
        state.take_pending_for_slot().is_some(),
        "первый слот свободен"
    );
    assert!(
        state.take_pending_for_slot().is_none(),
        "второй вызов не должен пробить лимит"
    );
}

#[test]
fn a_new_pending_entry_is_not_blocked_by_finished_history() {
    // Завершённые и просто лежащие записи (не из очереди) слот не занимают.
    let state = State::default();
    state.set_max_active(1);
    state.put_download(record("done", "succeeded", 1));
    state.put_download(record("fail", "failed", 2));
    // ⛔ Запись для элемента очереди обязательна: `take_pending_for_slot`
    // отбрасывает элементы без живой `queued`-записи (иначе передача пошла бы
    // вне лимита слотов и без истории — найдено ревью Claude).
    state.put_download(record("p1", "queued", 3));
    state.push_pending("p1".into(), "peer".into(), "a.flac".into(), 10);

    assert!(state.take_pending_for_slot().is_some());
}

#[test]
fn max_active_is_at_least_one() {
    let state = State::default();
    state.set_max_active(0);
    assert_eq!(
        state.max_active(),
        1,
        "ноль загрузок — это остановка сервиса"
    );
}

#[test]
fn drop_pending_removes_only_the_named_entry() {
    let state = State::default();
    state.push_pending("a".into(), "p".into(), "a.flac".into(), 1);
    state.push_pending("b".into(), "p".into(), "b.flac".into(), 2);

    assert!(state.drop_pending("a"));
    assert!(!state.drop_pending("a"), "повторная отмена — уже false");
    assert_eq!(state.pending_len(), 1);
}

#[test]
fn search_remembers_only_the_count() {
    // ⛔ Регресс: раньше хранились все результаты поиска (тысячи записей),
    // и процесс раздувался до сотен мегабайт.
    let state = State::default();
    state.set_search(vec![
        slskrd::state::SearchHit {
            user: "u".into(),
            path: "a.flac".into(),
            size: 1,
            free_slot: true,
            speed: Some(1),
            attribs: Default::default(),
        };
        5
    ]);
    assert_eq!(state.search(), 5);
}

#[test]
fn stalled_transfers_are_detected_only_when_progress_stops() {
    let state = State::default();
    state.put_download(record("stuck", "running", 1));
    state.put_download(record("moving", "running", 2));
    state.put_download(record("done", "succeeded", 3));

    // У "stuck" прогресса не было ни разу — метка ставится при старте.
    state.note_progress("stuck", 0);
    state.note_progress("moving", 0);

    // Нулевой таймаут = проверка отключена.
    assert!(state.stalled_running(0).is_none(), "0 отключает проверку");

    // Сразу после старта ничего не зависло.
    assert!(state.stalled_running(3600).is_none());

    // Прогресс есть у "moving": его не считаем зависшим никогда.
    state.note_progress("moving", 1024);
    assert!(state
        .stalled_running(3600)
        .is_none_or(|ids| !ids.contains(&"moving".to_owned())));
}

#[test]
fn session_drops_count_each_disconnect() {
    let state = State::default();
    assert_eq!(state.session_drops(), 0, "чистый старт без разрывов");
    assert_eq!(state.record_session_drop(), 1);
    assert_eq!(state.record_session_drop(), 2);
    assert_eq!(state.session_drops(), 2);
}

#[test]
fn search_hit_audio_attribs_are_parsed_from_protocol_codes() {
    use slskrd::state::AudioAttribs;
    let mut map = std::collections::HashMap::new();
    map.insert(0, 1411); // битрейт, кбит/с
    map.insert(1, 245); // длительность, с
    map.insert(2, 0); // VBR = нет
    map.insert(4, 44100); // частота, Гц
    map.insert(5, 16); // разрядность
    let a = AudioAttribs::from_protocol_attribs(&map);
    assert_eq!(a.bitrate, Some(1411));
    assert_eq!(a.duration, Some(245));
    assert_eq!(a.vbr, Some(false));
    assert_eq!(a.sample_rate, Some(44100));
    assert_eq!(a.bit_depth, Some(16));

    // Нули и отсутствие ключей — «пир не сообщил», не ноль.
    let mut zero = std::collections::HashMap::new();
    zero.insert(0, 0);
    zero.insert(1, 0);
    zero.insert(4, 0);
    let b = AudioAttribs::from_protocol_attribs(&zero);
    assert_eq!(b, AudioAttribs::default());
    assert_eq!(b.bitrate, None);
    assert_eq!(b.duration, None);
    assert_eq!(b.sample_rate, None);
}

#[test]
fn remote_queue_position_is_stored_and_cleared_on_progress() {
    let state = State::default();
    state.begin_or_reuse("q1".to_owned(), "peer", "file.flac", 10);
    assert_eq!(state.download("q1").unwrap().queue_position, None);
    state.note_remote_queue_position("q1", Some(7));
    assert_eq!(state.download("q1").unwrap().queue_position, None);
    state.claim_slot("q1");
    state.note_remote_queued("q1");
    state.note_remote_queue_position("q1", Some(3));
    assert_eq!(state.download("q1").unwrap().queue_position, Some(3));
    state.note_progress("q1", 0);
    assert_eq!(state.download("q1").unwrap().queue_position, Some(3));
    state.note_progress("q1", 1024);
    assert_eq!(state.download("q1").unwrap().queue_position, None);
}
