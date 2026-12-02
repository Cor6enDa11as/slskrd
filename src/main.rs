//! `slskrd` — небольшой демон Soulseek с HTTP API.
//!
//! Транспорт целиком отдан крейту `soulseek-rs-lib` (MIT, © Michel de Graaf);
//! этот проект — надстройка: конфиг, состояние, очередь и HTTP API.

mod api;
mod web;

use slskrd::config::{self, Config};
use slskrd::engine;

use std::sync::Arc;

use tracing::{error, info};

use crate::engine::Engine;

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let config_path = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "/etc/slskrd/slskrd.toml".to_owned());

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

    let engine = match Engine::start(config.clone()).await {
        Ok(engine) => Arc::new(engine),
        Err(error) => {
            error!("движок не стартовал: {error}");
            std::process::exit(3);
        }
    };

    let api_token = (!config.api_token.trim().is_empty()).then(|| config.api_token.clone());
    let app = api::router(engine.clone(), api_token);
    let bind = config.http_bind.clone();
    let listener = match tokio::net::TcpListener::bind(&bind).await {
        Ok(listener) => listener,
        Err(error) => {
            error!("не удалось занять {bind}: {error}");
            std::process::exit(4);
        }
    };
    info!("HTTP API на http://{bind}");

    let shutdown = async {
        let _ = tokio::signal::ctrl_c().await;
        info!("получен сигнал остановки");
    };

    if let Err(error) = axum::serve(listener, app)
        .with_graceful_shutdown(shutdown)
        .await
    {
        error!("HTTP-сервер завершился с ошибкой: {error}");
    }

    engine.shutdown().await;
    info!("slskrd остановлен");
}
