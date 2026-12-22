//! Вход в веб-морду: на первом запуске — стандартная пара `admin`/`admin`,
//! как у slskd; логин и пароль меняются в «Настройках» сервиса.
//!
//! Порядок источников кред: `<state_dir>/web_auth.json` (сменённые в UI,
//! пароль — argon2id) → `web_username`/`web_password` из конфига или
//! `SLSKRD_WEB_USERNAME`/`SLSKRD_WEB_PASSWORD` → встроенные `admin`/`admin`.
//! Файл пишется с режимом 0600, в открытом виде пароль не хранится.
//!
//! Ошибка чтения/разбора файла кред — это отказ, а не «первый запуск»: иначе
//! повреждённый `web_auth.json` молча возвращает стандартную пару. Перечитывание
//! по mtime делает `slskrd reset-password` действующим сразу, без рестарта.

use std::collections::HashMap;
use std::io::Write;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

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
/// После стольких неудач с одного адреса вход притормаживается нарастающей паузой.
const MAX_FAILED_BEFORE_BLOCK: u32 = 5;
/// Потолок паузы между попытками.
const MAX_BLOCK_SECONDS: u64 = 300;
/// Сколько помним неудачные попытки, если адрес больше не появляется.
const ATTEMPT_TTL: Duration = Duration::from_secs(15 * 60);
/// Потолок размера карты адресов (защита от наплыва уникальных IP).
const MAX_TRACKED_IPS: usize = 1024;
/// Потолок числа живых сессий; старейшая вытесняется.
const MAX_SESSIONS: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Stored {
    username: String,
    password_hash: String,
}

/// Неудачные попытки одного адреса. Глобального счётчика нет: пять ошибок с
/// чужого IP не должны блокировать владельца.
#[derive(Debug, Clone)]
struct Attempt {
    failed: u32,
    blocked_until: Option<Instant>,
    last: Instant,
}

