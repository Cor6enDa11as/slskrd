//! Журнал событий процесса в форме slskd (`GET /api/v0/events`).
//!
//! slskd хранит `EventRecord` в SQLite и отдаёт страницу записей вместе с
//! заголовком `X-Total-Count` (`src/slskd/Events/API/EventsController.cs`).
//! Нам база не нужна: журнал живёт в памяти и ограничен кольцом, потому что
//! единственный потребитель — агент, который читает хвост событий, а не архив
//! за всё время.
//!
//! Форма записи — ровно как у slskd (`src/slskd/Events/Types/EventRecord.cs`):
//!
//! ```json
//! {"timestamp":"2026-12-26T10:11:12.345Z","type":"DownloadFileComplete",
//!  "data":"{\"username\":\"peer\",\"filename\":\"a.flac\"}","id":"…"}
//! ```
//!
//! `data` — СТРОКА с JSON, а не вложенный объект: slskd сериализует тело
//! события в `JsonNode` и кладёт `ToJsonString()` в строковое поле. Клиенты
//! (`slskd_api`, aurral) разбирают её вторым `json.loads`, поэтому объект
//! здесь сломал бы совместимость.
//!
//! Журнал один на процесс (как `EventService`-синглтон в slskd): так его видят
//! и движок, и HTTP, и тестовые обвязки, которые собирают `Engine` литералом.

use serde::Serialize;
use serde_json::Value;
use std::collections::VecDeque;
use std::sync::Mutex;
use tokio::sync::broadcast;

/// Потолок журнала. 1000 записей — это несколько суток обычной работы (запись
/// на файл и на разрыв сессии) при памяти порядка сотен килобайт; при
/// переполнении вытесняется самая старая запись.
pub const EVENT_LOG_CAPACITY: usize = 1000;

/// Ёмкость широковещательного канала живого потока (`GET /api/events/stream`).
/// 256 записей покрывают всплеск при массовом завершении файлов; подписчик,
/// отставший сильнее, получает `Lagged` и продолжает с хвоста, а не рвётся.
pub const EVENT_STREAM_CAPACITY: usize = 256;

/// Одна запись журнала. Поля и их порядок — как у `EventRecord` в slskd.
#[derive(Debug, Clone, Serialize)]
pub struct EventRecord {
    /// RFC3339 в UTC (`2026-12-26T10:11:12.345Z`).
    pub timestamp: String,
    /// Имя типа события из `EventType` (`DownloadFileComplete`, …).
    #[serde(rename = "type")]
    pub event_type: String,
    /// Тело события, сериализованное в JSON-СТРОКУ (как `JsonNode.ToJsonString()`).
    pub data: String,
    /// UUID записи.
    pub id: String,
}

impl EventRecord {
    /// Собрать запись: время и id проставляются здесь, чтобы все точки
    /// публикации не повторяли одно и то же.
    ///
    /// Из тела вырезаются служебные поля (`id`, `timestamp`, `type`, `data`) —
    /// slskd делает то же самое в `EventRecord.From<T>()`, иначе клиент видит
    /// их дважды: в конверте и внутри `data`.
    pub fn new(event_type: impl Into<String>, data: Value) -> Self {
        let data = match data {
            Value::Object(mut object) => {
                for reserved in ["id", "timestamp", "type", "data"] {
                    object.remove(reserved);
                }
                Value::Object(object)
            }
            other => other,
        };
        Self {
            timestamp: now_rfc3339(),
            event_type: event_type.into(),
            data: data.to_string(),
            id: uuid::Uuid::new_v4().to_string(),
        }
    }
}

/// Кольцевой журнал с жёстким потолком и широковещательным каналом для
/// живого потока (`GET /api/events/stream`).
pub struct EventLog {
    capacity: usize,
    records: Mutex<VecDeque<EventRecord>>,
    /// Публикация в живой поток. Подписчиков может не быть — `send` тогда
    /// возвращает ошибку, и это НЕ ошибка: журнал живёт и без слушателей.
    sender: broadcast::Sender<EventRecord>,
}

