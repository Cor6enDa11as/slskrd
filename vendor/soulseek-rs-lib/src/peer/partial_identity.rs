//! Durable admission record, written before START_DOWNLOAD or payload writes.
//! Unix directory-relative operations reject symlinks, including ancestor paths.
use std::ffi::CString;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path};
use std::sync::atomic::{AtomicU64, Ordering};

const MAGIC: &[u8] = b"SLskResume\0\x01";
const MAX: usize = 1024 * 1024;
static SEQUENCE: AtomicU64 = AtomicU64::new(0);
#[cfg(test)]
thread_local! { static FAILURE: std::cell::Cell<Option<&'static str>> = const { std::cell::Cell::new(None) }; }
#[cfg(test)]
pub(super) fn fail_at(point: Option<&'static str>) {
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
        Ok(unsafe { File::from_raw_fd(fd) })
    }
}
pub(super) struct Directory(File);
impl Directory {
    pub(super) fn open(path: &Path, create: bool) -> io::Result<Self> {
        let mut dir = Self(File::open(if path.is_absolute() { "/" } else { "." })?);
        for component in path.components() {
            let name = match component {
                Component::Normal(name) => name,
                Component::RootDir | Component::CurDir => continue,
                _ => return Err(invalid()),
            };
            let name = cstr(name)?;
            if create {
                let rc = unsafe { libc::mkdirat(dir.0.as_raw_fd(), name.as_ptr(), 0o700) };
                if rc != 0 && io::Error::last_os_error().kind() != io::ErrorKind::AlreadyExists {
                    return Err(io::Error::last_os_error());
                }
            }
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
    pub(super) fn open_file(&self, name: &str, flags: i32) -> io::Result<File> {
        if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\\']) {
            return Err(invalid());
        }
        let name = cstr(std::ffi::OsStr::new(name))?;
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
    pub(super) fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        let from = cstr(std::ffi::OsStr::new(from))?;
        let to = cstr(std::ffi::OsStr::new(to))?;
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
    pub(super) fn remove(&self, name: &str) {
        if let Ok(name) = cstr(std::ffi::OsStr::new(name)) {
            unsafe {
                libc::unlinkat(self.0.as_raw_fd(), name.as_ptr(), 0);
            }
        }
    }
    pub(super) fn sync(&self) -> io::Result<()> {
        self.0.sync_all()
    }
    pub(super) fn lock(&self, basename: &str) -> io::Result<File> {
        let file = self.open_file(
            &format!(".soulseek-{}.lock", crate::utils::md5(basename)),
            libc::O_RDWR | libc::O_CREAT,
        )?;
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(file)
    }
    pub(super) fn partial(&self, name: &str) -> io::Result<File> {
        self.open_file(name, libc::O_WRONLY | libc::O_CREAT | libc::O_APPEND)
    }
}
fn manifest_name(basename: &str) -> String {
    format!(".soulseek-{}.resume", crate::utils::md5(basename))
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
    let checksum = crate::utils::md5(&format!(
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
    // Re-encoding with the requested full strings validates lengths, version,
    // ownership, and absence of trailing garbage without trusting stored lengths.
    if bytes.len() < 40 || bytes.len() > MAX {
        return Err(invalid());
    }
    let size = u64::from_le_bytes(
        bytes[bytes.len() - 40..bytes.len() - 32]
            .try_into()
            .unwrap(),
    );
    if bytes != encode(user, filename, size)? {
        return Err(invalid());
    }
    Ok(Some(size))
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
    let path =
        super::download_peer::part_path_for(user, filename, size, ".").ok_or_else(invalid)?;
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
    let path =
        super::download_peer::part_path_for(user, filename, size, ".").ok_or_else(invalid)?;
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

/// Caller holds the basename lock through the lifetime of the partial.
pub(super) fn admit(dir: &Directory, user: &str, filename: &str, size: u64) -> io::Result<()> {
    if let Some(old) = read(dir, user, filename)? {
        // Legacy partial names use only 32 hash bits. Never reuse a colliding
        // old-size partial when switching durable identities.
        if old != size
            && super::download_peer::part_path_for(user, filename, old, ".")
                == super::download_peer::part_path_for(user, filename, size, ".")
        {
            return Err(invalid());
        }
    }
    let name = manifest_name(basename(filename)?);
    let bytes = encode(user, filename, size)?;
    let temp = format!(
        ".soulseek-identity-{}-{}.tmp",
        std::process::id(),
        SEQUENCE.fetch_add(1, Ordering::Relaxed)
    );
    // Exclusive creation: a stale temp or symlink cannot be followed or truncated.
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
