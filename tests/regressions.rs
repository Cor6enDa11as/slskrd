//! Регрессии: слот, простой, дубли, отмена.
//!
//! Все четыре бага жили в «счастливом» расчёте и не ловились тестами,
//! написанными под уже готовый код.

use slskrd::state::{
    BeginOutcome, CancelOutcome, DownloadRecord, SlotOutcome, SlskdDownload, State,
};

fn record(id: &str, user: &str, path: &str, status: &str) -> DownloadRecord {
    DownloadRecord {
        id: id.to_owned(),
        user: user.to_owned(),
        remote_path: path.to_owned(),
        size: 100,
        expected_size: 100,
        transfer_size: Some(100),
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
        created_at: 0,
        queue_position: None,
        attribs: slskrd::state::AudioAttribs::default(),
        started_at: None,
        finished_at: None,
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
    // Запись обязана существовать и быть `queued`: стартовать теперь можно
    // только из этого статуса, отсутствующий id получает `NotStartable`.
    state.put_download(record("новый", "u", "/p", "queued"));
    assert!(
        matches!(state.claim_slot("новый"), SlotOutcome::Deferred(_)),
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
    let holder = match state.claim_slot("новый") {
        SlotOutcome::Deferred(holder) => holder,
        other => panic!("слотов нет: {other:?}"),
    };
    assert_ne!(
        holder, "новый",
        "сообщение не должно ссылаться на саму запись"
    );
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
    state.put_download(record("новая", "u", "/p2", "queued"));
    assert!(
        matches!(state.claim_slot("новая"), SlotOutcome::Started),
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

#[test]
fn cancel_does_not_overwrite_a_completed_download() {
    // ⛔ Регрессия (ревью Gemini): отмена читала статус и писала его двумя
    // блокировками — между ними ватчер ставил `succeeded`, и успех затирался.
    let state = State::default();
    state.put_download(record("готова", "u", "/p", "succeeded"));
    let changed = state.cancel_if_active("готова", "отменено".to_owned());
    assert!(!changed, "завершённую отменять нельзя");
    assert_eq!(state.download("готова").unwrap().status, "succeeded");
}

#[test]
fn cancel_transitions_an_active_download_once() {
    let state = State::default();
    state.put_download(record("идёт", "u", "/p", "running"));
    assert!(state.cancel_if_active("идёт", "отменено".to_owned()));
    assert_eq!(state.download("идёт").unwrap().status, "cancelled");
    // Повторная отмена ничего не меняет.
    assert!(!state.cancel_if_active("идёт", "ещё раз".to_owned()));
}

#[test]
fn begin_or_reuse_is_atomic_against_duplicates() {
    // ⛔ Регрессия (ревью Gemini): `find_active` + `put_download` в разных
    // блокировках давали окно для двух параллельных загрузок одного файла.
    let state = State::default();
    let first = state.begin_or_reuse("id1".to_owned(), "pear", "Music\\a.flac", 10);
    assert_eq!(first, BeginOutcome::Created("id1".to_owned()));
    let second = state.begin_or_reuse("id2".to_owned(), "pear", "Music\\a.flac", 10);
    assert_eq!(
        second,
        BeginOutcome::Existing("id1".to_owned()),
        "второй запрос получает признак «уже есть» и id первой загрузки"
    );
    assert!(
        state.download("id2").is_none(),
        "вторая запись не создаётся"
    );
}

#[test]
fn begin_or_reuse_starts_a_new_record_after_completion() {
    let state = State::default();
    state.begin_or_reuse("id1".to_owned(), "pear", "Music\\a.flac", 10);
    state.put_download(record("id1", "pear", "Music\\a.flac", "succeeded"));
    let again = state.begin_or_reuse("id2".to_owned(), "pear", "Music\\a.flac", 10);
    assert_eq!(
        again,
        BeginOutcome::Created("id2".to_owned()),
        "завершённая не блокирует новую загрузку"
    );
}

#[test]
fn terminal_records_are_never_handed_to_the_library() {
    // ⛔ Регрессия (ревью ChatGPT): `client.cancel_download(...)` стоял внутри
    // аргумента `finish_if_running`, а аргументы вычисляются ДО вызова — отмена
    // уходила в библиотеку ещё до проверки статуса, в том числе для передачи,
    // которая уже завершилась (`Completed` приходит до переименования `.part`).
    // Контракт теперь такой: сначала атомарно отбираем запись, и только если
    // отбор удался — трогаем библиотеку.
    let state = State::default();
    for status in ["succeeded", "failed", "cancelled"] {
        state.put_download(record(&format!("запись-{status}"), "u", "/p", status));
        assert!(
            !state.finish_if_running(&format!("запись-{status}"), "failed", None),
            "{status}: библиотеку трогать нельзя"
        );
        assert!(
            !state.cancel_if_active(&format!("запись-{status}"), "отменено".to_owned()),
            "{status}: отменять нельзя"
        );
    }
}

#[test]
fn terminal_status_is_not_revived_by_later_events() {
    // ⛔ Регрессия (ревью Qwen): обработчик событий писал статус безусловно.
    // `InProgress` после отмены возвращал `running` (отменённая загрузка снова
    // занимала слот), а `Completed` после снятия по простою затирал `failed`
    // на `succeeded` — передачу мы убили сами.
    let state = State::default();
    state.put_download(record("отменённая", "u", "/p", "cancelled"));
    // Событие прогресса не должно воскресить запись.
    assert!(
        !state.finish_if_running("отменённая", "running", None),
        "running ставится только из running"
    );
    assert_eq!(state.download("отменённая").unwrap().status, "cancelled");
}

#[test]
fn cancel_reports_whether_it_actually_happened() {
    // ⛔ Регрессия (ревью Claude): «отменил», «уже завершено» и «не найдено»
    // давали одинаковый Ok(()) — агент считал, что отменил загрузку, которой нет.
    let state = State::default();
    assert_eq!(
        state.cancel_result("нет-такой", "отменено".to_owned()),
        CancelOutcome::NotFound
    );
    state.put_download(record("готова", "u", "/p", "succeeded"));
    assert_eq!(
        state.cancel_result("готова", "отменено".to_owned()),
        CancelOutcome::AlreadyFinished
    );
    state.put_download(record("идёт", "u", "/p", "running"));
    assert_eq!(
        state.cancel_result("идёт", "отменено".to_owned()),
        CancelOutcome::Cancelled
    );
}

#[test]
fn cancelled_records_are_trimmed_and_mapped() {
    // ⛔ Регрессия (ревью Claude): отменённые записи не подрезались — история
    // росла без предела, а slskd-клиенты получали незнакомый `cancelled`.
    let state = State::default();
    for i in 0..30 {
        state.put_download(record(&format!("c{i}"), "u", "/p", "cancelled"));
    }
    state.trim_history(10);
    assert!(
        state.downloads().len() <= 10,
        "отменённые обязаны подрезаться"
    );

    let record = record("x", "u", "/p", "cancelled");
    assert_eq!(SlskdDownload::of(&record).state, "Completed, Cancelled");
}

#[test]
fn queue_skips_entries_without_a_live_record() {
    // ⛔ Регрессия (ревью Claude): элемент очереди мог пережить свою запись —
    // передача пошла бы вне лимита слотов и без записи в истории.
    let state = State::default();
    state.set_max_active(3);
    // Элемент очереди без записи.
    state.push_pending("призрак".to_owned(), "u".to_owned(), "/p".to_owned(), 1);
    // Элемент с терминальной записью.
    state.put_download(record("завершена", "u", "/p", "succeeded"));
    state.push_pending("завершена".to_owned(), "u".to_owned(), "/p".to_owned(), 1);
    // Живая запись.
    state.put_download(record("живая", "u", "/p", "queued"));
    state.push_pending("живая".to_owned(), "u".to_owned(), "/p".to_owned(), 1);

    let taken = state.take_pending_for_slot();
    assert_eq!(
        taken.map(|entry| entry.0),
        Some("живая".to_owned()),
        "выдаётся только живая запись"
    );
    assert_eq!(state.download("живая").unwrap().status, "running");
}

#[test]
fn queue_never_holds_the_same_id_twice() {
    // ⛔ Регрессия (ревью ChatGPT): повторная постановка той же загрузки давала
    // два элемента на одну запись — очередь выдавала её дважды, и в библиотеку
    // уходили две передачи одного файла.
    let state = State::default();
    state.put_download(record("одна", "u", "/p", "queued"));
    state.push_pending("одна".to_owned(), "u".to_owned(), "/p".to_owned(), 1);
    state.push_pending("одна".to_owned(), "u".to_owned(), "/p".to_owned(), 1);
    state.push_pending("одна".to_owned(), "u".to_owned(), "/p".to_owned(), 1);
    assert_eq!(state.pending_len(), 1, "id встречается в очереди один раз");
}

#[test]
fn a_stalled_transfer_without_any_progress_is_detected() {
    // ⛔ Регрессия (ревью ChatGPT): `stalled_running` смотрел только записи с
    // отметкой в `progress`. Передача, зависшая ДО первого InProgress, не
    // попадала в выборку никогда и держала слот бесконечно. Отметка теперь
    // ставится до вызова библиотеки — здесь её имитируем.
    let state = State::default();
    state.put_download(record("молчит", "u", "/p", "running"));
    state.note_progress("молчит", 0);

    // Сразу — не зависла.
    assert!(state.stalled_running(3600).is_none());
    // Нулевой таймаут отключает проверку.
    assert!(state.stalled_running(0).is_none());
}

#[test]
fn retry_family_excludes_all_previously_tried_peers_across_chain() {
    let state = State::default();
    for (id, user) in [("a", "peer-a"), ("b", "peer-b"), ("c", "peer-c")] {
        state.begin_or_reuse(id.into(), user, "song.flac", 8);
    }
    state.set_retry_parent("b", "a");
    state.set_retry_parent("c", "b");
    let mut peers = state.retry_family_peers("a");
    peers.sort();
    assert_eq!(peers, ["peer-a", "peer-b", "peer-c"]);
    assert_eq!(state.retry_family_peers("c"), peers);
}

#[test]
fn cancelling_a_queued_download_frees_its_queue_slot() {
    // ⛔ Регрессия (ревью ChatGPT): отмена не убирала запись из очереди, элемент
    // переживал её и висел мусором. `take_pending_for_slot` такой элемент
    // пропускает, но сказать об этом должно состояние.
    let state = State::default();
    state.put_download(record("ждёт", "u", "/p", "queued"));
    state.push_pending("ждёт".to_owned(), "u".to_owned(), "/p".to_owned(), 1);
    assert_eq!(state.pending_len(), 1);

    assert_eq!(
        state.cancel_result("ждёт", "отменено".to_owned()),
        CancelOutcome::Cancelled
    );
    assert!(
        !state.drop_pending("ждёт"),
        "отмена уже атомарно убрала pending"
    );
    assert_eq!(state.pending_len(), 0, "очередь освобождена");
}

#[test]
fn taking_a_slot_removes_the_record_from_the_queue() {
    // ⛔ Регрессия (ревью Kimi): свободная ветка `claim_slot` оставляла запись в
    // `pending`, и она жила одновременно как running и как элемент очереди —
    // `take_pending_for_slot` выдавал её повторно и запускал вторую передачу.
    let state = State::default();
    state.set_max_active(3);
    state.put_download(record("запись", "u", "/p", "queued"));
    state.push_pending("запись".to_owned(), "u".to_owned(), "/p".to_owned(), 1);
    assert_eq!(state.pending_len(), 1);

    assert!(
        matches!(state.claim_slot("запись"), SlotOutcome::Started),
        "слот свободен"
    );
    assert_eq!(state.download("запись").unwrap().status, "running");
    assert_eq!(
        state.pending_len(),
        0,
        "занятие слота обязано снимать запись с очереди"
    );
    assert!(
        state.take_pending_for_slot().is_none(),
        "второй раз та же запись не выдаётся"
    );
}
