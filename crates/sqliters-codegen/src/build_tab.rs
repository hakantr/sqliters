//! Schema objects exactly as C builds them: the part of `build.c` that the parser calls for
//! `CREATE TABLE` / `CREATE INDEX` / `CREATE VIEW` (`sqlite3StartTable`, `sqlite3AddColumn`,
//! `sqlite3AddNotNull`, `sqlite3AddDefaultValue`, `sqlite3AddPrimaryKey`,
//! `sqlite3AddCheckConstraint`, `sqlite3AddCollateType`, `sqlite3AddGenerated`,
//! `sqlite3CreateForeignKey`, `sqlite3DeferForeignKey`, `sqlite3EndTable`,
//! `convertToWithoutRowidTable`, `sqlite3CreateIndex`, `sqlite3CreateView`), the schema
//! loader of `prepare.c` (`sqlite3Init`, `sqlite3InitOne`, `sqlite3InitCallback`), the
//! statistics loader of `analyze.c` (`sqlite3AnalysisLoad`, `analysisLoader`,
//! `decodeIntArray`) and `sqlite3ValueFromExpr` of `vdbemem.c`.
//!
//! This is schema *loading*: every function runs with `db->init.busy` set, over the SQL text
//! stored in `sqlite_schema`, exactly as `sqlite3InitCallback()` does, so the `Table` /
//! `Column` / `Index` objects of the generator are C's by construction. Code generation for
//! the DDL statements themselves is not ported: outside of schema loading the grammar rules
//! report the statement as unsupported.

use sqliters_vdbe::printf::pfmsg;
use sqliters_vdbe::pf;
use sqliters_types::Value;

use crate::callback::*;
use crate::consts::*;
use crate::expr::*;
use crate::schema::*;
use crate::select::sqlite3_log_est;
use crate::sqliteint::*;
use crate::tk::*;
use crate::util::sqlite3_dequote;

/// The error of `sqlite3_exec(db, "SELECT*FROM\"%w\".%s ORDER BY rowid", sqlite3InitCallback, ...)`
/// of `sqlite3InitOne()` (prepare.c:392-410): its result code (extended) and the text of
/// `sqlite3ErrStr()` the prepare reports (a load error sets no `zErrMsg`).
#[derive(Debug, Clone)]
pub struct SchemaReadError {
    pub code: i32,
    pub message: String,
}

/// One row of `sqlite_schema` (`sqlite_temp_schema`), as `sqlite3InitCallback()` receives it.
#[derive(Debug, Clone, Default)]
pub struct SchemaRow {
    /// `type`: "table", "index", "view" or "trigger"
    pub ty: String,
    pub name: String,
    pub tbl_name: String,
    pub rootpage: u32,
    /// `sql`: NULL for the automatic indexes
    pub sql: Option<String>,
    /// Raw SQL bytes when `sqlite_schema.sql` holds invalid UTF-8 (`Value::RawText`).
    pub sql_raw: Option<Vec<u8>>,
    /// `argv[1]==0`: the `name` column is NULL (`corruptSchema()` names such an object "?")
    pub name_null: bool,
    /// `argv[3]==0`: the `rootpage` column is NULL (prepare.c:114 `corruptSchema()`)
    pub root_null: bool,
    /// `sqlite3GetUInt32(argv[3], &db->init.newTnum)==0` (prepare.c:135): the root page is no
    /// unsigned 32-bit number
    pub root_invalid: bool,
}

/// `sqlite3DequoteToken(p)`: if the input token p is quoted, try to adjust the token to
/// remove the quotes. This might or might not work. If the quoted token contains embedded
/// quotes, then leave the token unchanged.
fn sqlite3_dequote_token(p: &Parse, t: &mut Token) {
    if t.n < 2 || t.z == Token::NO_Z {
        return;
    }
    let b = p.tok_str(t).as_bytes();
    let is_quote = |c: u8| matches!(c, b'"' | b'\'' | b'[' | b'`');
    if !is_quote(b[0]) {
        return;
    }
    for &c in &b[1..b.len() - 1] {
        if is_quote(c) {
            return;
        }
    }
    t.n -= 2;
    t.z += 1;
}

/// True for the bytes `sqlite3Isspace()` accepts.
#[inline]
fn is_space(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r')
}

/// `sqlite3DbSpanDup(db, zStart, zEnd)`: the text between two offsets of the statement, with
/// leading and trailing whitespace removed.
/// `sqlite3DbSpanDup()` over the statement text (crate-visible form of [`span_dup`]).
pub(crate) fn span_dup_pub(p: &Parse, z_start: usize, z_end: usize) -> String {
    span_dup(p, z_start, z_end)
}

fn span_dup(p: &Parse, mut z_start: usize, z_end: usize) -> String {
    let b = p.z_sql.as_bytes();
    let z_end = z_end.min(b.len());
    while z_start < z_end && is_space(b[z_start]) {
        z_start += 1;
    }
    let mut n = z_end.saturating_sub(z_start);
    while n > 0 && is_space(b[z_start + n - 1]) {
        n -= 1;
    }
    String::from_utf8_lossy(&b[z_start..z_start + n]).into_owned()
}

/// `sqlite3TwoPartName(pParse, pName1, pName2, pUnqual)`: the table or view or trigger name
/// is passed to this routine via tokens pName1 and pName2. This routine sets `*unqual` to the
/// token that holds the unqualified name and returns the index of the database (-1 on error).
pub(crate) fn sqlite3_two_part_name(p: &mut Parse, name1: &Token, name2: &Token, unqual: &mut Token) -> i32 {
    if name2.n > 0 {
        if p.db.init_busy {
            p.error_msg("corrupt database");
            return -1;
        }
        *unqual = *name2;
        let z = sqlite3_dequote(p.tok_str(name1));
        let i_db = p.db.a_db.iter().position(|d| d.z_db_s_name.eq_ignore_ascii_case(&z));
        match i_db {
            Some(i) => i as i32,
            None => {
                let t = *name1;
                let msg = pfmsg("unknown database %s", pf![p.tok_str(&t)]);
                p.error_msg_tok(msg, &t);
                -1
            }
        }
    } else {
        *unqual = *name1;
        p.init_i_db as i32
    }
}

/// `sqlite3Config.bExtraSchemaChecks` (global.c:245, `SQLITE_TESTCTRL_EXTRA_SCHEMA_CHECKS`):
/// on by default, one setting for the process.
static EXTRA_SCHEMA_CHECKS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// Sets `sqlite3Config.bExtraSchemaChecks`.
pub fn set_extra_schema_checks(on: bool) {
    EXTRA_SCHEMA_CHECKS.store(on, std::sync::atomic::Ordering::Relaxed);
}

fn extra_schema_checks() -> bool {
    EXTRA_SCHEMA_CHECKS.load(std::sync::atomic::Ordering::Relaxed)
}

/// `sqlite3CheckObjectName(pParse, zName, zType, zTblName, zDb)`: this routine is used to check
/// if the UTF-8 string zName is a legal unqualified name for a new schema object (table, index,
/// view or trigger) of schema `z_db`. While the schema is loaded, the name, type and table name
/// of the object must be the ones of the `sqlite_schema` row being parsed. If shadow tables are
/// read-only, names that are shadow table names of a virtual table in schema `z_db` are also
/// reserved.
pub(crate) fn sqlite3_check_object_name(p: &mut Parse, z_name: &str, z_type: &str, z_tbl_name: &str, z_db: &str) -> bool {
    // "if( sqlite3WritableSchema(db) || db->init.imposterTable || !sqlite3Config.bExtraSchemaChecks )"
    if ((p.db.flags & SQLITE_WriteSchema) != 0 && (p.db.flags & SQLITE_Defensive) == 0) || p.init_imposter || !extra_schema_checks() {
        // Skip these error checks for writable_schema=ON
        return false;
    }
    if p.db.init_busy {
        if !z_type.eq_ignore_ascii_case(&p.init_az[0])
            || !z_name.eq_ignore_ascii_case(&p.init_az[1])
            || !z_tbl_name.eq_ignore_ascii_case(&p.init_az[2])
        {
            p.error_msg(""); // corruptSchema() will supply the error
            return true;
        }
    } else if (p.nested == 0
        && z_name.len() >= 7
        && z_name.as_bytes()[..7].eq_ignore_ascii_case(b"sqlite_"))
        || (crate::ddl::sqlite3_read_only_shadow_tables(p)
            && crate::vtab::sqlite3_shadow_table_name(p, z_name, Some(z_db)))
    {
        p.error_msgf("object name reserved for internal use: %s", &pf![z_name]);
        return true;
    }
    false
}

/// `sqlite3FindIndex(db, zName, zDb)`: locate the in-memory structure that describes a
/// particular index given the name of that index and the name of the database that contains
/// the index. Return NULL if not found.
pub fn sqlite3_find_index(p: &Parse, z_name: &str, z_db: Option<&str>) -> IndexId {
    let key = z_name.to_ascii_lowercase();
    let n_db = p.db.a_db.len();
    // OMIT_TEMPDB==0: search TEMP before MAIN
    for i in 0..n_db {
        let j = if i < 2 { i ^ 1 } else { i };
        if let Some(zd) = z_db
            && !zd.eq_ignore_ascii_case(&p.db.a_db[j].z_db_s_name)
        {
            continue;
        }
        if let Some(sch) = p.a_schema.get(j)
            && let Some(&ix) = sch.idx_hash.get(&key)
        {
            return ix;
        }
    }
    IndexId::NULL
}

/// `sqlite3StartTable(pParse, pName1, pName2, isTemp, isView, isVirtual, noErr)`: begin
/// constructing a new table representation in memory. This is the first of several action
/// routines that get called in response to a CREATE TABLE statement. In particular, this
/// routine is called after seeing tokens "CREATE" and "TABLE" and the table name. The isTemp
/// flag is true if the table should be stored in the auxiliary database file instead of in
/// the main database file. This is normally the case when the "TEMP" or "TEMPORARY" keyword
/// occurs in between CREATE and TABLE.
///
/// The new table record is initialized and put in pParse->pNewTable. As more of the CREATE
/// TABLE statement is parsed, additional action routines will be called to add more
/// information to this record. At the end of the CREATE TABLE statement, the
/// sqlite3EndTable() routine is called to complete the construction of the new table record.
/// Byte-level `sqlite3Dequote` for raw identifier tokens containing invalid UTF-8.
fn dequote_bytes(z: &[u8]) -> Vec<u8> {
    if z.len() < 2 {
        return z.to_vec();
    }
    let quote = z[0];
    let close = match quote {
        b'\'' | b'"' | b'`' => quote,
        b'[' => b']',
        _ => return z.to_vec(),
    };
    if *z.last().unwrap() != close {
        return z.to_vec();
    }
    let inner = &z[1..z.len() - 1];
    if quote == b'[' {
        return inner.to_vec();
    }
    let mut out = Vec::with_capacity(inner.len());
    let mut i = 0;
    while i < inner.len() {
        out.push(inner[i]);
        if inner[i] == quote && i + 1 < inner.len() && inner[i + 1] == quote {
            i += 2;
        } else {
            i += 1;
        }
    }
    out
}

pub fn sqlite3_start_table(
    p: &mut Parse,
    name1: &Token,
    name2: &Token,
    is_temp: bool,
    is_view: bool,
    module: Option<&Token>,
    no_err: bool,
) {
    let is_virtual = module.is_some();
    let i_db: i32;
    let z_name: String;
    let mut name = Token::EMPTY;
    if p.db.init_busy && p.init_new_tnum == 1 {
        // Special case: Parsing the sqlite_schema or sqlite_temp_schema schema
        i_db = p.init_i_db as i32;
        z_name = (if i_db == 1 { "sqlite_temp_master" } else { "sqlite_master" }).to_owned();
        name = *name1;
    } else {
        // The common case
        let mut d = sqlite3_two_part_name(p, name1, name2, &mut name);
        if d < 0 {
            return;
        }
        if is_temp && name2.n > 0 && d != 1 {
            // If creating a temp table, the name may not be qualified. Unless the database
            // name is "temp" anyway.
            p.error_msg("temporary table name must be unqualified");
            return;
        }
        if is_temp {
            d = 1;
        }
        i_db = d;
        z_name = sqlite3_dequote(p.tok_str(&name));
        // "if( SQLITE_OK!=sqlite3ReadSchema(pParse) ) goto begin_table_error;"
        let n_err = p.n_err;
        crate::schema::sqlite3_read_schema(p);
        if p.n_err != n_err {
            p.check_schema = true;
            return;
        }
    }
    p.s_name_token = name;
    let z_db = p.db.a_db[i_db as usize].z_db_s_name.clone();
    if sqlite3_check_object_name(p, &z_name, if is_view { "view" } else { "table" }, &z_name, &z_db) {
        p.check_schema = true;
        return;
    }
    // "if( db->init.iDb==1 ) isTemp = 1;"
    let is_temp = is_temp || p.init_i_db == 1;
    {
        use crate::auth::*;
        const A_CODE: [i32; 4] =
            [SQLITE_CREATE_TABLE, SQLITE_CREATE_TEMP_TABLE, SQLITE_CREATE_VIEW, SQLITE_CREATE_TEMP_VIEW];
        // (goto begin_table_error: "pParse->checkSchema = 1;")
        let schema_table = schema_table(i32::from(is_temp));
        if sqlite3_auth_check(p, SQLITE_INSERT, Some(schema_table), None, Some(&z_db)) != SQLITE_OK {
            p.check_schema = true;
            return;
        }
        let code = A_CODE[usize::from(is_temp) + 2 * usize::from(is_view)];
        // build.c:1379 (trunk 66d1cb3): check SQLITE_CREATE_VTABLE here so SQLITE_IGNORE makes
        // CREATE VIRTUAL TABLE a silent no-op (leaving p.p_new_table == NULL).
        if let Some(mod_tok) = module {
            let z_mod = crate::build::sqlite3_name_from_token(p, Some(mod_tok));
            if sqlite3_auth_check(p, SQLITE_CREATE_VTABLE, Some(&z_name), z_mod.as_deref(), Some(&z_db)) != SQLITE_OK {
                p.check_schema = true;
                return;
            }
        } else if !is_virtual && sqlite3_auth_check(p, code, Some(&z_name), None, Some(&z_db)) != SQLITE_OK {
            p.check_schema = true;
            return;
        }
    }

    // Make sure the new table name does not collide with an existing index or table name in
    // the same database (build.c:1399: skipped only for IN_SPECIAL_PARSE).
    if p.e_parse_mode == 0 {
        let z_db = p.db.a_db[i_db as usize].z_db_s_name.clone();
        let t = crate::schema::sqlite3_find_table(p, &z_name, Some(&z_db));
        if t.nn() {
            // build.c:1403 (trunk 0c13811): report corruption if a schema entry contains
            // IF NOT EXISTS for a table/view that already exists.
            if !no_err || p.db.init_busy {
                let what = if p.tab(t).is_view() { "view" } else { "table" };
                let msg = pfmsg("%s %s already exists", pf![what, p.tok_str(&name)]);
                p.error_msg_tok(msg, &name);
            } else {
                crate::build::sqlite3_code_verify_schema(p, i_db);
                crate::ddl::sqlite3_force_not_read_only(p);
            }
            p.check_schema = true;
            return;
        }
        if !p.db.init_busy && sqlite3_find_index(p, &z_name, Some(&z_db)).nn() {
            p.error_msgf("there is already an index named %s", &pf![z_name]);
            p.check_schema = true;
            return;
        }
    }
    let z_name_raw = if p.z_sql_raw.is_some() && !(p.db.init_busy && p.init_new_tnum == 1) {
        let raw = dequote_bytes(p.tok_bytes(&name));
        if std::str::from_utf8(&raw).is_err() { Some(raw) } else { None }
    } else {
        None
    };
    let tab = p.new_tab(Table {
        z_name,
        z_name_raw,
        i_p_key: -1,
        i_db,
        n_tab_ref: 1,
        n_row_log_est: 200, // sqlite3LogEst(1048576)
        ..Table::default()
    });
    p.p_new_table = tab;
    if p.in_rename_object() {
        // "if( IN_RENAME_OBJECT ){ sqlite3RenameTokenMap(pParse, (void*)zName, pName); }"
        let name = p.s_name_token;
        crate::rename::sqlite3_rename_token_map(p, crate::rename::RenameKey::TableName(tab), &name);
    }

    // Begin generating the code that will insert the table record into the schema table.
    // (The parse of sqlite3_declare_vtab() runs on a Parse object of its own in C whose
    // program is discarded: no code here.)
    if !p.db.init_busy && !p.in_declare_vtab() {
        crate::ddl::start_table_code(p, i_db, is_view, is_virtual);
    } else if p.init_imposter {
        // "}else if( db->init.imposterTable ){ pTable->tabFlags |= TF_Imposter;
        //   if( db->init.imposterTable>=2 ) pTable->tabFlags |= TF_Readonly; }"
        p.tabm(tab).tab_flags |= TF_Imposter;
        if p.init_imposter_readonly {
            p.tabm(tab).tab_flags |= TF_Readonly;
        }
    }
}

/// `sqlite3AddColumn(pParse, sName, sType)`: add a new column to the table currently being
/// constructed.
///
/// The parser calls this routine once for each column declaration in a CREATE TABLE
/// statement. sqlite3StartTable() gets called first to get things going. Then this routine is
/// called for each column.
pub fn sqlite3_add_column(p: &mut Parse, mut s_name: Token, mut s_type: Token) {
    let tab = p.p_new_table;
    if tab.is_null() {
        return;
    }
    let mut e_type = COLTYPE_CUSTOM as u8;
    let mut sz_est: u8 = 1;
    let mut affinity = SQLITE_AFF_BLOB;
    if p.tab(tab).a_col.len() as i32 + 1 > p.db.a_limit[SQLITE_LIMIT_COLUMN as usize] {
        let msg = pfmsg("too many columns on %s", pf![p.tab(tab).z_name]);
        p.error_msg(msg);
        return;
    }
    if !p.in_rename_object() {
        sqlite3_dequote_token(p, &mut s_name);
    }

    // Because keywords GENERATE ALWAYS can be converted into identifiers by the parser, we
    // can sometimes end up with a typename that ends with "generated always". Check for this
    // case and omit the surplus text. Tokenize the typename so that comments between the
    // keywords are handled correctly. (trunk 2c15ec6, bffa8e0)
    if s_type.n >= 16 {
        let t = p.tok_str(&s_type).as_bytes().to_vec();
        if t[t.len() - 6..].eq_ignore_ascii_case(b"always") {
            let (mut tk1, mut tk2) = (0u8, 0u8); // Types of the last two tokens
            let (mut e1, mut e2, mut e3) = (0usize, 0usize, 0usize); // Ends of the last three tokens
            let mut i_tok = 0usize;
            while i_tok < t.len() {
                let (n, tk) = crate::tokenize::sqlite3_get_token(&t[i_tok..]);
                i_tok += n;
                if tk == TK_SPACE || tk == TK_COMMENT {
                    continue;
                }
                tk2 = tk1;
                tk1 = tk;
                e3 = e2;
                e2 = e1;
                e1 = i_tok;
            }
            let _ = e2;
            if tk1 == TK_ALWAYS && tk2 == TK_GENERATED {
                s_type.n = e3 as u32;
            }
        }
    }

    // Check for standard typenames. For standard typenames we will set the Column.eType
    // field rather than storing the typename after the column name, in order to save space.
    if s_type.n >= 3 {
        sqlite3_dequote_token(p, &mut s_type);
        let t = p.tok_str(&s_type).to_owned();
        for (i, (name, aff)) in STD_TYPE.iter().enumerate() {
            if t.eq_ignore_ascii_case(name) {
                s_type.n = 0;
                e_type = i as u8 + 1;
                affinity = *aff;
                if affinity <= SQLITE_AFF_TEXT {
                    sz_est = 5;
                }
                break;
            }
        }
    }

    if p.in_rename_object() {
        // "if( IN_RENAME_OBJECT ) sqlite3RenameTokenMap(pParse, (void*)z, &sName);"
        let i_col = p.tab(tab).a_col.len() as u32;
        crate::rename::sqlite3_rename_token_map(p, crate::rename::RenameKey::ColumnName(tab, i_col), &s_name);
    }
    let raw = crate::util::sqlite3_dequote_bytes(p.tok_bytes(&s_name));
    let (z, z_raw) = match String::from_utf8(raw) {
        Ok(s) => (s, None),
        Err(e) => {
            let b = e.into_bytes();
            (String::from_utf8_lossy(&b).into_owned(), Some(b))
        }
    };
    let raw_ref = z_raw.as_deref().unwrap_or(z.as_bytes());
    if !p.tab(tab).a_col.is_empty() && crate::resolve::sqlite3_column_index_bytes(p, tab, raw_ref) >= 0 {
        p.error_msgf("duplicate column name: %s", &pf![z]);
        return;
    }
    let mut col = Column { z_cn_name: z, z_cn_name_raw: z_raw, ..Column::default() };

    if s_type.n == 0 {
        // If there is no type specified, columns have the default affinity 'BLOB' with a
        // default size of 4 bytes.
        col.affinity = affinity;
        col.e_c_type = e_type;
        col.sz_est = sz_est;
        #[cfg(feature = "sorter-references")]
        if affinity == SQLITE_AFF_BLOB && 4 >= sqliters_types::sorterref_size() {
            // build.c:1696-1701 (`SQLITE_ENABLE_SORTER_REFERENCES`)
            col.col_flags |= COLFLAG_SORTERREF as u16;
        }
    } else {
        let z_type = sqlite3_dequote(p.tok_str(&s_type));
        let (aff, sz, is_sorter_ref) = crate::schema::sqlite3_affinity_type_sz_ref(&z_type);
        col.affinity = aff;
        col.sz_est = sz;
        col.z_type = Some(z_type);
        col.col_flags |= COLFLAG_HASTYPE as u16;
        #[cfg(feature = "sorter-references")]
        if is_sorter_ref {
            col.col_flags |= COLFLAG_SORTERREF as u16;
        }
        #[cfg(not(feature = "sorter-references"))]
        let _ = is_sorter_ref;
    }
    let t = p.tabm(tab);
    #[cfg(feature = "hidden-columns")]
    sqlite3_column_properties_from_name(Some(t), &mut col);
    t.a_col.push(col);
    t.n_nv_col += 1;
    p.cr_constraint_name = Token::EMPTY;
}

/// `sqlite3ColumnPropertiesFromName(pTab, pCol)` (`build.c:1520-1527`,
/// `SQLITE_ENABLE_HIDDEN_COLUMNS`): mark `__hidden__*` columns with `COLFLAG_HIDDEN`
/// and set `TF_HasHidden` / `TF_OOOHidden` on the owning table.
#[cfg(feature = "hidden-columns")]
pub fn sqlite3_column_properties_from_name(tab: Option<&mut Table>, col: &mut Column) {
    if col.z_cn_name.len() >= 10 && col.z_cn_name[..10].eq_ignore_ascii_case("__hidden__") {
        col.col_flags |= COLFLAG_HIDDEN as u16;
        if let Some(t) = tab {
            t.tab_flags |= TF_HasHidden;
        }
    } else if let Some(t) = tab
        && t.a_col.last().is_some_and(|prev| (prev.col_flags & COLFLAG_HIDDEN as u16) != 0)
    {
        t.tab_flags |= TF_OOOHidden;
    }
}

/// `sqlite3AddNotNull(pParse, onError)`: this routine is called by the parser while in the
/// middle of parsing a CREATE TABLE statement. A "NOT NULL" constraint has been seen on a
/// column. This routine sets the notNull flag on the column currently under construction.
pub fn sqlite3_add_not_null(p: &mut Parse, on_error: i32) {
    let tab = p.p_new_table;
    if tab.is_null() || p.tab(tab).a_col.is_empty() {
        return;
    }
    let n_col = p.tab(tab).a_col.len();
    {
        let t = p.tabm(tab);
        t.a_col[n_col - 1].not_null = on_error as u8;
        t.tab_flags |= TF_HasNotNull;
    }

    // Set the uniqNotNull flag on any UNIQUE or PK indexes already created on this column.
    if p.tab(tab).a_col[n_col - 1].col_flags & COLFLAG_UNIQUE as u16 != 0 {
        for ix in p.tab(tab).p_index.clone() {
            if p.idx(ix).ai_column[0] as usize == n_col - 1 {
                p.idxm(ix).uniq_not_null = true;
            }
        }
    }
}

