//! P1 роадмапа: восстановление после жёсткого рестарта.
//!
//! Сценарий — живой, а не «сохранили и прочитали в том же процессе»:
//! дочерний процесс кладёт на диск три записи (очередь, пауза, идущая
//! передача с манифестом и `.part`), сохраняет снимок и крутится, пока
//! родитель не убьёт его SIGKILL. Родитель поднимает `Store` из того же
//! каталога и сверяет ровно то, что переживает `kill -9`:
//!
//! * `state.json` парсится и держит все три записи с прежними статусами,
//!   размерами и оффсетами (`bytes_downloaded` совпадает с длиной `.part`);
//! * очередь `pending` не потерялась (и не размножилась);
//! * манифест частички на месте и его идентичность (`peer/path/size`)
//!   не подменена — чужой пир получает ошибку, а не «свою» частичку;
//! * `state.json.tmp` от оборванной записи не читается как состояние.
//!
//! Инъекция отказа не нужна: `.tmp` пишется ровно так, как его застал бы
//! `kill -9` между `write` и `rename`.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use slskrd::partial_identity::{
    admit_transfer, durable_partial_size, part_path_for, resumable_partial,
};
use slskrd::state::{AudioAttribs, DownloadRecord, State};
use slskrd::store::Store;

/// Идентичность передачи: столько байт обещал пир.
const VENDOR_SIZE: u64 = 4096;
/// Сколько байт уже лежит в `.part` — это же число должно быть оффсетом в state.
const PARTIAL_LEN: u64 = 1024;
const PAUSED_SIZE: u64 = 1000;
const PAUSED_BYTES: u64 = 400;
const QUEUED_SIZE: u64 = 512;

const USER: &str = "peer";
const RUNNING_ID: &str = "running-1";
const PAUSED_ID: &str = "paused-1";
const QUEUED_ID: &str = "queued-1";

fn remote_path(id: &str) -> String {
    format!("music/{id}.flac")
}

fn record(id: &str, status: &str, size: u64, bytes: u64) -> DownloadRecord {
    DownloadRecord {
        id: id.to_owned(),
        user: USER.to_owned(),
        remote_path: remote_path(id),
        size,
        expected_size: size,
        transfer_size: Some(size),
        status: status.to_owned(),
        priority: 5,
        bytes_downloaded: bytes,
        local_path: None,
        error: None,
        query: None,
        retry_of: None,
        retry_family: None,
        destination: None,
        batch_id: None,
        created_at: 1,
        queue_position: None,
        attribs: AudioAttribs::default(),
        started_at: None,
        finished_at: None,
    }
}

fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "slskrd-resume-kill-{}-{tag}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// Убить ребёнка при любом выходе из теста, чтобы не оставить сирот.
struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn spawn(dir: &Path, mode: &str) -> Self {
        let marker = dir.join("child.ready");
        let _ = fs::remove_file(&marker);
        let child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "crash_child_after_persisting_three_records",
                "--ignored",
                "--nocapture",
            ])
            .env("SLSKRD_RESUME_DIR", dir)
            .env("SLSKRD_RESUME_MODE", mode)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        Self(Some(child))
    }

    /// Дождаться маркера «снимок уже на диске», затем `kill -9`.
    fn wait_marker_then_sigkill(&mut self, dir: &Path) {
        let marker = dir.join("child.ready");
        let deadline = Instant::now() + Duration::from_secs(30);
        while !marker.exists() {
            let child = self.0.as_mut().expect("child alive");
            assert!(
                child.try_wait().unwrap().is_none(),
                "ребёнок вышел до маркера — снимок не записан"
            );
            assert!(
                Instant::now() < deadline,
                "ребёнок не дошёл до маркера за 30 с"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        let child = self.0.as_mut().expect("child alive");
        child.kill().unwrap();
        let status = child.wait().unwrap();
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(
            status.signal(),
            Some(9),
            "ожидали SIGKILL, а не штатный выход"
        );
        // Ребёнок мёртв: гарду больше нечего убивать.
        self.0 = None;
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(child) = self.0.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Точка входа дочернего процесса: пишет состояние, маркер и висит.
///
/// `SLSKRD_RESUME_MODE=tmp` дополнительно оставляет `state.json.tmp` —
/// так выглядит файл, если `kill -9` пришёл между `write` и `rename`.
#[test]
#[ignore = "subprocess entry point; invoked by the sigkill regression"]
fn crash_child_after_persisting_three_records() {
    let dir = std::env::var_os("SLSKRD_RESUME_DIR").expect("child state dir");
    let dir = PathBuf::from(dir);
    write_child_state(&dir).unwrap();
    if std::env::var("SLSKRD_RESUME_MODE").as_deref() == Ok("tmp") {
        // Обрывок следующей генерации: невалидный JSON и чужой id.
        fs::write(
            dir.join("state.json.tmp"),
            br#"{"version":1,"downloads":[{"id":"ghost","#,
        )
        .unwrap();
    }
    fs::write(dir.join("child.ready"), b"ready").unwrap();
    loop {
        std::thread::park_timeout(Duration::from_secs(60));
    }
}

/// Готовит на диске очередь + паузу + идущую передачу с `.part`.
fn write_child_state(dir: &Path) -> std::io::Result<()> {
    let downloads = dir.join("downloads");
    let transfer_dir = downloads.join(RUNNING_ID);
    fs::create_dir_all(&transfer_dir)?;
    let transfer_dir = transfer_dir.to_str().unwrap();

    let state = State::default();

    // 1. Ждёт в очереди.
    state.put_download(record(QUEUED_ID, "queued", QUEUED_SIZE, 0));
    state.push_pending(
        QUEUED_ID.to_owned(),
        USER.to_owned(),
        remote_path(QUEUED_ID),
        QUEUED_SIZE,
    );

    // 2. Поставлена на паузу уже начатой (`pause_download` убирает её из
    //    очереди — ровно как живой демон).
    state.put_download(record(PAUSED_ID, "running", PAUSED_SIZE, PAUSED_BYTES));
    state.push_pending(
        PAUSED_ID.to_owned(),
        USER.to_owned(),
        remote_path(PAUSED_ID),
        PAUSED_SIZE,
    );
    let _ = state.pause_download(PAUSED_ID);
    assert!(
        state.pending_snapshot().iter().all(|e| e.0 != PAUSED_ID),
        "пауза обязана уйти из очереди"
    );

    // 3. Идёт: манифест идентичности пишется ДО payload, затем байты.
    admit_transfer(transfer_dir, USER, &remote_path(RUNNING_ID), VENDOR_SIZE)?;
    let part = part_path_for(USER, &remote_path(RUNNING_ID), VENDOR_SIZE, transfer_dir)
        .expect("part path");
    fs::write(&part, vec![7u8; PARTIAL_LEN as usize])?;
    state.put_download(record(RUNNING_ID, "running", VENDOR_SIZE, PARTIAL_LEN));
    state.push_pending(
        RUNNING_ID.to_owned(),
        USER.to_owned(),
        remote_path(RUNNING_ID),
        VENDOR_SIZE,
    );

    Store::new(dir).save_state(&state)?;
    Ok(())
}

/// Диск после SIGKILL: снимок цел, статусы и оффсеты не переехали.
fn assert_persisted_after_kill(dir: &Path) {
    let snapshot = Store::new(dir)
        .load_snapshot()
        .expect("state.json после SIGKILL обязан парситься");

    let ids: Vec<_> = snapshot
        .downloads
        .iter()
        .map(|r| r.id.as_str())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    assert_eq!(
        ids,
        [PAUSED_ID, QUEUED_ID, RUNNING_ID],
        "после SIGKILL ожидали ровно три записи без дублей"
    );

    let by_id = |id: &str| {
        snapshot
            .downloads
            .iter()
            .find(|r| r.id == id)
            .unwrap_or_else(|| panic!("запись {id} потеряна"))
    };

    // Статусы остались теми, что были в момент убийства: восстановление —
    // дело стартового прохода движка, а не загрузчика Store.
    assert_eq!(by_id(RUNNING_ID).status, "running");
    assert_eq!(by_id(PAUSED_ID).status, "paused");
    assert_eq!(by_id(QUEUED_ID).status, "queued");

    // Байты и оффсеты.
    let running = by_id(RUNNING_ID);
    assert_eq!(running.size, VENDOR_SIZE);
    assert_eq!(running.expected_size, VENDOR_SIZE);
    assert_eq!(running.transfer_size, Some(VENDOR_SIZE));
    assert_eq!(
        running.bytes_downloaded, PARTIAL_LEN,
        "оффсет идущей передачи должен пережить SIGKILL"
    );
    let paused = by_id(PAUSED_ID);
    assert_eq!(paused.bytes_downloaded, PAUSED_BYTES);
    assert_eq!(paused.size, PAUSED_SIZE);
    assert_eq!(by_id(QUEUED_ID).bytes_downloaded, 0);

    // Сырой JSON — то, что реально лежит в файле, а не только вывод парсера.
    let raw: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(dir.join("state.json")).unwrap()).unwrap();
    assert_eq!(raw["version"], 1);
    let persisted_running = raw["downloads"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == RUNNING_ID)
        .expect("running-1 в state.json");
    assert_eq!(persisted_running["bytes_downloaded"], PARTIAL_LEN);
    assert_eq!(persisted_running["transfer_size"], VENDOR_SIZE);
    assert_eq!(persisted_running["size"], VENDOR_SIZE);

    // Очередь: два элемента (пауза из неё снята), порядок и байты прежние.
    assert_eq!(
        snapshot.pending,
        vec![
            (
                QUEUED_ID.to_owned(),
                USER.to_owned(),
                remote_path(QUEUED_ID),
                QUEUED_SIZE,
            ),
            (
                RUNNING_ID.to_owned(),
                USER.to_owned(),
                remote_path(RUNNING_ID),
                VENDOR_SIZE,
            ),
        ],
        "очередь после SIGKILL не должна теряться или размножаться"
    );
    let pending_ids: BTreeSet<_> = snapshot.pending.iter().map(|e| e.0.as_str()).collect();
    assert_eq!(pending_ids.len(), snapshot.pending.len(), "дубли в очереди");

    // Манифест частички: идентичность та же, `.part` — тот же оффсет.
    let transfer_dir = dir.join("downloads").join(RUNNING_ID);
    let transfer = transfer_dir.to_str().unwrap();
    assert_eq!(
        durable_partial_size(USER, &remote_path(RUNNING_ID), transfer).unwrap(),
        Some(VENDOR_SIZE),
        "манифест частички потерян или подменён"
    );
    assert_eq!(
        resumable_partial(USER, &remote_path(RUNNING_ID), None, transfer).unwrap(),
        Some((VENDOR_SIZE, PARTIAL_LEN)),
        "докачка должна продолжиться с того же оффсета"
    );
    // Чужой пир не имеет права присвоить эту частичку.
    assert!(
        resumable_partial("intruder", &remote_path(RUNNING_ID), None, transfer).is_err(),
        "манифест обязан привязывать частичку к peer/path/size"
    );
    let part_len = fs::read_dir(&transfer_dir)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().ends_with(".part"))
        .map(|entry| entry.metadata().unwrap().len())
        .collect::<Vec<_>>();
    assert_eq!(part_len, vec![PARTIAL_LEN], "длина .part изменилась");
}

/// Публичный путь старта: снимок → очередь → частичка, без дублей.
fn assert_recovery_reuses_the_same_records(dir: &Path) {
    let store = Store::new(dir);
    let snapshot = store.load_snapshot().unwrap();

    let mut state = State::default();
    for saved in snapshot.downloads.clone() {
        state.put_download(saved);
    }
    let restored = state.restore_pending(snapshot.pending.clone());
    assert_eq!(restored, 2, "в очередь должны вернуться две записи");

    let resumed = state.restore_partials(&[(RUNNING_ID.to_owned(), VENDOR_SIZE, PARTIAL_LEN)]);
    assert_eq!(resumed, 0, "запись уже в очереди — второй элемент не нужен");

    let mut pending = state.pending_snapshot();
    pending.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        pending,
        vec![
            (
                QUEUED_ID.to_owned(),
                USER.to_owned(),
                remote_path(QUEUED_ID),
                QUEUED_SIZE,
            ),
            (
                RUNNING_ID.to_owned(),
                USER.to_owned(),
                remote_path(RUNNING_ID),
                VENDOR_SIZE,
            ),
        ]
    );
    assert_eq!(
        state.download(RUNNING_ID).unwrap().status,
        "queued",
        "мёртвая передача не может остаться running"
    );
    assert_eq!(
        state.download(RUNNING_ID).unwrap().bytes_downloaded,
        PARTIAL_LEN,
        "докачка начинается с сохранённого оффсета"
    );
    assert_eq!(state.download(PAUSED_ID).unwrap().status, "paused");
    assert_eq!(
        state.download(PAUSED_ID).unwrap().bytes_downloaded,
        PAUSED_BYTES
    );

    // Повторное сохранение восстановленного состояния не плодит записи.
    store.save_state(&state).unwrap();
    let again = Store::new(dir).load_snapshot().unwrap();
    assert_eq!(again.downloads.len(), 3);
    assert_eq!(again.pending.len(), 2);
}