/// Снимок актуальных кред, снятый под блокировкой и проверяемый уже без неё
/// (argon2 намеренно дорогой — держать мьютекс на время проверки нельзя).
enum Snapshot {
    Hashed { username: String, hash: String },
    Plain { username: String, password: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stamp {
    len: u64,
    modified: Option<SystemTime>,
    /// (dev, ino, ctime_sec, ctime_nsec) — на Unix ловит замену файла в том же
    /// тике mtime при той же длине (tmp+rename меняет inode и ctime).
    identity: Option<(u64, u64, i64, i64)>,
}

#[derive(Default)]
struct Inner {
    stored: Option<Stored>,
    sessions: HashMap<String, Instant>,
    attempts: HashMap<IpAddr, Attempt>,
    /// Отпечаток загруженного `web_auth.json` — для перечитывания по изменению.
    stamp: Option<Stamp>,
    /// Файл кред есть, но не читается/не разбирается: вход запрещён, пока
    /// владелец не починит файл или не выполнит `reset-password`.
    broken: Option<String>,
}

pub struct WebAuth {
    path: PathBuf,
    /// Креды из конфига/окружения: действуют, пока в UI ничего не сменили.
    config_user: Option<String>,
    config_password: Option<String>,
    inner: Mutex<Inner>,
    /// Сериализует запись файла кредов (UI и CLI не должны перетирать tmp).
    persist: Mutex<()>,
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

/// Сравнение за постоянное время без раннего выхода по длине: разница длин
/// входит в аккумулятор, байты читаются с нулевым заполнением.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    // Длина в usize: XOR, усечённый до u8, принимал бы a+"\0"*256 за равное.
    let len_diff = a.len() ^ b.len();
    let mut diff = 0u8;
    for index in 0..a.len().max(b.len()) {
        let x = a.get(index).copied().unwrap_or(0);
        let y = b.get(index).copied().unwrap_or(0);
        diff |= x ^ y;
    }
    len_diff == 0 && diff == 0
}

impl WebAuth {
    /// Загружает креды. `NotFound` — законный первый запуск; любая другая
    /// ошибка чтения или разбора возвращается вызывающему (демон не стартует),
    /// чтобы повреждённый файл не открывал вход стандартной парой.
    pub fn load(state_dir: &str, username: &str, password: &str) -> Result<Self, String> {
        let path = PathBuf::from(state_dir).join("web_auth.json");
        let stamp = stamp_of(&path);
        let stored = match std::fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice::<Stored>(&bytes) {
                Ok(stored) => Some(stored),
                Err(error) => {
                    return Err(format!(
                        "{}: файл кред повреждён ({error}); исправьте его или выполните slskrd reset-password",
                        path.display()
                    ))
                }
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                return Err(format!(
                    "{}: не удалось прочитать файл кред ({error})",
                    path.display()
                ))
            }
        };
        // Пара из конфига действует только ЦЕЛИКОМ: логин без пароля не должен
        // переименовывать встроенного admin, иначе мастер «Настройки» просит
        // текущий пароль у несуществующего пользователя.
        // Пароль из конфига НЕ тримим: иначе пробелы на концах молча меняют
        // секрет и набранный вручную пароль не подходит.
        let config_password = (!password.trim().is_empty()).then(|| password.to_owned());
        let config_user = config_password.as_ref().and_then(|_| {
            let name = username.trim();
            (!name.is_empty()).then(|| name.to_owned())
        });
        Ok(Self {
            path,
            config_user,
            config_password,
            inner: Mutex::new(Inner {
                stored,
                stamp,
                ..Inner::default()
            }),
            persist: Mutex::new(()),
        })
    }

    /// Экземпляр для тестов/фикстур: креды заданы явно, без файлов.
    #[cfg(test)]
    pub fn in_memory(username: &str, password: &str) -> Self {
        Self {
            path: PathBuf::new(),
            config_user: Some(username.to_owned()),
            config_password: Some(password.to_owned()),
            inner: Mutex::new(Inner::default()),
            persist: Mutex::new(()),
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
            persist: Mutex::new(()),
        }
    }

    pub fn username(&self) -> String {
        if let Ok(mut inner) = self.inner.lock() {
            self.reload_if_changed(&mut inner);
            return effective_username(&self.config_user, &inner);
        }
        self.config_user
            .clone()
            .unwrap_or_else(|| DEFAULT_USERNAME.to_owned())
    }

    /// true, пока действует встроенная пара admin/admin: UI показывает
    /// предупреждение, пока пароль не сменён. Повреждённый файл — не «дефолт»,
    /// а запрет входа; предупреждение в этом случае не нужно.
    pub fn is_default_password(&self) -> bool {
        match self.inner.lock() {
            Ok(mut inner) => {
                self.reload_if_changed(&mut inner);
                inner.broken.is_none() && inner.stored.is_none() && self.config_password.is_none()
            }
            Err(_) => true,
        }
    }
}

/// Ключ для счётчика попыток: у IPv6 берём /64 — один хост иначе получает по
/// пять попыток на каждый из 2^64 адресов, и лимит не значит ничего.
fn attempt_key(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(address) => {
            let mut octets = address.octets();
            octets[8..].fill(0);
            IpAddr::V6(std::net::Ipv6Addr::from(octets))
        }
        other => other,
    }
}

