//! RBU VFS shim (`sqlite/ext/rbu/sqlite3rbu.c:4650-5576`).
//!
//! Pure safe Rust (`#![forbid(unsafe_code)]`) implementation of the Resumable Bulk Update (RBU)
//! VFS layer:
//! - Tracks page-1 change counter (`iCookie`) and write version (`iWriteVer`) on `MAIN_DB` I/O.
//! - Redirects `*-wal` access/open to `*-oal` during `RBU_STAGE_OAL`, using heap-backed 32 KiB
//!   SHM chunks so no `*-shm` file is created on disk.
//! - Rejects `EXCLUSIVE` locks on target DBs (except in `RBU_STAGE_DONE`) and `bNolock` handles
//!   so `sqlite3_close()` never auto-checkpoints an in-progress RBU.
//! - Captures `(wal_frame -> db_page)` mappings and retains SHM `WRITE`/`CKPT`/`READ0` locks
//!   during `RBU_STAGE_CAPTURE`, aborting `PRAGMA main.wal_checkpoint = restart` with
//!   `SQLITE_NOTICE_RBU` on `xSync`.
//! - Supports `rbu_memory=1` anonymous temp target DB + page-1 header synthesis for RBU VACUUM.
//! - Tracks aggregate temporary file bytes (`szTemp` / `szTempLimit`) on `DELETEONCLOSE` files.
#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, Weak};

use sqliters_types::{ErrorCode, LockGeometry, Result, SqliteError, extended};

use crate::shm::mapping::{MapView, MemRegionWords, SHM_CHUNK_SIZE, ShmChunk};
use crate::shm::{
    ShmBackend, ShmDmsState, ShmLockKind, WAL_CKPT_LOCK, WAL_CKPT_NBACKFILL_OFFSET,
    WAL_READ_LOCK_BASE, WAL_SHM_NLOCK, WAL_WRITE_LOCK, WalShm,
};
use crate::{
    LockLevel, OpenFlags, ShmOpenOptions, SyncFlags, Vfs, VfsFile, open_uri_params, uri_boolean,
    vfs_find, vfs_register, vfs_unregister,
};

/// `RBU_STAGE_*` (`sqlite3rbu.c:302-307`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub enum RbuStage {
    None = 0,
    Oal = 1,
    Move = 2,
    Capture = 3,
    Ckpt = 4,
    Done = 5,
}

impl RbuStage {
    pub fn from_i32(v: i32) -> Option<Self> {
        match v {
            0 => Some(Self::None),
            1 => Some(Self::Oal),
            2 => Some(Self::Move),
            3 => Some(Self::Capture),
            4 => Some(Self::Ckpt),
            5 => Some(Self::Done),
            _ => None,
        }
    }
}

/// One WAL-frame -> DB-page copy entry captured during `RBU_STAGE_CAPTURE`
/// (`RbuFrame`, `sqlite3rbu.c:295-298`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RbuFrame {
    pub wal_frame: u32,
    pub db_page: u32,
}

/// Shared state bridged between `Sqlite3Rbu` (`sqliters-core`) and `RbuVfs`/`RbuFile` (`sqliters-vfs`).
pub struct RbuVfsBridge {
    inner: Mutex<RbuBridgeInner>,
}

struct RbuBridgeInner {
    is_vacuum: bool,
    stage: RbuStage,
    rc: i32,
    oal_sz: i64,
    sz_temp: i64,
    sz_temp_limit: i64,
    m_lock: u32,
    pgsz: i32,
    frames: Vec<RbuFrame>,
    _frames_mem: Option<sqliters_types::membudget::MemGuard>,
    max_frame: u32,
    n_rbu: i32,
    rbu_main_path: Option<PathBuf>,
    rbu_main_8_3: bool,
    target_fd: Option<Arc<RbuFileState>>,
    rbu_fd: Option<Arc<RbuFileState>>,
}

