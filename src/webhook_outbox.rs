//! Durable queue of terminal download events that still have to reach a webhook.
//!
//! ⛔ Раньше попытки доставки и журнал жили только в памяти: рестарт (или падение)
//! между терминальным исходом и отправкой терял событие навсегда — приёмник о нём
//! не узнавал никогда. Здесь событие сначала ложится на диск, потом отправляется,
//! а после успеха вычёркивается.
//!
//! Формат — ОДИН JSON-объект `{"entries":[…]}` на весь файл, который
//! перезаписывается целиком (уникальный tmp + fsync файла + rename + fsync
//! каталога). Раньше шапка обещала «один JSON на строку» — этого в коде не
//! было: битая запись теряла не себя, а весь файл (см. карантин в `load`).

use serde::{Deserialize, Serialize};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

/// Имя файла очереди в `state_dir`.
pub const OUTBOX_FILE: &str = "webhook-outbox.json";

/// Сколько дней хранить недоставленное событие.
pub const OUTBOX_MAX_AGE_SECONDS: u64 = 7 * 24 * 60 * 60;

/// Потолок записей: мёртвый приёмник неделю иначе растит файл без предела.
pub const OUTBOX_MAX_ENTRIES: usize = 5000;

/// Одно недоставленное событие.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OutboxEntry {
    pub id: String,
    pub url: String,
    /// Тело запроса ровно в том виде, в каком оно уже пробовалось уйти: при
    /// повторной отправке после рестарта приёмник должен получить то же событие.
    pub body: String,
    /// Бюджет попыток на одну жизнь файла — сюда кладётся `webhook_attempts`
    /// из конфига. ⛔ Это НЕ счётчик потраченных попыток: учёта фактических
    /// попыток в outbox нет, и потребитель `pending()` не может отличить
    /// свежую запись от провалившейся сто раз. Граница жизни записи — TTL.
    pub attempts: u32,
    pub created_at: u64,
}

/// ⛔ Производный `Debug` печатал `url` целиком, а в URL вебхука обычно лежит
/// токен (Slack, Discord, Telegram bot). Один `{:?}` в логе — и секрет в
/// журнале. Печатаем только хост.
impl std::fmt::Debug for OutboxEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OutboxEntry")
            .field("id", &self.id)
            .field("url", &redacted_url(&self.url))
            .field("attempts", &self.attempts)
            .field("created_at", &self.created_at)
            .finish()
    }
}

