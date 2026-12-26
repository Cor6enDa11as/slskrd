//! Идемпотентность постановки загрузки: повторный запрос того же файла с того
//! же пира обязан вернуть ТУ ЖЕ запись, а не завести дубль.
//!
//! Пункт роадмапа P1: «Идемпотентность: повторный fetch/download того же файла
//! возвращает ту же запись, а не дубль». Здесь закреплён контракт
//! `State::begin_or_reuse` — единственного места, где решение «новая запись или
//! существующая» принимается ПОД ОДНОЙ блокировкой. Раздельные проверка и
//! вставка оставляли окно, в котором два параллельных запроса создавали по
//! загрузке (см. комментарий в `src/engine.rs` у вызова).
//!
//! ⚠️ Тест сознательно не дёргает HTTP: путь `/api/v0/.../batches` офлайн не
//! доходит до «переиспользовать», потому что без сети передача сразу падает в
//! `failed`, а проваленную запись переиспользовать нельзя. Проверяется тот
//! слой, который решает вопрос, — состояние.

use slskrd::state::{BeginOutcome, State};

const PEER: &str = "peer_a";
const PATH: &str = "Music\\Artist\\Album\\01 - Track.flac";
const SIZE: u64 = 8_000_000;

fn begin(state: &State, id: &str, peer: &str, path: &str, size: u64) -> BeginOutcome {
    state.begin_or_reuse(id.to_owned(), peer, path, size)
}

fn single_record(state: &State) -> String {
    let records = state.downloads();
    assert_eq!(records.len(), 1, "ожидалась ровно одна запись");
    records[0].id.clone()
}

/// Повтор той же загрузки (агентский retry, повторный batch) не создаёт вторую
/// запись и не сбрасывает прогресс: возвращается id уже идущей.
#[test]
fn the_same_file_from_the_same_peer_reuses_the_running_record() {
    let state = State::default();
    let first = begin(&state, "first", PEER, PATH, SIZE);
    assert_eq!(first, BeginOutcome::Created("first".to_owned()));

    // Имитируем начатую передачу: прогресс уже есть.
    state.update_download("first", |record| {
        record.status = "running".to_owned();
        record.bytes_downloaded = 1_500_000;
    });

    let second = begin(&state, "second", PEER, PATH, SIZE);
    assert_eq!(
        second,
        BeginOutcome::Existing("first".to_owned()),
        "повтор обязан вернуть id существующей записи"
    );
    assert_eq!(single_record(&state), "first", "дубля быть не должно");

    let record = state.download("first").expect("запись на месте");
    assert_eq!(record.bytes_downloaded, 1_500_000, "прогресс не сброшен");
}

/// Очередь и пауза — тоже «файл уже в работе»: переиспользуем, иначе один трек
/// качался бы дважды после каждого переподключения.
#[test]
fn queued_and_paused_records_are_reused() {
    for status in ["queued", "paused"] {
        let state = State::default();
        assert_eq!(
            begin(&state, "held", PEER, PATH, SIZE),
            BeginOutcome::Created("held".to_owned())
        );
        state.update_download("held", |record| record.status = status.to_owned());

        assert_eq!(
            begin(&state, "again", PEER, PATH, SIZE),
            BeginOutcome::Existing("held".to_owned()),
            "статус {status} считается активным"
        );
        assert_eq!(state.downloads().len(), 1, "статус {status}: дубля нет");
    }
}

/// Терминальные исходы НЕ переиспользуются: повтор после провала — это retry,
/// он обязан завести новую запись (у неё своя история и свой пир).
#[test]
fn failed_and_cancelled_records_start_a_fresh_one() {
    for status in ["failed", "cancelled", "succeeded"] {
        let state = State::default();
        begin(&state, "old", PEER, PATH, SIZE);
        state.update_download("old", |record| record.status = status.to_owned());

        assert_eq!(
            begin(&state, "new", PEER, PATH, SIZE),
            BeginOutcome::Created("new".to_owned()),
            "после {status} повтор создаёт новую запись"
        );
        let mut ids: Vec<String> = state.downloads().into_iter().map(|r| r.id).collect();
        ids.sort();
        assert_eq!(ids, vec!["new".to_owned(), "old".to_owned()]);
    }
}

