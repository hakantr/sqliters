//! The incremental BLOB handles a virtual-table module opens on its shadow tables
//! (`sqlite3_blob_open()` / `sqlite3_blob_reopen()` / `sqlite3_blob_read()` /
//! `sqlite3_blob_write()` / `sqlite3_blob_close()` of `sqlite/src/vdbeblob.c`; the callers are
//! `fts5DataRead()` / `sqlite3Fts5IndexSetCookie()` in fts5_index.c and `nodeAcquire()` in
//! rtree.c).
//!
//! C builds a small VDBE program for every handle (vdbeblob.c:277-336: `Init`, `Transaction`,
//! `TableLock`, `OpenRead`/`OpenWrite`, `NotExists`, `Column`, `ResultRow`, `Halt`) and steps it
//! on the connection: `sqlite3_blob_open()` runs it to the `ResultRow`, `sqlite3_blob_reopen()`
//! sets register 1 and resumes at the `NotExists` (vdbeblob.c:54-116). Here the same program
//! runs on the machine, so the progress handler, the interrupt flag and the schema-cookie
//! check see what C's do. The bytes of the value are read through the b-tree after the seek
//! (`sqlite3BtreePayloadChecked`).
#![forbid(unsafe_code)]

use std::sync::{Arc, Mutex};

use sqliters_syntax::QualifiedName;
use sqliters_types::{DatabaseId, ErrorCode, Pgno, Result, SqliteError};
use sqliters_vdbe::opcodes::{
    OP_Column, OP_Halt, OP_Init, OP_NotExists, OP_OpenRead, OP_OpenWrite, OP_ResultRow, OP_TableLock,
    OP_Transaction,
};
use sqliters_vdbe::vdbe::Vdbe;
use sqliters_vdbe::vdbeaux::{P4, Program, VdbeOp};

use crate::db_set::ResolvedRelation;
use crate::exec_ctx::ExecContext;

/// `SQLITE_MAX_SCHEMA_RETRY`
const MAX_SCHEMA_RETRY: u32 = 50;

/// The address of the `OP_NotExists` of the blob program (vdbeblob.c:71: `v->pc = 4`).
const NOT_EXISTS_ADDR: i32 = 4;

/// Machines of closed handles, to be halted by the next call that has the connection
/// (`sqlite3_blob_close()` finalizes the statement; a module drops its handle where C closes
/// it, without the connection at hand).
pub(crate) type BlobGarbage = Arc<Mutex<Vec<Vdbe>>>;

/// An open `sqlite3_blob` of a module (`Incrblob`): the paused machine of vdbeblob.c's program.
pub(crate) struct ModuleBlob {
    /// `pStmt`; `None` once a failed read, write or reopen finalized it (vdbeblob.c:111).
    vm: Option<Vdbe>,
    garbage: BlobGarbage,
    db_id: DatabaseId,
    root_pgno: Pgno,
    col_idx: usize,
    write: bool,
    /// `nByte`
    n_byte: usize,
    rowid: i64,
    /// `sqlite3BtreeTripAllCursors()` count of the database when the cursor was last placed.
    trips: u64,
}

impl Drop for ModuleBlob {
    fn drop(&mut self) {
        if let Some(vm) = self.vm.take() {
            self.garbage.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(vm);
        }
    }
}

/// The table `sqlite3_blob_open()` accepted (vdbeblob.c:154-248).
struct BlobTarget {
    db_id: DatabaseId,
    root_pgno: Pgno,
    col_idx: usize,
    n_col: usize,
    cookie: u32,
    generation: i32,
    table: String,
}

