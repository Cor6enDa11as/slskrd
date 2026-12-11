use super::*;
use std::fs;
use std::net::TcpListener;
use std::sync::atomic::{AtomicU64, Ordering};
static NEXT: AtomicU64 = AtomicU64::new(0);
struct Scratch(PathBuf);
impl Scratch {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("slskrd-identity-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        fs::create_dir_all(&path).unwrap();
        Self(fs::canonicalize(path).unwrap())
    }
    fn download(&self, name: &str, size: u64) -> Download {
        Download { username: "peer".into(), filename: name.into(), token: 42, size,
            download_directory: self.0.to_str().unwrap().into(), status: DownloadStatus::Queued,
            sender: std::sync::mpsc::channel().0, queue_position: None, metadata: Default::default() }
    }
}
impl Drop for Scratch { fn drop(&mut self) { partial_identity::fail_at(None); let _ = fs::remove_dir_all(&self.0); } }

#[test]
fn admission_failures_never_send_offset_or_open_new_payload() {
    for point in ["manifest-write", "manifest-file-sync", "manifest-rename", "manifest-directory-sync"] {
        let scratch = Scratch::new();
        let old = scratch.download("song", 100);
        let mut previous = PartFile::open(&old).unwrap();
        previous.write(&[7; 40]).unwrap();
        drop(previous);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut remote, _) = listener.accept().unwrap();
        remote.set_nonblocking(true).unwrap();
        let context = Arc::new(RwLock::new(ClientContext::new()));
        let corrected = scratch.download("song", 200);
        context.write().unwrap().downloads.add(corrected.clone());
        partial_identity::fail_at(Some(point));
        let error = DownloadPeer::start_transfer(corrected.clone(), &mut client, &context).err().expect("admission must fail");
        assert!(error.to_string().contains(point), "must reach injected failure {point}: {error}");
        partial_identity::fail_at(None);
        let mut byte = [0];
        assert_eq!(remote.read(&mut byte).unwrap_err().kind(), io::ErrorKind::WouldBlock, "must not send START_DOWNLOAD: {point}");
        assert!(!PathBuf::from(part_path_of(&corrected).unwrap()).exists(), "new payload must not open: {point}");
        assert_eq!(fs::read(part_path_of(&old).unwrap()).unwrap(), vec![7; 40]);
        let committed = partial_identity::durable_partial_size("peer", "song", scratch.0.to_str().unwrap()).unwrap();
        assert_eq!(committed, Some(if point == "manifest-directory-sync" { 200 } else { 100 }));
        let found = partial_identity::resumable_partial("peer", "song", Some(100), scratch.0.to_str().unwrap()).unwrap();
        assert_eq!(found, if point == "manifest-directory-sync" { None } else { Some((100, 40)) });
        assert!(!fs::read_dir(&scratch.0).unwrap().any(|e| e.unwrap().file_name().to_string_lossy().ends_with(".tmp")));
    }
}

#[test]
fn full_partial_is_not_inferred_complete_and_retry_refetches() {
    let scratch = Scratch::new();
    let download = scratch.download("full", 40);
    let path = part_path_of(&download).unwrap();
    fs::write(&path, [9; 40]).unwrap();
    assert_eq!(partial_identity::resumable_partial("peer", "full", Some(40), scratch.0.to_str().unwrap()).unwrap(), None);
    let mut part = PartFile::open(&download).unwrap();
    assert_eq!(part.written, 0);
    assert!(fs::read(&path).unwrap().is_empty());
    part.write(&[9; 40]).unwrap();
    let final_path = part.finish().unwrap();
    assert_eq!(fs::read(&final_path).unwrap(), vec![9; 40]);
    assert!(!PathBuf::from(path).exists());
    // A complete final file is never guessed to be a partial after a stale save.
    assert_eq!(partial_identity::resumable_partial("peer", "full", Some(40), scratch.0.to_str().unwrap()).unwrap(), None);
}

#[test]
fn long_basename_locking_and_foreign_manifest_fail_closed() {
    let scratch = Scratch::new();
    let name = "x".repeat(240);
    let download = scratch.download(&name, 100);
    let mut part = PartFile::open(&download).unwrap();
    part.write(&[5; 40]).unwrap();
    assert!(PartFile::open(&download).is_err(), "concurrent basename owner");
    drop(part);
    let mut foreign = download.clone();
    foreign.username = "foreign".into();
    assert!(PartFile::open(&foreign).is_err());
    let mut foreign = download.clone();
    foreign.filename = format!("other\\{name}");
    assert!(PartFile::open(&foreign).is_err());
    assert_eq!(PartFile::open(&download).unwrap().written, 40);
}

#[test]
fn symlink_payload_is_never_followed_or_truncated() {
    use std::os::unix::fs::symlink;
    let scratch = Scratch::new();
    let download = scratch.download("song", 100);
    let path = part_path_of(&download).unwrap();
    let outside = scratch.0.join("outside");
    fs::write(&outside, [4; 120]).unwrap();
    symlink(&outside, &path).unwrap();
    assert!(PartFile::open(&download).is_err());
    assert_eq!(fs::read(&outside).unwrap(), vec![4; 120]);
    let dir = Directory::open(&scratch.0, false).unwrap();
    let temp = scratch.0.join(".soulseek-identity-preexisting.tmp");
    symlink(&outside, &temp).unwrap();
    assert!(dir.open_file(".soulseek-identity-preexisting.tmp", libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL).is_err());
    assert_eq!(fs::read(&outside).unwrap(), vec![4; 120]);
    let link = scratch.0.join("directory-link");
    symlink(&scratch.0, &link).unwrap();
    assert!(Directory::open(&link, true).is_err());
    assert!(PartFile::open(&scratch.download("..", 10)).is_err());
    assert!(PartFile::open(&scratch.download(".soulseek-forged.resume", 10)).is_err());
}
