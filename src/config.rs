use serde::{Deserialize, Serialize};
use std::path::Path;

/// Машинный API-ключ: имя — только метка в конфиге.
///
/// Роль `read_only` разрешает чтение и заказ загрузок (поиск, `/api/fetch`,
/// батч `/api/v0`), но не удаление, не управление очередью и не смену
/// кредов/ключей. `administrator` — полный доступ, как у основного токена.
#[derive(Debug, Clone, Deserialize, Default)]
pub struct ApiKeyConfig {
    #[serde(default)]
    pub key: String,
    /// `administrator` или `read_only` (по умолчанию — `read_only`: безопаснее).
    #[serde(default)]
    pub role: String,
    /// Список CIDR через запятую; пусто — любой адрес.
    #[serde(default)]
    pub cidr: String,
}

impl ApiKeyConfig {
    pub fn role_or_default(&self) -> &str {
        let role = self.role.trim();
        if role.is_empty() {
            "read_only"
        } else {
            role
        }
    }
}

/// Конфигурация slskrd. Значения подобраны так, чтобы сервис оставался
/// лёгким: два потока исполнения, небольшие лимиты, никаких фоновых
/// пересканирований.
#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    #[serde(default = "default_http_bind")]
    pub http_bind: String,
    #[serde(default = "default_server_address")]
    pub server_address: String,
    #[serde(default = "default_listen_port")]
    pub listen_port: u16,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub password: String,
    #[serde(default = "default_download_dir")]
    pub download_dir: String,
    #[serde(default = "default_state_dir")]
    pub state_dir: String,
    #[serde(default)]
    pub share_dirs: Vec<String>,
    /// Токен API. Пусто — токен не нужен ТОЛЬКО на loopback-адресе:
    /// демон, выставленный наружу без токена, — открытая дверь для «скачай
    /// 100 ГБ моим каналом». На non-loopback пустой токен = отказ старта.
    #[serde(default, skip_serializing)]
    pub api_token: String,
    /// Сколько загрузок вести одновременно. Малые значения — чтобы демон не
    /// занимал память и не выедал канал.
    #[serde(default = "default_max_active")]
    pub max_active_downloads: usize,
    #[serde(default = "default_transfer_timeout")]
    pub transfer_timeout_seconds: u64,
    /// Separate bounded wait for a peer's remote queue; 0 disables this budget.
    #[serde(default = "default_remote_queue_timeout")]
    pub remote_queue_timeout_seconds: u64,
    #[serde(default = "default_search_timeout")]
    pub search_timeout_seconds: u64,
    /// Бюджет ожидания листинга/содержимого папки от пира: подключение к
    /// чужому пир-каналу плюс передача листинга могут занять заметно дольше
    /// поиска; офлайн-пир ответит тишиной и упрётся в этот потолок.
    #[serde(default = "default_browse_timeout")]
    pub browse_timeout_seconds: u64,
    /// Корень стейджинга slskd-совместимого API (`/api/v0`).
    ///
    /// Slskd пишет файлы в `<downloads>/<destination>/<basename>`, и клиент
    /// (Soulbeet) ищет их именно там, на СВОЁМ смонтированном DOWNLOAD_PATH.
    /// Поэтому v0-загрузки нельзя сваливать в `download_dir/<id>`: их надо
    /// перекладывать в этот корень по `destination` из батча.
    /// Пусто — используется `download_dir` (тогда клиент должен монтировать
    /// тот же каталог).
    #[serde(default)]
    pub v0_download_dir: String,
    /// HTTPS-адрес веб-морды (например `0.0.0.0:5031`). Пусто — только HTTP:
    /// TLS может терминировать Tailscale/обратный прокси. Если задан, нужны
    /// `https_cert` и `https_key` (PEM), иначе демон откажется стартовать.
    #[serde(default)]
    pub https_bind: String,
    /// PEM-сертификат (цепочка) для HTTPS.
    #[serde(default)]
    pub https_cert: String,
    /// PEM-ключ для HTTPS.
    #[serde(default)]
    pub https_key: String,
    /// Логин веб-морды. Пусто — берётся логин Soulseek (`username`), как в
    /// slskd: одни и те же поля конфига, без мастера настройки.
    #[serde(default)]
    pub web_username: String,
    /// Пароль веб-морды. Пусто — `SLSKRD_WEB_PASSWORD`; если и там пусто,
    /// демон генерирует пароль при старте и кладёт в `<state_dir>/web_password`
    /// (0600). В конфиг и логи значение из файла не попадает.
    #[serde(default, skip_serializing)]
    pub web_password: String,
    /// Дополнительные машинные ключи: `[api_keys.soulbeet] key=... role=read_only`.
    /// Основной `api_token` остаётся администраторским.
    #[serde(default)]
    pub api_keys: std::collections::HashMap<String, ApiKeyConfig>,
    /// URL-ы HTTP-webhook'ов (POST JSON при терминальном исходе загрузки).
    /// Поддерживается только `http://`: TLS-приёмник поднимают на своей
    /// стороне (локальный прокси/обратный прокси), демон не тянет TLS-клиент.
    #[serde(default)]
    pub webhook_urls: Vec<String>,
    /// Какие терминальные исходы отправлять: `succeeded`, `failed`,
    /// `cancelled`. Пусто — все три.
    #[serde(default)]
    pub webhook_events: Vec<String>,
    /// Сколько раз пробовать доставить одно событие на один URL, включая
    /// первую попытку. 1 — без повторов.
    #[serde(default = "default_webhook_attempts")]
    pub webhook_attempts: usize,
    /// Токен приёмника: если задан, каждый POST несёт `X-Slskrd-Token`.
    /// Пусто — приёмник не отличает наши события от чужих. Секрет можно
    /// задать `SLSKRD_WEBHOOK_TOKEN`, чтобы он не лежал в файле конфига.
    #[serde(default, skip_serializing)]
    pub webhook_token: String,
}

