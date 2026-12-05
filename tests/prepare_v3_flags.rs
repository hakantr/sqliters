//! `sqlite3_prepare_v3()` flags (prepare.c:994-1011): the code generator's decisions that depend
//! on `Parse.prepFlags`. Expected results were taken from the C testfixture (trunk).

use sqliters::{
    Connection, ErrorCode, SQLITE_PREPARE_DONT_LOG, SQLITE_PREPARE_FROM_DDL, SQLITE_PREPARE_NO_VTAB,
    SQLITE_PREPARE_PERSISTENT,
};
use std::sync::Mutex;

fn setup() -> Connection {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(
        "CREATE VIRTUAL TABLE v USING fts4(x);
         CREATE TABLE tt(a);",
    )
    .unwrap();
    db
}

#[test]
fn no_vtab_hides_virtual_and_eponymous_tables() {
    let db = setup();
    // build.c:442,465
    let e = db.prepare_v3("SELECT * FROM v", SQLITE_PREPARE_NO_VTAB).err().unwrap();
    assert_eq!((e.code, e.message.as_str()), (ErrorCode::Error, "no such table: v"));
    let e = db
        .prepare_v3("SELECT * FROM pragma_table_info('tt')", SQLITE_PREPARE_NO_VTAB)
        .err()
        .unwrap();
    assert_eq!(e.message, "no such table: pragma_table_info");
    db.prepare_v3("SELECT * FROM v", 0).unwrap();
    db.prepare_v3("SELECT * FROM v", SQLITE_PREPARE_PERSISTENT).unwrap();
    db.prepare_v3("SELECT * FROM pragma_table_info('tt')", 0).unwrap();
    // the flags are kept for the statement's later prepares: an ordinary table is still found
    let mut st = db.prepare_v3("SELECT a FROM tt", SQLITE_PREPARE_NO_VTAB).unwrap();
    db.execute_batch("CREATE TABLE zz(b)").unwrap();
    assert!(st.step().is_ok());
}

#[test]
fn from_ddl_checks_function_and_vtab_risk() {
    let db = setup();
    db.execute_batch("PRAGMA trusted_schema=0").unwrap();
    // expr.c:1310: a function that is not SQLITE_INNOCUOUS is unusable while trusted_schema=0
    db.create_scalar_function("myfunc", 1, sqliters::FunctionFlags::default(), |a| Ok(a[0].clone().into()))
        .unwrap();
    assert!(db.prepare_v3("SELECT myfunc(1)", 0).is_ok());
    let e = db.prepare_v3("SELECT myfunc(1)", SQLITE_PREPARE_FROM_DDL).err().unwrap();
    assert_eq!(e.message, "unsafe use of myfunc()");
}

#[test]
fn dont_log_suppresses_the_parse_error_log() {
    static LOG: Mutex<Vec<String>> = Mutex::new(Vec::new());
    sqliters_types::log::config_log(Some(std::sync::Arc::new(|_, m: &str| LOG.lock().unwrap().push(m.to_owned()))));
    let db = setup();
    assert!(db.prepare_v3("SELEC 1", 0).is_err());
    assert!(db.prepare_v3("SELEC 2", SQLITE_PREPARE_DONT_LOG).is_err());
    sqliters_types::log::config_log(None);
    let log: Vec<String> = LOG.lock().unwrap().iter().filter(|m| m.contains("\"SELEC ")).cloned().collect();
    assert_eq!(log, vec!["near \"SELEC\": syntax error in \"SELEC 1\"".to_owned()]);
}
