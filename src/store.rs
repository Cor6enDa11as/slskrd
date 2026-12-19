use std::collections::BTreeMap;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::state::{DownloadRecord, PeerStats};

type Pending = (String, String, String, u64);

/// One coherent generation of history, queue and peer reputation. Use this API
/// when both are needed.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct Snapshot {
    pub downloads: Vec<DownloadRecord>,
    pub pending: Vec<Pending>,
    #[serde(default)]
    pub peers: BTreeMap<String, PeerStats>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Envelope {
    version: u32,
    #[serde(flatten)]
    snapshot: Snapshot,
}

/// Versioned history and queue, committed together by a durable atomic rename.
/// Clones serialize writers; independent Store instances must not write the same directory.
/// Newly created state directories have their parent entries synchronized too.
#[derive(Clone)]
pub struct Store {
    path: PathBuf,
    save_mutex: Arc<Mutex<()>>,
    health: Arc<Mutex<Option<String>>>,
    #[cfg(test)]
    fault: Arc<Mutex<Option<&'static str>>>,
    #[cfg(test)]
    stages: Arc<Mutex<Vec<&'static str>>>,
}

fn contextual(
    path: &Path,
    action: &str,
    error: impl std::fmt::Display,
    kind: io::ErrorKind,
) -> io::Error {
    io::Error::new(kind, format!("{action} {}: {error}", path.display()))
}

fn io_at<T>(path: &Path, action: &str, result: io::Result<T>) -> io::Result<T> {
    result.map_err(|e| contextual(path, action, &e, e.kind()))
}

fn sync_directory(path: &Path) -> io::Result<()> {
    let directory = io_at(path, "open directory", std::fs::File::open(path))?;
    io_at(path, "sync directory", directory.sync_all())
}

fn create_durable_directory(path: &Path) -> io::Result<()> {
    io_at(path, "create directory", std::fs::create_dir_all(path))?;
    // Sync ancestors even when they already exist: a previous attempt may
    // have created them but failed before their entries became durable.
    let ancestors: Vec<_> = path
        .ancestors()
        .filter(|p| !p.as_os_str().is_empty())
        .collect();
    for ancestor in ancestors.into_iter().rev() {
        sync_directory(ancestor)?;
    }
    // Relative paths also depend on the directory entry in the current cwd.
    if path.is_relative() {
        sync_directory(Path::new("."))?;
    }
    Ok(())
}

fn read_optional(path: &Path) -> io::Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(contextual(path, "read", &e, e.kind())),
    }
}

fn parse<T: serde::de::DeserializeOwned>(path: &Path, text: &str) -> io::Result<T> {
    serde_json::from_str(text).map_err(|e| contextual(path, "parse", e, io::ErrorKind::InvalidData))
}

