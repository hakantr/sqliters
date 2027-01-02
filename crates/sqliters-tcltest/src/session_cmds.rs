//! The Tcl commands of `ext/session/test_session.c` (`SQLITE_TEST` + `SQLITE_ENABLE_SESSION`):
//! `sqlite3session`, the session object commands, `sqlite3changeset_start` and its iterator
//! commands, `sqlite3session_foreach`, `sqlite3changeset_invert`, `sql_exec_changeset` and
//! `sqlite3session_config`. Line numbers in the comments are those of `test_session.c`.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::sync::Arc;

use sqliters_core::Connection;
use sqliters_core::session::{
    rebaser::Rebaser,
    changegroup::{Changegroup, SQLITE_CHANGEGROUP_CONFIG_PATCHSET, changeset_concat, changeset_concat_strm},
    apply::{
        SQLITE_CHANGESET_ABORT, SQLITE_CHANGESET_CONFLICT, SQLITE_CHANGESET_CONSTRAINT, SQLITE_CHANGESET_DATA,
        SQLITE_CHANGESET_FOREIGN_KEY, SQLITE_CHANGESET_NOTFOUND, SQLITE_CHANGESET_OMIT, SQLITE_CHANGESET_REPLACE,
        SQLITE_CHANGESETAPPLY_FKNOACTION, SQLITE_CHANGESETAPPLY_IGNORENOOP, SQLITE_CHANGESETAPPLY_INVERT,
        SQLITE_CHANGESETAPPLY_NOSAVEPOINT, SQLITE_CHANGESETAPPLY_NOUPDATELOOP, changeset_apply_v23,
    },
    ChangesetIter, Session, SessionInput, XInput, changeset_invert, session_changeset_invert,
    record::{SQLITE_SESSION_OBJCONFIG_ROWID, SQLITE_SESSION_OBJCONFIG_SIZE},
};
use sqliters_types::Value;

use crate::harness::{SharedHost, eval_global_in_active_interp, format_tcl_double, sqlite_err_name};
use crate::interp::{TclControl, TclInterp, TclResult};
use crate::list::{format_list, parse_list};

/// `SESSION_STREAM_TCL_VAR` (line 155)
const SESSION_STREAM_TCL_VAR: &str = "sqlite3session_streams";

const SQLITE_OK: i32 = 0;
const SQLITE_ERROR: i32 = 1;

/// `TestSession` (line 24)
struct TestSession {
    session: Option<Session>,
    conn: Arc<Connection>,
    filter_script: Option<String>,
}

/// `TestChangeIter` (line 1949)
struct TestChangeIter {
    iter: Option<ChangesetIter>,
}

thread_local! {
    static REBASERS: RefCell<HashMap<u64, Rebaser>> = RefCell::new(HashMap::new());
    static GROUPS: RefCell<HashMap<u64, Changegroup>> = RefCell::new(HashMap::new());
    static SESSIONS: RefCell<HashMap<u64, TestSession>> = RefCell::new(HashMap::new());
    static ITERS: RefCell<HashMap<u64, TestChangeIter>> = RefCell::new(HashMap::new());
    static NEXT_ID: Cell<u64> = const { Cell::new(1) };
    static NEXT_ITER_CMD: Cell<u32> = const { Cell::new(1) };
}

fn next_id() -> u64 {
    NEXT_ID.with(|n| {
        let v = n.get();
        n.set(v + 1);
        v
    })
}

fn err<T>(msg: String) -> TclResult<T> {
    Err(TclControl::Error(msg))
}

/// The bytes of a Tcl byte array (one character per byte)
fn bytes_of(s: &str) -> Vec<u8> {
    s.chars().map(|c| c as u32 as u8).collect()
}

fn tcl_bytes(b: &[u8]) -> String {
    b.iter().copied().map(char::from).collect()
}

/// `test_tcl_integer()` (line 162)
fn test_tcl_integer(interp: &TclInterp, var: &str) -> i32 {
    interp.get_var(&format!("::{var}")).ok().and_then(|v| v.trim().parse::<i32>().ok()).unwrap_or(0)
}

/// `test_session_error()` (line 173)
fn test_session_error<T>(rc: i32, z_err: Option<String>) -> TclResult<T> {
    let mut m = sqlite_err_name(rc).to_owned();
    if let Some(z) = z_err {
        m.push_str(" - ");
        m.push_str(&z);
    }
    err(m)
}

fn wrong_args<T>(prefix: &str, msg: &str) -> TclResult<T> {
    if msg.is_empty() {
        err(format!("wrong # args: should be \"{prefix}\""))
    } else {
        err(format!("wrong # args: should be \"{prefix} {msg}\""))
    }
}

/// `Tcl_GetIndexFromObjStruct()` with flags 0: an exact name or a unique prefix.
fn get_index(sub: &str, names: &[&str], what: &str) -> TclResult<usize> {
    if let Some(i) = names.iter().position(|n| *n == sub) {
        return Ok(i);
    }
    let hits: Vec<usize> =
        names.iter().enumerate().filter(|(_, n)| !sub.is_empty() && n.starts_with(sub)).map(|(i, _)| i).collect();
    if hits.len() == 1 {
        return Ok(hits[0]);
    }
    let mut m = format!("{} {what} \"{sub}\": must be ", if hits.len() > 1 { "ambiguous" } else { "bad" });
    for (i, n) in names.iter().enumerate() {
        if i + 1 == names.len() && i > 0 {
            m.push_str(if names.len() > 2 { ", or " } else { " or " });
        } else if i > 0 {
            m.push_str(", ");
        }
        m.push_str(n);
    }
    err(m)
}

/// `Tcl_GetBooleanFromObj()`
fn get_bool(s: &str) -> TclResult<bool> {
    match s.to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" | "t" | "y" => Ok(true),
        "0" | "false" | "no" | "off" | "f" | "n" => Ok(false),
        other => match other.parse::<f64>() {
            Ok(v) => Ok(v != 0.0),
            Err(_) => err(format!("expected boolean value but got \"{s}\"")),
        },
    }
}