/// `sqlite3ColumnSetExpr(pParse, pTab, pCol, pExpr)`: set the expression associated with a
/// column. This is usually the DEFAULT value, but might also be the expression that computes
/// the value for a generated column.
fn sqlite3_column_set_expr(p: &mut Parse, tab: TableId, i_col: usize, e: ExprId) {
    let list = p.tab(tab).p_dflt_list;
    let i_dflt = p.tab(tab).a_col[i_col].i_dflt as usize;
    if i_dflt == 0 || list.is_null() || p.l(list).a.len() < i_dflt {
        let n = if list.is_null() { 1 } else { p.l(list).a.len() + 1 };
        p.tabm(tab).a_col[i_col].i_dflt = n as u16;
        let nl = sqlite3_expr_list_append(p, list, e);
        p.tabm(tab).p_dflt_list = nl;
    } else {
        p.lm(list).a[i_dflt - 1].p_expr = e;
    }
}

/// `sqlite3ColumnExpr(pTab, pCol)`: return the expression associated with a column. The
/// expression might be the DEFAULT clause or the AS clause of a generated column. Return
/// NULL if the column has no associated expression.
pub fn sqlite3_column_expr(p: &Parse, tab: TableId, i_col: usize) -> ExprId {
    let t = p.tab(tab);
    let i_dflt = t.a_col[i_col].i_dflt as usize;
    if i_dflt == 0 || !t.is_ordinary() || t.p_dflt_list.is_null() || p.l(t.p_dflt_list).a.len() < i_dflt {
        return ExprId::NULL;
    }
    p.l(t.p_dflt_list).a[i_dflt - 1].p_expr
}

/// `sqlite3AddDefaultValue(pParse, pExpr, zStart, zEnd)`: the expression is the default value
/// for the most recently added column of the table currently under construction.
///
/// Default value expressions must be constant. Raise an exception if this is not the case.
///
/// This routine is called by the parser while in the middle of parsing a CREATE TABLE
/// statement.
pub fn sqlite3_add_default_value(p: &mut Parse, e: ExprId, z_start: usize, z_end: usize) {
    let tab = p.p_new_table;
    if tab.is_null() {
        return;
    }
    let is_init = p.db.init_busy && p.init_i_db != 1;
    let i_col = p.tab(tab).a_col.len() - 1;
    if sqlite3_expr_is_constant_or_function(p, e, is_init as u8) == 0 {
        let msg = pfmsg("default value of column [%s] is not constant", pf![p.tab(tab).a_col[i_col].z_cn_name]);
        p.error_msg(msg);
    } else if p.tab(tab).a_col[i_col].col_flags & COLFLAG_GENERATED as u16 != 0 {
        p.error_msg("cannot use DEFAULT on a generated column");
    } else {
        // A copy of pExpr is used instead of the original, as pExpr contains tokens that
        // point to volatile memory.
        let x = Expr { op: TK_SPAN, z_token: Some(span_dup(p, z_start, z_end)), p_left: e, flags: EP_Skip, ..Expr::default() };
        let x = p.new_expr(x);
        let dflt = sqlite3_expr_dup(p, x, EXPRDUP_REDUCE);
        sqlite3_column_set_expr(p, tab, i_col, dflt);
        // "Reject unauthorized functions from DEFAULT clauses": "if( db->init.busy==0 &&
        // db->xAuth!=0 ){ sqlite3FuncAuth(pParse, pExpr); }"
        if !p.db.init_busy && p.db.x_auth {
            crate::auth::sqlite3_func_auth(p, e);
        }
    }
    if p.in_rename_object() {
        crate::rename::sqlite3_rename_expr_unmap(p, e);
    }
}

/// `makeColumnPartOfPrimaryKey(pParse, pCol)`: make sure the given column is flagged as a
/// part of the PRIMARY KEY; generated columns cannot be.
fn make_column_part_of_primary_key(p: &mut Parse, tab: TableId, i_col: usize) {
    p.tabm(tab).a_col[i_col].col_flags |= COLFLAG_PRIMKEY as u16;
    if p.tab(tab).a_col[i_col].col_flags & COLFLAG_GENERATED as u16 != 0 {
        p.error_msg("generated columns cannot be part of the PRIMARY KEY");
    }
}

/// `sqlite3StringToId(p)`: backwards compatibility hack: a string in the position of a column
/// name of a PRIMARY KEY / UNIQUE / index list is treated as an identifier.
fn sqlite3_string_to_id(p: &mut Parse, e: ExprId) {
    if p.e(e).op == TK_STRING {
        p.em(e).op = TK_ID;
    } else if p.e(e).op == TK_COLLATE && p.e(p.e(e).p_left).op == TK_STRING {
        let l = p.e(e).p_left;
        p.em(l).op = TK_ID;
    }
}

/// `sqlite3HasExplicitNulls(pParse, pList)`: if expression list pList contains an expression
/// that was parsed with an explicit "NULLS FIRST" or "NULLS LAST" clause, leave an error in
/// pParse and return non-zero.
pub fn sqlite3_has_explicit_nulls(p: &mut Parse, list: ExprListId) -> bool {
    if list.nn() {
        for i in 0..p.l(list).a.len() {
            if p.l(list).a[i].b_nulls {
                let sf = p.l(list).a[i].sort_flags;
                let msg = pfmsg("unsupported use of NULLS %s", pf![if sf == 0 || sf == 3 { "FIRST" } else { "LAST" }]);
                p.error_msg(msg);
                return true;
            }
        }
    }
    false
}

/// `sqlite3AddPrimaryKey(pParse, pList, onError, autoInc, sortOrder)`: designate the PRIMARY
/// KEY for the table. pList is a list of names of columns that form the primary key. If pList
/// is NULL, then the most recently added column of the table is the primary key.
///
/// A table can have at most one primary key. If the table already has a primary key (and this
/// is the second primary key) then create an error.
///
/// If the PRIMARY KEY is on a single column whose datatype is INTEGER, then we will try to use
/// that column as the rowid. Set the Table.iPKey field of the table under construction to be
/// the index of the INTEGER PRIMARY KEY column. Table.iPKey is set to -1 if there is no
/// INTEGER PRIMARY KEY.
///
/// If the key is not an INTEGER PRIMARY KEY, then create a unique index for the key. No index
/// is created for INTEGER PRIMARY KEYs.
pub fn sqlite3_add_primary_key(p: &mut Parse, list: ExprListId, on_error: i32, auto_inc: i32, sort_order: i32) {
    if auto_inc != 0 && !sqliters_types::omit::has_autoincrement() {
        p.error_msg("near \"AUTOINCREMENT\": syntax error");
        return;
    }
    let tab = p.p_new_table;
    if tab.is_null() {
        return;
    }
    if p.tab(tab).tab_flags & TF_HasPrimaryKey != 0 {
        let msg = pfmsg("table \"%s\" has more than one primary key", pf![p.tab(tab).z_name]);
        p.error_msg(msg);
        return;
    }
    p.tabm(tab).tab_flags |= TF_HasPrimaryKey;
    let mut i_col: i32 = -1;
    let mut have_col = false;
    let n_term;
    if list.is_null() {
        i_col = p.tab(tab).a_col.len() as i32 - 1;
        have_col = true;
        make_column_part_of_primary_key(p, tab, i_col as usize);
        n_term = 1;
    } else {
        n_term = p.l(list).a.len();
        for i in 0..n_term {
            let ce = sqlite3_expr_skip_collate(p, p.l(list).a[i].p_expr);
            sqlite3_string_to_id(p, ce);
            if p.e(ce).op == TK_ID {
                let name = p.e(ce).tok().to_owned();
                i_col = crate::resolve::sqlite3_column_index(p, tab, &name);
                if i_col >= 0 {
                    have_col = true;
                    make_column_part_of_primary_key(p, tab, i_col as usize);
                }
            }
        }
    }
    // (pCol keeps pointing at the last column found, iCol is the result of the last lookup)
    if n_term == 1
        && have_col
        && i_col >= 0
        && p.tab(tab).a_col[i_col as usize].e_c_type == COLTYPE_INTEGER as u8
        && sort_order != SQLITE_SO_DESC
    {
        if p.in_rename_object() && list.nn() {
            // "sqlite3RenameTokenRemap(pParse, &pTab->iPKey, pCExpr)"
            let c_expr = crate::expr::sqlite3_expr_skip_collate(p, p.l(list).a[0].p_expr);
            crate::rename::sqlite3_rename_token_remap(
                p, Some(crate::rename::RenameKey::TablePk(tab)), crate::rename::RenameKey::Expr(c_expr),
            );
        }
        {
            let t = p.tabm(tab);
            t.i_p_key = i_col as i16;
            t.key_conf = on_error as u8;
            if auto_inc != 0 {
                t.tab_flags |= TF_Autoincrement;
            }
        }
        if list.nn() {
            p.i_pk_sort_order = p.l(list).a[0].sort_flags;
        }
        let _ = sqlite3_has_explicit_nulls(p, list);
    } else if auto_inc != 0 {
        p.error_msg("AUTOINCREMENT is only allowed on an INTEGER PRIMARY KEY");
    } else {
        sqlite3_create_index(p, None, None, SrcListId::NULL, list, on_error, None, ExprId::NULL, sort_order, false, SQLITE_IDXTYPE_PRIMARYKEY as u8);
    }
}

/// `sqlite3AddCheckConstraint(pParse, pCheckExpr, zStart, zEnd)`: add a new CHECK constraint
/// to the table currently under construction.
pub fn sqlite3_add_check_constraint(p: &mut Parse, check: ExprId, z_start: usize, z_end: usize) {
    if !sqliters_types::omit::has_check() {
        return;
    }
    let tab = p.p_new_table;
    let read_only = p.db.a_db.get(p.init_i_db).is_some_and(|d| d.read_only);
    if tab.nn() && !p.in_declare_vtab() && !read_only {
        let l0 = p.tab(tab).p_check;
        let l = sqlite3_expr_list_append(p, l0, check);
        p.tabm(tab).p_check = l;
        if p.cr_constraint_name.n != 0 {
            let t = p.cr_constraint_name;
            sqlite3_expr_list_set_name(p, l, &t, 1);
        } else {
            let b = p.z_sql.as_bytes();
            let mut s = z_start + 1;
            while s < b.len() && is_space(b[s]) {
                s += 1;
            }
            let mut e = z_end;
            while e > s && is_space(b[e - 1]) {
                e -= 1;
            }
            let t = Token { z: s as u32, n: (e - s) as u32 };
            sqlite3_expr_list_set_name(p, l, &t, 1);
            #[cfg(feature = "x-detailed-fk-errors")]
            if let Some(it) = p.lm(l).a.last_mut() {
                it.is_unnamed_check = true;
            }
        }
    }
}

/// `sqlite3AddCollateType(pParse, pToken)`: set the collation function of the most recently
/// parsed table column to the CollSeq given.
pub fn sqlite3_add_collate_type(p: &mut Parse, tok: &Token) {
    let tab = p.p_new_table;
    // "if( (p = pParse->pNewTable)==0 || IN_RENAME_OBJECT ) return;"
    if tab.is_null() || p.in_rename_object() {
        return;
    }
    let i = p.tab(tab).a_col.len() - 1;
    let z_coll = sqlite3_dequote(p.tok_str(tok));
    // sqlite3LocateCollSeq(): while the schema is loaded (initbusy) sqlite3FindCollSeq() is
    // called with create==1, so the collation always "exists"
    if sqlite3_locate_coll_seq(p, &z_coll).is_some() {
        {
            // sqlite3ColumnSetColl(db, &p->aCol[i], zColl)
            let c = &mut p.tabm(tab).a_col[i];
            c.z_coll = Some(z_coll.clone());
            c.col_flags |= COLFLAG_HASCOLL as u16;
        }
        // If the column is declared as "<name> PRIMARY KEY COLLATE <type>", then an index
        // may have been created on this column before the collation type was added. Correct
        // this if it is the case.
        for ix in p.tab(tab).p_index.clone() {
            if p.idx(ix).ai_column[0] as usize == i {
                let x = p.idxm(ix);
                x.az_coll[0] = z_coll.clone();
                x.a_coll_static[0] = false;
            }
        }
    }
}

/// `sqlite3AddGenerated(pParse, pExpr, pType)`: change the most recently parsed column to be
/// a GENERATED ALWAYS AS column.
pub fn sqlite3_add_generated(p: &mut Parse, mut e: ExprId, ty: Option<&Token>) {
    if !sqliters_types::omit::has_generated_columns() {
        p.error_msg("near \"GENERATED\": syntax error");
        return;
    }
    let tab = p.p_new_table;
    if tab.is_null() {
        // generated column in an CREATE TABLE IF NOT EXISTS that already exists
        return;
    }
    let i_col = p.tab(tab).a_col.len() - 1;
    if p.in_declare_vtab() {
        p.error_msg("virtual tables cannot use computed columns");
        return;
    }
    let mut e_type = COLFLAG_VIRTUAL as u16;
    let mut bad = p.tab(tab).a_col[i_col].i_dflt > 0;
    if !bad && let Some(t) = ty {
        let z = p.tok_str(t);
        if z.eq_ignore_ascii_case("virtual") {
            // no-op
        } else if z.eq_ignore_ascii_case("stored") {
            e_type = COLFLAG_STORED as u16;
        } else {
            bad = true;
        }
    }
    if bad {
        let msg = pfmsg("error in generated column \"%s\"", pf![p.tab(tab).a_col[i_col].z_cn_name]);
        p.error_msg(msg);
        return;
    }
    {
        let t = p.tabm(tab);
        if e_type == COLFLAG_VIRTUAL as u16 {
            t.n_nv_col -= 1;
        }
        t.a_col[i_col].col_flags |= e_type;
        t.tab_flags |= e_type as u32;
    }
    if p.tab(tab).a_col[i_col].col_flags & COLFLAG_PRIMKEY as u16 != 0 {
        make_column_part_of_primary_key(p, tab, i_col); // For the error message
    }
    if e.nn() && p.e(e).op == TK_ID {
        // The value of a generated column needs to be a real expression, not just a
        // reference to another column, in order for covering index optimizations to work
        // correctly. So if the value is not an expression, turn it into one by adding a unary
        // "+" operator.
        e = sqlite3_p_expr(p, TK_UPLUS, e, ExprId::NULL);
    }
    if e.nn() && p.e(e).op != TK_RAISE {
        let aff = p.tab(tab).a_col[i_col].affinity;
        p.em(e).aff_expr = aff;
    }
    sqlite3_column_set_expr(p, tab, i_col, e);
}

/// `sqlite3CreateForeignKey(pParse, pFromCol, pTo, pToCol, flags)`: this routine is called to
/// create a new foreign key on the table currently under construction. pFromCol determines
/// which columns in the current table point to the foreign key. If pFromCol==0 then connect
/// the key to the last column inserted. pTo is the name of the table referred to (a.k.a the
/// "parent" table). pToCol is a list of tables in the parent pTo that the foreign key points
/// to. flags contains all information about the conflict resolution algorithms specified in
/// the ON DELETE, ON UPDATE and ON INSERT clauses.
///
/// An FKey structure is created and added to the table currently under construction in the
/// pParse->pNewTable field.
///
/// The foreign key is set for IMMEDIATE processing. A subsequent call to
/// sqlite3DeferForeignKey() might change this to DEFERRED.
pub fn sqlite3_create_foreign_key(p: &mut Parse, from_col: ExprListId, to: &Token, to_col: ExprListId, flags: i32) {
    let tab = p.p_new_table;
    if tab.is_null() || p.in_declare_vtab() {
        return;
    }
    let n_col;
    if from_col.is_null() {
        let i_col = p.tab(tab).a_col.len() as i32 - 1;
        if i_col < 0 {
            return;
        }
        if to_col.nn() && p.l(to_col).a.len() != 1 {
            let msg = pfmsg("foreign key on %s should reference only one column of table %s", pf![p.tab(tab).a_col[i_col as usize].z_cn_name, p.tok_str(to)]);
            p.error_msg_tok(msg, to);
            return;
        }
        n_col = 1;
    } else if to_col.nn() && p.l(to_col).a.len() != p.l(from_col).a.len() {
        p.error_msg("number of columns in foreign key does not match the number of columns in the referenced table");
        return;
    } else {
        n_col = p.l(from_col).a.len();
    }
    // (the foreign key's identity for rename tokens: how many the table had before it, as
    // the list is extended at its head)
    let fk_ord = p.tab(tab).p_fkey.len() as u32;
    if p.in_rename_object() {
        // "sqlite3RenameTokenMap(pParse, (void*)z, pTo)" for pFKey->zTo
        crate::rename::sqlite3_rename_token_map(p, crate::rename::RenameKey::FkTo(tab, fk_ord), to);
    }
    #[cfg(feature = "x-detailed-fk-errors")]
    let constraint_name = (p.cr_constraint_name.n != 0)
        .then(|| sqlite3_dequote(p.tok_str(&p.cr_constraint_name)));
    let mut fk = FKey {
        z_to: sqlite3_dequote(p.tok_str(to)),
        a_col: Vec::with_capacity(n_col),
        is_deferred: false,
        a_action: [(flags & 0xff) as u8, ((flags >> 8) & 0xff) as u8],
        #[cfg(feature = "x-detailed-fk-errors")]
        constraint_name,
    };
    if from_col.is_null() {
        fk.a_col.push((p.tab(tab).a_col.len() as i32 - 1, None));
    } else {
        for i in 0..n_col {
            let name = p.l(from_col).a[i].z_e_name.clone().unwrap_or_default();
            let j = p.tab(tab).a_col.iter().position(|c| c.z_cn_name.eq_ignore_ascii_case(&name));
            match j {
                Some(j) => {
                    fk.a_col.push((j as i32, None));
                    if p.in_rename_object() {
                        // "sqlite3RenameTokenRemap(pParse, &pFKey->aCol[i], pFromCol->a[i].zEName)"
                        crate::rename::sqlite3_rename_token_remap(
                            p,
                            Some(crate::rename::RenameKey::FkCol(tab, fk_ord, i as u32)),
                            crate::rename::RenameKey::EName(from_col, i as u32),
                        );
                    }
                }
                None => {
                    p.error_msgf("unknown column \"%s\" in foreign key definition", &pf![name]);
                    return;
                }
            }
        }
    }
    if to_col.nn() {
        for i in 0..n_col {
            fk.a_col[i].1 = p.l(to_col).a[i].z_e_name.clone();
            if p.in_rename_object() {
                // "sqlite3RenameTokenRemap(pParse, z, pToCol->a[i].zEName)"
                crate::rename::sqlite3_rename_token_remap(
                    p,
                    Some(crate::rename::RenameKey::FkToCol(tab, fk_ord, i as u32)),
                    crate::rename::RenameKey::EName(to_col, i as u32),
                );
            }
        }
    }
    // hash.c:266, build.c:3876 (trunk 195a22d): enforce SQLITE_TESTCTRL_MXHASH on fkeyHash.
    let mx_hash = sqliters_types::mx_hash();
    if mx_hash != u32::MAX && !p.in_rename_object() {
        let i_db = p.tab(tab).i_db as usize;
        let to_key = fk.z_to.to_ascii_lowercase();
        let mut parents: std::collections::HashSet<String> = std::collections::HashSet::new();
        if let Some(sch) = p.a_schema.get(i_db) {
            for &t in sch.tbl_hash.values() {
                for existing in &p.tab(t).p_fkey {
                    parents.insert(existing.z_to.to_ascii_lowercase());
                }
            }
        }
        for existing in &p.tab(tab).p_fkey {
            parents.insert(existing.z_to.to_ascii_lowercase());
        }
        if !parents.contains(&to_key) && parents.len() >= mx_hash as usize {
            p.oom_fault();
            return;
        }
    }
    // Link the foreign key to the table as the last step: pFKey->pNextFrom = p->u.tab.pFKey
    p.tabm(tab).p_fkey.insert(0, fk);
}

/// `sqlite3DeferForeignKey(pParse, isDeferred)`: this routine is called when an INITIALLY
/// IMMEDIATE or INITIALLY DEFERRED clause is seen as part of a foreign key definition. The
/// isDeferred parameter is 1 for INITIALLY DEFERRED and 0 for INITIALLY IMMEDIATE. The
/// behavior of the most recently created foreign key is adjusted accordingly.
pub fn sqlite3_defer_foreign_key(p: &mut Parse, is_deferred: i32) {
    let tab = p.p_new_table;
    if tab.is_null() || !p.tab(tab).is_ordinary() {
        return;
    }
    if let Some(fk) = p.tabm(tab).p_fkey.first_mut() {
        fk.is_deferred = is_deferred != 0;
    }
}

/// `hasColumn(aiCol, nCol, x)`: return true if any of the first nCol entries of aiCol[] is x.
fn has_column(ai_col: &[i16], n_col: usize, x: i16) -> bool {
    ai_col[..n_col].contains(&x)
}

/// `isDupColumn(pIdx, nKey, pPk, iCol)`: return true if any of the first nKey entries of
/// index pIdx exactly match the iCol-th entry of pPk. pPk is always a WITHOUT ROWID PRIMARY
/// KEY index and pIdx is an index on the same table.
fn is_dup_column(idx: &Index, n_key: usize, pk_ai_column: i16, pk_coll: &str) -> bool {
    (0..n_key).any(|i| idx.ai_column[i] == pk_ai_column && idx.az_coll[i].eq_ignore_ascii_case(pk_coll))
}

/// `recomputeColumnsNotIndexed(pIdx)`: recompute the colNotIdxed field of the Index.
fn recompute_columns_not_indexed(p: &mut Parse, ix: IndexId) {
    let tab = p.idx(ix).p_table;
    let mut m: Bitmask = 0;
    for j in (0..p.idx(ix).n_column as usize).rev() {
        let x = p.idx(ix).ai_column[j] as i32;
        if x >= 0 && (p.tab(tab).a_col[x as usize].col_flags & COLFLAG_VIRTUAL as u16) == 0 && x < BMS - 1 {
            m |= 1u64 << x;
        }
    }
    p.idxm(ix).col_not_idxed = !m;
}

/// `estimateTableWidth(pTab)`: estimate the total row width for a table.
fn estimate_table_width(p: &mut Parse, tab: TableId) {
    let t = p.tabm(tab);
    let mut w: u32 = t.a_col.iter().map(|c| c.sz_est as u32).sum();
    if t.i_p_key < 0 {
        w += 1;
    }
    t.sz_tab_row = sqlite3_log_est(w as u64 * 4);
}

/// `estimateIndexWidth(pIdx)`: estimate the average size of a row for an index.
fn estimate_index_width(p: &mut Parse, ix: IndexId) {
    let tab = p.idx(ix).p_table;
    let mut w: u32 = 0;
    for i in 0..p.idx(ix).n_column as usize {
        let x = p.idx(ix).ai_column[i];
        w += if x < 0 { 1 } else { p.tab(tab).a_col[x as usize].sz_est as u32 };
    }
    p.idxm(ix).sz_idx_row = sqlite3_log_est(w as u64 * 4);
}

/// `resizeIndexObject(pParse, pIdx, N)`: resize an Index object to hold N columns total.
/// The new `aiRowLogEst[]` holds the first nKeyCol+1 values in an area of N entries that is
/// directly followed by `aiColumn[]` (see `Index.is_resized`).
fn resize_index_object(p: &mut Parse, ix: IndexId, n: usize) {
    let x = p.idxm(ix);
    if x.n_column as usize >= n {
        return;
    }
    let n_key = x.n_key_col as usize;
    // memcpy(.., pIdx->azColl / aiColumn / aSortOrder, nColumn entries); the rest is zero
    let nc = x.n_column as usize;
    x.az_coll.truncate(nc);
    x.a_coll_static.truncate(nc);
    x.ai_column.truncate(nc);
    x.a_sort_order.truncate(nc);
    x.ai_row_log_est.truncate(n_key + 1);
    x.ai_row_log_est.resize(n, 0);
    x.az_coll.resize(n, "BINARY".to_owned());
    x.a_coll_static.resize(n, true);
    x.ai_column.resize(n, 0);
    x.a_sort_order.resize(n, 0);
    x.n_column = n as u16;
    x.is_resized = true;
}

