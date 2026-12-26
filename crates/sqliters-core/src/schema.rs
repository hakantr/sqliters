//! Schema catalog (`sqlite_schema` / `sqlite_master` on Page 1), backed by C's `sqlite3InitCallback`
//! and Lemon `parse.y` in `sqliters-codegen` (`sqlite/src/build.c`, `sqlite/src/prepare.c`).
#![forbid(unsafe_code)]

use std::ops::{Deref, DerefMut};
use std::sync::Arc;

use sqliters_btree::Btree;
use sqliters_codegen::build_tab::{
    LoadedColumn, LoadedIndex, LoadedIndexCol, LoadedTable, LoadedTrigger, SchemaRow,
    parse_imposter_table_snapshot, parse_schema_rows_snapshot,
};
use sqliters_syntax::{ConflictAction, FkAction, TriggerTiming};
use sqliters_types::{
    Collation, CustomCollation, ErrorCode, KeySortOrder, Pgno, Result, SqliteError, TypeAffinity,
    Value, decode_record_with_encoding,
};

use crate::execution_context::CollationRegistry;
use crate::trigger::{TriggerEvent, TriggerSchema};

#[derive(Debug, Clone)]
pub struct ColumnSchema {
    pub name: String,
    pub type_name: String,
    pub affinity: TypeAffinity,
    pub collation: Collation,
    pub custom_collation: Option<String>,
    /// The collation name as the COLLATE clause spells it (`sqlite3ColumnColl`).
    pub collation_spelling: Option<String>,
    pub not_null: Option<ConflictAction>,
    /// Source text of the DEFAULT clause as written in the schema.
    pub default_src: Option<String>,
    /// `None`: ordinary column, `Some(true)`: STORED generated, `Some(false)`: VIRTUAL generated.
    pub generated: Option<bool>,
    pub is_primary_key: bool,
    /// `true` when the column has an inline `UNIQUE` column constraint (`COLFLAG_UNIQUE` in `sqliteInt.h`).
    pub is_unique: bool,
    /// 1-based position within PRIMARY KEY (`0` if not part of PK), matching `PRAGMA table_info`.
    pub pk_order: usize,
}

impl ColumnSchema {
    pub fn collation_name(&self) -> &str {
        if let Some(ref cname) = self.custom_collation {
            cname.as_str()
        } else {
            match self.collation {
                Collation::Binary => "BINARY",
                Collation::NoCase => "NOCASE",
                Collation::RTrim => "RTRIM",
            }
        }
    }

