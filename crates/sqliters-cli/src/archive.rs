//! Port of the `.archive` / `.ar` command (`sqlite/src/shell.c.in:7486-8318`).
#![forbid(unsafe_code)]

use std::sync::Arc;

use sqliters::{Connection, ErrorCode, StepResult, Value};

use crate::{SHELL_OPEN_APPENDVFS, SHELL_OPEN_UNSPEC, SHELL_OPEN_ZIPFILE, ShellState};

const AR_CMD_CREATE: u8 = 1;
const AR_CMD_UPDATE: u8 = 2;
const AR_CMD_INSERT: u8 = 3;
const AR_CMD_EXTRACT: u8 = 4;
const AR_CMD_LIST: u8 = 5;
const AR_CMD_HELP: u8 = 6;
const AR_CMD_REMOVE: u8 = 7;

const AR_SWITCH_VERBOSE: u8 = 8;
const AR_SWITCH_FILE: u8 = 9;
const AR_SWITCH_DIRECTORY: u8 = 10;
const AR_SWITCH_APPEND: u8 = 11;
const AR_SWITCH_DRYRUN: u8 = 12;
const AR_SWITCH_GLOB: u8 = 13;
const AR_SWITCH_DEBUG: u8 = 14;

/// Format a string as SQLite `sqlite3_mprintf("%Q", s)` (single-quoted with doubled `'`, or `NULL`).
pub(crate) fn sql_quote_opt(s: Option<&str>) -> String {
    match s {
        None => "NULL".to_owned(),
        Some(v) => format!("'{}'", v.replace('\'', "''")),
    }
}

/// Format a string as SQLite `sqlite3_mprintf("%q", s)` (doubled `'`, without outer quotes).
fn sql_escape_q(s: &str) -> String {
    s.replace('\'', "''")
}

/// Format an integer like C `printf("% 10d", v)`.
fn format_c_space_10d(v: i32) -> String {
    let s = v.to_string();
    if v >= 0 {
        if s.len() >= 10 {
            format!(" {s}")
        } else {
            format!("{s:>10}")
        }
    } else {
        format!("{s:>10}")
    }
}

fn col_text(row: &sqliters::Row, idx: usize) -> String {
    match row.get(idx) {
        None | Some(Value::Null) => String::new(),
        Some(v) => String::from_utf8_lossy(&sqliters::core::qrf::value_text(v)).into_owned(),
    }
}

fn col_int(row: &sqliters::Row, idx: usize) -> i32 {
    row.get(idx)
        .map_or(0, |v| v.to_integer_lossy() as i32)
}

#[derive(Default)]
struct ArCommand {
    e_cmd: u8,
    b_verbose: bool,
    b_zip: bool,
    b_dry_run: u8,
    b_append: bool,
    b_glob: bool,
    from_cmd_line: bool,
    z_src_table: Option<String>,
    z_file: Option<String>,
    z_dir: Option<String>,
    args: Vec<String>,
}

/// `arUsage(stderr)` (`shell.c.in:7514-7517`).
fn ar_usage_stderr() -> i32 {
    crate::dotcmd::show_help_to_stderr("archive");
    ErrorCode::Error as i32
}

/// `arUsage(p->out)` (`shell.c.in:7514-7517`).
fn ar_usage_out(p: &mut ShellState) {
    crate::dotcmd::show_help_out(p, "archive");
}

/// `arErrorMsg()` (`shell.c.in:7523-7539`).
fn ar_error_msg(ar: &ArCommand, msg: &str) -> i32 {
    ceprintln!("Error: {msg}");
    if ar.from_cmd_line {
        ceprintln!("Use \"-A\" for more help");
    } else {
        ceprintln!("Use \".archive --help\" for more help");
    }
    ErrorCode::Error as i32
}

