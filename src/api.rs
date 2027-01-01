use std::collections::BTreeMap;
use std::sync::Arc;

use axum::{
    extract::{FromRequest, Path, Query, Request, State},
    http::{HeaderMap, StatusCode},
    middleware::Next,
    response::{
        sse::{Event, KeepAlive, Sse},
        IntoResponse, Response,
    },
    routing::{delete, get, post},
    Json, Router,
};
use futures_util::stream;
use serde_json::json;

use crate::engine::{self, Engine};
use crate::webauth::{constant_time_eq, CredentialsError, LoginError, TotpError};
use axum::extract::ConnectInfo;
use axum::http::{HeaderValue, Method};
use ipnet::IpNet;
use slskrd::state::{
    peer_rank, CancelRequest, DownloadRecord, DownloadRequest, FetchRequest, FolderEntry,
    FolderFile, FolderOrder, PauseOutcome, PeerStats, PriorityOutcome, ReorderError, ResumeOutcome,
    SearchHit, SearchLockedPeer, SearchRequest, SlskdBatchFile, SlskdBatchOptions,
    SlskdBatchRequest, SlskdDownload, SlskdSearch, SlskdSearchFile, SlskdSearchResponse,
    SlskdTransferDirectory, SlskdTransferFile, SlskdTransferGroup, DEFAULT_PRIORITY, MAX_PRIORITY,
};
use std::net::{IpAddr, SocketAddr};

/// Безопасная часть конфигурации для страницы «Настройки»: без секретов,
/// только «есть/нет» и пути.
#[derive(Debug, Clone, Default)]
pub struct SettingsInfo {
    pub soulseek_username: String,
    pub download_dir: String,
    pub state_dir: String,
    pub listen_port: u16,
    pub http_bind: String,
    pub share_dirs: usize,
    // ⛔ Поля `api_key_set` здесь больше нет: это был снимок на старте, и ключ,
    // созданный ротацией, в нём не появлялся. Источник правды — `KeyStore::configured()`.
}

/// Роль машинного ключа. `ReadOnly` — чтение и заказ загрузок; управление
/// (удаление, очередь, креды, ключи) только у администратора.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApiRole {
    Administrator,
    ReadOnly,
}

#[derive(Debug, Clone)]
struct ApiKey {
    key: String,
    role: ApiRole,
    nets: Vec<IpNet>,
}

impl ApiKey {
    fn allows(&self, peer: Option<IpAddr>) -> bool {
        if self.nets.is_empty() {
            return true;
        }
        matches!(peer, Some(ip) if self.nets.iter().any(|net| net.contains(&ip)))
    }
}

/// Основной ключ (администратор, умеет меняться на лету) и дополнительные
/// машинные ключи из конфига. Проверка и роли — в одном месте.
#[derive(Clone, Default)]
struct KeyStore {
    primary: Arc<std::sync::RwLock<Option<String>>>,
    extra: Arc<Vec<ApiKey>>,
}

impl KeyStore {
    fn new(primary: Option<String>, extra: Vec<ApiKey>) -> Self {
        Self {
            primary: Arc::new(std::sync::RwLock::new(primary)),
            extra: Arc::new(extra),
        }
    }

    fn configured(&self) -> bool {
        // Отравленный lock трактуем как «ключи настроены»: ворота закроются,
        // а не откроются. Fail-open здесь означал бы весь API без аутентификации.
        self.primary
            .read()
            .map(|token| token.is_some())
            .unwrap_or(true)
            || !self.extra.is_empty()
    }

    fn snapshot_primary(&self) -> Option<String> {
        self.primary.read().ok().and_then(|token| token.clone())
    }

    fn extra_count(&self) -> usize {
        self.extra.len()
    }

    /// Устанавливает основной ключ. Ошибка (отравленный lock) не должна
    /// выглядеть как успешная ротация.
    /// Снять основной ключ (откат неудачной ротации, когда ключа до неё не было).
    fn clear_primary(&self) -> Result<(), String> {
        let mut token = self
            .primary
            .write()
            .map_err(|_| "api key lock poisoned".to_owned())?;
        *token = None;
        Ok(())
    }

    fn set_primary(&self, key: String) -> Result<(), String> {
        let mut token = self
            .primary
            .write()
            .map_err(|_| "api key lock poisoned".to_owned())?;
        *token = Some(key);
        Ok(())
    }

    /// Роль ключа без проверки CIDR — вторая линия в хендлерах. Сеть проверяют
    /// только ворота: это единственный путь к защищённым маршрутам, а у
    /// хендлера нет адреса клиента.
    fn known_role(&self, presented: &str) -> Option<ApiRole> {
        if let Some(primary) = self.snapshot_primary() {
            if constant_time_eq(presented.as_bytes(), primary.as_bytes()) {
                return Some(ApiRole::Administrator);
            }
        }
        self.extra
            .iter()
            .find(|entry| constant_time_eq(presented.as_bytes(), entry.key.as_bytes()))
            .map(|entry| entry.role)
    }

    /// Роль предъявленного секрета; None — ключ неизвестен или адрес вне CIDR.
    fn role_for(&self, presented: &str, peer: Option<IpAddr>) -> Option<ApiRole> {
        if let Some(primary) = self.snapshot_primary() {
            if constant_time_eq(presented.as_bytes(), primary.as_bytes()) {
                return Some(ApiRole::Administrator);
            }
        }
        self.extra
            .iter()
            .find(|entry| {
                constant_time_eq(presented.as_bytes(), entry.key.as_bytes()) && entry.allows(peer)
            })
            .map(|entry| entry.role)
    }
}

#[derive(Clone)]
pub(crate) struct ApiState {
    engine: Arc<Engine>,
    /// Машинные ключи: основной (администратор, меняется на лету) и
    /// дополнительные из конфига с ролями.
    keys: KeyStore,
    /// Админ веб-морды: argon2id-пароль, сессии в памяти, мастер первого
    /// запуска. Отдельная сущность от API-ключа и от аккаунта Soulseek.
    web: Arc<crate::webauth::WebAuth>,
    settings: Arc<SettingsInfo>,
    /// Состояние slskd-совместимого слоя: поиски, батчи, семафор поисков.
    v0: Arc<V0State>,
}

/// Test seam invokes the actual private handlers, never a replacement policy.
#[cfg(test)]
pub(crate) mod folder_test_seams {
    #![allow(dead_code)]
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
            keys: crate::api::KeyStore::default(),
            web: crate::api::test_web(),
            settings: crate::api::test_settings(),
            v0: super::new_v0_state(),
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
pub(crate) mod queue_test_seams {
    #![allow(dead_code)]
    use super::{
        list_queue, pause_download, reorder_queue, resume_download, set_download_priority,
        QueuePriorityRequest, QueueReorderRequest,
    };
    use crate::engine::Engine;
    use axum::extract::{Path, State};
    use axum::http::HeaderMap;
    use axum::response::Response;
    use axum::Json;
    use std::sync::Arc;

    fn test_state(engine: Arc<Engine>) -> State<super::ApiState> {
        State(super::ApiState {
            engine,
            keys: crate::api::KeyStore::default(),
            web: crate::api::test_web(),
            settings: crate::api::test_settings(),
            v0: super::new_v0_state(),
        })
    }

    pub(crate) async fn queue_endpoint(engine: Arc<Engine>) -> Response {
        list_queue(test_state(engine), HeaderMap::new()).await
    }

    pub(crate) async fn pause_endpoint(engine: Arc<Engine>, id: String) -> Response {
        pause_download(test_state(engine), HeaderMap::new(), Path(id)).await
    }

    pub(crate) async fn resume_endpoint(engine: Arc<Engine>, id: String) -> Response {
        resume_download(test_state(engine), HeaderMap::new(), Path(id)).await
    }

    pub(crate) async fn priority_endpoint(
        engine: Arc<Engine>,
        id: String,
        priority: u8,
    ) -> Response {
        set_download_priority(
            test_state(engine),
            HeaderMap::new(),
            Path(id),
            Json(QueuePriorityRequest { priority }),
        )
        .await
    }

    pub(crate) async fn reorder_endpoint(engine: Arc<Engine>, ids: Vec<String>) -> Response {
        reorder_queue(
            test_state(engine),
            HeaderMap::new(),
            Json(QueueReorderRequest { ids }),
        )
        .await
    }
}

#[cfg(test)]
pub(crate) mod peer_test_seams {
    #![allow(dead_code)]
    use super::{ban_peer, get_peer, list_peers, unban_peer, BanRequest, PeersQuery};
    use crate::engine::Engine;
    use axum::extract::{Path, Query, State};
    use axum::http::HeaderMap;
    use axum::response::Response;
    use axum::Json;
    use std::sync::Arc;

    fn test_state(engine: Arc<Engine>) -> State<super::ApiState> {
        State(super::ApiState {
            engine,
            keys: crate::api::KeyStore::default(),
            web: crate::api::test_web(),
            settings: crate::api::test_settings(),
            v0: super::new_v0_state(),
        })
    }

    pub(crate) async fn peers_endpoint(
        engine: Arc<Engine>,
        limit: Option<usize>,
        banned_only: bool,
    ) -> Response {
        list_peers(
            test_state(engine),
            HeaderMap::new(),
            Query(PeersQuery {
                limit,
                banned_only: Some(banned_only),
            }),
        )
        .await
    }

    pub(crate) async fn peer_endpoint(engine: Arc<Engine>, user: String) -> Response {
        get_peer(test_state(engine), HeaderMap::new(), Path(user)).await
    }

    pub(crate) async fn ban_endpoint(
        engine: Arc<Engine>,
        user: String,
        reason: Option<String>,
    ) -> Response {
        ban_peer(
            test_state(engine),
            HeaderMap::new(),
            Path(user),
            Json(BanRequest { reason }),
        )
        .await
    }

    pub(crate) async fn unban_endpoint(engine: Arc<Engine>, user: String) -> Response {
        unban_peer(test_state(engine), HeaderMap::new(), Path(user)).await
    }
}

#[cfg(test)]
pub(crate) mod stream_test_seams {
    #![allow(dead_code)]
    use super::{stream_live_search_response, SearchStreamQuery};
    use crate::engine::{Engine, LiveSearch};
    use axum::response::Response;
    use std::sync::Arc;

    /// Живой SSE-ответ с заранее заданным источником стадий.
    pub(crate) async fn stream_with_live(
        engine: Arc<Engine>,
        query: SearchStreamQuery,
        live: LiveSearch,
    ) -> Response {
        let params = query.params();
        stream_live_search_response(engine, params, live).await
    }
}

#[cfg(test)]
#[allow(dead_code)]
pub(crate) async fn lifecycle_test_request(
    engine: Arc<Engine>,
    fetch_request: bool,
    wait_seconds: u64,
) -> Response {
    let state = State(ApiState {
        engine,
        keys: crate::api::KeyStore::default(),
        web: crate::api::test_web(),
        settings: crate::api::test_settings(),
        v0: new_v0_state(),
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
                attribs: None,
            }),
        )
        .await
    }
}

#[cfg(test)]
#[allow(dead_code)]
pub(crate) async fn lifecycle_test_status(engine: Arc<Engine>) -> Response {
    status(
        State(ApiState {
            engine,
            keys: crate::api::KeyStore::default(),
            web: crate::api::test_web(),
            settings: crate::api::test_settings(),
            v0: new_v0_state(),
        }),
        HeaderMap::new(),
    )
    .await
}

#[derive(Debug, Default, serde::Deserialize)]
pub(crate) struct ListQuery {
    limit: Option<usize>,
}

/// Публичный liveness-эндпоинт для контейнерных healthcheck: без токена и
/// состояния, только «процесс жив и принимает HTTP». `/api/*` по-прежнему
/// требуют токен.
async fn healthz() -> Response {
    Json(json!({ "status": "ok" })).into_response()
}

/// ⛔ Отказы экстракторов axum (`Json`, `Query`, `Path`) отдаются простым
/// ТЕКСТОМ, а все наши ошибки — JSON. Клиент, который делает `r.json()`,
/// получал SyntaxError вместо причины: «Failed to parse the request body» не
/// доезжало ни до морды, ни до slskd-совместимых клиентов. Ошибки 4xx с
/// текстовым телом переводим в ту же JSON-форму, что и остальные.
async fn jsonify_client_errors(response: Response) -> Response {
    if !response.status().is_client_error() {
        return response;
    }
    let is_text = response
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(|value| value.starts_with("text/plain"))
        .unwrap_or(false);
    if !is_text {
        return response;
    }
    let status = response.status();
    let (mut parts, body) = response.into_parts();
    let bytes = axum::body::to_bytes(body, 64 * 1024)
        .await
        .unwrap_or_default();
    let text = String::from_utf8_lossy(&bytes).trim().to_owned();
    let payload = serde_json::json!({
        "error": if text.is_empty() { status.canonical_reason().unwrap_or("request rejected").to_owned() } else { text },
        "code": "invalid_request",
    });
    parts.headers.insert(
        axum::http::header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    Response::from_parts(parts, axum::body::Body::from(payload.to_string()))
}

pub fn router(
    engine: Arc<Engine>,
    config_token: Option<String>,
    api_keys: std::collections::HashMap<String, slskrd::config::ApiKeyConfig>,
    web: Arc<crate::webauth::WebAuth>,
    settings: Arc<SettingsInfo>,
) -> Router {
    // Токен — из конфига, если задан; иначе из переменной окружения.
    // ⛔ Раньше читалась ТОЛЬКО переменная: `api_token` в slskrd.toml молча
    // игнорировался, и «токен в конфиге» не защищал ничего.
    let token = config_token
        .or_else(|| std::env::var("SLSKRD_API_TOKEN").ok())
        .map(|t| t.trim().to_owned())
        .filter(|t| !t.is_empty());
    // Хранилище ключей клонируется в слой ворот: роль и CIDR проверяются в
    // одном месте (`KeyStore`), хендлеры только повторяют проверку второй линией.
    // Дополнительные машинные ключи: роль и CIDR уже проверены при загрузке
    // конфига; здесь только разбор.
    let mut extra = Vec::new();
    for (name, entry) in &api_keys {
        // ⛔ Пустой ключ из конфига превращался в «пароль пустой строкой»:
        // `X-Api-Key:` без значения совпадал с ним и получал роль записи.
        // Основной ключ пустоту отфильтровывал, дополнительные — нет.
        if entry.key.trim().is_empty() {
            tracing::error!(
                event = "api_key.rejected_empty",
                key = %name,
                "ключ не загружен: пустое значение"
            );
            continue;
        }
        let role = match entry.role_or_default() {
            "administrator" => ApiRole::Administrator,
            _ => ApiRole::ReadOnly,
        };
        let mut nets = Vec::new();
        let mut bad_cidr = false;
        for part in entry
            .cidr
            .split(',')
            .map(str::trim)
            .filter(|p| !p.is_empty())
        {
            match part.parse::<IpNet>() {
                Ok(net) => nets.push(net),
                Err(error) => {
                    bad_cidr = true;
                    tracing::warn!(
                        event = "api_key.bad_cidr",
                        key = %name,
                        cidr = %part,
                        error = %error
                    );
                }
            }
        }
        // ⛔ Неразобранный CIDR раньше просто пропускался, а пустой список сетей
        // означает «отовсюду»: опечатка в конфиге расширяла доступ ключа вместо
        // сужения. Теперь такой ключ не грузится вовсе — отказ в сторону запрета.
        if bad_cidr {
            tracing::error!(
                event = "api_key.rejected_bad_cidr",
                key = %name,
                "ключ не загружен: CIDR не разобран"
            );
            continue;
        }
        extra.push(ApiKey {
            key: entry.key.trim().to_owned(),
            role,
            nets,
        });
    }
    let keys = KeyStore::new(token, extra);
    let gate_keys = keys.clone();
    let gate_web = web.clone();
    let state = ApiState {
        engine,
        keys,
        web,
        settings,
        v0: new_v0_state(),
    };
    // Вход, выход, мастер первого запуска и состояние сессии живут ВНЕ ворот:
    // у браузера ещё нет ни cookie, ни ключа. Пароль админа и есть проверка;
    // сам `/api/setup` требует API-ключ, если он задан.
    let public_api = Router::new()
        .route("/api/session", get(web_session))
        .route("/api/login", post(web_login))
        .route("/api/logout", post(web_logout))
        .with_state(state.clone());
    // Известные батчи восстанавливаем из истории: `batchId` есть в записи,
    // иначе повтор уже принятого id после рестарта проходил как новый заказ.
    restore_batches(&state.v0, &state.engine.state.downloads());

    // ⛔ `truncate(..)` отсекает хвост — то есть при сортировке «лучшие первыми»
    // он режет ХУДШИХ. Перепутать направление = отдавать агенту худшие N,
    // поэтому в каждом обработчике отсечение стоит ПОСЛЕ сортировки и оставляет
    // голову. Правило для любого нового списка в API.
    let protected = Router::new()
        .route("/api/status", get(status))
        .route("/api/stats", get(stats))
        .route("/api/mcp/calls", get(api_mcp_calls).post(api_mcp_call))
        .route("/api/webhooks", get(api_webhooks))
        .route("/api/events", get(events))
        .route("/api/events/stream", get(events_stream))
        .route("/api/diagnostics", get(api_diagnostics))
        .route("/api/config", get(config))
        .route("/api/downloads", get(list_downloads).post(add_download))
        .route("/api/downloads/cancel", post(cancel_download_body))
        .route("/api/downloads/delete", post(delete_downloads_batch))
        .route("/api/downloads/:id", get(get_download))
        .route("/api/downloads/:id", delete(cancel_download))
        .route("/api/downloads/:id/retry", post(retry_download))
        .route("/api/downloads/:id/pause", post(pause_download))
        .route("/api/downloads/:id/resume", post(resume_download))
        .route("/api/downloads/:id/priority", post(set_download_priority))
        .route("/api/queue", get(list_queue))
        .route("/api/queue/reorder", post(reorder_queue))
        .route("/api/peers", get(list_peers))
        .route("/api/peers/:user", get(get_peer))
        .route("/api/peers/:user/ban", post(ban_peer).delete(unban_peer))
        .route("/api/searches", post(search))
        .route("/api/searches/stream", get(stream_search))
        .route("/api/uploads", get(uploads_list).delete(uploads_cancel))
        .route("/api/metrics", get(metrics))
        .route("/api/settings", get(api_settings))
        .route("/api/credentials", post(change_credentials))
        .route("/api/totp/init", post(totp_init))
        .route("/api/totp/confirm", post(totp_confirm))
        .route("/api/totp/disable", post(totp_disable))
        .route("/api/apikey", get(get_api_key))
        .route("/api/apikey/rotate", post(rotate_api_key))
        .route("/api/fetch", post(fetch))
        .route("/api/users/:name/folders", get(user_folders))
        .route(
            "/api/users/:name/folders/contents",
            get(user_folder_contents),
        )
        .route("/api/users/:name/folder-order", post(user_folder_order))
        // slskd-совместимый слой: клиенты (Soulbeet) ходят в /api/v0/* с тем
        // же X-API-Key; ключ и ворота — общие с нашим API.
        .route("/api/v0/session", get(v0_session))
        .route("/api/v0/application", get(v0_application))
        .route("/api/v0/application/version", get(v0_application_version))
        .route("/api/v0/options", get(v0_options))
        .route("/api/v0/events", get(v0_events))
        .route("/api/v0/files/downloads/directories", get(v0_directories))
        .route(
            "/api/v0/searches",
            get(v0_list_searches).post(v0_create_search),
        )
        .route(
            "/api/v0/searches/:id",
            get(v0_search_status)
                .put(v0_stop_search)
                .delete(v0_delete_search),
        )
        .route("/api/v0/searches/:id/responses", get(v0_search_responses))
        .route("/api/v0/transfers/downloads", get(v0_list_downloads))
        .route("/api/v0/transfers/downloads/batches", post(v0_batch))
        .route(
            "/api/v0/transfers/downloads/all/completed",
            delete(v0_clear_completed_downloads),
        )
        .route(
            "/api/v0/transfers/downloads/:user",
            get(v0_user_downloads).post(v0_enqueue_user),
        )
        .route(
            "/api/v0/transfers/downloads/:user/:id",
            get(v0_get_download).delete(v0_cancel_download),
        )
        .route(
            "/api/v0/transfers/downloads/:user/:id/position",
            get(v0_position),
        )
        .route("/api/v0/users/:name/status", get(v0_user_status))
        .route("/api/v0/users/:name/browse", get(v0_user_browse))
        .route("/api/v0/users/:name/browse/status", get(v0_browse_status))
        .route("/api/v0/users/:user/directory", post(v0_user_directory))
        .with_state(state)
        // Слой СТРОГО на защищённые /api-роуты: морда на "/" и публичные
        // вход/сессия/выход/мастер идут мимо ворот.
        .layer(axum::middleware::from_fn(
            move |req: Request, next: Next| {
                let keys = gate_keys.clone();
                let web = gate_web.clone();
                async move { token_gate(keys, web, req, next).await }
            },
        ));

    Router::new()
        .route("/", get(crate::web::index))
        .route("/healthz", get(healthz))
        .merge(public_api)
        .merge(protected)
        .layer(axum::middleware::from_fn(security_headers))
        // Отказы экстракторов приходят ДО наших хендлеров, поэтому форму тела
        // правит слой, а не каждый обработчик по отдельности.
        .layer(axum::middleware::map_response(jsonify_client_errors))
        // ⛔ Без лимита одно тело в сотни мегабайт — это OOM демона: JSON
        // разбирается в память целиком. Лимит больше, чем любой батч загрузок.
        .layer(axum::extract::DefaultBodyLimit::max(2 * 1024 * 1024))
}

/// Проверка предъявленного секрета (Bearer или x-api-key) против ожидаемого.
/// Общая для хендлеров (`authorized`) и ворот перед экстракторами: два места
/// обязаны сверять ОДНОЙ функцией, иначе правила разъезжаются.
/// Секрет из заголовков: `Authorization: Bearer …` или `X-Api-Key: …`.
fn presented_secret(headers: &HeaderMap) -> Option<&str> {
    headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .or_else(|| {
            headers
                .get("x-api-key")
                .and_then(|value| value.to_str().ok())
        })
        // Пустой заголовок — не предъявленный секрет: иначе `X-Api-Key:`
        // совпадал с пустым ключом из конфига.
        .filter(|value| !value.is_empty())
}

/// Что разрешено ключу с ролью `read_only`: чтение и заказ загрузок. Всё
/// остальное (удаление, очередь, приоритеты, креды, ключи, баны) — только
/// администратор.
fn readonly_allows(method: &Method, path: &str) -> bool {
    match *method {
        Method::GET | Method::HEAD | Method::OPTIONS => true,
        Method::POST => {
            matches!(
                path,
                "/api/searches"
                    | "/api/fetch"
                    // ⛔ Заказ файла у конкретного пира: `docs/security.md`
                    // обещает read_only «reading and ordering downloads», а
                    // маршрут отвечал 403 — то есть дефолтная роль ключа не
                    // могла скачать ничего (MCP-тул `slskrd_download` упирался
                    // в 403, хотя v0-аналог был разрешён). Найдено аудитом MCP.
                    | "/api/downloads"
                    | "/api/v0/searches"
                    | "/api/v0/transfers/downloads/batches"
            )
                // Заказ файлов у конкретного пира: у slskd это тот же класс
                // действий, что батч (читать и заказывать — можно).
                || path
                    .strip_prefix("/api/v0/transfers/downloads/")
                    .is_some_and(|rest| !rest.is_empty() && !rest.contains('/'))
                // Заказ целой папки — то же «ordering downloads».
                || path
                    .strip_prefix("/api/users/")
                    .is_some_and(|rest| rest.ends_with("/folder-order"))
                // ⛔ Чтение каталога пира через v0 — это ЧТЕНИЕ, но маршрут
                // POST: роль read_only получала 403 там, где v1-GET разрешён,
                // и slskd-клиент не мог открыть папку перед заказом.
                || path
                    .strip_prefix("/api/v0/users/")
                    .is_some_and(|rest| rest.ends_with("/directory"))
        }
        // ⛔ Soulbeet с рекомендованным в доках `read_only`-ключом
        // останавливает и убирает СВОЙ поиск (`PUT`/`DELETE /api/v0/searches/{id}`)
        // и отменяет СВОЮ загрузку
        // (`DELETE /api/v0/transfers/downloads/{user}/{id}`). Без этих трёх
        // маршрутов он получал 403: поиски копятся, отмена не работает (issue
        // terry90/soulbeet#346). Это продолжение «читать и заказывать»: файлы и
        // записи не удаляются сверх того, что и так делает отмена, а
        // `all/completed` и прочее администрирование остаются закрытыми.
        Method::PUT => is_v0_search_id(path),
        Method::DELETE => is_v0_search_id(path) || is_v0_transfer_id(path),
        _ => false,
    }
}

/// `.../v0/searches/{id}` — ровно один сегмент id, без подпутей.
fn is_v0_search_id(path: &str) -> bool {
    path.strip_prefix("/api/v0/searches/")
        .is_some_and(|rest| !rest.is_empty() && !rest.contains('/'))
}

/// `.../v0/transfers/downloads/{user}/{id}` — отмена ОДНОЙ передачи.
/// `all/completed` (и вообще `all`) — не per-user отмена, он администратору.
fn is_v0_transfer_id(path: &str) -> bool {
    path.strip_prefix("/api/v0/transfers/downloads/")
        .is_some_and(|rest| {
            let mut parts = rest.split('/');
            matches!(
                (parts.next(), parts.next(), parts.next()),
                (Some(user), Some(id), None)
                    if !user.is_empty() && !id.is_empty() && user != "all"
            )
        })
}

fn forbidden_readonly() -> Response {
    (
        StatusCode::FORBIDDEN,
        Json(json!({
            "error": "ключ с ролью read_only не может это делать",
            "code": "forbidden_for_read_only_key",
        })),
    )
        .into_response()
}

/// Фикстура для тестовых конструкторов `ApiState`: без файла и без кред.
#[cfg(test)]
fn test_web() -> Arc<crate::webauth::WebAuth> {
    Arc::new(crate::webauth::WebAuth::in_memory("admin", "longenough"))
}

/// Фикстура «Настроек» для тестовых конструкторов `ApiState`.
#[cfg(test)]
fn test_settings() -> Arc<SettingsInfo> {
    Arc::new(SettingsInfo::default())
}

/// Предъявленный секрет совпадает с любым известным ключом (роль и CIDR уже
/// проверили ворота; здесь — вторая линия для хендлеров).
fn token_matches(state: &ApiState, headers: &HeaderMap) -> bool {
    presented_secret(headers).is_some_and(|given| state.keys.known_role(given).is_some())
}

fn authorized(state: &ApiState, headers: &HeaderMap) -> bool {
    !state.keys.configured()
        || token_matches(state, headers)
        || session_cookie_ok(&state.web, headers)
}

/// Только владелец за браузером: смена кредов и управление ключами не должны
/// быть доступны даже администраторскому API-ключу (иначе утечка токена =
/// захват админки).
/// Полный доступ: администраторский ключ, веб-сессия или открытый режим без
/// ключей. Нужен там, где ответ содержит секрет (URL вебхука с токеном канала).
fn admin_access(state: &ApiState, headers: &HeaderMap) -> bool {
    !state.keys.configured()
        || session_cookie_ok(&state.web, headers)
        || presented_secret(headers)
            .is_some_and(|given| state.keys.known_role(given) == Some(ApiRole::Administrator))
}

fn session_only(state: &ApiState, headers: &HeaderMap) -> bool {
    session_cookie_ok(&state.web, headers)
}

fn forbidden_session_only() -> Response {
    (
        StatusCode::FORBIDDEN,
        Json(json!({
            "error": "действие доступно только из веб-сессии (войдите в морду)",
            "code": "session_required",
        })),
    )
        .into_response()
}

/// Сессионные cookie из заголовков. Берём ВСЕ заголовки Cookie (HTTP/2
/// разрешает дробить их на несколько) и все значения с нашим именем: браузер
/// может прислать дубль, и один невалидный не должен затенять настоящий.
/// Внешний крейт не нужен: формат простой, нас интересует ровно одно имя.
fn session_cookies(headers: &HeaderMap) -> Vec<String> {
    headers
        .get_all("cookie")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|raw| raw.split(';'))
        .filter_map(|part| {
            let (name, value) = part.trim().split_once('=')?;
            (name == crate::webauth::SESSION_COOKIE).then(|| value.trim().to_owned())
        })
        .collect()
}