impl RbuVfsBridge {
    pub fn new(is_vacuum: bool) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(RbuBridgeInner {
                is_vacuum,
                stage: RbuStage::None,
                rc: ErrorCode::Ok as i32,
                oal_sz: 0,
                sz_temp: 0,
                sz_temp_limit: 0,
                m_lock: 0,
                pgsz: 0,
                frames: Vec::new(),
                _frames_mem: None,
                max_frame: 0,
                n_rbu: 0,
                rbu_main_path: None,
                rbu_main_8_3: false,
                target_fd: None,
                rbu_fd: None,
            }),
        })
    }

    pub fn is_vacuum(&self) -> bool {
        self.inner.lock().map(|g| g.is_vacuum).unwrap_or(false)
    }

    pub fn stage(&self) -> RbuStage {
        self.inner.lock().map(|g| g.stage).unwrap_or(RbuStage::None)
    }

    pub fn set_stage(&self, stage: RbuStage) {
        if let Ok(mut g) = self.inner.lock() {
            g.stage = stage;
            if stage == RbuStage::Done
                && let Some(ref tfd) = g.target_fd
            {
                tfd.set_hold_exclusive(false);
            }
        }
    }

    pub fn rc(&self) -> i32 {
        self.inner
            .lock()
            .map(|g| g.rc)
            .unwrap_or(ErrorCode::Internal as i32)
    }

    pub fn set_rc(&self, rc: i32) {
        if let Ok(mut g) = self.inner.lock() {
            g.rc = rc;
        }
    }

    pub fn oal_sz(&self) -> i64 {
        self.inner.lock().map(|g| g.oal_sz).unwrap_or(0)
    }

    pub fn set_oal_sz(&self, sz: i64) {
        if let Ok(mut g) = self.inner.lock() {
            g.oal_sz = sz;
        }
    }

    pub fn sz_temp(&self) -> i64 {
        self.inner.lock().map(|g| g.sz_temp).unwrap_or(0)
    }

    pub fn sz_temp_limit(&self) -> i64 {
        self.inner.lock().map(|g| g.sz_temp_limit).unwrap_or(0)
    }

    pub fn set_sz_temp_limit(&self, limit: i64) -> i64 {
        if let Ok(mut g) = self.inner.lock() {
            if limit >= 0 {
                g.sz_temp_limit = limit;
            }
            g.sz_temp_limit
        } else {
            0
        }
    }

    pub fn set_rbu_main_path(&self, path: Option<PathBuf>, enable_8_3: bool) {
        if let Ok(mut g) = self.inner.lock() {
            g.rbu_main_path = path;
            g.rbu_main_8_3 = enable_8_3;
        }
    }

    pub fn reset_rbucnt(&self) {
        if let Ok(mut g) = self.inner.lock() {
            g.n_rbu = 0;
            g.rbu_fd = None;
        }
    }

    pub fn n_rbu(&self) -> i32 {
        self.inner.lock().map(|g| g.n_rbu).unwrap_or(0)
    }

    pub fn target_fd(&self) -> Option<Arc<RbuFileState>> {
        self.inner.lock().ok().and_then(|g| g.target_fd.clone())
    }

    pub fn rbu_fd(&self) -> Option<Arc<RbuFileState>> {
        self.inner.lock().ok().and_then(|g| g.rbu_fd.clone())
    }

    pub fn clear_fds(&self) {
        if let Ok(mut g) = self.inner.lock() {
            g.target_fd = None;
            g.rbu_fd = None;
        }
    }

    pub fn reset_capture(&self) {
        if let Ok(mut g) = self.inner.lock() {
            g.frames.clear();
            g._frames_mem = None;
            g.max_frame = 0;
            g.pgsz = 0;
        }
    }

    pub fn frames_len(&self) -> usize {
        self.inner.lock().map(|g| g.frames.len()).unwrap_or(0)
    }

    pub fn frame_at(&self, idx: usize) -> Option<RbuFrame> {
        self.inner.lock().ok().and_then(|g| g.frames.get(idx).copied())
    }

    pub fn pgsz(&self) -> i32 {
        self.inner.lock().map(|g| g.pgsz).unwrap_or(0)
    }

    pub fn max_frame(&self) -> u32 {
        self.inner.lock().map(|g| g.max_frame).unwrap_or(0)
    }

    /// `rbuUpdateTempSize` (`sqlite3rbu.c:4697-4705`).
    fn update_temp_size(&self, file_sz: &AtomicU64, new_sz: i64) -> Result<()> {
        let mut g = self
            .inner
            .lock()
            .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned RbuVfsBridge"))?;
        let old_sz = file_sz.swap(new_sz.max(0) as u64, Ordering::Relaxed) as i64;
        g.sz_temp += new_sz - old_sz;
        if g.sz_temp < 0 {
            g.sz_temp = 0;
        }
        if g.sz_temp_limit > 0 && g.sz_temp > g.sz_temp_limit {
            return Err(SqliteError::new(
                ErrorCode::Full,
                "database or disk is full",
            ));
        }
        Ok(())
    }

    /// `rbuCaptureWalRead` (`sqlite3rbu.c:3237-3261`).
    fn capture_wal_read(&self, offset: u64, amt: usize) -> Result<()> {
        const M_REQ: u32 =
            (1 << WAL_WRITE_LOCK) | (1 << WAL_CKPT_LOCK) | (1 << WAL_READ_LOCK_BASE);
        let mut g = self
            .inner
            .lock()
            .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned RbuVfsBridge"))?;
        if g.m_lock != M_REQ {
            g.rc = ErrorCode::Busy as i32;
            return Err(SqliteError::with_extended(
                extended::SQLITE_NOTICE_RBU,
                "rbu capture lock contention",
            ));
        }
        g.pgsz = amt as i32;
        let i_frame = (((offset as i64) - 32) / ((amt as i64) + 24)) as u32 + 1;
        if g.max_frame < i_frame {
            g.max_frame = i_frame;
        }
        let need_grow = g.frames.len() == g.frames.capacity();
        if need_grow {
            let new_cap = if g.frames.capacity() == 0 {
                128
            } else {
                g.frames.capacity() * 2
            };
            let total_bytes = new_cap * std::mem::size_of::<RbuFrame>();
            let guard = sqliters_types::membudget::charge(
                total_bytes,
                sqliters_types::membudget::Kind::Heap,
            )
            .map_err(|_| SqliteError::new(ErrorCode::NoMem, ErrorCode::NoMem.as_str()))?;
            let needed = new_cap - g.frames.len();
            if g.frames.try_reserve(needed).is_err() {
                return Err(SqliteError::new(ErrorCode::NoMem, ErrorCode::NoMem.as_str()));
            }
            g._frames_mem = Some(guard);
        }
        g.frames.push(RbuFrame {
            wal_frame: i_frame,
            db_page: 0,
        });
        Ok(())
    }

    /// `rbuCaptureDbWrite` (`sqlite3rbu.c:3268-3271`).
    fn capture_db_write(&self, offset: u64) -> Result<()> {
        let mut g = self
            .inner
            .lock()
            .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned RbuVfsBridge"))?;
        let pgsz = g.pgsz;
        if pgsz > 0
            && let Some(last) = g.frames.last_mut()
        {
            last.db_page = (offset / (pgsz as u64)) as u32 + 1;
        }
        Ok(())
    }
}

/// Apply `rbuFileSuffix3` (`sqlite3rbu.c:3120-3132`) when `8_3_names` is enabled.
pub fn rbu_file_suffix3(enable_8_3: bool, path: &Path) -> PathBuf {
    #[cfg(feature = "8-3-names")]
    if enable_8_3 {
        let mut s = path.to_string_lossy().into_owned();
        let bytes = s.as_bytes();
        let sz = bytes.len() & 0x00ff_ffff;
        let mut i = sz;
        while i > 0 {
            i -= 1;
            if bytes[i] == b'/' || bytes[i] == b'.' {
                break;
            }
        }
        if i < sz && bytes[i] == b'.' && sz > i + 4 {
            let mut out = String::with_capacity(i + 4);
            out.push_str(&s[..=i]);
            out.push_str(&s[sz - 3..sz]);
            s = out;
        }
        return PathBuf::from(s);
    }
    let _ = enable_8_3;
    path.to_path_buf()
}

/// Replaces the `'w'` in a `*-wal` / `*.wal` suffix with `'o'` (`*-oal` / `*.oal`),
/// matching `((char*)zOpen)[nOpen-3] = 'o'` (`sqlite3rbu.c:5371`).
fn wal_path_to_oal(wal_path: &Path) -> PathBuf {
    let s = wal_path.to_string_lossy();
    let mut bytes = s.as_bytes().to_vec();
    if bytes.len() >= 3 {
        let idx = bytes.len() - 3;
        bytes[idx] = b'o';
    }
    PathBuf::from(String::from_utf8_lossy(&bytes).into_owned())
}

static NEXT_RBU_SHM_CONN_ID: AtomicU64 = AtomicU64::new(1);

/// Internal state of an open `RbuFile` handle (`rbu_file`, `sqlite3rbu.c:269-290`).
pub struct RbuFileState {
    id: u64,
    vfs: Weak<RbuVfs>,
    vfs_name: String,
    open_flags: OpenFlags,
    /// Path of the associated `*-wal` file when `open_flags` includes `MAIN_DB`.
    wal_path: Option<PathBuf>,
    real: Mutex<Option<Box<dyn VfsFile>>>,
    meta: Mutex<RbuFileMeta>,
    /// Change-counter cookie read/written at offset 24..28 of page 1 (`rbu_file.iCookie`).
    cookie: AtomicU32,
    /// Write-version byte read/written at offset 19 of page 1 (`rbu_file.iWriteVer`).
    write_ver: AtomicU8,
    /// When true, `xLock(EXCLUSIVE)` returns `SQLITE_BUSY` (`rbu_file.bNolock`).
    b_nolock: AtomicBool,
    /// True when opened with `rbu_memory=1` (anonymous temp file backing RBU vacuum target).
    is_rbu_memory: bool,
    /// True while `rbu_exclusive_checkpoint=1` holds an EXCLUSIVE lock across checkpoint setup.
    hold_exclusive: AtomicBool,
    /// Current tracked size of a `DELETEONCLOSE` temp file (`rbu_file.sz`).
    temp_sz: AtomicU64,
    /// Active `RbuShmBackend` created for this `MAIN_DB` handle.
    shm_backend: Mutex<Option<Arc<RbuShmBackend>>>,
}