    pub fn key_sort_order(&self, desc: bool, nulls_last: bool) -> KeySortOrder {
        KeySortOrder {
            desc,
            nulls_last,
            collation: self.collation,
            custom_collation: self
                .custom_collation
                .as_deref()
                .map(CustomCollation::unbound),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ForeignKeySchema {
    pub id: usize,
    pub from_cols: Vec<usize>,
    pub from_col_names: Vec<String>,
    pub ref_table: String,
    pub ref_cols: Option<Vec<String>>,
    pub on_delete: FkAction,
    pub on_update: FkAction,
    pub deferred: bool,
}

/// Table-level `sqlite_stat1` statistics (`pTable->nRowLogEst`, `pTable->szTabRow`, `TF_HasStat1`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableStat1 {
    pub n_rows: u64,
    pub n_row_log_est: i16,
    pub sz_tab_row: Option<i16>,
    pub has_stat1: bool,
}

impl Default for TableStat1 {
    fn default() -> Self {
        Self {
            n_rows: 1_048_576,
            n_row_log_est: 200,
            sz_tab_row: None,
            has_stat1: false,
        }
    }
}

/// Index-level `sqlite_stat1` statistics (`pIndex->aiRowLogEst`, `bUnordered`, `noSkipScan`, `szIdxRow`, `hasStat1`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexStat1 {
    pub int_values: Vec<u64>,
    pub row_log_est: Vec<i16>,
    pub unordered: bool,
    pub no_skip_scan: bool,
    pub sz_idx_row: Option<i16>,
    pub has_stat1: bool,
}

/// `sqlite3Config.bExtraSchemaChecks` (`SQLITE_TESTCTRL_EXTRA_SCHEMA_CHECKS`): on by default.
static EXTRA_SCHEMA_CHECKS: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(true);

/// Sets `sqlite3Config.bExtraSchemaChecks` (the "invalid rootpage" checks of `sqlite3InitCallback`).
pub fn set_extra_schema_checks(on: bool) {
    EXTRA_SCHEMA_CHECKS.store(on, std::sync::atomic::Ordering::Relaxed);
    sqliters_codegen::build_tab::set_extra_schema_checks(on);
}

pub(crate) fn extra_schema_checks() -> bool {
    EXTRA_SCHEMA_CHECKS.load(std::sync::atomic::Ordering::Relaxed)
}

/// Computes `10 * log2(x)` matching `sqlite3LogEst` (`sqlite/src/util.c:2082-2099`).
pub fn sqlite_log_est(mut x: u64) -> i16 {
    const A: [i16; 8] = [0, 2, 3, 5, 6, 7, 8, 9];
    let mut y: i16 = 40;
    if x < 8 {
        if x < 2 {
            return 0;
        }
        while x < 8 {
            y -= 10;
            x <<= 1;
        }
    } else {
        let i = 60i16 - (x.leading_zeros() as i16);
        y += i * 10;
        x >>= i as u32;
    }
    A[(x & 7) as usize] + y - 10
}

/// Decodes a `sqlite_stat1.stat` string matching `decodeIntArray` (`sqlite/src/analyze.c:1520-1580`).
pub fn decode_stat1_string(stat_str: &str, n_out: usize) -> IndexStat1 {
    let bytes = stat_str.as_bytes();
    let mut pos = 0usize;
    let mut int_values = vec![0u64; n_out];
    let mut row_log_est = vec![0i16; n_out];
    let mut i = 0usize;

    while pos < bytes.len() {
        let mut v: u64 = 0;
        while pos < bytes.len() && bytes[pos].is_ascii_digit() {
            v = v
                .wrapping_mul(10)
                .wrapping_add(u64::from(bytes[pos] - b'0'));
            pos += 1;
        }
        if i < n_out {
            int_values[i] = v;
            row_log_est[i] = sqlite_log_est(v);
            i += 1;
        }
        if pos < bytes.len() && bytes[pos] == b' ' {
            pos += 1;
        } else {
            break;
        }
    }

    while i < n_out {
        if i > 0 {
            int_values[i] = int_values[i - 1];
            row_log_est[i] = row_log_est[i - 1];
        } else {
            int_values[i] = 0;
            row_log_est[i] = 0;
        }
        i += 1;
    }

    let mut unordered = false;
    let mut no_skip_scan = false;
    let mut sz_idx_row = None;

    while pos < bytes.len() {
        let rest = &stat_str[pos..];
        if rest.starts_with("unordered") {
            unordered = true;
        } else if let Some(after_sz) = rest.strip_prefix("sz=") {
            let after_bytes = after_sz.as_bytes();
            if !after_bytes.is_empty() && after_bytes[0].is_ascii_digit() {
                let mut sz: i64 = 0;
                let mut k = 0usize;
                while k < after_bytes.len() && after_bytes[k].is_ascii_digit() {
                    sz = sz
                        .saturating_mul(10)
                        .saturating_add(i64::from(after_bytes[k] - b'0'));
                    k += 1;
                }
                if sz < 2 {
                    sz = 2;
                }
                sz_idx_row = Some(sqlite_log_est(sz as u64));
            }
        } else if rest.starts_with("noskipscan") {
            no_skip_scan = true;
        }
        while pos < bytes.len() && bytes[pos] != b' ' {
            pos += 1;
        }
        while pos < bytes.len() && bytes[pos] == b' ' {
            pos += 1;
        }
    }

    IndexStat1 {
        int_values,
        row_log_est,
        unordered,
        no_skip_scan,
        sz_idx_row,
        has_stat1: true,
    }
}

#[derive(Debug, Clone)]
pub struct TableSchema {
    pub schema_rowid: i64,
    pub name: String,
    pub root_pgno: Pgno,
    pub columns: Vec<ColumnSchema>,
    /// Index of the `INTEGER PRIMARY KEY` column that aliases the B+Tree `rowid`, if any (`iPKey` in `sqliteInt.h`).
    pub rowid_alias_col: Option<usize>,
    pub rowid_pk_conflict: ConflictAction,
    pub autoincrement: bool,
    pub without_rowid: bool,
    /// Deduplicated `PRIMARY KEY` columns in PK key order for `WITHOUT ROWID` tables (`pPk->aiColumn[0..nKeyCol]`).
    pub without_rowid_pk_cols: Vec<IndexedColSchema>,
    /// Non-VIRTUAL non-PK column indices in table declaration order stored after `without_rowid_pk_cols` in `root_pgno`.
    pub without_rowid_extra_cols: Vec<usize>,
    pub without_rowid_pk_conflict: ConflictAction,
    pub without_rowid_pk_autoindex_name: String,
    pub strict: bool,
    pub foreign_keys: Vec<ForeignKeySchema>,
    pub raw_sql: String,
    pub stat1: TableStat1,
    pub without_rowid_pk_stat1: Option<IndexStat1>,
    /// Built by a CREATE TABLE in `SQLITE_TESTCTRL_IMPOSTER` mode: the `db->init.imposterTable`
    /// it was built with (2 and above: read-only), 0 for other tables.
    pub imposter: u8,
}

impl TableSchema {
    /// Built-in descriptor for `sqlite_schema` / `sqlite_master` stored on root page 1.
    pub fn sqlite_schema_table() -> Self {
        let mk_col = |name: &str, ty: &str, aff: TypeAffinity| ColumnSchema {
            name: name.to_owned(),
            type_name: ty.to_owned(),
            affinity: aff,
            collation: Collation::Binary,
            custom_collation: None,
            collation_spelling: None,
            not_null: None,
            default_src: None,
            generated: None,
            is_primary_key: false,
            is_unique: false,
            pk_order: 0,
        };
        Self {
            schema_rowid: 0,
            name: "sqlite_schema".to_owned(),
            root_pgno: 1,
            columns: vec![
                mk_col("type", "TEXT", TypeAffinity::Text),
                mk_col("name", "TEXT", TypeAffinity::Text),
                mk_col("tbl_name", "TEXT", TypeAffinity::Text),
                mk_col("rootpage", "INT", TypeAffinity::Integer),
                mk_col("sql", "TEXT", TypeAffinity::Text),
            ],
            rowid_alias_col: None,
            rowid_pk_conflict: ConflictAction::Abort,
            autoincrement: false,
            without_rowid: false,
            without_rowid_pk_cols: Vec::new(),
            without_rowid_extra_cols: Vec::new(),
            without_rowid_pk_conflict: ConflictAction::Abort,
            without_rowid_pk_autoindex_name: String::new(),
            strict: false,
            foreign_keys: Vec::new(),
            raw_sql: "CREATE TABLE sqlite_schema(type text,name text,tbl_name text,rootpage int,sql text)".to_owned(),
            stat1: TableStat1::default(),
            without_rowid_pk_stat1: None,
            imposter: 0,
        }
    }

    pub fn find_column(&self, name: &str) -> Option<(usize, &ColumnSchema)> {
        self.columns
            .iter()
            .enumerate()
            .find(|(_, c)| c.name.eq_ignore_ascii_case(name))
    }

    /// Maps a 0-based logical table column index (`col_idx`) to its physical record slot in
    /// `root_pgno`.
    pub fn physical_record_slot(&self, col_idx: usize) -> usize {
        if !self.without_rowid {
            return col_idx;
        }
        if let Some(pk_pos) = self
            .without_rowid_pk_cols
            .iter()
            .position(|ic| ic.col_idx == Some(col_idx))
        {
            return pk_pos;
        }
        if let Some(extra_pos) = self
            .without_rowid_extra_cols
            .iter()
            .position(|&ci| ci == col_idx)
        {
            return self.without_rowid_pk_cols.len() + extra_pos;
        }
        col_idx
    }
}

#[derive(Debug, Clone)]
pub struct IndexedColSchema {
    pub col_idx: Option<usize>,
    pub is_expr: bool,
    pub name: String,
    pub sort_order: KeySortOrder,
}

#[derive(Debug, Clone)]
pub struct IndexSchema {
    pub schema_rowid: i64,
    pub name: String,
    pub table_name: String,
    pub root_pgno: Pgno,
    pub unique: bool,
    pub conflict: ConflictAction,
    pub columns: Vec<IndexedColSchema>,
    pub has_where: bool,
    pub is_autoindex: bool,
    /// `"pk"` (PRIMARY KEY), `"u"` (UNIQUE), or `"c"` (CREATE INDEX), matching `PRAGMA index_list`.
    pub origin: &'static str,
    pub raw_sql: Option<String>,
    pub table_without_rowid: bool,
    /// Non-redundant PK columns appended after `columns` on secondary indexes of `WITHOUT ROWID` tables.
    pub trailing_pk_cols: Vec<IndexedColSchema>,
    pub stat1: Option<IndexStat1>,
}

impl IndexSchema {
    /// Returns the full `KeySortOrder` slice for the on-disk Index B-Tree record.
    pub fn key_sort_orders(&self) -> Vec<KeySortOrder> {
        let mut orders: Vec<KeySortOrder> =
            self.columns.iter().map(|c| c.sort_order.clone()).collect();
        if self.table_without_rowid {
            orders.extend(self.trailing_pk_cols.iter().map(|c| c.sort_order.clone()));
        } else {
            orders.push(KeySortOrder::default());
        }
        orders
    }
}

/// View entry loaded from `sqlite_schema` / `sqlite_temp_schema` (`type = 'view'`, `rootpage = 0`).
#[derive(Debug, Clone)]
pub struct ViewSchema {
    pub schema_rowid: i64,
    pub name: String,
    pub columns: Option<Vec<String>>,
    pub raw_sql: String,
}

/// Virtual table catalog definition loaded lazily from `sqlite_schema` (`type = 'table'`, `rootpage = 0`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VirtualTableDef {
    pub schema_rowid: i64,
    pub name: String,
    pub module_name: String,
    pub args: Vec<String>,
    pub sql: String,
}