fn default_http_bind() -> String {
    "127.0.0.1:5030".to_owned()
}
fn default_server_address() -> String {
    "server.slsknet.org:2416".to_owned()
}
fn default_listen_port() -> u16 {
    2234
}
fn default_download_dir() -> String {
    "/var/lib/slskrd/downloads".to_owned()
}
fn default_state_dir() -> String {
    "/var/lib/slskrd".to_owned()
}
fn default_max_active() -> usize {
    3
}
fn default_transfer_timeout() -> u64 {
    300
}
fn default_remote_queue_timeout() -> u64 {
    1800
}
fn default_search_timeout() -> u64 {
    15
}
fn default_browse_timeout() -> u64 {
    90
}
fn default_webhook_attempts() -> usize {
    3
}

/// Снимок настроек webhook'ов: движок доставляет события по нему, API
/// показывает его в `GET /api/webhooks`, и оба видят одно и то же.
#[derive(Debug, Clone, Default)]
pub struct WebhookConfig {
    pub urls: Vec<String>,
    pub events: Vec<String>,
    pub attempts: usize,
    pub token: String,
}

impl WebhookConfig {
    /// Отправлять ли событие с таким терминальным исходом.
    pub fn wants(&self, status: &str) -> bool {
        self.events.is_empty() || self.events.iter().any(|event| event.trim() == status)
    }
}

impl Config {
    /// Настройки webhook'ов как один снимок (по умолчанию — ни одного URL).
    pub fn webhooks(&self) -> WebhookConfig {
        WebhookConfig {
            urls: self.webhook_urls.clone(),
            events: self.webhook_events.clone(),
            attempts: self.webhook_attempts.max(1),
            token: self.webhook_token.clone(),
        }
    }
}

impl Config {
    /// Только `state_dir` — для подкоманд вроде `reset-password`: они не ходят в
    /// сеть, поэтому не должны требовать Soulseek-креды (они могут быть в env
    /// systemd, которого у root-шелла нет).
    pub fn state_dir_from_config(path: &str) -> Result<String, String> {
        let text = std::fs::read_to_string(std::path::Path::new(path))
            .map_err(|error| format!("read {path}: {error}"))?;
        let config: Config =
            toml::from_str(&text).map_err(|error| format!("parse {path}: {error}"))?;
        Ok(config.state_dir)
    }

    pub fn load(path: &str) -> Result<Self, String> {
        Self::load_with(path, |name| std::env::var(name).ok())
    }

