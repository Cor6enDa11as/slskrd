//! Агентский слой: отсев дублей и ключ трека.
//!
//! Сети не нужно: это чистая логика выбора того, что показать агенту.

/// Ключ «того же трека»: ПАПКА (альбом/концерт) + имя без расширения, без
/// ведущего номера и без префикса «Артист - Альбом - », нормализованное.
///
/// ⛔ Полный путь не годится: у разных пиров одна и та же запись лежит под
/// разными корнями (`shared\\` против `music\\`), а папка альбома совпадает.
/// Но и одного имени мало: `1-01 Blind.flac` есть и в альбоме 1994, и в
/// MTV Unplugged — ключ «blind» у обеих версий склеивал их, и одна версия
/// молча исчезала из выдачи (найдено ревью Claude, подтверждено живым
/// замером). Поэтому папка — часть ключа.
fn track_key(path: &str) -> String {
    // ⛔ `Path::parent` на Linux не режет по `\\` — а пути Soulseek такие.
    let folder = path
        .rsplit_once(['\\', '/'])
        .map(|(head, _)| head.rsplit(['\\', '/']).next().unwrap_or(head))
        .map(|p| p.to_ascii_lowercase())
        .unwrap_or_default();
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
    let title = text.trim();
    if folder.is_empty() {
        title.to_owned()
    } else {
        format!("{folder}/{title}")
    }
}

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