/// `arProcessSwitch()` (`shell.c.in:7562-7600`).
fn ar_process_switch(ar: &mut ArCommand, e_switch: u8, z_arg: Option<&str>) -> i32 {
    match e_switch {
        AR_CMD_CREATE
        | AR_CMD_EXTRACT
        | AR_CMD_LIST
        | AR_CMD_REMOVE
        | AR_CMD_UPDATE
        | AR_CMD_INSERT
        | AR_CMD_HELP => {
            if ar.e_cmd != 0 {
                return ar_error_msg(ar, "multiple command options");
            }
            ar.e_cmd = e_switch;
        }
        AR_SWITCH_DRYRUN => {
            if ar.b_dry_run < 2 {
                ar.b_dry_run = 1;
            }
        }
        AR_SWITCH_DEBUG => {
            ar.b_dry_run = 2;
        }
        AR_SWITCH_GLOB => {
            ar.b_glob = true;
        }
        AR_SWITCH_VERBOSE => {
            ar.b_verbose = true;
        }
        AR_SWITCH_APPEND => {
            ar.b_append = true;
            ar.z_file = z_arg.map(str::to_owned);
        }
        AR_SWITCH_FILE => {
            ar.z_file = z_arg.map(str::to_owned);
        }
        AR_SWITCH_DIRECTORY => {
            ar.z_dir = z_arg.map(str::to_owned);
        }
        _ => {}
    }
    0
}

struct ArSwitch {
    z_long: &'static str,
    c_short: Option<u8>,
    e_switch: u8,
    b_arg: bool,
}

const A_SWITCH: &[ArSwitch] = &[
    ArSwitch { z_long: "create", c_short: Some(b'c'), e_switch: AR_CMD_CREATE, b_arg: false },
    ArSwitch { z_long: "extract", c_short: Some(b'x'), e_switch: AR_CMD_EXTRACT, b_arg: false },
    ArSwitch { z_long: "insert", c_short: Some(b'i'), e_switch: AR_CMD_INSERT, b_arg: false },
    ArSwitch { z_long: "list", c_short: Some(b't'), e_switch: AR_CMD_LIST, b_arg: false },
    ArSwitch { z_long: "remove", c_short: Some(b'r'), e_switch: AR_CMD_REMOVE, b_arg: false },
    ArSwitch { z_long: "update", c_short: Some(b'u'), e_switch: AR_CMD_UPDATE, b_arg: false },
    ArSwitch { z_long: "help", c_short: Some(b'h'), e_switch: AR_CMD_HELP, b_arg: false },
    ArSwitch { z_long: "verbose", c_short: Some(b'v'), e_switch: AR_SWITCH_VERBOSE, b_arg: false },
    ArSwitch { z_long: "file", c_short: Some(b'f'), e_switch: AR_SWITCH_FILE, b_arg: true },
    ArSwitch { z_long: "append", c_short: Some(b'a'), e_switch: AR_SWITCH_APPEND, b_arg: true },
    ArSwitch { z_long: "directory", c_short: Some(b'C'), e_switch: AR_SWITCH_DIRECTORY, b_arg: true },
    ArSwitch { z_long: "dryrun", c_short: Some(b'n'), e_switch: AR_SWITCH_DRYRUN, b_arg: false },
    ArSwitch { z_long: "debug", c_short: None, e_switch: AR_SWITCH_DEBUG, b_arg: false },
    ArSwitch { z_long: "glob", c_short: Some(b'g'), e_switch: AR_SWITCH_GLOB, b_arg: false },
];

