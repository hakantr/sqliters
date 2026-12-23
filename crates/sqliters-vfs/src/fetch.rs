//! Unix `xFetch` / `xUnfetch` and `SQLITE_FCNTL_MMAP_SIZE` (os_unix.c).
use std::fs::File;
use std::sync::{Arc, Mutex, MutexGuard};

use crate::{FetchPage, sys};
use sqliters_types::{ErrorCode, Result, SqliteError, extended};

#[derive(Default)]
pub(crate) struct FetchState {
    /// `pFd->zPath`, for the log line of a failed `mmap()`.
    path: String,
    limit: i64,
    chunk_size: u64,
    mapping: Option<sys::unix::ReadMapping>,
    usable_len: u64,
    outstanding: usize,
}

fn lock(state: &Mutex<FetchState>) -> Result<MutexGuard<'_, FetchState>> {
    state
        .lock()
        .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned fetch state"))
}

impl FetchState {
    pub(crate) fn new(path: String) -> Self {
        Self { path, ..Self::default() }
    }

    fn map(&mut self, file: &File, size_hint: Option<u64>) -> Result<()> {
        debug_assert_eq!(self.outstanding, 0);
        let file_size = match size_hint {
            Some(size) => size,
            // unixMapfile: "if( nMap<0 ){ ... osFstat(pFd->h, &statbuf)" (os_unix.c:5700)
            None => sys::unix::fstat(file)
                .map_err(|e| {
                    crate::store_last_errno(&e);
                    SqliteError::with_extended(extended::SQLITE_IOERR_FSTAT, ErrorCode::IoErr.as_str())
                })?
                .len(),
        };
        let size = file_size.min(self.limit as u64);
        if size != 0 {
            self.mapping = match sys::unix::ReadMapping::map(file, size as usize) {
                Ok(m) => Some(m),
                Err(err) => {
                    // unixRemapfile (os_unix.c:5650): "unixLogError(SQLITE_OK, zErr,
                    // pFd->zPath); pFd->mmapSizeMax = 0;" - mapping failure is not a read
                    // error. Disable subsequent mapping attempts and let the pager use xRead.
                    crate::unix_log_error(0, "mmap", &self.path, 5650, &err);
                    self.limit = 0;
                    None
                }
            };
        }
        self.usable_len = self.mapping.as_ref().map_or(0, |m| m.len() as u64);
        Ok(())
    }
}

pub(crate) fn set_limit(state: &Mutex<FetchState>, file: &File, requested: i64) -> Result<i64> {
    let mut state = lock(state)?;
    let old = state.limit;
    let requested = requested.min(crate::SQLITE_MAX_MMAP_SIZE);
    // os_unix.c:4243: an outstanding fetch vetoes the update, not just remapping.
    if requested >= 0 && requested != old && state.outstanding == 0 {
        state.limit = requested;
        if state.usable_len != 0 {
            state.mapping = None;
            state.usable_len = 0;
            state.map(file, None)?;
        }
    }
    Ok(old)
}

struct Lease(Arc<Mutex<FetchState>>);

impl Drop for Lease {
    fn drop(&mut self) {
        // No user code executes under this mutex. Recover the count even if a
        // previous operation unwound while holding it.
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        debug_assert!(state.outstanding > 0);
        state.outstanding -= 1;
    }
}

fn available(state: &mut FetchState, file: &File, offset: u64, amount: usize) -> Result<bool> {
    if state.limit <= 0 {
        return Ok(false);
    }
    if state.mapping.is_none() {
        state.map(file, None)?;
    }
    // unixFetch requires at least 256 bytes of addressable EOF padding.
    Ok(offset.checked_add(amount as u64).and_then(|n| n.checked_add(256))
        .is_some_and(|end| end <= state.usable_len))
}

pub(crate) fn fetch(
    shared: &Arc<Mutex<FetchState>>,
    file: &File,
    offset: u64,
    amount: usize,
) -> Result<Option<FetchPage>> {
    let mut state = lock(shared)?;
    if !available(&mut state, file, offset, amount)? {
        return Ok(None);
    }
    let data = state.mapping.as_ref().unwrap().copy(offset as usize, amount);
    state.outstanding += 1;
    Ok(Some(FetchPage::new(data, Box::new(Lease(Arc::clone(shared))))))
}