fn session_cookie_ok(web: &crate::webauth::WebAuth, headers: &HeaderMap) -> bool {
    session_cookies(headers)
        .iter()
        .any(|id| web.session_valid(id))
}

/// Id сессии, которую надо сохранить при смене секрета. Только валидная:
/// подложенный дубль с тем же именем не должен становиться «своей» сессией.
fn session_cookie_id(web: &crate::webauth::WebAuth, headers: &HeaderMap) -> Option<String> {
    session_cookies(headers)
        .into_iter()
        .find(|id| web.session_valid(id))
}

fn set_session_cookie(id: &str, secure: bool) -> String {
    // Secure только на TLS-листенере: на http:// он превращает вход в петлю
    // (браузер не сохраняет cookie), поэтому флаг берётся из транспорта, а не
    // из конфига — один и тот же роутер обслуживает оба листенера.
    let secure = if secure { "; Secure" } else { "" };
    format!(
        "{}={id}; Path=/; HttpOnly; SameSite=Strict{secure}; Max-Age={}",
        crate::webauth::SESSION_COOKIE,
        crate::webauth::SESSION_TTL_SECONDS
    )
}

fn clear_session_cookie() -> String {
    format!(
        "{}=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0",
        crate::webauth::SESSION_COOKIE
    )
}

/// Метка транспорта: запрос пришёл по TLS-листенеру (см. HTTPS-сервер в
/// `main.rs`, который вешает её на свой роутер). Нужна только для атрибута
/// `Secure` у cookie сессии: на голом HTTP такой атрибут превратил бы вход в
/// петлю, а на TLS без него cookie уезжает открытым текстом при downgrade.
#[derive(Clone, Copy, Debug)]
pub struct SecureTransport;

/// 204 + cookie сессии: тело не нужно, браузер сам пошлёт cookie дальше.
fn session_created(id: &str, secure: bool) -> Response {
    let mut response = StatusCode::NO_CONTENT.into_response();
    if let Ok(value) = set_session_cookie(id, secure).parse() {
        response
            .headers_mut()
            .insert(axum::http::header::SET_COOKIE, value);
    }
    response.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        "no-store".parse().unwrap(),
    );
    response
}

#[derive(Debug, Default, serde::Deserialize)]
pub(crate) struct WebLoginRequest {
    #[serde(default)]
    username: String,
    #[serde(default)]
    password: String,
    /// Код второго фактора; пусто — второй шаг не сделан или TOTP выключен.
    #[serde(default)]
    code: String,
}

/// argon2id — намеренно дорогая проверка: десятки миллисекунд CPU и мегабайты
/// памяти на каждый пароль. Вызванная прямо в async-хендлере, она занимает
/// поток рантайма, и на слабом хосте встают ВСЕ запросы и SSE — включая
/// анонимный `/api/login`, который доступен без ключа.
///
/// Работа уходит в blocking-пул, но с семафором: без него десяток параллельных
/// входов съедает память воркеров и делает отказ обслуживания сам по себе.
static PASSWORD_CHECKS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);

fn internal_error() -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({"error": "внутренняя ошибка", "code": "internal"})),
    )
        .into_response()
}

async fn password_work<T, F>(work: F) -> Option<T>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    let permit = PASSWORD_CHECKS.acquire().await.ok()?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        work()
    })
    .await
    .ok()
}

/// Состояние входа для UI: авторизован ли этот браузер и каким логином.
async fn web_session(State(state): State<ApiState>, headers: HeaderMap) -> Response {
    let authenticated = session_cookie_ok(&state.web, &headers);
    Json(json!({
        "authenticated": authenticated,
        "username": if authenticated { Some(state.web.username()) } else { None },
        // Подсказка для формы входа: действующий логин (admin по умолчанию).
        "suggested_username": state.web.username(),
        // Пароль не меняли: UI показывает предупреждение. Анонимному клиенту это
        // не сообщаем — иначе любой в сети узнаёт, что admin/admin сработает.
        "default_password": authenticated && state.web.is_default_password(),
        // Второй фактор: форма входа рисует второй шаг, «Настройки» — блок TOTP.
        // Факт «включён» не секрет: секрет и резервные коды отсюда не отдаём.
        "totp_enabled": state.web.totp_enabled(),
        // Секрет выдан, код не подтверждён: панель «Настроек» показывает QR,
        // а не «выключено» (иначе состояние сервера и UI расходятся).
        "totp_pending": state.web.totp_pending(),
    }))
    .into_response()
}

#[derive(Debug, Default, serde::Deserialize)]
pub(crate) struct CredentialsRequest {
    #[serde(default)]
    current_password: String,
    #[serde(default)]
    username: String,
    #[serde(default)]
    password: String,
}

/// Смена логина и пароля веб-морды из «Настроек». Требует текущий пароль,
/// новый хранится хешем; сессии не рвутся.
async fn change_credentials(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Json(body): Json<CredentialsRequest>,
) -> Response {
    if !session_only(&state, &headers) {
        return forbidden_session_only();
    }
    let keep = session_cookie_id(&state.web, &headers);
    let web = state.web.clone();
    let current = body.current_password.clone();
    let username = body.username.clone();
    let password = body.password.clone();
    let Some(outcome) = password_work(move || {
        web.change_credentials(&current, &username, &password, keep.as_deref())
    })
    .await
    else {
        return internal_error();
    };
    match outcome {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(CredentialsError::BadCurrent) => (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "текущий пароль неверен", "code": "bad_current_password"})),
        )
            .into_response(),
        Err(CredentialsError::UsernameRequired) => (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "логин не может быть пустым", "code": "username_required"})),
        )
            .into_response(),
        Err(CredentialsError::PasswordTooShort) => (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": format!("пароль короче {} символов", crate::webauth::MIN_PASSWORD_LEN),
                "code": "password_too_short",
            })),
        )
            .into_response(),
        Err(CredentialsError::Storage(error)) => {
            tracing::error!(event = "web_auth.persist_failed", error = %error);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": format!("не удалось сохранить: {error}")})),
            )
                .into_response()
        }
    }
}

/// Действующий API-ключ для машин. Отдаётся только авторизованной сессии или
/// по самому ключу: он и так лежит в конфиге/файле 0600.
async fn get_api_key(State(state): State<ApiState>, headers: HeaderMap) -> Response {
    if !session_only(&state, &headers) {
        return forbidden_session_only();
    }
    let mut response = Json(json!({ "apiKey": state.keys.snapshot_primary() })).into_response();
    response.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        "no-store".parse().unwrap(),
    );
    response
}

/// Перегенерация API-ключа: новый 32-символьный токен пишется в
/// `<state_dir>/api_token` (0600) и действует сразу; старый умирает. Soulbeet и
/// MCP после этого нужно обновить — им вернётся 401.
/// ⛔ Две одновременные ротации (двойной клик, две вкладки) перекрещивались:
/// диск получал один ключ, память — другой, и после рестарта оживал ключ,
/// которого клиент не видел. Ротация целиком — под одним замком.
static ROTATE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn rotate_api_key(State(state): State<ApiState>, headers: HeaderMap) -> Response {
    if !session_only(&state, &headers) {
        return forbidden_session_only();
    }
    let _rotation = ROTATE_LOCK.lock().await;
    let key = uuid::Uuid::new_v4().simple().to_string();
    let path = std::path::Path::new(&state.settings.state_dir).join("api_token");
    // ⛔ Диск и память менялись по очереди: при отказе ВТОРОГО шага они
    // расходились (на диске новый ключ, в памяти старый — и после рестарта
    // оживал никакой). Сначала память, потом диск, при отказе — откат памяти.
    let previous = state.keys.snapshot_primary();
    if let Err(error) = state.keys.set_primary(key.clone()) {
        tracing::error!(event = "api_key.memory_swap_failed", error = %error);
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({
                "error": "не удалось применить ключ",
                "code": "persist_failed",
            })),
        )
            .into_response();
    }
    if let Err(error) = crate::webauth::write_private_file(&path, &key) {
        tracing::error!(event = "api_key.persist_failed", error = %error);
        // Память уже переключена — возвращаем прежний ключ, иначе старые клиенты
        // отвалятся, а новый ключ нигде не сохранён и умрёт с рестартом.
        match previous {
            Some(old) => {
                let _ = state.keys.set_primary(old);
            }
            None => {
                let _ = state.keys.clear_primary();
            }
        }
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({
                "error": "не удалось сохранить ключ — прежний оставлен в силе",
                "code": "persist_failed",
            })),
        )
            .into_response();
    }
    tracing::warn!(event = "api_key.rotated", path = %path.display(), "API-ключ перегенерён");
    let mut response = Json(json!({ "apiKey": key })).into_response();
    response.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        "no-store".parse().unwrap(),
    );
    response
}

/// Read-only «Настройки»: версия, аптайм, логин Soulseek без пароля, пути и
/// состояние API-ключа. Секретов не отдаёт.
async fn api_settings(State(state): State<ApiState>, headers: HeaderMap) -> Response {
    if !authorized(&state, &headers) {
        return unauthorized();
    }
    Json(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "uptime_seconds": state.engine.uptime_seconds(),
        "web_username": state.web.username(),
        // ⛔ Подсказка «пароль ещё admin/admin» — только живому входу в UI.
        // `/api/session` это поле анониму не отдаёт (иначе любой в сети узнаёт,
        // что admin/admin сработает), а здесь его получал КАЖДЫЙ ключ, включая
        // read_only: то есть автоматизация узнавала, что вход открыт.
        "default_password": session_cookie_ok(&state.web, &headers)
            && state.web.is_default_password(),
        "soulseek_username": state.settings.soulseek_username,
        "download_dir": state.settings.download_dir,
        "state_dir": state.settings.state_dir,
        "listen_port": state.settings.listen_port,
        "http_bind": state.settings.http_bind,
        "share_dirs": state.settings.share_dirs,
        // ⛔ Снимок настроек делается на старте: ключ, созданный ротацией,
        // в нём не появлялся, и «Настройки» показывали «ключа нет».
        "api_key_set": state.keys.configured(),
        "machine_keys": state.keys.extra_count(),
    }))
    .into_response()
}

async fn web_login(
    State(state): State<ApiState>,
    // ⛔ Обязательный `ConnectInfo` ломал весь вход там, где роутер собран без
    // `into_make_service_with_connect_info` (тесты, нестандартный адаптер):
    // экстрактор отвечал ошибкой вместо JSON-ответа. Здесь адрес нужен только
    // для счётчика попыток, поэтому он необязателен.
    peer: Option<ConnectInfo<SocketAddr>>,
    secure: Option<axum::Extension<SecureTransport>>,
    _headers: HeaderMap,
    Json(body): Json<WebLoginRequest>,
) -> Response {
    // Вход — только по паролю. Обмена API-ключа на сессию нет: иначе утечка
    // администраторского ключа давала бы cookie, проходящую session-only
    // проверки (смена кредов, показ/ротация ключа).
    let ip = peer.map(|ConnectInfo(peer)| peer.ip());
    let web = state.web.clone();
    let username = body.username.clone();
    let password = body.password.clone();
    let code = body.code.clone();
    let Some(session) =
        password_work(move || web.login(ip, &username, &password, Some(&code))).await
    else {
        return internal_error();
    };
    match session {
        Ok(id) => session_created(id.as_str(), secure.is_some()),
        Err(LoginError::TooManyAttempts(seconds)) => (
            StatusCode::TOO_MANY_REQUESTS,
            [("retry-after", seconds.to_string())],
            Json(json!({
                "error": "слишком много неудачных попыток — подождите",
                "code": "login_throttled",
                "retry_after": seconds,
            })),
        )
            .into_response(),
        // Второй шаг: пароль мог быть верным или нет — ответ один и тот же,
        // поэтому перебор паролей ничего из него не узнаёт.
        Err(LoginError::TotpRequired) => (
            StatusCode::UNAUTHORIZED,
            Json(json!({
                "error": "нужен код приложения-аутентификатора",
                "code": "totp_required",
            })),
        )
            .into_response(),
        Err(LoginError::BadCredentials) => (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "неверный логин или пароль", "code": "bad_credentials"})),
        )
            .into_response(),
    }
}

#[derive(Debug, Default, serde::Deserialize)]
pub(crate) struct TotpCodeRequest {
    #[serde(default)]
    code: String,
}

#[derive(Debug, Default, serde::Deserialize)]
pub(crate) struct TotpInitRequest {
    /// Текущий пароль: украденная cookie не должна поставить второй фактор.
    #[serde(default)]
    current_password: String,
}

fn totp_conflict(message: &str, code: &str) -> Response {
    (
        StatusCode::CONFLICT,
        Json(json!({"error": message, "code": code})),
    )
        .into_response()
}

fn totp_throttled(seconds: u64) -> Response {
    (
        StatusCode::TOO_MANY_REQUESTS,
        [("retry-after", seconds.to_string())],
        Json(json!({
            "error": "слишком много неудачных кодов — подождите",
            "code": "totp_throttled",
            "retry_after": seconds,
        })),
    )
        .into_response()
}

fn totp_bad_current_password() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({
            "error": "текущий пароль неверен",
            "code": "bad_current_password",
        })),
    )
        .into_response()
}

fn totp_bad_code() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({"error": "код не подошёл", "code": "bad_totp_code"})),
    )
        .into_response()
}

fn totp_storage(error: String) -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({"error": error, "code": "totp_storage"})),
    )
        .into_response()
}

/// `POST /api/totp/init` — начать включение второго фактора.
///
/// Возвращает base32-секрет и `otpauth://`-URI (UI рисует из него QR). Секрет
/// больше не показывается: повторный вызов перевыпускает его до подтверждения.
async fn totp_init(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Json(body): Json<TotpInitRequest>,
) -> Response {
    if !session_only(&state, &headers) {
        return forbidden_session_only();
    }
    match state.web.init_totp(&body.current_password) {
        Ok((secret, uri)) => Json(json!({"secret": secret, "uri": uri})).into_response(),
        Err(TotpError::CredentialsRequired) => (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": "сначала смените пароль веб-морды: второй фактор не ставится на admin/admin",
                "code": "credentials_required",
            })),
        )
            .into_response(),
        Err(TotpError::BadPassword) => (
            StatusCode::UNAUTHORIZED,
            Json(json!({
                "error": "текущий пароль неверен",
                "code": "bad_current_password",
            })),
        )
            .into_response(),
        Err(TotpError::AlreadyEnabled) => totp_conflict(
            "второй фактор уже включён",
            "totp_already_enabled",
        ),
        Err(TotpError::NotEnabled) => totp_conflict("второй фактор не включён", "totp_not_enabled"),
        Err(TotpError::BadCode) => totp_bad_code(),
        Err(TotpError::Storage(error)) => totp_storage(error),
    }
}

/// `POST /api/totp/confirm` — подтвердить включение кодом из приложения.
/// Резервные коды показываются здесь и ОДИН раз (на диске — argon2id-хеши).
async fn totp_confirm(
    State(state): State<ApiState>,
    peer: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Json(body): Json<TotpCodeRequest>,
) -> Response {
    if !session_only(&state, &headers) {
        return forbidden_session_only();
    }
    // Перебор кода считается тем же счётчиком и паузой, что перебор пароля.
    let ip = peer.map(|ConnectInfo(peer)| peer.ip());
    if let Some(seconds) = state.web.totp_blocked_for(ip) {
        return totp_throttled(seconds);
    }
    let keep = session_cookie_id(&state.web, &headers);
    let web = state.web.clone();
    let code = body.code.clone();
    let Some(outcome) = password_work(move || {
        web.confirm_totp(&code, crate::webauth::now_seconds(), keep.as_deref())
    })
    .await
    else {
        return internal_error();
    };
    match outcome {
        Ok(codes) => {
            state.web.totp_succeeded(ip);
            Json(json!({"ok": true, "backup_codes": codes})).into_response()
        }
        Err(TotpError::CredentialsRequired) => (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": "нет файла кредов: сначала смените пароль веб-морды",
                "code": "credentials_required",
            })),
        )
            .into_response(),
        Err(TotpError::AlreadyEnabled) => {
            totp_conflict("второй фактор уже подтверждён", "totp_already_enabled")
        }
        Err(TotpError::NotEnabled) => {
            totp_conflict("секрет не выдан: начните включение", "totp_not_enabled")
        }
        Err(TotpError::BadCode) => {
            state.web.totp_failed(ip);
            totp_bad_code()
        }
        Err(TotpError::BadPassword) => totp_bad_current_password(),
        Err(TotpError::Storage(error)) => totp_storage(error),
    }
}

/// `POST /api/totp/disable` — снять второй фактор. Нужен действующий код
/// (TOTP или резервный): одной украденной cookie снятие 2FA недоступно.
async fn totp_disable(
    State(state): State<ApiState>,
    peer: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Json(body): Json<TotpCodeRequest>,
) -> Response {
    if !session_only(&state, &headers) {
        return forbidden_session_only();
    }
    let ip = peer.map(|ConnectInfo(peer)| peer.ip());
    if let Some(seconds) = state.web.totp_blocked_for(ip) {
        return totp_throttled(seconds);
    }
    let keep = session_cookie_id(&state.web, &headers);
    let web = state.web.clone();
    let code = body.code.clone();
    let Some(outcome) = password_work(move || {
        web.disable_totp(&code, crate::webauth::now_seconds(), keep.as_deref())
    })
    .await
    else {
        return internal_error();
    };
    match outcome {
        Ok(()) => {
            state.web.totp_succeeded(ip);
            StatusCode::NO_CONTENT.into_response()
        }
        Err(TotpError::CredentialsRequired) => (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": "нет файла кредов: сначала смените пароль веб-морды",
                "code": "credentials_required",
            })),
        )
            .into_response(),
        Err(TotpError::AlreadyEnabled) => totp_conflict(
            "второй фактор подтверждён — снимайте его кодом",
            "totp_already_enabled",
        ),
        Err(TotpError::NotEnabled) => totp_conflict("второй фактор не включён", "totp_not_enabled"),
        Err(TotpError::BadCode) => {
            state.web.totp_failed(ip);
            totp_bad_code()
        }
        Err(TotpError::BadPassword) => totp_bad_current_password(),
        Err(TotpError::Storage(error)) => totp_storage(error),
    }
}

async fn web_logout(State(state): State<ApiState>, headers: HeaderMap) -> Response {
    // Конец сессии — по всем валидным cookie: дубль имени не должен оставлять
    // живую сессию после выхода.
    for id in session_cookies(&headers) {
        state.web.end_session(&id);
    }
    let mut response = StatusCode::NO_CONTENT.into_response();
    if let Ok(value) = clear_session_cookie().parse() {
        response
            .headers_mut()
            .insert(axum::http::header::SET_COOKIE, value);
    }
    response
}

/// Ворота перед ВСЕМИ /api-роутами, ДО экстракторов: запрос без токена с
/// невалидным JSON обязан получать 401, а не 422/415 от Json-экстрактора
/// (ревью v3, №10: экстракторы axum выполняются раньше тела хендлера,
/// где сидела прежняя проверка).
async fn token_gate(
    keys: KeyStore,
    web: Arc<crate::webauth::WebAuth>,
    req: Request,
    next: Next,
) -> Response {
    if !keys.configured() {
        // ⛔ Комментарий обещал «открыто локальному владельцу», но адрес никто
        // не проверял: контейнер с `http_bind = 0.0.0.0` и без токена отдавал
        // весь API в сеть. Конфиг такой bind отвергает, но вторая линия должна
        // держаться сама. Неизвестный адрес (тесты, нестандартный адаптер) не
        // наказываем — иначе ломается подключение роутера без ConnectInfo.
        if let Some(ConnectInfo(peer)) = req.extensions().get::<ConnectInfo<SocketAddr>>() {
            if !peer.ip().is_loopback() {
                return unauthorized();
            }
        }
        return next.run(req).await;
    }
    let peer = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|info| info.0.ip());
    let access = {
        let headers = req.headers();
        // Сессия проверяется первой: браузер с валидной cookie — администратор,
        // даже если рядом уехал менее полномочный машинный ключ.
        if session_cookie_ok(&web, headers) {
            ApiRole::Administrator
        } else {
            match presented_secret(headers).and_then(|given| keys.role_for(given, peer)) {
                Some(role) => role,
                None => return unauthorized(),
            }
        }
    };
    if access == ApiRole::ReadOnly && !readonly_allows(req.method(), req.uri().path()) {
        return forbidden_readonly();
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

/// Заголовки безопасности на всех ответах: запрет внешних скриптов и фреймов,
/// `no-store` для чувствительных маршрутов. CSP допускает inline-скрипты, потому
/// что вся морда — один встроенный файл без внешних ресурсов.
async fn security_headers(req: Request, next: Next) -> Response {
    const CSP: &str = "default-src 'self'; script-src 'self' 'unsafe-inline'; \
         style-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src 'self'; \
         frame-ancestors 'none'; base-uri 'none'; form-action 'self'";
    let path = req.uri().path().to_owned();
    let mut response = next.run(req).await;
    let headers = response.headers_mut();
    // HSTS: по HTTP браузеры его игнорируют, по HTTPS — запоминают. Заголовок
    // без state, поэтому его получает и голый листенер, и TLS.
    headers.insert(
        "strict-transport-security",
        HeaderValue::from_static("max-age=15552000"),
    );
    headers.insert("content-security-policy", CSP.parse().unwrap());
    headers.insert("x-frame-options", "DENY".parse().unwrap());
    headers.insert("x-content-type-options", "nosniff".parse().unwrap());
    headers.insert("referrer-policy", "no-referrer".parse().unwrap());
    // ⛔ `/api/totp/*` отдаёт секрет и резервные коды — это тот же класс, что
    // пароль и ключ: без явного `no-store` ответ мог осесть в кэше прокси.
    if path.starts_with("/api/session")
        || path.starts_with("/api/login")
        || path.starts_with("/api/credentials")
        || path.starts_with("/api/apikey")
        || path.starts_with("/api/totp")
    {
        headers.insert(
            axum::http::header::CACHE_CONTROL,
            "no-store".parse().unwrap(),
        );
    }
    response
}

fn unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({"error": "требуется вход или токен API", "code": "unauthorized"})),
    )
        .into_response()
}

#[derive(Debug, serde::Deserialize)]
pub(crate) struct UploadQuery {
    username: String,
    filename: String,
    #[serde(default)]
    remove: bool,
}

fn upload_status_fields(
    info: &soulseek_rs::types::UploadInfo,
) -> (&'static str, Option<u32>, Option<&str>) {
    use soulseek_rs::types::UploadStatus;
    match &info.status {
        UploadStatus::Queued(place) => ("queued", Some(*place), None),
        UploadStatus::InProgress => ("in_progress", None, None),
        UploadStatus::Completed => ("completed", None, None),
        UploadStatus::Cancelled => ("cancelled", None, None),
        UploadStatus::Failed(reason) => ("failed", None, Some(reason.as_str())),
    }
}

/// `GET /api/uploads` — кто сейчас качает у нас (и кто ждёт слота).
async fn uploads_list(State(state): State<ApiState>, headers: HeaderMap) -> Response {
    if !authorized(&state, &headers) {
        return unauthorized();
    }
    match state.engine.uploads().await {
        Ok(list) => {
            let uploads: Vec<_> = list
                .iter()
                .map(|info| {
                    let (status, queue_position, error) = upload_status_fields(info);
                    json!({
                        "username": info.username,
                        "filename": info.filename,
                        "size": info.size,
                        "bytes_sent": info.bytes_sent,
                        "status": status,
                        "queue_position": queue_position,
                        "error": error,
                        "speed_bytes_per_sec": info.speed_bytes_per_sec,
                    })
                })
                .collect();
            Json(json!({"uploads": uploads})).into_response()
        }
        Err(error) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": error, "code": "uploads_unavailable", "retryable": true})),
        )
            .into_response(),
    }
}

/// `DELETE /api/uploads?username=&filename=&remove=` — остановить отдачу
/// (`remove=false`) или забыть завершённую запись (`remove=true`).
async fn uploads_cancel(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Query(query): Query<UploadQuery>,
) -> Response {
    if !authorized(&state, &headers) {
        return unauthorized();
    }
    match state
        .engine
        .cancel_upload(query.username.clone(), query.filename.clone(), query.remove)
        .await
    {
        Ok(true) => {
            Json(json!({"cancelled": !query.remove, "removed": query.remove})).into_response()
        }
        Ok(false) => (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "upload not found", "code": "not_found", "retryable": false})),
        )
            .into_response(),
        Err(error) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": error, "code": "uploads_unavailable", "retryable": true})),
        )
            .into_response(),
    }
}

/// `GET /api/metrics` — минимальный Prometheus text экспозишн без зависимостей.
/// Экранирование значения метки Prometheus: `\`, `"` и перевод строки.
///
/// ⛔ `tool` приходит из счётчиков MCP, `reason` — из кода ошибки: кавычка или
/// перевод строки в них ломает exposition-формат, и скрапер отвергает ВЕСЬ
/// ответ, а не одну серию.
fn prometheus_label(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            other => out.push(other),
        }
    }
    out
}

