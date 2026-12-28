use super::*;

fn failed(state: &State, id: &str, peer: &str, created_at: u64) {
    state.begin_or_reuse(id.into(), peer, "song.flac", 8);
    state.update_download(id, |r| {
        r.status = "failed".into();
        r.created_at = created_at;
    });
}

fn retry(state: &State, parent: &str, id: &str, peer: &str) -> Result<BeginOutcome, RetryError> {
    state.begin_retry_or_reuse(parent, id.into(), peer, "song.flac", 8, None)
}

fn metadata(state: &State, id: &str) -> RetryFamily {
    state.download(id).unwrap().retry_family.unwrap()
}

fn reload(state: &State) -> State {
    let text = serde_json::to_string(&state.persistence_snapshot().0).unwrap();
    let records: Vec<DownloadRecord> = serde_json::from_str(&text).unwrap();
    let loaded = State::default();
    for record in records.into_iter().rev() {
        loaded.put_download(record);
    }
    loaded
}

#[test]
fn retry_is_linked_before_start_and_first_save_including_sync_failure() {
    let state = State::default();
    failed(&state, "a", "peer-a", 1);
    state.set_query("a", "artist song");
    assert_eq!(
        retry(&state, "a", "b", "peer-b"),
        Ok(BeginOutcome::Created("b".into()))
    );
    // No transport/claim/start has run. Persist through the real Store in an
    // isolated scratch directory, not the live daemon's history.
    let root = std::env::temp_dir();
    let dir = root.join(format!("slskrd-state-retry-{}", uuid::Uuid::new_v4()));
    let store = crate::store::Store::new(&dir);
    store.save_state(&state).unwrap();
    let saved = store.load().unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    let child = saved.iter().find(|r| r.id == "b").unwrap();
    assert_eq!(child.status, "queued");
    assert_eq!(child.retry_of.as_deref(), Some("a"));
    assert_eq!(child.query.as_deref(), Some("artist song"));
    assert_eq!(child.retry_family.as_ref().unwrap().root_id, "a");
    assert_eq!(
        child.retry_family,
        saved.iter().find(|r| r.id == "a").unwrap().retry_family
    );
    assert_eq!(state.retry_family_peers("a"), ["peer-a", "peer-b"]);
    // Synchronous transport refusal changes only the status, never ancestry.
    state.update_active("b", |r| {
        r.status = "failed".into();
        r.error = Some("offline".into());
    });
    let loaded = reload(&state);
    assert_eq!(loaded.download("b").unwrap().retry_of.as_deref(), Some("a"));
    assert_eq!(
        retry(&loaded, "a", "c", "peer-b"),
        Err(RetryError::PeerAlreadyTried("peer-b".into()))
    );
    assert!(loaded.download("c").is_none());
}

#[test]
fn repeated_peer_is_skipped_even_with_a_different_remote_path() {
    let state = State::default();
    failed(&state, "a", "peer-a", 1);
    retry(&state, "a", "b", "peer-b").unwrap();
    state.update_active("b", |r| r.status = "failed".into());
    for _ in 0..3 {
        assert_eq!(
            state.begin_retry_or_reuse(
                "a",
                "duplicate".into(),
                "peer-b",
                "other/song.flac",
                8,
                None
            ),
            Err(RetryError::PeerAlreadyTried("peer-b".into()))
        );
    }
    assert_eq!(state.downloads().len(), 2);
    assert_eq!(
        retry(&state, "a", "c", "peer-c"),
        Ok(BeginOutcome::Created("c".into()))
    );
    assert_eq!(metadata(&state, "a"), metadata(&state, "b"));
    assert_eq!(metadata(&state, "b"), metadata(&state, "c"));
}

#[test]
fn existing_foreign_record_keeps_all_fields_and_ancestry() {
    let state = State::default();
    failed(&state, "a", "peer-a", 1);
    failed(&state, "foreign-root", "foreign-root-peer", 2);
    retry(&state, "foreign-root", "foreign", "peer-b").unwrap();
    state.set_query("foreign", "unrelated query");
    let before = serde_json::to_value(state.download("foreign")).unwrap();
    let foreign_root_before = serde_json::to_value(state.download("foreign-root")).unwrap();
    assert_eq!(
        retry(&state, "a", "b", "peer-b"),
        Ok(BeginOutcome::Existing("foreign".into()))
    );
    assert_eq!(
        serde_json::to_value(state.download("foreign")).unwrap(),
        before
    );
    assert_eq!(
        serde_json::to_value(state.download("foreign-root")).unwrap(),
        foreign_root_before
    );
    assert!(state.download("b").is_none());
    assert_eq!(state.retry_family_peers("a"), ["peer-a"]);
}