    /// Та же загрузка с явно переданным окружением: `getenv` возвращает значение
    /// переменной. Прод-путь — `load` поверх `std::env::var`; тесты подают
    /// окружение сами, иначе результат зависел бы от того, что экспортировано в
    /// шелле (например, `SLSKRD_API_TOKEN` из окружения разработчика закрывал бы
    /// сценарий «наружу без ключа» и тест молча зеленел бы на другой проверке).
    fn load_with(path: &str, getenv: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        let text = std::fs::read_to_string(Path::new(path))
            .map_err(|error| format!("read {path}: {error}"))?;
        let mut config: Config =
            toml::from_str(&text).map_err(|error| format!("parse {path}: {error}"))?;
        // Пароль можно задавать переменной окружения — так он не попадает в файл.
        if config.password.is_empty() {
            if let Some(password) = getenv("SLSKRD_PASSWORD") {
                config.password = password;
            }
        }
        if config.username.is_empty() {
            if let Some(username) = getenv("SLSKRD_USERNAME") {
                config.username = username;
            }
        }
        if config.username.is_empty() || config.password.is_empty() {
            return Err(
                "нужны username и password (в файле или SLSKRD_USERNAME/SLSKRD_PASSWORD)"
                    .to_owned(),
            );
        }
        // HTTPS без сертификата — ошибка конфигурации, а не «тихо без TLS».
        if !config.https_bind.trim().is_empty()
            && (config.https_cert.trim().is_empty() || config.https_key.trim().is_empty())
        {
            return Err(format!(
                "https_bind={} задан, но https_cert/https_key пусты",
                config.https_bind
            ));
        }
        // Машинные ключи: роль из известного набора, длина секрета как у slskd,
        // CIDR парсится заранее, одинаковые секреты запрещены — иначе роль
        // зависела бы от порядка обхода HashMap.
        let mut seen_keys = std::collections::HashSet::new();
        for (name, entry) in &config.api_keys {
            let role = entry.role_or_default();
            if role != "administrator" && role != "read_only" {
                return Err(format!(
                    "api_keys.{name}.role={role}: ожидается administrator или read_only"
                ));
            }
            let key = entry.key.trim();
            if key.chars().count() < 16 || key.chars().count() > 255 {
                return Err(format!("api_keys.{name}.key: длина 16..255 символов"));
            }
            if !seen_keys.insert(key.to_owned()) {
                return Err(format!(
                    "api_keys.{name}.key повторяет секрет другого ключа — роль была бы случайной"
                ));
            }
            for part in entry
                .cidr
                .split(',')
                .map(str::trim)
                .filter(|p| !p.is_empty())
            {
                part.parse::<ipnet::IpNet>()
                    .map_err(|error| format!("api_keys.{name}.cidr={part}: {error}"))?;
            }
        }
        // Webhooks: URL только http:// (TLS — на стороне приёмника), исходы из
        // известного набора, попытки в разумных пределах. Ошибка конфига — это
        // отказ старта, а не «тихо не отправляем»: иначе событие теряется молча.
        for url in &config.webhook_urls {
            if !url.starts_with("http://") {
                return Err(format!(
                    "webhook_urls: {url}: поддерживается только http://"
                ));
            }
        }
        for event in &config.webhook_events {
            let event = event.trim();
            if !matches!(event, "succeeded" | "failed" | "cancelled") {
                return Err(format!(
                    "webhook_events: {event}: ожидается succeeded, failed или cancelled"
                ));
            }
        }
        if !(1..=10).contains(&config.webhook_attempts) {
            return Err(format!(
                "webhook_attempts: {}: ожидается 1..10",
                config.webhook_attempts
            ));
        }
        // Токен приёмника — секрет: пустое поле в файле заменяется переменной
        // окружения, чтобы значение не попадало в конфиг (как у паролей).
        if config.webhook_token.trim().is_empty() {
            if let Some(token) = getenv("SLSKRD_WEBHOOK_TOKEN") {
                config.webhook_token = token;
            }
        }
        // Токен уходит в HTTP-заголовок: перевод строки или пробел внутри —
        // это либо сломанный запрос, либо инъекция заголовка.
        let token = config.webhook_token.trim();
        if !token.is_empty() && !token.chars().all(|ch| ch.is_ascii_graphic()) {
            return Err("webhook_token: только печатные ASCII-символы без пробелов".to_owned());
        }
        if config.state_dir.trim().is_empty() {
            return Err("state_dir пуст: укажите каталог состояния".to_owned());
        }
        // v0-стейджинг по умолчанию — тот же каталог загрузок: клиент может
        // монтировать его как свой DOWNLOAD_PATH.
        if config.v0_download_dir.trim().is_empty() {
            config.v0_download_dir = config.download_dir.clone();
        }
        // Токен можно задать переменной окружения — так он не попадает в
        // конфиг (важно для контейнеров: конфиг монтируется, секрет — в env).
        // Веб-креды — тоже из окружения: пароль не попадает в файл конфига.
        if config.web_username.trim().is_empty() {
            if let Some(name) = getenv("SLSKRD_WEB_USERNAME") {
                if !name.trim().is_empty() {
                    config.web_username = name;
                }
            }
        }
        if config.web_password.trim().is_empty() {
            if let Some(password) = getenv("SLSKRD_WEB_PASSWORD") {
                if !password.trim().is_empty() {
                    config.web_password = password;
                }
            }
        }
        if config.api_token.trim().is_empty() {
            if let Some(token) = getenv("SLSKRD_API_TOKEN") {
                if !token.trim().is_empty() {
                    config.api_token = token;
                }
            }
        }
        // Основной ключ и машинный не должны совпадать: тогда роль зависела бы
        // от того, кто проверяется первым.
        let primary = config.api_token.trim();
        if !primary.is_empty()
            && config
                .api_keys
                .values()
                .any(|entry| entry.key.trim() == primary)
        {
            return Err("api_token совпадает с ключом из [api_keys.*]".to_owned());
        }
        // ⛔ Без токена демон открыт всем: POST /api/downloads — это не только
        // трафик, но и запись на диск. Проверяем ЛЮБОЙ выставленный наружу
        // листенер: https_bind тоже обслуживает тот же роутер, и «http на
        // loopback, https на 0.0.0.0» иначе тихо отдавал бы API без ключа.
        let exposed = !is_loopback_bind(&config.http_bind)
            || (!config.https_bind.trim().is_empty() && !is_loopback_bind(&config.https_bind));
        if config.api_token.trim().is_empty() && config.api_keys.is_empty() && exposed {
            return Err(format!(
                "bind снаружи loopback без api_token/api_keys (http_bind={}, https_bind={}) — задайте ключ",
                config.http_bind, config.https_bind
            ));
        }
        Ok(config)
    }
}

