use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;

/// Приоритет новой загрузки по умолчанию (середина шкалы 0–9).
pub const DEFAULT_PRIORITY: u8 = 5;
/// Верхняя граница приоритета очереди.
pub const MAX_PRIORITY: u8 = 9;

fn default_priority() -> u8 {
    DEFAULT_PRIORITY
}

/// Один запрос на скачивание.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadRecord {
    pub id: String,
    pub user: String,
    pub remote_path: String,
    /// Текущий размер: библиотека перезаписывает его тем, что пир сообщил в
    /// ходе передачи. Для проверки целостности НЕ годится.
    pub size: u64,
    /// Размер из поискового результата — независимый ориентир.
    ///
    /// ⛔ `size` перезаписывается событиями `InProgress total_bytes`, поэтому
    /// оборванная передача даёт совпадающие `size` и `bytes_downloaded` и
    /// сверка проходит впустую. Здесь — что пир заявил в каталоге ДО передачи.
    #[serde(default)]
    pub expected_size: u64,
    /// Последний размер передачи, подтверждённый vendor-крейтом.
    ///
    /// Входит в имя `.part`; обновляется при сообщении пира о размере,
    /// но не из текущего числа скачанных байт. `Some(0)` — размер пока
    /// неизвестен, `None` — старая запись без сохранённой идентичности.
    #[serde(default)]
    pub transfer_size: Option<u64>,
    /// queued | running | paused | succeeded | failed | cancelled
    pub status: String,
    /// Приоритет очереди: 0..=9, больше — раньше; равные — в порядке FIFO.
    #[serde(default = "default_priority")]
    pub priority: u8,
    pub bytes_downloaded: u64,
    pub local_path: Option<String>,
    pub error: Option<String>,
    /// Метка создания (секунды от эпохи): порядок истории и подрезка.
    #[serde(default)]
    pub created_at: u64,
    /// Когда передача реально стартовала — первый переход в `running`.
    ///
    /// ⛔ `startedAt` в v0-проекции брался из `created_at`, то есть клиент
    /// считал длительность от постановки в очередь: в очереди пира можно
    /// простоять час, и «скорость» с «elapsed» показывали чушь.
    #[serde(default)]
    pub started_at: Option<u64>,
    /// Когда передача достигла терминального статуса.
    ///
    /// ⛔ `endedAt` считался как «сейчас» на каждом опросе: завершённая
    /// передача «заканчивалась» снова и снова, и клиент, оценивающий по нему
    /// скорость, видел убывающие значения.
    #[serde(default)]
    pub finished_at: Option<u64>,
    /// Текст запроса, которым загрузка была найдена (только автоподбор).
    ///
    /// ⛔ Раньше связи «запись → запрос» не было вовсе, и запрет писать тому же
    /// пиру (`avoid` в `/api/fetch`) работал поиском подстроки в пути пира.
    /// Путь пира — `music\Korn\1994 - Korn\01 Blind.flac`, запрос —
    /// `korn blind`: подстроки нет, запрет пуст, и повторный `fetch` звал
    /// ровно того же упавшего пира. Проверено на живой истории (53 провала).
    /// Пусто у явно заданных загрузок — им автоподбор не нужен.
    #[serde(default)]
    pub query: Option<String>,
    /// Место в очереди пира (из `Download::queue_position`), пока передача
    /// стоит в очереди. `None` — пир места не сообщил или очередь покинута.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_position: Option<u32>,
    /// Аудио-атрибуты из ответа пира (поиск, каталог, повтор). Пустые
    /// значения означают, что пир их не объявил; запись переживает рестарт.
    #[serde(default)]
    pub attribs: AudioAttribs,
    /// Parent download ID for bounded retry chains.
    #[serde(default)]
    pub retry_of: Option<String>,
    /// Replicated on surviving family members; independent of history trimming.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_family: Option<RetryFamily>,
    /// slskd-совместимый стейджинг (`/api/v0`): подкаталог `v0_download_dir`,
    /// куда файл переезжает после успешной приёмки. Клиент (Soulbeet) ищет
    /// файл ровно в `<его DOWNLOAD_PATH>/<destination>/<basename>`.
    /// `None` — обычная загрузка UI/MCP, она остаётся в `download_dir/<id>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destination: Option<String>,
    /// Батч `/api/v0/transfers/downloads/batches`, которым файл заказан:
    /// slskd-клиент группирует прогресс по `batchId`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_id: Option<String>,
}

/// Hard bound, including the original peer. Never evict a peer to allow retry.
pub const MAX_RETRY_FAMILY_PEERS: usize = 64;

/// Максимум записей в книге репутации: старые неактивные вытесняются,
/// забаненные не вытесняются никогда.
pub const MAX_TRACKED_PEERS: usize = 2000;

/// Скользящая статистика пира по завершённым передачам.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PeerStats {
    /// Завершённые исходы (succeded + failed); отмены пользователем сюда не входят.
    #[serde(default)]
    pub attempts: u64,
    #[serde(default)]
    pub succeeded: u64,
    #[serde(default)]
    pub failed: u64,
    #[serde(default)]
    pub cancelled: u64,
    /// Провалы валидации файла (размер/сигнатура/недокачка).
    #[serde(default)]
    pub corrupt: u64,
    /// Экспоненциальное среднее скорости успешных передач, байт/с.
    #[serde(default)]
    pub avg_speed_bps: f64,
    #[serde(default)]
    pub bytes_ok: u64,
    #[serde(default)]
    pub last_success_at: u64,
    #[serde(default)]
    pub last_failure_at: u64,
    #[serde(default)]
    pub banned: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ban_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

/// Скорость, которая подставляется, когда пир её не объявил и истории нет.
///
/// ⛔ Раньше при нулевой скорости (`SearchHit.speed: None` → `0`, либо легаси
/// запись без `avg_speed_bps`) ранг возвращался как голый `quality` ∈ [0, 1], а у
/// любого пира с ненулевой заявкой — `speed × quality` (тысячи). Разные шкалы:
/// надёжный пир с неизвестной скоростью проигрывал любому мусорному пиру с
/// заявкой («50 успехов из 50» ниже «0 из 19»). Теперь шкала одна: неизвестная
/// скорость — это не ноль, а консервативная константа ниже типичного канала.
const UNKNOWN_SPEED_BPS: f64 = 50_000.0;

/// Априорный множитель для пира без истории: он не лучше проверенного.
///
/// ⛔ Раньше новичок получал множитель 1.0, а пир с историей — меньше единицы
/// (штраф за провалы). То есть при равной скорости 10 успехов из 10 (≈0.92)
/// проигрывали новичку (1.0), и автоподбор предпочитал неизвестное проверенному.
const NEWCOMER_PRIOR: f64 = 0.5;

/// Оценка пира для автоподбора/повтора: выше — лучше.
///
/// Новый пир без истории оценивается по заявленной скорости (прежнее
/// поведение). История умножает скорость на надёжность и штраф за битые
/// файлы; вес истории растёт с числом исходов. Забаненные — `-inf`.
pub fn peer_rank(stats: Option<&PeerStats>, advertised_speed_bps: u64) -> f64 {
    let mut advertised = advertised_speed_bps as f64;
    if advertised <= 0.0 {
        advertised = UNKNOWN_SPEED_BPS;
    }
    let Some(stats) = stats else {
        return advertised * NEWCOMER_PRIOR;
    };
    if stats.banned {
        return f64::NEG_INFINITY;
    }
    let attempts = stats.succeeded.saturating_add(stats.failed);
    // ⛔ Штраф считался как `corrupt × 0.25` без привязки к объёму истории:
    // 1000 успехов и 3 битых файла давали множитель 0.25, и надёжный пир
    // проигрывал почти любому. Штраф должен быть ДОЛЕЙ битых, а не счётчиком.
    let corrupt_share = (stats.corrupt as f64) / (attempts as f64 + 2.0);
    if attempts == 0 {
        return advertised * NEWCOMER_PRIOR;
    }
    let success_rate = (stats.succeeded as f64 + 1.0) / (attempts as f64 + 2.0);
    let quality = (success_rate - corrupt_share).max(0.0);
    let history_speed = if stats.avg_speed_bps.is_finite() && stats.avg_speed_bps > 0.0 {
        stats.avg_speed_bps
    } else {
        0.0
    };
    let speed = if history_speed > 0.0 {
        let weight = (attempts as f64 / (attempts as f64 + 2.0)).clamp(0.0, 0.8);
        weight * history_speed + (1.0 - weight) * advertised
    } else {
        advertised
    };
    // Скорость уже не ноль (см. `UNKNOWN_SPEED_BPS`): шкала одна для всех.
    speed * quality
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetryFamily {
    pub root_id: String,
    pub attempted_peers: Vec<String>,
    #[serde(default)]
    pub saturated: bool,
    /// Preserve success even when the successful record itself is trimmed.
    #[serde(default)]
    pub succeeded_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RetryError {
    ParentNotFound,
    ParentNotFailed,
    PeerAlreadyTried(String),
    FamilySaturated,
    FamilySucceeded(String),
    IdExists,
}

impl std::fmt::Display for RetryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ParentNotFound => write!(f, "retry parent not found"),
            Self::ParentNotFailed => write!(f, "retry parent is no longer failed"),
            Self::PeerAlreadyTried(peer) => write!(f, "retry peer already tried: {peer}"),
            Self::FamilySaturated => write!(f, "retry family peer history saturated"),
            Self::FamilySucceeded(id) => write!(
                f,
                "retry family already succeeded as {id} (history trimmed)"
            ),
            Self::IdExists => write!(f, "retry download ID already exists"),
        }
    }
}

impl std::error::Error for RetryError {}

impl DownloadRecord {
    /// Отметить реальный старт (первый переход в `running`).
    pub fn mark_started(&mut self) {
        if self.started_at.is_none() {
            self.started_at = Some(unix_now());
        }
    }

    /// Отметить терминальный исход. Время фиксируется ОДИН раз, поэтому
    /// `endedAt` у клиента не уползает на каждом опросе.
    pub fn mark_finished(&mut self) {
        let now = unix_now();
        self.started_at.get_or_insert(now);
        self.finished_at.get_or_insert(now);
    }

    pub fn started(&self) -> bool {
        self.bytes_downloaded > 0
    }

    pub fn slot_reserved(&self) -> bool {
        self.status == "running"
    }

    pub fn phase(&self) -> &'static str {
        match self.status.as_str() {
            "queued" => "queued_local",
            "running" if self.started() => "transferring",
            "running" => "reserved",
            "paused" => "paused",
            "succeeded" => "succeeded",
            "failed" => "failed",
            "cancelled" => "cancelled",
            _ => "unknown",
        }
    }
}

/// Нормализовать текст ошибки загрузки в стабильный код для статистики/логов.
///
/// Коды не зависят от языка сообщения пира/библиотеки и от локали UI.
pub fn classify_download_error(error: Option<&str>) -> &'static str {
    let Some(text) = error.map(str::trim).filter(|text| !text.is_empty()) else {
        return "unknown";
    };
    // ⛔ `to_ascii_lowercase` не понижает кириллицу: «ТАЙМАУТ» не совпадал.
    let lower = text.to_lowercase();
    if lower.contains("user went offline")
        || lower.contains("went offline")
        || lower.contains("offline")
        || lower.contains("офлайн")
    {
        return "peer_offline";
    }
    if lower.contains("overwhelmed") {
        return "peer_overwhelmed";
    }
    if lower.contains("file not shared")
        || lower.contains("not shared")
        || lower.contains("не расшар")
    {
        return "file_not_shared";
    }
    // ⛔ `timed out` — не подстрока `timeout`: `io::ErrorKind::TimedOut` пишет
    // «connection timed out (os error 110)», reqwest — «operation timed out».
    // Без этой строки все сетевые таймауты падали в «other».
    if lower.contains("timeout")
        || lower.contains("timed out")
        || lower.contains("таймаут")
        || lower.contains("истекло время")
        || lower.contains("время ожидания")
    {
        return "timeout";
    }
    if lower.contains("поврежд")
        || lower.contains("corrupt")
        || lower.contains("целост")
        || lower.contains("checksum")
    {
        return "corrupt_file";
    }
    // ⛔ Голое `state` ловило ИМЯ ФАЙЛА: трек «State of Mind.mp3» в тексте
    // ошибки давал код `persistence`. Оставляем только однозначные маркеры.
    if lower.contains("durable admission")
        || lower.contains("persist")
        || lower.contains("сохран")
        || lower.contains("state.json")
        || lower.contains("state file")
        || lower.contains("состояни")
    {
        return "persistence";
    }
    if lower.contains("no space")
        || lower.contains("enospc")
        || lower.contains("диск")
        || lower.contains("disk")
    {
        return "disk";
    }
    if lower.contains("повторено") || lower.contains("retry") {
        return "retried";
    }
    if lower.contains("бюджет")
        || lower.contains("остановлено")
        || lower.contains("stalled")
        || lower.contains("нет прогресса")
    {
        return "stalled";
    }
    if lower.contains("не удалось начать") || lower.contains("start") {
        return "start_error";
    }
    if lower.contains("не найден")
        || lower.contains("no candidate")
        || lower.contains("no peer")
        || lower.contains("другого пира")
    {
        return "no_candidates";
    }
    "other"
}

