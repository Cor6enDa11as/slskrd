use std::sync::Arc;

#[path = "engine_control.rs"]
mod control;
pub use control::Request;
use control::{Caller, Operation, WorkerControl};

use soulseek_rs::{
    CancelHandle, Client, ClientSettings, DownloadStatus, PeerAddress, SearchResult, SessionLoss,
};
use std::sync::mpsc;
use tracing::{debug, info, warn};

use crate::config::Config;
use crate::state::{
    classify_download_error, peer_rank, AudioAttribs, BeginOutcome, CancelOutcome, DownloadRecord,
    FolderEntry, FolderFile, FolderOrder, PauseOutcome, PriorityOutcome, ReorderError,
    ResumeOutcome, SearchHit, SearchLockedPeer, SearchOutcome, State,
};
use crate::store::Store;

#[path = "engine_review.rs"]
mod review_fixes;
use review_fixes::{
    create_transfer_directory, existing_transfer_directory, fail_start, finish_completed,
    retry_candidates, retry_query, transfer_directory,
};

/// Команда вместе с меткой постановки в очередь.
///
/// Без метки HTTP ждёт молча и отвечает «движок не ответил» без причины.
/// С меткой он получает «движок занят N секунд» — и понимает, что делать.
pub struct Queued {
    pub command: Command,
    pub queued_at: std::time::Instant,
    pub request: Arc<Request>,
}

impl Queued {
    pub fn new(command: Command, queued_at: std::time::Instant) -> Self {
        Self {
            command,
            queued_at,
            request: Request::new(queued_at + COMMAND_MAX_WAIT),
        }
    }
}

/// Команды, которые HTTP-слой передаёт движку. Движок библиотеки блокирующий,
/// поэтому он живёт в отдельном потоке, а общение идёт каналами.
pub enum Command {
    Search {
        query: String,
        /// Индивидуальный бюджет поиска (slskd `searchTimeout`, мс); `None` —
        /// `config.search_timeout_seconds`.
        timeout: Option<std::time::Duration>,
        /// Флаг отмены именно этого поиска (`PUT /api/v0/searches/{id}`).
        cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
        reply: tokio::sync::oneshot::Sender<Result<SearchOutcome, String>>,
    },
    Download {
        user: String,
        remote_path: String,
        size: u64,
        /// slskd-совместимый стейджинг (`/api/v0`): подкаталог v0-корня, куда
        /// файл переезжает после приёмки. None — обычная загрузка.
        destination: Option<String>,
        /// Батч `/api/v0/transfers/downloads/batches` (для `batchId` в прогрессе).
        batch_id: Option<String>,
        /// Метаданные выбранного кандидата (если клиент их знает).
        attribs: AudioAttribs,
        reply: tokio::sync::oneshot::Sender<Result<String, String>>,
    },
    /// Повторить проваленную загрузку с другим пиром.
    Retry {
        id: String,
        reply: tokio::sync::oneshot::Sender<Result<String, String>>,
    },
    /// Отмена загрузки: делает её поток движка (он владеет клиентом).
    Cancel {
        ask: DeferredCancel,
        reply: tokio::sync::oneshot::Sender<Result<(), String>>,
    },
    /// Пауза: снять активную передачу у пира (или убрать из очереди),
    /// сохранив `.part`; делает поток движка, владеющий клиентом.
    Pause {
        id: String,
        reply: tokio::sync::oneshot::Sender<Result<PauseOutcome, String>>,
    },
    /// Вернуть приостановленную загрузку в очередь (докачка с существующим id).
    Resume {
        id: String,
        reply: tokio::sync::oneshot::Sender<Result<ResumeOutcome, String>>,
    },
    /// Поиск + старт загрузки ОДНИМ шагом в потоке движка.
    DownloadBest {
        query: String,
        want_lossless: bool,
        /// Пиры, от которых НЕ брать файл: их передача только что сорвалась.
        avoid: Vec<String>,
        reply: std::sync::mpsc::Sender<Result<String, String>>,
    },
    /// HTTP owns the Caller guard directly; no detached spawn_blocking waiter.
    DownloadBestAsync {
        query: String,
        want_lossless: bool,
        avoid: Vec<String>,
        reply: tokio::sync::oneshot::Sender<Result<String, String>>,
    },
    /// Листинг расшаренного каталога пира (peer code 4→5). Ответ пира приходит
    /// асинхронно — ждём его в потоке движка, как поиск.
    Browse {
        user: String,
        /// Бюджет ожидания ответа (`None` — `browse_timeout_seconds`).
        timeout: Option<std::time::Duration>,
        reply: tokio::sync::oneshot::Sender<Result<Vec<FolderEntry>, String>>,
    },
    /// Содержимое одной папки пира (peer code 36→37) — без листинга целиком.
    FolderContents {
        user: String,
        folder: String,
        /// Бюджет ожидания ответа (`None` — `browse_timeout_seconds`).
        timeout: Option<std::time::Duration>,
        reply: tokio::sync::oneshot::Sender<Result<FolderEntry, String>>,
    },
    /// Заказ целой папки одним шагом: содержимое пира + по загрузке на файл.
    DownloadFolder {
        user: String,
        folder: String,
        reply: tokio::sync::oneshot::Sender<Result<FolderOrder, String>>,
    },
    /// Текущие аплоады (отдача файлов пирам): активные, завершённые и
    /// ожидающие слота — порядок задаёт библиотека.
    Uploads {
        reply: tokio::sync::oneshot::Sender<Result<Vec<soulseek_rs::types::UploadInfo>, String>>,
    },
    /// Отменить отдачу файла (или, с `remove = true`, забыть завершённую запись).
    CancelUpload {
        user: String,
        filename: String,
        remove: bool,
        reply: tokio::sync::oneshot::Sender<Result<bool, String>>,
    },
    Shutdown {
        reply: tokio::sync::oneshot::Sender<()>,
    },
    /// Присутствие пира у сервера Soulseek (`GetUserStatus`): "Online",
    /// "Away" или "Offline". Ожидание ответа сервера не блокирует движок.
    UserPresence {
        user: String,
        reply: tokio::sync::oneshot::Sender<Result<String, String>>,
    },
}

pub struct Engine {
    /// Приоритетная очередь: старт загрузки. Долгий поиск здесь не стоит.
    tx_urgent: mpsc::SyncSender<Queued>,
    /// Обычная очередь: поиск.
    tx_normal: mpsc::SyncSender<Queued>,
    pub state: Arc<State>,
    config: Config,
    store: Store,
    cancel: CancelHandle,
    /// Общий клиент для воркера и фоновых живых поисков (SSE). Тесты,
    /// поднимающие движок вручную без сети, оставляют `None`.
    client: Option<Arc<std::sync::RwLock<Client>>>,
    /// Сколько живых SSE-поисков сейчас держат слот (потолок —
    /// `MAX_LIVE_SEARCHES`), чтобы поток запросов не плодил фоновые потоки.
    live_searches: Arc<std::sync::atomic::AtomicUsize>,
    control: Arc<WorkerControl>,
    worker: std::sync::Mutex<Option<std::thread::JoinHandle<()>>>,
    /// Момент старта — для аптайма в `/api/stats`.
    started_at: std::time::Instant,
}

/// All asynchronous saves surface failures in Store health and the log.
/// Request paths propagate this Result instead of reporting durable success.
fn persist_state(state: &State, store: &Store) -> Result<(), String> {
    store
        .save_state(state)
        .map_err(|error| format!("состояние не сохранено: {error}"))
}

/// Дослать недоставленные webhook-события, пережившие рестарт.
///
/// Адресат берётся из записи (событие адресовано ему), токен — из текущего
/// конфига. Неудача оставляет событие в очереди до следующего старта: крутить
/// бесконечный цикл внутри одной жизни процесса мы не хотим.
/// Досылка очереди, пережившей рестарт.
///
/// ⛔ Прежде на каждое событие спавнился поток и делалась ОДНА попытка без
/// бэкоффа: событие, чей приёмник ещё не поднялся после boot, висело в очереди
/// до следующего рестарта, а `journal` получал id записи очереди вместо id
/// загрузки, бюджет попыток вместо фактических и статус «replayed» вместо
/// исхода. Большой backlog поднимал сотни потоков разом (EAGAIN на ARM).
/// Теперь — один поток, последовательно, с тем же линейным бэкоффом, что в
/// `dispatch_webhooks`, и с честными полями в журнале.
fn replay_outbox(state: &Arc<State>, config: &Config, min_age: std::time::Duration) {
    let pending: Vec<crate::webhook_outbox::OutboxEntry> = state
        .outbox
        .pending()
        .into_iter()
        // Периодический свип не должен дублировать событие, которое сейчас
        // несёт поток `dispatch_webhooks`: берём только то, что повисело.
        .filter(|entry| {
            min_age.is_zero() || unix_now().saturating_sub(entry.created_at) >= min_age.as_secs()
        })
        .collect();
    if pending.is_empty() {
        return;
    }
    let webhooks = config.webhooks();
    tracing::info!(
        "webhook-очередь: досылаю {} недоставленных событий",
        pending.len()
    );
    // ⛔ Два свипа (интервал 60 с) поверх ещё не закончившегося реплея
    // большого backlog'а отправляли ТЕ ЖЕ записи параллельно: приёмник получал
    // кратные дубли, журнал рос без реальных повторов доставки. Один поток
    // досылки за раз — очередь обрабатывается последовательно, и второй свип
    // просто подождёт следующего интервала.
    if OUTBOX_REPLAY_RUNNING.swap(true, std::sync::atomic::Ordering::Relaxed) {
        tracing::debug!("webhook-очередь: досылка ещё идёт — второй поток не запускаю");
        return;
    }
    let outbox = state.outbox.clone();
    let journal = state.webhooks.clone();
    let token = webhooks.token.clone();
    let spawned = std::thread::Builder::new()
        .name("slskrd-webhook-replay".to_owned())
        .spawn(move || {
            for entry in pending {
                let payload: serde_json::Value =
                    serde_json::from_str(&entry.body).unwrap_or(serde_json::Value::Null);
                let download_id = payload
                    .get("id")
                    .and_then(|id| id.as_str())
                    .unwrap_or_default()
                    .to_owned();
                let status = payload
                    .get("status")
                    .and_then(|status| status.as_str())
                    .unwrap_or("unknown")
                    .to_owned();
                let budget = entry.attempts.max(1);
                let mut delivered = false;
                let mut code = 0u16;
                let mut used = 0u32;
                let mut error = String::new();
                for attempt in 1..=budget {
                    used = attempt;
                    let (http_code, result) =
                        post_json_http(&entry.url, entry.body.as_bytes(), &token);
                    code = http_code;
                    match result {
                        Ok(()) => {
                            delivered = true;
                            break;
                        }
                        Err(reason) => {
                            error = reason;
                            if attempt < budget {
                                let delay = 200u64.saturating_mul(attempt as u64).min(2_000);
                                std::thread::sleep(std::time::Duration::from_millis(delay));
                            }
                        }
                    }
                }
                if delivered {
                    outbox.mark_done(&entry.id);
                } else {
                    tracing::warn!(
                        url = %entry.url,
                        download_id = %download_id,
                        %error,
                        "webhook: повтор после рестарта не удался (попыток: {used}) — событие остаётся в очереди"
                    );
                }
                // Неудачный повтор тоже пишем в журнал: иначе «ушло или нет»
                // после рестарта не узнать без grep'а.
                journal.record(crate::state::WebhookDelivery {
                    url: entry.url,
                    event: "download_finished".to_owned(),
                    status,
                    download_id,
                    http_code: code,
                    attempts: used,
                    ok: delivered,
                    at: unix_now(),
                });
            }
            OUTBOX_REPLAY_RUNNING.store(false, std::sync::atomic::Ordering::Relaxed);
        });
    if let Err(error) = spawned {
        OUTBOX_REPLAY_RUNNING.store(false, std::sync::atomic::Ordering::Relaxed);
        // ⛔ Отказ spawn глушился `let _`: событие оставалось в очереди без
        // единой строки в журнале — «молча ждёт рестарта».
        tracing::warn!(
            %error,
            "webhook-очередь: поток досылки не запустился — события останутся до следующего рестарта"
        );
    }
}

fn initial_state(config: &Config) -> State {
    let mut state = State::default();
    state.set_max_active(config.max_active_downloads);
    // Очередь недоставленных webhook-событий живёт в `state_dir` и переживает
    // рестарт (см. `webhook_outbox`).
    state.outbox = std::sync::Arc::new(crate::webhook_outbox::WebhookOutbox::load(
        &config.state_dir,
    ));
    state
}

/// Find retained vendor partials for unfinished records before the normal
/// interrupted-record failure pass. The transfer-size identity is persisted
/// separately because `record.size` is updated from peer progress.
fn discover_resumable_partials(
    download_root: &str,
    records: &[DownloadRecord],
) -> Vec<(String, u64, u64)> {
    // Configuration is trusted; an administrator may point it at a root
    // directory. Below this boundary every transfer component is checked.
    let Ok(download_root) = std::fs::canonicalize(download_root) else {
        return Vec::new();
    };
    records
        .iter()
        .filter(|record| matches!(record.status.as_str(), "running" | "queued" | "paused"))
        .filter_map(|record| {
            // The id becomes one directory component. Never let a persisted
            // or manually edited state file turn discovery into path traversal.
            if record.id.is_empty()
                || record.id == "."
                || record.id == ".."
                || record.id.contains('/')
                || record.id.contains('\\')
            {
                return None;
            }
            // A legacy record has no reliable vendor filename identity. Its
            // mutable catalog size is deliberately not a fallback: guessing
            // it could attach another transfer's partial to this record.
            let directory_path = existing_transfer_directory(&download_root, &record.id)
                .unwrap_or_else(|| download_root.join(&record.id));
            let directory_meta = std::fs::symlink_metadata(&directory_path).ok()?;
            if !directory_meta.file_type().is_dir() {
                return None;
            }
            let directory = directory_path.to_string_lossy();
            let (size, partial_len) = crate::partial_identity::resumable_partial(
                &record.user,
                &record.remote_path,
                record.transfer_size,
                &directory,
            )
            .ok()??;
            Some((record.id.clone(), size, partial_len))
        })
        .collect()
}

fn restore_startup_queue(
    state: &mut State,
    pending: Vec<(String, String, String, u64)>,
    download_root: &str,
) -> (Vec<(String, u64, u64)>, usize, usize) {
    let candidates = discover_resumable_partials(download_root, &state.downloads());
    // Discovery has authenticated the full peer/path binding on disk. Adopt
    // that size before the conservative State API verifies candidate equality.
    for (id, size, _) in &candidates {
        state.update_download(id, |record| {
            record.transfer_size = Some(*size);
        });
    }
    let pending = pending
        .into_iter()
        .filter(|(id, _, _, _)| {
            if id.is_empty() || id == "." || id == ".." || id.contains(['/', '\\']) {
                return false;
            }
            let Some(record) = state.download(id) else {
                return false;
            };
            let was_started = record.status == "running" || record.bytes_downloaded > 0;
            !was_started || candidates.iter().any(|(candidate, _, _)| candidate == id)
        })
        .collect();
    let restored = state.restore_pending(pending);
    let _resumed = state.restore_partials(&candidates);
    let salvaged = salvage_full_size_partials(state, download_root, &candidates);
    let interrupted = state.fail_interrupted();
    if salvaged > 0 {
        info!("salvage после рестарта: {salvaged} завершённых при обрыве загрузок сохранены");
    }
    (candidates, restored, interrupted)
}

/// fsync a directory so a rename survives process death — the same durability
/// the vendor applies around its own promotion.
fn sync_directory(directory: &std::path::Path) -> std::io::Result<()> {
    #[cfg(test)]
    if SYNC_DIRECTORY_FAILURE.swap(false, std::sync::atomic::Ordering::SeqCst) {
        return Err(std::io::Error::other("injected directory fsync failure"));
    }
    std::fs::File::open(directory)?.sync_all()
}

#[cfg(test)]
static SYNC_DIRECTORY_FAILURE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// FLAC signature gate keyed on the FINAL name: a partial named
/// `<name>.<hash>.part` would otherwise bypass `verify_download_sized`'s
/// extension check entirely and salvage arbitrary bytes as a FLAC.
fn verify_signature_by_final_name(part: &std::path::Path, final_name: &str) -> Result<(), String> {
    let ext = final_name
        .rsplit('.')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    if ext != "flac" {
        return Ok(());
    }
    let mut file = std::fs::File::open(part).map_err(|error| format!("не открылся: {error}"))?;
    let mut header = [0u8; 4];
    std::io::Read::read_exact(&mut file, &mut header)
        .map_err(|_| "обрезан: нет сигнатуры FLAC".to_owned())?;
    if &header != b"fLaC" {
        return Err("не FLAC (нет сигнатуры fLaC)".to_owned());
    }
    Ok(())
}

/// Salvage interrupted transfers that already hold every byte: the vendor
/// wrote a durable manifest, the payload reached its full size, and the
/// process died before the partial could be renamed to the final file — or
/// after the rename, before the Completed outcome reached the state file.
/// Validation is the same gate a normal completion passes, so a salvaged file
/// is never weaker than a routinely accepted one. The manifest is required;
/// the legacy exact-size path gains no new trust. Returns how many records
/// were rescued.
fn salvage_full_size_partials(
    state: &mut State,
    download_root: &str,
    candidates: &[(String, u64, u64)],
) -> usize {
    let Ok(root) = std::fs::canonicalize(download_root) else {
        return 0;
    };
    let mut salvaged = 0usize;
    for record in state.downloads() {
        if !matches!(record.status.as_str(), "running" | "queued")
            || candidates.iter().any(|(id, _, _)| *id == record.id)
        {
            continue;
        }
        // The id becomes one directory component; never let a persisted state
        // file turn salvage into path traversal.
        if record.id.is_empty()
            || record.id == "."
            || record.id == ".."
            || record.id.contains('/')
            || record.id.contains('\\')
        {
            continue;
        }
        let directory =
            existing_transfer_directory(&root, &record.id).unwrap_or_else(|| root.join(&record.id));
        // Same symlink hygiene as resume discovery: a symlinked id entry is
        // not a transfer directory.
        let Ok(directory_meta) = std::fs::symlink_metadata(&directory) else {
            continue;
        };
        if !directory_meta.is_dir() {
            continue;
        }
        let dir = directory.to_string_lossy().into_owned();
        let tail = record
            .remote_path
            .rsplit(['\\', '/'])
            .next()
            .unwrap_or_default();
        if tail.is_empty() {
            continue;
        }
        let target = directory.join(tail);
        let adopted: Option<(std::path::PathBuf, u64)> =
            match crate::partial_identity::salvageable_full_size(
                &record.user,
                &record.remote_path,
                &dir,
            ) {
                // Pre-rename window: the partial holds every byte and the
                // manifest authenticates it. No basename flock here: the only
                // writer process died before this point, releasing its lock.
                Ok(Some(size)) => {
                    let Some(part) = crate::partial_identity::part_path_for(
                        &record.user,
                        &record.remote_path,
                        size,
                        &dir,
                    ) else {
                        continue;
                    };
                    let part = std::path::PathBuf::from(part);
                    // The partial's own extension is ".part": the FLAC gate
                    // must be keyed on the final name instead.
                    if verify_download_sized(&part, size).is_err()
                        || verify_signature_by_final_name(&part, tail).is_err()
                    {
                        continue;
                    }
                    if target.exists() {
                        // Both names present is anomalous: adopt the final
                        // file if it validates, never overwrite it by rename.
                        if verify_download_sized(&target, size).is_ok() {
                            Some((target, size))
                        } else {
                            continue;
                        }
                    } else if std::fs::rename(&part, &target).is_err() {
                        continue;
                    } else {
                        // The rename already happened: the adoption must not
                        // hinge on the fsync. A failed dir sync only weakens
                        // POWER-CUT durability — outside the stated boundary —
                        // and the next startup re-adopts the same file through
                        // the post-rename arm. Never orphan a promoted file.
                        if let Err(error) = sync_directory(&directory) {
                            warn!("salvage: fsync каталога не удался ({error}); файл уже переименован");
                        }
                        Some((target, size))
                    }
                }
                // Post-rename window: the vendor renamed the payload and the
                // manifest is retained; only the state file missed the news.
                Ok(None) => {
                    let manifest_size = crate::partial_identity::durable_partial_size(
                        &record.user,
                        &record.remote_path,
                        &dir,
                    )
                    .ok()
                    .flatten();
                    let Some(size) = manifest_size else {
                        continue;
                    };
                    let Ok(meta) = std::fs::metadata(&target) else {
                        continue;
                    };
                    if meta.len() != size || verify_download_sized(&target, size).is_err() {
                        continue;
                    }
                    Some((target, size))
                }
                Err(_) => continue,
            };
        let Some((path, size)) = adopted else {
            continue;
        };
        let committed = state
            .update_download_with(&record.id, |record| {
                if !matches!(record.status.as_str(), "running" | "queued") {
                    return false;
                }
                record.status = "succeeded".to_owned();
                record.mark_finished();
                record.error = None;
                record.size = size;
                record.transfer_size = Some(size);
                record.bytes_downloaded = size;
                record.local_path = Some(path.to_string_lossy().into_owned());
                true
            })
            .unwrap_or(false);
        if committed {
            state.bump_completed();
            // A crash could leave the id in the persisted pending queue while
            // its record still said queued/bytes 0. The drain would skip it on
            // the status guard, but a salvaged record must not linger as queue
            // filler — prune it with the commit.
            state.drop_pending(&record.id);
            salvaged += 1;
            info!(
                "salvage: загрузка {} остановлена после последнего байта — файл сохранён",
                record.id
            );
        }
    }
    salvaged
}

#[cfg(test)]
mod resume_discovery_tests {
    use super::*;

    fn record(id: &str, status: &str, size: u64, transfer_size: Option<u64>) -> DownloadRecord {
        DownloadRecord {
            id: id.into(),
            user: "peer".into(),
            remote_path: "music\\song.flac".into(),
            size,
            expected_size: size,
            transfer_size,
            status: status.into(),
            priority: 5,
            bytes_downloaded: 0,
            local_path: None,
            error: None,
            created_at: 1,
            query: None,
            retry_of: None,
            retry_family: None,
            destination: None,
            batch_id: None,
            queue_position: None,
            attribs: crate::state::AudioAttribs::default(),
            started_at: None,
            finished_at: None,
        }
    }

