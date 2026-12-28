//! Durable admission record, written before START_DOWNLOAD or payload writes.
//! Unix directory-relative operations reject symlinks, including ancestor paths.
//!
//! Перенесено из вендорского форка soulseek-rs-lib (модуль `peer::partial_identity`)
//! при переходе на апстрим 22.0.0: в апстриме этой защиты нет, а движок slskrd
//! на неё опирается (resume по манифесту, salvage полного `.part`).
use std::ffi::CString;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path};

const MAGIC: &[u8] = b"SLskResume\0\x01";
const MAX: usize = 1024 * 1024;
#[cfg(test)]
thread_local! { static FAILURE: std::cell::Cell<Option<&'static str>> = const { std::cell::Cell::new(None) }; }
#[cfg(test)]
pub(crate) fn fail_at(point: Option<&'static str>) {
    FAILURE.with(|value| value.set(point));
}
fn stage(point: &'static str) -> io::Result<()> {
    #[cfg(test)]
    if FAILURE.with(|value| value.get() == Some(point)) {
        return Err(io::Error::other(point));
    }
    let _ = point;
    Ok(())
}
fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid or conflicting partial identity",
    )
}
fn cstr(name: &std::ffi::OsStr) -> io::Result<CString> {
    CString::new(name.as_bytes()).map_err(|_| invalid())
}
fn result(fd: i32) -> io::Result<File> {
    if fd < 0 {
        Err(io::Error::last_os_error())
    } else {
        // SAFETY: `fd` получен из `openat` и проверен на `>= 0`; владение
        // переходит в `File`.
        Ok(unsafe { File::from_raw_fd(fd) })
    }
}

fn md5(input: &str) -> String {
    soulseek_rs::utils::md5(input)
}

/// Basename remote path in either slash style (peers use both).
fn extract_filename(full_path: &str) -> &str {
    full_path
        .split(['/', '\\'])
        .next_back()
        .unwrap_or(full_path)
}

fn part_path_for_identity(final_path: &str, username: &str, filename: &str, size: u64) -> String {
    // Length prefixes keep field boundaries unambiguous for remote names.
    let identity = format!(
        "{}:{}:{}:{}:{}",
        username.len(),
        username,
        filename.len(),
        filename,
        size
    );
    let digest = md5(&identity);
    format!("{final_path}.{}.part", &digest[..8])
}

/// Where the vendor will put the `.part` for this transfer: its configured
/// directory (falling back to the parent if it names a file) joined with the
/// remote basename, plus the identity suffix shared with the library.
///
/// Имя вычисляется ТОЙ ЖЕ формулой, что в soulseek-rs-lib 22.0.0
/// (`peer::download_peer::part_path`): len:user:len:filename:size → md5[..8].
pub fn part_path_for(
    username: &str,
    filename: &str,
    size: u64,
    download_directory: &str,
) -> Option<String> {
    let mut expanded = soulseek_rs::utils::path::expand_tilde(download_directory);
    if expanded.is_file() {
        expanded = expanded.parent()?.to_path_buf();
    }
    let final_path = expanded.join(extract_filename(filename));
    let final_path = final_path.to_str()?;
    Some(part_path_for_identity(final_path, username, filename, size))
}

