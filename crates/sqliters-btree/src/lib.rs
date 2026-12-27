//! `sqliters-btree`: SQLite Format 3 B-Tree & B+Tree storage engine,
//! overflow chains, freelist page management, and `PRAGMA integrity_check`.
#![forbid(unsafe_code)]

mod balance;
pub mod btcursor;
pub mod cursor;
mod insert;
mod integrity;
pub mod page;
mod pins;
pub mod ptrmap;

use std::cmp::Ordering;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};

/// `SQLITE_CORRUPT_BKPT`: the B-tree layer returns only the code, so the caller's message is
/// sqlite3ErrStr()'s "database disk image is malformed"; `_why` names the failed check for the
/// reader of the code.
#[cold]
#[inline(never)]
pub(crate) fn corrupt_bkpt(why: impl Into<String>) -> SqliteError {
    SqliteError::corrupt_bkpt(why)
}

/// `SQLITE_CORRUPT_PGNO(pgno)` (`main.c:4075`, `sqliteInt.h:4863`).
#[cold]
#[inline(never)]
pub(crate) fn corrupt_pgno(pgno: u32, why: impl Into<String>) -> SqliteError {
    SqliteError::corrupt_pgno(pgno, why)
}

pub use sqliters_pager::{AutoVacuumMode, BackupTracker};
#[cfg(feature = "snapshot-code")]
pub use sqliters_pager::WalSnapshot;
use sqliters_pager::{
    JournalMode, LockingMode, PageLoadCheck, Pager, PagerOpenOptions, TransactionState,
    WalCheckpointMode, WalCheckpointResult, create_super_journal_file,
};
use sqliters_types::{
    ErrorCode, KeySortOrder, Pgno, Result, SqliteError, TextEncoding, Value,
    compare_raw_records_with_encoding, extended, get_varint_i64, push_varint,
    put_varint, varint_len,
};
use sqliters_vfs::{OpenFlags, Vfs};

/// `backupOnePage()` (backup.c:237) for one page: `sqlite3PagerGet(PAGER_GET_READONLY)` of the
/// source page, the copy into the destination page `sqlite3PagerWrite()` journals, and
/// `sqlite3PagerUnref()`.
pub fn backup_one_page(
    src_pager: &mut Pager,
    dst_pager: &mut Pager,
    src_pgno: Pgno,
    src_ps: u32,
) -> Result<()> {
    if src_pager.db_kind() == sqliters_types::DatabaseKind::NamedDisk
        && !src_pager.is_wal_mode()
        && matches!(
            src_pager.journal_mode(),
            JournalMode::Delete | JournalMode::Persist | JournalMode::Truncate
        )
    {
        let pinned = src_pager.pin_readonly_page(src_pgno)?;
        let copied_page = src_pager.pinned_page(src_pgno, pinned).and_then(|bytes| {
            dst_pager.backup_write_sequential_page(src_pgno, src_ps, bytes)
        });
        src_pager.unpin_page(src_pgno, pinned);
        copied_page
    } else {
        let bytes = src_pager.read_page_unchecked(src_pgno)?;
        dst_pager.backup_write_sequential_page(src_pgno, src_ps, bytes)
    }
}

impl BtShared {
    /// `sqlite3BtreeCopyFile(pTo, pFrom)` (backup.c:790) up to the commit of the destination
    /// (`self` is `pTo`, in a write transaction): the local backup object `b` with `iNext = 1`,
    /// one `sqlite3_backup_step(&b, 0x7FFFFFFF)` copying every page of the source
    /// (`backupOnePage`) and then, at `SQLITE_DONE`, rewriting the destination's header and size
    /// (`sqlite3BtreeUpdateMeta`, `sqlite3PagerTruncateImage`). The caller commits the
    /// destination (`sqlite3BtreeCommitPhaseOne/Two`) and so keeps the failure kinds of the
    /// commit.
    pub fn copy_file(&mut self, from: &mut BtShared) -> Result<()> {
        // sqlite3BtreeBeginTrans(p->pSrc, 0, 0): "bCloseTrans"
        let b_close_trans = from.transaction_state() == TransactionState::Open;
        if b_close_trans {
            from.begin_read()?;
        }
        let r = (|| -> Result<()> {
            let src_ps = from.pager().page_size();
            // backup.c:401-410: "if( nSrcPgsz!=nDestPgsz && (isWal || memdb) ) rc = SQLITE_READONLY"
            let (dst_ps, dst_wal, dst_memdb) = {
                let p = self.pager();
                (p.tx_orig_page_size(), self.journal_mode() == JournalMode::Wal || p.is_wal_mode(), p.is_pager_memdb())
            };
            if src_ps != dst_ps && (dst_wal || dst_memdb) {
                return Err(SqliteError::new(
                    ErrorCode::ReadOnly,
                    if dst_wal {
                        "destination database is in WAL mode and page sizes differ"
                    } else {
                        "destination database is in-memory and page sizes differ"
                    },
                ));
            }
            let n_src_pages = from.pager().page_count();
            let (src_hdr, src_av) = (from.pager().header().clone(), from.pager().auto_vacuum_mode());
            let mut i_next: Pgno = 1;
            while i_next <= n_src_pages {
                if i_next != from.pager().lock_byte_page() {
                    backup_one_page(from.pager_mut(), self.pager_mut(), i_next, src_ps)?;
                }
                i_next += 1;
            }
            // (backup.c:524-541: the source pages the destination page of the pending byte takes
            // bytes from)
            let mut tail_pages = Vec::new();
            for pgno in self.pager().backup_tail_pages(src_ps, n_src_pages) {
                tail_pages.push((pgno, from.pager_mut().read_page_unchecked(pgno)?.to_vec()));
            }
            self.init_pages.clear();
            self.pager_mut().backup_finalize(n_src_pages, &src_hdr, src_av, &tail_pages)
        })();
        if b_close_trans {
            let _ = from.end_read_if_unused();
        }
        r
    }
}

pub use btcursor::{
    CURSOR_FAULT, CURSOR_INVALID, CURSOR_REQUIRESEEK, CURSOR_SKIPNEXT, CURSOR_VALID, TransferSrc,
};
pub use cursor::{BTCURSOR_MAX_DEPTH, CursorId, CursorKind};
pub use insert::TransferDest;
pub use integrity::IntegrityReport;
pub use page::{
    BtreePageType, IndexInteriorCell, IndexLeafCell, ParsedPage, PayloadBounds, RawIndexCell,
    RawIndexInteriorStep, RawIndexLeafView, RawLeafDeleteOutcome, RawTableLeafCell,
    TableInteriorCell, TableLeafCell, apply_delete_index_leaf_in_place, binary_search_table_leaf,
    binary_search_table_leaf_with_span, defragment_raw_leaf_in_place, find_table_interior_child,
    find_table_interior_child_append_hint, last_table_leaf_rowid, peek_page_type,
    probe_delete_index_leaf_in_place, probe_delete_index_leaf_raw, probe_index_interior_slot_raw,
    raw_cell_offset, raw_page_free_space, raw_page_header, read_index_interior_cell,
    read_index_leaf_cell, read_table_interior_cell, read_table_leaf_cell, read_table_leaf_rowid,
    seek_table_leaf_cell, table_interior_right_child, table_leaf_cell_has_rowid,
    try_delete_table_leaf_in_place,
};
pub use ptrmap::{PtrmapType, RootPageMove, is_ptrmap_page, ptrmap_offset, ptrmap_pageno};

/// Page allocation search policy (`BTALLOC_ANY`, `BTALLOC_EXACT`, `BTALLOC_LE` in `btree.c`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AllocMode {
    /// `allocateBtreePage(.., nearby = 0, BTALLOC_ANY)`: the first leaf of the first trunk.
    Any,
    /// `allocateBtreePage(.., nearby, BTALLOC_ANY)`: the leaf of the first trunk whose page
    /// number is closest to `nearby` (`Near(0)` is `Any`).
    Near(Pgno),
    Exact(Pgno),
    Le(Pgno),
}

/// Chooses how many free pages to reclaim, given schema name, page count,
/// freelist count and page size.
pub type AutoVacuumPagesCallback = Arc<dyn Fn(&str, u32, u32, u32) -> u32 + Send + Sync>;

/// `BtShared` (btreeInt.h:452): the pager, the page cache and everything that belongs to the
/// database file rather than to one connection. Every [`Btree`] handle reaches it; a private
/// (not sharable) handle owns it. SQLite B-Tree storage manager over a [`Pager`].
/// Dense O(1) bitset for initialized b-tree page numbers (`MemPage.isInit`), with a sparse
/// `HashSet` fallback for page numbers >= 1,048,576 so hot page lookups never hash.
#[derive(Debug, Default)]
pub(crate) struct InitPageSet {
    bits: Vec<u64>,
    sparse: std::collections::HashSet<Pgno>,
}

impl InitPageSet {
    const MAX_DENSE: Pgno = 1_048_576;

    #[inline(always)]
    pub(crate) fn contains(&self, pgno: Pgno) -> bool {
        if pgno < Self::MAX_DENSE {
            let word = (pgno >> 6) as usize;
            self.bits
                .get(word)
                .is_some_and(|&w| (w & (1u64 << (pgno & 63))) != 0)
        } else {
            self.sparse.contains(&pgno)
        }
    }

    #[inline(always)]
    pub(crate) fn insert(&mut self, pgno: Pgno) {
        if pgno < Self::MAX_DENSE {
            let word = (pgno >> 6) as usize;
            if word >= self.bits.len() {
                self.bits.resize(word + 1, 0);
            }
            self.bits[word] |= 1u64 << (pgno & 63);
        } else {
            self.sparse.insert(pgno);
        }
    }

    #[inline(always)]
    pub(crate) fn remove(&mut self, pgno: Pgno) {
        if pgno < Self::MAX_DENSE {
            let word = (pgno >> 6) as usize;
            if let Some(w) = self.bits.get_mut(word) {
                *w &= !(1u64 << (pgno & 63));
            }
        } else {
            self.sparse.remove(&pgno);
        }
    }

    #[inline]
    pub(crate) fn clear(&mut self) {
        self.bits.clear();
        if !self.sparse.is_empty() {
            self.sparse.clear();
        }
    }
}

pub struct BtShared {
    pager: Pager,
    auto_vacuum_pages: Option<(String, AutoVacuumPagesCallback)>,
    pub(crate) cursor_slots: Vec<cursor::CursorSlot>,
    pub(crate) free_cursor_slots: Vec<u32>,
    pub(crate) open_cursor_count: usize,
    /// How many times every cursor of the Btree, readers included, has been tripped
    /// (`sqlite3BtreeTripAllCursors` with writeOnly==0: a rollback that changed the schema).
    read_trip_seq: u64,
    pub(crate) next_cursor_gen: u32,
    interrupt_flag: Option<Arc<AtomicBool>>,
    /// `PRAGMA secure_delete` state of this database (`BtShared.btsFlags & BTS_FAST_SECURE`):
    /// `0` = off, `1` = `BTS_SECURE_DELETE` (ON), `2` = `BTS_OVERWRITE` (FAST).
    secure_delete: u8,
    /// `PRAGMA cell_size_check` state (mirrors the hook installed in the pager).
    cell_size_check: bool,
    /// `BtShared.nReserveWanted`: the reserve last asked for (sqlite3BtreeSetPageSize), which
    /// VACUUM gives its new image (sqlite3BtreeGetRequestedReserve).
    reserve_wanted: u8,
    /// Schema-cookie base of the DDL statement being executed (see [`CookieStmt`]).
    cookie_stmt: CookieStmt,
    /// Scratch memory of the balancer (`balance.rs`), kept between calls: page images,
    /// `sqlite3PagerTempSpace`, `aSpace1`, `CellArray.apCell[]` / `szCell[]`.
    bal_pool: Vec<Vec<u8>>,
    /// Real page-sized scratch buffer (`BtShared.pTmpSpace`, `btree.c:2913-2956`), used by
    /// `defragment_page`, `rebuild_page`, and `allocate_space`, allocated on the first write
    /// cursor from the `Kind::Page` budget (`sqlite3PageMalloc(pBt->pageSize)`).
    bal_tmp: Vec<u8>,
    bal_tmp_guard: sqliters_types::membudget::MemGuard,
    /// Pages whose `MemPage.isInit` is 1 (btreeInitPage succeeded while the page stayed in the
    /// cache): an insert may take `nCell` past `MX_CELL` and C does not look again until the
    /// page is initialised afresh. Valid for the pager cache epoch `init_epoch`; emptied by a
    /// rollback (`pageReinit`).
    init_pages: InitPageSet,
    init_epoch: u32,
    bal_space1: Vec<u8>,
    bal_ap: Vec<u32>,
    bal_sz: Vec<u16>,
    /// Decision trace only: an insert (not a delete) is running.
    tr_ins: bool,
    /// The insert being run stores a cell prepared by `sqlite3BtreeTransferRow`
    /// (`BTREE_PREFORMAT`): its overflow pages are allocated with `nearby = 0`.
    preformat: bool,
    /// The cell `sqlite3BtreeTransferRow` left in `pBt->pTmpSpace` for the insert that follows.
    transfer_cell: Option<insert::TransferCell>,
    /// `BtreePayload.nZero` of the insert being run (`sqlite3BtreeInsert`): the payload is
    /// the data followed by this many zero bytes, which no caller buffer holds.
    pay_zero: usize,
    /// `BtShared.pHasContent`: the pages moved to the free list as leaves by the current
    /// transaction (bit set, sized to the page count when the first one was freed). Such a
    /// page keeps its content when it is allocated again before the transaction ends.
    has_content: Option<(Pgno, Vec<u64>)>,
    /// The cursors of suspended statements of the machine (`BtShared.pCursor`, see
    /// `btcursor.rs`).
    pub(crate) bcs: Vec<btcursor::BcSlot>,
    /// Temporary cursor page-pin stacks borrowed by the balancer (see `pins.rs`).
    pub(crate) vcursors: Vec<pins::VCursor>,
    /// `Schema.cache_size != 0`: the cache size of this database was set — by the first
    /// schema load (`sqlite3InitOne`) or by `PRAGMA cache_size`.
    schema_cache_size_set: bool,
    /// `BtShared.openFlags & BTREE_SINGLE`: an ephemeral table (`OP_OpenEphemeral`).
    pub(crate) single: bool,
    /// `BtShared.pLock` (btreeInt.h:452): the table locks of the sharable handles.
    pub(crate) sc_locks: Vec<BtLock>,
    /// `BtShared.pWriter`: the handle (by id) with the write transaction.
    pub(crate) sc_writer: Option<u64>,
    /// Connection ID owning `sc_writer` (`pBt->pWriter->db`, `btree.c:364, 3684`).
    #[cfg(feature = "unlock-notify")]
    pub(crate) sc_writer_conn_id: Option<u64>,
    /// `BTS_EXCLUSIVE` / `BTS_PENDING` of `BtShared.btsFlags`.
    pub(crate) sc_exclusive: bool,
    pub(crate) sc_pending: bool,
    /// `BtShared.nTransaction`: handles that have a transaction.
    pub(crate) sc_n_transaction: u32,
    /// `BtShared.inTransaction` (0 none, 1 read, 2 write) as of the sharable handles.
    pub(crate) sc_in_transaction: u8,
}

/// `BtLock` (btreeInt.h:360): one handle's lock on one table.
#[derive(Clone, Copy, Debug)]
pub(crate) struct BtLock {
    pub(crate) owner: u64,
    #[cfg(feature = "unlock-notify")]
    pub(crate) owner_conn_id: u64,
    pub(crate) table: Pgno,
    pub(crate) write: bool,
}

/// `SQLITE_LOCKED_SHAREDCACHE` (sqliteInt.h: `SQLITE_LOCKED | (1<<8)`).
pub const SQLITE_LOCKED_SHAREDCACHE: i32 = 262;

fn locked_sharedcache() -> SqliteError {
    SqliteError::with_extended(SQLITE_LOCKED_SHAREDCACHE, "database table is locked")
}

/// What the registry of shared caches keeps per `BtShared` (`sqlite3SharedCacheList`,
/// btree.c:85): the reference count `BtShared.nRef` and the `BtShared` itself. C guards the
/// object with `BtShared.mutex` (`sqlite3BtreeEnter`/`Leave`, btmutex.c). Safe Rust cannot hand
/// out a `MutexGuard` that outlives a call, so the holder of the mutex *checks the object out*:
/// `enter` takes it from `state`, `leave` puts it back. While it is out, the mutex is held in
/// C's sense and other handles wait on `cv`.
pub struct SharedSlot {
    state: std::sync::Mutex<Option<BtShared>>,
    cv: std::sync::Condvar,
    /// `BtShared.nRef` (btree.c:2776-2790 sets 1, 2672-2700 increments, 2866-2900 decrements).
    n_ref: std::sync::atomic::AtomicUsize,
    /// What `sqlite3BtreeOpen` compares with `sqlite3PagerFilename(pBt->pPager, 0)`
    /// (btree.c:2658): the full path name, or the name of an in-memory database.
    key: String,
    /// `sqlite3PagerVfs(pBt->pPager)` (btree.c:2659), by the unique registered name.
    vfs_name: String,
    /// Orders the slots a connection locks together (replaces the `BtShared` address order of
    /// btmutex.c:131-139: every handle locks in ascending `id`, so no wait cycle can form).
    id: u64,
    /// `BtShared.pSchema` (btreeInt.h:448, btree.c:11586 `sqlite3BtreeSchema`): opaque in-memory
    /// schema owned by the shared cache while `nRef > 0` and dropped automatically when the last
    /// connection leaves the sharing list (`removeFromSharingList`, btree.c:3001-3004).
    shared_schema: std::sync::Mutex<Option<Box<dyn std::any::Any + Send + Sync>>>,
}

/// `sqlite3SharedCacheList` (btree.c:85): the process-wide list of `BtShared` objects that
/// can be shared.
static SHARED_CACHE_LIST: std::sync::Mutex<Vec<Arc<SharedSlot>>> = std::sync::Mutex::new(Vec::new());
/// `SQLITE_MUTEX_STATIC_OPEN` of `sqlite3BtreeOpen` (btree.c:2653): serialises lookup and add.
static SHARED_CACHE_OPEN: std::sync::Mutex<()> = std::sync::Mutex::new(());
/// `sqlite3GlobalConfig.sharedCacheEnabled` (sqliteInt.h:4401).
static SHARED_CACHE_ENABLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static NEXT_SLOT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// `sqlite3_enable_shared_cache(enable)` (btree.c:91-104).
pub fn enable_shared_cache(enable: bool) {
    SHARED_CACHE_ENABLED.store(enable, std::sync::atomic::Ordering::SeqCst);
}

/// `sqlite3GlobalConfig.sharedCacheEnabled`, read by `sqlite3_open_v2` (main.c:3427).
pub fn shared_cache_enabled() -> bool {
    SHARED_CACHE_ENABLED.load(std::sync::atomic::Ordering::SeqCst)
}

/// `sqlite3_shared_cache_report` (test_btree.c:20-45): (file name, `nRef`) of every shared
/// `BtShared` that has a file name.
pub fn shared_cache_report() -> Vec<(String, usize)> {
    let list = SHARED_CACHE_LIST.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    list.iter().map(|slot| (slot.key.clone(), slot.connection_count())).collect()
}

/// `removeFromSharingList` (btree.c:2866-2900): `pBt->nRef--`; true when it was the last
/// reference (the object leaves the list and is freed by the caller).
fn remove_from_sharing_list(slot: &Arc<SharedSlot>) -> bool {
    let mut list = SHARED_CACHE_LIST.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let prev = slot
        .n_ref
        .try_update(std::sync::atomic::Ordering::SeqCst, std::sync::atomic::Ordering::SeqCst, |n| {
            Some(n.saturating_sub(1))
        })
        .unwrap_or(0);
    if prev <= 1 {
        list.retain(|other| !Arc::ptr_eq(other, slot));
        true
    } else {
        false
    }
}

impl SharedSlot {
    /// A new registry entry for a freshly opened `BtShared` (`pBt->nRef = 1`, btree.c:2776).
    pub fn new(shared: BtShared) -> Arc<Self> {
        let key = shared.pager().db_path().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
        Self::with_key(shared, key)
    }

    fn with_key(shared: BtShared, key: String) -> Arc<Self> {
        let vfs_name = shared.pager().vfs().name().to_owned();
        Arc::new(Self {
            state: std::sync::Mutex::new(Some(shared)),
            cv: std::sync::Condvar::new(),
            n_ref: std::sync::atomic::AtomicUsize::new(1),
            key,
            vfs_name,
            id: NEXT_SLOT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            shared_schema: std::sync::Mutex::new(None),
        })
    }

    /// Accesses or lazily initializes the opaque `BtShared.pSchema` slot (`sqlite3BtreeSchema`,
    /// btree.c:11586-11596).
    pub fn with_shared_schema<T, R>(&self, init: impl FnOnce() -> T, f: impl FnOnce(&mut T) -> R) -> R
    where
        T: std::any::Any + Send + Sync + 'static,
    {
        let mut guard = self
            .shared_schema
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = guard.get_or_insert_with(|| Box::new(init()));
        let typed = entry
            .downcast_mut::<T>()
            .expect("SharedSlot::shared_schema type mismatch");
        f(typed)
    }

