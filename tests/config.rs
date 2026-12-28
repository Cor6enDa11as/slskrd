//! Конфиг: валидация токена и границ привязки.

use std::io::Write;

fn load_from(text: &str) -> Result<slskrd::config::Config, String> {
    let dir = std::env::temp_dir().join(format!("slskrd-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    // ⛔ Суффикс из `subsec_nanos()` у двух параллельных тестов совпадал, если
    // они писали в одну микросекунду: файлы перезаписывали друг друга, и тест
    // мог прочитать ЧУЖОЙ конфиг. Наблюдали флейк:
    // `non_loopback_with_token_is_ok: left: "" right: "abc"` при зелёном
    // одиночном прогоне. Путь обязан быть уникальным на вызов.
    let path = dir.join(format!("{}.toml", rand_suffix()));
    std::fs::File::create(&path)
        .unwrap()
        .write_all(text.as_bytes())
        .unwrap();
    slskrd::config::Config::load(path.to_str().unwrap())
}

/// Уникальное имя файла на КАЖДЫЙ вызов, а не «часы с точностью до нано».
///
/// Уникальность обеспечивается счётчиком+потоком: время для этого не годится,
/// две параллельные записи укладываются в один тик.
fn rand_suffix() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{nanos}-{seq}")
}

#[test]
fn remote_queue_timeout_defaults_and_override_are_independent() {
    let default = load_from(BASE).unwrap();
    assert_eq!(default.transfer_timeout_seconds, 300);
    assert_eq!(default.remote_queue_timeout_seconds, 1800);
    let configured = load_from(&format!("{BASE}\nremote_queue_timeout_seconds = 42\n")).unwrap();
    assert_eq!(configured.remote_queue_timeout_seconds, 42);
    assert_eq!(configured.transfer_timeout_seconds, 300);
    let disabled = load_from(&format!("{BASE}\nremote_queue_timeout_seconds = 0\n")).unwrap();
    assert_eq!(disabled.remote_queue_timeout_seconds, 0);
}

const BASE: &str = r#"
username = "tester"
password = "secret"
"#;

#[test]
fn loopback_without_token_is_ok() {
    let config = load_from(&format!("http_bind = \"127.0.0.1:5030\"\n{BASE}")).unwrap();
    assert_eq!(config.http_bind, "127.0.0.1:5030");
    assert!(config.api_token.is_empty());
}

#[test]
fn non_loopback_without_token_is_refused() {
    let error = load_from(&format!("http_bind = \"0.0.0.0:5030\"\n{BASE}")).unwrap_err();
    assert!(
        error.contains("api_token"),
        "ожидали отказ по токену, получили: {error}"
    );
}

#[test]
fn non_loopback_with_token_is_ok() {
    // Токен теперь обязан быть 16..255 печатных ASCII: «abc» на внешнем бинде —
    // это админский доступ, подбираемый за секунды.
    let config = load_from(&format!(
        "http_bind = \"0.0.0.0:5030\"\napi_token = \"0123456789abcdef\"\n{BASE}"
    ))
    .unwrap();
    assert_eq!(config.api_token, "0123456789abcdef");
    let error = load_from(&format!(
        "http_bind = \"0.0.0.0:5030\"\napi_token = \"abc\"\n{BASE}"
    ))
    .unwrap_err();
    assert!(error.contains("api_token"), "{error}");
}

#[test]
fn missing_credentials_is_refused() {
    let error = load_from("http_bind = \"127.0.0.1:5030\"\n").unwrap_err();
    assert!(error.contains("username"), "получили: {error}");
}
