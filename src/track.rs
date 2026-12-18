//! Ключ «того же трека»: общее правило для API и автоподбора.

/// Ключ «того же трека»: имя без расширения, без ведущего номера и без
/// префикса «Артист - Альбом - », нормализованное.
///
/// ⛔ Сравнивать полные пути нельзя: один трек у разных пиров лежит под разными
/// папками (`peer1\\01 - Blind.flac` и `shared\\Korn - Korn - 01 - Blind.flac`).
/// Агент просит ТРЕК, а не файл.
pub fn track_key(path: &str) -> String {
    // ⛔ Ключ из одного имени файла склеивает РАЗНЫЕ версии трека: на живом
    // замере `1-01 Blind.flac` есть и в альбоме 1994, и в MTV Unplugged 2007
    // — ключ у обоих «blind», и одна версия молча исчезала из выдачи.
    // Папка различает версии (альбом/концерт/сборник), поэтому она — часть
    // ключа. Найдено ревью Claude.
    // ⛔ `std::path::Path` на Linux не считает `\\` разделителем: на живой
    // выборке SOULSEEK пути идут именно так (`shared\\Korn\\1-01...`), и
    // `parent()` вернул бы пустоту. Разбиваем сами, по обоим разделителям.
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
