//! Вход в веб-морду — как в slskd: логин и пароль задаются в конфиге (или
//! переменными окружения), мастер настройки не нужен.
//!
//! Три сущности не смешиваются: аккаунт Soulseek (`username`/`password`) — вход
//! в сеть, `api_token` — машины (Soulbeet/MCP/CLI), `web_username`/
//! `web_password` — браузер. Если веб-пароль не задан, демон генерирует его при
//! старте и кладёт в `<state_dir>/web_password` (0600): окна «кто первый зашёл в
//! сеть, тот админ» не появляется, а логин остаётся тем же, что у slskd —
//! одна форма, никаких мастеров и одноразовых ключей.

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub const SESSION_COOKIE: &str = "slskrd_session";
/// TTL сессии: месяц. Рестарт демона = повторный вход (сессии в памяти).
pub const SESSION_TTL_SECONDS: u64 = 30 * 24 * 60 * 60;
/// После стольких неудач подряд вход притормаживается нарастающей паузой.
const MAX_FAILED_BEFORE_BLOCK: u32 = 5;
/// Потолок паузы между попытками.
const MAX_BLOCK_SECONDS: u64 = 300;

#[derive(Default)]
struct Inner {
    sessions: HashMap<String, Instant>,
    failed: u32,
    blocked_until: Option<Instant>,
}

pub struct WebAuth {
    username: String,
    password: String,
    inner: Mutex<Inner>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum LoginError {
    /// Веб-логин выключен: пароля нет ни в конфиге, ни в файле.
    Disabled,
    BadCredentials,
    TooManyAttempts(u64),
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    diff == 0
}

impl WebAuth {
    /// Собирает креды: `web_username` (пусто — логин Soulseek) и `web_password`
    /// (пусто — `SLSKRD_WEB_PASSWORD`, иначе сгенерированный файл в `state_dir`).
    pub fn load(state_dir: &str, username: &str, password: &str) -> Self {
        let path = PathBuf::from(state_dir).join("web_password");
        let username = if username.trim().is_empty() {
            "admin".to_owned()
        } else {
            username.trim().to_owned()
        };
        let mut password = password.trim().to_owned();
        if password.is_empty() {
            password = match read_password_file(&path) {
                Some(stored) => stored,
                None => {
                    let generated = generate_password();
                    match write_password_file(&path, &generated) {
                        Ok(()) => tracing::info!(
                            event = "web_auth.password_generated",
                            path = %path.display(),
                            "пароль веб-морды сгенерирован — он лежит в этом файле"
                        ),
                        Err(error) => tracing::warn!(
                            event = "web_auth.password_file_failed",
                            error = %error,
                            path = %path.display()
                        ),
                    }
                    generated
                }
            };
        }
        Self {
            username,
            password,
            inner: Mutex::new(Inner::default()),
        }
    }

    /// Экземпляр для тестов/фикстур: креды заданы явно, без файлов.
    #[cfg(test)]
    pub fn in_memory(username: &str, password: &str) -> Self {
        Self {
            username: username.to_owned(),
            password: password.to_owned(),
            inner: Mutex::new(Inner::default()),
        }
    }

    pub fn username(&self) -> &str {
        &self.username
    }

    /// Вход по логину/паролю из конфига. Счётчик неудач общий для демона (он
    /// персональный, один оператор): после серии ошибок пауза растёт, чтобы
    /// перебор не был бесплатным.
    pub fn login(&self, username: &str, password: &str) -> Result<String, LoginError> {
        if self.password.is_empty() {
            return Err(LoginError::Disabled);
        }
        let mut inner = self.inner.lock().map_err(|_| LoginError::Disabled)?;
        if let Some(until) = inner.blocked_until {
            let now = Instant::now();
            if now < until {
                return Err(LoginError::TooManyAttempts(
                    until.duration_since(now).as_secs().max(1),
                ));
            }
            inner.blocked_until = None;
        }
        let user_ok = constant_time_eq(self.username.as_bytes(), username.trim().as_bytes());
        let pass_ok = constant_time_eq(self.password.as_bytes(), password.as_bytes());
        // `&`, а не `&&`: обе проверки выполняются всегда.
        if user_ok & pass_ok {
            inner.failed = 0;
            inner.blocked_until = None;
            return Ok(self.new_session(&mut inner));
        }
        inner.failed = inner.failed.saturating_add(1);
        if inner.failed >= MAX_FAILED_BEFORE_BLOCK {
            let over = inner.failed - MAX_FAILED_BEFORE_BLOCK;
            let seconds = 5u64
                .saturating_mul(1u64 << over.min(6))
                .min(MAX_BLOCK_SECONDS);
            inner.blocked_until = Some(Instant::now() + Duration::from_secs(seconds));
        }
        Err(LoginError::BadCredentials)
    }

