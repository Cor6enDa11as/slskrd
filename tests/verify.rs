//! Проверка целостности скачанного файла.
//!
//! «Completed» от библиотеки означает «передача закончилась», а не «файл
//! целый»: нулевой и обрезанный FLAC проходили как готовые.

use std::io::Write;

fn temp_file(name: &str, bytes: &[u8]) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "slskrd-verify-{}-{name}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(name);
    let mut handle = std::fs::File::create(&path).unwrap();
    handle.write_all(bytes).unwrap();
    path
}

#[test]
fn empty_file_is_rejected() {
    let path = temp_file("empty.flac", b"");
    assert!(slskrd::engine::verify_download(&path).is_err());
}

#[test]
fn truncated_flac_is_rejected() {
    // Меньше четырёх байт — заголовок не читается.
    let path = temp_file("cut.flac", b"fL");
    let error = slskrd::engine::verify_download(&path).unwrap_err();
    assert!(error.contains("обрезан"), "получили: {error}");
}

#[test]
fn file_without_flac_signature_is_rejected() {
    let path = temp_file("fake.flac", b"ID3\x04\x00\x00\x00\x00\x00\x00");
    let error = slskrd::engine::verify_download(&path).unwrap_err();
    assert!(error.contains("не FLAC"), "получили: {error}");
}

#[test]
fn a_real_flac_header_passes() {
    // Сигнатура fLaC + минимальный блок STREAMINFO — дальше содержимое
    // не важно: проверка смотрит только узнаваемость формата.
    let mut bytes = b"fLaC".to_vec();
    bytes.extend_from_slice(&[0u8; 34]);
    let path = temp_file("good.flac", &bytes);
    assert!(slskrd::engine::verify_download(&path).is_ok());
}

#[test]
fn non_flac_formats_are_not_parsed() {
    // MP3 не анализируем — только ненулевой размер.
    let path = temp_file("track.mp3", b"ID3 content here");
    assert!(slskrd::engine::verify_download(&path).is_ok());
}

#[test]
fn missing_file_is_an_error() {
    let path = std::env::temp_dir().join("slskrd-verify-does-not-exist.flac");
    let _ = std::fs::remove_file(&path);
    assert!(slskrd::engine::verify_download(&path).is_err());
}

#[test]
fn truncated_file_shorter_than_expected_is_rejected() {
    // ⛔ Регрессия: библиотека переписывает `size` на то, что сообщил пир, и
    // `Completed` приходит и на оборванную передачу. Валидная сигнатура `fLaC`
    // в начале обрезанного файла проходила проверку — сверяем объём.
    let mut bytes = b"fLaC".to_vec();
    bytes.extend_from_slice(&[0u8; 100]);
    let path = temp_file("short.flac", &bytes);
    let error = slskrd::engine::verify_download_sized(&path, 10_000).unwrap_err();
    assert!(error.contains("недокачано"), "получили: {error}");
    // Ровно столько, сколько ждали, — годится.
    assert!(slskrd::engine::verify_download_sized(&path, 104).is_ok());
}

#[test]
fn unknown_expected_size_skips_the_length_check() {
    let mut bytes = b"fLaC".to_vec();
    bytes.extend_from_slice(&[0u8; 20]);
    let path = temp_file("noexpect.flac", &bytes);
    // 0 = размер неизвестен: сверять не с чем, остаётся только сигнатура.
    assert!(slskrd::engine::verify_download_sized(&path, 0).is_ok());
}

#[test]
fn overwritten_size_does_not_mask_a_short_file() {
    // ⛔ Регрессия из ревью: библиотека перезаписывает `size` тем, что пир
    // сообщил в ходе передачи, поэтому оборванная загрузка даёт равные
    // `size` и `bytes_downloaded`. Сверка обязана идти по `expected_size`
    // (размер из каталога пира) — иначе усечённый FLAC проходит как целый.
    let mut bytes = b"fLaC".to_vec();
    bytes.extend_from_slice(&[0u8; 35]);
    let path = temp_file("masked.flac", &bytes);

    // Как в записи после перезаписи: size = 39 (совпадает с файлом),
    // expected_size = 131 (то, что заявлял каталог пира).
    let expected_from_catalog = 131_u64;
    assert!(
        slskrd::engine::verify_download_sized(&path, expected_from_catalog).is_err(),
        "обрезка обязана ловиться по размеру из каталога"
    );
}