/// `convertToWithoutRowidTable(pParse, pTab)`: this routine runs at the end of parsing a
/// CREATE TABLE statement that has a WITHOUT ROWID clause. The job of this routine is to
/// convert both the internal schema representation and the generated VDBE code so that the
/// table is really a WITHOUT ROWID table.
///
/// Changes include:
///
///     (1)  Set all columns of the PRIMARY KEY schema object to be NOT NULL.
///     (2)  Convert P3 parameter of the OP_CreateBtree from BTREE_INTKEY into BTREE_BLOBKEY.
///     (3)  Bypass the creation of the sqlite_schema table entry for the PRIMARY KEY as the
///          data btree for the table is now identified by the sqlite_schema table entry of
///          the table itself.
///     (4)  Set the Index.tnum of the PRIMARY KEY Index object in the schema to be the table
///          btree root page.
///     (5)  Add all table columns to the PRIMARY KEY Index object so that the PRIMARY KEY is
///          a covering index. The surplus columns are part of KeyInfo.nAllField and are not
///          used for sorting or lookup or uniqueness checks.
///     (6)  Replace the rowid tail on all automatically generated UNIQUE indices with the
///          PRIMARY KEY columns (for an INTEGER PRIMARY KEY this is the index created here).
fn convert_to_without_rowid_table(p: &mut Parse, tab: TableId) {
    // Mark every PRIMARY KEY column as NOT NULL (except for imposter tables)
    if !p.init_imposter {
        let t = p.tabm(tab);
        for c in t.a_col.iter_mut() {
            if (c.col_flags & COLFLAG_PRIMKEY as u16) != 0 && c.not_null == OE_None as u8 {
                c.not_null = OE_Abort as u8;
            }
        }
        t.tab_flags |= TF_HasNotNull;
    }

    // Convert the P3 operand of the OP_CreateBtree opcode from BTREE_INTKEY into
    // BTREE_BLOBKEY.
    let codes = !p.db.init_busy && !p.in_declare_vtab();
    if codes && p.cr_addr_cr_tab != 0 {
        let a = p.cr_addr_cr_tab;
        p.v.change_p3(a, crate::ddl::BTREE_BLOBKEY);
    }

    // Locate the PRIMARY KEY index. Or, if this table was originally an INTEGER PRIMARY KEY
    // table, create a new PRIMARY KEY index.
    let pk;
    if p.tab(tab).i_p_key >= 0 {
        let name = p.tab(tab).a_col[p.tab(tab).i_p_key as usize].z_cn_name.clone();
        let e = sqlite3_expr_alloc_str(p, TK_ID, Some(&name), 0);
        let list = sqlite3_expr_list_append(p, ExprListId::NULL, e);
        if p.in_rename_object() {
            // "sqlite3RenameTokenRemap(pParse, pList->a[0].pExpr, &pTab->iPKey)"
            let e0 = p.l(list).a[0].p_expr;
            crate::rename::sqlite3_rename_token_remap(
                p, Some(crate::rename::RenameKey::Expr(e0)), crate::rename::RenameKey::TablePk(tab),
            );
        }
        p.lm(list).a[0].sort_flags = p.i_pk_sort_order;
        p.tabm(tab).i_p_key = -1;
        let key_conf = p.tab(tab).key_conf as i32;
        sqlite3_create_index(p, None, None, SrcListId::NULL, list, key_conf, None, ExprId::NULL, 0, false, SQLITE_IDXTYPE_PRIMARYKEY as u8);
        if p.n_err != 0 {
            p.tabm(tab).tab_flags &= !TF_WithoutRowid;
            return;
        }
        pk = sqlite3_primary_key_index(p, tab);
    } else {
        pk = sqlite3_primary_key_index(p, tab);
        // Remove all redundant columns from the PRIMARY KEY. For example, change
        // "PRIMARY KEY(a,b,a,b,c,b,c,d)" into just "PRIMARY KEY(a,b,c,d)". Later code assumes
        // the PRIMARY KEY contains no repeated columns.
        let x = p.idxm(pk);
        let mut j = 1;
        for i in 1..x.n_key_col as usize {
            let (c, coll) = (x.ai_column[i], x.az_coll[i].clone());
            if is_dup_column(x, j, c, &coll) {
                x.n_column -= 1;
            } else {
                x.az_coll[j] = x.az_coll[i].clone();
                x.a_coll_static[j] = x.a_coll_static[i];
                x.a_sort_order[j] = x.a_sort_order[i];
                x.ai_column[j] = x.ai_column[i];
                j += 1;
            }
        }
        x.n_key_col = j as u16;
    }
    let n_pk;
    {
        let tnum = p.tab(tab).tnum;
        let imposter = p.init_imposter;
        let x = p.idxm(pk);
        x.is_covering = true;
        // "if( !db->init.imposterTable ) pPk->uniqNotNull = 1;" (build.c:2585)
        if !imposter {
            x.uniq_not_null = true;
        }
        x.n_column = x.n_key_col;
        n_pk = x.n_key_col as usize;
        // Bypass the creation of the PRIMARY KEY btree and the sqlite_schema table entry
        // that are normally generated for the index (the table btree is the PRIMARY KEY).
        let pk_tnum = x.tnum;
        // The root page of the PRIMARY KEY is the table root page
        x.tnum = tnum;
        if codes && pk_tnum > 0 {
            p.v.change_opcode(pk_tnum as i32, sqliters_vdbe::opcodes::OP_Goto);
        }
    }

    // Update the in-memory representation of all UNIQUE indices by converting the final
    // rowid column into one or more columns of the PRIMARY KEY.
    let (pk_cols, pk_colls, pk_static, pk_sort) = {
        let x = p.idx(pk);
        (x.ai_column[..n_pk].to_vec(), x.az_coll[..n_pk].to_vec(), x.a_coll_static[..n_pk].to_vec(), x.a_sort_order[..n_pk].to_vec())
    };
    for ix in p.tab(tab).p_index.clone() {
        if p.idx(ix).is_primary_key() {
            continue;
        }
        let n_key = p.idx(ix).n_key_col as usize;
        let n = (0..n_pk).filter(|&i| !is_dup_column(p.idx(ix), n_key, pk_cols[i], &pk_colls[i])).count();
        if n == 0 {
            // This index is a superset of the primary key
            p.idxm(ix).n_column = n_key as u16;
            continue;
        }
        resize_index_object(p, ix, n_key + n);
        let mut j = n_key;
        for i in 0..n_pk {
            if !is_dup_column(p.idx(ix), n_key, pk_cols[i], &pk_colls[i]) {
                let x = p.idxm(ix);
                x.ai_column[j] = pk_cols[i];
                x.az_coll[j] = pk_colls[i].clone();
                x.a_coll_static[j] = pk_static[i];
                if pk_sort[i] != 0 {
                    // See ticket https://sqlite.org/src/info/bba7b69f9849b5bf
                    x.b_asc_key_bug = true;
                }
                j += 1;
            }
        }
    }

    // Add all table columns to the PRIMARY KEY index
    let n_col = p.tab(tab).a_col.len();
    let n_extra = (0..n_col)
        .filter(|&i| !has_column(&p.idx(pk).ai_column, n_pk, i as i16) && (p.tab(tab).a_col[i].col_flags & COLFLAG_VIRTUAL as u16) == 0)
        .count();
    resize_index_object(p, pk, n_pk + n_extra);
    let mut j = n_pk;
    for i in 0..n_col {
        if !has_column(&p.idx(pk).ai_column, j, i as i16) && (p.tab(tab).a_col[i].col_flags & COLFLAG_VIRTUAL as u16) == 0 {
            let z_coll = sqlite3_column_coll(&p.tab(tab).a_col[i]).map(|z| z.to_owned());
            let x = p.idxm(pk);
            x.ai_column[j] = i as i16;
            x.a_coll_static[j] = z_coll.is_none();
            x.az_coll[j] = z_coll.unwrap_or_else(|| "BINARY".to_owned());
            j += 1;
        }
    }
    recompute_columns_not_indexed(p, pk);
}

/// `sqlite3EndTable(pParse, pCons, pEnd, tabOpts, pSelect)`: this routine is called to report
/// the final ")" that terminates a CREATE TABLE statement.
///
/// The table structure that other action routines have been building is added to the
/// internal hash tables, assuming no errors have occurred.
///
/// An entry for the table is made in the schema table on disk, unless this is a temporary
/// table or db->init.busy==1. When db->init.busy==1 it means we are reading the sqlite_schema
/// table on the disk. So do not write to the disk again. Extract the root page number for the
/// table from the db->init.newTnum field. (The page number should have been put there by the
/// sqliteInit.c routine.)
pub fn sqlite3_end_table(
    p: &mut Parse,
    cons: Option<&Token>,
    end: Option<&Token>,
    tab_opts: u32,
    select: SelectId,
) {
    if end.is_none() && select.is_null() {
        return;
    }
    let tab = p.p_new_table;
    if tab.is_null() {
        return;
    }
    let tab_db = p.db.a_db[p.tab(tab).i_db.max(0) as usize].z_db_s_name.clone();
    if select.is_null() && crate::vtab::sqlite3_shadow_table_name(p, &p.tab(tab).z_name.clone(), Some(&tab_db)) {
        p.tabm(tab).tab_flags |= TF_Shadow;
    }

    // build.c:2822 (trunk 034c950): VACUUM never generates CREATE TABLE AS SELECT.
    // This statement must come from a corrupt sqlite_schema entry.
    if select.nn() && (p.db.m_db_flags & DBFLAG_Vacuum as u32) != 0 {
        p.n_err += 1;
        p.rc = SQLITE_CORRUPT;
        return;
    }

    // If the db->init.busy is 1 it means we are reading the SQL off the "sqlite_schema" or
    // "sqlite_temp_schema" table on the disk. So do not write to the disk again. Extract the
    // root page number for the table from the db->init.newTnum field.
    if p.db.init_busy {
        if select.nn() || (!p.tab(tab).is_ordinary() && p.init_new_tnum != 0) {
            p.error_msg("");
            return;
        }
        let tnum = p.init_new_tnum;
        let t = p.tabm(tab);
        t.tnum = tnum;
        if tnum == 1 {
            t.tab_flags |= TF_Readonly;
        }
    }

    // Special processing for tables that include the STRICT keyword:
    //
    //   *  Do not allow custom column datatypes. Every column must have a datatype that is
    //      one of INT, INTEGER, REAL, TEXT, ANY or BLOB.
    //
    //   *  If a PRIMARY KEY is defined, other than the INTEGER PRIMARY KEY, then all columns
    //      of the PRIMARY KEY must have a NOT NULL constraint.
    #[cfg(feature = "x-default-strict")]
    let effective_tab_opts = if !p.db.init_busy
        && !p.in_declare_vtab()
        && select.is_null()
        && p.tab(tab).is_ordinary()
        && (tab_opts & TF_Strict) == 0
        && (p.tab(tab).tab_flags & TF_Shadow) == 0
        && !p.tab(tab).z_name.to_ascii_lowercase().starts_with("sqlite_")
        && (p.db.x_flags & sqliters_types::xflags::XFLAG_DEFAULT_STRICT) != 0
    {
        tab_opts | TF_Strict
    } else {
        tab_opts
    };
    #[cfg(not(feature = "x-default-strict"))]
    let effective_tab_opts = tab_opts;
    if effective_tab_opts & TF_Strict != 0 {
        p.tabm(tab).tab_flags |= TF_Strict;
        for ii in 0..p.tab(tab).a_col.len() {
            let (e_c_type, col_flags) = (p.tab(tab).a_col[ii].e_c_type, p.tab(tab).a_col[ii].col_flags);
            if e_c_type == COLTYPE_CUSTOM as u8 {
                let t = p.tab(tab);
                let msg = if col_flags & COLFLAG_HASTYPE as u16 != 0 {
                    pfmsg("unknown datatype for %s.%s: \"%s\"", pf![t.z_name, t.a_col[ii].z_cn_name, sqlite3_column_type(&t.a_col[ii], Some("")).unwrap_or("")])
                } else {
                    pfmsg("missing datatype for %s.%s", pf![t.z_name, t.a_col[ii].z_cn_name])
                };
                p.error_msg(msg);
                return;
            } else if e_c_type == COLTYPE_ANY as u8 {
                p.tabm(tab).a_col[ii].affinity = SQLITE_AFF_BLOB;
            }
            if (col_flags & COLFLAG_PRIMKEY as u16) != 0
                && p.tab(tab).i_p_key as i32 != ii as i32
                && p.tab(tab).a_col[ii].not_null == OE_None as u8
            {
                let t = p.tabm(tab);
                t.a_col[ii].not_null = OE_Abort as u8;
                t.tab_flags |= TF_HasNotNull;
            }
        }
    }

    // Special processing for WITHOUT ROWID Tables
    if tab_opts & TF_WithoutRowid != 0 {
        if p.tab(tab).tab_flags & TF_Autoincrement != 0 {
            p.error_msg("AUTOINCREMENT not allowed on WITHOUT ROWID tables");
            return;
        }
        if p.tab(tab).tab_flags & TF_HasPrimaryKey == 0 {
            let msg = pfmsg("PRIMARY KEY missing on table %s", pf![p.tab(tab).z_name]);
            p.error_msg(msg);
            return;
        }
        p.tabm(tab).tab_flags |= TF_WithoutRowid | TF_NoVisibleRowid;
        convert_to_without_rowid_table(p, tab);
    }

    // Resolve names in all CHECK constraint expressions.
    if p.tab(tab).p_check.nn() {
        let check = p.tab(tab).p_check;
        crate::resolve::sqlite3_resolve_self_reference(p, tab, NC_IsCheck, ExprId::NULL, check);
        if p.n_err != 0 {
            // If errors are seen, delete the CHECK constraints now, else they might actually
            // be used if PRAGMA writable_schema=ON is set.
            p.tabm(tab).p_check = ExprListId::NULL;
        }
    }
    if p.tab(tab).tab_flags & TF_HasGenerated != 0 {
        let mut n_ng = 0;
        for ii in 0..p.tab(tab).a_col.len() {
            if p.tab(tab).a_col[ii].col_flags & COLFLAG_GENERATED as u16 != 0 {
                let x = sqlite3_column_expr(p, tab, ii);
                if crate::resolve::sqlite3_resolve_self_reference(p, tab, NC_GenCol, x, ExprListId::NULL) != 0 {
                    // If there are errors in resolving the expression, change the expression
                    // to a NULL.
                    let null = sqlite3_expr_alloc_str(p, TK_NULL, None, 0);
                    sqlite3_column_set_expr(p, tab, ii, null);
                }
            } else {
                n_ng += 1;
            }
        }
        if n_ng == 0 {
            p.error_msg("must have at least one non-generated column");
            return;
        }
    }

    // Estimate the average row size for the table and for all implied indices
    estimate_table_width(p, tab);
    for ix in p.tab(tab).p_index.clone() {
        estimate_index_width(p, ix);
    }

    // If not initializing, then create a record for the new table in the schema table of the
    // database.
    //
    // If this is a TEMPORARY table, write the entry into the auxiliary file instead of into
    // the main database file.
    if p.in_declare_vtab() && select.nn() {
        p.error_msg("SQL logic error");
        return;
    }
    #[cfg(feature = "x-strict-fk-ddl")]
    if !p.db.init_busy
        && !p.in_declare_vtab()
        && (p.db.x_flags & sqliters_types::xflags::XFLAG_STRICT_FK_DDL) != 0
    {
        let n_fk = p.tab(tab).p_fkey.len();
        let tab_name = p.tab(tab).z_name.clone();
        for fk_idx in 0..n_fk {
            let z_to = p.tab(tab).p_fkey[fk_idx].z_to.clone();
            let parent = if z_to.eq_ignore_ascii_case(&tab_name) {
                tab
            } else {
                sqlite3_find_table(p, &z_to, Some(&tab_db))
            };
            if parent.nn() && p.tab(parent).is_ordinary() {
                if crate::fkey::sqlite3_fk_locate_index(p, parent, (tab, fk_idx), false).is_err() {
                    return;
                }
            }
        }
    }
    if !p.db.init_busy && !p.in_declare_vtab() {
        let n_err = p.n_err;
        crate::ddl::end_table_code(p, tab, select, tab_opts, end);
        if p.n_err != n_err || p.unsupported.is_some() {
            return;
        }
    }

    // Add the table to the in-memory representation of the database.
    if p.db.init_busy {
        let i_db = p.tab(tab).i_db as usize;
        let key = p.tab(tab).z_name.to_ascii_lowercase();
        // hash.c:266, build.c:3115 (trunk 195a22d): enforce SQLITE_TESTCTRL_MXHASH on tblHash.
        if !p.a_schema[i_db].tbl_hash.contains_key(&key)
            && p.a_schema[i_db].tbl_hash.len() >= sqliters_types::mx_hash() as usize
        {
            p.oom_fault();
            return;
        }
        p.a_schema[i_db].tbl_hash.insert(key, tab);
        let zn = p.tab(tab).z_name.clone();
        p.a_schema[i_db].tbl_order.insert(&zn, tab);
        p.p_new_table = TableId::NULL;
        // If this is the magic sqlite_sequence table used by autoincrement, then record a
        // pointer to this table in the main database structure so that INSERT can find the
        // table easily.
        if p.tab(tab).z_name == "sqlite_sequence" {
            p.a_schema[i_db].p_seq_tab = tab;
        }
        // (the table is in the schema's tblHash: its objects are the schema's, also when this
        // is not a load of the schema table but a statement run with db->init.busy set, the
        // SQLITE_TESTCTRL_IMPOSTER one)
        p.note_schema_arena_end();
    }

    if select.is_null() && p.tab(tab).is_ordinary() {
        if let Some(end) = end {
            let cons = match cons {
                Some(c) if c.z != Token::NO_Z => *c,
                _ => *end,
            };
            let ofs = 13 + cons.z as i32 - p.s_name_token.z as i32;
            p.tabm(tab).add_col_offset = ofs;
        }
    }
}

/// `sqlite3CreateView(pParse, pBegin, pName1, pName2, pCNames, pSelect, isTemp, noErr)`: the
/// parser calls this routine in order to create a new VIEW.
#[allow(clippy::too_many_arguments)]
pub fn sqlite3_create_view(
    p: &mut Parse,
    begin: Option<&Token>,
    name1: &Token,
    name2: &Token,
    c_names: ExprListId,
    select: SelectId,
    is_temp: bool,
    no_err: bool,
) {
    if !sqliters_types::omit::has_view() {
        p.error_msg("near \"VIEW\": syntax error");
        return;
    }
    create_view_body(p, begin, name1, name2, c_names, select, is_temp, no_err);
    // create_view_fail: "if( IN_RENAME_OBJECT ){ sqlite3RenameExprlistUnmap(pParse, pCNames); }"
    if p.in_rename_object() {
        crate::rename::sqlite3_rename_exprlist_unmap(p, c_names);
    }
}

#[allow(clippy::too_many_arguments)]
fn create_view_body(
    p: &mut Parse,
    begin: Option<&Token>,
    name1: &Token,
    name2: &Token,
    c_names: ExprListId,
    select: SelectId,
    is_temp: bool,
    no_err: bool,
) {
    if p.n_var > 0 {
        p.error_msg("parameters are not allowed in views");
        return;
    }
    sqlite3_start_table(p, name1, name2, is_temp, true, None, no_err);
    let tab = p.p_new_table;
    if tab.is_null() || p.n_err != 0 {
        return;
    }

    // Legacy versions of SQLite allowed the use of the magic "rowid" column on a view, even
    // though views do not have rowids. SQLITE_ALLOW_ROWID_IN_VIEW is not compiled: never
    // allow rowid in view.
    p.tabm(tab).tab_flags |= TF_NoVisibleRowid;

    let mut name = Token::EMPTY;
    sqlite3_two_part_name(p, name1, name2, &mut name);
    p.fix_name = p.tok_str(&name).to_owned();
    p.fix_name_tok = name;
    let i_db = p.tab(tab).i_db;
    // sqlite3FixInit(&sFix, pParse, iDb, "view", pName); sqlite3FixSelect(&sFix, pSelect)
    if fix_select(p, select, i_db) {
        return;
    }

    // Make a copy of the entire SELECT statement that defines the view. This will force all
    // the Expr.token.z values to be dynamically allocated rather than point to the input
    // string - which means that they will persist after the current sqlite3_exec() call
    // returns.
    p.sm(select).sel_flags |= SF_View;
    // "if( IN_RENAME_OBJECT ){ p->u.view.pSelect = pSelect; ... }else{ ...SelectDup... }"
    let dup = if p.in_rename_object() { select } else { sqlite3_select_dup(p, select, EXPRDUP_REDUCE) };
    let check = sqlite3_expr_list_dup(p, c_names, EXPRDUP_REDUCE);
    {
        let t = p.tabm(tab);
        t.p_select = dup;
        t.p_check = check;
        t.e_tab_type = TABTYP_VIEW as u8;
    }
    // Locate the end of the CREATE VIEW statement. Make sEnd point to the end.
    let mut s_end = p.s_last_token;
    let b = p.z_sql.as_bytes();
    if b.get(s_end.z as usize).copied().unwrap_or(0) != b';' {
        s_end.z += s_end.n;
    }
    s_end.n = 0;
    let begin_z = begin.map_or(0, |t| t.z as usize);
    let mut n = s_end.z as usize - begin_z;
    while n > 0 && crate::util::is_space(b[begin_z + n - 1]) {
        n -= 1;
    }
    let s_end = Token {
        z: (begin_z + n - 1) as u32,
        n: 1,
    };

    // Use sqlite3EndTable() to add the view to the schema table
    sqlite3_end_table(p, None, Some(&s_end), 0, SelectId::NULL);
}

