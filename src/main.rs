//! `slskrd` — небольшой демон Soulseek с HTTP API.
//!
//! Транспорт целиком отдан крейту `soulseek-rs-lib` (MIT, © Michel de Graaf);
//! этот проект — надстройка: конфиг, состояние, очередь и HTTP API.

#![allow(
    clippy::type_complexity,
    clippy::too_many_arguments,
    clippy::ptr_arg,
    clippy::explicit_counter_loop
)]

#[cfg(not(unix))]
compile_error!(
    "slskrd supports Unix platforms only (Linux, macOS, BSD): transfer admission uses openat/flock"
);

mod api;
#[allow(dead_code)]
mod audio;
#[allow(dead_code)]
mod totp;
mod track;
mod web;
mod webauth;

use slskrd::config::{is_loopback_bind, Config};
use slskrd::engine;

use std::sync::Arc;

use serde_json::{Map, Value};
use std::time::{SystemTime, UNIX_EPOCH};
use tracing::field::{Field, Visit};
use tracing::subscriber::Subscriber;
use tracing::Event;
use tracing::{error, info, warn};
use tracing_subscriber::fmt::format::{self, FormatEvent, FormatFields};
use tracing_subscriber::fmt::FmtContext;
use tracing_subscriber::registry::LookupSpan;

use crate::engine::Engine;

struct JsonVisitor<'a> {
    map: &'a mut Map<String, Value>,
}

impl Visit for JsonVisitor<'_> {
    fn record_str(&mut self, field: &Field, value: &str) {
        self.map
            .insert(field.name().to_owned(), Value::String(value.to_owned()));
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.map.insert(field.name().to_owned(), Value::from(value));
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.map.insert(field.name().to_owned(), Value::from(value));
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.map.insert(field.name().to_owned(), Value::from(value));
    }

    fn record_f64(&mut self, field: &Field, value: f64) {
        let value = serde_json::Number::from_f64(value)
            .map(Value::Number)
            .unwrap_or(Value::Null);
        self.map.insert(field.name().to_owned(), value);
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.map
            .insert(field.name().to_owned(), Value::String(format!("{value:?}")));
    }
}

struct JsonFormat;

