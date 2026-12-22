//! Вход в веб-морду: на первом запуске — стандартная пара `admin`/`admin`,
//! как у slskd; логин и пароль меняются в «Настройках» сервиса.
//!
//! Порядок источников кред: `<state_dir>/web_auth.json` (сменённые в UI,
//! пароль — argon2id) → `web_username`/`web_password` из конфига или
//! `SLSKRD_WEB_USERNAME`/`SLSKRD_WEB_PASSWORD` → встроенные `admin`/`admin`.
//! Файл пишется с режимом 0600, в открытом виде пароль не хранится.

use std::collections::HashMap;
use std::io::Write;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::Argon2;
use serde::{Deserialize, Serialize};

pub const SESSION_COOKIE: &str = "slskrd_session";
/// TTL сессии: месяц. Рестарт демона = повторный вход (сессии в памяти).
pub const SESSION_TTL_SECONDS: u64 = 30 * 24 * 60 * 60;
/// Минимальная длина нового пароля, который выбирает владелец.
pub const MIN_PASSWORD_LEN: usize = 8;
/// Стандартная пара первого запуска (как у slskd); меняется в «Настройках».
pub const DEFAULT_USERNAME: &str = "admin";
pub const DEFAULT_PASSWORD: &str = "admin";
/// После стольких неудач подряд вход притормаживается нарастающей паузой.
const MAX_FAILED_BEFORE_BLOCK: u32 = 5;
/// Потолок паузы между попытками.
const MAX_BLOCK_SECONDS: u64 = 300;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Stored {
    username: String,
    password_hash: String,
}

#[derive(Default)]
struct Inner {
    stored: Option<Stored>,
    sessions: HashMap<String, Instant>,
    failed: u32,
    blocked_until: Option<Instant>,
    /// Неудачи по каждому адресу: один упорный клиент не блокирует вход
    /// остальным (за прокси здесь будет адрес прокси — общий счётчик выше).
    failed_by_ip: HashMap<IpAddr, (u32, Option<Instant>)>,
}

pub struct WebAuth {
    path: PathBuf,
    /// Креды из конфига/окружения: действуют, пока в UI ничего не сменили.
    config_user: Option<String>,
    config_password: Option<String>,
    inner: Mutex<Inner>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum LoginError {
    BadCredentials,
    TooManyAttempts(u64),
}

#[derive(Debug, PartialEq, Eq)]
pub enum CredentialsError {
    /// Текущий пароль не подошёл.
    BadCurrent,
    UsernameRequired,
    PasswordTooShort,
    Storage(String),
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
    pub fn load(state_dir: &str, username: &str, password: &str) -> Self {
        let path = PathBuf::from(state_dir).join("web_auth.json");
        let stored = std::fs::read(&path).ok().and_then(|bytes| {
            match serde_json::from_slice::<Stored>(&bytes) {
                Ok(stored) => Some(stored),
                Err(error) => {
                    tracing::warn!(
                        event = "web_auth.corrupt",
                        error = %error,
                        path = %path.display()
                    );
                    None
                }
            }
        });
        // Пара из конфига действует только ЦЕЛИКОМ: логин без пароля не должен
        // переименовывать встроенного admin, иначе мастер «Настройки» просит
        // текущий пароль у несуществующего пользователя.
        let config_password = (!password.trim().is_empty()).then(|| password.trim().to_owned());
        let config_user = config_password.as_ref().and_then(|_| {
            let name = username.trim();
            (!name.is_empty()).then(|| name.to_owned())
        });
        Self {
            path,
            config_user,
            config_password,
            inner: Mutex::new(Inner {
                stored,
                ..Inner::default()
            }),
        }
    }

    /// Экземпляр для тестов/фикстур: креды заданы явно, без файлов.
    #[cfg(test)]
    pub fn in_memory(username: &str, password: &str) -> Self {
        Self {
            path: PathBuf::new(),
            config_user: Some(username.to_owned()),
            config_password: Some(password.to_owned()),
            inner: Mutex::new(Inner::default()),
        }
    }

    /// Экземпляр первого запуска: встроенная пара admin/admin.
    #[cfg(test)]
    pub fn in_memory_default() -> Self {
        Self {
            path: PathBuf::new(),
            config_user: None,
            config_password: None,
            inner: Mutex::new(Inner::default()),
        }
    }

    pub fn username(&self) -> String {
        if let Ok(inner) = self.inner.lock() {
            if let Some(stored) = inner.stored.as_ref() {
                return stored.username.clone();
            }
        }
        self.config_user
            .clone()
            .unwrap_or_else(|| DEFAULT_USERNAME.to_owned())
    }

