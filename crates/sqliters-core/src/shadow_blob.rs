//! The incremental BLOB I/O a virtual-table module performs on its shadow tables
//! (`sqlite3_blob_open()` / `sqlite3_blob_reopen()` / `sqlite3_blob_read()` /
//! `sqlite3_blob_write()` of `sqlite/src/vdbeblob.c`; the callers are `fts5DataRead()` in
//! fts5_index.c and `nodeAcquire()` / `nodeWrite()` in rtree.c).
//!
//! C opens the handle once and keeps it: `sqlite3_blob_open()` locates the table and checks
//! it (vdbeblob.c:154-248), later rows are reached by `sqlite3_blob_reopen()`, which only
//! seeks (`blobSeekToRow()`, vdbeblob.c:54-116) and which fails with SQLITE_ABORT once the
//! handle's statement expired (schema change). The module's [`ShadowHint`] is that kept handle:
//! it names the table the open checks accepted and the schema stamp it was accepted under; a
//! changed stamp is the expired statement, and the checks run again (a new open).
#![forbid(unsafe_code)]

use sqliters_pager::TransactionState;
use sqliters_syntax::QualifiedName;
use sqliters_types::{DatabaseId, ErrorCode, Pgno, Result, ShadowBlobRead, ShadowHint, SqliteError};

use crate::db_set::{ResolvedRelation, SchemaInstanceId};
use crate::exec_ctx::ExecContext;

/// The table `sqlite3_blob_open()` accepted.
struct BlobTarget {
    db_id: DatabaseId,
    root_pgno: Pgno,
    inst_id: SchemaInstanceId,
}

/// Everything that decides whether the open checks of a handle still hold: any DDL or schema
/// reload changes it (C: the handle's statement expires, sqlite3ExpirePreparedStatements()).
#[inline]
fn open_stamp(ctx: &ExecContext<'_>, db_id: DatabaseId, col_idx: usize, write: bool) -> u64 {
    let Some(slot) = ctx.inner.db_set.slot(db_id) else {
        return 0;
    };
    let sc = &slot.schema;
    let mut h = (ctx.inner.schema_generation).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    h ^= u64::from(sc.schema_cookie).wrapping_mul(0xC2B2_AE3D_27D4_EB4F);
    h = h.rotate_left(17) ^ (sc.tables.len() as u64);
    h = h.rotate_left(13) ^ (sc.indexes.len() as u64);
    h = h.rotate_left(7) ^ slot.schema_instance_id.0;
    h = h.rotate_left(5) ^ (db_id.index() as u64) ^ ((col_idx as u64) << 8);
    h ^= (u64::from(ctx.inner.foreign_keys) << 40)
        ^ (u64::from(ctx.inner.writable_schema) << 41)
        ^ (u64::from(write) << 42);
    h | 1
}

