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
use slskrd::state::{CancelRequest, DownloadRequest, FetchRequest, SearchRequest, SlskdDownload};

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
        .route("/api/downloads/:id/retry", post(retry_download))
        .route("/api/searches", post(search))
        .route("/api/fetch", post(fetch))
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
    // ⛔ Полный выхлоп — мегабайты JSON (8 000 файлов на «korn»). Обрезаем и
    // сортируем на сервере: агенту нужны лучшие кандидаты, а не простыня.
    let limit = request.limit.unwrap_or(DEFAULT_SEARCH_LIMIT).clamp(1, MAX_SEARCH_LIMIT);
    let dedupe = request.dedupe;
    let lossless_only = request.lossless_only;
    let free_slot_only = request.free_slot_only;
    match state.engine.search(request.query).await {
        Ok(all) => {
            let total_found = all.len();
            let mut hits: Vec<_> = all
                .into_iter()
                .filter(|hit| !free_slot_only || hit.free_slot)
                .filter(|hit| !lossless_only || is_lossless(&hit.path))
                .collect();
            hits.sort_by(|a, b| {
                b.free_slot
                    .cmp(&a.free_slot)
                    .then(b.speed.unwrap_or(0).cmp(&a.speed.unwrap_or(0)))
            });
            let matched = hits.len();
            if dedupe {
                let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
                hits.retain(|hit| seen.insert(track_key(&hit.path)));
                // ⚠️ dedupe может отрезать всё: ключ берётся из ИМЕНИ файла.
            }
            hits.truncate(limit);
            Json(json!({
                "results": hits,
                "returned": hits.len(),
                "matched_after_filters": matched,
                "total_found": total_found,
            }))
            .into_response()
        }
        Err(error) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": error, "code": "search_failed", "retryable": true })),
        )
            .into_response(),
    }
}

/// Сколько результатов отдавать, если клиент не указал limit.
const DEFAULT_SEARCH_LIMIT: usize = 50;
/// Предел защиты от необдуманного `limit: 100000`.
///
/// Раньше было 1000 — и скрипты на хосте (рекомендации) получали обрезанный
/// список, из которого после фильтра по формату могло не остаться ничего.
/// 5000 отдаёт практически всё, что нужно пакетным клиентам, а полный выхлоп
/// (десятки тысяч строк) всё равно не нужен никому.
const MAX_SEARCH_LIMIT: usize = 5000;

fn is_lossless(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    [".flac", ".ape", ".wv", ".aiff", ".aif"]
        .iter()
        .any(|ext| lower.ends_with(ext))
}

/// Ключ «того же трека»: имя без расширения, без ведущего номера и без
/// префикса «Артист - Альбом - », нормализованное.
///
/// ⛔ Сравнивать полные пути нельзя: один трек у разных пиров лежит под разными
/// папками (`peer1\\01 - Blind.flac` и `shared\\Korn - Korn - 01 - Blind.flac`).
/// Агент просит ТРЕК, а не файл.
pub fn track_key(path: &str) -> String {
    let name = path
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(path)
        .to_ascii_lowercase();
    let stem = name.rsplit_once('.').map(|(stem, _)| stem).unwrap_or(&name);
    // «01 - Blind», «01. Blind», «01_BLIND» -> «blind»
    let mut text = stem.trim().trim_start_matches(|c: char| c.is_ascii_digit());
    while let Some(rest) = text.strip_prefix(|c: char| " -._".contains(c)) {
        text = rest;
    }
    // «Korn - Korn - 01 - Blind» -> «blind»: срезаем всё до последнего « - ».
    if let Some((_, tail)) = text.rsplit_once(" - ") {
        text = tail;
    }
    let text = text.trim_start_matches(|c: char| c.is_ascii_digit());
    let mut text = text.trim_start_matches(|c: char| " -._".contains(c));
    while let Some(rest) = text.strip_prefix(|c: char| " -._".contains(c)) {
        text = rest;
    }
    text.trim().to_owned()
}

/// «Найди и скачай одной командой» — основной вход для агентов.
///
/// Ждёт завершения до `wait_seconds`. Если не успело — возвращает id и
/// `next`/`poll_after_seconds`, чтобы клиент сам решил, когда спросить.
async fn fetch(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Json(request): Json<FetchRequest>,
) -> Response {
    if !authorized(&state, &headers) {
        return unauthorized();
    }
    if request.query.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "нужен query", "code": "bad_request"})),
        )
            .into_response();
    }

    // Автоподбор держит поток до минуты: только spawn_blocking.
    let engine = state.engine.clone();
    let query = request.query.clone();
    let lossless = request.lossless;
    let search_started = std::time::Instant::now();
    let started = tokio::task::spawn_blocking(move || engine.download_best(query, lossless));
    let id = match started.await {
        Ok(Ok(id)) => id,
        Ok(Err(error)) => {
            return (
                StatusCode::CONFLICT,
                Json(json!({
                    "error": error,
                    "code": "fetch_failed",
                    "retryable": false,
                })),
            )
                .into_response();
        }
        Err(error) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": format!("{error}"), "code": "internal"})),
            )
                .into_response();
        }
    };

    // ⛔ Таймер скачивания начинается ПОСЛЕ подбора: поиск по сети — это 15 с,
    // и они раньше съедали из `wait_seconds` львиную долю бюджета.
    let picked_in = search_started.elapsed();
    let deadline =
        tokio::time::Instant::now() + std::time::Duration::from_secs(request.wait_seconds);
    loop {
        if let Some(record) = state.engine.state.download(&id) {
            match record.status.as_str() {
                "succeeded" => {
                    return Json(json!({
                        "state": "done",
                        "id": id,
                        "path": record.local_path,
                        "size": record.size,
                        "query": request.query,
                        "picked_in_seconds": picked_in.as_secs(),
                    }))
                    .into_response();
                }
                "failed" => {
                    return (
                        StatusCode::CONFLICT,
                        Json(json!({
                            "state": "failed",
                            "id": id,
                            "error": record.error,
                            "code": "transfer_failed",
                            "retryable": true,
                        })),
                    )
                        .into_response();
                }
                _ => {}
            }
        }
        if tokio::time::Instant::now() >= deadline {
            // ⛔ "pending" читалось как «поиск ещё идёт», хотя подбор уже
            // вернул id и передача могла начаться. Отдаём настоящий статус.
            let status = state
                .engine
                .state
                .download(&id)
                .map(|record| record.status)
                .unwrap_or_else(|| "queued".to_owned());
            return Json(json!({
                "state": "downloading",
                "status": status,
                "id": id,
                "next": format!("/api/downloads/{id}"),
                "poll_after_seconds": 3,
                "query": request.query,
                "picked_in_seconds": picked_in.as_secs(),
                "waited_seconds": request.wait_seconds,
            }))
            .into_response();
        }
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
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

/// Повторить проваленную загрузку с другим пиром.
///
/// ⛔ В Soulseek провал пира — обычное дело. Без этой ручки запись оставалась
/// `failed` навсегда и клиенту приходилось искать трек заново.
async fn retry_download(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if !authorized(&state, &headers) {
        return unauthorized();
    }
    match state.engine.retry(id.clone()).await {
        Ok(new_id) => Json(json!({"retried": id, "downloadId": new_id})).into_response(),
        Err(error) => (
            StatusCode::CONFLICT,
            Json(json!({"error": error, "code": "retry_failed"})),
        )
            .into_response(),
    }
}