/// `arParseCommand()` (`shell.c.in:7609-7745`).
fn ar_parse_command(az_arg: &[String], ar: &mut ArCommand) -> i32 {
    let n_arg = az_arg.len();
    if n_arg <= 1 {
        ceprintln!("Wrong number of arguments.  Usage:");
        return ar_usage_stderr();
    }
    let first = az_arg[1].as_str();
    if !first.starts_with('-') {
        // Traditional style [tar] invocation.
        let mut i_arg = 2usize;
        for &ch in first.as_bytes() {
            let Some(opt) = A_SWITCH.iter().find(|s| s.c_short == Some(ch)) else {
                return ar_error_msg(ar, &format!("unrecognized option: {}", ch as char));
            };
            let z_arg = if opt.b_arg {
                if i_arg >= n_arg {
                    return ar_error_msg(ar, &format!("option requires an argument: {}", ch as char));
                }
                let a = az_arg[i_arg].as_str();
                i_arg += 1;
                Some(a)
            } else {
                None
            };
            if ar_process_switch(ar, opt.e_switch, z_arg) != 0 {
                return ErrorCode::Error as i32;
            }
        }
        if i_arg < n_arg {
            ar.args = az_arg[i_arg..].to_vec();
        }
    } else {
        // Non-traditional invocation.
        let mut i_arg = 1usize;
        while i_arg < n_arg {
            let z = az_arg[i_arg].as_str();
            if !z.starts_with('-') {
                ar.args = az_arg[i_arg..].to_vec();
                break;
            }
            let zb = z.as_bytes();
            let n = zb.len();
            if zb.get(1) != Some(&b'-') {
                // One or more short options.
                let mut i = 1usize;
                while i < n {
                    let ch = zb[i];
                    let Some(opt) = A_SWITCH.iter().find(|s| s.c_short == Some(ch)) else {
                        return ar_error_msg(ar, &format!("unrecognized option: {}", ch as char));
                    };
                    let z_arg = if opt.b_arg {
                        if i < n - 1 {
                            let a = &z[i + 1..];
                            i = n;
                            Some(a)
                        } else if i_arg >= n_arg - 1 {
                            return ar_error_msg(
                                ar,
                                &format!("option requires an argument: {}", ch as char),
                            );
                        } else {
                            i_arg += 1;
                            Some(az_arg[i_arg].as_str())
                        }
                    } else {
                        None
                    };
                    if ar_process_switch(ar, opt.e_switch, z_arg) != 0 {
                        return ErrorCode::Error as i32;
                    }
                    i += 1;
                }
            } else if n == 2 {
                // "--" ends option processing.
                if i_arg + 1 < n_arg {
                    ar.args = az_arg[i_arg + 1..].to_vec();
                }
                break;
            } else {
                // Long option "--...".
                let rest = &z[2..];
                let mut matched: Option<&ArSwitch> = None;
                for opt in A_SWITCH {
                    if rest.len() <= opt.z_long.len() && opt.z_long.starts_with(rest) {
                        if matched.is_some() {
                            return ar_error_msg(ar, &format!("ambiguous option: {z}"));
                        }
                        matched = Some(opt);
                    }
                }
                let Some(opt) = matched else {
                    return ar_error_msg(ar, &format!("unrecognized option: {z}"));
                };
                let z_arg = if opt.b_arg {
                    if i_arg >= n_arg - 1 {
                        return ar_error_msg(ar, &format!("option requires an argument: {z}"));
                    }
                    i_arg += 1;
                    Some(az_arg[i_arg].as_str())
                } else {
                    None
                };
                if ar_process_switch(ar, opt.e_switch, z_arg) != 0 {
                    return ErrorCode::Error as i32;
                }
            }
            i_arg += 1;
        }
    }
    if ar.e_cmd == 0 {
        ceprintln!("Required argument missing.  Usage:");
        return ar_usage_stderr();
    }
    0
}

