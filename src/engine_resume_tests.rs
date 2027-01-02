//! One real slskrd dispatch path: restore state, pump the queue, and resume a
//! vendor transfer from the bytes already present on disk.
use super::*;
use std::fs;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use soulseek_rs::message::Message;
use soulseek_rs::{Client, ClientSettings, ClientVersion, PeerAddress};

const IO_TIMEOUT: Duration = Duration::from_secs(10);

/// Имя каталога загрузки в тестах — то же, что в движке (`<трек> [<id8>]`).
fn test_transfer_dir_name(id: &str, remote_path: &str) -> String {
    let tail = remote_path
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(remote_path);
    let stem = tail.rsplit_once('.').map(|(s, _)| s).unwrap_or(tail);
    format!("{stem} [{}]", &id[..id.len().min(8)])
}

/// Найти реальный каталог загрузки по id (в тесте создаётся движком).
fn find_transfer_dir(root: &str, id: &str) -> PathBuf {
    let candidates = std::fs::read_dir(root)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .collect::<Vec<_>>();
    candidates
        .into_iter()
        .find(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.contains(&format!("[{}", &id[..id.len().min(8)])))
        })
        .unwrap_or_else(|| panic!("каталог загрузки {id} не найден в {root}"))
}

struct Scratch(PathBuf);
impl Scratch {
    fn new(label: &str) -> Self {
        let base = std::env::temp_dir();
        let path = base.join(format!(
            "slskrd-engine-resume-{label}-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Subject {
    client: Client,
    peer_addr: String,
    _idle_server: TcpListener,
}
impl Subject {
    fn new() -> Self {
        let idle_server = TcpListener::bind("127.0.0.1:0").unwrap();
        let server_addr = idle_server.local_addr().unwrap();
        let mut client = Client::with_settings(ClientSettings {
            username: "engine_resume_subject".into(),
            password: "unused".into(),
            server_address: PeerAddress::new("127.0.0.1".into(), server_addr.port()),
            enable_listen: true,
            listen_port: 0,
            shared_directories: Vec::new(),
            accept_children: false,
            version: ClientVersion::default(),
        });
        client.connect().unwrap();
        let port = client.listen_port().expect("subject listener");
        Self {
            client,
            peer_addr: format!("127.0.0.1:{port}"),
            _idle_server: idle_server,
        }
    }
}

struct ControlPeer {
    username: String,
    subject_addr: String,
    stream: TcpStream,
}
impl ControlPeer {
    fn register(subject: &Subject) -> Self {
        let username = "engine_resume_peer".to_owned();
        let mut stream = TcpStream::connect(&subject.peer_addr).unwrap();
        stream.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
        stream.set_write_timeout(Some(IO_TIMEOUT)).unwrap();
        stream
            .write_all(&peer_init_bytes(&username, "P", 0))
            .unwrap();
        stream
            .write_all(&Message::new().write_int32(15).get_buffer())
            .unwrap();
        stream.flush().unwrap();
        expect_code(&mut stream, 16);
        Self {
            username,
            subject_addr: subject.peer_addr.clone(),
            stream,
        }
    }

    fn offer(&mut self, filename: &str, size: u64) -> u32 {
        let mut queue = expect_code(&mut self.stream, 43);
        queue.set_pointer(8);
        assert_eq!(queue.read_string(), filename);
        let token = 701_001;
        let mut request = Message::new();
        request
            .write_int32(40)
            .write_int32(1)
            .write_int32(token)
            .write_string(filename)
            .write_int64(size);
        self.stream.write_all(&request.get_buffer()).unwrap();
        self.stream.flush().unwrap();
        let mut response = expect_code(&mut self.stream, 41);
        response.set_pointer(8);
        assert_eq!(response.read_int32(), token);
        assert_eq!(response.read_int8(), 1);
        token
    }

    fn open_file(&self, token: u32) -> (TcpStream, u64) {
        let mut stream = TcpStream::connect(&self.subject_addr).unwrap();
        stream.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
        stream.set_write_timeout(Some(IO_TIMEOUT)).unwrap();
        let mut init = peer_init_bytes(&self.username, "F", token);
        init.extend_from_slice(&token.to_le_bytes());
        stream.write_all(&init).unwrap();
        stream.flush().unwrap();
        let mut offset = [0u8; 8];
        stream.read_exact(&mut offset).unwrap();
        (stream, u64::from_le_bytes(offset))
    }
}

fn peer_init_bytes(username: &str, connection_type: &str, token: u32) -> Vec<u8> {
    Message::new()
        .write_int8(1)
        .write_string(username)
        .write_string(connection_type)
        .write_int32(token)
        .get_buffer()
}

fn read_framed(stream: &mut TcpStream) -> std::io::Result<Message> {
    let mut len = [0u8; 4];
    stream.read_exact(&mut len)?;
    let mut payload = vec![0u8; u32::from_le_bytes(len) as usize];
    stream.read_exact(&mut payload)?;
    let mut bytes = len.to_vec();
    bytes.extend_from_slice(&payload);
    Ok(Message::new_with_data(bytes))
}

fn expect_code(stream: &mut TcpStream, code: u32) -> Message {
    let deadline = Instant::now() + IO_TIMEOUT;
    loop {
        let message = read_framed(stream).unwrap();
        if message.get_message_code() == code {
            return message;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for peer code {code}"
        );
    }
}

fn wait_for_completed(state: &State, id: &str) -> DownloadRecord {
    let deadline = Instant::now() + IO_TIMEOUT;
    loop {
        if let Some(record) = state.download(id) {
            if matches!(record.status.as_str(), "succeeded" | "failed" | "cancelled") {
                return record;
            }
        }
        assert!(
            Instant::now() < deadline,
            "engine watcher did not finish {id}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn first_transfer_persists_corrected_identity_and_recovers_actual_partial() {
    let scratch = Scratch::new("first-transfer");
    let mut config: Config = toml::from_str(
        "username='offline'\npassword='unused'\nlisten_port=0\nmax_active_downloads=1",
    )
    .unwrap();
    config.download_dir = scratch
        .path()
        .join("downloads")
        .to_string_lossy()
        .into_owned();
    config.state_dir = scratch.path().join("state").to_string_lossy().into_owned();
    let state = Arc::new(State::default());
    state.set_max_active(1);
    let store = Store::new(Path::new(&config.state_dir));
    let subject = Subject::new();
    let mut peer = ControlPeer::register(&subject);
    let control = WorkerControl::default();
    let operation = Operation {
        control: &control,
        request: None,
    };
    let id = start_download(
        &subject.client,
        &state,
        &store,
        &config,
        &peer.username,
        "corrected.bin",
        100,
        crate::state::AudioAttribs::default(),
        None,
        None,
        false,
        &operation,
    )
    .unwrap();
    let before_offer = store.load_snapshot().unwrap();
    let token = peer.offer("corrected.bin", 200);
    let (mut socket, offset) = peer.open_file(token);
    assert_eq!(offset, 0);
    let prefix = vec![37u8; 40];
    socket.write_all(&prefix).unwrap();
    socket.flush().unwrap();
    let directory = find_transfer_dir(&config.download_dir, &id);
    let partial = crate::partial_identity::part_path_for(
        &peer.username,
        "corrected.bin",
        200,
        &directory.to_string_lossy(),
    )
    .unwrap();
    let deadline = Instant::now() + IO_TIMEOUT;
    let snapshot = loop {
        let snapshot = store.load_snapshot().unwrap();
        let corrected = snapshot
            .downloads
            .iter()
            .any(|r| r.id == id && r.size == 200 && r.transfer_size == Some(200));
        if corrected && fs::read(&partial).ok().as_deref() == Some(prefix.as_slice()) {
            break snapshot;
        }
        assert!(
            Instant::now() < deadline,
            "watcher did not persist corrected identity"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    let mut recovered = State::default();
    for record in snapshot.downloads {
        recovered.put_download(record);
    }
    let (found, _, failed) =
        restore_startup_queue(&mut recovered, snapshot.pending, &config.download_dir);
    assert_eq!(found, vec![(id.clone(), 200, 40)]);
    assert_eq!(failed, 0);
    assert_eq!(recovered.download(&id).unwrap().bytes_downloaded, 40);
    assert_eq!(recovered.pending_len(), 1);
    // Controlled stale-snapshot fault injection, NOT an actual process kill.
    // The durable manifest identifies the real partial even when Store still
    // contains the pre-offer catalog size. No guessed size/glob is involved.
    let mut stale = State::default();
    for record in before_offer.downloads {
        stale.put_download(record);
    }
    let (found, _, failed) =
        restore_startup_queue(&mut stale, before_offer.pending, &config.download_dir);
    assert_eq!(found, vec![(id.clone(), 200, 40)]);
    assert_eq!(failed, 0);
    assert_eq!(stale.download(&id).unwrap().status, "queued");
    assert_eq!(stale.download(&id).unwrap().transfer_size, Some(200));
    assert_eq!(fs::read(&partial).unwrap(), prefix);
    let verified = stale.download(&id).unwrap();
    let mut wrong_peer = verified.clone();
    wrong_peer.user = "unrelated-peer".into();
    assert!(discover_resumable_partials(&config.download_dir, &[wrong_peer]).is_empty());
    let mut wrong_path = verified.clone();
    wrong_path.remote_path = "other-album\\corrected.bin".into();
    assert!(discover_resumable_partials(&config.download_dir, &[wrong_path]).is_empty());
    let manifest = directory.join(format!(
        ".soulseek-{}.resume",
        soulseek_rs::utils::md5("corrected.bin")
    ));
    let identity_bytes = fs::read(&manifest).unwrap();
    fs::write(&manifest, b"corrupted manifest").unwrap();
    // Even a corrected snapshot must not silently fall back to its exact .part.
    assert!(
        discover_resumable_partials(&config.download_dir, std::slice::from_ref(&verified))
            .is_empty()
    );
    let mut damaged_size = identity_bytes.clone();
    let size_index = damaged_size.len() - 40;
    damaged_size[size_index] ^= 1;
    fs::write(&manifest, damaged_size).unwrap();
    assert!(
        discover_resumable_partials(&config.download_dir, std::slice::from_ref(&verified))
            .is_empty()
    );
    fs::write(&manifest, &identity_bytes).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let saved_manifest = directory.join("manifest.saved");
        fs::rename(&manifest, &saved_manifest).unwrap();
        symlink(&saved_manifest, &manifest).unwrap();
        assert!(
            discover_resumable_partials(&config.download_dir, std::slice::from_ref(&verified))
                .is_empty()
        );
        fs::remove_file(&manifest).unwrap();
        fs::rename(&saved_manifest, &manifest).unwrap();
        let saved_partial = directory.join("partial.saved");
        fs::rename(&partial, &saved_partial).unwrap();
        symlink(&saved_partial, &partial).unwrap();
        assert!(
            discover_resumable_partials(&config.download_dir, std::slice::from_ref(&verified))
                .is_empty()
        );
        fs::remove_file(&partial).unwrap();
        fs::rename(&saved_partial, &partial).unwrap();
    }
    assert_eq!(
        discover_resumable_partials(&config.download_dir, &[verified]),
        vec![(id.clone(), 200, 40)]
    );
    socket.write_all(&[37u8; 160]).unwrap();
    socket.flush().unwrap();
    socket.shutdown(Shutdown::Write).unwrap();
    assert_eq!(wait_for_completed(&state, &id).status, "succeeded");
}

#[test]
fn startup_restore_pump_and_vendor_resume_use_the_same_nonzero_offset() {
    let scratch = Scratch::new("loopback");
    let download_root = scratch.path().join("downloads");
    let state_root = scratch.path().join("state");
    let id = "resume-id";
    let filename = "song.bin";
    let total = 100u64;
    let prefix_len = 40usize;
    let prefix: Vec<u8> = (0..prefix_len).map(|n| n as u8).collect();
    let tail: Vec<u8> = (prefix_len..total as usize).map(|n| n as u8).collect();
    let transfer_dir = download_root.join(test_transfer_dir_name(id, filename));
    fs::create_dir_all(&transfer_dir).unwrap();
    let partial = crate::partial_identity::part_path_for(
        "engine_resume_peer",
        filename,
        total,
        &transfer_dir.to_string_lossy(),
    )
    .unwrap();
    fs::write(&partial, &prefix).unwrap();

    let mut config: Config = toml::from_str(
        "username='offline'\npassword='unused'\nlisten_port=0\nmax_active_downloads=1",
    )
    .unwrap();
    config.download_dir = download_root.to_string_lossy().into_owned();
    config.state_dir = state_root.to_string_lossy().into_owned();

    let saved = State::default();
    saved.set_max_active(1);
    saved.put_download(DownloadRecord {
        id: id.into(),
        user: "engine_resume_peer".into(),
        remote_path: filename.into(),
        size: prefix_len as u64,
        expected_size: total,
        transfer_size: Some(total),
        status: "running".into(),
        priority: 5,
        bytes_downloaded: 0,
        local_path: None,
        error: None,
        query: None,
        retry_of: None,
        retry_family: None,
        destination: None,
        batch_id: None,
        created_at: 1,
        queue_position: None,
        attribs: crate::state::AudioAttribs::default(),
        started_at: None,
        finished_at: None,
    });
    saved.push_pending(
        id.into(),
        "engine_resume_peer".into(),
        filename.into(),
        prefix_len as u64,
    );
    let store = Store::new(Path::new(&config.state_dir));
    store.save_state(&saved).unwrap();

    let snapshot = store.load_snapshot().unwrap();
    let mut startup = State::default();
    startup.set_max_active(1);
    for record in snapshot.downloads {
        startup.put_download(record);
    }
    let (candidates, queued, interrupted) =
        restore_startup_queue(&mut startup, snapshot.pending, &config.download_dir);
    assert_eq!(candidates, vec![(id.into(), total, prefix_len as u64)]);
    assert_eq!(queued, 1);
    assert_eq!(interrupted, 0);
    assert_eq!(
        startup.download(id).unwrap().bytes_downloaded,
        prefix_len as u64
    );

    let state = Arc::new(startup);

    let subject = Subject::new();
    let mut peer = ControlPeer::register(&subject);
    let control = WorkerControl::default();
    let operation = Operation {
        control: &control,
        request: None,
    };
    pump_queue(&subject.client, &state, &store, &config, &operation);
    let token = peer.offer(filename, total);
    let (mut socket, offset) = peer.open_file(token);
    assert_eq!(
        offset, prefix_len as u64,
        "dispatch must resume at the retained prefix"
    );
    socket.write_all(&tail).unwrap();
    socket.flush().unwrap();
    socket.shutdown(Shutdown::Write).unwrap();
    let record = wait_for_completed(&state, id);
    assert_eq!(record.status, "succeeded");
    assert_eq!(record.bytes_downloaded, total);
    assert_eq!(
        fs::read(transfer_dir.join(filename)).unwrap(),
        [prefix, tail].concat()
    );
    assert!(
        !Path::new(&partial).exists(),
        "vendor must rename the completed part"
    );
}

// ---------- salvage of full-size partials ----------

/// Mirrors partial_identity::encode; the manifest is the identity evidence the
/// engine must authenticate before touching any full-size partial.
fn manifest_bytes_for(user: &str, filename: &str, size: u64) -> Vec<u8> {
    let mut bytes = b"SLskResume\0\x01".to_vec();
    bytes.extend_from_slice(&(user.len() as u32).to_le_bytes());
    bytes.extend_from_slice(user.as_bytes());
    bytes.extend_from_slice(&(filename.len() as u32).to_le_bytes());
    bytes.extend_from_slice(filename.as_bytes());
    bytes.extend_from_slice(&size.to_le_bytes());
    let checksum = soulseek_rs::utils::md5(&format!(
        "v1:{}:{user}:{}:{filename}:{size}",
        user.len(),
        filename.len()
    ));
    bytes.extend_from_slice(checksum.as_bytes());
    bytes
}

fn salvage_record(
    id: &str,
    user: &str,
    remote_path: &str,
    expected: u64,
    transfer_size: Option<u64>,
) -> DownloadRecord {
    DownloadRecord {
        id: id.into(),
        user: user.into(),
        remote_path: remote_path.into(),
        size: expected,
        expected_size: expected,
        transfer_size,
        status: "running".into(),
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

/// Writes a manifest + full-size `.part` (with the given payload bytes) and
/// returns (final path, partial path).
fn salvage_fixture(
    root: &Path,
    id: &str,
    user: &str,
    remote_path: &str,
    size: u64,
    payload: &[u8],
) -> (PathBuf, PathBuf) {
    let directory = root.join(test_transfer_dir_name(id, remote_path));
    fs::create_dir_all(&directory).unwrap();
    let name = remote_path.rsplit(['\\', '/']).next().unwrap();
    let manifest = directory.join(format!(
        ".soulseek-{}.resume",
        soulseek_rs::utils::md5(name)
    ));
    fs::write(&manifest, manifest_bytes_for(user, remote_path, size)).unwrap();
    let part = crate::partial_identity::part_path_for(
        user,
        remote_path,
        size,
        &directory.to_string_lossy(),
    )
    .unwrap();
    fs::write(&part, payload).unwrap();
    (directory.join(name), PathBuf::from(part))
}

const FLAC_PAYLOAD_100: [u8; 100] = {
    let mut bytes = [0u8; 100];
    bytes[0] = b'f';
    bytes[1] = b'L';
    bytes[2] = b'a';
    bytes[3] = b'C';
    bytes
};

#[test]
fn startup_salvages_full_size_partial_and_renames_it() {
    let root = Scratch::new("salvage-rename").path().join("dl");
    fs::create_dir_all(&root).unwrap();
    let mut state = State::default();
    state.put_download(salvage_record(
        "salvage-a",
        "salvage-peer",
        "music\\song.flac",
        100,
        Some(100),
    ));
    let (final_path, part) = salvage_fixture(
        &root,
        "salvage-a",
        "salvage-peer",
        "music\\song.flac",
        100,
        &FLAC_PAYLOAD_100,
    );

    let (found, _, failed) = restore_startup_queue(&mut state, Vec::new(), root.to_str().unwrap());
    assert!(
        found.is_empty(),
        "full-size partial is not a resume candidate"
    );
    assert_eq!(failed, 0, "salvaged records must not be marked interrupted");

    let record = state.download("salvage-a").unwrap();
    assert_eq!(record.status, "succeeded");
    assert_eq!(record.bytes_downloaded, 100);
    assert_eq!(record.size, 100);
    assert_eq!(
        record.local_path.as_deref(),
        Some(final_path.to_str().unwrap())
    );
    assert!(!part.exists(), "partial must be renamed, not copied");
    assert_eq!(fs::read(&final_path).unwrap(), FLAC_PAYLOAD_100);
    let manifest = final_path.parent().unwrap().join(format!(
        ".soulseek-{}.resume",
        soulseek_rs::utils::md5("song.flac")
    ));
    assert!(manifest.exists(), "manifest is retained after salvage");
}

#[test]
fn startup_refuses_corrupt_full_size_partial() {
    let root = Scratch::new("salvage-corrupt").path().join("dl");
    fs::create_dir_all(&root).unwrap();
    let mut state = State::default();
    state.put_download(salvage_record(
        "salvage-b",
        "salvage-peer",
        "music\\song.flac",
        100,
        Some(100),
    ));
    let (final_path, part) = salvage_fixture(
        &root,
        "salvage-b",
        "salvage-peer",
        "music\\song.flac",
        100,
        &[0u8; 100],
    );

    let (found, _, failed) = restore_startup_queue(&mut state, Vec::new(), root.to_str().unwrap());
    assert!(found.is_empty());
    assert_eq!(failed, 1, "a rejected partial falls back to interrupted");

    let record = state.download("salvage-b").unwrap();
    assert_eq!(record.status, "failed");
    assert!(record.local_path.is_none());
    assert!(part.exists(), "corrupt partial must not be renamed");
    assert!(!final_path.exists());
}

#[test]
fn startup_salvages_renamed_file_without_partial() {
    let root = Scratch::new("salvage-renamed").path().join("dl");
    fs::create_dir_all(&root).unwrap();
    let mut state = State::default();
    state.put_download(salvage_record(
        "salvage-c",
        "salvage-peer",
        "music\\song.flac",
        100,
        Some(100),
    ));
    // The vendor renamed the payload already; only the state file missed it.
    let directory = root.join("salvage-c");
    fs::create_dir_all(&directory).unwrap();
    let manifest = directory.join(format!(
        ".soulseek-{}.resume",
        soulseek_rs::utils::md5("song.flac")
    ));
    fs::write(
        &manifest,
        manifest_bytes_for("salvage-peer", "music\\song.flac", 100),
    )
    .unwrap();
    let final_path = directory.join("song.flac");
    fs::write(&final_path, FLAC_PAYLOAD_100).unwrap();

    let (found, _, failed) = restore_startup_queue(&mut state, Vec::new(), root.to_str().unwrap());
    assert!(found.is_empty());
    assert_eq!(failed, 0);

    let record = state.download("salvage-c").unwrap();
    assert_eq!(record.status, "succeeded");
    assert_eq!(
        record.local_path.as_deref(),
        Some(final_path.to_str().unwrap())
    );
    assert!(manifest.exists());
}

#[test]
fn startup_keeps_legacy_full_size_partial_outside_salvage() {
    let root = Scratch::new("salvage-legacy").path().join("dl");
    fs::create_dir_all(&root).unwrap();
    let mut state = State::default();
    // Legacy identity: no manifest exists anywhere; transfer_size must not
    // turn a guessed catalog size into adopted evidence.
    state.put_download(salvage_record(
        "salvage-d",
        "salvage-peer",
        "music\\song.flac",
        100,
        None,
    ));
    let directory = root.join("salvage-d");
    fs::create_dir_all(&directory).unwrap();
    let part = crate::partial_identity::part_path_for(
        "salvage-peer",
        "music\\song.flac",
        100,
        &directory.to_string_lossy(),
    )
    .unwrap();
    fs::write(&part, FLAC_PAYLOAD_100).unwrap();

    let (found, _, failed) = restore_startup_queue(&mut state, Vec::new(), root.to_str().unwrap());
    assert!(found.is_empty());
    assert_eq!(
        failed, 1,
        "legacy records stay interrupted, no guessed salvage"
    );

    let record = state.download("salvage-d").unwrap();
    assert_eq!(record.status, "failed");
    assert!(PathBuf::from(&part).exists());
}

#[test]
fn startup_salvage_trusts_manifest_size_over_stale_expected() {
    let root = Scratch::new("salvage-stale").path().join("dl");
    fs::create_dir_all(&root).unwrap();
    let mut state = State::default();
    // Stale pre-offer snapshot: expected 100, but the manifest and the real
    // transfer both say 200. The manifest size wins, like in resume.
    state.put_download(salvage_record(
        "salvage-e",
        "salvage-peer",
        "music\\song.flac",
        100,
        None,
    ));
    let mut payload = vec![0u8; 200];
    payload[..4].copy_from_slice(b"fLaC");
    let (final_path, part) = salvage_fixture(
        &root,
        "salvage-e",
        "salvage-peer",
        "music\\song.flac",
        200,
        &payload,
    );

    let (found, _, failed) = restore_startup_queue(&mut state, Vec::new(), root.to_str().unwrap());
    assert!(found.is_empty());
    assert_eq!(failed, 0);

    let record = state.download("salvage-e").unwrap();
    assert_eq!(record.status, "succeeded");
    assert_eq!(record.size, 200, "manifest size is authoritative");
    assert_eq!(record.bytes_downloaded, 200);
    assert_eq!(
        record.local_path.as_deref(),
        Some(final_path.to_str().unwrap())
    );
    assert!(!part.exists());
}

#[test]
fn salvage_leaves_terminal_records_alone() {
    let root = Scratch::new("salvage-terminal").path().join("dl");
    fs::create_dir_all(&root).unwrap();
    let mut state = State::default();
    let mut record = salvage_record(
        "salvage-f",
        "salvage-peer",
        "music\\song.flac",
        100,
        Some(100),
    );
    record.status = "succeeded".into();
    record.bytes_downloaded = 100;
    record.local_path = Some("somewhere".into());
    state.put_download(record);
    let (_, part) = salvage_fixture(
        &root,
        "salvage-f",
        "salvage-peer",
        "music\\song.flac",
        100,
        &FLAC_PAYLOAD_100,
    );

    let (_, _, _) = restore_startup_queue(&mut state, Vec::new(), root.to_str().unwrap());
    let record = state.download("salvage-f").unwrap();
    assert_eq!(record.status, "succeeded");
    assert_eq!(
        record.local_path.as_deref(),
        Some("somewhere"),
        "terminal records are not touched"
    );
    assert!(part.exists(), "no rename for terminal records");
}

// ---------- salvage review round 2: regressions ----------

/// Review finding 1: a failed directory fsync must not orphan a promoted
/// file. The rename already happened; the record adopts regardless, and the
/// post-rename arm covers the state after any later crash.
#[test]
fn salvage_adopts_even_when_directory_fsync_fails() {
    let root = Scratch::new("salvage-syncfail").path().join("dl");
    fs::create_dir_all(&root).unwrap();
    SYNC_DIRECTORY_FAILURE.store(true, std::sync::atomic::Ordering::SeqCst);
    let mut state = State::default();
    state.put_download(salvage_record(
        "salvage-sync",
        "salvage-peer",
        "music\\song.flac",
        100,
        Some(100),
    ));
    let (final_path, part) = salvage_fixture(
        &root,
        "salvage-sync",
        "salvage-peer",
        "music\\song.flac",
        100,
        &FLAC_PAYLOAD_100,
    );

    let (found, _, failed) = restore_startup_queue(&mut state, Vec::new(), root.to_str().unwrap());
    assert!(found.is_empty());
    assert_eq!(
        failed, 0,
        "a promoted file must not fall back to interrupted"
    );

    let record = state.download("salvage-sync").unwrap();
    assert_eq!(record.status, "succeeded");
    assert_eq!(
        record.local_path.as_deref(),
        Some(final_path.to_str().unwrap())
    );
    assert!(!part.exists());
}

/// Review finding 2: a crash can leave the id in the persisted pending queue
/// while the record still says queued/bytes 0. Salvage commits must prune it,
/// and the drain's own status guard makes the stale entry harmless either way.
#[test]
fn salvage_prunes_stale_pending_entry() {
    let root = Scratch::new("salvage-pending").path().join("dl");
    fs::create_dir_all(&root).unwrap();
    let mut state = State::default();
    // queued with zero bytes: the pending filter keeps it, since it looks
    // "not started" — yet the on-disk transfer is already complete.
    state.put_download(salvage_record(
        "salvage-q",
        "salvage-peer",
        "music\\song.flac",
        100,
        Some(100),
    ));
    let mut queued = state.download("salvage-q").unwrap().clone();
    queued.status = "queued".into();
    queued.bytes_downloaded = 0;
    state.put_download(queued);
    let pending = vec![(
        "salvage-q".to_owned(),
        "salvage-peer".to_owned(),
        "music\\song.flac".to_owned(),
        100u64,
    )];
    salvage_fixture(
        &root,
        "salvage-q",
        "salvage-peer",
        "music\\song.flac",
        100,
        &FLAC_PAYLOAD_100,
    );

    let (found, _, failed) = restore_startup_queue(&mut state, pending, root.to_str().unwrap());
    assert!(found.is_empty());
    assert_eq!(failed, 0);

    let record = state.download("salvage-q").unwrap();
    assert_eq!(record.status, "succeeded");
    assert_eq!(
        state.pending_len(),
        0,
        "salvaged id must not linger in pending"
    );
}

/// Review finding 3 (partial): a symlinked id entry is not a transfer
/// directory — refuse it exactly like resume discovery does.
#[cfg(unix)]
#[test]
fn salvage_skips_symlinked_id_directory() {
    use std::os::unix::fs::symlink;
    let scratch = Scratch::new("salvage-symlinkdir");
    let root = scratch.path().join("dl");
    fs::create_dir_all(&root).unwrap();
    let real = scratch.path().join("elsewhere");
    fs::create_dir_all(&real).unwrap();
    symlink(&real, root.join("salvage-link")).unwrap();

    let mut state = State::default();
    state.put_download(salvage_record(
        "salvage-link",
        "salvage-peer",
        "music\\song.flac",
        100,
        Some(100),
    ));
    let manifest = real.join(format!(
        ".soulseek-{}.resume",
        soulseek_rs::utils::md5("song.flac")
    ));
    fs::write(
        &manifest,
        manifest_bytes_for("salvage-peer", "music\\song.flac", 100),
    )
    .unwrap();
    let part = crate::partial_identity::part_path_for(
        "salvage-peer",
        "music\\song.flac",
        100,
        &real.to_string_lossy(),
    )
    .unwrap();
    fs::write(&part, FLAC_PAYLOAD_100).unwrap();

    let (_, _, failed) = restore_startup_queue(&mut state, Vec::new(), root.to_str().unwrap());
    assert_eq!(failed, 1, "symlinked id entry falls back to interrupted");
    let record = state.download("salvage-link").unwrap();
    assert_eq!(record.status, "failed");
    assert!(
        PathBuf::from(&part).exists(),
        "no rename through a symlinked dir"
    );
}
