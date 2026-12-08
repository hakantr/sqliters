//! Online Backup Engine (`sqlite3_backup_init`, `sqlite3_backup_step`, `sqlite3_backup_finish`,
//! `sqlite3_backup_remaining`, `sqlite3_backup_pagecount` in `sqlite/src/backup.c`).
#![forbid(unsafe_code)]

use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError, Weak};

use sqliters_btree::BackupTracker;
use sqliters_pager::BackupSink;
use sqliters_pager::{JournalMode, TransactionState};
use sqliters_types::{DatabaseId, DatabaseKind, ErrorCode, Pgno, Result, SqliteError, extended};

use crate::{
    Connection, ConnectionShared, DbSlot, HandleId, HandleKind, PendingDrop, Schema,
    SchemaInstanceId,
};

/// Outcome of a single [`Backup::step`] invocation (`SQLITE_OK` vs `SQLITE_DONE`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackupStepResult {
    /// Additional pages remain to be copied (`SQLITE_OK`).
    More,
    /// All pages have been copied and committed to the destination database (`SQLITE_DONE`).
    Done,
}

impl BackupStepResult {
    /// Returns `true` if the backup has completed (`BackupStepResult::Done`).
    #[inline]
    pub fn is_done(&self) -> bool {
        matches!(self, Self::Done)
    }
}

/// The destination of a backup as the source pager sees it (`sqlite3_backup.pDestDb`/`pDest`):
/// `backupUpdate()` (backup.c:677-701) copies a page the source has just written into the
/// destination at once, `p->rc = rc` records its failure for the next step.
struct BackupLink {
    dst: Weak<ConnectionShared>,
    dst_instance_id: Mutex<SchemaInstanceId>,
    /// `p->rc` when `backupUpdate()` failed.
    error: Mutex<Option<SqliteError>>,
}

impl std::fmt::Debug for BackupLink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("BackupLink")
    }
}

impl BackupSink for BackupLink {
    fn update(&self, pgno: Pgno, data: &[u8]) {
        let Some(dst) = self.dst.upgrade() else { return };
        // "if( !isFatalError(p->rc) && iPage<p->iNext )" (the caller tests iPage<iNext)
        if self.error.lock().unwrap_or_else(PoisonError::into_inner).is_some() {
            return;
        }
        let instance_id = *self.dst_instance_id.lock().unwrap_or_else(PoisonError::into_inner);
        let result = dst.with_inner_for_backup_update(|inner| -> Result<()> {
            let Some(db_id) = inner.db_set.find_db_id_by_instance(instance_id) else {
                return Ok(());
            };
            let Some(bt) = inner.db_set.slot_mut(db_id).and_then(|slot| slot.btree.as_mut()) else {
                return Ok(());
            };
            if bt.transaction_state() != TransactionState::Write {
                return Ok(());
            }
            // backupOnePage(p, iPage, aData, 1)
            bt.pager_mut().backup_write_sequential_page(pgno, data.len() as u32, data)
        });
        if let Some(Err(error)) = result {
            *self.error.lock().unwrap_or_else(PoisonError::into_inner) = Some(error);
        }
    }
}

