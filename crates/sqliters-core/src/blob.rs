//! Incremental BLOB I/O (`sqlite3_blob_open`, `sqlite3_blob_read`, `sqlite3_blob_write`,
//! `sqlite3_blob_reopen`, `sqlite3_blob_bytes`, `sqlite3_blob_close` in `sqlite/src/vdbeblob.c`).
#![forbid(unsafe_code)]

use std::sync::Arc;

use sqliters_pager::TransactionState;
use sqliters_types::{DatabaseId, ErrorCode, Result, SqliteError};

use crate::db_set::OpenBlobState;
use crate::{Connection, ConnectionInner, ConnectionShared, HandleId, HandleKind, PendingDrop, SchemaInstanceId};

/// Incremental BLOB I/O handle (`sqlite3_blob*` in `sqlite/src/vdbeblob.c`).
///
/// Holds an owned `Arc` reference to the connection state without borrowing `&mut Connection`
/// or holding a `MutexGuard` across calls, allowing [`crate::Statement`]s and other [`Blob`]
/// handles to coexist on the same [`Connection`].
pub struct Blob {
    shared: Arc<ConnectionShared>,
    handle_id: Option<HandleId>,
    schema_instance_id: SchemaInstanceId,
    read_write: bool,
    rowid: i64,
    byte_len: usize,
}

impl std::fmt::Debug for Blob {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Blob")
            .field("conn_id", &self.shared.conn_id)
            .field("handle_id", &self.handle_id)
            .field("schema_instance_id", &self.schema_instance_id)
            .field("read_write", &self.read_write)
            .field("rowid", &self.rowid)
            .field("byte_len", &self.byte_len)
            .finish()
    }
}

impl Blob {
    /// Opens an incremental BLOB handle on `(db_name, table_name, column_name, rowid)`
    /// (`sqlite3_blob_open` in `sqlite/src/vdbeblob.c:121-354`).
    pub fn open(
        conn: &Connection,
        db_name: &str,
        table_name: &str,
        column_name: &str,
        rowid: i64,
        read_write: bool,
    ) -> Result<Self> {
        // vdbeblob.c:177-363: "while(1){ ... rc = blobSeekToRow(pBlob, iRow, &zErr); if(
        // (++nAttempt)>=SQLITE_MAX_SCHEMA_RETRY || rc!=SQLITE_SCHEMA ) break; ... }" - OP_Transaction
        // finds another schema cookie (SQLITE_SCHEMA, the schema is reset) and the blob is
        // opened again with the schema read once more, up to SQLITE_MAX_SCHEMA_RETRY (50) times.
        const SQLITE_MAX_SCHEMA_RETRY: u32 = 50;
        for n_attempt in 0..SQLITE_MAX_SCHEMA_RETRY {
            let shared = Arc::clone(conn.shared());
            let mut session = shared.enter()?;
            if let Some(blob) = Self::open_attempt(
                &shared, session.inner_mut(), db_name, table_name, column_name, rowid, read_write, n_attempt > 0,
            )? {
                return Ok(blob);
            }
        }
        Err(SqliteError::new(ErrorCode::Schema, "database schema has changed"))
    }

    /// [`Blob::open`] from a callback that runs on the connection (`sqlite3_blob_open()`
    /// under `db->mutex`).
    pub(crate) fn open_lent(
        shared: &Arc<ConnectionShared>,
        inner: &mut ConnectionInner,
        db_name: &str,
        table_name: &str,
        column_name: &str,
        rowid: i64,
        read_write: bool,
    ) -> Result<Self> {
        const SQLITE_MAX_SCHEMA_RETRY: u32 = 50;
        for n_attempt in 0..SQLITE_MAX_SCHEMA_RETRY {
            if let Some(blob) =
                Self::open_attempt(shared, inner, db_name, table_name, column_name, rowid, read_write, n_attempt > 0)?
            {
                return Ok(blob);
            }
        }
        Err(SqliteError::new(ErrorCode::Schema, "database schema has changed"))
    }

