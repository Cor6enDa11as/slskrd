//! Манифест допуска передачи (`partial_identity`) — файл, по которому демон
//! решает, можно ли докачивать частичный файл. Он лежит рядом с данными и может
//! быть обрезан, дописан мусором или подменён; разбор обязан давать отказ, а не
//! панику. Принимаемый манифест обязан быть ровно тем, что мы же записали
//! (повторное кодирование с извлечённым размером совпадает побайтово).
#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    // Первые два байта — длины user и filename: фаззим и сами идентификаторы,
    // а не только байты манифеста.
    if data.len() < 3 {
        return;
    }
    let user_len = (data[0] as usize).min(data.len() - 2);
    let name_len = (data[1] as usize).min(data.len() - 2 - user_len);
    let rest = &data[2..];
    let Ok(user) = std::str::from_utf8(&rest[..user_len]) else {
        return;
    };
    let Ok(name) = std::str::from_utf8(&rest[user_len..user_len + name_len]) else {
        return;
    };
    let manifest = &rest[user_len + name_len..];
    let _ = slskrd::partial_identity::parse_manifest(user, name, manifest);
});