impl<S, N> FormatEvent<S, N> for JsonFormat
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        _ctx: &FmtContext<'_, S, N>,
        mut writer: format::Writer<'_>,
        event: &Event<'_>,
    ) -> std::fmt::Result {
        let mut map = Map::new();
        let ts_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_millis() as u64)
            .unwrap_or(0);
        map.insert("ts_ms".to_owned(), Value::from(ts_ms));
        map.insert(
            "level".to_owned(),
            Value::from(event.metadata().level().as_str()),
        );
        map.insert("target".to_owned(), Value::from(event.metadata().target()));
        event.record(&mut JsonVisitor { map: &mut map });
        let line = serde_json::to_string(&Value::Object(map)).map_err(|_| std::fmt::Error)?;
        writeln!(writer, "{line}")
    }
}

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let json_logs = std::env::var("SLSKRD_LOG_FORMAT")
        .map(|value| matches!(value.trim().to_ascii_lowercase().as_str(), "json" | "jsonl"))
        .unwrap_or(false);
    if json_logs {
        tracing_subscriber::fmt()
            .event_format(JsonFormat)
            .with_env_filter(filter)
            .init();
    } else {
        tracing_subscriber::fmt().with_env_filter(filter).init();
    }

    // Подкоманда восстановления доступа: `slskrd reset-password [config]`.
    // Работает без сети и без запуска демона, требует только чтения state_dir.
    let args: Vec<String> = std::env::args().collect();
    let reset_password = args.get(1).map(String::as_str) == Some("reset-password");
    let config_path = if reset_password {
        args.get(2)
            .cloned()
            .unwrap_or_else(|| "/etc/slskrd/slskrd.toml".to_owned())
    } else {
        args.get(1)
            .cloned()
            .unwrap_or_else(|| "/etc/slskrd/slskrd.toml".to_owned())
    };

    // Раньше загрузки полного конфига: подкоманде нужен только state_dir, а
    // Soulseek-креды могут жить в env systemd, которого у root-шелла нет.
    if reset_password {
        let state_dir = match Config::state_dir_from_config(&config_path) {
            Ok(dir) => dir,
            Err(error) => {
                eprintln!("не удалось прочитать {config_path}: {error}");
                std::process::exit(2);
            }
        };
        match webauth::reset_password_to_temp(&state_dir, "admin") {
            Ok(password) => {
                println!("Новый пароль веб-морды: {password}");
                println!(
                    "Логин: admin. Пароль действует сразу (файл перечитывается на каждом входе) — смените его в «Настройках»."
                );
                println!(
                    "Второй фактор (TOTP) снят: это единственный путь восстановления, если телефон потерян."
                );
                std::process::exit(0);
            }
            Err(error) => {
                eprintln!("не удалось сбросить пароль: {error}");
                std::process::exit(6);
            }
        }
    }

    let config = match Config::load(&config_path) {
        Ok(config) => config,
        Err(error) => {
            error!("не удалось прочитать конфиг {config_path}: {error}");
            std::process::exit(2);
        }
    };

    info!(
        "slskrd {} — сервер {}, порт прослушивания {}",
        env!("CARGO_PKG_VERSION"),
        config.server_address,
        config.listen_port
    );

    // API-ключ: файл `<state_dir>/api_token` (его пишет перегенерация из
    // «Настроек») важнее конфига/окружения — иначе ротация не переживёт рестарт.
    let token_file = std::path::Path::new(&config.state_dir).join("api_token");
    // ⛔ `.ok()` глотал ЛЮБУЮ ошибку: после ротации нечитаемый файл (права,
    // обрезанная запись) молча возвращал старый токен из конфига или окружения.
    // Откатываемся только на «файла нет», остальное — отказ старта.
    let file_token = match std::fs::read_to_string(&token_file) {
        Ok(text) => {
            let text = text.trim().to_owned();
            (!text.is_empty()).then_some(text)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            error!("файл токена {} не читается: {error}", token_file.display());
            std::process::exit(6);
        }
    };
    let api_token = file_token
        .or_else(|| (!config.api_token.trim().is_empty()).then(|| config.api_token.clone()));
    // Админ веб-морды — отдельная сущность: свой пароль (argon2id) в
    // state_dir, аккаунт Soulseek и API-ключ остаются как были.
    // Веб-вход — как в slskd: логин/пароль из конфига (web_username/
    // web_password или SLSKRD_WEB_*); если пароль не задан — сгенерированный
    // файл в state_dir, чтобы страница не осталась открытой.
    let web_username = if config.web_username.trim().is_empty() {
        config.username.as_str()
    } else {
        config.web_username.as_str()
    };
    let web_auth =
        match webauth::WebAuth::load(&config.state_dir, web_username, &config.web_password) {
            Ok(auth) => Arc::new(auth),
            Err(error) => {
                // Повреждённый файл кред — отказ старта, а не тихий вход admin/admin.
                eprintln!("веб-креды не загружены: {error}");
                std::process::exit(2);
            }
        };
    info!(event = "web_auth.ready", user = %web_auth.username(), "вход в веб-морду включён");
    if web_auth.is_default_password() {
        let exposed = !is_loopback_bind(&config.http_bind)
            || (!config.https_bind.trim().is_empty() && !is_loopback_bind(&config.https_bind));
        if exposed {
            // ⛔ Предупреждения мало: на внешнем бинде пара admin/admin — это
            // вход в веб-морду (и смену настроек) для любого в сети, в обход
            // API-токена. Отказываем в старте, пока пароль не задан.
            error!(
                event = "web_auth.default_password_exposed",
                "http_bind/https_bind смотрят наружу, а вход — стандартная пара admin/admin: \
                 задайте web_password (или SLSKRD_WEB_PASSWORD) либо верните бинд на loopback"
            );
            std::process::exit(2);
        }
        // Не молчим: admin/admin — только для первого входа, меняется в «Настройках».
        warn!(
            event = "web_auth.default_password",
            "вход в веб-морду — стандартная пара admin/admin; смените логин и пароль в «Настройках»"
        );
    }
    // ⛔ Порты занимаем ДО старта движка. Раньше движок поднимался первым: второй
    // экземпляр успевал залогиниться в Soulseek (выбивая сессию первого) и
    // прочитать/записать общий state.json, и только потом падал на занятом порту.
    let bind = config.http_bind.clone();
    let listener = match tokio::net::TcpListener::bind(&bind).await {
        Ok(listener) => listener,
        Err(error) => {
            error!("не удалось занять {bind}: {error}");
            std::process::exit(4);
        }
    };
    let engine = match Engine::start(config.clone()).await {
        Ok(engine) => Arc::new(engine),
        Err(error) => {
            error!("движок не стартовал: {error}");
            std::process::exit(3);
        }
    };
    info!("HTTP API на http://{bind}");
    let settings = Arc::new(api::SettingsInfo {
        soulseek_username: config.username.clone(),
        download_dir: config.download_dir.clone(),
        state_dir: config.state_dir.clone(),
        listen_port: config.listen_port,
        http_bind: config.http_bind.clone(),
        share_dirs: config.share_dirs.len(),
        api_key_set: api_token.is_some(),
    });
    let app = api::router(
        engine.clone(),
        api_token,
        config.api_keys.clone(),
        web_auth,
        settings,
    );

    // Необязательный HTTPS-листенер. Нужен там, где TLS не терминирует
    // Tailscale или обратный прокси; сертификат и ключ — PEM из конфига.
    let https_bind = config.https_bind.trim().to_owned();
    if !https_bind.is_empty() {
        // Провайдер TLS — ring (см. Cargo.toml): rustls требует явной
        // установки, когда фича aws-lc-rs не включена. Функция помечена
        // deprecated из-за отсутствия пост-квантовых алгоритмов у ring — это
        // осознанный компромисс: aws-lc-rs не собирается под aarch64-musl без
        // cmake/nasm, а TLS здесь транспортный, не PQ-критичный.
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
        let addr: std::net::SocketAddr = match https_bind.parse() {
            Ok(addr) => addr,
            Err(error) => {
                error!("https_bind={https_bind}: {error}");
                std::process::exit(7);
            }
        };
        let tls = match axum_server::tls_rustls::RustlsConfig::from_pem_file(
            &config.https_cert,
            &config.https_key,
        )
        .await
        {
            Ok(tls) => tls,
            Err(error) => {
                error!(
                    "не удалось загрузить TLS-сертификат {} / {}: {error}",
                    config.https_cert, config.https_key
                );
                std::process::exit(7);
            }
        };
        // Метка транспорта: по ней вход ставит cookie `Secure`. Голый HTTP её
        // не получает — иначе браузер перестал бы сохранять cookie на http://.
        let tls_app = app.clone().layer(axum::Extension(api::SecureTransport));
        // Порт может быть занят: без этой проверки ошибка bind'а уходила бы в
        // залогированный фон, а демон продолжал бы жить на голом HTTP, хотя
        // оператору уже сказали «HTTPS поднят».
        // ⛔ Раньше здесь был «пробный» bind, который сразу ронял сокет, а
        // реальный бинд делал axum_server позже: в окне между ними порт мог
        // занять кто угодно, а `info!` печатался до фактического listen.
        // Биндим один раз и отдаём готовый сокет серверу.
        let listener = match std::net::TcpListener::bind(addr) {
            Ok(listener) => listener,
            Err(error) => {
                error!("не удалось занять https_bind={https_bind}: {error}");
                std::process::exit(7);
            }
        };
        if let Err(error) = listener.set_nonblocking(true) {
            error!("https_bind={https_bind}: не удалось перевести сокет в неблокирующий режим: {error}");
            std::process::exit(7);
        }
        info!("HTTPS API на https://{https_bind}");
        tokio::spawn(async move {
            if let Err(error) = axum_server::from_tcp_rustls(listener, tls)
                .serve(tls_app.into_make_service_with_connect_info::<std::net::SocketAddr>())
                .await
            {
                // Молча жить дальше на голом HTTP нельзя: оператору уже
                // сказали, что HTTPS поднят.
                error!("HTTPS-сервер завершился с ошибкой: {error}");
                std::process::exit(7);
            }
        });
    }

    let engine_for_shutdown = engine.clone();
    let shutdown = async move {
        // ⛔ Ждали только Ctrl+C (SIGINT): `systemctl stop` и `docker stop` шлют
        // SIGTERM, и процесс завершался по умолчанию — без request_shutdown и
        // без подтверждённой остановки воркеров.
        #[cfg(unix)]
        {
            use tokio::signal::unix::{signal, SignalKind};
            let mut terminate = match signal(SignalKind::terminate()) {
                Ok(stream) => stream,
                Err(error) => {
                    error!("SIGTERM не перехвачен: {error}");
                    let _ = tokio::signal::ctrl_c().await;
                    return;
                }
            };
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = terminate.recv() => {}
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
        }
        info!("получен сигнал остановки");
        engine_for_shutdown.request_shutdown();
        // Do not wait for HTTP draining before monitoring worker exit: an
        // accepted request itself may be waiting on a wedged vendor call.
        if let Err(error) = engine_for_shutdown.shutdown().await {
            error!("остановка движка не подтверждена: {error}");
            std::process::exit(5);
        }
    };

    let serve_failed = match axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown)
    .await
    {
        Ok(()) => false,
        Err(error) => {
            error!("HTTP-сервер завершился с ошибкой: {error}");
            true
        }
    };

    // Движок уже остановлен в shutdown-фьюче, если остановка пришла сигналом.
    // Повторный вызов нужен на пути «сервер умер сам»; `shutdown` идемпотентен.
    if let Err(error) = engine.shutdown().await {
        error!("остановка движка не подтверждена: {error}");
        std::process::exit(5);
    }
    if serve_failed {
        // ⛔ Раньше Err от serve только логировался, и процесс выходил с кодом 0:
        // systemd с Restart=on-failure не перезапускал упавший сервис.
        std::process::exit(4);
    }
    info!("slskrd остановлен");
}
