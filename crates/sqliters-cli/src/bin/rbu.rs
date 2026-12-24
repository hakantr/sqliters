//! Standalone `rbu` command-line utility ported from `sqlite/ext/rbu/rbu.c`.
#![forbid(unsafe_code)]

use std::io::Write;
use std::process;

use sqliters::rbu::Sqlite3Rbu;
use sqliters::types::ErrorCode;

fn usage(argv0: &str) -> ! {
    eprint!(
        "Usage: {argv0} ?OPTIONS? TARGET-DB RBU-DB\n\
\n\
Where options are:\n\
\n\
    -step NSTEP\n\
    -statstep NSTATSTEP\n\
    -vacuum\n\
    -presql SQL\n\
\n\
  If the -vacuum switch is not present, argument RBU-DB must be an RBU\n\
  database containing an update suitable for target database TARGET-DB.\n\
  Or, if -vacuum is specified, then TARGET-DB is a database to vacuum using\n\
  RBU, and RBU-DB is used as the state database for the vacuum (refer to\n\
  API documentation for details).\n\
\n\
  If NSTEP is set to less than or equal to zero (the default value), this \n\
  program attempts to perform the entire update or vacuum operation before\n\
  exiting\n\
\n\
  If NSTEP is greater than zero, then a maximum of NSTEP calls are made\n\
  to sqlite3rbu_step(). If the RBU update has not been completely applied\n\
  after the NSTEP'th call is made, the state is saved in the database RBU-DB\n\
  and the program exits. Subsequent invocations of this (or any other RBU)\n\
  application will use this state to resume applying the RBU update to the\n\
  target db.\n\
\n"
    );
    process::exit(1);
}

fn report_default_vfs() {
    let name = sqliters::vfs::vfs_find(None)
        .map(|v| v.name().to_string())
        .unwrap_or_else(|| "NULL".to_string());
    println!("default vfs is \"{name}\"");
}

fn report_rbu_vfs(rbu: &Sqlite3Rbu) {
    if let Some(db) = rbu.db(false) {
        match db.file_control_vfsname(Some("main")) {
            Ok(Some(name)) => println!("using vfs \"{name}\""),
            _ => println!("vfs name not available"),
        }
    }
}

fn c_atoi(s: &str) -> i32 {
    let s = s.trim_start();
    let bytes = s.as_bytes();
    let mut i = 0;
    let mut neg = false;
    if i < bytes.len() && (bytes[i] == b'-' || bytes[i] == b'+') {
        neg = bytes[i] == b'-';
        i += 1;
    }
    let mut acc: i64 = 0;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        acc = acc.saturating_mul(10).saturating_add(i64::from(bytes[i] - b'0'));
        i += 1;
    }
    if neg {
        (-acc) as i32
    } else {
        acc as i32
    }
}

fn main() {
    sqliters::types::set_rbu_option(true);
    if sqliters::vfs::vfs_find(None).is_none() {
        sqliters::vfs::vfs_register(std::sync::Arc::new(sqliters::vfs::OsVfs::default()), true);
    }

    let args: Vec<String> = std::env::args().collect();
    if args.len() < 3 {
        usage(args.first().map(String::as_str).unwrap_or("rbu"));
    }

    let mut n_step: i32 = 0;
    let mut n_stat_step: i32 = 0;
    let mut b_vacuum = false;
    let mut pre_sql: Option<String> = None;

    let n_argc = args.len() - 2;
    let mut i = 1usize;
    while i < n_argc {
        let arg = &args[i];
        let n = arg.len();
        if n > 1 && n <= 8 && "-vacuum".starts_with(arg) {
            b_vacuum = true;
        } else if n > 1 && n <= 7 && "-presql".starts_with(arg) && i + 1 < n_argc {
            i += 1;
            pre_sql = Some(args[i].clone());
        } else if n > 1 && n <= 5 && "-step".starts_with(arg) && i + 1 < n_argc {
            i += 1;
            n_step = c_atoi(&args[i]);
        } else if n > 1 && n <= 9 && "-statstep".starts_with(arg) && i + 1 < n_argc {
            i += 1;
            n_stat_step = c_atoi(&args[i]);
        } else {
            usage(&args[0]);
        }
        i += 1;
    }

    let z_target = &args[args.len() - 2];
    let z_rbu = &args[args.len() - 1];

    report_default_vfs();

    let mut rbu = if b_vacuum {
        Sqlite3Rbu::vacuum(Some(z_target), Some(z_rbu))
    } else {
        Sqlite3Rbu::open(Some(z_target), Some(z_rbu), None)
    };
    report_rbu_vfs(&rbu);

    let mut rc = ErrorCode::Ok as i32;
    let mut errmsg: Option<String> = None;
    let mut n_progress: i64 = 0;

    if let Some(ref sql) = pre_sql {
        if let Some(db_main) = rbu.db(false)
            && let Err(e) = db_main.execute_batch(sql)
        {
            rc = e.code as i32;
            errmsg = Some(e.message);
        }
        if rc == ErrorCode::Ok as i32
            && let Some(db_rbu) = rbu.db(true)
            && let Err(e) = db_rbu.execute_batch(sql)
        {
            rc = e.code as i32;
            errmsg = Some(e.message);
        }
    }

    if rc == ErrorCode::Ok as i32 {
        let mut step_i: i32 = 0;
        while (n_step <= 0 || step_i < n_step) && rbu.step() == ErrorCode::Ok as i32 {
            if n_stat_step > 0 && (step_i % n_stat_step) == 0 {
                let n_used = sqliters::types::membudget::memory_used();
                let n_highwater = sqliters::types::membudget::memory_highwater(false);
                print!("memory used={n_used} highwater={n_highwater}");
                if !b_vacuum {
                    let (one, two) = rbu.bp_progress();
                    println!("  progress={one}/{two}");
                } else {
                    println!();
                }
                let _ = std::io::stdout().flush();
            }
            step_i += 1;
        }
        n_progress = rbu.progress();
        let (close_rc, close_err) = rbu.close();
        rc = close_rc;
        errmsg = close_err;
    }

    if rc == ErrorCode::Ok as i32 {
        println!("SQLITE_OK: rbu update incomplete ({n_progress} operations so far)");
    } else if rc == ErrorCode::Done as i32 {
        println!("SQLITE_DONE: rbu update completed ({n_progress} operations)");
    } else {
        eprintln!(
            "error={rc}: {}",
            errmsg.as_deref().unwrap_or("(null)")
        );
    }

    if n_stat_step > 0 {
        let n_used = sqliters::types::membudget::memory_used();
        let n_highwater = sqliters::types::membudget::memory_highwater(false);
        println!("memory used={n_used} highwater={n_highwater}");
    }

    if rc != ErrorCode::Ok as i32 && rc != ErrorCode::Done as i32 {
        process::exit(1);
    }
}
