//! Tcl test commands for RBU (`sqlite/ext/rbu/test_rbu.c`).
#![forbid(unsafe_code)]

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use std::path::Path;

use sqliters_core::rbu::{
    SQLITE_RBU_STATE_MOVE, Sqlite3Rbu, create_vfs, destroy_vfs, make_vfs_default,
};
use sqliters_types::{ErrorCode, FunctionFlags, RuntimeValue, Value};

use crate::harness::{
    HostCmdTarget, SharedHost, enter_interp_scope, eval_global_in_active_interp,
    resolve_file_uri_in_cwd, sqlite_err_name,
};
use crate::interp::{TclControl, TclInterp, TclResult};
use crate::list::format_list;

struct TestRbu {
    rbu: Option<Sqlite3Rbu>,
    /// Pointer tokens registered via `rbu db 0/1` that must be unregistered before `move`/`close`
    /// so `Arc<Connection>` drops immediately when `Sqlite3Rbu` closes its internal connections.
    db_ptrs: Vec<String>,
}

static NEXT_RBU_ID: AtomicU64 = AtomicU64::new(1);

thread_local! {
    static RBU_HANDLES: RefCell<HashMap<u64, TestRbu>> = RefCell::new(HashMap::new());
}

fn unregister_ptrs(host: &SharedHost, ptrs: &mut Vec<String>) {
    if ptrs.is_empty() {
        return;
    }
    let mut h = host.borrow_mut();
    for tok in ptrs.drain(..) {
        h.unregister_arc_db(&tok);
    }
}

pub(crate) fn destroy_rbu(host: &SharedHost, id: u64) {
    let removed = RBU_HANDLES.with(|m| m.borrow_mut().remove(&id));
    if let Some(mut tr) = removed {
        unregister_ptrs(host, &mut tr.db_ptrs);
        if let Some(rbu) = tr.rbu.take() {
            let _ = rbu.close();
        }
    }
}

pub(crate) fn close_all_rbu(host: &SharedHost) {
    let ids: Vec<u64> = RBU_HANDLES.with(|m| m.borrow().keys().copied().collect());
    for id in ids {
        destroy_rbu(host, id);
    }
}

fn parse_tcl_bool_strict(s: &str) -> Result<bool, String> {
    let t = s.trim();
    if t == "1"
        || t.eq_ignore_ascii_case("true")
        || t.eq_ignore_ascii_case("yes")
        || t.eq_ignore_ascii_case("on")
    {
        return Ok(true);
    }
    if t == "0"
        || t.eq_ignore_ascii_case("false")
        || t.eq_ignore_ascii_case("no")
        || t.eq_ignore_ascii_case("off")
    {
        return Ok(false);
    }
    if let Ok(n) = t.parse::<i64>() {
        return Ok(n != 0);
    }
    Err(format!("expected boolean value but got \"{s}\""))
}

fn resolve_rbu_path(raw: &str, cwd: &Path) -> String {
    if raw.is_empty() || raw == ":memory:" {
        return raw.to_string();
    }
    if raw.starts_with("file:") {
        return resolve_file_uri_in_cwd(raw, cwd);
    }
    let p = Path::new(raw);
    if p.is_absolute() {
        raw.to_string()
    } else {
        cwd.join(p).to_string_lossy().into_owned()
    }
}

