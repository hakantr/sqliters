//! Port of SQLite 3.54.1's SQL code generator: the tokenizer and LALR(1) parser building C's
//! parse tree (`tokenize.c`, `parse.y`), name resolution (`resolve.c`, `walker.c`),
//! expression code generation (`expr.c`), the SELECT code generator (`select.c`) and the
//! statement shell (`build.c`). The output is a VDBE program
//! ([`sqliters_vdbe::vdbeaux::Program`]) whose `EXPLAIN` listing is byte-identical to C's.
//!
//! The port is built step by step next to the core's existing executor. Whatever a
//! statement needs that is not ported yet makes [`prepare`] return
//! [`PrepareResult::Unsupported`]; nothing is approximated.
#![forbid(unsafe_code)]
#![allow(non_upper_case_globals)]
#![allow(clippy::collapsible_if, clippy::collapsible_else_if, clippy::needless_range_loop, clippy::manual_range_contains)]

pub mod alter;
pub mod auth;
pub mod analyze;
pub mod build;
pub mod build_tab;
pub mod builtin_funcs;
pub mod builtin_gate;
pub mod callback;
pub mod consts;
pub mod ddl;
pub mod delete;
pub mod expr;
pub mod exprcode;
pub mod flatten;
pub mod fkey;
pub mod insert;
pub mod mainapi;
pub mod merge;
pub mod parse;
#[cfg(not(feature = "ordered-set-aggregates"))]
pub mod parse_tables;
#[cfg(feature = "ordered-set-aggregates")]
#[path = "parse_tables_osa.rs"]
pub mod parse_tables;
pub mod pragma;
pub mod alter_cons;
pub mod rename;
pub mod resolve;
pub mod schema;
pub mod select;
pub mod sqliteint;
#[cfg(feature = "treetrace")]
pub mod treeview;
#[cfg(feature = "stat4")]
pub mod stat4;
pub mod tk;
pub mod trigger;
pub mod treedump;
pub mod tokenize;
pub mod update;
pub mod upsert;
pub mod util;
pub mod vdbeblob;
pub mod vtab;
pub mod walker;
pub mod where_;
pub mod wherecode;
pub mod whereexpr;
pub mod whereint;
pub mod window;

#[cfg(test)]
mod explain_tests;
#[cfg(test)]
mod plan_tests;
#[cfg(test)]
mod vtab_tests;
#[cfg(test)]
mod dml_tests;

use sqliters_vdbe::vdbeaux::Program;

pub use sqliteint::{Db, DbInfo, Host, NoHost, Parse};

/// The outcome of [`prepare`].
#[derive(Debug)]
pub enum PrepareResult {
    /// The statement was compiled: the program (ready for the machine / for `EXPLAIN`).
    Program(Box<Program>),
    /// The statement failed to compile, with C's primary/extended Parse.rc, message and byte offset
    /// (`sqlite3_error_offset()`, -1 if none) C SQLite reports.
    Error { code: i32, message: String, offset: i32 },
    /// The statement needs a part of C's code generator that is not ported yet; the text
    /// names the first missing piece.
    Unsupported(&'static str),
}

/// `sqlite3Prepare()` for one statement: run the parser and code generator over `z_sql`
/// (the text of exactly one statement, with or without the terminating `;`).
pub fn prepare(db: Db<'_>, z_sql: &str) -> PrepareResult {
    prepare_tail(db, z_sql).0
}

/// Converts raw SQL bytes into a valid UTF-8 `String` of the **exact same byte length**:
/// valid UTF-8 chunks are copied verbatim and each invalid byte is replaced by `'?'` (1 byte).
/// That guarantees every token byte offset in `raw` maps 1:1 to a valid UTF-8 boundary.
pub fn align_utf8_bytes(raw: &[u8]) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rem = raw;
    while !rem.is_empty() {
        match std::str::from_utf8(rem) {
            Ok(valid) => {
                out.push_str(valid);
                break;
            }
            Err(e) => {
                let n = e.valid_up_to();
                if n > 0 {
                    out.push_str(std::str::from_utf8(&rem[..n]).expect("valid prefix"));
                }
                let bad = e.error_len().unwrap_or(rem.len() - n);
                for _ in 0..bad {
                    // Any byte >= 0x80 is `CC_ID` (identifier char) in SQLite's tokenizer,
                    // never `?` (`TK_VARIABLE`). Using `_` keeps `sqliters-syntax` aligned.
                    out.push('_');
                }
                rem = &rem[n + bad..];
            }
        }
    }
    debug_assert_eq!(out.len(), raw.len());
    out
}