    fn test_root(label: &str) -> std::path::PathBuf {
        let base = std::env::temp_dir();
        let root = base.join(format!("slskrd-resume-{label}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn startup_recovery_restores_partial_and_marks_orphan_failed() {
        let root = test_root("startup");
        let dir = root.join("resume");
        std::fs::create_dir_all(&dir).unwrap();
        let partial = crate::partial_identity::part_path_for(
            "peer",
            "music\\song.flac",
            100,
            &dir.to_string_lossy(),
        )
        .unwrap();
        std::fs::write(&partial, vec![7u8; 40]).unwrap();
        let mut state = State::default();
        state.put_download(record("resume", "running", 40, Some(100)));
        state.put_download(record("orphan", "running", 40, Some(100)));
        let pending = vec![(
            "resume".into(),
            "peer".into(),
            "music\\song.flac".into(),
            40,
        )];

        let (candidates, restored, interrupted) =
            restore_startup_queue(&mut state, pending, root.to_str().unwrap());

        assert_eq!(candidates, vec![("resume".into(), 100, 40)]);
        assert_eq!(restored, 1);
        assert_eq!(interrupted, 1);
        assert_eq!(state.pending_len(), 1);
        assert_eq!(state.download("resume").unwrap().status, "queued");
        assert_eq!(state.download("resume").unwrap().bytes_downloaded, 40);
        assert_eq!(state.download("orphan").unwrap().status, "failed");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn discovery_rejects_legacy_identity_and_symlink_paths() {
        let root = test_root("safe");
        let dir = root.join("good");
        std::fs::create_dir_all(&dir).unwrap();
        let mut legacy = record("good", "running", 40, None);
        assert!(discover_resumable_partials(root.to_str().unwrap(), &[legacy.clone()]).is_empty());
        legacy.id = "../outside".into();
        assert!(discover_resumable_partials(root.to_str().unwrap(), &[legacy]).is_empty());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&dir, root.join("link")).unwrap();
            let linked = record("link", "running", 40, Some(100));
            assert!(discover_resumable_partials(root.to_str().unwrap(), &[linked]).is_empty());
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn discovers_only_nonempty_partial_with_original_transfer_size() {
        let root =
            std::env::temp_dir().join(format!("slskrd-resume-discovery-{}", uuid::Uuid::new_v4()));
        let dir = root.join("active");
        std::fs::create_dir_all(&dir).unwrap();
        let partial = crate::partial_identity::part_path_for(
            "peer",
            "music\\song.flac",
            100,
            &dir.to_string_lossy(),
        )
        .unwrap();
        std::fs::write(&partial, vec![1u8; 40]).unwrap();
        let found = discover_resumable_partials(
            root.to_str().unwrap(),
            &[record("active", "running", 40, Some(100))],
        );
        assert_eq!(found, vec![("active".into(), 100, 40)]);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn ignores_empty_or_complete_partial_and_terminal_records() {
        let root =
            std::env::temp_dir().join(format!("slskrd-resume-discovery-{}", uuid::Uuid::new_v4()));
        let dir = root.join("active");
        std::fs::create_dir_all(&dir).unwrap();
        let partial = crate::partial_identity::part_path_for(
            "peer",
            "music\\song.flac",
            100,
            &dir.to_string_lossy(),
        )
        .unwrap();
        std::fs::write(&partial, vec![1u8; 100]).unwrap();
        assert!(discover_resumable_partials(
            root.to_str().unwrap(),
            &[record("active", "running", 100, Some(100))]
        )
        .is_empty());
        assert!(discover_resumable_partials(
            root.to_str().unwrap(),
            &[record("active", "failed", 40, Some(100))]
        )
        .is_empty());
        let _ = std::fs::remove_dir_all(root);
    }
}

#[cfg(test)]
#[path = "engine_block_a_tests.rs"]
mod block_a_tests;

#[cfg(test)]
#[path = "engine_p1_tests.rs"]
mod p1_tests;

#[cfg(test)]
#[path = "engine_persistence_tests.rs"]
mod persistence_tests;

#[cfg(test)]
#[path = "engine_resume_tests.rs"]
mod resume_tests;

#[cfg(test)]
#[path = "engine_folder_tests.rs"]
mod folder_tests;

#[cfg(test)]
#[path = "engine_delete_tests.rs"]
mod delete_tests;

impl Engine {
    pub async fn start(config: Config) -> Result<Self, String> {
        // ⛔ Одна очередь на всё — долгий поиск задерживает скачивание.
        // Две: urgent (скачать) и normal (искать).
        let (tx_urgent, rx_urgent) = mpsc::sync_channel(QUEUE_CAPACITY);
        let (tx_normal, rx_normal) = mpsc::sync_channel(QUEUE_CAPACITY);
        let mut state = initial_state(&config);

        std::fs::create_dir_all(&config.download_dir)
            .map_err(|error| format!("mkdir {}: {error}", config.download_dir))?;

        let settings = ClientSettings {
            server_address: parse_server(&config.server_address)?,
            enable_listen: config.listen_port != 0,
            listen_port: config.listen_port,
            shared_directories: config.share_dirs.clone(),
            ..ClientSettings::new(config.username.clone(), config.password.clone())
        };

        // История загрузок переживает перезапуск демона.
        let state_dir = std::path::PathBuf::from(&config.state_dir);
        let store = Store::new(&state_dir);
        // Заполнение и подрезка меняют структуру состояния — делаем это ДО
        // того, как оно уйдёт в Arc и станет доступно HTTP.
        // Read the history/queue pair once. Any unreadable/corrupt snapshot
        // aborts startup BEFORE migration or saving can overwrite evidence.
        let snapshot = store.load_snapshot().map_err(|error| error.to_string())?;
        // Счётчики доставок живут в памяти процесса, поэтому до этой строки
        // после рестарта они показывали ноль, хотя доставки были.
        state.webhooks.seed(
            snapshot.webhook_deliveries_total,
            snapshot.webhook_failures_total,
        );
        state.restore_peers(snapshot.peers);
        for record in snapshot.downloads {
            state.put_download(record);
        }
        // Старая история могла накопиться до сотен записей — подрезаем на старте.
        state.trim_history(200);
        // Очередь ожидания переживает рестарт: без этого поставленные, но не
        // начатые загрузки просто исчезали.
        let (candidates, restored, interrupted) =
            restore_startup_queue(&mut state, snapshot.pending, &config.download_dir);
        if restored > 0 {
            info!("очередь восстановлена после рестарта: {restored}");
        }
        let resumed = candidates
            .iter()
            .filter(|(id, _, _)| {
                state
                    .download(id)
                    .is_some_and(|record| record.status == "queued")
            })
            .count();
        if resumed > 0 {
            info!("возобновление после рестарта: {resumed} загрузок с сохранённым .part");
        }
        if interrupted > 0 {
            warn!("помечено прерванными ({interrupted}): передача умерла вместе с процессом");
        }
        persist_state(&state, &store)?;
        // Мусор от прошлых обрывов: .part, которым уже не суждено докачаться.
        verify_shares(&config);
        let protected: std::collections::HashSet<_> = candidates
            .iter()
            .filter_map(|(id, size, _)| {
                let directory =
                    existing_transfer_directory(std::path::Path::new(&config.download_dir), id)
                        .unwrap_or_else(|| std::path::Path::new(&config.download_dir).join(id));
                crate::partial_identity::part_path_for(
                    &state.download(id)?.user,
                    &state.download(id)?.remote_path,
                    *size,
                    &directory.to_string_lossy(),
                )
                .map(std::path::PathBuf::from)
            })
            .collect();
        let removed =
            clean_stale_parts_except(&config.download_dir, STALE_PART_SECONDS, &protected);
        if removed > 0 {
            info!("удалено недокачанных .part на старте: {removed}");
        }

        let mut client = Client::with_settings(settings);
        client
            .connect()
            .map_err(|error| format!("connect: {error}"))?;
        // ⛔ `login()` отдаёт `Result<bool>`, и `Ok(false)` — это ОТКАЗ, а не
        // успех: сервер не дал сессию (занятое имя, неверный пароль, старая
        // сессия ещё жива). Проверка только `is_err()` печатала «вход
        // выполнен» без сессии, и дальше поиск молча отдавал пусто.
        match client.login().map_err(|error| format!("login: {error}"))? {
            true => {}
            false => {
                return Err(
                    "сервер отклонил вход (Ok(false)): имя занято, пароль неверен \
                     или старая сессия ещё держится"
                        .to_owned(),
                )
            }
        }
        info!("вход выполнен: {}", config.username);

        // ⛔ Потолок пула пиров держим ВНУТРИ библиотеки.
        //
        // Она заводит поток-актор на каждого пира, отдавшего результаты поиска,
        // и отпускает его лишь после 5 минут простоя — а наше ленивое
        // переподключение его будит, поэтому пул сам не схлопывается
        // (замер: 1037 после трёх поисков -> плато 525 навсегда).
        //
        // При переполнении реестр выселяет самый старый НЕзанятый актор и тот
        // завершается. Пиры с активной передачей защищены от выселения
        // (`protected_peers`), так что загрузкам потолок не мешает.
        client.set_max_peers(MAX_PEERS);

        let cancel = client.cancel_handle();
        let control = Arc::new(WorkerControl::default());
        let control_for_worker = control.clone();
        let state = Arc::new(state);
        let state_for_worker = state.clone();
        let worker_config = config.clone();
        let store_for_worker = store.clone();
        let client = Arc::new(std::sync::RwLock::new(client));
        let client_for_worker = client.clone();

        // Один поток на весь блокирующий движок. Два потока в tokio остаются
        // под HTTP — так демон держится в считанных десятках мегабайт.
        let worker = std::thread::Builder::new()
            .name("slskrd-engine".to_owned())
            .spawn(move || {
                run_engine(
                    client_for_worker,
                    rx_urgent,
                    rx_normal,
                    state_for_worker,
                    store_for_worker,
                    worker_config,
                    control_for_worker,
                )
            })
            .map_err(|error| format!("spawn engine: {error}"))?;

        // ⛔ Недоставленные события прошлой жизни досылаем сразу: рестарт между
        // терминальным исходом и отправкой раньше означал потерю события.
        replay_outbox(&state, &config, std::time::Duration::ZERO);

        Ok(Self {
            tx_urgent,
            tx_normal,
            state,
            config,
            store,
            cancel,
            client: Some(client),
            live_searches: Default::default(),
            control,
            worker: std::sync::Mutex::new(Some(worker)),
            started_at: std::time::Instant::now(),
        })
    }

    /// A failed save is visible independently from network/search errors.
    pub fn persistence_error(&self) -> Option<String> {
        self.store.health_error()
    }

    /// Потеряна ли сессия прямо сейчас и почему: тот же факт, что видит сторож
    /// сессии (`Client::session_loss()`), в машинном виде для `/api/status`.
    /// `None` — сессия жива (или клиент ещё не создан).
    pub fn session_loss(&self) -> Option<&'static str> {
        let client = self.client.as_ref()?;
        let guard = client.read().unwrap_or_else(|p| p.into_inner());
        session_loss(&guard).map(|loss| match loss {
            SessionLoss::Displaced => "displaced",
            SessionLoss::Disconnected => "disconnected",
        })
    }

    /// Поиск без обрезки — внутренний, для автоподбора.
    pub async fn search(&self, query: String) -> Result<Vec<SearchHit>, String> {
        self.search_with_options(query, None, None)
            .await
            .map(|outcome| outcome.hits)
    }

    /// Живой (SSE) поиск: результат копится в фоне, HTTP-поток забирает
    /// снимки по мере прихода ответов пиров и не держит воркер движка.
    pub fn start_live_search(
        &self,
        query: String,
        timeout: Option<std::time::Duration>,
    ) -> Result<LiveSearch, LiveSearchStartError> {
        let Some(client) = self.client.clone() else {
            return Err(LiveSearchStartError::Unavailable(
                "живой поиск недоступен: клиент движка не инициализирован".to_owned(),
            ));
        };
        let mut budget = std::time::Duration::from_secs(self.config.search_timeout_seconds);
        if let Some(requested) = timeout {
            budget = budget.min(requested);
        }
        if budget.is_zero() {
            return Err(LiveSearchStartError::Unavailable(
                "timeout_seconds должен быть больше нуля".to_owned(),
            ));
        }
        if self
            .live_searches
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel)
            >= MAX_LIVE_SEARCHES
        {
            self.live_searches
                .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
            return Err(LiveSearchStartError::TooMany {
                limit: MAX_LIVE_SEARCHES,
            });
        }
        let mut live = LiveSearch::new(query, budget);
        live.slot = Some(self.live_searches.clone());
        // Регистрируем флаг отмены: реконнект снимет поиск, чтобы получить
        // `write`-замок клиента, который этот поток держит на всё время стрима.
        self.state.register_live_search(&live.shared.cancel);
        let shared = live.shared();
        let poll_client = client.clone();
        let poll_shared = shared.clone();
        let poller = std::thread::Builder::new()
            .name("slskrd-live-poll".to_owned())
            .spawn(move || live_search_poll(poll_client, poll_shared));
        if poller.is_err() {
            live.cancel();
            return Err(LiveSearchStartError::Unavailable(
                "не удалось запустить поток опроса живого поиска".to_owned(),
            ));
        }
        let run_shared = shared.clone();
        let runner = std::thread::Builder::new()
            .name("slskrd-live-search".to_owned())
            .spawn(move || {
                let result = {
                    let guard = client.read().unwrap_or_else(|p| p.into_inner());
                    guard.search_with_cancel(
                        &run_shared.query,
                        budget,
                        Some(run_shared.cancel.clone()),
                    )
                };
                let final_hits = result
                    .map(|responses| {
                        responses
                            .into_iter()
                            .flat_map(response_hits)
                            .collect::<Vec<_>>()
                    })
                    .map_err(|error| error.to_string());
                // ⛔ Итог и `done` публикуются под замком `hits`: поток опроса
                // дописывает свежие ответы под тем же замком и только пока
                // `done` не выставлен. Иначе он мог дописать уже учтённые
                // ответы ПОСЛЕ финального списка — дубли в событии `done`.
                publish_live_result(&run_shared, final_hits);
            });
        if runner.is_err() {
            shared
                .cancel
                .store(true, std::sync::atomic::Ordering::Release);
            shared
                .done
                .store(true, std::sync::atomic::Ordering::Release);
            return Err(LiveSearchStartError::Unavailable(
                "не удалось запустить поток живого поиска".to_owned(),
            ));
        }
        Ok(live)
    }

    /// Поиск с индивидуальным таймаутом и флагом отмены (slskd-слой).
    pub async fn search_with_options(
        &self,
        query: String,
        timeout: Option<std::time::Duration>,
        cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    ) -> Result<SearchOutcome, String> {
        let (reply, rx) = tokio::sync::oneshot::channel();
        let caller = self.enqueue(
            &self.tx_normal,
            Command::Search {
                query,
                timeout,
                cancel,
                reply,
            },
        )?;
        caller.wait(rx).await
    }

    pub async fn download(
        &self,
        user: String,
        remote_path: String,
        size: u64,
    ) -> Result<String, String> {
        self.download_to_attribs(user, remote_path, size, None, None, AudioAttribs::default())
            .await
    }

    /// То же, но с метаданными выбранного файла (из поиска/каталога).
    pub async fn download_with_attribs(
        &self,
        user: String,
        remote_path: String,
        size: u64,
        attribs: AudioAttribs,
    ) -> Result<String, String> {
        self.download_to_attribs(user, remote_path, size, None, None, attribs)
            .await
    }

    /// То же, но с slskd-совместимым стейджингом: файл после приёмки
    /// переезжает в `<v0_download_dir>/<destination>/`, а `batch_id`
    /// отдаётся клиенту в прогрессе (`batchId`).
    pub async fn download_to(
        &self,
        user: String,
        remote_path: String,
        size: u64,
        destination: Option<String>,
        batch_id: Option<String>,
    ) -> Result<String, String> {
        self.download_to_attribs(
            user,
            remote_path,
            size,
            destination,
            batch_id,
            AudioAttribs::default(),
        )
        .await
    }

    async fn download_to_attribs(
        &self,
        user: String,
        remote_path: String,
        size: u64,
        destination: Option<String>,
        batch_id: Option<String>,
        attribs: AudioAttribs,
    ) -> Result<String, String> {
        let (reply, rx) = tokio::sync::oneshot::channel();
        let caller = self.enqueue(
            &self.tx_urgent,
            Command::Download {
                user,
                remote_path,
                size,
                destination,
                batch_id,
                attribs,
                reply,
            },
        )?;
        caller.wait(rx).await
    }

    /// Положить команду в канал, не блокируя tokio-воркер.
    ///
    /// ⛔ `SyncSender::send` блокирующий: при полном канале он замораживает
    /// воркер и с ним весь HTTP (так у нас уже «висели» загрузки на нуле).
    /// `try_send` превращает «канал полон» во внятную ошибку немедленно.
    fn enqueue(&self, tx: &mpsc::SyncSender<Queued>, command: Command) -> Result<Caller, String> {
        self.control.check()?;
        let queued = Queued::new(command, std::time::Instant::now());
        let caller = Caller(queued.request.clone());
        tx.try_send(queued).map_err(|error| match error {
            mpsc::TrySendError::Full(_) => "очередь движка переполнена".to_owned(),
            mpsc::TrySendError::Disconnected(_) => "движок остановлен".to_owned(),
        })?;
        Ok(caller)
    }

    /// Повторить проваленную загрузку (с другим пиром).
    pub async fn retry(&self, id: String) -> Result<String, String> {
        let (reply, rx) = tokio::sync::oneshot::channel();
        let caller = self.enqueue(&self.tx_urgent, Command::Retry { id, reply })?;
        caller.wait(rx).await
    }

    /// Поставить загрузку на паузу (сохранить `.part`, освободить слот).
    pub async fn pause(&self, id: String) -> Result<PauseOutcome, String> {
        let (reply, rx) = tokio::sync::oneshot::channel();
        let caller = self.enqueue(&self.tx_urgent, Command::Pause { id, reply })?;
        caller.wait(rx).await
    }

    /// Возобновить приостановленную загрузку: вернуть в очередь на докачку.
    pub async fn resume(&self, id: String) -> Result<ResumeOutcome, String> {
        let (reply, rx) = tokio::sync::oneshot::channel();
        let caller = self.enqueue(&self.tx_urgent, Command::Resume { id, reply })?;
        caller.wait(rx).await
    }

    /// Изменить приоритет записи (`0..=9`, больше — раньше).
    pub async fn set_priority(&self, id: &str, priority: u8) -> Result<PriorityOutcome, String> {
        let outcome = self.state.set_priority(id, priority);
        if matches!(outcome, PriorityOutcome::Updated(_)) {
            persist_state(&self.state, &self.store)?;
        }
        Ok(outcome)
    }

    /// Переставить очередь ожидания. Внешний `Result` — ошибка сохранения,
    /// внутренний — отказ валидации набора id.
    pub async fn reorder_queue(
        &self,
        ids: &[String],
    ) -> Result<Result<Vec<String>, ReorderError>, String> {
        match self.state.reorder_pending(ids) {
            Ok(order) => {
                persist_state(&self.state, &self.store)?;
                Ok(Ok(order))
            }
            Err(error) => Ok(Err(error)),
        }
    }

    /// Забанить/разбанить пира и сохранить книгу репутации на диск.
    pub async fn set_peer_ban(
        &self,
        user: &str,
        banned: bool,
        reason: Option<&str>,
    ) -> Result<(), String> {
        self.state.set_peer_ban(user, banned, reason);
        persist_state(&self.state, &self.store)
    }

    /// Close admission immediately, including while HTTP requests are draining.
    pub fn request_shutdown(&self) {
        self.control.stop();
    }

    pub fn is_stopping(&self) -> bool {
        self.control
            .stopping
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// The async request owns admission until the real result is returned.
    /// Dropping an HTTP future expires a still-unaccepted search/start.
    pub async fn download_best_async(
        &self,
        query: String,
        want_lossless: bool,
        avoid: Vec<String>,
    ) -> Result<String, String> {
        let (reply, rx) = tokio::sync::oneshot::channel();
        let caller = self.enqueue(
            &self.tx_urgent,
            Command::DownloadBestAsync {
                query,
                want_lossless,
                avoid,
                reply,
            },
        )?;
        caller.wait(rx).await
    }

    /// Листинг расшаренного каталога пира. Обычная очередь: это не старт
    /// загрузки, задержка за поиском допустима.
    pub async fn browse(&self, user: String) -> Result<Vec<FolderEntry>, String> {
        self.browse_within(user, None).await
    }

    /// То же, но с бюджетом ожидания ответа пира. `None` — админский
    /// `browse_timeout_seconds`. HTTP-слой даёт свой (меньший) бюджет, чтобы
    /// ожидание в движке кончалось вместе с HTTP-вызовом: иначе после
    /// таймаута клиента движок ещё минуту отвечал бы «листинг уже запрошен».
    pub async fn browse_within(
        &self,
        user: String,
        timeout: Option<std::time::Duration>,
    ) -> Result<Vec<FolderEntry>, String> {
        let (reply, rx) = tokio::sync::oneshot::channel();
        let caller = self.enqueue(
            &self.tx_normal,
            Command::Browse {
                user,
                timeout,
                reply,
            },
        )?;
        caller.wait(rx).await
    }

    /// Содержимое одной папки пира.
    pub async fn folder_contents(
        &self,
        user: String,
        folder: String,
    ) -> Result<FolderEntry, String> {
        self.folder_contents_within(user, folder, None).await
    }

    /// Содержимое одной папки с бюджетом ответа — см. [`Engine::browse_within`].
    pub async fn folder_contents_within(
        &self,
        user: String,
        folder: String,
        timeout: Option<std::time::Duration>,
    ) -> Result<FolderEntry, String> {
        let (reply, rx) = tokio::sync::oneshot::channel();
        let caller = self.enqueue(
            &self.tx_normal,
            Command::FolderContents {
                user,
                folder,
                timeout,
                reply,
            },
        )?;
        caller.wait(rx).await
    }

    /// Бюджет одного HTTP-вызова листинга: админский `browse_timeout_seconds`,
    /// но не выше [`LISTING_BUDGET_CAP`]. Админский таймаут — про ожидание
    /// одного ответа пира (по умолчанию 90 с), а клиенты (`slskd_api` в
    /// soularr) ждут ответ 60 с и на большем просто рвут соединение.
    pub fn listing_budget(&self) -> std::time::Duration {
        listing_budget_secs(self.config.browse_timeout_seconds)
    }

    /// Заказ целой папки: срочная очередь — владелец ждёт, что пошло качаться.
    pub async fn download_folder(
        &self,
        user: String,
        folder: String,
    ) -> Result<FolderOrder, String> {
        let (reply, rx) = tokio::sync::oneshot::channel();
        let caller = self.enqueue(
            &self.tx_urgent,
            Command::DownloadFolder {
                user,
                folder,
                reply,
            },
        )?;
        caller.wait(rx).await
    }

    /// Список аплоадов текущей сессии.
    pub async fn uploads(&self) -> Result<Vec<soulseek_rs::types::UploadInfo>, String> {
        let (reply, rx) = tokio::sync::oneshot::channel();
        let caller = self.enqueue(&self.tx_urgent, Command::Uploads { reply })?;
        caller.wait(rx).await
    }

    /// Отменить отдачу файла или забыть завершённую запись.
    pub async fn cancel_upload(
        &self,
        user: String,
        filename: String,
        remove: bool,
    ) -> Result<bool, String> {
        let (reply, rx) = tokio::sync::oneshot::channel();
        let caller = self.enqueue(
            &self.tx_urgent,
            Command::CancelUpload {
                user,
                filename,
                remove,
                reply,
            },
        )?;
        caller.wait(rx).await
    }

    /// Присутствие пира у сервера Soulseek (Online / Away / Offline).
    pub async fn user_presence(&self, user: String) -> Result<String, String> {
        let (reply, rx) = tokio::sync::oneshot::channel();
        let caller = self.enqueue(&self.tx_urgent, Command::UserPresence { user, reply })?;
        caller.wait(rx).await
    }

    pub async fn shutdown(&self) -> Result<(), String> {
        self.shutdown_until(tokio::time::Instant::now() + COMMAND_MAX_WAIT)
            .await
    }

    async fn shutdown_until(&self, deadline: tokio::time::Instant) -> Result<(), String> {
        self.request_shutdown(); // independent of command queues, including a full urgent queue
        loop {
            {
                let mut worker = self.worker.lock().unwrap_or_else(|p| p.into_inner());
                if worker.as_ref().is_none_or(|handle| handle.is_finished()) {
                    let outcome = worker.take().map(|handle| handle.join());
                    self.cancel.cancel(); // only after the actual thread has finished (including Client::drop)
                    return match outcome {
                        Some(Err(_)) => Err("поток движка аварийно завершился".into()),
                        _ => self.persistence_error().map_or(Ok(()), |error| {
                            Err(format!("состояние не сохранено: {error}"))
                        }),
                    };
                }
            }
            if tokio::time::Instant::now() >= deadline {
                // Do not cancel the client under a live worker. main handles
                // this explicit failure with a non-successful process exit.
                return Err(
                    "таймаут остановки: поток движка ещё работает; клиент не отменён".into(),
                );
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }
}

/// Absolute budget from enqueue through search to side-effect admission.
/// After acceptance the caller waits for the actual result, never a false timeout.
const COMMAND_MAX_WAIT: std::time::Duration = std::time::Duration::from_secs(300);

/// Потолок бюджета HTTP-вызова листинга. `slskd_api` (и soularr на нём) по
/// умолчанию ждёт ответ 60 с (`request_timeout`) и на большем рвёт соединение
/// (`ReadTimeout`), помечая пира «broken». 20 с — втрое меньше клиентского
/// ожидания и вдвое меньше worst-case двух походов прежней реализации
/// (2 × `browse_timeout_seconds` = 180 с по умолчанию).
pub const LISTING_BUDGET_CAP: std::time::Duration = std::time::Duration::from_secs(20);

/// Бюджет HTTP-вызова листинга из админского `browse_timeout_seconds`:
/// не меньше секунды (ноль смысла не имеет) и не больше [`LISTING_BUDGET_CAP`].
fn listing_budget_secs(admin_secs: u64) -> std::time::Duration {
    std::time::Duration::from_secs(admin_secs.max(1)).min(LISTING_BUDGET_CAP)
}

#[cfg(test)]
mod listing_budget_tests {
    use super::*;

    #[test]
    fn budget_caps_the_admin_timeout_below_the_client_wait() {
        // Админский таймаут по умолчанию — 90 с, но клиент `slskd_api` ждёт
        // 60 с и на большем рвёт вызов: бюджет обязан быть ниже.
        assert_eq!(listing_budget_secs(90), LISTING_BUDGET_CAP);
        assert_eq!(listing_budget_secs(5), std::time::Duration::from_secs(5));
        // Ноль не превращается в «ждать вечно» и не даёт нулевой бюджет.
        assert_eq!(listing_budget_secs(0), std::time::Duration::from_secs(1));
        assert!(LISTING_BUDGET_CAP < std::time::Duration::from_secs(60));
    }
}

/// Бюджет одного ожидания ответа пира: явный от вызывающего или админский
/// `browse_timeout_seconds`.
fn peer_budget(requested: Option<std::time::Duration>, config: &Config) -> std::time::Duration {
    requested.unwrap_or_else(|| std::time::Duration::from_secs(config.browse_timeout_seconds))
}

/// Ёмкость каждого канала. Реальный трафик — единицы команд в минуту;
/// маленькая ёмкость делает переполнение заметным сразу, а не «потом».
const QUEUE_CAPACITY: usize = 128;

fn parse_server(value: &str) -> Result<PeerAddress, String> {
    let (host, port) = value
        .rsplit_once(':')
        .ok_or_else(|| format!("server_address должен быть host:port, получено {value}"))?;
    let port: u16 = port.parse().map_err(|_| format!("порт: {port}"))?;
    Ok(PeerAddress::new(host.to_owned(), port))
}

/// Забрать следующую команду: сначала приоритетная очередь, потом обычная.
///
/// `None` — команды не пришло за отведённое время (движок простаивает),
/// `Some(None)` — обе очереди закрыты, пора выходить.
pub fn next_command(
    urgent: &mpsc::Receiver<Queued>,
    normal: &mpsc::Receiver<Queued>,
    wait: std::time::Duration,
) -> Option<Option<Queued>> {
    let deadline = std::time::Instant::now() + wait;
    loop {
        // Приоритет проверяем КАЖДЫЙ раз: пока ждали обычную, могла прийти срочная.
        match urgent.try_recv() {
            Ok(queued) => return Some(Some(queued)),
            Err(mpsc::TryRecvError::Disconnected) => return Some(None),
            Err(mpsc::TryRecvError::Empty) => {}
        }
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return None;
        }
        match normal.recv_timeout(left.min(std::time::Duration::from_millis(200))) {
            Ok(queued) => return Some(Some(queued)),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                // Обычная очередь закрыта — но приоритетная могла остаться живой.
                return match urgent.try_recv() {
                    Ok(queued) => Some(Some(queued)),
                    Err(mpsc::TryRecvError::Empty) => None,
                    Err(mpsc::TryRecvError::Disconnected) => Some(None),
                };
            }
        }
    }
}

/// Сколько поисков может идти одновременно. Библиотека поднимает поток-актор на
/// каждого пира из ответов, поэтому «сколько пришло» не годится: два поиска — это
/// уже десятки новых пиров (см. `PeerBacklog`).
const MAX_SEARCH_THREADS: usize = 2;

/// Запас к бюджету живого поиска до абсолютного дедлайна: сам поиск обязан
/// закончиться раньше, а запас покрывает публикацию последних ответов.
const LIVE_SEARCH_DEADLINE_SLACK: std::time::Duration = std::time::Duration::from_secs(10);

/// Счётчик разрешений на поток поиска. Разрешение возвращается в `Drop`, поэтому
/// паника внутри поиска не «съедает» слот навсегда.
struct SearchGate {
    free: std::sync::Mutex<usize>,
}

impl SearchGate {
    fn new(capacity: usize) -> Self {
        Self {
            free: std::sync::Mutex::new(capacity),
        }
    }

    fn try_acquire(self: &std::sync::Arc<Self>) -> Option<SearchPermit> {
        let mut free = self.free.lock().unwrap_or_else(|p| p.into_inner());
        if *free == 0 {
            return None;
        }
        *free -= 1;
        Some(SearchPermit { gate: self.clone() })
    }
}

/// Разрешение на поиск: возвращается в счётчик при выходе из потока.
struct SearchPermit {
    gate: std::sync::Arc<SearchGate>,
}

impl Drop for SearchPermit {
    fn drop(&mut self) {
        let mut free = self.gate.free.lock().unwrap_or_else(|p| p.into_inner());
        *free += 1;
    }
}

/// Выполнить поиск в отдельном потоке: петля движка не должна ждать его ни
/// секунды — иначе на всё время поиска стоят очередь загрузок, проверка
/// зависаний и обработка отмен (до 300 с при большом окне).
#[allow(clippy::too_many_arguments)]
fn spawn_search(
    queued: Queued,
    client: Arc<std::sync::RwLock<Client>>,
    state: Arc<State>,
    config: Config,
    seen_away: Arc<std::sync::Mutex<PeerBacklog>>,
    control: Arc<WorkerControl>,
    permit: SearchPermit,
) {
    let Command::Search {
        query,
        timeout,
        cancel,
        reply,
    } = queued.command
    else {
        return;
    };
    let request = queued.request;
    let spawned = std::thread::Builder::new()
        .name("slskrd-search".to_owned())
        .spawn(move || {
            let operation = Operation {
                control: &control,
                request: Some(&request),
            };
            let outcome = match operation.check() {
                Err(reason) => Err(reason),
                Ok(()) => {
                    let guard = client.read().unwrap_or_else(|p| p.into_inner());
                    match search(&guard, &query, timeout, cancel, &config, &operation) {
                        Ok(outcome) => {
                            {
                                let mut backlog =
                                    seen_away.lock().unwrap_or_else(|e| e.into_inner());
                                for hit in &outcome.hits {
                                    backlog.push(hit.user.clone());
                                }
                                for peer in &outcome.locked_peers {
                                    backlog.push(peer.user.clone());
                                }
                            }
                            state.set_search(outcome.hits.clone());
                            Ok(outcome)
                        }
                        Err(error) => {
                            state.set_error(Some(error.clone()));
                            Err(error)
                        }
                    }
                }
            };
            let _ = reply.send(outcome);
            drop(permit);
        });
    if let Err(error) = spawned {
        // Поток не поднялся: вызывающий получит отменённый канал и свой таймаут,
        // но хотя бы это видно в журнале, а не выглядит как «поиск без ответа».
        warn!("не удалось запустить поток поиска: {error}");
    }
}

fn run_engine(
    client: Arc<std::sync::RwLock<Client>>,
    rx_urgent: mpsc::Receiver<Queued>,
    rx_normal: mpsc::Receiver<Queued>,
    state: Arc<State>,
    store: Store,
    config: Config,
    control: Arc<WorkerControl>,
) {
    // Библиотека держит П-подключение каждому пиру, который отдал результаты
    // поиска (BROWSE_PROTECT_WINDOW), и сама его не отпускает: поток-актор
    // живёт до Retire (30 с) или до пяти минут простоя, а таймаут поиска их
    // не помечает. Каждый поиск добавляет 2–3 десятка новых пиров, за сутки
    // набегает >1500 потоков: сначала память (256 КБ стека на поток), потом
    // `spawn peer actor: os error 11 (EAGAIN)` — и демон теряет пиров и сессию.
    //
    // Поэтому сами подтягиваем пиров лениво: каждые SEEN_AWAY_EVERY секунд
    // просим адрес у всех, кто пришёл после прошлого раза. Запрос у сервера
    // заново запускает создание актора (а он уже есть — регистр обновит его).
    let seen_away: std::sync::Arc<std::sync::Mutex<PeerBacklog>> =
        std::sync::Arc::new(std::sync::Mutex::new(PeerBacklog::default()));
    let mut last_scan = std::time::Instant::now();
    let mut last_reconnect: Option<std::time::Instant> = None;
    let mut last_outbox_sweep = std::time::Instant::now();
    let mut last_stall_check = std::time::Instant::now();
    let mut last_logged_mb: u64 = 0;
    let mut pending_peer_waits: Vec<PendingPeerWait> = Vec::new();
    let mut pending_presence: Vec<PendingPresence> = Vec::new();
    // Поиски, ждущие свободного разрешения (не больше MAX_SEARCH_THREADS разом).
    let mut pending_searches: std::collections::VecDeque<Queued> =
        std::collections::VecDeque::new();
    // Заказы папок, растянутые по виткам (см. `FolderJob`).
    let mut folder_jobs: std::collections::VecDeque<FolderJob> = std::collections::VecDeque::new();
    let search_gate = std::sync::Arc::new(SearchGate::new(MAX_SEARCH_THREADS));
    loop {
        if control.check().is_err() {
            break;
        }
        // Виток виден тестам: они ждут прогресса петли по счётчику, а не по
        // `sleep`. В проде строки нет (`cfg(test)`).
        #[cfg(test)]
        session_test_seams::note_engine_pass();
        let background = Operation {
            control: &control,
            request: None,
        };
        // Запускаем отложенные поиски, пока есть разрешения. Петля их только
        // ставит в очередь и поднимает потоки — сама она не ждёт ни одного поиска.
        while !pending_searches.is_empty() {
            let Some(permit) = search_gate.try_acquire() else {
                break;
            };
            let Some(queued) = pending_searches.pop_front() else {
                drop(permit);
                break;
            };
            spawn_search(
                queued,
                client.clone(),
                state.clone(),
                config.clone(),
                seen_away.clone(),
                control.clone(),
                permit,
            );
        }
        {
            let guard = client.read().unwrap_or_else(|p| p.into_inner());
            let client_ref: &Client = &guard;
            pump_queue(client_ref, &state, &store, &config, &background);
            if control.check().is_err() {
                break;
            }
            poll_peer_waits(client_ref, &mut pending_peer_waits, &mut folder_jobs);
            // ⛔ Заказ папки — по одному старту за виток: иначе большой альбом
            // держал очередь загрузок, проверку зависаний и отмены всё время.
            if let Some(job) = folder_jobs.front_mut() {
                if job.step(client_ref, &state, &store, &config, &control) {
                    folder_jobs.pop_front();
                }
            }
            poll_presence_waits(client_ref, &mut pending_presence);
            // ⛔ Таймаут передач проверяется КАЖДЫЙ виток, а не только когда пришла
            // команда. Раньше `stalled_running` стоял в ветке исполнения команды:
            // сервис, в который ничего не приходит, не проверял простой никогда —
            // то есть механизм не работал ровно тогда, когда зависание и случается.
            // Раз в 5 с — это про запас: лишних блокировок состояния не даёт,
            // а зависшая передача видна за минуту даже при полной тишине.
            if last_stall_check.elapsed() >= STALL_CHECK_EVERY {
                last_stall_check = std::time::Instant::now();
                // Vendor stores queue positions but does not emit Queued on the
                // update channel. Observe confirmed remote waits before stall checks.
                for download in client_ref.get_all_downloads() {
                    observe_remote_queue(&state, &download);
                }
                let mut stuck = state
                    .stalled_running(config.transfer_timeout_seconds)
                    .unwrap_or_default();
                stuck.extend(state.expired_remote_queues(config.remote_queue_timeout_seconds));
                if !stuck.is_empty() {
                    for id in stuck {
                        if let Some(record) = state.download(&id) {
                            warn!(
                                "загрузка {id}: истёк бюджет прогресса или удалённой очереди — снимаю"
                            );
                            let ask = DeferredCancel {
                                user: record.user.clone(),
                                path: record.remote_path.clone(),
                                id: id.clone(),
                                was_queued: false,
                            };
                            let _ =
                                cancel_stuck(client_ref, &state, &store, &ask, &config.webhooks());
                        }
                    }
                }
            }
        }
        // Свип durable-очереди вебхуков: досылаем то, что не ушло с первой
        // попытки (приёмник поднялся позже демона) или отложилось лимитом
        // одновременных доставок. Свежие записи не трогаем — их несёт поток
        // `dispatch_webhooks`.
        if last_outbox_sweep.elapsed() >= OUTBOX_SWEEP_EVERY {
            last_outbox_sweep = std::time::Instant::now();
            // ⛔ Провалившаяся запись не повторялась: событие жило в памяти до
            // следующего изменения очереди, а рестарт его терял — хотя диск
            // давно исправен. Свип и есть та периодичность, которой не было.
            if state.outbox.durability().last_error.is_some() {
                state.outbox.flush();
            }
            replay_outbox(&state, &config, OUTBOX_SWEEP_AGE);
        }

        // Переподключение — единственная операция, которой нужен &mut Client.
        let session_lost = {
            let guard = client.read().unwrap_or_else(|p| p.into_inner());
            session_loss(&guard).is_some()
        };
        // ⛔ Сторож звался на каждом витке петли: при недоступном сервере это
        // connect+login каждые полсекунды — шум, нагрузка, и никакого толка.
        // Пробуем раз в RECONNECT_THROTTLE, пока сессия не вернётся.
        let reconnect_due =
            session_lost && last_reconnect.is_none_or(|at| at.elapsed() >= RECONNECT_THROTTLE);
        if reconnect_due {
            last_reconnect = Some(std::time::Instant::now());
            // ⛔ Живой поиск держит `read` клиента всё время стрима (минуты), а
            // реконнекту нужен `write`: бесконечное ожидание замка означало, что
            // сессия не восстанавливается, пока идёт поиск, — и всё это время
            // стоят загрузки. Снимаем поиски и даём им короткое окно выйти.
            let cancelled = state.cancel_live_searches();
            if cancelled > 0 {
                warn!(
                    "сессия потеряна: снимаю {cancelled} живых поисков, чтобы забрать замок на реконнект"
                );
                let deadline = std::time::Instant::now() + RECONNECT_LOCK_GRACE;
                while std::time::Instant::now() < deadline {
                    match client.try_write() {
                        Ok(guard) => {
                            drop(guard);
                            break;
                        }
                        Err(_) => std::thread::sleep(std::time::Duration::from_millis(50)),
                    }
                }
            }
            let mut guard = client.write().unwrap_or_else(|p| p.into_inner());
            supervise_session(&mut guard, &state, &store);
        }

        // Ждём команду не дольше секунды: освободившийся слот должен
        // подхватываться из очереди даже без новых запросов от API.
        let queued = match next_command(
            &rx_urgent,
            &rx_normal,
            std::time::Duration::from_millis(500),
        ) {
            Some(Some(queued)) => queued,
            Some(None) => break,
            None => {
                // Лениво подтягиваем пиров не чаще, чем раз в минуту.
                if last_scan.elapsed() >= std::time::Duration::from_secs(60) {
                    last_scan = std::time::Instant::now();
                    // ⛔ Без потолка список пополнялся всеми пирами из поиска
                    // (сотни), а разбирался медленнее — рос неограниченно.
                    let batch = {
                        let mut backlog = seen_away.lock().unwrap_or_else(|e| e.into_inner());
                        backlog.take_batch(RECONNECT_PER_MINUTE)
                    };
                    if let Some(dropped) = batch.dropped {
                        warn!(
                            "ленивое переподключение: отброшено {dropped} имён (список был полон)"
                        );
                    }
                    for user in batch.peers {
                        if control.check().is_err() {
                            break;
                        }
                        let guard = client.read().unwrap_or_else(|p| p.into_inner());
                        if let Err(error) = guard.connect_peer(&user) {
                            warn!("ленивое переподключение {user}: {error}");
                        }
                    }
                }
                if let Some(mb) = thread_count_mb() {
                    if mb > last_logged_mb {
                        last_logged_mb = mb;
                        debug!("потоков: {} сотен (каждый ~256 КБ стека)", mb);
                    }
                }
                continue;
            }
        };
        // A Shutdown command is never stale. The public shutdown path uses
        // the out-of-band control and the JoinHandle, not this reply.
        if let Command::Shutdown { reply } = queued.command {
            control.stop();
            let _ = persist_state(&state, &store);
            // Отложенные поиски не запускаем: их вызывающие иначе ждали бы
            // ответа до своего таймаута.
            for pending in pending_searches.drain(..) {
                reject_command(pending.command, "движок остановлен".to_owned());
            }
            // Заказы папок, не успевшие дошагать: их вызывающие иначе ждали бы
            // ответа до собственного таймаута.
            for mut job in folder_jobs.drain(..) {
                let _ = job.finish(Err("движок остановлен".to_owned()));
            }
            {
                let mut guard = client.write().unwrap_or_else(|p| p.into_inner());
                guard.disconnect();
            }
            let _ = reply.send(());
            return;
        }
        let operation = Operation {
            control: &control,
            request: Some(&queued.request),
        };
        if let Err(reason) = operation.check() {
            reject_command(queued.command, reason);
            continue;
        }
        // Протухшая команда: клиент уже не ждёт «старые» данные, а движок
        // был занят чем-то долгим. Отвечаем отказом и не исполняем.
        let waited = queued.queued_at.elapsed();
        if waited > COMMAND_MAX_WAIT {
            warn!(
                "команда прождала {:.0} с в очереди — отказ (движок был занят)",
                waited.as_secs_f64()
            );
            reject_stale(queued.command, waited);
            continue;
        }
        // ⛔ Обычный поиск больше НЕ исполняется в петле: он держал `read`-замок
        // клиента и останавливал очередь загрузок, проверку зависаний и отмены на
        // всё время поиска (до 300 с). Кладём в очередь и запускаем отдельным
        // потоком, когда есть разрешение (`MAX_SEARCH_THREADS`).
        // Исключение — тесты с `thread_local` моком: они гоняют петлю в своём
        // потоке, и поиск обязан идти там же, иначе мок не виден.
        #[cfg(test)]
        let keep_inline = p1_tests::local_search_hook_installed();
        #[cfg(not(test))]
        let keep_inline = false;
        if matches!(queued.command, Command::Search { .. }) && !keep_inline {
            pending_searches.push_back(queued);
            continue;
        }
        let guard = client.read().unwrap_or_else(|p| p.into_inner());
        let client: &Client = &guard;
        match queued.command {
            // Обычный путь — тесты с `thread_local` моком (см. `keep_inline`
            // выше); в проде поиск уходит в отдельный поток.
            Command::Search {
                query,
                timeout,
                cancel,
                reply,
            } => {
                let outcome = match search(client, &query, timeout, cancel, &config, &operation) {
                    Ok(outcome) => {
                        {
                            let mut backlog = seen_away.lock().unwrap_or_else(|e| e.into_inner());
                            for hit in &outcome.hits {
                                backlog.push(hit.user.clone());
                            }
                            for peer in &outcome.locked_peers {
                                backlog.push(peer.user.clone());
                            }
                        }
                        state.set_search(outcome.hits.clone());
                        Ok(outcome)
                    }
                    Err(error) => {
                        state.set_error(Some(error.clone()));
                        Err(error)
                    }
                };
                let _ = reply.send(outcome);
            }
            Command::Browse {
                user,
                timeout,
                reply,
            } => {
                if pending_peer_waits
                    .iter()
                    .any(|wait| wait.user == user && matches!(wait.reply, PeerWaitReply::Browse(_)))
                {
                    let _ = reply.send(Err(format!(
                        "листинг {user} уже запрошен: ответ ещё не пришёл"
                    )));
                } else if let Some(directories) = client.take_browse_result(&user) {
                    // Листинг уже пришёл, но его никто не забрал: предыдущий
                    // вызов истёк по бюджету, а ответ опоздал. Библиотека
                    // держит такой ответ `PEER_REPLY_TTL` (10 мин) — отдаём
                    // его без нового похода к пиру.
                    let _ = reply.send(Ok(folder_entries(directories)));
                } else {
                    #[cfg(test)]
                    p1_tests::before_listing(&user);
                    let budget = peer_budget(timeout, &config);
                    match client.browse_user(&user) {
                        Ok(()) => {
                            pending_peer_waits.push(PendingPeerWait {
                                user,
                                folder: None,
                                what: "листинг расшаренного",
                                deadline: std::time::Instant::now() + budget,
                                timeout_secs: budget.as_secs().max(1),
                                reply: PeerWaitReply::Browse(reply),
                            });
                        }
                        Err(error) => {
                            let _ = reply.send(Err(format!("browse: {error}")));
                        }
                    }
                }
            }
            Command::FolderContents {
                user,
                folder,
                timeout,
                reply,
            } => {
                if pending_peer_waits.iter().any(|wait| {
                    wait.user == user && wait.folder.as_deref() == Some(folder.as_str())
                }) {
                    let _ = reply.send(Err(format!(
                        "содержимое папки {user}/{folder} уже запрошено: ответ ещё не пришёл"
                    )));
                } else if let Some(directories) = client.take_folder_contents(&user, &folder) {
                    // Ответ на прошлый запрос этой папки уже пришёл без
                    // получателя — отдаём из кэша библиотеки, без похода.
                    let _ = reply.send(Ok(folder_entry_from_dirs(&folder, directories)));
                } else {
                    #[cfg(test)]
                    p1_tests::before_listing(&user);
                    let budget = peer_budget(timeout, &config);
                    match client.request_folder_contents(&user, &folder) {
                        Ok(()) => {
                            pending_peer_waits.push(PendingPeerWait {
                                user,
                                folder: Some(folder),
                                what: "содержимое папки",
                                deadline: std::time::Instant::now() + budget,
                                timeout_secs: budget.as_secs().max(1),
                                reply: PeerWaitReply::FolderContents(reply),
                            });
                        }
                        Err(error) => {
                            let _ = reply.send(Err(format!("folder-contents: {error}")));
                        }
                    }
                }
            }
            Command::DownloadFolder {
                user,
                folder,
                reply,
            } => {
                if pending_peer_waits.iter().any(|wait| {
                    wait.user == user && wait.folder.as_deref() == Some(folder.as_str())
                }) {
                    let _ = reply.send(Err(format!(
                        "содержимое папки {user}/{folder} уже запрошено: ответ ещё не пришёл"
                    )));
                } else {
                    let _ = client.take_folder_contents(&user, &folder);
                    match client.request_folder_contents(&user, &folder) {
                        Ok(()) => {
                            let timeout_secs = config.browse_timeout_seconds;
                            pending_peer_waits.push(PendingPeerWait {
                                user,
                                folder: Some(folder),
                                what: "содержимое папки",
                                deadline: std::time::Instant::now()
                                    + std::time::Duration::from_secs(timeout_secs),
                                timeout_secs,
                                reply: PeerWaitReply::FolderOrder(reply),
                            });
                        }
                        Err(error) => {
                            let _ = reply.send(Err(format!("folder-contents: {error}")));
                        }
                    }
                }
            }
            Command::Download {
                user,
                remote_path,
                size,
                destination,
                batch_id,
                attribs,
                reply,
            } => {
                match start_download(
                    client,
                    &state,
                    &store,
                    &config,
                    &user,
                    &remote_path,
                    size,
                    attribs,
                    destination.as_deref(),
                    batch_id.as_deref(),
                    false,
                    &operation,
                ) {
                    Ok(id) => {
                        let _ = reply.send(Ok(id));
                    }
                    Err(error) => {
                        let _ = reply.send(Err(error));
                    }
                }
            }
            Command::DownloadBest {
                query,
                want_lossless,
                avoid,
                reply,
            } => {
                let result = pick_and_start(
                    client,
                    &state,
                    &store,
                    &config,
                    &query,
                    want_lossless,
                    &avoid,
                    &operation,
                );
                let _ = reply.send(result);
            }
            Command::DownloadBestAsync {
                query,
                want_lossless,
                avoid,
                reply,
            } => {
                let result = pick_and_start(
                    client,
                    &state,
                    &store,
                    &config,
                    &query,
                    want_lossless,
                    &avoid,
                    &operation,
                );
                let _ = reply.send(result);
            }
            Command::Retry { id, reply } => {
                let result =
                    retry_download_guarded(client, &state, &store, &config, &id, &operation);
                let _ = reply.send(result);
            }
            Command::Cancel { ask, reply } => {
                let result = operation
                    .accept()
                    .and_then(|_guard| cancel_download(client, &state, &store, &config, &ask));
                let _ = reply.send(result);
            }
            Command::Pause { id, reply } => {
                let result =
                    operation
                        .accept()
                        .and_then(|_guard| -> Result<PauseOutcome, String> {
                            let outcome = state.pause_download(&id);
                            if let PauseOutcome::Paused { was_running: true } = outcome {
                                // ⛔ `cancel_download` библиотеки УДАЛЯЕТ .part — для
                                // паузы он не годится. `pause_download` останавливает
                                // чтение с сохранением сокета/.part; удалённую очередь
                                // (статус Queued) снимаем без удаления файла.
                                if let Some(record) = state.download(&id) {
                                    let status = client
                                        .get_all_downloads()
                                        .into_iter()
                                        .filter(|download| {
                                            download.username == record.user
                                                && download.filename == record.remote_path
                                        })
                                        .min_by_key(|download| {
                                            matches!(
                                                &download.status,
                                                DownloadStatus::Completed
                                                    | DownloadStatus::Failed(_)
                                                    | DownloadStatus::Cancelled
                                                    | DownloadStatus::TimedOut
                                            )
                                        })
                                        .map(|download| download.status);
                                    match status {
                                        Some(DownloadStatus::InProgress { .. }) => {
                                            let _ = client
                                                .pause_download(&record.user, &record.remote_path);
                                        }
                                        Some(DownloadStatus::Queued) => {
                                            let _ = client.remove_queued_download(
                                                &record.user,
                                                &record.remote_path,
                                            );
                                        }
                                        _ => {}
                                    }
                                }
                            }
                            if matches!(outcome, PauseOutcome::Paused { .. }) {
                                persist_state(&state, &store)?;
                            }
                            Ok(outcome)
                        });
                let _ = reply.send(result);
            }
            Command::Resume { id, reply } => {
                let result =
                    operation
                        .accept()
                        .and_then(|_guard| -> Result<ResumeOutcome, String> {
                            let outcome = state.resume_download(&id);
                            if matches!(outcome, ResumeOutcome::Resumed) {
                                persist_state(&state, &store)?;
                            }
                            Ok(outcome)
                        });
                let _ = reply.send(result);
            }
            Command::Uploads { reply } => {
                let _ = reply.send(Ok(client.uploads()));
            }
            Command::CancelUpload {
                user,
                filename,
                remove,
                reply,
            } => {
                let changed = if remove {
                    client.remove_upload(&user, &filename)
                } else {
                    client.cancel_upload(&user, &filename)
                };
                let _ = reply.send(Ok(changed));
            }
            Command::UserPresence { user, reply } => {
                if pending_presence.iter().any(|wait| wait.user == user) {
                    let _ = reply.send(Err(format!("присутствие {user} уже запрашивается")));
                } else {
                    match client.request_user_info(&user) {
                        Ok(()) => pending_presence.push(PendingPresence {
                            user,
                            deadline: std::time::Instant::now() + PRESENCE_TIMEOUT,
                            reply,
                        }),
                        Err(error) => {
                            let _ = reply.send(Err(format!("user-status: {error}")));
                        }
                    }
                }
            }
            Command::Shutdown { .. } => unreachable!("handled before stale checks"),
        }
    }
    let _ = persist_state(&state, &store);
}

fn observe_remote_queue(state: &State, download: &soulseek_rs::types::Download) {
    let position = download.queue_position;
    if !matches!(download.status, DownloadStatus::Queued) || position.is_none() {
        return;
    }
    let Some(dir_name) = std::path::Path::new(&download.download_directory)
        .file_name()
        .and_then(|n| n.to_str())
    else {
        return;
    };
    // Каталог загрузки называется `<трек> [<id8>]`, а не голым id, поэтому
    // ищем запись по метке в хвосте (совместимость со старыми UUID-каталогами —
    // там метка и есть весь id).
    let Some(id) = state
        .downloads()
        .into_iter()
        .filter(|record| {
            record.user == download.username && record.remote_path == download.filename
        })
        .find(|record| {
            record.id == dir_name
                || transfer_directory("/", &record.id, &record.remote_path)
                    .file_name()
                    .is_some_and(|name| name == dir_name)
        })
        .map(|record| record.id)
    else {
        return;
    };
    state.note_remote_queued(&id);
    state.note_remote_queue_position(&id, position);
}

/// Полный удалённый путь файла внутри папки пира. Soulseek-пути с
/// бэкслешами: PathBuf на Linux их не понимает — склейка строкой, хвостовой
/// разделитель папки не дублируем (регресс `folder_path_join` фиксирует).
fn join_peer_path(folder: &str, file: &str) -> String {
    let folder_trimmed = folder.trim_end_matches('\\');
    format!("{folder_trimmed}\\{file}")
}

/// Vendor-каталоги → DTO наружу. Атрибуты кодов: 0 битрейт (кбит/с),
/// 1 длительность (с), 2 VBR, 4 частота (Гц), 5 разрядность (бит).
fn folder_file_from_entry(file: soulseek_rs::SharedFileEntry) -> FolderFile {
    let mut attributes = std::collections::HashMap::new();
    for (code, value) in &file.attributes {
        attributes.insert(*code, *value);
    }
    let attribs = AudioAttribs::from_protocol_attribs(&attributes);
    FolderFile {
        name: file.name,
        size: file.size,
        bitrate_kbps: attribs.bitrate,
        duration_seconds: attribs.duration,
        vbr: attribs.vbr,
        sample_rate_hz: attribs.sample_rate,
        bit_depth: attribs.bit_depth,
    }
}

fn folder_entries(directories: Vec<soulseek_rs::SharedDirectory>) -> Vec<FolderEntry> {
    directories
        .into_iter()
        .map(|dir| FolderEntry {
            name: dir.name,
            files: dir.files.into_iter().map(folder_file_from_entry).collect(),
        })
        .collect()
}

/// Запрос листинга пиру + ожидание асинхронного ответа: `browse_user` и
/// `request_folder_contents` возвращаются сразу, ответ забирается `take_*`.
/// Офлайн-пир ответит тишиной — упрёмся в потолок с внятной причиной.
///
/// ⛔ Перед запросом ДРЕНИРУЕМ аккумулятор: ответ вендор хранит до TTL (10 мин)
/// и после нашего таймаута он ещё может прийти и остаться лежать под ключом
/// этого пира. Без дрена первый же `take()` на новом запросе вернул бы
/// запоздалый листинг прошлой операции как свежий (ревью Qwen). Здесь же один
/// поток-актор, так что конкурирующих читателей аккумулятора нет.
#[cfg(test)]
fn wait_peer_listing<R, T>(
    client: &Client,
    request: R,
    take: T,
    user: &str,
    what: &str,
    timeout: std::time::Duration,
    operation: &Operation<'_>,
) -> Result<Vec<soulseek_rs::SharedDirectory>, String>
where
    R: FnOnce(&Client) -> Result<(), String>,
    T: Fn(&Client) -> Option<Vec<soulseek_rs::SharedDirectory>>,
{
    operation.check()?;
    let _stale = take(client);
    request(client)?;
    let deadline = std::time::Instant::now() + timeout;
    loop {
        operation.check()?;
        if let Some(directories) = take(client) {
            return Ok(directories);
        }
        if std::time::Instant::now() >= deadline {
            return Err(format!(
                "пир {user} не ответил с {what} за {} с: офлайн, большой список или не отвечает",
                timeout.as_secs()
            ));
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
}

/// Собрать `FolderEntry` из ответа на folder-contents: библиотека может
/// отдать запрошенную папку кусками — файлы сливаем в одну запись с именем,
/// каким спрашивали.
fn folder_entry_from_dirs(
    folder: &str,
    directories: Vec<soulseek_rs::SharedDirectory>,
) -> FolderEntry {
    let mut files = Vec::new();
    for dir in directories {
        for file in dir.files {
            files.push(folder_file_from_entry(file));
        }
    }
    FolderEntry {
        name: folder.to_owned(),
        files,
    }
}

/// Ответ, который ждёт вызывающий, пока движок не занят ожиданием пира.
enum PeerWaitReply {
    Browse(tokio::sync::oneshot::Sender<Result<Vec<FolderEntry>, String>>),
    FolderContents(tokio::sync::oneshot::Sender<Result<FolderEntry, String>>),
    FolderOrder(tokio::sync::oneshot::Sender<Result<FolderOrder, String>>),
}

/// Незавершённое ожидание ответа пира (browse / folder-contents / заказ папки).
///
/// ⛔ Раньше такое ожидание крутилось прямо в потоке движка (`wait_peer_listing`):
/// молчащий пир держал его до `browse_timeout_seconds` (90 с), и всё это время
/// не исполнялись старты загрузок, отмены и поиски. Теперь команда только
/// отправляет запрос и кладёт сюда ожидание, а движок на каждом витке цикла
/// забирает готовые ответы и проверяет дедлайны — остальные команды идут.
struct PendingPeerWait {
    user: String,
    folder: Option<String>,
    what: &'static str,
    deadline: std::time::Instant,
    timeout_secs: u64,
    reply: PeerWaitReply,
}

/// Сколько ждём ответ сервера о присутствии пира. Сервер отвечает сразу,
/// даже для офлайн-пользователя; таймаут — только страховка от потери пакета.
const PRESENCE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// Незавершённый запрос `GetUserStatus`: `request_user_info` уже отправлен,
/// ответ забираем из `client.user_info` на каждом витке движка.
struct PendingPresence {
    user: String,
    deadline: std::time::Instant,
    reply: tokio::sync::oneshot::Sender<Result<String, String>>,
}

/// Забрать готовые ответы о присутствии пиров и закрыть просроченные.
fn poll_presence_waits(client: &Client, pending: &mut Vec<PendingPresence>) {
    let mut index = 0;
    while index < pending.len() {
        if let Some(info) = client.user_info(&pending[index].user) {
            if let Some(presence) = info.presence {
                let wait = pending.remove(index);
                let _ = wait
                    .reply
                    .send(Ok(presence_label(presence.status).to_owned()));
                continue;
            }
        }
        if std::time::Instant::now() >= pending[index].deadline {
            let wait = pending.remove(index);
            let _ = wait.reply.send(Err(format!(
                "пир {} не ответил о присутствии за {} с",
                wait.user,
                PRESENCE_TIMEOUT.as_secs()
            )));
            continue;
        }
        index += 1;
    }
}

/// Имя присутствия для `/api/v0/users/{user}/status` (`UserPresence` slskd).
fn presence_label(status: soulseek_rs::UserStatus) -> &'static str {
    match status {
        soulseek_rs::UserStatus::Online => "Online",
        soulseek_rs::UserStatus::Away => "Away",
        soulseek_rs::UserStatus::Offline => "Offline",
    }
}

#[cfg(test)]
mod presence_label_tests {
    use super::*;

    #[test]
    fn presence_labels_match_slskd_user_presence_names() {
        assert_eq!(presence_label(soulseek_rs::UserStatus::Online), "Online");
        assert_eq!(presence_label(soulseek_rs::UserStatus::Away), "Away");
        assert_eq!(presence_label(soulseek_rs::UserStatus::Offline), "Offline");
    }
}

/// Забрать готовые ответы пиров и закрыть просроченные ожидания.
fn poll_peer_waits(
    client: &Client,
    pending: &mut Vec<PendingPeerWait>,
    folder_jobs: &mut std::collections::VecDeque<FolderJob>,
) {
    enum Taken {
        Browse(Vec<soulseek_rs::SharedDirectory>),
        Folder(String, Vec<soulseek_rs::SharedDirectory>),
    }
    let mut index = 0;
    while index < pending.len() {
        let taken = match &pending[index].reply {
            PeerWaitReply::Browse(_) => client
                .take_browse_result(&pending[index].user)
                .map(Taken::Browse),
            PeerWaitReply::FolderContents(_) | PeerWaitReply::FolderOrder(_) => {
                let folder = pending[index].folder.clone().unwrap_or_default();
                client
                    .take_folder_contents(&pending[index].user, &folder)
                    .map(|dirs| Taken::Folder(folder, dirs))
            }
        };
        if let Some(taken) = taken {
            let wait = pending.remove(index);
            match (wait.reply, taken) {
                (PeerWaitReply::Browse(tx), Taken::Browse(dirs)) => {
                    let _ = tx.send(Ok(folder_entries(dirs)));
                }
                (PeerWaitReply::FolderContents(tx), Taken::Folder(folder, dirs)) => {
                    let entry = folder_entry_from_dirs(&folder, dirs);
                    let _ = tx.send(Ok(entry));
                }
                (PeerWaitReply::FolderOrder(tx), Taken::Folder(dir, dirs)) => {
                    // ⛔ Заказ папки не исполняется здесь: листинг может быть на
                    // сотни файлов, и каждый — сетевой старт. Кладём задание в
                    // очередь, петля делает по одному шагу за виток.
                    let listing = folder_entry_from_dirs(&dir, dirs);
                    folder_jobs.push_back(FolderJob::new(wait.user.clone(), dir, listing, tx));
                }
                _ => {}
            }
            continue;
        }
        if std::time::Instant::now() >= pending[index].deadline {
            let wait = pending.remove(index);
            let message = format!(
                "пир {} не ответил с {} за {} с: офлайн, большой список или не отвечает",
                wait.user, wait.what, wait.timeout_secs
            );
            match wait.reply {
                PeerWaitReply::Browse(tx) => {
                    let _ = tx.send(Err(message));
                }
                PeerWaitReply::FolderContents(tx) => {
                    let _ = tx.send(Err(message));
                }
                PeerWaitReply::FolderOrder(tx) => {
                    let _ = tx.send(Err(message));
                }
            }
            continue;
        }
        index += 1;
    }
}

/// Заказ целой папки, растянутый по виткам петли движка: один старт передачи за
/// виток.
///
/// ⛔ Раньше весь альбом запускался внутри одного витка: десятки сетевых стартов
/// подряд держали очередь загрузок, проверку зависаний и обработку отмен на всё
/// время заказа (у медленного пира — минуты). Один несостоявшийся файл не валит
/// заказ: считаем и показываем.
struct FolderJob {
    user: String,
    folder: String,
    listing: FolderEntry,
    index: usize,
    order: FolderOrder,
    reply: Option<tokio::sync::oneshot::Sender<Result<FolderOrder, String>>>,
}

impl FolderJob {
    fn new(
        user: String,
        folder: String,
        listing: FolderEntry,
        reply: tokio::sync::oneshot::Sender<Result<FolderOrder, String>>,
    ) -> Self {
        let order = FolderOrder {
            folder: folder.clone(),
            total_files: listing.files.len(),
            audio_files: 0,
            ordered: 0,
            already_active: 0,
            failed: 0,
            download_ids: Vec::new(),
            last_error: None,
        };
        Self {
            user,
            folder,
            listing,
            index: 0,
            order,
            reply: Some(reply),
        }
    }

    /// Один шаг: старт одного аудиофайла. `true` — заказ закрыт (ответ отправлен).
    fn step(
        &mut self,
        client: &Client,
        state: &Arc<State>,
        store: &Store,
        config: &Config,
        control: &Arc<WorkerControl>,
    ) -> bool {
        // Бюджет запроса здесь не задаётся: заказ папки живёт дольше одной
        // команды (он растянут по виткам), а отмена и остановка проверяются через
        // `control` перед каждым стартом.
        let operation = Operation {
            control,
            request: None,
        };
        // Пропускаем не-аудио внутри одного шага: они не делают сетевых вызовов
        // и не должны растягивать заказ на лишние витки.
        while self.index < self.listing.files.len() {
            let file = self.listing.files[self.index].clone();
            self.index += 1;
            if !crate::audio::is_audio(&file.name) {
                continue;
            }
            // Отмена/остановка проверяется перед КАЖДЫМ стартом: без этого
            // shutdown ждал бы конца заказа большого альбома.
            if let Err(reason) = operation.check() {
                return self.finish(Err(reason));
            }
            self.order.audio_files += 1;
            let full_path = join_peer_path(&self.folder, &file.name);
            match start_download_outcome(
                client,
                state,
                store,
                config,
                &self.user,
                &full_path,
                file.size,
                file.audio_attribs(),
                None,
                None,
                false,
                &operation,
            ) {
                Ok(BeginOutcome::Created(id)) => {
                    self.order.ordered += 1;
                    self.order.download_ids.push(id);
                }
                Ok(BeginOutcome::Existing(_id)) => {
                    self.order.already_active += 1;
                }
                Err(error) => {
                    self.order.failed += 1;
                    self.order.last_error = Some(error);
                }
            }
            return false;
        }
        // Файлы кончились: отдаём итог. Пустой заказ (ни один файл не стартовал
        // и были ошибки) — ошибка, как и раньше.
        let result =
            if self.order.ordered == 0 && self.order.already_active == 0 && self.order.failed > 0 {
                Err(format!(
                    "ни один файл из «{}» не стартовал: {}",
                    self.folder,
                    self.order
                        .last_error
                        .as_deref()
                        .unwrap_or("причина не названа")
                ))
            } else {
                Ok(self.order.clone())
            };
        self.finish(result)
    }

    fn finish(&mut self, result: Result<FolderOrder, String>) -> bool {
        if let Some(reply) = self.reply.take() {
            let _ = reply.send(result);
        }
        true
    }
}

fn search(
    client: &Client,
    query: &str,
    timeout_override: Option<std::time::Duration>,
    cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
    config: &Config,
    operation: &Operation<'_>,
) -> Result<SearchOutcome, String> {
    operation.check()?;
    #[cfg(test)]
    if let Some(result) = p1_tests::global_search(query) {
        operation.check()?;
        return result.map(|hits| SearchOutcome {
            hits,
            locked_peers: Vec::new(),
        });
    }
    #[cfg(test)]
    if let Some(result) = p1_tests::mock_search() {
        operation.check()?;
        return result.map(|hits| SearchOutcome {
            hits,
            ..Default::default()
        });
    }
    let mut timeout = std::time::Duration::from_secs(config.search_timeout_seconds);
    if let Some(requested) = timeout_override {
        timeout = timeout.min(requested);
    }
    if let Some(request) = operation.request {
        timeout = timeout.min(
            request
                .deadline
                .saturating_duration_since(std::time::Instant::now()),
        );
    }
    // Отмена конкретного поиска (slskd `PUT stop`) должна будить ожидание
    // сразу, а не держать движок до конца окна. Библиотека принимает один
    // флаг, поэтому для индивидуального токена сводим его с флагом остановки
    // движка маленьким сторожем (проверка раз в 20 мс, только на время поиска).
    let (cancel_flag, cancel_done) = match cancel {
        Some(extra) => {
            let combined = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let engine_stop = operation.control.stopping.clone();
            let (target, done_for_thread) = (combined.clone(), done.clone());
            let spawn = std::thread::Builder::new()
                .name("slskrd-search-cancel".to_owned())
                .spawn(move || {
                    use std::sync::atomic::Ordering;
                    while !done_for_thread.load(Ordering::Acquire) {
                        if engine_stop.load(Ordering::Acquire) || extra.load(Ordering::Acquire) {
                            target.store(true, Ordering::Release);
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(20));
                    }
                });
            if spawn.is_err() {
                warn!("не удалось запустить сторож отмены поиска");
            }
            (combined, Some(done))
        }
        None => (operation.control.stopping.clone(), None),
    };
    let responses_result = client.search_with_cancel(query, timeout, Some(cancel_flag));
    if let Some(done) = cancel_done {
        done.store(true, std::sync::atomic::Ordering::Release);
    }
    let responses: Vec<SearchResult> =
        responses_result.map_err(|error| format!("search: {error}"))?;
    operation.check()?;

    let mut outcome = SearchOutcome::default();
    for response in responses {
        let converted = convert_response(response);
        outcome.hits.extend(converted.hits);
        if let Some(peer) = converted.locked_peer {
            merge_locked_peer(&mut outcome.locked_peers, peer);
        }
    }
    // Лучшие первыми: свободный слот и высокая скорость. Именно этот порядок
    // дал первый успешный файл на практике.
    outcome.hits.sort_by(|a, b| {
        // Офлайн-пиры — первыми пропускать: сервер отвечает «user offline»
        // без единого байта, и на это уходит весь бюджет попыток.
        b.free_slot
            .cmp(&a.free_slot)
            .then(b.speed.unwrap_or(0).cmp(&a.speed.unwrap_or(0)))
    });
    Ok(outcome)
}

/// Ответ пира, разложенный на аудио-хиты и (если обычных файлов не было)
/// запись о пире только с locked-файлами.
struct ConvertedResponse {
    hits: Vec<SearchHit>,
    locked_peer: Option<SearchLockedPeer>,
}

/// Развернуть ответ пира: аудио-файлы — в хиты, а при отсутствии аудио-хитов
/// и наличии locked-файлов — в отдельную запись пира для `/api/v0`.
fn convert_response(response: SearchResult) -> ConvertedResponse {
    let mut hits = Vec::new();
    let queue_length = response.queue_length;
    let locked_file_count = response.locked_files.len() as u32;
    let user = response.username.clone();
    let free_slot = response.slots > 0;
    let speed = peer_speed_bytes(response.speed);
    for file in response.files {
        let path = file.name.clone();
        if !crate::audio::is_audio(&path) {
            continue;
        }
        hits.push(SearchHit {
            user: file.username.clone(),
            path,
            size: file.size,
            free_slot,
            speed,
            attribs: crate::state::AudioAttribs::from_protocol_attribs(&file.attribs),
            queue_length,
            locked_file_count,
        });
    }
    let locked_peer = if hits.is_empty() && locked_file_count > 0 {
        Some(SearchLockedPeer {
            user,
            free_slot,
            speed,
            queue_length,
            locked_file_count,
        })
    } else {
        None
    };
    ConvertedResponse { hits, locked_peer }
}

/// Слить запись пира только с locked-файлами: один пир может ответить
/// несколькими сообщениями — берём максимум по каждому полю.
fn merge_locked_peer(peers: &mut Vec<SearchLockedPeer>, peer: SearchLockedPeer) {
    if let Some(existing) = peers.iter_mut().find(|p| p.user == peer.user) {
        existing.free_slot |= peer.free_slot;
        existing.speed = existing.speed.max(peer.speed);
        existing.queue_length = existing.queue_length.max(peer.queue_length);
        existing.locked_file_count = existing.locked_file_count.max(peer.locked_file_count);
    } else {
        peers.push(peer);
    }
}

/// Развернуть ответ пира в кандидатов-аудиофайлов. Общий конвертер для
/// блокирующего поиска и SSE-потока (там ответы приходят по мере накопления).
fn response_hits(response: SearchResult) -> Vec<SearchHit> {
    convert_response(response).hits
}

/// Максимум одновременно активных живых SSE-поисков.
pub const MAX_LIVE_SEARCHES: usize = 4;

/// Почему не удалось начать живой SSE-поиск.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiveSearchStartError {
    TooMany { limit: usize },
    Unavailable(String),
}

/// Общее состояние фонового живого поиска (SSE): потоки поиска/опроса
/// обновляют, HTTP-поток читает снимки.
#[derive(Clone)]
struct LiveSearchShared {
    query: String,
    hits: Arc<std::sync::Mutex<Vec<SearchHit>>>,
    done: Arc<std::sync::atomic::AtomicBool>,
    error: Arc<std::sync::Mutex<Option<String>>>,
    cancel: Arc<std::sync::atomic::AtomicBool>,
    /// Когда стрим обязан закрыться, даже если раннер так и не выставил `done`.
    deadline: std::time::Instant,
}

/// Ручка живого поиска. При выпадении SSE-потока (drop) отменяет поиск.
pub struct LiveSearch {
    shared: LiveSearchShared,
    /// Слот счётчика активных живых поисков; `None` у тестовых ручек.
    slot: Option<Arc<std::sync::atomic::AtomicUsize>>,
}

impl LiveSearch {
    fn new(query: String, budget: std::time::Duration) -> Self {
        Self {
            shared: LiveSearchShared {
                query,
                hits: Arc::new(std::sync::Mutex::new(Vec::new())),
                done: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                error: Arc::new(std::sync::Mutex::new(None)),
                cancel: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                // ⛔ Абсолютный дедлайн живого поиска. `done` выставляет поток
                // раннера, но при его панике флаг не встанет никогда, и SSE висел
                // бы вечно, держа слот `MAX_LIVE_SEARCHES`. Дедлайн закрывает
                // стрим независимо от того, жив ли раннер.
                deadline: std::time::Instant::now() + budget + LIVE_SEARCH_DEADLINE_SLACK,
            },
            slot: None,
        }
    }

    fn shared(&self) -> LiveSearchShared {
        self.shared.clone()
    }

    /// Сколько хитов накоплено — без копирования.
    ///
    /// ⛔ `snapshot()` клонирует весь вектор под локом, а стрим зовёт его
    /// каждые 120 мс: на широком поиске (тысячи хитов) это десятки мегабайт
    /// копий в секунду ради того, чтобы увидеть, что ничего не изменилось.
    pub fn hit_count(&self) -> usize {
        self.shared
            .hits
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .len()
    }

    /// Текущий снимок: накопленные хиты, признак завершения, ошибка.
    pub fn snapshot(&self) -> (Vec<SearchHit>, bool, Option<String>) {
        // ⛔ `done` читался ПОСЛЕ отпускания замка `hits`: между клоном
        // частичного вектора и чтением флага раннер успевал опубликовать
        // финал, и клиент получал усечённый список с `complete: true`. Флаг
        // читается под тем же замком, что и публикация.
        let guard = self.shared.hits.lock().unwrap_or_else(|p| p.into_inner());
        let hits = guard.clone();
        let done = self.shared.done.load(std::sync::atomic::Ordering::Acquire);
        drop(guard);
        let error = self
            .shared
            .error
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        (hits, done, error)
    }

    pub fn cancel(&self) {
        self.shared
            .cancel
            .store(true, std::sync::atomic::Ordering::Release);
    }

    /// Тестовый конструктор с явным дедлайном: иначе проверка ждала бы
    /// заводской запас в 10 секунд.
    #[cfg(test)]
    fn with_deadline(query: String, deadline: std::time::Instant) -> Self {
        let mut live = Self::new(query, std::time::Duration::ZERO);
        live.shared.deadline = deadline;
        live
    }

    /// Завершён ли поиск — без копирования хитов.
    pub fn is_done(&self) -> bool {
        self.shared.done.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Истёк ли абсолютный дедлайн поиска (раннер мог упасть, не выставив `done`).
    pub fn expired(&self) -> bool {
        std::time::Instant::now() >= self.shared.deadline
    }
}

impl Drop for LiveSearch {
    fn drop(&mut self) {
        self.cancel();
        if let Some(slot) = self.slot.take() {
            slot.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
        }
    }
}

/// Опубликовать финальный результат живого поиска и `done` под замком `hits`.
///
/// `done` выставляется ДО снятия замка: poller проверяет `done` под тем же
/// замком и не допишет уже учтённые ответы после финального списка.
fn publish_live_result(shared: &LiveSearchShared, result: Result<Vec<SearchHit>, String>) {
    let mut slot = shared.hits.lock().unwrap_or_else(|p| p.into_inner());
    match result {
        Ok(hits) => *slot = hits,
        Err(error) => {
            let mut failure = shared.error.lock().unwrap_or_else(|p| p.into_inner());
            *failure = Some(format!("search: {error}"));
        }
    }
    shared
        .done
        .store(true, std::sync::atomic::Ordering::Release);
}

/// Добавить свежие ответы poller'а, если финал ещё не опубликован.
/// `false` означает, что финальный список уже на месте — дописывать нечего.
fn append_live_hits(shared: &LiveSearchShared, fresh: Vec<SearchHit>) -> bool {
    let mut hits = shared.hits.lock().unwrap_or_else(|p| p.into_inner());
    if shared.done.load(std::sync::atomic::Ordering::Acquire) {
        return false;
    }
    hits.extend(fresh);
    true
}

/// Опрос накопленных библиотекой ответов, пока идёт поиск.
fn live_search_poll(client: Arc<std::sync::RwLock<Client>>, shared: LiveSearchShared) {
    let mut seen = 0usize;
    loop {
        if shared.done.load(std::sync::atomic::Ordering::Acquire)
            || shared.cancel.load(std::sync::atomic::Ordering::Acquire)
        {
            break;
        }
        let results = {
            let guard = client.read().unwrap_or_else(|p| p.into_inner());
            if guard.get_search_results_count(&shared.query) > seen {
                Some(guard.get_search_results(&shared.query))
            } else {
                None
            }
        };
        if let Some(results) = results {
            let consumed = results.len();
            let start = seen.min(consumed);
            let fresh = results.into_iter().skip(start).flat_map(response_hits);
            let fresh: Vec<_> = fresh.collect();
            if !fresh.is_empty() && !append_live_hits(&shared, fresh) {
                break;
            }
            // ⛔ `seen = count` брал счётчик, прочитанный ДО загрузки
            // результатов: библиотека успевала накопить больше, и на следующем
            // витке ответы [count..len] добавлялись второй раз — дубли хитов
            // и завышенный «найдено». Считаем ровно то, что потребили.
            seen = consumed;
        }
        std::thread::sleep(std::time::Duration::from_millis(150));
    }
}

/// Тестовый источник живого поиска: отдаёт заранее заданные стадии.
#[cfg(test)]
#[allow(dead_code)]
pub(crate) fn test_live_search(query: &str, stages: Vec<Vec<SearchHit>>) -> LiveSearch {
    let live = LiveSearch::new(query.to_owned(), std::time::Duration::from_secs(30));
    let shared = live.shared();
    let _ = std::thread::Builder::new()
        .name("slskrd-live-test".to_owned())
        .spawn(move || {
            for stage in stages {
                if shared.cancel.load(std::sync::atomic::Ordering::Acquire) {
                    return;
                }
                {
                    let mut hits = shared.hits.lock().unwrap_or_else(|p| p.into_inner());
                    *hits = stage;
                }
                std::thread::sleep(std::time::Duration::from_millis(250));
            }
            shared
                .done
                .store(true, std::sync::atomic::Ordering::Release);
        });
    live
}

/// Тестовый источник ошибки живого поиска.
#[cfg(test)]
#[allow(dead_code)]
pub(crate) fn test_live_search_error(query: &str, error: &str) -> LiveSearch {
    let live = LiveSearch::new(query.to_owned(), std::time::Duration::from_secs(30));
    *live.shared.error.lock().unwrap_or_else(|p| p.into_inner()) = Some(error.to_owned());
    live.shared
        .done
        .store(true, std::sync::atomic::Ordering::Release);
    live
}

/// Тестовый шов для HTTP-идемпотентности на ЖИВОЙ передаче.
///
/// ⛔ Зачем шов: офлайн `client.download` отвечает отказом сразу, и запись
/// успевает стать `failed` между двумя POST — а проваленную запись
/// переиспользовать нельзя (`tests/idempotency.rs`). Без шва окно
/// «запись ещё активна» сокращается до гонки, и тест был бы флейковым.
/// Парковка держит запись в `running`, пока тест не отпустит.
///
/// ⛔ Почему по МАРКЕРУ ПУТИ, а не глобальный флаг: cargo гоняет тесты одного
/// таргета параллельными нитями, и «включить всем» парковало бы передачи ЧУЖИХ
/// тестов — этим уже флейковал `session_recovery` (лечили потоколокальными
/// подменами). Здесь `cfg(test)`-состояние одно на процесс, но паркуется
/// ТОЛЬКО путь с префиксом `__hold__`; всё остальное идёт обычным путём.
/// Парковка всегда с жёстким таймаутом: тест не может подвесить прогон.
#[cfg(test)]
pub(crate) mod transfer_test_seams {
    #![allow(dead_code)]
    use std::sync::{Condvar, Mutex, OnceLock};
    use std::time::{Duration, Instant};

    /// Префикс `remotePath`, который паркует передачу. Других путей шов не видит.
    pub const HOLD_PREFIX: &str = "__hold__";
    /// Жёсткий потолок парковки: дольше ждать нечего ни при какой ошибке теста.
    const HOLD_LIMIT: Duration = Duration::from_secs(30);

    #[derive(Default)]
    struct Hold {
        parked: usize,
        released: bool,
    }

    fn shared() -> &'static (Mutex<Hold>, Condvar) {
        static SHARED: OnceLock<(Mutex<Hold>, Condvar)> = OnceLock::new();
        SHARED.get_or_init(|| (Mutex::new(Hold::default()), Condvar::new()))
    }

    /// Запарковать текущую нить, если путь помечен. `true` — парковка была.
    ///
    /// Зовётся в нити передачи ПОСЛЕ выдачи id: пока нить стоит, запись
    /// остаётся `running`, и повторный POST видит её как активную, а не как
    /// провал. Чужие пути проходят мимо без единой блокировки.
    pub(crate) fn hold_if_requested(remote_path: &str) -> bool {
        if !remote_path.starts_with(HOLD_PREFIX) {
            return false;
        }
        let (lock, cvar) = shared();
        let mut hold = lock.lock().unwrap_or_else(|p| p.into_inner());
        // ⛔ `released` «липкий» до `reset()`. Если он уже выставлен, парковки
        // НЕ БЫЛО, и вернуть `true` значило бы соврать тесту: он думает, что
        // передача стоит, а она уже уехала.
        if hold.released {
            return false;
        }
        hold.parked += 1;
        let deadline = Instant::now() + HOLD_LIMIT;
        while !hold.released {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            let (next, _timeout) = cvar
                .wait_timeout(hold, left)
                .unwrap_or_else(|p| p.into_inner());
            hold = next;
        }
        // saturating: `reset()` мог обнулить счётчик, пока нить просыпалась —
        // вычитание из нуля паниковало в тестовом профиле.
        hold.parked = hold.parked.saturating_sub(1);
        cvar.notify_all();
        true
    }

    /// Отпустить все запаркованные передачи (и те, что запаркуются позже,
    /// пока шов не сброшен).
    pub(crate) fn release_all() {
        let (lock, cvar) = shared();
        let mut hold = lock.lock().unwrap_or_else(|p| p.into_inner());
        hold.released = true;
        cvar.notify_all();
    }

    /// Вернуть шов в исходное состояние. Звать ТОЛЬКО после `release_all`:
    /// обнуление счётчика под живой парковкой потеряло бы её.
    pub(crate) fn reset() {
        let (lock, cvar) = shared();
        let mut hold = lock.lock().unwrap_or_else(|p| p.into_inner());
        // ⛔ Ждём, пока проснувшиеся нити досчитаются: иначе `released` снова
        // станет `false`, и нить, ещё не вышедшая из цикла, запаркуется опять
        // (до 30 с), а счётчик обнулится под живой парковкой.
        while hold.parked > 0 {
            let (next, _) = cvar
                .wait_timeout(hold, HOLD_LIMIT)
                .unwrap_or_else(|p| p.into_inner());
            hold = next;
        }
        hold.released = false;
    }

    /// Сколько нитей запарковано прямо сейчас — наблюдение для теста.
    pub(crate) fn parked_now() -> usize {
        let (lock, _cvar) = shared();
        lock.lock().unwrap_or_else(|p| p.into_inner()).parked
    }
}

#[allow(clippy::too_many_arguments)]
fn start_download(
    client: &Client,
    state: &Arc<State>,
    store: &Store,
    config: &Config,
    user: &str,
    remote_path: &str,
    size: u64,
    attribs: AudioAttribs,
    destination: Option<&str>,
    batch_id: Option<&str>,
    defer: bool,
    operation: &Operation<'_>,
) -> Result<String, String> {
    // Разметка создан/переиспользован схлопывается здесь: вызовам, которым
    // нужен только id, а не происхождение записи.
    start_download_outcome(
        client,
        state,
        store,
        config,
        user,
        remote_path,
        size,
        attribs,
        destination,
        batch_id,
        defer,
        operation,
    )
    .map(|outcome| outcome.id().to_owned())
}

/// То же с ПОЛНЫМ исходом: заказ папки обязан отличать созданную загрузку
/// (ordered + download_ids) от переиспользованной (already_active), а не
/// светофорить по read-only `find_active` перед вызовом (ревью Qwen/Gemini).
#[allow(clippy::too_many_arguments)]
fn start_download_outcome(
    client: &Client,
    state: &Arc<State>,
    store: &Store,
    config: &Config,
    user: &str,
    remote_path: &str,
    size: u64,
    attribs: AudioAttribs,
    destination: Option<&str>,
    batch_id: Option<&str>,
    defer: bool,
    operation: &Operation<'_>,
) -> Result<BeginOutcome, String> {
    start_download_claimed(
        client,
        state,
        store,
        config,
        user,
        remote_path,
        size,
        attribs,
        defer,
        None,
        None,
        None,
        destination,
        batch_id,
        operation,
    )
}

/// Переиспользование существующей записи: приостановленную — возобновляем.
///
/// ⛔ `paused` входит в набор переиспользуемых статусов, но `pause` снимает
/// запись с очереди и освобождает слот. Без возобновления повторный запрос
/// возвращал `202`/`201` на загрузку, которая не двинется никогда, — клиент
/// опрашивал id и вечно видел `paused`. Возвращает `true`, если запись
/// действительно вернулась в очередь (тогда вызывающий обязан сохранить
/// состояние).
fn reuse_existing_download(state: &State, id: &str) -> bool {
    matches!(state.resume_download(id), ResumeOutcome::Resumed)
}

/// Дозаполнить пустые `destination`/`batch_id`/`attribs` возобновлённой записи.
///
/// Заполняем ТОЛЬКО пустое: у записи, которая уже качалась, свои значения
/// главнее — перезапись сломала бы её стейджинг.
fn adopt_reuse_metadata(
    state: &State,
    id: &str,
    destination: Option<&str>,
    batch_id: Option<&str>,
    attribs: &AudioAttribs,
) {
    state.update_download(id, |record| {
        if record.destination.is_none() {
            record.destination = destination.map(str::to_owned);
        }
        if record.batch_id.is_none() {
            record.batch_id = batch_id.map(str::to_owned);
        }
        if record.attribs.is_empty() {
            record.attribs = *attribs;
        }
    });
}

/// То же, но с явно заданной записью.
///
/// `existing = Some(id)` — запись УЖЕ создана и выдана из очереди
/// (`take_pending_for_slot` перевёл её в `running`). Для такой записи нельзя
/// звать `begin_or_reuse`: она найдёт её же (running), вставит копию с тем же
/// id и СБРОСИТ статус в `queued` — прогресс и удержание слота теряются.
/// Найдено ревью Claude.
#[allow(clippy::too_many_arguments)]
fn start_download_claimed(
    client: &Client,
    state: &Arc<State>,
    store: &Store,
    config: &Config,
    user: &str,
    remote_path: &str,
    size: u64,
    attribs: AudioAttribs,
    defer: bool,
    existing: Option<String>,
    query: Option<&str>,
    retry_parent: Option<&str>,
    destination: Option<&str>,
    batch_id: Option<&str>,
    operation: &Operation<'_>,
) -> Result<BeginOutcome, String> {
    // ⛔ Нормализация ключа живёт в `State::begin_or_reuse_in`, а НЕ здесь.
    // Обрезать путь в двигателе нельзя: путь пира — часть ключа vendor-а, и
    // имя с настоящим хвостовым пробелом после trim перестало бы находиться
    // (`get_all_downloads`/`resume_download`/`remove_download` вернули бы
    // «нет такой передачи»), а живой watcher был бы снят.
    let _admission = operation.accept()?;
    // ⛔ Повтор v0-загрузки обязан унаследовать `destination`/`batch_id`, иначе
    // принятый файл остаётся в download_dir/<id>, а клиент ищет его в стейджинге.
    let (destination, batch_id) = match retry_parent {
        Some(parent) => match state.download(parent) {
            Some(record) => (record.destination, record.batch_id),
            None => (None, None),
        },
        None => (destination.map(str::to_owned), batch_id.map(str::to_owned)),
    };
    let destination = destination.as_deref();
    let batch_id = batch_id.as_deref();
    if store.health_error().is_some() {
        persist_state(state, store)?;
    }
    #[cfg(test)]
    p1_tests::before_start();
    // ⛔ Повтор того же файла с того же пира — всегда дубль: пир не отдаст его
    // быстрее, а провал запишется дважды. На живом замере было 8 пар повторов
    // по три штуки (агентские повторы fetch). Отдаём id уже идущей загрузки.
    // ⛔ Проверка дубля и вставка — в ОДНОЙ блокировке (`begin_or_reuse`).
    // Раздельные `find_active` + `put_download` оставляли окно: два
    // параллельных запроса оба видели «дубля нет» и создавали по загрузке.
    let from_queue = existing.is_some();
    let id = match existing {
        // Запись заведена и слот уже взят очередью: ничего не вставляем.
        Some(id) => id,
        None => {
            // ⛔ Происхождение записи берём ЯВНО, а не из статуса: у
            // переиспользованной записи статус тоже может быть `queued`, и
            // тогда её пытались бы стартовать повторно. Ревью Gemini (2-й круг).
            let outcome = if let Some(parent) = retry_parent {
                let outcome = state
                    .begin_retry_or_reuse(
                        parent,
                        uuid::Uuid::new_v4().to_string(),
                        user,
                        remote_path,
                        size,
                        query,
                    )
                    .map_err(|error| match error {
                        crate::state::RetryError::ParentNotFound => {
                            "загрузка не найдена".to_owned()
                        }
                        crate::state::RetryError::ParentNotFailed => {
                            "повторить можно только проваленную загрузку".to_owned()
                        }
                        crate::state::RetryError::PeerAlreadyTried(peer) => {
                            format!("пир уже использован в семействе повторов: {peer}")
                        }
                        crate::state::RetryError::FamilySaturated => {
                            "достигнут лимит истории пиров семейства повторов".to_owned()
                        }
                        crate::state::RetryError::FamilySucceeded(id) => {
                            format!("семейство уже завершено успешно: {id}")
                        }
                        crate::state::RetryError::IdExists => {
                            "коллизия идентификатора повтора".to_owned()
                        }
                    })?;
                // Persist ancestry and the reserved peer BEFORE claiming a slot
                // or calling vendor: even synchronous start failures are attempts.
                if let BeginOutcome::Created(ref id) = outcome {
                    if let Err(error) = persist_state(state, store) {
                        fail_start(state, store, id, &error);
                        return Err(format!("{error}; downloadId={id}"));
                    }
                }
                outcome
            } else {
                state.begin_or_reuse_in(
                    uuid::Uuid::new_v4().to_string(),
                    user,
                    remote_path,
                    size,
                    destination,
                )
            };
            match outcome {
                // Этот файл уже качается — второй раз не стартуем. Запись
                // возвращается как есть: `batch_id`/`destination` не переписываем,
                // это паритет со slskd (его `EnqueueAsync` на «уже в прогрессе»
                // отдаёт файл в `failures` и чужие поля не трогает). Ниже по коду
                // «заполнить пустые поля» до этой ветки не доходит намеренно.
                // ⛔ Переиспользование ПРИОСТАНОВЛЕННОЙ записи без возобновления
                // возвращало 202 (201 в v0) на загрузку, которая не двинется
                // никогда: `pause` снял её с очереди и освободил слот, а
                // повторный запрос её туда не возвращал. Клиент опрашивал id и
                // вечно видел `paused`.
                BeginOutcome::Existing(id) => {
                    let resumed = reuse_existing_download(state, &id);
                    if resumed {
                        // ⛔ Возобновлённая запись стартует заново — значит её
                        // пустые `destination`/`batch_id`/`attribs` надо взять из
                        // ЭТОГО запроса. Иначе повтор с батчем кладёт файл в
                        // каталог по умолчанию, а клиент ищет его в стейджинге.
                        // Заполняем только пустое: у записи свои значения важнее.
                        adopt_reuse_metadata(state, &id, destination, batch_id, &attribs);
                    }
                    if resumed {
                        persist_state(state, store)?;
                    }
                    return Ok(BeginOutcome::Existing(id));
                }
                BeginOutcome::Created(id) => id,
            }
        }
    };
    // Persist the search identity even when starting the candidate fails.
    if let Some(query) = query {
        state.set_query(&id, query);
    }
    // v0-стейджинг принадлежит ЗАПИСИ, а не запросу: переживает рестарт и
    // виден в прогрессе. Заполняем только ПУСТЫЕ поля: у записи, поднятой из
    // очереди или переиспользованной, свойства уже есть.
    //
    // ⛔ `batch_id` переиспользованной записи раньше не заполнялся вовсе, и
    // восстановление после 409 не находило файл (`GET transfers/downloads`
    // ищет по filename+batchId). Проставляем новый id, если своего нет.
    if destination.is_some() || batch_id.is_some() || !attribs.is_empty() {
        state.update_download(&id, |record| {
            if let Some(destination) = destination {
                if record.destination.is_none() {
                    record.destination = Some(destination.to_owned());
                }
            }
            if let Some(batch_id) = batch_id {
                if record.batch_id.is_none() {
                    record.batch_id = Some(batch_id.to_owned());
                }
            }
            record.attribs.fill_missing(&attribs);
        });
    }
    if defer {
        state.push_pending(id.clone(), user.to_owned(), remote_path.to_owned(), size);
        persist_state(state, store).map_err(|error| format!("{error}; downloadId={id}"))?;
        return Ok(BeginOutcome::Created(id));
    }
    if !from_queue {
        match state.claim_slot(&id) {
            // ⛔ Отменённая/приостановленная запись больше не оживает от выдачи
            // слота: стартовать и ставить в очередь нечего.
            crate::state::SlotOutcome::NotStartable(status) => {
                return Err(format!(
                    "загрузка {id} не может стартовать: статус {status}"
                ));
            }
            crate::state::SlotOutcome::Deferred(holder_id) => {
                // ⛔ Слотов нет — но запись УЖЕ в очереди (`claim_slot` её положил).
                // Раньше это отдавалось как ошибка без сохранения: агент не получал
                // id, а после рестарта запись и место в очереди пропадали. Это
                // очередь, а не отказ. Найдено ревью Claude.
                persist_state(state, store).map_err(|error| format!("{error}; downloadId={id}"))?;
                debug!("загрузка {id} поставлена в очередь (держит {holder_id})");
                // Запись создана в begin_or_reuse выше (existing.is_none()): очередь
                // полна, но создание состоялось — это Created, а не отказ.
                return Ok(BeginOutcome::Created(id));
            }
            crate::state::SlotOutcome::Started => {}
        }
    }

    // Commit admission before the external transfer. On failure, release the
    // reservation and return an explicit error; no vendor start has happened.
    if let Err(error) = persist_state(state, store) {
        if !from_queue {
            fail_start(state, store, &id, &error);
        }
        return Err(format!("{error}; downloadId={id}"));
    }

    // ⛔ Отметку прогресса ставим ДО `client.download`: запись уже `running`
    // (слот занят), и если библиотека зависнет прямо в этом вызове, отчёт
    // простоя не увидит запись вовсе — она не попадёт в `progress`, а
    // `stalled_running` смотрит только те, что там есть. Найдено ревью ChatGPT.
    state.note_progress(&id, 0);

    // Запись вернулась из паузы: vendor мог сохранить приостановленную
    // передачу с живым watcher'ом — тогда просто будим её (`.part` и сокет
    // целы, новый поток не нужен). Если vendor её не знает (рестарт или
    // передача умерла на паузе) — убираем старые записи БЕЗ удаления файлов:
    // `client.download` иначе вытеснит старый failed-элемент и удалит .part.
    if from_queue {
        operation.check().inspect_err(|reason| {
            fail_start(state, store, &id, reason);
        })?;
        // ⛔ Идентичность передачи, а не только (пир, файл). У отменённой
        // записи `A` вендор может ещё держать Paused-элемент на той же паре
        // (отмена асинхронна), и новая запись `B` на тот же файл «усыновляла»
        // чужую передачу: возвращала Created(B) БЕЗ своего watcher'а, а прогресс
        // шёл в `A`, где каждая запись отказана. B висела `running` на нулю
        // байт навсегда и держала слот. Каталог передачи содержит наш id —
        // сверяем его.
        let expected_dir = transfer_directory(
            &std::fs::canonicalize(&config.download_dir)
                .unwrap_or_else(|_| std::path::PathBuf::from(&config.download_dir))
                .to_string_lossy(),
            &id,
            remote_path,
        );
        let live_paused = client.get_all_downloads().into_iter().any(|download| {
            download.username == user
                && download.filename == remote_path
                && std::path::Path::new(&download.download_directory) == expected_dir
                && matches!(&download.status, DownloadStatus::Paused { .. })
        });
        if live_paused && client.resume_download(user, remote_path) {
            debug!("загрузка {id} продолжена с паузы (watcher сохранён)");
            return Ok(BeginOutcome::Created(id));
        }
        let _ = client.remove_download(user, remote_path);
    }

    // ⛔ Слот уже занят (claim_slot выше), поэтому отказ библиотеки НЕ должен
    // просто возвращать Err: запись осталась бы `running` вне очереди, висела
    // в лимите навсегда и занимала место среди max_active_downloads. Живой
    // замер: три подряд отказа → три вечно `running` записи с нулём байт.
    // Isolate each transfer: library output names are only basenames and can
    // collide across peers/requests when all downloads share one directory.
    let trusted_root = std::fs::create_dir_all(&config.download_dir)
        .and_then(|()| std::fs::canonicalize(&config.download_dir))
        .map_err(|error| {
            let reason = format!("каталог загрузок {}: {error}", config.download_dir);
            fail_start(state, store, &id, &reason);
            reason
        })?;
    let transfer_dir =
        match create_transfer_directory(&trusted_root.to_string_lossy(), &id, remote_path) {
            Ok(path) => path,
            Err(error) => {
                let reason = format!(
                    "создать каталог загрузки в {}: {error}",
                    trusted_root.display()
                );
                fail_start(state, store, &id, &reason);
                return Err(reason);
            }
        };
    let transfer_dir = transfer_dir.to_string_lossy().into_owned();
    let vendor_size = state
        .download(&id)
        .and_then(|record| record.transfer_size)
        .unwrap_or(size);
    operation.check().inspect_err(|reason| {
        fail_start(state, store, &id, reason);
    })?;
    // ⛔ Durable admission ДО START_DOWNLOAD (как делал вендорский фикс):
    // манифест идентичности пишется и fsync-ится с отказом передачи при любой
    // ошибке; иначе resume/salvage после рестарта потеряли бы доказательство.
    // Апстрим 22.0.0 эту защиту не содержит — она перенесена в наш
    // partial_identity и вызывается здесь, на границе старта передачи.
    if let Err(error) =
        crate::partial_identity::admit_transfer(&transfer_dir, user, remote_path, vendor_size)
    {
        let reason = format!("durable admission: {error}");
        fail_start(state, store, &id, &reason);
        return Err(reason);
    }
    // ⛔ Запись могла стать терминальной ПОКА разрешался пир и готовился
    // каталог (отмена/пауза идут другим путём). Стартовать передачу для
    // терминальной записи нельзя: слот уже освобождён её статусом, реальная
    // параллельность превысит `max_active_downloads`, а завершение такой
    // передачи никто не примет.
    match state.download(&id).map(|record| record.status) {
        Some(status) if status == "running" || status == "queued" => {}
        _ => {
            debug!("запись {id} больше не активна — передачу не стартуем");
            return Ok(BeginOutcome::Created(id));
        }
    }
    let (_download, updates) = match client.download(
        remote_path.to_owned(),
        user.to_owned(),
        vendor_size,
        transfer_dir.clone(),
    ) {
        Ok(pair) => pair,
        Err(error) => {
            // ⛔ Через `fail_start`: он пишет `failed` ТОЛЬКО из
            // queued/running. Сырой `update_download` затирал `cancelled`
            // статусом `failed`, и отменённая пользователем загрузка уходила
            // в вебхуки как «провал пира», а `begin_retry_or_reuse` считал
            // такой родитель retryable — семейство начинало качать файл,
            // который пользователь остановил.
            let reason = format!("не удалось начать передачу: {error}");
            warn!(
                event = "download.failed",
                download_id = %id,
                peer = %user,
                reason_code = "start_error",
                error = %error,
                "не удалось начать передачу"
            );
            fail_start(state, store, &id, &reason);
            return Err(format!("download: {error}"));
        }
    };

    let state_for_updates = state.clone();
    let id_for_updates = id.clone();
    // ⛔ Пир вправе поправить каталожный размер офертой; вендор считает .part
    // по РЕАЛЬНОМУ размеру, а наш манифест идентичности писался по стартовому
    // (см. запись «The vendor uses that corrected value in the .part identity»
    // ниже). Без перезаписи манифеста resume после рестарта искал бы .part
    // не того размера — регресс: first_transfer_persists_corrected_identity.
    let user_for_updates = user.to_owned();
    let path_for_updates = remote_path.to_owned();
    // Каталог стока нужен потоку watcher'а: по нему проверяется, что файл
    // действительно лёг на диск (единственное доказательство приёмки).
    let download_dir = transfer_dir;
    // Корень v0-стейджинга: поток watcher'а переносит туда готовый файл.
    let v0_root = config.v0_download_dir.clone();
    let webhooks = config.webhooks();
    let store_for_updates = store.clone();
    std::thread::Builder::new()
        .name("slskrd-dl".to_owned())
        .spawn(move || {
            state_for_updates.note_progress(&id_for_updates, 0);
            // ⛔ Если запись уже терминальна или в финализации — НЕ ведём эту
            // передачу: иначе прогресс писался бы в чужую (отменённую) запись,
            // а по завершении уходил бы второй терминальный вебхук и второе
            // событие на тот же id.
            if !state_for_updates.update_active(&id_for_updates, |record| {
                record.status = "running".to_owned();
                record.mark_started();
            }) {
                return;
            }
            let _ = persist_state(&state_for_updates, &store_for_updates);
            // ⛔ Шов (`cfg(test)`): путь с префиксом `__hold__` держит запись
            // `running`, пока тест не отпустит — так проверяется HTTP-
            // переиспользование на живой, а не на проваленной записи.
            // Остальные пути проходят мимо: шов смотрит на маркер в пути, а не
            // на глобальный флаг.
            #[cfg(test)]
            transfer_test_seams::hold_if_requested(&path_for_updates);
            let started_at = std::time::Instant::now();
            let mut top_speed = 0.0f64;
            let mut admitted_size = vendor_size;
            let mut cancelled_by_watcher = false;
            // ⛔ Прогресс приходит каждые 128 КБ (`PROGRESS_INTERVAL_BYTES`
            // библиотеки). Переписывать с fsync снимок состояния на каждое
            // такое событие — сотни записей на один FLAC и износ носителя;
            // при этом восстановление идёт по фактической длине `.part`,
            // а не по счётчику. Поэтому: состояние пишется на смене статуса
            // (старт/финиш — здесь и после цикла) и на изменении размера
            // передачи, а прогресс и смена места в очереди — не чаще раза
            // в 30 секунд.
            const PERSIST_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);
            let mut last_persist = std::time::Instant::now();
            let mut dirty = false;
            while let Ok(status) = updates.recv() {
                // Структурные изменения (размер передачи, очередь) пишутся на
                // диск сразу: по ним строится resume. Прогресс — по таймеру.
                let mut force_persist = false;
                match status {
                    DownloadStatus::Queued => {
                        state_for_updates.note_remote_queued(&id_for_updates);
                        dirty = true;
                        force_persist = true;
                    }
                    DownloadStatus::InProgress {
                        bytes_downloaded,
                        total_bytes,
                        speed_bytes_per_sec,
                    } => {
                        if speed_bytes_per_sec.is_finite() && speed_bytes_per_sec > top_speed {
                            top_speed = speed_bytes_per_sec;
                        }
                        // ⛔ Терминальную запись не трогаем ВООБЩЕ: отмена в
                        // библиотеке асинхронна, и до события Cancelled приходят
                        // ещё InProgress. Они дописывали байты, и API показывал
                        // «отменено», но с растущим прогрессом. Проверено живьём.
                        // Найдено ревью Qwen.
                        state_for_updates.update_active(&id_for_updates, |record| {
                            if record.status == "queued" || record.status == "running" {
                                record.status = "running".to_owned();
                                record.mark_started();
                                record.bytes_downloaded = bytes_downloaded;
                                // Клиент знает настоящий размер: запрос размера у
                                // пира отдаётся в total_bytes. Без этого Size
                                // оставался 0 при вызове без поля size и прогресс
                                // посчитать было не из чего.
                                if total_bytes > 0 {
                                    record.size = total_bytes;
                                    // The peer may correct the catalog size when
                                    // it offers the transfer. The vendor uses
                                    // that corrected value in the .part identity.
                                    record.transfer_size = Some(total_bytes);
                                }
                                // (5) Ориентир для сверки целостности: если
                                // каталожного размера не было, берём первое
                                // сообщение пира. Оно не меньше реального файла,
                                // а сверка ищет именно «короче ожидаемого».
                                if record.expected_size == 0 && total_bytes > 0 {
                                    record.expected_size = total_bytes;
                                }
                            }
                        });
                        // Поправка манифеста под размер из оферты: вендор уже
                        // пишет .part по этой величине, поэтому идентичность на
                        // диске должна совпадать. Пишем один раз на изменение
                        // размера; отказ манифеста передачу не рвёт (vendor
                        // уже качает), но resume/salvage без него не сработают —
                        // поэтому это warn, а не silent.
                        if total_bytes > 0 && total_bytes != admitted_size {
                            admitted_size = total_bytes;
                            dirty = true;
                            force_persist = true;
                            if let Err(error) = crate::partial_identity::admit_transfer(
                                &download_dir,
                                &user_for_updates,
                                &path_for_updates,
                                total_bytes,
                            ) {
                                warn!(
                                    "манифест идентичности для {} не обновлён под размер {}: {error}",
                                    id_for_updates, total_bytes
                                );
                            }
                        }
                        let had_queue_position = state_for_updates
                            .download(&id_for_updates)
                            .is_some_and(|record| record.queue_position.is_some());
                        state_for_updates.note_progress(&id_for_updates, bytes_downloaded);
                        if had_queue_position {
                            // Байты пошли — место в очереди обнулилось: это
                            // структурное изменение, пишем сразу.
                            dirty = true;
                            force_persist = true;
                        }
                    }
                    DownloadStatus::Paused {
                        bytes_downloaded,
                        total_bytes,
                    } => {
                        state_for_updates.note_progress(&id_for_updates, bytes_downloaded);
                        state_for_updates.update_active(&id_for_updates, |record| {
                            record.bytes_downloaded = bytes_downloaded;
                            if total_bytes > 0 {
                                record.size = total_bytes;
                                record.transfer_size = Some(total_bytes);
                            }
                        });
                    }
                    DownloadStatus::Completed => {
                        // ⛔ `Completed` от библиотеки значит «передача
                        // кончилась», а не «файл проверен нашим сервисом».
                        // Текущий vendor шлёт событие ПОСЛЕ rename; прежние
                        // версии имели другой порядок. Статус ставит
                        // `finish_completed` — только по проверенному
                        // файлу. Раньше `succeeded` ставился здесь сразу, а
                        // пропавший файл давал лишь `warn!`: агент получал
                        // «скачано» с `local_path: null`. Ревью Gemini.
                        finish_completed(
                            &state_for_updates,
                            &id_for_updates,
                            &download_dir,
                            std::time::Duration::from_secs(15),
                            &v0_root,
                        );
                        if let Some(record) = state_for_updates.download(&id_for_updates) {
                            match record.status.as_str() {
                                "succeeded" => {
                                    let elapsed =
                                        started_at.elapsed().as_secs_f64().max(0.001);
                                    let fallback = record.size as f64 / elapsed;
                                    let speed = if top_speed > 0.0 {
                                        top_speed.max(fallback)
                                    } else {
                                        fallback
                                    };
                                    state_for_updates.record_peer_success(
                                        &record.user,
                                        speed,
                                        record.size,
                                    );
                                    info!(
                                        event = "download.succeeded",
                                        download_id = %record.id,
                                        peer = %record.user,
                                        bytes = record.size,
                                        speed_bps = speed,
                                        "загрузка завершена"
                                    );
                                }
                                "failed" => {
                                    let error = record.error.as_deref();
                                    let corrupt = error
                                        .is_some_and(|text| text.contains("повреждённый файл"));
                                    state_for_updates.record_peer_failure(
                                        &record.user, corrupt, error,
                                    );
                                    warn!(
                                        event = "download.failed",
                                        download_id = %record.id,
                                        peer = %record.user,
                                        reason_code = %classify_download_error(error),
                                        error = ?error,
                                        "проверка загрузки не прошла"
                                    );
                                }
                                _ => {}
                            }
                        }
                        break;
                    }
                    DownloadStatus::Cancelled => {
                        let changed = state_for_updates.update_active(&id_for_updates, |record| {
                            // Терминальный исход, поставленный раньше (например
                            // «остановлено: нет прогресса»), не переписываем.
                            if record.status == "queued" || record.status == "running" {
                                record.status = "cancelled".to_owned();
                                record.mark_finished();
                                record.error = Some("отменено".to_owned());
                            }
                        });
                        // Пользовательская отмена уже отправила webhook из
                        // cancel_download; watcher уведомляет только о
                        // самостоятельной отмене со стороны библиотеки/пира.
                        if changed {
                            cancelled_by_watcher = true;
                        }
                        break;
                    }
                    DownloadStatus::Failed(reason) => {
                        warn!(
                            event = "download.failed",
                            download_id = %id_for_updates,
                            peer = %user_for_updates,
                            reason_code = %classify_download_error(reason.as_deref()),
                            error = ?reason,
                            "загрузка {id_for_updates} провалена: {reason:?}"
                        );
                        let changed = state_for_updates.update_active(&id_for_updates, |record| {
                            record.status = "failed".to_owned();
                            record.mark_finished();
                            record.error = reason.clone();
                        });
                        if changed {
                            state_for_updates.record_peer_failure(
                                &user_for_updates,
                                false,
                                reason.as_deref(),
                            );
                        }
                        break;
                    }
                    DownloadStatus::TimedOut => {
                        warn!(
                            event = "download.failed",
                            download_id = %id_for_updates,
                            peer = %user_for_updates,
                            reason_code = "timeout",
                            "загрузка {id_for_updates}: таймаут"
                        );
                        let changed = state_for_updates.update_active(&id_for_updates, |record| {
                            record.status = "failed".to_owned();
                            record.mark_finished();
                            record.error = Some("таймаут".to_owned());
                        });
                        if changed {
                            state_for_updates.record_peer_failure(
                                &user_for_updates,
                                false,
                                Some("таймаут"),
                            );
                        }
                        break;
                    }
                }
                if dirty && (force_persist || last_persist.elapsed() >= PERSIST_INTERVAL) {
                    let _ = persist_state(&state_for_updates, &store_for_updates);
                    state_for_updates.trim_history(200);
                    dirty = false;
                    last_persist = std::time::Instant::now();
                }
            }
            // ⛔ Канал обновлений закрылся, а запись всё ещё «в работе»: передача
            // прервана обрывом сессии или уничтожением библиотеки. Без явной
            // обработки запись остаётся `running`, держит слот `max_active`
            // (лимит считается по статусу) и не завершается никогда: при
            // `transfer_timeout_seconds = 0` («доверяю библиотеке») её не тронет
            // и сторож зависаний. Три обрыва — и демон перестаёт качать.
            if mark_orphaned(&state_for_updates, &id_for_updates) {
                warn!(
                    "загрузка {}: канал обновлений закрыт на незавершённой передаче — помечаю failed",
                    id_for_updates
                );
            }
            // Терминальный исход: всегда фиксируем на диск и подрезаем историю.
            state_for_updates.trim_history(200);
            let _ = persist_state(&state_for_updates, &store_for_updates);
            if let Some(record) = state_for_updates.download(&id_for_updates) {
                let terminal = match record.status.as_str() {
                    "succeeded" | "failed" => true,
                    "cancelled" => cancelled_by_watcher,
                    _ => false,
                };
                if terminal {
                    // ⛔ Право на уведомление одно на запись: пока watcher стоял в
                    // `recv()`, сторож зависаний мог уже отправить `failed`
                    // (`cancel_stuck`). Второе одинаковое событие подписчику не нужно.
                    if state_for_updates.claim_terminal_notice(&id_for_updates) {
                        dispatch_webhooks(
                            state_for_updates.webhooks.clone(),
                            &state_for_updates.outbox,
                            &webhooks,
                            &record,
                        );
                        publish_download_complete(&state_for_updates.events, &record);
                    }
                }
            }
        })
        .map_err(|error| {
            // No watcher means nobody can account for this transfer: stop it
            // before releasing its slot, then persist the actual failure.
            let _ = client.cancel_download(user, remote_path);
            let reason = format!("spawn download watcher: {error}");
            fail_start(state, store, &id, &reason);
            reason
        })?;

    // Admission was committed before vendor start; the watcher owns subsequent
    // updates. A redundant save here could fail AFTER a real transfer started,
    // causing queue dispatch to treat that live transfer as a failed start.
    // Разметка: сюда доходят оба пути — свежая запись из begin_or_reuse и
    // запись, выданная из очереди (existing=Some); последнему caller-у важен
    // только id. Created корректен и для order_folder: он идёт с existing=None.
    Ok(BeginOutcome::Created(id))
}

/// Оставить кандидатов, чья длительность не расходится с медианой больше чем
/// на 10 с; кандидаты без длительности не отсеиваются. Медиана считается
/// ВНУТРИ одного трека: на широком запросе вроде «Korn» выдача содержит разные
/// песни, и общая медиана выкидывала бы целые треки, у которых просто другая
/// длительность. Если после фильтра ничего не осталось — вернуть исходный
/// список.
fn veto_duration_outliers(hits: Vec<SearchHit>) -> Vec<SearchHit> {
    use std::collections::HashMap;

    const DURATION_VETO_SECONDS: u32 = 10;
    let mut durations_by_track: HashMap<String, Vec<u32>> = HashMap::new();
    for hit in &hits {
        if let Some(duration) = hit.attribs.duration {
            durations_by_track
                .entry(crate::track::track_key(&hit.path))
                .or_default()
                .push(duration);
        }
    }
    let medians: HashMap<String, u32> = durations_by_track
        .into_iter()
        .filter_map(|(key, mut durations)| {
            if durations.len() < 3 {
                return None;
            }
            durations.sort_unstable();
            Some((key, durations[durations.len() / 2]))
        })
        .collect();
    if medians.is_empty() {
        return hits;
    }
    let filtered: Vec<SearchHit> = hits
        .iter()
        .filter(|hit| {
            let Some(median) = medians.get(&crate::track::track_key(&hit.path)) else {
                return true;
            };
            hit.attribs
                .duration
                .is_none_or(|duration| duration.abs_diff(*median) <= DURATION_VETO_SECONDS)
        })
        .cloned()
        .collect();
    if filtered.is_empty() {
        hits
    } else {
        filtered
    }
}

/// Поиск, выбор кандидата и старт загрузки — в потоке движка.
fn pick_and_start(
    client: &Client,
    state: &Arc<State>,
    store: &Store,
    config: &Config,
    query: &str,
    want_lossless: bool,
    avoid: &[String],
    operation: &Operation<'_>,
) -> Result<String, String> {
    let hits = search(client, query, None, None, config, operation)?.hits;
    let peers = state.peer_snapshot();
    let mut usable: Vec<_> = hits
        .into_iter()
        .filter(|h| h.free_slot)
        // ⛔ Пир, только что не отдавший файл (`The user went offline`,
        // `Overwhelmed with requests`), оказывается первым и по слоту, и по
        // скорости — и автоподбор звал его снова, тратя на провал ещё 15 с.
        // Агент, который сам повторяет fetch после transfer_failed, получал
        // ТУ ЖЕ загрузку. Найдено ревью Claude («может ли новый fetch взять
        // того же пира») — да, мог.
        .filter(|h| !avoid.iter().any(|name| name == &h.user))
        // Забаненные пиры в автоподбор не попадают вовсе.
        .filter(|h| !peers.get(&h.user).is_some_and(|stats| stats.banned))
        .collect();
    // ⛔ Порядок ответов сетевого поиска — это порядок прихода пакетов, а не
    // качество пира: `search()` сортирует, но фильтр `free_slot` и потери при
    // отборе перемешивают. Прежде брались ПЕРВЫЕ три — фактически случайные.
    // Агентскому пути нужен тот же порядок, что отдаёт `/api/searches`.
    usable.sort_by(|a, b| {
        b.free_slot
            .cmp(&a.free_slot)
            .then(
                peer_rank(peers.get(&b.user), b.speed.unwrap_or(0))
                    .total_cmp(&peer_rank(peers.get(&a.user), a.speed.unwrap_or(0))),
            )
            // 16/44.1 как норма: при равных слоте и скорости обычный CD-релиз
            // идёт раньше hi-res (24/96+), если пир не сообщил иного.
            .then(b.attribs.is_cd_quality().cmp(&a.attribs.is_cd_quality()))
            .then(b.size.cmp(&a.size))
    });
    if want_lossless {
        let lossless: Vec<_> = usable
            .iter()
            .filter(|h| crate::audio::is_lossless(&h.path))
            .cloned()
            .collect();
        if !lossless.is_empty() {
            usable = lossless;
            // Отбор по формату сохраняет порядок `usable` — пиры с лучшей
            // скоростью остаются первыми, `take(MAX_ATTEMPTS)` берёт их.
        }
    }
    // Отсекаем live/radio-версии и обрезанные файлы: если у большинства
    // кандидатов длительность известна и согласована, чужая длительность
    // (+10 с от медианы) — повод не тратить на них попытку.
    //
    // ⛔ Вето стояло ДО отбора формата: медиана считалась по смеси MP3 и FLAC,
    // и три коротких radio-рипа выбрасывали единственный полный FLAC как
    // выброс — автоподбор уходил в lossy-редакции против предпочтения
    // «сначала lossless». Теперь вето видит только оставшийся набор.
    usable = veto_duration_outliers(usable);
    if usable.is_empty() {
        return Err("не найдено ни одного пира со свободным слотом".to_owned());
    }

    // ⛔ Хиты пофайловые: один пир с треком в нескольких каталогах даёт
    // несколько кандидатов, и у него одинаковый рейтинг — take(3) мог выбрать
    // три пути одного пира. Если он синхронно отказывал в старте, все три
    // попытки сгорали на нём, и автоподбор падал при живых альтернативах.
    // Ретрай-путь это уже делал (`unique_peers`), автоподбор — нет.
    let mut seen_peers = std::collections::HashSet::new();
    usable.retain(|hit| seen_peers.insert(hit.user.clone()));

    // Retry only synchronous refusal. An accepted/queued id is not proof of
    // first bytes; watcher and status polling own the asynchronous outcome.
    const MAX_ATTEMPTS: usize = 3;
    let mut last_error = String::from("нет кандидатов");
    for (n, candidate) in usable.into_iter().take(MAX_ATTEMPTS).enumerate() {
        let id = match start_download_claimed(
            client,
            state,
            store,
            config,
            &candidate.user,
            &candidate.path,
            candidate.size,
            candidate.attribs,
            false,
            None,
            Some(query),
            None,
            None,
            None,
            operation,
        ) {
            Ok(outcome) => outcome.id().to_owned(),
            Err(error) => {
                warn!(
                    "[autopick] старт у {} отклонён: {error} — берём следующего",
                    candidate.user
                );
                if store.health_error().is_some() {
                    return Err(error);
                }
                last_error = error;
                continue;
            }
        };
        // Creation durably saved query metadata before admission. Existing ids
        // are not mutated; do not add a fallible commit after vendor start.
        info!(
            "[autopick] {}/{}{} ({} байт) -> {id}",
            n + 1,
            candidate.user,
            candidate
                .path
                .rsplit(['\\', '/'])
                .next()
                .unwrap_or(&candidate.path),
            candidate.size
        );
        // Do not hold the only worker for a queued transfer. Return admission,
        // allowing pump_queue/cancel to run on the next iteration immediately.
        return Ok(id);
    }
    Err(last_error)
}

impl Engine {
    /// Сколько секунд демон работает (для шапки морды и /api/status).
    pub fn uptime_seconds(&self) -> u64 {
        self.started_at.elapsed().as_secs()
    }

    /// Страница журнала событий — ровно то, что отдаёт `GET /api/v0/events`
    /// (форма `EventRecord` из slskd). Смещение и лимит уже проверены
    /// хендлером: `offset < 0` и `limit <= 0` туда не доходят.
    pub fn events_page(&self, offset: usize, limit: usize) -> Vec<crate::events::EventRecord> {
        self.state.events.page(offset, limit)
    }

    /// Страница журнала от курсора (`?after=<id>`) и общее число.
    pub fn events_page_from(
        &self,
        after: Option<&str>,
        limit: usize,
    ) -> (Vec<crate::events::EventRecord>, u64) {
        self.state.events.page_from(after, limit)
    }

    /// Страница журнала и общее число одним захватом блокировки: `page` +
    /// `count` по отдельности разъезжаются под нагрузкой, и `X-Total-Count`
    /// перестаёт соответствовать отданной странице.
    pub fn events_page_with_total(
        &self,
        offset: usize,
        limit: usize,
    ) -> (Vec<crate::events::EventRecord>, u64) {
        self.state.events.page_with_total(offset, limit)
    }

    /// Общее число записей журнала — для заголовка `X-Total-Count`.
    pub fn events_count(&self) -> u64 {
        self.state.events.count()
    }

    pub fn active_live_searches(&self) -> usize {
        self.live_searches
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Detailed diagnostics derived from retained download history and peer book.
    pub fn diagnostics(&self) -> serde_json::Value {
        let downloads = self.state.downloads();
        let peers = self.state.peer_snapshot();
        let mut by_status: std::collections::BTreeMap<String, u64> =
            std::collections::BTreeMap::new();
        let mut failures_by_code: std::collections::BTreeMap<String, u64> =
            std::collections::BTreeMap::new();
        let mut bytes_downloaded = 0u64;
        let mut bytes_succeeded = 0u64;
        let mut retries = 0u64;
        let mut recent_failed = Vec::new();
        for record in &downloads {
            *by_status.entry(record.status.clone()).or_default() += 1;
            bytes_downloaded = bytes_downloaded.saturating_add(record.bytes_downloaded);
            if record.retry_of.is_some() {
                retries = retries.saturating_add(1);
            }
            if record.status == "succeeded" {
                bytes_succeeded = bytes_succeeded.saturating_add(record.bytes_downloaded);
            }
            if record.status == "failed" {
                let code = classify_download_error(record.error.as_deref());
                *failures_by_code.entry(code.to_owned()).or_default() += 1;
                recent_failed.push(serde_json::json!({
                    "id": record.id.as_str(),
                    "user": record.user.as_str(),
                    "error_code": code,
                    "error": record.error.as_deref(),
                    "size": record.size,
                    "bytes_downloaded": record.bytes_downloaded,
                    "created_at": record.created_at,
                    "retry_of": record.retry_of.as_deref(),
                }));
            }
        }
        recent_failed.sort_by(|a, b| {
            b["created_at"]
                .as_u64()
                .unwrap_or(0)
                .cmp(&a["created_at"].as_u64().unwrap_or(0))
        });
        recent_failed.truncate(20);

        let mut banned = 0u64;
        let mut attempts = 0u64;
        let mut succeeded = 0u64;
        let mut failed = 0u64;
        let mut corrupt = 0u64;
        let mut bytes_ok = 0u64;
        let mut top_failing = Vec::new();
        for (user, stats) in &peers {
            if stats.banned {
                banned += 1;
            }
            attempts = attempts.saturating_add(stats.attempts);
            succeeded = succeeded.saturating_add(stats.succeeded);
            failed = failed.saturating_add(stats.failed);
            corrupt = corrupt.saturating_add(stats.corrupt);
            bytes_ok = bytes_ok.saturating_add(stats.bytes_ok);
            if stats.failed > 0 || stats.corrupt > 0 {
                top_failing.push(serde_json::json!({
                    "user": user.as_str(),
                    "attempts": stats.attempts,
                    "succeeded": stats.succeeded,
                    "failed": stats.failed,
                    "corrupt": stats.corrupt,
                    "banned": stats.banned,
                    "avg_speed_bps": stats.avg_speed_bps,
                    "last_error": stats.last_error.as_deref(),
                }));
            }
        }
        top_failing.sort_by(|a, b| {
            let a_bad = a["failed"].as_u64().unwrap_or(0) + a["corrupt"].as_u64().unwrap_or(0);
            let b_bad = b["failed"].as_u64().unwrap_or(0) + b["corrupt"].as_u64().unwrap_or(0);
            b_bad.cmp(&a_bad).then_with(|| {
                b["attempts"]
                    .as_u64()
                    .unwrap_or(0)
                    .cmp(&a["attempts"].as_u64().unwrap_or(0))
            })
        });
        top_failing.truncate(15);

        serde_json::json!({
            "version": env!("CARGO_PKG_VERSION"),
            "uptime_seconds": self.uptime_seconds(),
            "downloads": {
                "total": downloads.len(),
                "by_status": by_status,
                "running": self.state.active_count(),
                "queued": by_status.get("queued").copied().unwrap_or(0),
                "paused": by_status.get("paused").copied().unwrap_or(0),
                "pending": self.state.pending_len(),
                "max_active": self.state.max_active(),
                "retries": retries,
                "bytes_downloaded": bytes_downloaded,
                "bytes_succeeded": bytes_succeeded,
                "failures_by_code": failures_by_code,
                "recent_failed": recent_failed,
            },
            "peers": {
                "summary": {
                    "total": peers.len(),
                    "banned": banned,
                    "attempts": attempts,
                    "succeeded": succeeded,
                    "failed": failed,
                    "corrupt": corrupt,
                    "bytes_ok": bytes_ok,
                },
                "top_failing": top_failing,
            },
            "search": {
                "last_result_count": self.state.search(),
                "active_live_searches": self.active_live_searches(),
            },
            "session": {
                "drops": self.state.session_drops(),
                "last_error": self.state.last_error(),
            },
            "persistence": {
                "error": self.persistence_error(),
            },
        })
    }

    /// Служебные числа для `/api/stats`.
    ///
    /// Потоки и память читаются из `/proc/self` — без сторонних крейтов.
    pub fn stats(&self) -> serde_json::Value {
        let threads = std::fs::read_dir("/proc/self/task")
            .map(|dir| dir.count())
            .unwrap_or(0);
        let rss_kb = std::fs::read_to_string("/proc/self/status")
            .ok()
            .and_then(|text| {
                text.lines()
                    .find(|line| line.starts_with("VmRSS:"))
                    .and_then(|line| line.split_whitespace().nth(1))
                    .and_then(|value| value.parse::<u64>().ok())
            })
            .unwrap_or(0);
        let diag = self.diagnostics();
        serde_json::json!({
            "uptime_seconds": self.started_at.elapsed().as_secs(),
            "threads": threads,
            "rss_bytes": rss_kb.saturating_mul(1024),
            "active_downloads": self.state.active_count(),
            "pending": self.state.pending_len(),
            "total_downloads": self.state.downloads().len(),
            "completed_total": self.state.completed_total(),
            "max_active_downloads": self.state.max_active(),
            "last_error": self.state.last_error(),
            "session_drops": self.state.session_drops(),
            "persistence_error": self.persistence_error(),
            "last_search_count": self.state.search(),
            "active_live_searches": self.active_live_searches(),
            "downloads_by_status": diag["downloads"]["by_status"].clone(),
            "failure_codes": diag["downloads"]["failures_by_code"].clone(),
            "retries": diag["downloads"]["retries"].clone(),
            "bytes_downloaded": diag["downloads"]["bytes_downloaded"].clone(),
            "peers_total": diag["peers"]["summary"]["total"].clone(),
            "peers_banned": diag["peers"]["summary"]["banned"].clone(),
        })
    }

    pub fn public_config(&self) -> crate::config::PublicConfig<'_> {
        self.config.public()
    }

    /// Конфиг целиком — нужен slskd-совместимому слою (`/api/v0`): `options`
    /// и листинг каталога загрузок отдают те же корни, что настроены здесь.
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// Автоподбор пира: ищем файл в сети, берём лучшего по слоту и скорости.
    ///
    /// ⚠ Фибоначчи-паузы здесь НЕТ и быть не может: вызов синхронный, а ждать
    /// его результата умеет только «свой» поток. Вызывать из async-контекста
    /// (`tokio::spawn`) — значит держать блокировку в tokio-воркере.
    #[allow(clippy::needless_pass_by_value)]
    pub fn download_best(&self, query: String, want_lossless: bool) -> Result<String, String> {
        self.download_best_avoiding(query, want_lossless, Vec::new())
    }

    /// То же, но с запретом на пиров: их передача только что сорвалась.
    ///
    /// `avoid` не бывает пустым на бесконечное время: `/api/fetch` кладёт туда
    /// пиров из недавних `failed` по этому же треку. Пустой список — обычный
    /// автоподбор, поведение прежнее.
    pub fn download_best_avoiding(
        &self,
        query: String,
        want_lossless: bool,
        avoid: Vec<String>,
    ) -> Result<String, String> {
        let (reply, rx) = std::sync::mpsc::channel();
        // Через канал движка: поиск и старт загрузки должны идти в его потоке,
        // а не в tokio-воркере (иначе ватчер остаётся с мёртвым соединением).
        let caller = self.enqueue(
            &self.tx_urgent,
            Command::DownloadBest {
                query,
                want_lossless,
                avoid,
                reply,
            },
        )?;
        caller.wait_sync(rx)
    }

    /// Отменить активную загрузку. Пока передача идёт в потоке движка,
    /// отмена означает: помечаем запись и просим у движка снять передачу.
    pub async fn cancel(&self, id: &str) -> Result<(), String> {
        let record = self
            .state
            .download(id)
            .ok_or_else(|| "загрузка не найдена".to_owned())?;
        if matches!(record.status.as_str(), "succeeded" | "failed") {
            return Err("загрузка уже завершена".to_owned());
        }
        // ⛔ Раньше здесь только ставился статус `failed`, а библиотеку никто
        // не просил сбросить передачу: файл продолжал качаться и занимать слот.
        // Теперь отмена идёт через движок (он владеет клиентом).
        // No mutation here: enqueue can fail or the command can expire.
        let ask = DeferredCancel {
            user: record.user.clone(),
            path: record.remote_path.clone(),
            id: id.to_owned(),
            was_queued: false, // determined atomically by the command handler
        };
        let (reply, rx) = tokio::sync::oneshot::channel();
        let caller = self.enqueue(&self.tx_urgent, Command::Cancel { ask, reply })?;
        caller.wait(rx).await
    }
}

/// Исход явного удаления записи (не отмены): терминальные записи можно
/// снять из истории и, по запросу, удалить каталог загрузки с диска.
pub enum DeleteOutcome {
    Deleted {
        status: String,
        files_removed: bool,
    },
    /// Запись ещё живая — удалять нельзя, сначала отмена.
    Active {
        status: String,
    },
    Missing,
}

impl Engine {
    /// Удалить терминальную запись. Активные не трогаем: у владельца есть
    /// отдельная операция «отменить», а удаление записи посреди передачи
    /// осиротило бы работающую передачу.
    ///
    /// `remove_files` удаляет каталог `download_dir/<id>` целиком, только если
    /// он РЕАЛЬНО лежит внутри download_dir (canonicalize + префикс): id —
    /// компонент пути из состояния, но защита не полагается на это.
    pub async fn delete(&self, id: &str, remove_files: bool) -> Result<DeleteOutcome, String> {
        let Some(record) = self.state.download(id) else {
            return Ok(DeleteOutcome::Missing);
        };
        if !matches!(record.status.as_str(), "succeeded" | "failed" | "cancelled") {
            return Ok(DeleteOutcome::Active {
                status: record.status,
            });
        }
        // ⛔ Статус терминальный, но финализация ещё идёт (проверка размера и
        // перенос файла идут после смены статуса): удалять нельзя — файл остался
        // бы на диске без записи, а повторный заказ пошёл бы параллельно переносу.
        if self.state.is_finalizing(id) {
            return Ok(DeleteOutcome::Active {
                status: record.status,
            });
        }
        let mut files_removed = false;
        if remove_files {
            files_removed = remove_download_dir(&self.config.download_dir, id)?;
        }
        self.state.forget_download(id);
        persist_state(&self.state, &self.store)?;
        Ok(DeleteOutcome::Deleted {
            status: record.status,
            files_removed,
        })
    }
}

/// Удалить каталог одной загрузки внутри `download_root`.
///
/// `id` — компонент пути из состояния, но защита не полагается на это:
/// канонизируем корень и цель и требуем префикс. Симлинк наружу, чужой путь
/// и «..» файлов не трогают (возвращают `Ok(false)`), отсутствие каталога —
/// тоже `Ok(false)`: запись могла быть удалена руками.
fn remove_download_dir(download_root: &str, id: &str) -> Result<bool, String> {
    if id.is_empty() || id == "." || id == ".." || id.contains(['/', '\\']) {
        return Err("недопустимый идентификатор загрузки".to_owned());
    }
    // ⛔ Корень загрузок мог быть удалён руками (или смонтирован позже): раньше
    // `canonicalize` падал с ENOENT, `delete` с `files: true` возвращал ошибку, и
    // запись оставалась в истории навсегда — хотя удалять уже нечего.
    let root = match std::fs::canonicalize(download_root) {
        Ok(root) => root,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(format!("каталог загрузок {download_root}: {error}")),
    };
    // Каталог загрузки теперь `<трек> [<id8>]`; старые записи лежат в `root/<id>`.
    let target = existing_transfer_directory(&root, id).unwrap_or_else(|| root.join(id));
    match std::fs::canonicalize(&target) {
        Ok(real) if real.starts_with(&root) && real.is_dir() => {
            std::fs::remove_dir_all(&real)
                .map_err(|error| format!("удалить каталог {}: {error}", real.display()))?;
            Ok(true)
        }
        Ok(real) => {
            warn!(
                "удаление {}: каталог {} вне download_dir — файлы не тронуты",
                id,
                real.display()
            );
            Ok(false)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => {
            warn!("удаление {}: каталог не проверен: {error}", id);
            Ok(false)
        }
    }
}

/// Стартовать из очереди столько загрузок, сколько позволяет лимит слотов.
fn pump_queue(
    client: &Client,
    state: &Arc<State>,
    store: &Store,
    config: &Config,
    operation: &Operation<'_>,
) {
    // Retry failed background persistence before issuing any new transfer.
    if store.health_error().is_some() && persist_state(state, store).is_err() {
        return;
    }
    // ⚠️ Слот занимается здесь, в момент выдачи из очереди: `take_pending_for_slot`
    // переводит запись в `queued` в той же блокировке. Иначе два соседних
    // вызова видят «всего один running» и выдают по загрузке каждый.
    loop {
        if operation.check().is_err() {
            break;
        }
        let Some((id, user, remote_path, size)) = state.take_pending_for_slot() else {
            break;
        };
        // ⛔ Запись взята из очереди и УЖЕ в `running`: передаём её id явно,
        // иначе `begin_or_reuse` перезапишет её копией и сбросит статус.
        // Найдено ревью Claude.
        match start_download_claimed(
            client,
            state,
            store,
            config,
            &user,
            &remote_path,
            size,
            AudioAttribs::default(),
            false,
            Some(id.clone()),
            None,
            None,
            None,
            None,
            operation,
        ) {
            Ok(_) => {}
            Err(error) => {
                if error == "движок остановлен" || error.starts_with("состояние не сохранено:")
                {
                    // Stop or storage failure won before vendor start. Restore
                    // the popped reservation and stop dispatch while degraded.
                    state.requeue_unstarted_front(&id, &error);
                    let _ = persist_state(state, store);
                    break;
                }
                fail_start(state, store, &id, &error);
                // ⛔ Watcher для этой записи так и не запустился, а webhook
                // шлёт только он. Без этого загрузка из очереди, которую пир
                // отклонил на старте (частый исход в Soulseek), завершалась
                // для подписчика молча.
                if let Some(record) = state.download(&id) {
                    if record.status == "failed" {
                        dispatch_webhooks(
                            state.webhooks.clone(),
                            &state.outbox,
                            &config.webhooks(),
                            &record,
                        );
                        publish_download_complete(&state.events, &record);
                    }
                }
            }
        }
    }
}

/// Почему сессия потеряна — по данным библиотеки. В тестах значение может
/// подменить шов `session_test_seams`: `SessionWatch` живёт приватно в
/// soulseek-rs-lib, публичного сеттера у `Client` нет.
fn session_loss(client: &Client) -> Option<SessionLoss> {
    #[cfg(test)]
    if let Some(forced) = session_test_seams::forced_loss() {
        return Some(forced);
    }
    client.session_loss()
}

/// Причина потери по-русски: попадает и в журнал, и в `last_error`.
fn loss_reason(loss: SessionLoss) -> &'static str {
    match loss {
        SessionLoss::Displaced => "другой вход занял этот логин",
        SessionLoss::Disconnected => "соединение с сервером оборвалось",
    }
}

/// Исход переподключения — ровно три состояния, которые различает сторож.
pub(crate) enum Reconnect {
    /// `connect` + `login` прошли: сессия снова жива.
    Restored,
    /// Сервер отказал в логине (`Ok(false)`).
    Rejected,
    /// Не удалось ни соединиться, ни залогиниться.
    Unreachable(String),
}

/// Попытка вернуть сессию. В тестах исход подменяется швом: офлайн
/// `connect`/`login` не проходят, а настоящий отказ в проде — это `exit(3)`.
fn reconnect_session(client: &mut Client) -> Reconnect {
    #[cfg(test)]
    if let Some(outcome) = session_test_seams::take_reconnect() {
        return outcome;
    }
    match client.connect() {
        Ok(()) => match client.login() {
            Ok(true) => Reconnect::Restored,
            Ok(false) => Reconnect::Rejected,
            Err(error) => Reconnect::Unreachable(format!("ошибка логина: {error}")),
        },
        Err(error) => Reconnect::Unreachable(format!("переподключение не удалось: {error}")),
    }
}

/// Сторож сессии: библиотека держит одно соединение с сервером и сама не
/// перелогинивается. Потеря видна через `session_loss()`; лечим переподключением.
///
/// ⛔ Прежде ЛЮБАЯ неудача переподключения (в том числе обрыв WAN на 10 секунд)
/// завершалась `exit(3)`, а в юните стоит `RestartPreventExitStatus=3` — то
/// есть после перезагрузки роутера демон оставался лежать до ручного
/// вмешательства. Transient-сбой сети не должен превращаться в отказ сервиса:
/// при недоступности сервера процесс остаётся живым и пробует снова
/// (троттлинг в петле), а `exit(3)` остаётся только для отказа в логине —
/// там нужен человек, а не рестарт.
fn supervise_session(client: &mut Client, state: &Arc<State>, store: &Store) {
    let Some(loss) = session_loss(client) else {
        return;
    };
    warn!(
        event = "session.dropped",
        loss = loss_reason(loss),
        "сессия потеряна — переподключаюсь"
    );
    state.record_session_drop();
    // Причина потери фиксируется отдельной ячейкой: она не должна затирать
    // чужие `last_error`, а восстановление снимет только её.
    state.set_session_error(format!("сессия потеряна: {}", loss_reason(loss)));
    state.events.push(crate::events::EventRecord::new(
        "SoulseekClientDisconnected",
        serde_json::json!({ "message": format!("сессия потеряна: {}", loss_reason(loss)) }),
    ));
    // ⛔ `Displaced` — логин занял другой клиент. Мгновенный перелогин
    // вытеснял его обратно, и два клиента устраивали пинг-понг вытеснений:
    // передачи рвались, журнал забивался. Даём второму клиенту уйти (петля
    // троттлит переподключение) и прямо называем причину в статусе.
    if loss == SessionLoss::Displaced {
        warn!(
            event = "session.displaced",
            "логин занят другим клиентом — переподключусь позже, {RECONNECT_THROTTLE:?}"
        );
        state.set_session_error(
            "сессия потеряна: другой вход занял этот логин (закройте второй клиент)".to_owned(),
        );
        return;
    }
    match reconnect_session(client) {
        Reconnect::Restored => {
            info!(event = "session.reconnected", "сессия восстановлена");
            state.events.push(crate::events::EventRecord::new(
                "SoulseekClientConnected",
                serde_json::json!({ "message": "сессия восстановлена" }),
            ));
            #[cfg(test)]
            session_test_seams::on_restored();
            state.clear_session_error();
        }
        Reconnect::Rejected => {
            // Отказ в логине — не транзиент: рестарт не поможет, нужен оператор.
            // Состояние сохраняем, чтобы рестарт после правки конфига был чистым.
            let _ = persist_state(state, store);
            abandon_session("логин отклонён сервером")
        }
        Reconnect::Unreachable(error) => {
            // Сеть лежит: остаёмся живыми, отдаём `degraded` в статусе и
            // пробуем снова (петля троттлит попытки).
            warn!(event = "session.unreachable", %error, "сессия не восстановлена — попробую позже");
            state.set_session_error(format!("сессия не восстановлена: {error}"));
        }
    }
}

/// Отказ переподключения: в проде выходим, чтобы systemd поднял процесс начисто.
/// Тестовый шов оставляет процесс живым — иначе прогон тестов умирал бы здесь.
fn abandon_session(reason: &str) {
    #[cfg(test)]
    if session_test_seams::exit_disarmed() {
        warn!("{reason} — выход из процесса отключён тестовым швом");
        return;
    }
    warn!("{reason} — выходим для полного перезапуска");
    std::process::exit(3);
}

/// Швы сторожа сессии — только для тестов, не публичный API.
///
/// Потеря сессии в библиотеке выставляется изнутри актора
/// (`SessionWatch::record`), а `Client` не отдаёт ни `SessionWatch`, ни сеттера,
/// поэтому офлайн ветку `session_loss() == Some(_)` не пройти. Шов подменяет
/// ровно три вещи: факт потери, исход `connect`+`login` и выход из процесса.
/// Прод-поведение (`exit(3)`) не меняется: оно отключается только пока шов
/// взведён, и только в `cfg(test)`.
#[cfg(test)]
pub(crate) mod session_test_seams {
    #![allow(dead_code)]
    use super::{Reconnect, SessionLoss};
    use std::cell::Cell;

    // ⛔ Процесс-глобальные статики здесь — гонка, а не удобство: cargo гоняет
    // тесты одного таргета параллельными потоками, а `session_loss()` читают не
    // только тесты, которые взводят шов, но и живая петля `run_engine` (и
    // хендлер `/api/status`). Взведённая в одном тесте потеря видна чужому
    // движку: тот честно инкрементит `session_drops` (0 → 1) и снимает подмену
    // через `take_reconnect` + `on_restored`, после чего `reset()` или проверка
    // второго теста видят уже пустое состояние. Отсюда и флейк:
    // `left: 1, right: 0` в одном тесте и `left: Null, right: "disconnected"` в
    // другом при одном и том же коммите. Шов подменяет поведение только у той
    // нити, которая его взвела, поэтому чужие тесты и их движки его не видят.
    thread_local! {
        /// 0 — потери нет, иначе `SessionLoss as u8`.
        static FORCED_LOSS: Cell<u8> = const { Cell::new(0) };
        /// 0 — не подменять, 1 — `Restored`, 2 — `Rejected`.
        static NEXT_RECONNECT: Cell<u8> = const { Cell::new(0) };
        /// Пока взведён — `abandon_session` не завершает процесс.
        static EXIT_DISARMED: Cell<bool> = const { Cell::new(false) };
    }

    /// Сколько витков сделала живая петля `run_engine`. Только наблюдение:
    /// тест ждёт прогресса петли по состоянию, а не по `sleep`. Счётчик общий
    /// на процесс именно потому, что читается из чужой нити (нити петли).
    static ENGINE_PASSES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    /// Сделать вид, что сессия потеряна указанным образом, и не дать тесту
    /// умереть, если переподключение окажется отказным.
    pub fn force_loss(loss: SessionLoss) {
        FORCED_LOSS.with(|cell| cell.set(loss as u8));
        EXIT_DISARMED.with(|cell| cell.set(true));
    }

    /// Следующая попытка «переподключения» завершится успехом.
    pub fn reconnect_ok() {
        NEXT_RECONNECT.with(|cell| cell.set(1));
        EXIT_DISARMED.with(|cell| cell.set(true));
    }

    /// Следующая попытка «переподключения» будет отклонена сервером.
    pub fn reconnect_rejected() {
        NEXT_RECONNECT.with(|cell| cell.set(2));
        EXIT_DISARMED.with(|cell| cell.set(true));
    }

    /// Снять все подмены: дальше сторож работает как в проде.
    pub fn reset() {
        FORCED_LOSS.with(|cell| cell.set(0));
        NEXT_RECONNECT.with(|cell| cell.set(0));
        EXIT_DISARMED.with(|cell| cell.set(false));
    }

    pub fn forced_loss() -> Option<SessionLoss> {
        match FORCED_LOSS.with(Cell::get) {
            1 => Some(SessionLoss::Displaced),
            2 => Some(SessionLoss::Disconnected),
            _ => None,
        }
    }

    pub fn take_reconnect() -> Option<Reconnect> {
        match NEXT_RECONNECT.with(|cell| cell.replace(0)) {
            1 => Some(Reconnect::Restored),
            2 => Some(Reconnect::Rejected),
            _ => None,
        }
    }

    pub fn exit_disarmed() -> bool {
        EXIT_DISARMED.with(Cell::get)
    }

    /// Успешное восстановление гасит подменённую потерю — как настоящий
    /// `SessionWatch::clear()` в библиотеке.
    pub fn on_restored() {
        FORCED_LOSS.with(|cell| cell.set(0));
    }

    /// Отметка витка живой петли — чтобы тест дожидался её прогресса.
    pub fn note_engine_pass() {
        ENGINE_PASSES.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    /// Сколько витков петля сделала к этому моменту.
    pub fn engine_passes() -> usize {
        ENGINE_PASSES.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// Сколько пиров переспрашивать за один проход (раз в минуту).
///
/// Каждый `connect_peer` заставляет библиотеку заново зарегистрировать актора,
/// и старый завершается. Толпа сразу — тот самый потолок потоков, от которого
/// лечились; 60 в минуту убирает не меньше, чем создаёт поиск (25–30).
pub const RECONNECT_PER_MINUTE: usize = 60;

/// Сколько имён хранить в списке ожидания.
///
/// Список пополняется ВСЕМИ пирами из поиска (сотни), а разбирается по 60 в
/// минуту — без потолка он рос бы неограниченно. Старые имена всё равно
/// протухли: их акторы уже отпущены или уйдут сами.
pub const BACKLOG_MAX: usize = 500;

/// Опубликовать событие о терминальном исходе файла в журнал (`GET /api/v0/events`).
///
/// slskd шлёт `DownloadFileComplete` на завершение файла
/// (`src/slskd/Events/Types/Events.cs`); в `data` — camelCase-тело без
/// служебных полей. Отмену (`cancelled`) сюда не пишем: это не завершение
/// файла, и клиент не должен считать её доставкой.
fn publish_download_complete(
    events: &std::sync::Arc<crate::events::EventLog>,
    record: &DownloadRecord,
) {
    if !matches!(record.status.as_str(), "succeeded" | "failed") {
        return;
    }
    events.push(crate::events::EventRecord::new(
        "DownloadFileComplete",
        serde_json::json!({
            "username": record.user,
            "filename": record.remote_path,
            "size": record.size,
            "state": record.status,
        }),
    ));
}

/// Отправить webhook-уведомление о терминальном исходе загрузки.
///
/// Поддерживается `http://` (TLS-приёмник — на его стороне). Каждый приёмник
/// обслуживается отдельным потоком, чтобы недоступный хост не задерживал
/// движок. Доставка повторяется (`webhook_attempts`) с линейным бэкоффом, а
/// итог каждой доставки пишется в журнал (`GET /api/webhooks`): «ушло или
/// нет» видно без grep'а журнала приёмника.
fn dispatch_webhooks(
    journal: std::sync::Arc<crate::state::WebhookJournal>,
    outbox: &std::sync::Arc<crate::webhook_outbox::WebhookOutbox>,
    webhooks: &crate::config::WebhookConfig,
    record: &DownloadRecord,
) {
    // Фильтр исходов: подписчику часто нужен только `failed`, и слать ему
    // успехи — это его трафик и его шум.
    if webhooks.urls.is_empty() || !webhooks.wants(&record.status) {
        return;
    }
    let payload = serde_json::json!({
        "event": "download_finished",
        "status": record.status,
        "id": record.id,
        "user": record.user,
        "remote_path": record.remote_path,
        "bytes_downloaded": record.bytes_downloaded,
        "size": record.size,
        "local_path": record.local_path,
        "error": record.error,
        "timestamp": unix_now(),
    })
    .to_string();
    let attempts = webhooks.attempts.max(1);
    for url in webhooks.urls.clone() {
        let payload = payload.clone();
        let journal = journal.clone();
        let token = webhooks.token.clone();
        let status = record.status.clone();
        let download_id = record.id.clone();
        // ⛔ Событие сначала ложится на диск: рестарт между исходом и отправкой
        // раньше терял его навсегда. Вычеркнем после успешной доставки.
        let outbox = outbox.clone();
        let appended = outbox.append(&url, &payload, u32::try_from(attempts).unwrap_or(u32::MAX));
        let entry = appended.id.clone();
        if !appended.durable {
            // Событие уйдёт, если успеет до рестарта; но оператор обязан знать,
            // что очередь не на диске — это видно и в `/api/status`.
            warn!(event = "webhook.outbox.not_durable", download_id = %download_id, url = %url,
                  "webhook-очередь: событие не легло на диск, рестарт его потеряет");
        }
        // ⛔ Поток на каждое событие без потолка: пачка одновременных исходов
        // при зависшем приёмнике поднимала десятки потоков (EAGAIN на ARM).
        // Сверх потолка событие уже лежит в durable-очереди — его заберёт
        // периодический свип.
        if WEBHOOK_INFLIGHT.load(std::sync::atomic::Ordering::Relaxed) >= MAX_WEBHOOK_INFLIGHT {
            warn!(
                event = "webhook.delivery_deferred",
                url = %url,
                download_id = %download_id,
                "webhook: доставка отложена до свипа очереди (лимит одновременных)"
            );
            continue;
        }
        WEBHOOK_INFLIGHT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let _ = std::thread::Builder::new()
            .name("slskrd-webhook".to_owned())
            .spawn(move || {
                let _guard = InflightGuard::new();
                let mut http_code = 0u16;
                let mut error = String::new();
                let mut delivered = false;
                let mut used = 0u32;
                for attempt in 1..=attempts {
                    used = u32::try_from(attempt).unwrap_or(u32::MAX);
                    let (code, result) = post_json_http(&url, payload.as_bytes(), &token);
                    http_code = code;
                    match result {
                        Ok(()) => {
                            delivered = true;
                            break;
                        }
                        Err(reason) => {
                            error = reason;
                            // Линейный бэкофф: приёмник мог перезапускаться, а
                            // повтор через 200 мс дешевле потерянного события.
                            // Потолок 2 с — поток не должен висеть минутами.
                            // ⛔ Сон после ПОСЛЕДНЕЙ попытки был лишним: повтора
                            // уже не будет, а поток держит ресурсы.
                            if attempt < attempts {
                                let delay = 200u64.saturating_mul(attempt as u64).min(2_000);
                                std::thread::sleep(std::time::Duration::from_millis(delay));
                            }
                        }
                    }
                }
                if !delivered {
                    warn!("webhook {url}: {error} (попыток: {used}) — событие остаётся в очереди");
                } else {
                    outbox.mark_done(&entry);
                }
                journal.record(crate::state::WebhookDelivery {
                    url,
                    event: "download_finished".to_owned(),
                    status,
                    download_id,
                    http_code,
                    attempts: used,
                    ok: delivered,
                    at: unix_now(),
                });
            });
    }
}

/// Сколько доставок вебхуков может идти одновременно.
const MAX_WEBHOOK_INFLIGHT: usize = 4;

/// Сколько потоков доставки живёт сейчас.
static WEBHOOK_INFLIGHT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Снять счётчик при выходе потока — в том числе на панике.
struct InflightGuard;

impl InflightGuard {
    fn new() -> Self {
        Self
    }
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        WEBHOOK_INFLIGHT.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Как часто свипать очередь недоставленных вебхуков.
///
/// ⛔ Досылка была ТОЛЬКО на старте: событие, чей приёмник не поднялся вместе
/// с демоном, ждало следующего рестарта — днями. Свип забирает записи старше
/// `OUTBOX_SWEEP_AGE`, чтобы не дублировать те, что сейчас несёт поток
/// `dispatch_webhooks`.
const OUTBOX_SWEEP_EVERY: std::time::Duration = std::time::Duration::from_secs(60);
const OUTBOX_SWEEP_AGE: std::time::Duration = std::time::Duration::from_secs(120);

/// Идёт ли уже поток досылки очереди (см. `replay_outbox`).
static OUTBOX_REPLAY_RUNNING: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Unix-время в секундах — для `timestamp` события и метки журнала.
fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

/// Подключиться к `address` (host:port) в пределах общего бюджета `timeout`.
///
/// Если имя разрешилось в несколько адресов, все попытки делят один дедлайн:
/// иначе недоступный хост с N адресами занял бы поток на N × timeout.
fn connect_http_stream(
    address: &str,
    timeout: std::time::Duration,
) -> Result<std::net::TcpStream, String> {
    let deadline = std::time::Instant::now() + timeout;
    let mut last_error = None;
    let mut connected = None;
    for socket_address in std::net::ToSocketAddrs::to_socket_addrs(address)
        .map_err(|error| format!("resolve: {error}"))?
    {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        match std::net::TcpStream::connect_timeout(&socket_address, remaining) {
            Ok(stream) => {
                connected = Some(stream);
                break;
            }
            Err(error) => last_error = Some(error),
        }
    }
    match connected {
        Some(stream) => Ok(stream),
        None => Err(match last_error {
            Some(error) => format!("connect: {error}"),
            None => "connect: адрес не найден".to_owned(),
        }),
    }
}

/// Доставить тело на `url`. Возвращает HTTP-код последней попытки (0 —
/// соединение не дошло) и итог: `Ok`, если приёмник ответил 2xx.
fn post_json_http(url: &str, body: &[u8], token: &str) -> (u16, Result<(), String>) {
    use std::io::Write;
    let rest = match url.strip_prefix("http://") {
        Some(rest) => rest,
        None => return (0, Err("только http:// webhook-и поддерживаются".to_owned())),
    };
    let (host_port, path) = match rest.split_once('/') {
        Some((host, tail)) => (host, format!("/{tail}")),
        None => (rest, "/".to_owned()),
    };
    if host_port.is_empty() {
        return (0, Err("пустой хост".to_owned()));
    }
    let address = if host_port.contains(':') {
        host_port.to_owned()
    } else {
        format!("{host_port}:80")
    };
    // ⛔ `TcpStream::connect` без таймаута ждёт недоступный хост минутами
    // (повторы SYN ядра), и потоки webhook'ов копятся. Общий бюджет — 5 с:
    // если имя разрешилось в несколько адресов, они делят этот бюджет, а не
    // получают по 5 с каждый. Тот же таймаут — на запись/чтение.
    let connect_timeout = std::time::Duration::from_secs(5);
    let mut stream = match connect_http_stream(&address, connect_timeout) {
        Ok(stream) => stream,
        Err(error) => return (0, Err(error)),
    };
    let timeout = Some(connect_timeout);
    let _ = stream.set_write_timeout(timeout);
    let _ = stream.set_read_timeout(timeout);
    let mut head = format!(
        "POST {path} HTTP/1.1\r\nHost: {host_port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    // Токен приёмника: по нему он отличает наши события от чужих. Значение
    // проверено при загрузке конфига (печатный ASCII без пробелов), поэтому
    // в заголовок уходит как есть — CR/LF в нём невозможны.
    if !token.trim().is_empty() {
        head.push_str(&format!("X-Slskrd-Token: {}\r\n", token.trim()));
    }
    head.push_str("\r\n");
    if let Err(error) = stream
        .write_all(head.as_bytes())
        .and_then(|()| stream.write_all(body))
    {
        return (0, Err(format!("write: {error}")));
    }
    let code = match read_status_code(&mut stream) {
        Ok(code) => code,
        Err(reason) => return (0, Err(reason)),
    };
    if (200..300).contains(&code) {
        (code, Ok(()))
    } else {
        (code, Err(format!("HTTP {code}")))
    }
}

/// Код из строки статуса HTTP-ответа.
///
/// ⛔ Раньше код читался ОДНИМ `read()` в буфер на 64 байта: если приёмник
/// отдавал строку статуса частями (или сначала `100 Continue`), «HTTP/1.1 » без
/// цифр давало код 0 — доставка считалась неуспешной, шёл повтор, и приёмник
/// получал ДУБЛЬ уже доставленного события. Читаем до `\r\n`, отбрасываем 1xx.
fn read_status_code(stream: &mut std::net::TcpStream) -> Result<u16, String> {
    use std::io::Read;
    const MAX_HEAD: usize = 1024;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let mut buffer: Vec<u8> = Vec::with_capacity(128);
    let mut chunk = [0u8; 64];
    loop {
        if let Some(end) = buffer.windows(2).position(|window| window == b"\r\n") {
            let line = String::from_utf8_lossy(&buffer[..end]).into_owned();
            let code = line
                .split_whitespace()
                .nth(1)
                .and_then(|value| value.parse::<u16>().ok())
                .unwrap_or(0);
            // Пустая строка и 1xx — не финальный ответ: настоящий код придёт
            // следующей строкой статуса.
            if line.trim().is_empty() || (100..200).contains(&code) {
                buffer.drain(..end + 2);
                continue;
            }
            return Ok(code);
        }
        if buffer.len() > MAX_HEAD {
            return Err("ответ приёмника без строки статуса".to_owned());
        }
        if std::time::Instant::now() > deadline {
            return Err("приёмник не прислал строку статуса".to_owned());
        }
        match stream.read(&mut chunk) {
            Ok(0) => return Err("приёмник закрыл соединение без ответа".to_owned()),
            Ok(read) => buffer.extend_from_slice(&chunk[..read]),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(format!("read: {error}")),
        }
    }
}

/// Список пиров, которых надо переспросить, чтобы отпустить их потоки.
///
/// Отдельная структура, а не `VecDeque`: у неё есть потолок и учёт отброшенных.
#[derive(Default)]
pub struct PeerBacklog {
    pub queue: std::collections::VecDeque<String>,
    /// Те же имена для проверки за O(1): раньше на каждый поиск строился
    /// `HashSet` из всей очереди (до 500 имён) — лишняя работа в движке.
    known: std::collections::HashSet<String>,
    /// Сколько имён выкинули в последнем пополнении (для лога).
    pub dropped: Option<usize>,
}

/// Пачка, которую движок переспросит прямо сейчас.
pub struct ReconnectBatch {
    pub peers: Vec<String>,
    pub dropped: Option<usize>,
}

impl PeerBacklog {
    /// Добавить пира; при переполнении выкидываются самые старые.
    /// Повторное имя игнорируется (уже в очереди).
    pub fn push(&mut self, user: String) {
        if !self.known.insert(user.clone()) {
            return;
        }
        self.queue.push_back(user);
        while self.queue.len() > BACKLOG_MAX {
            if let Some(old) = self.queue.pop_front() {
                self.known.remove(&old);
            }
            self.dropped = Some(self.dropped.unwrap_or(0) + 1);
        }
    }

    /// Взять до `limit` имён и очистить учёт отброшенных.
    ///
    /// ⚠️ `drain(..).take(limit)` НЕ работает: `drain` осушает вектор целиком,
    /// и `take` лишь отрезает уже опустевшее — очередь терялась. Поэтому берём
    /// `pop_front` ровно `limit` раз.
    pub fn take_batch(&mut self, limit: usize) -> ReconnectBatch {
        let mut peers = Vec::with_capacity(limit.min(self.queue.len()));
        for _ in 0..limit {
            match self.queue.pop_front() {
                Some(user) => {
                    self.known.remove(&user);
                    peers.push(user);
                }
                None => break,
            }
        }
        ReconnectBatch {
            peers,
            dropped: self.dropped.take(),
        }
    }
}

/// Возраст `.part`, после которого файл считается мусором обрыва.
///
/// Библиотека не удаляет недокачанное сама: обрыв пира оставлял файл навсегда
/// и диск копился «битыми flac» на разборе. Сутки — с большим запасом: живая
/// загрузка столько не качается.
const STALE_PART_SECONDS: u64 = 24 * 60 * 60;

/// Удалить `.part` старше `max_age_secs`. Возвращает число удалённых.
pub fn clean_stale_parts(dir: &str, max_age_secs: u64) -> usize {
    clean_stale_parts_except(dir, max_age_secs, &std::collections::HashSet::new())
}

fn clean_stale_parts_except(
    dir: &str,
    max_age_secs: u64,
    protected: &std::collections::HashSet<std::path::PathBuf>,
) -> usize {
    fn clean(
        path: &std::path::Path,
        now: std::time::SystemTime,
        max_age_secs: u64,
        protected: &std::collections::HashSet<std::path::PathBuf>,
    ) -> usize {
        let Ok(entries) = std::fs::read_dir(path) else {
            return 0;
        };
        let mut removed = 0;
        for entry in entries.flatten() {
            let item = entry.path();
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                removed += clean(&item, now, max_age_secs, protected);
                continue;
            }
            if !item
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("part"))
            {
                continue;
            }
            let old_enough = entry
                .metadata()
                .and_then(|meta| meta.modified())
                .ok()
                .and_then(|modified| now.duration_since(modified).ok())
                .is_some_and(|age| age.as_secs() > max_age_secs);
            if old_enough && !protected.contains(&item) && std::fs::remove_file(&item).is_ok() {
                removed += 1;
            }
        }
        removed
    }
    clean(
        std::path::Path::new(dir),
        std::time::SystemTime::now(),
        max_age_secs,
        protected,
    )
}

/// Число потоков в сотнях (для лога; на слабой ARM это видно до EAGAIN).
fn thread_count_mb() -> Option<u64> {
    let count = std::fs::read_dir("/proc/self/task").ok()?.count() as u64;
    Some(count / 100)
}

/// Запрос на отмену, переданный в поток движка.
pub struct DeferredCancel {
    pub user: String,
    pub path: String,
    pub id: String,
    /// Была ли загрузка в очереди (тогда библиотеку дёргать не нужно).
    pub was_queued: bool,
}

/// Снять передачу в библиотеке и отметить запись отменённой.
fn cancel_download(
    client: &Client,
    state: &Arc<State>,
    store: &Store,
    config: &Config,
    ask: &DeferredCancel,
) -> Result<(), String> {
    // ⛔ Сначала АТОМАРНО отбираем запись, и только потом трогаем библиотеку.
    // Иначе (как раньше) `cancel_download` уходил в библиотеку ещё до проверки
    // статуса — в том числе для уже завершённой передачи. Текущий vendor
    // отправляет Completed после rename; finalizing защищает проверку файла.
    // Ревью Gemini (двойная блокировка) и ChatGPT (порядок вызова).
    let (outcome, was_queued) =
        state.cancel_and_dequeue(&ask.id, "отменено пользователем".to_owned());
    match outcome {
        // Уже терминальная или её нет — библиотеку не трогаем, и не врём,
        // будто отменили. Найдено ревью Claude.
        CancelOutcome::AlreadyFinished => {
            return Err("загрузка уже завершена — отменять нечего".to_owned())
        }
        CancelOutcome::NotFound => return Err("загрузка не найдена".to_owned()),
        CancelOutcome::Cancelled => {}
    }
    // ⛔ Отменённую запись надо вынуть из очереди: иначе элемент переживает
    // запись и висит мусором. Найдено ревью ChatGPT.
    let library_had_it = !was_queued && client.cancel_download(&ask.user, &ask.path);
    let label = if library_had_it {
        "отменено пользователем"
    } else if was_queued {
        "отменено пользователем (была в очереди)"
    } else {
        // Библиотека уже не знала эту передачу: отменять нечего,
        // но и притворяться, что отменили, нечестно.
        "отменено пользователем (передача уже не шла)"
    };
    state.update_download(&ask.id, |record| {
        record.error = Some(label.to_owned());
    });
    // ⛔ `?` выходил раньше оповещения: при сбое записи состояния подписчик не
    // узнавал об отмене. Оповещаем всегда, ошибку возвращаем после.
    let persisted = persist_state(state, store);
    // ⛔ Право на уведомление одно на запись — как в watcher и `cancel_stuck`.
    // Здесь оно не бралось: отмена могла гони с завершением передачи, и
    // подписчик получал два события (`cancelled` и `succeeded`) на одну запись.
    if state.claim_terminal_notice(&ask.id) {
        if let Some(record) = state.download(&ask.id) {
            dispatch_webhooks(
                state.webhooks.clone(),
                &state.outbox,
                &config.webhooks(),
                &record,
            );
            publish_download_complete(&state.events, &record);
        }
    }
    persisted
}

/// Ответить отказом тому, кто ждёт результат протухшей команды.
fn reject_stale(command: Command, waited: std::time::Duration) {
    let reason = format!(
        "движок занят {:.0} с — команда устарела",
        waited.as_secs_f64()
    );
    reject_command(command, reason);
}

fn reject_command(command: Command, reason: String) {
    match command {
        Command::Search { reply, .. } => {
            // У поиска ответ — просто список: пустой означает «ничего не нашли».
            // Отказ виден в журнале; клиент не должен ждать ещё раз.
            warn!("устаревший поиск отклонён: {reason}");
            let _ = reply.send(Err(reason));
        }
        Command::Download { reply, .. } => {
            let _ = reply.send(Err(reason));
        }
        Command::DownloadBest { reply, .. } => {
            let _ = reply.send(Err(reason));
        }
        Command::DownloadBestAsync { reply, .. } => {
            let _ = reply.send(Err(reason));
        }
        Command::Browse { reply, .. } => {
            let _ = reply.send(Err(reason));
        }
        Command::FolderContents { reply, .. } => {
            let _ = reply.send(Err(reason));
        }
        Command::DownloadFolder { reply, .. } => {
            let _ = reply.send(Err(reason));
        }
        Command::Cancel { reply, .. } => {
            let _ = reply.send(Err(reason));
        }
        Command::Pause { reply, .. } => {
            let _ = reply.send(Err(reason));
        }
        Command::Resume { reply, .. } => {
            let _ = reply.send(Err(reason));
        }
        Command::Retry { reply, .. } => {
            let _ = reply.send(Err(reason));
        }
        Command::Uploads { reply } => {
            let _ = reply.send(Err(reason));
        }
        Command::CancelUpload { reply, .. } => {
            let _ = reply.send(Err(reason));
        }
        Command::UserPresence { reply, .. } => {
            let _ = reply.send(Err(reason));
        }
        Command::Shutdown { .. } => {} // never acknowledge a rejected shutdown as completed
    }
}

/// Проверить скачанный файл: размер и (для FLAC) читаемость заголовка.
///
/// ⛔ Размер библиотека пишет свой, и он же лежит в записи — сверять его с
/// самим собой бессмысленно. Сверяем ФАКТИЧЕСКИЙ размер на диске с тем, что
/// заявил пир, и требуем узнаваемого заголовка формата: нулевой файл или
/// обрезанный кусок маскировались под «готово».
pub fn verify_download(file: &std::path::Path) -> Result<(), String> {
    verify_download_sized(file, 0)
}

/// То же, но со сверкой объёма.
///
/// ⛔ Библиотека переписывает `size` на то, что сообщил пир в `InProgress`
/// (проверено: заявленные 131 МБ стали 35 МБ), а `Completed` приходит и на
/// ОБОРВАННУЮ передачу. Сигнатуры `fLaC` в начале файла достаточно, чтобы
/// обрезанный FLAC прошёл проверку, поэтому сверяем ещё и длину: файл короче
/// ожидаемого — недокачанный. `expected == 0` значит «размер неизвестен»,
/// сверять не с чем.
pub fn verify_download_sized(file: &std::path::Path, expected: u64) -> Result<(), String> {
    let meta = std::fs::metadata(file).map_err(|error| format!("нет файла: {error}"))?;
    if meta.len() == 0 {
        return Err("файл нулевого размера".to_owned());
    }
    if expected > 0 && meta.len() < expected {
        return Err(format!("недокачано: {} из {expected} байт", meta.len()));
    }
    let ext = file
        .extension()
        .map(|ext| ext.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    if ext != "flac" {
        return Ok(());
    }
    let mut header = [0u8; 4];
    use std::io::Read;
    let mut file_handle =
        std::fs::File::open(file).map_err(|error| format!("не открылся: {error}"))?;
    file_handle
        .read_exact(&mut header)
        .map_err(|error| format!("обрезан: {error}"))?;
    if &header != b"fLaC" {
        return Err("не FLAC (нет сигнатуры fLaC)".to_owned());
    }
    Ok(())
}

/// Повторить загрузку с ДРУГИМ пиром.
///
/// ⛔ Провал пира в Soulseek — норма (ушёл офлайн, отдал битый файл). Запись
/// оставалась `failed` навсегда, и клиенту приходилось искать заново.
pub fn retry_download(
    client: &Client,
    state: &Arc<State>,
    store: &Store,
    config: &Config,
    id: &str,
) -> Result<String, String> {
    // Preserve the standalone library API; Engine dispatch always supplies its
    // own shared stop signal and caller admission through the guarded entry.
    let control = WorkerControl::default();
    let request = Request::new(std::time::Instant::now() + COMMAND_MAX_WAIT);
    let operation = Operation {
        control: &control,
        request: Some(&request),
    };
    retry_download_guarded(client, state, store, config, id, &operation)
}

fn retry_download_guarded(
    client: &Client,
    state: &Arc<State>,
    store: &Store,
    config: &Config,
    id: &str,
    operation: &Operation<'_>,
) -> Result<String, String> {
    operation.check()?;
    let record = state
        .download(id)
        .ok_or_else(|| "загрузка не найдена".to_owned())?;
    if record.status != "failed" {
        return Err("повторить можно только проваленную загрузку".to_owned());
    }
    match state.retry_family_existing(id) {
        Ok(Some(existing)) => return Ok(existing),
        Ok(None) => {}
        Err(crate::state::RetryError::FamilySucceeded(done)) => {
            return Err(format!("семейство уже завершено успешно: {done}"))
        }
        Err(error) => return Err(error.to_string()),
    }
    let query = retry_query(&record);
    let hits = search(client, &query, None, None, config, operation)?.hits;
    let tried_peers = state.retry_family_peers(id);
    let mut unique_peers = std::collections::HashSet::new();
    let peers = state.peer_snapshot();
    let candidates = retry_candidates(&record, hits, &peers)
        .into_iter()
        .filter(|hit| !tried_peers.contains(&hit.user))
        .filter(|hit| unique_peers.insert(hit.user.clone()))
        .collect::<Vec<_>>();
    let mut last_error = "другого пира с этим треком в исходном формате не нашлось".to_owned();
    for candidate in candidates.into_iter().take(3) {
        match start_download_claimed(
            client,
            state,
            store,
            config,
            &candidate.user,
            &candidate.path,
            candidate.size,
            candidate.attribs,
            false,
            None,
            Some(&query),
            Some(id),
            None,
            None,
            operation,
        ) {
            Ok(outcome) => {
                let new_id = outcome.id().to_owned();
                state.update_download(id, |old| {
                    old.error = Some(format!("повторено как {new_id}"));
                });
                persist_state(state, store)
                    .map_err(|error| format!("{error}; downloadId={new_id}"))?;
                return Ok(new_id);
            }
            Err(error) => {
                if store.health_error().is_some() {
                    return Err(error);
                }
                last_error = error;
            }
        }
    }
    Err(last_error)
}

/// Проверить, что шары существуют и не пусты.
///
/// ⛔ `share_dirs` отдаётся библиотеке молча: если каталог пуст или не
/// существует, сеть видит нас как пира без файлов, и очереди к нам
/// растягиваются — без единой ошибки в логе. Проверяем на старте.
fn verify_shares(config: &Config) {
    if config.share_dirs.is_empty() {
        warn!("шары не заданы: сеть будет ставить нас в конец очередей");
        return;
    }
    for dir in &config.share_dirs {
        let path = std::path::Path::new(dir);
        if !path.is_dir() {
            warn!("шар {dir} не найден — сеть его не увидит");
            continue;
        }
        let files = std::fs::read_dir(path)
            .map(|entries| entries.count())
            .unwrap_or(0);
        if files == 0 {
            warn!("шар {dir} пуст — сеть увидит пира без файлов");
        } else {
            info!("шар {dir}: {files} записей верхнего уровня");
        }
    }
}

/// Потолок числа пир-акторов в реестре библиотеки.
///
/// В покое живёт 7–30 акторов, после поиска пик около тысячи. 128 — заведомо
/// выше рабочего и заведомо ниже того, где начинается EAGAIN на ARM.
const MAX_PEERS: usize = 128;

/// Скорость пира из ответа на поиск, байт/с.
///
/// ⛔ Поле `avgspeed` в протоколе Soulseek — БАЙТЫ в секунду, а не килобиты:
/// так его отправляет сама библиотека (`build_send_upload_speed(bytes_per_second)`),
/// так его читают slskd (`uploadSpeed`) и Nicotine+. Прежний код умножал его
/// на 125 («килобиты → байты»): обычные 2–3 МБ/с превращались в сотни МБ/с,
/// а пиры быстрее ~10 МБ/с упирались в порог правдоподобия и получали `None`.
/// Итог — лучшие пиры шли в хвост автоподбора и выпадали из `/api/v0` при
/// `minimumPeerUploadSpeed > 0` (Soulbeet шлёт 10).
///
/// 0 значит «пир не сообщил»; значения выше порога — мусор, их тоже не отдаём,
/// чтобы сортировка не выносила такого пира наверх.
/// Тестовый доступ к поиску каталога загрузки по id (см. `review_fixes`).
#[cfg(test)]
pub(crate) fn existing_transfer_dir_for_test(root: &str, id: &str) -> Option<std::path::PathBuf> {
    existing_transfer_directory(std::path::Path::new(root), id)
}

pub(crate) fn peer_speed_bytes(raw: u32) -> Option<u64> {
    let bytes = u64::from(raw);
    (bytes > 0 && bytes <= MAX_PLAUSIBLE_PEER_SPEED).then_some(bytes)
}

/// Верхняя граница правдоподобной скорости пира, байт/с.
///
/// 10 Гбит/с — потолок, выше которого ответ заведомо не отражает реальную
/// скорость пира (наблюдали 2.9 ГБ/с от одного и того же поля).
const MAX_PLAUSIBLE_PEER_SPEED: u64 = 10_000_000_000 / 8;

/// Текущее число потоков процесса.
pub fn current_threads() -> usize {
    std::fs::read_dir("/proc/self/task")
        .map(|dir| dir.count())
        .unwrap_or(0)
}

/// Как часто проверять передачи на простой.
///
/// Проверка недорогая (счётчик по уже загруженным записям), но держать её в
/// каждом витке незачем: скользящее окно в 5 с не изменит вердикта.
const STALL_CHECK_EVERY: std::time::Duration = std::time::Duration::from_secs(5);

/// Сколько ждать освобождения `write`-замка клиента после снятия живых поисков.
/// Поиск проверяет флаг отмены на каждом ответе (секунды), 3 с — с запасом;
/// дальше ждём блокирующе, как раньше: сессию восстанавливать всё равно надо.
const RECONNECT_LOCK_GRACE: std::time::Duration = std::time::Duration::from_secs(3);

/// Как часто пробовать переподключение, пока сервер недоступен: чаще — шум и
/// нагрузка без толку, реже — затягивается восстановление после блипа сети.
const RECONNECT_THROTTLE: std::time::Duration = std::time::Duration::from_secs(20);

/// Причина снятия передачи, чей канал обновлений закрылся.
const ORPHANED_BY_SESSION_LOSS: &str = "сессия потеряна: передача прервана, повторите загрузку";

/// Пометить передачу `failed`, если её watcher потерял канал, пока она ещё
/// «в работе». Возвращает `true`, если запись действительно была снята.
///
/// ⛔ Пир здесь не виноват (обрыв сессии — не его отказ), поэтому
/// `record_peer_failure` не зовём: иначе сетевой сбой на нашей стороне банил бы
/// подряд всех пиров.
fn mark_orphaned(state: &Arc<State>, id: &str) -> bool {
    state
        .update_download_with(id, |record| {
            // ⛔ Снимались и `queued`: записи, которые ещё не начинались (`.part`
            // нет, место в очереди есть), становились терминально проваленными
            // после обрыва сессии — и оператор вручную ретраил то, что должно
            // было просто дождаться слота. Очередь обслуживает `pump_queue`
            // после восстановления.
            if record.status.as_str() == "running" {
                record.status = "failed".to_owned();
                record.mark_finished();
                record.error = Some(ORPHANED_BY_SESSION_LOSS.to_owned());
                true
            } else {
                false
            }
        })
        .unwrap_or(false)
}

/// Отменить передачу, признанную зависшей.
///
/// ⛔ Отличается от `cancel_download` тем, что НЕ верит, будто библиотека о ней
/// знает: запись могла остаться `running` после отказа в старте (см.
/// `start_download`) и в библиотеке её нет. Поэтому статус ставим сразу, а
/// `cancel_download` зовём только как доброе дело — его `false` не повод
/// оставить запись живой.
fn cancel_stuck(
    client: &Client,
    state: &Arc<State>,
    store: &Store,
    ask: &DeferredCancel,
    webhooks: &crate::config::WebhookConfig,
) -> Result<(), String> {
    // ⛔ Порядок важен: сначала АТОМАРНО забираем запись из `running`, и только
    // потом трогаем библиотеку.
    //
    // Раньше `client.cancel_download(...)` стоял ВНУТРИ аргумента
    // `finish_if_running`, а аргументы вычисляются ДО вызова. Значит отмена
    // уходила в библиотеку ещё до проверки статуса — в том числе для передачи,
    // которая уже завершилась. По контракту библиотеки `Completed` приходит
    // ДО финального переименования `.part`, так что отмена могла навредить
    // финализации готового файла. Найдено ревью ChatGPT.
    let claimed = state.finish_if_running(
        &ask.id,
        "failed",
        Some("остановлено: истёк бюджет прогресса или удалённой очереди".to_owned()),
    );
    if !claimed {
        // Запись уже терминальная: трогать библиотеку нельзя, это не наша передача.
        return Ok(());
    }
    let library_had_it = client.cancel_download(&ask.user, &ask.path);
    // ⛔ Штраф пиру начислялся ДО проверки, знала ли библиотека передачу. Если
    // её там уже не было (рассинхрон/актор умер), провал записывался
    // невиновному пиру и топил его в ранге автоподбора.
    if library_had_it {
        state.record_peer_failure(
            &ask.user,
            false,
            Some("остановлено: истёк бюджет прогресса или удалённой очереди"),
        );
    } else {
        state.update_download(&ask.id, |record| {
            record.error = Some(
                "остановлено: истёк бюджет ожидания (передача в библиотеке уже не шла)".to_owned(),
            );
        });
    }
    // ⛔ `?` выходил раньше оповещения: при ошибке записи состояния (диск полон,
    // том read-only) подписчик не получал ни вебхука, ни `DownloadFileComplete`,
    // хотя передача уже снята. Оповещаем всегда, ошибку возвращаем после.
    let persisted = persist_state(state, store);
    // ⛔ Сторож зависаний — терминальный путь БЕЗ своего watcher'а: запись уже
    // `failed`, а watcher молчит именно потому, что передача зависла (иначе
    // сторож не сработал бы). Без этого вызова подписчик на webhook не узнавал
    // об исходе вообще — единственный терминальный путь без оповещения.
    // Право одноразовое: если watcher всё-таки проснётся, второй раз не отправит.
    if let Some(record) = state.download(&ask.id) {
        if record.status == "failed" && state.claim_terminal_notice(&ask.id) {
            dispatch_webhooks(state.webhooks.clone(), &state.outbox, webhooks, &record);
            publish_download_complete(&state.events, &record);
        }
    }
    // Состояние не сохранилось — это надо сказать движку (503/деградация), но
    // уже после того, как подписчик узнал об исходе.
    persisted
}