#[test]
fn existing_unlinked_queued_record_is_not_attached_to_parent() {
    let state = State::default();
    failed(&state, "a", "peer-a", 1);
    state.begin_or_reuse("foreign".into(), "peer-b", "song.flac", 8);
    let before = serde_json::to_value(state.download("foreign")).unwrap();
    assert_eq!(
        retry(&state, "a", "b", "peer-b"),
        Ok(BeginOutcome::Existing("foreign".into()))
    );
    assert_eq!(
        serde_json::to_value(state.download("foreign")).unwrap(),
        before
    );
}

#[test]
fn trim_serialization_and_load_keep_family_peer_history_on_every_survivor() {
    let state = State::default();
    failed(&state, "a", "peer-a", 1);
    retry(&state, "a", "b", "peer-b").unwrap();
    state.update_active("b", |r| {
        r.status = "failed".into();
        r.created_at = 2;
    });
    retry(&state, "a", "c", "peer-c").unwrap();
    state.update_active("c", |r| {
        r.status = "failed".into();
        r.created_at = 3;
    });
    state.trim_history(2);
    assert!(state.download("a").is_none());
    let loaded = reload(&state);
    for survivor in ["b", "c"] {
        assert_eq!(metadata(&loaded, survivor).root_id, "a");
        assert_eq!(
            loaded.retry_family_peers(survivor),
            ["peer-a", "peer-b", "peer-c"]
        );
        assert_eq!(
            retry(&loaded, survivor, "again-a", "peer-a"),
            Err(RetryError::PeerAlreadyTried("peer-a".into()))
        );
    }
    loaded.trim_history(1);
    let final_state = reload(&loaded);
    assert_eq!(
        retry(&final_state, "c", "d", "peer-d"),
        Ok(BeginOutcome::Created("d".into()))
    );
    assert_eq!(
        final_state.retry_family_peers("d"),
        ["peer-a", "peer-b", "peer-c", "peer-d"]
    );
    assert_eq!(metadata(&final_state, "d").root_id, "a");
}

#[test]
fn bounded_max_rejects_conservatively_without_eviction_and_survives_restart() {
    let state = State::default();
    failed(&state, "root", "peer-0", 1);
    for n in 1..MAX_RETRY_FAMILY_PEERS {
        let id = format!("attempt-{n}");
        assert_eq!(
            retry(&state, "root", &id, &format!("peer-{n}")),
            Ok(BeginOutcome::Created(id.clone()))
        );
        state.update_active(&id, |r| r.status = "failed".into());
    }
    let before = metadata(&state, "root");
    assert_eq!(before.attempted_peers.len(), MAX_RETRY_FAMILY_PEERS);
    assert!(before.saturated);
    assert!(before.attempted_peers.contains(&"peer-0".into()));
    assert_eq!(
        retry(&state, "root", "extra", "peer-extra"),
        Err(RetryError::FamilySaturated)
    );
    assert_eq!(metadata(&state, "root"), before);
    state.trim_history(1);
    let loaded = reload(&state);
    let survivor = loaded.downloads()[0].id.clone();
    assert_eq!(metadata(&loaded, &survivor), before);
    assert_eq!(
        retry(&loaded, &survivor, "extra", "peer-extra"),
        Err(RetryError::FamilySaturated)
    );
    assert_eq!(
        retry(&loaded, &survivor, "again", "peer-0"),
        Err(RetryError::PeerAlreadyTried("peer-0".into()))
    );
}

#[test]
fn repeated_old_parent_reuses_active_or_successful_child() {
    for status in ["queued", "running", "succeeded"] {
        let state = State::default();
        failed(&state, "a", "peer-a", 1);
        retry(&state, "a", "b", "peer-b").unwrap();
        state.update_download("b", |r| r.status = status.into());
        assert_eq!(
            retry(&state, "a", "c", "peer-c"),
            Ok(BeginOutcome::Existing("b".into())),
            "{status}"
        );
        assert!(state.download("c").is_none());
        assert!(!state.retry_family_peers("a").contains(&"peer-c".into()));
    }
}