pub(crate) struct RangeLease {
    lease: Lease,
    offset: usize,
    len: usize,
}

impl RangeLease {
    fn copy_offset(&self, offset: usize, amount: usize, usable_len: u64) -> Result<usize> {
        if offset > self.len || amount > self.len - offset
            || (self.offset + offset + amount) as u64 > usable_len
        {
            return Err(SqliteError::misuse("fetch range out of bounds"));
        }
        Ok(self.offset + offset)
    }

    pub(crate) fn copy_into(&self, offset: usize, output: &mut [u8]) -> Result<()> {
        let state = lock(&self.lease.0)?;
        let at = self.copy_offset(offset, output.len(), state.usable_len)?;
        state.mapping.as_ref().unwrap().copy_into(at, output);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn copy_through_kernel(&self, offset: usize, output: &mut [u8]) -> Result<()> {
        let state = lock(&self.lease.0)?;
        let at = self.copy_offset(offset, output.len(), state.usable_len)?;
        state.mapping.as_ref().unwrap().copy_through_kernel(at, output)
    }
}

pub(crate) fn fetch_range(
    shared: &Arc<Mutex<FetchState>>,
    file: &File,
    offset: u64,
    amount: usize,
) -> Result<Option<RangeLease>> {
    let mut state = lock(shared)?;
    if !available(&mut state, file, offset, amount)? {
        return Ok(None);
    }
    state.outstanding += 1;
    Ok(Some(RangeLease { lease: Lease(Arc::clone(shared)), offset: offset as usize, len: amount }))
}

/// `unixRead` (`sqlite/src/os_unix.c:3553-3568`): serve as much of `[offset, offset + buf.len())`
/// as lies within the active memory mapping (`pMapRegion` / `mmapSize`), returning the number of
/// leading bytes filled. When all bytes are filled, `seekAndRead` is skipped.
pub(crate) fn read_mapped(
    shared: &Mutex<FetchState>,
    buf: &mut [u8],
    offset: u64,
) -> Result<usize> {
    if buf.is_empty() {
        return Ok(0);
    }
    let state = lock(shared)?;
    if offset >= state.usable_len {
        return Ok(0);
    }
    let Some(mapping) = state.mapping.as_ref() else {
        return Ok(0);
    };
    let avail = (state.usable_len - offset) as usize;
    let n_copy = buf.len().min(avail);
    mapping.copy_into(offset as usize, &mut buf[..n_copy]);
    Ok(n_copy)
}

/// True when `[offset, offset + len)` lies entirely inside the active memory mapping, matching
/// `os_unix.c:3556-3559` (`unixRead` returning `SQLITE_OK` before `seekAndRead`).
pub(crate) fn is_fully_mapped(shared: &Mutex<FetchState>, offset: u64, len: usize) -> bool {
    let Ok(state) = shared.lock() else {
        return false;
    };
    state.mapping.is_some()
        && offset
            .checked_add(len as u64)
            .is_some_and(|end| end <= state.usable_len)
}

pub(crate) fn set_chunk_size(shared: &Mutex<FetchState>, size: u32) -> Result<()> {
    lock(shared)?.chunk_size = u64::from(size);
    Ok(())
}

/// Unix fcntlSizeHint. With a chunk size, the pinned C build touches the last
/// byte of filesystem blocks while extending the file to a rounded size.
pub(crate) fn size_hint(shared: &Mutex<FetchState>, file: &File, size: u64) -> Result<()> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::MetadataExt;

