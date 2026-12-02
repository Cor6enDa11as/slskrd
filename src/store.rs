use std::path::{Path, PathBuf};

use crate::state::DownloadRecord;

/// Хранилище истории загрузок: плоский JSON-файл рядом с состоянием.
///
/// Пишем атомарно (временный файл + rename), чтобы падение демона не оставило
/// полу-записанный файл. Формат намеренно простой: история — это десятки
/// записей, база данных здесь была бы лишним весом.
#[derive(Clone)]
pub struct Store {
    path: PathBuf,
    pending_path: PathBuf,
}

impl Store {
    pub fn new(state_dir: &Path) -> Self {
        Self {
            path: state_dir.join("downloads.json"),
            pending_path: state_dir.join("pending.json"),
        }
    }

    pub fn load(&self) -> Vec<DownloadRecord> {
        let Ok(text) = std::fs::read_to_string(&self.path) else {
            return Vec::new();
        };
        // Основной формат — массив. Старый формат с обёрткой тоже читаем:
        // иначе история, записанная прежней сборкой, молча пропадала.
        if let Ok(records) = serde_json::from_str::<Vec<DownloadRecord>>(&text) {
            return records;
        }
        #[derive(serde::Deserialize)]
        struct Snapshot {
            downloads: Vec<DownloadRecord>,
        }
        serde_json::from_str::<Snapshot>(&text)
            .map(|snapshot| snapshot.downloads)
            .unwrap_or_default()
    }

    /// Снимок текущего состояния загрузок + очередь ожидания.
    ///
    /// ⛔ Очередь (`pending`) жила только в памяти: любой рестарт — и десять
    /// поставленных загрузок пропадали. Теперь она рядом с историей.
    pub fn save_state(&self, state: &crate::state::State) {
        let records = state.downloads();
        self.save(&records);
        self.save_pending(&state.pending_snapshot());
    }

    /// Прочитать сохранённую очередь (пусто, если файла нет или он битый).
    pub fn load_pending(&self) -> Vec<(String, String, String, u64)> {
        let Ok(text) = std::fs::read_to_string(&self.pending_path) else {
            return Vec::new();
        };
        serde_json::from_str(&text).unwrap_or_default()
    }

    fn save_pending(&self, pending: &[(String, String, String, u64)]) {
        let Ok(text) = serde_json::to_string(pending) else {
            return;
        };
        let tmp = self.pending_path.with_extension("json.tmp");
        if std::fs::write(&tmp, text).is_ok() {
            let _ = std::fs::rename(&tmp, &self.pending_path);
        }
    }

    pub fn save(&self, records: &[DownloadRecord]) {
        if let Some(parent) = self.path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let tmp = self.path.with_extension("json.tmp");
        let Ok(text) = serde_json::to_string(records) else {
            return;
        };
        if std::fs::write(&tmp, text).is_ok() {
            let _ = std::fs::rename(&tmp, &self.path);
        }
    }
}
