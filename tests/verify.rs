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
