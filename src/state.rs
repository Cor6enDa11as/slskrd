use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Mutex;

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
    /// queued | running | succeeded | failed | cancelled
    pub status: String,
    pub bytes_downloaded: u64,
    pub local_path: Option<String>,
    pub error: Option<String>,
    /// Метка создания (секунды от эпохи): порядок истории и подрезка.
    #[serde(default)]
    pub created_at: u64,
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
}

#[derive(Debug, Clone, Serialize)]
pub struct SearchHit {
    pub user: String,
    pub path: String,
    pub size: u64,
    pub free_slot: bool,
    pub speed: Option<u64>,
}

#[derive(Default)]
pub struct Inner {
    /// Completed received; keep the slot and protect validation from cancellation.
    pub finalizing: std::collections::HashSet<String>,
    pub downloads: HashMap<String, DownloadRecord>,
    /// Очередь ожидающих слотов: (id, user, remote_path, size).
    pub pending: Vec<(String, String, String, u64)>,
    /// Сколько загрузок доехало в этом процессе (для `/api/stats`).
    pub completed_total: u64,
    /// id -> (последний замеченный объём, когда он изменился).
    /// Нужно, чтобы отличить медленную загрузку от зависшей.
    pub progress: HashMap<String, (u64, std::time::Instant)>,
    /// Только счётчик последнего поиска: сами результаты держать в памяти
    /// незачем — их никто не читает, а поиск отдаёт тысячи записей (утечка до 400 МБ).
    pub last_search_count: usize,
    pub last_error: Option<String>,
}

/// Общее состояние демона. Один мьютекс на всё — состояние маленькое,
/// а такой доступ не даёт памяти расти незаметно.
pub struct State {
    inner: Mutex<Inner>,
    /// Предел одновременных передач; задаётся при старте из конфига.
    pub max_active: std::sync::atomic::AtomicUsize,
}