#[cfg(test)]
mod classify_tests {
    use super::classify_download_error;

    #[test]
    fn classifies_known_failures() {
        assert_eq!(
            classify_download_error(Some("The user went offline")),
            "peer_offline"
        );
        assert_eq!(
            classify_download_error(Some("Overwhelmed with requests; try again later.")),
            "peer_overwhelmed"
        );
        assert_eq!(
            classify_download_error(Some("File not shared.")),
            "file_not_shared"
        );
        assert_eq!(
            classify_download_error(Some("повреждённый файл: размер не совпал")),
            "corrupt_file"
        );
        assert_eq!(
            classify_download_error(Some(
                "остановлено: истёк бюджет прогресса или удалённой очереди"
            )),
            "stalled"
        );
        assert_eq!(classify_download_error(None), "unknown");
        assert_eq!(classify_download_error(Some("something else")), "other");
    }
}

/// Аудио-атрибуты файла из ответа пира на поиск.
///
/// Коды атрибутов протокола Soulseek: 0 — битрейт (кбит/с), 1 — длительность
/// (с), 2 — VBR (0/1), 4 — частота дискретизации (Гц), 5 — разрядность (бит).
/// Ноль означает «пир не сообщил» и превращается в `None`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioAttribs {
    #[serde(default)]
    pub bitrate: Option<u32>,
    #[serde(default)]
    pub duration: Option<u32>,
    #[serde(default)]
    pub vbr: Option<bool>,
    #[serde(default)]
    pub sample_rate: Option<u32>,
    #[serde(default)]
    pub bit_depth: Option<u32>,
}

impl AudioAttribs {
    /// Разобрать `File::attribs` из ответа пира.
    pub fn from_protocol_attribs(map: &HashMap<u32, u32>) -> Self {
        let nonzero = |key: u32| map.get(&key).copied().filter(|value| *value > 0);
        Self {
            bitrate: nonzero(0),
            duration: nonzero(1),
            vbr: map.get(&2).map(|value| *value != 0),
            sample_rate: nonzero(4),
            bit_depth: nonzero(5),
        }
    }

    /// Стандартное качество (CD): 16 бит / 44.1–48 кГц или атрибуты не заданы.
    /// Нужно, чтобы hi-res не вытеснял обычный lossless, если его не просили.
    pub fn is_cd_quality(&self) -> bool {
        let depth_ok = self.bit_depth.is_none_or(|depth| depth <= 16);
        let rate_ok = self.sample_rate.is_none_or(|rate| rate <= 48_000);
        depth_ok && rate_ok
    }

    /// Ни один атрибут не объявлен.
    pub fn is_empty(&self) -> bool {
        self.bitrate.is_none()
            && self.duration.is_none()
            && self.vbr.is_none()
            && self.sample_rate.is_none()
            && self.bit_depth.is_none()
    }

