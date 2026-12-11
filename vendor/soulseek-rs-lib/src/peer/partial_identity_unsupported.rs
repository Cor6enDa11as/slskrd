//! Durable partial admission requires Unix openat/O_NOFOLLOW and directory fsync.
//! Keep non-Unix builds explicit and fail closed, never claim durable admission.
use std::{fs::File, io, path::Path};
fn unsupported() -> io::Error { io::Error::new(io::ErrorKind::Unsupported, "durable partial identity requires Unix") }
pub(super) struct Directory;
impl Directory {
    pub(super) fn open(_: &Path, _: bool) -> io::Result<Self> { Err(unsupported()) }
    pub(super) fn lock(&self, _: &str) -> io::Result<File> { Err(unsupported()) }
    pub(super) fn partial(&self, _: &str) -> io::Result<File> { Err(unsupported()) }
    pub(super) fn rename(&self, _: &str, _: &str) -> io::Result<()> { Err(unsupported()) }
    pub(super) fn sync(&self) -> io::Result<()> { Err(unsupported()) }
    pub(super) fn remove(&self, _: &str) {}
}
pub fn durable_partial_size(_: &str, _: &str, _: &str) -> io::Result<Option<u64>> { Err(unsupported()) }
pub fn resumable_partial(_: &str, _: &str, _: Option<u64>, _: &str) -> io::Result<Option<(u64, u64)>> { Err(unsupported()) }
pub fn salvageable_full_size(_: &str, _: &str, _: &str) -> io::Result<Option<u64>> { Err(unsupported()) }
pub(super) fn admit(_: &Directory, _: &str, _: &str, _: u64) -> io::Result<()> { Err(unsupported()) }
