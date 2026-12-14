use std::sync::Arc;

use axum::{
    extract::{Path, Query, Request, State},
    http::{HeaderMap, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
    routing::{delete, get, post},
    Json, Router,
};
use serde_json::json;

use crate::engine::{self, Engine};
use slskrd::state::{
    CancelRequest, DownloadRequest, FetchRequest, FolderEntry, FolderOrder, SearchHit,
    SearchRequest, SlskdDownload,
};

#[derive(Clone)]
struct ApiState {
    engine: Arc<Engine>,
    token: Option<String>,
}

/// Test seam invokes the actual private handlers, never a replacement policy.
#[cfg(test)]
pub(crate) mod folder_test_seams {
    pub(crate) use super::{user_folder_contents, user_folder_order, user_folders};
    use crate::engine::Engine;
    use axum::extract::{Path, Query, State};
    use axum::http::HeaderMap;
    use axum::response::Response;
    use axum::Json;
    use std::sync::Arc;

    pub(crate) fn folder_test_state(engine: Arc<Engine>) -> State<super::ApiState> {
        State(super::ApiState {
            engine,
            token: None,
        })
    }

    /// GET /api/users/:name/folders — тот самый хендлер, сырой ответ.
    pub(crate) async fn folders_endpoint(engine: Arc<Engine>, user: String) -> Response {
        user_folders(folder_test_state(engine), HeaderMap::new(), Path(user)).await
    }

    /// GET /api/users/:name/folders/contents?folder=… — тот самый хендлер.
    pub(crate) async fn folder_contents_endpoint(
        engine: Arc<Engine>,
        user: String,
        folder: String,
    ) -> Response {
        user_folder_contents(
            folder_test_state(engine),
            HeaderMap::new(),
            Path(user),
            Query(super::FolderContentsQuery { folder }),
        )
        .await
    }

    /// POST /api/users/:name/folder-order — тот самый хендлер.
    pub(crate) async fn folder_order_endpoint(
        engine: Arc<Engine>,
        user: String,
        folder: String,
    ) -> Response {
        user_folder_order(
            folder_test_state(engine),
            HeaderMap::new(),
            Path(user),
            Json(super::FolderOrderRequest { folder }),
        )
        .await
    }
}

#[cfg(test)]
pub(crate) async fn lifecycle_test_request(
    engine: Arc<Engine>,
    fetch_request: bool,
    wait_seconds: u64,
) -> Response {
    let state = State(ApiState {
        engine,
        token: None,
    });
    if fetch_request {
        fetch(
            state,
            HeaderMap::new(),
            Json(FetchRequest {
                query: "song".into(),
                lossless: true,
                wait_seconds,
            }),
        )
        .await
    } else {
        add_download(
            state,
            HeaderMap::new(),
            Json(DownloadRequest {
                user: None,
                remote_path: "song".into(),
                size: 0,
                want_lossless: true,
            }),
        )
        .await
    }
}

#[cfg(test)]
pub(crate) async fn lifecycle_test_status(engine: Arc<Engine>) -> Response {
    status(
        State(ApiState {
            engine,
            token: None,
        }),
        HeaderMap::new(),
    )
    .await
}

#[derive(Debug, Default, serde::Deserialize)]
struct ListQuery {
    limit: Option<usize>,
}

pub fn router(engine: Arc<Engine>, config_token: Option<String>) -> Router {
    // Токен — из конфига, если задан; иначе из переменной окружения.
    // ⛔ Раньше читалась ТОЛЬКО переменная: `api_token` в slskrd.toml молча
    // игнорировался, и «токен в конфиге» не защищал ничего.
    let token = config_token
        .or_else(|| std::env::var("SLSKRD_API_TOKEN").ok())
        .map(|t| t.trim().to_owned())
        .filter(|t| !t.is_empty());
    // Токен для ворот — отдельная Arc-копия: слой захватывает clone, а сам
    // `token` уходит в state. Хендлерам оставлен `authorized` второй линией;
    // сверяют через общий credential_ok, так что правила не разъезжаются.
    let gate_token: Option<Arc<String>> = token.clone().map(Arc::new);
    let state = ApiState { engine, token };

    // ⛔ `truncate(..)` отсекает хвост — то есть при сортировке «лучшие первыми»
    // он режет ХУДШИХ. Перепутать направление = отдавать агенту худшие N,
    // поэтому в каждом обработчике отсечение стоит ПОСЛЕ сортировки и оставляет
    // голову. Правило для любого нового списка в API.
    let protected = Router::new()
        .route("/api/status", get(status))
        .route("/api/stats", get(stats))
        .route("/api/config", get(config))
        .route("/api/downloads", get(list_downloads).post(add_download))
        .route("/api/downloads/cancel", post(cancel_download_body))
        .route("/api/downloads/delete", post(delete_downloads_batch))
        .route("/api/downloads/:id", get(get_download))
        .route("/api/downloads/:id", delete(cancel_download))
        .route("/api/downloads/:id/retry", post(retry_download))
        .route("/api/searches", post(search))
        .route("/api/fetch", post(fetch))
        .route("/api/users/:name/folders", get(user_folders))
        .route(
            "/api/users/:name/folders/contents",
            get(user_folder_contents),
        )
        .route("/api/users/:name/folder-order", post(user_folder_order))
        .with_state(state)
        // Слой СТРОГО на /api: морда на "/" должна открываться без токена
        // (токен она вводит сама из localStorage после загрузки страницы).
        .layer(axum::middleware::from_fn(
            move |req: Request, next: Next| {
                let expected = gate_token.clone();
                async move { token_gate(expected, req, next).await }
            },
        ));

    Router::new()
        .route("/", get(crate::web::index))
        .merge(protected)
}

/// Проверка предъявленного секрета (Bearer или x-api-key) против ожидаемого.
/// Общая для хендлеров (`authorized`) и ворот перед экстракторами: два места
/// обязаны сверять ОДНОЙ функцией, иначе правила разъезжаются.
fn credential_ok(headers: &HeaderMap, expected: &str) -> bool {
    let given = headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .or_else(|| {
            headers
                .get("x-api-key")
                .and_then(|value| value.to_str().ok())
        });
    matches!(given, Some(value) if value == expected)
}

fn authorized(state: &ApiState, headers: &HeaderMap) -> bool {
    state
        .token
        .as_deref()
        .map_or(true, |expected| credential_ok(headers, expected))
}

/// Ворота перед ВСЕМИ /api-роутами, ДО экстракторов: запрос без токена с
/// невалидным JSON обязан получать 401, а не 422/415 от Json-экстрактора
/// (ревью v3, №10: экстракторы axum выполняются раньше тела хендлера,
/// где сидела прежняя проверка).
async fn token_gate(expected: Option<Arc<String>>, req: Request, next: Next) -> Response {
    if let Some(expected) = expected.as_deref() {
        if !credential_ok(req.headers(), expected) {
            return unauthorized();
        }
    }
    next.run(req).await
}

/// A failed durable commit may already be visible in memory/on disk. Do not
/// encourage automatic retries that hide this uncertainty; expose its id.
fn persistence_failure(error: &str) -> Option<Response> {
    if !error.starts_with("состояние не сохранено:") {
        return None;
    }
    let id = error.rsplit_once("; downloadId=").map(|(_, id)| id);
    Some(
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "error": error, "code": "persistence_failed", "retryable": false,
                "downloadId": id,
            })),
        )
            .into_response(),
    )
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
    let persistence_error = state.engine.persistence_error();
    let code = if persistence_error.is_some() {
        StatusCode::SERVICE_UNAVAILABLE
    } else {
        StatusCode::OK
    };
    (
        code,
        Json(json!({
            "service": "slskrd",
            "version": env!("CARGO_PKG_VERSION"),
            "active_downloads": state.engine.state.active_count(),
            "pending": state.engine.state.pending_len(),
            "max_active_downloads": state.engine.state.max_active(),
            "uptime_seconds": state.engine.uptime_seconds(),
            "total_downloads": state.engine.state.downloads().len(),
            "last_error": state.engine.state.last_error(),
            "degraded": persistence_error.is_some(),
            "persistence_error": persistence_error,
        })),
    )
        .into_response()
}