/// Complete in-memory catalog of tables, indexes, views, and triggers loaded from `sqlite_schema` (Page 1).
#[derive(Debug, Clone, Default)]
pub struct SchemaData {
    pub tables: Vec<TableSchema>,
    pub virtual_tables: Vec<VirtualTableDef>,
    pub indexes: Vec<IndexSchema>,
    pub views: Vec<ViewSchema>,
    pub triggers: Vec<TriggerSchema>,
    pub schema_cookie: u32,
    pub loaded: bool,
    /// The rows of `sqlite_stat1` (tbl, idx, stat) in the order `sqlite3AnalysisLoad()` reads
    /// them, as last read by [`Schema::reload_stat1`].
    pub stat1_rows: Vec<(String, Option<String>, String)>,
    /// Column COLLATE names visited by `sqlite3InitCallback`, in catalog order.
    pub(crate) c_collation_entries: Vec<String>,
}

/// Copy-on-write handle over [`SchemaData`] so cloning a schema (for snapshots / transactions) is `O(1)`.
#[derive(Debug, Clone, Default)]
pub struct Schema(Arc<SchemaData>);

impl Deref for Schema {
    type Target = SchemaData;
    #[inline]
    fn deref(&self) -> &SchemaData {
        &self.0
    }
}

impl DerefMut for Schema {
    #[inline]
    fn deref_mut(&mut self) -> &mut SchemaData {
        Arc::make_mut(&mut self.0)
    }
}

impl SchemaData {
    /// `tblHash.count + idxHash.count + trigHash.count` of C's schema (see `SQLITE_LIMIT_SCHEMA`).
    pub fn c_object_count(&self) -> usize {
        1 + self.tables.len()
            + self.views.len()
            + self.virtual_tables.len()
            + self.indexes.len()
            + self.triggers.len()
    }
}

/// `sqlite3InitCallback()`: "too many schema objects" once a schema holds more than
/// `SQLITE_LIMIT_SCHEMA` tables, indexes and triggers.
pub(crate) fn c_schema_limit_error(n_objects: usize, limit: i32) -> Option<SqliteError> {
    if n_objects as i64 <= i64::from(limit) {
        return None;
    }
    let code = if limit < 1 {
        ErrorCode::Error
    } else {
        ErrorCode::Abort
    };
    Some(SqliteError::new(code, "too many schema objects"))
}

thread_local! {
    /// A schema load called `sqlite3InitCallback()` for at least one `sqlite_schema` row.
    static INIT_CALLBACK_RAN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static SCHEMA_SQL_LENGTH_LIMIT: std::cell::Cell<i32> = const { std::cell::Cell::new(1_000_000_000) };
    static SCHEMA_COLUMN_LIMIT: std::cell::Cell<i32> = const { std::cell::Cell::new(2_000) };
}

pub(crate) fn set_init_callback_ran(ran: bool) {
    INIT_CALLBACK_RAN.with(|c| c.set(ran));
}

pub(crate) fn init_callback_ran() -> bool {
    INIT_CALLBACK_RAN.with(std::cell::Cell::get)
}

pub(crate) fn set_schema_sql_length_limit(limit: i32) {
    SCHEMA_SQL_LENGTH_LIMIT.with(|c| c.set(limit));
}

fn schema_sql_length_limit() -> i32 {
    SCHEMA_SQL_LENGTH_LIMIT.with(std::cell::Cell::get)
}

pub(crate) fn set_schema_column_limit(limit: i32) {
    SCHEMA_COLUMN_LIMIT.with(|c| c.set(limit));
}

fn schema_column_limit() -> i32 {
    SCHEMA_COLUMN_LIMIT.with(std::cell::Cell::get)
}

#[allow(non_upper_case_globals)]
fn conflict_from_oe(oe: u8) -> ConflictAction {
    use sqliters_codegen::consts::{OE_Fail, OE_Ignore, OE_Replace, OE_Rollback};
    match i32::from(oe) {
        OE_Rollback => ConflictAction::Rollback,
        OE_Fail => ConflictAction::Fail,
        OE_Ignore => ConflictAction::Ignore,
        OE_Replace => ConflictAction::Replace,
        _ => ConflictAction::Abort,
    }
}

#[allow(non_upper_case_globals)]
fn fk_action_from_oe(oe: u8) -> FkAction {
    use sqliters_codegen::consts::{OE_Cascade, OE_Restrict, OE_SetDflt, OE_SetNull};
    match i32::from(oe) {
        OE_SetNull => FkAction::SetNull,
        OE_SetDflt => FkAction::SetDefault,
        OE_Cascade => FkAction::Cascade,
        OE_Restrict => FkAction::Restrict,
        _ => FkAction::NoAction,
    }
}

fn affinity_from_c(aff: u8) -> TypeAffinity {
    match aff {
        0x41 => TypeAffinity::Blob,
        0x42 => TypeAffinity::Text,
        0x43 => TypeAffinity::Numeric,
        0x44 => TypeAffinity::Integer,
        0x45 => TypeAffinity::Real,
        _ => TypeAffinity::Blob,
    }
}

fn split_collation(name: &str) -> (Collation, Option<String>) {
    if name.eq_ignore_ascii_case("BINARY") || name.is_empty() {
        (Collation::Binary, None)
    } else if name.eq_ignore_ascii_case("NOCASE") {
        (Collation::NoCase, None)
    } else if name.eq_ignore_ascii_case("RTRIM") {
        (Collation::RTrim, None)
    } else {
        (Collation::Binary, Some(name.to_owned()))
    }
}