impl Store {
    pub fn new(state_dir: &Path) -> Self {
        Self {
            path: state_dir.join("state.json"),
            save_mutex: Arc::new(Mutex::new(())),
            health: Arc::new(Mutex::new(None)),
            #[cfg(test)]
            fault: Arc::new(Mutex::new(None)),
            #[cfg(test)]
            stages: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// No fallback on corrupt/unreadable canonical state, and no writes during load.
    pub fn load_snapshot(&self) -> io::Result<Snapshot> {
        if let Some(text) = read_optional(&self.path)? {
            let envelope: Envelope = parse(&self.path, &text)?;
            if envelope.version != 1 {
                return Err(contextual(
                    &self.path,
                    "load",
                    format!("unsupported version {}", envelope.version),
                    io::ErrorKind::InvalidData,
                ));
            }
            return Ok(envelope.snapshot);
        }
        let dir = self.path.parent().expect("state path has a parent");
        let history_path = dir.join("downloads.json");
        let pending_path = dir.join("pending.json");
        let history = read_optional(&history_path)?;
        let pending = match read_optional(&pending_path)? {
            Some(text) => parse::<Vec<Pending>>(&pending_path, &text)?,
            None => Vec::new(),
        };
        let downloads = match history {
            Some(text) => {
                #[derive(serde::Deserialize)]
                #[serde(untagged)]
                enum Legacy {
                    Array(Vec<DownloadRecord>),
                    Wrapped { downloads: Vec<DownloadRecord> },
                }
                match parse::<Legacy>(&history_path, &text)? {
                    Legacy::Array(records) | Legacy::Wrapped { downloads: records } => records,
                }
            }
            None if !pending.is_empty() => {
                return Err(contextual(
                    &history_path,
                    "load",
                    "missing history with nonempty pending queue",
                    io::ErrorKind::InvalidData,
                ))
            }
            None => Vec::new(),
        };
        Ok(Snapshot {
            downloads,
            pending,
            peers: BTreeMap::new(),
        })
    }

    pub fn load(&self) -> io::Result<Vec<DownloadRecord>> {
        Ok(self.load_snapshot()?.downloads)
    }

    pub fn load_pending(&self) -> io::Result<Vec<Pending>> {
        Ok(self.load_snapshot()?.pending)
    }

    pub fn health_error(&self) -> Option<String> {
        self.health
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    fn report_save(&self, result: io::Result<()>) -> io::Result<()> {
        let mut health = self.health.lock().unwrap_or_else(|p| p.into_inner());
        match &result {
            Ok(()) => *health = None,
            Err(e) => {
                tracing::error!(
                    event = "persistence.failed",
                    path = %self.path.display(),
                    error = %e,
                    "state persistence failed"
                );
                *health = Some(e.to_string());
            }
        }
        result
    }

    pub fn save_state(&self, state: &crate::state::State) -> io::Result<()> {
        // Capture only AFTER acquiring the writer lock to prevent stale queued saves.
        let _guard = self.save_mutex.lock().unwrap_or_else(|p| p.into_inner());
        let (mut downloads, pending) = state.persistence_snapshot();
        let peers = state.peer_snapshot();
        downloads.sort_by(|a, b| a.id.cmp(&b.id));
        self.report_save(self.write_snapshot(Snapshot {
            downloads,
            pending,
            peers,
        }))
    }

    /// Replace history without silently dropping an existing queue. Refuse corrupt input.
    pub fn save(&self, records: &[DownloadRecord]) -> io::Result<()> {
        let _guard = self.save_mutex.lock().unwrap_or_else(|p| p.into_inner());
        self.report_save((|| {
            let snapshot = self.load_snapshot()?;
            self.write_snapshot(Snapshot {
                downloads: records.to_vec(),
                pending: snapshot.pending,
                peers: snapshot.peers,
            })
        })())
    }

    fn stage(&self, name: &'static str) -> io::Result<()> {
        #[cfg(test)]
        {
            self.stages.lock().unwrap().push(name);
            // Used only by the subprocess crash regression. The parent kills
            // this process after the real I/O operation reached this boundary.
            if std::env::var("SLSKRD_STORE_CRASH_STAGE").ok().as_deref() == Some(name) {
                let marker = std::env::var_os("SLSKRD_STORE_CRASH_MARKER").expect("crash marker");
                std::fs::write(marker, name).unwrap();
                loop {
                    std::thread::park_timeout(std::time::Duration::from_secs(60));
                }
            }
            if *self.fault.lock().unwrap() == Some(name) {
                return Err(io::Error::other(format!("injected failure at {name}")));
            }
        }
        let _ = name;
        Ok(())
    }

    fn write_snapshot(&self, snapshot: Snapshot) -> io::Result<()> {
        let parent = self.path.parent().expect("state path has a parent");
        let tmp = parent.join("state.json.tmp");
        let result = (|| -> io::Result<()> {
            let bytes = serde_json::to_vec(&Envelope {
                version: 1,
                snapshot,
            })?;
            create_durable_directory(parent)?;
            self.stage("before_write")?;
            let mut file = io_at(
                &tmp,
                "open temporary file",
                std::fs::OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .open(&tmp),
            )?;
            io_at(&tmp, "write temporary file", file.write_all(&bytes))?;
            self.stage("after_write")?;
            io_at(&tmp, "sync temporary file", file.sync_all())?;
            self.stage("after_file_sync")?;
            drop(file);
            self.stage("before_rename")?;
            io_at(
                &self.path,
                "rename temporary file",
                std::fs::rename(&tmp, &self.path),
            )?;
            self.stage("after_rename")?;
            sync_directory(parent)?;
            self.stage("after_dir_sync")?;
            Ok(())
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        result.map_err(|e| contextual(&self.path, "save", &e, e.kind()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::State;
    use std::sync::mpsc;
    use std::time::Duration;

    fn store() -> Store {
        let root = std::env::temp_dir();
        Store::new(&root.join(format!("store-{}", uuid::Uuid::new_v4())))
    }

    fn state(id: &str) -> State {
        let state = State::default();
        state.begin_or_reuse(id.to_owned(), "peer", "file.flac", 42);
        state.push_pending(id.to_owned(), "peer".to_owned(), "file.flac".to_owned(), 42);
        state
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
        let (tx, rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            clone.save(&[]).unwrap();
            tx.send(()).unwrap();
        });
        assert!(rx.recv_timeout(Duration::from_millis(100)).is_err());
        assert!(!store.path.exists());
        drop(guard);
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
        worker.join().unwrap();
        assert!(store.load().unwrap().is_empty());
        std::fs::remove_dir_all(store.path.parent().unwrap()).unwrap();
    }

    #[test]
    fn save_state_captures_state_after_acquiring_the_save_mutex() {
        let store = store();
        let clone = store.clone();
        let state = Arc::new(State::default());
        let worker_state = state.clone();
        let guard = store.save_mutex.lock().unwrap();
        let (tx, rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            clone.save_state(&worker_state).unwrap();
            tx.send(()).unwrap();
        });
        assert!(rx.recv_timeout(Duration::from_millis(100)).is_err());
        state.begin_or_reuse("latest".to_owned(), "peer", "latest.flac", 42);
        state.push_pending(
            "latest".to_owned(),
            "peer".to_owned(),
            "latest.flac".to_owned(),
            42,
        );
        drop(guard);
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
        worker.join().unwrap();
        let snapshot = store.load_snapshot().unwrap();
        assert_eq!(snapshot.downloads[0].id, "latest");
        assert_eq!(snapshot.pending[0].0, "latest");
        std::fs::remove_dir_all(store.path.parent().unwrap()).unwrap();
    }

    #[test]
    fn save_recovers_a_poisoned_mutex() {
        let store = store();
        let clone = store.clone();
        assert!(std::thread::spawn(move || {
            let _guard = clone.save_mutex.lock().unwrap();
            panic!("poison");
        })
        .join()
        .is_err());
        store.save(&[]).unwrap();
        store.save_state(&State::default()).unwrap();
        assert!(store.load_snapshot().unwrap().pending.is_empty());
        std::fs::remove_dir_all(store.path.parent().unwrap()).unwrap();
    }

    #[test]
    fn injected_io_failures_leave_an_old_or_new_coherent_generation() {
        // Process-level injection verifies ordering/visibility, not physical power loss.
        for stage in [
            "before_write",
            "after_write",
            "after_file_sync",
            "before_rename",
            "after_rename",
            "after_dir_sync",
        ] {
            let store = store();
            store.save_state(&state("old")).unwrap();
            *store.fault.lock().unwrap() = Some(stage);
            assert!(store.save_state(&state("new")).is_err());
            assert!(store.health_error().unwrap().contains(stage));
            let fresh = Store::new(store.path.parent().unwrap());
            let snapshot = fresh.load_snapshot().unwrap();
            let expected = if ["after_rename", "after_dir_sync"].contains(&stage) {
                "new"
            } else {
                "old"
            };
            assert_eq!(snapshot.downloads[0].id, expected);
            assert_eq!(snapshot.pending[0].0, expected);
            *store.fault.lock().unwrap() = None;
            store.load_snapshot().unwrap();
            assert!(
                store.health_error().is_some(),
                "reads must not clear write errors"
            );
            store.save_state(&state("recovered")).unwrap();
            assert!(store.health_error().is_none());
            std::fs::remove_dir_all(store.path.parent().unwrap()).unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "subprocess entry point; invoked by sigkill regression"]
    fn crash_writer_child() {
        let dir = std::env::var_os("SLSKRD_STORE_CRASH_DIR").expect("child state dir");
        let store = Store::new(Path::new(&dir));
        store.save_state(&state("new")).unwrap();
        panic!("writer did not stop at requested boundary");
    }

    #[cfg(unix)]
    #[test]
    fn sigkill_during_save_preserves_whole_generation() {
        struct ChildGuard(std::process::Child);
        impl Drop for ChildGuard {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        for boundary in [
            "after_write",
            "after_file_sync",
            "before_rename",
            "after_rename",
            "after_dir_sync",
        ] {
            let store = store();
            store.save_state(&state("old")).unwrap();
            let dir = store.path.parent().unwrap();
            let marker = dir.join("crash.marker");
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "store::tests::crash_writer_child",
                    "--ignored",
                    "--nocapture",
                ])
                .env("SLSKRD_STORE_CRASH_DIR", dir)
                .env("SLSKRD_STORE_CRASH_STAGE", boundary)
                .env("SLSKRD_STORE_CRASH_MARKER", &marker)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap();
            let mut child = ChildGuard(child);
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while !marker.exists() {
                assert!(
                    child.0.try_wait().unwrap().is_none(),
                    "writer exited before {boundary}"
                );
                assert!(
                    std::time::Instant::now() < deadline,
                    "writer did not reach {boundary}"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            child.0.kill().unwrap();
            let status = child.0.wait().unwrap();
            use std::os::unix::process::ExitStatusExt;
            assert_eq!(status.signal(), Some(9));
            let fresh = Store::new(dir);
            let snapshot = fresh.load_snapshot().unwrap();
            let expected = if ["after_rename", "after_dir_sync"].contains(&boundary) {
                "new"
            } else {
                "old"
            };
            assert_eq!(snapshot.downloads[0].id, expected, "{boundary}");
            assert_eq!(snapshot.pending[0].0, expected, "{boundary}");
            fresh.save_state(&state("recovered")).unwrap();
            assert!(!dir.join("state.json.tmp").exists());
            assert_eq!(fresh.load_snapshot().unwrap().pending[0].0, "recovered");
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn durable_write_order() {
        let store = store();
        store.save_state(&state("one")).unwrap();
        assert_eq!(
            *store.stages.lock().unwrap(),
            [
                "before_write",
                "after_write",
                "after_file_sync",
                "before_rename",
                "after_rename",
                "after_dir_sync"
            ]
        );
        std::fs::remove_dir_all(store.path.parent().unwrap()).unwrap();
    }
}