/// `sqlite3_blob_open(db, zDb, zTable, zColumn, iRow, wrFlag)` up to the program: the table is
/// located and the checks that fail the open run (vdbeblob.c:154-248).
fn locate(
    ctx: &mut ExecContext<'_>,
    db_name: &str,
    table: &str,
    column: &str,
    write: bool,
) -> Result<BlobTarget> {
    // sqlite3LocateTable() starts with sqlite3ReadSchema() (build.c:430-434): a schema a
    // rollback left unloaded is read now
    if ctx.inner.db_set.slots().iter().any(|s| s.btree.is_some() && !s.schema.loaded) {
        ctx.inner.ensure_schemas_loaded_for_blob(false)?;
    }
    // sqlite3LocateTable(): "no such table: db.tbl", a view, a virtual table
    let qname = QualifiedName::qualified(db_name.to_owned(), table.to_owned());
    let (db_id, tbl) = match ctx.inner.db_set.find_relation_in_set(&qname)? {
        Some((_, ResolvedRelation::View(_))) => {
            return Err(SqliteError::new(ErrorCode::Error, format!("cannot open view: {table}")));
        }
        Some((id, ResolvedRelation::Table(t))) => (id, *t),
        None => {
            return Err(SqliteError::new(ErrorCode::Error, format!("no such table: {db_name}.{table}")));
        }
    };
    if tbl.raw_sql.trim_start().to_ascii_uppercase().starts_with("CREATE VIRTUAL TABLE") {
        return Err(SqliteError::new(ErrorCode::Error, format!("cannot open virtual table: {table}")));
    }
    // (vdbeblob.c:167) !HasRowid(pTab)
    if tbl.without_rowid {
        return Err(SqliteError::new(ErrorCode::Error, format!("cannot open table without rowid: {table}")));
    }
    // (vdbeblob.c:171) TF_HasGenerated
    if tbl.columns.iter().any(|c| c.generated.is_some()) {
        return Err(SqliteError::new(
            ErrorCode::Error,
            format!("cannot open table with generated columns: {table}"),
        ));
    }
    let Some((col_idx, col)) = tbl.find_column(column) else {
        return Err(SqliteError::new(ErrorCode::Error, format!("no such column: \"{column}\"")));
    };
    if write {
        // vdbeblob.c:211-248: OP_Transaction fails a write on a read-only database, the
        // catalog needs writable_schema, a column of a foreign key or an index cannot be
        // written (the key would not follow)
        let is_slot_readonly = ctx
            .inner.db_set
            .slot(db_id)
            .and_then(|s| s.btree.as_ref())
            .is_some_and(|bt| bt.pager().is_readonly());
        if (ctx.is_connection_readonly && db_id != DatabaseId::TEMP) || is_slot_readonly {
            return Err(SqliteError::new(ErrorCode::ReadOnly, "attempt to write a readonly database"));
        }
        if crate::DatabaseSet::is_catalog_table_in_db(db_id, &tbl.name) && !ctx.inner.writable_schema {
            return Err(SqliteError::new(ErrorCode::Error, format!("table {} may not be modified", tbl.name)));
        }
        let mut z_fault: Option<&'static str> = None;
        if ctx.inner.foreign_keys
            && tbl.foreign_keys.iter().any(|fk| {
                fk.from_cols.contains(&col_idx)
                    || fk.from_col_names.iter().any(|fc| fc.eq_ignore_ascii_case(&col.name))
            })
        {
            z_fault = Some("foreign key");
        }
        let indexed = ctx.inner.db_set.slot(db_id).is_some_and(|slot| {
            slot.schema
                .indexes_for_table(&tbl.name)
                .iter()
                .any(|idx| idx.columns.iter().any(|ic| ic.col_idx == Some(col_idx) || ic.expr.is_some()))
        });
        if indexed {
            z_fault = Some("indexed");
        }
        if let Some(fault) = z_fault {
            return Err(SqliteError::new(ErrorCode::Error, format!("cannot open {fault} column for writing")));
        }
    }
    // sqlite3OpenTempDatabase() for a TEMP table
    if db_id == DatabaseId::TEMP && !ctx.inner.db_set.is_temp_open() {
        let enc = ctx.encoding();
        let ws = ctx.inner.writable_schema;
        ctx.inner.db_set.ensure_temp_open(enc, ws)?;
    }
    let slot = ctx.inner.db_set.slot(db_id).ok_or_else(|| SqliteError::misuse("database slot closed"))?;
    let root_pgno = if crate::DatabaseSet::is_catalog_table_in_db(db_id, &tbl.name) { 1 } else { tbl.root_pgno };
    Ok(BlobTarget {
        db_id,
        root_pgno,
        col_idx,
        n_col: tbl.columns.len(),
        cookie: slot.schema.schema_cookie,
        generation: slot.c_generation,
        table: tbl.name.clone(),
    })
}