async fn metrics(State(state): State<ApiState>, headers: HeaderMap) -> Response {
    if !authorized(&state, &headers) {
        return unauthorized();
    }
    let downloads = state.engine.state.downloads();
    let diagnostics = state.engine.diagnostics();
    let snapshot = state.engine.stats();
    let mut counts = std::collections::BTreeMap::<String, usize>::new();
    for record in &downloads {
        *counts.entry(record.status.clone()).or_default() += 1;
    }
    let mut text = String::new();
    let mut gauge = |name: &str, value: String| {
        text.push_str(&format!("# TYPE {name} gauge\n{name} {value}\n"));
    };
    gauge(
        "slskrd_uptime_seconds",
        state.engine.uptime_seconds().to_string(),
    );
    gauge(
        "slskrd_active_downloads",
        state.engine.state.active_count().to_string(),
    );
    gauge(
        "slskrd_max_active_downloads",
        state.engine.state.max_active().to_string(),
    );
    gauge(
        "slskrd_pending_downloads",
        state.engine.state.pending_len().to_string(),
    );
    gauge("slskrd_history_total", downloads.len().to_string());
    gauge(
        "slskrd_degraded",
        u8::from(state.engine.persistence_error().is_some()).to_string(),
    );
    gauge(
        "slskrd_threads",
        snapshot["threads"].as_u64().unwrap_or(0).to_string(),
    );
    gauge(
        "slskrd_rss_bytes",
        snapshot["rss_bytes"].as_u64().unwrap_or(0).to_string(),
    );
    gauge(
        "slskrd_active_live_searches",
        diagnostics["search"]["active_live_searches"]
            .as_u64()
            .unwrap_or(0)
            .to_string(),
    );
    gauge(
        "slskrd_search_count_last",
        diagnostics["search"]["last_result_count"]
            .as_u64()
            .unwrap_or(0)
            .to_string(),
    );
    gauge(
        "slskrd_peers_total",
        diagnostics["peers"]["summary"]["total"]
            .as_u64()
            .unwrap_or(0)
            .to_string(),
    );
    gauge(
        "slskrd_peers_banned",
        diagnostics["peers"]["summary"]["banned"]
            .as_u64()
            .unwrap_or(0)
            .to_string(),
    );
    // Счётчики MCP-инструментов: мёртвый инструмент виден как отсутствие
    // серии, а не как «наверное, не пользуются».
    let calls = state.engine.state.mcp_calls();
    if !calls.is_empty() {
        text.push_str("# TYPE slskrd_mcp_tool_calls_total counter\n");
        text.push_str("# TYPE slskrd_mcp_tool_errors_total counter\n");
        for (tool, total, errors, _last) in calls {
            let tool = prometheus_label(&tool);
            text.push_str(&format!(
                "slskrd_mcp_tool_calls_total{{tool=\"{tool}\"}} {total}\n"
            ));
            text.push_str(&format!(
                "slskrd_mcp_tool_errors_total{{tool=\"{tool}\"}} {errors}\n"
            ));
        }
    }
    // Счётчики webhook'ов: «доходит ли событие» — вопрос, на который до сих
    // пор отвечал только журнал приёмника. Пишем напрямую: `gauge`-замыкание
    // держит `&mut text`, а после блока MCP с прямыми push_str оно уже не
    // компилируется (двойное заимствование).
    let (webhook_deliveries, webhook_failures) = state.engine.state.webhooks.counters();
    text.push_str("# TYPE slskrd_webhook_deliveries_total counter\n");
    text.push_str(&format!(
        "slskrd_webhook_deliveries_total {webhook_deliveries}\n"
    ));
    text.push_str("# TYPE slskrd_webhook_failures_total counter\n");
    text.push_str(&format!(
        "slskrd_webhook_failures_total {webhook_failures}\n"
    ));
    text.push_str("# TYPE slskrd_downloads_by_status gauge\n");
    for (status, n) in counts {
        text.push_str(&format!(
            "slskrd_downloads_by_status{{status=\"{}\"}} {n}\n",
            prometheus_label(&status)
        ));
    }
    if let Some(failures) = diagnostics["downloads"]["failures_by_code"].as_object() {
        text.push_str("# TYPE slskrd_download_failures_total counter\n");
        for (reason, n) in failures {
            text.push_str(&format!(
                "slskrd_download_failures_total{{reason=\"{}\"}} {}\n",
                prometheus_label(reason),
                n.as_u64().unwrap_or(0)
            ));
        }
    }
    let counters = [
        (
            "slskrd_downloads_retried_total",
            diagnostics["downloads"]["retries"].as_u64().unwrap_or(0),
        ),
        (
            "slskrd_bytes_downloaded_total",
            diagnostics["downloads"]["bytes_downloaded"]
                .as_u64()
                .unwrap_or(0),
        ),
        (
            "slskrd_session_drops_total",
            diagnostics["session"]["drops"].as_u64().unwrap_or(0),
        ),
        (
            "slskrd_peer_failures_total",
            diagnostics["peers"]["summary"]["failed"]
                .as_u64()
                .unwrap_or(0),
        ),
        (
            "slskrd_peer_corrupt_total",
            diagnostics["peers"]["summary"]["corrupt"]
                .as_u64()
                .unwrap_or(0),
        ),
        (
            "slskrd_peer_bytes_ok_total",
            diagnostics["peers"]["summary"]["bytes_ok"]
                .as_u64()
                .unwrap_or(0),
        ),
    ];
    for (name, value) in counters {
        text.push_str(&format!("# TYPE {name} counter\n{name} {value}\n"));
    }
    (
        [(
            axum::http::header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        text,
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
            // Потеря сессии — это видимость, а не деградация: 503 остаётся за
            // хранилищем (`persistence_error`), здесь только факты.
            "session_drops": state.engine.state.session_drops(),
            "session_loss": state.engine.session_loss(),
            "degraded": persistence_error.is_some(),
            "persistence_error": persistence_error,
            // ⛔ Недоставленные вебхуки жили только в журнале: оператор видел
            // «здоровый» статус, даже когда очередь не переживала рестарт.
            "webhook_outbox": state.engine.state.outbox.durability(),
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
pub(crate) struct DeleteQuery {
    /// Удалить и каталог загрузки (`download_dir/<id>`). По умолчанию ДА:
    /// единственная кнопка в морде должна убирать и запись, и файлы.
    #[serde(default)]
    files: Option<bool>,
}

#[derive(serde::Deserialize)]
pub(crate) struct BatchDeleteRequest {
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
/// Трогать ли файлы при удалении записей.
///
/// ⛔ Единственное разрушающее действие маршрута, поэтому оно требует явного
/// `files: true`: раньше дефолт был `!all`, и `{"ids":[…]}` сносил каталоги.
fn delete_removes_files(request: &BatchDeleteRequest) -> bool {
    request.files.unwrap_or(false)
}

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
    // Читаем флаг ДО того, как `request.ids` будет перемещён в выборку.
    let files = delete_removes_files(&request);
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
    // ⛔ Файлы по умолчанию НЕ трогаем — ни для `all`, ни для списка id.
    // Раньше дефолт был `!all`, то есть `{"ids":[…]}` сносил ещё и каталоги:
    // опечатка в клиенте удаляла данные без единого слова об этом в запросе.
    // Разрушающее действие требует явного `files: true`.
    let mut deleted = Vec::new();
    let mut skipped = Vec::new();
    let mut missing = Vec::new();
    let mut failed = Vec::new();
    let mut files_removed = 0usize;
    let mut persistence_failed = false;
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
                // ⛔ Раньше отказ записи на диск обрывал цикл общим 503, и клиент
                // не узнавал, что первые N записей уже удалены вместе с файлами.
                // Теперь состояние сохранения помечается в ОТЧЁТЕ, а цикл идёт до
                // конца: «сколько сделано» важнее «всё или ничего» — откатить
                // удалённые файлы всё равно нельзя.
                if persistence_failure(&error).is_some() {
                    persistence_failed = true;
                }
                failed.push(json!({"id": id, "error": error}));
                failed.push(json!({"id": id, "error": error}));
            }
        }
    }
    Json(json!({
        "persistence_failed": persistence_failed,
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
            let Some(status) = state.engine.state.download(id).map(|record| record.status) else {
                // ⛔ `state: "unknown"` + `outcome: "already_finished"` с кодом 200
                // говорили клиенту «всё хорошо» про запись, которой нет.
                return (
                    StatusCode::NOT_FOUND,
                    Json(json!({
                        "error": "запись не найдена",
                        "cancelled": id,
                        "code": "not_found",
                        "retryable": false,
                    })),
                )
                    .into_response();
            };
            // ⛔ Исход «всё, кроме cancelled, — уже завершено» врал про идущую
            // загрузку: команда принята, но статус ещё не сменился (переход
            // асинхронный), и клиент получал 200 «already_finished» вместо
            // «отмена запрошена». Терминальные статусы перечислены явно.
            let outcome = match status.as_str() {
                "cancelled" => "cancelled",
                "succeeded" | "failed" => "already_finished",
                _ => "cancel_requested",
            };
            Json(json!({
                "cancelled": id,
                "outcome": outcome,
                "state": status,
                "retryable": false,
            }))
            .into_response()
        }
        Err(error) => {
            if let Some(response) = persistence_failure(&error) {
                return response;
            }
            // ⛔ Спека обещает `404` на неизвестный id (`NotFound`), а не `409`:
            // для клиента это разница между «такой записи нет» и «сейчас нельзя,
            // но запись есть». Найдено аудитом API.
            let (status, code) = if error.contains("не найдена") {
                (StatusCode::NOT_FOUND, "not_found")
            } else {
                (StatusCode::CONFLICT, "not_cancellable")
            };
            (
                status,
                Json(json!({ "error": error, "cancelled": id, "code": code, "retryable": false })),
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
            .download_with_attribs(
                user,
                request.remote_path,
                request.size,
                request.attribs.unwrap_or_default(),
            )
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
            // ⛔ «Кандидатов нет» — постоянный отказ: код 503 с `retryable:false`
            // клиенты, которые смотрят только на код, повторяли бесконечно.
            let status = if code == "no_candidates" {
                StatusCode::NOT_FOUND
            } else {
                StatusCode::SERVICE_UNAVAILABLE
            };
            (
                status,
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
    candidates.sort_by_key(|a| a.created_at);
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
    let lossless = crate::audio::is_lossless(&hit.path);
    (u8::from(lossless), hit.size)
}

/// Отсортировать подряд идущую группу одного трека по качеству.
/// Держать `Vec` — вставка дешёвая: групп в ответе на порядок меньше, чем строк.
fn rank_dedupe_group(group: &mut Vec<SearchHit>, peers: &BTreeMap<String, PeerStats>) {
    // ⛔ `quality_rank` зовёт `is_lossless` по пути — в компараторе это разбор
    // имени O(n log n) раз. Считаем ключ один раз на элемент.
    let mut keyed: Vec<((u8, u64), SearchHit)> = group
        .drain(..)
        .map(|hit| (quality_rank(&hit), hit))
        .collect();
    keyed.sort_by(|a, b| {
        b.0.cmp(&a.0).then(b.1.free_slot.cmp(&a.1.free_slot)).then(
            peer_rank(peers.get(&b.1.user), b.1.speed.unwrap_or(0))
                .total_cmp(&peer_rank(peers.get(&a.1.user), a.1.speed.unwrap_or(0))),
        )
    });
    group.extend(keyed.into_iter().map(|(_, hit)| hit));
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
    match state.engine.search(request.query).await {
        Ok(all) => {
            let peers = state.engine.state.peer_snapshot();
            Json(format_search_response(
                all,
                &peers,
                limit,
                request.dedupe,
                request.lossless_only,
                request.free_slot_only,
            ))
            .into_response()
        }
        Err(error) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": error, "code": "search_failed", "retryable": true })),
        )
            .into_response(),
    }
}

/// Отфильтровать, ранжировать и обрезать хиты поиска. Общая логика для
/// блокирующего `/api/searches` и живого SSE-потока.
fn format_search_response(
    all: Vec<SearchHit>,
    peers: &BTreeMap<String, PeerStats>,
    limit: usize,
    dedupe: bool,
    lossless_only: bool,
    free_slot_only: bool,
) -> serde_json::Value {
    let total_found = all.len();
    let hits: Vec<_> = all
        .into_iter()
        .filter(|hit| !peers.get(&hit.user).is_some_and(|stats| stats.banned))
        .filter(|hit| !free_slot_only || hit.free_slot)
        .filter(|hit| !lossless_only || crate::audio::is_lossless(&hit.path))
        .collect();
    let matched = hits.len();
    // ⛔ Отсев дублей ДО сортировки = выкинутые живые пиры. Прежний
    // порядок (dedupe → sort → truncate) оставлял у трека ПЕРВОГО
    // пришедшего по сети пира, то есть «blind» мог остаться mp3, а все
    // FLAC того же трека отсекались ключом. Отсортированный список идёт
    // группами равных ключей: ранжируем группу и берём лучшего.
    let mut sorted = hits;
    if dedupe {
        // ⛔ `sort_by_key` пересчитывает ключ на каждом сравнении: нормализация
        // пути (разбор имени, регистр) шла O(n log n) раз. Кэшированный вариант
        // считает её один раз на элемент.
        sorted.sort_by_cached_key(|a| track_key(&a.path));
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
            rank_dedupe_group(group, peers);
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
    // ⛔ Комментарий обещал «свободный слот и скорость, затем качество», а
    // качества в компараторе не было: при равных рангах отсечение хвоста
    // могло оставить mp3 вместо FLAC.
    best.sort_by(|a, b| {
        b.free_slot
            .cmp(&a.free_slot)
            .then(
                peer_rank(peers.get(&b.user), b.speed.unwrap_or(0))
                    .total_cmp(&peer_rank(peers.get(&a.user), a.speed.unwrap_or(0))),
            )
            .then(quality_rank(b).cmp(&quality_rank(a)))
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
    json!({
        "results": best,
        "returned": best.len(),
        "matched_after_filters": scanned,
        "matched_before_dedupe": matched,
        "total_found": total_found,
        "truncated": truncated,
    })
}

#[derive(Debug, serde::Deserialize)]
pub(crate) struct SearchStreamQuery {
    #[serde(rename = "query", alias = "searchText", alias = "search_text")]
    pub(crate) query: String,
    #[serde(default)]
    pub(crate) limit: Option<usize>,
    #[serde(default)]
    pub(crate) dedupe: bool,
    #[serde(default)]
    pub(crate) lossless_only: bool,
    #[serde(default)]
    pub(crate) free_slot_only: bool,
    #[serde(default)]
    pub(crate) timeout_seconds: Option<u64>,
}

#[derive(Clone)]
struct SearchStreamParams {
    limit: usize,
    dedupe: bool,
    lossless_only: bool,
    free_slot_only: bool,
}

impl SearchStreamQuery {
    fn params(&self) -> SearchStreamParams {
        SearchStreamParams {
            limit: self
                .limit
                .unwrap_or(DEFAULT_SEARCH_LIMIT)
                .clamp(1, MAX_SEARCH_LIMIT),
            dedupe: self.dedupe,
            lossless_only: self.lossless_only,
            free_slot_only: self.free_slot_only,
        }
    }
}

struct SearchStreamState {
    engine: Arc<Engine>,
    live: engine::LiveSearch,
    params: SearchStreamParams,
    /// (hits, done, has_error) последнего отправленного события.
    last: Option<(usize, bool, bool)>,
    finished: bool,
}

/// Сколько секунд советовать клиенту подождать на 429 (Soulbeet читает
/// заголовок `Retry-After`; без него берёт свои 5 с).
const RETRY_AFTER_SECS: u64 = 5;

/// Добавить `Retry-After` к ответу 429: slskd присылает его, клиент на него
/// опирается при выборе паузы перед повтором.
fn with_retry_after(mut response: Response, secs: u64) -> Response {
    if let Ok(value) = axum::http::HeaderValue::from_str(&secs.to_string()) {
        response.headers_mut().insert("retry-after", value);
    }
    response
}

/// GET /api/searches/stream — живой поиск через Server-Sent Events.
/// События: `results` (частичный снимок, `complete:false`), `done` (финал,
/// `complete:true`) или `error`. Обрыв соединения отменяет поиск.
async fn stream_search(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Query(query): Query<SearchStreamQuery>,
) -> Response {
    if !authorized(&state, &headers) {
        return unauthorized();
    }
    if query.query.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "нужен query" })),
        )
            .into_response();
    }
    if query.timeout_seconds == Some(0) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "timeout_seconds должен быть больше нуля" })),
        )
            .into_response();
    }
    // ⛔ `timeout_seconds` брался как есть: `10^18` делал дедлайн недостижимым,
    // и слот живого поиска (их лимит) оставался занят, пока клиент держал
    // соединение — остальные получали 429. Потолок в 10 минут, как у slskd
    // по умолчанию для поиска.
    let timeout = query
        .timeout_seconds
        .map(|seconds| std::time::Duration::from_secs(seconds.min(600)));
    match state.engine.start_live_search(query.query.clone(), timeout) {
        Ok(live) => {
            let params = query.params();
            stream_live_search_response(state.engine.clone(), params, live).await
        }
        Err(engine::LiveSearchStartError::TooMany { limit }) => with_retry_after(
            (
                StatusCode::TOO_MANY_REQUESTS,
                Json(json!({
                    "error": format!("слишком много одновременных живых поисков (максимум {limit})"),
                    "code": "too_many_live_searches",
                    "limit": limit,
                    "retryable": true
                })),
            )
                .into_response(),
            RETRY_AFTER_SECS,
        ),
        Err(engine::LiveSearchStartError::Unavailable(error)) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": error, "code": "search_failed", "retryable": true })),
        )
            .into_response(),
    }
}

async fn stream_live_search_response(
    engine: Arc<Engine>,
    params: SearchStreamParams,
    live: engine::LiveSearch,
) -> Response {
    let initial = SearchStreamState {
        engine,
        live,
        params,
        last: Some((0, false, false)),
        finished: false,
    };
    let events = stream::unfold(initial, |mut state| async move {
        loop {
            if state.finished {
                return None;
            }
            // ⛔ Снимок клонирует все хиты: сначала спрашиваем только их
            // число, и копируем лишь когда оно изменилось (или поиск завершился).
            let count = state.live.hit_count();
            let done_hint = state.live.is_done();
            // ⛔ Раннер мог упасть, не выставив `done`: тикать «ничего нового»
            // значит никогда не заметить дедлайн и держать слот живых поисков.
            // Пропуск снимка — только пока поиск жив.
            let unchanged = state.last.as_ref().is_some_and(|last| last.0 == count);
            if !done_hint && unchanged && !state.live.expired() {
                tokio::time::sleep(std::time::Duration::from_millis(120)).await;
                continue;
            }
            let (hits, done, error) = state.live.snapshot();
            // ⛔ Раннер поиска мог упасть, не выставив `done`: без абсолютного
            // дедлайна такой стрим висел бы вечно и держал слот живых поисков.
            let error = if !done && error.is_none() && state.live.expired() {
                Some("поиск не уложился в отведённое время".to_owned())
            } else {
                error
            };
            let marker = (hits.len(), done, error.is_some());
            if state.last.as_ref() == Some(&marker) {
                tokio::time::sleep(std::time::Duration::from_millis(120)).await;
                continue;
            }
            state.last = Some(marker);
            if let Some(error) = error {
                state.finished = true;
                let payload = json!({
                    "error": error,
                    "code": "search_failed",
                    "retryable": true,
                    "complete": true,
                });
                return Some((
                    Ok::<_, std::convert::Infallible>(
                        Event::default().event("error").data(payload.to_string()),
                    ),
                    state,
                ));
            }
            let peers = state.engine.state.peer_snapshot();
            let mut payload = format_search_response(
                hits,
                &peers,
                state.params.limit,
                state.params.dedupe,
                state.params.lossless_only,
                state.params.free_slot_only,
            );
            if done {
                payload["complete"] = json!(true);
                state.finished = true;
                return Some((
                    Ok(Event::default().event("done").data(payload.to_string())),
                    state,
                ));
            }
            payload["complete"] = json!(false);
            return Some((
                Ok(Event::default().event("results").data(payload.to_string())),
                state,
            ));
        }
    });
    let sse = Sse::new(events).keep_alive(
        KeepAlive::new()
            .interval(std::time::Duration::from_secs(10))
            .text("keep-alive"),
    );
    let mut response = sse.into_response();
    response.headers_mut().insert(
        "cache-control",
        axum::http::HeaderValue::from_static("no-cache"),
    );
    response.headers_mut().insert(
        "x-accel-buffering",
        axum::http::HeaderValue::from_static("no"),
    );
    response
}

pub use crate::track::track_key;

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
            // ⛔ Любой отказ уходил как 409 `retryable: false`: агент бросал
            // задачу, которую стоило повторить (оборвалась сессия, движок
            // занят). Причины различаем той же функцией, что и в add_download.
            let (code, retryable) = classify_download_error(&error);
            let status = if code == "no_candidates" {
                StatusCode::NOT_FOUND
            } else if retryable {
                StatusCode::SERVICE_UNAVAILABLE
            } else {
                StatusCode::CONFLICT
            };
            return (
                status,
                Json(json!({ "error": error, "code": code, "retryable": retryable })),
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
    // ⛔ `wait_seconds` приходил как есть: полчаса ожидания держали HTTP-запрос
    // (и соединение) открытым, а при переполнении checked_add бюджет молча
    // становился нулевым. Потолок — 10 минут, как у самого slskd по умолчанию.
    let wait_seconds = request.wait_seconds.min(600);
    let deadline = transfer_started
        .checked_add(std::time::Duration::from_secs(wait_seconds))
        .unwrap_or(transfer_started);
    loop {
        // One snapshot: terminal handling and the waiting response must agree.
        let record = state.engine.state.download(&id);
        // ⛔ Запись исчезла (удалена во время ожидания) — это финал, а не
        // «продолжаем ждать»: раньше запрос висел до дедлайна и отвечал
        // `downloading` про загрузку, которой уже нет.
        if record.is_none() {
            return (
                StatusCode::CONFLICT,
                Json(json!({
                    "state": "removed",
                    "id": id,
                    "code": "removed",
                    "retryable": false,
                })),
            )
                .into_response();
        }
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

#[derive(Debug, Default, serde::Deserialize)]
pub(crate) struct McpCallRequest {
    #[serde(default)]
    tool: String,
    /// false — инструмент ответил ошибкой; по этому видно не только «мертвецов»,
    /// но и инструменты, которые зовут и получают отказ.
    #[serde(default = "default_ok")]
    ok: bool,
}

fn default_ok() -> bool {
    true
}

/// `POST /api/mcp/calls` — адаптер отмечает вызов инструмента. Пишется только
/// имя из известного алфавита: ключ карты не должен приходить от клиента
/// произвольной строкой (иначе счётчики — вектор роста памяти).
async fn api_mcp_call(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Json(body): Json<McpCallRequest>,
) -> Response {
    if !authorized(&state, &headers) {
        return unauthorized();
    }
    let tool = body.tool.trim();
    let valid = !tool.is_empty()
        && tool.len() <= 64
        && tool
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    if !valid {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "tool must be 1..64 chars of [A-Za-z0-9_-]"})),
        )
            .into_response();
    }
    state.engine.state.record_mcp_call(tool, body.ok);
    StatusCode::NO_CONTENT.into_response()
}

/// `GET /api/mcp/calls` — сколько раз звали каждый MCP-инструмент. Пустые
/// счётчики у инструмента в `tools/list` и означают «мёртвый».
async fn api_mcp_calls(State(state): State<ApiState>, headers: HeaderMap) -> Response {
    if !authorized(&state, &headers) {
        return unauthorized();
    }
    let rows = state.engine.state.mcp_calls();
    let total: u64 = rows.iter().map(|(_, calls, _, _)| calls).sum();
    let tools: Vec<serde_json::Value> = rows
        .into_iter()
        .map(|(tool, calls, errors, last_at)| {
            json!({"tool": tool, "calls": calls, "errors": errors, "last_at": last_at})
        })
        .collect();
    Json(json!({"tools": tools, "total_calls": total})).into_response()
}

/// `GET /api/webhooks` — что настроено и как доходят доставки.
///
/// ⛔ Раньше единственным следом webhook'а был `warn!` в журнале демона:
/// «событие ушло?» и «приёмник жив?» выяснялись только на его стороне. Теперь
/// последние доставки (URL, исход, HTTP-код, число попыток, время) видны
/// здесь, а счётчики — ещё и в `/api/metrics`.
async fn api_webhooks(State(state): State<ApiState>, headers: HeaderMap) -> Response {
    if !authorized(&state, &headers) {
        return unauthorized();
    }
    let hooks = state.engine.config().webhooks();
    // Пустой фильтр означает «все терминальные исходы» — показываем это
    // явно, чтобы не приходилось помнить значение пустого списка.
    let events = if hooks.events.is_empty() {
        vec![
            "succeeded".to_owned(),
            "failed".to_owned(),
            "cancelled".to_owned(),
        ]
    } else {
        hooks.events.clone()
    };
    let (deliveries_total, failures_total) = state.engine.state.webhooks.counters();
    let rows: Vec<serde_json::Value> = state
        .engine
        .state
        .webhooks
        .entries()
        .into_iter()
        .map(|delivery| {
            let mut value = serde_json::to_value(&delivery).unwrap_or_else(|_| json!({}));
            if let Some(object) = value.as_object_mut() {
                object.insert("at".to_owned(), json!(rfc3339(delivery.at)));
            }
            value
        })
        .collect();
    // ⛔ В URL вебхука обычно зашит секрет канала (Discord, Slack): ключ
    // `read_only` видел полный адрес и мог писать в чужой канал, хотя ему
    // разрешено только читать. Секрет отдаём лишь полному доступу.
    let urls: Vec<String> = if admin_access(&state, &headers) {
        hooks.urls.clone()
    } else {
        hooks.urls.iter().map(|url| mask_webhook_url(url)).collect()
    };
    Json(json!({
        "urls": urls,
        "events": events,
        "attempts": hooks.attempts,
        "token_set": !hooks.token.trim().is_empty(),
        "deliveries_total": deliveries_total,
        "failures_total": failures_total,
        // Сколько событий ждёт и лежит ли это на диске (durable-очередь).
        "outbox": state.engine.state.outbox.durability(),
        "deliveries": rows,
    }))
    .into_response()
}

/// Скрыть секретную часть адреса вебхука: остаётся схема и хост, путь и query
/// вырезаются. `https://discord.com/api/webhooks/123/TOKEN` → `https://discord.com/***`.
fn mask_webhook_url(url: &str) -> String {
    match url.split_once("://") {
        Some((scheme, rest)) => {
            let host = rest.split('/').next().unwrap_or(rest);
            format!("{scheme}://{host}/***")
        }
        None => "***".to_owned(),
    }
}

/// Detailed diagnostics for development: failure codes, peers, retries, search/session state.
async fn api_diagnostics(State(state): State<ApiState>, headers: HeaderMap) -> Response {
    if !authorized(&state, &headers) {
        return unauthorized();
    }
    Json(state.engine.diagnostics()).into_response()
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
            // ⛔ 409 значит «конфликт с текущим состоянием», а сюда попадали и
            // транспортные отказы движка с `retryable: true`. Клиент, который
            // смотрит на статус, получал противоречивый сигнал.
            let status = if retryable {
                StatusCode::SERVICE_UNAVAILABLE
            } else {
                StatusCode::CONFLICT
            };
            (
                status,
                Json(json!({ "error": error, "code": code, "retryable": retryable })),
            )
                .into_response()
        }
    }
}

// ── очередь: приоритеты, пауза, перестановка ───────────────────────────────

#[derive(Debug, serde::Deserialize)]
pub(crate) struct QueuePriorityRequest {
    priority: u8,
}

#[derive(Debug, serde::Deserialize)]
pub(crate) struct QueueReorderRequest {
    ids: Vec<String>,
}

/// `GET /api/queue` — очередь ожидания в порядке FIFO-слоёв приоритета.
async fn list_queue(State(state): State<ApiState>, headers: HeaderMap) -> Response {
    if !authorized(&state, &headers) {
        return unauthorized();
    }
    let pending = state.engine.state.pending_snapshot();
    let pending_len = pending.len();
    let queue: Vec<_> = pending
        .into_iter()
        .enumerate()
        .map(|(position, (id, user, remote_path, size))| {
            let record = state.engine.state.download(&id);
            json!({
                "position": position,
                "id": id,
                "user": record.as_ref().map_or(user.as_str(), |r| r.user.as_str()),
                "remote_path": record.as_ref().map_or(remote_path.as_str(), |r| r.remote_path.as_str()),
                "size": record.as_ref().map_or(size, |r| r.size),
                "priority": record.as_ref().map_or(DEFAULT_PRIORITY, |r| r.priority),
                "status": record.as_ref().map_or("missing", |r| r.status.as_str()),
            })
        })
        .collect();
    Json(json!({
        "queue": queue,
        "pending": pending_len,
        "default_priority": DEFAULT_PRIORITY,
        "max_priority": MAX_PRIORITY,
    }))
    .into_response()
}

/// `POST /api/queue/reorder` — переставить очередь ожидания целиком.
async fn reorder_queue(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Json(request): Json<QueueReorderRequest>,
) -> Response {
    if !authorized(&state, &headers) {
        return unauthorized();
    }
    match state.engine.reorder_queue(&request.ids).await {
        Ok(Ok(order)) => Json(json!({ "ids": order, "pending": order.len() })).into_response(),
        Ok(Err(ReorderError::Length { expected, got })) => (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": format!(
                    "нужен полный список очереди: ожидалось {expected} id, получено {got}"
                ),
                "code": "queue_mismatch",
                "expected": expected,
                "got": got,
                "retryable": false,
            })),
        )
            .into_response(),
        Ok(Err(ReorderError::Duplicate(id))) => (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": format!("id повторяется в списке: {id}"),
                "code": "duplicate_id",
                "id": id,
                "retryable": false,
            })),
        )
            .into_response(),
        Ok(Err(ReorderError::Unknown(id))) => (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": format!("id не в очереди ожидания: {id}"),
                "code": "unknown_id",
                "id": id,
                "retryable": false,
            })),
        )
            .into_response(),
        Err(error) => {
            if let Some(response) = persistence_failure(&error) {
                return response;
            }
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": error, "code": "reorder_failed", "retryable": true })),
            )
                .into_response()
        }
    }
}