/// `sqlite3CreateIndex(pParse, pName1, pName2, pTblName, pList, onError, pStart, pPIWhere,
/// sortOrder, ifNotExist, idxType)`: create a new index for an SQL table. pName1.pName2 is
/// the name of the index and pTblName is the name of the table that is to be indexed. Both
/// will be NULL for a primary key or an index that is created to satisfy a UNIQUE constraint.
/// If pTable and pIndex are NULL, use pParse->pNewTable as the table to be indexed.
/// pParse->pNewTable is a table that is currently being constructed by a CREATE TABLE
/// statement.
///
/// pList is a list of columns to be indexed. pList will be NULL if this is a primary key or
/// unique-constraint on the most recent column added to the table currently under
/// construction.
#[allow(clippy::too_many_arguments)]
pub fn sqlite3_create_index(
    p: &mut Parse,
    name1: Option<&Token>,
    name2: Option<&Token>,
    tbl_name: SrcListId,
    mut list: ExprListId,
    on_error: i32,
    _start: Option<&Token>,
    pi_where: ExprId,
    sort_order: i32,
    if_not_exist: bool,
    idx_type: u8,
) {
    if p.n_err != 0 {
        return;
    }
    if p.in_declare_vtab() && idx_type != SQLITE_IDXTYPE_PRIMARYKEY as u8 {
        return;
    }
    if !p.db.init_busy {
        crate::schema::sqlite3_read_schema(p);
    }
    if sqlite3_has_explicit_nulls(p, list) {
        return;
    }

    // Find the table that is to be indexed. Return early if not found.
    let tab;
    let i_db: usize;
    let mut pk = IndexId::NULL; // PRIMARY KEY index for WITHOUT ROWID tables
    let mut name = Token::EMPTY;
    let mut have_name = false;
    if tbl_name.nn() {
        // Use the two-part index name to determine the database to search for the table.
        // 'Fix' the table name to this db before looking up the table.
        let (n1, n2) = (*name1.expect("index name"), *name2.expect("index name"));
        let mut d = sqlite3_two_part_name(p, &n1, &n2, &mut name);
        if d < 0 {
            return;
        }
        have_name = true;
        // "if( !db->init.busy && !IN_RENAME_OBJECT && (db->mDbFlags & DBFLAG_Vacuum)==0 )"
        if !p.db.init_busy && !p.in_rename_object() && (p.db.m_db_flags & DBFLAG_Vacuum as u32) == 0 {
            let t = crate::delete::sqlite3_src_list_lookup(p, tbl_name);
            if p.unsupported.is_some() {
                return;
            }
            if n2.n == 0 && t.nn() && p.tab(t).i_db == 1 {
                d = 1;
            }
        }
        i_db = d as usize;
        // sqlite3FixInit(&sFix, pParse, iDb, "index", pName); sqlite3FixSrcList(&sFix, pTblName)
        if i_db != 1 {
            let it = &mut p.srcm(tbl_name).a[0];
            it.i_fixed_db = i_db as i32;
            it.from_ddl = true;
            it.fixed_schema = true;
        }
        tab = sqlite3_locate_table_item(p, 0, tbl_name, 0);
        if tab.is_null() {
            return;
        }
        if i_db == 1 && p.tab(tab).i_db != 1 {
            let msg = pfmsg("cannot create a TEMP index on non-TEMP table \"%s\"", pf![p.tab(tab).z_name]);
            p.error_msg(msg);
            return;
        }
        if !p.tab(tab).has_rowid() {
            pk = sqlite3_primary_key_index(p, tab);
        }
    } else {
        tab = p.p_new_table;
        if tab.is_null() {
            return;
        }
        i_db = p.tab(tab).i_db as usize;
    }

    // build.c:4196 (trunk cff504a): a database that has an index on sqlite_schema is malformed.
    if tbl_name.nn() && p.tab(tab).z_name.eq_ignore_ascii_case(crate::auth::schema_table(i_db as i32)) {
        let n = p.tab(tab).z_name.clone();
        p.error_msgf("table %s may not be indexed", &pf![n]);
        return;
    }

    // (trunk dcb8522) a shadow table may not be indexed either when shadow tables are
    // read-only (defensive mode)
    if !p.db.init_busy
        && ((p.tab(tab).z_name.len() >= 7
            && p.tab(tab).z_name.as_bytes()[..7].eq_ignore_ascii_case(b"sqlite_")
            && tbl_name.nn())
            || ((p.tab(tab).tab_flags & TF_Shadow) != 0 && crate::ddl::sqlite3_read_only_shadow_tables(p)))
    {
        let n = p.tab(tab).z_name.clone();
        p.error_msgf("table %s may not be indexed", &pf![n]);
        return;
    }
    if p.tab(tab).is_view() {
        p.error_msg("views may not be indexed");
        return;
    }
    if p.tab(tab).is_virtual() {
        p.error_msg("virtual tables may not be indexed");
        return;
    }

    // Find the name of the index. Make sure there is not already another index or table with
    // the same name.
    //
    // Exception: If we are reading the names of permanent indices from the sqlite_schema
    // table (because some other process changed the schema) and one of the index names
    // collides with the name of a temporary table or index, then we will continue to process
    // this index.
    //
    // If pName==0 it means that we are dealing with a primary key or UNIQUE constraint. We
    // have to invent our own name.
    let z_name: String;
    if have_name {
        z_name = sqlite3_dequote(p.tok_str(&name));
        let tname = p.tab(tab).z_name.clone();
        let z_db = p.db.a_db[i_db].z_db_s_name.clone();
        if sqlite3_check_object_name(p, &z_name, "index", &tname, &z_db) {
            return;
        }
        if !p.in_rename_object() {
            let zdb = p.db.a_db[i_db].z_db_s_name.clone();
            if !p.db.init_busy && crate::schema::sqlite3_find_table(p, &z_name, Some(&zdb)).nn() {
                p.error_msgf("there is already a table named %s", &pf![z_name]);
                return;
            }
        }
    } else {
        let n = p.tab(tab).p_index.len() + 1;
        // Automatic index names generated from within sqlite3_declare_vtab() or a rename must
        // be distinct from normal automatic index names: "if( IN_SPECIAL_PARSE ) zName[7]++;"
        // turns "sqlite_autoindex..." into "sqlite_butoindex...".
        let prefix = if p.e_parse_mode != PARSE_MODE_NORMAL as u8 { "sqlite_butoindex" } else { "sqlite_autoindex" };
        let z_t = p.tab(tab).z_name.clone();
        // build.c:4255: sqlite3MPrintf(db, "sqlite_autoindex_%s_%d", pTab->zName, n) ("butoindex" in a special parse)
        z_name = p.mprintf_s(if prefix == "sqlite_butoindex" { "sqlite_butoindex_%s_%d" } else { "sqlite_autoindex_%s_%d" }, &pf![z_t, n]);
    }

    // Check that no index of this name exists already (trunk e628951, build.c:4259: moved out
    // of the `pName` branch so an invented "sqlite_autoindex_*" name is checked too).
    if !p.in_rename_object() {
        let zdb = p.db.a_db[i_db].z_db_s_name.clone();
        if sqlite3_find_index(p, &z_name, Some(&zdb)).nn() {
            if !if_not_exist {
                p.error_msgf("index %s already exists", &pf![z_name]);
            } else if p.db.init_busy {
                p.error_msg(""); // corruptSchema() will do the error
            } else {
                crate::build::sqlite3_code_verify_schema(p, i_db as i32);
                crate::ddl::sqlite3_force_not_read_only(p);
            }
            return;
        }
    }

    // Check for authorization to create an index.
    if !p.in_rename_object() {
        use crate::auth::*;
        let z_db = p.db.a_db[i_db].z_db_s_name.clone();
        if sqlite3_auth_check(p, SQLITE_INSERT, Some(schema_table(i_db as i32)), None, Some(&z_db)) != SQLITE_OK {
            return;
        }
        let code = if i_db == 1 { SQLITE_CREATE_TEMP_INDEX } else { SQLITE_CREATE_INDEX };
        let z_tab = p.tab(tab).z_name.clone();
        if sqlite3_auth_check(p, code, Some(&z_name), Some(&z_tab), Some(&z_db)) != SQLITE_OK {
            return;
        }
    }

    // If pList==0, it means this routine was called to make a primary key out of the last
    // column added to the table under construction. So create a fake list to simulate this.
    if list.is_null() {
        let n_col = p.tab(tab).a_col.len();
        p.tabm(tab).a_col[n_col - 1].col_flags |= COLFLAG_UNIQUE as u16;
        let cname = p.tab(tab).a_col[n_col - 1].z_cn_name.clone();
        let e = sqlite3_expr_alloc_str(p, TK_ID, Some(&cname), 0);
        list = sqlite3_expr_list_append(p, ExprListId::NULL, e);
        sqlite3_expr_list_set_sort_order(p, list, sort_order, SQLITE_SO_UNDEFINED);
    } else {
        sqlite3_expr_list_check_length(p, list, "index");
        if p.n_err != 0 {
            return;
        }
    }

    // Allocate the index structure.
    let n_list = p.l(list).a.len();
    let n_extra_col = if pk.nn() { p.idx(pk).n_key_col as usize } else { 1 };
    let n_alloc = n_list + n_extra_col;
    let mut x = Index {
        z_name: z_name.clone(),
        p_table: tab,
        on_error: on_error as u8,
        uniq_not_null: on_error != OE_None,
        idx_type,
        n_key_col: n_list as u16,
        n_column: n_alloc as u16,
        ai_column: vec![0; n_alloc],
        az_coll: vec!["BINARY".to_owned(); n_alloc],
        a_coll_static: vec![true; n_alloc],
        a_sort_order: vec![0; n_alloc],
        // sqlite3AllocateIndexObject(): aiRowLogEst[] has nCol+1 entries
        ai_row_log_est: vec![0; n_alloc + 1],
        i_db: i_db as i32,
        ..Index::default()
    };
    if pi_where.nn() {
        crate::resolve::sqlite3_resolve_self_reference(p, tab, NC_PartIdx, pi_where, ExprListId::NULL);
        x.p_part_idx_where = pi_where;
    }

    // Check to see if we should honor DESC requests on index columns
    let sort_order_mask: u8 = if p.db.a_db[i_db].file_format >= 4 { 0xff } else { 0 };

    // Analyze the list of expressions that form the terms of the index and report any
    // errors. In the common case where the expression is exactly a table column, store that
    // column in aiColumn[]. For general expressions, populate pIndex->aColExpr and store
    // XN_EXPR (-2) in aiColumn[].
    //
    // TODO: Issue a warning if two or more columns of the index are identical.
    // TODO: Issue a warning if the table primary key is used as part of the index key.
    if p.in_rename_object() {
        // "pIndex->aColExpr = pList; pList = 0;"
        x.a_col_expr = list;
    }
    for i in 0..n_list {
        let le = p.l(list).a[i].p_expr;
        sqlite3_string_to_id(p, le);
        crate::resolve::sqlite3_resolve_self_reference(p, tab, NC_IdxExpr, le, ExprListId::NULL);
        if p.n_err != 0 {
            return;
        }
        let ce = sqlite3_expr_skip_collate(p, le);
        let j: i32;
        if p.e(ce).op != TK_COLUMN {
            if tab == p.p_new_table {
                p.error_msg("expressions prohibited in PRIMARY KEY and UNIQUE constraints");
                return;
            }
            if x.a_col_expr.is_null() {
                x.a_col_expr = list;
            }
            j = XN_EXPR;
            x.ai_column[i] = XN_EXPR as i16;
            x.uniq_not_null = false;
            x.b_has_expr = true;
        } else {
            let mut jj = p.e(ce).i_column as i32;
            if jj < 0 {
                jj = p.tab(tab).i_p_key as i32;
            } else {
                if p.tab(tab).a_col[jj as usize].not_null == 0 {
                    x.uniq_not_null = false;
                }
                if p.tab(tab).a_col[jj as usize].col_flags & COLFLAG_VIRTUAL as u16 != 0 {
                    x.b_has_v_col = true;
                    x.b_has_expr = true;
                }
            }
            j = jj;
            x.ai_column[i] = j as i16;
        }
        let mut z_coll: Option<String> = None;
        if p.e(le).op == TK_COLLATE {
            z_coll = p.e(le).z_token.clone();
        } else if j >= 0 {
            z_coll = sqlite3_column_coll(&p.tab(tab).a_col[j as usize]).map(|z| z.to_owned());
        }
        // if( !zColl ) zColl = sqlite3StrBINARY
        if !p.db.init_busy
            && crate::callback::sqlite3_locate_coll_seq(p, z_coll.as_deref().unwrap_or("BINARY"))
                .is_none()
        {
            return;
        }
        x.a_coll_static[i] = z_coll.is_none();
        x.az_coll[i] = z_coll.unwrap_or_else(|| "BINARY".to_owned());
        x.a_sort_order[i] = p.l(list).a[i].sort_flags & sort_order_mask;
    }

    // Append the table key to the end of the index. For WITHOUT ROWID tables (when pPk!=0)
    // this will be the declared PRIMARY KEY. For normal tables (when pPk==0) this will be the
    // rowid.
    let mut i = n_list;
    if pk.nn() {
        let (pk_n, pk_cols, pk_colls, pk_static, pk_sort) = {
            let k = p.idx(pk);
            let n = k.n_key_col as usize;
            (n, k.ai_column[..n].to_vec(), k.az_coll[..n].to_vec(), k.a_coll_static[..n].to_vec(), k.a_sort_order[..n].to_vec())
        };
        for j in 0..pk_n {
            if is_dup_column(&x, x.n_key_col as usize, pk_cols[j], &pk_colls[j]) {
                x.n_column -= 1;
            } else {
                x.ai_column[i] = pk_cols[j];
                x.az_coll[i] = pk_colls[j].clone();
                x.a_coll_static[i] = pk_static[j];
                x.a_sort_order[i] = pk_sort[j];
                i += 1;
            }
        }
    } else {
        x.ai_column[i] = XN_ROWID as i16;
        x.az_coll[i] = "BINARY".to_owned();
        x.a_coll_static[i] = true;
    }
    let ix = p.new_idx(x);
    {
        let n0 = p.tab(tab).n_row_log_est;
        let mut n = n0;
        sqlite3_default_row_est(p.idxm(ix), &mut n);
        p.tabm(tab).n_row_log_est = n;
        if n != n0 && !p.db.init_busy && tbl_name.nn() {
            // C's live table object is changed by the prepare of CREATE INDEX (also under
            // EXPLAIN): its row estimate stays raised until the statistics are read again
            let t = p.tab(tab);
            p.db.host.note_rowest_clamped(t.i_db as usize, &t.z_name);
        }
    }
    if p.p_new_table.is_null() {
        estimate_index_width(p, ix);
    }

    // If this index contains every column of its table, then mark it as a covering index
    recompute_columns_not_indexed(p, ix);
    if tbl_name.nn() && p.idx(ix).n_column as usize >= p.tab(tab).a_col.len() {
        let mut cov = true;
        for j in 0..p.tab(tab).a_col.len() {
            if j as i32 == p.tab(tab).i_p_key as i32 {
                continue;
            }
            if sqlite3_table_column_to_index(p.idx(ix), j as i32) >= 0 {
                continue;
            }
            cov = false;
            break;
        }
        p.idxm(ix).is_covering = cov;
    }

    if tab == p.p_new_table {
        // This routine has been called to create an automatic index as a result of a PRIMARY
        // KEY or UNIQUE clause on a column definition, or a UNIQUE or PRIMARY KEY constraint
        // defined as part of a CREATE TABLE statement. Since the table has just been created,
        // it contains no data and the index initialization step can be skipped.
        //
        // If there are different collating sequences or if the columns of the constraint
        // occur in different orders, then the constraints are considered distinct and both
        // result in separate indices.
        for other in p.tab(tab).p_index.clone() {
            let (a, b) = (p.idx(other), p.idx(ix));
            if a.n_key_col != b.n_key_col {
                continue;
            }
            let n = a.n_key_col as usize;
            let mut k = 0;
            while k < n {
                if a.ai_column[k] != b.ai_column[k] {
                    break;
                }
                if !a.az_coll[k].eq_ignore_ascii_case(&b.az_coll[k]) {
                    break;
                }
                k += 1;
            }
            if k == n {
                let (ae, be) = (a.on_error as i32, b.on_error as i32);
                if ae != be {
                    // This constraint creates the same index as a previous constraint
                    // specified somewhere in the CREATE TABLE statement. However the ON
                    // CONFLICT clauses are different. If both this constraint and the
                    // previous equivalent constraint have explicit ON CONFLICT clauses this
                    // is an error. Otherwise, use the explicitly specified behavior for the
                    // index.
                    if !(ae == OE_Default || be == OE_Default) {
                        p.error_msg("conflicting ON CONFLICT clauses specified");
                    }
                    if ae == OE_Default {
                        p.idxm(other).on_error = be as u8;
                    }
                }
                if idx_type == SQLITE_IDXTYPE_PRIMARYKEY as u8 {
                    p.idxm(other).idx_type = idx_type;
                }
                if p.in_rename_object() {
                    // "pIndex->pNext = pParse->pNewIndex; pParse->pNewIndex = pIndex;": the
                    // rename functions walk this index too
                    p.p_new_index.push(ix);
                }
                // (otherwise the new Index object is dropped)
                reorder_replace_indexes(p, tab);
                return;
            }
        }
    }

    // Link the new Index structure to its table and to the other in-memory database
    // structures. (Not in a rename: "if( !IN_RENAME_OBJECT ){ ... }")
    if p.in_rename_object() {
    } else if p.db.init_busy {
        if tbl_name.nn() {
            p.idxm(ix).tnum = p.init_new_tnum;
            // (sqlite3IndexHasDuplicateRootPage: the core opened the file; a corrupt schema
            // is not the generator's to detect)
        }
        let key = z_name.to_ascii_lowercase();
        // hash.c:266, build.c:4588 (trunk 195a22d): enforce SQLITE_TESTCTRL_MXHASH on idxHash.
        if !p.a_schema[i_db].idx_hash.contains_key(&key)
            && p.a_schema[i_db].idx_hash.len() >= sqliters_types::mx_hash() as usize
        {
            p.oom_fault();
            return;
        }
        p.a_schema[i_db].idx_hash.insert(key, ix);
    } else if p.tab(tab).has_rowid() || tbl_name.nn() {
        // If this is the initial CREATE INDEX statement (or CREATE TABLE if the index is an
        // implied index for a UNIQUE or PRIMARY KEY constraint) then emit code to insert new
        // index into the schema table and to fill the index with data.
        if !p.in_declare_vtab() {
            crate::ddl::create_index_code(
                p,
                ix,
                i_db as i32,
                tbl_name.nn(),
                &name,
                _start,
                on_error,
            );
        }
    }
    if p.db.init_busy || tbl_name.is_null() {
        p.tabm(tab).p_index.insert(0, ix);
    } else if p.in_rename_object() {
        // "pParse->pNewIndex = pIndex;"
        p.p_new_index.push(ix);
    }
    reorder_replace_indexes(p, tab);
}

/// The clean-up of `sqlite3CreateIndex()` (`exit_create_index:`): ensure all REPLACE indexes
/// on pTab are at the end of the pIndex list. The list was already ordered when this routine
/// was entered, so at this point at most a single index (the newly added index) will be out
/// of order. So we have to reorder at most one index.
fn reorder_replace_indexes(p: &mut Parse, tab: TableId) {
    let mut list = p.tab(tab).p_index.clone();
    let mut i = 0;
    while i < list.len() {
        if p.idx(list[i]).on_error != OE_Replace as u8 {
            i += 1;
            continue;
        }
        while i + 1 < list.len() && p.idx(list[i + 1]).on_error != OE_Replace as u8 {
            list.swap(i, i + 1);
            i += 1;
        }
        break;
    }
    p.tabm(tab).p_index = list;
}

// ---------------------------------------------------------------------------------------------
// attach.c: sqlite3FixSelect
// ---------------------------------------------------------------------------------------------

/// `fixExprCb(p, pExpr)` (walker callback of sqlite3FixSelect; `b1` is DbFixer.bTemp).
pub(crate) fn fix_expr_cb(p: &mut Parse, w: &mut Walker, e: ExprId) -> i32 {
    if !w.b1 {
        p.em(e).flags |= EP_FromDDL;
    }
    if p.e(e).op == TK_VARIABLE {
        if p.db.init_busy {
            // db->init.busy: a bound parameter of a schema object reads as NULL
            p.em(e).op = TK_NULL;
        } else {
            let msg = pfmsg("%s cannot use variables", pf![fix_kind(w)]);
            p.error_msg(msg);
            return WRC_Abort;
        }
    }
    WRC_Continue
}

/// `DbFixer.zType` of a fixer walker (`i2`: 0 view, 1 trigger, 2 index)
pub(crate) fn fix_kind(w: &Walker) -> &'static str {
    match w.i2 {
        1 => "trigger",
        2 => "index",
        _ => "view",
    }
}

/// `fixSelectCb(p, pSelect)` (`n` is the database of the schema object, `b1` is
/// DbFixer.bTemp): every table reference of a non-TEMP view is tied to the database of the
/// view.
pub(crate) fn fix_select_cb(p: &mut Parse, w: &mut Walker, sel: SelectId) -> i32 {
    let src = p.s(sel).p_src;
    if src.is_null() {
        return WRC_Continue;
    }
    for i in 0..p.src(src).a.len() {
        if !w.b1 && !p.src(src).a[i].is_subquery {
            if !p.src(src).a[i].fixed_schema
                && let Some(zdb) = p.src(src).a[i].z_database.clone()
            {
                let i_db2 = p.db.a_db.iter().position(|d| d.z_db_s_name.eq_ignore_ascii_case(&zdb)).map_or(-1, |x| x as i32);
                if w.n != i_db2 {
                    let kind = fix_kind(w);
                    let name = if p.db.init_busy {
                        p.init_az[1].clone()
                    } else {
                        p.fix_name.clone()
                    };
                    let msg = pfmsg("%s %s cannot reference objects in database %s", pf![kind, name, zdb]);
                    if p.db.init_busy {
                        p.error_msg(msg);
                    } else {
                        let t = p.fix_name_tok;
                        p.error_msg_tok(msg, &t);
                    }
                    return WRC_Abort;
                }
                let it = &mut p.srcm(src).a[i];
                it.z_database = None;
                it.not_cte = true;
                it.had_schema = true;
            }
            let it = &mut p.srcm(src).a[i];
            it.i_fixed_db = w.n;
            it.from_ddl = true;
            it.fixed_schema = true;
        }
        let (is_using, on) = (p.src(src).a[i].is_using, p.src(src).a[i].p_on);
        if !is_using && crate::walker::sqlite3_walk_expr(p, w, on) != 0 {
            return WRC_Abort;
        }
    }
    let with = p.s(sel).p_with;
    if with.nn() {
        for i in 0..p.a_with[with.ix()].a.len() {
            let s = p.a_with[with.ix()].a[i].p_select;
            if crate::walker::sqlite3_walk_select(p, w, s) != 0 {
                return WRC_Abort;
            }
        }
    }
    WRC_Continue
}

/// `sqlite3FixSelect(pFix, pSelect)` after `sqlite3FixInit(pFix, pParse, iDb, "view", pName)`.
/// Returns true on error.
fn fix_select(p: &mut Parse, sel: SelectId, i_db: i32) -> bool {
    // (xSelectCallback2 = sqlite3WalkWinDefnDummyCallback: the window definitions are walked)
    let mut w = Walker {
        x_expr_callback: Some(fix_expr_cb),
        x_select_callback: Some(fix_select_cb),
        n: i_db,
        b1: i_db == 1,
        walk_win_defn: true,
        ..Walker::default()
    };
    crate::walker::sqlite3_walk_select(p, &mut w, sel) != 0
}

// ---------------------------------------------------------------------------------------------
// prepare.c: schema loading
// ---------------------------------------------------------------------------------------------

/// The `sqlite3_errmsg(db)` that `sqlite3InitCallback()` (prepare.c:154-167) hands to
/// `corruptSchema()` when `sqlite3Prepare()` of the SQL text of the `sqlite_schema` row
/// (`ty`, `name`, `tbl_name`) fails: C's parser runs with `db->init.busy` and stops at its first
/// error, which may be `sqlite3CheckObjectName()`'s empty message (build.c:1141: the object the
/// statement names is not the one of the row, "corruptSchema() will supply the error") or the
/// syntax error. `None` if the text parses without an error.
pub fn sqlite3_init_row_error(sql: &str, ty: &str, name: &str, tbl_name: &str) -> Option<String> {
    let host = NoHost::default();
    let mut p = Parse::new(Db::new(&host), sql);
    p.a_schema.push(SchemaState::default());
    p.db.init_busy = true;
    p.init_i_db = 0;
    p.init_az = [ty.to_owned(), name.to_owned(), tbl_name.to_owned()];
    init_parse(&mut p, sql, None);
    p.init_last_err.take().map(|(_, msg, _)| msg)
}