    /// Drops the opaque `BtShared.pSchema` slot if present.
    pub fn clear_shared_schema(&self) {
        *self
            .shared_schema
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    /// Monotonic ordering identifier for `btreeLockCarefully` (btmutex.c:105-136).
    #[inline]
    pub fn id(&self) -> u64 {
        self.id
    }

    /// `sqlite3BtreeConnectionCount` (btree.c:11690): `pBt->nRef`.
    pub fn connection_count(&self) -> usize {
        self.n_ref.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// `sqlite3_mutex_enter(pBt->mutex)` (`lockBtreeMutex`, btmutex.c:27): waits until no other
    /// handle holds the `BtShared`.
    fn lock(&self) -> BtShared {
        let mut guard = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            if let Some(shared) = guard.take() {
                return shared;
            }
            guard = self.cv.wait(guard).unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }

    /// `sqlite3_mutex_try(pBt->mutex)` (`btreeLockCarefully`, btmutex.c:97).
    fn try_lock(&self) -> Option<BtShared> {
        self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take()
    }

    /// `sqlite3_mutex_leave(pBt->mutex)` (`unlockBtreeMutex`, btmutex.c:41).
    fn unlock(&self, shared: BtShared) {
        *self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(shared);
        self.cv.notify_one();
    }
}

/// One connection's handle on a b-tree database (`Btree`, btreeInt.h:360 region): the
/// per-connection part of what used to be one object. All of the database's b-tree operations
/// are those of [`BtShared`], reached through `Deref`.
///
/// A handle that is not sharable (`p->sharable==0`) owns its `BtShared` for good, and
/// [`Self::enter`]/[`Self::leave`] are no-ops, as in btmutex.c:118 (`if( !p->sharable ) return`).
/// A sharable handle holds the `BtShared` only between `enter` and the matching `leave`.
pub struct Btree {
    shared: Option<BtShared>,
    /// The registry entry of a sharable handle (`p->pBt` for a `sharable` handle).
    slot: Option<Arc<SharedSlot>>,
    /// `Btree.sharable`.
    sharable: bool,
    /// `Btree.locked`: this handle holds the `BtShared` mutex.
    locked: bool,
    /// `Btree.wantToLock`: the recursion count of `enter`.
    want_to_lock: u32,
    /// `sqlite3BtreeClose` gave the reference on the `BtShared` back (`removeFromSharingList`).
    closed: bool,
    /// Identity of the handle in the lock list (`BtLock.pBtree`).
    id: u64,
    /// Owning connection ID (`p->db` in `btree.c:364, 381, 3696`) for `SQLITE_ENABLE_UNLOCK_NOTIFY`.
    #[cfg(feature = "unlock-notify")]
    owner_conn_id: u64,
    /// `Btree.inTrans` (0 none, 1 read, 2 write), kept for sharable handles.
    in_trans: u8,
    /// `-Btree.iBDataVersion` (btree.c:4454): the commits of this handle, which
    /// `sqlite3BtreeGetMeta(BTREE_DATA_VERSION)` leaves out of `pPager->iDataVersion`.
    b_commits: u32,
}

static NEXT_HANDLE_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

impl Btree {
    /// A handle that owns its `BtShared` (`sqlite3BtreeOpen` without `p->sharable`).
    pub fn from_shared(shared: BtShared) -> Self {
        Self {
            shared: Some(shared),
            slot: None,
            sharable: false,
            locked: false,
            want_to_lock: 0,
            closed: false,
            id: NEXT_HANDLE_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            #[cfg(feature = "unlock-notify")]
            owner_conn_id: 0,
            in_trans: 0,
            b_commits: 0,
        }
    }

    /// A sharable handle on a registry entry (`p->sharable=1`, `p->pBt=pBt`, btree.c:2685-2824);
    /// it holds nothing until [`Self::enter`].
    pub fn attach(slot: Arc<SharedSlot>) -> Self {
        Self {
            shared: None,
            slot: Some(slot),
            sharable: true,
            locked: false,
            want_to_lock: 0,
            closed: false,
            id: NEXT_HANDLE_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            #[cfg(feature = "unlock-notify")]
            owner_conn_id: 0,
            in_trans: 0,
            b_commits: 0,
        }
    }

    /// Records the owning connection ID (`p->db`) for `SQLITE_ENABLE_UNLOCK_NOTIFY`.
    #[cfg(feature = "unlock-notify")]
    pub fn set_owner_conn_id(&mut self, conn_id: u64) {
        self.owner_conn_id = conn_id;
    }

    /// Non-blocking `enter()` for `sqlite3_release_memory` so it never deadlocks on a `BtShared`
    /// already locked by the caller. Returns `Some(needs_leave)` on success, `None` if busy.
    #[cfg(feature = "memory-management")]
    pub fn try_enter_for_release(&mut self) -> Option<bool> {
        if !self.sharable || self.locked {
            return Some(false);
        }
        let slot = self.slot.as_ref()?;
        let sh = slot.try_lock()?;
        self.shared = Some(sh);
        self.locked = true;
        self.want_to_lock = self.want_to_lock.saturating_add(1);
        Some(true)
    }

    /// The sharing part of `sqlite3BtreeOpen` (btree.c:2622-2824): looks for a `BtShared` on
    /// `key` (the full path name, or the name of an in-memory database) and the VFS `vfs_name`
    /// in the process-wide list. `already_connected` says whether the connection already has a
    /// handle on that `BtShared` (btree.c:2668-2678: `SQLITE_CONSTRAINT`). When none exists,
    /// `open` creates it and it is added to the list with `nRef=1` (btree.c:2776-2790).
    pub fn open_sharable(
        key: String,
        vfs_name: &str,
        already_connected: impl Fn(&Arc<SharedSlot>) -> bool,
        open: impl FnOnce() -> Result<BtShared>,
    ) -> Result<Self> {
        let _open = SHARED_CACHE_OPEN.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        {
            let list = SHARED_CACHE_LIST.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            for slot in list.iter() {
                if slot.key == key && slot.vfs_name == vfs_name {
                    if already_connected(slot) {
                        return Err(SqliteError::new(ErrorCode::Constraint, "constraint failed"));
                    }
                    slot.n_ref.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    return Ok(Self::attach(Arc::clone(slot)));
                }
            }
        }
        let slot = SharedSlot::with_key(open()?, key);
        // btree.c:2776-2790: a new BtShared goes to the head of the list
        SHARED_CACHE_LIST.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(0, Arc::clone(&slot));
        Ok(Self::attach(slot))
    }

    /// `sqlite3BtreeOpen` of a named file with `SQLITE_OPEN_SHAREDCACHE` (btree.c:2622-2790).
    pub fn open_with_options_sharing(
        vfs: Arc<dyn Vfs>,
        path: &Path,
        flags: OpenFlags,
        options: PagerOpenOptions,
        already_connected: impl Fn(&Arc<SharedSlot>) -> bool,
    ) -> Result<Self> {
        let key = vfs.full_pathname(path)?.to_string_lossy().into_owned();
        let vfs_name = vfs.name().to_owned();
        Self::open_sharable(key, &vfs_name, already_connected, move || {
            BtShared::open_with_options(vfs, Some(path), flags, options)
        })
    }

    /// `sqlite3BtreeOpen` of an in-memory database that is shared by name: a `file::memory:` or
    /// `file:NAME?mode=memory` URI under `SQLITE_OPEN_SHAREDCACHE` (btree.c:2640-2650:
    /// `isMemdb` with `SQLITE_OPEN_URI` keeps `sharable`, and `zFullPathname` is the file name
    /// as given, not a full path name).
    pub fn open_memory_sharing(
        vfs: Arc<dyn Vfs>,
        key: &str,
        pager_path: &Path,
        flags: OpenFlags,
        options: PagerOpenOptions,
        already_connected: impl Fn(&Arc<SharedSlot>) -> bool,
    ) -> Result<Self> {
        let vfs_name = vfs.name().to_owned();
        Self::open_sharable(key.to_owned(), &vfs_name, already_connected, move || {
            BtShared::open_with_options(vfs, Some(pager_path), flags, options)
        })
    }

    /// The registry entry of a sharable handle.
    pub fn shared_slot(&self) -> Option<&Arc<SharedSlot>> {
        self.slot.as_ref()
    }

    /// `sqlite3BtreeEnterAll` over the sharable handles of one connection (btmutex.c:200-222):
    /// locks in ascending slot order using `btreeLockCarefully` (btmutex.c:90-136), so even
    /// nested/escalating calls when some higher-`id` handles are already locked cannot deadlock.
    pub fn enter_all(handles: &mut [&mut Btree]) {
        handles.sort_by_key(|h| h.slot_id());
        for i in 0..handles.len() {
            let (_, rest) = handles.split_at_mut(i);
            let (cur, later) = rest.split_first_mut().expect("non-empty tail");
            cur.enter_carefully_sorted(later);
        }
    }

    /// `sqlite3VdbeEnter` (vdbeaux.c:2125-2142): enters only the sharable handles marked `true`,
    /// while remaining deadlock-safe against any higher-`id` handles in `handles` that are
    /// already locked on the same connection (`btreeLockCarefully`, btmutex.c:90-136).
    pub fn enter_selected(handles: &mut [(&mut Btree, bool)]) {
        handles.sort_by_key(|(h, _)| h.slot_id());
        for i in 0..handles.len() {
            if !handles[i].1 {
                continue;
            }
            let (_, rest) = handles.split_at_mut(i);
            let ((cur, _), later) = rest.split_first_mut().expect("non-empty tail");
            cur.enter_carefully_selected_sorted(later);
        }
    }

    /// `sqlite3BtreeLeaveAll` (btmutex.c:209-222).
    pub fn leave_all(handles: &mut [&mut Btree]) {
        for handle in handles.iter_mut() {
            handle.leave();
        }
    }

    /// `sqlite3BtreeClose` (btree.c:2984-3010): a private handle closes its `BtShared`; a
    /// sharable one closes it only when it was the last reference (`removeFromSharingList`).
    #[doc(hidden)]
    pub fn close_with_wal_checkpoint(&mut self, checkpoint: bool) -> Result<()> {
        if !self.sharable {
            return self.shared_mut().close_with_wal_checkpoint(checkpoint);
        }
        let Some(slot) = self.slot.clone() else { return Ok(()) };
        if self.closed {
            return Ok(());
        }
        self.enter();
        // btree.c:2994: the handle's own transaction ends first
        let _ = self.rollback_with_trip(extended::SQLITE_ABORT_ROLLBACK, false, false);
        let result = if remove_from_sharing_list(&slot) {
            self.shared_mut().close_with_wal_checkpoint(checkpoint)
        } else {
            Ok(())
        };
        self.closed = true;
        self.leave();
        result
    }

    pub fn close(&mut self) -> Result<()> {
        self.close_with_wal_checkpoint(true)
    }

    /// `querySharedCacheTableLock` (btree.c:339-389).
    fn query_table_lock(&mut self, i_tab: Pgno, write: bool) -> Result<()> {
        if !self.sharable {
            return Ok(());
        }
        let me = self.id;
        #[cfg(feature = "unlock-notify")]
        let my_conn = self.owner_conn_id;
        let sh = self.shared_mut();
        if sh.sc_writer != Some(me) && sh.sc_exclusive {
            #[cfg(feature = "unlock-notify")]
            if let Some(blocker) = sh.sc_writer_conn_id {
                sqliters_types::unlock_notify::connection_blocked(my_conn, blocker);
            }
            return Err(locked_sharedcache());
        }
        for lock in &sh.sc_locks {
            if lock.owner != me && lock.table == i_tab && lock.write != write {
                #[cfg(feature = "unlock-notify")]
                sqliters_types::unlock_notify::connection_blocked(my_conn, lock.owner_conn_id);
                if write {
                    sh.sc_pending = true;
                }
                return Err(locked_sharedcache());
            }
        }
        Ok(())
    }

    /// `setSharedCacheTableLock` (btree.c:411-466).
    fn set_table_lock(&mut self, i_tab: Pgno, write: bool) {
        let me = self.id;
        #[cfg(feature = "unlock-notify")]
        let my_conn = self.owner_conn_id;
        let sh = self.shared_mut();
        if let Some(lock) = sh.sc_locks.iter_mut().find(|l| l.owner == me && l.table == i_tab) {
            lock.write |= write;
        } else {
            sh.sc_locks.insert(
                0,
                BtLock {
                    owner: me,
                    #[cfg(feature = "unlock-notify")]
                    owner_conn_id: my_conn,
                    table: i_tab,
                    write,
                },
            );
        }
    }

    /// `sqlite3BtreeLockTable` (btree.c:11526-11560).
    pub fn lock_table(&mut self, i_tab: Pgno, write: bool) -> Result<()> {
        if !self.sharable {
            return Ok(());
        }
        self.enter();
        let rc = self.query_table_lock(i_tab, write).map(|()| self.set_table_lock(i_tab, write));
        self.leave();
        rc
    }

    /// `sqlite3BtreeSchemaLocked` (btree.c:11510-11520): `querySharedCacheTableLock(p, SCHEMA_ROOT,
    /// READ_LOCK)` (a read lock query changes nothing); the caller holds the `BtShared`.
    pub fn schema_locked(&self) -> Result<()> {
        if !self.sharable {
            return Ok(());
        }
        let Some(sh) = self.shared.as_ref() else { return Ok(()) };
        if sh.sc_writer != Some(self.id) && sh.sc_exclusive {
            #[cfg(feature = "unlock-notify")]
            if let Some(blocker) = sh.sc_writer_conn_id {
                sqliters_types::unlock_notify::connection_blocked(self.owner_conn_id, blocker);
            }
            return Err(locked_sharedcache());
        }
        for lock in &sh.sc_locks {
            if lock.owner != self.id && lock.table == 1 && lock.write {
                #[cfg(feature = "unlock-notify")]
                sqliters_types::unlock_notify::connection_blocked(
                    self.owner_conn_id,
                    lock.owner_conn_id,
                );
                return Err(locked_sharedcache());
            }
        }
        Ok(())
    }

    /// The handle-level part of `sqlite3BtreeBeginTrans` (btree.c:3647-3802) for a sharable
    /// handle: the pager work is the existing begin of the shared pager.
    fn sc_begin_trans(&mut self, wrflag: u8) -> Result<()> {
        self.sc_begin_trans_with(wrflag, |sh| match wrflag {
            0 => sh.begin_read(),
            1 => sh.begin_write(),
            _ => sh.begin_exclusive(),
        })
    }

    fn sc_begin_trans_with(&mut self, wrflag: u8, begin: impl FnOnce(&mut BtShared) -> Result<()>) -> Result<()> {
        if self.in_trans == 2 || (self.in_trans == 1 && wrflag == 0) {
            return Ok(());
        }
        let me = self.id;
        #[cfg(feature = "unlock-notify")]
        let my_conn = self.owner_conn_id;
        {
            let sh = self.shared_mut();
            let (blocked, blocker_conn) = if (wrflag > 0 && sh.sc_in_transaction == 2) || sh.sc_pending {
                #[cfg(feature = "unlock-notify")]
                let bc = sh.sc_writer_conn_id;
                #[cfg(not(feature = "unlock-notify"))]
                let bc: Option<u64> = None;
                (true, bc)
            } else if wrflag > 1 {
                if let Some(other) = sh.sc_locks.iter().find(|l| l.owner != me) {
                    #[cfg(feature = "unlock-notify")]
                    let bc = Some(other.owner_conn_id);
                    #[cfg(not(feature = "unlock-notify"))]
                    let bc: Option<u64> = None;
                    let _ = other;
                    (true, bc)
                } else {
                    (false, None)
                }
            } else {
                (false, None)
            };
            if blocked {
                #[cfg(feature = "unlock-notify")]
                if let Some(bc) = blocker_conn {
                    sqliters_types::unlock_notify::connection_blocked(my_conn, bc);
                }
                let _ = blocker_conn;
                return Err(locked_sharedcache());
            }
        }
        self.query_table_lock(1, false)?;
        begin(self.shared_mut())?;
        if self.in_trans == 0 {
            let sh = self.shared_mut();
            sh.sc_n_transaction += 1;
            sh.sc_locks.insert(
                0,
                BtLock {
                    owner: me,
                    #[cfg(feature = "unlock-notify")]
                    owner_conn_id: my_conn,
                    table: 1,
                    write: false,
                },
            );
        }
        self.in_trans = if wrflag > 0 { 2 } else { 1 };
        let in_trans = self.in_trans;
        let sh = self.shared_mut();
        sh.sc_in_transaction = sh.sc_in_transaction.max(in_trans);
        if wrflag > 0 {
            sh.sc_writer = Some(me);
            #[cfg(feature = "unlock-notify")]
            {
                sh.sc_writer_conn_id = Some(my_conn);
            }
            sh.sc_exclusive = wrflag > 1;
        }
        Ok(())
    }

    /// `btreeEndTransaction` (btree.c:4380-4396) for a sharable handle, without
    /// `unlockBtreeIfUnused`: `clearAllSharedCacheTableLocks` (btree.c:477-521).
    fn sc_end_trans(&mut self) {
        if self.in_trans == 0 {
            return;
        }
        let me = self.id;
        let sh = self.shared_mut();
        sh.sc_locks.retain(|l| l.owner != me);
        if sh.sc_writer == Some(me) {
            sh.sc_writer = None;
            #[cfg(feature = "unlock-notify")]
            {
                sh.sc_writer_conn_id = None;
            }
            sh.sc_exclusive = false;
            sh.sc_pending = false;
        } else if sh.sc_n_transaction == 2 {
            sh.sc_pending = false;
        }
        sh.sc_n_transaction = sh.sc_n_transaction.saturating_sub(1);
        if sh.sc_n_transaction == 0 {
            sh.sc_in_transaction = 0;
        }
        self.in_trans = 0;
    }

    /// `btreeEndTransaction` (btree.c:4381-4386) for a sharable handle: "If there are other
    /// active statements that belong to this database handle, downgrade to a read-only
    /// transaction" (`downgradeAllSharedCacheTableLocks`, btree.c:523-537); otherwise the
    /// transaction ends (`sc_end_trans`). `others_reading` is `db->nVdbeRead>1`.
    fn sc_end_or_downgrade(&mut self, others_reading: bool) {
        if others_reading && self.in_trans > 0 {
            let me = self.id;
            let sh = self.shared_mut();
            if sh.sc_writer == Some(me) {
                sh.sc_writer = None;
                sh.sc_exclusive = false;
                sh.sc_pending = false;
                for lock in &mut sh.sc_locks {
                    lock.write = false;
                }
            }
            self.in_trans = 1;
        } else {
            self.sc_end_trans();
        }
    }

    /// `sqlite3BtreeGetMeta(BTREE_DATA_VERSION)` (btree.c:10562): `pPager->iDataVersion +
    /// p->iBDataVersion`. The pager of a shared cache counts the commits of every handle on it;
    /// each handle leaves out its own.
    pub fn data_version(&self) -> u32 {
        if self.sharable {
            return self.shared.as_ref().expect("Btree used without sqlite3BtreeEnter").pager().raw_data_version().wrapping_sub(self.b_commits);
        }
        self.shared.as_ref().expect("Btree used without sqlite3BtreeEnter").data_version()
    }

    /// `sqlite3BtreeBeginTrans(p, 0)`.
    pub fn begin_read(&mut self) -> Result<()> {
        if !self.sharable {
            return self.shared_mut().begin_read();
        }
        self.sc_begin_trans(0)
    }

    /// Marks this b-tree as an ephemeral table (`BTREE_SINGLE` in `BtShared.openFlags`).
    pub fn mark_single(&mut self) {
        self.shared_mut().single = true;
    }

    /// `sqlite3BtreeBeginTrans(p, 1)`.
    pub fn begin_write(&mut self) -> Result<()> {
        if !self.sharable {
            return self.shared_mut().begin_write();
        }
        self.sc_begin_trans(1)
    }

    /// `sqlite3BtreeBeginTrans(p, 1)` starting the pager write transaction at a savepoint depth.
    pub fn begin_write_with_savepoint_depth(&mut self, depth: usize) -> Result<()> {
        if !self.sharable {
            return self.shared_mut().pager_mut().begin_write_with_savepoint_depth(depth);
        }
        self.sc_begin_trans_with(1, |sh| sh.pager_mut().begin_write_with_savepoint_depth(depth))
    }

    /// The pager's rollback keeping the read transaction, as `sqlite3BtreeRollback` ends this handle's
    /// transaction.
    pub fn rollback_retaining_read(&mut self, retain_read: bool) -> Result<()> {
        if !self.sharable {
            return self.shared_mut().pager_mut().rollback_retaining_read(retain_read);
        }
        let mut result = Ok(());
        if self.in_trans == 2 {
            let others = self.shared_mut().sc_n_transaction > 1;
            result = self.shared_mut().pager_mut().rollback_retaining_read(retain_read || others);
            self.shared_mut().sc_in_transaction = 1;
        }
        self.sc_end_trans();
        result
    }

    /// `sqlite3BtreeBeginTrans(p, 2)`.
    pub fn begin_exclusive(&mut self) -> Result<()> {
        if !self.sharable {
            return self.shared_mut().begin_exclusive();
        }
        self.sc_begin_trans(2)
    }

    /// `p->inTrans` for a sharable handle, the pager's state otherwise.
    pub fn transaction_state(&self) -> TransactionState {
        if !self.sharable {
            return self.shared.as_ref().expect("Btree used without sqlite3BtreeEnter").transaction_state();
        }
        match self.in_trans {
            0 => TransactionState::Open,
            1 => TransactionState::Read,
            _ => TransactionState::Write,
        }
    }

    /// Updates `db->setlkTimeout` on the underlying pager/WAL (`SQLITE_ENABLE_SETLK_TIMEOUT`).
    #[cfg(feature = "setlk-timeout")]
    pub fn set_setlk_timeout(&mut self, ms: i32) {
        self.shared_mut().set_setlk_timeout(ms);
    }

    /// `sqlite3BtreeCommitPhaseOne` (btree.c:4343): only a write transaction has work.
    pub fn commit_phase_one(&mut self, super_journal: Option<&str>) -> Result<()> {
        if self.sharable && self.in_trans != 2 {
            return Ok(());
        }
        self.shared_mut().commit_phase_one(super_journal)
    }

    /// `sqlite3BtreeCommitPhaseTwo` (btree.c:4432-4459).
    pub fn commit_phase_two(&mut self, retain_read: bool, cleanup_benign: bool) -> Result<()> {
        if !self.sharable {
            return self.shared_mut().commit_phase_two(retain_read, cleanup_benign);
        }
        if self.in_trans == 0 {
            return Ok(());
        }
        let mut result = Ok(());
        if self.in_trans == 2 && self.shared_mut().sc_in_transaction == 2 {
            let others = self.shared_mut().sc_n_transaction > 1;
            result = self.shared_mut().commit_phase_two(retain_read || others, cleanup_benign);
            if result.is_err() && !cleanup_benign {
                // btree.c:4447-4450 "if( rc!=SQLITE_OK && bCleanup==0 ){ return rc; }": the
                // handle stays in its write transaction, so the rollback that follows a failed
                // commit (sqlite3VdbeHalt -> sqlite3RollbackAll) still reaches the pager and
                // pager_unlock clears its errCode.
                return result;
            }
            if result.is_ok() {
                // btree.c:4454 `p->iBDataVersion--`
                self.b_commits = self.b_commits.wrapping_add(1);
            }
            self.shared_mut().sc_in_transaction = 1;
        }
        self.sc_end_or_downgrade(retain_read);
        if self.shared_mut().sc_n_transaction == 0 && !retain_read {
            let _ = self.shared_mut().end_read_if_unused();
        }
        result
    }

    /// `sqlite3BtreeCommit`.
    pub fn commit(&mut self) -> Result<()> {
        self.commit_phase_one(None)?;
        self.commit_phase_two(false, false)
    }

    pub fn commit_retaining_read(&mut self, retain_read: bool) -> Result<()> {
        if !self.sharable {
            return self.shared_mut().commit_retaining_read(retain_read);
        }
        self.commit_phase_one(None)?;
        self.commit_phase_two(retain_read, false)
    }

    /// `sqlite3BtreeRollback` (btree.c:4480-4540).
    pub fn rollback_with_trip(&mut self, trip_code: i32, write_only: bool, retain_read: bool) -> Result<()> {
        if !self.sharable {
            return self.shared_mut().rollback_with_trip(trip_code, write_only, retain_read);
        }
        if self.in_trans == 0 {
            return Ok(());
        }
        let mut result = Ok(());
        if self.in_trans == 2 {
            let others = self.shared_mut().sc_n_transaction > 1;
            result = self.shared_mut().rollback_with_trip(trip_code, write_only, retain_read || others);
            self.shared_mut().sc_in_transaction = 1;
        }
        self.sc_end_trans();
        if self.shared_mut().sc_n_transaction == 0 && !retain_read {
            let _ = self.shared_mut().end_read_if_unused();
        }
        result
    }

    pub fn rollback(&mut self) -> Result<()> {
        self.rollback_with_trip(extended::SQLITE_ABORT_ROLLBACK, false, false)
    }

    /// The statement that held a read transaction is finished.
    pub fn end_read_if_unused(&mut self) -> Result<()> {
        if !self.sharable {
            return self.shared_mut().end_read_if_unused();
        }
        if self.in_trans == 1 {
            self.sc_end_trans();
        }
        if self.shared_mut().sc_n_transaction == 0 {
            return self.shared_mut().end_read_if_unused();
        }
        Ok(())
    }

    /// `sqlite3BtreeSharable` (btree.c:11674).
    pub const fn sharable(&self) -> bool {
        self.sharable
    }

    /// `sqlite3BtreeConnectionCount` (btree.c:11690): the number of handles on the database.
    pub fn connection_count(&self) -> usize {
        self.slot.as_ref().map_or(1, |slot| slot.connection_count())
    }

    /// Ordering key for `btreeLockCarefully` (replaces `BtShared *` address order in
    /// btmutex.c:105-136).
    #[inline]
    fn slot_id(&self) -> u64 {
        self.slot.as_ref().map_or(0, |s| s.id)
    }

    /// `unlockBtreeMutex` (btmutex.c:41) without modifying `want_to_lock`: temporarily drops the
    /// mutex so a lower-`id` slot can be locked without forming an AB-BA wait cycle.
    fn release_mutex_keep_want(&mut self) {
        if self.locked {
            if let (Some(slot), Some(shared)) = (self.slot.as_ref(), self.shared.take()) {
                slot.unlock(shared);
            }
            self.locked = false;
        }
    }

    /// Re-acquires the `BtShared` mutex after [`Self::release_mutex_keep_want`] (btmutex.c:129-135).
    fn reacquire_mutex_if_wanted(&mut self) {
        if self.sharable && self.want_to_lock > 0 && !self.locked
            && let Some(slot) = self.slot.as_ref()
        {
            self.shared = Some(slot.lock());
            self.locked = true;
        }
    }

    /// `btreeLockCarefully` (btmutex.c:90-136) when `later` is already sorted by ascending
    /// `slot_id()` and contains all other handles on the connection with `slot_id() >= self.slot_id()`.
    fn enter_carefully_sorted(&mut self, later: &mut [&mut Btree]) {
        let Some(slot) = self.slot.clone() else { return };
        if !self.sharable {
            return;
        }
        self.want_to_lock += 1;
        if self.locked {
            return;
        }
        if let Some(shared) = slot.try_lock() {
            self.shared = Some(shared);
            self.locked = true;
            return;
        }
        let my_id = slot.id;
        for h in later.iter_mut() {
            if h.sharable && h.slot_id() > my_id && h.locked {
                h.release_mutex_keep_want();
            }
        }
        self.shared = Some(slot.lock());
        self.locked = true;
        for h in later.iter_mut() {
            if h.sharable && h.slot_id() > my_id && h.want_to_lock > 0 && !h.locked {
                h.reacquire_mutex_if_wanted();
            }
        }
    }

    fn enter_carefully_selected_sorted(&mut self, later: &mut [(&mut Btree, bool)]) {
        let Some(slot) = self.slot.clone() else { return };
        if !self.sharable {
            return;
        }
        self.want_to_lock += 1;
        if self.locked {
            return;
        }
        if let Some(shared) = slot.try_lock() {
            self.shared = Some(shared);
            self.locked = true;
            return;
        }
        let my_id = slot.id;
        for (h, _) in later.iter_mut() {
            if h.sharable && h.slot_id() > my_id && h.locked {
                h.release_mutex_keep_want();
            }
        }
        self.shared = Some(slot.lock());
        self.locked = true;
        for (h, _) in later.iter_mut() {
            if h.sharable && h.slot_id() > my_id && h.want_to_lock > 0 && !h.locked {
                h.reacquire_mutex_if_wanted();
            }
        }
    }

    /// `sqlite3BtreeEnter` with full `btreeLockCarefully` (btmutex.c:90-136) against the
    /// connection's other sharable handles `others` (e.g. `ATTACH` entering a newly opened handle
    /// while the connection already holds higher-`id` btree locks).
    pub fn enter_carefully(&mut self, others: &mut [&mut Btree]) {
        let Some(slot) = self.slot.clone() else { return };
        if !self.sharable {
            return;
        }
        self.want_to_lock += 1;
        if self.locked {
            return;
        }
        if let Some(shared) = slot.try_lock() {
            self.shared = Some(shared);
            self.locked = true;
            return;
        }
        others.sort_by_key(|h| h.slot_id());
        let my_id = slot.id;
        for h in others.iter_mut() {
            if h.sharable && h.slot_id() > my_id && h.locked {
                h.release_mutex_keep_want();
            }
        }
        self.shared = Some(slot.lock());
        self.locked = true;
        for h in others.iter_mut() {
            if h.sharable && h.slot_id() > my_id && h.want_to_lock > 0 && !h.locked {
                h.reacquire_mutex_if_wanted();
            }
        }
    }

    /// `sqlite3BtreeEnter` (btmutex.c:105-133) for a single standalone handle (no other sharable
    /// handles held by this connection).
    pub fn enter(&mut self) {
        self.enter_carefully(&mut []);
    }

    /// `sqlite3BtreeLeave` (btmutex.c:168-179).
    pub fn leave(&mut self) {
        if !self.sharable {
            return;
        }
        debug_assert!(self.want_to_lock > 0);
        self.want_to_lock -= 1;
        if self.want_to_lock == 0 && self.locked {
            if let (Some(slot), Some(shared)) = (self.slot.as_ref(), self.shared.take()) {
                slot.unlock(shared);
            }
            self.locked = false;
        }
    }

    /// `sqlite3BtreeHoldsMutex` (btmutex.c:182): `p->sharable==0 || p->locked`.
    pub const fn holds_mutex(&self) -> bool {
        !self.sharable || self.locked
    }

    /// The `BtShared` of a private handle for functions that work on several (e.g. the commit
    /// of all databases of a connection).
    pub fn shared_mut(&mut self) -> &mut BtShared {
        self.shared.as_mut().expect("Btree used without sqlite3BtreeEnter")
    }

    pub fn open_file(path: impl AsRef<Path>, flags: OpenFlags) -> Result<Self> {
        BtShared::open_file(path, flags).map(Self::from_shared)
    }

    pub fn open_in_memory() -> Result<Self> {
        BtShared::open_in_memory().map(Self::from_shared)
    }

    pub fn open_with_vfs(vfs: Arc<dyn Vfs>, path: Option<&Path>, flags: OpenFlags) -> Result<Self> {
        BtShared::open_with_vfs(vfs, path, flags).map(Self::from_shared)
    }

    pub fn open_with_options(
        vfs: Arc<dyn Vfs>,
        path: Option<&Path>,
        flags: OpenFlags,
        options: PagerOpenOptions,
    ) -> Result<Self> {
        BtShared::open_with_options(vfs, path, flags, options).map(Self::from_shared)
    }

    pub fn open_private_temporary(vfs: Arc<dyn Vfs>, options: PagerOpenOptions) -> Result<Self> {
        BtShared::open_private_temporary(vfs, options).map(Self::from_shared)
    }

    #[doc(hidden)]
    pub fn open_transient_index(vfs: Arc<dyn Vfs>, options: PagerOpenOptions) -> Result<Self> {
        BtShared::open_transient_index(vfs, options).map(Self::from_shared)
    }

    pub fn new(pager: Pager) -> Self {
        Self::from_shared(BtShared::new(pager))
    }
}

impl Drop for Btree {
    /// A sharable handle that was not closed still gives its reference back
    /// (`removeFromSharingList`, btree.c:2866-2900).
    fn drop(&mut self) {
        if let Some(slot) = self.slot.take() {
            if self.locked
                && let Some(shared) = self.shared.take()
            {
                slot.unlock(shared);
                self.locked = false;
            }
            if !self.closed {
                remove_from_sharing_list(&slot);
            }
        }
    }
}

impl std::ops::Deref for Btree {
    type Target = BtShared;
    #[inline]
    fn deref(&self) -> &BtShared {
        self.shared.as_ref().expect("Btree used without sqlite3BtreeEnter")
    }
}

impl std::ops::DerefMut for Btree {
    #[inline]
    fn deref_mut(&mut self) -> &mut BtShared {
        self.shared.as_mut().expect("Btree used without sqlite3BtreeEnter")
    }
}

/// How the next schema-cookie change of this database is computed.
///
/// C codes `OP_SetCookie iDb, BTREE_SCHEMA_VERSION, cookie_at_prepare + 1` for every
/// `sqlite3ChangeCookie` call (`build.c`), so however many catalogue rows one DDL statement
/// writes, the cookie ends at "value when the statement started" + 1, and a statement nested
/// inside it (`sqlite3_exec` from `xCreate`/`xDestroy`) starts from the value in force when it is
/// itself prepared.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CookieStmt {
    /// No DDL statement is running: every change adds one.
    #[default]
    Off,
    /// A DDL statement is running and has not looked at the cookie yet.
    Pending,
    /// A DDL statement is running; the cookie was this value when it started.
    Base(u32),
}

/// Error origin from the two phases of an in-place VACUUM commit.
#[doc(hidden)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum VacuumCommitFailure {
    Other,
    MainWrite,
    PhaseTwoCleanup,
}