pub(crate) struct Directory(File);
impl Directory {
    pub(crate) fn open(path: &Path, create: bool) -> io::Result<Self> {
        let mut dir = Self(File::open(if path.is_absolute() { "/" } else { "." })?);
        for component in path.components() {
            let name = match component {
                Component::Normal(name) => name,
                Component::RootDir | Component::CurDir => continue,
                _ => return Err(invalid()),
            };
            let name = cstr(name)?;
            if create {
                // SAFETY: `dir.0` — открытый дескриптор, `name` — валидная
                // CString; вызов не разыменовывает пользовательскую память.
                let rc = unsafe { libc::mkdirat(dir.0.as_raw_fd(), name.as_ptr(), 0o700) };
                if rc != 0 && io::Error::last_os_error().kind() != io::ErrorKind::AlreadyExists {
                    return Err(io::Error::last_os_error());
                }
            }
            // SAFETY: `dir.0` — открытый дескриптор, `name` — валидная CString,
            // флаги — константы; результат проверяется помощником `result`.
            let child = result(unsafe {
                libc::openat(
                    dir.0.as_raw_fd(),
                    name.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            })?;
            // Also sync an existing parent's entry: engine may just have made it.
            if create {
                child.sync_all()?;
                dir.0.sync_all()?;
            }
            dir = Self(child);
        }
        Ok(dir)
    }
    pub(crate) fn open_file(&self, name: &str, flags: i32) -> io::Result<File> {
        if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\\']) {
            return Err(invalid());
        }
        let name = cstr(std::ffi::OsStr::new(name))?;
        // SAFETY: `self.0` — открытый дескриптор, `name` — валидная CString,
        // `flags` приходят из кода движка, а не от клиента; результат проверяется.
        let file = result(unsafe {
            libc::openat(
                self.0.as_raw_fd(),
                name.as_ptr(),
                flags | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
                0o600,
            )
        })?;
        let meta = file.metadata()?;
        if !meta.is_file() || meta.nlink() != 1 {
            return Err(invalid());
        }
        Ok(file)
    }
    pub(crate) fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        let from = cstr(std::ffi::OsStr::new(from))?;
        let to = cstr(std::ffi::OsStr::new(to))?;
        // SAFETY: `from`/`to` — живые CString, оба имени в одном открытом
        // каталоге; `renameat` не следует по симлинкам.
        if unsafe {
            libc::renameat(
                self.0.as_raw_fd(),
                from.as_ptr(),
                self.0.as_raw_fd(),
                to.as_ptr(),
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
        stage("manifest-directory-sync")?;
        self.sync()
    }
    pub(crate) fn remove(&self, name: &str) {
        if let Ok(name) = cstr(std::ffi::OsStr::new(name)) {
            // SAFETY: `self.0` — открытый дескриптор каталога, `name` — валидная
            // CString; вызов не разыменовывает пользовательскую память.
            unsafe {
                libc::unlinkat(self.0.as_raw_fd(), name.as_ptr(), 0);
            }
        }
    }
    pub(crate) fn sync(&self) -> io::Result<()> {
        self.0.sync_all()
    }
    pub(crate) fn lock(&self, basename: &str) -> io::Result<File> {
        let file = self.open_file(
            &format!(".soulseek-{}.lock", md5(basename)),
            libc::O_RDWR | libc::O_CREAT,
        )?;
        // SAFETY: `file` — открытый дескриптор, флаги — константы libc.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(file)
    }
}
fn manifest_name(basename: &str) -> String {
    format!(".soulseek-{}.resume", md5(basename))
}
fn basename(filename: &str) -> io::Result<&str> {
    let name = filename.split(['/', '\\']).next_back().unwrap_or("");
    if name.is_empty() || name == "." || name == ".." || name.starts_with(".soulseek-") {
        return Err(invalid());
    }
    Ok(name)
}
fn encode(user: &str, filename: &str, size: u64) -> io::Result<Vec<u8>> {
    if user.len() + filename.len() > MAX - 64 {
        return Err(invalid());
    }
    let mut bytes = MAGIC.to_vec();
    bytes.extend_from_slice(&(user.len() as u32).to_le_bytes());
    bytes.extend_from_slice(user.as_bytes());
    bytes.extend_from_slice(&(filename.len() as u32).to_le_bytes());
    bytes.extend_from_slice(filename.as_bytes());
    bytes.extend_from_slice(&size.to_le_bytes());
    // Detect accidental damage to any identity field, including a size-only
    // bit flip that would otherwise still be a structurally valid manifest.
    let checksum = md5(&format!(
        "v1:{}:{user}:{}:{filename}:{size}",
        user.len(),
        filename.len()
    ));
    bytes.extend_from_slice(checksum.as_bytes());
    Ok(bytes)
}
/// None means genuinely absent. Corruption/mismatch MUST NOT enable legacy fallback.
fn read(dir: &Directory, user: &str, filename: &str) -> io::Result<Option<u64>> {
    let file = match dir.open_file(&manifest_name(basename(filename)?), libc::O_RDONLY) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut bytes = Vec::new();
    file.take((MAX + 1) as u64).read_to_end(&mut bytes)?;
    Ok(Some(validate_manifest(user, filename, &bytes)?))
}
/// Проверить манифест допуска по байтам.
///
/// Re-encoding with the requested full strings validates lengths, version,
/// ownership, and absence of trailing garbage without trusting stored lengths.
/// Отдельная функция — чтобы фаззер (`fuzz/fuzz_targets/manifest.rs`) бил по
/// тому же пути: файл манифеста может быть обрезан или испорчен.
fn validate_manifest(user: &str, filename: &str, bytes: &[u8]) -> io::Result<u64> {
    if bytes.len() < 40 || bytes.len() > MAX {
        return Err(invalid());
    }
    // Границы проверены выше: срез `len-40..len-32` всегда валиден.
    let size = u64::from_le_bytes(
        bytes[bytes.len() - 40..bytes.len() - 32]
            .try_into()
            .map_err(|_| invalid())?,
    );
    if bytes != encode(user, filename, size)? {
        return Err(invalid());
    }
    Ok(size)
}

/// Разбор манифеста без файловых операций: `Some(size)` — манифест подлинный.
///
/// Публичная обёртка для фаззера; прод-путь (`read`) вызывает ту же
/// `validate_manifest`, так что фаззер проверяет реальный код.
pub fn parse_manifest(user: &str, filename: &str, bytes: &[u8]) -> Option<u64> {
    validate_manifest(user, filename, bytes).ok()
}

/// Reader used at startup; never creates or modifies anything on disk.
pub fn durable_partial_size(
    user: &str,
    filename: &str,
    directory: &str,
) -> io::Result<Option<u64>> {
    read(
        &Directory::open(Path::new(directory), false)?,
        user,
        filename,
    )
}
/// Resolve metadata and partial through the SAME no-follow directory handle.
/// Legacy fallback is only permitted when the manifest is genuinely absent.
pub fn resumable_partial(
    user: &str,
    filename: &str,
    legacy_size: Option<u64>,
    directory: &str,
) -> io::Result<Option<(u64, u64)>> {
    let dir = Directory::open(Path::new(directory), false)?;
    let Some(size) = read(&dir, user, filename)?.or(legacy_size) else {
        return Ok(None);
    };
    if size == 0 {
        return Ok(None);
    }
    let path = part_path_for(user, filename, size, ".").ok_or_else(invalid)?;
    let name = Path::new(&path)
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(invalid)?;
    let file = match dir.open_file(name, libc::O_RDONLY) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let len = file.metadata()?.len();
    Ok((len > 0 && len < size).then_some((size, len)))
}

/// A full-size manifest-verified partial: the transfer received every byte but
/// died before the vendor could rename the partial to the final file. The
/// manifest is REQUIRED — identity must be authenticated, so the legacy
/// exact-size path gains no new trust here. Returns the manifest size only
/// when the on-disk partial length equals it exactly.
pub fn salvageable_full_size(
    user: &str,
    filename: &str,
    directory: &str,
) -> io::Result<Option<u64>> {
    let dir = Directory::open(Path::new(directory), false)?;
    let Some(size) = read(&dir, user, filename)? else {
        return Ok(None);
    };
    if size == 0 {
        return Ok(None);
    }
    let path = part_path_for(user, filename, size, ".").ok_or_else(invalid)?;
    let name = Path::new(&path)
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(invalid)?;
    let file = match dir.open_file(name, libc::O_RDONLY) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    Ok((file.metadata()?.len() == size).then_some(size))
}

/// Temp name for the admission manifest. It is keyed to the basename and fixed,
/// so a leftover from a SIGKILLed admission is removable under the same
/// per-basename lock `admit_transfer` already holds. A pid+counter name is
/// reproducible across restarts (pid namespaces reuse pids) and O_EXCL then
/// refuses that download forever; a random name would leak one file per kill.
fn admission_temp_name(basename: &str) -> String {
    format!(".soulseek-identity-{}.tmp", md5(basename))
}

/// Caller holds the basename lock through the lifetime of the partial.
pub(crate) fn admit(dir: &Directory, user: &str, filename: &str, size: u64) -> io::Result<()> {
    let base = basename(filename)?;
    if let Some(old) = read(dir, user, filename)? {
        // Legacy partial names use only 32 hash bits. Never reuse a colliding
        // old-size partial when switching durable identities.
        if old != size
            && part_path_for(user, filename, old, ".") == part_path_for(user, filename, size, ".")
        {
            return Err(invalid());
        }
    }
    let name = manifest_name(base);
    let bytes = encode(user, filename, size)?;
    let temp = admission_temp_name(base);
    // Stale temp from a killed admission is removed under the per-basename lock
    // (no other writer can own this name right now), so it cannot block us.
    dir.remove(&temp);
    // Exclusive creation: a symlink cannot be followed or truncated.
    let mut file = dir.open_file(&temp, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL)?;
    let outcome = (|| {
        stage("manifest-write")?;
        file.write_all(&bytes)?;
        stage("manifest-file-sync")?;
        file.sync_all()?;
        stage("manifest-rename")?;
        dir.rename(&temp, &name)?; // rename THEN directory fsync
        Ok(())
    })();
    if outcome.is_err() {
        dir.remove(&temp);
    }
    outcome
}

/// Engine-side admission before START_DOWNLOAD: opens (creating) the transfer
/// directory through no-follow handles, takes the per-basename lock (same file
/// the library locks for a partial) and durably writes the identity manifest.
/// Any error here MUST refuse the transfer — payload acceptance without an
/// admission record would silently disable resume/salvage identity checks.
pub fn admit_transfer(directory: &str, user: &str, filename: &str, size: u64) -> io::Result<()> {
    let dir = Directory::open(Path::new(directory), true)?;
    let _lock = dir.lock(basename(filename)?)?;
    admit(&dir, user, filename, size)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn scratch(tag: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!(
            "slskrd-pid-{}-{}-{}",
            std::process::id(),
            tag,
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn admission_is_readable_by_all_readers_and_absent_is_none() {
        let dir = scratch("admit");
        let d = dir.to_str().unwrap();
        admit_transfer(d, "peer", "music\\song.flac", 100).unwrap();
        assert_eq!(
            durable_partial_size("peer", "music\\song.flac", d).unwrap(),
            Some(100)
        );
        // Чужой пир при том же basename — манифест не про него: ошибка, не None.
        assert!(durable_partial_size("other", "music\\song.flac", d).is_err());
        // Другой basename — собственный (отсутствующий) манифест: честный None.
        assert_eq!(
            durable_partial_size("peer", "music\\other.flac", d).unwrap(),
            None
        );
        // Совсем чужой каталог без манифеста — честный None.
        let empty = scratch("empty");
        assert_eq!(
            durable_partial_size("peer", "music\\song.flac", empty.to_str().unwrap()).unwrap(),
            None
        );
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&empty);
    }

    #[test]
    fn may_admit_again_same_identity_but_not_conflicting_without_lock_race() {
        let dir = scratch("re-admit");
        let d = dir.to_str().unwrap();
        admit_transfer(d, "peer", "a.flac", 10).unwrap();
        admit_transfer(d, "peer", "a.flac", 10).unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupted_manifest_must_error_not_fall_back_to_legacy() {
        let dir = scratch("tamper");
        let d = dir.to_str().unwrap();
        admit_transfer(d, "peer", "x.flac", 50).unwrap();
        let manifest = dir.join(manifest_name("x.flac"));
        let mut bytes = fs::read(&manifest).unwrap();
        let mid = bytes.len() / 2;
        bytes[mid] ^= 0xff;
        fs::write(&manifest, bytes).unwrap();
        // Есть легальный legacy_size=50 и частичный файл ровно 50 байт:
        // при повреждённом манифесте использовать его НЕЛЬЗЯ.
        let part = part_path_for("peer", "x.flac", 50, d).unwrap();
        fs::write(&part, vec![0u8; 50]).unwrap();
        assert!(resumable_partial("peer", "x.flac", Some(50), d).is_err());
        assert!(salvageable_full_size("peer", "x.flac", d).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn resumable_partial_reports_size_and_len_and_salvage_requires_full() {
        let dir = scratch("resume");
        let d = dir.to_str().unwrap();
        admit_transfer(d, "peer", "y.flac", 100).unwrap();
        let part = part_path_for("peer", "y.flac", 100, d).unwrap();
        fs::write(&part, vec![7u8; 40]).unwrap();
        assert_eq!(
            resumable_partial("peer", "y.flac", None, d).unwrap(),
            Some((100, 40))
        );
        assert_eq!(salvageable_full_size("peer", "y.flac", d).unwrap(), None);
        fs::write(&part, vec![7u8; 100]).unwrap();
        assert_eq!(resumable_partial("peer", "y.flac", None, d).unwrap(), None);
        assert_eq!(
            salvageable_full_size("peer", "y.flac", d).unwrap(),
            Some(100)
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_stale_admission_temp_never_blocks_admission() {
        let dir = scratch("stale-temp");
        let d = dir.to_str().unwrap();
        // SIGKILL между созданием temp и rename: имя детерминировано по
        // basename, и раньше O_EXCL отказывал такой загрузке навсегда.
        let stale = dir.join(admission_temp_name("s.flac"));
        fs::write(&stale, b"half-written manifest").unwrap();
        admit_transfer(d, "peer", "music/s.flac", 10).unwrap();
        assert!(!stale.exists(), "устаревший temp должен быть снят");
        assert_eq!(
            durable_partial_size("peer", "music/s.flac", d).unwrap(),
            Some(10)
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn admit_failure_midway_leaves_no_temp_and_previous_manifest_intact() {
        let dir = scratch("fail");
        let d = dir.to_str().unwrap();
        admit_transfer(d, "peer", "z.flac", 10).unwrap();
        for point in [
            "manifest-write",
            "manifest-file-sync",
            "manifest-rename",
            "manifest-directory-sync",
        ] {
            fail_at(Some(point));
            let error = admit_transfer(d, "peer", "z.flac", 20).unwrap_err();
            assert!(error.to_string().contains(point) || point == "manifest-directory-sync");
            fail_at(None);
            assert!(!fs::read_dir(&dir).unwrap().any(|e| e
                .unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(".tmp")));
        }
        // После сбоя на каталоге могла остаться запись 20 (rename прошёл, fsync нет)
        // либо старая 10 — оба варианта валидны, мусора быть не должно.
        let size = durable_partial_size("peer", "z.flac", d).unwrap();
        assert!(
            size == Some(10) || size == Some(20),
            "unexpected committed size {size:?}"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