/// `arCheckEntries()` (`shell.c.in:7764-7796`).
fn ar_check_entries(db: &Connection, ar: &mut ArCommand) -> i32 {
    if ar.args.is_empty() {
        return 0;
    }
    let src = ar.z_src_table.as_deref().unwrap_or("");
    let sql = if ar.b_glob {
        format!("SELECT name FROM {src} WHERE glob($name,name)")
    } else {
        format!("SELECT name FROM {src} WHERE name=$name")
    };
    let mut stmt = match db.prepare(&sql) {
        Ok(s) => s,
        Err(e) => {
            ceprintln!("sql error: {} ({})", e.message, e.code as i32);
            return e.code as i32;
        }
    };
    let mut rc = 0i32;
    for arg in &mut ar.args {
        if rc != 0 {
            break;
        }
        while arg.ends_with('/') {
            arg.pop();
        }
        let _ = stmt.bind_named("$name", Value::Text(arg.clone()));
        let mut b_ok = false;
        match stmt.step() {
            Ok(StepResult::Row(_)) => b_ok = true,
            Ok(StepResult::Done) => {}
            Err(e) => {
                ceprintln!("SQL error: {}", e.message);
                rc = e.code as i32;
            }
        }
        if let Err(e) = stmt.reset()
            && rc == 0
        {
            ceprintln!("SQL error: {}", e.message);
            rc = e.code as i32;
        }
        if rc == 0 && !b_ok {
            ceprintln!("not found in archive: {arg}");
            rc = ErrorCode::Error as i32;
        }
    }
    rc
}

/// `arWhereClause()` (`shell.c.in:7806-7847`).
fn ar_where_clause(rc: i32, ar: &ArCommand) -> Option<String> {
    if rc != 0 {
        return None;
    }
    if ar.args.is_empty() {
        return Some("1".to_owned());
    }
    let mut z1 = if ar.b_glob {
        String::new()
    } else {
        "name IN(".to_owned()
    };
    let mut z2 = String::new();
    let mut sep1 = "";
    let mut sep2 = "";
    for z in &ar.args {
        let n = z.len();
        let q = sql_escape_q(z);
        if ar.b_glob {
            z1.push_str(sep2);
            z1.push_str(&format!("name GLOB '{q}'"));
            z2.push_str(sep2);
            z2.push_str(&format!("substr(name,1,{}) GLOB '{q}/'", n + 1));
        } else {
            z1.push_str(sep1);
            z1.push_str(&format!("'{q}'"));
            z2.push_str(sep2);
            z2.push_str(&format!("substr(name,1,{}) = '{q}/'", n + 1));
        }
        sep1 = ", ";
        sep2 = " OR ";
    }
    Some(format!(
        "({z1}{} OR (name GLOB '*/*' AND ({z2}))) ",
        if ar.b_glob { "" } else { ")" }
    ))
}

/// `arListCommand()` (`shell.c.in:7852-7886`).
fn ar_list_command(p: &mut ShellState, db: &Connection, ar: &mut ArCommand) -> i32 {
    let mut rc = ar_check_entries(db, ar);
    let z_where = ar_where_clause(rc, ar);
    if rc != 0 {
        return rc;
    }
    let cols = if ar.b_verbose {
        "lsmode(mode), sz, datetime(mtime, 'unixepoch'), name"
    } else {
        "name"
    };
    let sql = format!(
        "SELECT {cols} FROM {} WHERE {}",
        ar.z_src_table.as_deref().unwrap_or(""),
        z_where.as_deref().unwrap_or("")
    );
    let mut stmt = match db.prepare(&sql) {
        Ok(s) => s,
        Err(e) => {
            ceprintln!("sql error: {} ({})", e.message, e.code as i32);
            return e.code as i32;
        }
    };
    if ar.b_dry_run != 0 {
        p.outs(&format!("{sql}\n"));
    } else {
        loop {
            match stmt.step() {
                Ok(StepResult::Row(row)) => {
                    if ar.b_verbose {
                        let c0 = col_text(&row, 0);
                        let c1 = format_c_space_10d(col_int(&row, 1));
                        let c2 = col_text(&row, 2);
                        let c3 = col_text(&row, 3);
                        p.outs(&format!("{c0} {c1}  {c2}  {c3}\n"));
                    } else {
                        p.outs(&format!("{}\n", col_text(&row, 0)));
                    }
                }
                Ok(StepResult::Done) => break,
                Err(e) => {
                    ceprintln!("SQL error: {}", e.message);
                    rc = e.code as i32;
                    break;
                }
            }
        }
    }
    if let Err(e) = stmt.reset()
        && rc == 0
    {
        ceprintln!("SQL error: {}", e.message);
        rc = e.code as i32;
    }
    rc
}