    #[allow(clippy::too_many_arguments)]
    fn open_attempt(
        shared: &Arc<ConnectionShared>,
        inner: &mut ConnectionInner,
        db_name: &str,
        table_name: &str,
        column_name: &str,
        rowid: i64,
        read_write: bool,
        recheck_schema: bool,
    ) -> Result<Option<Self>> {
        inner.ensure_usable()?;

        // sqlite3LocateTable() reads the schema only when it is not loaded; whether it is
        // still current is OP_Transaction's question (below).
        let _ = inner.ensure_schemas_loaded_for_blob(recheck_schema)?;

        // sqlite3LocateTable() and the checks on the table and column (vdbeblob.c:162-218),
        // through the generator's own schema objects.
        let located = crate::cgen::c_generator_scope(inner, |db| {
            sqliters_codegen::vdbeblob::sqlite3_blob_open_locate(
                db,
                (!db_name.is_empty()).then_some(db_name),
                table_name,
                column_name,
                read_write,
            )
        });
        let target = match located {
            Ok(t) => t,
            Err(msg) => return Err(SqliteError::new(ErrorCode::Error, msg)),
        };
        let db_id = DatabaseId(target.i_db);
        let (col_idx, canonical_col_name) = (target.i_col, target.z_col_name.clone());
        let tbl_name = target.z_name.clone();

        // Additional guards when opening for read-write (`wrFlag != 0` in `vdbeblob.c:211-248`).
        if read_write {
            let is_slot_readonly = inner
                .db_set
                .slot(db_id)
                .and_then(|s| s.btree.as_ref())
                .is_some_and(|bt| bt.pager().is_readonly());
            if shared.is_readonly || is_slot_readonly {
                return Err(SqliteError::new(
                    ErrorCode::ReadOnly,
                    "attempt to write a readonly database",
                ));
            }
            if database_set_is_catalog(db_id, &tbl_name) && !inner.writable_schema {
                return Err(SqliteError::new(
                    ErrorCode::Error,
                    format!("table {} may not be modified", tbl_name),
                ));
            }
        }

        let (inst_id, slot_name, root_pgno) = {
            let slot = inner
                .db_set
                .slot(db_id)
                .ok_or_else(|| SqliteError::misuse("database slot closed"))?;
            let live_root = if database_set_is_catalog(db_id, &tbl_name) {
                1
            } else {
                target.tnum
            };
            (slot.schema_instance_id, slot.name.clone(), live_root)
        };

        // Acquire the B-tree read or write transaction on `db_id`.
        let sp_depth = inner.savepoints.len();
        let mut started_slot_tx = false;
        let prev_tx_state = {
            let slot = inner
                .db_set
                .slot_mut(db_id)
                .ok_or_else(|| SqliteError::misuse("database slot closed"))?;
            let bt = slot
                .btree
                .as_mut()
                .ok_or_else(|| SqliteError::misuse("database slot closed"))?;
            let prev = bt.transaction_state();
            if read_write {
                if prev != TransactionState::Write {
                    inner.busy_policy.retry_btree(bt, |b| {
                        b.begin_write_with_savepoint_depth(sp_depth)
                    })?;
                    started_slot_tx = true;
                } else {
                    bt.begin_write_with_savepoint_depth(sp_depth)?;
                }
            } else if prev == TransactionState::Open {
                inner.busy_policy.retry_btree(bt, |b| b.begin_read())?;
                started_slot_tx = true;
            }
            prev
        };
        // OP_Transaction: the schema cookie of the database against the loaded schema's.
        if started_slot_tx {
            let slot = inner
                .db_set
                .slot(db_id)
                .ok_or_else(|| SqliteError::misuse("database slot closed"))?;
            let stale = slot.btree.as_ref().is_some_and(|bt| {
                bt.pager().page_count() > 0
                    && bt.pager().header().schema_cookie != slot.schema.schema_cookie
            });
            if stale {
                cleanup_failed_open_tx(inner, db_id, inst_id, read_write, started_slot_tx, prev_tx_state);
                return Ok(None);
            }
        }

        // OP_TableLock (vdbe.c:8602-8619; sqlite3TableLock in sqlite3_blob_open, vdbeblob.c:307):
        // "if( isWriteLock || 0==(db->flags&SQLITE_ReadUncommit) ) rc = sqlite3BtreeLockTable()"
        if root_pgno != 0
            && (read_write
                || inner.db_set.c_flags_toggled() & sqliters_codegen::consts::SQLITE_ReadUncommit == 0)
        {
            let locked = inner
                .db_set
                .slot_mut(db_id)
                .and_then(|s| s.btree.as_mut())
                .map_or(Ok(()), |bt| bt.lock_table(root_pgno, read_write));
            if let Err(err) = locked {
                cleanup_failed_open_tx(inner, db_id, inst_id, read_write, started_slot_tx, prev_tx_state);
                return Err(if err.code == ErrorCode::Locked {
                    SqliteError::with_extended(err.extended_code, format!("database table is locked: {tbl_name}"))
                } else {
                    err
                });
            }
        }

        // Seek to `rowid` and verify the cell value is `TEXT` or `BLOB` (`blobSeekToRow` in `vdbeblob.c:54-116`).
        // The cursor stays open in the handle (`Incrblob.pCsr`).
        let seek_res = if root_pgno == 0 {
            Ok(None)
        } else {
            // (blobSeekToRow() reads the record's own field: an INTEGER PRIMARY KEY column is
            // stored as NULL there, so it is "cannot open value of type null" like any NULL)
            let slot = inner.db_set.slot_mut(db_id).unwrap();
            let bt = slot.btree.as_mut().unwrap();
            seek_blob_cursor(bt, None, root_pgno, rowid, col_idx, read_write)
        };

        let (cursor, col_offset, byte_len) = match seek_res {
            Ok(Some(found)) => found,
            Ok(None) => {
                cleanup_failed_open_tx(
                    inner,
                    db_id,
                    inst_id,
                    read_write,
                    started_slot_tx,
                    prev_tx_state,
                );
                return Err(SqliteError::new(
                    ErrorCode::Error,
                    format!("no such rowid: {rowid}"),
                ));
            }
            Err(err) => {
                cleanup_failed_open_tx(
                    inner,
                    db_id,
                    inst_id,
                    read_write,
                    started_slot_tx,
                    prev_tx_state,
                );
                return Err(err);
            }
        };

        if !inner.is_autocommit() {
            inner.in_user_btree_tx = true;
        }

        let hid = inner.register_handle(HandleKind::Blob {
            writable: read_write,
        });
        if read_write {
            inner
                .activity
                .start_with_instances(hid, true, true, vec![inst_id], vec![inst_id]);
            // The blob's own program holds OP_OpenWrite P2=root P3=iDb and stays in
            // VDBE_RUN_STATE: sqlite3VdbeOtherWriter() (OP_NoWriter, b0d4fd0) sees it.
            inner.activity.set_write_roots(hid, vec![(db_id.index(), root_pgno)]);
        } else {
            inner
                .activity
                .start_with_instances(hid, true, false, vec![inst_id], Vec::new());
        }

        let compiled_c_expire_seq = inner.db_set.c_expire_seq();
        let compiled_c_expire_using = inner.db_set.c_expire_using_stamp(1u32.checked_shl(db_id.index() as u32).unwrap_or(0));
        inner.db_set.open_blobs_mut().insert(
            hid.0,
            OpenBlobState {
                handle_id: hid.0,
                schema_instance_id: inst_id,
                db_name: slot_name,
                table_name: tbl_name,
                preupdate_table: target.pre,
                column_name: canonical_col_name,
                col_idx,
                root_pgno,
                rowid,
                byte_len,
                read_write,
                started_slot_tx,
                expired: false,
                moved: false,
                table_invalidated: false,
                write_error: None,
                cursor: Some(cursor),
                col_offset,
                compiled_c_expire_seq,
                compiled_c_expire_using,
            },
        );

        Ok(Some(Self {
            shared: Arc::clone(shared),
            handle_id: Some(hid),
            schema_instance_id: inst_id,
            read_write,
            rowid,
            byte_len,
        }))
    }