/// Run the parser over the SQL text of one `sqlite_schema` row the way `sqlite3InitCallback()`
/// does (`sqlite3Prepare()` with `db->init.busy`, a Parse of its own in C): the schema object
/// is built in the arenas of this Parse, no code is generated, and the counters of the
/// statement being compiled are untouched. Returns false if the text does not parse.
fn init_parse(p: &mut Parse, text: &str, raw: Option<&[u8]>) -> bool {
    let (sql_aligned, sql_raw) = match raw {
        Some(b) if std::str::from_utf8(b).is_err() => (crate::align_utf8_bytes(b), Some(b.to_vec())),
        _ => (text.to_owned(), None),
    };
    let saved_sql = std::mem::replace(&mut p.z_sql, sql_aligned);
    let saved_sql_raw = std::mem::replace(&mut p.z_sql_raw, sql_raw);
    let saved_tail = p.z_tail;
    let saved_last = p.s_last_token;
    let saved_rc = p.rc;
    let saved_n_select = p.n_select;
    let saved_explain = p.explain;
    let saved_exists = p.b_has_exists;
    let saved_with = p.b_has_with;
    let saved_compound = p.has_compound;
    let saved_n_var = p.n_var;
    let saved_vlist = std::mem::take(&mut p.p_v_list);
    let saved_p_with = p.p_with;
    let saved_dump = p.tree_dump.take();
    let saved_init = p.db.init_busy;
    let saved_err = p.z_err_msg.take();
    let saved_n_err = p.n_err;
    let saved_ofs = p.err_byte_offset;
    let saved_unsupported = p.unsupported.take();
    let saved_check = p.check_schema;
    let saved_nc = p.a_nc.len();
    // (C parses the row on a Parse object of its own: the fields of the statement's Parse
    // that the schema statement sets are kept)
    let saved_name_tok = p.s_name_token;
    let saved_cname = p.cr_constraint_name;
    let saved_pk_order = p.i_pk_sort_order;
    let saved_cr = (p.cr_reg_rowid, p.cr_reg_root, p.cr_addr_cr_tab);
    let saved_fix_name = std::mem::take(&mut p.fix_name);
    let saved_fix_tok = p.fix_name_tok;
    let saved_s_arg = p.s_arg;
    let saved_new_table = p.p_new_table;
    let saved_new_trigger = p.new_trigger.take();
    let saved_new_trigger_flag = p.p_new_trigger;
    p.n_err = 0;
    p.n_select = 0;
    p.n_var = 0;
    p.explain = 0;
    p.p_with = WithId::NULL;
    p.db.init_busy = true;
    p.p_new_table = TableId::NULL;
    p.cr_constraint_name = Token::EMPTY;
    p.i_pk_sort_order = 0;
    p.init_orphan_trigger = false;
    crate::tokenize::sqlite3_run_parser(p);
    let failed = p.z_err_msg.is_some() || p.n_err != 0 || p.unsupported.is_some();
    // db->errCode and sqlite3_errmsg(db) after the sqlite3Prepare() of the row
    p.init_last_err = failed.then(|| {
        let rc = if p.rc != SQLITE_OK { p.rc } else { SQLITE_ERROR };
        let msg = p.z_err_msg.clone().unwrap_or_default();
        (rc, msg, p.unsupported.is_some())
    });
    if failed {
        // (diagnostics for the schema dump: what the row failed with)
        let msg = format!("{}: {}", p.init_az[1], p.unsupported.map(|u| u.to_owned()).or(p.z_err_msg.clone()).unwrap_or_default());
        p.init_errors.push(msg);
    }
    p.init_fail = p.unsupported.take().or(if failed { Some("schema object whose SQL text the generator could not load") } else { None });
    p.p_new_table = saved_new_table;
    p.s_name_token = saved_name_tok;
    p.cr_constraint_name = saved_cname;
    p.i_pk_sort_order = saved_pk_order;
    (p.cr_reg_rowid, p.cr_reg_root, p.cr_addr_cr_tab) = saved_cr;
    p.fix_name = saved_fix_name;
    p.fix_name_tok = saved_fix_tok;
    p.s_arg = saved_s_arg;
    p.new_trigger = saved_new_trigger;
    p.p_new_trigger = saved_new_trigger_flag;
    p.a_nc.truncate(saved_nc);
    p.z_sql = saved_sql;
    p.z_sql_raw = saved_sql_raw;
    p.z_tail = saved_tail;
    p.s_last_token = saved_last;
    p.rc = saved_rc;
    p.n_select = saved_n_select;
    p.explain = saved_explain;
    p.b_has_exists = saved_exists;
    p.b_has_with = saved_with;
    p.has_compound = saved_compound;
    p.n_var = saved_n_var;
    p.p_v_list = saved_vlist;
    p.p_with = saved_p_with;
    p.tree_dump = saved_dump;
    p.db.init_busy = saved_init;
    p.z_err_msg = saved_err;
    p.n_err = saved_n_err;
    p.err_byte_offset = saved_ofs;
    p.unsupported = saved_unsupported;
    p.check_schema = saved_check;
    !failed
}

/// The parse of `sqlite3_declare_vtab()`: `sqlite3RunParser()` over `text` with
/// `eParseMode = PARSE_MODE_DECLARE_VTAB` and `db->init.busy` cleared, on a parse object of
/// its own (here: the state of `p` that the parse touches is saved and restored). Returns the
/// table the statement built (`sParse.pNewTable`), or None if the parse failed.
pub fn declare_vtab_parse(p: &mut Parse, text: &str) -> Result<TableId, Option<(i32, String)>> {
    let saved_sql = std::mem::replace(&mut p.z_sql, text.to_owned());
    let saved_sql_raw = p.z_sql_raw.take();
    let saved_tail = p.z_tail;
    let saved_last = p.s_last_token;
    let saved_rc = p.rc;
    let saved_n_select = p.n_select;
    let saved_explain = p.explain;
    let saved_exists = p.b_has_exists;
    let saved_with = p.b_has_with;
    let saved_compound = p.has_compound;
    let saved_n_var = p.n_var;
    let saved_vlist = std::mem::take(&mut p.p_v_list);
    let saved_p_with = p.p_with;
    let saved_dump = p.tree_dump.take();
    let saved_init = p.db.init_busy;
    let saved_err = p.z_err_msg.take();
    let saved_n_err = p.n_err;
    let saved_ofs = p.err_byte_offset;
    let saved_unsupported = p.unsupported.take();
    let saved_check = p.check_schema;
    let saved_nc = p.a_nc.len();
    let saved_mode = p.e_parse_mode;
    let saved_new = p.p_new_table;
    let saved_cname = p.cr_constraint_name;
    let saved_pk_order = p.i_pk_sort_order;
    let saved_name_tok = p.s_name_token;
    let saved_nested = p.nested;
    let saved_n_query_loop = p.n_query_loop;
    let saved_s_arg = p.s_arg;
    p.n_err = 0;
    p.rc = SQLITE_OK;
    p.n_select = 0;
    p.n_var = 0;
    p.explain = 0;
    p.nested = 0;
    p.p_with = WithId::NULL;
    p.e_parse_mode = PARSE_MODE_DECLARE_VTAB as u8;
    p.db.init_busy = false;
    p.n_query_loop = 1;
    p.p_new_table = TableId::NULL;
    p.cr_constraint_name = Token::EMPTY;
    p.i_pk_sort_order = 0;
    crate::tokenize::sqlite3_run_parser(p);
    let failed = p.z_err_msg.is_some() || p.n_err != 0 || p.unsupported.is_some();
    let new = if failed {
        if p.rc == SQLITE_ERROR_MISSING_COLLSEQ
            && let Some(msg) = p.z_err_msg.clone()
        {
            Err(Some((p.rc, msg)))
        } else {
            Err(None)
        }
    } else if p.p_new_table.nn() {
        Ok(p.p_new_table)
    } else {
        Err(None)
    };
    p.p_new_table = saved_new;
    p.a_nc.truncate(saved_nc);
    p.z_sql = saved_sql;
    p.z_sql_raw = saved_sql_raw;
    p.z_tail = saved_tail;
    p.s_last_token = saved_last;
    p.rc = saved_rc;
    p.n_select = saved_n_select;
    p.explain = saved_explain;
    p.b_has_exists = saved_exists;
    p.b_has_with = saved_with;
    p.has_compound = saved_compound;
    p.n_var = saved_n_var;
    p.p_v_list = saved_vlist;
    p.p_with = saved_p_with;
    p.tree_dump = saved_dump;
    p.db.init_busy = saved_init;
    p.z_err_msg = saved_err;
    p.n_err = saved_n_err;
    p.err_byte_offset = saved_ofs;
    p.unsupported = saved_unsupported;
    p.check_schema = saved_check;
    p.e_parse_mode = saved_mode;
    p.cr_constraint_name = saved_cname;
    p.i_pk_sort_order = saved_pk_order;
    p.s_name_token = saved_name_tok;
    p.nested = saved_nested;
    p.n_query_loop = saved_n_query_loop;
    p.s_arg = saved_s_arg;
    new
}

/// `sqlite3InitCallback(pInit, argc, argv, NotUsed)`: this is the callback routine for the
/// code that initializes the database. See sqlite3Init() below for additional information.
/// This routine is also called from the OP_ParseSchema opcode of the VDBE.
///
/// Each callback contains the following information:
///
///     argv[0] = type of object: "table", "index", "trigger", or "view".
///     argv[1] = name of thing being created
///     argv[2] = associated table if an index or trigger
///     argv[3] = root page number for table or index. 0 for trigger or view.
///     argv[4] = SQL text for the CREATE statement.
fn sqlite3_init_callback(p: &mut Parse, i_db: usize, row: &SchemaRow) {
    // "if( argv[3]==0 ){ corruptSchema(pData, argv, 0); }" (prepare.c:114)
    if row.root_null {
        if p.init_check.is_some() {
            corrupt_schema(p, row, None);
        } else {
            if p.init_load_err.is_none() {
                let saved = p.init_check.replace(InitCheck { m_init_flags: 0, mx_page: 0, rc: SQLITE_OK, err: None });
                corrupt_schema(p, row, None);
                let ck = p.init_check.take().expect("set above");
                p.init_check = saved;
                p.init_load_err = Some((ck.rc, ck.err));
            }
            p.a_schema[i_db].bad.insert(row.name.to_ascii_lowercase(), "schema row without a root page");
        }
        return;
    }
    let is_create = row.sql.as_deref().is_some_and(|s| {
        let b = s.as_bytes();
        b.len() >= 2 && b[0].eq_ignore_ascii_case(&b'c') && b[1].eq_ignore_ascii_case(&b'r')
    });
    if is_create {
        let sql = row.sql.clone().unwrap_or_default();
        // prepare.c:135-145 (trunk 5291906, 8a88ac7): on a read-only database, skip only
        // triggers whose SQL begins with "CREATE TRIGGER "; anything else falls through so
        // corrupt sqlite_schema entries are detected.
        if row.ty.eq_ignore_ascii_case("trigger")
            && sql.len() >= 15
            && sql.as_bytes()[..15].eq_ignore_ascii_case(b"CREATE TRIGGER ")
            && p.db.a_db.get(i_db).is_some_and(|d| d.has_bt && d.read_only)
        {
            return;
        }
        // The parts of C's parser that are not ported yet: a trigger is only noted on its
        // table.
        if row.ty.eq_ignore_ascii_case("trigger") {
            p.a_schema[i_db].n_trigger_rows += 1;
        }
        // Call the parser to process a CREATE TABLE, INDEX or VIEW. But because
        // db->init.busy is set to 1, no VDBE code is generated or executed. All the parser
        // does is build the internal data structures that describe the table, index, or view.
        p.init_i_db = i_db;
        p.init_new_tnum = row.rootpage;
        p.init_az = [row.ty.clone(), row.name.clone(), row.tbl_name.clone()];
        let imposter = if row.ty.eq_ignore_ascii_case("table") { p.db.host.table_imposter(i_db, &row.name) } else { 0 };
        p.init_imposter = imposter != 0;
        p.init_imposter_readonly = imposter >= 2;
        if p.init_check.is_some() {
            // "if( sqlite3GetUInt32(argv[3], &db->init.newTnum)==0 || (db->init.newTnum >
            // pData->mxPage && pData->mxPage>0) ){ if( sqlite3Config.bExtraSchemaChecks ){
            // corruptSchema(pData, argv, "invalid rootpage"); } }"
            let mx = p.init_check.as_ref().map_or(0, |c| c.mx_page);
            if mx > 0 && row.rootpage > mx && extra_schema_checks() {
                corrupt_schema(p, row, Some("invalid rootpage"));
            }
        }
        else if row.root_invalid && extra_schema_checks() && p.init_load_err.is_none() {
            // prepare.c:135-141: "if( sqlite3GetUInt32(argv[3], &db->init.newTnum)==0 || ... ){
            // if( sqlite3Config.bExtraSchemaChecks ){ corruptSchema(pData, azObj, "invalid rootpage"); } }"
            let saved = p.init_check.replace(InitCheck { m_init_flags: 0, mx_page: 0, rc: SQLITE_OK, err: None });
            corrupt_schema(p, row, Some("invalid rootpage"));
            let ck = p.init_check.take().expect("set above");
            p.init_check = saved;
            p.init_load_err = Some((ck.rc, ck.err));
        }
        let parsed = init_parse(p, &sql, row.sql_raw.as_deref());
        p.init_imposter = false;
        p.init_imposter_readonly = false;
        if p.init_check.is_some() {
            if let Some((rc, msg, unsupported)) = p.init_last_err.take()
                && !unsupported
            {
                // "if( db->init.orphanTrigger ){ assert( iDb==1 ); }else{ if( rc >
                // pData->rc ) pData->rc = rc; ... corruptSchema(pData, argv,
                // sqlite3_errmsg(db)); }"
                if !p.init_orphan_trigger {
                    let ck = p.init_check.as_mut().expect("checking load");
                    if rc > ck.rc {
                        ck.rc = rc;
                    }
                    if rc == crate::sqliteint::SQLITE_NOMEM {
                        ck.err = Some("out of memory".to_owned());
                    } else if rc != SQLITE_INTERRUPT && (rc & 0xff) != 6 /* SQLITE_LOCKED */ {
                        corrupt_schema(p, row, Some(&msg));
                    }
                }
            }
            p.init_i_db = p.db.init_i_db; // prepare.c:157 saved_iDb
            return;
        }
        // (an error of C's own - sqlite3_prepare of the row failed in C too, e.g. a generated
        // column sqlite3EndTable() could not resolve: the object C put into the schema
        // stays, the load itself was accepted, PRAGMA writable_schema / SQLITE_NoSchemaError)
        let last_err = p.init_last_err.take();
        let c_error = matches!(last_err, Some((_, _, false)));
        // prepare.c:151-158: "if( rc!=SQLITE_OK ){ if( db->init.orphanTrigger ){ assert( iDb==1 );
        // }else{ if( rc > pData->rc ) pData->rc = rc; if( rc==SQLITE_NOMEM ){ sqlite3OomFault(db);
        // }else if( rc!=SQLITE_INTERRUPT && (rc&0xFF)!=SQLITE_LOCKED ){ corruptSchema(pData, argv,
        // sqlite3_errmsg(db)); } } }": the first message is kept, the load fails with it
        // (sqlite3InitOne, prepare.c:432-445) unless SQLITE_NoSchemaError is set
        if let Some((rc, msg, false)) = last_err
            && !p.init_orphan_trigger
            && p.init_load_err.is_none()
        {
            if rc == crate::sqliteint::SQLITE_NOMEM {
                p.init_load_err = Some((rc, Some("out of memory".to_owned())));
            } else if rc != SQLITE_INTERRUPT && (rc & 0xff) != 6 /* SQLITE_LOCKED */ {
                let saved = p.init_check.replace(InitCheck { m_init_flags: 0, mx_page: 0, rc: SQLITE_OK, err: None });
                corrupt_schema(p, row, Some(&msg));
                let ck = p.init_check.take().expect("set above");
                p.init_check = saved;
                p.init_load_err = Some((ck.rc.max(rc), ck.err));
            }
        }
        if !parsed && !c_error {
            // C loaded this row without error (the core runs on the same file): what failed
            // is a construct that is not ported. Statements that use the object, or the
            // table of the index, are reported as unsupported.
            let why = p.init_fail.take().unwrap_or("schema object whose SQL text the generator could not load");
            if row.ty.eq_ignore_ascii_case("trigger") {
                // A trigger only matters to the statements that fire it (sqlite3TriggersExist)
                p.a_schema[i_db].bad_trig.insert(row.tbl_name.to_ascii_lowercase(), why);
            } else {
                p.a_schema[i_db].bad.insert(row.name.to_ascii_lowercase(), why);
                p.a_schema[i_db].bad.insert(row.tbl_name.to_ascii_lowercase(), why);
            }
        }
        p.init_i_db = p.db.init_i_db; // prepare.c:157 saved_iDb
    } else if row.name_null || row.sql.as_deref().is_some_and(|s| !s.is_empty()) {
        // "argv[1]==0 || (argv[4]!=0 && argv[4][0]!=0)": corruptSchema(pData, argv, 0) (prepare.c:172)
        if p.init_check.is_some() {
            corrupt_schema(p, row, None);
            return;
        }
        if p.init_load_err.is_none() {
            let saved = p.init_check.replace(InitCheck { m_init_flags: 0, mx_page: 0, rc: SQLITE_OK, err: None });
            corrupt_schema(p, row, None);
            let ck = p.init_check.take().expect("set above");
            p.init_check = saved;
            p.init_load_err = Some((ck.rc, ck.err));
        }
        p.a_schema[i_db].bad.insert(row.name.to_ascii_lowercase(), "schema row that is not a CREATE statement");
    } else {
        // If the SQL column is blank it means this is an index that was created to be the
        // PRIMARY KEY or to fulfill a UNIQUE constraint for a CREATE TABLE. The index should
        // have already been created when we processed the CREATE TABLE. All we have to do
        // here is record the root page number for that index.
        let zdb = p.db.a_db[i_db].z_db_s_name.clone();
        let ix = sqlite3_find_index(p, &row.name, Some(&zdb));
        if p.init_check.is_some() {
            let mx = p.init_check.as_ref().map_or(0, |c| c.mx_page);
            if ix.is_null() {
                corrupt_schema(p, row, Some("orphan index"));
            } else if row.rootpage < 2 || (mx > 0 && row.rootpage > mx) {
                if extra_schema_checks() {
                    corrupt_schema(p, row, Some("invalid rootpage"));
                } else {
                    p.idxm(ix).tnum = row.rootpage;
                }
            } else {
                p.idxm(ix).tnum = row.rootpage;
            }
            return;
        }
        if ix.is_null() || row.rootpage < 2 {
            p.a_schema[i_db].bad.insert(row.tbl_name.to_ascii_lowercase(), "automatic index row without its index");
        } else {
            p.idxm(ix).tnum = row.rootpage;
        }
    }
}

/// `sqlite3InitOne(db, iDb, pzErrMsg, mFlags)`: attempt to read the database schema and
/// initialize internal data structures for a single database file. The index of the database
/// file is given by iDb. iDb==0 is used for the main database. iDb==1 should never be used.
/// iDb>=2 is used for auxiliary databases.
/// `sqlite3InitCallback()`: more tables, indexes and triggers in the schema than
/// SQLITE_LIMIT_SCHEMA stops the load with "too many schema objects".
fn too_many_schema_objects(p: &mut Parse, i_db: usize, rc: i32) -> bool {
    if p.init_check.is_none() && p.db.a_db.get(i_db).is_some_and(|d| d.schema_loaded) {
        return false;
    }
    let st = &p.a_schema[i_db];
    let n = st.tbl_hash.len() + st.idx_hash.len() + st.n_trigger_rows as usize;
    if n as i64 > i64::from(p.db.a_limit[crate::consts::SQLITE_LIMIT_SCHEMA as usize]) {
        if let Some(ck) = p.init_check.as_mut() {
            // "if( pData->pzErrMsg[0]==0 ){ ... *pData->pzErrMsg = sqlite3MPrintf(db, "too
            // many schema objects"); pData->rc = SQLITE_ERROR; return 1; }"
            if ck.err.is_none() {
                ck.err = Some("too many schema objects".to_owned());
                ck.rc = crate::sqliteint::SQLITE_ERROR;
            }
            return true;
        }
        if p.z_err_msg.is_none() {
            p.error_msg("too many schema objects");
            p.rc = rc;
        }
        return true;
    }
    false
}

fn sqlite3_init_one(p: &mut Parse, i_db: usize) {
    init_one(p, i_db);
    // (the schema objects end here: SchemaCache)
    p.note_schema_arena_end();
}

fn init_one(p: &mut Parse, i_db: usize) {
    // (which schema of the database this load makes, SchemaCache)
    if p.a_schema.len() <= i_db {
        p.a_schema.resize_with(i_db + 1, SchemaState::default);
    }
    p.a_schema[i_db].at = p.db.host.schema_log_position(i_db);
    // Construct the in-memory representation schema tables (sqlite_schema or
    // sqlite_temp_schema) by invoking the parser directly. The appropriate table definition
    // is created by the parser.
    let schema_tab = if i_db == 1 { "sqlite_temp_master" } else { "sqlite_master" };
    let row0 = SchemaRow {
        ty: "table".to_owned(),
        name: schema_tab.to_owned(),
        tbl_name: schema_tab.to_owned(),
        rootpage: 1,
        sql: Some("CREATE TABLE x(type text,name text,tbl_name text,rootpage int,sql text)".to_owned()), ..Default::default() };
    p.init_load_err = None;
    sqlite3_init_callback(p, i_db, &row0);
    if let Some((rc, err)) = p.init_load_err.take() {
        p.a_schema[i_db] = SchemaState::default();
        p.z_err_msg = err;
        p.rc = rc;
        p.n_err += 1;
        p.init_read_err = true;
        return;
    }
    if too_many_schema_objects(p, i_db, crate::sqliteint::SQLITE_ERROR) {
        return;
    }

    // Create a cursor to hold the database open: if( pDb->pBt==0 ){ DbSetProperty(db, 1,
    // DB_SchemaLoaded); return } — the temp database before it is opened.
    if !p.db.a_db[i_db].has_bt {
        p.a_schema[i_db].loaded = true;
        return;
    }

    // Read the schema information out of the schema tables:
    // "SELECT*FROM\"%w\".%s ORDER BY rowid"
    let host = p.db.host;
    // C parsed each schema row when the connection loaded it (or when OP_ParseSchema added
    // it), with the SQLITE_TrustedSchema setting of that moment; the statement being prepared
    // may run with a different one. A row is only in the schema if its parse succeeded, so
    // the reload here applies the setting under which that parse cannot fail on an unsafe
    // function: EP_FromDDL is still set, and sqlite3ExprFunctionUsable() checks the
    // statement's own setting when the expression is coded.
    let saved_flags = p.db.flags;
    // (a checking load parses the rows as C does, with the connection's own setting)
    let rows = match p.init_rows.take() {
        Some(rows) => rows,
        None => {
            p.db.flags |= SQLITE_TrustedSchema;
            match host.schema_rows(i_db) {
                Ok(rows) => rows,
                Err(e) => {
                    // prepare.c:392-410: "rc = sqlite3_exec(...)": a failing read is the load's
                    // result ("if( rc ){ ... sqlite3ResetOneSchema(db, iDb) }"): the schema stays
                    // unloaded, the prepare fails with `rc` and no zErrMsg
                    p.db.flags = saved_flags;
                    p.a_schema[i_db] = SchemaState::default();
                    p.z_err_msg = Some(e.message);
                    p.rc = e.code;
                    p.n_err += 1;
                    p.init_read_err = true;
                    return;
                }
            }
        }
    };
    // prepare.c:322-330 "sqlite3BtreeGetMeta(pDb->pBt, BTREE_SCHEMA_VERSION, ...)", 428
    // "pDb->pSchema->schema_cookie = meta[BTREE_SCHEMA_VERSION-1]": the cookie of the file the
    // rows were read from is the loaded schema's
    // (only a load C makes: a prepare against a schema that is already loaded reads no meta
    // and keeps the in-memory cookie, which may be ahead of the file after a failed statement)
    if p.db.schema_not_loaded
        && let Some(cookie) = host.load_schema_cookie(i_db)
    {
        p.db.a_db[i_db].schema_cookie = cookie;
    }
    // prepare.c:339-342 "pDb->pSchema->file_format = (u8)meta[BTREE_FILE_FORMAT-1]; if( file_format==0 )
    // file_format = 1": the index sort orders of the rows below depend on it (build.c, sortOrderMask)
    if let Some(format) = host.load_file_format(i_db) {
        p.db.a_db[i_db].file_format = format.max(1);
    }
    if i_db == 0 && !p.db.encoding_fixed
        && let Some(enc) = host.load_text_encoding(0)
    {
        p.db.enc = enc;
    }
    // prepare.c:336-344: "If opening an attached database, the encoding much match ENC(db)"; the
    // main database once DBFLAG_EncodingFixed is set is one too
    if (i_db != 0 || p.db.encoding_fixed)
        && let Some(enc) = host.file_text_encoding(i_db)
        && enc != p.db.enc
    {
        // initone_error_out: the schema of the database is reset, the prepare fails
        p.db.flags = saved_flags;
        p.a_schema[i_db] = SchemaState::default();
        p.z_err_msg = Some("attached databases must use the same text encoding as main database".to_owned());
        p.rc = SQLITE_ERROR;
        p.n_err += 1;
        p.init_read_err = true;
        return;
    }
    p.init_load_err = None;
    for row in rows {
        // "db->mDbFlags |= DBFLAG_EncodingFixed;" (prepare.c:104): the schema table's own row
        // restores the flag ("db->mDbFlags &= mask", prepare.c:268), the rows of the table do not
        p.db.host.note_init_callback();
        sqlite3_init_callback(p, i_db, &row);
        // (the callback asks sqlite3_exec() to stop: SQLITE_ABORT, 4)
        if too_many_schema_objects(p, i_db, 4) {
            p.db.flags = saved_flags;
            return;
        }
    }
    p.db.flags = saved_flags;
    // prepare.c:410 "if( rc==SQLITE_OK ) rc = initData.rc", 432-445 "if( rc==SQLITE_OK ||
    // ((db->flags&SQLITE_NoSchemaError) && rc!=SQLITE_NOMEM) ){ DB_SchemaLoaded; rc = OK }":
    // else the schema of the database is reset and the prepare fails
    if let Some((rc, err)) = p.init_load_err.take()
        && (p.db.flags & SQLITE_NoSchemaError == 0 || rc == crate::sqliteint::SQLITE_NOMEM)
    {
        p.a_schema[i_db] = SchemaState::default();
        p.z_err_msg = err;
        p.rc = rc;
        p.n_err += 1;
        p.init_read_err = true;
        return;
    }
    sqlite3_analysis_load(p, i_db);
    // `renameTestSchema()` of an ALTER TABLE after C's last statistics load: the parse of each
    // CREATE INDEX (`sqlite3CreateIndex()` in PARSE_MODE_RENAME -> `sqlite3DefaultRowEst()`)
    // raised the row estimate of its table to at least 99
    // TF_MaybeReanalyze of C's live tables (where.c sets it while planning; it lasts until C
    // loads the schema again)
    for t in host.maybe_reanalyze_tables(i_db) {
        if let Some(&tab) = p.a_schema[i_db].tbl_hash.get(&t.to_ascii_lowercase()) {
            p.tabm(tab).tab_flags |= TF_MaybeReanalyze;
        }
    }
    for t in host.rowest_clamped_tables(i_db) {
        if let Some(&tab) = p.a_schema[i_db].tbl_hash.get(&t.to_ascii_lowercase())
            && p.tab(tab).n_row_log_est < 99
        {
            p.tabm(tab).n_row_log_est = 99;
        }
    }
    if host.rowest_clamped(i_db) {
        let idxs: Vec<IndexId> = p.a_schema[i_db].idx_hash.values().copied().collect();
        for ix in idxs {
            let (tab, z) = (p.idx(ix).p_table, p.idx(ix).z_name.clone());
            if p.idx(ix).idx_type == SQLITE_IDXTYPE_APPDEF as u8
                && !(z.len() >= 7 && z.as_bytes()[..7].eq_ignore_ascii_case(b"sqlite_"))
                && p.tab(tab).n_row_log_est < 99
            {
                p.tabm(tab).n_row_log_est = 99;
            }
        }
    }
    // C's tblHash is not a fresh load when this connection created or dropped objects since:
    // replay its history for the iteration order
    if let Some((base, events)) = host.tbl_hash_log(i_db) {
        if std::env::var_os("SQLITERS_CG_HASHDBG").is_some() {
            eprintln!("tblhash {i_db}: base {base:?} events {events:?}");
        }
        // (the hash itself, with its keys and buckets: later inserts and removes act on it as
        // in C)
        let mut order: crate::trigger::CHash<TableId> = crate::trigger::CHash::default();
        order.insert(schema_tab, TableId::NULL);
        for n in &base {
            order.insert(n, TableId::NULL);
        }
        for (ins, n) in &events {
            if *ins {
                order.insert(n, TableId::NULL);
            } else {
                order.remove(n);
            }
        }
        for n in order.keys() {
            match p.a_schema[i_db].tbl_hash.get(&n.to_ascii_lowercase()) {
                Some(&t) => order.insert(&n, t),
                None => order.remove(&n),
            }
        }
        p.a_schema[i_db].tbl_order = order;
    }
    for t in std::mem::take(&mut p.a_schema[i_db].triggers) {
        if let Some(&tab) = p.a_schema[i_db].tbl_hash.get(&t) {
            p.tabm(tab).has_trigger = true;
        }
    }
    p.a_schema[i_db].loaded = true;
}