struct RbuFileMeta {
    rbu: Option<Arc<RbuVfsBridge>>,
    wal_fd: Option<Arc<RbuFileState>>,
}

static NEXT_RBU_FILE_ID: AtomicU64 = AtomicU64::new(1);

impl RbuFileState {
    pub fn cookie(&self) -> u32 {
        self.cookie.load(Ordering::Acquire)
    }

    pub fn write_ver(&self) -> u8 {
        self.write_ver.load(Ordering::Acquire)
    }

    pub fn set_nolock(&self, on: bool) {
        self.b_nolock.store(on, Ordering::Release);
    }

    pub fn set_hold_exclusive(&self, on: bool) {
        self.hold_exclusive.store(on, Ordering::Release);
    }

    pub fn has_wal_fd(&self) -> bool {
        self.meta
            .lock()
            .map(|m| m.wal_fd.is_some())
            .unwrap_or(false)
    }

    fn rbu_bridge(&self) -> Option<Arc<RbuVfsBridge>> {
        self.meta.lock().ok().and_then(|m| m.rbu.clone())
    }

    fn with_real<T>(&self, f: impl FnOnce(&dyn VfsFile) -> Result<T>) -> Result<T> {
        let guard = self
            .real
            .lock()
            .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned RbuFile real mutex"))?;
        let real = guard
            .as_deref()
            .ok_or_else(|| SqliteError::new(ErrorCode::IoErr, "RbuFile already closed"))?;
        f(real)
    }

    /// Reads directly from the underlying WAL file (`p->pTargetFd->pWalFd->pReal->xRead`).
    pub fn real_read_wal(&self, buf: &mut [u8], offset: u64) -> Result<usize> {
        let wal = self
            .meta
            .lock()
            .ok()
            .and_then(|m| m.wal_fd.clone())
            .ok_or_else(|| SqliteError::new(ErrorCode::IoErr, "missing RBU WAL handle"))?;
        wal.with_real(|r| r.read_at(buf, offset))
    }

    /// Writes directly to the underlying DB file (`p->pTargetFd->pReal->xWrite`).
    pub fn real_write_db(&self, buf: &[u8], offset: u64) -> Result<()> {
        self.with_real(|r| r.write_at(buf, offset))
    }

    /// Syncs the underlying DB file (`p->pTargetFd->pReal->xSync`).
    pub fn real_sync_db(&self, flags: SyncFlags) -> Result<()> {
        self.with_real(|r| r.sync(flags))
    }

    /// Syncs the underlying WAL file (`p->pTargetFd->pWalFd->pReal->xSync`).
    pub fn real_sync_wal(&self, flags: SyncFlags) -> Result<()> {
        let wal = self
            .meta
            .lock()
            .ok()
            .and_then(|m| m.wal_fd.clone())
            .ok_or_else(|| SqliteError::new(ErrorCode::IoErr, "missing RBU WAL handle"))?;
        wal.with_real(|r| r.sync(flags))
    }

    /// Returns the underlying DB file's sector size (`p->pTargetFd->pReal->xSectorSize`).
    pub fn real_sector_size(&self) -> u32 {
        self.with_real(|r| Ok(r.sector_size())).unwrap_or(4096)
    }

    /// Reads the 8-byte WAL-index header checksum from region 0 bytes `40..48` (`rbuShmChecksum`,
    /// `sqlite3rbu.c:3140-3150`).
    pub fn shm_checksum(&self) -> Result<i64> {
        let chunk = self.map_real_shm_region0()?;
        let w10 = chunk.load_u32(40, Ordering::Acquire)?;
        let w11 = chunk.load_u32(44, Ordering::Acquire)?;
        Ok((((u64::from(w10)) << 32) | u64::from(w11)) as i64)
    }

    /// Updates `WalCkptInfo.nBackfill` (`u32[24]`, byte offset 96) in region 0
    /// (`sqlite3rbu.c:3835-3842`).
    pub fn shm_set_nbackfill(&self, max_frame: u32) -> Result<()> {
        let chunk = self.map_real_shm_region0()?;
        chunk.store_u32(WAL_CKPT_NBACKFILL_OFFSET, max_frame, Ordering::Release)
    }

    fn map_real_shm_region0(&self) -> Result<ShmChunk> {
        let existing = self.shm_backend.lock().ok().and_then(|g| g.clone());
        if let Some(shm) = existing {
            return shm.map_real_region0();
        }
        // Fallback: open a temporary real SHM session on `self.real` if none is attached yet.
        let wal_shm = self.with_real(|r| r.open_wal_shm_with_options(ShmOpenOptions::default()))?;
        let (_, backend) = wal_shm.raw_backend_pair();
        backend.ensure_dms_ready()?;
        let chunk = backend.map_region(0, false)?.ok_or_else(|| {
            SqliteError::with_extended(extended::SQLITE_IOERR_SHMMAP, "missing shm region 0")
        })?;
        // Keep `wal_shm` alive inside a newly attached `RbuShmBackend`? Better: store it on
        // `self.shm_backend` so it doesn't unmap immediately.
        let wrapped = Arc::new(RbuShmBackend {
            file_state: RbuShmFileRef::Weak(Weak::new()),
            opts: ShmOpenOptions::default(),
            real_shm: Mutex::new(Some(wal_shm)),
            heap_regions: Mutex::new(Vec::new()),
            is_readonly: false,
        });
        if let Ok(mut g) = self.shm_backend.lock()
            && g.is_none()
        {
            *g = Some(wrapped);
        }
        Ok(chunk)
    }

    /// Releases all SHM locks captured during `RBU_STAGE_CAPTURE` (`rbuUnlockShm`,
    /// `sqlite3rbu.c:4680-4693`).
    fn unlock_captured_shm(&self) {
        let Some(bridge) = self.rbu_bridge() else {
            return;
        };
        let m_lock = {
            let Ok(mut g) = bridge.inner.lock() else {
                return;
            };
            let m = g.m_lock;
            g.m_lock = 0;
            m
        };
        if m_lock == 0 {
            return;
        }
        let shm = self.shm_backend.lock().ok().and_then(|g| g.clone());
        if let Some(shm) = shm {
            shm.unlock_real_mask(m_lock);
        }
    }

    fn rbu_file_size(&self) -> Result<u64> {
        let mut sz = self.with_real(|r| r.file_size())?;
        if sz == 0
            && self.open_flags.contains(OpenFlags::MAIN_DB)
            && let Some(bridge) = self.rbu_bridge()
            && bridge.is_vacuum()
        {
            // sqlite3rbu.c:4961 (trunk 8fe4b6b): minimum page size 512 works for all page sizes
            sz = 512;
        }
        Ok(sz)
    }

    fn record_header_bytes(&self, buf: &[u8]) {
        if buf.len() >= 28 {
            let cookie = u32::from_be_bytes([buf[24], buf[25], buf[26], buf[27]]);
            self.cookie.store(cookie, Ordering::Release);
            self.write_ver.store(buf[19], Ordering::Release);
        } else if buf.len() >= 20 {
            self.write_ver.store(buf[19], Ordering::Release);
        }
    }
}