/// vdbeblob.c:277-336: the program of a blob handle.
fn blob_program(t: &BlobTarget, write: bool) -> Arc<Program> {
    let op = |opcode: u8, p1: i32, p2: i32, p3: i32, p4: P4, p5: u16| VdbeOp { opcode, p5, p1, p2, p3, p4 };
    let i_db = t.db_id.index() as i32;
    let root = t.root_pgno as i32;
    let n_col = t.n_col as i32;
    Arc::new(Program {
        a_op: vec![
            op(OP_Init, 0, 1, 0, P4::NotUsed, 0),
            // sqlite3VdbeAddOp4Int(v, OP_Transaction, iDb, wrFlag, schema_cookie, iGeneration);
            // sqlite3VdbeChangeP5(v, 1)
            op(OP_Transaction, i_db, i32::from(write), t.cookie as i32, P4::Int32(t.generation), 1),
            op(OP_TableLock, i_db, root, i32::from(write), P4::Dynamic(t.table.as_bytes().to_vec()), 0),
            // "Configure the cursor to think that the table has one more column than it
            // really does": aOp[1].p4.i = pTab->nCol+1
            op(if write { OP_OpenWrite } else { OP_OpenRead }, 0, root, i_db, P4::Int32(n_col + 1), 0),
            // blobSeekToRow() initializes r[1] to the desired rowid; "aOp[3].p2 = pTab->nCol"
            op(OP_NotExists, 0, 7, 1, P4::NotUsed, 0),
            op(OP_Column, 0, n_col, 1, P4::NotUsed, 0),
            op(OP_ResultRow, 1, 0, 0, P4::NotUsed, 0),
            op(OP_Halt, 0, 0, 0, P4::NotUsed, 0),
        ],
        n_mem: 1,
        n_cursor: 1,
        read_only: !write,
        b_is_reader: true,
        btree_mask: 1u32 << i_db,
        ..Program::default()
    })
}

/// The `sqlite3BtreeTripAllCursors()` count of database `db_id`.
fn trip_count(ctx: &ExecContext<'_>, db_id: DatabaseId) -> u64 {
    ctx.inner.db_set.slot(db_id).and_then(|s| s.btree.as_ref()).map_or(0, |bt| bt.read_trip_seq())
}

/// Halts the machines of handles a module closed (`sqlite3_blob_close()` ->
/// `sqlite3_finalize()`).
pub(crate) fn drain_blob_garbage(ctx: &mut ExecContext<'_>) {
    let garbage = ctx.inner.db_set.vtab_registry().blob_garbage();
    let list = std::mem::take(&mut *garbage.lock().unwrap_or_else(std::sync::PoisonError::into_inner));
    for mut vm in list {
        crate::vdbe_host::halt_module_blob_vm(ctx, &mut vm);
    }
}

impl ModuleBlob {
    /// `sqlite3_blob_open(db, zDb, zTable, zColumn, iRow, wrFlag, &pBlob)`.
    pub(crate) fn open(
        ctx: &mut ExecContext<'_>,
        db_name: &str,
        table: &str,
        column: &str,
        rowid: i64,
        write: bool,
    ) -> Result<Self> {
        drain_blob_garbage(ctx);
        let mut attempt = 0;
        loop {
            let target = locate(ctx, db_name, table, column, write)?;
            let mut vm = Vdbe::new(blob_program(&target, write));
            vm.rewind();
            let mut blob = Self {
                vm: None,
                garbage: ctx.inner.db_set.vtab_registry().blob_garbage(),
                db_id: target.db_id,
                root_pgno: target.root_pgno,
                col_idx: target.col_idx,
                write,
                n_byte: 0,
                rowid,
                trips: 0,
            };
            match blob.seek(ctx, vm, rowid) {
                // "if( (++nAttempt)>=SQLITE_MAX_SCHEMA_RETRY || rc!=SQLITE_SCHEMA ) break;"
                Err(e) if e.code == ErrorCode::Schema => {
                    attempt += 1;
                    crate::vdbe_host::reload_changed_schemas(ctx)?;
                    if attempt >= MAX_SCHEMA_RETRY {
                        return Err(e);
                    }
                }
                Err(e) => return Err(e),
                Ok(()) => return Ok(blob),
            }
        }
    }