async fn config(State(state): State<ApiState>, headers: HeaderMap) -> Response {
    if !authorized(&state, &headers) {
        return unauthorized();
    }
    Json(state.engine.public_config()).into_response()
}

/// Сколько загрузок отдать, если клиент не указал `limit`.
const DEFAULT_DOWNLOAD_LIMIT: usize = 100;

async fn list_downloads(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Query(query): Query<ListQuery>,
) -> Response {
    if !authorized(&state, &headers) {
        return unauthorized();
    }
    let records = state.engine.state.downloads();
    // ⛔ `State::downloads()` сортирует по id — а id это UUID, то есть
    // СЛУЧАЙНЫЙ порядок. «Новейшие последними» в описании держится только на
    // явной сортировке по `created_at`. Найдено при ревью MCP-обвязки.
    let mut sorted: Vec<_> = records;
    sorted.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));
    let total = sorted.len();
    let limit = query
        .limit
        .unwrap_or(DEFAULT_DOWNLOAD_LIMIT)
        .clamp(1, 10_000);
    let truncated = sorted.len() > limit;
    let downloads: Vec<SlskdDownload<'_>> = sorted
        .iter()
        .skip(sorted.len().saturating_sub(limit))
        .map(SlskdDownload::of)
        .collect();
    // ⛔ Молчаливый срез: без `total` агент принимает страницу за всю историю
    // и ищет в ней загрузку, которой там нет. Найдено ревью Gemini.
    Json(json!({
        "downloads": downloads,
        "returned": downloads.len(),
        "total": total,
        "truncated": truncated,
    }))
    .into_response()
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

#[derive(serde::Deserialize)]
struct DeleteQuery {
    /// Удалить и каталог загрузки (`download_dir/<id>`). По умолчанию ДА:
    /// единственная кнопка в морде должна убирать и запись, и файлы.
    #[serde(default)]
    files: Option<bool>,
}