    let mut state = lock(shared)?;
    let chunk = state.chunk_size;
    if chunk != 0 {
        let ioerr = extended::SQLITE_IOERR_WRITE;
        // fcntlSizeHint: "if( osFstat(pFile->h, &buf) ){ return SQLITE_IOERR_FSTAT;" (os_unix.c:4074)
        let metadata = sys::unix::fstat(file).map_err(|error| {
            crate::store_last_errno(&error);
            SqliteError::with_extended(extended::SQLITE_IOERR_FSTAT, ErrorCode::IoErr.as_str())
        })?;
        let rounded = size.div_ceil(chunk).checked_mul(chunk)
            .ok_or_else(|| SqliteError::with_extended(ioerr, ErrorCode::IoErr.as_str()))?;
        let block = metadata.blksize().max(1);
        let mut offset = metadata.len();
        while offset < rounded {
            let last = offset.saturating_add(block - offset % block).min(rounded) - 1;
            sys::unix::pwrite_all(file, &[0], last, ioerr).map_err(|error|
                SqliteError::with_extended(ioerr, error.message))?;
            offset = last + 1;
        }
    }
    if state.limit <= 0 || size <= state.usable_len {
        return Ok(());
    }
    if chunk == 0 {
        sys::unix::ftruncate_fd(file.as_raw_fd(), size, extended::SQLITE_IOERR_TRUNCATE)?;
    }
    // unixMapfile may extend the mapping only when there are no live leases.
    if state.outstanding == 0 && size.min(state.limit as u64) > state.usable_len {
        state.mapping = None;
        state.usable_len = 0;
        state.map(file, Some(size))?;
    }
    Ok(())
}

pub(crate) fn write_private_sorter(
    shared: &Mutex<FetchState>,
    file: &File,
    buf: &[u8],
    offset: u64,
) -> Result<()> {
    // Serialize owned sorter reads with same-handle writes, including mapped range copies.
    let _guard = lock(shared)?;
    sys::unix::pwrite_all(file, buf, offset, extended::SQLITE_IOERR_WRITE)
}

pub(crate) fn truncate(
    shared: &Mutex<FetchState>,
    file: &File,
    size: u64,
) -> Result<()> {
    use std::os::fd::AsRawFd;

    // unixTruncate shortens the usable part of a mapping. Keep the original
    // length for munmap and outstanding leases, and serialize with xFetch.
    let mut state = lock(shared)?;
    // unixTruncate(): "if( pFile->szChunk>0 ){ nByte = ((nByte + pFile->szChunk - 1)/pFile->szChunk)
    // * pFile->szChunk; }"
    let chunk = state.chunk_size;
    let size = if chunk > 0 { size.div_ceil(chunk).saturating_mul(chunk) } else { size };
    sys::unix::ftruncate_fd(file.as_raw_fd(), size, extended::SQLITE_IOERR_TRUNCATE)?;
    state.usable_len = state.usable_len.min(size);
    Ok(())
}

pub(crate) fn unfetch_all(shared: &Mutex<FetchState>) -> Result<()> {
    let mut state = lock(shared)?;
    if state.outstanding != 0 {
        return Err(SqliteError::misuse("cannot unmap outstanding fetch pages"));
    }
    state.mapping = None;
    state.usable_len = 0;
    Ok(())
}


#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::sync::mpsc::{RecvTimeoutError, sync_channel};
    use std::time::Duration;

    #[test]
    fn private_sorter_write_waits_for_the_fetch_lock() {
        let (_, file) = sys::unix::open_anonymous_temp().unwrap();
        let Some(file) = file else {
            return; // This filesystem uses the named fallback.
        };
        let shared = Arc::new(Mutex::new(FetchState::default()));
        set_limit(&shared, &file, 8192).unwrap();
        size_hint(&shared, &file, 4096).unwrap();
        let range = fetch_range(&shared, &file, 0, 1024).unwrap().unwrap();

        std::thread::scope(|scope| {
            let guard = lock(&shared).unwrap();
            let (started, start) = sync_channel(0);
            let (done, completed) = sync_channel(1);
            let file = &file;
            let shared = &shared;
            scope.spawn(move || {
                started.send(()).unwrap();
                done.send(write_private_sorter(shared, file, &[57; 16], 500)).unwrap();
            });
            start.recv().unwrap();
            assert!(matches!(
                completed.recv_timeout(Duration::from_millis(25)),
                Err(RecvTimeoutError::Timeout)
            ));
            drop(guard);
            completed.recv().unwrap().unwrap();
        });

        let mut bytes = [0; 16];
        range.copy_into(500, &mut bytes).unwrap();
        assert_eq!(bytes, [57; 16]);
    }
}