/// `sqlite3_blob_open(db, zDb, zTable, <column col_idx>, iRow, wrFlag)` up to the seek
/// (vdbeblob.c:154-248): the table is located and the checks that fail the open run. The
/// result is remembered in `hint` while the stamp holds.
fn blob_open(
    ctx: &mut ExecContext<'_>,
    db_name: &str,
    table: &str,
    col_idx: usize,
    write: bool,
    hint: &mut ShadowHint,
) -> Result<BlobTarget> {
    // The hint: bits 0..24 = index of the table in the schema, bits 24.. = database slot.
    if hint.slot != u32::MAX {
        let db_id = DatabaseId((hint.slot >> 24) as usize);
        let t_idx = (hint.slot & 0x00FF_FFFF) as usize;
        if hint.stamp == open_stamp(ctx, db_id, col_idx, write)
            && let Some(slot) = ctx.inner.db_set.slot(db_id)
            && slot.schema.loaded
            && let Some(tbl) = slot.schema.tables.get(t_idx)
        {
            return Ok(BlobTarget { db_id, root_pgno: tbl.root_pgno, inst_id: slot.schema_instance_id });
        }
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
    let Some(col) = tbl.columns.get(col_idx) else {
        return Err(SqliteError::new(ErrorCode::Error, format!("no such column: \"{col_idx}\"")));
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
    let slot = ctx.inner.db_set.slot(db_id).ok_or_else(|| SqliteError::misuse("database slot closed"))?;
    let t_idx = slot.schema.tables.iter().position(|t| t.name.eq_ignore_ascii_case(&tbl.name));
    let root_pgno =
        if crate::DatabaseSet::is_catalog_table_in_db(db_id, &tbl.name) { 1 } else { tbl.root_pgno };
    let inst_id = slot.schema_instance_id;
    if let Some(t_idx) = t_idx
        && db_id.index() <= 0xFF
        && t_idx <= 0x00FF_FFFF
        && !crate::DatabaseSet::is_catalog_table_in_db(db_id, &tbl.name)
    {
        hint.slot = ((db_id.index() as u32) << 24) | (t_idx as u32);
        hint.stamp = open_stamp(ctx, db_id, col_idx, write);
    }
    Ok(BlobTarget { db_id, root_pgno, inst_id })
}

/// OP_Transaction of the blob's statement for reading: nothing to do when the running
/// statement already holds a read transaction on the database.
#[inline]
fn begin_read(ctx: &mut ExecContext<'_>, db_id: DatabaseId) -> Result<()> {
    let bit = 1u16.checked_shl(db_id.index() as u32).unwrap_or(0);
    if (ctx.stmt_tx.read_db_mask & bit) == 0
        || ctx
            .inner.db_set
            .slot(db_id)
            .and_then(|s| s.btree.as_ref())
            .is_none_or(|bt| bt.transaction_state() == TransactionState::Open)
    {
        ctx.ensure_read_db(db_id, false)?;
    }
    Ok(())
}

/// OP_Transaction of the blob's statement for writing.
#[inline]
fn begin_write(ctx: &mut ExecContext<'_>, db_id: DatabaseId) -> Result<()> {
    let bit = 1u16.checked_shl(db_id.index() as u32).unwrap_or(0);
    if (ctx.stmt_tx.touched_write_mask & bit) != 0
        && ctx
            .inner.db_set
            .slot(db_id)
            .and_then(|s| s.btree.as_ref())
            .is_some_and(|bt| bt.transaction_state() == TransactionState::Write)
    {
        return Ok(());
    }
    ctx.ensure_write_db(db_id, false)
}

/// The bytes of column `col_idx` of row `rowid` copied into `out` (`sqlite3_blob_reopen()` +
/// `sqlite3_blob_bytes()` + `sqlite3_blob_read()` of the whole value). `false`: no such row,
/// or the value is neither a blob nor text (blobSeekToRow(): "no such rowid", "cannot open
/// value of type ...").
pub(crate) fn shadow_blob_get(
    ctx: &mut ExecContext<'_>,
    db_name: &str,
    table: &str,
    hint: &mut ShadowHint,
    rowid: i64,
    col_idx: usize,
    out: &mut Vec<u8>,
) -> Result<bool> {
    out.clear();
    let target = blob_open(ctx, db_name, table, col_idx, false, hint)?;
    begin_read(ctx, target.db_id)?;
    let Some(bt) = ctx.inner.db_set.slot_mut(target.db_id).and_then(|s| s.btree.as_mut()) else {
        return Ok(false);
    };
    let found = bt.with_table_row_payload(target.root_pgno, rowid, |payload| {
        let Some((st, off, len)) = record_column_span(payload, col_idx)? else {
            return Ok(false);
        };
        if st < 12 {
            return Ok(false);
        }
        out.extend_from_slice(&payload[off..off + len]);
        Ok(true)
    })?;
    Ok(found.unwrap_or(false))
}

/// `sqlite3_blob_reopen()` + `sqlite3_blob_bytes()` and, when the size is `out.len()`,
/// `sqlite3_blob_read()` of the whole value into `out`.
pub(crate) fn shadow_blob_read(
    ctx: &mut ExecContext<'_>,
    db_name: &str,
    table: &str,
    hint: &mut ShadowHint,
    rowid: i64,
    col_idx: usize,
    out: &mut [u8],
) -> Result<ShadowBlobRead> {
    let target = blob_open(ctx, db_name, table, col_idx, false, hint)?;
    begin_read(ctx, target.db_id)?;
    let Some(bt) = ctx.inner.db_set.slot_mut(target.db_id).and_then(|s| s.btree.as_mut()) else {
        return Ok(ShadowBlobRead::NoRow);
    };
    let res = bt.with_table_row_payload(target.root_pgno, rowid, |payload| {
        let Some((st, off, len)) = record_column_span(payload, col_idx)? else {
            return Ok(ShadowBlobRead::NotBlob);
        };
        if st < 12 {
            return Ok(ShadowBlobRead::NotBlob);
        }
        if len == out.len() {
            out.copy_from_slice(&payload[off..off + len]);
        }
        Ok(ShadowBlobRead::Size(len))
    })?;
    Ok(res.unwrap_or(ShadowBlobRead::NoRow))
}

/// `sqlite3_blob_open(.., 1)` + `sqlite3_blob_write()` + `sqlite3_blob_close()`: the bytes
/// are overwritten where they are (`sqlite3BtreePutData()`); no row is counted and no hook
/// runs. `false`: no such row, or the write does not fit the value (vdbeblob.c:
/// blobReadWrite(): "if( iOffset+n>p->nByte ) return SQLITE_ERROR").
#[allow(clippy::too_many_arguments)]
pub(crate) fn shadow_blob_write(
    ctx: &mut ExecContext<'_>,
    db_name: &str,
    table: &str,
    hint: &mut ShadowHint,
    rowid: i64,
    col_idx: usize,
    offset: usize,
    data: &[u8],
) -> Result<bool> {
    let target = blob_open(ctx, db_name, table, col_idx, true, hint)?;
    begin_write(ctx, target.db_id)?;
    let Some(bt) = ctx.inner.db_set.slot_mut(target.db_id).and_then(|s| s.btree.as_mut()) else {
        return Err(SqliteError::new(ErrorCode::Error, "database is not open"));
    };
    let Some((col_off, live_len)) = bt.inspect_table_row_column(target.root_pgno, rowid, col_idx)? else {
        return Ok(false);
    };
    if offset + data.len() > live_len {
        return Ok(false);
    }
    bt.write_table_payload_slice(target.root_pgno, rowid, col_off + offset, data)?;
    // (an open user handle on the row: its statement is expired by the write)
    if !ctx.inner.db_set.open_blobs().is_empty() {
        ctx.inner.db_set.expire_blobs_for_row(target.inst_id, table, rowid);
    }
    Ok(true)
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