    /// Дополнить только пустые поля: уже известные значения не затираются
    /// пустым или менее полным ответом.
    pub fn fill_missing(&mut self, other: &Self) {
        self.bitrate = self.bitrate.or(other.bitrate);
        self.duration = self.duration.or(other.duration);
        self.vbr = self.vbr.or(other.vbr);
        self.sample_rate = self.sample_rate.or(other.sample_rate);
        self.bit_depth = self.bit_depth.or(other.bit_depth);
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct SearchHit {
    pub user: String,
    pub path: String,
    pub size: u64,
    pub free_slot: bool,
    pub speed: Option<u64>,
    #[serde(default)]
    pub attribs: AudioAttribs,
    /// Сколько файлов в очереди на отдачу у этого пира (из трейлера ответа поиска).
    #[serde(default)]
    pub queue_length: u32,
    /// Сколько своих файлов пир держит закрытыми (locked) в этом ответе.
    #[serde(default)]
    pub locked_file_count: u32,
}

/// Пир, ответивший на поиск только закрытыми (locked) файлами. В обычные
/// результаты такие файлы не попадают, но `/api/v0` отдаёт ответ с пустым
/// `files` и `lockedFileCount > 0` — по нему Soulbeet показывает «N locked files».
#[derive(Debug, Clone)]
pub struct SearchLockedPeer {
    pub user: String,
    pub free_slot: bool,
    pub speed: Option<u64>,
    pub queue_length: u32,
    pub locked_file_count: u32,
}

/// Результат блокирующего поиска движка: аудио-хиты и пиры только с
/// locked-файлами.
#[derive(Debug, Clone, Default)]
pub struct SearchOutcome {
    pub hits: Vec<SearchHit>,
    pub locked_peers: Vec<SearchLockedPeer>,
}

/// Один каталог из расшаренного листинга пира (`browse`) или ответа на
/// folder-contents: имя каталога и его файлы (имя файла без пути каталога).
#[derive(Debug, Clone, serde::Serialize)]
pub struct FolderEntry {
    pub name: String,
    pub files: Vec<FolderFile>,
}

/// Файл в каталоге пира. Атрибуты (битрейт/длительность) пир мог не объявить —
/// тогда `None`, а не ноль: ноль выглядел бы как «бесплатный битрейт».
/// В JSON None НЕ сериализуется (ключ отсутствует, «absent» — как обещает
/// MCP-описание slskrd_folder_contents), а не `null` (ревью Qwen №11:
/// агент не может проверять наличие поля через `in`).
#[derive(Debug, Clone, serde::Serialize)]
pub struct FolderFile {
    pub name: String,
    pub size: u64,
    /// Код 0 — битрейт в килобитах/с (как его шлёт сеть).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bitrate_kbps: Option<u32>,
    /// Код 1 — длительность в секундах.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_seconds: Option<u32>,
    /// Код 2 — признак VBR.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vbr: Option<bool>,
    /// Код 4 — частота дискретизации в герцах.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sample_rate_hz: Option<u32>,
    /// Код 5 — разрядность в битах.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bit_depth: Option<u32>,
}

impl FolderFile {
    /// Те же поля в форме атрибутов, которую хранит запись загрузки.
    pub fn audio_attribs(&self) -> AudioAttribs {
        AudioAttribs {
            bitrate: self.bitrate_kbps,
            duration: self.duration_seconds,
            vbr: self.vbr,
            sample_rate: self.sample_rate_hz,
            bit_depth: self.bit_depth,
        }
    }
}

/// Итог заказа целой папки: сколько файлов увидели, сколько ушло в загрузки,
/// сколько уже шли (повторный заказ папки — норма, а не ошибка).
#[derive(Debug, Clone, serde::Serialize)]
pub struct FolderOrder {
    pub folder: String,
    pub total_files: usize,
    pub audio_files: usize,
    pub ordered: usize,
    pub already_active: usize,
    pub failed: usize,
    pub download_ids: Vec<String>,
    /// Последняя ошибка старта (если была): порядок папки не валим из-за
    /// одного файла, но и не прячем отказ.
    pub last_error: Option<String>,
}

#[cfg(test)]
#[path = "state_remote_queue_tests.rs"]
mod remote_queue_tests;

#[cfg(test)]
#[path = "state_retry_tests.rs"]
mod retry_tests;

#[derive(Default)]
pub struct Inner {
    /// Completed received; keep the slot and protect validation from cancellation.
    pub finalizing: std::collections::HashSet<String>,
    /// Записи, по которым терминальное уведомление (webhook + событие
    /// `download.complete`) уже отправлено. Терминальный исход ставят ДВА пути —
    /// watcher в конце своей работы и сторож зависаний (`cancel_stuck`), — и без
    /// этого набора подписчик получал два одинаковых события. Набор не
    /// персистится: после рестарта терминальные записи никого не уведомляют.
    pub noticed: std::collections::HashSet<String>,
    pub downloads: HashMap<String, DownloadRecord>,
    /// Очередь ожидающих слотов: (id, user, remote_path, size).
    pub pending: Vec<(String, String, String, u64)>,
    /// Сколько загрузок доехало в этом процессе (для `/api/stats`).
    pub completed_total: u64,
    /// id -> (последний замеченный объём, когда он изменился).
    /// Нужно, чтобы отличить медленную загрузку от зависшей.
    pub progress: HashMap<String, (u64, std::time::Instant)>,
    /// First remote Queued event; repeated queue reports do not extend the budget.
    pub remote_queued: HashMap<String, std::time::Instant>,
    /// Только счётчик последнего поиска: сами результаты держать в памяти
    /// незачем — их никто не читает, а поиск отдаёт тысячи записей (утечка до 400 МБ).
    pub last_search_count: usize,
    pub last_error: Option<String>,
    /// Потеря сессии — отдельная ячейка, а не `last_error`: восстановление
    /// обязано снимать только её, чужие ошибки (хранилище, поиск) остаются.
    pub session_error: Option<String>,
    /// Репутация и баны пиров; сериализуется в state.json вместе с историей.
    pub peers: BTreeMap<String, PeerStats>,
    /// Сколько раз агент вызывал каждый MCP-инструмент: по этому видно, какие
    /// инструменты мертвы. Живёт с процессом, как и `session_drops`.
    pub mcp_calls: BTreeMap<String, McpCallStat>,
    /// Обратный индекс рёбер семейств ретраев. Не сериализуется: он выводится
    /// из `retry_of`/`retry_family` записей и строится по мере их загрузки,
    /// поэтому старый `state.json` без индекса читается как обычно.
    pub retry_index: RetryIndex,
}

/// Счётчик вызовов одного MCP-инструмента.
#[derive(Debug, Default, Clone)]
pub struct McpCallStat {
    pub calls: u64,
    pub errors: u64,
    /// Unix-время последнего вызова.
    pub last_at: u64,
}

/// Итог доставки webhook'а: по нему видно, доходит ли событие до приёмника,
/// без grep'а журнала приёмника и без догадок «наверное, отправилось».
#[derive(Debug, Clone, serde::Serialize)]
pub struct WebhookDelivery {
    /// Приёмник, которому доставали.
    pub url: String,
    /// Что отправляли: имя события (`download_finished`).
    pub event: String,
    /// Терминальный исход загрузки: succeeded | failed | cancelled.
    pub status: String,
    /// id загрузки — чтобы событие связано с записью истории.
    pub download_id: String,
    /// HTTP-код последней попытки; 0 — соединение не дошло.
    pub http_code: u16,
    /// Сколько попыток потребовалось.
    pub attempts: u32,
    pub ok: bool,
    /// Unix-время доставки (или последней неудачной попытки).
    pub at: u64,
}

/// Предел журнала доставок: интересует «доходит ли сейчас», а не история за
/// месяц. Журнал живёт с процессом и не персистится.
pub const WEBHOOK_JOURNAL_LIMIT: usize = 50;

/// Журнал доставок и счётчики webhook'ов.
///
/// ⛔ Живёт отдельно от `State::inner`: поток доставки не должен брать мьютекс
/// всего состояния (там история загрузок) ради одной строки журнала. `Arc`
/// дешевле передать в поток, чем всё состояние демона.
#[derive(Debug, Default)]
pub struct WebhookJournal {
    entries: Mutex<Vec<WebhookDelivery>>,
    deliveries: std::sync::atomic::AtomicU64,
    failures: std::sync::atomic::AtomicU64,
}

impl WebhookJournal {
    /// Учесть итог доставки: счётчики за процесс плюс запись в журнал.
    pub fn record(&self, delivery: WebhookDelivery) {
        self.deliveries
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if !delivery.ok {
            self.failures
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        let mut entries = self.entries.lock().unwrap_or_else(|p| p.into_inner());
        entries.push(delivery);
        if entries.len() > WEBHOOK_JOURNAL_LIMIT {
            let drop = entries.len() - WEBHOOK_JOURNAL_LIMIT;
            entries.drain(..drop);
        }
    }

    /// Последние доставки: сначала самые свежие.
    pub fn entries(&self) -> Vec<WebhookDelivery> {
        let entries = self.entries.lock().unwrap_or_else(|p| p.into_inner());
        entries.iter().rev().cloned().collect()
    }

    /// Засеять счётчики из `state.json` при старте: без этого «всего доставок»
    /// показывал только текущий процесс, и после рестарта счётчик падал в ноль.
    pub fn seed(&self, deliveries: u64, failures: u64) {
        self.deliveries
            .store(deliveries, std::sync::atomic::Ordering::Relaxed);
        self.failures
            .store(failures, std::sync::atomic::Ordering::Relaxed);
    }

    /// (доставок всего, из них неуспешных).
    pub fn counters(&self) -> (u64, u64) {
        (
            self.deliveries.load(std::sync::atomic::Ordering::Relaxed),
            self.failures.load(std::sync::atomic::Ordering::Relaxed),
        )
    }
}

/// Общее состояние демона. Один мьютекс на всё — состояние маленькое,
/// а такой доступ не даёт памяти расти незаметно.
pub struct State {
    inner: Mutex<Inner>,
    /// Предел одновременных передач; задаётся при старте из конфига.
    pub max_active: std::sync::atomic::AtomicUsize,
    /// Разрывы соединения с сервером за жизнь процесса: «не было» и «было,
    /// но восстановилось» различимы без grep'а журнала. История за весь срок
    /// остаётся в журнале — счётчик сознательно не персистится.
    pub session_drops: std::sync::atomic::AtomicU64,
    /// Журнал доставок webhook'ов и счётчики: отдельный Arc, чтобы поток
    /// доставки не брал мьютекс всего состояния.
    pub webhooks: std::sync::Arc<WebhookJournal>,
    /// Журнал событий процесса (`GET /api/v0/events`). Лежит в `State`, а не в
    /// глобальной статике: тесты гоняют несколько движков в одном процессе, и
    /// общий журнал делал бы проверки «сколько событий» зависимыми от порядка
    /// тестов — ровно тот флейк, который мы уже лечили в `session_recovery`.
    pub events: std::sync::Arc<crate::events::EventLog>,
    /// Флаги отмены активных ЖИВЫХ поисков (SSE). Реконнекту нужен `write`-замок
    /// клиента, а живой поиск держит `read` всё время стрима (минуты) — без
    /// снятия поисков восстановление сессии ждёт конца поиска, а вместе с ним
    /// стоят все загрузки. Слабые ссылки: метка исчезает вместе с поиском.
    live_cancels: Mutex<Vec<std::sync::Weak<std::sync::atomic::AtomicBool>>>,
    /// Очередь недоставленных webhook-событий. Лежит рядом с журналом доставок,
    /// но, в отличие от него, переживает рестарт: событие сначала пишется на
    /// диск, потом отправляется.
    pub outbox: std::sync::Arc<crate::webhook_outbox::WebhookOutbox>,
}

// Only the retained records are indexed. Missing ancestors contribute IDs, not
// an all-history cache. Both retry_of and persisted roots connect legacy branches.
//
// ⛔ Раньше это был цикл до неподвижной точки по ВСЕМ `inner.downloads`, и
// `put_download` (он зовёт `normalize_retry_family` на каждую запись) стоил
// O(n) — построение истории из n записей давало O(n²): 4000 записей ≈ 20.8 с.
// Теперь рёбра семейства (`id → retry_of` и `id → retry_family.root_id`) лежат
// в обратном индексе `RetryIndex`, и вставка касается только своего семейства.
fn retry_family_members(inner: &Inner, id: &str) -> Vec<String> {
    let mut members: Vec<_> = retry_family_component(inner, id).into_iter().collect();
    members.sort_by(|a, b| {
        let a = &inner.downloads[a];
        let b = &inner.downloads[b];
        (a.created_at, &a.id).cmp(&(b.created_at, &b.id))
    });
    members
}

/// Записи семейства, связного с `id` по рёбрам `retry_of` / `retry_family.root_id`.
///
/// Обход идёт по обратному индексу, а не по всей истории: узлы, которых уже нет
/// в `downloads` (подрезанные предки, ещё не загруженные корни), остаются в
/// индексе как ключи и работают переходами — ровно как «missing ancestors
/// contribute IDs» в прежнем полном проходе.
fn retry_family_component(inner: &Inner, id: &str) -> std::collections::HashSet<String> {
    let mut linked = std::collections::HashSet::new();
    let mut expanded = std::collections::HashSet::new();
    let mut stack = vec![id.to_owned()];
    while let Some(node) = stack.pop() {
        if !expanded.insert(node.clone()) {
            continue;
        }
        if let Some(record) = inner.downloads.get(&node) {
            linked.insert(node.clone());
            if let Some(parent) = &record.retry_of {
                stack.push(parent.clone());
            }
            if let Some(family) = &record.retry_family {
                stack.push(family.root_id.clone());
            }
        }
        if let Some(links) = inner.retry_index.links.get(&node) {
            stack.extend(links.children.iter().cloned());
            stack.extend(links.members.iter().cloned());
        }
    }
    linked
}

fn index_link(links: &mut HashMap<String, NodeLinks>, node: &str, id: &str, as_child: bool) {
    let entry = links.entry(node.to_owned()).or_default();
    let set = if as_child {
        &mut entry.children
    } else {
        &mut entry.members
    };
    set.insert(id.to_owned());
}

fn index_unlink(links: &mut HashMap<String, NodeLinks>, node: &str, id: &str, as_child: bool) {
    let empty = match links.get_mut(node) {
        Some(entry) => {
            let set = if as_child {
                &mut entry.children
            } else {
                &mut entry.members
            };
            set.remove(id);
            entry.children.is_empty() && entry.members.is_empty()
        }
        None => false,
    };
    if empty {
        links.remove(node);
    }
}

/// Связи узла обратного индекса: кто считает его родителем и кто считает его
/// корнем. Оба ответа нужны при обходе, поэтому живут в одной записи — иначе на
/// каждую вставку приходилось бы два поиска по пустым таблицам.
#[derive(Debug, Default)]
pub struct NodeLinks {
    /// Записи, чей `retry_of` указывает на этот узел.
    children: std::collections::HashSet<String>,
    /// Записи, чей `retry_family.root_id` равен этому узлу.
    members: std::collections::HashSet<String>,
}

/// Обратный индекс рёбер семейств ретраев.
///
/// Прямые рёбра (`retry_of`, `retry_family.root_id`) живут в самих записях;
/// здесь — обратные, без которых нельзя найти семейство, зная только id:
/// детей по родителю и участников по корню. Узлы-ключи могут отсутствовать в
/// истории (подрезанный предок) — это нормальный случай, а не мусор.
#[derive(Debug, Default)]
pub struct RetryIndex {
    /// id узла → обратные рёбра.
    ///
    /// Одиночное семейство, чей корень — сама запись, здесь НЕ хранится: такой
    /// узел находит себя через `downloads`, а запись на каждую загрузку в
    /// истории стоила бы лишнюю хеш-таблицу (история — это тысячи записей).
    links: HashMap<String, NodeLinks>,
}

impl Inner {
    fn index_download(&mut self, record: &DownloadRecord) {
        if let Some(parent) = record.retry_of.as_deref() {
            index_link(&mut self.retry_index.links, parent, &record.id, true);
        }
        if let Some(root) = record.retry_family.as_ref().map(|f| f.root_id.as_str()) {
            index_link(&mut self.retry_index.links, root, &record.id, false);
        }
    }

    fn unindex_download(&mut self, record: &DownloadRecord) {
        if let Some(parent) = record.retry_of.as_deref() {
            index_unlink(&mut self.retry_index.links, parent, &record.id, true);
        }
        if let Some(root) = record.retry_family.as_ref().map(|f| f.root_id.as_str()) {
            index_unlink(&mut self.retry_index.links, root, &record.id, false);
        }
    }

    /// Вставить запись, поддерживая индекс в согласии с её рёбрами.
    fn insert_download(&mut self, record: DownloadRecord) {
        let id = record.id.clone();
        if let Some(old) = self.remove_download(&id) {
            drop(old);
        }
        self.index_download(&record);
        self.downloads.insert(id, record);
    }

    /// Снять запись из истории и из индекса.
    fn remove_download(&mut self, id: &str) -> Option<DownloadRecord> {
        let record = self.downloads.remove(id)?;
        self.unindex_download(&record);
        Some(record)
    }

    /// Единственная точка записи `retry_family`: запись и индекс меняются вместе.
    ///
    /// `members` — семейство, посчитанное `normalize_retry_family`; по нему
    /// решается, нужна ли запись в индексе (см. `RetryIndex::links`).
    fn set_retry_family(&mut self, id: &str, family: &RetryFamily, members: &[String]) {
        let standalone = members.len() == 1 && family.root_id == id;
        let Some(record) = self.downloads.get_mut(id) else {
            return;
        };
        let old_root = match &record.retry_family {
            Some(old) if old.root_id != family.root_id => Some(old.root_id.clone()),
            _ => None,
        };
        record.retry_family = Some(family.clone());
        if let Some(old_root) = old_root {
            index_unlink(&mut self.retry_index.links, &old_root, id, false);
        }
        if !standalone {
            index_link(&mut self.retry_index.links, &family.root_id, id, false);
        }
    }
}

fn remember_retry_peer(family: &mut RetryFamily, peer: &str) {
    if family.attempted_peers.iter().any(|p| p == peer) {
        return;
    }
    if family.attempted_peers.len() < MAX_RETRY_FAMILY_PEERS {
        family.attempted_peers.push(peer.to_owned());
    }
    if family.attempted_peers.len() >= MAX_RETRY_FAMILY_PEERS {
        family.saturated = true;
    }
}

/// Merge/reconstruct before retry, persistence, or trimming. Replication keeps
/// siblings usable after arbitrary ancestors disappear. An incomplete legacy
/// chain cannot reveal peers that were already deleted before this migration.
fn normalize_retry_family(inner: &mut Inner, id: &str) -> Option<(RetryFamily, Vec<String>)> {
    // Один поиск на запись: и «есть ли запись», и «есть ли у неё рёбра».
    let record = inner.downloads.get(id)?;
    let (user, succeeded, isolated) = (
        record.user.clone(),
        record.status == "succeeded",
        record.retry_of.is_none()
            && record.retry_family.is_none()
            && !inner.retry_index.links.contains_key(id),
    );
    if isolated {
        // Запись без рёбер и без детей: полный разбор дал бы ровно это
        // (`roots = {id}`, один пир, успех только если статус `succeeded`).
        // Одиночное семейство с собственным корнем в индекс не пишется —
        // узел находит себя через `downloads` (см. `RetryIndex::links`).
        let family = RetryFamily {
            root_id: id.to_owned(),
            attempted_peers: vec![user],
            saturated: false,
            succeeded_id: succeeded.then(|| id.to_owned()),
        };
        if let Some(record) = inner.downloads.get_mut(id) {
            record.retry_family = Some(family.clone());
        }
        return Some((family, vec![id.to_owned()]));
    }
    let members = retry_family_members(inner, id);
    let mut roots = std::collections::BTreeSet::new();
    let mut family = RetryFamily {
        root_id: String::new(),
        attempted_peers: Vec::new(),
        saturated: false,
        succeeded_id: None,
    };
    // Merge the fullest persisted histories first. In particular, loading a
    // previously missing older ancestor must not evict any remembered peer
    // from an already full survivor's history just because it sorts earlier.
    let mut persisted: Vec<_> = members
        .iter()
        .filter_map(|key| inner.downloads[key].retry_family.as_ref())
        .collect();
    persisted.sort_by_key(|old| std::cmp::Reverse(old.attempted_peers.len()));
    for old in persisted {
        family.saturated |= old.saturated;
        if family.succeeded_id.is_none() {
            family.succeeded_id = old.succeeded_id.clone();
        }
        for peer in &old.attempted_peers {
            remember_retry_peer(&mut family, peer);
        }
    }
    for key in &members {
        let record = &inner.downloads[key];
        if let Some(old) = &record.retry_family {
            roots.insert(old.root_id.clone());
        } else {
            roots.insert(record.retry_of.clone().unwrap_or_else(|| record.id.clone()));
        }
        if record.retry_of.is_none() {
            roots.insert(record.id.clone());
        }
        remember_retry_peer(&mut family, &record.user);
        if record.status == "succeeded" {
            family.succeeded_id = Some(record.id.clone());
        }
    }
    // Resolve formerly standalone roots through newly attached ancestry.
    // Dropping such a candidate would leave no root while its parent is still
    // missing and permanently (but incorrectly) mark the family saturated.
    // Stop at missing IDs: a persisted older root survives trimmed ancestors.
    let candidates = std::mem::take(&mut roots);
    for mut root in candidates {
        let mut seen = std::collections::HashSet::new();
        loop {
            if !seen.insert(root.clone()) {
                family.saturated = true; // actual ancestry cycle: fail closed
                break;
            }
            match inner
                .downloads
                .get(&root)
                .and_then(|record| record.retry_of.as_ref())
            {
                Some(parent) => root = parent.clone(),
                None => {
                    roots.insert(root);
                    break;
                }
            }
        }
    }
    if roots.len() != 1 {
        family.saturated = true;
    } // corrupt/cyclic ancestry: fail closed
    family.root_id = roots
        .into_iter()
        .next()
        .unwrap_or_else(|| members[0].clone());
    for key in &members {
        inner.set_retry_family(key, &family, &members);
    }
    Some((family, members))
}

fn normalize_retry_families(inner: &mut Inner) {
    let mut todo: std::collections::HashSet<_> = inner.downloads.keys().cloned().collect();
    while let Some(id) = todo.iter().next().cloned() {
        if let Some((_, members)) = normalize_retry_family(inner, &id) {
            for member in members {
                todo.remove(&member);
            }
        } else {
            todo.remove(&id);
        }
    }
}

/// Все ли записи уже разобраны по семействам.
///
/// ⛔ Полная нормализация на каждом сохранении и каждом срезе истории стоила
/// O(n) дорогих операций (клон строки пира, `Vec`, `BTreeSet` на запись) — на
/// 8000 записях это сотни миллисекунд в самом горячем пути `save_state`.
/// Запись без `retry_family` — единственный признак «ещё не разобрана»: все
/// точки записи (`put_download`, `begin_or_reuse`, `begin_retry_or_reuse`,
/// `set_retry_parent`) проставляют семейство, а записи, поднятые с диска,
/// получают его при первом же проходе. Проверка — проход без аллокаций, он
/// дешевле одной нормализации на порядки.
fn families_complete(inner: &Inner) -> bool {
    inner
        .downloads
        .values()
        .all(|record| record.retry_family.is_some())
}

/// Есть ли в истории хоть одно семейство ретраев (цепочка или общий корень).
///
/// ⛔ `trim_history` обязан нормализовать семейства ДО удаления: иначе пиры
/// удаляемых записей не перейдут выжившим, а `succeeded_id` на уже срезанную
/// запись перестанет блокировать новый ретрай (регресс ловится тестом
/// `trimmed_success_still_blocks_retry_without_returning_a_missing_existing_id`).
/// Но платить за это на каждом срезе незачем: у обычной истории (независимые
/// загрузки) семейств нет вовсе, и проход ничего не меняет. Проверка дешёвая —
/// ни одной аллокации.
fn has_retry_families(inner: &Inner) -> bool {
    inner.downloads.values().any(|record| {
        record.retry_of.is_some()
            || record.retry_family.as_ref().is_some_and(|family| {
                family.root_id != record.id || family.attempted_peers.len() > 1
            })
    })
}

/// Разобрать семейства, только если есть неразобранные записи.
///
/// Запись без `retry_family` — единственный признак «ещё не разобрана»: все
/// точки записи (`put_download`, `begin_or_reuse`, `begin_retry_or_reuse`,
/// `set_retry_parent`) проставляют семейство, а записи, поднятые с диска,
/// получают его при первом же проходе. Проверка — проход без аллокаций, он
/// дешевле одной нормализации на порядки, а сама нормализация на 8000 записях
/// стоит сотни миллисекунд в самом горячем пути `save_state`.
fn normalize_retry_families_if_needed(inner: &mut Inner) {
    if !families_complete(inner) {
        normalize_retry_families(inner);
    }
}

/// Нормализовать перед срезом истории: семейства есть, или записи не разобраны.
fn normalize_retry_families_before_trim(inner: &mut Inner) {
    if !families_complete(inner) || has_retry_families(inner) {
        normalize_retry_families(inner);
    }
}

fn existing_retry_member(
    inner: &Inner,
    family: &RetryFamily,
    members: &[String],
) -> Result<Option<String>, RetryError> {
    if let Some(done) = &family.succeeded_id {
        return if inner.downloads.contains_key(done) {
            Ok(Some(done.clone()))
        } else {
            Err(RetryError::FamilySucceeded(done.clone()))
        };
    }
    Ok(members
        .iter()
        .find(|key| {
            let record = &inner.downloads[*key];
            matches!(record.status.as_str(), "queued" | "running" | "paused")
                || inner.finalizing.contains(*key)
        })
        .cloned())
}

impl State {
    /// Записать/обновить запись истории.
    ///
    /// ⛔ Раньше здесь на каждую запись шёл полный проход по истории
    /// (`normalize_retry_family` → `retry_family_members`): вставка N записей
    /// стоила O(N²) — 4000 записей ≈ 20 с. Теперь семейство пересчитывается по
    /// обратному индексу рёбер (`RetryIndex`), то есть по своему семейству.
    pub fn put_download(&self, mut record: DownloadRecord) {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        // A stale snapshot must not erase already remembered ancestry/peers.
        // Старая запись снимается сразу: её место займёт эта же, а лишний
        // поиск по `downloads` на каждую запись — заметная доля бюджета.
        if let Some(old) = inner.remove_download(&record.id) {
            if old.retry_of.is_some() {
                record.retry_of = old.retry_of.clone();
            }
            if let Some(previous) = &old.retry_family {
                let mut merged = previous.clone();
                if let Some(incoming) = &record.retry_family {
                    merged.saturated |= incoming.saturated;
                    for peer in &incoming.attempted_peers {
                        remember_retry_peer(&mut merged, peer);
                    }
                    if merged.succeeded_id.is_none() {
                        merged.succeeded_id = incoming.succeeded_id.clone();
                    }
                }
                record.retry_family = Some(merged);
            }
        }
        let id = record.id.clone();
        inner.insert_download(record);
        normalize_retry_family(&mut inner, &id);
    }

    /// Обновить запись и вернуть значение, вычисленное в той же блокировке.
    /// Без возврата вызывающему пришлось бы перечитывать запись отдельным
    /// вызовом и рисковать гонкой с watcher'ом.
    pub fn update_download_with<R, F: FnOnce(&mut DownloadRecord) -> R>(
        &self,
        id: &str,
        f: F,
    ) -> Option<R> {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.downloads.get_mut(id).map(f)
    }

    pub fn update_download<F: FnOnce(&mut DownloadRecord)>(&self, id: &str, f: F) {
        let _ = self.update_download_with(id, f);
    }

    pub fn download(&self, id: &str) -> Option<DownloadRecord> {
        let inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.downloads.get(id).cloned()
    }

    /// Право на ОДНО терминальное уведомление по записи: `true` — этот вызов
    /// первый, ему и отправлять webhook/событие; `false` — уже отправлено.
    ///
    /// ⛔ Терминальный исход ставят два пути (`cancel_stuck` и watcher), поэтому
    /// «просто отправить» давало бы подписчику два одинаковых события.
    pub fn claim_terminal_notice(&self, id: &str) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.noticed.insert(id.to_owned())
    }

    /// Идёт ли финализация записи (проверка файла и перенос в стейджинг).
    pub fn is_finalizing(&self, id: &str) -> bool {
        let inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.finalizing.contains(id)
    }

    /// Запомнить флаг отмены живого поиска, чтобы реконнект мог его снять.
    pub fn register_live_search(&self, cancel: &std::sync::Arc<std::sync::atomic::AtomicBool>) {
        let mut flags = self.live_cancels.lock().unwrap_or_else(|p| p.into_inner());
        // Мёртвые метки (поиск уже закончился) выбрасываем при каждой записи:
        // иначе список рос бы вместе с числом поисков за сутки.
        flags.retain(|weak| weak.strong_count() > 0);
        flags.push(std::sync::Arc::downgrade(cancel));
    }

    /// Снять все живые поиски (перед реконнектом). Возвращает, сколько сняли.
    pub fn cancel_live_searches(&self) -> usize {
        let mut flags = self.live_cancels.lock().unwrap_or_else(|p| p.into_inner());
        let mut cancelled = 0;
        for weak in flags.iter() {
            if let Some(flag) = weak.upgrade() {
                flag.store(true, std::sync::atomic::Ordering::Release);
                cancelled += 1;
            }
        }
        flags.retain(|weak| weak.strong_count() > 0);
        cancelled
    }

    /// Обрезать историю: держим не больше `keep` записей, выкидывая самые старые
    /// ЗАВЕРШЁННЫЕ. Незавершённые (queued/running) не трогаем никогда.
    pub fn trim_history(&self, keep: usize) {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if inner.downloads.len() <= keep {
            return;
        }
        normalize_retry_families_before_trim(&mut inner);
        let mut finished: Vec<(String, u64)> = inner
            .downloads
            .iter()
            .filter(|(id, record)| {
                // ⛔ `cancelled` — тоже терминальный. Без него отменённые
                // записи не подрезались никогда и история росла без предела.
                // Запись в финализации НЕ трогаем: файл ещё проверяется и
                // переносится, удаление оставило бы его на диске без записи.
                !inner.finalizing.contains(*id)
                    && matches!(record.status.as_str(), "succeeded" | "failed" | "cancelled")
            })
            .map(|(id, record)| (id.clone(), record.created_at))
            .collect();
        finished.sort_by(|(a_id, a_created_at), (b_id, b_created_at)| {
            (a_created_at, a_id).cmp(&(b_created_at, b_id))
        });
        let excess = inner.downloads.len().saturating_sub(keep);
        for (id, _) in finished.into_iter().take(excess) {
            inner.remove_download(&id);
            inner.progress.remove(&id);
            inner.remote_queued.remove(&id);
            // Терминальный статус и `finalizing` меняются разными захватами
            // замка: запись могла попасть под подрезку до снятия метки.
            inner.finalizing.remove(&id);
        }
        // Метки «уведомление отправлено» живут ровно столько же, сколько записи:
        // иначе набор растёт всю жизнь процесса.
        if !inner.noticed.is_empty() {
            let live: std::collections::HashSet<String> = inner.downloads.keys().cloned().collect();
            inner.noticed.retain(|id| live.contains(id));
        }
    }

    /// Забыть запись навсегда (явное удаление пользователем): убираем её из
    /// истории, прогресса, remote-queue и очереди ожидания. Возвращает снятую
    /// запись — API по ней решает, что делать с файлами.
    pub fn forget_download(&self, id: &str) -> Option<DownloadRecord> {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        // ⛔ Перед удалением фиксируем АКТУАЛЬНОЕ состояние семейства: статус
        // меняется через `update_download_with`, который семью не нормализует, и
        // без этого успех «B» терялся бы — повтор от «A» качал бы трек заново.
        let family_members = normalize_retry_family(&mut inner, id)
            .map(|(_, members)| members)
            .unwrap_or_default();
        let removed_was_success = inner
            .downloads
            .get(id)
            .is_some_and(|record| record.status == "succeeded");
        // ⛔ Служебные множества чистим ДО раннего выхода по отсутствующей записи:
        // иначе id, чья запись уже удалена подрезкой истории, остаётся в них
        // навсегда — и через API его тоже не снять.
        inner.progress.remove(id);
        inner.remote_queued.remove(id);
        inner.finalizing.remove(id);
        // ⛔ `noticed` не чистился вообще: каждая терминальная запись оставляла
        // метку, `trim_history` подрезал набор только при переполнении истории,
        // и при стабильной истории набор рос всю жизнь процесса.
        inner.noticed.remove(id);
        inner.pending.retain(|(pending_id, ..)| pending_id != id);
        let removed = inner.remove_download(id);
        if removed_was_success {
            // Удаляют ИМЕННО успешную запись (и, как правило, файл): трек снова
            // не «получен». Снимаем указатель с выживших и пересчитываем семьи —
            // иначе метка ссылалась бы на несуществующую запись и блокировала
            // повторную загрузку навсегда (FamilySucceeded).
            for member in family_members.iter().filter(|member| *member != id) {
                {
                    if let Some(record) = inner.downloads.get_mut(member) {
                        if let Some(family) = record.retry_family.as_mut() {
                            if family.succeeded_id.as_deref() == Some(id) {
                                family.succeeded_id = None;
                            }
                        }
                    }
                }
                normalize_retry_family(&mut inner, member);
            }
        }
        removed
    }

    pub fn downloads(&self) -> Vec<DownloadRecord> {
        let inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let mut all: Vec<_> = inner.downloads.values().cloned().collect();
        all.sort_by(|a, b| a.id.cmp(&b.id));
        all
    }

    /// Сколько передач реально идёт. Ожидающие в очереди слот НЕ занимают —
    /// иначе лимит «съедается» очередью и разгрузка не начинается никогда.
    pub fn active_count(&self) -> usize {
        let inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner
            .downloads
            .values()
            .filter(|r| r.status == "running")
            .count()
    }

    pub fn set_search(&self, hits: Vec<SearchHit>) {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.last_search_count = hits.len();
    }

    /// Сколько файлов нашёл последний поиск. Самих результатов держать в памяти
    /// незачем: поиск отдаёт тысячи записей, и это раздувало процесс до сотен МБ.
    pub fn search(&self) -> usize {
        let inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.last_search_count
    }

    pub fn set_error(&self, error: Option<String>) {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.last_error = error;
    }

    /// Зафиксировать потерю сессии. Живёт отдельно от `last_error`, чтобы
    /// восстановление не стирало чужую ошибку (хранилища, поиска).
    pub fn set_session_error(&self, error: impl Into<String>) {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.session_error = Some(error.into());
    }

    /// Снять ТОЛЬКО ошибку сессии; `last_error` от других причин не трогается.
    pub fn clear_session_error(&self) {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.session_error = None;
    }

    /// Ошибка сессии прямо сейчас (`None` — сессия в норме).
    pub fn session_error(&self) -> Option<String> {
        let inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.session_error.clone()
    }

    pub fn last_error(&self) -> Option<String> {
        let inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        // Пока сессия потеряна, её причина важнее прочих: она объясняет, почему
        // сеть молчит. После восстановления поле возвращается к чужим ошибкам.
        inner
            .session_error
            .clone()
            .or_else(|| inner.last_error.clone())
    }

    /// Зафиксировать разрыв соединения с сервером; возвращает новое значение.
    pub fn record_session_drop(&self) -> u64 {
        self.session_drops
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            + 1
    }

    pub fn session_drops(&self) -> u64 {
        self.session_drops
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Учитывает вызов MCP-инструмента. Имя уже провалидировано API.
    pub fn record_mcp_call(&self, tool: &str, ok: bool) {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        // ⛔ Алфавит имени ограничен, но число РАЗНЫХ имён — нет: 62^64 ключей
        // раздували `state.json` и память. Потолок как у реестра батчей:
        // новый инструмент при заполненной карте не учитывается.
        const MAX_MCP_TOOLS: usize = 256;
        if !inner.mcp_calls.contains_key(tool) && inner.mcp_calls.len() >= MAX_MCP_TOOLS {
            return;
        }
        let entry = inner.mcp_calls.entry(tool.to_owned()).or_default();
        entry.calls = entry.calls.saturating_add(1);
        if !ok {
            entry.errors = entry.errors.saturating_add(1);
        }
        entry.last_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
    }

    /// Счётчики по инструментам: сначала самые вызываемые, затем по имени.
    pub fn mcp_calls(&self) -> Vec<(String, u64, u64, u64)> {
        let inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let mut rows: Vec<(String, u64, u64, u64)> = inner
            .mcp_calls
            .iter()
            .map(|(tool, stat)| (tool.clone(), stat.calls, stat.errors, stat.last_at))
            .collect();
        rows.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        rows
    }
}

#[derive(Debug, Deserialize)]
pub struct DownloadRequest {
    /// Пир. Если не задан — сервис сам найдёт лучшего по свободному слоту.
    #[serde(default)]
    pub user: Option<String>,
    #[serde(rename = "remotePath", alias = "remote_path", alias = "path")]
    pub remote_path: String,
    #[serde(default)]
    pub size: u64,
    /// Предпочитать lossless (FLAC/APE/WV/AIFF) при автоподборе.
    #[serde(default)]
    pub want_lossless: bool,
    /// Метаданные выбранного кандидата (из поиска/каталога), если клиент их
    /// знает: сохраняются в записи и видны в `/api/downloads`.
    #[serde(default)]
    pub attribs: Option<AudioAttribs>,
}

#[derive(Debug, Deserialize)]
pub struct CancelRequest {
    pub id: String,
}

#[derive(Debug, Deserialize)]
pub struct SearchRequest {
    #[serde(rename = "query", alias = "searchText", alias = "search_text")]
    pub query: String,
    /// Сколько результатов вернуть. По умолчанию 50.
    ///
    /// ⛔ Полный выхлоп поиска — мегабайты JSON (8 000 файлов). Агенту
    /// столько не влезет в контекст, а человеку не нужно. Сортировка и
    /// обрезка на сервере, чтобы клиент не ждал лишнего.
    #[serde(default)]
    pub limit: Option<usize>,
    /// Отсечь дубли одного трека от разных пиров/альбомов.
    #[serde(default)]
    pub dedupe: bool,
    /// Только lossless (FLAC/APE/WV/AIFF).
    #[serde(default)]
    pub lossless_only: bool,
    /// Только пиры со свободным слотом (иначе ждать в очереди).
    #[serde(default)]
    pub free_slot_only: bool,
}

/// «Найди и скачай» одной командой — основной путь для агентов.
#[derive(Debug, Deserialize)]
pub struct FetchRequest {
    #[serde(rename = "query", alias = "searchText", alias = "search_text")]
    pub query: String,
    /// Предпочитать lossless (по умолчанию да: агенты обычно хотят качество).
    #[serde(default = "default_true")]
    pub lossless: bool,
    /// Сколько секунд ждать завершения, прежде чем вернуть id для опроса.
    #[serde(default = "default_fetch_wait")]
    pub wait_seconds: u64,
}

fn default_true() -> bool {
    true
}
/// Сколько секунд ждать завершения ПЕРЕДАЧИ (подбор в это время не входит).
///
/// ⛔ Прежние 60 не помогали: поиск съедал 15–45 с из бюджета, передача всё
/// равно не успевала, и ручка висела почти минуту ради того же ответа «жди».
/// 30 с ловят короткие треки и оставляют длинным честный опрос.
fn default_fetch_wait() -> u64 {
    30
}

/// Представление загрузки в формате slskd: клиенты ждут `Id/Username/Filename/State`
/// с заглавной буквы. Наш родной набор вложен через `flatten`, чтобы старые
/// потребители API не сломались.
#[derive(Debug, Serialize)]
pub struct SlskdDownload<'a> {
    #[serde(rename = "Id")]
    pub id: &'a str,
    #[serde(rename = "Username")]
    pub username: &'a str,
    #[serde(rename = "Filename")]
    pub filename: &'a str,
    #[serde(rename = "State")]
    pub state: &'a str,
    #[serde(rename = "BytesTransferred")]
    pub bytes_transferred: u64,
    #[serde(rename = "Size")]
    pub size: u64,
    #[serde(rename = "PercentComplete")]
    pub percent: f64,
    #[serde(rename = "ErrorMessage")]
    pub error_message: Option<&'a str>,
    #[serde(flatten)]
    pub native: &'a DownloadRecord,
    pub phase: &'static str,
    pub started: bool,
    pub slot_reserved: bool,
}

impl<'a> SlskdDownload<'a> {
    pub fn of(record: &'a DownloadRecord) -> Self {
        // Пир держит файл в своей очереди — это `queue_position`, который
        // ставится только для активной передачи.
        let state = slskd_state_name(&record.status, record.queue_position.is_some());
        let percent = if record.size > 0 {
            // ⛔ Пир может сообщить объём больше заявленного размера: без
            // потолка клиент получал PercentComplete > 100 и ломал прогресс-бар.
            ((record.bytes_downloaded as f64 / record.size as f64) * 100.0).clamp(0.0, 100.0)
        } else {
            0.0
        };
        Self {
            id: &record.id,
            username: &record.user,
            filename: &record.remote_path,
            state,
            bytes_transferred: record.bytes_downloaded,
            size: record.size,
            percent,
            error_message: record.error.as_deref(),
            native: record,
            phase: record.phase(),
            started: record.started(),
            slot_reserved: record.slot_reserved(),
        }
    }
}

// ── slskd-совместимое представление (`/api/v0`) ────────────────────────────
//
// ⛔ Это НЕ наш `SlskdDownload` (тот — старая проекция /api/downloads с
// flatten-полями). slskd 0.26 отдаёт camelCase-документы другой формы, и
// Soulbeet десериализует их строго (см. `lib/shared/src/slskd.rs` в его репе):
// обязательны `id/username/direction/filename/size/state/requestedAt/
// bytesTransferred/percentComplete`, состояния — флаги через запятую,
// `removed` — bool. Смешивать две проекции нельзя.

/// Состояние передачи в терминах slskd (`TransferStates` как строка флагов).
///
/// Флаги `Locally`/`Remotely` отвечают на вопрос «ГДЕ ждёт файл», и раньше они
/// были перепутаны: внутренний `queued` — это ожидание НАШЕГО слота (его ставит
/// `push_pending` и занятая ветка `claim_slot`), а очередь у пира живёт на
/// `running` вместе с `queue_position` (`note_remote_queue_position`). Клиент
/// (Soulbeet) по паре Queued+Remotely решает, что ждём источник, — и получал
/// ровно наоборот: «чужую» очередь там, где её нет, и «идёт» там, где пир держит
/// файл в своей очереди и байты не текут.
pub fn slskd_state_name(status: &str, remotely_queued: bool) -> &'static str {
    match status {
        "queued" => "Queued, Locally",
        "running" if remotely_queued => "Queued, Remotely",
        "running" => "InProgress",
        "paused" => "Paused",
        "succeeded" => "Completed, Succeeded",
        "failed" => "Completed, Errored",
        // ⛔ `cancelled` не был замаплен: slskd-клиенты получали сырое
        // `cancelled` вместо привычного `Completed, ...`.
        "cancelled" => "Completed, Cancelled",
        _ => "None",
    }
}

/// Один файл в ответе пира (`GET /api/v0/searches/{id}/responses`).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SlskdSearchFile {
    pub filename: String,
    pub size: u64,
    /// slskd отдаёт null, если пир атрибут не объявил.
    pub bit_rate: Option<u32>,
    pub length: Option<u32>,
    pub sample_rate: Option<u32>,
    pub bit_depth: Option<u32>,
    /// Пишется клиентом, часто пусто; у нас — из расширения имени.
    pub extension: String,
    pub is_variable_bit_rate: bool,
}