    /// Вход по действующему API-ключу: одноразовая миграция старых установок,
    /// у которых UI держал ключ в `localStorage`.
    pub fn session_for_api_key_holder(&self) -> Result<String, LoginError> {
        let mut inner = self.inner.lock().map_err(|_| LoginError::Disabled)?;
        Ok(self.new_session(&mut inner))
    }

    /// Валидна ли сессия; просроченные убираются по ходу проверки.
    pub fn session_valid(&self, id: &str) -> bool {
        let Ok(mut inner) = self.inner.lock() else {
            return false;
        };
        inner
            .sessions
            .retain(|_, created| created.elapsed().as_secs() < SESSION_TTL_SECONDS);
        inner.sessions.contains_key(id)
    }

    pub fn end_session(&self, id: &str) {
        if let Ok(mut inner) = self.inner.lock() {
            inner.sessions.remove(id);
        }
    }

    fn new_session(&self, inner: &mut Inner) -> String {
        inner
            .sessions
            .retain(|_, created| created.elapsed().as_secs() < SESSION_TTL_SECONDS);
        let id = uuid::Uuid::new_v4().to_string();
        inner.sessions.insert(id.clone(), Instant::now());
        id
    }
}

/// Пароль из 64 hex-символов: два uuid v4 (по 122 бита случайности каждый).
fn generate_password() -> String {
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

fn read_password_file(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn write_password_file(path: &Path, password: &str) -> Result<(), String> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .map_err(|error| format!("open {}: {error}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = file.set_permissions(std::fs::Permissions::from_mode(0o600));
    }
    file.write_all(password.as_bytes())
        .and_then(|_| file.write_all(b"\n"))
        .map_err(|error| format!("write {}: {error}", path.display()))?;
    file.sync_all()
        .map_err(|error| format!("fsync {}: {error}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "slskrd-webauth-{tag}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn login_and_logout_with_config_credentials() {
        let auth = WebAuth::in_memory("admin", "longenough");
        let session = auth.login("admin", "longenough").expect("login");
        assert!(auth.session_valid(&session));
        // Логин обрезается по краям — как поле в HTML-форме.
        let second = auth.login("  admin  ", "longenough").expect("login trim");
        assert!(auth.session_valid(&second));
        auth.end_session(&second);
        assert!(!auth.session_valid(&second));
        assert!(auth.session_valid(&session));
    }

    #[test]
    fn wrong_credentials_are_rejected_and_throttled() {
        let auth = WebAuth::in_memory("admin", "longenough");
        assert_eq!(
            auth.login("admin", "wrongpass").unwrap_err(),
            LoginError::BadCredentials
        );
        assert_eq!(
            auth.login("other", "longenough").unwrap_err(),
            LoginError::BadCredentials
        );
        for _ in 0..3 {
            let _ = auth.login("admin", "wrongpass");
        }
        match auth.login("admin", "longenough") {
            Err(LoginError::TooManyAttempts(wait)) => assert!(wait >= 1),
            other => panic!("ожидалась пауза после серии неудач, получено {other:?}"),
        }
    }

    #[test]
    fn generated_password_is_written_0600_and_reused() {
        let dir = temp_dir("gen");
        let auth = WebAuth::load(dir.to_str().unwrap(), "souluser", "");
        assert_eq!(auth.username(), "souluser");
        let path = dir.join("web_password");
        let stored = std::fs::read_to_string(&path).expect("файл пароля создан");
        let stored = stored.trim().to_owned();
        assert_eq!(stored.len(), 64, "32 байта hex");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "пароль не должен быть читаем всем");
        }
        assert!(auth.login("souluser", &stored).is_ok());

        // Повторный старт читает тот же пароль, а не генерирует новый.
        let again = WebAuth::load(dir.to_str().unwrap(), "souluser", "");
        assert!(again.login("souluser", &stored).is_ok());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn explicit_config_password_wins_over_file() {
        let dir = temp_dir("cfg");
        let auth = WebAuth::load(dir.to_str().unwrap(), "webadmin", "fromconfig123");
        assert_eq!(auth.username(), "webadmin");
        assert!(auth.login("webadmin", "fromconfig123").is_ok());
        assert!(!dir.join("web_password").exists(), "файл не нужен");
    }

    #[test]
    fn empty_username_falls_back_to_admin() {
        let dir = temp_dir("noname");
        let auth = WebAuth::load(dir.to_str().unwrap(), "  ", "password123");
        assert_eq!(auth.username(), "admin");
        std::fs::remove_dir_all(&dir).ok();
    }
}
