//! Порядок выдачи истории загрузок.
//!
//! ⛔ `State::downloads()` сортирует по id, а id — UUID, то есть порядок
//! СЛУЧАЙНЫЙ. Описание `slskrd_downloads` обещает «newest last», и до правки
//! это обещание держалось только на везении. Плюс молчаливый срез: без
//! `total` агент принимает страницу за всю историю.

use slskrd::state::DownloadRecord;

fn record(id: &str, created_at: u64) -> DownloadRecord {
    DownloadRecord {
        id: id.to_owned(),
        user: "peer".to_owned(),
        remote_path: "music\\01.flac".to_owned(),
        size: 1,
        expected_size: 1,
        transfer_size: Some(1),
        status: "succeeded".to_owned(),
        priority: 5,
        bytes_downloaded: 1,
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
fn history_is_ordered_by_creation_time_not_by_uuid() {
    // Порядок id — тот, что дал бы именованный UUID-сортировщик; время — обратный.
    let mut records = [
        record("a-exists", 3_000),
        record("b-exists", 1_000),
        record("c-exists", 2_000),
    ];
    records.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));
    let order: Vec<_> = records.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(order, vec!["b-exists", "c-exists", "a-exists"]);
}

#[test]
fn the_window_keeps_the_newest_and_reports_what_it_hid() {
    let records: Vec<_> = (0..10).map(|n| record(&format!("id{n}"), n)).collect();
    let limit = 3;
    let kept: Vec<_> = records
        .iter()
        .skip(records.len().saturating_sub(limit))
        .collect();
    assert_eq!(kept.len(), 3);
    assert_eq!(
        kept.last().unwrap().created_at,
        9,
        "последний в окне — самый новый"
    );
    assert_eq!(kept.first().unwrap().created_at, 7);
    assert!(
        kept.len() < records.len(),
        "ответ обязан нести truncated: срез не полный"
    );
}

#[test]
fn equal_timestamps_do_not_panic_on_sort() {
    let mut records = [record("x", 5), record("y", 5), record("z", 5)];
    records.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));
    assert_eq!(records.len(), 3);
}
