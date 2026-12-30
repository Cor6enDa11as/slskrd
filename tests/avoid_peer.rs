//! Запрет повторять упавшего пира — подбор по ЗАПРОСУ, а не по пути.
//!
//! ⛔ Прежний фильтр (`/api/fetch` → `avoid`) искал текст запроса подстрокой
//! в пути пира. На живой выгрузке (53 провала, 0 совпадений) это не сработало
//! НИ РАЗУ: запрос `korn blind`, путь `music\Korn\1994 - Korn\01 Blind.flac`.
//! Повторный `fetch` звал того же упавшего пира, тот снова отдавал
//! `The user went offline`, и цикл повторялся.

use slskrd::state::{DownloadRecord, State};

fn record(id: &str, user: &str, path: &str) -> DownloadRecord {
    DownloadRecord {
        id: id.to_owned(),
        user: user.to_owned(),
        remote_path: path.to_owned(),
        size: 10,
        expected_size: 10,
        transfer_size: Some(10),
        status: "failed".to_owned(),
        priority: 5,
        bytes_downloaded: 0,
        local_path: None,
        error: Some("The user went offline".to_owned()),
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

/// Правило выбора «кого не звать» — копия из `src/api.rs`.
fn avoid_for(state: &State, query: &str) -> Vec<String> {
    let needle = query.to_ascii_lowercase();
    let mut candidates: Vec<_> = state
        .downloads()
        .into_iter()
        .filter(|record| record.status == "failed")
        .filter(|record| {
            record
                .query
                .as_deref()
                .is_some_and(|q| q.to_ascii_lowercase() == needle)
        })
        .collect();
    candidates.sort_by_key(|a| a.created_at);
    let mut peers: Vec<String> = candidates
        .into_iter()
        .rev()
        .take(25)
        .map(|record| record.user)
        .collect();
    peers.sort();
    peers.dedup();
    peers
}

#[test]
fn a_failed_peer_classified_by_its_query_is_avoided() {
    let state = State::default();
    state.put_download(record(
        "a",
        "radical-yogi-982547",
        "music\\Korn\\1994 - Korn\\01 Blind.flac",
    ));
    state.set_query("a", "korn blind");

    assert_eq!(
        avoid_for(&state, "korn blind"),
        vec!["radical-yogi-982547".to_string()],
        "пир, у которого этот запрос уже провалился, не должен быть выбран снова"
    );
}

#[test]
fn the_matched_query_ignores_case() {
    let state = State::default();
    state.put_download(record("a", "peer", "x.flac"));
    state.set_query("a", "Korn Blind");
    assert_eq!(avoid_for(&state, "korn blind").len(), 1);
}

#[test]
fn a_failure_of_another_track_does_not_block_the_peer() {
    let state = State::default();
    state.put_download(record("a", "peer", "music\\Korn\\01 Blind.flac"));
    state.set_query("a", "korn blind");

    assert!(
        avoid_for(&state, "nirvana teen spirit").is_empty(),
        "чужой провал не повод обходить этого пира"
    );
}

#[test]
fn a_download_without_a_query_is_never_blamed() {
    let state = State::default();
    // Явно заданная загрузка: запроса нет, автоподбор о ней не знает.
    state.put_download(record("a", "peer", "music\\Korn\\01 Blind.flac"));
    assert!(avoid_for(&state, "korn blind").is_empty());
}

#[test]
fn a_successful_record_is_not_avoided() {
    let state = State::default();
    state.put_download(record("a", "peer", "x.flac"));
    state.set_query("a", "korn blind");
    state.update_download_with("a", |rec| rec.status = "succeeded".to_owned());

    assert!(avoid_for(&state, "korn blind").is_empty());
}
