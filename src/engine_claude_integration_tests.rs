//! Integration regressions for admission, queue pumping and retry provenance.
use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

#[tokio::test]
async fn queued_autopick_returns_before_slot_release_and_same_worker_pumps_once() {
    let f = Fixture::new();
    f.occupy();
    let (engine, urgent, normal, client) = f.engine(4);
    let starts = Arc::new(AtomicUsize::new(0));
    let observed = starts.clone();
    let (entered, wait) = mpsc::channel();
    let (go, gate) = mpsc::channel();
    f.spawn(
        &engine,
        urgent,
        normal,
        client,
        Some(Box::new(|| Ok(vec![hit()]))),
        Some(Box::new(move || {
            let n = observed.fetch_add(1, Ordering::SeqCst);
            if n == 1 {
                entered.send(()).unwrap();
                gate.recv().unwrap();
            }
            assert!(n < 2, "the queued id must not be started twice");
        })),
    );
    let (queued, caller, rx) = queued_best(Instant::now() + Duration::from_secs(30));
    engine.tx_urgent.send(queued).unwrap();
    // Old code holds the worker for 15 seconds while this slot stays busy.
    let id = rx.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
    drop(caller);
    let record = f.state.download(&id).unwrap();
    assert_eq!(record.status, "queued");
    assert!(!record.started());
    assert_eq!(f.state.pending_snapshot()[0].0, id);
    assert_eq!(starts.load(Ordering::SeqCst), 1);
    assert!(crate::engine::existing_transfer_dir_for_test(&f.config.download_dir, &id).is_none());
    dispatch_barrier(&engine).await;
    f.state
        .update_download("holder", |r| r.status = "failed".into());
    wait.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(f.state.download(&id).unwrap().status, "running");
    assert_eq!(f.state.active_count(), 1);
    assert!(f.state.pending_snapshot().is_empty());
    go.send(()).unwrap();
    dispatch_barrier(&engine).await;
    engine.shutdown().await.unwrap();
    assert_eq!(starts.load(Ordering::SeqCst), 2);
    assert!(crate::engine::existing_transfer_dir_for_test(&f.config.download_dir, &id).is_some());
    assert_eq!(
        f.state.download(&id).unwrap().query.as_deref(),
        Some("song")
    );
}

#[test]
fn retry_sync_failures_are_linked_persisted_and_duplicate_peers_do_not_eat_budget() {
    let mut f = Fixture::new();
    f.state
        .begin_or_reuse("parent".into(), "old-peer", "song.flac", 8);
    f.state
        .update_download("parent", |r| r.status = "failed".into());
    // mkdir must fail before any vendor call, not a simulated helper failure.
    let blocked = f.dir.join("not-a-directory");
    std::fs::write(&blocked, b"occupied").unwrap();
    f.config.download_dir = blocked.to_string_lossy().into_owned();
    SEARCH.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(|| {
            let mut hits = Vec::new();
            for (peer, count) in [("peer-a", 4), ("peer-b", 1), ("peer-c", 1)] {
                for n in 0..count {
                    let mut h = hit();
                    h.user = peer.into();
                    h.path = format!("{n}/song.flac");
                    hits.push(h);
                }
            }
            Ok(hits)
        }))
    });
    let client = f.client();
    let result = retry_download(&client, &f.state, &f.store, &f.config, "parent");
    SEARCH.with(|hook| *hook.borrow_mut() = None);
    assert!(result.is_err());
    assert!(client.get_all_downloads().is_empty());
    let records = f.store.load().unwrap();
    let attempts: Vec<_> = records
        .iter()
        .filter(|r| r.retry_of.as_deref() == Some("parent"))
        .collect();
    assert_eq!(attempts.len(), 3);
    let peers: std::collections::HashSet<_> = attempts.iter().map(|r| r.user.as_str()).collect();
    assert_eq!(
        peers,
        std::collections::HashSet::from(["peer-a", "peer-b", "peer-c"])
    );
    assert!(attempts
        .iter()
        .all(|r| r.status == "failed" && r.query.is_some()));
    for record in records {
        assert_eq!(record.retry_family.unwrap().attempted_peers.len(), 4);
    }
}