impl BtShared {
    pub fn new(pager: Pager) -> Self {
        Self {
            pager,
            auto_vacuum_pages: None,
            bcs: Vec::new(),
            vcursors: Vec::new(),
            schema_cache_size_set: false,
            single: false,
            sc_locks: Vec::new(),
            sc_writer: None,
            #[cfg(feature = "unlock-notify")]
            sc_writer_conn_id: None,
            sc_exclusive: false,
            sc_pending: false,
            sc_n_transaction: 0,
            sc_in_transaction: 0,
            cursor_slots: Vec::new(),
            free_cursor_slots: Vec::new(),
            open_cursor_count: 0,
            read_trip_seq: 0,
            next_cursor_gen: 1,
            interrupt_flag: None,
            secure_delete: 0,
            cell_size_check: false,
            reserve_wanted: 0,
            cookie_stmt: CookieStmt::Off,
            bal_pool: Vec::new(),
            bal_tmp: Vec::new(),
            bal_tmp_guard: sqliters_types::membudget::MemGuard::none(),
            init_pages: InitPageSet::default(),
            init_epoch: 0,
            bal_space1: Vec::new(),
            bal_ap: Vec::new(),
            bal_sz: Vec::new(),
            tr_ins: false,
            preformat: false,
            transfer_cell: None,
            pay_zero: 0,
            has_content: None,
        }
    }

    /// `btreeSetHasContent`.
    fn has_content_set(&mut self, pgno: Pgno) {
        let n_page = self.pager.page_count();
        let (size, bits) = self
            .has_content
            .get_or_insert_with(|| (n_page, vec![0u64; n_page as usize / 64 + 1]));
        if pgno <= *size {
            bits[pgno as usize / 64] |= 1u64 << (pgno % 64);
        }
    }

    /// `btreeGetHasContent`.
    fn has_content_get(&self, pgno: Pgno) -> bool {
        match &self.has_content {
            Some((size, bits)) => {
                pgno > *size || bits[pgno as usize / 64] & (1u64 << (pgno % 64)) != 0
            }
            None => false,
        }
    }

    /// Decision trace only: whether this is a database file (C: `!pPager->tempFile`; temporary
    /// and in-memory databases are not traced).
    #[inline]
    fn dtrace_persistent(&self) -> bool {
        self.pager.db_kind() == sqliters_types::DatabaseKind::NamedDisk
    }

    /// Installs a new statement cookie state and returns the previous one (to be restored when
    /// the statement ends; statements nest).
    pub const fn replace_cookie_stmt(&mut self, state: CookieStmt) -> CookieStmt {
        std::mem::replace(&mut self.cookie_stmt, state)
    }

    /// Fixes the cookie base of the running DDL statement to the cookie currently in the header
    /// (the value C's parser would have seen), unless it is already fixed. Call inside the
    /// statement's transaction, only while a DDL statement scope is active (a database opened
    /// inside the statement is still `Off` here).
    pub fn capture_cookie_stmt_base(&mut self) {
        if matches!(self.cookie_stmt, CookieStmt::Base(_)) {
            return;
        }
        self.cookie_stmt = CookieStmt::Base(self.pager.header().schema_cookie);
    }

    /// Queries (`None`) or changes (`Some(0|1|2)`) the secure-delete mode and returns the value
    /// now in force (`sqlite3BtreeSecureDelete`, `btree.c:3211`):
    ///
    /// * `0` — deleted content is left in place;
    /// * `1` (`ON`, `BTS_SECURE_DELETE`) — deleted content is overwritten with zeros, including
    ///   whole pages moved to the freelist;
    /// * `2` (`FAST`, `BTS_OVERWRITE`) — deleted content is overwritten with zeros where that
    ///   costs no extra I/O (cells freed inside a page that is being written anyway).
    pub fn secure_delete(&mut self, new_flag: Option<u8>) -> u8 {
        if let Some(flag) = new_flag {
            self.secure_delete = flag.min(2);
        }
        self.secure_delete
    }

    /// Current BTS_FAST_SECURE setting, without changing the Btree.
    pub const fn secure_delete_setting(&self) -> u8 {
        self.secure_delete
    }

    /// `BTS_FAST_SECURE` test: `true` when cells freed inside a page must be zeroed.
    #[inline]
    fn zero_freed_cells(&self) -> bool {
        self.secure_delete != 0
    }

    /// `PRAGMA cell_size_check` (`SQLITE_CellSizeCk`): when on, every b-tree page loaded from
    /// disk is validated with [`page::cell_size_check_page`] (`btreeCellSizeCheck`) the first
    /// time it is used, and a page with a cell that does not fit fails with `SQLITE_CORRUPT`.
    pub fn set_cell_size_check(&mut self, enabled: bool) {
        self.pager
            .set_page_load_check(enabled.then_some(page::cell_size_check_page as PageLoadCheck));
        self.cell_size_check = enabled;
    }

    /// Returns `true` when `PRAGMA cell_size_check` is on for this database.
    #[inline]
    pub fn cell_size_check(&self) -> bool {
        self.cell_size_check
    }

    /// `sqlite3BtreeGetRequestedReserve()`: the larger of the reserve asked for and the one
    /// the pages have.
    pub fn requested_reserve(&self) -> u8 {
        let current = self.pager.page_size().saturating_sub(self.pager.usable_size());
        self.reserve_wanted.max(u8::try_from(current).unwrap_or(u8::MAX))
    }

    /// `sqlite3BtreeSetPageSize(p, 0, nReserve, 0)` as SQLITE_FCNTL_RESERVE_BYTES calls it:
    /// records the wanted reserve; the pages change only while the page size is not fixed
    /// (SQLITE_READONLY otherwise).
    pub fn set_reserve_wanted(&mut self, n_reserve: u8) -> Result<()> {
        self.reserve_wanted = n_reserve;
        let current = self.pager.page_size().saturating_sub(self.pager.usable_size());
        if current == u32::from(n_reserve) {
            return Ok(());
        }
        // "if( nReserve<x ) nReserve = x; if( pBt->btsFlags & BTS_PAGESIZE_FIXED ) return
        // SQLITE_READONLY;" then the pager takes the reserve
        let n_reserve = n_reserve.max(u8::try_from(current).unwrap_or(u8::MAX));
        if self.pager.is_page_size_fixed() {
            return Err(SqliteError::new(ErrorCode::ReadOnly, ErrorCode::ReadOnly.as_str()));
        }
        self.pager.set_reserved_bytes(n_reserve)
    }

    /// `sqlite3BtreeGetMeta(BTREE_DATA_VERSION)`: the value of `PRAGMA data_version`. It
    /// changes when the database content was changed by another connection (or the cache page
    /// size changed) and never because of a commit of this connection.
    #[inline]
    pub fn data_version(&self) -> u32 {
        self.pager.data_version()
    }

    /// Attaches or clears a shared atomic interrupt flag (`sqlite3_interrupt`).
    pub fn set_interrupt_flag(&mut self, flag: Option<Arc<AtomicBool>>) {
        self.interrupt_flag = flag;
    }

    /// Returns the attached atomic interrupt flag, if any.
    #[inline]
    pub fn interrupt_flag(&self) -> Option<&Arc<AtomicBool>> {
        self.interrupt_flag.as_ref()
    }

    /// Checks whether execution has been interrupted (`Ordering::Relaxed`).
    #[inline]
    pub fn check_interrupted(&self) -> Result<()> {
        if let Some(flag) = &self.interrupt_flag
            && flag.load(AtomicOrdering::Relaxed)
        {
            return Err(SqliteError::new(ErrorCode::Interrupt, "interrupted"));
        }
        Ok(())
    }

    fn from_open_pager(mut pager: Pager) -> Result<Self> {
        pager.read_btree_header_at_open()?;
        Ok(Self::new(pager))
    }

    pub fn open_file(path: impl AsRef<Path>, flags: OpenFlags) -> Result<Self> {
        Self::from_open_pager(Pager::open_file(path, flags)?)
    }

    pub fn open_in_memory() -> Result<Self> {
        Self::from_open_pager(Pager::open_in_memory()?)
    }

    pub fn open_with_vfs(vfs: Arc<dyn Vfs>, path: Option<&Path>, flags: OpenFlags) -> Result<Self> {
        Self::from_open_pager(Pager::open_with_vfs(vfs, path, flags)?)
    }

    pub fn open_with_options(
        vfs: Arc<dyn Vfs>,
        path: Option<&Path>,
        flags: OpenFlags,
        options: PagerOpenOptions,
    ) -> Result<Self> {
        Self::from_open_pager(Pager::open_with_options(
            vfs, path, flags, options,
        )?)
    }

    pub fn open_private_temporary(vfs: Arc<dyn Vfs>, options: PagerOpenOptions) -> Result<Self> {
        Self::from_open_pager(Pager::open_private_temporary(vfs, options)?)
    }

    /// Opens the private backing for a single, dynamically sorted index.
    #[doc(hidden)]
    pub fn open_transient_index(vfs: Arc<dyn Vfs>, options: PagerOpenOptions) -> Result<Self> {
        Self::from_open_pager(Pager::open_transient_index(vfs, options)?)
    }

    #[inline]
    pub const fn lock_byte_page(&self) -> Pgno {
        self.pager.lock_byte_page()
    }

    pub fn close(&mut self) -> Result<()> {
        self.close_with_wal_checkpoint(true)
    }

    /// `allocateTempSpace(pBt)` (`btree.c:2913-2945`): allocates `BtShared.pTmpSpace` of
    /// `page_size` bytes through `Kind::Page` (`sqlite3PageMalloc`) on the first write cursor,
    /// backing the real page-sized scratch buffer `self.bal_tmp` used by `defragment_page`,
    /// `rebuild_page`, and `allocate_space`.
    pub(crate) fn allocate_temp_space(&mut self) -> Result<()> {
        let ps = self.pager.page_size() as usize;
        if self.bal_tmp_guard.bytes() != 0 && self.bal_tmp.capacity() >= ps {
            return Ok(());
        }
        let (buf, guard) = sqliters_types::membudget::alloc_zeroed(
            ps,
            sqliters_types::membudget::Kind::Page,
        )
        .map_err(|_| SqliteError::new(ErrorCode::NoMem, "out of memory"))?;
        self.bal_tmp = buf;
        self.bal_tmp_guard = guard;
        Ok(())
    }

    /// `freeTempSpace(pBt)` (`btree.c:2950-2956`).
    pub(crate) fn free_temp_space(&mut self) {
        self.bal_tmp = Vec::new();
        self.bal_tmp_guard = sqliters_types::membudget::MemGuard::none();
    }

    /// Closes this handle using the connection's WAL checkpoint-on-close policy.
    #[doc(hidden)]
    pub fn close_with_wal_checkpoint(&mut self, checkpoint: bool) -> Result<()> {
        self.close_all_cursors();
        self.free_temp_space();
        self.pager.close_with_wal_checkpoint_interruptible(checkpoint, self.interrupt_flag.as_deref())
    }

    #[inline]
    pub const fn pager(&self) -> &Pager {
        &self.pager
    }

    #[inline]
    /// Drops what the open cursors cached of page contents (a page was overwritten raw).
    pub fn invalidate_cursor_caches(&mut self) {
        self.invalidate_all_cursor_caches();
    }

    pub fn pager_mut(&mut self) -> &mut Pager {
        &mut self.pager
    }

    /// `sqlite3PagerSnapshotGet` forwarding (`SQLITE_ENABLE_SNAPSHOT`).
    #[cfg(feature = "snapshot-code")]
    pub fn snapshot_get(&self) -> Result<WalSnapshot> {
        self.pager.snapshot_get()
    }

    /// `sqlite3PagerSnapshotOpen` forwarding (`SQLITE_ENABLE_SNAPSHOT`).
    #[cfg(feature = "snapshot-code")]
    pub fn snapshot_open(&mut self, snapshot: Option<WalSnapshot>) -> Result<()> {
        self.pager.snapshot_open(snapshot)
    }

    /// `sqlite3PagerSnapshotRecover` forwarding (`SQLITE_ENABLE_SNAPSHOT`).
    #[cfg(feature = "snapshot-code")]
    pub fn snapshot_recover(&mut self) -> Result<()> {
        self.pager.snapshot_recover()
    }

    /// `sqlite3PagerSnapshotCheck` forwarding (`SQLITE_ENABLE_SNAPSHOT`).
    #[cfg(feature = "snapshot-code")]
    pub fn snapshot_check(&mut self, snapshot: &WalSnapshot) -> Result<()> {
        self.pager.snapshot_check(snapshot)
    }

    /// `sqlite3PagerSnapshotUnlock` forwarding (`SQLITE_ENABLE_SNAPSHOT`).
    #[cfg(feature = "snapshot-code")]
    pub fn snapshot_unlock(&mut self) {
        self.pager.snapshot_unlock();
    }

    #[inline]
    pub fn begin_read(&mut self) -> Result<()> {
        self.pager.begin_read()
    }

    #[inline]
    pub fn begin_write(&mut self) -> Result<()> {
        if self.pager.transaction_state() != TransactionState::Write {
            // (a transaction that ended without passing through this object's commit /
            // rollback leaves no stale `pHasContent` behind)
            self.has_content = None;
        }
        self.pager.begin_write()
    }

    #[inline]
    pub fn begin_exclusive(&mut self) -> Result<()> {
        if self.pager.transaction_state() != TransactionState::Write {
            self.has_content = None;
        }
        self.pager.begin_exclusive()
    }

    /// Returns `true` when pointer-map auto-vacuum (`Full` or `Incremental`) is active on Page 1.
    #[inline]
    pub fn is_auto_vacuum(&self) -> bool {
        self.pager.header().largest_root_btree_page > 0
    }

    /// Returns the active or configured [`AutoVacuumMode`] of this database.
    #[inline]
    pub fn auto_vacuum_mode(&self) -> AutoVacuumMode {
        self.pager.auto_vacuum_mode()
    }

    /// Provides the connection callback and schema name for full auto-vacuum commits.
    pub fn set_auto_vacuum_pages(&mut self, schema: &str, callback: Option<&AutoVacuumPagesCallback>) {
        self.auto_vacuum_pages = callback.map(|callback| (schema.to_owned(), Arc::clone(callback)));
    }

    /// Updates configured [`AutoVacuumMode`] following `sqlite3BtreeSetAutoVacuum` (`btree.c:3232`).
    ///
    /// Returns `false` (`SQLITE_READONLY`) if Page 1 is already fixed and `mode != None` differs
    /// from `current != None`; returns `true` otherwise.
    #[inline]
    pub fn set_configured_auto_vacuum(&mut self, mode: AutoVacuumMode) -> bool {
        self.pager.set_configured_auto_vacuum(mode)
    }

    /// Enables or disables `PRAGMA writable_schema` truncated-image tolerance on the underlying [`Pager`].
    #[inline]
    pub fn set_writable_schema(&mut self, enabled: bool) {
        self.pager.set_writable_schema(enabled);
    }

    /// Returns `true` when `PRAGMA writable_schema` is enabled on the underlying [`Pager`].
    #[inline]
    pub fn writable_schema(&self) -> bool {
        self.pager.writable_schema()
    }

    /// Acquires `LockLevel::Exclusive` on the underlying database file when in an active
    /// rollback-mode write transaction (`sqlite3PagerExclusiveLock`).
    #[inline]
    pub fn acquire_exclusive_lock(&mut self) -> Result<()> {
        self.pager.acquire_exclusive_lock()
    }

    /// Returns the database filename (`None` for `:memory:` and `PrivateTemporary`; `Some` for `NamedDisk`).
    #[inline]
    pub fn db_path(&self) -> Option<&Path> {
        self.pager.db_path()
    }

    /// Returns the rollback journal filename (`None` for `:memory:` and `PrivateTemporary`; `Some` for `NamedDisk`).
    #[inline]
    pub fn journal_path(&self) -> Option<&Path> {
        self.pager.journal_path()
    }

    /// Returns `true` when backed by heap memory, a temporary file, or immutable mode (`sqlite3PagerIsMemdb`).
    #[inline]
    pub const fn is_pager_memdb(&self) -> bool {
        self.pager.is_pager_memdb()
    }

    /// Returns `true` when this B-tree is an active durable rollback-journal write participant
    /// that requires a super-journal in multi-file commits (`vdbeCommit` in `vdbeaux.c:2969-2987`).
    #[inline]
    pub const fn needs_super_journal_in_write_tx(&self) -> bool {
        self.pager.needs_super_journal_in_write_tx()
    }

    fn commit_phase_one_internal(
        &mut self,
        super_journal: Option<&str>,
        failed_vacuum_write: Option<&mut bool>,
    ) -> Result<()> {
        // (`sqlite3VdbeHalt`: the cursors of the statement are closed before it commits.)
        self.vc_close_all();
        // sqlite3BtreeCommitPhaseOne / autoVacuumCommit (btree.c:4318, 4350-4355; trunk b99c7b6):
        // do NOT roll back the pager inside autoVacuumCommit() on error; leave cleanup to the
        // caller so active read cursors are not invalidated prematurely.
        if self.pager.transaction_state() == TransactionState::Write
            && !self.pager.is_commit_phase_one_done()
            && !self.pager.has_staged_raw_copy()
            && self.is_auto_vacuum()
        {
            self.auto_vacuum_commit()?;
        }
        if let Some(failed) = failed_vacuum_write {
            self.pager.commit_phase_one_for_vacuum(failed)
        } else {
            self.pager.commit_phase_one(super_journal)
        }
    }

    /// Executes Phase 1 of a two-phase commit (`sqlite3BtreeCommitPhaseOne` in `btree.c:4343-4364`),
    /// running [`Self::auto_vacuum_commit`] first when `auto_vacuum` is active.
    pub fn commit_phase_one(&mut self, super_journal: Option<&str>) -> Result<()> {
        self.commit_phase_one_internal(super_journal, None)
    }

    /// Executes Phase 2 of a two-phase commit (`sqlite3BtreeCommitPhaseTwo` in `btree.c:4432-4459`).
    #[inline]
    pub fn commit_phase_two(&mut self, retain_read: bool, cleanup_benign: bool) -> Result<()> {
        // `btreeClearHasContent`
        self.has_content = None;
        self.pager.commit_phase_two(retain_read, cleanup_benign)
    }

    /// Commits the active write transaction, running [`Self::commit_phase_one`] followed by
    /// [`Self::commit_phase_two`].
    pub fn commit_retaining_read(&mut self, retain_read: bool) -> Result<()> {
        self.commit_phase_one_internal(None, None)?;
        self.commit_phase_two(retain_read, false)
    }

    pub fn commit_for_vacuum(&mut self) -> (Result<()>, VacuumCommitFailure) {
        let mut failed_main_write = false;
        if let Err(error) = self.commit_phase_one_internal(None, Some(&mut failed_main_write)) {
            let failure = if failed_main_write {
                VacuumCommitFailure::MainWrite
            } else {
                VacuumCommitFailure::Other
            };
            return (Err(error), failure);
        }
        self.has_content = None;
        let (result, failed_cleanup) = self.pager.commit_phase_two_for_vacuum();
        let failure = if failed_cleanup {
            VacuumCommitFailure::PhaseTwoCleanup
        } else {
            VacuumCommitFailure::Other
        };
        (result, failure)
    }

    #[inline]
    pub fn commit(&mut self) -> Result<()> {
        self.commit_phase_one(None)?;
        self.commit_phase_two(false, false)
    }

    /// Rolls back the write transaction after tripping open cursors (`sqlite3BtreeRollback`).
    pub fn rollback_with_trip(
        &mut self,
        trip_code: i32,
        write_only: bool,
        retain_read: bool,
    ) -> Result<()> {
        self.rollback_with_trip_inner(trip_code, write_only, retain_read, None)
    }

    #[doc(hidden)]
    pub fn rollback_for_vacuum(&mut self, failed_main_write: bool) -> (Result<()>, sqliters_pager::VacuumErrorCleanup) {
        let mut cleanup = sqliters_pager::VacuumErrorCleanup::Incomplete;
        let rollback = self.rollback_with_trip_inner(
            extended::SQLITE_ABORT_ROLLBACK, false, false, Some((failed_main_write, &mut cleanup)),
        );
        (rollback, cleanup)
    }