/// Ответ одного пира на поиск: файлы + его слот/скорость/очередь.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SlskdSearchResponse {
    pub username: String,
    pub files: Vec<SlskdSearchFile>,
    pub has_free_upload_slot: bool,
    pub upload_speed: i32,
    pub queue_length: i64,
    pub locked_file_count: u32,
}

/// `GET /api/v0/searches/{id}`: статус поиска.
///
/// ⛔ Soulbeet читает ИМЕННО `isComplete`, `responseCount` и `state`; без
/// любого из них поиск для него сломан (это не «лишние поля», это контракт).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SlskdSearch {
    pub id: String,
    pub search_text: String,
    pub state: String,
    pub is_complete: bool,
    pub response_count: u32,
    pub file_count: u64,
    pub created_at: String,
    pub started_at: String,
    pub ended_at: Option<String>,
    /// ⛔ Ключ присутствует всегда: у slskd `WithoutResponses()` проецирует
    /// `Search` с инициализированным пустым списком (`new List<Response>()`),
    /// а клиентский TypedDict объявляет `responses` обязательным. Отсутствие
    /// ключа давало `KeyError` на обычном поллинге списка.
    pub responses: Vec<SlskdSearchResponse>,
}

/// Файл передачи в формате slskd.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SlskdTransferFile {
    pub id: String,
    pub batch_id: Option<String>,
    pub username: String,
    pub direction: &'static str,
    pub filename: String,
    pub size: i64,
    pub state: String,
    pub requested_at: String,
    pub enqueued_at: Option<String>,
    pub started_at: Option<String>,
    pub ended_at: Option<String>,
    pub bytes_transferred: i64,
    pub average_speed: f64,
    pub elapsed_time: Option<String>,
    pub percent_complete: f64,
    pub remaining_time: Option<String>,
    pub exception: Option<String>,
    /// slskd ставит 1 перед первой попыткой; мы не повторяем внутри
    /// передачи, поэтому всегда 1 (а в options отдаём retry.attempts = 1).
    pub attempts: u32,
    pub place_in_queue: Option<u32>,
    pub removed: bool,
}