/// `POST /api/downloads/:id/pause` — пауза загрузки (очередь или передача).
async fn pause_download(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if !authorized(&state, &headers) {
        return unauthorized();
    }
    match state.engine.pause(id.clone()).await {
        Ok(PauseOutcome::Paused { was_running }) => {
            let bytes = state
                .engine
                .state
                .download(&id)
                .map_or(0, |record| record.bytes_downloaded);
            Json(json!({
                "id": id,
                "status": "paused",
                "was_running": was_running,
                "bytes_downloaded": bytes,
            }))
            .into_response()
        }
        Ok(PauseOutcome::AlreadyPaused) => (
            StatusCode::CONFLICT,
            Json(json!({
                "id": id,
                "error": "загрузка уже на паузе",
                "code": "already_paused",
                "state": "paused",
                "retryable": false,
            })),
        )
            .into_response(),
        Ok(PauseOutcome::AlreadyFinished) => (
            StatusCode::CONFLICT,
            Json(json!({
                "id": id,
                "error": "загрузка уже завершена — ставить на паузу нечего",
                "code": "not_pausable",
                "retryable": false,
            })),
        )
            .into_response(),
        Ok(PauseOutcome::NotFound) => (
            StatusCode::NOT_FOUND,
            Json(json!({
                "id": id,
                "error": "загрузка не найдена",
                "code": "not_found",
                "retryable": false,
            })),
        )
            .into_response(),
        Err(error) => {
            if let Some(response) = persistence_failure(&error) {
                return response;
            }
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(
                    json!({ "error": error, "id": id, "code": "pause_failed", "retryable": true }),
                ),
            )
                .into_response()
        }
    }
}

/// `POST /api/downloads/:id/resume` — вернуть приостановленную загрузку в очередь.
async fn resume_download(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if !authorized(&state, &headers) {
        return unauthorized();
    }
    match state.engine.resume(id.clone()).await {
        Ok(ResumeOutcome::Resumed) => {
            let record = state.engine.state.download(&id);
            Json(json!({
                "id": id,
                "status": "queued",
                "priority": record.as_ref().map(|r| r.priority).unwrap_or(DEFAULT_PRIORITY),
                "pending": state.engine.state.pending_len(),
            }))
            .into_response()
        }
        Ok(ResumeOutcome::NotPaused) => {
            let status = state.engine.state.download(&id).map(|r| r.status);
            (
                StatusCode::CONFLICT,
                Json(json!({
                    "id": id,
                    "error": "возобновить можно только загрузку на паузе",
                    "code": "not_paused",
                    "state": status,
                    "retryable": false,
                })),
            )
                .into_response()
        }
        Ok(ResumeOutcome::NotFound) => (
            StatusCode::NOT_FOUND,
            Json(json!({
                "id": id,
                "error": "загрузка не найдена",
                "code": "not_found",
                "retryable": false,
            })),
        )
            .into_response(),
        Err(error) => {
            if let Some(response) = persistence_failure(&error) {
                return response;
            }
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(
                    json!({ "error": error, "id": id, "code": "resume_failed", "retryable": true }),
                ),
            )
                .into_response()
        }
    }
}

/// `POST /api/downloads/:id/priority` — приоритет очереди 0..=9.
async fn set_download_priority(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(request): Json<QueuePriorityRequest>,
) -> Response {
    if !authorized(&state, &headers) {
        return unauthorized();
    }
    if request.priority > MAX_PRIORITY {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": format!("priority должен быть 0..={MAX_PRIORITY}"),
                "code": "invalid_priority",
                "retryable": false,
            })),
        )
            .into_response();
    }
    match state.engine.set_priority(&id, request.priority).await {
        Ok(PriorityOutcome::Updated(priority)) => {
            Json(json!({ "id": id, "priority": priority })).into_response()
        }
        Ok(PriorityOutcome::NotFound) => (
            StatusCode::NOT_FOUND,
            Json(json!({
                "id": id,
                "error": "загрузка не найдена",
                "code": "not_found",
                "retryable": false,
            })),
        )
            .into_response(),
        Ok(PriorityOutcome::OutOfRange) => (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": format!("priority должен быть 0..={MAX_PRIORITY}"),
                "code": "invalid_priority",
                "retryable": false,
            })),
        )
            .into_response(),
        Err(error) => {
            if let Some(response) = persistence_failure(&error) {
                return response;
            }
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": error, "id": id, "code": "priority_failed", "retryable": true })),
            )
                .into_response()
        }
    }
}

// ── репутация и баны пиров ─────────────────────────────────────────────────

#[derive(Debug, Default, serde::Deserialize)]
pub(crate) struct PeersQuery {
    limit: Option<usize>,
    banned_only: Option<bool>,
}

#[derive(Debug, Default, serde::Deserialize)]
pub(crate) struct BanRequest {
    #[serde(default)]
    reason: Option<String>,
}

fn peer_json(user: &str, stats: &PeerStats) -> serde_json::Value {
    let attempts = stats.succeeded.saturating_add(stats.failed);
    json!({
        "user": user,
        "attempts": stats.attempts,
        "succeeded": stats.succeeded,
        "failed": stats.failed,
        "cancelled": stats.cancelled,
        "corrupt": stats.corrupt,
        "success_rate": (attempts > 0).then_some(stats.succeeded as f64 / attempts as f64),
        "avg_speed_bps": stats.avg_speed_bps,
        "bytes_ok": stats.bytes_ok,
        "last_success_at": stats.last_success_at,
        "last_failure_at": stats.last_failure_at,
        "banned": stats.banned,
        "ban_reason": stats.ban_reason,
        "last_error": stats.last_error,
    })
}

/// `GET /api/peers?limit=&banned_only=` — книга репутации.
async fn list_peers(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Query(query): Query<PeersQuery>,
) -> Response {
    if !authorized(&state, &headers) {
        return unauthorized();
    }
    let all = state.engine.state.peer_snapshot();
    let total = all.len();
    let banned_total = all.values().filter(|stats| stats.banned).count();
    let mut rows: Vec<_> = all
        .into_iter()
        .filter(|(_, stats)| !query.banned_only.unwrap_or(false) || stats.banned)
        .collect();
    rows.sort_by(|(user_a, a), (user_b, b)| {
        b.banned
            .cmp(&a.banned)
            .then(b.attempts.cmp(&a.attempts))
            .then(user_a.cmp(user_b))
    });
    let limit = query.limit.unwrap_or(200).clamp(1, 5000);
    let truncated = rows.len() > limit;
    rows.truncate(limit);
    let returned = rows.len();
    let peers: Vec<_> = rows
        .iter()
        .map(|(user, stats)| peer_json(user, stats))
        .collect();
    Json(json!({
        "peers": peers,
        "returned": returned,
        "total": total,
        "banned": banned_total,
        "truncated": truncated,
    }))
    .into_response()
}

/// `GET /api/peers/:user` — статистика одного пира.
async fn get_peer(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Path(user): Path<String>,
) -> Response {
    if !authorized(&state, &headers) {
        return unauthorized();
    }
    match state.engine.state.peer_stats(&user) {
        Some(stats) => Json(peer_json(&user, &stats)).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({
                "user": user,
                "error": "пир не найден в книге репутации",
                "code": "not_found",
                "retryable": false,
            })),
        )
            .into_response(),
    }
}

/// `POST /api/peers/:user/ban` — забанить пира (статистика сохраняется).
async fn ban_peer(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Path(user): Path<String>,
    Json(request): Json<BanRequest>,
) -> Response {
    if !authorized(&state, &headers) {
        return unauthorized();
    }
    match state
        .engine
        .set_peer_ban(&user, true, request.reason.as_deref())
        .await
    {
        Ok(()) => {
            let stats = state.engine.state.peer_stats(&user).unwrap_or_default();
            Json(json!({ "ok": true, "peer": peer_json(&user, &stats) })).into_response()
        }
        Err(error) => {
            if let Some(response) = persistence_failure(&error) {
                return response;
            }
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({
                    "user": user,
                    "error": error,
                    "code": "peer_ban_failed",
                    "retryable": true,
                })),
            )
                .into_response()
        }
    }
}

/// `DELETE /api/peers/:user/ban` — разбанить пира.
async fn unban_peer(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Path(user): Path<String>,
) -> Response {
    if !authorized(&state, &headers) {
        return unauthorized();
    }
    match state.engine.set_peer_ban(&user, false, None).await {
        Ok(()) => {
            let stats = state.engine.state.peer_stats(&user).unwrap_or_default();
            Json(json!({ "ok": true, "peer": peer_json(&user, &stats) })).into_response()
        }
        Err(error) => {
            if let Some(response) = persistence_failure(&error) {
                return response;
            }
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({
                    "user": user,
                    "error": error,
                    "code": "peer_unban_failed",
                    "retryable": true,
                })),
            )
                .into_response()
        }
    }
}

// ── папки пира (роадмап №2) ────────────────────────────────────────────────

#[derive(Debug, serde::Deserialize)]
pub(crate) struct FolderContentsQuery {
    folder: String,
}

#[derive(Debug, serde::Deserialize)]
pub(crate) struct FolderOrderRequest {
    folder: String,
}

/// Сводка каталога для ответа: сами файлы не входят — полный листинг пира
/// бывает огромным, детали одной папки тянут `/folders/contents`.
fn folder_summary(entry: FolderEntry) -> serde_json::Value {
    json!({
        "name": entry.name,
        "file_count": entry.files.len(),
        // ⛔ Размеры объявляет пир: два файла по 2^63 давали переполнение —
        // паника в debug-сборке на внешнем входе.
        "total_bytes": entry
            .files
            .iter()
            .fold(0u64, |acc, file| acc.saturating_add(file.size)),
    })
}

/// `GET /api/v0/users/:username/browse` — весь листинг пира в форме slskd.
///
/// ⛔ В `docs/compat-matrix.md` стояла измеренная строка про
/// `/api/v0/users/{name}/folders` — маршрута с таким путём в slskd НЕТ (в
/// `UsersController` есть `browse`, `browse/status`, `directory`, `info`,
/// `status`, `endpoint`), а 200 в таблице относился к нашему собственному
/// `/api/users/:name/folders`. Клиент, который читает листинг по API slskd,
/// получал 404 — здесь настоящий маршрут с настоящей формой.
async fn v0_user_browse(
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
    if peer_is_banned(&state, &user) {
        return StatusCode::NOT_FOUND.into_response();
    }
    // ⛔ `engine.browse()` без бюджета ждёт админский `browse_timeout_seconds`
    // (по конфигу он бывает минутами): HTTP-запрос висел дольше любого
    // клиентского таймаута. Тот же потолок, что у `directory` — 20 с.
    match state
        .engine
        .browse_within(user, Some(state.engine.listing_budget()))
        .await
    {
        Ok(folders) => {
            let directories: Vec<_> = folders.iter().map(slskd_directory).collect();
            // ⛔ slskd отвечает не массивом: `slskd_api.users.browse()`
            // разбирает `UserRootDir` — объект с `directories`, `directoryCount`,
            // `lockedDirectories`, `lockedDirectoryCount`. Голый массив ронял
            // клиента на чтении `response["directories"]`.
            Json(json!({
                "directories": directories,
                "directoryCount": folders.len(),
                "lockedDirectories": [],
                "lockedDirectoryCount": 0,
            }))
            .into_response()
        }
        Err(error) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "error": error,
                "code": "browse_failed",
                "retryable": true,
            })),
        )
            .into_response(),
    }
}

/// `GET /api/v0/users/:username/browse/status` — как slskd: `404`, если
/// просмотра сейчас нет. Прогресс не отслеживаем, поэтому 404 — честный ответ,
/// а не «0% навсегда».
async fn v0_browse_status(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Path(_user): Path<String>,
) -> Response {
    if !authorized(&state, &headers) {
        return unauthorized();
    }
    StatusCode::NOT_FOUND.into_response()
}

/// `GET /api/users/:name/folders` — ВСЕ каталоги расшаренного листинга пира
/// (полное дерево, которое возвращает browse, а не только верхний уровень):
/// имена папок, число файлов и суммарный объём, без файлов.
/// Забанен ли пир: у slskd чёрный список означает `404` на любой запрос пира.
/// Проверка живёт в одном месте, иначе v1-маршруты её забывают (так и было:
/// `/api/users/:name/folders` шёл в сеть к забаненному пиру).
fn peer_is_banned(state: &ApiState, user: &str) -> bool {
    state
        .engine
        .state
        .peer_stats(user)
        .is_some_and(|stats| stats.banned)
}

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
    if peer_is_banned(&state, &user) {
        return StatusCode::NOT_FOUND.into_response();
    }
    // Бюджет тот же, что у HTTP-каталога: админский таймаут — про ожидание
    // в движке, а не про то, сколько клиент готов держать запрос.
    match state
        .engine
        .browse_within(user.clone(), Some(state.engine.listing_budget()))
        .await
    {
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
    if peer_is_banned(&state, &user) {
        return StatusCode::NOT_FOUND.into_response();
    }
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
    if peer_is_banned(&state, &user) {
        return StatusCode::NOT_FOUND.into_response();
    }
    match state.engine.download_folder(user.clone(), folder).await {
        Ok(order) => folder_order_response(user, order),
        Err(error) => {
            // ⛔ Сбой записи состояния — не «повтори»: повтор создаёт дубли
            // загрузок при неопределённом durable-состоянии.
            if let Some(response) = persistence_failure(&error) {
                return response;
            }
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"error": error, "code": "folder_order_failed", "retryable": true})),
            )
                .into_response()
        }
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
    // ⛔ Условие было «оба нуля»: пир, отказавший по ВСЕМ файлам (failed ==
    // audio_files), получал 400 `no_audio_files` с `retryable: false`, и агент
    // навсегда отказывался от папки, хотя повтор через минуту мог сработать.
    // «Нет аудио» и «всё отказало» — разные исходы.
    if ordered == 0 && already_active == 0 && audio_files == 0 {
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
    // ⛔ Аудио есть, но ни одна передача не встала: это ПОВТОРИМЫЙ отказ (пир
    // отказал, сеть моргнула), а не «папка пуста». Отдельный код и 503.
    if ordered == 0 && already_active == 0 && audio_files > 0 {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "error": format!("пир не принял ни одного файла из «{folder}»"),
                "code": "folder_order_failed",
                "retryable": true,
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
mod review_part1_tests {
    use super::*;

    /// ⛔ `tool` и `reason` подставлялись в метку как есть: кавычка или перевод
    /// строки ломают exposition-формат, и Prometheus отвергает ВЕСЬ ответ.
    #[test]
    fn prometheus_labels_are_escaped() {
        assert_eq!(prometheus_label("plain"), "plain");
        assert_eq!(prometheus_label(r#"a"b"#), r#"a\"b"#);
        assert_eq!(prometheus_label(r"a\b"), r"a\\b");
        assert_eq!(prometheus_label("a\nb"), r"a\nb");
    }

    /// ⛔ Роль `read_only` не могла открыть каталог пира через v0: маршрут POST,
    /// и таблица разрешений его не знала — 403 там, где v1-GET разрешён.
    #[test]
    fn readonly_may_read_peer_directory_through_v0() {
        assert!(readonly_allows(
            &Method::POST,
            "/api/v0/users/someone/directory"
        ));
        assert!(!readonly_allows(&Method::POST, "/api/v0/users/someone/ban"));
        assert!(!readonly_allows(
            &Method::POST,
            "/api/v0/transfers/downloads/all/completed"
        ));
    }
}

#[cfg(test)]
mod session_cookie_tests {
    use super::*;

    /// `Secure` только на TLS-листенере: на голом HTTP такой атрибут не даёт
    /// браузеру сохранить cookie, и вход превращается в петлю.
    #[test]
    fn the_session_cookie_is_secure_only_over_tls() {
        let plain = set_session_cookie("abc", false);
        assert!(!plain.contains("Secure"), "{plain}");
        assert!(plain.contains("HttpOnly"), "{plain}");
        assert!(plain.contains("SameSite=Strict"), "{plain}");
        let tls = set_session_cookie("abc", true);
        assert!(tls.contains("; Secure;"), "{tls}");
        assert!(tls.contains("Max-Age="), "{tls}");
    }

    /// Дубли имени: валидная сессия должна находиться, даже если первая одноимённая
    /// cookie подложена.
    #[test]
    fn a_bogus_cookie_does_not_shadow_a_valid_one() {
        let web = crate::webauth::WebAuth::in_memory_default();
        let id = web.login(None, "admin", "admin", None).unwrap();
        let mut headers = HeaderMap::new();
        headers.append(
            "cookie",
            axum::http::HeaderValue::from_str(&format!("{}={id}", crate::webauth::SESSION_COOKIE))
                .unwrap(),
        );
        headers.append(
            "cookie",
            axum::http::HeaderValue::from_str(&format!(
                "{}=bogus; other=1",
                crate::webauth::SESSION_COOKIE
            ))
            .unwrap(),
        );
        // Подложенная первой «bogus» не должна скрыть настоящую.
        assert!(session_cookie_ok(&web, &headers));
        let mut reversed = HeaderMap::new();
        reversed.append(
            "cookie",
            axum::http::HeaderValue::from_str(&format!(
                "{}=bogus; other=1",
                crate::webauth::SESSION_COOKIE
            ))
            .unwrap(),
        );
        reversed.append(
            "cookie",
            axum::http::HeaderValue::from_str(&format!("{}={id}", crate::webauth::SESSION_COOKIE))
                .unwrap(),
        );
        assert!(session_cookie_ok(&web, &reversed));
        assert_eq!(
            session_cookie_id(&web, &headers).as_deref(),
            Some(id.as_str())
        );
    }
}

#[cfg(test)]
mod folder_order_response_tests {
    use super::*;

    fn order(ordered: usize, already_active: usize, failed: usize) -> FolderOrder {
        order_with_audio(ordered, already_active, failed, 2)
    }

    fn order_with_audio(
        ordered: usize,
        already_active: usize,
        failed: usize,
        audio_files: usize,
    ) -> FolderOrder {
        FolderOrder {
            folder: "music\\\\Korn".into(),
            total_files: 4,
            audio_files,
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

    /// Папка без аудио — постоянный отказ: повтора не будет.
    #[tokio::test]
    async fn empty_folder_is_non_retryable_no_audio_files() {
        let response = folder_order_response("peer".into(), order_with_audio(0, 0, 0, 0));
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = body(response).await;
        assert_eq!(body["code"], "no_audio_files");
        assert_eq!(body["retryable"], false);
    }

    /// ⛔ Здесь была ошибка, закреплённая тестом: папка С аудио, по которому пир
    /// отказал всем файлам, классифицировалась как «нет аудиофайлов» с
    /// `retryable: false` — агент навсегда отказывался от папки, хотя повтор
    /// через минуту мог сработать. Теперь это повторимый 503.
    #[tokio::test]
    async fn all_files_refused_is_retryable_folder_order_failed() {
        let response = folder_order_response("peer".into(), order(0, 0, 2));
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = body(response).await;
        assert_eq!(body["code"], "folder_order_failed");
        assert_eq!(body["retryable"], true);
        assert_eq!(body["audio_files"], 2);
        assert_eq!(body["failed"], 2);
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
// ── slskd-совместимый API (`/api/v0`) ──────────────────────────────────────
//
// Клиенты «под slskd» (Soulbeet и другие) ходят сюда и авторизуются тем же
// `X-API-Key`, что и наш `/api/*`: ключ один, проверка одна (`credential_ok`),
// иначе два места разъедутся.
//
// ⛔ Экранный формат — контракт с ЧУЖИМ кодом. Точные имена полей и статусы
// сверены с `lib/soulbeet/src/slskd/{client.rs,models.rs}` и
// `lib/shared/src/slskd.rs` (Soulbeet): поиск читается ТОЛЬКО после
// `GET searches/{id}/responses`, состояния передач — флаги через запятую,
// `/position` — голое число, батч повторно с тем же id — 409.
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Тело запроса `/api/v0/*`: ключи регистронезависимы, как у slskd.
///
/// ASP.NET Core (slskd) биндит JSON без учёта регистра, поэтому .NET-клиенты
/// (Tubifarry и другие) шлют `{"SearchText":…}`, `{"Filename":…}`, `{"Files":…}`
/// и ждут успеха. `serde` сравнивает имена точно, и такой запрос получал 400.
/// Экстрактор читает тело как `Value`, приводит ключи к camelCase на всех
/// уровнях и только потом десериализует в целевой тип. Наш `/api/*` остаётся
/// строгим: там по-прежнему обычный `Json`.
pub(crate) struct SlskdJson<T>(pub T);

#[axum::async_trait]
impl<S, T> FromRequest<S> for SlskdJson<T>
where
    T: serde::de::DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = Response;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        // ⛔ Тело разбиралось как JSON при ЛЮБОМ типе содержимого: `text/plain`
        // — простой запрос, он проходит без CORS-preflight, и чужая страница
        // могла слать демону JSON-команды. Требуем `application/json`, как
        // настоящий slskd: иначе 415 с JSON-телом.
        let content_type = req
            .headers()
            .get(axum::http::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        if !content_type.starts_with("application/json") {
            return Err((
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                Json(json!({
                    "error": "нужен Content-Type: application/json",
                    "code": "unsupported_media_type",
                })),
            )
                .into_response());
        }
        // ⛔ `Bytes` (как и `Json`) применяет `DefaultBodyLimit` (2 МиБ).
        // Чтение тела без лимита было бы OOM демона на одном запросе.
        let bytes = axum::body::Bytes::from_request(req, state)
            .await
            .map_err(|rejection| rejection.into_response())?;
        // Мусор в теле — 400 с JSON-ошибкой, а не паника и не пустой 422.
        let value: serde_json::Value = serde_json::from_slice(&bytes)
            .map_err(|error| invalid_body(&format!("тело не JSON: {error}")))?;
        serde_json::from_value(camelize_keys(value))
            .map(SlskdJson)
            .map_err(|error| invalid_body(&format!("тело не соответствует схеме: {error}")))
    }
}

fn invalid_body(message: &str) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({ "error": message, "code": "invalid_json" })),
    )
        .into_response()
}

/// `SearchText` → `searchText`. Опускается только первая ASCII-заглавная
/// буква: полный нижний регистр превратил бы `apiKey` в `apikey` и сломал
/// поля, которые у slskd тоже camelCase.
fn camel_key(key: &str) -> String {
    let mut chars = key.chars();
    match chars.next() {
        Some(first) if first.is_ascii_uppercase() => {
            let mut out = String::with_capacity(key.len());
            out.push(first.to_ascii_lowercase());
            out.push_str(chars.as_str());
            out
        }
        _ => key.to_owned(),
    }
}

/// Рекурсивно приводит ключи объектов к camelCase (объекты и массивы
/// объектов — `[{Filename,…}]`, `{"Options":{"Destination":…}}`). Если пришли
/// ОБА написания, побеждает точный camelCase: он был валиден и раньше и не
/// должен затираться «угаданным» PascalCase.
fn camelize_keys(value: serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(map) => {
            let mut exact = serde_json::Map::with_capacity(map.len());
            let mut loose = serde_json::Map::new();
            for (key, value) in map {
                let value = camelize_keys(value);
                let normalized = camel_key(&key);
                if normalized == key {
                    exact.insert(normalized, value);
                } else {
                    loose.entry(normalized).or_insert(value);
                }
            }
            for (key, value) in loose {
                exact.entry(key).or_insert(value);
            }
            serde_json::Value::Object(exact)
        }
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.into_iter().map(camelize_keys).collect())
        }
        other => other,
    }
}

/// Сколько держать завершённый поиск, если клиент его так и не удалил.
const SEARCH_RETENTION: Duration = Duration::from_secs(30 * 60);
/// Сколько поисков держать одновременно (защита от роста памяти).
const MAX_SEARCHES: usize = 64;

/// Потолок клиентского `searchTimeout` (мс). slskd ждёт 15-60 с; больше — это
/// не «искать дольше», а дольше держать единственный permit поиска.
const MAX_SEARCH_TIMEOUT_MS: u64 = 60_000;
/// Предел записей батчей, помним последние.
const MAX_BATCHES: usize = 256;

/// Потолок файлов в одном заказе. Тело в 2 МиБ без потолка превращалось в сотни
/// тысяч записей: они раздувают `state.json`, ответ и очередь, а клиенту это не
/// нужно — альбом это десятки файлов, крупная игра — сотни. Найдено аудитом API.
const MAX_BATCH_FILES: usize = 1000;

/// `Some(ответ)` — заказ больше потолка; `None` — можно принимать.
fn batch_size_rejection(count: usize) -> Option<Response> {
    if count <= MAX_BATCH_FILES {
        return None;
    }
    Some(
        (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": format!("в заказе {count} файлов, потолок — {MAX_BATCH_FILES}: разбейте на части"),
                "code": "batch_too_large",
                "limit": MAX_BATCH_FILES,
            })),
        )
            .into_response(),
    )
}
/// Предел числа файлов в ответе поиска: 20k уже мегабайты JSON.
const MAX_SEARCH_FILES: usize = 20_000;

/// Состояние слоя. Живёт в `Arc` рядом с движком.
pub(crate) struct V0State {
    searches: Mutex<HashMap<String, Arc<SearchEntry>>>,
    /// ⛔ `Engine::search` синхронный и занимает единственный воркер: два
    /// параллельных поиска не «ускорят», а выстроят очередь. Пропуск — один.
    search_gate: tokio::sync::Semaphore,
    batches: Mutex<HashMap<String, BatchSlot>>,
    session_id: String,
}

pub(crate) fn new_v0_state() -> Arc<V0State> {
    Arc::new(V0State {
        searches: Mutex::new(HashMap::new()),
        search_gate: tokio::sync::Semaphore::new(1),
        batches: Mutex::new(HashMap::new()),
        session_id: uuid::Uuid::new_v4().to_string(),
    })
}

/// Запись батча: пока оформляется — `done: None` (повтор с тем же id → 409),
/// после — список `(filename, download_id)`. `created` нужен для вытеснения
/// самых старых и для TTL: брошенный клиентом батч не должен держать id вечно.
struct BatchSlot {
    created: u64,
    done: Option<Vec<(String, String)>>,
}

impl BatchSlot {
    fn is_done(&self) -> bool {
        self.done.is_some()
    }
}

struct SearchEntry {
    id: String,
    text: String,
    created: u64,
    started: u64,
    cancelled: std::sync::Arc<AtomicBool>,
    progress: Mutex<SearchProgress>,
}

enum SearchProgress {
    Running,
    Done {
        state: &'static str,
        responses: Vec<SlskdSearchResponse>,
        /// ⛔ Считать `unix_now()` в `status()` нельзя: каждый опрос отдавал
        /// новое `endedAt`, и клиент видел «поиск всё ещё заканчивается».
        ended: u64,
    },
}

impl SearchEntry {
    fn new(id: String, text: String) -> Self {
        let now = unix_now();
        Self {
            id,
            text,
            created: now,
            started: now,
            cancelled: std::sync::Arc::new(AtomicBool::new(false)),
            progress: Mutex::new(SearchProgress::Running),
        }
    }

    fn finish(&self, state: &'static str, responses: Vec<SlskdSearchResponse>) {
        let mut progress = self.progress.lock().unwrap_or_else(|p| p.into_inner());
        *progress = SearchProgress::Done {
            state,
            responses,
            ended: unix_now(),
        };
    }

    fn status(&self) -> SlskdSearch {
        let progress = self.progress.lock().unwrap_or_else(|p| p.into_inner());
        match &*progress {
            SearchProgress::Running => SlskdSearch {
                id: self.id.clone(),
                search_text: self.text.clone(),
                state: "InProgress".to_owned(),
                is_complete: false,
                response_count: 0,
                file_count: 0,
                created_at: rfc3339(self.created),
                started_at: rfc3339(self.started),
                ended_at: None,
                responses: Vec::new(),
            },
            SearchProgress::Done {
                state,
                responses,
                ended,
            } => SlskdSearch {
                id: self.id.clone(),
                search_text: self.text.clone(),
                state: (*state).to_owned(),
                is_complete: true,
                response_count: responses.len() as u32,
                file_count: responses.iter().map(|r| r.files.len() as u64).sum(),
                created_at: rfc3339(self.created),
                started_at: rfc3339(self.started),
                ended_at: Some(rfc3339(*ended)),
                responses: Vec::new(),
            },
        }
    }

    fn responses(&self) -> Vec<SlskdSearchResponse> {
        match &*self.progress.lock().unwrap_or_else(|p| p.into_inner()) {
            SearchProgress::Done { responses, .. } => responses.clone(),
            SearchProgress::Running => Vec::new(),
        }
    }