#[test]
fn trimmed_success_still_blocks_retry_without_returning_a_missing_existing_id() {
    let state = State::default();
    failed(&state, "a", "peer-a", 20);
    retry(&state, "a", "b", "peer-b").unwrap();
    state.update_active("b", |r| {
        r.status = "succeeded".into();
        r.created_at = 1;
    });
    state.trim_history(1);
    let loaded = reload(&state);
    assert!(loaded.download("b").is_none());
    assert_eq!(
        retry(&loaded, "a", "c", "peer-c"),
        Err(RetryError::FamilySucceeded("b".into()))
    );
    assert!(loaded.download("c").is_none());
}

#[test]
fn parent_latest_state_and_id_collision_are_checked_inside_the_operation() {
    let state = State::default();
    assert_eq!(
        retry(&state, "missing", "b", "peer-b"),
        Err(RetryError::ParentNotFound)
    );
    failed(&state, "a", "peer-a", 1);
    for status in ["queued", "running", "succeeded", "cancelled"] {
        state.update_download("a", |r| r.status = status.into());
        assert_eq!(
            retry(&state, "a", "b", "peer-b"),
            Err(RetryError::ParentNotFailed)
        );
    }
    state.update_download("a", |r| r.status = "failed".into());
    failed(&state, "collision", "unrelated", 2);
    let before = serde_json::to_value(state.download("collision")).unwrap();
    assert_eq!(
        retry(&state, "a", "collision", "peer-b"),
        Err(RetryError::IdExists)
    );
    assert_eq!(
        serde_json::to_value(state.download("collision")).unwrap(),
        before
    );
}

#[test]
fn concurrent_retries_create_exactly_one_attempt() {
    let state = std::sync::Arc::new(State::default());
    failed(&state, "a", "peer-a", 1);
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
    let threads: Vec<_> = (0..8)
        .map(|n| {
            let state = state.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                retry(&state, "a", &format!("attempt-{n}"), &format!("peer-{n}"))
            })
        })
        .collect();
    let outcomes: Vec<_> = threads
        .into_iter()
        .map(|t| t.join().unwrap().unwrap())
        .collect();
    assert_eq!(
        outcomes
            .iter()
            .filter(|outcome| matches!(outcome, BeginOutcome::Created(_)))
            .count(),
        1
    );
    assert_eq!(state.downloads().len(), 2);
    assert_eq!(state.retry_family_peers("a").len(), 2);
}

fn legacy_record(id: &str, peer: &str, parent: Option<&str>) -> DownloadRecord {
    // Neither new field is required to deserialize old history.
    let mut value = serde_json::json!({
        "id": id, "user": peer, "remote_path": "song.flac", "size": 8,
        "status": "failed", "bytes_downloaded": 0, "local_path": null, "error": null
    });
    if let Some(parent) = parent {
        value["retry_of"] = parent.into();
    }
    serde_json::from_value(value).unwrap()
}

#[test]
fn late_retry_parent_before_root_load_does_not_saturate_family() {
    let state = State::default();
    // Exact independent-review order: normalize a standalone failed child,
    // attach its not-yet-loaded parent, then load that failed parent.
    state.put_download(legacy_record("child", "peer-child", None));
    state.set_retry_parent("child", "root");
    state.put_download(legacy_record("root", "peer-root", None));
    assert_eq!(
        retry(&state, "child", "new", "peer-new"),
        Ok(BeginOutcome::Created("new".into()))
    );
    for id in ["root", "child", "new"] {
        assert_eq!(metadata(&state, id).root_id, "root");
        assert!(!metadata(&state, id).saturated);
        assert_eq!(
            state.retry_family_peers(id),
            ["peer-child", "peer-new", "peer-root"]
        );
    }
    assert_eq!(
        state.download("child").unwrap().retry_of.as_deref(),
        Some("root")
    );
    assert_eq!(
        state.download("new").unwrap().retry_of.as_deref(),
        Some("child")
    );
}

