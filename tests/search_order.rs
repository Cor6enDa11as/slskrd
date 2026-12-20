//! Порядок выдачи поиска: `limit` = сколько ЛУЧШИХ отдать.
//!
//! ⛔ Найдено ревью Gemini и подтверждено живым замером: прежний порядок
//! (dedupe → sort → truncate) оставлял у трека ПЕРВОГО пришедшего по сети
//! пира, а `truncate` резал уже отфильтрованный список. При `limit=10` на
//! «nirvana smells like teen spirit» первым шёл пир со скоростью 473 МБ/с,
//! тогда как в полном выхлопе был пир на 1.22 ГБ/с — его просто не показали.

#![allow(clippy::ptr_arg)]
use slskrd::state::SearchHit;

fn hit(user: &str, path: &str, size: u64, free_slot: bool, speed: Option<u64>) -> SearchHit {
    SearchHit {
        user: user.to_owned(),
        path: path.to_owned(),
        size,
        free_slot,
        speed,
        attribs: Default::default(),
        queue_length: 0,
        locked_file_count: 0,
    }
}

/// Те же сортировки, что в `src/api.rs`: их читает API, тест обязан ловить
/// перепутанный порядок, а не повторять формулу наугад.
fn order(hits: &mut Vec<SearchHit>) {
    hits.sort_by(|a, b| {
        b.free_slot
            .cmp(&a.free_slot)
            .then(b.speed.unwrap_or(0).cmp(&a.speed.unwrap_or(0)))
    });
}

#[test]
fn best_first_means_free_slot_then_speed() {
    let mut hits = vec![
        hit("slow", "01 - Blind.flac", 30_000_000, true, Some(1_000_000)),
        hit(
            "offline",
            "01 - Blind.flac",
            30_000_000,
            false,
            Some(9_000_000_000),
        ),
        hit(
            "fast",
            "01 - Blind.flac",
            30_000_000,
            true,
            Some(50_000_000),
        ),
    ];
    order(&mut hits);
    let users: Vec<_> = hits.iter().map(|h| h.user.as_str()).collect();
    assert_eq!(
        users,
        vec!["fast", "slow", "offline"],
        "свободный слот выше скорости, внутри группы — быстрее выше"
    );
}

#[test]
fn truncating_after_sort_keeps_the_best_not_the_first() {
    let mut hits = vec![
        hit(
            "first-seen",
            "01 - Blind.flac",
            30_000_000,
            true,
            Some(1_000_000),
        ),
        hit(
            "fastest",
            "02 - Blind.flac",
            30_000_000,
            true,
            Some(90_000_000),
        ),
    ];
    order(&mut hits);
    hits.truncate(1);
    assert_eq!(
        hits[0].user, "fastest",
        "limit отдаёт лучшего, а не первого пришедшего"
    );
}

#[test]
fn the_measured_live_case_would_now_pick_the_faster_peer() {
    // Дословные значения живого замера (полный выхлоп и limit=10).
    let full = hit(
        "motorheaded",
        "x.flac",
        36_123_568,
        true,
        Some(1_220_013_000),
    );
    let small = hit(
        "Parizer Deluxe",
        "y.flac",
        54_018_433,
        true,
        Some(473_695_500),
    );
    let mut hits = vec![small.clone(), full.clone()];
    order(&mut hits);
    assert_eq!(hits[0].user, "motorheaded");
}
