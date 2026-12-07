//! The pre-update hook (`SQLITE_ENABLE_PREUPDATE_HOOK`): the `PreUpdate` structure of
//! vdbeInt.h and the `sqlite3_preupdate_old/new/count/depth/blobwrite()` functions of
//! vdbeapi.c, over the values `sqlite3VdbePreUpdateHook()` (vdbeaux.c) captures.

use std::cell::OnceCell;
use std::sync::Arc;

use crate::error::{ErrorCode, Result, SqliteError};
use crate::record::decode_record_with_encoding;
use crate::value::Value;

/// `SQLITE_INSERT`, `SQLITE_UPDATE`, `SQLITE_DELETE`
pub const PREUPDATE_INSERT: i32 = 18;
pub const PREUPDATE_UPDATE: i32 = 23;
pub const PREUPDATE_DELETE: i32 = 9;

/// The fields of the `Table` the pre-update functions read.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PreUpdateTable {
    /// `nCol`
    pub n_col: i32,
    /// `iPKey`
    pub i_pkey: i32,
    /// `aCol[i].affinity`
    pub affinity: Vec<u8>,
    /// `sqlite3TableColumnToStorage(pTab, i)`
    pub storage: Vec<i32>,
    /// `pPk->aiColumn[]` of a WITHOUT ROWID table (`pPk!=0` in the `PreUpdate`), else `None`
    pub pk_cols: Option<Vec<i32>>,
    /// Per column: `None` when `pCol->iDflt==0`; otherwise the value `sqlite3ValueFromExpr()`
    /// makes of the DEFAULT expression (`None` inside: no value, SQLITE_CORRUPT).
    pub defaults: Vec<Option<Option<Value>>>,
}

/// `struct PreUpdate`: the context of an active pre-update callback.
#[derive(Debug, Clone)]
pub struct PreUpdate {
    /// `op`: `SQLITE_INSERT`, `SQLITE_UPDATE` or `SQLITE_DELETE`
    pub op: i32,
    /// `v->nFrame`
    pub depth: i32,
    /// `iBlobWrite`
    pub blobwrite: i32,
    /// `iKey1`, `iKey2`
    pub key1: i64,
    pub key2: i64,
    /// `pTab`
    pub table: Arc<PreUpdateTable>,
    /// `pCsr->nField`
    pub n_field: i32,
    /// The payload of the row under the cursor (the record `sqlite3_preupdate_old()` unpacks)
    pub old_record: Vec<u8>,
    /// For an INSERT, the record in register `iNewReg`
    pub new_record: Vec<u8>,
    /// For an UPDATE, the registers `iNewReg+1 ..` (one per field of the cursor)
    pub new_regs: Vec<Value>,
    /// The text encoding of the database: the records hold text in it, `sqlite3_value_text()`
    /// of the values `sqlite3_preupdate_old/new()` return converts it to UTF-8.
    pub enc: crate::TextEncoding,
    old_cache: OnceCell<Vec<Value>>,
    new_cache: OnceCell<Vec<Value>>,
}

fn misuse() -> SqliteError {
    SqliteError::new(ErrorCode::Misuse, "bad parameter or other API misuse")
}

fn range() -> SqliteError {
    SqliteError::new(ErrorCode::Range, "column index out of range")
}