/// Online database backup handle (`sqlite3_backup*` in `sqlite/src/backup.c`).
///
/// Holds `Arc` references to the source and destination connection states without holding
/// connection locks between [`Backup::step`] calls.
///
/// [`Backup::init`], [`Backup::step`] and [`Backup::finish`] enter both connections
/// (`ConnectionShared::enter_dual`). Like the C functions, which wait for the two connection
/// mutexes, they wait while another thread is inside either connection instead of failing; the
/// two connections are always taken in the same global order, so backups running in opposite
/// directions between the same two connections cannot deadlock (they do in C). `SQLITE_BUSY`
/// from `step` therefore means what it means in C: a source write transaction or a file lock.
/// The one exception is a call made from inside a callback of some *other* connection while a
/// second thread is using one of the two: that call does not wait and fails with `SQLITE_BUSY`.
pub struct Backup {
    src: Arc<ConnectionShared>,
    src_instance_id: SchemaInstanceId,
    dst: Arc<ConnectionShared>,
    dst_instance_id: SchemaInstanceId,
    /// `p->zDestDb`: until the destination is locked, each step looks it up by this name
    /// (`findBtree`), so a database detached and attached again under it is the one used.
    dst_db_name: String,
    dst_handle_id: Option<HandleId>,
    tracker: Arc<Mutex<BackupTracker>>,
    link: Arc<BackupLink>,
    i_next: Pgno,
    has_started_copy: bool,
    dest_locked: bool,
    is_done: bool,
    fatal_error: Option<SqliteError>,
    /// `p->rc` when it is an error: the result of the most recent [`Backup::step`] that failed
    /// (including `SQLITE_BUSY` / `SQLITE_LOCKED`). [`Backup::finish`] returns it.
    last_step_error: Option<SqliteError>,
    /// The error `sqlite3_backup_step` itself records on the destination connection
    /// (`findBtree(p->pDestDb, p->pDestDb, ..)`: "unknown database %s", backup.c:104); the
    /// caller that owns the connection's error state takes it with [`Backup::take_dest_error`].
    dest_error: Option<SqliteError>,
    remaining: i32,
    pagecount: i32,
    last_src_page_size: u32,
    last_src_cc: u32,
    last_src_wal: Option<(u32, u32, u32)>,
}

impl std::fmt::Debug for Backup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Backup")
            .field("src_conn_id", &self.src.conn_id)
            .field("src_instance_id", &self.src_instance_id)
            .field("dst_conn_id", &self.dst.conn_id)
            .field("dst_instance_id", &self.dst_instance_id)
            .field("i_next", &self.i_next)
            .field("remaining", &self.remaining)
            .field("pagecount", &self.pagecount)
            .field("is_done", &self.is_done)
            .finish()
    }
}

fn paths_refer_to_same_file(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    if let (Ok(ca), Ok(cb)) = (std::fs::canonicalize(a), std::fs::canonicalize(b))
        && ca == cb
    {
        return true;
    }
    false
}

