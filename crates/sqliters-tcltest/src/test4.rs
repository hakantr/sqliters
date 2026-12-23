//! Port of `sqlite/src/test4.c` (`thread_create`, `thread_wait`, `thread_halt`,
//! `thread_argc`, `thread_argv`, `thread_colname`, `thread_result`, `thread_error`,
//! `thread_compile`, `thread_step`, `thread_finalize`, `thread_swap`, `thread_db_get`,
//! `thread_db_put`, `thread_stmt_get`).
#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread::JoinHandle;

use sqliters_core::{Connection, ConnectionOpenOptions, Statement, StepResult};
use sqliters_types::Value;
use sqliters_vfs::{OpenFlags, Vfs};

use crate::expr::parse_tcl_int;
use crate::harness::{SharedHost, resolve_db_conn_and_cmd_name, sqlite_err_name};
use crate::interp::{TclControl, TclInterp, TclResult};

const N_THREAD: usize = 26;
const SQLITE_OK: i32 = 0;
const SQLITE_ERROR: i32 = 1;
const SQLITE_ROW: i32 = 100;
const SQLITE_DONE: i32 = 101;

enum WorkerOp {
    Compile(String),
    Step,
    Finalize,
    SwapDb(Option<Arc<Connection>>, Sender<Option<Arc<Connection>>>),
    TakeDb(Sender<Option<Arc<Connection>>>),
    PutDb(Option<Arc<Connection>>),
    TakeStmt(Sender<Option<Statement>>),
    Halt,
}

#[derive(Default)]
struct WorkerResult {
    rc: i32,
    err: Option<String>,
    argc: usize,
    argv: Vec<String>,
    colv: Vec<String>,
}

struct ThreadSlot {
    op_tx: Sender<WorkerOp>,
    done_rx: Receiver<WorkerResult>,
    handle: Option<JoinHandle<()>>,
    pending: bool,
    last: WorkerResult,
}

impl ThreadSlot {
    fn wait_idle(&mut self) {
        if self.pending {
            if let Ok(res) = self.done_rx.recv() {
                self.last = res;
            }
            self.pending = false;
        }
    }

    fn send_op(&mut self, op: WorkerOp) {
        self.wait_idle();
        if self.op_tx.send(op).is_ok() {
            self.pending = true;
        }
    }