    fn rollback_with_trip_inner(
        &mut self,
        trip_code: i32,
        write_only: bool,
        retain_read: bool,
        vacuum_cleanup: Option<(bool, &mut sqliters_pager::VacuumErrorCleanup)>,
    ) -> Result<()> {
        // sqlite3BtreeRollback(): "if( tripCode==SQLITE_OK ){ rc = tripCode = saveAllCursors(pBt,
        // 0, 0); if( rc ) writeOnly = 0; }" - with SQLITE_OK the cursors of other statements are
        // saved (they go on after the rollback); they are tripped only if saving fails.
        let (trip_code, write_only, save_res) = if trip_code == 0 {
            match self.save_cursors_for_mutation(None, None) {
                Ok(_) => (0, write_only, Ok(())),
                Err(e) => (e.extended_code, false, Err(e)),
            }
        } else {
            (trip_code, write_only, Ok(()))
        };
        let trip_res = if trip_code != 0 {
            save_res.and(self.trip_cursors(trip_code, write_only))
        } else {
            Ok(())
        };
        self.vc_close_all();
        self.init_pages.clear();
        self.pager.reset_all_page_n_free();
        // `btreeClearHasContent`
        self.has_content = None;
        let rb_res = if let Some((failed_main_write, cleanup)) = vacuum_cleanup.filter(|_| trip_res.is_ok()) {
            let (rollback, observed) = self.pager.rollback_for_vacuum(failed_main_write);
            *cleanup = observed;
            rollback
        } else {
            self.pager.rollback_retaining_read(retain_read)
        };
        if rb_res.is_err() && !retain_read {
            // sqlite3BtreeRollback() goes on to btreeEndTransaction() after a failed
            // sqlite3PagerRollback() (btree.c:4597): the last page reference is dropped and the
            // pager unlocks the file (pager_unlock).
            let _ = self.pager.end_read_if_unused();
        }
        rb_res?;
        trip_res
    }

    #[inline]
    pub fn rollback(&mut self) -> Result<()> {
        self.rollback_with_trip(extended::SQLITE_ABORT_ROLLBACK, false, false)
    }

    /// sqlite3BtreeSavepoint(SAVEPOINT_ROLLBACK): restore page images, then
    /// recreate page 1 if the restored database was initially empty.
    pub fn rollback_to_subsavepoint(&mut self, index: usize) -> Result<()> {
        // btree.c:4678-4680 (`sqlite3BtreeSavepoint`): saveAllCursors(pBt, 0, 0) before rolling
        // back the pager savepoint so concurrent cursors survive with saved positions.
        self.save_all_cursors(None, None)?;
        self.bc_save_parked(None)?;
        self.init_pages.clear();
        self.pager.reset_all_page_n_free();
        self.pager.rollback_to_subsavepoint(index)?;
        self.pager.initialize_empty_btree_after_savepoint()
    }

    #[inline]
    pub const fn transaction_state(&self) -> TransactionState {
        self.pager.transaction_state()
    }

    #[cfg(feature = "setlk-timeout")]
    pub fn set_setlk_timeout(&mut self, ms: i32) {
        self.pager.set_setlk_timeout(ms);
    }

    #[inline]
    pub const fn encoding(&self) -> TextEncoding {
        self.pager.encoding()
    }

    #[inline]
    pub const fn journal_mode(&self) -> JournalMode {
        self.pager.journal_mode()
    }

    /// Switches journal mode (including rollback-journaled Page 1 `(1, 1) <-> (2, 2)` WAL transitions).
    pub fn set_journal_mode(&mut self, mode: JournalMode) -> Result<JournalMode> {
        self.pager.transition_journal_mode(mode)
    }

    #[inline]
    pub const fn locking_mode(&self) -> LockingMode {
        self.pager.locking_mode()
    }

    #[inline]
    pub fn set_locking_mode(&mut self, mode: LockingMode) -> LockingMode {
        self.pager.set_locking_mode(mode)
    }

    #[inline]
    pub const fn synchronous(&self) -> u8 {
        self.pager.synchronous()
    }

    #[inline]
    pub fn set_synchronous(&mut self, level: u8) {
        self.pager.set_synchronous(level);
    }

    /// Consumes and returns the post-commit WAL frame count (`sqlite3PagerWalCallback`) for
    /// `wal_autocheckpoint`.
    #[inline]
    pub fn take_wal_callback_frame_count(&mut self) -> u32 {
        self.pager.take_wal_callback_frame_count()
    }

    /// Runs a WAL checkpoint (`sqlite3BtreeCheckpoint`, `btree.c:11403`), propagating this
    /// B-tree's attached atomic interrupt flag when present.
    pub fn wal_checkpoint(
        &mut self,
        mode: WalCheckpointMode,
        busy_handler: Option<&mut dyn FnMut(u32) -> bool>,
    ) -> Result<WalCheckpointResult> {
        let interrupt_ref = self.interrupt_flag.as_deref();
        self.pager.wal_checkpoint(mode, busy_handler, interrupt_ref)
    }

    /// Runs a WAL checkpoint with a deterministic post-header hook (for race testing).
    pub fn wal_checkpoint_with_hook(
        &mut self,
        mode: WalCheckpointMode,
        busy_handler: Option<&mut dyn FnMut(u32) -> bool>,
        after_read_hdr_hook: Option<&mut dyn FnMut()>,
    ) -> Result<WalCheckpointResult> {
        let interrupt_ref = self.interrupt_flag.as_deref();
        self.pager
            .wal_checkpoint_with_hook(mode, busy_handler, interrupt_ref, after_read_hdr_hook)
    }

    /// Makes every request of this b-tree's pager fail with `error` (the pager error state,
    /// pager.c `pPager->errCode`): a stand-in for a b-tree that is out of its slot.
    pub fn set_unavailable(&mut self, error: SqliteError) {
        self.pager.set_unavailable(error);
    }

    /// [`Self::wal_checkpoint`] with the connection lent to the VFS callbacks of the database
    /// file I/O (Y-13 S4).
    pub fn wal_checkpoint_lent(
        &mut self,
        mode: WalCheckpointMode,
        busy_handler: Option<&mut dyn FnMut(u32) -> bool>,
        lent: &mut dyn sqliters_types::LentSql,
        malloc_failed: &AtomicBool,
    ) -> Result<WalCheckpointResult> {
        let interrupt_ref = self.interrupt_flag.as_deref();
        self.pager.wal_checkpoint_lent(mode, busy_handler, interrupt_ref, None, Some(lent), Some(malloc_failed))
    }

    /// Spills currently dirty cache pages to `<db>-wal` as uncommitted frames (`is_commit = false`).
    pub fn spill_dirty_pages_to_wal(&mut self) -> Result<usize> {
        // (a statement boundary: no cursor holds a page; `sqlite3PagerFlush` writes the dirty
        // pages nobody refers to)
        self.vc_close_all();
        self.pager.spill_dirty_pages_to_wal()
    }

    /// Spills dirty pages to `<db>-wal` when in a WAL write transaction and dirty pages exceed `cache_size`.
    pub fn spill_if_over_cache_size(&mut self) -> Result<usize> {
        self.statement_end();
        Ok(0)
    }

    /// A statement that ran inside a transaction has ended (`sqlite3VdbeHalt` →
    /// `closeAllCursors`): every cursor gives its page references back.
    #[inline]
    pub fn statement_end(&mut self) {
        self.vc_close_all();
    }

    /// Returns the configured page cache size (`PRAGMA cache_size`).
    #[inline]
    pub fn cache_size(&self) -> i32 {
        self.pager.cache_size()
    }

    /// Schema.cache_size after sqlite3InitOne initializes a previously unread schema.
    pub fn schema_cache_size(&self) -> i32 {
        if self.schema_cache_size_set {
            return self.cache_size();
        }
        let meta = self.pager.header().default_cache_size;
        if meta == 0 {
            -2000
        } else {
            meta.checked_abs().unwrap_or(i32::MAX)
        }
    }

    /// Updates the configured page cache size (`PRAGMA cache_size = N`:
    /// `pDb->pSchema->cache_size = size; sqlite3BtreeSetCacheSize(pDb->pBt, size)`).
    #[inline]
    pub fn set_cache_size(&mut self, size: i32) {
        self.schema_cache_size_set = true;
        self.pager.set_cache_size(size);
    }

    /// C's Schema survives ordinary DDL, but a real schema reset makes a zero
    /// cache_size eligible for initialization again (prepare.c:343).
    pub fn reset_schema_cache_initialization(&mut self) {
        if self.cache_size() == 0 {
            self.schema_cache_size_set = false;
        }
    }

    /// `sqlite3InitOne`: "if( pDb->pSchema->cache_size==0 ){ size =
    /// sqlite3AbsInt32(meta[BTREE_DEFAULT_CACHE_SIZE-1]); if( size==0 ) size =
    /// SQLITE_DEFAULT_CACHE_SIZE; pDb->pSchema->cache_size = size;
    /// sqlite3BtreeSetCacheSize(pDb->pBt, size); }" — the first time the schema of this
    /// database is read (inside a read transaction: the header is loaded).
    pub fn init_schema_cache_size(&mut self) {
        if self.schema_cache_size_set {
            return;
        }
        let size = self.schema_cache_size();
        self.schema_cache_size_set = true;
        self.pager.set_cache_size(size);
    }

    /// `sqlite3BtreeSetSpillSize` (`PRAGMA cache_spill`): sets the spill size unless `size`
    /// is 0 and returns the effective value.
    #[inline]
    pub fn set_spill_size(&mut self, size: i32) -> i32 {
        self.pager.set_spill_size(size)
    }

    /// `sqlite3BtreeSetPagerFlags(.., PAGER_CACHESPILL)`.
    #[inline]
    pub fn set_cache_spill(&mut self, on: bool) {
        self.pager.set_cache_spill(on);
    }

    /// `sqlite3PagerShrink` (`PRAGMA shrink_memory`).
    #[inline]
    pub fn shrink_memory(&mut self) {
        self.pager.shrink_memory();
    }

    /// `sqlite3PcacheReleaseMemory(n_req)` (`pcache1.c:1285`, `SQLITE_ENABLE_MEMORY_MANAGEMENT`).
    #[cfg(feature = "memory-management")]
    #[inline]
    pub fn release_memory(&mut self, n_req: i32) -> i32 {
        self.pager.release_memory(n_req)
    }