    /// `blobSeekToRow()` (vdbeblob.c:54-116) on the machine `vm`: afterwards `self.vm` holds it
    /// (paused at the `OP_ResultRow`), or it is finalized and the error returned.
    fn seek(&mut self, ctx: &mut ExecContext<'_>, mut vm: Vdbe, rowid: i64) -> Result<()> {
        // "sqlite3VdbeMemSetInt64(&v->aMem[1], iRow);"
        vm.a_mem[1].set_int64(rowid);
        if vm.pc > NOT_EXISTS_ADDR {
            vm.pc = NOT_EXISTS_ADDR;
        }
        let rc = crate::vdbe_host::exec_module_blob_vm(ctx, &mut vm);
        self.rowid = rowid;
        match rc {
            Ok(true) => {
                // "type = pC->aType[p->iCol]": "cannot open value of type %s"
                let span = {
                    let (db_id, root, col) = (self.db_id, self.root_pgno, self.col_idx);
                    match ctx.inner.db_set.slot_mut(db_id).and_then(|s| s.btree.as_mut()) {
                        Some(bt) => bt.with_table_row_payload(root, rowid, |payload| record_column_span(payload, col)),
                        None => Ok(None),
                    }
                };
                match span {
                    Ok(Some(Some((st, _, len)))) if st >= 12 => {
                        self.n_byte = len;
                        self.trips = trip_count(ctx, self.db_id);
                        self.vm = Some(vm);
                        Ok(())
                    }
                    Ok(Some(found)) => {
                        let st = found.map_or(0, |f| f.0);
                        let kind = match st {
                            0 => "null",
                            7 => "real",
                            _ => "integer",
                        };
                        self.finalize_vm(ctx, vm);
                        Err(SqliteError::new(ErrorCode::Error, format!("cannot open value of type {kind}")))
                    }
                    Ok(None) => {
                        self.finalize_vm(ctx, vm);
                        Err(SqliteError::new(ErrorCode::Error, format!("no such rowid: {rowid}")))
                    }
                    Err(e) => {
                        self.finalize_vm(ctx, vm);
                        Err(e)
                    }
                }
            }
            // rc==SQLITE_DONE: the program halted at the NotExists jump
            Ok(false) => {
                self.finalize_vm(ctx, vm);
                Err(SqliteError::new(ErrorCode::Error, format!("no such rowid: {rowid}")))
            }
            Err(e) => {
                self.finalize_vm(ctx, vm);
                Err(e)
            }
        }
    }

    fn finalize_vm(&mut self, ctx: &mut ExecContext<'_>, mut vm: Vdbe) {
        crate::vdbe_host::halt_module_blob_vm(ctx, &mut vm);
        self.n_byte = 0;
    }

    /// `sqlite3_blob_reopen(pBlob, iRow)`.
    pub(crate) fn reopen(&mut self, ctx: &mut ExecContext<'_>, rowid: i64) -> Result<()> {
        drain_blob_garbage(ctx);
        // "if( p->pStmt==0 ){ rc = SQLITE_ABORT; }"
        let Some(vm) = self.vm.take() else {
            return Err(SqliteError::new(ErrorCode::Abort, "abort due to ROLLBACK"));
        };
        // A rollback tripped the cursor: the step fails with SQLITE_ABORT_ROLLBACK
        if trip_count(ctx, self.db_id) != self.trips {
            self.finalize_vm(ctx, vm);
            return Err(SqliteError::new(ErrorCode::Abort, "abort due to ROLLBACK"));
        }
        self.seek(ctx, vm, rowid)
    }

    /// `sqlite3_blob_bytes()`
    pub(crate) fn bytes(&self) -> usize {
        self.n_byte
    }

    /// `sqlite3_blob_read(pBlob, z, n, iOffset)` (`blobReadWrite`, vdbeblob.c:400-470).
    pub(crate) fn read(&mut self, ctx: &mut ExecContext<'_>, buf: &mut [u8], offset: usize) -> Result<()> {
        if self.vm.is_none() || trip_count(ctx, self.db_id) != self.trips {
            return Err(SqliteError::new(ErrorCode::Abort, "abort due to ROLLBACK"));
        }
        if offset + buf.len() > self.n_byte {
            return Err(SqliteError::new(ErrorCode::Error, "SQL logic error"));
        }
        let (db_id, root, col, rowid) = (self.db_id, self.root_pgno, self.col_idx, self.rowid);
        let Some(bt) = ctx.inner.db_set.slot_mut(db_id).and_then(|s| s.btree.as_mut()) else {
            return Err(SqliteError::new(ErrorCode::Error, "database is not open"));
        };
        let got = bt.with_table_row_payload(root, rowid, |payload| {
            let Some((_, off, len)) = record_column_span(payload, col)? else {
                return Ok(false);
            };
            if offset + buf.len() > len {
                return Ok(false);
            }
            buf.copy_from_slice(&payload[off + offset..off + offset + buf.len()]);
            Ok(true)
        })?;
        if got == Some(true) { Ok(()) } else { Err(SqliteError::new(ErrorCode::Abort, "abort due to ROLLBACK")) }
    }