#[derive(serde::Deserialize)]
struct BatchDeleteRequest {
    #[serde(default)]
    ids: Vec<String>,
    /// Удалить ВСЕ завершённые записи (агент: «почисти историю»).
    #[serde(default)]
    all: bool,
    /// Для `all`: сузить до статуса (`succeeded`/`failed`/`cancelled`).
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    files: Option<bool>,
}

async fn cancel_download(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(query): Query<DeleteQuery>,
) -> Response {
    if !authorized(&state, &headers) {
        return unauthorized();
    }
    cancel_outcome(&state, &id, query.files).await
}

/// Пакетное удаление из морды: «выбрать всё / отметить нужные». Каждый id
/// обрабатывается независимо; исходы не смешиваются в один ok:false.
async fn delete_downloads_batch(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Json(request): Json<BatchDeleteRequest>,
) -> Response {
    if !authorized(&state, &headers) {
        return unauthorized();
    }
    if request.ids.len() > 500 {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "не больше 500 id за один запрос", "code": "bad_request"})),
        )
            .into_response();
    }
    // `all` — «удалить всё завершённое» (агент), с необязательным сужением
    // по статусу. Активные не попадают в выборку никогда: их сначала отменяют.
    let ids: Vec<String> = if request.all {
        if request.ids.iter().any(|id| !id.trim().is_empty()) {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "all и ids взаимоисключающи", "code": "bad_request"})),
            )
                .into_response();
        }
        let wanted = request.status.as_deref().unwrap_or("");
        if !matches!(wanted, "" | "succeeded" | "failed" | "cancelled") {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "status: только succeeded/failed/cancelled", "code": "bad_request"})),
            )
                .into_response();
        }
        state
            .engine
            .state
            .downloads()
            .into_iter()
            .filter(|record| {
                matches!(record.status.as_str(), "succeeded" | "failed" | "cancelled")
                    && (wanted.is_empty() || record.status == wanted)
            })
            .map(|record| record.id)
            .collect()
    } else {
        request.ids
    };
    let files = request.files.unwrap_or(true);
    let mut deleted = Vec::new();
    let mut skipped = Vec::new();
    let mut missing = Vec::new();
    let mut failed = Vec::new();
    let mut files_removed = 0usize;
    for id in &ids {
        match state.engine.delete(id, files).await {
            Ok(engine::DeleteOutcome::Deleted {
                status,
                files_removed: removed,
            }) => {
                if removed {
                    files_removed += 1;
                }
                deleted.push(json!({"id": id, "previous_status": status}));
            }
            Ok(engine::DeleteOutcome::Active { status }) => {
                skipped.push(json!({"id": id, "state": status}));
            }
            Ok(engine::DeleteOutcome::Missing) => missing.push(id.clone()),
            Err(error) => {
                if let Some(response) = persistence_failure(&error) {
                    return response;
                }
                failed.push(json!({"id": id, "error": error}));
            }
        }
    }
    Json(json!({
        "deleted": deleted,
        "files_removed": files_removed,
        "skipped_active": skipped,
        "missing": missing,
        "failed": failed,
        "remaining": state.engine.state.downloads().len(),
    }))
    .into_response()
}

/// `DELETE /api/downloads/<id>`: ОТМЕНА активной передачи. Удаление записи —
/// отдельный явный режим `?files=true|false` (иначе случайный cancel агента
/// стирал бы завершённую загрузку с диска).
/// ⛔ `Ok(())` из `Engine::cancel` означал «команда поставлена», а не
/// «передача остановлена»: на уже завершённой записи ответ был `200
/// {"cancelled": id}`, и агент считал скачанное отменённым. Найдено ревью Qwen.
async fn cancel_outcome(state: &ApiState, id: &str, delete_files: Option<bool>) -> Response {
    // Нет параметра `files` — старое поведение: только отмена.
    let Some(files) = delete_files else {
        return cancel_active(state, id).await;
    };
    match state.engine.delete(id, files).await {
        Ok(engine::DeleteOutcome::Deleted {
            status,
            files_removed,
        }) => Json(json!({
            "deleted": id,
            "outcome": "deleted",
            "previous_status": status,
            "files_removed": files_removed,
            "retryable": false,
        }))
        .into_response(),
        Ok(engine::DeleteOutcome::Missing) => (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "загрузка не найдена", "deleted": id, "code": "not_found", "retryable": false})),
        )
            .into_response(),
        Ok(engine::DeleteOutcome::Active { .. }) => cancel_active(state, id).await,
        Err(error) => {
            if let Some(response) = persistence_failure(&error) {
                return response;
            }
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": error, "deleted": id, "code": "delete_failed", "retryable": false})),
            )
                .into_response()
        }
    }
}