    fn halt(mut self) {
        self.wait_idle();
        let _ = self.op_tx.send(WorkerOp::Halt);
        let _ = self.done_rx.recv();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

pub(crate) struct Test4Threads {
    slots: [Option<ThreadSlot>; N_THREAD],
}

impl Default for Test4Threads {
    fn default() -> Self {
        Self {
            slots: std::array::from_fn(|_| None),
        }
    }
}

impl Test4Threads {
    pub(crate) fn halt_all(&mut self) {
        for slot in &mut self.slots {
            if let Some(s) = slot.take() {
                s.halt();
            }
        }
    }
}

impl Drop for Test4Threads {
    fn drop(&mut self) {
        self.halt_all();
    }
}

fn parse_thread_id(arg: &str) -> Result<usize, TclControl> {
    let b = arg.as_bytes();
    if b.len() == 1 && b[0].is_ascii_uppercase() {
        Ok((b[0] - b'A') as usize)
    } else {
        Err(TclControl::Error(
            "thread ID must be an upper case letter".to_owned(),
        ))
    }
}

fn value_to_text(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::Integer(i) => i.to_string(),
        Value::Real(f) => sqliters_types::format_sqlite_real(*f),
        Value::Text(s) => s.clone(),
        Value::Blob(b) | Value::RawText(b) => String::from_utf8_lossy(b).into_owned(),
    }
}

fn run_worker(
    filename: String,
    cwd: PathBuf,
    vfs: Arc<dyn Vfs>,
    opts: ConnectionOpenOptions,
    op_rx: Receiver<WorkerOp>,
    done_tx: Sender<WorkerResult>,
) {
    let mut db: Option<Arc<Connection>> = None;
    let mut stmt: Option<Statement> = None;
    let mut init_res = WorkerResult::default();

    let (path, flags) = if filename.is_empty() {
        (None, OpenFlags::READWRITE | OpenFlags::CREATE)
    } else if filename == ":memory:" {
        (
            Some(PathBuf::from(":memory:")),
            OpenFlags::READWRITE | OpenFlags::CREATE | OpenFlags::MEMORY,
        )
    } else {
        let p = Path::new(&filename);
        let resolved = if p.is_absolute() {
            p.to_path_buf()
        } else {
            cwd.join(p)
        };
        (Some(resolved), OpenFlags::READWRITE | OpenFlags::CREATE)
    };

    match Connection::open_with_vfs_and_options(vfs, path.as_deref(), flags, opts) {
        Ok(conn) => {
            let _ = conn.set_working_dir(Some(cwd));
            db = Some(Arc::new(conn));
            init_res.rc = SQLITE_OK;
        }
        Err(e) => {
            init_res.rc = e.code as i32;
            init_res.err = Some(e.message);
        }
    }
    let _ = done_tx.send(init_res);

    while let Ok(op) = op_rx.recv() {
        match op {
            WorkerOp::Halt => {
                if let Some(s) = stmt.take() {
                    let _ = s.finalize();
                }
                if let Some(arc) = db.take()
                    && let Ok(conn) = Arc::try_unwrap(arc)
                {
                    let _ = conn.try_close();
                }
                let _ = done_tx.send(WorkerResult::default());
                break;
            }
            WorkerOp::Compile(sql) => {
                let mut res = WorkerResult::default();
                let Some(ref conn) = db else {
                    res.err = Some("no database is open".to_owned());
                    res.rc = SQLITE_ERROR;
                    let _ = done_tx.send(res);
                    continue;
                };
                if let Some(old) = stmt.take() {
                    let _ = old.finalize();
                }
                // test4.c:455 uses sqlite3_prepare (v1).
                match conn.prepare_v1(&sql) {
                    Ok(s) => {
                        stmt = Some(s);
                        res.rc = SQLITE_OK;
                    }
                    Err(e) => {
                        res.rc = e.code as i32;
                        res.err = Some(e.message);
                    }
                }
                let _ = done_tx.send(res);
            }
            WorkerOp::Step => {
                let mut res = WorkerResult::default();
                let Some(ref mut s) = stmt else {
                    res.err = Some("no virtual machine available".to_owned());
                    res.rc = SQLITE_ERROR;
                    let _ = done_tx.send(res);
                    continue;
                };
                match s.step() {
                    Ok(StepResult::Row(row)) => {
                        res.rc = SQLITE_ROW;
                        let col_names = s.column_names();
                        res.argc = col_names.len();
                        res.colv = col_names.to_vec();
                        res.argv = row.values().iter().map(value_to_text).collect();
                    }
                    Ok(StepResult::Done) => {
                        res.rc = SQLITE_DONE;
                    }
                    Err(e) => {
                        res.rc = e.code as i32;
                        res.err = Some(e.message);
                    }
                }
                let _ = done_tx.send(res);
            }
            WorkerOp::Finalize => {
                let mut res = WorkerResult::default();
                let Some(s) = stmt.take() else {
                    res.err = Some("no virtual machine available".to_owned());
                    res.rc = SQLITE_ERROR;
                    let _ = done_tx.send(res);
                    continue;
                };
                match s.finalize() {
                    Ok(()) => res.rc = SQLITE_OK,
                    Err(e) => {
                        res.rc = e.code as i32;
                        res.err = Some(e.message);
                    }
                }
                let _ = done_tx.send(res);
            }
            WorkerOp::SwapDb(incoming, reply) => {
                let old = std::mem::replace(&mut db, incoming);
                let _ = reply.send(old);
                let _ = done_tx.send(WorkerResult::default());
            }
            WorkerOp::TakeDb(reply) => {
                let _ = reply.send(db.take());
                let _ = done_tx.send(WorkerResult::default());
            }
            WorkerOp::PutDb(incoming) => {
                db = incoming;
                let _ = done_tx.send(WorkerResult::default());
            }
            WorkerOp::TakeStmt(reply) => {
                let _ = reply.send(stmt.take());
                let _ = done_tx.send(WorkerResult::default());
            }
        }
    }
}

pub(crate) const TEST4_BUILTINS: &[(&str, &str)] = &[
    ("thread_create", "thread_create"),
    ("thread_wait", "thread_wait"),
    ("thread_halt", "thread_halt"),
    ("thread_argc", "thread_argc"),
    ("thread_argv", "thread_argv"),
    ("thread_colname", "thread_colname"),
    ("thread_result", "thread_result"),
    ("thread_error", "thread_error"),
    ("thread_compile", "thread_compile"),
    ("thread_step", "thread_step"),
    ("thread_finalize", "thread_finalize"),
    ("thread_swap", "thread_swap"),
    ("thread_db_get", "thread_db_get"),
    ("thread_db_put", "thread_db_put"),
    ("thread_stmt_get", "thread_stmt_get"),
];

pub(crate) fn dispatch(
    host: &SharedHost,
    interp: &mut TclInterp,
    invoked_name: &str,
    builtin: &str,
    args: &[String],
) -> Option<TclResult<String>> {
    match builtin {
        "thread_create" => Some(cmd_create(host, interp, invoked_name, args)),
        "thread_wait" => Some(cmd_wait(host, invoked_name, args)),
        "thread_halt" => Some(cmd_halt(host, invoked_name, args)),
        "thread_argc" => Some(cmd_argc(host, invoked_name, args)),
        "thread_argv" => Some(cmd_argv(host, invoked_name, args)),
        "thread_colname" => Some(cmd_colname(host, invoked_name, args)),
        "thread_result" => Some(cmd_result(host, invoked_name, args)),
        "thread_error" => Some(cmd_error(host, invoked_name, args)),
        "thread_compile" => Some(cmd_compile(host, invoked_name, args)),
        "thread_step" => Some(cmd_step(host, invoked_name, args)),
        "thread_finalize" => Some(cmd_finalize(host, invoked_name, args)),
        "thread_swap" => Some(cmd_swap(host, invoked_name, args)),
        "thread_db_get" => Some(cmd_db_get(host, invoked_name, args)),
        "thread_db_put" => Some(cmd_db_put(host, invoked_name, args)),
        "thread_stmt_get" => Some(cmd_stmt_get(host, invoked_name, args)),
        _ => None,
    }
}

fn cmd_create(
    host: &SharedHost,
    interp: &TclInterp,
    invoked_name: &str,
    args: &[String],
) -> TclResult<String> {
    if args.len() != 2 {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{invoked_name} ID FILENAME"
        )));
    }
    let idx = parse_thread_id(&args[0])?;
    let (vfs, opts) = {
        let h = host.borrow();
        if h.test4.slots[idx].is_some() {
            return Err(TclControl::Error(format!(
                "thread {} is already running",
                args[0]
            )));
        }
        (h.disk_vfs(), h.open_options())
    };
    let filename = args[1].clone();
    let cwd = interp.cwd.clone();
    let (op_tx, op_rx) = mpsc::channel();
    let (done_tx, done_rx) = mpsc::channel();
    let handle = std::thread::Builder::new()
        .name(format!("sqlite-test4-{}", args[0]))
        .spawn(move || run_worker(filename, cwd, vfs, opts, op_rx, done_tx))
        .map_err(|_| TclControl::Error("failed to create the thread".to_owned()))?;
    host.borrow_mut().test4.slots[idx] = Some(ThreadSlot {
        op_tx,
        done_rx,
        handle: Some(handle),
        pending: true,
        last: WorkerResult::default(),
    });
    Ok(String::new())
}