enum RbuShmFileRef {
    Strong(Arc<RbuFileState>),
    Weak(Weak<RbuFileState>),
}

impl RbuShmFileRef {
    fn upgrade(&self) -> Option<Arc<RbuFileState>> {
        match self {
            Self::Strong(a) => Some(Arc::clone(a)),
            Self::Weak(w) => w.upgrade(),
        }
    }
}

/// Custom `ShmBackend` implementing `rbuVfsShmMap`, `rbuVfsShmLock`, `rbuVfsShmBarrier`, and
/// `rbuVfsShmUnmap` (`sqlite3rbu.c:5235-5355`).
struct RbuShmBackend {
    file_state: RbuShmFileRef,
    opts: ShmOpenOptions,
    real_shm: Mutex<Option<WalShm>>,
    heap_regions: Mutex<Vec<(ShmChunk, sqliters_types::membudget::MemGuard)>>,
    is_readonly: bool,
}

impl RbuShmBackend {
    fn stage(&self) -> RbuStage {
        self.file_state
            .upgrade()
            .and_then(|f| f.rbu_bridge())
            .map(|b| b.stage())
            .unwrap_or(RbuStage::None)
    }

    fn bridge(&self) -> Option<Arc<RbuVfsBridge>> {
        self.file_state.upgrade().and_then(|f| f.rbu_bridge())
    }

    fn ensure_real_backend(&self) -> Result<(u64, Arc<dyn ShmBackend>)> {
        let mut guard = self
            .real_shm
            .lock()
            .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned RbuShmBackend mutex"))?;
        if let Some(ref shm) = *guard {
            return Ok(shm.raw_backend_pair());
        }
        let file = self
            .file_state
            .upgrade()
            .ok_or_else(|| SqliteError::new(ErrorCode::IoErr, "RbuFile dropped"))?;
        let shm = file.with_real(|r| r.open_wal_shm_with_options(self.opts))?;
        let pair = shm.raw_backend_pair();
        *guard = Some(shm);
        Ok(pair)
    }

    fn map_real_region0(&self) -> Result<ShmChunk> {
        let (_, backend) = self.ensure_real_backend()?;
        backend.ensure_dms_ready()?;
        backend.map_region(0, false)?.ok_or_else(|| {
            SqliteError::with_extended(extended::SQLITE_IOERR_SHMMAP, "missing shm region 0")
        })
    }

    fn unlock_real_mask(&self, m_lock: u32) {
        let pair = self
            .real_shm
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|s| s.raw_backend_pair()));
        if let Some((real_conn_id, backend)) = pair {
            for i in 0..WAL_SHM_NLOCK {
                if (m_lock & (1u32 << i)) != 0 {
                    let _ = backend.unlock_slot(real_conn_id, i, ShmLockKind::Exclusive);
                }
            }
        }
    }

    fn unmap_real(&self, delete_on_last: bool) -> Result<()> {
        let taken = self
            .real_shm
            .lock()
            .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned RbuShmBackend mutex"))?
            .take();
        if let Some(shm) = taken {
            shm.close_shared(delete_on_last)?;
        }
        Ok(())
    }

    fn clear_heap(&self) {
        if let Ok(mut h) = self.heap_regions.lock() {
            h.clear();
        }
    }
}

impl ShmBackend for RbuShmBackend {
    fn is_readonly(&self) -> bool {
        if self.stage() == RbuStage::Oal {
            false
        } else {
            self.real_shm
                .lock()
                .ok()
                .and_then(|g| g.as_ref().map(|s| s.is_readonly()))
                .unwrap_or(self.is_readonly)
        }
    }

    fn dms_state(&self) -> ShmDmsState {
        if self.stage() == RbuStage::Oal {
            ShmDmsState::ActiveShared
        } else {
            self.ensure_real_backend()
                .map(|(_, b)| b.dms_state())
                .unwrap_or(ShmDmsState::ActiveShared)
        }
    }

    fn ensure_dms_ready(&self) -> Result<()> {
        if self.stage() == RbuStage::Oal {
            Ok(())
        } else {
            let (_, b) = self.ensure_real_backend()?;
            b.ensure_dms_ready()
        }
    }

    fn lock_slot(&self, _connection_id: u64, lock_idx: u8, kind: ShmLockKind) -> Result<()> {
        let stage = self.stage();
        if matches!(stage, RbuStage::Oal | RbuStage::Move | RbuStage::Done) {
            // sqlite3rbu.c:5254: `if( ofst==WAL_LOCK_CKPT && n==1 ) rc = SQLITE_BUSY;`
            if lock_idx == WAL_CKPT_LOCK {
                return Err(SqliteError::new(ErrorCode::Busy, "database is locked"));
            }
            return Ok(());
        }
        let (real_conn_id, b) = self.ensure_real_backend()?;
        b.lock_slot(real_conn_id, lock_idx, kind)?;
        if stage == RbuStage::Capture
            && let Some(bridge) = self.bridge()
            && let Ok(mut g) = bridge.inner.lock()
        {
            g.m_lock |= 1u32 << lock_idx;
        }
        Ok(())
    }

    fn unlock_slot(&self, _connection_id: u64, lock_idx: u8, kind: ShmLockKind) -> Result<()> {
        let stage = self.stage();
        if matches!(
            stage,
            RbuStage::Oal | RbuStage::Move | RbuStage::Done | RbuStage::Capture
        ) {
            return Ok(());
        }
        let (real_conn_id, b) = self.ensure_real_backend()?;
        b.unlock_slot(real_conn_id, lock_idx, kind)
    }

    fn supports_atomic_range_locks(&self) -> bool {
        if matches!(self.stage(), RbuStage::Oal | RbuStage::Move | RbuStage::Done) {
            true
        } else {
            self.ensure_real_backend()
                .map(|(_, b)| b.supports_atomic_range_locks())
                .unwrap_or(false)
        }
    }

    fn update_exclusive_range(
        &self,
        _connection_id: u64,
        range: Range<u8>,
        acquire: bool,
    ) -> Result<()> {
        let stage = self.stage();
        if matches!(stage, RbuStage::Oal | RbuStage::Move | RbuStage::Done) {
            if acquire && range.start == WAL_CKPT_LOCK && range.end == WAL_CKPT_LOCK + 1 {
                return Err(SqliteError::new(ErrorCode::Busy, "database is locked"));
            }
            return Ok(());
        }
        if stage == RbuStage::Capture && !acquire {
            return Ok(());
        }
        let (real_conn_id, b) = self.ensure_real_backend()?;
        b.update_exclusive_range(real_conn_id, range.clone(), acquire)?;
        if stage == RbuStage::Capture
            && acquire
            && let Some(bridge) = self.bridge()
            && let Ok(mut g) = bridge.inner.lock()
        {
            for idx in range {
                g.m_lock |= 1u32 << idx;
            }
        }
        Ok(())
    }