impl EventLog {
    pub fn new(capacity: usize) -> Self {
        let (sender, _) = broadcast::channel(EVENT_STREAM_CAPACITY);
        Self {
            capacity: capacity.max(1),
            records: Mutex::new(VecDeque::new()),
            sender,
        }
    }

    /// Добавить запись. При переполнении вытесняется самая старая — журнал
    /// не растёт, даже если события идут непрерывно.
    ///
    /// Запись сначала попадает в кольцо, потом в канал: подписчик, пришедший
    /// с `since`, видит её в журнале, а живой — в канале. Обратный порядок
    /// оставлял бы окно, в котором событие уже ушло в поток, но ещё не легло
    /// в кольцо.
    ///
    /// ⛔ Публикация идёт ПОД блокировкой. Раньше `drop(records)` стоял перед
    /// `send`, и два конкурентных `push` могли лечь в кольцо как [A, B], а
    /// уйти в канал как B, A — `since(id)` считается по позиции в кольце, и
    /// порядок переставал ему соответствовать: подписчик с `?since=B` не
    /// получал A, а с `?since=A` получал B дважды.
    /// `broadcast::Sender::send` синхронный и не блокирующий — дедлока нет.
    pub fn push(&self, record: EventRecord) {
        let Ok(mut records) = self.records.lock() else {
            // Отравленный lock не должен ронять загрузку: событие теряется,
            // передача продолжается.
            return;
        };
        while records.len() >= self.capacity {
            records.pop_front();
        }
        records.push_back(record.clone());
        // Нет подписчиков — штатная ситуация, ошибку игнорируем.
        let _ = self.sender.send(record);
        drop(records);
    }

    /// Подписка на живой поток. Буфер — [`EVENT_STREAM_CAPACITY`] записей.
    pub fn subscribe(&self) -> broadcast::Receiver<EventRecord> {
        self.sender.subscribe()
    }

    /// Всё, что новее записи с `id`, — для бесшовного переподключения
    /// (`?since=` / `Last-Event-ID`). Если такой записи в кольце уже нет
    /// (вытеснена) или id чужой, отдаём весь журнал: лучше повторить, чем
    /// потерять события в разрыве.
    pub fn since(&self, id: &str) -> Vec<EventRecord> {
        let Ok(records) = self.records.lock() else {
            return Vec::new();
        };
        match records.iter().position(|record| record.id == id) {
            Some(index) => records.iter().skip(index + 1).cloned().collect(),
            None => records.iter().cloned().collect(),
        }
    }

    /// Страница записей: `offset` от начала журнала (самые старые первыми),
    /// `limit` — размер страницы. Оба значения уже проверены хендлером.
    pub fn page(&self, offset: usize, limit: usize) -> Vec<EventRecord> {
        let Ok(records) = self.records.lock() else {
            return Vec::new();
        };
        records.iter().skip(offset).take(limit).cloned().collect()
    }

    /// Страница и общее число ОДНИМ захватом блокировки.
    ///
    /// ⛔ Два отдельных вызова (`page` + `count`) давали разъезд: между ними
    /// `push` успевает добавить или вытеснить записи, и `X-Total-Count`
    /// перестаёт соответствовать отданной странице. Клиент, который листает по
    /// этому заголовку, в такой момент видит «страниц больше нет» или наоборот.
    pub fn page_with_total(&self, offset: usize, limit: usize) -> (Vec<EventRecord>, u64) {
        let Ok(records) = self.records.lock() else {
            return (Vec::new(), 0);
        };
        let total = records.len() as u64;
        let page = records.iter().skip(offset).take(limit).cloned().collect();
        (page, total)
    }