impl Backup {
    /// Initializes an online backup from `(src, src_db)` into `(dst, dst_db)`
    /// (`sqlite3_backup_init` in `sqlite/src/backup.c:141-221`).
    pub fn init(src: &Connection, src_db: &str, dst: &Connection, dst_db: &str) -> Result<Self> {
        let src_shared = Arc::clone(src.shared());
        let dst_shared = Arc::clone(dst.shared());

        if src_shared.conn_id == dst_shared.conn_id {
            return Err(SqliteError::new(
                ErrorCode::Error,
                "source and destination must be distinct",
            ));
        }

        let (src_instance_id, dst_instance_id, dst_handle_id, tracker, link) = {
            let mut session = ConnectionShared::enter_dual(&src_shared, &dst_shared)?;
            let (src_inner, dst_inner) = session.src_and_dst_mut();
            src_inner.ensure_usable()?;
            dst_inner.ensure_usable()?;

            let Some(src_db_id) = src_inner.db_set.find_db_id(src_db) else {
                return Err(SqliteError::new(
                    ErrorCode::Error,
                    format!("unknown database {src_db}"),
                ));
            };
            let Some(dst_db_id) = dst_inner.db_set.find_db_id(dst_db) else {
                return Err(SqliteError::new(
                    ErrorCode::Error,
                    format!("unknown database {dst_db}"),
                ));
            };

            if src_db_id == DatabaseId::TEMP && !src_inner.db_set.is_temp_open() {
                let enc = src_inner.effective_encoding();
                let ws = src_inner.writable_schema;
                src_inner.db_set.ensure_temp_open(enc, ws)?;
            }
            if dst_db_id == DatabaseId::TEMP && !dst_inner.db_set.is_temp_open() {
                let enc = dst_inner.effective_encoding();
                let ws = dst_inner.writable_schema;
                dst_inner.db_set.ensure_temp_open(enc, ws)?;
            }

            let src_slot = src_inner.db_set.slot(src_db_id).ok_or_else(|| {
                SqliteError::new(ErrorCode::Error, format!("unknown database {src_db}"))
            })?;
            let dst_slot = dst_inner.db_set.slot(dst_db_id).ok_or_else(|| {
                SqliteError::new(ErrorCode::Error, format!("unknown database {dst_db}"))
            })?;

            let src_bt = src_slot
                .btree
                .as_ref()
                .ok_or_else(|| SqliteError::misuse("source database slot closed"))?;
            let dst_bt = dst_slot
                .btree
                .as_ref()
                .ok_or_else(|| SqliteError::misuse("destination database slot closed"))?;

            // (A read-only destination is accepted here, as in C: the first step fails with
            // `SQLITE_READONLY` when it tries to start the destination's write transaction.)

            // Reject if both `src_db` and `dst_db` resolve to the same physical on-disk file.
            if src_bt.pager().db_kind() == DatabaseKind::NamedDisk
                && dst_bt.pager().db_kind() == DatabaseKind::NamedDisk
                && let (Some(sp), Some(dp)) = (src_bt.pager().db_path(), dst_bt.pager().db_path())
            {
                let same_vfs = src_bt.pager().vfs().name() == dst_bt.pager().vfs().name();
                if same_vfs {
                    let full_s = src_bt
                        .pager()
                        .vfs()
                        .full_pathname(sp)
                        .unwrap_or_else(|_| sp.to_path_buf());
                    let full_d = dst_bt
                        .pager()
                        .vfs()
                        .full_pathname(dp)
                        .unwrap_or_else(|_| dp.to_path_buf());
                    if paths_refer_to_same_file(&full_s, &full_d) {
                        return Err(SqliteError::new(
                            ErrorCode::Error,
                            "source and destination must be distinct",
                        ));
                    }
                }
            }

            // `checkReadTransaction(pDestDb, pDest)` in `sqlite/src/backup.c:125-131`:
            // Reject if destination database already has an open transaction or active lease.
            let dst_instance_id = dst_slot.schema_instance_id;
            // (Another backup object that targets the same destination but has not started
            // its transaction yet does not make the destination "in use": C only looks at the
            // transaction state of the destination b-tree.)
            if dst_bt.transaction_state() != TransactionState::Open
                || dst_inner
                    .activity
                    .has_active_tx_on_instance(dst_instance_id)
            {
                return Err(SqliteError::new(
                    ErrorCode::Error,
                    "destination database is in use",
                ));
            }

            let src_instance_id = src_slot.schema_instance_id;
            let link = Arc::new(BackupLink {
                dst: Arc::downgrade(&dst_shared),
                dst_instance_id: Mutex::new(dst_instance_id),
                error: Mutex::new(None),
            });
            let tracker = Arc::new(Mutex::new(BackupTracker {
                sink: Some(link.clone()),
                ..BackupTracker::default()
            }));

            let src_slot_mut = src_inner.db_set.slot_mut(src_db_id).unwrap();
            src_slot_mut.active_backups += 1;
            src_slot_mut.attach_backup_tracker(Arc::clone(&tracker));

            // (only the source b-tree counts the backup, `p->pSrc->nBackup++`)
            let dst_handle_id = dst_inner.register_handle(HandleKind::BackupDestination);
            (src_instance_id, dst_instance_id, dst_handle_id, tracker, link)
        };

        Ok(Self {
            src: src_shared,
            src_instance_id,
            dst: dst_shared,
            dst_instance_id,
            dst_db_name: dst_db.to_owned(),
            dst_handle_id: Some(dst_handle_id),
            tracker,
            link,
            i_next: 1,
            has_started_copy: false,
            dest_locked: false,
            is_done: false,
            fatal_error: None,
            last_step_error: None,
            dest_error: None,
            // `sqlite3_backup_remaining()` / `sqlite3_backup_pagecount()` report 0 until the first
            // step has counted the source pages (the C object is zero-initialised).
            remaining: 0,
            pagecount: 0,
            last_src_page_size: 0,
            last_src_cc: 0,
            last_src_wal: None,
        })
    }

    /// Returns the number of pages remaining to be backed up as of the most recent [`Self::step`]
    /// (`sqlite3_backup_remaining`).
    #[inline]
    /// The error the last [`Backup::step`] recorded on the destination connection (see
    /// `dest_error`); `sqlite3_backup_step` touches it in no other case.
    pub fn take_dest_error(&mut self) -> Option<SqliteError> {
        self.dest_error.take()
    }

    pub fn remaining(&self) -> i32 {
        self.remaining
    }

