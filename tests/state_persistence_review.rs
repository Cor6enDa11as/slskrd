use slskrd::state::{DownloadRecord, State};

type Pending = (String, String, String, u64);

fn record(id: &str, status: &str, created_at: u64) -> DownloadRecord {
    DownloadRecord {
        id: id.to_owned(),
        user: format!("peer-{id}"),
        remote_path: format!("music\\{id}.flac"),
        size: 123,
        expected_size: 999, // Restoration must compare size, not expected_size.
        transfer_size: Some(123),
        status: status.to_owned(),
        priority: 5,
        bytes_downloaded: 0,
        local_path: None,
        error: None,
        created_at,
        query: None,
        retry_of: None,
        retry_family: None,
        destination: None,
        batch_id: None,
        queue_position: None,
        attribs: slskrd::state::AudioAttribs::default(),
        started_at: None,
        finished_at: None,
    }
}

fn entry(record: &DownloadRecord) -> Pending {
    (
        record.id.clone(),
        record.user.clone(),
        record.remote_path.clone(),
        record.size,
    )
}

#[test]
fn restore_rejects_missing_record() {
    let mut state = State::default();
    assert_eq!(
        state.restore_pending(vec![entry(&record("missing", "queued", 0))]),
        0
    );
    assert!(state.pending_snapshot().is_empty());
    assert!(state.download("missing").is_none());
}

#[test]
fn restore_rejects_terminal_records_without_mutation() {
    let mut state = State::default();
    for status in ["succeeded", "failed", "cancelled"] {
        let saved = record(status, status, 0);
        state.put_download(saved.clone());
        assert_eq!(state.restore_pending(vec![entry(&saved)]), 0);
        assert_eq!(state.download(status).unwrap().status, status);
    }
    assert!(state.pending_snapshot().is_empty());
}

#[test]
fn restore_rejects_each_mismatched_tuple_field_without_resetting_running() {
    for field in ["user", "remote_path", "size"] {
        let mut state = State::default();
        let saved = record("running", "running", 0);
        state.put_download(saved.clone());
        let mut corrupt = entry(&saved);
        match field {
            "user" => corrupt.1 = "wrong-peer".to_owned(),
            "remote_path" => corrupt.2 = "wrong-file.flac".to_owned(),
            "size" => corrupt.3 = saved.expected_size,
            _ => unreachable!(),
        }
        assert_eq!(
            state.restore_pending(vec![corrupt]),
            0,
            "mismatched {field}"
        );
        assert!(state.pending_snapshot().is_empty(), "mismatched {field}");
        assert_eq!(state.download(&saved.id).unwrap().status, "running");
    }
}

#[test]
fn restore_preserves_valid_order_deduplicates_and_dispatches_record_values() {
    let mut state = State::default();
    let existing = record("existing", "queued", 0);
    let first = record("first", "running", 1);
    let second = record("second", "queued", 2);
    for saved in [&existing, &first, &second] {
        state.put_download(saved.clone());
    }
    state.push_pending(
        existing.id.clone(),
        existing.user.clone(),
        existing.remote_path.clone(),
        existing.size,
    );
    let mut corrupt_first = entry(&first);
    corrupt_first.1 = "wrong-peer".to_owned();
    assert_eq!(
        state.restore_pending(vec![
            corrupt_first,
            entry(&first),
            entry(&existing),
            entry(&first),
            entry(&second),
            entry(&second),
        ]),
        2
    );
    assert_eq!(
        state.pending_snapshot(),
        vec![entry(&existing), entry(&first), entry(&second)]
    );
    assert_eq!(state.download(&first.id).unwrap().status, "queued");
    assert_eq!(state.fail_interrupted(), 0);
    for saved in [&existing, &first, &second] {
        assert_eq!(state.take_pending_for_slot(), Some(entry(saved)));
        assert_eq!(state.download(&saved.id).unwrap().status, "running");
    }
    assert_eq!(state.take_pending_for_slot(), None);
    assert_eq!(state.restore_pending(vec![]), 0);
}

#[test]
fn trim_uses_id_to_break_equal_timestamp_ties() {
    // Independent HashMap seeds exercise the tie case without depending on its
    // iteration order; all runs must retain exactly the lexicographically last IDs.
    for _ in 0..8 {
        let state = State::default();
        for index in (0..32).rev() {
            let id = format!("finished-{index:02}");
            let status = ["succeeded", "failed", "cancelled"][index % 3];
            state.put_download(record(&id, status, 100));
        }
        state.trim_history(3);
        let ids: Vec<_> = state
            .downloads()
            .into_iter()
            .map(|saved| saved.id)
            .collect();
        assert_eq!(ids, ["finished-29", "finished-30", "finished-31"]);
    }
}

#[test]
fn trim_orders_by_timestamp_before_id_and_never_removes_active_records() {
    let state = State::default();
    for saved in [
        record("z-old", "succeeded", 1),
        record("a-new", "failed", 2),
        record("queued", "queued", 0),
        record("running", "running", 0),
    ] {
        state.put_download(saved);
    }
    state.trim_history(3);
    assert!(state.download("z-old").is_none());
    assert!(state.download("a-new").is_some());
    state.trim_history(0);
    assert_eq!(
        state
            .downloads()
            .into_iter()
            .map(|saved| saved.id)
            .collect::<Vec<_>>(),
        ["queued", "running"]
    );
}