impl WebAuth {
    /// Вход. Неудачи считаются по адресу клиента: один шумный источник не
    /// блокирует остальных. Argon2 проверяется ВНЕ блокировки, иначе любой
    /// поток попыток входа останавливал бы cookie-аутентификацию всех запросов.
    pub fn login(
        &self,
        ip: Option<IpAddr>,
        username: &str,
        password: &str,
    ) -> Result<String, LoginError> {
        let key = attempt_key(ip.unwrap_or(IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED)));
        let snapshot = {
            let mut inner = self.inner.lock().map_err(|_| LoginError::BadCredentials)?;
            self.reload_if_changed(&mut inner);
            prune_attempts(&mut inner, Instant::now());
            if let Some(wait) = blocked_for(&inner, key) {
                return Err(LoginError::TooManyAttempts(wait));
            }
            self.snapshot(&inner)
        };
        // Повреждённый файл кред: вход запрещён (fail-closed).
        let Some(snapshot) = snapshot else {
            return Err(LoginError::BadCredentials);
        };
        let ok = verify_snapshot(&snapshot, username, password);
        let mut inner = self.inner.lock().map_err(|_| LoginError::BadCredentials)?;
        if ok {
            inner.attempts.remove(&key);
            return Ok(new_session(&mut inner));
        }
        register_failure(&mut inner, key);
        Err(LoginError::BadCredentials)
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
    /// Argon2 и запись файла — вне блокировки; действующие сессии сохраняются,
    /// кроме текущей — владельца не выкидывает из интерфейса.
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
        // Пустой пароль заданной длины (пробелы) — не секрет.
        if password.trim().is_empty() {
            return Err(CredentialsError::PasswordTooShort);
        }
        if password.chars().count() < MIN_PASSWORD_LEN {
            return Err(CredentialsError::PasswordTooShort);
        }
        let (snapshot, current_user, stamp) = {
            let mut inner = self
                .inner
                .lock()
                .map_err(|_| CredentialsError::Storage("web auth lock poisoned".to_owned()))?;
            self.reload_if_changed(&mut inner);
            let snapshot = self.snapshot(&inner);
            (
                snapshot,
                effective_username(&self.config_user, &inner),
                inner.stamp,
            )
        };
        let Some(snapshot) = snapshot else {
            return Err(CredentialsError::Storage(
                "файл кред повреждён — выполните slskrd reset-password".to_owned(),
            ));
        };
        if !verify_snapshot(&snapshot, &current_user, current_password) {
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
        // Запись сериализуем отдельным мьютексом: два писателя (UI и
        // reset-password из другого процесса) не должны перетирать tmp-файлы,
        // а fsync не должен держать `inner` — его берёт каждый cookie-запрос.
        let _writing = self
            .persist
            .lock()
            .map_err(|_| CredentialsError::Storage("persist lock poisoned".to_owned()))?;
        {
            let mut inner = self
                .inner
                .lock()
                .map_err(|_| CredentialsError::Storage("web auth lock poisoned".to_owned()))?;
            self.reload_if_changed(&mut inner);
            // Пока считался argon2, креды могли сменить снаружи (reset-password).
            // Затирать чужой сброс паролем, проверенным против старого секрета,
            // нельзя — пусть владелец повторит.
            if inner.stamp != stamp {
                return Err(CredentialsError::Storage(
                    "креды изменились во время смены — повторите вход".to_owned(),
                ));
            }
        }
        if let Err(error) = self.persist(&stored) {
            return Err(CredentialsError::Storage(error));
        }
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| CredentialsError::Storage("web auth lock poisoned".to_owned()))?;
        inner.stored = Some(stored);
        inner.stamp = stamp_of(&self.path);
        inner.broken = None;
        // Смена пароля отзывает остальные сессии: украденная cookie не должна
        // переживать смену секрета.
        let keep = keep_session.map(str::to_owned);
        inner.sessions.retain(|id, _| Some(id) == keep.as_ref());
        Ok(())
    }

    /// Перечитывает файл, если его отпечаток изменился: `reset-password` из
    /// другого процесса действует сразу, а подмена файла снаружи не требует
    /// рестарта. Ошибка — «вход запрещён», а не тихий откат к стандартной паре.
    fn reload_if_changed(&self, inner: &mut Inner) {
        if self.path.as_os_str().is_empty() {
            return;
        }
        let current = stamp_of(&self.path);
        if current == inner.stamp {
            return;
        }
        match std::fs::read(&self.path) {
            Ok(bytes) => match serde_json::from_slice::<Stored>(&bytes) {
                Ok(stored) => {
                    // Внешняя смена кредов (reset-password — рычаг восстановления
                    // после компрометации) обязана убить и украденные cookie:
                    // иначе сессия живёт ещё месяц.
                    if inner.stored.as_ref() != Some(&stored) {
                        inner.sessions.clear();
                    }
                    inner.stored = Some(stored);
                    inner.broken = None;
                    inner.stamp = current;
                }
                Err(error) => {
                    tracing::warn!(
                        event = "web_auth.corrupt",
                        error = %error,
                        path = %self.path.display()
                    );
                    inner.broken = Some(format!("{error}"));
                    // Отпечаток НЕ запоминаем: иначе починка файла (chmod/замена
                    // без смены mtime+len) не будет замечена — вечная блокировка.
                }
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                // Удаление файла после смены пароля не должно откатывать вход
                // к стандартной паре.
                if inner.stored.is_some() {
                    inner.broken = Some("web_auth.json удалён".to_owned());
                } else {
                    inner.stored = None;
                    inner.broken = None;
                    inner.stamp = current;
                }
            }
            Err(error) => {
                tracing::warn!(
                    event = "web_auth.read_failed",
                    error = %error,
                    path = %self.path.display()
                );
                inner.broken = Some(format!("{error}"));
            }
        }
    }

    fn snapshot(&self, inner: &Inner) -> Option<Snapshot> {
        if inner.broken.is_some() {
            return None;
        }
        if let Some(stored) = inner.stored.as_ref() {
            return Some(Snapshot::Hashed {
                username: stored.username.clone(),
                hash: stored.password_hash.clone(),
            });
        }
        let (username, password) = match &self.config_password {
            Some(password) => (
                self.config_user
                    .clone()
                    .unwrap_or_else(|| DEFAULT_USERNAME.to_owned()),
                password.clone(),
            ),
            // Первый запуск без конфига: стандартная пара, как у slskd.
            None => (DEFAULT_USERNAME.to_owned(), DEFAULT_PASSWORD.to_owned()),
        };
        Some(Snapshot::Plain { username, password })
    }

    fn persist(&self, stored: &Stored) -> Result<(), String> {
        persist_to(&self.path, stored)
    }
}