    /// Returns the total number of source pages as of the most recent [`Self::step`]
    /// (`sqlite3_backup_pagecount`).
    #[inline]
    pub fn pagecount(&self) -> i32 {
        self.pagecount
    }

    /// Copies up to `n_pages` pages (or all remaining pages when `n_pages < 0`) from the source
    /// database to the destination database (`sqlite3_backup_step` in `sqlite/src/backup.c:325-593`).
    pub fn step(&mut self, n_pages: i32) -> Result<BackupStepResult> {
        if self.is_done {
            return Ok(BackupStepResult::Done);
        }
        // `rc = p->rc` (backup.c:339): a failed `backupUpdate()` is the result of this step
        if let Some(error) = self.link.error.lock().unwrap_or_else(PoisonError::into_inner).take() {
            self.last_step_error = Some(error.clone());
            self.fatal_error = Some(error);
        }
        if let Some(ref err) = self.fatal_error {
            return Err(err.clone());
        }
        let step_result = self.step_impl(n_pages);
        // `p->rc = rc;`: every error but SQLITE_BUSY / SQLITE_LOCKED is final for the backup,
        // and whatever the step returned is what `finish()` reports.
        match step_result {
            Err(ref err) => {
                if err.code != ErrorCode::Busy && err.code != ErrorCode::Locked {
                    self.fatal_error = Some(err.clone());
                }
                self.last_step_error = Some(err.clone());
            }
            Ok(_) => self.last_step_error = None,
        }
        step_result
    }