    /// Страница от курсора (`?after=<id>`) и общее число под одной блокировкой.
    ///
    /// ⛔ `offset` поверх вытесняющего кольца — не курсор: каждый `pop_front`
    /// сдвигает все индексы на единицу, поэтому клиент, листающий по `offset`,
    /// пропускает записи на границе страниц (`offset=0..100`, затем три
    /// вытеснения, затем `offset=100` — записи 100..102 не отдаются никогда).
    /// Стабилен только id уже прочитанной записи.
    pub fn page_from(&self, after: Option<&str>, limit: usize) -> (Vec<EventRecord>, u64) {
        let Ok(records) = self.records.lock() else {
            return (Vec::new(), 0);
        };
        let total = records.len() as u64;
        let start = match after {
            Some(id) => records
                .iter()
                .position(|record| record.id == id)
                .map(|index| index + 1)
                // Курсор вытеснен — отдаём всё: лучше повторить, чем молча
                // потерять события в разрыве.
                .unwrap_or(0),
            None => 0,
        };
        let page = records.iter().skip(start).take(limit).cloned().collect();
        (page, total)
    }

    /// Общее число записей (не размер страницы) — уходит в `X-Total-Count`.
    pub fn count(&self) -> u64 {
        self.records
            .lock()
            .map(|records| records.len() as u64)
            .unwrap_or(0)
    }

    /// Очистить журнал. Нужен тестам: журнал один на процесс, и без сброса
    /// проверка «пустой журнал» зависела бы от порядка тестов.
    #[doc(hidden)]
    pub fn clear(&self) {
        if let Ok(mut records) = self.records.lock() {
            records.clear();
        }
    }
}

impl Default for EventLog {
    fn default() -> Self {
        Self::new(EVENT_LOG_CAPACITY)
    }
}

/// Текущее время строкой RFC3339 в UTC.
///
/// `chrono`/`time` в зависимостях нет и новых крейтов не заводим, поэтому
/// календарная дата считается по алгоритму Howard Hinnant (days → civil).
fn now_rfc3339() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let seconds = now.as_secs() as i64;
    let millis = now.subsec_millis();
    let days = seconds.div_euclid(86_400);
    let of_day = seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = of_day / 3_600;
    let minute = (of_day % 3_600) / 60;
    let second = of_day % 60;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