    fn is_running(&self) -> bool {
        matches!(
            &*self.progress.lock().unwrap_or_else(|p| p.into_inner()),
            SearchProgress::Running
        )
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

/// RFC3339 в UTC: slskd отдаёт ISO-8601, а клиент хранит строку как есть.
pub(crate) fn rfc3339(seconds: u64) -> String {
    let days = (seconds / 86_400) as i64;
    let rest = seconds % 86_400;
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60
    )
}

/// Дни от эпохи → (год, месяц, день). Алгоритм Hinnant, без зависимостей.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if month <= 2 { year + 1 } else { year }, month, day)
}

fn extension_of(path: &str) -> String {
    path.rsplit(['\\', '/'])
        .next()
        .unwrap_or(path)
        .rsplit_once('.')
        .map(|(_, extension)| extension.to_ascii_lowercase())
        .unwrap_or_default()
}

/// Сгруппировать плоские хиты движка в ответы пиров, как их ждёт slskd-клиент.
///
/// Аудио-атрибуты (`bitRate/length/sampleRate/bitDepth/isVariableBitRate`)
/// приходят из `File::attribs` ответа пира; отсутствующие — null/false.
pub(crate) fn group_search_responses(
    hits: Vec<SearchHit>,
    locked_peers: Vec<SearchLockedPeer>,
    min_upload_speed: u32,
) -> Vec<SlskdSearchResponse> {
    // ⛔ Потолок в 20k файлов заполнялся ДО фильтра по скорости: медленные
    // пиры, ответившие первыми, съедали лимит, и быстрые в ответ не попадали
    // вовсе. Скорость пира считаем один раз, до группировки.
    let peer_speed: HashMap<String, u64> = {
        let mut map: HashMap<String, u64> = HashMap::new();
        for hit in &hits {
            let entry = map.entry(hit.user.clone()).or_insert(0);
            *entry = (*entry).max(hit.speed.unwrap_or(0));
        }
        map
    };
    let mut order: Vec<String> = Vec::new();
    let mut grouped: HashMap<String, Vec<SearchHit>> = HashMap::new();
    let mut total = 0usize;
    for hit in hits {
        if total >= MAX_SEARCH_FILES {
            break;
        }
        if min_upload_speed > 0
            && peer_speed.get(&hit.user).copied().unwrap_or(0) < u64::from(min_upload_speed)
        {
            continue;
        }
        if !grouped.contains_key(&hit.user) {
            order.push(hit.user.clone());
        }
        grouped.entry(hit.user.clone()).or_default().push(hit);
        total += 1;
    }
    let mut responses: Vec<SlskdSearchResponse> = order
        .into_iter()
        .filter_map(|user| {
            let hits = grouped.remove(&user)?;
            let has_free_upload_slot = hits.iter().any(|hit| hit.free_slot);
            let speed = hits
                .iter()
                .filter_map(|hit| hit.speed)
                .max()
                .unwrap_or(0)
                .min(i32::MAX as u64);
            if min_upload_speed > 0 && speed < u64::from(min_upload_speed) {
                // slskd отбрасывает пиров ниже порога; раньше параметр
                // принимался и молча игнорировался.
                return None;
            }
            let queue_length = hits.iter().map(|hit| hit.queue_length).max().unwrap_or(0);
            let locked_file_count = hits
                .iter()
                .map(|hit| hit.locked_file_count)
                .max()
                .unwrap_or(0);
            let files = hits
                .into_iter()
                .map(|hit| SlskdSearchFile {
                    extension: extension_of(&hit.path),
                    filename: hit.path,
                    size: hit.size,
                    bit_rate: hit.attribs.bitrate,
                    length: hit.attribs.duration,
                    sample_rate: hit.attribs.sample_rate,
                    bit_depth: hit.attribs.bit_depth,
                    is_variable_bit_rate: hit.attribs.vbr.unwrap_or(false),
                })
                .collect();
            Some(SlskdSearchResponse {
                username: user,
                files,
                has_free_upload_slot,
                upload_speed: speed as i32,
                // Один пир может прислать несколько ответов поиска; очередь
                // и число закрытых файлов у них — свойства ответа, поэтому
                // при склейке в один ответ пира берём максимум, а не сумму.
                queue_length: i64::from(queue_length),
                locked_file_count,
            })
        })
        .collect();
    // Пиры, ответившие только закрытыми файлами: в обычных хиты их нет,
    // но slskd отдаёт их ответ с пустым `files` и `lockedFileCount > 0` —
    // по нему Soulbeet показывает «N locked files» вместо тишины.
    for peer in locked_peers {
        let speed = peer.speed.unwrap_or(0).min(i32::MAX as u64);
        if min_upload_speed > 0 && speed < u64::from(min_upload_speed) {
            continue;
        }
        if responses.iter().any(|r| r.username == peer.user) {
            continue;
        }
        responses.push(SlskdSearchResponse {
            username: peer.user,
            files: Vec::new(),
            has_free_upload_slot: peer.free_slot,
            upload_speed: speed as i32,
            queue_length: i64::from(peer.queue_length),
            locked_file_count: peer.locked_file_count,
        });
    }
    responses
}

fn record_size(record: &DownloadRecord) -> u64 {
    if record.size > 0 {
        record.size
    } else {
        record.expected_size
    }
}

/// Проекция записи движка в transfer-документ slskd.
pub(crate) fn slskd_transfer(record: &DownloadRecord, now: u64) -> SlskdTransferFile {
    let size = record_size(record);
    let terminal = matches!(record.status.as_str(), "succeeded" | "failed" | "cancelled");
    let percent = if size > 0 {
        (record.bytes_downloaded as f64 / size as f64 * 100.0).clamp(0.0, 100.0)
    } else {
        0.0
    };
    SlskdTransferFile {
        id: record.id.clone(),
        batch_id: record.batch_id.clone(),
        username: record.user.clone(),
        direction: "Download",
        filename: record.remote_path.clone(),
        size: size.min(i64::MAX as u64) as i64,
        state: slskrd::state::slskd_state_name(&record.status, record.queue_position.is_some())
            .to_owned(),
        requested_at: rfc3339(record.created_at),
        enqueued_at: Some(rfc3339(record.created_at)),
        // ⛔ Оба времени брались из `created_at` и «сейчас»: клиент считал
        // длительность от постановки в очередь, а у завершённой передачи
        // `endedAt` уезжал с каждым опросом. Теперь — реальные метки перехода
        // (`mark_started`/`mark_finished` в `state.rs`), со старым поведением
        // как фолбэком для записей из истории, где метки ещё нет.
        started_at: record
            .started_at
            .map(rfc3339)
            .or_else(|| record.started().then(|| rfc3339(record.created_at))),
        // `endedAt` обязателен для терминальных состояний: иначе клиент считает
        // провал «ждущим повтора» и держит строку в Queued 30 с.
        // ⛔ Фолбэк на «сейчас» у записей из старой истории означал, что
        // `endedAt` у них всё равно уезжает с каждым опросом — ровно тот
        // дефект, который правка закрывает для новых. Для старых записей
        // честнее стабильное время постановки.
        ended_at: record
            .finished_at
            .map(rfc3339)
            .or_else(|| terminal.then(|| rfc3339(record.created_at.min(now)))),
        bytes_transferred: record.bytes_downloaded.min(i64::MAX as u64) as i64,
        average_speed: 0.0,
        elapsed_time: None,
        percent_complete: percent,
        remaining_time: None,
        exception: record.error.clone(),
        attempts: 1,
        // ⛔ Позиция в очереди пира всегда была `None`, хотя движок её хранит:
        // клиент не видел, сколько ещё ждать. `None` остаётся только когда
        // позиции нет (передача уже идёт).
        place_in_queue: record.queue_position,
        removed: false,
    }
}

fn remote_directory(path: &str) -> String {
    path.rsplit_once(['\\', '/'])
        .map(|(directory, _)| directory.to_owned())
        .unwrap_or_default()
}

/// Сгруппировать записи по пиру и каталогу (slskd: `{username, directories}`).
pub(crate) fn group_transfers(records: &[DownloadRecord], now: u64) -> Vec<SlskdTransferGroup> {
    let mut users: Vec<String> = Vec::new();
    let mut by_user: HashMap<String, Vec<SlskdTransferFile>> = HashMap::new();
    for record in records {
        if !by_user.contains_key(&record.user) {
            users.push(record.user.clone());
        }
        by_user
            .entry(record.user.clone())
            .or_default()
            .push(slskd_transfer(record, now));
    }
    users
        .into_iter()
        .filter_map(|user| {
            let files = by_user.remove(&user)?;
            let mut directories: Vec<SlskdTransferDirectory> = Vec::new();
            for file in files {
                let directory = remote_directory(&file.filename);
                match directories
                    .iter_mut()
                    .find(|existing| existing.directory == directory)
                {
                    Some(existing) => existing.files.push(file),
                    None => directories.push(SlskdTransferDirectory {
                        directory,
                        files: vec![file],
                    }),
                }
            }
            Some(SlskdTransferGroup {
                username: user,
                directories,
            })
        })
        .collect()
}

/// Сколько помнить id батча. slskd держит записи до перезапуска, но у нас
/// идемпотентность — защита от повторной закачки, а не вечный журнал: через
/// сутки повтор с тем же id уже не должен считаться дублем.
const BATCH_RETENTION: u64 = 24 * 60 * 60;

/// Зарезервировать id батча. `false` — такой батч уже принят (клиент повторил
/// запрос, потеряв ответ): по контракту slskd это 409, а не вторая закачка.
///
/// ⛔ Лимит действует ЖЁСТКО: если вытеснить нечего (все слоты `Running`),
/// резервирование отказывает, а не вставляет сверх `MAX_BATCHES` (найдено
/// ревью Qwen и ChatGPT независимо).
fn reserve_batch(state: &V0State, id: &str) -> Result<(), &'static str> {
    let mut batches = state.batches.lock().unwrap_or_else(|p| p.into_inner());
    let now = unix_now();
    // ⛔ TTL чистился ПОСЛЕ проверки на дубль: id старше BATCH_RETENTION
    // продолжал отвечать 409 «batch already exists», хотя контракт обещает,
    // что брошенный батч освобождает id через сутки.
    batches.retain(|_, slot| now.saturating_sub(slot.created) < BATCH_RETENTION);
    if batches.contains_key(id) {
        return Err("batch_exists");
    }
    while batches.len() >= MAX_BATCHES {
        let oldest_done = batches
            .iter()
            .filter(|(_, slot)| slot.is_done())
            .min_by_key(|(_, slot)| slot.created)
            .map(|(id, _)| id.clone());
        match oldest_done {
            Some(oldest) => {
                batches.remove(&oldest);
            }
            // Вытеснять нечего (все ещё выполняются) — отказ вместо обхода лимита.
            None => return Err("batch_registry_full"),
        }
    }
    batches.insert(
        id.to_owned(),
        BatchSlot {
            created: now,
            done: None,
        },
    );
    Ok(())
}

fn finish_batch(state: &V0State, id: &str, transfers: Vec<(String, String)>) {
    let mut batches = state.batches.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(slot) = batches.get_mut(id) {
        slot.done = Some(transfers);
        return;
    }
    batches.insert(
        id.to_owned(),
        BatchSlot {
            created: unix_now(),
            done: Some(transfers),
        },
    );
}

/// Забыть резервирование, если батч так и не оформился (паника, обрыв
/// соединения, ранний выход): иначе id остаётся занятым до TTL, и любой повтор
/// получает 409 при пустой истории передач.
fn abandon_batch(state: &V0State, id: &str) {
    let mut batches = state.batches.lock().unwrap_or_else(|p| p.into_inner());
    if batches.get(id).is_some_and(|slot| !slot.is_done()) {
        batches.remove(id);
    }
}

/// Снимает незавершённое резервирование при любом раннем выходе обработчика.
struct BatchGuard {
    state: Arc<V0State>,
    id: String,
    armed: bool,
}

impl Drop for BatchGuard {
    fn drop(&mut self) {
        if self.armed {
            abandon_batch(&self.state, &self.id);
        }
    }
}

/// Восстановить известные батчи из истории передач: `batchId` хранится в
/// записи, поэтому после рестарта повтор ранее принятого id снова даёт 409, а
/// `GET transfers/downloads` содержит файлы для сверки (найдено ChatGPT).
pub(crate) fn restore_batches(state: &V0State, records: &[DownloadRecord]) {
    let mut batches = state.batches.lock().unwrap_or_else(|p| p.into_inner());
    for record in records {
        let Some(batch_id) = record.batch_id.as_deref() else {
            continue;
        };
        let slot = batches
            .entry(batch_id.to_owned())
            .or_insert_with(|| BatchSlot {
                // ⛔ `created` из истории: после TTL-проверки (она теперь идёт
                // ДО проверки на дубль) восстановленный суточный id вычищался
                // сразу же, и повтор батча после рестарта проходил как новый
                // заказ. Для восстановленных отсчёт начинается с загрузки.
                created: unix_now(),
                done: Some(Vec::new()),
            });
        if let Some(done) = slot.done.as_mut() {
            if !done.iter().any(|(name, _)| name == &record.remote_path) {
                done.push((record.remote_path.clone(), record.id.clone()));
            }
        }
        let _ = record.created_at;
    }
}

async fn v0_session(State(state): State<ApiState>, headers: HeaderMap) -> Response {
    if !authorized(&state, &headers) {
        return unauthorized();
    }
    let config = state.engine.config();
    // ⛔ `loggedIn` был зашит в `true`: при оборванной сессии клиент считал
    // бэкенд живым и продолжал слать заказы. Источник правды — движок.
    let connected = state.engine.session_loss().is_none();
    Json(json!({
        "id": state.v0.session_id,
        "loggedIn": connected,
        "isLoggedIn": connected,
        "username": config.username,
        "address": config.server_address,
        "port": config.listen_port,
        "avatar": null,
        // `read_only` — не админ: клиент по этому полю показывает управление.
        "isAdmin": admin_access(&state, &headers),
        // Версия — та, что заявлена для v0 (SLSKD_ROUTE_SHAPE_FLOOR), а не наша.
        "version": v0_reported_version(),
    }))
    .into_response()
}

/// `GET /api/v0/application` — клиент проверяет `server.isConnected/isLoggedIn`,
/// иначе считает бэкенд нерабочим.
async fn v0_application(State(state): State<ApiState>, headers: HeaderMap) -> Response {
    if !authorized(&state, &headers) {
        return unauthorized();
    }
    let config = state.engine.config();
    let connected = state.engine.session_loss().is_none();
    let version = v0_reported_version();
    Json(json!({
        "application": { "version": version },
        "server": {
            "address": config.server_address,
            "ipEndPoint": null,
            "state": if connected { "Connected, LoggedIn" } else { "Disconnected" },
            "username": config.username,
            "isConnected": connected,
            "isLoggedIn": connected,
            "isTransitioning": false,
        },
        "shares": {},
        "system": { "version": version },
    }))
    .into_response()
}

/// Версия slskd, чью ФОРМУ `/api/v0` мы повторяем. Порог взят из клиента
/// (`slskd_api` 0.2.4 / soularr: `slskd_version_check(target="0.22.2")` —
/// строгое `>`): начиная с этой версии `POST users/{u}/directory` отдаёт
/// СПИСОК каталогов, раньше там лежал один объект. soularr выбирает ветку
/// разбора по этой версии, поэтому назвать свою (0.12.1) нельзя — он упал бы
/// на разборе списка как словаря.
const SLSKD_ROUTE_SHAPE_FLOOR: &str = "0.22.3";

/// `(major, minor, patch)` из строки версии; хвост (`-rc1`, `+build`) режем.
fn semver_triple(version: &str) -> Option<(u64, u64, u64)> {
    let mut parts = version.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.split(['-', '+']).next()?.parse().ok()?;
    Some((major, minor, patch))
}

/// Что отдаём клиентам: своя версия пакета, как только она догнала форму
/// маршрутов, иначе — порог формы (`SLSKD_ROUTE_SHAPE_FLOOR`).
fn v0_reported_version() -> String {
    let version = env!("CARGO_PKG_VERSION");
    match (
        semver_triple(version),
        semver_triple(SLSKD_ROUTE_SHAPE_FLOOR),
    ) {
        (Some(own), Some(floor)) if own >= floor => version.to_owned(),
        _ => SLSKD_ROUTE_SHAPE_FLOOR.to_owned(),
    }
}

/// `GET /api/v0/application/version` — у slskd это ГОЛОЕ значение
/// (`ApplicationController.GetVersion` → `Ok(Program.SemanticVersion)`, то есть
/// `"0.24.0"` строкой в JSON), а `slskd_api.application.version()` делает
/// `return response.json()` и ждёт `str`. Объект `{"version": …}` клиент
/// вернул бы как `dict`, и `slskd_version_check` у soularr упал бы на
/// `version.split`. Своя версия slskrd по-прежнему в `/api/v0/application`.
async fn v0_application_version(State(state): State<ApiState>, headers: HeaderMap) -> Response {
    if !authorized(&state, &headers) {
        return unauthorized();
    }
    Json(json!(v0_reported_version())).into_response()
}

/// `GET /api/v0/options` — Soulbeet читает `transfers.download.retry.attempts`
/// и `directories.downloads`; меньше 1 в attempts он считает битым ответом.
async fn v0_options(State(state): State<ApiState>, headers: HeaderMap) -> Response {
    if !authorized(&state, &headers) {
        return unauthorized();
    }
    let config = state.engine.config();
    Json(json!({
        "directories": {
            "downloads": config.v0_download_dir,
            "incomplete": config.download_dir,
        },
        "transfers": {
            "download": {
                // Повторов внутри передачи у нас нет: провал терминален, и
                // клиент должен узнать об этом сразу, а не через 30 с.
                "retry": { "attempts": 1 },
                "destination": config.v0_download_dir,
            },
            "upload": {},
        },
        "network": {
            "server": config.server_address,
            "listenPort": config.listen_port,
        },
    }))
    .into_response()
}

/// Общие параметры страницы журнала событий: `?offset=0&limit=100` как у slskd.
/// `offset` — число записей от начала; `limit` — размер страницы.
#[derive(Debug, serde::Deserialize)]
pub(crate) struct EventsQuery {
    #[serde(default)]
    offset: i64,
    #[serde(default = "default_events_limit")]
    limit: u32,
    /// Курсор вместо `offset`. ⛔ `offset` поверх вытесняющего кольца
    /// пропускает записи на границе страниц; id прочитанной записи — стабилен.
    #[serde(default)]
    after: Option<String>,
}

fn default_events_limit() -> u32 {
    100
}

/// `GET /api/events` — журнал событий процесса в нашей части API (агенты
/// ходят сюда, а не в slskd-совместимый слой). Форма ответа и проверки ровно
/// те же, что у `/api/v0/events`.
async fn events(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Query(query): Query<EventsQuery>,
) -> Response {
    events_response(&state, &headers, &query)
}

/// `GET /api/v0/events` — slskd-совместимая ручка
/// (`src/slskd/Events/API/EventsController.cs`, `GetEvents`): 200 + массив
/// `EventRecord`, общее число записей в заголовке `X-Total-Count`;
/// `offset < 0` и `limit <= 0` — 400.
async fn v0_events(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Query(query): Query<EventsQuery>,
) -> Response {
    events_response(&state, &headers, &query)
}

fn events_response(state: &ApiState, headers: &HeaderMap, query: &EventsQuery) -> Response {
    if !authorized(state, headers) {
        return unauthorized();
    }
    if query.offset < 0 {
        return (
            StatusCode::BAD_REQUEST,
            "Offset must be greater than or equal to zero",
        )
            .into_response();
    }
    if query.limit == 0 {
        return (StatusCode::BAD_REQUEST, "Limit must be greater than zero").into_response();
    }
    // ⛔ `limit` уходил в движок как есть: `u32::MAX` — это попытка выделить
    // память под всю страницу. Потолок 1000, как у списка загрузок.
    let limit = (query.limit as usize).min(1000);
    let offset = usize::try_from(query.offset).unwrap_or(usize::MAX);
    // Один захват блокировки: иначе `X-Total-Count` разъезжается со страницей.
    // Курсор (`after`) приоритетнее: он переживает вытеснение из кольца.
    let (page, total) = match query
        .after
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        Some(after) => state.engine.events_page_from(Some(after), limit),
        None => state.engine.events_page_with_total(offset, limit),
    };
    let mut response = Json(json!(page)).into_response();
    // ⛔ Заголовок — ОБЩЕЕ число записей, не размер страницы: по нему клиент
    // (и aurral, и агент) решает, есть ли ещё страницы.
    if let Ok(value) = HeaderValue::from_str(&total.to_string()) {
        response.headers_mut().insert("x-total-count", value);
    }
    response
}

/// Параметры живого потока: `?since=<id>` — id последней уже полученной
/// записи (необязателен). Тот же смысл у заголовка `Last-Event-ID`, который
/// браузер шлёт сам при переподключении `EventSource`.
#[derive(Debug, serde::Deserialize)]
pub(crate) struct EventsStreamQuery {
    #[serde(default)]
    since: Option<String>,
}

/// Состояние одного SSE-потока журнала: сначала отдаётся всё, что накопилось
/// в кольце новее `since`, потом — живая лента из широковещательного канала.
struct EventsStreamState {
    receiver: tokio::sync::broadcast::Receiver<slskrd::events::EventRecord>,
    pending: std::collections::VecDeque<slskrd::events::EventRecord>,
    /// id записей из `pending`: живая лента может повторить их (подписка
    /// берётся ДО снимка кольца), и дубль надо снять.
    seen: std::collections::HashSet<String>,
}

/// `GET /api/events/stream` — журнал событий в реальном времени (SSE).
///
/// Только наш API: у slskd SSE нет, `/api/v0/*` не трогаем. Каждый кадр —
/// `data: <json EventRecord>\n\n`. `?since=<id>` или `Last-Event-ID` досылают
/// из кольца всё, что новее указанной записи, — переподключение не теряет
/// события. Раз в 15 с уходит комментарий `: ping\n\n`, чтобы прокси не
/// закрывали простаивающее соединение. Закрытие клиентом просто роняет тело
/// ответа: задача потока живёт в самом теле, отдельных спавнов нет.
async fn events_stream(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Query(query): Query<EventsStreamQuery>,
) -> Response {
    if !authorized(&state, &headers) {
        return unauthorized();
    }
    let log = state.engine.state.events.clone();
    // Подписка ДО снимка кольца: событие, пришедшее между снимком и
    // подпиской, иначе потерялось бы. Возможный дубль снимает `seen`.
    let receiver = log.subscribe();
    let since = query
        .since
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            headers
                .get("last-event-id")
                .and_then(|value| value.to_str().ok())
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
        });
    let backlog = since.as_deref().map(|id| log.since(id)).unwrap_or_default();
    let initial = EventsStreamState {
        receiver,
        seen: backlog.iter().map(|record| record.id.clone()).collect(),
        pending: backlog.into(),
    };
    let stream = stream::unfold(initial, |mut state| async move {
        loop {
            if let Some(record) = state.pending.pop_front() {
                let payload = match serde_json::to_string(&record) {
                    Ok(payload) => payload,
                    Err(error) => {
                        tracing::error!(error = %error, "events stream record is not serializable");
                        continue;
                    }
                };
                return Some((
                    // ⛔ `id:` обязателен: без него браузерный EventSource не
                    // запоминает id и при переподключении НЕ присылает
                    // `Last-Event-ID`, то есть наш откат по `since` недостижим
                    // для стандартных SSE-клиентов.
                    Ok::<_, std::convert::Infallible>(
                        Event::default().id(record.id.clone()).data(payload),
                    ),
                    state,
                ));
            }
            match state.receiver.recv().await {
                // Отставание — не конец потока: ресивер сам перескочил хвост,
                // следующее чтение отдаёт самую старую ещё буферизованную
                // запись. Подписчик видит пропуск, но поток жив.
                // ⛔ Раньше поток молча продолжал: подписчик терял события и
                // никогда об этом не узнавал. Честнее закрыть — клиент
                // переподключится с `Last-Event-ID` и доберёт пропущенное.
                Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                    tracing::warn!(
                        event = "events.stream_lagged",
                        skipped,
                        "поток отстал: закрываем, клиент переподключится"
                    );
                    return None;
                }
                // Журнал (и его sender) живёт весь процесс, так что Closed
                // означает только остановку демона.
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
                Ok(record) => {
                    if state.seen.remove(&record.id) {
                        continue;
                    }
                    state.pending.push_back(record);
                }
            }
        }
    });
    let sse = Sse::new(stream).keep_alive(
        KeepAlive::new()
            .interval(std::time::Duration::from_secs(15))
            .text("ping"),
    );
    let mut response = sse.into_response();
    response.headers_mut().insert(
        "cache-control",
        axum::http::HeaderValue::from_static("no-cache"),
    );
    response.headers_mut().insert(
        "x-accel-buffering",
        axum::http::HeaderValue::from_static("no"),
    );
    response
}

#[derive(Debug, serde::Deserialize)]
pub(crate) struct V0DirectoriesQuery {
    #[serde(default)]
    recursive: bool,
}

/// `GET /api/v0/files/downloads/directories` — листинг каталога загрузок.
/// Soulbeet использует его для проверки, что его DOWNLOAD_PATH и каталог
/// slskd — один и тот же том; поле `name`/`fullName` должно быть настоящим.
async fn v0_directories(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Query(query): Query<V0DirectoriesQuery>,
) -> Response {
    if !authorized(&state, &headers) {
        return unauthorized();
    }
    let root = state.engine.config().v0_download_dir.clone();
    // ⛔ Обход — синхронные `read_dir`/`symlink_metadata` на каждый каталог:
    // на сетевом томе или большом дереве это секунды работы воркера рантайма,
    // и всё HTTP (healthz, SSE) стояло. Уводим в blocking-пул.
    let recursive = query.recursive;
    match tokio::task::spawn_blocking(move || list_directories(&root, recursive)).await {
        Ok(Ok(entries)) => Json(json!(entries)).into_response(),
        Ok(Err(error)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": error, "code": "listing_failed"})),
        )
            .into_response(),
        Err(_) => internal_error(),
    }
}

/// Идентификатор от клиента: до 128 символов из `[A-Za-z0-9._-]`.
///
/// ⛔ Лимит тела — 2 МиБ, и id без проверки мог быть почти мегабайтом: он
/// клонируется в каждый ответ, а `batchId` персистится в КАЖДОЙ записи истории
/// (`state.json` пухнет мультипликативно). Плюс перевод строки в id подделывал
/// строки журнала.
fn valid_client_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
}

/// Потолок записей листинга: 20k каталогов — это уже мегабайты JSON, а обход
/// медленного тома держал бы воркер рантайма.
const MAX_DIRECTORY_ENTRIES: usize = 5000;

fn list_directories(root: &str, recursive: bool) -> Result<Vec<serde_json::Value>, String> {
    let root_path = std::path::Path::new(root);
    let mut entries = Vec::new();
    let mut queue = vec![root_path.to_path_buf()];
    while let Some(directory) = queue.pop() {
        let read = match std::fs::read_dir(&directory) {
            Ok(read) => read,
            // Пустой/ещё не созданный корень — это НЕ ошибка: клиент проверяет
            // том до первой загрузки и вправе увидеть пустой список.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) if directory == root_path => {
                return Err(format!("{}: {error}", directory.display()))
            }
            Err(_) => continue,
        };
        for entry in read.flatten() {
            let path = entry.path();
            // ⛔ `is_dir()` следует по симлинкам: подложенный симлинк уводил
            // рекурсивный обход за пределы v0-корня и раскрывал чужие имена.
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if !meta.file_type().is_dir() {
                continue;
            }
            entries.push(json!({
                "name": entry.file_name().to_string_lossy(),
                "fullName": path.to_string_lossy(),
            }));
            if recursive {
                queue.push(path);
            }
        }
        if !recursive || entries.len() >= MAX_DIRECTORY_ENTRIES {
            break;
        }
    }
    entries.truncate(MAX_DIRECTORY_ENTRIES);
    Ok(entries)
}