impl State {
    pub fn put_download(&self, record: DownloadRecord) {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.downloads.insert(record.id.clone(), record);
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

    /// Обрезать историю: держим не больше `keep` записей, выкидывая самые старые
    /// ЗАВЕРШЁННЫЕ. Незавершённые (queued/running) не трогаем никогда.
    pub fn trim_history(&self, keep: usize) {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if inner.downloads.len() <= keep {
            return;
        }
        let mut finished: Vec<(String, u64)> = inner
            .downloads
            .iter()
            .filter(|(_, record)| {
                // ⛔ `cancelled` — тоже терминальный. Без него отменённые
                // записи не подрезались никогда и история росла без предела.
                matches!(
                    record.status.as_str(),
                    "succeeded" | "failed" | "cancelled"
                )
            })
            .map(|(id, record)| (id.clone(), record.created_at))
            .collect();
        finished.sort_by_key(|(_, created_at)| *created_at);
        let excess = inner.downloads.len().saturating_sub(keep);
        for (id, _) in finished.into_iter().take(excess) {
            inner.downloads.remove(&id);
        }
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

    pub fn last_error(&self) -> Option<String> {
        let inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.last_error.clone()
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
}

impl<'a> SlskdDownload<'a> {
    pub fn of(record: &'a DownloadRecord) -> Self {
        let state = match record.status.as_str() {
            "queued" => "Queued, Remotely",
            "running" => "InProgress",
            "succeeded" => "Completed, Succeeded",
            "failed" => "Completed, Errored",
            // ⛔ `cancelled` не был замаплен: slskd-клиенты получали сырое
            // `cancelled` вместо привычного `Completed, ...`. Найдено ревью Claude.
            "cancelled" => "Completed, Cancelled",
            other => other,
        };
        let percent = if record.size > 0 {
            (record.bytes_downloaded as f64 / record.size as f64) * 100.0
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
        }
    }
}

impl Default for State {
    fn default() -> Self {
        Self {
            inner: Mutex::new(Inner::default()),
            max_active: std::sync::atomic::AtomicUsize::new(3),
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
            if inner.pending.is_empty() {
                return None;
            }
            let entry = inner.pending.remove(0);
            let alive = inner
                .downloads
                .get(&entry.0)
                .is_some_and(|record| record.status == "queued");
            if !alive {
                // Без tracing-макроса: модуль состояния от него не зависит.
                eprintln!(
                    "[slskrd] очередь: пропускаю запись {} — её нет или она уже не ждёт",
                    entry.0
                );
                continue;
            }
            if let Some(record) = inner.downloads.get_mut(&entry.0) {
                // Слот занят с этой секунды, даже если передача стартует позже.
                record.status = "running".to_owned();
            }
            return Some(entry);
        }
    }

    /// Снимок очереди — для сохранения на диск.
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
            if let Some(record) = inner.downloads.get_mut(&id) {
                // `cancelled` — тоже терминальное: отменённое не возвращаем в очередь.
                if matches!(record.status.as_str(), "succeeded" | "failed" | "cancelled") {
                    continue;
                }
                record.status = "queued".to_owned();
            }
            inner.pending.push((id, user, remote_path, size));
            restored += 1;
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
        let in_queue: std::collections::HashSet<String> = inner
            .pending
            .iter()
            .map(|entry| entry.0.clone())
            .collect();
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
    pub fn claim_slot(&self, id: &str) -> Option<String> {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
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
            return Some(holder);
        }
        // ⛔ Занятие слота и снятие с очереди — ОДНА операция. Свободная ветка
        // раньше оставляла запись в `pending`, и та жила одновременно как
        // `running` и как элемент очереди: `take_pending_for_slot` выдавал её
        // повторно и запускал вторую передачу того же файла.
        // Найдено ревью Kimi.
        inner.pending.retain(|entry| entry.0 != id);
        if let Some(record) = inner.downloads.get_mut(id) {
            record.status = "running".to_owned();
        }
        None
    }

    /// Отметить прогресс загрузки. Вызывается на каждом событии передачи.
    pub fn note_progress(&self, id: &str, bytes: u64) {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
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
            .filter(|(id, _)| !inner.finalizing.contains(*id))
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

    /// Atomically claim post-transfer validation, without publishing success.
    pub fn begin_finalization(&self, id: &str) -> Option<DownloadRecord> {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let record = inner.downloads.get(id)?.clone();
        if !matches!(record.status.as_str(), "queued" | "running") || !inner.finalizing.insert(id.to_owned()) {
            return None;
        }
        Some(record)
    }

    pub fn end_finalization(&self, id: &str) {
        self.inner.lock().unwrap_or_else(|p| p.into_inner()).finalizing.remove(id);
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
                    && matches!(record.status.as_str(), "queued" | "running")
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
        if inner.finalizing.contains(id) { return false; }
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
    pub fn cancel_if_active(&self, id: &str, error: String) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if inner.finalizing.contains(id) { return false; }
        let Some(record) = inner.downloads.get_mut(id) else {
            return false;
        };
        if record.status != "running" && record.status != "queued" {
            return false;
        }
        record.status = "cancelled".to_owned();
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
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(existing) = inner
            .downloads
            .values()
            .find(|record| {
                record.user == user
                    && record.remote_path == remote_path
                    && matches!(record.status.as_str(), "queued" | "running")
            })
            .map(|record| record.id.clone())
        {
            return BeginOutcome::Existing(existing);
        }
        inner.downloads.insert(
            id.clone(),
            DownloadRecord {
                id: id.clone(),
                user: user.to_owned(),
                remote_path: remote_path.to_owned(),
                size,
                expected_size: size,
                status: "queued".to_owned(),
                bytes_downloaded: 0,
                local_path: None,
                error: None,
                query: None,
                created_at: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0),
            },
        );
        BeginOutcome::Created(id)
    }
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
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if inner.finalizing.contains(id) { return CancelOutcome::AlreadyFinished; }
        let Some(record) = inner.downloads.get_mut(id) else {
            return CancelOutcome::NotFound;
        };
        if record.status != "running" && record.status != "queued" {
            return CancelOutcome::AlreadyFinished;
        }
        record.status = "cancelled".to_owned();
        record.error = Some(error);
        CancelOutcome::Cancelled
    }
}