fn verify_snapshot(snapshot: &Snapshot, username: &str, password: &str) -> bool {
    match snapshot {
        Snapshot::Hashed {
            username: expected,
            hash,
        } => {
            let user_ok = constant_time_eq(expected.as_bytes(), username.trim().as_bytes());
            let hash = match PasswordHash::new(hash) {
                Ok(hash) => hash,
                Err(_) => return false,
            };
            let pass_ok = Argon2::default()
                .verify_password(password.as_bytes(), &hash)
                .is_ok();
            // `&`, а не `&&`: обе проверки выполняются всегда.
            user_ok & pass_ok
        }
        Snapshot::Plain {
            username: expected,
            password: expected_password,
        } => {
            constant_time_eq(expected.as_bytes(), username.trim().as_bytes())
                & constant_time_eq(expected_password.as_bytes(), password.as_bytes())
        }
    }
}

fn stamp_of(path: &std::path::Path) -> Option<Stamp> {
    let meta = std::fs::metadata(path).ok()?;
    #[cfg(unix)]
    let identity = {
        use std::os::unix::fs::MetadataExt;
        Some((meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec()))
    };
    #[cfg(not(unix))]
    let identity = None;
    Some(Stamp {
        len: meta.len(),
        modified: meta.modified().ok(),
        identity,
    })
}

/// Запись кредов в файл 0600 — атомарно (tmp + rename). Отдельная функция:
/// её же использует сброс пароля по SSH.
fn persist_to(path: &std::path::Path, stored: &Stored) -> Result<(), String> {
    if path.as_os_str().is_empty() {
        return Ok(());
    }
    let json = serde_json::to_vec_pretty(stored).map_err(|error| format!("serialize: {error}"))?;
    let tmp = path.with_extension("json.tmp");
    write_secret(&tmp, &json, path)?;
    Ok(())
}

/// Запись секрета в файл 0600 (API-ключ). Атомарно: tmp + rename.
pub fn write_private_file(path: &std::path::Path, contents: &str) -> Result<(), String> {
    let tmp = path.with_extension("tmp");
    let mut bytes = contents.as_bytes().to_vec();
    bytes.push(b'\n');
    write_secret(&tmp, &bytes, path)
}

