//! Аутентификация веб-морды: админ-логин с argon2id, cookie-сессии в памяти,
//! мастер первого запуска.
//!
//! Три сущности не смешиваются (ROADMAP п.0): аккаунт Soulseek остаётся в
//! конфиге (`username`/`password`), API-ключ — отдельный секрет для машин
//! (Soulbeet/MCP/CLI), а веб-админ получает СВОЙ пароль, по умолчанию не
//! совпадающий с сетевым. Хеш лежит в `<state_dir>/web_auth.json` (0600),
//! чтобы не переписывать `slskrd.toml` с комментариями.

use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::Argon2;
use serde::{Deserialize, Serialize};

/// Имя cookie сессии. `HttpOnly` — JS её не читает, `SameSite=Strict` — она не
/// уходит с кросс-сайтовых запросов.
pub const SESSION_COOKIE: &str = "slskrd_session";
/// TTL сессии: месяц. Рестарт демона = повторный вход (сессии в памяти).
pub const SESSION_TTL_SECONDS: u64 = 30 * 24 * 60 * 60;
/// Минимальная длина пароля админа.
pub const MIN_PASSWORD_LEN: usize = 8;
/// После стольких неудач подряд вход притормаживается нарастающей паузой.
const MAX_FAILED_BEFORE_BLOCK: u32 = 5;
/// Потолок паузы между попытками.
const MAX_BLOCK_SECONDS: u64 = 300;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredAuth {
    username: String,
    password_hash: String,
    #[serde(default)]
    created_at: u64,
}

#[derive(Default)]
struct Inner {
    stored: Option<StoredAuth>,
    sessions: HashMap<String, Instant>,
    failed: u32,
    blocked_until: Option<Instant>,
}

pub struct WebAuth {
    path: PathBuf,
    /// Логин Soulseek: предлагается в мастере первого запуска как значение по
    /// умолчанию (в UI это подсказка, а не второй источник правды).
    default_username: String,
    /// Пароль Soulseek — только для осознанной галочки «использовать пароль
    /// Soulseek» в мастере. В API он никогда не отдаётся.
    soulseek_password: String,
    inner: Mutex<Inner>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum SetupError {
    AlreadyConfigured,
    UsernameRequired,
    PasswordTooShort,
    Storage(String),
}

#[derive(Debug, PartialEq, Eq)]
pub enum LoginError {
    NotConfigured,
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

fn now_epoch() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl WebAuth {
    /// Загружает состояние админа из `state_dir`. Битый файл не роняет демон:
    /// предупреждение в лог и режим «не настроено» (повторный мастер требует
    /// API-токен, поэтому чужой в сети админа не заберёт).
    pub fn load(state_dir: &str, default_username: &str, soulseek_password: &str) -> Self {
        let path = PathBuf::from(state_dir).join("web_auth.json");
        let stored = match std::fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice::<StoredAuth>(&bytes) {
                Ok(stored) => Some(stored),
                Err(error) => {
                    tracing::warn!(event = "web_auth.corrupt", error = %error, path = %path.display());
                    None
                }
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                tracing::warn!(event = "web_auth.read_failed", error = %error, path = %path.display());
                None
            }
        };
        Self {
            path,
            default_username: default_username.to_owned(),
            soulseek_password: soulseek_password.to_owned(),
            inner: Mutex::new(Inner {
                stored,
                ..Inner::default()
            }),
        }
    }

    /// Экземпляр для тестов/фикстур: без файла и без сетевых кред.
    #[cfg(test)]
    pub fn in_memory() -> Self {
        Self {
            path: PathBuf::new(),
            default_username: String::new(),
            soulseek_password: String::new(),
            inner: Mutex::new(Inner::default()),
        }
    }

    pub fn configured(&self) -> bool {
        self.inner
            .lock()
            .map(|inner| inner.stored.is_some())
            .unwrap_or(false)
    }

    pub fn username(&self) -> Option<String> {
        self.inner
            .lock()
            .ok()
            .and_then(|inner| inner.stored.as_ref().map(|s| s.username.clone()))
    }

    /// Логин по умолчанию для мастера: логин Soulseek, если он известен.
    pub fn default_username(&self) -> &str {
        &self.default_username
    }

    /// Пароль Soulseek из конфига — только для осознанной галочки «использовать
    /// пароль Soulseek» в мастере. Наружу (в API/UI) не отдаётся.
    pub fn soulseek_password(&self) -> &str {
        &self.soulseek_password
    }

    /// Первый запуск: создать админа и сразу выдать сессию.
    pub fn setup(&self, username: &str, password: &str) -> Result<String, SetupError> {
        let username = username.trim();
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| SetupError::Storage("web auth lock poisoned".to_owned()))?;
        if inner.stored.is_some() {
            return Err(SetupError::AlreadyConfigured);
        }
        if username.is_empty() {
            return Err(SetupError::UsernameRequired);
        }
        if password.chars().count() < MIN_PASSWORD_LEN {
            return Err(SetupError::PasswordTooShort);
        }
        // Соль из 16 случайных байт uuid v4 (getrandom). Не тянем rand_core
        // с отдельной фичей: случайность уже есть в зависимостях.
        let salt = SaltString::encode_b64(uuid::Uuid::new_v4().as_bytes())
            .map_err(|error| SetupError::Storage(format!("salt: {error}")))?;
        let hash = Argon2::default()
            .hash_password(password.as_bytes(), &salt)
            .map_err(|error| SetupError::Storage(format!("hash: {error}")))?
            .to_string();
        let stored = StoredAuth {
            username: username.to_owned(),
            password_hash: hash,
            created_at: now_epoch(),
        };
        if let Err(error) = self.persist(&stored) {
            return Err(SetupError::Storage(error));
        }
        inner.stored = Some(stored);
        inner.sessions.clear();
        Ok(self.new_session(&mut inner))
    }

