//! `vdbeblob.c`: the part of `sqlite3_blob_open()` that reads the connection's schema
//! (vdbeblob.c:162-273): locate the table through a `Parse` (`sqlite3LocateTable()`), refuse
//! the kinds of table a blob cannot be opened on, find the column and, for a writable blob,
//! check that no foreign key or index reads it.

use crate::build::sqlite3_open_temp_database;
use crate::consts::*;
use crate::resolve::sqlite3_column_index;
use crate::schema::sqlite3_locate_table;
use crate::sqliteint::*;
use crate::tk::TK_COLUMN;
use crate::walker::sqlite3_walk_expr;
use sqliters_vdbe::pf;

/// What `sqlite3_blob_open()` takes from the schema objects it located.
#[derive(Debug, Clone)]
pub struct BlobTarget {
    /// `sqlite3SchemaToIndex(db, pTab->pSchema)`
    pub i_db: usize,
    /// `pTab->zName`
    pub z_name: String,
    /// `pTab->tnum`
    pub tnum: u32,
    /// `pTab->nCol`
    pub n_col: usize,
    /// `iCol`
    pub i_col: usize,
    /// `pTab->aCol[iCol].zCnName`
    pub z_col_name: String,
    /// The table as the pre-update functions read it (`sqlite3_blob_write()` passes the hook
    /// the `Table`); only when the pre-update hook is compiled in
    pub pre: Option<std::sync::Arc<sqliters_types::PreUpdateTable>>,
}

/// `blobColumnRef()` (vdbeblob.c:125)
fn blob_column_ref(p: &mut Parse, w: &mut Walker, e: ExprId) -> i32 {
    let x = p.e(e);
    if x.op == TK_COLUMN && i32::from(x.i_column) == w.n {
        w.e_code = 1;
        return WRC_Abort;
    }
    WRC_Continue
}

/// vdbeblob.c:162-273. Err carries the text `sParse.zErrMsg`/`zErr` holds (rc is SQLITE_ERROR).
pub fn sqlite3_blob_open_locate(
    db: Db<'_>,
    z_db: Option<&str>,
    z_table: &str,
    z_column: &str,
    wr_flag: bool,
) -> Result<BlobTarget, String> {
    let mut p = Parse::new(db, "");
    p.adopt_schema_cache();
    let fail = |p: &mut Parse| -> Result<BlobTarget, String> {
        Err(p.z_err_msg.take().unwrap_or_else(|| p.unsupported.map(|w| format!("not ported: {w}")).unwrap_or_default()))
    };
    let mut tab = sqlite3_locate_table(&mut p, 0, z_table, z_db);
    if tab.nn() && p.tab(tab).is_virtual() {
        tab = TableId::NULL;
        p.error_msgf("cannot open virtual table: %s", &pf![z_table]);
    }
    if tab.nn() && !p.tab(tab).has_rowid() {
        tab = TableId::NULL;
        p.error_msgf("cannot open table without rowid: %s", &pf![z_table]);
    }
    if tab.nn() && (p.tab(tab).tab_flags & TF_HasGenerated) != 0 {
        tab = TableId::NULL;
        p.error_msgf("cannot open table with generated columns: %s", &pf![z_table]);
    }
    if tab.nn() && p.tab(tab).is_view() {
        tab = TableId::NULL;
        p.error_msgf("cannot open view: %s", &pf![z_table]);
    }
    if tab.is_null() {
        return fail(&mut p);
    }
    let i_db = p.tab(tab).i_db as usize;
    if i_db == 1 {
        sqlite3_open_temp_database(&mut p);
        if p.z_err_msg.is_some() {
            return fail(&mut p);
        }
    }
    let i_col = sqlite3_column_index(&p, tab, z_column);
    if i_col < 0 {
        // (vdbeblob.c:217 sqlite3MPrintf(db, "no such column: \"%s\"", zColumn))
        p.error_msgf("no such column: \"%s\"", &pf![z_column]);
        return fail(&mut p);
    }
    if wr_flag {
        let mut z_fault: Option<&str> = None;
        if p.db.flags & SQLITE_ForeignKeys != 0 {
            // (a parent key column need not be checked: parent keys are indexed)
            for fk in &p.tab(tab).p_fkey {
                if fk.a_col.iter().any(|(from, _)| *from == i_col) {
                    z_fault = Some("foreign key");
                }
            }
        }
        let idxs = p.tab(tab).p_index.clone();
        for ix in idxs {
            let (n_key, ai, part) = {
                let x = p.idx(ix);
                (x.n_key_col as usize, x.ai_column.clone(), x.p_part_idx_where)
            };
            // (FIXME in C: be smarter about indexes that use expressions)
            if ai.iter().take(n_key).any(|&c| i32::from(c) == i_col || i32::from(c) == XN_EXPR) {
                z_fault = Some("indexed");
            }
            if part.nn() {
                let mut w = Walker { x_expr_callback: Some(blob_column_ref), n: i_col, ..Walker::default() };
                sqlite3_walk_expr(&mut p, &mut w, part);
                if w.e_code != 0 {
                    z_fault = Some("indexed");
                }
            }
        }
        if let Some(f) = z_fault {
            p.error_msgf("cannot open %s column for writing", &pf![f]);
            return fail(&mut p);
        }
    }
    let pre = sqliters_types::preupdate_hook_enabled()
        .then(|| std::sync::Arc::new(crate::schema::preupdate_table_of(&p, tab)));
    let t = p.tab(tab);
    Ok(BlobTarget {
        i_db,
        z_name: t.z_name.clone(),
        tnum: t.tnum,
        n_col: t.a_col.len(),
        i_col: i_col as usize,
        z_col_name: t.a_col[i_col as usize].z_cn_name.clone(),
        pre,
    })
}