async fn cancel_active(state: &ApiState, id: &str) -> Response {
    match state.engine.cancel(id).await {
        Ok(()) => {
            // ⛔ Движок отвечает `Ok` и на гонку с финалом («отмена, когда
            // файл уже готов»), поэтому исход подтверждаем ПО СОСТОЯНИЮ после
            // команды, а не по её успешности. Найдено ревью Qwen.
            let status = state
                .engine
                .state
                .download(id)
                .map(|record| record.status)
                .unwrap_or_else(|| "unknown".to_owned());
            let cancelled = status == "cancelled";
            Json(json!({
                "cancelled": id,
                "outcome": if cancelled { "cancelled" } else { "already_finished" },
                "state": status,
                "retryable": false,
            }))
            .into_response()
        }
        Err(error) => {
            if let Some(response) = persistence_failure(&error) {
                return response;
            }
            let (code, retryable) = if error.contains("не найдена") {
                ("not_found", false)
            } else {
                ("not_cancellable", false)
            };
            (
                StatusCode::CONFLICT,
                Json(json!({ "error": error, "cancelled": id, "code": code, "retryable": retryable })),
            )
                .into_response()
        }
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
    cancel_outcome(&state, &request.id, None).await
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

    // Blocking network work stays in the engine thread; HTTP awaits admission
    // asynchronously so dropping the handler also drops its Caller guard.
    let result = if user.trim().is_empty() {
        let engine = state.engine.clone();
        let query = request.remote_path.clone();
        let lossless = request.want_lossless;
        engine
            .download_best_async(query, lossless, Vec::new())
            .await
    } else {
        state
            .engine
            .download(user, request.remote_path, request.size)
            .await
    };

    match result {
        Ok(id) => (StatusCode::ACCEPTED, Json(json!({ "downloadId": id }))).into_response(),
        Err(error) => {
            if let Some(response) = persistence_failure(&error) {
                return response;
            }
            // ⛔ Отказ обработчика уходил наружу без `code`/`retryable`, и все
            // такие ответы несли код по умолчанию: адаптер не мог отличить
            // «сеть занята, повтори» от «файла нет, не повторяй». Найдено
            // ревью MCP-обвязки. Вердикт определяет сам движок по тексту
            // причины — ровно потому, что типизированной причины у него нет.
            let (code, retryable) = classify_download_error(&error);
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "error": error, "code": code, "retryable": retryable })),
            )
                .into_response()
        }
    }
}

/// Пиры из последних провалов по этому же запросу — их не звать на повтор.
///
/// ⛔ Сопоставление по тексту запроса — намеренно грубое: `pick_and_start`
/// ищет по сети тем же текстом, а точной связи «запись → исходный запрос»
/// в истории нет (там лежит путь пира, а не запрос). Ошибка в сторону
/// «лишний пир в списке запрета» дешевле повтора на мёртвом пире.
fn recent_failures_for(state: &slskrd::state::State, query: &str) -> Vec<String> {
    // ⛔ Перерыв в 10 минут не нужно вычислять по `created_at`: в истории лежат
    // ВСЕ провалы за всё время работы, и «сорвался ровно сейчас» — это
    // последние 10 минут от ПОСЛЕДНЕГО провала, а не от полуночи. К тому же
    // `created_at` — время ПОСТАНОВКИ, а не провала: запись, провисевшая в
    // очереди час, «свежая» по созданию и мёртвая по опыту.
    const RECENT_RECORDS: usize = 25;
    // ⛔ Сравнивать с ПУТЁМ пира нельзя: запрос «korn blind» в пути
    // `music\\Korn\\1994 - Korn\\01 Blind.flac` подстрокой не встречается, и
    // запрет оказывался пустым (проверено на живой истории: 53 провала, 0
    // совпадений). Сравниваем с тем запросом, которым загрузку нашли.
    let needle = query.to_ascii_lowercase();
    let mut candidates: Vec<_> = state
        .downloads()
        .into_iter()
        .filter(|record| record.status == "failed")
        .filter(|record| {
            record
                .query
                .as_deref()
                .is_some_and(|q| q.to_ascii_lowercase() == needle)
        })
        .collect();
    candidates.sort_by(|a, b| a.created_at.cmp(&b.created_at));
    let mut peers: Vec<String> = candidates
        .into_iter()
        .rev()
        .take(RECENT_RECORDS)
        .map(|record| record.user)
        .collect();
    peers.sort();
    peers.dedup();
    peers
}

/// Отказ старта загрузки → `(code, retryable)` для агента.
///
/// ⛔ Демон дедуплицирует повтор того же файла и возвращает id уже идущей
/// загрузки — отказом это не бывает. Сюда попадают только реальные провалы:
/// нет кандидатов (повтор ничего не даст), движок занят или библиотека
/// отказала (повтор оправдан).
fn classify_download_error(error: &str) -> (&'static str, bool) {
    if error.contains("не найдено") || error.contains("не найден") {
        return ("no_candidates", false);
    }
    ("download_failed", true)
}

/// Сколько строк вернуть по умолчанию.
const DEFAULT_SEARCH_LIMIT: usize = 50;
/// Предел защиты от необдуманного `limit: 100000`.
///
/// Раньше было 1000 — и скрипты на хосте (рекомендации) получали обрезанный
/// список, из которого после фильтра по формату могло не остаться ничего.
/// 5000 отдаёт практически всё, что нужно пакетным клиентам, а полный выхлоп
/// (десятки тысяч строк) всё равно не нужен никому.
const MAX_SEARCH_LIMIT: usize = 5000;