fn convert_loaded_col(c: LoadedColumn) -> ColumnSchema {
    let (collation, custom_collation, collation_spelling) = match c.collation {
        Some(ref name) => {
            let (coll, custom) = split_collation(name);
            (coll, custom, Some(name.clone()))
        }
        None => (Collation::Binary, None, None),
    };
    let not_null = (c.not_null != 0).then(|| conflict_from_oe(c.not_null));
    ColumnSchema {
        name: c.name,
        type_name: c.type_name,
        affinity: affinity_from_c(c.affinity),
        collation,
        custom_collation,
        collation_spelling,
        not_null,
        default_src: c.default_src,
        generated: c.generated,
        is_primary_key: c.is_primary_key,
        is_unique: c.is_unique,
        pk_order: c.pk_order,
    }
}

fn convert_loaded_idx_col(ic: LoadedIndexCol) -> IndexedColSchema {
    let (collation, custom_name) = split_collation(&ic.collation);
    IndexedColSchema {
        col_idx: ic.col_idx,
        is_expr: ic.is_expr,
        name: ic.name,
        sort_order: KeySortOrder {
            desc: ic.desc,
            nulls_last: false,
            collation,
            custom_collation: custom_name.as_deref().map(CustomCollation::unbound),
        },
    }
}

fn convert_loaded_table(t: LoadedTable) -> TableSchema {
    let columns: Vec<ColumnSchema> = t.columns.into_iter().map(convert_loaded_col).collect();
    let foreign_keys: Vec<ForeignKeySchema> = t
        .foreign_keys
        .into_iter()
        .enumerate()
        .map(|(id, fk)| {
            let from_col_names = fk
                .from_cols
                .iter()
                .map(|&ci| columns.get(ci).map(|c| c.name.clone()).unwrap_or_default())
                .collect();
            ForeignKeySchema {
                id,
                from_cols: fk.from_cols,
                from_col_names,
                ref_table: fk.to_table,
                ref_cols: fk.to_cols,
                on_delete: fk_action_from_oe(fk.on_delete),
                on_update: fk_action_from_oe(fk.on_update),
                deferred: fk.initially_deferred,
            }
        })
        .collect();
    TableSchema {
        schema_rowid: t.schema_rowid,
        name: t.name,
        root_pgno: t.root_pgno,
        columns,
        rowid_alias_col: t.rowid_alias_col,
        rowid_pk_conflict: conflict_from_oe(t.rowid_pk_conflict),
        autoincrement: t.autoincrement,
        without_rowid: t.without_rowid,
        without_rowid_pk_cols: t
            .without_rowid_pk_cols
            .into_iter()
            .map(convert_loaded_idx_col)
            .collect(),
        without_rowid_extra_cols: t.without_rowid_extra_cols,
        without_rowid_pk_conflict: conflict_from_oe(t.without_rowid_pk_conflict),
        without_rowid_pk_autoindex_name: t.without_rowid_pk_autoindex_name,
        strict: t.strict,
        foreign_keys,
        raw_sql: t.raw_sql,
        stat1: TableStat1::default(),
        without_rowid_pk_stat1: None,
        imposter: t.imposter,
    }
}

fn convert_loaded_index(ix: LoadedIndex) -> IndexSchema {
    IndexSchema {
        schema_rowid: ix.schema_rowid,
        name: ix.name,
        table_name: ix.table_name,
        root_pgno: ix.root_pgno,
        unique: ix.unique,
        conflict: conflict_from_oe(ix.conflict),
        columns: ix.columns.into_iter().map(convert_loaded_idx_col).collect(),
        has_where: ix.has_where,
        is_autoindex: ix.is_autoindex,
        origin: ix.origin,
        raw_sql: ix.raw_sql,
        table_without_rowid: ix.table_without_rowid,
        trailing_pk_cols: ix
            .trailing_pk_cols
            .into_iter()
            .map(convert_loaded_idx_col)
            .collect(),
        stat1: None,
    }
}

fn convert_loaded_trigger(tr: LoadedTrigger) -> TriggerSchema {
    let timing = match tr.timing {
        2 => TriggerTiming::After,
        3 => TriggerTiming::InsteadOf,
        _ => TriggerTiming::Before,
    };
    let event = if tr.op == sqliters_codegen::tk::TK_DELETE {
        TriggerEvent::Delete
    } else if tr.op == sqliters_codegen::tk::TK_UPDATE {
        TriggerEvent::Update(tr.update_cols)
    } else {
        TriggerEvent::Insert
    };
    TriggerSchema {
        schema_rowid: tr.schema_rowid,
        name: tr.name,
        tbl_name: tr.tbl_name,
        on_table_schema: tr.on_table_schema,
        target_schema_instance_id: None,
        detached_to_temp: false,
        is_orphan: false,
        timing,
        event,
        raw_sql: tr.raw_sql,
    }
}

fn decode_schema_row_entry(
    rowid: i64,
    payload: &[u8],
    enc: sqliters_types::TextEncoding,
    where_selects: bool,
) -> Result<Option<(i64, SchemaRow)>> {
    let cols = decode_record_with_encoding(payload, enc)?;
    if where_selects && matches!(cols.first(), None | Some(Value::Null)) {
        return Ok(None);
    }
    let col_text = |v: &Value| match v {
        Value::Blob(b) | Value::RawText(b) => String::from_utf8_lossy(b).into_owned(),
        other => other.as_str().unwrap_or("").to_owned(),
    };
    let ty = cols.first().map(col_text).unwrap_or_default();
    let name_null = matches!(cols.get(1), None | Some(Value::Null));
    let name = cols.get(1).map(col_text).unwrap_or_default();
    let tbl_name = cols.get(2).map(col_text).unwrap_or_default();
    let root_null = matches!(cols.get(3), None | Some(Value::Null));
    let (rootpage, root_invalid) = match cols.get(3) {
        Some(Value::Integer(i)) => match u32::try_from(*i) {
            Ok(v) => (v, false),
            Err(_) => (*i as u32, true),
        },
        Some(Value::Text(t)) => {
            let trimmed = t.trim();
            let valid = t.bytes().all(|b| b.is_ascii_digit())
                && t.parse::<u64>()
                    .map_or(t.is_empty(), |v| v <= u64::from(u32::MAX));
            (trimmed.parse::<u32>().unwrap_or(0), !valid)
        }
        Some(other) => (other.as_i64().unwrap_or(0) as u32, !root_null),
        None => (0, false),
    };
    let (sql, sql_raw) = match cols.get(4) {
        Some(Value::Text(t)) => {
            let s = t.split('\0').next().unwrap_or("").to_owned();
            (Some(s), None)
        }
        Some(Value::Blob(b)) | Some(Value::RawText(b)) => {
            let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
            let slice = &b[..end];
            let s = String::from_utf8_lossy(slice).into_owned();
            let raw = std::str::from_utf8(slice).is_err().then(|| slice.to_vec());
            (Some(s), raw)
        }
        _ => (None, None),
    };
    Ok(Some((
        rowid,
        SchemaRow {
            ty,
            name,
            tbl_name,
            rootpage,
            sql,
            sql_raw,
            name_null,
            root_null,
            root_invalid,
        },
    )))
}