fn get_int(s: &str) -> TclResult<i32> {
    crate::expr::parse_tcl_int(s.trim())
        .map(|v| v as i32)
        .ok_or_else(|| TclControl::Error(format!("expected integer but got \"{s}\"")))
}

fn parse_bool(s: &str) -> Option<bool> {
    match s.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        other => other.parse::<f64>().ok().map(|f| f != 0.0),
    }
}

/// `testStreamInput()` (line 836) over a copy of the changeset: `nStream` bytes at a time.
fn test_stream_input(data: Vec<u8>, n_stream: i32) -> XInput {
    let mut i_data = 0usize;
    Box::new(move |buf: &mut [u8]| {
        let n_req = buf.len();
        let n_rem = data.len() - i_data;
        let n_ret = (n_stream.max(0) as usize).min(n_req).min(n_rem);
        buf[..n_ret].copy_from_slice(&data[i_data..i_data + n_ret]);
        i_data += n_ret;
        (SQLITE_OK, n_ret)
    })
}

/// `test_append_value()` (line 490)
fn test_append_value(list: &mut Vec<String>, v: Option<&Value>) {
    match v {
        None => {
            list.push(String::new());
            list.push(String::new());
        }
        Some(v) => {
            let (t, s) = match v {
                Value::Null => ("n", String::new()),
                Value::Integer(i) => ("i", i.to_string()),
                Value::Real(r) => ("f", format_tcl_double(*r)),
                Value::Text(s) => ("t", s.clone()),
                Value::RawText(b) => ("t", tcl_bytes(b)),
                Value::Blob(b) => ("b", tcl_bytes(b)),
            };
            list.push(t.to_owned());
            list.push(s);
        }
    }
}

/// `testIterData()` (line 526)
fn test_iter_data(it: &ChangesetIter) -> String {
    let (z_tab, n_col, op, b_indirect) = it.op();
    let mut var = vec![
        match op {
            sqliters_core::session::SQLITE_INSERT => "INSERT",
            sqliters_core::session::SQLITE_UPDATE => "UPDATE",
            _ => "DELETE",
        }
        .to_owned(),
        z_tab.to_owned(),
        (b_indirect as i32).to_string(),
    ];
    var.push(it.pk().iter().take(n_col).map(|&b| if b != 0 { 'X' } else { '.' }).collect());
    let mut old = Vec::new();
    if op != sqliters_core::session::SQLITE_INSERT {
        for i in 0..n_col {
            test_append_value(&mut old, it.old(i as i32).ok().flatten());
        }
    }
    let mut new = Vec::new();
    if op != sqliters_core::session::SQLITE_DELETE {
        for i in 0..n_col {
            test_append_value(&mut new, it.new_value(i as i32).ok().flatten());
        }
    }
    var.push(format_list(&old));
    var.push(format_list(&new));
    format_list(&var)
}

fn db_conn(host: &SharedHost, name: &str) -> TclResult<Arc<Connection>> {
    match crate::harness::resolve_db_conn_and_cmd_name(host, name) {
        Ok((_, conn, _)) => Ok(conn),
        Err(_) => err(format!("no such handle: {name}")),
    }
}

/// The static commands.
pub(crate) fn dispatch_builtin(
    host: &SharedHost,
    interp: &mut TclInterp,
    cmd: &str,
    args: &[String],
) -> TclResult<String> {
    match cmd.strip_prefix("::").unwrap_or(cmd) {
        "sqlite3session" => cmd_sqlite3session(host, cmd, args),
        "sqlite3changeset_start" => cmd_changeset_start(host, interp, cmd, args),
        "sqlite3session_foreach" => cmd_session_foreach(interp, cmd, args),
        "sqlite3changeset_invert" => cmd_changeset_invert(interp, cmd, args),
        "sql_exec_changeset" => cmd_sql_exec_changeset(host, interp, cmd, args),
        "sqlite3session_config" => cmd_session_config(cmd, args),
        "sqlite3changegroup" => cmd_sqlite3changegroup(host, cmd, args),
        "sqlite3rebaser_create" => cmd_rebaser_create(host, cmd, args),
        "test_changeset" => cmd_test_changeset(cmd, args),
        "sqlite3changeset_concat" => cmd_changeset_concat(interp, cmd, args),
        "sqlite3changeset_apply" => cmd_changeset_apply(host, interp, cmd, 1, args),
        "sqlite3changeset_apply_v2" => cmd_changeset_apply(host, interp, cmd, 2, args),
        "sqlite3changeset_apply_v3" => cmd_changeset_apply(host, interp, cmd, 3, args),
        "sqlite3changeset_apply_replace_all" => cmd_apply_replace_all(host, cmd, args),
        _ => err(format!("invalid command name \"{cmd}\"")),
    }
}

/// `test_sqlite3session()` (line 427): `sqlite3session CMD DB-HANDLE DB-NAME`
fn cmd_sqlite3session(host: &SharedHost, cmd: &str, args: &[String]) -> TclResult<String> {
    let [name, db, z_db] = args else {
        return wrong_args(cmd, "CMD DB-HANDLE DB-NAME");
    };
    let conn = db_conn(host, db)?;
    let session = match Session::create(&conn, z_db) {
        Ok(s) => s,
        Err(rc) => return test_session_error(rc, None),
    };
    // Query the SQLITE_SESSION_OBJCONFIG_SIZE option to ensure that it is clear by default.
    // Then set it.
    let mut i_arg = -1;
    session.object_config(SQLITE_SESSION_OBJCONFIG_SIZE, &mut i_arg);
    i_arg = 1;
    session.object_config(SQLITE_SESSION_OBJCONFIG_SIZE, &mut i_arg);
    let id = next_id();
    SESSIONS.with(|s| {
        s.borrow_mut().insert(id, TestSession { session: Some(session), conn, filter_script: None });
    });
    crate::harness::register_session_cmd(host, name, id);
    Ok(name.clone())
}