    /// Returns the byte length of the currently opened BLOB/TEXT value (`sqlite3_blob_bytes`).
    #[inline]
    pub fn bytes(&self) -> usize {
        self.len()
    }

    /// Returns the byte length of the currently opened BLOB/TEXT value (`sqlite3_blob_bytes`).
    #[inline]
    pub fn len(&self) -> usize {
        let Some(hid) = self.handle_id else {
            return 0;
        };
        // sqlite3_blob_bytes(): the size the handle was opened (or reopened) with while its
        // statement exists, even after the row changed; 0 once a failed read, write or reopen
        // has finalized it
        if let Ok(session) = self.shared.enter() {
            return session.inner().db_set.open_blobs().get(&hid.0).map_or(0, |state| state.byte_len);
        }
        self.byte_len
    }

    /// Returns `true` if the opened BLOB/TEXT value has a byte length of `0`.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns the rowid currently associated with this BLOB handle.
    #[inline]
    pub fn rowid(&self) -> i64 {
        self.rowid
    }

    /// Reads `buf.len()` bytes starting at 0-based `offset` from the opened BLOB/TEXT value
    /// (`sqlite3_blob_read` in `sqlite/src/vdbeblob.c:471-473`).
    pub fn read_at(&self, buf: &mut [u8], offset: usize) -> Result<()> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;

        let Some(hid) = self.handle_id else {
            return Err(SqliteError::misuse("blob handle is closed"));
        };

