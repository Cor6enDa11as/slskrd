use std::sync::Arc;

use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
    Json, Router,
};
use serde_json::json;

use crate::engine::Engine;
use slskrd::state::{CancelRequest, DownloadRequest, SearchRequest, SlskdDownload};

#[derive(Clone)]
struct ApiState {
    engine: Arc<Engine>,
    token: Option<String>,
}

pub fn router(engine: Arc<Engine>, config_token: Option<String>) -> Router {
    // Токен — из конфига, если задан; иначе из переменной окружения.
    // ⛔ Раньше читалась ТОЛЬКО переменная: `api_token` в slskrd.toml молча
    // игнорировался, и «токен в конфиге» не защищал ничего.
    let token = config_token
        .or_else(|| std::env::var("SLSKRD_API_TOKEN").ok())
        .map(|t| t.trim().to_owned())
        .filter(|t| !t.is_empty());
    let state = ApiState { engine, token };

    Router::new()
        .route("/", get(crate::web::index))
        .route("/api/status", get(status))
        .route("/api/stats", get(stats))
        .route("/api/config", get(config))
        .route("/api/downloads", get(list_downloads).post(add_download))
        .route("/api/downloads/cancel", post(cancel_download_body))
        .route("/api/downloads/:id", get(get_download))
        .route("/api/downloads/:id", delete(cancel_download))
        .route("/api/searches", post(search))
        .with_state(state)
}

fn authorized(state: &ApiState, headers: &HeaderMap) -> bool {
    let Some(expected) = state.token.as_deref() else {
        return true;
    };
    let given = headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .or_else(|| headers.get("x-api-key").and_then(|value| value.to_str().ok()));
    matches!(given, Some(value) if value == expected)
}

fn unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({"error": "требуется токен API"})),
    )
        .into_response()
}

async fn status(State(state): State<ApiState>, headers: HeaderMap) -> Response {
    if !authorized(&state, &headers) {
        return unauthorized();
    }
    Json(json!({
        "service": "slskrd",
        "version": env!("CARGO_PKG_VERSION"),
        "active_downloads": state.engine.state.active_count(),
        "total_downloads": state.engine.state.downloads().len(),
        "last_error": state.engine.state.last_error(),
    }))
    .into_response()
}

async fn config(State(state): State<ApiState>, headers: HeaderMap) -> Response {
    if !authorized(&state, &headers) {
        return unauthorized();
    }
    Json(state.engine.public_config()).into_response()
}

async fn list_downloads(State(state): State<ApiState>, headers: HeaderMap) -> Response {
    if !authorized(&state, &headers) {
        return unauthorized();
    }
    let records = state.engine.state.downloads();
    let downloads: Vec<SlskdDownload<'_>> =
        records.iter().map(SlskdDownload::of).collect();
    Json(json!({ "downloads": downloads })).into_response()
}

async fn get_download(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if !authorized(&state, &headers) {
        return unauthorized();
    }
    match state.engine.state.download(&id) {
        Some(record) => Json(SlskdDownload::of(&record)).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "загрузка не найдена"})),
        )
            .into_response(),
    }
}

async fn cancel_download(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if !authorized(&state, &headers) {
        return unauthorized();
    }
    match state.engine.cancel(&id) {
        Ok(()) => Json(json!({ "cancelled": id })).into_response(),
        Err(error) => (StatusCode::NOT_FOUND, Json(json!({ "error": error }))).into_response(),
    }
}

async fn cancel_download_body(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Json(request): Json<CancelRequest>,
) -> Response {
    if !authorized(&state, &headers) {
        return unauthorized();
    }
    match state.engine.cancel(&request.id) {
        Ok(()) => Json(json!({ "cancelled": request.id })).into_response(),
        Err(error) => (StatusCode::NOT_FOUND, Json(json!({ "error": error }))).into_response(),
    }
}

async fn add_download(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Json(request): Json<DownloadRequest>,
) -> Response {
    if !authorized(&state, &headers) {
        return unauthorized();
    }
    let user = request.user.clone().unwrap_or_default();
    if request.remote_path.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "нужен remotePath"})),
        )
            .into_response();
    }

    // Автоподбор: когда пир не задан явно, ищем файл в сети и берём лучшего
    // кандидата со свободным слотом — это то, что спасает от мёртвых пиров.
    // Автоподбор синхронный НАМЕРЕННО: внутри он держит поток до минуты,
    // и делать это в tokio-воркере нельзя — ватчер загрузки на таком
    // воркере после «running» не получает событий соединения (0 байт).
    // spawn_blocking выносит ожидание в свой поток.
    let result = if user.trim().is_empty() {
        let engine = state.engine.clone();
        let query = request.remote_path.clone();
        let lossless = request.want_lossless;
        tokio::task::spawn_blocking(move || engine.download_best(query, lossless))
            .await
            .unwrap_or_else(|e| Err(format!("автоподбор упал: {e}")))
    } else {
        state
            .engine
            .download(user, request.remote_path, request.size)
            .await
    };

    match result {
        Ok(id) => (StatusCode::ACCEPTED, Json(json!({ "downloadId": id }))).into_response(),
        Err(error) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": error })),
        )
            .into_response(),
    }
}

async fn search(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Json(request): Json<SearchRequest>,
) -> Response {
    if !authorized(&state, &headers) {
        return unauthorized();
    }
    if request.query.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "нужен query"})),
        )
            .into_response();
    }
    match state.engine.search(request.query).await {
        Ok(hits) => Json(json!({ "results": hits })).into_response(),
        Err(error) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": error })),
        )
            .into_response(),
    }
}

/// Служебные числа: потоки, аптайм, память, очередь.
///
/// Зачем: всё это раньше читалось только снаружи (`/proc/<pid>/task`,
/// `systemctl show`, `memory.stat`). Теперь видно одним `curl`.
async fn stats(
    State(state): State<ApiState>,
    headers: HeaderMap,
) -> Response {
    if !authorized(&state, &headers) {
        return unauthorized();
    }
    let snapshot = state.engine.stats();
    Json(json!(snapshot)).into_response()
}