/// Каталог в группе передач: slskd группирует `{username, directories:[…]}`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SlskdTransferDirectory {
    pub directory: String,
    pub files: Vec<SlskdTransferFile>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SlskdTransferGroup {
    pub username: String,
    pub directories: Vec<SlskdTransferDirectory>,
}

/// Тело `POST /api/v0/transfers/downloads/batches` (slskd 0.26+).
#[derive(Debug, Deserialize)]
pub struct SlskdBatchRequest {
    /// `id` генерирует КЛИЕНТ; повтор с тем же id обязан дать 409.
    #[serde(default)]
    pub id: Option<String>,
    pub username: String,
    #[serde(default)]
    pub files: Vec<SlskdBatchFile>,
    /// ⛔ `"options": null` slskd превращает в 500 — повторяем это поведение,
    /// чтобы клиент не ловил загадочных успехов там, где заказ не оформлен.
    ///
    /// Отсутствие поля и явный `null` — РАЗНЫЕ случаи, поэтому двойной `Option`:
    /// внешний `None` — поля нет (валидно, файл ложится в корень v0),
    /// `Some(None)` — пришло `null` (500), `Some(Some(…))` — объект опций.
    /// С одним `Option` оба случая схлопывались в `None`, и любой батч БЕЗ
    /// `options` получал 500 вместо заказа.
    #[serde(default, deserialize_with = "deserialize_optional_nullable")]
    pub options: Option<Option<SlskdBatchOptions>>,
}

/// Различить «поля нет» (`serde(default)` → `None`) и «поле `null`» (`Some(None)`).
fn deserialize_optional_nullable<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: serde::Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

#[derive(Debug, Deserialize)]
pub struct SlskdBatchFile {
    pub filename: String,
    #[serde(default)]
    pub size: u64,
}

#[derive(Debug, Deserialize, Default)]
pub struct SlskdBatchOptions {
    #[serde(default)]
    pub destination: Option<String>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            inner: Mutex::new(Inner::default()),
            max_active: std::sync::atomic::AtomicUsize::new(3),
            session_drops: std::sync::atomic::AtomicU64::new(0),
            webhooks: std::sync::Arc::new(WebhookJournal::default()),
            events: std::sync::Arc::new(crate::events::EventLog::default()),
            live_cancels: Mutex::new(Vec::new()),
            outbox: std::sync::Arc::new(crate::webhook_outbox::WebhookOutbox::load("")),
        }
    }
}

impl State {
    pub fn set_max_active(&self, value: usize) {
        self.max_active
            .store(value.max(1), std::sync::atomic::Ordering::Relaxed);
    }

