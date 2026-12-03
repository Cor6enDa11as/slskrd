//! Агентский слой: обрезка поиска, отсев дублей, ключ трека.
//!
//! Сети не нужно: это чистая логика выбора того, что показать агенту.

/// Ключ «того же трека»: имя без расширения, без ведущего номера и без
/// префикса «Артист - Альбом - », нормализованное.
///
/// ⛔ Сравнивать полные пути нельзя: один трек у разных пиров лежит под разными
/// папками (`peer1\\01 - Blind.flac` и `shared\\Korn - Korn - 01 - Blind.flac`).
/// Агент просит ТРЕК, а не файл.
fn track_key(path: &str) -> String {
    let name = path
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(path)
        .to_ascii_lowercase();
    let stem = name.rsplit_once('.').map(|(stem, _)| stem).unwrap_or(&name);
    // «01 - Blind», «01. Blind», «01_BLIND» -> «blind»
    let mut text = stem.trim().trim_start_matches(|c: char| c.is_ascii_digit());
    while let Some(rest) = text.strip_prefix(|c: char| " -._".contains(c)) {
        text = rest;
    }
    // «Korn - Korn - 01 - Blind» -> «blind»: срезаем всё до последнего « - ».
    if let Some((_, tail)) = text.rsplit_once(" - ") {
        text = tail;
    }
    let text = text.trim_start_matches(|c: char| c.is_ascii_digit());
    let mut text = text.trim_start_matches(|c: char| " -._".contains(c));
    while let Some(rest) = text.strip_prefix(|c: char| " -._".contains(c)) {
        text = rest;
    }
    text.trim().to_owned()
}

#[test]
fn same_track_from_different_peers_has_one_key() {
    let a = track_key("music\\Korn\\(1994) Korn\\01 - Blind.flac");
    let b = track_key("shared/Korn - Korn - 01 - Blind.FLAC");
    let c = track_key("01. Blind.flac");
    assert_eq!(a, "blind");
    assert_eq!(b, "blind");
    assert_eq!(c, "blind", "ключ не зависит от папки и регистра");
}

#[test]
fn different_tracks_keep_different_keys() {
    assert_ne!(track_key("01 - Blind.flac"), track_key("02 - Ball Tongue.flac"));
    assert_ne!(track_key("01 Clown.flac"), track_key("01 Clown (live).flac"));
}

#[test]
fn dedupe_keeps_only_the_first_candidate_of_each_track() {
    let paths = [
        "peer1\\01 - Blind.flac",
        "peer2\\Korn - Blind.flac",
        "peer1\\02 - Ball Tongue.flac",
    ];
    let mut seen = std::collections::HashSet::new();
    let kept: Vec<_> = paths
        .iter()
        .filter(|path| seen.insert(track_key(path)))
        .collect();

    assert_eq!(kept.len(), 2);
    assert!(kept[0].ends_with("peer1\\01 - Blind.flac"));
    assert!(kept[1].ends_with("02 - Ball Tongue.flac"));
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
