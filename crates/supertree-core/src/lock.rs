use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::path::Path;

use crate::util::{Res, ensure_parent, fail};

unsafe extern "C" {
    fn flock(fd: i32, operation: i32) -> i32;
}

const LOCK_EX: i32 = 2;
const LOCK_NB: i32 = 4;
const LOCK_UN: i32 = 8;

pub struct FileLock {
    _file: File,
}

impl Drop for FileLock {
    fn drop(&mut self) {
        let _ = unsafe { flock(self._file.as_raw_fd(), LOCK_UN) };
    }
}

impl FileLock {
    pub fn acquire(path: &Path) -> Res<Self> {
        assert!(path.is_absolute());
        ensure_parent(path)?;
        let file = open_lock(path)?;
        let rc = unsafe { flock(file.as_raw_fd(), LOCK_EX) };
        if rc != 0 {
            return Err(format!(
                "lock {}: {}",
                path.display(),
                io::Error::last_os_error()
            ));
        }
        Ok(Self { _file: file })
    }

    pub fn try_acquire_existing_wait(path: &Path, wait_ms: u32) -> Res<Option<Self>> {
        assert!(path.is_absolute());
        assert!(wait_ms <= 60_000);
        let file = match OpenOptions::new().read(true).write(true).open(path) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return fail(format!("open lock {}: {e}", path.display())),
        };
        let attempts = wait_ms / 20 + 1;
        for attempt in 0..attempts {
            let rc = unsafe { flock(file.as_raw_fd(), LOCK_EX | LOCK_NB) };
            if rc == 0 {
                return Ok(Some(Self { _file: file }));
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::WouldBlock {
                return Err(format!("lock {}: {error}", path.display()));
            }
            if attempt + 1 < attempts {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        }
        Ok(None)
    }

    pub fn try_acquire(path: &Path) -> Res<Option<Self>> {
        assert!(path.is_absolute());
        ensure_parent(path)?;
        let file = open_lock(path)?;
        let rc = unsafe { flock(file.as_raw_fd(), LOCK_EX | LOCK_NB) };
        if rc == 0 {
            return Ok(Some(Self { _file: file }));
        }
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::WouldBlock {
            return Ok(None);
        }
        Err(format!("lock {}: {error}", path.display()))
    }
}

fn open_lock(path: &Path) -> Res<File> {
    assert!(path.is_absolute());
    OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(path)
        .map_err(|e| format!("open lock {}: {e}", path.display()))
}
