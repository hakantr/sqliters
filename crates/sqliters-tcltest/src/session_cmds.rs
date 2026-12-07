//! The Tcl commands of `ext/session/test_session.c` (`SQLITE_TEST` + `SQLITE_ENABLE_SESSION`):
//! `sqlite3session`, the session object commands, `sqlite3changeset_start` and its iterator
//! commands, `sqlite3session_foreach`, `sqlite3changeset_invert`, `sql_exec_changeset` and
//! `sqlite3session_config`. Line numbers in the comments are those of `test_session.c`.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use sqliters_core::Connection;
use sqliters_core::session::{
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
    conn: Rc<Connection>,
    filter_script: Option<String>,
}

/// `TestChangeIter` (line 1949)
struct TestChangeIter {
    iter: Option<ChangesetIter>,
}

thread_local! {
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

fn db_conn(host: &SharedHost, name: &str) -> TclResult<Rc<Connection>> {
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
        _ => err(format!("invalid command name \"{cmd}\"")),
    }
}

/// `test_sqlite3session()` (line 427): `sqlite3session CMD DB-HANDLE DB-NAME`
fn cmd_sqlite3session(host: &SharedHost, cmd: &str, args: &[String]) -> TclResult<String> {
    let [name, db, z_db] = args else {
        return wrong_args(cmd, "CMD DB-HANDLE DB-NAME");
    };
    let conn = db_conn(host, db)?;
    let session = Session::create(&conn, z_db);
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

fn with_session<R>(id: u64, f: impl FnOnce(&Session, &Rc<Connection>) -> R) -> R {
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
                s.table_filter(Some(Box::new(move |z_tbl: &str| test_table_filter(&script, z_tbl))))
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
    let i_sub = get_index(sub, &["next", "data", "finalize"], "sub-command")?;
    match i_sub {
        0 => {
            let rc = ITERS.with(|i| i.borrow_mut().get_mut(&id).and_then(|t| t.iter.as_mut()).map(|it| it.next()));
            Ok(sqlite_err_name(rc.unwrap_or(SQLITE_ERROR)).to_owned())
        }
        1 => Ok(ITERS.with(|i| {
            i.borrow().get(&id).and_then(|t| t.iter.as_ref()).map(test_iter_data).unwrap_or_default()
        })),
        _ => {
            let it = ITERS.with(|i| i.borrow_mut().get_mut(&id).and_then(|t| t.iter.take()));
            let rc = it.map(|it| it.finalize()).unwrap_or(SQLITE_OK);
            crate::harness::delete_host_cmd_if_exists(host, interp, cmd);
            Ok(sqlite_err_name(rc).to_owned())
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
    let mut it = if n_stream == 0 {
        ChangesetIter::start_v2(&cs, flags)
    } else {
        ChangesetIter::start_v2_strm(test_stream_input(cs, n_stream), flags)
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
    let session = Session::create(&conn, "main");
    let mut val = 1;
    session.object_config(SQLITE_SESSION_OBJCONFIG_ROWID, &mut val);
    let mut rc = session.attach(None);
    if rc == SQLITE_OK {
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