impl Schema {
    #[inline]
    pub fn from_data(data: SchemaData) -> Self {
        Self(Arc::new(data))
    }

    pub fn is_schema_table_name(name: &str) -> bool {
        name.eq_ignore_ascii_case("sqlite_schema")
            || name.eq_ignore_ascii_case("sqlite_master")
            || name.eq_ignore_ascii_case("sqlite_temp_schema")
            || name.eq_ignore_ascii_case("sqlite_temp_master")
    }

    pub fn is_temp_schema_table_name(name: &str) -> bool {
        name.eq_ignore_ascii_case("sqlite_temp_schema")
            || name.eq_ignore_ascii_case("sqlite_temp_master")
    }

    pub fn find_table(&self, name: &str) -> Option<TableSchema> {
        if Self::is_temp_schema_table_name(name) {
            let mut tbl = TableSchema::sqlite_schema_table();
            tbl.name = "sqlite_temp_schema".to_owned();
            tbl.root_pgno = 0;
            return Some(tbl);
        }
        if Self::is_schema_table_name(name) {
            return Some(TableSchema::sqlite_schema_table());
        }
        self.tables
            .iter()
            .find(|t| t.name.eq_ignore_ascii_case(name))
            .cloned()
    }

    pub fn find_user_table(&self, name: &str) -> Option<&TableSchema> {
        self.tables
            .iter()
            .find(|t| t.name.eq_ignore_ascii_case(name))
    }

    pub fn find_virtual_table(&self, name: &str) -> Option<&VirtualTableDef> {
        self.virtual_tables
            .iter()
            .find(|vt| vt.name.eq_ignore_ascii_case(name))
    }

    pub fn find_view(&self, name: &str) -> Option<&ViewSchema> {
        self.views
            .iter()
            .find(|v| v.name.eq_ignore_ascii_case(name))
    }

    pub fn find_index(&self, name: &str) -> Option<&IndexSchema> {
        self.indexes
            .iter()
            .find(|idx| idx.name.eq_ignore_ascii_case(name))
    }

    pub fn indexes_for_table(&self, table_name: &str) -> Vec<IndexSchema> {
        self.indexes
            .iter()
            .filter(|idx| idx.table_name.eq_ignore_ascii_case(table_name))
            .cloned()
            .collect()
    }

    pub fn find_trigger(&self, name: &str) -> Option<&TriggerSchema> {
        self.triggers
            .iter()
            .find(|tr| tr.is_active() && tr.name.eq_ignore_ascii_case(name))
    }

    /// Re-binds all custom collation comparators on tables and indexes in this schema against `collations`.
    pub fn rebind_collations(&mut self, collations: &CollationRegistry) {
        let has_custom = collations.get_custom("BINARY").is_some()
            || self.tables.iter().any(|t| {
                t.without_rowid_pk_cols
                    .iter()
                    .any(|ic| ic.sort_order.custom_collation.is_some())
            })
            || self.indexes.iter().any(|idx| {
                idx.columns
                    .iter()
                    .any(|ic| ic.sort_order.custom_collation.is_some())
                    || idx
                        .trailing_pk_cols
                        .iter()
                        .any(|ic| ic.sort_order.custom_collation.is_some())
            });
        if !has_custom {
            return;
        }
        let data = Arc::make_mut(&mut self.0);
        for tbl in &mut data.tables {
            rebind_table_collations(tbl, collations);
        }
        for idx in &mut data.indexes {
            rebind_index_collations(idx, collations);
        }
    }

    pub fn ensure_fresh_in_tx_for_schema(
        &mut self,
        btree: &mut Btree,
        db_schema_name: &str,
    ) -> Result<()> {
        self.ensure_fresh_with_rows(btree, db_schema_name, None)
    }

    pub(crate) fn ensure_fresh_with_rows(
        &mut self,
        btree: &mut Btree,
        db_schema_name: &str,
        pre: Option<&crate::db_set::LoadRows>,
    ) -> Result<()> {
        let cur_cookie = btree.pager().header().schema_cookie;
        if !self.loaded || self.schema_cookie != cur_cookie {
            *self = Self::load_rows(btree, Some(db_schema_name), false, pre)?;
        }
        Ok(())
    }

    /// Loads the schema catalog from Page 1 (`sqlite_schema`).
    pub fn load(btree: &mut Btree) -> Result<Self> {
        Self::load_for_schema(btree, None)
    }

    pub(crate) fn load_with_rows(
        btree: &mut Btree,
        db_schema_name: Option<&str>,
        pre: &crate::db_set::LoadRows,
    ) -> Result<Self> {
        Self::load_rows(btree, db_schema_name, false, Some(pre))
    }

    pub fn load_for_schema(btree: &mut Btree, db_schema_name: Option<&str>) -> Result<Self> {
        Self::load_rows(btree, db_schema_name, false, None)
    }

    pub fn load_for_parse_schema(btree: &mut Btree, db_schema_name: Option<&str>) -> Result<Self> {
        Self::load_rows(btree, db_schema_name, true, None)
    }

    fn load_rows(
        btree: &mut Btree,
        db_schema_name: Option<&str>,
        where_selects: bool,
        pre: Option<&crate::db_set::LoadRows>,
    ) -> Result<Self> {
        let need_read_tx =
            pre.is_none() && btree.transaction_state() == sqliters_pager::TransactionState::Open;
        if need_read_tx {
            btree.begin_read()?;
        }
        btree.init_schema_cache_size();
        if db_schema_name.is_some_and(|n| n.eq_ignore_ascii_case("main"))
            && btree.pager().header().schema_format >= 4
        {
            btree.pager_mut().set_legacy_file_format(false);
        }

        let res = if btree.pager().page_count() == 0 {
            Ok(Self::from_data(SchemaData {
                tables: Vec::new(),
                virtual_tables: Vec::new(),
                indexes: Vec::new(),
                views: Vec::new(),
                triggers: Vec::new(),
                schema_cookie: btree.pager().header().schema_cookie,
                loaded: true,
                stat1_rows: Vec::new(),
                c_collation_entries: Vec::new(),
            }))
        } else {
            Self::load_inner(btree, db_schema_name, where_selects, pre)
        };

        if need_read_tx {
            let _ = btree.end_read_if_unused();
        }
        res
    }

