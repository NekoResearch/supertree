#[rustfmt::skip]
use std::{fs::{File, OpenOptions}, io, os::fd::AsRawFd, path::Path};
use crate::util::{Res, ensure_parent, fail};
#[rustfmt::skip]
unsafe extern "C" { fn flock(fd: i32, operation: i32) -> i32; }
const LOCK_EX: i32 = 2;
const LOCK_NB: i32 = 4;
const LOCK_UN: i32 = 8;
#[rustfmt::skip]
pub struct FileLock { _file: File }
#[rustfmt::skip]
impl Drop for FileLock { fn drop(&mut self) { let _ = unsafe { flock(self._file.as_raw_fd(), LOCK_UN) }; } }
#[rustfmt::skip]
impl FileLock {
    pub fn acquire(path: &Path) -> Res<Self> {
        let file = open_lock(path)?;
        lock_result(&file, LOCK_EX).map_err(|e| format!("lock {}: {e}", path.display()))?; Ok(Self { _file: file })
    }
    pub fn try_acquire_existing_wait(path: &Path, wait_ms: u32) -> Res<Option<Self>> {
        assert!(path.is_absolute()); assert!(wait_ms <= 60_000);
        let file = match OpenOptions::new().read(true).write(true).open(path) {
            Ok(file) => file, Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return fail(format!("open lock {}: {e}", path.display())),
        };
        for _ in 0..wait_ms / 20 {
            if try_lock(&file, path)? { return Ok(Some(Self { _file: file })); }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        Ok(try_lock(&file, path)?.then_some(Self { _file: file }))
    }
    pub fn try_acquire(path: &Path) -> Res<Option<Self>> {
        let file = open_lock(path)?;
        Ok(try_lock(&file, path)?.then_some(Self { _file: file }))
    }
}
#[rustfmt::skip]
fn lock_result(file: &File, operation: i32) -> io::Result<()> {
    let rc = unsafe { flock(file.as_raw_fd(), operation) };
    if rc == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}
#[rustfmt::skip]
fn try_lock(file: &File, path: &Path) -> Res<bool> {
    match lock_result(file, LOCK_EX | LOCK_NB) {
        Ok(()) => Ok(true), Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(false),
        Err(e) => fail(format!("lock {}: {e}", path.display())),
    }
}
#[rustfmt::skip]
fn open_lock(path: &Path) -> Res<File> {
    assert!(path.is_absolute()); ensure_parent(path)?;
    let mut o = OpenOptions::new();
    o.create(true).read(true).write(true).truncate(false);
    o.open(path).map_err(|e| format!("open lock {}: {e}", path.display()))
}