    /// Allocates a B-tree/overflow page according to `mode` (`allocateBtreePage`,
    /// `btree.c:6545-6835`), automatically allocating any intervening pointer-map page at EOF.
    ///
    /// As in C the page comes back with a reference held (`*ppPage`): the caller gives it
    /// back with `unpin` (`releasePage`) when it is done with the page.
    pub fn allocate_btree_page(&mut self, mode: AllocMode) -> Result<Pgno> {
        let mx_page = self.pager.page_count();
        let usable = self.pager.usable_size();
        let lock_pg = self.lock_byte_page();
        let auto_vac = self.is_auto_vacuum();
        let total_free = self.pager.header().total_freelist_pages;
        let first_trunk = self.pager.header().first_freelist_trunk_page;

        if mx_page > 0 && total_free >= mx_page {
            return Err(crate::corrupt_bkpt(
                "freelist page count >= database page count",
            ));
        }
        if (total_free == 0) != (first_trunk == 0) {
            return Err(crate::corrupt_bkpt(
                "inconsistent freelist trunk and count in database header",
            ));
        }

        if total_free > 0 {
            // `sqlite3PagerWrite(pPage1->pDbPage)` comes first ("Decrement the free-list
            // count by 1").
            self.pager.header_mut()?;
            let search_list = match mode {
                AllocMode::Any | AllocMode::Near(_) => false,
                AllocMode::Le(_) => true,
                AllocMode::Exact(nearby) => {
                    if nearby <= mx_page {
                        if !auto_vac {
                            return Err(SqliteError::misuse(
                                "AllocMode::Exact requires auto_vacuum",
                            ));
                        }
                        let (e_type, _) = self.ptrmap_get(nearby)?;
                        e_type == PtrmapType::FreePage
                    } else {
                        false
                    }
                }
            };

            let max_possible_k = (usable / 4).saturating_sub(2);
            let validate_free_pg = |pg: Pgno| -> Result<()> {
                if pg < 2
                    || pg > mx_page
                    || pg == lock_pg
                    || (auto_vac && is_ptrmap_page(pg, usable, lock_pg))
                {
                    return Err(crate::corrupt_pgno(
                        pg,
                        format!("invalid page {pg} on freelist"),
                    ));
                }
                Ok(())
            };

            let mut prev_trunk: Pgno = 0;
            let mut cur_trunk: Pgno = first_trunk;
            let mut n_search: u32 = 0;
            // References as C holds them: `pTrunk` (taken by `btreeGetUnusedPage` at the top
            // of each round) and `pPrevTrunk` (the trunk of the round before, given back at
            // the end of the round). The page handed to the caller keeps its reference.
            let mut pin_trunk: Pgno = 0;
            let mut pin_prev: Pgno = 0;

            let res: Result<Pgno> = 'alloc: loop {
                // an error leaves through `end_allocate_page`: "releasePage(pTrunk);
                // releasePage(pPrevTrunk);" (btree.c)
                macro_rules! alloc_try {
                    ($e:expr) => {
                        match $e {
                            Ok(v) => v,
                            Err(e) => break 'alloc Err(e),
                        }
                    };
                }
                if n_search > total_free {
                    break 'alloc Err(crate::corrupt_bkpt("cycle detected in freelist trunks"));
                }
                if let Err(e) = validate_free_pg(cur_trunk) {
                    break 'alloc Err(e);
                }
                n_search += 1;

                pin_prev = pin_trunk;
                if let Err(e) = self.pin(cur_trunk) {
                    pin_trunk = 0;
                    break 'alloc Err(e);
                }
                pin_trunk = cur_trunk;
                let trunk_bytes = match self.pager.read_page_unchecked(cur_trunk) {
                    Ok(d) => d.to_vec(),
                    Err(e) => break 'alloc Err(e),
                };
                let next_trunk = u32::from_be_bytes([
                    trunk_bytes[0],
                    trunk_bytes[1],
                    trunk_bytes[2],
                    trunk_bytes[3],
                ]);
                let k = u32::from_be_bytes([
                    trunk_bytes[4],
                    trunk_bytes[5],
                    trunk_bytes[6],
                    trunk_bytes[7],
                ]);
                if k > max_possible_k {
                    break 'alloc Err(crate::corrupt_bkpt(format!(
                        "freelist trunk {cur_trunk} leaf count {k} out of bounds"
                    )));
                }

                if k == 0 && !search_list {
                    debug_assert_eq!(prev_trunk, 0);
                    {
                        let hdr = alloc_try!(self.pager.header_mut());
                        hdr.first_freelist_trunk_page = next_trunk;
                        hdr.total_freelist_pages = hdr.total_freelist_pages.saturating_sub(1);
                    }
                    // The trunk itself becomes the allocated page; C only makes it writable
                    // (`sqlite3PagerWrite(pTrunk->pDbPage)`), its bytes stay.
                    alloc_try!(self.pager.write_page(cur_trunk));
                    if self.dtrace_persistent() {
                        sqliters_types::dtrace!("TR|alloc|page|pg={} o=empty-trunk", cur_trunk);
                    }
                    pin_trunk = 0;
                    break 'alloc Ok(cur_trunk);
                }

                let trunk_matches = search_list
                    && match mode {
                        AllocMode::Exact(nb) => cur_trunk == nb,
                        AllocMode::Le(nb) => cur_trunk <= nb,
                        AllocMode::Any | AllocMode::Near(_) => false,
                    };

                if trunk_matches {
                    if k == 0 {
                        if prev_trunk == 0 {
                            let hdr = alloc_try!(self.pager.header_mut());
                            hdr.first_freelist_trunk_page = next_trunk;
                            hdr.total_freelist_pages = hdr.total_freelist_pages.saturating_sub(1);
                        } else {
                            alloc_try!(self.pager.write_page(prev_trunk))[0..4]
                                .copy_from_slice(&next_trunk.to_be_bytes());
                            let hdr = alloc_try!(self.pager.header_mut());
                            hdr.total_freelist_pages = hdr.total_freelist_pages.saturating_sub(1);
                        }
                    } else {
                        let new_trunk = u32::from_be_bytes([
                            trunk_bytes[8],
                            trunk_bytes[9],
                            trunk_bytes[10],
                            trunk_bytes[11],
                        ]);
                        alloc_try!(validate_free_pg(new_trunk));
                        let rem_leaves = k - 1;
                        let rem_bytes_len = (rem_leaves as usize) * 4;
                        {
                            // (C copies the trunk header and leaf list over the first leaf;
                            // the rest of that page is not cleared.)
                            // btreeGetUnusedPage(pBt, iNewTrunk, &pNewTrunk, 0) ..
                            // releasePage(pNewTrunk)
                            alloc_try!(self.pin(new_trunk));
                            // "rc = sqlite3PagerWrite(pNewTrunk->pDbPage); if( rc!=SQLITE_OK ){
                            // releasePage(pNewTrunk); goto end_allocate_page; }"
                            let nt_buf = match self.pager.write_page(new_trunk) {
                                Ok(buf) => buf,
                                Err(e) => {
                                    self.unpin(new_trunk);
                                    break 'alloc Err(e);
                                }
                            };
                            nt_buf[0..4].copy_from_slice(&next_trunk.to_be_bytes());
                            nt_buf[4..8].copy_from_slice(&rem_leaves.to_be_bytes());
                            if rem_bytes_len > 0 {
                                nt_buf[8..8 + rem_bytes_len]
                                    .copy_from_slice(&trunk_bytes[12..12 + rem_bytes_len]);
                            }
                        }
                        self.unpin(new_trunk);
                        if prev_trunk == 0 {
                            let hdr = alloc_try!(self.pager.header_mut());
                            hdr.first_freelist_trunk_page = new_trunk;
                            hdr.total_freelist_pages = hdr.total_freelist_pages.saturating_sub(1);
                        } else {
                            alloc_try!(self.pager.write_page(prev_trunk))[0..4]
                                .copy_from_slice(&new_trunk.to_be_bytes());
                            let hdr = alloc_try!(self.pager.header_mut());
                            hdr.total_freelist_pages = hdr.total_freelist_pages.saturating_sub(1);
                        }
                    }
                    alloc_try!(self.pager.write_page(cur_trunk));
                    if self.dtrace_persistent() {
                        sqliters_types::dtrace!(
                            "TR|alloc|page|pg={} o=searched-trunk k={}",
                            cur_trunk,
                            k
                        );
                    }
                    pin_trunk = 0;
                    break 'alloc Ok(cur_trunk);
                }

                if k > 0 {
                    let chosen_idx: Option<usize> = if !search_list {
                        // "Extract a leaf from the trunk": the leaf closest to `nearby`
                        // (the first of equally close ones), or the first leaf without a hint.
                        match mode {
                            AllocMode::Exact(nearby) | AllocMode::Near(nearby) if nearby > 0 => {
                                let mut best_i = 0usize;
                                let mut best_dist = u32::MAX;
                                for i in 0..k as usize {
                                    let off = 8 + 4 * i;
                                    let lp = u32::from_be_bytes([
                                        trunk_bytes[off],
                                        trunk_bytes[off + 1],
                                        trunk_bytes[off + 2],
                                        trunk_bytes[off + 3],
                                    ]);
                                    let dist = lp.abs_diff(nearby);
                                    if dist < best_dist {
                                        best_dist = dist;
                                        best_i = i;
                                    }
                                }
                                Some(best_i)
                            }
                            _ => Some(0),
                        }
                    } else {
                        let mut hit = None;
                        for i in 0..k as usize {
                            let off = 8 + 4 * i;
                            let lp = u32::from_be_bytes([
                                trunk_bytes[off],
                                trunk_bytes[off + 1],
                                trunk_bytes[off + 2],
                                trunk_bytes[off + 3],
                            ]);
                            alloc_try!(validate_free_pg(lp));
                            let matches_leaf = match mode {
                                AllocMode::Exact(nb) => lp == nb,
                                AllocMode::Le(nb) => lp <= nb,
                                AllocMode::Any | AllocMode::Near(_) => true,
                            };
                            if matches_leaf {
                                hit = Some(i);
                                break;
                            }
                        }
                        hit
                    };

                    if let Some(ci) = chosen_idx {
                        let off = 8 + 4 * ci;
                        let leaf_pgno = u32::from_be_bytes([
                            trunk_bytes[off],
                            trunk_bytes[off + 1],
                            trunk_bytes[off + 2],
                            trunk_bytes[off + 3],
                        ]);
                        alloc_try!(validate_free_pg(leaf_pgno));
                        let last_idx = (k - 1) as usize;
                        let last_off = 8 + 4 * last_idx;
                        let new_k = k - 1;
                        {
                            let w = alloc_try!(self.pager.write_page(cur_trunk));
                            if ci < last_idx {
                                let last_bytes = [
                                    trunk_bytes[last_off],
                                    trunk_bytes[last_off + 1],
                                    trunk_bytes[last_off + 2],
                                    trunk_bytes[last_off + 3],
                                ];
                                w[off..off + 4].copy_from_slice(&last_bytes);
                            }
                            // (C leaves the vacated last slot as it is.)
                            w[4..8].copy_from_slice(&new_k.to_be_bytes());
                        }
                        {
                            let hdr = alloc_try!(self.pager.header_mut());
                            hdr.total_freelist_pages = hdr.total_freelist_pages.saturating_sub(1);
                        }
                        // `btreeGetUnusedPage(.., noContent)`: a leaf that was put on the free
                        // list by this transaction keeps the content it had
                        // (`btreeGetHasContent`); any other leaf is handed out zeroed
                        // (`PAGER_GET_NOCONTENT`).
                        // (The reference stays with the caller.)
                        if self.has_content_get(leaf_pgno) {
                            alloc_try!(self.pin(leaf_pgno));
                        } else {
                            alloc_try!(self.pager.page_ref_nocontent(leaf_pgno));
                        }
                        // "rc = sqlite3PagerWrite((*ppPage)->pDbPage); if( rc!=SQLITE_OK ){
                        // releasePage(*ppPage); *ppPage = 0; }"
                        if let Err(e) = self.pager.write_page(leaf_pgno) {
                            self.unpin(leaf_pgno);
                            break 'alloc Err(e);
                        }
                        if self.dtrace_persistent() {
                            sqliters_types::dtrace!(
                                "TR|alloc|page|pg={} o=leaf idx={} k={} trunk={} near={}",
                                leaf_pgno,
                                ci,
                                k,
                                cur_trunk,
                                match mode {
                                    AllocMode::Any => 0,
                                    AllocMode::Near(n) | AllocMode::Exact(n) | AllocMode::Le(n) =>
                                        n,
                                }
                            );
                        }
                        break 'alloc Ok(leaf_pgno);
                    }
                }

                if !search_list || next_trunk == 0 {
                    break 'alloc Err(crate::corrupt_bkpt(
                        "target free page not found on freelist",
                    ));
                }
                // releasePage(pPrevTrunk)
                if pin_prev != 0 {
                    self.unpin(pin_prev);
                    pin_prev = 0;
                }
                prev_trunk = cur_trunk;
                cur_trunk = next_trunk;
            };
            // end_allocate_page: releasePage(pTrunk); releasePage(pPrevTrunk);
            if pin_trunk != 0 {
                self.unpin(pin_trunk);
            }
            if pin_prev != 0 {
                self.unpin(pin_prev);
            }
            return res;
        }

        loop {
            let allocated = self.pager.allocate_raw_page()?;
            if auto_vac && is_ptrmap_page(allocated, usable, lock_pg) {
                // "allocate two new pages at the end of the file instead of one. The first
                // allocated page becomes a new pointer-map page": releasePage(pPg).
                self.unpin(allocated);
                continue;
            }
            // "else if( pBt->btsFlags & BTS_FAST_SECURE ){ memset((*ppPage)->aData, 0,
            // pBt->pageSize); }" (trunk bbe31d3: the page may hold content an incremental
            // vacuum step vacated earlier in this transaction)
            if self.zero_freed_cells() {
                match self.pager.write_page(allocated) {
                    Ok(buf) => buf.fill(0),
                    Err(e) => {
                        // "releasePage(*ppPage)" on a failed sqlite3PagerWrite
                        self.unpin(allocated);
                        return Err(e);
                    }
                }
            }
            if self.dtrace_persistent() {
                sqliters_types::dtrace!("TR|alloc|page|pg={} o=extend", allocated);
            }
            return Ok(allocated);
        }
    }

    /// Pushes `pgno` onto the database freelist (`freePage2(pBt, 0, iPage)`): the caller holds
    /// no reference on the page. C then looks the page up in the cache
    /// (`btreePageLookup`) and reads it only when it has to be written (secure delete, or
    /// the page becomes a trunk).
    pub fn free_page(&mut self, pgno: Pgno) -> Result<()> {
        self.free_page2(pgno, false)
    }

    /// `freePage(pPage)`: the caller holds a reference on the page being freed.
    pub(crate) fn free_page_held(&mut self, pgno: Pgno) -> Result<()> {
        self.free_page2(pgno, true)
    }

    fn free_page2(&mut self, pgno: Pgno, held: bool) -> Result<()> {
        let usable_u32 = self.pager.usable_size();
        let lock_pg = self.lock_byte_page();
        let auto_vac = self.is_auto_vacuum();
        if pgno <= 1 || pgno == lock_pg || (auto_vac && is_ptrmap_page(pgno, usable_u32, lock_pg)) {
            return Err(crate::corrupt_bkpt(format!(
                "cannot push page {pgno} onto freelist"
            )));
        }
        // "if( pMemPage ){ pPage = pMemPage; sqlite3PagerRef(pPage->pDbPage); }else{ pPage =
        // btreePageLookup(pBt, iPage); }"
        let mut have_page = if held {
            self.pin(pgno)?;
            true
        } else {
            self.pager.page_lookup(pgno)
        };
        let mut pin_trunk: Pgno = 0;
        let res = self.free_page2_body(pgno, &mut have_page, &mut pin_trunk);
        // freePage2 (btree.c:7029): pPage->isInit = 0
        self.init_pages.remove(pgno);
        self.pager.set_page_n_free(pgno, -1);
        // freepage_out: releasePage(pPage); releasePage(pTrunk);
        if have_page {
            self.unpin(pgno);
        }
        if pin_trunk != 0 {
            self.unpin(pin_trunk);
        }
        res
    }

    fn free_page2_body(
        &mut self,
        pgno: Pgno,
        have_page: &mut bool,
        pin_trunk: &mut Pgno,
    ) -> Result<()> {
        let usable = self.pager.usable_size() as usize;
        let auto_vac = self.is_auto_vacuum();
        // "Increment the free page count on pPage1": `sqlite3PagerWrite(pPage1->pDbPage)`;
        // `nFree = get4byte(&pPage1->aData[36])`.
        let n_free = {
            let hdr = self.pager.header_mut()?;
            let n_free = hdr.total_freelist_pages;
            hdr.total_freelist_pages = n_free.wrapping_add(1);
            n_free
        };
        // `BTS_SECURE_DELETE` (ON, not FAST): "always fully overwrite deleted information
        // with zeros".
        let zero = self.secure_delete == 1;
        if zero {
            if !*have_page {
                self.pin(pgno)?;
                *have_page = true;
            }
            self.pager.write_page(pgno)?.fill(0);
        }
        // "If the database supports auto-vacuum, write an entry in the pointer-map to
        // indicate that the page is free."
        if auto_vac {
            self.ptrmap_put(pgno, PtrmapType::FreePage, 0)?;
        }

        // "If the free-list is currently empty, or if the first trunk page in the free-list
        // is full, then this page will become a new free-list trunk page."
        let mut first_trunk: Pgno = 0;
        if n_free != 0 {
            first_trunk = self.pager.header().first_freelist_trunk_page;
            if first_trunk > self.pager.page_count() {
                return Err(crate::corrupt_bkpt(format!(
                    "free-list trunk {first_trunk} beyond the end of the database"
                )));
            }
            // btreeGetPage(pBt, iTrunk, &pTrunk, 0): page 0 is SQLITE_CORRUPT_BKPT.
            if first_trunk == 0 {
                return Err(crate::corrupt_bkpt("free-list trunk page 0".to_string()));
            }
            self.pin(first_trunk)?;
            *pin_trunk = first_trunk;
            let trunk_ro = self.pager.read_page_unchecked(first_trunk)?;
            let leaf_count =
                u32::from_be_bytes([trunk_ro[4], trunk_ro[5], trunk_ro[6], trunk_ro[7]]);
            if leaf_count > (usable / 4) as u32 - 2 {
                return Err(crate::corrupt_bkpt(format!(
                    "free-list trunk {first_trunk} has {leaf_count} leaves"
                )));
            }
            if leaf_count < (usable / 4) as u32 - 8 {
                let off = 8 + 4 * (leaf_count as usize);
                let new_count = leaf_count + 1;
                {
                    let w = self.pager.write_page(first_trunk)?;
                    w[4..8].copy_from_slice(&new_count.to_be_bytes());
                    w[off..off + 4].copy_from_slice(&pgno.to_be_bytes());
                }
                // `freePage2`: a page that becomes a free-list leaf is neither journalled nor
                // written — only its trunk changes — unless `secure_delete=ON`
                // (`BTS_SECURE_DELETE`; not `FAST`), which overwrites it with zeros. A write the
                // transaction already owed for the page is dropped (`sqlite3PagerDontWrite`) —
                // when the page is in the cache.
                if zero {
                    sqliters_types::dtrace!(
                        "TR|free|page|db={} pg={} o=leaf trunk={} zero=1",
                        u8::from(self.dtrace_persistent()),
                        pgno,
                        first_trunk
                    );
                } else {
                    sqliters_types::dtrace!(
                        "TR|free|page|db={} pg={} o=leaf trunk={} zero=0",
                        u8::from(self.dtrace_persistent()),
                        pgno,
                        first_trunk
                    );
                    if *have_page {
                        let _dropped = self.pager.dont_write(pgno) && !self.pager.use_wal();
                        if self.dtrace_persistent() {
                            sqliters_types::dtrace!(
                                "TR|free|dontwrite|pg={} o={}",
                                pgno,
                                if _dropped { "write-dropped" } else { "no-op" }
                            );
                        }
                    }
                }
                self.has_content_set(pgno);
                return Ok(());
            }
        }

        // Make `pgno` the new freelist trunk page pointing to `first_trunk` with 0 leaves.
        // `freePage2` rewrites only the 8-byte trunk header; the rest of the page keeps its
        // old content unless `secure_delete=ON` zeroed it.
        {
            if !*have_page {
                // btreeGetPage(pBt, iPage, &pPage, 0)
                self.pin(pgno)?;
                *have_page = true;
            }
            let w = self.pager.write_page(pgno)?;
            w[0..4].copy_from_slice(&first_trunk.to_be_bytes());
            w[4..8].copy_from_slice(&0u32.to_be_bytes());
            sqliters_types::dtrace!(
                "TR|free|page|db={} pg={} o=new-trunk next={} zero={}",
                u8::from(self.dtrace_persistent()),
                pgno,
                first_trunk,
                u8::from(zero)
            );
        }
        {
            let hdr = self.pager.header_mut()?;
            hdr.first_freelist_trunk_page = pgno;
        }
        Ok(())
    }

    fn read_parsed_page(&mut self, pgno: Pgno) -> Result<ParsedPage> {
        let usable = self.pager.usable_size();
        let raw = self.pager.read_page(pgno)?;
        ParsedPage::parse(pgno, usable, raw)
    }

    #[cfg(test)]
    fn write_parsed_page(&mut self, pgno: Pgno, page: &ParsedPage) -> Result<()> {
        let usable = self.pager.usable_size();
        {
            let raw = self.pager.write_page(pgno)?;
            page.write(pgno, usable, raw)?;
        }
        self.pager.set_page_n_free(pgno, -1);
        if self.is_auto_vacuum() {
            self.set_child_ptrmaps_for_parsed(pgno, page)?;
        }
        Ok(())
    }

    // ========================================================================
    // Tree Creation, Clearing, and Dropping
    // ========================================================================

    /// `zeroPage(pRoot, flags)` for a new root: only the 8-byte page header is written; the
    /// rest of the page keeps whatever it held (a page taken from the free list is not
    /// cleared) unless a secure-delete mode is on.
    fn zero_root_page(&mut self, pgno: Pgno, flags: u8) -> Result<()> {
        let usable = self.pager.usable_size() as usize;
        let secure = self.zero_freed_cells();
        let hdr = if pgno == 1 { 100 } else { 0 };
        let d = self.pager.write_page(pgno)?;
        balance::zero_page(d, hdr, flags, usable, secure);
        // zeroPage (btree.c:2330): pPage->nFree = usableSize - first
        let child_ptr = if flags & 0x08 != 0 { 0 } else { 4 };
        self.pager
            .set_page_n_free(pgno, (usable - (hdr + 8 + child_ptr)) as i32);
        Ok(())
    }

    fn create_root_page(&mut self, flags: u8) -> Result<Pgno> {
        if !self.is_auto_vacuum() {
            // `btreeCreateTable`: `allocateBtreePage(pBt, &pRoot, &pgnoRoot, 1, 0)`.
            let pgno = self.allocate_btree_page(AllocMode::Near(1))?;
            let r = self.zero_root_page(pgno, flags);
            // sqlite3PagerUnref(pRoot->pDbPage)
            self.unpin(pgno);
            r?;
            return Ok(pgno);
        }

        let usable = self.pager.usable_size();
        let lock_pg = self.lock_byte_page();
        let max_root = self.pager.header().largest_root_btree_page;
        if max_root > self.pager.page_count() {
            return Err(crate::corrupt_bkpt(format!(
                "largest_root_btree_page ({max_root}) exceeds page_count ({})",
                self.pager.page_count()
            )));
        }

        let mut pgno_root = max_root + 1;
        while pgno_root == lock_pg || is_ptrmap_page(pgno_root, usable, lock_pg) {
            pgno_root += 1;
        }

        let pgno_move = self.allocate_btree_page(AllocMode::Exact(pgno_root))?;
        // `pRoot`: the page object that `zeroPage` below makes the new root, and the reference
        // `btreeCreateTable` holds on it until the end.
        let mut held_root = pgno_move;
        if pgno_move != pgno_root {
            self.save_cursors_for_mutation(None, None)?;
            // releasePage(pPageMove)
            self.unpin(pgno_move);
            self.pin(pgno_root)?;
            let mut held = pgno_root;
            let r = (|| -> Result<()> {
                let (e_type, ptr_page) = self.ptrmap_get(pgno_root)?;
                if matches!(e_type, PtrmapType::RootPage | PtrmapType::FreePage) {
                    return Err(crate::corrupt_bkpt(format!(
                        "unexpected ptrmap type {e_type:?} at new root target {pgno_root}"
                    )));
                }
                self.relocate_page(&mut held, e_type, ptr_page, pgno_move, false)
            })();
            // releasePage(pRoot): the reference is on `held` (`pgnoMove` once moved)
            self.unpin(held);
            r?;
            // `btreeGetPage(pBt, pgnoRoot, &pRoot, 0)`: the page object went to `pgnoMove`
            // (`sqlite3PagerMovepage`), the root page is read from the file now.
            self.pin(pgno_root)?;
            held_root = pgno_root;
            if let Err(e) = self.pager.write_page(pgno_root) {
                self.unpin(held_root);
                return Err(e);
            }
        }

        let r = (|| -> Result<()> {
            self.ptrmap_put(pgno_root, PtrmapType::RootPage, 0)?;
            self.pager.header_mut()?.largest_root_btree_page = pgno_root;
            self.zero_root_page(pgno_root, flags)
        })();
        // sqlite3PagerUnref(pRoot->pDbPage)
        self.unpin(held_root);
        r?;
        Ok(pgno_root)
    }

    /// Creates a new empty Table B+Tree (`0x0d` root leaf) and returns its root `Pgno`.
    pub fn create_table(&mut self) -> Result<Pgno> {
        self.create_root_page(BtreePageType::TableLeaf as u8)
    }

    /// Creates a new empty Index B-Tree (`0x0a` root leaf) and returns its root `Pgno`.
    pub fn create_index(&mut self) -> Result<Pgno> {
        self.create_root_page(BtreePageType::IndexLeaf as u8)
    }

    /// Empties all entries and child/overflow pages of a B-tree rooted at `root_pgno`,
    /// preserving `root_pgno` itself as an empty leaf page (`OP_Clear`).
    pub fn clear_tree(&mut self, root_pgno: Pgno) -> Result<()> {
        self.clear_tree_counting(root_pgno).map(|_| ())
    }

    /// [`Self::clear_tree`] that also returns the number of entries the tree held
    /// (`sqlite3BtreeClearTable` with `pnChange`: the cells of the leaves of a table b-tree,
    /// every cell of an index b-tree), counted during the same walk.
    pub fn clear_tree_counting(&mut self, root_pgno: Pgno) -> Result<u64> {
        self.save_cursors_for_mutation(Some(root_pgno), None)?;
        let mut n_entries = 0u64;
        self.clear_database_page(root_pgno, false, 0, &mut n_entries)?;
        Ok(n_entries)
    }

    /// `clearDatabasePage` (`btree.c`): frees every page below `pgno` and every overflow chain,
    /// in C's order — for each cell its child subtree (the child page itself last), then the
    /// cell's overflow chain; then the right-most subtree — and finally either frees `pgno`
    /// (`free_page_flag`) or turns it into an empty leaf (`zeroPage`, which rewrites only the
    /// 8-byte page header unless a secure-delete mode zeroes the rest).
    fn clear_database_page(
        &mut self,
        pgno: Pgno,
        free_page_flag: bool,
        depth: u32,
        n_entries: &mut u64,
    ) -> Result<()> {
        // `getAndInitPage(pBt, pgno, &pPage, 0)` .. `cleardatabasepage_out: releasePage(pPage)`
        if pgno == 0 || pgno > self.pager.page_count() {
            return Err(crate::corrupt_bkpt(format!(
                "requested invalid page {pgno} (page_count = {})",
                self.pager.page_count()
            )));
        }
        self.pin(pgno)?;
        // `(pBt->openFlags & BTREE_SINGLE)==0 && sqlite3PagerPageRefcount(pPage->pDbPage) !=
        // (1 + (pgno==1))` (btree.c:10320): another cursor holds the page, so it cannot be
        // cleared. The callers run `saveAllCursors` first, as C does.
        if !self.single && self.pager.page_refcount(pgno) != 1 + i32::from(pgno == 1) {
            self.unpin(pgno);
            return Err(crate::corrupt_bkpt(format!("page {pgno} is referenced while its b-tree is cleared")));
        }
        let res = self.clear_database_page_pinned(pgno, free_page_flag, depth, n_entries);
        self.unpin(pgno);
        res
    }

    fn clear_database_page_pinned(
        &mut self,
        pgno: Pgno,
        free_page_flag: bool,
        depth: u32,
        n_entries: &mut u64,
    ) -> Result<()> {
        // C clearDatabasePage() (btree.c:10385) does not check db->u1.isInterrupted;
        // checking here caused OP_Destroy (DROP TABLE) to interrupt one opcode later
        // than C (interrupt-1.2 ran 21 iterations instead of 20).
        if depth > 64 {
            return Err(crate::corrupt_bkpt(format!(
                "b-tree deeper than 64 levels at page {pgno}"
            )));
        }
        let usable = self.pager.usable_size();
        // (left child, overflow chain: first page + number of pages) per cell, in cell order
        let mut work: Vec<(Pgno, Pgno, u32)> = Vec::new();
        let ovfl_page_size = usable.saturating_sub(4).max(1);
        let (ptype, right_child) = {
            let raw = self.pager.read_page(pgno)?;
            let (ptype, n_cell, right_child) = page::raw_page_header(pgno, usable, raw)?;
            let ovfl_pages = |total: u32, local: usize| -> u32 {
                (total - local as u32).div_ceil(ovfl_page_size)
            };
            match ptype {
                BtreePageType::TableLeaf => {
                    for i in 0..n_cell {
                        let c = page::read_table_leaf_cell(pgno, usable, raw, n_cell, i)?;
                        if let Some(ov) = c.overflow_page {
                            let n = ovfl_pages(c.total_payload_len, c.local_payload.len());
                            work.push((0, ov, n));
                        }
                    }
                }
                BtreePageType::IndexLeaf => {
                    for i in 0..n_cell {
                        let c = page::read_index_leaf_cell(pgno, usable, raw, n_cell, i)?;
                        if let Some(ov) = c.overflow_page {
                            let n = ovfl_pages(c.total_payload_len, c.local_payload.len());
                            work.push((0, ov, n));
                        }
                    }
                }
                BtreePageType::TableInterior => {
                    work.reserve(n_cell);
                    for i in 0..n_cell {
                        let (child, _) =
                            page::read_table_interior_cell(pgno, usable, raw, n_cell, i)?;
                        work.push((child, 0, 0));
                    }
                }
                BtreePageType::IndexInterior => {
                    work.reserve(n_cell);
                    for i in 0..n_cell {
                        let (child, c) =
                            page::read_index_interior_cell(pgno, usable, raw, n_cell, i)?;
                        let (ov, n) = match c.overflow_page {
                            Some(ov) => {
                                (ov, ovfl_pages(c.total_payload_len, c.local_payload.len()))
                            }
                            None => (0, 0),
                        };
                        work.push((child, ov, n));
                    }
                }
            }
            if ptype != BtreePageType::TableInterior {
                *n_entries += n_cell as u64;
            }
            (ptype, right_child)
        };
        let is_leaf = matches!(ptype, BtreePageType::TableLeaf | BtreePageType::IndexLeaf);
        for (child, ovfl, n_ovfl) in work {
            if child != 0 {
                self.clear_database_page(child, true, depth + 1, n_entries)?;
            }
            if ovfl != 0 {
                self.free_overflow_chain_n(ovfl, n_ovfl)?;
            }
        }
        if !is_leaf {
            self.clear_database_page(right_child, true, depth + 1, n_entries)?;
        }
        if free_page_flag {
            // freePage(pPage)
            return self.free_page_held(pgno);
        }
        // `zeroPage(pPage, flags | PTF_LEAF)`
        let leaf_flag = match ptype {
            BtreePageType::TableLeaf | BtreePageType::TableInterior => 0x0d,
            BtreePageType::IndexLeaf | BtreePageType::IndexInterior => 0x0a,
        };
        let secure = self.secure_delete != 0;
        let hdr = if pgno == 1 {
            sqliters_pager::DB_HEADER_SIZE
        } else {
            0
        };
        let usable_usize = usable as usize;
        let w = self.pager.write_page(pgno)?;
        if secure {
            w[hdr..usable_usize].fill(0);
        }
        w[hdr] = leaf_flag;
        w[hdr + 1..hdr + 5].fill(0);
        let content_start = if usable_usize == 65_536 {
            0u16
        } else {
            usable_usize as u16
        };
        w[hdr + 5..hdr + 7].copy_from_slice(&content_start.to_be_bytes());
        w[hdr + 7] = 0;
        // zeroPage (btree.c:2330): pPage->nFree = usableSize - first
        self.pager.set_page_n_free(pgno, (usable_usize - (hdr + 8)) as i32);
        Ok(())
    }

    /// The last page of an overflow chain in `clearCellOverflow`: "pOvfl =
    /// btreePageLookup(pBt, ovflPgno)" — the page is referenced only if the cache holds it —
    /// then `freePage2(pBt, pOvfl, ovflPgno)` and the caller's `sqlite3PagerUnref(pOvfl)`.
    /// `clearCellOverflow` (btree.c): "There is no reason any cursor should have an outstanding
    /// reference to an overflow page belonging to a cell that is being deleted/updated. So if
    /// there exists more than one reference to this page, then it must not really be an
    /// overflow page and the database must be corrupt."
    fn overflow_page_in_use(pgno: Pgno) -> SqliteError {
        crate::corrupt_bkpt(format!("overflow page {pgno} is referenced by a cursor"))
    }

    fn free_last_overflow_page(&mut self, pgno: Pgno) -> Result<()> {
        if self.pager.page_lookup(pgno) {
            if self.pager.page_refcount(pgno) != 1 {
                self.unpin(pgno);
                return Err(Self::overflow_page_in_use(pgno));
            }
            let r = self.free_page_held(pgno);
            self.unpin(pgno);
            r
        } else {
            self.free_page(pgno)
        }
    }

    /// `clearCellOverflow` (`btree.c`): frees the `n_ovfl` pages of the overflow chain starting
    /// at `first`. The next pointer is read from every page but the last, which is freed
    /// without being read.
    fn free_overflow_chain_n(&mut self, first: Pgno, n_ovfl: u32) -> Result<()> {
        let page_count = self.pager.page_count();
        let mut pgno = first;
        let mut remaining = n_ovfl;
        while remaining > 0 {
            remaining -= 1;
            if pgno < 2 || pgno > page_count {
                return Err(crate::corrupt_bkpt(format!(
                    "overflow page {pgno} out of range"
                )));
            }
            // `clearCellOverflow`: "if( nOvfl ) getOverflowPage(pBt, ovflPgno, &pOvfl, &iNext)" —
            // every page but the last is fetched (to read the next pointer) and freed while
            // referenced; the last one is looked up in the cache only (`btreePageLookup`).
            let next = if remaining > 0 {
                self.pin(pgno)?;
                if self.pager.page_refcount(pgno) != 1 {
                    self.unpin(pgno);
                    return Err(Self::overflow_page_in_use(pgno));
                }
                let raw = self.pager.read_page_unchecked(pgno)?;
                let n = u32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]);
                let r = self.free_page_held(pgno);
                self.unpin(pgno);
                r?;
                n
            } else {
                self.free_last_overflow_page(pgno)?;
                0
            };
            pgno = next;
        }
        Ok(())
    }

    /// Destroys a B-tree rooted at `root_pgno` (`root_pgno > 1`). In auto-vacuum mode, relocates
    /// `largest_root_btree_page` into `root_pgno` when `root_pgno < largest_root_btree_page`,
    /// returning `Some(RootPageMove { from, to })` so schema catalog entries can be updated
    /// (`sqlite3BtreeDropTable`, `btree.c:10234-10315`).
    pub fn drop_tree_relocating(&mut self, root_pgno: Pgno) -> Result<Option<RootPageMove>> {
        if root_pgno <= 1 {
            return Err(SqliteError::misuse("cannot drop sqlite_schema root page 1"));
        }
        self.save_cursors_for_mutation(Some(root_pgno), None)?;
        // `btreeDropTable`: `sqlite3BtreeClearTable` first (the root becomes an empty leaf),
        // then the root page itself is freed or, in auto-vacuum mode, filled with the last root.
        self.clear_database_page(root_pgno, false, 0, &mut 0)?;

        if !self.is_auto_vacuum() {
            // btreeDropTable: "rc = btreeGetPage(pBt, (Pgno)iTable, &pPage, 0); ...
            // freePage(pPage, &rc); releasePage(pPage);"
            self.pin(root_pgno)?;
            let r = self.free_page_held(root_pgno);
            self.unpin(root_pgno);
            r?;
            return Ok(None);
        }

        // `btreeGetPage(pBt, (Pgno)iTable, &pPage, 0)`
        self.pin(root_pgno)?;
        let max_root = self.pager.header().largest_root_btree_page;
        if root_pgno > max_root {
            self.unpin(root_pgno);
            return Err(crate::corrupt_bkpt(format!(
                "dropped root page {root_pgno} exceeds largest_root_btree_page ({max_root})"
            )));
        }

        let usable = self.pager.usable_size();
        let lock_pg = self.lock_byte_page();
        let mut new_max = max_root - 1;
        while new_max > 1 && (new_max == lock_pg || is_ptrmap_page(new_max, usable, lock_pg)) {
            new_max -= 1;
        }

        if root_pgno < max_root {
            // releasePage(pPage)
            self.unpin(root_pgno);
            self.save_cursors_for_mutation(Some(max_root), None)?;
            // `btreeGetPage(pBt, maxRootPgno, &pMove, 0)`, `relocatePage(.. pMove, ..)`,
            // `releasePage(pMove)`: the reference moves with the page to `iTable`.
            self.pin(max_root)?;
            let mut held = max_root;
            let r = self.relocate_page(&mut held, PtrmapType::RootPage, 0, root_pgno, false);
            self.unpin(held);
            r?;
            self.remap_open_cursor_roots(max_root, root_pgno);
            // `btreeGetPage(pBt, maxRootPgno, &pMove, 0)`: the page object went to `iTable`
            // (`sqlite3PagerMovepage`), the old number is read from the file; then
            // `sqlite3PagerWrite`, `freePage(pMove)`, `releasePage(pMove)`.
            self.pin(max_root)?;
            let r = self
                .pager
                .write_page(max_root)
                .map(|_| ())
                .and_then(|()| self.free_page_held(max_root));
            self.unpin(max_root);
            r?;
            self.pager.header_mut()?.largest_root_btree_page = new_max;
            Ok(Some(RootPageMove {
                from: max_root,
                to: root_pgno,
            }))
        } else {
            let r = self.free_page_held(root_pgno);
            self.unpin(root_pgno);
            r?;
            self.pager.header_mut()?.largest_root_btree_page = new_max;
            Ok(None)
        }
    }

    // ========================================================================
    // Table B+Tree Queries, Seeks, Inserts (with Splitting), and Deletes
    // ========================================================================

    /// Scans all `(rowid, payload_bytes)` entries of a Table B+Tree in ascending `rowid` order
    /// using C's [`BtCursor`](btcursor::BtCursor).
    pub fn scan_table(&mut self, root_pgno: Pgno) -> Result<Vec<(i64, Vec<u8>)>> {
        if self.pager.page_count() == 0 || root_pgno == 0 {
            return Ok(Vec::new());
        }
        let mut cur = self.bc_cursor(root_pgno, false, false)?;
        let res = (|| {
            let mut out = Vec::new();
            if self.bc_first(&mut cur)? {
                return Ok(out);
            }
            loop {
                self.check_interrupted()?;
                let rowid = self.bc_integer_key(&mut cur)?;
                let payload = self.read_bt_payload_interruptible(&mut cur)?;
                out.push((rowid, payload));
                if !self.bc_next(&mut cur)? {
                    break;
                }
            }
            Ok(out)
        })();
        self.bc_close_cursor(&mut cur);
        res
    }

    /// Point-lookup by `rowid` in O(log N) page reads (`sqlite3BtreeTableMoveto`).
    pub fn seek_table_rowid(&mut self, root_pgno: Pgno, rowid: i64) -> Result<Option<Vec<u8>>> {
        if self.pager.page_count() == 0 || root_pgno == 0 {
            return Ok(None);
        }
        self.check_interrupted()?;
        let mut cur = self.bc_cursor(root_pgno, false, false)?;
        let res = (|| {
            if self.bc_table_moveto(&mut cur, rowid, false)? != 0 {
                return Ok(None);
            }
            self.read_bt_payload_interruptible(&mut cur).map(Some)
        })();
        self.bc_close_cursor(&mut cur);
        res
    }

    /// Calls `f` with the whole record of `rowid` in the Table B+Tree rooted at `root_pgno`
    /// (`None` when there is no such row). A record that lies entirely on its leaf page is
    /// passed in place, without a copy; one with overflow pages is assembled first.
    pub fn with_table_row_payload<R>(
        &mut self,
        root_pgno: Pgno,
        rowid: i64,
        f: impl FnOnce(&[u8]) -> Result<R>,
    ) -> Result<Option<R>> {
        if self.pager.page_count() == 0 || root_pgno == 0 {
            return Ok(None);
        }
        // The seek of `blobSeekToRow()` (vdbeblob.c:54) and the read of `sqlite3_blob_read()`
        // are those of a cursor: `sqlite3BtreeTableMoveto()` (btree.c:5846) decides where the
        // row is, on a corrupt page too, and `sqlite3BtreePayload()` reads it.
        let mut cur = self.bc_cursor(root_pgno, false, false)?;
        let r = self.table_row_payload_with_cursor(&mut cur, rowid, f);
        self.bc_close_cursor(&mut cur);
        r
    }

    fn table_row_payload_with_cursor<R>(
        &mut self,
        cur: &mut crate::btcursor::BtCursor,
        rowid: i64,
        f: impl FnOnce(&[u8]) -> Result<R>,
    ) -> Result<Option<R>> {
        if self.bc_table_moveto(cur, rowid, false)? != 0 {
            return Ok(None);
        }
        let size = self.bc_payload_size(cur)?;
        {
            // (the usual case: the record is on the leaf page, passed in place)
            let local = self.bc_payload_fetch(cur)?;
            if local.len() == size as usize {
                return f(local).map(Some);
            }
        }
        // `accessPayload()` fails on a record longer than the file can hold
        if i64::from(size) > self.bc_max_record_size() {
            return Err(crate::corrupt_bkpt("table cell payload larger than the database"));
        }
        let (mut full, _guard) = sqliters_types::membudget::alloc_zeroed(
            size as usize,
            sqliters_types::membudget::Kind::Heap,
        )
        .map_err(|_| SqliteError::new(ErrorCode::NoMem, "out of memory"))?;
        self.bc_payload(cur, 0, &mut full)?;
        f(&full).map(Some)
    }

    /// Inserts or replaces `(rowid, payload)` in the Table B+Tree rooted at `root_pgno`
    /// (`sqlite3BtreeInsert` via [`BtCursor`](btcursor::BtCursor)).
    pub fn insert_table(&mut self, root_pgno: Pgno, rowid: i64, payload: &[u8]) -> Result<()> {
        record_length_check(payload.len())?;
        let mut cur = self.bc_cursor(root_pgno, true, false)?;
        let res = self.bc_insert(&mut cur, rowid, payload, 0, 0, None);
        self.bc_close_cursor(&mut cur);
        res
    }

    /// The statement that held the read transaction is finished: its cursors are closed
    /// (`sqlite3VdbeHalt` → `closeAllCursors`), then the read transaction ends if nothing else
    /// uses it (see `Pager::end_read_if_unused`).
    pub fn end_read_if_unused(&mut self) -> Result<()> {
        if self.pager.transaction_state() == TransactionState::Read {
            self.vc_close_all();
        }
        self.pager.end_read_if_unused()
    }

    /// Deletes `rowid` from the Table B+Tree rooted at `root_pgno` via [`BtCursor`](btcursor::BtCursor).
    /// Returns `true` if a row was deleted.
    pub fn delete_table(&mut self, root_pgno: Pgno, rowid: i64) -> Result<bool> {
        if self.pager.page_count() == 0 || root_pgno == 0 {
            return Ok(false);
        }
        let mut cur = self.bc_cursor(root_pgno, true, false)?;
        let res = (|| {
            if self.bc_table_moveto(&mut cur, rowid, false)? != 0 {
                return Ok(false);
            }
            self.bc_delete(&mut cur, 0)?;
            Ok(true)
        })();
        self.bc_close_cursor(&mut cur);
        res
    }

    /// Decision trace only: the `nFree*3 > usableSize*2` test of `sqlite3BtreeDelete` for the
    /// leaf a cell was just dropped from.
    #[inline(always)]
    #[allow(unused_variables, clippy::unused_self, unexpected_cfgs)]
    fn dtrace_delete_decision(&mut self, root_pgno: Pgno, leaf_pgno: Pgno) {
        #[cfg(sqliters_dtrace)]
        if self.dtrace_persistent() {
            let usable = self.pager.usable_size() as usize;
            if let Ok(raw) = self.pager.read_page(leaf_pgno)
                && let Ok((_, _, n_free)) = balance::page_state(raw, leaf_pgno, usable)
            {
                sqliters_types::dtrace!(
                    "TR|bal|del|root={} pg={} nfree={} usable={} o={}",
                    root_pgno,
                    leaf_pgno,
                    n_free,
                    usable,
                    if n_free as usize * 3 > usable * 2 {
                        "balance"
                    } else {
                        "no-balance"
                    }
                );
                // `balance()` on a root page without overflow cells stops at once; the delete
                // paths do not even call it. The (non-)decision is traced as C makes it.
                if leaf_pgno == root_pgno && n_free as usize * 3 > usable * 2 {
                    sqliters_types::dtrace!(
                        "TR|bal|step|ctx=del pg={} ovfl=0 nfree={} o=root-stop",
                        leaf_pgno,
                        n_free
                    );
                }
            }
        }
    }

    /// The leaf step of `sqlite3BtreeDelete` without shortcuts: `BTREE_CLEAR_CELL` (free the
    /// overflow chain of cell `idx` of leaf `pgno`) and `dropCell`. Returns whether the page is
    /// then more than two thirds free.
    fn delete_leaf_cell_general(&mut self, pgno: Pgno, idx: usize) -> Result<bool> {
        let usable = self.pager.usable_size() as usize;
        let secure = self.zero_freed_cells();
        let hdr = if pgno == 1 { 100 } else { 0 };
        let (kind, mut n_cell, mut n_free, off, info, ovfl) = {
            let (kind, n_cell, n_free) = self.page_state_cached(pgno, usable)?;
            let d = self.pager.read_page(pgno)?;
            if idx >= n_cell || !kind.leaf {
                return Err(crate::corrupt_bkpt("cell index out of range in delete"));
            }
            let p = hdr + 8 + 2 * idx;
            let off = usize::from(u16::from_be_bytes([d[p], d[p + 1]]));
            if off < hdr + 8 + 2 * n_cell {
                return Err(crate::corrupt_bkpt("cell inside the cell pointer array"));
            }
            let info = balance::parse_cell(&kind, usable as u32, d, off)?;
            let ovfl = if info.n_local == info.n_payload {
                0
            } else {
                if off + info.n_size > usable {
                    return Err(crate::corrupt_bkpt("cell extends past end of page"));
                }
                let o = off + info.n_size - 4;
                u32::from_be_bytes([d[o], d[o + 1], d[o + 2], d[o + 3]])
            };
            (kind, n_cell, n_free, off, info, ovfl)
        };
        let _ = off;
        // btree.c:10037 "rc = sqlite3PagerWrite(pPage->pDbPage);" comes before
        // "BTREE_CLEAR_CELL(rc, pPage, pCell, info);" (which frees the overflow pages)
        self.pager.write_page(pgno)?;
        if info.n_local != info.n_payload {
            let ovfl_page_size = usable as u32 - 4;
            let n_ovfl = (info.n_payload - info.n_local).div_ceil(ovfl_page_size);
            self.free_overflow_chain_n(ovfl, n_ovfl)?;
        }
        let d = self.pager.write_page(pgno)?;
        balance::drop_cell(
            d,
            hdr,
            kind.child_ptr,
            usable,
            &mut n_cell,
            &mut n_free,
            idx,
            info.n_size,
            secure,
        )?;
        self.pager.set_page_n_free(pgno, n_free);
        Ok(n_free as usize * 3 > usable * 2)
    }

    // ========================================================================
    // Index B-Tree Queries, Seeks, Inserts (with Splitting), and Deletes
    // ========================================================================

    /// Scans all serialized key records in an Index B-Tree in index sort order via
    /// [`BtCursor`](btcursor::BtCursor).
    pub fn scan_index(&mut self, root_pgno: Pgno) -> Result<Vec<Vec<u8>>> {
        if self.pager.page_count() == 0 || root_pgno == 0 {
            return Ok(Vec::new());
        }
        let mut cur = self.bc_cursor(root_pgno, false, true)?;
        let res = (|| {
            let mut out = Vec::new();
            if self.bc_first(&mut cur)? {
                return Ok(out);
            }
            loop {
                self.check_interrupted()?;
                out.push(self.read_bt_payload_interruptible(&mut cur)?);
                if !self.bc_next(&mut cur)? {
                    break;
                }
            }
            Ok(out)
        })();
        self.bc_close_cursor(&mut cur);
        res
    }

    fn insert_index_with_hints(
        &mut self,
        root_pgno: Pgno,
        record_bytes: &[u8],
        orders: &[KeySortOrder],
        hints: u8,
    ) -> Result<()> {
        record_length_check(record_bytes.len())?;
        let enc = self.encoding();
        let mut cur = self.bc_cursor(root_pgno, true, true)?;
        if hints != 0 {
            cur.hints = hints;
        }
        let mut cmp = RawKeyCompare::new(record_bytes, orders, enc);
        let res = self.bc_insert(&mut cur, 0, record_bytes, 0, 0, Some(&mut cmp));
        self.bc_close_cursor(&mut cur);
        res
    }

    /// Inserts a serialized index record (`[indexed_cols..., rowid]`) into an Index B-Tree
    /// (`sqlite3BtreeInsert` via [`BtCursor`](btcursor::BtCursor)).
    pub fn insert_index(
        &mut self,
        root_pgno: Pgno,
        record_bytes: &[u8],
        orders: &[KeySortOrder],
    ) -> Result<()> {
        self.insert_index_with_hints(root_pgno, record_bytes, orders, 0)
    }

    /// [`Self::insert_index`] through a cursor with the `BTREE_BULKLOAD` hint (C: an index
    /// cursor opened with `OPFLAG_BULKCSR`): when a page overflows, `balance_nonroot` leaves
    /// the left siblings packed instead of evening them out.
    pub fn insert_index_bulk(
        &mut self,
        root_pgno: Pgno,
        record_bytes: &[u8],
        orders: &[KeySortOrder],
    ) -> Result<()> {
        self.insert_index_with_hints(root_pgno, record_bytes, orders, btcursor::BTREE_BULKLOAD)
    }

    /// Deletes a matching serialized entry `record_bytes` from an Index B-Tree rooted at `root_pgno`
    /// via [`BtCursor`](btcursor::BtCursor).
    pub fn delete_index_raw(
        &mut self,
        root_pgno: Pgno,
        record_bytes: &[u8],
        orders: &[KeySortOrder],
    ) -> Result<bool> {
        if self.pager.page_count() == 0 || root_pgno == 0 {
            return Ok(false);
        }
        let enc = self.encoding();
        let mut cur = self.bc_cursor(root_pgno, true, true)?;
        let res = (|| {
            let mut cmp = RawKeyCompare::new(record_bytes, orders, enc);
            if self.bc_index_moveto(&mut cur, &mut cmp)? != 0 {
                return Ok(false);
            }
            self.bc_delete(&mut cur, 0)?;
            Ok(true)
        })();
        self.bc_close_cursor(&mut cur);
        res
    }

    /// Deletes a matching entry `key_vals` from an Index B-Tree rooted at `root_pgno`
    /// via [`BtCursor`](btcursor::BtCursor).
    pub fn delete_index(
        &mut self,
        root_pgno: Pgno,
        key_vals: &[Value],
        orders: &[KeySortOrder],
    ) -> Result<bool> {
        if self.pager.page_count() == 0 || root_pgno == 0 {
            return Ok(false);
        }
        let enc = self.encoding();
        let mut cur = self.bc_cursor(root_pgno, true, true)?;
        let res = (|| {
            let mut cmp = cursor::ValueKeyCompare::exact(key_vals, orders, enc);
            if self.bc_index_moveto(&mut cur, &mut cmp)? != 0 {
                return Ok(false);
            }
            self.bc_delete(&mut cur, 0)?;
            Ok(true)
        })();
        self.bc_close_cursor(&mut cur);
        res
    }

    /// The interior-cell branch of `sqlite3BtreeDelete`: `cur` points at an interior index page
    /// whose cell `i_cell_idx` is the entry to delete.
    ///
    /// The cursor moves to the largest entry below that cell (`sqlite3BtreePrevious`); the cell
    /// is dropped (its overflow chain freed); the leaf entry takes its place in the interior
    /// page — as an overflow cell when it does not fit — and is dropped from the leaf; then
    /// `balance()` runs on the leaf when that is more than two thirds free and, if the cursor
    /// is still below the interior page afterwards, on the interior page itself.
    #[inline(never)]
    fn delete_index_interior_cell(
        &mut self,
        cur: &mut balance::BalCursor,
        i_cell_idx: usize,
    ) -> Result<()> {
        let usable = self.pager.usable_size() as usize;
        let secure = self.zero_freed_cells();
        let root_pgno = cur.pg[0];
        let i_cell_depth = cur.i_page;
        let page = cur.page();
        let hdr = if page == 1 { 100 } else { 0 };
        let be2 = |d: &[u8], i: usize| usize::from(u16::from_be_bytes([d[i], d[i + 1]]));
        let be4 = |d: &[u8], i: usize| u32::from_be_bytes([d[i], d[i + 1], d[i + 2], d[i + 3]]);

        // The cell to delete and the child below it.
        let (pkind, mut p_ncell, mut p_nfree, info, cell_ovfl, mut child) = {
            let (pkind, p_ncell, p_nfree) = self.page_state_cached(page, usable)?;
            let d = self.pager.read_page(page)?;
            if pkind.leaf || pkind.int_key || p_ncell <= i_cell_idx {
                return Err(crate::corrupt_bkpt("interior index cell out of range"));
            }
            let off = be2(d, hdr + 12 + 2 * i_cell_idx);
            if off < hdr + 12 + 2 * p_ncell || off + 4 > usable {
                return Err(crate::corrupt_bkpt("cell inside the cell pointer array"));
            }
            let info = balance::parse_cell(&pkind, usable as u32, d, off)?;
            let cell_ovfl = if info.n_local == info.n_payload {
                0
            } else {
                if off + info.n_size > usable {
                    return Err(crate::corrupt_bkpt("cell extends past end of page"));
                }
                be4(d, off + info.n_size - 4)
            };
            (pkind, p_ncell, p_nfree, info, cell_ovfl, be4(d, off))
        };

        // sqlite3BtreePrevious(): the right-most leaf below the left child of the cell.
        self.bc_descend(cur, i_cell_idx, child)?;
        loop {
            if child < 2 || child > self.pager.page_count() {
                return Err(crate::corrupt_bkpt("child page number out of range"));
            }
            let d = self.pager.read_page(child)?;
            match peek_page_type(child, usable as u32, d)? {
                BtreePageType::IndexLeaf => break,
                BtreePageType::IndexInterior => {
                    let n = be2(d, 3);
                    let rc = be4(d, 8);
                    self.bc_descend(cur, n, rc)?;
                    child = rc;
                }
                _ => return Err(crate::corrupt_bkpt("expected index page")),
            }
        }
        let leaf = cur.page();

        // Make the page writable, free the overflow pages of the entry, drop the cell
        // (btree.c:10037: the page is written before the cell is cleared).
        self.pager.write_page(page)?;
        if info.n_local != info.n_payload {
            let ovfl_page_size = usable as u32 - 4;
            let n_ovfl = (info.n_payload - info.n_local).div_ceil(ovfl_page_size);
            self.free_overflow_chain_n(cell_ovfl, n_ovfl)?;
        }
        {
            let d = self.pager.write_page(page)?;
            balance::drop_cell(
                d,
                hdr,
                4,
                usable,
                &mut p_ncell,
                &mut p_nfree,
                i_cell_idx,
                info.n_size,
                secure,
            )?;
            self.pager.set_page_n_free(page, p_nfree);
        }

        // The last cell of the leaf replaces it.
        let (lkind, mut l_ncell, mut l_nfree) = self.page_state_cached(leaf, usable)?;
        if l_ncell == 0 {
            return Err(crate::corrupt_bkpt(
                "empty leaf below an interior index cell",
            ));
        }
        let n = cur.pg[i_cell_depth + 1];
        let mut cellbuf: Vec<u8> = Vec::new();
        let n_cell_sz = {
            let d = self.pager.read_page(leaf)?;
            let off = be2(d, 8 + 2 * (l_ncell - 1));
            if off < 4 || off + 4 > usable {
                return Err(crate::corrupt_bkpt("leaf cell offset out of range"));
            }
            let sz = balance::cell_size(&lkind, usable as u32, d, off);
            // sqlite3BtreeDelete (btree.c:10124; trunk 2f7172e): cell must not extend past usable page end.
            if off + sz > usable {
                return Err(crate::corrupt_bkpt("leaf cell extends past end of page"));
            }
            // `insertCell(pPage, iCellIdx, pCell-4, nCell+4-(pCell[0]==2), pTmp, n)`: a leaf
            // cell reported with the 4-byte minimum really has 3 bytes when its payload is 2.
            let ins = sz + 4 - usize::from(d[off] == 2);
            cellbuf.extend_from_slice(&[0, 0, 0, 0]);
            cellbuf.extend_from_slice(&d[off..off + ins - 4]);
            sz
        };
        self.pager.write_page(leaf)?;
        let mut ovfl = balance::OvflCells::default();
        let _fits = self.insert_cell(
            page,
            &pkind,
            &mut p_ncell,
            &mut p_nfree,
            &mut ovfl,
            i_cell_idx,
            &cellbuf,
            Some(n),
        )?;
        cur.set_ovfl(i_cell_depth, ovfl);
        {
            let last = l_ncell - 1;
            let d = self.pager.write_page(leaf)?;
            balance::drop_cell(
                d,
                0,
                0,
                usable,
                &mut l_ncell,
                &mut l_nfree,
                last,
                n_cell_sz,
                secure,
            )?;
            self.pager.set_page_n_free(leaf, l_nfree);
        }
        if self.dtrace_persistent() {
            sqliters_types::dtrace!(
                "TR|bal|delint|root={} pg={} idx={} leaf={} sz={} o={}",
                root_pgno,
                page,
                i_cell_idx,
                leaf,
                cellbuf.len(),
                if _fits { "fits" } else { "overflow" }
            );
        }
        self.dtrace_delete_decision(root_pgno, leaf);

        if l_nfree as usize * 3 > usable * 2 {
            self.balance(cur)?;
        }
        if cur.i_page > i_cell_depth {
            // "releasePageNotNull(pCur->pPage); pCur->iPage--; while( pCur->iPage>iCellDepth )
            // releasePage(pCur->apPage[pCur->iPage--]);"
            if cur.vc != usize::MAX {
                while self.vc_depth(cur.vc) > i_cell_depth + 1 {
                    self.vc_move_to_parent(cur.vc);
                }
            }
            cur.i_page = i_cell_depth;
            if self.dtrace_persistent() {
                sqliters_types::dtrace!(
                    "TR|bal|delup|root={} pg={} o=second-balance",
                    root_pgno,
                    page
                );
            }
            self.balance(cur)?;
        }
        Ok(())
    }
}