    pub fn max_active(&self) -> usize {
        self.max_active.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Поставить загрузку в очередь ожидания.
    pub fn push_pending(&self, id: String, user: String, remote_path: String, size: u64) {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        // ⛔ Один id — один элемент очереди. Повторная постановка той же
        // загрузки (агент повторил запрос, или путь reuse + defer) давала два
        // элемента на одну запись: очередь потом выдавала её дважды, и в
        // библиотеку уходили две передачи одного файла. Найдено ревью ChatGPT.
        if inner.pending.iter().any(|entry| entry.0 == id) {
            return;
        }
        inner.pending.push((id, user, remote_path, size));
    }

    /// Запомнить, каким запросом загрузка была найдена.
    ///
    /// Нужен автоподбору: при повторе он запрещает того же пира, а без
    /// запроса не знает, чьи провалы относятся к делу (см. `query`).
    pub fn set_query(&self, id: &str, query: &str) {
        self.update_download_with(id, |record| {
            record.query = Some(query.to_owned());
        });
    }

    /// Legacy import helper only. New retries MUST use begin_retry_or_reuse,
    /// never attach a parent to an ID returned as Existing by begin_or_reuse.
    pub fn set_retry_parent(&self, id: &str, parent: &str) {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let Some(record) = inner.downloads.get_mut(id) else {
            return;
        };
        if record.retry_of.is_some() || id == parent {
            return;
        }
        record.retry_of = Some(parent.to_owned());
        index_link(&mut inner.retry_index.links, parent, id, true);
        normalize_retry_family(&mut inner, id);
    }

    /// All known peers, including persisted peers whose records were trimmed.
    pub fn retry_family_peers(&self, id: &str) -> Vec<String> {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let mut peers = normalize_retry_family(&mut inner, id)
            .map(|(family, _)| family.attempted_peers)
            .unwrap_or_default();
        peers.sort();
        peers
    }

    /// Reuse before searching: filtering attempted peers must not hide an
    /// already accepted or successful child of an old failed parent.
    pub fn retry_family_existing(&self, parent_id: &str) -> Result<Option<String>, RetryError> {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let parent = inner
            .downloads
            .get(parent_id)
            .ok_or(RetryError::ParentNotFound)?;
        if parent.status != "failed" || inner.finalizing.contains(parent_id) {
            return Err(RetryError::ParentNotFailed);
        }
        let (family, members) = normalize_retry_family(&mut inner, parent_id).unwrap();
        existing_retry_member(&inner, &family, &members)
    }

    /// Atomically recheck the failed parent and the entire retained family, then
    /// reserve a UNIQUE peer and link the queued record BEFORE any start/save.
    /// Only Created authorizes a start. Existing is read-only with respect to
    /// the reused record, even if it belongs to a completely different family.
    /// Caller must save state before claim_slot/start_download_claimed; pass the
    /// Created ID as pre-created, do not call begin_or_reuse on this attempt.
    pub fn begin_retry_or_reuse(
        &self,
        parent_id: &str,
        id: String,
        user: &str,
        remote_path: &str,
        size: u64,
        query: Option<&str>,
    ) -> Result<BeginOutcome, RetryError> {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let parent = inner
            .downloads
            .get(parent_id)
            .ok_or(RetryError::ParentNotFound)?;
        if parent.status != "failed" || inner.finalizing.contains(parent_id) {
            return Err(RetryError::ParentNotFailed);
        }
        let query = query.map(str::to_owned).or_else(|| parent.query.clone());
        let parent_attribs = parent.attribs;
        let parent_priority = parent.priority;
        let parent_destination = parent.destination.clone();
        let parent_batch = parent.batch_id.clone();
        let (mut family, members) = normalize_retry_family(&mut inner, parent_id).unwrap();
        if let Some(existing) = existing_retry_member(&inner, &family, &members)? {
            return Ok(BeginOutcome::Existing(existing));
        }
        if family.attempted_peers.iter().any(|peer| peer == user) {
            return Err(RetryError::PeerAlreadyTried(user.to_owned()));
        }
        if family.saturated || family.attempted_peers.len() >= MAX_RETRY_FAMILY_PEERS {
            return Err(RetryError::FamilySaturated);
        }
        // ⛔ Тот же ключ, что у `begin_or_reuse_in`: обрезанные значения и
        // destination. Иначе повтор находил «активный дубль» с другим каталогом
        // назначения (или не находил из-за хвостового пробела) и клиент получал
        // чужую запись либо вторую передачу того же файла.
        if let Some(existing) = inner
            .downloads
            .values()
            .filter(|record| {
                record.user.trim() == user.trim()
                    && record.remote_path.trim() == remote_path.trim()
                    && record.destination.as_deref() == parent_destination.as_deref()
                    && matches!(record.status.as_str(), "queued" | "running" | "paused")
            })
            .min_by_key(|record| (record.created_at, record.id.as_str()))
        {
            return Ok(BeginOutcome::Existing(existing.id.clone()));
        }
        if inner.downloads.contains_key(&id) {
            return Err(RetryError::IdExists);
        }
        remember_retry_peer(&mut family, user);
        for member in &members {
            inner.set_retry_family(member, &family, &members);
        }
        inner.insert_download(DownloadRecord {
            id: id.clone(),
            user: user.to_owned(),
            remote_path: remote_path.to_owned(),
            size,
            expected_size: size,
            transfer_size: Some(size),
            status: "queued".to_owned(),
            priority: parent_priority,
            bytes_downloaded: 0,
            local_path: None,
            error: None,
            query,
            retry_of: Some(parent_id.to_owned()),
            retry_family: Some(family),
            // ⛔ Повтор наследует стейджинг и батч родителя: иначе файл после
            // повтора оставался в download_dir/<id>, а клиент искал его в своём
            // каталоге и не видел в батче.
            destination: parent_destination.clone(),
            batch_id: parent_batch.clone(),
            created_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_secs())
                .unwrap_or(0),
            queue_position: None,
            attribs: parent_attribs,
            started_at: None,
            finished_at: None,
        });
        Ok(BeginOutcome::Created(id))
    }

    /// Взять следующую загрузку из очереди, если есть свободный слот.
    ///
    /// Слот считается ЗАНЯТЫМ, как только очередь его выдала: запись
    /// переводится в `running` в той же блокировке. Иначе два вызова подряд
    /// видят «свободно» и выдают по загрузке каждый — лимит 3 превращается
    /// в 4–5 одновременных передач.
    pub fn take_pending_for_slot(&self) -> Option<(String, String, String, u64)> {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if inner.pending.is_empty() {
            return None;
        }
        // ⚠️ Считать только `running`. `queued` брать нельзя: `start_download`
        // создаёт запись в `queued` ещё до постановки в очередь, и такая
        // «заготовка» навсегда съест слот. Двойную выдачу предотвращает метод
        // ниже: выданная запись сразу становится `running`.
        let busy = inner
            .downloads
            .values()
            .filter(|record| record.status == "running")
            .count();
        if busy >= self.max_active() {
            return None;
        }
        // ⛔ Элемент очереди может пережить свою запись: её могли отменить,
        // завершить или она не восстановилась после рестарта. Выдавать такой
        // элемент нельзя — передача пойдёт ВНЕ лимита слотов и без записи в
        // истории, а терминальная запись оживёт. Пропускаем мусор в той же
        // блокировке. Найдено ревью Claude.
        loop {
            let stale = inner.pending.iter().position(|entry| {
                inner
                    .downloads
                    .get(&entry.0)
                    .is_none_or(|record| record.status != "queued")
            });
            let Some(index) = stale else {
                break;
            };
            let entry = inner.pending.remove(index);
            // Без tracing-макроса: модуль состояния от него не зависит.
            eprintln!(
                "[slskrd] очередь: пропускаю запись {} — её нет или она уже не ждёт",
                entry.0
            );
        }
        if inner.pending.is_empty() {
            return None;
        }
        // Выбираем наивысший приоритет; при равенстве — первый в очереди (FIFO).
        let mut best_index = 0usize;
        let mut best_priority = inner
            .downloads
            .get(&inner.pending[0].0)
            .map_or(0, |record| record.priority);
        for (index, entry) in inner.pending.iter().enumerate().skip(1) {
            let priority = inner
                .downloads
                .get(&entry.0)
                .map_or(0, |record| record.priority);
            if priority > best_priority {
                best_index = index;
                best_priority = priority;
            }
        }
        let entry = inner.pending.remove(best_index);
        if let Some(record) = inner.downloads.get_mut(&entry.0) {
            // Слот занят с этой секунды, даже если передача стартует позже.
            record.status = "running".to_owned();
            record.mark_started();
        }
        Some(entry)
    }