/// Общая запись: временный файл создаётся эксклюзивно (create_new), чтобы
/// подложенный симлинк или старый файл с мягкими правами не перехватил секрет;
/// 0600 ставится явно и ошибка прав не игнорируется.
fn write_secret(tmp: &std::path::Path, bytes: &[u8], path: &std::path::Path) -> Result<(), String> {
    // Уникальное имя tmp: два писателя (UI и reset-password из другого
    // процесса) не должны перетирать файлы друг друга.
    let unique = tmp.with_extension(format!(
        "{}.{}",
        tmp.extension().and_then(|e| e.to_str()).unwrap_or("tmp"),
        uuid::Uuid::new_v4().simple()
    ));
    let tmp = unique.as_path();
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = match options.open(tmp) {
        Ok(file) => file,
        Err(error) => return Err(format!("open {}: {error}", tmp.display())),
    };
    // Любая неудача после создания tmp убирает его: иначе в каталоге состояния
    // копятся мусорные файлы с секретами.
    let written = (|| -> Result<(), String> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))
                .map_err(|error| format!("chmod {}: {error}", tmp.display()))?;
        }
        file.write_all(bytes)
            .map_err(|error| format!("write {}: {error}", tmp.display()))?;
        file.sync_all()
            .map_err(|error| format!("fsync {}: {error}", tmp.display()))
    })();
    drop(file);
    if let Err(error) = written {
        let _ = std::fs::remove_file(tmp);
        return Err(error);
    }
    if let Err(error) = std::fs::rename(tmp, path) {
        let _ = std::fs::remove_file(tmp);
        return Err(format!("rename {}: {error}", path.display()));
    }
    // Без fsync каталога после rename запись может пропасть при отключении
    // питания — и тогда отсутствие web_auth.json означало бы admin/admin.
    if let Some(parent) = path.parent() {
        match std::fs::File::open(parent) {
            Ok(dir) => {
                if let Err(error) = dir.sync_all() {
                    tracing::warn!(event = "secret.dir_sync_failed", error = %error);
                }
            }
            Err(error) => {
                tracing::warn!(event = "secret.dir_open_failed", error = %error);
            }
        }
    }
    Ok(())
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

/// Сколько секунд осталось до конца паузы для этого адреса.
fn blocked_for(inner: &Inner, key: IpAddr) -> Option<u64> {
    let now = Instant::now();
    let attempt = inner.attempts.get(&key)?;
    let until = attempt.blocked_until?;
    (now < until).then(|| until.duration_since(now).as_secs().max(1))
}

/// Пауза растёт с числом неудач: 5 с, 10, 20 … до 300 с.
fn backoff(failed: u32) -> Duration {
    let over = failed.saturating_sub(MAX_FAILED_BEFORE_BLOCK);
    Duration::from_secs(
        5u64.saturating_mul(1u64 << over.min(6))
            .min(MAX_BLOCK_SECONDS),
    )
}

fn register_failure(inner: &mut Inner, key: IpAddr) {
    let now = Instant::now();
    let attempt = inner.attempts.entry(key).or_insert(Attempt {
        failed: 0,
        blocked_until: None,
        last: now,
    });
    attempt.failed = attempt.failed.saturating_add(1);
    attempt.last = now;
    if attempt.failed >= MAX_FAILED_BEFORE_BLOCK {
        attempt.blocked_until = Some(now + backoff(attempt.failed));
    }
}