/// Coordinates a multi-database two-phase commit across `btrees` following `vdbeCommit`
/// (`sqlite/src/vdbeaux.c:2963-3185`).
///
/// Reuses [`create_super_journal_file`] when `main_db_path` is non-empty and more than one
/// durable rollback-journal participant is in [`TransactionState::Write`], running
/// [`Btree::commit_phase_one`] (including `auto_vacuum_commit` when enabled), unlinking the
/// super-journal with `sync_dir = true` as the atomic commit point, and executing benign
/// [`Btree::commit_phase_two`] cleanup (`cleanup_benign = true`) across all participants.
pub fn commit_btrees_two_phase(
    vfs: &dyn Vfs,
    main_db_path: Option<&Path>,
    enable_8_3: bool,
    btrees: &mut [&mut Btree],
    retain_reads: &[bool],
) -> Result<()> {
    let mut n_trans = 0usize;
    let mut need_xcommit = false;

    // (`sqlite3VdbeHalt`: `closeAllCursors` comes before `vdbeCommit`.)
    for bt in btrees.iter_mut() {
        bt.vc_close_all();
    }
    for bt in btrees.iter_mut() {
        if bt.transaction_state() == TransactionState::Write {
            need_xcommit = true;
            if bt.needs_super_journal_in_write_tx() {
                n_trans += 1;
            }
            bt.acquire_exclusive_lock()?;
        }
    }

    let main_db_str = main_db_path
        .and_then(Path::to_str)
        .filter(|s| !s.is_empty());

    let Some(main_str) = main_db_str.filter(|_| n_trans > 1) else {
        if need_xcommit {
            for bt in btrees.iter_mut() {
                if bt.transaction_state() == TransactionState::Write {
                    bt.commit_phase_one(None)?;
                }
            }
        }
        for (i, bt) in btrees.iter_mut().enumerate() {
            let retain = retain_reads.get(i).copied().unwrap_or(false);
            bt.commit_phase_two(retain, false)?;
        }
        return Ok(());
    };

    let participant_journals: Vec<PathBuf> = btrees
        .iter()
        .filter(|bt| bt.transaction_state() == TransactionState::Write)
        .filter_map(|bt| bt.journal_path().map(Path::to_path_buf))
        .collect();
    let participant_refs: Vec<&Path> = participant_journals.iter().map(PathBuf::as_path).collect();

    let (z_super, mut p_super) =
        create_super_journal_file(vfs, main_str, enable_8_3, &participant_refs)?;

    let mut phase_one_err: Option<SqliteError> = None;
    for bt in btrees.iter_mut() {
        if let Err(e) = bt.commit_phase_one(Some(&z_super)) {
            phase_one_err = Some(e);
            break;
        }
    }
    let close_res = p_super.close();
    if let Some(err) = phase_one_err {
        return Err(err);
    }
    close_res?;

    vfs.delete(Path::new(&z_super), true)?;

    // vdbeaux.c:3203-3212: "disable_simulated_io_errors(); ... sqlite3BtreeCommitPhaseTwo(pBt, 1);
    // ... enable_simulated_io_errors();"
    sqliters_pager::disable_simulated_io_errors();
    for (i, bt) in btrees.iter_mut().enumerate() {
        let retain = retain_reads.get(i).copied().unwrap_or(false);
        let _ = bt.commit_phase_two(retain, true);
    }
    sqliters_pager::enable_simulated_io_errors();

    Ok(())
}

/// Conveniences of the unit tests (`sqlite3BtreeCount`, `allocateBtreePage`, `sqlite3BtreeDropTable`).
#[cfg(test)]
impl BtShared {
    /// Allocates a page either by popping from the freelist or extending the database file.
    fn allocate_page(&mut self) -> Result<Pgno> {
        let pg = self.allocate_btree_page(AllocMode::Any)?;
        self.unpin(pg);
        Ok(pg)
    }

    /// `OP_Count` on the b-tree rooted at `root_pgno` (`sqlite3BtreeCount`).
    fn count_entries(&mut self, root_pgno: Pgno) -> Result<i64> {
        if root_pgno == 0 {
            return Err(crate::corrupt_bkpt("database disk image is malformed"));
        }
        if self.pager.page_count() == 0 {
            return Ok(0);
        }
        let mut cur = self.bc_cursor(root_pgno, false, false)?;
        let n = self.bc_count(&mut cur);
        self.bc_close_cursor(&mut cur);
        n
    }

    /// `OP_Destroy` of the b-tree rooted at `root_pgno`.
    fn drop_tree(&mut self, root_pgno: Pgno) -> Result<()> {
        self.drop_tree_relocating(root_pgno).map(|_| ())
    }