/// `sqlite3InitCallback()`, `sqlite3UnlinkAndDelete*()`, `sqlite3AnalysisLoad()` or
/// `sqlite3RootPageMoved()` of a running statement (OP_ParseSchema, OP_Drop*, OP_LoadAnalysis,
/// OP_Destroy) on the loaded schema objects of database `i_db`, which the connection keeps
/// between statements ([`crate::sqliteint::SchemaCache`]). Returns false if there are none to
/// change: C's schema of the database is not loaded, or a generator run holds the objects; the
/// next load reads the change from the schema table.
pub fn apply_schema_event(db: Db<'_>, i_db: usize, ev: crate::sqliteint::SchemaEvent) -> bool {
    let mut p = Parse::new(db, "");
    p.adopt_schema_cache();
    if !p.a_schema.get(i_db).is_some_and(|s| s.loaded) {
        return false;
    }
    apply_schema_events(&mut p, i_db, vec![ev]);
    // (the objects the change made are the schema's: they are kept)
    p.note_schema_arena_end();
    p.a_schema[i_db].at = p.db.host.schema_log_position(i_db);
    true
}

/// The changes C made to the loaded schema of database `i_db` (see
/// [`crate::sqliteint::SchemaEvent`]), applied to the objects of this run.
pub(crate) fn apply_schema_events(p: &mut Parse, i_db: usize, events: Vec<crate::sqliteint::SchemaEvent>) {
    use crate::sqliteint::SchemaEvent;
    for ev in events {
        match ev {
            SchemaEvent::Parse(rows) => {
                // (OP_ParseSchema: "db->init.busy = 1; ... sqlite3_exec(db, zSql,
                // sqlite3InitCallback, &initData, 0)")
                for row in &rows {
                    sqlite3_init_callback(p, i_db, row);
                }
                for t in std::mem::take(&mut p.a_schema[i_db].triggers) {
                    if let Some(&tab) = p.a_schema[i_db].tbl_hash.get(&t) {
                        p.tabm(tab).has_trigger = true;
                    }
                }
            }
            SchemaEvent::Unlink { opcode, name } => match opcode {
                sqliters_vdbe::opcodes::OP_DropTable => unlink_and_delete_table(p, i_db, &name),
                sqliters_vdbe::opcodes::OP_DropIndex => unlink_and_delete_index(p, i_db, &name),
                _ => unlink_and_delete_trigger(p, i_db, &name),
            },
            #[cfg(feature = "stat4")]
            SchemaEvent::LoadAnalysis(rows, stat4) => analysis_load_rows(p, i_db, &rows, &stat4),
            #[cfg(not(feature = "stat4"))]
            SchemaEvent::LoadAnalysis(rows) => analysis_load_rows(p, i_db, &rows),
            SchemaEvent::RootMoved { from, to } => root_page_moved(p, i_db, from, to),
        }
    }
}

/// `sqlite3RootPageMoved(db, iDb, iFrom, iTo)`: the tables and indexes of the schema rooted
/// at page `i_from` are rooted at `i_to` now.
fn root_page_moved(p: &mut Parse, i_db: usize, i_from: u32, i_to: u32) {
    let tabs: Vec<TableId> = p.a_schema[i_db].tbl_hash.values().copied().collect();
    for tab in tabs {
        if p.tab(tab).tnum == i_from {
            p.tabm(tab).tnum = i_to;
        }
    }
    let idxs: Vec<IndexId> = p.a_schema[i_db].idx_hash.values().copied().collect();
    for ix in idxs {
        if p.idx(ix).tnum == i_from {
            p.idxm(ix).tnum = i_to;
        }
    }
    for (_, t) in &mut p.a_schema[i_db].vtab_loaded {
        if t.tnum == i_from {
            t.tnum = i_to;
        }
    }
}

/// `sqlite3UnlinkAndDeleteTable(db, iDb, zTabName)`: the table leaves tblHash;
/// sqlite3DeleteTable() takes its indexes out of idxHash.
fn unlink_and_delete_table(p: &mut Parse, i_db: usize, z_tab_name: &str) {
    let key = z_tab_name.to_ascii_lowercase();
    let Some(tab) = p.a_schema[i_db].tbl_hash.remove(&key) else { return };
    p.a_schema[i_db].tbl_order.remove(z_tab_name);
    for ix in p.tab(tab).p_index.clone() {
        let zn = p.idx(ix).z_name.to_ascii_lowercase();
        if p.a_schema[i_db].idx_hash.get(&zn) == Some(&ix) {
            p.a_schema[i_db].idx_hash.remove(&zn);
        }
    }
    p.a_schema[i_db].bad.remove(&key);
    p.a_schema[i_db].bad_trig.remove(&key);
    p.a_schema[i_db].vtab_loaded.retain(|(t, _)| *t != tab);
}

/// `sqlite3UnlinkAndDeleteIndex(db, iDb, zIdxName)`: the index leaves idxHash and the index
/// list of its table.
fn unlink_and_delete_index(p: &mut Parse, i_db: usize, z_idx_name: &str) {
    let key = z_idx_name.to_ascii_lowercase();
    let Some(ix) = p.a_schema[i_db].idx_hash.remove(&key) else { return };
    let tab = p.idx(ix).p_table;
    if tab.nn() {
        p.tabm(tab).p_index.retain(|&i| i != ix);
    }
    p.a_schema[i_db].bad.remove(&key);
}

/// `sqlite3UnlinkAndDeleteTrigger(db, iDb, zName)`: the trigger leaves trigHash and, when it
/// is in the schema of its table, the trigger list of the table.
fn unlink_and_delete_trigger(p: &mut Parse, i_db: usize, z_name: &str) {
    let Some(id) = p.a_schema[i_db].trig_hash.find(z_name) else { return };
    p.a_schema[i_db].trig_hash.remove(z_name);
    let (same, table, tab_schema) = {
        let t = p.trig(id);
        (t.i_schema == t.i_tab_schema, t.table.to_ascii_lowercase(), t.i_tab_schema)
    };
    if same
        && let Some(&tab) = p.a_schema.get(tab_schema as usize).and_then(|s| s.tbl_hash.get(&table))
    {
        p.tabm(tab).p_trigger.retain(|&t| t != id);
    }
    p.a_schema[i_db].n_trigger_rows = p.a_schema[i_db].n_trigger_rows.saturating_sub(1);
}

/// `sqlite3AnalysisLoad(db, iDb)` on the loaded schema: "Clear any prior statistics", load
/// the rows of sqlite_stat1 (`rows`, as OP_LoadAnalysis read them), then "Set appropriate
/// defaults on all indexes not in the sqlite_stat1 table", and under STAT4 load `sqlite_stat4`.
fn analysis_load_rows(
    p: &mut Parse,
    i_db: usize,
    rows: &[(String, Option<String>, String)],
    #[cfg(feature = "stat4")] stat4: &[Stat4Row],
) {
    let tabs: Vec<TableId> = p.a_schema[i_db].tbl_hash.values().copied().collect();
    for tab in tabs {
        #[cfg(feature = "stat4")]
        {
            p.tabm(tab).tab_flags &= !(TF_HasStat1 | TF_HasStat4);
        }
        #[cfg(not(feature = "stat4"))]
        {
            p.tabm(tab).tab_flags &= !TF_HasStat1;
        }
    }
    let idxs: Vec<IndexId> = p.a_schema[i_db].idx_hash.values().copied().collect();
    for &ix in &idxs {
        let x = p.idxm(ix);
        x.has_stat1 = false;
        #[cfg(feature = "stat4")]
        {
            x.a_sample.clear();
            x.a_avg_eq.clear();
            x.n_sample_col = 0;
            x.n_row_est0 = 0;
            x.ai_row_est = None;
        }
    }
    let has_stat1 = p.a_schema[i_db].tbl_hash.get("sqlite_stat1").is_some_and(|&t| p.tab(t).is_ordinary());
    if has_stat1 {
        for (tbl, idx, stat) in rows {
            analysis_loader(p, i_db, tbl, idx.as_deref(), stat);
        }
    }
    let idxs: Vec<IndexId> = p.a_schema[i_db].idx_hash.values().copied().collect();
    for &ix in &idxs {
        if !p.idx(ix).has_stat1 {
            let tab = p.idx(ix).p_table;
            let mut n = p.tab(tab).n_row_log_est;
            sqlite3_default_row_est(p.idxm(ix), &mut n);
            p.tabm(tab).n_row_log_est = n;
        }
    }
    #[cfg(feature = "stat4")]
    {
        load_stat4_rows(p, i_db, stat4);
        for &ix in &idxs {
            p.idxm(ix).ai_row_est = None;
        }
    }
}

/// `corruptSchema(pData, azObj, zExtra)` of a checking load: the first error is kept.
fn corrupt_schema(p: &mut Parse, row: &SchemaRow, z_extra: Option<&str>) {
    let write_schema = p.db.flags & SQLITE_WriteSchema != 0;
    let Some(ck) = p.init_check.as_ref() else { return };
    if ck.err.is_some() {
        // A error message has already been generated. Do not overwrite it
        return;
    }
    let m_init_flags = i32::from(ck.m_init_flags);
    // prepare.c:39-51: sqlite3MPrintf(db, "error in %s %s after %s: %s" / "malformed database schema (%s)" / "%z - %s")
    let (err, rc) = if m_init_flags & INITFLAG_AlterMask != 0 {
        const AZ_ALTER_TYPE: [&str; 4] = ["rename", "drop column", "add column", "drop constraint"];
        let k = (m_init_flags & INITFLAG_AlterMask) as usize - 1;
        let z = p.mprintf_s("error in %s %s after %s: %s", &pf![row.ty, row.name, AZ_ALTER_TYPE[k], z_extra.unwrap_or("")]);
        (Some(z), crate::sqliteint::SQLITE_ERROR)
    } else if write_schema {
        (None, SQLITE_CORRUPT)
    } else {
        // "const char *zObj = azObj[1] ? azObj[1] : "?";"
        let z_obj = if row.name_null { "?" } else { row.name.as_str() };
        let mut z = p.vmprintf("malformed database schema (%s)", &pf![z_obj]);
        if let Some(x) = z_extra.filter(|x| !x.is_empty()) {
            z = p.vmprintf("%z - %s", &pf![z, x]);
        }
        (Some(z.map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default()), SQLITE_CORRUPT)
    };
    if let Some(ck) = p.init_check.as_mut() {
        if err.is_some() {
            ck.err = err;
        }
        ck.rc = rc;
    }
}

/// `sqlite3InitOne(db, iDb, pzErrMsg, mInitFlags)` as `OP_ParseSchema` of an ALTER TABLE runs
/// it to reload database `i_db` (P4 NULL): parse `rows`, the rows of its schema table, and
/// return C's error (rc, message) if a row fails. The other schemas come from the connection.
pub fn sqlite3_init_check(
    db: Db<'_>,
    i_db: usize,
    rows: Vec<SchemaRow>,
    m_init_flags: u16,
    mx_page: u32,
) -> Option<(i32, Option<String>)> {
    let mut p = Parse::new(db, "");
    // (the other schemas are C's loaded ones)
    p.adopt_schema_cache();
    let n_db = p.db.a_db.len();
    while p.a_schema.len() < n_db {
        p.a_schema.push(SchemaState::default());
    }
    // (the other schemas first: a TEMP trigger may name a table of the main schema)
    p.a_schema[i_db].loaded = true;
    sqlite3_init(&mut p);
    p.a_schema[i_db] = SchemaState::default();
    p.init_check = Some(InitCheck { m_init_flags, mx_page, rc: SQLITE_OK, err: None });
    p.init_rows = Some(rows);
    let saved_busy = (p.db.init_busy, p.db.init_busy_alter);
    p.db.init_busy = true;
    p.db.init_busy_alter = i32::from(m_init_flags) & INITFLAG_AlterAdd != 0;
    sqlite3_init_one(&mut p, i_db);
    (p.db.init_busy, p.db.init_busy_alter) = saved_busy;
    let ck = p.init_check.take().expect("checking load");
    let rc = ck.rc;
    // (the checked load is the whole schema of `i_db` anew: its objects are C's schema of the
    // database when it succeeded, and are kept as such; a failed load leaves none)
    if ck.rc != SQLITE_OK {
        p.schema_cache_key = None;
    }
    // "if( rc==SQLITE_OK || ((db->flags&SQLITE_NoSchemaError) && rc!=SQLITE_NOMEM) ){
    // DbSetProperty(db, iDb, DB_SchemaLoaded); rc = SQLITE_OK; }"
    if rc == SQLITE_OK || (p.db.flags & SQLITE_NoSchemaError != 0 && rc != SQLITE_NOMEM) {
        return None;
    }
    Some((rc, ck.err))
}

