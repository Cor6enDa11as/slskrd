//! Список пиров для ленивого переподключения: потолок и выдача пачками.

use slskrd::engine::{PeerBacklog, BACKLOG_MAX, RECONNECT_PER_MINUTE};

#[test]
fn backlog_stops_growing_at_the_cap() {
    let mut backlog = PeerBacklog::default();
    // Один поиск приносит сотни имён — гоняем больше потолка.
    for i in 0..(BACKLOG_MAX + 50) {
        backlog.push(format!("peer{i}"));
    }
    assert_eq!(backlog.queue.len(), BACKLOG_MAX);
    assert_eq!(
        backlog.dropped,
        Some(50),
        "отброшенные надо считать: иначе отсечение незаметно"
    );
}

#[test]
fn oldest_names_are_dropped_first() {
    let mut backlog = PeerBacklog::default();
    for i in 0..BACKLOG_MAX {
        backlog.push(format!("peer{i}"));
    }
    backlog.push("newest".to_owned());

    assert_eq!(backlog.queue.front().map(String::as_str), Some("peer1"));
    assert_eq!(backlog.queue.back().map(String::as_str), Some("newest"));
}

#[test]
fn a_batch_takes_the_limit_and_clears_the_drop_counter() {
    let mut backlog = PeerBacklog::default();
    for i in 0..BACKLOG_MAX {
        backlog.push(format!("peer{i}"));
    }
    // Доливаем сверх потолка: каждое лишнее имя вытесняет старое.
    for i in 0..10 {
        backlog.push(format!("extra{i}"));
    }
    assert_eq!(backlog.dropped, Some(10));

    let batch = backlog.take_batch(RECONNECT_PER_MINUTE);
    assert_eq!(batch.peers.len(), RECONNECT_PER_MINUTE);
    assert_eq!(
        batch.dropped,
        Some(10),
        "счётчик отброшенных отдаётся один раз"
    );
    assert_eq!(backlog.dropped, None, "повторно о нём не сообщаем");
    // Потолка 500, но взяли только 60: под очереди имён ещё осталось.
    assert_eq!(backlog.queue.len(), BACKLOG_MAX - RECONNECT_PER_MINUTE);
}

#[test]
fn batch_from_an_empty_backlog_is_empty() {
    let mut backlog = PeerBacklog::default();
    let batch = backlog.take_batch(RECONNECT_PER_MINUTE);
    assert!(batch.peers.is_empty());
    assert_eq!(batch.dropped, None);
}

#[test]
fn duplicate_peers_are_not_queued_twice_and_are_readded_after_a_batch() {
    let mut backlog = PeerBacklog::default();
    backlog.push("peer_a".to_owned());
    backlog.push("peer_a".to_owned());
    assert_eq!(backlog.queue.len(), 1);
    let batch = backlog.take_batch(RECONNECT_PER_MINUTE);
    assert_eq!(batch.peers, vec!["peer_a".to_owned()]);
    // После выдачи имя снова можно поставить в очередь.
    backlog.push("peer_a".to_owned());
    assert_eq!(backlog.queue.len(), 1);
}