/// Верхний край ключа «тот же трек» для отсева дублей.
///
/// ⛔ Ключ строится из ИМЕНИ файла и слеп к формату: `01-korn-blind-eos.mp3`
/// (6 МБ, битрейт неизвестен) и `1-01 Blind.flac` (32 МБ) дают один ключ
/// «blind». Живой замер: при `lossless_only` отсев выбрасывал живые FLAC и
/// поднимал наверх mp3-рипы. Поэтому дубль выбирается ещё и по качеству:
/// lossless выше lossy, внутри одного класса — больший файл выше
/// (при одинаковом кодеки разница — битрейт или тайминг).
fn quality_rank(hit: &SearchHit) -> (u8, u64) {
    let lossless = is_lossless(&hit.path);
    (u8::from(lossless), hit.size)
}

/// Отсортировать подряд идущую группу одного трека по качеству.
/// Держать `Vec` — вставка дешёвая: групп в ответе на порядок меньше, чем строк.
fn rank_dedupe_group(group: &mut Vec<SearchHit>) {
    group.sort_by(|a, b| {
        quality_rank(b)
            .cmp(&quality_rank(a))
            .then(b.free_slot.cmp(&a.free_slot))
            .then(b.speed.unwrap_or(0).cmp(&a.speed.unwrap_or(0)))
    });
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
    let limit = request
        .limit
        .unwrap_or(DEFAULT_SEARCH_LIMIT)
        .clamp(1, MAX_SEARCH_LIMIT);
    let dedupe = request.dedupe;
    let lossless_only = request.lossless_only;
    let free_slot_only = request.free_slot_only;
    match state.engine.search(request.query).await {
        Ok(all) => {
            let total_found = all.len();
            let hits: Vec<_> = all
                .into_iter()
                .filter(|hit| !free_slot_only || hit.free_slot)
                .filter(|hit| !lossless_only || is_lossless(&hit.path))
                .collect();
            let matched = hits.len();
            // ⛔ Отсев дублей ДО сортировки = выкинутые живые пиры. Прежний
            // порядок (dedupe → sort → truncate) оставлял у трека ПЕРВОГО
            // пришедшего по сети пира, то есть «blind» мог остаться mp3, а все
            // FLAC того же трека отсекались ключом. Отсортированный список идёт
            // группами равных ключей: ранжируем группу и берём лучшего.
            let mut sorted = hits;
            if dedupe {
                sorted.sort_by(|a, b| track_key(&a.path).cmp(&track_key(&b.path)));
            }
            let mut groups: Vec<Vec<SearchHit>> = Vec::new();
            if dedupe {
                for hit in sorted.into_iter() {
                    match groups.last_mut() {
                        Some(group) if track_key(&group[0].path) == track_key(&hit.path) => {
                            group.push(hit);
                        }
                        _ => groups.push(vec![hit]),
                    }
                }
                for group in &mut groups {
                    rank_dedupe_group(group);
                }
            } else {
                groups.extend(sorted.into_iter().map(|hit| vec![hit]));
            }
            // После ранжирования — общий порядок: свободный слот и скорость,
            // затем качество. Хвостовой срез `limit` режет ХУДШИЕ, отсюда
            // «top-N» — действительно лучшие N, а не первые N пришедшие.
            let scanned = if dedupe { groups.len() } else { matched };
            let mut best: Vec<SearchHit> = groups
                .into_iter()
                .map(|mut group| group.swap_remove(0))
                .collect();
            best.sort_by(|a, b| {
                b.free_slot
                    .cmp(&a.free_slot)
                    .then(b.speed.unwrap_or(0).cmp(&a.speed.unwrap_or(0)))
            });
            if best.len() > limit {
                best.truncate(limit);
            }
            // `total_found` — сколько отдал поиск, `matched_after_filters` —
            // сколько уникальных треков после фильтров и отсева дублей,
            // `matched_before_dedupe` — сколько было до отсева. `results` —
            // `limit` лучших из всех просмотренных; `truncated` явно говорит,
            // что в ответе не всё.
            let truncated = best.len() < scanned;
            Json(json!({
                "results": best,
                "returned": best.len(),
                "matched_after_filters": scanned,
                "matched_before_dedupe": matched,
                "total_found": total_found,
                "truncated": truncated,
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
    // ⛔ Ключ из одного имени файла склеивает РАЗНЫЕ версии трека: на живом
    // замере `1-01 Blind.flac` есть и в альбоме 1994, и в MTV Unplugged 2007
    // — ключ у обоих «blind», и одна версия молча исчезала из выдачи.
    // Папка различает версии (альбом/концерт/сборник), поэтому она — часть
    // ключа. Найдено ревью Claude.
    // ⛔ `std::path::Path` на Linux не считает `\\` разделителем: на живой
    // выборке SOULSEEK пути идут именно так (`shared\\Korn\\1-01...`), и
    // `parent()` вернул бы пустоту. Разбиваем сами, по обоим разделителям.
    let folder = path
        .rsplit_once(['\\', '/'])
        .map(|(head, _)| head.rsplit(['\\', '/']).next().unwrap_or(head))
        .map(|p| p.to_ascii_lowercase())
        .unwrap_or_default();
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
    let title = text.trim();
    if folder.is_empty() {
        title.to_owned()
    } else {
        format!("{folder}/{title}")
    }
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

    // The async handler owns admission; no detached blocking waiter survives it.
    let engine = state.engine.clone();
    let query = request.query.clone();
    let lossless = request.lossless;
    // ⛔ Пир, у которого этот трек только что сорвался, стоит первым и по
    // слоту, и по скорости. Без запрета повторный `fetch` звал ровно его же.
    let avoid = recent_failures_for(&state.engine.state, &request.query);
    let search_started = std::time::Instant::now();
    let id = match engine.download_best_async(query, lossless, avoid).await {
        Ok(id) => id,
        Err(error) => {
            if let Some(response) = persistence_failure(&error) {
                return response;
            }
            return (
                StatusCode::CONFLICT,
                Json(json!({"error": error, "code": "fetch_failed", "retryable": false})),
            )
                .into_response();
        }
    };

    // ⛔ Таймер скачивания начинается ПОСЛЕ подбора: поиск по сети — это 15 с,
    // и они раньше съедали из `wait_seconds` львиную долю бюджета.
    let picked_in = search_started.elapsed();
    let transfer_started = tokio::time::Instant::now();
    // An unrepresentable waiting budget becomes polling-only, never a panic
    // after acceptance that would hide the already created download id.
    let deadline = transfer_started
        .checked_add(std::time::Duration::from_secs(request.wait_seconds))
        .unwrap_or(transfer_started);
    loop {
        // One snapshot: terminal handling and the waiting response must agree.
        let record = state.engine.state.download(&id);
        if let Some(record) = record.as_ref() {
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
                // ⛔ Отменённая загрузка — ТЕРМИНАЛЬНА. Раньше цикл ждал её до
                // дедлайна и советовал опрашивать дальше: агент топтался на
                // мёртвой записи. Найдено ревью Claude и Gemini.
                "cancelled" => {
                    return (
                        StatusCode::CONFLICT,
                        Json(json!({
                            "state": "cancelled",
                            "id": id,
                            "code": "cancelled",
                            "retryable": false,
                        })),
                    )
                        .into_response();
                }
                _ => {}
            }
        }
        let stopping = state.engine.is_stopping();
        if stopping || tokio::time::Instant::now() >= deadline {
            // Preserve the legacy state/status fields, but do not present a
            // reserved slot as proof of transferred bytes. Same projection as GET.
            let status = record
                .as_ref()
                .map(|r| r.status.as_str())
                .unwrap_or("unknown");
            let phase = record.as_ref().map(|r| r.phase()).unwrap_or("unknown");
            let started = record.as_ref().is_some_and(|r| r.started());
            let slot_reserved = record.as_ref().is_some_and(|r| r.slot_reserved());
            return Json(json!({
                "state": "downloading",
                "status": status,
                "phase": phase,
                "started": started,
                "slot_reserved": slot_reserved,
                "stopping": stopping,
                "id": id,
                // Агент вызывает только MCP-инструменты: HTTP-путь ему
                // бесполезен. Отдаём имя инструмента и его аргумент.
                "next_tool": "slskrd_download_status",
                "next_args": {"id": id},
                "poll_after_seconds": 3,
                "query": request.query,
                // ⛔ Подбор и запуск УЖЕ выполнены: id существует, передача
                // поставлена в очередь или идёт. Клиента, который оборвал
                // запрос по своему (короткому) таймауту, это спасает от потери
                // id: повторив запрос, он получит ВТОРОЙ поиск по сети.
                // Найдено ревью MCP-обвязки.
                "pre_picked": true,
                "note": "id уже выдан: заверши через GET /api/downloads/<id>, а не повторяй /api/fetch",
                "picked_in_seconds": picked_in.as_secs(),
                "waited_seconds": transfer_started.elapsed().as_secs(),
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
async fn stats(State(state): State<ApiState>, headers: HeaderMap) -> Response {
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
    // ⛔ Первый вызов на неизвестный id упирался в библиотеку («download:
    // ...»), а не в проверку статуса: ответ был бесполезный `retry_failed`
    // вместо «такой загрузки нет». Состояние проверяем ДО похода в движок.
    match state.engine.state.download(&id).map(|record| record.status) {
        None => return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "загрузка не найдена", "code": "not_found", "retryable": false})),
        )
            .into_response(),
        Some(status) if status != "failed" => return (
            StatusCode::CONFLICT,
            Json(json!({
                "error": format!("повторить можно только проваленную загрузку (сейчас: {status})"),
                "code": "not_failed",
                "state": status,
                "retryable": false,
            })),
        )
            .into_response(),
        Some(_) => {}
    }
    match state.engine.retry(id.clone()).await {
        Ok(new_id) => Json(json!({"retried": id, "downloadId": new_id})).into_response(),
        Err(error) => {
            if let Some(response) = persistence_failure(&error) {
                return response;
            }
            // «Повторить можно только проваленную» и «другого пира нет» —
            // постоянные отказы: агент не должен повторять по кругу.
            let (code, retryable) = if error.contains("лимит истории пиров") {
                ("retry_exhausted", false)
            } else if error.contains("семейство уже завершено успешно")
            {
                ("already_succeeded", false)
            } else if error.contains("другого пира") {
                ("no_other_peer", false)
            } else if error.contains("только проваленную") {
                ("not_failed", false)
            } else {
                ("retry_failed", true)
            };
            (
                StatusCode::CONFLICT,
                Json(json!({ "error": error, "code": code, "retryable": retryable })),
            )
                .into_response()
        }
    }
}

// ── папки пира (роадмап №2) ────────────────────────────────────────────────

#[derive(Debug, serde::Deserialize)]
struct FolderContentsQuery {
    folder: String,
}

#[derive(Debug, serde::Deserialize)]
struct FolderOrderRequest {
    folder: String,
}

/// Сводка каталога для ответа: сами файлы не входят — полный листинг пира
/// бывает огромным, детали одной папки тянут `/folders/contents`.
fn folder_summary(entry: FolderEntry) -> serde_json::Value {
    json!({
        "name": entry.name,
        "file_count": entry.files.len(),
        "total_bytes": entry.files.iter().map(|f| f.size).sum::<u64>(),
    })
}

/// `GET /api/users/:name/folders` — ВСЕ каталоги расшаренного листинга пира
/// (полное дерево, которое возвращает browse, а не только верхний уровень):
/// имена папок, число файлов и суммарный объём, без файлов.
pub(crate) async fn user_folders(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Path(user): Path<String>,
) -> Response {
    if !authorized(&state, &headers) {
        return unauthorized();
    }
    let user = user.trim().to_owned();
    if user.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "нужно имя пира"})),
        )
            .into_response();
    }
    match state.engine.browse(user.clone()).await {
        Ok(folders) => {
            let total = folders.len();
            let list: Vec<_> = folders.into_iter().map(folder_summary).collect();
            Json(json!({
                "user": user,
                "folders": list,
                "returned": list.len(),
                "total": total,
            }))
            .into_response()
        }
        Err(error) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": error, "code": "browse_failed", "retryable": true})),
        )
            .into_response(),
    }
}