#[test]
fn queue_pause_and_partial_survive_sigkill() {
    let dir = scratch("records");
    let mut child = ChildGuard::spawn(&dir, "records");
    child.wait_marker_then_sigkill(&dir);

    assert_persisted_after_kill(&dir);
    assert_recovery_reuses_the_same_records(&dir);

    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn interrupted_write_is_not_read_back_as_state() {
    let dir = scratch("tmp");
    let mut child = ChildGuard::spawn(&dir, "tmp");
    child.wait_marker_then_sigkill(&dir);

    // Обрывок записи остался на диске — иначе граница не проверена.
    let tmp = dir.join("state.json.tmp");
    assert!(tmp.exists(), "обрывок state.json.tmp должен остаться");
    assert!(
        serde_json::from_str::<serde_json::Value>(&fs::read_to_string(&tmp).unwrap()).is_err(),
        "обрывок не должен быть валидным состоянием"
    );

    // Загрузка идёт из state.json; `.tmp` не влияет ни на записи, ни на очередь.
    assert_persisted_after_kill(&dir);
    assert_recovery_reuses_the_same_records(&dir);

    // Штатная запись после рестарта заменяет обрывок, а не читает его.
    let store = Store::new(&dir);
    let state = State::default();
    state.put_download(record(RUNNING_ID, "queued", VENDOR_SIZE, PARTIAL_LEN));
    state.push_pending(
        RUNNING_ID.to_owned(),
        USER.to_owned(),
        remote_path(RUNNING_ID),
        VENDOR_SIZE,
    );
    store.save_state(&state).unwrap();
    assert!(!tmp.exists(), "успешная запись не должна оставлять .tmp");
    let reloaded = Store::new(&dir).load_snapshot().unwrap();
    assert_eq!(reloaded.downloads.len(), 1);
    assert_eq!(reloaded.downloads[0].bytes_downloaded, PARTIAL_LEN);
    assert_eq!(reloaded.pending.len(), 1);

    fs::remove_dir_all(&dir).unwrap();
}
