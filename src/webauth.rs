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
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

use crate::totp;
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
/// Сколько argon2-проверок входа может идти одновременно. Один вход с
/// 10-символьным «кодом» стоит до 11 хешей (по 19 МиБ), и без потолка пачка
/// таких запросов съедает CPU и память процесса.
const MAX_CONCURRENT_HASHES: usize = 3;
/// Потолок числа живых сессий; старейшая вытесняется.
const MAX_SESSIONS: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]

struct Stored {
    username: String,
    password_hash: String,
    /// Секрет TOTP (base32, 160 бит). Поля нет — второй фактор не включали:
    /// старый `web_auth.json` читается как «выключен» (обратная совместимость).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    totp_secret: Option<String>,
    /// Секрет записан, но первый код не подтверждён: UI держит QR, вход по
    /// паролю пока БЕЗ кода — прерванное включение не запирает владельца.
    #[serde(default)]
    totp_pending: bool,
    /// argon2id-хеши резервных кодов. Открытым текстом не хранятся никогда.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    backup_codes: Vec<String>,
    /// Последний ПРИНЯТЫЙ шаг TOTP: RFC 6238 §5.2 требует не принимать тот
    /// же код второй раз. 0 — кода ещё не принимали.
    #[serde(default)]
    totp_last_step: u64,
}

/// Сколько резервных кодов выдаём при подтверждении второго фактора.
const BACKUP_CODES: usize = 10;
/// Длина резервного кода (символы после нормализации).
const BACKUP_CODE_LEN: usize = 10;

/// TOTP, снятый вместе со снапшотом кред: секрет base32 и хеши резервных
/// кодов. Argon2 по резервному коду считается уже БЕЗ блокировки состояния.
#[derive(Debug, Clone, PartialEq, Eq)]
struct TotpState {
    secret: String,
    backup_codes: Vec<String>,
}

impl Stored {
    /// Включён ли второй фактор по этой записи (секрет подтверждён кодом).
    fn totp_confirmed(&self) -> bool {
        self.totp_secret.is_some() && !self.totp_pending
    }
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
///
/// ⛔ `PartialEq` — не удобство: вход обязан сравнить снимок с файлом ПОСЛЕ
/// argon2, иначе за время подсчёта могли включить второй фактор или сменить
/// пароль, а сессия всё равно выдавалась бы.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Snapshot {
    Hashed {
        username: String,
        hash: String,
        totp: Option<TotpState>,
    },
    Plain {
        username: String,
        password: String,
    },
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
    /// Сколько argon2-проверок идёт прямо сейчас (потолок — MAX_CONCURRENT_HASHES).
    hashing: AtomicUsize,
}

/// Пропуск на одну дорогую проверку: счётчик возвращается в Drop, чтобы отказ
/// на любом пути не оставил его задранным.
struct HashPermit<'a>(&'a AtomicUsize);

impl Drop for HashPermit<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Межпроцессный замок записи кредов.
///
/// `persist`-мьютекс сериализует только потоки демона: CLI `reset-password`
/// пишет в тот же файл из другого процесса. Без flock окно «сверил отпечаток →
/// записал» открыто между процессами, и аварийный сброс молча теряется.
struct CredsGuard {
    _file: std::fs::File,
}

/// Взять межпроцессный замок кредов рядом с `web_auth.json`.
fn lock_creds(path: &Path) -> Result<Option<CredsGuard>, String> {
    let Some(dir) = path.parent() else {
        return Ok(None);
    };
    if dir.as_os_str().is_empty() {
        return Ok(None);
    }
    let lock_path = dir.join("web_auth.lock");
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = match options.open(&lock_path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(format!("lock {}: {error}", lock_path.display()));
        }
    };
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        // Блокирующий LOCK_EX: ждём чужую запись, а не пишем поверх неё.
        // SAFETY: `file` — открытый дескриптор, флаги — константы libc.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(format!(
                "flock {}: {}",
                lock_path.display(),
                std::io::Error::last_os_error()
            ));
        }
    }
    Ok(Some(CredsGuard { _file: file }))
}

#[derive(Debug, PartialEq, Eq)]
pub enum LoginError {
    BadCredentials,
    TooManyAttempts(u64),
    /// Второй фактор включён, а кода в запросе нет. Ответ одинаков при любом
    /// пароле: перебор не должен узнавать, что пароль уже верен.
    TotpRequired,
}

/// Ошибки управления вторым фактором (включение/подтверждение/снятие).
#[derive(Debug, PartialEq, Eq)]
pub enum TotpError {
    /// Уже подтверждён — повторное включение сломало бы приложение владельца.
    AlreadyEnabled,
    /// Секрета нет: подтверждать или снимать нечего.
    NotEnabled,
    /// Файла кредов нет: второй фактор не должен висеть на встроенной
    /// admin/admin — сначала смените пароль.
    CredentialsRequired,
    /// Код не подошёл (или резервный уже использован).
    BadCode,
    /// Текущий пароль неверен: украденная cookie не должна поставить фактор.
    BadPassword,
    Storage(String),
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
            hashing: AtomicUsize::new(0),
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
            hashing: AtomicUsize::new(0),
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
            hashing: AtomicUsize::new(0),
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

    /// Включён ли второй фактор: секрет есть и первый код подтверждён.
    pub fn totp_enabled(&self) -> bool {
        let Ok(mut inner) = self.inner.lock() else {
            return false;
        };
        self.reload_if_changed(&mut inner);
        inner.stored.as_ref().is_some_and(Stored::totp_confirmed)
    }

    /// Секрет выдан, но код ещё не подтверждён: вход пока по паролю.
    pub fn totp_pending(&self) -> bool {
        let Ok(mut inner) = self.inner.lock() else {
            return false;
        };
        self.reload_if_changed(&mut inner);
        inner
            .stored
            .as_ref()
            .is_some_and(|stored| stored.totp_secret.is_some() && stored.totp_pending)
    }