/// `GET /api/users/:name/folders/contents?folder=…` — файлы одной папки:
/// имя, размер и объявленные пиром атрибуты (битрейт/длительность).
pub(crate) async fn user_folder_contents(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Path(user): Path<String>,
    Query(query): Query<FolderContentsQuery>,
) -> Response {
    if !authorized(&state, &headers) {
        return unauthorized();
    }
    let user = user.trim().to_owned();
    // folder — вербатим, как и в folder-order: края значимы (ревью Gemini).
    if user.is_empty() || query.folder.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "нужны имя пира и folder"})),
        )
            .into_response();
    }
    let folder = query.folder;
    match state
        .engine
        .folder_contents(user.clone(), folder.clone())
        .await
    {
        Ok(entry) => Json(json!({"user": user, "folder": entry})).into_response(),
        Err(error) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": error, "code": "folder_contents_failed", "retryable": true})),
        )
            .into_response(),
    }
}

/// `POST /api/users/:name/folder-order` — заказ целой папки одним шагом.
/// Частичный успех — не ошибка: ответ несёт счётчики (ordered/already_active/
/// failed) и id созданных загрузок; Err движка значит «не стартовало ничего»
/// (503 folder_order_failed), папка без аудиофайлов — 400 no_audio_files.
pub(crate) async fn user_folder_order(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Path(user): Path<String>,
    Json(request): Json<FolderOrderRequest>,
) -> Response {
    if !authorized(&state, &headers) {
        return unauthorized();
    }
    let user = user.trim().to_owned();
    // Имя папки идёт ВЕРБАТИМ (MCP обещает «exact spelling»): пробелы по
    // краям значимы, режем их только для проверки пустоты (ревью Gemini).
    if user.is_empty() || request.folder.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "нужны имя пира и folder"})),
        )
            .into_response();
    }
    let folder = request.folder;
    match state.engine.download_folder(user.clone(), folder).await {
        Ok(order) => folder_order_response(user, order),
        Err(error) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": error, "code": "folder_order_failed", "retryable": true})),
        )
            .into_response(),
    }
}