/// [`prepare_tail`] over raw SQL bytes that may contain malformed UTF-8 inside string literals.
pub fn prepare_tail_bytes(db: Db<'_>, z_sql_bytes: &[u8]) -> (PrepareResult, usize) {
    if let Ok(s) = std::str::from_utf8(z_sql_bytes) {
        return prepare_tail(db, s);
    }
    let mut p = Parse::new_bytes(db, z_sql_bytes);
    p.adopt_schema_cache();
    begin_imposter(&mut p);
    tokenize::sqlite3_run_parser(&mut p);
    let tail = p.z_tail;
    (prepare_result(p), tail)
}

/// [`prepare`], also returning `pzTail`: the byte offset in `z_sql` of the first character
/// past the statement that was compiled.
pub fn prepare_tail(db: Db<'_>, z_sql: &str) -> (PrepareResult, usize) {
    let (r, tail, _) = prepare_with_tree_dump(db, z_sql, false);
    (r, tail)
}

/// Compile the internal `SELECT * FROM "<db>".sqlite_master WHERE ... ORDER BY rowid` of
/// `OP_ParseSchema` (`vdbe.c:7330-7341`), where `db->init.busy == 1` suppresses `OP_Transaction`
/// schema-cookie verification (`p5 = 0`) and authorizer checks while compiling a normal `SELECT`.
pub fn prepare_parse_schema_select(db: Db<'_>, z_sql: &str) -> PrepareResult {
    prepare_parse_schema_select_bytes(db, z_sql.as_bytes())
}

/// [`prepare_parse_schema_select`] over raw SQL bytes (preserving invalid UTF-8 in `WHERE`).
pub fn prepare_parse_schema_select_bytes(mut db: Db<'_>, z_sql_bytes: &[u8]) -> PrepareResult {
    db.x_auth = false;
    db.encoding_fixed = true;
    db.schema_not_loaded = false;
    let mut p = Parse::new_bytes(db, z_sql_bytes);
    p.adopt_schema_cache();
    build_tab::sqlite3_init(&mut p);
    tokenize::sqlite3_run_parser(&mut p);
    let mut res = prepare_result(p);
    if let PrepareResult::Program(ref mut prog) = res {
        for op in &mut prog.a_op {
            if op.opcode == sqliters_vdbe::opcodes::OP_Transaction {
                op.p5 = 0;
            }
        }
    }
    res
}

/// [`prepare_tail`] that also returns the tree dumps of [`treedump`] (verification aid).
pub fn prepare_with_tree_dump(db: Db<'_>, z_sql: &str, want_dump: bool) -> (PrepareResult, usize, Vec<String>) {
    let mut p = Parse::new_cached(db, z_sql);
    if want_dump {
        p.tree_dump = Some(Vec::new());
    }
    begin_imposter(&mut p);
    tokenize::sqlite3_run_parser(&mut p);
    let tail = p.z_tail;
    let dump = p.tree_dump.take().unwrap_or_default();
    (prepare_result(p), tail, dump)
}

/// [`prepare_tail`] that also returns the WHERE-clause term dump and the WhereLoop / path dump
/// of the query planner (verification aid; see `where_.rs`).
pub fn prepare_with_where_dump(db: Db<'_>, z_sql: &str) -> (PrepareResult, usize, Vec<String>) {
    let mut p = Parse::new_cached(db, z_sql);
    p.where_dump = Some(Vec::new());
    begin_imposter(&mut p);
    tokenize::sqlite3_run_parser(&mut p);
    let tail = p.z_tail;
    let dump = p.where_dump.take().unwrap_or_default();
    (prepare_result(p), tail, dump)
}

/// The schema objects of the connection as the generator loads them (verification aid: the
/// schema layer of the differential proof; see [`build_tab::schema_dump`]).
pub fn schema_dump(db: Db<'_>) -> Vec<String> {
    let mut p = Parse::new(db, "");
    build_tab::schema_dump(&mut p)
}

#[allow(dead_code)]
fn prepare_tail_plain(db: Db<'_>, z_sql: &str) -> (PrepareResult, usize) {
    let mut p = Parse::new(db, z_sql);
    p.adopt_schema_cache();
    begin_imposter(&mut p);
    tokenize::sqlite3_run_parser(&mut p);
    let tail = p.z_tail;
    (prepare_result(p), tail)
}

/// `sqlite3_test_control(SQLITE_TESTCTRL_IMPOSTER)` is on: C prepares the statement with
/// `db->init.busy`, `iDb`, `newTnum` and `imposterTable` as the test control set them, so a
/// CREATE TABLE only links the table into the schema it holds (sqlite3StartTable(),
/// sqlite3EndTable()). The port builds that schema from the connection's for each prepare:
/// it is loaded first, as `db->init.busy` keeps sqlite3ReadSchema() from loading it.
fn begin_imposter(p: &mut Parse) {
    let Some((i_db, tnum, on)) = p.db.imposter else { return };
    build_tab::sqlite3_init(p);
    // "db->init.busy = db->init.imposterTable = va_arg(ap,int)"
    p.db.init_busy = on != 0;
    p.db.init_busy_alter = on == 2;
    p.init_i_db = i_db;
    p.init_new_tnum = tnum;
    p.init_imposter = on != 0;
    p.init_imposter_readonly = on >= 2;
}