/// The destructor `test_session_del()` (line 415)
pub(crate) fn destroy_session(id: u64) {
    if let Some(mut t) = SESSIONS.with(|s| s.borrow_mut().remove(&id))
        && let Some(session) = t.session.take()
    {
        session.delete(&t.conn);
    }
}

/// The destructor `test_iter_del()` (line 1958)
pub(crate) fn destroy_iter(id: u64) {
    ITERS.with(|s| s.borrow_mut().remove(&id));
}

fn with_session<R>(id: u64, f: impl FnOnce(&Session, &Arc<Connection>) -> R) -> R {
    SESSIONS.with(|s| {
        let s = s.borrow();
        let t = s.get(&id).expect("session object");
        f(t.session.as_ref().expect("live session"), &t.conn)
    })
}

/// `test_session_cmd()` (line 241)
pub(crate) fn session_method(
    host: &SharedHost,
    interp: &mut TclInterp,
    cmd: &str,
    id: u64,
    args: &[String],
) -> TclResult<String> {
    const SUBS: &[(&str, usize, &str)] = &[
        ("attach", 1, "TABLE"),
        ("changeset", 0, ""),
        ("delete", 0, ""),
        ("enable", 1, "BOOL"),
        ("indirect", 1, "BOOL"),
        ("isempty", 0, ""),
        ("table_filter", 1, "SCRIPT"),
        ("patchset", 0, ""),
        ("diff", 2, "FROMDB TBL"),
        ("memory_used", 0, ""),
        ("changeset_size", 0, ""),
        ("object_config", 2, "OPTION INTEGER"),
    ];
    let Some(sub) = args.first() else {
        return wrong_args(cmd, "SUBCOMMAND ...");
    };
    let names: Vec<&str> = SUBS.iter().map(|s| s.0).collect();
    let i_sub = get_index(sub, &names, "sub-command")?;
    if args.len() != 1 + SUBS[i_sub].1 {
        return wrong_args(&format!("{cmd} {sub}"), SUBS[i_sub].2);
    }
    let a = &args[1..];
    match i_sub {
        0 => {
            // attach
            let z = if a[0] == "*" { None } else { Some(a[0].as_str()) };
            let rc = with_session(id, |s, _| s.attach(z));
            if rc != SQLITE_OK {
                return test_session_error(rc, None);
            }
            Ok(String::new())
        }
        1 | 7 => {
            // changeset, patchset
            let strm = test_tcl_integer(interp, SESSION_STREAM_TCL_VAR) != 0;
            let r = with_session(id, |s, conn| {
                if strm {
                    let mut out = Vec::new();
                    let rc = {
                        let mut f = |d: &[u8]| {
                            out.extend_from_slice(d);
                            SQLITE_OK
                        };
                        if i_sub == 7 { s.patchset_strm(conn, &mut f) } else { s.changeset_strm(conn, &mut f) }
                    };
                    if rc == SQLITE_OK { Ok(out) } else { Err(rc) }
                } else if i_sub == 7 {
                    s.patchset(conn)
                } else {
                    s.changeset(conn)
                }
            });
            match r {
                Ok(b) => {
                    interp.last_result_is_bytearray = true;
                    Ok(tcl_bytes(&b))
                }
                Err(rc) => test_session_error(rc, None),
            }
        }
        2 => {
            // delete
            crate::harness::delete_host_cmd_if_exists(host, interp, cmd);
            Ok(String::new())
        }
        3 | 4 => {
            let val = get_int(&a[0])?;
            let r = with_session(id, |s, _| if i_sub == 3 { s.enable(val) } else { s.indirect(val) });
            Ok(if r != 0 { "1" } else { "0" }.to_owned())
        }
        5 => Ok(if with_session(id, |s, _| s.isempty()) { "1" } else { "0" }.to_owned()),
        6 => {
            // table_filter
            let script = a[0].clone();
            SESSIONS.with(|s| {
                if let Some(t) = s.borrow_mut().get_mut(&id) {
                    t.filter_script = Some(script.clone());
                }
            });
            with_session(id, |s, _| {
                s.table_filter(Some(std::sync::Arc::new(move |z_tbl: &str| test_table_filter(&script, z_tbl))))
            });
            Ok(String::new())
        }
        8 => {
            let (rc, z_err) = with_session(id, |s, conn| s.diff(conn, &a[0], &a[1]));
            if rc != SQLITE_OK {
                return test_session_error(rc, z_err);
            }
            Ok(String::new())
        }
        9 => Ok(with_session(id, |s, _| s.memory_used()).to_string()),
        10 => Ok(with_session(id, |s, _| s.changeset_size()).to_string()),
        _ => {
            // object_config
            let opt = get_index(&a[0], &["size", "rowid"], "option")?;
            let op = if opt == 0 { SQLITE_SESSION_OBJCONFIG_SIZE } else { SQLITE_SESSION_OBJCONFIG_ROWID };
            let mut i_arg = get_int(&a[1])?;
            let rc = with_session(id, |s, _| s.object_config(op, &mut i_arg));
            if rc != SQLITE_OK {
                return Ok(sqlite_err_name(rc).to_owned());
            }
            Ok(i_arg.to_string())
        }
    }
}

/// `test_table_filter()` (line 183)
fn test_table_filter(script: &str, z_tbl: &str) -> bool {
    let mut words = parse_list(script).unwrap_or_else(|_| vec![script.to_owned()]);
    words.push(z_tbl.to_owned());
    match eval_global_in_active_interp(&format_list(&words)) {
        Some((Ok(r), _)) => parse_bool(&r).unwrap_or(false),
        _ => false,
    }
}

