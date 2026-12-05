use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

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
    // Clones share both temporary filenames, so they must share this lock too.
    save_mutex: Arc<Mutex<()>>,
}

impl Store {
    pub fn new(state_dir: &Path) -> Self {
        Self {
            path: state_dir.join("downloads.json"),
            pending_path: state_dir.join("pending.json"),
            save_mutex: Arc::new(Mutex::new(())),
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
        // Lock BEFORE capturing state: an older snapshot must never overwrite
        // a newer save that finished while this caller was waiting for I/O.
        let guard = self.save_mutex.lock().unwrap_or_else(|p| p.into_inner());
        let (mut records, pending) = state.persistence_snapshot();
        records.sort_by(|a, b| a.id.cmp(&b.id));
        self.save_records(&records, &guard);
        self.save_pending(&pending, &guard);
    }

    /// Прочитать сохранённую очередь (пусто, если файла нет или он битый).
    pub fn load_pending(&self) -> Vec<(String, String, String, u64)> {
        let Ok(text) = std::fs::read_to_string(&self.pending_path) else {
            return Vec::new();
        };
        serde_json::from_str(&text).unwrap_or_default()
    }

    // The guard makes the locking requirement explicit without re-locking
    // the non-reentrant mutex when called by save_state.
    fn save_pending(
        &self,
        pending: &[(String, String, String, u64)],
        _guard: &MutexGuard<'_, ()>,
    ) {
        let Ok(text) = serde_json::to_string(pending) else {
            return;
        };
        let tmp = self.pending_path.with_extension("json.tmp");
        if std::fs::write(&tmp, text).is_ok() {
            let _ = std::fs::rename(&tmp, &self.pending_path);
        }
    }

    pub fn save(&self, records: &[DownloadRecord]) {
        let guard = self.save_mutex.lock().unwrap_or_else(|p| p.into_inner());
        self.save_records(records, &guard);
    }

    fn save_records(&self, records: &[DownloadRecord], _guard: &MutexGuard<'_, ()>) {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::State;
    use std::sync::mpsc;
    use std::time::Duration;

    fn store() -> Store {
        Store::new(&std::env::temp_dir().join(format!(
            "slskrd-store-lock-{}",
            uuid::Uuid::new_v4()
        )))
    }

    #[test]
    fn clones_share_the_save_mutex() {
        let store = store();
        let clone = store.clone();
        assert!(Arc::ptr_eq(&store.save_mutex, &clone.save_mutex));
        let _guard = store.save_mutex.lock().unwrap();
        assert!(matches!(
            clone.save_mutex.try_lock(),
            Err(std::sync::TryLockError::WouldBlock)
        ));
    }

    #[test]
    fn public_save_waits_for_the_shared_mutex() {
        let store = store();
        let clone = store.clone();
        let guard = store.save_mutex.lock().unwrap();
        let (started_tx, started_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            clone.save(&[]);
            done_tx.send(()).unwrap();
        });
        started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let blocked = done_rx.recv_timeout(Duration::from_millis(100)).is_err();
        let no_file = !store.path.exists();
        drop(guard);
        done_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        worker.join().unwrap();
        assert!(blocked, "public save bypassed the shared mutex");
        assert!(no_file, "save wrote while another clone held the mutex");
        assert_eq!(std::fs::read_to_string(&store.path).unwrap(), "[]");
        std::fs::remove_dir_all(store.path.parent().unwrap()).unwrap();
    }

    #[test]
    fn save_state_captures_state_after_acquiring_the_save_mutex() {
        let store = store();
        let clone = store.clone();
        let state = Arc::new(State::default());
        let worker_state = state.clone();
        let guard = store.save_mutex.lock().unwrap();
        let (started_tx, started_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            clone.save_state(&worker_state);
            done_tx.send(()).unwrap();
        });
        started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let blocked = done_rx.recv_timeout(Duration::from_millis(100)).is_err();
        let no_files = !store.path.exists() && !store.pending_path.exists();
        state.begin_or_reuse("latest".to_owned(), "peer", "latest.flac", 42);
        state.push_pending(
            "latest".to_owned(),
            "peer".to_owned(),
            "latest.flac".to_owned(),
            42,
        );
        drop(guard);
        done_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        worker.join().unwrap();
        assert!(blocked, "save_state bypassed the shared mutex");
        assert!(no_files, "save_state wrote before acquiring the mutex");
        assert_eq!(store.load()[0].id, "latest");
        assert_eq!(store.load_pending()[0].0, "latest");
        std::fs::remove_dir_all(store.path.parent().unwrap()).unwrap();
    }

    #[test]
    fn save_recovers_a_poisoned_mutex() {
        let store = store();
        let clone = store.clone();
        assert!(std::thread::spawn(move || {
            let _guard = clone.save_mutex.lock().unwrap();
            panic!("poison the save mutex");
        })
        .join()
        .is_err());
        store.save(&[]);
        store.save_state(&State::default());
        assert_eq!(std::fs::read_to_string(&store.path).unwrap(), "[]");
        assert_eq!(std::fs::read_to_string(&store.pending_path).unwrap(), "[]");
        std::fs::remove_dir_all(store.path.parent().unwrap()).unwrap();
    }
}