    /// Начать включение второго фактора.
    ///
    /// ⛔ Нужен ТЕКУЩИЙ пароль: украденная cookie не должна привязать к себе
    /// новый второй фактор (свой секрет, свои резервные коды, владелец выбит).
    /// Секрет пишется как «не подтверждённый»: вход остаётся по паролю, так
    /// что закрытое окно не запирает владельца.
    pub fn init_totp(&self, current_password: &str) -> Result<(String, String), TotpError> {
        let base32 = totp::base32_encode(&totp::random_secret());
        // Снимок под коротким замком, argon2 — снаружи: `inner` берёт каждый
        // cookie-запрос, и проверка пароля под ним останавливала бы весь API.
        let (snapshot, current_user, stamp, previous) = {
            let mut inner = self
                .inner
                .lock()
                .map_err(|_| TotpError::Storage("web auth lock poisoned".to_owned()))?;
            self.reload_if_changed(&mut inner);
            // Повреждённый файл — fail-closed: писать в него нельзя, иначе
            // следующее перечитывание так и останется «битым».
            if inner.broken.is_some() {
                return Err(TotpError::Storage(
                    "файл кред повреждён — выполните slskrd reset-password".to_owned(),
                ));
            }
            let Some(snapshot) = self.snapshot(&inner) else {
                return Err(TotpError::Storage(
                    "файл кред повреждён — выполните slskrd reset-password".to_owned(),
                ));
            };
            (
                snapshot,
                effective_username(&self.config_user, &inner),
                inner.stamp,
                inner.stored.clone(),
            )
        };
        if !verify_snapshot(&snapshot, &current_user, current_password) {
            return Err(TotpError::BadPassword);
        }
        let Some(stored) = previous else {
            return Err(TotpError::CredentialsRequired);
        };
        if stored.totp_confirmed() {
            return Err(TotpError::AlreadyEnabled);
        }
        let updated = Stored {
            username: stored.username.clone(),
            password_hash: stored.password_hash.clone(),
            totp_secret: Some(base32.clone()),
            totp_pending: true,
            backup_codes: Vec::new(),
            totp_last_step: 0,
        };
        let _writing = self
            .persist
            .lock()
            .map_err(|_| TotpError::Storage("persist lock poisoned".to_owned()))?;
        let _creds = lock_creds(&self.path).map_err(TotpError::Storage)?;
        {
            let mut inner = self
                .inner
                .lock()
                .map_err(|_| TotpError::Storage("web auth lock poisoned".to_owned()))?;
            self.reload_if_changed(&mut inner);
            // Пока считался argon2, креды могли сменить снаружи (reset-password).
            if inner.stamp != stamp || self.snapshot(&inner) != Some(snapshot) {
                return Err(TotpError::Storage(
                    "креды изменились во время операции — повторите".to_owned(),
                ));
            }
        }
        self.persist(&updated).map_err(TotpError::Storage)?;
        let uri = totp::otpauth_uri(&base32, &updated.username, "slskrd");
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| TotpError::Storage("web auth lock poisoned".to_owned()))?;
        inner.stored = Some(updated);
        inner.stamp = stamp_of(&self.path);
        Ok((base32, uri))
    }

    /// Подтвердить включение кодом из приложения.
    ///
    /// Резервные коды возвращаются ОДИН раз (открытым текстом), на диске —
    /// только argon2id-хеши. Прочие сессии отзываются: украденная cookie не
    /// должна переживать усиление входа.
    pub fn confirm_totp(
        &self,
        code: &str,
        now: u64,
        keep_session: Option<&str>,
    ) -> Result<Vec<String>, TotpError> {
        // Дешёвая проверка состояния ДО десяти argon2: спам по уже включённому
        // фактору не должен стоить секунды CPU на запрос (ответ тот же).
        let (state, stamp) = {
            let mut inner = self
                .inner
                .lock()
                .map_err(|_| TotpError::Storage("web auth lock poisoned".to_owned()))?;
            self.reload_if_changed(&mut inner);
            if inner.broken.is_some() {
                return Err(TotpError::Storage(
                    "файл кред повреждён — выполните slskrd reset-password".to_owned(),
                ));
            }
            let Some(stored) = inner.stored.as_ref() else {
                return Err(TotpError::CredentialsRequired);
            };
            if stored.totp_confirmed() {
                return Err(TotpError::AlreadyEnabled);
            }
            let Some(secret) = stored.totp_secret.clone() else {
                return Err(TotpError::NotEnabled);
            };
            (
                TotpState {
                    secret,
                    backup_codes: Vec::new(),
                },
                inner.stamp,
            )
        };
        // Тот же путь, что у входа: нормализация «123 456», guard длины секрета
        // и одноразовость шага — один код на все проверки.
        let check = check_code(&state, Some(code), now);
        let Some(step) = check.step.filter(|_| check.ok) else {
            return Err(TotpError::BadCode);
        };
        // ⛔ Argon2 ×10 считается ДО замков: держать `inner` на полсекунды —
        // это заморозка cookie-аутентификации всех запросов, а не «редкая
        // админская операция».
        let plain: Vec<String> = (0..BACKUP_CODES).map(|_| totp::backup_code()).collect();
        let mut hashes = Vec::with_capacity(plain.len());
        for code in &plain {
            hashes.push(hash_secret(code)?);
        }
        let _writing = self
            .persist
            .lock()
            .map_err(|_| TotpError::Storage("persist lock poisoned".to_owned()))?;
        let _creds = lock_creds(&self.path).map_err(TotpError::Storage)?;
        // Свежие креды под коротким замком: за время хеширования файл могли
        // сменить снаружи, а запись идёт без `inner` (fsync не держит API).
        let stored = {
            let mut inner = self
                .inner
                .lock()
                .map_err(|_| TotpError::Storage("web auth lock poisoned".to_owned()))?;
            self.reload_if_changed(&mut inner);
            if inner.broken.is_some() {
                return Err(TotpError::Storage(
                    "файл кред повреждён — выполните slskrd reset-password".to_owned(),
                ));
            }
            if inner.stamp != stamp {
                return Err(TotpError::Storage(
                    "креды изменились во время операции — повторите".to_owned(),
                ));
            }
            let Some(stored) = inner.stored.clone() else {
                return Err(TotpError::CredentialsRequired);
            };
            if stored.totp_secret.as_deref() != Some(state.secret.as_str())
                || stored.totp_confirmed()
            {
                return Err(TotpError::Storage(
                    "креды изменились во время операции — повторите".to_owned(),
                ));
            }
            stored
        };
        let updated = Stored {
            username: stored.username.clone(),
            password_hash: stored.password_hash.clone(),
            totp_secret: Some(state.secret.clone()),
            totp_pending: false,
            backup_codes: hashes,
            // Шаг, на котором подтвердили, — иначе тем же кодом можно войти.
            totp_last_step: step,
        };
        self.persist(&updated).map_err(TotpError::Storage)?;
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| TotpError::Storage("web auth lock poisoned".to_owned()))?;
        inner.stored = Some(updated);
        inner.stamp = stamp_of(&self.path);
        let keep = keep_session.map(str::to_owned);
        inner.sessions.retain(|id, _| Some(id) == keep.as_ref());
        Ok(plain)
    }

    /// Снять второй фактор: нужен действующий код (TOTP или резервный).
    /// Иначе снятие 2FA было бы доступно одной украденной cookie.
    pub fn disable_totp(
        &self,
        code: &str,
        now: u64,
        keep_session: Option<&str>,
    ) -> Result<(), TotpError> {
        // Сначала снимок и проверка кода БЕЗ замка (до 10 argon2 по
        // резервным кодам), затем короткая запись под замком.
        let (snapshot, stamp) = {
            let mut inner = self
                .inner
                .lock()
                .map_err(|_| TotpError::Storage("web auth lock poisoned".to_owned()))?;
            self.reload_if_changed(&mut inner);
            if inner.broken.is_some() {
                return Err(TotpError::Storage(
                    "файл кред повреждён — выполните slskrd reset-password".to_owned(),
                ));
            }
            (self.snapshot(&inner), inner.stamp)
        };
        // Снимок разбираем по ссылке: он ещё понадобится для сверки «файл не
        // сменился за время проверки».
        let state = match &snapshot {
            Some(Snapshot::Hashed {
                totp: Some(state), ..
            }) => state.clone(),
            _ => return Err(TotpError::NotEnabled),
        };
        let check = check_code(&state, Some(code), now);
        if !check.ok {
            return Err(TotpError::BadCode);
        }
        let _writing = self
            .persist
            .lock()
            .map_err(|_| TotpError::Storage("persist lock poisoned".to_owned()))?;
        let _creds = lock_creds(&self.path).map_err(TotpError::Storage)?;
        let stored = {
            let mut inner = self
                .inner
                .lock()
                .map_err(|_| TotpError::Storage("web auth lock poisoned".to_owned()))?;
            self.reload_if_changed(&mut inner);
            // Файл сменился за время проверки — снимаем по актуальному состоянию
            // и только тем кодом, который ему соответствует.
            if self.snapshot(&inner) != snapshot || inner.stamp != stamp {
                return Err(TotpError::BadCode);
            }
            let Some(stored) = inner.stored.clone() else {
                return Err(TotpError::CredentialsRequired);
            };
            stored
        };
        // ⛔ Код гасим так же, как на входе: шаг уходит вперёд, резервный код
        // вычёркивается. Без этого код, только что использованный для входа,
        // снимал второй фактор, пока не вышло окно ±1 шаг.
        let mut burned = stored;
        if !commit_code_use(&mut burned, &state, &check) {
            return Err(TotpError::BadCode);
        }
        let updated = Stored {
            username: burned.username.clone(),
            password_hash: burned.password_hash.clone(),
            totp_secret: None,
            totp_pending: false,
            backup_codes: Vec::new(),
            totp_last_step: 0,
        };
        self.persist(&updated).map_err(TotpError::Storage)?;
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| TotpError::Storage("web auth lock poisoned".to_owned()))?;
        inner.stored = Some(updated);
        inner.stamp = stamp_of(&self.path);
        let keep = keep_session.map(str::to_owned);
        inner.sessions.retain(|id, _| Some(id) == keep.as_ref());
        Ok(())
    }
}

