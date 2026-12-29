//! Агентский слой: отсев дублей и ключ трека.
//!
//! Сети не нужно: это чистая логика выбора того, что показать агенту.

// ⛔ Раньше здесь лежала КОПИЯ `track_key` из `src/track.rs`: тесты проверяли
// копию, а не поставляемый код — и разошлись с ним молча. Теперь берём функцию
// из библиотеки: расхождение невозможно.
use slskrd::track::track_key;

#[test]
fn same_track_from_different_roots_of_one_album_has_one_key() {
    let a = track_key("shared\\Korn\\(1994) Korn\\1-01 Blind.flac");
    let b = track_key("music\\Korn\\(1994) Korn\\01 - Blind.flac");
    assert_eq!(a, b, "корень пира не входит в ключ — только папка альбома");
}

#[test]
fn two_versions_of_one_title_under_different_albums_keep_different_keys() {
    // Живой пример: альбом 1994 и MTV Unplugged 2007, оба «1-01 Blind.flac».
    let studio = track_key("shared\\Korn\\(1994) Korn\\1-01 Blind.flac");
    let unplugged = track_key("shared\\Korn\\(2007) MTV Unplugged\\1-01 Blind.flac");
    assert_ne!(
        studio, unplugged,
        "разные версии трека не должны схлопываться в один ключ"
    );
}

#[test]
fn versions_in_one_folder_keep_different_keys() {
    // Одна папка, один альбом, разные версии: прежний код срезал всё до
    // последнего « - » и обе давали «radio edit» / «extended» — либо, если
    // суффикс совпадал, один и тот же ключ у РАЗНЫХ треков.
    assert_ne!(
        track_key("peer\\Album\\Blind - Radio Edit.flac"),
        track_key("peer\\Album\\Blind - Extended.flac"),
    );
    assert_ne!(
        track_key("peer\\Album\\Blind - Remastered.flac"),
        track_key("peer\\Album\\Gone - Remastered.flac"),
        "суффикс версии не должен становиться ключом: 'blind - remastered' != 'gone - remastered'"
    );
}

#[test]
fn different_tracks_keep_different_keys() {
    assert_ne!(
        track_key("01 - Blind.flac"),
        track_key("02 - Ball Tongue.flac")
    );
    assert_ne!(
        track_key("01 Clown.flac"),
        track_key("01 Clown (live).flac")
    );
}

#[test]
fn dedupe_keeps_one_entry_per_album_track() {
    let paths = [
        "peer1\\Korn\\(1994) Korn\\01 - Blind.flac",
        "peer2\\Korn\\(1994) Korn\\Korn - Blind.flac",
        "peer1\\Korn\\(1994) Korn\\02 - Ball Tongue.flac",
        "peer1\\Korn\\(2007) MTV Unplugged\\01 - Blind.flac",
    ];
    let mut seen = std::collections::HashSet::new();
    let kept: Vec<_> = paths
        .iter()
        .filter(|path| seen.insert(track_key(path)))
        .collect();

    assert_eq!(
        kept.len(),
        3,
        "два пира одного трека → один, две версии → две"
    );
    assert!(kept[0].ends_with("01 - Blind.flac"));
    assert!(
        kept.iter()
            .any(|p| p.ends_with("MTV Unplugged\\01 - Blind.flac")),
        "версия из другого альбома обязана остаться"
    );
}

#[test]
fn lossless_filter_recognises_every_supported_container() {
    let lossless = |p: &str| {
        let lower = p.to_ascii_lowercase();
        [".flac", ".ape", ".wv", ".aiff", ".aif"]
            .iter()
            .any(|ext| lower.ends_with(ext))
    };
    assert!(lossless("a.FLAC"));
    assert!(lossless("b.aiff"));
    assert!(!lossless("c.mp3"));
    assert!(!lossless("d.m4a"));
}
