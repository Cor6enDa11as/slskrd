//! Приоритетные очереди до движка: порядок выдачи и протухание команд.
//!
//! Сети не нужно: проверяется правило выдачи и метка времени.

use std::sync::mpsc;
use std::time::{Duration, Instant};

use slskrd::engine::{next_command, Command, Queued};

fn command(name: &'static str) -> Command {
    let (reply, _rx) = tokio::sync::oneshot::channel();
    Command::Search {
        query: name.to_owned(),
        timeout: None,
        cancel: None,
        reply,
    }
}

fn queued(name: &'static str, age: Duration) -> Queued {
    Queued::new(
        command(name),
        // Instant нельзя сдвинуть назад, поэтому возраст задаём через `now - age`
        // только для уже прошедшего времени.
        Instant::now() - age.min(Duration::from_secs(3600)),
    )
}

fn query_of(queued: &Queued) -> &str {
    match &queued.command {
        Command::Search { query, .. } => query,
        _ => panic!("ожидали Search"),
    }
}

#[test]
fn urgent_command_goes_before_normal_one() {
    let (tx_urgent, rx_urgent) = mpsc::sync_channel(8);
    let (tx_normal, rx_normal) = mpsc::sync_channel(8);

    // Обычный поиск поставлен раньше, срочная команда — позже.
    tx_normal.send(queued("normal", Duration::ZERO)).unwrap();
    tx_urgent.send(queued("urgent", Duration::ZERO)).unwrap();

    let first = next_command(&rx_urgent, &rx_normal, Duration::from_millis(200))
        .expect("должны получить команду")
        .expect("очереди не закрыты");
    assert_eq!(query_of(&first), "urgent", "срочное должно идти первым");

    let second = next_command(&rx_urgent, &rx_normal, Duration::from_millis(200))
        .expect("обычная команда ждёт")
        .expect("очереди не закрыты");
    assert_eq!(query_of(&second), "normal");
}

#[test]
fn nothing_to_do_returns_none_after_the_wait() {
    let (_tx_urgent, rx_urgent) = mpsc::sync_channel::<Queued>(8);
    let (_tx_normal, rx_normal) = mpsc::sync_channel::<Queued>(8);

    let started = Instant::now();
    assert!(next_command(&rx_urgent, &rx_normal, Duration::from_millis(150)).is_none());
    assert!(
        started.elapsed() >= Duration::from_millis(140),
        "ожидание должно реально произойти"
    );
}

#[test]
fn closed_queues_signal_shutdown() {
    let (tx_urgent, rx_urgent) = mpsc::sync_channel::<Queued>(8);
    let (tx_normal, rx_normal) = mpsc::sync_channel::<Queued>(8);
    drop(tx_urgent);
    drop(tx_normal);

    let result = next_command(&rx_urgent, &rx_normal, Duration::from_millis(50));
    assert!(
        matches!(result, Some(None)),
        "обе очереди закрыты — пора выходить"
    );
}

#[test]
fn command_age_is_tracked_from_enqueue() {
    // Watchdog сравнивает возраст с COMMAND_MAX_WAIT: метка должна ставиться
    // в момент постановки, а не в момент исполнения.
    let fresh = queued("a", Duration::ZERO);
    assert!(fresh.queued_at.elapsed() < Duration::from_secs(1));

    let old = queued("b", Duration::from_secs(400));
    assert!(
        old.queued_at.elapsed() > Duration::from_secs(300),
        "400-секундная команда должна считаться протухшей"
    );
}