fn prepare_result(mut p: Parse<'_>) -> PrepareResult {
    let r = prepare_result_of(&mut p);
    p.release_schema_cache();
    r
}

thread_local! {
    /// `Parse.checkSchema` of the last statement prepared on this thread (see [`take_check_schema`]).
    static CHECK_SCHEMA: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// `Parse.checkSchema` of the statements prepared since the last call, cleared by the call:
/// sqlite3Prepare() runs schemaIsValid() when the parser set it and `db->init.busy` is 0
/// (prepare.c:818-820), whatever became of the statement.
pub fn take_check_schema() -> bool {
    CHECK_SCHEMA.with(|c| c.replace(false))
}

/// [`take_check_schema`] without clearing it.
pub fn peek_check_schema() -> bool {
    CHECK_SCHEMA.with(|c| c.get())
}

/// Sets what [`take_check_schema`] reports; a nested prepare puts back what was pending before it.
pub fn set_check_schema(v: bool) {
    CHECK_SCHEMA.with(|c| c.set(v));
}

fn prepare_result_of(p: &mut Parse<'_>) -> PrepareResult {
    if p.check_schema && !p.db.init_busy {
        CHECK_SCHEMA.with(|c| c.set(true));
    }
    #[cfg(test)]
    for e in &p.init_errors {
        eprintln!("schema load: {e}");
    }
    #[cfg(not(test))]
    if !p.init_errors.is_empty() {
        static INITERR_ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if *INITERR_ON.get_or_init(|| std::env::var_os("SQLITERS_CG_INITERR").is_some()) {
            // Verification aid: the schema rows the generator could not load, and why.
            for e in &p.init_errors {
                eprintln!("schema load: {e}");
            }
        }
    }
    if sqliters_vdbe::vdbeaux::take_op_limit_hit() {
        // growOpArray(): an op array above SQLITE_LIMIT_VDBE_OP is an OOM fault
        return PrepareResult::Error { code: sqliteint::SQLITE_NOMEM, message: "out of memory".to_owned(), offset: -1 };
    }
    if sqliters_vdbe::vdbeaux::take_length_limit_hit() && p.z_err_msg.is_none() {
        // sqlite3ErrorToParser(db, SQLITE_TOOBIG)
        return PrepareResult::Error {
            code: sqliteint::SQLITE_TOOBIG,
            message: "string or blob too big".to_owned(),
            offset: -1,
        };
    }
    if let Some(why) = p.unsupported {
        return PrepareResult::Unsupported(why);
    }
    if p.z_err_msg.is_some() || (p.rc != sqliteint::SQLITE_OK && p.rc != sqliteint::SQLITE_DONE) {
        return PrepareResult::Error {
            code: p.rc,
            message: p.z_err_msg.clone().unwrap_or_else(|| "SQL logic error".to_owned()),
            offset: p.err_byte_offset,
        };
    }
    if !p.has_vdbe || p.rc != sqliteint::SQLITE_DONE {
        // An empty statement (only white space, comments or ";"): no program.
        return PrepareResult::Unsupported("empty statement");
    }
    PrepareResult::Program(Box::new(build::sqlite3_vdbe_make_ready(p)))
}

/// The `EXPLAIN` listing of a program as text lines `addr|opcode|p1|p2|p3|p4|p5|comment`
/// (the format of `sqlite3 -list`): used by the tests of this crate.
pub fn explain_text(prog: &Program) -> Vec<String> {
    explain_bytes(prog).iter().map(|l| String::from_utf8_lossy(l).into_owned()).collect()
}

/// [`explain_text`] with the exact bytes of the P4 column (the text of a blob literal need not
/// be valid UTF-8).
pub fn explain_bytes(prog: &Program) -> Vec<Vec<u8>> {
    prog.list_ops(1)
        .iter()
        .map(|(addr, op)| {
            let mut l = format!(
                "{}|{}|{}|{}|{}|",
                addr,
                sqliters_vdbe::opcodes::OPCODE_NAME[op.opcode as usize],
                op.p1,
                op.p2,
                op.p3
            )
            .into_bytes();
            if let Some(p4) = sqliters_vdbe::vdbeaux::sqlite3_vdbe_display_p4_bytes(op) {
                l.extend_from_slice(&p4);
            }
            l.extend_from_slice(format!("|{}|", op.p5).as_bytes());
            l
        })
        .collect()
}