#[test]
fn late_retry_parent_while_root_missing_survives_reload_without_saturation() {
    let state = State::default();
    state.put_download(legacy_record("child", "peer-child", None));
    state.set_retry_parent("child", "root");
    let loaded = reload(&state);
    assert_eq!(metadata(&loaded, "child").root_id, "root");
    assert!(!metadata(&loaded, "child").saturated);
    loaded.put_download(legacy_record("root", "peer-root", None));
    assert_eq!(
        retry(&loaded, "child", "new", "peer-new"),
        Ok(BeginOutcome::Created("new".into()))
    );
    assert_eq!(metadata(&loaded, "root"), metadata(&loaded, "child"));
    assert!(!metadata(&loaded, "root").saturated);
}

#[test]
fn legacy_chains_recover_in_arbitrary_load_order_with_siblings_and_missing_root() {
    for order in [[0, 1, 2, 3], [3, 2, 1, 0], [2, 0, 3, 1]] {
        let records = [
            legacy_record("a", "peer-a", Some("missing-root")),
            legacy_record("b", "peer-b", Some("a")),
            legacy_record("c", "peer-c", Some("a")),
            legacy_record("d", "peer-d", Some("b")),
        ];
        let state = State::default();
        for index in order {
            state.put_download(records[index].clone());
        }
        for id in ["a", "b", "c", "d"] {
            assert_eq!(metadata(&state, id).root_id, "missing-root");
            assert!(!metadata(&state, id).saturated);
            assert_eq!(
                state.retry_family_peers(id),
                ["peer-a", "peer-b", "peer-c", "peer-d"]
            );
        }
        state.trim_history(1);
        assert_eq!(
            reload(&state).retry_family_peers(&state.downloads()[0].id),
            ["peer-a", "peer-b", "peer-c", "peer-d"]
        );
    }
}

#[test]
fn put_download_cannot_erase_previously_remembered_peers_or_reparent_existing_id() {
    let state = State::default();
    failed(&state, "a", "peer-a", 1);
    retry(&state, "a", "b", "peer-b").unwrap();
    state.update_active("b", |r| r.status = "failed".into());
    retry(&state, "a", "c", "peer-c").unwrap();
    let mut stale = state.download("b").unwrap();
    stale.retry_family = None;
    stale.retry_of = Some("foreign".into());
    state.put_download(stale);
    assert_eq!(state.download("b").unwrap().retry_of.as_deref(), Some("a"));
    assert_eq!(
        state.retry_family_peers("b"),
        ["peer-a", "peer-b", "peer-c"]
    );
    state.set_retry_parent("b", "foreign");
    assert_eq!(state.download("b").unwrap().retry_of.as_deref(), Some("a"));
}

#[test]
fn oversized_loaded_family_is_bounded_and_fail_closed() {
    let state = State::default();
    let mut record = legacy_record("a", "peer-a", None);
    record.retry_family = Some(RetryFamily {
        root_id: "a".into(),
        attempted_peers: (0..MAX_RETRY_FAMILY_PEERS + 10)
            .map(|n| format!("peer-{n}"))
            .collect(),
        saturated: false,
        succeeded_id: None,
    });
    state.put_download(record);
    assert_eq!(
        metadata(&state, "a").attempted_peers.len(),
        MAX_RETRY_FAMILY_PEERS
    );
    assert!(metadata(&state, "a").saturated);
    assert_eq!(
        retry(&state, "a", "b", "peer-fresh"),
        Err(RetryError::FamilySaturated)
    );
}

#[test]
fn loading_an_older_legacy_ancestor_never_evicts_saturated_history() {
    let state = State::default();
    let peers: Vec<_> = (0..MAX_RETRY_FAMILY_PEERS)
        .map(|n| format!("peer-{n}"))
        .collect();
    let mut child = legacy_record("child", "peer-0", Some("root"));
    child.created_at = 100;
    child.retry_family = Some(RetryFamily {
        root_id: "root".into(),
        attempted_peers: peers.clone(),
        saturated: true,
        succeeded_id: None,
    });
    state.put_download(child);
    state.put_download(legacy_record("root", "newly-discovered-peer", None));
    for id in ["root", "child"] {
        assert_eq!(metadata(&state, id).attempted_peers, peers);
        assert!(metadata(&state, id).saturated);
        assert_eq!(
            retry(&state, id, "extra", "newly-discovered-peer"),
            Err(RetryError::FamilySaturated)
        );
    }
}

#[test]
fn legacy_cycle_fails_closed_without_hanging() {
    let state = State::default();
    state.put_download(legacy_record("a", "peer-a", Some("b")));
    state.put_download(legacy_record("b", "peer-b", Some("a")));
    assert_eq!(
        retry(&state, "a", "c", "peer-c"),
        Err(RetryError::FamilySaturated)
    );
}