/// `arRemoveCommand()` (`shell.c.in:7891-7926`).
fn ar_remove_command(p: &mut ShellState, db: &Connection, ar: &mut ArCommand) -> i32 {
    let mut rc = 0i32;
    let mut z_where: Option<String> = None;
    if !ar.args.is_empty() {
        rc = ar_check_entries(db, ar);
        z_where = ar_where_clause(rc, ar);
    }
    if rc == 0 {
        let z_sql = format!(
            "DELETE FROM {} WHERE {};",
            ar.z_src_table.as_deref().unwrap_or(""),
            z_where.as_deref().unwrap_or("")
        );
        if ar.b_dry_run != 0 {
            p.outs(&format!("{z_sql}\n"));
        } else {
            match db.execute("SAVEPOINT ar;") {
                Ok(_) => match db.execute(&z_sql) {
                    Ok(_) => {
                        if let Err(e) = db.execute("RELEASE ar;") {
                            rc = e.code as i32;
                        }
                    }
                    Err(e) => {
                        rc = e.code as i32;
                        let _ = db.execute_batch("ROLLBACK TO ar; RELEASE ar;");
                        // shell.c.in:7918: cli_printf(stdout, "ERROR: %s\n", zErr);
                        p.stdouts(&format!("ERROR: {}\n", e.message));
                    }
                },
                Err(e) => {
                    rc = e.code as i32;
                }
            }
        }
    }
    rc
}

/// `arExtractCommand()` (`shell.c.in:7931-8038`).
fn ar_extract_command(p: &mut ShellState, db: &Connection, ar: &mut ArCommand) -> i32 {
    let mut rc = ar_check_entries(db, ar);
    let z_where = ar_where_clause(rc, ar);
    if rc != 0 {
        return rc;
    }
    let z_dir = match &ar.z_dir {
        Some(d) => format!("{d}/"),
        None => String::new(),
    };
    let extra = if ar.b_zip {
        "data"
    } else {
        "sqlar_uncompress(data, sz)"
    };
    let sql = format!(
        "WITH dest(dpath,dlen) AS (\n\
         \x20 SELECT realpath($dir) || '/',\n\
         \x20 1+length(realpath($dir))\n\
         )\n\
         SELECT\n\
         \x20   ($dir || name),\n\
         \x20   CASE $dryrun\n\
         \x20     WHEN 0 THEN writefile($dir||name, {extra}, mode, mtime)\n\
         \x20     WHEN 1 THEN 0\n\
         \x20     ELSE shell_putsnl(format('writefile(%Q,%s,%0o,%d)',\
         $dir||name,quote({extra}),mode,mtime)) IS NULL\n\
         \x20     END\n\
         \x20 FROM dest CROSS JOIN {}\n\
         \x20WHERE ({})\n\
         \x20  AND (CASE $pass WHEN 0 THEN (mode&0xf000)<>0xa000\n\
         \x20                  WHEN 1 THEN (mode&0xf000)=0xa000\n\
         \x20                  ELSE data IS NULL END)\n\
         \x20  AND dpath=substr(realpath($dir||name),1,dlen)\n\
         \x20  AND name NOT GLOB '*..[/\\]*'\n",
        ar.z_src_table.as_deref().unwrap_or(""),
        z_where.as_deref().unwrap_or("")
    );
    let mut stmt = match db.prepare(&sql) {
        Ok(s) => s,
        Err(e) => {
            ceprintln!("sql error: {} ({})", e.message, e.code as i32);
            return e.code as i32;
        }
    };
    let _ = stmt.bind_named("$dir", Value::Text(z_dir));
    let _ = stmt.bind_named("$dryrun", Value::Integer(i64::from(ar.b_dry_run)));
    for pass in 0..3i64 {
        if ar.b_dry_run >= 2 {
            p.outs(&format!("*** BEGIN PASS {} ***\n", pass + 1));
        }
        let _ = stmt.bind_named("$pass", Value::Integer(pass));
        if ar.b_dry_run != 0 && pass == 0 {
            p.outs(&format!("{sql}\n"));
        }
        while rc == 0 {
            match stmt.step() {
                Ok(StepResult::Row(row)) => {
                    if pass == 0 && ar.b_verbose {
                        p.outs(&format!("{}\n", col_text(&row, 0)));
                    }
                }
                Ok(StepResult::Done) => break,
                Err(e) => {
                    ceprintln!("SQL error: {}", e.message);
                    rc = e.code as i32;
                    break;
                }
            }
        }
        if ar.b_dry_run == 1 {
            break;
        }
        if let Err(e) = stmt.reset()
            && rc == 0
        {
            ceprintln!("SQL error: {}", e.message);
            rc = e.code as i32;
        }
        if ar.b_dry_run >= 2 {
            p.outs(&format!("*** END PASS {} ***\n", pass + 1));
        }
    }
    rc
}