/// `test_sqlite3changeset_start()` (line 2007)
fn cmd_changeset_start(host: &SharedHost, interp: &mut TclInterp, cmd: &str, args: &[String]) -> TclResult<String> {
    let _ = host;
    let is_invert = args.len() == 2 && {
        let z = &args[0];
        z.len() >= 2 && "-invert".starts_with(&z.to_ascii_lowercase())
    };
    if args.len() != 1 && !(args.len() == 2 && is_invert) {
        return wrong_args(cmd, "?-invert? CHANGESET");
    }
    let cs = bytes_of(&args[args.len() - 1]);
    let flags = if is_invert { sqliters_core::session::SQLITE_CHANGESETSTART_INVERT } else { 0 };
    let n_stream = test_tcl_integer(interp, SESSION_STREAM_TCL_VAR);
    let it = if n_stream != 0 {
        ChangesetIter::start_v2_strm(test_stream_input(cs, n_stream), flags)
    } else {
        ChangesetIter::start_v2(&cs, flags)
    };
    let it = match it {
        Ok(it) => it,
        Err(rc) => return err(format!("error in sqlite3changeset_start_v2() - {rc}")),
    };
    let id = next_id();
    ITERS.with(|i| i.borrow_mut().insert(id, TestChangeIter { iter: Some(it) }));
    let n = NEXT_ITER_CMD.with(|n| {
        let v = n.get();
        n.set(v + 1);
        v
    });
    let name = format!("csiter{n}");
    crate::harness::register_session_iter_cmd(host, &name, id);
    Ok(name)
}

/// `test_iter_cmd()` (line 1966)
pub(crate) fn iter_method(
    host: &SharedHost,
    interp: &mut TclInterp,
    cmd: &str,
    id: u64,
    args: &[String],
) -> TclResult<String> {
    let Some(sub) = args.first() else {
        return wrong_args(cmd, "CMD");
    };
    let i_sub = get_index(sub, &["next", "data", "finalize", "new_double", "old_double"], "sub-command")?;
    match i_sub {
        0 => {
            let rc = ITERS.with(|i| i.borrow_mut().get_mut(&id).and_then(|t| t.iter.as_mut()).map(|it| it.next()));
            Ok(sqlite_err_name(rc.unwrap_or(SQLITE_ERROR)).to_owned())
        }
        1 => Ok(ITERS.with(|i| {
            i.borrow().get(&id).and_then(|t| t.iter.as_ref()).map(test_iter_data).unwrap_or_default()
        })),
        2 => {
            let it = ITERS.with(|i| i.borrow_mut().get_mut(&id).and_then(|t| t.iter.take()));
            let rc = it.map(|it| it.finalize()).unwrap_or(SQLITE_OK);
            crate::harness::delete_host_cmd_if_exists(host, interp, cmd);
            Ok(sqlite_err_name(rc).to_owned())
        }
        _ => {
            // test_session.c:1992-2019 (trunk be3b193): CMD new_double|old_double ICOL
            if args.len() != 2 {
                return wrong_args(&format!("{cmd} {sub}"), "ICOL");
            }
            let i_col = get_int(&args[1])?;
            let res = ITERS.with(|i| {
                let map = i.borrow();
                let Some(it) = map.get(&id).and_then(|t| t.iter.as_ref()) else {
                    return Err(SQLITE_ERROR);
                };
                let val_res = if i_sub == 3 { it.new_value(i_col) } else { it.old(i_col) };
                val_res.map(|opt| opt.map(Value::to_real_lossy))
            });
            match res {
                Err(rc) => err(sqlite_err_name(rc).to_owned()),
                Ok(Some(r)) => Ok(format_tcl_double(r)),
                Ok(None) => Ok(String::new()),
            }
        }
    }
}

/// `test_sqlite3session_foreach()` (line 1212)
fn cmd_session_foreach(interp: &mut TclInterp, cmd: &str, args: &[String]) -> TclResult<String> {
    let mut args = args;
    let mut is_check_next = false;
    let mut is_invert = false;
    while !args.is_empty() {
        let z = &args[0];
        if !z.starts_with('-') {
            break;
        }
        let l = z.to_ascii_lowercase();
        if z.len() <= 7 && "-invert".starts_with(&l) {
            is_invert = true;
        } else if z.len() <= 5 && "-next".starts_with(&l) {
            is_check_next = true;
        } else {
            break;
        }
        args = &args[1..];
    }
    let [var, cs, script] = args else {
        return wrong_args(cmd, "?-next? ?-invert? VARNAME CHANGESET SCRIPT");
    };
    let cs = bytes_of(cs);
    let n_stream = test_tcl_integer(interp, SESSION_STREAM_TCL_VAR);
    let flags = if is_invert { sqliters_core::session::SQLITE_CHANGESETSTART_INVERT } else { 0 };
    let it = if n_stream == 0 {
        ChangesetIter::start_v2(&cs, flags)
    } else {
        ChangesetIter::start_v2_strm(test_stream_input(cs, n_stream), flags)
    };
    let mut it = match it {
        Ok(it) => it,
        Err(rc) => return test_session_error(rc, None),
    };
    while it.next() == sqliters_core::session::SQLITE_ROW {
        let data = test_iter_data(&it);
        let _ = interp.set_var(var, data);
        match interp.eval(script) {
            Ok(_) | Err(TclControl::Continue) => {}
            Err(TclControl::Break) => {
                it.finalize();
                return Ok(String::new());
            }
            Err(e) => {
                it.finalize();
                return Err(e);
            }
        }
    }
    if is_check_next {
        let _ = it.next();
    }
    let rc = it.finalize();
    if rc != SQLITE_OK {
        return test_session_error(rc, None);
    }
    Ok(String::new())
}

/// `test_sqlite3changeset_invert()` (line 1086)
fn cmd_changeset_invert(interp: &mut TclInterp, cmd: &str, args: &[String]) -> TclResult<String> {
    let [cs] = args else {
        return wrong_args(cmd, "CHANGESET");
    };
    let data = bytes_of(cs);
    let n_stream = test_tcl_integer(interp, SESSION_STREAM_TCL_VAR);
    let r = if n_stream != 0 {
        let mut out = Vec::new();
        let mut input = SessionInput::from_stream(test_stream_input(data, n_stream));
        let rc = {
            let mut f = |d: &[u8]| {
                out.extend_from_slice(d);
                SQLITE_OK
            };
            session_changeset_invert(&mut input, Some(&mut f)).0
        };
        if rc == SQLITE_OK { Ok(out) } else { Err(rc) }
    } else {
        changeset_invert(&data)
    };
    match r {
        Ok(b) => {
            interp.last_result_is_bytearray = true;
            Ok(tcl_bytes(&b))
        }
        Err(rc) => test_session_error(rc, None),
    }
}