    fn step_impl(&mut self, n_pages: i32) -> Result<BackupStepResult> {
        let mut session = ConnectionShared::enter_dual(&self.src, &self.dst)?;
        let (src_inner, dst_inner) = session.src_and_dst_mut();
        src_inner.ensure_usable()?;
        dst_inner.ensure_usable()?;

        let Some(src_db_id) = src_inner
            .db_set
            .find_db_id_by_instance(self.src_instance_id)
        else {
            return Err(SqliteError::new(
                ErrorCode::Error,
                "source database is no longer attached",
            ));
        };
        // "if( (pDest = p->pDest)==0 ){ pDest = findBtree(p->pDestDb, p->pDestDb, p->zDestDb); }"
        let dst_db_id = if self.dest_locked {
            dst_inner.db_set.find_db_id_by_instance(self.dst_instance_id)
        } else {
            let found = dst_inner.db_set.find_db_id(&self.dst_db_name);
            if let Some(id) = found
                && let Some(slot) = dst_inner.db_set.slot(id)
            {
                self.dst_instance_id = slot.schema_instance_id;
                *self.link.dst_instance_id.lock().unwrap_or_else(PoisonError::into_inner) = slot.schema_instance_id;
            }
            found
        };
        let Some(dst_db_id) = dst_db_id else {
            // sqlite3ErrorWithMsg(pErrorDb, SQLITE_ERROR, "unknown database %s", zDb)
            let error = SqliteError::new(ErrorCode::Error, format!("unknown database {}", self.dst_db_name));
            self.dest_error = Some(error.clone());
            return Err(error);
        };

        // 1. Reject if `src` is currently in an uncommitted write transaction on `src_slot`.
        let src_has_writer_lease = src_inner
            .activity
            .has_active_writer_on_instance(self.src_instance_id);
        {
            let src_bt = src_inner
                .db_set
                .slot(src_db_id)
                .and_then(|s| s.btree.as_ref())
                .ok_or_else(|| SqliteError::misuse("source database slot closed"))?;
            if src_bt.transaction_state() == TransactionState::Write || src_has_writer_lease {
                return Err(SqliteError::new(
                    ErrorCode::Busy,
                    "source database is in a write transaction",
                ));
            }
        }

        // 2. Source read-transaction ownership (`bCloseTrans` in `sqlite/src/backup.c:347, 363-366, 575-580`):
        // If `src_slot` already has an open `Read` transaction, borrow it and preserve it at the end of `step()`.
        // If `src_slot` is in `TransactionState::Open`, open a read transaction now and close it before `step()` exits!
        let mut b_close_trans = false;
        {
            let src_slot = src_inner.db_set.slot_mut(src_db_id).unwrap();
            let src_bt = src_slot.btree.as_mut().unwrap();
            if src_bt.transaction_state() == TransactionState::Open {
                src_bt.begin_read()?;
                b_close_trans = true;
            }
        }

        let step_result = (|| -> Result<BackupStepResult> {
            let src_ps = src_inner
                .db_set
                .slot(src_db_id)
                .unwrap()
                .btree
                .as_ref()
                .unwrap()
                .pager()
                .page_size();

            // 3. Lock the destination database in a write transaction on first `step()`.
            if !self.dest_locked {
                let hid = self
                    .dst_handle_id
                    .ok_or_else(|| SqliteError::misuse("backup handle already finished"))?;
                if dst_inner
                    .activity
                    .has_active_tx_on_instance(self.dst_instance_id)
                {
                    return Err(SqliteError::new(
                        ErrorCode::Busy,
                        "destination database is busy",
                    ));
                }
                let dst_readonly = self.dst.is_readonly;
                let dst_slot = dst_inner.db_set.slot_mut(dst_db_id).unwrap();
                let dst_bt = dst_slot.btree.as_mut().unwrap();
                if dst_bt.transaction_state() != TransactionState::Open {
                    return Err(SqliteError::new(
                        ErrorCode::Busy,
                        "destination database is busy",
                    ));
                }
                // `sqlite3BtreeBeginTrans(pDest, 2, ..)` on a read-only b-tree: SQLITE_READONLY.
                if dst_readonly || dst_bt.pager().is_readonly() {
                    return Err(SqliteError::new(
                        ErrorCode::ReadOnly,
                        "attempt to write a readonly database",
                    ));
                }
                if !dst_bt.pager().is_page_size_fixed()
                    && dst_bt.pager().page_count() == 0
                    && !dst_bt.pager().is_wal_mode()
                {
                    let _ = dst_bt.pager_mut().set_page_size(src_ps);
                }
                // `sqlite3BtreeBeginTrans(p->pDest, 2, ..)` (`backup.c:391-396`): wrflag 2 is an
                // EXCLUSIVE transaction, so from the first step on no other connection can read
                // the half-copied destination file (it gets `SQLITE_BUSY`), and the final commit
                // can no longer be refused because of a reader.
                dst_bt.begin_exclusive()?;
                self.dest_locked = true;
                dst_inner.activity.start_with_instances(
                    hid,
                    true,
                    true,
                    vec![self.dst_instance_id],
                    vec![self.dst_instance_id],
                );
            }

            // 4. WAL and in-memory destinations require the source page size,
            // even when this step copies zero pages (backup.c:401-410).
            let (dst_orig_ps, dst_is_wal, dst_is_memdb) = {
                let dst_bt = dst_inner
                    .db_set
                    .slot(dst_db_id)
                    .unwrap()
                    .btree
                    .as_ref()
                    .unwrap();
                let pager = dst_bt.pager();
                (
                    pager.tx_orig_page_size(),
                    dst_bt.journal_mode() == JournalMode::Wal || pager.is_wal_mode(),
                    // (sqlite3PagerIsMemdb: tempFile || memVfs, so a file-backed temp
                    // database counts as well)
                    pager.is_pager_memdb(),
                )
            };
            if src_ps != dst_orig_ps && (dst_is_wal || dst_is_memdb) {
                let message = if dst_is_wal {
                    "destination database is in WAL mode and page sizes differ"
                } else {
                    "destination database is in-memory and page sizes differ"
                };
                return Err(SqliteError::new(ErrorCode::ReadOnly, message));
            }

            // 5. Inspect leaf `BackupTracker` and source snapshot metadata to determine whether
            // we must restart from page 1 or re-copy dirty pages `< self.i_next`.
            let (cur_src_pages, cur_src_cc, cur_src_wal) = {
                let src_bt = src_inner
                    .db_set
                    .slot(src_db_id)
                    .unwrap()
                    .btree
                    .as_ref()
                    .unwrap();
                (
                    src_bt.pager().page_count(),
                    src_bt.pager().header().change_counter,
                    src_bt.pager().wal_snapshot_signature(),
                )
            };

            let mut dirty_to_recopy: Vec<Pgno> = Vec::new();
            if self.has_started_copy {
                let mut tr = self.tracker.lock().unwrap_or_else(PoisonError::into_inner);
                // A change of the file's change counter that this connection did not commit
                // itself (C: the `dbFileVers` comparison of `sqlite3PagerSharedLock` →
                // `pager_reset()` → `sqlite3BackupRestart()`). A WAL source needs no test here:
                // the pager restarts the backup when the read transaction it opens sees a
                // wal-index header other than its own (`pagerBeginReadTransaction`), and it does
                // not when this connection only checkpointed or restarted its log.
                let external_change =
                    cur_src_cc != self.last_src_cc && tr.last_self_cc != Some(cur_src_cc);
                let _ = (&cur_src_wal, &tr.last_self_wal);
                let ps_changed = src_ps != self.last_src_page_size;

                // (A source that became smaller than the backup's position does not restart
                // the backup in C: `iNext` stays, the step reports `SQLITE_DONE` and
                // `sqlite3_backup_remaining()` goes negative.)
                if tr.needs_restart || external_change || ps_changed {
                    self.i_next = 1;
                    tr.needs_restart = false;
                    tr.all_dirty = false;
                    tr.dirty_pages.clear();
                    dst_inner
                        .db_set
                        .slot_mut(dst_db_id)
                        .unwrap()
                        .btree
                        .as_mut()
                        .unwrap()
                        .pager_mut()
                        .backup_reset_raw_staging();
                } else if tr.all_dirty {
                    // Every page copied so far is copied again (`sqlite3BackupUpdate()` for
                    // each page of a bulk rewrite); the position is kept.
                    let end = self.i_next.saturating_sub(1).min(cur_src_pages);
                    dirty_to_recopy = (1..=end).collect();
                    tr.all_dirty = false;
                    tr.dirty_pages.clear();
                } else {
                    let i_next = self.i_next;
                    dirty_to_recopy = tr
                        .dirty_pages
                        .iter()
                        .copied()
                        .filter(|&pgno| pgno >= 1 && pgno < i_next && pgno <= cur_src_pages)
                        .collect();
                    tr.dirty_pages.clear();
                }
            } else {
                let mut tr = self.tracker.lock().unwrap_or_else(PoisonError::into_inner);
                tr.needs_restart = false;
                tr.all_dirty = false;
                tr.dirty_pages.clear();
            }

            // Re-copy pages already backed up (the pages the pager does not push at once).
            for dirty_pgno in dirty_to_recopy {
                let is_lock_page = src_inner
                    .db_set
                    .slot(src_db_id)
                    .unwrap()
                    .btree
                    .as_ref()
                    .unwrap()
                    .pager()
                    .lock_byte_page()
                    == dirty_pgno;
                if is_lock_page {
                    continue;
                }
                let page_bytes = src_inner
                    .db_set
                    .slot_mut(src_db_id)
                    .unwrap()
                    .btree
                    .as_mut()
                    .unwrap()
                    .pager_mut()
                    .read_page_unchecked(dirty_pgno)?;
                dst_inner
                    .db_set
                    .slot_mut(dst_db_id)
                    .unwrap()
                    .btree
                    .as_mut()
                    .unwrap()
                    .pager_mut()
                    .backup_write_page(dirty_pgno, src_ps, page_bytes)?;
            }

            // 6. Copy up to `n_pages` sequential pages starting at `self.i_next`.
            let mut copied = 0i32;
            while (n_pages < 0 || copied < n_pages) && self.i_next <= cur_src_pages {
                let src_pgno = self.i_next;
                let src_pager = src_inner
                    .db_set
                    .slot_mut(src_db_id)
                    .unwrap()
                    .btree
                    .as_mut()
                    .unwrap()
                    .pager_mut();
                if src_pgno != src_pager.lock_byte_page() {
                    let dst_pager = dst_inner
                        .db_set
                        .slot_mut(dst_db_id)
                        .unwrap()
                        .btree
                        .as_mut()
                        .unwrap()
                        .pager_mut();
                    sqliters_btree::backup_one_page(src_pager, dst_pager, src_pgno, src_ps)?;
                }
                self.i_next += 1;
                copied += 1;
            }

            self.has_started_copy = true;
            self.last_src_page_size = src_ps;
            self.last_src_cc = cur_src_cc;
            self.last_src_wal = cur_src_wal;
            {
                let mut tr = self.tracker.lock().unwrap_or_else(PoisonError::into_inner);
                tr.last_self_cc = Some(cur_src_cc);
                tr.last_self_wal = cur_src_wal;
            }

            // `p->nPagecount = nSrcPage; p->nRemaining = nSrcPage+1-p->iNext;` (negative when
            // the source shrank below the position).
            self.pagecount = cur_src_pages as i32;
            self.remaining = (i64::from(cur_src_pages) + 1 - i64::from(self.i_next)) as i32;

            if self.i_next > cur_src_pages {
                // 7. Finalize and commit destination database (`rc == SQLITE_DONE` in `backup.c:444-568`).
                {
                    let (src_hdr, src_av) = {
                        let src_slot = src_inner.db_set.slot(src_db_id).unwrap();
                        let src_bt = src_slot.btree.as_ref().unwrap();
                        (
                            src_bt.pager().header().clone(),
                            src_bt.pager().auto_vacuum_mode(),
                        )
                    };
                    // (backup.c:524-541: the source pages the destination page of the pending
                    // byte takes bytes from)
                    let tail_pgnos = dst_inner
                        .db_set
                        .slot(dst_db_id)
                        .unwrap()
                        .btree
                        .as_ref()
                        .unwrap()
                        .pager()
                        .backup_tail_pages(src_hdr.page_size, cur_src_pages);
                    let mut tail_pages = Vec::with_capacity(tail_pgnos.len());
                    for pgno in tail_pgnos {
                        let bytes = src_inner
                            .db_set
                            .slot_mut(src_db_id)
                            .unwrap()
                            .btree
                            .as_mut()
                            .unwrap()
                            .pager_mut()
                            .read_page_unchecked(pgno)?
                            .to_vec();
                        tail_pages.push((pgno, bytes));
                    }
                    let dst_slot = dst_inner.db_set.slot_mut(dst_db_id).unwrap();
                    let dst_bt = dst_slot.btree.as_mut().unwrap();
                    dst_bt
                        .pager_mut()
                        .backup_finalize(cur_src_pages, &src_hdr, src_av, &tail_pages)?;
                    dst_bt.commit()?;
                }

                // Reset destination schema (`sqlite3ResetAllSchemasOfConnection`, `backup.c:454`)
                // and invalidate any open blobs/prepared statements on `dst`.
                {
                    let dst_slot = dst_inner.db_set.slot_mut(dst_db_id).unwrap();
                    let slot_name = dst_slot.name.clone();
                    if let Some(ref mut dst_bt) = dst_slot.btree {
                        if dst_db_id == DatabaseId::MAIN && dst_bt.pager().page_count() > 0 {
                            dst_inner.connection_encoding = dst_bt.encoding();
                        }
                        if dst_bt.pager().db_kind() == DatabaseKind::NamedDisk
                            && !dst_bt.pager().is_wal_mode()
                        {
                            dst_bt.pager_mut().invalidate_header_loaded();
                            dst_slot.schema = Schema::default();
                        } else {
                            match Schema::load_for_schema(dst_bt, Some(&slot_name)) {
                                Ok(mut fresh) => {
                                    fresh.rebind_collations(&dst_inner.collations);
                                    dst_slot.schema = fresh;
                                }
                                Err(_) => {
                                    dst_slot.schema = Schema::default();
                                }
                            }
                        }
                    }
                }
                // (C's schema objects of every database of the connection are cleared, with
                // the history the generator replays for them)
                dst_inner.db_set.c_clear_all_schemas();
                let _ = dst_inner.db_set.reconcile_temp_triggers();
                dst_inner
                    .db_set
                    .invalidate_blobs_for_instance(self.dst_instance_id);
                dst_inner.schema_generation += 1;
                dst_inner.v1_expire_generation += 1;
                if let Some(hid) = self.dst_handle_id {
                    dst_inner.activity.remove(hid);
                }
                self.dest_locked = false;
                self.is_done = true;
                Ok(BackupStepResult::Done)
            } else {
                Ok(BackupStepResult::More)
            }
        })();

        if let Some(src_slot) = src_inner.db_set.slot_mut(src_db_id)
            && let Some(ref mut src_bt) = src_slot.btree
        {
            let next_page = match &step_result {
                Ok(BackupStepResult::More) => Some(self.i_next),
                Ok(BackupStepResult::Done) => Some(1),
                Err(error) if !matches!(error.code, ErrorCode::Busy | ErrorCode::Locked) => Some(1),
                Err(_) => None,
            };
            if let Some(next_page) = next_page {
                src_bt.pager_mut().advance_backup_copy(&self.tracker, next_page);
            }
            // Always close the source read transaction if step() opened it (bCloseTrans).
            if b_close_trans {
                let _ = src_bt.end_read_if_unused();
            }
        }

        step_result
    }