/// `arExecSql()` (`shell.c.in:8043-8058`).
fn ar_exec_sql(p: &mut ShellState, db: &Connection, ar: &ArCommand, z_sql: &str) -> i32 {
    if ar.b_dry_run != 0 {
        p.outs(&format!("{z_sql}\n"));
        return 0;
    }
    match db.execute(z_sql) {
        Ok(_) => 0,
        Err(e) => {
            // shell.c.in:8052: cli_printf(stdout, "ERROR: %s\n", zErr);
            p.stdouts(&format!("ERROR: {}\n", e.message));
            e.code as i32
        }
    }
}

/// `arCreateOrUpdateCommand()` (`shell.c.in:8076-8183`).
fn ar_create_or_update_command(
    p: &mut ShellState,
    db: &Connection,
    ar: &ArCommand,
    b_update: bool,
    b_only_if_changed: bool,
) -> i32 {
    const Z_CREATE: &str = "CREATE TABLE IF NOT EXISTS sqlar(\n\
         \x20 name TEXT PRIMARY KEY,  -- name of the file\n\
         \x20 mode INT,               -- access permissions\n\
         \x20 mtime INT,              -- last modification time\n\
         \x20 sz INT,                 -- original file size\n\
         \x20 data BLOB               -- compressed content\n\
         )";
    const Z_DROP: &str = "DROP TABLE IF EXISTS sqlar";

    let _ = ar_exec_sql(p, db, ar, "PRAGMA page_size=512");
    let mut rc = ar_exec_sql(p, db, ar, "SAVEPOINT ar;");
    if rc != 0 {
        return rc;
    }
    let z_tab: String;
    if ar.b_zip {
        if let Some(z_file) = ar.z_file.as_deref() {
            let mut r = [0u8; 8];
            sqliters::types::prng::randomness(&mut r);
            z_tab = format!("zip{:016x}", u64::from_ne_bytes(r));
            let z_sql = format!(
                "CREATE VIRTUAL TABLE temp.{z_tab} USING zipfile({})",
                sql_quote_opt(Some(z_file))
            );
            rc = ar_exec_sql(p, db, ar, &z_sql);
        } else {
            z_tab = "zip".to_owned();
        }
    } else {
        z_tab = "sqlar".to_owned();
        if !b_update {
            rc = ar_exec_sql(p, db, ar, Z_DROP);
        }
        if rc == 0 {
            rc = ar_exec_sql(p, db, ar, Z_CREATE);
        }
    }
    if rc == 0 {
        let z_exists = if b_only_if_changed {
            format!(
                " AND NOT EXISTS(\
                 SELECT 1 FROM {z_tab} AS mem \
                 WHERE mem.name=disk.name \
                 AND mem.mtime=disk.mtime \
                 AND mem.mode=disk.mode)"
            )
        } else {
            String::new()
        };
        let name_col = if ar.b_verbose {
            "shell_putsnl(name)"
        } else {
            "name"
        };
        let dir_q = sql_quote_opt(ar.z_dir.as_deref());
        for arg in &ar.args {
            if rc != 0 {
                break;
            }
            let arg_q = sql_quote_opt(Some(arg));
            let z_sql2 = if ar.b_zip {
                format!(
                    "REPLACE INTO {z_tab}(name,mode,mtime,data)\n\
                     \x20 SELECT\n\
                     \x20   {name_col},\n\
                     \x20   mode,\n\
                     \x20   mtime,\n\
                     \x20   data\n\
                     \x20 FROM fsdir({arg_q},{dir_q}) AS disk\n\
                     \x20 WHERE lsmode(mode) NOT LIKE '?%'{z_exists};"
                )
            } else {
                format!(
                    "REPLACE INTO {z_tab}(name,mode,mtime,sz,data)\n\
                     \x20 SELECT\n\
                     \x20   {name_col},\n\
                     \x20   mode,\n\
                     \x20   mtime,\n\
                     \x20   CASE substr(lsmode(mode),1,1)\n\
                     \x20     WHEN '-' THEN length(data)\n\
                     \x20     WHEN 'd' THEN 0\n\
                     \x20     ELSE -1 END,\n\
                     \x20   sqlar_compress(data)\n\
                     \x20 FROM fsdir({arg_q},{dir_q}) AS disk\n\
                     \x20 WHERE lsmode(mode) NOT LIKE '?%'{z_exists};"
                )
            };
            rc = ar_exec_sql(p, db, ar, &z_sql2);
        }
    }
    if rc != 0 {
        let _ = db.execute_batch("ROLLBACK TO ar; RELEASE ar;");
    } else {
        rc = ar_exec_sql(p, db, ar, "RELEASE ar;");
        if ar.b_zip && ar.z_file.is_some() {
            let z_sql = format!("DROP TABLE {z_tab}");
            let _ = ar_exec_sql(p, db, ar, &z_sql);
        }
    }
    rc
}