/// `test_sql_exec_changeset()` (line 119) over `sql_exec_changeset()` (line 78)
fn cmd_sql_exec_changeset(host: &SharedHost, interp: &mut TclInterp, cmd: &str, args: &[String]) -> TclResult<String> {
    let [db, z_sql] = args else {
        return wrong_args(cmd, "DB SQL");
    };
    let conn = db_conn(host, db)?;
    let session = match Session::create(&conn, "main") {
        Ok(s) => s,
        Err(rc) => return test_session_error(rc, None),
    };
    let mut val = 1;
    session.object_config(SQLITE_SESSION_OBJCONFIG_ROWID, &mut val);
    let mut rc = session.attach(None);
    if rc == SQLITE_OK {
        // (SQL functions may be Tcl procedures of this interpreter)
        let _scope = crate::harness::enter_interp_scope(interp);
        rc = match conn.execute_batch(z_sql) {
            Ok(()) => SQLITE_OK,
            Err(e) => e.extended_code & 0xff,
        };
    }
    let mut out = Vec::new();
    if rc == SQLITE_OK {
        match session.changeset(&conn) {
            Ok(b) => out = b,
            Err(r) => rc = r,
        }
    }
    session.delete(&conn);
    if rc != SQLITE_OK {
        return err("error in sql_exec_changeset()".to_owned());
    }
    interp.last_result_is_bytearray = true;
    Ok(tcl_bytes(&out))
}

/// `test_sqlite3session_config()` (line 1540)
fn cmd_session_config(cmd: &str, args: &[String]) -> TclResult<String> {
    let [sub, val] = args else {
        return wrong_args(cmd, "OP VALUE");
    };
    let i_sub = get_index(sub, &["strm_size", "invalid"], "sub-command")?;
    let mut i_val = get_int(val)?;
    // sqlite3session_config() (line 7381)
    if i_sub == 0 {
        if i_val > 0 {
            sqliters_core::session::set_strm_chunk_size(i_val as usize);
        }
        i_val = sqliters_core::session::strm_chunk_size() as i32;
    } else {
        return test_session_error(sqliters_core::session::SQLITE_MISUSE, None);
    }
    Ok(i_val.to_string())
}

/// `testStreamInput()`-backed input or an in-memory one, as `testSqlite3changesetApply()` picks
fn test_input(data: Vec<u8>, n_stream: i32) -> SessionInput {
    if n_stream == 0 {
        SessionInput::from_bytes(&data)
    } else {
        SessionInput::from_stream(test_stream_input(data, n_stream))
    }
}

/// `test_filter_handler()` (line 589)
fn test_filter_handler(script: &str, z_tab: &str) -> bool {
    let mut words = parse_list(script).unwrap_or_else(|_| vec![script.to_owned()]);
    words.push(z_tab.to_owned());
    match eval_global_in_active_interp(&format_list(&words)) {
        Some((Ok(r), _)) => crate::expr::parse_tcl_int(r.trim()).map(|v| v as i32).unwrap_or(1) != 0,
        _ => true,
    }
}

/// `test_filter_v3_handler()` (line 612)
fn test_filter_v3_handler(script: &str, it: &ChangesetIter) -> bool {
    let mut words = parse_list(script).unwrap_or_else(|_| vec![script.to_owned()]);
    words.push(test_iter_data(it));
    match eval_global_in_active_interp(&format_list(&words)) {
        Some((Ok(r), _)) => crate::expr::parse_tcl_int(r.trim()).map(|v| v as i32).unwrap_or(1) != 0,
        _ => true,
    }
}

/// `test_conflict_handler()` (line 635)
fn test_conflict_handler(script: &str, e_conf: i32, it: &ChangesetIter) -> i32 {
    let mut words = parse_list(script).unwrap_or_else(|_| vec![script.to_owned()]);
    let (z_tab, n_col, op, _) = it.op();
    if e_conf == SQLITE_CHANGESET_FOREIGN_KEY {
        words.push("FOREIGN_KEY".to_owned());
        words.push(it.fk_conflicts().unwrap_or(0).to_string());
    } else {
        words.push(
            match op {
                sqliters_core::session::SQLITE_INSERT => "INSERT",
                sqliters_core::session::SQLITE_UPDATE => "UPDATE",
                _ => "DELETE",
            }
            .to_owned(),
        );
        words.push(z_tab.to_owned());
        words.push(
            match e_conf {
                SQLITE_CHANGESET_DATA => "DATA",
                SQLITE_CHANGESET_NOTFOUND => "NOTFOUND",
                SQLITE_CHANGESET_CONFLICT => "CONFLICT",
                SQLITE_CHANGESET_CONSTRAINT => "CONSTRAINT",
                _ => "",
            }
            .to_owned(),
        );
        if op != sqliters_core::session::SQLITE_INSERT {
            let mut old = Vec::new();
            for i in 0..n_col {
                test_append_value(&mut old, it.old(i as i32).ok().flatten());
            }
            words.push(format_list(&old));
        }
        if op != sqliters_core::session::SQLITE_DELETE {
            let mut new = Vec::new();
            for i in 0..n_col {
                test_append_value(&mut new, it.new_value(i as i32).ok().flatten());
            }
            words.push(format_list(&new));
        }
        // If this is a CHANGESET_DATA or CHANGESET_CONFLICT conflict, append the conflicting row.
        if e_conf == SQLITE_CHANGESET_DATA || e_conf == SQLITE_CHANGESET_CONFLICT {
            let mut c = Vec::new();
            for i in 0..n_col {
                test_append_value(&mut c, it.conflict_value(i as i32).ok().flatten());
            }
            words.push(format_list(&c));
        }
    }
    match eval_global_in_active_interp(&format_list(&words)) {
        Some((Ok(r), _)) => match r.as_str() {
            "OMIT" | "" => SQLITE_CHANGESET_OMIT,
            "REPLACE" => SQLITE_CHANGESET_REPLACE,
            "ABORT" => SQLITE_CHANGESET_ABORT,
            other => crate::expr::parse_tcl_int(other.trim()).map(|v| v as i32).unwrap_or(0),
        },
        _ => 0,
    }
}