    /// Вход по паролю админа. Счётчик неудач общий для демона (он персональный,
    /// один оператор): после серии ошибок пауза растёт, чтобы перебор не был
    /// бесплатным.
    pub fn login(&self, username: &str, password: &str) -> Result<String, LoginError> {
        let mut inner = self.inner.lock().map_err(|_| LoginError::NotConfigured)?;
        if let Some(until) = inner.blocked_until {
            let now = Instant::now();
            if now < until {
                return Err(LoginError::TooManyAttempts(
                    until.duration_since(now).as_secs().max(1),
                ));
            }
            inner.blocked_until = None;
        }
        let stored = match inner.stored.as_ref() {
            Some(stored) => stored.clone(),
            None => return Err(LoginError::NotConfigured),
        };
        if verify(&stored, username, password) {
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
        let mut inner = self.inner.lock().map_err(|_| LoginError::NotConfigured)?;
        if inner.stored.is_none() {
            return Err(LoginError::NotConfigured);
        }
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

    fn persist(&self, stored: &StoredAuth) -> Result<(), String> {
        if self.path.as_os_str().is_empty() {
            return Ok(());
        }
        let json =
            serde_json::to_vec_pretty(stored).map_err(|error| format!("serialize: {error}"))?;
        let tmp = self.path.with_extension("json.tmp");
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(&tmp)
            .map_err(|error| format!("open {}: {error}", tmp.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = file.set_permissions(std::fs::Permissions::from_mode(0o600));
        }
        file.write_all(&json)
            .map_err(|error| format!("write {}: {error}", tmp.display()))?;
        file.sync_all()
            .map_err(|error| format!("fsync {}: {error}", tmp.display()))?;
        drop(file);
        std::fs::rename(&tmp, &self.path)
            .map_err(|error| format!("rename {}: {error}", self.path.display()))?;
        Ok(())
    }
}

fn verify(stored: &StoredAuth, username: &str, password: &str) -> bool {
    let user_ok = constant_time_eq(stored.username.as_bytes(), username.trim().as_bytes());
    let hash = match PasswordHash::new(&stored.password_hash) {
        Ok(hash) => hash,
        Err(_) => return false,
    };
    let pass_ok = Argon2::default()
        .verify_password(password.as_bytes(), &hash)
        .is_ok();
    // `&`, а не `&&`: обе проверки выполняются всегда.
    user_ok & pass_ok
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "slskrd-webauth-{tag}-{}-{}",
            std::process::id(),
            now_epoch()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn setup_then_login_and_logout() {
        let dir = temp_dir("flow");
        let auth = WebAuth::load(dir.to_str().unwrap(), "souluser", "");
        assert!(!auth.configured());
        let session = auth.setup("admin", "longenough").expect("setup");
        assert!(auth.configured());
        assert!(auth.session_valid(&session));
        assert!(auth.session_valid(&session), "сессия переживает проверки");

        // Повторный мастер запрещён: 409-семантика.
        assert_eq!(
            auth.setup("admin", "longenough").unwrap_err(),
            SetupError::AlreadyConfigured
        );

        // Вход по паролю выдаёт НОВУЮ сессию; старая тоже жива до logout.
        let second = auth.login("admin", "longenough").expect("login");
        assert!(auth.session_valid(&second));
        auth.end_session(&second);
        assert!(!auth.session_valid(&second));
        assert!(auth.session_valid(&session));

        // Пароль сохраняется хешем, файл читается повторной загрузкой.
        let raw = std::fs::read_to_string(dir.join("web_auth.json")).unwrap();
        assert!(!raw.contains("longenough"));
        let reloaded = WebAuth::load(dir.to_str().unwrap(), "souluser", "");
        assert!(
            !reloaded.session_valid(&session),
            "сессии не переживают рестарт"
        );
        assert!(reloaded.configured());
        assert!(reloaded.login("admin", "longenough").is_ok());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn setup_validation() {
        let dir = temp_dir("valid");
        let auth = WebAuth::load(dir.to_str().unwrap(), "", "");
        assert_eq!(
            auth.setup("  ", "longenough").unwrap_err(),
            SetupError::UsernameRequired
        );
        assert_eq!(
            auth.setup("admin", "short").unwrap_err(),
            SetupError::PasswordTooShort
        );
        assert!(!auth.configured(), "неудачный мастер ничего не сохраняет");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn wrong_password_and_rate_limit() {
        let dir = temp_dir("rate");
        let auth = WebAuth::load(dir.to_str().unwrap(), "", "");
        auth.setup("admin", "longenough").unwrap();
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
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn use_soulseek_password_flag_uses_config_secret() {
        let dir = temp_dir("soul");
        let auth = WebAuth::load(dir.to_str().unwrap(), "souluser", "netsecret123");
        assert_eq!(auth.default_username(), "souluser");
        // Галочка «использовать пароль Soulseek» = взять секрет из конфига.
        let session = auth
            .setup(auth.default_username(), "netsecret123")
            .expect("setup");
        assert!(auth.session_valid(&session));
        assert!(auth.login("souluser", "netsecret123").is_ok());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn unconfigured_login_reports_not_configured() {
        let auth = WebAuth::in_memory();
        assert_eq!(
            auth.login("admin", "longenough").unwrap_err(),
            LoginError::NotConfigured
        );
    }
}