        let Some(state) = inner.db_set.open_blobs().get(&hid.0).cloned() else {
            return Err(SqliteError::new(
                ErrorCode::Abort,
                "blob handle has expired",
            ));
        };
        if state.table_invalidated {
            let _ = inner.finish_blob_activity(
                hid,
                self.schema_instance_id,
                self.read_write,
                &self.shared,
            );
            return Err(SqliteError::new(
                ErrorCode::Abort,
                "blob handle has expired",
            ));
        }
        if state.expired {
            // blobReadWrite(): "if( rc==SQLITE_ABORT ){ sqlite3VdbeFinalize(v); p->pStmt = 0; }"
            // - the blob's statement ends, and with it its read transaction
            let _ = inner.finish_blob_activity(
                hid,
                self.schema_instance_id,
                self.read_write,
                &self.shared,
            );
            return Err(SqliteError::new(
                ErrorCode::Abort,
                "blob handle has expired",
            ));
        }

        let Some(end) = offset.checked_add(buf.len()) else {
            return Err(SqliteError::new(ErrorCode::Error, "blob read out of range"));
        };
        if end > state.byte_len {
            return Err(SqliteError::new(ErrorCode::Error, "blob read out of range"));
        }
        let mut state = state;
        if buf.is_empty() && !state.moved {
            return Ok(());
        }
        let Some(db_id) = inner
            .db_set
            .find_db_id_by_instance(state.schema_instance_id)
        else {
            let _ = inner.finish_blob_activity(
                hid,
                self.schema_instance_id,
                self.read_write,
                &self.shared,
            );
            return Err(SqliteError::new(
                ErrorCode::Abort,
                "blob handle has expired",
            ));
        };

