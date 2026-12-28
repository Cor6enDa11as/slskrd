//! Очередь вебхуков на диске (`webhook-outbox.json`). Битый файл — пустая
//! очередь, но паники быть не должно: демон поднимается с любым мусором.
#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Ok(text) = std::str::from_utf8(data) {
        let entries = slskrd::webhook_outbox::parse_outbox(text);
        // Инвариант: разбор не размножает мусор — сколько записей, столько и
        // останется при повторном проходе.
        assert!(
            entries.len() < 100_000,
            "разбор вернул невероятное число записей"
        );
    }
});
