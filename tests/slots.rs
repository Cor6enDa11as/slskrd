//! Лимит слотов: проверка и занятие должны быть атомарны.

use slskrd::state::{DownloadRecord, SlotOutcome, State};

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

#[test]
fn claim_slot_takes_a_free_slot() {
    let state = State::default();
    state.set_max_active(2);
    state.put_download(record("a", "queued"));

    assert_eq!(state.claim_slot("a"), SlotOutcome::Started, "слот свободен");
    assert_eq!(state.download("a").unwrap().status, "running");
    assert_eq!(state.active_count(), 1);
}

#[test]
fn claim_slot_over_limit_queues_instead_of_starting() {
    // ⛔ Регресс на живом прогоне: лимит 3, а стартовали 4–6 передач, потому
    // что лимит проверялся ВЫЗЫВАЮЩИМ отдельно от занятия слота.
    let state = State::default();
    state.set_max_active(1);
    state.put_download(record("a", "queued"));
    state.put_download(record("b", "queued"));

    assert_eq!(state.claim_slot("a"), SlotOutcome::Started);
    // ⛔ Сигнал «слотов нет» теперь называет ДЕРЖАТЕЛЯ слота, а не саму
    // отклонённую запись: прежде сообщение выглядело как «ожидает <этот же id>».
    // Что именно запись ушла в очередь, проверяется строкой ниже.
    assert_eq!(
        state.claim_slot("b"),
        SlotOutcome::Deferred("a".to_owned()),
        "слотов нет — сообщение называет, кто держит слот"
    );
    assert_eq!(state.download("b").unwrap().status, "queued");
    assert_eq!(state.pending_len(), 1);
    assert_eq!(state.active_count(), 1);
}

#[test]
fn claim_slot_does_not_queue_twice() {
    let state = State::default();
    state.set_max_active(1);
    state.put_download(record("a", "queued"));
    state.put_download(record("b", "queued"));
    state.claim_slot("a");

    state.claim_slot("b");
    state.claim_slot("b");
    assert_eq!(state.pending_len(), 1, "дубли в очереди не появляются");
}

#[test]
fn a_failed_transfer_frees_its_slot() {
    let state = State::default();
    state.set_max_active(1);
    state.put_download(record("a", "queued"));
    state.put_download(record("b", "queued"));
    state.claim_slot("a");
    state.claim_slot("b");

    state.update_download("a", |r| r.status = "failed".into());
    // Стартовать можно только из `queued`: запись должна существовать.
    state.put_download(record("c", "queued"));

    assert_eq!(
        state.claim_slot("c"),
        SlotOutcome::Started,
        "слот освободился"
    );
}

#[test]
fn slot_holder_is_deterministic() {
    // ⛔ Регрессия (ревью Qwen): держатель слота выбирался через `.find()` по
    // `HashMap` — порядок не гарантирован, и один и тот же запрос при тех же
    // данных называл РАЗНЫЕ id. Берём самого раннего по `created_at`.
    let state = State::default();
    state.set_max_active(2);
    let mut first = record("поздняя", "running");
    first.created_at = 200;
    let mut second = record("ранняя", "running");
    second.created_at = 100;
    state.put_download(first);
    state.put_download(second);
    state.put_download(record("новая", "queued"));

    let holder = match state.claim_slot("новая") {
        SlotOutcome::Deferred(holder) => holder,
        other => panic!("слотов нет: {other:?}"),
    };
    assert_eq!(holder, "ранняя", "держатель — самая ранняя загрузка");
}