    /// Auto-vacuum pointer-map writes are always enabled; kept for the pointer-map tests.
    fn enable_autovacuum_storage(&mut self) {
        self.pager.set_autovacuum_ptrmap_ready(true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqliters_types::decode_record;
    use sqliters_types::encode_record;

    /// Index inserts must keep every entry, in index order, with a healthy tree — across leaf
    /// splits, parent splits, root growth, short (padded) cells, overflow cells and replaced
    /// (equal) keys.
    #[test]
    fn test_index_inserts_keep_order_and_integrity_across_splits() {
        fn next(state: &mut u64) -> u64 {
            *state ^= *state << 13;
            *state ^= *state >> 7;
            *state ^= *state << 17;
            *state
        }

        for (page_size, n_rows, mode) in [
            (512u32, 6_000i64, 0u8),
            (512, 3_000, 1),
            (1024, 6_000, 2),
            (4096, 20_000, 0),
            (4096, 6_000, 3),
        ] {
            let mut raw_bt = BtShared::open_in_memory().unwrap();
            raw_bt.pager_mut().set_page_size(page_size).unwrap();
            raw_bt.begin_write().unwrap();
            let raw_root = raw_bt.create_index().unwrap();
            let mut expected: Vec<Vec<u8>> = Vec::new();
            let enc = raw_bt.encoding();
            let orders = [KeySortOrder::default(), KeySortOrder::default()];
            let single = [KeySortOrder::default()];

            let mut seed = 0x9E37_79B9_7F4A_7C15u64 ^ u64::from(page_size) ^ u64::from(mode);
            for i in 1..=n_rows {
                let r = next(&mut seed);
                let (rec, ord): (Vec<u8>, &[KeySortOrder]) = match mode {
                    // Small `(bucket, rowid)` keys arriving in non-monotonic order.
                    0 => (
                        encode_record(&[Value::Integer((r % 25) as i64), Value::Integer(i)]),
                        &orders,
                    ),
                    // Variable-width text keys, some spilling onto overflow pages.
                    1 => {
                        let len = if r.is_multiple_of(23) {
                            700
                        } else {
                            (r % 40) as usize
                        };
                        let text: String = (0..len)
                            .map(|j| char::from(b'a' + ((r >> (j % 48)) % 26) as u8))
                            .collect();
                        (
                            encode_record(&[Value::Text(text), Value::Integer(i)]),
                            &orders,
                        )
                    }
                    // Single-column keys with many 2- and 3-byte (padded) cells and duplicates,
                    // which exercise the replace/equal fallbacks.
                    2 => (
                        encode_record(&[Value::Integer((r % 3_000) as i64)]),
                        &single,
                    ),
                    // Descending-ish arrival.
                    _ => (
                        encode_record(&[
                            Value::Integer(n_rows - i + (r % 7) as i64),
                            Value::Integer(i),
                        ]),
                        &orders,
                    ),
                };
                raw_bt.insert_index(raw_root, &rec, ord).unwrap();
                // An equal key replaces the entry.
                let cmp = |a: &Vec<u8>| {
                    compare_raw_records_with_encoding(a, &rec, Some(ord.len()), ord, enc).unwrap()
                };
                match expected.binary_search_by(cmp) {
                    Ok(pos) => expected[pos] = rec,
                    Err(pos) => expected.insert(pos, rec),
                }
            }

            let n_pages = raw_bt.pager().page_count();
            assert!(
                n_pages > 8,
                "expected a multi-level tree, got {n_pages} pages"
            );
            assert!(
                raw_bt.scan_index(raw_root).unwrap() == expected,
                "index content differs (page_size {page_size}, mode {mode})"
            );
            assert_eq!(
                raw_bt.integrity_check(&[1, raw_root]).unwrap(),
                Vec::<String>::new()
            );
        }
    }

    #[test]
    fn test_btree_multi_page_splits_overflows_deletes_and_integrity() {
        let mut bt = BtShared::open_in_memory().unwrap();
        // Use small 512-byte pages to stress multi-level splits and overflow chains aggressively!
        bt.pager_mut().set_page_size(512).unwrap();
        bt.begin_write().unwrap();

        let tbl_root = bt.create_table().unwrap();
        let idx_root = bt.create_index().unwrap();
        let orders = [KeySortOrder::default(), KeySortOrder::default()];

        // Insert 200 rows including >2KB overflow payloads
        for i in 1..=200i64 {
            let text = if i % 17 == 0 {
                "X".repeat(1500) // spans 3+ overflow pages on 512B pages!
            } else {
                format!("item-{i:04}")
            };
            let rec = encode_record(&[Value::Integer(i), Value::Text(text.clone())]);
            bt.insert_table(tbl_root, i, &rec).unwrap();

            let idx_rec = encode_record(&[Value::Text(text), Value::Integer(i)]);
            bt.insert_index(idx_root, &idx_rec, &orders).unwrap();
        }

        assert!(bt.pager().page_count() > 25);
        assert_eq!(
            bt.integrity_check(&[1, tbl_root, idx_root]).unwrap(),
            Vec::<String>::new()
        );

        // Seek every row & verify overflow reassembly
        for i in 1..=200i64 {
            let raw = bt.seek_table_rowid(tbl_root, i).unwrap().unwrap();
            let vals = decode_record(&raw).unwrap();
            assert_eq!(vals[0], Value::Integer(i));
            if i % 17 == 0 {
                assert_eq!(vals[1].as_str().unwrap().len(), 1500);
            }
        }

        // Point-seek via secondary index
        let cur = bt.open_index_cursor(idx_root, orders.to_vec(), false);
        let prefix = [Value::Text("item-0042".into())];
        let mut hits = Vec::new();
        if bt.cursor_seek_index_equal_first(cur, &prefix).unwrap() {
            loop {
                hits.push(decode_record(&bt.cursor_payload(cur).unwrap()).unwrap());
                if !bt.cursor_next_index_matching(cur, &prefix).unwrap() {
                    break;
                }
            }
        }
        bt.close_cursor(cur);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0][1], Value::Integer(42));

        // Delete 150 rows (including overflow rows) and verify zero leaked pages via integrity_check!
        for i in (1..=150i64).rev() {
            let text = if i % 17 == 0 {
                "X".repeat(1500)
            } else {
                format!("item-{i:04}")
            };
            assert!(bt.delete_table(tbl_root, i).unwrap());
            assert!(
                bt.delete_index(idx_root, &[Value::Text(text), Value::Integer(i)], &orders)
                    .unwrap()
            );
        }

        assert_eq!(
            bt.integrity_check(&[1, tbl_root, idx_root]).unwrap(),
            Vec::<String>::new()
        );
        assert_eq!(bt.scan_table(tbl_root).unwrap().len(), 50);
        bt.commit().unwrap();
    }

    /// Height of the subtree below `pgno` (a leaf is 1), or a description of the first
    /// structural defect: leaves at different depths, a non-root page without cells, an
    /// interior root without cells anywhere but on page 1.
    fn tree_height(bt: &mut BtShared, pgno: Pgno, is_root: bool) -> std::result::Result<u32, String> {
        let (n_cell, children) = match bt.read_parsed_page(pgno).map_err(|e| e.to_string())? {
            ParsedPage::TableLeaf { cells } => (cells.len(), Vec::new()),
            ParsedPage::IndexLeaf { cells } => (cells.len(), Vec::new()),
            ParsedPage::TableInterior { cells, right_child } => {
                let mut ch: Vec<Pgno> = cells.iter().map(|c| c.left_child).collect();
                ch.push(right_child);
                (cells.len(), ch)
            }
            ParsedPage::IndexInterior { cells, right_child } => {
                let mut ch: Vec<Pgno> = cells.iter().map(|c| c.left_child).collect();
                ch.push(right_child);
                (cells.len(), ch)
            }
        };
        if n_cell == 0 && !is_root {
            return Err(format!("non-root page {pgno} has no cells"));
        }
        if n_cell == 0 && !children.is_empty() && pgno != 1 {
            return Err(format!("interior root {pgno} has no cells"));
        }
        let mut height = 0u32;
        for (i, &child) in children.iter().enumerate() {
            let h = tree_height(bt, child, false)?;
            if i > 0 && h != height {
                return Err(format!(
                    "page {pgno}: child {i} (page {child}) has height {h}, its left neighbours {height}"
                ));
            }
            height = h;
        }
        Ok(height + 1)
    }

    /// Asserts that the tree is balanced and that the C-compatible integrity check agrees.
    fn assert_healthy(bt: &mut BtShared, roots: &[Pgno], what: &str) {
        for &root in &roots[1..] {
            if let Err(defect) = tree_height(bt, root, true) {
                panic!("{what}: tree {root} is malformed: {defect}");
            }
        }
        assert_eq!(
            bt.integrity_check(roots).unwrap(),
            Vec::<String>::new(),
            "{what}"
        );
    }

    /// A record-shaped payload of exactly `len >= 2` bytes (one BLOB column).
    fn blob_record(len: usize, fill: u8) -> Vec<u8> {
        let mut body = len - 2;
        loop {
            let rec = encode_record(&[Value::Blob(vec![fill; body])]);
            if rec.len() <= len {
                assert_eq!(rec.len(), len, "no record of {len} bytes");
                return rec;
            }
            body -= 1;
        }
    }

    /// Regression test for the unbalanced-tree defect: deleting the rows below a non-root
    /// interior page until it had a single child left used to free that page and hook the
    /// child directly into the grandparent, leaving its leaves one level above all others
    /// (`Child page depth differs` in C's integrity check, and later `SQLITE_CORRUPT` from
    /// our own insert path).
    #[test]
    fn test_delete_keeps_leaves_at_one_depth_when_interior_page_empties() {
        // Two 200-byte rows per 512-byte leaf, ~60 leaves per interior page.
        const N: i64 = 700;
        let orders: [&dyn Fn(i64) -> i64; 4] = [
            &|i| i + 1, // ascending
            &|i| N - i, // descending
            &|i| {
                if i % 2 == 0 {
                    N / 2 - i / 2
                } else {
                    N / 2 + 1 + i / 2
                }
            }, // middle out
            &|i| (i * 311) % N + 1, // scattered (311 is coprime to 700)
        ];
        for (which, order) in orders.iter().enumerate() {
            let mut bt = BtShared::open_in_memory().unwrap();
            bt.pager_mut().set_page_size(512).unwrap();
            bt.begin_write().unwrap();
            let root = bt.create_table().unwrap();
            for rowid in 1..=N {
                bt.insert_table(root, rowid, &blob_record(200, rowid as u8))
                    .unwrap();
            }
            assert_eq!(
                tree_height(&mut bt, root, true),
                Ok(3),
                "the scenario needs interior pages below the root"
            );
            assert_healthy(&mut bt, &[1, root], "after load");

            let mut left = N;
            for i in 0..N {
                let rowid = order(i);
                assert!(bt.delete_table(root, rowid).unwrap(), "rowid {rowid}");
                left -= 1;
                assert_healthy(
                    &mut bt,
                    &[1, root],
                    &format!("order {which}: after deleting rowid {rowid} ({left} rows left)"),
                );
                if i % 97 == 0 {
                    assert_eq!(bt.count_entries(root).unwrap(), left);
                }
            }
            assert_eq!(bt.scan_table(root).unwrap(), Vec::new());
            // The emptied tree is a single leaf again and can be refilled.
            assert_eq!(tree_height(&mut bt, root, true), Ok(1));
            for rowid in 1..=N {
                bt.insert_table(root, rowid, &blob_record(200, rowid as u8))
                    .unwrap();
            }
            assert_healthy(&mut bt, &[1, root], "after refill");
            bt.commit().unwrap();
        }
    }

    /// A rebalance at the interior level picks new dividers. With negative rowids (nine-byte
    /// varints) next to small positive ones the parent can grow while a row is *deleted*, and
    /// must then split like it does on insert.
    #[test]
    fn test_delete_rebalance_with_mixed_width_keys_keeps_tree_valid() {
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for page_size in [512u32, 1024] {
            let mut bt = BtShared::open_in_memory().unwrap();
            bt.pager_mut().set_page_size(page_size).unwrap();
            bt.begin_write().unwrap();
            let root = bt.create_table().unwrap();
            let big = (page_size - 60) as usize;
            let mut live: Vec<i64> = Vec::new();
            for round in 0..6 {
                // One row per leaf, keys of every varint width on both sides of zero.
                for _ in 0..1500 {
                    let r = next();
                    let magnitude = (r >> 8) % (1u64 << (7 * (1 + (r % 8) as u32)));
                    let rowid = if r & 0x80 == 0 {
                        magnitude as i64
                    } else {
                        -(magnitude as i64) - 1
                    };
                    bt.insert_table(root, rowid, &blob_record(big, r as u8))
                        .unwrap();
                    live.push(rowid);
                }
                live.sort_unstable();
                live.dedup();
                assert_healthy(&mut bt, &[1, root], "after inserts");
                // Remove long runs of neighbouring keys so that whole interior pages drain.
                let keep_every = 37 + round;
                let mut kept = Vec::new();
                for (pos, &rowid) in live.iter().enumerate() {
                    if pos % keep_every == 0 {
                        kept.push(rowid);
                        continue;
                    }
                    assert!(bt.delete_table(root, rowid).unwrap());
                    if pos % 5 == 0 {
                        assert_healthy(&mut bt, &[1, root], "during deletes");
                    }
                }
                live = kept;
                assert_healthy(&mut bt, &[1, root], "after deletes");
                let rows = bt.scan_table(root).unwrap();
                assert_eq!(rows.iter().map(|r| r.0).collect::<Vec<_>>(), live);
            }
            bt.commit().unwrap();
        }
    }

    /// A leaf page holding the single row `rowid`.
    fn one_row_leaf(bt: &mut BtShared, rowid: i64) -> Pgno {
        let pgno = bt.allocate_page().unwrap();
        let local_payload = encode_record(&[Value::Integer(rowid)]);
        bt.write_parsed_page(
            pgno,
            &ParsedPage::TableLeaf {
                cells: vec![TableLeafCell {
                    rowid,
                    total_payload_len: local_payload.len() as u32,
                    local_payload,
                    overflow_page: None,
                }],
            },
        )
        .unwrap();
        pgno
    }

    /// An interior page over the given children, with `keys[i]` as the divider after child `i`.
    fn interior_over(bt: &mut BtShared, children: &[Pgno], keys: &[i64]) -> Pgno {
        assert_eq!(children.len(), keys.len() + 1);
        let pgno = bt.allocate_page().unwrap();
        let page = ParsedPage::TableInterior {
            cells: keys
                .iter()
                .zip(children)
                .map(|(&key, &left_child)| TableInteriorCell { left_child, key })
                .collect(),
            right_child: *children.last().unwrap(),
        };
        assert!(page.fits_in_page(pgno, 512));
        bt.write_parsed_page(pgno, &page).unwrap();
        pgno
    }

    /// An interior page over one single-row leaf per rowid.
    fn interior_over_rows(bt: &mut BtShared, rowids: &[i64]) -> Pgno {
        let leaves: Vec<Pgno> = rowids.iter().map(|&r| one_row_leaf(bt, r)).collect();
        interior_over(bt, &leaves, &rowids[..rowids.len() - 1])
    }

    /// Deleting a row can make an interior page *grow*: when three interior siblings are
    /// rebalanced, the dividers that go back up are different keys, and a larger key can need a
    /// longer varint. Here the parent is full to the last byte, so the new divider does not fit:
    /// it becomes an overflow cell and `balance()` continues one level up, where
    /// `balance_nonroot` redistributes the parent with its sibling - during a DELETE. (Step 5b
    /// split the parent in two and gave the root a second divider; C does not allocate a page
    /// while the sibling has room.)
    #[test]
    fn test_delete_rebalance_that_overflows_the_parent_rebalances_it_with_its_sibling() {
        let mut bt = BtShared::open_in_memory().unwrap();
        bt.pager_mut().set_page_size(512).unwrap();
        bt.begin_write().unwrap();
        let root = bt.create_table().unwrap();

        // Three neighbours below `g1`: `s1` full of one-byte keys, `p` with two leaves, `s2`
        // full of two-byte keys. Their dividers in `g1` (72 and 120) are one-byte keys.
        let s1 = interior_over_rows(&mut bt, &(1..=72).collect::<Vec<i64>>());
        let p = interior_over_rows(&mut bt, &[100, 110]);
        let s2 = interior_over_rows(&mut bt, &(200..=262).collect::<Vec<i64>>());
        let mut children = vec![s1, p, s2];
        let mut dividers = vec![72i64, 120, 300];
        let mut n_rows = 72 + 2 + 63;
        // 53 more children behind two-byte dividers and 6 behind three-byte ones fill `g1`
        // to exactly 500 of its 500 bytes.
        for j in 0..53 {
            let base = 400 + 10 * j;
            children.push(interior_over_rows(&mut bt, &[base + 1, base + 2]));
            dividers.push(base + 5);
        }
        for j in 0..6 {
            let base = 20_000 + 10 * j;
            children.push(interior_over_rows(&mut bt, &[base + 1, base + 2]));
            dividers.push(base + 5);
        }
        children.push(interior_over_rows(&mut bt, &[30_001, 30_002]));
        n_rows += 2 * (53 + 6 + 1);
        let g1 = interior_over(&mut bt, &children, &dividers);
        let g1_page = bt.read_parsed_page(g1).unwrap();
        assert_eq!(g1_page.required_bytes(0), 512, "g1 must be exactly full");

        let g2_a = interior_over_rows(&mut bt, &[40_001, 40_002]);
        let g2_b = interior_over_rows(&mut bt, &[40_011, 40_012]);
        let g2 = interior_over(&mut bt, &[g2_a, g2_b], &[40_005]);
        n_rows += 4;
        bt.write_parsed_page(
            root,
            &ParsedPage::TableInterior {
                cells: vec![TableInteriorCell {
                    left_child: g1,
                    key: 30_010,
                }],
                right_child: g2,
            },
        )
        .unwrap();
        assert_eq!(tree_height(&mut bt, root, true), Ok(4));
        assert_healthy(&mut bt, &[1, root], "hand-built tree");
        assert_eq!(bt.count_entries(root).unwrap(), n_rows);

        // Emptying one leaf of `p` merges its two leaves and leaves `p` with a single child:
        // `s1`, `p` and `s2` are rebalanced into three pages again, one of the new dividers is
        // a two-byte key where a one-byte key stood, and `g1` no longer fits. `g1` and `g2`
        // are then rebalanced under the root, which keeps its single divider.
        let pages_before = bt.pager().page_count();
        let free_before = bt.pager().header().total_freelist_pages;
        assert!(bt.delete_table(root, 100).unwrap());
        assert_healthy(&mut bt, &[1, root], "after the delete");
        assert_eq!(tree_height(&mut bt, root, true), Ok(4));
        assert_eq!(bt.count_entries(root).unwrap(), n_rows - 1);
        let ParsedPage::TableInterior { cells, right_child } = bt.read_parsed_page(root).unwrap()
        else {
            panic!("root is no longer an interior page");
        };
        assert_eq!(cells.len(), 1, "g1 and g2 share the cells; no new page");
        assert_eq!((cells[0].left_child, right_child), (g1, g2));
        assert_ne!(cells[0].key, 30_010, "the divider between g1 and g2 moved");
        let ParsedPage::TableInterior {
            cells: g2_cells, ..
        } = bt.read_parsed_page(g2).unwrap()
        else {
            panic!("g2 is no longer an interior page");
        };
        assert!(
            g2_cells.len() > 1,
            "g2 took cells over from the overfull g1"
        );
        // The only page given up is the emptied leaf.
        assert_eq!(bt.pager().page_count(), pages_before);
        assert_eq!(bt.pager().header().total_freelist_pages, free_before + 1);
        let rowids: Vec<i64> = bt.scan_table(root).unwrap().iter().map(|r| r.0).collect();
        assert!(rowids.is_sorted());
        assert!(!rowids.contains(&100) && rowids.contains(&110) && rowids.contains(&72));
        bt.rollback().unwrap();
    }

    /// A root on page 1 may consist of nothing but a pointer to one child. When that child is
    /// an interior page that is left with a single child itself, `balance_nonroot` runs on it
    /// alone (the "virtual root" case) and copies it into page 1 (balance-shallower): the level
    /// disappears, for every leaf alike. As in C the root is then an interior page without
    /// cells over the one remaining leaf; `balance()` stops at the root. (Step 5b folded the
    /// leaf into page 1 as well.)
    #[test]
    fn test_delete_drops_a_level_below_a_single_child_root() {
        let mut bt = BtShared::open_in_memory().unwrap();
        bt.pager_mut().set_page_size(512).unwrap();
        bt.begin_write().unwrap();
        // Make sure page 1 exists as a table root before it is rewritten by hand.
        bt.insert_table(1, 1, &blob_record(40, 1)).unwrap();
        let child = interior_over_rows(&mut bt, &[1, 2]);
        bt.write_parsed_page(
            1,
            &ParsedPage::TableInterior {
                cells: Vec::new(),
                right_child: child,
            },
        )
        .unwrap();
        assert_eq!(tree_height(&mut bt, 1, true), Ok(3));
        assert_eq!(bt.integrity_check(&[1]).unwrap(), Vec::<String>::new());

        assert!(bt.delete_table(1, 1).unwrap());
        // The two leaves became one; the interior page between it and the root is gone.
        assert_eq!(tree_height(&mut bt, 1, true), Ok(2));
        assert_eq!(bt.integrity_check(&[1]).unwrap(), Vec::<String>::new());
        let ParsedPage::TableInterior { cells, right_child } = bt.read_parsed_page(1).unwrap()
        else {
            panic!("page 1 must still be an interior page");
        };
        assert!(cells.is_empty());
        assert_ne!(right_child, child);
        assert_eq!(bt.pager().header().total_freelist_pages, 2);
        let rows = bt.scan_table(1).unwrap();
        assert_eq!(rows.iter().map(|r| r.0).collect::<Vec<_>>(), [2]);

        // Emptying that leaf lets `balance_nonroot` copy it into the root: a leaf again.
        assert!(bt.delete_table(1, 2).unwrap());
        assert_eq!(tree_height(&mut bt, 1, true), Ok(1));
        assert_eq!(bt.integrity_check(&[1]).unwrap(), Vec::<String>::new());
        assert!(bt.scan_table(1).unwrap().is_empty());
        assert_eq!(bt.pager().header().total_freelist_pages, 3);
        bt.rollback().unwrap();
    }

    /// The balancer works on raw page bytes. Whatever a damaged page says - cell pointers,
    /// cell counts, freeblock chains, child pointers - a delete must end with a result or an
    /// error, never with a panic (and the transaction can be rolled back afterwards).
    #[test]
    fn test_delete_rebalance_on_damaged_pages_never_panics() {
        fn next(state: &mut u64) -> u64 {
            *state ^= *state << 13;
            *state ^= *state >> 7;
            *state ^= *state << 17;
            *state
        }
        let orders = [KeySortOrder::default(), KeySortOrder::default()];
        let mut errors = 0u32;
        for round in 0..400u64 {
            let mut seed = 0x9E37_79B9_7F4A_7C15u64 ^ (round * 0x0100_0000_01B3);
            let page_size = [512u32, 1024, 4096][(round % 3) as usize];
            let mut bt = BtShared::open_in_memory().unwrap();
            bt.pager_mut().set_page_size(page_size).unwrap();
            if round % 5 == 0 {
                bt.set_configured_auto_vacuum(AutoVacuumMode::Full);
            }
            bt.begin_write().unwrap();
            let tbl = bt.create_table().unwrap();
            let idx = bt.create_index().unwrap();
            let n_rows = 150 + (next(&mut seed) % 250) as i64;
            let key = |i: i64| -> Vec<u8> {
                let width = 4 + ((i as usize * 31) % (page_size as usize / 8));
                encode_record(&[Value::Text(format!("{i:0width$}")), Value::Integer(i)])
            };
            for i in 1..=n_rows {
                let len = 10 + (i as usize * 7919) % (page_size as usize / 3);
                let row = encode_record(&[Value::Blob(vec![i as u8; len])]);
                bt.insert_table(tbl, i, &row).unwrap();
                bt.insert_index(idx, &key(i), &orders).unwrap();
            }
            bt.commit().unwrap();

            bt.begin_write().unwrap();
            // Damage a few pages: header fields, cell pointers, or arbitrary bytes.
            let n_pages = bt.pager().page_count();
            for _ in 0..1 + next(&mut seed) % 3 {
                let pgno = 2 + (next(&mut seed) % u64::from(n_pages - 1)) as Pgno;
                if pgno == bt.lock_byte_page() {
                    continue;
                }
                let r = next(&mut seed);
                let page = bt.pager_mut().write_page(pgno).unwrap();
                let at = match r % 4 {
                    0 => (r >> 8) as usize % 12,
                    1 => 8 + (r >> 8) as usize % 64,
                    _ => (r >> 8) as usize % page.len(),
                };
                page[at] = match (r >> 40) % 3 {
                    0 => 0,
                    1 => 0xff,
                    _ => (r >> 48) as u8,
                };
            }
            for _ in 0..120 {
                let i = 1 + (next(&mut seed) % n_rows as u64) as i64;
                // Each call may succeed, report "not found" or fail with an error.
                errors += u32::from(bt.delete_table(tbl, i).is_err());
                errors += u32::from(bt.delete_index_raw(idx, &key(i), &orders).is_err());
            }
            bt.rollback().unwrap();
            // The rollback brings the undamaged tree back.
            assert_eq!(bt.count_entries(tbl).unwrap(), n_rows, "round {round}");
            assert_eq!(
                bt.integrity_check(&[1, tbl, idx]).unwrap(),
                Vec::<String>::new()
            );
        }
        assert!(errors > 0, "no damaged page was ever noticed");
    }

