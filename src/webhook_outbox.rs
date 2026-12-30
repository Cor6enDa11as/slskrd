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
    /// Сколько попыток потрачено в этой жизни файла.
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
        let read = std::fs::read_to_string(&path);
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
        if let Ok(text) = read {
            if text.trim().is_empty() {
                // Пустой файл — не «битый»: очередь просто ничего не накопила.
            } else if serde_json::from_str::<Envelope>(&text).is_ok() {
                entries = parse_outbox(&text);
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
                    Err(error) => tracing::error!(
                        event = "webhook.outbox.corrupt_unmoved",
                        path = %path.display(),
                        %error,
                        "очередь вебхуков не разобралась и не отложилась"
                    ),
                }
            }
        }
        let outbox = Self {
            path,
            entries: std::sync::Mutex::new(entries),
            io: std::sync::Mutex::new(()),
            degraded: std::sync::atomic::AtomicBool::new(degraded),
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
        }
    }

    pub fn pending(&self) -> Vec<OutboxEntry> {
        self.entries
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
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
        entries.retain(|entry| now.saturating_sub(entry.created_at) < OUTBOX_MAX_AGE_SECONDS);
        if entries.len() > OUTBOX_MAX_ENTRIES {
            let excess = entries.len() - OUTBOX_MAX_ENTRIES;
            entries.drain(..excess);
        }
        let changed = entries.len() != before;
        if entries.len() != before {
            tracing::warn!(
                "webhook-очередь: выброшено {} записей (возраст > {} сут или больше {} записей)",
                before - entries.len(),
                OUTBOX_MAX_AGE_SECONDS / 86_400,
                OUTBOX_MAX_ENTRIES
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

        assert!(
            WebhookOutbox::load(dir.to_str().unwrap()).is_empty(),
            "протухшее событие не должно воскресать после рестарта"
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
}