        // blobReadWrite() -> sqlite3BtreePayloadChecked() (vdbeblob.c:471-473; btree.c:5413): a
        // cursor that had to be restored to its saved position (a ROLLBACK saved it) gives
        // SQLITE_MOVED, and blobReadWriteRetry() looks the row up again with blobSeekToRow(),
        // which recomputes the size and offset of the value. A row that is gone, or a column
        // that no longer holds a text or blob value, ends the handle (trunk cb6a35b: with the
        // error message of blobSeekToRow()).
        let mut retried = false;
        loop {
            if state.moved {
                match reseek_blob(inner, db_id, hid, &state) {
                    Ok((cursor, col_offset, live_len)) => {
                        if let Some(st) = inner.db_set.open_blobs_mut().get_mut(&hid.0) {
                            st.cursor = Some(cursor);
                            st.col_offset = col_offset;
                            st.byte_len = live_len;
                            st.moved = false;
                        }
                        state.cursor = Some(cursor);
                        state.col_offset = col_offset;
                        state.byte_len = live_len;
                        state.moved = false;
                        if end > live_len {
                            return Err(SqliteError::new(ErrorCode::Error, "blob read out of range"));
                        }
                    }
                    Err(err) => {
                        let _ = inner.finish_blob_activity(
                            hid,
                            self.schema_instance_id,
                            self.read_write,
                            &self.shared,
                        );
                        return Err(err);
                    }
                }
                if buf.is_empty() {
                    return Ok(());
                }
            }
            let Some(mut cursor) = state.cursor else {
                let _ = inner.finish_blob_activity(
                    hid,
                    self.schema_instance_id,
                    self.read_write,
                    &self.shared,
                );
                return Err(SqliteError::new(ErrorCode::Abort, "blob handle has expired"));
            };
            let col_offset = state.col_offset;
            let outcome = inner
                .db_set
                .slot_mut(db_id)
                .and_then(|slot| slot.btree.as_mut())
                .and_then(|bt| {
                    bt.bc_with_parked(&mut cursor, |bt, cur| -> Result<bool> {
                        use sqliters_btree::btcursor::{CURSOR_INVALID, CURSOR_VALID};
                        if cur.e_state == CURSOR_VALID {
                            let at = u32::try_from(col_offset + offset)
                                .map_err(|_| SqliteError::new(ErrorCode::Error, "blob read out of range"))?;
                            bt.bc_payload(cur, at, buf)?;
                            return Ok(true);
                        }
                        // accessPayloadChecked()
                        if cur.e_state == CURSOR_INVALID {
                            return Err(SqliteError::new(ErrorCode::Abort, "query aborted"));
                        }
                        bt.bc_cursor_restore(cur)?;
                        if cur.e_state != CURSOR_VALID {
                            // the row is gone, and the cursor was restored onto a neighbor
                            return Err(SqliteError::new(ErrorCode::Abort, "query aborted"));
                        }
                        Ok(false)
                    })
                });
            if outcome.is_some()
                && let Some(st) = inner.db_set.open_blobs_mut().get_mut(&hid.0)
            {
                st.cursor = Some(cursor);
                state.cursor = Some(cursor);
            }
            match outcome {
                Some(Ok(true)) => return Ok(()),
                Some(Ok(false)) if !retried => {
                    // SQLITE_MOVED
                    retried = true;
                    state.moved = true;
                }
                Some(Err(e)) if e.code != ErrorCode::Abort => return Err(e),
                _ => {
                    // blobReadWrite(): "if( rc==SQLITE_ABORT ){ sqlite3VdbeFinalize(v); p->pStmt = 0; }"
                    let _ = inner.finish_blob_activity(
                        hid,
                        self.schema_instance_id,
                        self.read_write,
                        &self.shared,
                    );
                    return Err(SqliteError::new(ErrorCode::Abort, "blob handle has expired"));
                }
            }
        }
    }

    /// Writes `data` at 0-based `offset` into the opened BLOB/TEXT value in-place through the
    /// B-tree and Pager (`sqlite3_blob_write` in `sqlite/src/vdbeblob.c:478-480`).
    ///
    /// Never changes the length of the BLOB/TEXT value; returns `ErrorCode::Error` if
    /// `offset + data.len() > self.bytes()`, or `ErrorCode::ReadOnly` if opened read-only.
    pub fn write_at(&mut self, data: &[u8], offset: usize) -> Result<()> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;

        let Some(hid) = self.handle_id else {
            return Err(SqliteError::misuse("blob handle is closed"));
        };

        let Some(state) = inner.db_set.open_blobs().get(&hid.0).cloned() else {
            self.byte_len = 0;
            return Err(SqliteError::new(
                ErrorCode::Abort,
                "blob handle has expired",
            ));
        };
        if state.table_invalidated {
            self.byte_len = 0;
            let _ = inner.finish_blob_activity(
                hid,
                self.schema_instance_id,
                self.read_write,
                &self.shared,
            );
            return Err(SqliteError::new(
                ErrorCode::Abort,
                "blob handle has expired",
            ));
        }
        if state.expired {
            self.byte_len = 0;
            // (blobReadWrite finalizes the statement on SQLITE_ABORT)
            let _ = inner.finish_blob_activity(
                hid,
                self.schema_instance_id,
                self.read_write,
                &self.shared,
            );
            return Err(SqliteError::new(
                ErrorCode::Abort,
                "blob handle has expired",
            ));
        }

        let Some(end) = offset.checked_add(data.len()) else {
            return Err(SqliteError::new(
                ErrorCode::Error,
                "blob write out of range",
            ));
        };
        if end > state.byte_len {
            return Err(SqliteError::new(
                ErrorCode::Error,
                "blob write out of range",
            ));
        }
        // sqlite3BtreePutData(): a cursor that is no longer valid gives SQLITE_ABORT (above)
        // before a cursor opened without BTCF_WriteFlag gives SQLITE_READONLY
        if !self.read_write {
            return Err(SqliteError::new(
                ErrorCode::ReadOnly,
                "cannot write to read-only blob",
            ));
        }
        if data.is_empty() {
            return Ok(());
        }

        let Some(db_id) = inner
            .db_set
            .find_db_id_by_instance(state.schema_instance_id)
        else {
            self.byte_len = 0;
            let _ = inner.finish_blob_activity(
                hid,
                self.schema_instance_id,
                self.read_write,
                &self.shared,
            );
            return Err(SqliteError::new(
                ErrorCode::Abort,
                "blob handle has expired",
            ));
        };

        let sp_depth = inner.savepoints.len();
        {
            let slot = inner
                .db_set
                .slot_mut(db_id)
                .ok_or_else(|| SqliteError::new(ErrorCode::Abort, "blob handle has expired"))?;
            let bt = slot
                .btree
                .as_mut()
                .ok_or_else(|| SqliteError::new(ErrorCode::Abort, "blob handle has expired"))?;
            if let Err(e) = bt.begin_write_with_savepoint_depth(sp_depth) {
                if let Some(st) = inner.db_set.open_blobs_mut().get_mut(&hid.0) {
                    st.write_error = Some(e.clone());
                }
                return Err(e);
            }
        }
        let mut state = state;
        if state.moved {
            // (the root page of the table moved: the row is looked up again, blobSeekToRow)
            match reseek_blob(inner, db_id, hid, &state) {
                Ok((cursor, col_offset, live_len)) => {
                    if let Some(st) = inner.db_set.open_blobs_mut().get_mut(&hid.0) {
                        st.cursor = Some(cursor);
                        st.col_offset = col_offset;
                        st.byte_len = live_len;
                        st.moved = false;
                    }
                    state.cursor = Some(cursor);
                    state.col_offset = col_offset;
                    state.byte_len = live_len;
                    state.moved = false;
                    self.byte_len = live_len;
                    if end > live_len {
                        return Err(SqliteError::new(ErrorCode::Error, "blob write out of range"));
                    }
                }
                Err(err) => {
                    self.byte_len = 0;
                    let _ = inner.finish_blob_activity(
                        hid,
                        self.schema_instance_id,
                        self.read_write,
                        &self.shared,
                    );
                    return Err(err);
                }
            }
        }
        let Some(mut cursor) = state.cursor else {
            self.byte_len = 0;
            let _ = inner.finish_blob_activity(hid, self.schema_instance_id, self.read_write, &self.shared);
            return Err(SqliteError::new(ErrorCode::Abort, "blob handle has expired"));
        };

        // sqlite3_blob_write(): "if( xCall==sqlite3BtreePutData && db->xPreUpdateCallback )":
        // the pre-update hook is passed SQLITE_DELETE, with the open column as iBlobWrite
        // (vdbeblob.c:499).
        if inner.mutation_pipeline.has_preupdate_hook() {
            // vdbeblob.c:514 (trunk 1e167bc): "if( v->expired==1 ){ rc = SQLITE_ABORT; }"
            // The schema has been reset, so p->pTab may no longer exist.
            let db_mask = 1u32.checked_shl(db_id.index() as u32).unwrap_or(0);
            let stmt_expired = state.compiled_c_expire_seq != inner.db_set.c_expire_seq()
                || state.compiled_c_expire_using != inner.db_set.c_expire_using_stamp(db_mask);
            if stmt_expired {
                let err = SqliteError::new(ErrorCode::Abort, "blob handle has expired");
                if let Some(st) = inner.db_set.open_blobs_mut().get_mut(&hid.0) {
                    st.cursor = Some(cursor);
                    st.expired = true;
                    st.write_error = Some(err.clone());
                }
                self.byte_len = 0;
                let _ = inner.finish_blob_activity(hid, self.schema_instance_id, self.read_write, &self.shared);
                return Err(err);
            }
            let slot = inner.db_set.slot_mut(db_id).unwrap();
            let db_name = slot.name.clone();
            // (pBlob->pTab: the table as the blob was opened on it)
            let table = state.preupdate_table.clone().map(|t| (state.table_name.clone(), t));
            let rec = slot.btree.as_mut().unwrap().with_table_row_payload(state.root_pgno, state.rowid, |r| Ok(r.to_vec()));
            if let (Some((tname, ptab)), Ok(Some(rec))) = (table, rec) {
                let n_field = if ptab.pk_cols.is_some() {
                    ptab.n_col
                } else {
                    ptab.storage.iter().copied().max().map_or(0, |m| m + 1)
                };
                let pu = sqliters_types::PreUpdate::new(
                    sqliters_types::preupdate::PREUPDATE_DELETE,
                    0,
                    state.col_idx as i32,
                    if ptab.pk_cols.is_some() { 0 } else { state.rowid },
                    if ptab.pk_cols.is_some() { 0 } else { state.rowid },
                    ptab,
                    n_field,
                    rec,
                    Vec::new(),
                    Vec::new(),
                )
                // the record is read in the encoding of the database (vdbeblob.c:499 passes
                // the VdbeCursor, whose values carry db->enc)
                .with_encoding(inner.effective_encoding());
                inner.call_preupdate_hook(&self.shared, &db_name, &tname, &pu)?;
            }
        }

        // blobReadWrite() -> sqlite3BtreePutData()
        let col_offset = state.col_offset;
        let res = inner
            .db_set
            .slot_mut(db_id)
            .and_then(|slot| slot.btree.as_mut())
            .and_then(|bt| {
                bt.bc_with_parked(&mut cursor, |bt, cur| {
                    let at = u32::try_from(col_offset + offset)
                        .map_err(|_| SqliteError::new(ErrorCode::Error, "blob write out of range"))?;
                    bt.bc_put_data(cur, at, data)
                })
            });
        if res.is_some()
            && let Some(st) = inner.db_set.open_blobs_mut().get_mut(&hid.0)
        {
            st.cursor = Some(cursor);
        }
        let res = res.unwrap_or_else(|| Err(SqliteError::new(ErrorCode::Abort, "blob handle has expired")));
        if let Err(e) = &res {
            if e.code == ErrorCode::Abort {
                // blobReadWrite(): "if( rc==SQLITE_ABORT ){ sqlite3VdbeFinalize(v); p->pStmt = 0; }"
                self.byte_len = 0;
                let _ = inner.finish_blob_activity(hid, self.schema_instance_id, self.read_write, &self.shared);
                return Err(SqliteError::new(ErrorCode::Abort, "blob handle has expired"));
            }
            if let Some(st) = inner.db_set.open_blobs_mut().get_mut(&hid.0) {
                st.write_error = Some(e.clone());
            }
        }
        res
    }

    /// Moves this BLOB handle to point at `new_rowid` in the same table and column
    /// (`sqlite3_blob_reopen` in `sqlite/src/vdbeblob.c:503-532`).
    pub fn reopen(&mut self, new_rowid: i64) -> Result<()> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;

        let Some(hid) = self.handle_id else {
            return Err(SqliteError::misuse("blob handle is closed"));
        };

        let Some(state) = inner.db_set.open_blobs().get(&hid.0).cloned() else {
            self.byte_len = 0;
            return Err(SqliteError::new(
                ErrorCode::Abort,
                "blob handle has expired",
            ));
        };
        if state.table_invalidated {
            self.byte_len = 0;
            let _ = inner.finish_blob_activity(
                hid,
                self.schema_instance_id,
                self.read_write,
                &self.shared,
            );
            return Err(SqliteError::new(
                ErrorCode::Abort,
                "blob handle has expired",
            ));
        }

        let Some(db_id) = inner
            .db_set
            .find_db_id_by_instance(state.schema_instance_id)
        else {
            self.byte_len = 0;
            let _ = inner.finish_blob_activity(
                hid,
                self.schema_instance_id,
                self.read_write,
                &self.shared,
            );
            return Err(SqliteError::new(
                ErrorCode::Abort,
                "blob handle has expired",
            ));
        };

        // Verify the table still exists in the slot schema.
        let live_root = {
            let Some(slot) = inner.db_set.slot(db_id) else {
                self.byte_len = 0;
                let _ = inner.finish_blob_activity(
                    hid,
                    self.schema_instance_id,
                    self.read_write,
                    &self.shared,
                );
                return Err(SqliteError::new(
                    ErrorCode::Abort,
                    "blob handle has expired",
                ));
            };
            if database_set_is_catalog(db_id, &state.table_name) {
                1
            } else if let Some(t) = slot.schema.find_user_table(&state.table_name) {
                t.root_pgno
            } else {
                self.byte_len = 0;
                let _ = inner.finish_blob_activity(
                    hid,
                    self.schema_instance_id,
                    self.read_write,
                    &self.shared,
                );
                return Err(SqliteError::new(
                    ErrorCode::Abort,
                    "blob handle has expired",
                ));
            }
        };

        let seek_res = {
            let slot = inner.db_set.slot_mut(db_id).unwrap();
            let Some(ref mut bt) = slot.btree else {
                self.byte_len = 0;
                let _ = inner.finish_blob_activity(
                    hid,
                    self.schema_instance_id,
                    self.read_write,
                    &self.shared,
                );
                return Err(SqliteError::new(
                    ErrorCode::Abort,
                    "blob handle has expired",
                ));
            };
            seek_blob_cursor(bt, state.cursor, live_root, new_rowid, state.col_idx, state.read_write)
        };

        match seek_res {
            Ok(Some((cursor, col_offset, new_len))) => {
                if let Some(st) = inner.db_set.open_blobs_mut().get_mut(&hid.0) {
                    st.root_pgno = live_root;
                    st.rowid = new_rowid;
                    st.byte_len = new_len;
                    st.cursor = Some(cursor);
                    st.col_offset = col_offset;
                    st.expired = false;
                    st.moved = false;
                }
                self.rowid = new_rowid;
                self.byte_len = new_len;
                Ok(())
            }
            Ok(None) => {
                self.byte_len = 0;
                let _ = inner.finish_blob_activity(
                    hid,
                    self.schema_instance_id,
                    self.read_write,
                    &self.shared,
                );
                Err(SqliteError::new(
                    ErrorCode::Error,
                    format!("no such rowid: {new_rowid}"),
                ))
            }
            Err(err) => {
                self.byte_len = 0;
                let _ = inner.finish_blob_activity(
                    hid,
                    self.schema_instance_id,
                    self.read_write,
                    &self.shared,
                );
                Err(err)
            }
        }
    }

    /// Closes this BLOB handle (`sqlite3_blob_close` in `sqlite/src/vdbeblob.c:360-376`),
    /// releasing its B-tree lease and committing any autocommit write transaction if this handle
    /// was the last active writer.
    pub fn close(mut self) -> Result<()> {
        if self.handle_id.is_none() {
            return Ok(());
        }
        // Enter BEFORE giving up the handle id: when the entry is refused (`SQLITE_MISUSE` from
        // inside a callback of this connection, `SQLITE_BUSY` while another thread is using it),
        // `Drop` still owns the handle and queues the same cleanup on the connection. Taking the
        // id first leaked the handle registration and its B-tree lease for good.
        let shared = Arc::clone(&self.shared);
        let mut session = shared.enter()?;
        let Some(hid) = self.handle_id.take() else {
            return Ok(());
        };
        let inner = session.inner_mut();
        inner.close_blob_handle(hid, self.schema_instance_id, self.read_write, &self.shared)
    }
}