    /// The integrity check must flag a tree whose leaves are not all at the same depth, with
    /// the message C SQLite 3.54.1 prints for the same image.
    #[test]
    fn test_integrity_check_reports_child_page_depth_differs() {
        let mut bt = BtShared::open_in_memory().unwrap();
        bt.pager_mut().set_page_size(512).unwrap();
        bt.begin_write().unwrap();
        let root = bt.create_table().unwrap();
        let leaf = |range: std::ops::RangeInclusive<i64>| ParsedPage::TableLeaf {
            cells: range
                .map(|rowid| {
                    let local_payload = encode_record(&[Value::Integer(rowid)]);
                    TableLeafCell {
                        rowid,
                        total_payload_len: local_payload.len() as u32,
                        local_payload,
                        overflow_page: None,
                    }
                })
                .collect(),
        };
        // root -> [ leaf a | 10 | interior b -> [ leaf c | 20 | leaf d ] ]
        let a = bt.allocate_page().unwrap();
        let b = bt.allocate_page().unwrap();
        let c = bt.allocate_page().unwrap();
        let d = bt.allocate_page().unwrap();
        bt.write_parsed_page(a, &leaf(1..=10)).unwrap();
        bt.write_parsed_page(c, &leaf(11..=20)).unwrap();
        bt.write_parsed_page(d, &leaf(21..=30)).unwrap();
        bt.write_parsed_page(
            b,
            &ParsedPage::TableInterior {
                cells: vec![TableInteriorCell {
                    left_child: c,
                    key: 20,
                }],
                right_child: d,
            },
        )
        .unwrap();
        bt.write_parsed_page(
            root,
            &ParsedPage::TableInterior {
                cells: vec![TableInteriorCell {
                    left_child: a,
                    key: 10,
                }],
                right_child: b,
            },
        )
        .unwrap();

        assert!(tree_height(&mut bt, root, true).is_err());
        // Every row is still reachable; only the shape is wrong.
        assert_eq!(bt.count_entries(root).unwrap(), 30);
        assert_eq!(
            bt.integrity_check(&[1, root]).unwrap(),
            vec![format!(
                "Tree {root} page {root} cell 0: Child page depth differs"
            )]
        );
        let report = bt.integrity_check_report(&[1, root], false, 100).unwrap();
        assert_eq!(report.row_counts, vec![0, 30]);

        // Balanced again once `a` hangs below an interior page of its own.
        let a_parent = bt.allocate_page().unwrap();
        let a2 = bt.allocate_page().unwrap();
        bt.write_parsed_page(a, &leaf(1..=5)).unwrap();
        bt.write_parsed_page(a2, &leaf(6..=10)).unwrap();
        bt.write_parsed_page(
            a_parent,
            &ParsedPage::TableInterior {
                cells: vec![TableInteriorCell {
                    left_child: a,
                    key: 5,
                }],
                right_child: a2,
            },
        )
        .unwrap();
        bt.write_parsed_page(
            root,
            &ParsedPage::TableInterior {
                cells: vec![TableInteriorCell {
                    left_child: a_parent,
                    key: 10,
                }],
                right_child: b,
            },
        )
        .unwrap();
        assert_healthy(&mut bt, &[1, root], "rebalanced by hand");
        let report = bt.integrity_check_report(&[1, root], false, 100).unwrap();
        assert_eq!(report.unwalkable, [false, false]);

        // A well-formed but empty page below the root draws no b-tree level message (as in C),
        // yet no cursor of C SQLite enters it: the report marks the tree.
        bt.write_parsed_page(a, &ParsedPage::TableLeaf { cells: Vec::new() })
            .unwrap();
        let report = bt.integrity_check_report(&[1, root], false, 100).unwrap();
        assert_eq!(report.messages, Vec::<String>::new());
        assert_eq!(report.unwalkable, [false, true]);
        assert_eq!(report.row_counts, [0, 25]);
        bt.rollback().unwrap();
    }

    /// Mixed insert / update / delete workloads with overflow rows on small and default pages,
    /// with and without auto-vacuum, on a table tree and an index tree: after every batch all
    /// leaves are at one depth, the integrity check is clean and the content matches a model.
    #[test]
    fn test_random_workloads_keep_trees_balanced_and_intact() {
        use std::collections::BTreeMap;

        fn next(state: &mut u64) -> u64 {
            *state ^= *state << 13;
            *state ^= *state >> 7;
            *state ^= *state << 17;
            *state
        }
        fn row_len(r: u64, page_size: u32) -> usize {
            let p = page_size as usize;
            match r % 16 {
                0 => p * 3,                        // long overflow chain
                1 => p + 17,                       // one overflow page
                2 | 3 => p - 60,                   // one row per leaf
                4..=6 => p / 3,                    // two or three rows per leaf
                _ => 8 + ((r >> 8) % 40) as usize, // many rows per leaf
            }
        }

        let orders = [KeySortOrder::default(), KeySortOrder::default()];
        for (page_size, auto_vacuum, key_space, batches) in [
            (512u32, false, 3_000u64, 60u32),
            (512, true, 1_200, 40),
            (1024, false, 4_000, 50),
            (1024, true, 2_000, 30),
            (4096, false, 9_000, 40),
        ] {
            let mut bt = BtShared::open_in_memory().unwrap();
            bt.pager_mut().set_page_size(page_size).unwrap();
            if auto_vacuum {
                bt.set_configured_auto_vacuum(AutoVacuumMode::Full);
            }
            bt.begin_write().unwrap();
            let tbl = bt.create_table().unwrap();
            let idx = bt.create_index().unwrap();
            let roots = [1, tbl, idx];
            let mut seed = 0xA076_1D64_78BD_642Fu64 ^ u64::from(page_size) ^ u64::from(auto_vacuum);
            // rowid -> (payload length, fill byte); the index holds (text(rowid, len), rowid).
            let mut model: BTreeMap<i64, (usize, u8)> = BTreeMap::new();
            let idx_key = |rowid: i64, len: usize| {
                [
                    Value::Text(format!("{:05}-{}", rowid % 977, "k".repeat(len % 150))),
                    Value::Integer(rowid),
                ]
            };

            for batch in 0..batches {
                // Phases: grow, churn, drain almost everything, grow again, ...
                let delete_per_16 = match batch % 6 {
                    0 | 1 => 2,
                    2 | 3 => 8,
                    _ => 14,
                };
                let what =
                    format!("page_size {page_size}, auto_vacuum {auto_vacuum}, batch {batch}");
                for _ in 0..400 {
                    let r = next(&mut seed);
                    let rowid = ((r >> 20) % key_space) as i64 - (key_space / 8) as i64;
                    if (r >> 4) % 16 < delete_per_16 {
                        // Delete `rowid` or, if absent, its successor: runs of neighbours go.
                        let victim = model.range(rowid..).next().map(|(&k, &v)| (k, v));
                        if let Some((k, (len, _))) = victim {
                            assert!(bt.delete_table(tbl, k).unwrap(), "{what}");
                            assert!(
                                bt.delete_index(idx, &idx_key(k, len), &orders).unwrap(),
                                "{what}"
                            );
                            model.remove(&k);
                        } else {
                            assert!(!bt.delete_table(tbl, rowid).unwrap(), "{what}");
                        }
                    } else {
                        let len = row_len(next(&mut seed), page_size);
                        let fill = (r >> 12) as u8;
                        if let Some((old_len, _)) = model.insert(rowid, (len, fill)) {
                            assert!(
                                bt.delete_index(idx, &idx_key(rowid, old_len), &orders)
                                    .unwrap(),
                                "{what}"
                            );
                        }
                        bt.insert_table(tbl, rowid, &blob_record(len, fill))
                            .unwrap();
                        bt.insert_index(idx, &encode_record(&idx_key(rowid, len)), &orders)
                            .unwrap();
                    }
                }
                assert_healthy(&mut bt, &roots, &what);
                let report = bt.integrity_check_report(&roots, false, 100).unwrap();
                assert_eq!(
                    report.row_counts[1..],
                    [model.len() as i64, model.len() as i64],
                    "{what}"
                );
                if batch % 5 == 4 || batch + 1 == batches {
                    let rows = bt.scan_table(tbl).unwrap();
                    assert_eq!(rows.len(), model.len(), "{what}");
                    for ((rowid, payload), (&m_rowid, &(len, fill))) in rows.iter().zip(&model) {
                        assert_eq!(*rowid, m_rowid, "{what}");
                        assert!(*payload == blob_record(len, fill), "{what}: rowid {rowid}");
                    }
                    assert_eq!(bt.scan_index(idx).unwrap().len(), model.len(), "{what}");
                }
            }
            // Drain completely: both trees end as empty root leaves.
            let keys: Vec<(i64, usize)> = model.iter().map(|(&k, &(len, _))| (k, len)).collect();
            for (n, (k, len)) in keys.into_iter().enumerate() {
                assert!(bt.delete_table(tbl, k).unwrap());
                assert!(bt.delete_index(idx, &idx_key(k, len), &orders).unwrap());
                if n % 64 == 0 {
                    assert_healthy(&mut bt, &roots, "drain");
                }
            }
            assert_healthy(&mut bt, &roots, "drained");
            assert_eq!(tree_height(&mut bt, tbl, true), Ok(1));
            assert_eq!(tree_height(&mut bt, idx, true), Ok(1));
            bt.commit().unwrap();
        }
    }

    /// Index cells range from a few bytes to a quarter of a page. Splitting an overfull page at
    /// the middle cell *by count* could leave one half larger than a page and made the INSERT
    /// fail with "cells exceed usable B-tree page capacity".
    #[test]
    fn test_index_page_split_with_mixed_cell_sizes() {
        let orders = [KeySortOrder::default(), KeySortOrder::default()];
        // Root leaf: thirty small keys, then keys that are stored with (almost) the maximum
        // local payload and sort after them.
        let mut bt = BtShared::open_in_memory().unwrap();
        bt.begin_write().unwrap();
        let idx = bt.create_index().unwrap();
        let mut n = 0i64;
        for i in 0..30 {
            let rec = encode_record(&[Value::Text(format!("a{i:02}")), Value::Integer(i)]);
            bt.insert_index(idx, &rec, &orders).unwrap();
            n += 1;
        }
        for i in 0..6 {
            let rec = encode_record(&[
                Value::Text(format!("z{i}{}", "z".repeat(990))),
                Value::Integer(100 + i),
            ]);
            bt.insert_index(idx, &rec, &orders).unwrap();
            n += 1;
            assert_healthy(&mut bt, &[1, idx], "root leaf split");
        }
        assert_eq!(bt.scan_index(idx).unwrap().len() as i64, n);
        bt.commit().unwrap();

        // Interior root: a few dozen small dividers (one per leaf of small keys), then large
        // dividers to their right until the root itself has to split.
        let mut bt = BtShared::open_in_memory().unwrap();
        bt.begin_write().unwrap();
        let idx = bt.create_index().unwrap();
        for i in 0..8_000 {
            let rec = encode_record(&[Value::Text(format!("a{i:06}")), Value::Integer(i)]);
            bt.insert_index(idx, &rec, &orders).unwrap();
        }
        assert_eq!(tree_height(&mut bt, idx, true), Ok(2));
        for i in 0..60 {
            let rec = encode_record(&[
                Value::Text(format!("z{i:02}{}", "z".repeat(985))),
                Value::Integer(i),
            ]);
            bt.insert_index(idx, &rec, &orders).unwrap();
        }
        assert_healthy(&mut bt, &[1, idx], "interior root split");
        assert_eq!(tree_height(&mut bt, idx, true), Ok(3));
        assert_eq!(bt.scan_index(idx).unwrap().len(), 8_060);
        bt.commit().unwrap();

        // Random mixes on every page size, inserted in random key order so that leaf, interior
        // and root pages all split with small and large cells side by side.
        let mut seed = 0x2545_F491_4F6C_DD1Du64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for page_size in [512u32, 1024, 4096] {
            let mut bt = BtShared::open_in_memory().unwrap();
            bt.pager_mut().set_page_size(page_size).unwrap();
            bt.begin_write().unwrap();
            let idx = bt.create_index().unwrap();
            let mut keys = std::collections::BTreeSet::new();
            for round in 0..40 {
                for _ in 0..60 {
                    let r = next();
                    let len = match r % 8 {
                        0 | 1 => (page_size as usize) / 4 + (r >> 8) as usize % 40, // around max local
                        2 => page_size as usize,                                    // overflows
                        _ => (r >> 8) as usize % 12,
                    };
                    // Large keys sort after the small ones, so pages hold runs of each kind.
                    let key = format!(
                        "{}{:06}{}",
                        if len > 12 && round % 2 == 0 { 'z' } else { 'a' },
                        (r >> 24) % 1_000_000,
                        "k".repeat(len)
                    );
                    let rec = encode_record(&[Value::Text(key.clone()), Value::Integer(1)]);
                    bt.insert_index(idx, &rec, &orders).unwrap();
                    keys.insert(key);
                }
                assert_healthy(
                    &mut bt,
                    &[1, idx],
                    &format!("page_size {page_size}, round {round}"),
                );
            }
            let stored: Vec<String> = bt
                .scan_index(idx)
                .unwrap()
                .iter()
                .map(|rec| decode_record(rec).unwrap()[0].as_str().unwrap().to_owned())
                .collect();
            assert!(stored.iter().eq(keys.iter()), "page_size {page_size}");
            bt.commit().unwrap();
        }
    }
    /// `PRAGMA secure_delete` (`BTS_SECURE_DELETE` / `BTS_OVERWRITE`): with the mode off the
    /// payload of deleted and replaced cells stays readable in the page image; with `ON` (1) or
    /// `FAST` (2) no byte of it may survive anywhere in the database — cells freed inside a leaf
    /// (`freeSpace`), the last cell of a root leaf (`dropCell`), replaced cells of another size,
    /// index entries, overflow chains, cleared and dropped trees. The mode must not change the
    /// tree structure: the image differs from the mode-0 image only where that one keeps stale
    /// bytes.
    #[test]
    fn test_secure_delete_overwrites_deleted_content() {
        const MARK: &[u8] = b"DELME";
        fn count_marker(bt: &mut BtShared) -> usize {
            let n = bt.pager().page_count();
            let mut hits = 0;
            for pgno in 1..=n {
                let raw = bt.pager_mut().read_page(pgno).unwrap();
                hits += raw.windows(MARK.len()).filter(|w| *w == MARK).count();
            }
            hits
        }
        /// Markers outside the unallocated gap of b-tree pages (`rebuildPage` zeroes the gap
        /// under `secure_delete`, btree.c:7753, so no marker may survive in it either).
        fn count_marker_outside_gaps(bt: &mut BtShared) -> usize {
            let n = bt.pager().page_count();
            let mut hits = 0;
            for pgno in 1..=n {
                let raw = bt.pager_mut().read_page(pgno).unwrap();
                let hdr = if pgno == 1 { 100 } else { 0 };
                let gap = match raw[hdr] {
                    0x02 | 0x05 | 0x0a | 0x0d => {
                        let n_cell = usize::from(u16::from_be_bytes([raw[hdr + 3], raw[hdr + 4]]));
                        let child = if raw[hdr] & 0x08 == 0 { 4 } else { 0 };
                        let top = usize::from(u16::from_be_bytes([raw[hdr + 5], raw[hdr + 6]]));
                        (hdr + 8 + child + 2 * n_cell)..top
                    }
                    _ => 0..0,
                };
                hits += raw
                    .windows(MARK.len())
                    .enumerate()
                    .filter(|(i, w)| *w == MARK && !(gap.start <= *i && *i + MARK.len() <= gap.end))
                    .count();
            }
            hits
        }
        fn image(bt: &mut BtShared) -> Vec<Vec<u8>> {
            let n = bt.pager().page_count();
            (1..=n)
                .map(|pgno| bt.pager_mut().read_page(pgno).unwrap().to_vec())
                .collect()
        }
        let orders = [KeySortOrder::default(), KeySortOrder::default()];
        let text = |i: i64, doomed: bool| {
            format!(
                "{}-{i:05}-{}",
                if doomed { "DELME" } else { "KEEPME" },
                "p".repeat(10 + (i as usize * 7) % 50)
            )
        };

        let mut images: Vec<Vec<Vec<u8>>> = Vec::new();
        let mut residue = Vec::new();
        for mode in [0u8, 1, 2] {
            for page_size in [512u32, 4096] {
                let mut bt = BtShared::open_in_memory().unwrap();
                bt.pager_mut().set_page_size(page_size).unwrap();
                assert_eq!(
                    bt.secure_delete(None),
                    0,
                    "default is off, as in the C build"
                );
                assert_eq!(bt.secure_delete(Some(mode)), mode);
                bt.begin_write().unwrap();
                let tbl = bt.create_table().unwrap();
                let idx = bt.create_index().unwrap();
                let one = bt.create_table().unwrap();
                let one_idx = bt.create_index().unwrap();
                let big = bt.create_table().unwrap();
                let gone = bt.create_table().unwrap();
                let cleared = bt.create_table().unwrap();
                let n = 600i64;
                for i in 1..=n {
                    let doomed = i % 3 == 0;
                    let t = text(i, doomed);
                    bt.insert_table(tbl, i, &encode_record(&[Value::Text(t.clone())]))
                        .unwrap();
                    bt.insert_index(
                        idx,
                        &encode_record(&[Value::Text(t), Value::Integer(i)]),
                        &orders,
                    )
                    .unwrap();
                }
                // Root leaves that lose their only cell.
                bt.insert_table(one, 1, &encode_record(&[Value::Text(text(1, true))]))
                    .unwrap();
                bt.insert_index(
                    one_idx,
                    &encode_record(&[Value::Text(text(1, true)), Value::Integer(1)]),
                    &orders,
                )
                .unwrap();
                // Rows on overflow chains, and whole trees that are dropped / cleared.
                for i in 1..=8i64 {
                    let wide = "DELME".repeat(page_size as usize);
                    bt.insert_table(big, i, &encode_record(&[Value::Text(wide.clone())]))
                        .unwrap();
                    bt.insert_table(gone, i, &encode_record(&[Value::Text(wide.clone())]))
                        .unwrap();
                    bt.insert_table(cleared, i, &encode_record(&[Value::Text(wide)]))
                        .unwrap();
                }
                bt.commit().unwrap();
                assert!(count_marker(&mut bt) > 0);

                bt.begin_write().unwrap();
                for i in (3..=n).step_by(3) {
                    let t = text(i, true);
                    if i % 2 == 0 {
                        // Replace with a row of another size (shorter or longer).
                        let fresh = format!("KEEPME-{i}-{}", "q".repeat((i as usize * 11) % 90));
                        bt.insert_table(tbl, i, &encode_record(&[Value::Text(fresh)]))
                            .unwrap();
                    } else {
                        assert!(bt.delete_table(tbl, i).unwrap());
                    }
                    assert!(
                        bt.delete_index_raw(
                            idx,
                            &encode_record(&[Value::Text(t), Value::Integer(i)]),
                            &orders
                        )
                        .unwrap()
                    );
                }
                assert!(bt.delete_table(one, 1).unwrap());
                assert!(
                    bt.delete_index_raw(
                        one_idx,
                        &encode_record(&[Value::Text(text(1, true)), Value::Integer(1)]),
                        &orders
                    )
                    .unwrap()
                );
                for i in 1..=8i64 {
                    assert!(bt.delete_table(big, i).unwrap());
                }
                bt.drop_tree(gone).unwrap();
                bt.clear_tree(cleared).unwrap();
                bt.commit().unwrap();

                assert_eq!(
                    bt.integrity_check(&[1, tbl, idx, one, one_idx, big, cleared])
                        .unwrap(),
                    Vec::<String>::new()
                );
                assert_eq!(bt.scan_index(idx).unwrap().len(), 400);
                residue.push((
                    mode,
                    page_size,
                    count_marker(&mut bt),
                    count_marker_outside_gaps(&mut bt),
                ));
                images.push(image(&mut bt));
            }
        }
        let off_hits = |page_size: u32| {
            residue
                .iter()
                .find(|r| r.0 == 0 && r.1 == page_size)
                .map_or(0, |r| r.2)
        };
        for &(mode, page_size, hits, hits_outside_gaps) in &residue {
            match mode {
                0 => assert!(
                    hits > 0,
                    "mode 0, page {page_size}: deleted cells are expected to stay in place"
                ),
                // ON: everything freed is zeroed (`freeSpace`, `freePage2`, `zeroPage`, and the
                // gap of a rebuilt page, `rebuildPage`).
                1 => {
                    assert_eq!(
                        hits_outside_gaps, 0,
                        "mode {mode}, page {page_size}: deleted content left outside page gaps"
                    );
                    assert_eq!(hits, 0, "mode {mode}, page {page_size}: stale cell copies in a gap");
                    assert!(
                        hits * 20 < off_hits(page_size),
                        "mode {mode}, page {page_size}: {hits} markers (OFF leaves {})",
                        off_hits(page_size)
                    );
                }
                // FAST (`BTS_OVERWRITE`) zeroes what it frees inside a page it rewrites anyway,
                // but — exactly like C, whose `freePage2` tests `BTS_SECURE_DELETE` only — it does
                // not overwrite a page that goes to the free list.
                _ => assert!(
                    hits > 0 && hits < off_hits(page_size),
                    "mode {mode}, page {page_size}: {hits} markers (OFF leaves {})",
                    off_hits(page_size)
                ),
            }
        }
        // Same structure in every mode: a secure image only differs from the mode-0 image in
        // bytes it has zeroed.
        for secure in 2..images.len() {
            let plain = &images[secure % 2];
            assert_eq!(plain.len(), images[secure].len());
            for (pgno, (a, b)) in plain.iter().zip(&images[secure]).enumerate() {
                for (off, (x, y)) in a.iter().zip(b).enumerate() {
                    assert!(
                        x == y || *y == 0,
                        "image {secure}, page {}, offset {off}: {x:#x} vs {y:#x}",
                        pgno + 1
                    );
                }
            }
        }
    }
}

struct RawKeyCompare<'a> {
    search_rec: &'a [u8],
    orders: &'a [KeySortOrder],
    enc: TextEncoding,
    err: bool,
}

impl<'a> RawKeyCompare<'a> {
    fn new(search_rec: &'a [u8], orders: &'a [KeySortOrder], enc: TextEncoding) -> Self {
        Self { search_rec, orders, enc, err: false }
    }
}

impl btcursor::IdxKeyCompare for RawKeyCompare<'_> {
    fn compare(&mut self, cell_key: &[u8]) -> i32 {
        let max_fields = if self.orders.is_empty() {
            None
        } else {
            Some(self.orders.len())
        };
        match compare_raw_records_with_encoding(
            cell_key,
            self.search_rec,
            max_fields,
            self.orders,
            self.enc,
        ) {
            Ok(Ordering::Less) => -1,
            Ok(Ordering::Greater) => 1,
            Ok(Ordering::Equal) => 0,
            Err(_) => {
                self.err = true;
                0
            }
        }
    }

    fn has_error(&self) -> bool {
        self.err
    }

    fn clear_error(&mut self) {
        self.err = false;
    }
}

/// `OP_MakeRecord` / `OP_RowData`: a record longer than SQLITE_LIMIT_LENGTH is SQLITE_TOOBIG.
#[inline]
fn record_length_check(n: usize) -> Result<()> {
    if n > usize::try_from(sqliters_types::limits::current_length_limit()).unwrap_or(0) {
        return Err(sqliters_types::SqliteError::new(
            sqliters_types::ErrorCode::TooBig,
            "string or blob too big",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod shared_slot_tests {
    use super::*;

    /// btmutex.c:105-179: `sqlite3BtreeEnter` is recursive through `wantToLock`, the second
    /// handle waits until the first one leaves, and a private handle never needs either.
    #[test]
    fn enter_leave_follow_btmutex() {
        let slot = SharedSlot::new(BtShared::open_in_memory().unwrap());
        let mut a = Btree::attach(Arc::clone(&slot));
        let mut b = Btree::attach(Arc::clone(&slot));
        assert!(a.sharable() && !a.holds_mutex());
        a.enter();
        a.enter();
        assert!(a.holds_mutex());
        let _ = a.transaction_state();
        a.leave();
        assert!(a.holds_mutex(), "wantToLock still 1");
        let waiter = std::thread::spawn(move || {
            b.enter();
            let n = b.transaction_state();
            b.leave();
            n
        });
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(!waiter.is_finished(), "the mutex is held by the first handle");
        a.leave();
        assert!(!a.holds_mutex());
        waiter.join().unwrap();

        let mut private = Btree::open_in_memory().unwrap();
        assert!(!private.sharable() && private.holds_mutex());
        private.enter();
        let _ = private.transaction_state();
        private.leave();
    }

    /// btmutex.c:90-136 (`btreeLockCarefully`): entering a lower-`id` slot while holding a
    /// higher-`id` slot releases the higher-`id` slot, waits for the lower-`id` slot, and
    /// re-acquires the higher-`id` slot so opposite-order acquisition cannot AB-BA deadlock.
    #[test]
    fn enter_carefully_prevents_abba_deadlock() {
        let slot1 = SharedSlot::new(BtShared::open_in_memory().unwrap());
        let slot2 = SharedSlot::new(BtShared::open_in_memory().unwrap());
        assert!(slot1.id() < slot2.id());

        let barrier = Arc::new(std::sync::Barrier::new(2));
        let (s1_a, s2_a, b_a) = (Arc::clone(&slot1), Arc::clone(&slot2), Arc::clone(&barrier));
        let (s1_b, s2_b, b_b) = (Arc::clone(&slot1), Arc::clone(&slot2), Arc::clone(&barrier));

        // Thread A holds slot2 (higher id), then carefully enters slot1 (lower id).
        let ta = std::thread::spawn(move || {
            for _ in 0..50 {
                let mut h1 = Btree::attach(Arc::clone(&s1_a));
                let mut h2 = Btree::attach(Arc::clone(&s2_a));
                h2.enter();
                b_a.wait();
                h1.enter_carefully(&mut [&mut h2]);
                assert!(h1.holds_mutex() && h2.holds_mutex());
                h1.leave();
                h2.leave();
                b_a.wait();
            }
        });
        // Thread B holds slot1 (lower id), then carefully enters slot2 (higher id).
        let tb = std::thread::spawn(move || {
            for _ in 0..50 {
                let mut h1 = Btree::attach(Arc::clone(&s1_b));
                let mut h2 = Btree::attach(Arc::clone(&s2_b));
                h1.enter();
                b_b.wait();
                h2.enter_carefully(&mut [&mut h1]);
                assert!(h1.holds_mutex() && h2.holds_mutex());
                h2.leave();
                h1.leave();
                b_b.wait();
            }
        });
        ta.join().unwrap();
        tb.join().unwrap();
    }
}