/// `testSqlite3changesetApply()` (line 882)
fn cmd_changeset_apply(
    host: &SharedHost,
    interp: &mut TclInterp,
    cmd: &str,
    i_version: i32,
    args: &[String],
) -> TclResult<String> {
    let n_stream = test_tcl_integer(interp, SESSION_STREAM_TCL_VAR);
    let mut flags = 0;
    let mut args = args;
    if i_version == 2 || i_version == 3 {
        while let Some(z1) = args.first() {
            let n = z1.len();
            let l = z1.to_ascii_lowercase();
            if n > 3 && n <= 12 && "-nosavepoint".starts_with(&l) {
                flags |= SQLITE_CHANGESETAPPLY_NOSAVEPOINT;
            } else if n > 3 && n <= 9 && "-noaction".starts_with(&l) {
                flags |= SQLITE_CHANGESETAPPLY_FKNOACTION;
            } else if n > 2 && n <= 7 && "-invert".starts_with(&l) {
                flags |= SQLITE_CHANGESETAPPLY_INVERT;
            } else if n > 2 && n <= 11 && "-ignorenoop".starts_with(&l) {
                flags |= SQLITE_CHANGESETAPPLY_IGNORENOOP;
            } else if n > 3 && n <= 13 && "-noupdateloop".starts_with(&l) {
                flags |= SQLITE_CHANGESETAPPLY_NOUPDATELOOP;
            } else {
                break;
            }
            args = &args[1..];
        }
    }
    if args.len() != 3 && args.len() != 4 {
        let z_msg = if i_version == 2 || i_version == 3 {
            "?-nosavepoint? ?-inverse? ?-ignorenoop? DB CHANGESET CONFLICT-SCRIPT ?FILTER-SCRIPT?"
        } else {
            "DB CHANGESET CONFLICT-SCRIPT ?FILTER-SCRIPT?"
        };
        return wrong_args(cmd, z_msg);
    }
    let conn = db_conn(host, &args[0])?;
    let data = bytes_of(&args[1]);
    let conflict_script = args[2].clone();
    let filter_script = args.get(3).cloned();
    let mut x_conflict = |e: i32, it: &ChangesetIter| test_conflict_handler(&conflict_script, e, it);
    let mut f_tab;
    let mut f_iter;
    let (x_filter, x_filter_iter): (
        Option<&mut dyn FnMut(&str) -> bool>,
        Option<&mut dyn FnMut(&ChangesetIter) -> bool>,
    ) = match (&filter_script, i_version) {
        (Some(fs), 3) => {
            f_iter = |it: &ChangesetIter| test_filter_v3_handler(fs, it);
            (None, Some(&mut f_iter))
        }
        (Some(fs), _) => {
            f_tab = |t: &str| test_filter_handler(fs, t);
            (Some(&mut f_tab), None)
        }
        (None, _) => (None, None),
    };
    let (rc, rebase, z_err) = {
        // (the conflict and filter scripts run in this interpreter)
        let _scope = crate::harness::enter_interp_scope(interp);
        changeset_apply_v23(
            &conn,
            test_input(data, n_stream),
            x_filter,
            x_filter_iter,
            &mut x_conflict,
            i_version == 2 || i_version == 3,
            flags,
        )
    };
    // sqlite3_set_errmsg(db, rc, sApply.zErr) (sqlite3session.c 5947)
    crate::harness::set_db_error_by_conn(host, &args[0], rc, z_err.clone());
    if rc != SQLITE_OK {
        return test_session_error(rc, None);
    }
    if let Some(r) = rebase
        && (i_version == 2 || i_version == 3)
    {
        interp.last_result_is_bytearray = true;
        return Ok(tcl_bytes(&r));
    }
    Ok(String::new())
}

/// `test_sqlite3changeset_apply_replace_all()` (line 1050) with `replace_handler()` (line 802)
fn cmd_apply_replace_all(host: &SharedHost, cmd: &str, args: &[String]) -> TclResult<String> {
    let [db, cs] = args else {
        return wrong_args(cmd, "DB CHANGESET");
    };
    let conn = db_conn(host, db)?;
    let mut x_conflict = |e: i32, _it: &ChangesetIter| {
        if e == SQLITE_CHANGESET_DATA { SQLITE_CHANGESET_REPLACE } else { SQLITE_CHANGESET_OMIT }
    };
    let (rc, _, z_err) = changeset_apply_v23(
        &conn,
        SessionInput::from_bytes(&bytes_of(cs)),
        None,
        None,
        &mut x_conflict,
        false,
        0,
    );
    crate::harness::set_db_error_by_conn(host, db, rc, z_err);
    if rc != SQLITE_OK {
        return test_session_error(rc, None);
    }
    Ok(String::new())
}

/// `test_sqlite3changegroup()` (line 1916)
fn cmd_sqlite3changegroup(host: &SharedHost, cmd: &str, args: &[String]) -> TclResult<String> {
    let [name] = args else {
        return wrong_args(cmd, "CMD");
    };
    let grp = match Changegroup::new() {
        Ok(g) => g,
        Err(rc) => return test_session_error(rc, None),
    };
    let id = next_id();
    GROUPS.with(|g| g.borrow_mut().insert(id, grp));
    crate::harness::register_changegroup_cmd(host, name, id);
    Ok(name.clone())
}

/// The destructor `test_changegroup_del()` (line 1590)
pub(crate) fn destroy_changegroup(id: u64) {
    GROUPS.with(|g| g.borrow_mut().remove(&id));
}

