//! Phase 2 — Step 2-A (`Adım 2-A`) Integration & C SQLite 3.54.1 Differential Suite:
//! - **Group 46**: `ExecutionServices` & `BtreeAccess` trait boundary, standalone `VdbeVm` execution
//!   without `Connection`, disjoint borrow composition (`&mut Btree` + `ExecutionContext`), custom
//!   scalar functions, custom collations, progress callbacks, and interrupt propagation across both
//!   compiled `VdbeVm` and relational interpreter paths.
//! - **Group 64**: Structural `QualifiedName` & `ColumnRef` AST nodes, `ATTACH`/`DETACH` parsing and
//!   controlled runtime diagnostics, quoted identifiers containing `.`, 1/2/3-part column & wildcard
//!   resolution, `IN [schema.]table`, `sqlite_schema.sql` normalization parity, and DML alias vs
//!   `RETURNING` scope/wildcard rules differentially verified against C SQLite 3.54.1.
//! - **Group 65**: `RuntimeValue { value: Value, subtype: u8 }` ephemeral subtype contract, `SUBTYPE(X)`,
//!   low-8-bit `0xff` truncation, `FunctionFlags::SUBTYPE` (arguments keep their subtype, as in C),
//!   `FunctionFlags::RESULT_SUBTYPE` strict enforcement (`SQLITE_STRICT_SUBTYPE`), disk record codec
//!   non-persistence, and subquery/CTE/compound boundaries differentially verified against C SQLite 3.54.1.
#![forbid(unsafe_code)]

use std::cmp::Ordering;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering as AtomicOrdering};
use std::sync::{Arc, OnceLock};

use sqliters::btree::Btree;
use sqliters::syntax::{
    ColumnRef, Expr, QualifiedName, ResultColumn, SelectCore, Stmt, TableOrSubquery, parse_one,
};
use sqliters::types::{
    DatabaseId, ErrorCode, ExecutionServices, FunctionFlags, MAX_DB_SLOTS, Result, RuntimeValue,
    SQLITE_MAX_ATTACHED, SqliteError, Value, decode_record, encode_record,
    enforce_result_subtype_contract, strip_unsubscribed_subtypes,
};
use sqliters::vdbe::{
    BtreeAccess, Instruction, Opcode, P4, VdbeProgram, VdbeVm, VmRuntimeContext, VmStep,
};
use sqliters::{Connection, StepResult};

// ============================================================================
// Out-of-Tree C SQLite 3.54.1 Reference Helper (`target/sqlite-ref/c_p2a_helper`)
// ============================================================================

const C_P2A_HELPER_SOURCE: &str = r#"
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include "sqlite3.h"

static void c_test_set_subtype(
    sqlite3_context *ctx,
    int argc,
    sqlite3_value **argv
) {
    (void)argc;
    sqlite3_result_value(ctx, argv[0]);
    unsigned int sub = (unsigned int)sqlite3_value_int64(argv[1]);
    sqlite3_result_subtype(ctx, sub);
}

static void c_test_plain_arg_subtype(
    sqlite3_context *ctx,
    int argc,
    sqlite3_value **argv
) {
    (void)argc;
    sqlite3_result_int(ctx, (int)sqlite3_value_subtype(argv[0]));
}

static int c_rev_collation(void *unused, int n1, const void *p1, int n2, const void *p2) {
    (void)unused;
    int min_n = n1 < n2 ? n1 : n2;
    int cmp = memcmp(p1, p2, (size_t)min_n);
    if (cmp == 0) {
        cmp = (n1 < n2) ? -1 : (n1 > n2 ? 1 : 0);
    }
    return -cmp;
}

static int print_row_cb(void *unused, int argc, char **argv, char **col_names) {
    (void)unused;
    (void)col_names;
    for (int i = 0; i < argc; i++) {
        if (i > 0) fputc('|', stdout);
        fputs(argv[i] ? argv[i] : "NULL", stdout);
    }
    fputc('\n', stdout);
    return 0;
}

int main(int argc, char **argv) {
    if (argc != 3) {
        fprintf(stderr, "usage: c_p2a_helper <db_path> <sql>\n");
        return 2;
    }
    sqlite3 *db = NULL;
    int rc = sqlite3_open_v2(
        argv[1],
        &db,
        SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE | SQLITE_OPEN_URI,
        NULL
    );
    if (rc != SQLITE_OK) {
        fprintf(stderr, "OPEN_ERR rc=%d msg=%s\n", rc, db ? sqlite3_errmsg(db) : "oom");
        if (db) sqlite3_close(db);
        return 2;
    }

    sqlite3_create_function_v2(
        db,
        "test_set_subtype",
        2,
        SQLITE_UTF8 | SQLITE_DETERMINISTIC | SQLITE_SUBTYPE | SQLITE_RESULT_SUBTYPE,
        NULL,
        c_test_set_subtype,
        NULL,
        NULL,
        NULL
    );
    sqlite3_create_function_v2(
        db,
        "test_bad_subtype",
        2,
        SQLITE_UTF8 | SQLITE_DETERMINISTIC | SQLITE_SUBTYPE,
        NULL,
        c_test_set_subtype,
        NULL,
        NULL,
        NULL
    );
    sqlite3_create_function_v2(
        db,
        "test_plain_arg_subtype",
        1,
        SQLITE_UTF8 | SQLITE_DETERMINISTIC | SQLITE_INNOCUOUS,
        NULL,
        c_test_plain_arg_subtype,
        NULL,
        NULL,
        NULL
    );
    sqlite3_create_collation(db, "rev", SQLITE_UTF8, NULL, c_rev_collation);

    char *errmsg = NULL;
    rc = sqlite3_exec(db, argv[2], print_row_cb, NULL, &errmsg);
    if (rc != SQLITE_OK) {
        fprintf(
            stderr,
            "EXEC_ERR rc=%d msg=%s\n",
            rc,
            errmsg ? errmsg : sqlite3_errmsg(db)
        );
        sqlite3_free(errmsg);
        sqlite3_close(db);
        return 3;
    }
    sqlite3_close(db);
    return 0;
}
"#;

fn c_p2a_helper() -> &'static Path {
    static HELPER_BIN: OnceLock<PathBuf> = OnceLock::new();
    HELPER_BIN.get_or_init(|| {
        let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let sqlite_src_dir = workspace_root.join("sqlite");
        let ref_root = workspace_root.join("target").join("sqlite-ref");
        let amalg_dir = ref_root.join("amalg");
        fs::create_dir_all(&amalg_dir).expect("create target/sqlite-ref/amalg");

        let sqlite3_c = amalg_dir.join("sqlite3.c");
        let sqlite3_h = amalg_dir.join("sqlite3.h");
        if !sqlite3_c.exists() || !sqlite3_h.exists() {
            let make_out = Command::new("make")
                .arg("-C")
                .arg(&amalg_dir)
                .arg("-f")
                .arg(sqlite_src_dir.join("Makefile.linux-generic"))
                .arg(format!("TOP={}", sqlite_src_dir.display()))
                .arg("sqlite3.c")
                .output()
                .expect("invoke make for out-of-tree sqlite3.c");
            assert!(
                make_out.status.success(),
                "failed building sqlite3.c:\n{}",
                String::from_utf8_lossy(&make_out.stderr)
            );
        }

        let strict_o = ref_root.join("sqlite3_strict_subtype.o");
        if !strict_o.exists() {
            let tmp_o = ref_root.join(format!("sqlite3_strict.{}.o.tmp", std::process::id()));
            let cc_o = Command::new("cc")
                .args(["-O2", "-pthread", "-DSQLITE_STRICT_SUBTYPE=1", "-c"])
                .arg("-I")
                .arg(&amalg_dir)
                .arg(&sqlite3_c)
                .arg("-o")
                .arg(&tmp_o)
                .output()
                .expect("compile sqlite3_strict_subtype.o");
            assert!(
                cc_o.status.success(),
                "failed compiling sqlite3_strict_subtype.o:\n{}",
                String::from_utf8_lossy(&cc_o.stderr)
            );
            let _ = fs::rename(&tmp_o, &strict_o);
        }

        let helper_c = ref_root.join("c_p2a_helper.c");
        let helper_bin = ref_root.join("c_p2a_helper");
        let need_rebuild = !helper_bin.exists()
            || fs::read_to_string(&helper_c)
                .map(|cur| cur != C_P2A_HELPER_SOURCE)
                .unwrap_or(true);
        if need_rebuild {
            fs::write(&helper_c, C_P2A_HELPER_SOURCE).expect("write c_p2a_helper.c");
            let tmp_bin = ref_root.join(format!("c_p2a_helper.{}.tmp", std::process::id()));
            let cc_bin = Command::new("cc")
                .args(["-O2", "-pthread"])
                .arg("-I")
                .arg(&amalg_dir)
                .arg(&helper_c)
                .arg(&strict_o)
                .args(["-lm", "-ldl", "-o"])
                .arg(&tmp_bin)
                .output()
                .expect("link c_p2a_helper");
            assert!(
                cc_bin.status.success(),
                "failed linking c_p2a_helper:\n{}",
                String::from_utf8_lossy(&cc_bin.stderr)
            );
            let _ = fs::rename(&tmp_bin, &helper_bin);
        }
        helper_bin
    })
}

fn run_c_sql(sql: &str) -> std::result::Result<Vec<String>, String> {
    let out = Command::new(c_p2a_helper())
        .arg(":memory:")
        .arg(sql)
        .output()
        .expect("spawn c_p2a_helper");
    if out.status.success() {
        let stdout = String::from_utf8_lossy(&out.stdout);
        let lines = stdout.lines().map(str::to_owned).collect::<Vec<String>>();
        Ok(lines)
    } else {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        Err(stderr)
    }
}

fn format_rust_val_like_c(v: &Value) -> String {
    match v {
        Value::Null => "NULL".to_owned(),
        Value::Integer(i) => i.to_string(),
        Value::Real(r) => format!("{r}"),
        Value::Text(s) => s.clone(),
        Value::Blob(b) => String::from_utf8_lossy(b).into_owned(),
    }
}

fn run_rust_script(conn: &Connection, sql: &str) -> std::result::Result<Vec<String>, SqliteError> {
    let mut cur = sql.to_owned();
    let mut out_lines = Vec::new();
    while !cur.trim().is_empty() {
        let mut stmt = conn.prepare(&cur)?;
        let next_tail = stmt.tail().to_owned();
        while let StepResult::Row(row) = stmt.step()? {
            let line = row
                .values()
                .iter()
                .map(format_rust_val_like_c)
                .collect::<Vec<_>>()
                .join("|");
            out_lines.push(line);
        }
        cur = next_tail;
    }
    Ok(out_lines)
}

// ============================================================================
// Group 46: `ExecutionServices` & `BtreeAccess` Boundary Tests
// ============================================================================

struct StandaloneMockServices {
    interrupted: bool,
    interrupt_after_ticks: Option<usize>,
    ticks: usize,
    scalar_calls: Vec<String>,
    collation_calls: usize,
}

impl StandaloneMockServices {
    fn new() -> Self {
        Self {
            interrupted: false,
            interrupt_after_ticks: None,
            ticks: 0,
            scalar_calls: Vec::new(),
            collation_calls: 0,
        }
    }
}

impl ExecutionServices for StandaloneMockServices {
    fn check_interrupted(&mut self) -> Result<()> {
        if self.interrupted {
            return Err(SqliteError::new(ErrorCode::Interrupt, "interrupted"));
        }
        Ok(())
    }

    fn tick_progress(&mut self) -> Result<()> {
        self.ticks += 1;
        if let Some(limit) = self.interrupt_after_ticks
            && self.ticks >= limit
        {
            return Err(SqliteError::new(ErrorCode::Interrupt, "interrupted"));
        }
        Ok(())
    }

    fn call_scalar(&mut self, name: &str, args: &[RuntimeValue]) -> Result<RuntimeValue> {
        self.scalar_calls.push(name.to_owned());
        match name {
            "mock_tag" => {
                let flags = FunctionFlags::DETERMINISTIC | FunctionFlags::RESULT_SUBTYPE;
                let mut scratch = Vec::new();
                let filtered = strip_unsubscribed_subtypes(flags, args, &mut scratch);
                let out = RuntimeValue::with_subtype(filtered[0].value.clone(), 0x14A);
                enforce_result_subtype_contract(name, flags, true, out)
            }
            "mock_inspect_sub" => {
                let flags = FunctionFlags::DETERMINISTIC | FunctionFlags::SUBTYPE;
                let mut scratch = Vec::new();
                let filtered = strip_unsubscribed_subtypes(flags, args, &mut scratch);
                let out = RuntimeValue::plain(Value::Integer(i64::from(filtered[0].subtype)));
                enforce_result_subtype_contract(name, flags, true, out)
            }
            "mock_strip_sub" => {
                let flags = FunctionFlags::DETERMINISTIC;
                let mut scratch = Vec::new();
                let filtered = strip_unsubscribed_subtypes(flags, args, &mut scratch);
                let out = RuntimeValue::plain(Value::Integer(i64::from(filtered[0].subtype)));
                enforce_result_subtype_contract(name, flags, true, out)
            }
            "mock_illegal_sub" => {
                let flags = FunctionFlags::DETERMINISTIC;
                let out = RuntimeValue::with_subtype(Value::Text("illegal".into()), 77);
                enforce_result_subtype_contract(name, flags, true, out)
            }
            _ => Err(SqliteError::new(
                ErrorCode::Error,
                format!("no such function: {name}"),
            )),
        }
    }

    fn compare_collated(
        &mut self,
        collation_name: &str,
        left: &str,
        right: &str,
    ) -> Result<Ordering> {
        self.collation_calls += 1;
        if collation_name.eq_ignore_ascii_case("REV_ASCII") {
            Ok(right.cmp(left))
        } else {
            Err(SqliteError::new(
                ErrorCode::Error,
                format!("no such collation sequence: {collation_name}"),
            ))
        }
    }
}

#[test]
fn group46_standalone_execution_services_and_btree_access_without_connection() {
    assert_eq!(DatabaseId::MAIN, DatabaseId(0));
    assert_eq!(DatabaseId::TEMP, DatabaseId(1));
    assert_eq!(SQLITE_MAX_ATTACHED, 10);
    assert_eq!(MAX_DB_SLOTS, 12);

    // 1. Standalone `BtreeAccess` routing on single `Btree`
    let mut bt = Btree::open_in_memory().unwrap();
    assert!(bt.btree_ref(DatabaseId::MAIN).is_ok());
    assert!(bt.btree_mut(DatabaseId::MAIN).is_ok());
    for slot in 1..MAX_DB_SLOTS {
        assert!(bt.btree_ref(DatabaseId(slot)).is_err());
        assert!(bt.btree_mut(DatabaseId(slot)).is_err());
    }

    // Seed a real table directly in `Btree` without `Connection`
    bt.begin_write().unwrap();
    let root = bt.create_table().unwrap();
    bt.insert_table(root, 1, &encode_record(&[Value::Text("alpha".into())]))
        .unwrap();
    bt.insert_table(root, 2, &encode_record(&[Value::Text("zeta".into())]))
        .unwrap();
    bt.commit().unwrap();

    // 2. Build a `VdbeProgram` using `DatabaseId::MAIN`, custom scalar calls, and custom collation
    bt.begin_read().unwrap();
    let mut prog = VdbeProgram::new();
    prog.num_registers = 10;
    prog.num_cursors = 1;
    prog.emit(Instruction::new(Opcode::Init, 0, 1, 0));
    prog.emit(Instruction::new(Opcode::OpenRead, 0, root as i32, 1).with_db(DatabaseId::MAIN));
    let rew = prog.emit(Instruction::new(Opcode::Rewind, 0, 0, 0));
    prog.emit(Instruction::new(Opcode::Column, 0, 0, 1));
    // r2 = mock_tag(r1) -> subtype 0x4A (74)
    prog.emit(
        Instruction::new(Opcode::Function, 1, 0, 2).with_p4(P4::Func {
            name: "mock_tag".into(),
            argc: 1,
        }),
    );
    // r3 = mock_inspect_sub(r2) -> 74, r4 = mock_strip_sub(r2) -> 0
    prog.emit(
        Instruction::new(Opcode::Function, 2, 0, 3).with_p4(P4::Func {
            name: "mock_inspect_sub".into(),
            argc: 1,
        }),
    );
    prog.emit(
        Instruction::new(Opcode::Function, 2, 0, 4).with_p4(P4::Func {
            name: "mock_strip_sub".into(),
            argc: 1,
        }),
    );
    // r5 = 'beta', r6 = (r1 < r5 COLLATE REV_ASCII)
    prog.emit(Instruction::new(Opcode::String8, 0, 5, 0).with_p4(P4::Str("beta".into())));
    prog.emit(Instruction::new(Opcode::Lt, 1, 5, 6).with_p4(P4::Str("REV_ASCII".into())));
    prog.emit(Instruction::new(Opcode::ResultRow, 3, 4, 0));
    prog.emit(Instruction::new(Opcode::Next, 0, (rew + 1) as i32, 0));
    let done_pc = prog.current_addr();
    prog.patch_p2(rew, done_pc);
    prog.emit(Instruction::new(Opcode::Close, 0, 0, 0));
    prog.emit(Instruction::new(Opcode::Halt, 0, 0, 0));

    let mut svc = StandaloneMockServices::new();
    let mut vm = VdbeVm::new(prog.clone(), Vec::new(), VmRuntimeContext::default());
    // Row 1 ("alpha"): REV_ASCII("alpha" < "beta") is false (0) because "beta" < "alpha" in reverse!
    assert_eq!(
        vm.step(&mut bt, &mut svc).unwrap(),
        VmStep::Row(vec![
            Value::Integer(74),
            Value::Integer(0),
            Value::Text("beta".into()),
            Value::Integer(0),
        ])
    );
    // Row 2 ("zeta"): REV_ASCII("zeta" < "beta") is true (1)!
    assert_eq!(
        vm.step(&mut bt, &mut svc).unwrap(),
        VmStep::Row(vec![
            Value::Integer(74),
            Value::Integer(0),
            Value::Text("beta".into()),
            Value::Integer(1),
        ])
    );
    assert_eq!(vm.step(&mut bt, &mut svc).unwrap(), VmStep::Done);
    assert!(svc.ticks >= 12);
    assert_eq!(svc.collation_calls, 2);

    // 3. Progress-tick interrupt and strict `RESULT_SUBTYPE` rejection via `ExecutionServices`
    let mut irq_svc = StandaloneMockServices::new();
    irq_svc.interrupt_after_ticks = Some(3);
    let mut irq_vm = VdbeVm::new(prog, Vec::new(), VmRuntimeContext::default());
    let irq_err = irq_vm.step(&mut bt, &mut irq_svc).unwrap_err();
    assert_eq!(irq_err.code, ErrorCode::Interrupt);

    let mut bad_prog = VdbeProgram::new();
    bad_prog.num_registers = 3;
    bad_prog.emit(Instruction::new(Opcode::Init, 0, 1, 0));
    bad_prog.emit(
        Instruction::new(Opcode::Function, 0, 0, 1).with_p4(P4::Func {
            name: "mock_illegal_sub".into(),
            argc: 0,
        }),
    );
    bad_prog.emit(Instruction::new(Opcode::Halt, 0, 0, 0));
    let mut bad_vm = VdbeVm::new(bad_prog, Vec::new(), VmRuntimeContext::default());
    let bad_err = bad_vm
        .step(&mut bt, &mut StandaloneMockServices::new())
        .unwrap_err();
    assert_eq!(bad_err.code, ErrorCode::Error);
    assert_eq!(
        bad_err.message,
        "misuse of sqlite3_result_subtype() by mock_illegal_sub()"
    );
}

#[test]
fn group46_connection_disjoint_borrows_custom_functions_collations_progress_and_interrupt() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute(
        "CREATE TABLE items(id INTEGER PRIMARY KEY, word TEXT);
         INSERT INTO items VALUES (1, 'aa'), (2, 'b'), (3, 'ccc'), (4, 'dd');",
    )
    .unwrap();

    // 1. Custom fixed-arity & variadic scalar functions on BOTH compiled VDBE and interpreter
    let call_counter = Arc::new(AtomicUsize::new(0));
    let cc_clone = Arc::clone(&call_counter);
    conn.register_scalar_function(
        "double_plus",
        2,
        FunctionFlags::DETERMINISTIC,
        move |args| {
            cc_clone.fetch_add(1, AtomicOrdering::SeqCst);
            let a = args[0].value.to_integer_lossy();
            let b = args[1].value.to_integer_lossy();
            Ok(RuntimeValue::plain(Value::Integer(a * 2 + b)))
        },
    )
    .unwrap();

    conn.register_scalar_function("sum_variadic", -1, FunctionFlags::DETERMINISTIC, |args| {
        let total: i64 = args.iter().map(|rv| rv.value.to_integer_lossy()).sum();
        Ok(RuntimeValue::plain(Value::Integer(total)))
    })
    .unwrap();

    assert_eq!(
        conn.register_scalar_function("bad_arity", -2, FunctionFlags::NONE, |_| {
            Ok(RuntimeValue::null())
        })
        .unwrap_err()
        .code,
        ErrorCode::Misuse
    );

    // Compiled VDBE single-table SELECT (`EXPLAIN` contains `OpenRead`, no `OpenEphemeral`)
    let explain_vdbe = conn
        .query("EXPLAIN SELECT double_plus(id, 10) FROM items;", &[])
        .unwrap();
    assert!(
        explain_vdbe
            .rows
            .iter()
            .any(|r| r.get_str(1) == Some("OpenRead"))
    );
    let vdbe_rows = conn
        .query(
            "SELECT double_plus(id, 10), sum_variadic(id, 1, 2, 3) FROM items ORDER BY id;",
            &[],
        )
        .unwrap();
    let vdbe_ints: Vec<(i64, i64)> = vdbe_rows
        .rows
        .iter()
        .map(|r| (r.get_i64(0).unwrap(), r.get_i64(1).unwrap()))
        .collect();
    assert_eq!(vdbe_ints, vec![(12, 7), (14, 8), (16, 9), (18, 10)]);

    // Relational interpreter SELECT (CTE + JOIN forces interpreter path)
    let interp_rows = conn
        .query(
            "WITH base(k) AS (SELECT id FROM items)
             SELECT double_plus(base.k, 10), sum_variadic(base.k, 1, 2, 3)
             FROM base JOIN items ON items.id = base.k
             ORDER BY base.k;",
            &[],
        )
        .unwrap();
    let interp_ints: Vec<(i64, i64)> = interp_rows
        .rows
        .iter()
        .map(|r| (r.get_i64(0).unwrap(), r.get_i64(1).unwrap()))
        .collect();
    assert_eq!(interp_ints, vdbe_ints);
    assert_eq!(call_counter.load(AtomicOrdering::SeqCst), 8);

    // Unregistering removes the function cleanly
    assert!(conn.unregister_scalar_function("sum_variadic", -1).unwrap());
    assert!(!conn.unregister_scalar_function("sum_variadic", -1).unwrap());
    assert!(
        conn.query("SELECT sum_variadic(1, 2);", &[])
            .unwrap_err()
            .message
            .contains("no such function: sum_variadic")
    );

    // 2. Custom collation (`BY_LEN_DESC`: longer strings compare smaller!) across VDBE & interpreter
    conn.register_collation("BY_LEN_DESC", |a, b| {
        b.len().cmp(&a.len()).then_with(|| a.cmp(b))
    })
    .unwrap();

    // Compiled VDBE `WHERE` comparison with custom collation
    let vdbe_coll = conn
        .query(
            "SELECT id FROM items WHERE word < 'xx' COLLATE BY_LEN_DESC ORDER BY id;",
            &[],
        )
        .unwrap();
    let vdbe_coll_ids: Vec<i64> = vdbe_coll
        .rows
        .iter()
        .map(|r| r.get_i64(0).unwrap())
        .collect();
    // Under BY_LEN_DESC: 'ccc' (len 3) < 'xx' (len 2), and same-len 'aa' < 'xx', 'dd' < 'xx'!
    assert_eq!(vdbe_coll_ids, vec![1, 3, 4]);

    let vdbe_strict_len = conn
        .query(
            "SELECT id FROM items WHERE word < 'aa' COLLATE BY_LEN_DESC ORDER BY id;",
            &[],
        )
        .unwrap();
    assert_eq!(vdbe_strict_len.rows.len(), 1);
    assert_eq!(vdbe_strict_len.rows[0].get_i64(0), Some(3));

    // Interpreter `WHERE` + `ORDER BY ... COLLATE BY_LEN_DESC`
    let interp_coll = conn
        .query(
            "WITH w(id, word) AS (SELECT id, word FROM items)
             SELECT word FROM w WHERE word <= 'xx' COLLATE BY_LEN_DESC
             ORDER BY word COLLATE BY_LEN_DESC;",
            &[],
        )
        .unwrap();
    let sorted_words: Vec<&str> = interp_coll
        .rows
        .iter()
        .map(|r| r.get_str(0).unwrap())
        .collect();
    assert_eq!(sorted_words, vec!["ccc", "aa", "dd"]);

    // 3. Progress handler & op_count across BOTH compiled VDBE and interpreter
    conn.reset_progress_op_count().unwrap();
    assert_eq!(conn.progress_op_count().unwrap(), 0);
    let cb_hits = Arc::new(AtomicUsize::new(0));
    let cb_hits_clone = Arc::clone(&cb_hits);
    conn.progress_handler(
        2,
        Some(Box::new(move || {
            cb_hits_clone.fetch_add(1, AtomicOrdering::SeqCst);
            false
        })),
    )
    .unwrap();
    let _ = conn.query("SELECT id, word FROM items;", &[]).unwrap();
    let vdbe_ops = conn.progress_op_count().unwrap();
    assert!(vdbe_ops >= 8);
    assert!(cb_hits.load(AtomicOrdering::SeqCst) >= 4);

    // Abort via progress handler returning `true` on BOTH compiled VDBE and interpreter (`WITH RECURSIVE`)
    conn.progress_handler(3, Some(Box::new(|| true))).unwrap();
    assert_eq!(
        conn.query("SELECT id, word FROM items;", &[])
            .unwrap_err()
            .code,
        ErrorCode::Interrupt
    );
    assert_eq!(
        conn.query(
            "WITH RECURSIVE cnt(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM cnt WHERE x < 100)
             SELECT x FROM cnt;",
            &[],
        )
        .unwrap_err()
        .code,
        ErrorCode::Interrupt
    );
    conn.progress_handler(0, None).unwrap();

    // 4. `InterruptHandle` & custom `set_interrupt_flag` on compiled VDBE and interpreter
    let irq = conn.interrupt_handle();
    irq.interrupt();
    let idle = conn.query("SELECT id FROM items;", &[]).unwrap();
    let ids: Vec<_> = idle.rows.iter().map(|row| row.get_i64(0).unwrap()).collect();
    assert_eq!(ids, [1, 2, 3, 4]);
    conn.interrupt_flag().store(false, AtomicOrdering::SeqCst);
    let custom_flag = Arc::new(AtomicBool::new(true));
    conn.set_interrupt_flag(Some(Arc::clone(&custom_flag)))
        .unwrap();
    assert_eq!(
        conn.query("SELECT id FROM items;", &[]).unwrap_err().code,
        ErrorCode::Interrupt
    );
    custom_flag.store(false, AtomicOrdering::SeqCst);
    assert_eq!(
        conn.query("SELECT count(*) FROM items;", &[]).unwrap().rows[0].get_i64(0),
        Some(4)
    );
}

// ============================================================================
// Group 64: Structural Qualified AST, Catalog Normalization & `RETURNING` Rules
// ============================================================================

#[test]
fn group64_active_scalar_replacement_and_deletion_are_busy() {
    use sqliters::{FunctionFlags, RuntimeValue, StepResult, Value};

    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch("CREATE TABLE t(id INTEGER PRIMARY KEY); INSERT INTO t VALUES (1), (2), (3)")
        .unwrap();
    let define = |name: &str, arity, value| {
        conn.register_scalar_function(name, arity, FunctionFlags::NONE, move |_| {
            Ok(RuntimeValue::plain(Value::Integer(value)))
        })
    };
    for (name, arity) in [("held_fixed", 1), ("held_variadic", -1)] {
        define(name, arity, 11).unwrap();
        let sql = format!("SELECT {name}(id) FROM t ORDER BY id");
        let mut stmt = conn.prepare(&sql).unwrap();
        let read = |stmt: &mut sqliters::Statement, expected| {
            let StepResult::Row(row) = stmt.step().unwrap() else { panic!("expected a row") };
            assert_eq!(row.get_i64(0), Some(expected));
        };
        read(&mut stmt, 11);
        let replace = define(&name.to_ascii_uppercase(), arity, 22).unwrap_err();
        let remove = conn.unregister_scalar_function(name, arity).unwrap_err();
        assert_eq!(replace.code, ErrorCode::Busy);
        assert_eq!(remove, replace);
        assert_eq!(replace.message, "unable to delete/modify user-function due to active statements");
        read(&mut stmt, 11);
        read(&mut stmt, 11);
        assert!(matches!(stmt.step().unwrap(), StepResult::Done));

        stmt.reset().unwrap();
        read(&mut stmt, 11);
        stmt.reset().unwrap();
        define(name, arity, 22).unwrap();
        read(&mut stmt, 22);
        stmt.finalize().unwrap();
        assert!(conn.unregister_scalar_function(name, arity).unwrap());
    }
}

#[test]
fn group64_ast_structural_qualified_names_and_attach_detach() {
    // 1. ATTACH / DETACH AST
    let (s_att, _) = parse_one("ATTACH DATABASE 'aux.db' AS aux KEY 'k1';").unwrap();
    assert!(matches!(
        s_att,
        Some(Stmt::AttachDatabase {
            expr: Expr::String(ref p),
            schema_name: Expr::Column(ref c),
            key: Some(Expr::String(ref k)),
        }) if p == "aux.db" && c == &ColumnRef::unqualified("aux") && k == "k1"
    ));

    let (s_det, _) = parse_one("DETACH \"my.aux\";").unwrap();
    assert!(matches!(
        s_det,
        Some(Stmt::DetachDatabase {
            schema_name: Expr::Column(ref c),
        }) if c == &ColumnRef::unqualified("my.aux")
    ));

    // Step 2-C runtime behavior for ATTACH / DETACH
    let conn = Connection::open_in_memory().unwrap();
    assert_eq!(
        conn.execute("DETACH DATABASE main;").unwrap_err().message,
        "cannot detach database main"
    );
    conn.execute("ATTACH ':memory:' AS aux;").unwrap();
    conn.execute("DETACH DATABASE aux;").unwrap();

    // 2. Structural DDL AST + normalized `catalog_sql`
    let (s_ct, _) = parse_one(
        "CREATE TEMP TABLE IF NOT EXISTS main.\"a.b\" (id INT PRIMARY KEY, \"c.d\" TEXT);",
    )
    .unwrap();
    let Some(Stmt::CreateTable(ct)) = s_ct else {
        panic!("expected CreateTable");
    };
    assert!(ct.temp);
    assert!(ct.if_not_exists);
    assert_eq!(ct.name, QualifiedName::qualified("main", "a.b"));
    assert_eq!(
        ct.catalog_sql,
        "CREATE TABLE \"a.b\" (id INT PRIMARY KEY, \"c.d\" TEXT)"
    );

    let (s_ctas, _) =
        parse_one("CREATE TEMPORARY TABLE IF NOT EXISTS \"x.y\" AS SELECT 1 AS col;").unwrap();
    assert!(matches!(
        s_ctas,
        Some(Stmt::CreateTableAs {
            temp: true,
            if_not_exists: true,
            ref name,
            ..
        }) if name == &QualifiedName::unqualified("x.y")
    ));

    let (s_ci, _) =
        parse_one("CREATE UNIQUE INDEX IF NOT EXISTS main.\"idx.a\" ON \"a.b\"(\"c.d\");").unwrap();
    let Some(Stmt::CreateIndex(ci)) = s_ci else {
        panic!("expected CreateIndex");
    };
    assert!(ci.unique);
    assert!(ci.if_not_exists);
    assert_eq!(ci.name, QualifiedName::qualified("main", "idx.a"));
    assert_eq!(ci.table_name, "a.b");
    assert_eq!(
        ci.catalog_sql,
        "CREATE UNIQUE INDEX \"idx.a\" ON \"a.b\"(\"c.d\")"
    );

    // 3. DROP / ALTER / ANALYZE / REINDEX / INSERT / UPDATE / DELETE / SELECT 3-part & IN table
    let (s_dt, _) = parse_one("DROP TABLE IF EXISTS main.\"a.b\";").unwrap();
    assert!(matches!(
        s_dt,
        Some(Stmt::DropTable { if_exists: true, ref name })
            if name == &QualifiedName::qualified("main", "a.b")
    ));

    let (s_di, _) = parse_one("DROP INDEX IF EXISTS temp.\"idx.a\";").unwrap();
    assert!(matches!(
        s_di,
        Some(Stmt::DropIndex { if_exists: true, ref name })
            if name == &QualifiedName::qualified("temp", "idx.a")
    ));

    let (s_alt, _) = parse_one("ALTER TABLE main.\"a.b\" RENAME TO \"e.f\";").unwrap();
    assert!(matches!(
        s_alt,
        Some(Stmt::AlterTable { ref table, .. })
            if table == &QualifiedName::qualified("main", "a.b")
    ));

    let (s_ana, _) = parse_one("ANALYZE main.\"a.b\";").unwrap();
    assert!(matches!(
        s_ana,
        Some(Stmt::Analyze(Some(ref qn))) if qn == &QualifiedName::qualified("main", "a.b")
    ));

    let (s_rei, _) = parse_one("REINDEX main.\"a.b\";").unwrap();
    assert!(matches!(
        s_rei,
        Some(Stmt::Reindex(Some(ref qn))) if qn == &QualifiedName::qualified("main", "a.b")
    ));

    let (s_ins, _) = parse_one("INSERT INTO main.\"a.b\" AS al VALUES (1);").unwrap();
    assert!(matches!(
        s_ins,
        Some(Stmt::Insert(ref ins))
            if ins.table == QualifiedName::qualified("main", "a.b")
                && ins.alias.as_deref() == Some("al")
    ));

    let (s_sel, _) = parse_one(
        "SELECT main.\"a.b\".\"c.d\", \"a.b\".*
         FROM main.\"a.b\"
         WHERE \"c.d\" IN main.\"t.2\";",
    )
    .unwrap();
    let Some(Stmt::Select(sel)) = s_sel else {
        panic!("expected Select");
    };
    let SelectCore::Select {
        projection,
        from,
        selection,
        ..
    } = &sel.body.head
    else {
        panic!("expected SelectCore::Select");
    };
    assert_eq!(
        projection[0],
        ResultColumn::Expr {
            expr: Expr::Column(ColumnRef {
                schema: Some("main".into()),
                table: Some("a.b".into()),
                column: "c.d".into(),
                double_quoted: false,
            }),
            alias: None,
            span_text: Some("main.\"a.b\".\"c.d\"".into()),
        }
    );
    assert_eq!(
        projection[1],
        ResultColumn::TableStar {
            schema: None,
            table: "a.b".into(),
        }
    );
    let invalid_projection = "SELECT main.\"a.b\".* FROM main.\"a.b\";";
    let error = parse_one(invalid_projection).unwrap_err();
    assert_eq!(error.code, ErrorCode::Error);
    assert_eq!(error.extended_code, 1);
    assert_eq!(error.message, "near \"*\": syntax error");
    assert_eq!(error.offset, invalid_projection.find('*'));
    assert!(matches!(
        from.as_ref().unwrap().head,
        TableOrSubquery::Table { ref name, .. }
            if name == &QualifiedName::qualified("main", "a.b")
    ));
    assert!(matches!(
        selection,
        Some(Expr::InTable { table, negated: false, .. })
            if table == &QualifiedName::qualified("main", "t.2")
    ));
}

#[test]
fn group64_quoted_dots_three_part_refs_in_table_and_catalog_sql_c_parity() {
    let script = "
        CREATE TABLE IF NOT EXISTS main.norm_t(id INTEGER PRIMARY KEY, \"q.col\" TEXT);
        CREATE UNIQUE INDEX IF NOT EXISTS main.\"norm.idx\" ON norm_t(\"q.col\");
        CREATE TABLE IF NOT EXISTS main.\"a.b\"(\"c.d\" INT, plain INT);
        CREATE TABLE main.ctas_t AS SELECT 10 AS k, 'hello' AS v;
        CREATE TABLE main.lookup1(x INT);
        CREATE TABLE main.lookup2(x INT, y INT);

        INSERT INTO main.norm_t VALUES (1, 'one'), (2, 'two');
        INSERT INTO main.\"a.b\" VALUES (7, 70), (8, 80);
        INSERT INTO main.lookup1 VALUES (7), (99);
        INSERT INTO main.lookup2 VALUES (7, 70), (9, 90);

        SELECT type, name, tbl_name, sql FROM main.sqlite_schema ORDER BY name;
        SELECT \"a.b\".\"c.d\", main.\"a.b\".\"c.d\", \"a.b\".* FROM main.\"a.b\" ORDER BY plain;
        SELECT main.al.\"c.d\", al.* FROM main.\"a.b\" AS al WHERE al.\"c.d\" IN main.lookup1;
        SELECT \"c.d\", plain FROM \"a.b\" WHERE (\"c.d\", plain) IN main.lookup2;
        SELECT \"c.d\" FROM \"a.b\" WHERE (\"c.d\", plain) NOT IN \"a.b\";
        SELECT count(*) FROM temp.sqlite_schema;
        SELECT count(*) FROM sqlite_temp_schema;
    ";

    let c_rows = run_c_sql(script).expect("C SQLite script should succeed");
    let conn = Connection::open_in_memory().unwrap();
    let r_rows = run_rust_script(&conn, script).expect("Rust script should succeed");
    assert_eq!(r_rows, c_rows);

    for sql in [
        "SELECT main.\"a.b\".* FROM main.\"a.b\" ORDER BY plain;",
        "SELECT main.al.* FROM main.\"a.b\" AS al ORDER BY plain;",
    ] {
        let expected = "near \"*\": syntax error";
        let c_error = run_c_sql(sql).expect_err("C rejects the SELECT projection");
        assert!(c_error.contains(expected), "{c_error}");
        let error = conn
            .prepare(sql)
            .err()
            .expect("Rust rejects the SELECT projection");
        assert_eq!(error.code, ErrorCode::Error);
        assert_eq!(error.extended_code, 1);
        assert_eq!(error.message, expected);
        assert_eq!(error.offset, sql.find('*'));
    }

    // Negative cases differentially verified against C SQLite 3.54.1:
    let error_cases = [
        // Alias hides original table name even in 3-part reference!
        (
            "CREATE TABLE t(c INT); SELECT main.t.c FROM main.t AS al;",
            "no such column: main.t.c",
        ),
        // `IN table` column width mismatch!
        (
            "CREATE TABLE t2(a INT, b INT); SELECT 1 IN main.t2;",
            "sub-select returns 2 columns - expected 1",
        ),
        (
            "CREATE TABLE t1(a INT); SELECT (1, 2) IN main.t1;",
            "sub-select returns 1 columns - expected 2",
        ),
        // `CREATE TEMP TABLE` with explicit schema!
        (
            "CREATE TEMP TABLE main.bad(x INT);",
            "temporary table name must be unqualified",
        ),
        (
            "CREATE TEMP TABLE nosuch.bad(x INT);",
            "unknown database nosuch",
        ),
        // `main.sqlite_temp_schema` does not exist in `main`!
        (
            "SELECT * FROM main.sqlite_temp_schema;",
            "no such table: main.sqlite_temp_schema",
        ),
    ];

    for (bad_sql, expected_msg) in error_cases {
        let c_err = run_c_sql(bad_sql).expect_err("C SQLite must reject query");
        assert!(
            c_err.contains(expected_msg),
            "C error {c_err:?} did not contain {expected_msg:?} for {bad_sql}"
        );
        let r_conn = Connection::open_in_memory().unwrap();
        let r_err = run_rust_script(&r_conn, bad_sql).expect_err("Rust must reject query");
        assert_eq!(r_err.message, expected_msg, "SQL: {bad_sql}");
    }
}

#[test]
fn group64_dml_alias_and_returning_wildcard_and_qualifier_c_parity() {
    let dml_script = "
        CREATE TABLE main.rt(id INTEGER PRIMARY KEY, v INT);
        INSERT INTO main.rt AS al(id, v) VALUES (1, 10), (2, 20)
            RETURNING rt.id, v, *;
        UPDATE main.rt AS al SET v = al.v + 100 WHERE al.id = 2
            RETURNING rt.id, rt.v, *;
        DELETE FROM main.rt AS al WHERE al.id = 1
            RETURNING rt.id, v, *;
        SELECT id, v FROM main.rt ORDER BY id;
    ";

    let c_rows = run_c_sql(dml_script).expect("C DML + RETURNING should succeed");
    let conn = Connection::open_in_memory().unwrap();
    let r_rows = run_rust_script(&conn, dml_script).expect("Rust DML + RETURNING should succeed");
    assert_eq!(r_rows, c_rows);

    let returning_errors = [
        (
            "CREATE TABLE rt(id INT, v INT); INSERT INTO rt VALUES (1, 2) RETURNING rt.*;",
            "RETURNING may not use \"TABLE.*\" wildcards",
        ),
        (
            "CREATE TABLE rt(id INT, v INT); UPDATE rt AS al SET v = 3 RETURNING al.*;",
            "RETURNING may not use \"TABLE.*\" wildcards",
        ),
        (
            "CREATE TABLE rt(id INT, v INT); DELETE FROM main.rt RETURNING rt.*;",
            "RETURNING may not use \"TABLE.*\" wildcards",
        ),
        (
            "CREATE TABLE rt(id INT, v INT); DELETE FROM main.rt RETURNING main.rt.*;",
            "near \"*\": syntax error",
        ),
        (
            "CREATE TABLE rt(id INT, v INT); UPDATE main.rt SET v = 3 RETURNING main.rt.*;",
            "near \"*\": syntax error",
        ),
        (
            "CREATE TABLE rt(id INT, v INT); INSERT INTO main.rt AS al VALUES (1, 10) RETURNING al.v;",
            "no such column: al.v",
        ),
        (
            "CREATE TABLE rt(id INT, v INT); INSERT INTO rt VALUES (1, 10); UPDATE rt AS al SET v = al.v + 1 RETURNING al.v;",
            "no such column: al.v",
        ),
        (
            "CREATE TABLE rt(id INT, v INT); INSERT INTO rt VALUES (1, 10); UPDATE main.rt SET v = v + 1 RETURNING main.rt.v;",
            "no such column: main.rt.v",
        ),
    ];

    for (bad_sql, expected_msg) in returning_errors {
        let c_err = run_c_sql(bad_sql).expect_err("C SQLite must reject RETURNING form");
        assert!(
            c_err.contains(expected_msg),
            "C error {c_err:?} did not contain {expected_msg:?}"
        );
        let r_conn = Connection::open_in_memory().unwrap();
        let r_err = run_rust_script(&r_conn, bad_sql).expect_err("Rust must reject RETURNING form");
        assert_eq!(r_err.message, expected_msg, "SQL: {bad_sql}");
    }
}

#[test]
fn group64_returning_qualified_error_byte_offsets() {
    let cases = [
        ("INSERT INTO main.rt AS al VALUES(3,30) RETURNING al.v;", "al.v", 49),
        ("UPDATE main.rt SET v=v+1 RETURNING main.rt.v;", "main.rt.v", 35),
        ("DELETE FROM rt RETURNING (SELECT \"雪\".\"été\");", "雪.été", 33),
        ("UPDATE rt SET v=12 RETURNING (SELECT [é].[値]);", "é.値", 37),
        ("/* öncül 🧪 */ UPDATE rt SET v=v+1 RETURNING 'İstanbul', CASE WHEN 1 THEN é.v END;", "é.v", 79),
        ("/* 'föl.v' */ INSERT INTO rt AS föl VALUES(3,30) RETURNING 'föl.v', /* föl.v */ föl.v;", "föl.v", 84),
    ];
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let connection = Connection::open_in_memory().unwrap();
        connection.execute_batch(&format!(
            "PRAGMA encoding='{encoding}'; CREATE TABLE rt(id INTEGER PRIMARY KEY,v INT); INSERT INTO rt VALUES(1,10);"
        )).unwrap();
        for (sql, name, offset) in cases {
            for legacy in [true, false] {
                let prepared = if legacy { connection.prepare_v1(sql) } else { connection.prepare(sql) };
                let error = prepared.err().expect("RETURNING name resolution should fail during prepare");
                assert_eq!(error.code, ErrorCode::Error, "{encoding}: {sql}");
                assert_eq!(error.message, format!("no such column: {name}"), "{encoding}: {sql}");
                assert_eq!(error.c_offset(), offset, "{encoding}: {sql}");
            }
        }
        let unchanged = connection.query("SELECT id,v FROM rt", &[]).unwrap();
        assert_eq!(unchanged.rows[0].values(), &[Value::Integer(1), Value::Integer(10)]);
    }
}

#[test]
fn group64_registered_builtin_name_collations_on_scalar_reads() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA encoding='{encoding}'; CREATE TABLE hold(x);"
        ))
        .unwrap();
        let mut stmt = db.prepare("SELECT ?1 COLLATE NOCASE = ?2").unwrap();
        stmt.bind_text(1, "A").unwrap();
        stmt.bind_text(2, "a").unwrap();
        let StepResult::Row(before) = stmt.step().unwrap() else {
            panic!("missing stock scalar row in {encoding}");
        };
        assert_eq!(before.values(), &[Value::Integer(1)]);
        assert_eq!(stmt.step().unwrap(), StepResult::Done);
        stmt.reset().unwrap();

        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        for (collation, name) in [("NoCaSe", "NOCASE"), ("rtrim", "RTRIM")] {
            let seen = Arc::clone(&calls);
            db.register_collation(collation, move |left, right| {
                seen.lock()
                    .unwrap()
                    .push((name, left.to_owned(), right.to_owned()));
                right.cmp(left)
            })
            .unwrap();
        }
        let StepResult::Row(after) = stmt.step().unwrap() else {
            panic!("missing reprepared scalar row in {encoding}");
        };
        assert_eq!(after.values(), &[Value::Integer(0)]);
        assert_eq!(stmt.step().unwrap(), StepResult::Done);
        stmt.reset().unwrap();
        stmt.bind_text(2, "A").unwrap();
        let StepResult::Row(rebound) = stmt.step().unwrap() else {
            panic!("missing rebound scalar row in {encoding}");
        };
        assert_eq!(rebound.values(), &[Value::Integer(1)]);
        assert_eq!(stmt.step().unwrap(), StepResult::Done);
        stmt.reset().unwrap();

        let mixed = db
            .query(
                "SELECT 'A' = 'a' COLLATE NOCASE,
                        'x ' COLLATE RTRIM > 'x' COLLATE NOCASE,
                        'A' COLLATE BINARY = 'a' COLLATE NOCASE,
                        1 COLLATE RTRIM = 1, NULL COLLATE NOCASE IS 'x'",
                &[],
            )
            .unwrap();
        assert_eq!(
            mixed.rows[0].values(),
            &[
                Value::Integer(0),
                Value::Integer(0),
                Value::Integer(0),
                Value::Integer(1),
                Value::Integer(0),
            ],
            "{encoding}"
        );
        assert_eq!(
            *calls.lock().unwrap(),
            [
                ("NOCASE", "A".to_owned(), "a".to_owned()),
                ("NOCASE", "A".to_owned(), "A".to_owned()),
                ("NOCASE", "A".to_owned(), "a".to_owned()),
                ("RTRIM", "x ".to_owned(), "x".to_owned()),
            ],
            "{encoding}"
        );

        for collation in ["NOCASE", "RTRIM"] {
            let errors = Arc::new(AtomicUsize::new(0));
            let seen = Arc::clone(&errors);
            db.register_fallible_collation(collation, move |_, _| {
                seen.fetch_add(1, AtomicOrdering::Relaxed);
                Err(SqliteError::new(ErrorCode::Error, "ordinary comparator error"))
            })
            .unwrap();
            let mut fallible = db
                .prepare(&format!("SELECT ?1 COLLATE {collation} = ?2"))
                .unwrap();
            fallible.bind_text(1, "x").unwrap();
            fallible.bind_text(2, "x ").unwrap();
            assert_eq!(errors.load(AtomicOrdering::Relaxed), 0);
            for expected_calls in 1..=2 {
                let error = fallible.step().unwrap_err();
                assert_eq!(error.code, ErrorCode::Error);
                assert_eq!(error.message, "ordinary comparator error", "{encoding}: {collation}");
                let error = fallible.reset().unwrap_err();
                assert_eq!(error.code, ErrorCode::Error);
                assert_eq!(error.message, "ordinary comparator error", "{encoding}: {collation}");
                assert_eq!(errors.load(AtomicOrdering::Relaxed), expected_calls);
            }
        }
    }
}

#[test]
fn group64_registered_builtin_collations_with_boolean_projections() {
    use Value::{Integer, Null};

    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!("PRAGMA encoding='{encoding}'; CREATE TABLE hold(x);"))
            .unwrap();
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        for name in ["NOCASE", "RTRIM"] {
            let seen = Arc::clone(&calls);
            db.register_collation(name, move |left, right| {
                seen.lock().unwrap().push(name);
                right.cmp(left)
            })
            .unwrap();
        }
        let sql = "SELECT ?1 COLLATE NOCASE = ?2, ?3 COLLATE RTRIM IS TRUE,
                          'x ' COLLATE RTRIM = 'x', ?3 IS FALSE COLLATE NOCASE,
                          ?1 COLLATE NOCASE != ?2";
        let mut statement = db.prepare(sql).unwrap();
        statement.bind_text(1, "A").unwrap();
        statement.bind_text(2, "a").unwrap();
        for (value, is_true, is_false) in [
            (Null, 0, 0),
            (Integer(0), 0, 1),
            (Value::Text(" -2 rest".into()), 1, 0),
        ] {
            statement.bind(3, value).unwrap();
            assert!(calls.lock().unwrap().is_empty());
            let StepResult::Row(row) = statement.step().unwrap() else {
                panic!("missing scalar row in {encoding}");
            };
            assert_eq!(
                row.values(),
                &[Integer(0), Integer(is_true), Integer(0), Integer(is_false), Integer(1)],
                "{encoding}"
            );
            assert_eq!(statement.step().unwrap(), StepResult::Done);
            statement.reset().unwrap();
            assert_eq!(
                std::mem::take(&mut *calls.lock().unwrap()),
                ["NOCASE", "RTRIM", "NOCASE"],
                "{encoding}"
            );
        }

        db.register_fallible_collation("RTRIM", |_, _| {
            Err(SqliteError::new(ErrorCode::Error, "ordinary comparator error"))
        })
        .unwrap();
        for _ in 0..2 {
            let error = statement.step().unwrap_err();
            assert_eq!(error.code, ErrorCode::Error);
            assert_eq!(error.message, "ordinary comparator error", "{encoding}");
            let error = statement.reset().unwrap_err();
            assert_eq!(error.code, ErrorCode::Error);
            assert_eq!(error.message, "ordinary comparator error", "{encoding}");
            assert_eq!(std::mem::take(&mut *calls.lock().unwrap()), ["NOCASE"], "{encoding}");
        }
    }
}

#[test]
fn group64_custom_collation_memory_sort_preserves_callback_order_and_error() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA encoding='{encoding}'; PRAGMA temp_store=MEMORY;
             CREATE TABLE items(id INTEGER PRIMARY KEY, v TEXT);
             INSERT INTO items VALUES (1,'A'),(2,'a'),(3,'B'),(4,'b'),(5,NULL),(6,'A ');"
        ))
        .unwrap();
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = Arc::clone(&calls);
        db.register_collation("app_order", move |left, right| {
            seen.lock().unwrap().push((left.to_owned(), right.to_owned()));
            right.cmp(left)
        })
        .unwrap();
        let mut statement = db
            .prepare("SELECT id FROM items ORDER BY v COLLATE app_order NULLS LAST, id")
            .unwrap();
        assert!(calls.lock().unwrap().is_empty());
        let StepResult::Row(row) = statement.step().unwrap() else {
            panic!("missing first sorted row in {encoding}");
        };
        assert_eq!(row.values(), &[Value::Integer(4)]);
        let expected = [
            ("B", "b"), ("b", "A "), ("B", "A "), ("A", "a"),
            ("a", "b"), ("a", "B"), ("A", "B"), ("A", "A "),
        ]
        .map(|(left, right)| (left.to_owned(), right.to_owned()));
        assert_eq!(std::mem::take(&mut *calls.lock().unwrap()), expected, "{encoding}");
        statement.reset().unwrap();

        let seen = Arc::clone(&calls);
        db.register_fallible_collation("app_order", move |left, right| {
            let mut observed = seen.lock().unwrap();
            observed.push((left.to_owned(), right.to_owned()));
            if observed.len() == 2 {
                Err(SqliteError::new(ErrorCode::Schema, "ordinary callback error"))
            } else {
                Ok(right.cmp(left))
            }
        })
        .unwrap();
        for _ in 0..2 {
            let error = statement.step().unwrap_err();
            assert_eq!(error.code, ErrorCode::Schema);
            assert_eq!(error.message, "ordinary callback error");
            let error = statement.reset().unwrap_err();
            assert_eq!(error.code, ErrorCode::Schema);
            assert_eq!(error.message, "ordinary callback error");
            assert_eq!(std::mem::take(&mut *calls.lock().unwrap()), expected[..2], "{encoding}");
        }
    }
}

#[test]
fn group64_registered_builtin_memory_sort_tracks_current_temp_store() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        for name in ["NOCASE", "RTRIM"] {
            let db = Connection::open_in_memory().unwrap();
            db.execute_batch(&format!(
                "PRAGMA encoding='{encoding}'; PRAGMA temp_store=FILE;
                 CREATE TABLE items(id INTEGER PRIMARY KEY, v TEXT);
                 INSERT INTO items VALUES (1,'A'),(2,'a'),(3,'B'),(4,'b'),(5,NULL),(6,'A ');"
            ))
            .unwrap();
            let mut statement = db
                .prepare(&format!("SELECT id FROM items ORDER BY v COLLATE {name} NULLS LAST,id"))
                .unwrap();
            let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
            let seen = Arc::clone(&calls);
            db.register_collation(name, move |left, right| {
                seen.lock().unwrap().push((left.to_owned(), right.to_owned()));
                right.cmp(left)
            })
            .unwrap();

            let expected = [
                ("B", "b"), ("b", "A "), ("B", "A "), ("A", "a"),
                ("a", "b"), ("a", "B"), ("A", "B"), ("A", "A "),
            ]
            .map(|(left, right)| (left.to_owned(), right.to_owned()));
            for mode in ["FILE", "DEFAULT", "MEMORY", "DEFAULT", "FILE", "MEMORY"] {
                db.execute_batch(&format!("PRAGMA temp_store={mode};")).unwrap();
                let StepResult::Row(row) = statement.step().unwrap() else {
                    panic!("missing first row in {encoding}/{name}/{mode}");
                };
                assert_eq!(row.values(), &[Value::Integer(4)]);
                let observed = std::mem::take(&mut *calls.lock().unwrap());
                assert_eq!(observed, expected, "{encoding}/{name}/{mode}");
                statement.reset().unwrap();
            }

            let mut prepared_in_memory = db
                .prepare(&format!("SELECT id FROM items ORDER BY v COLLATE {name} NULLS LAST,id"))
                .unwrap();
            for mode in ["MEMORY", "DEFAULT"] {
                db.execute_batch(&format!("PRAGMA temp_store={mode};")).unwrap();
                let StepResult::Row(row) = prepared_in_memory.step().unwrap() else {
                    panic!("missing first row after preparation in MEMORY for {encoding}/{name}/{mode}");
                };
                assert_eq!(row.values(), &[Value::Integer(4)]);
                let observed = std::mem::take(&mut *calls.lock().unwrap());
                assert_eq!(observed, expected, "{encoding}/{name}/{mode}");
                prepared_in_memory.reset().unwrap();
            }
            db.execute_batch("PRAGMA temp_store=MEMORY;").unwrap();

            let seen = Arc::clone(&calls);
            db.register_fallible_collation(name, move |left, right| {
                let mut observed = seen.lock().unwrap();
                observed.push((left.to_owned(), right.to_owned()));
                if observed.len() == 2 {
                    Err(SqliteError::new(ErrorCode::Schema, "ordinary callback error"))
                } else {
                    Ok(right.cmp(left))
                }
            })
            .unwrap();
            for _ in 0..2 {
                let error = statement.step().unwrap_err();
                assert_eq!(error.code, ErrorCode::Schema);
                assert_eq!(error.message, "ordinary callback error");
                let error = statement.reset().unwrap_err();
                assert_eq!(error.code, ErrorCode::Schema);
                assert_eq!(error.message, "ordinary callback error");
                assert_eq!(std::mem::take(&mut *calls.lock().unwrap()), expected[..2]);
            }
        }
    }
}

#[test]
fn group64_registered_binary_memory_sort_uses_utf8_slot_only() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA encoding='{encoding}'; PRAGMA temp_store=MEMORY;
             CREATE TABLE items(id INTEGER PRIMARY KEY, v TEXT);
             INSERT INTO items VALUES (1,'A'),(2,'a'),(3,'B'),(4,'b'),(5,NULL),(6,'A ');"
        ))
        .unwrap();
        let mut statement = db
            .prepare("SELECT id FROM items ORDER BY v COLLATE bInArY NULLS LAST,id")
            .unwrap();
        let StepResult::Row(row) = statement.step().unwrap() else {
            panic!("missing stock BINARY row for {encoding}");
        };
        assert_eq!(row.values(), &[Value::Integer(1)]);
        statement.reset().unwrap();

        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = Arc::clone(&calls);
        db.register_collation("binary", move |left, right| {
            seen.lock().unwrap().push((left.to_owned(), right.to_owned()));
            right.cmp(left)
        })
        .unwrap();
        let expected = [
            ("B", "b"), ("b", "A "), ("B", "A "), ("A", "a"),
            ("a", "b"), ("a", "B"), ("A", "B"), ("A", "A "),
        ]
        .map(|(left, right)| (left.to_owned(), right.to_owned()));
        for _ in 0..2 {
            let StepResult::Row(row) = statement.step().unwrap() else {
                panic!("missing registered BINARY row for {encoding}");
            };
            let observed = std::mem::take(&mut *calls.lock().unwrap());
            if encoding == "UTF-8" {
                assert_eq!(row.values(), &[Value::Integer(4)]);
                assert_eq!(observed, expected);
            } else {
                assert_eq!(row.values(), &[Value::Integer(1)]);
                assert!(observed.is_empty());
            }
            statement.reset().unwrap();
        }

        let seen = Arc::clone(&calls);
        let failure = SqliteError::new(ErrorCode::Schema, "ordinary BINARY callback error");
        let injected = failure.clone();
        db.register_fallible_collation("BINARY", move |left, right| {
            let mut observed = seen.lock().unwrap();
            observed.push((left.to_owned(), right.to_owned()));
            if observed.len() == 2 {
                Err(injected.clone())
            } else {
                Ok(right.cmp(left))
            }
        })
        .unwrap();

        if encoding == "UTF-8" {
            for _ in 0..2 {
                assert_eq!(statement.step().unwrap_err(), failure);
                assert_eq!(statement.reset().unwrap_err(), failure);
                assert_eq!(std::mem::take(&mut *calls.lock().unwrap()), expected[..2]);
            }
        } else {
            let StepResult::Row(row) = statement.step().unwrap() else {
                panic!("missing native BINARY row for {encoding}");
            };
            assert_eq!(row.values(), &[Value::Integer(1)]);
            assert!(calls.lock().unwrap().is_empty());
            statement.reset().unwrap();
        }
    }
}

#[test]
fn group64_registered_binary_implicit_memory_sort_checks_column_collation() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        for declaration in ["", " COLLATE BINARY", " COLLATE NOCASE", " COLLATE RTRIM"] {
            let db = Connection::open_in_memory().unwrap();
            db.execute_batch(&format!(
                "PRAGMA encoding='{encoding}'; PRAGMA temp_store=MEMORY;
                 CREATE TABLE items(id INTEGER PRIMARY KEY, v TEXT{declaration});
                 INSERT INTO items VALUES (1,'A'),(2,'a'),(3,'B'),(4,'b'),(5,NULL),(6,'A ');"
            ))
            .unwrap();
            let mut statement = db.prepare("SELECT id FROM items ORDER BY v NULLS LAST,id").unwrap();
            let StepResult::Row(row) = statement.step().unwrap() else {
                panic!("missing stock row for {encoding}/{declaration}");
            };
            assert_eq!(row.values(), &[Value::Integer(1)]);
            statement.reset().unwrap();

            let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
            let seen = Arc::clone(&calls);
            db.register_collation("binary", move |left, right| {
                seen.lock().unwrap().push((left.to_owned(), right.to_owned()));
                right.cmp(left)
            })
            .unwrap();
            let uses_callback = encoding == "UTF-8"
                && matches!(declaration, "" | " COLLATE BINARY");
            let expected = [
                ("B", "b"), ("b", "A "), ("B", "A "), ("A", "a"),
                ("a", "b"), ("a", "B"), ("A", "B"), ("A", "A "),
            ]
            .map(|(left, right)| (left.to_owned(), right.to_owned()));

            for _ in 0..2 {
                let StepResult::Row(row) = statement.step().unwrap() else {
                    panic!("missing registration row for {encoding}/{declaration}");
                };
                let observed = std::mem::take(&mut *calls.lock().unwrap());
                if uses_callback {
                    assert_eq!(row.values(), &[Value::Integer(4)]);
                    assert_eq!(observed, expected);
                } else {
                    assert_eq!(row.values(), &[Value::Integer(1)]);
                    assert!(observed.is_empty());
                }
                statement.reset().unwrap();
            }

            let seen = Arc::clone(&calls);
            let failure = SqliteError::new(ErrorCode::Schema, "ordinary implicit BINARY sort error");
            let injected = failure.clone();
            db.register_fallible_collation("BINARY", move |left, right| {
                let mut observed = seen.lock().unwrap();
                observed.push((left.to_owned(), right.to_owned()));
                if observed.len() == 2 {
                    Err(injected.clone())
                } else {
                    Ok(right.cmp(left))
                }
            })
            .unwrap();
            if uses_callback {
                assert_eq!(statement.step().unwrap_err(), failure);
                assert_eq!(statement.reset().unwrap_err(), failure);
                assert_eq!(std::mem::take(&mut *calls.lock().unwrap()), expected[..2]);
            } else {
                let StepResult::Row(row) = statement.step().unwrap() else {
                    panic!("missing native collation row for {encoding}/{declaration}");
                };
                assert_eq!(row.values(), &[Value::Integer(1)]);
                assert!(calls.lock().unwrap().is_empty());
                statement.reset().unwrap();
            }
        }
    }
}

#[test]
fn group64_registered_schema_collations_drive_implicit_memory_sort() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        for name in ["NOCASE", "RTRIM", "app_order"] {
            let db = Connection::open_in_memory().unwrap();
            if name == "app_order" {
                db.register_collation(name, str::cmp).unwrap();
            }
            db.execute_batch(&format!(
                "PRAGMA encoding='{encoding}'; PRAGMA temp_store=MEMORY;
                 CREATE TABLE items(id INTEGER PRIMARY KEY, v TEXT COLLATE {name});
                 INSERT INTO items VALUES (1,'A'),(2,'a'),(3,'B'),(4,'b'),(5,NULL),(6,'A ');"
            ))
            .unwrap();
            let mut statement = db.prepare("SELECT id FROM items ORDER BY v NULLS LAST,id").unwrap();
            let StepResult::Row(row) = statement.step().unwrap() else {
                panic!("missing initial row for {encoding}/{name}");
            };
            assert_eq!(row.values(), &[Value::Integer(1)]);
            statement.reset().unwrap();
            db.register_collation("BINARY", |_, _| panic!("unselected BINARY comparator"))
                .unwrap();

            let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
            let seen = Arc::clone(&calls);
            db.register_collation(name, move |left, right| {
                seen.lock().unwrap().push((left.to_owned(), right.to_owned()));
                right.cmp(left)
            })
            .unwrap();
            let expected = [
                ("B", "b"), ("b", "A "), ("B", "A "), ("A", "a"),
                ("a", "b"), ("a", "B"), ("A", "B"), ("A", "A "),
            ]
            .map(|(left, right)| (left.to_owned(), right.to_owned()));
            assert!(calls.lock().unwrap().is_empty());
            let StepResult::Row(row) = statement.step().unwrap() else {
                panic!("missing registered row for {encoding}/{name}");
            };
            assert_eq!(row.values(), &[Value::Integer(4)]);
            assert_eq!(std::mem::take(&mut *calls.lock().unwrap()), expected);
            statement.reset().unwrap();

            let seen = Arc::clone(&calls);
            let failure = SqliteError::new(ErrorCode::Schema, "ordinary implicit sort callback error");
            let injected = failure.clone();
            db.register_fallible_collation(name, move |left, right| {
                let mut observed = seen.lock().unwrap();
                observed.push((left.to_owned(), right.to_owned()));
                if observed.len() == 2 {
                    Err(injected.clone())
                } else {
                    Ok(right.cmp(left))
                }
            })
            .unwrap();
            assert_eq!(statement.step().unwrap_err(), failure);
            assert_eq!(statement.reset().unwrap_err(), failure);
            assert_eq!(std::mem::take(&mut *calls.lock().unwrap()), expected[..2]);
        }
    }
}

#[test]
fn group64_small_file_sort_preserves_custom_callback_order_and_error() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA encoding='{encoding}'; PRAGMA temp_store=FILE;
             CREATE TABLE items(id INTEGER PRIMARY KEY, v TEXT, payload BLOB);
             INSERT INTO items VALUES (1,'A',X'01'),(2,'a',X'02'),(3,'B',X'03'),
                                      (4,'b',X'04'),(5,NULL,X'05'),(6,'A ',X'06');"
        ))
        .unwrap();
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = Arc::clone(&calls);
        db.register_collation("app_order", move |left, right| {
            seen.lock().unwrap().push((left.to_owned(), right.to_owned()));
            right.cmp(left)
        })
        .unwrap();
        let mut statement = db
            .prepare("SELECT id, payload FROM items ORDER BY v COLLATE app_order NULLS LAST, id")
            .unwrap();
        assert!(calls.lock().unwrap().is_empty());
        let StepResult::Row(row) = statement.step().unwrap() else {
            panic!("missing first FILE sort row in {encoding}");
        };
        assert_eq!(row.values(), &[Value::Integer(4), Value::Blob(vec![4])]);
        let expected = [
            ("B", "b"), ("b", "A "), ("B", "A "), ("A", "a"),
            ("a", "b"), ("a", "B"), ("A", "B"), ("A", "A "),
        ]
        .map(|(left, right)| (left.to_owned(), right.to_owned()));
        assert_eq!(std::mem::take(&mut *calls.lock().unwrap()), expected);
        statement.reset().unwrap();

        let seen = Arc::clone(&calls);
        let failure = SqliteError::new(ErrorCode::Schema, "ordinary FILE sort callback error");
        let injected = failure.clone();
        db.register_fallible_collation("app_order", move |left, right| {
            let mut observed = seen.lock().unwrap();
            observed.push((left.to_owned(), right.to_owned()));
            if observed.len() == 2 {
                Err(injected.clone())
            } else {
                Ok(right.cmp(left))
            }
        })
        .unwrap();
        assert_eq!(statement.step().unwrap_err(), failure);
        assert_eq!(statement.reset().unwrap_err(), failure);
        assert_eq!(std::mem::take(&mut *calls.lock().unwrap()), expected[..2], "{encoding}");
    }
}

#[test]
fn group64_memory_limit_sort_preserves_custom_callbacks_and_error() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA encoding='{encoding}'; PRAGMA temp_store=MEMORY;
             CREATE TABLE items(id INTEGER PRIMARY KEY, v TEXT);
             INSERT INTO items VALUES (1,'A'),(2,'a'),(3,'B'),(4,'b'),(5,NULL),(6,'A ');"
        ))
        .unwrap();
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = Arc::clone(&calls);
        db.register_collation("app_order", move |left, right| {
            seen.lock().unwrap().push((left.to_owned(), right.to_owned()));
            right.cmp(left)
        })
        .unwrap();
        let mut statement = db.prepare(
            "SELECT id FROM items ORDER BY v COLLATE app_order NULLS LAST,id LIMIT ?1 OFFSET ?2",
        )
        .unwrap();
        statement.bind(1, Value::Integer(3)).unwrap().bind(2, Value::Integer(1)).unwrap();
        assert!(calls.lock().unwrap().is_empty());
        let expected = [
            ("A", "a"), ("a", "B"), ("A", "B"), ("B", "b"),
            ("a", "b"), ("A", "A "), ("a", "A "), ("B", "A "),
        ]
        .map(|(left, right)| (left.to_owned(), right.to_owned()));
        for id in [2, 3, 6] {
            let StepResult::Row(row) = statement.step().unwrap() else {
                panic!("missing LIMIT sort row in {encoding}");
            };
            assert_eq!(row.values(), &[Value::Integer(id)]);
            let compared = std::mem::take(&mut *calls.lock().unwrap());
            if id == 2 {
                assert_eq!(compared, expected);
            } else {
                assert!(compared.is_empty());
            }
        }
        assert!(matches!(statement.step().unwrap(), StepResult::Done));
        statement.reset().unwrap();

        db.execute_batch("PRAGMA temp_store=FILE").unwrap();
        assert!(matches!(statement.step().unwrap(), StepResult::Row(_)));
        assert!(statement.machine_stmt_status(4, false) > 0);
        assert_eq!(std::mem::take(&mut *calls.lock().unwrap()), expected);
        statement.reset().unwrap();
        db.execute_batch("PRAGMA temp_store=MEMORY").unwrap();

        let seen = Arc::clone(&calls);
        let failure = SqliteError::new(ErrorCode::Schema, "ordinary LIMIT sort callback error").with_offset(13);
        let injected = failure.clone();
        db.register_fallible_collation("app_order", move |left, right| {
            let mut observed = seen.lock().unwrap();
            observed.push((left.to_owned(), right.to_owned()));
            if observed.len() == 2 {
                Err(injected.clone())
            } else {
                Ok(right.cmp(left))
            }
        })
        .unwrap();
        assert_eq!(statement.step().unwrap_err(), failure);
        assert_eq!(statement.reset().unwrap_err(), failure);
        assert_eq!(std::mem::take(&mut *calls.lock().unwrap()), expected[..2], "{encoding}");
    }
}

#[test]
fn group64_file_sort_delivers_pma_comparisons_between_steps() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        let padding = if encoding == "UTF-8" { 29999 } else { 14999 };
        db.execute_batch(&format!(
            "PRAGMA page_size=512; PRAGMA encoding='{encoding}';
             PRAGMA temp_store=FILE; PRAGMA cache_size=1; PRAGMA threads=0;
             CREATE TABLE items(id INTEGER PRIMARY KEY, v TEXT);
             WITH RECURSIVE seq(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM seq WHERE i<11)
             INSERT INTO items SELECT i,substr('kzbgaqocsdy',i,1)||printf('%0*d',{padding},0) FROM seq;"
        ))
        .unwrap();
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = Arc::clone(&calls);
        db.register_collation("app_order", move |left, right| {
            seen.lock().unwrap().push((left.as_bytes()[0], right.as_bytes()[0]));
            right.cmp(left)
        })
        .unwrap();
        let sql = "SELECT id FROM items ORDER BY v COLLATE app_order NULLS LAST,id";
        let mut statement = db.prepare(sql).unwrap();
        assert!(calls.lock().unwrap().is_empty());
        let StepResult::Row(first) = statement.step().unwrap() else {
            panic!("missing first PMA result in {encoding}");
        };
        assert_eq!(first.get_i64(0), Some(2));
        let before_first = [
            (b'b', b'g'), (b'k', b'z'), (b'z', b'g'), (b'k', b'g'),
            (b'o', b'c'), (b'a', b'q'), (b'q', b'o'), (b'a', b'o'),
            (b'a', b'c'), (b'd', b'y'), (b's', b'y'), (b's', b'd'),
            (b'z', b'q'), (b'z', b'y'),
        ];
        assert_eq!(std::mem::take(&mut *calls.lock().unwrap()), before_first);
        let StepResult::Row(second) = statement.step().unwrap() else {
            panic!("missing second PMA result in {encoding}");
        };
        assert_eq!(second.get_i64(0), Some(11));
        assert_eq!(std::mem::take(&mut *calls.lock().unwrap()), [(b'k', b'q'), (b'y', b'q')]);
        statement.reset().unwrap();

        let seen = Arc::clone(&calls);
        let failure = SqliteError::with_extended(
            sqliters_types::extended::SQLITE_BUSY_SNAPSHOT, "ordinary PMA comparator error",
        )
        .with_offset(23);
        let injected = failure.clone();
        db.register_fallible_collation("app_order", move |left, right| {
            let mut seen = seen.lock().unwrap();
            seen.push((left.as_bytes()[0], right.as_bytes()[0]));
            if seen.len() == 15 {
                Err(injected.clone())
            } else {
                Ok(right.cmp(left))
            }
        })
        .unwrap();
        assert!(matches!(statement.step().unwrap(), StepResult::Row(_)));
        assert_eq!(statement.step().unwrap_err(), failure);
        assert_eq!(statement.reset().unwrap_err(), failure);
        let seen = std::mem::take(&mut *calls.lock().unwrap());
        assert_eq!(seen[..14], before_first);
        assert_eq!(seen[14..], [(b'k', b'q')]);
    }
}

#[test]
fn group64_file_limit_spills_only_to_a_transient_index() {
    use sqliters::OpenFlags;
    use sqliters::vfs::{OsVfs, Vfs, VfsFile};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

    struct RejectTransient {
        delegate: OsVfs,
        opens: AtomicUsize,
    }
    impl Vfs for RejectTransient {
        fn name(&self) -> &str {
            "reject-transient-index"
        }
        fn open(&self, path: Option<&Path>, flags: OpenFlags) -> Result<Box<dyn VfsFile>> {
            if path.is_none() && flags.contains(OpenFlags::TRANSIENT_DB) {
                assert_eq!(flags.0, 0x41e);
                self.opens.fetch_add(1, AtomicOrdering::Relaxed);
                return Err(SqliteError::new(ErrorCode::CantOpen, "ordinary transient index open failure"));
            }
            self.delegate.open(path, flags)
        }
        fn delete(&self, path: &Path, sync_dir: bool) -> Result<()> {
            self.delegate.delete(path, sync_dir)
        }
        fn exists(&self, path: &Path) -> Result<bool> {
            self.delegate.exists(path)
        }
        fn full_pathname(&self, path: &Path) -> Result<PathBuf> {
            self.delegate.full_pathname(path)
        }
    }

    let vfs = Arc::new(RejectTransient { delegate: OsVfs::default(), opens: AtomicUsize::new(0) });
    let db = Connection::open_with_vfs(
        vfs.clone(), Some(Path::new(":memory:")), OpenFlags::READWRITE | OpenFlags::CREATE,
    )
    .unwrap();
    db.execute_batch(
        "CREATE TABLE items(id INTEGER PRIMARY KEY, v TEXT, payload BLOB);
         INSERT INTO items VALUES (1,'A',zeroblob(2900001)),(2,'b',zeroblob(2900002));
         PRAGMA temp_store=FILE;",
    )
    .unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&calls);
    db.register_collation("app_order", move |left, right| {
        seen.fetch_add(1, AtomicOrdering::Relaxed);
        right.cmp(left)
    })
    .unwrap();
    let mut statement = db
        .prepare("SELECT id,payload FROM items ORDER BY v COLLATE app_order,id LIMIT 1")
        .unwrap();
    assert_eq!(vfs.opens.load(AtomicOrdering::Relaxed), 0);
    let failure = SqliteError::new(ErrorCode::CantOpen, "ordinary transient index open failure");
    assert_eq!(statement.step().unwrap_err(), failure);
    assert_eq!(statement.reset().unwrap_err(), failure);
    assert_eq!(vfs.opens.load(AtomicOrdering::Relaxed), 1);
    assert_eq!(calls.load(AtomicOrdering::Relaxed), 0);

    db.execute_batch("PRAGMA temp_store=MEMORY").unwrap();
    let StepResult::Row(row) = statement.step().unwrap() else {
        panic!("missing sorted row after restoring memory temp storage");
    };
    assert_eq!(row.get_i64(0), Some(2));
    assert!(calls.load(AtomicOrdering::Relaxed) > 0);
    assert_eq!(vfs.opens.load(AtomicOrdering::Relaxed), 1);
    statement.reset().unwrap();
}

#[test]
fn numeric_blob_boolean_predicates_follow_database_encoding() {
    use Value::{Integer, Null};

    for (encoding, true_blob, false_blob) in [
        ("UTF-8", "32", "0032"),
        ("UTF-16le", "3200", "32"),
        ("UTF-16be", "0032", "3200"),
    ] {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute(&format!("PRAGMA encoding='{encoding}'"))
            .unwrap();
        let literal = conn
            .query(&format!("SELECT NOT x'{true_blob}', NOT x'{false_blob}'"), &[])
            .unwrap();
        assert_eq!(literal.rows[0].values(), &[Integer(0), Integer(1)], "{encoding}");

        conn.execute_batch(&format!(
            "CREATE TABLE vals(id INTEGER PRIMARY KEY, x);
             INSERT INTO vals VALUES (1,x'{true_blob}'), (2,x'{false_blob}'), (3,NULL);",
        ))
        .unwrap();
        let projection = "NOT x, CASE WHEN x THEN 7 ELSE 8 END, x AND NULL, x OR NULL";
        let expected = [
            vec![Integer(0), Integer(7), Null, Integer(1)],
            vec![Integer(1), Integer(8), Integer(0), Null],
            vec![Null, Integer(8), Null, Null],
        ];
        for sql in [
            format!("SELECT {projection} FROM vals ORDER BY id"),
            format!(
                "WITH src AS MATERIALIZED (SELECT * FROM vals)
                 SELECT {projection} FROM src ORDER BY id",
            ),
        ] {
            let rows = conn.query(&sql, &[]).unwrap().rows;
            assert_eq!(rows.len(), expected.len());
            for (row, expected) in rows.iter().zip(&expected) {
                assert_eq!(row.values(), expected, "{encoding}: {sql}");
            }
        }

        let rows = conn.query("SELECT id FROM vals WHERE x", &[]).unwrap().rows;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].values(), &[Integer(1)]);
    }
    assert_eq!(Value::blob(b"2").truthiness(), Some(false));
}

#[test]
fn numeric_blob_check_predicates_follow_database_encoding() {
    for (encoding, truthy, falsy) in [
        ("UTF-8", "32", "0032"),
        ("UTF-16le", "3200", "32"),
        ("UTF-16be", "0032", "3200"),
    ] {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(&format!(
            "PRAGMA encoding='{encoding}';
             CREATE TABLE t(id INTEGER PRIMARY KEY, v, CHECK(v));
             INSERT OR IGNORE INTO t VALUES(1,x'{truthy}'),(2,x'{falsy}'),(3,NULL),(4,7);
             UPDATE OR IGNORE t SET v=x'{truthy}' WHERE id=3;
             UPDATE OR IGNORE t SET v=x'{falsy}' WHERE id=4;",
        ))
        .unwrap();

        let sql = "SELECT id, hex(v) FROM t ORDER BY id";
        let rows = conn.query(sql, &[]).unwrap().rows;
        assert_eq!(rows.len(), 3, "{encoding}");
        for (row, id, expected) in [
            (&rows[0], 1, truthy),
            (&rows[1], 3, truthy),
            (&rows[2], 4, "37"),
        ] {
            assert_eq!(row.get_i64(0), Some(id), "{encoding}");
            assert_eq!(row.get_str(1), Some(expected), "{encoding}");
        }

        for sql in ["PRAGMA integrity_check", "PRAGMA quick_check"] {
            let integrity = conn.query(sql, &[]).unwrap();
            assert_eq!(integrity.rows.len(), 1, "{encoding}: {sql}");
            assert_eq!(integrity.rows[0].get_str(0), Some("ok"), "{encoding}: {sql}");
        }
    }
}

#[test]
fn integrity_check_distinguishes_blob_defaults_from_stored_values() {
    struct FixtureDir(PathBuf);

    impl Drop for FixtureDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    let dir = std::env::temp_dir().join(format!("sqliters-check-blob-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let dir = FixtureDir(dir);

    for (name, create, default, invalid) in [
        (
            "rowid",
            "CREATE TABLE t(id INTEGER PRIMARY KEY, g AS (id+1) VIRTUAL)",
            "32",
            false,
        ),
        (
            "without-rowid",
            "CREATE TABLE t(g AS (id+1) VIRTUAL, id INTEGER PRIMARY KEY) WITHOUT ROWID",
            "32",
            false,
        ),
        (
            "invalid-default",
            "CREATE TABLE t(id INTEGER PRIMARY KEY)",
            "0032",
            true,
        ),
    ] {
        let path = dir.0.join(format!("{name}.db"));
        let flag = if invalid {
            "PRAGMA ignore_check_constraints=ON;"
        } else {
            ""
        };
        // The row predates ALTER, so v has no serial-type entry in this record.
        let seed = format!(
            "PRAGMA encoding='UTF-16be'; {create}; INSERT INTO t(id) VALUES(1);
             {flag} ALTER TABLE t ADD COLUMN v DEFAULT x'{default}' CHECK(v);",
        );
        let seeded = Command::new(c_p2a_helper())
            .arg(&path)
            .arg(seed)
            .output()
            .unwrap();
        assert!(
            seeded.status.success(),
            "{name}: {}",
            String::from_utf8_lossy(&seeded.stderr)
        );

        let conn = Connection::open(&path).unwrap();
        let check = || {
            let expected = if invalid {
                "CHECK constraint failed in t"
            } else {
                "ok"
            };
            for sql in ["PRAGMA integrity_check", "PRAGMA quick_check"] {
                let rows = conn.query(sql, &[]).unwrap().rows;
                assert_eq!(rows.len(), 1, "{name}: {sql}");
                assert_eq!(rows[0].get_str(0), Some(expected), "{name}: {sql}");
            }
        };
        check();
        if invalid {
            // New INSERT evaluates the literal under the DB encoding and stores the BLOB.
            conn.execute("INSERT INTO t(id) VALUES(2)").unwrap();
        } else {
            let err = conn.execute("INSERT INTO t(id) VALUES(2)").unwrap_err();
            assert_eq!(
                err.extended_code,
                sqliters::types::extended::SQLITE_CONSTRAINT_CHECK
            );
            conn.execute("INSERT INTO t(id,v) VALUES(2,x'0032')")
                .unwrap();
        }

        let rows = conn
            .query("SELECT id,hex(v) FROM t ORDER BY id", &[])
            .unwrap()
            .rows;
        assert_eq!(rows.len(), 2, "{name}");
        assert_eq!(rows[0].get_str(1), Some(default), "{name}");
        assert_eq!(rows[1].get_str(1), Some("0032"), "{name}");
        check();
    }
}

// ============================================================================
// Group 65: `RuntimeValue` `u8` Subtype Contract & `SQLITE_STRICT_SUBTYPE` Parity
// ============================================================================

#[test]
fn group65_subtype_propagation_stripping_disk_and_subquery_barriers_c_parity() {
    // 0. Direct Format 4 record codec proof: only Value is encoded; decoded values are plain Value
    let encoded = encode_record(&[Value::Integer(42), Value::Text("tagged".into())]);
    let decoded = decode_record(&encoded).unwrap();
    assert_eq!(RuntimeValue::from(decoded[0].clone()).subtype, 0);
    assert_eq!(RuntimeValue::from(decoded[1].clone()).subtype, 0);

    // 1. Differential SQL script executed identically on C SQLite 3.54.1 and Rust (`enable_test_functions`)
    let subtype_script = "
        CREATE TABLE sub_tbl(id INTEGER PRIMARY KEY, txt TEXT, num INT);
        INSERT INTO sub_tbl VALUES (1, test_set_subtype('[1,2]', 74), test_set_subtype(99, 88));
        INSERT INTO sub_tbl VALUES (2, 'plain', 100);

        -- Plain literals and stored disk columns always have subtype 0
        SELECT subtype(NULL), subtype(42), subtype(3.5), subtype('abc'), subtype(X'ABCD');
        SELECT id, txt, subtype(txt), num, subtype(num) FROM sub_tbl ORDER BY id;

        -- Direct setting, low-8-bit 0xff mask (0x14A == 330 -> 74), and NULL with subtype
        SELECT
            subtype(test_set_subtype('json', 74)),
            subtype(test_set_subtype('json', 330)),
            subtype(test_set_subtype(NULL, 74));

        -- Subtype-preserving expressions (compiled VDBE tableless & single-table)
        SELECT
            subtype(+test_set_subtype('[1]', 74)),
            subtype(test_set_subtype('[1]', 74) COLLATE NOCASE),
            subtype(COALESCE(NULL, test_set_subtype('[1]', 74))),
            subtype(IFNULL(NULL, test_set_subtype('[1]', 74))),
            subtype(NULLIF(test_set_subtype('[1]', 74), 'other')),
            subtype(IIF(1, test_set_subtype('[1]', 74), 'fallback')),
            subtype(CASE WHEN 1 THEN test_set_subtype('[1]', 74) ELSE 'x' END),
            subtype(MAX(test_set_subtype('[1]', 74), 'A')),
            subtype(MIN(test_set_subtype('[1]', 74), 'z')),
            subtype(CAST(test_set_subtype('[1]', 74) AS TEXT));

        -- Subtype-clearing expressions
        SELECT
            subtype(test_set_subtype('[1]', 74) || ''),
            subtype(test_set_subtype('12', 74) + 0),
            subtype(-test_set_subtype('12', 74)),
            subtype(CAST(test_set_subtype('[1]', 74) AS BLOB)),
            subtype(CAST(test_set_subtype('123', 74) AS INT)),
            subtype(CAST(test_set_subtype('123', 74) AS REAL)),
            subtype(CAST(test_set_subtype('123', 74) AS NUMERIC)),
            subtype(LOWER(test_set_subtype('[A]', 74)));

        -- Same preserving & clearing expressions forced through the relational interpreter (JOIN)
        SELECT
            subtype(+test_set_subtype(a.txt, 74)),
            subtype(COALESCE(NULL, test_set_subtype(a.txt, 74))),
            subtype(CASE WHEN a.id = 1 THEN test_set_subtype(a.txt, 74) ELSE 'x' END),
            subtype(CAST(test_set_subtype(a.txt, 74) AS TEXT)),
            subtype(CAST(test_set_subtype(a.txt, 74) AS BLOB))
        FROM sub_tbl AS a JOIN sub_tbl AS b ON a.id = b.id
        WHERE a.id = 1;

        -- ORDER BY expression evaluation vs subquery / CTE / compound barriers
        SELECT subtype(test_set_subtype(txt, 74)) FROM sub_tbl ORDER BY id DESC;
        SELECT subtype(x) FROM (SELECT test_set_subtype('[1]', 74) AS x);
        SELECT subtype(x) FROM (SELECT test_set_subtype(txt, 74) AS x FROM sub_tbl ORDER BY id);
        WITH cte(x) AS (SELECT test_set_subtype('[1]', 74)) SELECT subtype(x) FROM cte;
        SELECT subtype(x) FROM (SELECT test_set_subtype('[1]', 74) AS x UNION ALL SELECT 'plain');
    ";

    let c_rows = run_c_sql(subtype_script).expect("C SQLite subtype script should succeed");
    let conn = Connection::open_in_memory().unwrap();
    conn.set_enable_test_functions(true).unwrap();
    let r_rows =
        run_rust_script(&conn, subtype_script).expect("Rust subtype script should succeed");
    assert_eq!(r_rows, c_rows);

    // Deterministic `FunctionFlags::SUBTYPE` stripping on unsubscribed functions across VDBE & interpreter
    let strip_rows = run_rust_script(
        &conn,
        "SELECT test_plain_arg_subtype(test_set_subtype('json', 74));
         SELECT test_plain_arg_subtype(test_set_subtype(a.txt, 74))
         FROM sub_tbl AS a JOIN sub_tbl AS b ON a.id = b.id WHERE a.id = 1;",
    )
    .unwrap();
    assert_eq!(strip_rows, vec!["0", "0"]);

    // Bound parameter subtype is always 0 on both compiled VDBE and interpreter
    let mut st = conn.prepare("SELECT subtype(?1);").unwrap();
    st.bind(1, Value::Text("[1]".into())).unwrap();
    assert_eq!(
        st.step().unwrap(),
        StepResult::Row(sqliters::Row::new(vec![Value::Integer(0)]))
    );
}

#[test]
fn group65_strict_result_subtype_and_custom_udf_subtype_flags_c_parity() {
    // 1. Differential C (`-DSQLITE_STRICT_SUBTYPE=1`) vs Rust check on `test_bad_subtype`
    let bad_vdbe_sql = "SELECT test_bad_subtype('x', 74);";
    let c_err = run_c_sql(bad_vdbe_sql).expect_err("C SQLite strict subtype must fail");
    assert!(
        c_err.contains("misuse of sqlite3_result_subtype() by test_bad_subtype()"),
        "unexpected C error: {c_err}"
    );

    let conn = Connection::open_in_memory().unwrap();
    conn.set_enable_test_functions(true).unwrap();
    conn.execute("CREATE TABLE t(id INTEGER PRIMARY KEY, v TEXT); INSERT INTO t VALUES (1, 'x');")
        .unwrap();

    // Compiled VDBE path
    let r_vdbe_err = conn.query(bad_vdbe_sql, &[]).unwrap_err();
    assert_eq!(r_vdbe_err.code, ErrorCode::Error);
    assert_eq!(
        r_vdbe_err.message,
        "misuse of sqlite3_result_subtype() by test_bad_subtype()"
    );

    // Relational interpreter path (JOIN)
    let r_interp_err = conn
        .query(
            "SELECT test_bad_subtype(a.v, 74) FROM t AS a JOIN t AS b ON a.id = b.id;",
            &[],
        )
        .unwrap_err();
    assert_eq!(r_interp_err.code, ErrorCode::Error);
    assert_eq!(
        r_interp_err.message,
        "misuse of sqlite3_result_subtype() by test_bad_subtype()"
    );

    // 2. Custom UDFs registered via `Connection::register_scalar_function`:
    //    - `udf_emit_sub` WITH `RESULT_SUBTYPE`
    //    - `udf_bad_emit` WITHOUT `RESULT_SUBTYPE`
    //    - `udf_read_sub` WITH `SUBTYPE`
    //    - `udf_plain_sub` WITHOUT `SUBTYPE`
    conn.register_scalar_function(
        "udf_emit_sub",
        1,
        FunctionFlags::DETERMINISTIC | FunctionFlags::RESULT_SUBTYPE,
        |args| Ok(RuntimeValue::with_subtype(args[0].value.clone(), 0x255)),
    )
    .unwrap();

    conn.register_scalar_function("udf_bad_emit", 2, FunctionFlags::DETERMINISTIC, |args| {
        let sub = args[1].value.to_integer_lossy() as u32;
        Ok(RuntimeValue::with_subtype(args[0].value.clone(), sub))
    })
    .unwrap();

    conn.register_scalar_function(
        "udf_read_sub",
        1,
        FunctionFlags::DETERMINISTIC | FunctionFlags::SUBTYPE,
        |args| {
            Ok(RuntimeValue::plain(Value::Integer(i64::from(
                args[0].subtype,
            ))))
        },
    )
    .unwrap();

    conn.register_scalar_function("udf_plain_sub", 1, FunctionFlags::DETERMINISTIC, |args| {
        Ok(RuntimeValue::plain(Value::Integer(i64::from(
            args[0].subtype,
        ))))
    })
    .unwrap();

    // Verify `0x255 & 0xff == 0x55 (85)` on BOTH compiled VDBE and interpreter. A function
    // without SQLITE_SUBTYPE still sees its argument's subtype: the flag only keeps the planner
    // from optimizations that could lose it (C does not clear it at the call).
    let vdbe_udf = conn
        .query(
            "SELECT
                subtype(udf_emit_sub(v)),
                udf_read_sub(udf_emit_sub(v)),
                udf_plain_sub(udf_emit_sub(v)),
                udf_bad_emit(v, 0)
             FROM t;",
            &[],
        )
        .unwrap();
    assert_eq!(
        vdbe_udf.rows[0].values(),
        &[
            Value::Integer(0x55),
            Value::Integer(0x55),
            Value::Integer(0x55),
            Value::Text("x".into()),
        ]
    );

    let interp_udf = conn
        .query(
            "SELECT
                subtype(udf_emit_sub(a.v)),
                udf_read_sub(udf_emit_sub(a.v)),
                udf_plain_sub(udf_emit_sub(a.v)),
                udf_bad_emit(a.v, 0)
             FROM t AS a JOIN t AS b ON a.id = b.id;",
            &[],
        )
        .unwrap();
    assert_eq!(interp_udf.rows[0].values(), vdbe_udf.rows[0].values());

    // Non-zero subtype from `udf_bad_emit` fails identically on BOTH compiled VDBE and interpreter!
    for sql in [
        "SELECT udf_bad_emit(v, 1) FROM t;",
        "SELECT udf_bad_emit(a.v, 1) FROM t AS a JOIN t AS b ON a.id = b.id;",
    ] {
        let err = conn.query(sql, &[]).unwrap_err();
        assert_eq!(err.code, ErrorCode::Error);
        assert_eq!(
            err.message,
            "misuse of sqlite3_result_subtype() by udf_bad_emit()"
        );
    }
}

#[test]
fn group46_65_inline_shortcircuit_star_arg_and_custom_collation_regressions() {
    let conn = Connection::open_in_memory().unwrap();
    conn.set_enable_test_functions(true).unwrap();

    // Also register a custom collation `rev` (reverse ASCII ordering) matching `c_rev_collation`
    // AND a secondary collation `fold_eq` that treats 'alpha' and 'ALPHA_ALT' as equal!
    conn.register_collation("rev", |a, b| b.cmp(a)).unwrap();
    conn.register_collation("fold_eq", |a, b| {
        let norm = |s: &str| {
            if s.eq_ignore_ascii_case("alpha") || s.eq_ignore_ascii_case("alpha_alt") {
                "alpha".to_owned()
            } else {
                s.to_ascii_lowercase()
            }
        };
        norm(a).cmp(&norm(b))
    })
    .unwrap();

    // 1. Differential C SQLite 3.54.1 vs Rust checks for `COALESCE`, `IFNULL`, `IIF`, and `IF`
    //    short-circuiting over `test_bad_subtype('boom', 1)` and preserving `subtype == 74`
    //    across BOTH compiled VDBE (`SELECT ...`) and CTE-forced interpreter (`WITH c AS ...`)!
    let inline_exprs = [
        // COALESCE / IFNULL short-circuiting + subtype preservation
        "COALESCE(test_set_subtype('ok', 74), test_bad_subtype('boom', 1))",
        "subtype(COALESCE(test_set_subtype('ok', 74), test_bad_subtype('boom', 1)))",
        "COALESCE(NULL, test_set_subtype('second', 74), test_bad_subtype('boom', 1))",
        "subtype(COALESCE(NULL, test_set_subtype('second', 74), test_bad_subtype('boom', 1)))",
        "IFNULL(test_set_subtype('ifnull_ok', 74), test_bad_subtype('boom', 1))",
        "subtype(IFNULL(test_set_subtype('ifnull_ok', 74), test_bad_subtype('boom', 1)))",
        "IFNULL(NULL, test_set_subtype('ifnull_rhs', 74))",
        "subtype(IFNULL(NULL, test_set_subtype('ifnull_rhs', 74)))",
        // 2-arg IIF / IF
        "IIF(1, test_set_subtype('two_t', 74))",
        "subtype(IIF(1, test_set_subtype('two_t', 74)))",
        "IIF(0, test_bad_subtype('boom', 1))",
        "subtype(IIF(0, test_bad_subtype('boom', 1)))",
        "IF(1, test_set_subtype('if_two_t', 74))",
        "subtype(IF(1, test_set_subtype('if_two_t', 74)))",
        "IF(0, test_bad_subtype('boom', 1))",
        "subtype(IF(0, test_bad_subtype('boom', 1)))",
        // 3-arg IIF / IF
        "IIF(1, test_set_subtype('three_t', 74), test_bad_subtype('boom', 1))",
        "subtype(IIF(1, test_set_subtype('three_t', 74), test_bad_subtype('boom', 1)))",
        "IF(0, test_bad_subtype('boom', 1), test_set_subtype('three_f', 74))",
        "subtype(IF(0, test_bad_subtype('boom', 1), test_set_subtype('three_f', 74)))",
        // 4-arg and 5-arg multi-branch IIF / IF (with unreached conditions & branches!)
        "IF(0, test_bad_subtype('b1', 1), 1, test_set_subtype('yes4', 74))",
        "subtype(IF(0, test_bad_subtype('b1', 1), 1, test_set_subtype('yes4', 74)))",
        "IIF(1, test_set_subtype('first4', 74), test_bad_subtype('cond2', 1), test_bad_subtype('then2', 1))",
        "subtype(IIF(1, test_set_subtype('first4', 74), test_bad_subtype('cond2', 1), test_bad_subtype('then2', 1)))",
        "IIF(0, test_bad_subtype('b1', 1), 0, test_bad_subtype('b2', 1))",
        "IF(0, test_bad_subtype('b1', 1), 0, test_bad_subtype('b2', 1), test_set_subtype('else5', 74))",
        "subtype(IF(0, test_bad_subtype('b1', 1), 0, test_bad_subtype('b2', 1), test_set_subtype('else5', 74)))",
    ];

    for expr in inline_exprs {
        let vdbe_sql = format!("SELECT {expr};");
        let cte_sql = format!("WITH c AS (SELECT 1) SELECT {expr} FROM c;");
        let c_vdbe = run_c_sql(&vdbe_sql).unwrap_or_else(|e| panic!("C failed `{vdbe_sql}`: {e}"));
        let c_cte = run_c_sql(&cte_sql).unwrap_or_else(|e| panic!("C failed `{cte_sql}`: {e}"));
        assert_eq!(c_vdbe, c_cte, "C VDBE vs CTE mismatch for `{expr}`");

        let r_vdbe = run_rust_script(&conn, &vdbe_sql).unwrap_or_else(|e| {
            panic!("Rust VDBE failed `{vdbe_sql}`: {e}");
        });
        let r_cte = run_rust_script(&conn, &cte_sql).unwrap_or_else(|e| {
            panic!("Rust CTE interpreter failed `{cte_sql}`: {e}");
        });
        assert_eq!(r_vdbe, c_vdbe, "VDBE C-parity mismatch for `{expr}`");
        assert_eq!(
            r_cte, c_cte,
            "CTE interpreter C-parity mismatch for `{expr}`"
        );
    }

    // 2. Function-call star supplies zero arguments. Required arguments
    // still produce the ordinary arity error.
    for bad_fn in ["coalesce", "iif", "if", "abs"] {
        for sql in [
            format!("SELECT {bad_fn}(*);"),
            format!("WITH c AS (SELECT 1) SELECT {bad_fn}(*) FROM c;"),
        ] {
            let expected_msg = format!("wrong number of arguments to function {bad_fn}()");
            let c_err = run_c_sql(&sql).expect_err(&sql);
            assert!(
                c_err.contains(&expected_msg),
                "C error for `{sql}` was `{c_err}`, expected `{expected_msg}`"
            );
            let r_err = conn.query(&sql, &[]).unwrap_err();
            assert_eq!(r_err.code, ErrorCode::Error);
            assert_eq!(r_err.message, expected_msg, "Rust mismatch on `{sql}`");
        }
    }
    for sql in [
        "SELECT typeof(random(*)), sqlite_version(*), sqlite_source_id(*), sqlite_source_id();",
        "WITH c AS (SELECT 1) SELECT typeof(random(*)), sqlite_version(*), sqlite_source_id(*), sqlite_source_id() FROM c;",
    ] {
        let expected = run_c_sql(sql).expect(sql);
        let actual = run_rust_script(&conn, sql).expect(sql);
        assert_eq!(actual, expected, "Rust mismatch on {sql}");
    }

    // 3. Custom collation in `CASE operand WHEN expr`, `BETWEEN`, and 1-column `IN (...)`
    //    across BOTH compiled VDBE and CTE-forced interpreter!
    //    First verify `rev` differentially against C SQLite 3.54.1 (`'c' < 'b' < 'a'` under `rev`):
    let rev_exprs = [
        "'b' COLLATE rev BETWEEN 'c' AND 'a'",
        "'b' COLLATE rev BETWEEN 'a' AND 'c'",
        "'b' BETWEEN 'c' COLLATE rev AND 'a' COLLATE rev",
        "CASE 'b' COLLATE rev WHEN 'a' THEN 1 WHEN 'b' THEN 2 ELSE 0 END",
        "'b' COLLATE rev IN ('a', 'b', 'c')",
        "'d' COLLATE rev IN ('a', 'b', 'c')",
    ];
    for expr in rev_exprs {
        let vdbe_sql = format!("SELECT {expr};");
        let cte_sql = format!("WITH c AS (SELECT 1) SELECT {expr} FROM c;");
        let c_out = run_c_sql(&vdbe_sql).unwrap();
        let r_vdbe = run_rust_script(&conn, &vdbe_sql).unwrap();
        let r_cte = run_rust_script(&conn, &cte_sql).unwrap();
        assert_eq!(r_vdbe, c_out, "rev VDBE mismatch for `{expr}`");
        assert_eq!(r_cte, c_out, "rev CTE mismatch for `{expr}`");
    }

    //    Now verify custom equality collation `fold_eq` (`'alpha' == 'ALPHA_ALT'` ONLY under
    //    `fold_eq`, NOT under `BINARY` or `NOCASE`!) on `CASE`, `BETWEEN`, and `IN (...)` across
    //    both compiled VDBE and CTE-forced interpreter:
    conn.execute(
        "CREATE TABLE coll_t(id INTEGER PRIMARY KEY, k TEXT);
         INSERT INTO coll_t VALUES (1, 'alpha'), (2, 'beta');",
    )
    .unwrap();

    let vdbe_coll_q = "SELECT
        CASE k COLLATE fold_eq WHEN 'ALPHA_ALT' THEN 'hit_op' ELSE 'miss' END,
        CASE k WHEN 'ALPHA_ALT' COLLATE fold_eq THEN 'hit_when' ELSE 'miss' END,
        CASE k COLLATE binary WHEN 'ALPHA_ALT' COLLATE fold_eq THEN 'hit_bin' ELSE 'miss_bin' END,
        k COLLATE fold_eq BETWEEN 'ALPHA_ALT' AND 'ALPHA_ALT',
        k COLLATE fold_eq IN ('zzz', 'ALPHA_ALT'),
        k COLLATE binary IN ('zzz', 'ALPHA_ALT' COLLATE fold_eq)
      FROM coll_t WHERE id = 1;";
    let cte_coll_q = "WITH c AS (SELECT id, k FROM coll_t WHERE id = 1)
      SELECT
        CASE k COLLATE fold_eq WHEN 'ALPHA_ALT' THEN 'hit_op' ELSE 'miss' END,
        CASE k WHEN 'ALPHA_ALT' COLLATE fold_eq THEN 'hit_when' ELSE 'miss' END,
        CASE k COLLATE binary WHEN 'ALPHA_ALT' COLLATE fold_eq THEN 'hit_bin' ELSE 'miss_bin' END,
        k COLLATE fold_eq BETWEEN 'ALPHA_ALT' AND 'ALPHA_ALT',
        k COLLATE fold_eq IN ('zzz', 'ALPHA_ALT'),
        k COLLATE binary IN ('zzz', 'ALPHA_ALT' COLLATE fold_eq)
      FROM c;";

    let expected_coll_row = [
        Value::Text("hit_op".into()),
        Value::Text("hit_when".into()),
        Value::Text("miss_bin".into()),
        Value::Integer(1),
        Value::Integer(1),
        Value::Integer(0),
    ];
    let r_coll_vdbe = conn.query(vdbe_coll_q, &[]).unwrap();
    let r_coll_cte = conn.query(cte_coll_q, &[]).unwrap();
    assert_eq!(r_coll_vdbe.rows[0].values(), &expected_coll_row);
    assert_eq!(r_coll_cte.rows[0].values(), &expected_coll_row);

    // 4. Custom `register_scalar_function("iif", 3, ...)` shadows 3-arg `iif(...)` on BOTH VDBE
    //    and CTE-forced interpreter, while 2-arg and 4-arg `iif(...)` still resolve to built-in
    //    short-circuiting `IIF` (`sqlite3FindFunction` overload resolution)!
    conn.register_scalar_function(
        "iif",
        3,
        FunctionFlags::DETERMINISTIC | FunctionFlags::RESULT_SUBTYPE,
        |_args| {
            Ok(RuntimeValue::with_subtype(
                Value::Text("custom_iif3".into()),
                91,
            ))
        },
    )
    .unwrap();

    for sql in [
        "SELECT iif(0, 'a', 'b'), subtype(iif(0, 'a', 'b')), iif(0, test_bad_subtype('b1', 1), 1, test_set_subtype('builtin4', 74)), subtype(iif(0, test_bad_subtype('b1', 1), 1, test_set_subtype('builtin4', 74))), iif(0, test_bad_subtype('b1', 1));",
        "WITH c AS (SELECT 1) SELECT iif(0, 'a', 'b'), subtype(iif(0, 'a', 'b')), iif(0, test_bad_subtype('b1', 1), 1, test_set_subtype('builtin4', 74)), subtype(iif(0, test_bad_subtype('b1', 1), 1, test_set_subtype('builtin4', 74))), iif(0, test_bad_subtype('b1', 1)) FROM c;",
    ] {
        let qr = conn.query(sql, &[]).unwrap();
        assert_eq!(
            qr.rows[0].values(),
            &[
                Value::Text("custom_iif3".into()),
                Value::Integer(91),
                Value::Text("builtin4".into()),
                Value::Integer(74),
                Value::Null,
            ],
            "failed overload resolution for `{sql}`"
        );
    }
}

#[test]
fn group65_active_read_retains_preexisting_scalar_overload() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    fn next_integer(stmt: &mut sqliters::Statement) -> Option<i64> {
        match stmt.step().unwrap() {
            sqliters::StepResult::Row(row) => Some(row.get_i64(0).unwrap()),
            sqliters::StepResult::Done => None,
        }
    }

    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        for use_builtin in [true, false] {
            let db = sqliters::Connection::open_in_memory().unwrap();
            db.execute_batch(&format!(
                "PRAGMA encoding='{encoding}';
                CREATE TABLE records(id INTEGER PRIMARY KEY, v TEXT);
                INSERT INTO records VALUES(1,'x'),(2,'yy'),(3,'zzz');"
            )).unwrap();
            let (name, arity, sql, expected) = if use_builtin {
                ("length", -1, "SELECT length(v) FROM records ORDER BY id", [1_i64, 2, 3])
            } else {
                db.register_scalar_function("app_measure", -1, FunctionFlags::NONE, |_| {
                    Ok(RuntimeValue::plain(Value::Integer(101)))
                }).unwrap();
                ("app_measure", 1, "SELECT app_measure(id) FROM records ORDER BY id", [101; 3])
            };
            let mut held = db.prepare(sql).unwrap();
            assert_eq!(next_integer(&mut held), Some(expected[0]));

            let calls = Arc::new(AtomicUsize::new(0));
            let count = Arc::clone(&calls);
            db.register_scalar_function(name, arity, FunctionFlags::NONE, move |_| {
                count.fetch_add(1, Ordering::Relaxed);
                Ok(RuntimeValue::plain(Value::Integer(202)))
            }).unwrap();
            let result = db.query(sql, &[]).unwrap();
            assert_eq!(result.rows.len(), 3);
            assert!(result.rows.iter().all(|row| row.get_i64(0) == Some(202)));
            assert_eq!(calls.load(Ordering::Relaxed), 3);

            assert_eq!(next_integer(&mut held), Some(expected[1]));
            assert_eq!(next_integer(&mut held), Some(expected[2]));
            assert_eq!(next_integer(&mut held), None);
            assert_eq!(held.c_reprepare_status().0, 0);
            assert_eq!(calls.load(Ordering::Relaxed), 3);
        }
    }
}

#[test]
fn group64_file_sorter_mmap_control_survives_early_reset() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(
        "PRAGMA page_size=512;
         PRAGMA temp_store=FILE; PRAGMA cache_size=1; PRAGMA threads=0;
         CREATE TABLE items(id INTEGER PRIMARY KEY, v TEXT);
         WITH RECURSIVE seq(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM seq WHERE i<80)
         INSERT INTO items SELECT i,printf('%03d%040000d', i, 0) FROM seq;",
    )
    .unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&calls);
    db.register_collation("app_order", move |left, right| {
        observed.fetch_add(1, AtomicOrdering::Relaxed);
        right.cmp(left)
    }).unwrap();
    let mut statement = db.prepare("SELECT id FROM items ORDER BY v COLLATE app_order,id").unwrap();

    let mut step_counts = Vec::new();
    for limit in [0, i32::MAX, 0] {
        db.set_sorter_mmap_limit(limit).unwrap();
        calls.store(0, AtomicOrdering::Relaxed);
        let mut counts = Vec::new();
        for expected in [80, 79, 78] {
            let StepResult::Row(row) = statement.step().unwrap() else {
                panic!("missing row {expected}");
            };
            assert_eq!(row.get_i64(0), Some(expected));
            counts.push(calls.load(AtomicOrdering::Relaxed));
        }
        assert!(statement.machine_stmt_status(4, false) > 0);
        assert!(counts[0] > 0);
        statement.reset().unwrap();
        step_counts.push(counts);
    }
    assert_eq!(step_counts[0], step_counts[1]);
    assert_eq!(step_counts[0], step_counts[2]);
}

#[test]
fn group65_direct_function_list_captures_rows_on_prepare() {
    const LIST: &str = "PRAGMA function_list";
    const NAME: &str = "app_function_list_marker";

    fn marker_flags(stmt: &mut sqliters::Statement) -> Result<Option<i64>> {
        let mut flags = None;
        while let StepResult::Row(row) = stmt.step()? {
            if row.get_str(0) == Some(NAME) {
                assert!(flags.is_none());
                flags = row.get_i64(5);
            }
        }
        Ok(flags)
    }

    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!("PRAGMA encoding='{encoding}';")).unwrap();
        let mut legacy = db.prepare_v1(LIST).unwrap();
        let mut modern = db.prepare(LIST).unwrap();
        db.register_scalar_function(NAME, 1, FunctionFlags::NONE, |_| {
            Ok(RuntimeValue::plain(Value::Integer(1)))
        }).unwrap();

        assert_eq!(marker_flags(&mut legacy).unwrap(), None);
        assert_eq!(marker_flags(&mut modern).unwrap(), None);
        legacy.reset().unwrap();
        modern.reset().unwrap();

        let err = marker_flags(&mut legacy).unwrap_err();
        assert_eq!((err.code, err.message.as_str()), (ErrorCode::Error, "not an error"));
        assert_eq!(legacy.finalize().unwrap_err().code, ErrorCode::Schema);
        assert_eq!(marker_flags(&mut modern).unwrap(), Some(0));
        assert_eq!(modern.c_reprepare_status().0, 1);

        let mut replacement = db.prepare(LIST).unwrap();
        db.register_scalar_function(NAME, 1, FunctionFlags::DETERMINISTIC, |_| {
            Ok(RuntimeValue::plain(Value::Integer(2)))
        }).unwrap();
        assert_eq!(
            marker_flags(&mut replacement).unwrap(),
            Some(i64::from(FunctionFlags::DETERMINISTIC.0)),
        );
        assert_eq!(replacement.c_reprepare_status().0, 1);

        let mut removed = db.prepare(LIST).unwrap();
        assert!(db.unregister_scalar_function(NAME, 1).unwrap());
        assert_eq!(marker_flags(&mut removed).unwrap(), None);
        assert_eq!(removed.c_reprepare_status().0, 1);

        let mut partial = db.prepare_v1(LIST).unwrap();
        assert!(matches!(partial.step().unwrap(), StepResult::Row(_)));
        partial.reset().unwrap();
        assert_eq!(partial.step().unwrap_err().code, ErrorCode::Error);
        assert_eq!(partial.reset().unwrap_err().code, ErrorCode::Schema);
    }
}

#[test]
fn group65_active_registration_matches_existing_function_definition() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA encoding='{encoding}';
             CREATE TABLE app_data(x);
             INSERT INTO app_data VALUES('a'),('bc');"
        )).unwrap();
        let mut scan = db.prepare("SELECT length(x) FROM app_data ORDER BY rowid").unwrap();
        assert!(matches!(scan.step().unwrap(), StepResult::Row(_)));
        for (name, arity) in [("LENGTH", 1), ("printf", -1), ("sum", 1)] {
            let error = db.register_scalar_function(name, arity, FunctionFlags::NONE, |_| {
                Ok(RuntimeValue::plain(Value::Integer(44)))
            }).unwrap_err();
            assert_eq!(error.code, ErrorCode::Busy, "{encoding} {name}/{arity}");
        }

        db.register_scalar_function("length", -1, FunctionFlags::NONE, |_| {
            Ok(RuntimeValue::plain(Value::Integer(88)))
        }).unwrap();
        // A connection-local variadic match takes precedence over built-in length(1).
        db.register_scalar_function("length", 1, FunctionFlags::NONE, |_| {
            Ok(RuntimeValue::plain(Value::Integer(44)))
        }).unwrap();
        let StepResult::Row(row) = scan.step().unwrap() else { panic!("expected second row") };
        assert_eq!(row.get_i64(0), Some(2));
        assert!(matches!(scan.step().unwrap(), StepResult::Done));
        assert_eq!(db.query("SELECT length('xxx')", &[]).unwrap().rows[0].get_i64(0), Some(44));
    }
}

#[test]
fn group65_prepared_scalar_selection_survives_overload_addition_and_reset() {
    fn integers(stmt: &mut sqliters::Statement) -> Vec<i64> {
        let mut result = Vec::new();
        while let StepResult::Row(row) = stmt.step().unwrap() {
            result.push(row.get_i64(0).unwrap());
        }
        result
    }

    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        for legacy in [true, false] {
            let db = Connection::open_in_memory().unwrap();
            db.execute_batch(&format!(
                "PRAGMA encoding='{encoding}';
                 CREATE TABLE data(id INTEGER PRIMARY KEY, v TEXT);
                 INSERT INTO data VALUES(1,'x'),(2,'yy'),(3,'zzz');
                 CREATE VIEW stored AS SELECT id,length(v) AS n FROM data;
                 CREATE TABLE fire(v); CREATE TABLE log(n);
                 CREATE TRIGGER capture AFTER INSERT ON fire BEGIN
                   INSERT INTO log SELECT length(v) FROM data ORDER BY id;
                 END;
                 CREATE VIEW registry AS SELECT builtin FROM pragma_function_list
                 WHERE name='app_marker';"
            )).unwrap();
            let prepare = |sql| if legacy { db.prepare_v1(sql) } else { db.prepare(sql) }.unwrap();
            let read = "SELECT n FROM stored ORDER BY id";
            let write = "INSERT INTO fire DEFAULT VALUES";
            let mut held_read = prepare(read);
            let mut held_write = prepare(write);
            let mut held_list = prepare("SELECT builtin FROM registry");

            for (name, arity) in [("length", -1), ("app_marker", 0)] {
                db.register_scalar_function(name, arity, FunctionFlags::NONE, |_| {
                    Ok(RuntimeValue::plain(Value::Integer(202)))
                }).unwrap();
            }
            for _ in 0..2 {
                assert_eq!(integers(&mut held_read), [1, 2, 3]);
                assert!(matches!(held_write.step().unwrap(), StepResult::Done));
                assert_eq!(integers(&mut held_list), [0]);
                for stmt in [&mut held_read, &mut held_write, &mut held_list] {
                    assert_eq!(stmt.c_reprepare_status().0, 0);
                    stmt.reset().unwrap();
                }
            }
            assert_eq!(integers(&mut prepare(read)), [202; 3]);
            assert!(matches!(prepare(write).step().unwrap(), StepResult::Done));
            assert_eq!(integers(&mut prepare("SELECT n FROM log ORDER BY rowid")),
                       [1, 2, 3, 1, 2, 3, 202, 202, 202]);
        }
    }
}

#[test]
fn group64_file_sorter_worker_adopts_utf16_encoding_at_step() {
    for (encoding, order) in [("UTF-16le", [1, 2, 0]), ("UTF-16be", [2, 0, 1])] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA page_size=512; PRAGMA encoding='{encoding}';
             PRAGMA temp_store=FILE; PRAGMA cache_size=1; PRAGMA threads=0;
             CREATE TABLE items(id INTEGER PRIMARY KEY, v TEXT);
             WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<18)
             INSERT INTO items SELECT i, CASE i%3 WHEN 0 THEN 'À' WHEN 1 THEN 'ā' ELSE 'A' END
               || printf('%20000s','x') FROM n;"
        )).unwrap();
        let mut statement = db
            .prepare("SELECT id FROM items ORDER BY v COLLATE BINARY NULLS LAST,id")
            .unwrap();
        let expected: Vec<_> = order.into_iter()
            .flat_map(|key| (1..=18).filter(move |id| id % 3 == key)).collect();

        for threads in [1, 0, 1] {
            db.execute_batch(&format!("PRAGMA threads={threads}")).unwrap();
            statement.machine_stmt_status(4, true);
            let mut rows = Vec::new();
            while let StepResult::Row(row) = statement.step().unwrap() {
                rows.push(row.get_i64(0).unwrap());
            }
            assert_eq!(rows, expected, "{encoding}, threads={threads}");
            if threads == 1 {
                assert!(statement.machine_stmt_status(4, false) > 0, "{encoding}");
            }
            statement.reset().unwrap();
        }
    }
}

#[test]
fn group65_scalar_removal_masks_exact_arity_until_registration() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!("PRAGMA encoding='{encoding}';")).unwrap();
        for (arity, value) in [(-1, 101), (1, 202)] {
            db.register_scalar_function("app_count", arity, FunctionFlags::NONE, move |_| {
                Ok(RuntimeValue::plain(Value::Integer(value)))
            }).unwrap();
        }
        assert!(db.unregister_scalar_function("app_count", 1).unwrap());
        assert!(!db.unregister_scalar_function("app_count", 1).unwrap());
        assert!(!db.unregister_scalar_function("length", 1).unwrap());
        for (sql, name) in [("SELECT app_count(1)", "app_count"), ("SELECT length('cat')", "length")] {
            for result in [db.prepare_v1(sql), db.prepare(sql)] {
                let Err(error) = result else { panic!("deleted function accepted") };
                assert_eq!(error.code, ErrorCode::Error);
                assert_eq!(error.message, format!("wrong number of arguments to function {name}()"));
            }
        }
        assert_eq!(db.query("SELECT app_count(1,2)", &[]).unwrap().rows[0].get_i64(0), Some(101));
        let listed = db.query(
            "SELECT builtin,narg FROM pragma_function_list
             WHERE name IN ('app_count','length') ORDER BY builtin,narg", &[]
        ).unwrap();
        assert_eq!(listed.rows.len(), 2);
        assert_eq!(listed.rows[0].values(), &[Value::Integer(0), Value::Integer(-1)]);
        assert_eq!(listed.rows[1].values(), &[Value::Integer(1), Value::Integer(1)]);

        let mut held = db.prepare_v1("SELECT app_count(1,2)").unwrap();
        db.register_scalar_function("app_count", 1, FunctionFlags::NONE, |_| {
            Ok(RuntimeValue::plain(Value::Integer(303)))
        }).unwrap();
        let StepResult::Row(row) = held.step().unwrap() else { panic!("expected held row") };
        assert_eq!(row.get_i64(0), Some(101));
        assert!(matches!(held.step().unwrap(), StepResult::Done));
        assert_eq!(held.c_reprepare_status().0, 0);
        assert_eq!(db.query("SELECT app_count(1)", &[]).unwrap().rows[0].get_i64(0), Some(303));
    }
}

#[test]
fn group65_function_kind_replacement_keeps_one_active_definition() {
    struct Total(i64);

    impl sqliters::WindowAggregateInstance for Total {
        fn step(&mut self, args: &[RuntimeValue]) -> Result<()> {
            if let Value::Integer(value) = args[0].value {
                self.0 += value;
            }
            Ok(())
        }

        fn finalize(&mut self) -> Result<RuntimeValue> {
            Ok(RuntimeValue::plain(Value::Integer(self.0)))
        }
    }

    let db = Connection::open_in_memory().unwrap();
    db.execute_batch("CREATE TABLE data(id INTEGER PRIMARY KEY); INSERT INTO data VALUES(1),(2);")
        .unwrap();
    let register_scalar = || {
        db.register_scalar_function("app_kind", 1, FunctionFlags::NONE, |_| {
            Ok(RuntimeValue::plain(Value::Integer(41)))
        })
    };
    let register_aggregate = |name| {
        db.create_aggregate_function(name, 1, FunctionFlags::NONE, || Box::new(Total(0)))
    };
    let query = "SELECT app_kind(id) FROM data";
    let kinds = "SELECT type FROM pragma_function_list WHERE name='app_kind' AND narg=1";

    register_scalar().unwrap();
    let mut first = db.prepare(query).unwrap();
    assert!(matches!(first.step().unwrap(), StepResult::Row(_)));
    for name in ["app_kind", "sum"] {
        assert_eq!(register_aggregate(name).unwrap_err().code, ErrorCode::Busy);
    }
    first.finalize().unwrap();

    register_aggregate("app_kind").unwrap();
    let results = db.query(query, &[]).unwrap();
    assert_eq!(results.rows.len(), 1);
    assert_eq!(results.rows[0].get_i64(0), Some(3));
    let listed = db.query(kinds, &[]).unwrap();
    assert_eq!(listed.rows.len(), 1);
    assert_eq!(listed.rows[0].get_str(0), Some("a"));

    register_scalar().unwrap();
    let results = db.query(query, &[]).unwrap();
    assert_eq!(results.rows.len(), 2);
    assert!(results.rows.iter().all(|row| row.get_i64(0) == Some(41)));
    let listed = db.query(kinds, &[]).unwrap();
    assert_eq!(listed.rows.len(), 1);
    assert_eq!(listed.rows[0].get_str(0), Some("s"));
}

#[test]
fn group65_function_list_order_and_column_decltype() {
    let names = ["name", "builtin", "type", "enc", "narg", "flags"];
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA encoding='{encoding}';
             CREATE TABLE schema_anchor(x);
             CREATE VIEW list_view AS SELECT * FROM pragma_function_list;"
        )).unwrap();

        let mut statements = [
            db.prepare("PRAGMA function_list").unwrap(),
            db.prepare("SELECT p.* FROM pragma_function_list AS p").unwrap(),
            db.prepare("SELECT * FROM list_view").unwrap(),
        ];
        let mut results = Vec::new();
        for statement in &mut statements {
            assert_eq!(statement.column_names(), names);
            for col in 0..names.len() {
                assert_eq!(statement.column_decltype(col), None);
            }
            let mut rows = Vec::new();
            while let StepResult::Row(row) = statement.step().unwrap() {
                rows.push(row.values().to_vec());
            }
            assert_eq!(rows.len(), 173);
            assert_eq!(rows[0], [
                Value::Text("pow".to_owned()), Value::Integer(1), Value::Text("s".to_owned()),
                Value::Text("utf8".to_owned()), Value::Integer(2), Value::Integer(2099200),
            ]);
            assert_eq!(rows[1][0], Value::Text("group_concat".to_owned()));
            assert_eq!(rows[1][4], Value::Integer(1));
            assert_eq!(rows[2][0], Value::Text("group_concat".to_owned()));
            assert_eq!(rows[2][4], Value::Integer(2));
            assert_eq!(rows[161][0], Value::Text("fts5_locale".to_owned()));
            assert_eq!(rows[161][1], Value::Integer(0));
            assert_eq!(rows[172][0], Value::Text("bm25".to_owned()));
            results.push(rows);
        }
        assert_eq!(results[0], results[1]);
        assert_eq!(results[0], results[2]);

        let projection = db.prepare("SELECT p.narg AS arguments, p.name FROM pragma_function_list AS p").unwrap();
        assert_eq!(projection.column_names(), ["arguments", "name"]);
        assert_eq!(projection.column_decltype(0), None);
        assert_eq!(projection.column_decltype(1), None);

        db.execute_batch("CREATE TEMP TABLE pragma_function_list(name TEXT)").unwrap();
        let shadow = db.prepare("SELECT name FROM temp.pragma_function_list").unwrap();
        assert_eq!(shadow.column_decltype(0).as_deref(), Some("TEXT"));
    }
}

#[test]
fn group64_file_sorter_worker_runs_in_both_execution_modes() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA page_size=512; PRAGMA encoding='{encoding}';
             PRAGMA temp_store=DEFAULT; PRAGMA cache_size=1; PRAGMA threads=0;
             CREATE TABLE items(id INTEGER PRIMARY KEY, v TEXT);
             WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<20)
             INSERT INTO items SELECT i, printf('%03d%20000s',20-i,'x') FROM n;"
        )).unwrap();
        let mut statement = db
            .prepare("SELECT id FROM items ORDER BY v COLLATE BINARY NULLS LAST,id")
            .unwrap();
        for threads in [1, 0, 1] {
            db.execute_batch(&format!("PRAGMA threads={threads}")).unwrap();
            statement.machine_stmt_status(4, true);
            let StepResult::Row(row) = statement.step().unwrap() else {
                panic!("expected first row in {encoding}");
            };
            assert_eq!(row.get_i64(0), Some(20));
            if threads == 1 {
                assert!(statement.machine_stmt_status(4, false) > 0, "{encoding}");
            }
            statement.reset().unwrap();
        }
    }
}

#[test]
fn group65_direct_function_list_honors_prepare_authorizer_and_reset() {
    use sqliters::{AuthorizerAction, AuthorizerResult};

    for decision in [AuthorizerResult::Ok, AuthorizerResult::Ignore, AuthorizerResult::Deny] {
        let db = Connection::open_in_memory().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&calls);
        db.set_authorizer(Some(Box::new(move |action, name, _, database, _| {
            if action != AuthorizerAction::Pragma {
                return AuthorizerResult::Ok;
            }
            assert_eq!(name, Some("function_list"));
            assert_eq!(database, None);
            observed.fetch_add(1, AtomicOrdering::Relaxed);
            decision
        }))).unwrap();

        let Err(unknown) = db.prepare("PRAGMA absent.function_list") else {
            panic!("undefined schema accepted")
        };
        assert_eq!((unknown.code, unknown.offset), (ErrorCode::Error, Some(7)));
        assert_eq!(calls.load(AtomicOrdering::Relaxed), 0);

        let result = db.prepare("PRAGMA function_list");
        assert_eq!(calls.load(AtomicOrdering::Relaxed), 1);
        if decision == AuthorizerResult::Deny {
            let Err(error) = result else { panic!("denied PRAGMA prepared") };
            assert_eq!(error.code, ErrorCode::Auth);
            continue;
        }
        let mut statement = result.unwrap();
        let allow = decision == AuthorizerResult::Ok;
        assert_eq!(statement.column_count(), if allow { 6 } else { 0 });
        db.register_scalar_function("app_auth_marker", 0, FunctionFlags::NONE, |_| {
            Ok(RuntimeValue::plain(Value::Integer(1)))
        }).unwrap();

        for expected in [false, allow] {
            let mut found = false;
            while let StepResult::Row(row) = statement.step().unwrap() {
                found |= row.get_str(0) == Some("app_auth_marker");
            }
            assert_eq!(found, expected);
            statement.reset().unwrap();
        }
        assert_eq!(statement.c_reprepare_status().0, 1);
        assert_eq!(calls.load(AtomicOrdering::Relaxed), 2);
    }
}

#[test]
fn group65_direct_function_list_machine_program_and_progress() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA encoding='{encoding}'; CREATE TABLE encoding_anchor(x);"
        )).unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let record = calls.clone();
        db.progress_handler(1, Some(Box::new(move || {
            record.fetch_add(1, AtomicOrdering::Relaxed);
            false
        }))).unwrap();

        let mut explain = db.prepare("EXPLAIN PRAGMA function_list").unwrap();
        let mut opcodes = Vec::new();
        while let StepResult::Row(row) = explain.step().unwrap() {
            assert_eq!(row.get_i64(0), Some(opcodes.len() as i64));
            opcodes.push(row.get_str(1).unwrap().to_owned());
        }
        assert_eq!(opcodes.len(), 1215);
        assert_eq!(opcodes[..4], ["Init", "Expire", "String8", "Integer"]);
        assert_eq!(opcodes[1212..], ["ResultRow", "Halt", "Goto"]);
        assert_eq!(calls.load(AtomicOrdering::Relaxed), 0);

        let mut statement = db.prepare("PRAGMA function_list").unwrap();
        for attempt in 0..2 {
            let mut rows = 0;
            while let StepResult::Row(_) = statement.step().unwrap() {
                rows += 1;
                let steps = attempt * 1215 + 3 + 7 * rows;
                assert_eq!(statement.machine_stmt_status(4, false), steps);
                assert_eq!(calls.load(AtomicOrdering::Relaxed), steps as usize);
            }
            assert_eq!(rows, 173);
            let steps = (attempt + 1) * 1215;
            assert_eq!(statement.machine_stmt_status(4, false), steps);
            assert_eq!(calls.load(AtomicOrdering::Relaxed), steps as usize);
            assert_eq!(statement.c_reprepare_status().0, attempt);
            statement.reset().unwrap();
        }
    }
}

#[test]
fn group65_direct_function_list_preserves_rust_name_with_embedded_nul() {
    const NAME: &str = "embedded\0name";
    let db = Connection::open_in_memory().unwrap();
    let mut statement = db.prepare("PRAGMA function_list").unwrap();
    db.register_scalar_function(NAME, 1, FunctionFlags::DETERMINISTIC, |_| {
        Ok(RuntimeValue::plain(Value::Integer(1)))
    }).unwrap();

    for expected in [0, 1] {
        let mut found = 0;
        while let StepResult::Row(row) = statement.step().unwrap() {
            let name = row.get_str(0).unwrap();
            assert_ne!(name, "embedded");
            if name == NAME {
                assert_eq!(row.get_i64(1), Some(0));
                assert_eq!(row.get_i64(4), Some(1));
                found += 1;
            }
        }
        assert_eq!(found, expected);
        statement.reset().unwrap();
    }
}

#[test]
fn group65_prepared_aggregate_keeps_selected_definition_on_reset() {
    struct ConstantTotal;

    impl sqliters::WindowAggregateInstance for ConstantTotal {
        fn step(&mut self, _: &[RuntimeValue]) -> Result<()> {
            Ok(())
        }

        fn finalize(&mut self) -> Result<RuntimeValue> {
            Ok(RuntimeValue::plain(Value::Integer(81)))
        }
    }

    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA encoding='{encoding}';
             CREATE TABLE data(id INTEGER PRIMARY KEY);
             INSERT INTO data VALUES(1),(2),(3);"
        )).unwrap();
        let sql = "SELECT sum(id) FROM data";
        let mut legacy = db.prepare_v1(sql).unwrap();
        let mut modern = db.prepare(sql).unwrap();

        db.create_aggregate_function("sum", -1, FunctionFlags::NONE, || Box::new(ConstantTotal))
            .unwrap();
        for statement in [&mut legacy, &mut modern] {
            for _ in 0..2 {
                let StepResult::Row(row) = statement.step().unwrap() else {
                    panic!("missing aggregate result");
                };
                assert_eq!(row.get_i64(0), Some(6));
                assert!(matches!(statement.step().unwrap(), StepResult::Done));
                assert_eq!(statement.c_reprepare_status().0, 0);
                statement.reset().unwrap();
            }
        }
        assert_eq!(db.query(sql, &[]).unwrap().rows[0].get_i64(0), Some(81));
    }
}

#[test]
fn group64_file_sorter_two_worker_order_and_reset() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA page_size=512; PRAGMA encoding='{encoding}';
             PRAGMA temp_store=FILE; PRAGMA cache_size=1;
             CREATE TABLE items(id INTEGER PRIMARY KEY, v TEXT);
             WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<24)
             INSERT INTO items SELECT i, CASE WHEN i%3=0 THEN NULL
               ELSE printf('%02d%22000s',i%3,'x') END FROM n;"
        )).unwrap();
        let mut statement = db.prepare(
            "SELECT id FROM items ORDER BY v COLLATE BINARY NULLS LAST,id"
        ).unwrap();
        let expected: Vec<_> = [1, 2, 0].into_iter()
            .flat_map(|group| (1..=24).filter(move |id| id % 3 == group)).collect();

        for (threads, take) in [(0, 24), (2, 1), (1, 24), (2, 24)] {
            db.execute_batch(&format!("PRAGMA threads={threads}")).unwrap();
            statement.machine_stmt_status(4, true);
            for &id in expected.iter().take(take) {
                let StepResult::Row(row) = statement.step().unwrap() else {
                    panic!("expected row in {encoding}, threads={threads}");
                };
                assert_eq!(row.get_i64(0), Some(id));
            }
            if take == expected.len() {
                assert!(matches!(statement.step().unwrap(), StepResult::Done));
            }
            if threads == 2 {
                assert!(statement.machine_stmt_status(4, false) > 0, "{encoding}");
            }
            statement.reset().unwrap();
        }
    }
}

#[test]
fn group65_function_list_application_hash_and_overload_order() {
    struct Total;
    impl sqliters::WindowAggregateInstance for Total {
        fn step(&mut self, _: &[RuntimeValue]) -> Result<()> {
            Ok(())
        }

        fn finalize(&mut self) -> Result<RuntimeValue> {
            Ok(RuntimeValue::plain(Value::Integer(0)))
        }
    }

    let db = Connection::open_in_memory().unwrap();
    let scalar = |name, arity| {
        db.register_scalar_function(name, arity, FunctionFlags::NONE, |_| {
            Ok(RuntimeValue::plain(Value::Integer(11)))
        }).unwrap();
    };
    let aggregate = |name, arity| {
        db.create_aggregate_function(name, arity, FunctionFlags::NONE, || Box::new(Total))
            .unwrap();
    };
    let listed = || {
        let mut stmt = db.prepare("PRAGMA function_list").unwrap();
        let mut rows = Vec::new();
        while let StepResult::Row(row) = stmt.step().unwrap() {
            let name = row.get_str(0).unwrap();
            if name.eq_ignore_ascii_case("ZEBRA")
                || name.eq_ignore_ascii_case("APP_ALPHA")
                || name.eq_ignore_ascii_case("SHADOW_MIXED")
                || name.eq_ignore_ascii_case("OO_ORDER")
            {
                rows.push((
                    name.to_owned(),
                    row.get_str(2).unwrap().to_owned(),
                    row.get_i64(4).unwrap(),
                ));
            }
        }
        rows
    };

    scalar("ZEBRA", 1);
    scalar("aPp_AlPhA", 0);
    scalar("Shadow_MiXeD", 2);
    aggregate("shADow_mixed", 1);
    aggregate("SHADOW_MIXED", -1);
    let before = listed();
    assert_eq!(before, [
        ("shadow_mixed".to_owned(), "a".to_owned(), -1),
        ("shadow_mixed".to_owned(), "a".to_owned(), 1),
        ("shadow_mixed".to_owned(), "s".to_owned(), 2),
        ("app_alpha".to_owned(), "s".to_owned(), 0),
        ("zebra".to_owned(), "s".to_owned(), 1),
    ]);

    assert!(db.unregister_scalar_function("SHADOW_MIXED", 2).unwrap());
    scalar("Oo_Order", 1);
    scalar("SHADOW_MIXED", 2);
    aggregate("Shadow_Mixed", 1);
    assert_eq!(&listed()[..5], before.as_slice());
    assert_eq!(db.query("SELECT zEbRa(1)", &[]).unwrap().rows[0].get_i64(0), Some(11));

    // sqlite3CreateFunc rejects a name longer than 255 bytes with SQLITE_MISUSE.
    let too_long = "ExtraName".repeat(30);
    let err = db
        .register_scalar_function(too_long.as_str(), 0, FunctionFlags::NONE, |_| {
            Ok(RuntimeValue::plain(Value::Integer(11)))
        })
        .unwrap_err();
    assert_eq!(err.code, sqliters::ErrorCode::Misuse);
    let rust_only = "ExtraName".repeat(28);
    scalar(rust_only.as_str(), 0);
    let output = db.query("PRAGMA function_list", &[]).unwrap();
    // (pragma_function_list lists the names folded to lower case)
    let listed_name = rust_only.to_ascii_lowercase();
    assert!(output.rows.iter().any(|row| row.get_str(0) == Some(listed_name.as_str())));
}

#[test]
fn group64_file_sorter_worker_count_follows_build_limit() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA page_size=512; PRAGMA encoding='{encoding}';
             PRAGMA temp_store=DEFAULT; PRAGMA cache_size=1;
             CREATE TABLE items(id INTEGER PRIMARY KEY, v TEXT);
             WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<24)
             INSERT INTO items SELECT i, printf('%02d%70000s',24-i,'x') FROM n;"
        )).unwrap();
        let mut statement = db.prepare(
            "SELECT id FROM items ORDER BY v COLLATE BINARY NULLS LAST,id"
        ).unwrap();
        for (request, expected_threads) in [(0, 0), (3, 3), (8, 8), (9, 8), (1, 1), (0, 0)] {
            let setting = db.query(&format!("PRAGMA threads={request}"), &[]).unwrap();
            assert_eq!(setting.rows[0].get_i64(0), Some(expected_threads));
            statement.machine_stmt_status(4, true);
            for id in (1..=24).rev() {
                let StepResult::Row(row) = statement.step().unwrap() else {
                    panic!("expected row in {encoding}, threads={request}");
                };
                assert_eq!(row.get_i64(0), Some(id));
                if request == 3 {
                    break;
                }
            }
            if request != 3 {
                assert!(matches!(statement.step().unwrap(), StepResult::Done));
            }
            if request > 0 {
                assert!(statement.machine_stmt_status(4, false) > 0, "{encoding}");
            }
            statement.reset().unwrap();
        }
    }
}

#[test]
fn group65_function_list_authorized_machine_progress_and_reauthorization() {
    use sqliters::{AuthorizerAction, AuthorizerResult};

    let db = Connection::open_in_memory().unwrap();
    let policy = Arc::new(AtomicUsize::new(0));
    let auth_calls = Arc::new(AtomicUsize::new(0));
    let decision = policy.clone();
    let observed = auth_calls.clone();
    db.set_authorizer(Some(Box::new(move |action, name, value, schema, inner| {
        assert_eq!(action, AuthorizerAction::Pragma);
        assert_eq!((name, value, schema, inner), (Some("function_list"), None, None, None));
        observed.fetch_add(1, AtomicOrdering::Relaxed);
        match decision.load(AtomicOrdering::Relaxed) {
            0 => AuthorizerResult::Ok,
            1 => AuthorizerResult::Ignore,
            _ => AuthorizerResult::Deny,
        }
    }))).unwrap();
    let progress_calls = Arc::new(AtomicUsize::new(0));
    let progressed = progress_calls.clone();
    db.progress_handler(1, Some(Box::new(move || {
        progressed.fetch_add(1, AtomicOrdering::Relaxed);
        false
    }))).unwrap();

    let mut stmt = db.prepare("PRAGMA function_list").unwrap();
    assert_eq!(auth_calls.load(AtomicOrdering::Relaxed), 1);
    assert!(matches!(stmt.step().unwrap(), StepResult::Row(_)));
    assert_eq!(auth_calls.load(AtomicOrdering::Relaxed), 1);
    assert_eq!(stmt.machine_stmt_status(4, false), 10);
    assert_eq!(progress_calls.load(AtomicOrdering::Relaxed), 10);

    stmt.reset().unwrap();
    policy.store(1, AtomicOrdering::Relaxed);
    assert!(matches!(stmt.step().unwrap(), StepResult::Done));
    assert_eq!(auth_calls.load(AtomicOrdering::Relaxed), 2);
    assert_eq!(stmt.column_count(), 0);
    assert_eq!(stmt.c_reprepare_status().0, 1);
    assert_eq!(stmt.machine_stmt_status(4, false), 14);
    assert_eq!(progress_calls.load(AtomicOrdering::Relaxed), 14);

    stmt.reset().unwrap();
    policy.store(2, AtomicOrdering::Relaxed);
    assert_eq!(stmt.step().unwrap_err().code, ErrorCode::Auth);
    assert_eq!(auth_calls.load(AtomicOrdering::Relaxed), 3);
    assert_eq!(progress_calls.load(AtomicOrdering::Relaxed), 14);
    assert_eq!(stmt.finalize().unwrap_err().code, ErrorCode::Auth);

    const RUST_NAME: &str = "Enabled\0callback";
    db.register_scalar_function(RUST_NAME, 0, FunctionFlags::NONE, |_| {
        Ok(RuntimeValue::plain(Value::Null))
    }).unwrap();
    policy.store(0, AtomicOrdering::Relaxed);
    let mut retained = db.prepare("PRAGMA function_list").unwrap();
    let mut found = false;
    while let StepResult::Row(row) = retained.step().unwrap() {
        found |= row.get_str(0) == Some(RUST_NAME);
    }
    assert!(found);
    assert_eq!(retained.machine_stmt_status(4, false), 0);

    policy.store(1, AtomicOrdering::Relaxed);
    let mut ignored = db.prepare("PRAGMA function_list").unwrap();
    assert!(matches!(ignored.step().unwrap(), StepResult::Done));
    assert_eq!(ignored.column_count(), 0);
    assert_eq!(ignored.machine_stmt_status(4, false), 4);
}

#[test]
fn group65_function_list_table_checks_inner_authorizer_on_each_filter() {
    use sqliters::{AuthorizerAction, AuthorizerResult};

    let db = Connection::open_in_memory().unwrap();
    db.execute_batch("CREATE VIEW visible_functions AS SELECT name FROM pragma_function_list").unwrap();
    let decision = Arc::new(AtomicUsize::new(1));
    let checks = Arc::new(AtomicUsize::new(0));
    let state = decision.clone();
    let calls = checks.clone();
    db.set_authorizer(Some(Box::new(move |action, a, b, schema, inner| {
        if action == AuthorizerAction::Pragma {
            assert_eq!((a, b, schema, inner), (Some("function_list"), None, None, None));
            calls.fetch_add(1, AtomicOrdering::Relaxed);
            return match state.load(AtomicOrdering::Relaxed) {
                0 => AuthorizerResult::Ok,
                1 => AuthorizerResult::Ignore,
                _ => AuthorizerResult::Deny,
            };
        }
        AuthorizerResult::Ok
    }))).unwrap();

    let mut held = db.prepare("SELECT name FROM visible_functions LIMIT 1").unwrap();
    assert_eq!(checks.load(AtomicOrdering::Relaxed), 0);
    assert!(matches!(held.step().unwrap(), StepResult::Done));
    assert_eq!(checks.load(AtomicOrdering::Relaxed), 1);
    held.reset().unwrap();

    decision.store(2, AtomicOrdering::Relaxed);
    assert_eq!(held.step().unwrap_err().code, ErrorCode::Auth);
    assert_eq!(checks.load(AtomicOrdering::Relaxed), 2);
    assert_eq!(held.reset().unwrap_err().code, ErrorCode::Auth);

    let mut legacy = db.prepare_v1("SELECT name FROM pragma_function_list LIMIT 1").unwrap();
    assert_eq!(legacy.step().unwrap_err().code, ErrorCode::Error);
    assert_eq!(legacy.finalize().unwrap_err().code, ErrorCode::Auth);
    assert_eq!(checks.load(AtomicOrdering::Relaxed), 3);

    decision.store(0, AtomicOrdering::Relaxed);
    let StepResult::Row(row) = held.step().unwrap() else {
        panic!("missing allowed function name");
    };
    assert_eq!(row.get_str(0), Some("pow"));
    assert_eq!(checks.load(AtomicOrdering::Relaxed), 4);
}

#[test]
fn group64_file_sorter_late_mmap_opt_in_with_one_worker() {
    check_file_sorter_late_mmap_opt_in(1);
}

#[test]
fn group64_file_sorter_late_mmap_opt_in_with_two_workers() {
    check_file_sorter_late_mmap_opt_in(2);
}

#[test]
fn group64_file_sorter_late_mmap_opt_in_with_many_workers() {
    for workers in 3..=8 {
        check_file_sorter_late_mmap_opt_in(workers);
    }
}

fn check_file_sorter_late_mmap_opt_in(workers: u8) {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(&format!(
        "PRAGMA page_size=512; PRAGMA temp_store=FILE; PRAGMA cache_size=1; PRAGMA threads={workers};
         CREATE TABLE items(id INTEGER PRIMARY KEY, v TEXT);
         WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<53)
         INSERT INTO items SELECT i,printf('%03d%8190s',i,'x') FROM n;"
    )).unwrap();
    let mut statement = db.prepare(
        "SELECT id FROM items ORDER BY v COLLATE BINARY NULLS LAST,id"
    ).unwrap();

    for end in [50, 53] {
        db.set_sorter_mmap_limit(0).unwrap();
        statement.machine_stmt_status(4, true);
        for id in 1..=end {
            let StepResult::Row(row) = statement.step().unwrap() else {
                panic!("expected row {id}");
            };
            assert_eq!(row.get_i64(0), Some(id));
            if id == 1 {
                db.set_sorter_mmap_limit(i32::MAX).unwrap();
            }
        }
        assert!(statement.machine_stmt_status(4, false) > 0);
        if end == 53 {
            assert!(matches!(statement.step().unwrap(), StepResult::Done));
        }
        statement.reset().unwrap();
    }
}

#[test]
fn group65_legacy_window_replacement_preserves_expiry_diagnostic() {
    struct Window(i64);

    impl sqliters::WindowAggregateInstance for Window {
        fn step(&mut self, args: &[RuntimeValue]) -> sqliters::Result<()> {
            if let Value::Integer(value) = args[0].value {
                self.0 += value;
            }
            Ok(())
        }

        fn inverse(&mut self, args: &[RuntimeValue]) -> sqliters::Result<()> {
            if let Value::Integer(value) = args[0].value {
                self.0 -= value;
            }
            Ok(())
        }

        fn value(&self) -> sqliters::Result<RuntimeValue> {
            Ok(RuntimeValue::plain(Value::Integer(self.0)))
        }

        fn finalize(&mut self) -> sqliters::Result<RuntimeValue> {
            self.value()
        }
    }

    let db = Connection::open_in_memory().unwrap();
    db.execute_batch("CREATE TABLE vals(i INTEGER PRIMARY KEY,v INTEGER);
                      INSERT INTO vals VALUES (1,1),(2,2),(3,3);").unwrap();
    let sql = "SELECT sum(v) OVER (ORDER BY i ROWS BETWEEN 1 PRECEDING AND CURRENT ROW)
               FROM vals ORDER BY i";
    let mut legacy = db.prepare_v1(sql).unwrap();
    let mut modern = db.prepare(sql).unwrap();

    db.create_window_function("sum", 1, FunctionFlags::NONE, || Box::new(Window(200)))
        .unwrap();

    let err = legacy.step().unwrap_err();
    assert_eq!(err.code, ErrorCode::Error);
    assert_eq!(err.message, "not an error");
    let err = legacy.reset().unwrap_err();
    assert_eq!(err.code, ErrorCode::Schema);
    assert_eq!(err.message, "not an error");
    assert_eq!(legacy.step().unwrap_err().code, ErrorCode::Error);
    assert_eq!(legacy.finalize().unwrap_err().code, ErrorCode::Schema);

    let StepResult::Row(row) = modern.step().unwrap() else {
        panic!("missing automatically reprepared window row");
    };
    assert_eq!(row.get_i64(0), Some(201));
    assert_eq!(modern.c_reprepare_status().0, 1);
}

#[test]
fn group65_machine_window_finalizes_accumulator_before_next_partition() {
    struct Window {
        total: i64,
        finalized: Arc<AtomicUsize>,
    }

    impl sqliters::WindowAggregateInstance for Window {
        fn step(&mut self, args: &[RuntimeValue]) -> sqliters::Result<()> {
            if let Value::Integer(value) = args[0].value {
                self.total += value;
            }
            Ok(())
        }

        fn inverse(&mut self, args: &[RuntimeValue]) -> sqliters::Result<()> {
            if let Value::Integer(value) = args[0].value {
                self.total -= value;
            }
            Ok(())
        }

        fn value(&self) -> sqliters::Result<RuntimeValue> {
            Ok(RuntimeValue::plain(Value::Integer(self.total)))
        }

        fn finalize(&mut self) -> sqliters::Result<RuntimeValue> {
            self.finalized.fetch_add(1, AtomicOrdering::Relaxed);
            self.value()
        }
    }

    let db = Connection::open_in_memory().unwrap();
    db.execute_batch("CREATE TABLE v(i INTEGER PRIMARY KEY, a INTEGER);
                      INSERT INTO v VALUES(1,1),(2,2),(3,3),(4,4),(5,5);").unwrap();
    let finalized = Arc::new(AtomicUsize::new(0));
    let counter = finalized.clone();
    db.create_window_function("win", 1, FunctionFlags::NONE, move || Box::new(Window {
        total: 0,
        finalized: counter.clone(),
    })).unwrap();
    let mut stmt = db.prepare(
        "SELECT win(a) OVER(PARTITION BY i%2 ORDER BY i
                             ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) FROM v"
    ).unwrap();
    let machine = stmt.c_program_for_testing().is_some();
    assert!(machine);
    for (position, expected) in [2, 6, 1].into_iter().enumerate() {
        let StepResult::Row(row) = stmt.step().unwrap() else {
            panic!("missing window result");
        };
        assert_eq!(row.get_i64(0), Some(expected));
        if machine {
            assert_eq!(finalized.load(AtomicOrdering::Relaxed), usize::from(position == 2));
        }
    }
    stmt.finalize().unwrap();
    assert_eq!(finalized.load(AtomicOrdering::Relaxed), 2);
}

#[test]
fn group65_v1_machine_retains_application_aggregate_callback_error() {
    use sqliters::WindowAggregateInstance;

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Callback {
        Step,
        Value,
        Final,
    }

    struct FailingAggregate {
        count: Arc<AtomicUsize>,
        stage: Callback,
        fail_on: usize,
        code: ErrorCode,
        sum: i64,
    }

    impl FailingAggregate {
        fn check(&self, stage: Callback) -> sqliters::Result<()> {
            if self.stage == stage
                && self.count.fetch_add(1, AtomicOrdering::Relaxed) + 1 == self.fail_on
            {
                return Err(SqliteError::new(self.code, "application callback fault"));
            }
            Ok(())
        }
    }

    impl WindowAggregateInstance for FailingAggregate {
        fn step(&mut self, args: &[RuntimeValue]) -> sqliters::Result<()> {
            self.check(Callback::Step)?;
            let Value::Integer(value) = args[0].value else { panic!("expected integer"); };
            self.sum += value;
            Ok(())
        }

        fn inverse(&mut self, args: &[RuntimeValue]) -> sqliters::Result<()> {
            let Value::Integer(value) = args[0].value else { panic!("expected integer"); };
            self.sum -= value;
            Ok(())
        }

        fn value(&self) -> sqliters::Result<RuntimeValue> {
            self.check(Callback::Value)?;
            Ok(RuntimeValue::plain(Value::Integer(self.sum)))
        }

        fn finalize(&mut self) -> sqliters::Result<RuntimeValue> {
            self.check(Callback::Final)?;
            Ok(RuntimeValue::plain(Value::Integer(self.sum)))
        }
    }

    let window = "SELECT app_sum(a) OVER(
        ORDER BY i ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) FROM items ORDER BY i";
    for (sql, stage, fail_on, visible_rows) in [
        (window, Callback::Step, 1, 0),
        (window, Callback::Value, 3, 2),
        ("SELECT app_sum(a) FROM items", Callback::Final, 1, 0),
        ("SELECT app_sum(a) FROM items GROUP BY i%2 ORDER BY i%2", Callback::Final, 2, 1),
    ] {
        for code in [ErrorCode::Error, ErrorCode::Busy, ErrorCode::Schema] {
            for reset in [true, false] {
                let db = Connection::open_in_memory().unwrap();
                db.execute_batch(
                    "CREATE TABLE items(i INTEGER PRIMARY KEY, a INTEGER);
                     INSERT INTO items VALUES (1,1),(2,2),(3,3),(4,4),(5,5);",
                ).unwrap();
                let calls = Arc::new(AtomicUsize::new(0));
                let seen = Arc::clone(&calls);
                let factory = move || {
                    Box::new(FailingAggregate {
                        count: Arc::clone(&seen), stage, fail_on, code, sum: 0,
                    }) as Box<dyn WindowAggregateInstance>
                };
                if sql == window {
                    db.create_window_function("app_sum", 1, FunctionFlags::NONE, factory).unwrap();
                } else {
                    db.create_aggregate_function("app_sum", 1, FunctionFlags::NONE, factory).unwrap();
                }

                let mut statement = db.prepare_v1(sql).unwrap();
                assert!(statement.c_program_for_testing().is_some());
                for _ in 0..visible_rows {
                    assert!(matches!(statement.step().unwrap(), StepResult::Row(_)));
                }
                let step = statement.step().unwrap_err();
                assert_eq!(step.code, ErrorCode::Error);
                assert_eq!(step.message, "SQL logic error");
                assert_eq!(calls.load(AtomicOrdering::Relaxed), fail_on);
                assert_eq!(statement.c_reprepare_status().0, 0);
                if reset {
                    let error = statement.reset().unwrap_err();
                    assert_eq!(error.code, code);
                    assert_eq!(error.message, "application callback fault");
                    assert!(matches!(statement.step().unwrap(), StepResult::Row(_)));
                    statement.finalize().unwrap();
                } else {
                    let error = statement.finalize().unwrap_err();
                    assert_eq!(error.code, code);
                    assert_eq!(error.message, "application callback fault");
                }
            }
        }
    }
}

#[test]
fn group65_function_list_table_authorizes_named_columns() {
    use sqliters::{AuthorizerAction, AuthorizerResult};

    for (decision, sql, label) in [
        (AuthorizerResult::Deny, "SELECT NAME FROM PRAGMA_FUNCTION_LIST", "PRAGMA_FUNCTION_LIST"),
        (AuthorizerResult::Ignore, "SELECT name, builtin FROM pragma_function_list() LIMIT 1",
            "pragma_function_list"),
    ] {
        let db = Connection::open_in_memory().unwrap();
        let reads = Arc::new(AtomicUsize::new(0));
        let events = reads.clone();
        db.set_authorizer(Some(Box::new(move |action, table, column, schema, context| {
            if action == AuthorizerAction::Read && column == Some("name") {
                assert_eq!((table, schema, context), (Some(label), Some("main"), None));
                events.fetch_add(1, AtomicOrdering::Relaxed);
                return decision;
            }
            AuthorizerResult::Ok
        }))).unwrap();

        if decision == AuthorizerResult::Deny {
            let Err(err) = db.prepare(sql) else {
                panic!("denied function list column prepared");
            };
            assert_eq!(err.code, ErrorCode::Auth);
            assert_eq!(err.message, "access to PRAGMA_FUNCTION_LIST.name is prohibited");
        } else {
            let row = db.query_row(sql, &[]).unwrap().unwrap();
            assert_eq!(row.values(), &[Value::Null, Value::Integer(1)]);
        }
        assert_eq!(reads.load(AtomicOrdering::Relaxed), 1);
    }
}

#[test]
fn group65_function_list_table_authorizes_a_read_without_columns() {
    use sqliters::{AuthorizerAction, AuthorizerResult};

    for decision in [AuthorizerResult::Deny, AuthorizerResult::Ignore] {
        let db = Connection::open_in_memory().unwrap();
        let checks = Arc::new(AtomicUsize::new(0));
        let observed = checks.clone();
        db.set_authorizer(Some(Box::new(move |action, table, column, schema, context| {
            if action == AuthorizerAction::Read && table == Some("pragma_function_list") {
                assert_eq!((column, schema, context), (Some(""), None, None));
                observed.fetch_add(1, AtomicOrdering::Relaxed);
                return decision;
            }
            AuthorizerResult::Ok
        }))).unwrap();
        let result = db.prepare("SELECT count(*) FROM pragma_function_list()");
        if decision == AuthorizerResult::Deny {
            let Err(err) = result else {
                panic!("denied registry scan prepared");
            };
            assert_eq!(err.code, ErrorCode::Auth);
            assert_eq!(err.message, "not authorized");
        } else {
            let mut stmt = result.unwrap();
            let StepResult::Row(row) = stmt.step().unwrap() else {
                panic!("missing registry count");
            };
            assert!(row.get_i64(0).is_some_and(|count| count > 0));
        }
        assert_eq!(checks.load(AtomicOrdering::Relaxed), 1);
    }
}

#[test]
fn group65_legacy_fk_error_retains_the_check_phase_on_reset() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(
        "PRAGMA foreign_keys=ON;
         CREATE TABLE parent(id INTEGER PRIMARY KEY);
         CREATE TABLE child(id INTEGER PRIMARY KEY, parent_id REFERENCES parent(id));
         INSERT INTO parent VALUES(1);",
    ).unwrap();

    for (sql, saved) in [
        ("INSERT INTO child VALUES(?1,?2)", 787),
        ("INSERT INTO child VALUES(?1,?2) RETURNING id", 1),
    ] {
        let mut legacy = db.prepare_v1(sql).unwrap();
        let mut modern = db.prepare(sql).unwrap();
        for (stmt, mode, cleanup) in [(&mut legacy, 1, saved), (&mut modern, 787, 787)] {
            stmt.bind(1, Value::Integer(9)).unwrap().bind(2, Value::Integer(4)).unwrap();
            let error = stmt.step().unwrap_err();
            assert_eq!(error.extended_code, mode);
            assert_eq!(error.message, if mode == 1 { "SQL logic error" } else { "FOREIGN KEY constraint failed" });
            let error = stmt.reset().unwrap_err();
            assert_eq!(error.extended_code, cleanup);
            assert_eq!(error.message, "FOREIGN KEY constraint failed");
            assert!(db.is_autocommit());
        }
    }

    assert!(db.query("SELECT * FROM child", &[]).unwrap().rows.is_empty());
    assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
}

#[test]
fn group64_file_sorter_worker_three_key_order_and_reset() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA page_size=512; PRAGMA encoding='{encoding}';
             PRAGMA temp_store=FILE; PRAGMA cache_size=1;
             CREATE TABLE items(id INTEGER PRIMARY KEY, v TEXT, w INTEGER);
             INSERT INTO items SELECT id,
               CASE WHEN id=5 THEN NULL
                    WHEN id<5 THEN printf('a%70000s','x')
                    ELSE printf('b%70000s','x') END,
               w
             FROM (SELECT 1 id, 1 w UNION ALL SELECT 2,NULL UNION ALL SELECT 3,3
                   UNION ALL SELECT 4,NULL UNION ALL SELECT 5,0
                   UNION ALL SELECT 6,1 UNION ALL SELECT 7,2);"
        )).unwrap();
        let mut statement = db.prepare(
            "SELECT id, w FROM items
             ORDER BY v COLLATE BINARY NULLS LAST, w COLLATE BINARY DESC NULLS FIRST, id",
        ).unwrap();
        for threads in [1, 2] {
            db.execute_batch(&format!("PRAGMA threads={threads}")).unwrap();
            statement.machine_stmt_status(4, true);
            let StepResult::Row(first) = statement.step().unwrap() else {
                panic!("expected the first row in {encoding}");
            };
            assert_eq!(first.values(), &[Value::Integer(2), Value::Null]);
            assert!(statement.machine_stmt_status(4, false) > 0, "{encoding}");
            statement.reset().unwrap();

            for (id, w) in [(2, None), (4, None), (3, Some(3)), (1, Some(1)),
                (7, Some(2)), (6, Some(1)), (5, Some(0))]
            {
                let StepResult::Row(row) = statement.step().unwrap() else {
                    panic!("expected id {id} in {encoding}");
                };
                assert_eq!(row.get_i64(0), Some(id));
                assert_eq!(row.get_i64(1), w);
            }
            assert!(matches!(statement.step().unwrap(), StepResult::Done));
            statement.reset().unwrap();
        }
    }
}

#[test]
fn group64_file_sorter_worker_four_through_eight_keys() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA page_size=512; PRAGMA encoding='{encoding}';
             PRAGMA temp_store=FILE; PRAGMA cache_size=1;
             CREATE TABLE items(id INTEGER PRIMARY KEY, v TEXT, w INTEGER, z INTEGER,
                                q INTEGER, r INTEGER, s INTEGER, t INTEGER);
             WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<12)
             INSERT INTO items SELECT i, printf('x%23000s','z'), 0,
                                      i%2, i%3, i%5, i%7, i%11 FROM n;"
        )).unwrap();
        let columns = ["v COLLATE BINARY", "w", "z", "q", "r", "s", "t"];
        let divisors = [2, 3, 5, 7, 11];
        for width in 4..=8 {
            db.execute_batch("PRAGMA threads=0").unwrap();
            let sql = format!("SELECT id FROM items ORDER BY {},id", columns[..width-1].join(","));
            let mut statement = db.prepare(&sql).unwrap();
            db.execute_batch("PRAGMA threads=2").unwrap();

            let mut expected: Vec<i64> = (1..=12).collect();
            expected.sort_unstable_by_key(|id| {
                (divisors[..width-3].iter().map(|d| id % d).collect::<Vec<_>>(), *id)
            });
            let StepResult::Row(first) = statement.step().unwrap() else {
                panic!("expected the first row in {encoding} for {width} keys");
            };
            assert_eq!(first.get_i64(0), Some(expected[0]));
            assert!(statement.machine_stmt_status(4, false) > 0, "{encoding}/{width}");
            statement.reset().unwrap();

            for id in expected {
                let StepResult::Row(row) = statement.step().unwrap() else {
                    panic!("expected row {id} in {encoding} for {width} keys");
                };
                assert_eq!(row.get_i64(0), Some(id));
            }
            assert!(matches!(statement.step().unwrap(), StepResult::Done));
            statement.reset().unwrap();
        }
    }
}

#[test]
fn group65_legacy_write_constraints_keep_the_reset_diagnostic() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch("CREATE TABLE items(id INTEGER PRIMARY KEY, tag TEXT UNIQUE);
                      INSERT INTO items VALUES(1,'present');").unwrap();
    let mut stmt = db.prepare_v1("INSERT INTO items VALUES(2,'present') RETURNING id").unwrap();

    let first = stmt.step().unwrap_err();
    assert_eq!((first.extended_code, first.message.as_str()), (1, "SQL logic error"));
    let reset = stmt.reset().unwrap_err();
    assert_eq!(reset.extended_code, 2067);
    assert_eq!(reset.message, "UNIQUE constraint failed: items.tag");
    let retry = stmt.step().unwrap_err();
    assert_eq!((retry.extended_code, retry.message.as_str()), (1, reset.message.as_str()));
    let finalized = stmt.finalize().unwrap_err();
    assert_eq!((finalized.extended_code, finalized.message), (2067, reset.message));

    assert_eq!(db.query_row("SELECT count(*) FROM items", &[]).unwrap().unwrap().get_i64(0), Some(1));

    let mut partial = db.prepare_v1(
        "INSERT OR FAIL INTO items VALUES(2,'new'), (3,'present')",
    ).unwrap();
    let error = partial.step().unwrap_err();
    assert_eq!(error.extended_code, 1);
    assert_eq!(error.conflict_effect, sqliters::ConflictResolutionEffect::Fail);
    assert_eq!(partial.finalize().unwrap_err().extended_code, 2067);
    assert_eq!(db.query_row("SELECT count(*) FROM items", &[]).unwrap().unwrap().get_i64(0), Some(2));
}

#[test]
fn group64_file_sorter_worker_with_wide_packed_record() {
    let key_columns: Vec<String> = (1..64).map(|column| format!("c{column}")).collect();
    let columns_sql = key_columns.join(",");
    let filler = std::iter::repeat_n("0", 61).collect::<Vec<_>>().join(",");
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA page_size=512; PRAGMA encoding='{encoding}';
             PRAGMA temp_store=FILE; PRAGMA cache_size=1;
             CREATE TABLE items(id INTEGER PRIMARY KEY,{columns_sql});
             WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<12)
             INSERT INTO items SELECT i,printf('x%23000s','z'),{filler},12-i FROM n;"
        )).unwrap();
        let sql = format!("SELECT id FROM items ORDER BY {columns_sql},id");
        let mut statement = db.prepare(&sql).unwrap();
        db.execute_batch("PRAGMA threads=2").unwrap();

        let StepResult::Row(first) = statement.step().unwrap() else {
            panic!("expected first row for {encoding}");
        };
        assert_eq!(first.get_i64(0), Some(12));
        assert!(statement.machine_stmt_status(4, false) > 0, "{encoding}");
        statement.reset().unwrap();

        for id in (1..=12).rev() {
            let StepResult::Row(row) = statement.step().unwrap() else {
                panic!("expected row {id} for {encoding}");
            };
            assert_eq!(row.get_i64(0), Some(id));
        }
        assert!(matches!(statement.step().unwrap(), StepResult::Done));
        statement.reset().unwrap();
    }
}

#[test]
fn group64_file_sorter_worker_rowid_can_precede_other_keys() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA page_size=512; PRAGMA encoding='{encoding}';
             PRAGMA temp_store=FILE; PRAGMA cache_size=1; PRAGMA threads=2;
             CREATE TABLE items(id INTEGER PRIMARY KEY, v TEXT, w INTEGER);
             WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<12)
             INSERT INTO items SELECT i, printf('x%23000s','z'), i%3 FROM n;"
        )).unwrap();
        for order in ["+id DESC,v", "v COLLATE BINARY NULLS LAST,id DESC,w"] {
            let mut statement = db.prepare(&format!(
                "SELECT id,w FROM items ORDER BY {order}"
            )).unwrap();
            let StepResult::Row(first) = statement.step().unwrap() else {
                panic!("expected a first row in {encoding} for {order}");
            };
            assert_eq!(first.get_i64(0), Some(12));
            assert!(statement.machine_stmt_status(4, false) > 0, "{encoding}/{order}");
            statement.reset().unwrap();

            for id in (1..=12).rev() {
                let StepResult::Row(row) = statement.step().unwrap() else {
                    panic!("expected row {id} in {encoding} for {order}");
                };
                assert_eq!(row.get_i64(0), Some(id));
                assert_eq!(row.get_i64(1), Some(id % 3));
            }
            assert!(matches!(statement.step().unwrap(), StepResult::Done));
            statement.reset().unwrap();
        }
    }
}

#[test]
fn group64_file_sorter_worker_uses_a_declared_not_null_unique_key() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA page_size=512; PRAGMA encoding='{encoding}';
             PRAGMA temp_store=FILE; PRAGMA cache_size=1; PRAGMA threads=2;
             CREATE TABLE items(id INTEGER PRIMARY KEY,k TEXT NOT NULL,n INTEGER NOT NULL,p TEXT,
                                UNIQUE(k,n));
             WITH RECURSIVE r(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM r WHERE i<12)
             INSERT INTO items SELECT i,'key',i,printf('x%23000s','z') FROM r;"
        )).unwrap();
        let sql = "SELECT id,p FROM items NOT INDEXED ORDER BY k COLLATE BINARY,n DESC";
        let mut statement = db.prepare(sql).unwrap();
        let StepResult::Row(first) = statement.step().unwrap() else {
            panic!("expected first row for {encoding}");
        };
        assert_eq!(first.get_i64(0), Some(12));
        assert!(statement.machine_stmt_status(4, false) > 0, "{encoding}");
        statement.reset().unwrap();

        for id in (1..=12).rev() {
            let StepResult::Row(row) = statement.step().unwrap() else {
                panic!("expected row {id} for {encoding}");
            };
            assert_eq!(row.get_i64(0), Some(id));
        }
        assert!(matches!(statement.step().unwrap(), StepResult::Done));
        statement.reset().unwrap();

        let result = db.query(sql, &[]).unwrap();
        let ids: Vec<i64> = result.rows.iter().map(|row| row.get_i64(0).unwrap()).collect();
        assert_eq!(ids, (1..=12).rev().collect::<Vec<_>>());
    }
}

#[test]
fn group64_file_sorter_initial_mmap_preserves_worker_reset() {
    for (encoding, workers) in ["UTF-8", "UTF-16le", "UTF-16be"]
        .into_iter().flat_map(|encoding| (1..=9).map(move |workers| (encoding, workers)))
    {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA page_size=512; PRAGMA encoding='{encoding}';
             PRAGMA temp_store=FILE; PRAGMA cache_size=1; PRAGMA threads={workers};
             CREATE TABLE items(id INTEGER PRIMARY KEY, v TEXT);
             WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<17)
             INSERT INTO items SELECT i, printf('x%26000s','z') FROM n;"
        )).unwrap();
        let setting = db.query("PRAGMA threads", &[]).unwrap();
        assert_eq!(setting.rows[0].get_i64(0), Some(workers.min(8)));
        for enable_before_prepare in [true, false] {
            db.set_sorter_mmap_limit(if enable_before_prepare { i32::MAX } else { 0 }).unwrap();
            let mut statement = db.prepare("SELECT id FROM items ORDER BY v,id DESC").unwrap();
            db.set_sorter_mmap_limit(i32::MAX).unwrap();
            let StepResult::Row(first) = statement.step().unwrap() else {
                panic!("expected first row in {encoding} with {workers} workers");
            };
            assert_eq!(first.get_i64(0), Some(17));
            assert!(statement.machine_stmt_status(4, false) > 0, "{encoding}/{workers}");
            statement.reset().unwrap();
            for id in (1..=17).rev() {
                let StepResult::Row(row) = statement.step().unwrap() else {
                    panic!("expected row {id} in {encoding}");
                };
                assert_eq!(row.get_i64(0), Some(id));
            }
            assert!(matches!(statement.step().unwrap(), StepResult::Done));
            statement.reset().unwrap();
        }
    }
}

#[test]
fn group64_file_sorter_worker_uses_without_rowid_physical_primary_key() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA page_size=512; PRAGMA encoding='{encoding}';
             PRAGMA temp_store=FILE; PRAGMA cache_size=1; PRAGMA threads=2;
             CREATE TABLE items(payload TEXT,tag INTEGER,b INTEGER,a TEXT,
                                PRIMARY KEY(a,b DESC)) WITHOUT ROWID;
             WITH RECURSIVE r(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM r WHERE i<12)
             INSERT INTO items SELECT printf('x%23000s','z'),i,i,'key' FROM r;"
        )).unwrap();
        let sql = "SELECT tag,payload FROM items ORDER BY b DESC,a COLLATE BINARY NULLS LAST";
        let mut statement = db.prepare(sql).unwrap();
        let StepResult::Row(first) = statement.step().unwrap() else {
            panic!("expected first row for {encoding}");
        };
        assert_eq!(first.get_i64(0), Some(12));
        assert!(statement.machine_stmt_status(4, false) > 0, "{encoding}");
        statement.reset().unwrap();

        for id in (1..=12).rev() {
            let StepResult::Row(row) = statement.step().unwrap() else {
                panic!("expected row {id} for {encoding}");
            };
            assert_eq!(row.get_i64(0), Some(id));
        }
        assert!(matches!(statement.step().unwrap(), StepResult::Done));
        statement.reset().unwrap();
    }
}

#[test]
fn group65_legacy_limit_mismatch_transfers_diagnostic_on_reset() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch("CREATE TABLE items(id INTEGER PRIMARY KEY); INSERT INTO items VALUES(1),(2);").unwrap();
    let sql = "SELECT id FROM items ORDER BY id LIMIT ?1 OFFSET ?2";
    let mut stmt = db.prepare_v1(sql).unwrap();
    stmt.bind(1, 2).unwrap().bind(2, "bad offset").unwrap();

    let first = stmt.step().unwrap_err();
    assert_eq!((first.extended_code, first.message.as_str()), (1, "SQL logic error"));
    let automatic = stmt.step().unwrap_err();
    assert_eq!((automatic.extended_code, automatic.message.as_str()), (1, "datatype mismatch"));
    let reset = stmt.reset().unwrap_err();
    assert_eq!((reset.extended_code, reset.message.as_str()), (20, "datatype mismatch"));
    let next = stmt.step().unwrap_err();
    assert_eq!((next.extended_code, next.message.as_str()), (1, "datatype mismatch"));
    assert_eq!(stmt.finalize().unwrap_err().extended_code, 20);

    let mut stmt = db.prepare(sql).unwrap();
    stmt.bind(1, 2).unwrap().bind(2, "bad offset").unwrap();
    assert_eq!(stmt.step().unwrap_err().extended_code, 20);
    assert_eq!(stmt.reset().unwrap_err().extended_code, 20);
    stmt.bind(2, 1).unwrap();
    let StepResult::Row(row) = stmt.step().unwrap() else {
        panic!("expected row after rebinding OFFSET");
    };
    assert_eq!(row.get_i64(0), Some(2));
    stmt.finalize().unwrap();
}

#[test]
fn group65_legacy_plain_write_autoreset_keeps_constraint_diagnostic() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(
        "CREATE TABLE items(id INTEGER PRIMARY KEY, value TEXT UNIQUE);
         INSERT INTO items VALUES(1,'used');",
    ).unwrap();

    let sql = "INSERT INTO items VALUES(2,'used')";
    let mut stmt = db.prepare_v1(sql).unwrap();
    let first = stmt.step().unwrap_err();
    assert_eq!((first.extended_code, first.message.as_str()), (1, "SQL logic error"));

    let next = stmt.step().unwrap_err();
    assert_eq!((next.extended_code, next.message.as_str()), (1, "UNIQUE constraint failed: items.value"));
    let finished = stmt.finalize().unwrap_err();
    assert_eq!((finished.extended_code, finished.message.as_str()), (2067, next.message.as_str()));
    assert_eq!(db.total_changes(), 1);
    assert_eq!(db.query_row("SELECT count(*) FROM items", &[]).unwrap().unwrap().get_i64(0), Some(1));
}


#[test]
fn group65_unistr_hex_observes_text_bytes_across_prepared_reset() {
    for (encoding, initial, after_reset) in [
        ("UTF-8", "410042", "F7BFBFBF"),
        ("UTF-16le", "410000004200", "BFDBFFDF"),
        ("UTF-16be", "004100000042", "DBBFDFFF"),
    ] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!("PRAGMA encoding='{encoding}'; CREATE TABLE t(i);"))
            .unwrap();
        let query = "SELECT hex(unistr(?1))";
        for mut stmt in [db.prepare_v1(query).unwrap(), db.prepare(query).unwrap()] {
            stmt.bind_text(1, r"A\u0000B").unwrap();
            let StepResult::Row(first) = stmt.step().unwrap() else {
                panic!("expected first row for {encoding}");
            };
            assert_eq!(first.get_str(0), Some(initial));
            stmt.reset().unwrap();
            stmt.bind_text(1, r"\UFFFFFFFF").unwrap();
            let StepResult::Row(reused) = stmt.step().unwrap() else {
                panic!("expected row after reset for {encoding}");
            };
            assert_eq!(reused.get_str(0), Some(after_reset));
            assert!(matches!(stmt.step().unwrap(), StepResult::Done));
        }
    }
}

#[test]
fn group64_file_sorter_worker_uses_stock_collation_and_rowid() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA page_size=512; PRAGMA encoding='{encoding}';
             PRAGMA temp_store=FILE; PRAGMA cache_size=1; PRAGMA threads=2;
             CREATE TABLE items(id INTEGER PRIMARY KEY, v);
             INSERT INTO items VALUES (1,printf('Alpha%70000s','x')),
                 (2,printf('aLPHA%70000s','x')), (3,printf('trim%70000s','x')),
                 (4,printf('trim%70000s ','x')), (5,NULL), (6,13), (7,x'006100');"
        )).unwrap();
        for (order, expected) in [
            ("v COLLATE NOCASE NULLS LAST,id DESC", [6, 2, 1, 3, 4, 7, 5]),
            ("v COLLATE RTRIM DESC NULLS FIRST,id", [5, 7, 3, 4, 2, 1, 6]),
        ] {
            let mut statement = db.prepare(&format!("SELECT id FROM items ORDER BY {order}")).unwrap();
            let sort = sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_SORT;
            assert_eq!(statement.machine_stmt_status(sort, false), 0);
            let StepResult::Row(first) = statement.step().unwrap() else {
                panic!("expected first row in {encoding} for {order}");
            };
            assert_eq!(first.get_i64(0), Some(expected[0]));
            assert!(statement.machine_stmt_status(4, false) > 0, "{encoding} {order}");
            assert_eq!(statement.machine_stmt_status(sort, false), 1);
            statement.reset().unwrap();
            assert_eq!(statement.machine_stmt_status(sort, false), 1);
            for id in expected {
                let StepResult::Row(row) = statement.step().unwrap() else {
                    panic!("expected row {id} in {encoding} for {order}");
                };
                assert_eq!(row.get_i64(0), Some(id));
            }
            assert!(matches!(statement.step().unwrap(), StepResult::Done));
            assert_eq!(statement.machine_stmt_status(sort, false), 2);
            assert_eq!(statement.machine_stmt_status(sort, true), 2);
            assert_eq!(statement.machine_stmt_status(sort, false), 0);
            statement.reset().unwrap();
            let StepResult::Row(first) = statement.step().unwrap() else { panic!("missing first row after clearing SORT"); };
            assert_eq!(first.get_i64(0), Some(expected[0]));
            assert_eq!(statement.machine_stmt_status(sort, true), 1);
            assert_eq!(statement.machine_stmt_status(sort, false), 0);
            while let StepResult::Row(_) = statement.step().unwrap() {}
            assert_eq!(statement.machine_stmt_status(sort, false), 0);
        }
    }
}

#[test]
fn group65_unistr_length_and_unicode_use_text_registers() {
    for (encoding, byte_count, scalar) in [
        ("UTF-8", 3, 2_097_151),
        ("UTF-16le", 6, 1_048_575),
        ("UTF-16be", 6, 1_048_575),
    ] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!("PRAGMA encoding='{encoding}'; CREATE TABLE t(i);"))
            .unwrap();
        let sql = "SELECT length(unistr(?1)), octet_length(unistr(?1)), unicode(unistr(?1))";
        let mut statement = db.prepare(sql).unwrap();
        statement.bind_text(1, r"A\u0000B").unwrap();
        let StepResult::Row(first) = statement.step().unwrap() else {
            panic!("expected a row in {encoding}");
        };
        assert_eq!(first.get_i64(0), Some(1));
        assert_eq!(first.get_i64(1), Some(byte_count));
        assert_eq!(first.get_i64(2), Some(65));
        statement.reset().unwrap();
        statement.bind_text(1, r"\UFFFFFFFF").unwrap();
        let StepResult::Row(reused) = statement.step().unwrap() else {
            panic!("expected a row after reset in {encoding}");
        };
        assert_eq!(reused.get_i64(0), Some(1));
        assert_eq!(reused.get_i64(1), Some(4));
        assert_eq!(reused.get_i64(2), Some(scalar));
        assert!(matches!(statement.step().unwrap(), StepResult::Done));
    }
}

#[test]
fn group64_file_sort_uses_registered_nocase_and_rtrim_utf8_slots() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        for name in ["NOCASE", "RTRIM"] {
            let db = Connection::open_in_memory().unwrap();
            db.execute_batch(&format!(
                "PRAGMA encoding='{encoding}'; PRAGMA temp_store=FILE; PRAGMA threads=0;
                 CREATE TABLE items(id INTEGER PRIMARY KEY, v TEXT COLLATE {name});
                 INSERT INTO items VALUES (1,'a'),(2,'B'),(3,'a '),(4,'é'),(5,NULL);"
            )).unwrap();
            let calls = Arc::new(AtomicUsize::new(0));
            let log = Arc::clone(&calls);
            db.register_collation(name, move |left, right| {
                log.fetch_add(1, AtomicOrdering::Relaxed);
                right.cmp(left)
            }).unwrap();

            let sql = "SELECT id FROM items ORDER BY v DESC NULLS FIRST,id DESC";
            let mut statement = db.prepare(sql).unwrap();
            assert_eq!(calls.load(AtomicOrdering::Relaxed), 0);
            let StepResult::Row(first) = statement.step().unwrap() else {
                panic!("expected first row for {encoding} {name}");
            };
            assert_eq!(first.get_i64(0), Some(5));
            assert!(calls.load(AtomicOrdering::Relaxed) > 0);
            statement.reset().unwrap();

            db.register_collation(name, |left, right| left.cmp(right)).unwrap();
            for id in [5, 4, 3, 1, 2] {
                let StepResult::Row(row) = statement.step().unwrap() else {
                    panic!("expected row {id} for {encoding} {name}");
                };
                assert_eq!(row.get_i64(0), Some(id));
            }
            assert!(matches!(statement.step().unwrap(), StepResult::Done));
            statement.reset().unwrap();
            let rows = db.query(sql, &[]).unwrap().rows;
            assert_eq!(rows.iter().map(|row| row.get_i64(0)).collect::<Vec<_>>(),
                [5, 4, 3, 1, 2].map(Some));
        }
    }
}

#[test]
fn group65_unistr_quote_preserves_text_register_bytes_on_reset() {
    for (encoding, initial, quoted, escaped) in [
        ("UTF-8", "274127274227", "27F7BFBFBF27", "756E697374722827615C7530303061F7BFBFBF2729"),
        ("UTF-16le", "270041002700270042002700", "2700BFDBFFDF2700", "75006E0069007300740072002800270061005C0075003000300030006100BFDBFFDF27002900"),
        ("UTF-16be", "002700410027002700420027", "0027DBBFDFFF0027", "0075006E0069007300740072002800270061005C00750030003000300061DBBFDFFF00270029"),
    ] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!("PRAGMA encoding='{encoding}'; CREATE TABLE t(i);"))
            .unwrap();
        let sql = "SELECT hex(quote(unistr(?1))), hex(unistr_quote(unistr(?2)))";
        let mut statement = db.prepare(sql).unwrap();
        statement.bind_text(1, r"A\u0027B\u0000C").unwrap();
        statement.bind_text(2, r"A\u0027B\u0000C").unwrap();
        let StepResult::Row(first) = statement.step().unwrap() else {
            panic!("expected a row in {encoding}");
        };
        assert_eq!(first.get_str(0), Some(initial));
        assert_eq!(first.get_str(1), Some(initial));
        statement.reset().unwrap();
        statement.bind_text(1, r"\UFFFFFFFF").unwrap();
        statement.bind_text(2, r"a\u000A\UFFFFFFFF").unwrap();
        let StepResult::Row(reused) = statement.step().unwrap() else {
            panic!("expected a row after reset in {encoding}");
        };
        assert_eq!(reused.get_str(0), Some(quoted));
        assert_eq!(reused.get_str(1), Some(escaped));
        assert!(matches!(statement.step().unwrap(), StepResult::Done));
    }
}

#[test]
fn group65_char_preserves_text_register_bytes_after_reset() {
    for (encoding, first_hex, rebound_hex) in [
        ("UTF-8", "41C3BC", "EDA08042"),
        ("UTF-16le", "4100FC00", "FDFF4200"),
        ("UTF-16be", "004100FC", "FFFD0042"),
    ] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!("PRAGMA encoding='{encoding}'; CREATE TABLE t(i);"))
            .unwrap();
        let mut statement = db.prepare("SELECT hex(char(?1,?2)), length(char(?1,?2))").unwrap();
        statement.bind(1, 65i64).unwrap();
        statement.bind(2, 252.75f64).unwrap();
        let StepResult::Row(first) = statement.step().unwrap() else {
            panic!("expected a row in {encoding}");
        };
        assert_eq!(first.get_str(0), Some(first_hex));
        assert_eq!(first.get_i64(1), Some(2));
        statement.reset().unwrap();
        statement.bind(1, 55_296i64).unwrap();
        statement.bind(2, 66i64).unwrap();
        let StepResult::Row(reused) = statement.step().unwrap() else {
            panic!("expected a row after reset in {encoding}");
        };
        assert_eq!(reused.get_str(0), Some(rebound_hex));
        assert_eq!(reused.get_i64(1), Some(2));
        assert!(matches!(statement.step().unwrap(), StepResult::Done));
    }
}

#[test]
fn group65_substr_preserves_text_register_boundaries_after_reset() {
    for (encoding, first_hex, rebound_hex) in [
        ("UTF-8", "C3BC", "F7BFBFBF"),
        ("UTF-16le", "FC00", "BFDBFFDF"),
        ("UTF-16be", "00FC", "DBBFDFFF"),
    ] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!("PRAGMA encoding='{encoding}'; CREATE TABLE t(i);"))
            .unwrap();
        let sql = "SELECT hex(substr(unistr(?1),?2,1)), hex(substring(unistr(?1),?2,1))";
        let mut statement = db.prepare(sql).unwrap();
        statement.bind_text(1, r"A\u00FCB").unwrap();
        statement.bind(2, 2i64).unwrap();
        let StepResult::Row(first) = statement.step().unwrap() else {
            panic!("expected a row in {encoding}");
        };
        assert_eq!(first.get_str(0), Some(first_hex));
        assert_eq!(first.get_str(1), Some(first_hex));
        statement.reset().unwrap();
        statement.bind_text(1, r"a\UFFFFFFFFZ").unwrap();
        statement.bind(2, -2i64).unwrap();
        let StepResult::Row(reused) = statement.step().unwrap() else {
            panic!("expected a row after reset in {encoding}");
        };
        assert_eq!(reused.get_str(0), Some(rebound_hex));
        assert_eq!(reused.get_str(1), Some(rebound_hex));
        assert!(matches!(statement.step().unwrap(), StepResult::Done));
    }
}

#[test]
fn group65_replace_preserves_text_register_bytes_after_reset() {
    for (encoding, first_hex, replaced, unchanged) in [
        ("UTF-8", "414142", "41F7BFBFBF5A", "61F7BFBFBF5A"),
        ("UTF-16le", "410041004200", "4100BFDBFFDF5A00", "6100BFDBFFDF5A00"),
        ("UTF-16be", "004100410042", "0041DBBFDFFF005A", "0061DBBFDFFF005A"),
    ] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!("PRAGMA encoding='{encoding}'; CREATE TABLE t(i);"))
            .unwrap();
        let sql = "SELECT hex(replace(unistr(?1),?2,'A')), hex(replace(unistr(?1),'',NULL))";
        let mut statement = db.prepare(sql).unwrap();
        statement.bind_text(1, r"A\u00FCB").unwrap();
        statement.bind_text(2, "ü").unwrap();
        let StepResult::Row(first) = statement.step().unwrap() else {
            panic!("expected a row in {encoding}");
        };
        assert_eq!(first.get_str(0), Some(first_hex));
        statement.reset().unwrap();
        statement.bind_text(1, r"a\UFFFFFFFFZ").unwrap();
        statement.bind_text(2, "a").unwrap();
        let StepResult::Row(reused) = statement.step().unwrap() else {
            panic!("expected a row after reset in {encoding}");
        };
        assert_eq!(reused.get_str(0), Some(replaced));
        assert_eq!(reused.get_str(1), Some(unchanged));
        assert!(matches!(statement.step().unwrap(), StepResult::Done));
    }
}

#[test]
fn group65_text_register_write_keeps_bytes_and_foreign_keys_after_reset() {
    let path = std::env::temp_dir().join(format!("sqliters-text-register-{}.db", std::process::id()));
    let db = Connection::open(&path).unwrap();
    db.execute_batch(
        "PRAGMA encoding='UTF-16be'; PRAGMA foreign_keys=ON;
         CREATE TABLE parent(id INTEGER PRIMARY KEY);
         CREATE TABLE child(id INTEGER PRIMARY KEY, p INTEGER REFERENCES parent(id), memo TEXT);
         INSERT INTO parent VALUES(1);",
    ).unwrap();

    let sql = "INSERT INTO child VALUES(?1,1,replace(unistr(?2),'a','A'))";
    let mut statement = db.prepare_v1(sql).unwrap();
    statement.bind(1, 10_i64).unwrap();
    statement.bind_text(2, r"a\u00FCZ").unwrap();
    assert!(matches!(statement.step().unwrap(), StepResult::Done));
    statement.reset().unwrap();
    statement.bind(1, 11_i64).unwrap();
    statement.bind_text(2, r"a\UFFFFFFFFZ").unwrap();
    assert!(matches!(statement.step().unwrap(), StepResult::Done));
    statement.finalize().unwrap();

    assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
    drop(db);
    let reopened = Command::new(c_p2a_helper())
        .arg(&path)
        .arg("SELECT id,p,hex(memo) FROM child ORDER BY id; PRAGMA integrity_check;")
        .output()
        .unwrap();
    let _ = fs::remove_file(&path);
    assert!(reopened.status.success(), "{}", String::from_utf8_lossy(&reopened.stderr));
    assert_eq!(String::from_utf8(reopened.stdout).unwrap(), "10|1|004100FC005A\n11|1|0041DBBFDFFF005A\nok\n");
}

#[test]
fn group65_text_register_write_respects_registered_comparison() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(
        "PRAGMA encoding='UTF-16be';
         CREATE TABLE items(id INTEGER PRIMARY KEY, tag TEXT, memo TEXT);
         INSERT INTO items VALUES(1,'Alpha','first'),(2,'alpha','second');",
    ).unwrap();
    db.register_collation("NOCASE", |left, right| left.cmp(right)).unwrap();
    let statement = db.prepare(r"UPDATE items SET memo=unistr('\u0058') WHERE tag='alpha' COLLATE NOCASE")
        .unwrap();
    assert!(statement.c_program_for_testing().is_none());
}

#[test]
fn group65_text_register_write_honors_mutation_trace_enabled_after_prepare() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(
        "PRAGMA encoding='UTF-16le';
         CREATE TABLE items(id INTEGER PRIMARY KEY, memo TEXT);
         INSERT INTO items VALUES(1,'first');",
    ).unwrap();
    let mut stmt = db.prepare(r"UPDATE items SET memo=unistr('\u0058') WHERE id=1").unwrap();
    db.set_mutation_trace_enabled(true).unwrap();
    assert!(matches!(stmt.step().unwrap(), StepResult::Done));
    assert_eq!(db.take_mutation_trace().unwrap().len(), 1);
}

#[test]
fn group64_limit_sort_uses_registered_nocase_and_rtrim_slots_on_reset() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        for mode in ["FILE", "DEFAULT", "MEMORY"] {
            let db = Connection::open_in_memory().unwrap();
            db.execute_batch(&format!(
                "PRAGMA encoding='{encoding}'; PRAGMA temp_store={mode}; PRAGMA threads=0;
                 CREATE TABLE items(id INTEGER PRIMARY KEY, v TEXT);
                 INSERT INTO items VALUES (1,'A'),(2,'a'),(3,'B'),(4,'b'),(5,NULL),(6,'A ');"
            )).unwrap();
            for collation in ["NOCASE", "RTRIM"] {
                let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
                let seen = Arc::clone(&calls);
                db.register_collation(collation, move |left, right| {
                    seen.lock().unwrap().push((left.to_owned(), right.to_owned()));
                    right.cmp(left)
                }).unwrap();
                let sql = format!(
                    "SELECT id FROM items ORDER BY v COLLATE {collation} NULLS LAST,id LIMIT ?1 OFFSET ?2"
                );
                let mut stmt = db.prepare(&sql).unwrap();
                stmt.bind(1, 3i64).unwrap().bind(2, 1i64).unwrap();
                assert!(calls.lock().unwrap().is_empty());
                let StepResult::Row(first) = stmt.step().unwrap() else { panic!("missing first row"); };
                assert_eq!(first.get_i64(0), Some(2));
                assert!(stmt.machine_stmt_status(4, false) > 0, "{encoding}/{mode}/{collation}");
                let expected = [
                    ("A", "a"), ("a", "B"), ("A", "B"), ("B", "b"),
                    ("a", "b"), ("A", "A "), ("a", "A "), ("B", "A "),
                ].map(|(left, right)| (left.to_owned(), right.to_owned()));
                assert_eq!(std::mem::take(&mut *calls.lock().unwrap()), expected);
                stmt.reset().unwrap();

                stmt.bind(1, 2i64).unwrap().bind(2, 0i64).unwrap();
                for id in [4, 2] {
                    let StepResult::Row(row) = stmt.step().unwrap() else { panic!("missing row {id}"); };
                    assert_eq!(row.get_i64(0), Some(id));
                }
                assert!(matches!(stmt.step().unwrap(), StepResult::Done));
                let expected = [
                    ("A", "a"), ("A", "B"), ("a", "B"), ("B", "b"),
                    ("a", "b"), ("a", "b"), ("a", "A "),
                ].map(|(left, right)| (left.to_owned(), right.to_owned()));
                assert_eq!(std::mem::take(&mut *calls.lock().unwrap()), expected);
                stmt.reset().unwrap();
            }
        }
    }
}

#[test]
fn group65_concat_register_keeps_separators_and_text_bytes_after_reset() {
    for (encoding, ordinary, combined, separated) in [
        ("UTF-8", "412D5A", "41F7BFBFBF5A", "41F7BFBFBF2D5A"),
        ("UTF-16le", "41002D005A00", "4100BFDBFFDF5A00", "4100BFDBFFDF2D005A00"),
        ("UTF-16be", "0041002D005A", "0041DBBFDFFF005A", "0041DBBFDFFF002D005A"),
    ] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!("PRAGMA encoding='{encoding}';")).unwrap();
        let sql = "SELECT hex(concat(unistr(?1),NULL,'Z')), hex(concat_ws('-',unistr(?1),NULL,'Z'))";
        let mut statement = db.prepare(sql).unwrap();
        statement.bind_text(1, "A").unwrap();
        let StepResult::Row(first) = statement.step().unwrap() else {
            panic!("expected a row in {encoding}");
        };
        assert_eq!(first.get_str(1), Some(ordinary));
        statement.reset().unwrap();
        statement.bind_text(1, r"A\UFFFFFFFF").unwrap();
        let StepResult::Row(reused) = statement.step().unwrap() else {
            panic!("expected a row after reset in {encoding}");
        };
        assert_eq!(reused.get_str(0), Some(combined));
        assert_eq!(reused.get_str(1), Some(separated));
        assert!(matches!(statement.step().unwrap(), StepResult::Done));
    }
}

#[test]
fn group65_table_text_observers_keep_bytes_after_rebind() {
    for (encoding, initial_hex, stored_hex, bytes, first_scalar) in [
        ("UTF-8", "47C3A4737465", "F7BFBFBF5A", 5, 2_097_151),
        ("UTF-16le", "4700E400730074006500", "BFDBFFDF5A00", 6, 1_048_575),
        ("UTF-16be", "004700E4007300740065", "DBBFDFFF005A", 6, 1_048_575),
    ] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA encoding='{encoding}'; PRAGMA foreign_keys=ON;
             CREATE TABLE parent(id INTEGER PRIMARY KEY);
             CREATE TABLE child(id INTEGER PRIMARY KEY, p INTEGER REFERENCES parent(id), memo TEXT);
             INSERT INTO parent VALUES(1);
             INSERT INTO child VALUES(10,1,'Gäste'),(11,1,unistr('\\UFFFFFFFFZ'));",
        )).unwrap();
        let sql = "SELECT hex(memo),length(memo),octet_length(memo),unicode(memo) FROM child WHERE id=?1";
        let mut prepared = db.prepare(sql).unwrap();
        prepared.bind(1, 10_i64).unwrap();
        let StepResult::Row(first) = prepared.step().unwrap() else {
            panic!("expected an initial row for {encoding}");
        };
        assert_eq!(first.get_str(0), Some(initial_hex));
        prepared.reset().unwrap();
        prepared.bind(1, 11_i64).unwrap();
        let StepResult::Row(raw) = prepared.step().unwrap() else {
            panic!("expected a rebound row for {encoding}");
        };
        assert_eq!(raw.get_str(0), Some(stored_hex));
        assert_eq!(raw.get_i64(1), Some(2));
        assert_eq!(raw.get_i64(2), Some(bytes));
        assert_eq!(raw.get_i64(3), Some(first_scalar));
        assert!(matches!(prepared.step().unwrap(), StepResult::Done));
        assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
    }
}

#[test]
fn group64_plain_update_uses_explicit_registered_builtin_collation() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        for name in ["NOCASE", "RTRIM"] {
            for (predicate, bound) in [
                (format!("tag COLLATE {name}=?2"), true),
                (format!("tag='alpha' COLLATE {name}"), false),
                (format!("?2 COLLATE {name}=tag"), true),
                (format!("'alpha'=tag COLLATE {name}"), false),
            ] {
                let db = Connection::open_in_memory().unwrap();
                db.execute_batch(&format!(
                    "PRAGMA encoding='{encoding}';
                     PRAGMA foreign_keys=ON;
                     CREATE TABLE parent(id INTEGER PRIMARY KEY);
                     CREATE TABLE child(id INTEGER PRIMARY KEY, p INTEGER REFERENCES parent, tag TEXT, memo TEXT);
                     INSERT INTO parent VALUES(1);
                     INSERT INTO child VALUES(1,1,'alpha','orig'),(2,1,'ALPHA','orig'),(3,1,'alpha ','orig');"
                )).unwrap();
                let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
                let observed = Arc::clone(&calls);
                db.register_collation(name, move |left, right| {
                    observed.lock().unwrap().push((left.to_owned(), right.to_owned()));
                    left.cmp(right)
                }).unwrap();
                let expected_calls = |argument: &str| {
                    ["alpha", "ALPHA", "alpha "].map(|tag| (tag.to_owned(), argument.to_owned()))
                };

                let mut statement = db.prepare(&format!(
                    "UPDATE child SET memo=unistr(?1) WHERE {predicate}"
                )).unwrap();
                statement.bind_text(1, "first").unwrap();
                if bound {
                    statement.bind_text(2, "alpha").unwrap();
                }
                assert!(matches!(statement.step().unwrap(), StepResult::Done));
                assert_eq!(db.changes(), 1);
                assert_eq!(*calls.lock().unwrap(), expected_calls("alpha"));

                statement.reset().unwrap();
                assert_eq!(*calls.lock().unwrap(), expected_calls("alpha"));
                calls.lock().unwrap().clear();
                let second_key = match (bound, name) {
                    (false, _) => "alpha",
                    (true, "NOCASE") => "ALPHA",
                    (true, _) => "alpha ",
                };
                statement.bind_text(1, "second").unwrap();
                if bound {
                    statement.bind_text(2, second_key).unwrap();
                }
                assert!(matches!(statement.step().unwrap(), StepResult::Done));
                assert_eq!(db.changes(), 1);
                assert_eq!(*calls.lock().unwrap(), expected_calls(second_key));
                statement.finalize().unwrap();

                let values = db.query("SELECT memo FROM child ORDER BY id", &[]).unwrap();
                let values: Vec<_> = values.rows.iter().map(|row| row.get_str(0).unwrap()).collect();
                assert_eq!(values, match (bound, name) {
                    (false, _) => ["second", "orig", "orig"],
                    (true, "NOCASE") => ["first", "second", "orig"],
                    (true, _) => ["first", "orig", "second"],
                });
                assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
            }
        }
    }
}

#[test]
fn group65_trim_and_case_preserve_text_register_bytes_after_reset() {
    for (encoding, ordinary, lower, upper) in [
        ("UTF-8", "6162", "61F7BFBFBF7A", "C3BC41F7BFBFBF5AC3BC"),
        ("UTF-16le", "61006200", "6100BFDBFFDF7A00", "FC004100BFDBFFDF5A00FC00"),
        ("UTF-16be", "00610062", "0061DBBFDFFF007A", "00FC0041DBBFDFFF005A00FC"),
    ] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!("PRAGMA encoding='{encoding}';")).unwrap();
        let sql = "SELECT hex(lower(trim(unistr(?1),?2))), hex(upper(rtrim(unistr(?1))))";
        let mut statement = db.prepare(sql).unwrap();
        statement.bind_text(1, r"\u00FCAB\u00FC").unwrap();
        statement.bind_text(2, "ü").unwrap();
        let StepResult::Row(first) = statement.step().unwrap() else {
            panic!("expected a row in {encoding}");
        };
        assert_eq!(first.get_str(0), Some(ordinary));
        statement.reset().unwrap();
        statement.bind_text(1, r"\u00FCA\UFFFFFFFFZ\u00FC").unwrap();
        let StepResult::Row(reused) = statement.step().unwrap() else {
            panic!("expected a row after reset in {encoding}");
        };
        assert_eq!(reused.get_str(0), Some(lower));
        assert_eq!(reused.get_str(1), Some(upper));
        assert!(matches!(statement.step().unwrap(), StepResult::Done));
    }
}

#[test]
fn group65_application_header_writes_expire_but_header_reads_reuse() {
    for name in ["user_version", "application_id"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("PRAGMA foreign_keys=ON; CREATE TABLE t(i INTEGER PRIMARY KEY);").unwrap();
        let set = format!("PRAGMA main.{name}=65");
        let read = format!("PRAGMA main.{name}");
        let value = || db.query(&read, &[]).unwrap().rows[0].get_i64(0).unwrap();

        db.execute_batch("BEGIN IMMEDIATE").unwrap();
        let mut legacy = db.prepare_v1(&set).unwrap();
        legacy.reset().unwrap();
        assert!(matches!(legacy.step().unwrap(), StepResult::Done));
        legacy.reset().unwrap();
        assert_eq!(value(), 65);
        db.execute_batch("ROLLBACK; BEGIN IMMEDIATE").unwrap();
        assert_eq!(value(), 0);
        let expired = legacy.step().unwrap_err();
        assert_eq!((expired.code, expired.c_offset()), (ErrorCode::Error, -1));
        assert!(legacy.c_v1_expired_before_run());
        let reset = legacy.reset().unwrap_err();
        assert_eq!(
            (reset.code, reset.message.as_str(), reset.c_offset()),
            (ErrorCode::Schema, expired.message.as_str(), -1),
        );
        assert_eq!(value(), 0);
        assert_eq!(legacy.step().unwrap_err().code, ErrorCode::Error);
        assert_eq!(legacy.finalize().unwrap_err().code, ErrorCode::Schema);
        db.execute_batch("ROLLBACK").unwrap();

        let mut current = db.prepare(&set).unwrap();
        assert!(matches!(current.step().unwrap(), StepResult::Done));
        current.reset().unwrap();
        assert_eq!(current.c_reprepare_status().0, 0);
        assert!(matches!(current.step().unwrap(), StepResult::Done));
        assert_eq!(current.c_reprepare_status().0, 1);
        current.finalize().unwrap();

        let mut reader = db.prepare_v1(&read).unwrap();
        for _ in 0..2 {
            let StepResult::Row(row) = reader.step().unwrap() else { panic!("expected header value") };
            assert_eq!(row.get_i64(0), Some(65));
            reader.reset().unwrap();
        }
        reader.finalize().unwrap();
    }
}

#[test]
fn group65_length_limit_is_applied_to_trim_after_prepare_and_reset() {
    let db = Connection::open_in_memory().unwrap();
    let other = Connection::open_in_memory().unwrap();
    let sql = "SELECT hex(trim(unistr('cab'), 'acdefg'))";
    let mut stmt = db.prepare(sql).unwrap();
    let initial_limit = db.set_length_limit(64);
    assert_eq!(db.set_length_limit(-1), 64);
    let message = stmt.step().unwrap_err();
    assert_eq!(message.code, sqliters::ErrorCode::TooBig);
    assert_eq!(message.message, "string or blob too big");
    assert_eq!(stmt.reset().unwrap_err().code, sqliters::ErrorCode::TooBig);

    let separate = other.query(sql, &[]).unwrap();
    assert_eq!(separate.rows[0].values(), &[Value::Text("62".to_owned())]);

    assert_eq!(db.set_length_limit(initial_limit), 64);
    let StepResult::Row(row) = stmt.step().unwrap() else {
        panic!("expected trim result after raising the limit");
    };
    assert_eq!(row.values(), &[Value::Text("62".to_owned())]);
}

#[test]
fn group64_small_direct_file_sort_keeps_registered_collation_on_caller() {
    let sort = sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_SORT;
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        for mode in ["FILE", "DEFAULT"] {
            let db = Connection::open_in_memory().unwrap();
            db.execute_batch(&format!(
                "PRAGMA encoding='{encoding}'; PRAGMA temp_store={mode}; PRAGMA foreign_keys=ON;
                 CREATE TABLE parents(id INTEGER PRIMARY KEY);
                 INSERT INTO parents VALUES(1);
                 CREATE TABLE items(id INTEGER PRIMARY KEY, v TEXT, p INTEGER REFERENCES parents(id));
                 INSERT INTO items VALUES (1,'A',1),(2,'a',1),(3,'B',1),(4,'b',1),(5,NULL,1),(6,'A ',1);"
            )).unwrap();
            for workers in [1, 2] {
                db.execute_batch(&format!("PRAGMA threads={workers}")).unwrap();
                for collation in ["NOCASE", "RTRIM"] {
                    let calls = Arc::new(AtomicUsize::new(0));
                    let observed = Arc::clone(&calls);
                    let caller = std::thread::current().id();
                    db.register_collation(collation, move |left, right| {
                        assert_eq!(std::thread::current().id(), caller);
                        observed.fetch_add(1, AtomicOrdering::Relaxed);
                        right.cmp(left)
                    }).unwrap();
                    let sql = format!(
                        "SELECT id FROM items ORDER BY v COLLATE {collation} NULLS LAST,id DESC"
                    );
                    let mut statement = db.prepare(&sql).unwrap();
                    assert_eq!(calls.load(AtomicOrdering::Relaxed), 0);
                    assert_eq!(statement.machine_stmt_status(sort, false), 0);
                    let StepResult::Row(first) = statement.step().unwrap() else { panic!("missing row"); };
                    assert_eq!(first.get_i64(0), Some(4));
                    assert_eq!(calls.load(AtomicOrdering::Relaxed), 8);
                    assert_eq!(statement.machine_stmt_status(sort, false), 1);
                    statement.reset().unwrap();
                    assert_eq!(statement.machine_stmt_status(sort, false), 1);
                    for id in [4, 2, 3, 6, 1, 5] {
                        let StepResult::Row(row) = statement.step().unwrap() else { panic!("missing row {id}"); };
                        assert_eq!(row.get_i64(0), Some(id));
                    }
                    assert!(matches!(statement.step().unwrap(), StepResult::Done));
                    assert_eq!(calls.load(AtomicOrdering::Relaxed), 16);
                    assert_eq!(statement.machine_stmt_status(sort, false), 2);
                }
            }
            assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
        }
    }
}

#[test]
fn group65_readonly_application_header_setters_expire_on_write_rejection() {
    let path = std::env::temp_dir().join(format!("sqliters-readonly-header-{}.db", std::process::id()));
    let db = Connection::open(&path).unwrap();
    db.execute_batch(
        "PRAGMA foreign_keys=ON;
         CREATE TABLE parent(id INTEGER PRIMARY KEY);
         CREATE TABLE child(id INTEGER PRIMARY KEY, p INTEGER REFERENCES parent);
         INSERT INTO parent VALUES(1);
         INSERT INTO child VALUES(1,1);
         PRAGMA user_version=7;
         PRAGMA application_id=23;",
    ).unwrap();
    db.try_close().unwrap();
    let seed = fs::read(&path).unwrap();

    let db = Connection::open_with_flags(&path, sqliters::vfs::OpenFlags::READONLY).unwrap();
    db.execute_batch("PRAGMA foreign_keys=ON").unwrap();
    for name in ["user_version", "application_id"] {
        let sql = format!("PRAGMA main.{name}=65");
        let mut legacy = db.prepare_v1(&sql).unwrap();
        let step = legacy.step().unwrap_err();
        assert_eq!((step.code, step.message.as_str()), (ErrorCode::Error, "SQL logic error"));
        assert!(!legacy.c_v1_expired_before_run());
        let reset = legacy.reset().unwrap_err();
        assert_eq!((reset.code, reset.message.as_str()), (ErrorCode::ReadOnly, "attempt to write a readonly database"));
        let expired = legacy.step().unwrap_err();
        assert_eq!((expired.code, expired.message.as_str()), (ErrorCode::Error, reset.message.as_str()));
        assert!(legacy.c_v1_expired_before_run());
        let finalized = legacy.finalize().unwrap_err();
        assert_eq!((finalized.code, finalized.message.as_str()), (ErrorCode::Schema, reset.message.as_str()));

        let mut current = db.prepare(&sql).unwrap();
        for reprepares in [0, 1] {
            assert_eq!(current.step().unwrap_err().code, ErrorCode::ReadOnly);
            assert_eq!(current.c_reprepare_status().0, reprepares);
            assert_eq!(current.reset().unwrap_err().code, ErrorCode::ReadOnly);
        }
        current.finalize().unwrap();
    }
    assert_eq!(db.query("PRAGMA user_version", &[]).unwrap().rows[0].get_i64(0), Some(7));
    assert_eq!(db.query("PRAGMA application_id", &[]).unwrap().rows[0].get_i64(0), Some(23));
    assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
    assert_eq!(db.query("PRAGMA integrity_check", &[]).unwrap().rows[0].get_str(0), Some("ok"));
    db.try_close().unwrap();
    assert_eq!(fs::read(&path).unwrap(), seed);
    fs::remove_file(path).unwrap();
}

#[test]
fn group65_low_length_limit_rejects_bind_and_clears_old_value() {
    let db = Connection::open_in_memory().unwrap();
    let mut stmt = db.prepare("SELECT typeof(?1), length(?1)").unwrap();
    let limit = db.set_length_limit(64);
    let text = "a".repeat(65);
    let blob = vec![b'a'; 65];

    stmt.bind_text(1, &text[..64]).unwrap();
    let err = stmt.bind_text(1, &text).unwrap_err();
    assert_eq!(err.code, ErrorCode::TooBig);
    assert_eq!(err.message, "string or blob too big");
    let StepResult::Row(row) = stmt.step().unwrap() else {
        panic!("expected a row with the cleared binding");
    };
    assert_eq!(row.values(), &[Value::Text("null".to_owned()), Value::Null]);
    stmt.reset().unwrap();

    stmt.bind(1, Value::Blob(blob[..64].to_vec())).unwrap();
    let err = stmt.bind(1, Value::Blob(blob.clone())).unwrap_err();
    assert_eq!(err.code, ErrorCode::TooBig);
    let StepResult::Row(row) = stmt.step().unwrap() else {
        panic!("expected a row with the cleared binding");
    };
    assert_eq!(row.values(), &[Value::Text("null".to_owned()), Value::Null]);
    stmt.reset().unwrap();

    db.set_length_limit(limit);
    stmt.bind(1, Value::Blob(blob)).unwrap();
    let StepResult::Row(row) = stmt.step().unwrap() else {
        panic!("expected blob after restoring the length limit");
    };
    assert_eq!(row.values(), &[Value::Text("blob".to_owned()), Value::Integer(65)]);
}

#[test]
fn group65_bound_text_length_is_checked_in_database_encoding() {
    for encoding in ["UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!("PRAGMA encoding='{encoding}'; CREATE TABLE marker(id);"))
            .unwrap();
        let mut stmt = db.prepare("SELECT length(?1), octet_length(?1)").unwrap();
        db.set_length_limit(64);
        stmt.bind_text(1, &"a".repeat(64)).unwrap();
        assert_eq!(stmt.step().unwrap_err().code, ErrorCode::TooBig);
        assert_eq!(stmt.reset().unwrap_err().code, ErrorCode::TooBig);

        stmt.bind(1, Value::Blob(vec![b'a'; 64])).unwrap();
        let StepResult::Row(row) = stmt.step().unwrap() else {
            panic!("expected blob within the length limit");
        };
        assert_eq!(row.values(), &[Value::Integer(64), Value::Integer(64)]);
    }
}

#[test]
fn group65_low_length_limit_reaches_point_reads_and_single_inserts() {
    for (legacy, step_code) in [(false, ErrorCode::TooBig), (true, ErrorCode::Error)] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "PRAGMA foreign_keys=ON;
             CREATE TABLE parent(id INTEGER PRIMARY KEY);
             CREATE TABLE child(id INTEGER PRIMARY KEY, p REFERENCES parent, label TEXT);
             INSERT INTO parent VALUES(1);
             INSERT INTO child VALUES(1,1,'first');",
        )
        .unwrap();

        for sql in [
            "SELECT id FROM child WHERE id=?1",
            "INSERT INTO child(p,label) VALUES(1,?1)",
            "SELECT length(?1)",
        ] {
            let mut stmt = if legacy { db.prepare_v1(sql) } else { db.prepare(sql) }.unwrap();
            stmt.bind_text(1, &"a".repeat(65)).unwrap();
            let previous = db.set_length_limit(64);
            assert_eq!(stmt.step().expect_err(sql).code, step_code, "{sql}");
            assert_eq!(stmt.reset().unwrap_err().code, ErrorCode::TooBig, "{sql}");
            db.set_length_limit(previous);
        }
        assert_eq!(
            db.query("SELECT count(*) FROM child", &[]).unwrap().rows[0].get_i64(0),
            Some(1),
        );
        assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
    }
}

#[test]
fn group65_low_length_limit_named_and_bulk_bind_keep_error_offset() {
    let db = Connection::open_in_memory().unwrap();
    let mut stmt = db.prepare("SELECT typeof(:payload)").unwrap();
    let value = Value::Text("a".repeat(65));
    db.set_length_limit(64);
    for bulk in [false, true] {
        let invalid = db.prepare("SELECT FROM t").unwrap_err();
        assert_eq!(invalid.c_offset(), 7);
        let error = if bulk {
            stmt.bind_all(std::slice::from_ref(&value)).unwrap_err()
        } else {
            stmt.bind_named(":payload", value.clone()).unwrap_err()
        };
        assert_eq!((error.code, error.c_offset()), (ErrorCode::TooBig, 7));
        let StepResult::Row(row) = stmt.step().unwrap() else {
            panic!("expected cleared binding");
        };
        assert_eq!(row.values(), &[Value::Text("null".to_owned())]);
        stmt.reset().unwrap();
    }
}

#[test]
fn group65_bound_byte_observers_keep_each_slots_encoding_across_reset() {
    for (encoding, utf16_hex) in [
        ("UTF-16le", "41005A00FC002B7334D81EDD"),
        ("UTF-16be", "0041005A00FC732BD834DD1E"),
    ] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("PRAGMA foreign_keys=ON").unwrap();
        let sql = "SELECT octet_length(?1),hex(:shown)";
        let mut stmt = db.prepare(sql).unwrap();
        let long = "a".repeat(64);
        let shown = "AZü猫𝄞";
        stmt.bind_text(1, &long).unwrap();
        stmt.bind_named(":shown", Value::Text(shown.to_owned())).unwrap();
        db.prepare(&format!("PRAGMA encoding='{encoding}'")).unwrap().finalize().unwrap();
        db.execute_batch(
            "CREATE TABLE parent(id INTEGER PRIMARY KEY);
             CREATE TABLE child(id INTEGER PRIMARY KEY,p INTEGER REFERENCES parent);
             INSERT INTO parent VALUES(1); INSERT INTO child VALUES(1,1);",
        ).unwrap();
        db.set_length_limit(64);

        let read = |stmt: &mut sqliters::Statement| {
            let StepResult::Row(row) = stmt.step().unwrap() else { panic!("expected bound byte observer row") };
            stmt.reset().unwrap();
            row.into_values()
        };
        let original = [Value::Integer(64), Value::Text("415AC3BCE78CABF09D849E".to_owned())];
        assert_eq!(read(&mut stmt), original);
        assert_eq!(read(&mut stmt), original);
        assert_eq!(stmt.c_reprepare_status().0, 1);

        stmt.bind_named(":shown", Value::Text(shown.to_owned())).unwrap();
        assert_eq!(read(&mut stmt), [Value::Integer(64), Value::Text(utf16_hex.to_owned())]);
        stmt.bind(1, Value::Text(long.clone())).unwrap();
        assert_eq!(stmt.step().unwrap_err().code, ErrorCode::TooBig);
        assert_eq!(stmt.reset().unwrap_err().code, ErrorCode::TooBig);
        stmt.clear_bindings().unwrap();
        assert_eq!(read(&mut stmt), [Value::Null, Value::Text(String::new())]);

        db.set_length_limit(1_000_000_000);
        let rebound = [Value::Text(long), Value::Text(shown.to_owned())];
        stmt.bind_all(&rebound).unwrap();
        assert_eq!(read(&mut stmt), [Value::Integer(128), Value::Text(utf16_hex.to_owned())]);
        stmt.finalize().unwrap();
        assert_eq!(db.query(sql, &rebound).unwrap().rows[0].values(),
            &[Value::Integer(128), Value::Text(utf16_hex.to_owned())]);
        assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
    }
}

#[test]
fn group65_foreign_key_actions_use_child_text_affinity_for_old_parent_parameters() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        for (event, action, expected) in [
            ("DELETE", "CASCADE", None),
            ("UPDATE", "CASCADE", Some((Some("East"), Some("8")))),
            ("DELETE", "SET NULL", Some((None, None))),
            ("UPDATE", "SET NULL", Some((None, None))),
            ("DELETE", "SET DEFAULT", Some((Some("South"), Some("9")))),
            ("UPDATE", "SET DEFAULT", Some((Some("South"), Some("9")))),
        ] {
            let db = Connection::open_in_memory().unwrap();
            db.execute_batch(&format!(
                "PRAGMA encoding='{encoding}';
                 PRAGMA foreign_keys=ON;
                 CREATE TABLE parent(a TEXT COLLATE NOCASE,b INTEGER,
                     PRIMARY KEY(a,b)) WITHOUT ROWID;
                 CREATE TABLE child(id INTEGER PRIMARY KEY,
                     a TEXT DEFAULT 'South',b TEXT DEFAULT '9',
                     FOREIGN KEY(a,b) REFERENCES parent(a,b) ON {event} {action});
                 INSERT INTO parent VALUES('North',7),('South',9);
                 INSERT INTO child VALUES(1,'north','007'),(2,'NORTH','7'),(3,'south','9');",
            ))
            .unwrap();
            let statement = if event == "DELETE" {
                "DELETE FROM parent WHERE a='north' AND b=7"
            } else {
                "UPDATE parent SET a='East',b=8 WHERE a='north' AND b=7"
            };
            let error = db.execute(statement).expect_err(action);
            assert_eq!(error.extended_code, sqliters::types::extended::SQLITE_CONSTRAINT_FOREIGNKEY);
            let rows = db.query("SELECT a,b FROM child ORDER BY id", &[]).unwrap();
            assert_eq!(rows.rows[0].values(), &[Value::Text("north".into()), Value::Text("007".into())]);
            assert_eq!(rows.rows[1].values(), &[Value::Text("NORTH".into()), Value::Text("7".into())]);
            assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());

            db.execute("UPDATE child SET b='7' WHERE id=1").unwrap();
            db.execute(statement).unwrap();
            let rows = db.query("SELECT a,b FROM child WHERE id=1", &[]).unwrap();
            if let Some((a, b)) = expected {
                let value = |text: Option<&str>| text.map_or(Value::Null, |s| Value::Text(s.into()));
                assert_eq!(rows.rows[0].values(), &[value(a), value(b)]);
            } else {
                assert!(rows.rows.is_empty());
            }
            assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
        }
    }
}

#[test]
fn group64_registered_builtin_file_sort_calls_comparator_on_worker() {
    for (encoding, width) in [("UTF-8", 3100), ("UTF-16le", 1550), ("UTF-16be", 1550)] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA page_size=512; PRAGMA encoding='{encoding}'; PRAGMA temp_store=FILE;
             PRAGMA cache_size=1; PRAGMA foreign_keys=ON;
             CREATE TABLE parents(id INTEGER PRIMARY KEY);
             INSERT INTO parents VALUES(1),(2);
             CREATE TABLE items(id INTEGER PRIMARY KEY,v TEXT,p INTEGER REFERENCES parents(id));
             WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<52)
             INSERT INTO items SELECT x,printf('%02d',x%9)||substr(hex(zeroblob(1600)),1,{width}-2),1+x%2 FROM n;"
        )).unwrap();
        let mut expected: Vec<i64> = (1..=52).collect();
        expected.sort_by_key(|id| std::cmp::Reverse((id % 9, *id)));
        for workers in [1, 2, 3, 8] {
            db.execute_batch(&format!("PRAGMA threads={workers}")).unwrap();
            for name in ["NOCASE", "RTRIM"] {
                let worker_calls = Arc::new(AtomicUsize::new(0));
                let observed = Arc::clone(&worker_calls);
                let caller = std::thread::current().id();
                db.register_collation(name, move |left, right| {
                    if std::thread::current().id() != caller {
                        observed.fetch_add(1, AtomicOrdering::Relaxed);
                    }
                    right.cmp(left)
                }).unwrap();
                let sql = format!("SELECT id FROM items ORDER BY v COLLATE {name} NULLS LAST,id DESC");
                let mut statement = db.prepare(&sql).unwrap();
                let StepResult::Row(first) = statement.step().unwrap() else { panic!("missing first row"); };
                assert_eq!(first.get_i64(0), Some(expected[0]));
                assert!(worker_calls.load(AtomicOrdering::Relaxed) > 0, "{encoding}/{workers}/{name}");
                statement.reset().unwrap();
                for &id in &expected {
                    let StepResult::Row(row) = statement.step().unwrap() else { panic!("missing row {id}"); };
                    assert_eq!(row.get_i64(0), Some(id));
                }
                assert!(matches!(statement.step().unwrap(), StepResult::Done));
                assert_eq!(statement.machine_stmt_status(sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_SORT, false), 2);
            }
        }
        assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
        assert_eq!(db.query("PRAGMA integrity_check", &[]).unwrap().rows[0].get_str(0), Some("ok"));
    }
}

#[test]
fn group64_registered_builtin_worker_sort_preserves_tied_key_groups() {
    for (encoding, width) in [("UTF-8", 3100), ("UTF-16le", 1550), ("UTF-16be", 1550)] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA page_size=512; PRAGMA encoding='{encoding}'; PRAGMA cache_size=1;
             PRAGMA foreign_keys=ON;
             CREATE TABLE parents(id INTEGER PRIMARY KEY);
             INSERT INTO parents VALUES(1),(2);
             CREATE TABLE items(id INTEGER PRIMARY KEY,v TEXT,p INTEGER REFERENCES parents(id));
             WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<52)
             INSERT INTO items SELECT x,printf('%02d',x%9)||substr(hex(zeroblob(1600)),1,{width}-2),1+x%2 FROM n;"
        )).unwrap();
        for store in ["FILE", "DEFAULT"] {
            db.execute_batch(&format!("PRAGMA temp_store={store}")).unwrap();
            for workers in [1, 2, 3, 8] {
                db.execute_batch(&format!("PRAGMA threads={workers}")).unwrap();
                for name in ["NOCASE", "RTRIM"] {
                    let worker_calls = Arc::new(AtomicUsize::new(0));
                    let observed = Arc::clone(&worker_calls);
                    let caller = std::thread::current().id();
                    db.register_collation(name, move |left, right| {
                        if std::thread::current().id() != caller {
                            observed.fetch_add(1, AtomicOrdering::Relaxed);
                        }
                        right.cmp(left)
                    }).unwrap();
                    let query = format!("SELECT id FROM items ORDER BY v COLLATE {name} NULLS LAST");
                    let mut statement = db.prepare(&query).unwrap();
                    let StepResult::Row(first) = statement.step().unwrap() else { panic!("missing first key group"); };
                    assert_eq!(first.get_i64(0).unwrap() % 9, 8);
                    assert!(worker_calls.load(AtomicOrdering::Relaxed) > 0);
                    statement.reset().unwrap();
                    let mut seen = [false; 52];
                    let mut previous_group = 9;
                    while let StepResult::Row(row) = statement.step().unwrap() {
                        let rowid = row.get_i64(0).unwrap();
                        let group = rowid % 9;
                        assert!(group <= previous_group);
                        previous_group = group;
                        let index = (rowid - 1) as usize;
                        assert!(!std::mem::replace(&mut seen[index], true));
                    }
                    assert!(seen.into_iter().all(|present| present));
                    assert_eq!(statement.machine_stmt_status(sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_SORT, false), 2);
                }
            }
        }
        assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
        assert_eq!(db.query("PRAGMA integrity_check", &[]).unwrap().rows[0].get_str(0), Some("ok"));
    }
}

#[test]
fn group65_fk_action_numeric_child_preserves_sqlite_constraint_counter() {
    use sqliters::types::extended::SQLITE_CONSTRAINT_FOREIGNKEY;

    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        for deferred in [false, true] {
            let db = Connection::open_in_memory().unwrap();
            let defer = if deferred { "DEFERRABLE INITIALLY DEFERRED" } else { "" };
            db.execute_batch(&format!(
                "PRAGMA encoding='{encoding}';
                 PRAGMA foreign_keys=ON;
                 CREATE TABLE parent(a TEXT COLLATE NOCASE,b TEXT,
                     PRIMARY KEY(a,b)) WITHOUT ROWID;
                 CREATE TABLE child(id INTEGER PRIMARY KEY,a TEXT,b INTEGER,
                     FOREIGN KEY(a,b) REFERENCES parent(a,b) ON UPDATE CASCADE {defer});
                 INSERT INTO parent VALUES('North','007'),('North','7');
                 INSERT INTO child VALUES(1,'north',7);",
            ))
            .unwrap();
            let child_key = || db.query("SELECT b FROM child WHERE id=1", &[]).unwrap()
                .rows[0].get_i64(0).unwrap();
            let update = "UPDATE parent SET b='8' WHERE a='north' AND b='007'";
            let error = if deferred {
                db.execute_batch("BEGIN").unwrap();
                db.execute(update).unwrap();
                assert_eq!(child_key(), 8);
                assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
                let error = db.execute("COMMIT").unwrap_err();
                assert!(!db.is_autocommit());
                db.execute_batch("ROLLBACK").unwrap();
                error
            } else {
                db.execute(update).unwrap_err()
            };
            assert_eq!(error.extended_code, SQLITE_CONSTRAINT_FOREIGNKEY);
            assert_eq!(child_key(), 7);

            db.execute("UPDATE parent SET b='8' WHERE a='north' AND b='7'").unwrap();
            assert_eq!(child_key(), 8);
            assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
        }
    }
}

#[test]
fn group65_legacy_reads_check_each_bound_text_slots_encoding() {
    let original = "m".repeat(64);
    for encoding in ["UTF-16le", "UTF-16be"] {
        for (sql, bound_column, expected) in [
            ("SELECT ?1", 0, Value::Text(original.clone())),
            ("SELECT length(?1)", 0, Value::Integer(64)),
            (
                "WITH sample(id) AS (SELECT 1) SELECT id,?1 FROM sample",
                1,
                Value::Text(original.clone()),
            ),
        ] {
            let db = Connection::open_in_memory().unwrap();
            db.execute_batch("PRAGMA foreign_keys=ON").unwrap();
            let mut stmt = db.prepare(sql).unwrap();
            let mut slots = db.prepare(
                "WITH sample(id) AS (SELECT 1) SELECT ?1,length(?2) FROM sample",
            ).unwrap();
            stmt.bind_text(1, &original).unwrap();
            slots.bind_text(1, &original).unwrap();
            db.execute_batch(&format!(
                "PRAGMA encoding='{encoding}';
                 CREATE TABLE parent(id INTEGER PRIMARY KEY);
                 CREATE TABLE child(id INTEGER PRIMARY KEY,p INTEGER REFERENCES parent);
                 INSERT INTO parent VALUES(1); INSERT INTO child VALUES(1,1);",
            )).unwrap();
            slots.bind_text(2, &original).unwrap();
            db.set_length_limit(64);

            let read = |stmt: &mut sqliters::Statement| {
                let StepResult::Row(row) = stmt.step().unwrap() else {
                    panic!("expected bound text row");
                };
                stmt.reset().unwrap();
                row.into_values()
            };
            assert_eq!(read(&mut stmt)[bound_column], expected);
            assert_eq!(read(&mut stmt)[bound_column], expected);
            assert_eq!(stmt.c_reprepare_status().0, 1);

            stmt.bind_text(1, &original).unwrap();
            assert_eq!(stmt.step().unwrap_err().code, ErrorCode::TooBig);
            assert_eq!(stmt.reset().unwrap_err().code, ErrorCode::TooBig);
            stmt.clear_bindings().unwrap();
            assert_eq!(read(&mut stmt)[bound_column], Value::Null);

            assert_eq!(slots.step().unwrap_err().code, ErrorCode::TooBig);
            assert_eq!(slots.reset().unwrap_err().code, ErrorCode::TooBig);
            slots.bind_text(2, "猫").unwrap();
            assert_eq!(read(&mut slots), [Value::Text(original.clone()), Value::Integer(1)]);
            slots.finalize().unwrap();
            stmt.finalize().unwrap();

            db.set_length_limit(1_000_000_000);
            assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
        }
    }
}

#[test]
fn group65_qualified_temp_reads_keep_their_program_after_unrelated_main_ddl() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA encoding='{encoding}'; PRAGMA foreign_keys=ON;
             CREATE TEMP TABLE sample(id INTEGER PRIMARY KEY);
             INSERT INTO sample VALUES(1);",
        )).unwrap();
        let sql = "SELECT id,length(?1) FROM temp.sample WHERE id=1";
        let mut legacy = db.prepare_v1(sql).unwrap();
        let mut modern = db.prepare(sql).unwrap();
        for stmt in [&mut legacy, &mut modern] {
            stmt.bind_text(1, "猫").unwrap();
        }
        let read = |stmt: &mut sqliters::Statement| {
            let StepResult::Row(row) = stmt.step().unwrap() else {
                panic!("expected TEMP row");
            };
            assert_eq!(row.values(), [Value::Integer(1), Value::Integer(1)]);
            stmt.reset().unwrap();
        };

        for ddl in [
            "CREATE TABLE parent(id INTEGER PRIMARY KEY);
             CREATE TABLE child(id INTEGER PRIMARY KEY,p INTEGER REFERENCES parent);
             INSERT INTO parent VALUES(1); INSERT INTO child VALUES(1,1);",
            "CREATE TABLE extra(id INTEGER PRIMARY KEY);",
        ] {
            db.execute_batch(ddl).unwrap();
            for stmt in [&mut legacy, &mut modern] {
                read(stmt);
                assert_eq!(stmt.c_reprepare_status().0, 0);
            }
        }
        legacy.finalize().unwrap();

        db.execute_batch("ALTER TABLE temp.sample ADD COLUMN memo TEXT").unwrap();
        read(&mut modern);
        assert_eq!(modern.c_reprepare_status().0, 1);
        modern.finalize().unwrap();
        assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
    }
}

#[test]
fn group65_fk_rowid_parent_action_preserves_sqlite_constraint_counter() {
    use sqliters::types::extended::SQLITE_CONSTRAINT_FOREIGNKEY;

    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA encoding='{encoding}';
             PRAGMA foreign_keys=ON;
             CREATE TABLE parent(k TEXT PRIMARY KEY);
             CREATE TABLE child(id INTEGER PRIMARY KEY,k NUMERIC,
                 FOREIGN KEY(k) REFERENCES parent(k)
                 ON UPDATE CASCADE DEFERRABLE INITIALLY DEFERRED);
             INSERT INTO parent VALUES('007'),('7');
             INSERT INTO child VALUES(1,7);",
        ))
        .unwrap();
        let child_key = || {
            db.query("SELECT k FROM child WHERE id=1", &[])
                .unwrap()
                .rows[0]
                .get_i64(0)
                .unwrap()
        };
        db.execute_batch("BEGIN").unwrap();
        db.execute("UPDATE parent SET k='8' WHERE k='007'").unwrap();
        assert_eq!(child_key(), 8);
        assert!(
            db.query("PRAGMA foreign_key_check", &[])
                .unwrap()
                .rows
                .is_empty()
        );
        let error = db.execute("COMMIT").unwrap_err();
        assert_eq!(error.extended_code, SQLITE_CONSTRAINT_FOREIGNKEY);
        assert!(!db.is_autocommit());
        db.execute_batch("ROLLBACK").unwrap();
        assert_eq!(child_key(), 7);
        db.execute("UPDATE parent SET k='8' WHERE k='7'").unwrap();
        assert_eq!(child_key(), 8);
    }
}

#[test]
fn group65_temp_ddl_expires_prepared_selects_at_their_next_execution() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!("PRAGMA encoding='{encoding}'; PRAGMA foreign_keys=ON;"))
            .unwrap();
        let sql = "SELECT length(?1)";
        let mut legacy = db.prepare_v1(sql).unwrap();
        let mut modern = db.prepare(sql).unwrap();
        let mut running = db.prepare("SELECT length(?1) UNION ALL SELECT length(?1)").unwrap();
        for stmt in [&mut legacy, &mut modern, &mut running] {
            stmt.bind_text(1, "Yaz").unwrap();
        }
        let expect_row = |stmt: &mut sqliters::Statement| {
            let StepResult::Row(row) = stmt.step().unwrap() else {
                panic!("expected bound result");
            };
            assert_eq!(row.values(), [Value::Integer(3)]);
        };

        expect_row(&mut running);
        db.execute_batch("CREATE TEMP TABLE sample(id INTEGER PRIMARY KEY);").unwrap();
        expect_row(&mut running);
        assert_eq!(running.step().unwrap(), StepResult::Done);
        assert_eq!(running.c_reprepare_status().0, 0);
        running.reset().unwrap();
        expect_row(&mut running);
        assert_eq!(running.c_reprepare_status().0, 1);
        running.finalize().unwrap();

        assert_eq!(legacy.step().unwrap_err().code, ErrorCode::Schema);
        assert!(legacy.c_v1_expired_before_run());
        assert_eq!(legacy.reset().unwrap_err().code, ErrorCode::Schema);
        assert_eq!(legacy.step().unwrap_err().code, ErrorCode::Schema);
        assert_eq!(legacy.finalize().unwrap_err().code, ErrorCode::Schema);

        expect_row(&mut modern);
        modern.reset().unwrap();
        assert_eq!(modern.c_reprepare_status().0, 1);
        db.execute_batch(
            "CREATE TEMP TABLE IF NOT EXISTS sample(id INTEGER PRIMARY KEY);
             INSERT INTO sample VALUES(1);
             CREATE TABLE parent(id INTEGER PRIMARY KEY);
             CREATE TABLE child(id INTEGER PRIMARY KEY,p INTEGER REFERENCES parent);
             INSERT INTO parent VALUES(1); INSERT INTO child VALUES(1,1);",
        ).unwrap();
        expect_row(&mut modern);
        modern.reset().unwrap();
        assert_eq!(modern.c_reprepare_status().0, 1);

        db.execute_batch("ALTER TABLE temp.sample ADD COLUMN memo TEXT;").unwrap();
        expect_row(&mut modern);
        modern.reset().unwrap();
        assert_eq!(modern.c_reprepare_status().0, 2);
        modern.finalize().unwrap();
        assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
    }
}

#[test]
fn group65_fk_numeric_child_counters_follow_prepared_parent_and_child_repairs() {
    use sqliters::types::extended::{
        SQLITE_CONSTRAINT_FOREIGNKEY, SQLITE_CONSTRAINT_TRIGGER,
    };

    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        for layout in ["", "WITHOUT ROWID"] {
            let db = Connection::open_in_memory().unwrap();
            db.execute_batch(&format!(
                "PRAGMA encoding='{encoding}';
                 PRAGMA foreign_keys=ON;
                 CREATE TABLE parent(k TEXT PRIMARY KEY) {layout};
                 CREATE TABLE child(k INTEGER REFERENCES parent(k)
                     ON DELETE NO ACTION DEFERRABLE INITIALLY DEFERRED);
                 INSERT INTO parent VALUES('007'),('7'),('9');
                 INSERT INTO child VALUES(7);",
            ))
            .unwrap();
            let mut restore_parent = db.prepare("INSERT INTO parent VALUES('007')").unwrap();
            let mut update_child = db.prepare("UPDATE child SET k=9").unwrap();

            db.execute_batch("BEGIN; DELETE FROM parent WHERE k='007'").unwrap();
            assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
            let error = db.execute("COMMIT").unwrap_err();
            assert_eq!(error.extended_code, SQLITE_CONSTRAINT_FOREIGNKEY);
            assert!(!db.is_autocommit());
            assert!(matches!(restore_parent.step().unwrap(), StepResult::Done));
            db.execute_batch("COMMIT").unwrap();
            assert!(db.is_autocommit());

            db.execute_batch("BEGIN; DELETE FROM parent WHERE k='7'").unwrap();
            let error = db.execute("COMMIT").unwrap_err();
            assert_eq!(error.extended_code, SQLITE_CONSTRAINT_FOREIGNKEY);
            assert!(!db.is_autocommit());
            assert!(matches!(update_child.step().unwrap(), StepResult::Done));
            db.execute_batch("COMMIT").unwrap();
            assert!(db.is_autocommit());
            assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
            assert_eq!(
                db.query("PRAGMA integrity_check", &[]).unwrap().rows[0].get_str(0),
                Some("ok"),
            );

            db.execute_batch(&format!(
                "CREATE TABLE restrictive_parent(k TEXT PRIMARY KEY) {layout};
                 CREATE TABLE restrictive_child(k INTEGER REFERENCES restrictive_parent(k)
                     ON UPDATE RESTRICT DEFERRABLE INITIALLY DEFERRED);
                 INSERT INTO restrictive_parent VALUES('007'),('7');
                 INSERT INTO restrictive_child VALUES(7);
                 BEGIN;",
            ))
            .unwrap();
            let mut operation = db
                .prepare("UPDATE restrictive_parent SET k='8' WHERE k='007'")
                .unwrap();
            let step_error = operation.step().unwrap_err();
            assert_eq!(step_error.extended_code, SQLITE_CONSTRAINT_TRIGGER);
            assert_eq!(step_error.message, "FOREIGN KEY constraint failed");
            let reset_error = operation.reset().unwrap_err();
            assert_eq!(reset_error.extended_code, SQLITE_CONSTRAINT_TRIGGER);
            assert_eq!(reset_error.message, "FOREIGN KEY constraint failed");
            assert!(!db.is_autocommit());
            db.execute_batch("COMMIT").unwrap();
            assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
        }
    }
}

#[test]
fn group65_fk_multiple_child_actions_preserve_sqlite_constraint_counter() {
    use sqliters::types::extended::SQLITE_CONSTRAINT_FOREIGNKEY;

    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA encoding='{encoding}';
             PRAGMA foreign_keys=ON;
             CREATE TABLE parent(k TEXT PRIMARY KEY) WITHOUT ROWID;
             CREATE TABLE numeric_child(id INTEGER PRIMARY KEY,k INTEGER
                 REFERENCES parent(k) ON DELETE SET NULL DEFERRABLE INITIALLY DEFERRED);
             CREATE TABLE text_child(id INTEGER PRIMARY KEY,k TEXT
                 REFERENCES parent(k) ON DELETE SET NULL DEFERRABLE INITIALLY DEFERRED);
             INSERT INTO parent VALUES('007'),('7');
             INSERT INTO numeric_child VALUES(1,7);
             INSERT INTO text_child VALUES(1,'7');",
        ))
        .unwrap();
        let value = |sql| db.query(sql, &[]).unwrap().rows[0].get(0).unwrap().clone();
        let numeric = "SELECT k FROM numeric_child WHERE id=1";
        let text = "SELECT k FROM text_child WHERE id=1";
        db.execute_batch("BEGIN").unwrap();
        db.execute("DELETE FROM parent WHERE k='007'").unwrap();
        assert_eq!(value(numeric), Value::Null);
        assert_eq!(value(text), Value::Text("7".into()));
        let error = db.execute("COMMIT").unwrap_err();
        assert_eq!(error.extended_code, SQLITE_CONSTRAINT_FOREIGNKEY);
        assert!(!db.is_autocommit());
        db.execute_batch("ROLLBACK").unwrap();
        assert_eq!(value(numeric), Value::Integer(7));
        db.execute("DELETE FROM parent WHERE k='7'").unwrap();
        assert_eq!(value(numeric), Value::Null);
        assert_eq!(value(text), Value::Null);
    }
}

#[test]
fn group65_qualified_main_and_aux_reads_track_only_their_schema() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        for (target, other, marker) in [("main", "aux", 101), ("aux", "main", 201)] {
            let db = Connection::open_in_memory().unwrap();
            db.execute_batch(&format!(
                "PRAGMA encoding='{encoding}'; PRAGMA foreign_keys=ON;
                 CREATE TABLE main.parent(id INTEGER PRIMARY KEY);
                 CREATE TABLE main.sample(id INTEGER PRIMARY KEY,p INTEGER REFERENCES parent,marker INTEGER);
                 INSERT INTO main.parent VALUES(1); INSERT INTO main.sample VALUES(1,1,101);
                 ATTACH ':memory:' AS aux;
                 CREATE TABLE aux.parent(id INTEGER PRIMARY KEY);
                 CREATE TABLE aux.sample(id INTEGER PRIMARY KEY,p INTEGER REFERENCES parent,marker INTEGER);
                 INSERT INTO aux.parent VALUES(1); INSERT INTO aux.sample VALUES(1,1,201);
                 CREATE TEMP TABLE sample(id INTEGER PRIMARY KEY,marker INTEGER);
                 INSERT INTO temp.sample VALUES(1,301);",
            )).unwrap();
            let sql = format!("SELECT marker,length(?1) FROM {target}.sample WHERE id=1");
            let mut legacy = db.prepare_v1(&sql).unwrap();
            let mut modern = db.prepare(&sql).unwrap();
            for stmt in [&mut legacy, &mut modern] {
                stmt.bind_text(1, "猫").unwrap();
            }
            let read = |stmt: &mut sqliters::Statement, reprepares| {
                let StepResult::Row(row) = stmt.step().unwrap() else {
                    panic!("expected qualified schema row");
                };
                assert_eq!(row.values(), [Value::Integer(marker), Value::Integer(1)]);
                stmt.reset().unwrap();
                assert_eq!(stmt.c_reprepare_status().0, reprepares);
            };

            db.execute_batch(&format!(
                "CREATE TABLE {other}.extra(id INTEGER PRIMARY KEY);
                 ALTER TABLE {other}.sample ADD COLUMN memo TEXT;",
            )).unwrap();
            read(&mut legacy, 0);
            read(&mut modern, 0);

            db.execute_batch(&format!("ALTER TABLE {target}.sample ADD COLUMN memo TEXT;")).unwrap();
            assert_eq!(legacy.step().unwrap_err().code, ErrorCode::Schema);
            assert_eq!(legacy.reset().unwrap_err().code, ErrorCode::Schema);
            read(&mut modern, 1);

            db.execute_batch("ALTER TABLE temp.sample ADD COLUMN memo TEXT;").unwrap();
            read(&mut modern, 2);
            modern.finalize().unwrap();
            legacy.finalize().unwrap();
            assert!(db.query("PRAGMA main.foreign_key_check", &[]).unwrap().rows.is_empty());
            assert!(db.query("PRAGMA aux.foreign_key_check", &[]).unwrap().rows.is_empty());
        }
    }
}

#[test]
fn group64_named_worker_collation_replacement_keeps_fallible_contract() {
    for (encoding, width) in [("UTF-8", 3100), ("UTF-16le", 1550), ("UTF-16be", 1550)] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA page_size=512; PRAGMA encoding='{encoding}'; PRAGMA cache_size=1;
             PRAGMA temp_store=FILE; PRAGMA threads=2; PRAGMA foreign_keys=ON;
             CREATE TABLE parents(id INTEGER PRIMARY KEY);
             INSERT INTO parents VALUES(1),(2);
             CREATE TABLE items(id INTEGER PRIMARY KEY,v TEXT,p INTEGER REFERENCES parents(id));
             WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<52)
             INSERT INTO items SELECT x,printf('%02d',x%9)||substr(hex(zeroblob(1600)),1,{width}-2),1+x%2 FROM n;"
        )).unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&calls);
        let caller = std::thread::current().id();
        db.register_collation("app_nocase", move |left, right| {
            if std::thread::current().id() != caller {
                observed.fetch_add(1, AtomicOrdering::Relaxed);
            }
            right.cmp(left)
        }).unwrap();
        let mut statement = db.prepare("SELECT id FROM items ORDER BY v COLLATE APP_NOCASE NULLS LAST,id DESC").unwrap();
        let StepResult::Row(first) = statement.step().unwrap() else { panic!("missing registered sort row"); };
        assert_eq!(first.get_i64(0), Some(44));
        assert!(calls.load(AtomicOrdering::Relaxed)>0);
        statement.reset().unwrap();
        let first_registration_calls = calls.load(AtomicOrdering::Relaxed);

        let failure = SqliteError::new(ErrorCode::Error, "ordinary named sort callback error");
        let returned = failure.clone();
        db.register_fallible_collation("APP_NOCASE", move |_, _| {
            assert_eq!(std::thread::current().id(), caller);
            Err(returned.clone())
        }).unwrap();
        assert_eq!(statement.step().unwrap_err(), failure);
        assert_eq!(statement.reset().unwrap_err(), failure);

        let fresh = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&fresh);
        db.register_collation("app_nocase", move |left, right| {
            if std::thread::current().id() != caller {
                observed.fetch_add(1, AtomicOrdering::Relaxed);
            }
            left.cmp(right)
        }).unwrap();
        let StepResult::Row(first) = statement.step().unwrap() else { panic!("missing replacement sort row"); };
        assert_eq!(first.get_i64(0), Some(45));
        assert!(fresh.load(AtomicOrdering::Relaxed)>0);
        assert_eq!(calls.load(AtomicOrdering::Relaxed), first_registration_calls);
        statement.reset().unwrap();
        assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
    }
}

#[test]
fn group65_unqualified_temp_reads_ignore_lower_priority_schema_changes() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA encoding='{encoding}'; PRAGMA foreign_keys=ON;
             CREATE TABLE main.parent(id INTEGER PRIMARY KEY);
             CREATE TABLE main.sample(id INTEGER PRIMARY KEY,p INTEGER REFERENCES parent,marker INTEGER);
             INSERT INTO main.parent VALUES(1); INSERT INTO main.sample VALUES(1,1,101);
             ATTACH ':memory:' AS aux;
             CREATE TABLE aux.sample(id INTEGER PRIMARY KEY,marker INTEGER);
             INSERT INTO aux.sample VALUES(1,201);
             CREATE TEMP TABLE sample(id INTEGER PRIMARY KEY,marker INTEGER);
             INSERT INTO temp.sample VALUES(1,301);",
        )).unwrap();
        let sql = "SELECT marker,length(?1) FROM sample WHERE id=1";
        let mut legacy = db.prepare_v1(sql).unwrap();
        let mut modern = db.prepare(sql).unwrap();
        for stmt in [&mut legacy, &mut modern] {
            stmt.bind_text(1, "猫").unwrap();
        }
        let read = |stmt: &mut sqliters::Statement, reprepares| {
            let StepResult::Row(row) = stmt.step().unwrap() else {
                panic!("expected row from TEMP");
            };
            assert_eq!(row.values(), [Value::Integer(301), Value::Integer(1)]);
            stmt.reset().unwrap();
            assert_eq!(stmt.c_reprepare_status().0, reprepares);
        };

        for sql in ["CREATE TABLE aux.extra(id INTEGER PRIMARY KEY);", "ATTACH ':memory:' AS newer;"] {
            db.execute_batch(sql).unwrap();
            read(&mut legacy, 0);
            read(&mut modern, 0);
        }

        db.execute_batch("DETACH newer;").unwrap();
        assert_eq!(legacy.step().unwrap_err().code, ErrorCode::Schema);
        assert_eq!(legacy.reset().unwrap_err().code, ErrorCode::Schema);
        read(&mut modern, 1);
        legacy.finalize().unwrap();

        db.execute_batch("ALTER TABLE aux.sample ADD COLUMN note TEXT;").unwrap();
        read(&mut modern, 2);
        modern.finalize().unwrap();
        assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
    }
}

#[test]
fn group65_unqualified_aux_reads_keep_their_source_until_reprepare() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA encoding='{encoding}'; PRAGMA foreign_keys=ON;
             CREATE TABLE main.parent(id INTEGER PRIMARY KEY);
             INSERT INTO main.parent VALUES(1);
             ATTACH ':memory:' AS aux;
             CREATE TABLE aux.parent(id INTEGER PRIMARY KEY);
             CREATE TABLE aux.sample(id INTEGER PRIMARY KEY,p INTEGER REFERENCES parent,marker INTEGER);
             INSERT INTO aux.parent VALUES(1); INSERT INTO aux.sample VALUES(1,1,201);",
        )).unwrap();
        let sql = "SELECT src.marker,length(?1) FROM sample AS src WHERE src.id=1";
        let mut legacy = db.prepare_v1(sql).unwrap();
        let mut modern = db.prepare(sql).unwrap();
        for stmt in [&mut legacy, &mut modern] {
            stmt.bind_text(1, "猫").unwrap();
            assert_eq!(stmt.sql(), sql);
        }
        let read = |stmt: &mut sqliters::Statement, marker, reprepares| {
            let StepResult::Row(row) = stmt.step().unwrap() else {
                panic!("expected row for the prepared source");
            };
            assert_eq!(row.values(), [Value::Integer(marker), Value::Integer(1)]);
            stmt.reset().unwrap();
            assert_eq!(stmt.c_reprepare_status().0, reprepares);
        };

        db.execute_batch(
            "CREATE TABLE main.sample(id INTEGER PRIMARY KEY,p INTEGER REFERENCES parent,marker INTEGER);
             INSERT INTO main.sample VALUES(1,1,105);",
        ).unwrap();
        read(&mut legacy, 201, 0);
        read(&mut modern, 201, 0);
        assert_eq!(db.query(sql, &[Value::Text("猫".to_owned())]).unwrap().rows[0].get_i64(0), Some(105));

        db.execute_batch("ALTER TABLE main.sample ADD COLUMN note TEXT;").unwrap();
        read(&mut legacy, 201, 0);
        read(&mut modern, 201, 0);

        db.execute_batch("CREATE TABLE aux.bump(id INTEGER PRIMARY KEY);").unwrap();
        assert_eq!(legacy.step().unwrap_err().code, ErrorCode::Schema);
        assert_eq!(legacy.reset().unwrap_err().code, ErrorCode::Schema);
        read(&mut modern, 105, 1);
        legacy.finalize().unwrap();

        db.execute_batch(
            "CREATE TEMP TABLE sample(id INTEGER PRIMARY KEY,marker INTEGER);
             INSERT INTO temp.sample VALUES(1,401);",
        ).unwrap();
        read(&mut modern, 401, 2);
        modern.finalize().unwrap();
        assert!(db.query("PRAGMA main.foreign_key_check", &[]).unwrap().rows.is_empty());
        assert!(db.query("PRAGMA aux.foreign_key_check", &[]).unwrap().rows.is_empty());
    }
}

#[test]
fn group65_fk_numeric_child_action_preserves_two_hop_constraint_counter() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA encoding='{encoding}';
             PRAGMA foreign_keys=ON;
             CREATE TABLE parent(k TEXT PRIMARY KEY) WITHOUT ROWID;
             CREATE TABLE child(k INTEGER UNIQUE REFERENCES parent(k)
                 ON UPDATE CASCADE DEFERRABLE INITIALLY DEFERRED);
             CREATE TABLE grandchild(k INTEGER DEFAULT 9 REFERENCES child(k)
                 ON UPDATE SET DEFAULT);
             INSERT INTO parent VALUES('007'),('7'),('9');
             INSERT INTO child VALUES(7),(9);
             INSERT INTO grandchild VALUES(7);",
        ))
        .unwrap();
        let count = |sql| db.query(sql, &[]).unwrap().rows[0].get_i64(0).unwrap();

        db.execute_batch("BEGIN; UPDATE parent SET k='6' WHERE k='007'").unwrap();
        assert_eq!(count("SELECT count(*) FROM child WHERE k=6"), 1);
        assert_eq!(count("SELECT count(*) FROM grandchild WHERE k=9"), 1);
        assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
        let error = db.execute("COMMIT").unwrap_err();
        assert_eq!(error.extended_code, sqliters::types::extended::SQLITE_CONSTRAINT_FOREIGNKEY);
        assert!(!db.is_autocommit());
        db.execute_batch("ROLLBACK").unwrap();
        assert_eq!(count("SELECT count(*) FROM parent WHERE k='007'"), 1);
        assert_eq!(count("SELECT count(*) FROM child WHERE k=7"), 1);
        assert_eq!(count("SELECT count(*) FROM grandchild WHERE k=7"), 1);

        db.execute("UPDATE parent SET k='6' WHERE k='7'").unwrap();
        assert_eq!(count("SELECT count(*) FROM child WHERE k=6"), 1);
        assert_eq!(count("SELECT count(*) FROM grandchild WHERE k=9"), 1);
        assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
        assert_eq!(
            db.query("PRAGMA integrity_check", &[]).unwrap().rows[0].get_str(0),
            Some("ok"),
        );
    }
}

#[test]
fn group64_named_worker_sort_uses_without_rowid_primary_key_and_preserves_ties() {
    use sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_SORT;

    for (encoding, width) in [("UTF-8", 3100), ("UTF-16le", 1550), ("UTF-16be", 1550)] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA page_size=512; PRAGMA encoding='{encoding}'; PRAGMA cache_size=1;
             PRAGMA foreign_keys=ON;
             CREATE TABLE parents(id INTEGER PRIMARY KEY);
             INSERT INTO parents VALUES(1),(2);
             CREATE TABLE items(v TEXT,p INTEGER NOT NULL REFERENCES parents(id),id INTEGER NOT NULL,
                                bucket INTEGER NOT NULL,PRIMARY KEY(bucket DESC,id)) WITHOUT ROWID;
             WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<52)
             INSERT INTO items SELECT printf('%02d',x%17)||substr(hex(zeroblob(1600)),1,{width}-2),
                                      1+x%2,x,x%5 FROM n;"
        )).unwrap();
        let caller = std::thread::current().id();
        let worker_calls = Arc::new(AtomicUsize::new(0));
        let calls = Arc::clone(&worker_calls);
        db.register_collation("app_nocase", move |left, right| {
            if std::thread::current().id() != caller {
                calls.fetch_add(1, AtomicOrdering::Relaxed);
            }
            right.cmp(left)
        }).unwrap();
        for store in ["FILE", "DEFAULT"] {
            for workers in [1, 2, 8] {
                db.execute_batch(&format!("PRAGMA temp_store={store}; PRAGMA threads={workers};")).unwrap();
                for (suffix, total) in [(",bucket DESC,id DESC", true), (",p DESC", false), ("", false)] {
                    let mut expected: Vec<i64> = (1..=52).collect();
                    let key = |id: i64| match suffix {
                        ",bucket DESC,id DESC" => (id % 17, id % 5, id),
                        ",p DESC" => (id % 17, 1 + id % 2, 0),
                        _ => (id % 17, 0, 0),
                    };
                    expected.sort_by_key(|&id| std::cmp::Reverse(key(id)));
                    let sql = format!("SELECT id FROM items ORDER BY v COLLATE APP_NOCASE NULLS LAST{suffix}");
                    let mut statement = db.prepare(&sql).unwrap();
                    assert_eq!(statement.machine_stmt_status(SQLITE_STMTSTATUS_SORT, false), 0);
                    let before = worker_calls.load(AtomicOrdering::Relaxed);
                    let StepResult::Row(first) = statement.step().unwrap() else {
                        panic!("expected first sorted row for {encoding}/{store}/{workers}/{suffix}");
                    };
                    assert_eq!(key(first.get_i64(0).unwrap()), key(expected[0]));
                    assert!(worker_calls.load(AtomicOrdering::Relaxed) > before);
                    assert_eq!(statement.machine_stmt_status(SQLITE_STMTSTATUS_SORT, false), 1);
                    statement.reset().unwrap();
                    assert_eq!(statement.machine_stmt_status(SQLITE_STMTSTATUS_SORT, false), 1);

                    let mut seen = [false; 52];
                    for &id in &expected {
                        let StepResult::Row(row) = statement.step().unwrap() else {
                            panic!("expected sorted row for {encoding}/{store}/{workers}/{suffix}");
                        };
                        let actual = row.get_i64(0).unwrap();
                        assert_eq!(key(actual), key(id));
                        assert!(!total || actual == id);
                        assert!(!std::mem::replace(&mut seen[(actual - 1) as usize], true));
                    }
                    assert!(seen.into_iter().all(|present| present));
                    assert!(matches!(statement.step().unwrap(), StepResult::Done));
                    assert_eq!(statement.machine_stmt_status(SQLITE_STMTSTATUS_SORT, true), 2);
                    assert_eq!(statement.machine_stmt_status(SQLITE_STMTSTATUS_SORT, false), 0);
                }
            }
        }
        assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
        assert_eq!(db.query("PRAGMA integrity_check", &[]).unwrap().rows[0].get_str(0), Some("ok"));
    }
}

#[test]
fn group65_fk_without_rowid_child_uses_its_physical_primary_key_set() {
    use sqliters::types::extended::SQLITE_CONSTRAINT_FOREIGNKEY;

    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        for indexed in [false, true] {
            let db = Connection::open_in_memory().unwrap();
            db.execute_batch(&format!(
                "PRAGMA encoding='{encoding}';
                 PRAGMA foreign_keys=ON;
                 CREATE TABLE parent(k TEXT PRIMARY KEY) WITHOUT ROWID;
                 CREATE TABLE child(id TEXT COLLATE NOCASE PRIMARY KEY DESC,k INTEGER
                     REFERENCES parent(k) ON DELETE CASCADE DEFERRABLE INITIALLY DEFERRED)
                     WITHOUT ROWID;
                 INSERT INTO parent VALUES('007'),('7'),('9');
                 INSERT INTO child VALUES('one',7),('two',7),('three',9);",
            ))
            .unwrap();
            if indexed {
                db.execute("CREATE INDEX child_lookup ON child(k)").unwrap();
            }
            let count_children = || {
                db.query("SELECT count(*) FROM child", &[]).unwrap().rows[0].get_i64(0).unwrap()
            };

            db.execute_batch("BEGIN").unwrap();
            db.execute("DELETE FROM parent WHERE k='007'").unwrap();
            assert_eq!(count_children(), 1);
            let error = db.execute("COMMIT").unwrap_err();
            assert_eq!(error.extended_code, SQLITE_CONSTRAINT_FOREIGNKEY);
            assert!(!db.is_autocommit());
            db.execute_batch("ROLLBACK").unwrap();
            assert_eq!(count_children(), 3);
            db.execute("DELETE FROM parent WHERE k='7'").unwrap();
            assert_eq!(count_children(), 1);
            assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
        }
    }
}

#[test]
fn group65_fk_numeric_child_deep_action_chain_matches_sqlite_counter() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        for depth in [3, 4] {
            let db = Connection::open_in_memory().unwrap();
            db.execute_batch(&format!(
                "PRAGMA encoding='{encoding}';
                 PRAGMA foreign_keys=ON;
                 CREATE TABLE parent(k TEXT PRIMARY KEY) WITHOUT ROWID;
                 INSERT INTO parent VALUES('007'),('7');",
            ))
            .unwrap();
            let mut parent = "parent".to_owned();
            for edge in 1..=depth {
                let child = format!("child{edge}");
                let timing = if edge == 1 { "DEFERRABLE INITIALLY DEFERRED" } else { "" };
                db.execute_batch(&format!(
                    "CREATE TABLE {child}(k INTEGER UNIQUE REFERENCES {parent}(k)
                     ON UPDATE CASCADE {timing});
                     INSERT INTO {child} VALUES(7);",
                ))
                .unwrap();
                parent = child;
            }
            let last_key = || {
                db.query(&format!("SELECT k FROM {parent}"), &[]).unwrap().rows[0]
                    .get_i64(0).unwrap()
            };

            db.execute_batch("BEGIN; UPDATE parent SET k='6' WHERE k='007'").unwrap();
            assert_eq!(last_key(), 6);
            assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
            let error = db.execute("COMMIT").unwrap_err();
            assert_eq!(error.extended_code, sqliters::types::extended::SQLITE_CONSTRAINT_FOREIGNKEY);
            assert!(!db.is_autocommit());
            db.execute_batch("ROLLBACK").unwrap();
            assert_eq!(last_key(), 7);

            db.execute("UPDATE parent SET k='6' WHERE k='7'").unwrap();
            assert_eq!(last_key(), 6);
            assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
            assert_eq!(
                db.query("PRAGMA integrity_check", &[]).unwrap().rows[0].get_str(0),
                Some("ok"),
            );
        }
    }
}

#[test]
fn group65_qualified_join_reprepares_only_for_its_schemas_or_temp_expiry() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        for (left, right, child, parent) in [
            ("main", "main", 102, 101),
            ("aux", "aux", 202, 201),
            ("main", "aux", 102, 201),
        ] {
            let db = Connection::open_in_memory().unwrap();
            db.execute_batch(&format!(
                "PRAGMA encoding='{encoding}'; PRAGMA foreign_keys=ON;
                 ATTACH ':memory:' AS aux; ATTACH ':memory:' AS other;",
            )).unwrap();
            for (schema, marker) in [("main", 100), ("aux", 200), ("other", 300)] {
                db.execute_batch(&format!(
                    "CREATE TABLE {schema}.parent(id INTEGER PRIMARY KEY,marker INTEGER);
                     CREATE TABLE {schema}.child(id INTEGER PRIMARY KEY,p INTEGER REFERENCES parent,marker INTEGER);
                     INSERT INTO {schema}.parent VALUES(1,{});
                     INSERT INTO {schema}.child VALUES(1,1,{});", marker + 1, marker + 2,
                )).unwrap();
            }
            let sql = format!(
                "SELECT l.marker,r.marker,length(?1) FROM {left}.child AS l
                 JOIN {right}.parent AS r ON l.p=r.id WHERE l.id=1",
            );
            let mut legacy = db.prepare_v1(&sql).unwrap();
            let mut modern = db.prepare(&sql).unwrap();
            for stmt in [&mut legacy, &mut modern] {
                stmt.bind_text(1, "猫").unwrap();
            }
            let read = |stmt: &mut sqliters::Statement, reprepares| {
                let StepResult::Row(row) = stmt.step().unwrap() else {
                    panic!("expected joined row");
                };
                assert_eq!(row.values(), [Value::Integer(child), Value::Integer(parent), Value::Integer(1)]);
                stmt.reset().unwrap();
                assert_eq!(stmt.c_reprepare_status().0, reprepares);
            };
            db.execute_batch(
                "CREATE TABLE other.extra(id INTEGER PRIMARY KEY);
                 ALTER TABLE other.child ADD COLUMN memo TEXT;",
            ).unwrap();
            read(&mut legacy, 0);
            read(&mut modern, 0);

            db.execute_batch(&format!("CREATE TABLE {left}.extra(id INTEGER PRIMARY KEY)")).unwrap();
            assert_eq!(legacy.step().unwrap_err().code, ErrorCode::Schema);
            assert_eq!(legacy.reset().unwrap_err().code, ErrorCode::Schema);
            read(&mut modern, 1);
            legacy.finalize().unwrap();

            db.execute_batch(&format!("ALTER TABLE {right}.parent ADD COLUMN memo TEXT")).unwrap();
            read(&mut modern, 2);
            db.execute_batch("CREATE TEMP TABLE occupied(id INTEGER PRIMARY KEY)").unwrap();
            read(&mut modern, 3);
            modern.finalize().unwrap();
            for schema in ["main", "aux", "other"] {
                assert!(db.query(&format!("PRAGMA {schema}.foreign_key_check"), &[]).unwrap().rows.is_empty());
            }
        }
    }
}

#[test]
fn group65_fk_two_direct_actions_and_one_nested_action_match_sqlite_counter() {
    let branch_a = "CREATE TABLE branch_a(k INTEGER UNIQUE
        REFERENCES parent(k) ON UPDATE CASCADE DEFERRABLE INITIALLY DEFERRED);";
    let branch_b = "CREATE TABLE branch_b(k INTEGER
        REFERENCES parent(k) ON UPDATE SET NULL DEFERRABLE INITIALLY DEFERRED);";
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        for (first, second) in [(branch_a, branch_b), (branch_b, branch_a)] {
            let db = Connection::open_in_memory().unwrap();
            db.execute_batch(&format!(
                "PRAGMA encoding='{encoding}';
                 PRAGMA foreign_keys=ON;
                 CREATE TABLE parent(k TEXT PRIMARY KEY) WITHOUT ROWID;
                 {first}
                 {second}
                 CREATE TABLE grandchild(k INTEGER DEFAULT 9
                     REFERENCES branch_a(k) ON UPDATE SET DEFAULT);
                 INSERT INTO parent VALUES('007'),('7'),('9');
                 INSERT INTO branch_a VALUES(7),(9);
                 INSERT INTO branch_b VALUES(7);
                 INSERT INTO grandchild VALUES(7);",
            ))
            .unwrap();
            let count = |sql: &str| db.query(sql, &[]).unwrap().rows[0].get_i64(0).unwrap();

            db.execute_batch("BEGIN; UPDATE parent SET k='6' WHERE k='007'").unwrap();
            assert_eq!(count("SELECT count(*) FROM branch_a WHERE k=6"), 1);
            assert_eq!(count("SELECT count(*) FROM branch_b WHERE k IS NULL"), 1);
            assert_eq!(count("SELECT count(*) FROM grandchild WHERE k=9"), 1);
            assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
            let error = db.execute("COMMIT").unwrap_err();
            assert_eq!(error.extended_code, sqliters::types::extended::SQLITE_CONSTRAINT_FOREIGNKEY);
            assert!(!db.is_autocommit());
            db.execute_batch("ROLLBACK").unwrap();
            assert_eq!(count("SELECT count(*) FROM parent WHERE k='007'"), 1);
            assert_eq!(count("SELECT count(*) FROM branch_a WHERE k=7"), 1);
            assert_eq!(count("SELECT count(*) FROM branch_b WHERE k=7"), 1);
            assert_eq!(count("SELECT count(*) FROM grandchild WHERE k=7"), 1);

            db.execute("UPDATE parent SET k='6' WHERE k='7'").unwrap();
            assert_eq!(count("SELECT count(*) FROM branch_a WHERE k=6"), 1);
            assert_eq!(count("SELECT count(*) FROM branch_b WHERE k IS NULL"), 1);
            assert_eq!(count("SELECT count(*) FROM grandchild WHERE k=9"), 1);
            assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
            assert_eq!(
                db.query("PRAGMA integrity_check", &[]).unwrap().rows[0].get_str(0),
                Some("ok"),
            );
        }
    }
}

#[test]
fn group65_fk_prepared_repair_keeps_counter_with_mixed_actions() {
    use sqliters::types::extended::SQLITE_CONSTRAINT_FOREIGNKEY;

    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA encoding='{encoding}';
             PRAGMA foreign_keys=ON;
             CREATE TABLE parent(k TEXT PRIMARY KEY);
             CREATE TABLE child(id INTEGER PRIMARY KEY,k INTEGER
                 REFERENCES parent(k) ON DELETE NO ACTION ON UPDATE CASCADE
                 DEFERRABLE INITIALLY DEFERRED);
             INSERT INTO parent VALUES('007'),('7'),('9');
             INSERT INTO child VALUES(1,7);",
        ))
        .unwrap();

        let mut restore = db.prepare("INSERT INTO parent VALUES('007')").unwrap();
        db.execute_batch("BEGIN; DELETE FROM parent WHERE k='007';")
            .unwrap();
        assert_eq!(
            db.execute("COMMIT").unwrap_err().extended_code,
            SQLITE_CONSTRAINT_FOREIGNKEY
        );
        assert!(!db.is_autocommit());
        assert!(matches!(restore.step().unwrap(), StepResult::Done));
        db.execute("COMMIT").unwrap();
        assert!(db.is_autocommit());
        assert!(
            db.query("PRAGMA foreign_key_check", &[])
                .unwrap()
                .rows
                .is_empty()
        );
    }
}

#[test]
fn group64_named_worker_order_by_rebinds_integer_filter_before_sorting() {
    use sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_SORT;

    for (encoding, width) in [("UTF-8", 3100), ("UTF-16le", 1550), ("UTF-16be", 1550)] {
        for (table, order) in [
            ("(id INTEGER PRIMARY KEY,v TEXT,p INTEGER NOT NULL REFERENCES parents(id),bucket INTEGER)", "id DESC"),
            ("(v TEXT,p INTEGER NOT NULL REFERENCES parents(id),id INTEGER,bucket INTEGER,PRIMARY KEY(id DESC)) WITHOUT ROWID", "id DESC"),
            ("(v TEXT,p INTEGER NOT NULL REFERENCES parents(id),id INTEGER,bucket INTEGER,PRIMARY KEY(bucket DESC,id)) WITHOUT ROWID", "bucket DESC,id DESC"),
        ] {
            let db = Connection::open_in_memory().unwrap();
            db.execute_batch(&format!(
                "PRAGMA page_size=512; PRAGMA encoding='{encoding}'; PRAGMA cache_size=1;
                 PRAGMA threads=2; PRAGMA foreign_keys=ON;
                 CREATE TABLE parents(id INTEGER PRIMARY KEY);
                 INSERT INTO parents VALUES(1),(2);
                 CREATE TABLE items{table};
                 WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<52)
                 INSERT INTO items(id,v,p,bucket) SELECT x,
                     printf('%02d',x%17)||substr(hex(zeroblob(1600)),1,{width}-2),1+x%2,x%5 FROM n;"
            )).unwrap();
            let caller = std::thread::current().id();
            let calls = Arc::new(AtomicUsize::new(0));
            let observed = Arc::clone(&calls);
            db.register_collation("app_nocase", move |left, right| {
                if std::thread::current().id() != caller {
                    observed.fetch_add(1, AtomicOrdering::Relaxed);
                }
                right.cmp(left)
            }).unwrap();
            for store in ["FILE", "DEFAULT"] {
                db.execute_batch(&format!("PRAGMA temp_store={store};")).unwrap();
                for (filter, bounds) in [("id>=?1", [4, 50, 6]), ("p<=?1", [2, 1, 2])] {
                    let sql = format!("SELECT id FROM items WHERE {filter} ORDER BY v COLLATE APP_NOCASE NULLS LAST,{order}");
                    let mut statement = db.prepare(&sql).unwrap();
                    let key = |id: i64| (id % 17, if order.starts_with("bucket") { id % 5 } else { 0 }, id);
                    for (run, bound) in bounds.into_iter().enumerate() {
                        let before = calls.load(AtomicOrdering::Relaxed);
                        statement.bind(1, bound).unwrap();
                        let mut expected: Vec<_> = (1..=52).filter(|&id| {
                            if filter.starts_with("id") { id >= bound } else { 1 + id % 2 <= bound }
                        }).collect();
                        expected.sort_by_key(|&id| std::cmp::Reverse(key(id)));
                        for id in expected {
                            let StepResult::Row(row) = statement.step().unwrap() else {
                                panic!("expected a row for {encoding}/{store}/{filter}/{bound}");
                            };
                            assert_eq!(row.get_i64(0), Some(id));
                        }
                        assert!(matches!(statement.step().unwrap(), StepResult::Done));
                        assert_eq!(statement.machine_stmt_status(SQLITE_STMTSTATUS_SORT, false), run as u32 + 1);
                        assert_eq!(calls.load(AtomicOrdering::Relaxed) > before, run != 1);
                        statement.reset().unwrap();
                    }
                }
            }
            assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
            assert_eq!(db.query("PRAGMA integrity_check", &[]).unwrap().rows[0].get_str(0), Some("ok"));
        }
    }
}

#[test]
fn group65_unqualified_join_keeps_each_source_until_reprepare() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        for (left, right, rebound_left, rebound_right, later_reprepares) in [
            ("src_left", "aux.src_right", 105, 201, 2),
            ("aux.src_left", "src_right", 202, 106, 2),
            ("src_left", "src_right", 105, 106, 1),
        ] {
            let db = Connection::open_in_memory().unwrap();
            db.execute_batch(&format!(
                "PRAGMA encoding='{encoding}'; PRAGMA foreign_keys=ON;
                 CREATE TABLE main.parent(id INTEGER PRIMARY KEY);
                 CREATE TABLE main.child(id INTEGER PRIMARY KEY,p REFERENCES parent);
                 INSERT INTO main.parent VALUES(1); INSERT INTO main.child VALUES(1,1);
                 ATTACH ':memory:' AS aux;
                 CREATE TABLE aux.src_left(id INTEGER PRIMARY KEY,p INTEGER,marker INTEGER);
                 CREATE TABLE aux.src_right(id INTEGER PRIMARY KEY,p INTEGER,marker INTEGER);
                 INSERT INTO aux.src_left VALUES(1,1,202); INSERT INTO aux.src_right VALUES(1,1,201);",
            )).unwrap();
            let sql = format!(
                "SELECT l.marker,r.marker AS right_marker,length(?1) FROM {left} AS l
                 JOIN {right} AS r ON l.p=r.id WHERE l.id=1",
            );
            let mut legacy = db.prepare_v1(&sql).unwrap();
            let mut modern = db.prepare(&sql).unwrap();
            let columns = ["marker", "right_marker", "length(?1)"];
            for stmt in [&mut legacy, &mut modern] {
                stmt.bind_text(1, "猫").unwrap();
                assert_eq!(stmt.column_names(), columns);
            }
            let read = |stmt: &mut sqliters::Statement, left, right, reprepares| {
                let StepResult::Row(row) = stmt.step().unwrap() else {
                    panic!("expected joined row");
                };
                assert_eq!(row.values(), [Value::Integer(left), Value::Integer(right), Value::Integer(1)]);
                stmt.reset().unwrap();
                assert_eq!(stmt.c_reprepare_status().0, reprepares);
                assert_eq!(stmt.column_names(), columns);
                assert_eq!(stmt.sql(), sql);
            };

            db.execute_batch(
                "CREATE TABLE main.src_left(id INTEGER PRIMARY KEY,p INTEGER,marker INTEGER);
                 CREATE TABLE main.src_right(id INTEGER PRIMARY KEY,p INTEGER,marker INTEGER);
                 INSERT INTO main.src_left VALUES(1,1,105); INSERT INTO main.src_right VALUES(1,1,106);",
            ).unwrap();
            read(&mut legacy, 202, 201, 0);
            read(&mut modern, 202, 201, 0);
            let fresh = db.query(&sql, &[Value::Text("猫".to_owned())]).unwrap();
            assert_eq!(fresh.rows[0].values(), [Value::Integer(rebound_left), Value::Integer(rebound_right), Value::Integer(1)]);

            db.execute_batch("CREATE TABLE aux.extra(id INTEGER PRIMARY KEY)").unwrap();
            assert_eq!(legacy.step().unwrap_err().code, ErrorCode::Schema);
            assert_eq!(legacy.reset().unwrap_err().code, ErrorCode::Schema);
            read(&mut modern, rebound_left, rebound_right, 1);
            legacy.finalize().unwrap();

            db.execute_batch("CREATE TABLE aux.another(id INTEGER PRIMARY KEY)").unwrap();
            read(&mut modern, rebound_left, rebound_right, later_reprepares);
            modern.finalize().unwrap();
            assert!(db.query("PRAGMA main.foreign_key_check", &[]).unwrap().rows.is_empty());
        }
    }
}

#[test]
fn group65_fk_sibling_no_action_keeps_counter_during_cascade_and_repair() {
    use sqliters::types::extended::SQLITE_CONSTRAINT_FOREIGNKEY;

    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA encoding='{encoding}';
             PRAGMA foreign_keys=ON;
             CREATE TABLE parent(k TEXT PRIMARY KEY) WITHOUT ROWID;
             CREATE TABLE numeric_child(id INTEGER PRIMARY KEY,k INTEGER
                 REFERENCES parent(k) ON DELETE NO ACTION DEFERRABLE INITIALLY DEFERRED);
             CREATE TABLE text_child(id INTEGER PRIMARY KEY,k TEXT
                 REFERENCES parent(k) ON DELETE CASCADE DEFERRABLE INITIALLY DEFERRED);
             INSERT INTO parent VALUES('007'),('7');
             INSERT INTO numeric_child VALUES(1,7);
             INSERT INTO text_child VALUES(2,'007');",
        ))
        .unwrap();

        let mut restore = db.prepare("INSERT INTO parent VALUES('007')").unwrap();
        db.execute_batch("BEGIN; DELETE FROM parent WHERE k='007';")
            .unwrap();
        assert_eq!(
            db.query("SELECT count(*) FROM text_child", &[]).unwrap().rows[0].get_i64(0),
            Some(0)
        );
        assert_eq!(
            db.execute("COMMIT").unwrap_err().extended_code,
            SQLITE_CONSTRAINT_FOREIGNKEY
        );
        assert!(!db.is_autocommit());
        assert!(matches!(restore.step().unwrap(), StepResult::Done));
        db.execute("COMMIT").unwrap();
        assert!(
            db.query("PRAGMA foreign_key_check", &[])
                .unwrap()
                .rows
                .is_empty()
        );
    }
}

#[test]
fn group64_named_topn_filter_rebinds_window_and_preserves_callback_contract() {
    use sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_SORT;

    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        for (table, order) in [
            ("(id INTEGER PRIMARY KEY,v TEXT,bucket INTEGER)", "id DESC"),
            ("(v TEXT,id INTEGER,bucket INTEGER,PRIMARY KEY(id DESC)) WITHOUT ROWID", "id DESC"),
            ("(v TEXT,id INTEGER,bucket INTEGER,PRIMARY KEY(bucket DESC,id)) WITHOUT ROWID", "bucket DESC,id DESC"),
        ] {
            let db = Connection::open_in_memory().unwrap();
            db.execute_batch(&format!(
                "PRAGMA encoding='{encoding}'; PRAGMA temp_store=FILE; PRAGMA threads=8;
                 CREATE TABLE items{table};
                 WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<12)
                 INSERT INTO items(id,v,bucket) SELECT x,printf('%02d',x%3),x%5 FROM n;"
            )).unwrap();
            let caller = std::thread::current().id();
            let calls = Arc::new(AtomicUsize::new(0));
            let observed = Arc::clone(&calls);
            db.register_collation("app_nocase", move |left, right| {
                assert_eq!(std::thread::current().id(), caller);
                observed.fetch_add(1, AtomicOrdering::Relaxed);
                right.cmp(left)
            }).unwrap();
            let sql = format!("SELECT id FROM items WHERE id>=?1 ORDER BY v COLLATE APP_NOCASE NULLS LAST,{order} LIMIT ?2 OFFSET ?3");
            let mut statement = db.prepare(&sql).unwrap();
            statement.bind(1, 4).unwrap().bind(2, Value::Null).unwrap().bind(3, 0).unwrap();
            let mismatch = statement.step().unwrap_err();
            assert_eq!((mismatch.extended_code, mismatch.message.as_str()), (20, "datatype mismatch"));
            assert_eq!(statement.reset().unwrap_err(), mismatch);
            statement.bind(2, 0).unwrap().bind(3, Value::Null).unwrap();
            assert!(matches!(statement.step().unwrap(), StepResult::Done));
            assert_eq!(calls.load(AtomicOrdering::Relaxed), 0);
            assert_eq!(statement.machine_stmt_status(SQLITE_STMTSTATUS_SORT, false), 0);
            statement.reset().unwrap();

            statement.bind(2, 3).unwrap().bind(3, 1).unwrap();
            let mut expected: Vec<_> = (4..=12).collect();
            expected.sort_by_key(|&id| std::cmp::Reverse((
                id % 3, if order.starts_with("bucket") { id % 5 } else { 0 }, id,
            )));
            for &id in &expected[1..4] {
                let StepResult::Row(row) = statement.step().unwrap() else {
                    panic!("expected a limited row for {encoding}/{order}");
                };
                assert_eq!(row.get_i64(0), Some(id));
            }
            assert!(matches!(statement.step().unwrap(), StepResult::Done));
            assert_eq!(statement.machine_stmt_status(SQLITE_STMTSTATUS_SORT, true), 1);
            assert!(calls.load(AtomicOrdering::Relaxed) > 0);
            statement.reset().unwrap();

            let failure = SqliteError::new(ErrorCode::Error, "ordinary WHERE LIMIT comparator error");
            let callback_error = failure.clone();
            db.register_fallible_collation("APP_NOCASE", move |_, _| {
                assert_eq!(std::thread::current().id(), caller);
                Err(callback_error.clone())
            }).unwrap();
            assert_eq!(statement.step().unwrap_err(), failure);
            assert_eq!(statement.reset().unwrap_err(), failure);
        }
    }
}

#[test]
fn group65_left_join_keeps_its_nullable_source_until_reprepare() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        for (parent, initial, rebound) in [
            (1, Value::Integer(201), Value::Null),
            (2, Value::Null, Value::Integer(106)),
        ] {
            let db = Connection::open_in_memory().unwrap();
            db.execute_batch(&format!(
                "PRAGMA encoding='{encoding}'; PRAGMA foreign_keys=ON;
                 CREATE TABLE main.parent(id INTEGER PRIMARY KEY);
                 CREATE TABLE main.child(id INTEGER PRIMARY KEY,p INTEGER REFERENCES parent);
                 INSERT INTO main.parent VALUES(1); INSERT INTO main.child VALUES(1,1);
                 ATTACH ':memory:' AS aux;
                 CREATE TABLE aux.src_left(id INTEGER PRIMARY KEY,p INTEGER,marker INTEGER);
                 CREATE TABLE aux.src_right(id INTEGER PRIMARY KEY,marker INTEGER);
                 INSERT INTO aux.src_left VALUES(1,{parent},202); INSERT INTO aux.src_right VALUES(1,201);",
            )).unwrap();
            let sql = "SELECT l.marker,r.marker AS right_marker,length(?1)
                       FROM aux.src_left AS l LEFT JOIN src_right AS r ON l.p=r.id WHERE l.id=1";
            let mut legacy = db.prepare_v1(sql).unwrap();
            let mut modern = db.prepare(sql).unwrap();
            let columns = ["marker", "right_marker", "length(?1)"];
            for stmt in [&mut legacy, &mut modern] {
                stmt.bind_text(1, "猫").unwrap();
                assert_eq!(stmt.column_names(), columns);
            }
            let read = |stmt: &mut sqliters::Statement, marker: &Value, reprepares| {
                let StepResult::Row(row) = stmt.step().unwrap() else {
                    panic!("expected a row from LEFT JOIN");
                };
                assert_eq!(row.values(), [Value::Integer(202), marker.clone(), Value::Integer(1)]);
                stmt.reset().unwrap();
                assert_eq!(stmt.c_reprepare_status().0, reprepares);
                assert_eq!(stmt.column_names(), columns);
                assert_eq!(stmt.sql(), sql);
            };

            db.execute_batch(
                "CREATE TABLE main.src_right(id INTEGER PRIMARY KEY,marker INTEGER);
                 INSERT INTO main.src_right VALUES(2,106);",
            ).unwrap();
            read(&mut legacy, &initial, 0);
            read(&mut modern, &initial, 0);
            let fresh = db.query(sql, &[Value::Text("猫".to_owned())]).unwrap();
            assert_eq!(fresh.rows[0].values(), [Value::Integer(202), rebound.clone(), Value::Integer(1)]);

            db.execute_batch("ALTER TABLE aux.src_right ADD COLUMN note TEXT").unwrap();
            assert_eq!(legacy.step().unwrap_err().code, ErrorCode::Schema);
            assert_eq!(legacy.reset().unwrap_err().code, ErrorCode::Schema);
            read(&mut modern, &rebound, 1);
            legacy.finalize().unwrap();
            modern.finalize().unwrap();
            assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
        }
    }
}

#[test]
fn group65_right_full_join_keep_outer_sources_until_reprepare() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        for kind in ["RIGHT", "FULL"] {
            for parent in [1, 2] {
                let db = Connection::open_in_memory().unwrap();
                db.execute_batch(&format!(
                    "PRAGMA encoding='{encoding}'; PRAGMA foreign_keys=ON;
                     CREATE TABLE main.parent(id INTEGER PRIMARY KEY);
                     CREATE TABLE main.child(id INTEGER PRIMARY KEY,p INTEGER REFERENCES parent);
                     INSERT INTO main.parent VALUES(1); INSERT INTO main.child VALUES(1,1);
                     ATTACH ':memory:' AS aux;
                     CREATE TABLE aux.src_left(id INTEGER PRIMARY KEY,p INTEGER,marker INTEGER);
                     CREATE TABLE aux.src_right(id INTEGER PRIMARY KEY,marker INTEGER);
                     INSERT INTO aux.src_left VALUES(1,{parent},202); INSERT INTO aux.src_right VALUES(1,201);",
                )).unwrap();
                let sql = format!(
                    "SELECT l.marker,r.marker AS right_marker,length(?1)
                     FROM aux.src_left AS l {kind} JOIN src_right AS r ON l.p=r.id",
                );
                let mut legacy = db.prepare_v1(&sql).unwrap();
                let mut modern = db.prepare(&sql).unwrap();
                let columns = ["marker", "right_marker", "length(?1)"];
                for stmt in [&mut legacy, &mut modern] {
                    stmt.bind_text(1, "猫").unwrap();
                    assert_eq!(stmt.column_names(), columns);
                }
                let read = |stmt: &mut sqliters::Statement, right_id, right_marker, reprepares| {
                    let mut expected = if parent == right_id {
                        vec![[Value::Integer(202), Value::Integer(right_marker), Value::Integer(1)]]
                    } else {
                        let mut rows = vec![[Value::Null, Value::Integer(right_marker), Value::Integer(1)]];
                        if kind == "FULL" {
                            rows.push([Value::Integer(202), Value::Null, Value::Integer(1)]);
                        }
                        rows
                    };
                    while let StepResult::Row(row) = stmt.step().unwrap() {
                        let index = expected.iter().position(|values| row.values() == values)
                            .expect("expected joined row");
                        expected.swap_remove(index);
                    }
                    assert!(expected.is_empty());
                    stmt.reset().unwrap();
                    assert_eq!(stmt.c_reprepare_status().0, reprepares);
                    assert_eq!(stmt.column_names(), columns);
                    assert_eq!(stmt.sql(), sql);
                };

                db.execute_batch(
                    "CREATE TABLE main.src_right(id INTEGER PRIMARY KEY,marker INTEGER);
                     INSERT INTO main.src_right VALUES(2,106);",
                ).unwrap();
                read(&mut legacy, 1, 201, 0);
                read(&mut modern, 1, 201, 0);

                db.execute_batch("ALTER TABLE aux.src_right ADD COLUMN note TEXT").unwrap();
                assert_eq!(legacy.step().unwrap_err().code, ErrorCode::Schema);
                assert_eq!(legacy.reset().unwrap_err().code, ErrorCode::Schema);
                read(&mut modern, 2, 106, 1);
                legacy.finalize().unwrap();
                modern.finalize().unwrap();
                assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
            }
        }
    }
}

#[test]
fn group65_fk_sibling_restrict_uses_defer_foreign_keys_at_prepare() {
    use sqliters::types::extended::{SQLITE_CONSTRAINT_FOREIGNKEY, SQLITE_CONSTRAINT_TRIGGER};

    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        for defer in [false, true] {
            let db = Connection::open_in_memory().unwrap();
            db.execute_batch(&format!(
                "PRAGMA encoding='{encoding}';
                 PRAGMA foreign_keys=ON;
                 CREATE TABLE parent(k TEXT PRIMARY KEY) WITHOUT ROWID;
                 CREATE TABLE numeric_child(id INTEGER PRIMARY KEY,k INTEGER
                     REFERENCES parent(k) ON DELETE RESTRICT DEFERRABLE INITIALLY DEFERRED);
                 CREATE TABLE text_child(id INTEGER PRIMARY KEY,k TEXT
                     REFERENCES parent(k) ON DELETE CASCADE DEFERRABLE INITIALLY DEFERRED);
                 INSERT INTO parent VALUES('007'),('7');
                 INSERT INTO numeric_child VALUES(1,7);
                 INSERT INTO text_child VALUES(2,'007');",
            ))
            .unwrap();
            db.execute_batch("BEGIN").unwrap();
            let delete = "DELETE FROM parent WHERE k='007'";
            if defer {
                db.execute_batch("PRAGMA defer_foreign_keys=ON").unwrap();
                db.execute(delete).unwrap();
                assert_eq!(
                    db.execute("COMMIT").unwrap_err().extended_code,
                    SQLITE_CONSTRAINT_FOREIGNKEY
                );
                db.execute("INSERT INTO parent VALUES('007')").unwrap();
            } else {
                assert_eq!(
                    db.execute(delete).unwrap_err().extended_code,
                    SQLITE_CONSTRAINT_TRIGGER
                );
            }
            db.execute("COMMIT").unwrap();
            assert_eq!(
                db.query("SELECT count(*) FROM text_child", &[])
                    .unwrap()
                    .rows[0]
                    .get_i64(0),
                Some(i64::from(!defer))
            );
            assert!(
                db.query("PRAGMA foreign_key_check", &[])
                    .unwrap()
                    .rows
                    .is_empty()
            );
        }
    }
}

#[test]
fn group64_two_named_sort_collations_follow_worker_and_topn_lifecycle() {
    use sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_SORT;

    for (encoding, width) in [("UTF-8", 1550), ("UTF-16le", 775), ("UTF-16be", 775)] {
        for (table, order) in [
            ("(id INTEGER PRIMARY KEY,v TEXT,w TEXT,bucket INTEGER)", "id DESC"),
            ("(v TEXT,w TEXT,id INTEGER,bucket INTEGER,PRIMARY KEY(id DESC)) WITHOUT ROWID", "id DESC"),
            ("(v TEXT,w TEXT,id INTEGER,bucket INTEGER,PRIMARY KEY(bucket DESC,id)) WITHOUT ROWID", "bucket DESC,id DESC"),
        ] {
            let db = Connection::open_in_memory().unwrap();
            db.execute_batch(&format!(
                "PRAGMA page_size=512; PRAGMA encoding='{encoding}'; PRAGMA cache_size=1;
                 PRAGMA temp_store=FILE; PRAGMA threads=2; CREATE TABLE items{table};
                 WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<52)
                 INSERT INTO items(id,v,w,bucket) SELECT x,
                    printf('%02d',x%4)||substr(hex(zeroblob(900)),1,{width}-2),
                    printf('%02d',(x/4)%3)||substr(hex(zeroblob(900)),1,{width}-2),x%5 FROM n;"
            )).unwrap();
            let caller = std::thread::current().id();
            let worker_calls = Arc::new([AtomicUsize::new(0), AtomicUsize::new(0)]);
            for (slot, name) in ["app_first", "app_second"].into_iter().enumerate() {
                let observed = Arc::clone(&worker_calls);
                db.register_collation(name, move |left, right| {
                    if std::thread::current().id() != caller {
                        observed[slot].fetch_add(1, AtomicOrdering::Relaxed);
                    }
                    if slot == 0 { right.cmp(left) } else { left.cmp(right) }
                }).unwrap();
            }
            let sql = format!(
                "SELECT id FROM items ORDER BY v COLLATE APP_FIRST NULLS LAST,w COLLATE APP_SECOND DESC NULLS FIRST,{order}"
            );
            let mut expected: Vec<_> = (1..=52).collect();
            expected.sort_by_key(|&id| std::cmp::Reverse((
                id % 4, (id / 4) % 3, if order.starts_with("bucket") { id % 5 } else { 0 }, id,
            )));
            let mut full = db.prepare(&sql).unwrap();
            let StepResult::Row(first) = full.step().unwrap() else { panic!("missing sorted row"); };
            assert_eq!(first.get_i64(0), Some(expected[0]));
            assert_eq!(full.machine_stmt_status(SQLITE_STMTSTATUS_SORT, false), 1);
            full.reset().unwrap();
            let workers = worker_calls.each_ref().map(|count| count.load(AtomicOrdering::Relaxed));
            assert!(workers.into_iter().all(|count| count > 0), "{encoding}/{order}/{workers:?}");

            let mut topn = db.prepare(&format!("{sql} LIMIT ?1 OFFSET ?2")).unwrap();
            topn.bind(1, 0).unwrap().bind(2, Value::Null).unwrap();
            assert!(matches!(topn.step().unwrap(), StepResult::Done));
            assert_eq!(topn.machine_stmt_status(SQLITE_STMTSTATUS_SORT, false), 0);
            topn.reset().unwrap();
            topn.bind(1, 7).unwrap().bind(2, 2).unwrap();
            for &id in &expected[2..9] {
                let StepResult::Row(row) = topn.step().unwrap() else { panic!("missing top-N row"); };
                assert_eq!(row.get_i64(0), Some(id));
            }
            assert!(matches!(topn.step().unwrap(), StepResult::Done));
            assert_eq!(topn.machine_stmt_status(SQLITE_STMTSTATUS_SORT, false), 1);
            assert_eq!(worker_calls.each_ref().map(|count| count.load(AtomicOrdering::Relaxed)), workers);
            topn.reset().unwrap();

            let failure = SqliteError::new(ErrorCode::Error, "ordinary second sort collation error");
            let returned = failure.clone();
            db.register_fallible_collation("APP_SECOND", move |_, _| {
                assert_eq!(std::thread::current().id(), caller);
                Err(returned.clone())
            }).unwrap();
            assert_eq!(full.step().unwrap_err(), failure);
            assert_eq!(full.reset().unwrap_err(), failure);
            assert_eq!(topn.step().unwrap_err(), failure);
            assert_eq!(topn.reset().unwrap_err(), failure);
        }
    }
}

#[test]
fn group65_three_table_inner_join_tracks_its_resolved_schemas() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        for (middle, right, shadow, rebound) in [
            ("src_middle", "aux.src_right", "src_middle", [201, 501, 203]),
            ("aux.src_middle", "src_right", "src_right", [201, 202, 501]),
        ] {
            let db = Connection::open_in_memory().unwrap();
            db.execute_batch(&format!(
                "PRAGMA encoding='{encoding}'; PRAGMA foreign_keys=ON;
                 CREATE TABLE main.parent(id INTEGER PRIMARY KEY);
                 CREATE TABLE main.child(id INTEGER PRIMARY KEY,p INTEGER REFERENCES parent);
                 INSERT INTO main.parent VALUES(1); INSERT INTO main.child VALUES(1,1);
                 ATTACH ':memory:' AS aux; ATTACH ':memory:' AS other;",
            )).unwrap();
            for (table, marker) in [("src_left", 201), ("src_middle", 202), ("src_right", 203)] {
                db.execute_batch(&format!(
                    "CREATE TABLE aux.{table}(id INTEGER PRIMARY KEY,p INTEGER,marker INTEGER);
                     INSERT INTO aux.{table} VALUES(1,1,{marker});",
                )).unwrap();
            }
            let sql = format!(
                "SELECT l.marker,m.marker AS middle_marker,r.marker AS right_marker,length(?1)
                 FROM aux.src_left AS l JOIN {middle} AS m ON l.p=m.id
                 JOIN {right} AS r ON m.p=r.id",
            );
            let mut legacy = db.prepare_v1(&sql).unwrap();
            let mut modern = db.prepare(&sql).unwrap();
            for stmt in [&mut legacy, &mut modern] {
                stmt.bind_text(1, "猫").unwrap();
            }
            let read = |stmt: &mut sqliters::Statement, markers: [i64; 3], reprepares| {
                let StepResult::Row(row) = stmt.step().unwrap() else {
                    panic!("expected an INNER JOIN row");
                };
                assert_eq!(row.values(), [
                    Value::Integer(markers[0]), Value::Integer(markers[1]),
                    Value::Integer(markers[2]), Value::Integer(1),
                ]);
                assert_eq!(stmt.step().unwrap(), StepResult::Done);
                stmt.reset().unwrap();
                assert_eq!(stmt.c_reprepare_status().0, reprepares);
                assert_eq!(stmt.column_names(), ["marker", "middle_marker", "right_marker", "length(?1)"]);
                assert_eq!(stmt.sql(), sql);
            };

            db.execute_batch(&format!(
                "CREATE TABLE other.extra(id INTEGER PRIMARY KEY);
                 CREATE TABLE main.{shadow}(id INTEGER PRIMARY KEY,p INTEGER,marker INTEGER);
                 INSERT INTO main.{shadow} VALUES(1,1,501);",
            )).unwrap();
            read(&mut legacy, [201, 202, 203], 0);
            read(&mut modern, [201, 202, 203], 0);

            db.execute_batch("ALTER TABLE aux.src_left ADD COLUMN note TEXT").unwrap();
            assert_eq!(legacy.step().unwrap_err().code, ErrorCode::Schema);
            assert_eq!(legacy.reset().unwrap_err().code, ErrorCode::Schema);
            read(&mut modern, rebound, 1);
            legacy.finalize().unwrap();

            db.execute_batch("CREATE TABLE main.extra(id INTEGER PRIMARY KEY)").unwrap();
            read(&mut modern, rebound, 2);
            modern.finalize().unwrap();
            assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
        }
    }
}

#[test]
fn group65_fk_action_keeps_a_childs_separate_immediate_reference() {
    use sqliters::types::extended::SQLITE_CONSTRAINT_FOREIGNKEY;

    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA encoding='{encoding}';
             PRAGMA foreign_keys=ON;
             CREATE TABLE parent(k TEXT PRIMARY KEY) WITHOUT ROWID;
             CREATE TABLE owner(id INTEGER PRIMARY KEY);
             CREATE TABLE child(id INTEGER PRIMARY KEY,
                 k INTEGER REFERENCES parent(k)
                   ON UPDATE CASCADE DEFERRABLE INITIALLY DEFERRED,
                 owner_id INTEGER NOT NULL REFERENCES owner(id));
             INSERT INTO parent VALUES('007'),('7');
             INSERT INTO owner VALUES(11);
             INSERT INTO child VALUES(1,7,11);",
        ))
        .unwrap();
        let keys = || {
            let rows = db.query("SELECT k,owner_id FROM child", &[]).unwrap().rows;
            (rows[0].get_i64(0), rows[0].get_i64(1))
        };

        db.execute_batch("BEGIN").unwrap();
        db.execute("UPDATE parent SET k='8' WHERE k='007'").unwrap();
        assert_eq!(keys(), (Some(8), Some(11)));
        assert_eq!(
            db.execute("COMMIT").unwrap_err().extended_code,
            SQLITE_CONSTRAINT_FOREIGNKEY
        );
        db.execute_batch("ROLLBACK").unwrap();
        assert_eq!(keys(), (Some(7), Some(11)));
        db.execute("UPDATE parent SET k='8' WHERE k='7'").unwrap();
        assert_eq!(keys(), (Some(8), Some(11)));
        assert!(
            db.query("PRAGMA foreign_key_check", &[])
                .unwrap()
                .rows
                .is_empty()
        );
    }
}

#[test]
fn group65_three_table_inner_join_preserves_three_schema_bindings() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA encoding='{encoding}'; PRAGMA foreign_keys=ON;
             CREATE TABLE parent(id INTEGER PRIMARY KEY);
             CREATE TABLE child(id INTEGER PRIMARY KEY,p INTEGER REFERENCES parent);
             INSERT INTO parent VALUES(1); INSERT INTO child VALUES(1,1);
             ATTACH ':memory:' AS aux; ATTACH ':memory:' AS other; ATTACH ':memory:' AS third;
             CREATE TABLE aux.src_left(id INTEGER PRIMARY KEY,p INTEGER,marker INTEGER);
             CREATE TABLE other.src_middle(id INTEGER PRIMARY KEY,p INTEGER,marker INTEGER);
             CREATE TABLE third.src_right(id INTEGER PRIMARY KEY,p INTEGER,marker INTEGER);
             INSERT INTO aux.src_left VALUES(1,1,201);
             INSERT INTO other.src_middle VALUES(1,1,302);
             INSERT INTO third.src_right VALUES(1,1,NULL);"
        )).unwrap();
        let qualified_sql = "SELECT l.marker,m.marker AS middle_marker,r.marker AS right_marker,length(?1)
                             FROM aux.src_left AS l JOIN other.src_middle AS m ON l.p=m.id
                             JOIN third.src_right AS r ON m.p=r.id";
        let unqualified_sql = "SELECT l.marker,m.marker AS middle_marker,r.marker AS right_marker,length(?1)
                               FROM src_left AS l JOIN src_middle AS m ON l.p=m.id
                               JOIN src_right AS r ON m.p=r.id";
        let mut legacy = db.prepare_v1(qualified_sql).unwrap();
        let mut modern = db.prepare(unqualified_sql).unwrap();
        for stmt in [&mut legacy, &mut modern] {
            stmt.bind_text(1, "猫").unwrap();
        }
        let read = |stmt: &mut sqliters::Statement, markers: [i64; 2], reprepares, sql| {
            let StepResult::Row(row) = stmt.step().unwrap() else {
                panic!("expected an INNER JOIN row");
            };
            assert_eq!(row.values(), [
                Value::Integer(markers[0]), Value::Integer(markers[1]), Value::Null, Value::Integer(1),
            ]);
            assert_eq!(stmt.step().unwrap(), StepResult::Done);
            stmt.reset().unwrap();
            assert_eq!(stmt.c_reprepare_status().0, reprepares);
            assert_eq!(stmt.column_names(), ["marker", "middle_marker", "right_marker", "length(?1)"]);
            assert_eq!(stmt.sql(), sql);
        };

        db.execute_batch(
            "CREATE TABLE main.src_left(id INTEGER PRIMARY KEY,p INTEGER,marker INTEGER);
             CREATE TABLE main.src_middle(id INTEGER PRIMARY KEY,p INTEGER,marker INTEGER);
             INSERT INTO main.src_left VALUES(1,1,501);
             INSERT INTO main.src_middle VALUES(1,1,502);"
        ).unwrap();
        read(&mut legacy, [201, 302], 0, qualified_sql);
        read(&mut modern, [201, 302], 0, unqualified_sql);

        db.execute_batch("ALTER TABLE third.src_right ADD COLUMN note TEXT").unwrap();
        assert_eq!(legacy.step().unwrap_err().code, ErrorCode::Schema);
        assert_eq!(legacy.reset().unwrap_err().code, ErrorCode::Schema);
        legacy.finalize().unwrap();
        read(&mut modern, [501, 502], 1, unqualified_sql);

        db.execute_batch("CREATE TABLE aux.extra(id INTEGER PRIMARY KEY)").unwrap();
        read(&mut modern, [501, 502], 1, unqualified_sql);
        db.execute_batch("ALTER TABLE third.src_right ADD COLUMN active INTEGER").unwrap();
        read(&mut modern, [501, 502], 2, unqualified_sql);
        modern.finalize().unwrap();
        assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
    }
}

#[test]
fn group64_mixed_sort_keeps_stock_and_named_comparators_in_their_slots() {
    use sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_SORT;

    for (encoding, width) in [("UTF-8", 1550), ("UTF-16le", 775), ("UTF-16be", 775)] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA page_size=512; PRAGMA encoding='{encoding}'; PRAGMA cache_size=1;
             PRAGMA temp_store=FILE; PRAGMA threads=2;
             CREATE TABLE items(v TEXT,w TEXT,s TEXT,id INTEGER,bucket INTEGER,
                                PRIMARY KEY(bucket DESC,id)) WITHOUT ROWID;
             WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<52)
             INSERT INTO items SELECT
                printf('%02d',x%4)||substr(hex(zeroblob(900)),1,{width}-2),
                printf('%02d',(x/4)%3)||substr(hex(zeroblob(900)),1,{width}-2),
                CASE (x/12)%4 WHEN 0 THEN 'A' WHEN 1 THEN 'a' WHEN 2 THEN 'A ' ELSE 'b' END,
                x,x%5 FROM n;"
        )).unwrap();
        let caller = std::thread::current().id();
        let worker_calls = Arc::new([AtomicUsize::new(0), AtomicUsize::new(0)]);
        for (slot, name) in ["app_first", "app_second"].into_iter().enumerate() {
            let observed = Arc::clone(&worker_calls);
            db.register_collation(name, move |left, right| {
                if std::thread::current().id() != caller {
                    observed[slot].fetch_add(1, AtomicOrdering::Relaxed);
                }
                if slot == 0 { right.cmp(left) } else { left.cmp(right) }
            }).unwrap();
        }
        let calls = || worker_calls.each_ref().map(|count| count.load(AtomicOrdering::Relaxed));
        let mut last_sql = String::new();
        for position in 0..3 {
            let mut fields = vec!["v COLLATE APP_FIRST NULLS LAST", "w COLLATE APP_SECOND DESC NULLS FIRST"];
            fields.insert(position, "s COLLATE NOCASE NULLS LAST");
            let sql = format!("SELECT id FROM items ORDER BY {},bucket DESC,id DESC", fields.join(","));
            let mut expected: Vec<i64> = (1..=52).collect();
            expected.sort_by_key(|&id| {
                let stock = match (id / 12) % 4 { 0 | 1 => 0, 2 => 1, _ => 2 };
                let first = -(id % 4);
                let second = -((id / 4) % 3);
                let prefix = match position {
                    0 => [stock, first, second],
                    1 => [first, stock, second],
                    _ => [first, second, stock],
                };
                (prefix, -(id % 5), -id)
            });
            let before_workers = calls();
            let mut full = db.prepare(&sql).unwrap();
            let StepResult::Row(first) = full.step().unwrap() else { panic!("missing mixed sorted row"); };
            assert_eq!(first.get_i64(0), Some(expected[0]));
            assert_eq!(full.machine_stmt_status(SQLITE_STMTSTATUS_SORT, false), 1);
            full.reset().unwrap();
            let after_workers = calls();
            assert!(after_workers.into_iter().zip(before_workers).all(|(after, before)| after > before));

            let mut topn = db.prepare(&format!("{sql} LIMIT 7 OFFSET 2")).unwrap();
            for &id in &expected[2..9] {
                let StepResult::Row(row) = topn.step().unwrap() else { panic!("missing mixed top-N row"); };
                assert_eq!(row.get_i64(0), Some(id));
            }
            assert!(matches!(topn.step().unwrap(), StepResult::Done));
            assert_eq!(topn.machine_stmt_status(SQLITE_STMTSTATUS_SORT, false), 1);
            assert_eq!(calls(), after_workers);
            last_sql = sql;
        }
        let mut held = db.prepare(&last_sql).unwrap();
        assert!(matches!(held.step().unwrap(), StepResult::Row(_)));
        held.reset().unwrap();
        let workers_before_replacement = calls();
        db.register_fallible_collation("NOCASE", move |left, right| {
            assert_eq!(std::thread::current().id(), caller);
            Ok(right.cmp(left))
        }).unwrap();
        assert!(matches!(held.step().unwrap(), StepResult::Row(_)));
        held.reset().unwrap();
        assert_eq!(calls(), workers_before_replacement);
    }
}

#[test]
fn group65_three_table_left_inner_join_preserves_null_extension_until_reprepare() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        for (middle_join, right_join, right_key, nullable) in [
            ("LEFT JOIN", "JOIN", "l.p", 1),
            ("JOIN", "LEFT JOIN", "m.p", 2),
        ] {
            let db = Connection::open_in_memory().unwrap();
            db.execute_batch(&format!(
                "PRAGMA encoding='{encoding}'; PRAGMA foreign_keys=ON;
                 ATTACH ':memory:' AS aux; ATTACH ':memory:' AS other; ATTACH ':memory:' AS third;
                 CREATE TABLE parent(id INTEGER PRIMARY KEY);
                 CREATE TABLE child(id INTEGER PRIMARY KEY,p INTEGER REFERENCES parent);
                 INSERT INTO parent VALUES(1); INSERT INTO child VALUES(1,1);"
            )).unwrap();
            for (index, (schema, table)) in [("aux", "l"), ("other", "m"), ("third", "r")].into_iter().enumerate() {
                let marker = [201, 302, 403][index];
                db.execute_batch(&format!(
                    "CREATE TABLE {schema}.{table}(id INTEGER PRIMARY KEY,p INTEGER,marker INTEGER);
                     INSERT INTO {schema}.{table} VALUES(1,1,{marker});"
                )).unwrap();
                if index != nullable {
                    db.execute_batch(&format!("INSERT INTO {schema}.{table} VALUES(2,2,{})", 1000 + marker)).unwrap();
                }
            }
            let sql = format!("SELECT l.marker,m.marker AS middle_marker,r.marker AS right_marker,length(?1)
                               FROM l {middle_join} m ON l.p=m.id {right_join} r ON {right_key}=r.id");
            let mut legacy = db.prepare_v1(&sql).unwrap();
            let mut modern = db.prepare(&sql).unwrap();
            for stmt in [&mut legacy, &mut modern] {
                stmt.bind_text(1, "猫").unwrap();
            }
            let read = |stmt: &mut sqliters::Statement, markers: [i64; 3], extended, reprepares| {
                let mut rows = Vec::new();
                while let StepResult::Row(row) = stmt.step().unwrap() {
                    rows.push(row.values().to_vec());
                }
                rows.sort_by_key(|row| match row[0] {
                    Value::Integer(marker) => marker,
                    _ => panic!("expected an integer row marker"),
                });
                let mut expected = [markers.to_vec(), markers.map(|marker| marker + 1000).to_vec()]
                    .map(|row| row.into_iter().map(Value::Integer).collect::<Vec<_>>());
                if extended {
                    expected[1][nullable] = Value::Null;
                }
                for row in &mut expected {
                    row.push(Value::Integer(1));
                }
                assert_eq!(rows, expected);
                stmt.reset().unwrap();
                assert_eq!(stmt.c_reprepare_status().0, reprepares);
                assert_eq!(stmt.column_names(), ["marker", "middle_marker", "right_marker", "length(?1)"]);
                assert_eq!(stmt.sql(), sql);
            };

            for (name, marker) in [("l", 501), ("m", 502), ("r", 503)] {
                db.execute_batch(&format!(
                    "CREATE TABLE main.{name}(id INTEGER PRIMARY KEY,p INTEGER,marker INTEGER);
                     INSERT INTO main.{name} VALUES(1,1,{marker}),(2,2,{});", 1000 + marker,
                )).unwrap();
            }
            read(&mut legacy, [201, 302, 403], true, 0);
            read(&mut modern, [201, 302, 403], true, 0);

            db.execute_batch("ALTER TABLE other.m ADD COLUMN note TEXT").unwrap();
            assert_eq!(legacy.step().unwrap_err().code, ErrorCode::Schema);
            assert_eq!(legacy.reset().unwrap_err().code, ErrorCode::Schema);
            legacy.finalize().unwrap();
            read(&mut modern, [501, 502, 503], false, 1);
            db.execute_batch("CREATE TABLE aux.extra(id INTEGER PRIMARY KEY)").unwrap();
            read(&mut modern, [501, 502, 503], false, 1);
            modern.finalize().unwrap();
            assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
        }
    }
}

#[test]
fn group65_fk_action_preserves_a_separate_deferred_owner_repair() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA encoding='{encoding}';
             PRAGMA foreign_keys=ON;
             CREATE TABLE parent(k TEXT PRIMARY KEY) WITHOUT ROWID;
             CREATE TABLE owner(id INTEGER PRIMARY KEY);
             CREATE TABLE child(id INTEGER PRIMARY KEY,
                 k INTEGER REFERENCES parent(k) ON DELETE CASCADE ON UPDATE CASCADE
                     DEFERRABLE INITIALLY DEFERRED,
                 owner_id INTEGER REFERENCES owner(id) DEFERRABLE INITIALLY DEFERRED);
             INSERT INTO parent VALUES('007'),('7');
             INSERT INTO owner VALUES(1);
             INSERT INTO child VALUES(1,7,1);",
        ))
        .unwrap();
        db.execute_batch(
            "BEGIN;
             UPDATE owner SET id=2 WHERE id=1;
             UPDATE parent SET k='8' WHERE k='7';
             UPDATE owner SET id=1 WHERE id=2;
             COMMIT;",
        )
        .unwrap();
        let rows = db.query("SELECT k,owner_id FROM child", &[]).unwrap().rows;
        assert_eq!(rows[0].get_i64(0), Some(8));
        assert_eq!(rows[0].get_i64(1), Some(1));
        db.execute_batch(
            "INSERT INTO parent VALUES('7');
             INSERT INTO child VALUES(2,7,1),(3,7,1);
             BEGIN;
             UPDATE owner SET id=2 WHERE id=1;
             DELETE FROM parent WHERE k='007';
             UPDATE owner SET id=1 WHERE id=2;",
        )
        .unwrap();
        assert_eq!(db.execute_batch("COMMIT").unwrap_err().extended_code, 787);
        db.execute_batch("ROLLBACK").unwrap();
        let rows = db.query("SELECT k FROM child ORDER BY id", &[]).unwrap().rows;
        assert_eq!(
            rows.iter().map(|row| row.get_i64(0)).collect::<Vec<_>>(),
            [Some(8), Some(7), Some(7)]
        );
        assert!(
            db.query("PRAGMA foreign_key_check", &[])
                .unwrap()
                .rows
                .is_empty()
        );
    }
}

#[test]
fn group65_four_table_inner_join_tracks_the_fourth_table_schema() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA encoding='{encoding}'; PRAGMA foreign_keys=ON;
             CREATE TABLE parent(id INTEGER PRIMARY KEY);
             CREATE TABLE child(id INTEGER PRIMARY KEY,p INTEGER REFERENCES parent);
             INSERT INTO parent VALUES(1); INSERT INTO child VALUES(1,1);
             ATTACH ':memory:' AS aux; ATTACH ':memory:' AS other; ATTACH ':memory:' AS third;"
        )).unwrap();
        for (schema, table, marker) in [("aux", "ta", 201), ("other", "tb", 302), ("aux", "tc", 203), ("third", "td", 404)] {
            db.execute_batch(&format!(
                "CREATE TABLE {schema}.{table}(id INTEGER PRIMARY KEY,p INTEGER,marker INTEGER);
                 INSERT INTO {schema}.{table} VALUES(1,1,{marker});"
            )).unwrap();
        }
        let sql = "SELECT a.marker,b.marker AS second_marker,c.marker AS third_marker,d.marker+length(?1) AS fourth_marker
                   FROM aux.ta AS a JOIN other.tb AS b ON a.p=b.id
                   JOIN aux.tc AS c ON b.p=c.id JOIN td AS d ON c.p=d.id";
        let mut legacy = db.prepare_v1(sql).unwrap();
        let mut modern = db.prepare(sql).unwrap();
        for stmt in [&mut legacy, &mut modern] {
            stmt.bind_text(1, "猫").unwrap();
        }
        let read = |stmt: &mut sqliters::Statement, fourth, reprepares| {
            let StepResult::Row(row) = stmt.step().unwrap() else {
                panic!("expected an INNER JOIN row");
            };
            assert_eq!(row.values(), [201, 302, 203, fourth].map(Value::Integer));
            assert_eq!(stmt.step().unwrap(), StepResult::Done);
            stmt.reset().unwrap();
            assert_eq!(stmt.c_reprepare_status().0, reprepares);
            assert_eq!(stmt.column_names(), ["marker", "second_marker", "third_marker", "fourth_marker"]);
            assert_eq!(stmt.sql(), sql);
        };

        db.execute_batch(
            "CREATE TABLE main.td(id INTEGER PRIMARY KEY,p INTEGER,marker INTEGER);
             INSERT INTO main.td VALUES(1,1,504);"
        ).unwrap();
        read(&mut legacy, 405, 0);
        read(&mut modern, 405, 0);

        db.execute_batch("ALTER TABLE third.td ADD COLUMN note TEXT").unwrap();
        assert_eq!(legacy.step().unwrap_err().code, ErrorCode::Schema);
        assert_eq!(legacy.reset().unwrap_err().code, ErrorCode::Schema);
        legacy.finalize().unwrap();
        read(&mut modern, 505, 1);

        db.execute_batch("CREATE TABLE third.extra(id INTEGER PRIMARY KEY)").unwrap();
        read(&mut modern, 505, 1);
        db.execute_batch("ALTER TABLE other.tb ADD COLUMN note TEXT").unwrap();
        read(&mut modern, 505, 2);
        modern.finalize().unwrap();
        assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
    }
}

#[test]
fn group64_nocase_replacement_preserves_legacy_expiry_and_clears_sort_error() {
    check_builtin_replacement_expiry_and_sort_error("NOCASE");
}

#[test]
fn group64_rtrim_replacement_preserves_legacy_expiry_and_clears_sort_error() {
    check_builtin_replacement_expiry_and_sort_error("RTRIM");
}

fn check_builtin_replacement_expiry_and_sort_error(collation: &str) {
    use sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_SORT;

    for (encoding, width) in [("UTF-8", 1550), ("UTF-16le", 775), ("UTF-16be", 775)] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA page_size=512; PRAGMA encoding='{encoding}'; PRAGMA cache_size=1;
             PRAGMA temp_store=FILE; PRAGMA threads=2;
             CREATE TABLE items(v TEXT,w TEXT,s TEXT,id INTEGER,bucket INTEGER,
                                PRIMARY KEY(bucket DESC,id)) WITHOUT ROWID;
             WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<52)
             INSERT INTO items SELECT
                printf('%02d',x%4)||substr(hex(zeroblob(900)),1,{width}-2),
                printf('%02d',(x/4)%3)||substr(hex(zeroblob(900)),1,{width}-2),
                printf('%02d',x%5),x,x%5 FROM n;"
        )).unwrap();
        let other = if collation == "NOCASE" { "RTRIM" } else { "NOCASE" };
        db.register_collation(other, |left, right| left.cmp(right)).unwrap();
        db.register_collation("app_first", |left, right| right.cmp(left)).unwrap();
        db.register_collation("app_second", |left, right| left.cmp(right)).unwrap();
        let sql = format!("SELECT id FROM items ORDER BY s COLLATE {collation} NULLS LAST,
                   v COLLATE APP_FIRST NULLS LAST,w COLLATE APP_SECOND DESC NULLS FIRST,bucket DESC,id DESC");
        let mut legacy = db.prepare_v1(&sql).unwrap();
        let mut statement = db.prepare(&sql).unwrap();
        let original_thread = std::thread::current().id();
        let worker_calls = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&worker_calls);
        db.register_collation(collation, move |left, right| {
            if std::thread::current().id() != original_thread {
                observed.fetch_add(1, AtomicOrdering::Relaxed);
            }
            right.cmp(left)
        }).unwrap();

        let step = legacy.step().unwrap_err();
        assert_eq!((step.extended_code, step.message.as_str()), (1, "not an error"));
        let reset = legacy.reset().unwrap_err();
        assert_eq!((reset.extended_code, reset.message.as_str()), (17, "not an error"));
        legacy.finalize().unwrap();
        let expected = (1..=52).max_by_key(|&id| (id % 5, id % 4, (id / 4) % 3, id)).unwrap();
        let StepResult::Row(first) = statement.step().unwrap() else { panic!("missing NOCASE row"); };
        assert_eq!(first.get_i64(0), Some(expected));
        assert_eq!(statement.machine_stmt_status(SQLITE_STMTSTATUS_SORT, false), 1);
        statement.reset().unwrap();
        let worker_calls_before_error = worker_calls.load(AtomicOrdering::Relaxed);
        assert!(worker_calls_before_error > 0);

        let failure = SqliteError::new(ErrorCode::Error, format!("ordinary {collation} comparator error"));
        let returned = failure.clone();
        let seen = AtomicUsize::new(0);
        db.register_fallible_collation(&collation.to_ascii_lowercase(), move |left, right| {
            assert_eq!(std::thread::current().id(), original_thread);
            if seen.fetch_add(1, AtomicOrdering::Relaxed) == 1 { Err(returned.clone()) }
            else { Ok(right.cmp(left)) }
        }).unwrap();
        assert_eq!(statement.step().unwrap_err(), failure);
        assert_eq!(statement.reset().unwrap_err(), failure);
        let StepResult::Row(retried) = statement.step().unwrap() else { panic!("missing row after reset"); };
        assert_eq!(retried.get_i64(0), Some(expected));
        statement.reset().unwrap();
        assert_eq!(worker_calls.load(AtomicOrdering::Relaxed), worker_calls_before_error);
    }
}

#[test]
fn group64_unary_plus_preserves_collation_without_column_affinity() {
    let cases: &[(&str, &[i64])] = &[
        ("SELECT rowid FROM t WHERE a<'ccc' ORDER BY rowid", &[1, 2]),
        ("SELECT rowid FROM t WHERE +a<'ccc' ORDER BY rowid", &[1, 2]),
        ("SELECT rowid FROM t WHERE 'ccc'>+a ORDER BY rowid", &[1, 2]),
        ("SELECT rowid FROM t ORDER BY +a", &[5, 1, 2, 3, 4]),
        (
            "SELECT rowid, a AS label FROM t WHERE +label<'ccc' ORDER BY rowid",
            &[1, 2],
        ),
        (
            "SELECT rowid, a AS label FROM t ORDER BY ++label",
            &[5, 1, 2, 3, 4],
        ),
        (
            "SELECT rowid, a AS x FROM t ORDER BY x",
            &[5, 1, 2, 3, 4],
        ),
        (
            "SELECT rowid, a AS x FROM t ORDER BY +x",
            &[5, 2, 4, 1, 3],
        ),
        (
            "SELECT rowid, a AS label FROM t ORDER BY +(label COLLATE BINARY)",
            &[5, 2, 4, 1, 3],
        ),
        (
            "SELECT rowid FROM t WHERE +a<'ccc' COLLATE BINARY ORDER BY rowid",
            &[1, 2, 4],
        ),
        (
            "SELECT rowid FROM t WHERE +(a COLLATE NOCASE)<'ccc' COLLATE BINARY ORDER BY rowid",
            &[1, 2],
        ),
        (
            "SELECT rowid FROM t WHERE +(a COLLATE BINARY)<'ccc' COLLATE NOCASE ORDER BY rowid",
            &[1, 2, 4],
        ),
        (
            "SELECT (+a<'ccc') IS NULL FROM t WHERE rowid=5",
            &[1],
        ),
        ("SELECT rowid FROM numeric_text WHERE a=10", &[1]),
        ("SELECT rowid FROM numeric_text WHERE +a=10", &[]),
        ("SELECT rowid FROM numeric_text WHERE +a=10 COLLATE NOCASE", &[]),
    ];

    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA encoding='{encoding}';
             CREATE TABLE t(a TEXT COLLATE NOCASE, x TEXT COLLATE BINARY);
             INSERT INTO t VALUES ('aaa','aaa'),('BBB','BBB'),('ccc','ccc'),('DDD','DDD'),(NULL,NULL);
             CREATE TABLE numeric_text(a TEXT COLLATE NOCASE);
             INSERT INTO numeric_text VALUES ('10'),(NULL);"
        ))
        .unwrap();

        for &(sql, expected) in cases {
            let rows = db.query(sql, &[]).unwrap_or_else(|err| panic!("{encoding}: {sql}: {err}"));
            let actual: Vec<_> = rows.rows.iter().map(|row| row.get_i64(0).unwrap()).collect();
            assert_eq!(actual, expected, "{encoding}: {sql}");
        }
    }
}

#[test]
fn group65_four_table_inner_join_keeps_four_distinct_schema_bindings() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA encoding='{encoding}'; PRAGMA foreign_keys=ON;
             CREATE TABLE parent(id INTEGER PRIMARY KEY);
             CREATE TABLE child(id INTEGER PRIMARY KEY,p INTEGER REFERENCES parent);
             INSERT INTO parent VALUES(1); INSERT INTO child VALUES(1,1);
             ATTACH ':memory:' AS aux; ATTACH ':memory:' AS other;
             ATTACH ':memory:' AS third; ATTACH ':memory:' AS spare;"
        )).unwrap();
        for (schema, table, marker) in [("aux", "ta", 201), ("other", "tb", 302), ("third", "tc", 403), ("spare", "td", 804)] {
            db.execute_batch(&format!(
                "CREATE TABLE {schema}.{table}(id INTEGER PRIMARY KEY,p INTEGER,marker INTEGER);
                 INSERT INTO {schema}.{table} VALUES(1,1,{marker});"
            )).unwrap();
        }
        let sql = "SELECT a.marker,b.marker AS second_marker,c.marker AS third_marker,d.marker+length(?1) AS fourth_marker
                   FROM aux.ta AS a JOIN other.tb AS b ON a.p=b.id
                   JOIN third.tc AS c ON b.p=c.id JOIN td AS d ON c.p=d.id";
        let mut legacy = db.prepare_v1(sql).unwrap();
        let mut modern = db.prepare(sql).unwrap();
        for stmt in [&mut legacy, &mut modern] {
            stmt.bind_text(1, "猫").unwrap();
        }
        let read = |stmt: &mut sqliters::Statement, fourth, reprepares| {
            let StepResult::Row(row) = stmt.step().unwrap() else {
                panic!("expected an INNER JOIN row");
            };
            assert_eq!(row.values(), [201, 302, 403, fourth].map(Value::Integer));
            assert_eq!(stmt.step().unwrap(), StepResult::Done);
            stmt.reset().unwrap();
            assert_eq!(stmt.c_reprepare_status().0, reprepares);
            assert_eq!(stmt.column_names(), ["marker", "second_marker", "third_marker", "fourth_marker"]);
            assert_eq!(stmt.sql(), sql);
        };

        db.execute_batch("CREATE TABLE main.extra(id INTEGER PRIMARY KEY)").unwrap();
        read(&mut legacy, 805, 0);
        read(&mut modern, 805, 0);

        db.execute_batch(
            "CREATE TEMP TABLE td(id INTEGER PRIMARY KEY,p INTEGER,marker INTEGER);
             INSERT INTO temp.td VALUES(1,1,604);"
        ).unwrap();
        assert_eq!(legacy.step().unwrap_err().code, ErrorCode::Schema);
        assert_eq!(legacy.reset().unwrap_err().code, ErrorCode::Schema);
        legacy.finalize().unwrap();
        read(&mut modern, 605, 1);

        db.execute_batch("CREATE TABLE spare.extra(id INTEGER PRIMARY KEY)").unwrap();
        read(&mut modern, 605, 1);
        db.execute_batch("ALTER TABLE spare.td ADD COLUMN note TEXT").unwrap();
        read(&mut modern, 605, 2);
        db.execute_batch("ALTER TABLE temp.td ADD COLUMN note TEXT").unwrap();
        read(&mut modern, 605, 3);
        modern.finalize().unwrap();
        assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
    }
}

#[test]
fn group65_four_table_left_inner_join_preserves_nulls_across_schema_changes() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA encoding='{encoding}'; PRAGMA foreign_keys=ON;
             CREATE TABLE parent(id INTEGER PRIMARY KEY);
             CREATE TABLE child(id INTEGER PRIMARY KEY,p INTEGER REFERENCES parent);
             INSERT INTO parent VALUES(1); INSERT INTO child VALUES(1,1);
             ATTACH ':memory:' AS aux; ATTACH ':memory:' AS other;
             ATTACH ':memory:' AS third; ATTACH ':memory:' AS spare;"
        )).unwrap();
        for (schema, table, marker, has_second) in [
            ("aux", "ta", 201, true), ("other", "tb", 302, false),
            ("third", "tc", 403, true), ("spare", "td", 804, false),
        ] {
            db.execute_batch(&format!(
                "CREATE TABLE {schema}.{table}(id INTEGER PRIMARY KEY,p INTEGER,marker INTEGER);
                 INSERT INTO {schema}.{table} VALUES(1,1,{marker});"
            )).unwrap();
            if has_second {
                db.execute_batch(&format!("INSERT INTO {schema}.{table} VALUES(2,2,{})", 1000 + marker)).unwrap();
            }
        }
        let sql = "SELECT a.marker,b.marker AS second_marker,c.marker AS third_marker,d.marker+length(?1) AS fourth_marker
                   FROM aux.ta AS a LEFT JOIN tb AS b ON a.p=b.id
                   JOIN third.tc AS c ON a.p=c.id LEFT JOIN spare.td AS d ON a.p=d.id";
        let mut legacy = db.prepare_v1(sql).unwrap();
        let mut modern = db.prepare(sql).unwrap();
        for stmt in [&mut legacy, &mut modern] {
            stmt.bind_text(1, "猫").unwrap();
        }
        let read = |stmt: &mut sqliters::Statement, first, second, reprepares| {
            let mut rows = Vec::new();
            while let StepResult::Row(row) = stmt.step().unwrap() {
                rows.push(row.values().to_vec());
            }
            rows.sort_by_key(|row| match row[0] {
                Value::Integer(marker) => marker,
                _ => panic!("expected an integer row marker"),
            });
            assert_eq!(rows, [
                vec![Value::Integer(201), Value::Integer(first), Value::Integer(403), Value::Integer(805)],
                vec![Value::Integer(1201), second, Value::Integer(1403), Value::Null],
            ]);
            stmt.reset().unwrap();
            assert_eq!(stmt.c_reprepare_status().0, reprepares);
            assert_eq!(stmt.column_names(), ["marker", "second_marker", "third_marker", "fourth_marker"]);
            assert_eq!(stmt.sql(), sql);
        };

        db.execute_batch("CREATE TABLE main.extra(id INTEGER PRIMARY KEY)").unwrap();
        read(&mut legacy, 302, Value::Null, 0);
        read(&mut modern, 302, Value::Null, 0);

        db.execute_batch(
            "CREATE TEMP TABLE tb(id INTEGER PRIMARY KEY,p INTEGER,marker INTEGER);
             INSERT INTO temp.tb VALUES(1,1,602),(2,2,1602);"
        ).unwrap();
        assert_eq!(legacy.step().unwrap_err().code, ErrorCode::Schema);
        assert_eq!(legacy.reset().unwrap_err().code, ErrorCode::Schema);
        legacy.finalize().unwrap();
        read(&mut modern, 602, Value::Integer(1602), 1);

        db.execute_batch("CREATE TABLE other.extra(id INTEGER PRIMARY KEY)").unwrap();
        read(&mut modern, 602, Value::Integer(1602), 1);
        db.execute_batch("ALTER TABLE third.tc ADD COLUMN note TEXT").unwrap();
        read(&mut modern, 602, Value::Integer(1602), 2);
        modern.finalize().unwrap();
        assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
    }
}

#[test]
fn group65_recreated_tables_discard_the_old_objects_statistics() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch("PRAGMA foreign_keys=ON;").unwrap();

    for (album, album_index, track_unique) in [
        ("aid INTEGER PRIMARY KEY, title TEXT UNIQUE NOT NULL", "", "aid, tn"),
        (
            "aid INT PRIMARY KEY, title TEXT NOT NULL",
            "CREATE INDEX album_i1 ON album(title, aid);",
            "aid, tn",
        ),
        ("aid INTEGER PRIMARY KEY, title TEXT UNIQUE NOT NULL", "", "aid, tn DESC"),
    ] {
        db.execute_batch(&format!(
            "BEGIN;
             DROP TABLE IF EXISTS track;
             DROP TABLE IF EXISTS album;
             CREATE TABLE album({album});
             {album_index}
             CREATE TABLE track(tid INTEGER PRIMARY KEY,
                 aid INTEGER NOT NULL REFERENCES album, tn INTEGER NOT NULL,
                 name TEXT, UNIQUE({track_unique}));
             INSERT INTO album VALUES(1,'1-one'),(2,'2-two'),(3,'3-three');
             INSERT INTO track VALUES
                 (NULL,1,1,'one-a'),(NULL,2,2,'two-b'),(NULL,3,3,'three-c'),
                 (NULL,1,3,'one-c'),(NULL,2,1,'two-a'),(NULL,3,1,'three-a');
             ANALYZE;
             COMMIT;"
        ))
        .unwrap();
    }

    let select = "SELECT name FROM album CROSS JOIN track USING(aid) ORDER BY title, tn DESC";
    let plan = db.query(&format!("EXPLAIN QUERY PLAN {select}"), &[]).unwrap();
    let details = plan.rows.iter().filter_map(|row| row.get_str(3)).collect::<Vec<_>>();
    assert!(details.iter().any(|detail| detail.starts_with("SEARCH track USING INDEX")), "{details:?}");
    assert!(details.iter().all(|detail| !detail.contains("ORDER BY")), "{details:?}");
    let data = db.query(select, &[]).unwrap();
    let names = data.rows.iter().filter_map(|row| row.get_str(0)).collect::<Vec<_>>();
    assert_eq!(names, ["one-c", "one-a", "two-b", "two-a", "three-c", "three-a"]);
    assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
}

#[test]
fn group65_five_table_inner_join_rebinds_only_on_related_schema_change() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA encoding='{encoding}'; PRAGMA foreign_keys=ON;
             CREATE TABLE parent(id INTEGER PRIMARY KEY);
             CREATE TABLE child(id INTEGER PRIMARY KEY,p INTEGER REFERENCES parent);
             INSERT INTO parent VALUES(1); INSERT INTO child VALUES(1,1);
             ATTACH ':memory:' AS aux; ATTACH ':memory:' AS other; ATTACH ':memory:' AS third;"
        )).unwrap();
        for (schema, table, marker) in [
            ("aux", "ta", 201), ("other", "tb", 302), ("aux", "tc", 203),
            ("other", "td", 304), ("third", "te", 405),
        ] {
            db.execute_batch(&format!(
                "CREATE TABLE {schema}.{table}(id INTEGER PRIMARY KEY,p INTEGER,marker INTEGER);
                 INSERT INTO {schema}.{table} VALUES(1,1,{marker});"
            )).unwrap();
        }
        let sql = "SELECT a.marker,b.marker AS second_marker,c.marker AS third_marker,
                          d.marker AS fourth_marker,e.marker+length(?1) AS fifth_marker
                   FROM aux.ta AS a JOIN other.tb AS b ON a.p=b.id JOIN aux.tc AS c ON b.p=c.id
                   JOIN other.td AS d ON c.p=d.id JOIN te AS e ON d.p=e.id";
        let mut legacy = db.prepare_v1(sql).unwrap();
        let mut modern = db.prepare(sql).unwrap();
        for stmt in [&mut legacy, &mut modern] {
            stmt.bind_text(1, "猫").unwrap();
        }
        let read = |stmt: &mut sqliters::Statement, fifth, reprepares| {
            let StepResult::Row(row) = stmt.step().unwrap() else {
                panic!("expected an INNER JOIN row");
            };
            assert_eq!(row.values(), [201, 302, 203, 304, fifth].map(Value::Integer));
            assert_eq!(stmt.step().unwrap(), StepResult::Done);
            stmt.reset().unwrap();
            assert_eq!(stmt.c_reprepare_status().0, reprepares);
            assert_eq!(stmt.column_names(), ["marker", "second_marker", "third_marker", "fourth_marker", "fifth_marker"]);
            assert_eq!(stmt.sql(), sql);
        };

        db.execute_batch(
            "CREATE TABLE main.te(id INTEGER PRIMARY KEY,p INTEGER,marker INTEGER);
             INSERT INTO main.te VALUES(1,1,505);"
        ).unwrap();
        read(&mut legacy, 406, 0);
        read(&mut modern, 406, 0);

        db.execute_batch("ALTER TABLE third.te ADD COLUMN note TEXT").unwrap();
        assert_eq!(legacy.step().unwrap_err().code, ErrorCode::Schema);
        assert_eq!(legacy.reset().unwrap_err().code, ErrorCode::Schema);
        legacy.finalize().unwrap();
        read(&mut modern, 506, 1);

        db.execute_batch("CREATE TABLE third.extra(id INTEGER PRIMARY KEY)").unwrap();
        read(&mut modern, 506, 1);
        db.execute_batch("ALTER TABLE other.td ADD COLUMN note TEXT").unwrap();
        read(&mut modern, 506, 2);
        modern.finalize().unwrap();
        assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
    }
}

#[test]
fn group65_five_table_inner_join_tracks_four_and_five_distinct_schemas() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA encoding='{encoding}'; PRAGMA foreign_keys=ON;
             CREATE TABLE parent(id INTEGER PRIMARY KEY);
             CREATE TABLE child(id INTEGER PRIMARY KEY,p INTEGER REFERENCES parent);
             INSERT INTO parent VALUES(1); INSERT INTO child VALUES(1,1);
             ATTACH ':memory:' AS aux; ATTACH ':memory:' AS other; ATTACH ':memory:' AS third;
             ATTACH ':memory:' AS spare; ATTACH ':memory:' AS archive;"
        )).unwrap();
        for (schema, table, marker) in [
            ("aux", "ta", 201), ("other", "tb", 302), ("third", "tc", 403),
            ("aux", "td", 204), ("spare", "td", 804), ("archive", "te", 905),
        ] {
            db.execute_batch(&format!(
                "CREATE TABLE {schema}.{table}(id INTEGER PRIMARY KEY,p INTEGER,marker INTEGER);
                 INSERT INTO {schema}.{table} VALUES(1,1,{marker});"
            )).unwrap();
        }
        let sql = |fourth_schema| format!(
            "SELECT a.marker,b.marker AS second_marker,c.marker AS third_marker,
                    d.marker AS fourth_marker,e.marker+length(?1) AS fifth_marker
             FROM aux.ta AS a JOIN other.tb AS b ON a.p=b.id JOIN third.tc AS c ON b.p=c.id
             JOIN {fourth_schema}.td AS d ON c.p=d.id JOIN te AS e ON d.p=e.id"
        );
        let four_sql = sql("aux");
        let five_sql = sql("spare");
        let mut four_legacy = db.prepare_v1(&four_sql).unwrap();
        let mut five_legacy = db.prepare_v1(&five_sql).unwrap();
        let mut four_modern = db.prepare(&four_sql).unwrap();
        let mut five_modern = db.prepare(&five_sql).unwrap();
        for stmt in [&mut four_legacy, &mut five_legacy, &mut four_modern, &mut five_modern] {
            stmt.bind_text(1, "猫").unwrap();
        }
        let read = |stmt: &mut sqliters::Statement, fourth, fifth, reprepares, raw_sql| {
            let StepResult::Row(row) = stmt.step().unwrap() else {
                panic!("expected an INNER JOIN row");
            };
            assert_eq!(row.values(), [201, 302, 403, fourth, fifth].map(Value::Integer));
            assert_eq!(stmt.step().unwrap(), StepResult::Done);
            stmt.reset().unwrap();
            assert_eq!(stmt.c_reprepare_status().0, reprepares);
            assert_eq!(stmt.column_names(), ["marker", "second_marker", "third_marker", "fourth_marker", "fifth_marker"]);
            assert_eq!(stmt.sql(), raw_sql);
        };

        db.execute_batch(
            "CREATE TABLE main.te(id INTEGER PRIMARY KEY,p INTEGER,marker INTEGER);
             INSERT INTO main.te VALUES(1,1,505);"
        ).unwrap();
        for stmt in [&mut four_legacy, &mut four_modern] {
            read(stmt, 204, 906, 0, four_sql.as_str());
        }
        for stmt in [&mut five_legacy, &mut five_modern] {
            read(stmt, 804, 906, 0, five_sql.as_str());
        }

        db.execute_batch("ALTER TABLE archive.te ADD COLUMN note TEXT").unwrap();
        for mut stmt in [four_legacy, five_legacy] {
            assert_eq!(stmt.step().unwrap_err().code, ErrorCode::Schema);
            assert_eq!(stmt.reset().unwrap_err().code, ErrorCode::Schema);
            stmt.finalize().unwrap();
        }
        read(&mut four_modern, 204, 506, 1, four_sql.as_str());
        read(&mut five_modern, 804, 506, 1, five_sql.as_str());

        db.execute_batch("ALTER TABLE spare.td ADD COLUMN note TEXT").unwrap();
        read(&mut four_modern, 204, 506, 1, four_sql.as_str());
        read(&mut five_modern, 804, 506, 2, five_sql.as_str());
        four_modern.finalize().unwrap();
        five_modern.finalize().unwrap();
        assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
    }
}

#[test]
fn group65_analyze_full_clear_initializes_the_statistics_root() {
    struct FixtureDir(std::path::PathBuf);
    impl Drop for FixtureDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    let dir = std::env::temp_dir().join(format!("sqliters-analyze-root-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let dir = FixtureDir(dir);
    const PAGE_SIZE: usize = 512;
    for mode in ["ON", "FAST"] {
        let path = dir.0.join(format!("{mode}.db"));
        let db = Connection::open(&path).unwrap();
        db.execute_batch(&format!(
            "PRAGMA page_size={PAGE_SIZE};
             PRAGMA secure_delete={mode};
             CREATE TABLE a(id INTEGER PRIMARY KEY, k INTEGER NOT NULL);
             CREATE INDEX a1 ON a(k);
             CREATE INDEX a2 ON a(k DESC);
             CREATE TABLE b(id INTEGER PRIMARY KEY, k INTEGER NOT NULL);
             CREATE INDEX b1 ON b(k);
             INSERT INTO a VALUES(1,1),(2,2);
             INSERT INTO b VALUES(1,3),(2,4);
             ANALYZE;
             DROP INDEX a2;
             ANALYZE;"
        ))
        .unwrap();
        let catalog = db
            .query("SELECT rootpage FROM sqlite_schema WHERE name='sqlite_stat1'", &[])
            .unwrap();
        let root = usize::try_from(catalog.rows[0].get_i64(0).unwrap()).unwrap();
        let health = db.query("PRAGMA integrity_check", &[]).unwrap();
        assert_eq!(health.rows[0].get_str(0), Some("ok"));
        drop(db);

        let bytes = fs::read(path).unwrap();
        let start = (root - 1) * PAGE_SIZE;
        let page = &bytes[start..start + PAGE_SIZE];
        assert_eq!(page[0], 0x0d);
        assert_eq!(u16::from_be_bytes([page[3], page[4]]), 2);
        assert_eq!(&page[12..14], &[0, 0], "{mode}");
    }
}

#[test]
fn group64_binary_replacement_uses_the_text_slot_of_a_native_rowid_sort() {
    use sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_SORT;

    for (encoding, width) in [("UTF-8", 3100), ("UTF-16le", 1550), ("UTF-16be", 1550)] {
        let path = std::env::temp_dir().join(format!("sqliters-binary-rowid-{encoding}-{}.db", std::process::id()));
        let fixture = Connection::open(&path).unwrap();
        fixture.execute_batch(&format!(
            "PRAGMA page_size=512; PRAGMA encoding='{encoding}';
             CREATE TABLE items(id INTEGER PRIMARY KEY, v TEXT);
             WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<52)
             INSERT INTO items SELECT x,printf('%02d',x%4)||substr(hex(zeroblob(1600)),1,{width}-2) FROM n;"
        )).unwrap();
        drop(fixture);
        let before = std::fs::read(&path).unwrap();

        let db = Connection::open_with_flags(&path, sqliters::vfs::OpenFlags::READONLY).unwrap();
        db.execute_batch("PRAGMA cache_size=1; PRAGMA temp_store=FILE; PRAGMA threads=2;").unwrap();
        let sql = "SELECT id FROM items ORDER BY v COLLATE BINARY NULLS LAST,id DESC";
        let mut legacy = db.prepare_v1(sql).unwrap();
        let mut held = db.prepare(sql).unwrap();
        let caller = std::thread::current().id();
        let worker_calls = Arc::new(AtomicUsize::new(0));
        let on_worker = Arc::clone(&worker_calls);
        db.register_collation("bInArY", move |a, b| {
            if std::thread::current().id() != caller {
                on_worker.fetch_add(1, AtomicOrdering::Relaxed);
            }
            b.cmp(a)
        }).unwrap();

        let expired = legacy.step().unwrap_err();
        assert_eq!((expired.extended_code, expired.message.as_str()), (1, "not an error"));
        let finalized = legacy.finalize().unwrap_err();
        assert_eq!((finalized.extended_code, finalized.message.as_str()), (17, "not an error"));
        let replaced = encoding == "UTF-8";
        let mut expected: Vec<i64> = (1..=52).collect();
        expected.sort_by_key(|&id| (if replaced { -(id % 4) } else { id % 4 }, -id));
        let StepResult::Row(row) = held.step().unwrap() else { panic!("missing first sorted row"); };
        assert_eq!(row.get_i64(0), Some(expected[0]));
        assert_eq!(held.machine_stmt_status(SQLITE_STMTSTATUS_SORT, false), 1);
        held.reset().unwrap();
        let before_topn = worker_calls.load(AtomicOrdering::Relaxed);
        assert_eq!(before_topn > 0, replaced);

        let mut topn = db.prepare(&format!("{sql} LIMIT ?1 OFFSET ?2")).unwrap();
        topn.bind(1, Value::Integer(7)).unwrap();
        topn.bind(2, Value::Integer(2)).unwrap();
        for &id in &expected[2..9] {
            let StepResult::Row(row) = topn.step().unwrap() else { panic!("missing top-N row"); };
            assert_eq!(row.get_i64(0), Some(id));
        }
        assert!(matches!(topn.step().unwrap(), StepResult::Done));
        assert_eq!(topn.machine_stmt_status(SQLITE_STMTSTATUS_SORT, false), 1);
        assert_eq!(worker_calls.load(AtomicOrdering::Relaxed), before_topn);
        topn.finalize().unwrap();

        let failure = SqliteError::new(ErrorCode::Error, "ordinary BINARY comparator error");
        let callback_error = failure.clone();
        let calls = Arc::new(AtomicUsize::new(0));
        let recorded = Arc::clone(&calls);
        db.register_fallible_collation("BINARY", move |a, b| {
            assert_eq!(std::thread::current().id(), caller);
            if recorded.fetch_add(1, AtomicOrdering::Relaxed) == 1 { Err(callback_error.clone()) }
            else { Ok(b.cmp(a)) }
        }).unwrap();
        if replaced {
            assert_eq!(held.step().unwrap_err(), failure);
            assert_eq!(held.reset().unwrap_err(), failure);
        }
        let StepResult::Row(row) = held.step().unwrap() else { panic!("missing row after reset"); };
        assert_eq!(row.get_i64(0), Some(expected[0]));
        assert_eq!(calls.load(AtomicOrdering::Relaxed) > 0, replaced);
        held.finalize().unwrap();
        drop(db);
        assert_eq!(std::fs::read(&path).unwrap(), before);
        std::fs::remove_file(path).unwrap();
    }
}

#[test]
fn group65_five_table_left_join_preserves_unmatched_row_until_temp_shadow() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA encoding='{encoding}'; PRAGMA foreign_keys=ON;
             CREATE TABLE parent(id INTEGER PRIMARY KEY);
             CREATE TABLE child(id INTEGER PRIMARY KEY,p INTEGER REFERENCES parent);
             INSERT INTO parent VALUES(1); INSERT INTO child VALUES(1,1);
             ATTACH ':memory:' AS aux; ATTACH ':memory:' AS other; ATTACH ':memory:' AS third;
             ATTACH ':memory:' AS spare; ATTACH ':memory:' AS archive;"
        )).unwrap();
        for (schema, table, marker) in [
            ("aux", "ta", 201), ("other", "tb", 302), ("third", "tc", 403),
            ("spare", "td", 804), ("archive", "te", 905),
        ] {
            db.execute_batch(&format!(
                "CREATE TABLE {schema}.{table}(id INTEGER PRIMARY KEY,p INTEGER,marker INTEGER);
                 INSERT INTO {schema}.{table} VALUES(1,1,{marker});"
            )).unwrap();
            if schema != "archive" {
                db.execute_batch(&format!("INSERT INTO {schema}.{table} VALUES(2,2,{})", 1000 + marker)).unwrap();
            }
        }
        let sql = "SELECT a.marker,b.marker AS second_marker,c.marker AS third_marker,
                          d.marker AS fourth_marker,e.marker+length(?1) AS fifth_marker
                   FROM aux.ta AS a JOIN other.tb AS b ON a.p=b.id JOIN third.tc AS c ON a.p=c.id
                   JOIN spare.td AS d ON a.p=d.id LEFT JOIN te AS e ON a.p=e.id";
        let mut legacy = db.prepare_v1(sql).unwrap();
        let mut modern = db.prepare(sql).unwrap();
        for stmt in [&mut legacy, &mut modern] {
            stmt.bind_text(1, "猫").unwrap();
        }
        let read = |stmt: &mut sqliters::Statement, first, second, reprepares| {
            let mut rows = Vec::new();
            while let StepResult::Row(row) = stmt.step().unwrap() {
                rows.push(row.values().to_vec());
            }
            rows.sort_by_key(|row| match row[0] {
                Value::Integer(marker) => marker,
                _ => panic!("expected an integer row marker"),
            });
            let mut expected = [[201, 302, 403, 804], [1201, 1302, 1403, 1804]]
                .map(|values| values.into_iter().map(Value::Integer).collect::<Vec<_>>());
            expected[0].push(Value::Integer(first));
            expected[1].push(second);
            assert_eq!(rows, expected);
            stmt.reset().unwrap();
            assert_eq!(stmt.c_reprepare_status().0, reprepares);
            assert_eq!(stmt.column_names(), ["marker", "second_marker", "third_marker", "fourth_marker", "fifth_marker"]);
            assert_eq!(stmt.sql(), sql);
        };

        db.execute_batch("CREATE TABLE main.extra(id INTEGER PRIMARY KEY)").unwrap();
        read(&mut legacy, 906, Value::Null, 0);
        read(&mut modern, 906, Value::Null, 0);

        db.execute_batch(
            "CREATE TEMP TABLE te(id INTEGER PRIMARY KEY,p INTEGER,marker INTEGER);
             INSERT INTO temp.te VALUES(1,1,605),(2,2,1605);"
        ).unwrap();
        assert_eq!(legacy.step().unwrap_err().code, ErrorCode::Schema);
        assert_eq!(legacy.reset().unwrap_err().code, ErrorCode::Schema);
        legacy.finalize().unwrap();
        read(&mut modern, 606, Value::Integer(1606), 1);

        db.execute_batch("CREATE TABLE archive.extra(id INTEGER PRIMARY KEY)").unwrap();
        read(&mut modern, 606, Value::Integer(1606), 1);
        db.execute_batch("ALTER TABLE spare.td ADD COLUMN note TEXT").unwrap();
        read(&mut modern, 606, Value::Integer(1606), 2);
        modern.finalize().unwrap();
        assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
    }
}

#[test]
fn group65_five_table_two_left_joins_keep_nullable_sources_bound() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        for (key, second_c) in [("a.p", Value::Null), ("b.p", Value::Integer(1403))] {
            let db = Connection::open_in_memory().unwrap();
            db.execute_batch(&format!(
                "PRAGMA encoding='{encoding}'; PRAGMA foreign_keys=ON;
                 CREATE TABLE parent(id INTEGER PRIMARY KEY);
                 CREATE TABLE child(id INTEGER PRIMARY KEY,p INTEGER REFERENCES parent);
                 INSERT INTO parent VALUES(1); INSERT INTO child VALUES(1,1);
                 ATTACH ':memory:' AS aux; ATTACH ':memory:' AS other; ATTACH ':memory:' AS third;
                 ATTACH ':memory:' AS spare; ATTACH ':memory:' AS archive;"
            )).unwrap();
            for (schema, table, marker, has_second) in [
                ("aux", "ta", 201, true), ("other", "tb", 302, false),
                ("third", "tc", 403, second_c != Value::Null), ("spare", "td", 804, true),
                ("archive", "te", 905, true),
            ] {
                db.execute_batch(&format!(
                    "CREATE TABLE {schema}.{table}(id INTEGER PRIMARY KEY,p INTEGER,marker INTEGER);
                     INSERT INTO {schema}.{table} VALUES(1,1,{marker});"
                )).unwrap();
                if has_second {
                    db.execute_batch(&format!("INSERT INTO {schema}.{table} VALUES(2,2,{})", 1000 + marker)).unwrap();
                }
            }
            let sql = format!(
                "SELECT a.marker,b.marker AS first_nullable,c.marker AS second_nullable,
                        d.marker AS fourth_marker,e.marker+length(?1) AS fifth_marker
                 FROM aux.ta AS a LEFT JOIN tb AS b ON a.p=b.id LEFT JOIN third.tc AS c ON {key}=c.id
                 JOIN spare.td AS d ON a.p=d.id JOIN archive.te AS e ON a.p=e.id"
            );
            let mut legacy = db.prepare_v1(&sql).unwrap();
            let mut modern = db.prepare(&sql).unwrap();
            for stmt in [&mut legacy, &mut modern] {
                stmt.bind_text(1, "猫").unwrap();
            }
            let read = |stmt: &mut sqliters::Statement, first_b, second_b, second_c, reprepares| {
                let mut rows = Vec::new();
                while let StepResult::Row(row) = stmt.step().unwrap() {
                    rows.push(row.values().to_vec());
                }
                rows.sort_by_key(|row| match row[0] {
                    Value::Integer(marker) => marker,
                    _ => panic!("expected an integer row marker"),
                });
                assert_eq!(rows, [
                    [201, first_b, 403, 804, 906].map(Value::Integer).to_vec(),
                    vec![Value::Integer(1201), second_b, second_c, Value::Integer(1804), Value::Integer(1906)],
                ]);
                stmt.reset().unwrap();
                assert_eq!(stmt.c_reprepare_status().0, reprepares);
                assert_eq!(stmt.column_names(), ["marker", "first_nullable", "second_nullable", "fourth_marker", "fifth_marker"]);
                assert_eq!(stmt.sql(), sql);
            };

            db.execute_batch("CREATE TABLE main.extra(id INTEGER PRIMARY KEY)").unwrap();
            read(&mut legacy, 302, Value::Null, Value::Null, 0);
            read(&mut modern, 302, Value::Null, Value::Null, 0);

            db.execute_batch(
                "CREATE TEMP TABLE tb(id INTEGER PRIMARY KEY,p INTEGER,marker INTEGER);
                 INSERT INTO temp.tb VALUES(1,1,602),(2,2,1602);"
            ).unwrap();
            assert_eq!(legacy.step().unwrap_err().code, ErrorCode::Schema);
            assert_eq!(legacy.reset().unwrap_err().code, ErrorCode::Schema);
            legacy.finalize().unwrap();
            read(&mut modern, 602, Value::Integer(1602), second_c.clone(), 1);

            db.execute_batch("CREATE TABLE other.extra(id INTEGER PRIMARY KEY)").unwrap();
            read(&mut modern, 602, Value::Integer(1602), second_c.clone(), 1);
            db.execute_batch("ALTER TABLE third.tc ADD COLUMN note TEXT").unwrap();
            read(&mut modern, 602, Value::Integer(1602), second_c, 2);
            modern.finalize().unwrap();
            assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
        }
    }
}

#[test]
fn group65_six_table_inner_join_tracks_the_sixth_source_schema() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA encoding='{encoding}'; PRAGMA foreign_keys=ON;
             CREATE TABLE parent(id INTEGER PRIMARY KEY);
             CREATE TABLE child(id INTEGER PRIMARY KEY,p INTEGER REFERENCES parent);
             INSERT INTO parent VALUES(1); INSERT INTO child VALUES(1,1);
             ATTACH ':memory:' AS aux; ATTACH ':memory:' AS other; ATTACH ':memory:' AS third;"
        )).unwrap();
        for (schema, table, marker) in [
            ("aux", "ta", 201), ("other", "tb", 302), ("aux", "tc", 203),
            ("other", "td", 304), ("aux", "te", 205), ("third", "tf", 406),
        ] {
            db.execute_batch(&format!(
                "CREATE TABLE {schema}.{table}(id INTEGER PRIMARY KEY,p INTEGER,marker INTEGER);
                 INSERT INTO {schema}.{table} VALUES(1,1,{marker});"
            )).unwrap();
        }
        let sql = "SELECT a.marker,b.marker AS second_marker,c.marker AS third_marker,
                          d.marker AS fourth_marker,e.marker AS fifth_marker,f.marker+length(?1) AS sixth_marker
                   FROM aux.ta AS a JOIN other.tb AS b ON a.p=b.id JOIN aux.tc AS c ON b.p=c.id
                   JOIN other.td AS d ON c.p=d.id JOIN aux.te AS e ON d.p=e.id JOIN tf AS f ON e.p=f.id";
        let mut legacy = db.prepare_v1(sql).unwrap();
        let mut modern = db.prepare(sql).unwrap();
        for stmt in [&mut legacy, &mut modern] {
            stmt.bind_text(1, "猫").unwrap();
        }
        let read = |stmt: &mut sqliters::Statement, sixth, reprepares| {
            let StepResult::Row(row) = stmt.step().unwrap() else {
                panic!("expected an INNER JOIN row");
            };
            assert_eq!(row.values(), [201, 302, 203, 304, 205, sixth].map(Value::Integer));
            assert_eq!(stmt.step().unwrap(), StepResult::Done);
            stmt.reset().unwrap();
            assert_eq!(stmt.c_reprepare_status().0, reprepares);
            assert_eq!(stmt.column_names(), [
                "marker", "second_marker", "third_marker", "fourth_marker", "fifth_marker", "sixth_marker",
            ]);
            assert_eq!(stmt.sql(), sql);
        };

        db.execute_batch(
            "CREATE TABLE main.tf(id INTEGER PRIMARY KEY,p INTEGER,marker INTEGER);
             INSERT INTO main.tf VALUES(1,1,506);"
        ).unwrap();
        read(&mut legacy, 407, 0);
        read(&mut modern, 407, 0);

        db.execute_batch("ALTER TABLE third.tf ADD COLUMN note TEXT").unwrap();
        assert_eq!(legacy.step().unwrap_err().code, ErrorCode::Schema);
        assert_eq!(legacy.reset().unwrap_err().code, ErrorCode::Schema);
        legacy.finalize().unwrap();
        read(&mut modern, 507, 1);

        db.execute_batch("CREATE TABLE third.extra(id INTEGER PRIMARY KEY)").unwrap();
        read(&mut modern, 507, 1);
        db.execute_batch("ALTER TABLE aux.te ADD COLUMN note TEXT").unwrap();
        read(&mut modern, 507, 2);
        modern.finalize().unwrap();
        assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
    }
}

#[test]
fn group64_stock_binary_rowid_counts_only_executed_sort_ops() {
    use sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_SORT;

    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let path = std::env::temp_dir().join(format!("sqliters-stock-binary-rowid-{encoding}-{}.db", std::process::id()));
        let fixture = Connection::open(&path).unwrap();
        fixture.execute_batch(&format!(
            "PRAGMA encoding='{encoding}';
             CREATE TABLE items(id INTEGER PRIMARY KEY, v TEXT, w TEXT, s TEXT);
             INSERT INTO items VALUES (1,'b','x','b'), (2,'a','z','a'), (3,'a','y','a');"
        )).unwrap();
        drop(fixture);
        let before = std::fs::read(&path).unwrap();
        let db = Connection::open_with_flags(&path, sqliters::vfs::OpenFlags::READONLY).unwrap();
        db.execute_batch("PRAGMA temp_store=FILE; PRAGMA threads=0;").unwrap();
        db.register_collation("app_first", |a, b| b.cmp(a)).unwrap();
        db.register_collation("app_second", |a, b| a.cmp(b)).unwrap();
        let ranked = "SELECT id FROM items ORDER BY s COLLATE BINARY, v COLLATE app_first, w COLLATE app_second DESC, id DESC";
        let topn = "SELECT id FROM items ORDER BY v COLLATE BINARY, id DESC LIMIT 2 OFFSET 1";
        for prepare_v1 in [false, true] {
            for (sql, first) in [(ranked, 2), (topn, 2)] {
                let mut stmt = if prepare_v1 { db.prepare_v1(sql).unwrap() } else { db.prepare(sql).unwrap() };
                assert_eq!(stmt.machine_stmt_status(SQLITE_STMTSTATUS_SORT, false), 0);
                let StepResult::Row(row) = stmt.step().unwrap() else { panic!("expected first sorted row"); };
                assert_eq!(row.get_i64(0), Some(first));
                assert_eq!(stmt.machine_stmt_status(SQLITE_STMTSTATUS_SORT, false), 1);
                stmt.reset().unwrap();
                assert_eq!(stmt.machine_stmt_status(SQLITE_STMTSTATUS_SORT, false), 1);
                while matches!(stmt.step().unwrap(), StepResult::Row(_)) {}
                assert_eq!(stmt.machine_stmt_status(SQLITE_STMTSTATUS_SORT, true), 2);
                assert_eq!(stmt.machine_stmt_status(SQLITE_STMTSTATUS_SORT, false), 0);
                stmt.finalize().unwrap();
            }
        }
        let mut moving = db.prepare("SELECT id FROM items ORDER BY v COLLATE BINARY,id DESC").unwrap();
        for (count, threads) in [(1, 0), (2, 2), (3, 0)] {
            db.execute_batch(&format!("PRAGMA threads={threads}")).unwrap();
            let StepResult::Row(row) = moving.step().unwrap() else { panic!("expected sorted row after thread change"); };
            assert_eq!(row.get_i64(0), Some(3));
            moving.reset().unwrap();
            assert_eq!(moving.machine_stmt_status(SQLITE_STMTSTATUS_SORT, false), count);
        }
        moving.finalize().unwrap();
        for sql in [
            "SELECT id FROM items ORDER BY v COLLATE BINARY LIMIT 0",
            "SELECT id FROM items ORDER BY id DESC",
        ] {
            let mut stmt = db.prepare(sql).unwrap();
            while matches!(stmt.step().unwrap(), StepResult::Row(_)) {}
            assert_eq!(stmt.machine_stmt_status(SQLITE_STMTSTATUS_SORT, true), 0);
            stmt.finalize().unwrap();
        }
        drop(db);
        assert_eq!(std::fs::read(&path).unwrap(), before);
        std::fs::remove_file(path).unwrap();
    }
}

#[test]
fn group64_scalar_comparison_uses_first_explicit_collation() {
    let cases = [
        ("SELECT 'abc'=('ABC'||'' COLLATE NOCASE)", Some(1)),
        ("SELECT 'abc'=('ABC'||upper('' COLLATE NOCASE))", Some(1)),
        (
            "SELECT 'abc'=('ABC'||max('' COLLATE NOCASE,'' COLLATE BINARY))",
            Some(1),
        ),
        (
            "SELECT 'abc'=('ABC'||max('' COLLATE BINARY,'' COLLATE NOCASE))",
            Some(0),
        ),
        (
            "SELECT ('ABC'||('' COLLATE NOCASE))='abc' COLLATE BINARY",
            Some(1),
        ),
        (
            "SELECT ('ABC'||('' COLLATE BINARY))='abc' COLLATE NOCASE",
            Some(0),
        ),
        (
            "SELECT 'abc'=('ABC'||CASE '' COLLATE BINARY WHEN '' THEN '' COLLATE NOCASE END)",
            Some(0),
        ),
        (
            "SELECT 'abc'=('ABC'||CASE '' COLLATE NOCASE WHEN '' THEN '' COLLATE BINARY END)",
            Some(1),
        ),
        (
            "SELECT 'abc'=('ABC'||CASE WHEN ('' COLLATE BINARY) IS NOT NULL              THEN '' COLLATE NOCASE END)",
            Some(0),
        ),
        (
            "SELECT 'abc'=('ABC'||CASE WHEN 0 THEN abs(-9223372036854775808) COLLATE NOCASE              ELSE '' COLLATE BINARY END)",
            Some(1),
        ),
        (
            "SELECT 'abc'=('ABC'||CASE WHEN 1 THEN '' COLLATE NOCASE              ELSE abs(-9223372036854775808) COLLATE BINARY END)",
            Some(1),
        ),
        ("SELECT 'abc'=('ABC'||(NULL COLLATE NOCASE))", None),
        ("SELECT x='abc' FROM t", Some(1)),
        ("SELECT +x='abc' FROM t", Some(1)),
        ("SELECT (x||'')='abc' FROM t", Some(0)),
        ("SELECT ('abc'||('' COLLATE BINARY))=x FROM t", Some(0)),
    ];

    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA encoding='{encoding}';
             CREATE TABLE t(x TEXT COLLATE NOCASE);
             INSERT INTO t VALUES ('ABC');"
        ))
        .unwrap();

        for (sql, expected) in cases {
            let result = db.query(sql, &[]).unwrap_or_else(|err| panic!("{encoding}: {sql}: {err}"));
            assert_eq!(result.rows.len(), 1, "{encoding}: {sql}");
            assert_eq!(result.rows[0].get_i64(0), expected, "{encoding}: {sql}");
        }
    }
}

#[test]
fn group65_six_table_inner_join_tracks_all_six_distinct_schemas() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA encoding='{encoding}'; PRAGMA foreign_keys=ON;
             CREATE TABLE parent(id INTEGER PRIMARY KEY);
             CREATE TABLE child(id INTEGER PRIMARY KEY,p INTEGER REFERENCES parent);
             INSERT INTO parent VALUES(1); INSERT INTO child VALUES(1,1);
             ATTACH ':memory:' AS aux; ATTACH ':memory:' AS other; ATTACH ':memory:' AS third;
             ATTACH ':memory:' AS spare; ATTACH ':memory:' AS archive; ATTACH ':memory:' AS vault;"
        )).unwrap();
        for (schema, table, marker) in [
            ("aux", "ta", 201), ("other", "tb", 302), ("third", "tc", 403),
            ("spare", "td", 804), ("archive", "te", 905), ("vault", "tf", 1006),
        ] {
            db.execute_batch(&format!(
                "CREATE TABLE {schema}.{table}(id INTEGER PRIMARY KEY,p INTEGER,marker INTEGER);
                 INSERT INTO {schema}.{table} VALUES(1,1,{marker});"
            )).unwrap();
        }
        let sql = "SELECT a.marker,b.marker AS second_marker,c.marker AS third_marker,
                          d.marker AS fourth_marker,e.marker AS fifth_marker,f.marker+length(?1) AS sixth_marker
                   FROM aux.ta AS a JOIN other.tb AS b ON a.p=b.id JOIN third.tc AS c ON b.p=c.id
                   JOIN spare.td AS d ON c.p=d.id JOIN archive.te AS e ON d.p=e.id JOIN tf AS f ON e.p=f.id";
        let mut legacy = db.prepare_v1(sql).unwrap();
        let mut modern = db.prepare(&sql).unwrap();
        for stmt in [&mut legacy, &mut modern] {
            stmt.bind_text(1, "猫").unwrap();
        }
        let read = |stmt: &mut sqliters::Statement, sixth, reprepares| {
            let StepResult::Row(row) = stmt.step().unwrap() else {
                panic!("expected an INNER JOIN row");
            };
            assert_eq!(row.values(), [201, 302, 403, 804, 905, sixth].map(Value::Integer));
            assert_eq!(stmt.step().unwrap(), StepResult::Done);
            stmt.reset().unwrap();
            assert_eq!(stmt.c_reprepare_status().0, reprepares);
            assert_eq!(stmt.column_names(), [
                "marker", "second_marker", "third_marker", "fourth_marker", "fifth_marker", "sixth_marker",
            ]);
            assert_eq!(stmt.sql(), sql);
        };

        db.execute_batch(
            "CREATE TABLE main.tf(id INTEGER PRIMARY KEY,p INTEGER,marker INTEGER);
             INSERT INTO main.tf VALUES(1,1,506);"
        ).unwrap();
        read(&mut legacy, 1007, 0);
        read(&mut modern, 1007, 0);

        db.execute_batch("ALTER TABLE vault.tf ADD COLUMN note TEXT").unwrap();
        assert_eq!(legacy.step().unwrap_err().code, ErrorCode::Schema);
        assert_eq!(legacy.reset().unwrap_err().code, ErrorCode::Schema);
        legacy.finalize().unwrap();
        read(&mut modern, 507, 1);

        db.execute_batch("CREATE TABLE vault.extra(id INTEGER PRIMARY KEY)").unwrap();
        read(&mut modern, 507, 1);
        db.execute_batch("ALTER TABLE archive.te ADD COLUMN note TEXT").unwrap();
        read(&mut modern, 507, 2);
        modern.finalize().unwrap();
        assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
    }
}

#[test]
fn group65_six_table_left_join_preserves_unmatched_row_until_main_shadow_rebinds() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA encoding='{encoding}'; PRAGMA foreign_keys=ON;
             CREATE TABLE parent(id INTEGER PRIMARY KEY);
             CREATE TABLE child(id INTEGER PRIMARY KEY,p INTEGER REFERENCES parent);
             INSERT INTO parent VALUES(1); INSERT INTO child VALUES(1,1);
             ATTACH ':memory:' AS aux; ATTACH ':memory:' AS other; ATTACH ':memory:' AS third;
             ATTACH ':memory:' AS spare; ATTACH ':memory:' AS archive; ATTACH ':memory:' AS vault;"
        )).unwrap();
        for (schema, table, marker) in [
            ("aux", "ta", 201), ("other", "tb", 302), ("third", "tc", 403),
            ("spare", "td", 804), ("archive", "te", 905), ("vault", "tf", 1006),
        ] {
            db.execute_batch(&format!(
                "CREATE TABLE {schema}.{table}(id INTEGER PRIMARY KEY,p INTEGER,marker INTEGER);
                 INSERT INTO {schema}.{table} VALUES(1,1,{marker});"
            )).unwrap();
            if schema != "vault" {
                db.execute_batch(&format!("INSERT INTO {schema}.{table} VALUES(2,2,{})", 1000 + marker)).unwrap();
            }
        }
        let sql = "SELECT a.marker,b.marker AS second_marker,c.marker AS third_marker,
                          d.marker AS fourth_marker,e.marker AS fifth_marker,f.marker+length(?1) AS sixth_marker
                   FROM aux.ta AS a JOIN other.tb AS b ON a.p=b.id JOIN third.tc AS c ON a.p=c.id
                   JOIN spare.td AS d ON a.p=d.id JOIN archive.te AS e ON a.p=e.id LEFT JOIN tf AS f ON a.p=f.id";
        let mut legacy = db.prepare_v1(sql).unwrap();
        let mut modern = db.prepare(sql).unwrap();
        for stmt in [&mut legacy, &mut modern] {
            stmt.bind_text(1, "猫").unwrap();
        }
        let read = |stmt: &mut sqliters::Statement, first, second, reprepares| {
            let mut rows = Vec::new();
            while let StepResult::Row(row) = stmt.step().unwrap() {
                rows.push(row.values().to_vec());
            }
            rows.sort_by_key(|row| match row[0] {
                Value::Integer(marker) => marker,
                _ => panic!("expected an integer row marker"),
            });
            let mut expected = [[201, 302, 403, 804, 905], [1201, 1302, 1403, 1804, 1905]]
                .map(|values| values.into_iter().map(Value::Integer).collect::<Vec<_>>());
            expected[0].push(Value::Integer(first));
            expected[1].push(second);
            assert_eq!(rows, expected);
            stmt.reset().unwrap();
            assert_eq!(stmt.c_reprepare_status().0, reprepares);
            assert_eq!(stmt.column_names(), [
                "marker", "second_marker", "third_marker", "fourth_marker", "fifth_marker", "sixth_marker",
            ]);
            assert_eq!(stmt.sql(), sql);
        };

        db.execute_batch(
            "CREATE TABLE main.tf(id INTEGER PRIMARY KEY,p INTEGER,marker INTEGER);
             INSERT INTO main.tf VALUES(1,1,506),(2,2,1506);"
        ).unwrap();
        read(&mut legacy, 1007, Value::Null, 0);
        read(&mut modern, 1007, Value::Null, 0);

        db.execute_batch("ALTER TABLE vault.tf ADD COLUMN note TEXT").unwrap();
        assert_eq!(legacy.step().unwrap_err().code, ErrorCode::Schema);
        assert_eq!(legacy.reset().unwrap_err().code, ErrorCode::Schema);
        legacy.finalize().unwrap();
        read(&mut modern, 507, Value::Integer(1507), 1);

        db.execute_batch("CREATE TABLE vault.extra(id INTEGER PRIMARY KEY)").unwrap();
        read(&mut modern, 507, Value::Integer(1507), 1);
        db.execute_batch("ALTER TABLE archive.te ADD COLUMN note TEXT").unwrap();
        read(&mut modern, 507, Value::Integer(1507), 2);
        modern.finalize().unwrap();
        assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
    }
}

#[test]
fn group64_binary_sort_uses_a_separate_text_key_in_strict_without_rowid() {
    use sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_SORT;

    for (encoding, width) in [("UTF-8", 3100), ("UTF-16le", 1550), ("UTF-16be", 1550)] {
        let path = std::env::temp_dir().join(format!("sqliters-strict-binary-{encoding}-{}.db", std::process::id()));
        let fixture = Command::new(c_p2a_helper()).arg(&path).arg(format!(
            "PRAGMA page_size=512; PRAGMA encoding='{encoding}'; PRAGMA foreign_keys=ON;
             CREATE TABLE parents(id INTEGER PRIMARY KEY) STRICT;
             INSERT INTO parents VALUES(1),(2);
             CREATE TABLE items(v TEXT, p INTEGER REFERENCES parents(id), id INTEGER, bucket INT,
                                PRIMARY KEY(bucket DESC,id)) WITHOUT ROWID, STRICT;
             WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<52)
             INSERT INTO items SELECT printf('%02d',x%4)||substr(hex(zeroblob(1600)),1,{width}-2),1+x%2,x,x%5 FROM n;
             PRAGMA foreign_key_check; PRAGMA integrity_check;"
        )).output().unwrap();
        assert!(fixture.status.success(), "{}", String::from_utf8_lossy(&fixture.stderr));
        assert_eq!(fixture.stdout, b"ok\n");
        let before = std::fs::read(&path).unwrap();

        let db = Connection::open_with_flags(&path, sqliters::vfs::OpenFlags::READONLY).unwrap();
        db.execute_batch("PRAGMA cache_size=1; PRAGMA temp_store=FILE; PRAGMA threads=2;").unwrap();
        let sql = "SELECT id FROM items ORDER BY v COLLATE BINARY NULLS LAST,bucket DESC,id DESC";
        let mut legacy = db.prepare_v1(sql).unwrap();
        let mut held = db.prepare(sql).unwrap();
        let caller = std::thread::current().id();
        let worker_calls = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&worker_calls);
        db.register_collation("BINARY", move |left, right| {
            if std::thread::current().id() != caller {
                observed.fetch_add(1, AtomicOrdering::Relaxed);
            }
            right.cmp(left)
        }).unwrap();

        let expired = legacy.step().unwrap_err();
        assert_eq!((expired.extended_code, expired.message.as_str()), (1, "not an error"));
        assert_eq!(legacy.finalize().unwrap_err().extended_code, 17);
        let overridden = encoding == "UTF-8";
        let mut expected: Vec<i64> = (1..=52).collect();
        expected.sort_by_key(|&id| (if overridden { -(id % 4) } else { id % 4 }, -(id % 5), -id));
        for &id in &expected {
            let StepResult::Row(row) = held.step().unwrap() else { panic!("missing sorted row"); };
            assert_eq!(row.get_i64(0), Some(id));
        }
        assert!(matches!(held.step().unwrap(), StepResult::Done));
        assert_eq!(held.machine_stmt_status(SQLITE_STMTSTATUS_SORT, true), 1);
        held.reset().unwrap();
        let workers = worker_calls.load(AtomicOrdering::Relaxed);
        assert_eq!(workers > 0, overridden);

        let mut topn = db.prepare(&format!("{sql} LIMIT ?1 OFFSET ?2")).unwrap();
        topn.bind(1, Value::Integer(7)).unwrap();
        topn.bind(2, Value::Integer(2)).unwrap();
        for &id in &expected[2..9] {
            let StepResult::Row(row) = topn.step().unwrap() else { panic!("missing top-N row"); };
            assert_eq!(row.get_i64(0), Some(id));
        }
        assert!(matches!(topn.step().unwrap(), StepResult::Done));
        assert_eq!(topn.machine_stmt_status(SQLITE_STMTSTATUS_SORT, true), 1);
        assert_eq!(worker_calls.load(AtomicOrdering::Relaxed), workers);
        topn.finalize().unwrap();
        held.finalize().unwrap();
        drop(db);
        assert_eq!(std::fs::read(&path).unwrap(), before);
        std::fs::remove_file(path).unwrap();
    }
}

#[test]
fn group65_six_table_two_left_joins_keep_unqualified_nullable_sources_bound() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        for (key, second_c) in [("a.p", Value::Null), ("b.p", Value::Integer(1403))] {
            let db = Connection::open_in_memory().unwrap();
            db.execute_batch(&format!(
                "PRAGMA encoding='{encoding}'; PRAGMA foreign_keys=ON;
                 CREATE TABLE parent(id INTEGER PRIMARY KEY);
                 CREATE TABLE child(id INTEGER PRIMARY KEY,p INTEGER REFERENCES parent);
                 INSERT INTO parent VALUES(1); INSERT INTO child VALUES(1,1);
                 ATTACH ':memory:' AS aux; ATTACH ':memory:' AS other; ATTACH ':memory:' AS third;
                 ATTACH ':memory:' AS spare; ATTACH ':memory:' AS archive; ATTACH ':memory:' AS vault;"
            )).unwrap();
            for (schema, table, marker, has_second) in [
                ("aux", "ta", 201, true), ("other", "tb", 302, false),
                ("third", "tc", 403, second_c != Value::Null), ("spare", "td", 804, true),
                ("archive", "te", 905, true), ("vault", "tf", 1006, true),
            ] {
                db.execute_batch(&format!(
                    "CREATE TABLE {schema}.{table}(id INTEGER PRIMARY KEY,p INTEGER,marker INTEGER);
                     INSERT INTO {schema}.{table} VALUES(1,1,{marker});"
                )).unwrap();
                if has_second {
                    db.execute_batch(&format!("INSERT INTO {schema}.{table} VALUES(2,2,{})", 1000 + marker)).unwrap();
                }
            }
            let sql = format!(
                "SELECT a.marker,b.marker AS first_nullable,c.marker AS second_nullable,
                        d.marker AS fourth_marker,e.marker AS fifth_marker,f.marker+length(?1) AS sixth_marker
                 FROM ta AS a LEFT JOIN tb AS b ON a.p=b.id LEFT JOIN tc AS c ON {key}=c.id
                 JOIN td AS d ON a.p=d.id JOIN te AS e ON a.p=e.id JOIN tf AS f ON a.p=f.id"
            );
            let mut legacy = db.prepare_v1(&sql).unwrap();
            let mut modern = db.prepare(&sql).unwrap();
            for stmt in [&mut legacy, &mut modern] {
                stmt.bind_text(1, "猫").unwrap();
            }
            let read = |stmt: &mut sqliters::Statement, first_b, second_b, second_c, reprepares| {
                let mut rows = Vec::new();
                while let StepResult::Row(row) = stmt.step().unwrap() {
                    rows.push(row.values().to_vec());
                }
                rows.sort_by_key(|row| match row[0] {
                    Value::Integer(marker) => marker,
                    _ => panic!("expected an integer row marker"),
                });
                assert_eq!(rows, [
                    [201, first_b, 403, 804, 905, 1007].map(Value::Integer).to_vec(),
                    vec![Value::Integer(1201), second_b, second_c, Value::Integer(1804),
                         Value::Integer(1905), Value::Integer(2007)],
                ]);
                stmt.reset().unwrap();
                assert_eq!(stmt.c_reprepare_status().0, reprepares);
                assert_eq!(stmt.column_names(), [
                    "marker", "first_nullable", "second_nullable", "fourth_marker", "fifth_marker", "sixth_marker",
                ]);
                assert_eq!(stmt.sql(), sql);
            };

            db.execute_batch("CREATE TABLE main.extra(id INTEGER PRIMARY KEY)").unwrap();
            read(&mut legacy, 302, Value::Null, Value::Null, 0);
            read(&mut modern, 302, Value::Null, Value::Null, 0);

            db.execute_batch(
                "CREATE TEMP TABLE tb(id INTEGER PRIMARY KEY,p INTEGER,marker INTEGER);
                 INSERT INTO temp.tb VALUES(1,1,602),(2,2,1602);"
            ).unwrap();
            assert_eq!(legacy.step().unwrap_err().code, ErrorCode::Schema);
            assert_eq!(legacy.reset().unwrap_err().code, ErrorCode::Schema);
            legacy.finalize().unwrap();
            read(&mut modern, 602, Value::Integer(1602), second_c.clone(), 1);

            db.execute_batch("CREATE TABLE other.extra(id INTEGER PRIMARY KEY)").unwrap();
            read(&mut modern, 602, Value::Integer(1602), second_c.clone(), 1);
            db.execute_batch("ALTER TABLE vault.tf ADD COLUMN note TEXT").unwrap();
            read(&mut modern, 602, Value::Integer(1602), second_c, 2);
            modern.finalize().unwrap();
            assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
        }
    }
}

#[test]
fn group65_six_table_three_left_joins_keep_unqualified_nullable_sources_bound() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        for cascade in [false, true] {
            let db = Connection::open_in_memory().unwrap();
            db.execute_batch(&format!(
                "PRAGMA encoding='{encoding}'; PRAGMA foreign_keys=ON;
                 CREATE TABLE parent(id INTEGER PRIMARY KEY);
                 CREATE TABLE child(id INTEGER PRIMARY KEY,p INTEGER REFERENCES parent);
                 INSERT INTO parent VALUES(1); INSERT INTO child VALUES(1,1);
                 ATTACH ':memory:' AS aux; ATTACH ':memory:' AS other; ATTACH ':memory:' AS third;
                 ATTACH ':memory:' AS spare; ATTACH ':memory:' AS archive; ATTACH ':memory:' AS vault;"
            )).unwrap();
            for (schema, table, marker, has_second) in [
                ("aux", "ta", 201, true), ("other", "tb", 302, false),
                ("third", "tc", 403, cascade), ("spare", "td", 804, cascade),
                ("archive", "te", 905, true), ("vault", "tf", 1006, true),
            ] {
                db.execute_batch(&format!(
                    "CREATE TABLE {schema}.{table}(id INTEGER PRIMARY KEY,p INTEGER,marker INTEGER);
                     INSERT INTO {schema}.{table} VALUES(1,1,{marker});"
                )).unwrap();
                if has_second {
                    db.execute_batch(&format!("INSERT INTO {schema}.{table} VALUES(2,2,{})", 1000 + marker)).unwrap();
                }
            }
            let second_key = if cascade { "b.p" } else { "a.p" };
            let third_key = if cascade { "c.p" } else { "a.p" };
            let sql = format!(
                "SELECT a.marker,b.marker AS first_nullable,c.marker AS second_nullable,
                        d.marker AS third_nullable,e.marker AS fifth_marker,f.marker+length(?1) AS sixth_marker
                 FROM ta AS a LEFT JOIN tb AS b ON a.p=b.id LEFT JOIN tc AS c ON {second_key}=c.id
                 LEFT JOIN td AS d ON {third_key}=d.id JOIN te AS e ON a.p=e.id JOIN tf AS f ON a.p=f.id"
            );
            let mut legacy = db.prepare_v1(&sql).unwrap();
            let mut modern = db.prepare(&sql).unwrap();
            for stmt in [&mut legacy, &mut modern] {
                stmt.bind_text(1, "猫").unwrap();
            }
            let read = |stmt: &mut sqliters::Statement, first_b, rebound, reprepares| {
                let mut rows = Vec::new();
                while let StepResult::Row(row) = stmt.step().unwrap() {
                    rows.push(row.values().to_vec());
                }
                rows.sort_by_key(|row| match row[0] {
                    Value::Integer(marker) => marker,
                    _ => panic!("expected an integer row marker"),
                });
                let second_b = if rebound { Value::Integer(1602) } else { Value::Null };
                let second_c = if rebound && cascade { Value::Integer(1403) } else { Value::Null };
                let second_d = if rebound && cascade { Value::Integer(1804) } else { Value::Null };
                assert_eq!(rows, [
                    [201, first_b, 403, 804, 905, 1007].map(Value::Integer).to_vec(),
                    vec![Value::Integer(1201), second_b, second_c, second_d,
                         Value::Integer(1905), Value::Integer(2007)],
                ]);
                stmt.reset().unwrap();
                assert_eq!(stmt.c_reprepare_status().0, reprepares);
                assert_eq!(stmt.column_names(), [
                    "marker", "first_nullable", "second_nullable", "third_nullable", "fifth_marker", "sixth_marker",
                ]);
                assert_eq!(stmt.sql(), sql);
            };

            db.execute_batch("CREATE TABLE main.extra(id INTEGER PRIMARY KEY)").unwrap();
            read(&mut legacy, 302, false, 0);
            read(&mut modern, 302, false, 0);

            db.execute_batch(
                "CREATE TEMP TABLE tb(id INTEGER PRIMARY KEY,p INTEGER,marker INTEGER);
                 INSERT INTO temp.tb VALUES(1,1,602),(2,2,1602);"
            ).unwrap();
            assert_eq!(legacy.step().unwrap_err().code, ErrorCode::Schema);
            assert_eq!(legacy.reset().unwrap_err().code, ErrorCode::Schema);
            legacy.finalize().unwrap();
            read(&mut modern, 602, true, 1);

            db.execute_batch("CREATE TABLE other.extra(id INTEGER PRIMARY KEY)").unwrap();
            read(&mut modern, 602, true, 1);
            db.execute_batch("ALTER TABLE vault.tf ADD COLUMN note TEXT").unwrap();
            read(&mut modern, 602, true, 2);
            modern.finalize().unwrap();
            assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
        }
    }
}

#[test]
fn group64_named_collation_alias_streams_covering_index_without_callbacks() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    let sql = r#"SELECT y COLLATE "reverse sort" AS label FROM xy ORDER BY label"#;
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let connection = Connection::open_in_memory().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&calls);
        connection.register_collation("reverse sort", move |left, right| {
            observed.fetch_add(1, Ordering::Relaxed);
            right.cmp(left)
        }).unwrap();
        connection.execute_batch(&format!(
            "PRAGMA encoding='{encoding}'; CREATE TABLE xy(y);
             INSERT INTO xy VALUES ('one'), ('two'), ('three');"
        )).unwrap();
        assert!(connection.select_uses_temp_sort(sql));
        let collected = || connection.query(sql, &[]).unwrap().rows.iter()
            .map(|row| row.get_str(0).unwrap().to_owned()).collect::<Vec<_>>();
        assert_eq!(collected(), ["two", "three", "one"]);
        assert!(calls.load(Ordering::Relaxed) > 0);

        connection.execute(r#"CREATE INDEX xy_i2 ON xy(y COLLATE "reverse sort")"#).unwrap();
        calls.store(0, Ordering::Relaxed);
        assert!(!connection.select_uses_temp_sort(sql));
        assert_eq!(collected(), ["two", "three", "one"]);
        assert_eq!(calls.load(Ordering::Relaxed), 0, "{encoding}");
        assert!(connection.select_uses_temp_sort("SELECT y AS label FROM xy ORDER BY label"));
    }
}

#[test]
fn group64_strict_without_rowid_stock_binary_sort_counts_across_reset() {
    use sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_SORT;

    for (encoding, width) in [("UTF-8", 3100), ("UTF-16le", 1550), ("UTF-16be", 1550)] {
        let path = std::env::temp_dir().join(format!("sqliters-strict-stock-sort-{encoding}-{}.db", std::process::id()));
        let created = Command::new(c_p2a_helper()).arg(&path).arg(format!(
            "PRAGMA page_size=512; PRAGMA encoding='{encoding}';
             CREATE TABLE items(v TEXT,id INTEGER,bucket INT,PRIMARY KEY(bucket DESC,id)) WITHOUT ROWID, STRICT;
             WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<52)
             INSERT INTO items SELECT printf('%02d',x%4)||substr(hex(zeroblob(1600)),1,{width}-2), x, x%5 FROM n;
             PRAGMA integrity_check;"
        )).output().unwrap();
        assert!(created.status.success(), "{}", String::from_utf8_lossy(&created.stderr));
        assert_eq!(created.stdout, b"ok\n");
        let before = std::fs::read(&path).unwrap();
        let db = Connection::open_with_flags(&path, sqliters::vfs::OpenFlags::READONLY).unwrap();
        db.execute_batch("PRAGMA cache_size=1; PRAGMA temp_store=FILE;").unwrap();

        let sql = "SELECT id FROM items ORDER BY v COLLATE BINARY NULLS LAST,bucket DESC,id DESC";
        let mut expected: Vec<i64> = (1..=52).collect();
        expected.sort_by_key(|&id| (id % 4, -(id % 5), -id));
        for v1 in [true, false] {
            db.execute_batch("PRAGMA threads=0").unwrap();
            let mut statement = if v1 { db.prepare_v1(sql).unwrap() } else { db.prepare(sql).unwrap() };
            let StepResult::Row(first) = statement.step().unwrap() else { panic!("missing initial sorted row"); };
            assert_eq!(first.get_i64(0), Some(expected[0]));
            assert_eq!(statement.machine_stmt_status(SQLITE_STMTSTATUS_SORT, false), 1);
            db.execute_batch("PRAGMA threads=2").unwrap();
            statement.reset().unwrap();
            for &id in &expected {
                let StepResult::Row(row) = statement.step().unwrap() else { panic!("missing row after reset"); };
                assert_eq!(row.get_i64(0), Some(id));
            }
            assert!(matches!(statement.step().unwrap(), StepResult::Done));
            assert_eq!(statement.machine_stmt_status(SQLITE_STMTSTATUS_SORT, true), 2);
            statement.finalize().unwrap();
        }

        let mut topn = db.prepare(&format!("{sql} LIMIT 7 OFFSET 2")).unwrap();
        for &id in &expected[2..9] {
            let StepResult::Row(row) = topn.step().unwrap() else { panic!("missing top-N row"); };
            assert_eq!(row.get_i64(0), Some(id));
        }
        assert!(matches!(topn.step().unwrap(), StepResult::Done));
        assert_eq!(topn.machine_stmt_status(SQLITE_STMTSTATUS_SORT, true), 1);
        topn.finalize().unwrap();
        drop(db);
        assert_eq!(std::fs::read(&path).unwrap(), before);
        std::fs::remove_file(path).unwrap();
    }
}

#[test]
fn group65_six_table_four_left_joins_keep_unqualified_nullable_sources_bound() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        for inner_uses_nullable in [false, true] {
            let db = Connection::open_in_memory().unwrap();
            db.execute_batch(&format!(
                "PRAGMA encoding='{encoding}'; PRAGMA foreign_keys=ON;
                 CREATE TABLE parent(id INTEGER PRIMARY KEY);
                 CREATE TABLE child(id INTEGER PRIMARY KEY,p INTEGER REFERENCES parent);
                 INSERT INTO parent VALUES(1); INSERT INTO child VALUES(1,1);
                 ATTACH ':memory:' AS aux; ATTACH ':memory:' AS other; ATTACH ':memory:' AS third;
                 ATTACH ':memory:' AS spare; ATTACH ':memory:' AS archive; ATTACH ':memory:' AS vault;"
            )).unwrap();
            for (schema, table, marker, has_second) in [
                ("aux", "ta", 201, true), ("other", "tb", 302, false),
                ("third", "tc", 403, false), ("spare", "td", 804, false),
                ("archive", "te", 905, false), ("vault", "tf", 1006, true),
            ] {
                db.execute_batch(&format!(
                    "CREATE TABLE {schema}.{table}(id INTEGER PRIMARY KEY,p INTEGER,marker INTEGER);
                     INSERT INTO {schema}.{table} VALUES(1,1,{marker});"
                )).unwrap();
                if has_second {
                    db.execute_batch(&format!("INSERT INTO {schema}.{table} VALUES(2,2,{})", 1000 + marker)).unwrap();
                }
            }
            let key = if inner_uses_nullable { "b.p" } else { "a.p" };
            let sql = format!(
                "SELECT a.marker,b.marker AS first_nullable,c.marker AS second_nullable,
                        d.marker AS third_nullable,e.marker AS fourth_nullable,f.marker+length(?1) AS sixth_marker
                 FROM ta AS a LEFT JOIN tb AS b ON a.p=b.id LEFT JOIN tc AS c ON a.p=c.id
                 LEFT JOIN td AS d ON a.p=d.id LEFT JOIN te AS e ON a.p=e.id JOIN tf AS f ON {key}=f.id"
            );
            let mut legacy = db.prepare_v1(&sql).unwrap();
            let mut modern = db.prepare(&sql).unwrap();
            for stmt in [&mut legacy, &mut modern] {
                stmt.bind_text(1, "猫").unwrap();
            }
            let read = |stmt: &mut sqliters::Statement, first_b, rebound, reprepares| {
                let mut rows = Vec::new();
                while let StepResult::Row(row) = stmt.step().unwrap() {
                    rows.push(row.values().to_vec());
                }
                rows.sort_by_key(|row| match row[0] {
                    Value::Integer(marker) => marker,
                    _ => panic!("expected an integer row marker"),
                });
                let mut expected = vec![[201, first_b, 403, 804, 905, 1007].map(Value::Integer).to_vec()];
                if rebound || !inner_uses_nullable {
                    let second_b = if rebound { Value::Integer(1602) } else { Value::Null };
                    expected.push(vec![Value::Integer(1201), second_b, Value::Null, Value::Null,
                                       Value::Null, Value::Integer(2007)]);
                }
                assert_eq!(rows, expected);
                stmt.reset().unwrap();
                assert_eq!(stmt.c_reprepare_status().0, reprepares);
                assert_eq!(stmt.column_names(), [
                    "marker", "first_nullable", "second_nullable", "third_nullable", "fourth_nullable", "sixth_marker",
                ]);
                assert_eq!(stmt.sql(), sql);
            };

            db.execute_batch("CREATE TABLE main.extra(id INTEGER PRIMARY KEY)").unwrap();
            read(&mut legacy, 302, false, 0);
            read(&mut modern, 302, false, 0);

            db.execute_batch(
                "CREATE TEMP TABLE tb(id INTEGER PRIMARY KEY,p INTEGER,marker INTEGER);
                 INSERT INTO temp.tb VALUES(1,1,602),(2,2,1602);"
            ).unwrap();
            assert_eq!(legacy.step().unwrap_err().code, ErrorCode::Schema);
            assert_eq!(legacy.reset().unwrap_err().code, ErrorCode::Schema);
            legacy.finalize().unwrap();
            read(&mut modern, 602, true, 1);

            db.execute_batch("CREATE TABLE other.extra(id INTEGER PRIMARY KEY)").unwrap();
            read(&mut modern, 602, true, 1);
            db.execute_batch("ALTER TABLE vault.tf ADD COLUMN note TEXT").unwrap();
            read(&mut modern, 602, true, 2);
            modern.finalize().unwrap();
            assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
        }
    }
}

#[test]
fn group64_inherited_application_collation_streams_forward_covering_index() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    let sql = "SELECT x FROM xy ORDER BY x ASC";
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&calls);
        db.register_collation("reverse sort", move |left, right| {
            count.fetch_add(1, Ordering::Relaxed);
            right.cmp(left)
        }).unwrap();
        db.execute_batch(&format!(
            r#"PRAGMA encoding='{encoding}'; CREATE TABLE xy(x COLLATE "reverse sort");
               INSERT INTO xy VALUES ('one'), ('two'), ('three');"#
        )).unwrap();
        let read = |sql| db.query(sql, &[]).unwrap().rows.iter()
            .map(|row| row.get_str(0).unwrap().to_owned()).collect::<Vec<_>>();

        assert!(db.select_uses_temp_sort(sql));
        assert_eq!(read(sql), ["two", "three", "one"]);
        assert!(calls.load(Ordering::Relaxed) > 0);

        db.execute("CREATE INDEX xy_i ON xy(x)").unwrap();
        calls.store(0, Ordering::Relaxed);
        assert!(!db.select_uses_temp_sort(sql));
        assert_eq!(read(sql), ["two", "three", "one"]);
        assert_eq!(calls.load(Ordering::Relaxed), 0, "{encoding}");
        assert_eq!(read("SELECT x FROM xy ORDER BY x DESC"), ["one", "three", "two"]);
        assert_eq!(read("SELECT x FROM xy ORDER BY x COLLATE BINARY ASC"), ["one", "three", "two"]);

        db.execute(r#"REINDEX "reverse sort""#).unwrap();
        calls.store(0, Ordering::Relaxed);
        assert_eq!(read(sql), ["two", "three", "one"]);
        assert_eq!(calls.load(Ordering::Relaxed), 0, "{encoding}");
        assert!(db.remove_collation("reverse sort").unwrap());
        assert_eq!(db.query(sql, &[]).unwrap_err().message, "no such collation sequence: reverse sort");
    }
}

#[test]
fn group64_explicit_order_application_collation_streams_forward_covering_index() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    let sql = r#"SELECT x FROM xy ORDER BY x COLLATE "reverse sort" ASC"#;
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&calls);
        db.register_collation("reverse sort", move |left, right| {
            observed.fetch_add(1, Ordering::Relaxed);
            right.cmp(left)
        }).unwrap();
        db.execute_batch(&format!(
            "PRAGMA encoding='{encoding}'; CREATE TABLE xy(x TEXT);
             INSERT INTO xy VALUES ('one'), ('two'), ('three');"
        )).unwrap();
        let read = |sql| db.query(sql, &[]).unwrap().rows.iter()
            .map(|row| row.get_str(0).unwrap().to_owned()).collect::<Vec<_>>();

        assert!(db.select_uses_temp_sort(sql));
        assert_eq!(read(sql), ["two", "three", "one"]);
        assert!(calls.load(Ordering::Relaxed) > 0);

        db.execute(r#"CREATE INDEX xy_i ON xy(x COLLATE "reverse sort")"#).unwrap();
        calls.store(0, Ordering::Relaxed);
        assert!(!db.select_uses_temp_sort(sql));
        assert_eq!(read(sql), ["two", "three", "one"]);
        assert_eq!(calls.load(Ordering::Relaxed), 0, "{encoding}");
        assert!(db.select_uses_temp_sort("SELECT x FROM xy ORDER BY x COLLATE BINARY ASC"));
        assert_eq!(read("SELECT x FROM xy ORDER BY x COLLATE BINARY ASC"), ["one", "three", "two"]);

        let observed = Arc::clone(&calls);
        db.register_collation("reverse sort", move |left, right| {
            observed.fetch_add(1, Ordering::Relaxed);
            left.cmp(right)
        }).unwrap();
        db.execute(r#"REINDEX "reverse sort""#).unwrap();
        calls.store(0, Ordering::Relaxed);
        assert!(!db.select_uses_temp_sort(sql));
        assert_eq!(read(sql), ["one", "three", "two"]);
        assert_eq!(calls.load(Ordering::Relaxed), 0, "{encoding}");
        assert!(db.remove_collation("reverse sort").unwrap());
        assert_eq!(db.query(sql, &[]).unwrap_err().message, "no such collation sequence: reverse sort");
    }
}

#[test]
fn group65_six_table_five_left_joins_keep_unqualified_nullable_sources_bound() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        for cascade in [false, true] {
            let db = Connection::open_in_memory().unwrap();
            db.execute_batch(&format!(
                "PRAGMA encoding='{encoding}'; PRAGMA foreign_keys=ON;
                 CREATE TABLE parent(id INTEGER PRIMARY KEY);
                 CREATE TABLE child(id INTEGER PRIMARY KEY,p INTEGER REFERENCES parent);
                 INSERT INTO parent VALUES(1); INSERT INTO child VALUES(1,1);
                 ATTACH ':memory:' AS aux; ATTACH ':memory:' AS other; ATTACH ':memory:' AS third;
                 ATTACH ':memory:' AS spare; ATTACH ':memory:' AS archive; ATTACH ':memory:' AS vault;"
            )).unwrap();
            for (schema, table, marker, has_second) in [
                ("aux", "ta", 201, true), ("other", "tb", 302, false),
                ("third", "tc", 403, cascade), ("spare", "td", 804, cascade),
                ("archive", "te", 905, cascade), ("vault", "tf", 1006, cascade),
            ] {
                db.execute_batch(&format!(
                    "CREATE TABLE {schema}.{table}(id INTEGER PRIMARY KEY,p INTEGER,marker INTEGER);
                     INSERT INTO {schema}.{table} VALUES(1,1,{marker});"
                )).unwrap();
                if has_second {
                    db.execute_batch(&format!("INSERT INTO {schema}.{table} VALUES(2,2,{})", 1000 + marker)).unwrap();
                }
            }
            let [c_key, d_key, e_key, f_key] = if cascade {
                ["b.p", "c.p", "d.p", "e.p"]
            } else {
                ["a.p"; 4]
            };
            let sql = format!(
                "SELECT a.marker,b.marker AS first_nullable,c.marker AS second_nullable,
                        d.marker AS third_nullable,e.marker AS fourth_nullable,f.marker+length(?1) AS fifth_nullable
                 FROM ta AS a LEFT JOIN tb AS b ON a.p=b.id LEFT JOIN tc AS c ON {c_key}=c.id
                 LEFT JOIN td AS d ON {d_key}=d.id LEFT JOIN te AS e ON {e_key}=e.id
                 LEFT JOIN tf AS f ON {f_key}=f.id"
            );
            let mut legacy = db.prepare_v1(&sql).unwrap();
            let mut modern = db.prepare(&sql).unwrap();
            for stmt in [&mut legacy, &mut modern] {
                stmt.bind_text(1, "猫").unwrap();
            }
            let read = |stmt: &mut sqliters::Statement, first_b, rebound, reprepares| {
                let mut rows = Vec::new();
                while let StepResult::Row(row) = stmt.step().unwrap() {
                    rows.push(row.values().to_vec());
                }
                rows.sort_by_key(|row| match row[0] {
                    Value::Integer(marker) => marker,
                    _ => panic!("expected an integer row marker"),
                });
                let second_b = if rebound { Value::Integer(1602) } else { Value::Null };
                let mut second_row = vec![Value::Integer(1201), second_b];
                second_row.extend([1403, 1804, 1905, 2007].map(|value| {
                    if rebound && cascade { Value::Integer(value) } else { Value::Null }
                }));
                assert_eq!(rows, [
                    [201, first_b, 403, 804, 905, 1007].map(Value::Integer).to_vec(),
                    second_row,
                ]);
                stmt.reset().unwrap();
                assert_eq!(stmt.c_reprepare_status().0, reprepares);
                assert_eq!(stmt.column_names(), [
                    "marker", "first_nullable", "second_nullable", "third_nullable", "fourth_nullable", "fifth_nullable",
                ]);
                assert_eq!(stmt.sql(), sql);
            };

            db.execute_batch("CREATE TABLE main.extra(id INTEGER PRIMARY KEY)").unwrap();
            read(&mut legacy, 302, false, 0);
            read(&mut modern, 302, false, 0);

            db.execute_batch(
                "CREATE TEMP TABLE tb(id INTEGER PRIMARY KEY,p INTEGER,marker INTEGER);
                 INSERT INTO temp.tb VALUES(1,1,602),(2,2,1602);"
            ).unwrap();
            assert_eq!(legacy.step().unwrap_err().code, ErrorCode::Schema);
            assert_eq!(legacy.reset().unwrap_err().code, ErrorCode::Schema);
            legacy.finalize().unwrap();
            read(&mut modern, 602, true, 1);

            db.execute_batch("CREATE TABLE other.extra(id INTEGER PRIMARY KEY)").unwrap();
            read(&mut modern, 602, true, 1);
            db.execute_batch("ALTER TABLE vault.tf ADD COLUMN note TEXT").unwrap();
            read(&mut modern, 602, true, 2);
            modern.finalize().unwrap();
            assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
        }
    }
}

#[test]
fn group64_strict_without_rowid_pk_scan_counts_next_without_sorting() {
    use sqliters_vdbe::vdbe::{SQLITE_STMTSTATUS_FULLSCAN_STEP, SQLITE_STMTSTATUS_SORT};

    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let path = std::env::temp_dir().join(format!("sqliters-strict-pk-scan-{encoding}-{}.db", std::process::id()));
        let created = Command::new(c_p2a_helper()).arg(&path).arg(format!(
            "PRAGMA encoding='{encoding}';
             CREATE TABLE items(id INTEGER,bucket INT,PRIMARY KEY(bucket DESC,id)) WITHOUT ROWID, STRICT;
             WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<12)
             INSERT INTO items SELECT x,x%3 FROM n;
             PRAGMA integrity_check;"
        )).output().unwrap();
        assert!(created.status.success(), "{}", String::from_utf8_lossy(&created.stderr));
        assert_eq!(created.stdout, b"ok\n");
        let before = std::fs::read(&path).unwrap();
        let db = Connection::open_with_flags(&path, sqliters::vfs::OpenFlags::READONLY).unwrap();

        for v1 in [true, false] {
            for (order, first) in [("bucket DESC,id ASC", 8), ("bucket ASC,id DESC", 6)] {
                db.execute_batch("PRAGMA threads=0").unwrap();
                let sql = format!("SELECT id FROM items ORDER BY {order} LIMIT 7 OFFSET 2");
                let mut stmt = if v1 { db.prepare_v1(&sql).unwrap() } else { db.prepare(&sql).unwrap() };
                let StepResult::Row(row) = stmt.step().unwrap() else { panic!("missing first row"); };
                assert_eq!(row.get_i64(0), Some(first));
                assert_eq!(stmt.machine_stmt_status(SQLITE_STMTSTATUS_FULLSCAN_STEP, false), 2);
                db.execute_batch("PRAGMA threads=2").unwrap();
                stmt.reset().unwrap();
                assert_eq!(stmt.machine_stmt_status(SQLITE_STMTSTATUS_FULLSCAN_STEP, false), 2);
                let mut rows = 0;
                while matches!(stmt.step().unwrap(), StepResult::Row(_)) {
                    rows += 1;
                }
                assert_eq!(rows, 7);
                assert_eq!(stmt.machine_stmt_status(SQLITE_STMTSTATUS_FULLSCAN_STEP, true), 10);
                assert_eq!(stmt.machine_stmt_status(SQLITE_STMTSTATUS_FULLSCAN_STEP, false), 0);
                assert_eq!(stmt.machine_stmt_status(SQLITE_STMTSTATUS_SORT, true), 0);
                stmt.finalize().unwrap();
            }
        }
        drop(db);
        assert_eq!(std::fs::read(&path).unwrap(), before);
        std::fs::remove_file(path).unwrap();
    }
}

#[test]
fn group65_seven_table_inner_joins_keep_unqualified_sources_bound() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        for chain in [false, true] {
            let db = Connection::open_in_memory().unwrap();
            db.execute_batch(&format!(
                "PRAGMA encoding='{encoding}'; PRAGMA foreign_keys=ON;
                 CREATE TABLE parent(id INTEGER PRIMARY KEY);
                 CREATE TABLE child(id INTEGER PRIMARY KEY,p INTEGER REFERENCES parent);
                 INSERT INTO parent VALUES(1); INSERT INTO child VALUES(1,1);
                 ATTACH ':memory:' AS aux; ATTACH ':memory:' AS other;
                 CREATE TEMP TABLE occupied(id INTEGER PRIMARY KEY);"
            )).unwrap();
            for (schema, table, marker) in [
                ("aux", "ta", 201), ("other", "tb", 302), ("other", "tc", 303),
                ("other", "td", 304), ("other", "te", 305), ("other", "tf", 306),
                ("other", "tg", 307),
            ] {
                db.execute_batch(&format!(
                    "CREATE TABLE {schema}.{table}(id INTEGER PRIMARY KEY,p INTEGER,marker INTEGER);
                     INSERT INTO {schema}.{table} VALUES(1,1,{marker}),(2,2,{});",
                    1000 + marker
                )).unwrap();
            }
            let [c_key, d_key, e_key, f_key, g_key] = if chain {
                ["b.p", "c.p", "d.p", "e.p", "f.p"]
            } else {
                ["a.p"; 5]
            };
            let sql = format!(
                "SELECT a.marker AS first_marker,b.marker AS second_marker,c.marker AS third_marker,
                        d.marker AS fourth_marker,e.marker AS fifth_marker,f.marker AS sixth_marker,
                        g.marker+length(?1) AS seventh_marker
                 FROM ta AS a INNER JOIN tb AS b ON a.p=b.id INNER JOIN tc AS c ON {c_key}=c.id
                 INNER JOIN td AS d ON {d_key}=d.id INNER JOIN te AS e ON {e_key}=e.id
                 INNER JOIN tf AS f ON {f_key}=f.id INNER JOIN tg AS g ON {g_key}=g.id"
            );
            let mut legacy = db.prepare_v1(&sql).unwrap();
            let mut modern = db.prepare(&sql).unwrap();
            for stmt in [&mut legacy, &mut modern] {
                stmt.bind_text(1, "猫").unwrap();
            }
            let read = |stmt: &mut sqliters::Statement, last, reprepares| {
                let mut rows = Vec::new();
                while let StepResult::Row(row) = stmt.step().unwrap() {
                    rows.push(row.values().to_vec());
                }
                rows.sort_by_key(|row| match row[0] {
                    Value::Integer(marker) => marker,
                    _ => panic!("expected an integer row marker"),
                });
                let markers = [201, 302, 303, 304, 305, 306, last];
                assert_eq!(rows, [
                    markers.map(Value::Integer).to_vec(),
                    markers.map(|marker| Value::Integer(1000 + marker)).to_vec(),
                ]);
                stmt.reset().unwrap();
                assert_eq!(stmt.c_reprepare_status().0, reprepares);
                assert_eq!(stmt.column_names(), [
                    "first_marker", "second_marker", "third_marker", "fourth_marker",
                    "fifth_marker", "sixth_marker", "seventh_marker",
                ]);
                assert_eq!(stmt.sql(), sql);
            };

            db.execute_batch("CREATE TABLE main.extra(id INTEGER PRIMARY KEY)").unwrap();
            read(&mut legacy, 308, 0);
            read(&mut modern, 308, 0);

            db.execute_batch("ALTER TABLE main.child ADD COLUMN note TEXT").unwrap();
            read(&mut legacy, 308, 0);
            read(&mut modern, 308, 0);

            db.execute_batch(
                "CREATE TEMP TABLE tg(id INTEGER PRIMARY KEY,p INTEGER,marker INTEGER);
                 INSERT INTO temp.tg VALUES(1,1,607),(2,2,1607);"
            ).unwrap();
            assert_eq!(legacy.step().unwrap_err().code, ErrorCode::Schema);
            assert_eq!(legacy.reset().unwrap_err().code, ErrorCode::Schema);
            legacy.finalize().unwrap();
            read(&mut modern, 608, 1);

            db.execute_batch("CREATE TABLE main.after_shadow(id INTEGER PRIMARY KEY)").unwrap();
            read(&mut modern, 608, 1);
            db.execute_batch("ALTER TABLE other.tf ADD COLUMN note TEXT").unwrap();
            read(&mut modern, 608, 2);
            modern.finalize().unwrap();
            assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
        }
    }
}

#[test]
fn group64_strict_without_rowid_mixed_stock_binary_sort_counts_across_reset() {
    use sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_SORT;
    use std::sync::{Arc, atomic::{AtomicUsize, Ordering}};

    let path = std::env::temp_dir().join(format!("sqliters-strict-mixed-sort-{}.db", std::process::id()));
    let created = Command::new(c_p2a_helper()).arg(&path).arg(
        "CREATE TABLE items(v TEXT,w TEXT,s TEXT,id INTEGER,bucket INT,
                            PRIMARY KEY(bucket DESC,id)) WITHOUT ROWID, STRICT;
         INSERT INTO items VALUES ('a','b',NULL,1,0),('a','a','t',2,0),('b','a','t',3,1),
                                  ('b','b','t',4,1),('b','b',NULL,5,2),('b','a','a',6,2),('a','b','t',7,0);
         PRAGMA foreign_key_check; PRAGMA integrity_check;"
    ).output().unwrap();
    assert!(created.status.success(), "{}", String::from_utf8_lossy(&created.stderr));
    assert_eq!(created.stdout, b"ok\n");
    let before = std::fs::read(&path).unwrap();

    let db = Connection::open_with_flags(&path, sqliters::vfs::OpenFlags::READONLY).unwrap();
    db.execute_batch("PRAGMA temp_store=FILE; PRAGMA threads=0").unwrap();
    let caller = std::thread::current().id();
    let first_calls = Arc::new(AtomicUsize::new(0));
    let second_calls = Arc::new(AtomicUsize::new(0));
    let first = Arc::clone(&first_calls);
    db.register_collation("app_first", move |left, right| {
        assert_eq!(std::thread::current().id(), caller);
        first.fetch_add(1, Ordering::Relaxed);
        right.cmp(left)
    }).unwrap();
    let second = Arc::clone(&second_calls);
    db.register_collation("app_second", move |left, right| {
        assert_eq!(std::thread::current().id(), caller);
        second.fetch_add(1, Ordering::Relaxed);
        left.cmp(right)
    }).unwrap();

    for (sort, expected) in [
        ("s COLLATE BINARY NULLS LAST,v COLLATE APP_FIRST,w COLLATE APP_SECOND DESC", [6, 4, 3, 7, 2, 5, 1]),
        ("v COLLATE APP_FIRST,s COLLATE BINARY NULLS LAST,w COLLATE APP_SECOND DESC", [6, 4, 3, 5, 7, 2, 1]),
        ("v COLLATE APP_FIRST,w COLLATE APP_SECOND DESC,s COLLATE BINARY NULLS LAST", [4, 5, 6, 3, 7, 1, 2]),
    ] {
        let sql = format!("SELECT id FROM items ORDER BY {sort},bucket DESC,id DESC");
        for v1 in [true, false] {
            let mut stmt = if v1 { db.prepare_v1(&sql).unwrap() } else { db.prepare(&sql).unwrap() };
            let first_before = first_calls.load(Ordering::Relaxed);
            let second_before = second_calls.load(Ordering::Relaxed);
            let StepResult::Row(row) = stmt.step().unwrap() else { panic!("missing first sorted row"); };
            assert_eq!(row.get_i64(0), Some(expected[0]));
            assert!(first_calls.load(Ordering::Relaxed) > first_before);
            assert!(second_calls.load(Ordering::Relaxed) > second_before);
            assert_eq!(stmt.machine_stmt_status(SQLITE_STMTSTATUS_SORT, false), 1);
            stmt.reset().unwrap();
            assert_eq!(stmt.machine_stmt_status(SQLITE_STMTSTATUS_SORT, false), 1);
            for id in expected {
                let StepResult::Row(row) = stmt.step().unwrap() else { panic!("missing row after reset"); };
                assert_eq!(row.get_i64(0), Some(id));
            }
            assert!(matches!(stmt.step().unwrap(), StepResult::Done));
            assert_eq!(stmt.machine_stmt_status(SQLITE_STMTSTATUS_SORT, true), 2);
            assert_eq!(stmt.machine_stmt_status(SQLITE_STMTSTATUS_SORT, false), 0);
            stmt.finalize().unwrap();
        }
    }
    drop(db);
    assert_eq!(std::fs::read(&path).unwrap(), before);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn group65_seven_schema_inner_joins_track_each_used_schema() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA encoding='{encoding}'; PRAGMA foreign_keys=ON;
             CREATE TABLE parent(id INTEGER PRIMARY KEY);
             CREATE TABLE child(id INTEGER PRIMARY KEY,p INTEGER REFERENCES parent);
             INSERT INTO parent VALUES(1); INSERT INTO child VALUES(1,1);"
        )).unwrap();
        for (schema, table, marker) in [
            ("aux", "ta", 201), ("other", "tb", 302), ("third", "tc", 403),
            ("spare", "td", 804), ("archive", "te", 905), ("vault", "tf", 1006),
            ("backup", "tg", 1107),
        ] {
            db.execute_batch(&format!(
                "ATTACH ':memory:' AS {schema};
                 CREATE TABLE {schema}.{table}(id INTEGER PRIMARY KEY,p INTEGER,marker INTEGER);
                 INSERT INTO {schema}.{table} VALUES(1,1,{marker}),(2,2,{});",
                1000 + marker
            )).unwrap();
        }

        let sql = "SELECT a.marker AS first_marker,b.marker AS second_marker,c.marker AS third_marker,
                          d.marker AS fourth_marker,e.marker AS fifth_marker,f.marker AS sixth_marker,
                          g.marker+length(?1) AS seventh_marker
                   FROM ta AS a INNER JOIN tb AS b ON a.p=b.id INNER JOIN tc AS c ON b.p=c.id
                   INNER JOIN td AS d ON c.p=d.id INNER JOIN te AS e ON d.p=e.id
                   INNER JOIN tf AS f ON e.p=f.id INNER JOIN tg AS g ON f.p=g.id";
        let mut legacy = db.prepare_v1(sql).unwrap();
        let mut modern = db.prepare(sql).unwrap();
        for stmt in [&mut legacy, &mut modern] {
            stmt.bind_text(1, "猫").unwrap();
        }
        let read = |stmt: &mut sqliters::Statement, last, reprepares| {
            let mut rows = Vec::new();
            while let StepResult::Row(row) = stmt.step().unwrap() {
                rows.push(row.values().to_vec());
            }
            rows.sort_by_key(|row| match row[0] {
                Value::Integer(marker) => marker,
                _ => panic!("expected an integer row marker"),
            });
            let markers = [201, 302, 403, 804, 905, 1006, last];
            assert_eq!(rows, [
                markers.map(Value::Integer).to_vec(),
                markers.map(|marker| Value::Integer(1000 + marker)).to_vec(),
            ]);
            stmt.reset().unwrap();
            assert_eq!(stmt.c_reprepare_status().0, reprepares);
            assert_eq!(stmt.column_names(), [
                "first_marker", "second_marker", "third_marker", "fourth_marker",
                "fifth_marker", "sixth_marker", "seventh_marker",
            ]);
            assert_eq!(stmt.sql(), sql);
        };

        read(&mut legacy, 1108, 0);
        read(&mut modern, 1108, 0);
        db.execute_batch("CREATE TABLE main.extra(id INTEGER PRIMARY KEY)").unwrap();
        read(&mut legacy, 1108, 0);
        read(&mut modern, 1108, 0);

        db.execute_batch(
            "CREATE TEMP TABLE tg(id INTEGER PRIMARY KEY,p INTEGER,marker INTEGER);
             INSERT INTO temp.tg VALUES(1,1,607),(2,2,1607);"
        ).unwrap();
        assert_eq!(legacy.step().unwrap_err().code, ErrorCode::Schema);
        assert_eq!(legacy.reset().unwrap_err().code, ErrorCode::Schema);
        legacy.finalize().unwrap();
        read(&mut modern, 608, 1);

        db.execute_batch("CREATE TABLE backup.after_shadow(id INTEGER PRIMARY KEY)").unwrap();
        read(&mut modern, 608, 1);
        db.execute_batch("ALTER TABLE vault.tf ADD COLUMN note TEXT").unwrap();
        read(&mut modern, 608, 2);
        modern.finalize().unwrap();
        assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
    }
}

#[test]
fn group65_seven_table_single_left_preserves_nullable_bindings() {
    let aliases = ["a", "b", "c", "d", "e", "f", "g"];
    let schemas = ["aux", "other", "third", "spare", "archive", "vault", "backup"];
    let markers = [201, 302, 403, 804, 905, 1006, 1107];
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        for (nullable, filter) in [(1, false), (1, true), (3, false), (3, true), (6, false)] {
            let db = Connection::open_in_memory().unwrap();
            db.execute_batch(&format!(
                "PRAGMA encoding='{encoding}'; PRAGMA foreign_keys=ON;
                 CREATE TABLE parent(id INTEGER PRIMARY KEY);
                 CREATE TABLE child(id INTEGER PRIMARY KEY,p INTEGER REFERENCES parent);
                 INSERT INTO parent VALUES(1); INSERT INTO child VALUES(1,1);"
            )).unwrap();
            for (index, alias) in aliases.iter().copied().enumerate() {
                let schema = schemas[index];
                let marker = markers[index];
                db.execute_batch(&format!(
                    "ATTACH ':memory:' AS {schema};
                     CREATE TABLE {schema}.t{alias}(id INTEGER PRIMARY KEY,p INTEGER,marker INTEGER);
                     INSERT INTO {schema}.t{alias} VALUES(1,1,{marker});"
                )).unwrap();
                if index != nullable {
                    db.execute_batch(&format!(
                        "INSERT INTO {schema}.t{alias} VALUES(2,2,{})", 1000 + marker
                    )).unwrap();
                }
            }

            let mut sql = "SELECT a.marker AS a,b.marker AS b,c.marker AS c,d.marker AS d,
                                  e.marker AS e,f.marker AS f,g.marker+0*length(?1) AS g
                           FROM ta AS a".to_owned();
            let nullable_alias = aliases[nullable];
            for (index, alias) in aliases.iter().copied().enumerate().skip(1) {
                let join_type = if index == nullable { "LEFT" } else { "INNER" };
                let parent = if filter && index == nullable + 1 { nullable_alias } else { "a" };
                sql.push_str(&format!(" {join_type} JOIN t{alias} AS {alias} ON {parent}.p={alias}.id"));
            }
            let mut legacy = db.prepare_v1(&sql).unwrap();
            let mut modern = db.prepare(&sql).unwrap();
            for stmt in [&mut legacy, &mut modern] {
                stmt.bind_text(1, "猫").unwrap();
            }
            let read = |stmt: &mut sqliters::Statement, rebound, reprepares| {
                let mut rows = Vec::new();
                while let StepResult::Row(row) = stmt.step().unwrap() {
                    rows.push(row.values().to_vec());
                }
                rows.sort_by_key(|row| match row[0] {
                    Value::Integer(marker) => marker,
                    _ => panic!("expected an integer row marker"),
                });
                let mut expected_markers = markers;
                if rebound {
                    expected_markers[nullable] = 601 + nullable as i64;
                }
                let mut expected = vec![expected_markers.map(Value::Integer).to_vec()];
                if rebound || !filter {
                    let mut second = expected_markers.map(|marker| Value::Integer(1000 + marker));
                    if !rebound {
                        second[nullable] = Value::Null;
                    }
                    expected.push(second.to_vec());
                }
                assert_eq!(rows, expected);
                stmt.reset().unwrap();
                assert_eq!(stmt.c_reprepare_status().0, reprepares);
                assert_eq!(stmt.column_names(), aliases);
                assert_eq!(stmt.sql(), sql);
            };

            read(&mut legacy, false, 0);
            read(&mut modern, false, 0);
            db.execute_batch("CREATE TABLE main.extra(id INTEGER PRIMARY KEY)").unwrap();
            read(&mut legacy, false, 0);
            read(&mut modern, false, 0);

            db.execute_batch(&format!(
                "CREATE TEMP TABLE t{nullable_alias}(id INTEGER PRIMARY KEY,p INTEGER,marker INTEGER);
                 INSERT INTO temp.t{nullable_alias} VALUES(1,1,{}),(2,2,{});",
                601 + nullable, 1601 + nullable
            )).unwrap();
            assert_eq!(legacy.step().unwrap_err().code, ErrorCode::Schema);
            assert_eq!(legacy.reset().unwrap_err().code, ErrorCode::Schema);
            legacy.finalize().unwrap();
            read(&mut modern, true, 1);

            db.execute_batch(&format!(
                "CREATE TABLE {}.after_shadow(id INTEGER PRIMARY KEY)", schemas[nullable]
            )).unwrap();
            read(&mut modern, true, 1);
            db.execute_batch("ALTER TABLE aux.ta ADD COLUMN note TEXT").unwrap();
            read(&mut modern, true, 2);
            modern.finalize().unwrap();
            assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
        }
    }
}

#[test]
fn group64_strict_without_rowid_mixed_stock_sort_preserves_count_after_workers_stop() {
    use sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_SORT;
    use std::sync::{Arc, atomic::{AtomicUsize, Ordering}};

    let path = std::env::temp_dir().join(format!("sqliters-strict-mixed-worker-reset-{}.db", std::process::id()));
    let created = Command::new(c_p2a_helper()).arg(&path).arg(
        "PRAGMA page_size=512;
         CREATE TABLE items(v TEXT,w TEXT,s TEXT,id INTEGER,bucket INT,
                            PRIMARY KEY(bucket DESC,id)) WITHOUT ROWID, STRICT;
         WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<52)
         INSERT INTO items SELECT printf('%02d',x%4)||substr(hex(zeroblob(1600)),1,3098),
                                  printf('%02d',x%3),printf('%02d',x%5),x,x%2 FROM n;
         PRAGMA foreign_key_check; PRAGMA integrity_check;"
    ).output().unwrap();
    assert!(created.status.success(), "{}", String::from_utf8_lossy(&created.stderr));
    assert_eq!(created.stdout, b"ok\n");
    let before = std::fs::read(&path).unwrap();

    let db = Connection::open_with_flags(&path, sqliters::vfs::OpenFlags::READONLY).unwrap();
    db.execute_batch("PRAGMA cache_size=1; PRAGMA temp_store=FILE").unwrap();
    let caller = std::thread::current().id();
    let worker_calls = Arc::new(AtomicUsize::new(0));
    let first_calls = Arc::clone(&worker_calls);
    db.register_collation("app_first", move |left, right| {
        if std::thread::current().id() != caller {
            first_calls.fetch_add(1, Ordering::Relaxed);
        }
        right.cmp(left)
    }).unwrap();
    let second_calls = Arc::clone(&worker_calls);
    db.register_collation("app_second", move |left, right| {
        if std::thread::current().id() != caller {
            second_calls.fetch_add(1, Ordering::Relaxed);
        }
        left.cmp(right)
    }).unwrap();

    let sql = "SELECT id FROM items ORDER BY v COLLATE APP_FIRST,s COLLATE BINARY,
               w COLLATE APP_SECOND DESC,bucket DESC,id DESC";
    let mut expected: Vec<i64> = (1..=52).collect();
    expected.sort_by_key(|&id| (-(id % 4), id % 5, -(id % 3), -(id % 2), -id));
    for v1 in [true, false] {
        for change_while_active in [true, false] {
            db.execute_batch("PRAGMA threads=2").unwrap();
            let mut stmt = if v1 { db.prepare_v1(sql).unwrap() } else { db.prepare(sql).unwrap() };
            let before_run = worker_calls.load(Ordering::Relaxed);
            let StepResult::Row(first) = stmt.step().unwrap() else { panic!("missing first sorted row"); };
            assert_eq!(first.get_i64(0), Some(expected[0]));
            assert!(worker_calls.load(Ordering::Relaxed) > before_run);
            assert_eq!(stmt.machine_stmt_status(SQLITE_STMTSTATUS_SORT, false), 1);
            if change_while_active {
                db.execute_batch("PRAGMA threads=0").unwrap();
            }
            stmt.reset().unwrap();
            if !change_while_active {
                db.execute_batch("PRAGMA threads=0").unwrap();
            }
            assert_eq!(stmt.machine_stmt_status(SQLITE_STMTSTATUS_SORT, false), 1);
            let after_reset = worker_calls.load(Ordering::Relaxed);
            for &id in &expected {
                let StepResult::Row(row) = stmt.step().unwrap() else { panic!("missing row after reset"); };
                assert_eq!(row.get_i64(0), Some(id));
            }
            assert!(matches!(stmt.step().unwrap(), StepResult::Done));
            assert_eq!(worker_calls.load(Ordering::Relaxed), after_reset);
            assert_eq!(stmt.machine_stmt_status(SQLITE_STMTSTATUS_SORT, true), 2);
            assert_eq!(stmt.machine_stmt_status(SQLITE_STMTSTATUS_SORT, false), 0);
            stmt.finalize().unwrap();
        }
    }
    drop(db);
    assert_eq!(std::fs::read(&path).unwrap(), before);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn group65_seven_table_two_left_preserves_nullable_bindings() {
    let aliases = ["a", "b", "c", "d", "e", "f", "g"];
    let schemas = ["aux", "other", "third", "spare", "archive", "vault", "backup"];
    let markers = [201, 302, 403, 804, 905, 1006, 1107];
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        for (lefts, chain, filtered) in [
            ([1, 3], false, None), ([1, 3], true, None), ([1, 2], true, Some(1)),
            ([3, 5], true, Some(5)), ([2, 4], false, Some(4)), ([5, 6], false, None),
        ] {
            let [first, second] = lefts;
            let db = Connection::open_in_memory().unwrap();
            db.execute_batch(&format!(
                "PRAGMA encoding='{encoding}'; PRAGMA foreign_keys=ON;
                 CREATE TABLE parent(id INTEGER PRIMARY KEY);
                 CREATE TABLE child(id INTEGER PRIMARY KEY,p INTEGER REFERENCES parent);
                 INSERT INTO parent VALUES(1); INSERT INTO child VALUES(1,1);"
            )).unwrap();
            for (index, alias) in aliases.iter().copied().enumerate() {
                let schema = schemas[index];
                let marker = markers[index];
                db.execute_batch(&format!(
                    "ATTACH ':memory:' AS {schema};
                     CREATE TABLE {schema}.t{alias}(id INTEGER PRIMARY KEY,p INTEGER,marker INTEGER);
                     INSERT INTO {schema}.t{alias} VALUES(1,1,{marker});"
                )).unwrap();
                if index != first && (index != second || chain) {
                    db.execute_batch(&format!(
                        "INSERT INTO {schema}.t{alias} VALUES(2,2,{})", 1000 + marker
                    )).unwrap();
                }
            }

            let mut sql = "SELECT a.marker AS a,b.marker AS b,c.marker AS c,d.marker AS d,
                                  e.marker AS e,f.marker AS f,g.marker+0*length(?1) AS g
                           FROM ta AS a".to_owned();
            let filter_at = filtered.map(|source| {
                let dependent = (source + 1..aliases.len()).find(|index| !lefts.contains(index)).unwrap();
                (source, dependent)
            });
            for (index, alias) in aliases.iter().copied().enumerate().skip(1) {
                let join_type = if lefts.contains(&index) { "LEFT" } else { "INNER" };
                let parent = if chain && index == second {
                    aliases[first]
                } else if let Some((source, dependent)) = filter_at && index == dependent {
                    aliases[source]
                } else {
                    "a"
                };
                sql.push_str(&format!(" {join_type} JOIN t{alias} AS {alias} ON {parent}.p={alias}.id"));
            }
            let mut legacy = db.prepare_v1(&sql).unwrap();
            let mut modern = db.prepare(&sql).unwrap();
            for stmt in [&mut legacy, &mut modern] {
                stmt.bind_text(1, "猫").unwrap();
            }
            let read = |stmt: &mut sqliters::Statement, shadowed_first, shadowed_second, reprepares| {
                let mut rows = Vec::new();
                while let StepResult::Row(row) = stmt.step().unwrap() {
                    rows.push(row.values().to_vec());
                }
                rows.sort_by_key(|row| match row[0] {
                    Value::Integer(marker) => marker,
                    _ => panic!("expected an integer row marker"),
                });
                let mut expected_markers = markers;
                if shadowed_first {
                    expected_markers[first] = 601 + first as i64;
                }
                if shadowed_second {
                    expected_markers[second] = 601 + second as i64;
                }
                let matched_second = if chain { shadowed_first } else { shadowed_second };
                let mut expected = vec![expected_markers.map(Value::Integer).to_vec()];
                if filtered.is_none_or(|slot| if slot == first { shadowed_first } else { matched_second }) {
                    let mut second_row = expected_markers.map(|marker| Value::Integer(1000 + marker));
                    if !shadowed_first {
                        second_row[first] = Value::Null;
                    }
                    if !matched_second {
                        second_row[second] = Value::Null;
                    }
                    expected.push(second_row.to_vec());
                }
                assert_eq!(rows, expected);
                stmt.reset().unwrap();
                assert_eq!(stmt.c_reprepare_status().0, reprepares);
                assert_eq!(stmt.column_names(), aliases);
                assert_eq!(stmt.sql(), sql);
            };

            read(&mut legacy, false, false, 0);
            read(&mut modern, false, false, 0);
            db.execute_batch("CREATE TABLE main.extra(id INTEGER PRIMARY KEY)").unwrap();
            read(&mut legacy, false, false, 0);
            read(&mut modern, false, false, 0);

            let create_shadow = |slot| {
                let alias = aliases[slot];
                db.execute_batch(&format!(
                    "CREATE TEMP TABLE t{alias}(id INTEGER PRIMARY KEY,p INTEGER,marker INTEGER);
                     INSERT INTO temp.t{alias} VALUES(1,1,{}),(2,2,{});",
                    601 + slot, 1601 + slot
                )).unwrap();
            };
            create_shadow(second);
            assert_eq!(legacy.step().unwrap_err().code, ErrorCode::Schema);
            assert_eq!(legacy.reset().unwrap_err().code, ErrorCode::Schema);
            legacy.finalize().unwrap();
            read(&mut modern, false, true, 1);
            create_shadow(first);
            read(&mut modern, true, true, 2);

            db.execute_batch(&format!(
                "CREATE TABLE {}.after_shadow(id INTEGER PRIMARY KEY)", schemas[second]
            )).unwrap();
            read(&mut modern, true, true, 2);
            modern.finalize().unwrap();
            assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
        }
    }
}

#[test]
fn group64_temp_unary_alias_sort_reads_covering_index_before_sorting() {
    assert_temp_alias_sort_reads_covering_index_before_sorting("x", "+shifted");
}

#[test]
fn group64_temp_concat_alias_sort_reads_covering_index_before_sorting() {
    assert_temp_alias_sort_reads_covering_index_before_sorting("(x || '')", "shifted");
}

fn assert_temp_alias_sort_reads_covering_index_before_sorting(projection: &str, sort_key: &str) {
    use std::sync::{Arc, Mutex};

    let asc_rows = [None, Some("two"), Some("three"), Some("one")];
    let desc_rows = [Some("one"), Some("three"), Some("two"), None];
    let asc_from_asc = [("three", "one"), ("two", "three")];
    let desc_from_asc = [("three", "one"), ("two", "one"), ("two", "three")];
    let asc_from_desc = [("one", "three"), ("three", "two")];
    let desc_from_desc = [("one", "three"), ("one", "two"), ("three", "two")];

    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        for store in ["DEFAULT", "FILE", "MEMORY"] {
            let db = Connection::open_in_memory().unwrap();
            let pairs = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
            let observed = Arc::clone(&pairs);
            db.register_collation("reverse sort", move |left, right| {
                observed.lock().unwrap().push((left.to_owned(), right.to_owned()));
                right.cmp(left)
            }).unwrap();
            db.execute_batch(&format!(
                r#"PRAGMA encoding='{encoding}'; PRAGMA temp_store={store};
                   CREATE TABLE same_name(x COLLATE "reverse sort");
                   INSERT INTO main.same_name VALUES('main-z'), (NULL), ('main-a');
                   CREATE INDEX main.same_ix ON same_name(x);
                   CREATE TEMP TABLE same_name(x COLLATE "reverse sort", label TEXT);
                   INSERT INTO temp.same_name
                       VALUES('one','d'), (NULL,'c'), ('two','a'), ('three','b');"#
            )).unwrap();

            for (physical, asc_pairs, desc_pairs) in [
                ("ASC", &asc_from_asc[..], &desc_from_asc[..]),
                ("DESC", &asc_from_desc[..], &desc_from_desc[..]),
            ] {
                db.execute_batch(&format!(
                    "CREATE INDEX temp.same_ix ON same_name(x {physical})"
                )).unwrap();
                for source in ["temp.same_name", "same_name"] {
                    for (direction, expected, comparisons) in [
                        ("ASC", &asc_rows[..], asc_pairs),
                        ("DESC", &desc_rows[..], desc_pairs),
                    ] {
                        let sql = format!(
                            r#"SELECT {projection} COLLATE "reverse sort" AS shifted
                               FROM {source} ORDER BY {sort_key} {direction}"#
                        );
                        assert!(db.select_uses_temp_sort(&sql));
                        let mut statement = db.prepare(&sql).unwrap();
                        for _ in 0..2 {
                            pairs.lock().unwrap().clear();
                            let mut rows = Vec::new();
                            while let StepResult::Row(row) = statement.step().unwrap() {
                                rows.push(row.get_str(0).map(str::to_owned));
                            }
                            assert_eq!(
                                rows.iter().map(|value| value.as_deref()).collect::<Vec<_>>(),
                                expected, "{encoding} {store} {physical} {sql}"
                            );
                            let pairs_guard = pairs.lock().unwrap();
                            let actual: Vec<_> = pairs_guard.iter()
                                .map(|(left, right)| (left.as_str(), right.as_str())).collect();
                            assert_eq!(actual, comparisons, "{encoding} {store} {physical} {sql}");
                            drop(pairs_guard);
                            statement.reset().unwrap();
                        }
                    }
                }
                db.execute_batch("DROP INDEX temp.same_ix").unwrap();
            }

            db.execute_batch("CREATE INDEX temp.same_ix ON same_name(x ASC)").unwrap();
            let observed = Arc::clone(&pairs);
            db.register_fallible_collation("reverse sort", move |left, right| {
                observed.lock().unwrap().push((left.to_owned(), right.to_owned()));
                Err(SqliteError::new(ErrorCode::Error, "collation stopped"))
            }).unwrap();
            pairs.lock().unwrap().clear();
            let mut stmt = db.prepare(&format!(
                r#"SELECT {projection} COLLATE "reverse sort" AS shifted
                   FROM same_name ORDER BY {sort_key} ASC"#
            )).unwrap();
            let error = stmt.step().unwrap_err();
            assert_eq!(error.code, ErrorCode::Error);
            assert_eq!(error.message, "collation stopped");
            assert_eq!(*pairs.lock().unwrap(), [("three".to_owned(), "one".to_owned())]);
        }
    }
}

#[test]
fn group64_strict_without_rowid_mixed_topn_with_text_payload() {
    use sqliters_vdbe::opcodes::{OP_OpenEphemeral, OP_Sort, OP_SorterOpen};
    use sqliters_vdbe::vdbe::{SQLITE_STMTSTATUS_FULLSCAN_STEP, SQLITE_STMTSTATUS_SORT};

    let path = std::env::temp_dir().join(format!("sqliters-strict-mixed-topn-text-{}.db", std::process::id()));
    let created = Command::new(c_p2a_helper()).arg(&path).arg(
        "CREATE TABLE items(v TEXT,w TEXT,s TEXT,id INTEGER,bucket INT,
                            PRIMARY KEY(bucket DESC,id)) WITHOUT ROWID, STRICT;
         INSERT INTO items VALUES ('a','b',NULL,1,0),('a','a','t',2,0),('b','a','t',3,1),
                                  ('b','b','t',4,1),('b','b',NULL,5,2),('b','a','a',6,2),('a','b','t',7,0);
         PRAGMA foreign_key_check; PRAGMA integrity_check;"
    ).output().unwrap();
    assert!(created.status.success(), "{}", String::from_utf8_lossy(&created.stderr));
    assert_eq!(created.stdout, b"ok\n");
    let before = std::fs::read(&path).unwrap();

    let db = Connection::open_with_flags(&path, sqliters::vfs::OpenFlags::READONLY).unwrap();
    db.execute_batch("PRAGMA temp_store=FILE").unwrap();
    let caller = std::thread::current().id();
    db.register_collation("app_first", move |left, right| {
        assert_eq!(std::thread::current().id(), caller);
        right.cmp(left)
    }).unwrap();
    db.register_collation("app_second", move |left, right| {
        assert_eq!(std::thread::current().id(), caller);
        left.cmp(right)
    }).unwrap();

    let sql = "SELECT id,w FROM items ORDER BY v COLLATE APP_FIRST,s COLLATE BINARY NULLS LAST,
               w COLLATE APP_SECOND DESC,bucket DESC,id DESC LIMIT ?1 OFFSET ?2";
    for v1 in [true, false] {
        db.execute_batch("PRAGMA threads=2").unwrap();
        let mut stmt = if v1 { db.prepare_v1(sql).unwrap() } else { db.prepare(sql).unwrap() };
        let program = stmt.c_program_for_testing().expect("validated top-N program");
        let open = program.fallible_limit_sort_open.expect("private top-N index");
        assert_eq!(program.a_op[open].opcode, OP_OpenEphemeral);
        assert!(program.a_op.iter().any(|op| op.opcode == OP_Sort));
        assert!(!program.a_op.iter().any(|op| op.opcode == OP_SorterOpen));
        stmt.bind(1, Value::Integer(7)).unwrap();
        stmt.bind(2, Value::Integer(2)).unwrap();
        let StepResult::Row(first) = stmt.step().unwrap() else { panic!("missing first top-N row"); };
        assert_eq!((first.get_i64(0), first.get_str(1)), (Some(3), Some("a")));
        assert_eq!(stmt.machine_stmt_status(SQLITE_STMTSTATUS_SORT, false), 1);
        assert_eq!(stmt.machine_stmt_status(SQLITE_STMTSTATUS_FULLSCAN_STEP, false), 6);
        db.execute_batch("PRAGMA threads=0").unwrap();
        stmt.reset().unwrap();

        stmt.bind(1, Value::Integer(0)).unwrap();
        assert!(matches!(stmt.step().unwrap(), StepResult::Done));
        assert_eq!(stmt.machine_stmt_status(SQLITE_STMTSTATUS_SORT, false), 1);
        assert_eq!(stmt.machine_stmt_status(SQLITE_STMTSTATUS_FULLSCAN_STEP, false), 6);
        stmt.reset().unwrap();

        stmt.bind(1, Value::Integer(-1)).unwrap();
        stmt.bind(2, Value::Integer(0)).unwrap();
        for (id, text) in [(6, "a"), (4, "b"), (3, "a"), (5, "b"), (7, "b"), (2, "a"), (1, "b")] {
            let StepResult::Row(row) = stmt.step().unwrap() else { panic!("missing row after top-N reset"); };
            assert_eq!((row.get_i64(0), row.get_str(1)), (Some(id), Some(text)));
        }
        assert!(matches!(stmt.step().unwrap(), StepResult::Done));
        assert_eq!(stmt.machine_stmt_status(SQLITE_STMTSTATUS_SORT, true), 2);
        assert_eq!(stmt.machine_stmt_status(SQLITE_STMTSTATUS_FULLSCAN_STEP, true), 12);
        assert_eq!(stmt.machine_stmt_status(SQLITE_STMTSTATUS_SORT, false), 0);
        assert_eq!(stmt.machine_stmt_status(SQLITE_STMTSTATUS_FULLSCAN_STEP, false), 0);
        stmt.finalize().unwrap();
    }
    drop(db);
    assert_eq!(std::fs::read(&path).unwrap(), before);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn group65_seven_table_three_left_preserves_nullable_bindings() {
    let aliases = ["a", "b", "c", "d", "e", "f", "g"];
    let schemas = ["aux", "other", "third", "spare", "archive", "vault", "backup"];
    let markers = [201, 302, 403, 804, 905, 1006, 1107];
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        for (lefts, nullable_parents, filtered) in [
            ([1, 3, 5], [None, None, None], None),
            ([1, 3, 5], [None, Some(1), Some(3)], None),
            ([1, 2, 3], [None, Some(1), Some(2)], Some(3)),
            ([3, 4, 5], [None, Some(3), Some(3)], Some(5)),
            ([2, 4, 5], [None, Some(2), None], Some(5)),
            ([4, 5, 6], [None, Some(4), Some(5)], None),
        ] {
            let db = Connection::open_in_memory().unwrap();
            db.execute_batch(&format!(
                "PRAGMA encoding='{encoding}'; PRAGMA foreign_keys=ON;
                 CREATE TABLE parent(id INTEGER PRIMARY KEY);
                 CREATE TABLE child(id INTEGER PRIMARY KEY,p INTEGER REFERENCES parent);
                 INSERT INTO parent VALUES(1); INSERT INTO child VALUES(1,1);"
            )).unwrap();
            for (index, alias) in aliases.iter().copied().enumerate() {
                let schema = schemas[index];
                let marker = markers[index];
                db.execute_batch(&format!(
                    "ATTACH ':memory:' AS {schema};
                     CREATE TABLE {schema}.t{alias}(id INTEGER PRIMARY KEY,p INTEGER,marker INTEGER);
                     INSERT INTO {schema}.t{alias} VALUES(1,1,{marker});"
                )).unwrap();
                if lefts.iter().position(|&slot| slot == index).is_none_or(|slot| nullable_parents[slot].is_some()) {
                    db.execute_batch(&format!(
                        "INSERT INTO {schema}.t{alias} VALUES(2,2,{})", 1000 + marker
                    )).unwrap();
                }
            }

            let mut sql = "SELECT a.marker AS a,b.marker AS b,c.marker AS c,d.marker AS d,
                                  e.marker AS e,f.marker AS f,g.marker+0*length(?1) AS g
                           FROM ta AS a".to_owned();
            let filter_at = filtered.map(|source| {
                let dependent = (source + 1..aliases.len()).find(|index| !lefts.contains(index)).unwrap();
                (source, dependent)
            });
            for (index, alias) in aliases.iter().copied().enumerate().skip(1) {
                let (join_type, parent) = if let Some(slot) = lefts.iter().position(|&slot| slot == index) {
                    ("LEFT", nullable_parents[slot].unwrap_or(0))
                } else if let Some((source, dependent)) = filter_at && index == dependent {
                    ("INNER", source)
                } else {
                    ("INNER", 0)
                };
                sql.push_str(&format!(" {join_type} JOIN t{alias} AS {alias} ON {}.p={alias}.id", aliases[parent]));
            }
            let mut legacy = db.prepare_v1(&sql).unwrap();
            let mut modern = db.prepare(&sql).unwrap();
            for stmt in [&mut legacy, &mut modern] {
                stmt.bind_text(1, "猫").unwrap();
            }
            let read = |stmt: &mut sqliters::Statement, shadowed: [bool; 3], reprepares| {
                let mut rows = Vec::new();
                while let StepResult::Row(row) = stmt.step().unwrap() {
                    rows.push(row.values().to_vec());
                }
                rows.sort_by_key(|row| match row[0] {
                    Value::Integer(marker) => marker,
                    _ => panic!("expected an integer row marker"),
                });
                let mut expected_markers = markers;
                let mut matched = [true; 7];
                for (slot, index) in lefts.into_iter().enumerate() {
                    let parent = nullable_parents[slot];
                    if shadowed[slot] {
                        expected_markers[index] = 601 + index as i64;
                    }
                    matched[index] = (shadowed[slot] || parent.is_some()) && parent.is_none_or(|parent| matched[parent]);
                }
                let mut expected = vec![expected_markers.map(Value::Integer).to_vec()];
                if filtered.is_none_or(|index| matched[index]) {
                    let second_row = expected_markers.into_iter().zip(matched).map(|(marker, has_match)| {
                        if has_match { Value::Integer(1000 + marker) } else { Value::Null }
                    }).collect::<Vec<_>>();
                    expected.push(second_row);
                }
                assert_eq!(rows, expected);
                stmt.reset().unwrap();
                assert_eq!(stmt.c_reprepare_status().0, reprepares);
                assert_eq!(stmt.column_names(), aliases);
                assert_eq!(stmt.sql(), sql);
            };

            let mut shadowed = [false; 3];
            read(&mut legacy, shadowed, 0);
            read(&mut modern, shadowed, 0);
            db.execute_batch("CREATE TABLE main.extra(id INTEGER PRIMARY KEY)").unwrap();
            read(&mut legacy, shadowed, 0);
            read(&mut modern, shadowed, 0);

            for (step, slot) in [2, 0, 1].into_iter().enumerate() {
                let index = lefts[slot];
                let alias = aliases[index];
                db.execute_batch(&format!(
                    "CREATE TEMP TABLE t{alias}(id INTEGER PRIMARY KEY,p INTEGER,marker INTEGER);
                     INSERT INTO temp.t{alias} VALUES(1,1,{}),(2,2,{});",
                    601 + index, 1601 + index
                )).unwrap();
                if step == 0 {
                    assert_eq!(legacy.step().unwrap_err().code, ErrorCode::Schema);
                    assert_eq!(legacy.reset().unwrap_err().code, ErrorCode::Schema);
                }
                shadowed[slot] = true;
                read(&mut modern, shadowed, (step + 1) as u32);
            }
            legacy.finalize().unwrap();
            db.execute_batch(&format!(
                "CREATE TABLE {}.after_shadow(id INTEGER PRIMARY KEY)", schemas[lefts[2]]
            )).unwrap();
            read(&mut modern, shadowed, 3);
            modern.finalize().unwrap();
            assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
        }
    }
}

#[test]
fn group64_temp_literal_suffix_sorter_reprepares_with_covering_index() {
    assert_temp_literal_suffix_sorter_reprepare(false, None);
    assert_temp_literal_suffix_sorter_reprepare(false, Some(false));
    assert_temp_literal_suffix_sorter_reprepare(false, Some(true));
}

#[test]
fn group64_temp_literal_suffix_logical_desc_sorter_reprepares_with_ascending_index() {
    assert_temp_literal_suffix_sorter_reprepare(true, None);
    assert_temp_literal_suffix_sorter_reprepare(true, Some(false));
    assert_temp_literal_suffix_sorter_reprepare(true, Some(true));
}

fn assert_temp_literal_suffix_sorter_reprepare(logical_desc: bool, nulls_last: Option<bool>) {
    use sqliters::vdbe::opcodes::{OP_Concat, OP_Next, OP_OpenRead, OP_Rewind, OP_SorterOpen, OP_SorterSort};
    use sqliters::vdbe::vdbeaux::{KEYINFO_ORDER_BIGNULL, KEYINFO_ORDER_DESC, P4};
    use std::sync::{Arc, Mutex};

    let direction = if logical_desc { "DESC" } else { "ASC" };
    let nulls = match nulls_last {
        None => "",
        Some(false) => " NULLS FIRST",
        Some(true) => " NULLS LAST",
    };
    let nulls_last = nulls_last.unwrap_or(logical_desc);
    let desc_flag = if logical_desc { KEYINFO_ORDER_DESC } else { 0 };
    let null_flag = if nulls_last != logical_desc { KEYINFO_ORDER_BIGNULL } else { 0 };
    let sql = format!(
        r#"SELECT (x || '!') COLLATE "reverse sort" AS shifted
           FROM temp.same_name ORDER BY shifted {direction}{nulls}"#
    );
    let (nonnull, table_pairs, asc_pairs): (_, &[(&str, &str)], &[(&str, &str)]) = if logical_desc {
        (
            [Some("one!"), Some("three!"), Some("two!")],
            &[("two!", "three!"), ("one!", "three!")],
            &[("three!", "one!"), ("two!", "one!"), ("two!", "three!")],
        )
    } else {
        (
            [Some("two!"), Some("three!"), Some("one!")],
            &[("two!", "three!"), ("one!", "two!"), ("one!", "three!")],
            &[("three!", "one!"), ("two!", "three!")],
        )
    };
    let [first, second, third] = nonnull;
    let rows = if nulls_last {
        [first, second, third, None]
    } else {
        [None, first, second, third]
    };
    let desc_pairs: &[(&str, &str)] = if logical_desc {
        &[("one!", "three!"), ("one!", "two!"), ("three!", "two!")]
    } else {
        &[("one!", "three!"), ("three!", "two!")]
    };

    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        let pairs = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let observed = Arc::clone(&pairs);
        db.register_collation("reverse sort", move |left, right| {
            observed.lock().unwrap().push((left.to_owned(), right.to_owned()));
            right.cmp(left)
        }).unwrap();
        db.execute_batch(&format!(
            r#"PRAGMA encoding='{encoding}';
               CREATE TABLE same_name(x COLLATE "reverse sort");
               INSERT INTO main.same_name VALUES('main-z'), (NULL), ('main-a');
               CREATE INDEX main.same_ix ON same_name(x);
               CREATE TEMP TABLE same_name(x COLLATE "reverse sort", label TEXT);
               INSERT INTO temp.same_name
                   VALUES('one','d'), (NULL,'c'), ('two','a'), ('three','b');"#
        )).unwrap();

        let mut stmt = db.prepare(&sql).unwrap();
        for (ddl, physical_desc, reprepare) in [
            (None, None, 0),
            (Some("CREATE INDEX temp.same_ix ON same_name(x ASC)"), Some(false), 1),
            (None, Some(false), 1),
            (Some("DROP INDEX temp.same_ix"), None, 2),
            (Some("CREATE INDEX temp.same_ix ON same_name(x ASC)"), Some(false), 3),
            (Some("DROP INDEX temp.same_ix"), None, 4),
            (Some("CREATE INDEX temp.same_ix ON same_name(x DESC)"), Some(true), 5),
            (None, Some(true), 5),
            (Some("DROP INDEX temp.same_ix"), None, 6),
            (Some("CREATE INDEX temp.same_ix ON same_name(x ASC)"), Some(false), 7),
        ] {
            if let Some(ddl) = ddl {
                db.execute_batch(ddl).unwrap();
            }
            pairs.lock().unwrap().clear();
            let mut actual_rows = Vec::new();
            while let StepResult::Row(row) = stmt.step().unwrap() {
                actual_rows.push(row.get_str(0).map(str::to_owned));
            }
            assert_eq!(actual_rows.iter().map(|r| r.as_deref()).collect::<Vec<_>>(), rows);
            let trace = pairs.lock().unwrap();
            let actual_pairs: Vec<_> = trace.iter().map(|(a,b)| (a.as_str(), b.as_str())).collect();
            let expected = match physical_desc {
                None => table_pairs,
                Some(false) => asc_pairs,
                Some(true) => desc_pairs,
            };
            assert_eq!(actual_pairs, expected, "{encoding}: {ddl:?}");
            drop(trace);
            assert_eq!(stmt.c_reprepare_status().0, reprepare);
            assert_eq!(stmt.machine_stmt_status(2, true), 1);
            assert_eq!(stmt.machine_stmt_status(1, true), 3);
            let program = stmt.c_program_for_testing().expect("expected TEMP suffix sorter");
            assert_eq!(program.btree_mask, 1 << DatabaseId::TEMP.index());
            let read = program.a_op.iter().find(|op| op.opcode == OP_OpenRead).unwrap();
            assert_eq!(read.p3, 1);
            match physical_desc {
                Some(desc) => {
                    let P4::KeyInfo(key) = &read.p4 else { panic!("expected covering index") };
                    assert_eq!(key.a_sort_flags[0] & KEYINFO_ORDER_DESC != 0, desc);
                }
                None => assert!(matches!(read.p4, P4::Int32(1))),
            }
            for opcode in [OP_Rewind, OP_Next] {
                assert!(program.a_op.iter().any(|op| op.opcode == opcode && op.p1 == read.p1));
            }
            let open = program.a_op.iter().find(|op| op.opcode == OP_SorterOpen).unwrap();
            let P4::KeyInfo(sort_key) = &open.p4 else { panic!("expected sorter key") };
            assert_eq!(
                sort_key.a_sort_flags[0] & (KEYINFO_ORDER_DESC | KEYINFO_ORDER_BIGNULL),
                desc_flag | null_flag
            );
            assert!(program.a_op.iter().any(|op| op.opcode == OP_Concat));
            assert!(program.a_op.iter().any(|op| op.opcode == OP_SorterSort));
            stmt.reset().unwrap();
        }
        stmt.finalize().unwrap();

        for (physical, first) in [
            (Some("ASC"), asc_pairs[0]),
            (Some("DESC"), desc_pairs[0]),
            (None, table_pairs[0]),
        ] {
            db.register_collation("reverse sort", |left, right| right.cmp(left)).unwrap();
            db.execute_batch("DROP INDEX temp.same_ix").unwrap();
            if let Some(physical) = physical {
                db.execute_batch(&format!("CREATE INDEX temp.same_ix ON same_name(x {physical})")).unwrap();
            }
            let observed = Arc::clone(&pairs);
            db.register_fallible_collation("reverse sort", move |left, right| {
                observed.lock().unwrap().push((left.to_owned(), right.to_owned()));
                Err(SqliteError::new(ErrorCode::Error, "collation stopped"))
            }).unwrap();
            pairs.lock().unwrap().clear();
            let mut failed = db.prepare(&sql).unwrap();
            assert!(failed.c_program_for_testing().is_some());
            let error = failed.step().unwrap_err();
            assert_eq!(error.code, ErrorCode::Error);
            assert_eq!(error.message, "collation stopped");
            assert_eq!(*pairs.lock().unwrap(), [(first.0.to_owned(), first.1.to_owned())]);
        }
    }
}

#[test]
fn group64_strict_without_rowid_mixed_topn_with_integer_filter() {
    use sqliters_vdbe::opcodes::{OP_Lt, OP_OpenEphemeral, OP_Sort, OP_SorterOpen};
    use sqliters_vdbe::vdbe::{SQLITE_STMTSTATUS_FULLSCAN_STEP, SQLITE_STMTSTATUS_SORT};

    let path = std::env::temp_dir().join(format!("sqliters-strict-mixed-topn-filter-{}.db", std::process::id()));
    let created = Command::new(c_p2a_helper()).arg(&path).arg(
        "CREATE TABLE parents(id INTEGER PRIMARY KEY);
         INSERT INTO parents VALUES (1),(2);
         CREATE TABLE items(v TEXT,w TEXT,s TEXT,p INTEGER REFERENCES parents(id),id INTEGER,bucket INT,
                            PRIMARY KEY(bucket DESC,id)) WITHOUT ROWID, STRICT;
         INSERT INTO items VALUES ('a','b',NULL,1,1,0),('a','a','t',1,2,0),('b','a','t',2,3,1),
                                  ('b','b','t',NULL,4,1),('b','b',NULL,2,5,2),('b','a','a',2,6,2),('a','b','t',2,7,0);
         PRAGMA foreign_key_check; PRAGMA integrity_check;"
    ).output().unwrap();
    assert!(created.status.success(), "{}", String::from_utf8_lossy(&created.stderr));
    assert_eq!(created.stdout, b"ok\n");
    let before = std::fs::read(&path).unwrap();

    let db = Connection::open_with_flags(&path, sqliters::vfs::OpenFlags::READONLY).unwrap();
    db.execute_batch("PRAGMA temp_store=FILE; PRAGMA foreign_keys=ON").unwrap();
    let caller = std::thread::current().id();
    db.register_collation("app_first", move |left, right| {
        assert_eq!(std::thread::current().id(), caller);
        right.cmp(left)
    }).unwrap();
    db.register_collation("app_second", move |left, right| {
        assert_eq!(std::thread::current().id(), caller);
        left.cmp(right)
    }).unwrap();

    let sql = "SELECT id,w FROM items WHERE p>=?1 ORDER BY v COLLATE APP_FIRST,s COLLATE BINARY NULLS LAST,
               w COLLATE APP_SECOND DESC,bucket DESC,id DESC LIMIT ?2 OFFSET ?3";
    for v1 in [true, false] {
        db.execute_batch("PRAGMA threads=2").unwrap();
        let mut stmt = if v1 { db.prepare_v1(sql).unwrap() } else { db.prepare(sql).unwrap() };
        let program = stmt.c_program_for_testing().expect("validated filtered top-N program");
        let open = program.fallible_limit_sort_open.expect("private top-N index");
        assert_eq!(program.a_op[open].opcode, OP_OpenEphemeral);
        assert!(program.a_op.iter().any(|op| op.opcode == OP_Lt));
        assert!(program.a_op.iter().any(|op| op.opcode == OP_Sort));
        assert!(!program.a_op.iter().any(|op| op.opcode == OP_SorterOpen));

        stmt.bind(1, Value::Integer(2)).unwrap();
        stmt.bind(2, Value::Integer(7)).unwrap();
        stmt.bind(3, Value::Integer(1)).unwrap();
        let StepResult::Row(first) = stmt.step().unwrap() else { panic!("missing first filtered row"); };
        assert_eq!((first.get_i64(0), first.get_str(1)), (Some(3), Some("a")));
        assert_eq!(stmt.machine_stmt_status(SQLITE_STMTSTATUS_SORT, false), 1);
        assert_eq!(stmt.machine_stmt_status(SQLITE_STMTSTATUS_FULLSCAN_STEP, false), 6);
        db.execute_batch("PRAGMA threads=0").unwrap();
        stmt.reset().unwrap();

        stmt.bind(1, Value::Integer(3)).unwrap();
        stmt.bind(3, Value::Integer(0)).unwrap();
        assert!(matches!(stmt.step().unwrap(), StepResult::Done));
        assert_eq!(stmt.machine_stmt_status(SQLITE_STMTSTATUS_SORT, false), 2);
        assert_eq!(stmt.machine_stmt_status(SQLITE_STMTSTATUS_FULLSCAN_STEP, false), 12);
        stmt.reset().unwrap();

        stmt.bind(1, Value::Integer(2)).unwrap();
        stmt.bind(2, Value::Integer(0)).unwrap();
        assert!(matches!(stmt.step().unwrap(), StepResult::Done));
        assert_eq!(stmt.machine_stmt_status(SQLITE_STMTSTATUS_SORT, false), 2);
        assert_eq!(stmt.machine_stmt_status(SQLITE_STMTSTATUS_FULLSCAN_STEP, false), 12);
        stmt.reset().unwrap();

        stmt.bind(2, Value::Integer(-1)).unwrap();
        for (id, text) in [(6, "a"), (3, "a"), (5, "b"), (7, "b")] {
            let StepResult::Row(row) = stmt.step().unwrap() else { panic!("missing row after top-N reset"); };
            assert_eq!((row.get_i64(0), row.get_str(1)), (Some(id), Some(text)));
        }
        assert!(matches!(stmt.step().unwrap(), StepResult::Done));
        assert_eq!(stmt.machine_stmt_status(SQLITE_STMTSTATUS_SORT, true), 3);
        assert_eq!(stmt.machine_stmt_status(SQLITE_STMTSTATUS_FULLSCAN_STEP, true), 18);
        assert_eq!(stmt.machine_stmt_status(SQLITE_STMTSTATUS_SORT, false), 0);
        assert_eq!(stmt.machine_stmt_status(SQLITE_STMTSTATUS_FULLSCAN_STEP, false), 0);
        stmt.finalize().unwrap();
    }
    drop(db);
    assert_eq!(std::fs::read(&path).unwrap(), before);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn group65_seven_table_four_left_preserves_nullable_bindings() {
    let aliases = ["a", "b", "c", "d", "e", "f", "g"];
    let schemas = ["aux", "other", "third", "spare", "archive", "vault", "backup"];
    let markers = [201, 302, 403, 804, 905, 1006, 1107];
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        for (lefts, nullable_parents, filtered) in [
            ([1, 2, 3, 5], [None, None, None, None], [None, None]),
            ([1, 2, 3, 5], [None, Some(1), Some(2), Some(3)], [Some(5), None]),
            ([1, 2, 3, 5], [None, Some(1), Some(1), Some(3)], [Some(3), None]),
            ([1, 2, 3, 5], [None, Some(1), None, Some(3)], [Some(1), Some(5)]),
            ([3, 4, 5, 6], [None, Some(3), None, Some(5)], [None, None]),
        ] {
            let db = Connection::open_in_memory().unwrap();
            db.execute_batch(&format!(
                "PRAGMA encoding='{encoding}'; PRAGMA foreign_keys=ON;
                 CREATE TABLE parent(id INTEGER PRIMARY KEY);
                 CREATE TABLE child(id INTEGER PRIMARY KEY,p INTEGER REFERENCES parent);
                 INSERT INTO parent VALUES(1); INSERT INTO child VALUES(1,1);"
            )).unwrap();
            for (index, alias) in aliases.iter().copied().enumerate() {
                let schema = schemas[index];
                let marker = markers[index];
                db.execute_batch(&format!(
                    "ATTACH ':memory:' AS {schema};
                     CREATE TABLE {schema}.t{alias}(id INTEGER PRIMARY KEY,p INTEGER,marker INTEGER);
                     INSERT INTO {schema}.t{alias} VALUES(1,1,{marker});"
                )).unwrap();
                if lefts.iter().position(|&slot| slot == index).is_none_or(|slot| nullable_parents[slot].is_some()) {
                    db.execute_batch(&format!(
                        "INSERT INTO {schema}.t{alias} VALUES(2,2,{})", 1000 + marker
                    )).unwrap();
                }
            }

            let mut sql = "SELECT a.marker AS a,b.marker AS b,c.marker AS c,d.marker AS d,
                                  e.marker AS e,f.marker AS f,g.marker+0*length(?1) AS g
                           FROM ta AS a".to_owned();
            let mut inner_parents = [0; 7];
            for source in filtered.into_iter().flatten() {
                let dependent = (source + 1..aliases.len())
                    .find(|&index| !lefts.contains(&index) && inner_parents[index] == 0)
                    .unwrap();
                inner_parents[dependent] = source;
            }
            for (index, alias) in aliases.iter().copied().enumerate().skip(1) {
                let (join_type, parent) = if let Some(slot) = lefts.iter().position(|&slot| slot == index) {
                    ("LEFT", nullable_parents[slot].unwrap_or(0))
                } else {
                    ("INNER", inner_parents[index])
                };
                sql.push_str(&format!(" {join_type} JOIN t{alias} AS {alias} ON {}.p={alias}.id", aliases[parent]));
            }
            let mut legacy = db.prepare_v1(&sql).unwrap();
            let mut modern = db.prepare(&sql).unwrap();
            for stmt in [&mut legacy, &mut modern] {
                stmt.bind_text(1, "猫").unwrap();
            }
            let read = |stmt: &mut sqliters::Statement, shadowed: [bool; 4], reprepares| {
                let mut rows = Vec::new();
                while let StepResult::Row(row) = stmt.step().unwrap() {
                    rows.push(row.values().to_vec());
                }
                rows.sort_by_key(|row| match row[0] {
                    Value::Integer(marker) => marker,
                    _ => panic!("expected an integer row marker"),
                });
                let mut expected_markers = markers;
                let mut matched = [true; 7];
                for (slot, index) in lefts.into_iter().enumerate() {
                    let parent = nullable_parents[slot];
                    if shadowed[slot] {
                        expected_markers[index] = 601 + index as i64;
                    }
                    matched[index] = (shadowed[slot] || parent.is_some()) && parent.is_none_or(|parent| matched[parent]);
                }
                let mut expected = vec![expected_markers.map(Value::Integer).to_vec()];
                if filtered.into_iter().flatten().all(|index| matched[index]) {
                    let second_row = expected_markers.into_iter().zip(matched).map(|(marker, has_match)| {
                        if has_match { Value::Integer(1000 + marker) } else { Value::Null }
                    }).collect::<Vec<_>>();
                    expected.push(second_row);
                }
                assert_eq!(rows, expected);
                stmt.reset().unwrap();
                assert_eq!(stmt.c_reprepare_status().0, reprepares);
                assert_eq!(stmt.column_names(), aliases);
                assert_eq!(stmt.sql(), sql);
            };

            let mut shadowed = [false; 4];
            read(&mut legacy, shadowed, 0);
            read(&mut modern, shadowed, 0);
            db.execute_batch("CREATE TABLE main.extra(id INTEGER PRIMARY KEY)").unwrap();
            read(&mut legacy, shadowed, 0);
            read(&mut modern, shadowed, 0);

            for (step, slot) in [3, 0, 2, 1].into_iter().enumerate() {
                let index = lefts[slot];
                let alias = aliases[index];
                db.execute_batch(&format!(
                    "CREATE TEMP TABLE t{alias}(id INTEGER PRIMARY KEY,p INTEGER,marker INTEGER);
                     INSERT INTO temp.t{alias} VALUES(1,1,{}),(2,2,{});",
                    601 + index, 1601 + index
                )).unwrap();
                if step == 0 {
                    assert_eq!(legacy.step().unwrap_err().code, ErrorCode::Schema);
                    assert_eq!(legacy.reset().unwrap_err().code, ErrorCode::Schema);
                }
                shadowed[slot] = true;
                read(&mut modern, shadowed, (step + 1) as u32);
            }
            legacy.finalize().unwrap();
            db.execute_batch(&format!(
                "CREATE TABLE {}.after_shadow(id INTEGER PRIMARY KEY)", schemas[lefts[3]]
            )).unwrap();
            read(&mut modern, shadowed, 4);
            modern.finalize().unwrap();
            assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
        }
    }
}

#[test]
fn group65_seven_table_five_left_preserves_nullable_bindings() {
    let aliases = ["a", "b", "c", "d", "e", "f", "g"];
    let schemas = ["aux", "other", "third", "spare", "archive", "vault", "backup"];
    let markers = [201, 302, 403, 804, 905, 1006, 1107];
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        for (lefts, nullable_parents, filtered) in [
            ([1, 2, 3, 4, 5], [None, None, None, None, None], None),
            ([1, 2, 3, 4, 5], [None, Some(1), Some(2), Some(3), Some(4)], Some(5)),
            ([1, 2, 3, 5, 6], [None, Some(1), Some(1), Some(3), Some(2)], Some(3)),
            ([1, 2, 3, 4, 5], [None, Some(1), None, Some(3), Some(4)], Some(5)),
            ([2, 3, 4, 5, 6], [None, Some(2), None, Some(4), Some(5)], None),
        ] {
            let db = Connection::open_in_memory().unwrap();
            db.execute_batch(&format!(
                "PRAGMA encoding='{encoding}'; PRAGMA foreign_keys=ON;
                 CREATE TABLE parent(id INTEGER PRIMARY KEY);
                 CREATE TABLE child(id INTEGER PRIMARY KEY,p INTEGER REFERENCES parent);
                 INSERT INTO parent VALUES(1); INSERT INTO child VALUES(1,1);"
            )).unwrap();
            for (index, alias) in aliases.iter().copied().enumerate() {
                let schema = schemas[index];
                let marker = markers[index];
                db.execute_batch(&format!(
                    "ATTACH ':memory:' AS {schema};
                     CREATE TABLE {schema}.t{alias}(id INTEGER PRIMARY KEY,p INTEGER,marker INTEGER);
                     INSERT INTO {schema}.t{alias} VALUES(1,1,{marker});"
                )).unwrap();
                if lefts.iter().position(|&slot| slot == index).is_none_or(|slot| nullable_parents[slot].is_some()) {
                    db.execute_batch(&format!(
                        "INSERT INTO {schema}.t{alias} VALUES(2,2,{})", 1000 + marker
                    )).unwrap();
                }
            }

            let mut sql = "SELECT a.marker AS a,b.marker AS b,c.marker AS c,d.marker AS d,
                                  e.marker AS e,f.marker AS f,g.marker+0*length(?1) AS g
                           FROM ta AS a".to_owned();
            let inner = (1..aliases.len()).find(|index| !lefts.contains(index)).unwrap();
            assert!(filtered.is_none_or(|source| source < inner));
            for (index, alias) in aliases.iter().copied().enumerate().skip(1) {
                let (join_type, parent) = if let Some(slot) = lefts.iter().position(|&slot| slot == index) {
                    ("LEFT", nullable_parents[slot].unwrap_or(0))
                } else {
                    ("INNER", filtered.unwrap_or(0))
                };
                sql.push_str(&format!(" {join_type} JOIN t{alias} AS {alias} ON {}.p={alias}.id", aliases[parent]));
            }
            let mut legacy = db.prepare_v1(&sql).unwrap();
            let mut modern = db.prepare(&sql).unwrap();
            for stmt in [&mut legacy, &mut modern] {
                stmt.bind_text(1, "猫").unwrap();
            }
            let read = |stmt: &mut sqliters::Statement, shadowed: [bool; 5], reprepares| {
                let mut rows = Vec::new();
                while let StepResult::Row(row) = stmt.step().unwrap() {
                    rows.push(row.values().to_vec());
                }
                rows.sort_by_key(|row| match row[0] {
                    Value::Integer(marker) => marker,
                    _ => panic!("expected an integer row marker"),
                });
                let mut expected_markers = markers;
                let mut matched = [true; 7];
                for (slot, index) in lefts.into_iter().enumerate() {
                    let parent = nullable_parents[slot];
                    if shadowed[slot] {
                        expected_markers[index] = 601 + index as i64;
                    }
                    matched[index] = (shadowed[slot] || parent.is_some()) && parent.is_none_or(|parent| matched[parent]);
                }
                let mut expected = vec![expected_markers.map(Value::Integer).to_vec()];
                if filtered.is_none_or(|index| matched[index]) {
                    let second_row = expected_markers.into_iter().zip(matched).map(|(marker, has_match)| {
                        if has_match { Value::Integer(1000 + marker) } else { Value::Null }
                    }).collect::<Vec<_>>();
                    expected.push(second_row);
                }
                assert_eq!(rows, expected);
                stmt.reset().unwrap();
                assert_eq!(stmt.c_reprepare_status().0, reprepares);
                assert_eq!(stmt.column_names(), aliases);
                assert_eq!(stmt.sql(), sql);
            };

            let mut shadowed = [false; 5];
            read(&mut legacy, shadowed, 0);
            read(&mut modern, shadowed, 0);
            db.execute_batch("CREATE TABLE main.extra(id INTEGER PRIMARY KEY)").unwrap();
            read(&mut legacy, shadowed, 0);
            read(&mut modern, shadowed, 0);

            for (step, slot) in [4, 0, 2, 3, 1].into_iter().enumerate() {
                let index = lefts[slot];
                let alias = aliases[index];
                db.execute_batch(&format!(
                    "CREATE TEMP TABLE t{alias}(id INTEGER PRIMARY KEY,p INTEGER,marker INTEGER);
                     INSERT INTO temp.t{alias} VALUES(1,1,{}),(2,2,{});",
                    601 + index, 1601 + index
                )).unwrap();
                if step == 0 {
                    assert_eq!(legacy.step().unwrap_err().code, ErrorCode::Schema);
                    assert_eq!(legacy.reset().unwrap_err().code, ErrorCode::Schema);
                }
                shadowed[slot] = true;
                read(&mut modern, shadowed, (step + 1) as u32);
            }
            legacy.finalize().unwrap();
            db.execute_batch(&format!(
                "CREATE TABLE {}.after_shadow(id INTEGER PRIMARY KEY)", schemas[lefts[4]]
            )).unwrap();
            read(&mut modern, shadowed, 5);
            modern.finalize().unwrap();
            assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
        }
    }
}

#[test]
fn group64_strict_without_rowid_mixed_topn_with_primary_prefix() {
    use sqliters_vdbe::opcodes::{OP_IdxGT, OP_Next, OP_OpenEphemeral, OP_OpenRead, OP_SeekGE, OP_Sort};
    use sqliters_vdbe::vdbe::{SQLITE_STMTSTATUS_FULLSCAN_STEP, SQLITE_STMTSTATUS_SORT};

    let path = std::env::temp_dir().join(format!("sqliters-strict-mixed-topn-prefix-{}.db", std::process::id()));
    let created = Command::new(c_p2a_helper()).arg(&path).arg(
        "CREATE TABLE items(v TEXT,w TEXT,s TEXT,id INTEGER,bucket INT,
                            PRIMARY KEY(bucket DESC,id)) WITHOUT ROWID, STRICT;
         INSERT INTO items VALUES ('a','b',NULL,1,0),('a','a','t',2,0),('b','a','t',3,1),
                                  ('b','b','t',4,1),('b','b',NULL,5,2),('b','a','a',6,2),('a','b','t',7,0);
         PRAGMA foreign_key_check; PRAGMA integrity_check;"
    ).output().unwrap();
    assert!(created.status.success(), "{}", String::from_utf8_lossy(&created.stderr));
    assert_eq!(created.stdout, b"ok\n");
    let before = std::fs::read(&path).unwrap();

    let db = Connection::open_with_flags(&path, sqliters::vfs::OpenFlags::READONLY).unwrap();
    db.execute_batch("PRAGMA temp_store=FILE").unwrap();
    let caller = std::thread::current().id();
    db.register_collation("app_first", move |left, right| {
        assert_eq!(std::thread::current().id(), caller);
        right.cmp(left)
    }).unwrap();
    db.register_collation("app_second", move |left, right| {
        assert_eq!(std::thread::current().id(), caller);
        left.cmp(right)
    }).unwrap();

    for (v1, predicate) in [
        (true, "bucket=?1"), (false, "bucket=?1"),
        (true, "?1=bucket"), (false, "?1=bucket"),
    ] {
        let sql = format!("SELECT id,w FROM items WHERE {predicate}
                           ORDER BY v COLLATE APP_FIRST,s COLLATE BINARY NULLS LAST,
                           w COLLATE APP_SECOND DESC,bucket DESC,id DESC LIMIT ?2 OFFSET ?3");
        db.execute_batch("PRAGMA threads=2").unwrap();
        let mut stmt = if v1 { db.prepare_v1(&sql).unwrap() } else { db.prepare(&sql).unwrap() };
        let program = stmt.c_program_for_testing().expect("validated primary-prefix top-N program");
        let open = program.fallible_limit_sort_open.expect("private top-N index");
        assert_eq!(program.a_op[open].opcode, OP_OpenEphemeral);
        let read = program.a_op.iter().find(|op| op.opcode == OP_OpenRead).unwrap();
        assert_eq!(read.p5, 0x02); // C OPFLAG_SEEKEQ
        assert!(program.a_op.windows(2).any(|pair| pair[0].opcode == OP_SeekGE && pair[1].opcode == OP_IdxGT));
        assert!(program.a_op.iter().any(|op| op.opcode == OP_Next && op.p1 == read.p1 && op.p5 == 0));
        assert!(program.a_op.iter().any(|op| op.opcode == OP_Sort));

        stmt.bind(1, Value::Integer(1)).unwrap();
        stmt.bind(2, Value::Integer(7)).unwrap();
        stmt.bind(3, Value::Integer(0)).unwrap();
        let StepResult::Row(first) = stmt.step().unwrap() else { panic!("missing first prefix row"); };
        assert_eq!((first.get_i64(0), first.get_str(1)), (Some(4), Some("b")));
        assert_eq!(stmt.machine_stmt_status(SQLITE_STMTSTATUS_SORT, false), 1);
        assert_eq!(stmt.machine_stmt_status(SQLITE_STMTSTATUS_FULLSCAN_STEP, false), 0);
        db.execute_batch("PRAGMA threads=0").unwrap();
        stmt.reset().unwrap();

        stmt.bind(1, Value::Integer(2)).unwrap();
        stmt.bind(2, Value::Integer(0)).unwrap();
        assert!(matches!(stmt.step().unwrap(), StepResult::Done));
        assert_eq!(stmt.machine_stmt_status(SQLITE_STMTSTATUS_SORT, false), 1);
        stmt.reset().unwrap();

        stmt.bind(1, Value::Integer(99)).unwrap();
        stmt.bind(2, Value::Integer(7)).unwrap();
        assert!(matches!(stmt.step().unwrap(), StepResult::Done));
        assert_eq!(stmt.machine_stmt_status(SQLITE_STMTSTATUS_SORT, false), 2);
        stmt.reset().unwrap();

        stmt.bind(1, Value::Integer(0)).unwrap();
        stmt.bind(2, Value::Integer(-1)).unwrap();
        stmt.bind(3, Value::Integer(1)).unwrap();
        for (id, text) in [(2, "a"), (1, "b")] {
            let StepResult::Row(row) = stmt.step().unwrap() else { panic!("missing row after prefix rebind"); };
            assert_eq!((row.get_i64(0), row.get_str(1)), (Some(id), Some(text)));
        }
        assert!(matches!(stmt.step().unwrap(), StepResult::Done));
        assert_eq!(stmt.machine_stmt_status(SQLITE_STMTSTATUS_SORT, true), 3);
        assert_eq!(stmt.machine_stmt_status(SQLITE_STMTSTATUS_FULLSCAN_STEP, true), 0);
        assert_eq!(stmt.machine_stmt_status(SQLITE_STMTSTATUS_SORT, false), 0);
        stmt.finalize().unwrap();
    }
    drop(db);
    assert_eq!(std::fs::read(&path).unwrap(), before);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn group65_seven_table_six_left_preserves_nullable_bindings() {
    let aliases = ["a", "b", "c", "d", "e", "f", "g"];
    let schemas = ["aux", "other", "third", "spare", "archive", "vault", "backup"];
    let markers = [201, 302, 403, 804, 905, 1006, 1107];
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        for nullable_parents in [
            [None, None, None, None, None, None],
            [None, Some(1), Some(2), Some(3), Some(4), Some(5)],
            [None, Some(1), Some(1), Some(3), Some(2), Some(5)],
            [None, Some(1), None, Some(3), Some(4), Some(5)],
        ] {
            let db = Connection::open_in_memory().unwrap();
            db.execute_batch(&format!(
                "PRAGMA encoding='{encoding}'; PRAGMA foreign_keys=ON;
                 CREATE TABLE parent(id INTEGER PRIMARY KEY);
                 CREATE TABLE child(id INTEGER PRIMARY KEY,p INTEGER REFERENCES parent);
                 INSERT INTO parent VALUES(1); INSERT INTO child VALUES(1,1);"
            )).unwrap();
            for (index, alias) in aliases.iter().copied().enumerate() {
                let schema = schemas[index];
                let marker = markers[index];
                db.execute_batch(&format!(
                    "ATTACH ':memory:' AS {schema};
                     CREATE TABLE {schema}.t{alias}(id INTEGER PRIMARY KEY,p INTEGER,marker INTEGER);
                     INSERT INTO {schema}.t{alias} VALUES(1,1,{marker});"
                )).unwrap();
                if index == 0 || nullable_parents[index - 1].is_some() {
                    db.execute_batch(&format!(
                        "INSERT INTO {schema}.t{alias} VALUES(2,2,{})", 1000 + marker
                    )).unwrap();
                }
            }

            let mut sql = "SELECT a.marker AS a,b.marker AS b,c.marker AS c,d.marker AS d,
                                  e.marker AS e,f.marker AS f,g.marker+0*length(?1) AS g
                           FROM ta AS a".to_owned();
            for (index, alias) in aliases.iter().copied().enumerate().skip(1) {
                let parent = aliases[nullable_parents[index - 1].unwrap_or(0)];
                sql.push_str(&format!(" LEFT JOIN t{alias} AS {alias} ON {parent}.p={alias}.id"));
            }
            let mut legacy = db.prepare_v1(&sql).unwrap();
            let mut modern = db.prepare(&sql).unwrap();
            for stmt in [&mut legacy, &mut modern] {
                stmt.bind_text(1, "猫").unwrap();
            }
            let read = |stmt: &mut sqliters::Statement, shadowed: [bool; 6], reprepares| {
                let mut rows = Vec::new();
                while let StepResult::Row(row) = stmt.step().unwrap() {
                    rows.push(row.values().to_vec());
                }
                rows.sort_by_key(|row| match row[0] {
                    Value::Integer(marker) => marker,
                    _ => panic!("expected an integer row marker"),
                });
                let mut expected_markers = markers;
                let mut matched = [true; 7];
                for (slot, index) in (1..aliases.len()).enumerate() {
                    let parent = nullable_parents[slot];
                    if shadowed[slot] {
                        expected_markers[index] = 601 + index as i64;
                    }
                    matched[index] = (shadowed[slot] || parent.is_some()) && parent.is_none_or(|parent| matched[parent]);
                }
                let second_row = expected_markers.into_iter().zip(matched).map(|(marker, has_match)| {
                    if has_match { Value::Integer(1000 + marker) } else { Value::Null }
                }).collect::<Vec<_>>();
                assert_eq!(rows, [expected_markers.map(Value::Integer).to_vec(), second_row]);
                stmt.reset().unwrap();
                assert_eq!(stmt.c_reprepare_status().0, reprepares);
                assert_eq!(stmt.column_names(), aliases);
                assert_eq!(stmt.sql(), sql);
            };

            let mut shadowed = [false; 6];
            read(&mut legacy, shadowed, 0);
            read(&mut modern, shadowed, 0);
            db.execute_batch("CREATE TABLE main.extra(id INTEGER PRIMARY KEY)").unwrap();
            read(&mut legacy, shadowed, 0);
            read(&mut modern, shadowed, 0);

            for (step, slot) in [5, 0, 2, 3, 1, 4].into_iter().enumerate() {
                let index = slot + 1;
                let alias = aliases[index];
                db.execute_batch(&format!(
                    "CREATE TEMP TABLE t{alias}(id INTEGER PRIMARY KEY,p INTEGER,marker INTEGER);
                     INSERT INTO temp.t{alias} VALUES(1,1,{}),(2,2,{});",
                    601 + index, 1601 + index
                )).unwrap();
                if step == 0 {
                    assert_eq!(legacy.step().unwrap_err().code, ErrorCode::Schema);
                    assert_eq!(legacy.reset().unwrap_err().code, ErrorCode::Schema);
                }
                shadowed[slot] = true;
                read(&mut modern, shadowed, (step + 1) as u32);
            }
            legacy.finalize().unwrap();
            db.execute_batch(&format!(
                "CREATE TABLE {}.after_shadow(id INTEGER PRIMARY KEY)", schemas[6]
            )).unwrap();
            read(&mut modern, shadowed, 6);
            modern.finalize().unwrap();
            assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
        }
    }
}

#[test]
fn group65_eight_table_inner_preserves_sparse_catalog_bindings() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        for reversed in [false, true] {
            let db = Connection::open_in_memory().unwrap();
            db.execute_batch(&format!(
                "PRAGMA encoding='{encoding}'; PRAGMA foreign_keys=ON;
                 CREATE TABLE parent(id INTEGER PRIMARY KEY);
                 CREATE TABLE child(id INTEGER PRIMARY KEY,p INTEGER REFERENCES parent);
                 INSERT INTO parent VALUES(1); INSERT INTO child VALUES(1,1);"
            )).unwrap();
            let mut attached = ["aux", "other", "third", "spare", "archive", "vault", "backup", "reserve", "extra", "top"];
            if reversed {
                attached.reverse();
            }
            for schema in attached {
                db.execute_batch(&format!("ATTACH ':memory:' AS {schema}")).unwrap();
            }
            for (schema, table, marker) in [
                ("aux", "ta", 201), ("backup", "tb", 1102), ("top", "tc", 1403),
                ("backup", "td", 1104), ("top", "te", 1405), ("backup", "tf", 1106),
                ("top", "tg", 1407), ("backup", "th", 1108), ("top", "th", 1408),
            ] {
                db.execute_batch(&format!(
                    "CREATE TABLE {schema}.{table}(id INTEGER PRIMARY KEY,p INTEGER,marker INTEGER);
                     INSERT INTO {schema}.{table} VALUES(1,1,{marker});"
                )).unwrap();
                if table != "ta" {
                    db.execute_batch(&format!(
                        "INSERT INTO {schema}.{table} VALUES(2,2,{})", 1000 + marker
                    )).unwrap();
                }
            }

            let sql = "SELECT a.marker AS a,b.marker AS b,c.marker AS c,d.marker AS d,
                              e.marker AS e,f.marker AS f,g.marker AS g,h.marker+0*length(?1) AS h
                       FROM ta AS a INNER JOIN tb AS b ON a.p=b.id INNER JOIN tc AS c ON b.p=c.id
                       INNER JOIN td AS d ON c.p=d.id INNER JOIN te AS e ON d.p=e.id
                       INNER JOIN tf AS f ON e.p=f.id INNER JOIN tg AS g ON f.p=g.id
                       INNER JOIN th AS h ON g.p=h.id";
            let mut legacy = db.prepare_v1(sql).unwrap();
            let mut modern = db.prepare(sql).unwrap();
            for stmt in [&mut legacy, &mut modern] {
                stmt.bind_text(1, "猫").unwrap();
            }
            let last = if reversed { 1408 } else { 1108 };
            let read = |stmt: &mut sqliters::Statement, shadowed, reprepares| {
                let mut rows = Vec::new();
                while let StepResult::Row(row) = stmt.step().unwrap() {
                    rows.push(row.values().to_vec());
                }
                rows.sort_by_key(|row| match row[0] {
                    Value::Integer(marker) => marker,
                    _ => panic!("expected an integer row marker"),
                });
                let first = if shadowed { 601 } else { 201 };
                let markers = [first, 1102, 1403, 1104, 1405, 1106, 1407, last];
                let mut expected = vec![markers.map(Value::Integer).to_vec()];
                if shadowed {
                    expected.push(markers.map(|marker| Value::Integer(1000 + marker)).to_vec());
                }
                assert_eq!(rows, expected);
                stmt.reset().unwrap();
                assert_eq!(stmt.c_reprepare_status().0, reprepares);
                assert_eq!(stmt.column_names(), ["a", "b", "c", "d", "e", "f", "g", "h"]);
                assert_eq!(stmt.sql(), sql);
            };

            read(&mut legacy, false, 0);
            read(&mut modern, false, 0);
            db.execute_batch("CREATE TABLE main.extra(id INTEGER PRIMARY KEY)").unwrap();
            read(&mut legacy, false, 0);
            read(&mut modern, false, 0);
            db.execute_batch(
                "CREATE TEMP TABLE ta(id INTEGER PRIMARY KEY,p INTEGER,marker INTEGER);
                 INSERT INTO temp.ta VALUES(1,1,601),(2,2,1601);"
            ).unwrap();
            assert_eq!(legacy.step().unwrap_err().code, ErrorCode::Schema);
            assert_eq!(legacy.reset().unwrap_err().code, ErrorCode::Schema);
            legacy.finalize().unwrap();
            read(&mut modern, true, 1);

            db.execute_batch("CREATE TABLE aux.after_shadow(id INTEGER PRIMARY KEY)").unwrap();
            read(&mut modern, true, 1);
            db.execute_batch("ALTER TABLE backup.tb ADD COLUMN note TEXT").unwrap();
            read(&mut modern, true, 2);
            modern.finalize().unwrap();
            assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
        }
    }
}

#[test]
fn group64_strict_without_rowid_mixed_topn_with_prefix_and_threshold() {
    use sqliters_vdbe::opcodes::{OP_Column, OP_Ge, OP_IdxGT, OP_Lt, OP_Next, OP_OpenEphemeral, OP_OpenRead, OP_SeekGE, OP_Sort};
    use sqliters_vdbe::vdbe::{SQLITE_STMTSTATUS_FULLSCAN_STEP, SQLITE_STMTSTATUS_SORT};

    let path = std::env::temp_dir().join(format!("sqliters-strict-mixed-topn-prefix-threshold-{}.db", std::process::id()));
    let created = Command::new(c_p2a_helper()).arg(&path).arg(
        "CREATE TABLE parents(id INTEGER PRIMARY KEY);
         INSERT INTO parents VALUES (1),(2);
         CREATE TABLE items(v TEXT,w TEXT,s TEXT,p INTEGER REFERENCES parents(id),id INTEGER,bucket INT,
                            PRIMARY KEY(bucket DESC,id)) WITHOUT ROWID, STRICT;
         INSERT INTO items VALUES ('a','b',NULL,1,1,0),('a','a','t',1,2,0),('b','a','t',2,3,1),
                                  ('b','b','t',NULL,4,1),('b','b',NULL,2,5,2),('b','a','a',2,6,2),('a','b','t',2,7,0);
         PRAGMA foreign_key_check; PRAGMA integrity_check;"
    ).output().unwrap();
    assert!(created.status.success(), "{}", String::from_utf8_lossy(&created.stderr));
    assert_eq!(created.stdout, b"ok\n");
    let before = std::fs::read(&path).unwrap();

    let db = Connection::open_with_flags(&path, sqliters::vfs::OpenFlags::READONLY).unwrap();
    db.execute_batch("PRAGMA temp_store=FILE; PRAGMA foreign_keys=ON").unwrap();
    let caller = std::thread::current().id();
    db.register_collation("app_first", move |left, right| {
        assert_eq!(std::thread::current().id(), caller);
        right.cmp(left)
    }).unwrap();
    db.register_collation("app_second", move |left, right| {
        assert_eq!(std::thread::current().id(), caller);
        left.cmp(right)
    }).unwrap();

    for (v1, op, jump, present, empty) in [
        (true, ">=", OP_Lt, 2, 3), (false, ">=", OP_Lt, 2, 3),
        (true, "<", OP_Ge, 3, 0), (false, "<", OP_Ge, 3, 0),
    ] {
        let sql = format!("SELECT id,w FROM items WHERE bucket=?1 AND p{op}?2
                           ORDER BY v COLLATE APP_FIRST,s COLLATE BINARY NULLS LAST,
                           w COLLATE APP_SECOND DESC,bucket DESC,id DESC LIMIT ?3 OFFSET ?4");
        db.execute_batch("PRAGMA threads=2").unwrap();
        let mut stmt = if v1 { db.prepare_v1(&sql).unwrap() } else { db.prepare(&sql).unwrap() };
        let program = stmt.c_program_for_testing().expect("validated filtered primary-prefix top-N program");
        let open = program.fallible_limit_sort_open.expect("private top-N index");
        assert_eq!(program.a_op[open].opcode, OP_OpenEphemeral);
        let read = program.a_op.iter().find(|op| op.opcode == OP_OpenRead).unwrap();
        assert_eq!(read.p5, 0x02); // C OPFLAG_SEEKEQ
        let residual = program.a_op.windows(4).find(|ops| {
            ops[0].opcode == OP_SeekGE && ops[1].opcode == OP_IdxGT && ops[2].opcode == OP_Column && ops[3].opcode == jump
        }).expect("key prefix followed by residual threshold");
        let next = &program.a_op[residual[3].p2 as usize];
        assert_eq!(next.opcode, OP_Next);
        assert_eq!(next.p1, read.p1);
        assert_eq!(next.p5, 0);
        assert!(program.a_op.iter().any(|op| op.opcode == OP_Sort));

        for (slot, value) in [(1, 1), (2, present), (3, 7), (4, 0)] {
            stmt.bind(slot, Value::Integer(value)).unwrap();
        }
        let StepResult::Row(first) = stmt.step().unwrap() else { panic!("missing first prefix row"); };
        assert_eq!((first.get_i64(0), first.get_str(1)), (Some(3), Some("a")));
        assert_eq!(stmt.machine_stmt_status(SQLITE_STMTSTATUS_SORT, false), 1);
        assert_eq!(stmt.machine_stmt_status(SQLITE_STMTSTATUS_FULLSCAN_STEP, false), 0);
        db.execute_batch("PRAGMA threads=0").unwrap();
        stmt.reset().unwrap();

        stmt.bind(1, Value::Integer(2)).unwrap();
        stmt.bind(2, Value::Integer(empty)).unwrap();
        assert!(matches!(stmt.step().unwrap(), StepResult::Done));
        assert_eq!(stmt.machine_stmt_status(SQLITE_STMTSTATUS_SORT, false), 2);
        stmt.reset().unwrap();

        stmt.bind(2, Value::Integer(present)).unwrap();
        stmt.bind(3, Value::Integer(0)).unwrap();
        assert!(matches!(stmt.step().unwrap(), StepResult::Done));
        assert_eq!(stmt.machine_stmt_status(SQLITE_STMTSTATUS_SORT, false), 2);
        stmt.reset().unwrap();

        stmt.bind(3, Value::Integer(-1)).unwrap();
        stmt.bind(4, Value::Integer(1)).unwrap();
        let StepResult::Row(row) = stmt.step().unwrap() else { panic!("missing row after compound filter rebind"); };
        assert_eq!((row.get_i64(0), row.get_str(1)), (Some(5), Some("b")));
        assert!(matches!(stmt.step().unwrap(), StepResult::Done));
        assert_eq!(stmt.machine_stmt_status(SQLITE_STMTSTATUS_SORT, true), 3);
        assert_eq!(stmt.machine_stmt_status(SQLITE_STMTSTATUS_FULLSCAN_STEP, true), 0);
        assert_eq!(stmt.machine_stmt_status(SQLITE_STMTSTATUS_SORT, false), 0);
        stmt.finalize().unwrap();
    }
    drop(db);
    assert_eq!(std::fs::read(&path).unwrap(), before);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn group64_temp_literal_prefix_sorter_reprepares_with_ascending_index() {
    assert_temp_literal_prefix_sorter_reprepare(false, None);
    assert_temp_literal_prefix_sorter_reprepare(false, Some(false));
    assert_temp_literal_prefix_sorter_reprepare(false, Some(true));
    assert_temp_literal_prefix_sorter_reprepare(true, None);
    assert_temp_literal_prefix_sorter_reprepare(true, Some(false));
    assert_temp_literal_prefix_sorter_reprepare(true, Some(true));
}

fn assert_temp_literal_prefix_sorter_reprepare(logical_desc: bool, nulls_last: Option<bool>) {
    use sqliters::vdbe::opcodes::{OP_Concat, OP_Next, OP_OpenRead, OP_Rewind, OP_SorterOpen, OP_SorterSort};
    use sqliters::vdbe::vdbeaux::{KEYINFO_ORDER_BIGNULL, KEYINFO_ORDER_DESC, P4};
    use std::sync::{Arc, Mutex};

    let direction = if logical_desc { "DESC" } else { "ASC" };
    let nulls = match nulls_last {
        None => "",
        Some(false) => " NULLS FIRST",
        Some(true) => " NULLS LAST",
    };
    let nulls_last = nulls_last.unwrap_or(logical_desc);
    let desc_flag = if logical_desc { KEYINFO_ORDER_DESC } else { 0 };
    let null_flag = if nulls_last != logical_desc { KEYINFO_ORDER_BIGNULL } else { 0 };
    let sql = format!(
        r#"SELECT ('!' || x) COLLATE "reverse sort" AS shifted
           FROM temp.same_name ORDER BY shifted {direction}{nulls}"#
    );
    let (nonnull, scan_pairs, asc_pairs): (_, &[(&str, &str)], &[(&str, &str)]) = if logical_desc {
        (
            [Some("!one"), Some("!three"), Some("!two")],
            &[("!two", "!three"), ("!one", "!three")],
            &[("!three", "!one"), ("!two", "!one"), ("!two", "!three")],
        )
    } else {
        (
            [Some("!two"), Some("!three"), Some("!one")],
            &[("!two", "!three"), ("!one", "!two"), ("!one", "!three")],
            &[("!three", "!one"), ("!two", "!three")],
        )
    };
    let [first, second, third] = nonnull;
    let rows = if nulls_last {
        [first, second, third, None]
    } else {
        [None, first, second, third]
    };
    let desc_pairs: &[(&str, &str)] = if logical_desc {
        &[("!one", "!three"), ("!one", "!two"), ("!three", "!two")]
    } else {
        &[("!one", "!three"), ("!three", "!two")]
    };
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        let pairs = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let observed = Arc::clone(&pairs);
        db.register_collation("reverse sort", move |left, right| {
            observed.lock().unwrap().push((left.to_owned(), right.to_owned()));
            right.cmp(left)
        }).unwrap();
        db.execute_batch(&format!(
            r#"PRAGMA encoding='{encoding}';
               CREATE TABLE same_name(x COLLATE "reverse sort");
               INSERT INTO main.same_name VALUES('main-z'), (NULL), ('main-a');
               CREATE INDEX main.same_ix ON same_name(x);
               CREATE TEMP TABLE same_name(x COLLATE "reverse sort", label TEXT);
               INSERT INTO temp.same_name VALUES('one','d'), (NULL,'c'), ('two','a'), ('three','b');"#
        )).unwrap();

        let mut stmt = db.prepare(&sql).unwrap();
        for (ddl, physical_desc, reprepare) in [
            (None, None, 0),
            (Some("CREATE INDEX temp.same_ix ON same_name(x ASC)"), Some(false), 1),
            (None, Some(false), 1),
            (Some("DROP INDEX temp.same_ix"), None, 2),
            (Some("CREATE INDEX temp.same_ix ON same_name(x DESC)"), Some(true), 3),
            (None, Some(true), 3),
            (Some("DROP INDEX temp.same_ix; CREATE INDEX temp.same_ix ON same_name(x ASC)"), Some(false), 4),
        ] {
            if let Some(ddl) = ddl {
                db.execute_batch(ddl).unwrap();
            }
            pairs.lock().unwrap().clear();
            let mut actual_rows = Vec::new();
            while let StepResult::Row(row) = stmt.step().unwrap() {
                actual_rows.push(row.get_str(0).map(str::to_owned));
            }
            assert_eq!(actual_rows.iter().map(|row| row.as_deref()).collect::<Vec<_>>(), rows);
            let expected = match physical_desc {
                Some(false) => asc_pairs,
                Some(true) => desc_pairs,
                None => scan_pairs,
            };
            let trace = pairs.lock().unwrap();
            let actual: Vec<_> = trace.iter().map(|(l,r)| (l.as_str(),r.as_str())).collect();
            assert_eq!(actual, expected, "{encoding}: {ddl:?}");
            drop(trace);
            assert_eq!(stmt.c_reprepare_status().0, reprepare);
            assert_eq!(stmt.machine_stmt_status(2, true), 1);
            assert_eq!(stmt.machine_stmt_status(1, true), 3);
            let program = stmt.c_program_for_testing().unwrap();
            assert_eq!(program.btree_mask, 1 << DatabaseId::TEMP.index());
            let read = program.a_op.iter().find(|op| op.opcode == OP_OpenRead).unwrap();
            assert_eq!(read.p3, 1);
            match physical_desc {
                Some(physical_desc) => {
                    let P4::KeyInfo(key) = &read.p4 else { panic!("expected covering index") };
                    let expected_flags = if physical_desc { KEYINFO_ORDER_DESC } else { 0 };
                    assert_eq!(key.a_sort_flags[0], expected_flags);
                }
                None => assert!(matches!(read.p4, P4::Int32(1))),
            }
            for opcode in [OP_Rewind, OP_Next] {
                assert!(program.a_op.iter().any(|op| op.opcode == opcode && op.p1 == read.p1));
            }
            let sorter = program.a_op.iter().find(|op| op.opcode == OP_SorterOpen).unwrap();
            let P4::KeyInfo(key) = &sorter.p4 else { panic!("expected sorter key") };
            assert_eq!(
                key.a_sort_flags[0] & (KEYINFO_ORDER_DESC | KEYINFO_ORDER_BIGNULL),
                desc_flag | null_flag
            );
            assert!(program.a_op.iter().any(|op| op.opcode == OP_Concat));
            assert!(program.a_op.iter().any(|op| op.opcode == OP_SorterSort));
            stmt.reset().unwrap();
        }
        stmt.finalize().unwrap();

        for (physical, first) in [
            (Some("ASC"), asc_pairs[0]),
            (Some("DESC"), desc_pairs[0]),
            (None, scan_pairs[0]),
        ] {
            db.register_collation("reverse sort", |left, right| right.cmp(left)).unwrap();
            db.execute_batch("DROP INDEX temp.same_ix").unwrap();
            if let Some(physical) = physical {
                db.execute_batch(&format!("CREATE INDEX temp.same_ix ON same_name(x {physical})")).unwrap();
            }
            let observed = Arc::clone(&pairs);
            db.register_fallible_collation("reverse sort", move |left, right| {
                observed.lock().unwrap().push((left.to_owned(), right.to_owned()));
                Err(SqliteError::new(ErrorCode::Error, "collation stopped"))
            }).unwrap();
            pairs.lock().unwrap().clear();
            let mut failed = db.prepare(&sql).unwrap();
            assert!(failed.c_program_for_testing().is_some());
            let error = failed.step().unwrap_err();
            assert_eq!(error.code, ErrorCode::Error);
            assert_eq!(error.message, "collation stopped");
            assert_eq!(*pairs.lock().unwrap(), [(first.0.to_owned(), first.1.to_owned())]);
        }
    }
}

#[test]
fn group65_indexed_stock_minmax_keep_the_ordered_representative_type() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        for descending in [false, true] {
            let db = Connection::open_in_memory().unwrap();
            let direction = if descending { "DESC" } else { "ASC" };
            db.execute_batch(&format!(
                "PRAGMA encoding='{encoding}'; PRAGMA foreign_keys=ON;
                 CREATE TABLE groups(id INTEGER PRIMARY KEY);
                 INSERT INTO groups VALUES(1),(2);
                 CREATE TABLE fact(id INTEGER PRIMARY KEY,grp INTEGER REFERENCES groups(id),
                                   v,n COLLATE NOCASE,r COLLATE RTRIM);
                 INSERT INTO fact VALUES(1,1,2,'z','z'),(2,1,2.0,'Z','z '),
                                        (3,2,-1.0,'a','a'),(4,2,-1,'b','b');
                 CREATE INDEX fact_group_v ON fact(grp,v {direction});
                 CREATE INDEX fact_group_r ON fact(grp,r {direction});
                 CREATE INDEX fact_value_n ON fact(n {direction});"
            )).unwrap();

            let max = db.query("SELECT max(v) FROM fact WHERE grp=1", &[]).unwrap();
            assert!(match (descending, &max.rows[0].values()[0]) {
                (false, Value::Real(n)) => n.to_bits() == 2.0f64.to_bits(),
                (true, Value::Integer(2)) => true,
                _ => false,
            });
            let min = db.query("SELECT min(v) FROM fact WHERE grp=2", &[]).unwrap();
            assert!(match (descending, &min.rows[0].values()[0]) {
                (false, Value::Real(n)) => n.to_bits() == (-1.0f64).to_bits(),
                (true, Value::Integer(-1)) => true,
                _ => false,
            });
            let nocase = db.query("SELECT max(n) FROM fact", &[]).unwrap();
            let rtrim = db.query("SELECT max(r) FROM fact WHERE grp=1", &[]).unwrap();
            assert_eq!(nocase.rows[0].get_str(0), Some(if descending { "z" } else { "Z" }));
            assert_eq!(rtrim.rows[0].get_str(0), Some(if descending { "z" } else { "z " }));
            assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
        }
    }
}

#[test]
fn group65_paired_rtrim_extrema_follow_the_covering_index_order() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        for rtrim_last in [false, true] {
            let db = Connection::open_in_memory().unwrap();
            db.execute_batch(&format!(
                "PRAGMA encoding='{encoding}'; PRAGMA foreign_keys=ON;
                 CREATE TABLE groups(id INTEGER PRIMARY KEY); INSERT INTO groups VALUES(1);
                 CREATE TABLE fact(id INTEGER PRIMARY KEY,grp INTEGER REFERENCES groups(id),v);
                 INSERT INTO fact VALUES(1,1,'A'),(2,1,'A '),(3,1,'z'),(4,1,'z ');"
            )).unwrap();
            let collations = if rtrim_last { ["BINARY", "RTRIM"] } else { ["RTRIM", "BINARY"] };
            for collation in collations {
                db.execute_batch(&format!(
                    "CREATE INDEX fact_{collation} ON fact(grp,v COLLATE {collation} DESC)"
                )).unwrap();
            }
            let asc = db.query(
                "SELECT grp,min(v COLLATE RTRIM),max(v COLLATE RTRIM) FROM fact GROUP BY grp ORDER BY grp",
                &[],
            ).unwrap();
            let filtered = db.query(
                "SELECT min(v COLLATE RTRIM),max(v COLLATE RTRIM) FROM fact WHERE grp=1",
                &[],
            ).unwrap();
            let (lo, hi) = if rtrim_last { ("A", "z") } else { ("A ", "z ") };
            assert_eq!(asc.rows[0].get_str(1), Some(lo));
            assert_eq!(asc.rows[0].get_str(2), Some(hi));
            assert_eq!(filtered.rows[0].get_str(0), Some(lo));
            assert_eq!(filtered.rows[0].get_str(1), Some(hi));
            assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
        }
    }
}

#[test]
fn group65_datetime_rollover_uses_the_effective_calendar_day() {
    use sqliters::{Connection, StepResult, Value};
    let db = Connection::open_in_memory().unwrap();
    let cases = [
        ("datetime('2024-02-29 09:08:07.250','+1 year','floor')", Value::Text("2025-02-28 09:08:07".into())),
        ("datetime('2024-02-29 09:08:07.250','+1 year','ceiling')", Value::Text("2025-03-01 09:08:07".into())),
        ("datetime('2024-03-31T03:04:05.875','-1 month','floor')", Value::Text("2024-02-29 03:04:05".into())),
        ("datetime('2023-01-31 00:15:12.125+14:00','+1 month','floor')", Value::Text("2023-02-28 10:15:12".into())),
        ("datetime('2024-02-29 23:00:00.625-02:00','+1 year','floor')", Value::Text("2025-03-01 01:00:00".into())),
        ("time('2024-02-29 09:08:07.250','+1 year','floor')", Value::Text("09:08:07".into())),
        ("unixepoch('1970-01-31 00:00:00','+1 month','floor')", Value::Integer(5_011_200)),
        ("date('2024-02-29','+1 year','floor')", Value::Text("2025-02-28".into())),
    ];
    for (expr, expected) in cases {
        let sql = format!("SELECT {expr}");
        for legacy in [false, true] {
            let mut stmt = if legacy { db.prepare_v1(&sql) } else { db.prepare(&sql) }.unwrap();
            assert!(
                matches!(stmt.step().unwrap(), StepResult::Row(ref row) if row.values() == std::slice::from_ref(&expected)),
                "{sql}"
            );
            assert!(matches!(stmt.step().unwrap(), StepResult::Done));
            stmt.finalize().unwrap();
        }
    }
    db.try_close().unwrap();
}

#[test]
fn group65_strftime_iso_week_year_follows_thursday() {
    use sqliters::{Connection, StepResult, Value};
    let db = Connection::open_in_memory().unwrap();
    for (date, text) in [
        ("2021-01-01", "2020 20 53 5"),
        ("2024-12-30", "2025 25 01 1"),
        ("2000-01-01", "1999 99 52 6"),
        ("-0001-01-04", "-001 -1 01 1"),
        ("2025-01-01 00:30:00+03:00", "2025 25 01 2"),
    ] {
        let expected = Value::Text(text.into());
        for legacy in [false, true] {
            let sql = format!("SELECT strftime('%G %g %V %u', '{date}')");
            let mut stmt = if legacy { db.prepare_v1(&sql) } else { db.prepare(&sql) }.unwrap();
            assert!(
                matches!(stmt.step().unwrap(), StepResult::Row(ref row) if row.values() == std::slice::from_ref(&expected)),
                "{sql}",
            );
            assert!(matches!(stmt.step().unwrap(), StepResult::Done));
            stmt.finalize().unwrap();
        }
    }
    let unknown = db.query("SELECT strftime('%G %Q','2024-02-29')", &[]).unwrap();
    assert_eq!(unknown.rows[0].values(), [Value::Null]);
    db.try_close().unwrap();
}

#[test]
fn group65_stock_minmax_on_composite_index_matches_text_and_real_prefixes() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        for direction in ["ASC", "DESC"] {
            let db = Connection::open_in_memory().unwrap();
            db.execute_batch(&format!(
                "PRAGMA encoding='{encoding}'; PRAGMA foreign_keys=ON;
                 CREATE TABLE groups(id INTEGER PRIMARY KEY, key TEXT COLLATE NOCASE UNIQUE);
                 INSERT INTO groups VALUES(1,'one'),(2,'two');
                 CREATE TABLE fact(id INTEGER PRIMARY KEY, group_id INTEGER REFERENCES groups(id),
                                   key TEXT COLLATE NOCASE REFERENCES groups(key), n, s COLLATE RTRIM);
                 INSERT INTO fact VALUES(1,1,'one',2,'z'),(2,1,'ONE',2.0,'z '),
                                        (3,2,'two',9,'outside');
                 CREATE INDEX fact_n ON fact(group_id DESC, n {direction});
                 CREATE INDEX fact_s ON fact(key DESC, s {direction});"
            )).unwrap();

            for constraint in ["group_id=1.0", "'1'=group_id", "group_id='1' COLLATE BINARY"] {
                let max = db.query(&format!("SELECT max(n) FROM fact WHERE {constraint}"), &[]).unwrap();
                assert!(match (direction, &max.rows[0].values()[0]) {
                    ("ASC", Value::Real(n)) => n.to_bits() == 2.0f64.to_bits(),
                    ("DESC", Value::Integer(2)) => true,
                    _ => false,
                });
            }
            for constraint in ["key='OnE'", "'One'=key", "'ONE' COLLATE NOCASE=key"] {
                let min = db.query(&format!("SELECT min(s) FROM fact WHERE {constraint}"), &[]).unwrap();
                let max = db.query(&format!("SELECT max(s) FROM fact WHERE {constraint}"), &[]).unwrap();
                let (lo, hi) = if direction == "ASC" { ("z", "z ") } else { ("z ", "z") };
                assert_eq!(min.rows[0].get_str(0), Some(lo));
                assert_eq!(max.rows[0].get_str(0), Some(hi));
            }
            let binary = db.query("SELECT max(s) FROM fact WHERE key='ONE' COLLATE BINARY", &[]).unwrap();
            assert_eq!(binary.rows[0].get_str(0), Some("z "));
            assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
        }
    }
}

#[test]
fn group65_civil_calendar_modifiers_preserve_signed_year_and_week() {
    use sqliters::{Connection, Value};
    let db = Connection::open_in_memory().unwrap();
    for (sql, expected) in [
        ("SELECT date('-0001-01-31','+1 month','floor')", "-0001-02-28"),
        ("SELECT datetime('-0004-02-29 23:59:59.250','+1 year','floor')", "-0003-02-28 23:59:59"),
        ("SELECT strftime('%U %W','2024-03-31','+1 day')", "13 14"),
        ("SELECT strftime('%U %W','2021-01-01','weekday 2')", "01 01"),
        ("SELECT strftime('%G-W%V-%u','-0050-12-31','+1 month','floor')", "-049-W05-3"),
    ] {
        let expected = Value::Text(expected.into());
        let result = db.query(sql, &[]).unwrap();
        assert_eq!(result.rows[0].values(), std::slice::from_ref(&expected), "{sql}");
    }
    db.try_close().unwrap();
}

#[test]
fn group65_strftime_week_and_hour_fields_accept_explicit_time_modifiers() {
    use sqliters::{Connection, Value};
    let db = Connection::open_in_memory().unwrap();
    for (sql, expected) in [
        ("SELECT strftime('%U %W %l',86400.25,'unixepoch','+1 day')", "00 00 12"),
        ("SELECT strftime('%U %W %l',2451544.5,'julianday','+1 day')", "01 00 12"),
        ("SELECT strftime('%l','2000-01-01 04:25:00','+1 day')", " 4"),
        ("SELECT strftime('%l %P','2024-02-29 12:10:00','-3 hours')", " 9 am"),
    ] {
        let result = db.query(sql, &[]).unwrap();
        assert_eq!(result.rows[0].values(), [Value::Text(expected.into())], "{sql}");
    }
    db.try_close().unwrap();
}

#[test]
fn group65_stock_minmax_on_composite_index_reuses_bound_equality() {
    fn read(stmt: &mut sqliters::Statement) -> Value {
        let StepResult::Row(row) = stmt.step().unwrap() else { panic!("expected aggregate row") };
        let value = row.values()[0].clone();
        assert!(matches!(stmt.step().unwrap(), StepResult::Done));
        stmt.reset().unwrap();
        value
    }

    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        for direction in ["ASC", "DESC"] {
            let db = Connection::open_in_memory().unwrap();
            db.execute_batch(&format!(
                "PRAGMA encoding='{encoding}'; PRAGMA foreign_keys=ON;
                 CREATE TABLE parent(id INTEGER PRIMARY KEY, label TEXT COLLATE NOCASE UNIQUE);
                 INSERT INTO parent VALUES(1,'one'),(2,'two');
                 CREATE TABLE fact(id INTEGER PRIMARY KEY, k INTEGER REFERENCES parent(id),
                                   label TEXT COLLATE NOCASE REFERENCES parent(label), n, s COLLATE RTRIM);
                 INSERT INTO fact VALUES(1,1,'one',2,'z'),(2,1,'ONE',2.0,'z '),(3,2,'two',9,'outside');
                 CREATE INDEX fact_n ON fact(k DESC,n {direction});
                 CREATE INDEX fact_s ON fact(label DESC,s {direction});"
            )).unwrap();

            for legacy in [false, true] {
                let prepare = |sql| if legacy { db.prepare_v1(sql) } else { db.prepare(sql) }.unwrap();
                let mut max = prepare("SELECT max(n) FROM fact WHERE k=?1");
                assert!(matches!(read(&mut max), Value::Null));
                max.bind(1, 1).unwrap();
                for value in [read(&mut max), read(&mut max)] {
                    assert!(match (direction, value) {
                        ("ASC", Value::Real(n)) => n.to_bits() == 2.0f64.to_bits(),
                        ("DESC", Value::Integer(2)) => true,
                        _ => false,
                    });
                }
                max.bind(1, "2").unwrap();
                assert!(matches!(read(&mut max), Value::Integer(9)));
                max.clear_bindings().unwrap();
                assert!(matches!(read(&mut max), Value::Null));
                max.finalize().unwrap();

                let mut min = prepare("SELECT min(s) FROM fact WHERE label=?1");
                min.bind(1, "OnE").unwrap();
                let first = if direction == "ASC" { "z" } else { "z " };
                assert!(matches!(read(&mut min), Value::Text(s) if s == first));
                min.bind(1, "two").unwrap();
                assert!(matches!(read(&mut min), Value::Text(s) if s == "outside"));
                min.bind(1, Value::Null).unwrap();
                assert!(matches!(read(&mut min), Value::Null));
                min.finalize().unwrap();
            }
            assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
        }
    }
}

#[test]
fn group64_strict_without_rowid_prefix_lt_topn_stops_at_fallible_comparison() {
    use sqliters_vdbe::vdbe::{SQLITE_STMTSTATUS_FULLSCAN_STEP, SQLITE_STMTSTATUS_SORT};

    let path = std::env::temp_dir().join(format!("sqliters-strict-prefix-lt-fallible-{}.db", std::process::id()));
    let created = Command::new(c_p2a_helper()).arg(&path).arg(
        "CREATE TABLE items(v TEXT,w TEXT,s TEXT,p INTEGER,id INTEGER,bucket INT,
                            PRIMARY KEY(bucket DESC,id)) WITHOUT ROWID, STRICT;
         INSERT INTO items VALUES ('b','a','t',1,1,2),('b','b','t',2,2,2),('b','c','t',1,3,2);
         PRAGMA integrity_check;"
    ).output().unwrap();
    assert!(created.status.success(), "{}", String::from_utf8_lossy(&created.stderr));
    assert_eq!(created.stdout, b"ok\n");
    let before = std::fs::read(&path).unwrap();

    let db = Connection::open_with_flags(&path, sqliters::vfs::OpenFlags::READONLY).unwrap();
    db.execute_batch("PRAGMA temp_store=FILE; PRAGMA threads=2").unwrap();
    let caller = std::thread::current().id();
    let calls = Arc::new(AtomicUsize::new(0));
    let first = Arc::clone(&calls);
    db.create_fallible_collation("app_first", move |left, right| {
        assert_eq!(std::thread::current().id(), caller);
        first.fetch_add(1, AtomicOrdering::Relaxed);
        Ok(right.cmp(left))
    }).unwrap();

    let failure = SqliteError::new(ErrorCode::Error, "ordinary application comparison failure");
    let callback_failure = failure.clone();
    let armed = Arc::new(AtomicBool::new(false));
    let callback_armed = Arc::clone(&armed);
    let second = Arc::clone(&calls);
    db.create_fallible_collation("app_second", move |left, right| {
        assert_eq!(std::thread::current().id(), caller);
        second.fetch_add(1, AtomicOrdering::Relaxed);
        if callback_armed.swap(false, AtomicOrdering::Relaxed) {
            return Err(callback_failure.clone());
        }
        Ok(left.cmp(right))
    }).unwrap();

    let sql = "SELECT id,w FROM items WHERE bucket=?1 AND p<?2
               ORDER BY v COLLATE APP_FIRST,s COLLATE BINARY,w COLLATE APP_SECOND DESC,bucket DESC,id DESC
               LIMIT ?3 OFFSET ?4";
    for v1 in [true, false] {
        let mut stmt = if v1 { db.prepare_v1(sql).unwrap() } else { db.prepare(sql).unwrap() };
        let program = stmt.c_program_for_testing().expect("verified private top-N program");
        assert!(program.fallible_limit_sort_open.is_some());
        for (slot, value) in [(1, 2), (2, 3), (3, 7), (4, 0)] {
            stmt.bind(slot, Value::Integer(value)).unwrap();
        }
        calls.store(0, AtomicOrdering::Relaxed);
        armed.store(true, AtomicOrdering::Relaxed);
        assert_eq!(stmt.step().unwrap_err(), failure);
        assert_eq!(calls.load(AtomicOrdering::Relaxed), 2);
        assert!(!stmt.is_busy());
        assert_eq!(stmt.machine_stmt_status(SQLITE_STMTSTATUS_SORT, false), 0);
        assert_eq!(stmt.reset().unwrap_err(), failure);

        for (id, text) in [(3, "c"), (2, "b"), (1, "a")] {
            let StepResult::Row(row) = stmt.step().unwrap() else { panic!("missing row after comparator reset"); };
            assert_eq!((row.get_i64(0), row.get_str(1)), (Some(id), Some(text)));
        }
        assert!(matches!(stmt.step().unwrap(), StepResult::Done));
        assert_eq!(stmt.machine_stmt_status(SQLITE_STMTSTATUS_SORT, true), 1);
        assert_eq!(stmt.machine_stmt_status(SQLITE_STMTSTATUS_FULLSCAN_STEP, true), 0);
        stmt.finalize().unwrap();
    }
    drop(db);
    assert_eq!(std::fs::read(&path).unwrap(), before);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn group65_stock_minmax_reprepares_on_small_integer_class_changes() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA encoding='{encoding}'; PRAGMA foreign_keys=ON;
             CREATE TABLE parent(k INTEGER PRIMARY KEY); INSERT INTO parent VALUES(0),(1),(2);
             CREATE TABLE fact(k INTEGER REFERENCES parent(k), v);
             INSERT INTO fact VALUES(0,3),(0,3.0),(1,5),(1,5.0),(2,7);
             CREATE INDEX fact_kv ON fact(k, v);"
        )).unwrap();
        for legacy in [false, true] {
            let sql = "SELECT max(v) FROM fact WHERE k=?1";
            let mut stmt = if legacy { db.prepare_v1(sql) } else { db.prepare(sql) }.unwrap();
            let phases = [
                (None, false, 0, None),
                (Some(Value::Integer(0)), false, 1, Some(3.0)),
                (Some(Value::Integer(1)), false, 1, Some(5.0)),
                (None, false, 1, Some(5.0)),
                (Some(Value::Real(1.0)), false, 2, Some(5.0)),
                (Some(Value::Text("0".into())), false, 2, Some(3.0)),
                (Some(Value::Integer(2)), false, 2, Some(7.0)),
                (Some(Value::Null), false, 2, None),
                (Some(Value::Integer(0)), false, 3, Some(3.0)),
                (None, true, 4, None),
                (None, true, 5, None),
            ];
            for (binding, clear, count, expected) in phases {
                if let Some(binding) = binding {
                    stmt.bind(1, binding).unwrap();
                }
                if clear {
                    stmt.clear_bindings().unwrap();
                }
                let StepResult::Row(row) = stmt.step().unwrap() else { panic!("expected aggregate row") };
                assert_eq!(row.get_f64(0), expected);
                assert!(matches!(stmt.step().unwrap(), StepResult::Done));
                stmt.reset().unwrap();
                assert_eq!(stmt.c_reprepare_status(), (if legacy { 0 } else { count }, false));
            }
            stmt.finalize().unwrap();
        }
        assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
    }
}

#[test]
fn group65_localtime_utc_and_schema_context_follow_sqlite() {
    use sqliters::{Connection, ErrorCode, Value};

    let db = Connection::open_in_memory().unwrap();
    let row = db
        .query(
            "SELECT datetime('2024-02-10 12:00:15.125Z',
                    'localtime', 'localtime', 'utc', 'utc', 'subsec')",
            &[],
        )
        .unwrap();
    assert_eq!(
        row.rows[0].values(),
        [Value::Text("2024-02-10 12:00:15.125".into())]
    );

    db.execute_batch(
        "CREATE TABLE sample(
            stamp TEXT, modifier TEXT,
            display TEXT GENERATED ALWAYS AS(strftime('%H',stamp,modifier)) STORED
        )",
    )
    .unwrap();
    let error = db
        .execute("INSERT INTO sample VALUES('2024-02-10 12:00:00Z','localtime')")
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::Error);
    assert_eq!(
        error.message,
        "non-deterministic use of strftime() in a generated column"
    );
    db.execute_batch("INSERT INTO sample VALUES('invalid','localtime')")
        .unwrap();
    let row = db.query("SELECT display FROM sample", &[]).unwrap();
    assert_eq!(row.rows.len(), 1);
    assert_eq!(row.rows[0].values(), [Value::Null]);
    db.try_close().unwrap();
}

#[test]
fn group65_stock_minmax_uses_bound_type_for_text_prefix_reprepare() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        for (collation, equivalent) in [("BINARY", "one"), ("NOCASE", "OnE"), ("RTRIM", "one ")] {
            let db = Connection::open_in_memory().unwrap();
            db.execute_batch(&format!(
                "PRAGMA encoding='{encoding}'; PRAGMA foreign_keys=ON;
                 CREATE TABLE parent(k TEXT COLLATE {collation} PRIMARY KEY);
                 INSERT INTO parent VALUES('0'),('1'),('one');
                 CREATE TABLE fact(k TEXT COLLATE {collation} REFERENCES parent(k), v);
                 INSERT INTO fact VALUES('0',2),('0',2.0),('1',3),('1',3.0),('one',7),('one',7.0);
                 CREATE INDEX fact_kv ON fact(k DESC, v);"
            )).unwrap();
            for legacy in [false, true] {
                let sql = "SELECT max(v) FROM fact WHERE k=?1";
                let mut stmt = if legacy { db.prepare_v1(sql) } else { db.prepare(sql) }.unwrap();
                let phases = [
                    (Some(Value::Text("one".into())), false, 0, Some(7.0)),
                    (Some(Value::Text(equivalent.into())), false, 0, Some(7.0)),
                    (Some(Value::Integer(1)), false, 1, Some(3.0)),
                    (Some(Value::Text("1".into())), false, 2, Some(3.0)),
                    (Some(Value::Integer(0)), false, 3, Some(2.0)),
                    (Some(Value::Integer(1)), false, 3, Some(3.0)),
                    (None, false, 3, Some(3.0)),
                    (None, true, 4, None),
                ];
                for (binding, clear, count, expected) in phases {
                    match binding {
                        Some(Value::Text(value)) => { stmt.bind_text(1, &value).unwrap(); }
                        Some(value) => { stmt.bind(1, value).unwrap(); }
                        None => {}
                    }
                    if clear {
                        stmt.clear_bindings().unwrap();
                    }
                    let StepResult::Row(row) = stmt.step().unwrap() else { panic!("expected aggregate row") };
                    assert!(match (&row.values()[0], expected) {
                        (Value::Null, None) => true,
                        (Value::Real(actual), Some(expected)) => *actual == expected,
                        _ => false,
                    });
                    assert!(matches!(stmt.step().unwrap(), StepResult::Done));
                    stmt.reset().unwrap();
                    assert_eq!(stmt.c_reprepare_status(), (if legacy { 0 } else { count }, false));
                }
                stmt.finalize().unwrap();
            }
            assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
        }
    }
}

#[test]
fn group65_ambient_date_arguments_respect_schema_clock_rules() {
    use sqliters::{Connection, ErrorCode, Value};

    let db = Connection::open_in_memory().unwrap();
    let current = db
        .query(
            "SELECT typeof(unixepoch('subsec')), length(datetime('subsecond')),
                    unixepoch('subsec') = unixepoch('subsec')",
            &[],
        )
        .unwrap();
    assert_eq!(
        current.rows[0].values(),
        [Value::Text("real".into()), Value::Integer(23), Value::Integer(1)]
    );
    db.execute_batch(
        "CREATE TABLE clock_argument(
            stamp TEXT,
            span TEXT GENERATED ALWAYS AS(timediff(stamp,'2000-01-01')) STORED
        )",
    )
    .unwrap();
    let error = db
        .execute("INSERT INTO clock_argument(stamp) VALUES('now')")
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::Error);
    assert_eq!(
        error.message,
        "non-deterministic use of timediff() in a generated column"
    );
    db.execute("INSERT INTO clock_argument(stamp) VALUES('invalid')")
        .unwrap();
    let row = db.query("SELECT span FROM clock_argument", &[]).unwrap();
    assert_eq!(row.rows.len(), 1);
    assert_eq!(row.rows[0].values(), [Value::Null]);
    db.try_close().unwrap();
}

#[test]
fn group65_strftime_week_and_hour_fields_use_current_time() {
    use sqliters::{Connection, Value};

    let db = Connection::open_in_memory().unwrap();
    let result = db
        .query(
            "SELECT length(strftime('%U %W %l')),
                    strftime('%W','subsecond','+1 day') =
                        strftime('%W',date('now','+1 day')),
                    CAST(strftime('%l','now','localtime') AS INTEGER) =
                        CAST(strftime('%I','now','localtime') AS INTEGER)",
            &[],
        )
        .unwrap();
    assert_eq!(
        result.rows[0].values(),
        [Value::Integer(8), Value::Integer(1), Value::Integer(1)]
    );
    db.try_close().unwrap();
}

#[test]
fn group65_strftime_week_and_hour_fields_use_signed_calendar_dates() {
    use sqliters::{Connection, Value};

    let db = Connection::open_in_memory().unwrap();
    let result = db
        .query(
            "SELECT strftime('%U %W %l','-0004-02-29','start of month'),
                    strftime('%U %W %l','-0001-01-01 12:00:00','localtime') =
                        strftime('%U %W %l',datetime('-0001-01-01 12:00:00','localtime'))",
            &[],
        )
        .unwrap();
    assert_eq!(
        result.rows[0].values(),
        [Value::Text("04 05 12".into()), Value::Integer(1)]
    );
    db.try_close().unwrap();
}

#[test]
fn group65_stock_minmax_heap_group_keeps_final_all_null_row() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA encoding='{encoding}'; PRAGMA foreign_keys=ON;
             CREATE TABLE parent(id INTEGER PRIMARY KEY); INSERT INTO parent VALUES(0),(1),(7);
             CREATE TABLE fact(id INTEGER PRIMARY KEY,grp INTEGER REFERENCES parent(id),v,note TEXT);
             INSERT INTO fact VALUES(1,0,NULL,'first'),(2,1,-4.0,'real-min'),(3,1,5,'int-max'),
                                    (4,0,NULL,'middle'),(5,1,-4,'int-min'),(6,1,5.0,'real-max'),
                                    (7,0,NULL,'last');"
        )).unwrap();
        for legacy in [false, true] {
            for direction in ["ASC", "DESC"] {
                for aggregate in ["min", "max"] {
                    let sql = format!("SELECT grp,id,note,{aggregate}(v) FROM fact GROUP BY grp ORDER BY grp {direction}");
                    let mut stmt = if legacy { db.prepare_v1(&sql) } else { db.prepare(&sql) }.unwrap();
                    let order = if direction == "ASC" { [0, 1] } else { [1, 0] };
                    for _ in 0..2 {
                        for group in order {
                            let StepResult::Row(row) = stmt.step().unwrap() else { panic!("expected group row") };
                            assert_eq!(row.get_i64(0), Some(group));
                            match (group, aggregate) {
                                (0, _) => {
                                    assert_eq!(row.get_i64(1), Some(7));
                                    assert_eq!(row.get_str(2), Some("last"));
                                    assert!(matches!(row.values()[3], Value::Null));
                                }
                                (_, "min") => {
                                    assert_eq!(row.get_i64(1), Some(2));
                                    assert!(matches!(row.values()[3], Value::Real(v) if v.to_bits() == (-4.0f64).to_bits()));
                                }
                                _ => {
                                    assert_eq!(row.get_i64(1), Some(3));
                                    assert!(matches!(row.values()[3], Value::Integer(5)));
                                }
                            }
                        }
                        assert!(matches!(stmt.step().unwrap(), StepResult::Done));
                        stmt.reset().unwrap();
                    }
                    stmt.finalize().unwrap();
                }
            }
        }
        assert!(db.query("SELECT grp,id,min(v) FROM fact WHERE grp=7 GROUP BY grp ORDER BY grp", &[]).unwrap().rows.is_empty());
        assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
    }
}

#[test]
fn group65_packed_calendar_clock_accepts_sqlite_precision() {
    use sqliters::{Connection, Value};

    let db = Connection::open_in_memory().unwrap();
    for (modifier, expected) in [
        ("+0001-02-03 01:02", Value::Text("2001-03-04 01:02:00".into())),
        ("+0001-02-03 01:02:03", Value::Text("2001-03-04 01:02:03".into())),
        ("+0001-02-03 01:02:03.5", Value::Text("2001-03-04 01:02:03".into())),
        ("-0001-02-03 01:02", Value::Text("1998-10-28 22:58:00".into())),
        ("+0001-02-03 01:02:", Value::Null),
        ("+0001-02-03 01:02:03.", Value::Null),
    ] {
        let result = db
            .query("SELECT datetime('2000-01-01', ?1)", &[Value::Text(modifier.into())])
            .unwrap();
        assert_eq!(result.rows[0].values(), [expected], "{modifier}");
    }
    db.try_close().unwrap();
}

#[test]
fn group65_stock_minmax_group_uses_descending_index_input_order() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA encoding='{encoding}'; PRAGMA foreign_keys=ON;
             CREATE TABLE parent(id INTEGER PRIMARY KEY); INSERT INTO parent VALUES(0),(1);
             CREATE TABLE fact(id INTEGER PRIMARY KEY,grp INTEGER REFERENCES parent(id),v,note TEXT);
             INSERT INTO fact VALUES(1,0,NULL,'first'),(2,1,-4.0,'real-min'),(3,1,5,'int-max'),
                                    (4,0,NULL,'middle'),(5,1,-4,'int-min'),(6,1,5.0,'real-max'),
                                    (7,0,NULL,'last');
             CREATE INDEX fact_group_desc ON fact(grp DESC);"
        )).unwrap();
        for legacy in [false, true] {
            for ascending in [false, true] {
                let direction = if ascending { "ASC" } else { "DESC" };
                let groups = if ascending { [0, 1] } else { [1, 0] };
                for aggregate in ["min", "max"] {
                    let sql = format!("SELECT grp,id,note,{aggregate}(v) FROM fact GROUP BY grp ORDER BY grp {direction}");
                    let mut stmt = if legacy { db.prepare_v1(&sql) } else { db.prepare(&sql) }.unwrap();
                    for group in groups {
                        let StepResult::Row(row) = stmt.step().unwrap() else { panic!("expected group row") };
                        assert_eq!(row.get_i64(0), Some(group));
                        if group == 0 {
                            assert_eq!(row.get_i64(1), Some(if ascending { 1 } else { 7 }));
                            assert_eq!(row.get_str(2), Some(if ascending { "first" } else { "last" }));
                            assert!(matches!(row.values()[3], Value::Null));
                        } else {
                            let expected = match (aggregate, ascending) {
                                ("min", true) => (5, Value::Integer(-4)),
                                ("min", false) => (2, Value::Real(-4.0)),
                                ("max", true) => (6, Value::Real(5.0)),
                                _ => (3, Value::Integer(5)),
                            };
                            assert_eq!(row.get_i64(1), Some(expected.0));
                            assert!(match (&row.values()[3], expected.1) {
                                (Value::Integer(actual), Value::Integer(wanted)) => *actual == wanted,
                                (Value::Real(actual), Value::Real(wanted)) => actual.to_bits() == wanted.to_bits(),
                                _ => false,
                            });
                        }
                    }
                    assert!(matches!(stmt.step().unwrap(), StepResult::Done));
                    stmt.reset().unwrap();
                    stmt.finalize().unwrap();
                }
            }
        }
        assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
    }
}

#[test]
fn group65_packed_calendar_clock_follows_modifier_order() {
    use sqliters::{Connection, Value};

    let db = Connection::open_in_memory().unwrap();
    let result = db
        .query(
            "SELECT datetime('2000-01-01','subsec','+0001-02-03 01:02:03.500'),
                    datetime('2000-01-31','+0001-01-00 01:02:03.500','floor'),
                    datetime('2000-01-01','+1 day','+0001-02-03 01:02:03.500')",
            &[],
        )
        .unwrap();
    assert_eq!(
        result.rows[0].values(),
        [
            Value::Text("2001-03-04 01:02:03.500".into()),
            Value::Text("2001-02-28 01:02:03".into()),
            Value::Text("2001-03-05 01:02:03".into()),
        ]
    );
    db.try_close().unwrap();
}

#[test]
fn group65_packed_calendar_clock_uses_sqlite_timezone_and_whitespace() {
    use sqliters::{Connection, Value};

    let db = Connection::open_in_memory().unwrap();
    let result = db
        .query(
            "SELECT datetime('2000-01-01','+0001-02-03'||char(9)||'01:02:03.125'),
                    datetime('2000-01-01','+0001-02-03 01:02:03.125+05:30'),
                    datetime('2000-01-01','+0001-02-03 24:00'),
                    datetime('2000-01-01','+0001-02-03 +01:02')",
            &[],
        )
        .unwrap();
    assert_eq!(
        result.rows[0].values(),
        [
            Value::Text("2001-03-04 01:02:03".into()),
            Value::Text("2001-03-04 19:32:03".into()),
            Value::Text("2001-03-04 00:00:00".into()),
            Value::Null,
        ]
    );
    db.try_close().unwrap();
}

#[test]
fn group65_stock_minmax_group_uses_ascending_index_input_order() {
    let cases = [
        ("min", "ASC", 7, 2, Value::Real(-4.0)),
        ("max", "ASC", 7, 3, Value::Integer(5)),
        ("min", "DESC", 1, 5, Value::Integer(-4)),
        ("max", "DESC", 1, 6, Value::Real(5.0)),
    ];
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA encoding='{encoding}'; PRAGMA foreign_keys=ON;
             CREATE TABLE parent(id INTEGER PRIMARY KEY); INSERT INTO parent VALUES(0),(1);
             CREATE TABLE fact(id INTEGER PRIMARY KEY,grp INTEGER REFERENCES parent(id),v,note TEXT);
             INSERT INTO fact VALUES(1,0,NULL,'first'),(2,1,-4.0,'real-min'),(3,1,5,'int-max'),
                                    (4,0,NULL,'middle'),(5,1,-4,'int-min'),(6,1,5.0,'real-max'),
                                    (7,0,NULL,'last');
             CREATE INDEX fact_group_asc ON fact(grp ASC);"
        )).unwrap();
        for legacy in [false, true] {
            for (function, direction, null_id, extreme_id, extreme) in &cases {
                let sql = format!("SELECT grp,id,note,{function}(v) FROM fact GROUP BY grp ORDER BY grp {direction}");
                let mut stmt = if legacy { db.prepare_v1(&sql) } else { db.prepare(&sql) }.unwrap();
                let groups = if *direction == "ASC" { [0, 1] } else { [1, 0] };
                for group in groups {
                    let StepResult::Row(row) = stmt.step().unwrap() else { panic!("expected group row") };
                    assert_eq!(row.get_i64(0), Some(group));
                    if group == 0 {
                        assert_eq!(row.get_i64(1), Some(*null_id));
                        assert!(matches!(row.values()[3], Value::Null));
                    } else {
                        assert_eq!(row.get_i64(1), Some(*extreme_id));
                        assert!(match (&row.values()[3], extreme) {
                            (Value::Integer(actual), Value::Integer(wanted)) => actual == wanted,
                            (Value::Real(actual), Value::Real(wanted)) => actual.to_bits() == wanted.to_bits(),
                            _ => false,
                        });
                    }
                }
                assert!(matches!(stmt.step().unwrap(), StepResult::Done));
                stmt.reset().unwrap();
                stmt.finalize().unwrap();
            }
        }
        assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
    }
}

#[test]
fn group65_packed_calendar_accepts_five_digit_years_and_signed_dates() {
    use sqliters::{Connection, Value};

    let db = Connection::open_in_memory().unwrap();
    let result = db
        .query(
            "SELECT datetime('2000-01-01','+00001-01-00 01:02:03.125'),
                    datetime('-2000-02-28','+10000-01-00'),
                    datetime('6000-02-28','-10000-01-00'),
                    datetime('2000-01-01','+000001-01-00')",
            &[],
        )
        .unwrap();
    assert_eq!(
        result.rows[0].values(),
        [
            Value::Text("2001-02-01 01:02:03".into()),
            Value::Text("8000-03-28 00:00:00".into()),
            Value::Text("-4000-01-28 00:00:00".into()),
            Value::Null,
        ]
    );
    db.try_close().unwrap();
}

#[test]
fn group65_packed_calendar_modifier_chain_accepts_julian_numbers() {
    use sqliters::{Connection, Value};

    let db = Connection::open_in_memory().unwrap();
    let result = db
        .query(
            "SELECT datetime(2451544.5,'+0001-01-03 01:02:03.125','subsec'),
                    datetime(2451545,'subsec','+0001-01-03 01:02:03.125'),
                    datetime('2451544.5','+0001-01-03 01:02:03','+1 day'),
                    datetime('2451544.5','+0001-01-03 25:00','subsec')",
            &[],
        )
        .unwrap();
    assert_eq!(
        result.rows[0].values(),
        [
            Value::Text("2001-02-04 01:02:03.125".into()),
            Value::Text("2001-02-04 13:02:03.125".into()),
            Value::Text("2001-02-05 01:02:03".into()),
            Value::Null,
        ]
    );
}

#[test]
fn group64_main_literal_prefix_ascending_sorter_preserves_held_callbacks() {
    assert_main_literal_concat_sorter_preserves_held_callbacks(false, None, true);
}

#[test]
fn group64_main_literal_prefix_descending_sorter_preserves_held_callbacks() {
    assert_main_literal_concat_sorter_preserves_held_callbacks(true, None, true);
}

#[test]
fn group64_main_literal_prefix_asc_nulls_last_sorter_preserves_held_callbacks() {
    assert_main_literal_concat_sorter_preserves_held_callbacks(false, Some(true), true);
}

#[test]
fn group64_main_literal_prefix_desc_nulls_first_sorter_preserves_held_callbacks() {
    assert_main_literal_concat_sorter_preserves_held_callbacks(true, Some(false), true);
}

#[test]
fn group64_main_literal_prefix_asc_nulls_first_sorter_preserves_held_callbacks() {
    assert_main_literal_concat_sorter_preserves_held_callbacks(false, Some(false), true);
}

#[test]
fn group64_main_literal_prefix_desc_nulls_last_sorter_preserves_held_callbacks() {
    assert_main_literal_concat_sorter_preserves_held_callbacks(true, Some(true), true);
}

#[test]
fn group64_main_literal_suffix_ascending_sorter_preserves_held_callbacks() {
    assert_main_literal_concat_sorter_preserves_held_callbacks(false, None, false);
}

#[test]
fn group64_main_literal_suffix_descending_sorter_preserves_held_callbacks() {
    assert_main_literal_concat_sorter_preserves_held_callbacks(true, None, false);
}

#[test]
fn group64_main_literal_suffix_asc_nulls_last_sorter_preserves_held_callbacks() {
    assert_main_literal_concat_sorter_preserves_held_callbacks(false, Some(true), false);
}

#[test]
fn group64_main_literal_suffix_desc_nulls_first_sorter_preserves_held_callbacks() {
    assert_main_literal_concat_sorter_preserves_held_callbacks(true, Some(false), false);
}

#[test]
fn group64_main_literal_suffix_asc_nulls_first_sorter_preserves_held_callbacks() {
    assert_main_literal_concat_sorter_preserves_held_callbacks(false, Some(false), false);
}

#[test]
fn group64_main_literal_suffix_desc_nulls_last_sorter_preserves_held_callbacks() {
    assert_main_literal_concat_sorter_preserves_held_callbacks(true, Some(true), false);
}

fn assert_main_literal_concat_sorter_preserves_held_callbacks(
    descending: bool, nulls_last: Option<bool>, literal_on_left: bool,
) {
    use sqliters::vdbe::opcodes::{OP_Next, OP_OpenRead, OP_Rewind, OP_SorterOpen};
    use sqliters::vdbe::vdbeaux::{KEYINFO_ORDER_BIGNULL, KEYINFO_ORDER_DESC, P4};
    use std::sync::Mutex;

    let direction = if descending { "DESC" } else { "ASC" };
    let nulls = match nulls_last {
        None => "",
        Some(false) => " NULLS FIRST",
        Some(true) => " NULLS LAST",
    };
    let nulls_last = nulls_last.unwrap_or(descending);
    let desc_flag = if descending { KEYINFO_ORDER_DESC } else { 0 };
    let null_flag = if nulls_last != descending { KEYINFO_ORDER_BIGNULL } else { 0 };
    let (nonnull, expected_pairs): (_, &[(&str, &str)]) = if descending {
        (["one", "three", "two"], &[("two", "three"), ("one", "three")])
    } else {
        (["two", "three", "one"], &[("two", "three"), ("one", "two"), ("one", "three")])
    };
    let project = |value: &str| if literal_on_left { format!("!{value}") } else { format!("{value}!") };
    let [first, second, third] = nonnull.map(|value| Some(project(value)));
    let expected_pairs: Vec<_> = expected_pairs.iter().map(|(l, r)| (project(l), project(r))).collect();
    let rows = if nulls_last {
        [first, second, third, None]
    } else {
        [None, first, second, third]
    };
    let expression = if literal_on_left { "'!' || x" } else { "x || '!'" };
    let sql = format!(
        r#"SELECT ({expression}) COLLATE "reverse sort" AS shifted
           FROM main.same_name ORDER BY shifted {direction}{nulls}"#
    );
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        let pairs = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let observed = Arc::clone(&pairs);
        db.register_collation("reverse sort", move |left, right| {
            observed.lock().unwrap().push((left.to_owned(), right.to_owned()));
            right.cmp(left)
        }).unwrap();
        db.execute_batch(&format!(
            r#"PRAGMA encoding='{encoding}';
               CREATE TABLE same_name(x COLLATE "reverse sort", label TEXT);
               INSERT INTO main.same_name VALUES('one','d'), (NULL,'c'), ('two','a'), ('three','b');
               CREATE TEMP TABLE same_name(x COLLATE "reverse sort", label TEXT);
               INSERT INTO temp.same_name VALUES('temp-only','x');"#
        )).unwrap();

        let mut stmt = db.prepare(&sql).unwrap();
        for (change, expect_sorter) in [
            (None, true),
            (Some("CREATE INDEX main.label_ix ON same_name(label)"), false),
            (Some("DROP INDEX main.label_ix"), true),
            (Some("PRAGMA temp_store=MEMORY"), false),
            (Some("PRAGMA temp_store=DEFAULT"), true),
        ] {
            if let Some(change) = change {
                db.execute_batch(change).unwrap();
            }
            pairs.lock().unwrap().clear();
            let mut actual = Vec::new();
            while let StepResult::Row(row) = stmt.step().unwrap() {
                actual.push(row.get_str(0).map(str::to_owned));
            }
            assert_eq!(actual, rows);
            assert_eq!(stmt.machine_stmt_status(2, true), u32::from(expect_sorter));
            assert_eq!(stmt.machine_stmt_status(1, true), if expect_sorter { 3 } else { 0 });
            if change.is_none() {
                let program = stmt.c_program_for_testing().unwrap();
                assert_eq!(program.btree_mask, 1 << DatabaseId::MAIN.index());
                let read = program.a_op.iter().find(|op| op.opcode == OP_OpenRead).unwrap();
                assert_eq!(read.p3, DatabaseId::MAIN.index() as i32);
                assert!(matches!(read.p4, P4::Int32(1)));
                for opcode in [OP_Rewind, OP_Next] {
                    assert!(program.a_op.iter().any(|op| op.opcode == opcode && op.p1 == read.p1));
                }
                let sorter = program.a_op.iter().find(|op| op.opcode == OP_SorterOpen).unwrap();
                let P4::KeyInfo(key) = &sorter.p4 else { panic!("expected sorter key") };
                assert_eq!(key.a_sort_flags[0] & (KEYINFO_ORDER_DESC | KEYINFO_ORDER_BIGNULL), desc_flag | null_flag);
            }
            if expect_sorter {
                assert_eq!(*pairs.lock().unwrap(), expected_pairs);
            }
            stmt.reset().unwrap();
        }
        stmt.finalize().unwrap();

        let observed = Arc::clone(&pairs);
        db.register_fallible_collation("reverse sort", move |left, right| {
            observed.lock().unwrap().push((left.to_owned(), right.to_owned()));
            Err(SqliteError::new(ErrorCode::Error, "collation stopped"))
        }).unwrap();
        pairs.lock().unwrap().clear();
        let mut failed = db.prepare(&sql).unwrap();
        assert!(failed.c_program_for_testing().is_some());
        let error = failed.step().unwrap_err();
        assert_eq!(error.code, ErrorCode::Error);
        assert_eq!(error.message, "collation stopped");
        assert_eq!(*pairs.lock().unwrap(), [expected_pairs[0].clone()]);
    }
}

#[test]
fn group65_stock_minmax_group_uses_covering_index_record_order() {
    let cases = [
        ("min", "ASC", 4, 5, Value::Integer(-4)),
        ("max", "ASC", 4, 3, Value::Integer(5)),
        ("min", "DESC", 1, 2, Value::Real(-4.0)),
        ("max", "DESC", 1, 6, Value::Real(5.0)),
    ];
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA encoding='{encoding}'; PRAGMA foreign_keys=ON;
             CREATE TABLE parent(id INTEGER PRIMARY KEY); INSERT INTO parent VALUES(0),(1);
             CREATE TABLE fact(id INTEGER PRIMARY KEY,grp INTEGER REFERENCES parent(id),v,note TEXT);
             INSERT INTO fact VALUES(1,0,NULL,'first'),(2,1,-4.0,'real-min'),(3,1,5,'int-max'),
                                    (4,0,NULL,'middle'),(5,1,-4,'int-min'),(6,1,5.0,'real-max'),
                                    (7,0,NULL,'last');
             CREATE INDEX fact_group_cover ON fact(grp ASC,v ASC,note ASC);"
        )).unwrap();
        for legacy in [false, true] {
            for (function, direction, null_id, extreme_id, extreme) in &cases {
                let sql = format!("SELECT grp,id,note,{function}(v) FROM fact GROUP BY grp ORDER BY grp {direction}");
                let mut stmt = if legacy { db.prepare_v1(&sql) } else { db.prepare(&sql) }.unwrap();
                let groups = if *direction == "ASC" { [0, 1] } else { [1, 0] };
                for group in groups {
                    let StepResult::Row(row) = stmt.step().unwrap() else { panic!("expected group row") };
                    assert_eq!(row.get_i64(0), Some(group));
                    if group == 0 {
                        assert_eq!(row.get_i64(1), Some(*null_id));
                        assert!(matches!(row.values()[3], Value::Null));
                    } else {
                        assert_eq!(row.get_i64(1), Some(*extreme_id));
                        assert!(match (&row.values()[3], extreme) {
                            (Value::Integer(actual), Value::Integer(wanted)) => actual == wanted,
                            (Value::Real(actual), Value::Real(wanted)) => actual.to_bits() == wanted.to_bits(),
                            _ => false,
                        });
                    }
                }
                assert!(matches!(stmt.step().unwrap(), StepResult::Done));
                stmt.reset().unwrap();
                stmt.finalize().unwrap();
            }
        }
        assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
    }
}

#[test]
fn group65_packed_calendar_uses_retained_day_until_normalized() {
    use sqliters::{Connection, Value};

    let db = Connection::open_in_memory().unwrap();
    let result = db
        .query(
            "SELECT datetime('2023-02-29','+0001-00-00 01:02:03.125','subsec'),
                    datetime('-0001-02-31 03:15:20.125','+0001-00-00 01:02:03.125','floor','subsec'),
                    datetime('2023-02-31 12:15:20+02:00','+0001-00-00 01:02:03.125','subsec'),
                    datetime('2023-02-29','+0 days','+0001-00-00 01:02:03.125','subsec')",
            &[],
        )
        .unwrap();
    assert_eq!(
        result.rows[0].values(),
        [
            Value::Text("2024-02-29 01:02:03.125".into()),
            Value::Text("0000-02-29 04:17:23.250".into()),
            Value::Text("2024-03-03 11:17:23.125".into()),
            Value::Text("2024-03-01 01:02:03.125".into()),
        ]
    );
}

#[test]
fn group65_stock_minmax_group_uses_descending_argument_index_slot() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA encoding='{encoding}'; PRAGMA foreign_keys=ON;
             CREATE TABLE parent(id INTEGER PRIMARY KEY); INSERT INTO parent VALUES(0),(1);
             CREATE TABLE fact(id INTEGER PRIMARY KEY,grp INTEGER REFERENCES parent(id),v,note TEXT);
             INSERT INTO fact VALUES(1,0,NULL,'first'),(2,1,-4.0,'real-min'),(3,1,5,'int-max'),
                                    (4,0,NULL,'middle'),(5,1,-4,'int-min'),(6,1,5.0,'real-max'),
                                    (7,0,NULL,'last');
             CREATE INDEX fact_group_cover ON fact(grp ASC,v DESC,note ASC);"
        )).unwrap();
        let cases = [("min", "ASC", 4, 5, -4), ("max", "ASC", 4, 3, 5),
                     ("min", "DESC", 1, 2, -4), ("max", "DESC", 1, 6, 5)];
        for (function, direction, null_id, extreme_id, number) in cases {
            let sql = format!("SELECT grp,id,note,{function}(v) FROM fact GROUP BY grp ORDER BY grp {direction}");
            let ascending = direction == "ASC";
            for legacy in [false, true] {
                let mut stmt = if legacy { db.prepare_v1(&sql) } else { db.prepare(&sql) }.unwrap();
                let groups = if ascending { [0, 1] } else { [1, 0] };
                for _ in 0..2 {
                    for group in groups {
                        let StepResult::Row(row) = stmt.step().unwrap() else { panic!("expected group row") };
                        assert_eq!(row.get_i64(0), Some(group));
                        assert_eq!(row.get_i64(1), Some(if group == 0 { null_id } else { extreme_id }));
                        match &row.values()[3] {
                            Value::Null if group == 0 => {}
                            Value::Integer(value) if group == 1 && ascending => assert_eq!(*value, number),
                            Value::Real(value) if group == 1 && !ascending => assert_eq!(value.to_bits(), (number as f64).to_bits()),
                            value => panic!("unexpected {function}({direction}) for group {group}: {value:?}"),
                        }
                    }
                    assert!(matches!(stmt.step().unwrap(), StepResult::Done));
                    stmt.reset().unwrap();
                }
                stmt.finalize().unwrap();
            }
        }
        assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
    }
}

#[test]
fn group65_packed_calendar_accepts_hour_24_inputs() {
    use sqliters::{Connection, Value};

    let db = Connection::open_in_memory().unwrap();
    let result = db
        .query(
            "SELECT datetime('24:00+02:00','+0001-00-00 01:02:03.125','subsec'),
                    datetime('-0001-12-31 24:00','+0001-00-00 01:02:03.125','subsec'),
                    datetime('-4713-11-24 24:00','+0000-00-01','subsec'),
                    datetime('24:00','+0001-00-00 25:00','subsec')",
            &[],
        )
        .unwrap();
    assert_eq!(
        result.rows[0].values(),
        [
            Value::Text("2001-01-01 23:02:03.125".into()),
            Value::Text("-0001-01-01 01:02:03.125".into()),
            Value::Text("-4713-11-26 00:00:00.000".into()),
            Value::Null,
        ]
    );
}

#[test]
fn group65_stock_minmax_group_preserves_noncovering_composite_index_order() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA encoding='{encoding}'; PRAGMA foreign_keys=ON;
             CREATE TABLE parent(id INTEGER PRIMARY KEY); INSERT INTO parent VALUES(0),(1);
             CREATE TABLE fact(id INTEGER PRIMARY KEY,grp INTEGER REFERENCES parent(id),b,n COLLATE NOCASE,note TEXT);
             INSERT INTO fact VALUES(1,0,NULL,NULL,'first'),(2,1,-4.0,-4.0,'real-min'),(3,1,5,5,'int-max'),
                                    (4,0,NULL,NULL,'middle'),(5,1,-4,-4,'int-min'),(6,1,5.0,5.0,'real-max'),
                                    (7,0,NULL,NULL,'last');
             CREATE INDEX fact_group_pair ON fact(grp ASC,b ASC);"
        )).unwrap();
        let cases = [("min", "ASC", 7, 2, -4, true), ("max", "ASC", 7, 3, 5, false),
                     ("min", "DESC", 1, 5, -4, false), ("max", "DESC", 1, 6, 5, true)];
        for (function, direction, null_id, extreme_id, number, real) in cases {
            for argument in ["b", "n"] {
                let sql = format!("SELECT grp,id,note,{function}({argument}) FROM fact GROUP BY grp ORDER BY grp {direction}");
                for legacy in [false, true] {
                    let mut stmt = if legacy { db.prepare_v1(&sql) } else { db.prepare(&sql) }.unwrap();
                    let groups = if direction == "ASC" { [0, 1] } else { [1, 0] };
                    for _ in 0..2 {
                        for group in groups {
                            let StepResult::Row(row) = stmt.step().unwrap() else { panic!("expected group row") };
                            assert_eq!(row.get_i64(0), Some(group));
                            assert_eq!(row.get_i64(1), Some(if group == 0 { null_id } else { extreme_id }));
                            match &row.values()[3] {
                                Value::Null if group == 0 => {}
                                Value::Integer(value) if group == 1 && !real => assert_eq!(*value, number),
                                Value::Real(value) if group == 1 && real => assert_eq!(value.to_bits(), (number as f64).to_bits()),
                                value => panic!("unexpected {function}({argument}) for group {group}: {value:?}"),
                            }
                        }
                        assert!(matches!(stmt.step().unwrap(), StepResult::Done));
                        stmt.reset().unwrap();
                    }
                    stmt.finalize().unwrap();
                }
            }
        }
        assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
    }
}

#[test]
fn group65_packed_calendar_shifts_retained_year_limit_clock() {
    use sqliters::{Connection, Value};

    let db = Connection::open_in_memory().unwrap();
    let result = db
        .query(
            "SELECT datetime('9999-12-31 24:00','-0000-01-00 01:02:03.125'),
                    datetime('9999-12-31 24:00+00:00','-0001-00-00','subsec'),
                    datetime('9999-12-31 24:00','start of month','-0000-01-00 03:00','subsec'),
                    datetime('9999-12-31 24:00+01:00','-0001-00-00','subsec'),
                    datetime('9999-12-31 24:00','+0 days','-0000-01-00 03:00','subsec')",
            &[],
        )
        .unwrap();
    assert_eq!(
        result.rows[0].values(),
        [
            Value::Text("9999-11-30 22:57:56".into()),
            Value::Text("9999-01-01 00:00:00.000".into()),
            Value::Text("9999-11-30 21:00:00.000".into()),
            Value::Null,
            Value::Null,
        ]
    );
}

#[test]
fn group65_stock_minmax_group_preserves_noncovering_descending_argument_order() {
    let cases = [
        ("b", "min", "ASC", 7, 2, -4, true),
        ("b", "max", "ASC", 7, 3, 5, false),
        ("b", "min", "DESC", 1, 5, -4, false),
        ("b", "max", "DESC", 1, 6, 5, true),
        ("n", "min", "ASC", 7, 3, -4, false),
        ("n", "max", "ASC", 7, 6, 5, true),
        ("n", "min", "DESC", 1, 2, -4, true),
        ("n", "max", "DESC", 1, 5, 5, false),
    ];
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA encoding='{encoding}'; PRAGMA foreign_keys=ON;
             CREATE TABLE parent(id INTEGER PRIMARY KEY); INSERT INTO parent VALUES(0),(1);
             CREATE TABLE fact(id INTEGER PRIMARY KEY,grp INTEGER REFERENCES parent(id),b,n COLLATE NOCASE,note TEXT);
             INSERT INTO fact VALUES(1,0,NULL,NULL,'first'),(2,1,-4.0,-4.0,'real-min'),(3,1,5,-4,'int-max'),
                                    (4,0,NULL,NULL,'middle'),(5,1,-4,5,'int-min'),(6,1,5.0,5.0,'real-max'),
                                    (7,0,NULL,NULL,'last');
             CREATE INDEX fact_group_pair ON fact(grp ASC,b DESC);"
        )).unwrap();
        for (argument, function, direction, null_id, extreme_id, number, real) in cases {
            let sql = format!("SELECT grp,id,note,{function}({argument}) FROM fact GROUP BY grp ORDER BY grp {direction}");
            let groups = if direction == "ASC" { [0, 1] } else { [1, 0] };
            for legacy in [false, true] {
                let mut stmt = if legacy { db.prepare_v1(&sql) } else { db.prepare(&sql) }.unwrap();
                for _ in 0..2 {
                    for group in groups {
                        let StepResult::Row(row) = stmt.step().unwrap() else { panic!("expected group row") };
                        assert_eq!(row.get_i64(0), Some(group));
                        assert_eq!(row.get_i64(1), Some(if group == 0 { null_id } else { extreme_id }));
                        match &row.values()[3] {
                            Value::Null if group == 0 => {}
                            Value::Integer(value) if group == 1 && !real => assert_eq!(*value, number),
                            Value::Real(value) if group == 1 && real => assert_eq!(value.to_bits(), (number as f64).to_bits()),
                            value => panic!("unexpected {function}({argument}) for group {group}: {value:?}"),
                        }
                    }
                    assert!(matches!(stmt.step().unwrap(), StepResult::Done));
                    stmt.reset().unwrap();
                }
                stmt.finalize().unwrap();
            }
        }
        assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
    }
}

#[test]
fn group65_packed_calendar_retains_text_date_with_auto() {
    use sqliters::{Connection, Value};

    let db = Connection::open_in_memory().unwrap();
    let result = db
        .query(
            "SELECT datetime('-0001-02-31 03:15:20.125','auto','+0001-00-00','floor'),
                    datetime('-0001-02-31 03:15:20+02:00','auto','-0000-01-00 01:02:03.125','subsec'),
                    datetime('9999-12-31 24:00','auto','-0000-01-00 01:02:03.125','subsec'),
                    datetime('9999-12-31 24:00','-0000-01-00 01:02:03.125','auto','subsec')",
            &[],
        )
        .unwrap();
    assert_eq!(
        result.rows[0].values(),
        [
            Value::Text("0000-02-29 03:15:20".into()),
            Value::Text("-0001-02-03 00:13:16.875".into()),
            Value::Text("9999-11-30 22:57:56.875".into()),
            Value::Null,
        ]
    );
}

#[test]
fn group65_stock_minmax_group_reverses_noncovering_descending_group_key() {
    let cases = [
        ("b", "min", "ASC", 1, 5, -4, false),
        ("b", "max", "ASC", 1, 6, 5, true),
        ("b", "min", "DESC", 7, 2, -4, true),
        ("b", "max", "DESC", 7, 3, 5, false),
        ("n", "min", "ASC", 1, 3, -4, false),
        ("n", "max", "ASC", 1, 6, 5, true),
        ("n", "min", "DESC", 7, 2, -4, true),
        ("n", "max", "DESC", 7, 5, 5, false),
    ];
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA encoding='{encoding}'; PRAGMA foreign_keys=ON;
             CREATE TABLE parent(id INTEGER PRIMARY KEY); INSERT INTO parent VALUES(0),(1);
             CREATE TABLE fact(id INTEGER PRIMARY KEY,grp INTEGER REFERENCES parent(id),b,n COLLATE NOCASE,note TEXT);
             INSERT INTO fact VALUES(1,0,NULL,NULL,'first'),(2,1,-4.0,-4.0,'real-min'),(3,1,5,-4,'int-max'),
                                    (4,0,NULL,NULL,'middle'),(5,1,-4,5,'int-min'),(6,1,5.0,5.0,'real-max'),
                                    (7,0,NULL,NULL,'last');
             CREATE INDEX fact_group_pair ON fact(grp DESC,b ASC);"
        )).unwrap();
        for (argument, function, direction, null_id, extreme_id, number, real) in cases {
            let sql = format!("SELECT grp,id,note,{function}({argument}) FROM fact GROUP BY grp ORDER BY grp {direction}");
            let groups = if direction == "ASC" { [0, 1] } else { [1, 0] };
            for legacy in [false, true] {
                let mut stmt = if legacy { db.prepare_v1(&sql) } else { db.prepare(&sql) }.unwrap();
                for _ in 0..2 {
                    for group in groups {
                        let StepResult::Row(row) = stmt.step().unwrap() else { panic!("expected group row") };
                        assert_eq!(row.get_i64(0), Some(group));
                        assert_eq!(row.get_i64(1), Some(if group == 0 { null_id } else { extreme_id }));
                        match &row.values()[3] {
                            Value::Null if group == 0 => {}
                            Value::Integer(value) if group == 1 && !real => assert_eq!(*value, number),
                            Value::Real(value) if group == 1 && real => assert_eq!(value.to_bits(), (number as f64).to_bits()),
                            value => panic!("unexpected {function}({argument}) for group {group}: {value:?}"),
                        }
                    }
                    assert!(matches!(stmt.step().unwrap(), StepResult::Done));
                    stmt.reset().unwrap();
                }
                stmt.finalize().unwrap();
            }
        }
        assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
    }
}

#[test]
fn group65_date_and_datetime_retain_overflow_with_precision_flags() {
    use sqliters::{Connection, Value};

    let db = Connection::open_in_memory().unwrap();
    let result = db
        .query(
            "SELECT date('2023-02-29'), date('2023-02-29','subsec'),
                    datetime('2023-02-31 13:14:15.123Z','auto','subsec'),
                    datetime('-0001-02-31 03:15:20.125','subsec'),
                    datetime('-0001-02-31 03:15:20+02:00','subsec')",
            &[],
        )
        .unwrap();
    assert_eq!(
        result.rows[0].values(),
        [
            Value::Text("2023-03-01".into()),
            Value::Text("2023-02-29".into()),
            Value::Text("2023-02-31 13:14:15.123".into()),
            Value::Text("-0001-02-31 03:15:20.125".into()),
            Value::Text("-0001-03-03 01:15:20.000".into()),
        ]
    );
}

#[test]
fn group65_date_rollover_uses_original_month_overflow_in_sqlite() {
    use sqliters::{Connection, Value};

    let db = Connection::open_in_memory().unwrap();
    let result = db
        .query(
            "SELECT datetime('2023-02-31 13:14:15.123+02:00','floor','subsec'),
                    datetime('2023-02-31 13:14:15.123+02:00','subsec','ceiling'),
                    date('-0001-02-31','floor','subsec'),
                    datetime('2024-02-30 24:00','floor','subsec')",
            &[],
        )
        .unwrap();
    assert_eq!(
        result.rows[0].values(),
        [
            Value::Text("2023-02-28 11:14:15.123".into()),
            Value::Text("2023-03-03 11:14:15.123".into()),
            Value::Text("-0001-02-28".into()),
            Value::Text("2024-03-02 00:00:00.000".into()),
        ]
    );
}

#[test]
fn group65_stock_minmax_group_preserves_noncovering_two_descending_keys() {
    let cases = [
        ("b", "min", "ASC", 1, 5, -4, false),
        ("b", "max", "ASC", 1, 6, 5, true),
        ("b", "min", "DESC", 7, 2, -4, true),
        ("b", "max", "DESC", 7, 3, 5, false),
        ("n", "min", "ASC", 1, 2, -4, true),
        ("n", "max", "ASC", 1, 5, 5, false),
        ("n", "min", "DESC", 7, 3, -4, false),
        ("n", "max", "DESC", 7, 6, 5, true),
    ];
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA encoding='{encoding}'; PRAGMA foreign_keys=ON;
             CREATE TABLE parent(id INTEGER PRIMARY KEY); INSERT INTO parent VALUES(0),(1);
             CREATE TABLE fact(id INTEGER PRIMARY KEY,grp INTEGER REFERENCES parent(id),b,n COLLATE NOCASE,note TEXT);
             INSERT INTO fact VALUES(1,0,NULL,NULL,'first'),(2,1,-4.0,-4.0,'real-min'),(3,1,5,-4,'int-max'),
                                    (4,0,NULL,NULL,'middle'),(5,1,-4,5,'int-min'),(6,1,5.0,5.0,'real-max'),
                                    (7,0,NULL,NULL,'last');
             CREATE INDEX fact_group_pair ON fact(grp DESC,b DESC);"
        )).unwrap();
        for (argument, function, direction, null_id, extreme_id, number, real) in cases {
            let sql = format!("SELECT grp,id,note,{function}({argument}) FROM fact GROUP BY grp ORDER BY grp {direction}");
            let groups = if direction == "ASC" { [0, 1] } else { [1, 0] };
            for legacy in [false, true] {
                let mut stmt = if legacy { db.prepare_v1(&sql) } else { db.prepare(&sql) }.unwrap();
                for _ in 0..2 {
                    for group in groups {
                        let StepResult::Row(row) = stmt.step().unwrap() else { panic!("expected group row") };
                        assert_eq!(row.get_i64(0), Some(group));
                        assert_eq!(row.get_i64(1), Some(if group == 0 { null_id } else { extreme_id }));
                        match &row.values()[3] {
                            Value::Null if group == 0 => {}
                            Value::Integer(value) if group == 1 && !real => assert_eq!(*value, number),
                            Value::Real(value) if group == 1 && real => assert_eq!(value.to_bits(), (number as f64).to_bits()),
                            value => panic!("unexpected {function}({argument}) for group {group}: {value:?}"),
                        }
                    }
                    assert!(matches!(stmt.step().unwrap(), StepResult::Done));
                    stmt.reset().unwrap();
                }
                stmt.finalize().unwrap();
            }
        }
        assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
    }
}

#[test]
fn group65_start_of_month_preserves_unmaterialized_calendar_in_sqlite() {
    use sqliters::{Connection, Value};

    let db = Connection::open_in_memory().unwrap();
    let result = db
        .query(
            "SELECT date('2023-02-29','start of month','subsec'),
                    datetime('2023-02-31 13:14:15.123+02:00','start of month','subsec'),
                    datetime('-0001-02-31','+0 days','subsec'),
                    datetime('-0001-02-31','start of year','subsec')",
            &[],
        )
        .unwrap();
    assert_eq!(
        result.rows[0].values(),
        [
            Value::Text("2023-02-01".into()),
            Value::Text("2023-03-01 00:00:00.000".into()),
            Value::Text("-0001-03-03 00:00:00.000".into()),
            Value::Text("-0001-01-01 00:00:00.000".into()),
        ]
    );
}

#[test]
fn group65_strftime_distinguishes_retained_calendar_from_julian_day() {
    use sqliters::{Connection, Value};

    let db = Connection::open_in_memory().unwrap();
    let result = db
        .query(
            "SELECT strftime('%F %j %U %W','2023-02-29','subsec'),
                    strftime('%F %j %U %W','2023-02-29','floor','subsec'),
                    strftime('%F %j %U %W','-0001-02-31','auto','subsec'),
                    strftime('%F %j %U %W','2023-02-31 13:14:15.123+02:00','subsec')",
            &[],
        )
        .unwrap();
    assert_eq!(
        result.rows[0].values(),
        [
            Value::Text("2023-02-29 060 09 09".into()),
            Value::Text("2023-02-28 059 09 09".into()),
            Value::Text("-001-02-31 062 09 09".into()),
            Value::Text("2023-03-03 062 09 09".into()),
        ]
    );
}

#[test]
fn group65_stock_minmax_group_preserves_filtered_heap_representative() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA encoding='{encoding}'; PRAGMA foreign_keys=ON;
             CREATE TABLE parent(id INTEGER PRIMARY KEY); INSERT INTO parent VALUES(0),(1),(5);
             CREATE TABLE fact(id INTEGER PRIMARY KEY,grp INTEGER REFERENCES parent(id),v,note TEXT);
             INSERT INTO fact VALUES(1,0,NULL,'first'),(2,1,-4.0,'real-min'),(3,1,5,'int-max'),
                                    (4,0,NULL,'middle'),(5,1,-4,'int-min'),(6,1,5.0,'real-max'),
                                    (7,0,NULL,'last'),(8,5,-100,'group-excluded'),
                                    (9,NULL,-100,'null-group-excluded');"
        )).unwrap();
        for (function, id) in [("min", 2), ("max", 3)] {
            for direction in ["ASC", "DESC"] {
                let sql = format!("SELECT grp,id,note,{function}(v) FROM fact WHERE grp<5 GROUP BY grp ORDER BY grp {direction}");
                let groups = if direction == "ASC" { [0, 1] } else { [1, 0] };
                for legacy in [false, true] {
                    let mut stmt = if legacy { db.prepare_v1(&sql) } else { db.prepare(&sql) }.unwrap();
                    for _ in 0..2 {
                        for group in groups {
                            let StepResult::Row(row) = stmt.step().unwrap() else { panic!("expected group row") };
                            assert_eq!(row.get_i64(0), Some(group));
                            assert_eq!(row.get_i64(1), Some(if group == 0 { 7 } else { id }));
                            match &row.values()[3] {
                                Value::Null if group == 0 => {}
                                Value::Real(value) if function == "min" && group == 1 => assert_eq!(value.to_bits(), (-4.0_f64).to_bits()),
                                Value::Integer(5) if function == "max" && group == 1 => {}
                                value => panic!("unexpected {function} value for group {group}: {value:?}"),
                            }
                        }
                        assert!(matches!(stmt.step().unwrap(), StepResult::Done));
                        stmt.reset().unwrap();
                    }
                    stmt.finalize().unwrap();
                }
            }
        }
        assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
    }
}

#[test]
fn group65_start_of_day_keeps_calendar_fields_before_julian_conversion() {
    use sqliters::{Connection, Value};

    let db = Connection::open_in_memory().unwrap();
    let result = db
        .query(
            "SELECT date('2023-02-29','start of day'),
                    datetime('-0001-02-31 03:15:20.125','start of day','subsec'),
                    datetime('2023-02-31 13:14:15.123+02:00','start of day','subsec'),
                    datetime('24:00','start of day'),
                    strftime('%F %j','2023-02-29','start of day')",
            &[],
        )
        .unwrap();
    assert_eq!(
        result.rows[0].values(),
        [
            Value::Text("2023-02-29".into()),
            Value::Text("-0001-02-31 00:00:00.000".into()),
            Value::Text("2023-03-03 00:00:00.000".into()),
            Value::Text("2000-01-01 00:00:00".into()),
            Value::Text("2023-02-29 060".into()),
        ]
    );
}

#[test]
fn group65_initial_auto_preserves_sqlite_calendar_normalization_order() {
    use sqliters::{Connection, Value};

    let db = Connection::open_in_memory().unwrap();
    let result = db
        .query(
            "SELECT datetime('2023-02-31 13:14:15.123','auto','floor','subsec'),
                    date('2024-04-31','auto','start of day','subsec'),
                    datetime('-0001-02-31 03:15:20+02:00','auto','subsec','ceiling'),
                    datetime(2451544.5,'auto','floor','subsec'),
                    datetime('2023-02-31','subsec','auto','floor')",
            &[],
        )
        .unwrap();
    assert_eq!(
        result.rows[0].values(),
        [
            Value::Text("2023-02-28 13:14:15.123".into()),
            Value::Text("2024-04-31".into()),
            Value::Text("-0001-03-03 01:15:20.000".into()),
            Value::Text("2000-01-01 00:00:00.000".into()),
            Value::Null,
        ]
    );
}

#[test]
fn group65_stock_minmax_group_preserves_covering_equality_prefix_order() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA encoding='{encoding}'; PRAGMA foreign_keys=ON;
             CREATE TABLE parent(id INTEGER PRIMARY KEY); INSERT INTO parent VALUES(0),(1);
             CREATE TABLE fact(id INTEGER PRIMARY KEY,grp INTEGER REFERENCES parent(id),b,memo TEXT);
             INSERT INTO fact VALUES(1,0,NULL,'first'),(2,1,-4.0,'real-min'),(3,1,5,'int-max'),
                                    (4,0,NULL,'middle'),(5,1,-4,'int-min'),(6,1,5.0,'real-max'),
                                    (7,0,NULL,'last');
             CREATE INDEX fact_group_cover ON fact(grp ASC,b ASC,memo ASC);"
        )).unwrap();
        for (function, selected_id, number) in [("min", 5, -4), ("max", 3, 5)] {
            for direction in ["ASC", "DESC"] {
                for parameter in ["?", "?1"] {
                    let sql = format!("SELECT grp,id,memo,{function}(b) FROM fact WHERE grp={parameter} GROUP BY grp ORDER BY grp {direction}");
                    for legacy in [false, true] {
                        let mut stmt = if legacy { db.prepare_v1(&sql) } else { db.prepare(&sql) }.unwrap();
                        assert!(matches!(stmt.step().unwrap(), StepResult::Done));
                        stmt.reset().unwrap();
                        for (key, group, id) in [
                            (Value::Integer(0), 0, 4),
                            (Value::Text("0".into()), 0, 4),
                            (Value::Integer(1), 1, selected_id),
                            (Value::Real(1.0), 1, selected_id),
                        ] {
                            stmt.bind(1, key).unwrap();
                            let StepResult::Row(row) = stmt.step().unwrap() else { panic!("expected group row") };
                            assert_eq!(row.get_i64(0), Some(group));
                            assert_eq!(row.get_i64(1), Some(id));
                            match &row.values()[3] {
                                Value::Null if group == 0 => {}
                                Value::Integer(value) if group == 1 => assert_eq!(*value, number),
                                value => panic!("unexpected {function} value for group {group}: {value:?}"),
                            }
                            assert!(matches!(stmt.step().unwrap(), StepResult::Done));
                            stmt.reset().unwrap();
                        }
                        stmt.clear_bindings().unwrap();
                        assert!(matches!(stmt.step().unwrap(), StepResult::Done));
                        stmt.reset().unwrap();
                        stmt.finalize().unwrap();
                    }
                }
            }
        }
        assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
    }
}

#[test]
fn group65_end_of_period_matches_sqlite_retained_calendar() {
    use sqliters::{Connection, Value};

    let db = Connection::open_in_memory().unwrap();
    let result = db
        .query(
            "SELECT datetime('2023-02-31 13:14:15.123','end of day','subsec'),
                    datetime('2023-02-31 13:14:15.123+02:00','end of month','subsec'),
                    datetime('-0001-02-31','end of month','subsec'),
                    datetime(2451544.5,'end of year','subsec'),
                    datetime('9999-12-31','end of month','subsec'),
                    datetime('00:15+02:00','end of day','subsec')",
            &[],
        )
        .unwrap();
    assert_eq!(
        result.rows[0].values(),
        [
            Value::Text("2023-02-31 23:59:59.999".into()),
            Value::Text("2023-03-31 23:59:59.999".into()),
            Value::Text("-0001-02-28 23:59:59.999".into()),
            Value::Text("2000-12-31 23:59:59.999".into()),
            Value::Null,
            Value::Text("2000-01-01 23:59:59.999".into()),
        ]
    );
}

#[test]
fn group64_main_literal_prefix_asc_covering_index_preserves_held_callbacks() {
    assert_main_literal_asc_covering_index_preserves_held_callbacks(true);
}

#[test]
fn group64_main_literal_suffix_asc_covering_index_preserves_held_callbacks() {
    assert_main_literal_asc_covering_index_preserves_held_callbacks(false);
}

#[test]
fn group64_registered_binary_rowid_index_uses_active_comparator() {
    let integrity_row = |db: &Connection| {
        let mut stmt = db.prepare("PRAGMA main.integrity_check").unwrap();
        let StepResult::Row(row) = stmt.step().unwrap() else {
            panic!("missing integrity_check result");
        };
        row.get_str(0).unwrap().to_owned()
    };

    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        for direction in ["ASC", "DESC"] {
            for reverse_before_create in [false, true] {
                let db = Connection::open_in_memory().unwrap();
                let calls = Arc::new(AtomicUsize::new(0));
                let register_reverse = || {
                    let observed = Arc::clone(&calls);
                    db.register_collation("BINARY", move |left, right| {
                        observed.fetch_add(1, AtomicOrdering::Relaxed);
                        right.cmp(left)
                    }).unwrap();
                };
                db.execute_batch(&format!(
                    "PRAGMA encoding='{encoding}'; PRAGMA foreign_keys=ON;
                     CREATE TABLE parent(id INTEGER PRIMARY KEY);
                     INSERT INTO parent VALUES(1);
                     CREATE TABLE item(x TEXT, owner INTEGER REFERENCES parent(id));
                     INSERT INTO item VALUES ('b',1), ('a',1), (NULL,1), ('c',1);"
                )).unwrap();
                if reverse_before_create {
                    register_reverse();
                }
                db.execute(&format!(
                    "CREATE INDEX main.item_ix ON item(x COLLATE BINARY {direction})"
                )).unwrap();
                assert_eq!(
                    calls.load(AtomicOrdering::Relaxed) > 0,
                    reverse_before_create,
                    "{encoding} {direction}"
                );
                if !reverse_before_create {
                    assert_eq!(integrity_row(&db), "ok");
                    register_reverse();
                    assert_ne!(integrity_row(&db), "ok");
                    db.execute("REINDEX main.item_ix").unwrap();
                }
                for sql in [
                    "INSERT INTO item VALUES ('d',1)",
                    "UPDATE item SET x='e' WHERE rowid=2",
                    "REINDEX main.item_ix",
                ] {
                    db.execute(sql).unwrap();
                    calls.store(0, AtomicOrdering::Relaxed);
                    assert_eq!(integrity_row(&db), "ok", "{encoding} {direction} {sql}");
                    assert!(calls.load(AtomicOrdering::Relaxed) > 0);
                }
                let mut physical = db.prepare("SELECT x FROM main.item INDEXED BY item_ix").unwrap();
                let mut values = Vec::new();
                while let StepResult::Row(row) = physical.step().unwrap() {
                    values.push(row.get_str(0).map(str::to_owned));
                }
                let ascending = [None, Some("e"), Some("d"), Some("c"), Some("b")];
                let expected: Vec<_> = if direction == "ASC" {
                    ascending.into_iter().map(|value| value.map(str::to_owned)).collect()
                } else {
                    ascending.into_iter().rev().map(|value| value.map(str::to_owned)).collect()
                };
                assert_eq!(values, expected, "{encoding} {direction}");
                let mut fk = db.prepare("PRAGMA main.foreign_key_check").unwrap();
                assert!(matches!(fk.step().unwrap(), StepResult::Done));
            }
        }
    }
}

#[test]
fn group64_registered_binary_integrity_keeps_each_index_cursor() {
    use std::sync::Mutex;

    let db = Connection::open_in_memory().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let register = || {
        let observed = Arc::clone(&calls);
        db.register_collation("BINARY", move |left, right| {
            observed.lock().unwrap().push((left.to_owned(), right.to_owned()));
            right.cmp(left)
        }).unwrap();
    };
    register();
    db.execute_batch(
        "CREATE TABLE item(x COLLATE BINARY, y COLLATE BINARY);
         INSERT INTO item VALUES ('a:one','b:pink'),(NULL,NULL),('a:two','b:oak'),
             ('a:three','b:birch'),('a:a','b:lilac'),('a:Z','b:Oak'),
             ('a:two','b:oak'),('a:','b:'),('a:tt','b:pear');
         CREATE INDEX main.a_ix ON item(x COLLATE BINARY ASC);
         CREATE INDEX main.b_ix ON item(y COLLATE BINARY DESC);
         INSERT INTO item VALUES('a:longer-late','b:middle-late');"
    ).unwrap();
    let run = |stmt: &mut sqliters::Statement| {
        calls.lock().unwrap().clear();
        let StepResult::Row(row) = stmt.step().unwrap() else { panic!("missing integrity row"); };
        assert_eq!(row.get_str(0), Some("ok"));
        assert!(matches!(stmt.step().unwrap(), StepResult::Done));
        std::mem::take(&mut *calls.lock().unwrap())
    };
    let mut full = db.prepare("PRAGMA main.integrity_check").unwrap();
    let expected = run(&mut full);
    assert_eq!(expected.len(), 52);
    let mut groups = Vec::new();
    for (left, right) in &expected {
        let group = left.as_bytes()[0];
        assert_eq!(group, right.as_bytes()[0]);
        if groups.last() != Some(&group) {
            groups.push(group);
        }
    }
    assert_eq!(groups, b"ba".repeat(9));
    full.reset().unwrap();
    assert_eq!(run(&mut full), expected);
    full.finalize().unwrap();

    let mut v1 = db.prepare_v1("PRAGMA main.integrity_check(item)").unwrap();
    assert_eq!(run(&mut v1), expected);
    v1.finalize().unwrap();

    for fault_group in [b'b', b'a'] {
        let observed = Arc::clone(&calls);
        db.register_fallible_collation("BINARY", move |left, right| {
            observed.lock().unwrap().push((left.to_owned(), right.to_owned()));
            if left.as_bytes()[0] == fault_group {
                return Err(SqliteError::new(ErrorCode::Abort, "integrity comparison stopped"));
            }
            Ok(right.cmp(left))
        }).unwrap();
        calls.lock().unwrap().clear();
        let mut failed = db.prepare("PRAGMA main.integrity_check").unwrap();
        let error = failed.step().unwrap_err();
        assert_eq!(error.code, ErrorCode::Abort);
        assert_eq!(error.message, "integrity comparison stopped");
        let last = expected.iter().position(|(left, _)| left.as_bytes()[0] == fault_group).unwrap();
        assert_eq!(*calls.lock().unwrap(), expected[..=last]);
        drop(failed);
        register();
        let mut next = db.prepare("PRAGMA main.integrity_check").unwrap();
        assert_eq!(run(&mut next), expected);
    }
}

#[test]
fn group64_registered_binary_integrity_reuses_cursor_with_nocase_index() {
    use std::sync::Mutex;

    let db = Connection::open_in_memory().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let observed = Arc::clone(&calls);
    db.register_collation("BINARY", move |left, right| {
        observed.lock().unwrap().push((left.to_owned(), right.to_owned()));
        right.cmp(left)
    }).unwrap();
    db.execute_batch(
        "CREATE TABLE item(x COLLATE BINARY, y COLLATE NOCASE);
         INSERT INTO item VALUES ('a:one','b:pink'),(NULL,NULL),('a:two','b:oak'),
             ('a:three','b:birch'),('a:a','b:lilac'),('a:Z','b:Oak'),
             ('a:two','b:oak'),('a:','b:'),('a:tt','b:pear');
         CREATE INDEX main.a_ix ON item(x COLLATE BINARY ASC);
         INSERT INTO item VALUES('a:longer-late','b:middle-late');"
    ).unwrap();

    let check = |sql| {
        calls.lock().unwrap().clear();
        let mut statement = db.prepare(sql).unwrap();
        let StepResult::Row(row) = statement.step().unwrap() else {
            panic!("missing integrity row");
        };
        assert_eq!(row.get_str(0), Some("ok"));
        assert!(matches!(statement.step().unwrap(), StepResult::Done));
        std::mem::take(&mut *calls.lock().unwrap())
    };
    let binary_only = check("PRAGMA main.integrity_check");
    assert_eq!(binary_only.len(), 27);
    db.execute("CREATE INDEX main.b_ix ON item(y COLLATE NOCASE DESC)").unwrap();
    assert_eq!(check("PRAGMA main.integrity_check"), binary_only);
    assert_eq!(check("PRAGMA main.integrity_check(item)"), binary_only);
    assert!(check("PRAGMA main.quick_check(item)").is_empty());

    let observed = Arc::clone(&calls);
    db.register_fallible_collation("BINARY", move |left, right| {
        observed.lock().unwrap().push((left.to_owned(), right.to_owned()));
        Err(SqliteError::new(ErrorCode::Abort, "integrity comparison stopped"))
    }).unwrap();
    calls.lock().unwrap().clear();
    let mut failed = db.prepare("PRAGMA main.integrity_check").unwrap();
    let error = failed.step().unwrap_err();
    assert_eq!(error.code, ErrorCode::Abort);
    assert_eq!(error.message, "integrity comparison stopped");
    assert_eq!(*calls.lock().unwrap(), binary_only[..1]);
}

#[test]
fn group64_registered_binary_reindex_rolls_back_prior_nocase_index() {
    use sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_SORT;
    use std::sync::Mutex;

    let db = Connection::open_in_memory().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let observed = Arc::clone(&calls);
    db.register_collation("BINARY", move |left, right| {
        observed.lock().unwrap().push((left.to_owned(), right.to_owned()));
        right.cmp(left)
    }).unwrap();
    db.execute_batch(
        "CREATE TABLE item(x COLLATE BINARY, y COLLATE NOCASE, owner);
         INSERT INTO item VALUES ('a:one','b:pink',1),(NULL,NULL,1),('a:two','b:oak',1),
             ('a:three','b:birch',1),('a:a','b:lilac',1),('a:Z','b:Oak',1),
             ('a:two','b:oak',1),('a:','b:',1),('a:tt','b:pear',1);
         CREATE INDEX main.a_ix ON item(x COLLATE BINARY ASC);
         CREATE INDEX main.b_ix ON item(y COLLATE NOCASE DESC);
         INSERT INTO item VALUES('a:longer-late','b:middle-late',1);"
    ).unwrap();

    let rebuild = |sql, sorts| {
        calls.lock().unwrap().clear();
        let mut statement = db.prepare(sql).unwrap();
        assert!(matches!(statement.step().unwrap(), StepResult::Done));
        assert_eq!(statement.machine_stmt_status(SQLITE_STMTSTATUS_SORT, false), sorts);
        std::mem::take(&mut *calls.lock().unwrap())
    };
    let binary_comparisons = rebuild("REINDEX main.a_ix", 1);
    assert_eq!(binary_comparisons.len(), 21);
    assert_eq!(rebuild("REINDEX BINARY", 2), binary_comparisons);

    db.execute("BEGIN").unwrap();
    db.execute("UPDATE item SET owner=2 WHERE rowid=1").unwrap();
    let observed = Arc::clone(&calls);
    db.register_fallible_collation("BINARY", move |left, right| {
        observed.lock().unwrap().push((left.to_owned(), right.to_owned()));
        Err(SqliteError::new(ErrorCode::Abort, "binary reindex collation stopped"))
    }).unwrap();
    calls.lock().unwrap().clear();
    let mut failed = db.prepare("REINDEX BINARY").unwrap();
    let error = failed.step().unwrap_err();
    assert_eq!(error.code, ErrorCode::Abort);
    assert_eq!(error.message, "binary reindex collation stopped");
    assert_eq!(failed.machine_stmt_status(SQLITE_STMTSTATUS_SORT, false), 2);
    assert_eq!(*calls.lock().unwrap(), binary_comparisons[..1]);
    drop(failed);

    db.register_collation("BINARY", |left, right| right.cmp(left)).unwrap();
    db.execute("COMMIT").unwrap();
    let mut row = db.prepare("SELECT owner FROM item NOT INDEXED WHERE rowid=1").unwrap();
    let StepResult::Row(value) = row.step().unwrap() else { panic!("missing row"); };
    assert_eq!(value.get_i64(0), Some(2));
    row.finalize().unwrap();
    let mut check = db.prepare("PRAGMA integrity_check").unwrap();
    let StepResult::Row(value) = check.step().unwrap() else { panic!("missing integrity result"); };
    assert_eq!(value.get_str(0), Some("ok"));
    assert!(matches!(check.step().unwrap(), StepResult::Done));
}

#[test]
fn group64_registered_binary_reindex_two_indexes_rolls_back_first_rebuild() {
    use sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_SORT;
    use std::sync::Mutex;

    let db = Connection::open_in_memory().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let observed = Arc::clone(&calls);
    db.register_collation("BINARY", move |left, right| {
        observed.lock().unwrap().push((left.to_owned(), right.to_owned()));
        right.cmp(left)
    }).unwrap();
    db.execute_batch(
        "CREATE TABLE item(x COLLATE BINARY, y COLLATE BINARY, owner);
         INSERT INTO item VALUES ('a:one','b:pink',1),(NULL,NULL,1),('a:two','b:oak',1),
             ('a:three','b:birch',1),('a:a','b:lilac',1),('a:Z','b:Oak',1),
             ('a:two','b:oak',1),('a:','b:',1),('a:tt','b:pear',1);
         CREATE INDEX main.a_ix ON item(x COLLATE BINARY ASC);
         CREATE INDEX main.b_ix ON item(y COLLATE BINARY DESC);
         INSERT INTO item VALUES('a:longer-late','b:middle-late',1);"
    ).unwrap();

    let rebuild = |sql, sorts| {
        calls.lock().unwrap().clear();
        let mut statement = db.prepare(sql).unwrap();
        assert!(matches!(statement.step().unwrap(), StepResult::Done));
        assert_eq!(statement.machine_stmt_status(SQLITE_STMTSTATUS_SORT, false), sorts);
        std::mem::take(&mut *calls.lock().unwrap())
    };
    let first = rebuild("REINDEX main.b_ix", 1);
    let second = rebuild("REINDEX main.a_ix", 1);
    assert_eq!(rebuild("REINDEX BINARY", 2), [first.clone(), second.clone()].concat());

    db.execute("BEGIN").unwrap();
    db.execute("UPDATE item SET owner=2 WHERE rowid=1").unwrap();
    let observed = Arc::clone(&calls);
    db.register_fallible_collation("BINARY", move |left, right| {
        observed.lock().unwrap().push((left.to_owned(), right.to_owned()));
        if left.starts_with("a:") && right.starts_with("a:") {
            return Err(SqliteError::new(ErrorCode::Abort, "second reindex collation stopped"));
        }
        Ok(right.cmp(left))
    }).unwrap();
    calls.lock().unwrap().clear();
    let mut failed = db.prepare("REINDEX BINARY").unwrap();
    let error = failed.step().unwrap_err();
    assert_eq!(error.code, ErrorCode::Abort);
    assert_eq!(error.message, "second reindex collation stopped");
    assert_eq!(failed.machine_stmt_status(SQLITE_STMTSTATUS_SORT, false), 2);
    assert_eq!(*calls.lock().unwrap(), [first, vec![second[0].clone()]].concat());
    drop(failed);

    db.register_collation("BINARY", |left, right| right.cmp(left)).unwrap();
    db.execute("COMMIT").unwrap();
    let mut row = db.prepare("SELECT owner FROM item NOT INDEXED WHERE rowid=1").unwrap();
    let StepResult::Row(value) = row.step().unwrap() else { panic!("missing row"); };
    assert_eq!(value.get_i64(0), Some(2));
    row.finalize().unwrap();
    let mut check = db.prepare("PRAGMA integrity_check").unwrap();
    let StepResult::Row(value) = check.step().unwrap() else { panic!("missing integrity result"); };
    assert_eq!(value.get_str(0), Some("ok"));
    assert!(matches!(check.step().unwrap(), StepResult::Done));
}

#[test]
fn group64_registered_binary_reindex_collation_selects_single_matching_index() {
    use sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_SORT;
    use std::sync::Mutex;

    let db = Connection::open_in_memory().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let observed = Arc::clone(&calls);
    db.register_collation("BINARY", move |left, right| {
        observed.lock().unwrap().push((left.to_owned(), right.to_owned()));
        right.cmp(left)
    }).unwrap();
    db.execute_batch(
        "CREATE TABLE item(x COLLATE BINARY);
         INSERT INTO item VALUES ('one'), (NULL), ('two'), ('three'),
             ('a'), ('Z'), ('two'), (''), ('tt');
         CREATE INDEX main.item_ix ON item(x COLLATE BINARY ASC);
         CREATE TABLE binary(x TEXT COLLATE NOCASE PRIMARY KEY) WITHOUT ROWID;
         INSERT INTO binary VALUES ('pear'), ('orange');"
    ).unwrap();

    let rebuild = |sql| {
        calls.lock().unwrap().clear();
        let mut statement = db.prepare(sql).unwrap();
        assert!(matches!(statement.step().unwrap(), StepResult::Done));
        assert_eq!(statement.machine_stmt_status(SQLITE_STMTSTATUS_SORT, false), 1);
        std::mem::take(&mut *calls.lock().unwrap())
    };
    let index_comparisons = rebuild("REINDEX main.item_ix");
    assert_eq!(index_comparisons.len(), 17);
    assert_eq!(rebuild("REINDEX BINARY"), index_comparisons);
}

#[test]
fn group64_registered_binary_reindex_table_uses_single_index_sort() {
    use sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_SORT;
    use std::sync::Mutex;

    let db = Connection::open_in_memory().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let observed = Arc::clone(&calls);
    db.register_collation("BINARY", move |left, right| {
        observed.lock().unwrap().push((left.to_owned(), right.to_owned()));
        right.cmp(left)
    }).unwrap();
    db.execute_batch(
        "CREATE TABLE item(x COLLATE BINARY);
         INSERT INTO item VALUES ('one'), (NULL), ('two'), ('three'),
             ('a'), ('Z'), ('two'), (''), ('tt');
         CREATE INDEX main.item_ix ON item(x COLLATE BINARY ASC);
         CREATE TABLE other(x COLLATE BINARY);
         INSERT INTO other VALUES ('pear'), ('orange');
         CREATE INDEX main.other_ix ON other(x COLLATE BINARY ASC);"
    ).unwrap();

    let rebuild = |sql| {
        calls.lock().unwrap().clear();
        let mut statement = db.prepare(sql).unwrap();
        assert!(matches!(statement.step().unwrap(), StepResult::Done));
        assert_eq!(statement.machine_stmt_status(SQLITE_STMTSTATUS_SORT, false), 1);
        std::mem::take(&mut *calls.lock().unwrap())
    };
    let index_comparisons = rebuild("REINDEX main.item_ix");
    assert_eq!(index_comparisons.len(), 17);
    assert_eq!(rebuild("REINDEX main.item"), index_comparisons);
    assert_eq!(rebuild("REINDEX item"), index_comparisons);
}

#[test]
fn group64_registered_binary_named_reindex_uses_c_memory_sort() {
    use sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_SORT;
    use std::sync::Mutex;

    let db = Connection::open_in_memory().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let observed = Arc::clone(&calls);
    db.register_collation("BINARY", move |left, right| {
        observed.lock().unwrap().push((left.to_owned(), right.to_owned()));
        right.cmp(left)
    }).unwrap();
    db.execute_batch(
        "PRAGMA foreign_keys=ON;
         CREATE TABLE parent(id INTEGER PRIMARY KEY);
         INSERT INTO parent VALUES(1),(2);
         CREATE TABLE item(x COLLATE BINARY, owner INTEGER REFERENCES parent(id));
         INSERT INTO item VALUES ('one',1), (NULL,1), ('two',1), ('three',1),
             ('a',1), ('Z',1), ('two',1), ('',1), ('tt',1);
         CREATE INDEX main.item_ix ON item(x COLLATE BINARY ASC);"
    ).unwrap();
    let expected = [
        ("", "tt"), ("Z", "two"), ("two", "tt"), ("Z", "tt"), ("Z", ""),
        ("three", "a"), ("two", "three"), ("two", "two"), ("three", "two"),
        ("three", "tt"), ("three", "Z"), ("a", "Z"), ("one", "two"),
        ("one", "two"), ("one", "tt"), ("one", "three"), ("one", "a"),
    ];
    let changes_before_reindex = db.changes();
    let mut rebuild = db.prepare("REINDEX main.item_ix").unwrap();
    for sorts in [1, 2] {
        calls.lock().unwrap().clear();
        assert!(matches!(rebuild.step().unwrap(), StepResult::Done));
        let observed = calls.lock().unwrap();
        assert!(observed.iter().map(|(left, right)| (left.as_str(), right.as_str())).eq(expected));
        drop(observed);
        assert_eq!(rebuild.machine_stmt_status(SQLITE_STMTSTATUS_SORT, false), sorts);
        assert_eq!(db.changes(), changes_before_reindex);
        rebuild.reset().unwrap();
    }
    assert_eq!(rebuild.machine_stmt_status(SQLITE_STMTSTATUS_SORT, true), 2);
    assert_eq!(rebuild.machine_stmt_status(SQLITE_STMTSTATUS_SORT, false), 0);
    rebuild.finalize().unwrap();

    db.execute("BEGIN").unwrap();
    db.execute("UPDATE item SET owner=2 WHERE rowid=1").unwrap();
    let observed = Arc::clone(&calls);
    db.register_fallible_collation("BINARY", move |left, right| {
        observed.lock().unwrap().push((left.to_owned(), right.to_owned()));
        Err(SqliteError::new(ErrorCode::Abort, "reindex collation stopped"))
    }).unwrap();
    calls.lock().unwrap().clear();
    let mut failed = db.prepare("REINDEX item_ix").unwrap();
    let error = failed.step().unwrap_err();
    assert_eq!(error.code, ErrorCode::Abort);
    assert_eq!(error.message, "reindex collation stopped");
    assert_eq!(*calls.lock().unwrap(), [("".to_owned(), "tt".to_owned())]);
    assert_eq!(failed.machine_stmt_status(SQLITE_STMTSTATUS_SORT, false), 1);
    drop(failed);
    db.register_collation("BINARY", |left, right| right.cmp(left)).unwrap();
    db.execute("COMMIT").unwrap();
    let mut row = db.prepare("SELECT owner FROM item NOT INDEXED WHERE rowid=1").unwrap();
    let StepResult::Row(result) = row.step().unwrap() else { panic!("missing row"); };
    assert_eq!(result.get_i64(0), Some(2));
    row.finalize().unwrap();
    let mut health = db.prepare("PRAGMA main.integrity_check").unwrap();
    let StepResult::Row(result) = health.step().unwrap() else { panic!("missing integrity result"); };
    assert_eq!(result.get_str(0), Some("ok"));
    assert!(matches!(health.step().unwrap(), StepResult::Done));
    let mut fk = db.prepare("PRAGMA main.foreign_key_check").unwrap();
    assert!(matches!(fk.step().unwrap(), StepResult::Done));
}

#[test]
fn group64_registered_binary_rowid_update_seeks_old_key_once() {
    use std::sync::Mutex;

    let db = Connection::open_in_memory().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let observed = Arc::clone(&calls);
    db.register_collation("BINARY", move |left, right| {
        observed.lock().unwrap().push((left.to_owned(), right.to_owned()));
        right.cmp(left)
    }).unwrap();
    db.execute_batch(
        "PRAGMA foreign_keys=ON;
         CREATE TABLE parent(id INTEGER PRIMARY KEY);
         INSERT INTO parent VALUES(1),(2);
         CREATE TABLE item(x COLLATE BINARY, owner INTEGER REFERENCES parent(id));
         INSERT INTO item VALUES ('one',1), (NULL,1), ('two',1), ('three',1),
             ('a',1), ('Z',1), ('two',1), ('',1), ('tt',1);
         CREATE INDEX main.item_ix ON item(x COLLATE BINARY ASC);"
    ).unwrap();

    for (sql, expected) in [
        ("UPDATE item SET x='b' WHERE rowid=3",
            &[("three", "two"), ("two", "two"), ("three", "b"), ("a", "b"), ("one", "b")][..]),
        ("UPDATE item SET x=x WHERE rowid=3",
            &[("three", "two"), ("two", "two"), ("three", "two"), ("two", "two")][..]),
        ("UPDATE item SET owner=2 WHERE rowid=3", &[][..]),
    ] {
        db.execute("BEGIN").unwrap();
        calls.lock().unwrap().clear();
        let mut stmt = db.prepare(sql).unwrap();
        assert!(matches!(stmt.step().unwrap(), StepResult::Done));
        let observed = calls.lock().unwrap();
        assert!(observed.iter().map(|(left, right)| (left.as_str(), right.as_str())).eq(expected.iter().copied()));
        drop(observed);
        stmt.finalize().unwrap();
        db.execute("ROLLBACK").unwrap();
    }

    let observed = Arc::clone(&calls);
    db.register_fallible_collation("BINARY", move |left, right| {
        observed.lock().unwrap().push((left.to_owned(), right.to_owned()));
        if right == "b" {
            return Err(SqliteError::new(ErrorCode::Abort, "update collation stopped"));
        }
        Ok(right.cmp(left))
    }).unwrap();
    db.execute("BEGIN").unwrap();
    db.execute("UPDATE item SET owner=2 WHERE rowid=1").unwrap();
    calls.lock().unwrap().clear();
    let mut stmt = db.prepare("UPDATE item SET x='b' WHERE rowid=3").unwrap();
    let error = stmt.step().unwrap_err();
    assert_eq!(error.code, ErrorCode::Abort);
    assert_eq!(error.message, "update collation stopped");
    assert_eq!(*calls.lock().unwrap(), [
        ("three".to_owned(), "two".to_owned()),
        ("two".to_owned(), "two".to_owned()),
        ("three".to_owned(), "b".to_owned()),
    ]);
    drop(stmt);
    db.execute("COMMIT").unwrap();
    let mut rows = db.prepare("SELECT x,owner FROM item NOT INDEXED WHERE rowid IN (1,3) ORDER BY rowid").unwrap();
    for (text, owner) in [("one", 2), ("two", 1)] {
        let StepResult::Row(row) = rows.step().unwrap() else { panic!("missing row"); };
        assert_eq!(row.get_str(0), Some(text));
        assert_eq!(row.get_i64(1), Some(owner));
    }
    assert!(matches!(rows.step().unwrap(), StepResult::Done));
    let mut health = db.prepare("PRAGMA main.integrity_check").unwrap();
    let StepResult::Row(row) = health.step().unwrap() else { panic!("missing integrity result"); };
    assert_eq!(row.get_str(0), Some("ok"));
    assert!(matches!(health.step().unwrap(), StepResult::Done));
    let mut fk = db.prepare("PRAGMA main.foreign_key_check").unwrap();
    assert!(matches!(fk.step().unwrap(), StepResult::Done));
}

#[test]
fn group64_registered_binary_integrity_stops_on_first_callback_error() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        for direction in ["ASC", "DESC"] {
            let db = Connection::open_in_memory().unwrap();
            db.register_collation("BINARY", |left, right| right.cmp(left)).unwrap();
            db.execute_batch(&format!(
                "PRAGMA encoding='{encoding}'; PRAGMA foreign_keys=ON;
                 CREATE TABLE owner(id INTEGER PRIMARY KEY);
                 INSERT INTO owner VALUES(1);
                 CREATE TABLE item(x TEXT, owner REFERENCES owner(id));
                 INSERT INTO item VALUES ('b',1), (NULL,1), ('a',1), ('c',1);
                 CREATE INDEX main.item_ix ON item(x COLLATE BINARY {direction});"
            )).unwrap();
            let mut held = db.prepare("PRAGMA main.integrity_check").unwrap();
            let calls = Arc::new(AtomicUsize::new(0));
            let observed = Arc::clone(&calls);
            db.register_fallible_collation("BINARY", move |_, _| {
                observed.fetch_add(1, AtomicOrdering::Relaxed);
                Err(SqliteError::new(ErrorCode::Abort, "integrity collation stopped"))
            }).unwrap();
            let mut quick = db.prepare("PRAGMA main.quick_check").unwrap();
            let StepResult::Row(row) = quick.step().unwrap() else {
                panic!("missing quick_check result");
            };
            assert_eq!(row.get_str(0), Some("ok"));
            assert!(matches!(quick.step().unwrap(), StepResult::Done));
            assert_eq!(calls.load(AtomicOrdering::Relaxed), 0);
            let error = held.step().unwrap_err();
            assert_eq!(error.code, ErrorCode::Abort);
            assert_eq!(error.message, "integrity collation stopped");
            assert_eq!(calls.load(AtomicOrdering::Relaxed), 1);
            drop(held);

            db.register_collation("BINARY", |left, right| right.cmp(left)).unwrap();
            let mut check = db.prepare("PRAGMA main.integrity_check").unwrap();
            let StepResult::Row(row) = check.step().unwrap() else {
                panic!("missing integrity_check result after restoring the comparator");
            };
            assert_eq!(row.get_str(0), Some("ok"));
            assert!(matches!(check.step().unwrap(), StepResult::Done));
            let mut fk = db.prepare("PRAGMA main.foreign_key_check").unwrap();
            assert!(matches!(fk.step().unwrap(), StepResult::Done));
        }
    }
}

#[test]
fn group64_registered_binary_create_index_stops_at_first_sort_comparison() {
    use std::sync::Mutex;

    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        for direction in ["ASC", "DESC"] {
            let db = Connection::open_in_memory().unwrap();
            db.execute_batch(&format!(
                "PRAGMA encoding='{encoding}'; PRAGMA foreign_keys=ON;
                 CREATE TABLE parent(id INTEGER PRIMARY KEY);
                 INSERT INTO parent VALUES(1);
                 CREATE TABLE item(x TEXT, owner INTEGER REFERENCES parent(id));
                 INSERT INTO item VALUES ('one',1), (NULL,1), ('two',1), ('three',1),
                 ('a',1), ('Z',1), ('two',1), ('',1);"
            )).unwrap();
            let pairs = Arc::new(Mutex::new(Vec::new()));
            let observed = Arc::clone(&pairs);
            db.register_fallible_collation("BINARY", move |left, right| {
                observed.lock().unwrap().push((left.to_owned(), right.to_owned()));
                Err(SqliteError::new(ErrorCode::Abort, "index collation stopped"))
            }).unwrap();
            let sql = format!("CREATE INDEX main.item_ix ON item(x COLLATE BINARY {direction})");
            let error = db.execute(&sql).unwrap_err();
            assert_eq!(error.code, ErrorCode::Abort);
            assert_eq!(error.message, "index collation stopped");
            assert_eq!(*pairs.lock().unwrap(), [("two".to_owned(), String::new())]);

            db.register_collation("BINARY", |left, right| right.cmp(left)).unwrap();
            let catalog = db.query("SELECT name FROM main.sqlite_schema WHERE type='index'", &[]).unwrap();
            assert!(catalog.rows.is_empty());
            assert_eq!(db.query("SELECT count(*) FROM item", &[]).unwrap().rows[0].get_i64(0), Some(8));
            db.execute(&sql).unwrap();
            assert_eq!(db.query("PRAGMA main.integrity_check", &[]).unwrap().rows[0].get_str(0), Some("ok"));
            assert!(db.query("PRAGMA main.foreign_key_check", &[]).unwrap().rows.is_empty());
        }
    }
}

#[test]
fn group64_registered_binary_create_index_rolls_back_first_catalog_callback_error() {
    use std::sync::Mutex;

    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        for explicit in [false, true] {
            for fail_type in [false, true] {
                let db = Connection::open_in_memory().unwrap();
                db.execute_batch(&format!(
                    "PRAGMA encoding='{encoding}'; PRAGMA foreign_keys=ON;
                     CREATE TABLE parent(id INTEGER PRIMARY KEY);
                     INSERT INTO parent VALUES(1);
                     CREATE TABLE item(x TEXT, owner INTEGER REFERENCES parent(id));
                     INSERT INTO item VALUES ('one',1), (NULL,1), ('two',1), ('three',1),
                         ('a',1), ('Z',1), ('two',1), ('',1);"
                )).unwrap();
                if explicit {
                    db.execute_batch("BEGIN; INSERT INTO parent VALUES(2)").unwrap();
                }
                let pairs = Arc::new(Mutex::new(Vec::new()));
                let observed = Arc::clone(&pairs);
                db.register_fallible_collation("BINARY", move |left, right| {
                    observed.lock().unwrap().push((left.to_owned(), right.to_owned()));
                    let failed = if fail_type {
                        left == "table" && right == "index"
                    } else {
                        left == "parent" && right == "target_ix"
                    };
                    if failed {
                        return Err(SqliteError::new(ErrorCode::Abort, "catalog collation stopped"));
                    }
                    let left = if fail_type && left == "parent" { "target_ix" } else { left };
                    let right = if fail_type && right == "parent" { "target_ix" } else { right };
                    Ok(right.cmp(left))
                }).unwrap();
                let sql = "CREATE INDEX main.target_ix ON item(x COLLATE BINARY ASC)";
                let error = db.execute(sql).unwrap_err();
                assert_eq!(error.code, ErrorCode::Abort);
                assert_eq!(error.message, "catalog collation stopped");
                assert_eq!(db.is_autocommit(), !explicit);
                {
                    let pairs = pairs.lock().unwrap();
                    let last = if fail_type { ("table", "index") } else { ("parent", "target_ix") };
                    assert_eq!(pairs.last(), Some(&(last.0.to_owned(), last.1.to_owned())));
                    assert_eq!(pairs.len(), if fail_type { 14 } else { 13 });
                }
                let catalog = db.query("SELECT name FROM main.sqlite_schema ORDER BY rowid", &[]).unwrap();
                assert!(catalog.rows.iter().all(|row| row.get_str(0) != Some("target_ix")));
                if explicit {
                    db.execute("COMMIT").unwrap();
                }
                assert_eq!(db.query("SELECT count(*) FROM parent", &[]).unwrap().rows[0].get_i64(0),
                    Some(if explicit { 2 } else { 1 }));
                db.register_collation("BINARY", |left, right| right.cmp(left)).unwrap();
                db.execute(sql).unwrap();
                assert_eq!(db.query("PRAGMA main.integrity_check", &[]).unwrap().rows[0].get_str(0), Some("ok"));
                assert!(db.query("PRAGMA main.foreign_key_check", &[]).unwrap().rows.is_empty());
            }
        }
    }
}

fn assert_main_literal_asc_covering_index_preserves_held_callbacks(literal_on_left: bool) {
    use sqliters::vdbe::opcodes::{OP_Next, OP_OpenRead, OP_Rewind, OP_SorterOpen};
    use sqliters::vdbe::vdbeaux::{KEYINFO_ORDER_BIGNULL, KEYINFO_ORDER_DESC, P4};
    use std::sync::Mutex;

    let expression = if literal_on_left { "'!' || x" } else { "x || '!'" };
    let sql = format!(r#"SELECT ({expression}) COLLATE "reverse sort" AS shifted
                         FROM main.same_name ORDER BY shifted ASC"#);
    let project = |value: &str| if literal_on_left { format!("!{value}") } else { format!("{value}!") };
    let rows = [None, Some(project("two")), Some(project("three")), Some(project("one"))];
    let table_pairs: &[(&str, &str)] = &[("two", "three"), ("one", "two"), ("one", "three")];
    let asc_pairs: &[(&str, &str)] = &[("three", "one"), ("two", "three")];
    let desc_pairs: &[(&str, &str)] = &[("one", "three"), ("three", "two")];
    let binary_pairs: &[(&str, &str)] = &[("three", "two"), ("one", "two"), ("one", "three")];
    let binary_desc_pairs: &[(&str, &str)] = &[("two", "three"), ("two", "one"), ("three", "one")];
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        let pairs = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let observed = Arc::clone(&pairs);
        db.register_collation("reverse sort", move |left, right| {
            observed.lock().unwrap().push((left.to_owned(), right.to_owned()));
            right.cmp(left)
        }).unwrap();
        db.execute_batch(&format!(
            r#"PRAGMA encoding='{encoding}';
               CREATE TABLE same_name(x COLLATE "reverse sort", label TEXT);
               INSERT INTO main.same_name VALUES('one','d'), (NULL,'c'), ('two','a'), ('three','b');
               CREATE TEMP TABLE same_name(x COLLATE "reverse sort", label TEXT);
               INSERT INTO temp.same_name VALUES('temp-only','x');
               CREATE INDEX temp.same_ix ON same_name(x ASC);"#
        )).unwrap();

        let mut stmt = db.prepare(&sql).unwrap();
        for (change, expected_pairs) in [
            (None, Some(table_pairs)),
            (Some("CREATE INDEX main.same_ix ON same_name(x ASC)"), Some(asc_pairs)),
            (None, Some(asc_pairs)),
            (Some("PRAGMA temp_store=MEMORY"), None),
            (Some("PRAGMA temp_store=DEFAULT"), Some(asc_pairs)),
            (Some("DROP INDEX main.same_ix; CREATE INDEX main.same_ix ON same_name(x DESC)"), Some(desc_pairs)),
            (Some("PRAGMA temp_store=FILE"), None),
            (Some("PRAGMA temp_store=DEFAULT"), Some(desc_pairs)),
            (Some("DROP INDEX main.same_ix; CREATE INDEX main.same_ix ON same_name(x COLLATE BINARY ASC)"), Some(binary_pairs)),
            (Some("DROP INDEX main.same_ix; CREATE INDEX main.same_ix ON same_name(x COLLATE BINARY DESC)"), Some(binary_desc_pairs)),
            (Some("DROP INDEX main.same_ix"), Some(table_pairs)),
        ] {
            if let Some(change) = change {
                db.execute_batch(change).unwrap();
            }
            pairs.lock().unwrap().clear();
            let mut actual = Vec::new();
            while let StepResult::Row(row) = stmt.step().unwrap() {
                actual.push(row.get_str(0).map(str::to_owned));
            }
            assert_eq!(actual, rows);
            assert_eq!(stmt.machine_stmt_status(2, true), u32::from(expected_pairs.is_some()));
            assert_eq!(stmt.machine_stmt_status(1, true), if expected_pairs.is_some() { 3 } else { 0 });
            if let Some(expected) = expected_pairs {
                let expected: Vec<_> = expected.iter().map(|(l, r)| (project(l), project(r))).collect();
                assert_eq!(*pairs.lock().unwrap(), expected, "{encoding}: {change:?}");
            }
            stmt.reset().unwrap();
        }
        stmt.finalize().unwrap();

        for (column, index_collation, index_flags, expected_pairs) in [
            ("x ASC", "reverse sort", 0, asc_pairs),
            ("x DESC", "reverse sort", KEYINFO_ORDER_DESC, desc_pairs),
            ("x COLLATE BINARY ASC", "BINARY", 0, binary_pairs),
            ("x COLLATE BINARY DESC", "BINARY", KEYINFO_ORDER_DESC, binary_desc_pairs),
        ] {
            db.register_collation("reverse sort", |left, right| right.cmp(left)).unwrap();
            db.execute_batch(&format!("CREATE INDEX main.same_ix ON same_name({column})")).unwrap();
            let fresh = db.prepare(&sql).unwrap();
            let program = fresh.c_program_for_testing().unwrap();
            assert_eq!(program.btree_mask, 1 << DatabaseId::MAIN.index());
            let read = program.a_op.iter().find(|op| op.opcode == OP_OpenRead).unwrap();
            assert_eq!(read.p3, DatabaseId::MAIN.index() as i32);
            let P4::KeyInfo(read_key) = &read.p4 else { panic!("expected covering index key") };
            let actual_index_collation = read_key.a_coll[0].as_deref().map_or("BINARY", |collation| collation.name.as_str());
            assert_eq!(actual_index_collation, index_collation);
            assert_eq!(read_key.a_sort_flags[0], index_flags);
            for opcode in [OP_Rewind, OP_Next] {
                assert!(program.a_op.iter().any(|op| op.opcode == opcode && op.p1 == read.p1));
            }
            let sorter = program.a_op.iter().find(|op| op.opcode == OP_SorterOpen).unwrap();
            let P4::KeyInfo(sort_key) = &sorter.p4 else { panic!("expected sorter key") };
            assert_eq!(sort_key.a_sort_flags[0] & (KEYINFO_ORDER_DESC | KEYINFO_ORDER_BIGNULL), 0);
            fresh.finalize().unwrap();

            let observed = Arc::clone(&pairs);
            db.register_fallible_collation("reverse sort", move |left, right| {
                observed.lock().unwrap().push((left.to_owned(), right.to_owned()));
                Err(SqliteError::new(ErrorCode::Error, "collation stopped"))
            }).unwrap();
            pairs.lock().unwrap().clear();
            let mut failed = db.prepare(&sql).unwrap();
            let error = failed.step().unwrap_err();
            assert_eq!(error.code, ErrorCode::Error);
            assert_eq!(error.message, "collation stopped");
            let (left, right) = expected_pairs[0];
            assert_eq!(*pairs.lock().unwrap(), [(project(left), project(right))]);
            drop(failed);
            db.execute_batch("DROP INDEX main.same_ix").unwrap();
        }

        let observed = Arc::clone(&pairs);
        db.register_collation("reverse sort", move |left, right| {
            observed.lock().unwrap().push((left.to_owned(), right.to_owned()));
            right.cmp(left)
        }).unwrap();
        db.execute_batch(
            r#"CREATE INDEX main.same_ix ON same_name(x COLLATE BINARY ASC);
               CREATE TABLE main.desc_name(x COLLATE "reverse sort", label TEXT);
               INSERT INTO main.desc_name SELECT x, label FROM main.same_name;
               CREATE INDEX main.desc_ix ON desc_name(x COLLATE BINARY DESC);"#
        ).unwrap();
        let mut asc = db.prepare(&sql).unwrap();
        let desc_sql = sql.replace("same_name", "desc_name");
        let mut desc = db.prepare(&desc_sql).unwrap();
        assert!(asc.c_program_for_testing().is_some() && desc.c_program_for_testing().is_some());

        let binary_calls = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&binary_calls);
        db.register_collation("BINARY", move |left, right| {
            observed.fetch_add(1, AtomicOrdering::Relaxed);
            left.cmp(right)
        }).unwrap();
        for (held, expected) in [(&mut asc, binary_pairs), (&mut desc, binary_desc_pairs)] {
            let expected: Vec<_> = expected.iter().map(|(l, r)| (project(l), project(r))).collect();
            for _ in 0..2 {
                pairs.lock().unwrap().clear();
                let mut actual = Vec::new();
                while let StepResult::Row(row) = held.step().unwrap() {
                    actual.push(row.get_str(0).map(str::to_owned));
                }
                assert_eq!(actual, rows);
                assert!(held.c_program_for_testing().is_some());
                assert_eq!(held.machine_stmt_status(2, true), 1);
                assert_eq!(held.machine_stmt_status(1, true), 3);
                assert_eq!(*pairs.lock().unwrap(), expected);
                held.reset().unwrap();
            }
        }
        asc.finalize().unwrap();
        desc.finalize().unwrap();

        let observed = Arc::clone(&pairs);
        db.register_fallible_collation("reverse sort", move |left, right| {
            observed.lock().unwrap().push((left.to_owned(), right.to_owned()));
            Err(SqliteError::new(ErrorCode::Error, "collation stopped"))
        }).unwrap();
        for (query, (left, right)) in [(&sql, binary_pairs[0]), (&desc_sql, binary_desc_pairs[0])] {
            pairs.lock().unwrap().clear();
            let mut failed = db.prepare(query).unwrap();
            let error = failed.step().unwrap_err();
            assert_eq!(error.code, ErrorCode::Error);
            assert_eq!(error.message, "collation stopped");
            assert_eq!(*pairs.lock().unwrap(), [(project(left), project(right))]);
        }
        assert_eq!(binary_calls.load(AtomicOrdering::Relaxed), 0);
    }
}

#[test]
fn group65_stock_minmax_group_preserves_covering_descending_equality_prefix() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA encoding='{encoding}'; PRAGMA foreign_keys=ON;
             CREATE TABLE parent(id INTEGER PRIMARY KEY); INSERT INTO parent VALUES(0),(1);
             CREATE TABLE fact(id INTEGER PRIMARY KEY,grp INTEGER REFERENCES parent(id),b,memo TEXT);
             INSERT INTO fact VALUES(1,0,NULL,'first'),(2,1,-4.0,'real-min'),(3,1,5,'int-max'),
                                    (4,0,NULL,'middle'),(5,1,-4,'int-min'),(6,1,5.0,'real-max'),
                                    (7,0,NULL,'last');
             CREATE INDEX fact_group_cover ON fact(grp ASC,b DESC,memo ASC);"
        )).unwrap();
        for direction in ["ASC", "DESC"] {
            let sql = format!("SELECT grp,id,memo,min(b) FROM fact WHERE grp=?1 GROUP BY grp ORDER BY grp {direction}");
            for legacy in [false, true] {
                let mut stmt = if legacy { db.prepare_v1(&sql) } else { db.prepare(&sql) }.unwrap();
                for (key, id) in [(Value::Integer(0), 4), (Value::Real(1.0), 5), (Value::Text("0".into()), 4)] {
                    stmt.bind(1, key).unwrap();
                    let StepResult::Row(row) = stmt.step().unwrap() else { panic!("expected group row") };
                    assert_eq!(row.get_i64(1), Some(id));
                    assert!(matches!((&row.values()[3], id), (Value::Null, 4) | (Value::Integer(-4), 5)));
                    assert!(matches!(stmt.step().unwrap(), StepResult::Done));
                    stmt.reset().unwrap();
                }
                stmt.clear_bindings().unwrap();
                assert!(matches!(stmt.step().unwrap(), StepResult::Done));
                stmt.reset().unwrap();
                stmt.finalize().unwrap();
            }
        }
        assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
    }
}

#[test]
fn group65_end_of_period_uses_calendar_at_each_modifier_step() {
    use sqliters::{Connection, Value};

    let db = Connection::open_in_memory().unwrap();
    let result = db
        .query(
            "SELECT datetime('2023-02-31','end of month','+1 day','subsec'),
                    datetime('-0001-02-31','+1 day','end of day','subsec'),
                    datetime(2451544.5,'end of month','+1 day','subsec'),
                    datetime('24:00','end of month','+1 day','subsec'),
                    datetime('9999-12-31','end of month','-1 day','subsec')",
            &[],
        )
        .unwrap();
    assert_eq!(
        result.rows[0].values(),
        [
            Value::Text("2023-03-01 23:59:59.999".into()),
            Value::Text("-0001-03-04 23:59:59.999".into()),
            Value::Text("2000-02-01 23:59:59.999".into()),
            Value::Text("2000-02-01 23:59:59.999".into()),
            Value::Null,
        ]
    );
}

#[test]
fn group65_stock_minmax_group_preserves_covering_descending_group_equality_prefix() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA encoding='{encoding}'; PRAGMA foreign_keys=ON;
             CREATE TABLE parent(id INTEGER PRIMARY KEY); INSERT INTO parent VALUES(0),(1);
             CREATE TABLE fact(id INTEGER PRIMARY KEY,grp INTEGER REFERENCES parent(id),b,memo TEXT);
             INSERT INTO fact VALUES(1,0,NULL,'first'),(2,1,-4.0,'real-min'),(3,1,5,'int-max'),
                                    (4,0,NULL,'middle'),(5,1,-4,'int-min'),(6,1,5.0,'real-max'),
                                    (7,0,NULL,'last');
             CREATE INDEX fact_group_cover ON fact(grp DESC,b ASC,memo ASC);"
        )).unwrap();
        for direction in ["ASC", "DESC"] {
            let sql = format!("SELECT grp,id,memo,min(b) FROM fact WHERE grp=?1 GROUP BY grp ORDER BY grp {direction}");
            for legacy in [false, true] {
                let mut stmt = if legacy { db.prepare_v1(&sql) } else { db.prepare(&sql) }.unwrap();
                for (key, group, id) in [
                    (Value::Integer(0), 0, 4),
                    (Value::Real(1.0), 1, 5),
                    (Value::Text("0".into()), 0, 4),
                ] {
                    stmt.bind(1, key).unwrap();
                    let StepResult::Row(row) = stmt.step().unwrap() else { panic!("expected group row") };
                    assert_eq!(row.get_i64(0), Some(group));
                    assert_eq!(row.get_i64(1), Some(id));
                    assert!(matches!((&row.values()[3], id), (Value::Null, 4) | (Value::Integer(-4), 5)));
                    assert!(matches!(stmt.step().unwrap(), StepResult::Done));
                    stmt.reset().unwrap();
                }
                stmt.bind(1, Value::Integer(7)).unwrap();
                assert!(matches!(stmt.step().unwrap(), StepResult::Done));
                stmt.reset().unwrap();
                stmt.finalize().unwrap();
            }
        }
        assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
    }
}

#[test]
fn group65_elapsed_modifiers_reset_sqlite_month_overflow_for_floor() {
    use sqliters::{Connection, Value};

    let db = Connection::open_in_memory().unwrap();
    let result = db
        .query(
            "SELECT datetime('2023-02-31','+1 day','floor','subsec'),
                    datetime('2023-02-31','floor','+1 hour','floor','subsec'),
                    datetime('2023-02-31','ceiling','+1 hour','floor','subsec'),
                    datetime('-0001-02-31','+1 day','floor','subsec')",
            &[],
        )
        .unwrap();
    assert_eq!(
        result.rows[0].values(),
        [
            Value::Text("2023-03-04 00:00:00.000".into()),
            Value::Text("2023-02-28 01:00:00.000".into()),
            Value::Text("2023-03-03 01:00:00.000".into()),
            Value::Text("-0001-03-04 00:00:00.000".into()),
        ]
    );
}

#[test]
fn group65_stock_minmax_group_preserves_covering_two_descending_key_equality() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA encoding='{encoding}'; PRAGMA foreign_keys=ON;
             CREATE TABLE parent(id INTEGER PRIMARY KEY); INSERT INTO parent VALUES(0),(1);
             CREATE TABLE fact(id INTEGER PRIMARY KEY,grp INTEGER REFERENCES parent(id),b,memo TEXT);
             INSERT INTO fact VALUES(1,0,NULL,'first'),(2,1,-4.0,'real-min'),(3,1,5,'int-max'),
                                    (4,0,NULL,'middle'),(5,1,-4,'int-min'),(6,1,5.0,'real-max'),
                                    (7,0,NULL,'last');
             CREATE INDEX fact_group_cover ON fact(grp DESC,b DESC,memo ASC);"
        )).unwrap();
        for direction in ["ASC", "DESC"] {
            let sql = format!("SELECT grp,id,memo,max(b) FROM fact WHERE grp=?1 GROUP BY grp ORDER BY grp {direction}");
            for legacy in [false, true] {
                let mut stmt = if legacy { db.prepare_v1(&sql) } else { db.prepare(&sql) }.unwrap();
                for (key, group, id) in [
                    (Value::Integer(0), 0, 4),
                    (Value::Real(1.0), 1, 3),
                    (Value::Text("0".into()), 0, 4),
                ] {
                    stmt.bind(1, key).unwrap();
                    let StepResult::Row(row) = stmt.step().unwrap() else { panic!("expected group row") };
                    assert_eq!(row.get_i64(0), Some(group));
                    assert_eq!(row.get_i64(1), Some(id));
                    assert!(matches!((&row.values()[3], id), (Value::Null, 4) | (Value::Integer(5), 3)));
                    assert!(matches!(stmt.step().unwrap(), StepResult::Done));
                    stmt.reset().unwrap();
                }
                stmt.clear_bindings().unwrap();
                assert!(matches!(stmt.step().unwrap(), StepResult::Done));
                stmt.reset().unwrap();
                stmt.finalize().unwrap();
            }
        }
        assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
    }
}

#[test]
fn group65_stock_minmax_group_reads_noncovering_equality_prefix_in_index_order() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA encoding='{encoding}'; PRAGMA foreign_keys=ON;
             CREATE TABLE parent(id INTEGER PRIMARY KEY); INSERT INTO parent VALUES(0),(1);
             CREATE TABLE fact(id INTEGER PRIMARY KEY,grp INTEGER REFERENCES parent(id),b,n COLLATE NOCASE,r COLLATE RTRIM,memo TEXT);
             INSERT INTO fact VALUES(1,0,NULL,NULL,NULL,'first'),(2,1,-4.0,5,-4.0,'real-min'),(3,1,5,-8.0,9.0,'int-max'),
                                    (4,0,NULL,NULL,NULL,'middle'),(5,1,-4,-8,9,'table-extreme'),(6,1,5.0,5,5,'real-max'),
                                    (7,0,NULL,NULL,NULL,'last');
             CREATE INDEX fact_group_pair ON fact(grp ASC,b ASC);"
        )).unwrap();
        for (aggregate, id, memo) in [("min(b)", 2, "real-min"), ("min(n)", 5, "table-extreme"), ("max(r)", 5, "table-extreme")] {
            for direction in ["ASC", "DESC"] {
                let sql = format!("SELECT grp,id,memo,{aggregate} FROM fact WHERE grp=?1 GROUP BY grp ORDER BY grp {direction}");
                for legacy in [false, true] {
                    let mut stmt = if legacy { db.prepare_v1(&sql) } else { db.prepare(&sql) }.unwrap();
                    for (key, group, rowid, note) in [
                        (Value::Integer(0), 0, 7, "last"),
                        (Value::Real(1.0), 1, id, memo),
                        (Value::Text("0".into()), 0, 7, "last"),
                    ] {
                        stmt.bind(1, key).unwrap();
                        let StepResult::Row(row) = stmt.step().unwrap() else { panic!("expected group row") };
                        assert_eq!(row.get_i64(0), Some(group));
                        assert_eq!(row.get_i64(1), Some(rowid));
                        assert_eq!(row.values()[2], Value::Text(note.into()));
                        match (&row.values()[3], group, aggregate) {
                            (Value::Null, 0, _) | (Value::Integer(-8), 1, "min(n)")
                                | (Value::Integer(9), 1, "max(r)") => {}
                            (Value::Real(value), 1, "min(b)") => assert_eq!(value.to_bits(), (-4.0_f64).to_bits()),
                            value => panic!("unexpected group row aggregate: {value:?}"),
                        }
                        assert!(matches!(stmt.step().unwrap(), StepResult::Done));
                        stmt.reset().unwrap();
                    }
                    stmt.clear_bindings().unwrap();
                    assert!(matches!(stmt.step().unwrap(), StepResult::Done));
                    stmt.reset().unwrap();
                    stmt.finalize().unwrap();
                }
            }
        }
        assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
    }
}

#[test]
fn group65_period_start_preserves_sqlite_pending_floor() {
    let db = Connection::open_in_memory().unwrap();
    for (arguments, expected) in [
        ("'2023-02-31','start of month','floor','subsec'", "2023-01-29 00:00:00.000"),
        ("'2023-02-31 13:14:15.123+02:00','start of month','floor','subsec'", "2023-02-26 00:00:00.000"),
        ("'2023-02-31','floor','start of month','floor','subsec'", "2023-01-29 00:00:00.000"),
        ("'-0001-02-31','start of year','floor','subsec'", "-0002-12-29 00:00:00.000"),
        ("'24:00','start of day','floor','subsec'", "2000-01-01 00:00:00.000"),
        ("'00:15:30.5+01:00','start of day','floor','subsec'", "2000-01-01 00:00:00.000"),
        ("2451544.5,'start of day','floor','subsec'", "2000-01-01 00:00:00.000"),
    ] {
        let sql = format!("SELECT datetime({arguments}), strftime('%F %H:%M:%f',{arguments})");
        let result = db.query(&sql, &[]).unwrap();
        assert_eq!(result.rows[0].get_str(0), Some(expected), "{sql}");
        let strftime_expected = expected.strip_prefix("-0").map_or_else(
            || expected.to_owned(),
            |digits| format!("-{digits}"),
        );
        assert_eq!(result.rows[0].get_str(1), Some(strftime_expected.as_str()), "{sql}");
    }
}

#[test]
fn group65_stock_minmax_group_preserves_noncovering_descending_equality_prefix() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA encoding='{encoding}'; PRAGMA foreign_keys=ON;
             CREATE TABLE parent(id INTEGER PRIMARY KEY); INSERT INTO parent VALUES(0),(1);
             CREATE TABLE fact(id INTEGER PRIMARY KEY,grp INTEGER REFERENCES parent(id),b,n COLLATE NOCASE,r COLLATE RTRIM,memo TEXT);
             INSERT INTO fact VALUES(1,0,NULL,NULL,NULL,'first'),(2,1,-4.0,5,-4.0,'real-min'),(3,1,5,-8.0,9.0,'table-extreme'),
                                    (4,0,NULL,NULL,NULL,'middle'),(5,1,-4,-8,9,'int-min'),(6,1,5.0,5,5,'real-max'),
                                    (7,0,NULL,NULL,NULL,'last');
             CREATE INDEX fact_group_pair ON fact(grp ASC,b DESC);"
        )).unwrap();
        for (aggregate, id, memo, number) in [
            ("min(b)", 2, "real-min", -4.0_f64),
            ("min(n)", 3, "table-extreme", -8.0_f64),
            ("max(r)", 3, "table-extreme", 9.0_f64),
        ] {
            for direction in ["ASC", "DESC"] {
                let sql = format!("SELECT grp,id,memo,{aggregate} FROM fact WHERE grp=?1 GROUP BY grp ORDER BY grp {direction}");
                for legacy in [false, true] {
                    let mut stmt = if legacy { db.prepare_v1(&sql) } else { db.prepare(&sql) }.unwrap();
                    for (key, group, rowid, note) in [
                        (Value::Integer(0), 0, 7, "last"),
                        (Value::Real(1.0), 1, id, memo),
                        (Value::Text("0".into()), 0, 7, "last"),
                    ] {
                        stmt.bind(1, key).unwrap();
                        let StepResult::Row(row) = stmt.step().unwrap() else { panic!("expected group row") };
                        assert_eq!(row.get_i64(0), Some(group));
                        assert_eq!(row.get_i64(1), Some(rowid));
                        assert_eq!(row.values()[2], Value::Text(note.into()));
                        match (&row.values()[3], group) {
                            (Value::Null, 0) => {}
                            (Value::Real(value), 1) => assert_eq!(value.to_bits(), number.to_bits()),
                            value => panic!("unexpected group row aggregate: {value:?}"),
                        }
                        assert!(matches!(stmt.step().unwrap(), StepResult::Done));
                        stmt.reset().unwrap();
                    }
                    stmt.clear_bindings().unwrap();
                    assert!(matches!(stmt.step().unwrap(), StepResult::Done));
                    stmt.reset().unwrap();
                    stmt.finalize().unwrap();
                }
            }
        }
        assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
    }
}

#[test]
fn group65_stock_minmax_group_handles_noncovering_descending_group_equality() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA encoding='{encoding}'; PRAGMA foreign_keys=ON;
             CREATE TABLE parent(id INTEGER PRIMARY KEY); INSERT INTO parent VALUES(0),(1),(2);
             CREATE TABLE fact(id INTEGER PRIMARY KEY,grp INTEGER REFERENCES parent(id),b,n COLLATE NOCASE,memo TEXT);
             INSERT INTO fact VALUES(1,0,NULL,NULL,'first'),(2,1,-4.0,5,'real-min'),(3,1,5,-8.0,'int-max'),
                                    (4,0,NULL,NULL,'middle'),(5,1,-4,-8,'table-extreme'),(6,1,5.0,5,'real-max'),
                                    (7,0,NULL,NULL,'last'),(8,2,8,-77,'other-group');
             CREATE INDEX fact_group_pair ON fact(grp DESC,b ASC);"
        )).unwrap();
        for direction in ["ASC", "DESC"] {
            let sql = format!("SELECT grp,id,memo,min(n) FROM fact WHERE grp=?1 GROUP BY grp ORDER BY grp {direction}");
            for legacy in [false, true] {
                let mut stmt = if legacy { db.prepare_v1(&sql) } else { db.prepare(&sql) }.unwrap();
                for (key, group, rowid, note, extreme) in [
                    (Value::Integer(0), 0, 7, "last", Value::Null),
                    (Value::Integer(2), 2, 8, "other-group", Value::Integer(-77)),
                    (Value::Real(1.0), 1, 5, "table-extreme", Value::Integer(-8)),
                    (Value::Text("0".into()), 0, 7, "last", Value::Null),
                ] {
                    stmt.bind(1, key).unwrap();
                    let StepResult::Row(row) = stmt.step().unwrap() else { panic!("expected group row") };
                    assert_eq!(row.get_i64(0), Some(group));
                    assert_eq!(row.get_i64(1), Some(rowid));
                    assert_eq!(row.values()[2], Value::Text(note.into()));
                    assert!(matches!((&row.values()[3], &extreme),
                        (Value::Null, Value::Null) | (Value::Integer(-77), Value::Integer(-77))
                        | (Value::Integer(-8), Value::Integer(-8))));
                    assert!(matches!(stmt.step().unwrap(), StepResult::Done));
                    stmt.reset().unwrap();
                }
                stmt.clear_bindings().unwrap();
                assert!(matches!(stmt.step().unwrap(), StepResult::Done));
                stmt.reset().unwrap();
                stmt.finalize().unwrap();
            }
        }
        assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
    }
}

#[test]
fn group65_integer_calendar_shifts_preserve_sqlite_floor_state() {
    let db = Connection::open_in_memory().unwrap();
    for (arguments, date, strftime) in [
        ("'2023-01-31','+1 month','floor'", "2023-02-28 00:00:00", "2023-02-28 00:00:00.000"),
        ("'2023-02-31','+1 month','floor','subsec'", "2023-03-31 00:00:00.000", "2023-03-31 00:00:00.000"),
        ("'2023-02-31T23:59:59.9995+02:00','+1 month','floor','subsec'", "2023-04-03 21:59:59.999", "2023-04-03 21:59:59.999"),
        ("'-0001-02-31','+1 month','floor','subsec'", "-0001-03-31 00:00:00.000", "-001-03-31 00:00:00.000"),
        ("'9999-12-31T23:59:59.999','-1 month','floor','floor','subsec'", "9999-11-29 23:59:59.999", "9999-11-29 23:59:59.999"),
        ("2451544.5,'+1 month','floor','subsec'", "2000-02-01 00:00:00.000", "2000-02-01 00:00:00.000"),
    ] {
        let sql = format!("SELECT datetime({arguments}), strftime('%F %H:%M:%f',{arguments})");
        let result = db.query(&sql, &[]).unwrap();
        assert_eq!(result.rows[0].get_str(0), Some(date), "{sql}");
        assert_eq!(result.rows[0].get_str(1), Some(strftime), "{sql}");
    }
}

#[test]
fn group65_stock_minmax_group_handles_noncovering_two_descending_key_equality() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA encoding='{encoding}'; PRAGMA foreign_keys=ON;
             CREATE TABLE parent(id INTEGER PRIMARY KEY); INSERT INTO parent VALUES(0),(1),(2);
             CREATE TABLE fact(id INTEGER PRIMARY KEY,grp INTEGER REFERENCES parent(id),b,r COLLATE RTRIM,memo TEXT);
             INSERT INTO fact VALUES(1,0,NULL,NULL,'first'),(2,1,-4.0,-4.0,'real-min'),(3,1,5,9.0,'table-extreme'),
                                    (4,0,NULL,NULL,'middle'),(5,1,-4,9,'int-min'),(6,1,5.0,5,'real-max'),
                                    (7,0,NULL,NULL,'last'),(8,2,8,77,'other-group');
             CREATE INDEX fact_group_pair ON fact(grp DESC,b DESC);"
        )).unwrap();
        for direction in ["ASC", "DESC"] {
            let sql = format!("SELECT grp,id,memo,max(r) FROM fact WHERE grp=?1 GROUP BY grp ORDER BY grp {direction}");
            for legacy in [false, true] {
                let mut stmt = if legacy { db.prepare_v1(&sql) } else { db.prepare(&sql) }.unwrap();
                for (key, group, rowid, note) in [
                    (Value::Integer(0), 0, 7, "last"),
                    (Value::Integer(2), 2, 8, "other-group"),
                    (Value::Real(1.0), 1, 3, "table-extreme"),
                    (Value::Text("0".into()), 0, 7, "last"),
                ] {
                    stmt.bind(1, key).unwrap();
                    let StepResult::Row(row) = stmt.step().unwrap() else { panic!("expected group row") };
                    assert_eq!(row.get_i64(0), Some(group));
                    assert_eq!(row.get_i64(1), Some(rowid));
                    assert_eq!(row.values()[2], Value::Text(note.into()));
                    match (&row.values()[3], group) {
                        (Value::Null, 0) | (Value::Integer(77), 2) => {}
                        (Value::Real(value), 1) => assert_eq!(value.to_bits(), 9.0_f64.to_bits()),
                        value => panic!("unexpected group aggregate: {value:?}"),
                    }
                    assert!(matches!(stmt.step().unwrap(), StepResult::Done));
                    stmt.reset().unwrap();
                }
                stmt.clear_bindings().unwrap();
                assert!(matches!(stmt.step().unwrap(), StepResult::Done));
                stmt.reset().unwrap();
                stmt.finalize().unwrap();
            }
        }
        assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
    }
}

#[test]
fn group65_fractional_calendar_shifts_round_like_sqlite_before_floor() {
    let db = Connection::open_in_memory().unwrap();
    for (arguments, date, strftime) in [
        ("'2023-01-31','+1.5 months','floor','subsec'", "2023-03-15 00:00:00.000", "2023-03-15 00:00:00.000"),
        ("'2023-01-31','-1.5 months','ceiling','subsec'", "2022-12-16 00:00:00.000", "2022-12-16 00:00:00.000"),
        ("'2023-01-31','+0.0000000003 months','floor','subsec'", "2023-01-31 00:00:00.001", "2023-01-31 00:00:00.001"),
        ("'2023-01-31','-0.0000000003 months','floor','subsec'", "2023-01-30 23:59:59.999", "2023-01-30 23:59:59.999"),
        ("'2023-01-31','auto','+1e-10 years','floor','subsec'", "2023-01-31 00:00:00.003", "2023-01-31 00:00:00.003"),
        ("'-0001-02-31','+1.5 months','floor','subsec'", "-0001-04-15 00:00:00.000", "-001-04-15 00:00:00.000"),
    ] {
        let sql = format!("SELECT datetime({arguments}), strftime('%F %H:%M:%f',{arguments})");
        let result = db.query(&sql, &[]).unwrap();
        assert_eq!(result.rows[0].get_str(0), Some(date), "{sql}");
        assert_eq!(result.rows[0].get_str(1), Some(strftime), "{sql}");
    }
}

#[test]
fn group65_stock_minmax_group_uses_partial_covering_index_only_for_proven_equality() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA encoding='{encoding}'; PRAGMA foreign_keys=ON;
             CREATE TABLE parent(id INTEGER PRIMARY KEY); INSERT INTO parent VALUES(0),(1);
             CREATE TABLE fact(id INTEGER PRIMARY KEY,grp INTEGER REFERENCES parent(id),b,memo TEXT);
             INSERT INTO fact VALUES(1,0,NULL,'first'),(2,1,-4.0,'real-min'),(3,1,5,'int-max'),
                                    (4,0,NULL,'middle'),(5,1,-4,'int-min'),(6,1,5.0,'real-max'),
                                    (7,0,NULL,'last'),(8,NULL,-9.0,'null-key-real'),(9,NULL,-9,'null-key-integer');
             CREATE INDEX fact_group_cover ON fact(grp ASC,b ASC,memo ASC) WHERE grp IS NOT NULL;"
        )).unwrap();
        for direction in ["ASC", "DESC"] {
            let sql = format!("SELECT grp,id,memo,min(b) FROM fact WHERE grp=?1 GROUP BY grp ORDER BY grp {direction}");
            for legacy in [false, true] {
                let mut stmt = if legacy { db.prepare_v1(&sql) } else { db.prepare(&sql) }.unwrap();
                for (key, group, id, note) in [
                    (Value::Integer(0), 0, 4, "middle"),
                    (Value::Real(1.0), 1, 5, "int-min"),
                    (Value::Text("0".into()), 0, 4, "middle"),
                ] {
                    stmt.bind(1, key).unwrap();
                    let StepResult::Row(row) = stmt.step().unwrap() else { panic!("expected group row") };
                    assert_eq!(row.get_i64(0), Some(group));
                    assert_eq!(row.get_i64(1), Some(id));
                    assert_eq!(row.values()[2], Value::Text(note.into()));
                    assert!(matches!((&row.values()[3], group), (Value::Null, 0) | (Value::Integer(-4), 1)));
                    assert!(matches!(stmt.step().unwrap(), StepResult::Done));
                    stmt.reset().unwrap();
                }
                stmt.bind(1, Value::Null).unwrap();
                assert!(matches!(stmt.step().unwrap(), StepResult::Done));
                stmt.reset().unwrap();
                stmt.finalize().unwrap();
            }
        }
        for predicate in ["grp IS NULL", "grp IS ?1"] {
            let sql = format!("SELECT grp,id,memo,min(b) FROM fact WHERE {predicate} GROUP BY grp ORDER BY grp");
            let binds = if predicate.ends_with("?1") { &[Value::Null][..] } else { &[] };
            let result = db.query(&sql, binds).unwrap();
            assert_eq!(result.rows.len(), 1);
            assert_eq!(result.rows[0].get_i64(1), Some(8));
            assert!(matches!(&result.rows[0].values()[3], Value::Real(v) if v.to_bits() == (-9.0_f64).to_bits()));
        }
        assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
    }
}

#[test]
fn group65_elapsed_and_calendar_modifiers_apply_sqlite_floor_in_order() {
    let db = Connection::open_in_memory().unwrap();
    for (arguments, expected) in [
        ("'2023-01-31','+1 month','+1 day','floor','subsec'", "2023-03-04 00:00:00.000"),
        ("'2023-01-31','+1 day','+1 month','floor','subsec'", "2023-03-01 00:00:00.000"),
        ("'2023-01-31','start of day','+1 months','floor','subsec'", "2023-02-28 00:00:00.000"),
        ("'2023-01-31','+1 months','floor','+1 day','floor','subsec'", "2023-03-01 00:00:00.000"),
        ("'2023-02-31','+1 months','start of month','floor','subsec'", "2023-03-01 00:00:00.000"),
        ("'2023-02-31','auto','+1 hour','start of day','+1 month','floor','subsec'", "2023-04-03 00:00:00.000"),
        ("'00:15:30.5+01:00','+1 months','start of month','floor','subsec'", "2000-01-01 00:00:00.000"),
    ] {
        let sql = format!("SELECT datetime({arguments}), strftime('%F %H:%M:%f',{arguments})");
        let result = db.query(&sql, &[]).unwrap();
        assert_eq!(result.rows[0].get_str(0), Some(expected), "{sql}");
        assert_eq!(result.rows[0].get_str(1), Some(expected), "{sql}");
    }
}

#[test]
fn group65_stock_minmax_group_reads_table_rows_for_partial_equality_prefix() {
    for (keys, null_id, tied_id, tied) in [
        ("grp ASC,b ASC", 7, 2, Value::real(-4.0)),
        ("grp ASC,b ASC,memo ASC", 4, 5, Value::Integer(-4)),
    ] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA foreign_keys=ON;
             CREATE TABLE parent(id INTEGER PRIMARY KEY); INSERT INTO parent VALUES(0),(1);
             CREATE TABLE fact(id INTEGER PRIMARY KEY,grp INTEGER REFERENCES parent(id),b,n,memo TEXT);
             INSERT INTO fact VALUES(1,0,NULL,NULL,'first'),(2,1,-4.0,-4.0,'real-min'),
                                    (3,1,5,5,'int-max'),(4,0,NULL,NULL,'middle'),
                                    (5,1,-4,-4,'int-min'),(6,1,5.0,5.0,'real-max'),
                                    (7,0,NULL,NULL,'last'),(8,NULL,-9.0,-9.0,'null-key');
             CREATE INDEX fact_group ON fact({keys}) WHERE grp IS NOT NULL;"
        )).unwrap();
        let rows = db.query(
            "SELECT grp,id,memo,min(n) FROM fact WHERE grp=0 GROUP BY grp ORDER BY grp",
            &[],
        ).unwrap().rows;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].get_i64(1), Some(null_id));
        assert_eq!(rows[0].values()[3], Value::Null);

        for direction in ["ASC", "DESC"] {
            let sql = format!("SELECT grp,id,memo,min(n) FROM fact WHERE grp=?1 GROUP BY grp ORDER BY grp {direction}");
            for legacy in [false, true] {
                let mut stmt = if legacy { db.prepare_v1(&sql) } else { db.prepare(&sql) }.unwrap();
                stmt.bind(1, Value::Real(1.0)).unwrap();
                let StepResult::Row(row) = stmt.step().unwrap() else { panic!("expected group row") };
                assert_eq!(row.get_i64(1), Some(tied_id));
                assert_eq!(row.values()[3], tied);
                assert!(matches!(stmt.step().unwrap(), StepResult::Done));
                stmt.reset().unwrap();
                stmt.bind(1, Value::Null).unwrap();
                assert!(matches!(stmt.step().unwrap(), StepResult::Done));
                stmt.reset().unwrap();
                stmt.finalize().unwrap();
            }
        }
        for predicate in ["grp IS NULL", "grp IS ?1"] {
            let sql = format!("SELECT grp,id,memo,min(n) FROM fact WHERE {predicate} GROUP BY grp ORDER BY grp");
            let binds = if predicate.ends_with("?1") { &[Value::Null][..] } else { &[] };
            let result = db.query(&sql, binds).unwrap();
            assert_eq!(result.rows.len(), 1);
            assert_eq!(result.rows[0].get_i64(1), Some(8));
            assert_eq!(result.rows[0].values()[3], Value::real(-9.0));
        }
        assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
    }
}

#[test]
fn group65_positional_clock_modifiers_keep_sqlite_floor_state() {
    let db = Connection::open_in_memory().unwrap();
    for (arguments, expected) in [
        ("'2023-02-31','+01:02','floor','subsec'", "2023-02-28 01:02:00.000"),
        ("'2023-02-31','-01:15','floor','subsec'", "2023-02-27 22:45:00.000"),
        ("'2023-02-31','floor','+01:02','floor','subsec'", "2023-02-25 01:02:00.000"),
        ("'2023-02-31','+24:00','floor','subsec'", "2023-02-28 00:00:00.000"),
        ("'2023-02-31','+15:35:55.9995','floor','subsec'", "2023-02-28 15:35:55.999"),
        ("'2023-02-31','+1 month','-01:02:03.456','floor','subsec'", "2023-03-30 22:57:56.544"),
    ] {
        let sql = format!("SELECT datetime({arguments}), strftime('%F %H:%M:%f',{arguments})");
        let result = db.query(&sql, &[]).unwrap();
        assert_eq!(result.rows[0].get_str(0), Some(expected), "{sql}");
        assert_eq!(result.rows[0].get_str(1), Some(expected), "{sql}");
    }
}

#[test]
fn group65_stock_minmax_group_reads_table_for_full_three_key_equality_prefix() {
    for leading in ["ASC", "DESC"] {
        for trailing in ["ASC", "DESC"] {
            let db = Connection::open_in_memory().unwrap();
            db.execute_batch(&format!(
                "PRAGMA foreign_keys=ON;
                 CREATE TABLE parent(id INTEGER PRIMARY KEY); INSERT INTO parent VALUES(0),(1);
                 CREATE TABLE fact(id INTEGER PRIMARY KEY,grp INTEGER REFERENCES parent(id),b,n,r,memo TEXT);
                 INSERT INTO fact VALUES(1,0,NULL,NULL,NULL,'first'),(2,1,-10,-4.0,5.0,'real'),
                                        (3,1,10,-4,5,'integer'),(4,0,NULL,NULL,NULL,'middle'),
                                        (7,0,NULL,NULL,NULL,'last');
                 CREATE INDEX fact_group ON fact(grp {leading},b {trailing},memo ASC);"
            )).unwrap();
            let (expected_id, min, max) = if trailing == "ASC" {
                (2, Value::real(-4.0), Value::real(5.0))
            } else {
                (3, Value::Integer(-4), Value::Integer(5))
            };
            for (aggregate, expected) in [("min(n)", min), ("max(r)", max)] {
                for direction in ["ASC", "DESC"] {
                    let literal = format!("SELECT grp,id,memo,{aggregate} FROM fact WHERE grp=0 GROUP BY grp ORDER BY grp {direction}");
                    let result = db.query(&literal, &[]).unwrap();
                    assert_eq!(result.rows.len(), 1);
                    assert_eq!(result.rows[0].get_i64(1), Some(4));
                    assert_eq!(result.rows[0].values()[3], Value::Null);

                    let sql = format!("SELECT grp,id,memo,{aggregate} FROM fact WHERE grp=?1 GROUP BY grp ORDER BY grp {direction}");
                    for legacy in [false, true] {
                        let mut stmt = if legacy { db.prepare_v1(&sql) } else { db.prepare(&sql) }.unwrap();
                        stmt.bind(1, Value::Text("0".into())).unwrap();
                        let StepResult::Row(row) = stmt.step().unwrap() else { panic!("expected NULL group") };
                        assert_eq!(row.get_i64(1), Some(4));
                        assert_eq!(row.values()[3], Value::Null);
                        assert!(matches!(stmt.step().unwrap(), StepResult::Done));
                        stmt.reset().unwrap();

                        stmt.bind(1, Value::Real(1.0)).unwrap();
                        let StepResult::Row(row) = stmt.step().unwrap() else { panic!("expected tied group") };
                        assert_eq!(row.get_i64(1), Some(expected_id));
                        assert_eq!(row.values()[3], expected);
                        assert!(matches!(stmt.step().unwrap(), StepResult::Done));
                        stmt.reset().unwrap();

                        stmt.clear_bindings().unwrap();
                        assert!(matches!(stmt.step().unwrap(), StepResult::Done));
                        stmt.finalize().unwrap();
                    }
                }
            }
            assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
        }
    }
}

#[test]
fn group65_unixepoch_and_julianday_start_sqlite_floor_chains() {
    let db = Connection::open_in_memory().unwrap();
    for (arguments, expected) in [
        ("0,'unixepoch','+1 month','floor','subsec'", "1970-02-01 00:00:00.000"),
        ("0,'unixepoch','+01:02','floor','subsec'", "1970-01-01 01:02:00.000"),
        ("0.125,'unixepoch','+1.25 months','floor','subsec'", "1970-02-08 12:00:00.125"),
        ("1675123200,'unixepoch','+1.25 months','floor','subsec'", "2023-03-07 12:00:00.000"),
        ("2459975.5,'julianday','+1 month','+1 day','floor','subsec'", "2023-03-04 00:00:00.000"),
        ("'2459975.5','julianday','start of day','+1 month','floor','subsec'", "2023-02-28 00:00:00.000"),
        ("'0','julianday','floor','+1 day','floor','subsec'", "-4713-11-25 12:00:00.000"),
    ] {
        let sql = format!("SELECT datetime({arguments}), strftime('%F %H:%M:%f',{arguments})");
        let result = db.query(&sql, &[]).unwrap();
        assert_eq!(result.rows[0].get_str(0), Some(expected), "{sql}");
        assert_eq!(result.rows[0].get_str(1), Some(expected), "{sql}");
    }
    let result = db.query("SELECT datetime(0,'unixepoch','auto','+1 month','floor')", &[]).unwrap();
    assert!(matches!(result.rows[0].values()[0], Value::Null));
}

#[test]
fn group65_stock_minmax_group_scans_covering_descending_leading_key_in_result_order() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(
        "PRAGMA foreign_keys=ON;
         CREATE TABLE parent(id INTEGER PRIMARY KEY); INSERT INTO parent VALUES(0),(1);
         CREATE TABLE fact(id INTEGER PRIMARY KEY,grp INTEGER REFERENCES parent(id),b,memo TEXT);
         INSERT INTO fact VALUES(1,0,NULL,'first'),(2,1,-4.0,'real-min'),(3,1,5,'int-max'),
                                (4,0,NULL,'middle'),(5,1,-4,'int-min'),
                                (6,1,5.0,'real-max'),(7,0,NULL,'last');
         CREATE INDEX fact_group ON fact(grp DESC,b ASC,memo ASC);",
    ).unwrap();

    for (direction, null_id, min_id, min, max_id, max) in [
        ("ASC", 1, 2, Value::real(-4.0), 6, Value::real(5.0)),
        ("DESC", 4, 5, Value::Integer(-4), 3, Value::Integer(5)),
    ] {
        for (aggregate, id, value) in [("min", min_id, min), ("max", max_id, max)] {
            let sql = format!("SELECT grp,id,memo,{aggregate}(b) FROM fact GROUP BY grp ORDER BY grp {direction}");
            for legacy in [false, true] {
                let mut stmt = if legacy { db.prepare_v1(&sql) } else { db.prepare(&sql) }.unwrap();
                let null_group = (0, null_id, Value::Null);
                let tied_group = (1, id, value.clone());
                let expected = if direction == "ASC" {
                    [null_group, tied_group]
                } else {
                    [tied_group, null_group]
                };
                for _ in 0..2 {
                    for (group, rowid, value) in &expected {
                        let StepResult::Row(row) = stmt.step().unwrap() else { panic!("expected group row") };
                        assert_eq!(row.get_i64(0), Some(*group));
                        assert_eq!(row.get_i64(1), Some(*rowid));
                        assert_eq!(&row.values()[3], value);
                    }
                    assert!(matches!(stmt.step().unwrap(), StepResult::Done));
                    stmt.reset().unwrap();
                }
                stmt.finalize().unwrap();
            }
        }
    }
    assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
}

#[test]
fn group65_stock_minmax_group_scans_covering_two_descending_keys_in_result_order() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(
        "PRAGMA foreign_keys=ON;
         CREATE TABLE parent(id INTEGER PRIMARY KEY); INSERT INTO parent VALUES(0),(1);
         CREATE TABLE fact(id INTEGER PRIMARY KEY,grp INTEGER REFERENCES parent(id),b,memo TEXT);
         INSERT INTO fact VALUES(1,0,NULL,'first'),(2,1,-4.0,'real-min'),(3,1,5,'int-max'),
                                (4,0,NULL,'middle'),(5,1,-4,'int-min'),
                                (6,1,5.0,'real-max'),(7,0,NULL,'last');
         CREATE INDEX fact_group ON fact(grp DESC,b DESC,memo ASC);",
    ).unwrap();

    for (direction, null_id, min_id, min, max_id, max) in [
        ("ASC", 1, 2, Value::real(-4.0), 6, Value::real(5.0)),
        ("DESC", 4, 5, Value::Integer(-4), 3, Value::Integer(5)),
    ] {
        for (aggregate, id, value) in [("min", min_id, min), ("max", max_id, max)] {
            let sql = format!("SELECT grp,id,memo,{aggregate}(b) FROM fact GROUP BY grp ORDER BY grp {direction}");
            let null_group = (0, null_id, Value::Null);
            let tied_group = (1, id, value);
            let expected = if direction == "ASC" { [null_group, tied_group] } else { [tied_group, null_group] };
            for legacy in [false, true] {
                let mut stmt = if legacy { db.prepare_v1(&sql) } else { db.prepare(&sql) }.unwrap();
                for (group, rowid, value) in &expected {
                    let StepResult::Row(row) = stmt.step().unwrap() else { panic!("expected group row") };
                    assert_eq!(row.get_i64(0), Some(*group));
                    assert_eq!(row.get_i64(1), Some(*rowid));
                    assert_eq!(&row.values()[3], value);
                }
                assert!(matches!(stmt.step().unwrap(), StepResult::Done));
                stmt.finalize().unwrap();
            }
        }
    }
    assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
}

#[test]
fn group65_weekday_modifier_keeps_sqlite_floor_state_and_wall_time() {
    let db = Connection::open_in_memory().unwrap();
    for (arguments, expected) in [
        ("'2023-02-31','weekday 0','floor','subsec'", "2023-03-02 00:00:00.000"),
        ("'2023-02-31','weekday -2','floor','subsec'", "2023-02-25 00:00:00.000"),
        ("'2023-02-31','weekday -0','floor','subsec'", "2023-02-23 00:00:00.000"),
        ("'2023-02-31','weekday 2e-0','floor','subsec'", "2023-02-25 00:00:00.000"),
        ("'2023-02-31','+1 month','weekday 3','floor','subsec'", "2023-04-05 00:00:00.000"),
        ("'00:15:30.5+01:00','weekday 0','floor','subsec'", "2000-01-02 00:15:30.500"),
    ] {
        let sql = format!("SELECT datetime({arguments}), strftime('%F %H:%M:%f',{arguments})");
        let result = db.query(&sql, &[]).unwrap();
        assert_eq!(result.rows[0].get_str(0), Some(expected), "{sql}");
        assert_eq!(result.rows[0].get_str(1), Some(expected), "{sql}");
    }
    let boundary = db.query(
        "SELECT datetime(0,'julianday','weekday -2','+12 days','floor','subsec'),
                datetime(0,'julianday','weekday -2','+1 month','floor','subsec'),
                datetime(0,'julianday','weekday -2','start of month','+12 days','floor','subsec'),
                datetime('-4713-11-18T12:00:00','+1 month','floor','subsec')",
        &[],
    ).unwrap();
    assert_eq!(boundary.rows[0].get_str(0), Some("-4713-11-30 12:00:00.000"));
    assert!(matches!(boundary.rows[0].values()[1], Value::Null));
    assert!(matches!(boundary.rows[0].values()[2], Value::Null));
    assert_eq!(boundary.rows[0].get_str(3), Some("-4713-12-18 12:00:00.000"));
}

#[test]
fn group65_stock_minmax_group_reads_table_from_descending_value_key_in_result_order() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(
        "PRAGMA foreign_keys=ON;
         CREATE TABLE parent(id INTEGER PRIMARY KEY); INSERT INTO parent VALUES(0),(1);
         CREATE TABLE fact(id INTEGER PRIMARY KEY,grp INTEGER REFERENCES parent(id),b,n,r,memo TEXT);
         INSERT INTO fact VALUES(1,0,NULL,NULL,NULL,'first'),(2,1,-4.0,-4.0,-4.0,'real-min'),
                                (3,1,5,5,5,'int-max'),(4,0,NULL,NULL,NULL,'middle'),
                                (5,1,-4,-4,-4,'int-min'),(6,1,5.0,5.0,5.0,'real-max'),
                                (7,0,NULL,NULL,NULL,'last');
         CREATE INDEX fact_group ON fact(grp ASC,b DESC,memo ASC);",
    ).unwrap();

    for (direction, null_id, min_id, min, max_id, max) in [
        ("ASC", 4, 5, Value::Integer(-4), 3, Value::Integer(5)),
        ("DESC", 1, 2, Value::real(-4.0), 6, Value::real(5.0)),
    ] {
        for (aggregate, id, value) in [("min(n)", min_id, min), ("max(r)", max_id, max)] {
            let sql = format!("SELECT grp,id,memo,{aggregate} FROM fact GROUP BY grp ORDER BY grp {direction}");
            let null_group = (0, null_id, Value::Null);
            let tied_group = (1, id, value);
            let expected = if direction == "ASC" { [null_group, tied_group] } else { [tied_group, null_group] };
            for legacy in [false, true] {
                let mut stmt = if legacy { db.prepare_v1(&sql) } else { db.prepare(&sql) }.unwrap();
                for _ in 0..2 {
                    for (group, rowid, value) in &expected {
                        let StepResult::Row(row) = stmt.step().unwrap() else { panic!("expected group row") };
                        assert_eq!(row.get_i64(0), Some(*group));
                        assert_eq!(row.get_i64(1), Some(*rowid));
                        assert_eq!(&row.values()[3], value);
                    }
                    assert!(matches!(stmt.step().unwrap(), StepResult::Done));
                    stmt.reset().unwrap();
                }
                stmt.finalize().unwrap();
            }
        }
    }
    assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
}

#[test]
fn group65_timezone_modifiers_keep_sqlite_floor_and_subsecond_state() {
    let db = Connection::open_in_memory().unwrap();
    let result = db
        .query(
            "SELECT length(datetime('24:00','utc','floor','subsec')),
                    length(datetime('00:15:30.5+01:00','subsec','utc','floor')),
                    datetime('24:00+00:00','subsec','utc','floor'),
                    datetime('24:00+00:00','utc','start of day','floor','subsec'),
                    round(julianday('2023-02-31T12:34:56Z','localtime')
                        - julianday('2023-02-31T12:34:56Z','localtime','floor'),9)",
            &[],
        )
        .unwrap();
    assert_eq!(result.rows[0].values()[0], Value::Integer(23));
    assert_eq!(result.rows[0].values()[1], Value::Integer(19));
    assert_eq!(result.rows[0].get_str(2), Some("2000-01-02 00:00:00.000"));
    assert_eq!(result.rows[0].get_str(3), Some("2000-01-01 00:00:00.000"));
    assert_eq!(result.rows[0].values()[4], Value::Real(3.0));
}

#[test]
fn group65_stock_minmax_group_reads_table_from_descending_group_key_in_result_order() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(
        "PRAGMA foreign_keys=ON;
         CREATE TABLE parent(id INTEGER PRIMARY KEY); INSERT INTO parent VALUES(0),(1);
         CREATE TABLE fact(id INTEGER PRIMARY KEY,grp INTEGER REFERENCES parent(id),b,n,r,memo TEXT);
         INSERT INTO fact VALUES(1,0,NULL,NULL,NULL,'first'),(2,1,-4.0,-4.0,-4.0,'real-min'),
                                (3,1,5,5,5,'int-max'),(4,0,NULL,NULL,NULL,'middle'),
                                (5,1,-4,-4,-4,'int-min'),(6,1,5.0,5.0,5.0,'real-max'),
                                (7,0,NULL,NULL,NULL,'last');
         CREATE INDEX fact_group ON fact(grp DESC,b ASC,memo ASC);",
    ).unwrap();

    for (direction, null_id, min_id, min, max_id, max) in [
        ("ASC", 1, 2, Value::real(-4.0), 6, Value::real(5.0)),
        ("DESC", 4, 5, Value::Integer(-4), 3, Value::Integer(5)),
    ] {
        for (aggregate, id, value) in [("min(n)", min_id, min), ("max(r)", max_id, max)] {
            let sql = format!("SELECT grp,id,memo,{aggregate} FROM fact GROUP BY grp ORDER BY grp {direction}");
            let null_group = (0, null_id, Value::Null);
            let tied_group = (1, id, value);
            let expected = if direction == "ASC" { [null_group, tied_group] } else { [tied_group, null_group] };
            for legacy in [false, true] {
                let mut stmt = if legacy { db.prepare_v1(&sql) } else { db.prepare(&sql) }.unwrap();
                for _ in 0..2 {
                    for (group, rowid, value) in &expected {
                        let StepResult::Row(row) = stmt.step().unwrap() else { panic!("expected group row") };
                        assert_eq!(row.get_i64(0), Some(*group));
                        assert_eq!(row.get_i64(1), Some(*rowid));
                        assert_eq!(&row.values()[3], value);
                    }
                    assert!(matches!(stmt.step().unwrap(), StepResult::Done));
                    stmt.reset().unwrap();
                }
                stmt.finalize().unwrap();
            }
        }
    }
    assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
}

#[test]
fn group65_stock_minmax_group_reads_table_from_two_descending_keys_in_result_order() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(
        "PRAGMA foreign_keys=ON;
         CREATE TABLE parent(id INTEGER PRIMARY KEY); INSERT INTO parent VALUES(0),(1);
         CREATE TABLE fact(id INTEGER PRIMARY KEY,grp INTEGER REFERENCES parent(id),b,n,r,memo TEXT);
         INSERT INTO fact VALUES(1,0,NULL,NULL,NULL,'first'),(2,1,-4.0,-4.0,-4.0,'real-min'),
                                (3,1,5,5,5,'int-max'),(4,0,NULL,NULL,NULL,'middle'),
                                (5,1,-4,-4,-4,'int-min'),(6,1,5.0,5.0,5.0,'real-max'),
                                (7,0,NULL,NULL,NULL,'last');
         CREATE INDEX fact_group ON fact(grp DESC,b DESC,memo ASC);",
    ).unwrap();

    for (direction, null_id, min_id, min, max_id, max) in [
        ("ASC", 1, 2, Value::real(-4.0), 6, Value::real(5.0)),
        ("DESC", 4, 5, Value::Integer(-4), 3, Value::Integer(5)),
    ] {
        for (aggregate, id, value) in [("min(n)", min_id, min), ("max(r)", max_id, max)] {
            let sql = format!("SELECT grp,id,memo,{aggregate} FROM fact GROUP BY grp ORDER BY grp {direction}");
            let null_group = (0, null_id, Value::Null);
            let tied_group = (1, id, value);
            let expected = if direction == "ASC" { [null_group, tied_group] } else { [tied_group, null_group] };
            for legacy in [false, true] {
                let mut stmt = if legacy { db.prepare_v1(&sql) } else { db.prepare(&sql) }.unwrap();
                for _ in 0..2 {
                    for (group, rowid, value) in &expected {
                        let StepResult::Row(row) = stmt.step().unwrap() else { panic!("expected group row") };
                        assert_eq!(row.get_i64(0), Some(*group));
                        assert_eq!(row.get_i64(1), Some(*rowid));
                        assert_eq!(&row.values()[3], value);
                    }
                    assert!(matches!(stmt.step().unwrap(), StepResult::Done));
                    stmt.reset().unwrap();
                }
                stmt.finalize().unwrap();
            }
        }
    }
    assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
}

#[test]
fn group65_packed_calendar_modifiers_keep_sqlite_floor_and_wall_time() {
    let db = Connection::open_in_memory().unwrap();
    for (arguments, expected) in [
        ("'2023-01-31', 'floor','+0000-01-00','floor','subsec'", "2023-02-28 00:00:00.000"),
        ("'2023-01-31', 'floor','-0000-01-03','floor','subsec'", "2022-12-28 00:00:00.000"),
        ("'2023-01-31', '+0000-01-02 01:30:00.123','start of day','floor','subsec'", "2023-03-02 00:00:00.000"),
        ("'2020-02-29T07:08:09.9Z', '+0000-00-00 24:00','+1 day','floor','subsec'", "2020-03-01 07:08:09.900"),
        ("'00:15:30.5+01:00', '-0000-01-03','floor','floor','subsec'", "1999-11-27 23:15:30.500"),
        ("'00:15:30.5+01:00', '-0000-01-02 00:00:00.125','ceiling','subsec'", "1999-11-28 23:15:30.375"),
    ] {
        let sql = format!("SELECT datetime({arguments}), strftime('%F %H:%M:%f',{arguments})");
        let result = db.query(&sql, &[]).unwrap();
        assert_eq!(result.rows[0].get_str(0), Some(expected), "{sql}");
        assert_eq!(result.rows[0].get_str(1), Some(expected), "{sql}");
    }
    let invalid = db
        .query("SELECT datetime('2023-01-31','+0000-12-00','floor')", &[])
        .unwrap();
    assert!(matches!(invalid.rows[0].values()[0], Value::Null));
}

#[test]
fn group65_composed_calendar_modifiers_use_sqlite_civil_state() {
    let db = Connection::open_in_memory().unwrap();
    for (arguments, datetime, formatted) in [
        ("'2023-02-31 03:04:05.123','weekday -5','start of month'", "2023-03-01 00:00:00", "2023-03-01 00:00.000"),
        ("'2023-02-31 03:04:05.123','+1 month','start of month','subsec'", "2023-03-01 00:00:00.000", "2023-03-01 00:00.000"),
        ("'2023-02-31 03:04:05.123','start of day','+1 month','subsec'", "2023-03-31 00:00:00.000", "2023-03-31 00:00.000"),
        ("'2023-02-31 03:04:05.123','weekday -0','-02:03:04.125','subsec'", "2023-02-26 01:01:00.998", "2023-02-26 01:00.998"),
        ("'2023-02-31 03:04:05.123','start of day','start of month','subsec'", "2023-02-01 00:00:00.000", "2023-02-01 00:00.000"),
        ("'2023-02-31 03:04:05.123','-1 month','+1 year','subsec'", "2024-01-31 03:04:05.123", "2024-01-31 03:05.123"),

    ] {
        let sql = format!("SELECT datetime({arguments}), strftime('%F %H:%f',{arguments})");
        let result = db.query(&sql, &[]).unwrap();
        assert_eq!(result.rows[0].get_str(0), Some(datetime), "{sql}");
        assert_eq!(result.rows[0].get_str(1), Some(formatted), "{sql}");
    }
}

#[test]
fn group65_stock_minmax_group_reads_table_from_two_ascending_keys_in_result_order() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(
        "PRAGMA foreign_keys=ON;
         CREATE TABLE parent(id INTEGER PRIMARY KEY); INSERT INTO parent VALUES(0),(1);
         CREATE TABLE fact(id INTEGER PRIMARY KEY,grp INTEGER REFERENCES parent(id),b,n,r,memo TEXT);
         INSERT INTO fact VALUES(1,0,NULL,NULL,NULL,'first'),(2,1,-4.0,-4.0,-4.0,'real-min'),
                                (3,1,5,5,5,'int-max'),(4,0,NULL,NULL,NULL,'middle'),
                                (5,1,-4,-4,-4,'int-min'),(6,1,5.0,5.0,5.0,'real-max'),
                                (7,0,NULL,NULL,NULL,'last');
         CREATE INDEX fact_group ON fact(grp ASC,b ASC,memo ASC);",
    ).unwrap();

    for (direction, null_id, min_id, min, max_id, max) in [
        ("ASC", 4, 5, Value::Integer(-4), 3, Value::Integer(5)),
        ("DESC", 1, 2, Value::real(-4.0), 6, Value::real(5.0)),
    ] {
        for (aggregate, id, value) in [("min(n)", min_id, min), ("max(r)", max_id, max)] {
            let sql = format!("SELECT grp,id,memo,{aggregate} FROM fact GROUP BY grp ORDER BY grp {direction}");
            let null_group = (0, null_id, Value::Null);
            let tied_group = (1, id, value);
            let expected = if direction == "ASC" { [null_group, tied_group] } else { [tied_group, null_group] };
            for legacy in [false, true] {
                let mut stmt = if legacy { db.prepare_v1(&sql) } else { db.prepare(&sql) }.unwrap();
                for _ in 0..2 {
                    for (group, rowid, value) in &expected {
                        let StepResult::Row(row) = stmt.step().unwrap() else { panic!("expected group row") };
                        assert_eq!(row.get_i64(0), Some(*group));
                        assert_eq!(row.get_i64(1), Some(*rowid));
                        assert_eq!(&row.values()[3], value);
                    }
                    assert!(matches!(stmt.step().unwrap(), StepResult::Done));
                    stmt.reset().unwrap();
                }
                stmt.finalize().unwrap();
            }
        }
    }
    assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
}

#[test]
fn group65_timezone_and_calendar_actions_compose_without_floor() {
    let db = Connection::open_in_memory().unwrap();
    let result = db
        .query(
            "SELECT length(datetime('2023-11-05 01:15:00.5','subsec','utc')),
                    length(datetime('2023-11-05 01:15:00.5','utc','subsec')),
                    length(datetime('2023-11-05 01:15:00.5','weekday -2','utc','subsec')),
                    datetime('24:00+00:00','utc','subsec'),
                    datetime('00:15:30.5+01:00','+01:15','utc','subsec')",
            &[],
        )
        .unwrap();
    assert_eq!(result.rows[0].values()[0], Value::Integer(19));
    assert_eq!(result.rows[0].values()[1], Value::Integer(23));
    assert_eq!(result.rows[0].values()[2], Value::Integer(23));
    assert_eq!(result.rows[0].get_str(3), Some("2000-01-02 00:00:00.000"));
    assert_eq!(result.rows[0].get_str(4), Some("2000-01-01 00:30:30.500"));
}

#[test]
fn group65_single_weekday_and_clock_use_sqlite_civil_state() {
    let db = Connection::open_in_memory().unwrap();
    for (arguments, datetime, formatted) in [
        ("'2023-02-31 03:04:05.123','weekday -0'", "2023-02-26 03:04:05", "2023-02-26 03:05.123"),
        ("'2023-02-31 03:04:05.123','weekday 2e-0','subsec'", "2023-02-28 03:04:05.123", "2023-02-28 03:05.123"),
        ("'2023-02-31 03:04:05.123','+01:30','subsec'", "2023-03-03 04:34:05.123", "2023-03-03 04:05.123"),
        ("'2023-04-31T12:13:14.999Z','+01:30'", "2023-05-01 13:43:14", "2023-05-01 13:14.999"),
        ("'2023-04-31T12:13:14.999Z','+24:00'", "2023-05-01 12:13:14", "2023-05-01 12:14.999"),
        ("'00:15:30.5+01:00','weekday -0','subsec'", "1999-12-26 00:15:30.500", "1999-12-26 00:30.500"),

    ] {
        let sql = format!("SELECT datetime({arguments}), strftime('%F %H:%f',{arguments})");
        let result = db.query(&sql, &[]).unwrap();
        assert_eq!(result.rows[0].get_str(0), Some(datetime), "{sql}");
        assert_eq!(result.rows[0].get_str(1), Some(formatted), "{sql}");
    }
}

#[test]
fn group65_stock_scalar_minmax_retains_last_null_row_from_full_equality_prefix() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(
        "PRAGMA foreign_keys=ON;
         CREATE TABLE parent(id INTEGER PRIMARY KEY); INSERT INTO parent VALUES(0),(1);
         CREATE TABLE fact(id INTEGER PRIMARY KEY,grp INTEGER REFERENCES parent(id),b,n,memo TEXT);
         INSERT INTO fact VALUES(1,0,NULL,NULL,'first'),(2,1,-4.0,-4.0,'real'),
                                (3,0,NULL,NULL,'middle'),(4,1,-4,-4,'integer'),
                                (5,0,NULL,NULL,'last');
         CREATE INDEX fact_group ON fact(grp ASC,b ASC,memo ASC) WHERE grp IS NOT NULL;",
    ).unwrap();
    for aggregate in ["min(n)", "max(n)", "min(b COLLATE NOCASE)", "max(b COLLATE RTRIM)"] {
        let template = format!("SELECT id,memo,{aggregate} FROM fact WHERE grp=?1");
        let literal = db.query(&template.replace("?1", "0"), &[]).unwrap();
        assert_eq!(literal.rows[0].values(), &[Value::Integer(3), Value::Text("middle".into()), Value::Null]);
        for legacy in [false, true] {
            let mut stmt = if legacy { db.prepare_v1(&template) } else { db.prepare(&template) }.unwrap();
            for (key, expected) in [
                (0, [Value::Integer(3), Value::Text("middle".into()), Value::Null]),
                (1, [Value::Integer(4), Value::Text("integer".into()), Value::Integer(-4)]),
                (7, [Value::Null, Value::Null, Value::Null]),
            ] {
                stmt.bind(1, Value::Integer(key)).unwrap();
                let StepResult::Row(row) = stmt.step().unwrap() else { panic!("expected scalar aggregate row") };
                assert_eq!(row.values(), &expected);
                assert!(matches!(stmt.step().unwrap(), StepResult::Done));
                stmt.reset().unwrap();
            }
            stmt.finalize().unwrap();
        }
    }
    assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
}

#[test]
fn group65_single_calendar_shift_and_start_use_sqlite_input_calendar() {
    let db = Connection::open_in_memory().unwrap();
    for (arguments, datetime, formatted) in [
        ("'2023-02-31 03:04:05.123','+1 month','subsec'", "2023-03-31 03:04:05.123", "2023-03-31 03:04:05.123"),
        ("'2023-02-31 03:04:05.123','+1.25 months','subsec'", "2023-04-07 15:04:05.123", "2023-04-07 15:04:05.123"),
        ("'2023-04-31T12:13:14.999Z','+1 month','subsec'", "2023-05-31 12:13:14.999", "2023-05-31 12:13:14.999"),
        ("'00:15:30.5+01:00','start of day','subsec'", "2000-01-01 00:00:00.000", "2000-01-01 00:00:00.000"),
        ("'00:15:30.5+01:00','start of month','subsec'", "2000-01-01 00:00:00.000", "2000-01-01 00:00:00.000"),
        ("'00:15:30.5+01:00','start of year','subsec'", "2000-01-01 00:00:00.000", "2000-01-01 00:00:00.000"),
        ("'00:15:30.5+01:00','-0000-01-02 00:00:00.125','subsec'", "1999-11-28 23:15:30.375", "1999-11-28 23:15:30.375"),
    ] {
        let sql = format!("SELECT datetime({arguments}), strftime('%F %H:%M:%f',{arguments})");
        let result = db.query(&sql, &[]).unwrap();
        assert_eq!(result.rows[0].get_str(0), Some(datetime), "{sql}");
        assert_eq!(result.rows[0].get_str(1), Some(formatted), "{sql}");
    }
}

#[test]
fn group65_stock_scalar_minmax_reprepares_for_small_integer_prefix_class_changes() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(
        "PRAGMA foreign_keys=ON;
         CREATE TABLE parent(id INTEGER PRIMARY KEY); INSERT INTO parent VALUES(0),(1),(2);
         CREATE TABLE fact(id INTEGER PRIMARY KEY,grp INTEGER REFERENCES parent(id),b,n,memo TEXT);
         INSERT INTO fact VALUES(1,0,NULL,NULL,'first'),(2,0,NULL,NULL,'last'),
                                (3,1,3,3,'one'),(4,2,7,7,'two');
         CREATE INDEX fact_group ON fact(grp ASC,b ASC,memo ASC) WHERE grp IS NOT NULL;",
    ).unwrap();
    for slot in ["?", "?1"] {
        let sql = format!("SELECT id,memo,min(n) FROM fact WHERE grp={slot}");
        for legacy in [false, true] {
            let mut stmt = if legacy { db.prepare_v1(&sql) } else { db.prepare(&sql) }.unwrap();
            for (value, id, reprepare) in [
                (Value::Integer(0), Some(2), 1),
                (Value::Integer(0), Some(2), 1),
                (Value::Integer(1), Some(3), 1),
                (Value::Real(1.0), Some(3), 2),
                (Value::Text("1".into()), Some(3), 2),
                (Value::Integer(1), Some(3), 3),
                (Value::Integer(2), Some(4), 4),
            ] {
                stmt.bind(1, value).unwrap();
                let StepResult::Row(row) = stmt.step().unwrap() else { panic!("expected scalar aggregate row") };
                assert_eq!(row.get_i64(0), id);
                assert!(matches!(stmt.step().unwrap(), StepResult::Done));
                assert_eq!(stmt.c_reprepare_status().0, if legacy { 0 } else { reprepare });
                stmt.reset().unwrap();
            }
            stmt.clear_bindings().unwrap();
            let StepResult::Row(row) = stmt.step().unwrap() else { panic!("expected empty scalar aggregate row") };
            assert_eq!(row.values(), &[Value::Null, Value::Null, Value::Null]);
            assert!(matches!(stmt.step().unwrap(), StepResult::Done));
            assert_eq!(stmt.c_reprepare_status().0, if legacy { 0 } else { 5 });
            stmt.finalize().unwrap();
        }
    }
    assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
}

#[test]
fn group65_datetime_blob_inputs_follow_sqlite_text_calendar() {
    let db = Connection::open_in_memory().unwrap();
    for (arguments, datetime, formatted) in [
        ("CAST('2023-01-31' AS BLOB),'+1 day'", "2023-02-01 00:00:00", "2023-02-01 00:00:00.000"),
        ("CAST('2023-01-31' AS BLOB),'+1 month','floor','subsec'", "2023-02-28 00:00:00.000", "2023-02-28 00:00:00.000"),
        ("CAST('2023-02-31 12:34:56.123' AS BLOB),'subsec'", "2023-02-31 12:34:56.123", "2023-02-31 12:34:56.123"),
        ("CAST('00:15:30.5+01:00' AS BLOB),'start of day'", "2000-01-01 00:00:00", "2000-01-01 00:00:00.000"),
        ("CAST('2459975.5' AS BLOB)", "2023-01-31 00:00:00", "2023-01-31 00:00:00.000"),
    ] {
        let sql = format!("SELECT datetime({arguments}), strftime('%F %H:%M:%f',{arguments})");
        let result = db.query(&sql, &[]).unwrap();
        assert_eq!(result.rows[0].get_str(0), Some(datetime), "{sql}");
        assert_eq!(result.rows[0].get_str(1), Some(formatted), "{sql}");
    }
    let invalid = db
        .query("SELECT datetime(CAST('invalid' AS BLOB),'+1 day')", &[])
        .unwrap();
    assert!(matches!(invalid.rows[0].values()[0], Value::Null));
}

#[test]
fn group65_numeric_julian_text_and_values_use_sqlite_modifier_state() {
    let db = Connection::open_in_memory().unwrap();
    for (arguments, datetime, formatted) in [
        ("'2459975.5','+1 day'", "2023-02-01 00:00:00", "2023-02-01 00:00:00.000"),
        ("'2459975.5','-0.25 days','subsec'", "2023-01-30 18:00:00.000", "2023-01-30 18:00:00.000"),
        ("'2459975.5','start of day'", "2023-01-31 00:00:00", "2023-01-31 00:00:00.000"),
        ("'2459975.5','start of month','subsec'", "2023-01-01 00:00:00.000", "2023-01-01 00:00:00.000"),
        ("'2459975.5','floor'", "2023-01-31 00:00:00", "2023-01-31 00:00:00.000"),
        ("2459975.5,'floor'", "2023-01-31 00:00:00", "2023-01-31 00:00:00.000"),
        ("0,'floor'", "-4713-11-24 12:00:00", "-4713-11-24 12:00:00.000"),
        ("'5373484.499990','ceiling','subsec'", "9999-12-31 23:59:59.136", "9999-12-31 23:59:59.136"),
    ] {
        let sql = format!("SELECT datetime({arguments}), strftime('%F %H:%M:%f',{arguments})");
        let result = db.query(&sql, &[]).unwrap();
        assert_eq!(result.rows[0].get_str(0), Some(datetime), "{sql}");
        assert_eq!(result.rows[0].get_str(1), Some(formatted), "{sql}");
    }
}

#[test]
fn group65_stock_minmax_group_reads_rows_outside_unproven_partial_index() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(
        "PRAGMA foreign_keys=ON;
         CREATE TABLE parent(id INTEGER PRIMARY KEY); INSERT INTO parent VALUES(0);
         CREATE TABLE fact(id INTEGER PRIMARY KEY,grp INTEGER REFERENCES parent(id),b,memo TEXT);
         INSERT INTO fact VALUES(1,0,NULL,'first'),(2,0,NULL,'middle'),(3,0,NULL,'last'),
                                (4,NULL,-9.0,'real'),(5,NULL,-9,'integer');
         CREATE INDEX fact_group ON fact(grp ASC,b ASC,memo ASC) WHERE grp IS NOT NULL;",
    ).unwrap();
    let table_group = [Value::Integer(0), Value::Integer(3), Value::Text("last".into()), Value::Null];
    let null_group = [Value::Null, Value::Integer(4), Value::Text("real".into()), Value::real(-9.0)];
    for direction in ["ASC", "DESC"] {
        let sql = format!("SELECT grp,id,memo,min(b) FROM fact GROUP BY grp ORDER BY grp {direction}");
        let expected = if direction == "ASC" { [&null_group, &table_group] } else { [&table_group, &null_group] };
        for legacy in [false, true] {
            let mut stmt = if legacy { db.prepare_v1(&sql) } else { db.prepare(&sql) }.unwrap();
            for _ in 0..2 {
                for values in expected {
                    let StepResult::Row(row) = stmt.step().unwrap() else { panic!("expected group row") };
                    assert_eq!(row.values(), values);
                }
                assert!(matches!(stmt.step().unwrap(), StepResult::Done));
                stmt.reset().unwrap();
            }
            stmt.finalize().unwrap();
        }
    }
    assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
}

#[test]
fn group65_localtime_resets_invalid_raw_julian_state_like_sqlite() {
    let db = Connection::open_in_memory().unwrap();
    let result = db
        .query(
            "SELECT datetime(-1,'localtime') = datetime('2000-01-01','localtime'),
                    length(datetime('-1','subsec','localtime')),
                    datetime(CAST('5373484.5' AS BLOB),'localtime','subsec')
                        = datetime('2000-01-01','localtime','subsec'),
                    datetime(1675123200.25,'localtime','utc','subsec')
                        = datetime('2000-01-01','localtime','utc','subsec')",
            &[],
        )
        .unwrap();
    assert_eq!(result.rows[0].values(), &[Value::Integer(1), Value::Integer(19), Value::Integer(1), Value::Integer(1)]);
}

#[test]
fn group65_utc_resets_invalid_raw_julian_state_like_sqlite() {
    let db = Connection::open_in_memory().unwrap();
    let result = db
        .query(
            "SELECT datetime(-1,'utc') IS datetime(0,'utc'),
                    datetime(CAST('5373484.5' AS BLOB),'utc','localtime','subsec')
                        IS datetime(0,'utc','localtime','subsec'),
                    datetime('1675123200.25','utc','start of day','subsec')
                        IS datetime(0,'utc','start of day','subsec')",
            &[],
        )
        .unwrap();
    assert_eq!(result.rows[0].values(), &[Value::Integer(1), Value::Integer(1), Value::Integer(1)]);
}

#[test]
fn group65_stock_scalar_minmax_uses_probe_direction_and_null_fallback() {
    for (keys, predicate) in [
        ("grp ASC,b ASC,memo ASC", " WHERE grp IS NOT NULL"),
        ("grp ASC,b DESC,memo ASC", ""),
    ] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA foreign_keys=ON;
             CREATE TABLE parent(id INTEGER PRIMARY KEY); INSERT INTO parent VALUES(0),(1);
             CREATE TABLE fact(id INTEGER PRIMARY KEY,grp INTEGER REFERENCES parent(id),b,memo TEXT);
             INSERT INTO fact VALUES(1,0,NULL,'first'),(2,0,NULL,'last'),(3,0,NULL,'middle'),
                                    (4,1,-4.0,'real'),(5,1,-4,'integer'),(6,1,5.0,'wide'),(7,1,5,'small'),
                                    (8,1,NULL,'skip-null');
             CREATE INDEX fact_group ON fact({keys}){predicate};"
        )).unwrap();
        for (name, null_id, extremum_id, extremum) in if keys.contains("b DESC") {
            [("min", 3, 4, Value::real(-4.0)), ("max", 1, 7, Value::Integer(5))]
        } else {
            [("min", 1, 5, Value::Integer(-4)), ("max", 3, 6, Value::real(5.0))]
        } {
            let sql = format!("SELECT id,memo,{name}(b) FROM fact WHERE grp=?1");
            for legacy in [false, true] {
                let mut stmt = if legacy { db.prepare_v1(&sql) } else { db.prepare(&sql) }.unwrap();
                for (group,rowid,want) in [
                    (0, Some(null_id), Value::Null),
                    (1, Some(extremum_id), extremum.clone()),
                    (7, None, Value::Null),
                ] {
                    stmt.bind(1, group).unwrap();
                    let StepResult::Row(row) = stmt.step().unwrap() else { panic!("expected scalar result") };
                    assert_eq!(row.get_i64(0), rowid, "{keys}: {sql}, grp={group}");
                    assert_eq!(row.values()[2], want, "{keys}: {sql}, grp={group}");
                    assert!(matches!(stmt.step().unwrap(), StepResult::Done));
                    stmt.reset().unwrap();
                }
                stmt.finalize().unwrap();
            }
        }
        assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
    }

    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(
        "CREATE TABLE fact(id INTEGER PRIMARY KEY,grp INTEGER,memo TEXT);
         INSERT INTO fact VALUES(1,7,'r'),(2,7,'m'),(3,7,'o');
         CREATE INDEX fact_group ON fact(grp,grp,memo);"
    ).unwrap();
    for name in ["min", "max"] {
        let sql = format!("SELECT id,memo,{name}(grp) FROM fact WHERE grp=7");
        let mut stmt = db.prepare(&sql).unwrap();
        let StepResult::Row(row) = stmt.step().unwrap() else { panic!("expected scalar result") };
        assert_eq!(row.get_i64(0), Some(2));
        assert!(matches!(stmt.step().unwrap(), StepResult::Done));
        stmt.finalize().unwrap();
    }
}

#[test]
fn group65_blob_clock_uses_sqlite_statement_time_and_schema_errors() {
    let db = Connection::open_in_memory().unwrap();
    let rows = db
        .query(
            "SELECT datetime(CAST('now' AS BLOB))=datetime('now'),
                    time(CAST('subsecond' AS BLOB))=time('subsecond'),
                    timediff(CAST('now' AS BLOB),'now')",
            &[],
        )
        .unwrap();
    assert_eq!(rows.rows[0].values()[0], Value::Integer(1));
    assert_eq!(rows.rows[0].values()[1], Value::Integer(1));
    assert_eq!(rows.rows[0].get_str(2), Some("+0000-00-00 00:00:00.000"));

    for (schema, location) in [
        ("CREATE TABLE fact(n,d GENERATED ALWAYS AS (datetime(CAST('now' AS BLOB))) STORED)",
         "a generated column"),
        ("CREATE TABLE fact(n); CREATE INDEX date_index ON fact(datetime(CAST('now' AS BLOB)))",
         "an index"),
        ("CREATE TABLE fact(n); CREATE INDEX date_index ON fact(n) WHERE datetime(CAST('now' AS BLOB)) IS NOT NULL",
         "an index"),
    ] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(schema).unwrap();
        let error = db.execute("INSERT INTO fact(n) VALUES(1)").unwrap_err();
        assert_eq!(error.message, format!("non-deterministic use of datetime() in {location}"));
        let count = db.query("SELECT count(*) FROM fact", &[]).unwrap();
        assert_eq!(count.rows[0].values()[0], Value::Integer(0));
    }
}

#[test]
fn group65_datetime_blob_modifiers_use_sqlite_text_and_schema_state() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!("PRAGMA encoding='{encoding}'"))
            .unwrap();
        for (arguments, datetime, formatted) in [
            (
                "'2023-01-31', CAST('weekday -2' AS BLOB)",
                "2023-01-31 00:00:00",
                "2023-01-31 00:00:00.000",
            ),
            (
                "'2023-01-31', CAST('+1 month' AS BLOB), CAST('floor' AS BLOB), CAST('subsec' AS BLOB)",
                "2023-02-28 00:00:00.000",
                "2023-02-28 00:00:00.000",
            ),
            (
                "'2023-01-31', CAST('auto' AS BLOB), CAST('+1 month' AS BLOB), CAST('floor' AS BLOB)",
                "2023-02-28 00:00:00",
                "2023-02-28 00:00:00.000",
            ),
        ] {
            let sql = format!("SELECT datetime({arguments}), strftime('%F %H:%M:%f',{arguments})");
            let result = db.query(&sql, &[]).unwrap();
            assert_eq!(result.rows[0].get_str(0), Some(datetime), "{encoding} {sql}");
            assert_eq!(result.rows[0].get_str(1), Some(formatted), "{encoding} {sql}");
        }

        db.execute_batch(
            "CREATE TABLE fact(n, d GENERATED ALWAYS AS
                (datetime('2023-01-31', CAST('localtime' AS BLOB))) STORED)",
        )
        .unwrap();
        let error = db.execute("INSERT INTO fact(n) VALUES(1)").unwrap_err();
        assert_eq!(
            error.message,
            "non-deterministic use of datetime() in a generated column"
        );
        let count = db.query("SELECT count(*) FROM fact", &[]).unwrap();
        assert_eq!(count.rows[0].values()[0], Value::Integer(0));
    }
}

#[test]
fn group65_paired_stock_minmax_uses_the_final_accumulator_and_physical_scan_order() {
    for (index, ascending, descending) in [
        ("grp ASC,b ASC,memo ASC);", (9, 10, 6, false, false), (1, 2, 13, true, true)),
        ("grp DESC,b DESC);", (1, 10, 13, false, true), (17, 2, 6, true, false)),
        ("grp ASC,b ASC,memo ASC) WHERE grp IS NOT NULL;",
            (17, 2, 6, true, false), (17, 2, 6, true, false)),
    ] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA foreign_keys=ON;
             CREATE TABLE parent(id INTEGER PRIMARY KEY); INSERT INTO parent VALUES (0),(1);
             CREATE TABLE fact(id INTEGER PRIMARY KEY,grp INTEGER REFERENCES parent(id),b,memo TEXT);
             INSERT INTO fact VALUES
               (1,0,NULL,'null-first'),(9,0,NULL,'null-middle'),(17,0,NULL,'null-last'),
               (2,1,-4.0,'real-min'),(6,1,5,'int-max'),(10,1,-4,'int-min'),
               (13,1,5.0,'real-max'),(16,1,NULL,'number-null');
             CREATE INDEX fact_group ON fact({index}"
        )).unwrap();
        for (order, (null_id, min_id, max_id, min_real, max_real)) in [
            ("ASC", ascending),
            ("DESC", descending),
        ] {
            let min = if min_real { Value::real(-4.0) } else { Value::Integer(-4) };
            let max = if max_real { Value::real(5.0) } else { Value::Integer(5) };
            for (calls, id, first, last) in [
                ("min(b),max(b)", max_id, min.clone(), max.clone()),
                ("max(b),min(b)", min_id, max.clone(), min.clone()),
            ] {
                let sql = format!("SELECT grp,id,memo,{calls} FROM fact GROUP BY grp ORDER BY grp {order}");
                let null_row = (0, null_id, Value::Null, Value::Null);
                let range_row = (1, id, first, last);
                let expected = if order == "ASC" { [null_row, range_row] } else { [range_row, null_row] };
                for legacy in [false, true] {
                    let mut stmt = if legacy { db.prepare_v1(&sql) } else { db.prepare(&sql) }.unwrap();
                    for _ in 0..2 {
                        for (group, id, first, last) in &expected {
                            let StepResult::Row(row) = stmt.step().unwrap() else { panic!("expected group row") };
                            assert_eq!(row.get_i64(0), Some(*group));
                            assert_eq!(row.get_i64(1), Some(*id), "{index} {sql}");
                            assert_eq!(&row.values()[3..], &[first.clone(), last.clone()]);
                        }
                        assert!(matches!(stmt.step().unwrap(), StepResult::Done));
                        stmt.reset().unwrap();
                    }
                    stmt.finalize().unwrap();
                }
            }
        }
        assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
    }
}

#[test]
fn group65_strftime_decodes_blob_format_in_database_encoding() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!("PRAGMA encoding='{encoding}'"))
            .unwrap();
        let result = db
            .query(
                "SELECT
                    strftime(CAST('öl %Y dé' AS BLOB), '2023-01-31 01:34:56.123'),
                    strftime(CAST('%l/%U/%W' AS BLOB), '2023-01-31 01:34:56.123'),
                    strftime(CAST('after %% before %d' AS BLOB), '2023-01-31 01:34:56.123'),
                    strftime(CAST('%Q' AS BLOB), '2023-01-31 01:34:56.123')",
                &[],
            )
            .unwrap();
        let row = &result.rows[0];
        assert_eq!(row.get_str(0), Some("öl 2023 dé"), "{encoding}");
        assert_eq!(row.get_str(1), Some(" 1/05/05"), "{encoding}");
        assert_eq!(row.get_str(2), Some("after % before 31"), "{encoding}");
        assert!(matches!(row.values()[3], Value::Null), "{encoding}");
    }
}

#[test]
fn group65_count_star_does_not_change_the_grouped_min_representative() {
    for (index, ascending, descending) in [
        ("grp ASC,b ASC,memo ASC);", (9, 10, false), (1, 2, true)),
        ("grp DESC,b DESC);", (1, 10, false), (17, 2, true)),
        ("grp ASC,b ASC,memo ASC) WHERE grp IS NOT NULL;", (17, 2, true), (17, 2, true)),
    ] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA foreign_keys=ON;
             CREATE TABLE parent(id INTEGER PRIMARY KEY); INSERT INTO parent VALUES (0),(1);
             CREATE TABLE fact(id INTEGER PRIMARY KEY,grp INTEGER REFERENCES parent(id),b,memo TEXT);
             INSERT INTO fact VALUES
               (1,0,NULL,'null-first'),(9,0,NULL,'null-middle'),(17,0,NULL,'null-last'),
               (2,1,-4.0,'real-min'),(6,1,5,'int-max'),(10,1,-4,'int-min'),
               (13,1,5.0,'real-max'),(16,1,NULL,'number-null');
             CREATE INDEX fact_group ON fact({index}"
        )).unwrap();
        for (order, (null_id, min_id, min_real)) in [("ASC", ascending), ("DESC", descending)] {
            let chosen = if min_real { Value::real(-4.0) } else { Value::Integer(-4) };
            for count_first in [true, false] {
                let (calls, headers) = if count_first {
                    ("count(*) AS entries,min(b) AS low", ["g", "pick", "note", "entries", "low"])
                } else {
                    ("min(b) AS low,count(*) AS entries", ["g", "pick", "note", "low", "entries"])
                };
                let sql = format!(
                    "SELECT grp AS g,id AS pick,memo AS note,{calls} FROM fact GROUP BY grp ORDER BY grp {order}"
                );
                let null_row = (0, null_id, Value::Null, Value::Integer(3));
                let range_row = (1, min_id, chosen.clone(), Value::Integer(5));
                let expected = if order == "ASC" { [null_row, range_row] } else { [range_row, null_row] };
                for legacy in [false, true] {
                    let mut stmt = if legacy { db.prepare_v1(&sql) } else { db.prepare(&sql) }.unwrap();
                    assert_eq!(stmt.column_names(), headers);
                    for _ in 0..2 {
                        for (group, id, min, count) in &expected {
                            let StepResult::Row(row) = stmt.step().unwrap() else { panic!("expected group row") };
                            assert_eq!(row.get_i64(0), Some(*group));
                            assert_eq!(row.get_i64(1), Some(*id), "{index} {sql}");
                            let aggregate_values = if count_first { [count, min] } else { [min, count] };
                            assert_eq!(&row.values()[3], aggregate_values[0]);
                            assert_eq!(&row.values()[4], aggregate_values[1]);
                        }
                        assert!(matches!(stmt.step().unwrap(), StepResult::Done));
                        stmt.reset().unwrap();
                    }
                    stmt.finalize().unwrap();
                }
            }
        }
        assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
    }
}

#[test]
fn group65_strftime_stops_at_first_nul_in_text_or_blob_format() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!("PRAGMA encoding='{encoding}'"))
            .unwrap();
        let result = db
            .query(
                "SELECT
                    strftime('%F' || char(0) || '%Q', '2023-01-31'),
                    strftime(CAST('öl %l/%U/%W' || char(0) || ' suffix' AS BLOB),
                             '2023-01-31 01:34:56.123'),
                    strftime(char(0) || '%F', '2023-01-31'),
                    strftime('%' || char(0) || 'F', '2023-01-31')",
                &[],
            )
            .unwrap();
        let row = &result.rows[0];
        assert_eq!(row.get_str(0), Some("2023-01-31"), "{encoding}");
        assert_eq!(row.get_str(1), Some("öl  1/05/05"), "{encoding}");
        assert_eq!(row.get_str(2), Some(""), "{encoding}");
        assert!(matches!(row.values()[3], Value::Null), "{encoding}");
    }
}

#[test]
fn group65_having_stock_count_filters_after_the_grouped_min_representative() {
    for (index, ascending, descending) in [
        ("grp ASC,b ASC,memo ASC);", (9, 10, false), (1, 2, true)),
        ("grp DESC,b DESC);", (1, 10, false), (9, 2, true)),
        ("grp ASC,b ASC,memo ASC) WHERE grp IS NOT NULL;", (9, 2, true), (9, 2, true)),
    ] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA foreign_keys=ON;
             CREATE TABLE parent(id INTEGER PRIMARY KEY); INSERT INTO parent VALUES (0),(1),(2),(3);
             CREATE TABLE fact(id INTEGER PRIMARY KEY,grp INTEGER REFERENCES parent(id),b,memo TEXT);
             INSERT INTO fact VALUES
               (1,0,NULL,'null-first'),(9,0,NULL,'null-last'),(6,1,7,'one'),
               (2,2,-4.0,'real-min'),(10,2,-4,'int-min'),(13,2,5.0,'real-max');
             CREATE INDEX fact_group ON fact({index}"
        )).unwrap();
        for (order, (null_id, min_id, min_real)) in [("ASC", ascending), ("DESC", descending)] {
            let min = if min_real { Value::real(-4.0) } else { Value::Integer(-4) };
            let mut rows = [
                (0, 2, null_id, Value::Null),
                (1, 1, 6, Value::Integer(7)),
                (2, 3, min_id, min),
            ];
            if order == "DESC" {
                rows.reverse();
            }
            for threshold in [0, 2, 3, 4] {
                let sql = format!("SELECT grp AS g,id AS pick,memo AS note,min(b) AS low
                    FROM fact GROUP BY grp HAVING count(*)>={threshold} ORDER BY grp {order}");
                for legacy in [false, true] {
                    let mut stmt = if legacy { db.prepare_v1(&sql) } else { db.prepare(&sql) }.unwrap();
                    assert_eq!(stmt.column_names(), ["g", "pick", "note", "low"]);
                    for _ in 0..2 {
                        for (group, _, id, min) in rows.iter().filter(|(_, count, _, _)| *count >= threshold) {
                            let StepResult::Row(row) = stmt.step().unwrap() else { panic!("expected group row") };
                            assert_eq!(row.get_i64(0), Some(*group));
                            assert_eq!(row.get_i64(1), Some(*id), "{index} {sql}");
                            assert_eq!(&row.values()[3], min);
                        }
                        assert!(matches!(stmt.step().unwrap(), StepResult::Done));
                        stmt.reset().unwrap();
                    }
                    stmt.finalize().unwrap();
                }
            }
        }
        assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
    }
}

#[test]
fn group65_dates_stop_at_first_nul_when_reading_input_values() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!("PRAGMA encoding='{encoding}'"))
            .unwrap();
        let result = db
            .query(
                "SELECT
                    datetime('2023-01-31' || char(0) || 'suffix', '+1 month', 'floor', 'subsec'),
                    datetime(CAST('00:15:30.5+01:00' || char(0) AS BLOB), 'start of day', 'subsec'),
                    unixepoch(CAST('1675123200' || char(0) || 'suffix' AS BLOB), 'auto'),
                    timediff(CAST('now' || char(0) || 'suffix' AS BLOB), 'now')",
                &[],
            )
            .unwrap();
        let row = &result.rows[0];
        assert_eq!(row.get_str(0), Some("2023-02-28 00:00:00.000"), "{encoding}");
        assert_eq!(row.get_str(1), Some("2000-01-01 00:00:00.000"), "{encoding}");
        assert_eq!(row.values()[2], Value::Integer(1_675_123_200), "{encoding}");
        assert_eq!(row.get_str(3), Some("+0000-00-00 00:00:00.000"), "{encoding}");

        db.execute_batch(
            "CREATE TABLE fact(n, d GENERATED ALWAYS AS
                (datetime(CAST('now' || char(0) || 'suffix' AS BLOB))) STORED)",
        )
        .unwrap();
        let error = db.execute("INSERT INTO fact(n) VALUES(1)").unwrap_err();
        assert_eq!(error.message, "non-deterministic use of datetime() in a generated column");
        let count = db.query("SELECT count(*) FROM fact", &[]).unwrap();
        assert_eq!(count.rows[0].values()[0], Value::Integer(0));
    }
}

#[test]
fn group65_grouped_max_sorts_completed_groups_without_reversing_the_input() {
    for (keys, cover) in [
        ("grp ASC,b ASC,memo ASC);", true),
        ("grp DESC,b DESC);", false),
        ("grp ASC,b ASC,memo ASC) WHERE grp IS NOT NULL;", false),
    ] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA foreign_keys=ON;
             CREATE TABLE parent(id INTEGER PRIMARY KEY); INSERT INTO parent VALUES (0),(1),(2),(3);
             CREATE TABLE fact(id INTEGER PRIMARY KEY,grp INTEGER REFERENCES parent(id),b,memo TEXT);
             INSERT INTO fact VALUES
               (1,0,NULL,'null-first'),(9,0,NULL,'null-last'),(2,1,9.0,'z-real'),
               (10,1,9,'a-int'),(13,1,4,'small'),(4,2,9.0,'second-group'),
               (7,3,NULL,'other-null'),(20,NULL,9.0,'null-key');
             CREATE INDEX fact_group ON fact({keys}"
        )).unwrap();
        for (maximum, group, order) in [
            ("ASC", "ASC", [Some(0), Some(3), None, Some(1), Some(2)]),
            ("ASC", "DESC", [Some(3), Some(0), Some(2), Some(1), None]),
            ("DESC", "ASC", [None, Some(1), Some(2), Some(0), Some(3)]),
            ("DESC", "DESC", [Some(2), Some(1), None, Some(3), Some(0)]),
        ] {
            let sql = format!(
                "SELECT grp AS g,id AS pick,memo AS note,max(b) AS peak FROM fact
                 GROUP BY grp ORDER BY peak {maximum},g {group}"
            );
            for legacy in [false, true] {
                let mut stmt = if legacy { db.prepare_v1(&sql) } else { db.prepare(&sql) }.unwrap();
                assert_eq!(stmt.column_names(), ["g", "pick", "note", "peak"]);
                for _ in 0..2 {
                    for group in order {
                        let (id, peak) = match group {
                            Some(0) => (9, Value::Null),
                            Some(1) if cover => (10, Value::Integer(9)),
                            Some(1) => (2, Value::real(9.0)),
                            Some(2) => (4, Value::real(9.0)),
                            Some(3) => (7, Value::Null),
                            None => (20, Value::real(9.0)),
                            _ => unreachable!(),
                        };
                        let StepResult::Row(row) = stmt.step().unwrap() else { panic!("expected group row") };
                        assert_eq!(row.get_i64(0), group, "{keys} {sql}");
                        assert_eq!(row.get_i64(1), Some(id), "{keys} {sql}");
                        assert_eq!(row.values()[3], peak, "{keys} {sql}");
                    }
                    assert!(matches!(stmt.step().unwrap(), StepResult::Done));
                    stmt.reset().unwrap();
                }
                stmt.finalize().unwrap();
            }
        }
        assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
    }
}

#[test]
fn group65_date_modifiers_stop_at_first_nul_and_preserve_schema_errors() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!("PRAGMA encoding='{encoding}'"))
            .unwrap();
        let result = db
            .query(
                "SELECT
                    datetime('2023-01-31', '+1 month' || char(0) || 'suffix',
                             'floor' || char(0) || 'suffix', 'subsec'),
                    strftime('%F %H:%M:%f', '2023-01-31',
                             CAST('+1 month' || char(0) || 'suffix' AS BLOB),
                             CAST('floor' || char(0) || 'suffix' AS BLOB)),
                    unixepoch(1675123200, CAST('auto' || char(0) || 'suffix' AS BLOB))",
                &[],
            )
            .unwrap();
        let row = &result.rows[0];
        assert_eq!(row.get_str(0), Some("2023-02-28 00:00:00.000"), "{encoding}");
        assert_eq!(row.get_str(1), Some("2023-02-28 00:00:00.000"), "{encoding}");
        assert_eq!(row.values()[2], Value::Integer(1_675_123_200), "{encoding}");

        db.execute_batch(
            "CREATE TABLE fact(n, d GENERATED ALWAYS AS
                (datetime('2023-01-31', CAST('localtime' || char(0) || 'suffix' AS BLOB))) STORED)",
        )
        .unwrap();
        let error = db.execute("INSERT INTO fact(n) VALUES(1)").unwrap_err();
        assert_eq!(error.message, "non-deterministic use of datetime() in a generated column");
        let count = db.query("SELECT count(*) FROM fact", &[]).unwrap();
        assert_eq!(count.rows[0].values()[0], Value::Integer(0));
    }
}

#[test]
fn group65_strftime_week_and_hour_fields_accept_parsed_date_inputs() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!("PRAGMA encoding='{encoding}'"))
            .unwrap();
        let result = db
            .query(
                "SELECT
                    strftime('%l/%U/%W','2459975.5','+1 day'),
                    strftime(CAST('%l/%U/%W' AS BLOB), CAST('00:15:30.5+01:00' AS BLOB),
                             'start of day','subsec'),
                    strftime(CAST('%l/%U/%W' AS BLOB), CAST('2459975.5' AS BLOB),
                             'weekday 2','subsec'),
                    strftime('%l/%U/%W','invalid','+1 day')",
                &[],
            )
            .unwrap();
        let row = &result.rows[0];
        assert_eq!(row.get_str(0), Some("12/05/05"), "{encoding}");
        assert_eq!(row.get_str(1), Some("12/00/00"), "{encoding}");
        assert_eq!(row.get_str(2), Some("12/05/05"), "{encoding}");
        assert!(matches!(row.values()[3], Value::Null), "{encoding}");
    }
}

#[test]
fn group65_added_default_keeps_comment_span_and_text_float_token() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(
        "PRAGMA foreign_keys=ON;
         CREATE TABLE parent(id INTEGER PRIMARY KEY);
         INSERT INTO parent VALUES(1);
         CREATE TABLE child(id INTEGER PRIMARY KEY, parent_id INTEGER REFERENCES parent(id));
         INSERT INTO child VALUES(1,1);
         ALTER TABLE child ADD COLUMN note TEXT DEFAULT ( /* metin */ 'café' /* tail */ );
         ALTER TABLE child ADD COLUMN score TEXT DEFAULT ( /* start */ - /* sign */ 2.50e+1 /* tail */ );"
    ).unwrap();

    let schema = db.query("SELECT sql FROM sqlite_schema WHERE name='child'", &[]).unwrap();
    assert_eq!(schema.rows[0][0], Value::Text(
        "CREATE TABLE child(id INTEGER PRIMARY KEY, parent_id INTEGER REFERENCES parent(id), note TEXT DEFAULT ( /* metin */ 'café' /* tail */ ), score TEXT DEFAULT ( /* start */ - /* sign */ 2.50e+1 /* tail */ ))".into()
    ));
    for pragma in ["PRAGMA table_info('child')", "PRAGMA table_xinfo('child')"] {
        let metadata = db.query(pragma, &[]).unwrap();
        assert_eq!(metadata.rows[2][4], Value::Text("/* metin */ 'café' /* tail */".into()));
        assert_eq!(metadata.rows[3][4], Value::Text("/* start */ - /* sign */ 2.50e+1 /* tail */".into()));
    }
    for legacy in [false, true] {
        let sql = "SELECT note,score FROM child";
        let mut stmt = if legacy { db.prepare_v1(sql) } else { db.prepare(sql) }.unwrap();
        for _ in 0..2 {
            let StepResult::Row(row) = stmt.step().unwrap() else { panic!("expected existing row") };
            assert_eq!(row.values(), &[Value::Text("café".into()), Value::Text("-2.50e+1".into())]);
            assert!(matches!(stmt.step().unwrap(), StepResult::Done));
            stmt.reset().unwrap();
        }
        stmt.finalize().unwrap();
    }
    assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
}

#[test]
fn group65_localtime_recovers_distinct_sqlite_year_end_states() {
    let db = Connection::open_in_memory().unwrap();
    let result = db
        .query(
            "SELECT
                datetime('9999-12-31 24:00','subsec','localtime')
                    = datetime('2000-01-01','localtime'),
                datetime('9999-12-31 24:00+01:00','subsec','localtime')
                    = datetime('2000-01-01','localtime','subsec'),
                datetime(CAST('9999-12-31 23:59:59.999-00:01' AS BLOB),'localtime','subsec')
                    = datetime('0000-01-01 00:00:00.999','localtime','subsec'),
                datetime('9999-12-31 24:00') IS NULL,
                datetime('9999-12-31 24:00Z+01:00','localtime') IS NULL",
            &[],
        )
        .unwrap();
    assert_eq!(result.rows[0].values(), &[Value::Integer(1), Value::Integer(1),
        Value::Integer(1), Value::Integer(1), Value::Integer(1)]);
}

#[test]
fn group65_add_column_checks_autoincrement_shape_before_rejecting_primary_key() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(
        "PRAGMA foreign_keys=ON;
         CREATE TABLE parent(id INTEGER PRIMARY KEY);
         INSERT INTO parent VALUES(1);
         CREATE TABLE child(id INTEGER PRIMARY KEY,pid INTEGER REFERENCES parent(id));"
    ).unwrap();
    for populate in [false, true] {
        if populate {
            db.execute_batch("INSERT INTO child VALUES(1,1)").unwrap();
        }
        for (definition, expected) in [
            ("INT PRIMARY KEY AUTOINCREMENT", "AUTOINCREMENT is only allowed on an INTEGER PRIMARY KEY"),
            ("TEXT PRIMARY KEY AUTOINCREMENT", "AUTOINCREMENT is only allowed on an INTEGER PRIMARY KEY"),
            ("INTEGER(8) PRIMARY KEY AUTOINCREMENT", "AUTOINCREMENT is only allowed on an INTEGER PRIMARY KEY"),
            ("INTEGER PRIMARY KEY DESC AUTOINCREMENT", "AUTOINCREMENT is only allowed on an INTEGER PRIMARY KEY"),
            (r#"" INTEGER " PRIMARY KEY AUTOINCREMENT"#, "AUTOINCREMENT is only allowed on an INTEGER PRIMARY KEY"),
            (r#""INTEGER" PRIMARY KEY AUTOINCREMENT"#, "Cannot add a PRIMARY KEY column"),
            ("INTEGER PRIMARY KEY ASC AUTOINCREMENT", "Cannot add a PRIMARY KEY column"),
            ("INTEGER UNIQUE", "Cannot add a UNIQUE column"),
        ] {
            let sql = format!("ALTER TABLE child ADD COLUMN extra {definition}");
            let error = db.prepare(&sql).err().expect("DDL should fail during preparation");
            assert_eq!(error.code, sqliters::ErrorCode::Error);
            assert_eq!(error.message, expected);
        }
    }
    let schema = db.query("PRAGMA table_info(child)", &[]).unwrap();
    assert_eq!(schema.rows.len(), 2);
    assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
}

#[test]
fn group65_year_end_rollover_before_localtime_matches_sqlite_precision_state() {
    let db = Connection::open_in_memory().unwrap();
    let result = db
        .query(
            "SELECT
                datetime('9999-12-31 24:00','subsec','floor','localtime')
                    = datetime('2000-01-01','localtime'),
                datetime('9999-12-31 24:00','floor','subsec','localtime')
                    = datetime('2000-01-01','localtime','subsec'),
                datetime('9999-12-31 24:00+01:00','subsec','ceiling','localtime')
                    = datetime('2000-01-01','localtime','subsec'),
                datetime('9999-12-31 23:59:59.999-00:01','subsec','floor','localtime')
                    = datetime('0000-01-01 00:00:00.999','localtime','subsec'),
                datetime('9999-12-31 24:00','floor') IS NULL",
            &[],
        )
        .unwrap();
    assert_eq!(
        result.rows[0].values(),
        &[Value::Integer(1), Value::Integer(1), Value::Integer(1),
          Value::Integer(1), Value::Integer(1)]
    );
}

#[test]
fn group65_rename_table_preserves_forward_cte_bindings_in_views() {
    let db = Connection::open_in_memory().unwrap();
    let view_sql = "CREATE VIEW summary AS
         WITH entries AS (SELECT parent.label FROM parent),
              parent AS (SELECT 'cte' AS label),
              physical AS (SELECT label FROM main.parent)
         SELECT entries.label, physical.label FROM entries CROSS JOIN physical";
    db.execute_batch(&format!(
        "PRAGMA foreign_keys=ON;
         CREATE TABLE parent(id INTEGER PRIMARY KEY, label TEXT);
         CREATE TABLE child(pid INTEGER REFERENCES parent(id));
         INSERT INTO parent VALUES (1, 'table');
         INSERT INTO child VALUES (1);
         {view_sql};"
    ))
    .unwrap();

    let check_view = || {
        let view = db.query("SELECT * FROM summary", &[]).unwrap();
        assert_eq!(view.rows.len(), 1);
        assert_eq!(
            view.rows[0].values(),
            &[Value::Text("cte".into()), Value::Text("table".into())]
        );
    };
    check_view();
    db.execute_batch("ALTER TABLE parent RENAME TO successor").unwrap();
    check_view();
    let sql = db
        .query("SELECT sql FROM sqlite_schema WHERE name='summary'", &[])
        .unwrap();
    assert_eq!(sql.rows.len(), 1);
    assert_eq!(
        sql.rows[0].values(),
        &[Value::Text(view_sql.replace("main.parent", "main.\"successor\""))]
    );
    assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
}

#[test]
fn group65_year_end_duration_before_localtime_preserves_sqlite_timing() {
    let db = Connection::open_in_memory().unwrap();
    let result = db
        .query(
            "SELECT
                datetime('9999-12-31 24:00','subsec','-0.001 seconds','localtime')
                    = datetime('2000-01-01','-0.001 seconds','localtime'),
                datetime('9999-12-31 24:00Z','-1 hour','subsec','localtime')
                    = datetime('2000-01-01','-1 hour','subsec','localtime'),
                datetime('9999-12-31 24:00+01:00','subsec','-0.001 seconds','localtime')
                    = datetime('2000-01-01','subsec','-0.001 seconds','localtime'),
                datetime(CAST('9999-12-31 24:00-01:00' AS BLOB),'+1 day','localtime','subsec')
                    = datetime('2000-01-01','+1 day','localtime','subsec'),
                datetime('10000-01-01','-1 hour','localtime') IS NULL",
            &[],
        )
        .unwrap();
    assert_eq!(
        result.rows[0].values(),
        &[Value::Integer(1), Value::Integer(1), Value::Integer(1),
          Value::Integer(1), Value::Integer(1)]
    );
}

#[test]
fn group65_check_resolution_ignores_schema_qualifiers_during_rename() {
    let db = Connection::open_in_memory().unwrap();
    let invalid = "CREATE TABLE rejected(id INTEGER PRIMARY KEY,CHECK (main.rejected.absent>0))";
    let error = db.prepare(invalid).err().expect("missing CHECK column");
    assert_eq!(error.message, "no such column: rejected.absent");
    assert_eq!(error.c_offset(), invalid.find("main.rejected").unwrap() as i64);

    db.execute_batch(
        "PRAGMA foreign_keys=ON;
         CREATE TABLE parent(id INTEGER PRIMARY KEY, memo TEXT CHECK (elsewhere.parent.id>0),
                             CHECK (abs(temp.parent.id)<5));
         CREATE TABLE child(pid INTEGER REFERENCES parent(id));
         INSERT INTO parent VALUES(1,'memo');
         INSERT INTO child VALUES(1);
         PRAGMA legacy_alter_table=ON;",
    )
    .unwrap();
    let ddl = "ALTER TABLE parent RENAME TO successor";
    let mut rename = db.prepare(ddl).unwrap();
    let expected = "error in table successor after rename: no such column: parent.id";
    let step = rename.step().unwrap_err();
    assert_eq!(step.message, expected);
    assert_eq!(step.c_offset(), -1);
    assert_eq!(rename.reset().unwrap_err().message, expected);
    rename.finalize().unwrap();

    db.execute_batch("PRAGMA legacy_alter_table=OFF;").unwrap();
    db.execute_batch(ddl).unwrap();
    let catalog = db.query("SELECT sql FROM sqlite_schema WHERE name='successor'", &[]).unwrap();
    let [Value::Text(sql)] = catalog.rows[0].values() else { panic!("table SQL") };
    assert!(sql.contains("elsewhere.\"successor\".id"));
    assert!(sql.contains("temp.\"successor\".id"));
    let select = "SELECT elsewhere.successor.id FROM successor";
    let error = db.prepare(select).err().expect("SELECT must resolve its schema");
    assert_eq!(error.message, "no such column: elsewhere.successor.id");
    assert_eq!(error.c_offset(), 7);
    assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
}

#[test]
fn group65_rename_table_follows_qualified_partial_index_predicate() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(
        "CREATE TABLE parent(id INTEGER PRIMARY KEY, memo TEXT);
         CREATE INDEX parent_idx ON parent(memo) WHERE elsewhere.parent.id>0;
         INSERT INTO parent VALUES(1,'memo');
         ALTER TABLE parent RENAME TO successor;",
    )
    .unwrap();
    let catalog = db.query("SELECT sql FROM sqlite_schema WHERE name='parent_idx'", &[]).unwrap();
    assert_eq!(catalog.rows[0].values(), &[Value::Text(
        "CREATE INDEX parent_idx ON \"successor\"(memo) WHERE elsewhere.\"successor\".id>0".into()
    )]);
    let result = db.query("PRAGMA integrity_check", &[]).unwrap();
    assert_eq!(result.rows[0].values(), &[Value::Text("ok".into())]);
}

#[test]
fn group65_year_end_elapsed_keeps_the_julian_value_for_localtime() {
    let db = Connection::open_in_memory().unwrap();
    let result = db
        .query(
            "SELECT
                datetime('9999-12-31 23:00:00.000-01:00','-1 hour','localtime','subsec')
                    IS datetime('9999-12-31 23:00:00.000Z','localtime','subsec'),
                datetime(CAST('9999-12-31 23:59:59.999-00:01' AS BLOB),'+0 seconds','localtime','subsec')
                    IS datetime('0000-01-01 00:00:00.999','localtime','subsec'),
                datetime('9999-12-31 23:59:59.999-00:01','-1 minute','localtime','subsec')
                    IS datetime('9999-12-31 23:59:59.999Z','localtime','subsec'),
                datetime('9999-12-31 23:00:00.000-01:00','+0 seconds','localtime')
                    IS datetime('0000-01-01','localtime')",
            &[],
        )
        .unwrap();
    assert_eq!(
        result.rows[0].values(),
        &[Value::Integer(1), Value::Integer(1), Value::Integer(1), Value::Integer(1)]
    );
}

#[test]
fn group65_rename_column_preserves_identical_check_qualifiers() {
    for legacy in [0, 1] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA foreign_keys=ON;
             PRAGMA legacy_alter_table={legacy};
             ATTACH ':memory:' AS parent;
             CREATE TABLE main.parent(parent INTEGER PRIMARY KEY, memo TEXT,
                                      CHECK (parent.parent.parent>0));
             CREATE TABLE main.child(pid INTEGER REFERENCES parent(parent));
             CREATE TABLE temp.parent(parent INTEGER PRIMARY KEY, memo TEXT);
             CREATE TABLE parent.parent(parent INTEGER PRIMARY KEY, memo TEXT);
             INSERT INTO main.parent VALUES(1,'main');
             INSERT INTO main.child VALUES(1);
             INSERT INTO temp.parent VALUES(7,'temp');
             INSERT INTO parent.parent VALUES(19,'attached');
             ALTER TABLE main.parent RENAME COLUMN parent TO key_id;",
        ))
        .unwrap();
        let catalog = db
            .query("SELECT sql FROM main.sqlite_schema WHERE name='parent'", &[])
            .unwrap();
        let [Value::Text(sql)] = catalog.rows[0].values() else { panic!("table SQL") };
        assert!(sql.contains("CHECK (parent.parent.key_id>0)"));
        let rows = db.query("SELECT main.parent.key_id FROM main.parent", &[]).unwrap();
        assert_eq!(rows.rows[0].values(), &[Value::Integer(1)]);
        let rows = db.query("SELECT temp.parent.parent FROM temp.parent", &[]).unwrap();
        assert_eq!(rows.rows[0].values(), &[Value::Integer(7)]);
        let rows = db.query("SELECT parent.parent.parent FROM parent.parent", &[]).unwrap();
        assert_eq!(rows.rows[0].values(), &[Value::Integer(19)]);
        assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
    }
}

#[test]
fn group65_lower_julian_localtime_keeps_the_signed_clock() {
    let db = Connection::open_in_memory().unwrap();
    let result = db
        .query(
            "SELECT
                strftime('%f',0,'-0.001 seconds','localtime')
                    IS printf('%06.3f',CAST(strftime('%S','0000-01-01','localtime') AS INT)-0.001),
                strftime('%f',CAST('-4713-11-24 11:59:59.998' AS BLOB),'floor','localtime')
                    IS printf('%06.3f',CAST(strftime('%S','0000-01-01','localtime') AS INT)-0.002),
                time(0,'-0.101 seconds','localtime')
                    IS strftime('%T',0,'-0.101 seconds','localtime','localtime'),
                date(0,'-0.999 seconds','localtime')
                    IS date('0000-01-01','localtime'),
                strftime('%H:%M:%S','0000-01-01','localtime') <> '00:00:00'
                    OR strftime('%V',0,'-0.002 seconds','localtime') = '53'",
            &[],
        )
        .unwrap();
    assert_eq!(result.rows[0].values(), &[const { Value::Integer(1) }; 5]);
}

#[test]
fn group65_lower_julian_localtime_maps_the_retained_civil_year() {
    let db = Connection::open_in_memory().unwrap();
    let result = db
        .query(
            "SELECT
                coalesce(strftime('%Y','-4713-11-24 11:59:59.999','localtime'),'-4713') = '-4713',
                coalesce(strftime('%Y',CAST('-4713-11-24 11:59:59.998+00:00' AS BLOB),
                                                'subsec','localtime'),'-4713') = '-4713',
                coalesce(strftime('%Y','-4713-11-24 11:59:59.998','floor','localtime'),
                                                '-4713') <> '-4713',
                coalesce(strftime('%Y','-4713-11-24 11:59:59.998+01:00','localtime'),
                                                '-4713') <> '-4713'",
            &[],
        )
        .unwrap();
    assert_eq!(result.rows[0].values(), &[const { Value::Integer(1) }; 4]);
}

#[test]
fn group65_localtime_restarts_after_an_out_of_range_civil_year() {
    let db = Connection::open_in_memory().unwrap();
    let result = db
        .query(
            "SELECT
                datetime('-4714-01-01','subsec','localtime') IS datetime('2000-01-01','localtime'),
                datetime(CAST('-4714-12-31 24:00-01:00' AS BLOB),'subsec','localtime')
                    IS datetime('2000-01-01','subsec','localtime'),
                datetime('-4713-12-31 24:00','localtime') IS datetime('2000-01-01','localtime'),
                datetime('-4713-12-31 24:01','localtime') IS NULL,
                datetime('-4714-03-10+01:00','localtime') IS NULL,
                datetime('-4714-01-01','subsec','localtime','localtime') IS datetime('2000-01-01','localtime')",
            &[],
        )
        .unwrap();
    assert_eq!(result.rows[0].values(), &[const { Value::Integer(1) }; 6]);
}

#[test]
fn group65_utc_recovers_an_out_of_range_civil_year_at_the_c_phase() {
    let db = Connection::open_in_memory().unwrap();
    let result = db
        .query(
            "SELECT
                datetime('-4714-01-01 00:00','subsec','utc') IS datetime(0,'utc'),
                datetime('-4714-01-01 00:00Z','utc') IS NULL,
                datetime(CAST('-4714-01-01 00:00+01:00' AS BLOB),'utc','subsec')
                    IS datetime('2000-01-01','utc','subsec'),
                datetime('-4713-12-31 24:00Z','subsec','utc','localtime')
                    IS datetime('2000-01-01','localtime')",
            &[],
        )
        .unwrap();
    assert_eq!(result.rows[0].values(), &[const { Value::Integer(1) }; 4]);
}

#[test]
fn group65_rename_column_reparses_partial_indexes_with_temp_binding() {
    // (trunk C: the rename parse resolves "parent.parent.parent" against main.parent whatever
    // temp.parent is, so every case renames the column of the predicate; 3.54.1 failed on the
    // three temp tables that hid main.parent)
    let none: Option<&str> = None;
    for (temp, predicate, diagnostic, v1_offset) in [
        ("", "parent.parent.parent>0", none, -1),
        ("CREATE TABLE temp.parent(parent INTEGER PRIMARY KEY,memo TEXT);", "parent.parent.parent>0", none, -1),
        ("CREATE TABLE temp.parent(parent INTEGER PRIMARY KEY,memo TEXT);", "length(memo)>0", none, -1),
        ("CREATE TABLE temp.parent(id INTEGER PRIMARY KEY,memo TEXT);", "parent.parent.parent>0", none, -1),
        ("CREATE VIEW temp.parent AS SELECT 7 AS parent,'memo' AS memo;", "parent.parent.parent>0", none, -1),
    ] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA foreign_keys=ON;
             CREATE TABLE main.parent(parent INTEGER PRIMARY KEY,memo TEXT);
             CREATE TABLE main.child(pid INTEGER REFERENCES parent(parent));
             CREATE INDEX main.sample ON parent(memo) WHERE {predicate};
             INSERT INTO main.parent VALUES(1,'memo');
             INSERT INTO main.child VALUES(1);
             {temp}"
        ))
        .unwrap();
        let mut rename = db
            .prepare("ALTER TABLE main.parent RENAME COLUMN parent TO key_id")
            .unwrap();
        if let Some(message) = diagnostic {
            let error = rename.step().unwrap_err();
            assert_eq!(error.message, message);
            assert_eq!(error.c_offset(), -1);
            assert_eq!(rename.reset().unwrap_err().message, message);
        } else {
            assert_eq!(rename.step().unwrap(), StepResult::Done);
            rename.reset().unwrap();
        }
        rename.finalize().unwrap();
        if let Some(message) = diagnostic {
            let mut legacy = db
                .prepare_v1("ALTER TABLE main.parent RENAME COLUMN parent TO key_id")
                .unwrap();
            assert_eq!(legacy.step().unwrap_err().c_offset(), v1_offset);
            let reset = legacy.reset().unwrap_err();
            assert_eq!(reset.message, message);
            assert_eq!(reset.c_offset(), -1);
            legacy.finalize().unwrap();
        }
        let sql = db
            .query("SELECT sql FROM main.sqlite_schema WHERE name='sample'", &[])
            .unwrap();
        let predicate = if predicate == "parent.parent.parent>0" { "parent.parent.key_id>0" } else { predicate };
        assert_eq!(sql.rows[0].values(), &[Value::Text(format!(
            "CREATE INDEX sample ON parent(memo) WHERE {predicate}"
        ))]);
        assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
    }
}

#[test]
fn group65_localtime_applies_duration_after_clearing_an_earlier_civil_year() {
    let db = Connection::open_in_memory().unwrap();
    let result = db
        .query(
            "SELECT
                datetime('-4714-01-01 00:00','subsec','-0.001 seconds','localtime')
                    IS datetime('2000-01-01','-0.001 seconds','localtime'),
                datetime('-4714-01-01 00:00','-0.001 seconds','subsec','localtime')
                    IS datetime('2000-01-01','-0.001 seconds','subsec','localtime'),
                datetime(CAST('-4714-01-01 00:00-02:00' AS BLOB),'subsec','-0.001 seconds','localtime')
                    IS datetime('2000-01-01','subsec','-0.001 seconds','localtime'),
                datetime('-4713-12-31 24:00','subsec','floor','localtime')
                    IS datetime('2000-01-01','floor','localtime')",
            &[],
        )
        .unwrap();
    assert_eq!(result.rows[0].values(), &[const { Value::Integer(1) }; 4]);
}

#[test]
fn group65_localtime_applies_month_and_year_shifts_after_an_earlier_civil_year() {
    let db = Connection::open_in_memory().unwrap();
    let result = db
        .query(
            "SELECT
                datetime('-4714-01-01 00:00','subsec','+1 month','localtime')
                    IS datetime('2000-01-01','+1 month','localtime'),
                datetime('-4714-01-01 00:00','-0.25 years','subsec','localtime')
                    IS datetime('2000-01-01','-0.25 years','subsec','localtime'),
                datetime(CAST('-4714-01-01 00:00-02:00' AS BLOB),'subsec','-2.5 months','localtime')
                    IS datetime('2000-01-01','subsec','-2.5 months','localtime'),
                datetime('-4713-12-31 24:00','subsec','-1 year','localtime')
                    IS datetime('2000-01-01','-1 year','localtime')",
            &[],
        )
        .unwrap();
    assert_eq!(result.rows[0].values(), &[const { Value::Integer(1) }; 4]);
}

#[test]
fn group65_start_of_period_keeps_the_earlier_civil_year_until_localtime() {
    let db = Connection::open_in_memory().unwrap();
    let result = db
        .query(
            "SELECT
                datetime('-4714-01-01 00:00','start of day','subsec','localtime')
                    IS datetime('2000-01-01','localtime'),
                datetime('-4714-02-29 12:01Z','subsec','start of month','localtime','subsec')
                    IS datetime('2000-01-01','localtime','subsec'),
                datetime(CAST('-4714-01-01 00:00-02:00' AS BLOB),'start of year','localtime')
                    IS NULL,
                datetime('-4713-12-31 24:00','start of year','subsec','localtime','localtime')
                    IS datetime('2000-01-01','localtime')",
            &[],
        )
        .unwrap();
    assert_eq!(result.rows[0].values(), &[const { Value::Integer(1) }; 4]);
}

#[test]
fn group65_localtime_discards_clock_shift_at_invalid_civil_conversion() {
    let db = Connection::open_in_memory().unwrap();
    let result = db
        .query(
            "SELECT
                datetime('-4714-01-01 00:00','subsec','+02:15','localtime')
                    IS datetime('2000-01-01','localtime'),
                datetime('-4714-01-01 00:00Z','-00:00:00.002','subsec','localtime')
                    IS datetime('2000-01-01','subsec','localtime'),
                datetime(CAST('-4714-01-01 00:00-02:00' AS BLOB),'subsec','+02:15','localtime')
                    IS datetime('2000-01-01','subsec','+02:15','localtime'),
                datetime('-4713-12-31 24:00','+00:00:00.001','localtime','subsec')
                    IS datetime('2000-01-01','localtime','subsec')",
            &[],
        )
        .unwrap();
    assert_eq!(result.rows[0].values(), &[const { Value::Integer(1) }; 4]);
}

#[test]
fn group65_rename_column_reparses_unqualified_trigger_with_temp_binding() {
    for legacy in [0, 1] {
        for qualified in [false, true] {
            let db = Connection::open_in_memory().unwrap();
            let on = if qualified { "main.parent" } else { "parent" };
            db.execute_batch(&format!(
                "PRAGMA foreign_keys=ON;
                 PRAGMA legacy_alter_table={legacy};
                 CREATE TABLE main.parent(parent INTEGER PRIMARY KEY,memo TEXT);
                 CREATE TABLE main.child(pid INTEGER REFERENCES parent(parent));
                 CREATE TABLE main.events(pid INTEGER,memo TEXT);
                 CREATE TRIGGER main.audit AFTER INSERT ON {on} BEGIN
                    INSERT INTO events VALUES(NEW.parent,NEW.memo);
                 END;
                 CREATE TABLE temp.parent(parent INTEGER PRIMARY KEY,memo TEXT);
                 ALTER TABLE main.parent RENAME COLUMN parent TO key_id;"
            ))
            .unwrap();
            let sql = db.query("SELECT sql FROM main.sqlite_schema WHERE name='audit'", &[]).unwrap();
            let [Value::Text(trigger)] = sql.rows[0].values() else { panic!("trigger SQL") };
            // (trunk C renames NEW.parent in both forms: the rename parse binds the trigger's
            // table to main.parent)
            assert!(trigger.contains("NEW.key_id"));
            let _ = qualified;
            db.execute_batch("INSERT INTO main.parent VALUES(1,'memo')").unwrap();
            db.execute_batch("INSERT INTO main.child VALUES(1)").unwrap();
            let row = db.query("SELECT pid,memo FROM main.events", &[]).unwrap();
            assert_eq!(row.rows[0].values(), &[Value::Integer(1), Value::Text("memo".into())]);
            assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
        }
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA legacy_alter_table={legacy};
             CREATE TABLE main.parent(parent INTEGER PRIMARY KEY,memo TEXT);
             CREATE TABLE main.events(pid INTEGER,memo TEXT);
             CREATE TRIGGER audit AFTER INSERT ON parent BEGIN INSERT INTO events VALUES(NEW.parent,NEW.memo); END;
             CREATE TABLE temp.parent(id INTEGER PRIMARY KEY,memo TEXT);"
        ))
        .unwrap();
        // (trunk C, testfixture with sqlite3_prepare v1: the rename succeeds and edits the
        // trigger, in both legacy modes)
        let mut rename = db.prepare_v1("ALTER TABLE main.parent RENAME COLUMN parent TO key_id").unwrap();
        assert_eq!(rename.step().unwrap(), StepResult::Done);
        rename.reset().unwrap();
        rename.finalize().unwrap();
        let sql = db.query("SELECT sql FROM main.sqlite_schema WHERE name='audit'", &[]).unwrap();
        let [Value::Text(trigger)] = sql.rows[0].values() else { panic!("trigger SQL") };
        assert!(trigger.contains("NEW.key_id"));
    }
}

#[test]
fn group65_end_of_day_or_year_keeps_the_earlier_civil_year_until_localtime() {
    let db = Connection::open_in_memory().unwrap();
    let result = db
        .query(
            "SELECT
                datetime('-4714-01-01 00:00','end of day','subsec','localtime')
                    IS datetime('2000-01-01','localtime'),
                datetime('-4714-02-29 12:01Z','subsec','end of year','localtime','subsec')
                    IS datetime('2000-01-01','localtime','subsec'),
                datetime(CAST('-4714-01-01 00:00-02:00' AS BLOB),'end of year','localtime')
                    IS NULL,
                datetime('-4713-12-31 24:00','end of day','subsec','localtime','localtime')
                    IS datetime('2000-01-01','localtime')",
            &[],
        )
        .unwrap();
    assert_eq!(result.rows[0].values(), &[const { Value::Integer(1) }; 4]);
}

#[test]
fn group65_localtime_uses_weekday_only_after_the_civil_date_is_reinitialized() {
    let db = Connection::open_in_memory().unwrap();
    let result = db
        .query(
            "SELECT
                datetime('-4714-01-01 00:00','subsec','weekday 2','localtime')
                    IS datetime('2000-01-01','localtime'),
                datetime('-4714-01-01 00:00Z','weekday -2','subsec','localtime')
                    IS datetime('2000-01-01','subsec','localtime'),
                datetime(CAST('-4714-01-01 00:00-02:00' AS BLOB),'subsec','weekday 2','localtime')
                    IS datetime('2000-01-01','subsec','weekday 2','localtime'),
                datetime('-4713-12-31 24:00','weekday 6.0','localtime','subsec')
                    IS datetime('2000-01-01','localtime','subsec')",
            &[],
        )
        .unwrap();
    assert_eq!(result.rows[0].values(), &[const { Value::Integer(1) }; 4]);
}

#[test]
fn group65_end_of_month_computes_the_next_civil_month_before_localtime() {
    let db = Connection::open_in_memory().unwrap();
    let result = db
        .query(
            "SELECT
                datetime('-4714-01-01 00:00','subsec','end of month','localtime')
                    IS datetime('2000-01-01','localtime'),
                strftime('%f','-4714-12-31 23:59:59.999Z','end of month','localtime')
                    IS strftime('%f',0,'-0.001 seconds','localtime'),
                datetime(CAST('-4714-12-31 00:00-02:00' AS BLOB),'end of month','localtime') IS NULL,
                datetime('-4714-12-31 24:00','end of month','subsec','localtime')
                    IS datetime('2000-01-01','localtime','subsec')",
            &[],
        )
        .unwrap();
    assert_eq!(result.rows[0].values(), &[const { Value::Integer(1) }; 4]);
}

#[test]
fn group65_drop_column_checks_trigger_against_the_rename_parse_binding() {
    // (trunk C, testfixture with sqlite3_prepare v1: every case fails in renameTestSchema after
    // the reload - the rename parse binds an unqualified trigger table to main.parent whatever
    // temp.parent is - and sqlite3_error_offset() is -1)
    let cases = [
        ("parent", "id INTEGER PRIMARY KEY,note TEXT,memo TEXT", "INSERT INTO events VALUES(NEW.id,NEW.memo)",
         Some("error in trigger audit after drop column: no such column: NEW.memo"), -1),
        ("main.parent", "id INTEGER PRIMARY KEY,note TEXT,memo TEXT", "INSERT INTO events VALUES(NEW.id,NEW.memo)",
         Some("error in trigger audit after drop column: no such column: NEW.memo"), -1),
        ("parent", "id INTEGER PRIMARY KEY,note TEXT", "INSERT INTO events VALUES(NEW.id,NEW.memo)",
         Some("error in trigger audit after drop column: no such column: NEW.memo"), -1),
        ("parent", "id INTEGER PRIMARY KEY,note TEXT,memo TEXT", "INSERT INTO events SELECT main.parent.id,main.parent.memo FROM main.parent",
         Some("error in trigger audit after drop column: no such column: main.parent.memo"), -1),
    ];
    for (on, temp, body, message, offset) in cases {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "PRAGMA foreign_keys=ON;
             CREATE TABLE main.parent(id INTEGER PRIMARY KEY,note TEXT,memo TEXT);
             CREATE TABLE main.child(pid INTEGER REFERENCES parent(id));
             CREATE TABLE main.events(pid INTEGER,memo TEXT);
             INSERT INTO main.parent VALUES(1,'kept','removed');
             INSERT INTO main.child VALUES(1);
             CREATE TRIGGER main.audit AFTER INSERT ON {on} BEGIN {body}; END;
             CREATE TABLE temp.parent({temp});"
        )).unwrap();
        let mut drop = db.prepare_v1("ALTER TABLE main.parent DROP COLUMN memo").unwrap();
        if let Some(message) = message {
            assert_eq!(drop.step().unwrap_err().c_offset(), offset);
            let error = drop.reset().unwrap_err();
            assert_eq!(error.message, message);
            assert_eq!(error.c_offset(), -1);
        } else {
            assert_eq!(drop.step().unwrap(), StepResult::Done);
            drop.reset().unwrap();
        }
        drop.finalize().unwrap();
        let kept = db.query("SELECT id,note FROM main.parent", &[]).unwrap();
        assert_eq!(kept.rows[0].values(), &[Value::Integer(1), Value::Text("kept".into())]);
        assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
        let write = db.prepare("INSERT INTO main.parent(id,note) VALUES(2,'second')");
        if message.is_none() {
            assert_eq!(write.err().unwrap().message, "no such column: NEW.memo");
        } else {
            let mut write = write.unwrap();
            assert_eq!(write.step().unwrap(), StepResult::Done);
            write.finalize().unwrap();
        }
    }
}

#[test]
fn group65_localtime_uses_packed_day_shifts_only_after_civil_reinitialization() {
    let db = Connection::open_in_memory().unwrap();
    let result = db
        .query(
            "SELECT
                datetime('-4714-01-01 00:00','subsec','+0000-00-15','localtime')
                    IS datetime('2000-01-01','localtime'),
                datetime('-4714-01-01 00:00Z','-0000-00-30','subsec','localtime')
                    IS datetime('2000-01-01','subsec','localtime'),
                datetime(CAST('-4714-01-01 00:00-02:00' AS BLOB),'subsec','+0000-00-15','localtime')
                    IS datetime('2000-01-01','subsec','+0000-00-15','localtime'),
                datetime('-4713-12-31 24:00','+0000-00-01','localtime','subsec')
                    IS datetime('2000-01-01','localtime','subsec')",
            &[],
        )
        .unwrap();
    assert_eq!(result.rows[0].values(), &[const { Value::Integer(1) }; 4]);
}

#[test]
fn group65_packed_calendar_shift_can_reenter_the_civil_range_before_localtime() {
    let db = Connection::open_in_memory().unwrap();
    let result = db
        .query(
            "SELECT
                datetime('-4714-11-25 11:59:59.999','subsec','+0001-00-00','localtime')
                    IS datetime('-4713-11-25 11:59:59.999','subsec','floor','localtime'),
                datetime('-4714-01-01 00:00:00.001','subsec','+0000-01-00','localtime')
                    IS datetime('2000-01-01','localtime'),
                datetime(CAST('-4714-01-01 00:00:00.001-02:00' AS BLOB),'subsec','+0001-00-02','localtime')
                    IS datetime('2000-01-01','subsec','+0001-00-02','localtime'),
                datetime('-4714-12-15 00:30:01.002','+4800-00-01','localtime','subsec')
                    IS datetime('0086-12-15 00:30:01.002','+1 days','localtime','subsec')",
            &[],
        )
        .unwrap();
    assert_eq!(result.rows[0].values(), &[const { Value::Integer(1) }; 4]);
}

#[test]
fn group65_packed_clock_recomputes_the_civil_date_before_localtime() {
    let db = Connection::open_in_memory().unwrap();
    let result = db
        .query(
            "SELECT
                datetime('-4714-01-01 00:00','subsec','+0000-01-00 02:15:36.452','localtime')
                    IS datetime('2000-01-01','+02:15:36.452','localtime'),
                datetime('-4714-11-25 11:59:59.999','+0001-00-00 00:00:00.001','subsec','localtime')
                    IS datetime('-4713-11-25 11:59:59.999','+00:00:00.001','subsec','localtime'),
                datetime(CAST('-4714-01-01 00:00-02:00' AS BLOB),'subsec','+0001-00-02 02:15:36.452','localtime')
                    IS datetime('2000-01-01','subsec','+0001-00-02 02:15:36.452','localtime'),
                datetime('-4714-01-01 00:00','-0000-01-00 00:00:00.001','localtime','subsec')
                    IS datetime('2000-01-01','-00:00:00.001','localtime','subsec')",
            &[],
        )
        .unwrap();
    assert_eq!(result.rows[0].values(), &[const { Value::Integer(1) }; 4]);
}

#[test]
fn group65_rollover_clears_an_earlier_civil_year_before_utc() {
    let db = Connection::open_in_memory().unwrap();
    let result = db
        .query(
            "SELECT
                datetime('-4714-01-01 00:00Z','floor','utc')
                    IS datetime('2000-01-01','floor','utc'),
                datetime('-4714-12-31 23:59:59.999','subsec','ceiling','utc','subsec')
                    IS datetime('2000-01-01','subsec','ceiling','utc','subsec'),
                datetime(CAST('-4713-12-31 24:00-02:00' AS BLOB),'ceiling','utc','utc','subsec')
                    IS datetime('2000-01-01','ceiling','utc','utc','subsec'),
                datetime('-9999-12-31 24:00:00','floor','subsec','utc','localtime','subsecond')
                    IS datetime('2000-01-01','floor','subsec','utc','localtime','subsecond')",
            &[],
        )
        .unwrap();
    assert_eq!(result.rows[0].values(), &[const { Value::Integer(1) }; 4]);
}

#[test]
fn group65_utc_applies_duration_after_clearing_an_earlier_civil_year() {
    let db = Connection::open_in_memory().unwrap();
    let result = db
        .query(
            "SELECT
                datetime('-4714-01-01 00:00Z','+2 hours','utc')
                    IS datetime('2000-01-01','+2 hours','utc'),
                datetime('-4714-12-31 23:59:59.999','subsec','-0.001 seconds','utc','subsec')
                    IS datetime('2000-01-01','subsec','-0.001 seconds','utc','subsec'),
                datetime(CAST('-4713-12-31 24:00-02:00' AS BLOB),'-86400.5 seconds','utc','localtime','subsecond')
                    IS datetime('2000-01-01','-86400.5 seconds','utc','localtime','subsecond'),
                datetime('-9999-12-31 24:00:00','1e-3 SECONDS','subsec','utc')
                    IS datetime('2000-01-01','1e-3 SECONDS','subsec','utc')",
            &[],
        )
        .unwrap();
    assert_eq!(result.rows[0].values(), &[const { Value::Integer(1) }; 4]);
}

#[test]
fn group65_named_table_xinfo_expires_after_the_first_execution_starts() {
    let cx = Connection::open_in_memory().unwrap();
    cx.execute_batch(
        "CREATE TABLE specimen(
            id INTEGER PRIMARY KEY,
            ordinary INTEGER,
            first_generated INTEGER AS (ordinary+1) VIRTUAL,
            second_generated INTEGER AS (ordinary+2) STORED
         );",
    )
    .unwrap();
    for sql in [
        "PRAGMA main.table_xinfo('specimen')",
        "PRAGMA table_xinfo(specimen)",
    ] {
        let mut legacy = cx.prepare_v1(sql).unwrap();
        legacy.reset().unwrap();
        let StepResult::Row(first) = legacy.step().unwrap() else {
            panic!("expected the first table_xinfo row");
        };
        assert_eq!(first.get(1), Some(&Value::text("id")));
        legacy.reset().unwrap();
        assert_eq!(legacy.step().unwrap_err().code, ErrorCode::Error);
        assert!(legacy.c_v1_expired_before_run());
        assert_eq!(legacy.reset().unwrap_err().code, ErrorCode::Schema);
        legacy.finalize().unwrap();

        let mut stmt = cx.prepare(sql).unwrap();
        for execution in 0..2 {
            let mut hidden = Vec::new();
            while let StepResult::Row(row) = stmt.step().unwrap() {
                hidden.push(row.get(6).unwrap().clone());
            }
            assert_eq!(
                hidden,
                [0, 0, 2, 3].map(Value::Integer)
            );
            assert_eq!(stmt.c_reprepare_status(), (execution, false));
            stmt.reset().unwrap();
        }
        stmt.finalize().unwrap();
    }
    let mut control = cx.prepare_v1(
        "SELECT name, hidden FROM pragma_table_xinfo('specimen', 'main') ORDER BY cid"
    ).unwrap();
    for _ in 0..2 {
        let StepResult::Row(row) = control.step().unwrap() else {
            panic!("expected the first table-valued result row");
        };
        assert_eq!(row.get(0), Some(&Value::text("id")));
        control.reset().unwrap();
    }
}

#[test]
fn group65_utc_shifts_months_and_years_after_clearing_an_earlier_civil_year() {
    let db = Connection::open_in_memory().unwrap();
    let result = db
        .query(
            "SELECT
                datetime('-4714-01-01 00:00Z','+1.5 months','utc')
                    IS datetime('2000-01-01','+1.5 months','utc'),
                datetime('-4714-12-31 23:59:59.999','subsec','-0.005 years','utc','subsec')
                    IS datetime('2000-01-01','subsec','-0.005 years','utc','subsec'),
                datetime(CAST('-4713-12-31 24:00-02:00' AS BLOB),'+2 years','utc','localtime','subsecond')
                    IS datetime('2000-01-01','+2 years','utc','localtime','subsecond'),
                datetime('-9999-12-31 24:00:00','+8000.5 years','utc')
                    IS datetime('2000-01-01','utc')",
            &[],
        )
        .unwrap();
    assert_eq!(result.rows[0].values(), &[const { Value::Integer(1) }; 4]);
}

#[test]
fn group65_utc_computes_an_earlier_civil_year_after_start_of_period() {
    let db = Connection::open_in_memory().unwrap();
    let result = db
        .query(
            "SELECT
                datetime('-4714-01-01 00:00','start of year','utc','localtime')
                    IS datetime('-4714-01-01 00:00','utc','localtime'),
                datetime('-4714-12-31 23:59:59.999Z','subsec','START OF MONTH','utc')
                    IS NULL,
                strftime('%F|%f|%J|%s',CAST('-4713-12-31 24:00+00:00' AS BLOB),'subsec','start of day','utc','localtime','subsecond')
                    IS strftime('%F|%f|%J|%s',CAST('-4713-12-31 24:00+00:00' AS BLOB),'subsec','utc','localtime','subsecond'),
                datetime('-4714-01-01 06:07:08-05:30','start of day','utc','subsec') IS NULL",
            &[],
        )
        .unwrap();
    assert_eq!(result.rows[0].values(), &[const { Value::Integer(1) }; 4]);
}

#[test]
fn group65_named_table_info_reprepares_or_expires_after_reset() {
    let cx = Connection::open_in_memory().unwrap();
    cx.execute_batch(
        "CREATE TABLE specimen(
            id INTEGER PRIMARY KEY,
            projected INTEGER AS (id+1) VIRTUAL,
            note TEXT DEFAULT 'seed',
            stored INTEGER AS (id+2) STORED
         );",
    )
    .unwrap();
    for (sql, expected) in [
        ("PRAGMA main.table_info('specimen')", &["id", "note"][..]),
        ("PRAGMA table_info(specimen)", &["id", "note"][..]),
        ("PRAGMA main.table_info('ordinary_missing')", &[][..]),
    ] {
        let mut legacy = cx.prepare_v1(sql).unwrap();
        legacy.reset().unwrap();
        if let Some(first) = expected.first() {
            let StepResult::Row(row) = legacy.step().unwrap() else {
                panic!("expected the first column");
            };
            assert_eq!(row.get(1), Some(&Value::text(*first)));
        } else {
            assert!(matches!(legacy.step().unwrap(), StepResult::Done));
        }
        legacy.reset().unwrap();
        assert_eq!(legacy.step().unwrap_err().code, ErrorCode::Error);
        assert!(legacy.c_v1_expired_before_run());
        assert_eq!(legacy.reset().unwrap_err().code, ErrorCode::Schema);
        legacy.finalize().unwrap();

        let mut stmt = cx.prepare(sql).unwrap();
        for execution in 0..2 {
            let mut columns = Vec::new();
            while let StepResult::Row(row) = stmt.step().unwrap() {
                assert_eq!(row.len(), 6);
                assert_eq!(row.get(0), Some(&Value::Integer(columns.len() as i64)));
                columns.push(row.get(1).unwrap().clone());
            }
            assert_eq!(columns, expected.iter().map(|name| Value::text(*name)).collect::<Vec<_>>());
            assert_eq!(stmt.c_reprepare_status(), (execution, false));
            stmt.reset().unwrap();
        }
        stmt.finalize().unwrap();
    }

    let mut table_valued = cx.prepare(
        "SELECT name FROM pragma_table_info('specimen', 'main') ORDER BY cid"
    ).unwrap();
    for _ in 0..2 {
        let mut names = Vec::new();
        while let StepResult::Row(row) = table_valued.step().unwrap() {
            names.push(row.get(0).unwrap().clone());
        }
        assert_eq!(names, [Value::text("id"), Value::text("note")]);
        assert_eq!(table_valued.c_reprepare_status(), (0, false));
        table_valued.reset().unwrap();
    }
}

#[test]
fn group65_utc_computes_an_earlier_civil_year_after_end_of_day_or_year() {
    let db = Connection::open_in_memory().unwrap();
    let result = db
        .query(
            "SELECT
                datetime('-4714-01-01 00:00','end of year','utc','localtime')
                    IS datetime('-4714-01-01 00:00','utc','localtime'),
                datetime('-4714-12-31 23:59:59.999Z','subsec','END OF YEAR','utc')
                    IS NULL,
                strftime('%F|%f|%J|%s',CAST('-4713-12-31 24:00+00:00' AS BLOB),'subsec','end of day','utc','localtime','subsecond')
                    IS strftime('%F|%f|%J|%s',CAST('-4713-12-31 24:00+00:00' AS BLOB),'subsec','utc','localtime','subsecond'),
                datetime('-4714-01-01 06:07:08-05:30','end of day','utc','subsec') IS NULL",
            &[],
        )
        .unwrap();
    assert_eq!(result.rows[0].values(), &[const { Value::Integer(1) }; 4]);
}

#[test]
fn group65_utc_uses_the_month_end_julian_state_of_an_earlier_civil_date() {
    let db = Connection::open_in_memory().unwrap();
    let result = db
        .query(
            "SELECT
                datetime('-4714-02-31 12:34:56.789Z','subsec','end of month','utc','subsecond')
                    IS datetime('2000-01-01','utc','subsecond'),
                datetime('-4714-12-31 23:59:59.999','END OF MONTH','utc','localtime')
                    IS datetime('-4713-01-01','-0.001 seconds','utc','localtime'),
                strftime('%F|%f|%J|%s',CAST('-4714-12-01 02:00:00Z' AS BLOB),'subsec','end of month','utc','localtime','subsecond')
                    IS strftime('%F|%f|%J|%s','-4713-01-01 00:00:00Z','subsec','-0.001 seconds','utc','localtime','subsecond'),
                datetime('-4714-01-01 06:07:08-05:30','end of month','utc','subsec') IS NULL",
            &[],
        )
        .unwrap();
    assert_eq!(result.rows[0].values(), &[const { Value::Integer(1) }; 4]);
}

#[test]
fn group65_qualified_table_info_preserves_run_once_in_temp_and_attached() {
    let cx = Connection::open_in_memory().unwrap();
    cx.execute_batch(
        "CREATE TEMP TABLE local_data(
            id INTEGER PRIMARY KEY,
            given TEXT,
            derived INTEGER AS (length(given)) VIRTUAL
         );
         ATTACH DATABASE ':memory:' AS attached;
         CREATE TABLE attached.attached_only(
            id INTEGER PRIMARY KEY,
            given TEXT,
            derived INTEGER AS (length(given)) STORED
         );",
    )
    .unwrap();

    for (sql, names) in [
        ("PRAGMA temp.table_info('local_data')", &["id", "given"][..]),
        ("PRAGMA attached.table_info('attached_only')", &["id", "given"][..]),
        ("PRAGMA temp.table_info('ordinary_missing')", &[][..]),
        ("PRAGMA attached.table_info('ordinary_missing')", &[][..]),
    ] {
        let mut legacy = cx.prepare_v1(sql).unwrap();
        legacy.reset().unwrap();
        if let Some(first_name) = names.first() {
            let StepResult::Row(row) = legacy.step().unwrap() else {
                panic!("expected the first column");
            };
            assert_eq!(row.get(1), Some(&Value::text(*first_name)));
        } else {
            assert!(matches!(legacy.step().unwrap(), StepResult::Done));
        }
        legacy.reset().unwrap();
        assert_eq!(legacy.step().unwrap_err().code, ErrorCode::Error);
        assert!(legacy.c_v1_expired_before_run());
        assert_eq!(legacy.c_reprepare_status().0, 0);
        assert_eq!(legacy.finalize().unwrap_err().code, ErrorCode::Schema);

        let mut current = cx.prepare(sql).unwrap();
        let expected: Vec<_> = names.iter().map(|name| Value::text(*name)).collect();
        for execution in 0..2 {
            let mut columns = Vec::new();
            while let StepResult::Row(row) = current.step().unwrap() {
                columns.push(row.get(1).unwrap().clone());
            }
            assert_eq!(columns, expected);
            assert_eq!(current.c_reprepare_status(), (execution, false));
            current.reset().unwrap();
        }
        current.finalize().unwrap();
    }
    let mut table_valued = cx.prepare("SELECT name FROM pragma_table_info() ORDER BY cid").unwrap();
    for _ in 0..2 {
        assert!(matches!(table_valued.step().unwrap(), StepResult::Done));
        assert_eq!(table_valued.c_reprepare_status().0, 0);
        table_valued.reset().unwrap();
    }
}

#[test]
fn group65_qualified_table_xinfo_expires_and_keeps_generated_markers() {
    let cx = Connection::open_in_memory().unwrap();
    cx.execute_batch(
        "CREATE TEMP TABLE shared_meta(
            id INTEGER PRIMARY KEY,
            given TEXT,
            derived INTEGER AS (length(given)) VIRTUAL
         );
         ATTACH DATABASE ':memory:' AS attached;
         CREATE TABLE attached.shared_meta(
            attached_label TEXT,
            derived INTEGER AS (length(attached_label)) STORED
         );",
    )
    .unwrap();

    for (sql, expected) in [
        (
            "PRAGMA temp.table_xinfo('shared_meta')",
            &[("id", 0), ("given", 0), ("derived", 2)][..],
        ),
        (
            "PRAGMA attached.table_xinfo('shared_meta')",
            &[("attached_label", 0), ("derived", 3)][..],
        ),
        ("PRAGMA temp.table_xinfo('ordinary_missing')", &[][..]),
        ("PRAGMA attached.table_xinfo('ordinary_missing')", &[][..]),
    ] {
        let mut legacy = cx.prepare_v1(sql).unwrap();
        legacy.reset().unwrap();
        if let Some((first, _)) = expected.first() {
            let StepResult::Row(row) = legacy.step().unwrap() else {
                panic!("expected the first column");
            };
            assert_eq!(row.get(1), Some(&Value::text(*first)));
        } else {
            assert!(matches!(legacy.step().unwrap(), StepResult::Done));
        }
        legacy.reset().unwrap();
        assert_eq!(legacy.step().unwrap_err().code, ErrorCode::Error);
        assert!(legacy.c_v1_expired_before_run());
        assert_eq!(legacy.c_reprepare_status().0, 0);
        assert_eq!(legacy.finalize().unwrap_err().code, ErrorCode::Schema);

        let mut current = cx.prepare(sql).unwrap();
        let expected: Vec<_> = expected.iter()
            .map(|(name, hidden)| (Value::text(*name), Value::Integer(*hidden)))
            .collect();
        for execution in 0..2 {
            let mut columns = Vec::new();
            while let StepResult::Row(row) = current.step().unwrap() {
                columns.push((row.get(1).unwrap().clone(), row.get(6).unwrap().clone()));
            }
            assert_eq!(columns, expected);
            assert_eq!(current.c_reprepare_status(), (execution, false));
            current.reset().unwrap();
        }
        current.finalize().unwrap();
    }

    let mut table_valued = cx.prepare(
        "SELECT name,hidden FROM pragma_table_xinfo('shared_meta') ORDER BY cid"
    ).unwrap();
    for _ in 0..2 {
        let mut markers = Vec::new();
        while let StepResult::Row(row) = table_valued.step().unwrap() {
            markers.push(row.get(1).unwrap().clone());
        }
        assert_eq!(markers, [0, 0, 2].map(Value::Integer));
        assert_eq!(table_valued.c_reprepare_status().0, 0);
        table_valued.reset().unwrap();
    }
}

#[test]
fn group65_utc_applies_weekday_after_the_earlier_date_clock_is_computed() {
    let db = Connection::open_in_memory().unwrap();
    let result = db
        .query(
            "SELECT
                datetime('-4714-01-01T ','weekday -2','utc')
                    IS datetime('2000-01-01 12:00','weekday -2','utc'),
                datetime('-4714-02-31 12:34:56.789Z','subsec','weekday 6.0','utc','subsec')
                    IS datetime('2000-01-01','utc','subsec'),
                strftime('%F|%f|%J|%s',CAST('-4714-01-01 06:07:08-05:30' AS BLOB),'weekday -0','utc','localtime','subsecond')
                    IS strftime('%F|%f|%J|%s','2000-01-01','weekday -0','utc','localtime','subsecond'),
                datetime('-9999-12-31 24:00:00','weekday 1.5','utc') IS NULL",
            &[],
        )
        .unwrap();
    assert_eq!(result.rows[0].values(), &[const { Value::Integer(1) }; 4]);
}

#[test]
fn group65_utc_applies_clock_shift_only_after_civil_fields_clear() {
    let db = Connection::open_in_memory().unwrap();
    let result = db
        .query(
            "SELECT
                datetime('-4714-01-01T ','+02:15:36.452','utc')
                    IS datetime('2000-01-01','utc'),
                datetime('-4714-02-31 12:34:56.789Z','subsec','-00:00:00.001','utc','subsec')
                    IS datetime('2000-01-01','utc','subsec'),
                strftime('%F|%f|%J|%s',CAST('-4714-01-01 06:07:08-05:30' AS BLOB),'-00:00:00.001','utc','localtime','subsecond')
                    IS strftime('%F|%f|%J|%s','2000-01-01','-00:00:00.001','utc','localtime','subsecond'),
                datetime('-9999-12-31 24:00:00','+24:00:01','utc') IS NULL",
            &[],
        )
        .unwrap();
    assert_eq!(result.rows[0].values(), &[const { Value::Integer(1) }; 4]);
}

#[test]
fn group65_utc_applies_packed_days_after_computing_the_earlier_date_clock() {
    let db = Connection::open_in_memory().unwrap();
    let result = db
        .query(
            "SELECT
                datetime('-4714-01-01T ','+0000-00-15','utc')
                    IS datetime('2000-01-01 12:00','+0000-00-15','utc'),
                datetime('-4714-02-31 12:34:56.789Z','subsec','-0000-00-30','utc','subsec')
                    IS datetime('2000-01-01','utc','subsec'),
                strftime('%F|%f|%J|%s',CAST('-4714-01-01 06:07:08-05:30' AS BLOB),'+00000-00-01','utc','localtime','subsecond')
                    IS strftime('%F|%f|%J|%s','2000-01-01','+00000-00-01','utc','localtime','subsecond'),
                datetime('-9999-12-31 24:00:00','+0000-00-31','utc') IS NULL",
            &[],
        )
        .unwrap();
    assert_eq!(result.rows[0].values(), &[const { Value::Integer(1) }; 4]);
}

#[test]
fn group65_argumentless_table_metadata_keeps_columns_and_expires_after_first_run() {
    let cx = Connection::open_in_memory().unwrap();
    cx.execute_batch(
        "CREATE TABLE ledger(ledger_key INTEGER PRIMARY KEY);
         CREATE TEMP TABLE local_data(local_key INTEGER PRIMARY KEY);
         ATTACH DATABASE ':memory:' AS attached;
         CREATE TABLE attached.archive(archive_key INTEGER PRIMARY KEY);",
    )
    .unwrap();
    let columns = ["cid", "name", "type", "notnull", "dflt_value", "pk", "hidden"];
    for (family, names) in [
        ("table_info", &columns[..6]),
        ("table_xinfo", &columns[..]),
    ] {
        for (index, schema) in ["", "main.", "temp.", "attached."].iter().enumerate() {
            let sql = format!("PRAGMA {schema}{family}");
            let mut legacy = cx.prepare_v1(&sql).unwrap();
            let mut current = cx.prepare(&sql).unwrap();
            assert_eq!(legacy.column_names(), names);
            assert_eq!(current.column_names(), names);
            cx.execute_batch(&format!(
                "CREATE TABLE after_{family}_{index}(new_key INTEGER PRIMARY KEY)"
            ))
            .unwrap();

            legacy.reset().unwrap();
            assert!(matches!(legacy.step().unwrap(), StepResult::Done));
            assert_eq!(legacy.column_names(), names);
            legacy.reset().unwrap();
            assert_eq!(legacy.step().unwrap_err().code, ErrorCode::Error);
            assert!(legacy.c_v1_expired_before_run());
            assert_eq!(legacy.c_reprepare_status(), (0, false));
            assert_eq!(legacy.reset().unwrap_err().code, ErrorCode::Schema);
            legacy.finalize().unwrap();

            for execution in 0..2 {
                assert!(matches!(current.step().unwrap(), StepResult::Done));
                assert_eq!(current.column_names(), names);
                assert_eq!(current.c_reprepare_status(), (execution, false));
                current.reset().unwrap();
            }
            current.finalize().unwrap();
        }

        let mut table_valued = cx.prepare(&format!("SELECT cid FROM pragma_{family}()")).unwrap();
        for _ in 0..2 {
            assert!(matches!(table_valued.step().unwrap(), StepResult::Done));
            assert_eq!(table_valued.c_reprepare_status(), (0, false));
            table_valued.reset().unwrap();
        }
    }
}

#[test]
fn group65_utc_applies_packed_calendar_remainders_after_civil_fields_clear() {
    let db = Connection::open_in_memory().unwrap();
    let result = db
        .query(
            "SELECT
                datetime('-4714-01-01T ','+0001-01-15','utc')
                    IS datetime('2000-01-01 12:00','+0000-00-15','utc'),
                datetime('-4714-02-31','subsec','-0002-08-01','utc','subsec')
                    IS datetime('2000-01-01 12:00','-0000-00-01','utc','subsec'),
                strftime('%F|%f|%J|%s',CAST('-4714-01-01 06:07:08-05:30' AS BLOB),'+00001-00-20','utc','localtime','subsecond')
                    IS strftime('%F|%f|%J|%s','2000-01-01','+00001-00-20','utc','localtime','subsecond'),
                datetime('-4714-01-01 06:07:08-05:30','+9999-11-30','utc')
                    IS datetime('2000-01-01','utc')",
            &[],
        )
        .unwrap();
    assert_eq!(result.rows[0].values(), &[const { Value::Integer(1) }; 4]);
}


struct ScopedTempDir(PathBuf);

impl ScopedTempDir {
    fn new(prefix: &str) -> Self {
        static NEXT_ID: AtomicUsize = AtomicUsize::new(1);
        let id = NEXT_ID.fetch_add(1, AtomicOrdering::Relaxed);
        let dir = std::env::temp_dir().join(format!("sqliters-{prefix}-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for ScopedTempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn group65_packed_calendar_before_utc_uses_the_retained_civil_clock() {
    let db = Connection::open_in_memory().unwrap();
    let result = db
        .query(
            "SELECT
                datetime('-4714-12-31 06:07:08.123','+0001-00-00','utc')
                    IS datetime('-4713-12-31 06:07:08.123','utc'),
                datetime('-4714-12-31 06:07:08.123Z','subsec','+0001-00-00','utc')
                    IS '-4713-12-31 06:07:08.123',
                date('-4714-12-31 06:07:08.123+00:00','+0002-02-01','utc')
                    IS '-4711-03-04',
                datetime('-4714-12-31 06:07:08.123Z','subsec','-0001-02-03','utc')
                    IS datetime('2000-01-01','utc')",
            &[],
        )
        .unwrap();
    assert_eq!(result.rows[0].values(), &[const { Value::Integer(1) }; 4]);
}

#[test]
fn group65_fk_two_direct_actions_with_two_terminal_actions_match_sqlite_counter() {
    let branch_a = "CREATE TABLE branch_a(k INTEGER UNIQUE
        REFERENCES parent(k) ON UPDATE CASCADE DEFERRABLE INITIALLY DEFERRED);";
    let branch_b = "CREATE TABLE branch_b(k INTEGER UNIQUE
        REFERENCES parent(k) ON UPDATE SET NULL DEFERRABLE INITIALLY DEFERRED);";
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        for (first, second) in [(branch_a, branch_b), (branch_b, branch_a)] {
            let db = Connection::open_in_memory().unwrap();
            db.execute_batch(&format!(
                "PRAGMA encoding='{encoding}';
                 PRAGMA foreign_keys=ON;
                 CREATE TABLE parent(k TEXT PRIMARY KEY) WITHOUT ROWID;
                 {first}
                 {second}
                 CREATE TABLE tail_a(k INTEGER DEFAULT 10
                     REFERENCES branch_a(k) ON UPDATE SET DEFAULT);
                 CREATE TABLE tail_b(k INTEGER
                     REFERENCES branch_b(k) ON UPDATE CASCADE);
                 INSERT INTO parent VALUES('007'),('7'),('10');
                 INSERT INTO branch_a VALUES(7),(10);
                 INSERT INTO branch_b VALUES(7);
                 INSERT INTO tail_a VALUES(7);
                 INSERT INTO tail_b VALUES(7);",
            ))
            .unwrap();
            let count = |sql: &str| db.query(sql, &[]).unwrap().rows[0].get_i64(0).unwrap();
            let check_actions = || {
                assert_eq!(count("SELECT count(*) FROM branch_a WHERE k=6"), 1);
                assert_eq!(count("SELECT count(*) FROM branch_b WHERE k IS NULL"), 1);
                assert_eq!(count("SELECT count(*) FROM tail_a WHERE k=10"), 1);
                assert_eq!(count("SELECT count(*) FROM tail_b WHERE k IS NULL"), 1);
                assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
            };

            db.execute_batch("BEGIN; UPDATE parent SET k='6' WHERE k='007'").unwrap();
            check_actions();
            let error = db.execute("COMMIT").unwrap_err();
            assert_eq!(error.extended_code, sqliters::types::extended::SQLITE_CONSTRAINT_FOREIGNKEY);
            assert!(!db.is_autocommit());
            db.execute_batch("ROLLBACK").unwrap();
            for table in ["parent", "branch_a", "branch_b", "tail_a", "tail_b"] {
                assert_eq!(count(&format!("SELECT count(*) FROM {table} WHERE k=7")), 1);
            }

            db.execute("UPDATE parent SET k='6' WHERE k='7'").unwrap();
            check_actions();
            assert_eq!(
                db.query("PRAGMA integrity_check", &[]).unwrap().rows[0].get_str(0),
                Some("ok"),
            );
        }
    }
}

#[test]
fn group65_writable_user_version_and_application_id_header_setters() {
    let tmp = ScopedTempDir::new("header-setters");
    for (idx, (enc, journal)) in [
        ("UTF-8", "delete"),
        ("UTF-8", "wal"),
        ("UTF-16le", "delete"),
        ("UTF-16be", "wal"),
    ]
    .into_iter()
    .enumerate()
    {
        let path = tmp.path().join(format!("hdr_{idx}.sqlite"));
        let db = Connection::open(&path).unwrap();
        db.execute_batch(&format!(
            "PRAGMA encoding='{enc}'; PRAGMA page_size=512; PRAGMA journal_mode={journal};
             CREATE TABLE stable(id INTEGER PRIMARY KEY, v TEXT NOT NULL);
             INSERT INTO stable VALUES(1,'alpha'),(2,'bravo');
             PRAGMA main.user_version=7; PRAGMA main.application_id=42;"
        ))
        .unwrap();
        db.execute_batch("BEGIN; PRAGMA main.user_version=305419896; PRAGMA main.application_id=1414745938; ROLLBACK;")
            .unwrap();
        assert_eq!(db.query("PRAGMA main.user_version", &[]).unwrap().rows[0].get_i64(0), Some(7));
        assert_eq!(db.query("PRAGMA main.application_id", &[]).unwrap().rows[0].get_i64(0), Some(42));
        db.execute_batch("BEGIN; PRAGMA main.user_version=19; PRAGMA main.application_id=23; COMMIT;")
            .unwrap();
        drop(db);
        let reopened = Connection::open(&path).unwrap();
        assert_eq!(reopened.query("PRAGMA main.user_version", &[]).unwrap().rows[0].get_i64(0), Some(19));
        assert_eq!(reopened.query("PRAGMA main.application_id", &[]).unwrap().rows[0].get_i64(0), Some(23));
        assert_eq!(reopened.query("PRAGMA integrity_check", &[]).unwrap().rows[0].get_str(0), Some("ok"));
    }
}

#[test]
fn group65_eight_table_four_schema_inner_preserves_sparse_catalog_bindings() {
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        for reversed in [false, true] {
            let db = Connection::open_in_memory().unwrap();
            db.execute_batch(&format!(
                "PRAGMA encoding='{encoding}'; PRAGMA foreign_keys=ON;
                 CREATE TABLE main.ta(id INTEGER PRIMARY KEY,p INTEGER,marker INTEGER);
                 INSERT INTO main.ta VALUES(1,1,101);"
            ))
            .unwrap();
            let mut attached = ["aux", "other", "third", "spare", "archive", "vault", "backup", "reserve", "extra", "top"];
            if reversed {
                attached.reverse();
            }
            for schema in attached {
                db.execute_batch(&format!("ATTACH ':memory:' AS {schema}")).unwrap();
            }
            for (schema, table, marker) in [
                ("aux", "tb", 202),
                ("backup", "tc", 1103),
                ("top", "td", 1404),
                ("aux", "te", 205),
                ("backup", "tf", 1106),
                ("top", "tg", 1407),
                ("backup", "th", 1108),
                ("top", "th", 1408),
            ] {
                db.execute_batch(&format!(
                    "CREATE TABLE {schema}.{table}(id INTEGER PRIMARY KEY,p INTEGER,marker INTEGER);
                     INSERT INTO {schema}.{table} VALUES(1,1,{marker}),(2,2,{});",
                    1000 + marker
                ))
                .unwrap();
            }

            let sql = "SELECT a.marker AS a,b.marker AS b,c.marker AS c,d.marker AS d,
                              e.marker AS e,f.marker AS f,g.marker AS g,h.marker+0*length(?1) AS h
                       FROM ta AS a INNER JOIN tb AS b ON a.p=b.id INNER JOIN tc AS c ON b.p=c.id
                       INNER JOIN td AS d ON c.p=d.id INNER JOIN te AS e ON d.p=e.id
                       INNER JOIN tf AS f ON e.p=f.id INNER JOIN tg AS g ON f.p=g.id
                       INNER JOIN th AS h ON g.p=h.id";
            let mut legacy = db.prepare_v1(sql).unwrap();
            let mut modern = db.prepare(sql).unwrap();
            for stmt in [&mut legacy, &mut modern] {
                stmt.bind_text(1, "猫").unwrap();
            }
            let last = if reversed { 1408 } else { 1108 };
            let read = |stmt: &mut sqliters::Statement, shadowed, reprepares| {
                let mut rows = Vec::new();
                while let StepResult::Row(row) = stmt.step().unwrap() {
                    rows.push(row.values().to_vec());
                }
                let first = if shadowed { 601 } else { 101 };
                let markers = [first, 202, 1103, 1404, 205, 1106, 1407, last];
                let mut expected = vec![markers.map(Value::Integer).to_vec()];
                if shadowed {
                    expected.push(markers.map(|m| Value::Integer(1000 + m)).to_vec());
                }
                assert_eq!(rows, expected);
                stmt.reset().unwrap();
                assert_eq!(stmt.c_reprepare_status().0, reprepares);
            };

            read(&mut legacy, false, 0);
            read(&mut modern, false, 0);
            db.execute_batch("CREATE TABLE spare.unrelated(id INTEGER PRIMARY KEY)").unwrap();
            read(&mut legacy, false, 0);
            read(&mut modern, false, 0);
            db.execute_batch(
                "CREATE TEMP TABLE ta(id INTEGER PRIMARY KEY,p INTEGER,marker INTEGER);
                 INSERT INTO temp.ta VALUES(1,1,601),(2,2,1601);",
            )
            .unwrap();
            assert_eq!(legacy.step().unwrap_err().code, ErrorCode::Schema);
            assert_eq!(legacy.reset().unwrap_err().code, ErrorCode::Schema);
            legacy.finalize().unwrap();
            read(&mut modern, true, 1);
            db.execute_batch("ALTER TABLE backup.tc ADD COLUMN note TEXT").unwrap();
            read(&mut modern, true, 2);
            modern.finalize().unwrap();
        }
    }
}

#[test]
fn group65_add_column_keeps_the_strict_virtual_type_check_diagnostic() {
    let cx = Connection::open_in_memory().unwrap();
    cx.execute_batch(
        "PRAGMA foreign_keys=ON;
         CREATE TABLE parent(id INTEGER PRIMARY KEY);
         INSERT INTO parent VALUES(1);
         CREATE TABLE child(id INTEGER PRIMARY KEY,pid INTEGER REFERENCES parent(id),n INTEGER) STRICT;
         INSERT INTO child VALUES(1,1,2);
         CREATE TABLE marker(id INTEGER PRIMARY KEY);",
    )
    .unwrap();
    const ADD: &str =
        "ALTER TABLE child ADD COLUMN v INTEGER AS (abs(n)+0.25) VIRTUAL CHECK(v>0)";
    for extended in [false, true] {
        let expected = if extended {
            sqliters::types::extended::SQLITE_CONSTRAINT_DATATYPE
        } else {
            ErrorCode::Constraint as i32
        };
        for legacy in [false, true] {
            cx.execute_batch("BEGIN IMMEDIATE; INSERT INTO marker VALUES(7)")
                .unwrap();
            let mut stmt = if legacy { cx.prepare_v1(ADD) } else { cx.prepare(ADD) }.unwrap();
            stmt.set_c_nested_extended_codes(extended);
            let step = stmt.step().unwrap_err();
            if legacy {
                assert_eq!(step.code, ErrorCode::Error);
                assert_eq!(step.message, "cannot store REAL value in INTEGER column child.v");
                assert!(stmt.c_nested_write_diagnostic());
            } else {
                assert_eq!(step.code, ErrorCode::Constraint);
                assert_eq!(step.extended_code, expected);
                assert_eq!(step.message, "constraint failed");
            }
            assert_eq!(step.c_offset(), -1);
            let reset = stmt.reset().unwrap_err();
            assert_eq!(reset.extended_code, expected);
            assert_eq!(reset.message, "constraint failed");
            stmt.finalize().unwrap();
            assert!(!cx.is_autocommit());
            let state = cx
                .query(
                    "SELECT (SELECT count(*) FROM marker), (SELECT count(*) FROM pragma_table_xinfo('child'))",
                    &[],
                )
                .unwrap();
            assert_eq!(state.rows, vec![sqliters::Row::new(vec![Value::Integer(1), Value::Integer(3)])]);
            cx.execute_batch("ROLLBACK").unwrap();
        }
    }

    let default = cx
        .execute_batch("ALTER TABLE child ADD COLUMN bad INTEGER DEFAULT 'text'")
        .unwrap_err();
    assert_eq!(default.code, ErrorCode::Error);
    assert_eq!(default.message, "type mismatch on DEFAULT");
    cx.execute_batch("ALTER TABLE child ADD COLUMN v INTEGER AS (abs(n)+1) VIRTUAL NOT NULL")
        .unwrap();
    assert_eq!(cx.query("SELECT v FROM child", &[]).unwrap().rows, vec![sqliters::Row::new(vec![Value::Integer(3)])]);
    assert!(cx.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
    assert_eq!(cx.query("PRAGMA integrity_check", &[]).unwrap().rows, vec![sqliters::Row::new(vec![Value::text("ok")])]);
}

#[test]
fn group65_unary_plus_single_bound_bit_or_limit_and_asc_nulls_last_sort() {
    let db = Connection::open_in_memory().unwrap();
    db.register_collation("REV_ASCII", |a, b| b.cmp(a)).unwrap();
    db.execute_batch(
        "CREATE TABLE items(id INTEGER PRIMARY KEY, k TEXT) STRICT;
         INSERT INTO items VALUES(1,'alpha'),(2,NULL),(3,'charlie'),(4,'bravo'),(5,NULL);",
    )
    .unwrap();

    let mut limit_stmt = db
        .prepare("SELECT id FROM items WHERE id >= 1 ORDER BY k COLLATE REV_ASCII LIMIT +(?1 | 1)")
        .unwrap();
    limit_stmt.bind(1, 2i64).unwrap();
    let mut ids = Vec::new();
    while let StepResult::Row(r) = limit_stmt.step().unwrap() {
        ids.push(r.get_i64(0).unwrap());
    }
    assert_eq!(ids, vec![2, 5, 3]);
    limit_stmt.finalize().unwrap();

    let mut sort_stmt = db
        .prepare("SELECT id FROM items ORDER BY k COLLATE REV_ASCII ASC NULLS LAST")
        .unwrap();
    let mut sorted = Vec::new();
    while let StepResult::Row(r) = sort_stmt.step().unwrap() {
        sorted.push(r.get_i64(0).unwrap());
    }
    assert_eq!(sorted, vec![3, 4, 1, 2, 5]);
    assert_eq!(sort_stmt.machine_stmt_status(sqliters::vdbe::vdbe::SQLITE_STMTSTATUS_SORT, false), 1);
    sort_stmt.finalize().unwrap();
}

#[test]
fn group65_self_fk_set_null_replace_and_trigger_enforce_foreign_keys() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(
        "PRAGMA foreign_keys = ON;
         CREATE TABLE t_6166(
             id INTEGER PRIMARY KEY,
             a INTEGER,
             b REAL REFERENCES t_6166(id) ON DELETE SET NULL,
             c INTEGER
         );
         CREATE TABLE t_6215(
             id INTEGER PRIMARY KEY,
             a BLOB,
             b REAL REFERENCES t_6215(id) ON DELETE SET NULL,
             c TEXT
         ) WITHOUT ROWID;
         CREATE TABLE t_6287(
             id INTEGER PRIMARY KEY,
             a REAL REFERENCES t_6287(id) ON DELETE SET NULL,
             b TEXT UNIQUE ON CONFLICT REPLACE
         );
         CREATE VIEW v_6287 AS SELECT id, a, b FROM t_6287;
         CREATE TRIGGER v_6287_ii INSTEAD OF INSERT ON v_6287 BEGIN
             INSERT INTO t_6287(id, a, b) VALUES(NEW.id, NEW.a, NEW.b);
         END;",
    )
    .unwrap();

    // 1. 6166 shape: REPLACE inside BEGIN + SAVEPOINT must reject dangling self-FK and not bump total_changes
    db.execute_batch("BEGIN; INSERT INTO t_6166 VALUES(10, 1, 10.0, 1); SAVEPOINT s1;").unwrap();
    let before_total = db.total_changes();
    let err_6166 = db
        .execute("REPLACE INTO t_6166(id, a, b, c) VALUES(NULL, 1, 2.0, 4)")
        .unwrap_err();
    assert_eq!(err_6166.extended_code, sqliters::types::extended::SQLITE_CONSTRAINT_FOREIGNKEY);
    assert_eq!(db.changes(), 0);
    assert_eq!(db.total_changes(), before_total);
    db.execute_batch("ROLLBACK TO s1; COMMIT;").unwrap();

    // 2. 6215 shape: multi-row REPLACE ... RETURNING where earlier row is replaced leaving dangling self-FK
    let mut st_6215 = db
        .prepare("REPLACE INTO t_6215(id, a, b, c) VALUES(3, x'00', 3.0, 'ok'), (3, x'01', 99.0, 'bad') RETURNING id")
        .unwrap();
    let err_6215 = st_6215.step().unwrap_err();
    assert_eq!(err_6215.extended_code, sqliters::types::extended::SQLITE_CONSTRAINT_FOREIGNKEY);
    assert_eq!(st_6215.reset().unwrap_err().extended_code, sqliters::types::extended::SQLITE_CONSTRAINT_FOREIGNKEY);
    st_6215.finalize().unwrap();
    assert_eq!(db.query("SELECT count(*) FROM t_6215", &[]).unwrap().rows[0].get_i64(0), Some(0));

    // 3. 6287 shape: UNIQUE ON CONFLICT REPLACE table, both via INSTEAD OF trigger and UPSERT RETURNING
    let err_trig = db
        .execute("REPLACE INTO v_6287(id, a, b) VALUES(9, 6.0, 'dup')")
        .unwrap_err();
    assert_eq!(err_trig.extended_code, sqliters::types::extended::SQLITE_CONSTRAINT_FOREIGNKEY);
    let err_upsert = db
        .execute("INSERT INTO t_6287(id, a, b) VALUES(10, 53.0, 'u1') ON CONFLICT(id) DO NOTHING RETURNING id")
        .unwrap_err();
    assert_eq!(err_upsert.extended_code, sqliters::types::extended::SQLITE_CONSTRAINT_FOREIGNKEY);

    // Valid self-referential rows AND valid ON DELETE SET NULL action still succeed cleanly
    db.execute_batch(
        "INSERT INTO t_6287(id, a, b) VALUES(1, 1.0, 'k1'), (2, 1.0, 'k2');
         REPLACE INTO v_6287(id, a, b) VALUES(3, 1.0, 'k2');
         DELETE FROM t_6287 WHERE id = 1;",
    )
    .unwrap();
    assert_eq!(
        db.query("SELECT id, a FROM t_6287", &[]).unwrap().rows,
        vec![sqliters::Row::new(vec![Value::Integer(3), Value::Null])]
    );
    assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
    assert_eq!(db.query("PRAGMA integrity_check", &[]).unwrap().rows[0].get_str(0), Some("ok"));
}

#[test]
fn group65_returning_vm_step_progress_cancel_and_forms() {
    use sqliters::types::RowMutationOp;
    use sqliters::vdbe::vdbe::SQLITE_STMTSTATUS_VM_STEP;

    // Part A: Terminal progress callback boundary (57, 60, 61 rollback vs 62 persist) across MEMORY, DELETE, WAL
    let tmp = ScopedTempDir::new("returning-terminal");
    for (j_idx, journal) in ["MEMORY", "DELETE", "WAL"].into_iter().enumerate() {
        for mode in ["baseline", "terminal", "before-terminal"] {
            let db = if journal == "MEMORY" {
                Connection::open_in_memory().unwrap()
            } else {
                let p = tmp.path().join(format!("term_{j_idx}_{mode}.sqlite"));
                let c = Connection::open(&p).unwrap();
                c.execute_batch(&format!("PRAGMA journal_mode={journal};")).unwrap();
                c
            };
            db.execute_batch(
                "PRAGMA foreign_keys=ON;
                 CREATE TABLE item(k INTEGER PRIMARY KEY, label TEXT);",
            )
            .unwrap();
            let cb_count = Arc::new(AtomicUsize::new(0));
            let cancel_at = match mode {
                "baseline" => usize::MAX,
                "terminal" => 62,
                "before-terminal" => 61,
                _ => unreachable!(),
            };
            {
                let cb_clone = Arc::clone(&cb_count);
                db.progress_handler(
                    1,
                    Some(Box::new(move || {
                        let n = cb_clone.fetch_add(1, AtomicOrdering::SeqCst) + 1;
                        n == cancel_at
                    })),
                )
                .unwrap();
            }
            let mut st = db
                .prepare("INSERT INTO item VALUES(10,'one'),(20,'two') RETURNING k;")
                .unwrap();
            assert!(matches!(st.step().unwrap(), StepResult::Row(_)));
            assert_eq!(st.machine_stmt_status(SQLITE_STMTSTATUS_VM_STEP, false), 57);
            assert_eq!(cb_count.load(AtomicOrdering::SeqCst), 57);
            assert!(matches!(st.step().unwrap(), StepResult::Row(_)));
            assert_eq!(st.machine_stmt_status(SQLITE_STMTSTATUS_VM_STEP, false), 60);
            assert_eq!(cb_count.load(AtomicOrdering::SeqCst), 60);
            match mode {
                "baseline" => {
                    assert_eq!(st.step().unwrap(), StepResult::Done);
                    assert_eq!(st.machine_stmt_status(SQLITE_STMTSTATUS_VM_STEP, false), 62);
                    assert_eq!(cb_count.load(AtomicOrdering::SeqCst), 62);
                    st.reset().unwrap();
                }
                "terminal" => {
                    let e = st.step().unwrap_err();
                    assert_eq!(e.code, ErrorCode::Interrupt);
                    assert_eq!(st.machine_stmt_status(SQLITE_STMTSTATUS_VM_STEP, false), 62);
                    assert_eq!(cb_count.load(AtomicOrdering::SeqCst), 62);
                    assert_eq!(st.reset().unwrap_err().code, ErrorCode::Interrupt);
                }
                "before-terminal" => {
                    let e = st.step().unwrap_err();
                    assert_eq!(e.code, ErrorCode::Interrupt);
                    assert_eq!(st.machine_stmt_status(SQLITE_STMTSTATUS_VM_STEP, false), 61);
                    assert_eq!(cb_count.load(AtomicOrdering::SeqCst), 61);
                    assert_eq!(st.reset().unwrap_err().code, ErrorCode::Interrupt);
                }
                _ => unreachable!(),
            }
            st.finalize().unwrap();
            db.progress_handler(0, None).unwrap();

            let expected_rows = if mode == "before-terminal" { 0 } else { 2 };
            assert_eq!(
                db.query("SELECT count(*) FROM item", &[]).unwrap().rows[0].get_i64(0),
                Some(expected_rows)
            );
            assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
            assert_eq!(db.query("PRAGMA integrity_check", &[]).unwrap().rows[0].get_str(0), Some("ok"));
        }
    }

    // Part B: Constraint error terminal callback catch-up inside explicit BEGIN + V1 vs V2 step-2 interrupt
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(
        "PRAGMA foreign_keys=ON;
         CREATE TABLE parent(id INTEGER PRIMARY KEY);
         INSERT INTO parent VALUES(1);
         CREATE TABLE item(id INTEGER PRIMARY KEY, owner INTEGER REFERENCES parent(id), value TEXT);
         INSERT INTO item VALUES(1,1,'a'),(2,1,'b'),(3,1,'c'),(4,1,'d'),(5,1,'e'),(6,1,'f');",
    )
    .unwrap();
    db.execute_batch("BEGIN; INSERT INTO item VALUES(99, 1, 'keep');").unwrap();
    let cb_err = Arc::new(AtomicUsize::new(0));
    {
        let cb_clone = Arc::clone(&cb_err);
        db.progress_handler(
            1,
            Some(Box::new(move || {
                cb_clone.fetch_add(1, AtomicOrdering::SeqCst);
                false
            })),
        )
        .unwrap();
    }
    let mut dup = db
        .prepare("INSERT INTO item(id, owner, value) VALUES(10, 1, 'ok'), (2, 1, 'dup') RETURNING id")
        .unwrap();
    let dup_err = dup.step().unwrap_err();
    assert_eq!(dup_err.extended_code, sqliters::types::extended::SQLITE_CONSTRAINT_PRIMARYKEY);
    let steps = dup.machine_stmt_status(SQLITE_STMTSTATUS_VM_STEP, false);
    assert_eq!(steps, 57);
    assert_eq!(cb_err.load(AtomicOrdering::SeqCst) as u32, steps);
    assert!(!db.is_autocommit());
    assert_eq!(dup.reset().unwrap_err().extended_code, sqliters::types::extended::SQLITE_CONSTRAINT_PRIMARYKEY);
    dup.finalize().unwrap();
    db.progress_handler(0, None).unwrap();
    assert_eq!(db.query("SELECT count(*) FROM item WHERE id=10", &[]).unwrap().rows[0].get_i64(0), Some(0));
    assert_eq!(db.query("SELECT count(*) FROM item WHERE id=99", &[]).unwrap().rows[0].get_i64(0), Some(1));
    db.execute_batch("COMMIT;").unwrap();

    // V1 vs V2 interrupt on step 2 (after first ROW) in both OFF and ON
    for v1 in [true, false] {
        let sql = "INSERT INTO item(id, owner, value) VALUES(20, 1, 'x'), (21, 1, 'y') RETURNING id";
        let mut s = if v1 { db.prepare_v1(sql).unwrap() } else { db.prepare(sql).unwrap() };
        assert!(matches!(s.step().unwrap(), StepResult::Row(_)));
        let c2 = Arc::new(AtomicUsize::new(0));
        let c2_clone = Arc::clone(&c2);
        db.progress_handler(
            1,
            Some(Box::new(move || c2_clone.fetch_add(1, AtomicOrdering::SeqCst) + 1 == 1)),
        )
        .unwrap();
        let err = s.step().unwrap_err();
        if v1 {
            assert_eq!(err.code, ErrorCode::Error);
        } else {
            assert_eq!(err.code, ErrorCode::Interrupt);
        }
        assert_eq!(s.reset().unwrap_err().code, ErrorCode::Interrupt);
        db.progress_handler(0, None).unwrap();
        s.finalize().unwrap();
        assert_eq!(db.query("SELECT count(*) FROM item WHERE id IN (20,21)", &[]).unwrap().rows[0].get_i64(0), Some(0));
    }

    // Part C: Other RETURNING forms (INSERT SELECT, UPSERT, REPLACE, view + INSTEAD OF trigger, UTF-16 fallback)
    db.execute_batch(
        "CREATE TABLE log_tbl(msg TEXT);
         CREATE VIEW item_v AS SELECT id, owner, value FROM item;
         CREATE TRIGGER item_v_ins INSTEAD OF INSERT ON item_v BEGIN
             INSERT INTO log_tbl VALUES(NEW.value);
         END;",
    )
    .unwrap();
    for sql in [
        "INSERT INTO item(id, owner, value) SELECT 30, 1, 'sel1' UNION ALL SELECT 31, 1, 'sel2' RETURNING id",
        "INSERT INTO item(id, owner, value) VALUES(30, 1, 'up1'), (32, 1, 'up2') ON CONFLICT(id) DO UPDATE SET value=excluded.value RETURNING id",
        "REPLACE INTO item(id, owner, value) VALUES(31, 1, 'rep1'), (33, 1, 'rep2') RETURNING id",
        "INSERT INTO item_v(id, owner, value) VALUES(40, 1, 'v1'), (41, 1, 'v2') RETURNING id",
    ] {
        let mut s = db.prepare(sql).unwrap();
        assert!(matches!(s.step().unwrap(), StepResult::Row(_)));
        let s1 = s.machine_stmt_status(SQLITE_STMTSTATUS_VM_STEP, false);
        assert!(matches!(s.step().unwrap(), StepResult::Row(_)));
        let s2 = s.machine_stmt_status(SQLITE_STMTSTATUS_VM_STEP, false);
        assert_eq!(s.step().unwrap(), StepResult::Done);
        let s3 = s.machine_stmt_status(SQLITE_STMTSTATUS_VM_STEP, false);
        assert!(s1 > 0 && s2 > s1 && s3 > s2, "expected live VM_STEP growth for {sql}: {s1} -> {s2} -> {s3}");
        s.finalize().unwrap();
    }

    let u16_db = Connection::open_in_memory().unwrap();
    u16_db.execute_batch("PRAGMA encoding='UTF-16le'; CREATE TABLE t16(id INTEGER PRIMARY KEY, v TEXT);").unwrap();
    let hooks = Arc::new(std::sync::Mutex::new(Vec::new()));
    {
        let h = Arc::clone(&hooks);
        u16_db
            .update_hook(Some(Box::new(move |op, _, tbl, rowid| {
                let kind = match op {
                    RowMutationOp::Insert => "I",
                    RowMutationOp::Update => "U",
                    RowMutationOp::Delete => "D",
                };
                h.lock().unwrap().push(format!("{kind}:{tbl}:{rowid}"));
            })))
            .unwrap();
    }
    let res16 = u16_db
        .query("INSERT INTO t16 VALUES(1, 'merhaba'), (2, 'dünya') RETURNING id, v", &[])
        .unwrap();
    assert_eq!(res16.rows.len(), 2);
    assert_eq!(*hooks.lock().unwrap(), vec!["I:t16:1", "I:t16:2"]);
}

#[test]
fn group65_create_index_progress_callbacks_cancel_and_returning_reprepare() {
    use sqliters::types::RowMutationOp;
    use sqliters::vdbe::vdbe::SQLITE_STMTSTATUS_VM_STEP;

    let is_on = true;

    let schema = "PRAGMA foreign_keys=ON;
        CREATE TABLE parent(id INTEGER PRIMARY KEY);
        INSERT INTO parent VALUES(1);
        CREATE TABLE item(id INTEGER PRIMARY KEY, owner INTEGER REFERENCES parent(id), value TEXT);
        INSERT INTO item VALUES(1,1,'start'),(2,1,'start'),(3,1,'start'),(4,1,'start'),(5,1,'start'),(6,1,'start');";
    let statements = [
        ("insert", 10i64, "INSERT INTO item(id,owner,value) VALUES(?1,1,'one'),(?2,1,'two') RETURNING id AS written,owner;", 35usize),
        ("update", 1i64, "UPDATE item SET value='updated' WHERE id BETWEEN ?1 AND ?2 RETURNING id AS written,owner;", 26usize),
        ("delete", 1i64, "DELETE FROM item WHERE id BETWEEN ?1 AND ?2 RETURNING id AS written,owner;", 17usize),
    ];
    let mut lines = Vec::new();
    for (label, first, sql, expected_ddl_cb) in statements {
        for api in 1..=2 {
            let db = Connection::open_in_memory().unwrap();
            db.execute_batch(schema).unwrap();
            let updates = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
            {
                let u = Arc::clone(&updates);
                db.update_hook(Some(Box::new(move |op, _, tbl, rowid| {
                    let act = match op {
                        RowMutationOp::Insert => "Insert",
                        RowMutationOp::Update => "Update",
                        RowMutationOp::Delete => "Delete",
                    };
                    u.lock().unwrap().push(format!("{act}:{tbl}:{rowid}"));
                })))
                .unwrap();
            }
            let mut s = if api == 1 { db.prepare_v1(sql).unwrap() } else { db.prepare(sql).unwrap() };
            let progress = Arc::new(AtomicUsize::new(0));
            {
                let p = Arc::clone(&progress);
                db.progress_handler(
                    4,
                    Some(Box::new(move || {
                        p.fetch_add(1, AtomicOrdering::SeqCst);
                        false
                    })),
                )
                .unwrap();
            }
            for pass in 0..3i64 {
                if api == 2 && pass == 2 {
                    let ddl_before = progress.load(AtomicOrdering::SeqCst);
                    let changes_before = db.changes();
                    db.execute("CREATE INDEX item_value ON item(value);").unwrap();
                    assert_eq!(db.changes(), changes_before, "CREATE INDEX must not overwrite changes()");
                    let ddl_delta = progress.load(AtomicOrdering::SeqCst) - ddl_before;
                    assert_eq!(ddl_delta, expected_ddl_cb, "CREATE INDEX callback mismatch for {label}");
                }
                let id = first + pass * 2;
                s.bind(1, id).unwrap();
                s.bind(2, id + 1).unwrap();
                let before_vm = s.machine_stmt_status(SQLITE_STMTSTATUS_VM_STEP, false);
                let cols = s.column_names().join(",");
                lines.push(format!("{label}|{api}|{pass}|before|{before_vm}|{cols}"));
                let step_limit = if pass == 0 { 1 } else { 3 };
                for step_idx in 0..step_limit {
                    let outcome = match s.step().unwrap() {
                        StepResult::Row(r) => format!("{}:{}", r.get_i64(0).unwrap(), r.get_i64(1).unwrap()),
                        StepResult::Done => "done".to_string(),
                    };
                    let observed = s.machine_stmt_status(SQLITE_STMTSTATUS_VM_STEP, false);
                    let prog = progress.load(AtomicOrdering::SeqCst);
                    let upd = updates.lock().unwrap().join(",");
                    lines.push(format!("{label}|{api}|{pass}|step{step_idx}|{outcome}|{observed}|{prog}|{upd}"));
                    if pass == 1 && step_idx == 0 {
                        let cleared = s.machine_stmt_status(SQLITE_STMTSTATUS_VM_STEP, true);
                        assert_eq!(observed, cleared);
                        let after_clear = s.machine_stmt_status(SQLITE_STMTSTATUS_VM_STEP, false);
                        lines.push(format!("{label}|{api}|{pass}|clear|{cleared}|{after_clear}"));
                    }
                }
                s.reset().unwrap();
                let reset_vm = s.machine_stmt_status(SQLITE_STMTSTATUS_VM_STEP, false);
                let prog = progress.load(AtomicOrdering::SeqCst);
                let upd = updates.lock().unwrap().join(",");
                lines.push(format!("{label}|{api}|{pass}|reset|{reset_vm}|{prog}|{upd}"));
            }
            db.progress_handler(0, None).unwrap();
            s.finalize().unwrap();
            assert!(db.query("PRAGMA foreign_key_check;", &[]).unwrap().rows.is_empty());
            assert_eq!(db.query("PRAGMA integrity_check;", &[]).unwrap().rows[0].get_str(0), Some("ok"));
        }
    }
    let _ = is_on;
    let ref_path = Path::new("/home/hakan/github/sqliters/target/perf-work/returning-c-ddl-progress.dqjS29g7/reference.txt");
    if ref_path.is_file() {
        let expected_lines: Vec<String> = fs::read_to_string(ref_path)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        assert_eq!(lines, expected_lines);
    }

    let seed_ten_rows = |db: &Connection| {
        db.execute_batch(schema).unwrap();
        db.execute_batch("INSERT INTO item VALUES(10,1,'a'),(11,1,'b'),(12,1,'c'),(13,1,'d');").unwrap();
    };
    for (cancel_cb, should_persist, use_v1) in [(1usize, false, false), (20, false, false), (33, false, false), (34, true, false), (35, true, true)] {
        let db = Connection::open_in_memory().unwrap();
        seed_ten_rows(&db);
        let cnt = Arc::new(AtomicUsize::new(0));
        {
            let c = Arc::clone(&cnt);
            db.progress_handler(
                4,
                Some(Box::new(move || c.fetch_add(1, AtomicOrdering::SeqCst) + 1 == cancel_cb)),
            )
            .unwrap();
        }
        let ddl = "CREATE INDEX item_value ON item(value);";
        let mut st = if use_v1 { db.prepare_v1(ddl).unwrap() } else { db.prepare(ddl).unwrap() };
        let err = st.step().unwrap_err();
        if use_v1 {
            assert_eq!(err.code, ErrorCode::Error);
        } else {
            assert_eq!(err.code, ErrorCode::Interrupt);
        }
        assert_eq!(st.reset().unwrap_err().code, ErrorCode::Interrupt);
        st.finalize().unwrap();
        db.progress_handler(0, None).unwrap();
        let idx_count = db
            .query("SELECT count(*) FROM sqlite_master WHERE type='index' AND name='item_value'", &[])
            .unwrap()
            .rows[0]
            .get_i64(0)
            .unwrap();
        assert_eq!(idx_count, i64::from(should_persist), "cancel_cb={cancel_cb}");
        assert_eq!(db.query("PRAGMA integrity_check;", &[]).unwrap().rows[0].get_str(0), Some("ok"));
    }

    let db = Connection::open_in_memory().unwrap();
    seed_ten_rows(&db);
    db.execute_batch(
        "ATTACH ':memory:' AS aux;
         CREATE TABLE aux.t_aux(id INTEGER PRIMARY KEY, k TEXT);
         INSERT INTO aux.t_aux VALUES(1,'x'),(2,'y');
         CREATE TEMP TABLE t_tmp(id INTEGER PRIMARY KEY, k TEXT);
         INSERT INTO t_tmp VALUES(1,'x'),(2,'y');
         CREATE INDEX item_value ON item(value);
         CREATE INDEX IF NOT EXISTS item_value ON item(value);
         CREATE INDEX aux.idx_aux ON t_aux(k);
         CREATE INDEX temp.idx_tmp ON t_tmp(k);",
    )
    .unwrap();
    db.execute_batch("BEGIN; INSERT INTO item VALUES(99, 1, 'start');").unwrap();
    let uniq_err = db.execute("CREATE UNIQUE INDEX item_uniq_val ON item(value);").unwrap_err();
    assert_eq!(uniq_err.extended_code, sqliters::types::extended::SQLITE_CONSTRAINT_UNIQUE);
    assert!(!db.is_autocommit());
    db.execute_batch("COMMIT;").unwrap();
    assert_eq!(db.query("PRAGMA main.integrity_check;", &[]).unwrap().rows[0].get_str(0), Some("ok"));
    assert_eq!(db.query("PRAGMA aux.integrity_check;", &[]).unwrap().rows[0].get_str(0), Some("ok"));
    assert_eq!(db.query("PRAGMA temp.integrity_check;", &[]).unwrap().rows[0].get_str(0), Some("ok"));
}

#[test]
fn group65_bea52d9_fk_integrity_dml_api_counters_and_autoinc_lifo() {
    use sqliters::types::extended::{SQLITE_CONSTRAINT_FOREIGNKEY, SQLITE_CONSTRAINT_TRIGGER};
    use std::process::Command;

    let tmp_base = std::env::temp_dir().join(format!("sqliters_fk_dml_autoinc_{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp_base);
    fs::create_dir_all(&tmp_base).unwrap();

    for (idx, jmode) in ["DELETE", "WAL"].iter().enumerate() {
        let db_path = tmp_base.join(format!("fk_case_{idx}.db"));
        let db = Connection::open(&db_path).unwrap();
        db.execute_batch(&format!(
            "PRAGMA journal_mode={jmode};
             PRAGMA foreign_keys=ON;
             CREATE TABLE parent(id INTEGER PRIMARY KEY, code TEXT UNIQUE);
             CREATE TABLE child(
                 id INTEGER PRIMARY KEY,
                 pid INTEGER NOT NULL REFERENCES parent(id) ON DELETE RESTRICT,
                 d_pid INTEGER REFERENCES parent(id) DEFERRABLE INITIALLY DEFERRED
             );
             CREATE TABLE outer_ai(id INTEGER PRIMARY KEY AUTOINCREMENT, v TEXT);
             CREATE TABLE inner_ai(id INTEGER PRIMARY KEY AUTOINCREMENT, v TEXT);
             CREATE TRIGGER tr_outer_ai AFTER INSERT ON outer_ai BEGIN
                 INSERT INTO inner_ai(v) VALUES (NEW.v || '_in');
             END;"
        ))
        .unwrap();

        db.execute("INSERT INTO parent VALUES(1, 'p1'), (2, 'p2')").unwrap();
        assert_eq!(db.changes(), 2);
        assert_eq!(db.total_changes(), 2);
        assert_eq!(db.last_insert_rowid(), 2);

        db.execute("INSERT INTO child VALUES(10, 1, 2)").unwrap();
        assert_eq!(db.changes(), 1);
        assert_eq!(db.total_changes(), 3);
        assert_eq!(db.last_insert_rowid(), 10);

        // Ordinary immediate FK rejection in autocommit preserves prior rows & last_insert_rowid.
        let e1 = db.execute("INSERT INTO child VALUES(11, 999, 2)").unwrap_err();
        assert_eq!(e1.extended_code, SQLITE_CONSTRAINT_FOREIGNKEY);
        assert!(db.is_autocommit());
        assert_eq!(db.changes(), 0);
        assert_eq!(db.total_changes(), 3);
        assert_eq!(db.last_insert_rowid(), 10);

        // Parent delete restriction inside explicit BEGIN rolls back only the statement, keeping tx open.
        db.execute_batch("BEGIN; INSERT INTO child VALUES(12, 2, 1);").unwrap();
        assert_eq!(db.changes(), 1);
        let tc_before = db.total_changes();
        // ON DELETE RESTRICT raises SQLITE_CONSTRAINT_TRIGGER (1811) in SQLite, rolling back only
        // the statement while keeping the outer transaction open.
        let e2 = db.execute("DELETE FROM parent WHERE id = 1").unwrap_err();
        assert_eq!(e2.extended_code, SQLITE_CONSTRAINT_TRIGGER);
        assert!(!db.is_autocommit());
        assert_eq!(db.changes(), 0);
        assert_eq!(db.total_changes(), tc_before);
        assert_eq!(
            db.query("SELECT id FROM child ORDER BY id", &[])
                .unwrap()
                .rows
                .iter()
                .map(|r| r.get_i64(0).unwrap())
                .collect::<Vec<_>>(),
            vec![10, 12]
        );
        db.execute_batch("COMMIT;").unwrap();

        // Deferred FK rejection at COMMIT leaves outer tx open; ROLLBACK restores clean state.
        db.execute_batch("BEGIN; INSERT INTO child VALUES(13, 1, 777);").unwrap();
        let e3 = db.execute("COMMIT").unwrap_err();
        assert_eq!(e3.extended_code, SQLITE_CONSTRAINT_FOREIGNKEY);
        assert!(!db.is_autocommit());
        db.execute_batch("ROLLBACK;").unwrap();
        assert!(db.is_autocommit());

        // Trigger + outer AUTOINCREMENT populates sqlite_sequence in C's LIFO pToplevel->pAinc order:
        // inner_ai gets rowid 1, outer_ai gets rowid 2 (seeds 6116 / 6391 fix).
        db.execute("INSERT INTO outer_ai(v) VALUES('alpha')").unwrap();
        let seq_rows: Vec<(i64, String, i64)> = db
            .query("SELECT rowid, name, seq FROM sqlite_sequence ORDER BY rowid", &[])
            .unwrap()
            .rows
            .iter()
            .map(|r| (r.get_i64(0).unwrap(), r.get_str(1).unwrap().to_owned(), r.get_i64(2).unwrap()))
            .collect();
        assert_eq!(
            seq_rows,
            vec![(1, "inner_ai".to_owned(), 1), (2, "outer_ai".to_owned(), 1)]
        );
        assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
        assert_eq!(db.query("PRAGMA integrity_check", &[]).unwrap().rows[0].get_str(0), Some("ok"));
        db.try_close().unwrap();

        // Reopen with SQLiters AND pinned C sqlite3 (if present in PATH) to verify physical health & rows.
        let reopen = Connection::open(&db_path).unwrap();
        reopen.execute_batch("PRAGMA foreign_keys=ON;").unwrap();
        assert!(reopen.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
        assert_eq!(reopen.query("PRAGMA integrity_check", &[]).unwrap().rows[0].get_str(0), Some("ok"));
        assert_eq!(
            reopen
                .query("SELECT id FROM child ORDER BY id", &[])
                .unwrap()
                .rows
                .iter()
                .map(|r| r.get_i64(0).unwrap())
                .collect::<Vec<_>>(),
            vec![10, 12]
        );
        reopen.try_close().unwrap();

        let c_bin = Path::new("/home/hakan/github/sqliters/target/perf-work/bin/sqlite3");
        if c_bin.is_file() {
            let out = Command::new(c_bin)
                .arg(&db_path)
                .arg("PRAGMA foreign_keys=ON; PRAGMA foreign_key_check; PRAGMA integrity_check; SELECT rowid||':'||name||':'||seq FROM sqlite_sequence ORDER BY rowid;")
                .output()
                .unwrap();
            assert!(out.status.success(), "C sqlite3 failed: {:?}", String::from_utf8_lossy(&out.stderr));
            assert_eq!(
                String::from_utf8_lossy(&out.stdout).trim(),
                "ok\n1:inner_ai:1\n2:outer_ai:1"
            );
        }
    }
    let _ = fs::remove_dir_all(&tmp_base);
}

#[test]
fn group65_bea52d9_returning_off_on_utf16_and_engine_fallback_parity() {
    use sqliters::AuthorizerResult;
    use sqliters::types::RowMutationOp;
    use sqliters::vdbe::vdbe::{SQLITE_STMTSTATUS_REPREPARE, SQLITE_STMTSTATUS_VM_STEP};

    // 1. Verify all 8 RETURNING forms across UTF-8 and UTF-16le match pinned C 3.54.1 VM_STEP,
    //    callback count, and interleaved progress/update_hook ordering on `"vdbe"`.
    let expected_forms = [
        ("ins_vals", "INSERT INTO item(id,owner,value) VALUES(10,1,'one'),(11,1,'two') RETURNING id, value", [78u32, 82, 84], [19usize, 20, 21],
         "P1,P2,P3,P4,P5,P6,P7,P8,P9,P10,I:item:10,P11,P12,P13,P14,P15,P16,I:item:11,P17,P18,P19,S1:100,P20,S2:100,P21,S3:101"),
        ("upd", "UPDATE item SET value='u' WHERE id IN (1,2) RETURNING id, value", [72, 76, 78], [18, 19, 19],
         "P1,P2,P3,P4,P5,P6,P7,U:item:1,P8,P9,P10,P11,P12,U:item:2,P13,P14,P15,P16,P17,P18,S1:100,P19,S2:100,S3:101"),
        ("del", "DELETE FROM item WHERE id IN (5,6) RETURNING id, value", [67, 71, 73], [16, 17, 18],
         "P1,P2,P3,P4,P5,P6,P7,P8,D:item:5,P9,P10,P11,D:item:6,P12,P13,P14,P15,P16,S1:100,P17,S2:100,P18,S3:101"),
        ("ins_sel", "INSERT INTO item(id,owner,value) SELECT 30, 1, 'sel1' UNION ALL SELECT 31, 1, 'sel2' RETURNING id", [75, 78, 80], [18, 19, 20],
         "P1,P2,P3,P4,P5,P6,P7,P8,P9,P10,I:item:30,P11,P12,P13,P14,P15,I:item:31,P16,P17,P18,S1:100,P19,S2:100,P20,S3:101"),
        ("upsert", "INSERT INTO item(id,owner,value) VALUES(30,1,'up1'),(32,1,'up2') ON CONFLICT(id) DO UPDATE SET value=excluded.value RETURNING id", [79, 82, 84], [19, 20, 21],
         "P1,P2,P3,P4,P5,P6,U:item:30,P7,P8,P9,P10,P11,P12,P13,P14,P15,P16,I:item:32,P17,P18,P19,S1:100,P20,S2:100,P21,S3:101"),
        ("replace", "REPLACE INTO item(id,owner,value) VALUES(31,1,'rep1'),(33,1,'rep2') RETURNING id", [86, 89, 91], [21, 22, 22],
         "P1,P2,P3,P4,P5,P6,P7,P8,P9,P10,P11,P12,I:item:31,P13,P14,P15,P16,P17,P18,I:item:33,P19,P20,P21,S1:100,P22,S2:100,S3:101"),
        ("view_trig", "INSERT INTO item_v(id,owner,value) VALUES(40,1,'v1'),(41,1,'v2') RETURNING id", [72, 75, 77], [18, 18, 19],
         "P1,P2,P3,P4,P5,P6,P7,P8,I:log_tbl:1,P9,P10,P11,P12,P13,I:log_tbl:2,P14,P15,P16,P17,P18,S1:100,S2:100,P19,S3:101"),
        ("tbl_trig", "INSERT INTO trig_tbl(id,v) VALUES(1,'t1'),(2,'t2') RETURNING id", [77, 80, 82], [19, 20, 20],
         "P1,P2,P3,P4,P5,I:trig_tbl:1,P6,P7,P8,P9,I:log_tbl:3,P10,P11,P12,I:trig_tbl:2,P13,P14,P15,I:log_tbl:4,P16,P17,P18,P19,S1:100,P20,S2:100,S3:101"),
    ];

    for enc_pragma in ["", "PRAGMA encoding='UTF-16le';"] {
        let db = Connection::open_in_memory().unwrap();
        if !enc_pragma.is_empty() {
            db.execute_batch(enc_pragma).unwrap();
        }
        db.execute_batch(
            "PRAGMA foreign_keys=ON;
             CREATE TABLE parent(id INTEGER PRIMARY KEY);
             INSERT INTO parent VALUES(1);
             CREATE TABLE item(id INTEGER PRIMARY KEY, owner INTEGER REFERENCES parent(id), value TEXT);
             INSERT INTO item VALUES(1,1,'a'),(2,1,'b'),(3,1,'c'),(4,1,'d'),(5,1,'e'),(6,1,'f');
             CREATE TABLE log_tbl(msg TEXT);
             CREATE VIEW item_v AS SELECT id, owner, value FROM item;
             CREATE TRIGGER item_v_ins INSTEAD OF INSERT ON item_v BEGIN INSERT INTO log_tbl VALUES(NEW.value); END;
             CREATE TABLE trig_tbl(id INTEGER PRIMARY KEY, v TEXT);
             CREATE TRIGGER trig_tbl_ai AFTER INSERT ON trig_tbl BEGIN INSERT INTO log_tbl VALUES(NEW.v); END;",
        )
        .unwrap();

        for (name, sql, exp_vm, exp_cb, exp_ev) in expected_forms {
            let evs = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
            let calls = Arc::new(AtomicUsize::new(0));
            {
                let ev_u = Arc::clone(&evs);
                db.update_hook(Some(Box::new(move |op, _, tbl, rowid| {
                    let k = match op {
                        RowMutationOp::Insert => "I",
                        RowMutationOp::Update => "U",
                        RowMutationOp::Delete => "D",
                    };
                    ev_u.lock().unwrap().push(format!("{k}:{tbl}:{rowid}"));
                })))
                .unwrap();
                let ev_p = Arc::clone(&evs);
                let c_p = Arc::clone(&calls);
                db.progress_handler(
                    4,
                    Some(Box::new(move || {
                        let n = c_p.fetch_add(1, AtomicOrdering::SeqCst) + 1;
                        ev_p.lock().unwrap().push(format!("P{n}"));
                        false
                    })),
                )
                .unwrap();
            }
            let mut st = db.prepare(sql).unwrap();
            for step_i in 0..3 {
                let res = st.step().unwrap();
                assert_eq!(st.last_execution_path(), "vdbe", "form={name} enc={enc_pragma}");
                let rc = match res {
                    StepResult::Row(_) => 100,
                    StepResult::Done => 101,
                };
                evs.lock().unwrap().push(format!("S{}:{rc}", step_i + 1));
                assert_eq!(st.machine_stmt_status(SQLITE_STMTSTATUS_VM_STEP, false), exp_vm[step_i], "form={name} step={step_i}");
                assert_eq!(calls.load(AtomicOrdering::SeqCst), exp_cb[step_i], "form={name} step={step_i}");
            }
            assert_eq!(evs.lock().unwrap().join(","), exp_ev, "form={name} enc={enc_pragma}");
            st.reset().unwrap();
            st.finalize().unwrap();
            db.progress_handler(0, None).unwrap();
            db.update_hook(None).unwrap();
        }
    }

    // 2. Verify MEMORY, DELETE journal, and WAL pre-commit (61 -> 0 rows) vs terminal (62 -> 2 rows)
    //    and step-1 (1 -> 0 rows) + ROW2 (58 -> 0 rows) cancellation, V1 vs V2 error codes, open BEGIN
    //    rollback, and reopen persistence across BOTH `"vdbe"` and `"vdbe"` fallback (`authorizer`).
    let tmp_dir = std::env::temp_dir().join(format!("sqliters_ret_modes_{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp_dir);
    fs::create_dir_all(&tmp_dir).unwrap();

    for force_engine in [false, true] {
        for storage in ["MEMORY", "DELETE", "WAL"] {
            for (cancel_at, use_v1, outer_begin, expected_rows) in [
                (1u32, false, false, 0i64),
                (58, true, true, 0),
                (61, false, false, 0),
                (61, true, true, 0),
                (62, false, false, 2),
                (62, true, false, 2),
            ] {
                let path = tmp_dir.join(format!("ret_{force_engine}_{storage}_{cancel_at}_{use_v1}_{outer_begin}.db"));
                let db = if storage == "MEMORY" {
                    Connection::open_in_memory().unwrap()
                } else {
                    Connection::open(&path).unwrap()
                };
                if storage != "MEMORY" {
                    db.execute_batch(&format!("PRAGMA journal_mode={storage};")).unwrap();
                }
                db.execute_batch("PRAGMA foreign_keys=ON; CREATE TABLE item(k INTEGER PRIMARY KEY, label TEXT);").unwrap();
                if force_engine {
                    db.set_authorizer(Some(Box::new(|_, _, _, _, _| AuthorizerResult::Ok))).unwrap();
                }
                if outer_begin {
                    db.execute_batch("BEGIN; INSERT INTO item VALUES(1, 'seed');").unwrap();
                    assert!(!db.is_autocommit());
                }
                let sql = "INSERT INTO item VALUES(10,'one'),(20,'two') RETURNING k;";
                let mut st = if use_v1 { db.prepare_v1(sql).unwrap() } else { db.prepare(sql).unwrap() };
                let cnt = Arc::new(AtomicUsize::new(0));
                {
                    let c = Arc::clone(&cnt);
                    db.progress_handler(
                        1,
                        Some(Box::new(move || (c.fetch_add(1, AtomicOrdering::SeqCst) + 1) as u32 >= cancel_at)),
                    )
                    .unwrap();
                }
                let exp_path = if force_engine { "vdbe" } else { "vdbe" };
                let mut terminal_err = None;
                for _ in 0..3 {
                    match st.step() {
                        Ok(StepResult::Row(_)) => assert_eq!(st.last_execution_path(), exp_path),
                        Ok(StepResult::Done) => panic!("expected interrupt at {cancel_at}"),
                        Err(e) => {
                            assert_eq!(st.last_execution_path(), exp_path);
                            terminal_err = Some(e);
                            break;
                        }
                    }
                }
                let err = terminal_err.expect("must interrupt");
                assert_eq!(err.code, if use_v1 { ErrorCode::Error } else { ErrorCode::Interrupt });
                assert_eq!(st.reset().unwrap_err().code, ErrorCode::Interrupt);
                db.progress_handler(0, None).unwrap();
                st.finalize().unwrap();
                // SQLITE_INTERRUPT on a write statement rolls back any open outer transaction too.
                assert!(db.is_autocommit());
                let live_cnt = db.query("SELECT count(*) FROM item", &[]).unwrap().rows[0].get_i64(0).unwrap();
                assert_eq!(live_cnt, expected_rows, "storage={storage} force_engine={force_engine} cancel={cancel_at}");

                if storage != "MEMORY" {
                    db.try_close().unwrap();
                    let reopened = Connection::open(&path).unwrap();
                    assert_eq!(
                        reopened.query("SELECT count(*) FROM item", &[]).unwrap().rows[0].get_i64(0).unwrap(),
                        expected_rows
                    );
                    assert_eq!(reopened.query("PRAGMA integrity_check", &[]).unwrap().rows[0].get_str(0), Some("ok"));
                    reopened.try_close().unwrap();
                }
            }
        }

        // V2 REPREPARE counter across schema change on both `"vdbe"` and `"vdbe"`.
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE t(id INTEGER PRIMARY KEY, v TEXT);").unwrap();
        if force_engine {
            db.set_authorizer(Some(Box::new(|_, _, _, _, _| AuthorizerResult::Ok))).unwrap();
        }
        let mut st = db.prepare("INSERT INTO t VALUES(?1, 'x') RETURNING id;").unwrap();
        st.bind(1, Value::Integer(1)).unwrap();
        assert!(matches!(st.step().unwrap(), StepResult::Row(_)));
        assert_eq!(st.step().unwrap(), StepResult::Done);
        st.reset().unwrap();
        assert_eq!(st.machine_stmt_status(SQLITE_STMTSTATUS_REPREPARE, false), 0);
        db.execute_batch("CREATE INDEX idx_t_v ON t(v);").unwrap();
        st.bind(1, Value::Integer(2)).unwrap();
        assert!(matches!(st.step().unwrap(), StepResult::Row(_)));
        assert_eq!(st.last_execution_path(), if force_engine { "vdbe" } else { "vdbe" });
        assert_eq!(st.machine_stmt_status(SQLITE_STMTSTATUS_REPREPARE, true), 1);
        assert_eq!(st.machine_stmt_status(SQLITE_STMTSTATUS_REPREPARE, false), 0);
        assert_eq!(st.step().unwrap(), StepResult::Done);
        st.finalize().unwrap();
    }
    let _ = fs::remove_dir_all(&tmp_dir);
}

#[test]
fn group65_engine_create_index_counts_generated_setup() {
    use sqliters::AuthorizerResult;
    use sqliters::vdbe::vdbe::SQLITE_STMTSTATUS_VM_STEP;

    // C SQLite 3.54.1 at the first Goto (progress cancellation) and at DONE
    // on an empty table, where no row contributes to the scan count.
    for (condition, c_at_goto, c_at_done) in [
        // (trunk C, release build: CREATE INDEX also runs OP_NoWriter)
        ("", 3, 27),
        ("WHERE v IS NOT NULL", 3, 27),
        ("WHERE v IS NULL", 3, 27),
        ("WHERE v >= w", 3, 27),
        ("WHERE v >= 4", 4, 28),
        ("WHERE v >= 4 AND v < 7", 5, 29),
        ("WHERE 1", 3, 27),
    ] {
        for cancel in [true, false] {
            let db = Connection::open_in_memory().unwrap();
            db.execute_batch("CREATE TABLE t(id INTEGER PRIMARY KEY,v INT,w INT);").unwrap();
            db.set_authorizer(Some(Box::new(|_, _, _, _, _| AuthorizerResult::Ok))).unwrap();
            let mut stmt = db.prepare(&format!("CREATE INDEX ix ON t(v) {condition}")).unwrap();
            let callbacks = Arc::new(AtomicUsize::new(0));
            let expected = if cancel {
                let calls = Arc::clone(&callbacks);
                db.progress_handler(1, Some(Box::new(move || {
                    calls.fetch_add(1, AtomicOrdering::SeqCst);
                    true
                }))).unwrap();
                assert_eq!(stmt.step().unwrap_err().code, ErrorCode::Interrupt);
                c_at_goto
            } else {
                assert_eq!(stmt.step().unwrap(), StepResult::Done);
                c_at_done
            };
            assert_eq!(stmt.last_execution_path(), "vdbe");
            let steps = stmt.machine_stmt_status(SQLITE_STMTSTATUS_VM_STEP, false);
            assert_eq!(steps, expected, "condition={condition:?} cancel={cancel}");
            assert_eq!(callbacks.load(AtomicOrdering::SeqCst), usize::from(cancel));
            db.progress_handler(0, None).unwrap();
            if cancel {
                assert_eq!(stmt.reset().unwrap_err().code, ErrorCode::Interrupt);
            }
            stmt.finalize().unwrap();
            let result = db.query("SELECT count(*) FROM sqlite_schema WHERE name='ix'", &[]).unwrap();
            assert_eq!(result.rows[0].get_i64(0), Some(i64::from(!cancel)));
            eprintln!("condition={condition:?} cancel={cancel} C_VM_STEP={expected} Rust_VM_STEP={steps}");
        }
    }
}

#[test]
fn group65_engine_create_index_counts_partial_scan_rows() {
    use sqliters::AuthorizerResult;
    use sqliters::vdbe::vdbe::{SQLITE_STMTSTATUS_SORT, SQLITE_STMTSTATUS_VM_STEP};

    // trunk C (release build) with the handler disabled and with period 4.
    // The column comparison also visits a different number of predicate opcodes.
    for (filter, input, c_steps, c_callbacks, expected_rows) in [
        // (trunk C, release build)
        ("v >= 4", "(1,1,4),(2,2,4),(3,2,4),(4,3,4)", 40, 15, &[][..]),
        ("v >= 4", "(1,2,4),(2,3,4),(3,4,4),(4,5,4)", 56, 19, &[(3, 4), (4, 5)][..]),
        ("v >= 4", "(1,4,4),(2,5,4),(3,6,4),(4,7,4)", 72, 23, &[(1, 4), (2, 5), (3, 6), (4, 7)][..]),
        ("v >= w", "(1,2,3),(2,3,4),(3,4,3),(4,5,4)", 59, 19, &[(3, 4), (4, 5)][..]),
        ("1", "(1,2,4),(2,3,4),(3,4,4),(4,5,4)", 63, 20, &[(1, 2), (2, 3), (3, 4), (4, 5)][..]),
    ] {
        for period in [0, 4] {
            let db = Connection::open_in_memory().unwrap();
            db.execute_batch(&format!(
                "CREATE TABLE t(id INTEGER PRIMARY KEY,v INT,w INT); INSERT INTO t VALUES {input};",
            )).unwrap();
            db.set_authorizer(Some(Box::new(|_, _, _, _, _| AuthorizerResult::Ok))).unwrap();
            let mut stmt = db.prepare(&format!("CREATE INDEX ix ON t(v) WHERE {filter};")).unwrap();
            let callbacks = Arc::new(AtomicUsize::new(0));
            if period != 0 {
                let calls = Arc::clone(&callbacks);
                db.progress_handler(period, Some(Box::new(move || {
                    calls.fetch_add(1, AtomicOrdering::SeqCst);
                    false
                }))).unwrap();
            }
            assert_eq!(stmt.step().unwrap(), StepResult::Done);
            assert_eq!(stmt.last_execution_path(), "vdbe");
            let steps = stmt.machine_stmt_status(SQLITE_STMTSTATUS_VM_STEP, false);
            assert_eq!(steps, c_steps, "filter={filter} input={input} period={period}");
            assert_eq!(stmt.machine_stmt_status(SQLITE_STMTSTATUS_SORT, false), 1);
            let calls = callbacks.load(AtomicOrdering::SeqCst);
            assert_eq!(calls, if period == 0 { 0 } else { c_callbacks },
                "filter={filter} input={input} period={period}");
            db.progress_handler(0, None).unwrap();
            stmt.finalize().unwrap();

            let query = format!("SELECT id,v FROM t INDEXED BY ix WHERE {filter} ORDER BY v,id");
            if filter == "1" {
                // (trunk C: the planner cannot use the index of "WHERE 1" here)
                let error = db.query(&query, &[]).unwrap_err();
                assert_eq!(error.message, "no query solution");
                continue;
            }
            let result = db.query(&query, &[]).unwrap();
            let indexed: Vec<_> = result.rows.iter()
                .map(|row| (row.get_i64(0).unwrap(), row.get_i64(1).unwrap()))
                .collect();
            assert_eq!(indexed, expected_rows);
            let check = db.query("PRAGMA integrity_check", &[]).unwrap();
            assert_eq!(check.rows[0].get_str(0), Some("ok"));
            eprintln!("filter={filter} selected={} period={period} C_VM_STEP={c_steps} Rust_VM_STEP={steps} callbacks={calls}",
                indexed.len());
        }
    }
}

#[test]
fn group65_engine_create_index_partial_scan_cancels_at_first_next() {
    use sqliters::AuthorizerResult;
    use sqliters::vdbe::vdbe::SQLITE_STMTSTATUS_VM_STEP;

    // The second callback with period 4 runs at Next for both C profiles.
    for (input, c_steps) in [
        // (trunk C, release build)
        ("(1,2),(2,3),(3,4),(4,5)", 22),
        ("(1,4),(2,5),(3,6),(4,7)", 26),
    ] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "CREATE TABLE t(id INTEGER PRIMARY KEY,v INT); INSERT INTO t VALUES {input};",
        )).unwrap();
        db.set_authorizer(Some(Box::new(|_, _, _, _, _| AuthorizerResult::Ok))).unwrap();
        let mut stmt = db.prepare("CREATE INDEX ix ON t(v) WHERE v >= 4;").unwrap();
        let callbacks = Arc::new(AtomicUsize::new(0));
        let calls = Arc::clone(&callbacks);
        db.progress_handler(4, Some(Box::new(move || {
            calls.fetch_add(1, AtomicOrdering::SeqCst) + 1 == 2
        }))).unwrap();

        assert_eq!(stmt.step().unwrap_err().code, ErrorCode::Interrupt);
        assert_eq!(stmt.last_execution_path(), "vdbe");
        assert_eq!(stmt.machine_stmt_status(SQLITE_STMTSTATUS_VM_STEP, false), c_steps);
        assert_eq!(callbacks.load(AtomicOrdering::SeqCst), 2);
        db.progress_handler(0, None).unwrap();
        assert_eq!(stmt.reset().unwrap_err().code, ErrorCode::Interrupt);
        stmt.finalize().unwrap();
        let result = db.query("SELECT count(*) FROM sqlite_schema WHERE name='ix'", &[]).unwrap();
        assert_eq!(result.rows[0].get_i64(0), Some(0));
    }
}

#[test]
fn group65_engine_create_index_counts_expression_scan_rows() {
    use sqliters::AuthorizerResult;
    use sqliters::vdbe::vdbe::{SQLITE_STMTSTATUS_SORT, SQLITE_STMTSTATUS_VM_STEP};

    // trunk C (release build) with the handler disabled and with period 4.
    let input = "(1,2,7),(2,3,1),(3,4,6),(4,5,2)";
    for (keys, values, condition, c_steps, c_callbacks, expected_rows) in [
        (
            &["(v*2+1)"][..], input, "", 73, 23,
            &[(1, 5), (2, 7), (3, 9), (4, 11)][..],
        ),
        (
            &["(v-1)"][..], input, "", 68, 22,
            &[(1, 1), (2, 2), (3, 3), (4, 4)][..],
        ),
        (
            &["(abs(v))"][..], "(1,-4,7),(2,2,1),(3,-1,6),(4,0,2)", "", 67, 21,
            &[(4, 0), (3, 1), (2, 2), (1, 4)][..],
        ),
        (
            &["(v+1)", "(v*w)"][..], "(1,2,7),(2,2,1),(3,4,6),(4,5,2)", "", 80, 25,
            &[(2, 3), (1, 3), (3, 5), (4, 6)][..],
        ),
        (
            &["(v*2+1)"][..], input, "WHERE v>=4", 62, 20,
            &[(3, 9), (4, 11)][..],
        ),
    ] {
        let index_keys = keys.join(",");
        let first_key = keys[0];
        for period in [0, 4] {
            let db = Connection::open_in_memory().unwrap();
            db.execute_batch(&format!(
                "CREATE TABLE t(id INTEGER PRIMARY KEY,v INT,w INT); INSERT INTO t VALUES {values};",
            )).unwrap();
            db.set_authorizer(Some(Box::new(|_, _, _, _, _| AuthorizerResult::Ok))).unwrap();
            let mut stmt = db.prepare(&format!("CREATE INDEX ix ON t({index_keys}) {condition};")).unwrap();
            let callbacks = Arc::new(AtomicUsize::new(0));
            if period != 0 {
                let calls = Arc::clone(&callbacks);
                db.progress_handler(period, Some(Box::new(move || {
                    calls.fetch_add(1, AtomicOrdering::SeqCst);
                    false
                }))).unwrap();
            }
            assert_eq!(stmt.step().unwrap(), StepResult::Done);
            assert_eq!(stmt.last_execution_path(), "vdbe");
            let steps = stmt.machine_stmt_status(SQLITE_STMTSTATUS_VM_STEP, false);
            assert_eq!(steps, c_steps, "keys={index_keys} condition={condition:?} period={period}");
            assert_eq!(stmt.machine_stmt_status(SQLITE_STMTSTATUS_SORT, false), 1);
            let calls = callbacks.load(AtomicOrdering::SeqCst);
            assert_eq!(calls, if period == 0 { 0 } else { c_callbacks },
                "keys={index_keys} condition={condition:?} period={period}");
            db.progress_handler(0, None).unwrap();
            stmt.finalize().unwrap();

            let result = db.query(&format!(
                "SELECT id,{first_key} FROM t INDEXED BY ix {condition} ORDER BY {index_keys},id",
            ), &[]).unwrap();
            let indexed: Vec<_> = result.rows.iter()
                .map(|row| (row.get_i64(0).unwrap(), row.get_i64(1).unwrap()))
                .collect();
            assert_eq!(indexed, expected_rows);
            let check = db.query("PRAGMA integrity_check", &[]).unwrap();
            assert_eq!(check.rows[0].get_str(0), Some("ok"));
            eprintln!("keys={index_keys} condition={condition:?} period={period} C_VM_STEP={c_steps} Rust_VM_STEP={steps} callbacks={calls}");
        }
    }
}

#[test]
fn group65_bea52d9_create_index_off_on_utf16_and_engine_parity() {
    use sqliters::AuthorizerResult;
    use sqliters::vdbe::vdbe::{SQLITE_STMTSTATUS_REPREPARE, SQLITE_STMTSTATUS_SORT, SQLITE_STMTSTATUS_VM_STEP};

    let is_on = true;

    // 1. Verify 10 / 6 / 2 row profiles (35 / 26 / 17 callbacks, 117 / 81 / 45 VM_STEP, SORT=1;
    //    trunk C, release build)
    //    across UTF-8, UTF-16le, and forced Engine (`authorizer`), recording actual execution path.
    for (enc_pragma, force_auth) in [("", false), ("PRAGMA encoding='UTF-16le';", false), ("", true)] {
        for (rows, exp_vm, exp_cb) in [(10usize, 117u32, 35usize), (6, 81, 26), (2, 45, 17)] {
            let db = Connection::open_in_memory().unwrap();
            if !enc_pragma.is_empty() {
                db.execute_batch(enc_pragma).unwrap();
            }
            db.execute_batch(
                "PRAGMA foreign_keys=ON;
                 CREATE TABLE parent(id INTEGER PRIMARY KEY); INSERT INTO parent VALUES(1);
                 CREATE TABLE item(id INTEGER PRIMARY KEY, owner INTEGER REFERENCES parent(id), value TEXT);",
            )
            .unwrap();
            for r in 1..=rows {
                db.execute(&format!("INSERT INTO item VALUES({r}, 1, 'v{}')", r % 5)).unwrap();
            }
            if force_auth {
                db.set_authorizer(Some(Box::new(|_, _, _, _, _| AuthorizerResult::Ok))).unwrap();
            }
            let cb = Arc::new(AtomicUsize::new(0));
            {
                let c = Arc::clone(&cb);
                db.progress_handler(4, Some(Box::new(move || { c.fetch_add(1, AtomicOrdering::SeqCst); false }))).unwrap();
            }
            let mut st = db.prepare("CREATE INDEX item_value ON item(value);").unwrap();
            assert_eq!(st.step().unwrap(), StepResult::Done);
            // (UTF-16 databases run on the machine too; only the authorizer keeps the engine)
            let exp_path = if is_on && !force_auth { "vdbe" } else { "vdbe" };
            assert_eq!(st.last_execution_path(), exp_path);
            assert_eq!(st.machine_stmt_status(SQLITE_STMTSTATUS_VM_STEP, false), exp_vm);
            assert_eq!(st.machine_stmt_status(SQLITE_STMTSTATUS_SORT, false), 1);
            assert_eq!(cb.load(AtomicOrdering::SeqCst), exp_cb);
            st.finalize().unwrap();
            db.progress_handler(0, None).unwrap();
        }
    }

    // 2. Verify IF NOT EXISTS hit (VM_STEP=5, SORT=0) & new (VM_STEP=53, SORT=1), UNIQUE failure
    //    (VM_STEP=41, SORT=1) inside open BEGIN, V2 REPREPARE, and disk reopen persistence/usability
    //    across MEMORY, DELETE, and WAL.
    let tmp_dir = std::env::temp_dir().join(format!("sqliters_cidx_modes_{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp_dir);
    fs::create_dir_all(&tmp_dir).unwrap();

    for storage in ["MEMORY", "DELETE", "WAL"] {
        for (cancel_cb, use_v1, should_persist) in [(33usize, false, false), (34, false, true), (35, true, true)] {
            let path = tmp_dir.join(format!("cidx_{storage}_{cancel_cb}_{use_v1}.db"));
            let db = if storage == "MEMORY" {
                Connection::open_in_memory().unwrap()
            } else {
                Connection::open(&path).unwrap()
            };
            if storage != "MEMORY" {
                db.execute_batch(&format!("PRAGMA journal_mode={storage};")).unwrap();
            }
            db.execute_batch(
                "CREATE TABLE parent(id INTEGER PRIMARY KEY); INSERT INTO parent VALUES(1);
                 CREATE TABLE item(id INTEGER PRIMARY KEY, owner INTEGER REFERENCES parent(id), value TEXT);
                 INSERT INTO item VALUES(1,1,'s'),(2,1,'s'),(3,1,'s'),(4,1,'s'),(5,1,'s'),
                                        (6,1,'s'),(10,1,'a'),(11,1,'b'),(12,1,'c'),(13,1,'d');",
            )
            .unwrap();
            let cnt = Arc::new(AtomicUsize::new(0));
            {
                let c = Arc::clone(&cnt);
                db.progress_handler(4, Some(Box::new(move || c.fetch_add(1, AtomicOrdering::SeqCst) + 1 == cancel_cb))).unwrap();
            }
            let ddl = "CREATE INDEX item_value ON item(value);";
            let mut st = if use_v1 { db.prepare_v1(ddl).unwrap() } else { db.prepare(ddl).unwrap() };
            let err = st.step().unwrap_err();
            assert_eq!(err.code, if use_v1 { ErrorCode::Error } else { ErrorCode::Interrupt });
            assert_eq!(st.reset().unwrap_err().code, ErrorCode::Interrupt);
            st.finalize().unwrap();
            db.progress_handler(0, None).unwrap();

            let check_conn = |conn: &Connection| {
                let c = conn
                    .query("SELECT count(*) FROM sqlite_master WHERE type='index' AND name='item_value'", &[])
                    .unwrap()
                    .rows[0]
                    .get_i64(0)
                    .unwrap();
                assert_eq!(c, i64::from(should_persist));
                if should_persist {
                    let hit = conn
                        .query("SELECT id FROM item INDEXED BY item_value WHERE value='c'", &[])
                        .unwrap();
                    assert_eq!(hit.rows[0].get_i64(0), Some(12));
                } else {
                    assert!(conn.query("SELECT id FROM item INDEXED BY item_value WHERE value='c'", &[]).is_err());
                }
                assert_eq!(conn.query("PRAGMA integrity_check", &[]).unwrap().rows[0].get_str(0), Some("ok"));
            };
            check_conn(&db);
            if storage != "MEMORY" {
                db.try_close().unwrap();
                let reopened = Connection::open(&path).unwrap();
                check_conn(&reopened);
                reopened.try_close().unwrap();
            }
        }
    }

    // IF NOT EXISTS + UNIQUE fail counters + V2 REPREPARE on CREATE INDEX itself
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(
        "CREATE TABLE item(id INTEGER PRIMARY KEY, value TEXT);
         INSERT INTO item VALUES(1,'dup'),(2,'dup'),(3,'x');
         CREATE INDEX item_v1 ON item(value);",
    )
    .unwrap();
    let mut ine_hit = db.prepare("CREATE INDEX IF NOT EXISTS item_v1 ON item(value);").unwrap();
    assert_eq!(ine_hit.step().unwrap(), StepResult::Done);
    assert_eq!(ine_hit.machine_stmt_status(SQLITE_STMTSTATUS_VM_STEP, false), 5);
    assert_eq!(ine_hit.machine_stmt_status(SQLITE_STMTSTATUS_SORT, false), 0);
    ine_hit.reset().unwrap();
    db.execute_batch("DROP INDEX item_v1;").unwrap();
    assert_eq!(ine_hit.step().unwrap(), StepResult::Done);
    assert_eq!(ine_hit.machine_stmt_status(SQLITE_STMTSTATUS_REPREPARE, false), 1);
    assert_eq!(ine_hit.machine_stmt_status(SQLITE_STMTSTATUS_SORT, false), 1);
    ine_hit.finalize().unwrap();

    db.execute_batch("BEGIN;").unwrap();
    let mut u_fail = db.prepare("CREATE UNIQUE INDEX item_u ON item(value);").unwrap();
    let e = u_fail.step().unwrap_err();
    assert_eq!(e.extended_code, sqliters::types::extended::SQLITE_CONSTRAINT_UNIQUE);
    // (trunk C, release build)
    assert_eq!(u_fail.machine_stmt_status(SQLITE_STMTSTATUS_VM_STEP, false), 42);
    assert_eq!(u_fail.machine_stmt_status(SQLITE_STMTSTATUS_SORT, false), 1);
    assert!(!db.is_autocommit());
    assert_eq!(u_fail.reset().unwrap_err().extended_code, sqliters::types::extended::SQLITE_CONSTRAINT_UNIQUE);
    u_fail.finalize().unwrap();
    db.execute_batch("ROLLBACK;").unwrap();
    assert_eq!(db.query("PRAGMA integrity_check", &[]).unwrap().rows[0].get_str(0), Some("ok"));
    let _ = fs::remove_dir_all(&tmp_dir);
}

#[test]
fn group65_engine_update_returning_counts_only_selected_case_then() {
    use sqliters::AuthorizerResult;
    use sqliters::vdbe::vdbe::SQLITE_STMTSTATUS_VM_STEP;

    for (input, expected_delta, short_expected, long_expected) in [
        ("(1,2),(2,3),(3,4),(4,5)", 4, [8, 4, 10], [11, 4, 15]),
        ("(1,2),(2,6),(3,4),(4,8)", 0, [6, 4, 8], [6, 4, 8]),
        ("(1,2),(2,3),(3,5),(4,7)", 6, [8, 10, 12], [11, 15, 19]),
    ] {
        let run = |then_expr, expected| {
            let db = Connection::open_in_memory().unwrap();
            db.execute_batch(&format!(
                "CREATE TABLE t(id INTEGER PRIMARY KEY,v INT); INSERT INTO t VALUES {input};",
            )).unwrap();
            db.set_authorizer(Some(Box::new(|_, _, _, _, _| AuthorizerResult::Ok))).unwrap();
            let mut stmt = db.prepare(&format!(
                "UPDATE t SET v = CASE WHEN v % 2 THEN {then_expr} ELSE v END WHERE v >= 3 RETURNING id,v;",
            )).unwrap();
            let mut values = Vec::new();
            while let StepResult::Row(row) = stmt.step().unwrap() {
                values.push(row.get_i64(1).unwrap());
            }
            assert_eq!(stmt.last_execution_path(), "vdbe");
            assert_eq!(values, expected);
            stmt.machine_stmt_status(SQLITE_STMTSTATUS_VM_STEP, false)
        };

        // C SQLite 3.54.1 reports deltas 108-104, 100-100, and 112-106.
        // The second THEN body adds two opcodes per selected row. The shared
        // scan and ELSE paths cancel out in this comparison.
        let short_steps = run("v+5", short_expected);
        let long_steps = run("v+5+v", long_expected);
        assert_eq!(long_steps, short_steps + expected_delta, "input={input}");
        eprintln!("input={input}: VM_STEP {short_steps} -> {long_steps}");
    }
}

#[test]
fn group65_engine_update_returning_counts_else_only_on_fallthrough() {
    use sqliters::AuthorizerResult;
    use sqliters::vdbe::vdbe::SQLITE_STMTSTATUS_VM_STEP;

    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(
        "CREATE TABLE t(id INTEGER PRIMARY KEY,v INT);
         INSERT INTO t VALUES (1,6),(2,3),(3,4),(4,5);",
    ).unwrap();
    db.set_authorizer(Some(Box::new(|_, _, _, _, _| AuthorizerResult::Ok))).unwrap();
    let mut stmt = db.prepare(
        "UPDATE t SET v = CASE WHEN v % 2 THEN v+5 ELSE v END WHERE v >= 3 RETURNING id,v;",
    ).unwrap();

    let expected = [(1, 6), (2, 8), (3, 4), (4, 10)];
    let mut returned = Vec::new();
    while let StepResult::Row(row) = stmt.step().unwrap() {
        returned.push((row.get_i64(0).unwrap(), row.get_i64(1).unwrap()));
    }
    assert_eq!(stmt.last_execution_path(), "vdbe");
    assert_eq!(returned, expected);

    // All rows pass WHERE, so only CASE result-arm counts differ from a flat loop.
    // C SQLite 3.54.1 reports 128 VM steps on this input.
    assert_eq!(stmt.machine_stmt_status(SQLITE_STMTSTATUS_VM_STEP, false), 128);
    stmt.finalize().unwrap();

    let rows = db.query("SELECT id,v FROM t ORDER BY id", &[]).unwrap().rows;
    let stored: Vec<_> = rows.iter()
        .map(|row| (row.get_i64(0).unwrap(), row.get_i64(1).unwrap()))
        .collect();
    assert_eq!(stored, expected);
}

#[test]
fn group65_engine_update_returning_counts_filtered_scan_rows() {
    use sqliters::AuthorizerResult;
    use sqliters::vdbe::vdbe::SQLITE_STMTSTATUS_VM_STEP;

    // C SQLite 3.54.1 reports the counters at each ROW and at DONE.
    // Both statements visit four rows. The second collects no update keys.
    for (sql, expected_rows, expected_steps, expected_table) in [
        (
            "UPDATE t SET v = CASE WHEN v % 2 THEN v+5 ELSE v END WHERE v >= 3 RETURNING id,v;",
            &[(2, 8), (3, 4), (4, 10)][..],
            &[94, 98, 102, 104][..],
            [(1, 2), (2, 8), (3, 4), (4, 10)],
        ),
        (
            "UPDATE t SET v=v+1 WHERE v=99 RETURNING id,v;",
            &[][..],
            &[27][..],
            [(1, 2), (2, 3), (3, 4), (4, 5)],
        ),
    ] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE t(id INTEGER PRIMARY KEY,v INT);
             INSERT INTO t VALUES (1,2),(2,3),(3,4),(4,5);",
        ).unwrap();
        db.set_authorizer(Some(Box::new(|_, _, _, _, _| AuthorizerResult::Ok))).unwrap();
        let mut stmt = db.prepare(sql).unwrap();

        let mut returned = Vec::new();
        let mut steps = Vec::new();
        loop {
            let step = stmt.step().unwrap();
            steps.push(stmt.machine_stmt_status(SQLITE_STMTSTATUS_VM_STEP, false));
            match step {
                StepResult::Row(row) => returned.push((row.get_i64(0).unwrap(), row.get_i64(1).unwrap())),
                StepResult::Done => break,
            }
        }
        assert_eq!(stmt.last_execution_path(), "vdbe");
        assert_eq!(returned, expected_rows, "{sql}");
        assert_eq!(steps, expected_steps, "{sql}");
        stmt.finalize().unwrap();

        let changes = db.query("SELECT changes()", &[]).unwrap();
        assert_eq!(changes.rows[0].get_i64(0), Some(expected_rows.len() as i64));
        let rows = db.query("SELECT id,v FROM t ORDER BY id", &[]).unwrap().rows;
        let stored: Vec<_> = rows.iter()
            .map(|row| (row.get_i64(0).unwrap(), row.get_i64(1).unwrap()))
            .collect();
        assert_eq!(stored, expected_table);
    }
}

#[test]
fn group65_engine_update_returning_matches_c_over_scan_counts() {
    use sqliters::AuthorizerResult;
    use sqliters::vdbe::vdbe::SQLITE_STMTSTATUS_VM_STEP;

    // Measured on C SQLite 3.54.1. Hold the scan size and the match count
    // constant in separate controls so a fixed correction cannot pass.
    let cases: [(i64, i64, u32); 5] = [
        (10, 6, 196),
        (10, 2, 96),
        (16, 6, 214),
        (23, 11, 361),
        (500, 243, 7592),
    ];
    for (visited, matched, c_vm_steps) in cases {
        let db = Connection::open_in_memory().unwrap();
        let mut input = Vec::new();
        let mut expected_returned = Vec::new();
        let mut expected_table = Vec::new();
        for id in 1..=visited {
            let match_number = id * matched / visited;
            let accepts = match_number > (id - 1) * matched / visited;
            let v = if !accepts { 2 } else if match_number % 2 != 0 { 3 } else { 4 };
            input.push(format!("({id},{v})"));
            let stored = (id, if v == 3 { 8 } else { v });
            expected_table.push(stored);
            if accepts {
                expected_returned.push(stored);
            }
        }
        db.execute_batch(&format!(
            "CREATE TABLE t(id INTEGER PRIMARY KEY,v INT); INSERT INTO t VALUES {};",
            input.join(","),
        )).unwrap();
        db.set_authorizer(Some(Box::new(|_, _, _, _, _| AuthorizerResult::Ok))).unwrap();
        let mut stmt = db.prepare(
            "UPDATE t SET v = CASE WHEN v % 2 THEN v+5 ELSE v END WHERE v >= 3 RETURNING id,v;",
        ).unwrap();
        let mut returned = Vec::new();
        while let StepResult::Row(row) = stmt.step().unwrap() {
            returned.push((row.get_i64(0).unwrap(), row.get_i64(1).unwrap()));
        }
        assert_eq!(stmt.last_execution_path(), "vdbe");
        assert_eq!(returned.len(), matched as usize);
        assert_eq!(returned, expected_returned);
        let vm_steps = stmt.machine_stmt_status(SQLITE_STMTSTATUS_VM_STEP, false);
        assert_eq!(vm_steps, c_vm_steps, "visited={visited} matched={matched}");
        stmt.finalize().unwrap();

        let changes = db.query("SELECT changes()", &[]).unwrap();
        assert_eq!(changes.rows[0].get_i64(0), Some(matched));
        let table = db.query("SELECT id,v FROM t ORDER BY id", &[]).unwrap().rows;
        let stored: Vec<_> = table.iter()
            .map(|row| (row.get_i64(0).unwrap(), row.get_i64(1).unwrap()))
            .collect();
        assert_eq!(stored, expected_table);
        eprintln!("visited={visited} matched={matched} C_VM_STEP={c_vm_steps} Rust_VM_STEP={vm_steps}");
    }
}

#[test]
fn group65_engine_insert_select_returning_counts_source_scan_rows() {
    use sqliters::AuthorizerResult;
    use sqliters::vdbe::vdbe::SQLITE_STMTSTATUS_VM_STEP;

    // C SQLite 3.54.1 with the same source rows and RETURNING projection.
    let cases: [(i64, i64, i64, u32); 4] = [
        (4, 2, 10, 84),
        (10, 6, 1000, 210),
        (16, 6, 1000, 228),
        (10, 0, 1000, 48),
    ];
    for (visited, selected, offset, c_vm_steps) in cases {
        let db = Connection::open_in_memory().unwrap();
        let initial: Vec<_> = if visited == 4 {
            vec![(1, 2), (2, 3), (3, 4), (4, 5)]
        } else {
            (1..=visited)
                .map(|id| {
                    let passes = id * selected / visited > (id - 1) * selected / visited;
                    (id, if passes { 4 + id % 2 } else { 2 })
                })
                .collect()
        };
        let expected_returned: Vec<_> = initial.iter()
            .filter(|(_, v)| *v > 3)
            .map(|(id, v)| (id + offset, *v))
            .collect();
        assert_eq!(expected_returned.len(), selected as usize);
        let values: Vec<_> = initial.iter().map(|(id, v)| format!("({id},{v})")).collect();
        db.execute_batch(&format!(
            "CREATE TABLE t(id INTEGER PRIMARY KEY,v INT); INSERT INTO t VALUES {};",
            values.join(","),
        )).unwrap();
        db.set_authorizer(Some(Box::new(|_, _, _, _, _| AuthorizerResult::Ok))).unwrap();
        let mut stmt = db.prepare(&format!(
            "INSERT INTO t(id,v) SELECT id+{offset}, v FROM t WHERE v > 3 RETURNING id,v;",
        )).unwrap();
        let mut returned = Vec::new();
        let mut steps = Vec::new();
        loop {
            let step = stmt.step().unwrap();
            steps.push(stmt.machine_stmt_status(SQLITE_STMTSTATUS_VM_STEP, false));
            match step {
                StepResult::Row(row) => returned.push((row.get_i64(0).unwrap(), row.get_i64(1).unwrap())),
                StepResult::Done => break,
            }
        }
        assert_eq!(stmt.last_execution_path(), "vdbe");
        assert_eq!(returned, expected_returned);
        let vm_steps = *steps.last().unwrap();
        assert_eq!(vm_steps, c_vm_steps, "visited={visited} selected={selected}");
        if visited == 4 {
            assert_eq!(steps, [78, 82, 84]);
        }
        stmt.finalize().unwrap();

        let changes = db.query("SELECT changes()", &[]).unwrap();
        assert_eq!(changes.rows[0].get_i64(0), Some(selected));
        let table = db.query("SELECT id,v FROM t ORDER BY id", &[]).unwrap().rows;
        let stored: Vec<_> = table.iter()
            .map(|row| (row.get_i64(0).unwrap(), row.get_i64(1).unwrap()))
            .collect();
        let expected_table: Vec<_> = initial.into_iter().chain(expected_returned).collect();
        assert_eq!(stored, expected_table);
        eprintln!("visited={visited} selected={selected} C_VM_STEP={c_vm_steps} Rust_VM_STEP={vm_steps}");
    }
}

#[test]
fn group65_bea52d9_v1_catalog_reader_lifecycle() {
    use sqliters::vdbe::vdbe::SQLITE_STMTSTATUS_REPREPARE;

    let tmp_dir = std::env::temp_dir().join(format!("sqliters_v1_cat_{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp_dir);
    fs::create_dir_all(&tmp_dir).unwrap();
    let main_path = tmp_dir.join("main.db");
    let aux_path = tmp_dir.join("aux.db");

    // 1. Late DROP COLUMN inside open transaction: held V1, fresh V1, fresh V2, ordinary-target,
    //    ordinary-kept, unrelated-aux, unrelated-temp, commit-before, rollback-before, reopen health.
    {
        let db = Connection::open(&main_path).unwrap();
        db.execute_batch(&format!(
            "PRAGMA foreign_keys=ON;
             ATTACH '{}' AS aux;
             CREATE TABLE main.parent(id INTEGER PRIMARY KEY, note TEXT, memo TEXT);
             CREATE TABLE main.marker(v INTEGER);
             INSERT INTO main.parent VALUES(1, 'keep', 'gone');
             CREATE TRIGGER main.audit AFTER UPDATE ON parent BEGIN
                 SELECT main.parent.id, NEW.memo FROM main.parent;
             END;
             CREATE TABLE aux.other(id INTEGER PRIMARY KEY, x TEXT);
             INSERT INTO aux.other VALUES(1, 'ok');",
            aux_path.display()
        ))
        .unwrap();

        db.execute_batch("BEGIN IMMEDIATE; INSERT INTO main.marker VALUES(7);").unwrap();
        let mut held_v1 = db.prepare_v1("SELECT sql FROM main.sqlite_schema WHERE name='parent'").unwrap();
        let mut held_v2 = db.prepare("SELECT sql FROM main.sqlite_schema WHERE name='parent'").unwrap();

        // Late DROP COLUMN fails in trigger revalidation after bumping schema cookie.
        let mut drop_st = db.prepare("ALTER TABLE main.parent DROP COLUMN memo").unwrap();
        assert_eq!(drop_st.step().unwrap_err().code, ErrorCode::Error);
        let (d_code, d_msg, _) = db.c_connection_diagnostic();
        assert_eq!(d_code, ErrorCode::Error);
        assert!(d_msg.contains("NEW.memo"));
        assert_eq!(drop_st.reset().unwrap_err().code, ErrorCode::Error);
        drop_st.finalize().unwrap();

        // Unrelated aux & constant queries succeed without clearing main's cookie-ahead state.
        let mut aux_v1 = db.prepare_v1("SELECT sql FROM aux.sqlite_schema WHERE name='other'").unwrap();
        assert!(matches!(aux_v1.step().unwrap(), StepResult::Row(_)));
        aux_v1.reset().unwrap();
        aux_v1.finalize().unwrap();

        // Fresh V1 catalog query on main hits OP_Transaction cookie mismatch (step=1, reset=17) and clears stale cookie.
        let mut fresh_v1 = db.prepare_v1("SELECT sql FROM main.sqlite_schema WHERE name='parent'").unwrap();
        assert_eq!(fresh_v1.step().unwrap_err().code, ErrorCode::Error);
        assert_eq!(db.c_connection_diagnostic().1, "SQL logic error");
        assert_eq!(fresh_v1.reset().unwrap_err().code, ErrorCode::Schema);
        assert_eq!(db.c_connection_diagnostic().0, ErrorCode::Schema);
        assert_eq!(db.c_connection_diagnostic().1, "database schema has changed");
        fresh_v1.finalize().unwrap();

        // Held V1 still sees generation mismatch on step=1 (retaining "database schema has changed") & reset=17;
        // a 2nd attempt on held_v1 hits expired_before_run keeping diagnostic code 17!
        assert_eq!(held_v1.step().unwrap_err().code, ErrorCode::Error);
        assert_eq!(db.c_connection_diagnostic().1, "database schema has changed");
        assert_eq!(held_v1.reset().unwrap_err().code, ErrorCode::Schema);
        assert_eq!(held_v1.step().unwrap_err().code, ErrorCode::Error);
        assert_eq!(db.c_connection_diagnostic().0, ErrorCode::Schema);
        assert_eq!(held_v1.reset().unwrap_err().code, ErrorCode::Schema);
        held_v1.finalize().unwrap();

        // Held V2 automatically reprepares (`REPREPARE = 1`) and returns intact catalog row.
        let StepResult::Row(r_v2) = held_v2.step().unwrap() else { panic!("expected row"); };
        assert!(r_v2.get_str(0).unwrap().contains("memo TEXT"));
        assert_eq!(held_v2.machine_stmt_status(SQLITE_STMTSTATUS_REPREPARE, true), 1);
        held_v2.reset().unwrap();
        held_v2.finalize().unwrap();

        // Ordinary target column (`memo`) prepares & steps cleanly on a fresh V1 statement.
        let mut new_v1 = db.prepare_v1("SELECT memo FROM main.parent WHERE id = 1").unwrap();
        let StepResult::Row(r_memo) = new_v1.step().unwrap() else { panic!("expected memo row"); };
        assert_eq!(r_memo.get_str(0), Some("gone"));
        new_v1.reset().unwrap();
        new_v1.finalize().unwrap();

        // Rollback releases all locks cleanly; same connection runs new catalog query.
        db.execute_batch("ROLLBACK;").unwrap();
        assert!(db.is_autocommit());
        let post = db.query("SELECT sql FROM main.sqlite_schema WHERE name='parent'", &[]).unwrap();
        assert!(post.rows[0].get_str(0).unwrap().contains("memo TEXT"));
        db.try_close().unwrap();
    }

    // Reopen file and verify integrity + FK health.
    let reopened = Connection::open(&main_path).unwrap();
    reopened.execute_batch("PRAGMA foreign_keys=ON;").unwrap();
    assert!(reopened.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
    assert_eq!(reopened.query("PRAGMA integrity_check", &[]).unwrap().rows[0].get_str(0), Some("ok"));
    reopened.try_close().unwrap();
    let _ = fs::remove_dir_all(&tmp_dir);
}