impl PreUpdate {
    /// A context; `old_record`, `new_record` and `new_regs` are filled as the operation needs.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        op: i32,
        depth: i32,
        blobwrite: i32,
        key1: i64,
        key2: i64,
        table: Arc<PreUpdateTable>,
        n_field: i32,
        old_record: Vec<u8>,
        new_record: Vec<u8>,
        new_regs: Vec<Value>,
    ) -> PreUpdate {
        PreUpdate {
            op,
            depth,
            blobwrite,
            key1,
            key2,
            table,
            n_field,
            old_record,
            new_record,
            new_regs,
            enc: crate::TextEncoding::Utf8,
            old_cache: OnceCell::new(),
            new_cache: OnceCell::new(),
        }
    }

    /// `sqlite3_preupdate_count()`: "p->pKeyinfo->nKeyField" (`pTab->nCol`)
    pub fn count(&self) -> i32 {
        self.table.n_col
    }

    /// `sqlite3_preupdate_depth()`
    pub fn depth(&self) -> i32 {
        self.depth
    }

    /// `sqlite3_preupdate_blobwrite()`
    pub fn blobwrite(&self) -> i32 {
        self.blobwrite
    }

    /// `sqlite3_preupdate_old(db, iIdx, &pValue)` (vdbeapi.c)
    /// The records are in text encoding `enc` (`sqlite3_value.enc` of the values C returns).
    #[must_use]
    pub fn with_encoding(mut self, enc: crate::TextEncoding) -> PreUpdate {
        self.enc = enc;
        self
    }

    pub fn old(&self, i_idx: i32) -> Result<Value> {
        let t = &*self.table;
        // Test that this call is being made from within an SQLITE_DELETE or SQLITE_UPDATE
        // pre-update callback, and that iIdx is within range.
        if self.op == PREUPDATE_INSERT {
            return Err(misuse());
        }
        let i_store;
        if let Some(pk) = &t.pk_cols {
            // sqlite3TableColumnToIndex(p->pPk, iIdx)
            i_store = pk.iter().position(|&c| c == i_idx).map_or(-1, |i| i as i32);
        } else if i_idx >= t.n_col || i_idx < 0 {
            return Err(misuse());
        } else {
            i_store = t.storage[i_idx as usize];
        }
        if i_store >= self.n_field || i_store < 0 {
            return Err(range());
        }
        if i_idx == t.i_pkey {
            return Ok(Value::Integer(self.key1));
        }
        let rec = self.old_cache.get_or_init(|| decode_record_with_encoding(&self.old_record, self.enc).unwrap_or_default());
        let aff_real = i_idx >= 0 && (i_idx as usize) < t.affinity.len() && t.affinity[i_idx as usize] == b'E';
        match rec.get(i_store as usize) {
            None => {
                // This occurs when the table has been extended using ALTER TABLE ADD COLUMN.
                // The value to return is the default value of the column.
                self.column_default(i_idx)
            }
            Some(Value::Integer(i)) if aff_real => Ok(Value::real(*i as f64)),
            Some(v) => Ok(v.clone()),
        }
    }

    /// `preupdateColumnDefault()` (vdbeapi.c:2333-2375, trunk 0d8421c): the default value of
    /// column `i_idx`, or NULL when the column has none.
    fn column_default(&self, i_idx: i32) -> Result<Value> {
        match self.table.defaults.get(i_idx as usize).and_then(|d| d.as_ref()) {
            Some(Some(v)) => Ok(v.clone()),
            Some(None) => Err(SqliteError::new(ErrorCode::Corrupt, "database disk image is malformed")),
            None => Ok(Value::Null),
        }
    }

    /// `sqlite3_preupdate_new(db, iIdx, &pValue)` (vdbeapi.c)
    pub fn new_value(&self, i_idx: i32) -> Result<Value> {
        let t = &*self.table;
        if self.op == PREUPDATE_DELETE {
            return Err(misuse());
        }
        let i_store;
        if let (Some(pk), true) = (&t.pk_cols, self.op != PREUPDATE_UPDATE) {
            i_store = pk.iter().position(|&c| c == i_idx).map_or(-1, |i| i as i32);
        } else if i_idx >= t.n_col || i_idx < 0 {
            // (C returns SQLITE_MISUSE_BKPT without leaving through preupdate_new_out)
            return Err(misuse());
        } else {
            i_store = t.storage[i_idx as usize];
        }
        if i_store >= self.n_field || i_store < 0 {
            return Err(range());
        }
        if self.op == PREUPDATE_INSERT {
            // For an INSERT, memory cell p->iNewReg contains the serialized record that is
            // being inserted.
            let rec = self.new_cache.get_or_init(|| decode_record_with_encoding(&self.new_record, self.enc).unwrap_or_default());
            if i_idx == t.i_pkey {
                Ok(Value::Integer(self.key2))
            } else {
                match rec.get(i_store as usize) {
                    // vdbeapi.c:2564-2570 (trunk 0d8421c): the transfer optimization copied a
                    // record written before ALTER TABLE ADD COLUMN; return the column default.
                    None => self.column_default(i_idx),
                    Some(Value::Integer(i)) if t.affinity.get(i_idx as usize) == Some(&b'E') => {
                        Ok(Value::real(*i as f64))
                    }
                    Some(v) => Ok(v.clone()),
                }
            }
        } else if i_idx == t.i_pkey {
            Ok(Value::Integer(self.key2))
        } else {
            // For an UPDATE, memory cell (p->iNewReg+1+iStore) contains the required value.
            Ok(self.new_regs.get(i_store as usize).cloned().unwrap_or(Value::Null))
        }
    }
}

/// `sqlite3_preupdate_hook()` callback: `(pPreUpdate, op, zDb, zTbl, iKey1, iKey2)`; the
/// `sqlite3_preupdate_*()` functions are the methods of the first argument.
pub type PreUpdateCallback = Box<dyn FnMut(&PreUpdate, i32, &str, &str, i64, i64) + Send>;