#[derive(Debug, serde::Deserialize)]
pub(crate) struct V0SearchRequest {
    #[serde(default)]
    id: Option<String>,
    #[serde(default, alias = "searchText", alias = "text", alias = "query")]
    search_text: String,
    /// slskd `searchTimeout`, миллисекунды. Раньше игнорировался.
    #[serde(default, alias = "searchTimeout")]
    search_timeout: Option<u64>,
    #[serde(default, alias = "filterResponses")]
    #[allow(dead_code)]
    filter_responses: Option<bool>,
    // ⛔ Без алиаса поле не доезжало: camel_key опускает только первую
    // заглавную, и `minimumPeerUploadSpeed` от клиента не совпадал с
    // `minimum_peer_upload_speed`. Порог молча игнорировался — ровно тот
    // дефект, который комментарий ниже объявлял исправленным.
    #[serde(
        default,
        alias = "minimumPeerUploadSpeed",
        alias = "minimum_peer_upload_speed"
    )]
    minimum_peer_upload_speed: Option<u32>,
}

/// `POST /api/v0/searches` — асинхронный поиск: сразу id, результат позже.
///
/// ⛔ `Engine::search` синхронный (ждёт сеть ~15 с), а slskd-клиент ждёт
/// `isComplete=false`, затем `GET .../responses`. Поэтому поиск уходит в
/// `tokio::spawn`, а пропуск у движка один — очередь из клиента допустима.
async fn v0_create_search(
    State(state): State<ApiState>,
    headers: HeaderMap,
    SlskdJson(request): SlskdJson<V0SearchRequest>,
) -> Response {
    if !authorized(&state, &headers) {
        return unauthorized();
    }
    let text = request.search_text.trim().to_owned();
    // ⛔ Лимит тела 2 МиБ позволял прислать строку поиска на мегабайт: она
    // уходила в сеть и в каждый ответ статуса. 512 символов — с запасом.
    if text.len() > 512 {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": "searchText: не длиннее 512 символов",
                "code": "text_too_long",
            })),
        )
            .into_response();
    }
    if text.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!("searchText обязателен")),
        )
            .into_response();
    }
    let id = match request.id.map(|id| id.trim().to_owned()) {
        Some(id) if !id.is_empty() && !valid_client_id(&id) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "error": "id: до 128 символов [A-Za-z0-9._-]",
                    "code": "invalid_id",
                })),
            )
                .into_response()
        }
        Some(id) if !id.is_empty() => id,
        _ => uuid::Uuid::new_v4().to_string(),
    };

    let entry = Arc::new(SearchEntry::new(id.clone(), text));
    {
        let mut searches = state.v0.searches.lock().unwrap_or_else(|p| p.into_inner());
        if searches.contains_key(&id) {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!("search already exists")),
            )
                .into_response();
        }
        // Чистка: законченные поиски, которые клиент так и не удалил.
        let now = unix_now();
        searches.retain(|_, existing| {
            now.saturating_sub(existing.created) < SEARCH_RETENTION.as_secs()
                || existing.is_running()
        });
        // ⛔ Лимит должен быть ЖЁСТКИМ: прежний код выселял максимум один
        // завершённый поиск и при всех Running всё равно вставлял новый —
        // защита от роста памяти не срабатывала (ревью Qwen и ChatGPT).
        while searches.len() >= MAX_SEARCHES {
            let oldest = searches
                .values()
                .filter(|entry| !entry.is_running())
                .min_by_key(|entry| entry.created)
                .map(|entry| entry.id.clone());
            match oldest {
                Some(oldest) => {
                    searches.remove(&oldest);
                }
                None => {
                    return with_retry_after(
                        (
                            StatusCode::TOO_MANY_REQUESTS,
                            Json(json!("too many searches in flight")),
                        )
                            .into_response(),
                        RETRY_AFTER_SECS,
                    )
                }
            }
        }
        searches.insert(id.clone(), entry.clone());
    }

    let engine = state.engine.clone();
    let v0 = state.v0.clone();
    let min_speed = request.minimum_peer_upload_speed.unwrap_or(0);
    // slskd присылает `searchTimeout` в миллисекундах; 0/нет — дефолт конфига.
    let search_timeout = request.search_timeout.filter(|ms| *ms > 0);
    let task_entry = entry.clone();
    tokio::spawn(async move {
        let entry = task_entry;
        if entry.cancelled.load(Ordering::Acquire) {
            entry.finish("Completed, Cancelled", Vec::new());
            return;
        }
        // ⛔ Отмена проверялась только ПОСЛЕ получения пропуска: остановленный
        // поиск ждал в очереди за всеми предыдущими и всё это время висел
        // `InProgress`. Ждём пропуск короткими шагами и уходим по отмене.
        let permit = loop {
            if entry.cancelled.load(Ordering::Acquire) {
                entry.finish("Completed, Cancelled", Vec::new());
                return;
            }
            match tokio::time::timeout(
                std::time::Duration::from_millis(200),
                v0.search_gate.acquire(),
            )
            .await
            {
                Ok(permit) => break permit,
                Err(_) => continue,
            }
        };
        if entry.cancelled.load(Ordering::Acquire) {
            drop(permit);
            entry.finish("Completed, Cancelled", Vec::new());
            return;
        }
        // ⛔ Клиентский `searchTimeout` — единственный предел: `u64::MAX`
        // держал единственный permit поиска почти вечно, и все остальные
        // висели на `acquire()`. Потолок 60 с, как у slskd по умолчанию.
        let timeout = search_timeout
            .map(|millis| std::time::Duration::from_millis(millis.min(MAX_SEARCH_TIMEOUT_MS)));
        // ⛔ Паника внутри библиотеки разматывала задачу, `entry.finish`
        // не вызывался, и запись оставалась Running навсегда (вытесняются
        // только завершённые). У батчей есть BatchGuard, у поиска не было.
        let outcome = match tokio::spawn({
            let engine = engine.clone();
            let text = entry.text.clone();
            let cancelled = entry.cancelled.clone();
            async move {
                engine
                    .search_with_options(text, timeout, Some(cancelled))
                    .await
            }
        })
        .await
        {
            Ok(outcome) => outcome,
            Err(join_error) => {
                tracing::error!(
                    event = "v0.search.task_panicked",
                    id = %entry.id,
                    error = %join_error
                );
                drop(permit);
                entry.finish("Completed, Errored", Vec::new());
                return;
            }
        };
        drop(permit);
        let cancelled = entry.cancelled.load(Ordering::Acquire);
        match outcome {
            Ok(mut outcome) => {
                // Забаненные пиры скрыты и здесь, как в `/api/searches` и в
                // живом поиске: README обещает «hidden in search», а Soulbeet
                // иначе ставил бы загрузки у пира, которого владелец забанил.
                let peers = engine.state.peer_snapshot();
                outcome
                    .hits
                    .retain(|hit| !peers.get(&hit.user).is_some_and(|stats| stats.banned));
                outcome
                    .locked_peers
                    .retain(|peer| !peers.get(&peer.user).is_some_and(|stats| stats.banned));
                let responses =
                    group_search_responses(outcome.hits, outcome.locked_peers, min_speed);
                let state_name = if cancelled {
                    "Completed, Cancelled"
                } else {
                    // slskd помечает поиск, закончившийся по тишине в сети,
                    // как TimedOut; клиент это допускает и результатов не теряет.
                    "Completed, TimedOut"
                };
                entry.finish(state_name, responses);
            }
            Err(error) => {
                tracing::warn!("slskd-поиск {} завершился ошибкой: {error}", entry.id);
                let state_name = if cancelled {
                    "Completed, Cancelled"
                } else {
                    "Completed, Errored"
                };
                entry.finish(state_name, Vec::new());
            }
        }
    });

    (StatusCode::CREATED, Json(entry.status())).into_response()
}

/// Параметры `GET /api/v0/searches/{id}`: slskd объявляет
/// `[FromQuery] bool includeResponses = false`. ASP.NET биндит имена query без
/// учёта регистра, поэтому принимаем и `IncludeResponses`.
///
/// ⛔ Значение разбираем **сами**, а не через `bool` у serde: `serde_urlencoded`
/// понимает только `true`/`false` в нижнем регистре, а .NET-клиенты шлют
/// `includeResponses=True` (`bool.Parse` в ASP.NET регистр не различает).
/// Живой прогон Lidarr + Tubifarry на 0.12.5: `?includeResponses=True` → **400**,
/// то есть фикс, сделанный ради этого клиента, ему же и не достался.
#[derive(Debug, serde::Deserialize)]
pub(crate) struct V0SearchStatusQuery {
    #[serde(
        default,
        rename = "includeResponses",
        alias = "IncludeResponses",
        alias = "includeresponses"
    )]
    include_responses: Option<String>,
}

impl V0SearchStatusQuery {
    /// `True`/`TRUE`/`1`/`yes`/`on` → да; всё остальное (включая мусор) → нет.
    /// Мусор не превращаем в 400: ASP.NET на непонятном значении отдал бы 400,
    /// но ронять листинг поиска из-за опечатки в необязательном флаге хуже, чем
    /// ответить без `responses`.
    fn include_responses(&self) -> bool {
        self.include_responses.as_deref().is_some_and(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "true" | "1" | "yes" | "on"
            )
        })
    }
}

/// Статус поиска в форме slskd `Search`; `responses` кладём только по флагу.
///
/// ⛔ Поле живёт в JSON, а не в `SlskdSearch` (`src/state.rs`): по умолчанию
/// ответ обязан остаться прежним — поллинг клиента не должен тянуть мегабайты
/// файлов на каждый опрос.
fn v0_search_status_json(entry: &SearchEntry, include_responses: bool) -> serde_json::Value {
    let Ok(mut status) = serde_json::to_value(entry.status()) else {
        return json!({});
    };
    // ⛔ Ключ `responses` присутствует ВСЕГДА: у slskd `WithoutResponses()`
    // проецирует `Search` с пустым списком (`Search.Responses` инициализирован
    // `new List<Response>()`), а клиентский TypedDict объявляет поле
    // обязательным (`SearchState.responses`). Наш ответ без ключа давал
    // `KeyError` на обычном поллинге.
    if let Some(object) = status.as_object_mut() {
        object.insert(
            "responses".to_owned(),
            if include_responses {
                json!(entry.responses())
            } else {
                json!([])
            },
        );
    }
    status
}

/// `GET /api/v0/searches` — список поисков в форме slskd (`Search[]`).
///
/// ⛔ Без этого маршрута клиент (aurral и др.) получал 405 и показывал пустой
/// список, хотя поиски есть. Форма записи та же, что у
/// `GET /api/v0/searches/{id}`; `responses` в списке нет — slskd тоже отдаёт
/// его пустым (`SearchService.ListAsync` вызывает `WithoutResponses()`).
async fn v0_list_searches(State(state): State<ApiState>, headers: HeaderMap) -> Response {
    if !authorized(&state, &headers) {
        return unauthorized();
    }
    let mut entries: Vec<Arc<SearchEntry>> = state
        .v0
        .searches
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .values()
        .cloned()
        .collect();
    // HashMap не упорядочен: без сортировки список «прыгал» бы между опросами.
    // slskd отдаёт записи в порядке вставки — берём created, затем id.
    entries.sort_by(|a, b| a.created.cmp(&b.created).then_with(|| a.id.cmp(&b.id)));
    Json(
        entries
            .iter()
            .map(|entry| entry.status())
            .collect::<Vec<SlskdSearch>>(),
    )
    .into_response()
}

fn v0_search_entry(state: &ApiState, id: &str) -> Option<Arc<SearchEntry>> {
    state
        .v0
        .searches
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(id)
        .cloned()
}

async fn v0_search_status(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(query): Query<V0SearchStatusQuery>,
) -> Response {
    if !authorized(&state, &headers) {
        return unauthorized();
    }
    match v0_search_entry(&state, &id) {
        Some(entry) => {
            Json(v0_search_status_json(&entry, query.include_responses())).into_response()
        }
        // ⛔ Клиент превращает 404 в «поиска больше нет»; JSON-ошибка тут
        // не нужна, но и 200 с пустым статусом недопустим.
        None => (StatusCode::NOT_FOUND, Json(json!("search not found"))).into_response(),
    }
}

async fn v0_search_responses(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if !authorized(&state, &headers) {
        return unauthorized();
    }
    match v0_search_entry(&state, &id) {
        Some(entry) => Json(entry.responses()).into_response(),
        None => (StatusCode::NOT_FOUND, Json(json!("search not found"))).into_response(),
    }
}

/// `PUT /api/v0/searches/{id}` — остановить поиск. Клиент ждёт поиск
/// завершающимся в течение грейс-периода; наш движок не прерывает сетевой
/// вызов, поэтому помечаем отмену и отдаём результаты, когда он вернётся.
async fn v0_stop_search(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if !authorized(&state, &headers) {
        return unauthorized();
    }
    match v0_search_entry(&state, &id) {
        Some(entry) => {
            entry.cancelled.store(true, Ordering::Release);
            StatusCode::NO_CONTENT.into_response()
        }
        None => (StatusCode::NOT_FOUND, Json(json!("search not found"))).into_response(),
    }
}

async fn v0_delete_search(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if !authorized(&state, &headers) {
        return unauthorized();
    }
    let removed = state
        .v0
        .searches
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .remove(&id);
    if let Some(entry) = removed {
        entry.cancelled.store(true, Ordering::Release);
    }
    // slskd отвечает 404 на неизвестный поиск, но клиент это терпит; 204
    // проще и не заставляет его различать «уже удалён».
    StatusCode::NO_CONTENT.into_response()
}

/// Группа slskd в JSON: в отличие от нашего `SlskdTransferGroup`, у slskd в
/// каталоге есть `fileCount` (DirectoryResponse.cs). Поле аддитивное — клиенты,
/// которые его не читают, ничего не теряют.
fn slskd_group_json(group: &SlskdTransferGroup) -> serde_json::Value {
    json!({
        "username": group.username,
        "directories": group
            .directories
            .iter()
            .map(|directory| json!({
                "directory": directory.directory,
                "fileCount": directory.files.len(),
                "files": directory.files,
            }))
            .collect::<Vec<_>>(),
    })
}

fn v0_transfers(records: &[DownloadRecord]) -> Vec<serde_json::Value> {
    let now = unix_now();
    group_transfers(records, now)
        .iter()
        .map(slskd_group_json)
        .collect()
}

async fn v0_list_downloads(State(state): State<ApiState>, headers: HeaderMap) -> Response {
    if !authorized(&state, &headers) {
        return unauthorized();
    }
    let mut records = state.engine.state.downloads();
    records.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));
    Json(v0_transfers(&records)).into_response()
}

async fn v0_user_downloads(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Path(user): Path<String>,
) -> Response {
    if !authorized(&state, &headers) {
        return unauthorized();
    }
    let mut records: Vec<DownloadRecord> = state
        .engine
        .state
        .downloads()
        .into_iter()
        .filter(|record| record.user == user)
        .collect();
    records.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));
    // ⛔ slskd на этот маршрут отдаёт ОДИН объект `UserResponse`
    // (`{username, directories}`), а не список групп: `slskd_api.get_downloads`
    // возвращает dict, и soularr читает `download_list["directories"]`.
    // Список групп остаётся только у `GET /api/v0/transfers/downloads`.
    match v0_transfers(&records).pop() {
        Some(group) => Json(group).into_response(),
        None => (StatusCode::NOT_FOUND, Json(json!("user has no transfers"))).into_response(),
    }
}

async fn v0_get_download(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Path((user, id)): Path<(String, String)>,
) -> Response {
    if !authorized(&state, &headers) {
        return unauthorized();
    }
    // ⛔ Имя в пути — часть ключа. Раньше отдавали запись по одному `id`,
    // игнорируя `{user}`: запрос на чужой id возвращал 200 с ЧУЖОЙ передачей,
    // там где slskd ищет в пределах пользователя и отвечает 404.
    match state.engine.state.download(&id) {
        Some(record) if record.user == user => {
            Json(slskd_transfer(&record, unix_now())).into_response()
        }
        Some(_) => (StatusCode::NOT_FOUND, Json(json!("transfer not found"))).into_response(),
        None => (StatusCode::NOT_FOUND, Json(json!("transfer not found"))).into_response(),
    }
}

#[derive(Debug, serde::Deserialize)]
pub(crate) struct V0RemoveQuery {
    #[serde(default)]
    remove: bool,
}

/// `DELETE /api/v0/transfers/downloads/{user}/{id}?remove=` — отмена (и
/// удаление записи, если `remove=true`). Файл уже принятой передачи не
/// трогаем: он в стейджинге клиента, и стирать его — его работа.
async fn v0_cancel_download(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Path((user, id)): Path<(String, String)>,
    Query(query): Query<V0RemoveQuery>,
) -> Response {
    if !authorized(&state, &headers) {
        return unauthorized();
    }
    let Some(record) = state.engine.state.download(&id) else {
        return (StatusCode::NOT_FOUND, Json(json!("transfer not found"))).into_response();
    };
    // ⛔ `{user}` — часть ключа, как `{id}`. Раньше его игнорировали: запрос
    // `DELETE /transfers/downloads/<любой>/<id>` отменял ЧУЖУЮ передачу, а с
    // `?remove=true` — стирал её файлы. Отвечаем 404, как `v0_get_download`:
    // 403 подтверждал бы существование чужой записи.
    if record.user != user {
        return (StatusCode::NOT_FOUND, Json(json!("transfer not found"))).into_response();
    }
    // ⛔ `paused` не отменялся вовсе: с `?remove=true` удаление шло по живой
    // приостановленной записи, движок отказывал, отказ проглатывался — клиент
    // получал 204 при живой записи. Отмена покрывает и паузу.
    if matches!(record.status.as_str(), "queued" | "running" | "paused") {
        // Отмена асинхронна; «уже не активна» — не 500: клиент всё равно
        // убирает запись.
        if let Err(error) = state.engine.cancel(&id).await {
            if let Some(response) = persistence_failure(&error) {
                return response;
            }
        }
    }
    if query.remove {
        // ⛔ Снимок `record` сделан ДО `cancel().await`: передача могла успеть
        // завершиться, и удаление файлов по старому статусу снесло бы уже
        // принятый файл из стейджинга. Решение принимаем по свежему статусу.
        let keep_files = state
            .engine
            .state
            .download(&id)
            .is_none_or(|fresh| fresh.status == "succeeded");
        // ⛔ Сбой записи состояния проглатывался: ответ 204 «удалено», хотя
        // durable-состояние неопределённо, и повтор мог создать дубль.
        if let Err(error) = state.engine.delete(&id, !keep_files).await {
            if let Some(response) = persistence_failure(&error) {
                return response;
            }
        }
    }
    StatusCode::NO_CONTENT.into_response()
}

/// `?files=true` — наше расширение (в slskd такого параметра нет).
#[derive(Debug, serde::Deserialize)]
pub(crate) struct V0ClearCompletedQuery {
    /// По умолчанию `false`: очистка снимает ТОЛЬКО записи, файлы в
    /// `download_dir`/стейджинге остаются на месте.
    #[serde(default)]
    files: bool,
}

/// `DELETE /api/v0/transfers/downloads/all/completed` — «очистить завершённые».
///
/// Как в slskd (`TransfersController.ClearCompletedDownloads`):
/// `[HttpDelete("downloads/all/completed")]`, без query-параметров, тело не
/// читается, ответ `204`. Внутри — `Transfers.Downloads.Remove(t => !t.Removed
/// && TransferStateCategories.Completed.Contains(t.State))`, а `Remove`
/// выполняет `ExecuteUpdate(r => r.SetProperty(t => t.Removed, true))`: это
/// МЯГКОЕ удаление записи (soft delete, история сохраняется), файлы slskd не
/// удаляет вообще.
///
/// ⛔ Поэтому по умолчанию файлы не трогаем и мы: снимаем только терминальные
/// записи (`succeeded|failed|cancelled`), активные остаются — их сначала
/// отменяют. Прецедент: клиент считал «remove» удалением записи, а получил
/// стёртый стейджинг. `?files=true` — явный опт-ин, и он проходит через
/// `Engine::delete` → `remove_download_dir`, который удаляет только каталог
/// `download_dir/<id>` после canonicalize+префикс-проверки.
async fn v0_clear_completed_downloads(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Query(query): Query<V0ClearCompletedQuery>,
) -> Response {
    if !authorized(&state, &headers) {
        return unauthorized();
    }
    let ids: Vec<String> = state
        .engine
        .state
        .downloads()
        .into_iter()
        .filter(|record| matches!(record.status.as_str(), "succeeded" | "failed" | "cancelled"))
        .map(|record| record.id)
        .collect();
    for id in ids {
        match state.engine.delete(&id, query.files).await {
            // Гонка: запись успела ожить/исчезнуть между снимком и удалением.
            // `Active`/`Missing` — не ошибка очистки: активную не трогаем.
            Ok(_) => {}
            Err(error) => {
                if let Some(response) = persistence_failure(&error) {
                    return response;
                }
                return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!(error))).into_response();
            }
        }
    }
    // slskd отвечает NoContent() независимо от того, сколько записей снято:
    // повторная очистка на пустом списке — тоже 204.
    StatusCode::NO_CONTENT.into_response()
}

/// `GET /api/v0/transfers/downloads/{user}/{id}/position` — место в очереди
/// ПИРА: место в очереди приходит событием `Queued` и хранится в записи
/// (`DownloadRecord::queue_position`). slskd отвечает голым числом
/// (`PlaceInQueueResponse`, целое), а на неизвестное место — 404.
async fn v0_position(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Path((user, id)): Path<(String, String)>,
) -> Response {
    if !authorized(&state, &headers) {
        return unauthorized();
    }
    match state.engine.state.download(&id) {
        Some(record) if record.user == user => match record.queue_position {
            Some(place) => (StatusCode::OK, Json(place)).into_response(),
            None => (StatusCode::NOT_FOUND, Json(json!("place in queue unknown"))).into_response(),
        },
        _ => (StatusCode::NOT_FOUND, Json(json!("transfer not found"))).into_response(),
    }
}

/// `GET /api/v0/users/{username}/status` — присутствие пира у сервера
/// (`GetUserStatus` через lib): `Online`, `Away` или `Offline`.
///
/// Забаненный в книге репутации пир отвечает 404: slskd так сообщает о
/// чёрном списке (`Blocked` в Soulbeet). Если сервер не ответил за отведённое
/// время, сохраняем прежнее поведение — `Online`, чтобы не выбрасывать живого
/// пира из источников: офлайновость всё равно проявится отказом передачи.
async fn v0_user_status(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Path(user): Path<String>,
) -> Response {
    if !authorized(&state, &headers) {
        return unauthorized();
    }
    if state
        .engine
        .state
        .peer_stats(&user)
        .is_some_and(|stats| stats.banned)
    {
        return StatusCode::NOT_FOUND.into_response();
    }
    let presence = match tokio::time::timeout(
        std::time::Duration::from_secs(4),
        state.engine.user_presence(user.clone()),
    )
    .await
    {
        Ok(Ok(presence)) => presence,
        Ok(Err(error)) => {
            tracing::debug!("presence {user}: {error}");
            "Online".to_owned()
        }
        Err(_) => {
            tracing::debug!("presence {user}: timeout");
            "Online".to_owned()
        }
    };
    Json(json!({ "presence": presence })).into_response()
}

/// Тело `POST /api/v0/users/{user}/directory`: `DirectoryContentsRequest`
/// slskd — `{"directory": "…"}`.
#[derive(Debug, serde::Deserialize)]
pub(crate) struct SlskdDirectoryRequest {
    #[serde(default)]
    directory: String,
}

/// `POST /api/v0/users/{user}/directory` — содержимое ОДНОГО каталога пира.
///
/// slskd: `UsersController.Directory` → `Ok(GetDirectoryContentsAsync(...))`,
/// то есть СПИСОК `Directory` (`[{name, files:[{filename,size,code,extension,
/// isLocked,attributeCount,attributes}]}]`, обычно один элемент). Клиент
/// `slskd_api.users.directory()` ждёт именно список и soularr берёт `[0]`
/// и `files[].filename`.
///
/// Порядок походов: сперва `folder_contents` (peer code 36) — он несёт имя
/// папки сам, пир навигирует по пути и отвечает содержимым ОДНОЙ папки за
/// один round-trip. `browse` (весь листинг) — только запасной путь, когда
/// прямой запрос не дал файлов; зато он же отдаёт уже пришедший листинг из
/// кэша клиента, не трогая сеть.
///
/// Весь хендлер уложен в бюджет [`Engine::listing_budget`] (≤ 20 с):
/// `slskd_api` в soularr ждёт 60 с и на большем рвёт вызов `ReadTimeout`,
/// помечая пира «broken».
async fn v0_user_directory(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Path(user): Path<String>,
    SlskdJson(request): SlskdJson<SlskdDirectoryRequest>,
) -> Response {
    if !authorized(&state, &headers) {
        return unauthorized();
    }
    let user = user.trim().to_owned();
    // Каталог идёт ВЕРБАТИМ (края значимы для сети), режем только для проверки.
    if user.is_empty() || request.directory.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "нужны имя пира и directory"})),
        )
            .into_response();
    }
    if state
        .engine
        .state
        .peer_stats(&user)
        .is_some_and(|stats| stats.banned)
    {
        // Как slskd: забаненный (в чёрном списке) пир — 404.
        return StatusCode::NOT_FOUND.into_response();
    }
    let directory = request.directory;
    let budget = state.engine.listing_budget();
    let deadline = tokio::time::Instant::now() + budget;
    let mut timed_out = false;
    let mut last_error: Option<String> = None;

    // Первый поход — прямой запрос папки: один round-trip вместо листинга
    // целиком. На него уходит 2/3 бюджета, остаток — запасному `browse`.
    let direct_budget = budget * 2 / 3;
    let mut empty_direct: Option<FolderEntry> = None;
    match tokio::time::timeout(
        direct_budget,
        state
            .engine
            .folder_contents_within(user.clone(), directory.clone(), Some(direct_budget)),
    )
    .await
    {
        Ok(Ok(entry)) if !entry.files.is_empty() => {
            return Json(json!([slskd_directory(&entry)])).into_response()
        }
        // Пустая папка: у части пиров code 36 не поддерживается и приходит
        // пустой ответ. Держим его как последнее средство, но сначала
        // проверяем листинг — там у папки наверняка есть файлы.
        Ok(Ok(entry)) => empty_direct = Some(entry),
        Ok(Err(error)) => last_error = Some(error),
        Err(_) => timed_out = true,
    }

    let left = deadline.saturating_duration_since(tokio::time::Instant::now());
    // Меньше секунды — второй поход всё равно не успеет: отвечаем сразу,
    // не заставляя клиента ждать сверх бюджета.
    if left > std::time::Duration::from_secs(1) {
        match tokio::time::timeout(left, state.engine.browse_within(user.clone(), Some(left))).await
        {
            Ok(Ok(folders)) => {
                if let Some(entry) = find_directory(folders, &directory) {
                    return Json(json!([slskd_directory(&entry)])).into_response();
                }
                last_error = Some(format!("пир {user} не расшарил каталог {directory}"));
            }
            Ok(Err(error)) => last_error = Some(error),
            Err(_) => timed_out = true,
        }
    }

    // ⛔ Прямой ответ пира мог прийти ПУСТЫМ, а запасной `browse` — не
    // уложиться в бюджет: проверка таймаута стояла раньше, и клиент получал
    // 503 «не ответил» там, где папка честно пуста. Пустой ответ приоритетнее.
    if let Some(entry) = empty_direct {
        return Json(json!([slskd_directory(&entry)])).into_response();
    }
    // Причина отказа различается: «не уложился в бюджет» и «ответил ошибкой»
    // требуют разного поведения клиента (ждать дольше против повторить).
    let code = if timed_out {
        "directory_timeout"
    } else {
        "directory_unavailable"
    };
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({
            "error": last_error.unwrap_or_else(|| {
                if timed_out {
                    format!("пир не ответил за {:.0} с", budget.as_secs_f64())
                } else {
                    "пир не отдал каталог".to_owned()
                }
            }),
            "code": code,
            "retryable": true,
        })),
    )
        .into_response()
}

/// Каталог из листинга по имени: сравнение терпит хвостовые бэкслеши и регистр
/// (Soulseek-пути регистронезависимы), иначе клиент, пришедший из результатов
/// поиска, не нашёл бы папку с тем же именем.
fn find_directory(folders: Vec<FolderEntry>, wanted: &str) -> Option<FolderEntry> {
    let key = directory_key(wanted);
    folders
        .into_iter()
        .find(|entry| directory_key(&entry.name) == key)
}