    fn map_region(&self, region: u32, extend: bool) -> Result<Option<ShmChunk>> {
        if self.stage() == RbuStage::Oal {
            let mut heap = self
                .heap_regions
                .lock()
                .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned RbuShm heap"))?;
            let target_len = (region as usize) + 1;
            while heap.len() < target_len {
                let guard = sqliters_types::membudget::charge(
                    SHM_CHUNK_SIZE,
                    sqliters_types::membudget::Kind::Heap,
                )
                .map_err(|_| SqliteError::new(ErrorCode::NoMem, ErrorCode::NoMem.as_str()))?;
                let idx = heap.len() as u32;
                let words = Arc::new(MemRegionWords::new_zeroed(SHM_CHUNK_SIZE)?);
                let view = Arc::new(MapView::from_memory(words, true));
                let chunk = ShmChunk::try_new(view, 0, idx)?;
                heap.push((chunk, guard));
            }
            return Ok(Some(heap[region as usize].0.clone()));
        }
        let (_, b) = self.ensure_real_backend()?;
        b.map_region(region, extend)
    }

    fn barrier(&self) {
        if self.stage() == RbuStage::Oal {
            crate::shm::shm_barrier();
        } else if let Ok((_, b)) = self.ensure_real_backend() {
            b.barrier();
        }
    }

    fn mapped_region_count(&self) -> Result<u32> {
        if self.stage() == RbuStage::Oal {
            let heap = self
                .heap_regions
                .lock()
                .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned RbuShm heap"))?;
            return Ok(heap.len() as u32);
        }
        let (_, b) = self.ensure_real_backend()?;
        b.mapped_region_count()
    }

    fn close_session(&self, _connection_id: u64, delete_on_last: bool) -> Result<()> {
        let stage = self.stage();
        if matches!(stage, RbuStage::Oal | RbuStage::Move) {
            return Ok(());
        }
        if let Some(file) = self.file_state.upgrade() {
            file.unlock_captured_shm();
        }
        self.unmap_real(delete_on_last)
    }

    fn external_reader(&self) -> Result<bool> {
        if self.stage() == RbuStage::Oal {
            Ok(false)
        } else {
            let (_, b) = self.ensure_real_backend()?;
            b.external_reader()
        }
    }
}

/// Open file handle returned by [`RbuVfs::open`] (`rbu_file`).
pub struct RbuFile {
    state: Arc<RbuFileState>,
}

impl RbuFile {
    fn read_at_impl(&self, buf: &mut [u8], offset: u64) -> Result<usize> {
        let bridge = self.state.rbu_bridge();
        let stage = bridge.as_ref().map(|b| b.stage()).unwrap_or(RbuStage::None);

        if let Some(ref b) = bridge
            && stage == RbuStage::Capture
        {
            b.capture_wal_read(offset, buf.len())?;
            return Ok(buf.len());
        }

        if let Some(ref b) = bridge
            && stage == RbuStage::Oal
            && self.state.open_flags.contains(OpenFlags::WAL)
            && (offset as i64) >= b.oal_sz()
        {
            buf.fill(0);
            return Ok(buf.len());
        }

        let mut n = self.state.with_real(|r| r.read_at(buf, offset))?;
        if n < buf.len()
            && offset == 0
            && self.state.open_flags.contains(OpenFlags::MAIN_DB)
            && let Some(ref b) = bridge
            && b.is_vacuum()
            && b.rc() == ErrorCode::Ok as i32
            && let Some(rbu_fd) = b.rbu_fd()
        {
            // Synthesize page 1 of the vacuum target from the source database's page 1
            // (`sqlite3rbu.c:4828-4853`). The source file may be smaller than `buf.len()`
            // (e.g. a 1024-byte page-size DB read with a 4096-byte buffer before header parse).
            let rn = rbu_fd.with_real(|r| r.read_at(buf, 0))?;
            if rn >= 100 && buf.len() >= 100 {
                let i_root = if u32::from_be_bytes([buf[52], buf[53], buf[54], buf[55]]) != 0 {
                    1u32
                } else {
                    0u32
                };
                buf[52..56].copy_from_slice(&i_root.to_be_bytes());
                buf[36..40].copy_from_slice(&0u32.to_be_bytes());
                buf[32..36].copy_from_slice(&0u32.to_be_bytes());
                buf[28..32].copy_from_slice(&1u32.to_be_bytes());
                let next_cookie = rbu_fd.cookie().wrapping_add(1);
                buf[24..28].copy_from_slice(&next_cookie.to_be_bytes());
                if buf.len() > 100 {
                    buf[100..].fill(0);
                    let amt16 = (buf.len() & 0xFFFF) as u16;
                    buf[105..107].copy_from_slice(&amt16.to_be_bytes());
                    buf[100] = 0x0D;
                }
                n = buf.len();
            }
        }

        if n == buf.len() && offset == 0 && self.state.open_flags.contains(OpenFlags::MAIN_DB) {
            self.state.record_header_bytes(buf);
        }
        Ok(n)
    }

    fn write_pre_hook(&self, buf: &[u8], offset: u64) -> Result<bool> {
        let bridge = self.state.rbu_bridge();
        let stage = bridge.as_ref().map(|b| b.stage()).unwrap_or(RbuStage::None);
        if let Some(ref b) = bridge {
            if stage == RbuStage::Capture {
                b.capture_db_write(offset)?;
                return Ok(true);
            }
            if stage == RbuStage::Oal
                && self.state.open_flags.contains(OpenFlags::WAL)
                && (offset as i64) >= b.oal_sz()
            {
                b.set_oal_sz((offset as i64) + (buf.len() as i64));
            } else if self.state.open_flags.contains(OpenFlags::DELETEONCLOSE) {
                let sz_new = (offset as i64) + (buf.len() as i64);
                let cur = self.state.temp_sz.load(Ordering::Relaxed) as i64;
                if sz_new > cur {
                    b.update_temp_size(&self.state.temp_sz, sz_new)?;
                }
            }
        }
        Ok(false)
    }

    fn write_post_hook(&self, buf: &[u8], offset: u64) {
        if offset == 0 && self.state.open_flags.contains(OpenFlags::MAIN_DB) {
            self.state.record_header_bytes(buf);
        }
    }

    fn truncate_pre_hook(&self, size: u64) -> Result<()> {
        if self.state.open_flags.contains(OpenFlags::DELETEONCLOSE)
            && let Some(ref b) = self.state.rbu_bridge()
        {
            b.update_temp_size(&self.state.temp_sz, size as i64)?;
        }
        Ok(())
    }

    fn sync_pre_hook(&self) -> Option<Result<()>> {
        if let Some(ref b) = self.state.rbu_bridge()
            && b.stage() == RbuStage::Capture
        {
            if self.state.open_flags.contains(OpenFlags::MAIN_DB) {
                return Some(Err(SqliteError::with_extended(
                    extended::SQLITE_NOTICE_RBU,
                    "rbu capture complete",
                )));
            }
            return Some(Ok(()));
        }
        None
    }
}

impl VfsFile for RbuFile {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> Result<usize> {
        self.read_at_impl(buf, offset)
    }

    fn write_at(&self, buf: &[u8], offset: u64) -> Result<()> {
        if self.write_pre_hook(buf, offset)? {
            return Ok(());
        }
        self.state.with_real(|r| r.write_at(buf, offset))?;
        self.write_post_hook(buf, offset);
        Ok(())
    }

