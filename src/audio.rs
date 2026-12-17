//! Один список аудио-расширений для поиска, заказа папок, lossless-фильтров
//! и автоподбора.
//!
//! ⛔ Раньше их было четыре: `search()` не знал `.wav`, `is_audio_file()` знал,
//! автоподбор и `/api`-фильтр упоминали `.ape`/`.wv`, которых поиск не
//! пропускал. Любое изменение форматов должно идти только сюда — регресс
//! `audio_lists_agree` проверяет согласованность.

/// Расширения, которые считаются аудио при поиске и заказе папки.
///
/// `.wav` — несжатый PCM, как `.aiff`; `.ape`/`.wv` — lossless-кодеки,
/// встречаются редко, но если пир их отдаёт, клиент вправе их забрать.
pub const AUDIO_EXTENSIONS: &[&str] = &[
    ".flac", ".mp3", ".m4a", ".aiff", ".aif", ".ogg", ".opus", ".wav", ".ape", ".wv",
];

/// Расширения без потерь (включая несжатый `.wav`).
pub const LOSSLESS_EXTENSIONS: &[&str] = &[".flac", ".ape", ".wv", ".aiff", ".aif", ".wav"];

/// Аудиофайл по расширению пути (регистр не важен).
pub fn is_audio(path: &str) -> bool {
    ends_with_any(path, AUDIO_EXTENSIONS)
}

/// Файл с расширением из списка lossless.
pub fn is_lossless(path: &str) -> bool {
    ends_with_any(path, LOSSLESS_EXTENSIONS)
}

fn ends_with_any(path: &str, extensions: &[&str]) -> bool {
    let lower = path.to_ascii_lowercase();
    extensions.iter().any(|ext| lower.ends_with(ext))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_lists_agree() {
        // Lossless — всегда аудио; иначе поиск отдаст файл, который фильтр
        // считает lossless, но `is_audio` его отбросит ещё раньше.
        for ext in LOSSLESS_EXTENSIONS {
            assert!(
                AUDIO_EXTENSIONS.contains(ext),
                "lossless-расширение {ext} отсутствует в AUDIO_EXTENSIONS"
            );
        }
        for path in [
            "a\\b\\track.flac",
            "track.WAV",
            "x.APE",
            "x.wv",
            "x.mp3",
            "x.m4a",
            "x.ogg",
            "x.opus",
            "x.aiff",
            "x.aif",
        ] {
            assert!(is_audio(path), "{path} должен быть аудио");
        }
        for path in ["cover.jpg", "track.txt", "noext", "track.flac.bak"] {
            assert!(!is_audio(path), "{path} не должен быть аудио");
        }
        assert!(is_lossless("A\\B\\01 - Track.FLAC"));
        assert!(is_lossless("x.wav"));
        assert!(!is_lossless("x.mp3"));
        assert!(!is_lossless("x.ogg"));
    }
}
