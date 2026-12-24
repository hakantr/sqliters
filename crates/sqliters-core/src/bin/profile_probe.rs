//! Minimal profile probe binary for `tools/c-ref/check-profiles.sh`.
//!
//! Built from `sqliters-core` (which has no `[dev-dependencies]`), so `--no-default-features`
//! and explicit `--features ...` compile the exact requested `SQLITE_OMIT_*` / `SQLITE_ENABLE_*`
//! subset without Cargo unifying workspace dev-dependencies.
#![forbid(unsafe_code)]

use sqliters_core::Connection;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || args[0] == "--compile-options" {
        for opt in sqliters_types::compile_options() {
            println!("{opt}");
        }
        return;
    }
    let conn = Connection::open_in_memory().expect("open :memory:");
    for sql in &args {
        match conn.query(sql, &[]) {
            Ok(qr) => {
                for row in qr.rows {
                    let cols: Vec<String> = row.values().iter().map(|v| v.to_text_lossy()).collect();
                    println!("{}", cols.join("|"));
                }
            }
            Err(e) => {
                println!("ERR:{}", e.message);
            }
        }
    }
}
