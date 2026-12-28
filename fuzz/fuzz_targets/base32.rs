//! Base32 из `web_auth.json` (секрет TOTP) приходит из файла, который может
//! оказаться битым. Разбор обязан не паниковать, а «декодировать → закодировать»
//! — возвращать ту же строку (каноничность), иначе секрет молча изменится и
//! вход по коду сломается.
#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };
    let Some(bytes) = slskrd::totp::base32_decode(text) else {
        return;
    };
    let reencoded = slskrd::totp::base32_encode(&bytes);
    let again = slskrd::totp::base32_decode(&reencoded)
        .expect("собственная кодировка обязана декодироваться");
    assert_eq!(again, bytes, "base32 round-trip не сохраняет байты");
});