/// `arDotCommand()` (`shell.c.in:8188-8313`).
pub(crate) fn ar_dot_command(p: &mut ShellState, from_cmd_line: bool, az_arg: &[String]) -> i32 {
    let mut cmd = ArCommand {
        from_cmd_line,
        ..ArCommand::default()
    };
    let rc = ar_parse_command(az_arg, &mut cmd);
    if rc != 0 {
        return rc;
    }

    let mut e_db_type = if let Some(z_file) = cmd.z_file.as_deref() {
        crate::deduce_database_type(z_file, true)
    } else {
        p.open_kind
    };

    let mut private_db: Option<Connection> = None;

    if e_db_type == SHELL_OPEN_ZIPFILE {
        if cmd.e_cmd == AR_CMD_REMOVE
            && let Some(z_file) = cmd.z_file.as_deref()
        {
            // The zipfile() table-valued function is read-only, so remove
            // entries via a writable "zip" table in a private database.
            let z_sql = format!(
                "CREATE VIRTUAL TABLE zip USING zipfile({})",
                sql_quote_opt(Some(z_file))
            );
            match Connection::open_in_memory_with_options(crate::cli_open_options()) {
                Ok(c) => {
                    let _ = sqliters::core::misc_ext::zipfile::register_zipfile(&c);
                    if let Err(e) = c.execute(&z_sql) {
                        ceprintln!("cannot open file: {} ({})", z_file, e.message);
                        let _ = c.try_close();
                        return e.code as i32;
                    }
                    private_db = Some(c);
                }
                Err(e) => {
                    ceprintln!("cannot open file: {} ({})", z_file, e.message);
                    return e.code as i32;
                }
            }
        }
        if matches!(cmd.e_cmd, AR_CMD_EXTRACT | AR_CMD_LIST | AR_CMD_REMOVE) {
            cmd.z_src_table = Some(if cmd.z_file.is_none() || cmd.e_cmd == AR_CMD_REMOVE {
                "zip".to_owned()
            } else {
                format!("zipfile({})", sql_quote_opt(cmd.z_file.as_deref()))
            });
        }
        cmd.b_zip = true;
    } else if let Some(z_file) = cmd.z_file.as_deref() {
        if cmd.b_append {
            e_db_type = SHELL_OPEN_APPENDVFS;
        }
        let writable = matches!(
            cmd.e_cmd,
            AR_CMD_CREATE | AR_CMD_INSERT | AR_CMD_REMOVE | AR_CMD_UPDATE
        );
        if cmd.b_dry_run != 0 {
            p.outs(&format!(
                "-- open database '{}'{}",
                z_file,
                if e_db_type == SHELL_OPEN_APPENDVFS {
                    " using 'apndvfs'"
                } else {
                    ""
                }
            ));
            p.outs("\n");
        }
        match crate::open_connection(
            Some(z_file),
            !writable,
            writable,
            false,
            false,
            e_db_type == SHELL_OPEN_APPENDVFS,
            0,
        ) {
            Ok(c) => {
                #[cfg(unix)]
                {
                    let _ = sqliters::core::misc_ext::fileio::register_fileio_functions(&c);
                    let _ = c.register_module(Arc::new(crate::fsdir::FsDirModule::new(
                        Arc::clone(&p.fsdir_max_length),
                    )));
                }
                let _ = sqliters::core::misc_ext::sqlar::register_sqlar(&c);
                let _ = crate::dotcmd::register_shell_putsnl(&c, Arc::clone(&p.out_sink));
                private_db = Some(c);
            }
            Err(e) => {
                let msg = match e.code {
                    ErrorCode::NoMem | ErrorCode::NotADb | ErrorCode::Error | ErrorCode::Misuse => {
                        e.message.as_str()
                    }
                    _ => "unable to open database file",
                };
                ceprintln!("cannot open file: {z_file} ({msg})");
                return e.code as i32;
            }
        }
    }

    // Temporarily move `p.db` out if we operate on it so `p.outs(...)` can borrow `p` mutably
    // alongside `&Connection`. Restored unconditionally below.
    let taken_main = if private_db.is_none() {
        p.db.take()
    } else {
        None
    };

    let rc = {
        let db_ref = private_db.as_ref().or(taken_main.as_ref());
        if let Some(db) = db_ref {
            let mut rc = 0i32;
            if cmd.z_src_table.is_none() && !cmd.b_zip && cmd.e_cmd != AR_CMD_HELP {
                if cmd.e_cmd != AR_CMD_CREATE
                    && db.table_column_metadata(None, "sqlar", Some("name")).is_err()
                {
                    ceprintln!("database does not contain an 'sqlar' table");
                    rc = ErrorCode::Error as i32;
                } else {
                    cmd.z_src_table = Some("sqlar".to_owned());
                }
            }
            if rc == 0 {
                rc = match cmd.e_cmd {
                    AR_CMD_CREATE => ar_create_or_update_command(p, db, &cmd, false, false),
                    AR_CMD_EXTRACT => ar_extract_command(p, db, &mut cmd),
                    AR_CMD_LIST => ar_list_command(p, db, &mut cmd),
                    AR_CMD_HELP => {
                        ar_usage_out(p);
                        0
                    }
                    AR_CMD_INSERT => ar_create_or_update_command(p, db, &cmd, true, false),
                    AR_CMD_REMOVE => ar_remove_command(p, db, &mut cmd),
                    _ => ar_create_or_update_command(p, db, &cmd, true, true),
                };
            }
            rc
        } else if cmd.e_cmd == AR_CMD_HELP {
            ar_usage_out(p);
            0
        } else {
            ErrorCode::Error as i32
        }
    };

    if let Some(db) = taken_main {
        p.db = Some(db);
    }
    if let Some(db) = private_db {
        let _ = db.try_close();
    }
    let _ = SHELL_OPEN_UNSPEC;
    rc
}