fn directory_key(name: &str) -> String {
    name.trim().trim_end_matches('\\').to_lowercase()
}

/// Каталог в форме slskd `Directory`: `name`, `fileCount`, `files`.
fn slskd_directory(entry: &FolderEntry) -> serde_json::Value {
    json!({
        "name": entry.name,
        "fileCount": entry.files.len(),
        "files": entry
            .files
            .iter()
            .map(|file| slskd_user_file(&entry.name, file))
            .collect::<Vec<_>>(),
    })
}

/// Файл в форме slskd `File` / `slskd_api.UserFile`.
///
/// ⛔ `filename` — ТОЛЬКО имя файла, без каталога. Пир отдаёт листинг так же, а
/// клиент сам склеивает `file_dir + \\ + filename`: soularr делает ровно это
/// (`soularr.py:700`), и полный путь здесь давал «music\\Bola\\Soup\\music\\Bola\\Soup\\01.flac» —
/// загрузки падали в `Completed, Errored`, а soularr сообщал «slskd did not report
/// N of N enqueued files». Каталог клиент берёт из `name` этой же структуры.
fn slskd_user_file(_directory: &str, file: &FolderFile) -> serde_json::Value {
    let attributes = slskd_file_attributes(file);
    json!({
        "filename": file.name,
        "size": file.size,
        "code": 0,
        "extension": file_extension(&file.name),
        "isLocked": false,
        "attributeCount": attributes.len(),
        "attributes": attributes,
    })
}

fn slskd_file_attributes(file: &FolderFile) -> Vec<serde_json::Value> {
    let mut attributes = Vec::new();
    // ⛔ `type` — СТРОКА с именем члена enum, а не число. slskd регистрирует
    // `JsonStringEnumConverter` глобально (`Program.cs`), поэтому на проводе
    // идут `"BitRate"`, `"Length"`, `"VariableBitRate"`, `"SampleRate"`,
    // `"BitDepth"`. Клиентский TypedDict (`slskd_api` → `FileAttribute`)
    // объявляет `type: str`: числа проходят только потому, что никто из
    // проверенных потребителей эти поля не читает.
    if let Some(bitrate) = file.bitrate_kbps {
        attributes.push(json!({ "type": "BitRate", "value": bitrate }));
    }
    if let Some(duration) = file.duration_seconds {
        attributes.push(json!({ "type": "Length", "value": duration }));
    }
    if let Some(vbr) = file.vbr {
        attributes.push(json!({ "type": "VariableBitRate", "value": u8::from(vbr) }));
    }
    if let Some(sample_rate) = file.sample_rate_hz {
        attributes.push(json!({ "type": "SampleRate", "value": sample_rate }));
    }
    if let Some(bit_depth) = file.bit_depth {
        attributes.push(json!({ "type": "BitDepth", "value": bit_depth }));
    }
    attributes
}

fn file_extension(name: &str) -> String {
    let basename = name.rsplit('\\').next().unwrap_or(name);
    basename
        .rsplit_once('.')
        .map(|(_, extension)| extension.to_ascii_lowercase())
        .unwrap_or_default()
}

/// Общая часть батча и per-user enqueue: один `download_to` на файл, отказы
/// собираются в `failures` (а не роняют весь запрос).
/// Результат постановки файлов: принятые, отказы и признак того, что хотя бы
/// один отказ — это сбой записи состояния (а не свойство пира/файла).
struct EnqueueOutcome {
    transfers: Vec<(String, String)>,
    failures: Vec<serde_json::Value>,
    persistence_failed: bool,
}

async fn enqueue_files(
    state: &ApiState,
    user: &str,
    files: Vec<SlskdBatchFile>,
    destination: Option<String>,
    batch_id: &str,
) -> (Vec<(String, String)>, Vec<serde_json::Value>) {
    let outcome = enqueue_files_with(&state.engine, user, files, destination, batch_id).await;
    (outcome.transfers, outcome.failures)
}

/// Ядро постановки: нужен только движок, поэтому задачу можно увести в
/// `tokio::spawn` и пережить обрыв клиентского соединения.
async fn enqueue_files_with(
    engine: &Arc<Engine>,
    user: &str,
    files: Vec<SlskdBatchFile>,
    destination: Option<String>,
    batch_id: &str,
) -> EnqueueOutcome {
    let mut outcome = EnqueueOutcome {
        transfers: Vec::new(),
        failures: Vec::new(),
        persistence_failed: false,
    };
    for file in files {
        if file.filename.trim().is_empty() {
            outcome.failures.push(json!({
                "filename": file.filename,
                "message": "filename is required",
                "code": "invalid_filename",
                "retryable": false,
            }));
            continue;
        }
        match engine
            .download_to(
                user.to_owned(),
                file.filename.clone(),
                file.size,
                destination.clone(),
                Some(batch_id.to_owned()),
            )
            .await
        {
            Ok(id) => outcome.transfers.push((file.filename, id)),
            Err(error) => {
                // ⛔ Сбой записи состояния уезжал в `failures[]` голой строкой,
                // и клиент получал 201 «принято» на неопределённом durable-
                // состоянии. Такой отказ помечаем и поднимаем наружу как 503.
                if persistence_failure(&error).is_some() {
                    outcome.persistence_failed = true;
                    outcome.failures.push(json!({
                        "filename": file.filename,
                        "message": error,
                        "code": "persist_failed",
                        "retryable": false,
                    }));
                } else {
                    outcome.failures.push(json!({
                        "filename": file.filename,
                        "message": error,
                        "code": "enqueue_failed",
                        "retryable": true,
                    }));
                }
            }
        }
    }
    outcome
}

/// `POST /api/v0/transfers/downloads/{user}` — «устаревший» в slskd маршрут,
/// но именно его зовёт `slskd_api.transfers.enqueue` (soularr).
///
/// Тело у slskd — ГОЛЫЙ МАССИВ `[{"filename","size"}]`: сгенерированный клиент
/// делает `session.post(url, json=files)`, и committed OpenAPI объявляет
/// `type: array`. Принимаем и эту форму, и объект с `files` (плюс необязательные
/// `options.destination` и `id` батча — расширение сверх slskd).
///
/// Ответ ровно как у slskd: `201` `{"enqueued":[…],"failed":[…]}` — даже когда
/// часть файлов не принята (у slskd здесь всегда 201, в отличие от батча).
async fn v0_enqueue_user(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Path(user): Path<String>,
    SlskdJson(request): SlskdJson<V0EnqueueRequest>,
) -> Response {
    if !authorized(&state, &headers) {
        return unauthorized();
    }
    let user = user.trim().to_owned();
    let (files, options, id) = match request {
        V0EnqueueRequest::Files(files) => (files, None, None),
        V0EnqueueRequest::Envelope { files, options, id } => (files, options, id),
    };
    if user.is_empty() || files.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!("At least one file is required")),
        )
            .into_response();
    }
    if let Some(response) = batch_size_rejection(files.len()) {
        return response;
    }
    let destination = match options.and_then(|options| options.destination) {
        // ⛔ Нет destination — это НЕ «не стейджим». Настоящий slskd такого поля
        // в этом маршруте не принимает вообще: файл падает в его папку загрузок.
        // Старый клиент (`slskd_api`/soularr) шлёт голый массив, и раньше получал
        // «успех» с файлом во внутреннем каталоге демона — то есть нигде, где он
        // его ищет. Пустая строка означает «корень v0», как у slskd.
        Some(raw) if raw.trim().is_empty() => Some(String::new()),
        Some(raw) => match slskrd::slskd_dest::normalize_destination(&raw) {
            Ok(normalized) => Some(normalized),
            Err(error) => return (StatusCode::BAD_REQUEST, Json(json!(error))).into_response(),
        },
        None => Some(String::new()),
    };
    let batch_id =
        match id.map(|id| id.trim().to_owned()) {
            Some(id) if !id.is_empty() && !valid_client_id(&id) => return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "id: до 128 символов [A-Za-z0-9._-]", "code": "invalid_id"})),
            )
                .into_response(),
            Some(id) if !id.is_empty() => id,
            _ => uuid::Uuid::new_v4().to_string(),
        };
    // ⛔ Раньше оба отказа были одной голой строкой без `code`: клиент не мог
    // отличить «этот id уже занят» (меняй id) от «реестр полон» (повтори позже).
    if let Err(code) = reserve_batch(&state.v0, &batch_id) {
        let error = if code == "batch_exists" {
            "batch already exists"
        } else {
            "too many batches in flight"
        };
        return (
            StatusCode::CONFLICT,
            Json(json!({
                "error": error,
                "code": code,
                "retryable": code == "batch_registry_full",
            })),
        )
            .into_response();
    }
    // ⛔ Работа шла прямо в теле хендлера: клиент, отвалившийся по таймауту
    // посреди большого заказа, ронял future, `BatchGuard` снимал резерв — и
    // повтор с тем же id принимался как новый, хотя часть передач уже стоит
    // в движке. Задача живёт отдельно от соединения и всегда доходит до
    // `finish_batch`.
    let work_engine = state.engine.clone();
    let work_v0 = state.v0.clone();
    let work_user = user.clone();
    let work_id = batch_id.clone();
    let mut guard = BatchGuard {
        state: work_v0.clone(),
        id: work_id.clone(),
        armed: true,
    };
    let outcome =
        tokio::spawn({
            let destination = destination.clone();
            async move {
                enqueue_files_with(&work_engine, &work_user, files, destination, &work_id).await
            }
        })
        .await
        .unwrap_or_else(|_| EnqueueOutcome {
            transfers: Vec::new(),
            failures: vec![
                json!({"message": "заказ прерван", "code": "aborted", "retryable": true}),
            ],
            persistence_failed: false,
        });
    let EnqueueOutcome {
        transfers,
        failures,
        persistence_failed,
    } = outcome;
    if transfers.is_empty() {
        // ⛔ Ни один файл не принят: id НЕ фиксируем. Иначе клиент, повторивший
        // тот же батч после сетевой ошибки пира, получал 409 до истечения TTL,
        // хотя не было создано ни одной передачи. Страж снимает резерв на выходе.
    } else {
        guard.armed = false;
        finish_batch(
            &state.v0,
            &batch_id,
            transfers
                .iter()
                .map(|(filename, id)| (filename.clone(), id.clone()))
                .collect(),
        );
    }

    let enqueued: Vec<_> = transfers
        .iter()
        .map(|(filename, id)| json!({ "id": id, "filename": filename }))
        .collect();
    // ⛔ Сбой записи состояния: «принято» было бы ложью. Отдаём 503 с отчётом
    // о том, что уже создано, — повтор без сверки плодит дубли.
    if persistence_failed {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "error": "состояние не сохранено",
                "code": "persist_failed",
                "retryable": false,
                "enqueued": enqueued,
                "failed": failures,
            })),
        )
            .into_response();
    }
    (
        StatusCode::CREATED,
        Json(json!({ "enqueued": enqueued, "failed": failures })),
    )
        .into_response()
}

/// Тело `POST /api/v0/transfers/downloads/{user}`: массив (как в slskd) или
/// объект-конверт (как у нашего батча).
#[derive(Debug, serde::Deserialize)]
#[serde(untagged)]
enum V0EnqueueRequest {
    /// Так шлёт `slskd_api.transfers.enqueue`: `json=files`.
    Files(Vec<SlskdBatchFile>),
    Envelope {
        #[serde(default)]
        files: Vec<SlskdBatchFile>,
        #[serde(default)]
        options: Option<SlskdBatchOptions>,
        #[serde(default)]
        id: Option<String>,
    },
}

/// `POST /api/v0/transfers/downloads/batches` (slskd 0.26+).
///
/// Идемпотентность держится на `id` клиента: резервируем его ДО первой
/// закачки, повтор получает 409. Ответ — `{"batch":{"transfers":[…]},"failures":[…]}`;
/// статус 201 (все приняты), 207 (часть), 200 (все провалились) — как slskd.
async fn v0_batch(
    State(state): State<ApiState>,
    headers: HeaderMap,
    SlskdJson(request): SlskdJson<SlskdBatchRequest>,
) -> Response {
    if !authorized(&state, &headers) {
        return unauthorized();
    }
    let options = match request.options {
        // Поля нет — это валидный заказ: файл ложится в корень v0 (как slskd).
        None => SlskdBatchOptions::default(),
        // Явный `null` — ровно то, на чём slskd падает 500; клиенту важно
        // получить отказ, а не «успех» без оформленного заказа.
        Some(None) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!("options is required")),
            )
                .into_response();
        }
        Some(Some(options)) => options,
    };
    let destination = options.destination.unwrap_or_default();
    // ⛔ Нормализованное значение раньше ВЫБРАСЫВАЛОСЬ: в движок и в запись
    // уходил сырой путь (`Artist\Album`), а лендинг создавал `Artist/Album` —
    // клиент искал файл по несуществующему пути. Храним ровно то, что создаём.
    // Пустой `destination` — законный заказ в корень v0: нормализовать нечего.
    let destination = if destination.trim().is_empty() {
        String::new()
    } else {
        match slskrd::slskd_dest::normalize_destination(&destination) {
            Ok(normalized) => normalized,
            Err(error) => return (StatusCode::BAD_REQUEST, Json(json!(error))).into_response(),
        }
    };
    let user = request.username.trim().to_owned();
    if user.is_empty() || request.files.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!("username and files are required")),
        )
            .into_response();
    }
    if let Some(response) = batch_size_rejection(request.files.len()) {
        return response;
    }
    // `batchId` персистится в каждой записи истории: мегабайтный id раздувал
    // `state.json` мультипликативно, а перевод строки в нём подделывал журнал.
    let batch_id =
        match request.id.map(|id| id.trim().to_owned()) {
            Some(id) if !id.is_empty() && !valid_client_id(&id) => return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "id: до 128 символов [A-Za-z0-9._-]", "code": "invalid_id"})),
            )
                .into_response(),
            Some(id) if !id.is_empty() => id,
            _ => uuid::Uuid::new_v4().to_string(),
        };
    // ⛔ Раньше оба отказа были одной голой строкой без `code`: клиент не мог
    // отличить «этот id уже занят» (меняй id) от «реестр полон» (повтори позже).
    if let Err(code) = reserve_batch(&state.v0, &batch_id) {
        let error = if code == "batch_exists" {
            "batch already exists"
        } else {
            "too many batches in flight"
        };
        return (
            StatusCode::CONFLICT,
            Json(json!({
                "error": error,
                "code": code,
                "retryable": code == "batch_registry_full",
            })),
        )
            .into_response();
    }
    // ⛔ Обработчик может быть снят (обрыв соединения, паника, отмена): без
    // стража слот остаётся `Running`, и повтор с этим id вечно получает 409.
    let mut guard = BatchGuard {
        state: state.v0.clone(),
        id: batch_id.clone(),
        armed: true,
    };

    let (transfers, failures) =
        enqueue_files(&state, &user, request.files, Some(destination), &batch_id).await;
    if transfers.is_empty() {
        // ⛔ Ни один файл не принят: id НЕ фиксируем. Иначе клиент, повторивший
        // тот же батч после сетевой ошибки пира, получал 409 до истечения TTL,
        // хотя не было создано ни одной передачи. Страж снимает резерв на выходе.
    } else {
        guard.armed = false;
        finish_batch(
            &state.v0,
            &batch_id,
            transfers
                .iter()
                .map(|(filename, id)| (filename.clone(), id.clone()))
                .collect(),
        );
    }

    let status = if failures.is_empty() {
        StatusCode::CREATED
    } else if transfers.is_empty() {
        StatusCode::OK
    } else {
        StatusCode::MULTI_STATUS
    };
    let transfer_list: Vec<_> = transfers
        .iter()
        .map(|(filename, id)| json!({ "id": id, "filename": filename }))
        .collect();
    (
        status,
        Json(json!({
            "batch": {
                "id": batch_id,
                "username": user,
                "transfers": transfer_list,
            },
            "failures": failures,
        })),
    )
        .into_response()
}

#[cfg(test)]
mod v0_tests {
    use super::*;

    #[test]
    fn camel_key_lowers_only_the_first_ascii_letter() {
        assert_eq!(camel_key("SearchText"), "searchText");
        assert_eq!(camel_key("Files"), "files");
        // ⛔ Полный нижний регистр сломал бы `apiKey` → `apikey`.
        assert_eq!(camel_key("apiKey"), "apiKey");
        assert_eq!(camel_key("destination"), "destination");
        // Не-ASCII первая буква не трогается: имена полей у нас латиницей.
        assert_eq!(camel_key("Ключ"), "Ключ");
    }

    #[test]
    fn camelize_keys_walks_objects_and_arrays_but_keeps_exact_camel() {
        let body: serde_json::Value = serde_json::from_str(
            r#"{"Id":"b","Files":[{"Filename":"a.flac","Size":1}],"Options":{"Destination":"D"},"apiKey":"k"}"#,
        )
        .unwrap();
        let normalized = camelize_keys(body);
        assert_eq!(normalized["id"], "b");
        assert_eq!(normalized["files"][0]["filename"], "a.flac");
        assert_eq!(normalized["files"][0]["size"], 1);
        assert_eq!(normalized["options"]["destination"], "D");
        assert_eq!(normalized["apiKey"], "k");

        // Оба написания сразу: побеждает точный camelCase.
        let both: serde_json::Value = serde_json::from_str(r#"{"Size":1,"size":2}"#).unwrap();
        assert_eq!(camelize_keys(both)["size"], 2);
    }

    #[test]
    fn pascal_case_body_deserializes_like_camel_case() {
        let pascal: serde_json::Value =
            serde_json::from_str(r#"{"Id":"p","SearchText":"song"}"#).unwrap();
        let request: V0SearchRequest =
            serde_json::from_value(camelize_keys(pascal)).expect("PascalCase must parse");
        assert_eq!(request.id.as_deref(), Some("p"));
        assert_eq!(request.search_text, "song");
    }

    #[test]
    fn rfc3339_formats_epoch_and_a_modern_stamp() {
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339(1_800_000_000), "2027-01-15T08:00:00Z");
    }

    fn hit(user: &str, path: &str, size: u64, free_slot: bool, speed: u64) -> SearchHit {
        SearchHit {
            user: user.into(),
            path: path.into(),
            size,
            free_slot,
            speed: Some(speed),
            attribs: Default::default(),
            queue_length: 0,
            locked_file_count: 0,
        }
    }

    /// Soulbeet читает `GET searches/{id}/responses` и ждёт ровно эту форму.
    #[test]
    fn search_responses_group_by_peer_with_slskd_fields() {
        let responses = group_search_responses(
            vec![
                hit("peer_a", "music\\Korn\\01 Blind.flac", 30, true, 1_000),
                hit("peer_b", "shared\\Korn\\01 - Blind.flac", 20, false, 500),
                hit("peer_a", "music\\Korn\\02.flac", 10, true, 2_000),
            ],
            vec![],
            0,
        );
        assert_eq!(responses.len(), 2);
        let a = &responses[0];
        assert_eq!(a.username, "peer_a");
        assert!(a.has_free_upload_slot);
        assert_eq!(a.upload_speed, 2000, "максимальная скорость пира");
        assert_eq!(a.queue_length, 0);
        assert_eq!(a.files.len(), 2);
        let value = serde_json::to_value(&a.files[0]).unwrap();
        for key in [
            "filename",
            "size",
            "bitRate",
            "length",
            "sampleRate",
            "bitDepth",
            "extension",
            "isVariableBitRate",
        ] {
            assert!(value.get(key).is_some(), "нет поля {key}: {value}");
        }
        assert_eq!(value["extension"], "flac");
        assert!(value["bitRate"].is_null());
        assert_eq!(value["isVariableBitRate"], false);
        let b = &responses[1];
        assert!(!b.has_free_upload_slot);
        assert_eq!(b.upload_speed, 500);
    }

    #[test]
    fn search_responses_carry_audio_attribs_from_peer() {
        let mut rich = hit("peer_a", "music\\A\\01 - Track.flac", 30, true, 1_000);
        rich.attribs = slskrd::state::AudioAttribs {
            bitrate: Some(1411),
            duration: Some(245),
            vbr: Some(true),
            sample_rate: Some(44_100),
            bit_depth: Some(16),
        };
        let responses = group_search_responses(vec![rich], vec![], 0);
        let file = &responses[0].files[0];
        assert_eq!(file.bit_rate, Some(1411));
        assert_eq!(file.length, Some(245));
        assert_eq!(file.sample_rate, Some(44_100));
        assert_eq!(file.bit_depth, Some(16));
        assert!(file.is_variable_bit_rate);
        let value = serde_json::to_value(file).unwrap();
        assert_eq!(value["bitRate"], 1411);
        assert_eq!(value["length"], 245);
        assert_eq!(value["sampleRate"], 44_100);
        assert_eq!(value["bitDepth"], 16);
        assert_eq!(value["isVariableBitRate"], true);
    }

    #[test]
    fn search_responses_keep_peer_queue_length_and_locked_file_count() {
        let mut first = hit("peer_a", "music\\A\\01.flac", 10, false, 500);
        first.queue_length = 7;
        first.locked_file_count = 3;
        let mut second = hit("peer_a", "music\\A\\02.flac", 10, false, 500);
        second.queue_length = 12;
        second.locked_file_count = 4;
        let responses = group_search_responses(vec![first, second], vec![], 0);
        assert_eq!(responses.len(), 1);
        assert_eq!(responses[0].queue_length, 12);
        assert_eq!(responses[0].locked_file_count, 4);
        let value = serde_json::to_value(&responses[0]).unwrap();
        assert_eq!(value["queueLength"], 12);
        assert_eq!(value["lockedFileCount"], 4);
    }

    #[test]
    fn locked_only_peers_become_responses_with_empty_files() {
        let peer = SearchLockedPeer {
            user: "locked_peer".into(),
            free_slot: false,
            speed: Some(750),
            queue_length: 9,
            locked_file_count: 4,
        };
        let responses = group_search_responses(
            vec![hit("normal", "music\\a.flac", 10, true, 1_000)],
            vec![peer],
            0,
        );
        assert_eq!(responses.len(), 2);
        let locked = responses
            .iter()
            .find(|r| r.username == "locked_peer")
            .expect("locked-only peer must be reported");
        assert!(locked.files.is_empty());
        assert_eq!(locked.locked_file_count, 4);
        assert_eq!(locked.queue_length, 9);
        assert_eq!(locked.upload_speed, 750);
        assert!(!locked.has_free_upload_slot);
        let value = serde_json::to_value(locked).unwrap();
        assert_eq!(value["files"], serde_json::json!([]));
        assert_eq!(value["lockedFileCount"], 4);
        assert_eq!(value["queueLength"], 9);

        let slow = SearchLockedPeer {
            user: "slow_locked".into(),
            free_slot: true,
            speed: Some(10),
            queue_length: 0,
            locked_file_count: 2,
        };
        let filtered = group_search_responses(vec![], vec![slow.clone()], 1_000);
        assert!(
            filtered.is_empty(),
            "min_upload_speed applies to locked peers"
        );
        let kept = group_search_responses(vec![], vec![slow], 1);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].username, "slow_locked");
    }

    #[test]
    fn locked_peer_with_audio_hits_is_not_duplicated() {
        let mut normal = hit("peer_a", "music\\a.flac", 10, true, 500);
        normal.locked_file_count = 2;
        let duplicate = SearchLockedPeer {
            user: "peer_a".into(),
            free_slot: true,
            speed: Some(500),
            queue_length: 0,
            locked_file_count: 2,
        };
        let responses = group_search_responses(vec![normal], vec![duplicate], 0);
        assert_eq!(responses.len(), 1);
        assert_eq!(responses[0].files.len(), 1);
        assert_eq!(responses[0].locked_file_count, 2);
    }

    #[test]
    fn rate_limited_response_carries_retry_after_header() {
        let response = with_retry_after(
            (StatusCode::TOO_MANY_REQUESTS, "busy").into_response(),
            RETRY_AFTER_SECS,
        );
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            response
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok()),
            Some("5")
        );
    }

    #[test]
    fn credential_comparison_is_length_and_content_exact() {
        assert!(constant_time_eq(b"secret-token", b"secret-token"));
        assert!(!constant_time_eq(b"secret-token", b"secret-tokeN"));
        assert!(!constant_time_eq(b"secret-token", b"secret-token "));
        assert!(!constant_time_eq(b"", b"x"));
        assert!(constant_time_eq(b"", b""));
    }

    fn record(id: &str, status: &str, bytes: u64) -> DownloadRecord {
        DownloadRecord {
            id: id.into(),
            user: "peer".into(),
            remote_path: "music\\Album\\01 - Track.flac".into(),
            size: 100,
            expected_size: 100,
            transfer_size: Some(100),
            status: status.into(),
            priority: 5,
            bytes_downloaded: bytes,
            local_path: None,
            error: (status == "failed").then(|| "peer went offline".to_owned()),
            created_at: 1_700_000_000,
            query: None,
            retry_of: None,
            retry_family: None,
            destination: None,
            batch_id: Some("5b1d3c2a-9e4f-4a7b-8c6d-000000000000".into()),
            queue_position: None,
            attribs: slskrd::state::AudioAttribs::default(),
            started_at: None,
            finished_at: None,
        }
    }

    /// ⛔ Оба времени брались из `created_at` и «сейчас»: длительность считалась
    /// от постановки в очередь, а `endedAt` завершённой передачи уезжал на каждом
    /// опросе. Метки перехода пишутся один раз и не зависят от момента чтения.
    #[test]
    fn transfer_timestamps_are_stamped_once_and_do_not_drift() {
        let mut record = record("dl-1", "running", 25);
        record.mark_started();
        let started = record.started_at.expect("старт обязан быть отмечен");
        record.status = "succeeded".into();
        record.mark_finished();
        let finished = record.finished_at.expect("финиш обязан быть отмечен");

        let first = serde_json::to_value(slskd_transfer(&record, finished + 1)).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(1100));
        let second = serde_json::to_value(slskd_transfer(&record, finished + 60)).unwrap();

        assert_eq!(
            first["endedAt"], second["endedAt"],
            "endedAt не должен уезжать"
        );
        assert_eq!(first["startedAt"], second["startedAt"]);
        assert_eq!(
            first["startedAt"],
            serde_json::Value::String(rfc3339(started)),
            "startedAt — реальный старт, а не время постановки"
        );
        assert_eq!(
            first["endedAt"],
            serde_json::Value::String(rfc3339(finished))
        );
        // Метки — секунды эпохи: у мгновенного перехода они совпадают, и это
        // нормально. Важно, что обе зафиксированы и не меняются при чтении.
        assert!(finished >= started);

        // Запись из старой истории: меток нет, но `endedAt` обязан быть
        // стабильным — клиент считает по нему скорость.
        let legacy = self::record("dl-2", "succeeded", 10);
        let a = serde_json::to_value(slskd_transfer(&legacy, 1_700_000_500)).unwrap();
        let b = serde_json::to_value(slskd_transfer(&legacy, 1_700_009_999)).unwrap();
        assert_eq!(
            a["endedAt"], b["endedAt"],
            "без меток endedAt не должен уезжать"
        );
    }

    /// ⛔ Дефолт `files` был `!all`: запрос со списком id удалял ещё и
    /// каталоги, хотя об этом в запросе не было ни слова.
    #[test]
    fn deleting_records_touches_files_only_on_explicit_request() {
        let parse = |body: &str| {
            serde_json::from_str::<BatchDeleteRequest>(body).expect("тело должно разбираться")
        };
        assert!(
            !delete_removes_files(&parse("{\"ids\":[\"dl-1\"]}")),
            "ids без files не должны трогать каталоги"
        );
        assert!(
            !delete_removes_files(&parse("{\"all\":true}")),
            "all без files не должен трогать каталоги"
        );
        assert!(
            delete_removes_files(&parse("{\"ids\":[\"dl-1\"],\"files\":true}")),
            "явный files:true обязан работать"
        );
    }

    /// `FileEntry` в Soulbeet требует эти поля; без них запись не парсится.
    #[test]
    fn transfer_projection_carries_every_required_field() {
        let value = serde_json::to_value(slskd_transfer(
            &record("dl-1", "running", 25),
            1_700_000_100,
        ))
        .unwrap();
        for key in [
            "id",
            "username",
            "direction",
            "filename",
            "size",
            "state",
            "requestedAt",
            "bytesTransferred",
            "percentComplete",
            "averageSpeed",
            "attempts",
            "removed",
            "batchId",
        ] {
            assert!(value.get(key).is_some(), "нет поля {key}: {value}");
        }
        assert_eq!(value["state"], "InProgress");
        assert_eq!(value["percentComplete"], 25.0);
        assert_eq!(value["direction"], "Download");
        assert_eq!(value["batchId"], "5b1d3c2a-9e4f-4a7b-8c6d-000000000000");
    }

    #[test]
    fn terminal_states_map_and_carry_an_end_time() {
        for (status, expected) in [
            ("succeeded", "Completed, Succeeded"),
            ("failed", "Completed, Errored"),
            ("cancelled", "Completed, Cancelled"),
            // ⛔ `queued` — ожидание НАШЕГО слота, а не очереди пира: раньше
            // отдавалось «Queued, Remotely», и клиент искал несуществующую
            // очередь у источника.
            ("queued", "Queued, Locally"),
        ] {
            let value =
                serde_json::to_value(slskd_transfer(&record("dl", status, 0), 1_700_000_100))
                    .unwrap();
            assert_eq!(value["state"], expected, "{status}");
            if matches!(status, "succeeded" | "failed" | "cancelled") {
                assert!(value["endedAt"].is_string(), "{status}: нужен endedAt");
            }
        }
        let failed =
            serde_json::to_value(slskd_transfer(&record("dl", "failed", 5), 1_700_000_100))
                .unwrap();
        assert_eq!(failed["exception"], "peer went offline");
    }

    #[test]
    fn transfers_group_by_peer_and_directory() {
        let mut second = record("dl-2", "succeeded", 100);
        second.remote_path = "music\\Other\\02.flac".into();
        let groups = group_transfers(&[record("dl-1", "running", 10), second], 1_700_000_100);
        assert_eq!(groups.len(), 1);
        let group = &groups[0];
        assert_eq!(group.username, "peer");
        assert_eq!(group.directories.len(), 2);
        let value = serde_json::to_value(group).unwrap();
        assert!(value["directories"][0]["files"][0]
            .get("filename")
            .is_some());
    }

    #[test]
    fn batch_reservation_is_exclusive() {
        let state = new_v0_state();
        assert_eq!(reserve_batch(&state, "batch-1"), Ok(()));
        assert_eq!(
            reserve_batch(&state, "batch-1"),
            Err("batch_exists"),
            "повтор = 409"
        );
        finish_batch(&state, "batch-1", vec![("f.flac".into(), "dl".into())]);
        assert_eq!(
            reserve_batch(&state, "batch-1"),
            Err("batch_exists"),
            "завершённый тоже занят"
        );
        assert_eq!(reserve_batch(&state, "batch-2"), Ok(()));
    }
}