    fn write_at_lent(
        &self,
        buf: &[u8],
        offset: u64,
        lent: &mut dyn sqliters_types::LentSql,
    ) -> Result<()> {
        if self.write_pre_hook(buf, offset)? {
            return Ok(());
        }
        self.state
            .with_real(|r| r.write_at_lent(buf, offset, lent))?;
        self.write_post_hook(buf, offset);
        Ok(())
    }

    fn truncate(&self, size: u64) -> Result<()> {
        self.truncate_pre_hook(size)?;
        self.state.with_real(|r| r.truncate(size))
    }

    fn truncate_lent(&self, size: u64, lent: &mut dyn sqliters_types::LentSql) -> Result<()> {
        self.truncate_pre_hook(size)?;
        self.state.with_real(|r| r.truncate_lent(size, lent))
    }

    fn sync(&self, flags: SyncFlags) -> Result<()> {
        if let Some(res) = self.sync_pre_hook() {
            return res;
        }
        self.state.with_real(|r| r.sync(flags))
    }

    fn sync_file_only(&self, flags: SyncFlags) -> Result<()> {
        if let Some(res) = self.sync_pre_hook() {
            return res;
        }
        self.state.with_real(|r| r.sync_file_only(flags))
    }

    fn sync_dir_if_pending(&self) -> Result<()> {
        if self.sync_pre_hook().is_some() {
            return Ok(());
        }
        self.state.with_real(|r| r.sync_dir_if_pending())
    }

    fn sync_lent(&self, flags: SyncFlags, lent: &mut dyn sqliters_types::LentSql) -> Result<()> {
        if let Some(res) = self.sync_pre_hook() {
            return res;
        }
        self.state.with_real(|r| r.sync_lent(flags, lent))
    }

    fn file_size(&self) -> Result<u64> {
        self.state.rbu_file_size()
    }

    fn lock(&self, level: LockLevel) -> Result<()> {
        if level == LockLevel::Exclusive {
            let deny = self.state.b_nolock.load(Ordering::Acquire)
                || self
                    .state
                    .rbu_bridge()
                    .is_some_and(|b| b.stage() != RbuStage::Done);
            if deny {
                return Err(SqliteError::new(ErrorCode::Busy, "database is locked"));
            }
        }
        self.state.with_real(|r| r.lock(level))
    }

    fn unlock(&self, level: LockLevel) -> Result<()> {
        if level < LockLevel::Exclusive
            && self.state.hold_exclusive.load(Ordering::Acquire)
            && self
                .state
                .rbu_bridge()
                .is_none_or(|b| b.stage() != RbuStage::Done)
        {
            return Ok(());
        }
        self.state.with_real(|r| r.unlock(level))
    }

    fn check_reserved_lock(&self) -> Result<bool> {
        self.state.with_real(|r| r.check_reserved_lock())
    }

    fn lock_level(&self) -> LockLevel {
        self.state
            .with_real(|r| Ok(r.lock_level()))
            .unwrap_or(LockLevel::NoLock)
    }

    fn lock_state_for_diagnostics(&self) -> Result<Option<LockLevel>> {
        self.state.with_real(|r| r.lock_state_for_diagnostics())
    }

    fn notify_sync(&self, super_journal: Option<&Path>) -> Result<()> {
        self.state.with_real(|r| r.notify_sync(super_journal))
    }

    fn notify_commit_phase_two(&self) -> Result<()> {
        self.state.with_real(|r| r.notify_commit_phase_two())
    }

    fn begin_atomic_write(&self) -> Result<()> {
        self.state.with_real(|r| r.begin_atomic_write())
    }

    fn commit_atomic_write(&self) -> Result<()> {
        self.state.with_real(|r| r.commit_atomic_write())
    }

    fn rollback_atomic_write(&self) -> Result<()> {
        self.state.with_real(|r| r.rollback_atomic_write())
    }

    fn null_io(&self) -> Result<()> {
        self.state.with_real(|r| r.null_io())
    }

    fn persist_wal_mode(&self, mode: &mut i32) -> Option<Result<()>> {
        let guard = self.state.real.lock().ok()?;
        guard.as_deref()?.persist_wal_mode(mode)
    }

    fn powersafe_overwrite_mode(&self, mode: &mut i32) -> Option<Result<()>> {
        let guard = self.state.real.lock().ok()?;
        guard.as_deref()?.powersafe_overwrite_mode(mode)
    }

    fn has_moved(&self) -> Result<bool> {
        self.state.with_real(|r| r.has_moved())
    }

    fn vfs_name_stack(&self) -> Option<String> {
        let inner = self.state.with_real(|r| Ok(r.vfs_name_stack())).ok()??;
        Some(format!("rbu({})/{inner}", self.state.vfs_name))
    }

    fn temp_filename(&self) -> Option<String> {
        self.state.with_real(|r| Ok(r.temp_filename())).ok()?
    }

    fn mmap_size(&self, new_limit: i64) -> Result<Option<i64>> {
        self.state.with_real(|r| r.mmap_size(new_limit))
    }

    fn set_chunk_size(&self, size: u32) -> Result<()> {
        self.state.with_real(|r| r.set_chunk_size(size))
    }

    fn file_control_int(&self, op: i32, arg: &mut i32) -> Option<Result<()>> {
        let guard = self.state.real.lock().ok()?;
        guard.as_deref()?.file_control_int(op, arg)
    }

    fn size_hint(&self, size: u64) -> Result<()> {
        self.state.with_real(|r| r.size_hint(size))
    }

    fn size_hint_lent(&self, size: u64, lent: &mut dyn sqliters_types::LentSql) -> Result<()> {
        self.state.with_real(|r| r.size_hint_lent(size, lent))
    }

    fn pragma_file_control(&self, name: &str, value: Option<&str>) -> Result<Option<String>> {
        self.state.with_real(|r| r.pragma_file_control(name, value))
    }

    fn io_methods_version(&self) -> i32 {
        self.state
            .with_real(|r| Ok(r.io_methods_version().min(2)))
            .unwrap_or(1)
    }

    fn supports_fetch(&self) -> bool {
        false
    }

    fn supports_wal_shm(&self) -> bool {
        if self.state.is_rbu_memory {
            return self
                .state
                .with_real(|r| Ok(r.io_methods_version() >= 2))
                .unwrap_or(false);
        }
        self.state
            .with_real(|r| Ok(r.supports_wal_shm()))
            .unwrap_or(false)
    }

    fn open_wal_shm_with_options(&self, options: ShmOpenOptions) -> Result<WalShm> {
        let is_readonly = self.is_readonly();
        let backend = Arc::new(RbuShmBackend {
            file_state: RbuShmFileRef::Strong(Arc::clone(&self.state)),
            opts: options,
            real_shm: Mutex::new(None),
            heap_regions: Mutex::new(Vec::new()),
            is_readonly,
        });
        if let Ok(mut g) = self.state.shm_backend.lock() {
            *g = Some(Arc::clone(&backend));
        }
        let conn_id = NEXT_RBU_SHM_CONN_ID.fetch_add(1, Ordering::Relaxed);
        Ok(WalShm::new(conn_id, backend))
    }