/// Итог проверки кода. Ничего не пишет: побочное действие (сжигание
/// резервного кода) делается отдельно и только по актуальному файлу.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CodeCheck {
    ok: bool,
    /// Шаг HOTP, на котором совпало (одноразовость по шагу — в следующем круге).
    step: Option<u64>,
    /// Хеш подошедшего резервного кода: индекс в списке не годится, список
    /// между проверкой и записью мог перевыпуститься.
    backup: Option<String>,
}

/// Проверить TOTP-код или резервный код по снятому состоянию (без записи).
fn check_code(state: &TotpState, code: Option<&str>, now: u64) -> CodeCheck {
    let none = CodeCheck {
        ok: false,
        step: None,
        backup: None,
    };
    let Some(code) = presented_code(code) else {
        return none;
    };
    let secret = match totp::base32_decode(&state.secret) {
        Some(secret) => secret,
        None => return none,
    };
    // ⛔ Пустой/короткий секрет (например `totp_secret: ""` в правленом
    // файле) — это не «код известен всем», это сломанная запись: HMAC с
    // пустым ключом вычислил бы любой.
    if secret.len() < totp::SECRET_BYTES.min(16) {
        return none;
    }
    // «123 456» с пробелом — тот же код: человек вводит его с телефона.
    let digits: String = code.chars().filter(char::is_ascii_digit).collect();
    let typed = if digits.chars().count() == totp::DIGITS as usize {
        digits
    } else {
        code.to_owned()
    };
    let step = now / totp::STEP_SECONDS;
    for candidate in [step, step.saturating_sub(1), step + 1] {
        let expected = totp::hotp(&secret, candidate, totp::DIGITS);
        if constant_time_eq(expected.as_bytes(), typed.as_bytes()) {
            return CodeCheck {
                ok: true,
                step: Some(candidate),
                backup: None,
            };
        }
    }
    let normalized = totp::normalize_code(code);
    if normalized.chars().count() != BACKUP_CODE_LEN {
        return none;
    }
    for hash in &state.backup_codes {
        if verify_backup(&normalized, hash) {
            return CodeCheck {
                ok: true,
                step: None,
                backup: Some(hash.clone()),
            };
        }
    }
    none
}

/// Применить результат проверки к АКТУАЛЬНОЙ записи под замком.
///
/// ⛔ Раньше `remaining` писался из снимка, взятого до argon2: два
/// параллельных входа с одним резервным кодом давали две сессии, а второй
/// код воскрешал хеш первого. Теперь резервный код ищется по хешу в текущем
/// списке, а сменившийся секрет делает вход недействительным.
fn commit_code_use(stored: &mut Stored, state: &TotpState, check: &CodeCheck) -> bool {
    // Секрет перевыпущен или фактор снят за время проверки — код не от этого
    // секрета, вход по нему недействителен.
    if stored.totp_secret.as_deref() != Some(state.secret.as_str()) || stored.totp_pending {
        return false;
    }
    if let Some(step) = check.step {
        if stored.totp_last_step >= step {
            return false;
        }
        stored.totp_last_step = step;
        return true;
    }
    let Some(hash) = check.backup.as_deref() else {
        return false;
    };
    match stored.backup_codes.iter().position(|known| known == hash) {
        Some(index) => {
            stored.backup_codes.remove(index);
            true
        }
        None => false,
    }
}

/// Введённый код без пробелов; пустая строка — кода нет.
fn presented_code(code: Option<&str>) -> Option<&str> {
    code.map(str::trim).filter(|code| !code.is_empty())
}

/// Сравнить резервный код с argon2id-хешем (тот же argon2, что у пароля).
fn verify_backup(code: &str, hash: &str) -> bool {
    let hash = match PasswordHash::new(hash) {
        Ok(hash) => hash,
        Err(_) => return false,
    };
    Argon2::default()
        .verify_password(code.as_bytes(), &hash)
        .is_ok()
}

/// argon2id-хеш короткого секрета (резервного кода).
fn hash_secret(secret: &str) -> Result<String, TotpError> {
    let salt = SaltString::encode_b64(uuid::Uuid::new_v4().as_bytes())
        .map_err(|error| TotpError::Storage(format!("salt: {error}")))?;
    let hash = Argon2::default()
        .hash_password(secret.as_bytes(), &salt)
        .map_err(|error| TotpError::Storage(format!("hash: {error}")))?;
    Ok(hash.to_string())
}

/// Текущее Unix-время в секундах (TOTP сверяет окно ±1 шаг).
pub fn now_seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