/// `sqlite3Init(db, pzErrMsg)`: initialize all database files - the main database file, the
/// file used to store temporary tables, and any additional database files created using
/// ATTACH statements. Return a success code. If an error occurs, write an error message into
/// *pzErrMsg.
///
/// After a database is initialized, the DB_SchemaLoaded bit is set in the flags field of the
/// Db structure. If the database file was of zero-length, then the DB_Empty flag is also
/// set.
pub fn sqlite3_init(p: &mut Parse) {
    let n_db = p.db.a_db.len();
    while p.a_schema.len() < n_db {
        p.a_schema.push(SchemaState::default());
    }
    // Do the main schema first
    if !p.a_schema[0].loaded {
        sqlite3_init_one(p, 0);
        // prepare.c:sqlite3Init "if( rc ){ return rc; }": the first failing load ends sqlite3Init()
        if p.init_read_err { return; }
    }
    // All other schemas after the main schema. The "temp" schema must be last
    for i in (1..n_db).rev() {
        if !p.a_schema[i].loaded {
            sqlite3_init_one(p, i);
            if p.init_read_err { return; }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// analyze.c: loading sqlite_stat1
// ---------------------------------------------------------------------------------------------

/// `decodeIntArray(zIntArray, nOut, aOut, aLog, pIndex)`: the first argument points to a
/// nul-terminated string containing a list of space separated integers. Read the first nOut
/// of these into the array aLog[] as LogEst values. If the list has more entries, the
/// "unordered", "sz=N" and "noskipscan" arguments are applied to the index.
///
/// Returns `(unordered, noskipscan, sz, cost_mult)` as found in the tail.
fn decode_int_array(
    z: &str,
    n_out: usize,
    a_raw: Option<&mut [u64]>,
    a_log: Option<&mut [LogEst]>,
) -> (bool, bool, Option<LogEst>, Option<LogEst>) {
    let b = z.as_bytes();
    let mut pos = 0;
    let mut i = 0;
    let mut a_raw = a_raw;
    let mut a_log = a_log;
    while pos < b.len() && i < n_out {
        let mut v: u64 = 0;
        while pos < b.len() && b[pos].is_ascii_digit() {
            v = v.wrapping_mul(10).wrapping_add((b[pos] - b'0') as u64);
            pos += 1;
        }
        if let Some(raw) = a_raw.as_deref_mut() {
            raw[i] = v;
        }
        if let Some(log) = a_log.as_deref_mut() {
            log[i] = sqlite3_log_est(v);
        }
        i += 1;
        if pos < b.len() && b[pos] == b' ' {
            pos += 1;
        }
    }
    let (mut unordered, mut noskip, mut sz) = (false, false, None);
    #[cfg_attr(not(feature = "costmult"), allow(unused_mut))]
    let mut cost_mult: Option<LogEst> = None;
    while pos < b.len() {
        let rest = &z[pos..];
        if sqlite3_strglob_prefix(rest, "unordered") {
            unordered = true;
        } else if rest.len() >= 3 && rest.as_bytes()[..3].eq_ignore_ascii_case(b"sz=") && rest.as_bytes().get(3).is_some_and(|c| c.is_ascii_digit()) {
            let mut v: i64 = 0;
            for &c in &rest.as_bytes()[3..] {
                if !c.is_ascii_digit() {
                    break;
                }
                v = v.saturating_mul(10).saturating_add((c - b'0') as i64);
            }
            // sqlite3Atoi(z+3): a 32-bit integer; if( sz<2 ) sz = 2
            let mut v = if v > i32::MAX as i64 { 0 } else { v };
            if v < 2 {
                v = 2;
            }
            sz = Some(sqlite3_log_est(v as u64));
        } else if sqlite3_strglob_prefix(rest, "noskipscan") {
            noskip = true;
        } else if cfg!(feature = "costmult")
            && rest.len() >= 10
            && rest.as_bytes()[..9] == *b"costmult="
            && rest.as_bytes()[9].is_ascii_digit()
        {
            // analyze.c:1571-1574: sqlite3_strglob("costmult=[0-9]*", z)==0
            let mut v: i64 = 0;
            for &c in &rest.as_bytes()[9..] {
                if !c.is_ascii_digit() {
                    break;
                }
                v = v.saturating_mul(10).saturating_add((c - b'0') as i64);
            }
            let v = if v > i32::MAX as i64 { 0 } else { v };
            cost_mult = Some(sqlite3_log_est(v as u64));
        }
        while pos < b.len() && b[pos] != b' ' {
            pos += 1;
        }
        while pos < b.len() && b[pos] == b' ' {
            pos += 1;
        }
    }
    (unordered, noskip, sz, cost_mult)
}

/// `sqlite3_strglob("<word>*", z)==0`: z starts with the word (case sensitive, as GLOB).
fn sqlite3_strglob_prefix(z: &str, word: &str) -> bool {
    z.as_bytes().starts_with(word.as_bytes())
}

/// `analysisLoader(pData, argc, argv, NotUsed)`: this callback is invoked once for each index
/// when reading the sqlite_stat1 table.
///
///     argv[0] = name of the table
///     argv[1] = name of the index (might be NULL)
///     argv[2] = results of analysis - on integer for each column
///
/// Entries for which argv[1]==NULL simply record the number of rows in the table.
fn analysis_loader(p: &mut Parse, i_db: usize, tbl: &str, idx: Option<&str>, stat: &str) {
    let zdb = p.db.a_db[i_db].z_db_s_name.clone();
    let tab = sqlite3_find_table(p, tbl, Some(&zdb));
    if tab.is_null() {
        return;
    }
    let ix = match idx {
        None => IndexId::NULL,
        Some(i) if tbl.eq_ignore_ascii_case(i) => sqlite3_primary_key_index(p, tab),
        Some(i) => sqlite3_find_index(p, i, Some(&zdb)),
    };
    if ix.nn() {
        let n_col = p.idx(ix).n_key_col as usize + 1;
        let mut a = std::mem::take(&mut p.idxm(ix).ai_row_log_est);
        if a.len() < n_col {
            a.resize(n_col, 0);
        }
        // pIndex->bUnordered = 0; pIndex->noSkipScan = 0 (decodeIntArray)
        #[cfg(feature = "stat4")]
        let (un, ns, sz, cost_mult) = {
            let mut raw = p.idxm(ix).ai_row_est.take().unwrap_or_else(|| vec![0; n_col]);
            if raw.len() < n_col {
                raw.resize(n_col, 0);
            }
            let r = decode_int_array(stat, n_col, Some(&mut raw), Some(&mut a));
            p.idxm(ix).ai_row_est = Some(raw);
            r
        };
        #[cfg(not(feature = "stat4"))]
        let (un, ns, sz, cost_mult) = decode_int_array(stat, n_col, None, Some(&mut a));
        let x = p.idxm(ix);
        x.ai_row_log_est = a;
        x.b_unordered = un;
        x.no_skip_scan = ns;
        if let Some(s) = sz {
            x.sz_idx_row = s;
        }
        x.has_stat1 = true;
        #[cfg(feature = "costmult")]
        if let Some(cm) = cost_mult {
            p.tabm(tab).cost_mult = cm;
        }
        #[cfg(not(feature = "costmult"))]
        let _ = cost_mult;
        if p.idx(ix).p_part_idx_where.is_null() {
            let n = p.idx(ix).ai_row_log_est[0];
            let t = p.tabm(tab);
            t.n_row_log_est = n;
            t.tab_flags |= TF_HasStat1;
        }
    } else {
        // fakeIdx.szIdxRow = pTable->szTabRow; decodeIntArray(z, 1, 0, &pTable->nRowLogEst,
        // &fakeIdx); pTable->szTabRow = fakeIdx.szIdxRow
        let mut a = [p.tab(tab).n_row_log_est];
        let (_, _, sz, cost_mult) = decode_int_array(stat, 1, None, Some(&mut a));
        let t = p.tabm(tab);
        t.n_row_log_est = a[0];
        if let Some(s) = sz {
            t.sz_tab_row = s;
        }
        #[cfg(feature = "costmult")]
        if let Some(cm) = cost_mult {
            t.cost_mult = cm;
        }
        #[cfg(not(feature = "costmult"))]
        let _ = cost_mult;
        t.tab_flags |= TF_HasStat1;
    }
}

/// `initAvgEq(pIdx)` (`analyze.c:1683-1737`): populate `pIdx->aAvgEq[]` and `nRowEst0` from
/// `aSample[]` (and temporary `aiRowEst[]` when available).
#[cfg(feature = "stat4")]
fn init_avg_eq(p: &mut Parse, ix: IndexId) {
    let x = p.idxm(ix);
    if x.a_sample.is_empty() {
        return;
    }
    let n_sample_total = x.a_sample.len();
    let n_sample_col = x.n_sample_col;
    let n_key_col = x.n_key_col as usize;
    if x.a_avg_eq.len() < n_sample_col {
        x.a_avg_eq.resize(n_sample_col, 0);
    }
    let mut n_col = 1usize;
    if n_sample_col > 1 {
        n_col = n_sample_col - 1;
        x.a_avg_eq[n_col] = 1;
    }
    for i_col in 0..n_col {
        let mut n_sample = n_sample_total;
        let mut sum_eq: u64 = 0;
        let mut avg_eq: u64 = 0;
        let mut n_sum100: i64 = 0;
        let (n_row, n_dist100): (u64, i64) = match x.ai_row_est.as_deref() {
            Some(est) if i_col < n_key_col && est.get(i_col + 1).copied().unwrap_or(0) != 0 => {
                let r = est[0];
                (r, 100i64.wrapping_mul(r as i64) / (est[i_col + 1] as i64))
            }
            _ => {
                n_sample -= 1;
                let p_final = &x.a_sample[n_sample_total - 1];
                (p_final.an_lt[i_col], 100i64.wrapping_mul(p_final.an_dlt[i_col] as i64))
            }
        };
        x.n_row_est0 = n_row;

        for i in 0..n_sample {
            if i == n_sample_total - 1
                || x.a_sample[i].an_dlt[i_col] != x.a_sample[i + 1].an_dlt[i_col]
            {
                sum_eq = sum_eq.wrapping_add(x.a_sample[i].an_eq[i_col]);
                n_sum100 += 100;
            }
        }
        if n_dist100 > n_sum100 && sum_eq < n_row {
            avg_eq = (100i64.wrapping_mul((n_row - sum_eq) as i64) / (n_dist100 - n_sum100)) as u64;
        }
        if avg_eq == 0 {
            avg_eq = 1;
        }
        x.a_avg_eq[i_col] = avg_eq;
    }
}

/// `findIndexOrPrimaryKey(db, zName, zDb)` (`analyze.c:1743-1752`).
#[cfg(feature = "stat4")]
fn find_index_or_primary_key(p: &mut Parse, z_name: &str, z_db: &str) -> IndexId {
    let ix = sqlite3_find_index(p, z_name, Some(z_db));
    if ix.nn() {
        return ix;
    }
    let tab = sqlite3_find_table(p, z_name, Some(z_db));
    if tab.nn() && !p.tab(tab).has_rowid() {
        return sqlite3_primary_key_index(p, tab);
    }
    IndexId::NULL
}

/// `loadStat4` / `loadStatTbl` (`analyze.c:1756-1906`): load `sqlite_stat4` samples into
/// `Index.a_sample[]` and compute `a_avg_eq[]` and `TF_HasStat4`.
#[cfg(feature = "stat4")]
fn load_stat4_rows(p: &mut Parse, i_db: usize, rows: &[Stat4Row]) {
    if !p.db.optimization_enabled(SQLITE_Stat4) {
        return;
    }
    let has_stat4 = p.a_schema[i_db]
        .tbl_hash
        .get("sqlite_stat4")
        .is_some_and(|&t| p.tab(t).is_ordinary());
    if !has_stat4 || rows.is_empty() {
        return;
    }
    let z_db = p.db.a_db[i_db].z_db_s_name.clone();

    // Pass 1: SELECT idx, count(*) FROM %Q.sqlite_stat4 GROUP BY idx COLLATE nocase
    let mut counts: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
    for (idx_name, _, _, _, _) in rows {
        *counts.entry(idx_name.to_ascii_lowercase()).or_insert(0) += 1;
    }
    let mut mx_samples: std::collections::HashMap<IndexId, usize> = std::collections::HashMap::new();
    for (idx_lc, n_sample) in counts {
        let ix = find_index_or_primary_key(p, &idx_lc, &z_db);
        if ix.is_null() {
            continue;
        }
        if mx_samples.contains_key(&ix) {
            // Same index appears under multiple names (analyze.c:1803)
            continue;
        }
        let tab = p.idx(ix).p_table;
        let n_idx_col = if !p.tab(tab).has_rowid() && p.idx(ix).is_primary_key() {
            p.idx(ix).n_key_col as usize
        } else {
            p.idx(ix).n_column as usize
        };
        let x = p.idxm(ix);
        x.n_sample_col = n_idx_col;
        x.a_sample = Vec::with_capacity(n_sample);
        x.a_avg_eq = vec![0; n_idx_col];
        p.tabm(tab).tab_flags |= TF_HasStat4;
        mx_samples.insert(ix, n_sample);
    }

    // Pass 2: SELECT idx, neq, nlt, ndlt, sample FROM %Q.sqlite_stat4
    let mut prev_idx: Option<IndexId> = None;
    for (idx_name, neq, nlt, ndlt, sample) in rows {
        let ix = find_index_or_primary_key(p, idx_name, &z_db);
        if ix.is_null() {
            continue;
        }
        let Some(&mx) = mx_samples.get(&ix) else {
            continue;
        };
        if p.idx(ix).a_sample.len() >= mx {
            continue;
        }
        let n_col = p.idx(ix).n_sample_col;
        if prev_idx != Some(ix) {
            if let Some(prev) = prev_idx {
                init_avg_eq(p, prev);
            }
            prev_idx = Some(ix);
        }
        let mut an_eq = vec![0u64; n_col];
        let mut an_lt = vec![0u64; n_col];
        let mut an_dlt = vec![0u64; n_col];
        decode_int_array(neq, n_col, Some(&mut an_eq), None);
        decode_int_array(nlt, n_col, Some(&mut an_lt), None);
        decode_int_array(ndlt, n_col, Some(&mut an_dlt), None);
        p.idxm(ix).a_sample.push(IndexSample {
            p: sample.clone(),
            an_eq,
            an_lt,
            an_dlt,
        });
    }
    if let Some(prev) = prev_idx {
        init_avg_eq(p, prev);
    }
}

/// `sqlite3AnalysisLoad(db, iDb)`: load the content of the sqlite_stat1 (and sqlite_stat4)
/// tables. This routine is used for reading the query planner statistics.
fn sqlite3_analysis_load(p: &mut Parse, i_db: usize) {
    // Load new statistics out of the sqlite_stat1 table
    let has_stat1 = p.a_schema[i_db].tbl_hash.get("sqlite_stat1").is_some_and(|&t| p.tab(t).is_ordinary());
    if has_stat1 {
        let host = p.db.host;
        for (tbl, idx, stat) in host.stat1_rows(i_db) {
            analysis_loader(p, i_db, &tbl, idx.as_deref(), &stat);
        }
    }
    // Set appropriate defaults on all indexes not in the sqlite_stat1 table
    let all: Vec<IndexId> = p.a_schema[i_db].idx_hash.values().copied().collect();
    for &ix in &all {
        if !p.idx(ix).has_stat1 {
            let tab = p.idx(ix).p_table;
            // (an object OP_ParseSchema added to a loaded schema was not there when this pass
            // last ran in C: it keeps what sqlite3CreateIndex() computed)
            let key = p.tab(tab).z_name.to_ascii_lowercase();
            if p.db.host.created_since_load(i_db, &key) {
                continue;
            }
            let mut n = p.tab(tab).n_row_log_est;
            sqlite3_default_row_est(p.idxm(ix), &mut n);
            p.tabm(tab).n_row_log_est = n;
        }
    }
    #[cfg(feature = "stat4")]
    {
        let stat4 = p.db.host.stat4_rows(i_db);
        load_stat4_rows(p, i_db, &stat4);
        for &ix in &all {
            p.idxm(ix).ai_row_est = None;
        }
    }
}

// ---------------------------------------------------------------------------------------------
// vdbemem.c: sqlite3ValueFromExpr
// ---------------------------------------------------------------------------------------------

fn type_affinity(aff: u8) -> sqliters_types::TypeAffinity {
    use sqliters_types::TypeAffinity as A;
    match aff {
        SQLITE_AFF_TEXT => A::Text,
        SQLITE_AFF_NUMERIC => A::Numeric,
        SQLITE_AFF_INTEGER => A::Integer,
        SQLITE_AFF_REAL => A::Real,
        _ => A::Blob,
    }
}

/// `sqlite3ValueFromExpr(db, pExpr, enc, affinity, ppVal)` / `valueFromExpr()`: create a new
/// sqlite3_value object, containing the value of pExpr.
///
/// This only works for very simple expressions that consist of one constant token (i.e.
/// "5", "5.1", "'a string'"). If the expression can be converted directly into a value, then
/// the value is returned with the affinity applied. `None` if no value can be made.
pub fn sqlite3_value_from_expr(p: &Parse, e: ExprId, affinity: u8) -> Option<Value> {
    if e.is_null() {
        return None;
    }
    let v = value_from_expr(p, e, affinity)?;
    if affinity == SQLITE_AFF_REAL
        && let Value::Integer(i) = v
        && !(-140737488355328..=140737488355327).contains(&i)
    {
        // If the integer value is too large to fit in a 6-byte integer and the affinity is
        // REAL, convert it to a real value now. In most cases an OP_RealAffinity opcode will
        // be used to convert the value to an actual real, but this opcode is omitted if the
        // values are being read directly from a table in order to create an index key.
        return Some(Value::real(i as f64));
    }
    Some(v)
}

/// `valueFromExpr()`: extract a value from the supplied expression in the manner described
/// above sqlite3ValueFromExpr().
fn value_from_expr(p: &Parse, mut e: ExprId, affinity: u8) -> Option<Value> {
    let mut op = p.e(e).op;
    while op == TK_UPLUS || op == TK_SPAN {
        e = p.e(e).p_left;
        op = p.e(e).op;
    }
    if op == TK_REGISTER {
        op = p.e(e).op2;
    }

    if op == TK_CAST {
        let z_type = p.e(e).tok().to_owned();
        let (aff, _) = sqlite3_affinity_type_sz(&z_type);
        // (trunk 00658c7) "valueFromExpr(db, pExpr->pLeft, enc, SQLITE_AFF_BLOB, ...)": the
        // cast to the type comes before the column affinity
        let v = value_from_expr(p, p.e(e).p_left, SQLITE_AFF_BLOB)?;
        let _ = aff;
        // sqlite3VdbeMemCast(*ppVal, aff, enc); sqlite3ValueApplyAffinity(*ppVal, affinity, enc)
        // (trunk ef3e33c: the value is converted with the database encoding `enc`, so a blob
        // cast to text is read as UTF-16 in a UTF-16 database)
        let enc = match p.db.enc {
            2 => sqliters_types::TextEncoding::Utf16Le,
            3 => sqliters_types::TextEncoding::Utf16Be,
            _ => sqliters_types::TextEncoding::Utf8,
        };
        let v = sqliters_vdbe::eval_cast_with_encoding(v, &z_type, enc);
        return Some(apply_affinity(v, affinity));
    }

    // Handle negative integers in a single step. This is needed in the case when the value
    // would otherwise overflow (-9223372036854775808).
    let mut neg_int: i64 = 1;
    let mut z_neg = "";
    if op == TK_UMINUS {
        let left = p.e(e).p_left;
        let lop = p.e(left).op;
        if lop == TK_INTEGER || lop == TK_FLOAT {
            let is_hex = !p.e(left).has(EP_IntValue) && {
                let t = p.e(left).tok().as_bytes();
                t.len() >= 2 && t[0] == b'0' && (t[1] & !0x20) == b'X'
            };
            if !is_hex {
                e = left;
                op = lop;
                neg_int = -1;
                z_neg = "-";
            }
        }
    }

    if op == TK_STRING || op == TK_FLOAT || op == TK_INTEGER {
        let mut v;
        if p.e(e).has(EP_IntValue) {
            v = Value::Integer(p.e(e).i_value as i64 * neg_int);
        } else {
            let tok = p.e(e).tok();
            let (i_val, rc) = if op == TK_INTEGER { crate::util::sqlite3_dec_or_hex_to_i64(tok) } else { (0, 1) };
            if op == TK_INTEGER && rc == 0 {
                v = Value::Integer(i_val.wrapping_mul(neg_int));
            } else {
                v = Value::Text(format!("{z_neg}{tok}"));
            }
        }
        if op == TK_FLOAT && !p.e(e).has(EP_IntValue) {
            // vdbemem.c:1916-1920: sqlite3AtoF(pVal->z, &pVal->u.r); pVal->flags = MEM_Real
            // (before any affinity: TEXT affinity then renders the real, "1e2" -> "100.0")
            let neg = matches!(&v, Value::Text(t) if t.starts_with('-'));
            v = type_affinity(SQLITE_AFF_REAL).apply(v);
            if neg && matches!(v, Value::Real(r) if r == 0.0) {
                // (sqlite3AtoF keeps the sign of a negative zero)
                v = Value::Real(-0.0);
            }
        }
        if affinity == SQLITE_AFF_BLOB {
            if op == TK_INTEGER {
                // This case is required by -9223372036854775808 and other strings that look
                // like integers but have values too large for i64.
                v = apply_affinity(v, SQLITE_AFF_NUMERIC);
            }
        } else {
            v = apply_affinity(v, affinity);
        }
        return Some(v);
    } else if op == TK_UMINUS {
        // This branch happens for multiple negative signs. Ex: -(-5)
        let v = value_from_expr(p, p.e(e).p_left, affinity)?;
        // sqlite3VdbeMemNumerify(pVal)
        let v = match sqliters_vdbe::eval_cast(v, "NUMERIC") {
            Value::Real(r) => Value::real(-r),
            Value::Integer(i) if i == i64::MIN => Value::real(-(i64::MIN as f64)),
            Value::Integer(i) => Value::Integer(-i),
            other => other,
        };
        return Some(apply_affinity(v, affinity));
    } else if op == TK_NULL {
        return Some(Value::Null);
    } else if op == TK_BLOB {
        // "x'...'": the hex digits between the quotes
        let t = p.e(e).tok().as_bytes();
        if t.len() >= 3 {
            return Some(Value::Blob(crate::util::sqlite3_hex_to_blob(&t[2..t.len() - 1])));
        }
        return Some(Value::Blob(Vec::new()));
    } else if op == TK_TRUEFALSE {
        // pVal->u.i = pExpr->u.zToken[4]==0  ("true" has four letters);
        // sqlite3ValueApplyAffinity(pVal, affinity, enc)
        return Some(apply_affinity(Value::Integer((p.e(e).tok().len() == 4) as i64), affinity));
    }
    None
}

/// `sqlite3ValueApplyAffinity(pVal, affinity, enc)` / `applyAffinity()` of vdbe.c: processing
/// is determined by the affinity parameter:
///
/// SQLITE_AFF_INTEGER / SQLITE_AFF_REAL / SQLITE_AFF_NUMERIC: try to convert a text value into
/// an integer or floating point representation if an integer representation is not possible;
/// a floating point value that is an exact integer becomes an integer; an integer stays an
/// integer (also for REAL affinity: only `OP_Affinity` itself turns it into a real).
///
/// SQLITE_AFF_TEXT: convert a numeric value into a string representation.
///
/// SQLITE_AFF_BLOB / SQLITE_AFF_NONE: no-op.
pub(crate) fn apply_affinity(v: Value, affinity: u8) -> Value {
    use sqliters_types::TypeAffinity as A;
    if affinity >= SQLITE_AFF_NUMERIC {
        match v {
            Value::Integer(_) => v,
            // sqlite3VdbeIntegerAffinity(pRec) when affinity<=SQLITE_AFF_REAL
            Value::Real(_) if affinity <= SQLITE_AFF_REAL => A::Numeric.apply(v),
            // applyNumericAffinity(pRec, 1)
            Value::Text(_) => A::Numeric.apply(v),
            other => other,
        }
    } else if affinity == SQLITE_AFF_TEXT {
        match v {
            Value::Integer(_) | Value::Real(_) => A::Text.apply(v),
            other => other,
        }
    } else {
        v
    }
}

// ---------------------------------------------------------------------------------------------
// Verification aid: the schema-object dump
// ---------------------------------------------------------------------------------------------

/// Every Table / Column / Index / FKey field the generator reads, one line per object, in the
/// format of the instrumented reference library (`v3DumpSchema()` of the scratch build): the
/// schema layer of the differential proof. The lines are not ordered.
pub fn schema_dump(p: &mut Parse) -> Vec<String> {
    sqlite3_init(p);
    let mut out = Vec::new();
    for i in 0..p.a_schema.len() {
        let tabs: Vec<TableId> = p.a_schema[i].tbl_hash.values().copied().collect();
        for tab in tabs {
            let t = p.tab(tab);
            if !t.is_ordinary() {
                out.push(format!("T {} {} eTabType={} flags={:x}", i, t.z_name, t.e_tab_type, t.tab_flags & 0x200));
                continue;
            }
            let n_check = if t.p_check.nn() { p.l(t.p_check).a.len() } else { 0 };
            out.push(format!(
                "T {} {} tnum={} nCol={} nNVCol={} iPKey={} keyConf={} flags={:x} nRowLogEst={} szTabRow={} eTabType={} nIdx={} nCheck={} nFKey={}",
                i,
                t.z_name,
                t.tnum,
                t.a_col.len(),
                t.n_nv_col,
                t.i_p_key,
                t.key_conf,
                t.tab_flags & !(TF_Shadow | TF_Ephemeral | TF_Eponymous | TF_MaybeReanalyze | TF_HasStat4 | TF_OOOHidden),
                t.n_row_log_est,
                t.sz_tab_row,
                t.e_tab_type,
                t.p_index.len(),
                n_check,
                t.p_fkey.len()
            ));
            for j in 0..p.tab(tab).a_col.len() {
                let c = &p.tab(tab).a_col[j];
                let mask = (COLFLAG_PRIMKEY | COLFLAG_HIDDEN | COLFLAG_HASTYPE | COLFLAG_UNIQUE | COLFLAG_VIRTUAL | COLFLAG_STORED | COLFLAG_HASCOLL) as u16;
                let mut line = format!(
                    "C {} {} {} name={} type={} aff={} notNull={} flags={:x} szEst={} eCType={} coll={} iDflt={} dflt=",
                    i,
                    p.tab(tab).z_name,
                    j,
                    c.z_cn_name,
                    sqlite3_column_type(c, Some("-")).unwrap_or("-"),
                    c.affinity,
                    c.not_null,
                    c.col_flags & mask,
                    c.sz_est,
                    c.e_c_type,
                    sqlite3_column_coll(c).unwrap_or("-"),
                    c.i_dflt
                );
                let v = if c.i_dflt != 0 { sqlite3_value_from_expr(p, sqlite3_column_expr(p, tab, j), c.affinity) } else { None };
                match v {
                    None => line.push('-'),
                    Some(Value::Null) => line.push_str("5:"),
                    Some(Value::Integer(x)) => line.push_str(&format!("1:{x}")),
                    Some(v @ Value::Real(_)) => line.push_str(&format!("2:{}", sqliters_types::TypeAffinity::Text.apply(v).to_text_lossy())),
                    Some(Value::Text(x)) => line.push_str(&format!("3:{x}")),
                    Some(Value::RawText(x)) => line.push_str(&format!("3:{}", String::from_utf8_lossy(&x))),
                    Some(Value::Blob(b)) => {
                        line.push_str("4:");
                        for x in b {
                            line.push_str(&format!("{x:02x}"));
                        }
                    }
                }
                out.push(line);
            }
            for (n, &ix) in p.tab(tab).p_index.iter().enumerate() {
                let x = p.idx(ix);
                let fl = (x.b_unordered as u32)
                    | (x.uniq_not_null as u32) << 1
                    | (x.is_resized as u32) << 2
                    | (x.is_covering as u32) << 3
                    | (x.no_skip_scan as u32) << 4
                    | (x.has_stat1 as u32) << 5
                    | (x.b_no_query as u32) << 6
                    | (x.b_asc_key_bug as u32) << 7
                    | (x.b_has_v_col as u32) << 8
                    | (x.b_has_expr as u32) << 9;
                let nc = x.n_column as usize;
                let join = |v: Vec<String>| v.join(",");
                out.push(format!(
                    "I {} {} {} name={} tnum={} nKeyCol={} nColumn={} onError={} idxType={} fl={:x} szIdxRow={} colNotIdxed={:x} cols=[{}] sort=[{}] coll=[{}] est=[{}] part={} nExpr={}",
                    i,
                    p.tab(tab).z_name,
                    n,
                    x.z_name,
                    x.tnum,
                    x.n_key_col,
                    x.n_column,
                    x.on_error,
                    x.idx_type,
                    fl,
                    x.sz_idx_row,
                    x.col_not_idxed,
                    join(x.ai_column[..nc].iter().map(|v| v.to_string()).collect()),
                    join(x.a_sort_order[..nc].iter().map(|v| v.to_string()).collect()),
                    join((0..nc).map(|k| if x.a_coll_static[k] { "~".to_owned() } else { x.az_coll[k].clone() }).collect()),
                    join(x.ai_row_log_est[..=x.n_key_col as usize].iter().map(|v| v.to_string()).collect()),
                    x.p_part_idx_where.nn() as i32,
                    if x.a_col_expr.nn() { p.l(x.a_col_expr).a.len() } else { 0 }
                ));
            }
            for (n, fk) in p.tab(tab).p_fkey.iter().enumerate() {
                let cols: Vec<String> = fk.a_col.iter().map(|(f, t)| format!("{}:{}", f, t.as_deref().unwrap_or("-"))).collect();
                out.push(format!(
                    "F {} {} {} to={} def={} act={},{} cols=[{}]",
                    i,
                    p.tab(tab).z_name,
                    n,
                    fk.z_to,
                    fk.is_deferred as i32,
                    fk.a_action[0],
                    fk.a_action[1],
                    cols.join(",")
                ));
            }
        }
    }
    for e in &p.init_errors {
        out.push(format!("LOADERR {e}"));
    }
    out
}

/// Metadata snapshot for one column extracted from Lemon `parse.y` (`build_tab.rs`).
#[derive(Debug, Clone)]
pub struct LoadedColumn {
    pub name: String,
    pub type_name: String,
    pub affinity: u8,
    pub collation: Option<String>,
    pub not_null: u8,
    pub default_src: Option<String>,
    /// `None`: regular, `Some(true)`: STORED generated, `Some(false)`: VIRTUAL generated.
    pub generated: Option<bool>,
    pub is_primary_key: bool,
    pub is_unique: bool,
    pub pk_order: usize,
}

/// Metadata snapshot for one indexed column extracted from Lemon `parse.y`.
#[derive(Debug, Clone)]
pub struct LoadedIndexCol {
    pub col_idx: Option<usize>,
    pub is_expr: bool,
    pub name: String,
    pub desc: bool,
    pub collation: String,
}

/// Metadata snapshot for one foreign key constraint extracted from Lemon `parse.y`.
#[derive(Debug, Clone)]
pub struct LoadedFKey {
    pub from_cols: Vec<usize>,
    pub to_table: String,
    pub to_cols: Option<Vec<String>>,
    pub on_delete: u8,
    pub on_update: u8,
    pub deferrable: bool,
    pub initially_deferred: bool,
}

/// Metadata snapshot for one ordinary table extracted from Lemon `parse.y`.
#[derive(Debug, Clone)]
pub struct LoadedTable {
    pub schema_rowid: i64,
    pub name: String,
    pub root_pgno: u32,
    pub columns: Vec<LoadedColumn>,
    pub rowid_alias_col: Option<usize>,
    pub rowid_pk_conflict: u8,
    pub autoincrement: bool,
    pub without_rowid: bool,
    pub without_rowid_pk_cols: Vec<LoadedIndexCol>,
    pub without_rowid_extra_cols: Vec<usize>,
    pub without_rowid_pk_conflict: u8,
    pub without_rowid_pk_autoindex_name: String,
    pub strict: bool,
    pub foreign_keys: Vec<LoadedFKey>,
    pub raw_sql: String,
    pub imposter: u8,
}

/// Metadata snapshot for one index extracted from Lemon `parse.y`.
#[derive(Debug, Clone)]
pub struct LoadedIndex {
    pub schema_rowid: i64,
    pub name: String,
    pub table_name: String,
    pub root_pgno: u32,
    pub unique: bool,
    pub conflict: u8,
    pub columns: Vec<LoadedIndexCol>,
    pub has_where: bool,
    pub is_autoindex: bool,
    pub origin: &'static str,
    pub raw_sql: Option<String>,
    pub table_without_rowid: bool,
    pub trailing_pk_cols: Vec<LoadedIndexCol>,
}

/// Metadata snapshot for one view extracted from Lemon `parse.y`.
#[derive(Debug, Clone)]
pub struct LoadedView {
    pub schema_rowid: i64,
    pub name: String,
    pub columns: Option<Vec<String>>,
    pub raw_sql: String,
}

/// Metadata snapshot for one virtual table extracted from Lemon `parse.y`.
#[derive(Debug, Clone)]
pub struct LoadedVTab {
    pub schema_rowid: i64,
    pub name: String,
    pub module_name: String,
    pub args: Vec<String>,
    pub sql: String,
}

/// Metadata snapshot for one trigger extracted from Lemon `parse.y`.
#[derive(Debug, Clone)]
pub struct LoadedTrigger {
    pub schema_rowid: i64,
    pub name: String,
    pub tbl_name: String,
    pub on_table_schema: Option<String>,
    /// `1` = BEFORE, `2` = AFTER, `3` = INSTEAD OF.
    pub timing: u8,
    /// `TK_INSERT`, `TK_DELETE`, or `TK_UPDATE`.
    pub op: u8,
    pub update_cols: Vec<String>,
    pub raw_sql: String,
}

/// Complete schema catalog snapshot produced by running C's `sqlite3InitCallback` / Lemon `parse.y`.
#[derive(Debug, Clone, Default)]
pub struct LoadedSchemaSnapshot {
    pub tables: Vec<LoadedTable>,
    pub virtual_tables: Vec<LoadedVTab>,
    pub indexes: Vec<LoadedIndex>,
    pub views: Vec<LoadedView>,
    pub triggers: Vec<LoadedTrigger>,
    pub c_collation_entries: Vec<String>,
}

fn snapshot_indexed_col(p: &Parse, tab: TableId, idx: &Index, pos: usize) -> LoadedIndexCol {
    let col_i = idx.ai_column.get(pos).copied().unwrap_or(-2);
    let (col_idx, is_expr, name) = if col_i >= 0 {
        let ci = col_i as usize;
        let cname = p
            .tab(tab)
            .a_col
            .get(ci)
            .map(|c| c.z_cn_name.clone())
            .unwrap_or_default();
        (Some(ci), false, cname)
    } else {
        (None, true, String::new())
    };
    let desc = idx.a_sort_order.get(pos).copied().unwrap_or(0) != 0;
    let collation = idx
        .az_coll
        .get(pos)
        .cloned()
        .filter(|c| !c.is_empty())
        .unwrap_or_else(|| "BINARY".to_owned());
    LoadedIndexCol {
        col_idx,
        is_expr,
        name,
        desc,
        collation,
    }
}

fn snapshot_table_and_indexes(
    p: &Parse,
    tab: TableId,
    schema_rowid: i64,
    raw_sql: String,
    imposter: u8,
    idx_meta: &std::collections::HashMap<String, (i64, Option<String>)>,
) -> (LoadedTable, Vec<LoadedIndex>, Vec<String>) {
    let t = p.tab(tab);
    let rowid_alias_col = if t.i_p_key >= 0 {
        Some(t.i_p_key as usize)
    } else {
        None
    };
    let without_rowid = (t.tab_flags & TF_WithoutRowid) != 0;
    let pk_idx_id = t
        .p_index
        .iter()
        .copied()
        .find(|&ix| p.idx(ix).idx_type == SQLITE_IDXTYPE_PRIMARYKEY as u8);
    let pk_idx_cols: Vec<i16> = pk_idx_id
        .map(|ix| {
            let idx = p.idx(ix);
            idx.ai_column[..usize::from(idx.n_key_col)].to_vec()
        })
        .unwrap_or_default();
    let mut collations = Vec::new();
    let mut columns = Vec::with_capacity(t.a_col.len());
    for (ci, col) in t.a_col.iter().enumerate() {
        let type_name = crate::schema::sqlite3_column_type(col, None)
            .unwrap_or("")
            .to_owned();
        if let Some(ref c) = col.z_coll {
            collations.push(c.clone());
        }
        let generated = if (col.col_flags & COLFLAG_STORED as u16) != 0 {
            Some(true)
        } else if (col.col_flags & COLFLAG_VIRTUAL as u16) != 0 {
            Some(false)
        } else {
            None
        };
        let default_src = if generated.is_none() && col.i_dflt > 0 && t.p_dflt_list.nn() {
            p.l(t.p_dflt_list)
                .a
                .get((col.i_dflt - 1) as usize)
                .and_then(|item| item.z_e_name.clone())
        } else {
            None
        };
        let pk_order = if rowid_alias_col == Some(ci) {
            1
        } else if let Some(pos) = pk_idx_cols.iter().position(|&c| c == ci as i16) {
            pos + 1
        } else if (col.col_flags & COLFLAG_PRIMKEY as u16) != 0 {
            1
        } else {
            0
        };
        columns.push(LoadedColumn {
            name: col.z_cn_name.clone(),
            type_name,
            affinity: col.affinity,
            collation: col.z_coll.clone(),
            not_null: col.not_null,
            default_src,
            generated,
            is_primary_key: pk_order > 0,
            is_unique: (col.col_flags & COLFLAG_UNIQUE as u16) != 0,
            pk_order,
        });
    }

    let (without_rowid_pk_cols, without_rowid_extra_cols, without_rowid_pk_conflict, without_rowid_pk_autoindex_name) =
        if without_rowid && let Some(pk_ix) = pk_idx_id {
            let idx = p.idx(pk_ix);
            let n_key = usize::from(idx.n_key_col);
            let n_col = usize::from(idx.n_column).min(idx.ai_column.len());
            let pk_cols = (0..n_key)
                .map(|k| snapshot_indexed_col(p, tab, idx, k))
                .collect();
            let extra_cols = (n_key..n_col)
                .filter_map(|k| {
                    let c = idx.ai_column[k];
                    (c >= 0).then_some(c as usize)
                })
                .collect();
            (pk_cols, extra_cols, idx.on_error, idx.z_name.clone())
        } else {
            (Vec::new(), Vec::new(), OE_Abort as u8, String::new())
        };

    let foreign_keys = t
        .p_fkey
        .iter()
        .rev()
        .map(|fk| {
            let from_cols: Vec<usize> = fk
                .a_col
                .iter()
                .filter_map(|(c, _)| (*c >= 0).then_some(*c as usize))
                .collect();
            let has_to_cols = fk.a_col.iter().any(|(_, to)| to.is_some());
            let to_cols = has_to_cols.then(|| {
                fk.a_col
                    .iter()
                    .map(|(_, to)| to.clone().unwrap_or_default())
                    .collect()
            });
            LoadedFKey {
                from_cols,
                to_table: fk.z_to.clone(),
                to_cols,
                on_delete: fk.a_action[0],
                on_update: fk.a_action[1],
                deferrable: fk.is_deferred,
                initially_deferred: fk.is_deferred,
            }
        })
        .collect();

    let mut indexes = Vec::new();
    for &ix in t.p_index.iter().rev() {
        let idx = p.idx(ix);
        if without_rowid && idx.idx_type == SQLITE_IDXTYPE_PRIMARYKEY as u8 {
            continue;
        }
        let n_key = usize::from(idx.n_key_col);
        let n_col = usize::from(idx.n_column).min(idx.ai_column.len());
        let cols: Vec<LoadedIndexCol> = (0..n_key)
            .map(|k| snapshot_indexed_col(p, tab, idx, k))
            .collect();
        let trailing_pk_cols: Vec<LoadedIndexCol> = if without_rowid {
            (n_key..n_col)
                .map(|k| snapshot_indexed_col(p, tab, idx, k))
                .collect()
        } else {
            Vec::new()
        };
        let origin = match i32::from(idx.idx_type) {
            SQLITE_IDXTYPE_PRIMARYKEY => "pk",
            SQLITE_IDXTYPE_UNIQUE => "u",
            _ => "c",
        };
        let is_autoindex = idx.idx_type != SQLITE_IDXTYPE_APPDEF as u8;
        let unique = idx.on_error != OE_None as u8
            || matches!(
                i32::from(idx.idx_type),
                SQLITE_IDXTYPE_PRIMARYKEY | SQLITE_IDXTYPE_UNIQUE
            );
        let (idx_rowid, idx_sql) = idx_meta
            .get(&idx.z_name.to_ascii_lowercase())
            .cloned()
            .unwrap_or((0, None));
        indexes.push(LoadedIndex {
            schema_rowid: idx_rowid,
            name: idx.z_name.clone(),
            table_name: t.z_name.clone(),
            root_pgno: idx.tnum,
            unique,
            conflict: if idx.on_error == OE_None as u8 {
                OE_Abort as u8
            } else {
                idx.on_error
            },
            columns: cols,
            has_where: idx.p_part_idx_where.nn(),
            is_autoindex,
            origin,
            raw_sql: idx_sql,
            table_without_rowid: without_rowid,
            trailing_pk_cols,
        });
    }

    let tbl = LoadedTable {
        schema_rowid,
        name: t.z_name.clone(),
        root_pgno: t.tnum,
        columns,
        rowid_alias_col,
        rowid_pk_conflict: if t.key_conf == 0 {
            OE_Abort as u8
        } else {
            t.key_conf
        },
        autoincrement: (t.tab_flags & TF_Autoincrement) != 0,
        without_rowid,
        without_rowid_pk_cols,
        without_rowid_extra_cols,
        without_rowid_pk_conflict,
        without_rowid_pk_autoindex_name,
        strict: (t.tab_flags & TF_Strict) != 0,
        foreign_keys,
        raw_sql,
        imposter,
    };
    (tbl, indexes, collations)
}

fn scan_orphan_trigger_header(sql: &str) -> (u8, u8, Vec<String>, Option<String>) {
    let bytes = sql.as_bytes();
    let mut ofs = 0usize;
    let mut toks: Vec<(u8, String)> = Vec::new();
    while ofs < bytes.len() && toks.len() < 64 {
        let (n, tt) = crate::tokenize::sqlite3_get_token(&bytes[ofs..]);
        if n == 0 {
            break;
        }
        let s = String::from_utf8_lossy(&bytes[ofs..ofs + n]).into_owned();
        ofs += n;
        if tt != TK_SPACE && tt != TK_ILLEGAL {
            toks.push((tt, s));
        }
    }
    let mut timing = TRIGGER_BEFORE as u8;
    let mut op = TK_INSERT;
    let mut update_cols = Vec::new();
    let mut on_schema = None;
    let mut i = 0usize;
    while i < toks.len() {
        match toks[i].0 {
            TK_BEFORE => timing = TRIGGER_BEFORE as u8,
            TK_AFTER => timing = TRIGGER_AFTER as u8,
            TK_INSTEAD => timing = 3,
            TK_INSERT => {
                op = TK_INSERT;
                break;
            }
            TK_DELETE => {
                op = TK_DELETE;
                break;
            }
            TK_UPDATE => {
                op = TK_UPDATE;
                if toks.get(i + 1).is_some_and(|(t, _)| *t == TK_OF) {
                    let mut j = i + 2;
                    while j < toks.len() && toks[j].0 != TK_ON {
                        if toks[j].0 != TK_COMMA {
                            update_cols.push(unquote_ident(&toks[j].1));
                        }
                        j += 1;
                    }
                }
                break;
            }
            _ => {}
        }
        i += 1;
    }
    if let Some(on_pos) = toks.iter().position(|(t, _)| *t == TK_ON)
        && toks.get(on_pos + 2).is_some_and(|(t, _)| *t == TK_DOT)
        && let Some((_, s)) = toks.get(on_pos + 1)
    {
        on_schema = Some(unquote_ident(s));
    }
    (timing, op, update_cols, on_schema)
}

fn unquote_ident(s: &str) -> String {
    let b = s.as_bytes();
    if b.len() >= 2 {
        let (first, last) = (b[0], b[b.len() - 1]);
        if first == b'[' && last == b']' {
            return s[1..s.len() - 1].to_owned();
        }
        if (first == b'"' || first == b'\'' || first == b'`') && last == first {
            let q = first as char;
            let mut qq = String::with_capacity(2);
            qq.push(q);
            qq.push(q);
            let mut single = String::with_capacity(1);
            single.push(q);
            return s[1..s.len() - 1].replace(&qq, &single);
        }
    }
    s.to_owned()
}

/// Parses one schema's `sqlite_schema` rows through C's `sqlite3InitCallback` + Lemon `parse.y`
/// and returns a metadata-only [`LoadedSchemaSnapshot`] (no AST nodes).
#[allow(clippy::too_many_arguments)]
pub fn parse_schema_rows_snapshot(
    rows: Vec<(i64, SchemaRow)>,
    db_name: &str,
    file_format: u8,
    writable_schema: bool,
    is_readonly: bool,
    sql_length_limit: i32,
    column_limit: i32,
    mx_page: u32,
) -> Result<LoadedSchemaSnapshot, (i32, String)> {
    let is_temp = db_name.eq_ignore_ascii_case("temp");
    let i_db = usize::from(is_temp);
    let schema_tab = if is_temp {
        "sqlite_temp_master"
    } else {
        "sqlite_master"
    };
    let host = crate::NoHost::default();
    let mut db = Db::new(&host);
    db.a_db[0].z_db_s_name = if is_temp {
        "main".to_owned()
    } else {
        db_name.to_owned()
    };
    db.a_db[0].has_bt = true;
    db.a_db[0].read_only = is_readonly;
    db.a_db[0].file_format = file_format.max(1);
    db.a_db[1].z_db_s_name = "temp".to_owned();
    db.a_db[1].has_bt = true;
    db.a_db[1].read_only = is_readonly;
    db.a_db[1].file_format = file_format.max(1);
    db.flags |= SQLITE_TrustedSchema;
    if writable_schema {
        db.flags |= SQLITE_WriteSchema;
    }
    db.a_limit[SQLITE_LIMIT_SQL_LENGTH as usize] = sql_length_limit;
    db.a_limit[SQLITE_LIMIT_COLUMN as usize] = column_limit;
    db.init_busy = true;

    let mut p = Parse::new(db, "");
    while p.a_schema.len() <= i_db {
        p.a_schema.push(SchemaState::default());
    }
    p.init_check = Some(InitCheck {
        m_init_flags: 0,
        mx_page,
        rc: SQLITE_OK,
        err: None,
    });

    let row0 = SchemaRow {
        ty: "table".to_owned(),
        name: schema_tab.to_owned(),
        tbl_name: schema_tab.to_owned(),
        rootpage: 1,
        sql: Some(
            "CREATE TABLE x(type text,name text,tbl_name text,rootpage int,sql text)".to_owned(),
        ),
        ..Default::default()
    };
    sqlite3_init_callback(&mut p, i_db, &row0);
    if let Some(ck) = p.init_check.as_ref()
        && ck.rc != SQLITE_OK
        && !writable_schema
    {
        return Err((
            ck.rc,
            ck.err
                .clone()
                .unwrap_or_else(|| format!("malformed database schema ({schema_tab})")),
        ));
    }

    let mut tbl_meta: std::collections::HashMap<String, (i64, String)> =
        std::collections::HashMap::new();
    let mut idx_meta: std::collections::HashMap<String, (i64, Option<String>)> =
        std::collections::HashMap::new();
    let mut view_meta: std::collections::HashMap<String, (i64, String)> =
        std::collections::HashMap::new();
    let mut trig_meta: std::collections::HashMap<String, (i64, String)> =
        std::collections::HashMap::new();
    let mut row_order_names: Vec<String> = Vec::new();
    let mut orphan_triggers: Vec<LoadedTrigger> = Vec::new();

    for (rowid, row) in &rows {
        let key = row.name.to_ascii_lowercase();
        if row.ty.eq_ignore_ascii_case("table") {
            tbl_meta
                .entry(key.clone())
                .or_insert_with(|| (*rowid, row.sql.clone().unwrap_or_default()));
            row_order_names.push(key);
        } else if row.ty.eq_ignore_ascii_case("view") {
            view_meta
                .entry(key.clone())
                .or_insert_with(|| (*rowid, row.sql.clone().unwrap_or_default()));
            row_order_names.push(key);
        } else if row.ty.eq_ignore_ascii_case("index") {
            idx_meta
                .entry(key)
                .or_insert_with(|| (*rowid, row.sql.clone()));
        } else if row.ty.eq_ignore_ascii_case("trigger") {
            trig_meta
                .entry(key)
                .or_insert_with(|| (*rowid, row.sql.clone().unwrap_or_default()));
        }
        p.init_orphan_trigger = false;
        sqlite3_init_callback(&mut p, i_db, row);
        if p.init_orphan_trigger && row.ty.eq_ignore_ascii_case("trigger") {
            let raw_sql = row.sql.clone().unwrap_or_default();
            let (timing, op, update_cols, on_table_schema) = scan_orphan_trigger_header(&raw_sql);
            orphan_triggers.push(LoadedTrigger {
                schema_rowid: *rowid,
                name: row.name.clone(),
                tbl_name: row.tbl_name.clone(),
                on_table_schema,
                timing,
                op,
                update_cols,
                raw_sql,
            });
        }
        if let Some(ck) = p.init_check.as_ref()
            && ck.rc != SQLITE_OK
            && !writable_schema
        {
            return Err((
                ck.rc,
                ck.err
                    .clone()
                    .unwrap_or_else(|| format!("malformed database schema ({})", row.name)),
            ));
        }
    }

    let mut snap = LoadedSchemaSnapshot::default();
    let mut seen_tables: std::collections::HashSet<String> = std::collections::HashSet::new();
    let ordered_keys: Vec<String> = {
        let mut v = Vec::new();
        for k in row_order_names {
            if seen_tables.insert(k.clone()) {
                v.push(k);
            }
        }
        for k in p.a_schema[i_db].tbl_hash.keys() {
            if seen_tables.insert(k.clone()) {
                v.push(k.clone());
            }
        }
        v
    };

    for key in ordered_keys {
        if key.eq_ignore_ascii_case("sqlite_master")
            || key.eq_ignore_ascii_case("sqlite_temp_master")
            || key.eq_ignore_ascii_case("sqlite_schema")
            || key.eq_ignore_ascii_case("sqlite_temp_schema")
        {
            continue;
        }
        let Some(&tab_id) = p.a_schema[i_db].tbl_hash.get(&key) else {
            continue;
        };
        let t = p.tab(tab_id);
        match t.e_tab_type as i32 {
            TABTYP_NORM => {
                let (rowid, raw_sql) = tbl_meta
                    .get(&key)
                    .cloned()
                    .unwrap_or((0, String::new()));
                let (tbl, idxs, colls) =
                    snapshot_table_and_indexes(&p, tab_id, rowid, raw_sql, 0, &idx_meta);
                snap.c_collation_entries.extend(colls);
                snap.tables.push(tbl);
                snap.indexes.extend(idxs);
            }
            TABTYP_VTAB => {
                let (rowid, sql) = tbl_meta
                    .get(&key)
                    .cloned()
                    .unwrap_or((0, String::new()));
                let module_name = t
                    .vtab_args
                    .first()
                    .and_then(|a| a.clone())
                    .unwrap_or_default();
                let args = if t.vtab_args.len() > 3 {
                    t.vtab_args[3..]
                        .iter()
                        .map(|a| a.clone().unwrap_or_default())
                        .collect()
                } else {
                    Vec::new()
                };
                snap.virtual_tables.push(LoadedVTab {
                    schema_rowid: rowid,
                    name: t.z_name.clone(),
                    module_name,
                    args,
                    sql,
                });
            }
            TABTYP_VIEW => {
                let (rowid, raw_sql) = view_meta
                    .get(&key)
                    .cloned()
                    .unwrap_or((0, String::new()));
                let columns = t.p_check.nn().then(|| {
                    p.l(t.p_check)
                        .a
                        .iter()
                        .map(|it| it.z_e_name.clone().unwrap_or_default())
                        .collect()
                });
                snap.views.push(LoadedView {
                    schema_rowid: rowid,
                    name: t.z_name.clone(),
                    columns,
                    raw_sql,
                });
            }
            _ => {}
        }
    }

    for tr_id in p.a_schema[i_db].trig_hash.ids() {
        let tr = p.trig(tr_id);
        let name = tr.z_name.clone().unwrap_or_default();
        let (rowid, raw_sql) = trig_meta
            .get(&name.to_ascii_lowercase())
            .cloned()
            .unwrap_or((0, String::new()));
        let update_cols = if tr.p_columns.nn() {
            p.a_idlist[tr.p_columns.ix()].a.clone()
        } else {
            Vec::new()
        };
        let timing = if p
            .a_schema[i_db]
            .tbl_hash
            .get(&tr.table.to_ascii_lowercase())
            .is_some_and(|&tid| p.tab(tid).is_view())
        {
            3
        } else {
            tr.tr_tm
        };
        snap.triggers.push(LoadedTrigger {
            schema_rowid: rowid,
            name,
            tbl_name: tr.table.clone(),
            on_table_schema: None,
            timing,
            op: tr.op,
            update_cols,
            raw_sql,
        });
    }
    snap.triggers.extend(orphan_triggers);
    Ok(snap)
}

/// Parses a single `CREATE TABLE` DDL in `SQLITE_TESTCTRL_IMPOSTER` mode through Lemon `parse.y`.
pub fn parse_imposter_table_snapshot(
    sql: &str,
    tnum: u32,
    imposter: u8,
) -> Result<LoadedTable, (i32, String)> {
    let host = crate::NoHost::default();
    let mut db = Db::new(&host);
    db.flags |= SQLITE_TrustedSchema;
    db.init_busy = true;
    let mut p = Parse::new(db, "");
    p.a_schema.push(SchemaState::default());
    p.init_i_db = 0;
    p.init_new_tnum = tnum;
    p.init_imposter = true;
    p.init_imposter_readonly = imposter >= 2;
    let ok = init_parse(&mut p, sql, None);
    if !ok {
        let (rc, msg) = p
            .init_last_err
            .take()
            .map(|(rc, m, _)| (rc, m))
            .unwrap_or((SQLITE_ERROR, "syntax error".to_owned()));
        return Err((rc, msg));
    }
    let Some(&tab_id) = p.a_schema[0].tbl_hash.values().next() else {
        return Err((SQLITE_ERROR, "imposter requires CREATE TABLE".to_owned()));
    };
    let empty = std::collections::HashMap::new();
    let (tbl, _, _) = snapshot_table_and_indexes(&p, tab_id, 0, sql.to_owned(), imposter, &empty);
    Ok(tbl)
}

#[cfg(test)]
mod init_row_error_tests {
    use super::sqlite3_init_row_error;

    // C (gdb on sqlite3InitCallback, prepare.c:167): a CREATE whose object is not the row's
    // stops at sqlite3CheckObjectName (build.c:1141), whose message is empty; the syntax
    // error that follows is never reached. The object of the row gets the syntax error.
    #[test]
    fn check_object_name_message_wins_over_the_syntax_error() {
        assert_eq!(sqlite3_init_row_error("CREATE TABLE junk(", "table", "zz", "zz").as_deref(), Some(""));
        assert_eq!(
            sqlite3_init_row_error("CREATE TABLE zz(", "table", "zz", "zz").as_deref(),
            Some("incomplete input")
        );
        assert_eq!(
            sqlite3_init_row_error("CREATE TABLE zz(a ORDER", "table", "zz", "zz").as_deref(),
            Some("near \"ORDER\": syntax error")
        );
        assert_eq!(sqlite3_init_row_error("CREATE TABLE zz(a)", "table", "zz", "zz"), None);
    }
}
