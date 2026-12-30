//! Shared publication locks for local split stores. The lock file is stable: unlinking
//! it could let two processes lock different inodes for the same scope.
use crate::StoreError;
use std::fs::{self, OpenOptions};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

pub(crate) struct OsFileLock {
    file: fs::File,
}

impl OsFileLock {
    #[cfg(feature = "fs")]
    pub(crate) fn lock_exclusive(path: &Path) -> Result<Self, StoreError> {
        Self::acquire(path, true, false)
    }

    fn acquire(path: &Path, exclusive: bool, nonblocking: bool) -> Result<Self, StoreError> {
        #[cfg(not(any(unix, windows)))]
        return Err(StoreError::Io(ErrorKind::Unsupported.into()));
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            const LOCK_SH: i32 = 1;
            const LOCK_EX: i32 = 2;
            const LOCK_NB: i32 = 4;
            let mode = if exclusive { LOCK_EX } else { LOCK_SH };
            let flags = if nonblocking { mode | LOCK_NB } else { mode };
            extern "C" {
                fn flock(fd: i32, operation: i32) -> i32;
            }
            let fd = file.as_raw_fd();
            loop {
                let rc = unsafe { flock(fd, flags) };
                if rc == 0 {
                    break;
                }
                let err = std::io::Error::last_os_error();
                if err.kind() != ErrorKind::Interrupted {
                    return Err(StoreError::Io(err));
                }
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            const LOCKFILE_EXCLUSIVE_LOCK: u32 = 2;
            const LOCKFILE_FAIL_IMMEDIATELY: u32 = 1;
            let mut flags = if exclusive {
                LOCKFILE_EXCLUSIVE_LOCK
            } else {
                0
            };
            if nonblocking {
                flags |= LOCKFILE_FAIL_IMMEDIATELY;
            }
            #[repr(C)]
            struct Overlapped {
                internal: usize,
                internal_high: usize,
                offset: u32,
                offset_high: u32,
                h_event: *mut std::ffi::c_void,
            }
            extern "system" {
                fn LockFileEx(
                    h_file: *mut std::ffi::c_void,
                    dw_flags: u32,
                    dw_reserved: u32,
                    n_number_of_bytes_to_lock_low: u32,
                    n_number_of_bytes_to_lock_high: u32,
                    lp_overlapped: *mut Overlapped,
                ) -> i32;
            }
            let mut overlapped = Overlapped {
                internal: 0,
                internal_high: 0,
                offset: 0,
                offset_high: 0,
                h_event: std::ptr::null_mut(),
            };
            let ok = unsafe { LockFileEx(file.as_raw_handle(), flags, 0, 1, 0, &mut overlapped) };
            if ok == 0 {
                let err = std::io::Error::last_os_error();
                if nonblocking && err.raw_os_error() == Some(33) {
                    // ERROR_LOCK_VIOLATION
                    return Err(StoreError::Io(ErrorKind::WouldBlock.into()));
                }
                return Err(StoreError::Io(err));
            }
        }
        Ok(Self { file })
    }
}

impl Drop for OsFileLock {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            const LOCK_UN: i32 = 8;
            extern "C" {
                fn flock(fd: i32, operation: i32) -> i32;
            }
            let _ = unsafe { flock(self.file.as_raw_fd(), LOCK_UN) };
        }
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            #[repr(C)]
            struct Overlapped {
                internal: usize,
                internal_high: usize,
                offset: u32,
                offset_high: u32,
                h_event: *mut std::ffi::c_void,
            }
            extern "system" {
                fn UnlockFileEx(
                    h_file: *mut std::ffi::c_void,
                    dw_reserved: u32,
                    n_number_of_bytes_to_unlock_low: u32,
                    n_number_of_bytes_to_unlock_high: u32,
                    lp_overlapped: *mut Overlapped,
                ) -> i32;
            }
            let mut overlapped = Overlapped {
                internal: 0,
                internal_high: 0,
                offset: 0,
                offset_high: 0,
                h_event: std::ptr::null_mut(),
            };
            let _ = unsafe { UnlockFileEx(self.file.as_raw_handle(), 0, 1, 0, &mut overlapped) };
        }
    }
}

/// A writer can use a decorator on either side of a split store. Take both
/// available locks in a fixed order. A failed try never retains a partial set.
pub(crate) async fn publication_locks(
    mut paths: Vec<PathBuf>,
    sweep: bool,
) -> Result<Option<Vec<OsFileLock>>, StoreError> {
    if paths.is_empty() {
        return Ok(Some(Vec::new()));
    }
    paths.sort();
    paths.dedup();
    loop {
        let (result, returned_paths) = tokio::task::spawn_blocking(move || {
            let result = paths
                .iter()
                .map(|path| OsFileLock::acquire(path, sweep, true))
                .collect::<Result<Vec<_>, _>>();
            (result, paths)
        })
        .await
        .map_err(|e| StoreError::Internal(e.to_string()))?;
        match result {
            Ok(locks) => return Ok(Some(locks)),
            Err(StoreError::Io(e)) if e.kind() == ErrorKind::WouldBlock => {
                if sweep {
                    return Ok(None);
                }
                paths = returned_paths;
                // Yield the blocking worker between short retries so GC can complete its I/O.
                tokio::task::spawn_blocking(|| {
                    std::thread::sleep(std::time::Duration::from_millis(5))
                })
                .await
                .map_err(|e| StoreError::Internal(e.to_string()))?;
            }
            Err(err) => return Err(err),
        }
    }
}