/// Адрес привязки — только локальный? `127.0.0.1:5030`, `[::1]:5030`,
/// `localhost:5030` — да; `0.0.0.0`, конкретный IP, пустой хост — нет.
fn is_loopback_bind(bind: &str) -> bool {
    let host = match bind.rsplit_once(':') {
        Some((host, _port)) => host,
        None => bind,
    };
    let host = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase();
    matches!(host.as_str(), "127.0.0.1" | "::1" | "localhost")
}

/// Публичное представление конфига для `GET /api/config` (без секретов).
#[derive(Debug, Serialize)]
pub struct PublicConfig<'a> {
    pub server_address: &'a str,
    pub listen_port: u16,
    pub username: &'a str,
    pub download_dir: &'a str,
    pub max_active_downloads: usize,
}

impl Config {
    pub fn public(&self) -> PublicConfig<'_> {
        PublicConfig {
            server_address: &self.server_address,
            listen_port: self.listen_port,
            username: &self.username,
            download_dir: &self.download_dir,
            max_active_downloads: self.max_active_downloads,
        }
    }
}

#[cfg(test)]
mod https_config_tests {
    use super::*;

    fn write_config(name: &str, body: &str) -> String {
        let path = std::env::temp_dir().join(format!(
            "slskrd-{name}-{}-{}.toml",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::write(&path, body).unwrap();
        path.to_string_lossy().into_owned()
    }

    #[test]
    fn https_bind_without_certificate_is_refused() {
        let path = write_config(
            "tls",
            "username = \"u\"\npassword = \"p\"\nhttp_bind = \"127.0.0.1:5030\"\nhttps_bind = \"127.0.0.1:5031\"\n",
        );
        let error = Config::load(&path).unwrap_err();
        assert!(error.contains("https_cert"), "получено: {error}");
        std::fs::remove_file(path).ok();
    }

    /// Загрузка с пустым окружением: иначе результат зависит от того, что
    /// экспортировано в шелле. В частности `SLSKRD_API_TOKEN` из окружения
    /// разработчика подставлялся в конфиг без ключей, и проверка «наружу без
    /// кредов — отказ» не выполнялась вовсе (тест падал на `Ok`).
    fn load_without_env(path: &str) -> Result<Config, String> {
        Config::load_with(path, |_| None)
    }

    const EXPOSED_HTTPS: &str = "username = \"u\"\npassword = \"p\"\n\
        http_bind = \"127.0.0.1:5030\"\nhttps_bind = \"0.0.0.0:5031\"\n\
        https_cert = \"/tmp/cert.pem\"\nhttps_key = \"/tmp/key.pem\"\n";

    #[test]
    fn https_bind_outside_loopback_without_credentials_is_refused() {
        // http на loopback, https наружу и ни одного ключа: раньше проверка
        // смотрела только http_bind, и API был открыт без аутентификации.
        let path = write_config("tls-exposed", EXPOSED_HTTPS);
        let error = load_without_env(&path).unwrap_err();
        assert!(error.contains("без api_token"), "получено: {error}");
        // В отказе должен быть назван виновный листенер, иначе по журналу
        // непонятно, что именно выставлено наружу.
        assert!(error.contains("https_bind"), "получено: {error}");

        // Та же конфигурация с ключом из окружения допустима: токен закрывает
        // API не хуже, чем значение в файле. Подставляем его явно — настоящий
        // env не читаем, поэтому тест детерминирован.
        let config = Config::load_with(&path, |name| {
            (name == "SLSKRD_API_TOKEN").then(|| "0123456789abcdef0123".to_owned())
        })
        .expect("токен из окружения закрывает выставленный наружу API");
        assert_eq!(config.api_token, "0123456789abcdef0123");
        std::fs::remove_file(path).ok();

        // То же для http-листенера: отказ не должен зависеть от TLS.
        let http_exposed = write_config(
            "http-exposed",
            "username = \"u\"\npassword = \"p\"\nhttp_bind = \"0.0.0.0:5030\"\n",
        );
        let error = load_without_env(&http_exposed).unwrap_err();
        assert!(error.contains("без api_token"), "получено: {error}");
        std::fs::remove_file(http_exposed).ok();

        // С ключом в файле та же HTTPS-конфигурация допустима (штатный режим).
        let path = write_config(
            "tls-with-key",
            &format!("{EXPOSED_HTTPS}api_token = \"0123456789abcdef0123\"\n"),
        );
        assert!(
            load_without_env(&path).is_ok(),
            "https наружу с ключом законен"
        );
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn duplicate_api_keys_are_refused() {
        let path = write_config(
            "dupe",
            "username = \"u\"\npassword = \"p\"\napi_token = \"0123456789abcdef0123\"\n[api_keys.a]\nkey = \"0123456789abcdef0123\"\nrole = \"administrator\"\n",
        );
        let error = Config::load(&path).unwrap_err();
        assert!(error.contains("совпадает"), "получено: {error}");
        std::fs::remove_file(path).ok();

        let path = write_config(
            "dupe2",
            "username = \"u\"\npassword = \"p\"\n[api_keys.a]\nkey = \"aaaaaaaaaaaaaaaa\"\nrole = \"administrator\"\n[api_keys.b]\nkey = \"aaaaaaaaaaaaaaaa\"\nrole = \"read_only\"\n",
        );
        let error = Config::load(&path).unwrap_err();
        assert!(error.contains("повторяет"), "получено: {error}");
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn api_key_roles_and_cidr_are_validated() {
        let bad_role = write_config(
            "role",
            "username = \"u\"\npassword = \"p\"\n[api_keys.x]\nkey = \"0123456789abcdef\"\nrole = \"superuser\"\n",
        );
        let error = Config::load(&bad_role).unwrap_err();
        assert!(error.contains("role"), "получено: {error}");
        std::fs::remove_file(bad_role).ok();

        let short = write_config(
            "short",
            "username = \"u\"\npassword = \"p\"\n[api_keys.x]\nkey = \"short\"\n",
        );
        let error = Config::load(&short).unwrap_err();
        assert!(error.contains("длина 16..255"), "получено: {error}");
        std::fs::remove_file(short).ok();

        let bad_cidr = write_config(
            "cidr",
            "username = \"u\"\npassword = \"p\"\n[api_keys.x]\nkey = \"0123456789abcdef\"\ncidr = \"10.0.0.0/33\"\n",
        );
        let error = Config::load(&bad_cidr).unwrap_err();
        assert!(error.contains("cidr"), "получено: {error}");
        std::fs::remove_file(bad_cidr).ok();

        // Без api_token, но с машинным ключом: наружу пускать можно.
        let ok = write_config(
            "ok",
            "username = \"u\"\npassword = \"p\"\nhttp_bind = \"0.0.0.0:5030\"\n[api_keys.soulbeet]\nkey = \"0123456789abcdef\"\nrole = \"read_only\"\n",
        );
        let config = Config::load(&ok).expect("ключ заменяет api_token для не-loopback");
        assert_eq!(config.api_keys["soulbeet"].role_or_default(), "read_only");
        std::fs::remove_file(ok).ok();
    }

    #[test]
    fn https_bind_with_cert_and_key_is_accepted() {
        let path = write_config(
            "tls-ok",
            "username = \"u\"\npassword = \"p\"\nhttps_bind = \"127.0.0.1:5031\"\nhttps_cert = \"/tmp/c.pem\"\nhttps_key = \"/tmp/k.pem\"\n",
        );
        let config = Config::load(&path).expect("конфиг с TLS принимается");
        assert_eq!(config.https_bind, "127.0.0.1:5031");
        std::fs::remove_file(path).ok();
    }
}

#[cfg(test)]
mod webhook_config_tests {
    use super::*;

    fn write_config(name: &str, body: &str) -> String {
        let path = std::env::temp_dir().join(format!(
            "slskrd-hook-{name}-{}-{}.toml",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::write(&path, body).unwrap();
        path.to_string_lossy().into_owned()
    }

    const CREDS: &str = "username = \"u\"\npassword = \"p\"\n";

    #[test]
    fn only_http_urls_are_accepted() {
        let path = write_config(
            "https-url",
            &format!("{CREDS}webhook_urls = [\"https://example.org/hook\"]\n"),
        );
        let error = Config::load(&path).unwrap_err();
        assert!(error.contains("http://"), "получено: {error}");
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn unknown_event_names_are_refused() {
        // Имя исхода — не пожелание: с опечаткой фильтр молча не отправил бы
        // ничего, и это выяснялось бы по пустому журналу приёмника.
        let path = write_config("events", &format!("{CREDS}webhook_events = [\"done\"]\n"));
        let error = Config::load(&path).unwrap_err();
        assert!(error.contains("succeeded"), "получено: {error}");
        std::fs::remove_file(path).ok();

        let path = write_config(
            "events-ok",
            &format!("{CREDS}webhook_events = [\"failed\", \"cancelled\"]\n"),
        );
        let config = Config::load(&path).expect("известные исходы принимаются");
        assert!(config.webhook_events.contains(&"failed".to_owned()));
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn token_must_be_printable_ascii() {
        // Токен уходит в заголовок: управляющий символ — инъекция заголовка.
        let path = write_config(
            "token",
            &format!("{CREDS}webhook_token = \"bad\\ttoken\"\n"),
        );
        let error = Config::load(&path).unwrap_err();
        assert!(error.contains("webhook_token"), "получено: {error}");
        std::fs::remove_file(path).ok();

        let ok = write_config(
            "token-ok",
            &format!("{CREDS}webhook_token = \"VX-91k_ok\"\n"),
        );
        let config = Config::load(&ok).expect("печатный токен принимается");
        assert_eq!(config.webhooks().token, "VX-91k_ok");
        std::fs::remove_file(ok).ok();
    }

    #[test]
    fn attempts_bound_is_enforced() {
        let zero = write_config("attempts0", &format!("{CREDS}webhook_attempts = 0\n"));
        let error = Config::load(&zero).unwrap_err();
        assert!(error.contains("1..10"), "получено: {error}");
        std::fs::remove_file(zero).ok();

        let many = write_config("attempts99", &format!("{CREDS}webhook_attempts = 99\n"));
        let error = Config::load(&many).unwrap_err();
        assert!(error.contains("1..10"), "получено: {error}");
        std::fs::remove_file(many).ok();
    }

    #[test]
    fn defaults_and_wants() {
        let path = write_config("defaults", CREDS);
        let config = Config::load(&path).expect("webhooks по умолчанию отключены");
        assert!(config.webhook_urls.is_empty());
        assert_eq!(config.webhook_attempts, 3);
        let hooks = config.webhooks();
        assert!(hooks.wants("succeeded") && hooks.wants("failed"));
        std::fs::remove_file(path).ok();

        // Фильтр: пустой список — все исходы, заданный — только свои.
        let config: Config =
            toml::from_str(&format!("{CREDS}webhook_events = [\"cancelled\"]\n")).unwrap();
        let hooks = config.webhooks();
        assert!(hooks.wants("cancelled"));
        assert!(!hooks.wants("failed"));
    }
}