/// Дни от 1970-01-01 → (год, месяц, день). Алгоритм `civil_from_days`.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let year = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32; // [1, 31]
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32; // [1, 12]
    (if month <= 2 { year + 1 } else { year }, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn page_from_uses_a_stable_cursor_instead_of_offset() {
        // Находка ревью: offset поверх вытесняющего кольца пропускает записи —
        // после `pop_front` все индексы сдвигаются, и страница `offset=limit`
        // начинается не там, где кончилась предыдущая.
        let log = EventLog::new(4);
        for index in 0..4 {
            log.push(EventRecord::new("Noop", json!({ "n": index })));
        }
        let (first, total) = log.page_from(None, 2);
        assert_eq!(total, 4);
        assert_eq!(first.len(), 2);

        // Курсор — id последней прочитанной записи; вытеснение ему не мешает.
        let cursor = first[1].id.clone();
        log.push(EventRecord::new("Noop", json!({ "n": 4 }))); // вытеснит n=0
        let (second, _) = log.page_from(Some(&cursor), 2);
        assert_eq!(second.len(), 2, "за курсором должны остаться две записи");
        let next_data: serde_json::Value = serde_json::from_str(&second[0].data).unwrap();
        assert_eq!(
            next_data["n"], 2,
            "курсор ведёт ровно за собой, без пропусков"
        );

        // Вытесненный курсор — отдаём всё: лучше повторить, чем потерять.
        let (all, _) = log.page_from(Some("dead-cursor"), 10);
        assert_eq!(all.len(), 4);
    }

    #[test]
    fn page_and_total_come_from_one_snapshot() {
        // Находка ревью: два отдельных захвата (`page` + `count`) давали
        // разъезд под нагрузкой — X-Total-Count переставал соответствовать
        // отданной странице.
        let log = EventLog::new(3);
        for index in 0..5 {
            log.push(EventRecord::new("Noop", json!({ "n": index })));
        }
        let (page, total) = log.page_with_total(0, 10);
        assert_eq!(total, 3, "общее число — размер кольца, не страницы");
        assert_eq!(page.len(), 3);
        assert_eq!(
            total as usize,
            page.len(),
            "страница и счётчик из одного снимка"
        );

        let (empty, total) = log.page_with_total(99, 10);
        assert!(empty.is_empty());
        assert_eq!(total, 3, "счётчик не зависит от offset");
    }

    #[test]
    fn ring_evicts_the_oldest_record_and_pages_like_slskd() {
        let log = EventLog::new(2);
        for index in 0..3 {
            log.push(EventRecord::new(
                "Noop",
                json!({ "n": index, "timestamp": "must be stripped", "type": "x" }),
            ));
        }
        assert_eq!(log.count(), 2);
        let page = log.page(0, 10);
        assert_eq!(page.len(), 2);
        // Первая запись вытеснена: в data нет служебных полей.
        assert_eq!(page[0].data, json!({ "n": 1 }).to_string());
        assert_eq!(page[1].data, json!({ "n": 2 }).to_string());
        // offset/limit режут журнал, а не размер страницы.
        assert_eq!(log.page(1, 1).len(), 1);
        assert_eq!(log.page(1, 1)[0].data, json!({ "n": 2 }).to_string());
        assert!(log.page(5, 10).is_empty());
    }

    #[test]
    fn since_replays_only_newer_records_and_falls_back_to_whole_ring() {
        let log = EventLog::new(10);
        let mut ids = Vec::new();
        for index in 0..3 {
            let record = EventRecord::new("Noop", json!({ "n": index }));
            ids.push(record.id.clone());
            log.push(record);
        }
        // Всё, что новее второй записи, — только третья.
        let tail = log.since(&ids[1]);
        assert_eq!(tail.len(), 1);
        assert_eq!(tail[0].data, json!({ "n": 2 }).to_string());
        // Последняя запись → пусто: живые события пойдут из канала.
        assert!(log.since(&ids[2]).is_empty());
        // Неизвестный (вытесненный) id — отдаём весь журнал, а не тишину.
        assert_eq!(log.since("unknown-id").len(), 3);
    }

    #[tokio::test]
    async fn stream_subscribers_receive_pushes_and_survive_lagging() {
        let log = EventLog::new(EVENT_LOG_CAPACITY);
        let mut receiver = log.subscribe();
        log.push(EventRecord::new("Noop", json!({ "n": 0 })));
        assert_eq!(
            receiver.recv().await.unwrap().data,
            json!({ "n": 0 }).to_string()
        );

        // Отставший подписчик: пишем больше ёмкости канала, не читая.
        let overflow = EVENT_STREAM_CAPACITY + 10;
        for index in 1..=overflow {
            log.push(EventRecord::new("Noop", json!({ "n": index })));
        }
        // `Lagged` — сигнал «пропусти хвост», а не конец потока: следующее
        // чтение отдаёт самую старую ещё буферизованную запись.
        assert!(matches!(
            receiver.recv().await,
            Err(broadcast::error::RecvError::Lagged(_))
        ));
        let record = receiver.recv().await.unwrap();
        assert_eq!(
            record.data,
            json!({ "n": overflow - EVENT_STREAM_CAPACITY + 1 }).to_string()
        );
    }

    #[test]
    fn records_are_rfc3339_utc_with_slskd_field_names() {
        let record = EventRecord::new("DownloadFileComplete", json!({ "username": "peer" }));
        let value = serde_json::to_value(&record).unwrap();
        assert_eq!(value["type"], "DownloadFileComplete");
        assert!(
            value["data"].is_string(),
            "data — строка с JSON, как в slskd"
        );
        assert_eq!(value["data"], json!({ "username": "peer" }).to_string());
        assert!(value["id"].is_string());
        let timestamp = value["timestamp"].as_str().unwrap();
        assert!(timestamp.ends_with('Z'), "UTC-суффикс: {timestamp}");
        assert_eq!(timestamp.len(), 24, "YYYY-MM-DDTHH:MM:SS.mmmZ: {timestamp}");
    }
}