/// `test_changegroup_cmd()` (line 1613)
pub(crate) fn changegroup_method(
    host: &SharedHost,
    interp: &mut TclInterp,
    cmd: &str,
    id: u64,
    args: &[String],
) -> TclResult<String> {
    const SUBS: &[(&str, usize, &str)] = &[
        ("schema", 2, "DB DBNAME"),
        ("add", 1, "CHANGESET"),
        ("output", 0, ""),
        ("delete", 0, ""),
        ("add_change", 1, "ITERATOR"),
        ("change_begin", 3, "TYPE TABLE INDIRECT"),
        ("change_int64", 3, "[new|old] ICOL VALUE"),
        ("change_null", 2, "[new|old] ICOL"),
        ("change_double", 3, "[new|old] ICOL VALUE"),
        ("change_text", 3, "[new|old] ICOL VALUE"),
        ("change_blob", 3, "[new|old] ICOL VALUE"),
        ("change_finish", 1, "BDISCARD"),
        ("change_finishne", 1, "BDISCARD"),
        ("config", 2, "OPTION INTVAL"),
        ("change_text-1", 3, "[new|old] ICOL VALUE"),
        ("change_begin_ne", 3, "TYPE TABLE INDIRECT"),
    ];
    let Some(sub) = args.first() else {
        return wrong_args(cmd, "SUBCOMMAND ...");
    };
    let names: Vec<&str> = SUBS.iter().map(|s| s.0).collect();
    let i_sub = get_index(sub, &names, "sub-command")?;
    if args.len() != 1 + SUBS[i_sub].1 {
        return wrong_args(&format!("{cmd} {sub}"), SUBS[i_sub].2);
    }
    let a = &args[1..];
    match i_sub {
        1 => {
            let rc = GROUPS.with(|g| g.borrow_mut().get_mut(&id).map(|g| g.add(&bytes_of(&a[0]))));
            match rc {
                Some(SQLITE_OK) => Ok(String::new()),
                Some(rc) => test_session_error(rc, None),
                None => err("no such changegroup".to_owned()),
            }
        }
        2 => {
            let r = GROUPS.with(|g| g.borrow().get(&id).map(|g| g.output(None)));
            match r {
                Some((SQLITE_OK, b)) => {
                    interp.last_result_is_bytearray = true;
                    Ok(tcl_bytes(&b))
                }
                Some((rc, _)) => test_session_error(rc, None),
                None => err("no such changegroup".to_owned()),
            }
        }
        3 => {
            crate::harness::delete_host_cmd_if_exists(host, interp, cmd);
            Ok(String::new())
        }
        4 => {
            let Some(iid) = crate::harness::session_iter_id(host, &a[0]) else {
                return err(format!("no such iter: {}", a[0]));
            };
            let rc = ITERS.with(|its| {
                let mut its = its.borrow_mut();
                let it = its.get_mut(&iid).and_then(|t| t.iter.as_mut())?;
                GROUPS.with(|g| g.borrow_mut().get_mut(&id).map(|g| g.add_change(it)))
            });
            match rc {
                Some(SQLITE_OK) => Ok(String::new()),
                Some(rc) => test_session_error(rc, None),
                None => err("no such iter".to_owned()),
            }
        }
        13 => {
            let opt = get_index(&a[0], &["patchset"], "option")?;
            let _ = opt;
            let mut i_arg = get_int(&a[1])?;
            let rc = GROUPS.with(|g| {
                g.borrow_mut().get_mut(&id).map(|g| g.config(SQLITE_CHANGEGROUP_CONFIG_PATCHSET, &mut i_arg))
            });
            match rc {
                Some(SQLITE_OK) => Ok(i_arg.to_string()),
                Some(rc) => test_session_error(rc, None),
                None => err("no such changegroup".to_owned()),
            }
        }
        0 => {
            let conn = db_conn(host, &a[0])?;
            let rc = GROUPS.with(|g| g.borrow_mut().get_mut(&id).map(|g| g.schema(conn, &a[1])));
            match rc {
                Some(SQLITE_OK) => Ok(String::new()),
                Some(rc) => test_session_error(rc, None),
                None => err("no such changegroup".to_owned()),
            }
        }
        5 | 15 => {
            let e_type = match crate::expr::parse_tcl_int(a[0].trim()) {
                Some(v) => v as u8,
                None => {
                    let i = get_index(&a[0], &["INSERT", "UPDATE", "DELETE"], "TYPE")?;
                    [sqliters_core::session::SQLITE_INSERT, sqliters_core::session::SQLITE_UPDATE, sqliters_core::session::SQLITE_DELETE][i]
                }
            };
            let b_indirect = get_bool(&a[2])?;
            let (rc, z_err) = GROUPS.with(|g| {
                g.borrow_mut().get_mut(&id).map_or((SQLITE_ERROR, None), |g| {
                    g.change_begin(e_type, &a[1], b_indirect, i_sub == 5)
                })
            });
            if rc != SQLITE_OK { test_session_error(rc, z_err) } else { Ok(String::new()) }
        }
        6..=10 | 14 => {
            let b_new = get_index(&a[0], &["old", "new"], "record")? == 1;
            let i_col = get_int(&a[1])?;
            let rc = GROUPS.with(|g| {
                let mut g = g.borrow_mut();
                let Some(g) = g.get_mut(&id) else { return SQLITE_ERROR };
                match i_sub {
                    6 => g.change_int64(b_new, i_col, a[2].trim().parse::<i64>().unwrap_or(0)),
                    7 => g.change_null(b_new, i_col),
                    8 => g.change_double(b_new, i_col, a[2].trim().parse::<f64>().unwrap_or(0.0)),
                    10 => g.change_blob(b_new, i_col, &bytes_of(&a[2])),
                    _ => g.change_text(b_new, i_col, a[2].as_bytes()),
                }
            });
            if rc != SQLITE_OK { test_session_error(rc, None) } else { Ok(String::new()) }
        }
        11 | 12 => {
            let b_discard = get_bool(&a[0])?;
            let (rc, z_err) =
                GROUPS.with(|g| g.borrow_mut().get_mut(&id).map_or((SQLITE_ERROR, None), |g| g.change_finish(b_discard)));
            let z_err = if i_sub == 12 { None } else { z_err };
            if rc != SQLITE_OK { test_session_error(rc, z_err) } else { Ok(String::new()) }
        }
        _ => unreachable!(),
    }
}