/// Другой пир — другой файл в мире Soulseek: он может отдать его быстрее или
/// целее, поэтому это не дубль.
#[test]
fn the_same_path_from_a_different_peer_is_a_different_record() {
    let state = State::default();
    begin(&state, "from_a", PEER, PATH, SIZE);
    assert_eq!(
        begin(&state, "from_b", "peer_b", PATH, SIZE),
        BeginOutcome::Created("from_b".to_owned())
    );
    assert_eq!(state.downloads().len(), 2);
}

/// Один и тот же удалённый файл у одного пира — это один файл, даже если размер
/// в объявлении отличается (пир сообщает размер в разных местах по-разному).
/// Переиспользуем по идентичности (пир + путь), не по размеру.
#[test]
fn identity_is_peer_and_path_not_the_declared_size() {
    let state = State::default();
    begin(&state, "declared_8m", PEER, PATH, SIZE);
    assert_eq!(
        begin(&state, "declared_7m", PEER, PATH, SIZE - 1_000_000),
        BeginOutcome::Existing("declared_8m".to_owned()),
        "размер не должен превращать тот же файл в новую загрузку"
    );
    assert_eq!(state.downloads().len(), 1);
}

/// ⛔ Каталог назначения — часть ключа переиспользования.
///
/// Без него два заказа одного и того же файла в РАЗНЫЕ каталоги сливались в
/// одну запись: второй клиент получал `201` с чужим id и ждал файл, который
/// приедет не к нему.
#[test]
fn different_destination_is_a_different_transfer() {
    let state = State::default();
    let first = state.begin_or_reuse_in(
        "stage_x".to_owned(),
        "peer",
        "Music\\Album\\01.flac",
        1024,
        Some("/staging/album-X"),
    );
    assert!(matches!(first, BeginOutcome::Created(_)));

    let second = state.begin_or_reuse_in(
        "stage_y".to_owned(),
        "peer",
        "Music\\Album\\01.flac",
        1024,
        Some("/staging/album-Y"),
    );
    assert!(
        matches!(second, BeginOutcome::Created(_)),
        "другой каталог — другой заказ, а не переиспользование: {second:?}"
    );
    assert_eq!(state.downloads().len(), 2);

    // Тот же каталог — переиспользуем: дубля быть не должно.
    let third = state.begin_or_reuse_in(
        "stage_z".to_owned(),
        "peer",
        "Music\\Album\\01.flac",
        1024,
        Some("/staging/album-X"),
    );
    assert!(matches!(third, BeginOutcome::Existing(_)));
    assert_eq!(state.downloads().len(), 2);

    // «В каталог по умолчанию» и «в конкретную папку» — тоже разные ключи.
    let default_dest = state.begin_or_reuse_in(
        "plain".to_owned(),
        "peer",
        "Music\\Album\\01.flac",
        1024,
        None,
    );
    assert!(matches!(default_dest, BeginOutcome::Created(_)));
    assert_eq!(state.downloads().len(), 3);
}

/// Хвостовой пробел не создаёт вторую передачу, но и НЕ обрезает сохранённый
/// путь: путь пира — ключ vendor-а, и настоящее имя с пробелом на конце иначе
/// перестало бы находиться.
#[test]
fn whitespace_is_normalized_for_matching_but_not_for_storage() {
    let state = State::default();
    let first = state.begin_or_reuse_in(
        "raw".to_owned(),
        "peer",
        "Music\\Album\\01.flac ",
        1024,
        None,
    );
    assert!(matches!(first, BeginOutcome::Created(_)));

    let second = state.begin_or_reuse_in(
        "trimmed".to_owned(),
        "peer",
        "Music\\Album\\01.flac",
        1024,
        None,
    );
    assert!(
        matches!(second, BeginOutcome::Existing(_)),
        "тот же файл с пробелом на конце — не новая загрузка: {second:?}"
    );
    assert_eq!(state.downloads().len(), 1);
    assert_eq!(
        state.downloads()[0].remote_path,
        "Music\\Album\\01.flac ",
        "сохранённый путь остаётся ровно таким, каким его отдал пир"
    );
}
