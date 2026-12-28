//! `state.json` — главный вход недоверенных данных с диска: файл может быть
//! обрезан (питание), дописан мусором или подменён. Разбор обязан давать
//! ошибку, а не панику.
#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Ok(text) = std::str::from_utf8(data) {
        let _ = slskrd::store::parse_state(text);
    }
});