    /// Return a popped reservation only when no transfer was started. Preserve
    /// FIFO position and never resurrect an unrelated terminal outcome.
    pub fn requeue_unstarted_front(&self, id: &str, reason: &str) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if inner.finalizing.contains(id) {
            return false;
        }
        let Some(record) = inner.downloads.get_mut(id) else {
            return false;
        };
        let is_active = matches!(record.status.as_str(), "queued" | "running");
        let is_same_failure = record.status == "failed" && record.error.as_deref() == Some(reason);
        if !is_active && !is_same_failure {
            return false;
        }
        record.status = "queued".to_owned();
        record.error = None;
        let entry = (
            record.id.clone(),
            record.user.clone(),
            record.remote_path.clone(),
            record.size,
        );
        inner.pending.retain(|entry| entry.0 != id);
        inner.pending.insert(0, entry);
        true
    }

    /// Снимок очереди — для сохранения на диск.
    /// One lock gives persistence a consistent history/queue pair.
    pub fn persistence_snapshot(
        &self,
    ) -> (Vec<DownloadRecord>, Vec<(String, String, String, u64)>) {
        let (downloads, pending, _) = self.full_snapshot();
        (downloads, pending)
    }

    /// История, очередь и книга репутации из ОДНОГО мгновения.
    ///
    /// `persistence_snapshot` и `peer_snapshot` берут замок по отдельности, поэтому
    /// пара «история + пиры» из двух вызовов — это два разных поколения, а
    /// `store::Snapshot` обещает одно. Сохранение обязано брать всё здесь.
    pub fn full_snapshot(
        &self,
    ) -> (
        Vec<DownloadRecord>,
        Vec<(String, String, String, u64)>,
        BTreeMap<String, PeerStats>,
    ) {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        normalize_retry_families_if_needed(&mut inner);
        (
            inner.downloads.values().cloned().collect(),
            inner.pending.clone(),
            inner.peers.clone(),
        )
    }

    /// Apply watcher updates only while the transfer is still active.
    pub fn update_active(&self, id: &str, f: impl FnOnce(&mut DownloadRecord)) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if inner.finalizing.contains(id) {
            return false;
        }
        let Some(record) = inner.downloads.get_mut(id) else {
            return false;
        };
        if !matches!(record.status.as_str(), "queued" | "running") {
            return false;
        }
        f(record);
        true
    }

    pub fn pending_snapshot(&self) -> Vec<(String, String, String, u64)> {
        let inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.pending.clone()
    }

    /// Восстановить очередь после рестарта.
    ///
    /// ⛔ Загрузки, которые в момент падения были `running`, уже мертвы —
    /// передача жила в убитом процессе. Без этой правки они висели бы
    /// `running` вечно. Возвращаем их в `queued` и ставим в очередь заново.
    pub fn restore_pending(&mut self, entries: Vec<(String, String, String, u64)>) -> usize {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let mut restored = 0usize;
        for (id, user, remote_path, size) in entries {
            if inner.pending.iter().any(|entry| entry.0 == id) {
                continue;
            }
            let Some(record) = inner.downloads.get_mut(&id) else {
                continue;
            };
            // History is authoritative: never revive a terminal record or let
            // stale/corrupt queue metadata redirect an otherwise valid ID.
            // ⛔ Паузу не оживляем: `paused` проходил фильтр (он не терминальный)
            // и молча становился `queued`, то есть загрузка выходила из паузы без
            // `resume_download`. Как и `restore_partials`, принимаем только
            // незавершённые БЕЗ паузы.
            if !matches!(record.status.as_str(), "running" | "queued")
                || record.user != user
                || record.remote_path != remote_path
                || record.size != size
            {
                continue;
            }
            record.status = "queued".to_owned();
            let entry = (
                record.id.clone(),
                record.user.clone(),
                record.remote_path.clone(),
                record.size,
            );
            inner.pending.push(entry);
            restored += 1;
        }
        restored
    }

    /// Recover verified partials: (id, vendor size identity, actual partial length).
    /// Preserve existing FIFO positions and normalize progress from the file,
    /// not a possibly stale snapshot. Caller verifies path safety and identity.
    /// Return the number of newly inserted queue entries; repeat calls are inert.
    pub fn restore_partials(&self, matches: &[(String, u64, u64)]) -> usize {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let mut restored = 0usize;
        for (id, transfer_size, partial_len) in matches {
            if *transfer_size == 0
                || *partial_len == 0
                || *partial_len >= *transfer_size
                || inner.finalizing.contains(id)
            {
                continue;
            }
            let Some(entry) = inner.downloads.get_mut(id).and_then(|record| {
                if !matches!(record.status.as_str(), "running" | "queued")
                    || record.id != *id
                    || record.transfer_size != Some(*transfer_size)
                {
                    return None;
                }
                record.status = "queued".to_owned();
                record.error = None;
                record.bytes_downloaded = *partial_len;
                record.local_path = None;
                Some((
                    record.id.clone(),
                    record.user.clone(),
                    record.remote_path.clone(),
                    record.size,
                ))
            }) else {
                continue;
            };
            if let Some(index) = inner.pending.iter().position(|pending| pending.0 == *id) {
                inner.pending[index] = entry;
                // Retain the first position even if a malformed caller had
                // inserted duplicate entries before startup recovery.
                let mut seen = false;
                inner.pending.retain(|pending| {
                    if pending.0 != *id {
                        return true;
                    }
                    if seen {
                        false
                    } else {
                        seen = true;
                        true
                    }
                });
            } else {
                inner.pending.push(entry);
                restored += 1;
            }
        }
        restored
    }

    /// Пометить `running`/`queued` как проваленные при старте, если их нет
    /// ни в очереди, ни в живых передачах.
    ///
    /// ⛔ Без этого после рестарта история показывает «идёт», хотя передача
    /// умерла вместе с процессом.
    pub fn fail_interrupted(&mut self) -> usize {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let in_queue: std::collections::HashSet<String> =
            inner.pending.iter().map(|entry| entry.0.clone()).collect();
        let mut failed = 0usize;
        for (id, record) in inner.downloads.iter_mut() {
            // ⛔ `queued` НЕ восстанавливается на старте: стартовая запись та,
            // что лежит в спасённом `pending`. Остальные `queued` — заготовки,
            // прерванные остановкой, и раньше они зависали в `queued` навсегда:
            // выдать их очередь не может, отменить — «не начата», проверить —
            // «ждёт слот». Живой прогон это и показал: запись из `/api/fetch`
            // осталась `queued` после рестарта демона.
            // ⛔ Трогать можно ТОЛЬКО незавершённые. Без этой проверки
            // функция метила `failed` всю ИСТОРИЮ — 200 терминальных записей
            // на живом замере, причём успешные теряли `succeeded` и
            // ``local_path``, а сообщение «передача умерла вместе с процессом»
            // появлялось у скачанного файла.
            if !matches!(record.status.as_str(), "running" | "queued") {
                continue;
            }
            // ⛔ Правило: в очереди переживает рестарт только элемент
            // `pending`, поэтому незавершённая запись без него мертва — в
            // каком бы статусе ни застряла (`running` после падения,
            // `queued`-заготовка до постановки). Чей элемент есть —
            // восстанавливается как был.
            let in_flight = !in_queue.contains(id);
            if in_flight {
                record.status = "failed".to_owned();
                record.mark_finished();
                record.error = Some("прервано остановкой демона".to_owned());
                failed += 1;
            }
        }
        failed
    }

    /// Занять слот под запись `id`, если он свободен.
    ///
    /// Возвращает `Some(id)` — слотов нет (и `id` уже поставлен в очередь),
    /// `None` — слот занят этой записью, можно стартовать передачу.
    ///
    /// ⛔ Проверка и занятие в ОДНОЙ блокировке: снаружи между ними успевал
    /// влезть второй вызов, и лимит пробивался.
    pub fn claim_slot(&self, id: &str) -> SlotOutcome {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        // ⛔ Стартовать можно ТОЛЬКО `queued`: отменённая, приостановленная или
        // уже идущая запись не должна оживать от выдачи слота, а запись в
        // финализации трогать нельзя вообще (идёт проверка и перенос файла).
        let status = match inner.downloads.get(id) {
            Some(record) if !inner.finalizing.contains(id) => record.status.clone(),
            Some(record) => return SlotOutcome::NotStartable(record.status.clone()),
            None => return SlotOutcome::NotStartable("missing".to_owned()),
        };
        if status != "queued" {
            return SlotOutcome::NotStartable(status);
        }
        let busy = inner
            .downloads
            .values()
            .filter(|record| record.status == "running")
            .count();
        if busy >= self.max_active() {
            if let Some(record) = inner.downloads.get(id) {
                let entry = (
                    id.to_owned(),
                    record.user.clone(),
                    record.remote_path.clone(),
                    record.size,
                );
                if !inner.pending.iter().any(|e| e.0 == id) {
                    inner.pending.push(entry);
                }
            }
            // ⛔ Возвращали id ОТКЛОНЁННОЙ записи — сообщение «ожидает <этот же id>»
            // ничего не сообщало. Возвращаем того, кто реально держит слот.
            //
            // ⛔ И не «первого попавшегося»: `HashMap` порядка не гарантирует,
            // поэтому тот же запрос при тех же данных выдавал РАЗНЫЕ id, а
            // агент не мог опереться на ответ. Берём самой раннюю по
            // `created_at` — ответ становится воспроизводимым.
            let holder = inner
                .downloads
                .values()
                .filter(|record| record.status == "running")
                .min_by_key(|record| (record.created_at, record.id.as_str()))
                .map(|record| record.id.clone())
                .unwrap_or_default();
            return SlotOutcome::Deferred(holder);
        }
        // ⛔ Занятие слота и снятие с очереди — ОДНА операция. Свободная ветка
        // раньше оставляла запись в `pending`, и та жила одновременно как
        // `running` и как элемент очереди: `take_pending_for_slot` выдавал её
        // повторно и запускал вторую передачу того же файла.
        // Найдено ревью Kimi.
        inner.pending.retain(|entry| entry.0 != id);
        if let Some(record) = inner.downloads.get_mut(id) {
            record.status = "running".to_owned();
            record.mark_started();
        }
        SlotOutcome::Started
    }

    /// Отметить прогресс загрузки. Вызывается на каждом событии передачи.
    pub fn note_remote_queued(&self, id: &str) {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if inner.finalizing.contains(id)
            || inner
                .downloads
                .get(id)
                .is_none_or(|r| r.status != "running")
        {
            return;
        }
        inner
            .remote_queued
            .entry(id.to_owned())
            .or_insert_with(std::time::Instant::now);
    }

    /// Запомнить место в очереди пира для записи в статусе `running`.
    pub fn note_remote_queue_position(&self, id: &str, position: Option<u32>) {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if inner.finalizing.contains(id) {
            return;
        }
        if let Some(record) = inner.downloads.get_mut(id) {
            if record.status == "running" {
                record.queue_position = position;
            }
        }
    }

    pub fn note_progress(&self, id: &str, bytes: u64) {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if inner.finalizing.contains(id)
            || inner
                .downloads
                .get(id)
                .is_none_or(|r| r.status != "running")
        {
            return;
        }
        if bytes > 0 {
            if let Some(record) = inner.downloads.get_mut(id) {
                record.queue_position = None;
            }
        }
        // A zero-byte handshake is not proof that the remote queue was left.
        if bytes > 0 && inner.remote_queued.remove(id).is_some() {
            inner
                .progress
                .insert(id.to_owned(), (bytes, std::time::Instant::now()));
            return;
        }
        match inner.progress.get(id) {
            Some((seen, _)) if *seen == bytes => {}
            _ => {
                inner
                    .progress
                    .insert(id.to_owned(), (bytes, std::time::Instant::now()));
            }
        }
    }

    /// Загрузки, у которых объём не менялся дольше `timeout_secs`.
    ///
    /// `timeout_secs == 0` отключает проверку (так конфиг может сказать
    /// «доверяю библиотеке»). Возвращает id — их снимает движок.
    pub fn stalled_running(&self, timeout_secs: u64) -> Option<Vec<String>> {
        if timeout_secs == 0 {
            return None;
        }
        let inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let limit = std::time::Duration::from_secs(timeout_secs);
        let stalled: Vec<String> = inner
            .downloads
            .iter()
            .filter(|(_, record)| record.status == "running")
            .filter(|(id, _)| {
                !inner.finalizing.contains(*id) && !inner.remote_queued.contains_key(*id)
            })
            .filter(|(id, _)| {
                inner
                    .progress
                    .get(*id)
                    .is_some_and(|(_, at)| at.elapsed() > limit)
            })
            .map(|(id, _)| id.clone())
            .collect();
        (!stalled.is_empty()).then_some(stalled)
    }

    /// Remote queue wait has its own budget, independent of byte-progress stalls.
    pub fn expired_remote_queues(&self, timeout_secs: u64) -> Vec<String> {
        if timeout_secs == 0 {
            return Vec::new();
        }
        let inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let limit = std::time::Duration::from_secs(timeout_secs);
        inner
            .remote_queued
            .iter()
            .filter(|(id, at)| {
                at.elapsed() > limit
                    && !inner.finalizing.contains(*id)
                    && inner
                        .downloads
                        .get(*id)
                        .is_some_and(|r| r.status == "running")
            })
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// Atomically claim post-transfer validation, without publishing success.
    pub fn begin_finalization(&self, id: &str) -> Option<DownloadRecord> {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let record = inner.downloads.get(id)?.clone();
        if !matches!(record.status.as_str(), "queued" | "running")
            || !inner.finalizing.insert(id.to_owned())
        {
            return None;
        }
        Some(record)
    }

    pub fn end_finalization(&self, id: &str) {
        self.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .finalizing
            .remove(id);
    }

    pub fn bump_completed(&self) {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.completed_total += 1;
    }

    pub fn completed_total(&self) -> u64 {
        let inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.completed_total
    }

    pub fn pending_len(&self) -> usize {
        let inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.pending.len()
    }

    /// Убрать из очереди конкретную загрузку (отмена до старта).
    pub fn drop_pending(&self, id: &str) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let before = inner.pending.len();
        inner.pending.retain(|entry| entry.0 != id);
        inner.pending.len() != before
    }
}

impl State {
    /// Идущая (или ждущая) загрузка того же файла с того же пира.
    ///
    /// ⛔ Без этой проверки повторный вызов ставил вторую передачу того же
    /// файла: пир не отдаст его быстрее, а провал записывался дважды. Живой
    /// замер: 8 пар одинаковых `user+path+size`, до трёх повторов на пару.
    pub fn find_active(&self, user: &str, remote_path: &str) -> Option<String> {
        let inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner
            .downloads
            .values()
            .find(|record| {
                record.user == user
                    && record.remote_path == remote_path
                    && matches!(record.status.as_str(), "queued" | "running" | "paused")
            })
            .map(|record| record.id.clone())
    }
}

impl State {
    /// Перевести запись из `running` в терминальный статус, только если она
    /// всё ещё `running`. Возвращает true, если перевод сделан.
    ///
    /// ⛔ Гонка: `stalled_running` отдаёт id, а передача может завершиться ДО
    /// того, как мы до неё доберёмся. Безусловная запись статуса затирала
    /// `succeeded` на `failed` — скачанный файл объявлялся провалом. Проверка
    /// статуса и запись его обязаны быть в одной блокировке.
    pub fn finish_if_running(&self, id: &str, status: &str, error: Option<String>) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if inner.finalizing.contains(id) {
            return false;
        }
        let Some(record) = inner.downloads.get_mut(id) else {
            return false;
        };
        if record.status != "running" {
            return false;
        }
        record.status = status.to_owned();
        record.error = error;
        true
    }
}

impl State {
    /// Перевести запись в `cancelled`, только если она ещё `queued` или
    /// `running` — проверка и запись в ОДНОЙ блокировке.
    ///
    /// ⛔ Раньше отмена читала статус через `download()`, а писала через
    /// `update_download()`: между вызовами ватчер мог поставить `succeeded`,
    /// и отмена затирала успех. Найдено ревью Gemini.
    /// Устаревший путь отмены: оставлен обёрткой над каноническим
    /// `cancel_and_dequeue`, чтобы два публичных пути не расходились.
    ///
    /// ⛔ Раньше принимал только `running`/`queued` (паузная загрузка получала
    /// `false`, то есть «уже завершено»), не снимал запись с очереди и не
    /// различал «нет записи»/«уже завершено».
    pub fn cancel_if_active(&self, id: &str, error: String) -> bool {
        matches!(
            self.cancel_and_dequeue(id, error).0,
            CancelOutcome::Cancelled
        )
    }