/// Тело folder-order из готового FolderOrder — выделено отдельно под регресс:
/// нулевые счётчики обязаны давать 400 no_audio_files, а не «успех» с
/// ok:false (ревью Qwen/Gemini/ChatGPT), всё остальное — прежний контракт.
pub(crate) fn folder_order_response(user: String, order: FolderOrder) -> Response {
    let FolderOrder {
        folder,
        total_files,
        audio_files,
        ordered,
        already_active,
        failed,
        download_ids,
        last_error,
    } = order;
    // Папка без аудиофайлов (пустой листинг, только обложки/.cue) — НЕ успех
    // и НЕ folder_order_failed: это неповторяемый исход, повтор тем же
    // запросом снова даст нули. Раньше уезжал 200 с ok:false без кода, а
    // MCP обещал folder_order_failed (ревью Qwen/Gemini/ChatGPT).
    if ordered == 0 && already_active == 0 {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": format!("в папке «{folder}» нет аудиофайлов — заказывать нечего"),
                "code": "no_audio_files",
                "retryable": false,
                "user": user,
                "folder": folder,
                "total_files": total_files,
                "audio_files": audio_files,
                "failed": failed,
                "last_error": last_error,
            })),
        )
            .into_response();
    }
    Json(json!({
        "ok": true,
        "user": user,
        "folder": folder,
        "total_files": total_files,
        "audio_files": audio_files,
        "ordered": ordered,
        "already_active": already_active,
        "failed": failed,
        "download_ids": download_ids,
        "last_error": last_error,
        "next": "/api/downloads",
    }))
    .into_response()
}