    /// `sqlite3_blob_write(pBlob, z, n, iOffset)`: the bytes are overwritten where they are
    /// (`sqlite3BtreePutData()`); no row is counted and no hook runs.
    pub(crate) fn write(&mut self, ctx: &mut ExecContext<'_>, data: &[u8], offset: usize) -> Result<()> {
        // "if( p->pStmt==0 ) return SQLITE_ABORT"; the handle is read-only: SQLITE_READONLY
        if self.vm.is_none() || trip_count(ctx, self.db_id) != self.trips {
            return Err(SqliteError::new(ErrorCode::Abort, "abort due to ROLLBACK"));
        }
        if !self.write {
            return Err(SqliteError::new(ErrorCode::ReadOnly, "attempt to write a readonly database"));
        }
        // blobReadWrite(): "if( iOffset+n>p->nByte ) return SQLITE_ERROR"
        if offset + data.len() > self.n_byte {
            return Err(SqliteError::new(ErrorCode::Error, "SQL logic error"));
        }
        let (db_id, root, col, rowid) = (self.db_id, self.root_pgno, self.col_idx, self.rowid);
        let Some(bt) = ctx.inner.db_set.slot_mut(db_id).and_then(|s| s.btree.as_mut()) else {
            return Err(SqliteError::new(ErrorCode::Error, "database is not open"));
        };
        let Some((col_off, live_len)) = bt.inspect_table_row_column(root, rowid, col)? else {
            return Err(SqliteError::new(ErrorCode::Abort, "abort due to ROLLBACK"));
        };
        if offset + data.len() > live_len {
            return Err(SqliteError::new(ErrorCode::Error, "SQL logic error"));
        }
        bt.write_table_payload_slice(root, rowid, col_off + offset, data)?;
        // (an open user handle on the row: its statement is expired by the write)
        if !ctx.inner.db_set.open_blobs().is_empty() {
            let inst = ctx.inner.db_set.slot(db_id).map(|s| s.schema_instance_id);
            if let Some(inst) = inst {
                let table_name = ctx.inner.db_set.slot(db_id).and_then(|s| {
                    s.schema.tables.iter().find(|t| t.root_pgno == root).map(|t| t.name.clone())
                });
                if let Some(name) = table_name {
                    ctx.inner.db_set.expire_blobs_for_row(inst, &name, rowid);
                }
            }
        }
        Ok(())
    }

    /// `sqlite3_blob_close(pBlob)`: `sqlite3_finalize()` of the statement.
    pub(crate) fn close(mut self, ctx: &mut ExecContext<'_>) -> Result<()> {
        if let Some(vm) = self.vm.take() {
            self.finalize_vm(ctx, vm);
        }
        Ok(())
    }
}

/// `(serial type, offset, length)` of column `col_idx` in `record`; `None` when the record
/// has fewer columns.
fn record_column_span(record: &[u8], col_idx: usize) -> Result<Option<(u64, usize, usize)>> {
    if record.is_empty() {
        return Ok(None);
    }
    let (hdr_u64, mut hdr_pos) = sqliters_types::get_varint(record)?;
    let hdr_len =
        usize::try_from(hdr_u64).map_err(|_| SqliteError::corrupt("record header length overflow"))?;
    if hdr_len > record.len() || hdr_len < hdr_pos {
        return Err(SqliteError::corrupt("record header length out of bounds"));
    }
    let mut body = hdr_len;
    let mut cur = 0usize;
    while hdr_pos < hdr_len {
        let (st, n) = sqliters_types::get_varint(&record[hdr_pos..hdr_len])?;
        hdr_pos += n;
        let len = sqliters_types::serial_type_len(st)?;
        let end = body
            .checked_add(len)
            .filter(|e| *e <= record.len())
            .ok_or_else(|| SqliteError::corrupt("record column extends past payload"))?;
        if cur == col_idx {
            return Ok(Some((st, body, len)));
        }
        body = end;
        cur += 1;
    }
    Ok(None)
}
