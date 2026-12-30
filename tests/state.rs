//! State: история загрузок, очередь слотов, счётчики.
//!
//! Здесь нет сети: модуль — чистая структура в памяти плюс несколько правил,
//! которые легко нарушить незаметно (и которые мы уже нарушили однажды).

use slskrd::state::{
    peer_rank, CancelOutcome, DownloadRecord, PauseOutcome, PeerStats, PriorityOutcome,
    ReorderError, ResumeOutcome, State, DEFAULT_PRIORITY,
};

fn record(id: &str, status: &str, created_at: u64) -> DownloadRecord {
    DownloadRecord {
        id: id.to_owned(),
        user: "peer".to_owned(),
        remote_path: format!("music/{id}.flac"),
        size: 1_000,
        expected_size: 1_000,
        transfer_size: Some(1_000),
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
        created_at,
        queue_position: None,
        attribs: slskrd::state::AudioAttribs::default(),
        started_at: None,
        finished_at: None,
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

/// ⛔ Успех повтора терялся при удалении: статус меняется через
/// `update_download_with` (семья не нормализуется), а `forget_download` удалял
/// запись как есть — и повтор от исходной записи качал трек заново.
#[test]
fn deleting_the_successful_retry_allows_downloading_again() {
    let state = State::default();
    let mut first = record("a", "failed", 1);
    first.user = "peer-a".to_owned();
    state.put_download(first);

    let mut second = record("b", "queued", 2);
    second.user = "peer-b".to_owned();
    second.retry_of = Some("a".to_owned());
    state.put_download(second);
    // Так статус ставит watcher: без нормализации семьи.
    state.update_download_with("b", |row| row.status = "succeeded".to_owned());

    state.forget_download("b");

    assert!(
        matches!(state.retry_family_existing("a"), Ok(None)),
        "после удаления успешной записи трек снова можно качать"
    );
}

/// ⛔ Разные шкалы в ранжировании: у пира с известной скоростью ранг — тысячи,
/// у пира с неизвестной — голый `quality` ∈ [0, 1]. Надёжный пир с неизвестной
/// скоростью проигрывал любому мусорному с заявкой. Проверяем на числах из ревью.
#[test]
fn a_reliable_peer_without_speed_ranks_above_a_junk_peer() {
    use slskrd::state::peer_rank;

    let reliable = slskrd::state::PeerStats {
        attempts: 50,
        succeeded: 50,
        failed: 0,
        avg_speed_bps: 0.0,
        ..Default::default()
    };
    let junk = slskrd::state::PeerStats {
        attempts: 19,
        succeeded: 0,
        failed: 19,
        avg_speed_bps: 0.0,
        ..Default::default()
    };

    let reliable_rank = peer_rank(Some(&reliable), 0);
    let junk_rank = peer_rank(Some(&junk), 1_000);
    assert!(
        reliable_rank > junk_rank,
        "50 успехов из 50 ({reliable_rank}) должны быть выше 0 из 19 ({junk_rank})"
    );
    // Пир без истории и без скорости больше не получает ранг 0.
    assert!(peer_rank(None, 0) > 0.0, "неизвестная скорость — не ноль");
}

/// ⛔ `timed out` не содержит подстроки `timeout`: os-ошибка 110 и reqwest
/// описывают таймаут именно так, и раньше весь класс падал в «other».
#[test]
fn canonical_timeouts_are_recognised() {
    use slskrd::state::classify_download_error;
    assert_eq!(
        classify_download_error(Some("connection timed out (os error 110)")),
        "timeout"
    );
    assert_eq!(
        classify_download_error(Some("operation timed out")),
        "timeout"
    );
    assert_eq!(classify_download_error(Some("read timeout")), "timeout");
}

/// Терминальное уведомление (webhook + событие) должно уходить РОВНО раз:
/// исход ставят два пути — watcher и сторож зависаний (`cancel_stuck`).
#[test]
fn a_terminal_notice_is_claimed_once() {
    let state = State::default();
    state.put_download(record("a", "failed", 1));

    assert!(
        state.claim_terminal_notice("a"),
        "первый претендент отправляет"
    );
    assert!(
        !state.claim_terminal_notice("a"),
        "второй путь не должен слать дубль"
    );
    // Разные записи независимы.
    assert!(state.claim_terminal_notice("b"));

    // ⛔ `forget_download` не чистил метку: набор `noticed` рос всю жизнь
    // процесса (trim подрезает его только при переполнении истории), и повтор
    // с тем же id уже не получил бы терминальное уведомление.
    state.put_download(record("a", "failed", 1));
    state.forget_download("a");
    assert!(
        state.claim_terminal_notice("a"),
        "удаление записи должно освобождать метку уведомления"
    );
}

/// ⛔ Реконнекту нужен `write`-замок клиента, а живой поиск держит `read` всё
/// время стрима. Без снятия поисков восстановление сессии ждёт конца поиска —
/// и всё это время загрузки стоят.
#[test]
fn live_searches_can_be_cancelled_for_reconnect() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    let state = State::default();
    let first = Arc::new(AtomicBool::new(false));
    let second = Arc::new(AtomicBool::new(false));
    state.register_live_search(&first);
    state.register_live_search(&second);

    assert_eq!(state.cancel_live_searches(), 2);
    assert!(first.load(Ordering::Acquire), "первый поиск снят");
    assert!(second.load(Ordering::Acquire), "второй поиск снят");

    // Завершённый поиск выпадает из списка: регистр не растёт бесконечно.
    drop(first);
    assert_eq!(state.cancel_live_searches(), 1);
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
            queue_length: 0,
            locked_file_count: 0,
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

#[test]
fn priority_defaults_to_middle_and_orders_queue() {
    let state = State::default();
    state.set_max_active(1);
    for id in ["p1", "p2", "p3"] {
        state.put_download(record(id, "queued", 1));
        state.push_pending(id.into(), "peer".into(), format!("{id}.flac"), 10);
    }
    assert_eq!(
        state.download("p1").unwrap().priority,
        DEFAULT_PRIORITY,
        "старая запись без поля priority получает значение по умолчанию"
    );
    assert_eq!(state.set_priority("p2", 9), PriorityOutcome::Updated(9));
    assert_eq!(state.set_priority("p3", 9), PriorityOutcome::Updated(9));
    // p2 и p3 выше p1; между равными приоритетами сохраняется FIFO.
    assert_eq!(state.take_pending_for_slot().unwrap().0, "p2");
    state.update_download("p2", |r| r.status = "succeeded".into());
    assert_eq!(state.take_pending_for_slot().unwrap().0, "p3");
    state.update_download("p3", |r| r.status = "succeeded".into());
    assert_eq!(state.take_pending_for_slot().unwrap().0, "p1");
    assert_eq!(
        state.set_priority("p1", 10),
        PriorityOutcome::OutOfRange,
        "приоритет ограничен 0..=9"
    );
    assert_eq!(state.set_priority("missing", 1), PriorityOutcome::NotFound);
}

#[test]
fn reorder_changes_fifo_within_equal_priority_and_validates_set() {
    let state = State::default();
    state.set_max_active(1);
    for id in ["a", "b", "c"] {
        state.put_download(record(id, "queued", 1));
        state.push_pending(id.into(), "peer".into(), format!("{id}.flac"), 10);
    }
    assert_eq!(
        state
            .reorder_pending(&["c".into(), "a".into()])
            .unwrap_err(),
        ReorderError::Length {
            expected: 3,
            got: 2
        }
    );
    assert_eq!(
        state
            .reorder_pending(&["a".into(), "a".into(), "b".into()])
            .unwrap_err(),
        ReorderError::Duplicate("a".into())
    );
    assert_eq!(
        state
            .reorder_pending(&["a".into(), "b".into(), "x".into()])
            .unwrap_err(),
        ReorderError::Unknown("x".into())
    );
    // Отказ валидации не должен менять очередь.
    assert_eq!(
        state
            .pending_snapshot()
            .iter()
            .map(|entry| entry.0.as_str())
            .collect::<Vec<_>>(),
        vec!["a", "b", "c"]
    );
    assert_eq!(
        state
            .reorder_pending(&["c".into(), "a".into(), "b".into()])
            .unwrap(),
        vec!["c".to_owned(), "a".to_owned(), "b".to_owned()]
    );
    assert_eq!(state.take_pending_for_slot().unwrap().0, "c");
    state.update_download("c", |r| r.status = "succeeded".into());
    assert_eq!(state.take_pending_for_slot().unwrap().0, "a");
}

#[test]
fn pause_running_frees_slot_and_preserves_progress_for_resume() {
    let state = State::default();
    state.set_max_active(1);
    state.put_download(record("hold", "running", 1));
    state.put_download(record("next", "queued", 2));
    state.push_pending("next".into(), "peer".into(), "next.flac".into(), 10);
    state.put_download(record("work", "running", 3));
    state.update_download("work", |r| {
        r.bytes_downloaded = 400;
        r.transfer_size = Some(1_000);
    });

    assert_eq!(
        state.pause_download("work"),
        PauseOutcome::Paused { was_running: true }
    );
    let paused = state.download("work").unwrap();
    assert_eq!(paused.status, "paused");
    assert_eq!(paused.bytes_downloaded, 400);
    assert_eq!(paused.phase(), "paused");
    assert!(!paused.slot_reserved(), "пауза не занимает слот");
    assert_eq!(state.pause_download("work"), PauseOutcome::AlreadyPaused);
    assert_eq!(state.pause_download("missing"), PauseOutcome::NotFound);
    state.put_download(record("done", "succeeded", 4));
    assert_eq!(state.pause_download("done"), PauseOutcome::AlreadyFinished);

    assert_eq!(state.resume_download("work"), ResumeOutcome::Resumed);
    let resumed = state.download("work").unwrap();
    assert_eq!(resumed.status, "queued");
    assert_eq!(resumed.bytes_downloaded, 400);
    assert_eq!(
        state
            .pending_snapshot()
            .iter()
            .filter(|entry| entry.0 == "work")
            .count(),
        1,
        "resume ставит ровно один элемент очереди"
    );
    assert_eq!(state.resume_download("work"), ResumeOutcome::NotPaused);
    assert_eq!(state.resume_download("missing"), ResumeOutcome::NotFound);
}

#[test]
fn pause_queued_removes_pending_and_cancel_paused_is_allowed() {
    let state = State::default();
    state.put_download(record("q", "queued", 1));
    state.push_pending("q".into(), "peer".into(), "q.flac".into(), 10);
    assert_eq!(
        state.pause_download("q"),
        PauseOutcome::Paused { was_running: false }
    );
    assert_eq!(state.pending_len(), 0);
    let (outcome, was_queued) = state.cancel_and_dequeue("q", "cancel paused".into());
    assert_eq!(outcome, CancelOutcome::Cancelled);
    assert!(
        !was_queued,
        "paused передача ещё живёт у вендора: отмена обязана снять её"
    );
    assert_eq!(state.download("q").unwrap().status, "cancelled");
}

#[test]
fn paused_record_is_reused_instead_of_duplicating_same_peer_file() {
    let state = State::default();
    state.begin_or_reuse("a".into(), "peer", "song.flac", 8);
    assert_eq!(
        state.pause_download("a"),
        PauseOutcome::Paused { was_running: false }
    );
    assert_eq!(
        state.begin_or_reuse("b".into(), "peer", "song.flac", 8),
        slskrd::state::BeginOutcome::Existing("a".into())
    );
    assert_eq!(state.find_active("peer", "song.flac").as_deref(), Some("a"));
    assert!(state.download("b").is_none());
}

#[test]
fn retry_child_inherits_parent_priority() {
    let state = State::default();
    state.begin_or_reuse("parent".into(), "peer-a", "song.flac", 8);
    state.set_priority("parent", 8);
    state.update_download("parent", |r| r.status = "failed".into());
    assert_eq!(
        state.begin_retry_or_reuse("parent", "child".into(), "peer-b", "song.flac", 8, None),
        Ok(slskrd::state::BeginOutcome::Created("child".into()))
    );
    assert_eq!(state.download("child").unwrap().priority, 8);
}

#[test]
fn peer_reputation_records_outcomes_and_ranks_history() {
    let state = State::default();
    state.record_peer_success("good", 2_000_000.0, 1000);
    state.record_peer_success("good", 1_000_000.0, 2000);
    let good = state.peer_stats("good").unwrap();
    assert_eq!(good.attempts, 2);
    assert_eq!(good.succeeded, 2);
    assert_eq!(good.failed, 0);
    assert_eq!(good.bytes_ok, 3000);
    assert!((good.avg_speed_bps - 1_700_000.0).abs() < 1.0);

    state.record_peer_failure("bad", true, Some("повреждённый файл: обрезан"));
    let bad = state.peer_stats("bad").unwrap();
    assert_eq!(bad.attempts, 1);
    assert_eq!(bad.failed, 1);
    assert_eq!(bad.corrupt, 1);
    assert_eq!(
        bad.last_error.as_deref(),
        Some("повреждённый файл: обрезан")
    );

    let snapshot = state.peer_snapshot();
    assert!(
        peer_rank(snapshot.get("good"), 500_000) > peer_rank(snapshot.get("bad"), 5_000_000),
        "надёжный пир должен быть выше быстрого, но битого"
    );
    // ⛔ Новичок оценивается той же формулой Лапласа, что и пир с историей:
    // при нуле попыток оценка успеха = (0+1)/(0+2) = 0.5, а не 1.0. Раньше он
    // получал множитель 1.0 и обгонял проверенного пира с 10 успехами из 10.
    assert_eq!(
        peer_rank(None, 1234),
        617.0,
        "новый пир — заявленная скорость с той же априорной оценкой 0.5"
    );
    assert!(peer_rank(snapshot.get("good"), 0) > 0.0);
}

#[test]
fn peer_ban_keeps_stats_and_unban_restores_selection() {
    let state = State::default();
    state.record_peer_success("peer", 1_000_000.0, 500);
    let banned = state.set_peer_ban("peer", true, Some("  битые файлы  "));
    assert!(banned.banned);
    assert_eq!(banned.ban_reason.as_deref(), Some("битые файлы"));
    assert_eq!(banned.succeeded, 1, "бан не стирает статистику");
    let snapshot = state.peer_snapshot();
    assert_eq!(
        peer_rank(snapshot.get("peer"), 9_000_000),
        f64::NEG_INFINITY
    );

    let unbanned = state.set_peer_ban("peer", false, None);
    assert!(!unbanned.banned);
    assert!(unbanned.ban_reason.is_none());
    assert_eq!(unbanned.succeeded, 1);
    assert!(peer_rank(state.peer_snapshot().get("peer"), 1_000_000) > 0.0);
}

#[test]
fn peer_stats_restore_from_snapshot() {
    let state = State::default();
    state.record_peer_failure("peer", true, Some("битый"));
    state.set_peer_ban("peer", true, Some("причина"));
    let saved = state.peer_snapshot();
    let restored = State::default();
    restored.restore_peers(saved);
    let stats = restored.peer_stats("peer").unwrap();
    assert_eq!(stats.corrupt, 1);
    assert!(stats.banned);
    assert_eq!(stats.ban_reason.as_deref(), Some("причина"));
    assert_eq!(restored.peer_stats("missing"), None);
}

#[test]
fn peer_stats_trim_keeps_banned_and_bounds_map() {
    let state = State::default();
    state.set_peer_ban("banned", true, Some("keep"));
    for n in 0..2100 {
        state.record_peer_failure(&format!("peer-{n}"), false, None);
    }
    let snapshot = state.peer_snapshot();
    assert!(snapshot.len() <= slskrd::state::MAX_TRACKED_PEERS);
    assert!(snapshot.contains_key("banned"));
    assert!(snapshot.len() >= 1900);
    // Проверка структуры на всякий случай: stats сериализуется без Option-мусора.
    let json = serde_json::to_value(PeerStats::default()).unwrap();
    assert_eq!(json["attempts"], 0);
    assert!(json.get("ban_reason").is_none());
}