/// `test_sqlite3changeset_concat()` (line 1144)
fn cmd_changeset_concat(interp: &mut TclInterp, cmd: &str, args: &[String]) -> TclResult<String> {
    let [left, right] = args else {
        return wrong_args(cmd, "LEFT RIGHT");
    };
    let (l, r) = (bytes_of(left), bytes_of(right));
    let n_stream = test_tcl_integer(interp, SESSION_STREAM_TCL_VAR);
    let res = if n_stream > 0 {
        let mut out = Vec::new();
        let rc = {
            let mut f = |d: &[u8]| {
                out.extend_from_slice(d);
                SQLITE_OK
            };
            changeset_concat_strm(test_stream_input(l, n_stream), test_stream_input(r, n_stream), &mut f)
        };
        if rc == SQLITE_OK { Ok(out) } else { Err(rc) }
    } else {
        changeset_concat(&l, &r)
    };
    match res {
        Ok(b) => {
            interp.last_result_is_bytearray = true;
            Ok(tcl_bytes(&b))
        }
        Err(rc) => test_session_error(rc, None),
    }
}

/// `test_sqlite3rebaser_create()` (line 1410)
fn cmd_rebaser_create(host: &SharedHost, cmd: &str, args: &[String]) -> TclResult<String> {
    let [name] = args else {
        return wrong_args(cmd, "NAME");
    };
    let reb = match Rebaser::new() {
        Ok(r) => r,
        Err(rc) => return test_session_error(rc, None),
    };
    let id = next_id();
    REBASERS.with(|r| r.borrow_mut().insert(id, reb));
    crate::harness::register_rebaser_cmd(host, name, id);
    Ok(name.clone())
}

pub(crate) fn destroy_rebaser(id: u64) {
    REBASERS.with(|r| r.borrow_mut().remove(&id));
}

/// `test_rebaser_cmd()` (line 1317)
pub(crate) fn rebaser_method(
    host: &SharedHost,
    interp: &mut TclInterp,
    cmd: &str,
    id: u64,
    args: &[String],
) -> TclResult<String> {
    const SUBS: &[(&str, usize, &str)] =
        &[("configure", 1, "REBASE-BLOB"), ("delete", 0, ""), ("rebase", 1, "CHANGESET")];
    let Some(sub) = args.first() else {
        return wrong_args(cmd, "SUBCOMMAND ...");
    };
    let names: Vec<&str> = SUBS.iter().map(|s| s.0).collect();
    let i_sub = get_index(sub, &names, "sub-command")?;
    if args.len() != 1 + SUBS[i_sub].1 {
        return wrong_args(&format!("{cmd} {sub}"), SUBS[i_sub].2);
    }
    let a = &args[1..];
    let n_stream = test_tcl_integer(interp, SESSION_STREAM_TCL_VAR);
    let rc = match i_sub {
        0 => REBASERS.with(|r| r.borrow_mut().get_mut(&id).map_or(SQLITE_ERROR, |r| r.configure(&bytes_of(&a[0])))),
        1 => {
            crate::harness::delete_host_cmd_if_exists(host, interp, cmd);
            SQLITE_OK
        }
        _ => {
            let data = bytes_of(&a[0]);
            let (rc, out) = REBASERS.with(|r| {
                let r = r.borrow();
                let Some(r) = r.get(&id) else {
                    return (SQLITE_ERROR, Vec::new());
                };
                if n_stream > 0 {
                    let mut out = Vec::new();
                    let rc = {
                        let mut f = |d: &[u8]| {
                            out.extend_from_slice(d);
                            SQLITE_OK
                        };
                        r.rebase_strm(test_stream_input(data, n_stream), &mut f)
                    };
                    (rc, out)
                } else {
                    r.rebase_bytes(&data)
                }
            });
            if rc == SQLITE_OK {
                interp.last_result_is_bytearray = true;
                return Ok(tcl_bytes(&out));
            }
            rc
        }
    };
    if rc != SQLITE_OK {
        return test_session_error(rc, None);
    }
    Ok(String::new())
}

/// `test_changeset()` (line 1498) with `sqlite3_test_changeset()` (line 1446)
fn cmd_test_changeset(cmd: &str, args: &[String]) -> TclResult<String> {
    let [cs] = args else {
        return wrong_args(cmd, "CHANGESET");
    };
    let data = bytes_of(cs);
    let b_patch = data.first() == Some(&b'P');
    let mut it = match ChangesetIter::start_bytes(&data) {
        Ok(it) => it,
        Err(rc) => return err(format!("({rc}) - \"(null)\"")),
    };
    let mut rc = SQLITE_OK;
    let mut z_err = String::new();
    while rc == SQLITE_OK && it.next() == sqliters_core::session::SQLITE_ROW {
        let ab_pk = it.pk().to_vec();
        let (_, n_col, op, _) = it.op();
        if op == sqliters_core::session::SQLITE_UPDATE {
            for i_col in 0..n_col {
                let p_new = it.new_value(i_col as i32).ok().flatten().is_some();
                let p_old = it.old(i_col as i32).ok().flatten().is_some();
                if ab_pk[i_col] != 0 {
                    if !p_old {
                        rc = SQLITE_ERROR;
                    }
                } else if b_patch {
                    if p_old {
                        rc = SQLITE_ERROR;
                    }
                } else if p_old != p_new {
                    rc = SQLITE_ERROR;
                }
                if rc != SQLITE_OK {
                    z_err = format!(
                        "unexpected SQLITE_UPDATE (bPatch={} pk={} pOld={} pNew={})",
                        b_patch as i32, ab_pk[i_col], p_old as i32, p_new as i32
                    );
                    break;
                }
            }
        }
    }
    let rc2 = it.finalize();
    if rc == SQLITE_OK {
        rc = rc2;
    }
    if rc != SQLITE_OK {
        return err(format!("({rc}) - \"{z_err}\""));
    }
    Ok(String::new())
}