    /// `OP_ParseSchema` fast path for a single newly created table (`tbl_name='%q' AND type!='trigger'`).
    pub fn parse_created_table(&mut self, btree: &mut Btree, tbl_name: &str) -> Result<bool> {
        let enc = btree.encoding();
        let mut selected: Vec<(i64, SchemaRow)> = Vec::new();
        let mut saw_table = false;
        for (rowid, payload) in scan_table_incremental(btree, 1)? {
            let Some((_, row)) = decode_schema_row_entry(rowid, &payload, enc, true)? else {
                continue;
            };
            if row.tbl_name != tbl_name || row.ty == "trigger" {
                continue;
            }
            if row.ty == "table" && row.sql.is_some() && !saw_table {
                saw_table = true;
                selected.push((rowid, row));
            } else if row.ty == "index" && row.sql.is_none() {
                selected.push((rowid, row));
            } else {
                return Ok(false);
            }
        }
        if !saw_table || self.find_user_table(tbl_name).is_some() {
            return Ok(false);
        }
        let format = btree.pager().header().schema_format as u8;
        let max_page = btree.pager().page_count();
        let Ok(snap) = parse_schema_rows_snapshot(
            selected,
            "main",
            format,
            btree.writable_schema(),
            btree.pager().is_readonly(),
            schema_sql_length_limit(),
            schema_column_limit(),
            max_page,
        ) else {
            return Ok(false);
        };
        if snap.tables.len() != 1 {
            return Ok(false);
        }
        let tbl = convert_loaded_table(snap.tables.into_iter().next().expect("checked"));
        let new_indexes: Vec<IndexSchema> = snap
            .indexes
            .into_iter()
            .map(convert_loaded_index)
            .collect();
        self.c_collation_entries.extend(snap.c_collation_entries);
        self.tables.push(tbl);
        self.indexes.extend(new_indexes);
        self.schema_cookie = btree.pager().header().schema_cookie;
        self.loaded = true;
        Ok(true)
    }

    fn load_inner(
        btree: &mut Btree,
        db_schema_name: Option<&str>,
        where_selects: bool,
        pre: Option<&crate::db_set::LoadRows>,
    ) -> Result<Self> {
        INIT_CALLBACK_RAN.with(|c| c.set(false));
        let format = btree.pager().header().schema_format as u8;
        if i32::from(format) > sqliters_codegen::consts::SQLITE_MAX_FILE_FORMAT {
            return Err(SqliteError::new(ErrorCode::Error, "unsupported file format"));
        }
        let enc = btree.encoding();
        let writable_schema = btree.writable_schema();
        let raw_rows = match pre {
            Some(p) => p.raw.clone(),
            None => scan_table_incremental(btree, 1)?,
        };
        let mut schema_rows = Vec::with_capacity(raw_rows.len());
        for (rowid, payload) in raw_rows {
            INIT_CALLBACK_RAN.with(|c| c.set(true));
            if let Some(entry) = decode_schema_row_entry(rowid, &payload, enc, where_selects)? {
                schema_rows.push(entry);
            }
        }
        let max_page = btree.pager().page_count();
        let snap = parse_schema_rows_snapshot(
            schema_rows,
            db_schema_name.unwrap_or("main"),
            format,
            writable_schema,
            btree.pager().is_readonly(),
            schema_sql_length_limit(),
            schema_column_limit(),
            max_page,
        )
        .map_err(|(rc, msg)| SqliteError::with_extended(rc, msg))?;

        let tables = snap.tables.into_iter().map(convert_loaded_table).collect();
        let virtual_tables = snap
            .virtual_tables
            .into_iter()
            .map(|vt| VirtualTableDef {
                schema_rowid: vt.schema_rowid,
                name: vt.name,
                module_name: vt.module_name,
                args: vt.args,
                sql: vt.sql,
            })
            .collect();
        let indexes = snap.indexes.into_iter().map(convert_loaded_index).collect();
        let views = snap
            .views
            .into_iter()
            .map(|v| ViewSchema {
                schema_rowid: v.schema_rowid,
                name: v.name,
                columns: v.columns,
                raw_sql: v.raw_sql,
            })
            .collect();
        let triggers = snap
            .triggers
            .into_iter()
            .map(convert_loaded_trigger)
            .collect();

        let mut schema = Self::from_data(SchemaData {
            tables,
            virtual_tables,
            indexes,
            views,
            triggers,
            schema_cookie: btree.pager().header().schema_cookie,
            loaded: true,
            stat1_rows: Vec::new(),
            c_collation_entries: snap.c_collation_entries,
        });
        let _ = schema.reload_stat1_with(btree, pre.and_then(|p| p.stat_raw.as_ref()));
        Ok(schema)
    }

    /// Reloads `sqlite_stat1` statistics from disk into `self.tables` and `self.indexes`
    /// (`sqlite3AnalysisLoad` / `analysisLoader` in `sqlite/src/analyze.c:1593-1701`).
    pub fn reload_stat1(&mut self, btree: &mut Btree) -> Result<()> {
        self.reload_stat1_with(btree, None)
    }

