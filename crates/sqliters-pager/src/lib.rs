//! Rollback journal (`pager.c`), write-ahead log (`wal.c`), page cache (`pcache1.c`),
//! transactions, journal modes, and indexed anonymous physical sub-savepoints for SQLite 3.54.1.
#![forbid(unsafe_code)]

pub mod header;
pub mod memjournal;
mod pcache;
pub mod super_journal;
pub mod wal;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use sqliters_types::{
    Bitvec, DatabaseKind, ErrorCode, LockGeometry, Pgno, Result, SQLITE_DEFAULT_PAGE_SIZE,
    SQLITE_MAX_PGNO, SQLITE_VERSION_NUMBER, SqliteError, TextEncoding, decode_db_header_page_size,
    extended,
};
use sqliters_vfs::{
    FetchPage, IOCAP_SAFE_APPEND, IOCAP_SEQUENTIAL, LockLevel, MemoryVfs, OpenFlags, OsVfs,
    ShmOpenOptions, SyncFlags, Vfs, VfsFile,
};

pub use header::{AutoVacuumMode, DB_HEADER_SIZE, DatabaseHeader};
pub use pcache::set_alt_pcache;
pub use super_journal::{
    SUPER_JOURNAL_COLLISION_RETRY_LIMIT, SUPER_JOURNAL_MAX_PATH_BYTES, apply_8_3_suffix,
    commit_pagers_two_phase, create_super_journal_file, format_super_journal_name,
    is_super_journal_name, journal_hdr_offset, read_super_journal, super_journal_checksum,
};
pub use wal::{
    WAL_FRAME_HDRSIZE, WAL_HDRSIZE, WAL_MAGIC_BE, WAL_MAGIC_LE, WAL_MAX_VERSION,
    WAL_RETRY_PROTOCOL_LIMIT, WAL_SAVEPOINT_NDATA, Wal, WalCheckpointMode, WalCheckpointResult,
    WalExclusiveMode, WalFileHeader, WalFrameInput, wal_decode_frame, wal_encode_frame_header,
    wal_frame_offset,
};
#[cfg(feature = "snapshot-code")]
pub use wal::WalSnapshot;

/// Magic 8-byte string at the start of an SQLite rollback journal (`aJournalMagic` in `pager.c`).
pub const JOURNAL_MAGIC: [u8; 8] = [0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7];

/// Core header field length in bytes at the start of a journal sector (`zeroJournalHdr` zeroes 28 bytes).
pub const JOURNAL_HEADER_CORE_BYTES: usize = 28;

/// Smallest journal header: `JOURNAL_HDR_SZ` is the sector size, which `setSectorSize` keeps at 32 or more.
const MIN_JOURNAL_HEADER_BYTES: usize = 32;

/// Bits of `Pager.doNotSpill` (`pager.c`).
const SPILLFLAG_OFF: u8 = 0x01;
const SPILLFLAG_ROLLBACK: u8 = 0x02;
const SPILLFLAG_NOSYNC: u8 = 0x04;

/// Indices of `Pager.aStat[]`.
pub const PAGER_STAT_HIT: usize = 0;
pub const PAGER_STAT_MISS: usize = 1;
pub const PAGER_STAT_WRITE: usize = 2;
pub const PAGER_STAT_SPILL: usize = 3;

/// Trace id of a page cache: the n-th pager opened on a named database file (as the
/// instrumented C build numbers them); other pagers are not traced.
fn pcache_trace_id(kind: DatabaseKind) -> i32 {
    static NEXT: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
    if kind == DatabaseKind::NamedDisk {
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1
    } else {
        0
    }
}

/// Maximum sector size accepted in rollback journal headers (`MAX_SECTOR_SIZE` in `pager.c`).
const MAX_JOURNAL_SECTOR_BYTES: u32 = 65_536;

/// Transaction state of the [`Pager`] (`PAGER_OPEN`, `PAGER_READER`, `PAGER_WRITER_*` in `pager.c`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransactionState {
    Open,
    Read,
    Write,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum VacuumCommitCleanupFailure {
    JournalDelete,
    LateShrink,
}

/// Evidence from the ordinary pager ERROR cleanup used by in-place VACUUM.
#[doc(hidden)]
#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub enum VacuumErrorCleanup {
    #[default]
    Incomplete,
    Released,
    LockUnknown,
}

#[derive(Default)]
struct VacuumRollbackObservation {
    failed_restore_io: bool,
    cleanup: VacuumErrorCleanup,
}

/// Journal operating mode (`PAGER_JOURNALMODE_*` in `sqlite/src/pager.h`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum JournalMode {
    Delete,
    Truncate,
    Persist,
    Memory,
    Off,
    Wal,
}

impl JournalMode {
    /// Lowercase canonical SQLite journal mode name (`sqlite3JournalModename` in `pager.c`).
    #[inline]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Delete => "delete",
            Self::Truncate => "truncate",
            Self::Persist => "persist",
            Self::Memory => "memory",
            Self::Off => "off",
            Self::Wal => "wal",
        }
    }

    /// Parses a `PRAGMA journal_mode = <mode>` value (case-insensitive ASCII).
    pub fn from_pragma_str(s: &str) -> Option<Self> {
        if s.eq_ignore_ascii_case("delete") {
            Some(Self::Delete)
        } else if s.eq_ignore_ascii_case("truncate") {
            Some(Self::Truncate)
        } else if s.eq_ignore_ascii_case("persist") {
            Some(Self::Persist)
        } else if s.eq_ignore_ascii_case("memory") {
            Some(Self::Memory)
        } else if s.eq_ignore_ascii_case("off") {
            Some(Self::Off)
        } else if s.eq_ignore_ascii_case("wal") {
            Some(Self::Wal)
        } else {
            None
        }
    }
}

/// Database locking mode (`PAGER_LOCKINGMODE_*` in `sqlite/src/pager.h`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LockingMode {
    Normal,
    Exclusive,
}

impl LockingMode {
    #[inline]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Exclusive => "exclusive",
        }
    }

    pub fn from_pragma_str(s: &str) -> Option<Self> {
        if s.eq_ignore_ascii_case("normal") {
            Some(Self::Normal)
        } else if s.eq_ignore_ascii_case("exclusive") {
            Some(Self::Exclusive)
        } else {
            None
        }
    }
}

/// `SQLITE_MAX_DEFAULT_PAGE_SIZE`: the largest page size a sector size can select.
const SQLITE_MAX_DEFAULT_PAGE_SIZE: u32 = 8192;

/// Configuration options passed when opening a [`Pager`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PagerOpenOptions {
    /// Candidate page size for brand-new/empty databases (`SQLITE_DEFAULT_PAGE_SIZE = 4096` in
    /// production; `1024` in the SQLite `testfixture` profile). Overwritten by the on-disk header
    /// on the first locked read if the database file is already populated.
    pub default_page_size: u32,
    /// Optional explicit byte-range lock geometry. When `None`, `vfs.lock_geometry()` is used;
    /// when `Some(g)` and `g != vfs.lock_geometry()`, opening fails closed with `ErrorCode::Misuse`.
    pub lock_geometry: Option<LockGeometry>,
    /// Optional logical database kind override (`NamedDisk`, `PrivateTemporary`, or `Memory`).
    pub db_kind: Option<DatabaseKind>,
    /// For [`DatabaseKind::PrivateTemporary`], selects in-memory backing (`temp_store = MEMORY`)
    /// while preserving `db_kind() == DatabaseKind::PrivateTemporary`.
    pub temp_in_memory: bool,
    /// Opens a read-only database in `immutable` mode (skips OS locking and shared memory creation).
    pub immutable: bool,
    /// Forces `-shm` to open read-only (`WAL_SHM_RDONLY`, testing read-only WAL-index / `bShmUnreliable`).
    pub readonly_shm: bool,
    /// Build-default synchronous level applied when entering WAL mode if the user has not explicitly
    /// overridden `PRAGMA synchronous` (`SQLITE_DEFAULT_WAL_SYNCHRONOUS = 2` in `sqliteInt.h:1501`).
    pub default_wal_synchronous: u8,
    /// Retains `<db>-wal` and `<db>-shm` on last-connection close (`SQLITE_FCNTL_PERSIST_WAL`).
    pub persist_wal: bool,
    /// Enables 8.3 sidecar filename shortening (`8_3_names=1` URI parameter, `SQLITE_ENABLE_8_3_NAMES`).
    pub enable_8_3_names: bool,
}

impl Default for PagerOpenOptions {
    fn default() -> Self {
        Self {
            default_page_size: SQLITE_DEFAULT_PAGE_SIZE,
            lock_geometry: None,
            db_kind: None,
            temp_in_memory: false,
            immutable: false,
            readonly_shm: false,
            default_wal_synchronous: 2,
            persist_wal: false,
            enable_8_3_names: false,
        }
    }
}

use pcache::{
    FastPgnoMap, PGHDR_DIRTY, PGHDR_DONT_WRITE, PGHDR_NEED_SYNC, PGHDR_WRITEABLE, PageCache, Stage2,
};

#[derive(Debug, Clone)]
struct SubsavepointSlot {
    orig_page_count: Pgno,
    orig_header: DatabaseHeader,
    /// `PagerSavepoint.pInSavepoint`: the pages (`<= orig_page_count`) this savepoint needs no
    /// further image of (modified, spilled or fetched NOCONTENT since it opened). The images
    /// themselves are the records of the main journal and of the sub-journal (`sjfd`).
    saved_pages: FastPgnoMap<()>,
    /// 4-word WAL savepoint token (`[mx_frame, cksum0, cksum1, n_ckpt]`) when `use_wal` is active.
    wal_savepoint: Option<[u32; WAL_SAVEPOINT_NDATA]>,
    /// `PagerSavepoint.bTruncateOnRelease`: true while every image saved since this savepoint
    /// opened was needed only by it or by savepoints inside it. C then cuts the sub-journal
    /// back to where the savepoint began when it is released; otherwise the records stay and
    /// a later rollback to an outer savepoint plays them back.
    truncate_on_release: bool,
    /// `PagerSavepoint.iOffset`: where the rollback journal ended when the savepoint was
    /// opened. A page journalled at or after it has its image for this savepoint in the main
    /// journal, any other saved page has it in the sub-journal.
    journal_off: u64,
    /// `PagerSavepoint.iHdrOffset` (pager.c:424-434): the end of the main-journal records that
    /// were written before the first journal header written after the savepoint opened; 0
    /// until such a header is written (`writeJournalHdr`, pager.c:1509-1514).
    hdr_offset: u64,
    /// `PagerSavepoint.iSubRec`: number of sub-journal records when the savepoint was opened.
    i_sub_rec: u32,
    /// `PagerSavepoint.nOrig` (the pager's database size; `orig_page_count` is the b-tree's).
    orig_db_size: Pgno,
}

/// Validation hook for `PRAGMA cell_size_check` (see [`Pager::set_page_load_check`]): returns
/// `false` when page `pgno` (`raw`, `usable_size` usable bytes) is a malformed b-tree page.
pub type PageLoadCheck = fn(pgno: Pgno, usable_size: u32, raw: &[u8]) -> bool;

#[derive(Debug, Clone)]
struct PendingByteCopy {
    raw_byte_size: u64,
    post_pending_tail: Option<(u64, Vec<u8>)>,
    new_header: DatabaseHeader,
    new_page_count: Pgno,
    /// `pgszSrc<pgszDest` (backup.c:495-546): the file is cut back by `backupTruncateFile()` before the
    /// commit; otherwise it shrinks only when the transaction ends (`pager_end_transaction`).
    early_truncate: bool,
}

/// The part of `sqlite3_backup` (backup.c) the pager sees: the destination (`pDestDb` side,
/// reached through `sink`) and `iNext`, the next source page to copy. The backup and the source
/// pager share it like C shares the `sqlite3_backup` object through `Pager.pBackup`.
#[derive(Debug, Default)]
pub struct BackupTracker {
    /// The destination of this backup, called where C calls `sqlite3BackupUpdate()`.
    pub sink: Option<Arc<dyn BackupSink>>,
    /// `p->iNext`: pages `< i_next` are already in the destination. The pager sets it to 1 where
    /// C calls `sqlite3BackupRestart()` (`pager_reset`, a WAL or in-memory commit/rollback).
    pub i_next: Pgno,
    /// `isFatalError(p->rc)` (backup.c:705): `p->rc` is neither OK, BUSY nor LOCKED (DONE and
    /// every real error). `backupUpdate` then no longer follows the source's writes while
    /// `iNext` stays where the last step left it.
    pub fatal: bool,
}

/// `backupUpdate()` (backup.c:677-701) as seen from the source pager: the destination of one
/// backup. `update` is called with the data just written for page `pgno` of the source (the
/// callers are the `sqlite3BackupUpdate()` sites of pager.c: `pager_write_pagelist`,
/// `pager_playback_one_page`, `pagerWalFrames`); the destination reacts to pages `< iNext`.
pub trait BackupSink: std::fmt::Debug + Send + Sync {
    fn update(&self, pgno: Pgno, data: &[u8]);
}

struct BackupAttachment {
    tracker: Arc<Mutex<BackupTracker>>,
}

#[inline]
fn derive_sidecar_path(canonical_db_path: &Path, suffix: &str) -> PathBuf {
    let mut os = canonical_db_path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

/// Source of a cursor's page reference. Mapped acquisitions have distinct identities even
/// when they refer to the same page number. A PCache reference follows its page on rekey.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct PageSource(u64);

impl PageSource {
    pub const CACHE: Self = Self(0);
}

struct HotJournalSection {
    record_count: u32,
    checksum_seed: u32,
    original_pages: Pgno,
}

#[derive(Clone, Copy)]
struct SqlJournalModeTransition {
    previous: JournalMode,
    target: JournalMode,
    keep_mode_after_busy: bool,
}

/// Manages page-level reads, writes, caching, rollback journaling, WAL protocol, crash recovery,
/// and sub-savepoints.
/// `SQLITE_MEMDB_DEFAULT_MAXSIZE`: the default `sqlite3GlobalConfig.mxMemdbSize`.
const MEMDB_DEFAULT_MAXSIZE: i64 = 1_073_741_824;

/// pager.c:3952 `disable_simulated_io_errors` (compiled only with SQLITE_TEST; here the
/// `test-diagnostics` feature): "These routines are used to avoid simulated errors in places
/// where we do not care about errors."
pub fn disable_simulated_io_errors() {
    #[cfg(feature = "test-diagnostics")]
    sqliters_types::test_diagnostics::set_simulated_io_errors_disabled(true);
}

/// pager.c:3956 `enable_simulated_io_errors`.
pub fn enable_simulated_io_errors() {
    #[cfg(feature = "test-diagnostics")]
    sqliters_types::test_diagnostics::set_simulated_io_errors_disabled(false);
}

pub struct Pager {
    /// `Pager.pTmpSpace` (`sqlite3PagerSetPagesize()`: `sqlite3PageMalloc(pageSize+8)`,
    /// `pager.c:3872`): the buffer `writeJournalHdr()` builds the journal header in.
    /// `tmp_guard` is its budget share.
    tmp_space: Vec<u8>,
    tmp_guard: sqliters_types::membudget::MemGuard,
    vfs: Arc<dyn Vfs>,
    lock_geometry: LockGeometry,
    db_kind: DatabaseKind,
    is_memdb_backing: bool,
    /// The database is a MemDB store (`memdb.c`): the image `sqlite3_deserialize` installed.
    /// An ordinary `:memory:` database is not one (`sqlite3_serialize` reads its pages).
    is_memstore: bool,
    /// The MemDB store's VFS (for `SQLITE_FCNTL_SIZE_LIMIT`).
    memstore_vfs: Option<Arc<MemoryVfs>>,
    /// `Pager.memVfs`: named memory storage still participates in file locking.
    mem_vfs: bool,

    db_path: Option<PathBuf>,
    journal_path: Option<PathBuf>,
    wal_path: Option<PathBuf>,
    shm_path: Option<PathBuf>,

    /// Backing `.db` handle (`None` for lazy file-backed `PrivateTemporary` prior to first spill,
    /// or after [`Pager::close`]).
    file: Option<Box<dyn VfsFile>>,
    private_file_kind: OpenFlags,
    journal_file: Option<Box<dyn VfsFile>>,
    /// `Pager.sjfd`: the sub-journal (pager.c:4601-4616), opened at the first record.
    sjfd: Option<memjournal::MemJournal>,
    /// `Pager.subjInMemory` (sqlite3PagerBegin).
    subj_in_memory: bool,
    wal: Option<Wal>,

    readonly: bool,
    /// The open flags asked for a read-only file (`db->openFlags` in C); `readonly` may also
    /// be set because the file could only be opened for reading.
    readonly_requested: bool,
    immutable: bool,
    /// `Pager.noLock` (pager.c:5078,5099): the VFS is never asked to lock the database file.
    no_lock: bool,
    immutable_uri: bool,
    readonly_shm: bool,
    persist_wal: bool,
    suppress_auto_wal: bool,
    closed: bool,
    // PAGER_ERROR is a pager state independent of the b-tree transaction.
    pager_error: Option<SqliteError>,
    error_unlock_pending: bool,
    /// A TEMP database's pager left the ERROR state with its journal open: the next shared-lock
    /// acquisition plays the journal back (`sqlite3PagerSharedLock`, pager.c:5447).
    temp_journal_replay_pending: bool,
    error_lock_unknown: bool,
    vacuum_lock_error: Option<SqliteError>,
    synchronous: u8,
    synchronous_user_set: bool,
    default_wal_synchronous: u8,
    locking_mode: LockingMode,
    /// The mode last asked for with `set_locking_mode`, even where the pager ignores it
    /// (memdb pagers are always exclusive here, while C's start in NORMAL mode and take PRAGMA).
    locking_mode_requested: LockingMode,
    journal_mode: JournalMode,
    // The target is visible while the page-one write belongs to the
    // statement paused at its result row.
    pending_sql_journal_mode: Option<SqlJournalModeTransition>,
    sql_journal_mode_after_busy: Option<JournalMode>,
    journal_size_limit: i64,

    header: DatabaseHeader,
    header_loaded: bool,
    page_size_fixed: bool,
    /// `Pager.iDataVersion` (`pager.c:669`), the value behind `PRAGMA data_version`: starts at 1
    /// (C resets the cache once while opening) and is incremented wherever C calls
    /// `pager_reset()` — the database was changed by another connection, or the page size of
    /// the cache changed. Commits of this connection leave it alone (C adds one in
    /// `sqlite3PagerCommitPhaseTwo` and takes it back in `sqlite3BtreeCommitPhaseTwo`).
    data_version: u32,
    /// Encoding chosen with `PRAGMA encoding` (or inherited from the connection) for a database
    /// whose header does not record one yet. The header is re-read from disk at the start of
    /// every transaction, so the choice is kept here and re-applied until the first table
    /// writes it into the file.
    pending_encoding: Option<TextEncoding>,
    /// This connection committed page 1 into the WAL since it last loaded it. C stamps such a
    /// page with `dbFileVers + 1` without updating `Pager.dbFileVers`, so the first shared lock
    /// taken after it leaves WAL mode sees a "changed" file and resets the cache once.
    dv_wal_page1_written: bool,
    /// `PRAGMA cell_size_check`: validation run on a page when it is loaded from disk to be
    /// read as a b-tree page (`btreeInitPage` → `btreeCellSizeCheck`).
    page_load_check: Option<PageLoadCheck>,
    page_count: Pgno,
    configured_auto_vacuum: AutoVacuumMode,
    writable_schema: bool,
    next_page_size: Option<u32>,
    pending_byte_copy: Option<PendingByteCopy>,
    staged_raw_copy: bool,

    /// The page cache (`Pager.pPCache`): content and C's bookkeeping, see `pcache.rs`.
    cache: PageCache,
    /// Live PGHDR_MMAP equivalents, separate from PCache and its reference counts.
    mapped_pages: HashMap<PageSource, FetchPage>,
    next_mapped_id: u64,
    /// `Pager.doNotSpill` (`SPILLFLAG_OFF` / `SPILLFLAG_ROLLBACK` / `SPILLFLAG_NOSYNC`).
    do_not_spill: u8,
    /// A page reference taken by a page access of a caller that holds no reference itself
    /// (0 = none). It is given back at the next pager call (the slice the access returned
    /// cannot be alive any more by then).
    transient_pin: Pgno,
    /// The b-tree layer's reference on page 1 (`BtShared.pPage1`), held from the start of a
    /// transaction to its end.
    page1_ref: bool,
    /// `db->setlkTimeout` mirrored into the pager/WAL (`SQLITE_ENABLE_SETLK_TIMEOUT`).
    #[cfg(feature = "setlk-timeout")]
    setlk_timeout_ms: i32,
    /// The read transaction being opened only looks at the file header (page size, page
    /// count); C has no transaction there and fetches nothing.
    header_probe: bool,
    /// See [`Pager::pcache_epoch`].
    pcache_epoch: u32,
    /// `Pager.dbSize`: the physical snapshot count established by SharedLock,
    /// then the pager image size during a write. It differs from `page_count` (the b-tree layer's
    /// `BtShared.nPage`): an incremental-vacuum step inside a transaction shortens only the
    /// b-tree's image; the pager's stays until `sqlite3PagerTruncateImage` at commit. A dirty
    /// page up to this size is still written when the cache lets it go, and a page up to
    /// this size that the b-tree allocates again is read from the file.
    db_size: Pgno,
    /// Pager.dbHintSize limits size hints during a rollback journal write.
    db_hint_size: Pgno,
    /// `BtShared.bDoTruncate`: the image was shortened in this transaction, so a page
    /// appended now "may contain content that is required in the event of a rollback" and is
    /// fetched with its content (and journalled) instead of `PAGER_GET_NOCONTENT`.
    image_truncated: bool,
    /// Page 1 was overwritten as raw bytes in this write transaction (`sqlite_dbpage`): the
    /// header the pager held then, and the page count of the moment. C keeps the bytes as
    /// written: its commit stamps only the change counter and the version
    /// (`pager_write_changecounter`), and the b-tree writes back only what it changes later.
    page1_raw: Option<(DatabaseHeader, Pgno)>,
    /// `SQLITE_ResetDatabase` (`SQLITE_DBCONFIG_RESET_DATABASE`) of the connection.
    reset_database: bool,
    /// `readonly` was set only because page 1 has a write version above 2 (`BTS_READ_ONLY`
    /// of lockBtree), which `SQLITE_ResetDatabase` clears again in sqlite3BtreeBeginTrans.
    header_readonly: bool,
    /// `Pager.aStat[]`: `PAGER_STAT_HIT`, `PAGER_STAT_MISS`, `PAGER_STAT_WRITE`,
    /// `PAGER_STAT_SPILL` (`sqlite3_db_status(SQLITE_DBSTATUS_CACHE_*)`).
    a_stat: [u64; 4],
    /// SQLITE_DBCONFIG_LEGACY_FILE_FORMAT of the connection: the first table of a new database
    /// records schema format 1 instead of 4.
    legacy_file_format: bool,
    /// `Pager.nRead` (SQLITE_TEST): database pages read by `readDbPage`.
    n_read: u32,
    state: TransactionState,

    /// Transaction-level undo state for atomic rollback
    tx_orig_page_count: Pgno,
    /// `Pager.dbOrigSize` as the journal header stores it (pager.c:1576): the pager's own size
    /// (the file's page count read by SharedLock, `pagerPagecount`), not the b-tree's image.
    tx_orig_db_size: Pgno,
    /// pager.c `Pager.dbFileSize`: pages in the database file; valid in a write transaction
    /// (`sqlite3PagerBegin`, pager.c:6063; grown by pager_write_pagelist, pager.c:4571)
    db_file_size: Pgno,
    tx_orig_header: DatabaseHeader,
    tx_orig_auto_vacuum: AutoVacuumMode,
    tx_journaled: Bitvec,
    /// `Pager.nRec`: page records in the current section of the rollback journal.
    journal_records_written: u32,
    /// `Pager.journalOff`.
    journal_off: u64,
    /// `Pager.journalHdr`: offset of the header of the current journal section. Every record
    /// that ends at or before it is in a synced section.
    journal_hdr: u64,
    journal_nonce: u32,
    journal_sector_size: u32,
    journal_started_in_tx: bool,
    cache_modified: bool,
    change_counter_bumped: bool,
    /// C Pager.changeCountDone survives commits while the file lock is retained.
    change_count_done: bool,
    /// `Pager.dbFileVers` (`pager.c`), change-counter part: the counter of the page 1 image this
    /// pager last loaded from storage (database file or WAL) or last wrote to the database file
    /// itself. A commit stamps `db_file_vers_cc + 1` (`pager_write_changecounter`); a WAL commit
    /// does not advance it, so the stamp stays constant while page 1 stays cached.
    db_file_vers_cc: u32,
    /// Full Pager.dbFileVers image, including size and freelist fields. It
    /// records storage reads/writes, rather than the mutable in-memory header.
    db_file_vers: [u8; 16],
    /// Pager.hasHeldSharedLock: the first acquisition needs no version probe.
    has_held_shared_lock: bool,
    /// A pager reader survives the end of an EXCLUSIVE Btree transaction.
    /// A WAL connection can keep its physical SHARED lock while its pager is
    /// OPEN, so the physical lock alone cannot identify a retained reader.
    reader_snapshot_held: bool,
    /// True once `commit` has started writing/truncating the main database file (`PAGER_WRITER_DBMOD`).
    db_file_modified: bool,
    /// True once `write_super_journal` has recorded a super-journal pointer in this tx (`pPager->setSuper`).
    set_super: bool,
    /// True once Phase 1 of `commit` (`.db` page flush + truncate + sync) has finished (`PAGER_WRITER_FINISHED`).
    commit_phase_one_done: bool,

    subsavepoints: Vec<SubsavepointSlot>,
    /// `Pager.nSubRec`: number of records in the sub-journal.
    n_sub_rec: u32,
    /// The first slot of `subsavepoints` stands for C's "transaction savepoint" (a `SAVEPOINT`
    /// run in autocommit mode: `db->isTransactionSavepoint`). C does not count it in
    /// `db->nSavepoint`, so its pager has no savepoint open for it (`Pager.nSavepoint`).
    transaction_savepoint: bool,
    sp_slot_pool: Vec<SubsavepointSlot>,
    sp_page_buf_pool: Vec<Vec<u8>>,
    backup_trackers: Vec<BackupAttachment>,
    /// `mxPgno`: a page beyond it is not fetched (`getPageNormal`: SQLITE_FULL). Set by the
    /// port of C's VDBE for the statements it runs (`PRAGMA max_page_count`); the core's
    /// executor checks the page count after its writes instead.
    mx_pgno: Pgno,
    /// PAGER_FULLFSYNC / PAGER_CKPT_FULLFSYNC, independent of the safety level.
    full_fsync: bool,
    checkpoint_full_fsync: bool,
    /// Pager.szMmap. pagerOpentemp does not apply a pending request to the VFS.
    mmap_limit: i64,
    use_fetch: bool,
    /// Commits of this pager: each advanced C's iDataVersion, compensated in data_version.
    own_commit_versions: u32,
    mapping_attempted: bool,
}

impl Pager {
    /// Opens an OS-backed database file using [`OsVfs`] and default [`PagerOpenOptions`].
    pub fn open_file(path: impl AsRef<Path>, flags: OpenFlags) -> Result<Self> {
        let vfs: Arc<dyn Vfs> = Arc::new(OsVfs::new());
        Self::open_with_options(vfs, Some(path.as_ref()), flags, PagerOpenOptions::default())
    }

    /// Creates an isolated in-memory database using [`MemoryVfs`] and default [`PagerOpenOptions`].
    pub fn open_in_memory() -> Result<Self> {
        let vfs: Arc<dyn Vfs> = Arc::new(MemoryVfs::new());
        Self::open_with_options(
            vfs,
            None,
            OpenFlags::READWRITE | OpenFlags::CREATE | OpenFlags::MEMORY,
            PagerOpenOptions::default(),
        )
    }

    /// Opens a database on a custom [`Vfs`] implementation with default [`PagerOpenOptions`].
    pub fn open_with_vfs(vfs: Arc<dyn Vfs>, path: Option<&Path>, flags: OpenFlags) -> Result<Self> {
        Self::open_with_options(vfs, path, flags, PagerOpenOptions::default())
    }

    /// Opens an isolated private temporary database (`""` / `TEMP`) on `vfs`.
    pub fn open_private_temporary(
        vfs: Arc<dyn Vfs>,
        mut options: PagerOpenOptions,
    ) -> Result<Self> {
        options.db_kind = Some(DatabaseKind::PrivateTemporary);
        Self::open_with_options(
            vfs,
            None,
            OpenFlags::READWRITE
                | OpenFlags::CREATE
                | OpenFlags::EXCLUSIVE
                | OpenFlags::TEMP_DB
                | OpenFlags::DELETEONCLOSE,
            options,
        )
    }

    /// Opens the anonymous, journal-less backing of a single ephemeral index.
    #[doc(hidden)]
    pub fn open_transient_index(
        vfs: Arc<dyn Vfs>,
        mut options: PagerOpenOptions,
    ) -> Result<Self> {
        options.temp_in_memory = false;
        let mut pager = Self::open_private_temporary(vfs, options)?;
        pager.private_file_kind = OpenFlags::TRANSIENT_DB;
        pager.journal_mode = JournalMode::Off;
        Ok(pager)
    }

    /// Opens a database on `vfs` using explicit [`PagerOpenOptions`].
    ///
    /// Does **not** read or validate the 100-byte database header, inspect `-wal`, or replay any
    /// `<db>-journal` during open (`TransactionState::Open`, `LockLevel::NoLock`,
    /// `header_loaded = false`). Authoritative header loading and hot-journal recovery occur under
    /// `LockLevel::Shared` on the first [`Self::begin_read`] / [`Self::begin_write`].
    pub fn open_with_options(
        vfs: Arc<dyn Vfs>,
        path: Option<&Path>,
        flags: OpenFlags,
        options: PagerOpenOptions,
    ) -> Result<Self> {
        if !DatabaseHeader::is_valid_page_size(options.default_page_size) {
            return Err(SqliteError::misuse(format!(
                "invalid default_page_size {}: must be power of two in 512..=65536",
                options.default_page_size
            )));
        }

        let vfs_geom = vfs.lock_geometry();
        let lock_geometry = match options.lock_geometry {
            Some(g) if g != vfs_geom => {
                return Err(SqliteError::misuse(format!(
                    "PagerOpenOptions lock_geometry ({:#x}) conflicts with VFS lock_geometry ({:#x})",
                    g.pending_byte_offset(),
                    vfs_geom.pending_byte_offset()
                )));
            }
            Some(g) => g,
            None => vfs_geom,
        };

        let inferred_kind =
            if path == Some(Path::new(":memory:")) || flags.contains(OpenFlags::MEMORY) {
                DatabaseKind::Memory
            } else if path.is_none() || path.is_some_and(|p| p.as_os_str().is_empty()) {
                DatabaseKind::PrivateTemporary
            } else {
                DatabaseKind::NamedDisk
            };
        let db_kind = options.db_kind.unwrap_or(inferred_kind);

        let is_memdb_backing = match db_kind {
            DatabaseKind::Memory => true,
            DatabaseKind::PrivateTemporary => options.temp_in_memory,
            DatabaseKind::NamedDisk => false,
        };

        let (db_path, journal_path, wal_path, shm_path, file, readonly) = match db_kind {
            DatabaseKind::NamedDisk => {
                let raw_path = path.ok_or_else(|| {
                    SqliteError::misuse("DatabaseKind::NamedDisk requires a non-empty path")
                })?;
                if raw_path.as_os_str().is_empty()
                    || raw_path == Path::new(":memory:")
                    || flags.contains(OpenFlags::MEMORY)
                {
                    return Err(SqliteError::misuse(
                        "DatabaseKind::NamedDisk cannot be used with empty or :memory: path",
                    ));
                }
                let canonical = vfs.full_pathname(raw_path)?;
                // pager.c:4887 sqlite3PagerOpen: "if( rc==SQLITE_OK && nPathname+8>pVfs->mxPathname )
                // rc = SQLITE_CANTOPEN_BKPT": the journal name would not fit, so the database
                // could not even be checked for a hot journal.
                if canonical.as_os_str().len() + 8 > vfs.max_pathname() {
                    return Err(SqliteError::new(ErrorCode::CantOpen, ErrorCode::CantOpen.as_str()));
                }
                let mut jpath = derive_sidecar_path(&canonical, "-journal");
                let mut wpath = derive_sidecar_path(&canonical, "-wal");
                let mut spath = derive_sidecar_path(&canonical, "-shm");
                if super_journal::ENABLE_8_3_NAMES && options.enable_8_3_names {
                    // pager.c:5033, 5047 (`sqlite3FileSuffix3`): shorten journal/wal/shm extensions.
                    let shorten = |p: &mut PathBuf| {
                        if let Some(s) = p.to_str() {
                            let mut owned = s.to_owned();
                            apply_8_3_suffix(&mut owned);
                            *p = PathBuf::from(owned);
                        }
                    };
                    shorten(&mut jpath);
                    shorten(&mut wpath);
                    shorten(&mut spath);
                }

                let open_target = if flags.contains(OpenFlags::NOFOLLOW) {
                    raw_path
                } else {
                    canonical.as_path()
                };
                let opened = vfs.open(Some(open_target), flags | OpenFlags::MAIN_DB)?;
                if options.persist_wal {
                    let mut mode = 1;
                    let _ = opened.persist_wal_mode(&mut mode);
                }
                let ro = opened.is_readonly() || flags.is_readonly();
                (
                    Some(canonical),
                    Some(jpath),
                    Some(wpath),
                    Some(spath),
                    Some(opened),
                    ro,
                )
            }
            DatabaseKind::Memory => {
                let mem_vfs = MemoryVfs::with_lock_geometry(lock_geometry);
                let mem_flags = if flags.is_readonly() {
                    OpenFlags::READONLY | OpenFlags::MEMORY
                } else {
                    OpenFlags::READWRITE | OpenFlags::CREATE | OpenFlags::MEMORY
                };
                let opened = mem_vfs.open(None, mem_flags)?;
                let ro = opened.is_readonly() || flags.is_readonly();
                (None, None, None, None, Some(opened), ro)
            }
            DatabaseKind::PrivateTemporary => {
                if is_memdb_backing {
                    let mem_vfs = MemoryVfs::with_lock_geometry(lock_geometry);
                    let mem_flags = if flags.is_readonly() {
                        OpenFlags::READONLY | OpenFlags::MEMORY
                    } else {
                        OpenFlags::READWRITE | OpenFlags::CREATE | OpenFlags::MEMORY
                    };
                    let opened = mem_vfs.open(None, mem_flags)?;
                    let ro = opened.is_readonly() || flags.is_readonly();
                    (None, None, None, None, Some(opened), ro)
                } else {
                    // File-backed temporary DB (`temp_in_memory == false`):
                    // defer opening the anonymous `TEMP_DB | DELETEONCLOSE | EXCLUSIVE` OS file
                    // until the first write transaction!
                    let ro = flags.is_readonly();
                    (None, None, None, None, None, ro)
                }
            }
        };

        // pager.c:5078-5083: a named file honours the `nolock` URI parameter, and a file whose
        // device reports SQLITE_IOCAP_IMMUTABLE is opened read-only and treated like a temp file
        // (act_like_temp_file: eState READER, eLock EXCLUSIVE, noLock 1).
        let mut no_lock = false;
        let mut immutable = options.immutable;
        let mut immutable_uri = false;
        if db_kind == DatabaseKind::NamedDisk {
            no_lock = sqliters_vfs::uri_boolean(&sqliters_vfs::open_uri_params(), "nolock", false);
            if file.as_deref().is_some_and(|f| f.device_characteristics() & sqliters_vfs::IOCAP_IMMUTABLE != 0) {
                immutable = true;
                immutable_uri = true;
            }
        }
        if immutable {
            no_lock = true;
        }
        let readonly = readonly || immutable;
        let readonly_requested = flags.is_readonly();

        let mem_vfs = vfs.is_sqlite_memdb();
        let journal_mode = if is_memdb_backing || mem_vfs {
            JournalMode::Memory
        } else {
            JournalMode::Delete
        };

        // sqlite3PagerOpen: a file opened for read/write takes the larger of the default page
        // size and the sector size (setSectorSize: 512 under POWERSAFE_OVERWRITE), at most
        // SQLITE_MAX_DEFAULT_PAGE_SIZE, as the page size of a database it creates.
        let mut default_page_size = options.default_page_size;
        if db_kind == DatabaseKind::NamedDisk
            && !readonly
            && let Some(f) = file.as_deref()
        {
            let sector = if f.device_characteristics() & sqliters_vfs::IOCAP_POWERSAFE_OVERWRITE != 0 {
                512
            } else {
                let raw = f.sector_size();
                if raw < 32 { 512 } else { raw.min(MAX_JOURNAL_SECTOR_BYTES) }
            };
            if default_page_size < sector {
                default_page_size = sector.min(SQLITE_MAX_DEFAULT_PAGE_SIZE);
            }
        }
        let mut candidate_header = DatabaseHeader::new_with_page_size(default_page_size);
        candidate_header.database_size_pages = 0;

        let tmp_guard = Self::charge_pager_tmp(candidate_header.page_size)?;
        Ok(Self {
            tmp_space: vec![0u8; candidate_header.page_size as usize + 8],
            tmp_guard,
            vfs,
            lock_geometry,
            db_kind,
            is_memdb_backing,
            is_memstore: false,
            memstore_vfs: None,
            mem_vfs,
            mx_pgno: sqliters_types::limits::SQLITE_MAX_PAGE_COUNT, // pager.c:5140
            db_path,
            journal_path,
            wal_path,
            shm_path,
            file,
            private_file_kind: OpenFlags::TEMP_DB,
            journal_file: None,
            sjfd: None,
            subj_in_memory: false,
            wal: None,
            readonly,
            readonly_requested,
            immutable,
            no_lock,
            immutable_uri,
            readonly_shm: options.readonly_shm,
            persist_wal: options.persist_wal,
            suppress_auto_wal: false,
            closed: false,
            pager_error: None,
            error_unlock_pending: false,
            temp_journal_replay_pending: false,
            error_lock_unknown: false,
            vacuum_lock_error: None,
            synchronous: 2,
            synchronous_user_set: false,
            default_wal_synchronous: options.default_wal_synchronous.min(3),
            // pager.c:5067,5118: memory, private TEMP and immutable files
            // use tempFile semantics, including exclusiveMode=1.
            locking_mode_requested: LockingMode::Normal,
            locking_mode: if is_memdb_backing || db_kind == DatabaseKind::PrivateTemporary || options.immutable {
                LockingMode::Exclusive
            } else { LockingMode::Normal },
            journal_mode,
            pending_sql_journal_mode: None,
            sql_journal_mode_after_busy: None,
            journal_size_limit: -1,
            header: candidate_header,
            header_loaded: false,
            page_size_fixed: false,
            data_version: 1,
            pending_encoding: None,
            dv_wal_page1_written: false,
            page_load_check: None,
            page_count: 0,
            configured_auto_vacuum: AutoVacuumMode::None,
            writable_schema: false,
            next_page_size: None,
            pending_byte_copy: None,
            staged_raw_copy: false,
            cache: {
                // `sqlite3PagerOpen` → `sqlite3PcacheOpen(szPageDflt, nExtra, !memDb, ..)`, then
                // `sqlite3BtreeOpen` → `sqlite3BtreeSetCacheSize(SQLITE_DEFAULT_CACHE_SIZE)`.
                let mut c = PageCache::new(default_page_size, !is_memdb_backing);
                c.tr_id = pcache_trace_id(db_kind);
                // (`sqlite3PagerSetFlags` runs when the pager is opened: cache spill is on)
                pcache::pctr!(c, "TR|pc|flags|c={} spilloff=0", c.tr_id);
                c.set_cachesize(-2000);
                c
            },
            do_not_spill: 0,
            transient_pin: 0,
            mapped_pages: HashMap::new(),
            next_mapped_id: 0,
            page1_ref: false,
            #[cfg(feature = "setlk-timeout")]
            setlk_timeout_ms: 0,
            header_probe: false,
            pcache_epoch: 0,
            db_size: 0,
            db_hint_size: 0,
            image_truncated: false,
            page1_raw: None,
            reset_database: false,
            header_readonly: false,
            a_stat: [0; 4],
            legacy_file_format: false,
            n_read: 0,
            state: TransactionState::Open,
            tx_orig_page_count: 0,
            tx_orig_db_size: 0,
            db_file_size: 0,
            tx_orig_header: DatabaseHeader::default(),
            tx_orig_auto_vacuum: AutoVacuumMode::None,
            tx_journaled: Bitvec::new(64),
            journal_records_written: 0,
            journal_off: 0,
            journal_hdr: 0,
            journal_nonce: 0,
            journal_sector_size: 512,
            journal_started_in_tx: false,
            cache_modified: false,
            change_counter_bumped: false,
            change_count_done: is_memdb_backing || db_kind == DatabaseKind::PrivateTemporary || options.immutable,
            db_file_vers_cc: 0,
            db_file_vers: [0; 16],
            has_held_shared_lock: false,
            reader_snapshot_held: false,
            db_file_modified: false,
            set_super: false,
            commit_phase_one_done: false,
            subsavepoints: Vec::new(),
            n_sub_rec: 0,
            transaction_savepoint: false,
            sp_slot_pool: Vec::new(),
            sp_page_buf_pool: Vec::new(),
            backup_trackers: Vec::new(),
            full_fsync: false,
            checkpoint_full_fsync: false,
            mmap_limit: 0,
            use_fetch: false,
            own_commit_versions: 0,
            mapping_attempted: false,
        })
    }

    #[inline]
    fn ensure_not_closed(&self) -> Result<()> {
        self.ensure_open_for_lock_recovery()?;
        self.check_vacuum_lock()
    }

    fn ensure_open_for_lock_recovery(&self) -> Result<()> {
        if self.closed {
            return Err(SqliteError::misuse("pager is closed"));
        }
        self.check_pager_error()
    }

    #[inline]
    fn check_vacuum_lock(&self) -> Result<()> {
        if self.error_lock_unknown && let Some(error) = &self.vacuum_lock_error {
            return Err(error.clone());
        }
        Ok(())
    }

    /// The error [`Self::set_unavailable`] set, if any.
    pub fn unavailable(&self) -> Option<&SqliteError> {
        self.pager_error.as_ref()
    }

    /// Every later request fails with `error` (`pPager->errCode`, pager.c:1994, set by hand).
    pub fn set_unavailable(&mut self, error: SqliteError) {
        self.pager_error = Some(error);
    }

    #[inline]
    fn check_pager_error(&self) -> Result<()> {
        match &self.pager_error {
            Some(error) => Err(error.clone()),
            None => Ok(()),
        }
    }

    /// pager_error (pager.c:1994): these failures invalidate the cache, and all
    /// subsequent pager access reports the original extended result code.
    fn latch_pager_error(&mut self, error: &SqliteError) {
        if self.pager_error.is_none() && !self.is_memdb_backing
            && matches!(error.code, ErrorCode::IoErr | ErrorCode::Full)
        {
            self.pager_error = Some(error.clone());
        }
    }

    #[inline]
    fn db_file(&self) -> Result<&dyn VfsFile> {
        self.check_vacuum_lock()?;
        self.file
            .as_deref()
            .ok_or_else(|| SqliteError::misuse("database backing file is not open"))
    }

    #[inline]
    #[allow(unexpected_cfgs)]
    fn lock_db_file(&self, level: LockLevel) -> Result<()> {
        if self.uses_temp_file_semantics() || self.no_lock {
            return Ok(());
        }
        if let Some(ref f) = self.file {
            #[cfg(sqliters_dtrace)]
            {
                // pagerLockDb: "if( pPager->eLock<eLock ) rc = sqlite3OsLock(pPager->fd, eLock)"
                let c_level = |l: LockLevel| match l {
                    LockLevel::NoLock => 0,
                    LockLevel::Shared => 1,
                    LockLevel::Reserved => 2,
                    LockLevel::Pending => 3,
                    LockLevel::Exclusive => 4,
                };
                let from = f.lock_level();
                if level >= LockLevel::Reserved && from < level && !self.is_memdb_backing {
                    let res = f.lock(level);
                    pcache::pctr!(
                        self.cache,
                        "TR|pc|lock|c={} from={} to={} rc={}",
                        self.cache.tr_id,
                        c_level(from),
                        c_level(level),
                        res.as_ref().err().map_or(0, |e| e.code as i32)
                    );
                    return res;
                }
            }
            // pagerLockDb (pager.c:1151-1161): xLock only when the requested level is
            // stronger than the held one (UNKNOWN_LOCK has no counterpart here).
            if f.lock_level() < level {
                f.lock(level)?;
            }
        }
        Ok(())
    }

    #[inline]
    fn unlock_db_file(&mut self, level: LockLevel) -> Result<()> {
        if level == LockLevel::NoLock {
            self.release_mapped_pages();
        }
        // pagerUnlockDb resets this even when xUnlock fails.
        self.change_count_done = self.uses_temp_file_semantics();
        if self.uses_temp_file_semantics() || self.no_lock {
            return Ok(());
        }
        if let Some(ref f) = self.file {
            f.unlock(level)?;
        }
        Ok(())
    }

    /// Acquires `LockLevel::Exclusive` on `.db`, restoring the prior lock level (and releasing any
    /// intermediate `Pending` lock) on failure (`pagerExclusiveLock` in `sqlite/src/pager.c:7635`).
    fn acquire_exclusive_lock_or_restore(&mut self) -> Result<()> {
        if self.uses_temp_file_semantics() || self.no_lock {
            return Ok(());
        }
        if let Some(ref f) = self.file {
            let orig = f.lock_level();
            if orig == LockLevel::NoLock {
                f.lock(LockLevel::Shared)?;
            }
            let shared_lvl = f.lock_level();
            if let Err(e) = f.lock(LockLevel::Exclusive) {
                self.change_count_done = self.uses_temp_file_semantics();
                let _ = f.unlock(shared_lvl);
                if orig == LockLevel::NoLock {
                    let _ = f.unlock(LockLevel::NoLock);
                }
                return Err(e);
            }
        }
        Ok(())
    }

    #[inline]
    pub const fn use_wal(&self) -> bool {
        self.wal.is_some()
    }

    /// Returns a shared reference to the open [`Wal`] session, if active.
    #[inline]
    pub const fn wal(&self) -> Option<&Wal> {
        self.wal.as_ref()
    }

    #[inline]
    pub fn wal_mut(&mut self) -> Option<&mut Wal> {
        self.wal.as_mut()
    }

    /// Updates `db->setlkTimeout` on this pager and its active WAL handle
    /// (`sqlite3PagerWalDb` / `sqlite3WalDb`, `pager.c:7862`, `wal.c:2178`).
    #[cfg(feature = "setlk-timeout")]
    pub fn set_setlk_timeout(&mut self, ms: i32) {
        self.setlk_timeout_ms = ms;
        if let Some(ref mut wal) = self.wal {
            wal.set_setlk_timeout(ms);
        }
    }

    #[inline]
    fn wal_sync_flags(&self) -> Option<SyncFlags> {
        if self.is_memdb_backing || self.db_kind == DatabaseKind::PrivateTemporary {
            None
        } else if self.synchronous >= 2 {
            Some(self.file_sync_flags())
        } else {
            None
        }
    }

    #[inline]
    fn ckpt_sync_flags(&self) -> Option<SyncFlags> {
        if self.is_memdb_backing || self.db_kind == DatabaseKind::PrivateTemporary {
            None
        } else if self.synchronous >= 1 {
            Some(if self.checkpoint_full_fsync { SyncFlags::Full } else { self.file_sync_flags() })
        } else {
            None
        }
    }

    #[inline]
    fn apply_default_wal_synchronous_if_unset(&mut self) {
        if !self.synchronous_user_set {
            self.synchronous = self.default_wal_synchronous;
        }
    }

    #[inline]
    pub const fn is_closed(&self) -> bool {
        self.closed
    }

    #[inline]
    pub const fn is_readonly(&self) -> bool {
        self.readonly
    }

    #[inline]
    pub const fn is_immutable(&self) -> bool {
        self.immutable
    }

    /// Use SQLite's main-file snapshot for an immutable URI database.
    #[doc(hidden)]
    pub fn use_immutable_uri_snapshot(&mut self) {
        debug_assert!(self.immutable && self.state == TransactionState::Open && self.wal.is_none());
        self.immutable_uri = true;
    }

    #[inline]
    pub const fn db_kind(&self) -> DatabaseKind {
        self.db_kind
    }

    #[inline]
    pub const fn is_memdb_backing(&self) -> bool {
        self.is_memdb_backing
    }

    #[inline]
    pub const fn is_in_memory(&self) -> bool {
        self.is_memdb_backing
    }

    /// Temporary databases open their backing file only when pages have to spill.
    #[doc(hidden)]
    pub fn backing_file_is_open(&self) -> bool {
        !self.is_memdb_backing && self.file.is_some()
    }

    /// Delegates pragma handling to this database's active VFS file.
    pub fn pragma_file_control(&self, name: &str, value: Option<&str>) -> Result<Option<String>> {
        self.file.as_ref().map_or(Ok(None), |file| file.pragma_file_control(name, value))
    }

    /// Returns `true` when the pager is backed by heap memory or a temporary file (`sqlite3PagerIsMemdb`).
    #[inline]
    pub const fn is_pager_memdb(&self) -> bool {
        self.is_memdb_backing || self.mem_vfs
            || !matches!(self.db_kind, DatabaseKind::NamedDisk) || self.immutable
    }

    /// Returns `true` when WAL mode is active or configured (`use_wal() || journal_mode == Wal`).
    #[inline]
    pub const fn is_wal_mode(&self) -> bool {
        self.use_wal() || matches!(self.journal_mode, JournalMode::Wal)
    }

    /// Returns `true` once Phase 1 of a write commit has flushed `.db`.
    #[inline]
    pub const fn is_commit_phase_one_done(&self) -> bool {
        self.commit_phase_one_done
    }

    /// Acquires `LockLevel::Exclusive` on the database file when in an active rollback-mode write
    /// transaction (`sqlite3PagerExclusiveLock` in `sqlite/src/pager.c:6485-6498`).
    pub fn acquire_exclusive_lock(&mut self) -> Result<()> {
        self.ensure_not_closed()?;
        if self.state == TransactionState::Write && !self.use_wal() && !self.is_memdb_backing {
            self.lock_db_file(LockLevel::Exclusive)?;
        }
        Ok(())
    }

    /// Returns `true` when this pager is an active durable rollback-journal write participant that
    /// increments `nTrans` in `vdbeCommit` (`sqlite/src/vdbeaux.c:2969-2987`).
    #[inline]
    pub const fn needs_super_journal_in_write_tx(&self) -> bool {
        matches!(self.state, TransactionState::Write)
            && self.synchronous > 0
            && !self.use_wal()
            && matches!(
                self.journal_mode(),
                JournalMode::Delete | JournalMode::Persist | JournalMode::Truncate
            )
            && !self.is_pager_memdb()
    }

    /// Returns `true` when a raw backup image is staged in the active write tx.
    #[inline]
    pub const fn has_staged_raw_copy(&self) -> bool {
        self.staged_raw_copy
    }

    /// Returns the pre-transaction page size when in a write transaction, or the current page size.
    #[inline]
    pub const fn tx_orig_page_size(&self) -> u32 {
        if matches!(self.state, TransactionState::Write) && self.tx_orig_header.page_size > 0 {
            self.tx_orig_header.page_size
        } else {
            self.header.page_size
        }
    }

    /// Returns the current WAL snapshot signature `(salt0, salt1, mx_frame)` when in WAL mode.
    #[inline]
    pub fn wal_snapshot_signature(&self) -> Option<(u32, u32, u32)> {
        self.wal.as_ref().map(|wal| {
            let hdr = wal.header();
            (hdr.salt[0], hdr.salt[1], hdr.mx_frame)
        })
    }

    /// `sqlite3PagerSnapshotGet` (`pager.c:7884-7890`).
    #[cfg(feature = "snapshot-code")]
    pub fn snapshot_get(&self) -> Result<WalSnapshot> {
        let Some(ref wal) = self.wal else {
            return Err(SqliteError::new(ErrorCode::Error, ErrorCode::Error.as_str()));
        };
        wal.snapshot_get()
    }

    /// `sqlite3PagerSnapshotOpen` (`pager.c:7897-7908`).
    #[cfg(feature = "snapshot-code")]
    pub fn snapshot_open(&mut self, snapshot: Option<WalSnapshot>) -> Result<()> {
        let Some(ref mut wal) = self.wal else {
            return Err(SqliteError::new(ErrorCode::Error, ErrorCode::Error.as_str()));
        };
        wal.snapshot_open(snapshot);
        Ok(())
    }

    /// `sqlite3PagerSnapshotRecover` (`pager.c:7914-7922`).
    #[cfg(feature = "snapshot-code")]
    pub fn snapshot_recover(&mut self) -> Result<()> {
        let (Some(wal), Some(db_file)) = (self.wal.as_mut(), self.file.as_deref()) else {
            return Err(SqliteError::new(ErrorCode::Error, ErrorCode::Error.as_str()));
        };
        wal.snapshot_recover(db_file)
    }

    /// `sqlite3PagerSnapshotCheck` (`pager.c:7935-7943`).
    #[cfg(feature = "snapshot-code")]
    pub fn snapshot_check(&mut self, snapshot: &WalSnapshot) -> Result<()> {
        let (Some(wal), Some(db_file)) = (self.wal.as_mut(), self.file.as_deref()) else {
            return Err(SqliteError::new(ErrorCode::Error, ErrorCode::Error.as_str()));
        };
        wal.snapshot_check(db_file, snapshot)
    }

    /// `sqlite3PagerSnapshotUnlock` (`pager.c:7949-7952`).
    #[cfg(feature = "snapshot-code")]
    pub fn snapshot_unlock(&mut self) {
        if let Some(ref mut wal) = self.wal {
            wal.snapshot_unlock();
        }
    }

    /// Attaches a leaf [`BackupTracker`] to receive dirty-page and restart notifications.
    pub fn attach_backup_tracker(&mut self, tracker: Arc<Mutex<BackupTracker>>) {
        if !self
            .backup_trackers
            .iter()
            .any(|entry| Arc::ptr_eq(&entry.tracker, &tracker))
        {
            self.backup_trackers.push(BackupAttachment { tracker });
        }
    }

    /// `sqlite3BtreeIsInBackup()`: a backup reads from this database.
    pub fn is_in_backup(&self) -> bool {
        !self.backup_trackers.is_empty()
    }

    /// Detaches a previously registered [`BackupTracker`].
    pub fn detach_backup_tracker(&mut self, tracker: &Arc<Mutex<BackupTracker>>) {
        self.backup_trackers
            .retain(|entry| !Arc::ptr_eq(&entry.tracker, tracker));
    }

    /// `sqlite3BackupUpdate(pPager->pBackup, pgno, aData)` (backup.c:722-724, `backupUpdate`
    /// 677-701): called where pager.c does after it wrote page `pgno` (pager_write_pagelist
    /// 4579, pager_playback_one_page 2504, pagerWalFrames 3303). A backup that already copied
    /// the page (`iPage<p->iNext`, backup.c:688) writes the new data to its destination at once.
    fn publish_backup_page(entries: &[BackupAttachment], pgno: Pgno, data: &[u8]) {
        for entry in entries {
            let sink = {
                let guard = entry.tracker.lock().unwrap_or_else(|e| e.into_inner());
                if !guard.fatal && pgno < guard.i_next { guard.sink.clone() } else { None }
            };
            if let Some(sink) = sink {
                sink.update(pgno, data);
            }
        }
    }

    /// `sqlite3BackupRestart(pPager->pBackup)` (backup.c:737-743): `p->iNext = 1` for every
    /// backup of this pager, at the place the pager detects the change.
    #[inline]
    fn notify_backup_restart(&mut self) {
        for entry in &self.backup_trackers {
            entry.tracker.lock().unwrap_or_else(|e| e.into_inner()).i_next = 1;
        }
    }

    /// `if( rc==SQLITE_OK && pPager->pBackup ) for(p=pList;p;p=p->pDirty) sqlite3BackupUpdate()`
    /// of `pagerWalFrames` (pager.c:3302-3306) for pages that are in the cache.
    fn publish_wal_frames_to_backups(&self, pgnos: &[Pgno]) {
        if self.backup_trackers.is_empty() {
            return;
        }
        for &pgno in pgnos {
            if let Some(data) = self.cache.get_data(pgno) {
                Self::publish_backup_page(&self.backup_trackers, pgno, data);
            }
        }
    }

    /// Returns `true` once Page 1 has been initialized or loaded from disk (`BTS_PAGESIZE_FIXED`).
    #[inline]
    pub const fn is_page_size_fixed(&self) -> bool {
        self.page_size_fixed
    }

    /// Returns the active [`AutoVacuumMode`] (`sqlite3BtreeGetAutoVacuum`, `btree.c:3258-3270`).
    #[inline]
    pub const fn auto_vacuum_mode(&self) -> AutoVacuumMode {
        self.configured_auto_vacuum
    }

    /// Updates the configured [`AutoVacuumMode`] following `sqlite3BtreeSetAutoVacuum`
    /// (`sqlite/src/btree.c:3232-3256`).
    ///
    /// Returns `false` (`SQLITE_READONLY`) without modifying the current mode if Page 1 is already
    /// fixed and `mode != AutoVacuumMode::None` differs from `current != AutoVacuumMode::None`.
    /// Toggling `Full <-> Incremental` on an existing auto-vacuum database is allowed and returns
    /// `true`.
    pub fn set_configured_auto_vacuum(&mut self, mode: AutoVacuumMode) -> bool {
        let new_av = mode != AutoVacuumMode::None;
        let cur_av = self.configured_auto_vacuum != AutoVacuumMode::None;
        if self.page_size_fixed && new_av != cur_av {
            return false;
        }
        self.configured_auto_vacuum = mode;
        if self.page_count == 0 && !self.page_size_fixed {
            self.header.largest_root_btree_page = if mode == AutoVacuumMode::None { 0 } else { 1 };
            self.header.incremental_vacuum_mode = u32::from(mode == AutoVacuumMode::Incremental);
        }
        true
    }

    /// Enables or disables `PRAGMA writable_schema` truncated-image tolerance (`btree.c:3435-3442`).
    #[inline]
    pub fn set_writable_schema(&mut self, enabled: bool) {
        self.writable_schema = enabled;
    }

    /// Returns `true` when `PRAGMA writable_schema` is enabled on this pager.
    #[inline]
    pub const fn writable_schema(&self) -> bool {
        self.writable_schema
    }

    /// Compatibility no-op setter retained for pointer-map unit tests; auto-vacuum writes are
    /// unconditionally enabled in Phase 1.3.
    #[inline]
    pub fn set_autovacuum_ptrmap_ready(&mut self, _ready: bool) {}

    /// Returns `true` (auto-vacuum pointer-map writes are unconditionally enabled).
    #[inline]
    pub const fn is_autovacuum_ptrmap_ready(&self) -> bool {
        true
    }

    /// Replaces this pager's backing storage with an isolated in-memory database image initialized
    /// from `data` (`sqlite3_deserialize`, `sqlite/src/memdb.c`).
    ///
    /// Requires `TransactionState::Open`. Page 1 header parsing is deferred until the next read or
    /// write transaction so `PRAGMA writable_schema = ON` can be set before reading a fuzz image.
    /// Whether the database was opened with read-only open flags (C's `db->openFlags`), as
    /// opposed to falling back to read-only because the file is not writable.
    #[must_use]
    pub const fn readonly_requested(&self) -> bool {
        self.readonly_requested
    }

    pub fn load_deserialized_image(&mut self, data: &[u8], readonly: bool) -> Result<()> {
        self.ensure_not_closed()?;
        if self.state != TransactionState::Open {
            return Err(SqliteError::new(
                ErrorCode::Locked,
                "cannot deserialize while a transaction is active",
            ));
        }

        if let Some(wal) = self.wal.take()
            && let Some(ref df) = self.file
        {
            // C closes the old b-tree the ordinary way (`attach.c` `REOPEN_AS_MEMDB` →
            // `sqlite3BtreeClose` → `sqlite3WalClose` with the pager's sync flags): the
            // close-time checkpoint syncs the log, copies the frames, syncs the database and
            // only then removes the log. Its result is not looked at there either.
            let ckpt_sync = self.ckpt_sync_flags();
            let _ = wal.close(&**df, ckpt_sync, self.persist_wal);
        }
        if let Some(mut jf) = self.journal_file.take() {
            let _ = jf.close();
        }
        if let Some(mut df) = self.file.take() {
            if !self.no_lock {
                let _ = df.unlock(LockLevel::NoLock);
            }
            let _ = df.close();
        }

        let store = MemoryVfs::for_sqlite_uri("", self.lock_geometry);
        let mem_vfs: Arc<dyn Vfs> = store.clone();
        let mem_file = mem_vfs.open(
            Some(Path::new("deserialized.db")),
            OpenFlags::READWRITE | OpenFlags::CREATE | OpenFlags::MEMORY,
        )?;
        if !data.is_empty() {
            mem_file.write_at(data, 0)?;
        }
        // sqlite3_deserialize: szMax = max(szBuf, sqlite3GlobalConfig.mxMemdbSize)
        store.set_size_limit(Path::new("deserialized.db"), (data.len() as i64).max(MEMDB_DEFAULT_MAXSIZE));
        store.set_resizeable(Path::new("deserialized.db"), !readonly);
        self.memstore_vfs = Some(store);

        self.vfs = mem_vfs;
        self.db_path = None;
        self.journal_path = None;
        self.wal_path = None;
        self.db_kind = DatabaseKind::Memory;
        self.is_memdb_backing = true;
        self.is_memstore = true;
        self.readonly = readonly;
        self.journal_mode = JournalMode::Memory;
        self.file = Some(mem_file);
        self.use_fetch = false;
        self.mapping_attempted = false;
        self.fix_mmap_limit();
        self.pcache_reset();
        self.header = DatabaseHeader::new_with_page_size(self.header.page_size);
        self.header_loaded = false;
        self.page_size_fixed = false;
        self.page_count = 0;
        // (a new b-tree: no reader of the old one is retained, and its size is read again)
        self.reader_snapshot_held = false;
        self.db_size = 0;
        self.configured_auto_vacuum = AutoVacuumMode::None;
        self.next_page_size = None;
        self.pending_byte_copy = None;
        self.staged_raw_copy = false;
        self.set_super = false;
        self.notify_backup_restart();
        // A deserialized image is a new database (C opens a new b-tree for it).
        self.pending_encoding = None;
        self.data_version = 1;
        self.dv_wal_page1_written = false;
        Ok(())
    }

    /// `SQLITE_FCNTL_SIZE_LIMIT` of a MemDB store; `None` for any other database.
    pub fn memstore_size_limit(&self, limit: i64) -> Option<i64> {
        self.memstore_vfs.as_ref()?.set_size_limit(Path::new("deserialized.db"), limit)
    }

    /// The bytes of a MemDB store (`memdbFromDbSchema` in `sqlite3_serialize`): the image a
    /// memory-backed database holds, or `None` for any other database.
    pub fn memdb_image(&self) -> Option<Vec<u8>> {
        if !self.is_memstore {
            return None;
        }
        let f = self.file.as_ref()?;
        let n = usize::try_from(f.file_size().ok()?).ok()?;
        let mut buf = vec![0u8; n];
        if n > 0 {
            f.read_at(&mut buf, 0).ok()?;
        }
        Some(buf)
    }

    /// `sqlite3PagerDataVersion` (`pager.c:1830`): the counter behind `PRAGMA data_version`.
    #[inline]
    pub const fn data_version(&self) -> u32 {
        self.data_version
    }

    /// `sqlite3_file_control(SQLITE_FCNTL_CHUNK_SIZE)` on the database file (`szChunk`: the
    /// file grows and is truncated in multiples of it; 0 turns that off). SQLITE_NOTFOUND when
    /// the file is not open or does not take it.
    pub fn set_chunk_size(&self, size: i32) -> Result<()> {
        match self.file.as_ref() {
            Some(file) => file.set_chunk_size(size.max(0) as u32),
            None => Err(SqliteError::new(ErrorCode::NotFound, ErrorCode::NotFound.as_str())),
        }
    }

    /// `pPager->iDataVersion` itself (`SQLITE_FCNTL_DATA_VERSION`): it also advances on each
    /// commit of this pager, which `PRAGMA data_version` compensates for.
    #[inline]
    pub const fn raw_data_version(&self) -> u32 {
        self.data_version.wrapping_add(self.own_commit_versions)
    }

    /// Advances the pager data version when the cache is reset or a failed
    /// phase-two commit leaves its increment uncompensated.
    #[inline]
    fn bump_data_version(&mut self) {
        self.data_version = self.data_version.wrapping_add(1);
    }

    /// Installs (or removes) the validation that [`Self::read_page`] runs on a page it has to
    /// load from disk (`PRAGMA cell_size_check`). Pages that are already cached count as
    /// validated, exactly like a `MemPage` whose `isInit` is set in C.
    pub fn set_page_load_check(&mut self, check: Option<PageLoadCheck>) {
        self.page_load_check = check;
    }

    /// Returns any deferred page size requested via [`Self::set_page_size`].
    #[inline]
    pub const fn next_page_size(&self) -> Option<u32> {
        self.next_page_size
    }

    /// Clears any deferred page size stored by [`Self::set_page_size`].
    #[inline]
    pub fn clear_next_page_size(&mut self) {
        self.next_page_size = None;
    }

    #[inline]
    pub const fn lock_geometry(&self) -> LockGeometry {
        self.lock_geometry
    }

    /// Returns the 1-based lock-byte page number (`PENDING_BYTE_PAGE`) for the active
    /// [`LockGeometry`] and current [`Self::page_size`].
    #[inline]
    pub const fn lock_byte_page(&self) -> Pgno {
        self.lock_geometry.lock_byte_page(self.header.page_size)
    }

    /// Queries diagnostic lock state (`SQLITE_FCNTL_LOCKSTATE` / `PRAGMA lock_status`):
    /// returns `Ok(None)` (`"unknown"`) for `memdb` or an unopened lazy `PrivateTemporary` file,
    /// `Ok(Some(level))` on open OS files, or `Err` if closed/faulted.
    pub fn lock_state_for_diagnostics(&self) -> Result<Option<LockLevel>> {
        self.ensure_not_closed()?;
        match self.file {
            Some(ref f) => f.lock_state_for_diagnostics(),
            None => Ok(None),
        }
    }

    #[inline]
    pub const fn synchronous(&self) -> u8 {
        self.synchronous
    }

    #[inline]
    pub const fn is_synchronous_user_set(&self) -> bool {
        self.synchronous_user_set
    }

    #[inline]
    pub fn set_synchronous(&mut self, level: u8) {
        self.synchronous = level.min(6);
        self.synchronous_user_set = true;
    }

    pub fn set_full_sync_flags(&mut self, full: bool, checkpoint: bool) {
        self.full_fsync = full;
        self.checkpoint_full_fsync = checkpoint;
    }

    #[inline]
    fn file_sync_flags(&self) -> SyncFlags {
        if self.full_fsync { SyncFlags::Full } else { SyncFlags::Normal }
    }

    #[inline]
    fn data_sync_flags(&self) -> SyncFlags {
        if self.full_fsync { SyncFlags::FullDataOnly } else { SyncFlags::DataOnly }
    }

    #[inline]
    pub const fn locking_mode(&self) -> LockingMode {
        self.locking_mode
    }

    /// Updates the pager locking mode (`sqlite3PagerLockingMode`, `pager.c:7404-7415`), returning
    /// the resulting active [`LockingMode`].
    pub fn set_locking_mode(&mut self, mode: LockingMode) -> LockingMode {
        self.locking_mode_requested = mode;
        if self.can_set_locking_mode() {
            self.locking_mode = mode;
        }
        self.locking_mode
    }

    /// The mutable-mode guard of sqlite3PagerLockingMode (pager.c:7411).
    pub fn can_set_locking_mode(&self) -> bool {
        !self.uses_temp_file_semantics() && !self.wal.as_ref().is_some_and(Wal::is_heap_memory)
    }

    fn uses_temp_file_semantics(&self) -> bool {
        self.is_memdb_backing || self.db_kind == DatabaseKind::PrivateTemporary || self.immutable
    }

    #[inline]
    pub const fn journal_mode(&self) -> JournalMode {
        match (self.pending_sql_journal_mode, self.sql_journal_mode_after_busy) {
            (Some(transition), _) => transition.target,
            (None, Some(mode)) => mode,
            (None, None) => self.journal_mode,
        }
    }

    #[inline]
    pub const fn journal_offset(&self) -> u64 {
        self.journal_off
    }

    #[inline]
    pub const fn journal_size_limit(&self) -> i64 {
        self.journal_size_limit
    }

    /// Gets/sets the size limit for persistent journals and WAL resets (`sqlite3PagerJournalSizeLimit`,
    /// `pager.c:7549`). Setting `limit >= -1` updates the limit (`-1` = unlimited); `limit < -1` is query-only.
    #[inline]
    pub fn set_journal_size_limit(&mut self, limit: i64) -> i64 {
        if limit >= -1 {
            self.journal_size_limit = limit;
            if let Some(ref mut wal) = self.wal {
                wal.set_journal_size_limit(limit);
            }
        }
        self.journal_size_limit
    }

    /// Consumes and returns the post-commit WAL frame count (`sqlite3PagerWalCallback`).
    pub fn take_wal_callback_frame_count(&mut self) -> u32 {
        self.wal.as_mut().map_or(0, Wal::take_callback_frame_count)
    }

    /// Queries `SQLITE_FCNTL_PERSIST_WAL`.
    #[inline]
    pub const fn persist_wal(&self) -> bool {
        self.persist_wal
    }

    /// Queries the native file flag when the VFS owns it.
    #[doc(hidden)]
    pub fn query_persist_wal(&self, request: i32) -> Result<bool> {
        let mut mode = request.min(-1);
        if self.db_kind == DatabaseKind::NamedDisk
            && let Some(file) = self.file.as_deref()
            && let Some(result) = file.persist_wal_mode(&mut mode)
        {
            result?;
            return Ok(mode == 1);
        }
        Ok(self.persist_wal())
    }

    /// Updates `SQLITE_FCNTL_PERSIST_WAL` (`true` keeps `-wal`/`-shm` on last-connection close).
    #[inline]
    pub fn set_persist_wal(&mut self, persist: bool) {
        self.persist_wal = persist;
        if self.db_kind == DatabaseKind::NamedDisk && let Some(file) = self.file.as_deref() {
            let mut mode = i32::from(persist);
            let _ = file.persist_wal_mode(&mut mode);
        }
    }

    // ========================================================================
    // Page cache: sizes, references, stress (pcache.c / pcache1.c / pager.c)
    // ========================================================================

    /// Returns the configured page cache size (`PRAGMA cache_size`, default `-2000` KiB).
    #[inline]
    pub fn cache_size(&self) -> i32 {
        self.cache.sz_cache()
    }

    /// `sqlite3PagerSetCachesize` (`PRAGMA cache_size = N`): pages beyond the new limit that
    /// are clean and unreferenced leave the cache at once (`pcache1EnforceMaxPage`).
    pub fn set_cache_size(&mut self, size: i32) {
        self.release_transient();
        self.pcache_sync_page_size();
        self.cache.set_cachesize(size);
    }

    /// Read-only sqlite3PcacheSetSpillsize(0), for a pragma prepared without a schema read.
    pub fn spill_size(&self) -> i32 {
        self.cache.number_of_cache_pages_for(self.header.page_size).max(self.cache.sz_spill())
    }

    /// New Btree cache defaults before TEMP exists in a read-only generator inspection.
    pub fn initial_spill_size(page_size: u32) -> i32 {
        ((-1024 * i64::from(sqliters_types::SQLITE_DEFAULT_CACHE_SIZE))
            / (i64::from(page_size) + pcache::PCACHE_SZ_EXTRA)) as i32
    }

    /// `sqlite3PagerSetSpillsize` (`PRAGMA cache_spill = N`, and the value the pragma reports):
    /// `size == 0` only queries.
    pub fn set_spill_size(&mut self, size: i32) -> i32 {
        self.pcache_sync_page_size();
        self.cache.set_spillsize(size)
    }

    /// `sqlite3PagerSetFlags(.., PAGER_CACHESPILL)`: `SPILLFLAG_OFF` of `Pager.doNotSpill`
    /// (`PRAGMA cache_spill = OFF` for every pager of the connection).
    pub fn set_cache_spill(&mut self, on: bool) {
        if on {
            self.do_not_spill &= !SPILLFLAG_OFF;
        } else {
            self.do_not_spill |= SPILLFLAG_OFF;
        }
        pcache::pctr!(
            self.cache,
            "TR|pc|flags|c={} spilloff={}",
            self.cache.tr_id,
            u8::from(!on)
        );
    }

    /// `sqlite3PagerShrink` (`PRAGMA shrink_memory`, `sqlite3_db_release_memory`): every clean
    /// unreferenced page leaves the cache.
    pub fn shrink_memory(&mut self) {
        self.release_transient();
        pcache::pctr!(self.cache, "TR|pc|shrink|c={}", self.cache.tr_id);
        self.cache.shrink();
    }

    /// `sqlite3PcacheReleaseMemory(n_req)` (`pcache1.c:1285`, `SQLITE_ENABLE_MEMORY_MANAGEMENT`).
    #[cfg(feature = "memory-management")]
    pub fn release_memory(&mut self, n_req: i32) -> i32 {
        self.release_transient();
        self.cache.release_memory(n_req)
    }

    /// `Pager.aStat[]` for `sqlite3_db_status`: `[CACHE_HIT, CACHE_MISS, CACHE_WRITE,
    /// CACHE_SPILL]`; `reset` clears the counters C clears (`sqlite3PagerCacheStat`).
    pub fn cache_stat(&mut self, which: usize, reset: bool) -> u64 {
        let v = self.a_stat[which];
        if reset {
            self.a_stat[which] = 0;
        }
        v
    }

    /// `sqlite3PagerStats` (test builds): `[ref, page, max, size, state, err, hit, miss, ovfl,
    /// read, write]`. `state` is 0 (PAGER_OPEN), 1 (PAGER_READER) or 2 (a write transaction).
    pub fn test_stats(&self) -> [i64; 11] {
        let state = match self.transaction_state() {
            TransactionState::Open => 0,
            TransactionState::Read => 1,
            TransactionState::Write => 2,
        };
        [
            self.cache.n_ref_sum,
            i64::from(self.cache.pagecount()),
            i64::from(self.cache_size()),
            if state == 0 { -1 } else { i64::from(self.page_count()) },
            state,
            0,
            (self.a_stat[PAGER_STAT_HIT] & 0x7fff_ffff) as i64,
            (self.a_stat[PAGER_STAT_MISS] & 0x7fff_ffff) as i64,
            0,
            i64::from(self.n_read as i32),
            (self.a_stat[PAGER_STAT_WRITE] & 0x7fff_ffff) as i64,
        ]
    }

    /// Sets SQLITE_DBCONFIG_LEGACY_FILE_FORMAT for databases this pager creates.
    pub fn set_legacy_file_format(&mut self, on: bool) {
        self.legacy_file_format = on;
    }

    /// SQLITE_DBCONFIG_LEGACY_FILE_FORMAT as this pager has it.
    #[must_use]
    pub const fn legacy_file_format(&self) -> bool {
        self.legacy_file_format
    }

    /// The schema format `sqlite3StartTable` records for the first table: 1 under
    /// SQLITE_DBCONFIG_LEGACY_FILE_FORMAT, otherwise SQLITE_MAX_FILE_FORMAT (4).
    #[must_use]
    pub const fn new_file_format(&self) -> u32 {
        if self.legacy_file_format { 1 } else { 4 }
    }

    /// test_vfs.c vfs_shmlock on this pager's wal-index (SQLITE_IOERR_SHMLOCK without one).
    pub fn test_shm_lock(&self, ofst: u8, n: u8, exclusive: bool, lock: bool) -> Result<()> {
        match self.wal.as_ref().and_then(|w| w.shm_handle()) {
            Some(shm) => shm.test_shm_lock(ofst, n, exclusive, lock),
            None => Err(SqliteError::with_extended(extended::SQLITE_IOERR_SHMLOCK, "disk I/O error")),
        }
    }

    /// test_superlock.c: zero the first `n_bytes` of this pager's wal-index.
    pub fn test_shm_zero_prefix(&self, n_bytes: usize) -> Result<()> {
        match self.wal.as_ref().and_then(|w| w.shm_handle()) {
            Some(shm) => shm.test_zero_prefix(n_bytes),
            None => Err(SqliteError::with_extended(extended::SQLITE_IOERR_SHMMAP, "disk I/O error")),
        }
    }

    /// test_vfs.c vfs_set_readmark on this pager's wal-index (`None`: not mapped).
    pub fn test_shm_readmark(&self, slot: i32, value: Option<u32>) -> Result<Option<u32>> {
        match self.wal.as_ref().and_then(|w| w.shm_handle()) {
            Some(shm) => shm.test_readmark(slot, value),
            None => Ok(None),
        }
    }

    /// SQLITE_FCNTL_EXTERNAL_READER: whether another process reads the wal-index.
    pub fn external_wal_reader(&self) -> Result<bool> {
        match self.wal.as_ref().and_then(|w| w.shm_handle()) {
            Some(shm) => shm.external_reader(),
            None => Ok(false),
        }
    }

    /// The open database file (`pPager->fd`), if any, for file-control requests.
    #[must_use]
    pub fn backing_file(&self) -> Option<&dyn VfsFile> {
        self.file.as_deref()
    }

    /// `sqlite3_file_control(db, zDb, SQLITE_FCNTL_FILE_POINTER, &pFd)` followed by
    /// `pFd->pMethods = &wrapper_methods` (`recoverInstallWrapper`): the database file handle
    /// is replaced by the one `wrap` builds around it. `false` when the pager has no file.
    pub fn wrap_db_file(&mut self, wrap: impl FnOnce(Box<dyn VfsFile>) -> Box<dyn VfsFile>) -> bool {
        match self.file.take() {
            Some(file) => {
                self.file = Some(wrap(file));
                true
            }
            None => false,
        }
    }

    /// `recoverUninstallWrapper`: puts back the file the wrapper of [`Self::wrap_db_file`]
    /// wraps. `false` when the file is not a wrapper.
    pub fn unwrap_db_file(&mut self) -> bool {
        if let Some(inner) = self.file.as_mut().and_then(|f| f.take_wrapped()) {
            self.file = Some(inner);
            true
        } else {
            false
        }
    }

    /// `sqlite3PagerClearCache`: `if( pPager->tempFile==0 ) pager_reset(pPager)`. Page 1
    /// is also read again with the next transaction (the header is no longer loaded), as lockBtree
    /// reads it after the cache was cleared.
    pub fn clear_cache(&mut self) {
        // (a deserialized MemDB store has a file name, so `tempFile` is 0 for it too)
        if (self.db_kind == DatabaseKind::NamedDisk && !self.is_memdb_backing) || self.is_memstore {
            self.pcache_reset();
            self.header_loaded = false;
            self.invalidate_mapping();
        }
    }

    /// Number of pages in the cache (`sqlite3PcachePagecount`).
    #[inline]
    pub fn cache_page_count(&self) -> u32 {
        self.cache.pagecount()
    }

    /// Approximate pager and page-cache usage, as in `sqlite3PagerMemUsed`.
    pub fn cache_memory_used(&self) -> u64 {
        let page_size = u64::from(self.page_size());
        // `sqlite3MallocSize(pPager)` (pager.c:4953-4966) is the one allocation that holds the
        // Pager, the PCache object, the main-file and two journal-file objects and the
        // database, journal and WAL names. The port's counterparts are the `Pager` value
        // itself (which has the cache object inline), the boxed file objects it owns right now
        // and the capacity of the names it keeps. Nothing is counted for an object the pager
        // does not hold (a closed journal, a temp database's names).
        let file_bytes = [&self.file, &self.journal_file]
            .into_iter()
            .flatten()
            .map(|f| std::mem::size_of_val::<dyn VfsFile>(&**f) as u64)
            .sum::<u64>();
        let name_bytes = [&self.db_path, &self.journal_path, &self.wal_path]
            .into_iter()
            .flatten()
            .map(|p| p.capacity() as u64)
            .sum::<u64>();
        std::mem::size_of::<Self>() as u64 + file_bytes + name_bytes + page_size + self.cache.memory_used()
    }

    /// The cache serves the page size of the header (`sqlite3PagerSetPagesize` →
    /// `sqlite3PcacheSetPageSize`: a new, empty cache with the same `szCache` / `szSpill`).
    #[inline]
    /// `Pager.pTmpSpace` on the budget (`sqlite3PageMalloc(pageSize+8)`, `pager.c:3872`).
    fn charge_pager_tmp(page_size: u32) -> Result<sqliters_types::membudget::MemGuard> {
        use sqliters_types::membudget as mb;
        mb::charge(page_size as usize + 8, mb::Kind::Page)
            .map_err(|_| SqliteError::new(ErrorCode::NoMem, "out of memory"))
    }

    fn pcache_sync_page_size(&mut self) {
        self.pcache_sync_page_size_with(None);
    }

    /// `pcache_sync_page_size`; `charged` is the buffer `set_page_size` has taken already.
    fn pcache_sync_page_size_with(&mut self, charged: Option<sqliters_types::membudget::MemGuard>) {
        if self.cache.page_size() != self.header.page_size {
            // `sqlite3PagerSetPagesize()`: the new buffer is allocated before the old one is
            // freed; a failure keeps the old buffer (the pager reports NOMEM there).
            if let Some(g) = charged.map(Ok).unwrap_or_else(|| Self::charge_pager_tmp(self.header.page_size)).ok() {
                self.tmp_space = vec![0u8; self.header.page_size as usize + 8];
                self.tmp_guard = g;
            }
            self.release_mapped_pages();
            self.cache.set_page_size(self.header.page_size);
            self.transient_pin = 0;
            self.page1_ref = false;
            self.pcache_epoch = self.pcache_epoch.wrapping_add(1);
        }
    }

    /// `pager_reset`: every page leaves the cache.
    fn pcache_reset(&mut self) {
        self.release_mapped_pages();
        self.cache.clear();
        self.transient_pin = 0;
        self.page1_ref = false;
        self.pcache_epoch = self.pcache_epoch.wrapping_add(1);
    }

    /// Changes whenever the cache was emptied as a whole: page references taken before are
    /// gone (the b-tree layer compares it before giving a reference back).
    #[inline]
    pub const fn pcache_epoch(&self) -> u32 {
        self.pcache_epoch
    }

    /// Returns the cached `MemPage.nFree` of `pgno` if the page is in cache and `nFree >= 0`
    /// (`btree.c:2135, 2299`).
    #[inline]
    pub fn page_n_free(&self, pgno: Pgno) -> Option<i32> {
        let slot = self.cache.slot_of(pgno)?;
        let nf = self.cache.entries[slot as usize].mem_n_free;
        (nf >= 0).then_some(nf)
    }

    /// Updates the cached `MemPage.nFree` of `pgno` when it is in cache (pass `-1` to mark
    /// uncomputed, matching `pPage->nFree = -1`).
    #[inline]
    pub fn set_page_n_free(&mut self, pgno: Pgno, n_free: i32) {
        if let Some(slot) = self.cache.slot_of(pgno) {
            self.cache.entries[slot as usize].mem_n_free = n_free;
        }
    }

    /// Invalidates cached `MemPage.nFree` on all cached pages (`pageReinit` on rollback /
    /// savepoint rollback).
    #[inline]
    pub fn reset_all_page_n_free(&mut self) {
        self.cache.clear_all_mem_n_free();
    }

    fn release_mapped_pages(&mut self) {
        if !self.mapped_pages.is_empty() {
            self.mapped_pages.clear();
            self.pcache_epoch = self.pcache_epoch.wrapping_add(1);
        }
    }

    fn invalidate_mapping(&mut self) {
        if (std::mem::take(&mut self.mapping_attempted) || self.use_fetch)
            && let Some(file) = &self.file
        {
            let _ = file.unfetch_all();
        }
    }

    /// Gives back the reference a page access took on behalf of a caller without one.
    #[inline(always)]
    fn release_transient(&mut self) {
        if self.transient_pin != 0 {
            self.release_transient_slow();
        }
    }

    #[cold]
    fn release_transient_slow(&mut self) {
        let pgno = std::mem::take(&mut self.transient_pin);
        if let Some(slot) = self.cache.slot_of(pgno) {
            self.cache.release(slot);
        }
    }

    fn release_page1(&mut self) {
        if std::mem::take(&mut self.page1_ref)
            && let Some(slot) = self.cache.slot_of(1)
        {
            self.cache.release(slot);
        }
    }

    /// The transaction state changes. `lockBtree` takes the b-tree layer's reference on page 1
    /// when a transaction starts and `unlockBtreeIfUnused` gives it back when the last one
    /// ends (`sqlite3PagerUnrefPageOne`).
    fn set_state(&mut self, st: TransactionState) {
        self.set_state_page1(st, true);
    }

    /// `set_state`; `take_page1` false leaves the page-1 reference to the caller, which
    /// propagates a failed acquisition like `lockBtree` does (btree.c:3322).
    fn set_state_page1(&mut self, st: TransactionState, take_page1: bool) {
        let was_open = self.state == TransactionState::Open;
        self.state = st;
        if st != TransactionState::Open {
            self.reader_snapshot_held = true;
        } else if self.locking_mode == LockingMode::Normal || self.wal.is_some() {
            // pager_unlock (pager.c:1926-1927): WAL mode always returns to PAGER_OPEN even under
            // locking_mode=EXCLUSIVE.
            self.reader_snapshot_held = false;
        }
        if st == TransactionState::Open {
            self.release_mapped_pages();
            self.release_transient();
            self.release_page1();
            if self.cache.n_ref_sum != 0 {
                // (references a failed operation did not give back; holders that still
                // remember them see the new epoch and forget them)
                let _n = self.cache.release_all_refs(false);
                self.cache.n_ref_sum = 0;
                self.pcache_epoch = self.pcache_epoch.wrapping_add(1);
                pcache::pctr!(
                    self.cache,
                    "TR|pcx|leak|c={} pages={}",
                    self.cache.tr_id,
                    _n
                );
            }
        } else if take_page1 && was_open && !self.page1_ref && !self.closed && !self.header_probe {
            self.page1_ref = self.pager_get(1, false).is_ok();
        }
    }

    /// `sqlite3PagerGet(pPager, pgno, &pPg, 0)`: one more reference on page `pgno`, which is
    /// read into the cache if it is not there (and that may make the cache write a dirty page
    /// out or recycle a clean one). Give it back with [`Self::page_unref`].
    #[inline]
    pub fn page_ref(&mut self, pgno: Pgno) -> Result<()> {
        if pgno == 0 {
            return Err(SqliteError::corrupt_bkpt("database disk image is malformed"));
        }
        self.pager_get(pgno, false).map(|_| ())
    }

    /// `sqlite3PagerDirectReadOk` (SQLITE_DIRECT_OVERFLOW_READ): an overflow page can be read
    /// straight from the database file, past the page cache, when the database is
    /// file-backed, the cache holds no dirty page and the WAL has no frame of the page.
    pub fn direct_overflow_read_ok(&self, pgno: Pgno) -> bool {
        if self.pager_error.is_some() || self.is_memdb_backing || self.file.is_none() {
            return false;
        }
        if self.cache.has_dirty() {
            return false;
        }
        if let Some(wal) = self.wal.as_ref()
            && !matches!(wal.find_frame(pgno), Ok(None))
        {
            return false;
        }
        // pager.c:819-823 (case 2): a file that does not take sub-page reads has its overflow
        // pages read through the page cache
        self.file
            .as_ref()
            .is_some_and(|f| f.device_characteristics() & sqliters_vfs::IOCAP_SUBPAGE_READ != 0)
    }

    /// Read an overflow page prefix when direct_overflow_read_ok permits it.
    #[doc(hidden)]
    pub fn read_direct_overflow_prefix(&self, pgno: Pgno, buf: &mut [u8]) -> Result<()> {
        self.ensure_not_closed()?;
        if pgno == 0 || pgno > self.page_count || pgno == self.lock_byte_page() {
            return Err(SqliteError::corrupt_bkpt(format!("invalid overflow page {pgno}")));
        }
        let offset = u64::from(pgno - 1) * u64::from(self.page_size());
        let read = self.db_file()?.read_at(buf, offset)?;
        if read != buf.len() {
            return Err(SqliteError::with_extended(
                extended::SQLITE_IOERR_SHORT_READ, ErrorCode::IoErr.as_str(),
            ));
        }
        Ok(())
    }

    /// [`Self::page_ref`] for a page that is used as a b-tree page (`getAndInitPage` →
    /// `btreeInitPage`): with `PRAGMA cell_size_check` on, a page that has to be loaded is
    /// validated; a page that fails is not kept and the call fails with `SQLITE_CORRUPT`.
    #[inline]
    pub fn page_ref_btree(&mut self, pgno: Pgno) -> Result<()> {
        if pgno == 0 || pgno > self.page_count.max(self.db_size) {
            return Err(SqliteError::corrupt_bkpt("database disk image is malformed"));
        }
        if self.page_load_check.is_none() || self.cache.slot_of(pgno).is_some() {
            return self.pager_get(pgno, false).map(|_| ());
        }
        let slot = self.pager_get(pgno, false)?;
        if let Some(check) = self.page_load_check
            && !check(pgno, self.header.usable_size(), self.cache.entry_data(slot))
        {
            self.cache.release(slot);
            self.cache_drop(pgno);
            // `SQLITE_CORRUPT_PAGE()` out of `btreeCellSizeCheck`.
            return Err(SqliteError::corrupt_bkpt("database disk image is malformed"));
        }
        Ok(())
    }

    /// getAndInitPage: acquire a b-tree cursor page with the cursor's PAGER_GET_READONLY flag.
    /// pager.c:5789 (trunk 92981fe): never mmap the last page (`pgno < dbSize`).
    #[inline]
    pub fn pin_btree_page(&mut self, pgno: Pgno, readonly: bool) -> Result<PageSource> {
        if self.use_fetch && pgno > 1 && pgno < self.page_count.max(self.db_size) {
            if let Some(source) = self.pin_mapped_page(pgno, readonly, true)? {
                return Ok(source);
            }
        }
        self.page_ref_btree(pgno)?;
        Ok(PageSource::CACHE)
    }

    /// Combines [`Self::pin_btree_page`] and [`Self::pinned_page`] into a single `slot_of`
    /// cache lookup on the common cached-page hit path.
    #[inline]
    pub fn pin_btree_page_data(&mut self, pgno: Pgno, readonly: bool) -> Result<(PageSource, &[u8])> {
        if !self.use_fetch
            && !self.closed
            && self.pager_error.is_none()
            && self.transient_pin == 0
            && pgno > 0
            && pgno <= self.page_count
            && let Some(slot) = self.cache.slot_of(pgno)
        {
            self.cache.pcache1_fetch_hit(slot);
            self.cache.fetch_finish(slot);
            self.a_stat[PAGER_STAT_HIT] += 1;
            return Ok((PageSource::CACHE, self.cache.entry_data(slot)));
        }
        let source = self.pin_btree_page(pgno, readonly)?;
        match self.pinned_page(pgno, source) {
            Ok(_) => {
                // Re-borrow from `self` to satisfy the borrow checker after the cold path.
                let data = self.pinned_page(pgno, source)?;
                Ok((source, data))
            }
            Err(e) => {
                self.unpin_page(pgno, source);
                Err(e)
            }
        }
    }

    /// sqlite3PagerGet with PAGER_GET_READONLY for raw pages such as overflow pages.
    /// pager.c:5789 (trunk 92981fe): never mmap the last page (`pgno < dbSize`).
    #[inline]
    pub fn pin_readonly_page(&mut self, pgno: Pgno) -> Result<PageSource> {
        if self.use_fetch && pgno > 1 && pgno < self.page_count.max(self.db_size)
            && let Some(source) = self.pin_mapped_page(pgno, true, false)?
        {
            return Ok(source);
        }
        self.page_ref(pgno)?;
        Ok(PageSource::CACHE)
    }

    /// getPageMMap: a WAL frame shadows the database file. In a write transaction or TEMP,
    /// a normal cached copy wins, but only after attempting xFetch.
    #[cold]
    fn pin_mapped_page(&mut self, pgno: Pgno, readonly: bool, btree: bool) -> Result<Option<PageSource>> {
        self.check_pager_error()?;
        if self.state != TransactionState::Read
            && !(self.state == TransactionState::Write && readonly)
        {
            return Ok(None);
        }
        self.release_transient();
        if let Some(wal) = &self.wal
            && wal.find_frame(pgno)?.is_some()
        {
            return Ok(None);
        }
        let Some(file) = &self.file else {
            return Ok(None);
        };
        self.mapping_attempted = true;
        let page_size = self.header.page_size;
        let Some(page) = file.fetch(u64::from(pgno - 1) * u64::from(page_size), page_size as usize)? else {
            return Ok(None);
        };
        if (self.state == TransactionState::Write || self.uses_temp_file_semantics())
            && self.page_lookup(pgno)
        {
            return Ok(Some(PageSource::CACHE));
        }
        if page.data().len() != page_size as usize
            || (btree && self.page_load_check.is_some_and(|check| {
                !check(pgno, self.header.usable_size(), page.data())
            }))
        {
            return Err(SqliteError::corrupt_bkpt("database disk image is malformed"));
        }

        self.mapped_pages.try_reserve(1)
            .map_err(|_| SqliteError::new(ErrorCode::NoMem, "out of memory"))?;
        self.next_mapped_id += 1;
        let source = PageSource(self.next_mapped_id);
        self.mapped_pages.insert(source, page);
        Ok(Some(source))
    }

    /// Read exactly the image selected by a live cursor reference.
    #[inline(always)]
    pub fn pinned_page(&mut self, pgno: Pgno, source: PageSource) -> Result<&[u8]> {
        if source == PageSource::CACHE {
            if !self.closed
                && self.pager_error.is_none()
                && self.check_vacuum_lock().is_ok()
                && pgno > 0
                && pgno <= self.page_count
                && let Some(slot) = self.cache.slot_of(pgno)
            {
                return Ok(self.cache.entry_data(slot));
            }
            return self.read_page_unchecked(pgno);
        }
        self.check_pager_error()?;
        self.mapped_pages.get(&source)
            .map(FetchPage::data)
            .ok_or_else(|| SqliteError::misuse("stale mapped page reference"))
    }

    /// sqlite3PagerUnrefNotNull on the cursor's original page source.
    #[inline]
    pub fn unpin_page(&mut self, pgno: Pgno, source: PageSource) {
        if source == PageSource::CACHE {
            self.page_unref(pgno);
        } else {
            self.mapped_pages.remove(&source);
            if self.error_unlock_pending {
                self.unlock_error_if_unused();
            }
        }
    }

    /// `sqlite3PagerGet(.., PAGER_GET_NOCONTENT)`: the caller does not care what the page
    /// holds (the b-tree layer takes it off the free list). The page is handed out zeroed,
    /// counts as journalled when it lies inside the original database image, and is entered
    /// in the page set of every open savepoint (`addToSavepointBitvecs`).
    pub fn page_ref_nocontent(&mut self, pgno: Pgno) -> Result<()> {
        if pgno == 0 {
            return Err(SqliteError::corrupt_bkpt("database disk image is malformed"));
        }
        self.pager_get(pgno, true).map(|_| ())
    }

    /// `sqlite3PagerLookup`: a reference on page `pgno` if — and only if — it is in the
    /// cache. Returns whether a reference was taken.
    #[inline]
    pub fn page_lookup(&mut self, pgno: Pgno) -> bool {
        self.release_transient();
        match self.cache.slot_of(pgno) {
            Some(slot) => {
                self.cache.pcache1_fetch_hit(slot);
                self.cache.fetch_finish(slot);
                true
            }
            None => false,
        }
    }

    /// `sqlite3PagerPageRefcount`: number of references on page `pgno` (0 when not cached).
    #[inline]
    pub fn page_refcount(&self, pgno: Pgno) -> i32 {
        self.cache.slot_of(pgno).map_or(0, |s| self.cache.n_ref(s))
    }

    /// `sqlite3PagerUnref`: gives a reference back. At the last one a clean page becomes
    /// recyclable (or is freed when the cache is over its limit) and a dirty page moves to the
    /// front of the dirty list.
    #[inline]
    pub fn page_unref(&mut self, pgno: Pgno) {
        self.release_transient();
        if let Some(slot) = self.cache.slot_of(pgno) {
            self.cache.release(slot);
        }
        if self.error_unlock_pending {
            self.unlock_error_if_unused();
        }
    }

    /// The page renumbering of `balance_nonroot` ("Reassign page numbers so that the new
    /// pages are in ascending order"): `a_pgno[i]` is the number of new page `i`. See
    /// `PageCache::rekey_balance`.
    pub fn pages_rekey_balance(&mut self, a_pgno: &[Pgno]) -> ([(Pgno, Pgno); 8], usize) {
        let pgno_temp = self.lock_byte_page();
        self.cache.rekey_balance(a_pgno, pgno_temp)
    }

    /// `getPageNormal`.
    #[inline]
    fn pager_get(&mut self, pgno: Pgno, no_content: bool) -> Result<u32> {
        self.check_pager_error()?;
        self.release_transient();
        if let Some(slot) = self.cache.slot_of(pgno) {
            self.cache.pcache1_fetch_hit(slot);
            self.cache.fetch_finish(slot);
            if !no_content {
                self.a_stat[PAGER_STAT_HIT] += 1;
                return Ok(slot);
            }
            self.pager_get_no_content(pgno);
            self.cache.entries[slot as usize].mem_n_free = -1;
            self.cache.entry_data_mut(slot).fill(0);
            return Ok(slot);
        }
        self.pager_get_miss(pgno, no_content)
    }

    /// `getPageNormal` when `PAGER_GET_NOCONTENT` is set: "if( pgno<=pPager->dbOrigSize )
    /// sqlite3BitvecSet(pPager->pInJournal, pgno); addToSavepointBitvecs(pPager, pgno);".
    fn pager_get_no_content(&mut self, pgno: Pgno) {
        if self.state != TransactionState::Write {
            return;
        }
        if self.journal_started_in_tx
            && !self.use_wal()
            && self.journal_mode != JournalMode::Off
            && pgno <= self.tx_orig_page_count
        {
            self.tx_journaled.grow_to(self.tx_orig_page_count.max(pgno));
            let _ = self.tx_journaled.set(pgno);
        }
        for sp in &mut self.subsavepoints {
            if pgno <= sp.orig_page_count && !sp.saved_pages.contains_key(&pgno) {
                sp.saved_pages.insert(pgno, ());
            }
        }
    }

    /// `getPageNormal` for a page that is not in the cache: `sqlite3PcacheFetch(.., 3)`, then
    /// `sqlite3PcacheFetchStress` if the cache refused, then the content.
    #[cold]
    fn pager_get_miss(&mut self, pgno: Pgno, no_content: bool) -> Result<u32> {
        self.pcache_sync_page_size();
        let slot = match self.cache.pcache1_fetch_stage2(pgno, self.cache.e_create()) {
            Stage2::Slot(s) => s,
            Stage2::Refused => self.pcache_fetch_stress(pgno)?,
        };
        self.cache.fetch_finish(slot);
        let ps = self.header.page_size as usize;
        {
            let d = &mut self.cache.entries[slot as usize].data;
            if d.len() != ps {
                d.clear();
                d.resize(ps, 0);
            }
        }
        if self.file.is_none() || self.page_count.max(self.db_size) < pgno || no_content {
            if no_content {
                self.pager_get_no_content(pgno);
            }
            self.cache.shadow.forget(pgno);
            self.cache.entry_data_mut(slot).fill(0);
        } else if !self.cache.shadow.is_empty() && pgno != 1 && {
            // (the core looked at the page before C's cursor got there: the image it read
            // from the file is the one `readDbPage` would read now)
            let pcache::PageCache { entries, shadow, .. } = &mut self.cache;
            shadow.take_into(pgno, entries[slot as usize].data.as_mut_slice())
        } {
            self.a_stat[PAGER_STAT_MISS] += 1;
            self.n_read = self.n_read.wrapping_add(1);
        } else {
            self.a_stat[PAGER_STAT_MISS] += 1;
            if let Err(e) = self.read_db_page(slot, pgno) {
                // pager_acquire_err: sqlite3PcacheDrop(pPg)
                self.cache.drop_page(slot);
                return Err(e);
            }
            self.n_read = self.n_read.wrapping_add(1);
            if pgno == 1 {
                // `readDbPage`: "if( pgno==1 ) memcpy(&pPager->dbFileVers, &pData[24], ..)" —
                // a page 1 that had left the cache (cache limit 0, `pcache1EnforceMaxPage`)
                // brings the change counter of the file / WAL snapshot back with it.
                let d = self.cache.entry_data(slot);
                self.db_file_vers_cc = u32::from_be_bytes([d[24], d[25], d[26], d[27]]);
                self.db_file_vers.copy_from_slice(&d[24..40]);
            }
        }
        Ok(slot)
    }

    /// `readDbPage`: the content of `pgno` from the WAL (if it holds a frame of the page for
    /// this snapshot) or from the database file; a short read leaves the rest zero.
    fn read_db_page(&mut self, slot: u32, pgno: Pgno) -> Result<()> {
        let ps = self.header.page_size as usize;
        let wal_frame = match self.wal.as_ref() {
            Some(wal) => wal.find_frame(pgno)?,
            None => None,
        };
        let buf = self.cache.entries[slot as usize].data.as_mut_slice();
        #[cfg(feature = "iotrace")]
        sqliters_types::iotrace::log(format_args!(
            "PGIN {} {pgno}\n",
            self.db_path
                .as_deref()
                .map_or(":memory:", |p| p.to_str().unwrap_or("?"))
        ));
        let result = if let Some(fno) = wal_frame {
            self.wal.as_ref().unwrap().read_frame(fno, buf)
        } else {
            let offset = u64::from(pgno - 1) * (ps as u64);
            let file = self
                .file
                .as_deref()
                .ok_or_else(|| SqliteError::misuse("database file is not open"))?;
            Self::read_database_bytes(file, buf, offset)
        };
        if pgno == 1 {
            if result.is_ok() {
                self.db_file_vers.copy_from_slice(&buf[24..40]);
            } else {
                // readDbPage, pager.c:3102–3118: a failed page 1 read must
                // never look like the file version of a valid cached page.
                self.db_file_vers.fill(0xff);
            }
            self.db_file_vers_cc = u32::from_be_bytes(self.db_file_vers[..4].try_into().unwrap());
        }
        result
    }

    /// lockBtree fetches page 1 through the pager before validating its header.
    /// Keep that reference on success; an invalid header still leaves its image
    /// in pcache after the caller releases the reference (notably in EXCLUSIVE).
    fn read_cached_page1_header(&mut self) -> Result<[u8; DB_HEADER_SIZE]> {
        // SharedLock has established Pager.dbSize independently of the
        // logical count that lockBtree is about to validate.
        let slot = self.pager_get(1, false)?;
        self.page1_ref = true;
        let mut bytes = [0u8; DB_HEADER_SIZE];
        bytes.copy_from_slice(&self.cache.entry_data(slot)[..DB_HEADER_SIZE]);
        Ok(bytes)
    }

    /// readDbPage / sqlite3PagerReadFileheader accept a database short read:
    /// the VFS has already zeroed the unread tail. WAL frame reads keep the error.
    fn read_database_bytes(file: &dyn VfsFile, buf: &mut [u8], offset: u64) -> Result<()> {
        match file.read_at(buf, offset) {
            Ok(n) => {
                if n < buf.len() { buf[n..].fill(0); }
                Ok(())
            }
            Err(e) if e.extended_code == extended::SQLITE_IOERR_SHORT_READ => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// `sqlite3PcacheFetchStress`: the cache is nearly full of pages it cannot recycle. "Find
    /// a dirty page to write-out and recycle" — the stress callback `pagerStress` writes it —
    /// then fetch with `createFlag = 2`. `SQLITE_BUSY` from the callback is ignored (the cache
    /// grows instead).
    #[cold]
    #[allow(unexpected_cfgs)]
    fn pcache_fetch_stress(&mut self, pgno: Pgno) -> Result<u32> {
        // "if( pCache->eCreate==2 ) return 0;" (pcache.c:451): pager.c:5646-5650 makes it SQLITE_NOMEM
        if self.cache.e_create() == 2 {
            return Err(SqliteError::new(ErrorCode::NoMem, "out of memory"));
        }
        if i64::from(self.cache.pagecount()) > i64::from(self.cache.sz_spill()) {
            let victim = self.cache.stress_victim();
            #[cfg(sqliters_dtrace)]
            {
                let (synced, h, n) = self.cache.dirty_list_hash();
                pcache::pctr!(
                    self.cache,
                    "TR|pc|stress|c={} want={} npage={} szspill={} synced={} victim={} vfl={:x} dl={:08x}/{}",
                    self.cache.tr_id,
                    pgno,
                    self.cache.pagecount(),
                    self.cache.sz_spill(),
                    synced,
                    victim.map_or(0, |s| self.cache.pgno_of(s)),
                    victim.map_or(0, |s| self.cache.flags(s)),
                    h,
                    n
                );
            }
            if let Some(v) = victim {
                let rc = self.pager_stress(v);
                pcache::pctr!(
                    self.cache,
                    "TR|pc|stressed|c={} rc={}",
                    self.cache.tr_id,
                    rc.as_ref().err().map_or(0, |e| e.code as i32)
                );
                match rc {
                    Ok(()) => {}
                    Err(e) if e.code == ErrorCode::Busy => {}
                    Err(e) => return Err(e),
                }
            }
        } else {
            pcache::pctr!(
                self.cache,
                "TR|pc|stress|c={} want={} npage={} szspill={} o=below-spill",
                self.cache.tr_id,
                pgno,
                self.cache.pagecount(),
                self.cache.sz_spill()
            );
        }
        match self.cache.pcache1_fetch_stage2(pgno, 2) {
            Stage2::Slot(s) => Ok(s),
            Stage2::Refused => Err(SqliteError::new(ErrorCode::NoMem, "out of memory")),
        }
    }

    /// `pagerStress`: the page cache asks for the dirty page in `slot` to be made clean. In
    /// WAL mode the page becomes a frame of the log; otherwise the journal is synced if the
    /// page needs it (which takes the EXCLUSIVE lock) and the page is written into the
    /// database file.
    fn pager_stress(&mut self, slot: u32) -> Result<()> {
        let pgno = self.cache.pgno_of(slot);
        let fl = self.cache.flags(slot);
        if self.pending_byte_copy.is_some()
            || self.staged_raw_copy
            || (self.state != TransactionState::Write && self.db_kind != DatabaseKind::PrivateTemporary)
        {
            // (an image staged in another page geometry is written as a whole at commit)
            return Ok(());
        }
        if self.do_not_spill != 0
            && ((self.do_not_spill & (SPILLFLAG_ROLLBACK | SPILLFLAG_OFF)) != 0
                || fl & PGHDR_NEED_SYNC != 0)
        {
            pcache::pctr!(
                self.cache,
                "TR|pc|pstress|c={} pg={} fl={:x} o=nospill dns={:x}",
                self.cache.tr_id,
                pgno,
                fl,
                self.do_not_spill
            );
            return Ok(());
        }
        self.a_stat[PAGER_STAT_SPILL] += 1;
        let wal_mode = self.use_wal();
        pcache::pctr!(
            self.cache,
            "TR|pc|pstress|c={} pg={} fl={:x} o={} h={:08x}",
            self.cache.tr_id,
            pgno,
            fl,
            if wal_mode {
                "wal"
            } else if fl & PGHDR_NEED_SYNC != 0 || !self.db_file_modified {
                "sync+write"
            } else {
                "write"
            },
            pcache::page_hash(self.cache.entry_data(slot))
        );
        let result = if wal_mode {
            // subjournalPageIfRequired(pPg); pagerWalFrames(pPager, pPg, 0, 0)
            self.subjournal_page_if_required(pgno).and_then(|()| self.pager_wal_frames_one(pgno))
        } else {
            #[cfg(feature = "batch-atomic-write")]
            if self.db_kind == DatabaseKind::NamedDisk && !self.uses_temp_file_semantics() {
                if let Some(jfd) = &self.journal_file {
                    jfd.journal_create()?;
                }
            }
            if fl & PGHDR_NEED_SYNC != 0 || !self.db_file_modified {
                self.sync_journal(true).and_then(|()| self.pager_write_pagelist(&[pgno]))
            } else {
                self.pager_write_pagelist(&[pgno])
            }
        };
        match result {
            Ok(()) => {
                self.cache.make_clean(slot);
            }
            Err(ref error) => self.latch_pager_error(error),
        }
        result
    }

    /// `sqlite3PagerFlush` (`sqlite3_db_cacheflush`): "flush all unreferenced dirty pages to
    /// disk", in page-number order. Returns how many pages were written.
    pub fn flush_unreferenced_dirty(&mut self) -> Result<usize> {
        self.ensure_not_closed()?;
        self.release_transient();
        if self.is_memdb_backing || self.state != TransactionState::Write {
            return Ok(0);
        }
        let mut n = 0usize;
        for pgno in self.cache.dirty_pgnos_sorted() {
            let Some(slot) = self.cache.slot_of(pgno) else {
                continue;
            };
            if self.cache.n_ref(slot) == 0 && self.cache.flags(slot) & PGHDR_DIRTY != 0 {
                let before = self.a_stat[PAGER_STAT_SPILL];
                self.pager_stress(slot)?;
                if self.a_stat[PAGER_STAT_SPILL] != before {
                    n += 1;
                }
            }
        }
        Ok(n)
    }

    /// `subjournalPageIfRequired` at the time a page is written out in WAL mode: every open
    /// savepoint that has no image of the page yet gets its current content.
    fn subjournal_page_if_required(&mut self, pgno: Pgno) -> Result<()> {
        if self.subsavepoints.is_empty() {
            return Ok(());
        }
        if !self
            .subsavepoints
            .iter()
            .any(|sp| pgno <= sp.orig_page_count && !sp.saved_pages.contains_key(&pgno))
        {
            return Ok(());
        }
        let Some(slot) = self.cache.slot_of(pgno) else {
            return Ok(());
        };
        let seq = self.subjournal_note(pgno, slot);
        if seq != u32::MAX {
            pcache::pctr!(
                self.cache,
                "TR|pc|subj|c={} pg={} nsub={} h={:08x}",
                self.cache.tr_id,
                pgno,
                seq,
                pcache::page_hash(self.cache.entry_data(slot))
            );
            self.subjournal_write(pgno, slot, seq)?;
        }
        for sp in &mut self.subsavepoints {
            if pgno <= sp.orig_page_count && !sp.saved_pages.contains_key(&pgno) {
                sp.saved_pages.insert(pgno, ());
            }
        }
        Ok(())
    }

    /// `pagerWalFrames(pPager, pPg, 0, 0)`: one uncommitted frame for a page the cache writes
    /// out in the middle of a transaction.
    fn pager_wal_frames_one(&mut self, pgno: Pgno) -> Result<()> {
        let ps = self.header.page_size;
        let w_sync = self.wal_sync_flags();
        let c_sync = self.ckpt_sync_flags();
        pcache::pctr!(
            self.cache,
            "TR|pc|walfr|c={} n=1 first={} commit=0 trunc=0",
            self.cache.tr_id,
            pgno
        );
        let db_f = self
            .file
            .as_deref()
            .ok_or_else(|| SqliteError::misuse("missing db file during WAL spill"))?;
        let data = self
            .cache
            .get_data(pgno)
            .ok_or_else(|| SqliteError::misuse("spilled page is not cached"))?;
        self.wal.as_mut().expect("use_wal checked").write_frames(
            db_f,
            ps,
            &[WalFrameInput { pgno, data }],
            0,
            false,
            w_sync,
            c_sync,
        )?;
        self.a_stat[PAGER_STAT_WRITE] += 1;
        // pager.c:3302-3306
        self.publish_wal_frames_to_backups(&[pgno]);
        Ok(())
    }

    /// `Pager.noSync`: a temporary file, or `PRAGMA synchronous = OFF`.
    #[inline]
    fn pager_no_sync(&self) -> bool {
        self.synchronous == 0 || self.db_kind != DatabaseKind::NamedDisk
    }

    /// sqlite3PagerSync after rollback playback, with a NULL super-journal argument.
    fn sync_db_after_playback(&self, failed_restore_io: Option<&mut bool>) -> Result<()> {
        let db = self.db_file()?;
        // A failed VFS sync notification skips the separate physical xSync.
        let result = match db.notify_sync(None) {
            Err(error) if error.extended_code != ErrorCode::NotFound as i32 => Err(error),
            _ if !self.pager_no_sync() => db.sync(self.file_sync_flags()),
            _ => Ok(()),
        };
        if let Some(failed) = failed_restore_io
            && let Err(error) = &result
            && self.vacuum_has_synced_delete_journal()
            && error.code == ErrorCode::IoErr
            && error.extended_code == extended::SQLITE_IOERR_FSYNC
        {
            *failed = true;
        }
        result
    }

    /// `syncJournal(pPager, newHdr)`: "sync the journal file ... and write the nRec field of
    /// the most recent journal header". The device capabilities determine which writes and
    /// syncs are needed and whether `new_hdr` begins another section. Takes EXCLUSIVE first; every
    /// dirty page loses `PGHDR_NEED_SYNC` and the pager is in `PAGER_WRITER_DBMOD` afterwards.
    fn sync_journal(&mut self, new_hdr: bool) -> Result<()> {
        let lock_res = self.lock_db_file(LockLevel::Exclusive);
        pcache::pctr!(
            self.cache,
            "TR|pc|syncj|c={} newhdr={} lockrc={} nosync={} nrec={} joff={} jhdr={}",
            self.cache.tr_id,
            u8::from(new_hdr),
            lock_res.as_ref().err().map_or(0, |e| e.code as i32),
            u8::from(self.pager_no_sync()),
            self.journal_records_written,
            self.journal_off,
            self.journal_hdr
        );
        lock_res?;

        if !self.pager_no_sync() {
            if let Some(jfile) = self.journal_file.as_deref()
                && self.journal_mode != JournalMode::Memory
            {
                let characteristics = self.file.as_deref().map_or(0, VfsFile::device_characteristics);
                let safe_append = characteristics & IOCAP_SAFE_APPEND != 0;
                let sequential = characteristics & IOCAP_SEQUENTIAL != 0;
                let sflags = self.file_sync_flags();
                if !safe_append {
                    // "If the last connection to a database crashed while writing a persistent
                    // journal ... the magic of a stale header that follows the last record of
                    // this section is zeroed."
                    let next_hdr_off = super_journal::journal_hdr_offset(
                        self.journal_off,
                        self.journal_sector_size,
                    );
                    let mut magic = [0u8; 8];
                    let probe = match jfile.read_at(&mut magic, next_hdr_off) {
                        Ok(8) if magic == JOURNAL_MAGIC => jfile.write_at(&[0u8], next_hdr_off),
                        Ok(_) => Ok(()),
                        Err(error) => Err(error),
                    };
                    if let Err(error) = probe
                        && error.extended_code != extended::SQLITE_IOERR_SHORT_READ
                    {
                        return Err(error);
                    }
                    if self.synchronous >= 2 && !sequential {
                        jfile.sync(sflags)?;
                    }
                    let mut hdr12 = [0u8; 12];
                    hdr12[0..8].copy_from_slice(&JOURNAL_MAGIC);
                    hdr12[8..12].copy_from_slice(&self.journal_records_written.to_be_bytes());
                    jfile.write_at(&hdr12, self.journal_hdr)?;
                }
                if !sequential {
                    jfile.sync(if self.full_fsync { SyncFlags::FullDataOnly } else { sflags })?;
                }
                self.journal_hdr = self.journal_off;
                if new_hdr && !safe_append {
                    self.journal_records_written = 0;
                    self.write_journal_hdr()?;
                }
            } else {
                self.journal_hdr = self.journal_off;
            }
        }

        // "Unless the pager is in noSync mode, the journal file was just successfully synced.
        // Either way, clear the PGHDR_NEED_SYNC flag on all pages."
        self.cache.clear_sync_flags();
        self.db_file_modified = true;
        Ok(())
    }

    /// `writeJournalHdr`: a journal header at the next sector boundary. With safe append,
    /// no-sync or memory journaling, the magic and the `0xffffffff` count are written now.
    /// Otherwise they remain zero until `syncJournal`. Each header has its own checksum seed.
    fn write_journal_hdr(&mut self) -> Result<()> {
        let hdr_sz = (self.journal_sector_size as usize).max(MIN_JOURNAL_HEADER_BYTES);
        let off = super_journal::journal_hdr_offset(self.journal_off, self.journal_sector_size);
        pcache::pctr!(
            self.cache,
            "TR|pc|jhdr|c={} off={} nrec={} orig={}",
            self.cache.tr_id,
            off,
            self.journal_records_written,
            self.tx_orig_page_count
        );
        // pager.c:1509-1514: "if( pPager->aSavepoint[ii].iHdrOffset==0 ) iHdrOffset = journalOff"
        for sp in &mut self.subsavepoints {
            if sp.hdr_offset == 0 {
                sp.hdr_offset = self.journal_off;
            }
        }
        self.journal_hdr = off;
        self.journal_off = off;
        let memory = self.journal_mode == JournalMode::Memory;
        let write_magic = self.pager_no_sync()
            || memory
            || self.file.as_deref().is_some_and(|file| {
                file.device_characteristics() & IOCAP_SAFE_APPEND != 0
            });
        if !memory {
            // writeJournalHdr(): sqlite3_randomness(sizeof(pPager->cksumInit), &cksumInit)
            self.journal_nonce = sqliters_vfs::prng::random_u32();
        }
        let page_size = self.header.page_size as usize;
        let n_header = page_size.min(hdr_sz);
        // `zHeader = pPager->pTmpSpace`; a buffer that failed to follow a page size change
        // (NOMEM in sqlite3PagerSetPagesize) is replaced by a local one.
        let mut hdr = std::mem::take(&mut self.tmp_space);
        if hdr.len() < n_header {
            hdr = vec![0u8; n_header];
        }
        hdr[..n_header].fill(0);
        if write_magic {
            hdr[0..8].copy_from_slice(&JOURNAL_MAGIC);
            hdr[8..12].copy_from_slice(&0xffff_ffffu32.to_be_bytes());
        }
        hdr[12..16].copy_from_slice(&self.journal_nonce.to_be_bytes());
        hdr[16..20].copy_from_slice(&self.tx_orig_db_size.to_be_bytes());
        hdr[20..24].copy_from_slice(&self.journal_sector_size.to_be_bytes());
        hdr[24..28].copy_from_slice(&self.header.page_size.to_be_bytes());
        let mut n_write = 0usize;
        let mut rc = Ok(());
        while n_write < hdr_sz {
            if let Some(jfile) = self.journal_file.as_deref() {
                if let Err(e) = jfile.write_at(&hdr[..n_header], self.journal_off) {
                    rc = Err(e);
                    break;
                }
            }
            self.journal_off += n_header as u64;
            n_write += n_header;
        }
        if hdr.len() >= page_size + 8 {
            self.tmp_space = hdr;
        }
        rc.map_err(Into::into)
    }

    /// `pager_write_pagelist`: writes the listed dirty pages (ascending page numbers) into the
    /// database file. "If there are dirty pages in the page cache with page numbers greater
    /// than Pager.dbSize, this means sqlite3PagerTruncateImage() was called to make the file
    /// smaller" — those are skipped, as is a page marked `PGHDR_DONT_WRITE`.
    fn pager_write_pagelist(&mut self, pgnos: &[Pgno]) -> Result<()> {
        if !pgnos.is_empty() && self.db_kind == DatabaseKind::PrivateTemporary
            && !self.is_memdb_backing && self.file.is_none()
        {
            // pager.c:4493–4502: open only when a dirty list reaches the file.
            let file = self.vfs.open(None, OpenFlags::READWRITE | OpenFlags::CREATE
                | OpenFlags::EXCLUSIVE | self.private_file_kind | OpenFlags::DELETEONCLOSE)?;
            self.file = Some(file);
        }
        let ps = u64::from(self.header.page_size);
        let lock_byte_pgno = self.lock_byte_page();
        // (`Pager.dbSize`; never below the b-tree's image)
        let db_size = if self.state == TransactionState::Write {
            self.db_size.max(self.page_count)
        } else {
            self.page_count
        };
        // pager.c:4533-4540: "szFile = pPager->pageSize * (sqlite3_int64)pPager->dbSize" with
        // `dbHintSize<dbSize && (pList->pDirty || pList->pgno>dbHintSize)`; `Pager.dbSize` is
        // the pager's own size, not the b-tree's image (`page_count`).
        let hint_size = self.db_size;
        if self.db_hint_size < hint_size
            && pgnos.first().is_some_and(|&pgno| pgnos.len() > 1 || pgno > self.db_hint_size)
            && let Some(file) = self.file.as_ref()
        {
            let _ = file.size_hint(u64::from(hint_size) * ps);
            self.db_hint_size = hint_size;
        }
        for &pgno in pgnos {
            let Some(slot) = self.cache.slot_of(pgno) else {
                continue;
            };
            let fl = self.cache.flags(slot);
            if pgno <= db_size && fl & PGHDR_DONT_WRITE == 0 && pgno != lock_byte_pgno {
                // pager.c:4530: an already-dirty page 1 is stamped on every
                // physical write, even when changeCountDone skipped forcing
                // it dirty at commit. MEMDB only uses this file as backing
                // storage for the Rust cache; C performs no such file write.
                if pgno == 1 && !self.is_memdb_backing {
                    let cc = self.db_file_vers_cc.wrapping_add(1);
                    let data = self.cache.entry_data_mut(slot);
                    data[24..28].copy_from_slice(&cc.to_be_bytes());
                    data[92..96].copy_from_slice(&cc.to_be_bytes());
                    data[96..100].copy_from_slice(&SQLITE_VERSION_NUMBER.to_be_bytes());
                    self.header.change_counter = cc;
                    self.header.version_valid_for = cc;
                    self.header.sqlite_version_number = SQLITE_VERSION_NUMBER;
                    if let Some(pending) = self.pending_byte_copy.as_mut() {
                        pending.new_header.change_counter = cc;
                        pending.new_header.version_valid_for = cc;
                        pending.new_header.sqlite_version_number = SQLITE_VERSION_NUMBER;
                    }
                    self.change_counter_bumped = true;
                }
                let offset = u64::from(pgno - 1) * ps;
                pcache::pctr!(
                    self.cache,
                    "TR|pc|wr|c={} pg={} o=write h={:08x}",
                    self.cache.tr_id,
                    pgno,
                    if pgno == 1 {
                        0
                    } else {
                        pcache::page_hash(self.cache.entry_data(slot))
                    }
                );
                let file = self
                    .file
                    .as_deref()
                    .ok_or_else(|| SqliteError::misuse("database file is not open"))?;
                let write_result = file.write_at(self.cache.entry_data(slot), offset);
                // pager_write_pagelist records the page-1 version even on a
                // write error. A subsequent recovery compares it with disk.
                if pgno == 1 {
                    let data = self.cache.entry_data(slot);
                    self.db_file_vers_cc = u32::from_be_bytes(data[24..28].try_into().unwrap());
                    self.db_file_vers.copy_from_slice(&data[24..40]);
                }
                self.a_stat[PAGER_STAT_WRITE] += 1;
                write_result?;
                // "if( pgno>pPager->dbFileSize ){ pPager->dbFileSize = pgno; }" (pager.c:4571)
                if pgno > self.db_file_size {
                    self.db_file_size = pgno;
                }
                Self::publish_backup_page(&self.backup_trackers, pgno, self.cache.entry_data(slot));
            } else {
                pcache::pctr!(
                    self.cache,
                    "TR|pc|wr|c={} pg={} o={}",
                    self.cache.tr_id,
                    pgno,
                    if pgno <= db_size {
                        "skip-dontwrite"
                    } else {
                        "skip-beyond"
                    }
                );
            }
        }
        Ok(())
    }

    /// Puts `data` into the cache as the content of `pgno` for the paths that copy whole
    /// database images (backup, VACUUM of another page size): the page is fetched without
    /// asking the cache to write anything out, takes the content, and is released.
    fn cache_put(&mut self, pgno: Pgno, data: Vec<u8>, dirty: bool) -> Result<()> {
        self.release_transient();
        self.pcache_sync_page_size();
        let slot = match self.cache.slot_of(pgno) {
            Some(s) => {
                self.cache.pcache1_fetch_hit(s);
                s
            }
            None => match self.cache.pcache1_fetch_stage2(pgno, 2) {
                Stage2::Slot(s) => s,
                // the page buffer could not be allocated (`pcache1AllocPage()` returned 0)
                Stage2::Refused => return Err(SqliteError::new(ErrorCode::NoMem, "out of memory")),
            },
        };
        self.cache.shadow.forget(pgno);
        self.cache.fetch_finish(slot);
        self.cache.entries[slot as usize].data = data;
        self.cache.entries[slot as usize].mem_n_free = -1;
        if dirty {
            self.cache.make_dirty(slot);
            *self.cache.flags_mut(slot) |= PGHDR_WRITEABLE;
        }
        self.cache.release(slot);
        Ok(())
    }

    /// `sqlite3PcacheDrop` of a page nobody else refers to: the page leaves the cache.
    fn cache_drop(&mut self, pgno: Pgno) {
        if self.transient_pin == pgno {
            self.transient_pin = 0;
        }
        if pgno == 1 {
            self.page1_ref = false;
        }
        if let Some(slot) = self.cache.slot_of(pgno) {
            self.cache.drop_page(slot);
        }
    }

    /// Returns `true` when it is safe to change `journal_mode` (`sqlite3PagerOkToChangeJournalMode`,
    /// `pager.c:7536`): false if in a write transaction with dirty pages or `journal_off > 0`.
    pub fn ok_to_change_journal_mode(&self) -> bool {
        if self.state == TransactionState::Write
            && (self.cache_modified || self.journal_off > 0 || self.cache.any_dirty())
        {
            return false;
        }
        if self.journal_file.is_some() && self.journal_off > 0 {
            return false;
        }
        true
    }

    fn wal_supported(&self) -> bool {
        // pager.c:7661
        if self.no_lock {
            return false;
        }
        // pPager->exclusiveMode (a memdb pager here is always exclusive; C's starts NORMAL and
        // takes PRAGMA locking_mode, hence the requested mode).
        let exclusive = if self.is_pager_memdb() {
            self.locking_mode_requested == LockingMode::Exclusive
        } else {
            self.locking_mode == LockingMode::Exclusive
        };
        if exclusive {
            return true;
        }
        // memdb's io methods have no xShmMap (memdb.c:176)
        !self.is_pager_memdb() && self.file.as_ref().is_some_and(|f| f.supports_wal_shm())
    }

    fn open_wal_under_shared_lock(&mut self) -> Result<()> {
        if self.wal.is_some() {
            return Ok(());
        }
        if !self.immutable && !self.wal_supported() {
            return Err(SqliteError::new(
                ErrorCode::CantOpen,
                ErrorCode::CantOpen.as_str(),
            ));
        }
        if let Some(mut jfd) = self.journal_file.take() {
            jfd.close()?;
        }
        self.journal_off = 0;

        if self.locking_mode == LockingMode::Exclusive && !self.immutable {
            self.acquire_exclusive_lock_or_restore()?;
        }

        let memdb_wal = PathBuf::from("deserialized.db-wal");
        let wpath = match self.wal_path.as_deref() {
            Some(p) => p,
            None if self.is_memstore => memdb_wal.as_path(),
            None => return Err(SqliteError::misuse("NamedDisk database missing wal_path")),
        };
        let db_file = self
            .file
            .as_deref()
            .ok_or_else(|| SqliteError::misuse("NamedDisk database missing file"))?;
        let no_shm = self.locking_mode == LockingMode::Exclusive || self.immutable;
        #[allow(unused_mut)]
        let mut wal = Wal::open(
            Arc::clone(&self.vfs),
            db_file,
            wpath,
            no_shm,
            self.journal_size_limit,
            ShmOpenOptions {
                readonly_shm: self.readonly_shm,
                allow_unreliable_readonly: true,
            },
            self.immutable,
        )?;
        #[cfg(feature = "setlk-timeout")]
        wal.set_setlk_timeout(self.setlk_timeout_ms);
        if wal.is_readonly() {
            self.readonly = true;
        }
        self.wal = Some(wal);
        self.journal_mode = JournalMode::Wal;
        self.apply_default_wal_synchronous_if_unset();
        Ok(())
    }

    /// Checkpoints and closes the open WAL connection under `LockLevel::Exclusive` prior to
    /// switching out of WAL mode (`sqlite3PagerCloseWal`, `pager.c:7746-7782`).
    ///
    /// If `LockLevel::Exclusive` cannot be obtained due to active readers/writers, returns
    /// `ErrorCode::Busy` WITHOUT closing `self.wal`!
    fn close_wal_for_mode_switch(
        &mut self,
        honor_persistence: bool,
        wal_close_failed: &mut bool,
    ) -> Result<bool> {
        *wal_close_failed = true;
        let mut closed_wal = false;
        if self.wal.is_none() {
            self.lock_db_file(LockLevel::Shared)?;
            let exists_res = match self.wal_path.as_deref() {
                Some(wp) => self.vfs.exists(wp),
                None => Ok(false),
            };
            let wal_exists = match exists_res {
                Ok(v) => v,
                Err(e) => {
                    if self.locking_mode == LockingMode::Normal {
                        let _ = self.unlock_db_file(LockLevel::NoLock);
                    }
                    return Err(e);
                }
            };
            if wal_exists && let Err(e) = self.open_wal_under_shared_lock() {
                if self.locking_mode == LockingMode::Normal {
                    let _ = self.unlock_db_file(LockLevel::NoLock);
                }
                return Err(e);
            }
        }

        if self.wal.is_some() {
            self.acquire_exclusive_lock_or_restore()?;
            let ckpt_sync = self.ckpt_sync_flags();
            let wal = self.wal.take().expect("checked Some");
            let close_res = {
                let db_f = self.db_file()?;
                if honor_persistence {
                    wal.close_for_mode_switch(db_f, ckpt_sync)
                } else {
                    wal.close(db_f, ckpt_sync, false)
                }
            };
            self.fix_mmap_limit();
            // pager.c:7855 (trunk 096bf34): delete a WAL file kept by SQLITE_FCNTL_PERSIST_WAL
            // when leaving WAL mode, otherwise the next shared lock re-enters WAL mode.
            if close_res.is_ok()
                && let Some(wp) = self.wal_path.as_deref()
            {
                let _ = self.vfs.delete(wp, false);
            }
            // pager.c:7862 (trunk 3f88284): reset dbFileVers so the page cache is invalidated
            // at the next shared lock even if a WAL commit did not touch page 1.
            self.db_file_vers.fill(0xff);
            self.db_file_vers_cc = u32::MAX;
            if let Err(e) = close_res {
                if self.locking_mode == LockingMode::Normal {
                    let _ = self.unlock_db_file(LockLevel::Shared);
                }
                return Err(e);
            }
            closed_wal = true;
        }
        // With no WAL object nothing is closed and no EXCLUSIVE lock is taken:
        // sqlite3PagerCloseWal() (pager.c:7780-7810) only did pagerLockDb(SHARED) +
        // xAccess; the page-one rewrite (sqlite3BtreeSetVersion) takes its own locks.
        *wal_close_failed = false;
        Ok(closed_wal)
    }

    /// Resolves `mode` against backing-store capabilities (`vdbe.c:8261-8272`, `pager.c:7440`),
    /// returning the current `journal_mode` when `mode` is unsupported on this database (e.g.
    /// `Wal` on `:memory:` / `PrivateTemporary` / `immutable`, or disk modes on `:memory:`).
    pub fn effective_journal_mode_target(&self, mode: JournalMode) -> JournalMode {
        // (sqlite3PagerSetJournalMode restricts MEMDB, an in-memory pager; a deserialized
        // database is a memdb VFS file (memVfs) and only lacks WAL support)
        if self.is_memdb_backing && !self.is_memstore {
            match mode {
                JournalMode::Memory | JournalMode::Off => mode,
                JournalMode::Delete
                | JournalMode::Truncate
                | JournalMode::Persist
                | JournalMode::Wal => self.journal_mode,
            }
        } else if mode == JournalMode::Wal && !self.wal_supported() {
            self.journal_mode
        } else {
            mode
        }
    }

    /// `sqlite3Strlen30(sqlite3PagerFilename(pPager, 1))==0` (pager.c:7289): a temporary file or a
    /// `memDb` pager has no file name (a deserialized database, a memdb VFS file, has one).
    pub fn c_filename_is_empty(&self) -> bool {
        !self.is_memstore && self.db_path().is_none_or(|p| p.as_os_str().is_empty())
    }

    /// Loads the authoritative on-disk header (discovering any existing `(2, 2)` WAL state) when
    /// idle on a `NamedDisk` database, then applies [`Self::set_journal_mode`] (`OP_JournalMode` semantics).
    pub fn transition_journal_mode(&mut self, mode: JournalMode) -> Result<JournalMode> {
        self.ensure_not_closed()?;
        self.set_journal_mode(mode)
    }

    /// Updates the journal mode if allowed (`OP_JournalMode` in `vdbe.c:8241` + `sqlite3PagerSetJournalMode`
    /// in `pager.c:7437`), performing rollback-journaled Page 1 `(1, 1) <-> (2, 2)` transitions
    /// when switching into or out of [`JournalMode::Wal`].
    pub fn set_journal_mode(&mut self, mode: JournalMode) -> Result<JournalMode> {
        self.change_journal_mode(mode, false, false, &mut false)
    }

    /// Prepares a SQL mode change whose page-one transaction
    /// is completed by the statement's normal commit outcome.
    #[doc(hidden)]
    pub fn stage_sql_journal_mode(&mut self, mode: JournalMode) -> Result<(JournalMode, bool)> {
        self.stage_journal_mode(mode, false)?
    }

    /// Returns WAL-close errors in the statement result for a coordinated mode change.
    #[doc(hidden)]
    pub fn stage_sql_journal_mode_with_busy_retry(
        &mut self,
        mode: JournalMode,
    ) -> Result<Result<(JournalMode, bool)>> {
        self.stage_journal_mode(mode, false)
    }

    /// Stages a mode change targeting one SQL database, including its WAL persistence policy.
    #[doc(hidden)]
    pub fn stage_single_target_sql_journal_mode(&mut self, mode: JournalMode) -> Result<(JournalMode, bool)> {
        self.stage_journal_mode(mode, true)?
    }

    /// Returns WAL-close errors in the statement result, outside the busy retry.
    #[doc(hidden)]
    pub fn stage_single_target_sql_journal_mode_with_busy_retry(
        &mut self,
        mode: JournalMode,
    ) -> Result<Result<(JournalMode, bool)>> {
        self.stage_journal_mode(mode, true)
    }

    fn stage_journal_mode(&mut self, mode: JournalMode, single_target: bool) -> Result<Result<(JournalMode, bool)>> {
        let previous_mode = self.sql_journal_mode_after_busy.unwrap_or(self.journal_mode);
        // BtreeSetVersion also initializes and stages the first page of an
        // empty database until the single-target statement finishes.
        let defer_empty_wal_entry = self.page_count == 0
            && single_target
            && mode == JournalMode::Wal
            && !self.readonly;
        let defer = self.state == TransactionState::Open
            && self.db_kind == DatabaseKind::NamedDisk
            && (self.page_count > 0 || defer_empty_wal_entry)
            && self.pending_sql_journal_mode.is_none()
            && matches!(
                (previous_mode, mode),
                (JournalMode::Delete | JournalMode::Persist | JournalMode::Truncate
                    | JournalMode::Memory | JournalMode::Off, JournalMode::Wal)
                    | (JournalMode::Wal, JournalMode::Delete | JournalMode::Persist | JournalMode::Truncate
                        | JournalMode::Memory | JournalMode::Off)
            );
        let honor_persistence = single_target && defer && self.locking_mode == LockingMode::Normal
            && matches!(
                mode,
                JournalMode::Delete | JournalMode::Persist | JournalMode::Truncate
                    | JournalMode::Memory | JournalMode::Off
            );
        let mut wal_close_failed = false;
        let result = self.change_journal_mode(mode, defer, honor_persistence, &mut wal_close_failed)
            .map(|active| (active, defer && self.pending_sql_journal_mode.is_some()));
        if wal_close_failed {
            Ok(result)
        } else {
            result.map(Ok)
        }
    }

    #[doc(hidden)]
    pub fn has_sql_journal_mode_after_busy(&self) -> bool {
        self.sql_journal_mode_after_busy.is_some()
    }

    /// Preserve the SQL mode of a slot whose opcode succeeded before another slot returned BUSY.
    #[doc(hidden)]
    pub fn preserve_sql_journal_mode_on_busy(&mut self) {
        if let Some(transition) = self.pending_sql_journal_mode.as_mut()
            && matches!(
                (transition.previous, transition.target),
                (JournalMode::Delete | JournalMode::Persist | JournalMode::Truncate | JournalMode::Memory | JournalMode::Off, JournalMode::Wal)
                | (JournalMode::Wal, JournalMode::Delete | JournalMode::Persist | JournalMode::Truncate | JournalMode::Memory | JournalMode::Off)
            )
        {
            transition.keep_mode_after_busy = true;
        }
    }

    /// Releases resources of a failed, not-yet-owned multi-slot preparation.
    /// The WAL close can leave a database lock even with no btree transaction.
    #[doc(hidden)]
    pub fn cleanup_failed_sql_journal_mode(&mut self, previous_mode: JournalMode) -> Result<()> {
        self.rollback_retaining_read(false)?;
        if self.wal.is_none() {
            self.journal_mode = previous_mode;
            self.suppress_auto_wal = false;
            self.header_loaded = false;
            self.pcache_reset();
            self.invalidate_mapping();
            self.bump_data_version();
            self.notify_backup_restart();
            if self.file.as_deref().is_some_and(|file| file.lock_level() != LockLevel::NoLock) {
                let result = self.unlock_db_file(LockLevel::NoLock);
                self.error_lock_unknown = result.is_err();
                result?;
            }
        }
        Ok(())
    }

    fn change_journal_mode(
        &mut self,
        mode: JournalMode,
        defer: bool,
        honor_persistence: bool,
        wal_close_failed: &mut bool,
    ) -> Result<JournalMode> {
        self.ensure_not_closed()?;

        if !self.ok_to_change_journal_mode() {
            return Ok(self.journal_mode());
        }

        let old_mode = self.sql_journal_mode_after_busy.unwrap_or(self.journal_mode);
        let target_mode = self.effective_journal_mode_target(mode);

        if target_mode == old_mode {
            return Ok(old_mode);
        }

        if (old_mode == JournalMode::Wal || target_mode == JournalMode::Wal)
            && self.state != TransactionState::Open
        {
            return Err(SqliteError::new(
                ErrorCode::Error,
                if target_mode == JournalMode::Wal {
                    "cannot change into wal mode from within a transaction"
                } else {
                    "cannot change out of wal mode from within a transaction"
                },
            ));
        }

        self.sql_journal_mode_after_busy = None;

        // Transition 1: `Rollback -> WAL` (`vdbe.c:8296-8315`, `btree.c:11581-11600`)
        if target_mode == JournalMode::Wal {
            self.begin_read()?;
            if self.journal_mode == JournalMode::Wal {
                // `begin_read` already discovered WAL on disk (`-wal` or `(2, 2)` header)!
                self.end_read_if_unused()?;
                return Ok(JournalMode::Wal);
            }
            if self.readonly {
                let _ = self.end_read_if_unused();
                return Err(SqliteError::readonly(
                    "attempt to write a readonly database",
                ));
            }

            let saved_mode = self.journal_mode;
            if !(defer && (self.uses_persistent_rollback_journal() || self.keeps_delete_journal())) {
                if let Some(mut jfd) = self.journal_file.take() {
                    let _ = jfd.close();
                }
                // OP_JournalMode stages MEMORY/OFF→WAL page one without a journal.
                self.journal_mode = if defer && matches!(saved_mode, JournalMode::Memory | JournalMode::Off) {
                    JournalMode::Off
                } else {
                    JournalMode::Delete
                };
            }
            // A staged PERSIST/TRUNCATE write reuses the previous rollback
            // journal. Pending WAL mode removes it at statement completion.
            self.journal_off = 0;

            let step_res: Result<()> = (|| {
                self.begin_exclusive()?;
                self.mark_page_writable(1)?;
                self.header.write_version = 2;
                self.header.read_version = 2;
                let hdr_copy = self.header.clone();
                if let Some(p1) = self.cache.get_data_mut(1) {
                    hdr_copy.write_into(&mut p1[0..DB_HEADER_SIZE]);
                }
                if defer {
                    self.pending_sql_journal_mode = Some(SqlJournalModeTransition {
                        previous: saved_mode,
                        target: JournalMode::Wal,
                        keep_mode_after_busy: false,
                    });
                    return Ok(());
                }
                self.commit_phase_one(None)?;
                // OP_JournalMode publishes WAL before the header commit is finalized.
                // The rollback journal protects the page writes and is then removed.
                let remove_transition_journal = self.locking_mode == LockingMode::Exclusive;
                self.commit_phase_two_with_journal_cleanup(false, false, remove_transition_journal, None)
            })();

            if let Err(e) = step_res {
                let _ = self.rollback_retaining_read(false);
                self.journal_mode = saved_mode;
                return Err(e);
            }

            if !defer {
                self.journal_mode = JournalMode::Wal;
                self.apply_default_wal_synchronous_if_unset();
            }
            return Ok(JournalMode::Wal);
        }

        // Transition 2: `WAL -> Rollback` (`vdbe.c:8286-8309`, `pager.c:7746-7782`, `btree.c:11581-11600`)
        if old_mode == JournalMode::Wal {
            if self.readonly {
                if self.db_kind == DatabaseKind::NamedDisk
                    && self.locking_mode == LockingMode::Normal
                    && let Some(file) = self.file.as_ref().filter(|file| file.is_readonly())
                    && let Some(shm) = self.wal.as_ref().and_then(Wal::shm_handle)
                    && let Some(result) = file.lock_readonly_wal_exclusive(shm)
                {
                    // pagerExclusiveLock restores SHARED on failure. A
                    // read-only pager must also keep its WAL if a VFS grants the lock.
                    let _ = self.unlock_db_file(LockLevel::Shared);
                    result.map_err(|error| {
                        if error.extended_code == extended::SQLITE_IOERR_LOCK {
                            SqliteError::with_extended(error.extended_code, ErrorCode::IoErr.as_str())
                        } else {
                            error
                        }
                    })?;
                }
                return Err(SqliteError::readonly(
                    "attempt to write a readonly database",
                ));
            }

            let closed_wal = self.close_wal_for_mode_switch(honor_persistence, wal_close_failed)?;
            if std::mem::take(&mut self.dv_wal_page1_written) {
                // `sqlite3PagerSharedLock` of the header rewrite below: the database file now
                // carries the page 1 this connection committed through the WAL, which is not
                // what `Pager.dbFileVers` remembers → `pager_reset()`.
                self.bump_data_version();
            }

            // `.db` currently holds `LockLevel::Exclusive`, and `self.wal` is `None`.
            // Suppress automatic WAL re-open while rewriting Page 1 `(2, 2) -> (1, 1)` under a
            // journal mode selected by OP_JournalMode before staging page one. Inline
            // MEMORY and OFF rewrites use a DELETE journal.
            let tx_rb_mode = match target_mode {
                JournalMode::Memory | JournalMode::Off if !defer => JournalMode::Delete,
                other => other,
            };
            self.journal_mode = tx_rb_mode;
            self.suppress_auto_wal = true;
            if closed_wal {
                // sqlite3PagerCloseWal (pager.c:7814-7850) leaves the pager in PAGER_OPEN
                // without calling pager_reset(); the subsequent sqlite3PagerSharedLock checks
                // dbFileVers and resets the cache only if the on-disk header differs.
                self.reader_snapshot_held = false;
            }

            let step_res: Result<()> = (|| {
                if honor_persistence
                    && let Some(wal_path) = self.wal_path.as_deref()
                    && self.vfs.exists(wal_path)?
                {
                    // sqlite3PagerSharedLock attempts to reduce the lock to SHARED before
                    // pagerOpenWalIfPresent. The VFS retains the stronger lock on failure.
                    let _ = self.unlock_db_file(LockLevel::Shared);
                    self.open_wal_under_shared_lock()?;
                }
                self.begin_read()?;
                if self.page_count > 0
                    && (self.header.write_version != 1 || self.header.read_version != 1)
                {
                    self.begin_exclusive()?;
                    self.mark_page_writable(1)?;
                    self.header.write_version = 1;
                    self.header.read_version = 1;
                    let hdr_copy = self.header.clone();
                    if let Some(p1) = self.cache.get_data_mut(1) {
                        hdr_copy.write_into(&mut p1[0..DB_HEADER_SIZE]);
                    }
                    if defer {
                        self.pending_sql_journal_mode = Some(SqlJournalModeTransition {
                            previous: old_mode,
                            target: target_mode,
                            keep_mode_after_busy: false,
                        });
                        return Ok(());
                    }
                    self.commit_phase_one(None)?;
                    // Inline MEMORY and OFF use a temporary DELETE journal.
                    let remove_transition_journal =
                        tx_rb_mode != target_mode && self.locking_mode == LockingMode::Exclusive;
                    self.commit_phase_two_with_journal_cleanup(
                        false,
                        false,
                        remove_transition_journal,
                        None,
                    )?;
                } else {
                    self.end_read_if_unused()?;
                    if self.locking_mode == LockingMode::Normal {
                        self.unlock_db_file(LockLevel::NoLock)?;
                    }
                }
                Ok(())
            })();

            if defer && self.pending_sql_journal_mode.is_some() {
                return Ok(target_mode);
            }
            self.suppress_auto_wal = false;
            if let Err(e) = step_res {
                let _ = self.rollback_retaining_read(false);
                // vdbe.c:8466-8476: "if( rc ) eNew = eOld; eNew = sqlite3PagerSetJournalMode(pPager, eNew)"
                // puts the old mode back whenever sqlite3BtreeSetVersion() failed.
                self.journal_mode = old_mode;
                if self.locking_mode == LockingMode::Normal {
                    let _ = self.unlock_db_file(LockLevel::NoLock);
                }
                return Err(e);
            }

            if matches!(target_mode, JournalMode::Memory | JournalMode::Off) {
                if let Some(mut jfd) = self.journal_file.take() {
                    jfd.close()?;
                }
                self.journal_off = 0;
            }
            self.journal_mode = target_mode;
            return Ok(self.journal_mode);
        }

        // Standard rollback-to-rollback mode switch (`Delete` / `Truncate` / `Persist` / `Memory` / `Off`).
        self.journal_mode = target_mode;

        let leaving_persistent = matches!(old_mode, JournalMode::Truncate | JournalMode::Persist)
            && matches!(
                target_mode,
                JournalMode::Delete | JournalMode::Memory | JournalMode::Off
            );

        if leaving_persistent && self.locking_mode == LockingMode::Normal {
            if let Some(mut jfd) = self.journal_file.take() {
                jfd.close()?;
            }
            self.journal_off = 0;

            if self.db_kind == DatabaseKind::NamedDisk
                && let Some(jpath) = self.journal_path.clone()
            {
                // Match `pager.c:7482-7515`: acquire `RESERVED` lock before deleting `<db>-journal`
                // so we never unlink a journal currently owned by another writer, then restore
                // the prior transaction/lock state (`Open`, `Read`, or `Write`).
                match self.state {
                    TransactionState::Write => {
                        self.vfs.delete(&jpath, false)?;
                    }
                    TransactionState::Read => {
                        if !self.readonly && self.lock_db_file(LockLevel::Reserved).is_ok() {
                            let del_res = self.vfs.delete(&jpath, false);
                            let unlock_res = self.unlock_db_file(LockLevel::Shared);
                            del_res?;
                            unlock_res?;
                        }
                    }
                    TransactionState::Open => {
                        if !self.readonly && self.begin_read().is_ok() {
                            let mut del_res = Ok(());
                            if self.lock_db_file(LockLevel::Reserved).is_ok() {
                                del_res = self.vfs.delete(&jpath, false);
                            }
                            let unlock_res = self.unlock_db_file(LockLevel::NoLock);
                            self.set_state(TransactionState::Open);
                            del_res?;
                            unlock_res?;
                        }
                    }
                }
            }
        } else if matches!(target_mode, JournalMode::Memory | JournalMode::Off) {
            if let Some(mut jfd) = self.journal_file.take() {
                jfd.close()?;
            }
            self.journal_off = 0;
        }

        Ok(self.journal_mode)
    }

    /// Runs a WAL checkpoint (`sqlite3BtreeCheckpoint` + `sqlite3PagerCheckpoint`, `btree.c:11403`,
    /// `pager.c:7586`).
    ///
    /// Returns `ErrorCode::Locked` if this pager has an active `Read` or `Write` transaction,
    /// or `WalCheckpointResult { busy: false, n_log: -1, n_ckpt: -1 }` if the database is not in WAL mode.
    pub fn wal_checkpoint(
        &mut self,
        mode: WalCheckpointMode,
        busy_handler: Option<&mut dyn FnMut(u32) -> bool>,
        interrupt_flag: Option<&AtomicBool>,
    ) -> Result<WalCheckpointResult> {
        self.wal_checkpoint_with_hook(mode, busy_handler, interrupt_flag, None)
    }

    /// Runs a WAL checkpoint with an optional deterministic hook fired right after `walIndexReadHdr`
    /// and before `WAL_READ_LOCK(0)` acquisition.
    pub fn wal_checkpoint_with_hook(
        &mut self,
        mode: WalCheckpointMode,
        busy_handler: Option<&mut dyn FnMut(u32) -> bool>,
        interrupt_flag: Option<&AtomicBool>,
        after_read_hdr_hook: Option<&mut dyn FnMut()>,
    ) -> Result<WalCheckpointResult> {
        self.wal_checkpoint_lent(mode, busy_handler, interrupt_flag, after_read_hdr_hook, None, None)
    }

    /// [`Self::wal_checkpoint_with_hook`] with the connection lent to the VFS callbacks of the
    /// database file I/O (`sqlite3PagerCheckpoint`, pager.c:7620; Y-13 S4).
    pub fn wal_checkpoint_lent(
        &mut self,
        mode: WalCheckpointMode,
        busy_handler: Option<&mut dyn FnMut(u32) -> bool>,
        interrupt_flag: Option<&AtomicBool>,
        after_read_hdr_hook: Option<&mut dyn FnMut()>,
        lent: Option<&mut dyn sqliters_types::LentSql>,
        malloc_failed: Option<&AtomicBool>,
    ) -> Result<WalCheckpointResult> {
        self.ensure_not_closed()?;
        if self.state != TransactionState::Open {
            return Err(SqliteError::new(
                ErrorCode::Locked,
                "database table is locked",
            ));
        }

        if self.wal.is_none() && self.db_kind == DatabaseKind::NamedDisk && !self.immutable {
            self.lock_db_file(LockLevel::Shared)?;
            let attach_res: Result<()> = (|| {
                let wpath = self.wal_path.clone().expect("NamedDisk has wal_path");
                if self.vfs.exists(&wpath)? {
                    if self.db_file()?.file_size()? > 0 {
                        self.open_wal_under_shared_lock()?;
                    } else if !self.readonly {
                        self.vfs.delete(&wpath, false)?;
                    }
                }
                if self.wal.is_none() {
                    let flen = self.db_file()?.file_size()?;
                    if flen >= DB_HEADER_SIZE as u64 {
                        let mut hdr_bytes = [0u8; DB_HEADER_SIZE];
                        if self.db_file()?.read_at(&mut hdr_bytes, 0)? == DB_HEADER_SIZE {
                            let disk_hdr = DatabaseHeader::parse(&hdr_bytes)?;
                            if disk_hdr.forces_readonly() {
                                if !self.readonly {
                                    self.header_readonly = true;
                                }
                                self.readonly = true;
                            }
                            if disk_hdr.is_wal() || self.journal_mode == JournalMode::Wal {
                                self.open_wal_under_shared_lock()?;
                            }
                        }
                    } else if self.journal_mode == JournalMode::Wal {
                        self.open_wal_under_shared_lock()?;
                    }
                }
                Ok(())
            })();
            if let Err(e) = attach_res {
                if self.wal.is_none() && self.locking_mode == LockingMode::Normal {
                    let _ = self.unlock_db_file(LockLevel::NoLock);
                }
                return Err(e);
            }
            if self.wal.is_none() && self.locking_mode == LockingMode::Normal {
                let _ = self.unlock_db_file(LockLevel::NoLock);
            }
        }

        if self.wal.is_none() {
            return Ok(WalCheckpointResult {
                busy: false,
                n_log: -1,
                n_ckpt: -1,
            });
        }

        let ckpt_sync = self.ckpt_sync_flags();
        let db_f = self
            .file
            .as_deref()
            .ok_or_else(|| SqliteError::misuse("NamedDisk database missing file"))?;
        let (res, is_changed) = self.wal.as_mut().unwrap().checkpoint_lent(
            db_f,
            mode,
            busy_handler,
            ckpt_sync,
            interrupt_flag,
            after_read_hdr_hook,
            lent,
            malloc_failed,
        )?;
        if is_changed {
            self.pcache_reset();
            self.header_loaded = false;
        }
        Ok(res)
    }

    /// Writes every unreferenced dirty page out now (`sqlite3PagerFlush`); in WAL mode each
    /// becomes an uncommitted frame. Returns how many pages were written.
    pub fn spill_dirty_pages_to_wal(&mut self) -> Result<usize> {
        self.ensure_not_closed()?;
        if self.state != TransactionState::Write {
            return Err(SqliteError::misuse(
                "spill_dirty_pages_to_wal requires an active write transaction",
            ));
        }
        if !self.use_wal() {
            return Ok(0);
        }
        self.flush_unreferenced_dirty()
    }

    #[inline]
    /// `SQLITE_FCNTL_NULL_IO` (`os_unix.c:4179-4183`, trunk `fe0b2bc`).
    pub fn null_io(&self) -> Result<()> {
        let Some(f) = self.file.as_deref() else {
            return Err(SqliteError::new(ErrorCode::NotFound, ErrorCode::NotFound.as_str()));
        };
        f.null_io()
    }

    /// `filestatFunc` body (`func.c:3294-3318`, `SQLITE_ENABLE_FILESTAT`).
    #[cfg(feature = "filestat")]
    pub fn filestat_json(&self) -> String {
        let mut out = String::from("{\"db\":");
        match self.file.as_deref().and_then(VfsFile::filestat) {
            Some(s) => out.push_str(&s),
            None => out.push_str("null"),
        }
        if let Some(jfd) = self.journal_file.as_deref() {
            out.push_str(",\"journal\":");
            match jfd.filestat() {
                Some(s) => out.push_str(&s),
                None => out.push_str("null"),
            }
        }
        out.push('}');
        out
    }

    /// `sqlite3PagerWalStat` (`pager.c:6961-6974`, `SQLITE_ENABLE_WALSTAT`).
    #[cfg(feature = "walstat")]
    pub fn wal_stat_json(&self) -> String {
        let mut out = String::from("{");
        if let Some(wal) = &self.wal {
            out.push_str(&wal.wal_stat());
        }
        out.push('}');
        out
    }

    pub fn vfs(&self) -> &Arc<dyn Vfs> {
        &self.vfs
    }

    #[inline]
    pub fn db_path(&self) -> Option<&Path> {
        self.db_path.as_deref()
    }

    /// sqlite3_file_control(..., SQLITE_FCNTL_MMAP_SIZE, -1).
    pub fn mmap_size(&self) -> Result<Option<i64>> {
        match self.file.as_ref() {
            Some(file) => file.mmap_size(-1),
            None => Ok(None),
        }
    }

    /// sqlite3PagerSetMmapLimit / pagerFixMaplimit: file-control hint errors
    /// are ignored; the following PRAGMA query is a separate operation.
    pub fn set_mmap_limit(&mut self, limit: i64) {
        self.mmap_limit = limit;
        self.fix_mmap_limit();
    }

    #[inline]
    pub const fn uses_fetch(&self) -> bool {
        self.use_fetch
    }

    #[inline]
    pub fn has_mapped_pages(&self) -> bool {
        !self.mapped_pages.is_empty()
    }

    fn fix_mmap_limit(&mut self) {
        // pagerFixMaplimit(): "if( isOpen(fd) && fd->pMethods->iVersion>=3 )" - a file without
        // xFetch keeps its own limit and the pager does not fetch
        if let Some(file) = self.file.as_ref()
            && file.io_methods_version() >= 3
        {
            // (trunk 63f025a) "if( sz>0 || pPager->nMmapOut==0 ){ pPager->bUseFetch = (sz>0);
            // setGetterMethod(pPager); }": PRAGMA mmap_size=0 does not stop the fetch path while
            // mapped pages are still out
            if self.mmap_limit > 0 || self.mapped_pages.is_empty() {
                self.use_fetch = self.mmap_limit > 0 && file.supports_fetch();
            }
            let _ = file.mmap_size(self.mmap_limit);
        }
    }

    /// Read-only generator inspection of the built-in VFS limit contract.
    pub fn predict_mmap_size(&self, request: Option<i64>) -> Result<Option<i64>> {
        // (the request reaches the file only through pagerFixMaplimit, iVersion>=3)
        let pushed = self.file.as_ref().is_some_and(|f| f.io_methods_version() >= 3);
        self.mmap_size().map(|current| {
            current.map(|n| match request {
                Some(limit) if pushed && limit >= 0 && self.mapped_pages.is_empty() => limit.min(sqliters_vfs::SQLITE_MAX_MMAP_SIZE),
                _ => n,
            })
        })
    }

    #[inline]
    pub fn journal_path(&self) -> Option<&Path> {
        self.journal_path.as_deref()
    }

    #[inline]
    pub fn wal_path(&self) -> Option<&Path> {
        self.wal_path.as_deref()
    }

    #[inline]
    pub fn shm_path(&self) -> Option<&Path> {
        self.shm_path.as_deref()
    }

    #[inline]
    pub const fn encoding(&self) -> TextEncoding {
        self.header.encoding()
    }

    /// Sets the database text encoding (`PRAGMA encoding`, or the connection encoding handed
    /// to a newly attached / temporary database). As in C this is possible until the first
    /// table is created: the header of a table-less database carries no encoding (bytes
    /// 56..59 are 0) even when page 1 already exists because of `PRAGMA journal_mode=WAL`,
    /// `auto_vacuum`, `user_version`, an empty transaction or `VACUUM`. Once the file records
    /// an encoding the call is a no-op.
    pub fn set_encoding(&mut self, enc: TextEncoding) -> Result<()> {
        self.ensure_not_closed()?;
        if self.state == TransactionState::Open && !self.header_loaded {
            let _ = self.ensure_header_loaded()?;
        }
        self.set_prepared_encoding(enc);
        Ok(())
    }

    /// A prepare-time connection encoding change does not read or lock a file.
    /// Recorded encodings stay intact until schema loading restores the connection
    /// encoding; empty databases keep the new encoding for their first table.
    pub fn set_prepared_encoding(&mut self, enc: TextEncoding) {
        if !self.header.file_format_is_set() && self.header.text_encoding_unset {
            self.pending_encoding = Some(enc);
            self.header.text_encoding = enc as u32;
        }
    }

    /// Installs a header freshly read from the file, keeping the encoding chosen for a
    /// database that does not record one yet.
    #[inline]
    fn adopt_loaded_header(&mut self, hdr: DatabaseHeader) {
        // (a file that records its encoding decides ENC(db) in sqlite3InitOne: an encoding
        // chosen before is dropped)
        if !hdr.text_encoding_unset {
            self.pending_encoding = None;
        }
        self.header = hdr;
        if self.header.text_encoding_unset
            && let Some(enc) = self.pending_encoding
        {
            self.header.text_encoding = enc as u32;
        }
    }

    #[inline]
    pub const fn transaction_state(&self) -> TransactionState {
        self.state
    }

    #[inline]
    pub const fn is_header_loaded(&self) -> bool {
        self.header_loaded
    }

    /// Marks the cached database header as unloaded so the next read/write or pragma
    /// re-reads Page 1 from disk (and attaches WAL if Page 1 now has `write_version = 2`).
    #[inline]
    pub fn invalidate_header_loaded(&mut self) {
        self.header_loaded = false;
    }

    #[inline]
    pub const fn header(&self) -> &DatabaseHeader {
        &self.header
    }

    /// Ensures the authoritative database header has been loaded under `SHARED` lock if currently
    /// in `TransactionState::Open` with `!header_loaded`, releasing the temporary read lock before
    /// returning.
    pub fn ensure_header_loaded(&mut self) -> Result<&DatabaseHeader> {
        self.ensure_open_for_lock_recovery()?;
        if self.state == TransactionState::Open && !self.header_loaded {
            // (a look at the file header, not a b-tree transaction: page 1 is not fetched)
            self.header_probe = true;
            let r = self.begin_read().and_then(|()| self.end_read_if_unused());
            self.header_probe = false;
            r?;
        }
        Ok(&self.header)
    }

    /// Returns the authoritative page size, performing a brief locked header read if needed.
    pub fn effective_page_size(&mut self) -> Result<u32> {
        Ok(self.ensure_header_loaded()?.page_size)
    }

    /// Returns the authoritative page count, performing a brief locked header read if needed.
    pub fn effective_page_count(&mut self) -> Result<Pgno> {
        let _ = self.ensure_header_loaded()?;
        Ok(self.page_count)
    }

    /// Returns the authoritative text encoding, performing a brief locked header read if needed.
    pub fn effective_encoding(&mut self) -> Result<TextEncoding> {
        Ok(self.ensure_header_loaded()?.encoding())
    }

    pub fn header_mut(&mut self) -> Result<&mut DatabaseHeader> {
        self.ensure_not_closed()?;
        if self.state != TransactionState::Write {
            return Err(SqliteError::misuse(
                "cannot mutate database header outside write transaction",
            ));
        }
        self.ensure_journal_started()?;
        if self.page_count > 0 {
            self.mark_page_writable(1)?;
        }
        self.commit_phase_one_done = false;
        self.cache_modified = true;
        Ok(&mut self.header)
    }

    #[inline]
    pub const fn page_size(&self) -> u32 {
        self.header.page_size
    }

    #[inline]
    pub const fn usable_size(&self) -> u32 {
        self.header.usable_size()
    }

    #[inline]
    pub const fn page_count(&self) -> Pgno {
        self.page_count
    }

    /// sqlite3BtreeOpen's unlocked file-header read (btree.c:2716–2767).
    /// Signature and page contents are validated later by lockBtree.
    pub fn read_btree_header_at_open(&mut self) -> Result<()> {
        let mut bytes = [0u8; DB_HEADER_SIZE];
        if let Some(file) = self.file.as_deref() {
            Self::read_database_bytes(file, &mut bytes, 0)?;
        }
        let size = (u32::from(bytes[16]) << 8) | (u32::from(bytes[17]) << 16);
        if DatabaseHeader::is_valid_page_size(size) {
            if size != self.header.page_size {
                self.bump_data_version();
                self.header.page_size = size;
                self.pcache_reset();
                self.pcache_sync_page_size();
            }
            self.header.reserved_bytes = bytes[20];
            self.page_size_fixed = true;
            self.header.largest_root_btree_page = u32::from_be_bytes(bytes[52..56].try_into().unwrap());
            self.header.incremental_vacuum_mode = u32::from_be_bytes(bytes[64..68].try_into().unwrap());
            self.configured_auto_vacuum = AutoVacuumMode::from_header(&self.header);
        }
        Ok(())
    }

    /// PRAGMA page_size's prepare-time sqlite3BtreeSetPageSize call, without a schema read.
    /// A fixed Btree ignores requests; nextPagesize belongs to the connection instead.
    pub fn set_pragma_page_size(&mut self, size: i32) -> Result<()> {
        let Ok(mut size) = u32::try_from(size) else { return Ok(()); };
        if self.page_size_fixed || !DatabaseHeader::is_valid_page_size(size) { return Ok(()); }
        // sqlite3PagerSetPagesize() changes the size only while no page is referenced
        // (sqlite3PcacheRefCount()==0): a b-tree transaction holds page 1
        if self.state != TransactionState::Open { return Ok(()); }
        if size == 512 && self.header.reserved_bytes > 32 { size = 1024; }
        if size != self.header.page_size {
            // pager.c:3912 (`sqlite3PagerSetPagesize`): allocate new `pTmpSpace` BEFORE
            // modifying `pageSize` or freeing the existing buffer; on OOM return
            // `SQLITE_NOMEM` leaving the pager untouched (`shared_err-9`).
            let guard = Self::charge_pager_tmp(size)?;
            self.notify_backup_restart();
            self.bump_data_version();
            self.header.page_size = size;
            self.pcache_reset();
            self.pcache_sync_page_size_with(Some(guard));
        }
        Ok(())
    }

    /// `sqlite3BtreeSetPageSize` -> `sqlite3PagerSetPagesize` (pager.c:3850): no I/O in the OPEN
    /// state (`eState>PAGER_OPEN` guards the file-size query, pager.c:3872). Whether the page
    /// size is fixed is decided where C decides it: `sqlite3BtreeOpen` (BTS_PAGESIZE_FIXED from
    /// the unlocked header read, `read_btree_header_at_open`) and `lockBtree` (page 1 read).
    /// Sets the page size before the database is initialized (`PRAGMA page_size = N`), or records
    /// `next_page_size` for a subsequent `VACUUM` when the database already has fixed pages or WAL.
    pub fn set_page_size(&mut self, new_size: u32) -> Result<()> {
        self.ensure_not_closed()?;
        DatabaseHeader::validate_page_size(new_size)?;
        if !self.page_size_fixed && self.page_count == 0 && !self.is_wal_mode() {
            if self.header.page_size != new_size {
                // sqlite3PagerSetPagesize: "pNew = (char *)sqlite3PageMalloc(pageSize+8); if( !pNew
                // ) rc = SQLITE_NOMEM_BKPT;" comes first: on failure nothing has changed
                let guard = Self::charge_pager_tmp(new_size)?;
                self.notify_backup_restart();
                // `sqlite3PagerSetPagesize` → `pager_reset()` + `sqlite3PcacheSetPageSize`.
                self.bump_data_version();
                self.header.page_size = new_size;
                self.pcache_reset();
                // pager.c:sqlite3PagerSetPagesize: "sqlite3PcacheSetPageSize(pPager->pPCache, pageSize)"
                // happens here, not at the next fetch.
                self.pcache_sync_page_size_with(Some(guard));
            }
            self.next_page_size = Some(new_size);
        } else {
            self.next_page_size = Some(new_size);
        }
        Ok(())
    }

    /// Sets the reserved bytes per page before Page 1 is initialized (`sqlite3BtreeSetPageSize`,
    /// `sqlite/src/btree.c:3103-3134`).
    pub fn set_reserved_bytes(&mut self, reserved: u8) -> Result<()> {
        self.ensure_not_closed()?;
        if self.header.page_size.saturating_sub(u32::from(reserved)) < 480 {
            return Err(SqliteError::misuse(
                "usable page size must be at least 480 bytes",
            ));
        }
        if !self.page_size_fixed && self.page_count == 0 {
            self.header.reserved_bytes = reserved;
        }
        Ok(())
    }

    /// `lockBtree` (btree.c:3322): the b-tree layer's reference on page 1; a failure
    /// (NOMEM, I/O) ends the read transaction and is returned.
    fn lock_btree_page1(&mut self) -> Result<()> {
        if !self.page1_ref && !self.header_probe {
            match self.pager_get(1, false) {
                Ok(_) => self.page1_ref = true,
                Err(e) => {
                    self.set_state(TransactionState::Open);
                    return Err(e);
                }
            }
        }
        Ok(())
    }

    /// Starts a read transaction (`SHARED` lock + two-phase WAL discovery + hot-journal recovery
    /// + authoritative 100-byte header validation).
    pub fn begin_read(&mut self) -> Result<()> {

        self.ensure_open_for_lock_recovery()?;
        if self.state != TransactionState::Open {
            return Ok(());
        }
        if self.temp_journal_replay_pending {
            // pager.c:5447 `rc = pager_playback(pPager, !pPager->tempFile)`; a failure leaves the
            // journal open for the next attempt (pager_unlock, pager.c:1970-1978)
            self.temp_journal_replay_pending = false;
            self.state = TransactionState::Write;
            if let Err(error) = self.rollback_inner(false, None) {
                self.latch_pager_error(&error);
                self.state = TransactionState::Read;
                self.release_transient();
                self.release_page1();
                if self.pager_error.is_some() {
                    self.pager_error = None;
                    self.temp_journal_replay_pending = self.journal_file.is_some();
                }
                self.set_state(TransactionState::Open);
                return Err(error);
            }
        }
        // lockBtree (btree.c:3451–3454) refreshes BtShared's live flags from
        // page 1, including a page already cached in a memory or temporary DB.
        if self.page_count > 0
            && (self.is_memdb_backing
                || (self.db_kind == DatabaseKind::PrivateTemporary && self.file.is_none()))
        {
            self.configured_auto_vacuum = AutoVacuumMode::from_header(&self.header);
        }
        // (a memory database whose page 1 is not read yet but has content, the image
        // `sqlite3_deserialize` installed, reads its header like a file does below)
        if self.is_memdb_backing
            && self.wal.is_none()
            && (self.header_loaded
                || self.file.as_ref().is_none_or(|f| f.file_size().unwrap_or(0) == 0))
        {
            self.lock_db_file(LockLevel::Shared)?;
            self.header_loaded = true;
            self.set_state_page1(TransactionState::Read, false);
            return self.lock_btree_page1();
        }
        if self.db_kind == DatabaseKind::PrivateTemporary && self.file.is_none() {
            self.header_loaded = true;
            self.set_state_page1(TransactionState::Read, false);
            return self.lock_btree_page1();
        }

        let had_wal_before = self.wal.is_some();
        // Only the no-WAL-yet failure path below consults the prior `.db` lock level, so skip
        // the query (a mutex round trip in the VFS) once a WAL is attached.
        let prev_lock = if had_wal_before {
            LockLevel::NoLock
        } else {
            self.file
                .as_ref()
                .map_or(LockLevel::NoLock, |f| f.lock_level())
        };

        loop {
            if let Err(error) = self.lock_db_file(LockLevel::Shared) {
                if self.vacuum_lock_error.is_some() && self.error_lock_unknown {
                    let _ = self.unlock_db_file(LockLevel::NoLock);
                }
                return Err(error);
            }
            // Changing locking_mode during prepare does not release the reader
            // already retained by exclusive mode (C remains PAGER_READER).
            let retained_reader = self.reader_snapshot_held;
            let mut snapshot_established = false;
            let mut retry_page_size = false;
            if let Err(e) = self.begin_read_under_shared_lock(
                retained_reader,
                &mut snapshot_established,
                &mut retry_page_size,
            ) {
                if self.vacuum_lock_error.is_some() && self.error_lock_unknown && self.pager_error.is_none() {
                    let _ = self.unlock_db_file(LockLevel::NoLock);
                    return Err(e);
                }
                if self.uses_transaction_end_for_hot_recovery() && self.pager_error.is_some() {
                    // Hot recovery already latched the error. Let pager_unlock's
                    // equivalent release the database lock once.
                    self.end_error_transaction(false);
                    return Err(e);
                }
                if !snapshot_established { self.reader_snapshot_held = false; }
                self.set_state(TransactionState::Open);
                if snapshot_established {
                    // SharedLock succeeded before lockBtree fetched/validated page
                    // 1. EXCLUSIVE retains even a newly acquired reader here.
                    if let Some(ref mut wal) = self.wal {
                        let _ = wal.end_read_transaction();
                    }
                    // (pager_unlock in WAL mode only ends the read transaction: the database lock
                    // stays, so no other connection can take EXCLUSIVE and delete the WAL file
                    // while this one has it open)
                    if self.locking_mode == LockingMode::Normal && self.wal.is_none() {
                        if self.uses_persistent_rollback_journal() {
                            let _ = self.close_journal_before_unlock();
                        }
                        let _ = self.unlock_db_file(LockLevel::NoLock);
                    }
                } else if had_wal_before {
                    if let Some(ref mut wal) = self.wal {
                        let _ = wal.end_read_transaction();
                    }
                } else {
                    if let Some(wal) = self.wal.take() {
                        wal.abort_open();
                        self.journal_mode = JournalMode::Delete;
                    }
                    if self.locking_mode == LockingMode::Normal && self.uses_persistent_rollback_journal() {
                        let _ = self.close_journal_before_unlock();
                    }
                    if self.locking_mode == LockingMode::Normal || prev_lock == LockLevel::NoLock {
                        let _ = self.unlock_db_file(LockLevel::NoLock);
                    }
                }
                return Err(e);
            }
            if retry_page_size {
                // btree.c:3400-3425 (`lockBtree`): unref page 1 unlocks back to NO_LOCK /
                // PAGER_OPEN in normal locking mode before retrying sqlite3PagerSharedLock.
                self.unlock_db_file(LockLevel::NoLock)?;
                self.reader_snapshot_held = false;
                continue;
            }
            break;
        }
        self.sql_journal_mode_after_busy = None;
        // lockBtree (btree.c:3322–3323): a failed page 1 acquisition
        // must abort the read instead of being reduced to page1_ref=false.
        self.state = TransactionState::Read;
        self.reader_snapshot_held = true;
        if !self.page1_ref && !self.header_probe {
            match self.pager_get(1, false) {
                Ok(_) => self.page1_ref = true,
                Err(error) => {
                    // SharedLock succeeded: end the read snapshot without
                    // treating its WAL as a failed open.
                    let _ = self.finish_tx_to_read_or_open(false);
                    return Err(error);
                }
            }
        }
        self.vacuum_lock_error = None;
        Ok(())
    }

    // pager.c:5452–5488: warm rollback readers compare only these
    // sixteen bytes. Reading the complete header can fail in regions C
    // never touches during its file-version check.
    fn refresh_rollback_read_version(&mut self, retained_reader: bool) -> Result<bool> {
        if retained_reader || self.uses_temp_file_semantics() || !self.has_held_shared_lock {
            return Ok(false);
        }
        let mut version = [0u8; 16];
        match self.db_file()?.read_at(&mut version, 24) {
            Ok(16) => {}
            Ok(_) => version.fill(0),
            Err(e) if e.extended_code == extended::SQLITE_IOERR_SHORT_READ => version.fill(0),
            Err(e) => return Err(e),
        }
        if version == self.db_file_vers {
            return Ok(false);
        }
        self.notify_backup_restart();
        self.bump_data_version();
        self.pcache_reset();
        self.invalidate_mapping();
        Ok(true)
    }

    // lockBtree uses the logical count in a current Page 1, bounded by
    // the pager's readable extent (which may come from the WAL commit).
    fn wal_logical_page_count(header: &DatabaseHeader, extent: Pgno, writable_schema: bool) -> Result<Pgno> {
        let logical = header.database_size_pages;
        if logical == 0 || header.change_counter != header.version_valid_for {
            return Ok(extent.max(1));
        }
        if extent > 0 && logical > extent {
            if writable_schema {
                return Ok(extent);
            }
            return Err(SqliteError::corrupt_bkpt("database header page count exceeds file size"));
        }
        Ok(logical)
    }

    fn begin_read_under_shared_lock(
        &mut self,
        retained_reader: bool,
        snapshot_established: &mut bool,
        retry_page_size: &mut bool,
    ) -> Result<()> {
        if (self.is_memdb_backing && self.header_loaded && self.wal.is_none())
            || (self.db_kind == DatabaseKind::PrivateTemporary && self.file.is_none())
        {
            self.header_loaded = true;
            return Ok(());
        }
        if self.is_memdb_backing {
            let mem_len = self.file.as_ref().map_or(0, |f| f.file_size().unwrap_or(0));
            if mem_len == 0 {
                self.header_loaded = true;
                return Ok(());
            }
        }

        // sqlite3PagerSharedLock resolves the rollback journal and checks the
        // file version before discovering an existing WAL. A hot journal can
        // restore or truncate the database that the WAL would otherwise use.
        let (recovered, version_changed) = if self.wal.is_none() {
            let recover = !retained_reader
                && (self.vacuum_lock_error.is_some() || (!self.immutable && !self.is_memdb_backing));
            let recovered = recover && self.recover_hot_journal_under_shared_lock()?;
            (recovered, self.refresh_rollback_read_version(retained_reader)?)
        } else {
            (false, false)
        };

        // C treats immutable URI files as temp-file readers in both
        // SharedLock and sqlite3PagerOpenWal, so neither pass attaches WAL.
        let discover_wal = !self.suppress_auto_wal && !self.immutable_uri;
        // Pass 1 (`pagerOpenWalIfPresent`, `pager.c:3393-3421`):
        // Check `<db>-wal` under the database's `SHARED` lock before Page 1.
        // pager.c:5357 and 5504-5508: pagerOpenWalIfPresent runs only inside the
        // "!pagerUseWal && eState==PAGER_OPEN" block, so a retained (exclusive-mode)
        // PAGER_READER never looks for the -wal file again.
        if self.wal.is_none()
            && self.db_kind == DatabaseKind::NamedDisk
            && !self.immutable_uri
            && !retained_reader
            && (discover_wal || self.locking_mode == LockingMode::Exclusive)
        {
            let wpath = self.wal_path.clone().expect("NamedDisk has wal_path");
            if self.vfs.exists(&wpath)? {
                if discover_wal {
                    let db_bytes = self.db_file()?.file_size()?;
                    if db_bytes == 0 {
                        if !self.immutable && !self.readonly {
                            self.vfs.delete(&wpath, false)?;
                        }
                    } else {
                        self.open_wal_under_shared_lock()?;
                    }
                }
            } else if discover_wal && self.sql_journal_mode_after_busy == Some(JournalMode::Wal) {
                // pagerOpenWalIfPresent resets WAL mode to DELETE when there is no WAL file.
                self.journal_mode = JournalMode::Delete;
            }
        }

        if self.wal.is_none() {
            let cached_header = !self.reset_database
                && !recovered && !version_changed && self.header_loaded && self.page_size_fixed
                && self.cache.slot_of(1).is_some()
                && (!discover_wal
                    || (!self.header.is_wal() && self.journal_mode != JournalMode::Wal));
            if cached_header && (retained_reader || self.uses_temp_file_semantics()) {
                self.has_held_shared_lock = true;
                // lockBtree, btree.c:3451–3454, refreshes live auto-vacuum
                // flags even when page 1 remains cached and unchanged.
                self.configured_auto_vacuum = AutoVacuumMode::from_header(&self.header);
                return Ok(());
            }
            let file_len = if retained_reader {
                // An EXCLUSIVE reader keeps SharedLock's existing Pager.dbSize.
                u64::from(self.db_size) * u64::from(self.header.page_size)
            } else { self.db_file()?.file_size()? };
            self.db_size = file_len
                .div_ceil(u64::from(self.header.page_size))
                .min(u64::from(u32::MAX)) as Pgno;
            self.raise_mx_pgno(self.db_size); // pagerPagecount, pager.c:3391
            self.has_held_shared_lock = true;
            self.reader_snapshot_held = true;
            *snapshot_established = true;
            // SharedLock still calls pagerPagecount for a newly acquired
            // normal reader. Keep its xFileSize failure even on a cache hit.
            if cached_header && file_len / u64::from(self.header.page_size) == u64::from(self.page_count) {
                self.configured_auto_vacuum = AutoVacuumMode::from_header(&self.header);
                return Ok(());
            }
            if self.reset_database && !(discover_wal && self.journal_mode == JournalMode::Wal) {
                // lockBtree: "if( (pBt->db->flags & SQLITE_ResetDatabase)!=0 ) nPage = 0;" -
                // page 1 is not checked and the database reads as empty; the page size stays
                // that of BtShared.
                self.pcache_reset();
                let mut hdr = DatabaseHeader::new_with_page_size(self.header.page_size);
                hdr.reserved_bytes = self.header.reserved_bytes;
                self.adopt_loaded_header(hdr);
                self.page_count = 0;
                self.page_size_fixed = false;
                self.header_loaded = true;
                return Ok(());
            }
            if file_len == 0 {
                if discover_wal && self.journal_mode == JournalMode::Wal {
                    self.open_wal_under_shared_lock()?;
                } else {
                    if recovered || self.page_count != 0 {
                        self.pcache_reset();
                        self.page_count = 0;
                        self.header.database_size_pages = 0;
                        self.header.change_counter = 0;
                        self.header.schema_cookie = 0;
                        self.page_size_fixed = false;
                    }
                    self.header_loaded = true;
                    return Ok(());
                }
            } else {
                let (hdr_bytes, mut disk_hdr) = loop {
                    let bytes = if self.header_probe {
                        let mut bytes = [0u8; DB_HEADER_SIZE];
                        Self::read_database_bytes(self.db_file()?, &mut bytes, 0)?;
                        bytes
                    } else { self.read_cached_page1_header()? };
                    let parsed = match DatabaseHeader::parse(&bytes) {
                        Ok(parsed) => parsed,
                        Err(error) => {
                            self.header_loaded = false;
                            return Err(error);
                        }
                    };
                    if parsed.page_size != self.header.page_size {
                        // lockBtree (btree.c:3400-3425): releases page 1 (which unlocks back to
                        // NO_LOCK / PAGER_OPEN in normal locking mode), changes page_size, and
                        // retries sqlite3PagerSharedLock + page 1 fetch at the actual size.
                        self.header.page_size = parsed.page_size;
                        self.header.reserved_bytes = parsed.reserved_bytes;
                        self.bump_data_version();
                        self.pcache_sync_page_size();
                        if !self.header_probe
                            && self.locking_mode == LockingMode::Normal
                            && !self.uses_temp_file_semantics()
                            && !self.is_memdb_backing
                        {
                            *retry_page_size = true;
                            return Ok(());
                        }
                        let bytes = self.db_file()?.file_size()?;
                        self.db_size = bytes
                            .div_ceil(u64::from(parsed.page_size))
                            .min(u64::from(u32::MAX)) as Pgno;
                        continue;
                    }
                    break (bytes, parsed);
                };
                if disk_hdr.forces_readonly() {
                    if !self.readonly {
                        self.header_readonly = true;
                    }
                    self.readonly = true;
                }

                // Pass 2 (`lockBtree`, `btree.c:3371-3386`):
                // If `.db` Page 1 has `read_version == 2` (or `journal_mode == Wal`), attach WAL,
                // discard pre-WAL Page 1, and re-read Page 1 under the WAL snapshot below!
                if self.immutable_uri && disk_hdr.is_wal() {
                    self.apply_default_wal_synchronous_if_unset();
                }
                if discover_wal
                    && self.db_kind == DatabaseKind::NamedDisk
                    && (disk_hdr.is_wal() || self.journal_mode == JournalMode::Wal)
                {
                    self.open_wal_under_shared_lock()?;
                } else if discover_wal
                    && disk_hdr.is_wal()
                    && !self.immutable
                    && (self.is_memdb_backing || self.mem_vfs)
                {
                    // lockBtree (btree.c:3371-3375): a header whose read version is 2 calls
                    // sqlite3PagerOpenWal(), which fails with SQLITE_CANTOPEN (pager.c:7754,
                    // sqlite3PagerWalSupported) on a pager whose VFS has no shared memory
                    // (memdb) unless the locking mode is exclusive (memdb1-810/820).
                    self.open_wal_under_shared_lock()?;
                } else {
                    let ps = u64::from(disk_hdr.page_size);
                    let file_pages_u64 = file_len.div_ceil(ps);
                    // lockBtree (btree.c:3445; trunk 0294463): reject databases exceeding SQLITE_MAX_PGNO.
                    if file_pages_u64 > u64::from(SQLITE_MAX_PGNO) {
                        return Err(SqliteError::corrupt_bkpt(
                            "database file exceeds SQLITE_MAX_PGNO",
                        ));
                    }
                    let file_pages = file_pages_u64 as Pgno;

                    // Per btree.c:3330 & 3435-3442: if header page count is 0 or change_counter != version_valid_for
                    // (e.g. modified by pre-3.7.0 SQLite), fall back to physical file size in pages;
                    // if header page count exceeds physical file pages and `writable_schema` is enabled,
                    // clamp to `file_pages`.
                    let effective_pages = if disk_hdr.database_size_pages == 0
                        || disk_hdr.change_counter != disk_hdr.version_valid_for
                    {
                        file_pages.max(1)
                    } else if disk_hdr.database_size_pages > file_pages && file_pages > 0 {
                        if self.writable_schema {
                            file_pages
                        } else {
                            return Err(SqliteError::corrupt_bkpt(
                                "database header page count exceeds file size",
                            ));
                        }
                    } else {
                        disk_hdr.database_size_pages
                    };
                    disk_hdr.database_size_pages = effective_pages;

                    // SharedLock already invalidates the snapshot on a version
                    // change or hot-journal recovery. Header metadata alone is
                    // not a second reason to discard its freshly fetched page.
                    self.configured_auto_vacuum = AutoVacuumMode::from_header(&disk_hdr);
                    // `sqlite3PagerSharedLock` reads bytes 24..39 of the file into `dbFileVers`.
                    self.db_file_vers_cc = disk_hdr.change_counter;
                    self.db_file_vers.copy_from_slice(&hdr_bytes[24..40]);
                    self.adopt_loaded_header(disk_hdr);
                    self.page_count = effective_pages;
                    self.page_size_fixed = true;
                    self.header_loaded = true;
                    return Ok(());
                }
            }
        }

        // Active WAL path (`pagerBeginReadTransaction` + `pagerPagecount` + Page 1 read under WAL snapshot).
        // Only clear an existing read lock — a pre-acquired `WAL_WRITE_LOCK` (from
        // `sqlite3WalWriteLock` under `SQLITE_ENABLE_SETLK_TIMEOUT`) must stay held across `begin_read`.
        if self.wal.as_ref().unwrap().holds_read_lock() {
            self.wal.as_mut().unwrap().end_read_transaction()?;
        }
        let changed = {
            let db_f = self
                .file
                .as_deref()
                .ok_or_else(|| SqliteError::misuse("NamedDisk database missing file"))?;
            self.wal.as_mut().unwrap().begin_read_transaction(db_f)
        };
        let changed = match changed {
            Ok(changed) => changed,
            Err(e) => {
                // pagerBeginReadTransaction (pager.c:3338-3342): "if( rc!=SQLITE_OK || changed )
                // pager_reset()": the WAL header a failed attempt already adopted makes the
                // cache stale whatever the error (ticket 313723c356)
                self.pcache_reset();
                self.invalidate_mapping();
                return Err(e);
            }
        };
        self.has_held_shared_lock = true;
        if self.wal.as_ref().unwrap().is_readonly() {
            self.readonly = true;
        }
        let header_was_loaded = self.header_loaded;
        if changed || !self.header_loaded {
            if self.header_loaded && changed {
                self.notify_backup_restart();
            }
            self.pcache_reset();
        }
        if changed {
            self.invalidate_mapping();
            // Page 1 is reloaded from the new snapshot (`readDbPage` refreshes `dbFileVers`).
            self.dv_wal_page1_written = false;
            // `pagerBeginReadTransaction`: `sqlite3WalBeginReadTransaction` reported a wal-index
            // header other than the one this connection last used → `pager_reset()`. As in C
            // this includes the first snapshot taken through a newly opened WAL.
            self.bump_data_version();
        }

        let previous_extent = self.db_size;
        let wal_pages = self.wal.as_ref().unwrap().db_size();
        if wal_pages > 0 {
            self.db_size = wal_pages;
            self.raise_mx_pgno(wal_pages); // pagerPagecount, pager.c:3391
        }
        if !changed
            && !self.reset_database
            && self.header_loaded
            && self.page_size_fixed
            && wal_pages > 0
            && previous_extent == wal_pages
        {
            return Ok(());
        }
        // pagerPagecount (pager.c:3199-3236): "nPage = sqlite3WalDbsize(pPager->pWal);
        // if( nPage==0 && ALWAYS(isOpen(pPager->fd)) ) sqlite3OsFileSize": the file is only
        // measured when the WAL snapshot has no database size
        let file_len = if wal_pages == 0 { self.db_file()?.file_size()? } else { 0 };
        if wal_pages == 0 {
            self.db_size = file_len
                .div_ceil(u64::from(self.header.page_size))
                .min(u64::from(u32::MAX)) as Pgno;
            self.raise_mx_pgno(self.db_size); // pagerPagecount, pager.c:3391
        }
        self.reader_snapshot_held = true;
        *snapshot_established = true;
        if wal_pages == 0 && file_len == 0 {
            if self.page_count != 0 {
                self.pcache_reset();
                self.page_count = 0;
                self.header.database_size_pages = 0;
                self.header.change_counter = 0;
                self.header.schema_cookie = 0;
                self.page_size_fixed = false;
            }
            self.header_loaded = true;
            return Ok(());
        }

        if self.reset_database {
            // lockBtree: "nPage = 0" (SQLITE_ResetDatabase): page 1 of the snapshot is not
            // checked and the database reads as empty.
            self.pcache_reset();
            let mut hdr = DatabaseHeader::new_with_page_size(self.header.page_size);
            hdr.reserved_bytes = self.header.reserved_bytes;
            hdr.write_version = 2;
            hdr.read_version = 2;
            self.adopt_loaded_header(hdr);
            self.page_count = 0;
            self.page_size_fixed = false;
            self.header_loaded = true;
            return Ok(());
        }

        if wal_pages == 0 && file_len < DB_HEADER_SIZE as u64 {
            return Err(SqliteError::new(
                ErrorCode::NotADb,
                "file is not a database",
            ));
        }
        // lockBtree (btree.c:3322) reads page 1 with `sqlite3PagerGet(pBt->pPager, 1, &pPage1, 0)`:
        // one page read (WAL frame or database page), no separate 100-byte header read
        let hdr_bytes = self.read_cached_page1_header()?;

        let mut snap_hdr = DatabaseHeader::parse(&hdr_bytes)?;
        if snap_hdr.forces_readonly() {
            if !self.readonly {
                self.header_readonly = true;
            }
            self.readonly = true;
        }

        let extent_u64 = if wal_pages > 0 {
            u64::from(wal_pages)
        } else {
            file_len.div_ceil(u64::from(snap_hdr.page_size))
        };
        // lockBtree (btree.c:3445; trunk 0294463): reject databases exceeding SQLITE_MAX_PGNO.
        if extent_u64 > u64::from(SQLITE_MAX_PGNO) {
            return Err(SqliteError::corrupt_bkpt(
                "database file exceeds SQLITE_MAX_PGNO",
            ));
        }
        let extent = extent_u64 as Pgno;
        let effective_pages = Self::wal_logical_page_count(&snap_hdr, extent, self.writable_schema)?;
        snap_hdr.database_size_pages = effective_pages;

        let invalidate_cache = changed
            || !self.header_loaded
            || !self.page_size_fixed
            || snap_hdr.page_size != self.header.page_size
            || snap_hdr.change_counter != self.header.change_counter
            || snap_hdr.schema_cookie != self.header.schema_cookie
            || effective_pages != self.page_count;
        if invalidate_cache {
            if self.header_loaded {
                self.notify_backup_restart();
            }
            // (`changed || !header_loaded` reset the cache above: page 1 was read afterwards)
            if !(changed || !header_was_loaded) {
                self.pcache_reset();
            }
        }
        if snap_hdr.page_size != self.header.page_size {
            // `lockBtree` → `sqlite3PagerSetPagesize` → `pager_reset()`: page 1 was read with
            // the old page size, so it leaves the cache (btree.c:3340-3360, "releasePage(pPage1)").
            self.pcache_reset();
            self.bump_data_version();
        }

        self.configured_auto_vacuum = AutoVacuumMode::from_header(&snap_hdr);
        if invalidate_cache {
            // `readDbPage(1)`: page 1 is (re-)read from the WAL snapshot or the database file
            // only when it is not cached; a cached page 1 keeps the older `dbFileVers`.
            self.db_file_vers_cc = snap_hdr.change_counter;
            self.db_file_vers.copy_from_slice(&hdr_bytes[24..40]);
        }
        self.adopt_loaded_header(snap_hdr);
        self.page_count = effective_pages;
        self.page_size_fixed = true;
        self.header_loaded = true;
        Ok(())
    }

    /// Starts or upgrades to a write transaction (`RESERVED` lock in rollback mode; `WAL_WRITE_LOCK`
    /// in WAL mode).
    pub fn begin_write(&mut self) -> Result<()> {
        self.begin_write_internal(LockLevel::Reserved, 0)
    }

    /// Starts or upgrades to a write transaction, opening `savepoint_depth` anonymous sub-savepoint
    /// slots *before* initializing Page 1 of an empty database so `ROLLBACK TO` can revert to 0 pages.
    pub fn begin_write_with_savepoint_depth(&mut self, savepoint_depth: usize) -> Result<()> {
        self.begin_write_internal(LockLevel::Reserved, savepoint_depth)
    }

    /// Starts or upgrades to an exclusive write transaction (`BEGIN EXCLUSIVE`: acquires `EXCLUSIVE` lock immediately).
    pub fn begin_exclusive(&mut self) -> Result<()> {
        self.begin_write_internal(LockLevel::Exclusive, 0)
    }

    /// Starts or upgrades to an exclusive write transaction with `savepoint_depth` initial sub-savepoints.
    pub fn begin_exclusive_with_savepoint_depth(&mut self, savepoint_depth: usize) -> Result<()> {
        self.begin_write_internal(LockLevel::Exclusive, savepoint_depth)
    }

    /// `releaseAllSavepoints` (pager.c:1850-1865): "if( !pPager->exclusiveMode ||
    /// sqlite3JournalIsInMemory(pPager->sjfd) ) sqlite3OsClose(pPager->sjfd)", `nSubRec = 0`.
    fn release_all_savepoints(&mut self) {
        self.subsavepoints.clear();
        if self.locking_mode != LockingMode::Exclusive
            || self.sjfd.as_ref().is_some_and(memjournal::MemJournal::is_in_memory)
        {
            if let Some(mut sjfd) = self.sjfd.take() {
                let _ = sqliters_vfs::VfsFile::close(&mut sjfd);
            }
        }
        self.n_sub_rec = 0;
    }

    /// `sqlite3PagerBegin(.., subjInMemory)` (pager.c:6013-6018): `sqlite3TempInMemory(db)`.
    pub fn set_subj_in_memory(&mut self, on: bool) {
        self.subj_in_memory = on;
    }

    /// `openSubJournal` + the write of `subjournalPage` (pager.c:4601-4655): record number
    /// `rec` is the page number (4 bytes, big-endian) and the page, at `rec*(4+pageSize)`.
    /// The sub-journal is kept in memory until `nStmtSpill` bytes (`-1`: never leaves memory,
    /// for `journal_mode=memory` and `subjInMemory`).
    fn subjournal_write(&mut self, pgno: Pgno, slot: u32, rec: u32) -> Result<()> {
        if self.journal_mode == JournalMode::Off {
            return Ok(());
        }
        if self.sjfd.is_none() {
            let mut n_stmt_spill = memjournal::stmt_spill();
            if self.journal_mode == JournalMode::Memory || self.subj_in_memory {
                n_stmt_spill = -1;
            }
            self.sjfd = Some(memjournal::journal_open_handle(
                &self.vfs,
                None,
                OpenFlags::SUBJOURNAL
                    | OpenFlags::READWRITE
                    | OpenFlags::CREATE
                    | OpenFlags::EXCLUSIVE
                    | OpenFlags::DELETEONCLOSE,
                n_stmt_spill,
            )?);
        }
        let ps = u64::from(self.header.page_size);
        let offset = u64::from(rec) * (4 + ps);
        let sjfd = self.sjfd.as_ref().expect("opened above");
        // "write32bits(pPager->sjfd, offset, pPg->pgno)"
        sjfd.write_at(&pgno.to_be_bytes(), offset)?;
        sjfd.write_at(self.cache.entry_data(slot), offset + 4)
    }

    fn abort_write_upgrade(&mut self, acquired_read_here: bool) {
        self.release_all_savepoints();
        if self.use_wal() {
            if let Some(ref mut wal) = self.wal {
                let _ = wal.end_write_transaction();
                if acquired_read_here {
                    let _ = wal.end_read_transaction();
                }
            }
            if acquired_read_here {
                self.set_state(TransactionState::Open);
            } else {
                self.set_state(TransactionState::Read);
            }
            return;
        }

        if acquired_read_here {
            if self.locking_mode == LockingMode::Normal {
                let _ = self.unlock_db_file(LockLevel::NoLock);
            }
            self.set_state(TransactionState::Open);
        } else {
            if self.locking_mode == LockingMode::Normal {
                let _ = self.unlock_db_file(LockLevel::Shared);
            }
            self.set_state(TransactionState::Read);
        }
    }

    fn begin_write_internal(
        &mut self,
        target_lock: LockLevel,
        savepoint_depth: usize,
    ) -> Result<()> {
        self.ensure_open_for_lock_recovery()?;
        // sqlite3BtreeBeginTrans: "if( (p->db->flags & SQLITE_ResetDatabase) &&
        // sqlite3PagerIsreadonly(pPager)==0 ) pBt->btsFlags &= ~BTS_READ_ONLY;"
        if self.reset_database && self.header_readonly {
            self.header_readonly = false;
            self.readonly = false;
        }
        if self.readonly {
            return Err(SqliteError::readonly(
                "attempt to write a readonly database",
            ));
        }

        if self.state == TransactionState::Write {
            if !self.use_wal() && target_lock >= LockLevel::Exclusive && !self.is_memdb_backing {
                self.lock_db_file(LockLevel::Exclusive)?;
            }
            self.ensure_subsavepoints(savepoint_depth)?;
            if self.page_count == 0 {
                self.ensure_journal_started()?;
                self.initialize_empty_database()?;
            }
            return Ok(());
        }

        let acquired_read_here = self.state == TransactionState::Open;

        // sqlite3BtreeBeginTrans (`btree.c:3714-3720`) + sqlite3PagerWalWriteLock (`pager.c:7852`):
        // when transitioning directly from Open -> Write in WAL normal mode, attempt to acquire
        // WAL_WRITE_LOCK with blocking timeout BEFORE opening the read snapshot.
        #[cfg(feature = "setlk-timeout")]
        if acquired_read_here
            && self.use_wal()
            && self.locking_mode != LockingMode::Exclusive
            && let (Some(wal), Some(file)) = (self.wal.as_mut(), self.file.as_deref())
        {
            wal.write_lock(file, true)?;
        }

        if acquired_read_here
            && let Err(e) = self.begin_read()
        {
            #[cfg(feature = "setlk-timeout")]
            if self.use_wal()
                && let (Some(wal), Some(file)) = (self.wal.as_mut(), self.file.as_deref())
            {
                let _ = wal.write_lock(file, false);
            }
            return Err(e);
        }

        // Re-check `self.readonly` after `begin_read` (e.g. `write_version > 2` or read-only WAL/SHM)!
        if self.readonly {
            self.abort_write_upgrade(acquired_read_here);
            return Err(SqliteError::readonly(
                "attempt to write a readonly database",
            ));
        }

        if self.use_wal() {
            // In `locking_mode = EXCLUSIVE`, acquire `.db` `EXCLUSIVE` lock and transition WAL to
            // `WalExclusiveMode::Exclusive` if currently in `Normal` (`pager.c:5998-6004`).
            if self.locking_mode == LockingMode::Exclusive
                && self.wal.as_mut().unwrap().exclusive_mode_transition(-1)?
            {
                if let Err(e) = self.acquire_exclusive_lock_or_restore() {
                    self.abort_write_upgrade(acquired_read_here);
                    return Err(e);
                }
                if let Err(e) = self.wal.as_mut().unwrap().exclusive_mode_transition(1) {
                    self.abort_write_upgrade(acquired_read_here);
                    return Err(e);
                }
            }

            let write = self
                .wal
                .as_mut()
                .unwrap()
                .begin_write_transaction_with_file(self.file.as_deref());
            if let Err(e) = write {
                self.abort_write_upgrade(acquired_read_here);
                // A failed upgrade of the read acquired for this begin can be retried from
                // a fresh snapshot. An already active reader still reports BUSY_SNAPSHOT.
                if acquired_read_here && e.extended_code == extended::SQLITE_BUSY_SNAPSHOT {
                    return Err(SqliteError::new(ErrorCode::Busy, ErrorCode::Busy.as_str()));
                }
                return Err(e);
            }
        } else {
            let lock_res = if target_lock >= LockLevel::Exclusive {
                self.lock_db_file(LockLevel::Reserved)
                    .and_then(|()| self.lock_db_file(LockLevel::Exclusive))
            } else {
                self.lock_db_file(LockLevel::Reserved)
            };
            if let Err(e) = lock_res {
                self.abort_write_upgrade(acquired_read_here);
                return Err(e);
            }
        }

        self.tx_orig_page_count = self.page_count;
        // (pager.c:6065-6066 dbOrigSize = dbSize; SharedLock's pagerPagecount set dbSize from the
        // file, which a SQLITE_FCNTL_CHUNK_SIZE file keeps larger than the image)
        self.tx_orig_db_size = if self.db_size == 0 { self.page_count } else { self.db_size };
        // "pPager->dbFileSize = pPager->dbSize;" (pager.c:6063)
        self.db_file_size = self.page_count;
        self.tx_orig_header = self.header.clone();
        self.tx_orig_auto_vacuum = self.configured_auto_vacuum;
        self.tx_journaled = Bitvec::new(self.page_count.max(64));
        self.journal_records_written = 0;
        self.journal_off = 0;
        self.journal_hdr = 0;
        self.db_size = self.page_count;
        self.db_hint_size = self.db_size;
        self.image_truncated = false;
        self.page1_raw = None;
        self.journal_sector_size = self.effective_sector_size();
        self.journal_started_in_tx = false;
        self.cache_modified = false;
        self.change_counter_bumped = false;
        self.db_file_modified = false;
        self.set_super = false;
        self.commit_phase_one_done = false;
        self.pending_byte_copy = None;
        self.staged_raw_copy = false;

        self.set_state(TransactionState::Write);
        if savepoint_depth == 0 {
            // No SQL savepoint is open when this write transaction starts.
            self.transaction_savepoint = false;
        }

        // Open requested anonymous subsavepoint slots BEFORE empty-DB Page 1 initialization
        // so `SAVEPOINT s1; CREATE TABLE ...; ROLLBACK TO s1;` can roll back to 0 pages!
        if let Err(e) = self.ensure_subsavepoints(savepoint_depth) {
            self.abort_write_upgrade(acquired_read_here);
            return Err(e);
        }

        // If the database is brand-new (0 pages), open journal and initialize Page 1 (`sqlite_schema`).
        if self.page_count == 0
            && let Err(e) = self
                .ensure_journal_started()
                .and_then(|()| self.initialize_empty_database())
        {
            if !self.use_wal() {
                let _ = self.finalize_journal_after_tx(self.set_super);
            }
            self.cache_drop(1);
            self.page_count = 0;
            self.header = self.tx_orig_header.clone();
            self.configured_auto_vacuum = self.tx_orig_auto_vacuum;
            self.page_size_fixed = false;
            self.journal_started_in_tx = false;
            self.cache_modified = false;
            self.commit_phase_one_done = false;
            self.abort_write_upgrade(acquired_read_here);
            return Err(e);
        }

        Ok(())
    }

    /// Lazily opens/initializes the rollback journal on the first page modification of a write
    /// transaction (`pager_open_journal` in `sqlite/src/pager.c:5893`).
    /// `jrnlBufferSize(pPager)` (`pager.c:1194-1230`): returns `-1` for batch-atomic-write,
    /// single-page journal size (`JOURNAL_HDR_SZ + JOURNAL_PG_SZ`) for atomic-write, or `0`
    /// when neither optimization applies.
    #[cfg(any(feature = "atomic-write", feature = "batch-atomic-write"))]
    fn jrnl_buffer_size(&self) -> i32 {
        let dc = self.file.as_deref().map_or(0, VfsFile::device_characteristics);
        #[cfg(feature = "batch-atomic-write")]
        if self.db_size > 0 && (dc & sqliters_vfs::IOCAP_BATCH_ATOMIC) != 0 {
            return -1;
        }
        #[cfg(feature = "atomic-write")]
        {
            let n_sector = self.journal_sector_size;
            let sz_page = self.header.page_size;
            if (dc & (sqliters_vfs::IOCAP_ATOMIC | (sz_page >> 8))) != 0 && n_sector <= sz_page {
                let hdr_sz = (n_sector as usize).max(MIN_JOURNAL_HEADER_BYTES);
                let pg_sz = sz_page as usize + 8;
                return (hdr_sz + pg_sz) as i32;
            }
        }
        0
    }

    #[cfg(not(any(feature = "atomic-write", feature = "batch-atomic-write")))]
    fn jrnl_buffer_size(&self) -> i32 {
        0
    }

    fn ensure_journal_started(&mut self) -> Result<()> {
        if self.journal_started_in_tx {
            return Ok(());
        }
        if self.use_wal() {
            self.journal_started_in_tx = true;
            self.cache_modified = true;
            return Ok(());
        }

        match self.journal_mode {
            JournalMode::Off | JournalMode::Wal => {
                self.journal_started_in_tx = true;
                self.cache_modified = true;
                Ok(())
            }
            JournalMode::Memory => {
                // `sqlite3MemJournalOpen` + `writeJournalHdr`: the journal lives in memory.
                self.journal_records_written = 0;
                self.journal_sector_size = self.effective_sector_size();
                // pager_open_journal (pager.c:5942-5944): "if( !isOpen(pPager->jfd) && journalMode==
                // PAGER_JOURNALMODE_MEMORY ) sqlite3MemJournalOpen(pPager->jfd)"
                if self.journal_file.is_none() {
                    self.journal_file = Some(memjournal::mem_journal_open());
                }
                self.journal_off = 0;
                self.write_journal_hdr()?;
                self.journal_started_in_tx = true;
                self.cache_modified = true;
                Ok(())
            }
            JournalMode::Delete | JournalMode::Truncate | JournalMode::Persist => {
                self.journal_records_written = 0;
                self.journal_sector_size = self.effective_sector_size();

                if self.journal_file.is_none() {
                    if self.db_kind == DatabaseKind::NamedDisk {
                        self.database_is_unmoved()?;
                    }
                    let opened = match self.db_kind {
                        DatabaseKind::NamedDisk => {
                            let jpath = self
                                .journal_path
                                .as_deref()
                                .expect("NamedDisk has journal_path");
                            // pager.c:5961-5968: use sqlite3JournalOpen with jrnlBufferSize(pPager).
                            let n_spill = self.jrnl_buffer_size();
                            memjournal::journal_open(
                                &self.vfs,
                                Some(jpath),
                                OpenFlags::READWRITE | OpenFlags::CREATE | OpenFlags::MAIN_JOURNAL,
                                n_spill,
                            )?
                        }
                        // pager.c:5948-5953 (`tempFile`): flags DELETEONCLOSE|TEMP_JOURNAL|
                        // EXCLUSIVE, `nSpill = sqlite3Config.nStmtSpill`; pager.c:5962
                        // `sqlite3JournalOpen` keeps the journal in memory until it grows
                        // past nSpill bytes (memjournal.c).
                        DatabaseKind::PrivateTemporary => memjournal::journal_open(
                            &self.vfs,
                            None,
                            OpenFlags::READWRITE
                                | OpenFlags::CREATE
                                | OpenFlags::EXCLUSIVE
                                | OpenFlags::TEMP_JOURNAL
                                | OpenFlags::DELETEONCLOSE,
                            memjournal::stmt_spill(),
                        )?,
                        // (a deserialized database is a memdb VFS file, not MEMDB: its
                        // rollback journal is an ordinary journal file beside it)
                        DatabaseKind::Memory if self.is_memstore => self.vfs.open(
                            Some(Path::new("deserialized.db-journal")),
                            OpenFlags::READWRITE | OpenFlags::CREATE | OpenFlags::MAIN_JOURNAL,
                        )?,
                        DatabaseKind::Memory => unreachable!(
                            "Memory DB never uses Delete/Truncate/Persist journal mode"
                        ),
                    };
                    self.journal_file = Some(opened);
                }

                self.journal_off = 0;
                if let Err(e) = self.write_journal_hdr() {
                    // pager_open_journal (pager.c:5922-5992): a failed `writeJournalHdr` only
                    // resets `journalOff`; `jfd` stays open and the file stays on disk. The
                    // rollback that follows (`sqlite3PagerRollback`, state WRITER_LOCKED ->
                    // `pager_end_transaction`) closes and deletes it, and its failure is
                    // `pager_error`.
                    self.journal_off = 0;
                    return Err(e);
                }

                self.journal_started_in_tx = true;
                self.cache_modified = true;
                Ok(())
            }
        }
    }

    /// `databaseIsUnmoved()`: before the rollback journal is opened, the database must still
    /// have the name it was opened with (`SQLITE_FCNTL_HAS_MOVED`); a VFS without the file
    /// control is assumed not to move files.
    fn database_is_unmoved(&self) -> Result<()> {
        if self.db_size == 0 {
            return Ok(());
        }
        let Some(db_fd) = self.file.as_ref() else { return Ok(()) };
        match db_fd.has_moved() {
            Ok(false) => Ok(()),
            Ok(true) => Err(SqliteError::with_extended(
                extended::SQLITE_READONLY_DBMOVED,
                "attempt to write a readonly database",
            )),
            Err(error) if error.extended_code == ErrorCode::NotFound as i32 => Ok(()),
            Err(error) => Err(error),
        }
    }

    /// True while the write transaction has allocated the initial empty schema page and
    /// neither created a schema object nor changed the schema cookie.
    pub fn has_uncommitted_empty_schema_page(&self) -> bool {
        self.state == TransactionState::Write
            && self.tx_orig_page_count == 0
            && self.page_count == 1
            && self.header.schema_format == 0
            && self.header.schema_cookie == self.tx_orig_header.schema_cookie
    }

    fn initialize_empty_database(&mut self) -> Result<()> {
        let ps = self.header.page_size as usize;
        let usable = self.header.usable_size();
        let mut page1 = vec![0u8; ps];

        let ver = if self.use_wal() || self.journal_mode == JournalMode::Wal {
            2
        } else {
            1
        };
        let effective_av = if self.configured_auto_vacuum != AutoVacuumMode::None {
            self.configured_auto_vacuum
        } else {
            AutoVacuumMode::from_header(&self.header)
        };
        match effective_av {
            AutoVacuumMode::None => {
                self.header.largest_root_btree_page = 0;
                self.header.incremental_vacuum_mode = 0;
            }
            AutoVacuumMode::Full => {
                self.header.largest_root_btree_page = 1;
                self.header.incremental_vacuum_mode = 0;
            }
            AutoVacuumMode::Incremental => {
                self.header.largest_root_btree_page = 1;
                self.header.incremental_vacuum_mode = 1;
            }
        }
        self.header.write_version = ver;
        self.header.read_version = ver;
        self.header.database_size_pages = 1;
        // `newDatabase` (`btree.c`): bytes 24..99 of a new page 1 are zero; the first commit
        // stamps change counter 1 (`pager_write_changecounter`: `dbFileVers` (0) + 1).
        self.header.change_counter = 0;
        self.header.version_valid_for = 0;
        self.db_file_vers_cc = 0;
        self.db_file_vers = [0; 16];
        // `newDatabase` (`btree.c`): schema format and text encoding stay 0 in the file until
        // the first table is created.
        if self.header.text_encoding == 0 {
            self.header.text_encoding = 1;
        }
        // newDatabase zeroes bytes 24..99. pager_write_changecounter stamps
        // the SQLite version when page 1 is written during commit.
        self.header.sqlite_version_number = 0;
        self.header.write_into(&mut page1[0..DB_HEADER_SIZE]);

        // Page 1 B-tree header at offset 100: empty table leaf B-tree (flags = 0x0d)
        page1[100] = 0x0d; // PTF_INTKEY | PTF_LEAFDATA | PTF_LEAF
        page1[101..103].copy_from_slice(&0u16.to_be_bytes()); // first freeblock = 0
        page1[103..105].copy_from_slice(&0u16.to_be_bytes()); // cell count = 0
        let content_start: u16 = if usable == 65_536 { 0 } else { usable as u16 };
        page1[105..107].copy_from_slice(&content_start.to_be_bytes());
        page1[107] = 0; // fragmented free bytes = 0

        self.page_count = 1;
        self.page_size_fixed = true;
        self.configured_auto_vacuum = effective_av;
        self.header_loaded = true;
        self.cache_modified = true;
        // `newDatabase`: `sqlite3PagerWrite(pP1->pDbPage)` on the (zeroed) page 1 the b-tree
        // layer holds, then the header and the empty root page.
        let slot = self.mark_page_writable(1)?;
        self.cache.entry_data_mut(slot).copy_from_slice(&page1);
        // `newDatabase` / `zeroPage` overwrote page 1 in-place; clear cached B-tree `nFree`.
        self.cache.entries[slot as usize].mem_n_free = -1;
        Ok(())
    }

    #[inline]
    fn ensure_page_cached(&mut self, pgno: Pgno) -> Result<u32> {
        if let Some(slot) = self.cache.slot_of(pgno) {
            return Ok(slot);
        }
        self.load_page_cold(pgno)
    }

    /// A page is about to be written by a caller that holds no reference on it and the page
    /// is not in the cache: `sqlite3PagerGet`, with the reference given back at the next
    /// pager call.
    #[cold]
    fn load_page_cold(&mut self, pgno: Pgno) -> Result<u32> {
        let slot = self.pager_get(pgno, false)?;
        self.transient_pin = pgno;
        Ok(slot)
    }

    /// A read of a page that is not in the cache by a caller that holds no reference on it
    /// (see [`pcache::Shadow`]): the image the file / the WAL holds, without the cache
    /// noticing. `check`: the page is about to be used as a b-tree page (`btreeInitPage` with
    /// `SQLITE_CellSizeCk`); a page that fails is not kept.
    #[cold]
    fn peek_page_cold(&mut self, pgno: Pgno, check: bool) -> Result<&[u8]> {
        if self.file.is_none() {
            // (in-memory database: every page lives in the cache, which never gives one up)
            let slot = self.load_page_cold(pgno)?;
            return Ok(self.cache.entry_data(slot));
        }
        if let Some(i) = self.cache.shadow.find(pgno) {
            return Ok(self.cache.shadow.data(i));
        }
        let ps = self.header.page_size as usize;
        let i = self.cache.shadow.alloc(pgno, ps);
        let wal_frame = match self.wal.as_ref() {
            Some(wal) => match wal.find_frame(pgno) {
                Ok(f) => f,
                Err(e) => {
                    self.cache.shadow.forget(pgno);
                    return Err(e);
                }
            },
            None => None,
        };
        let res = if let Some(fno) = wal_frame {
            self.wal
                .as_ref()
                .unwrap()
                .read_frame(fno, self.cache.shadow.data_mut(i))
        } else if self.page_count.max(self.db_size) < pgno {
            self.cache.shadow.data_mut(i).fill(0);
            Ok(())
        } else {
            let offset = u64::from(pgno - 1) * (ps as u64);
            #[cfg(feature = "iotrace")]
            sqliters_types::iotrace::log(format_args!(
                "PGIN {} {pgno}\n",
                self.db_path.as_deref().map_or(":memory:", |p| p.to_str().unwrap_or("?"))
            ));
            let buf = self.cache.shadow.data_mut(i);
            match self.file.as_deref() {
                Some(file) => file.read_at(buf, offset).map(|n| {
                    if n < ps {
                        buf[n..].fill(0);
                    }
                }),
                None => Err(SqliteError::misuse("database file is not open")),
            }
        };
        if let Err(e) = res {
            self.cache.shadow.forget(pgno);
            return Err(e);
        }
        if check
            && let Some(chk) = self.page_load_check
            && !chk(pgno, self.header.usable_size(), self.cache.shadow.data(i))
        {
            self.cache.shadow.forget(pgno);
            // `SQLITE_CORRUPT_PAGE()` out of `btreeCellSizeCheck`.
            return Err(SqliteError::corrupt_bkpt("database disk image is malformed"));
        }
        Ok(self.cache.shadow.data(i))
    }

    /// Reads page `pgno` (1-based) into the page cache if needed and returns an immutable slice.
    ///
    /// This is the accessor for b-tree pages: with `PRAGMA cell_size_check` on, a page that has
    /// to be loaded from disk is validated before it is handed out, and the read fails with
    /// `SQLITE_CORRUPT` if a cell does not fit the page. The check lives on the load path only,
    /// so a cached page costs nothing extra. Pages that are not b-tree pages (pointer map,
    /// overflow, freelist) and raw page copies go through [`Self::read_page_unchecked`].
    #[inline]
    pub fn read_page(&mut self, pgno: Pgno) -> Result<&[u8]> {
        self.ensure_not_closed()?;
        if pgno == 0 || pgno > self.page_count {
            return Err(SqliteError::corrupt_bkpt(format!(
                "requested invalid page {pgno} (page_count = {})",
                self.page_count
            )));
        }
        if pgno == self.lock_byte_page() {
            return Err(SqliteError::corrupt_bkpt(format!(
                "cannot read lock-byte page {pgno}"
            )));
        }
        if let Some(slot) = self.cache.slot_of(pgno) {
            return Ok(self.cache.entry_data(slot));
        }
        self.peek_page_cold(pgno, true)
    }

    /// [`Self::read_page`] without the `PRAGMA cell_size_check` validation.
    #[inline]
    pub fn read_page_unchecked(&mut self, pgno: Pgno) -> Result<&[u8]> {
        self.ensure_not_closed()?;
        if pgno == 0 || pgno > self.page_count {
            return Err(SqliteError::corrupt_bkpt(format!(
                "requested invalid page {pgno} (page_count = {})",
                self.page_count
            )));
        }
        if pgno == self.lock_byte_page() {
            return Err(SqliteError::corrupt_bkpt(format!(
                "cannot read lock-byte page {pgno}"
            )));
        }
        if let Some(slot) = self.cache.slot_of(pgno) {
            return Ok(self.cache.entry_data(slot));
        }
        self.peek_page_cold(pgno, false)
    }

    /// Journals the pre-image of `pgno` (if not yet journaled in this tx/subsavepoints) and marks it dirty.
    fn mark_page_writable(&mut self, pgno: Pgno) -> Result<u32> {
        self.ensure_not_closed()?;
        if self.state != TransactionState::Write {
            return Err(SqliteError::misuse(
                "cannot write page outside write transaction",
            ));
        }
        if pgno == 0 || pgno > self.page_count {
            return Err(SqliteError::corrupt_bkpt(format!(
                "cannot write out-of-bounds page {pgno}"
            )));
        }
        if pgno == self.lock_byte_page() {
            return Err(SqliteError::corrupt_bkpt(format!(
                "cannot write lock-byte page {pgno}"
            )));
        }

        if self.journal_sector_size > self.header.page_size
            && !(pgno <= self.db_size && self.cache.slot_of(pgno)
                .is_some_and(|slot| self.cache.flags(slot) & PGHDR_WRITEABLE != 0))
        {
            return self.mark_sector_writable(pgno);
        }
        self.mark_single_page_writable(pgno)
    }

    /// Keep neighbouring pages writable together when a sector covers several database pages.
    /// `pagerWriteLargeSector` applies to WAL as well as rollback journals.
    fn mark_sector_writable(&mut self, pgno: Pgno) -> Result<u32> {
        let target = self.ensure_page_cached(pgno)?;
        self.cache.pcache1_fetch_hit(target);
        self.cache.fetch_finish(target);
        let spill_flags = self.do_not_spill;
        self.do_not_spill |= SPILLFLAG_NOSYNC;
        let pages_per_sector = self.journal_sector_size / self.header.page_size;
        let first = ((pgno - 1) & !(pages_per_sector - 1)) + 1;
        let last = if pgno > self.db_size {
            pgno
        } else {
            self.db_size.min(first.saturating_add(pages_per_sector - 1))
        };
        let lock_page = self.lock_byte_page();
        let result = (|| {
            let mut need_sync = false;
            for page in first..=last {
                if page == lock_page {
                    continue;
                }
                let slot = if page == pgno || !self.tx_journaled.test(page) {
                    Some(self.mark_single_page_writable(page)?)
                } else {
                    // pager.c:6283: "else if( (pPage = sqlite3PagerLookup(pPager, pg))!=0 )
                    // ... sqlite3PagerUnrefNotNull(pPage)": the reference taken here and given
                    // back moves an unreferenced dirty page to the front of the dirty list
                    // (sqlite3PcacheRelease, pcache.c:555-558).
                    self.sector_lookup_unref(page, |flags| need_sync |= flags & PGHDR_NEED_SYNC != 0);
                    continue;
                };
                need_sync |= slot.is_some_and(|slot| self.cache.flags(slot) & PGHDR_NEED_SYNC != 0);
                if page != pgno && self.transient_pin == page {
                    self.release_transient();
                }
            }
            if need_sync {
                // pager.c:6297-6304: sqlite3PagerLookup, flag, sqlite3PagerUnrefNotNull
                for page in first..=last {
                    if self.cache.slot_of(page).is_some() {
                        self.sector_set_need_sync(page);
                    }
                }
            }
            Ok(target)
        })();
        self.do_not_spill = spill_flags;
        if result.is_ok() && self.cache.n_ref(target) == 1 {
            self.release_transient();
            self.transient_pin = pgno;
        } else {
            self.cache.release(target);
        }
        result
    }

    /// `sqlite3PagerLookup` + `sqlite3PagerUnrefNotNull` of `pagerWriteLargeSector`: `visit`
    /// sees the flags of the page while the reference is held.
    fn sector_lookup_unref(&mut self, pgno: Pgno, visit: impl FnOnce(u16)) {
        let Some(slot) = self.cache.slot_of(pgno) else { return };
        self.cache.pcache1_fetch_hit(slot);
        self.cache.fetch_finish(slot);
        visit(self.cache.flags(slot));
        self.cache.release(slot);
    }

    /// pager.c:6297-6304: Lookup, `flags |= PGHDR_NEED_SYNC`, Unref.
    fn sector_set_need_sync(&mut self, pgno: Pgno) {
        let Some(slot) = self.cache.slot_of(pgno) else { return };
        self.cache.pcache1_fetch_hit(slot);
        self.cache.fetch_finish(slot);
        *self.cache.flags_mut(slot) |= PGHDR_NEED_SYNC;
        self.cache.release(slot);
    }

    fn mark_single_page_writable(&mut self, pgno: Pgno) -> Result<u32> {
        // Ensure page is loaded into cache BEFORE opening journal so read errors leave state clean
        let slot = self.ensure_page_cached(pgno)?;
        let fl0 = self.cache.flags(slot);
        if fl0 & PGHDR_WRITEABLE == 0 && self.cache.n_ref(slot) == 0 {
            // C only writes a page it holds a reference on; a caller without one gets a
            // reference that lasts until the next pager call.
            self.release_transient();
            self.cache.pcache1_fetch_hit(slot);
            self.cache.fetch_finish(slot);
            self.transient_pin = pgno;
        }
        self.ensure_journal_started()?;

        // (WAL mode has no rollback journal: a rollback reads the pages again.)
        let wal_mode = self.use_wal();
        let need_tx_preimage = !wal_mode
            && self.journal_mode != JournalMode::Off
            && pgno <= self.tx_orig_page_count
            && !self.tx_journaled.test(pgno);
        let writes_disk_journal = need_tx_preimage
            && self.db_kind == DatabaseKind::NamedDisk
            && self.journal_file.is_some();
        if writes_disk_journal {
            // pager_write dirties the page before pagerAddPageToRollbackJournal
            // marks it NEED_SYNC. That flag survives a failed record write.
            self.cache.make_dirty(slot);
            *self.cache.flags_mut(slot) |= PGHDR_NEED_SYNC;
        }
        let need_sp_preimage = self
            .subsavepoints
            .iter()
            .any(|sp| pgno <= sp.orig_page_count && !sp.saved_pages.contains_key(&pgno));

        // pager.c `pager_write`: a page that goes to the rollback journal now is entered in
        // every savepoint's page set by `pagerAddPageToRollbackJournal` and gets no
        // sub-journal record; only a page the transaction had already journalled (or one
        // past the original end of the file, or any page in WAL mode) is sub-journalled.
        let sub_seq = if need_sp_preimage && !need_tx_preimage {
            self.subjournal_note(pgno, slot)
        } else {
            u32::MAX
        };
        if need_tx_preimage {
            // pagerAddPageToRollbackJournal: the record goes to the rollback journal and the
            // page enters every savepoint's page set (`pInSavepoint`) with it.
            let mut orig = self.sp_page_buf_pool.pop().unwrap_or_default();
            orig.clear();
            orig.extend_from_slice(self.cache.entry_data(slot));
            if writes_disk_journal {
                // The main record covers these savepoints once it is complete.
                self.append_journal_page(pgno, &orig)?;
            }
            for sp in &mut self.subsavepoints {
                if pgno <= sp.orig_page_count {
                    sp.saved_pages.insert(pgno, ());
                }
            }
            if !writes_disk_journal {
                self.append_journal_page(pgno, &orig)?;
            }
            self.sp_page_buf_pool.push(orig);
        } else if need_sp_preimage {
            // subjournalPage -> addToSavepointBitvecs: the sub-journal record (written below)
            // is the image.
            for sp in &mut self.subsavepoints {
                if pgno <= sp.orig_page_count {
                    sp.saved_pages.insert(pgno, ());
                }
            }
        }

        if fl0 & PGHDR_WRITEABLE == 0 {
            // pager_write: `sqlite3PcacheMakeDirty(pPg)` comes before `PGHDR_NEED_SYNC` is set
            // (the dirty list may take the page as `pSynced` at that moment).
            if !writes_disk_journal {
                self.cache.make_dirty(slot);
            }
            if !self.use_wal() && self.journal_mode != JournalMode::Off {
                // (`Pager.pInJournal` exists)
                if need_tx_preimage && !writes_disk_journal {
                    // pagerAddPageToRollbackJournal
                    *self.cache.flags_mut(slot) |= PGHDR_NEED_SYNC;
                } else if pgno > self.tx_orig_page_count {
                    // "if( pPager->eState!=PAGER_WRITER_DBMOD ) pPg->flags |= PGHDR_NEED_SYNC"
                    if !self.db_file_modified {
                        *self.cache.flags_mut(slot) |= PGHDR_NEED_SYNC;
                    }
                    pcache::pctr!(
                        self.cache,
                        "TR|pc|pw|c={} pg={} o=append needsync={}",
                        self.cache.tr_id,
                        pgno,
                        u8::from(!self.db_file_modified)
                    );
                }
            }
            *self.cache.flags_mut(slot) |= PGHDR_WRITEABLE;
        }
        // "if( pPager->nSavepoint>0 ) rc = subjournalPageIfRequired(pPg);"
        if sub_seq != u32::MAX {
            pcache::pctr!(
                self.cache,
                "TR|pc|subj|c={} pg={} nsub={} h={:08x}",
                self.cache.tr_id,
                pgno,
                sub_seq,
                pcache::page_hash(self.cache.entry_data(slot))
            );
            self.subjournal_write(pgno, slot, sub_seq)?;
        }
        self.commit_phase_one_done = false;
        self.cache_modified = true;
        Ok(slot)
    }

    /// Sets `SQLITE_ResetDatabase`: the next transaction reads the database as empty.
    pub fn set_reset_database(&mut self, on: bool) {
        self.reset_database = on;
    }

    /// Writes the header the pager holds into page 1 (cache slot `p1_slot`). After a raw write
    /// of page 1 (`page1_raw`) only the fields changed since then are written, as the b-tree
    /// of C writes them into the page itself, and the change counter and version of
    /// `pager_write_changecounter`.
    fn stamp_page1_header(&mut self, p1_slot: u32) {
        let mut now = [0u8; DB_HEADER_SIZE];
        self.header.write_into(&mut now);
        let page = &mut self.cache.entry_data_mut(p1_slot)[0..DB_HEADER_SIZE];
        match &self.page1_raw {
            None => page.copy_from_slice(&now),
            Some((then, _)) => {
                let mut was = [0u8; DB_HEADER_SIZE];
                then.write_into(&mut was);
                for i in 0..DB_HEADER_SIZE {
                    if was[i] != now[i] {
                        page[i] = now[i];
                    }
                }
                if self.change_counter_bumped {
                    page[24..28].copy_from_slice(&now[24..28]);
                    page[92..100].copy_from_slice(&now[92..100]);
                }
            }
        }
    }

    /// `sqlite3PagerGet(pPager, pgno, &pDbPage, 0)` + `sqlite3PagerWrite(pDbPage)` +
    /// `memcpy(aPage, pData, szPage)` (`dbpageUpdate`, `dbpage.c`); `data` `None` makes the
    /// page writable only. A page past the end of the database extends it (the pages between
    /// read as zeroes). Page 1 keeps the bytes as written: the header the pager holds takes
    /// the fields the b-tree reads from page 1 during the transaction.
    pub fn write_raw_page(&mut self, pgno: Pgno, data: Option<&[u8]>) -> Result<()> {
        self.ensure_not_closed()?;
        if self.state != TransactionState::Write {
            return Err(SqliteError::misuse("write_raw_page requires a write transaction"));
        }
        // getPageNormal: "if( pgno>PAGER_MAX_PGNO || pgno==PAGER_SJ_PGNO(pPager) )"
        if pgno == 0 || pgno == self.lock_byte_page() {
            return Err(SqliteError::corrupt_bkpt(format!("cannot fetch page {pgno}")));
        }
        if pgno > self.mx_pgno {
            return Err(SqliteError::new(ErrorCode::Full, ErrorCode::Full.as_str()));
        }
        self.ensure_journal_started()?;
        if pgno > self.page_count {
            let ps = self.header.page_size as usize;
            let lock_pg = self.lock_byte_page();
            for gap_pg in (self.page_count + 1)..=pgno {
                if gap_pg != lock_pg {
                    self.cache_put(gap_pg, vec![0u8; ps], true)?;
                }
            }
            self.page_count = pgno;
            self.header.database_size_pages = pgno;
            self.tx_journaled.grow_to(self.tx_orig_page_count.max(pgno));
        }
        let slot = self.mark_page_writable(pgno)?;
        let Some(data) = data else { return Ok(()) };
        let n = data.len().min(self.cache.entry_data(slot).len());
        self.cache.entries[slot as usize].mem_n_free = -1;
        self.cache.entry_data_mut(slot)[..n].copy_from_slice(&data[..n]);
        if pgno == 1 {
            self.adopt_raw_page1();
        }
        Ok(())
    }

    /// The fields the b-tree of C reads from page 1 while the transaction runs (the free-list,
    /// the meta values of `sqlite3BtreeGetMeta`, the counters), taken from the raw page 1. The
    /// page geometry and the file format versions stay those of `BtShared` until the next
    /// `lockBtree`.
    fn adopt_raw_page1(&mut self) {
        let Some(slot) = self.cache.slot_of(1) else { return };
        let b = &self.cache.entry_data(slot)[0..DB_HEADER_SIZE];
        let g = |o: usize| u32::from_be_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]);
        let h = &mut self.header;
        h.change_counter = g(24);
        h.database_size_pages = g(28);
        h.first_freelist_trunk_page = g(32);
        h.total_freelist_pages = g(36);
        h.schema_cookie = g(40);
        h.schema_format = g(44);
        h.default_cache_size = g(48) as i32;
        h.largest_root_btree_page = g(52);
        let enc = g(56);
        if enc == 0 {
            h.text_encoding_unset = true;
            h.text_encoding_stored = 0;
        } else {
            let e = match enc & 3 {
                2 => TextEncoding::Utf16Le,
                3 => TextEncoding::Utf16Be,
                _ => TextEncoding::Utf8,
            };
            h.text_encoding = e as u32;
            h.text_encoding_unset = false;
            h.text_encoding_stored = if enc == e as u32 { 0 } else { enc };
        }
        h.user_version = g(60) as i32;
        h.incremental_vacuum_mode = g(64);
        h.application_id = g(68) as i32;
        h.version_valid_for = g(92);
        h.sqlite_version_number = g(96);
        self.page1_raw = Some((self.header.clone(), self.page_count));
    }

    /// After the commit of a transaction that wrote page 1 raw: the next transaction reads the
    /// header from page 1 again (`lockBtree`).
    fn reload_after_raw_page1(&mut self) {
        if self.page1_raw.take().is_none() {
            return;
        }
        if self.file.is_some() && self.db_kind == DatabaseKind::NamedDisk {
            self.header_loaded = false;
        } else if let Some(slot) = self.cache.slot_of(1)
            && let Ok(hdr) = DatabaseHeader::parse(&self.cache.entry_data(slot)[0..DB_HEADER_SIZE])
        {
            self.adopt_loaded_header(hdr);
        }
    }

    /// Returns a mutable byte slice for page `pgno` (`1..=page_count`), journaling its pre-image first.
    #[inline]
    pub fn write_page(&mut self, pgno: Pgno) -> Result<&mut [u8]> {
        #[cfg(feature = "iotrace")]
        sqliters_types::iotrace::log(format_args!(
            "PGOUT {} {pgno}\n",
            self.db_path.as_deref().map_or(":memory:", |p| p.to_str().unwrap_or("?"))
        ));
        // C `sqlite3PagerWrite` (pager.c:6057) fast path: when the page is already writable in
        // this transaction and no savepoints are active, skip journal/sector checks completely.
        if self.state == TransactionState::Write
            && !self.closed
            && self.pager_error.is_none()
            && self.check_vacuum_lock().is_ok()
            && self.subsavepoints.is_empty()
            && pgno > 0
            && pgno <= self.page_count
            && let Some(slot) = self.cache.slot_of(pgno)
            && (self.cache.flags(slot) & PGHDR_WRITEABLE) != 0
        {
            self.commit_phase_one_done = false;
            self.cache_modified = true;
            return Ok(self.cache.entry_data_mut(slot));
        }
        let slot = self.mark_page_writable(pgno)?;
        Ok(self.cache.entry_data_mut(slot))
    }

    /// `sqlite3PagerMovepage` (pager.c:7230-7330): the page object of `from` (the caller
    /// holds a reference on it) gets the page number `to`. The references on it stay valid and
    /// travel with the object: the caller gives them back under `to`. Page `from` is not in the
    /// cache afterwards, a later get reads it from the file.
    pub fn movepage(&mut self, from: Pgno, to: Pgno, is_commit: bool) -> Result<()> {
        self.release_transient();
        let Some(mut slot) = self.cache.slot_of(from) else {
            return Err(SqliteError::corrupt_bkpt(format!("page {from} to move is not referenced")));
        };
        // "In order to be able to rollback, an in-memory database must journal the page we are
        // moving from."
        let temp = self.uses_temp_file_semantics();
        if temp {
            slot = self.mark_page_writable(from)?;
        }
        // "If the page being moved is dirty and has not been saved by the latest savepoint,
        // then save the current contents of the page into the sub-journal now."
        if !temp && self.cache.flags(slot) & PGHDR_DIRTY != 0 {
            slot = self.mark_page_writable(from)?;
        }
        // "If the journal needs to be sync()ed before page pPg->pgno can be written to, store
        // pPg->pgno in local variable needSyncPgno" (not for isCommit)
        let need_sync_pgno = if self.cache.flags(slot) & PGHDR_NEED_SYNC != 0 && !is_commit {
            from
        } else {
            0
        };
        *self.cache.flags_mut(slot) &= !PGHDR_NEED_SYNC;
        // "If the cache contains a page with page-number pgno, remove it from its hash chain."
        let old_slot = if self.page_lookup(to) { self.cache.slot_of(to) } else { None };
        if let Some(os) = old_slot {
            if self.cache.n_ref(os) > 1 {
                self.page_unref(to);
                return Err(SqliteError::corrupt_bkpt(format!("page {to} to move onto is in use")));
            }
            let old_flags = self.cache.flags(os);
            *self.cache.flags_mut(slot) |= old_flags & PGHDR_NEED_SYNC;
            if temp {
                // "Do not discard pages from an in-memory database since we might need to
                // rollback later. Just move the page out of the way."
                let end = self.page_count.max(self.db_size) + 1;
                self.cache.move_page(os, end);
            } else {
                self.cache.drop_page(os);
            }
        }
        let orig = from;
        self.cache.move_page(slot, to);
        self.cache.make_dirty(slot);
        // "For an in-memory database, make sure the original page continues to exist, in case
        // the transaction needs to roll back."
        if temp && let Some(os) = old_slot {
            self.cache.move_page(os, orig);
            self.cache.release(os);
        }
        if need_sync_pgno != 0 {
            // "loading the page into the pager-cache and setting the PGHDR_NEED_SYNC flag"
            let s = match self.pager_get(need_sync_pgno, false) {
                Ok(s) => s,
                Err(e) => {
                    if need_sync_pgno <= self.tx_orig_page_count {
                        self.tx_journaled.clear(need_sync_pgno);
                    }
                    return Err(e);
                }
            };
            *self.cache.flags_mut(s) |= PGHDR_NEED_SYNC;
            self.cache.make_dirty(s);
            self.cache.release(s);
        }
        Ok(())
    }

    /// pager.c `subjRequiresPage` + `subjournalPage`: the current image of `pgno` (cache slot
    /// `slot`) is needed by a savepoint that has none yet. The outermost such savepoint
    /// decides: every savepoint inside it can no longer cut the sub-journal back when it is
    /// released (`bTruncateOnRelease = 0`). Returns the index of the sub-journal record, or
    /// `u32::MAX` when only the slot of a transaction savepoint (which is not a pager
    /// savepoint in C) needs the image.
    fn subjournal_note(&mut self, pgno: Pgno, slot: u32) -> u32 {
        let first = usize::from(self.transaction_savepoint).min(self.subsavepoints.len());
        let Some(i) = self.subsavepoints[first..]
            .iter()
            .position(|sp| pgno <= sp.orig_page_count && !sp.saved_pages.contains_key(&pgno))
        else {
            return u32::MAX;
        };
        for sp in &mut self.subsavepoints[first + i + 1..] {
            sp.truncate_on_release = false;
        }
        let _ = slot;
        // (traced by the caller, after the journal decision — the order of `pager_write`)
        let seq = self.n_sub_rec;
        self.n_sub_rec += 1;
        seq
    }

    /// `sqlite3PagerGet(.., PAGER_GET_NOCONTENT)` (`getPageNormal`): the b-tree layer takes
    /// `pgno` off the free list and does not care what it held. C then calls
    /// `addToSavepointBitvecs`: the page counts as already saved in every savepoint that is
    /// open, so no image of it ever goes to the sub-journal for them and a rollback to one of
    /// them (ROLLBACK TO, or a statement that fails) leaves the page with whatever was last
    /// written to it — it is a free-list leaf again by then, so nothing reads it. Call before
    /// the page is made writable.
    pub fn mark_no_content(&mut self, pgno: Pgno) {
        self.pager_get_no_content(pgno);
    }

    /// Tells the pager whether the first SQL savepoint of the connection is the "transaction
    /// savepoint" (`SAVEPOINT` in autocommit mode). C keeps that one out of `db->nSavepoint`:
    /// `sqlite3BtreeBeginTrans` opens `db->nSavepoint` pager savepoints, so while only the
    /// transaction savepoint is open `Pager.nSavepoint` is 0 and `sqlite3PagerDontWrite` works
    /// as in a `BEGIN` transaction. The slot this pager keeps for it is not counted there.
    pub fn set_transaction_savepoint(&mut self, on: bool) {
        self.transaction_savepoint = on;
    }

    /// `sqlite3PagerDontWrite` (`pager.c`): the b-tree layer says the content of `pgno` no
    /// longer matters (it has just become a free-list leaf). "A call to this routine tells the
    /// pager that it is not necessary to write the information on page pPg back to the disk":
    /// the page stays on the dirty list with `PGHDR_DONT_WRITE` set and `PGHDR_WRITEABLE`
    /// cleared, so `pager_write_pagelist` skips it — at commit, and also when the cache picks
    /// it to be written out early. Not for a temporary or in-memory database and only while no
    /// savepoint is open (`nSavepoint==0`); in WAL mode the flag is set but frames are written
    /// regardless. The next `sqlite3PagerWrite` of the page clears the flag again. Returns
    /// whether the flag was set.
    pub fn dont_write(&mut self, pgno: Pgno) -> bool {
        if self.state != TransactionState::Write {
            return false;
        }
        let Some(slot) = self.cache.slot_of(pgno) else {
            return false;
        };
        let fl = self.cache.flags(slot);
        let set = self.db_kind == DatabaseKind::NamedDisk
            && fl & PGHDR_DIRTY != 0
            && self.subsavepoints.len() <= usize::from(self.transaction_savepoint);
        pcache::pctr!(
            self.cache,
            "TR|pc|dontwrite|c={} pg={} fl={:x} nsp={} o={}",
            self.cache.tr_id,
            pgno,
            fl,
            self.subsavepoints.len()
                - usize::from(self.transaction_savepoint).min(self.subsavepoints.len()),
            if set { "set" } else { "skip" }
        );
        if set {
            let f = self.cache.flags_mut(slot);
            *f |= PGHDR_DONT_WRITE;
            *f &= !PGHDR_WRITEABLE;
        }
        set
    }

    /// `pPager->mxPgno`
    pub const fn mx_pgno(&self) -> Pgno {
        self.mx_pgno
    }

    /// `sqlite3PagerMaxPageCount()` (pager.c:3929-3939): "if( mxPage>0 ){ pPager->mxPgno =
    /// mxPage; } return pPager->mxPgno;". The limit lives and stays in the pager.
    pub fn max_page_count(&mut self, mx_page: Pgno) -> Pgno {
        if mx_page > 0 {
            self.mx_pgno = mx_page;
        }
        self.mx_pgno
    }

    /// pager.c:2990 (`pager_playback`: "if( pPager->mxPgno<mxPg ) pPager->mxPgno = mxPg") and
    /// pager.c:3391 (`pagerPagecount`: "if( nPage>pPager->mxPgno ) pPager->mxPgno = nPage").
    fn raise_mx_pgno(&mut self, n_page: Pgno) {
        if self.mx_pgno < n_page {
            self.mx_pgno = n_page;
        }
    }

    /// Appends a brand-new zeroed page at the end of the database file, skipping the runtime
    /// `lock_byte_page` (`PENDING_BYTE_PAGE`), and returning its `Pgno`.
    pub fn allocate_raw_page(&mut self) -> Result<Pgno> {
        self.ensure_not_closed()?;
        if self.state != TransactionState::Write {
            return Err(SqliteError::misuse(
                "cannot allocate page outside write transaction",
            ));
        }
        self.ensure_journal_started()?;
        if self.page_count == 0 {
            self.initialize_empty_database()?;
        }

        let next_pgno = self
            .page_count
            .checked_add(1)
            .ok_or_else(|| SqliteError::new(ErrorCode::Full, "database page count overflow"))?;

        // `allocateBtreePage`, "append a new page to the database image":
        // `sqlite3PagerWrite(pBt->pPage1->pDbPage)` comes first.
        self.mark_page_writable(1)?;

        // Skip the lock-byte page derived from `self.lock_geometry` (`PENDING_BYTE_PAGE`)!
        // Never mark `lock_byte_pgno` dirty or write it to `.db` / `-journal`.
        let lock_byte_pgno = self.lock_byte_page();
        let allocated_pgno = if next_pgno == lock_byte_pgno {
            lock_byte_pgno
                .checked_add(1)
                .ok_or_else(|| SqliteError::new(ErrorCode::Full, "database page count overflow"))?
        } else {
            next_pgno
        };

        if allocated_pgno > self.mx_pgno {
            // getPageNormal: "if( pgno>pPager->mxPgno ){ rc = SQLITE_FULL; ... }" (page 1 is
            // already writable, as in allocateBtreePage)
            return Err(SqliteError::new(ErrorCode::Full, "database or disk is full"));
        }
        // `btreeGetUnusedPage(pBt, pgno, &pPage, bNoContent)` -> getPageNormal: the page comes
        // zeroed (or, after the image was shortened in this transaction, with the content the
        // file holds: "this causes the pager to load and journal the current page content
        // before overwriting it") and the reference stays with the caller; then
        // `sqlite3PagerWrite`. (pager.c getPageNormal: "if( !isOpen(pPager->fd) ||
        // pPager->dbSize<pgno || noContent )" the page is zero-filled without a read; `dbSize`
        // still has the size before the allocation, `sqlite3PagerWrite` raises it later.) A
        // failed fetch leaves the image size as it was, as in C.
        let slot = self.pager_get(allocated_pgno, !self.image_truncated)?;
        self.page_count = allocated_pgno;
        self.header.database_size_pages = allocated_pgno;
        // The first page after page 1 is the root of the first table (in every state C can
        // produce a table-less database is exactly one page long): the schema format and the
        // text encoding are recorded from here on, as `sqlite3StartTable` does.
        self.header.set_file_format_for_first_table(self.new_file_format());
        self.tx_journaled.grow_to(allocated_pgno);
        self.commit_phase_one_done = false;
        self.cache_modified = true;
        if self.db_size < allocated_pgno {
            self.db_size = allocated_pgno;
        }
        // (a page of this number that an earlier, rolled back part of the transaction left in
        // the cache goes through `pager_write` again: C's `dbSize` was below it until now)
        *self.cache.flags_mut(slot) &= !PGHDR_WRITEABLE;
        // allocateBtreePage (btree.c:6847-6850): "rc = sqlite3PagerWrite((*ppPage)->pDbPage);
        // if( rc!=SQLITE_OK ){ releasePage(*ppPage); *ppPage = 0; }"
        if let Err(error) = self.mark_page_writable(allocated_pgno) {
            if let Some(slot) = self.cache.slot_of(allocated_pgno) {
                self.cache.release(slot);
            }
            return Err(error);
        }
        Ok(allocated_pgno)
    }

    /// Shrinks the database image to `new_count` pages within a write transaction
    /// (`sqlite3PagerTruncateImage`: "this function does not actually modify the database
    /// file on disk, it just sets the internal state of the pager object"). Pages past the new
    /// end stay in the cache until the transaction ends but are never written; the file is
    /// cut back after the commit, once the journal is finalized, so a rollback — or the
    /// recovery of a hot journal — finds the discarded pages untouched in the file.
    pub fn shrink_page_count(&mut self, mut new_count: Pgno) -> Result<()> {
        self.ensure_not_closed()?;
        if self.state != TransactionState::Write {
            return Err(SqliteError::misuse(
                "cannot shrink page count outside write transaction",
            ));
        }
        let lock_byte_pgno = self.lock_byte_page();
        if new_count == lock_byte_pgno {
            new_count -= 1;
        }
        if new_count < self.page_count {
            self.ensure_journal_started()?;
            self.page_count = new_count;
            self.image_truncated = true;
            self.header.database_size_pages = new_count;
            self.commit_phase_one_done = false;
            self.cache_modified = true;
            if new_count > 0 {
                let p1_slot = self.mark_page_writable(1)?;
                self.stamp_page1_header(p1_slot);
            }
            }
        Ok(())
    }

    /// Truncates the active write-transaction image to `new_count` pages (`sqlite3PagerTruncateImage`).
    #[inline]
    pub fn truncate_image(&mut self, new_count: Pgno) -> Result<()> {
        self.shrink_page_count(new_count)?;
        self.db_size = self.page_count;
        Ok(())
    }

    /// Clears any staged cross-page-size backup pages when a backup restarts from Page 1.
    pub fn backup_reset_raw_staging(&mut self) {
        self.pending_byte_copy = None;
    }

    /// Writes a single source page `s_pgno` (`1..=n_src_pages`) into this destination pager
    /// during [`Backup::step`] (`backupOnePage` in `sqlite/src/backup.c:237-350`).
    pub fn backup_write_page(
        &mut self,
        s_pgno: Pgno,
        pgsz_src: u32,
        src_page_bytes: &[u8],
    ) -> Result<()> {
        self.ensure_not_closed()?;
        if self.state != TransactionState::Write {
            return Err(SqliteError::misuse(
                "backup_write_page requires an active write transaction on destination",
            ));
        }
        if self.readonly {
            return Err(SqliteError::readonly("destination database is read-only"));
        }
        let pgsz_dest = self.tx_orig_header.page_size;
        if pgsz_src != pgsz_dest && self.is_wal_mode() {
            return Err(SqliteError::readonly(
                "destination database is in WAL mode and page sizes differ",
            ));
        }

        self.ensure_journal_started()?;

        if pgsz_src != pgsz_dest {
            // (backupOnePage() of a destination of another page size is backup_write_sequential_page)
            return Err(SqliteError::readonly(
                "destination database cannot take pages of another size here",
            ));
        }

        let dest_lock_pg = self.lock_byte_page();
        if s_pgno == dest_lock_pg {
            return Ok(());
        }

        if s_pgno <= self.page_count {
            self.mark_page_writable(s_pgno)?;
        } else {
            let ps = pgsz_dest as usize;
            for gap_pg in (self.page_count + 1)..s_pgno {
                if gap_pg != dest_lock_pg {
                    self.cache_put(gap_pg, vec![0u8; ps], true)?;
                }
            }
            self.page_count = s_pgno;
            self.header.database_size_pages = s_pgno;
            self.tx_journaled
                .grow_to(self.tx_orig_page_count.max(s_pgno));
        }

        self.cache_put(s_pgno, src_page_bytes.to_vec(), true)?;
        self.cache_modified = true;
        self.commit_phase_one_done = false;
        Ok(())
    }

    /// `backupOnePage()` (backup.c:237-295) for a rollback destination: the destination pages the
    /// source page spans are fetched (`sqlite3PagerGet`), made writable (`sqlite3PagerWrite`) and
    /// receive `min(nSrcPgsz, nDestPgsz)` bytes of the source page.
    #[doc(hidden)]
    pub fn backup_write_sequential_page(
        &mut self,
        pgno: Pgno,
        source_page_size: u32,
        bytes: &[u8],
    ) -> Result<()> {
        let pgsz_dest = self.tx_orig_header.page_size;
        let same_size = source_page_size == pgsz_dest;
        if self.db_kind != DatabaseKind::NamedDisk
            || self.uses_temp_file_semantics()
            || self.is_wal_mode()
            || (same_size
                && !matches!(self.journal_mode, JournalMode::Delete | JournalMode::Persist | JournalMode::Truncate))
            || (same_size && pgno == self.lock_byte_page())
        {
            return self.backup_write_page(pgno, source_page_size, bytes);
        }
        self.ensure_not_closed()?;
        if self.state != TransactionState::Write {
            return Err(SqliteError::misuse(
                "backup_write_page requires an active write transaction on destination",
            ));
        }
        if self.readonly {
            return Err(SqliteError::readonly("destination database is read-only"));
        }

        let dest_lock_pg = self.lock_byte_page();
        let n_src = u64::from(source_page_size);
        let n_dest = u64::from(pgsz_dest);
        let n_copy = n_src.min(n_dest) as usize;
        let i_end = u64::from(pgno) * n_src;
        // "for(iOff=iEnd-(i64)nSrcPgsz; rc==SQLITE_OK && iOff<iEnd; iOff+=nDestPgsz)"
        let mut i_off = i_end - n_src;
        while i_off < i_end {
            let cur_off = i_off;
            i_off += n_dest;
            let i_dest = (cur_off / n_dest) as Pgno + 1;
            if i_dest == dest_lock_pg {
                continue;
            }
            // Acquire before publishing the larger image, so pager_get returns a zeroed new page.
            let slot = self.pager_get(i_dest, false)?;
            let old_count = self.page_count;
            let old_header_count = self.header.database_size_pages;
            if i_dest > old_count {
                self.page_count = i_dest;
                self.header.database_size_pages = i_dest;
                self.tx_journaled.grow_to(i_dest);
            }
            let written = self.mark_page_writable(i_dest).map(|writable| {
                let out = (cur_off % n_dest) as usize;
                let inn = (cur_off % n_src) as usize;
                self.cache.entry_data_mut(writable)[out..out + n_copy]
                    .copy_from_slice(&bytes[inn..inn + n_copy]);
                // `backupOnePage()` (`sqlite/src/backup.c:285`): clear the B-tree cached parse /
                // `MemPage.isInit` (`((u8*)sqlite3PagerGetExtra(pDestPg))[0] = 0`) so stale
                // `nFree` from before `VACUUM`/backup is never reused on the overwritten page.
                self.cache.entries[writable as usize].mem_n_free = -1;
            });
            self.cache.release(slot);
            if let Err(error) = written {
                self.page_count = old_count;
                self.header.database_size_pages = old_header_count;
                return Err(error);
            }
        }
        Ok(())
    }

    /// Finalizes the destination database image at the end of [`Backup::step`] when all source
    /// pages have been copied (`rc == SQLITE_DONE` in `sqlite/src/backup.c:444-560`).
    pub fn backup_finalize(
        &mut self,
        raw_src_pages: Pgno,
        src_hdr: &DatabaseHeader,
        src_auto_vacuum: AutoVacuumMode,
        tail_pages: &[(Pgno, Vec<u8>)],
    ) -> Result<()> {
        self.ensure_not_closed()?;
        if self.state != TransactionState::Write {
            return Err(SqliteError::misuse(
                "backup_finalize requires an active write transaction on destination",
            ));
        }

        let pgsz_src = src_hdr.page_size;
        let pgsz_dest = self.tx_orig_header.page_size;
        if pgsz_src != pgsz_dest && self.is_wal_mode() {
            return Err(SqliteError::readonly(
                "destination database is in WAL mode and page sizes differ",
            ));
        }

        let n_src_pages = raw_src_pages.max(1);
        let mut patched_hdr = src_hdr.clone();
        if raw_src_pages == 0 {
            match src_auto_vacuum {
                AutoVacuumMode::None => {
                    patched_hdr.largest_root_btree_page = 0;
                    patched_hdr.incremental_vacuum_mode = 0;
                }
                AutoVacuumMode::Full => {
                    patched_hdr.largest_root_btree_page = 1;
                    patched_hdr.incremental_vacuum_mode = 0;
                }
                AutoVacuumMode::Incremental => {
                    patched_hdr.largest_root_btree_page = 1;
                    patched_hdr.incremental_vacuum_mode = 1;
                }
            }
            if patched_hdr.text_encoding == 0 {
                patched_hdr.text_encoding = 1;
            }
        }
        patched_hdr.page_size = pgsz_src;
        let ver = if self.is_wal_mode()
            || (raw_src_pages > 0
                && self.db_kind == DatabaseKind::NamedDisk
                && !self.is_memdb_backing
                && src_hdr.is_wal())
        {
            2
        } else {
            1
        };
        patched_hdr.write_version = ver;
        patched_hdr.read_version = ver;
        patched_hdr.database_size_pages = n_src_pages;

        if !self.change_count_done || self.use_wal() {
            let next_cc = self.db_file_vers_cc.wrapping_add(1);
            patched_hdr.change_counter = next_cc;
            patched_hdr.version_valid_for = next_cc;
            patched_hdr.sqlite_version_number = SQLITE_VERSION_NUMBER;
        }
        // `sqlite3BtreeUpdateMeta(p->pDest, 1, p->iDestSchema+1)` (`backup.c:456`): the copy's schema
        // cookie is the destination's cookie at the start of its transaction plus one, whatever the
        // source's cookie is.
        patched_hdr.schema_cookie = self.tx_orig_header.schema_cookie.wrapping_add(1);

        self.ensure_journal_started()?;

        if pgsz_src == pgsz_dest {
            if self.page_count > n_src_pages {
                self.shrink_page_count(n_src_pages)?;
            }
            if raw_src_pages == 0 {
                // `sqlite3BtreeNewDb(p->pDest)` → `newDatabase()` → `zeroPage(pP1, ..)`: the
                // file header and the 8-byte b-tree header of page 1 are rewritten; without
                // secure-delete the rest of an existing page 1 keeps the bytes it had (the old
                // cell pointers and cells are simply no longer referenced).
                let mut p1 = if self.page_count >= 1 {
                    let slot = self.mark_page_writable(1)?;
                    let mut old = self.cache.entry_data_mut(slot).to_vec();
                    old.resize(pgsz_src as usize, 0);
                    old
                } else {
                    vec![0u8; pgsz_src as usize]
                };
                p1[100] = 0x0d;
                p1[101..105].fill(0);
                let usable = patched_hdr.usable_size();
                let content_start: u16 = if usable == 65_536 { 0 } else { usable as u16 };
                p1[105..107].copy_from_slice(&content_start.to_be_bytes());
                p1[107] = 0;
                patched_hdr.write_into(&mut p1[0..DB_HEADER_SIZE]);
                self.cache_put(1, p1, true)?;
            } else {
                let p1_slot = self.mark_page_writable(1)?;
                patched_hdr.write_into(&mut self.cache.entry_data_mut(p1_slot)[0..DB_HEADER_SIZE]);
            }
            let dest_lock_pg = self.lock_byte_page();
            self.cache.truncate(n_src_pages);
            self.cache_drop(dest_lock_pg);
            self.page_count = n_src_pages;
            self.tx_journaled
                .grow_to(self.tx_orig_page_count.max(n_src_pages));
            if patched_hdr.page_size != self.header.page_size {
                self.bump_data_version();
            }
            self.header = patched_hdr;
            self.configured_auto_vacuum = AutoVacuumMode::from_header(&self.header);
            self.change_counter_bumped = true;
            self.cache_modified = true;
            self.commit_phase_one_done = false;
            self.pending_byte_copy = None;
            self.staged_raw_copy = true;
            self.next_page_size = None;
            // Invalidate B-tree `init_pages` and cached `MemPage.nFree` after whole-DB copy
            // (`backupOnePage`, `sqlite/src/backup.c:285`).
            self.cache.clear_all_mem_n_free();
            self.pcache_epoch = self.pcache_epoch.wrapping_add(1);
            return Ok(());
        }

        // `pgsz_src != pgsz_dest` (backup.c:480-566): the source pages were copied into the
        // destination pages by backupOnePage() as the steps went (`backup_write_sequential_page`).
        let dest_lock_pg = self.lock_geometry.lock_byte_page(pgsz_dest);
        let total_bytes = u64::from(n_src_pages) * u64::from(pgsz_src);
        let mut n_dest_pages = total_bytes.div_ceil(u64::from(pgsz_dest)) as Pgno;
        if n_dest_pages == dest_lock_pg {
            n_dest_pages = n_dest_pages.saturating_sub(1);
        }
        if raw_src_pages == 0 {
            // `sqlite3BtreeNewDb(p->pDest)`: the one page of the empty source
            let mut buf = vec![0u8; pgsz_src as usize];
            buf[100] = 0x0d;
            let usable = patched_hdr.usable_size();
            let content_start: u16 = if usable == 65_536 { 0 } else { usable as u16 };
            buf[105..107].copy_from_slice(&content_start.to_be_bytes());
            self.backup_write_sequential_page(1, pgsz_src, &buf)?;
        }
        // (`sqlite3BtreeUpdateMeta` and the commit stamp the file header of page 1)
        let p1_slot = self.mark_page_writable(1)?;
        patched_hdr.write_into(&mut self.cache.entry_data_mut(p1_slot)[0..DB_HEADER_SIZE]);

        // `pgszSrc<pgszDest` (backup.c:512-522): every page past nDestTruncate is journalled before
        // the file is cut ("sqlite3PagerGet + sqlite3PagerWrite")
        if pgsz_src < pgsz_dest {
            for pgno in n_dest_pages..=self.page_count {
                if pgno != dest_lock_pg && pgno >= 1 {
                    self.mark_page_writable(pgno)?;
                }
            }
        }
        let pb_off = self.lock_geometry.pending_byte_offset();
        let tail_start = pb_off + u64::from(pgsz_src);
        let tail_end = (pb_off + u64::from(pgsz_dest)).min(total_bytes);
        let post_pending_tail = if pgsz_src < pgsz_dest && tail_start < tail_end {
            let mut tail_bytes = Vec::with_capacity((tail_end - tail_start) as usize);
            for (_, bytes) in tail_pages {
                tail_bytes.extend_from_slice(bytes);
            }
            Some((tail_start, tail_bytes))
        } else {
            None
        };

        // (the old pages past the new end were journalled and stay out of the new image)
        // (`pgszSrc<pgszDest`, backup.c:512-522: those pages stay dirty with their old content,
        // `sqlite3PagerWrite` only, and `sqlite3PagerCommitPhaseOne` writes them back through
        // pager_write_pagelist while `Pager.dbSize` is still the old size)
        self.page_count = n_dest_pages;
        self.tx_journaled
            .grow_to(self.tx_orig_page_count.max(n_dest_pages));
        self.pending_byte_copy = Some(PendingByteCopy {
            raw_byte_size: total_bytes,
            post_pending_tail,
            new_header: patched_hdr,
            new_page_count: n_src_pages,
            early_truncate: pgsz_src < pgsz_dest,
        });
        self.staged_raw_copy = true;
        self.cache_modified = true;
        self.commit_phase_one_done = false;
        self.cache.clear_all_mem_n_free();
        self.pcache_epoch = self.pcache_epoch.wrapping_add(1);
        Ok(())
    }

    /// The source pages `backup_finalize` needs for the bytes between the pending-byte page and
    /// the end of the destination page it falls in (`pgszSrc<pgszDest`, backup.c:524-541).
    pub fn backup_tail_pages(&self, pgsz_src: u32, n_src_pages: Pgno) -> Vec<Pgno> {
        let pgsz_dest = self.tx_orig_header.page_size;
        let mut pages = Vec::new();
        if pgsz_src >= pgsz_dest || pgsz_src == 0 {
            return pages;
        }
        let total_bytes = u64::from(n_src_pages.max(1)) * u64::from(pgsz_src);
        let pb_off = self.lock_geometry.pending_byte_offset();
        let mut off = pb_off + u64::from(pgsz_src);
        let end = (pb_off + u64::from(pgsz_dest)).min(total_bytes);
        while off < end {
            pages.push((off / u64::from(pgsz_src)) as Pgno + 1);
            off += u64::from(pgsz_src);
        }
        pages
    }

    /// Commits the active write transaction (or releases read lock if in read transaction),
    /// returning to `TransactionState::Open` (`LockLevel::NoLock`).
    pub fn commit(&mut self) -> Result<()> {
        self.commit_retaining_read(false)
    }

    /// Alias for [`Self::commit_retaining_read`] matching `end_write(retain_read)` lifecycle separation.
    pub fn end_write(&mut self, retain_read: bool) -> Result<()> {
        self.commit_retaining_read(retain_read)
    }

    /// Normalizes `.db` and WAL lock state when ending a write transaction (`Write -> Read` or
    /// `Write -> Open`) or ending a read transaction (`Read -> Read` or `Read -> Open`), matching
    /// `pager_end_transaction` (`pager.c:2209-2214`) and `pager_unlock` (`pager.c:1901-1940`).
    fn finish_tx_to_read_or_open(&mut self, retain_read: bool) -> Result<()> {
        if !retain_read {
            self.release_mapped_pages();
        }
        if self.use_wal() {
            if self.locking_mode == LockingMode::Normal
                && self.wal.as_mut().unwrap().exclusive_mode_transition(0)?
            {
                self.unlock_db_file(LockLevel::Shared)?;
            }
            if retain_read {
                self.set_state(TransactionState::Read);
            } else {
                self.wal.as_mut().unwrap().end_read_transaction()?;
                self.set_state(TransactionState::Open);
            }
            return Ok(());
        }

        if self.locking_mode == LockingMode::Normal {
            if retain_read {
                self.unlock_db_file(LockLevel::Shared)?;
                self.set_state(TransactionState::Read);
            } else {
                self.release_retained_delete_journal(false);
                if self.uses_persistent_rollback_journal() {
                    let _ = self.close_journal_before_unlock();
                }
                // pager_unlock() has no result (pager.c:1952-1955): a failed xUnlock only makes
                // the lock UNKNOWN_LOCK in the ERROR state; the pager is OPEN again either way.
                let _ = self.unlock_db_file(LockLevel::NoLock);
                self.set_state(TransactionState::Open);
            }
        } else if retain_read {
            self.set_state(TransactionState::Read);
        } else {
            self.set_state(TransactionState::Open);
        }
        Ok(())
    }

    /// Commits/finalizes any active write transaction while retaining `LockLevel::Shared`
    /// (`TransactionState::Read`) for remaining active readers (`Write -> Read`).
    pub fn downgrade_to_read(&mut self) -> Result<()> {
        self.ensure_not_closed()?;
        match self.state {
            TransactionState::Open => Ok(()),
            TransactionState::Read => self.finish_tx_to_read_or_open(true),
            TransactionState::Write => self.commit_retaining_read(true),
        }
    }

    /// Releases `LockLevel::Shared` (`Read -> Open/NoLock`, or `WAL_READ_LOCK` in WAL mode) when
    /// no active reader remains. Does not abort an active `Write` transaction.
    pub fn end_read_if_unused(&mut self) -> Result<()> {
        if self.pager_error.is_some() {
            if self.state != TransactionState::Write {
                self.end_error_transaction(false);
            }
            return Ok(());
        }
        self.ensure_not_closed()?;
        if self.state == TransactionState::Read {
            self.finish_tx_to_read_or_open(false)?;
        }
        Ok(())
    }

    fn end_error_transaction(&mut self, retain_read: bool) -> VacuumErrorCleanup {
        self.state = TransactionState::Read;
        if retain_read {
            return VacuumErrorCleanup::Incomplete;
        }
        self.error_unlock_pending = true;
        self.release_transient();
        self.release_page1();
        self.unlock_error_if_unused()
    }

    /// pager_unlock closes the rollback journal before releasing the database
    /// lock unless a PERSIST/TRUNCATE journal cannot be removed while open.
    fn close_journal_before_unlock(&mut self) -> Result<()> {
        if self.journal_file.is_none() {
            return Ok(());
        }
        let keep_journal = self.uses_persistent_rollback_journal()
            && self.file.as_deref().is_some_and(|file| {
                file.device_characteristics() & sqliters_vfs::IOCAP_UNDELETABLE_WHEN_OPEN != 0
            });
        if !keep_journal && let Some(mut journal) = self.journal_file.take() {
            journal.close()?;
        }
        Ok(())
    }

    /// pagerUnlockAndRollback: ERROR suppresses playback through the failed
    /// transaction. Leave a disk journal intact for a new shared-lock attempt.
    #[cold]
    fn unlock_error_if_unused(&mut self) -> VacuumErrorCleanup {
        if self.cache.n_ref_sum != 0 || !self.mapped_pages.is_empty() {
            return VacuumErrorCleanup::Incomplete;
        }
        let mut journal_closed = true;
        self.error_unlock_pending = false;
        self.pager_error = None;
        let pending_mode = self.pending_sql_journal_mode.take();
        if pending_mode.is_some() {
            // The next shared-lock acquisition reads the authoritative header
            // after the existing pager error and rollback-journal cleanup.
            self.suppress_auto_wal = false;
        }
        if self.db_kind == DatabaseKind::PrivateTemporary
            && !self.is_memdb_backing
            && self.journal_started_in_tx
            && self.journal_file.is_some()
        {
            // pager_unlock() (pager.c:1970-1978): "if( pPager->tempFile==0 ){...}else{ eState =
            // (isOpen(pPager->jfd) ? PAGER_OPEN : PAGER_READER); } errCode = SQLITE_OK": the
            // cache is kept and the open journal is what the next sqlite3PagerSharedLock() plays
            // back (pager.c:5361-5447: a temp pager's eLock is EXCLUSIVE, so bHotJournal stays 1)
            self.temp_journal_replay_pending = true;
            self.set_state(TransactionState::Open);
            self.invalidate_mapping();
            self.reader_snapshot_held = false;
            return VacuumErrorCleanup::Released;
        }
        if self.journal_mode == JournalMode::Memory && self.journal_started_in_tx {
            // An in-memory journal cannot be recovered after it is discarded.
            self.state = TransactionState::Write;
            let _ = self.rollback_inner(false, None);
        }
        if self.journal_mode == JournalMode::Off
            && let Some(transition) = pending_mode
            && transition.target == JournalMode::Wal
        {
            self.journal_mode = transition.previous;
        }
        if let Some(wal) = self.wal.as_mut() {
            let _ = wal.end_read_transaction();
        } else if self.locking_mode == LockingMode::Normal {
            journal_closed = self.close_journal_before_unlock().is_ok();
            self.error_lock_unknown = self.unlock_db_file(LockLevel::NoLock).is_err();
        }
        if self.db_kind == DatabaseKind::PrivateTemporary {
            // TEMP keeps its private cache. It may contain pages with no
            // backing file, including pages from earlier transactions.
            if !self.journal_started_in_tx || self.journal_mode == JournalMode::Memory {
                self.set_state(TransactionState::Read);
            } else {
                self.set_state(TransactionState::Open);
            }
        } else {
            self.pcache_reset();
            self.bump_data_version();
            self.header_loaded = false;
            self.page_size_fixed = false;
            self.change_count_done = false;
            self.set_state(TransactionState::Open);
        }
        self.invalidate_mapping();
        self.reader_snapshot_held = false;
        self.journal_off = 0;
        self.journal_hdr = 0;
        self.set_super = false;
        self.journal_started_in_tx = false;
        self.db_file_modified = false;
        self.cache_modified = false;
        self.change_counter_bumped = false;
        self.commit_phase_one_done = false;
        self.pending_byte_copy = None;
        self.staged_raw_copy = false;
        self.tx_journaled.clear_all();
        self.release_all_savepoints();
        self.notify_backup_restart();
        if !journal_closed {
            VacuumErrorCleanup::Incomplete
        } else if self.error_lock_unknown {
            VacuumErrorCleanup::LockUnknown
        } else {
            VacuumErrorCleanup::Released
        }
    }

    /// Appends a super-journal trailer to the open rollback journal (`writeSuperJournal` in
    /// `sqlite/src/pager.c:1752-1816`).
    ///
    /// No-op when `super_name` is `None`/empty, `self.set_super` is already set, WAL mode is
    /// active, `self.journal_mode` is `Memory` or `Off`, or no rollback journal file is open.
    pub fn write_super_journal(&mut self, super_name: Option<&str>) -> Result<()> {
        let Some(z_super) = super_name else {
            return Ok(());
        };
        // (e1c5821, f44e342) `pPager->zJournal==0`: a TEMP database has no filename, so its
        // journal has no name and is never listed in the super-journal.
        if self.journal_path.is_none()
            || z_super.is_empty()
            || self.set_super
            || self.use_wal()
            || matches!(self.journal_mode, JournalMode::Memory | JournalMode::Off)
            || self.journal_file.is_none()
        {
            return Ok(());
        }
        if !super_journal::is_super_journal_name(z_super) {
            return Err(SqliteError::misuse(format!(
                "invalid super-journal filename: {z_super}"
            )));
        }

        self.set_super = true;
        if self.synchronous >= 2 {
            self.journal_off =
                super_journal::journal_hdr_offset(self.journal_off, self.journal_sector_size);
        }
        let i_hdr_off = self.journal_off;
        let name_bytes = z_super.as_bytes();
        let n_super = u32::try_from(name_bytes.len())
            .map_err(|_| SqliteError::misuse("super-journal filename length overflow"))?;
        let cksum = super_journal::super_journal_checksum(name_bytes);
        let sj_pgno = self.lock_geometry.sj_pgno(self.tx_orig_header.page_size);

        let jfd = self.journal_file.as_deref().expect("checked Some");
        jfd.write_at(&sj_pgno.to_be_bytes(), i_hdr_off)?;
        jfd.write_at(name_bytes, i_hdr_off + 4)?;
        jfd.write_at(&n_super.to_be_bytes(), i_hdr_off + 4 + u64::from(n_super))?;
        jfd.write_at(&cksum.to_be_bytes(), i_hdr_off + 8 + u64::from(n_super))?;
        jfd.write_at(&JOURNAL_MAGIC, i_hdr_off + 12 + u64::from(n_super))?;

        self.journal_off = i_hdr_off + u64::from(n_super) + 20;
        let jrnl_size = jfd.file_size()?;
        if jrnl_size > self.journal_off {
            jfd.truncate(self.journal_off)?;
        }
        Ok(())
    }

    /// Executes Phase 1 of a two-phase commit (`sqlite3PagerCommitPhaseOne` in
    /// `sqlite/src/pager.c:6527-6746`):
    ///
    /// - No-op in `TransactionState::Open` or `TransactionState::Read`.
    /// - In WAL mode: appends dirty cache pages as a commit frame batch to `-wal` and marks cache
    ///   pages clean (deferring `end_write_transaction` and lock downgrade to [`Self::commit_phase_two`]).
    /// - In rollback-journal mode: bumps Page 1's change counter, acquires `LockLevel::Exclusive`,
    ///   writes the optional `super_journal` trailer **before** syncing `<db>-journal`, flushes
    ///   dirty pages to `.db`, truncates `.db` if needed, syncs `.db`, and marks cache pages clean.
    pub fn commit_phase_one(&mut self, super_journal: Option<&str>) -> Result<()> {
        self.commit_phase_one_inner(super_journal, None)
    }

    /// Reports an exact database write failure after the ordinary VACUUM journal was synced.
    #[doc(hidden)]
    pub fn commit_phase_one_for_vacuum(&mut self, failed_db_write: &mut bool) -> Result<()> {
        self.commit_phase_one_inner(None, Some(failed_db_write))
    }

    fn commit_phase_one_inner(
        &mut self,
        super_journal: Option<&str>,
        failed_db_write: Option<&mut bool>,
    ) -> Result<()> {
        self.ensure_not_closed()?;
        if self.state != TransactionState::Write || self.commit_phase_one_done {
            return Ok(());
        }

        if self.use_wal() {
            self.release_transient();
            self.db_size = self.page_count;
            let lock_byte_pgno = self.lock_byte_page();
            let has_dirty_pages = self.cache.any_dirty_upto(self.page_count, lock_byte_pgno);
            let needs_db_flush = self.cache_modified
                || has_dirty_pages
                || self.page_count != self.tx_orig_page_count;

            if needs_db_flush && self.page_count > 0 {
                let p1_already_dirty = self.cache.is_dirty(1);
                // A WAL may be attached to a rollback-format database (e.g. a
                // persistent WAL after switching back to rollback mode, or RBU's
                // *-oal/*-wal files). Per pager.c/btree.c:11725, pagerWalFrames
                // never upgrades page-1 bytes 18-19 from (1, 1) to (2, 2); only
                // sqlite3BtreeSetVersion (PRAGMA journal_mode=wal) or newDatabase does.
                let retained_rollback_header =
                    self.header.write_version == 1 && self.header.read_version == 1;
                let needs_wal_header = !retained_rollback_header
                    && (self.header.write_version != 2 || self.header.read_version != 2);
                // Ticket 2d1a5c67dfc2 requires a commit frame when every dirty
                // page spilled before commit. A size change updates page one too.
                let must_write_p1 = p1_already_dirty
                    || !has_dirty_pages
                    || self.page_count != self.tx_orig_page_count
                    || needs_wal_header;
                if must_write_p1 {
                    self.dv_wal_page1_written = true;
                    let p1_slot = self.mark_page_writable(1)?;
                    if !retained_rollback_header
                        && !self.pending_sql_journal_mode.is_some_and(|transition| transition.previous == JournalMode::Wal)
                    {
                        self.header.write_version = 2;
                        self.header.read_version = 2;
                    }
                    if self.page1_raw.as_ref().is_none_or(|(_, n)| *n != self.page_count) {
                        self.header.database_size_pages = self.page_count;
                    }
                    if !self.change_counter_bumped {
                        // `pagerWalFrames` → `pager_write_changecounter`: `dbFileVers + 1`.
                        // `dbFileVers` is not advanced by a WAL commit.
                        self.header.change_counter = self.db_file_vers_cc.wrapping_add(1);
                        self.header.version_valid_for = self.header.change_counter;
                        self.header.sqlite_version_number = SQLITE_VERSION_NUMBER;
                        self.change_counter_bumped = true;
                    }

                    self.stamp_page1_header(p1_slot);
                }

                // `sqlite3PcacheDirtyList`; pagerWalFrames(isCommit): "there is no point in
                // writing any pages with page numbers greater than nTruncate into the WAL".
                let mut dirty_pgnos = self.cache.dirty_pgnos_sorted();
                // (the trace counts the list as `sqlite3PcacheDirtyList` hands it over)
                let _n_list = dirty_pgnos.len();
                dirty_pgnos.retain(|&p| p <= self.page_count && p != lock_byte_pgno);
                pcache::pctr!(
                    self.cache,
                    "TR|pc|walfr|c={} n={} first={} commit=1 trunc={}",
                    self.cache.tr_id,
                    _n_list,
                    dirty_pgnos.first().copied().unwrap_or(0),
                    self.page_count
                );
                self.a_stat[PAGER_STAT_WRITE] += dirty_pgnos.len() as u64;

                let ps = self.header.page_size;
                let w_sync = self.wal_sync_flags();
                let c_sync = self.ckpt_sync_flags();
                // Keep the extent of an existing committed WAL snapshot
                // when a logical header has fewer pages. Real shrink and raw
                // image copies still publish their chosen image size.
                let extent = if self.db_kind == DatabaseKind::NamedDisk
                    && self.journal_mode == JournalMode::Wal
                    && !self.image_truncated
                    && !self.staged_raw_copy
                    && self.page_count >= self.tx_orig_page_count
                {
                    self.page_count.max(self.wal.as_ref().expect("use_wal checked").db_size())
                } else {
                    self.page_count
                };
                let effective_n_truncate = if extent == lock_byte_pgno {
                    extent - 1
                } else {
                    extent
                };

                {
                    let db_f = self
                        .file
                        .as_deref()
                        .ok_or_else(|| SqliteError::misuse("NamedDisk missing file"))?;
                    let wal = self.wal.as_mut().expect("use_wal checked");
                    let inputs: Vec<WalFrameInput<'_>> = dirty_pgnos
                        .iter()
                        .map(|&pgno| WalFrameInput {
                            pgno,
                            data: self.cache.get_data(pgno).expect("dirty page exists"),
                        })
                        .collect();
                    wal.write_frames(
                        db_f,
                        ps,
                        &inputs,
                        effective_n_truncate,
                        true,
                        w_sync,
                        c_sync,
                    )?;
                }
                // pager.c:3302-3306: `sqlite3BackupUpdate` for every frame written
                self.publish_wal_frames_to_backups(&dirty_pgnos);

                // sqlite3PcacheCleanAll (the cache is cut back to the database size when the
                // transaction ends).
                self.cache.clean_all();
                self.cache.truncate(self.page_count);
            } else if self.page_count == 0 {
                self.wal
                    .as_mut()
                    .expect("use_wal checked")
                    .undo(|_| Ok(()))?;
            }

            self.commit_phase_one_done = true;
                return Ok(());
        }

        self.release_transient();
        // (`sqlite3BtreeCommitPhaseOne`: "if( pBt->bDoTruncate ) sqlite3PagerTruncateImage(..)")
        // A backup into a larger page size does not call sqlite3PagerTruncateImage()
        // (backup.c:512-546): `Pager.dbSize` stays the size the journalled pages made it.
        if !self.pending_byte_copy.as_ref().is_some_and(|pending| pending.early_truncate) {
            self.db_size = self.page_count;
        }
        let lock_byte_pgno = self.lock_byte_page();
        if self.db_kind == DatabaseKind::PrivateTemporary && !self.is_memdb_backing
            && (!self.cache_modified || self.file.is_none() || self.cache.percent_dirty() < 25)
        {
            // pagerFlushOnCommit / CommitPhaseOne: dirty TEMP pages remain in
            // cache until spill; a later transaction must journal them anew.
            if self.cache_modified { self.notify_backup_restart(); }
            self.commit_phase_one_done = true;
            return Ok(());
        }
        let has_dirty_pages = self.cache.any_dirty_upto(self.page_count, lock_byte_pgno);
        let needs_db_flush = self.cache_modified
            || has_dirty_pages
            || self.page_count != self.tx_orig_page_count
            || self.pending_byte_copy.is_some();

        if self.is_memdb_backing && self.cache_modified {
            // `sqlite3PagerCommitPhaseOne` (pager.c:6554-6560): "If this is an in-memory db
            // ... any backup in progress needs to be restarted." C does not feed the changed
            // pages of an in-memory source to its backups, it restarts them at page 1 (before
            // any page is written, so the copy into the memory file below publishes nothing).
            // C returns before that when no page became writable
            // (`if( pPager->eState<PAGER_WRITER_CACHEMOD ) return SQLITE_OK;`).
            self.notify_backup_restart();
        }
        if needs_db_flush {
            // pager.c:6648-6656 (`SQLITE_ENABLE_BATCH_ATOMIC_WRITE`): use batch-atomic commit
            // when the device supports SQLITE_IOCAP_BATCH_ATOMIC, synchronous > 0, no super-journal,
            // and the rollback journal is still entirely in memory.
            #[cfg(feature = "batch-atomic-write")]
            let mut b_batch = super_journal.is_none()
                && self.db_kind == DatabaseKind::NamedDisk
                && !self.is_memdb_backing
                && !self.pager_no_sync()
                && self.pending_byte_copy.is_none()
                && self.file.as_deref().is_some_and(|f| {
                    f.device_characteristics() & sqliters_vfs::IOCAP_BATCH_ATOMIC != 0
                })
                && self
                    .journal_file
                    .as_deref()
                    .is_some_and(VfsFile::is_in_memory_journal);
            #[cfg(not(feature = "batch-atomic-write"))]
            let b_batch = false;

            // pager.c:6658-6716: decide whether atomic-write direct change-counter update applies
            // (`SQLITE_ENABLE_ATOMIC_WRITE`), or materialize an in-memory journal onto disk.
            #[cfg(feature = "atomic-write")]
            let atomic_direct = if !b_batch {
                let single_dirty = self.cache.dirty_pgnos_sorted().len() <= 1;
                let can_direct = super_journal.is_none()
                    && self.journal_file.is_some()
                    && self.db_kind == DatabaseKind::NamedDisk
                    && !self.is_memdb_backing
                    && self.pending_byte_copy.is_none()
                    && self.page_count > 0
                    && self.db_file_size > 0
                    && self.journal_off == self.jrnl_buffer_size() as u64
                    && self.page_count >= self.tx_orig_page_count
                    && single_dirty;
                if !can_direct {
                    if let Some(jfd) = &self.journal_file {
                        jfd.journal_create()?;
                    }
                }
                can_direct
            } else {
                false
            };
            #[cfg(not(feature = "atomic-write"))]
            let atomic_direct = false;

            #[cfg(all(not(feature = "atomic-write"), feature = "batch-atomic-write"))]
            if super_journal.is_some() {
                if let Some(jfd) = &self.journal_file {
                    jfd.journal_create()?;
                }
            }

            // Bump file change counter & version_valid_for on Page 1 (at most once per tx
            // so retrying `commit` after `SQLITE_BUSY` does not double-increment).
            // Skip overwriting Page 1 header when `pending_byte_copy` is active so Page 1
            // retains its serialized `pgsz_src` header while `self.header` remains `pgsz_dest`.
            if !b_batch
                && self.page_count > 0
                && self.pending_byte_copy.is_none()
                && (!self.change_count_done
                    || self.cache.is_dirty(1)
                    || self.page_count != self.tx_orig_page_count)
            {
                if atomic_direct {
                    // pager.c:6465-6506 (`pager_incr_changecounter(pPager, 1)`): direct-write
                    // page 1 without marking it writable in the journal.
                    let p1_slot = self.ensure_page_cached(1)?;
                    if self.page1_raw.as_ref().is_none_or(|(_, n)| *n != self.page_count) {
                        self.header.database_size_pages = self.page_count;
                    }
                    if !self.change_counter_bumped && !self.change_count_done {
                        self.header.change_counter = self.db_file_vers_cc.wrapping_add(1);
                        self.header.version_valid_for = self.header.change_counter;
                        self.header.sqlite_version_number = SQLITE_VERSION_NUMBER;
                        self.change_counter_bumped = true;
                    }
                    self.stamp_page1_header(p1_slot);
                    let page1_bytes = self.cache.entry_data(p1_slot).to_vec();
                    self.db_file()?.write_at(&page1_bytes, 0)?;
                    self.a_stat[PAGER_STAT_WRITE] += 1;
                    self.db_file_vers_cc =
                        u32::from_be_bytes(page1_bytes[24..28].try_into().unwrap());
                    self.db_file_vers.copy_from_slice(&page1_bytes[24..40]);
                    self.change_count_done = true;
                } else {
                    let p1_slot = self.mark_page_writable(1)?;
                    if self.page1_raw.as_ref().is_none_or(|(_, n)| *n != self.page_count) {
                        self.header.database_size_pages = self.page_count;
                    }
                    if !self.change_counter_bumped && !self.change_count_done {
                        // `pager_incr_changecounter` → `pager_write_changecounter`:
                        // `dbFileVers + 1`; `pager_write_pagelist` then copies page 1's bytes
                        // 24..39 back into `dbFileVers`.
                        self.header.change_counter = self.db_file_vers_cc.wrapping_add(1);
                        self.header.version_valid_for = self.header.change_counter;
                        self.header.sqlite_version_number = SQLITE_VERSION_NUMBER;
                        self.change_counter_bumped = true;
                    }

                    self.stamp_page1_header(p1_slot);
                }
            } else if b_batch
                && self.page_count > 0
                && (!self.change_count_done
                    || self.cache.is_dirty(1)
                    || self.page_count != self.tx_orig_page_count)
            {
                let p1_slot = self.mark_page_writable(1)?;
                if self.page1_raw.as_ref().is_none_or(|(_, n)| *n != self.page_count) {
                    self.header.database_size_pages = self.page_count;
                }
                if !self.change_counter_bumped && !self.change_count_done {
                    self.header.change_counter = self.db_file_vers_cc.wrapping_add(1);
                    self.header.version_valid_for = self.header.change_counter;
                    self.header.sqlite_version_number = SQLITE_VERSION_NUMBER;
                    self.change_counter_bumped = true;
                }
                self.stamp_page1_header(p1_slot);
            }

            if self.page_count > 0 { self.change_count_done = true; }

            // `writeSuperJournal`, then `syncJournal(pPager, 0)`: the EXCLUSIVE lock is taken
            // (a transaction whose cache already wrote pages out holds it), the record count
            // of the last journal section is written and the journal is synced BEFORE the
            // database file is touched.
            self.write_super_journal(super_journal)?;
            self.sync_journal(false)?;

            // `pager_write_pagelist(pPager, sqlite3PcacheDirtyList(..))`: every dirty page in
            // ascending page-number order; pages past the end of the image and pages marked
            // `PGHDR_DONT_WRITE` are skipped.
            let dirty_pgnos = self.cache.dirty_pgnos_sorted();
            #[cfg(feature = "batch-atomic-write")]
            if b_batch {
                // pager.c:6741-6777 (including trunk 1a4affa): attempt F2FS-style batch atomic
                // commit; on SQLITE_IOERR (except IOERR_NOMEM), fall back to rollback journal
                // commit by creating the journal on disk and syncing it BEFORE writing db pages.
                let batch_res: Result<()> = match self.db_file()?.begin_atomic_write() {
                    Ok(()) => {
                        let inner = (|| -> Result<()> {
                            self.pager_write_pagelist(&dirty_pgnos)?;
                            if self.page_count > self.db_file_size {
                                let ps = u64::from(self.header.page_size);
                                let zero_page = vec![0u8; ps as usize];
                                let off = u64::from(self.page_count) * ps - ps;
                                self.db_file()?.write_at(&zero_page, off)?;
                            }
                            self.db_file()?.commit_atomic_write()?;
                            Ok(())
                        })();
                        if inner.is_err() {
                            let _ = self.db_file()?.rollback_atomic_write();
                        }
                        inner
                    }
                    Err(e) => Err(e),
                };
                match batch_res {
                    Ok(()) => {
                        if let Some(mut j) = self.journal_file.take() {
                            let _ = j.close();
                        }
                    }
                    Err(err)
                        if err.code == ErrorCode::IoErr
                            && err.extended_code != extended::SQLITE_IOERR_NOMEM =>
                    {
                        if let Some(jfd) = &self.journal_file {
                            if let Err(je) = jfd.journal_create() {
                                if let Some(mut j) = self.journal_file.take() {
                                    let _ = j.close();
                                }
                                return Err(je);
                            }
                        }
                        b_batch = false;
                        // trunk 1a4affa (pager.c:6770-6773): sync the newly created on-disk
                        // journal BEFORE writing any pages to the database file.
                        self.sync_journal(false)?;
                    }
                    Err(err) => {
                        if let Some(mut j) = self.journal_file.take() {
                            let _ = j.close();
                        }
                        return Err(err);
                    }
                }
            }

            if !b_batch {
                if let Err(error) = self.pager_write_pagelist(&dirty_pgnos) {
                    if let Some(failed) = failed_db_write
                        && self.vacuum_has_synced_delete_journal()
                        && error.code == ErrorCode::IoErr
                        && error.extended_code == extended::SQLITE_IOERR_WRITE
                    {
                        *failed = true;
                    }
                    return Err(error);
                }
            }
            // sqlite3PcacheCleanAll
            self.cache.clean_all();

            let ps = u64::from(self.header.page_size);
            if let Some(ref pending) = self.pending_byte_copy {
                self.cache.shadow.clear();
                if let Some((tail_off, ref tail_bytes)) = pending.post_pending_tail {
                    // backup.c:530-541: "sqlite3OsWrite(pFile, zData, pgszSrc, iOff)" once per source page
                    let pgsz_src = pending.new_header.page_size as usize;
                    for (i, chunk) in tail_bytes.chunks(pgsz_src).enumerate() {
                        self.db_file()?.write_at(chunk, tail_off + (i * pgsz_src) as u64)?;
                    }
                }
                // `backupTruncateFile()` (backup.c:300-310, pgszSrc<pgszDest only): "rc = sqlite3OsFileSize(pFile,
                // &sz); if( rc==SQLITE_OK && sz>iSize ) rc = sqlite3OsTruncate(pFile, iSize)". With
                // pgszSrc>=pgszDest C calls sqlite3PagerTruncateImage(); the file is cut by
                // pager_truncate() when the transaction ends.
                if pending.early_truncate {
                    let target_size = pending.raw_byte_size;
                    let cur = self.db_file()?.file_size()?;
                    if cur > target_size {
                        self.db_file()?.truncate(target_size)?;
                    }
                }
            } else {
                // "If the file on disk is smaller than the database image, use pager_truncate
                // to grow the file here." (A file that is larger is cut back when the
                // transaction ends, after the journal is finalized: `pager_end_transaction`.)
                let effective_disk_pages = if self.page_count == lock_byte_pgno {
                    self.page_count - 1
                } else {
                    self.page_count
                };
                let target_size = u64::from(effective_disk_pages) * ps;
                // "if( pPager->dbSize>pPager->dbFileSize ){ ... rc = pager_truncate(pPager, nNew);"
                // (pager.c:6758): the size of the file is asked only then
                if self.page_count > self.db_file_size {
                    let file = self.db_file()?;
                    let current_size = file.file_size()?;
                    // pager_truncate (pager.c:2768-2777): grow an undersized database file by
                    // writing a zeroed last page at (newSize - szPage) rather than xTruncate.
                    if current_size != target_size {
                        if current_size > target_size {
                            file.truncate(target_size)?;
                        } else if current_size + ps <= target_size {
                            let _ = file.size_hint(target_size);
                            let zero_page = vec![0u8; ps as usize];
                            file.write_at(&zero_page, target_size - ps)?;
                        }
                        self.db_file_size = effective_disk_pages;
                    }
                }
            }

            // sqlite3PagerSync sends the super-journal path before xSync.
            if let Some(name) = super_journal.filter(|name| !name.is_empty())
                && self.db_kind == DatabaseKind::NamedDisk
                && !self.uses_temp_file_semantics()
                && matches!(self.journal_mode, JournalMode::Delete | JournalMode::Persist | JournalMode::Truncate)
                && let Err(error) = self.db_file()?.notify_sync(Some(Path::new(name)))
                && error.extended_code != ErrorCode::NotFound as i32
            {
                return Err(error);
            }

            if !self.is_memdb_backing
                && self.db_kind != DatabaseKind::PrivateTemporary
                && self.synchronous > 0
            {
                self.db_file()?.sync(self.file_sync_flags())?;
            }

            self.cache.truncate(self.page_count);
            self.commit_phase_one_done = true;
        } else if self.locking_mode == LockingMode::Exclusive {
            self.lock_db_file(LockLevel::Exclusive)?;
        }

        Ok(())
    }

    /// Executes Phase 2 of a two-phase commit (`sqlite3PagerCommitPhaseTwo` in
    /// `sqlite/src/pager.c:6764-6802` and `sqlite3BtreeCommitPhaseTwo` in `btree.c:4432-4459`):
    ///
    /// - Finalizes the rollback journal (or releases `WAL_WRITE_LOCK` in WAL mode) and downgrades
    ///   database locks to `Read` (`retain_read == true`) or `Open` (`retain_read == false`).
    /// - When `cleanup_benign` is `true` (post-super-journal-unlink cleanup in `vdbeCommit`), any
    ///   I/O error while cleaning up cold journals or unlocking is absorbed without rolling back
    ///   the already-committed database, and the pager still transitions cleanly out of `Write`.
    pub fn commit_phase_two(&mut self, retain_read: bool, cleanup_benign: bool) -> Result<()> {
        self.commit_phase_two_with_journal_cleanup(retain_read, cleanup_benign, false, None)
    }

    /// The boolean identifies an error finalizing an ordinary VACUUM DELETE
    /// journal, or shrinking the database after successful journal finalization.
    pub fn commit_phase_two_for_vacuum(&mut self) -> (Result<()>, bool) {
        let mut failure = None;
        let result = self.commit_phase_two_with_journal_cleanup(false, false, false, Some(&mut failure));
        (result, failure.is_some())
    }

    fn vacuum_has_synced_delete_journal(&self) -> bool {
        self.db_kind == DatabaseKind::NamedDisk
            && !self.uses_temp_file_semantics()
            && self.journal_mode == JournalMode::Delete
            && self.locking_mode == LockingMode::Normal
            && self.pending_sql_journal_mode.is_none()
            && self.pending_byte_copy.is_none()
            && !self.set_super
            && !self.pager_no_sync()
            && self.db_file_modified
            && self.journal_started_in_tx
            && self.journal_file.is_some()
            && self.journal_path.is_some()
            && self.journal_records_written != 0
            && self.journal_hdr == self.journal_off
    }

    /// Whether ordinary pager ERROR cleanup released the database lock and
    /// invalidated cached pages. A retained journal still requires recovery
    /// under the next read's shared-lock path.
    pub fn vacuum_error_cleanup_completed(&self) -> bool {
        self.vacuum_error_cache_released() && !self.error_lock_unknown
    }

    fn vacuum_error_cache_released(&self) -> bool {
        !self.closed
            && self.state == TransactionState::Open
            && self.pager_error.is_none()
            && !self.error_unlock_pending
            && self.journal_file.is_none()
            && !self.reader_snapshot_held
    }

    /// Preserve the original VACUUM failure until a subsequent storage access
    /// obtains EXCLUSIVE and can safely inspect the disk.
    #[doc(hidden)]
    pub fn defer_vacuum_lock_recovery(&mut self, error: &SqliteError) -> bool {
        if self.vacuum_error_cache_released()
            && self.error_lock_unknown
            && self.db_kind == DatabaseKind::NamedDisk
            && self.locking_mode == LockingMode::Normal
            && self.journal_mode == JournalMode::Delete
            && self.wal.is_none()
            && !self.readonly
            && !self.immutable
            && self.file.is_some()
            && self.journal_path.is_some()
        {
            self.vacuum_lock_error = Some(error.clone());
            true
        } else {
            false
        }
    }

    fn commit_phase_two_with_journal_cleanup(
        &mut self,
        retain_read: bool,
        cleanup_benign: bool,
        remove_transition_journal: bool,
        vacuum_cleanup_failure: Option<&mut Option<VacuumCommitCleanupFailure>>,
    ) -> Result<()> {
        let was_write = self.state == TransactionState::Write;
        let can_commit = self.ensure_not_closed();
        let count_failed_commit = was_write && !cleanup_benign && can_commit.is_ok();
        let result = can_commit.and_then(|()| {
            self.commit_phase_two_inner(retain_read, remove_transition_journal, vacuum_cleanup_failure)
        });
        if result.is_ok() {
            self.reload_after_raw_page1();
        }
        if let Err(ref error) = result {
            // btree.c:4447–4451 skips compensating iDataVersion when the
            // b-tree layer propagates the phase-two error.
            if count_failed_commit {
                self.bump_data_version();
            }
            if was_write {
                self.latch_pager_error(error);
            }
            if cleanup_benign {
                if self.pager_error.is_some() {
                    self.end_error_transaction(retain_read);
                } else {
                    let _ = self.finish_tx_to_read_or_open(retain_read);
                    self.set_state(if retain_read { TransactionState::Read } else { TransactionState::Open });
                }
                return Ok(());
            }
        }
        result
    }

    fn commit_phase_two_inner(
        &mut self,
        retain_read: bool,
        remove_transition_journal: bool,
        vacuum_cleanup_failure: Option<&mut Option<VacuumCommitCleanupFailure>>,
    ) -> Result<()> {
        let was_write = self.state == TransactionState::Write;
        let result = self.commit_phase_two_states(retain_read, remove_transition_journal, vacuum_cleanup_failure);
        if was_write && result.is_ok() {
            // sqlite3BtreeCommitPhaseTwo: pPager->iDataVersion++ in sqlite3PagerCommitPhaseTwo,
            // compensated by p->iBDataVersion-- (data_version keeps the compensated value)
            self.own_commit_versions = self.own_commit_versions.wrapping_add(1);
        }
        result
    }

    fn commit_phase_two_states(
        &mut self,
        retain_read: bool,
        remove_transition_journal: bool,
        mut vacuum_cleanup_failure: Option<&mut Option<VacuumCommitCleanupFailure>>,
    ) -> Result<()> {
        match self.state {
            TransactionState::Open => Ok(()),
            TransactionState::Read => self.finish_tx_to_read_or_open(retain_read),
            TransactionState::Write => {
                if self.use_wal() {
                    self.wal.as_mut().expect("use_wal checked").end_write_transaction()?;
                    if let Some(transition) = self.pending_sql_journal_mode.take() {
                        self.journal_mode = transition.target;
                        self.suppress_auto_wal = false;
                    }
                    self.cache.clean_all();
                    self.cache.truncate(self.page_count);
                    self.set_super = false;
                    self.commit_phase_one_done = false;
                    self.db_file_modified = false;
                    self.cache_modified = false;
                    self.change_counter_bumped = false;
                    self.journal_started_in_tx = false;
                    self.pending_byte_copy = None;
                    self.staged_raw_copy = false;
                                self.tx_journaled.clear_all();
                    self.release_all_savepoints();
                    self.header_loaded = true;
                    self.page_size_fixed = self.page_count > 0;
            
                    if self.locking_mode == LockingMode::Normal
                        && self.db_kind == DatabaseKind::NamedDisk
                        && !self.uses_temp_file_semantics()
                        && let Err(error) = self.notify_commit_phase_two()
                    {
                        // The commit frame is visible and the writer lock has been released.
                        // Retain the reader until upper-layer error cleanup.
                        if self.finish_tx_to_read_or_open(true).is_err() {
                            self.set_state(TransactionState::Read);
                        }
                        return Err(error);
                    }

                    return self.finish_tx_to_read_or_open(retain_read);
                }

                let file_backed_rollback = !self.uses_temp_file_semantics() && self.pending_byte_copy.is_none();
                let disk_rollback = file_backed_rollback
                    && matches!(self.journal_mode, JournalMode::Delete | JournalMode::Persist | JournalMode::Truncate);
                // pager_end_transaction also runs for rollback commits with
                // an in-memory journal or a disabled journal.
                let rollback_without_disk_journal = file_backed_rollback
                    && matches!(self.journal_mode, JournalMode::Memory | JournalMode::Off);
                let normal_rollback = self.locking_mode == LockingMode::Normal
                    && (disk_rollback || rollback_without_disk_journal);
                // sqlite3PagerCommitPhaseTwo skips pager_end_transaction for
                // an EXCLUSIVE PERSIST writer that has not modified the database.
                let notify = normal_rollback
                    || (disk_rollback
                        && (self.journal_mode != JournalMode::Persist || self.cache_modified || self.db_file_modified));
                let finalized = self.finalize_rollback_commit(
                    remove_transition_journal, vacuum_cleanup_failure.as_deref_mut(),
                );
                let notified = if notify && finalized.is_ok() {
                    self.notify_commit_phase_two()
                } else {
                    Ok(())
                };
                // pager_end_transaction attempts SHARED after an earlier
                // error and returns that error first.
                let downgraded = if normal_rollback {
                    self.unlock_db_file(LockLevel::Shared)
                } else {
                    Ok(())
                };
                if downgraded.is_err()
                    && let Some(failure) = vacuum_cleanup_failure
                    && *failure == Some(VacuumCommitCleanupFailure::JournalDelete)
                {
                    *failure = None;
                }
                finalized?;
                if let Err(error) = notified {
                    // The journal is already finalized. An upper-layer
                    // rollback after the notification error ends the reader.
                    self.set_state(TransactionState::Read);
                    return Err(error);
                }
                if downgraded.is_err() {
                    // pager_end_transaction() ends with `pPager->eState = PAGER_READER` whatever
                    // pagerUnlockDb() returned (pager.c:1844); the rollback that follows a failed
                    // commit (sqlite3VdbeHalt -> sqlite3RollbackAll) unlocks the file for good.
                    self.set_state(TransactionState::Read);
                }
                downgraded?;
                if normal_rollback && retain_read {
                    self.set_state(TransactionState::Read);
                    return Ok(());
                }
                self.finish_tx_to_read_or_open(retain_read)
            }
        }
    }

    fn notify_commit_phase_two(&self) -> Result<()> {
        match self.db_file()?.notify_commit_phase_two() {
            Err(error) if error.extended_code == ErrorCode::NotFound as i32 => Ok(()),
            result => result,
        }
    }

    fn finalize_rollback_commit(
        &mut self,
        remove_transition_journal: bool,
        vacuum_cleanup_failure: Option<&mut Option<VacuumCommitCleanupFailure>>,
    ) -> Result<()> {
        let observe_delete_cleanup = vacuum_cleanup_failure.is_some()
            && self.db_kind == DatabaseKind::NamedDisk
            && !self.uses_temp_file_semantics()
            && self.journal_mode == JournalMode::Delete
            && self.locking_mode == LockingMode::Normal
            && self.pending_sql_journal_mode.is_none()
            && !remove_transition_journal
            && self.journal_started_in_tx
            && self.journal_file.is_some()
            && self.journal_path.is_some();
        if remove_transition_journal {
            self.remove_delete_journal()?;
        } else if let Err(error) = self.finalize_journal_after_tx(self.set_super) {
            if let Some(failure) = vacuum_cleanup_failure
                && observe_delete_cleanup
                && !self.set_super
                && self.pending_byte_copy.is_none()
                && error.code == ErrorCode::IoErr
                && error.extended_code == extended::SQLITE_IOERR_DELETE
            {
                *failure = Some(VacuumCommitCleanupFailure::JournalDelete);
            }
            return Err(error);
        }

        if let Some(transition) = self.pending_sql_journal_mode.take() {
            // Later notification or unlock failures must keep the mode committed to page one.
            self.journal_mode = transition.target;
            self.suppress_auto_wal = false;
            if transition.target == JournalMode::Wal {
                self.apply_default_wal_synchronous_if_unset();
            }
        }

        if self.pending_byte_copy.is_none() {
            // `pager_end_transaction`: "else if( rc==SQLITE_OK && bCommit &&
            // pPager->dbFileSize>pPager->dbSize ) rc = pager_truncate(pPager, dbSize)" —
            // a database that became smaller is cut back only now, with the journal
            // already finalized.
            let lock_byte_pgno = self.lock_byte_page();
            let effective_disk_pages = if self.page_count == lock_byte_pgno {
                self.page_count - 1
            } else {
                self.page_count
            };
            let target_size =
                u64::from(effective_disk_pages) * u64::from(self.header.page_size);
            // "else if( rc==SQLITE_OK && bCommit && pPager->dbFileSize>pPager->dbSize )"
            // (pager.c:2212)
            // pager_truncate (pager.c:2761-2765) returns the xFileSize error too, so the
            // size probe is not optional here.
            if self.db_file_size > self.page_count
                && let Some(f) = self.file.as_deref()
                && let Err(error) = f.file_size().and_then(|size| {
                    if size > target_size { f.truncate(target_size) } else { Ok(()) }
                })
            {
                if let Some(failure) = vacuum_cleanup_failure
                    && observe_delete_cleanup
                    && error.code == ErrorCode::IoErr
                {
                    *failure = Some(VacuumCommitCleanupFailure::LateShrink);
                }
                return Err(error);
            }
        }
        if let Some(pending) = self.pending_byte_copy.take() {
            if !pending.early_truncate
                && let Some(f) = self.file.as_deref()
                && f.best_effort_file_size().is_ok_and(|sz| sz > pending.raw_byte_size)
            {
                f.truncate(pending.raw_byte_size)?;
            }
            self.pcache_reset();
            if pending.new_header.page_size != self.header.page_size {
                // The copy changed the page size of the cache
                // (`sqlite3PagerSetPagesize` → `pager_reset()`, pager.c:1833-1837: VACUUM gives
                // the main database its new page size at vacuum.c:399, after the commit, and
                // that restarts the backups of it.)
                self.bump_data_version();
                self.notify_backup_restart();
            }
            self.header = pending.new_header;
            self.configured_auto_vacuum = AutoVacuumMode::from_header(&self.header);
            self.page_count = pending.new_page_count;
            self.next_page_size = None;
        }
        if self.db_kind == DatabaseKind::PrivateTemporary && !self.is_memdb_backing {
            self.cache.clear_writable();
        }
        self.set_super = false;
        self.staged_raw_copy = false;
        self.commit_phase_one_done = false;
        self.db_file_modified = false;
        self.cache_modified = false;
        if self.change_counter_bumped {
            // `pager_write_pagelist`: page 1 reached the database file.
            self.db_file_vers_cc = self.header.change_counter;
        }
        self.change_counter_bumped = false;
        self.journal_started_in_tx = false;
        self.tx_journaled.clear_all();
        self.release_all_savepoints();
        self.header_loaded = true;
        self.page_size_fixed = self.page_count > 0;

        Ok(())
    }

    /// Commits the active transaction. When `retain_read` is `true`, downgrades to
    /// `TransactionState::Read` (retaining `.db` `Shared` and positive `WAL_READ_LOCK(1..=4)` in WAL);
    /// when `false`, transitions to `TransactionState::Open`.
    pub fn commit_retaining_read(&mut self, retain_read: bool) -> Result<()> {
        self.ensure_not_closed()?;
        match self.state {
            TransactionState::Open => Ok(()),
            TransactionState::Read => self.finish_tx_to_read_or_open(retain_read),
            TransactionState::Write => {
                self.commit_phase_one(None)?;
                self.commit_phase_two(retain_read, false)
            }
        }
    }

    /// Rolls back the active transaction, releasing locks back to `TransactionState::Open`.
    pub fn rollback(&mut self) -> Result<()> {
        self.cache.shadow.clear();
        self.rollback_retaining_read(false)
    }

    /// Rolls back the active write transaction, restoring pre-images and original page count
    /// (or discarding dirty disk cache when `JournalMode::Off`), then downgrading to
    /// `TransactionState::Read` (`retain_read == true`) or `TransactionState::Open` (`retain_read == false`).
    pub fn rollback_retaining_read(&mut self, retain_read: bool) -> Result<()> {
        self.rollback_retaining_read_inner(retain_read, None)
    }

    /// Reports cleanup from a certified VACUUM failure. A phase-one write
    /// additionally requires a matching restore-write or restore-sync error.
    #[doc(hidden)]
    pub fn rollback_for_vacuum(&mut self, failed_main_write: bool) -> (Result<()>, VacuumErrorCleanup) {
        let mut observation = VacuumRollbackObservation::default();
        let result = self.rollback_retaining_read_inner(false, Some(&mut observation));
        let cleanup = if failed_main_write && !observation.failed_restore_io {
            VacuumErrorCleanup::Incomplete
        } else {
            observation.cleanup
        };
        (result, cleanup)
    }

    fn rollback_retaining_read_inner(
        &mut self,
        retain_read: bool,
        mut vacuum: Option<&mut VacuumRollbackObservation>,
    ) -> Result<()> {
        self.page1_raw = None;
        if let Some(error) = self.pager_error.clone() {
            let cleanup = self.end_error_transaction(retain_read);
            if let Some(observation) = vacuum {
                observation.cleanup = cleanup;
            }
            return Err(error);
        }
        self.ensure_not_closed()?;
        let was_write = self.state == TransactionState::Write;
        let failed_restore_io = vacuum.as_mut().map(|observation| &mut observation.failed_restore_io);
        let result = self.rollback_inner(retain_read, failed_restore_io);
        if result.is_ok()
            && let Some(transition) = self.pending_sql_journal_mode.take()
        {
            self.suppress_auto_wal = false;
            if transition.target != JournalMode::Wal || self.journal_mode == JournalMode::Off {
                self.journal_mode = transition.previous;
            }
            if transition.keep_mode_after_busy {
                // OP_JournalMode restores the failed slot's mode. Earlier opcodes keep
                // theirs until the next read reopens the actual database format.
                self.sql_journal_mode_after_busy = Some(transition.target);
            }
        }
        if was_write && let Err(ref error) = result {
            self.latch_pager_error(error);
            if self.pager_error.is_some() {
                let cleanup = self.end_error_transaction(retain_read);
                if let Some(observation) = vacuum {
                    observation.cleanup = cleanup;
                }
            }
        }
        result
    }

    fn rollback_inner(
        &mut self,
        retain_read: bool,
        mut failed_restore_io: Option<&mut bool>,
    ) -> Result<()> {
        match self.state {
            TransactionState::Open => Ok(()),
            TransactionState::Read => self.finish_tx_to_read_or_open(retain_read),
            TransactionState::Write => {
                if self.use_wal() {
                    // PagerSavepoint(SAVEPOINT_ROLLBACK, -1), pager.c:3481.
                    self.change_count_done = self.uses_temp_file_semantics();
                    let orig_count = self.tx_orig_page_count;
                    // `pagerRollbackWal` calls `pagerUndoCallback` — which restarts the backups
                    // (`sqlite3BackupRestart`) — once per frame this transaction wrote to the
                    // log and once per page that is dirty in the cache. A transaction that
                    // changed no page (for example a statement that failed on its first row)
                    // restarts nothing.
                    let had_dirty = self.cache.any_dirty();
                    // `pagerUndoCallback` → `readDbPage(1)`: a page 1 that was changed is
                    // re-read, which refreshes `dbFileVers`.
                    let page1_dirty = self.cache.is_dirty(1);
                    let (wrote_frames, undo_error) = self.pager_rollback_wal(orig_count)?;
                    let wal_tx_changed_pages = wrote_frames || had_dirty || self.cache_modified;
                    let page1_restored = page1_dirty || wrote_frames;
                    // `pager_end_transaction`: what is left becomes clean and the cache is cut
                    // back to the database size.
                    self.cache.clean_all();
                    self.cache.truncate(orig_count);

                    self.page_count = orig_count;
                    // pagerRollbackWal(): "pPager->dbSize = pPager->dbOrigSize"
                    self.db_size = orig_count;
                    self.header = self.tx_orig_header.clone();
                    if page1_restored {
                        self.db_file_vers_cc = self.header.change_counter;
                    }
                    self.page_size_fixed = orig_count > 0;
                    self.tx_journaled.clear_all();
                    self.set_super = false;
                    self.commit_phase_one_done = false;
                    self.db_file_modified = false;
                    self.cache_modified = false;
                    self.change_counter_bumped = false;
                    self.journal_started_in_tx = false;
                    self.pending_byte_copy = None;
                    self.staged_raw_copy = false;
                                self.release_all_savepoints();
                    if wal_tx_changed_pages {
                        self.notify_backup_restart();
                    }

                    self.wal
                        .as_mut()
                        .expect("use_wal checked")
                        .end_write_transaction()?;
                    let finished = self.finish_tx_to_read_or_open(retain_read);
                    // sqlite3PagerRollback (pager.c:2532 area): an error from the undo is the
                    // result, "pager_error(pPager, rc)" makes it persistent
                    return match undo_error {
                        Some(error) => Err(error),
                        None => finished,
                    };
                }

                if self.journal_mode == JournalMode::Off {
                    return self.rollback_journal_mode_off(retain_read);
                }

                let disk_rollback = self.db_kind == DatabaseKind::NamedDisk
                    && !self.uses_temp_file_semantics()
                    && self.pending_byte_copy.is_none()
                    && matches!(
                        self.journal_mode,
                        JournalMode::Delete | JournalMode::Persist | JournalMode::Truncate
                    );
                // set_super is set before writing the trailer. Inspect the
                // journal to learn whether a valid pointer was written.
                let super_journal = if disk_rollback && self.set_super
                    && let Some(journal) = self.journal_file.as_deref()
                {
                    super_journal::read_super_journal(
                        journal,
                        super_journal::SUPER_JOURNAL_MAX_PATH_BYTES,
                    )?
                } else {
                    None
                };
                // If the super-journal was unlinked, the commit point has
                // passed, even if its xDelete returned an error (e.g. dir sync).
                let should_replay = match &super_journal {
                    Some(name) => self.vfs.exists(Path::new(name))?,
                    None => true,
                };

                // pager_playback resets this; an empty WRITER_LOCKED rollback
                // only ends the transaction and keeps the retained-lock flag.
                if self.journal_started_in_tx {
                    self.change_count_done = self.uses_temp_file_semantics();
                    // readJournalHdr / end_playback restore page geometry via
                    // sqlite3PagerSetPagesize, which also runs pagerFixMaplimit.
                    self.fix_mmap_limit();
                }
                let orig_count = self.tx_orig_page_count;

                // If the transaction started modifying `.db`, restore the appropriate
                // pre-images and original file size on disk and sync BEFORE finalizing/deleting
                // `<db>-journal`. If any disk operation fails here, keep `<db>-journal` intact on
                // disk so hot-journal recovery can still restore atomicity!
                let mut replayed = false;
                if self.db_file_modified && !self.is_memdb_backing {
                    if should_replay {
                        self.lock_db_file(LockLevel::Exclusive)?;
                        let ps = u64::from(self.tx_orig_header.page_size);
                        let orig_size = u64::from(orig_count) * ps;
                        let mut original_size_restored = false;
                        if disk_rollback
                            && self.locking_mode == LockingMode::Normal
                            && !self.set_super
                            && !self.image_truncated
                            && self.subsavepoints.is_empty()
                            && self.page_count > orig_count
                        {
                            // C pager_playback restores the original size before replaying
                            // the first journal's preimages. Those writes stay within orig_size.
                            let file = self.db_file()?;
                            let size = file.file_size()?;
                            if size > orig_size {
                                file.truncate(orig_size)?;
                            }
                            original_size_restored = size >= orig_size;
                        }
                        // pager_playback: the original size is restored ("pager_truncate",
                        // first header) before the records are played back.
                        if !original_size_restored && self.db_file()?.file_size()? != orig_size {
                            self.db_file()?.truncate(orig_size)?;
                        }
                        self.release_transient();
                        self.playback_live_main_journal(
                            orig_count,
                            true,
                            disk_rollback && !self.pager_no_sync(),
                            disk_rollback && self.set_super,
                            failed_restore_io.as_deref_mut(),
                        )?;
                        replayed = true;
                    }
                    if disk_rollback {
                        self.sync_db_after_playback(failed_restore_io)?;
                    } else if self.db_kind != DatabaseKind::PrivateTemporary && self.synchronous > 0 {
                        self.db_file()?.sync(self.file_sync_flags())?;
                    }
                    self.db_file_modified = false;
                }

                // `pager_playback`: every journalled page that is in the cache gets its
                // original content back (a page the cache has let go is not read again);
                // `pager_end_transaction` then makes every page clean (`sqlite3PcacheCleanAll`)
                // and cuts the cache back to the database size.
                self.release_transient();
                if should_replay {
                    // sqlite3PagerRollback (pager.c:2519-2543): "if( !isOpen(pPager->jfd) ||
                    // pPager->eState==PAGER_WRITER_LOCKED )" only pager_end_transaction runs;
                    // the journal is played back (pager_playback) from WRITER_CACHEMOD on. A
                    // failed writeJournalHdr leaves the pager in WRITER_LOCKED.
                    let writer_locked = disk_rollback && !self.journal_started_in_tx;
                    if !replayed && !writer_locked {
                        // (database file untouched, or a memory database: the cached pages
                        // get their original content back from `jfd` all the same)
                        self.playback_live_main_journal(orig_count, false, false, disk_rollback && self.set_super, None)?;
                    }
                    self.page_count = orig_count;
                    // pager_playback(): "pPager->dbSize = mxPg" (the size in the journal header)
                    self.db_size = orig_count;
                    self.raise_mx_pgno(orig_count); // pager.c:2990
                    self.header = self.tx_orig_header.clone();
                } else {
                }
                if self.db_kind == DatabaseKind::PrivateTemporary && !self.is_memdb_backing {
                    self.cache.clear_writable();
                } else {
                    self.cache.clean_all();
                }
                self.cache.truncate(self.page_count);

                self.page_size_fixed = self.page_count > 0;
                self.tx_journaled.clear_all();
                self.commit_phase_one_done = false;
                self.db_file_modified = false;
                self.cache_modified = false;
                self.change_counter_bumped = false;
                self.pending_byte_copy = None;
                self.staged_raw_copy = false;
                        self.release_all_savepoints();
                // C plays the rollback journal back page by page and feeds each restored page
                // to `sqlite3BackupUpdate()` (`pager_playback_one_page`); a backup is not
                // restarted. The physical playback above publishes the restored images.

                // Preserve the journal on a playback error. Finalize only
                // after the original pages have been restored.
                let has_super = if disk_rollback { super_journal.is_some() } else { self.set_super };
                let finalized = self.finalize_journal_after_tx(has_super);
                let normal_rollback = disk_rollback && self.locking_mode == LockingMode::Normal;
                let downgraded = if normal_rollback {
                    self.unlock_db_file(LockLevel::Shared)
                } else {
                    Ok(())
                };
                if downgraded.is_err() {
                    // pager_end_transaction() ends with `pPager->eState = PAGER_READER`
                    // whatever pagerUnlockDb() returned (pager.c:1844); the btree then still
                    // ends its transaction and unlocks the file (btreeEndTransaction).
                    self.state = TransactionState::Read;
                }
                finalized?;
                downgraded?;
                self.set_super = false;
                self.journal_started_in_tx = false;

                if should_replay && let Some(name) = &super_journal {
                    // pager_end_transaction has already left the pager in READER.
                    self.set_state(TransactionState::Read);
                    if let Err(error) = self.pager_delsuper(name) {
                        if !retain_read && !matches!(error.code, ErrorCode::IoErr | ErrorCode::Full) {
                            let _ = self.finish_tx_to_read_or_open(false);
                        }
                        return Err(error);
                    }
                }
                if normal_rollback && retain_read {
                    self.set_state(TransactionState::Read);
                    return Ok(());
                }
                self.finish_tx_to_read_or_open(retain_read)
            }
        }
    }

    fn rollback_journal_mode_off(&mut self, retain_read: bool) -> Result<()> {
        let was_modified = self.cache_modified || self.db_file_modified || self.cache.any_dirty();

        if self.is_memdb_backing {
            // `pager.c:6850` / `2178`: in `MEMDB` with `journal_mode=OFF`, dirty flags are cleared
            // and the current in-memory pages remain intact!
            if was_modified && self.page_count > 0 {
                self.header.database_size_pages = self.page_count;
                let hdr_copy = self.header.clone();
                if let Some(p1) = self.cache.get_data_mut(1) {
                    hdr_copy.write_into(&mut p1[0..DB_HEADER_SIZE]);
                }
            }
            let ps = u64::from(self.header.page_size);
            self.cache.truncate(self.page_count);
            if let Some(ref db_file) = self.file {
                let lock_byte_pgno = self.lock_byte_page();
                let mut dirty_pgnos = self.cache.dirty_pgnos_sorted();
                dirty_pgnos.retain(|&p| p <= self.page_count && p != lock_byte_pgno);
                for pgno in dirty_pgnos {
                    if let Some(page_data) = self.cache.get_data(pgno) {
                        let offset = u64::from(pgno - 1) * ps;
                        let _ = db_file.write_at(page_data, offset);
                    }
                }
                let target_size = u64::from(self.page_count) * ps;
                let _ = db_file.truncate(target_size);
            }
            self.cache.clean_all();
            self.page_size_fixed = self.page_count > 0;
            self.header_loaded = true;
        } else if self.db_kind == DatabaseKind::PrivateTemporary
            && self.journal_file.is_none()
            && !self.cache_modified
            && !self.db_file_modified
        {
            // WRITER_LOCKED without a page write keeps the private TEMP
            // cache, including dirty pages from earlier transactions.
            self.cache.clear_writable();
        } else if was_modified {
            // Disk DB with `journal_mode=OFF` (`savepoint-13.4`): discard dirty in-memory cache
            // and mark `header_loaded = false` so subsequent reads reload untouched pages from disk!
            self.pcache_reset();
            self.header = self.tx_orig_header.clone();
            self.page_count = 0;
            self.page_size_fixed = false;
            self.header_loaded = false;
        }

        self.commit_phase_one_done = false;
        self.db_file_modified = false;
        self.cache_modified = false;
        self.change_counter_bumped = false;
        self.pending_byte_copy = None;
        self.staged_raw_copy = false;
        self.tx_journaled.clear_all();
        self.release_all_savepoints();
        self.notify_backup_restart();
        self.finalize_journal_after_tx(self.set_super)?;
        self.set_super = false;
        self.journal_started_in_tx = false;

        if retain_read {
            if self.locking_mode == LockingMode::Normal {
                self.unlock_db_file(LockLevel::Shared)?;
            }
            if !self.header_loaded
                && let Err(e) = self.begin_read_under_shared_lock(true, &mut false, &mut false)
            {
                if self.locking_mode == LockingMode::Normal {
                    let _ = self.unlock_db_file(LockLevel::NoLock);
                }
                self.set_state(TransactionState::Open);
                return Err(e);
            }
            self.set_state(TransactionState::Read);
        } else {
            if self.locking_mode == LockingMode::Normal {
                self.unlock_db_file(LockLevel::NoLock)?;
            }
            self.set_state(TransactionState::Open);
        }
        Ok(())
    }

    fn uses_persistent_rollback_journal(&self) -> bool {
        matches!(self.journal_mode, JournalMode::Persist | JournalMode::Truncate)
    }

    fn uses_transaction_end_for_hot_recovery(&self) -> bool {
        self.uses_persistent_rollback_journal()
            || (self.journal_mode == JournalMode::Delete && self.locking_mode == LockingMode::Normal)
    }

    fn keeps_delete_journal(&self) -> bool {
        self.journal_mode == JournalMode::Delete && self.locking_mode == LockingMode::Exclusive
    }

    /// The last reader after EXCLUSIVE -> NORMAL and pager close end the
    /// retained READER transaction (pager.c:2099, 2248). An ERROR pager
    /// can also hold an open journal, so require a retained reader snapshot.
    fn release_retained_delete_journal(&mut self, closing: bool) {
        let delete_mode = self.journal_mode == JournalMode::Delete
            || (closing && self.sql_journal_mode_after_busy == Some(JournalMode::Delete));
        if !delete_mode
            || !self.reader_snapshot_held
            || self.journal_started_in_tx
            || self.pager_error.is_some()
            || !self.file.as_deref().is_some_and(|file| file.lock_level() >= LockLevel::Reserved)
        {
            return;
        }
        if closing && let Some(journal) = self.journal_file.as_deref() {
            // sqlite3PagerClose syncs an open journal before ending the
            // transaction. It leaves the journal in place on error.
            if self.sync_hot_journal(journal).is_err() {
                return;
            }
        }
        // SQLite does not return errors from this reader/close cleanup.
        let _ = self.remove_delete_journal();
    }

    fn remove_delete_journal(&mut self) -> Result<()> {
        self.journal_off = 0;
        if let Some(mut journal) = self.journal_file.take() {
            let in_mem = journal.is_in_memory_journal();
            let _ = journal.close();
            if !in_mem
                && self.db_kind == DatabaseKind::NamedDisk
                && let Some(path) = &self.journal_path
            {
                let extra_sync = self.synchronous == 3
                    || (cfg!(feature = "batch-atomic-write")
                        && self.synchronous > 0
                        && self.file.as_deref().is_some_and(|f| {
                            f.device_characteristics() & sqliters_vfs::IOCAP_BATCH_ATOMIC != 0
                        }));
                self.vfs.delete_existing(path, extra_sync)?;
            }
        }
        Ok(())
    }

    /// pager_end_transaction (pager.c:2117–2161).
    fn finalize_journal_after_tx(&mut self, has_super: bool) -> Result<()> {
        if self.journal_file.is_none() {
            self.journal_off = 0;
            return Ok(());
        }
        if self
            .journal_file
            .as_deref()
            .is_some_and(VfsFile::is_in_memory_journal)
        {
            self.journal_off = 0;
            if let Some(mut journal) = self.journal_file.take() {
                journal.close()?;
            }
            return Ok(());
        }
        if matches!(self.pending_sql_journal_mode,
            Some(SqlJournalModeTransition { target: JournalMode::Wal, .. }))
        {
            return self.remove_delete_journal();
        }
        if self.keeps_delete_journal() || self.journal_mode == JournalMode::Persist {
            let result = self.zero_journal_header(has_super);
            self.journal_off = 0;
            return result;
        }
        match self.journal_mode {
            JournalMode::Wal => Ok(()),
            JournalMode::Delete => self.remove_delete_journal(),
            JournalMode::Memory | JournalMode::Off => {
                self.journal_off = 0;
                if let Some(mut journal) = self.journal_file.take() {
                    journal.close()?;
                }
                Ok(())
            }
            JournalMode::Truncate => {
                let result = (|| {
                    if self.journal_off != 0 && let Some(journal) = self.journal_file.as_deref() {
                        journal.truncate(0)?;
                        if self.synchronous >= 2 && !self.pager_no_sync() {
                            journal.sync(self.file_sync_flags())?;
                        }
                    }
                    Ok(())
                })();
                self.journal_off = 0;
                result
            }
            JournalMode::Persist => unreachable!("handled above"),
        }
    }

    /// zeroJournalHdr (pager.c:1436–1468). The journal is cold once its
    /// header is invalidated, including when the following xSync fails.
    fn zero_journal_header(&self, has_super: bool) -> Result<()> {
        let Some(journal) = self.journal_file.as_deref() else {
            return Ok(());
        };
        if self.journal_off == 0 {
            return Ok(());
        }
        let limit = self.journal_size_limit;
        if self.uses_temp_file_semantics() || has_super || limit == 0 {
            journal.truncate(0)?;
        } else {
            journal.write_at(&[0; JOURNAL_HEADER_CORE_BYTES], 0)?;
        }
        if !self.pager_no_sync() {
            journal.sync(self.data_sync_flags())?;
        }
        if limit > 0 && journal.file_size()? > limit as u64 {
            journal.truncate(limit as u64)?;
        }
        Ok(())
    }

    // ========================================================================
    // Indexed Anonymous Physical Sub-Savepoint Slots (`implementation_plan.md:181-186`)
    // ========================================================================

    /// Returns the number of open physical sub-savepoint slots on this pager.
    #[inline]
    pub fn subsavepoint_depth(&self) -> usize {
        self.subsavepoints.len()
    }

    /// Ensures at least `target_depth` anonymous physical sub-savepoint slots are open **only**
    /// when `self.state == TransactionState::Write`. Never forces `begin_write()` from `Open`/`Read`.
    pub fn ensure_subsavepoints(&mut self, target_depth: usize) -> Result<()> {
        self.ensure_not_closed()?;
        if self.state != TransactionState::Write {
            return Ok(());
        }
        while self.subsavepoints.len() < target_depth {
            let wsp = self.wal.as_ref().map(Wal::savepoint);
            // "aNew[ii].iOffset = (isOpen(jfd) && journalOff>0) ? journalOff : JOURNAL_HDR_SZ"
            let i_offset = if self.journal_off > 0 {
                self.journal_off
            } else {
                u64::from(
                    self.journal_sector_size
                        .max(MIN_JOURNAL_HEADER_BYTES as u32),
                )
            };
            let slot = if let Some(mut reused) = self.sp_slot_pool.pop() {
                reused.orig_page_count = self.page_count;
                reused.orig_header = self.header.clone();
                reused.saved_pages.clear();
                reused.wal_savepoint = wsp;
                reused.truncate_on_release = true;
                reused.journal_off = i_offset;
                reused.hdr_offset = 0;
                reused.i_sub_rec = self.n_sub_rec;
                reused.orig_db_size = self.db_size.max(self.page_count);
                reused
            } else {
                SubsavepointSlot {
                    orig_page_count: self.page_count,
                    orig_header: self.header.clone(),
                    saved_pages: FastPgnoMap::default(),
                    wal_savepoint: wsp,
                    truncate_on_release: true,
                    journal_off: i_offset,
                    hdr_offset: 0,
                    i_sub_rec: self.n_sub_rec,
                    orig_db_size: self.db_size.max(self.page_count),
                }
            };
            self.subsavepoints.push(slot);
        }
        Ok(())
    }

    #[inline]
    fn recycle_subsavepoint_slot(&mut self, sp: SubsavepointSlot) {
        if self.sp_slot_pool.len() < 8 {
            self.sp_slot_pool.push(sp);
        }
    }

    /// Rolls back changes to sub-savepoint `index`, discarding slots above `index` and keeping
    /// slot `index` active (with its page set and records) on the stack. No-op if
    /// `state != Write` or `index >= subsavepoints.len()`.
    pub fn rollback_to_subsavepoint(&mut self, index: usize) -> Result<()> {
        self.cache.shadow.clear();
        self.ensure_not_closed()?;
        if self.state != TransactionState::Write || index >= self.subsavepoints.len() {
            return Ok(());
        }
        self.change_count_done = self.uses_temp_file_semantics();
        self.release_mapped_pages();
        if self.transaction_savepoint && index == 0 && !self.use_wal() && self.journal_started_in_tx {
            // Transaction savepoint rollback uses pSavepoint=NULL, starts at
            // journal offset zero and reads the main-journal header.
            self.fix_mmap_limit();
        }
        self.release_transient();
        // `sqlite3BtreeSavepoint(SAVEPOINT_ROLLBACK)` → `saveAllCursors(pBt, 0, 0)`: no cursor
        // keeps a page across the rollback (only the b-tree's reference on page 1 stays).
        // Holders that still remember references see the new epoch and forget them.
        let keep1 = self.page1_ref;
        if self.cache.release_all_refs(keep1) > 0 {
            self.pcache_epoch = self.pcache_epoch.wrapping_add(1);
        }
        // C keeps one sub-journal for all savepoints and a rollback does not shorten it: the
        // records the inner savepoints wrote stay behind the target's first record and are
        // played back again by the next rollback to the target (`pagerPlaybackSavepoint` reads
        // `iSubRec..nSubRec`; the first record of a page wins). A rollback of the transaction
        // savepoint plays the main journal only.
        // sqlite3PagerSavepoint drops younger slots even when a private
        // TEMP pager in OFF has no journal handle to play back.
        // pager.c:7160: "else if( pagerUseWal(pPager) || isOpen(pPager->jfd) )": journal_mode=OFF
        // opens no journal file, so nothing is played back and `dbSize` stays.
        let skip_playback = !self.use_wal()
            && (self.journal_mode == JournalMode::Off
                || (self.db_kind == DatabaseKind::PrivateTemporary
                    && self.journal_file.is_none()));
        let tx_slot = index < usize::from(self.transaction_savepoint);
        while self.subsavepoints.len() > index + 1 {
            let sp = self.subsavepoints.pop().expect("len checked");
            self.recycle_subsavepoint_slot(sp);
        }
        if skip_playback {
            return Ok(());
        }
        if self.use_wal() {
            if tx_slot {
                // `pagerPlaybackSavepoint(pPager, 0)` in WAL mode is `pagerRollbackWal`: the
                // frames of the transaction are taken back and every page it touched leaves
                // the cache (or is read again).
                let orig_count = self.tx_orig_page_count;
                if let (_, Some(error)) = self.pager_rollback_wal(orig_count)? {
                    return Err(error);
                }
                let sp = &self.subsavepoints[index];
                self.page_count = sp.orig_page_count;
                self.header = sp.orig_header.clone();
                self.commit_phase_one_done = false;
                return Ok(());
            }
            if let Some(mut wsp) = self.subsavepoints[index].wal_savepoint {
                // `sqlite3WalSavepointUndo` comes before the sub-journal is played back.
                self.wal
                    .as_mut()
                    .expect("use_wal checked")
                    .savepoint_undo(&mut wsp)?;
                self.subsavepoints[index].wal_savepoint = Some(wsp);
            }
        }
        let target = self.subsavepoints[index].clone();
        self.apply_subsavepoint_undo(&target, tx_slot)
        // The savepoint stays open with its page set (`pInSavepoint`) and its sub-journal
        // records: a page already in the set is not saved again, and a page fetched
        // NOCONTENT stays exempt from later rollbacks to this savepoint.
        // (C: a savepoint rollback restores the pages in the cache; backups are neither
        // restarted nor updated. The pages stay in the trackers' dirty sets.)
    }

    /// `pagerRollbackWal`: "sqlite3WalUndo(pPager->pWal, pagerUndoCallback, pPager)" and then
    /// `pagerUndoCallback` for every dirty page: a page nobody refers to leaves the cache
    /// (`sqlite3PcacheDrop`), a referenced one is read again (`readDbPage`). Returns whether
    /// the transaction had written frames.
    fn pager_rollback_wal(&mut self, orig_count: Pgno) -> Result<(bool, Option<SqliteError>)> {
        self.cache.shadow.clear();
        self.release_transient();
        let mut reverted_pgnos = Vec::new();
        self.wal.as_mut().expect("use_wal checked").undo(|pgno| {
            reverted_pgnos.push(pgno);
            Ok(())
        })?;
        let wrote_frames = !reverted_pgnos.is_empty();
        // `pPager->dbSize = pPager->dbOrigSize`
        self.page_count = orig_count;
        let mut undo: Vec<Pgno> = reverted_pgnos;
        undo.extend(self.cache.dirty_pgnos_sorted());
        // pagerRollbackWal (pager.c:2532-2556): "while( pList && rc==SQLITE_OK )": the first
        // failing `readDbPage` ends the loop and is the result
        let mut first_error = None;
        for pgno in undo {
            let Some(slot) = self.cache.slot_of(pgno) else {
                continue;
            };
            if first_error.is_some() {
                break;
            }
            if self.cache.n_ref(slot) == 0 {
                self.cache.drop_page(slot);
            } else if pgno <= orig_count {
                self.cache.entries[slot as usize].mem_n_free = -1;
                let read = self.read_db_page(slot, pgno);
                let ok = read.is_ok();
                if let Err(error) = read {
                    first_error = Some(error);
                }
                if pgno == 1 && ok {
                    // `pagerUndoCallback` → `readDbPage`: "if( pgno==1 ) memcpy(&pPager->
                    // dbFileVers, ..)" — the change counter of the committed page 1 is the
                    // one the next commit counts on from.
                    let d = self.cache.entry_data(slot);
                    self.db_file_vers_cc = u32::from_be_bytes([d[24], d[25], d[26], d[27]]);
                    self.db_file_vers.copy_from_slice(&d[24..40]);
                }
            } else {
                self.cache.entries[slot as usize].mem_n_free = -1;
                self.cache.entry_data_mut(slot).fill(0);
            }
        }
        Ok((wrote_frames, first_error))
    }

    /// `pagerPlaybackSavepoint`: the pages saved for `sp` get their images back, each one
    /// once, in the order C reads the records (`pager_playback_one_page`): first the pages
    /// whose image is in the rollback journal (journalled after the savepoint was opened), in
    /// journal order, then the sub-journal records in the order they were written.
    ///
    /// * Where the database file may hold a newer version — the cache has written pages out
    ///   in this transaction (`PAGER_WRITER_DBMOD`) and the record is synced — the image is
    ///   written into the database file.
    /// * Else, a sub-journal page that is not in the cache is fetched without content
    ///   (`SPILLFLAG_ROLLBACK`: nothing is written out for it) and made dirty.
    /// * A page that is in the cache takes the image; it keeps its flags.
    ///
    /// The database size goes back to the savepoint's; pages past it stay in the cache until
    /// the transaction ends (they are not written).
    fn apply_subsavepoint_undo(&mut self, sp: &SubsavepointSlot, is_tx_slot: bool) -> Result<()> {
        self.cache.shadow.clear();
        self.commit_phase_one_done = false;
        self.pending_byte_copy = None;
        self.staged_raw_copy = false;
        self.release_transient();

        let wal = self.use_wal();
        let ps = u64::from(self.header.page_size);
        // pagerPlaybackSavepoint (pager.c:3527-3534, 3543-3564): "Begin by rolling back records
        // from the main journal starting at PagerSavepoint.iOffset", in journal order. Pages
        // past `nOrig` are skipped, each page is played back once (`pDone`).
        let mut done: FastPgnoMap<()> = FastPgnoMap::default();
        let main_recs = if wal { Vec::new() } else { self.read_savepoint_main_records(sp, is_tx_slot)? };
        // pager.c:3571-3583: "Finally, rollback pages from the sub-journal": the records
        // `iSubRec..nSubRec` of `sjfd`, in the order they were written (not for the
        // transaction savepoint, which is no savepoint in C: `pSavepoint` is NULL there).
        let mut sub_recs: Vec<(Pgno, Vec<u8>)> = Vec::new();
        if !is_tx_slot {
            for ii in sp.i_sub_rec..self.n_sub_rec {
                let offset = u64::from(ii) * (4 + ps);
                let Some(sjfd) = self.sjfd.as_ref() else {
                    return Err(SqliteError::with_extended(
                        extended::SQLITE_IOERR_SHORT_READ,
                        ErrorCode::IoErr.as_str(),
                    ));
                };
                // pager_playback_one_page: "read32bits(jfd, *pOffset, &pgno)" and the page
                let mut word = [0u8; 4];
                if sjfd.read_at(&mut word, offset)? != 4 {
                    return Err(SqliteError::with_extended(
                        extended::SQLITE_IOERR_SHORT_READ,
                        ErrorCode::IoErr.as_str(),
                    ));
                }
                let pgno = u32::from_be_bytes(word);
                // (the page is read before any test of `pgno`: pager.c:2380-2385)
                let mut data = vec![0u8; ps as usize];
                if sjfd.read_at(&mut data, offset + 4)? != data.len() {
                    return Err(SqliteError::with_extended(
                        extended::SQLITE_IOERR_SHORT_READ,
                        ErrorCode::IoErr.as_str(),
                    ));
                }
                if pgno == 0 || pgno > sp.orig_page_count {
                    continue;
                }
                sub_recs.push((pgno, data));
            }
        }

        // `pPager->dbSize = pSavepoint->nOrig`
        self.page_count = sp.orig_page_count;
        self.db_size = sp.orig_db_size.max(sp.orig_page_count);
        self.header = sp.orig_header.clone();
        let lock_byte = self.lock_byte_page();
        let no_sync = self.pager_no_sync();
        let mut played: Vec<(u8, u64, Pgno, Vec<u8>)> = Vec::with_capacity(main_recs.len() + sub_recs.len());
        for (end, pgno, img) in main_recs {
            // (`pDone`: a page is played back once)
            if done.insert(pgno, ()).is_none() {
                played.push((0, end, pgno, img));
            }
        }
        for (seq, (pgno, data)) in sub_recs.into_iter().enumerate() {
            if done.insert(pgno, ()).is_none() {
                played.push((1, seq as u64, pgno, data));
            }
        }
        let mut played_page1 = false;
        for (kind, key, pgno, img) in played {
            let img = &img;
            played_page1 |= pgno == 1;
            // (WAL mode: "pPg = 0" — the page is always fetched below.)
            let mut slot = if wal { None } else { self.cache.slot_of(pgno) };
            let is_synced = if kind == 0 {
                no_sync || key <= self.journal_hdr
            } else {
                slot.is_none_or(|s| self.cache.flags(s) & PGHDR_NEED_SYNC == 0)
            };
            if let Some(s) = slot {
                // sqlite3PagerLookup
                self.cache.pcache1_fetch_hit(s);
                self.cache.fetch_finish(s);
            }
            let to_file = !wal && self.file.is_some() && self.db_file_modified && is_synced;
            pcache::pctr!(
                self.cache,
                "TR|pc|pb|c={} pg={} main={} synced={} incache={} state={} o={} h={:08x}",
                self.cache.tr_id,
                pgno,
                u8::from(kind == 0),
                u8::from(is_synced),
                u8::from(slot.is_some()),
                // (`Pager.eState`: PAGER_WRITER_DBMOD once the database file was written)
                if self.db_file_modified { 4 } else { 3 },
                if to_file {
                    "file"
                } else if kind == 1 && slot.is_none() {
                    "load-dirty"
                } else if slot.is_some() {
                    "cache"
                } else {
                    "none"
                },
                pcache::page_hash(img)
            );
            if to_file {
                if pgno != lock_byte {
                    let offset = u64::from(pgno - 1) * ps;
                    if let Err(error) = self.db_file().and_then(|f| f.write_at(img, offset)) {
                        // pager_playback_one_page (pager.c:2532-2556): "if( pPg ){ ...
                        // sqlite3PcacheRelease(pPg) }" runs whatever the write returned
                        if let Some(s) = slot {
                            self.cache.release(s);
                        }
                        return Err(error);
                    }
                    if pgno > self.db_file_size {
                        self.db_file_size = pgno;
                    }
                    Self::publish_backup_page(&self.backup_trackers, pgno, img);
                }
            } else if kind == 1 && slot.is_none() {
                self.do_not_spill |= SPILLFLAG_ROLLBACK;
                let got = self.pager_get(pgno, true);
                self.do_not_spill &= !SPILLFLAG_ROLLBACK;
                let s = got?;
                self.cache.make_dirty(s);
                slot = Some(s);
            }
            if let Some(s) = slot {
                self.cache.entries[s as usize].mem_n_free = -1;
                let d = self.cache.entry_data_mut(s);
                if d.len() == img.len() {
                    d.copy_from_slice(img);
                }
                self.cache.release(s);
            }
            if pgno == 1 {
                self.db_file_vers.copy_from_slice(&img[24..40]);
            }
        }

        if played_page1 {
            // `pager_playback_one_page`: "If this was page 1, then restore the value of
            // Pager.dbFileVers".
            self.db_file_vers_cc = self.header.change_counter;
        }
        if self.page_count == 0 {
            self.page_size_fixed = self.tx_orig_page_count > 0;
        } else {
            let hdr_copy = self.header.clone();
            if let Some(p1) = self.cache.get_data_mut(1) {
                hdr_copy.write_into(&mut p1[0..DB_HEADER_SIZE]);
            }
        }
        Ok(())
    }

    /// sqlite3BtreeSavepoint calls newDatabase after restoring the pager's image.
    /// The low-level pager rollback itself may leave an empty database.
    pub fn initialize_empty_btree_after_savepoint(&mut self) -> Result<()> {
        if self.state == TransactionState::Write && self.page_count == 0 {
            self.initialize_empty_database()?;
        }
        Ok(())
    }

    /// Releases sub-savepoint `index` and any inner slots (`index..`), merging their pre-images
    /// into parent slot `index - 1` when `index > 0`.
    pub fn release_subsavepoint(&mut self, index: usize) -> Result<()> {
        self.ensure_not_closed()?;
        if self.state != TransactionState::Write || index >= self.subsavepoints.len() {
            return Ok(());
        }
        // `sqlite3PagerSavepoint(SAVEPOINT_RELEASE)`: the sub-journal is cut back to the first
        // record of the released savepoint only if `bTruncateOnRelease` is still set. If not,
        // the records stay: a later rollback to an outer savepoint that holds no image of a
        // page itself (fetched NOCONTENT) restores the page from them. The slots are popped
        // innermost first; an outer slot's image of a page is the earlier record.
        let first = usize::from(self.transaction_savepoint);
        let keep_records = index > first && !self.subsavepoints[index].truncate_on_release;
        if index >= first {
            if !keep_records {
                // pager.c:7147-7152: "Only truncate if it is an in-memory sub-journal.":
                // sqlite3OsTruncate(sjfd, (pageSize+4)*iSubRec); "pPager->nSubRec = pRel->iSubRec"
                self.n_sub_rec = self.subsavepoints[index].i_sub_rec;
                if let Some(sjfd) = self.sjfd.as_ref()
                    && sjfd.is_in_memory()
                {
                    let sz = (u64::from(self.header.page_size) + 4) * u64::from(self.n_sub_rec);
                    sjfd.truncate(sz)?;
                }
            }
            if index == first {
                // "If this is a release of the outermost savepoint ... pPager->nSubRec = 0"
                self.n_sub_rec = 0;
            }
        }
        // pager.c:7136-7139: "sqlite3BitvecDestroy(pPager->aSavepoint[ii].pInSavepoint)" for
        // the released slots; the parent's set already holds every page (`addToSavepointBitvecs`).
        while self.subsavepoints.len() > index {
            let sp = self.subsavepoints.pop().expect("len > index");
            self.recycle_subsavepoint_slot(sp);
        }
        Ok(())
    }

    // ========================================================================
    // Explicit Close (`sqlite3PagerClose` with error surfacing)
    // ========================================================================

    /// Explicitly rolls back any active transaction, checkpoints & unlinks WAL/SHM if this is the
    /// last open connection (`sqlite3WalClose`), closes open journal and database file handles,
    /// releases OS locks (and deletes `PrivateTemporary` files via `DELETEONCLOSE`), surfacing the
    /// first error encountered.
    pub fn close(&mut self) -> Result<()> {
        self.close_with_wal_checkpoint(true)
    }

    /// Closes the pager using the connection's WAL checkpoint-on-close policy.
    #[doc(hidden)]
    pub fn close_with_wal_checkpoint(&mut self, checkpoint: bool) -> Result<()> {
        self.close_with_wal_checkpoint_interruptible(checkpoint, None)
    }

    /// [`Self::close_with_wal_checkpoint`] with the connection's interrupt flag: `sqlite3WalClose`
    /// gets `db` "for interrupt flag" (wal.c:2597) and its checkpoint stops on it (wal.c:2396).
    #[doc(hidden)]
    pub fn close_with_wal_checkpoint_interruptible(
        &mut self,
        checkpoint: bool,
        interrupt_flag: Option<&AtomicBool>,
    ) -> Result<()> {
        if self.closed {
            return Ok(());
        }
        // sqlite3PagerClose (pager.c:4261, 4302): "disable_simulated_io_errors(); ...
        // enable_simulated_io_errors();"
        struct SimulatedIoErrorsOff;
        impl SimulatedIoErrorsOff {
            fn new() -> Self {
                disable_simulated_io_errors();
                Self
            }
        }
        impl Drop for SimulatedIoErrorsOff {
            fn drop(&mut self) {
                enable_simulated_io_errors();
            }
        }
        let _simulated_io_errors_off = SimulatedIoErrorsOff::new();

        let idle_rollback = self.state == TransactionState::Open
            && !self.uses_temp_file_semantics()
            && self.pager_error.is_none()
            && !self.journal_started_in_tx
            && !self.use_wal()
            && matches!(self.journal_mode, JournalMode::Delete | JournalMode::Persist | JournalMode::Truncate);
        let idle_wal = self.state == TransactionState::Open
            && self.locking_mode == LockingMode::Normal
            && !self.uses_temp_file_semantics()
            && self.pager_error.is_none()
            && self.use_wal();
        let idle_volatile_journal = self.state == TransactionState::Open
            && self.locking_mode == LockingMode::Normal
            && self.db_kind == DatabaseKind::NamedDisk
            && !self.uses_temp_file_semantics()
            && self.pager_error.is_none()
            && !self.journal_started_in_tx
            && self.journal_file.is_none()
            && !self.use_wal()
            && matches!(self.journal_mode, JournalMode::Memory | JournalMode::Off);
        let mut first_err: Option<SqliteError> = None;
        self.release_mapped_pages();

        if self.state != TransactionState::Open
            && let Err(e) = self.rollback_retaining_read(false)
        {
            // Preserve `<db>-journal` on disk for future hot-journal recovery if rollback failed!
            first_err = Some(e);
            self.set_state(TransactionState::Open);
        }

        if let Some(wal) = self.wal.take() {
            let ckpt_sync = self.ckpt_sync_flags();
            let persist_wal = self.persist_wal;
            if let Some(ref db_fd) = self.file {
                let close = if !checkpoint || (idle_wal && !self.readonly) {
                    let checkpoint_on_close = checkpoint
                        && (self.db_size == 0 || match db_fd.has_moved() {
                            Ok(moved) => !moved,
                            Err(error) => error.extended_code == ErrorCode::NotFound as i32,
                        });
                    wal.close_for_database(db_fd.as_ref(), ckpt_sync, persist_wal, checkpoint_on_close, interrupt_flag)
                } else {
                    wal.close_interruptible(db_fd.as_ref(), ckpt_sync, persist_wal, interrupt_flag)
                };
                if let Err(e) = close && first_err.is_none() {
                    first_err = Some(e);
                }
            } else {
                wal.abort_open();
            }
        }

        if idle_rollback {
            if let Err(e) = self.finish_idle_rollback_close() && first_err.is_none() {
                first_err = Some(e);
            }
        } else {
            self.release_retained_delete_journal(true);
        }
        if let Some(mut jfd) = self.journal_file.take()
            && let Err(e) = jfd.close()
            && first_err.is_none()
        {
            first_err = Some(e);
        }
        self.journal_off = 0;

        if idle_wal || idle_volatile_journal {
            // sqlite3PagerClose calls pager_unlock before closing the database handle.
            let _ = self.unlock_db_file(LockLevel::NoLock);
        }
        if let Some(mut fd) = self.file.take()
            && let Err(e) = fd.close()
            && first_err.is_none()
        {
            first_err = Some(e);
        }

        self.pcache_reset();
        self.release_all_savepoints();
        self.tx_journaled.clear_all();
        self.pending_byte_copy = None;
        self.staged_raw_copy = false;
        self.set_super = false;
        self.commit_phase_one_done = false;
        self.journal_started_in_tx = false;
        self.pending_sql_journal_mode = None;
        self.sql_journal_mode_after_busy = None;
        self.suppress_auto_wal = false;
        self.set_state(TransactionState::Open);
        self.pager_error = None;
        self.vacuum_lock_error = None;
        self.error_unlock_pending = false;
        self.closed = true;

        match first_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    fn finish_idle_rollback_close(&mut self) -> Result<()> {
        // sqlite3PagerClose syncs an open journal before ending a retained
        // reader. On failure leave the journal available for hot recovery.
        let journal_synced = self.journal_file.as_deref()
            .is_none_or(|journal| self.sync_hot_journal(journal).is_ok());
        if journal_synced && self.reader_snapshot_held
            && self.file.as_deref().is_some_and(|db| db.lock_level() >= LockLevel::Reserved)
        {
            if self.journal_mode == JournalMode::Delete {
                self.release_retained_delete_journal(false);
            } else {
                let _ = self.finalize_journal_after_tx(false);
            }
            let _ = self.unlock_db_file(LockLevel::Shared);
        }
        let journal_close = self.close_journal_before_unlock();
        let _ = self.unlock_db_file(LockLevel::NoLock);
        journal_close
    }

    // ========================================================================
    // Rollback Journal Binary Format (`writeJournalHdr`, `syncJournal`, `pager_playback`)
    // ========================================================================

    /// `setSectorSize` / `sqlite3SectorSize` (`pager.c`).
    fn journal_vfs_sector_size(&self) -> u32 {
        let psow = self.file.as_deref().is_some_and(|f| {
            f.device_characteristics() & sqliters_vfs::IOCAP_POWERSAFE_OVERWRITE != 0
        });
        sqliters_types::dtrace!(
            "TR|journal|sector|o={}",
            if self.db_kind != DatabaseKind::NamedDisk {
                "temp-512"
            } else if psow {
                "psow-512"
            } else {
                "vfs-sector-size"
            }
        );
        if self.db_kind != DatabaseKind::NamedDisk || psow {
            return 512;
        }
        let raw = self.file.as_deref().map_or(4096, VfsFile::sector_size);
        if raw < 32 {
            512
        } else {
            raw.min(MAX_JOURNAL_SECTOR_BYTES)
        }
    }

    fn effective_sector_size(&self) -> u32 {
        self.journal_vfs_sector_size()
            .max(MIN_JOURNAL_HEADER_BYTES as u32)
            .next_power_of_two()
    }

    fn journal_checksum(nonce: u32, page_data: &[u8]) -> u32 {
        // Matches `pager_cksum` in `sqlite/src/pager.c`: stride backwards by 200 bytes from page_size - 200.
        let mut cksum = nonce;
        let mut i = page_data.len();
        while i >= 200 {
            i -= 200;
            cksum = cksum.wrapping_add(u32::from(page_data[i]));
        }
        cksum
    }

    fn append_journal_page(&mut self, pgno: Pgno, page_data: &[u8]) -> Result<()> {
        let ps = page_data.len();
        let rec_size = 4 + ps + 4;
        let offset = self.journal_off;
        pcache::pctr!(
            self.cache,
            "TR|pc|pw|c={} pg={} o=journal joff={}",
            self.cache.tr_id,
            pgno,
            offset
        );
        // (`journal_mode = MEMORY`: C keeps the records in memory; here the pre-image map
        // holds them and only the offsets advance.)
        if let Some(ref jfile) = self.journal_file {
            let cksum = Self::journal_checksum(self.journal_nonce, page_data);
            if self.db_kind == DatabaseKind::NamedDisk {
                // pagerAddPageToRollbackJournal writes each field separately.
                jfile.write_at(&pgno.to_be_bytes(), offset)?;
                jfile.write_at(page_data, offset + 4)?;
                jfile.write_at(&cksum.to_be_bytes(), offset + 4 + ps as u64)?;
            } else {
                let mut buf = Vec::with_capacity(rec_size);
                buf.extend_from_slice(&pgno.to_be_bytes());
                buf.extend_from_slice(page_data);
                buf.extend_from_slice(&cksum.to_be_bytes());
                jfile.write_at(&buf, offset)?;
            }
        }
        self.journal_off = offset.saturating_add(rec_size as u64);
        self.journal_records_written += 1;
        self.tx_journaled.grow_to(self.tx_orig_page_count.max(pgno));
        self.tx_journaled.set(pgno)?;
        Ok(())
    }

    /// Safe hot-journal detection and multi-section recovery (`hasHotJournal` + `readJournalHdr` +
    /// `pager_playback` in `sqlite/src/pager.c`), called ONLY while holding at least
    /// `LockLevel::Shared` on the main database file!
    fn recover_hot_journal_under_shared_lock(&mut self) -> Result<bool> {
        self.cache.shadow.clear();
        let Some(jpath) = self.journal_path.clone() else {
            return Ok(false);
        };
        let force_hot = self.error_lock_unknown || self.db_file()?.lock_level() > LockLevel::Shared;
        if !force_hot && !self.has_hot_journal(&jpath)? {
            return Ok(false);
        }
        if self.readonly {
            return Err(SqliteError::with_extended(
                extended::SQLITE_READONLY_ROLLBACK,
                ErrorCode::ReadOnly.as_str(),
            ));
        }

        // Upgrade directly from SHARED -> EXCLUSIVE (pager.c:5364). If
        // xUnlock previously failed, re-lock before trusting the journal.
        self.lock_db_file(LockLevel::Exclusive)?;
        self.error_lock_unknown = false;
        let result = self.play_hot_journal(&jpath);
        if let Err(ref error) = result {
            self.latch_pager_error(error);
            if !self.uses_transaction_end_for_hot_recovery() && self.pager_error.is_some() {
                self.end_error_transaction(false);
            }
        }
        result
    }

    fn has_hot_journal(&mut self, path: &Path) -> Result<bool> {
        let retained_journal = self.journal_file.as_deref().filter(|journal| {
            journal.device_characteristics() & sqliters_vfs::IOCAP_UNDELETABLE_WHEN_OPEN != 0
        });
        let journal_open = retained_journal.is_some();
        if (!journal_open && !self.vfs.exists(path)?) || self.db_file()?.check_reserved_lock()? {
            return Ok(false);
        }

        // hasHotJournal (pager.c:5234–5251): A journal next to an empty
        // database cannot restore data from a previous database at this path.
        // Take RESERVED before deleting it in case another writer appeared.
        if !journal_open && self.db_file()?.file_size()? == 0 {
            if self.lock_db_file(LockLevel::Reserved).is_ok() {
                let _ = self.vfs.delete(path, false);
                if self.locking_mode == LockingMode::Normal {
                    let _ = self.unlock_db_file(LockLevel::Shared);
                }
            }
            return Ok(false);
        }

        if let Some(journal) = retained_journal {
            return Self::journal_first_byte_is_nonzero(journal);
        }
        let mut journal = match self.vfs.open(Some(path), OpenFlags::READONLY | OpenFlags::MAIN_JOURNAL) {
            Ok(journal) => journal,
            // A concurrent commit may have removed the file between access
            // and open. Recheck it under EXCLUSIVE before proceeding.
            Err(error) if error.extended_code == ErrorCode::CantOpen as i32 => return Ok(true),
            Err(error) => return Err(error),
        };
        let hot = Self::journal_first_byte_is_nonzero(journal.as_ref());
        let _ = journal.close();
        hot
    }

    fn journal_first_byte_is_nonzero(journal: &dyn VfsFile) -> Result<bool> {
        let mut first = [0u8; 1];
        match journal.read_at(&mut first, 0) {
            Ok(_) => Ok(first[0] != 0),
            Err(error) if error.extended_code == extended::SQLITE_IOERR_SHORT_READ => Ok(first[0] != 0),
            Err(error) => Err(error),
        }
    }

    fn play_hot_journal(&mut self, jpath: &Path) -> Result<bool> {
        let keep_journal = self.keeps_delete_journal() || self.uses_persistent_rollback_journal();
        let reuse = keep_journal && self.journal_file.is_some();
        if !reuse && !self.vfs.exists(jpath)? {
            if self.locking_mode == LockingMode::Normal {
                self.unlock_db_file(LockLevel::Shared)?;
            }
            return Ok(false);
        }

        let mut jfile = if reuse {
            self.journal_file.take().expect("checked Some")
        } else {
            if let Some(mut journal) = self.journal_file.take() {
                let _ = journal.close();
                self.journal_off = 0;
            }
            let mut journal = self.vfs.open(Some(jpath), OpenFlags::READWRITE | OpenFlags::MAIN_JOURNAL)?;
            if journal.is_readonly() {
                let _ = journal.close();
                return Err(SqliteError::new(ErrorCode::CantOpen, "unable to open database file"));
            }
            journal
        };
        let mut need_cache_reset = true;
        let playback_res = (|| {
            let synced_through = self.sync_hot_journal(jfile.as_ref())?;
            let jsize = jfile.file_size()?;
            let z_super = super_journal::read_super_journal(
                jfile.as_ref(),
                super_journal::SUPER_JOURNAL_MAX_PATH_BYTES,
            )?;
            // A missing super-journal is the commit point of a multi-database
            // transaction. Inspect the trailer and check existence before
            // touching any section header (pager_playback).
            let should_replay = match &z_super {
                Some(name) => self.vfs.exists(Path::new(name))?,
                None => true,
            };
            let read_header = if should_replay {
                if self.uses_persistent_rollback_journal() {
                    self.journal_off = 0;
                }
                self.replay_hot_journal_sections(
                    jfile.as_ref(), jsize, synced_through, &mut need_cache_reset,
                )?
            } else {
                // (trunk d8ab154) pager_playback(): "If the super-journal is gone, the journal
                // is stale. Make pager_end_transaction() truncate or zero it, which it only
                // does when journalOff is non-zero." pPager->journalOff = szJ;
                self.journal_off = jsize;
                false
            };
            self.sync_db_after_playback(None)?;
            Ok((z_super, should_replay, read_header))
        })();

        let (z_super, should_replay, read_header) = match playback_res {
            Ok(result) => result,
            Err(error) => {
                if keep_journal {
                    self.journal_file = Some(jfile);
                } else {
                    let _ = jfile.close();
                }
                return Err(error);
            }
        };

        // pager_end_transaction attempts the downgrade after finalization and
        // gives the first error priority.
        let transaction_end = self.uses_transaction_end_for_hot_recovery();
        let finalized = self.finish_hot_journal(jpath, jfile, z_super.is_some(), read_header);
        let downgraded = if transaction_end && self.locking_mode == LockingMode::Normal {
            self.unlock_db_file(LockLevel::Shared)
        } else {
            Ok(())
        };
        finalized?;
        downgraded?;
        if should_replay && let Some(ref super_name) = z_super {
            self.pager_delsuper(super_name)?;
        }

        if read_header || !should_replay {
            if need_cache_reset {
                self.pcache_reset();
            }
            self.page_size_fixed = false;
            self.header_loaded = false;
        }
        if !transaction_end && self.locking_mode == LockingMode::Normal {
            self.unlock_db_file(LockLevel::Shared)?;
        }
        Ok(true)
    }

    fn replay_hot_journal_sections(
        &mut self,
        journal: &dyn VfsFile,
        jsize: u64,
        synced_through: u64,
        need_cache_reset: &mut bool,
    ) -> Result<bool> {
        // The first size check uses this VFS' sector size. Only a valid first
        // header can change the size used for playback (readJournalHdr).
        if jsize < u64::from(self.journal_vfs_sector_size()) {
            return Ok(false);
        }
        let Some(mut section) = Self::read_hot_section_header(journal, 0)? else {
            return Ok(false);
        };
        let sector_size = Self::read_hot_header_word(journal, 20)?;
        let raw_page_size = Self::read_hot_header_word(journal, 24)?;
        let page_size = if raw_page_size == 0 {
            // Older journals omit the page size. The database header supplies
            // the hint used by SQLite's pager before reading these journals.
            let db = self.db_file()?;
            let mut ps_bytes = [0u8; 2];
            if db.file_size()? >= 18 && db.read_at(&mut ps_bytes, 16)? == ps_bytes.len() {
                decode_db_header_page_size(ps_bytes).unwrap_or(self.header.page_size)
            } else {
                self.header.page_size
            }
        } else {
            raw_page_size
        };
        if !DatabaseHeader::is_valid_page_size(page_size)
            || !(32..=MAX_JOURNAL_SECTOR_BYTES).contains(&sector_size)
            || !sector_size.is_power_of_two()
        {
            return Ok(false);
        }

        let orig_pages = section.original_pages;
        let ps = page_size as usize;
        let mut page = vec![0u8; ps];
        let db = self.db_file()?;
        let original_size = u64::from(orig_pages) * u64::from(page_size);
        let size_on_disk = db.file_size()?;
        // pager_truncate leaves equal sizes alone and extends by writing a
        // zero page when a whole page is missing.
        if size_on_disk > original_size {
            db.truncate(original_size)?;
        } else if original_size - size_on_disk >= u64::from(page_size) {
            let _ = db.size_hint(original_size);
            db.write_at(&page, original_size - u64::from(page_size))?;
        }

        let rec_size = (4 + ps + 4) as u64;
        let hdr_sz = u64::from(sector_size);
        let sj_pgno = self.lock_geometry.sj_pgno(page_size);
        let mut word = [0u8; 4];
        let mut journal_off = hdr_sz;
        'sections: loop {
            // Zero records in a hot journal means an unsynced section. The
            // no-sync sentinel derives the count using the first sector size.
            let nrec = if section.record_count == u32::MAX {
                ((i128::from(jsize) - i128::from(hdr_sz)) / i128::from(rec_size)) as u32
            } else {
                section.record_count
            };
            if *need_cache_reset && nrec != 0 {
                self.pcache_reset();
                self.bump_data_version();
                self.notify_backup_restart();
                *need_cache_reset = false;
            }
            for _ in 0..nrec {
                // A short page-record read ends hot replay (pager_playback).
                if !Self::read_hot_record_part(journal, &mut word, journal_off)?
                    || !Self::read_hot_record_part(journal, &mut page, journal_off + 4)?
                {
                    break 'sections;
                }
                journal_off += rec_size;
                let pgno = u32::from_be_bytes(word);
                if pgno == 0 || pgno == sj_pgno {
                    break 'sections;
                }
                // Hot playback applies duplicate valid records in order.
                if pgno > orig_pages {
                    continue;
                }
                if !Self::read_hot_record_part(journal, &mut word, journal_off - 4)?
                    || Self::journal_checksum(section.checksum_seed, &page) != u32::from_be_bytes(word)
                {
                    break 'sections;
                }
                // pager_playback_one_page only writes a complete record
                // within the extent confirmed by pagerSyncHotJournal.
                if self.pager_no_sync() || journal_off <= synced_through {
                    self.db_file()?
                        .write_at(&page, u64::from(pgno - 1) * u64::from(page_size))?;
                }
            }

            journal_off = journal_off.div_ceil(hdr_sz) * hdr_sz;
            if journal_off.saturating_add(hdr_sz) > jsize {
                break;
            }
            let Some(next_section) = Self::read_hot_section_header(journal, journal_off)? else {
                break;
            };
            section = next_section;
            journal_off += hdr_sz;
        }
        Ok(true)
    }

    /// `pager_playback` (pager.c:2862-3013) for a live rollback of the main journal, reading
    /// `jfd` with `pager_playback_one_page` (pager.c:2355-2520) the way C does: each record is
    /// read from the journal, checked, written to the database file when it is synced
    /// (`write_file`), and copied into the cached page. `pDone` is NULL for a rollback that is
    /// not a savepoint (pager.c:2373), so a page is played back as often as it is recorded.
    fn playback_live_main_journal(
        &mut self,
        orig_count: Pgno,
        write_file: bool,
        check_sync: bool,
        super_read: bool,
        failed_restore_io: Option<&mut bool>,
    ) -> Result<()> {
        // (nothing was journalled: `journal_off == 0`, or the journal was never opened)
        let Some(jfile) = self.journal_file.take() else {
            return Ok(());
        };
        let result = self.playback_live_sections(
            jfile.as_ref(),
            orig_count,
            write_file,
            check_sync,
            super_read,
            failed_restore_io,
        );
        self.journal_file = Some(jfile);
        result
    }

    fn playback_live_sections(
        &mut self,
        jfd: &dyn VfsFile,
        orig_count: Pgno,
        write_file: bool,
        check_sync: bool,
        super_read: bool,
        mut failed_restore_io: Option<&mut bool>,
    ) -> Result<()> {
        // pager_playback: "rc = sqlite3OsFileSize(pPager->jfd, &szJ)"
        let jsize = jfd.file_size()?;
        // pager_playback (pager.c:2920): "rc = readSuperJournal(pPager->jfd, ...)" always runs
        // (its own file size and the read of the length field at szJ-16; the caller already
        // did it when it needed the name).
        if !super_read {
            super_journal::read_super_journal(jfd, super_journal::SUPER_JOURNAL_MAX_PATH_BYTES)?;
        }
        let ps = self.tx_orig_header.page_size as usize;
        let rec_size = (4 + ps + 4) as u64;
        let sj_pgno = self.lock_geometry.sj_pgno(self.tx_orig_header.page_size);
        let mut page = vec![0u8; ps];
        let mut word = [0u8; 4];
        let mut hdr_sz = u64::from(self.journal_sector_size.max(MIN_JOURNAL_HEADER_BYTES as u32));
        let mut off = 0u64;
        loop {
            // readJournalHdr (pager.c:1635-1700): "journalOff + JOURNAL_HDR_SZ > journalSize"
            // is SQLITE_DONE.
            if off + hdr_sz > jsize {
                return Ok(());
            }
            // "if( isHot || iHdrOff!=pPager->journalHdr )": the magic of the header the pager
            // wrote last is not checked (it is zero until the journal is synced).
            if off != self.journal_hdr {
                let mut magic = [0u8; JOURNAL_MAGIC.len()];
                super_journal::read_exact_from_vfs(jfd, &mut magic, off)?;
                if magic != JOURNAL_MAGIC {
                    return Ok(());
                }
            }
            let n_rec_raw = Self::read_hot_header_word(jfd, off + 8)?;
            let cksum_init = Self::read_hot_header_word(jfd, off + 12)?;
            // readJournalHdr (pager.c:1677-1685; trunk 0294463): the third field read is the
            // database size at the start of the transaction (`pDbSize`).
            let db_size = Self::read_hot_header_word(jfd, off + 16)?;
            if db_size > SQLITE_MAX_PGNO {
                return Ok(());
            }
            if off == 0 {
                // "if( pPager->journalOff==0 )": the sector size and the page size of the
                // first header (pager.c:1689-1690, read in this order)
                let sector = Self::read_hot_header_word(jfd, 20)?;
                let page_size = Self::read_hot_header_word(jfd, 24)?;
                if !(32..=MAX_JOURNAL_SECTOR_BYTES).contains(&sector) || !sector.is_power_of_two() {
                    return Ok(());
                }
                // (a page size of zero, written before 3.5.8, means the pager's own)
                if page_size != 0 && !(512..=65536).contains(&page_size) || !page_size.is_power_of_two() && page_size != 0 {
                    return Ok(());
                }
                hdr_sz = u64::from(sector);
            }
            let rec0 = off + hdr_sz;
            // pager_playback: "if( nRec==0xffffffff )" and "if( nRec==0 && !isHot &&
            // pPager->journalHdr+JOURNAL_HDR_SZ(pPager)==pPager->journalOff )"
            let n_rec = if n_rec_raw == u32::MAX || (n_rec_raw == 0 && off == self.journal_hdr) {
                (jsize.saturating_sub(rec0) / rec_size) as u32
            } else {
                n_rec_raw
            };
            let mut pos = rec0;
            for _ in 0..n_rec {
                // pager_playback_one_page: read32bits(jfd, *pOffset, &pgno) and the page
                super_journal::read_exact_from_vfs(jfd, &mut word, pos)?;
                let pgno = u32::from_be_bytes(word);
                super_journal::read_exact_from_vfs(jfd, &mut page, pos + 4)?;
                pos += rec_size;
                // "if( pgno==0 || pgno==PAGER_SJ_PGNO(pPager) ) return SQLITE_DONE"
                if pgno == 0 || pgno == sj_pgno {
                    return Ok(());
                }
                // "if( pgno>(Pgno)pPager->dbSize || sqlite3BitvecTest(pDone, pgno) ) return OK"
                if pgno > orig_count {
                    continue;
                }
                super_journal::read_exact_from_vfs(jfd, &mut word, pos - 4)?;
                // "if( !isSavepnt && pager_cksum(pPager, aData)!=cksum ) return SQLITE_DONE"
                if Self::journal_checksum(cksum_init, &page) != u32::from_be_bytes(word) {
                    return Ok(());
                }
                // "isSynced = pPager->noSync || (*pOffset <= pPager->journalHdr)"
                let synced = !check_sync || pos <= self.journal_hdr;
                if write_file && synced {
                    let offset = u64::from(pgno - 1) * ps as u64;
                    if let Err(error) = self.db_file()?.write_at(&page, offset) {
                        if let Some(failed) = failed_restore_io.as_deref_mut()
                            && self.vacuum_has_synced_delete_journal()
                            && error.code == ErrorCode::IoErr
                            && error.extended_code == extended::SQLITE_IOERR_WRITE
                        {
                            *failed = true;
                        }
                        return Err(error);
                    }
                    // "if( pPager->pBackup ) sqlite3BackupUpdate(pPager->pBackup, pgno, aData)"
                    Self::publish_backup_page(&self.backup_trackers, pgno, &page);
                }
                // "if( pPg ){ memcpy(pData, aData, pageSize); ... if( pgno==1 ) dbFileVers }"
                if pgno == 1 {
                    self.db_file_vers.copy_from_slice(&page[24..40]);
                    self.db_file_vers_cc = u32::from_be_bytes(page[24..28].try_into().unwrap());
                }
                if let Some(d) = self.cache.get_data_mut(pgno)
                    && d.len() == page.len()
                {
                    d.copy_from_slice(&page);
                }
            }
            // readJournalHdr: "pPager->journalOff = journalHdrOffset(pPager)" (next sector)
            off = pos.div_ceil(hdr_sz) * hdr_sz;
        }
    }

    /// The main-journal part of `pagerPlaybackSavepoint` (pager.c:3520-3560): the records
    /// from `PagerSavepoint.iOffset` to `iHdrOffset` (or to the effective end of the journal,
    /// `szJ = Pager.journalOff`), then the records of every later journal section, each read
    /// from `jfd` the way `pager_playback_one_page` does (pager.c:2380-2392). Records of pages
    /// past `nOrig` are skipped there (`pgno>dbSize`); there is no checksum test for a
    /// savepoint (`isSavepnt`). Returns `(end offset, pgno, page image)` in journal order.
    fn read_savepoint_main_records(
        &self,
        sp: &SubsavepointSlot,
        is_tx_slot: bool,
    ) -> Result<Vec<(u64, Pgno, Vec<u8>)>> {
        let mut out = Vec::new();
        let sz_j = self.journal_off;
        let Some(jfd) = self.journal_file.as_deref() else {
            return Ok(out);
        };
        let ps = self.tx_orig_header.page_size as usize;
        let rec_size = (4 + ps + 4) as u64;
        let hdr_sz = u64::from(self.journal_sector_size.max(MIN_JOURNAL_HEADER_BYTES as u32));
        let mut word = [0u8; 4];
        // pager_playback_one_page for one record; `false`: SQLITE_DONE.
        let mut done: FastPgnoMap<()> = FastPgnoMap::default();
        let mut one_page = |pos: &mut u64, out: &mut Vec<(u64, Pgno, Vec<u8>)>| -> Result<bool> {
            super_journal::read_exact_from_vfs(jfd, &mut word, *pos)?;
            let pgno = u32::from_be_bytes(word);
            let mut page = vec![0u8; ps];
            super_journal::read_exact_from_vfs(jfd, &mut page, *pos + 4)?;
            *pos += rec_size;
            if pgno == 0 {
                return Ok(false);
            }
            // "if( pgno>(Pgno)pPager->dbSize || sqlite3BitvecTest(pDone, pgno) ) return OK"
            if pgno > sp.orig_page_count || (!is_tx_slot && done.contains_key(&pgno)) {
                return Ok(true);
            }
            // "if( isMainJrnl ){ rc = read32bits(jfd, (*pOffset)-4, &cksum)" (pager.c:2406-2408);
            // the value is not compared for a savepoint rollback
            super_journal::read_exact_from_vfs(jfd, &mut word, *pos - 4)?;
            done.insert(pgno, ());
            out.push((*pos, pgno, page));
            Ok(true)
        };
        // "iHdrOff = pSavepoint->iHdrOffset ? pSavepoint->iHdrOffset : szJ"
        // `pSavepoint` is NULL for the transaction savepoint: "pPager->journalOff = 0" and every
        // record is read from the first journal header on (pager.c:3526-3535)
        let hdr_off = if is_tx_slot {
            0
        } else if sp.hdr_offset != 0 {
            sp.hdr_offset
        } else {
            sz_j
        };
        let mut pos = if is_tx_slot { 0 } else { sp.journal_off };
        while pos < hdr_off {
            if !one_page(&mut pos, &mut out)? {
                return Ok(out);
            }
        }
        // "Continue rolling back records out of the main journal starting at the first journal
        // header seen and continuing until the effective end of the main journal file."
        while pos < sz_j {
            // readJournalHdr: "pPager->journalOff = journalHdrOffset(pPager)"
            let off = pos.div_ceil(hdr_sz) * hdr_sz;
            if off + hdr_sz > sz_j {
                break;
            }
            if off != self.journal_hdr {
                let mut magic = [0u8; JOURNAL_MAGIC.len()];
                super_journal::read_exact_from_vfs(jfd, &mut magic, off)?;
                if magic != JOURNAL_MAGIC {
                    break;
                }
            }
            let mut n_rec = Self::read_hot_header_word(jfd, off + 8)?;
            // readJournalHdr (pager.c:3290-3295, 3299-3307): the checksum seed and the original
            // database size are read too; the sector size and the page size of the first header
            // are read and checked
            let _cksum_init = Self::read_hot_header_word(jfd, off + 12)?;
            let db_size = Self::read_hot_header_word(jfd, off + 16)?;
            if db_size > SQLITE_MAX_PGNO {
                break;
            }
            if off == 0 {
                let sector = Self::read_hot_header_word(jfd, 20)?;
                let page_size = Self::read_hot_header_word(jfd, 24)?;
                if !(32..=MAX_JOURNAL_SECTOR_BYTES).contains(&sector)
                    || !sector.is_power_of_two()
                    || (page_size != 0 && !(512..=65536).contains(&page_size))
                    || !page_size.is_power_of_two() && page_size != 0
                {
                    break;
                }
            }
            pos = off + hdr_sz;
            if n_rec == 0 && off == self.journal_hdr {
                n_rec = ((sz_j - pos) / rec_size) as u32;
            }
            let mut ii = 0u32;
            while ii < n_rec && pos < sz_j {
                if !one_page(&mut pos, &mut out)? {
                    return Ok(out);
                }
                ii += 1;
            }
        }
        Ok(out)
    }

    fn read_hot_section_header(journal: &dyn VfsFile, offset: u64) -> Result<Option<HotJournalSection>> {
        let mut magic = [0u8; JOURNAL_MAGIC.len()];
        super_journal::read_exact_from_vfs(journal, &mut magic, offset)?;
        if magic != JOURNAL_MAGIC {
            return Ok(None);
        }
        let record_count = Self::read_hot_header_word(journal, offset + 8)?;
        let checksum_seed = Self::read_hot_header_word(journal, offset + 12)?;
        let original_pages = Self::read_hot_header_word(journal, offset + 16)?;
        // readJournalHdr (pager.c:1683; trunk 0294463): dbSize > SQLITE_MAX_PGNO is SQLITE_DONE.
        if original_pages > SQLITE_MAX_PGNO {
            return Ok(None);
        }
        Ok(Some(HotJournalSection {
            record_count,
            checksum_seed,
            original_pages,
        }))
    }

    fn read_hot_header_word(journal: &dyn VfsFile, offset: u64) -> Result<u32> {
        let mut word = [0u8; 4];
        super_journal::read_exact_from_vfs(journal, &mut word, offset)?;
        Ok(u32::from_be_bytes(word))
    }

    fn read_hot_record_part(journal: &dyn VfsFile, bytes: &mut [u8], offset: u64) -> Result<bool> {
        match journal.read_at(bytes, offset) {
            Ok(read) => Ok(read == bytes.len()),
            Err(error) if error.extended_code == extended::SQLITE_IOERR_SHORT_READ => Ok(false),
            Err(error) => Err(error),
        }
    }

    fn sync_hot_journal(&self, journal: &dyn VfsFile) -> Result<u64> {
        if !self.pager_no_sync() {
            journal.sync(SyncFlags::Normal)?;
        }
        journal.file_size()
    }

    fn finish_hot_journal(
        &mut self,
        jpath: &Path,
        mut journal: Box<dyn VfsFile>,
        has_super: bool,
        read_header: bool,
    ) -> Result<()> {
        match self.journal_mode {
            JournalMode::Delete | JournalMode::Persist | JournalMode::Truncate => {
                self.journal_file = Some(journal);
                if read_header && (self.keeps_delete_journal() || self.uses_persistent_rollback_journal()) {
                    self.journal_off = u64::from(self.journal_sector_size);
                }
                self.finalize_journal_after_tx(has_super)
            }
            JournalMode::Memory | JournalMode::Off | JournalMode::Wal => {
                journal.close()?;
                self.vfs.delete(jpath, true)
            }
        }
    }

    /// Inspects super-journal `super_name` after rolling back this pager's hot journal and deletes
    /// `super_name` (`sync_dir = false`) if and only if:
    /// 1. [`super_journal::is_super_journal_name`] accepts `super_name`,
    /// 2. `super_name` lists this pager's `journal_path` (`b_seen == true`), and
    /// 3. no remaining existing sibling journal listed in `super_name` still ends with a valid
    ///    super-journal trailer pointing to `super_name` (`pager_delsuper` in `pager.c:2583-2703`).
    fn pager_delsuper(&self, super_name: &str) -> Result<()> {
        if !super_journal::is_super_journal_name(super_name) {
            return Ok(());
        }
        let super_path = Path::new(super_name);
        let mut p_super = self.vfs.open(
            Some(super_path),
            OpenFlags::READONLY | OpenFlags::SUPER_JOURNAL,
        )?;

        let inspect_res: Result<(bool, bool)> = (|| {
            let sz = p_super.file_size()?;
            let sz_usize = usize::try_from(sz).map_err(|_| {
                SqliteError::with_extended(
                    extended::SQLITE_IOERR_READ,
                    "super-journal size exceeds addressable memory",
                )
            })?;
            let mut buf = vec![0u8; sz_usize];
            if sz_usize > 0 {
                super_journal::read_exact_from_vfs(&*p_super, &mut buf, 0)?;
            }

            let own_jpath_str = self.journal_path().and_then(Path::to_str);
            let mut b_seen = false;
            let mut pos = 0usize;
            while pos < buf.len() {
                let rel_nul = buf[pos..]
                    .iter()
                    .position(|&b| b == 0)
                    .unwrap_or(buf.len() - pos);
                let entry_bytes = &buf[pos..pos + rel_nul];
                pos = pos + rel_nul + 1;

                if entry_bytes.is_empty() {
                    continue;
                }
                let Ok(entry_str) = std::str::from_utf8(entry_bytes) else {
                    continue;
                };
                if Some(entry_str) == own_jpath_str {
                    b_seen = true;
                } else {
                    let child_path = Path::new(entry_str);
                    if self.vfs.exists(child_path)? {
                        let mut child_jf = self.vfs.open(
                            Some(child_path),
                            OpenFlags::READONLY | OpenFlags::SUPER_JOURNAL,
                        )?;
                        let ptr_res = super_journal::read_super_journal(
                            &*child_jf,
                            super_journal::SUPER_JOURNAL_MAX_PATH_BYTES,
                        );
                        let close_child = child_jf.close();
                        let child_ptr = ptr_res?;
                        close_child?;
                        if child_ptr.as_deref() == Some(super_name) {
                            return Ok((b_seen, true));
                        }
                    }
                }
            }
            Ok((b_seen, false))
        })();

        let close_super = p_super.close();
        let (b_seen, sibling_active) = inspect_res?;
        close_super?;

        if !sibling_active && b_seen {
            self.vfs.delete(super_path, false)?;
        }
        Ok(())
    }
}

impl Drop for Pager {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn wal_logical_page_count_checks_page_one_against_commit_extent() {
        let mut header = DatabaseHeader {
            change_counter: 9,
            version_valid_for: 9,
            database_size_pages: 4,
            ..DatabaseHeader::default()
        };
        assert_eq!(Pager::wal_logical_page_count(&header, 17, false).unwrap(), 4);
        assert_eq!(Pager::wal_logical_page_count(&header, 4, false).unwrap(), 4);
        assert_eq!(
            Pager::wal_logical_page_count(&header, 3, false).unwrap_err().code,
            ErrorCode::Corrupt,
        );
        assert_eq!(Pager::wal_logical_page_count(&header, 3, true).unwrap(), 3);
        header.version_valid_for = 8;
        assert_eq!(Pager::wal_logical_page_count(&header, 17, false).unwrap(), 17);
        assert_eq!(Pager::wal_logical_page_count(&header, 3, false).unwrap(), 3);
        header.version_valid_for = 9;
        header.database_size_pages = 0;
        assert_eq!(Pager::wal_logical_page_count(&header, 17, false).unwrap(), 17);
    }

    #[test]
    fn test_pager_commit_rollback_and_savepoints() {
        let vfs = Arc::new(MemoryVfs::new());
        let mut pager = Pager::open_with_vfs(
            vfs.clone(),
            Some(Path::new("unit.db")),
            OpenFlags::READWRITE | OpenFlags::CREATE,
        )
        .unwrap();

        assert_eq!(pager.transaction_state(), TransactionState::Open);
        assert!(!pager.is_header_loaded());

        pager.begin_write().unwrap();
        assert_eq!(pager.page_count(), 1);
        let p2 = pager.allocate_raw_page().unwrap();
        assert_eq!(p2, 2);
        pager.write_page(2).unwrap()[0..4].copy_from_slice(b"ABCD");
        pager.commit().unwrap();

        // Reopen: lazy `Open/NoLock` starts with `page_count == 0`, then `begin_read()` loads header!
        let mut pager2 = Pager::open_with_vfs(
            vfs.clone(),
            Some(Path::new("unit.db")),
            OpenFlags::READWRITE,
        )
        .unwrap();
        assert_eq!(pager2.page_count(), 0);
        assert!(!pager2.is_header_loaded());

        pager2.begin_read().unwrap();
        assert_eq!(pager2.page_count(), 2);
        assert_eq!(&pager2.read_page(2).unwrap()[0..4], b"ABCD");
        pager2.end_read_if_unused().unwrap();
        assert_eq!(pager2.transaction_state(), TransactionState::Open);

        // Modify in write tx + indexed sub-savepoint, rollback sub-savepoint, then rollback tx
        pager2.begin_write().unwrap();
        pager2.write_page(2).unwrap()[0..4].copy_from_slice(b"XXXX");
        pager2.ensure_subsavepoints(1).unwrap();
        assert_eq!(pager2.subsavepoint_depth(), 1);
        let p3 = pager2.allocate_raw_page().unwrap();
        assert_eq!(p3, 3);
        pager2.write_page(2).unwrap()[0..4].copy_from_slice(b"YYYY");

        pager2.rollback_to_subsavepoint(0).unwrap();
        assert_eq!(pager2.subsavepoint_depth(), 1);
        assert_eq!(pager2.page_count(), 2);
        assert_eq!(&pager2.read_page(2).unwrap()[0..4], b"XXXX");
        pager2.release_subsavepoint(0).unwrap();
        assert_eq!(pager2.subsavepoint_depth(), 0);

        pager2.rollback().unwrap();
        pager2.begin_read().unwrap();
        assert_eq!(pager2.page_count(), 2);
        assert_eq!(&pager2.read_page(2).unwrap()[0..4], b"ABCD");
        pager2.close().unwrap();
    }

    /// All frames of a large commit decode with the running checksum chain.
    /// Page numbers ascend, only the final frame carries the commit size, and
    /// a second connection reads back every page through the WAL-index.
    #[test]
    fn test_large_wal_commit_is_byte_exact() {
        let vfs = Arc::new(MemoryVfs::new());
        let db_path = Path::new("wal_large.db");
        let mut pager = Pager::open_with_vfs(
            vfs.clone(),
            Some(db_path),
            OpenFlags::READWRITE | OpenFlags::CREATE | OpenFlags::MAIN_DB,
        )
        .unwrap();
        pager.begin_write().unwrap();
        let p2 = pager.allocate_raw_page().unwrap();
        pager.write_page(p2).unwrap()[0..4].copy_from_slice(b"INIT");
        pager.commit().unwrap();
        assert_eq!(
            pager.set_journal_mode(JournalMode::Wal).unwrap(),
            JournalMode::Wal
        );

        // One small commit, one 49-frame commit, then a two-frame commit.
        let page_size = pager.page_size() as usize;
        let stamp = |pgno: Pgno, round: u8, buf: &mut [u8]| {
            for (i, b) in buf.iter_mut().enumerate().skip(16) {
                *b = (i as u8) ^ (pgno as u8).wrapping_mul(31) ^ round;
            }
            buf[16..20].copy_from_slice(&pgno.to_be_bytes());
            buf[20] = round;
        };

        pager.begin_write().unwrap();
        stamp(2, 1, pager.write_page(2).unwrap());
        pager.commit().unwrap();

        pager.begin_write().unwrap();
        let mut big_pages = vec![2];
        stamp(2, 2, pager.write_page(2).unwrap());
        for _ in 0..47 {
            let pgno = pager.allocate_raw_page().unwrap();
            stamp(pgno, 2, pager.write_page(pgno).unwrap());
            big_pages.push(pgno);
        }
        pager.commit().unwrap();
        let final_pages = pager.page_count();
        assert_eq!(final_pages, 49);

        pager.begin_write().unwrap();
        stamp(7, 3, pager.write_page(7).unwrap());
        stamp(40, 3, pager.write_page(40).unwrap());
        pager.commit().unwrap();

        // Walk `-wal` independently of the WAL-index.
        let wal_path = pager.wal_path().unwrap().to_path_buf();
        let wal_file = vfs.open(Some(&wal_path), OpenFlags::READONLY).unwrap();
        let mut hdr_buf = [0u8; WAL_HDRSIZE];
        assert_eq!(wal_file.read_at(&mut hdr_buf, 0).unwrap(), WAL_HDRSIZE);
        let wal_hdr = WalFileHeader::decode_for_recovery(&hdr_buf)
            .unwrap()
            .unwrap();
        assert_eq!(wal_hdr.page_size as usize, page_size);

        let sz_frame = (WAL_FRAME_HDRSIZE + page_size) as u64;
        let n_frames = (wal_file.file_size().unwrap() - WAL_HDRSIZE as u64) / sz_frame;
        assert_eq!(
            wal_file.file_size().unwrap(),
            WAL_HDRSIZE as u64 + n_frames * sz_frame
        );
        let mut cksum = wal_hdr.cksum;
        let mut frames: Vec<(Pgno, u32)> = Vec::new();
        let mut latest: HashMap<Pgno, Vec<u8>> = HashMap::new();
        for frame_no in 1..=(n_frames as u32) {
            let off = wal_frame_offset(frame_no, page_size as u32);
            let mut fhdr = [0u8; WAL_FRAME_HDRSIZE];
            let mut data = vec![0u8; page_size];
            assert_eq!(wal_file.read_at(&mut fhdr, off).unwrap(), WAL_FRAME_HDRSIZE);
            assert_eq!(
                wal_file
                    .read_at(&mut data, off + WAL_FRAME_HDRSIZE as u64)
                    .unwrap(),
                page_size
            );
            let (pgno, n_truncate, next) =
                wal_decode_frame(&fhdr, &data, wal_hdr.salt, wal_hdr.big_end_cksum, cksum)
                    .unwrap()
                    .unwrap_or_else(|| panic!("frame {frame_no} fails checksum/salt validation"));
            cksum = next;
            frames.push((pgno, n_truncate));
            latest.insert(pgno, data);
        }

        // Split the frame log into commits (a commit frame has `n_truncate != 0`).
        let mut commits: Vec<(Vec<Pgno>, u32)> = Vec::new();
        let mut open_commit: Vec<Pgno> = Vec::new();
        for &(pgno, n_truncate) in &frames {
            open_commit.push(pgno);
            if n_truncate != 0 {
                commits.push((std::mem::take(&mut open_commit), n_truncate));
            }
        }
        assert!(open_commit.is_empty(), "WAL must end on a commit frame");
        let big_idx = commits
            .iter()
            .position(|(pgnos, _)| pgnos.len() >= 48)
            .expect("one large commit");
        // (Commits may be followed by sector-padding frames that repeat the commit frame.)
        assert!(big_idx + 1 < commits.len());
        for (i, (pgnos, n_truncate)) in commits.iter().enumerate() {
            assert!(
                pgnos.windows(2).all(|w| w[0] < w[1]),
                "frames ascend by pgno"
            );
            assert_eq!(*n_truncate, if i < big_idx { 2 } else { final_pages });
        }
        let big = &commits[big_idx].0;
        for pgno in &big_pages {
            assert!(
                big.contains(pgno),
                "page {pgno} missing from the large commit"
            );
        }
        assert!(
            commits[big_idx + 1..]
                .iter()
                .any(|(pgnos, _)| pgnos.contains(&7) && pgnos.contains(&40)),
            "final two-page commit present after the large commit"
        );

        // A second connection sees every page through the WAL-index, matching the frame bytes.
        let mut reader =
            Pager::open_with_vfs(vfs.clone(), Some(db_path), OpenFlags::READWRITE).unwrap();
        reader.begin_read().unwrap();
        assert_eq!(reader.page_count(), final_pages);
        for &pgno in &big_pages {
            let round = if pgno == 7 || pgno == 40 { 3 } else { 2 };
            let mut expect = vec![0u8; page_size];
            stamp(pgno, round, &mut expect);
            let got = reader.read_page(pgno).unwrap();
            assert_eq!(&got[16..], &expect[16..], "page {pgno} content");
            assert_eq!(
                &latest[&pgno][16..],
                &expect[16..],
                "page {pgno} frame bytes"
            );
        }
        reader.end_read_if_unused().unwrap();
        reader.close().unwrap();
        pager.close().unwrap();
    }

    // ------------------------------------------------------------------------------------------
    // WAL crash atomicity while a checksum rewrite is pending (`iReCksum`, `walRewriteChecksums`)
    // ------------------------------------------------------------------------------------------

    /// One operation issued against `<db>-wal`, in issue order.
    #[derive(Clone, Debug)]
    enum WalOp {
        Write { off: u64, data: Vec<u8> },
        Truncate(u64),
        Sync,
    }

    /// `MemoryVfs` wrapper that records every write / truncate / sync issued against files whose
    /// name ends in `-wal`, reports configurable device characteristics and hands out
    /// deterministic "randomness" (so WAL salts are reproducible).
    struct RecordingVfs {
        inner: Arc<MemoryVfs>,
        log: Arc<Mutex<Vec<WalOp>>>,
        device_characteristics: u32,
        rng: Mutex<u64>,
    }

    struct RecordingFile {
        inner: Box<dyn VfsFile>,
        log: Option<Arc<Mutex<Vec<WalOp>>>>,
        device_characteristics: u32,
    }

    impl Vfs for RecordingVfs {
        fn name(&self) -> &str {
            self.inner.name()
        }
        fn lock_geometry(&self) -> LockGeometry {
            self.inner.lock_geometry()
        }
        fn open(&self, path: Option<&Path>, flags: OpenFlags) -> Result<Box<dyn VfsFile>> {
            let inner = self.inner.open(path, flags)?;
            let is_wal = path.is_some_and(|p| p.to_string_lossy().ends_with("-wal"));
            Ok(Box::new(RecordingFile {
                inner,
                log: is_wal.then(|| self.log.clone()),
                device_characteristics: self.device_characteristics,
            }))
        }
        fn delete(&self, path: &Path, sync_dir: bool) -> Result<()> {
            self.inner.delete(path, sync_dir)
        }
        fn exists(&self, path: &Path) -> Result<bool> {
            self.inner.exists(path)
        }
        fn full_pathname(&self, path: &Path) -> Result<PathBuf> {
            self.inner.full_pathname(path)
        }
        fn randomness(&self, buf: &mut [u8]) {
            let mut state = self.rng.lock().unwrap();
            for b in buf {
                *state = state
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                *b = (*state >> 56) as u8;
            }
        }
    }

    impl VfsFile for RecordingFile {
        fn read_at(&self, buf: &mut [u8], offset: u64) -> Result<usize> {
            self.inner.read_at(buf, offset)
        }
        fn write_at(&self, buf: &[u8], offset: u64) -> Result<()> {
            self.inner.write_at(buf, offset)?;
            if let Some(log) = &self.log {
                log.lock().unwrap().push(WalOp::Write {
                    off: offset,
                    data: buf.to_vec(),
                });
            }
            Ok(())
        }
        fn truncate(&self, size: u64) -> Result<()> {
            self.inner.truncate(size)?;
            if let Some(log) = &self.log {
                log.lock().unwrap().push(WalOp::Truncate(size));
            }
            Ok(())
        }
        fn sync(&self, flags: SyncFlags) -> Result<()> {
            self.inner.sync(flags)?;
            if let Some(log) = &self.log {
                log.lock().unwrap().push(WalOp::Sync);
            }
            Ok(())
        }
        fn file_size(&self) -> Result<u64> {
            self.inner.file_size()
        }
        fn lock(&self, level: LockLevel) -> Result<()> {
            self.inner.lock(level)
        }
        fn unlock(&self, level: LockLevel) -> Result<()> {
            self.inner.unlock(level)
        }
        fn check_reserved_lock(&self) -> Result<bool> {
            self.inner.check_reserved_lock()
        }
        fn lock_level(&self) -> LockLevel {
            self.inner.lock_level()
        }
        fn lock_state_for_diagnostics(&self) -> Result<Option<LockLevel>> {
            self.inner.lock_state_for_diagnostics()
        }
        fn close(&mut self) -> Result<()> {
            self.inner.close()
        }
        fn open_wal_shm_with_options(
            &self,
            options: ShmOpenOptions,
        ) -> Result<sqliters_vfs::WalShm> {
            self.inner.open_wal_shm_with_options(options)
        }
        fn supports_wal_shm(&self) -> bool {
            self.inner.supports_wal_shm()
        }
        fn device_characteristics(&self) -> u32 {
            self.device_characteristics
        }
        fn sector_size(&self) -> u32 {
            self.inner.sector_size()
        }
        fn is_readonly(&self) -> bool {
            self.inner.is_readonly()
        }
    }

    fn vfs_file_image(vfs: &dyn Vfs, path: &Path) -> Vec<u8> {
        if !vfs.exists(path).unwrap() {
            return Vec::new();
        }
        let file = vfs.open(Some(path), OpenFlags::READONLY).unwrap();
        let mut image = vec![0u8; file.file_size().unwrap() as usize];
        if !image.is_empty() {
            assert_eq!(file.read_at(&mut image, 0).unwrap(), image.len());
        }
        image
    }

    fn apply_wal_op(image: &mut Vec<u8>, op: &WalOp) {
        match op {
            WalOp::Write { off, data } => {
                let end = *off as usize + data.len();
                if image.len() < end {
                    image.resize(end, 0);
                }
                image[*off as usize..end].copy_from_slice(data);
            }
            WalOp::Truncate(size) => image.resize(*size as usize, 0),
            WalOp::Sync => {}
        }
    }

    /// Database content as a fresh connection sees it: `(page_count, pages 1..=page_count)`.
    type DbState = (Pgno, Vec<Vec<u8>>);

    /// Runs WAL recovery over `db_image` + `wal_image` in a pristine VFS (no `-shm`) and returns
    /// the state a new connection reads.
    fn recovered_state(db_image: &[u8], wal_image: &[u8]) -> DbState {
        let vfs = Arc::new(MemoryVfs::new());
        let db_path = Path::new("crash.db");
        let put = |path: &Path, image: &[u8]| {
            let file = vfs
                .open(Some(path), OpenFlags::READWRITE | OpenFlags::CREATE)
                .unwrap();
            file.write_at(image, 0).unwrap();
        };
        put(db_path, db_image);
        if !wal_image.is_empty() {
            put(Path::new("crash.db-wal"), wal_image);
        }
        let mut pager = Pager::open_with_vfs(
            vfs.clone(),
            Some(db_path),
            OpenFlags::READWRITE | OpenFlags::MAIN_DB,
        )
        .unwrap();
        pager.begin_read().unwrap();
        let n_pages = pager.page_count();
        let pages = (1..=n_pages)
            .map(|pgno| pager.read_page(pgno).unwrap().to_vec())
            .collect();
        pager.end_read_if_unused().unwrap();
        pager.close().unwrap();
        (n_pages, pages)
    }

    /// Fills a whole (non-header) page with a pattern unique to `(pgno, version)`.
    fn stamp_page(pager: &mut Pager, pgno: Pgno, version: u8) {
        let buf = pager.write_page(pgno).unwrap();
        for (i, b) in buf.iter_mut().enumerate() {
            *b = (i as u8)
                .wrapping_mul(7)
                .wrapping_add((pgno as u8).wrapping_mul(31))
                ^ version.wrapping_mul(0x9d);
        }
        buf[0..4].copy_from_slice(&pgno.to_be_bytes());
        buf[4] = version;
    }

    /// Everything recorded about one write transaction run against a [`RecordingVfs`].
    struct RecordedWalTxn {
        page_size: usize,
        /// `.db` image (unchanged by the transaction: nothing is checkpointed).
        db_image: Vec<u8>,
        /// `-wal` image when the transaction began (fully durable).
        base_wal: Vec<u8>,
        /// Every `-wal` operation of the transaction, in issue order.
        ops: Vec<WalOp>,
        /// Index into `ops` of the first operation issued by COMMIT.
        commit_start: usize,
        /// `-wal` image after COMMIT returned.
        final_wal: Vec<u8>,
        /// State a new connection reads before / after the transaction.
        before: DbState,
        after: DbState,
    }

    impl RecordedWalTxn {
        fn sz_frame(&self) -> usize {
            WAL_FRAME_HDRSIZE + self.page_size
        }

        /// Number of frames in the `-wal` file when the transaction began.
        fn base_frames(&self) -> u32 {
            (self.base_wal.len().saturating_sub(WAL_HDRSIZE) / self.sz_frame()) as u32
        }

        fn frame_offset(&self, frame_no: u32) -> u64 {
            wal_frame_offset(frame_no, self.page_size as u32)
        }

        fn wal_header(&self) -> WalFileHeader {
            let hdr: [u8; WAL_HDRSIZE] = self.final_wal[..WAL_HDRSIZE].try_into().unwrap();
            WalFileHeader::decode_for_recovery(&hdr).unwrap().unwrap()
        }

        /// `(off, data)` of every write issued by COMMIT, in order.
        fn commit_writes(&self) -> Vec<(u64, &[u8])> {
            self.ops[self.commit_start..]
                .iter()
                .filter_map(|op| match op {
                    WalOp::Write { off, data } => Some((*off, data.as_slice())),
                    _ => None,
                })
                .collect()
        }

        /// `-wal` image after the first `n_ops` operations of the transaction reached the file.
        fn image_after(&self, n_ops: usize) -> Vec<u8> {
            let mut image = self.base_wal.clone();
            for op in &self.ops[..n_ops] {
                apply_wal_op(&mut image, op);
            }
            image
        }

        /// Number of leading frames of `image` that validate against the salt and the checksum
        /// chain, and the commit size carried by the last valid frame.
        fn valid_chain(&self, image: &[u8]) -> (u32, u32) {
            let wal_hdr = self.wal_header();
            let mut cksum = wal_hdr.cksum;
            let mut valid = 0u32;
            let mut last_n_truncate = 0u32;
            let n_frames = (image.len().saturating_sub(WAL_HDRSIZE) / self.sz_frame()) as u32;
            for frame_no in 1..=n_frames {
                let off = self.frame_offset(frame_no) as usize;
                let fhdr: [u8; WAL_FRAME_HDRSIZE] =
                    image[off..off + WAL_FRAME_HDRSIZE].try_into().unwrap();
                let data = &image[off + WAL_FRAME_HDRSIZE..off + self.sz_frame()];
                let Some((_, n_truncate, next)) =
                    wal_decode_frame(&fhdr, data, wal_hdr.salt, wal_hdr.big_end_cksum, cksum)
                        .unwrap()
                else {
                    break;
                };
                cksum = next;
                valid = frame_no;
                last_n_truncate = n_truncate;
            }
            (valid, last_n_truncate)
        }

        fn committed_prefix<'a>(&self, image: &'a [u8]) -> &'a [u8] {
            let Some(header_bytes) = image.first_chunk::<WAL_HDRSIZE>() else {
                return &image[..0];
            };
            let Some(header) = WalFileHeader::decode_for_recovery(header_bytes).unwrap() else {
                return &image[..0];
            };
            assert_eq!(header.page_size as usize, self.page_size);
            let mut checksum = header.cksum;
            let mut committed = 0;
            for (index, frame) in image[WAL_HDRSIZE..].chunks_exact(self.sz_frame()).enumerate() {
                let frame_header = frame.first_chunk::<WAL_FRAME_HDRSIZE>().unwrap();
                let Some((_, n_truncate, next)) = wal_decode_frame(
                    frame_header, &frame[WAL_FRAME_HDRSIZE..], header.salt, header.big_end_cksum, checksum,
                ).unwrap() else {
                    break;
                };
                if n_truncate != 0 {
                    committed = WAL_HDRSIZE + (index + 1) * self.sz_frame();
                }
                checksum = next;
            }
            &image[..committed]
        }

        /// Crash model: everything issued before a sync is durable; of the writes issued since
        /// the last sync ANY subset may have reached the disk (unordered writeback). Recovers
        /// every such image and requires the pre-transaction state or the complete transaction.
        /// Returns `(images recovered to "before", images recovered to "after")`.
        fn assert_every_crash_state_is_atomic(&self) -> (usize, usize) {
            let mut durable = self.base_wal.clone();
            let mut epoch: Vec<(usize, &WalOp)> = Vec::new();
            let mut recovered_prefixes = HashMap::<Vec<u8>, bool>::new();
            let mut image = Vec::new();
            let (mut n_before, mut n_after) = (0usize, 0usize);
            let end_marker = WalOp::Sync;
            let numbered = self.ops.iter().enumerate();
            for (op_idx, op) in numbered.chain(std::iter::once((self.ops.len(), &end_marker))) {
                if !matches!(op, WalOp::Sync) {
                    epoch.push((op_idx, op));
                    continue;
                }
                assert!(
                    epoch.len() <= 22,
                    "scenario too large to enumerate: {} unsynced operations",
                    epoch.len()
                );
                for mask in 0u32..(1u32 << epoch.len()) {
                    image.clear();
                    image.extend_from_slice(&durable);
                    for (bit, (_, pending)) in epoch.iter().enumerate() {
                        if mask & (1 << bit) != 0 {
                            apply_wal_op(&mut image, pending);
                        }
                    }
                    let prefix = self.committed_prefix(&image);
                    let recovered_after = match recovered_prefixes.get(prefix) {
                        Some(&after) => Some(after),
                        None => {
                            let got = recovered_state(&self.db_image, &image);
                            let after = if got == self.before {
                                Some(false)
                            } else if got == self.after {
                                Some(true)
                            } else {
                                None
                            };
                            if let Some(after) = after {
                                recovered_prefixes.insert(prefix.to_vec(), after);
                            }
                            after
                        }
                    };
                    if let Some(after) = recovered_after {
                        if after {
                            n_after += 1;
                        } else {
                            n_before += 1;
                        }
                    } else {
                        let kept: Vec<_> = epoch.iter().enumerate()
                            .filter(|(bit, _)| mask & (1 << bit) != 0)
                            .map(|(_, (idx, _))| *idx).collect();
                        let got = recovered_state(&self.db_image, &image);
                        let lost: Vec<usize> = epoch
                            .iter()
                            .map(|(idx, _)| *idx)
                            .filter(|idx| !kept.contains(idx))
                            .collect();
                        panic!(
                            "HALF-APPLIED transaction after a crash before the sync at op \
                             {op_idx}: -wal operations {kept:?} reached the disk, {lost:?} were \
                             lost (COMMIT starts at op {}); recovered {} pages, valid chain {:?}",
                            self.commit_start,
                            got.0,
                            self.valid_chain(&image),
                        );
                    }
                }
                for (_, pending) in epoch.drain(..) {
                    apply_wal_op(&mut durable, pending);
                }
            }
            assert_eq!(
                durable, self.final_wal,
                "recorder replays to the final -wal"
            );
            (n_before, n_after)
        }
    }

    /// Builds a `n_pages`-page database in WAL mode on a [`RecordingVfs`], optionally commits two
    /// WAL transactions first (so the transaction under test does not start the log), then runs
    /// `body` inside one write transaction and commits it, recording every `-wal` operation.
    fn record_wal_txn(
        device_characteristics: u32,
        synchronous: u8,
        prior_wal_commits: bool,
        body: impl FnOnce(&mut Pager),
    ) -> RecordedWalTxn {
        let inner = Arc::new(MemoryVfs::new());
        let log = Arc::new(Mutex::new(Vec::new()));
        let vfs = Arc::new(RecordingVfs {
            inner: inner.clone(),
            log: log.clone(),
            device_characteristics,
            rng: Mutex::new(0x5eed_1234_abcd_ef01),
        });
        let db_path = Path::new("rewrite.db");
        let mut pager = Pager::open_with_vfs(
            vfs,
            Some(db_path),
            OpenFlags::READWRITE | OpenFlags::CREATE | OpenFlags::MAIN_DB,
        )
        .unwrap();
        pager.set_synchronous(synchronous);
        pager.begin_write().unwrap();
        while pager.page_count() < 8 {
            let pgno = pager.allocate_raw_page().unwrap();
            stamp_page(&mut pager, pgno, 0);
        }
        pager.commit().unwrap();
        assert_eq!(
            pager.set_journal_mode(JournalMode::Wal).unwrap(),
            JournalMode::Wal
        );
        if prior_wal_commits {
            pager.begin_write().unwrap();
            stamp_page(&mut pager, 2, 1);
            stamp_page(&mut pager, 7, 1);
            pager.commit().unwrap();
            pager.begin_write().unwrap();
            stamp_page(&mut pager, 5, 1);
            pager.commit().unwrap();
        }
        let page_size = pager.page_size() as usize;
        let wal_path = pager.wal_path().unwrap().to_path_buf();
        let db_image = vfs_file_image(inner.as_ref(), db_path);
        let base_wal = vfs_file_image(inner.as_ref(), &wal_path);
        let before = recovered_state(&db_image, &base_wal);

        log.lock().unwrap().clear();
        pager.begin_write().unwrap();
        // (The bodies write the dirty pages out where they want uncommitted frames:
        // `spill_dirty_pages_to_wal` is C's `sqlite3PagerFlush`. With the default cache size
        // the cache does not write anything out by itself here.)
        body(&mut pager);
        let commit_start = log.lock().unwrap().len();
        pager.commit().unwrap();
        let ops = log.lock().unwrap().clone();

        let final_wal = vfs_file_image(inner.as_ref(), &wal_path);
        assert_eq!(
            vfs_file_image(inner.as_ref(), db_path),
            db_image,
            "nothing is checkpointed during the transaction"
        );
        let after = recovered_state(&db_image, &final_wal);
        assert_ne!(before, after);
        pager.close().unwrap();
        RecordedWalTxn {
            page_size,
            db_image,
            base_wal,
            ops,
            commit_start,
            final_wal,
            before,
            after,
        }
    }

    /// The W1 situation: pages 2,3,4 are spilled, pages 3 and 4 are modified again, and COMMIT
    /// overwrites their frames in place and appends two more frames (the last is the commit
    /// frame). As in C (`walEncodeFrame` with `iReCksum != 0`), the appended frames must reach
    /// the file with ZERO salt and ZERO checksum and become valid only through the header
    /// rewrites of `walRewriteChecksums`; every subset of lost / kept unsynced writes must
    /// recover to the pre-transaction state or to the complete transaction.
    #[test]
    fn test_wal_commit_overwriting_spilled_frames_is_crash_atomic_and_c_identical() {
        let run = record_wal_txn(sqliters_vfs::IOCAP_POWERSAFE_OVERWRITE, 2, true, |pager| {
            stamp_page(pager, 2, 2);
            stamp_page(pager, 3, 2);
            stamp_page(pager, 4, 2);
            assert_eq!(pager.spill_dirty_pages_to_wal().unwrap(), 3);
            stamp_page(pager, 3, 3);
            stamp_page(pager, 4, 3);
            stamp_page(pager, 6, 3);
            stamp_page(pager, 8, 3);
        });
        // Enumerate all 2^16 subsets of the 16 writes before xSync and
        // check the durable state after xSync.
        let (n_before, n_after) = run.assert_every_crash_state_is_atomic();
        assert_eq!(n_before + n_after, (1 << 16) + 1);
        assert!(n_before > 0 && n_after > 0);

        // Then the bytes, write by write, against what C puts on disk.
        let ps = run.page_size;
        let m = run.base_frames();
        assert!(m >= 3, "two earlier WAL commits precede the transaction");
        let wal_hdr = run.wal_header();
        let salt_bytes: Vec<u8> = wal_hdr.salt.iter().flat_map(|s| s.to_be_bytes()).collect();

        // Spill: three appended frames with the real salt and a valid (uncommitted) chain.
        assert_eq!(run.commit_start, 6);
        let spilled = run.image_after(run.commit_start);
        assert_eq!(run.valid_chain(&spilled), (m + 3, 0));

        // COMMIT, write by write (C: `walFrames` loop, then `walRewriteChecksums`).
        let writes = run.commit_writes();
        assert_eq!(
            writes.len(),
            10,
            "2 in-place + 2 page/header pairs + 4 header rewrites"
        );
        // 1-2: page images of pages 3 and 4 over frames m+2 and m+3 (frame headers untouched).
        for (i, frame_no) in [m + 2, m + 3].into_iter().enumerate() {
            let (off, data) = writes[i];
            assert_eq!(off, run.frame_offset(frame_no) + WAL_FRAME_HDRSIZE as u64);
            assert_eq!(data.len(), ps);
            assert_eq!(&data[0..4], &(3 + i as u32).to_be_bytes());
        }
        // Two appended frames carry zero salt and checksum until
        // walRewriteChecksums re-chains them.
        for (i, (pgno, n_truncate)) in [(6u32, 0u32), (8, 8)].into_iter().enumerate() {
            let frame_offset = run.frame_offset(m + 4 + i as u32);
            // (trunk 3ecd3ab, walWriteOneFrame: appending past szFile writes header then data)
            let (offset, header) = writes[2 + 2 * i];
            let (page_offset, page) = writes[3 + 2 * i];
            assert_eq!(offset, frame_offset);
            assert_eq!(header.len(), WAL_FRAME_HDRSIZE);
            assert_eq!(page_offset, frame_offset + WAL_FRAME_HDRSIZE as u64);
            assert_eq!(page.len(), ps);
            assert_eq!(&page[..4], &pgno.to_be_bytes());
            assert_eq!(&header[0..4], &pgno.to_be_bytes());
            assert_eq!(&header[4..8], &n_truncate.to_be_bytes());
            assert_eq!(&header[8..], &[0u8; 16]);
        }
        // Before `walRewriteChecksums` the log holds no valid frame past the first overwritten
        // one, whatever happened to the in-place writes.
        let pre_rewrite = run.image_after(run.commit_start + 6);
        assert_eq!(run.valid_chain(&pre_rewrite), (m + 1, 0));
        // One 24-byte header per frame m+2 ..= m+5, ascending, now with the real salt.
        for (i, frame_no) in (m + 2..=m + 5).enumerate() {
            let (off, data) = writes[6 + i];
            assert_eq!(off, run.frame_offset(frame_no));
            assert_eq!(data.len(), WAL_FRAME_HDRSIZE);
            assert_eq!(&data[8..16], salt_bytes.as_slice());
        }
        assert!(
            matches!(run.ops.last(), Some(WalOp::Sync)),
            "synchronous=FULL syncs the log after the rewrite"
        );
        assert_eq!(run.valid_chain(&run.final_wal), (m + 5, 8));

        // The W1 hole: spilled frames and the appended commit frame durable, both in-place
        // overwrites (and the header rewrites) lost.
        let mut hole = spilled.clone();
        for op in &run.ops[run.commit_start + 2..run.commit_start + 6] {
            apply_wal_op(&mut hole, op);
        }
        assert_eq!(
            run.valid_chain(&hole),
            (m + 3, 0),
            "the appended commit frame must not validate over the stale spilled frames"
        );
        assert!(
            recovered_state(&run.db_image, &hole) == run.before,
            "commit frame durable + in-place overwrites lost must discard the transaction"
        );
    }

    /// The overwrite happens in a later SPILL (not at COMMIT): `iReCksum` stays set, so the
    /// frames appended by that spill and by COMMIT are all written unchained (zero salt and
    /// checksum) until COMMIT rewrites the checksums.
    #[test]
    fn test_wal_spill_overwriting_spilled_frame_is_crash_atomic() {
        for synchronous in [1u8, 2] {
            let run = record_wal_txn(
                sqliters_vfs::IOCAP_POWERSAFE_OVERWRITE,
                synchronous,
                true,
                |pager| {
                    stamp_page(pager, 2, 2);
                    stamp_page(pager, 3, 2);
                    stamp_page(pager, 4, 2);
                    assert_eq!(pager.spill_dirty_pages_to_wal().unwrap(), 3);
                    stamp_page(pager, 3, 3);
                    stamp_page(pager, 6, 3);
                    assert_eq!(pager.spill_dirty_pages_to_wal().unwrap(), 2);
                    stamp_page(pager, 8, 3);
                },
            );
            let (n_before, n_after) = run.assert_every_crash_state_is_atomic();
            assert!(n_before > 0 && n_after > 0);

            let m = run.base_frames();
            // Second spill: page 3 over frame m+2 in place, then page 6 appended unchained.
            let WalOp::Write { off, data } = &run.ops[6] else {
                panic!("in-place overwrite expected")
            };
            assert_eq!(*off, run.frame_offset(m + 2) + WAL_FRAME_HDRSIZE as u64);
            assert_eq!(data.len(), run.page_size);
            // (appending past szFile writes frame header first, then page data: trunk 3ecd3ab)
            let WalOp::Write { off, data } = &run.ops[7] else {
                panic!("appended spill frame header expected")
            };
            assert_eq!(*off, run.frame_offset(m + 4));
            assert_eq!(&data[0..4], &6u32.to_be_bytes());
            assert_eq!(&data[4..24], &[0u8; 20], "spill frame written unchained");
            let WalOp::Write { off, data } = &run.ops[8] else {
                panic!("appended spill page expected")
            };
            assert_eq!(*off, run.frame_offset(m + 4) + WAL_FRAME_HDRSIZE as u64);
            assert_eq!(data.len(), run.page_size);
            assert_eq!(run.commit_start, 9);
            // COMMIT: page 8 appended as an unchained commit frame, then 4 header rewrites.
            let writes = run.commit_writes();
            assert_eq!(writes.len(), 6);
            assert_eq!(writes[0].0, run.frame_offset(m + 5));
            assert_eq!(&writes[0].1[0..4], &8u32.to_be_bytes());
            assert_eq!(&writes[0].1[4..8], &8u32.to_be_bytes());
            assert_eq!(&writes[0].1[8..24], &[0u8; 16]);
            assert_eq!(writes[1].0, run.frame_offset(m + 5) + WAL_FRAME_HDRSIZE as u64);
            let pre_rewrite = run.image_after(run.commit_start + 2);
            assert_eq!(run.valid_chain(&pre_rewrite), (m + 1, 0));
            assert_eq!(run.valid_chain(&run.final_wal), (m + 5, 8));
        }
    }

    /// The transaction starts the log (WAL header written and synced inside it) and overwrites
    /// frame 1, so the rewrite restarts from the WAL-header checksum (`iReCksum == 1`); the
    /// device has no power-safe overwrite, so COMMIT also appends a sector-padding copy of the
    /// commit frame after the rewrite, split around the sync point.
    #[test]
    fn test_wal_overwrite_of_frame_one_with_sector_padding_is_crash_atomic() {
        let run = record_wal_txn(0, 2, false, |pager| {
            stamp_page(pager, 2, 2);
            stamp_page(pager, 3, 2);
            assert_eq!(pager.spill_dirty_pages_to_wal().unwrap(), 2);
            stamp_page(pager, 2, 3);
            stamp_page(pager, 5, 3);
            assert_eq!(pager.spill_dirty_pages_to_wal().unwrap(), 2);
            stamp_page(pager, 8, 3);
        });
        let (n_before, n_after) = run.assert_every_crash_state_is_atomic();
        assert!(n_before > 0 && n_after > 0);

        assert_eq!(run.base_frames(), 0);
        assert!(
            matches!(run.ops[0], WalOp::Write { off: 0, ref data } if data.len() == WAL_HDRSIZE)
        );
        assert!(matches!(run.ops[1], WalOp::Sync), "WAL header is synced");
        // Second spill: frame 1 (page 2) overwritten in place, page 5 appended unchained.
        let WalOp::Write { off, data } = &run.ops[6] else {
            panic!("in-place overwrite expected")
        };
        assert_eq!(*off, run.frame_offset(1) + WAL_FRAME_HDRSIZE as u64);
        assert_eq!(data.len(), run.page_size);
        // (appending past szFile writes frame header first, then page data: trunk 3ecd3ab)
        let WalOp::Write { off, data } = &run.ops[7] else {
            panic!("appended spill frame header expected")
        };
        assert_eq!(*off, run.frame_offset(3));
        assert_eq!(&data[4..24], &[0u8; 20]);
        let WalOp::Write { off, data } = &run.ops[8] else {
            panic!("appended spill page expected")
        };
        assert_eq!(*off, run.frame_offset(3) + WAL_FRAME_HDRSIZE as u64);
        assert_eq!(data.len(), run.page_size);
        assert_eq!(run.commit_start, 9);
        // COMMIT appends page 8 as an unchained commit frame at frame 4 ...
        let writes = run.commit_writes();
        assert_eq!(writes[0].0, run.frame_offset(4));
        assert_eq!(writes[0].1.len(), WAL_FRAME_HDRSIZE);
        assert_eq!(&writes[0].1[0..4], &8u32.to_be_bytes());
        assert_eq!(&writes[0].1[4..8], &8u32.to_be_bytes());
        assert_eq!(&writes[0].1[8..24], &[0u8; 16]);
        assert_eq!(writes[1].0, run.frame_offset(4) + WAL_FRAME_HDRSIZE as u64);
        let pre_rewrite = run.image_after(run.commit_start + 2);
        assert_eq!(run.valid_chain(&pre_rewrite), (0, 0));
        // ... rewrites the headers of frames 1..=4 starting from the WAL-header checksum ...
        for (i, frame_no) in (1u32..=4).enumerate() {
            assert_eq!(writes[2 + i].0, run.frame_offset(frame_no));
            assert_eq!(writes[2 + i].1.len(), WAL_FRAME_HDRSIZE);
        }
        let rewritten = run.image_after(run.commit_start + 6);
        assert_eq!(run.valid_chain(&rewritten), (4, 8));
        // ... and pads to the sector boundary with valid copies of the commit frame.
        let (valid, n_truncate) = run.valid_chain(&run.final_wal);
        assert!(valid > 4, "sector padding frame(s) follow the commit frame");
        assert_eq!(n_truncate, 8);
        assert_eq!(
            run.final_wal.len(),
            WAL_HDRSIZE + valid as usize * run.sz_frame()
        );
    }

    /// A savepoint is opened while a checksum rewrite is pending, frames are spilled under it
    /// and rolled back (`sqlite3WalSavepointUndo` keeps `iReCksum` because it is not above the
    /// restored `mxFrame`), and COMMIT reuses their slots: the frames stay unchained until the
    /// rewrite and the final log is one valid chain.
    #[test]
    fn test_wal_savepoint_rollback_under_pending_rewrite_is_crash_atomic() {
        let run = record_wal_txn(sqliters_vfs::IOCAP_POWERSAFE_OVERWRITE, 2, true, |pager| {
            stamp_page(pager, 2, 2);
            stamp_page(pager, 3, 2);
            assert_eq!(pager.spill_dirty_pages_to_wal().unwrap(), 2);
            stamp_page(pager, 3, 3);
            stamp_page(pager, 6, 3);
            assert_eq!(pager.spill_dirty_pages_to_wal().unwrap(), 2);
            pager.ensure_subsavepoints(1).unwrap();
            stamp_page(pager, 4, 9);
            stamp_page(pager, 7, 9);
            assert_eq!(pager.spill_dirty_pages_to_wal().unwrap(), 2);
            pager.rollback_to_subsavepoint(0).unwrap();
            pager.release_subsavepoint(0).unwrap();
            stamp_page(pager, 8, 3);
        });
        let (n_before, n_after) = run.assert_every_crash_state_is_atomic();
        assert!(n_before > 0 && n_after > 0);

        let m = run.base_frames();
        // Spills: m+1 (page 2), m+2 (page 3); page 3 in place over m+2, m+3 (page 6) unchained;
        // under the savepoint m+4 (page 4) and m+5 (page 7), both unchained.
        assert_eq!(run.commit_start, 11);
        // (every appended spill frame past szFile writes header then page data: trunk 3ecd3ab)
        for (op, frame_no) in [(5usize, m + 3), (7, m + 4), (9, m + 5)] {
            let WalOp::Write { off, data } = &run.ops[op] else {
                panic!("appended spill frame expected")
            };
            assert_eq!(*off, run.frame_offset(frame_no));
            assert_eq!(
                &data[4..24],
                &[0u8; 20],
                "frame {frame_no} written unchained"
            );
        }
        // COMMIT appends from frame m+4 again (the savepoint rollback dropped m+4 and m+5),
        // every frame unchained, the last one carrying the commit size.
        // Frames m+4 and m+5 overwrite rolled-back slots within szFile (data then header);
        // frames past m+5 append beyond szFile (header then data, trunk 3ecd3ab).
        let writes = run.commit_writes();
        let n_appended = writes.chunks_exact(2).enumerate()
            .take_while(|(index, pair)| {
                let offset = run.frame_offset(m + 4 + *index as u32);
                if *index < 2 {
                    pair[1].0 == offset && pair[0].0 == offset + WAL_FRAME_HDRSIZE as u64
                } else {
                    pair[0].0 == offset && pair[1].0 == offset + WAL_FRAME_HDRSIZE as u64
                }
            }).count();
        assert!(n_appended > 0);
        for (i, pair) in writes[..2 * n_appended].chunks_exact(2).enumerate() {
            let (fhdr, fdata) = if i < 2 { (pair[1].1, pair[0].1) } else { (pair[0].1, pair[1].1) };
            assert_eq!(fhdr.len(), WAL_FRAME_HDRSIZE);
            assert_eq!(fdata.len(), run.page_size);
            let n_truncate = if i + 1 == n_appended { 8u32 } else { 0 };
            assert_eq!(&fhdr[4..8], &n_truncate.to_be_bytes());
            assert_eq!(&fhdr[8..24], &[0u8; 16]);
        }
        let last = m + 3 + n_appended as u32;
        let rewrite_start = 2 * n_appended;
        let pre_rewrite = run.image_after(run.commit_start + rewrite_start);
        assert_eq!(run.valid_chain(&pre_rewrite), (m + 1, 0));
        assert_eq!(writes.len(), rewrite_start + (last - (m + 1)) as usize);
        for (i, frame_no) in (m + 2..=last).enumerate() {
            assert_eq!(writes[rewrite_start + i].0, run.frame_offset(frame_no));
            assert_eq!(writes[rewrite_start + i].1.len(), WAL_FRAME_HDRSIZE);
        }
        assert_eq!(run.valid_chain(&run.final_wal), (last, 8));
        // The rolled-back images of pages 4 and 7 are not part of the committed state.
        assert_eq!(run.after.1[3], run.before.1[3]);
        assert_eq!(run.after.1[6], run.before.1[6]);
    }

    /// A database without a table carries 0 for the schema format (offset 44) and the text
    /// encoding (offset 56), exactly like a file C has only run `PRAGMA user_version`, an empty
    /// transaction, `journal_mode=WAL` or `VACUUM` on, and its encoding can still be chosen —
    /// by this pager or, after a reopen, by another one. The first table stamps both fields
    /// (`sqlite3StartTable`), after which the encoding is final.
    #[test]
    fn test_header_of_table_less_database_keeps_format_and_encoding_unset() {
        fn header_fields(vfs: &MemoryVfs, path: &Path) -> (u32, u32, i32) {
            let file = vfs.open(Some(path), OpenFlags::READONLY).unwrap();
            let mut hdr = [0u8; DB_HEADER_SIZE];
            assert_eq!(file.read_at(&mut hdr, 0).unwrap(), DB_HEADER_SIZE);
            let u = |off: usize| u32::from_be_bytes(hdr[off..off + 4].try_into().unwrap());
            (u(44), u(56), u(60) as i32)
        }
        let vfs = Arc::new(MemoryVfs::new());
        let path = Path::new("tableless.db");
        let flags = OpenFlags::READWRITE | OpenFlags::CREATE | OpenFlags::MAIN_DB;

        let mut pager = Pager::open_with_vfs(vfs.clone(), Some(path), flags).unwrap();
        pager.begin_write().unwrap();
        pager.header_mut().unwrap().user_version = 5;
        pager.commit().unwrap();
        assert_eq!(header_fields(&vfs, path), (0, 0, 5));
        assert_eq!(pager.encoding(), TextEncoding::Utf8);
        assert!(!pager.header().file_format_is_set());

        // The choice survives the header reloads at the start of later transactions and is
        // not written before a table exists.
        pager.set_encoding(TextEncoding::Utf16Be).unwrap();
        assert_eq!(pager.encoding(), TextEncoding::Utf16Be);
        pager.begin_write().unwrap();
        pager.header_mut().unwrap().user_version = 6;
        pager.commit().unwrap();
        pager.begin_read().unwrap();
        assert_eq!(pager.encoding(), TextEncoding::Utf16Be);
        pager.end_read_if_unused().unwrap();
        assert_eq!(header_fields(&vfs, path), (0, 0, 6));
        pager.close().unwrap();

        // Another connection sees an undecided file and may decide differently.
        let mut pager = Pager::open_with_vfs(vfs.clone(), Some(path), flags).unwrap();
        assert_eq!(pager.effective_encoding().unwrap(), TextEncoding::Utf8);
        pager.set_encoding(TextEncoding::Utf16Le).unwrap();
        pager.begin_write().unwrap();
        pager
            .header_mut()
            .unwrap()
            .set_file_format_for_first_table(4);
        pager.commit().unwrap();
        assert_eq!(header_fields(&vfs, path), (4, 2, 6));
        // From here on the encoding is fixed, for this pager and for new ones.
        pager.set_encoding(TextEncoding::Utf8).unwrap();
        assert_eq!(pager.encoding(), TextEncoding::Utf16Le);
        pager.close().unwrap();
        let mut pager = Pager::open_with_vfs(vfs.clone(), Some(path), flags).unwrap();
        pager.set_encoding(TextEncoding::Utf16Be).unwrap();
        assert_eq!(pager.effective_encoding().unwrap(), TextEncoding::Utf16Le);
        assert!(pager.header().file_format_is_set());
    }

    // ------------------------------------------------------------------------------------------
    // WAL intermediate states under I/O faults (`walLimitSize`, close-time checkpoint)
    // ------------------------------------------------------------------------------------------

    #[derive(Debug, PartialEq, Eq)]
    enum RecoveryCall {
        Delete { sync_dir: bool },
        CommitPhaseTwo,
        HasMoved,
        Lock(LockLevel),
        PersistWal { input: i32, output: i32 },
        WalClose,
        WalDelete,
        Unlock(LockLevel),
        JournalSync(SyncFlags),
        JournalSize,
        JournalClose,
        DatabaseClose,
    }

    /// What a [`FaultVfs`] injects and observes.
    #[derive(Default)]
    struct FaultCtl {
        /// Fail reads that touch the file prefix outside C's version probe.
        fail_db_prefix_read: std::sync::atomic::AtomicBool,
        fail_db_file_size: std::sync::atomic::AtomicBool,
        fail_page1_payload_read: std::sync::atomic::AtomicBool,
        /// Prefix preserved by a database/WAL short read; bool selects Ok(n) vs IOERR_SHORT_READ.
        short_page1: Mutex<Option<(usize, bool)>>,
        short_wal_only: std::sync::atomic::AtomicBool,
        db_reads: Mutex<Vec<(u64, usize)>>,
        db_writes: Mutex<Vec<(u64, usize)>>,
        /// `xFileSize` of `<db>-wal` fails once countdown reaches 0 (0 = disabled, 1 = fail next).
        fail_wal_file_size_at: std::sync::atomic::AtomicUsize,
        /// `xTruncate` of `<db>-wal` fails.
        fail_wal_truncate: std::sync::atomic::AtomicBool,
        page_write_error: Mutex<Option<(&'static str, i32)>>,
        journal_trace: Mutex<Option<JournalTrace>>,
        db_device_characteristics: std::sync::atomic::AtomicU32,
        // true injects the error after successfully removing the journal.
        journal_delete_error: Mutex<Option<bool>>,
        fail_journal_zero: AtomicBool,
        fail_hot_journal_sync: AtomicBool,
        db_sync_notification_error: Mutex<Option<i32>>,
        db_sync_notifications: Mutex<Vec<Option<PathBuf>>>,
        db_commit_phase_two_result: Mutex<Option<i32>>,
        persist_wal_override: Mutex<Option<i32>>,
        has_moved_reply: Mutex<Option<std::result::Result<bool, i32>>>,
        short_hot_journal_count: AtomicBool,
        fail_db_unlock: AtomicBool,
        fail_db_shared_unlock: AtomicBool,
        recovery_calls: Mutex<Vec<RecoveryCall>>,
        trace_close: AtomicBool,
        /// Ordered trace of the operations that matter for durability.
        events: Mutex<Vec<&'static str>>,
    }

    #[derive(Debug, PartialEq, Eq)]
    enum JournalCall {
        Read(u64, usize, usize),
        Write(u64, usize),
        Sync(SyncFlags),
    }

    #[derive(Default)]
    struct JournalTrace {
        calls: Vec<JournalCall>,
        fail_offset: Option<u64>,
        eof_probe_error: Option<i32>,
    }

    impl FaultCtl {
        fn record_close_call(&self, call: RecoveryCall) {
            if self.trace_close.load(std::sync::atomic::Ordering::Relaxed) {
                self.recovery_calls.lock().unwrap().push(call);
            }
        }

        fn take_events(&self) -> Vec<&'static str> {
            std::mem::take(&mut *self.events.lock().unwrap())
        }
    }

    /// VFS wrapper that can fail `file_size` / `truncate` on `-wal` files and records
    /// writes and syncs of the database and the `-wal`, and the removal of the `-wal`.
    struct FaultVfs {
        inner: Arc<dyn Vfs>,
        ctl: Arc<FaultCtl>,
    }

    struct FaultFile {
        inner: Box<dyn VfsFile>,
        ctl: Arc<FaultCtl>,
        is_wal: bool,
        is_db: bool,
        is_journal: bool,
    }

    impl Vfs for FaultVfs {
        fn name(&self) -> &str {
            self.inner.name()
        }
        fn lock_geometry(&self) -> LockGeometry {
            self.inner.lock_geometry()
        }
        fn open(&self, path: Option<&Path>, flags: OpenFlags) -> Result<Box<dyn VfsFile>> {
            let inner = self.inner.open(path, flags)?;
            let name = path
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default();
            Ok(Box::new(FaultFile {
                inner,
                ctl: self.ctl.clone(),
                is_wal: name.ends_with("-wal"),
                is_db: name.ends_with(".db"),
                is_journal: name.ends_with("-journal"),
            }))
        }
        fn delete(&self, path: &Path, sync_dir: bool) -> Result<()> {
            if path.to_string_lossy().ends_with("-wal") {
                self.ctl.events.lock().unwrap().push("wal-delete");
                self.ctl.record_close_call(RecoveryCall::WalDelete);
            }
            if path.to_string_lossy().ends_with("-journal") {
                self.ctl.recovery_calls.lock().unwrap().push(RecoveryCall::Delete { sync_dir });
                if let Some(after_delete) = self.ctl.journal_delete_error.lock().unwrap().take() {
                    if after_delete {
                        self.inner.delete(path, sync_dir)?;
                    }
                    return Err(SqliteError::with_extended(extended::SQLITE_IOERR_DELETE, "disk I/O error"));
                }
            }
            self.inner.delete(path, sync_dir)
        }
        fn exists(&self, path: &Path) -> Result<bool> {
            self.inner.exists(path)
        }
        fn full_pathname(&self, path: &Path) -> Result<PathBuf> {
            self.inner.full_pathname(path)
        }
        fn randomness(&self, buf: &mut [u8]) {
            self.inner.randomness(buf);
        }
    }

    impl VfsFile for FaultFile {
        fn has_moved(&self) -> Result<bool> {
            if self.is_db && let Some(reply) = *self.ctl.has_moved_reply.lock().unwrap() {
                self.ctl.record_close_call(RecoveryCall::HasMoved);
                return reply.map_err(|code| {
                    SqliteError::with_extended(code, ErrorCode::from_raw_primary(code).as_str())
                });
            }
            self.inner.has_moved()
        }

        fn persist_wal_mode(&self, mode: &mut i32) -> Option<Result<()>> {
            if !self.is_db || *mode >= 0 {
                return self.inner.persist_wal_mode(mode);
            }
            let input = *mode;
            let result = if let Some(output) = *self.ctl.persist_wal_override.lock().unwrap() {
                *mode = output;
                Some(Ok(()))
            } else {
                self.inner.persist_wal_mode(mode)
            };
            self.ctl.record_close_call(RecoveryCall::PersistWal { input, output: *mode });
            result
        }

        fn read_at(&self, buf: &mut [u8], offset: u64) -> Result<usize> {
            if buf.len() >= DB_HEADER_SIZE
                && ((self.is_db && offset == 0 && !self.ctl.short_wal_only.load(std::sync::atomic::Ordering::Relaxed)) || self.is_wal)
                && let Some((prefix, as_count)) = *self.ctl.short_page1.lock().unwrap()
            {
                let n = self.inner.read_at(buf, offset)?.min(prefix);
                buf[n..].fill(0);
                return if as_count { Ok(n) } else {
                    Err(SqliteError::with_extended(extended::SQLITE_IOERR_SHORT_READ, "disk I/O error"))
                };
            }
            if self.ctl.fail_page1_payload_read.load(std::sync::atomic::Ordering::Relaxed)
                && buf.len() >= 512 && ((self.is_db && offset == 0) || self.is_wal)
            {
                return Err(SqliteError::with_extended(extended::SQLITE_IOERR_READ, "disk I/O error"));
            }
            if self.is_db {
                self.ctl.db_reads.lock().unwrap().push((offset, buf.len()));
                if offset < 24 && self.ctl.fail_db_prefix_read.load(std::sync::atomic::Ordering::Relaxed) {
                    return Err(SqliteError::with_extended(extended::SQLITE_IOERR_READ, "disk I/O error"));
                }
            }
            if self.is_journal && offset == 8 && buf.len() == 4
                && self.ctl.short_hot_journal_count.swap(false, std::sync::atomic::Ordering::Relaxed)
            {
                buf.fill(0);
                return self.inner.read_at(&mut buf[..2], offset);
            }
            let count = self.inner.read_at(buf, offset)?;
            if self.is_journal && buf.len() == JOURNAL_MAGIC.len()
                && let Some(trace) = self.ctl.journal_trace.lock().unwrap().as_mut()
            {
                trace.calls.push(JournalCall::Read(offset, buf.len(), count));
                if count == 0 && let Some(code) = trace.eof_probe_error.take() {
                    return Err(SqliteError::with_extended(code, "disk I/O error"));
                }
            }
            Ok(count)
        }
        fn write_at(&self, buf: &[u8], offset: u64) -> Result<()> {
            if self.is_journal
                && let Some(trace) = self.ctl.journal_trace.lock().unwrap().as_mut()
            {
                trace.calls.push(JournalCall::Write(offset, buf.len()));
                if trace.fail_offset.take_if(|target| *target == offset).is_some() {
                    return Err(SqliteError::with_extended(extended::SQLITE_IOERR_WRITE, "disk I/O error"));
                }
            }
            if self.is_journal && offset == 0 && buf == [0; JOURNAL_HEADER_CORE_BYTES]
                && self.ctl.fail_journal_zero.swap(false, std::sync::atomic::Ordering::Relaxed)
            {
                return Err(SqliteError::with_extended(extended::SQLITE_IOERR_WRITE, "disk I/O error"));
            }
            let mut fault = self.ctl.page_write_error.lock().unwrap();
            if let Some((kind, code)) = *fault
                && ((kind == "db" && self.is_db) || (kind == "wal" && self.is_wal))
            {
                *fault = None;
                return Err(SqliteError::with_extended(code, "injected page write failure"));
            }
            drop(fault);
            if self.is_db {
                self.ctl.events.lock().unwrap().push("db-write");
                self.ctl.db_writes.lock().unwrap().push((offset, buf.len()));
            }
            self.inner.write_at(buf, offset)
        }
        fn truncate(&self, size: u64) -> Result<()> {
            if self.is_wal
                && self
                    .ctl
                    .fail_wal_truncate
                    .load(std::sync::atomic::Ordering::Relaxed)
            {
                return Err(SqliteError::new(
                    ErrorCode::IoErr,
                    "injected truncate failure",
                ));
            }
            self.inner.truncate(size)
        }
        fn notify_sync(&self, super_journal: Option<&Path>) -> Result<()> {
            if self.is_db {
                self.ctl.db_sync_notifications.lock().unwrap().push(super_journal.map(Path::to_path_buf));
                if let Some(code) = self.ctl.db_sync_notification_error.lock().unwrap().take() {
                    return Err(SqliteError::with_extended(code, ErrorCode::from_raw_primary(code).as_str()));
                }
            }
            self.inner.notify_sync(super_journal)
        }
        fn notify_commit_phase_two(&self) -> Result<()> {
            if self.is_db {
                self.ctl.recovery_calls.lock().unwrap().push(RecoveryCall::CommitPhaseTwo);
                match self.ctl.db_commit_phase_two_result.lock().unwrap().take() {
                    Some(0) => return Ok(()),
                    Some(code) => {
                        return Err(SqliteError::with_extended(code, ErrorCode::from_raw_primary(code).as_str()));
                    }
                    None => {}
                }
            }
            self.inner.notify_commit_phase_two()
        }
        fn sync(&self, flags: SyncFlags) -> Result<()> {
            if self.is_journal {
                self.ctl.record_close_call(RecoveryCall::JournalSync(flags));
                if let Some(trace) = self.ctl.journal_trace.lock().unwrap().as_mut() {
                    trace.calls.push(JournalCall::Sync(flags));
                }
            }
            if self.is_journal && self.ctl.fail_hot_journal_sync.swap(false, std::sync::atomic::Ordering::Relaxed) {
                return Err(SqliteError::with_extended(extended::SQLITE_IOERR_FSYNC, "disk I/O error"));
            }
            if self.is_db {
                self.ctl.events.lock().unwrap().push("db-sync");
            } else if self.is_wal {
                self.ctl.events.lock().unwrap().push("wal-sync");
            }
            self.inner.sync(flags)
        }
        fn file_size(&self) -> Result<u64> {
            if self.is_journal {
                self.ctl.record_close_call(RecoveryCall::JournalSize);
            }
            if self.is_db && self.ctl.fail_db_file_size.load(std::sync::atomic::Ordering::Relaxed) {
                return Err(SqliteError::with_extended(extended::SQLITE_IOERR_FSTAT, "disk I/O error"));
            }
            if self.is_wal {
                let prev = self
                    .ctl
                    .fail_wal_file_size_at
                    .load(std::sync::atomic::Ordering::Relaxed);
                if prev > 0 {
                    self.ctl
                        .fail_wal_file_size_at
                        .store(prev - 1, std::sync::atomic::Ordering::Relaxed);
                    if prev == 1 {
                        return Err(SqliteError::new(ErrorCode::IoErr, "injected fstat failure"));
                    }
                }
            }
            self.inner.file_size()
        }
        fn lock(&self, level: LockLevel) -> Result<()> {
            if self.is_db {
                self.ctl.record_close_call(RecoveryCall::Lock(level));
            }
            self.inner.lock(level)
        }
        fn unlock(&self, level: LockLevel) -> Result<()> {
            if self.is_db {
                use std::sync::atomic::Ordering::Relaxed;

                self.ctl.recovery_calls.lock().unwrap().push(RecoveryCall::Unlock(level));
                let fail = match level {
                    LockLevel::Shared => self.ctl.fail_db_shared_unlock.swap(false, Relaxed),
                    LockLevel::NoLock => self.ctl.fail_db_unlock.swap(false, Relaxed),
                    _ => false,
                };
                if fail {
                    return Err(SqliteError::with_extended(extended::SQLITE_IOERR_UNLOCK, "disk I/O error"));
                }
            }
            self.inner.unlock(level)
        }
        fn check_reserved_lock(&self) -> Result<bool> {
            self.inner.check_reserved_lock()
        }
        fn lock_level(&self) -> LockLevel {
            self.inner.lock_level()
        }
        fn lock_state_for_diagnostics(&self) -> Result<Option<LockLevel>> {
            self.inner.lock_state_for_diagnostics()
        }
        fn close(&mut self) -> Result<()> {
            if self.is_journal {
                self.ctl.record_close_call(RecoveryCall::JournalClose);
            } else if self.is_wal {
                self.ctl.record_close_call(RecoveryCall::WalClose);
            } else if self.is_db {
                self.ctl.record_close_call(RecoveryCall::DatabaseClose);
            }
            self.inner.close()
        }
        fn open_wal_shm_with_options(
            &self,
            options: ShmOpenOptions,
        ) -> Result<sqliters_vfs::WalShm> {
            self.inner.open_wal_shm_with_options(options)
        }
        fn supports_wal_shm(&self) -> bool {
            self.inner.supports_wal_shm()
        }
        fn device_characteristics(&self) -> u32 {
            let native = self.inner.device_characteristics();
            if self.is_db {
                native | self.ctl.db_device_characteristics.load(std::sync::atomic::Ordering::Relaxed)
            } else {
                native
            }
        }
        fn sector_size(&self) -> u32 {
            self.inner.sector_size()
        }
        fn is_readonly(&self) -> bool {
            self.inner.is_readonly()
        }
    }

    #[test]
    fn delete_commit_error_defers_recovery_and_respects_the_journal_commit_point() {
        use std::sync::atomic::Ordering::Relaxed;

        for (locking_mode, after_delete, retain_read) in [
            (LockingMode::Normal, false, false),
            (LockingMode::Exclusive, false, false),
            (LockingMode::Normal, true, true),
        ] {
            let ctl = Arc::new(FaultCtl::default());
            let vfs = Arc::new(FaultVfs { inner: Arc::new(MemoryVfs::new()), ctl: ctl.clone() });
            let path = Path::new("phase2.db");
            let journal = Path::new("phase2.db-journal");
            let flags = OpenFlags::READWRITE | OpenFlags::CREATE | OpenFlags::MAIN_DB;
            let mut pager = Pager::open_with_vfs(vfs.clone(), Some(path), flags).unwrap();
            pager.set_locking_mode(locking_mode);
            pager.begin_write().unwrap();
            let pgno = pager.allocate_raw_page().unwrap();
            pager.write_page(pgno).unwrap()[0] = 1;
            if retain_read {
                pager.page_ref(pgno).unwrap();
            }
            pager.commit_phase_one(None).unwrap();
            ctl.recovery_calls.lock().unwrap().clear();
            pager.commit_phase_two(retain_read, false).unwrap();
            if locking_mode == LockingMode::Normal {
                let mut expected_calls = vec![
                    RecoveryCall::Delete { sync_dir: false },
                    RecoveryCall::CommitPhaseTwo,
                    RecoveryCall::Unlock(LockLevel::Shared),
                ];
                if retain_read {
                    assert_eq!(*ctl.recovery_calls.lock().unwrap(), expected_calls);
                    assert_eq!(pager.transaction_state(), TransactionState::Read);
                    assert_eq!(pager.file.as_deref().unwrap().lock_level(), LockLevel::Shared);
                    pager.page_unref(pgno);
                    pager.end_read_if_unused().unwrap();
                }
                expected_calls.push(RecoveryCall::Unlock(LockLevel::NoLock));
                assert_eq!(*ctl.recovery_calls.lock().unwrap(), expected_calls);
                assert_eq!(pager.transaction_state(), TransactionState::Open);
                assert_eq!(pager.file.as_deref().unwrap().lock_level(), LockLevel::NoLock);
            }

            pager.begin_write().unwrap();
            pager.write_page(pgno).unwrap()[0] = 2;
            pager.page_ref(pgno).unwrap();
            pager.commit_phase_one(None).unwrap();
            ctl.recovery_calls.lock().unwrap().clear();
            let expected_code = if locking_mode == LockingMode::Exclusive {
                ctl.fail_journal_zero.store(true, Relaxed);
                extended::SQLITE_IOERR_WRITE
            } else {
                *ctl.journal_delete_error.lock().unwrap() = Some(after_delete);
                ctl.fail_db_shared_unlock.store(!after_delete, Relaxed);
                extended::SQLITE_IOERR_DELETE
            };
            let error = pager.commit_phase_two(false, false).unwrap_err();
            assert_eq!(error.extended_code, expected_code);
            if locking_mode == LockingMode::Normal {
                assert_eq!(
                    *ctl.recovery_calls.lock().unwrap(),
                    [
                        RecoveryCall::Delete { sync_dir: false },
                        RecoveryCall::Unlock(LockLevel::Shared),
                    ]
                );
            }
            assert_eq!(pager.page_ref(pgno).unwrap_err(), error);
            assert_eq!(pager.write_page(pgno).unwrap_err(), error);
            let epoch = pager.pcache_epoch();
            assert_eq!(pager.rollback().unwrap_err(), error);
            assert_eq!(pager.begin_read().unwrap_err(), error);
            assert_eq!(pager.pcache_epoch(), epoch);
            assert_eq!(vfs.exists(journal).unwrap(), !after_delete);

            if !after_delete && locking_mode == LockingMode::Normal {
                // The next reader must recover even if unlocking left the VFS
                // reporting EXCLUSIVE. A second fault must leave the journal hot.
                ctl.fail_db_unlock.store(true, Relaxed);
                ctl.fail_hot_journal_sync.store(true, Relaxed);
            }
            pager.page_unref(pgno);
            assert_eq!(pager.transaction_state(), TransactionState::Open);
            assert_ne!(pager.pcache_epoch(), epoch);
            if !after_delete && locking_mode == LockingMode::Normal {
                assert_eq!(pager.begin_read().unwrap_err().extended_code, extended::SQLITE_IOERR_FSYNC);
                assert!(vfs.exists(journal).unwrap());

                // A VFS short count on the hot header is an error and
                // preserves the journal for the next recovery attempt.
                ctl.short_hot_journal_count.store(true, Relaxed);
                assert_eq!(pager.begin_read().unwrap_err().extended_code, extended::SQLITE_IOERR_SHORT_READ);
                assert!(vfs.exists(journal).unwrap());
            }
            pager.begin_read().unwrap();
            assert_eq!(pager.read_page(pgno).unwrap()[0], if after_delete { 2 } else { 1 });
            if locking_mode == LockingMode::Exclusive {
                let cold = vfs_file_image(vfs.as_ref(), journal);
                assert_eq!(&cold[..JOURNAL_HEADER_CORE_BYTES], &[0; JOURNAL_HEADER_CORE_BYTES]);
            } else {
                assert!(!vfs.exists(journal).unwrap());
            }
            pager.end_read_if_unused().unwrap();
            pager.close().unwrap();
            assert!(!vfs.exists(journal).unwrap());
        }
    }

    #[test]
    fn commit_phase_two_notifies_after_delete_and_preserves_committed_data() {
        use std::sync::atomic::Ordering::Relaxed;

        for notification in [ErrorCode::NotFound as i32, extended::SQLITE_IOERR_WRITE] {
            let ctl = Arc::new(FaultCtl::default());
            let vfs = Arc::new(FaultVfs { inner: Arc::new(MemoryVfs::new()), ctl: ctl.clone() });
            let path = Path::new("phase2-notify.db");
            let journal = Path::new("phase2-notify.db-journal");
            let flags = OpenFlags::READWRITE | OpenFlags::CREATE | OpenFlags::MAIN_DB;
            let mut pager = Pager::open_with_vfs(vfs.clone(), Some(path), flags).unwrap();
            pager.begin_write().unwrap();
            let page = pager.allocate_raw_page().unwrap();
            pager.write_page(page).unwrap()[0] = 1;
            pager.commit().unwrap();

            pager.begin_write().unwrap();
            pager.write_page(page).unwrap()[0] = 2;
            pager.commit_phase_one(None).unwrap();
            ctl.recovery_calls.lock().unwrap().clear();
            *ctl.db_commit_phase_two_result.lock().unwrap() = Some(notification);
            let fail = notification == extended::SQLITE_IOERR_WRITE;
            ctl.fail_db_shared_unlock.store(fail, Relaxed);
            let result = pager.commit_phase_two(false, false);
            let mut expected = vec![
                RecoveryCall::Delete { sync_dir: false },
                RecoveryCall::CommitPhaseTwo,
                RecoveryCall::Unlock(LockLevel::Shared),
            ];
            if fail {
                let error = result.unwrap_err();
                assert_eq!(error.extended_code, extended::SQLITE_IOERR_WRITE);
                assert!(!ctl.fail_db_shared_unlock.load(Relaxed));
                assert_eq!(*ctl.recovery_calls.lock().unwrap(), expected);
                assert_eq!(pager.rollback().unwrap_err(), error);
            } else {
                result.unwrap();
                expected.push(RecoveryCall::Unlock(LockLevel::NoLock));
                assert_eq!(*ctl.recovery_calls.lock().unwrap(), expected);
            }

            assert!(!vfs.exists(journal).unwrap());
            pager.close().unwrap();
            let mut reader = Pager::open_with_vfs(vfs.clone(), Some(path), flags).unwrap();
            reader.begin_read().unwrap();
            assert_eq!(reader.read_page(page).unwrap()[0], 2);
            reader.close().unwrap();
        }
    }

    #[test]
    fn exclusive_persist_notifies_phase_two_only_after_a_write() {
        let ctl = Arc::new(FaultCtl::default());
        let vfs = Arc::new(FaultVfs { inner: Arc::new(MemoryVfs::new()), ctl: ctl.clone() });
        let path = Path::new("exclusive-persist-commit.db");
        let journal = Path::new("exclusive-persist-commit.db-journal");
        let flags = OpenFlags::READWRITE | OpenFlags::CREATE | OpenFlags::MAIN_DB;
        let mut pager = Pager::open_with_vfs(vfs.clone(), Some(path), flags).unwrap();
        pager.begin_write().unwrap();
        let page = pager.allocate_raw_page().unwrap();
        pager.write_page(page).unwrap()[0] = 1;
        pager.commit().unwrap();
        pager.set_locking_mode(LockingMode::Exclusive);
        assert_eq!(pager.set_journal_mode(JournalMode::Persist).unwrap(), JournalMode::Persist);

        pager.begin_write().unwrap();
        pager.write_page(page).unwrap()[0] = 2;
        ctl.recovery_calls.lock().unwrap().clear();
        pager.commit().unwrap();
        assert_eq!(*ctl.recovery_calls.lock().unwrap(), [RecoveryCall::CommitPhaseTwo]);
        let retained = vfs_file_image(vfs.as_ref(), journal);
        assert_eq!(&retained[..JOURNAL_HEADER_CORE_BYTES], &[0; JOURNAL_HEADER_CORE_BYTES]);

        ctl.recovery_calls.lock().unwrap().clear();
        let error = extended::SQLITE_IOERR_WRITE;
        *ctl.db_commit_phase_two_result.lock().unwrap() = Some(error);
        pager.begin_write().unwrap();
        pager.commit().unwrap();
        assert!(ctl.recovery_calls.lock().unwrap().is_empty());
        assert_eq!(ctl.db_commit_phase_two_result.lock().unwrap().take(), Some(error));
        assert_eq!(vfs_file_image(vfs.as_ref(), journal), retained);
        pager.close().unwrap();

        let mut reader = Pager::open_with_vfs(vfs, Some(path), flags).unwrap();
        reader.begin_read().unwrap();
        assert_eq!(reader.read_page(page).unwrap()[0], 2);
        reader.close().unwrap();
    }

    #[test]
    fn spill_rollback_writes_only_synced_journal_records_unless_synchronous_is_off() {
        for synchronous in [0, 1, 2] {
            let ctl = Arc::new(FaultCtl::default());
            let vfs = Arc::new(FaultVfs {
                inner: Arc::new(MemoryVfs::new()),
                ctl: ctl.clone(),
            });
            let path = Path::new("spill-rollback.db");
            let flags = OpenFlags::READWRITE | OpenFlags::CREATE | OpenFlags::MAIN_DB;
            let mut pager = Pager::open_with_vfs(vfs.clone(), Some(path), flags).unwrap();
            pager.begin_write().unwrap();
            let spilled = pager.allocate_raw_page().unwrap();
            let cached = pager.allocate_raw_page().unwrap();
            pager.write_page(spilled).unwrap()[0] = 1;
            pager.write_page(cached).unwrap()[0] = 2;
            pager.commit().unwrap();
            let original = vfs_file_image(vfs.as_ref(), path);
            let page_size = pager.header().page_size as usize;
            let spilled_offset = u64::from(spilled - 1) * page_size as u64;
            let cached_offset = u64::from(cached - 1) * page_size as u64;

            pager.set_synchronous(synchronous);
            pager.begin_write().unwrap();
            pager.write_page(spilled).unwrap()[0] = 3;
            // (the end of the journal record of each page, `*pOffset` of pager_playback_one_page)
            let spilled_end = pager.journal_off;
            assert_eq!(pager.flush_unreferenced_dirty().unwrap(), 1);
            pager.write_page(cached).unwrap()[0] = 4;
            let cached_end = pager.journal_off;
            if synchronous > 0 {
                assert!(spilled_end <= pager.journal_hdr);
                assert!(cached_end > pager.journal_hdr);
            }
            let before_rollback = vfs_file_image(vfs.as_ref(), path);
            assert_eq!(before_rollback[spilled_offset as usize], 3);
            assert_eq!(before_rollback[cached_offset as usize], 2);
            assert_eq!(pager.read_page_unchecked(cached).unwrap()[0], 4);

            ctl.db_writes.lock().unwrap().clear();
            pager.rollback_retaining_read(true).unwrap();
            let mut expected_writes = vec![(spilled_offset, page_size)];
            if synchronous == 0 {
                expected_writes.push((cached_offset, page_size));
            }
            assert_eq!(*ctl.db_writes.lock().unwrap(), expected_writes, "synchronous={synchronous}");
            assert_eq!(vfs_file_image(vfs.as_ref(), path), original);
            assert_eq!(pager.read_page_unchecked(spilled).unwrap()[0], 1);
            assert_eq!(pager.read_page_unchecked(cached).unwrap()[0], 2);
            pager.end_read_if_unused().unwrap();
            pager.close().unwrap();
        }
    }

    #[test]
    fn disk_journal_records_advance_only_after_all_three_writes() {
        for failed_part in [None, Some(0), Some(1), Some(2)] {
            let ctl = Arc::new(FaultCtl::default());
            let vfs = Arc::new(FaultVfs { inner: Arc::new(MemoryVfs::new()), ctl: ctl.clone() });
            let path = Path::new("journal-record.db");
            let journal = Path::new("journal-record.db-journal");
            let flags = OpenFlags::READWRITE | OpenFlags::CREATE | OpenFlags::MAIN_DB;
            let mut pager = Pager::open_with_vfs(vfs.clone(), Some(path), flags).unwrap();
            assert_eq!(pager.db_kind(), DatabaseKind::NamedDisk);
            pager.begin_write().unwrap();
            let page = pager.allocate_raw_page().unwrap();
            pager.write_page(page).unwrap()[0] = 1;
            pager.commit().unwrap();
            let original = vfs_file_image(vfs.as_ref(), path);

            pager.begin_write().unwrap();
            let record_start = u64::from(pager.journal_sector_size);
            let page_size = pager.page_size() as usize;
            let writes = [
                (record_start, 4),
                (record_start + 4, page_size),
                (record_start + 4 + page_size as u64, 4),
            ];
            let record_end = writes[2].0 + 4;
            let fail_offset = failed_part.map(|part| writes[part].0);
            *ctl.journal_trace.lock().unwrap() = Some(JournalTrace {
                fail_offset,
                ..JournalTrace::default()
            });
            let result = pager.write_page(page);
            if failed_part.is_some() {
                assert_eq!(result.unwrap_err().extended_code, extended::SQLITE_IOERR_WRITE);
            } else {
                result.unwrap()[0] = 2;
            }
            let trace = ctl.journal_trace.lock().unwrap().take().unwrap();
            assert_eq!(trace.fail_offset, None);
            let record_writes: Vec<_> = trace.calls.into_iter()
                .filter_map(|call| match call {
                    JournalCall::Write(offset, size) if offset >= record_start => Some((offset, size)),
                    _ => None,
                })
                .collect();
            let attempted = failed_part.map_or(writes.len(), |part| part + 1);
            assert_eq!(record_writes, writes[..attempted]);
            assert_eq!(vfs_file_image(vfs.as_ref(), journal).len() as u64,
                fail_offset.unwrap_or(record_end));
            assert_eq!(vfs_file_image(vfs.as_ref(), path), original);

            let complete = failed_part.is_none();
            assert_eq!(pager.journal_off, if complete { record_end } else { record_start });
            assert_eq!(pager.journal_records_written, u32::from(complete));
            assert_eq!(pager.tx_journaled.test(page), complete);
            let slot = pager.cache.slot_of(page).unwrap();
            assert_ne!(pager.cache.flags(slot) & PGHDR_NEED_SYNC, 0);

            if complete {
                pager.commit().unwrap();
            } else {
                pager.rollback().unwrap();
                assert_eq!(vfs_file_image(vfs.as_ref(), path), original);
            }
            pager.close().unwrap();
            assert!(!vfs.exists(journal).unwrap());
            let mut reader = Pager::open_with_vfs(vfs.clone(), Some(path), flags).unwrap();
            reader.begin_read().unwrap();
            assert_eq!(reader.read_page(page).unwrap()[0], if complete { 2 } else { 1 });
            reader.close().unwrap();
        }
    }

    #[test]
    fn journal_header_and_sync_follow_main_database_device_characteristics() {
        use std::sync::atomic::Ordering::Relaxed;
        use JournalCall::{Sync, Write};

        let promote = Write(0, 12);
        let initial_sync = Sync(SyncFlags::Full);
        let final_sync = Sync(SyncFlags::FullDataOnly);
        for (capabilities, expected) in [
            (0, &[initial_sync, promote, final_sync][..]),
            (IOCAP_SAFE_APPEND, &[Sync(SyncFlags::FullDataOnly)]),
            (IOCAP_SEQUENTIAL, &[Write(0, 12)]),
            (IOCAP_SAFE_APPEND | IOCAP_SEQUENTIAL, &[]),
        ] {
            let ctl = Arc::new(FaultCtl::default());
            ctl.db_device_characteristics.store(capabilities, Relaxed);
            let vfs = Arc::new(FaultVfs { inner: Arc::new(MemoryVfs::new()), ctl: ctl.clone() });
            let path = Path::new("journal-caps.db");
            let journal = Path::new("journal-caps.db-journal");
            let flags = OpenFlags::READWRITE | OpenFlags::CREATE | OpenFlags::MAIN_DB;
            let mut pager = Pager::open_with_vfs(vfs.clone(), Some(path), flags).unwrap();
            pager.set_journal_mode(JournalMode::Persist).unwrap();
            pager.set_synchronous(2);
            pager.set_full_sync_flags(true, false);
            pager.begin_write().unwrap();
            let page = pager.allocate_raw_page().unwrap();
            pager.write_page(page).unwrap()[0] = 1;
            pager.commit().unwrap();

            pager.begin_write().unwrap();
            pager.write_page(page).unwrap()[0] = 2;
            let initial = vfs_file_image(vfs.as_ref(), journal);
            let safe_append = capabilities & IOCAP_SAFE_APPEND != 0;
            if safe_append {
                assert_eq!(&initial[..8], &JOURNAL_MAGIC);
                assert_eq!(&initial[8..12], &u32::MAX.to_be_bytes());
            } else {
                assert_eq!(&initial[..12], &[0; 12]);
            }

            *ctl.journal_trace.lock().unwrap() = Some(JournalTrace::default());
            pager.commit_phase_one(None).unwrap();
            let mut trace = ctl.journal_trace.lock().unwrap();
            let header_calls: Vec<_> = std::mem::take(&mut trace.as_mut().unwrap().calls)
                .into_iter()
                .filter(|call| matches!(call, Write(0, 12) | Sync(_)))
                .collect();
            assert_eq!(header_calls, expected, "device capabilities {capabilities:#x}");
            drop(trace);
            let promoted = vfs_file_image(vfs.as_ref(), journal);
            assert_eq!(&promoted[..8], &JOURNAL_MAGIC);
            let n_rec = if safe_append { u32::MAX } else { 2 };
            assert_eq!(&promoted[8..12], &n_rec.to_be_bytes());

            pager.commit_phase_two(false, false).unwrap();
            assert_eq!(
                ctl.journal_trace.lock().unwrap().take().unwrap().calls,
                [Write(0, JOURNAL_HEADER_CORE_BYTES), Sync(SyncFlags::FullDataOnly)]
            );
            pager.close().unwrap();
        }
    }

    #[test]
    fn journal_stale_header_probe_accepts_both_eof_representations() {
        use JournalCall::{Read, Sync, Write};

        let mut committed = None;
        for eof_probe_error in [
            None,
            Some(extended::SQLITE_IOERR_SHORT_READ),
            Some(extended::SQLITE_IOERR_READ),
        ] {
            let ctl = Arc::new(FaultCtl::default());
            let vfs = Arc::new(FaultVfs { inner: Arc::new(MemoryVfs::new()), ctl: ctl.clone() });
            let path = Path::new("journal-eof.db");
            let journal = Path::new("journal-eof.db-journal");
            let flags = OpenFlags::READWRITE | OpenFlags::CREATE | OpenFlags::MAIN_DB;
            let mut pager = Pager::open_with_vfs(vfs.clone(), Some(path), flags).unwrap();
            assert_eq!(pager.db_kind(), DatabaseKind::NamedDisk);
            pager.set_synchronous(1);
            pager.begin_write().unwrap();
            let page = pager.allocate_raw_page().unwrap();
            pager.write_page(page).unwrap()[0] = 1;
            pager.commit().unwrap();
            let original = vfs_file_image(vfs.as_ref(), path);

            pager.begin_write().unwrap();
            pager.write_page(page).unwrap()[0] = 2;
            let sector = pager.journal_sector_size;
            let record_size = u64::from(pager.page_size()) + 8;
            let probe_offset = super_journal::journal_hdr_offset(
                u64::from(sector) + 2 * record_size,
                sector,
            );
            *ctl.journal_trace.lock().unwrap() = Some(JournalTrace {
                eof_probe_error,
                ..JournalTrace::default()
            });
            let result = pager.commit();
            let trace = ctl.journal_trace.lock().unwrap().take().unwrap();
            assert_eq!(trace.eof_probe_error, None);
            let header_calls: Vec<_> = trace.calls.into_iter()
                .filter(|call| matches!(call, Read(..) | Write(0, 12) | Sync(_)))
                .collect();

            let failed = eof_probe_error == Some(extended::SQLITE_IOERR_READ);
            if failed {
                assert_eq!(result.unwrap_err().extended_code, extended::SQLITE_IOERR_READ);
                assert_eq!(header_calls, [Read(probe_offset, 8, 0)]);
                assert_eq!(vfs_file_image(vfs.as_ref(), path), original);
                pager.rollback().unwrap();
                assert_eq!(vfs_file_image(vfs.as_ref(), path), original);
            } else {
                result.unwrap();
                assert_eq!(
                    header_calls,
                    [Read(probe_offset, 8, 0), Write(0, 12), Sync(SyncFlags::Normal)]
                );
                let image = vfs_file_image(vfs.as_ref(), path);
                if let Some(ref expected) = committed {
                    assert_eq!(&image, expected);
                } else {
                    committed = Some(image);
                }
            }
            pager.close().unwrap();
            assert!(!vfs.exists(journal).unwrap());
            let mut reader = Pager::open_with_vfs(vfs.clone(), Some(path), flags).unwrap();
            reader.begin_read().unwrap();
            assert_eq!(reader.read_page(page).unwrap()[0], if failed { 1 } else { 2 });
            reader.close().unwrap();
        }
    }

    #[test]
    fn hot_delete_finalization_respects_directory_sync_and_first_error() {
        use std::sync::atomic::Ordering::Relaxed;

        for (synchronous, sync_dir) in [(2, false), (3, true)] {
            let ctl = Arc::new(FaultCtl::default());
            let vfs = Arc::new(FaultVfs { inner: Arc::new(MemoryVfs::new()), ctl: ctl.clone() });
            let path = Path::new("hot-delete.db");
            let journal = Path::new("hot-delete.db-journal");
            let flags = OpenFlags::READWRITE | OpenFlags::CREATE | OpenFlags::MAIN_DB;
            let mut pager = Pager::open_with_vfs(vfs.clone(), Some(path), flags).unwrap();
            pager.set_synchronous(synchronous);
            pager.begin_write().unwrap();
            let page = pager.allocate_raw_page().unwrap();
            pager.write_page(page).unwrap()[0] = 1;
            pager.commit().unwrap();

            // Stop the next commit just before unlinking its hot journal.
            pager.begin_write().unwrap();
            pager.write_page(page).unwrap()[0] = 2;
            pager.commit_phase_one(None).unwrap();
            *ctl.journal_delete_error.lock().unwrap() = Some(false);
            let error = pager.commit_phase_two(false, false).unwrap_err();
            assert_eq!(error.extended_code, extended::SQLITE_IOERR_DELETE);
            assert_eq!(pager.rollback().unwrap_err(), error);
            assert!(vfs.exists(journal).unwrap());

            ctl.recovery_calls.lock().unwrap().clear();
            *ctl.journal_delete_error.lock().unwrap() = Some(false);
            ctl.fail_db_shared_unlock.store(true, Relaxed);
            assert_eq!(pager.begin_read().unwrap_err().extended_code, extended::SQLITE_IOERR_DELETE);
            assert!(vfs.exists(journal).unwrap());
            assert!(!ctl.fail_db_shared_unlock.load(Relaxed));
            assert_eq!(
                *ctl.recovery_calls.lock().unwrap(),
                [
                    RecoveryCall::Delete { sync_dir },
                    RecoveryCall::Unlock(LockLevel::Shared),
                    RecoveryCall::Unlock(LockLevel::NoLock),
                ]
            );

            ctl.recovery_calls.lock().unwrap().clear();
            pager.begin_read().unwrap();
            assert_eq!(pager.read_page(page).unwrap()[0], 1);
            assert!(!vfs.exists(journal).unwrap());
            assert_eq!(
                *ctl.recovery_calls.lock().unwrap(),
                [RecoveryCall::Delete { sync_dir }, RecoveryCall::Unlock(LockLevel::Shared)]
            );
            pager.end_read_if_unused().unwrap();
            pager.close().unwrap();
        }
    }

    #[test]
    fn hot_journal_sync_notification_preserves_retry_with_synchronous_off() {
        let ctl = Arc::new(FaultCtl::default());
        let vfs = Arc::new(FaultVfs { inner: Arc::new(MemoryVfs::new()), ctl: ctl.clone() });
        let path = Path::new("hot-sync.db");
        let journal = Path::new("hot-sync.db-journal");
        let flags = OpenFlags::READWRITE | OpenFlags::CREATE | OpenFlags::MAIN_DB;
        let mut pager = Pager::open_with_vfs(vfs.clone(), Some(path), flags).unwrap();
        pager.begin_write().unwrap();
        let page = pager.allocate_raw_page().unwrap();
        pager.write_page(page).unwrap()[0] = 1;
        pager.commit().unwrap();

        pager.begin_write().unwrap();
        pager.write_page(page).unwrap()[0] = 2;
        pager.commit_phase_one(None).unwrap();
        *ctl.journal_delete_error.lock().unwrap() = Some(false);
        let error = pager.commit_phase_two(false, false).unwrap_err();
        assert_eq!(error.extended_code, extended::SQLITE_IOERR_DELETE);
        assert_eq!(pager.rollback().unwrap_err(), error);
        let hot = vfs_file_image(vfs.as_ref(), journal);

        pager.set_synchronous(0);
        ctl.take_events();
        *ctl.db_sync_notification_error.lock().unwrap() = Some(ErrorCode::IoErr as i32);
        assert_eq!(pager.begin_read().unwrap_err().extended_code, ErrorCode::IoErr as i32);
        assert_eq!(vfs_file_image(vfs.as_ref(), journal), hot);
        assert_eq!(*ctl.db_sync_notifications.lock().unwrap(), [None]);
        assert!(!ctl.take_events().contains(&"db-sync"));

        *ctl.db_sync_notification_error.lock().unwrap() = Some(ErrorCode::NotFound as i32);
        pager.begin_read().unwrap();
        assert_eq!(pager.read_page(page).unwrap()[0], 1);
        assert!(!vfs.exists(journal).unwrap());
        assert_eq!(*ctl.db_sync_notifications.lock().unwrap(), [None, None]);
        assert!(!ctl.take_events().contains(&"db-sync"));
        pager.end_read_if_unused().unwrap();
        pager.close().unwrap();
    }

    #[test]
    fn exclusive_delete_reuses_cold_journal_until_normal_reader_or_close() {
        let vfs = Arc::new(MemoryVfs::new());
        let path = Path::new("retained.db");
        let journal = Path::new("retained.db-journal");
        let flags = OpenFlags::READWRITE | OpenFlags::CREATE | OpenFlags::MAIN_DB;
        let mut pager = Pager::open_with_vfs(vfs.clone(), Some(path), flags).unwrap();
        pager.set_locking_mode(LockingMode::Exclusive);
        pager.begin_write().unwrap();
        let page = pager.allocate_raw_page().unwrap();
        pager.write_page(page).unwrap()[0] = 1;
        pager.commit().unwrap();
        assert_eq!(pager.journal_mode(), JournalMode::Delete);
        let cold = vfs_file_image(vfs.as_ref(), journal);
        assert_eq!(&cold[..JOURNAL_HEADER_CORE_BYTES], &[0; JOURNAL_HEADER_CORE_BYTES]);

        pager.begin_write().unwrap();
        pager.write_page(page).unwrap()[0] = 2;
        pager.rollback().unwrap();
        let cold = vfs_file_image(vfs.as_ref(), journal);
        assert_eq!(&cold[..JOURNAL_HEADER_CORE_BYTES], &[0; JOURNAL_HEADER_CORE_BYTES]);

        pager.set_locking_mode(LockingMode::Normal);
        assert!(vfs.exists(journal).unwrap());
        pager.begin_read().unwrap();
        assert_eq!(pager.read_page(page).unwrap()[0], 1);
        pager.end_read_if_unused().unwrap();
        assert!(!vfs.exists(journal).unwrap());

        pager.set_locking_mode(LockingMode::Exclusive);
        pager.set_journal_size_limit(0);
        pager.begin_write().unwrap();
        pager.write_page(page).unwrap()[0] = 3;
        pager.commit().unwrap();
        assert!(vfs.exists(journal).unwrap());
        assert!(vfs_file_image(vfs.as_ref(), journal).is_empty());
        pager.close().unwrap();
        assert!(!vfs.exists(journal).unwrap());
    }

    #[test]
    fn idle_exclusive_persist_close_syncs_and_releases_handles_in_order() {
        use std::sync::atomic::Ordering::Relaxed;

        let ctl = Arc::new(FaultCtl::default());
        let vfs = Arc::new(FaultVfs { inner: Arc::new(MemoryVfs::new()), ctl: ctl.clone() });
        let path = Path::new("close-persist.db");
        let journal = Path::new("close-persist.db-journal");
        let flags = OpenFlags::READWRITE | OpenFlags::CREATE | OpenFlags::MAIN_DB;
        let mut pager = Pager::open_with_vfs(vfs.clone(), Some(path), flags).unwrap();
        assert_eq!(pager.set_journal_mode(JournalMode::Persist).unwrap(), JournalMode::Persist);
        pager.set_locking_mode(LockingMode::Exclusive);
        pager.begin_write().unwrap();
        let page = pager.allocate_raw_page().unwrap();
        pager.write_page(page).unwrap()[0] = 1;
        pager.commit().unwrap();
        assert_eq!(pager.transaction_state(), TransactionState::Open);
        assert_eq!(pager.db_file().unwrap().lock_level(), LockLevel::Exclusive);
        let retained = vfs_file_image(vfs.as_ref(), journal);

        ctl.recovery_calls.lock().unwrap().clear();
        ctl.trace_close.store(true, Relaxed);
        pager.close().unwrap();
        ctl.trace_close.store(false, Relaxed);
        assert_eq!(
            *ctl.recovery_calls.lock().unwrap(),
            [
                RecoveryCall::JournalSync(SyncFlags::Normal),
                RecoveryCall::JournalSize,
                RecoveryCall::Unlock(LockLevel::Shared),
                RecoveryCall::JournalClose,
                RecoveryCall::Unlock(LockLevel::NoLock),
                RecoveryCall::DatabaseClose,
            ]
        );
        assert_eq!(vfs_file_image(vfs.as_ref(), journal), retained);
    }

    #[test]
    fn hot_zero_record_count_does_not_replay_retained_bytes() {
        let ctl = Arc::new(FaultCtl::default());
        let vfs = Arc::new(FaultVfs { inner: Arc::new(MemoryVfs::new()), ctl: ctl.clone() });
        let path = Path::new("tail.db");
        let journal = Path::new("tail.db-journal");
        let flags = OpenFlags::READWRITE | OpenFlags::CREATE | OpenFlags::MAIN_DB;
        let mut pager = Pager::open_with_vfs(vfs.clone(), Some(path), flags).unwrap();
        pager.begin_write().unwrap();
        let page = pager.allocate_raw_page().unwrap();
        pager.write_page(page).unwrap()[0] = 1;
        pager.commit().unwrap();
        pager.begin_write().unwrap();
        pager.write_page(page).unwrap()[0] = 2;
        pager.commit_phase_one(None).unwrap();
        *ctl.journal_delete_error.lock().unwrap() = Some(false);
        assert_eq!(pager.commit_phase_two(false, false).unwrap_err().extended_code, extended::SQLITE_IOERR_DELETE);
        assert!(pager.rollback().is_err());

        // Keep the payload and its checksums intact, as with a reused
        // journal, but mark the section as an unsynced zero-record tail.
        let mut journal_fd = vfs.open(Some(journal), OpenFlags::READWRITE).unwrap();
        journal_fd.write_at(&0u32.to_be_bytes(), 8).unwrap();
        journal_fd.close().unwrap();
        pager.begin_read().unwrap();
        assert_eq!(pager.read_page(page).unwrap()[0], 2);
        pager.end_read_if_unused().unwrap();
        assert!(!vfs.exists(journal).unwrap());
    }

    #[test]
    fn an_empty_database_does_not_replay_a_journal_from_another_database() {
        let ctl = Arc::new(FaultCtl::default());
        let vfs = Arc::new(FaultVfs { inner: Arc::new(MemoryVfs::new()), ctl: ctl.clone() });
        let path = Path::new("empty.db");
        let journal = Path::new("empty.db-journal");
        let flags = OpenFlags::READWRITE | OpenFlags::CREATE | OpenFlags::MAIN_DB;
        let mut pager = Pager::open_with_vfs(vfs.clone(), Some(path), flags).unwrap();
        pager.begin_write().unwrap();
        let page = pager.allocate_raw_page().unwrap();
        pager.write_page(page).unwrap()[0] = 1;
        pager.commit().unwrap();
        pager.begin_write().unwrap();
        pager.write_page(page).unwrap()[0] = 2;
        pager.commit_phase_one(None).unwrap();
        *ctl.journal_delete_error.lock().unwrap() = Some(false);
        assert_eq!(pager.commit_phase_two(false, false).unwrap_err().extended_code, extended::SQLITE_IOERR_DELETE);
        assert!(pager.rollback().is_err());
        pager.close().unwrap();
        assert!(vfs.exists(journal).unwrap());

        let mut db = vfs.open(Some(path), OpenFlags::READWRITE).unwrap();
        db.truncate(0).unwrap();
        db.close().unwrap();
        let mut fresh = Pager::open_with_vfs(vfs.clone(), Some(path), flags).unwrap();
        fresh.begin_read().unwrap();
        assert_eq!(fresh.page_count(), 0);
        assert!(!vfs.exists(journal).unwrap());
        fresh.end_read_if_unused().unwrap();
        fresh.close().unwrap();
        let db = vfs.open(Some(path), OpenFlags::READONLY).unwrap();
        assert_eq!(db.file_size().unwrap(), 0);
    }

    #[test]
    fn hot_journal_replays_duplicate_valid_records_in_order() {
        let vfs = Arc::new(MemoryVfs::new());
        let path = Path::new("duplicate.db");
        let journal_path = Path::new("duplicate.db-journal");
        let flags = OpenFlags::READWRITE | OpenFlags::CREATE | OpenFlags::MAIN_DB;
        let mut pager = Pager::open_with_vfs(vfs.clone(), Some(path), flags).unwrap();
        pager.begin_write().unwrap();
        let pgno = pager.allocate_raw_page().unwrap();
        pager.write_page(pgno).unwrap()[0] = 3;
        pager.commit().unwrap();
        let page_size = pager.page_size();
        let n_page = pager.page_count();
        pager.close().unwrap();

        let nonce = 17u32;
        let sector = 512u32;
        let mut journal = Vec::from(JOURNAL_MAGIC);
        for word in [2u32, nonce, n_page, sector, page_size] {
            journal.extend(word.to_be_bytes());
        }
        journal.resize(sector as usize, 0);
        for tag in [1, 2] {
            let mut page = vec![0u8; page_size as usize];
            page[0] = tag;
            let check = Pager::journal_checksum(nonce, &page);
            journal.extend(pgno.to_be_bytes());
            journal.extend(page);
            journal.extend(check.to_be_bytes());
        }
        for mode in [JournalMode::Delete, JournalMode::Persist, JournalMode::Truncate] {
            let mut db = vfs.open(Some(path), OpenFlags::READWRITE | OpenFlags::MAIN_DB).unwrap();
            db.write_at(&[3], u64::from(pgno - 1) * u64::from(page_size)).unwrap();
            db.close().unwrap();

            let mut pager = Pager::open_with_vfs(vfs.clone(), Some(path), flags).unwrap();
            assert_eq!(pager.set_journal_mode(mode).unwrap(), mode);
            pager.begin_read().unwrap();
            pager.end_read_if_unused().unwrap();

            // Install the hot journal after configuring the idle reader.
            let mut file = vfs.open(Some(journal_path), OpenFlags::READWRITE | OpenFlags::CREATE).unwrap();
            file.write_at(&journal, 0).unwrap();
            file.close().unwrap();

            pager.begin_read().unwrap();
            assert_eq!(pager.read_page(pgno).unwrap()[0], 2);
            pager.end_read_if_unused().unwrap();
            pager.close().unwrap();

            match mode {
                JournalMode::Delete => assert!(!vfs.exists(journal_path).unwrap()),
                JournalMode::Persist => {
                    let retained = vfs_file_image(vfs.as_ref(), journal_path);
                    let (header, body) = retained.split_at(JOURNAL_HEADER_CORE_BYTES);
                    assert_eq!(header, &[0; JOURNAL_HEADER_CORE_BYTES]);
                    assert_eq!(body, &journal[JOURNAL_HEADER_CORE_BYTES..]);
                }
                JournalMode::Truncate => assert!(vfs_file_image(vfs.as_ref(), journal_path).is_empty()),
                _ => unreachable!(),
            }
        }
    }

    #[test]
    fn spill_errors_persist_until_the_last_reader_releases_the_snapshot() {
        for (journal_mode, kind, code) in [
            (JournalMode::Delete, "db", ErrorCode::Full as i32),
            (JournalMode::Wal, "wal", extended::SQLITE_IOERR_WRITE),
        ] {
            let ctl = Arc::new(FaultCtl::default());
            let vfs = Arc::new(FaultVfs { inner: Arc::new(MemoryVfs::new()), ctl: ctl.clone() });
            let flags = OpenFlags::READWRITE | OpenFlags::CREATE | OpenFlags::MAIN_DB;
            let path = Path::new("spill.db");
            let mut pager = Pager::open_with_vfs(vfs.clone(), Some(path), flags).unwrap();
            assert_eq!(pager.set_journal_mode(journal_mode).unwrap(), journal_mode);
            pager.begin_write().unwrap();
            let pgno = pager.allocate_raw_page().unwrap();
            pager.write_page(pgno).unwrap()[0] = 1;
            pager.commit().unwrap();

            pager.begin_write().unwrap();
            pager.write_page(pgno).unwrap()[0] = 2;
            *ctl.page_write_error.lock().unwrap() = Some((kind, code));
            let error = pager.flush_unreferenced_dirty().unwrap_err();
            assert_eq!(error.extended_code, code);
            assert_eq!(pager.rollback_retaining_read(true).unwrap_err(), error);
            assert_eq!(pager.read_page(pgno).unwrap_err(), error);
            assert_eq!(pager.begin_write().unwrap_err(), error);
            assert_eq!(pager.page_ref(pgno).unwrap_err(), error);

            pager.end_read_if_unused().unwrap();
            assert_eq!(pager.transaction_state(), TransactionState::Open);
            pager.begin_read().unwrap();
            assert_eq!(pager.read_page(pgno).unwrap()[0], 1);
            pager.end_read_if_unused().unwrap();
            // A new writer can obtain the WAL and database locks.
            let mut next = Pager::open_with_vfs(vfs, Some(path), flags).unwrap();
            next.begin_write().unwrap();
            next.write_page(pgno).unwrap()[0] = 3;
            next.commit().unwrap();
        }
    }

    #[test]
    fn warm_read_probes_only_file_version_and_retained_reader_skips_probe() {
        for (mode, prepared_mode) in [
            (LockingMode::Normal, LockingMode::Normal),
            (LockingMode::Exclusive, LockingMode::Exclusive),
            (LockingMode::Exclusive, LockingMode::Normal),
        ] {
            let ctl = Arc::new(FaultCtl::default());
            let vfs = Arc::new(FaultVfs { inner: Arc::new(MemoryVfs::new()), ctl: ctl.clone() });
            let mut pager = Pager::open_with_vfs(vfs, Some(Path::new("warm.db")),
                OpenFlags::READWRITE | OpenFlags::CREATE | OpenFlags::MAIN_DB).unwrap();
            pager.set_locking_mode(mode);
            pager.begin_write().unwrap();
            pager.commit().unwrap();
            pager.set_locking_mode(prepared_mode);
            ctl.db_reads.lock().unwrap().clear();
            ctl.fail_db_prefix_read.store(true, std::sync::atomic::Ordering::Relaxed);
            pager.begin_read().unwrap();
            pager.read_page(1).unwrap();
            let expected = if mode == LockingMode::Normal { vec![(24, 16)] } else { vec![] };
            assert_eq!(*ctl.db_reads.lock().unwrap(), expected, "{mode:?} -> {prepared_mode:?}");
            ctl.fail_db_prefix_read.store(false, std::sync::atomic::Ordering::Relaxed);
            pager.end_read_if_unused().unwrap();
            ctl.fail_db_file_size.store(true, std::sync::atomic::Ordering::Relaxed);
            let result = pager.begin_read();
            if prepared_mode == LockingMode::Normal {
                assert_eq!(result.unwrap_err().extended_code, extended::SQLITE_IOERR_FSTAT);
            } else {
                result.unwrap();
            }
            ctl.fail_db_file_size.store(false, std::sync::atomic::Ordering::Relaxed);
            pager.end_read_if_unused().unwrap();
            pager.close().unwrap();
        }
    }

    #[test]
    fn warm_cached_header_still_opens_pending_wal() {
        let inner = Arc::new(MemoryVfs::new());
        let mut pager = Pager::open_with_vfs(inner, Some(Path::new("pending_wal.db")),
            OpenFlags::READWRITE | OpenFlags::CREATE | OpenFlags::MAIN_DB).unwrap();
        pager.begin_write().unwrap();
        pager.commit().unwrap();
        assert_eq!(pager.set_journal_mode(JournalMode::Wal).unwrap(), JournalMode::Wal);
        pager.begin_read().unwrap();
        assert!(pager.use_wal());
        pager.end_read_if_unused().unwrap();
        pager.close().unwrap();
    }

    #[test]
    fn warm_read_compares_all_sixteen_raw_version_bytes() {
        let ctl = Arc::new(FaultCtl::default());
        let inner = Arc::new(MemoryVfs::new());
        let vfs = Arc::new(FaultVfs { inner: inner.clone(), ctl: ctl.clone() });
        let path = Path::new("version.db");
        let mut pager = Pager::open_with_vfs(vfs, Some(path),
            OpenFlags::READWRITE | OpenFlags::CREATE | OpenFlags::MAIN_DB).unwrap();
        pager.begin_write().unwrap();
        pager.commit().unwrap();
        let version = pager.data_version();
        let counter = pager.db_file_vers_cc;
        // A legacy zero page-count field is valid and normalizes back to the
        // physical size. It must still invalidate the cache without a changed
        // counter, and its raw zero bytes must remain the comparison image.
        let file = inner.open(Some(path), OpenFlags::READWRITE | OpenFlags::MAIN_DB).unwrap();
        file.write_at(&[0; 4], 28).unwrap();
        ctl.db_reads.lock().unwrap().clear();
        pager.begin_read().unwrap();
        assert_eq!(pager.db_file_vers_cc, counter);
        assert_eq!(pager.db_file_vers[4..8], [0; 4]);
        assert_eq!(pager.page_count(), 1);
        assert_eq!(pager.data_version(), version.wrapping_add(1));
        assert_eq!(ctl.db_reads.lock().unwrap()[0], (24, 16));
        pager.read_page(1).unwrap();
        pager.end_read_if_unused().unwrap();
        pager.begin_read().unwrap();
        assert_eq!(pager.data_version(), version.wrapping_add(1));
        pager.end_read_if_unused().unwrap();
        pager.close().unwrap();
    }

    #[test]
    fn invalid_page1_stays_cached_by_an_exclusive_reader_until_shrink() {
        for mode in [LockingMode::Normal, LockingMode::Exclusive] {
            for prefix in [0, 8, 16, 20] {
                let ctl = Arc::new(FaultCtl::default());
                let vfs = Arc::new(FaultVfs { inner: Arc::new(MemoryVfs::new()), ctl: ctl.clone() });
                let mut pager = Pager::open_with_vfs(vfs, Some(Path::new("invalid_header.db")),
                    OpenFlags::READWRITE | OpenFlags::CREATE | OpenFlags::MAIN_DB).unwrap();
                pager.begin_write().unwrap();
                pager.commit().unwrap();
                pager.set_locking_mode(mode);
                pager.shrink_memory();
                *ctl.short_page1.lock().unwrap() = Some((prefix, false));
                assert_eq!(pager.begin_read().unwrap_err().code, ErrorCode::NotADb);
                assert_eq!(pager.page_refcount(1), 0);
                assert!(!pager.page1_ref);
                *ctl.short_page1.lock().unwrap() = None;
                if mode == LockingMode::Exclusive {
                    // SharedLock is still held: no fresh xFileSize or disk
                    // page read may replace the cached invalid header.
                    ctl.fail_db_file_size.store(true, std::sync::atomic::Ordering::Relaxed);
                    assert_eq!(pager.begin_read().unwrap_err().code, ErrorCode::NotADb);
                    ctl.fail_db_file_size.store(false, std::sync::atomic::Ordering::Relaxed);
                } else {
                    pager.begin_read().unwrap();
                    pager.end_read_if_unused().unwrap();
                }
                pager.shrink_memory();
                pager.begin_read().unwrap();
                pager.end_read_if_unused().unwrap();
                pager.close().unwrap();
            }
        }
    }

    #[test]
    fn database_short_read_preserves_prefix_and_retries_after_invalid_header() {
        for as_count in [false, true] {
            for prefix in [0, 8, DB_HEADER_SIZE, 512] {
                let ctl = Arc::new(FaultCtl::default());
                let vfs = Arc::new(FaultVfs { inner: Arc::new(MemoryVfs::new()), ctl: ctl.clone() });
                let mut pager = Pager::open_with_vfs(vfs, Some(Path::new("short.db")),
                    OpenFlags::READWRITE | OpenFlags::CREATE | OpenFlags::MAIN_DB).unwrap();
                pager.begin_write().unwrap();
                pager.commit().unwrap();
                pager.shrink_memory();
                *ctl.short_page1.lock().unwrap() = Some((prefix, as_count));
                // The unlocked open-time header hint also accepts SHORT_READ.
                pager.read_btree_header_at_open().unwrap();
                if prefix < 16 {
                    assert_eq!(pager.begin_read().unwrap_err().code, ErrorCode::NotADb);
                    assert_eq!(pager.transaction_state(), TransactionState::Open);
                } else {
                    pager.begin_read().unwrap();
                    let p1 = pager.read_page(1).unwrap();
                    assert_eq!(&p1[..16], b"SQLite format 3\0");
                    assert!(p1[prefix..].iter().all(|b| *b == 0));
                    pager.end_read_if_unused().unwrap();
                }
                *ctl.short_page1.lock().unwrap() = None;
                pager.shrink_memory();
                pager.begin_read().unwrap();
                pager.end_read_if_unused().unwrap();
                pager.close().unwrap();
            }
        }
    }

    #[test]
    fn wal_short_read_remains_an_io_error() {
        let ctl = Arc::new(FaultCtl::default());
        let vfs = Arc::new(FaultVfs { inner: Arc::new(MemoryVfs::new()), ctl: ctl.clone() });
        let mut pager = Pager::open_with_vfs(vfs, Some(Path::new("short_wal.db")),
            OpenFlags::READWRITE | OpenFlags::CREATE | OpenFlags::MAIN_DB).unwrap();
        pager.begin_write().unwrap();
        pager.commit().unwrap();
        pager.set_journal_mode(JournalMode::Wal).unwrap();
        pager.begin_write().unwrap();
        pager.header_mut().unwrap().user_version = 1;
        pager.commit().unwrap();
        pager.shrink_memory();
        ctl.short_wal_only.store(true, std::sync::atomic::Ordering::Relaxed);
        *ctl.short_page1.lock().unwrap() = Some((0, false));
        assert_eq!(pager.begin_read().unwrap_err().extended_code, extended::SQLITE_IOERR_SHORT_READ);
        *ctl.short_page1.lock().unwrap() = None;
        pager.begin_read().unwrap();
        pager.end_read_if_unused().unwrap();
        pager.close().unwrap();
    }

    #[test]
    fn page1_read_error_aborts_snapshot_and_preserves_wal_mode() {
        for wal in [false, true] {
            for mode in [LockingMode::Normal, LockingMode::Exclusive] {
                let ctl = Arc::new(FaultCtl::default());
                let vfs = Arc::new(FaultVfs { inner: Arc::new(MemoryVfs::new()), ctl: ctl.clone() });
                let mut pager = Pager::open_with_vfs(vfs, Some(Path::new("page1_error.db")),
                    OpenFlags::READWRITE | OpenFlags::CREATE | OpenFlags::MAIN_DB).unwrap();
                pager.begin_write().unwrap();
                pager.commit().unwrap();
                if wal {
                    pager.set_journal_mode(JournalMode::Wal).unwrap();
                    // Test failure of an already-open WAL snapshot, not the
                    // earlier disk page read that discovers its WAL header.
                    pager.begin_read().unwrap();
                    pager.end_read_if_unused().unwrap();
                }
                pager.set_locking_mode(mode);
                pager.shrink_memory();
                ctl.fail_page1_payload_read.store(true, std::sync::atomic::Ordering::Relaxed);
                let err = pager.begin_read().unwrap_err();
                assert_eq!(err.extended_code, extended::SQLITE_IOERR_READ);
                assert_eq!(pager.transaction_state(), TransactionState::Open);
                assert_eq!(pager.page_refcount(1), 0);
                assert!(!pager.page1_ref);
                if wal {
                    assert_eq!(pager.journal_mode(), JournalMode::Wal);
                    assert!(pager.wal.is_some());
                }
                ctl.fail_page1_payload_read.store(false, std::sync::atomic::Ordering::Relaxed);
                pager.begin_read().unwrap();
                pager.read_page(1).unwrap();
                pager.end_read_if_unused().unwrap();
                pager.close().unwrap();
            }
        }
    }

    /// An 8-page database in WAL mode on a [`FaultVfs`], with `synchronous = FULL`.
    fn open_wal_db_on_fault_vfs(db_path: &Path) -> (Arc<MemoryVfs>, Arc<FaultCtl>, Pager) {
        let inner = Arc::new(MemoryVfs::new());
        let ctl = Arc::new(FaultCtl::default());
        let vfs = Arc::new(FaultVfs {
            inner: inner.clone(),
            ctl: ctl.clone(),
        });
        let mut pager = Pager::open_with_vfs(
            vfs,
            Some(db_path),
            OpenFlags::READWRITE | OpenFlags::CREATE | OpenFlags::MAIN_DB,
        )
        .unwrap();
        pager.set_synchronous(2);
        pager.begin_write().unwrap();
        while pager.page_count() < 8 {
            let pgno = pager.allocate_raw_page().unwrap();
            stamp_page(&mut pager, pgno, 0);
        }
        pager.commit().unwrap();
        assert_eq!(
            pager.set_journal_mode(JournalMode::Wal).unwrap(),
            JournalMode::Wal
        );
        (inner, ctl, pager)
    }

    struct WalCloseTestDirectory(PathBuf);

    impl WalCloseTestDirectory {
        fn new(name: &str) -> Self {
            let timestamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let directory = std::env::temp_dir().join(format!(
                "sqliters-wal-close-{name}-{}-{timestamp}", std::process::id()
            ));
            std::fs::create_dir(&directory).unwrap();
            Self(directory)
        }
    }

    impl Drop for WalCloseTestDirectory {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn os_wal_close_queries_persistence_before_releasing_the_database_lock() {
        use std::sync::atomic::Ordering::Relaxed;

        let directory = WalCloseTestDirectory::new("persist");
        for (name, persist, override_mode, expected_keep) in [
            ("default.db", false, None, false),
            ("persistent.db", true, None, true),
            ("override.db", false, Some(1), true),
        ] {
            let db_path = directory.0.join(name);
            let inner = Arc::new(sqliters_vfs::OsVfs::new());
            let ctl = Arc::new(FaultCtl::default());
            let vfs = Arc::new(FaultVfs { inner: inner.clone(), ctl: ctl.clone() });
            let flags = OpenFlags::READWRITE | OpenFlags::MAIN_DB;
            let mut pager = Pager::open_with_vfs(vfs, Some(&db_path), flags | OpenFlags::CREATE).unwrap();
            pager.set_synchronous(2);
            pager.begin_write().unwrap();
            let page = pager.allocate_raw_page().unwrap();
            stamp_page(&mut pager, page, 1);
            pager.commit().unwrap();
            assert_eq!(pager.set_journal_mode(JournalMode::Wal).unwrap(), JournalMode::Wal);
            let wal_path = pager.wal_path().unwrap().to_path_buf();
            let shm_path = pager.shm_path().unwrap().to_path_buf();
            let before = std::fs::read(&db_path).unwrap();
            let data_offset = (page as usize - 1) * pager.page_size() as usize + 4;
            assert_eq!(before[data_offset], 1);
            pager.set_persist_wal(persist);
            pager.begin_write().unwrap();
            stamp_page(&mut pager, page, 7);
            pager.commit().unwrap();
            assert_eq!(std::fs::read(&db_path).unwrap(), before);
            assert!(wal_path.exists() && shm_path.exists());

            *ctl.persist_wal_override.lock().unwrap() = override_mode;
            ctl.recovery_calls.lock().unwrap().clear();
            ctl.trace_close.store(true, Relaxed);
            pager.close().unwrap();
            let mut expected = vec![
                RecoveryCall::Lock(LockLevel::Exclusive),
                RecoveryCall::PersistWal { input: -1, output: i32::from(expected_keep) },
                RecoveryCall::WalClose,
            ];
            if !expected_keep {
                expected.push(RecoveryCall::WalDelete);
            }
            expected.extend([RecoveryCall::Unlock(LockLevel::NoLock), RecoveryCall::DatabaseClose]);
            assert_eq!(*ctl.recovery_calls.lock().unwrap(), expected, "{name}");
            assert_eq!(wal_path.exists(), expected_keep);
            assert_eq!(shm_path.exists(), expected_keep);
            assert_eq!(std::fs::read(&db_path).unwrap()[data_offset], 7);

            let mut reader = Pager::open_with_vfs(inner, Some(&db_path), flags).unwrap();
            reader.begin_read().unwrap();
            assert_eq!(reader.read_page_unchecked(page).unwrap()[4], 7);
            reader.end_read_if_unused().unwrap();
            reader.close().unwrap();
        }
    }

    #[test]
    fn wal_close_checks_has_moved_before_checkpoint_and_preserves_committed_data() {
        use std::sync::atomic::Ordering::Relaxed;

        let directory = WalCloseTestDirectory::new("has-moved");
        for (name, reply, checkpoint) in [
            ("unmoved.db", Ok(false), true),
            ("moved.db", Ok(true), false),
            ("notfound.db", Err(ErrorCode::NotFound as i32), true),
            ("ioerr.db", Err(extended::SQLITE_IOERR_ACCESS), false),
        ] {
            let path = directory.0.join(name);
            let inner = Arc::new(sqliters_vfs::OsVfs::new());
            let ctl = Arc::new(FaultCtl::default());
            let vfs = Arc::new(FaultVfs { inner: inner.clone(), ctl: ctl.clone() });
            let flags = OpenFlags::READWRITE | OpenFlags::MAIN_DB;
            let mut pager = Pager::open_with_vfs(vfs, Some(&path), flags | OpenFlags::CREATE).unwrap();
            pager.set_synchronous(2);
            pager.begin_write().unwrap();
            pager.header_mut().unwrap().user_version = 1;
            pager.commit().unwrap();
            assert_eq!(pager.set_journal_mode(JournalMode::Wal).unwrap(), JournalMode::Wal);
            let wal_path = pager.wal_path().unwrap().to_path_buf();
            let shm_path = pager.shm_path().unwrap().to_path_buf();
            let before = std::fs::read(&path).unwrap();
            assert_eq!(DatabaseHeader::parse(&before).unwrap().user_version, 1);
            pager.begin_write().unwrap();
            pager.header_mut().unwrap().user_version = 7;
            pager.commit().unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), before);
            let sidecars = [std::fs::read(&wal_path).unwrap(), std::fs::read(&shm_path).unwrap()];

            *ctl.has_moved_reply.lock().unwrap() = Some(reply);
            ctl.recovery_calls.lock().unwrap().clear();
            ctl.db_writes.lock().unwrap().clear();
            ctl.trace_close.store(true, Relaxed);
            pager.close().unwrap();
            let mut expected = vec![RecoveryCall::HasMoved];
            if checkpoint {
                expected.extend([
                    RecoveryCall::Lock(LockLevel::Exclusive),
                    RecoveryCall::PersistWal { input: -1, output: 0 },
                ]);
            }
            expected.push(RecoveryCall::WalClose);
            if checkpoint {
                expected.push(RecoveryCall::WalDelete);
            }
            expected.extend([RecoveryCall::Unlock(LockLevel::NoLock), RecoveryCall::DatabaseClose]);
            assert_eq!(*ctl.recovery_calls.lock().unwrap(), expected, "{name}");
            let after = std::fs::read(&path).unwrap();
            if checkpoint {
                assert_eq!(DatabaseHeader::parse(&after).unwrap().user_version, 7);
                assert!(!wal_path.exists() && !shm_path.exists());
            } else {
                assert!(ctl.db_writes.lock().unwrap().is_empty());
                assert_eq!(after, before);
                assert_eq!([std::fs::read(&wal_path).unwrap(), std::fs::read(&shm_path).unwrap()], sidecars);
            }

            let mut reader = Pager::open_with_vfs(inner, Some(&path), flags).unwrap();
            reader.begin_read().unwrap();
            assert_eq!(reader.header().user_version, 7, "{name}");
            reader.end_read_if_unused().unwrap();
            reader.close().unwrap();
        }
    }

    #[test]
    fn wal_commit_notification_preserves_published_frames_on_error() {
        for notification in [0, ErrorCode::NotFound as i32, extended::SQLITE_IOERR_WRITE] {
            let path = Path::new("wal-commit-notify.db");
            let (inner, ctl, mut pager) = open_wal_db_on_fault_vfs(path);
            assert_eq!(pager.db_kind(), DatabaseKind::NamedDisk);
            assert_eq!(pager.locking_mode(), LockingMode::Normal);
            let wal_path = pager.wal_path().unwrap().to_path_buf();
            let original = vfs_file_image(inner.as_ref(), path);
            pager.begin_write().unwrap();
            stamp_page(&mut pager, 3, 7);
            pager.commit_phase_one(None).unwrap();
            let committed_wal = vfs_file_image(inner.as_ref(), &wal_path);
            assert!(committed_wal.len() > WAL_HDRSIZE);
            assert!(pager.wal().unwrap().holds_write_lock());

            ctl.recovery_calls.lock().unwrap().clear();
            *ctl.db_commit_phase_two_result.lock().unwrap() = Some(notification);
            let result = pager.commit_phase_two(false, false);
            assert_eq!(*ctl.recovery_calls.lock().unwrap(), [RecoveryCall::CommitPhaseTwo]);
            assert!(!pager.wal().unwrap().holds_write_lock());
            if notification == extended::SQLITE_IOERR_WRITE {
                let error = result.unwrap_err();
                assert_eq!(error.extended_code, extended::SQLITE_IOERR_WRITE);
                assert_eq!(pager.transaction_state(), TransactionState::Read);
                assert!(pager.wal().unwrap().read_lock_slot().is_some());
                assert_eq!(pager.rollback().unwrap_err(), error);
            } else {
                result.unwrap();
            }
            assert_eq!(vfs_file_image(inner.as_ref(), path), original);
            assert_eq!(vfs_file_image(inner.as_ref(), &wal_path), committed_wal);

            let flags = OpenFlags::READWRITE | OpenFlags::MAIN_DB;
            let mut reader = Pager::open_with_vfs(inner, Some(path), flags).unwrap();
            reader.begin_read().unwrap();
            assert_eq!(reader.read_page(3).unwrap()[4], 7);
            reader.end_read_if_unused().unwrap();
            reader.close().unwrap();
            pager.close().unwrap();
        }
    }

    /// `journal_size_limit` is applied by the first commit after the log was reset
    /// (`sqlite3WalFrames`, `wal.c:4306-4313`) through `walLimitSize`, which IGNORES a failing
    /// `xFileSize` / `xTruncate` ("If an error occurs while doing so, ignore it"). At that point
    /// the commit frame is already written and synced: reporting the failure would make COMMIT
    /// fail and roll the connection back while the `-wal` holds a valid, durable commit that
    /// the next recovery brings back.
    #[test]
    fn test_wal_size_limit_failure_does_not_fail_a_durable_commit() {
        for fault in ["none", "file_size", "truncate"] {
            let db_path = Path::new("limit.db");
            let (inner, ctl, mut pager) = open_wal_db_on_fault_vfs(db_path);
            let page_size = pager.page_size() as u64;
            let wal_path = pager.wal_path().unwrap().to_path_buf();
            let frame = page_size + WAL_FRAME_HDRSIZE as u64;
            // Grow the log to at least seven frames, then checkpoint everything so that the
            // next writer restarts it from frame 1.
            pager.begin_write().unwrap();
            for pgno in 2..=8 {
                stamp_page(&mut pager, pgno, 1);
            }
            pager.commit().unwrap();
            let big_len = vfs_file_image(inner.as_ref(), &wal_path).len() as u64;
            let big_frames = (big_len - WAL_HDRSIZE as u64) / frame;
            assert!(big_frames >= 7 && big_len == WAL_HDRSIZE as u64 + big_frames * frame);
            let ckpt = pager
                .wal_checkpoint(WalCheckpointMode::Full, None, None)
                .unwrap();
            assert_eq!(
                (i64::from(ckpt.n_log), i64::from(ckpt.n_ckpt)),
                (big_frames as i64, big_frames as i64)
            );
            // A limit smaller than one frame: the commit below must cut the file down to the
            // two frames it writes.
            assert_eq!(pager.set_journal_size_limit(1000), 1000);

            match fault {
                // wal.c:4268 (trunk 3ecd3ab): walFrames() calls xFileSize once before writing
                // frames, then walLimitSize() calls xFileSize after sync; fault the 2nd call.
                "file_size" => ctl
                    .fail_wal_file_size_at
                    .store(2, std::sync::atomic::Ordering::Relaxed),
                "truncate" => ctl
                    .fail_wal_truncate
                    .store(true, std::sync::atomic::Ordering::Relaxed),
                _ => {}
            }
            pager.begin_write().unwrap();
            stamp_page(&mut pager, 3, 2);
            stamp_page(&mut pager, 6, 2);
            let commit = pager.commit();
            ctl.fail_wal_file_size_at
                .store(0, std::sync::atomic::Ordering::Relaxed);
            ctl.fail_wal_truncate
                .store(false, std::sync::atomic::Ordering::Relaxed);
            assert!(
                commit.is_ok(),
                "{fault}: COMMIT failed after its frames were made durable: {:?}",
                commit.err().map(|e| e.message)
            );

            // The connection and a recovery of what is on disk agree: the transaction is in.
            let mut expect3 = vec![0u8; page_size as usize];
            let mut expect6 = vec![0u8; page_size as usize];
            pager.begin_read().unwrap();
            expect3.copy_from_slice(pager.read_page(3).unwrap());
            expect6.copy_from_slice(pager.read_page(6).unwrap());
            pager.end_read_if_unused().unwrap();
            assert_eq!((expect3[4], expect6[4]), (2, 2), "{fault}");
            let wal_image = vfs_file_image(inner.as_ref(), &wal_path);
            let (n_pages, pages) =
                recovered_state(&vfs_file_image(inner.as_ref(), db_path), &wal_image);
            assert_eq!(n_pages, 8, "{fault}");
            assert_eq!(pages[2], expect3, "{fault}: page 3 after recovery");
            assert_eq!(pages[5], expect6, "{fault}: page 6 after recovery");

            // Only the size differs: with the fault the log keeps its old tail.
            let new_len = wal_image.len() as u64;
            if fault == "none" {
                let new_frames = (new_len - WAL_HDRSIZE as u64) / frame;
                assert!(
                    (2..=3).contains(&new_frames)
                        && new_len == WAL_HDRSIZE as u64 + new_frames * frame,
                    "the log is cut down to the frames of the commit, got {new_len} bytes"
                );
            } else {
                assert_eq!(new_len, big_len, "{fault}");
            }

            // Later transactions work, and the limit is honoured again once the fault is gone.
            pager.begin_write().unwrap();
            stamp_page(&mut pager, 4, 3);
            pager.commit().unwrap();
            pager.close().unwrap();
        }
    }

    /// `sqlite3_deserialize` replaces the database of a connection: C closes the old b-tree the
    /// normal way (`attach.c` `REOPEN_AS_MEMDB` → `sqlite3BtreeClose` → `sqlite3WalClose` with
    /// the pager's sync flags), so the close-time checkpoint syncs the log before it copies
    /// frames into the database file and syncs the database file before the `-wal` is removed.
    /// Without the syncs a power failure after the unlink can leave a database file that has
    /// neither the frames nor a log to recover them from.
    #[test]
    fn test_deserialize_closes_the_wal_with_a_synced_checkpoint() {
        let db_path = Path::new("deser.db");
        let (inner, ctl, mut pager) = open_wal_db_on_fault_vfs(db_path);
        let wal_path = pager.wal_path().unwrap().to_path_buf();
        pager.begin_write().unwrap();
        stamp_page(&mut pager, 2, 7);
        stamp_page(&mut pager, 5, 7);
        pager.commit().unwrap();
        assert!(inner.exists(&wal_path).unwrap());
        let db_before = vfs_file_image(inner.as_ref(), db_path);
        ctl.take_events();

        // Any image will do; an empty one makes the connection an empty in-memory database.
        pager.load_deserialized_image(&[], false).unwrap();

        let events = ctl.take_events();
        let db_after = vfs_file_image(inner.as_ref(), db_path);
        assert_ne!(
            db_before, db_after,
            "the checkpoint moved frames into the file"
        );
        assert_eq!(
            db_after[2 * 4096 - 4096 + 4],
            7,
            "page 2 is the version from the log"
        );
        assert!(!inner.exists(&wal_path).unwrap(), "the log is gone");
        let pos = |what: &str| events.iter().position(|e| *e == what);
        let last = |what: &str| events.iter().rposition(|e| *e == what);
        let (Some(first_write), Some(last_write), Some(delete)) =
            (pos("db-write"), last("db-write"), pos("wal-delete"))
        else {
            panic!("unexpected trace: {events:?}");
        };
        assert!(
            pos("wal-sync").is_some_and(|i| i < first_write),
            "the log must be synced before its frames are copied: {events:?}"
        );
        assert!(
            last("db-sync").is_some_and(|i| i > last_write && i < delete),
            "the database must be synced before the log is removed: {events:?}"
        );
    }

    #[cfg(feature = "atomic-write")]
    #[test]
    fn atomic_write_single_page_skips_disk_journal() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct AtomicVfs {
            inner: Arc<MemoryVfs>,
            journal_opens: Arc<AtomicUsize>,
        }
        struct AtomicFile {
            inner: Box<dyn VfsFile>,
        }
        impl VfsFile for AtomicFile {
            fn read_at(&self, buf: &mut [u8], offset: u64) -> Result<usize> {
                self.inner.read_at(buf, offset)
            }
            fn write_at(&self, buf: &[u8], offset: u64) -> Result<()> {
                self.inner.write_at(buf, offset)
            }
            fn truncate(&self, size: u64) -> Result<()> {
                self.inner.truncate(size)
            }
            fn sync(&self, flags: SyncFlags) -> Result<()> {
                self.inner.sync(flags)
            }
            fn file_size(&self) -> Result<u64> {
                self.inner.file_size()
            }
            fn lock(&self, level: LockLevel) -> Result<()> {
                self.inner.lock(level)
            }
            fn unlock(&self, level: LockLevel) -> Result<()> {
                self.inner.unlock(level)
            }
            fn lock_level(&self) -> LockLevel {
                self.inner.lock_level()
            }
            fn is_readonly(&self) -> bool {
                self.inner.is_readonly()
            }
            fn device_characteristics(&self) -> u32 {
                sqliters_vfs::IOCAP_ATOMIC
            }
            fn sector_size(&self) -> u32 {
                4096
            }
        }
        impl Vfs for AtomicVfs {
            fn name(&self) -> &str {
                "atomic-test"
            }
            fn open(&self, path: Option<&Path>, flags: OpenFlags) -> Result<Box<dyn VfsFile>> {
                if flags.contains(OpenFlags::MAIN_JOURNAL) {
                    self.journal_opens.fetch_add(1, Ordering::Relaxed);
                }
                Ok(Box::new(AtomicFile {
                    inner: self.inner.open(path, flags)?,
                }))
            }
            fn delete(&self, path: &Path, sync_dir: bool) -> Result<()> {
                self.inner.delete(path, sync_dir)
            }
            fn exists(&self, path: &Path) -> Result<bool> {
                self.inner.exists(path)
            }
            fn full_pathname(&self, path: &Path) -> Result<PathBuf> {
                self.inner.full_pathname(path)
            }
        }

        let journal_opens = Arc::new(AtomicUsize::new(0));
        let vfs: Arc<dyn Vfs> = Arc::new(AtomicVfs {
            inner: Arc::new(MemoryVfs::new()),
            journal_opens: Arc::clone(&journal_opens),
        });
        let db = Path::new("atomic.db");
        let mut pager = Pager::open_with_vfs(
            Arc::clone(&vfs),
            Some(db),
            OpenFlags::READWRITE | OpenFlags::CREATE | OpenFlags::MAIN_DB,
        )
        .unwrap();
        // Initial 2-page commit creates the database.
        pager.begin_write().unwrap();
        let p1 = pager.allocate_raw_page().unwrap();
        let p2 = pager.allocate_raw_page().unwrap();
        assert_eq!((p1, p2), (2, 3));
        pager.commit().unwrap();

        // Single-page update on IOCAP_ATOMIC device: direct change-counter write, 0 disk journal opens!
        let before = journal_opens.load(Ordering::Relaxed);
        pager.begin_write().unwrap();
        stamp_page(&mut pager, 2, 0x42);
        pager.commit().unwrap();
        assert_eq!(
            journal_opens.load(Ordering::Relaxed),
            before,
            "single-page atomic-write commit must not open on-disk journal"
        );

        // Multi-page update spills to disk journal as usual.
        pager.begin_write().unwrap();
        stamp_page(&mut pager, 1, 0x55);
        stamp_page(&mut pager, 2, 0x56);
        pager.commit().unwrap();
        assert!(
            journal_opens.load(Ordering::Relaxed) > before,
            "multi-page update must materialize disk journal"
        );
    }
}