    /// Finishes the backup handle (`sqlite3_backup_finish` in `sqlite/src/backup.c:598-648`),
    /// rolling back any uncommitted destination transaction and releasing source/destination
    /// backup leases.
    pub fn finish(mut self) -> Result<()> {
        self.cleanup_explicit()
    }

    fn cleanup_explicit(&mut self) -> Result<()> {
        if self.dst_handle_id.is_none() {
            return Ok(());
        }
        // Enter BEFORE giving up the handle id: when the entry is refused (`SQLITE_MISUSE` for a
        // call made from inside a callback of one of the two connections, `SQLITE_BUSY` for a
        // call made from inside a callback of a third connection while another thread is using
        // one of the two), `self` is dropped by the caller and `Drop` hands the very same cleanup
        // to the deferred-drop queues of both connections. Nothing may be leaked here: the
        // registrations released below keep the destination "in use", keep both connections
        // un-closable and keep the destination's write transaction open.
        let mut session = ConnectionShared::enter_dual(&self.src, &self.dst)?;
        let Some(dst_hid) = self.dst_handle_id.take() else {
            return Ok(());
        };
        let (src_inner, dst_inner) = session.src_and_dst_mut();

        if let Some(src_slot) = src_inner.db_set.slot_by_instance_mut(self.src_instance_id) {
            src_slot.active_backups = src_slot.active_backups.saturating_sub(1);
            src_slot.detach_backup_tracker(&self.tracker);
        }

        let mut rb_res = Ok(());
        if let Some(dst_slot) = dst_inner.db_set.slot_by_instance_mut(self.dst_instance_id) {
            if self.dest_locked
                && !self.is_done
                && let Some(ref mut dst_bt) = dst_slot.btree
            {
                dst_bt.pager_mut().backup_reset_raw_staging();
                if dst_bt.transaction_state() == TransactionState::Write {
                    rb_res =
                        dst_bt.rollback_with_trip(extended::SQLITE_ABORT_ROLLBACK, false, false);
                }
            }
        }
        if self.dest_locked {
            dst_inner.activity.remove(dst_hid);
            self.dest_locked = false;
        }
        dst_inner.open_handles.remove(&dst_hid);

        rb_res?;
        // sqlite3Error() clears the destination's previous message on explicit finish.
        dst_inner.c_retained_error_message = None;
        let _ = self.fatal_error.take();
        // `rc = (p->rc==SQLITE_DONE) ? SQLITE_OK : p->rc;`: the result of the last step when
        // that step failed (SQLITE_BUSY and SQLITE_LOCKED included).
        // (a `backupUpdate()` failure no step has reported yet is `p->rc` as well)
        let update_error = self.link.error.lock().unwrap_or_else(PoisonError::into_inner).take();
        match self.last_step_error.take().or(update_error) {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }
}

impl Drop for Backup {
    fn drop(&mut self) {
        if let Some(dst_hid) = self.dst_handle_id.take() {
            self.src.enqueue_or_run_drop(PendingDrop::BackupSource {
                src_instance_id: self.src_instance_id,
                tracker: Arc::clone(&self.tracker),
            });
            self.dst
                .enqueue_or_run_drop(PendingDrop::BackupDestination {
                    handle_id: dst_hid,
                    dst_instance_id: self.dst_instance_id,
                    in_write_tx: self.dest_locked && !self.is_done,
                    active_lease: self.dest_locked,
                });
            self.dest_locked = false;
        }
    }
}

#[allow(dead_code)]
fn _assert_slot_used(_: &DbSlot) {}