    fn reload_stat1_with(
        &mut self,
        btree: &mut Btree,
        pre: Option<&(u32, Vec<Vec<u8>>)>,
    ) -> Result<()> {
        let stat_tbl_opt = self
            .tables
            .iter()
            .find(|t| t.name.eq_ignore_ascii_case("sqlite_stat1"))
            .cloned();
        let any_had_stat1 = self
            .tables
            .iter()
            .any(|t| t.stat1.has_stat1 || t.without_rowid_pk_stat1.is_some())
            || self.indexes.iter().any(|i| i.stat1.is_some());
        if stat_tbl_opt.is_none() && !any_had_stat1 {
            return Ok(());
        }

        let data = Arc::make_mut(&mut self.0);
        data.stat1_rows.clear();
        for tbl in &mut data.tables {
            tbl.stat1 = TableStat1::default();
            tbl.without_rowid_pk_stat1 = None;
        }
        for idx in &mut data.indexes {
            idx.stat1 = None;
        }

        let Some(stat_tbl) = stat_tbl_opt else {
            return Ok(());
        };
        if stat_tbl.root_pgno <= 1 {
            return Ok(());
        }
        let (Some((tbl_ci, _)), Some((idx_ci, _)), Some((stat_ci, _))) = (
            stat_tbl.find_column("tbl"),
            stat_tbl.find_column("idx"),
            stat_tbl.find_column("stat"),
        ) else {
            return Ok(());
        };
        let tbl_slot = stat_tbl.physical_record_slot(tbl_ci);
        let idx_slot = stat_tbl.physical_record_slot(idx_ci);
        let stat_slot = stat_tbl.physical_record_slot(stat_ci);

        let enc = btree.encoding();
        let payloads: Vec<Vec<u8>> = if stat_tbl.without_rowid {
            match btree.scan_index(stat_tbl.root_pgno) {
                Ok(keys) => keys,
                Err(_) => return Ok(()),
            }
        } else if let Some((root, payloads)) = pre.filter(|(root, _)| *root == stat_tbl.root_pgno) {
            let _ = root;
            payloads.clone()
        } else {
            match scan_table_incremental(btree, stat_tbl.root_pgno) {
                Ok(rows) => rows.into_iter().map(|(_, p)| p).collect(),
                Err(_) => return Ok(()),
            }
        };

        let mut rows = Vec::with_capacity(payloads.len());
        for payload in payloads {
            let Ok(cols) = decode_record_with_encoding(&payload, enc) else {
                continue;
            };
            let col = |slot: usize| cols.get(slot).cloned().unwrap_or(Value::Null);
            rows.push([col(tbl_slot), col(idx_slot), col(stat_slot)]);
        }
        self.apply_stat1_rows(rows);
        Ok(())
    }

    pub(crate) fn clear_stat1_for_load(&mut self) -> bool {
        let has_stat_tbl = self
            .tables
            .iter()
            .any(|t| t.name.eq_ignore_ascii_case("sqlite_stat1") && t.root_pgno > 1);
        let any_had_stat1 = self
            .tables
            .iter()
            .any(|t| t.stat1.has_stat1 || t.without_rowid_pk_stat1.is_some())
            || self.indexes.iter().any(|i| i.stat1.is_some());
        if !has_stat_tbl && !any_had_stat1 {
            return false;
        }
        let data = Arc::make_mut(&mut self.0);
        data.stat1_rows.clear();
        for tbl in &mut data.tables {
            tbl.stat1 = TableStat1::default();
            tbl.without_rowid_pk_stat1 = None;
        }
        for idx in &mut data.indexes {
            idx.stat1 = None;
        }
        has_stat_tbl
    }

    /// `analysisLoader()` for each row `(tbl, idx, stat)` of `sqlite_stat1`.
    pub(crate) fn apply_stat1_rows(&mut self, rows: Vec<[Value; 3]>) {
        let val_to_stat_text = |v: &Value| -> Option<String> {
            match v {
                Value::Null => None,
                Value::Text(s) => Some(s.clone()),
                Value::Integer(i) => Some(i.to_string()),
                Value::Real(f) => Some(Value::Real(*f).to_text_lossy()),
                Value::Blob(b) | Value::RawText(b) => {
                    Some(String::from_utf8_lossy(b).into_owned())
                }
            }
        };
        for [tbl_val, idx_val, stat_val] in rows {
            let (tbl_val, idx_val, stat_val) = (&tbl_val, &idx_val, &stat_val);
            let (Some(tbl_str), Some(stat_str)) =
                (val_to_stat_text(tbl_val), val_to_stat_text(stat_val))
            else {
                continue;
            };
            Arc::make_mut(&mut self.0).stat1_rows.push((
                tbl_str.clone(),
                val_to_stat_text(idx_val),
                stat_str.clone(),
            ));
            let Some(tbl_pos) = self
                .tables
                .iter()
                .position(|t| t.name.eq_ignore_ascii_case(&tbl_str))
            else {
                continue;
            };

            let idx_opt = val_to_stat_text(idx_val).filter(|idx_str| {
                if tbl_str.eq_ignore_ascii_case(idx_str) {
                    self.tables[tbl_pos].without_rowid
                        || self.indexes.iter().any(|ix| {
                            ix.table_name.eq_ignore_ascii_case(&tbl_str) && ix.origin == "pk"
                        })
                } else {
                    self.indexes
                        .iter()
                        .any(|ix| ix.name.eq_ignore_ascii_case(idx_str))
                }
            });
            match idx_opt {
                None => {
                    let decoded = decode_stat1_string(&stat_str, 1);
                    self.tables[tbl_pos].stat1.n_rows = decoded.int_values[0];
                    self.tables[tbl_pos].stat1.n_row_log_est = decoded.row_log_est[0];
                    if let Some(sz) = decoded.sz_idx_row {
                        self.tables[tbl_pos].stat1.sz_tab_row = Some(sz);
                    }
                    self.tables[tbl_pos].stat1.has_stat1 = true;
                }
                Some(idx_str) => {
                    if tbl_str.eq_ignore_ascii_case(&idx_str) {
                        if self.tables[tbl_pos].without_rowid {
                            let n_out = self.tables[tbl_pos].without_rowid_pk_cols.len() + 1;
                            let decoded = decode_stat1_string(&stat_str, n_out);
                            self.tables[tbl_pos].stat1.n_rows = decoded.int_values[0];
                            self.tables[tbl_pos].stat1.n_row_log_est = decoded.row_log_est[0];
                            self.tables[tbl_pos].stat1.has_stat1 = true;
                            self.tables[tbl_pos].without_rowid_pk_stat1 = Some(decoded);
                        } else if let Some(pk_ix_pos) = self.indexes.iter().position(|ix| {
                            ix.table_name.eq_ignore_ascii_case(&tbl_str) && ix.origin == "pk"
                        }) {
                            let n_out = self.indexes[pk_ix_pos].columns.len() + 1;
                            let decoded = decode_stat1_string(&stat_str, n_out);
                            if !self.indexes[pk_ix_pos].has_where {
                                self.tables[tbl_pos].stat1.n_rows = decoded.int_values[0];
                                self.tables[tbl_pos].stat1.n_row_log_est = decoded.row_log_est[0];
                                self.tables[tbl_pos].stat1.has_stat1 = true;
                            }
                            self.indexes[pk_ix_pos].stat1 = Some(decoded);
                        }
                    } else if let Some(ix_pos) = self
                        .indexes
                        .iter()
                        .position(|ix| ix.name.eq_ignore_ascii_case(&idx_str))
                    {
                        let n_out = self.indexes[ix_pos].columns.len() + 1;
                        let decoded = decode_stat1_string(&stat_str, n_out);
                        if !self.indexes[ix_pos].has_where {
                            self.tables[tbl_pos].stat1.n_rows = decoded.int_values[0];
                            self.tables[tbl_pos].stat1.n_row_log_est = decoded.row_log_est[0];
                            self.tables[tbl_pos].stat1.has_stat1 = true;
                        }
                        self.indexes[ix_pos].stat1 = Some(decoded);
                    }
                }
            }
        }
    }
}