/// Убирает старые записи и ограничивает карту: иначе поток входов с разных
/// адресов (особенно IPv6) тихо съедает память. При переполнении вытесняем
/// САМЫЕ СТАРЫЕ записи по одной: нельзя сбрасывать неблокированные счётчики
/// целиком — атакующий «смыл» бы свой счётчик наплывом чужих адресов.
fn prune_attempts(inner: &mut Inner, now: Instant) {
    inner.attempts.retain(|_, attempt| {
        matches!(attempt.blocked_until, Some(until) if until > now)
            || now.saturating_duration_since(attempt.last) < ATTEMPT_TTL
    });
    if inner.attempts.len() <= MAX_TRACKED_IPS {
        return;
    }
    let mut ages: Vec<(IpAddr, Instant)> = inner
        .attempts
        .iter()
        .map(|(key, attempt)| (*key, attempt.last))
        .collect();
    ages.sort_by_key(|(_, last)| *last);
    let excess = inner.attempts.len() - MAX_TRACKED_IPS;
    for (key, _) in ages.into_iter().take(excess) {
        inner.attempts.remove(&key);
    }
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
    while inner.sessions.len() >= MAX_SESSIONS {
        let oldest = inner
            .sessions
            .iter()
            .min_by_key(|(_, created)| **created)
            .map(|(id, _)| id.clone());
        match oldest {
            Some(id) => {
                inner.sessions.remove(&id);
            }
            None => break,
        }
    }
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
    fn corrupt_credentials_file_refuses_login_instead_of_default() {
        let dir = temp_dir("corrupt");
        let path = dir.join("web_auth.json");
        std::fs::write(&path, b"{not json").unwrap();
        assert!(
            WebAuth::load(dir.to_str().unwrap(), "", "").is_err(),
            "повреждённый файл не должен трактоваться как первый запуск"
        );
        let error = WebAuth::load(dir.to_str().unwrap(), "", "")
            .err()
            .expect("битый файл обязан вернуть ошибку");
        assert!(error.contains("повреждён"), "{error}");

        // Живой перезапуск: файл испортился уже после старта — вход закрыт.
        let clean = temp_dir("corrupt-live");
        let auth = WebAuth::load(clean.to_str().unwrap(), "", "").unwrap();
        assert!(auth.login(None, "admin", "admin").is_ok());
        std::fs::write(clean.join("web_auth.json"), b"{broken").unwrap();
        assert_eq!(
            auth.login(None, "admin", "admin").unwrap_err(),
            LoginError::BadCredentials
        );
        assert!(
            !auth.is_default_password(),
            "битый файл — не дефолтная пара"
        );
        std::fs::remove_dir_all(dir).ok();
        std::fs::remove_dir_all(clean).ok();
    }

    #[test]
    fn reset_takes_effect_without_restart() {
        let dir = temp_dir("reset-live");
        let auth = WebAuth::load(dir.to_str().unwrap(), "", "").unwrap();
        assert!(auth.login(None, "admin", "admin").is_ok());
        let temp = reset_password_to_temp(dir.to_str().unwrap(), "operator").unwrap();
        // Тот же процесс: старый пароль должен умереть сразу после записи файла.
        assert_eq!(
            auth.login(None, "admin", "admin").unwrap_err(),
            LoginError::BadCredentials
        );
        assert!(auth.login(None, "operator", &temp).is_ok());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn config_username_without_password_keeps_the_default_admin() {
        // Регресс: логин Soulseek без веб-пароля переименовывал встроенного
        // admin, и смена кредов в «Настройках» отвечала 401 на верный пароль.
        let dir = temp_dir("useronly");
        let auth = WebAuth::load(dir.to_str().unwrap(), "souluser", "").unwrap();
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
    fn change_credentials_persists_hash_and_keeps_own_session() {
        let dir = temp_dir("change");
        let auth = WebAuth::load(dir.to_str().unwrap(), "", "").unwrap();
        let session = auth.login(None, "admin", "admin").unwrap();
        let other = auth.login(None, "admin", "admin").unwrap();
        auth.change_credentials("admin", "dima", "newpassword1", Some(&session))
            .expect("смена");
        assert_eq!(auth.username(), "dima");
        assert!(!auth.is_default_password());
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
        let reloaded = WebAuth::load(dir.to_str().unwrap(), "", "").unwrap();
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
        // Восемь пробелов — длина проходит, секрета нет.
        assert_eq!(
            auth.change_credentials("admin", "dima", "        ", None)
                .unwrap_err(),
            CredentialsError::PasswordTooShort
        );
        assert!(
            auth.is_default_password(),
            "неудачная смена ничего не меняет"
        );
    }

    #[test]
    fn wrong_credentials_block_only_their_own_address() {
        let auth = WebAuth::in_memory_default();
        let noisy: IpAddr = "203.0.113.9".parse().unwrap();
        let owner: IpAddr = "192.0.2.10".parse().unwrap();
        for _ in 0..5 {
            let _ = auth.login(Some(noisy), "admin", "wrong");
        }
        match auth.login(Some(noisy), "admin", "admin") {
            Err(LoginError::TooManyAttempts(wait)) => assert!(wait >= 1),
            other => panic!("ожидалась пауза, получено {other:?}"),
        }
        assert!(
            auth.login(Some(owner), "admin", "admin").is_ok(),
            "чужой IP при блокировке не страдает"
        );
    }

    #[test]
    fn stale_tmp_file_cannot_keep_loose_mode() {
        let dir = temp_dir("mode");
        let path = dir.join("web_auth.json");
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, b"stale").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        let auth = WebAuth::load(dir.to_str().unwrap(), "", "").unwrap();
        auth.change_credentials("admin", "dima", "newpassword1", None)
            .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn constant_time_compare_handles_lengths() {
        assert!(constant_time_eq(b"secret", b"secret"));
        assert!(!constant_time_eq(b"secret", b"secreT"));
        assert!(!constant_time_eq(b"secret", b"secret-longer"));
        assert!(!constant_time_eq(b"", b"x"));
        assert!(constant_time_eq(b"", b""));
    }
    #[test]
    fn constant_time_compare_rejects_nul_padding() {
        // Регресс: XOR длин, усечённый до u8, принимал пароль с 256 NUL.
        let base = b"admin";
        let mut padded = base.to_vec();
        padded.extend_from_slice(&[0u8; 256]);
        assert!(!constant_time_eq(base, &padded));
        let mut padded512 = base.to_vec();
        padded512.extend_from_slice(&[0u8; 512]);
        assert!(!constant_time_eq(base, &padded512));
        assert!(!constant_time_eq(b"", &vec![0u8; 256]));
    }

    #[test]
    fn reset_kills_live_sessions() {
        let dir = temp_dir("reset-sessions");
        let auth = WebAuth::load(dir.to_str().unwrap(), "", "").unwrap();
        let session = auth.login(None, "admin", "admin").unwrap();
        assert!(auth.session_valid(&session));
        let temp = reset_password_to_temp(dir.to_str().unwrap(), "admin").unwrap();
        // Первый же вход после сброса перечитывает файл и убивает старые cookie.
        assert_eq!(
            auth.login(None, "admin", "admin").unwrap_err(),
            LoginError::BadCredentials
        );
        assert!(
            !auth.session_valid(&session),
            "украденная cookie должна умереть"
        );
        assert!(auth.login(None, "admin", &temp).is_ok());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn broken_file_is_retried_after_repair() {
        // Отпечаток не запоминается при ошибке разбора: после порчи файла вход
        // закрыт, а восстановление того же файла снова пускает — без рестарта.
        let dir = temp_dir("repair");
        let auth = WebAuth::load(dir.to_str().unwrap(), "", "").unwrap();
        auth.change_credentials("admin", "dima", "newpassword1", None)
            .unwrap();
        let path = dir.join("web_auth.json");
        let good = std::fs::read(&path).unwrap();
        assert!(auth.login(None, "dima", "newpassword1").is_ok());

        std::fs::write(&path, b"garbage").unwrap();
        assert_eq!(
            auth.login(None, "dima", "newpassword1").unwrap_err(),
            LoginError::BadCredentials
        );

        std::fs::write(&path, &good).unwrap();
        assert!(
            auth.login(None, "dima", "newpassword1").is_ok(),
            "починенный файл должен снова пускать"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn sessions_are_capped() {
        let auth = WebAuth::in_memory_default();
        let mut ids = vec![];
        for _ in 0..MAX_SESSIONS + 5 {
            ids.push(auth.login(None, "admin", "admin").unwrap());
        }
        assert!(auth.session_valid(ids.last().unwrap()));
        assert!(!auth.session_valid(&ids[0]), "старейшая сессия вытеснена");
    }
    #[test]
    fn ipv6_attempts_are_counted_per_64() {
        let auth = WebAuth::in_memory_default();
        let first: IpAddr = "2001:db8:0:1::1".parse().unwrap();
        let sibling: IpAddr = "2001:db8:0:1::ffff".parse().unwrap();
        let other: IpAddr = "2001:db8:0:2::1".parse().unwrap();
        for _ in 0..MAX_FAILED_BEFORE_BLOCK {
            let _ = auth.login(Some(first), "admin", "wrong");
        }
        // Другой адрес того же /64 — тот же счётчик.
        match auth.login(Some(sibling), "admin", "admin") {
            Err(LoginError::TooManyAttempts(_)) => {}
            other_result => panic!("ожидалась пауза для /64, получено {other_result:?}"),
        }
        // Другой /64 не страдает.
        assert!(auth.login(Some(other), "admin", "admin").is_ok());
    }
}