fn cmd_wait(host: &SharedHost, invoked_name: &str, args: &[String]) -> TclResult<String> {
    if args.len() != 1 {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{invoked_name} ID"
        )));
    }
    let idx = parse_thread_id(&args[0])?;
    let mut h = host.borrow_mut();
    let Some(slot) = h.test4.slots[idx].as_mut() else {
        return Err(TclControl::Error("no such thread".to_owned()));
    };
    slot.wait_idle();
    Ok(String::new())
}

fn cmd_halt(host: &SharedHost, invoked_name: &str, args: &[String]) -> TclResult<String> {
    if args.len() != 1 {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{invoked_name} ID"
        )));
    }
    if args[0] == "*" {
        host.borrow_mut().test4.halt_all();
        return Ok(String::new());
    }
    let idx = parse_thread_id(&args[0])?;
    let slot = host.borrow_mut().test4.slots[idx].take();
    let Some(slot) = slot else {
        return Err(TclControl::Error("no such thread".to_owned()));
    };
    slot.halt();
    Ok(String::new())
}

fn cmd_argc(host: &SharedHost, invoked_name: &str, args: &[String]) -> TclResult<String> {
    if args.len() != 1 {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{invoked_name} ID"
        )));
    }
    let idx = parse_thread_id(&args[0])?;
    let mut h = host.borrow_mut();
    let Some(slot) = h.test4.slots[idx].as_mut() else {
        return Err(TclControl::Error("no such thread".to_owned()));
    };
    slot.wait_idle();
    Ok(slot.last.argc.to_string())
}