#[test]
fn retry_reused_foreign_id_keeps_ancestry_and_query() {
    let f = Fixture::new();
    f.occupy();
    f.state
        .begin_or_reuse("parent".into(), "old-peer", "song.flac", 8);
    f.state
        .update_download("parent", |r| r.status = "failed".into());
    f.state
        .begin_or_reuse("foreign".into(), "candidate", "song.flac", 8);
    f.state.set_query("foreign", "original query");
    f.state
        .push_pending("foreign".into(), "candidate".into(), "song.flac".into(), 8);
    // Normalize persistence metadata before comparing; adding the record's own
    // root during save is not adoption into the unrelated retry family.
    f.store.save_state(&f.state).unwrap();
    let before = serde_json::to_value(f.state.download("foreign").unwrap()).unwrap();
    SEARCH.with(|hook| *hook.borrow_mut() = Some(Box::new(|| Ok(vec![hit()]))));
    let client = f.client();
    let id = retry_download(&client, &f.state, &f.store, &f.config, "parent").unwrap();
    SEARCH.with(|hook| *hook.borrow_mut() = None);
    assert_eq!(id, "foreign");
    assert_eq!(
        serde_json::to_value(f.state.download("foreign").unwrap()).unwrap(),
        before
    );
    assert!(client.get_all_downloads().is_empty());
}

#[test]
fn retry_old_parent_returns_active_family_member_without_new_attempt() {
    let f = Fixture::new();
    f.occupy();
    f.state
        .begin_or_reuse("parent".into(), "old-peer", "song.flac", 8);
    f.state
        .update_download("parent", |r| r.status = "failed".into());
    SEARCH.with(|hook| *hook.borrow_mut() = Some(Box::new(|| Ok(vec![hit()]))));
    let client = f.client();
    let child = retry_download(&client, &f.state, &f.store, &f.config, "parent").unwrap();
    let count = f.state.downloads().len();
    // Reuse must precede searching/filtering even when every hit would be
    // an already attempted peer (or the network search is unavailable).
    SEARCH.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(|| panic!("search on accepted retry family")))
    });
    let reused = retry_download(&client, &f.state, &f.store, &f.config, "parent").unwrap();
    assert_eq!(reused, child);
    assert_eq!(f.state.downloads().len(), count);
    assert_eq!(f.state.pending_snapshot().len(), 1);
    assert!(client.get_all_downloads().is_empty());
    f.state.drop_pending(&child);
    f.state.update_download(&child, |r| {
        r.status = "succeeded".into();
        r.created_at = 1;
    });
    assert_eq!(
        retry_download(&client, &f.state, &f.store, &f.config, "parent").unwrap(),
        child
    );
    f.state.update_download("parent", |r| r.created_at = 100);
    f.state.trim_history(2);
    assert!(f.state.download(&child).is_none());
    let error = retry_download(&client, &f.state, &f.store, &f.config, "parent").unwrap_err();
    SEARCH.with(|hook| *hook.borrow_mut() = None);
    assert!(error.contains("семейство уже завершено успешно"));
    assert_eq!(f.state.downloads().len(), 2);
}

#[test]
fn retry_broad_query_never_substitutes_a_different_track_or_version() {
    let f = Fixture::new();
    f.occupy();
    f.state
        .begin_or_reuse("original".into(), "old-peer", "Korn/01 Blind.flac", 8);
    f.state.set_query("original", "korn");
    f.state
        .update_download("original", |r| r.status = "failed".into());
    SEARCH.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(|| {
            Ok(vec![
                SearchHit {
                    user: "wrong".into(),
                    path: "Korn/02 Ball Tongue.flac".into(),
                    size: 8,
                    free_slot: true,
                    speed: Some(999),
                    attribs: Default::default(),
                    queue_length: 0,
                    locked_file_count: 0,
                },
                SearchHit {
                    user: "live".into(),
                    path: "Korn/01 Blind Live.flac".into(),
                    size: 8,
                    free_slot: true,
                    speed: Some(998),
                    attribs: Default::default(),
                    queue_length: 0,
                    locked_file_count: 0,
                },
                SearchHit {
                    user: "correct".into(),
                    path: "Other Rip/01 BLIND.flac".into(),
                    size: 10,
                    free_slot: true,
                    speed: Some(1),
                    attribs: Default::default(),
                    queue_length: 0,
                    locked_file_count: 0,
                },
            ])
        }))
    });
    let client = f.client();
    let id = retry_download(&client, &f.state, &f.store, &f.config, "original").unwrap();
    SEARCH.with(|hook| *hook.borrow_mut() = None);
    let record = f.state.download(&id).unwrap();
    assert_eq!(record.user, "correct");
    assert_eq!(record.remote_path, "Other Rip/01 BLIND.flac");
    assert_eq!(record.retry_of.as_deref(), Some("original"));
    assert!(client.get_all_downloads().is_empty());
}