    fn device_characteristics(&self) -> u32 {
        self.state
            .with_real(|r| Ok(r.device_characteristics()))
            .unwrap_or(0)
    }

    fn sector_size(&self) -> u32 {
        self.state.real_sector_size()
    }

    fn is_readonly(&self) -> bool {
        self.state
            .with_real(|r| Ok(r.is_readonly()))
            .unwrap_or(false)
    }

    fn file_control_rbu(&self, bridge: &Arc<RbuVfsBridge>) -> Result<()> {
        // First try any lower RBU VFS in the stack (`sqlite3rbu.c:5173-5195`).
        match self.state.with_real(|r| r.file_control_rbu(bridge)) {
            Ok(()) => return Ok(()),
            Err(e) if e.code == ErrorCode::NotFound => {}
            Err(e) => return Err(e),
        }
        // Check for a zipvfs layer below this RBU VFS (`sqlite3rbu.c:5181-5189`).
        match self.state.with_real(|r| r.file_control_zipvfs()) {
            Ok(()) => {
                return Err(SqliteError::new(
                    ErrorCode::Error,
                    "rbu/zipvfs setup error",
                ));
            }
            Err(e) if e.code == ErrorCode::NotFound => {}
            Err(e) => return Err(e),
        }
        if let Ok(mut g) = bridge.inner.lock() {
            g.target_fd = Some(Arc::clone(&self.state));
        }
        if let Ok(mut m) = self.state.meta.lock() {
            m.rbu = Some(Arc::clone(bridge));
            if let Some(ref wal_fd) = m.wal_fd
                && let Ok(mut wm) = wal_fd.meta.lock()
            {
                wm.rbu = Some(Arc::clone(bridge));
            }
        }
        if let Some(vfs) = self.state.vfs.upgrade() {
            vfs.mainlist_add_rbu(&self.state);
        }
        Ok(())
    }

    fn file_control_rbucnt(&self, bridge: &Arc<RbuVfsBridge>) -> Result<()> {
        // `sqlite3rbu.c:5196-5201`: record this handle, set `bNolock`, and fall through to `pReal`.
        if let Ok(mut g) = bridge.inner.lock() {
            g.n_rbu += 1;
            g.rbu_fd = Some(Arc::clone(&self.state));
        }
        self.state.b_nolock.store(true, Ordering::Release);
        self.state.with_real(|r| r.file_control_rbucnt(bridge))
    }

    fn file_control_zipvfs(&self) -> Result<()> {
        self.state.with_real(|r| r.file_control_zipvfs())
    }

    fn close(&mut self) -> Result<()> {
        self.state.hold_exclusive.store(false, Ordering::Release);
        if self.state.open_flags.contains(OpenFlags::MAIN_DB) {
            if let Some(vfs) = self.state.vfs.upgrade() {
                vfs.mainlist_remove(self.state.id);
            }
            self.state.unlock_captured_shm();
            if let Ok(mut g) = self.state.shm_backend.lock()
                && let Some(shm) = g.take()
            {
                shm.clear_heap();
                let _ = shm.unmap_real(false);
            }
        } else if self.state.open_flags.contains(OpenFlags::DELETEONCLOSE)
            && let Some(ref b) = self.state.rbu_bridge()
        {
            let _ = b.update_temp_size(&self.state.temp_sz, 0);
        }

        let taken = self
            .state
            .real
            .lock()
            .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned RbuFile real mutex"))?
            .take();
        if let Some(mut real) = taken {
            real.close()?;
        }
        Ok(())
    }
}

impl Drop for RbuFile {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

/// RBU VFS shim registered via [`rbu_create_vfs`] (`rbu_vfs`, `sqlite3rbu.c:250-258`).
pub struct RbuVfs {
    name: String,
    parent: Arc<dyn Vfs>,
    owner_rbu: Mutex<Option<Weak<RbuVfsBridge>>>,
    lists: Mutex<RbuMainLists>,
    self_weak: Mutex<Weak<RbuVfs>>,
}

#[derive(Default)]
struct RbuMainLists {
    main_dbs: Vec<Weak<RbuFileState>>,
    main_rbu_dbs: Vec<Weak<RbuFileState>>,
}

impl RbuVfs {
    fn mainlist_add(&self, file: &Arc<RbuFileState>) {
        if let Ok(mut lists) = self.lists.lock() {
            lists.main_dbs.retain(|w| w.strong_count() > 0);
            lists.main_dbs.push(Arc::downgrade(file));
        }
    }

    fn mainlist_add_rbu(&self, file: &Arc<RbuFileState>) {
        if let Ok(mut lists) = self.lists.lock() {
            lists.main_rbu_dbs.retain(|w| w.strong_count() > 0);
            if !lists
                .main_rbu_dbs
                .iter()
                .any(|w| w.upgrade().is_some_and(|a| a.id == file.id))
            {
                lists.main_rbu_dbs.push(Arc::downgrade(file));
            }
        }
    }

    fn mainlist_remove(&self, file_id: u64) {
        if let Ok(mut lists) = self.lists.lock() {
            lists
                .main_dbs
                .retain(|w| w.upgrade().is_some_and(|a| a.id != file_id));
            lists
                .main_rbu_dbs
                .retain(|w| w.upgrade().is_some_and(|a| a.id != file_id));
        }
    }

    fn find_maindb(&self, wal_path: &Path, rbu_only: bool) -> Option<Arc<RbuFileState>> {
        let lists = self.lists.lock().ok()?;
        let list = if rbu_only {
            &lists.main_rbu_dbs
        } else {
            &lists.main_dbs
        };
        for w in list.iter().rev() {
            if let Some(f) = w.upgrade()
                && f.wal_path.as_deref() == Some(wal_path)
            {
                return Some(f);
            }
        }
        None
    }
}

impl Vfs for RbuVfs {
    fn name(&self) -> &str {
        &self.name
    }

    fn is_sqlite_memdb(&self) -> bool {
        self.parent.is_sqlite_memdb()
    }

    fn temporary_directory_writable(&self, path: &Path) -> bool {
        self.parent.temporary_directory_writable(path)
    }

    fn lock_geometry(&self) -> LockGeometry {
        self.parent.lock_geometry()
    }

    fn max_pathname(&self) -> usize {
        self.parent.max_pathname()
    }