#[cfg(test)]
mod folder_order_response_tests {
    use super::*;

    fn order(ordered: usize, already_active: usize, failed: usize) -> FolderOrder {
        FolderOrder {
            folder: "music\\\\Korn".into(),
            total_files: 4,
            audio_files: 2,
            ordered,
            already_active,
            failed,
            download_ids: (0..ordered).map(|i| format!("id-{i}")).collect(),
            last_error: (failed > 0).then(|| "пир отказал".to_owned()),
        }
    }

    async fn body(response: Response) -> serde_json::Value {
        let bytes = axum::body::to_bytes(response.into_body(), 65_536)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    /// Раньше эта ветка возвращала 200 с ok:false и без кода, а MCP обещал
    /// folder_order_failed — агент крутил «retryable» повтор, которому помощи
    /// нет (ревью Qwen/Gemini/ChatGPT). Теперь — неповторяемый 400 с кодом.
    #[tokio::test]
    async fn no_started_downloads_is_non_retryable_no_audio_files() {
        let response = folder_order_response("peer".into(), order(0, 0, 0));
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = body(response).await;
        assert_eq!(body["code"], "no_audio_files");
        assert_eq!(body["retryable"], false);
        assert_eq!(body["audio_files"], 2, "папка была, аудио в ней не было");
    }

    /// Частичный успех не изменился: созданные — ok:true, переиспользованные
    /// — тоже (already_active>0 при ordered=0).
    #[tokio::test]
    async fn created_and_already_active_both_answer_ok_true() {
        for (ordered, already_active) in [(2usize, 0usize), (0, 1)] {
            let response = folder_order_response("peer".into(), order(ordered, already_active, 0));
            assert_eq!(response.status(), StatusCode::OK);
            let body = body(response).await;
            assert_eq!(body["ok"], true);
            assert_eq!(body["ordered"], ordered);
            assert_eq!(body["already_active"], already_active);
            assert_eq!(body["next"], "/api/downloads");
        }
    }
}

/// Экстракторы axum выполняются ДО тела хендлера: без ворот на роутере запрос
/// с кривым JSON и без токена уходил в 422/415 вместо обещанных 401/400
/// (ревью v3 №10). Регресс проживает реальный Router с token_gate.
#[cfg(test)]
mod token_gate_tests {
    use super::*;
    use axum::body::Body;
    use axum::http;
    use tower::ServiceExt;

    fn gated(expected: Option<&str>) -> Router {
        // Простейший роут с ТРЕБУЮЩИМ телом: сорвавшись раньше ворот, Json
        // экстрактор вернул бы 422 вместо 401.
        let expected = expected.map(str::to_owned).map(Arc::new);
        Router::new()
            .route("/j", post(|_: Json<FolderOrderRequest>| async { "ok" }))
            .layer(axum::middleware::from_fn(
                move |req: Request, next: Next| {
                    let expected = expected.clone();
                    async move { token_gate(expected, req, next).await }
                },
            ))
    }

    fn body() -> http::Request<Body> {
        http::Request::builder()
            .method(http::Method::POST)
            .uri("/j")
            .header("content-type", "application/json")
            .body(Body::from("{}"))
            .unwrap()
    }

    #[tokio::test]
    async fn bad_body_without_token_answers_401_before_extractor() {
        let response = gated(Some("secret")).oneshot(body()).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn wrong_bearer_is_unauthorized_valid_key_passes_gate() {
        let mut req = body();
        req.headers_mut()
            .insert("authorization", "Bearer nope".parse().unwrap());
        let response = gated(Some("secret")).oneshot(req).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        // x-api-key живёт в той же credential_ok: валидный ключ пропускает до
        // экстрактора, и тот отвечает 422 на неполное тело — значит, прошли.
        let mut req = body();
        req.headers_mut()
            .insert("x-api-key", "secret".parse().unwrap());
        let response = gated(Some("secret")).oneshot(req).await.unwrap();
        assert_eq!(
            response.status(),
            StatusCode::UNPROCESSABLE_ENTITY,
            "валидный токен обязан дойти до экстрактора тела"
        );
    }

    #[tokio::test]
    async fn no_configured_token_never_blocks() {
        let response = gated(None).oneshot(body()).await.unwrap();
        assert_ne!(response.status(), StatusCode::UNAUTHORIZED);
    }
}