#[test]
fn api_projection_preserves_status_and_state_with_shared_phase_helpers() {
    let cases = [
        (
            "queued",
            0,
            "queued_local",
            false,
            false,
            // ⛔ Локальное ожидание слота — это «Locally»: очередь у пира живёт
            // на `running` с заполненным `placeInQueue`.
            "Queued, Locally",
        ),
        ("queued", 1, "queued_local", true, false, "Queued, Locally"),
        ("running", 0, "reserved", false, true, "InProgress"),
        ("running", 1, "transferring", true, true, "InProgress"),
        (
            "succeeded",
            0,
            "succeeded",
            false,
            false,
            "Completed, Succeeded",
        ),
        (
            "succeeded",
            8,
            "succeeded",
            true,
            false,
            "Completed, Succeeded",
        ),
        ("failed", 0, "failed", false, false, "Completed, Errored"),
        ("failed", 1, "failed", true, false, "Completed, Errored"),
        (
            "cancelled",
            1,
            "cancelled",
            true,
            false,
            "Completed, Cancelled",
        ),
    ];
    for (status, bytes, phase, started, reserved, compatible_state) in cases {
        let mut record = legacy_record("a", "peer-a", None);
        record.status = status.into();
        record.bytes_downloaded = bytes;
        assert_eq!(record.phase(), phase);
        assert_eq!(record.started(), started);
        assert_eq!(record.slot_reserved(), reserved);
        let projected = serde_json::to_value(SlskdDownload::of(&record)).unwrap();
        assert_eq!(projected["status"], status);
        assert_eq!(projected["State"], compatible_state);
        assert_eq!(projected["phase"], phase);
        assert_eq!(projected["started"], started);
        assert_eq!(projected["slot_reserved"], reserved);
        let stored = serde_json::to_value(&record).unwrap();
        assert!(stored.get("phase").is_none());
        assert!(stored.get("started").is_none());
        assert!(stored.get("slot_reserved").is_none());
    }
}

#[test]
fn download_projection_exposes_audio_attribs() {
    let mut record = legacy_record("a", "peer-a", None);
    record.attribs = AudioAttribs {
        bitrate: Some(1411),
        duration: Some(268),
        vbr: Some(false),
        sample_rate: Some(44_100),
        bit_depth: Some(16),
    };
    let projected = serde_json::to_value(SlskdDownload::of(&record)).unwrap();
    assert_eq!(projected["attribs"]["bitrate"], 1411);
    assert_eq!(projected["attribs"]["duration"], 268);
    assert_eq!(projected["attribs"]["vbr"], false);
    assert_eq!(projected["attribs"]["sample_rate"], 44_100);
    assert_eq!(projected["attribs"]["bit_depth"], 16);
}

#[test]
fn legacy_record_without_attribs_gets_empty_metadata() {
    let record: DownloadRecord = serde_json::from_str(
        r#"{"id":"old","user":"peer","remote_path":"song.flac","size":8,
            "expected_size":8,"transfer_size":8,"status":"queued",
            "bytes_downloaded":0,"local_path":null,"error":null}"#,
    )
    .unwrap();
    assert!(record.attribs.is_empty());
}

#[test]
fn retry_inherits_parent_attribs() {
    let state = State::default();
    failed(&state, "a", "peer-a", 1);
    state.update_download("a", |r| {
        r.attribs.bitrate = Some(1028);
        r.attribs.duration = Some(268);
    });
    assert_eq!(
        retry(&state, "a", "b", "peer-b"),
        Ok(BeginOutcome::Created("b".into()))
    );
    let child = state.download("b").unwrap();
    assert_eq!(child.attribs.bitrate, Some(1028));
    assert_eq!(child.attribs.duration, Some(268));
}

#[test]
fn fill_missing_never_overwrites_known_fields() {
    let mut base = AudioAttribs {
        bitrate: Some(320),
        duration: None,
        ..Default::default()
    };
    base.fill_missing(&AudioAttribs {
        bitrate: Some(128),
        duration: Some(200),
        vbr: Some(true),
        ..Default::default()
    });
    assert_eq!(base.bitrate, Some(320));
    assert_eq!(base.duration, Some(200));
    assert_eq!(base.vbr, Some(true));
}