/// Ключ для счётчика попыток: у IPv6 берём /64 — один хост иначе получает по
/// пять попыток на каждый из 2^64 адресов, и лимит не значит ничего.
fn attempt_key(ip: IpAddr) -> IpAddr {
    // ⛔ Сначала канонизируем: на dual-stack слушателе IPv4 приходит как
    // ::ffff:a.b.c.d, и обнуление последних 8 байт сделало бы из ЛЮБОГО IPv4
    // адрес :: — все клиенты делили одну корзину, включая владельца.
    match ip.to_canonical() {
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
    /// Вход. `code` — код второго фактора, если он включён.
    ///
    /// ⛔ Запрос без кода при включённом втором факторе получает ОДИН и тот
    /// же ответ (`TotpRequired`) при любом пароле: иначе перебор узнавал бы,
    /// что пароль верен, и оставался только код.
    pub fn login(
        &self,
        ip: Option<IpAddr>,
        username: &str,
        password: &str,
        code: Option<&str>,
    ) -> Result<String, LoginError> {
        self.login_at(ip, username, password, code, now_seconds())
    }

    /// Тот же вход, но с явным временем проверки кода.
    ///
    /// Нужен тестам повтора шага: между двумя вызовами могут перекатиться
    /// 30 секунд, и тогда «тот же шаг» незаметно превращается в следующий.
    /// Поведение не меняется — публичный `login` подставляет `now_seconds()`.
    fn login_at(
        &self,
        ip: Option<IpAddr>,
        username: &str,
        password: &str,
        code: Option<&str>,
        now: u64,
    ) -> Result<String, LoginError> {
        let key = attempt_key(ip.unwrap_or(IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED)));
        let snapshot = {
            let mut inner = self.inner.lock().map_err(|_| LoginError::BadCredentials)?;
            self.reload_if_changed(&mut inner);
            prune_attempts(&mut inner, Instant::now());
            if let Some(wait) = blocked_for(&inner, key) {
                return Err(LoginError::TooManyAttempts(wait));
            }
            // ⛔ Неудачу считаем СРАЗУ, до дорогой проверки: иначе пачка
            // параллельных запросов читала `blocked_for` до регистрации и вся
            // проходила без паузы. Успех снимает отметку ниже.
            register_failure(&mut inner, key);
            self.snapshot(&inner)
        };
        // Повреждённый файл кред: вход запрещён (fail-closed).
        let Some(snapshot) = snapshot else {
            return Err(LoginError::BadCredentials);
        };
        // Второй фактор действует только вместе с файлом кредов: встроенная
        // admin/admin его не имеет.
        let totp = match &snapshot {
            Snapshot::Hashed { totp, .. } => totp.clone(),
            Snapshot::Plain { .. } => None,
        };
        if totp.is_some() && presented_code(code).is_none() {
            // Ничего не проверено: ни одного argon2 не потрачено, пароль не
            // сверялся. Такой запрос не должен сжигать попытку — иначе два
            // шага формы входа стоят владельцу одной попытки из пяти.
            self.refund_failure(key);
            return Err(LoginError::TotpRequired);
        }
        // Потолок на параллельные argon2: один вход с 10-символьным «кодом»
        // стоит до 11 хешей, и пачка таких запросов без потолка съедает CPU и
        // память. Отказ — та же пауза, что у перебора, и попытка возвращается.
        let Some(_permit) = self.acquire_hash_permit() else {
            self.refund_failure(key);
            return Err(LoginError::TooManyAttempts(1));
        };
        let password_ok = verify_snapshot(&snapshot, username, password);
        // Код проверяем всегда (`&`, а не `&&`), но побочных действий здесь
        // нет: резервный код жжётся только после верного пароля и под замком.
        let check = match totp.as_ref() {
            None => CodeCheck {
                ok: true,
                step: None,
                backup: None,
            },
            Some(state) => check_code(state, code, now),
        };
        // ⛔ Коммит входа — под теми же замками и по АКТУАЛЬНОМУ файлу: argon2
        // считается сотни миллисекунд, и за это время могли включить второй
        // фактор, отозвать сессии или сменить пароль. `persist` берём первым —
        // тот же порядок, что у `change_credentials`, иначе возможен дедлок.
        let _writing = self
            .persist
            .lock()
            .map_err(|_| LoginError::BadCredentials)?;
        let _creds = lock_creds(&self.path).map_err(|_| LoginError::BadCredentials)?;
        let mut inner = self.inner.lock().map_err(|_| LoginError::BadCredentials)?;
        self.reload_if_changed(&mut inner);
        if self.snapshot(&inner) != Some(snapshot) {
            return Err(LoginError::BadCredentials);
        }
        if !(password_ok & check.ok) {
            return Err(LoginError::BadCredentials);
        }
        // Без второго фактора писать нечего — короткий путь под текущим замком.
        let Some(state) = totp.as_ref() else {
            inner.attempts.remove(&key);
            return Ok(new_session(&mut inner));
        };
        // ⛔ Использование кода применяем к КОПИИ: упавшая запись не должна
        // сжигать резервный код и двигать шаг в памяти — иначе при отказе диска
        // код исчезает, а файл об этом не знает (stamp не меняется, reload не
        // откатит).
        let previous = inner.stored.clone();
        let Some(mut updated) = previous.clone() else {
            return Err(LoginError::BadCredentials);
        };
        if !commit_code_use(&mut updated, state, &check) {
            return Err(LoginError::BadCredentials);
        }
        // Запись — без `inner`: fsync не должен держать cookie-аутентификацию.
        drop(inner);
        self.persist(&updated)
            .map_err(|_| LoginError::BadCredentials)?;
        let mut inner = self.inner.lock().map_err(|_| LoginError::BadCredentials)?;
        // Пока шла запись, состояние могли сменить изнутри процесса; публикуем
        // только поверх того же секрета.
        if inner.stored.as_ref() != previous.as_ref() {
            return Err(LoginError::BadCredentials);
        }
        inner.stored = Some(updated);
        inner.stamp = stamp_of(&self.path);
        inner.attempts.remove(&key);
        Ok(new_session(&mut inner))
    }

    /// Взять пропуск на дорогую проверку; `None` — потолок уже выбран.
    fn acquire_hash_permit(&self) -> Option<HashPermit<'_>> {
        let mut current = self.hashing.load(Ordering::SeqCst);
        loop {
            if current >= MAX_CONCURRENT_HASHES {
                return None;
            }
            match self.hashing.compare_exchange_weak(
                current,
                current + 1,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => return Some(HashPermit(&self.hashing)),
                Err(actual) => current = actual,
            }
        }
    }

    /// Вернуть одну неудачу, зарегистрированную авансом.
    ///
    /// Нужно ровно для ветки «код не передан»: там не было ни проверки пароля,
    /// ни argon2, значит попытка не была потрачена. Пре-регистрация остаётся
    /// (она и глушит параллельные всплески), но неоплаченная запись снимается.
    fn refund_failure(&self, key: IpAddr) {
        let Ok(mut inner) = self.inner.lock() else {
            return;
        };
        let remove = match inner.attempts.get_mut(&key) {
            Some(attempt) => {
                attempt.failed = attempt.failed.saturating_sub(1);
                if attempt.failed < MAX_FAILED_BEFORE_BLOCK {
                    attempt.blocked_until = None;
                }
                attempt.failed == 0
            }
            None => false,
        };
        if remove {
            inner.attempts.remove(&key);
        }
    }

    /// Пауза для адреса по неудачам второго фактора.
    ///
    /// ⛔ Без этого `disable` перебирается: 3 кода из 10^6 на запрос, при
    /// тысяче запросов в секунду — минуты (ревью раунда 2, 2).
    pub fn totp_blocked_for(&self, ip: Option<IpAddr>) -> Option<u64> {
        let key = attempt_key(ip.unwrap_or(IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED)));
        let Ok(mut inner) = self.inner.lock() else {
            // Замок отравлен: состояние неизвестно, но троттлинг не должен
            // молча выключаться — отвечаем консервативной паузой.
            return Some(MAX_BLOCK_SECONDS);
        };
        prune_attempts(&mut inner, Instant::now());
        blocked_for(&inner, key)
    }

    /// Учесть неудачу второго фактора: тот же счётчик и та же пауза, что у
    /// пароля — админ не должен отличать «перебор пароля» от «перебор кода».
    pub fn totp_failed(&self, ip: Option<IpAddr>) {
        let key = attempt_key(ip.unwrap_or(IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED)));
        if let Ok(mut inner) = self.inner.lock() {
            register_failure(&mut inner, key);
        }
    }

    /// Успех второго фактора сбрасывает счётчик своего адреса.
    pub fn totp_succeeded(&self, ip: Option<IpAddr>) {
        let key = attempt_key(ip.unwrap_or(IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED)));
        if let Ok(mut inner) = self.inner.lock() {
            inner.attempts.remove(&key);
        }
    }

    /// Валидна ли сессия; просроченные убираются по ходу проверки.
    pub fn session_valid(&self, id: &str) -> bool {
        let Ok(mut inner) = self.inner.lock() else {
            return false;
        };
        // Без перечитывания украденная cookie жила до TTL даже после
        // `reset-password` из другого процесса (ревью раунда 2, 7).
        self.reload_if_changed(&mut inner);
        if inner.broken.is_some() {
            return false;
        }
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
        let (snapshot, current_user, stamp, previous, keep_alive) = {
            let mut inner = self
                .inner
                .lock()
                .map_err(|_| CredentialsError::Storage("web auth lock poisoned".to_owned()))?;
            self.reload_if_changed(&mut inner);
            let snapshot = self.snapshot(&inner);
            // Жива ли сессия владельца ДО записи: параллельный cookie-запрос за
            // время записи может увидеть новый файл и вычистить сессии.
            let keep_alive = keep_session.is_some_and(|id| inner.sessions.contains_key(id));
            (
                snapshot,
                effective_username(&self.config_user, &inner),
                inner.stamp,
                inner.stored.clone(),
                keep_alive,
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
        // Второй фактор переживает смену пароля: иначе сброс пароля из UI
        // был бы способом снять 2FA, не зная кода.
        let stored = Stored {
            username: username.to_owned(),
            password_hash: hash,
            totp_secret: previous
                .as_ref()
                .and_then(|stored| stored.totp_secret.clone()),
            totp_pending: previous.as_ref().is_some_and(|stored| stored.totp_pending),
            backup_codes: previous
                .as_ref()
                .map(|stored| stored.backup_codes.clone())
                .unwrap_or_default(),
            // Смена пароля не должна обнулять защиту от повтора кода.
            totp_last_step: previous
                .as_ref()
                .map(|stored| stored.totp_last_step)
                .unwrap_or(0),
        };
        // Запись сериализуем отдельным мьютексом: два писателя (UI и
        // reset-password из другого процесса) не должны перетирать tmp-файлы,
        // а fsync не должен держать `inner` — его берёт каждый cookie-запрос.
        let _writing = self
            .persist
            .lock()
            .map_err(|_| CredentialsError::Storage("persist lock poisoned".to_owned()))?;
        let _creds = lock_creds(&self.path).map_err(CredentialsError::Storage)?;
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
        // Параллельный cookie-запрос за время записи мог увидеть новый файл и
        // вычистить сессии (`reload_if_changed`) — владельца нельзя выкидывать
        // из его же смены пароля.
        if keep_alive {
            if let Some(id) = keep {
                inner.sessions.insert(id, Instant::now());
            }
        }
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
        // `broken` перепроверяем всегда: отпечаток может вернуться к прежнему
        // значению (файл удалили и создали заново, ровно тот же тик), и тогда
        // ранний выход оставил бы вход закрытым до рестарта.
        if current == inner.stamp && inner.broken.is_none() {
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
                    // Секрет испорчен — старые cookie больше ничего не
                    // подтверждают: вход закрыт до починки файла.
                    inner.sessions.clear();
                    // Отпечаток НЕ запоминаем: иначе починка файла (chmod/замена
                    // без смены mtime+len) не будет замечена — вечная блокировка.
                }
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                // Удаление файла после смены пароля не должно откатывать вход
                // к стандартной паре.
                if inner.stored.is_some() {
                    inner.broken = Some("web_auth.json удалён".to_owned());
                    inner.sessions.clear();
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
                inner.sessions.clear();
            }
        }
    }

    fn snapshot(&self, inner: &Inner) -> Option<Snapshot> {
        if inner.broken.is_some() {
            return None;
        }
        if let Some(stored) = inner.stored.as_ref() {
            // Секрет передаём только подтверждённый: «pending» ещё не требует
            // кода — владелец может передумать у QR.
            let totp = stored.totp_confirmed().then(|| TotpState {
                secret: stored.totp_secret.clone().unwrap_or_default(),
                backup_codes: stored.backup_codes.clone(),
            });
            return Some(Snapshot::Hashed {
                username: stored.username.clone(),
                hash: stored.password_hash.clone(),
                totp,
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

    /// Запись кредов. Вызывающий обязан держать межпроцессный `lock_creds`
    /// (его берут все пути записи перед сверкой отпечатка) — иначе окно
    /// «сверил → записал» открыто для CLI.
    fn persist(&self, stored: &Stored) -> Result<(), String> {
        write_creds(&self.path, stored)
    }
}

fn verify_snapshot(snapshot: &Snapshot, username: &str, password: &str) -> bool {
    match snapshot {
        Snapshot::Hashed {
            username: expected,
            hash,
            ..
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
    // Межпроцессный замок берёт именно эта функция (её же зовёт CLI).
    let _guard = lock_creds(path)?;
    write_creds(path, stored)
}

/// Запись без взятия межпроцессного замка: вызывающий уже держит `CredsGuard`.
fn write_creds(path: &std::path::Path, stored: &Stored) -> Result<(), String> {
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
    // Поэтому ошибка синхронизации каталога — ОШИБКА, а не предупреждение:
    // вызывающий покажет её владельцу, а не сообщит об успешной смене пароля.
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        let dir = std::fs::File::open(parent)
            .map_err(|error| format!("open каталога {}: {error}", parent.display()))?;
        dir.sync_all()
            .map_err(|error| format!("fsync каталога {}: {error}", parent.display()))?;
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
    // Секрет TOTP и резервные коды сюда не переносятся: сброс через SSH —
    // единственный путь восстановления при потерянном телефоне, он обязан
    // снимать второй фактор вместе с паролем.
    let stored = Stored {
        username,
        password_hash: hash,
        totp_secret: None,
        totp_pending: false,
        backup_codes: Vec::new(),
        totp_last_step: 0,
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
    // Чистим карту здесь же: `totp_failed` зовёт эту функцию без всякого
    // `blocked_for`, и без prune карта росла бы выше потолка.
    prune_attempts(inner, now);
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
/// адресов (особенно IPv6) тихо съедает память. Неблокированные счётчики нельзя
/// сбрасывать целиком: атакующий «смыл» бы свой счётчик наплывом чужих адресов.
fn prune_attempts(inner: &mut Inner, now: Instant) {
    inner.attempts.retain(|_, attempt| {
        matches!(attempt.blocked_until, Some(until) if until > now)
            || now.saturating_duration_since(attempt.last) < ATTEMPT_TTL
    });
    if inner.attempts.len() <= MAX_TRACKED_IPS {
        return;
    }
    // Уходит запись с наименьшим ОСТАТКОМ паузы (у неблокированных он нулевой):
    // если вся карта заблокирована, сносим ту паузу, которая и так почти
    // истекла, — прежняя сортировка «блокирован/нет» при полной карте снимала
    // активные паузы и открывала перебор.
    let now = Instant::now();
    let mut evictable: Vec<(IpAddr, u64, Instant)> = inner
        .attempts
        .iter()
        .map(|(key, attempt)| {
            let remaining = match attempt.blocked_until {
                Some(until) if until > now => until.duration_since(now).as_secs(),
                _ => 0,
            };
            (*key, remaining, attempt.last)
        })
        .collect();
    evictable.sort_by_key(|(_, remaining, last)| (*remaining, *last));
    let excess = inner.attempts.len() - MAX_TRACKED_IPS;
    for (key, _, _) in evictable.into_iter().take(excess) {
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

/// argon2id-хеш известного пароля для теста обратной совместимости файла.
#[cfg(test)]
fn legacy_password_hash() -> String {
    let salt = SaltString::encode_b64(b"legacy-salt-0123").unwrap();
    Argon2::default()
        .hash_password(b"secret", &salt)
        .unwrap()
        .to_string()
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
            auth.login(None, "admin", "wrong", None).unwrap_err(),
            LoginError::BadCredentials
        );
        let session = auth
            .login(None, "admin", "admin", None)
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
        assert!(auth.login(None, "admin", "admin", None).is_ok());
        std::fs::write(clean.join("web_auth.json"), b"{broken").unwrap();
        assert_eq!(
            auth.login(None, "admin", "admin", None).unwrap_err(),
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
        assert!(auth.login(None, "admin", "admin", None).is_ok());
        let temp = reset_password_to_temp(dir.to_str().unwrap(), "operator").unwrap();
        // Тот же процесс: старый пароль должен умереть сразу после записи файла.
        assert_eq!(
            auth.login(None, "admin", "admin", None).unwrap_err(),
            LoginError::BadCredentials
        );
        assert!(auth.login(None, "operator", &temp, None).is_ok());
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
        assert!(auth.login(None, "admin", "admin", None).is_ok());
        auth.change_credentials("admin", "dima", "newpassword1", None)
            .expect("смена работает при дефолтной паре");
        assert!(auth.login(None, "dima", "newpassword1", None).is_ok());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn config_credentials_override_the_default() {
        let auth = WebAuth::in_memory("webadmin", "fromconfig123");
        assert_eq!(auth.username(), "webadmin");
        assert!(!auth.is_default_password());
        assert_eq!(
            auth.login(None, "admin", "admin", None).unwrap_err(),
            LoginError::BadCredentials
        );
        assert!(auth.login(None, "webadmin", "fromconfig123", None).is_ok());
    }

    #[test]
    fn change_credentials_persists_hash_and_keeps_own_session() {
        let dir = temp_dir("change");
        let auth = WebAuth::load(dir.to_str().unwrap(), "", "").unwrap();
        let session = auth.login(None, "admin", "admin", None).unwrap();
        let other = auth.login(None, "admin", "admin", None).unwrap();
        auth.change_credentials("admin", "dima", "newpassword1", Some(&session))
            .expect("смена");
        assert_eq!(auth.username(), "dima");
        assert!(!auth.is_default_password());
        assert!(auth.session_valid(&session));
        assert!(!auth.session_valid(&other), "остальные сессии отзываются");
        assert_eq!(
            auth.login(None, "admin", "admin", None).unwrap_err(),
            LoginError::BadCredentials
        );
        let fresh = auth
            .login(None, "dima", "newpassword1", None)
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
        assert!(reloaded.login(None, "dima", "newpassword1", None).is_ok());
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
            let _ = auth.login(Some(noisy), "admin", "wrong", None);
        }
        match auth.login(Some(noisy), "admin", "admin", None) {
            Err(LoginError::TooManyAttempts(wait)) => assert!(wait >= 1),
            other => panic!("ожидалась пауза, получено {other:?}"),
        }
        assert!(
            auth.login(Some(owner), "admin", "admin", None).is_ok(),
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
        let session = auth.login(None, "admin", "admin", None).unwrap();
        assert!(auth.session_valid(&session));
        let temp = reset_password_to_temp(dir.to_str().unwrap(), "admin").unwrap();
        // Первый же вход после сброса перечитывает файл и убивает старые cookie.
        assert_eq!(
            auth.login(None, "admin", "admin", None).unwrap_err(),
            LoginError::BadCredentials
        );
        assert!(
            !auth.session_valid(&session),
            "украденная cookie должна умереть"
        );
        assert!(auth.login(None, "admin", &temp, None).is_ok());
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
        assert!(auth.login(None, "dima", "newpassword1", None).is_ok());

        std::fs::write(&path, b"garbage").unwrap();
        assert_eq!(
            auth.login(None, "dima", "newpassword1", None).unwrap_err(),
            LoginError::BadCredentials
        );

        std::fs::write(&path, &good).unwrap();
        assert!(
            auth.login(None, "dima", "newpassword1", None).is_ok(),
            "починенный файл должен снова пускать"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn sessions_are_capped() {
        let auth = WebAuth::in_memory_default();
        let mut ids = vec![];
        for _ in 0..MAX_SESSIONS + 5 {
            ids.push(auth.login(None, "admin", "admin", None).unwrap());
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
            let _ = auth.login(Some(first), "admin", "wrong", None);
        }
        // Другой адрес того же /64 — тот же счётчик.
        match auth.login(Some(sibling), "admin", "admin", None) {
            Err(LoginError::TooManyAttempts(_)) => {}
            other_result => panic!("ожидалась пауза для /64, получено {other_result:?}"),
        }
        // Другой /64 не страдает.
        assert!(auth.login(Some(other), "admin", "admin", None).is_ok());
    }

    /// Mapped-IPv4 с dual-stack слушателя не схлопывается в `::`: иначе все
    /// IPv4-клиенты делили бы одну корзину, включая владельца.
    #[test]
    fn mapped_ipv4_clients_get_their_own_buckets() {
        let auth = WebAuth::in_memory_default();
        let noisy: IpAddr = "::ffff:203.0.113.9".parse().unwrap();
        let owner: IpAddr = "::ffff:192.0.2.10".parse().unwrap();
        for _ in 0..MAX_FAILED_BEFORE_BLOCK {
            let _ = auth.login(Some(noisy), "admin", "wrong", None);
        }
        match auth.login(Some(noisy), "admin", "admin", None) {
            Err(LoginError::TooManyAttempts(_)) => {}
            other_result => panic!("ожидалась пауза для своего адреса, {other_result:?}"),
        }
        assert!(
            auth.login(Some(owner), "admin", "admin", None).is_ok(),
            "соседний IPv4-клиент не должен попадать в чужую корзину"
        );
        // И это та же корзина, что у «чистого» IPv4: один клиент — один счётчик.
        let plain: IpAddr = "192.0.2.10".parse().unwrap();
        assert_eq!(attempt_key(plain), attempt_key(owner));
    }

    /// Включение второго фактора: QR → подтверждение кодом → вход только с
    /// кодом, причём ответ на запрос без кода одинаков при любом пароле.
    #[test]
    fn totp_requires_a_code_once_confirmed() {
        let dir = temp_dir("totp");
        let auth = WebAuth::load(dir.to_str().unwrap(), "", "").unwrap();
        auth.change_credentials("admin", "dima", "newpassword1", None)
            .expect("пароль сменён — файл кредов появился");
        let (secret, uri) = auth.init_totp("newpassword1").expect("секрет выдаётся");
        assert!(
            uri.starts_with("otpauth://totp/slskrd:dima?secret="),
            "{uri}"
        );
        // Секрет записан как «не подтверждённый»: вход пока по паролю.
        assert!(!auth.totp_enabled());
        assert!(auth.login(None, "dima", "newpassword1", None).is_ok());

        let now = now_seconds();
        let secret_bytes = totp::base32_decode(&secret).expect("base32");
        let code = totp::totp_at(&secret_bytes, now, totp::DIGITS);
        let backups = auth
            .confirm_totp(&code, now, None)
            .expect("код подтверждает включение");
        assert_eq!(backups.len(), BACKUP_CODES);
        assert!(auth.totp_enabled());

        // Без кода — TotpRequired при ЛЮБОМ пароле: перебор не узнаёт, верен
        // ли пароль.
        assert_eq!(
            auth.login(None, "dima", "newpassword1", None).unwrap_err(),
            LoginError::TotpRequired
        );
        assert_eq!(
            auth.login(None, "dima", "wrong", None).unwrap_err(),
            LoginError::TotpRequired
        );
        // С кодом: вход; неверный код и неверный пароль — ОДНА ошибка.
        // ⛔ Код подтверждения уже израсходован (`totp_last_step`), поэтому на
        // вход берём следующий шаг: окно ±1 его принимает.
        let next = totp::totp_at(&secret_bytes, now + totp::STEP_SECONDS, totp::DIGITS);
        let session = auth
            .login(None, "dima", "newpassword1", Some(next.as_str()))
            .expect("верный код входит");
        assert!(auth.session_valid(&session));
        assert_eq!(
            auth.login(None, "dima", "newpassword1", Some("000000"))
                .unwrap_err(),
            LoginError::BadCredentials
        );
        assert_eq!(
            auth.login(None, "dima", "nope", Some(code.as_str()))
                .unwrap_err(),
            LoginError::BadCredentials
        );

        // На диске — ни открытых резервных кодов, ни пароля.
        let raw = std::fs::read_to_string(dir.join("web_auth.json")).unwrap();
        assert!(!raw.contains(&backups[0]), "резервные коды только хешами");
        assert!(!raw.contains("newpassword1"));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Резервный код одноразовый: второй раз им не войти.
    #[test]
    fn backup_code_is_consumed_on_use() {
        let dir = temp_dir("totp-backup");
        let auth = WebAuth::load(dir.to_str().unwrap(), "", "").unwrap();
        auth.change_credentials("admin", "dima", "newpassword1", None)
            .unwrap();
        let (secret, _) = auth.init_totp("newpassword1").unwrap();
        let now = now_seconds();
        let secret_bytes = totp::base32_decode(&secret).unwrap();
        let code = totp::totp_at(&secret_bytes, now, totp::DIGITS);
        let backups = auth.confirm_totp(&code, now, None).unwrap();

        let session = auth
            .login(None, "dima", "newpassword1", Some(backups[2].as_str()))
            .expect("резервный код пускает");
        assert!(auth.session_valid(&session));
        assert_eq!(
            auth.login(None, "dima", "newpassword1", Some(backups[2].as_str()))
                .unwrap_err(),
            LoginError::BadCredentials,
            "использованный резервный код сгорел"
        );
        // Остальные коды живы.
        assert!(auth
            .login(None, "dima", "newpassword1", Some(backups[3].as_str()))
            .is_ok());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Снятие второго фактора требует действующий код.
    #[test]
    fn disable_totp_requires_a_valid_code() {
        let dir = temp_dir("totp-disable");
        let auth = WebAuth::load(dir.to_str().unwrap(), "", "").unwrap();
        auth.change_credentials("admin", "dima", "newpassword1", None)
            .unwrap();
        let (secret, _) = auth.init_totp("newpassword1").unwrap();
        let now = now_seconds();
        let secret_bytes = totp::base32_decode(&secret).unwrap();
        let code = totp::totp_at(&secret_bytes, now, totp::DIGITS);
        auth.confirm_totp(&code, now, None).unwrap();

        assert_eq!(
            auth.disable_totp("000000", now, None).unwrap_err(),
            TotpError::BadCode
        );
        assert!(auth.totp_enabled(), "неверный код ничего не снимает");
        // Код подтверждения израсходован — снятие идёт следующим шагом.
        let next = totp::totp_at(&secret_bytes, now + totp::STEP_SECONDS, totp::DIGITS);
        auth.disable_totp(&next, now, None)
            .expect("верный код снимает");
        assert!(!auth.totp_enabled());
        assert!(
            auth.login(None, "dima", "newpassword1", None).is_ok(),
            "после снятия вход снова по паролю"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// `reset-password` по SSH снимает и второй фактор: потерянный телефон не
    /// должен запирать админку.
    #[test]
    fn reset_password_clears_totp() {
        let dir = temp_dir("totp-reset");
        let auth = WebAuth::load(dir.to_str().unwrap(), "", "").unwrap();
        auth.change_credentials("admin", "dima", "newpassword1", None)
            .unwrap();
        let (secret, _) = auth.init_totp("newpassword1").unwrap();
        let now = now_seconds();
        let secret_bytes = totp::base32_decode(&secret).unwrap();
        auth.confirm_totp(&totp::totp_at(&secret_bytes, now, totp::DIGITS), now, None)
            .unwrap();
        assert!(auth.totp_enabled());

        let temp = reset_password_to_temp(dir.to_str().unwrap(), "operator").unwrap();
        assert!(!auth.totp_enabled(), "сброс снимает второй фактор");
        assert!(auth.login(None, "operator", &temp, None).is_ok());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Старый `web_auth.json` без полей TOTP = «выключено» (обратная
    /// совместимость), а включение без файла кредов запрещено.
    #[test]
    fn totp_is_off_for_old_files_and_needs_credentials() {
        let dir = temp_dir("totp-legacy");
        let path = dir.join("web_auth.json");
        let old = serde_json::json!({
            "username": "dima",
            "password_hash": legacy_password_hash(),
        });
        std::fs::write(&path, old.to_string().as_bytes()).unwrap();
        let auth = WebAuth::load(dir.to_str().unwrap(), "", "").unwrap();
        assert!(!auth.totp_enabled(), "нет полей — нет второго фактора");
        assert!(
            auth.login(None, "dima", "secret", Some("123456")).is_ok(),
            "без включённого TOTP код игнорируется"
        );

        let fresh = temp_dir("totp-nofile");
        let default = WebAuth::load(fresh.to_str().unwrap(), "", "").unwrap();
        assert_eq!(
            default.init_totp("admin").unwrap_err(),
            TotpError::CredentialsRequired,
            "встроенная admin/admin не должна носить второй фактор"
        );
        std::fs::remove_dir_all(&dir).ok();
        std::fs::remove_dir_all(&fresh).ok();
    }

    /// Опечатка в пароле не должна сжигать резервный код (ревью bc86dc8, 3).
    #[test]
    fn wrong_password_does_not_burn_a_backup_code() {
        let dir = temp_dir("totp-burn-guard");
        let auth = WebAuth::load(dir.to_str().unwrap(), "", "").unwrap();
        auth.change_credentials("admin", "dima", "newpassword1", None)
            .unwrap();
        let (secret, _) = auth.init_totp("newpassword1").unwrap();
        let now = now_seconds();
        let secret_bytes = totp::base32_decode(&secret).unwrap();
        let backups = auth
            .confirm_totp(&totp::totp_at(&secret_bytes, now, totp::DIGITS), now, None)
            .unwrap();

        assert_eq!(
            auth.login(None, "dima", "wrong", Some(backups[4].as_str()))
                .unwrap_err(),
            LoginError::BadCredentials
        );
        // Тот же код с верным паролем обязан ещё работать.
        assert!(
            auth.login(None, "dima", "newpassword1", Some(backups[4].as_str()))
                .is_ok(),
            "код не должен сгорать от опечатки в пароле"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Постановка фактора требует текущий пароль (ревью bc86dc8, 5):
    /// украденная cookie не должна привязать к себе новый второй фактор.
    #[test]
    fn enabling_totp_requires_the_current_password() {
        let dir = temp_dir("totp-enable-gate");
        let auth = WebAuth::load(dir.to_str().unwrap(), "", "").unwrap();
        auth.change_credentials("admin", "dima", "newpassword1", None)
            .unwrap();
        assert_eq!(auth.init_totp("wrong").unwrap_err(), TotpError::BadPassword);
        assert!(!auth.totp_pending(), "неверный пароль ничего не выдаёт");
        assert!(auth.init_totp("newpassword1").is_ok());
        assert!(auth.totp_pending());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Повреждённый файл кред: операции фактора отказывают, а не пишут в него
    /// по устаревшему снимку (ревью bc86dc8, 9).
    #[test]
    fn totp_operations_refuse_a_broken_credentials_file() {
        let dir = temp_dir("totp-broken");
        let auth = WebAuth::load(dir.to_str().unwrap(), "", "").unwrap();
        auth.change_credentials("admin", "dima", "newpassword1", None)
            .unwrap();
        std::fs::write(dir.join("web_auth.json"), b"{broken").unwrap();
        assert!(matches!(
            auth.init_totp("newpassword1"),
            Err(TotpError::Storage(_))
        ));
        assert!(matches!(
            auth.confirm_totp("123456", now_seconds(), None),
            Err(TotpError::Storage(_))
        ));
        assert!(matches!(
            auth.disable_totp("123456", now_seconds(), None),
            Err(TotpError::Storage(_))
        ));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Удаление файла кредов убивает cookie: секрет потерян — сессия тоже
    /// (ревью bc86dc8, 10).
    #[test]
    fn deleting_the_credentials_file_ends_sessions() {
        let dir = temp_dir("totp-lost-file");
        let auth = WebAuth::load(dir.to_str().unwrap(), "", "").unwrap();
        auth.change_credentials("admin", "dima", "newpassword1", None)
            .unwrap();
        let session = auth
            .login(None, "dima", "newpassword1", None)
            .expect("вход");
        std::fs::remove_file(dir.join("web_auth.json")).unwrap();
        // Следующий вход перечитывает файл и закрывает вход.
        assert_eq!(
            auth.login(None, "dima", "newpassword1", None).unwrap_err(),
            LoginError::BadCredentials
        );
        assert!(
            !auth.session_valid(&session),
            "cookie не переживает потерю секрета"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// RFC 6238 §5.2: принятый шаг больше не принимается — подсмотренный код
    /// не должен давать вторую сессию в том же окне (ревью раунда 2, 4).
    #[test]
    fn an_accepted_step_is_not_accepted_twice() {
        let dir = temp_dir("totp-replay");
        let auth = WebAuth::load(dir.to_str().unwrap(), "", "").unwrap();
        auth.change_credentials("admin", "dima", "newpassword1", None)
            .unwrap();
        let (secret, _) = auth.init_totp("newpassword1").unwrap();
        // ⛔ Время фиксируем в СЕРЕДИНЕ шага и передаём явно во все вызовы:
        // иначе между `confirm_totp` и `login` могут перекатиться 30 секунд,
        // код окажется из другого шага, и проверка повтора перестанет
        // срабатывать — тест станет флейком, ничего не проверяя.
        let now = now_seconds() / totp::STEP_SECONDS * totp::STEP_SECONDS + totp::STEP_SECONDS / 2;
        let secret_bytes = totp::base32_decode(&secret).unwrap();
        let code = totp::totp_at(&secret_bytes, now, totp::DIGITS);
        auth.confirm_totp(&code, now, None).unwrap();

        // Код подтверждения израсходован: первый вход — следующим шагом.
        let next = totp::totp_at(&secret_bytes, now + totp::STEP_SECONDS, totp::DIGITS);
        assert!(
            auth.login_at(None, "dima", "newpassword1", Some(next.as_str()), now)
                .is_ok(),
            "первый вход с кодом проходит"
        );
        assert_eq!(
            auth.login_at(None, "dima", "newpassword1", Some(next.as_str()), now)
                .unwrap_err(),
            LoginError::BadCredentials,
            "тот же шаг второй раз не принимается"
        );
        // И подтвердивший код тоже уже не годится для входа.
        assert_eq!(
            auth.login_at(None, "dima", "newpassword1", Some(code.as_str()), now)
                .unwrap_err(),
            LoginError::BadCredentials,
            "код, которым включили фактор, не даёт сессию"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Тот же код не снимает второй фактор сразу после входа (RFC 6238 §5.2).
    #[test]
    fn a_code_used_to_log_in_cannot_disable_two_factor() {
        let dir = temp_dir("totp-disable-replay");
        let auth = WebAuth::load(dir.to_str().unwrap(), "", "").unwrap();
        auth.change_credentials("admin", "dima", "newpassword1", None)
            .unwrap();
        let (secret, _) = auth.init_totp("newpassword1").unwrap();
        let now = now_seconds() / totp::STEP_SECONDS * totp::STEP_SECONDS + totp::STEP_SECONDS / 2;
        let secret_bytes = totp::base32_decode(&secret).unwrap();
        let code = totp::totp_at(&secret_bytes, now, totp::DIGITS);
        auth.confirm_totp(&code, now, None).unwrap();

        let next = totp::totp_at(&secret_bytes, now + totp::STEP_SECONDS, totp::DIGITS);
        auth.login_at(None, "dima", "newpassword1", Some(next.as_str()), now)
            .expect("вход тем же кодом");
        // Подсмотренный код уже принят на входе — снять им фактор нельзя.
        assert_eq!(
            auth.disable_totp(&next, now, None).unwrap_err(),
            TotpError::BadCode
        );
        assert!(auth.totp_enabled(), "фактор остался включённым");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Запрос без кода ничего не проверяет и не должен сжигать попытку:
    /// двухшаговая форма входа иначе съедала бы лимит на каждом входе.
    #[test]
    fn a_request_without_a_code_does_not_burn_an_attempt() {
        let dir = temp_dir("totp-attempts");
        let auth = WebAuth::load(dir.to_str().unwrap(), "", "").unwrap();
        auth.change_credentials("admin", "dima", "newpassword1", None)
            .unwrap();
        let (secret, _) = auth.init_totp("newpassword1").unwrap();
        let now = now_seconds() / totp::STEP_SECONDS * totp::STEP_SECONDS + totp::STEP_SECONDS / 2;
        let secret_bytes = totp::base32_decode(&secret).unwrap();
        let code = totp::totp_at(&secret_bytes, now, totp::DIGITS);
        auth.confirm_totp(&code, now, None).unwrap();

        let ip: IpAddr = "198.51.100.7".parse().unwrap();
        for _ in 0..MAX_FAILED_BEFORE_BLOCK * 2 {
            assert_eq!(
                auth.login(Some(ip), "dima", "newpassword1", None)
                    .unwrap_err(),
                LoginError::TotpRequired
            );
        }
        let next = totp::totp_at(&secret_bytes, now + totp::STEP_SECONDS, totp::DIGITS);
        assert!(
            auth.login_at(Some(ip), "dima", "newpassword1", Some(next.as_str()), now)
                .is_ok(),
            "владелец не заблокирован собственным первым шагом формы"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Код, введённый с пробелом, подтверждает включение так же, как входит.
    #[test]
    fn confirm_accepts_a_code_with_a_space() {
        let dir = temp_dir("totp-space");
        let auth = WebAuth::load(dir.to_str().unwrap(), "", "").unwrap();
        auth.change_credentials("admin", "dima", "newpassword1", None)
            .unwrap();
        let (secret, _) = auth.init_totp("newpassword1").unwrap();
        let now = now_seconds();
        let secret_bytes = totp::base32_decode(&secret).unwrap();
        let code = totp::totp_at(&secret_bytes, now, totp::DIGITS);
        let spaced = format!("{} {}", &code[..3], &code[3..]);
        assert!(
            auth.confirm_totp(&spaced, now, None).is_ok(),
            "«123 456» — тот же код"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Перебор кода упирается в ту же паузу, что перебор пароля (ревью
    /// раунда 2, 2): 10^6 кодов перебирались бы минутами без счётчика.
    #[test]
    fn totp_failures_block_the_address() {
        let dir = temp_dir("totp-throttle");
        let auth = WebAuth::load(dir.to_str().unwrap(), "", "").unwrap();
        let ip = Some(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST));
        for _ in 0..MAX_FAILED_BEFORE_BLOCK {
            assert!(auth.totp_blocked_for(ip).is_none(), "до порога паузы нет");
            auth.totp_failed(ip);
        }
        let pause = auth
            .totp_blocked_for(ip)
            .expect("после порога адрес обязан ждать");
        assert!(pause > 0, "пауза не может быть нулевой");
        std::fs::remove_dir_all(&dir).ok();
    }
}
