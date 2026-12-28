//! `destination` приходит от v0-клиента и превращается в путь внутри корня
//! стейджинга. Инварианты, которые обязаны держаться на ЛЮБОМ входе:
//! результат относительный, без `..`, без обратного слэша, без NUL и без
//! пустых компонентов — иначе `land_in_destination` выйдет за корень.
#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };
    let Ok(normalized) = slskrd::slskd_dest::normalize_destination(text) else {
        return;
    };
    assert!(!normalized.is_empty(), "пустой результат нормализации");
    assert!(
        !normalized.starts_with('/'),
        "нормализация вернула абсолютный путь: {normalized:?}"
    );
    assert!(
        !normalized.contains('\\'),
        "в результате остался обратный слэш: {normalized:?}"
    );
    assert!(
        !normalized.contains('\0'),
        "в результате остался NUL: {normalized:?}"
    );
    for part in normalized.split('/') {
        assert!(!part.is_empty(), "пустой компонент: {normalized:?}");
        assert_ne!(part, "..", "компонент `..`: {normalized:?}");
        assert_ne!(part, ".", "компонент `.`: {normalized:?}");
    }
    // Идемпотентность: повторная нормализация ничего не меняет.
    let again = slskrd::slskd_dest::normalize_destination(&normalized)
        .expect("нормализованное значение обязано нормализоваться снова");
    assert_eq!(again, normalized, "нормализация не идемпотентна");
});