    /// true, пока действует встроенная пара admin/admin: UI показывает
    /// предупреждение, пока пароль не сменён.
    pub fn is_default_password(&self) -> bool {
        let stored_absent = self
            .inner
            .lock()
            .map(|inner| inner.stored.is_none())
            .unwrap_or(false);
        stored_absent && self.config_password.is_none()
    }

    /// Вход. Счётчик неудач общий для демона (он персональный, один оператор):
    /// после серии ошибок пауза растёт, чтобы перебор не был бесплатным.
    pub fn login(
        &self,
        ip: Option<IpAddr>,
        username: &str,
        password: &str,
    ) -> Result<String, LoginError> {
        let mut inner = self.inner.lock().map_err(|_| LoginError::BadCredentials)?;
        if let Some(wait) = blocked_for(&inner, ip) {
            return Err(LoginError::TooManyAttempts(wait));
        }
        if self.verify(&inner, username, password) {
            inner.failed = 0;
            inner.blocked_until = None;
            if let Some(ip) = ip {
                inner.failed_by_ip.remove(&ip);
            }
            return Ok(new_session(&mut inner));
        }
        inner.failed = inner.failed.saturating_add(1);
        if inner.failed >= MAX_FAILED_BEFORE_BLOCK {
            inner.blocked_until = Some(Instant::now() + backoff(inner.failed));
        }
        if let Some(ip) = ip {
            let entry = inner.failed_by_ip.entry(ip).or_insert((0, None));
            entry.0 = entry.0.saturating_add(1);
            if entry.0 >= MAX_FAILED_BEFORE_BLOCK {
                entry.1 = Some(Instant::now() + backoff(entry.0));
            }
        }
        Err(LoginError::BadCredentials)
    }

    /// Вход по действующему API-ключу: одноразовая миграция старых установок,
    /// у которых UI держал ключ в `localStorage`.
    pub fn session_for_api_key_holder(&self) -> Result<String, LoginError> {
        let mut inner = self.inner.lock().map_err(|_| LoginError::BadCredentials)?;
        Ok(new_session(&mut inner))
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

    /// Смена логина и пароля из «Настроек». Требует текущий пароль; новый
    /// хешируется argon2id и кладётся в `<state_dir>/web_auth.json` (0600).
    /// Действующие сессии сохраняются — владельца не выкидывает из интерфейса.
    pub fn change_credentials(
        &self,
        current_password: &str,
        username: &str,
        password: &str,
        keep_session: Option<&str>,
    ) -> Result<(), CredentialsError> {
        let username = username.trim();
        if username.is_empty() {
            return Err(CredentialsError::UsernameRequired);
        }
        if password.chars().count() < MIN_PASSWORD_LEN {
            return Err(CredentialsError::PasswordTooShort);
        }
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| CredentialsError::Storage("web auth lock poisoned".to_owned()))?;
        let current_user = effective_username(&self.config_user, &inner);
        if !self.verify(&inner, &current_user, current_password) {
            return Err(CredentialsError::BadCurrent);
        }
        let salt = SaltString::encode_b64(uuid::Uuid::new_v4().as_bytes())
            .map_err(|error| CredentialsError::Storage(format!("salt: {error}")))?;
        let hash = Argon2::default()
            .hash_password(password.as_bytes(), &salt)
            .map_err(|error| CredentialsError::Storage(format!("hash: {error}")))?
            .to_string();
        let stored = Stored {
            username: username.to_owned(),
            password_hash: hash,
        };
        if let Err(error) = self.persist(&stored) {
            return Err(CredentialsError::Storage(error));
        }
        inner.stored = Some(stored);
        // Смена пароля отзывает остальные сессии: украденная cookie не должна
        // переживать смену секрета. Текущая остаётся, чтобы не выкинуть владельца.
        let keep = keep_session.map(str::to_owned);
        inner.sessions.retain(|id, _| Some(id) == keep.as_ref());
        Ok(())
    }

    fn verify(&self, inner: &Inner, username: &str, password: &str) -> bool {
        if let Some(stored) = inner.stored.as_ref() {
            let user_ok = constant_time_eq(stored.username.as_bytes(), username.trim().as_bytes());
            let hash = match PasswordHash::new(&stored.password_hash) {
                Ok(hash) => hash,
                Err(_) => return false,
            };
            let pass_ok = Argon2::default()
                .verify_password(password.as_bytes(), &hash)
                .is_ok();
            // `&`, а не `&&`: обе проверки выполняются всегда.
            return user_ok & pass_ok;
        }
        let (expected_user, expected_password) = match &self.config_password {
            Some(password) => (
                self.config_user
                    .clone()
                    .unwrap_or_else(|| DEFAULT_USERNAME.to_owned()),
                password.clone(),
            ),
            // Первый запуск без конфига: стандартная пара, как у slskd.
            None => (DEFAULT_USERNAME.to_owned(), DEFAULT_PASSWORD.to_owned()),
        };
        constant_time_eq(expected_user.as_bytes(), username.trim().as_bytes())
            & constant_time_eq(expected_password.as_bytes(), password.as_bytes())
    }

