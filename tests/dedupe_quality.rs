//! Выбор лучшего кандидата внутри группы «один трек».
//!
//! ⛔ Найдено при ревью MCP-обвязки; подтверждено живым замером. Ключ дубля
//! строится из имени файла и слеп к формату, а отсев шёл ДО сортировки —
//! поэтому при `lossless_only` у трека оставался ПЕРВЫЙ пришедший с сети
//! кандидат. На замере с `dedupe=true` в выдаче оказались mp3-рипы по 6 МБ
//! рядом с FLAC'ами, потому что ключ «blind» у них общий.

/// Правило ранжирования: lossless выше lossy, внутри класса — больший файл
/// (при равном кодеке разница — битрейт или тайминг).
fn rank(path: &str, size: u64) -> (u8, u64) {
    let lower = path.to_ascii_lowercase();
    let lossless = [".flac", ".ape", ".wv", ".aiff", ".aif"]
        .iter()
        .any(|ext| lower.ends_with(ext));
    (u8::from(lossless), size)
}

#[test]
fn a_lossless_candidate_wins_over_an_mp3_rip_of_the_same_track() {
    let mp3 = rank("KoRn-KoRn-1994-IRC\\01-korn-blind-irc.mp3", 6_214_971);
    let flac = rank("shared\\Korn\\(1994) Korn\\1-01 Blind.flac", 32_373_872);
    assert!(flac > mp3, "FLAC должен стоять выше mp3 при общем ключе трека");
}

#[test]
fn the_measured_live_pair_keeps_the_flac() {
    // Дословная пара из живого ответа dedupe=true: оба дают ключ «blind».
    let candidates = [
        ("KoRn-Wicked_And_Twisted-1996-PMS\\01-korn-blind-pms.mp3", 6_403_105),
        ("Korn III∶ Remember Who You Are\\14 Blind (live).flac", 38_553_266),
    ];
    let best = candidates
        .iter()
        .map(|(path, size)| (*path, rank(path, *size)))
        .max_by_key(|(_, r)| *r)
        .unwrap();
    assert!(
        best.0.ends_with(".flac"),
        "живой дефект: наверх поднимался mp3"
    );
}

#[test]
fn within_one_codec_the_larger_file_wins() {
    let small = rank("a.FLAC", 32_000_000);
    let large = rank("b.flac", 38_000_000);
    assert!(large > small);
}
