//! `main.c`: the part of `sqlite3_table_column_metadata()` that reads the connection's schema
//! (main.c:4086-4170).

use crate::consts::*;
use crate::expr::sqlite3_is_rowid;
use crate::resolve::sqlite3_column_index;
use crate::schema::{sqlite3_column_coll, sqlite3_column_type, sqlite3_find_table};
use crate::sqliteint::*;

/// The output parameters of `sqlite3_table_column_metadata()`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableColumnMetadata {
    pub data_type: Option<String>,
    pub coll_seq: String,
    pub not_null: bool,
    pub primary_key: bool,
    pub autoinc: bool,
}

/// Why `sqlite3_table_column_metadata()` failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TableColumnMetadataError {
    /// `sqlite3Init()` failed: its message (`zErrMsg`)
    Init(String),
    /// `!pTab`: "no such table column: %s.%s" (main.c:4186)
    NoSuchTableColumn,
}

/// main.c:4086 `sqlite3_table_column_metadata(db, zDbName, zTableName, zColumnName, ...)`.
pub fn sqlite3_table_column_metadata(
    db: Db<'_>,
    z_db_name: Option<&str>,
    z_table_name: &str,
    z_column_name: Option<&str>,
) -> Result<TableColumnMetadata, TableColumnMetadataError> {
    let mut p = Parse::new(db, "");
    p.adopt_schema_cache();
    // (main.c:4118 sqlite3Init)
    crate::build_tab::sqlite3_init(&mut p);
    if let Some(m) = p.z_err_msg.take() {
        return Err(TableColumnMetadataError::Init(m));
    }
    // (main.c:4124 sqlite3FindTable: no error message, no eponymous tables)
    let tab = sqlite3_find_table(&mut p, z_table_name, z_db_name);
    if tab.is_null() || p.tab(tab).is_view() {
        return Err(TableColumnMetadataError::NoSuchTableColumn);
    }
    let mut i_col: i32 = 0;
    let mut col: Option<Column> = None;
    if let Some(zc) = z_column_name {
        i_col = sqlite3_column_index(&p, tab, zc);
        if i_col >= 0 {
            col = Some(p.tab(tab).a_col[i_col as usize].clone());
        } else if p.tab(tab).has_rowid() && sqlite3_is_rowid(zc) {
            i_col = i32::from(p.tab(tab).i_p_key);
            col = (i_col >= 0).then(|| p.tab(tab).a_col[i_col as usize].clone());
        } else {
            return Err(TableColumnMetadataError::NoSuchTableColumn);
        }
    }
    let t = p.tab(tab);
    Ok(match col {
        Some(c) => TableColumnMetadata {
            data_type: sqlite3_column_type(&c, None).map(str::to_owned),
            coll_seq: sqlite3_column_coll(&c).unwrap_or("BINARY").to_owned(),
            not_null: c.not_null != 0,
            primary_key: c.col_flags & COLFLAG_PRIMKEY as u16 != 0,
            autoinc: i32::from(t.i_p_key) == i_col && t.tab_flags & TF_Autoincrement != 0,
        },
        // (no column asked for: the table exists; "rowid" without an INTEGER PRIMARY KEY)
        None if z_column_name.is_none() => TableColumnMetadata {
            data_type: None,
            coll_seq: "BINARY".to_owned(),
            not_null: false,
            primary_key: false,
            autoinc: false,
        },
        None => TableColumnMetadata {
            data_type: Some("INTEGER".to_owned()),
            coll_seq: "BINARY".to_owned(),
            not_null: false,
            primary_key: true,
            autoinc: false,
        },
    })
}
