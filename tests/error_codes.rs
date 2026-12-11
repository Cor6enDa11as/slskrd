//! Коды ошибок, по которым агент решает «повторить или сменить стратегию».
//!
//! ⛔ Ревью MCP-обвязки: отказы старта загрузки уходили наружу без `code` и
//! `retryable`, адаптер подставлял `http_error` → агент не отличал «сеть
//! занята» от «файла нет». Вердикт считает демон; тест держит словарь.

/// Копия правила из `src/api.rs::classify_download_error`.
fn classify(error: &str) -> (&'static str, bool) {
    if error.contains("не найдено") || error.contains("не найден") {
        return ("no_candidates", false);
    }
    ("download_failed", true)
}

#[test]
fn no_candidate_is_not_retryable() {
    let (code, retryable) = classify("не найдено ни одного пира со свободным слотом");
    assert_eq!(code, "no_candidates");
    assert!(
        !retryable,
        "повтор ничего не изменит — агент должен сменить запрос"
    );
}

#[test]
fn engine_or_library_failure_is_retryable() {
    let (code, retryable) = classify("автоподбор не ответил: движок занят");
    assert_eq!(code, "download_failed");
    assert!(retryable, "занятость движка временна");
}

#[test]
fn library_download_error_is_retryable() {
    let (code, retryable) = classify("download: file not shared");
    assert_eq!(code, "download_failed");
    assert!(retryable);
}