/// Dispatches top-level RBU Tcl commands (`SqliteRbu_Init`, `test_rbu.c:411-425`).
pub(crate) fn dispatch_builtin(
    host: &SharedHost,
    interp: &mut TclInterp,
    invoked_name: &str,
    args: &[String],
) -> TclResult<String> {
    match invoked_name {
        "sqlite3rbu" => {
            if args.len() != 3 && args.len() != 4 {
                return Err(TclControl::Error(format!(
                    "wrong # args: should be \"{invoked_name} NAME TARGET-DB RBU-DB ?STATE-DB?\""
                )));
            }
            let cmd = &args[0];
            let target = resolve_rbu_path(&args[1], &interp.cwd);
            let rbu_path = resolve_rbu_path(&args[2], &interp.cwd);
            let state_db = args.get(3).map(String::as_str);
            let cwd = interp.cwd.clone();
            let rbu = {
                let _scope = enter_interp_scope(interp);
                Sqlite3Rbu::open_in_dir(Some(&target), Some(&rbu_path), state_db, Some(cwd))
            };
            register_rbu_cmd(host, cmd, rbu);
            Ok(cmd.clone())
        }
        "sqlite3rbu_vacuum" => {
            if args.len() != 2 && args.len() != 3 {
                return Err(TclControl::Error(format!(
                    "wrong # args: should be \"{invoked_name} NAME TARGET-DB ?STATE-DB?\""
                )));
            }
            let cmd = &args[0];
            let target = resolve_rbu_path(&args[1], &interp.cwd);
            let state_db = args
                .get(2)
                .map(String::as_str)
                .filter(|s| !s.is_empty());
            let cwd = interp.cwd.clone();
            let rbu = {
                let _scope = enter_interp_scope(interp);
                Sqlite3Rbu::vacuum_in_dir(Some(&target), state_db, Some(cwd))
            };
            register_rbu_cmd(host, cmd, rbu);
            Ok(cmd.clone())
        }
        "sqlite3rbu_create_vfs" => {
            if args.len() != 2 && args.len() != 3 {
                return Err(TclControl::Error(format!(
                    "wrong # args: should be \"{invoked_name} ?-default? NAME PARENT\""
                )));
            }
            let make_default = args.len() == 3;
            let name = &args[args.len() - 2];
            let parent_raw = &args[args.len() - 1];
            let parent = (!parent_raw.is_empty()).then_some(parent_raw.as_str());
            match create_vfs(name, parent) {
                Ok(()) => {
                    if make_default {
                        make_vfs_default(name);
                    }
                    Ok(String::new())
                }
                Err(e) => Err(TclControl::Error(
                    sqlite_err_name(e.code as i32).to_string(),
                )),
            }
        }
        "sqlite3rbu_destroy_vfs" => {
            let [name] = args else {
                return Err(TclControl::Error(format!(
                    "wrong # args: should be \"{invoked_name} NAME\""
                )));
            };
            destroy_vfs(name);
            Ok(String::new())
        }
        "sqlite3rbu_internal_test" => {
            if !args.is_empty() {
                return Err(TclControl::Error(format!(
                    "wrong # args: should be \"{invoked_name} \""
                )));
            }
            // Mirrors `test_rbu.c:383-390`: `sqlite3rbu_db(0, 0) == 0`.
            Ok(String::new())
        }
        _ => Err(TclControl::Error(format!(
            "unknown RBU command \"{invoked_name}\""
        ))),
    }
}

fn register_rbu_cmd(host: &SharedHost, cmd: &str, rbu: Sqlite3Rbu) {
    let id = NEXT_RBU_ID.fetch_add(1, Ordering::Relaxed);
    RBU_HANDLES.with(|m| {
        m.borrow_mut().insert(
            id,
            TestRbu {
                rbu: Some(rbu),
                db_ptrs: Vec::new(),
            },
        );
    });
    host.borrow_mut()
        .cmd_table
        .insert(cmd.to_string(), HostCmdTarget::Rbu(id));
}

