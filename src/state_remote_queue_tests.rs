use super::*;
use std::time::{Duration, Instant};

fn running() -> State {
    let state = State::default();
    state.begin_or_reuse("id".into(), "peer", "song.flac", 8);
    assert!(matches!(state.claim_slot("id"), SlotOutcome::Started));
    state.note_progress("id", 0);
    state
}
fn age_progress(state: &State) {
    state
        .inner
        .lock()
        .unwrap()
        .progress
        .get_mut("id")
        .unwrap()
        .1 = Instant::now() - Duration::from_secs(400);
}
fn age_queue(state: &State) -> Instant {
    let at = Instant::now() - Duration::from_secs(1900);
    state
        .inner
        .lock()
        .unwrap()
        .remote_queued
        .insert("id".into(), at);
    at
}

#[test]
fn remote_queue_is_not_a_byte_stall_but_has_a_separate_deadline() {
    let state = running();
    age_progress(&state);
    assert_eq!(state.stalled_running(300).unwrap(), vec!["id"]);
    state.note_remote_queued("id");
    assert!(state.stalled_running(300).is_none());
    assert!(state.expired_remote_queues(1800).is_empty());
    age_queue(&state);
    assert_eq!(state.expired_remote_queues(1800), vec!["id"]);
    assert!(state.expired_remote_queues(0).is_empty());
    assert!(state.stalled_running(0).is_none());
}

#[test]
fn repeated_queued_or_zero_bytes_do_not_extend_queue_budget() {
    let state = running();
    let at = age_queue(&state);
    state.note_remote_queued("id");
    state.note_progress("id", 0);
    assert_eq!(state.inner.lock().unwrap().remote_queued["id"], at);
    assert_eq!(state.expired_remote_queues(1800), vec!["id"]);
}

#[test]
fn first_bytes_switch_to_fresh_progress_budget() {
    let state = running();
    age_progress(&state);
    age_queue(&state);
    state.note_progress("id", 1);
    assert!(state.expired_remote_queues(1800).is_empty());
    assert!(state.stalled_running(300).is_none());
    age_progress(&state);
    assert_eq!(state.stalled_running(300).unwrap(), vec!["id"]);
}

#[test]
fn finalizing_and_terminal_transfers_ignore_late_queue_events() {
    let state = running();
    age_queue(&state);
    assert!(state.begin_finalization("id").is_some());
    assert!(state.expired_remote_queues(1).is_empty());
    state.end_finalization("id");
    state.cancel_result("id", "cancelled".into());
    let before = state.inner.lock().unwrap().progress["id"];
    state.note_progress("id", 5);
    state.note_remote_queued("missing");
    assert!(state.expired_remote_queues(1).is_empty());
    assert_eq!(state.inner.lock().unwrap().progress["id"], before);
    state.trim_history(0);
    let inner = state.inner.lock().unwrap();
    assert!(inner.progress.is_empty());
    assert!(inner.remote_queued.is_empty());
}