    #[allow(dead_code)]
    fn cancel_if_active_legacy(&self, id: &str, error: String) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if inner.finalizing.contains(id) {
            return false;
        }
        let Some(record) = inner.downloads.get_mut(id) else {
            return false;
        };
        if record.status != "running" && record.status != "queued" {
            return false;
        }
        record.status = "cancelled".to_owned();
        record.mark_finished();
        record.error = Some(error);
        true
    }

    /// Начать загрузку атомарно: если такой файл с этого пира уже идёт или
    /// ждёт — вернуть его `Existing`, иначе вставить новую запись и вернуть
    /// `Created`.
    ///
    /// ⛔ Раньше вызывающий отличал «создал» от «переиспользовал» по СТАТУСУ
    /// записи (`== queued`). Это не признак происхождения: у переиспользованной
    /// записи статус тоже может быть `queued`, и тогда чужую загрузку пытались
    /// стартовать повторно. Флаг должен быть явным и решаться в той же
    /// блокировке. Найдено вторым кругом ревью Gemini.
    ///
    /// ⛔ Две блокировки (`find_active`, затем `put_download`) оставляли окно,
    /// в котором два параллельных запроса оба видели «дубля нет» и оба
    /// создавали загрузку. Найдено ревью Gemini.
    pub fn begin_or_reuse(
        &self,
        id: String,
        user: &str,
        remote_path: &str,
        size: u64,
    ) -> BeginOutcome {
        self.begin_or_reuse_in(id, user, remote_path, size, None)
    }

    /// То же, но с каталогом назначения в ключе переиспользования.
    ///
    /// ⛔ `destination` — часть ключа. Без него два разных заказа одного файла
    /// (батч A в `/staging/album-X`, батч B в `/staging/album-Y`) сливались в
    /// одну запись: клиент B получал `201` и id записи, которая положит файл в
    /// чужой каталог. Даже `None` и `Some(..)` — разные ключи: «качать в
    /// каталог по умолчанию» и «качать в конкретную папку» — не одно и то же.
    pub fn begin_or_reuse_in(
        &self,
        id: String,
        user: &str,
        remote_path: &str,
        size: u64,
        destination: Option<&str>,
    ) -> BeginOutcome {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(existing) = inner
            .downloads
            .values()
            .find(|record| {
                // ⛔ Сравнение по ОБРЕЗАННЫМ значениям, а хранение — по
                // исходным. Хвостовой пробел не должен давать вторую запись
                // того же файла (это защита от дублей), но и путь пира нельзя
                // хранить обрезанным: он — ключ vendor-а, и реальное имя с
                // пробелом на конце перестало бы находиться.
                record.user.trim() == user.trim()
                    && record.remote_path.trim() == remote_path.trim()
                    && record.destination.as_deref() == destination
                    && matches!(record.status.as_str(), "queued" | "running" | "paused")
            })
            .map(|record| record.id.clone())
        {
            return BeginOutcome::Existing(existing);
        }
        inner.insert_download(DownloadRecord {
            id: id.clone(),
            user: user.to_owned(),
            remote_path: remote_path.to_owned(),
            size,
            expected_size: size,
            transfer_size: Some(size),
            status: "queued".to_owned(),
            priority: DEFAULT_PRIORITY,
            bytes_downloaded: 0,
            local_path: None,
            error: None,
            query: None,
            retry_of: None,
            retry_family: None,
            destination: destination.map(str::to_owned),
            batch_id: None,
            created_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
            queue_position: None,
            attribs: AudioAttribs::default(),
            started_at: None,
            finished_at: None,
        });
        BeginOutcome::Created(id)
    }
}

/// Исход попытки занять слот под конкретную запись.
///
/// ⛔ Раньше метод возвращал `Option<String>`: `None` значило «стартуй», и запись
/// в ЛЮБОМ статусе переводилась в `running`. Отменённая или приостановленная
/// запись оживала и стартовала. Третье состояние («стартовать нельзя и в очередь
/// ставить нечего») нужно выразить явно.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlotOutcome {
    /// Слот свободен, запись стала `running` — можно стартовать.
    Started,
    /// Слотов нет: запись в очереди, внутри — id того, кто держит слот.
    Deferred(String),
    /// Запись не в `queued` (отменена, на паузе, уже идёт) или в финализации:
    /// стартовать нельзя, в очередь ставить нечего. Внутри — текущий статус.
    NotStartable(String),
}

/// Чем закончилась `begin_or_reuse`: создана новая запись или взята готовая.
///
/// ⛔ Отличать надо именно ЭТИМ, а не статусом записи: статус меняется по ходу
/// жизни и не говорит, кто завёл запись.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BeginOutcome {
    Created(String),
    Existing(String),
}

impl BeginOutcome {
    /// id в обоих исходах — для вызовов, которым нужен именно идентификатор.
    /// Размеченный результат (Created/Existing) — для тех, кому важно,
    /// создалась ли запись: счётчик «заказано» не должен считать reuse
    /// (ревью Qwen/Gemini: ранее результат схлопывался в Ok(id)).
    pub fn id(&self) -> &str {
        match self {
            BeginOutcome::Existing(id) | BeginOutcome::Created(id) => id,
        }
    }
}

/// Чем закончилась попытка отмены.
///
/// ⛔ Раньше и «отменил», и «уже завершено», и «такой загрузки нет» давали
/// `Ok(())` — агент считал, что отменил загрузку, которой уже не было.
/// Найдено ревью Claude.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelOutcome {
    Cancelled,
    AlreadyFinished,
    NotFound,
}

impl State {
    /// Отменить, различая исходы.
    pub fn cancel_result(&self, id: &str, error: String) -> CancelOutcome {
        self.cancel_and_dequeue(id, error).0
    }

    /// Cancellation and queue removal must be one operation in the worker,
    /// never a side effect of merely trying to enqueue a cancel command.
    pub fn cancel_and_dequeue(&self, id: &str, error: String) -> (CancelOutcome, bool) {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if inner.finalizing.contains(id) {
            return (CancelOutcome::AlreadyFinished, false);
        }
        let was_queued = inner.pending.iter().any(|entry| entry.0 == id);
        let Some(record) = inner.downloads.get_mut(id) else {
            return (CancelOutcome::NotFound, false);
        };
        if !matches!(record.status.as_str(), "running" | "queued" | "paused") {
            return (CancelOutcome::AlreadyFinished, false);
        }
        record.status = "cancelled".to_owned();
        record.mark_finished();
        record.error = Some(error);
        record.queue_position = None;
        inner.pending.retain(|entry| entry.0 != id);
        (CancelOutcome::Cancelled, was_queued)
    }
}

impl State {
    /// Снимок книги репутации для персистенции/ранжирования.
    pub fn peer_snapshot(&self) -> BTreeMap<String, PeerStats> {
        let inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.peers.clone()
    }

    /// Загрузить книгу репутации после рестарта (до публикации `State`).
    pub fn restore_peers(&self, peers: BTreeMap<String, PeerStats>) {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.peers = peers;
    }

    pub fn peer_stats(&self, user: &str) -> Option<PeerStats> {
        let inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.peers.get(user).cloned()
    }

    /// Успешная проверенная передача: обновляет надёжность и EMA скорости.
    pub fn record_peer_success(&self, user: &str, speed_bps: f64, bytes: u64) {
        if user.is_empty() {
            return;
        }
        let now = unix_now();
        let speed = if speed_bps.is_finite() && speed_bps > 0.0 {
            speed_bps
        } else {
            0.0
        };
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let stats = inner.peers.entry(user.to_owned()).or_default();
        if stats.succeeded == 0 || stats.avg_speed_bps <= 0.0 {
            stats.avg_speed_bps = speed;
        } else if speed > 0.0 {
            stats.avg_speed_bps = stats.avg_speed_bps * 0.7 + speed * 0.3;
        }
        stats.attempts = stats.attempts.saturating_add(1);
        stats.succeeded = stats.succeeded.saturating_add(1);
        stats.bytes_ok = stats.bytes_ok.saturating_add(bytes);
        stats.last_success_at = now;
        trim_peers(&mut inner);
    }

    /// Провал передачи пира. `corrupt` — файл не прошёл проверку размера/сигнатуры.
    pub fn record_peer_failure(&self, user: &str, corrupt: bool, error: Option<&str>) {
        if user.is_empty() {
            return;
        }
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let stats = inner.peers.entry(user.to_owned()).or_default();
        stats.attempts = stats.attempts.saturating_add(1);
        stats.failed = stats.failed.saturating_add(1);
        if corrupt {
            stats.corrupt = stats.corrupt.saturating_add(1);
        }
        stats.last_failure_at = unix_now();
        stats.last_error = error.map(|text| text.chars().take(300).collect());
        trim_peers(&mut inner);
    }

    /// Забанить/разбанить пира. Бан сохраняет статистику и причину.
    pub fn set_peer_ban(&self, user: &str, banned: bool, reason: Option<&str>) -> PeerStats {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let stats = inner.peers.entry(user.to_owned()).or_default();
        stats.banned = banned;
        stats.ban_reason = if banned {
            Some(
                reason
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
                    .unwrap_or("manual ban")
                    .to_owned(),
            )
        } else {
            None
        };
        let snapshot = stats.clone();
        trim_peers(&mut inner);
        snapshot
    }
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn trim_peers(inner: &mut Inner) {
    while inner.peers.len() > MAX_TRACKED_PEERS {
        let Some(oldest) = inner
            .peers
            .iter()
            .filter(|(_, stats)| !stats.banned)
            .min_by_key(|(user, stats)| {
                (
                    stats.last_success_at.max(stats.last_failure_at),
                    (*user).clone(),
                )
            })
            .map(|(user, _)| user.clone())
        else {
            break;
        };
        inner.peers.remove(&oldest);
    }
}

/// Исход запроса на паузу загрузки.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PauseOutcome {
    /// `was_running` = передачу нужно снять у пира; `false` — она ждала в очереди.
    Paused {
        was_running: bool,
    },
    AlreadyPaused,
    AlreadyFinished,
    NotFound,
}

/// Исход запроса на возобновление загрузки.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumeOutcome {
    Resumed,
    NotPaused,
    NotFound,
}

/// Исход изменения приоритета.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PriorityOutcome {
    Updated(u8),
    NotFound,
    OutOfRange,
}

/// Почему не удалось переставить очередь.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReorderError {
    Length { expected: usize, got: usize },
    Duplicate(String),
    Unknown(String),
}

impl State {
    /// Поставить `queued`/`running` загрузку на паузу, сохранив `.part`.
    ///
    /// Активная передача при этом ещё не снята в библиотеке — это делает
    /// движок по `Paused { was_running: true }`.
    pub fn pause_download(&self, id: &str) -> PauseOutcome {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if inner.finalizing.contains(id) {
            return PauseOutcome::AlreadyFinished;
        }
        let Some(record) = inner.downloads.get_mut(id) else {
            return PauseOutcome::NotFound;
        };
        let outcome = match record.status.as_str() {
            "paused" => return PauseOutcome::AlreadyPaused,
            "queued" | "running" => {
                let was_running = record.status == "running";
                record.status = "paused".to_owned();
                record.error = None;
                // ⛔ Место в очереди пира после паузы не значит ничего: клиент
                // видел устаревший `queue_position` и после возобновления.
                record.queue_position = None;
                PauseOutcome::Paused { was_running }
            }
            _ => return PauseOutcome::AlreadyFinished,
        };
        inner.pending.retain(|entry| entry.0 != id);
        inner.remote_queued.remove(id);
        inner.progress.remove(id);
        outcome
    }

    /// Вернуть `paused` загрузку в очередь. Докачка пойдёт тем же путём,
    /// что и восстановление после рестарта: существующий id, тот же каталог,
    /// тот же `transfer_size`, значит vendor подхватит `.part`.
    pub fn resume_download(&self, id: &str) -> ResumeOutcome {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if inner.finalizing.contains(id) {
            return ResumeOutcome::NotPaused;
        }
        let Some(record) = inner.downloads.get_mut(id) else {
            return ResumeOutcome::NotFound;
        };
        if record.status != "paused" {
            return ResumeOutcome::NotPaused;
        }
        record.status = "queued".to_owned();
        record.error = None;
        let entry = (
            record.id.clone(),
            record.user.clone(),
            record.remote_path.clone(),
            record.size,
        );
        if !inner.pending.iter().any(|pending| pending.0 == id) {
            inner.pending.push(entry);
        }
        ResumeOutcome::Resumed
    }

    /// Задать приоритет записи (0..=9, больше — раньше).
    pub fn set_priority(&self, id: &str, priority: u8) -> PriorityOutcome {
        if priority > MAX_PRIORITY {
            return PriorityOutcome::OutOfRange;
        }
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let Some(record) = inner.downloads.get_mut(id) else {
            return PriorityOutcome::NotFound;
        };
        record.priority = priority;
        PriorityOutcome::Updated(priority)
    }

    /// Переставить элементы очереди в заданном порядке.
    ///
    /// Принимаем только ПОЛНЫЙ набор текущих id (без дублей и чужих id):
    /// частичная перестановка молча теряла бы ожидающих, а агент не заметил бы.
    pub fn reorder_pending(&self, ids: &[String]) -> Result<Vec<String>, ReorderError> {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if ids.len() != inner.pending.len() {
            return Err(ReorderError::Length {
                expected: inner.pending.len(),
                got: ids.len(),
            });
        }
        let mut seen = std::collections::HashSet::with_capacity(ids.len());
        for id in ids {
            if !seen.insert(id.as_str()) {
                return Err(ReorderError::Duplicate(id.clone()));
            }
            if !inner.pending.iter().any(|entry| entry.0 == *id) {
                return Err(ReorderError::Unknown(id.clone()));
            }
        }
        let mut by_id: HashMap<String, (String, String, String, u64)> = inner
            .pending
            .drain(..)
            .map(|entry| (entry.0.clone(), entry))
            .collect();
        let reordered: Vec<_> = ids.iter().filter_map(|id| by_id.remove(id)).collect();
        inner.pending = reordered;
        Ok(ids.to_vec())
    }
}