    fn open(&self, path: Option<&Path>, flags: OpenFlags) -> Result<Box<dyn VfsFile>> {
        let mut open_path: Option<PathBuf> = path.map(Path::to_path_buf);
        let mut oflags = flags;
        let mut wal_path_for_main: Option<PathBuf> = None;
        let mut attached_rbu: Option<Arc<RbuVfsBridge>> = None;
        let mut parent_main_db: Option<Arc<RbuFileState>> = None;

        let uri_params = if flags.contains(OpenFlags::MAIN_DB) {
            open_uri_params()
        } else {
            Vec::new()
        };
        let enable_8_3 = uri_boolean(&uri_params, "8_3_names", false);

        if let Some(p) = path {
            if flags.contains(OpenFlags::MAIN_DB) {
                let mut wp = PathBuf::from(format!("{}-wal", p.to_string_lossy()));
                wp = rbu_file_suffix3(enable_8_3, &wp);
                wal_path_for_main = Some(wp);
            } else if flags.contains(OpenFlags::WAL)
                && let Some(db_fd) = self.find_maindb(p, false)
            {
                if let Some(bridge) = db_fd.rbu_bridge()
                    && bridge.stage() == RbuStage::Oal
                {
                    let base_wal = if bridge.is_vacuum() {
                        let (rbu_main, rbu_8_3) = bridge
                            .inner
                            .lock()
                            .ok()
                            .map(|g| (g.rbu_main_path.clone(), g.rbu_main_8_3))
                            .unwrap_or((None, false));
                        if let Some(rm) = rbu_main {
                            let wp = PathBuf::from(format!("{}-wal", rm.to_string_lossy()));
                            rbu_file_suffix3(rbu_8_3, &wp)
                        } else {
                            p.to_path_buf()
                        }
                    } else {
                        p.to_path_buf()
                    };
                    open_path = Some(wal_path_to_oal(&base_wal));
                    attached_rbu = Some(bridge);
                }
                parent_main_db = Some(db_fd);
            }
        } else if let Ok(guard) = self.owner_rbu.lock()
            && let Some(ref weak) = *guard
        {
            attached_rbu = weak.upgrade();
        }

        let is_rbu_memory =
            oflags.contains(OpenFlags::MAIN_DB) && uri_boolean(&uri_params, "rbu_memory", false);
        if is_rbu_memory {
            oflags = OpenFlags::TEMP_DB
                | OpenFlags::READWRITE
                | OpenFlags::CREATE
                | OpenFlags::EXCLUSIVE
                | OpenFlags::DELETEONCLOSE;
            open_path = None;
        }

        let real = self.parent.open(open_path.as_deref(), oflags)?;
        let self_weak = self
            .self_weak
            .lock()
            .ok()
            .map(|w| w.clone())
            .unwrap_or_default();

        let state = Arc::new(RbuFileState {
            id: NEXT_RBU_FILE_ID.fetch_add(1, Ordering::Relaxed),
            vfs: self_weak,
            vfs_name: self.name.clone(),
            open_flags: flags,
            wal_path: wal_path_for_main,
            real: Mutex::new(Some(real)),
            meta: Mutex::new(RbuFileMeta {
                rbu: attached_rbu,
                wal_fd: None,
            }),
            cookie: AtomicU32::new(0),
            write_ver: AtomicU8::new(0),
            b_nolock: AtomicBool::new(false),
            is_rbu_memory,
            hold_exclusive: AtomicBool::new(false),
            temp_sz: AtomicU64::new(0),
            shm_backend: Mutex::new(None),
        });

        if flags.contains(OpenFlags::MAIN_DB) {
            self.mainlist_add(&state);
        }
        if let Some(db_fd) = parent_main_db
            && let Ok(mut m) = db_fd.meta.lock()
        {
            m.wal_fd = Some(Arc::clone(&state));
        }

        Ok(Box::new(RbuFile { state }))
    }

    fn delete(&self, path: &Path, sync_dir: bool) -> Result<()> {
        self.parent.delete(path, sync_dir)
    }

    fn delete_existing(&self, path: &Path, sync_dir: bool) -> Result<()> {
        self.parent.delete_existing(path, sync_dir)
    }

    fn exists(&self, path: &Path) -> Result<bool> {
        let mut res = self.parent.exists(path)?;
        if let Some(db_fd) = self.find_maindb(path, true)
            && let Some(bridge) = db_fd.rbu_bridge()
            && bridge.stage() == RbuStage::Oal
        {
            if res {
                return Err(SqliteError::new(
                    ErrorCode::CantOpen,
                    ErrorCode::CantOpen.as_str(),
                ));
            }
            let sz = db_fd.rbu_file_size()?;
            res = sz > 0;
        }
        Ok(res)
    }

    fn full_pathname(&self, path: &Path) -> Result<PathBuf> {
        self.parent.full_pathname(path)
    }

    fn randomness(&self, buf: &mut [u8]) {
        self.parent.randomness(buf);
    }

    fn sleep(&self, microseconds: u64) {
        self.parent.sleep(microseconds);
    }

    fn current_time_int64(&self) -> i64 {
        self.parent.current_time_int64()
    }
}

static RBU_VFS_REGISTRY: LazyLock<Mutex<HashMap<String, Arc<RbuVfs>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// `sqlite3rbu_create_vfs(zName, zParent)` (`sqlite3rbu.c:5484-5555`).
pub fn rbu_create_vfs(name: &str, parent: Option<&str>) -> Result<()> {
    let _mem = sqliters_types::membudget::charge(
        std::mem::size_of::<RbuVfs>() + name.len() + 1,
        sqliters_types::membudget::Kind::Heap,
    )
    .map_err(|_| SqliteError::new(ErrorCode::NoMem, ErrorCode::NoMem.as_str()))?;
    // Ensure a default OS VFS is present when the process-wide registry has not been initialized
    // yet (e.g. standalone `rbu` CLI binary).
    if vfs_find(None).is_none() {
        vfs_register(Arc::new(crate::OsVfs::default()), true);
    }
    let parent_name = parent.filter(|s| !s.is_empty());
    let Some(parent_vfs) = vfs_find(parent_name) else {
        return Err(SqliteError::new(
            ErrorCode::NotFound,
            ErrorCode::NotFound.as_str(),
        ));
    };
    let vfs = Arc::new(RbuVfs {
        name: name.to_string(),
        parent: parent_vfs,
        owner_rbu: Mutex::new(None),
        lists: Mutex::new(RbuMainLists::default()),
        self_weak: Mutex::new(Weak::new()),
    });
    if let Ok(mut w) = vfs.self_weak.lock() {
        *w = Arc::downgrade(&vfs);
    }
    if let Ok(mut map) = RBU_VFS_REGISTRY.lock() {
        map.insert(name.to_string(), Arc::clone(&vfs));
    }
    vfs_register(vfs, false);
    Ok(())
}

/// Promotes an already-registered RBU VFS to be the default VFS (`sqlite3rbu_create_vfs -default`).
pub fn rbu_vfs_make_default(name: &str) {
    if let Some(vfs) = vfs_find(Some(name)) {
        vfs_register(vfs, true);
    }
}

/// Attaches the owning [`RbuVfsBridge`] to a private RBU VFS created by `rbuCreateVfs`
/// (`((rbu_vfs*)pVfs)->pRbu = p`, `sqlite3rbu.c:4030`).
pub fn rbu_vfs_attach_owner(name: &str, bridge: &Arc<RbuVfsBridge>) {
    if let Ok(map) = RBU_VFS_REGISTRY.lock()
        && let Some(vfs) = map.get(name)
        && let Ok(mut owner) = vfs.owner_rbu.lock()
    {
        *owner = Some(Arc::downgrade(bridge));
    }
}

/// `sqlite3rbu_destroy_vfs(zName)` (`sqlite3rbu.c:5468-5476`).
pub fn rbu_destroy_vfs(name: &str) {
    let removed = RBU_VFS_REGISTRY
        .lock()
        .ok()
        .and_then(|mut map| map.remove(name));
    if removed.is_some() {
        vfs_unregister(name);
    }
}