/// `scheme://host/…` — без пути, query и userinfo, где и живут секреты.
fn redacted_url(url: &str) -> String {
    match url.split_once("://") {
        Some((scheme, rest)) => {
            let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
            let host = host.rsplit('@').next().unwrap_or(host);
            format!("{scheme}://{host}/…")
        }
        None => "<url>".to_owned(),
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Envelope {
    entries: Vec<OutboxEntry>,
}

/// Разобрать очередь вебхуков из текста. Битый файл — пустая очередь: потерять
/// события из-за одной строки хуже, чем начать заново. Фаззер зовёт эту же
/// функцию, поэтому «мусор на входе» не должен паниковать.
pub fn parse_outbox(text: &str) -> Vec<OutboxEntry> {
    serde_json::from_str::<Envelope>(text)
        .map(|envelope| envelope.entries)
        .unwrap_or_default()
}

pub struct WebhookOutbox {
    path: PathBuf,
    entries: std::sync::Mutex<Vec<OutboxEntry>>,
    /// Сериализация записи на диск.
    ///
    /// ⛔ Лока на `entries` мало: снимок клонировался под ним, а сам IO шёл
    /// уже без лока. Два потока (две загрузки завершились одновременно) брали
    /// разные снимки и писали их в произвольном порядке — на диске мог остаться
    /// СТАРЫЙ снимок, и новое событие исчезало. Порядок теперь обратный:
    /// сначала io-лок, потом снимок.
    io: std::sync::Mutex<()>,
    /// Файл очереди есть, но прочитать его не удалось (права, EIO).
    ///
    /// ⛔ В таком состоянии писать нельзя: пустая очередь в памяти затрёт
    /// настоящую на диске — чинимая ошибка станет необратимой.
    degraded: std::sync::atomic::AtomicBool,
    /// Сколько записей выброшено по возрасту или потолку. ⛔ Раньше это уходило
    /// только в `warn!`: оператор видел здоровый `/api/status`, пока живой
    /// приёмник терял часть исходов из-за backlog'а мёртвого соседа.
    dropped: std::sync::atomic::AtomicU64,
    /// Потолок записей. Поле, а не только константа: тесту переполнения не
    /// нужно записывать `OUTBOX_MAX_ENTRIES + 1` событий.
    max_entries: usize,
    /// Последняя запись на диск провалилась: события живут только в памяти.
    /// ⛔ Раньше это уходило лишь в `tracing::warn` — оператор смотрел на
    /// здоровый `/api/status`, пока недоставленная очередь не переживала
    /// рестарт демона.
    persist_error: std::sync::Mutex<Option<String>>,
}

/// Исход `append`: id записи и честный ответ, легла ли она на диск.
#[derive(Debug, Clone)]
pub struct AppendOutcome {
    pub id: String,
    /// `false` — событие живёт только в памяти: рестарт его потеряет.
    pub durable: bool,
}

/// Состояние durable-очереди для `/api/status` и `/api/webhooks`.
#[derive(Debug, Clone, serde::Serialize)]
pub struct OutboxDurability {
    pub pending: usize,
    /// Всё, что в очереди, лежит на диске.
    pub durable: bool,
    /// Файл очереди есть, но не читается — в память её не перезаписать.
    pub degraded: bool,
    pub last_error: Option<String>,
    /// Сколько записей выброшено по возрасту/TTL или потолку за жизнь процесса.
    /// Видно в `/api/status` и `/api/webhooks` — потеря не должна быть немой.
    pub dropped: u64,
}

impl WebhookOutbox {
    /// Открыть очередь в `state_dir`. Битый или отсутствующий файл — пустая
    /// очередь: потерять события из-за одной строки хуже, чем начать заново.
    pub fn load(state_dir: &str) -> Self {
        // Пустой `state_dir` — очередь только в памяти (юнит-тесты и `State::default`).
        let path = if state_dir.is_empty() {
            PathBuf::new()
        } else {
            Path::new(state_dir).join(OUTBOX_FILE)
        };
        let mut entries = Vec::new();
        let mut degraded = false;
        // ⛔ `.ok()` склеивал «файла ещё нет» и «файл есть, но не читается»
        // (права после смены uid, EIO): во втором случае очередь в памяти
        // пустая, и первый же persist() затирал накопленные события.
        // ⛔ `read_to_string` на не-UTF-8 мусоре отдаёт `InvalidData` и уводил
        // файл в «не читается» → `degraded` навсегда: новые события жили в
        // памяти, пока файл не уберут руками, хотя это тот же битый файл, что
        // и любой другой. Читаем байты и разбираем `from_slice`.
        let read = std::fs::read(&path);
        let file_exists = read.is_ok();
        if let Err(error) = &read {
            if error.kind() != std::io::ErrorKind::NotFound {
                degraded = true;
                tracing::error!(
                    event = "webhook.outbox.unreadable",
                    path = %path.display(),
                    %error,
                    "очередь вебхуков не читается: запись на диск заблокирована, чтобы не затереть файл"
                );
            }
        }
        if let Ok(bytes) = read {
            if bytes.iter().all(u8::is_ascii_whitespace) {
                // Пустой файл — не «битый»: очередь просто ничего не накопила.
            } else if let Ok(envelope) = serde_json::from_slice::<Envelope>(&bytes) {
                entries = envelope.entries;
            } else {
                // ⛔ Битый файл раньше превращался в пустую очередь, а
                // `prune()` СРАЗУ перезаписывал его пустым конвертом: все
                // недоставленные вебхуки терялись навсегда. Откладываем копию
                // в сторону и говорим об этом — файл остаётся для разбора.
                let quarantine = path.with_extension(format!("json.corrupt-{}", unix_now()));
                match std::fs::rename(&path, &quarantine) {
                    Ok(()) => tracing::error!(
                        event = "webhook.outbox.corrupt",
                        path = %quarantine.display(),
                        "очередь вебхуков не разобралась: файл отложен, а не затёрт"
                    ),
                    Err(error) => {
                        // ⛔ Здесь защита раньше НЕ включалась: лог писался, а
                        // `degraded` оставался false. `persist()` смотрит
                        // только на него, поэтому первый же `append` (любой
                        // терминальный исход) переписывал битый файл пустым
                        // конвертом — недосланные события терялись навсегда,
                        // хотя карантин задуман именно чтобы этого не было.
                        // Неразобранный-и-неотложенный файл — тот же случай,
                        // что нечитаемый: писать поверх нельзя.
                        degraded = true;
                        tracing::error!(
                            event = "webhook.outbox.corrupt_unmoved",
                            path = %path.display(),
                            %error,
                            "очередь вебхуков не разобралась и не отложилась: запись на диск заблокирована"
                        );
                    }
                }
            }
        }
        if file_exists {
            // ⛔ Права существующего файла никто не проверял: файл от старой
            // версии с 0644 читался и жил дальше, а в URL вебхука обычно лежит
            // токен. Новый tmp пишется 0600, но перезапись на тихой очереди
            // может не случиться неделями.
            tighten_mode(&path);
        }
        let outbox = Self {
            path,
            entries: std::sync::Mutex::new(entries),
            io: std::sync::Mutex::new(()),
            degraded: std::sync::atomic::AtomicBool::new(degraded),
            dropped: std::sync::atomic::AtomicU64::new(0),
            max_entries: OUTBOX_MAX_ENTRIES,
            persist_error: std::sync::Mutex::new(None),
        };
        outbox.prune();
        outbox
    }

    /// Поставить событие в очередь. Возвращает id для `mark_done`.
    /// ⛔ Возвращал только id: движок не мог узнать, что запись на диск
    /// провалилась, и считал событие сохранённым. Теперь исход называется.
    pub fn append(&self, url: &str, body: &str, attempts: u32) -> AppendOutcome {
        let id = uuid::Uuid::new_v4().to_string();
        {
            let mut entries = self.entries.lock().unwrap_or_else(|p| p.into_inner());
            entries.push(OutboxEntry {
                id: id.clone(),
                url: url.to_owned(),
                body: body.to_owned(),
                attempts,
                created_at: unix_now(),
            });
        }
        self.prune();
        self.persist();
        AppendOutcome {
            id,
            durable: self.durability().durable,
        }
    }

    /// Событие доставлено — вычеркнуть.
    pub fn mark_done(&self, id: &str) {
        {
            let mut entries = self.entries.lock().unwrap_or_else(|p| p.into_inner());
            let before = entries.len();
            entries.retain(|entry| entry.id != id);
            if entries.len() == before {
                return;
            }
        }
        self.persist();
    }

    /// Что осталось доставить (снимок для повтора при старте).
    /// Что видно оператору: сколько ждёт и лежит ли это на диске.
    pub fn durability(&self) -> OutboxDurability {
        let pending = self.entries.lock().unwrap_or_else(|p| p.into_inner()).len();
        let last_error = self
            .persist_error
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let degraded = self.degraded.load(std::sync::atomic::Ordering::Relaxed);
        OutboxDurability {
            pending,
            // Пустой `path` — очередь «только в памяти» (юнит-тесты и
            // `State::default`): там хранить и некуда, и это не ошибка.
            durable: self.path.as_os_str().is_empty() || (last_error.is_none() && !degraded),
            degraded,
            last_error,
            dropped: self.dropped.load(std::sync::atomic::Ordering::Relaxed),
        }
    }

    pub fn pending(&self) -> Vec<OutboxEntry> {
        // ⛔ TTL применялся только на `load` и в `append`: очередь, простоявшая
        // без новых исходов больше недели, отдавала свипу протухшие события как
        // живые.
        self.prune();
        self.entries
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// Дописать очередь, даже если прошлая запись провалилась.
    ///
    /// ⛔ Событие, не легшее на диск, жило только в памяти до следующего
    /// изменения очереди: диск давно исправен, приёмник лежит, новых исходов
    /// нет, а рестарт теряет всё. Свип зовёт это, когда `last_error` есть.
    pub fn flush(&self) -> bool {
        self.persist();
        self.durability().durable
    }

    pub fn len(&self) -> usize {
        self.entries.lock().unwrap_or_else(|p| p.into_inner()).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Убрать протухшее и лишнее. Старое событие всё равно уже ничего не значит
    /// для подписчика, а очередь не должна расти без предела.
    fn prune(&self) {
        let now = unix_now();
        let mut entries = self.entries.lock().unwrap_or_else(|p| p.into_inner());
        let before = entries.len();
        // TTL — свойство самой записи: протухшее выбрасываем у любого адресата.
        entries.retain(|entry| now.saturating_sub(entry.created_at) < OUTBOX_MAX_AGE_SECONDS);
        // ⛔ Потолок применялся ко ВСЕМУ вектору и вытеснял старейшие записи
        // без разбора: backlog мёртвого приёмника выбрасывал ещё не доставленные
        // события ЖИВОГО, хотя «durable-очередь» обещала доставку. При
        // переполнении вытесняем старейшую запись того адресата, у которого
        // записей больше — то есть платит тот, кто накопил.
        let mut evicted = 0usize;
        while entries.len() > self.max_entries {
            let mut counts: std::collections::HashMap<&str, usize> =
                std::collections::HashMap::new();
            for entry in entries.iter() {
                *counts.entry(entry.url.as_str()).or_default() += 1;
            }
            let worst = counts
                .iter()
                .max_by_key(|(_url, count)| *count)
                .map(|(url, _)| (*url).to_owned());
            drop(counts);
            let Some(worst) = worst else { break };
            // Вектор хранится в порядке поступления: первая запись адресата —
            // самая старая.
            if let Some(index) = entries.iter().position(|entry| entry.url == worst) {
                entries.remove(index);
                evicted += 1;
            } else {
                break;
            }
        }
        let changed = entries.len() != before;
        if changed {
            // ⛔ Раньше это уходило только в `warn!`: оператор видел здоровый
            // `/api/status`, пока живой приёмник терял часть исходов из-за
            // backlog'а мёртвого соседа.
            self.dropped.fetch_add(
                (before - entries.len()) as u64,
                std::sync::atomic::Ordering::Relaxed,
            );
            tracing::warn!(
                event = "webhook.outbox.pruned",
                dropped = before - entries.len(),
                evicted_over_cap = evicted,
                cap = self.max_entries,
                ttl_days = OUTBOX_MAX_AGE_SECONDS / 86_400,
                "webhook-очередь: выброшено {} записей (возраст > {} сут или больше {} записей у адресата)",
                before - entries.len(),
                OUTBOX_MAX_AGE_SECONDS / 86_400,
                self.max_entries
            );
        }
        drop(entries);
        // ⛔ `persist()` вызывался всегда, даже когда ничего не протухло: на
        // старте файл перезаписывался без нужды, а при недоступном на запись
        // state_dir это давало ложные ошибки.
        if changed {
            self.persist();
        }
    }

    /// Переписать файл целиком: tmp + fsync + rename. Ошибка записи не валит
    /// движок — событие всё равно уйдёт в этой жизни процесса.
    fn persist(&self) {
        if self.degraded.load(std::sync::atomic::Ordering::Relaxed) {
            // Файл на диске есть и не читается — писать поверх нельзя.
            return;
        }
        // ⛔ Сначала io-лок, потом снимок: иначе сериализация записи не
        // гарантирует порядок снимков и на диск может лечь старый.
        let _io = match self.io.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        let entries = match self.entries.lock() {
            Ok(guard) => guard.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        };
        let body = match serde_json::to_vec(&Envelope { entries }) {
            Ok(body) => body,
            Err(error) => {
                tracing::warn!("webhook-очередь: не сериализуется: {error}");
                return;
            }
        };
        if self.path.as_os_str().is_empty() {
            return;
        }
        if let Some(parent) = self.path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        // ⛔ Имя `.tmp` было одно на всех: два параллельных `persist()` (или
        // оставшийся после жёсткого рестарта файл) писали в один и тот же
        // временный файл. Плюс после `rename` каталог не синхронизировался —
        // при потере питания связь каталога могла не сохраниться.
        let tmp = self.path.with_extension(format!(
            "json.tmp-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        // ⛔ `std::fs::write` создаёт файл с 0644 и umask: в очереди лежит URL
        // вебхука, а в нём часто и токен (Slack, Discord, Telegram bot). Пишем
        // 0600 — как web_auth.json.
        let written = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)
            .and_then(|mut file| {
                use std::io::Write as _;
                file.write_all(&body)?;
                file.sync_all()
            })
            .and_then(|()| std::fs::rename(&tmp, &self.path))
            .and_then(|()| {
                if let Some(parent) = self.path.parent() {
                    std::fs::File::open(parent).and_then(|dir| dir.sync_all())
                } else {
                    Ok(())
                }
            });
        let mut slot = self.persist_error.lock().unwrap_or_else(|p| p.into_inner());
        match written {
            Ok(()) => *slot = None,
            Err(error) => {
                let _ = std::fs::remove_file(&tmp);
                tracing::warn!(
                    event = "webhook.outbox.persist_failed",
                    path = %self.path.display(),
                    %error,
                    "webhook-очередь: не записалась — события живут только в памяти"
                );
                *slot = Some(format!("{error}"));
            }
        }
    }
}

/// Привести права существующего файла очереди к 0600.
///
/// ⛔ Новый tmp всегда пишется 0600, но файл, оставшийся от версии, которая
/// писала 0644, никто не проверял: в очереди лежит URL вебхука, а в нём часто
/// и токен (Slack, Discord, Telegram bot).
fn tighten_mode(path: &Path) {
    let Ok(metadata) = std::fs::metadata(path) else {
        return;
    };
    let mode = std::os::unix::fs::PermissionsExt::mode(&metadata.permissions()) & 0o777;
    if mode & 0o077 == 0 {
        return;
    }
    let mut permissions = metadata.permissions();
    permissions.set_mode(0o600);
    match std::fs::set_permissions(path, permissions) {
        Ok(()) => tracing::warn!(
            event = "webhook.outbox.mode_tightened",
            path = %path.display(),
            was = %format!("{mode:o}"),
            "права файла очереди были шире 0600 — приведены к 0600"
        ),
        Err(error) => tracing::warn!(
            event = "webhook.outbox.mode_too_wide",
            path = %path.display(),
            was = %format!("{mode:o}"),
            %error,
            "права файла очереди шире 0600, а привести их не удалось"
        ),
    }
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    /// ⛔ Сбой записи на диск уходил только в журнал: `/api/status` выглядел
    /// здоровым, пока очередь не переживала рестарт. Теперь это видно.
    #[test]
    fn write_failure_is_visible_in_durability() {
        // `/proc` не даёт создать каталог — запись обязана провалиться.
        let outbox = WebhookOutbox::load("/proc/slskrd-unwritable-state");
        assert_eq!(outbox.durability().pending, 0);
        let appended = outbox.append("http://127.0.0.1:1/hook", "{}", 1);
        assert!(
            !appended.durable,
            "append обязан признать, что записи не было"
        );
        let state = outbox.durability();
        assert_eq!(state.pending, 1, "событие осталось в памяти");
        assert!(
            !state.durable,
            "очередь не на диске — и это должно быть видно"
        );
        assert!(state.last_error.is_some(), "причина обязана быть названа");
    }

    use super::*;

    fn dir(tag: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("outbox-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn an_undelivered_event_survives_a_restart() {
        let dir = dir("restart");
        let outbox = WebhookOutbox::load(dir.to_str().unwrap());
        let appended = outbox.append("http://127.0.0.1:9/hook", "{\"event\":1}", 3);
        let id = appended.id.clone();
        assert!(
            appended.durable,
            "запись в рабочий каталог обязана лечь на диск"
        );
        assert_eq!(outbox.len(), 1);

        // «Рестарт»: новый объект читает тот же файл.
        let reopened = WebhookOutbox::load(dir.to_str().unwrap());
        let pending = reopened.pending();
        assert_eq!(pending.len(), 1, "событие обязано пережить рестарт");
        assert_eq!(pending[0].id, id);
        assert_eq!(pending[0].body, "{\"event\":1}");
        assert_eq!(pending[0].attempts, 3);

        reopened.mark_done(&id);
        assert!(
            WebhookOutbox::load(dir.to_str().unwrap()).is_empty(),
            "доставленное вычёркивается на диске"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn stale_entries_are_dropped_on_load() {
        let dir = dir("stale");
        let outbox = WebhookOutbox::load(dir.to_str().unwrap());
        outbox.append("http://x/hook", "{}", 1);
        // Состарим запись на восемь суток прямо в файле.
        let path = dir.join(OUTBOX_FILE);
        let mut envelope: Envelope =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        envelope.entries[0].created_at -= OUTBOX_MAX_AGE_SECONDS + 60;
        std::fs::write(&path, serde_json::to_vec(&envelope).unwrap()).unwrap();

        let reopened = WebhookOutbox::load(dir.to_str().unwrap());
        assert!(
            reopened.is_empty(),
            "протухшее событие не должно воскресать после рестарта"
        );
        assert_eq!(
            reopened.durability().dropped,
            1,
            "выброс обязан быть виден, а не только в журнале"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_broken_file_does_not_take_the_daemon_down() {
        let dir = dir("broken");
        std::fs::write(dir.join(OUTBOX_FILE), b"{not json").unwrap();
        let outbox = WebhookOutbox::load(dir.to_str().unwrap());
        assert!(
            outbox.is_empty(),
            "битый файл — пустая очередь, а не паника"
        );
        outbox.append("http://x/hook", "{}", 1);
        assert_eq!(outbox.len(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// ⛔ Карантин битого файла может провалиться (ENOSPC, ro-том, права).
    /// В этой ветке защита раньше не включалась, и первый `append` затирал
    /// недосланные события пустым конвертом.
    #[test]
    fn a_corrupt_file_that_cannot_be_quarantined_is_not_overwritten() {
        let dir = dir("corrupt-unmovable");
        let path = dir.join(OUTBOX_FILE);
        let original: &[u8] = b"{not json";
        std::fs::write(&path, original).unwrap();
        // Карантин пишется рядом с файлом: занятое имя заставляет `rename`
        // провалиться так же, как ENOSPC или ro-том, но не зависит от прав
        // процесса — тест идёт и под root, и в CI.
        let now = unix_now();
        for offset in 0..8 {
            let candidate = path.with_extension(format!("json.corrupt-{}", now + offset));
            std::fs::create_dir_all(&candidate).unwrap();
        }
        if now > 0 {
            std::fs::create_dir_all(path.with_extension(format!("json.corrupt-{}", now - 1)))
                .unwrap();
        }

        let outbox = WebhookOutbox::load(dir.to_str().unwrap());
        assert!(
            outbox.durability().degraded,
            "неотложенный битый файл обязан заблокировать запись"
        );
        outbox.append("http://127.0.0.1:9/hook", "{\"event\":2}", 1);
        assert_eq!(
            std::fs::read(&path).unwrap(),
            original,
            "битый файл не должен затираться первым append"
        );
        let state = outbox.durability();
        assert!(
            !state.durable,
            "очередь не на диске — это должно быть видно"
        );
        assert_eq!(state.pending, 1, "событие живёт в памяти");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// ⛔ Не-UTF-8 мусор уводил файл в «не читается» и запирал запись
    /// навсегда: это тот же битый файл, что и любой другой, — в карантин.
    #[test]
    fn non_utf8_garbage_is_quarantined_not_a_permanent_write_block() {
        let dir = dir("non-utf8");
        let path = dir.join(OUTBOX_FILE);
        std::fs::write(&path, [0x7b, 0xff, 0xfe, 0x00]).unwrap();
        let outbox = WebhookOutbox::load(dir.to_str().unwrap());
        assert!(
            !outbox.durability().degraded,
            "не-UTF-8 — битый файл, а не нечитаемый: запись не должна запираться"
        );
        assert!(outbox.is_empty(), "битый файл — пустая очередь");
        assert!(!path.exists(), "файл отложен в сторону, а не затёрт");
        let appended = outbox.append("http://127.0.0.1:9/hook", "{}", 1);
        assert!(appended.durable, "после карантина запись обязана работать");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// ⛔ Провалившаяся запись не повторялась: событие жило в памяти до
    /// следующего изменения очереди. `flush()` — та повторная попытка.
    #[test]
    fn flush_writes_the_queue_again_without_new_events() {
        let dir = dir("flush");
        let outbox = WebhookOutbox::load(dir.to_str().unwrap());
        outbox.append("http://127.0.0.1:9/hook", "{\"event\":3}", 2);
        let path = dir.join(OUTBOX_FILE);
        // Событие не легло на диск — свип обязан дописать очередь.
        std::fs::write(&path, b"").unwrap();
        assert!(outbox.flush(), "flush обязан вернуть durable");
        let reopened = WebhookOutbox::load(dir.to_str().unwrap());
        assert_eq!(reopened.len(), 1, "очередь перечитывается после flush");
        assert_eq!(reopened.pending()[0].body, "{\"event\":3}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// ⛔ Права существующего файла никто не проверял: очередь с URL и токеном
    /// оставалась world-readable, пока её не перепишут.
    #[test]
    fn a_legacy_readable_queue_file_is_narrowed_to_0600() {
        use std::os::unix::fs::PermissionsExt;
        let dir = dir("mode");
        let path = dir.join(OUTBOX_FILE);
        std::fs::write(&path, b"{\"entries\":[]}").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let outbox = WebhookOutbox::load(dir.to_str().unwrap());
        assert!(!outbox.durability().degraded);
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o600,
            "права файла очереди обязаны стать 0600, получено {mode:o}"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// ⛔ Потолок применялся ко всему вектору: backlog мёртвого приёмника
    /// выбрасывал ещё не доставленные события живого.
    #[test]
    fn the_cap_evicts_the_receiver_that_hoarded_events() {
        let dir = dir("cap-fair");
        let mut outbox = WebhookOutbox::load(dir.to_str().unwrap());
        // Потолок ниже константы: 5001 запись в тесте — это 5001 перезапись файла.
        outbox.max_entries = 4;
        // Событие живого приёмника — САМОЕ СТАРОЕ в очереди: глобальный
        // «выбросить старейшие» снимает именно его, а честный потолок — запись
        // того, кто накопил.
        outbox.append("http://live/hook", "{\"n\":\"a\"}", 1);
        for index in 0..3 {
            outbox.append("http://dead/hook", &format!("{{\"n\":{index}}}"), 1);
        }
        outbox.append("http://live/hook", "{\"n\":\"b\"}", 1);

        let urls: Vec<String> = outbox
            .pending()
            .iter()
            .map(|entry| entry.url.clone())
            .collect();
        assert_eq!(
            urls.iter().filter(|url| *url == "http://live/hook").count(),
            2,
            "живой приёмник обязан сохранить свои события: {urls:?}"
        );
        assert_eq!(
            urls.iter().filter(|url| *url == "http://dead/hook").count(),
            2,
            "вытеснять должен тот, кто накопил: {urls:?}"
        );
        assert_eq!(
            outbox.durability().dropped,
            1,
            "выброс обязан быть посчитан"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