impl Blob {
    /// [`Blob::close`] from a callback that runs on the connection.
    pub(crate) fn close_lent(mut self, inner: &mut ConnectionInner) -> Result<()> {
        let Some(hid) = self.handle_id.take() else {
            return Ok(());
        };
        let shared = Arc::clone(&self.shared);
        inner.close_blob_handle(hid, self.schema_instance_id, self.read_write, &shared)
    }
}

impl Drop for Blob {
    fn drop(&mut self) {
        if let Some(hid) = self.handle_id.take() {
            self.shared.enqueue_or_run_drop(PendingDrop::Blob {
                handle_id: hid,
                schema_instance_id: self.schema_instance_id,
                writable: self.read_write,
            });
        }
    }
}

fn database_set_is_catalog(db_id: DatabaseId, table_name: &str) -> bool {
    crate::DatabaseSet::is_catalog_table_in_db(db_id, table_name)
}

fn cleanup_failed_open_tx(
    inner: &mut crate::ConnectionInner,
    db_id: DatabaseId,
    inst_id: SchemaInstanceId,
    read_write: bool,
    started_slot_tx: bool,
    prev_tx_state: TransactionState,
) {
    if !started_slot_tx {
        return;
    }
    if !inner.is_autocommit() || inner.activity.has_active_tx_on_instance(inst_id) {
        return;
    }
    if let Some(slot) = inner.db_set.slot_mut(db_id)
        && let Some(ref mut bt) = slot.btree
    {
        if read_write && bt.transaction_state() == TransactionState::Write {
            let retain_read = prev_tx_state == TransactionState::Read;
            let _ = bt.rollback_with_trip(
                sqliters_types::extended::SQLITE_ABORT_ROLLBACK,
                true,
                retain_read,
            );
        } else if !read_write && bt.transaction_state() == TransactionState::Read {
            let _ = bt.end_read_if_unused();
        }
    }
}