/// Dispatches subcommands of an RBU object command (`test_sqlite3rbu_cmd`, `test_rbu.c:72-255`).
pub(crate) fn rbu_method(
    host: &SharedHost,
    interp: &mut TclInterp,
    cmd: &str,
    id: u64,
    args: &[String],
) -> TclResult<String> {
    const METHODS: [(&str, usize, &str); 14] = [
        ("step", 0, ""),
        ("close", 0, ""),
        ("create_rbu_delta", 0, ""),
        ("savestate", 0, ""),
        ("dbMain_eval", 1, "SQL"),
        ("bp_progress", 0, ""),
        ("db", 1, "RBU"),
        ("state", 0, ""),
        ("progress", 0, ""),
        ("close_no_error", 0, ""),
        ("temp_size_limit", 1, "LIMIT"),
        ("temp_size", 0, ""),
        ("dbRbu_eval", 1, "SQL"),
        ("rename_handler", 1, "SCRIPT"),
    ];

    if args.is_empty() {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{cmd} METHOD\""
        )));
    }
    let sub = &args[0];
    let matched: Vec<usize> = METHODS
        .iter()
        .enumerate()
        .filter_map(|(idx, (name, _, _))| {
            if *name == sub.as_str() {
                Some(idx)
            } else {
                None
            }
        })
        .collect();
    let idx = if matched.len() == 1 {
        matched[0]
    } else {
        let prefix_matches: Vec<usize> = METHODS
            .iter()
            .enumerate()
            .filter_map(|(i, (name, _, _))| name.starts_with(sub.as_str()).then_some(i))
            .collect();
        if prefix_matches.len() == 1 {
            prefix_matches[0]
        } else {
            let names: Vec<&str> = METHODS.iter().map(|(n, _, _)| *n).collect();
            let list = names.join(", ");
            return Err(TclControl::Error(format!(
                "bad method \"{sub}\": must be {list}"
            )));
        }
    };

    let (method_name, expected_extra, usage_tail) = METHODS[idx];
    if args.len() - 1 != expected_extra {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{cmd} {usage_tail}\""
        )));
    }

    match method_name {
        "step" => {
            // Take handle out of TLS during `step()` so Tcl callbacks (`rbu_delta`,
            // `rename_handler`) can safely re-enter the interpreter without RefCell conflicts.
            let mut tr = RBU_HANDLES
                .with(|m| m.borrow_mut().remove(&id))
                .ok_or_else(|| TclControl::Error(format!("invalid rbu handle \"{cmd}\"")))?;
            if tr
                .rbu
                .as_ref()
                .is_some_and(|r| r.state() == SQLITE_RBU_STATE_MOVE)
            {
                unregister_ptrs(host, &mut tr.db_ptrs);
            }
            let rc = {
                let _scope = enter_interp_scope(interp);
                tr.rbu
                    .as_mut()
                    .map(|r| r.step())
                    .unwrap_or(ErrorCode::Misuse as i32)
            };
            RBU_HANDLES.with(|m| m.borrow_mut().insert(id, tr));
            Ok(sqlite_err_name(rc).to_string())
        }

        "close" | "close_no_error" => {
            let collect_err = method_name == "close";
            host.borrow_mut().cmd_table.remove(cmd);
            let mut tr = RBU_HANDLES
                .with(|m| m.borrow_mut().remove(&id))
                .ok_or_else(|| TclControl::Error(format!("invalid rbu handle \"{cmd}\"")))?;
            unregister_ptrs(host, &mut tr.db_ptrs);
            let (rc, errmsg) = {
                let _scope = enter_interp_scope(interp);
                tr.rbu
                    .take()
                    .map(|r| r.close())
                    .unwrap_or((ErrorCode::Misuse as i32, None))
            };
            let name = sqlite_err_name(rc).to_string();
            if rc == ErrorCode::Ok as i32 || rc == ErrorCode::Done as i32 {
                Ok(name)
            } else if collect_err && let Some(msg) = errmsg {
                Err(TclControl::Error(format!("{name} - {msg}")))
            } else {
                Err(TclControl::Error(name))
            }
        }

        "create_rbu_delta" => {
            let db_main = RBU_HANDLES.with(|m| {
                m.borrow()
                    .get(&id)
                    .and_then(|tr| tr.rbu.as_ref())
                    .and_then(|r| r.db(false))
                    .cloned()
            });
            let Some(db) = db_main else {
                return Err(TclControl::Error(
                    sqlite_err_name(ErrorCode::Misuse as i32).to_string(),
                ));
            };
            let res = db.register_scalar_function(
                "rbu_delta",
                -1,
                FunctionFlags::NONE,
                |fn_args| {
                    let mut words: Vec<String> = Vec::with_capacity(fn_args.len() + 1);
                    words.push("rbu_delta".to_string());
                    for a in fn_args {
                        let s = match &a.value {
                            Value::Null => String::new(),
                            Value::Integer(i) => i.to_string(),
                            Value::Real(f) => format!("{f}"),
                            Value::Text(s) => s.clone(),
                            Value::RawText(b) | Value::Blob(b) => {
                                String::from_utf8_lossy(b).into_owned()
                            }
                        };
                        words.push(s);
                    }
                    let word_refs: Vec<&str> = words.iter().map(String::as_str).collect();
                    let script = format_list(&word_refs);
                    if let Some((Ok(res_str), _)) = eval_global_in_active_interp(&script) {
                        Ok(RuntimeValue::from(Value::Text(res_str)))
                    } else {
                        Ok(RuntimeValue::from(Value::Null))
                    }
                },
            );
            match res {
                Ok(()) => Ok(sqlite_err_name(ErrorCode::Ok as i32).to_string()),
                Err(e) => Err(TclControl::Error(
                    sqlite_err_name(e.code as i32).to_string(),
                )),
            }
        }

        "savestate" => {
            let mut tr = RBU_HANDLES
                .with(|m| m.borrow_mut().remove(&id))
                .ok_or_else(|| TclControl::Error(format!("invalid rbu handle \"{cmd}\"")))?;
            let rc = {
                let _scope = enter_interp_scope(interp);
                tr.rbu
                    .as_mut()
                    .map(|r| r.savestate())
                    .unwrap_or(ErrorCode::Misuse as i32)
            };
            RBU_HANDLES.with(|m| m.borrow_mut().insert(id, tr));
            let name = sqlite_err_name(rc).to_string();
            if rc == ErrorCode::Ok as i32 {
                Ok(name)
            } else {
                Err(TclControl::Error(name))
            }
        }

        "dbMain_eval" | "dbRbu_eval" => {
            let is_rbu = method_name == "dbRbu_eval";
            let sql = &args[1];
            let conn = RBU_HANDLES.with(|m| {
                m.borrow()
                    .get(&id)
                    .and_then(|tr| tr.rbu.as_ref())
                    .and_then(|r| r.db(is_rbu))
                    .cloned()
            });
            let Some(db) = conn else {
                return Err(TclControl::Error("not an error".to_string()));
            };
            let res = {
                let _scope = enter_interp_scope(interp);
                db.execute_batch(sql)
            };
            match res {
                Ok(()) => Ok(String::new()),
                Err(e) => Err(TclControl::Error(e.message)),
            }
        }

        "bp_progress" => {
            let (one, two) = RBU_HANDLES.with(|m| {
                m.borrow()
                    .get(&id)
                    .and_then(|tr| tr.rbu.as_ref())
                    .map(|r| r.bp_progress())
                    .unwrap_or((0, 0))
            });
            Ok(format!("{one} {two}"))
        }

        "db" => {
            let is_rbu = parse_tcl_bool_strict(&args[1]).map_err(TclControl::Error)?;
            let conn = RBU_HANDLES.with(|m| {
                m.borrow()
                    .get(&id)
                    .and_then(|tr| tr.rbu.as_ref())
                    .and_then(|r| r.db(is_rbu))
                    .cloned()
            });
            let Some(conn_arc) = conn else {
                return Ok("0".to_string());
            };
            let tok = host.borrow_mut().register_arc_db(Arc::clone(&conn_arc));
            RBU_HANDLES.with(|m| {
                if let Some(tr) = m.borrow_mut().get_mut(&id) {
                    tr.db_ptrs.push(tok.clone());
                }
            });
            Ok(tok)
        }

        "state" => {
            let st = RBU_HANDLES.with(|m| {
                m.borrow()
                    .get(&id)
                    .and_then(|tr| tr.rbu.as_ref())
                    .map(|r| r.state())
                    .unwrap_or(5)
            });
            let s = match st {
                1 => "oal",
                2 => "move",
                3 => "checkpoint",
                4 => "done",
                _ => "error",
            };
            Ok(s.to_string())
        }

        "progress" => {
            let n = RBU_HANDLES.with(|m| {
                m.borrow()
                    .get(&id)
                    .and_then(|tr| tr.rbu.as_ref())
                    .map(|r| r.progress())
                    .unwrap_or(0)
            });
            Ok(n.to_string())
        }

        "temp_size_limit" => {
            let limit: i64 = args[1]
                .trim()
                .parse()
                .map_err(|_| TclControl::Error(format!("expected integer but got \"{}\"", args[1])))?;
            let out = RBU_HANDLES.with(|m| {
                m.borrow()
                    .get(&id)
                    .and_then(|tr| tr.rbu.as_ref())
                    .map(|r| r.temp_size_limit(limit))
                    .unwrap_or(0)
            });
            Ok(out.to_string())
        }

        "temp_size" => {
            let sz = RBU_HANDLES.with(|m| {
                m.borrow()
                    .get(&id)
                    .and_then(|tr| tr.rbu.as_ref())
                    .map(|r| r.temp_size())
                    .unwrap_or(0)
            });
            Ok(sz.to_string())
        }

        "rename_handler" => {
            let script = args[1].clone();
            RBU_HANDLES.with(|m| {
                if let Some(tr) = m.borrow_mut().get_mut(&id)
                    && let Some(ref mut rbu) = tr.rbu
                {
                    if script.is_empty() {
                        rbu.set_rename_handler(None);
                    } else {
                        rbu.set_rename_handler(Some(Box::new(move |old_p, new_p| {
                            let eval_script = format!(
                                "{script} {}",
                                format_list(&[old_p, new_p])
                            );
                            match eval_global_in_active_interp(&eval_script) {
                                Some((Ok(_), _)) => ErrorCode::Ok as i32,
                                _ => ErrorCode::IoErr as i32,
                            }
                        })));
                    }
                }
            });
            Ok(String::new())
        }

        _ => unreachable!(),
    }
}