fn cmd_argv(host: &SharedHost, invoked_name: &str, args: &[String]) -> TclResult<String> {
    if args.len() != 2 {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{invoked_name} ID N"
        )));
    }
    let idx = parse_thread_id(&args[0])?;
    let n = parse_tcl_int(args[1].trim())
        .ok_or_else(|| TclControl::Error(format!("expected integer but got \"{}\"", args[1])))?;
    let mut h = host.borrow_mut();
    let Some(slot) = h.test4.slots[idx].as_mut() else {
        return Err(TclControl::Error("no such thread".to_owned()));
    };
    slot.wait_idle();
    if n < 0 || (n as usize) >= slot.last.argc {
        return Err(TclControl::Error("column number out of range".to_owned()));
    }
    Ok(slot.last.argv.get(n as usize).cloned().unwrap_or_default())
}

fn cmd_colname(host: &SharedHost, invoked_name: &str, args: &[String]) -> TclResult<String> {
    if args.len() != 2 {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{invoked_name} ID N"
        )));
    }
    let idx = parse_thread_id(&args[0])?;
    let n = parse_tcl_int(args[1].trim())
        .ok_or_else(|| TclControl::Error(format!("expected integer but got \"{}\"", args[1])))?;
    let mut h = host.borrow_mut();
    let Some(slot) = h.test4.slots[idx].as_mut() else {
        return Err(TclControl::Error("no such thread".to_owned()));
    };
    slot.wait_idle();
    if n < 0 || (n as usize) >= slot.last.argc {
        return Err(TclControl::Error("column number out of range".to_owned()));
    }
    Ok(slot.last.colv.get(n as usize).cloned().unwrap_or_default())
}

fn cmd_result(host: &SharedHost, invoked_name: &str, args: &[String]) -> TclResult<String> {
    if args.len() != 1 {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{invoked_name} ID"
        )));
    }
    let idx = parse_thread_id(&args[0])?;
    let mut h = host.borrow_mut();
    let Some(slot) = h.test4.slots[idx].as_mut() else {
        return Err(TclControl::Error("no such thread".to_owned()));
    };
    slot.wait_idle();
    Ok(sqlite_err_name(slot.last.rc).to_owned())
}

fn cmd_error(host: &SharedHost, invoked_name: &str, args: &[String]) -> TclResult<String> {
    if args.len() != 1 {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{invoked_name} ID"
        )));
    }
    let idx = parse_thread_id(&args[0])?;
    let mut h = host.borrow_mut();
    let Some(slot) = h.test4.slots[idx].as_mut() else {
        return Err(TclControl::Error("no such thread".to_owned()));
    };
    slot.wait_idle();
    Ok(slot.last.err.clone().unwrap_or_default())
}

fn cmd_compile(host: &SharedHost, invoked_name: &str, args: &[String]) -> TclResult<String> {
    if args.len() != 2 {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{invoked_name} ID SQL"
        )));
    }
    let idx = parse_thread_id(&args[0])?;
    let mut h = host.borrow_mut();
    let Some(slot) = h.test4.slots[idx].as_mut() else {
        return Err(TclControl::Error("no such thread".to_owned()));
    };
    slot.send_op(WorkerOp::Compile(args[1].clone()));
    Ok(String::new())
}

fn cmd_step(host: &SharedHost, invoked_name: &str, args: &[String]) -> TclResult<String> {
    if args.len() != 1 {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{invoked_name} IDL"
        )));
    }
    let idx = parse_thread_id(&args[0])?;
    let mut h = host.borrow_mut();
    let Some(slot) = h.test4.slots[idx].as_mut() else {
        return Err(TclControl::Error("no such thread".to_owned()));
    };
    slot.send_op(WorkerOp::Step);
    Ok(String::new())
}