#[cfg(test)]
mod v0_hardening_tests {
    use super::*;

    fn hit(user: &str, speed: u64) -> SearchHit {
        SearchHit {
            user: user.into(),
            path: "music\\A\\01.flac".into(),
            size: 10,
            free_slot: true,
            speed: Some(speed),
            attribs: Default::default(),
            queue_length: 0,
            locked_file_count: 0,
        }
    }

    /// ⛔ Лимит батчей должен отказывать, а не вставлять сверх MAX_BATCHES,
    /// когда вытеснять нечего (все слоты ещё выполняются).
    #[test]
    fn batch_cap_is_hard_when_every_slot_is_running() {
        let state = new_v0_state();
        for n in 0..MAX_BATCHES {
            assert_eq!(reserve_batch(&state, &format!("b{n}")), Ok(()));
        }
        assert_eq!(
            reserve_batch(&state, "overflow"),
            Err("batch_registry_full"),
            "сверх лимита резервировать нельзя, и причина должна быть различима"
        );
        // Тот же id — другой отказ: клиент меняет id, а не ждёт.
        assert_eq!(reserve_batch(&state, "b0"), Err("batch_exists"));
        finish_batch(&state, "b0", Vec::new());
        assert_eq!(
            reserve_batch(&state, "after-done"),
            Ok(()),
            "завершённый слот вытесняется"
        );
    }

    #[test]
    fn abandoned_batch_releases_its_id() {
        let state = new_v0_state();
        assert_eq!(reserve_batch(&state, "b"), Ok(()));
        abandon_batch(&state, "b");
        assert_eq!(
            reserve_batch(&state, "b"),
            Ok(()),
            "обрыв обработчика не должен запирать id до TTL"
        );
    }

    /// ⛔ Регресс: `endedAt` считался в `status()` и «уползал» на каждом опросе.
    #[test]
    fn ended_at_does_not_drift_between_reads() {
        let entry = SearchEntry::new("id".into(), "q".into());
        entry.finish("Completed, TimedOut", Vec::new());
        let first = entry.status().ended_at;
        std::thread::sleep(std::time::Duration::from_millis(1100));
        assert_eq!(first, entry.status().ended_at);
    }

    #[test]
    fn known_batches_are_restored_from_history() {
        let state = new_v0_state();
        let record = DownloadRecord {
            id: "dl-1".into(),
            user: "peer".into(),
            remote_path: "music\\A\\01.flac".into(),
            size: 10,
            expected_size: 10,
            transfer_size: Some(10),
            status: "succeeded".into(),
            priority: 5,
            bytes_downloaded: 10,
            local_path: None,
            error: None,
            created_at: 1_700_000_000,
            query: None,
            retry_of: None,
            retry_family: None,
            destination: Some("Album [x]".into()),
            batch_id: Some("client-batch".into()),
            queue_position: None,
            attribs: slskrd::state::AudioAttribs::default(),
            started_at: None,
            finished_at: None,
        };
        restore_batches(&state, &[record]);
        assert_eq!(
            reserve_batch(&state, "client-batch"),
            Err("batch_exists"),
            "после рестарта повтор батча обязан давать 409"
        );
    }

    #[test]
    fn slow_peers_are_dropped_by_minimum_upload_speed() {
        let responses =
            group_search_responses(vec![hit("slow", 10), hit("fast", 5_000)], vec![], 1_000);
        assert_eq!(responses.len(), 1);
        assert_eq!(responses[0].username, "fast");
    }

    /// ⛔ `is_dir()` шёл по симлинкам: подложенный симлинк уводил обход за
    /// пределы v0-корня и раскрывал имена чужих каталогов.
    #[cfg(unix)]
    #[test]
    fn directory_listing_does_not_follow_symlinks() {
        let root = std::env::temp_dir().join(format!("slskrd-dirs-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("Album")).unwrap();
        std::os::unix::fs::symlink("/etc", root.join("escape")).unwrap();

        let entries = list_directories(root.to_str().unwrap(), true).unwrap();
        let names: Vec<String> = entries
            .iter()
            .map(|entry| entry["name"].as_str().unwrap_or_default().to_owned())
            .collect();
        assert!(names.contains(&"Album".to_owned()));
        assert!(
            !names.contains(&"escape".to_owned()),
            "симлинк не должен попадать в листинг: {names:?}"
        );
        for entry in &entries {
            let full = entry["fullName"].as_str().unwrap_or_default();
            assert!(!full.starts_with("/etc"), "обход вышел за корень: {full}");
        }
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn missing_root_lists_as_empty_not_error() {
        let root = std::env::temp_dir().join(format!("slskrd-absent-{}", uuid::Uuid::new_v4()));
        let entries = list_directories(root.to_str().unwrap(), false).unwrap();
        assert!(entries.is_empty());
    }

    /// Матрица `readonly_allows`: роль read_only = «читать и заказывать».
    /// Проверяются ОБЕ стороны: ⛔ каждый маршрут в «разрешено» однажды отвечал
    /// 403 не по праву (per-user enqueue, folder-order, v0-каталог) и ломал
    /// клиента; разрешения без запретов прошли бы и на «разрешено всё».
    #[test]
    fn readonly_matrix_reads_and_orders_but_never_manages() {
        // Чтение разрешено всегда: GET/HEAD/OPTIONS — «ничего не меняет».
        for method in [Method::GET, Method::HEAD, Method::OPTIONS] {
            for path in [
                "/api/downloads",
                "/api/apikey",
                "/api/v0/transfers/downloads/all/completed",
            ] {
                assert!(readonly_allows(&method, path), "чтение {method} {path}");
            }
        }
        // Заказ загрузок — тоже разрешён, в обоих API.
        for path in [
            "/api/searches",
            "/api/fetch",
            "/api/downloads",
            "/api/v0/searches",
            "/api/v0/transfers/downloads/batches",
            // ⛔ Заказ файла у пира отвечал 403, и MCP-тул `slskrd_download`
            // упирался в него, хотя v0-аналог был разрешён.
            "/api/v0/transfers/downloads/peer_1",
            // Заказ целой папки — тот же класс действий.
            "/api/users/peer_1/folder-order",
            // ⛔ v0-каталог — POST, но это ЧТЕНИЕ: slskd-клиент не мог открыть
            // папку перед заказом.
            "/api/v0/users/peer_1/directory",
        ] {
            assert!(
                readonly_allows(&Method::POST, path),
                "заказ обязан быть разрешён: {path}"
            );
        }
        // Управление — только администратор.
        for path in [
            "/api/queue",
            "/api/queue/reorder",
            "/api/credentials",
            "/api/apikey",
            "/api/v0/users/peer_1/ban",
            "/api/users/peer_1/ban",
            "/api/downloads/delete",
            // Пустой остаток после префикса — не «файл у пира».
            "/api/v0/transfers/downloads/",
            // Листинг всей истории/очереди через v0 не является per-user заказом.
            "/api/v0/transfers/downloads/all/completed",
        ] {
            assert!(
                !readonly_allows(&Method::POST, path),
                "управление обязано быть закрыто: {path}"
            );
        }
        // Остановка/уборка СВОЕГО поиска и отмена СВОЕЙ загрузки — часть цикла
        // «читать и заказывать»: с read_only-ключом soulbeet иначе получал 403
        // на PUT/DELETE поиска и на отмену (terry90/soulbeet#346).
        assert!(readonly_allows(&Method::PUT, "/api/v0/searches/abc"));
        assert!(readonly_allows(&Method::DELETE, "/api/v0/searches/abc"));
        assert!(readonly_allows(
            &Method::DELETE,
            "/api/v0/transfers/downloads/peer_1/dl-1"
        ));
        // Отмена — только per-user и только по одному файлу.
        for path in [
            "/api/v0/transfers/downloads/all/completed",
            "/api/v0/transfers/downloads/peer_1",
            "/api/v0/transfers/downloads/peer_1/dl-1/extra",
            "/api/v0/transfers/downloads/",
        ] {
            assert!(
                !readonly_allows(&Method::DELETE, path),
                "отмена одной передачи не должна открывать {path}"
            );
        }
        // И поиск — только сам id, без подпутей и без пустого хвоста.
        for path in ["/api/v0/searches/", "/api/v0/searches/abc/extra"] {
            assert!(
                !readonly_allows(&Method::PUT, path),
                "остановка поиска не должна открывать {path}"
            );
            assert!(
                !readonly_allows(&Method::DELETE, path),
                "удаление поиска не должно открывать {path}"
            );
        }
        // Остальные методы запрещены без разбора пути: DELETE — это удаление.
        for method in [Method::DELETE, Method::PUT, Method::PATCH] {
            assert!(!readonly_allows(&method, "/api/downloads"));
        }
    }

    /// ⛔ Без проверки id был почти мегабайтом (лимит тела 2 МиБ), клонировался
    /// в каждый ответ, а `batchId` персистился в каждой записи истории; перевод
    /// строки в нём подделывал строки журнала. Границы: 128 символов, только
    /// `[A-Za-z0-9._-]`.
    #[test]
    fn client_id_accepts_only_short_plain_tokens() {
        assert!(!valid_client_id(""), "пустой id");
        assert!(!valid_client_id(" "), "пробел — не символ id");
        assert!(
            !valid_client_id("line\nbreak"),
            "перевод строки подделывал журнал"
        );
        assert!(!valid_client_id("a/b"), "слэш ломал путь в логах");
        assert!(!valid_client_id("загрузка"), "не-ASCII не должен проходить");
        assert!(valid_client_id("Az09._-"), "разрешённый алфавит");
        assert!(
            valid_client_id(&"a".repeat(128)),
            "128 символов — верхняя допустимая граница"
        );
        // `len()` — БАЙТЫ: 64 кириллических = 128 байт, то есть по длине id
        // прошёл бы, и запрещает его именно алфавит (ASCII-only).
        assert!(!valid_client_id(&"a".repeat(129)), "129 символов — уже нет");
        assert!(
            !valid_client_id(&"я".repeat(64)),
            "64 кириллических = 128 байт"
        );
    }
}

#[cfg(test)]
mod token_gate_tests {
    use super::*;
    use axum::body::Body;
    use axum::http;
    use tower::ServiceExt;

    fn gated(expected: Option<&str>) -> Router {
        gated_with(
            expected,
            Arc::new(crate::webauth::WebAuth::in_memory("admin", "longenough")),
        )
    }

    fn gated_with(expected: Option<&str>, web: Arc<crate::webauth::WebAuth>) -> Router {
        // Простейший роут с ТРЕБУЮЩИМ телом: сорвавшись раньше ворот, Json
        // экстрактор вернул бы 422 вместо 401.
        let keys = KeyStore::new(expected.map(str::to_owned), vec![]);
        Router::new()
            .route("/j", post(|_: Json<FolderOrderRequest>| async { "ok" }))
            .route(
                "/read",
                get(|| async { "read" }).delete(|| async { "deleted" }),
            )
            .route("/api/searches", post(|| async { "searched" }))
            .layer(axum::middleware::from_fn(
                move |req: Request, next: Next| {
                    let keys = keys.clone();
                    let web = web.clone();
                    async move { token_gate(keys, web, req, next).await }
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
    async fn healthz_answers_ok_without_token() {
        let response = healthz().await;
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 1024)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["status"], "ok");
    }

    #[tokio::test]
    async fn no_configured_token_never_blocks() {
        let response = gated(None).oneshot(body()).await.unwrap();
        assert_ne!(response.status(), StatusCode::UNAUTHORIZED);
    }

    /// Cookie-сессия — второй равноправный способ пройти ворота: Soulbeet/MCP
    /// продолжают ходить по ключу, а браузер после входа — по cookie.
    fn gated_roles(extra: Vec<ApiKey>) -> Router {
        let keys = KeyStore::new(Some("admin-key-0123456789".to_owned()), extra);
        Router::new()
            .route(
                "/read",
                get(|| async { "read" }).delete(|| async { "deleted" }),
            )
            .route("/api/searches", post(|| async { "searched" }))
            .layer(axum::middleware::from_fn(
                move |req: Request, next: Next| {
                    let keys = keys.clone();
                    let web = Arc::new(crate::webauth::WebAuth::in_memory("admin", "longenough"));
                    async move { token_gate(keys, web, req, next).await }
                },
            ))
    }

    fn readonly_key(net: Option<&str>) -> ApiKey {
        ApiKey {
            key: "read-only-key-0123456789".to_owned(),
            role: ApiRole::ReadOnly,
            nets: net
                .map(|cidr| vec![cidr.parse().unwrap()])
                .unwrap_or_default(),
        }
    }

    fn request(method: http::Method, uri: &str, key: &str) -> http::Request<Body> {
        http::Request::builder()
            .method(method)
            .uri(uri)
            .header("x-api-key", key)
            .body(Body::empty())
            .unwrap()
    }

    #[tokio::test]
    async fn read_only_key_reads_and_orders_downloads_but_cannot_manage() {
        let router = gated_roles(vec![readonly_key(None)]);
        let key = "read-only-key-0123456789";

        let ok = router
            .clone()
            .oneshot(request(http::Method::GET, "/read", key))
            .await
            .unwrap();
        assert_eq!(ok.status(), StatusCode::OK, "чтение разрешено");

        let order = router
            .clone()
            .oneshot(request(http::Method::POST, "/api/searches", key))
            .await
            .unwrap();
        assert_eq!(order.status(), StatusCode::OK, "поиск/заказ разрешены");

        for (method, uri) in [
            (http::Method::DELETE, "/read"),
            (http::Method::POST, "/api/queue/reorder"),
        ] {
            let denied = router
                .clone()
                .oneshot(request(method, uri, key))
                .await
                .unwrap();
            assert_eq!(
                denied.status(),
                StatusCode::FORBIDDEN,
                "управление для read_only обязано быть запрещено"
            );
        }
    }

    #[tokio::test]
    async fn read_only_key_outside_cidr_is_unauthorized() {
        // Тестовый запрос не несёт ConnectInfo — адрес неизвестен, значит
        // ключ с CIDR не совпадает и ворота не пускают.
        let router = gated_roles(vec![readonly_key(Some("10.0.0.0/8"))]);
        let response = router
            .oneshot(request(
                http::Method::GET,
                "/read",
                "read-only-key-0123456789",
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn read_only_key_inside_cidr_passes_gate() {
        // Положительный случай обязателен: без него тест выше проходит и при
        // `allows()` == false всегда, и ключи с CIDR были бы сломаны молча.
        let router = gated_roles(vec![readonly_key(Some("10.0.0.0/8"))]);
        let mut req = request(http::Method::GET, "/read", "read-only-key-0123456789");
        req.extensions_mut()
            .insert(ConnectInfo::<std::net::SocketAddr>(
                "10.1.2.3:5555".parse().unwrap(),
            ));
        let response = router.oneshot(req).await.unwrap();
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "адрес внутри CIDR проходит"
        );
    }

    #[tokio::test]
    async fn session_wins_over_a_weaker_machine_key() {
        // Браузер с cookie — администратор, даже если рядом уехал read-only ключ;
        // иначе сильная учётка проигрывала бы слабой.
        let web = Arc::new(crate::webauth::WebAuth::in_memory("admin", "longenough"));
        let session = web.login(None, "admin", "longenough", None).unwrap();
        let keys = KeyStore::new(
            Some("admin-key-0123456789".to_owned()),
            vec![readonly_key(None)],
        );
        let router = Router::new()
            .route("/api/searches", post(|| async { "searched" }))
            .layer(axum::middleware::from_fn(
                move |req: Request, next: Next| {
                    let keys = keys.clone();
                    let web = web.clone();
                    async move { token_gate(keys, web, req, next).await }
                },
            ));
        let mut req = request(
            http::Method::POST,
            "/api/searches",
            "read-only-key-0123456789",
        );
        req.headers_mut().insert(
            "cookie",
            format!("{}={session}", crate::webauth::SESSION_COOKIE)
                .parse()
                .unwrap(),
        );
        let response = router.oneshot(req).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn valid_session_cookie_passes_gate() {
        let web = Arc::new(crate::webauth::WebAuth::in_memory("admin", "longenough"));
        let session = web.login(None, "admin", "longenough", None).unwrap();
        let cookie = format!("{}={}", crate::webauth::SESSION_COOKIE, session);

        let mut req = body();
        req.headers_mut().insert("cookie", cookie.parse().unwrap());
        let response = gated_with(Some("secret"), web.clone())
            .oneshot(req)
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::UNPROCESSABLE_ENTITY,
            "cookie-сессия обязана доходить до экстрактора тела"
        );

        // Неизвестная сессия не пускает.
        let mut req = body();
        req.headers_mut()
            .insert("cookie", "slskrd_session=nope".parse().unwrap());
        let response = gated_with(Some("secret"), web.clone())
            .oneshot(req)
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        // После logout та же cookie мертва.
        web.end_session(&session);
        let mut req = body();
        req.headers_mut().insert("cookie", cookie.parse().unwrap());
        let response = gated_with(Some("secret"), web).oneshot(req).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }
}

/// `security_headers` — единственное место, где на ответы ставятся CSP/HSTS и
/// `no-store`. Проверяем через настоящий Router: middleware берёт путь из
/// запроса, и «чистая» функция без запроса проверила бы не то, что стоит в
/// роутере.
#[cfg(test)]
mod security_headers_tests {
    use super::*;
    use axum::body::Body;
    use axum::http;
    use tower::ServiceExt;

    fn secured() -> Router {
        Router::new()
            .fallback(|| async { "ok" })
            .layer(axum::middleware::from_fn(security_headers))
    }

    async fn headers_of(path: &str) -> HeaderMap {
        let response = secured()
            .oneshot(
                http::Request::builder()
                    .uri(path)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        response.headers().clone()
    }

    /// ⛔ `/api/totp/*` отдаёт секрет и резервные коды, но `no-store` ставился
    /// только на пароль/ключ/сессию — такой ответ мог осесть в кэше прокси.
    #[tokio::test]
    async fn secrets_and_totp_are_never_cached() {
        for path in [
            "/api/session",
            "/api/login",
            "/api/login/2fa",
            "/api/credentials",
            "/api/apikey",
            "/api/apikey/rotate",
            "/api/totp/init",
            "/api/totp/confirm",
        ] {
            let headers = headers_of(path).await;
            assert_eq!(
                headers
                    .get("cache-control")
                    .and_then(|value| value.to_str().ok()),
                Some("no-store"),
                "нет no-store на {path}"
            );
        }
    }

    /// Обратная сторона: `no-store` не должен расползаться на всё подряд —
    /// иначе морда и SSE перестанут кэшироваться без всякой причины.
    #[tokio::test]
    async fn ordinary_responses_get_policy_but_not_no_store() {
        for path in ["/", "/healthz", "/api/v0/searches"] {
            let headers = headers_of(path).await;
            assert!(
                headers.get("cache-control").is_none(),
                "no-store не нужен на {path}"
            );
            assert!(
                headers.get("content-security-policy").is_some(),
                "CSP обязан быть везде: {path}"
            );
            assert_eq!(
                headers
                    .get("strict-transport-security")
                    .and_then(|value| value.to_str().ok()),
                Some("max-age=15552000")
            );
            assert_eq!(
                headers
                    .get("x-frame-options")
                    .and_then(|value| value.to_str().ok()),
                Some("DENY")
            );
            assert_eq!(
                headers
                    .get("x-content-type-options")
                    .and_then(|value| value.to_str().ok()),
                Some("nosniff")
            );
            assert_eq!(
                headers
                    .get("referrer-policy")
                    .and_then(|value| value.to_str().ok()),
                Some("no-referrer")
            );
        }
    }
}

/// Регресс на маршруты, которых ждёт `slskd_api` 0.2.4 (клиент soularr):
/// `GET /api/v0/application/version` и `POST /api/v0/users/{user}/directory`.
#[cfg(test)]
mod v0_slskd_api_contract_tests {
    use super::*;
    use serde::Deserialize;

    fn folder() -> FolderEntry {
        FolderEntry {
            name: "shared\\Korn\\(1994) Korn".into(),
            files: vec![
                FolderFile {
                    name: "1-01 Blind.flac".into(),
                    size: 32_373_872,
                    bitrate_kbps: Some(1028),
                    duration_seconds: Some(268),
                    vbr: Some(false),
                    sample_rate_hz: Some(44_100),
                    bit_depth: Some(16),
                },
                FolderFile {
                    name: "cover.JPG".into(),
                    size: 120_500,
                    bitrate_kbps: None,
                    duration_seconds: None,
                    vbr: None,
                    sample_rate_hz: None,
                    bit_depth: None,
                },
            ],
        }
    }

    /// Ровно то, что объявляет `slskd_api` (`_types.py`): `UserDirectory` —
    /// `name/fileCount/files`, `UserFile` — `filename/code/extension/size/
    /// attributes/attributeCount`. Лишнее/недостающее поле здесь не прошло бы.
    #[derive(Debug, Deserialize)]
    struct UserDirectory {
        name: String,
        #[serde(rename = "fileCount")]
        file_count: u32,
        files: Vec<UserFile>,
    }

    #[derive(Debug, Deserialize)]
    struct UserFile {
        filename: String,
        code: u32,
        extension: String,
        size: u64,
        attributes: Vec<FileAttribute>,
        #[serde(rename = "attributeCount")]
        attribute_count: u32,
    }

    #[derive(Debug, Deserialize)]
    struct FileAttribute {
        /// ⛔ Имя члена enum строкой, не число: slskd включает
        /// `JsonStringEnumConverter` глобально, клиент объявляет `type: str`.
        #[serde(rename = "type")]
        kind: String,
        value: u32,
    }

    /// Клиент ждёт СПИСОК (в 0.22.2+ там список, до — объект); soularr берёт
    /// `[0]` и читает `files[].filename` — имя обязано быть полным путём с
    /// бэкслешами, как в результатах поиска, иначе сопоставление треков
    /// сравнит только базовое имя.
    #[test]
    fn v0_directory_answers_the_slskd_api_user_directory_model() {
        let body = json!([slskd_directory(&folder())]);
        assert!(body.is_array(), "slskd_api ждёт список каталогов");
        let parsed: Vec<UserDirectory> = serde_json::from_value(body).unwrap();
        assert_eq!(parsed.len(), 1);
        let directory = &parsed[0];
        assert_eq!(directory.name, "shared\\Korn\\(1994) Korn");
        assert_eq!(directory.file_count, 2);
        assert_eq!(directory.files.len(), 2);

        let track = &directory.files[0];
        assert_eq!(
            track.filename, "1-01 Blind.flac",
            "filename — имя файла: каталог клиент склеивает сам (soularr.py:700)"
        );
        assert_eq!(track.size, 32_373_872);
        assert_eq!(track.code, 0);
        assert_eq!(track.extension, "flac", "расширение в нижнем регистре");
        assert_eq!(track.attribute_count, 5);
        let kinds: Vec<&str> = track.attributes.iter().map(|a| a.kind.as_str()).collect();
        assert_eq!(
            kinds,
            vec![
                "BitRate",
                "Length",
                "VariableBitRate",
                "SampleRate",
                "BitDepth"
            ],
            "тип атрибута — имя члена enum строкой, как у slskd"
        );
        assert_eq!(track.attributes[0].value, 1028);

        let cover = &directory.files[1];
        assert_eq!(cover.extension, "jpg");
        assert_eq!(
            cover.attribute_count, 0,
            "необъявленные атрибуты не выдумываем"
        );
        assert!(cover.attributes.is_empty());
    }

    /// Каталог из результатов поиска приходит с другим регистром/хвостовым
    /// разделителем — поиск в листинге обязан его найти.
    #[test]
    fn v0_directory_lookup_tolerates_case_and_trailing_separator() {
        let found = find_directory(vec![folder()], "SHARED\\korn\\(1994) korn\\");
        assert!(found.is_some(), "регистр и хвостовой бэкслеш не значимы");
        assert!(find_directory(vec![folder()], "shared\\Korn\\(1999) Issues").is_none());
    }

    /// `slskd_api.application.version()` делает `response.json()` и ждёт `str`
    /// (это body целиком, не объект); soularr затем сверяет его с `0.22.2`
    /// строгим `>` и по результату выбирает форму разбора каталога.
    #[test]
    fn v0_version_is_a_bare_string_past_the_soularr_gate() {
        let value = json!(v0_reported_version());
        assert!(value.is_string(), "ожидается `\"0.22.3\"`, а не объект");
        let reported = value.as_str().unwrap();
        assert!(semver_triple(reported).unwrap() > (0, 22, 2), "{reported}");
    }

    /// Своя версия отдаётся, как только догонит форму маршрутов; до этого —
    /// порог (иначе soularr разобрал бы список каталогов как словарь).
    #[test]
    fn v0_version_prefers_own_once_it_is_high_enough() {
        let floor = semver_triple(SLSKD_ROUTE_SHAPE_FLOOR).unwrap();
        let own = semver_triple(env!("CARGO_PKG_VERSION")).unwrap();
        let expected = if own >= floor {
            env!("CARGO_PKG_VERSION").to_owned()
        } else {
            SLSKD_ROUTE_SHAPE_FLOOR.to_owned()
        };
        assert_eq!(v0_reported_version(), expected);
        assert_eq!(
            semver_triple(&v0_reported_version()),
            Some(expected_floor_or_own(own, floor))
        );
    }

    fn expected_floor_or_own(own: (u64, u64, u64), floor: (u64, u64, u64)) -> (u64, u64, u64) {
        if own >= floor {
            own
        } else {
            floor
        }
    }
}
