//! Ключ «того же трека»: общее правило для API и автоподбора.

/// Сегменты имени папки: разбиваем по « - » и по разделителям слов.
fn folder_segments(folder: &str) -> Vec<String> {
    folder
        .split(" - ")
        .flat_map(|part| part.split([' ', '_', '.']))
        .filter(|token| !token.is_empty())
        .map(str::to_lowercase)
        .collect()
}

/// Снять ведущий номер трека.
///
/// ⛔ Номер — это 1–3 цифры, за которыми идёт разделитель: «-», «.», «_» или
/// (только для нумерованных `01`–`09`) пробел. Безусловное
/// `trim_start_matches(is_ascii_digit)` съедало ЦИФРОВЫЕ НАЗВАНИЯ: «01 - 1979»
/// и «02 - 505» из одного альбома давали один ключ, а файл без папки — пустой
/// ключ, совпадающий со всем. С другой стороны, «01 Blind» (номер + пробел)
/// в рипах встречается постоянно, поэтому нулевой префикс всё-таки снимаем.
fn strip_track_number(text: &str) -> &str {
    let mut rest = text.trim_matches(|c: char| " -._".contains(c));
    loop {
        let digits = rest.len() - rest.trim_start_matches(|c: char| c.is_ascii_digit()).len();
        if digits == 0 || digits > 3 {
            return rest;
        }
        let tail = &rest[digits..];
        let strong = tail.starts_with(['-', '.', '_']);
        let zero_padded = digits == 2 && rest.starts_with('0') && tail.starts_with([' ', '\t']);
        if !(strong || zero_padded) {
            return rest;
        }
        let after = tail.trim_start_matches([' ', '\t', '-', '.', '_']);
        if after.is_empty() {
            return rest;
        }
        rest = after;
    }
}

/// Ключ «того же трека»: папка (альбом/концерт) + имя без расширения, без
/// ведущего номера и без префикса «Артист - Альбом - », нормализованное.
///
/// ⛔ Сравнивать полные пути нельзя: один трек у разных пиров лежит под разными
/// корнями (`shared\\…` против `music\\…`), а папка альбома совпадает. Но и
/// одного имени мало: `1-01 Blind.flac` есть и в альбоме 1994, и в MTV
/// Unplugged 2007 — ключ «blind» у обеих версий склеивал их, и одна версия
/// молча исчезала из выдачи.
pub fn track_key(path: &str) -> String {
    // ⛔ `std::path::Path` на Linux не считает `\\` разделителем: на живой
    // выборке Soulseek пути идут именно так (`shared\\Korn\\1-01...`), и
    // `parent()` вернул бы пустоту. Разбиваем сами, по обоим разделителям.
    let folder = path
        .rsplit_once(['\\', '/'])
        .map(|(head, _)| head.rsplit(['\\', '/']).next().unwrap_or(head))
        // ⛔ `to_ascii_lowercase` не трогает кириллицу: «Группа Крови» и
        // «группа крови» оставались разными ключами — дубли в выдаче.
        .map(|p| p.to_lowercase())
        .unwrap_or_default();
    let name = path
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(path)
        .to_lowercase();
    let stem = name.rsplit_once('.').map(|(stem, _)| stem).unwrap_or(&name);
    let text = strip_track_number(stem);
    // ⛔ Срезать всё до ПОСЛЕДНЕГО « - » нельзя: у «Blind - Radio Edit» и
    // «Gone - Radio Edit» (одна папка, один альбом) ключом становилось
    // «radio edit» — РАЗНЫЕ треки склеивались. Срезаем только ведущие
    // сегменты: номера и повторы имени папки («Korn - Korn - 01 - Blind»).
    let mut segments: Vec<&str> = text.split(" - ").map(str::trim).collect();
    while segments.len() > 1 {
        let first = segments[0];
        let is_number = !first.is_empty() && first.chars().all(|c| c.is_ascii_digit());
        let repeats_folder = !folder.is_empty()
            && folder_segments(&folder)
                .iter()
                .any(|s| s == &first.to_lowercase());
        if is_number || repeats_folder {
            segments.remove(0);
        } else {
            break;
        }
    }
    let joined = segments.join(" - ");
    let title = joined.trim_matches(|c: char| " -._".contains(c));
    // ⛔ Пустой ключ совпадал бы со всем, что тоже дало пусто. Если после
    // чистки ничего не осталось — берём имя файла как есть.
    let neat = |value: &str| value.trim_matches(|c: char| " -._".contains(c)).to_owned();
    let title = if title.is_empty() {
        let fallback = neat(stem);
        if fallback.is_empty() {
            neat(&name)
        } else {
            fallback
        }
    } else {
        title.to_owned()
    };
    let title = title.as_str();
    // Имя без букв/цифр (`.flac`) не даёт ключа вовсе: «unknown» честнее
    // пустой строки, которая совпадает со всем.
    let title = if title.is_empty() { "unknown" } else { title };
    if folder.is_empty() {
        title.to_owned()
    } else {
        format!("{folder}/{title}")
    }
}

#[cfg(test)]
mod tests {
    use super::track_key;

    #[test]
    fn numeric_titles_survive() {
        assert!(track_key("Album\\01 - 1979.flac").ends_with("1979"));
        assert!(track_key("Album\\02 - 505.flac").ends_with("505"));
        assert!(track_key("Album\\99 Luftballons.flac").contains("99 luftballons"));
        assert!(track_key("Album\\1979.flac").ends_with("1979"));
    }

    #[test]
    fn numbering_is_stripped_in_its_usual_forms() {
        for (path, want) in [
            ("Album\\01 - Blind.flac", "album/blind"),
            ("Album\\1-01 Blind.flac", "album/blind"),
            ("Album\\01. Blind.flac", "album/blind"),
            ("Album\\01_BLIND.flac", "album/blind"),
            ("Album\\01 Blind.flac", "album/blind"),
            // Живой вид из Soulseek: артист и альбом повторяются в имени файла,
            // а папка — «(1994) Korn».
            (
                "shared\\Korn\\(1994) Korn\\Korn - Korn - 01 - Blind.flac",
                "(1994) korn/blind",
            ),
        ] {
            assert_eq!(track_key(path), want, "{path}");
        }
    }

    #[test]
    fn key_is_never_empty() {
        // Файл без осмысленного имени: пустой ключ совпадал бы со всем.
        assert!(!track_key(".flac").is_empty());
        // Имя, от которого остались одни разделители, не даёт пустого ключа:
        // в ход идёт имя файла целиком.
        assert!(!track_key("Album\\-.flac").is_empty());
        assert_ne!(track_key("Album\\-.flac"), "album/");
    }
}