fn cmd_finalize(host: &SharedHost, invoked_name: &str, args: &[String]) -> TclResult<String> {
    if args.len() != 1 {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{invoked_name} IDL"
        )));
    }
    let idx = parse_thread_id(&args[0])?;
    let mut h = host.borrow_mut();
    let Some(slot) = h.test4.slots[idx].as_mut() else {
        return Err(TclControl::Error("no such thread".to_owned()));
    };
    slot.send_op(WorkerOp::Finalize);
    Ok(String::new())
}

fn cmd_swap(host: &SharedHost, invoked_name: &str, args: &[String]) -> TclResult<String> {
    if args.len() != 2 {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{invoked_name} ID1 ID2"
        )));
    }
    let i = parse_thread_id(&args[0])?;
    let j = parse_thread_id(&args[1])?;
    let mut h = host.borrow_mut();
    if h.test4.slots[i].is_none() || h.test4.slots[j].is_none() {
        return Err(TclControl::Error("no such thread".to_owned()));
    }
    if i == j {
        if let Some(s) = h.test4.slots[i].as_mut() {
            s.wait_idle();
        }
        return Ok(String::new());
    }
    let db_i = {
        let s = h.test4.slots[i].as_mut().expect("checked");
        let (tx, rx) = mpsc::channel();
        s.send_op(WorkerOp::TakeDb(tx));
        s.wait_idle();
        rx.recv().ok().flatten()
    };
    let db_j = {
        let s = h.test4.slots[j].as_mut().expect("checked");
        let (tx, rx) = mpsc::channel();
        s.send_op(WorkerOp::SwapDb(db_i, tx));
        s.wait_idle();
        rx.recv().ok().flatten()
    };
    {
        let s = h.test4.slots[i].as_mut().expect("checked");
        s.send_op(WorkerOp::PutDb(db_j));
        s.wait_idle();
    }
    Ok(String::new())
}

fn cmd_db_get(host: &SharedHost, invoked_name: &str, args: &[String]) -> TclResult<String> {
    if args.len() != 1 {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{invoked_name} ID"
        )));
    }
    let idx = parse_thread_id(&args[0])?;
    let taken = {
        let mut h = host.borrow_mut();
        let Some(slot) = h.test4.slots[idx].as_mut() else {
            return Err(TclControl::Error("no such thread".to_owned()));
        };
        let (tx, rx) = mpsc::channel();
        slot.send_op(WorkerOp::TakeDb(tx));
        slot.wait_idle();
        rx.recv().ok().flatten()
    };
    match taken {
        Some(arc) => Ok(host.borrow_mut().register_arc_db(arc)),
        None => Ok("0".to_owned()),
    }
}

fn cmd_db_put(host: &SharedHost, invoked_name: &str, args: &[String]) -> TclResult<String> {
    if args.len() != 2 {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{invoked_name} ID DB"
        )));
    }
    let idx = parse_thread_id(&args[0])?;
    let conn = if args[1] == "0" || args[1].is_empty() {
        None
    } else {
        let (_, c, _) = resolve_db_conn_and_cmd_name(host, &args[1])?;
        Some(c)
    };
    let mut h = host.borrow_mut();
    let Some(slot) = h.test4.slots[idx].as_mut() else {
        return Err(TclControl::Error("no such thread".to_owned()));
    };
    slot.send_op(WorkerOp::PutDb(conn));
    slot.wait_idle();
    Ok(String::new())
}

fn cmd_stmt_get(host: &SharedHost, invoked_name: &str, args: &[String]) -> TclResult<String> {
    if args.len() != 1 {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{invoked_name} ID"
        )));
    }
    let idx = parse_thread_id(&args[0])?;
    let taken = {
        let mut h = host.borrow_mut();
        let Some(slot) = h.test4.slots[idx].as_mut() else {
            return Err(TclControl::Error("no such thread".to_owned()));
        };
        let (tx, rx) = mpsc::channel();
        slot.send_op(WorkerOp::TakeStmt(tx));
        slot.wait_idle();
        rx.recv().ok().flatten()
    };
    match taken {
        Some(stmt) => Ok(host.borrow_mut().register_raw_stmt(stmt)),
        None => Ok("0".to_owned()),
    }
}