/// Links a `CREATE TABLE` DDL into `schema` in `SQLITE_TESTCTRL_IMPOSTER` mode using Lemon `parse.y`.
pub(crate) fn link_imposter_table_sql(
    schema: &mut Schema,
    sql: &str,
    tnum: u32,
    imposter: u8,
) -> Result<()> {
    let loaded = parse_imposter_table_snapshot(sql, tnum, imposter)
        .map_err(|(rc, msg)| SqliteError::with_extended(rc, msg))?;
    let tbl = convert_loaded_table(loaded);
    let data = Arc::make_mut(&mut schema.0);
    data.tables
        .retain(|t| !t.name.eq_ignore_ascii_case(&tbl.name));
    data.tables.push(tbl);
    Ok(())
}

fn rebind_indexed_col_collation(ic: &mut IndexedColSchema, collations: &CollationRegistry) {
    if let Some(ref custom) = ic.sort_order.custom_collation {
        let name = custom.name.clone();
        ic.sort_order = collations.resolve_key_sort_order_or_unbound(
            &name,
            ic.sort_order.desc,
            ic.sort_order.nulls_last,
        );
    }
}

pub fn rebind_table_collations(tbl: &mut TableSchema, collations: &CollationRegistry) {
    for ic in &mut tbl.without_rowid_pk_cols {
        rebind_indexed_col_collation(ic, collations);
    }
}

pub fn rebind_index_collations(idx: &mut IndexSchema, collations: &CollationRegistry) {
    for ic in &mut idx.columns {
        rebind_indexed_col_collation(ic, collations);
    }
    for ic in &mut idx.trailing_pk_cols {
        rebind_indexed_col_collation(ic, collations);
    }
    if !idx.table_without_rowid
        && !idx.unique
        && !idx.has_where
        && let [key] = idx.columns.as_mut_slice()
        && key.col_idx.is_some()
        && !key.is_expr
        && key.sort_order.custom_collation.is_none()
        && key.sort_order.collation == Collation::Binary
    {
        key.sort_order.custom_collation = collations.get_custom("BINARY");
    }
}

/// `strHash` of `hash.c`: case-insensitive Knuth multiplicative hash of a schema object name.
fn c_str_hash(key: &str) -> u32 {
    let mut h: u32 = 0;
    for &b in key.as_bytes() {
        h = h.wrapping_add(u32::from(b & 0xdf));
        h = h.wrapping_mul(0x9e37_79b1);
    }
    h
}

/// Order in which C iterates a `Hash` (`hash.c`: `sqliteHashFirst` / `sqliteHashNext`).
pub(crate) fn c_hash_iteration_order(keys: &[&str]) -> Vec<usize> {
    const NONE: usize = usize::MAX;
    const MAX_BUCKETS: usize = 1024 / 16;
    struct Elem {
        h: u32,
        prev: usize,
        next: usize,
    }
    struct Bucket {
        count: u32,
        chain: usize,
    }
    fn insert_element(
        elems: &mut [Elem],
        first: &mut usize,
        bucket: Option<&mut Bucket>,
        new: usize,
    ) {
        let head = match bucket {
            Some(b) => {
                let head = if b.count != 0 { b.chain } else { NONE };
                b.count += 1;
                b.chain = new;
                head
            }
            None => NONE,
        };
        if head != NONE {
            let head_prev = elems[head].prev;
            elems[new].next = head;
            elems[new].prev = head_prev;
            if head_prev != NONE {
                elems[head_prev].next = new;
            } else {
                *first = new;
            }
            elems[head].prev = new;
        } else {
            elems[new].next = *first;
            if *first != NONE {
                elems[*first].prev = new;
            }
            elems[new].prev = NONE;
            *first = new;
        }
    }

    let mut elems: Vec<Elem> = Vec::with_capacity(keys.len());
    let mut first = NONE;
    let mut ht: Vec<Bucket> = Vec::new();
    for (i, key) in keys.iter().enumerate() {
        elems.push(Elem {
            h: c_str_hash(key),
            prev: NONE,
            next: NONE,
        });
        let count = i + 1;
        if count >= 5 && count > 2 * ht.len() {
            let new_size = (count * 3).min(MAX_BUCKETS);
            if new_size != ht.len() {
                ht = (0..new_size)
                    .map(|_| Bucket {
                        count: 0,
                        chain: NONE,
                    })
                    .collect();
                let mut elem = first;
                first = NONE;
                while elem != NONE {
                    let next = elems[elem].next;
                    let slot = elems[elem].h as usize % new_size;
                    insert_element(&mut elems, &mut first, Some(&mut ht[slot]), elem);
                    elem = next;
                }
            }
        }
        let bucket = if ht.is_empty() {
            None
        } else {
            let slot = elems[i].h as usize % ht.len();
            Some(&mut ht[slot])
        };
        insert_element(&mut elems, &mut first, bucket, i);
    }
    let mut out = Vec::with_capacity(keys.len());
    let mut elem = first;
    while elem != NONE {
        out.push(elem);
        elem = elems[elem].next;
    }
    out
}

/// Scans all `(rowid, payload)` entries of a Table B+Tree using C's `BtCursor`,
/// checking the connection interrupt flag on every row and closing the cursor before returning.
pub(crate) fn scan_table_incremental(
    btree: &mut Btree,
    root_pgno: Pgno,
) -> Result<Vec<(i64, Vec<u8>)>> {
    if root_pgno == 0 || btree.pager().page_count() == 0 {
        return Ok(Vec::new());
    }
    let mut cur = btree.bc_cursor(root_pgno, false, false)?;
    let res = (|| {
        let mut out = Vec::new();
        if btree.bc_first(&mut cur)? {
            return Ok(out);
        }
        loop {
            btree.check_interrupted()?;
            let rowid = btree.bc_integer_key(&mut cur)?;
            let size = btree.bc_payload_size(&mut cur)? as usize;
            let mut payload = vec![0u8; size];
            if size > 0 {
                btree.bc_payload(&mut cur, 0, &mut payload)?;
            }
            out.push((rowid, payload));
            if !btree.bc_next(&mut cur)? {
                break;
            }
        }
        Ok(out)
    })();
    btree.bc_close_cursor(&mut cur);
    res
}