/// `blobSeekToRow` (vdbeblob.c:54-116): a new cursor of the handle on `rowid` (the previous one,
/// `old`, is closed), and where and how long the value of column `col_idx` is. `Ok(None)`: no such
/// row. The cursor is left parked in the cursor list of the b-tree (`Incrblob.pCsr`).
fn seek_blob_cursor(
    bt: &mut sqliters_btree::Btree,
    old: Option<sqliters_btree::btcursor::BcParked>,
    root_pgno: sqliters_types::Pgno,
    rowid: i64,
    col_idx: usize,
    read_write: bool,
) -> Result<Option<(sqliters_btree::btcursor::BcParked, usize, usize)>> {
    if let Some(id) = old {
        bt.bc_close_parked(id);
    }
    let mut cur = Box::new(bt.bc_cursor(root_pgno, read_write, false)?);
    let found = match bt.bc_table_moveto(&mut cur, rowid, false) {
        Ok(0) => bt.bc_blob_column(&mut cur, col_idx).map(Some),
        Ok(_) => Ok(None),
        Err(e) => Err(e),
    };
    match found {
        Ok(Some((col_offset, byte_len))) => Ok(Some((bt.bc_park(&mut cur), col_offset, byte_len))),
        Ok(None) => {
            bt.bc_close_cursor(&mut cur);
            Ok(None)
        }
        Err(e) => {
            bt.bc_close_cursor(&mut cur);
            Err(e)
        }
    }
}

/// `blobReadWriteRetry` (vdbeblob.c:424): the row of a handle whose cursor was moved is looked up
/// again. A row that is gone ends the handle with the error of `blobSeekToRow`.
fn reseek_blob(
    inner: &mut ConnectionInner,
    db_id: DatabaseId,
    hid: HandleId,
    state: &OpenBlobState,
) -> Result<(sqliters_btree::btcursor::BcParked, usize, usize)> {
    let res = match inner.db_set.slot_mut(db_id).and_then(|slot| slot.btree.as_mut()) {
        Some(bt) => seek_blob_cursor(bt, state.cursor, state.root_pgno, state.rowid, state.col_idx, state.read_write),
        None => return Err(SqliteError::new(ErrorCode::Abort, "blob handle has expired")),
    };
    let _ = hid;
    match res {
        Ok(Some(found)) => Ok(found),
        Ok(None) => Err(SqliteError::new(ErrorCode::Error, format!("no such rowid: {}", state.rowid))),
        Err(e) => Err(e),
    }
}