    fn persist(&self, stored: &Stored) -> Result<(), String> {
        persist_to(&self.path, stored)
    }
}

/// Запись кредов в файл 0600 — атомарно (tmp + rename). Отдельная функция:
/// её же использует сброс пароля по SSH.
fn persist_to(path: &std::path::Path, stored: &Stored) -> Result<(), String> {
    if path.as_os_str().is_empty() {
        return Ok(());
    }
    let json = serde_json::to_vec_pretty(stored).map_err(|error| format!("serialize: {error}"))?;
    let tmp = path.with_extension("json.tmp");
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
    std::fs::rename(&tmp, path).map_err(|error| format!("rename {}: {error}", path.display()))?;
    Ok(())
}

/// Запись секрета в файл 0600 (API-ключ). Атомарно: tmp + rename.
pub fn write_private_file(path: &std::path::Path, contents: &str) -> Result<(), String> {
    let tmp = path.with_extension("tmp");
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
    file.write_all(contents.as_bytes())
        .and_then(|_| file.write_all(b"\n"))
        .map_err(|error| format!("write {}: {error}", tmp.display()))?;
    file.sync_all()
        .map_err(|error| format!("fsync {}: {error}", tmp.display()))?;
    drop(file);
    std::fs::rename(&tmp, path).map_err(|error| format!("rename {}: {error}", path.display()))
}

/// «Забыл пароль» для SSH-доступа: выключает веб-креды из конфига и кладёт
/// одноразовый временный пароль (возвращается вызывающему — печатается один
/// раз в stdout, в логи не попадает). Логин — `admin`.
pub fn reset_password_to_temp(state_dir: &str, username: &str) -> Result<String, String> {
    let path = PathBuf::from(state_dir).join("web_auth.json");
    let username = if username.trim().is_empty() {
        DEFAULT_USERNAME.to_owned()
    } else {
        username.trim().to_owned()
    };
    let password = format!("{}", uuid::Uuid::new_v4().simple());
    let salt = SaltString::encode_b64(uuid::Uuid::new_v4().as_bytes())
        .map_err(|error| format!("salt: {error}"))?;
    let hash = Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map_err(|error| format!("hash: {error}"))?
        .to_string();
    let stored = Stored {
        username,
        password_hash: hash,
    };
    persist_to(&path, &stored)?;
    Ok(password)
}

/// Сколько секунд осталось до конца паузы (глобальной или адресной).
fn blocked_for(inner: &Inner, ip: Option<IpAddr>) -> Option<u64> {
    let now = Instant::now();
    if let Some(until) = inner.blocked_until {
        if now < until {
            return Some(until.duration_since(now).as_secs().max(1));
        }
    }
    if let Some(ip) = ip {
        if let Some((_, Some(until))) = inner.failed_by_ip.get(&ip) {
            if now < *until {
                return Some(until.duration_since(now).as_secs().max(1));
            }
        }
    }
    None
}

/// Пауза растёт с числом неудач: 5 с, 10, 20 … до 300 с.
fn backoff(failed: u32) -> Duration {
    let over = failed.saturating_sub(MAX_FAILED_BEFORE_BLOCK);
    Duration::from_secs(
        5u64.saturating_mul(1u64 << over.min(6))
            .min(MAX_BLOCK_SECONDS),
    )
}

fn effective_username(config_user: &Option<String>, inner: &Inner) -> String {
    if let Some(stored) = inner.stored.as_ref() {
        return stored.username.clone();
    }
    config_user
        .clone()
        .unwrap_or_else(|| DEFAULT_USERNAME.to_owned())
}

fn new_session(inner: &mut Inner) -> String {
    inner
        .sessions
        .retain(|_, created| created.elapsed().as_secs() < SESSION_TTL_SECONDS);
    let id = uuid::Uuid::new_v4().to_string();
    inner.sessions.insert(id.clone(), Instant::now());
    id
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
    fn first_run_defaults_to_admin_admin() {
        let auth = WebAuth::in_memory_default();
        assert_eq!(auth.username(), "admin");
        assert!(auth.is_default_password());
        assert_eq!(
            auth.login(None, "admin", "wrong").unwrap_err(),
            LoginError::BadCredentials
        );
        let session = auth
            .login(None, "admin", "admin")
            .expect("дефолтная пара входит");
        assert!(auth.session_valid(&session));
    }

    #[test]
    fn config_username_without_password_keeps_the_default_admin() {
        // Регресс: логин Soulseek без веб-пароля переименовывал встроенного
        // admin, и смена кредов в «Настройках» отвечала 401 на верный пароль.
        let dir = temp_dir("useronly");
        let auth = WebAuth::load(dir.to_str().unwrap(), "souluser", "");
        assert_eq!(auth.username(), "admin");
        assert!(auth.is_default_password());
        assert!(auth.login(None, "admin", "admin").is_ok());
        auth.change_credentials("admin", "dima", "newpassword1", None)
            .expect("смена работает при дефолтной паре");
        assert!(auth.login(None, "dima", "newpassword1").is_ok());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn config_credentials_override_the_default() {
        let auth = WebAuth::in_memory("webadmin", "fromconfig123");
        assert_eq!(auth.username(), "webadmin");
        assert!(!auth.is_default_password());
        assert_eq!(
            auth.login(None, "admin", "admin").unwrap_err(),
            LoginError::BadCredentials
        );
        assert!(auth.login(None, "webadmin", "fromconfig123").is_ok());
    }

    #[test]
    fn change_credentials_persists_hash_and_keeps_sessions() {
        let dir = temp_dir("change");
        let auth = WebAuth::load(dir.to_str().unwrap(), "", "");
        let session = auth.login(None, "admin", "admin").unwrap();
        let other = auth.login(None, "admin", "admin").unwrap();
        auth.change_credentials("admin", "dima", "newpassword1", Some(&session))
            .expect("смена");
        assert_eq!(auth.username(), "dima");
        assert!(!auth.is_default_password());
        // Текущая сессия жива, посторонняя отозвана, старый пароль мёртв.
        assert!(auth.session_valid(&session));
        assert!(!auth.session_valid(&other), "остальные сессии отзываются");
        assert_eq!(
            auth.login(None, "admin", "admin").unwrap_err(),
            LoginError::BadCredentials
        );
        let fresh = auth
            .login(None, "dima", "newpassword1")
            .expect("новый пароль");
        assert!(auth.session_valid(&fresh));

        let raw = std::fs::read_to_string(dir.join("web_auth.json")).unwrap();
        assert!(!raw.contains("newpassword1"), "пароль только хешем");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.join("web_auth.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
        // Перезапуск: новые креды читаются из файла, сессии — нет.
        let reloaded = WebAuth::load(dir.to_str().unwrap(), "", "");
        assert_eq!(reloaded.username(), "dima");
        assert!(reloaded.login(None, "dima", "newpassword1").is_ok());
        assert!(!reloaded.session_valid(&session));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn change_requires_current_password_and_valid_input() {
        let auth = WebAuth::in_memory_default();
        assert_eq!(
            auth.change_credentials("nope", "dima", "newpassword1", None)
                .unwrap_err(),
            CredentialsError::BadCurrent
        );
        assert_eq!(
            auth.change_credentials("admin", "  ", "newpassword1", None)
                .unwrap_err(),
            CredentialsError::UsernameRequired
        );
        assert_eq!(
            auth.change_credentials("admin", "dima", "short", None)
                .unwrap_err(),
            CredentialsError::PasswordTooShort
        );
        assert!(
            auth.is_default_password(),
            "неудачная смена ничего не меняет"
        );
    }

    #[test]
    fn reset_password_writes_temp_hash_and_kills_old_credentials() {
        let dir = temp_dir("reset");
        let auth = WebAuth::load(dir.to_str().unwrap(), "", "");
        auth.change_credentials("admin", "dima", "oldpassword1", None)
            .unwrap();
        let temp = reset_password_to_temp(dir.to_str().unwrap(), "operator").expect("сброс");
        let reloaded = WebAuth::load(dir.to_str().unwrap(), "", "");
        assert_eq!(reloaded.username(), "operator");
        assert!(reloaded.login(None, "operator", &temp).is_ok());
        assert!(!reloaded.is_default_password());
        assert_eq!(
            reloaded.login(None, "dima", "oldpassword1").unwrap_err(),
            LoginError::BadCredentials
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn wrong_credentials_are_throttled() {
        let auth = WebAuth::in_memory_default();
        // Порог — 5 неудач; после пятой вход притормаживается.
        for _ in 0..5 {
            let _ = auth.login(None, "admin", "wrong");
        }
        match auth.login(None, "admin", "admin") {
            Err(LoginError::TooManyAttempts(wait)) => assert!(wait >= 1),
            other => panic!("ожидалась пауза, получено {other:?}"),
        }
    }
}
