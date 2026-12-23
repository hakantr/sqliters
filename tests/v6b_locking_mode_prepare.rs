//! SQLite 3.54.1 locking mode changes and results belong to prepare.
use sqliters::{Connection, StepResult, Value};

fn text(conn: &Connection, sql: &str) -> String {
    let out = conn.query(sql, &[]).unwrap();
    let Value::Text(s) = &out.rows[0].values()[0] else {
        panic!("{out:?}")
    };
    s.clone()
}

#[test]
fn memory_pager_stays_exclusive_while_connection_default_changes() {
    let conn = Connection::open_in_memory().unwrap();
    assert_eq!(text(&conn, "PRAGMA locking_mode"), "normal");
    assert_eq!(text(&conn, "PRAGMA main.locking_mode"), "exclusive");
    let mut setter = conn.prepare("PRAGMA locking_mode=EXCLUSIVE").unwrap();
    assert_eq!(text(&conn, "PRAGMA locking_mode"), "exclusive");
    conn.prepare("PRAGMA locking_mode=NORMAL").unwrap();
    assert!(
        matches!(setter.step().unwrap(), StepResult::Row(ref r) if r.values()[0] == Value::Text("exclusive".into()))
    );
    assert!(matches!(setter.step().unwrap(), StepResult::Done));
    assert_eq!(text(&conn, "PRAGMA locking_mode"), "normal");
    assert_eq!(text(&conn, "PRAGMA main.locking_mode=NORMAL"), "exclusive");
    assert_eq!(text(&conn, "PRAGMA temp.locking_mode=NORMAL"), "exclusive");
    assert_eq!(text(&conn, "SELECT * FROM pragma_locking_mode"), "normal");
    let qualified = conn
        .query(
            "SELECT locking_mode,schema FROM pragma_locking_mode('main')",
            &[],
        )
        .unwrap();
    assert_eq!(
        qualified.rows[0].values(),
        // trunk 2439a84: the schema hidden column returns the schema argument
        &[Value::Text("exclusive".into()), Value::Text("main".into())]
    );
    let unqualified = conn
        .query(
            "SELECT locking_mode,schema FROM pragma_locking_mode(NULL)",
            &[],
        )
        .unwrap();
    assert_eq!(
        unqualified.rows[0].values(),
        &[Value::Text("normal".into()), Value::Null]
    );
}

#[test]
fn disk_modes_apply_at_prepare_and_results_keep_their_snapshot() {
    let dir = std::env::temp_dir().join(format!("v6b-locking-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let conn = Connection::open(dir.join("test.db")).unwrap();
    conn.execute_batch(&format!(
        "ATTACH '{}' AS aux; ATTACH ':memory:' AS mem; CREATE TABLE t(a);",
        dir.join("aux.db").display()
    ))
    .unwrap();
    let mut main = conn.prepare("PRAGMA main.locking_mode=EXCLUSIVE").unwrap();
    assert_eq!(text(&conn, "PRAGMA main.locking_mode"), "exclusive");
    assert_eq!(text(&conn, "PRAGMA locking_mode"), "normal");
    assert_eq!(text(&conn, "PRAGMA locking_mode='invalid'"), "normal");
    assert_eq!(text(&conn, "PRAGMA locking_mode=' exclusive'"), "normal");
    conn.prepare("PRAGMA locking_mode=EXCLUSIVE").unwrap();
    conn.prepare("PRAGMA aux.locking_mode=NORMAL").unwrap();
    assert_eq!(text(&conn, "PRAGMA aux.locking_mode"), "normal");
    assert_eq!(text(&conn, "PRAGMA main.locking_mode"), "exclusive");
    let mut snapshot = conn.prepare("PRAGMA locking_mode").unwrap();
    conn.prepare("EXPLAIN PRAGMA locking_mode=NORMAL").unwrap();
    assert!(
        matches!(snapshot.step().unwrap(), StepResult::Row(ref r) if r.values()[0] == Value::Text("exclusive".into()))
    );
    assert!(matches!(snapshot.step().unwrap(), StepResult::Done));
    assert!(
        matches!(main.step().unwrap(), StepResult::Row(ref r) if r.values()[0] == Value::Text("exclusive".into()))
    );
    assert!(matches!(main.step().unwrap(), StepResult::Done));
    assert_eq!(text(&conn, "PRAGMA main.locking_mode"), "normal");
    assert_eq!(text(&conn, "PRAGMA aux.locking_mode"), "normal");
    assert_eq!(text(&conn, "PRAGMA mem.locking_mode"), "exclusive");
    assert_eq!(text(&conn, "SELECT * FROM pragma_locking_mode"), "normal");
    main.finalize().unwrap();
    snapshot.finalize().unwrap();
    conn.try_close().unwrap();
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn normal_preparation_releases_retained_lock_only_after_next_read_finishes() {
    let dir = std::env::temp_dir().join(format!("v6b-locking-retained-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("test.db");
    let a = Connection::open(&path).unwrap();
    a.execute("CREATE TABLE t(a)").unwrap();
    let b = Connection::open(&path).unwrap();
    b.query("SELECT * FROM t", &[]).unwrap();
    let exclusive = a.prepare("PRAGMA locking_mode=EXCLUSIVE").unwrap();
    b.execute("INSERT INTO t VALUES(1)").unwrap();
    a.execute("INSERT INTO t VALUES(2)").unwrap();
    assert_eq!(
        b.query("SELECT * FROM t", &[]).unwrap_err().code,
        sqliters::ErrorCode::Busy
    );
    let normal = a.prepare("PRAGMA locking_mode=NORMAL").unwrap();
    assert_eq!(
        b.query("SELECT * FROM t", &[]).unwrap_err().code,
        sqliters::ErrorCode::Busy
    );
    a.query("SELECT * FROM t", &[]).unwrap();
    b.query("SELECT * FROM t", &[]).unwrap();
    normal.finalize().unwrap();
    exclusive.finalize().unwrap();
    b.try_close().unwrap();
    a.try_close().unwrap();
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn private_temp_and_immutable_pagers_keep_exclusive_mode() {
    let temp = Connection::open_private_temporary().unwrap();
    assert_eq!(text(&temp, "PRAGMA main.locking_mode=NORMAL"), "exclusive");
    assert_eq!(text(&temp, "PRAGMA locking_mode"), "normal");
    temp.execute_batch("PRAGMA temp_store=MEMORY;").unwrap();
    assert_eq!(text(&temp, "PRAGMA temp.locking_mode=NORMAL"), "exclusive");
    temp.try_close().unwrap();

    let dir = std::env::temp_dir().join(format!("v6b-locking-immutable-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("test.db");
    let writer = Connection::open(&path).unwrap();
    writer
        .execute_batch("CREATE TABLE t(a); INSERT INTO t VALUES(17);")
        .unwrap();
    writer.try_close().unwrap();
    let before = std::fs::read(&path).unwrap();
    let reader = Connection::open_immutable(&path).unwrap();
    assert_eq!(text(&reader, "PRAGMA locking_mode"), "normal");
    assert_eq!(
        text(&reader, "PRAGMA main.locking_mode=NORMAL"),
        "exclusive"
    );
    reader.query("SELECT * FROM t", &[]).unwrap();
    reader.try_close().unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), before);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn header_change_count_follows_retained_locks_and_rollback_lifecycle() {
    let dir = std::env::temp_dir().join(format!("v6b-locking-counter-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("test.db");
    let conn = Connection::open(&path).unwrap();
    let cases = [
        ("CREATE TABLE t(a)", 1),
        ("PRAGMA locking_mode=EXCLUSIVE; INSERT INTO t VALUES(1)", 2),
        ("INSERT INTO t VALUES(2)", 2),
        ("BEGIN IMMEDIATE; ROLLBACK; INSERT INTO t VALUES(3)", 2),
        (
            "BEGIN; INSERT INTO t VALUES(4); ROLLBACK; INSERT INTO t VALUES(5)",
            3,
        ),
        (
            "BEGIN IMMEDIATE; SAVEPOINT s; UPDATE t SET a=a; ROLLBACK TO s; RELEASE s; COMMIT",
            3,
        ),
        ("INSERT INTO t VALUES(6)", 4),
        ("PRAGMA locking_mode=NORMAL", 4),
        ("SELECT * FROM t", 4),
        ("INSERT INTO t VALUES(7)", 5),
        ("PRAGMA locking_mode=EXCLUSIVE; INSERT INTO t VALUES(8)", 6),
        ("VACUUM; INSERT INTO t VALUES(9)", 7),
        (
            "PRAGMA locking_mode=NORMAL; SELECT * FROM t; INSERT INTO t VALUES(10)",
            8,
        ),
    ];
    for (sql, expected) in cases {
        conn.execute_batch(sql).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(
            u32::from_be_bytes(bytes[24..28].try_into().unwrap()),
            expected,
            "{sql}"
        );
        assert_eq!(
            u32::from_be_bytes(bytes[92..96].try_into().unwrap()),
            expected,
            "{sql}"
        );
    }
    conn.try_close().unwrap();
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn pragma_syntax_error_does_not_open_temp() {
    let conn = Connection::open_in_memory().unwrap();
    for value in ["NULL", "SELECT", "NOTHING", "+'exclusive'", "-OFF"] {
        assert!(
            conn.prepare(&format!("PRAGMA temp.locking_mode={value}"))
                .is_err()
        );
        assert_eq!(
            conn.query("PRAGMA database_list", &[]).unwrap().rows.len(),
            1,
            "{value}"
        );
    }
    for value in ["CURRENT_DATE", "CURRENT_TIME", "CURRENT_TIMESTAMP", "WITH"] {
        let valid = Connection::open_in_memory().unwrap();
        valid
            .prepare(&format!("PRAGMA temp.locking_mode={value}"))
            .unwrap();
        assert_eq!(
            valid.query("PRAGMA database_list", &[]).unwrap().rows.len(),
            2,
            "{value}"
        );
        valid.prepare("EXPLAIN PRAGMA temp.locking_mode").unwrap();
    }
    // Trunk aaf3117 (build.c:5486): EXPLAIN PRAGMA temp.* opens temp and succeeds.
    conn.prepare("EXPLAIN PRAGMA temp.locking_mode").unwrap();
    assert_eq!(text(&conn, "PRAGMA temp.locking_mode"), "exclusive");
}

#[test]
fn error_without_message_keeps_the_previous_prepare_error_offset() {
    // Trunk aaf3117 opened temp on EXPLAIN PRAGMA temp.*, so exercise sqlite3Error(db, rc)
    // without a message via an out-of-range bind (SQLITE_RANGE), which keeps the prior
    // prepare error offset in C (util.c:147-153) and clears it to -1 after a successful prepare.
    let conn = Connection::open_in_memory().unwrap();
    let mut stmt = conn.prepare("SELECT ?1").unwrap();
    let sql = "PRAGMA temp.locking_mode=NULL";
    let syntax = conn.prepare(sql).err().unwrap();
    assert_eq!(syntax.offset, sql.find("NULL"));
    let generic = stmt.bind(99, Value::Integer(1)).unwrap_err();
    assert_eq!(generic.message, "column index out of range");
    assert_eq!(generic.offset, syntax.offset);
    conn.prepare("SELECT 1").unwrap();
    let generic = stmt.bind(99, Value::Integer(1)).unwrap_err();
    assert_eq!(generic.c_offset(), -1);
}

#[test]
fn late_syntax_error_keeps_pragma_effects_already_performed_by_c_parser() {
    let conn = Connection::open_in_memory().unwrap();
    for (name, value, expected) in [
        ("busy_timeout", "17", "17"),
        ("wal_autocheckpoint", "23", "23"),
        ("page_size", "1024", "1024"),
        ("locking_mode", "EXCLUSIVE", "exclusive"),
    ] {
        assert!(
            conn.prepare(&format!("PRAGMA {name}={value} junk"))
                .is_err()
        );
        let result = conn.query(&format!("PRAGMA {name}"), &[]).unwrap();
        assert_eq!(result.rows[0].values()[0].to_text_lossy(), expected);
    }
    assert!(conn.prepare("PRAGMA temp.cache_size=17 junk").is_err());
    conn.prepare("EXPLAIN PRAGMA temp.locking_mode").unwrap();
    let rows = conn.query("PRAGMA temp.cache_size", &[]).unwrap();
    assert_eq!(rows.rows[0].values()[0], Value::Integer(17));
}

#[test]
fn exclusive_memory_wal_switch_publishes_header_on_statement_completion() {
    check_exclusive_volatile_wal_switch("memory");
}

#[test]
fn exclusive_off_wal_switch_publishes_header_on_statement_completion() {
    check_exclusive_volatile_wal_switch("off");
}

fn check_exclusive_volatile_wal_switch(rollback_mode: &str) {
    let dir = std::env::temp_dir().join(format!(
        "v6b-exclusive-{rollback_mode}-wal-{}",
        std::process::id()
    ));
    std::fs::create_dir(&dir).unwrap();
    for page_size in [512, 4096, 65_536] {
        for (source, target, old_header, new_header) in [
            (rollback_mode, "wal", [1, 1], [2, 2]),
            ("wal", rollback_mode, [2, 2], [1, 1]),
        ] {
            for legacy in [false, true] {
                for finish in ["done", "reset", "finalize"] {
                    let path = dir.join(format!("{page_size}-{source}-{legacy}-{finish}.db"));
                    let seed = Connection::open(&path).unwrap();
                    seed.execute(&format!("PRAGMA page_size={page_size}")).unwrap();
                    if source == "wal" {
                        assert_eq!(text(&seed, "PRAGMA main.journal_mode=wal"), "wal");
                    }
                    seed.execute_batch("CREATE TABLE t(a); INSERT INTO t VALUES(7);")
                        .unwrap();
                    seed.try_close().unwrap();

                    let db = Connection::open(&path).unwrap();
                    assert_eq!(text(&db, "PRAGMA locking_mode=EXCLUSIVE"), "exclusive");
                    assert_eq!(text(&db, &format!("PRAGMA main.journal_mode={source}")), source);
                    db.query("SELECT count(*) FROM t", &[]).unwrap();
                    let sql = format!("PRAGMA main.journal_mode={target}");
                    let mut statement = if legacy {
                        db.prepare_v1(&sql).unwrap()
                    } else {
                        db.prepare(&sql).unwrap()
                    };
                    assert!(
                        matches!(statement.step().unwrap(), StepResult::Row(ref row)
                            if row.get_str(0) == Some(target))
                    );
                    assert_eq!(std::fs::read(&path).unwrap()[18..20], old_header);
                    assert!(!path.with_extension("db-journal").exists());

                    match finish {
                        "done" => assert!(matches!(statement.step().unwrap(), StepResult::Done)),
                        "reset" => statement.reset().unwrap(),
                        _ => {}
                    }
                    statement.finalize().unwrap();

                    assert_eq!(std::fs::read(&path).unwrap()[18..20], new_header);
                    assert!(!path.with_extension("db-journal").exists());
                    assert_eq!(text(&db, "PRAGMA integrity_check"), "ok");
                    assert_eq!(db.query("SELECT a FROM t", &[]).unwrap().rows[0].get_i64(0), Some(7));
                    db.try_close().unwrap();
                    assert_eq!(std::fs::read(&path).unwrap()[18..20], new_header);
                    assert!(!path.with_extension("db-journal").exists());
                }
            }
        }
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn empty_named_wal_switch_initializes_page_on_statement_completion() {
    let dir = std::env::temp_dir().join(format!("v6b-empty-wal-switch-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    for page_size in [512, 4096, 65_536] {
        for locking in ["normal", "exclusive"] {
            for (source, needs_journal) in [
                ("delete", true),
                ("persist", true),
                ("truncate", true),
                ("memory", false),
                ("off", false),
            ] {
                for legacy in [false, true] {
                    for finish in ["done", "reset", "finalize"] {
                        let path = dir.join(format!("{page_size}-{locking}-{source}-{legacy}-{finish}.db"));
                        let db = Connection::open(&path).unwrap();
                        db.execute("PRAGMA foreign_keys=ON").unwrap();
                        assert_eq!(text(&db, &format!("PRAGMA locking_mode={locking}")), locking);
                        assert_eq!(text(&db, &format!("PRAGMA main.journal_mode={source}")), source);
                        db.execute(&format!("PRAGMA page_size={page_size}")).unwrap();
                        let sql = "PRAGMA main.journal_mode=wal";
                        let mut statement = if legacy {
                            db.prepare_v1(sql).unwrap()
                        } else {
                            db.prepare(sql).unwrap()
                        };
                        assert!(
                            matches!(statement.step().unwrap(), StepResult::Row(ref row)
                                if row.get_str(0) == Some("wal"))
                        );
                        let journal = path.with_extension("db-journal");
                        assert_eq!(std::fs::metadata(&path).unwrap().len(), 0, "{path:?}");
                        assert_eq!(journal.exists(), needs_journal, "{path:?}");

                        match finish {
                            "done" => assert!(matches!(statement.step().unwrap(), StepResult::Done)),
                            "reset" => statement.reset().unwrap(),
                            "finalize" => {}
                            _ => unreachable!(),
                        }
                        statement.finalize().unwrap();
                        let image = std::fs::read(&path).unwrap();
                        assert_eq!(image.len(), page_size);
                        assert_eq!(image[18..20], [2, 2]);
                        assert!(!journal.exists());
                        db.try_close().unwrap();
                        assert_eq!(std::fs::read(&path).unwrap(), image);
                        assert!(!path.with_extension("db-wal").exists());
                        assert!(!path.with_extension("db-shm").exists());
                    }
                }
            }
        }
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn attached_nonempty_databases_stage_wal_entry_until_statement_completion() {
    check_attached_nonempty_wal_switch("entry", &[
        ("delete", "wal", [1, 1], [2, 2], true),
        ("memory", "wal", [1, 1], [2, 2], false),
        ("off", "wal", [1, 1], [2, 2], false),
    ]);
}

#[test]
fn attached_nonempty_databases_stage_volatile_wal_exit_until_statement_completion() {
    check_attached_nonempty_wal_switch("exit", &[
        ("wal", "memory", [2, 2], [1, 1], false),
        ("wal", "off", [2, 2], [1, 1], false),
    ]);
}

#[test]
fn attached_exclusive_wal_delete_exit_finalizes_both_rollback_journals() {
    check_attached_nonempty_wal_switch("delete", &[("wal", "delete", [2, 2], [1, 1], true)]);
}

#[test]
fn attached_wal_exit_keeps_empty_persist_and_truncate_journals() {
    check_attached_nonempty_wal_switch("persistent", &[
        ("wal", "persist", [2, 2], [1, 1], true),
        ("wal", "truncate", [2, 2], [1, 1], true),
    ]);
}

fn check_attached_nonempty_wal_switch(direction: &str, modes: &[(&str, &str, [u8; 2], [u8; 2], bool)]) {
    let root = std::env::temp_dir().join(format!("v6b-attached-wal-{direction}-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    for page_size in [512, 4096, 65_536] {
        for (main_lock, aux_lock) in [
            ("exclusive", "exclusive"),
            ("normal", "exclusive"),
            ("exclusive", "normal"),
        ] {
            for &(source, target, old_header, new_header, needs_journal) in modes {
                let retains_target_journal = matches!(target, "persist" | "truncate");
                for legacy in [false, true] {
                    for finish in ["done", "reset", "finalize"] {
                        let profile = root.join(format!(
                            "{page_size}-{main_lock}-{aux_lock}-{source}-{target}-{legacy}-{finish}"
                        ));
                        std::fs::create_dir(&profile).unwrap();
                        let main = profile.join("main.db");
                        let aux = profile.join("aux.db");
                        for path in [&main, &aux] {
                            let seed = Connection::open(path).unwrap();
                            seed.execute_batch(&format!(
                                "PRAGMA page_size={page_size}; CREATE TABLE t(a); INSERT INTO t VALUES(7);"
                            )).unwrap();
                            seed.try_close().unwrap();
                        }
                        let db = Connection::open(&main).unwrap();
                        let aux_sql = aux.to_string_lossy().replace('\'', "''");
                        db.execute_batch(&format!(
                            "PRAGMA foreign_keys=ON; ATTACH '{aux_sql}' AS aux;
                             PRAGMA main.locking_mode={main_lock}; PRAGMA aux.locking_mode={aux_lock};
                             PRAGMA main.journal_mode={source}; PRAGMA aux.journal_mode={source};"
                        )).unwrap();
                        let sql = format!("PRAGMA journal_mode={target}");
                        let mut statement = if legacy {
                            db.prepare_v1(&sql).unwrap()
                        } else {
                            db.prepare(&sql).unwrap()
                        };
                        assert!(
                            matches!(statement.step().unwrap(), StepResult::Row(ref row)
                                if row.get_str(0) == Some(target))
                        );
                        for path in [&main, &aux] {
                            assert_eq!(std::fs::read(path).unwrap()[18..20], old_header);
                            assert_eq!(path.with_extension("db-journal").exists(), needs_journal);
                        }

                        match finish {
                            "done" => assert!(matches!(statement.step().unwrap(), StepResult::Done)),
                            "reset" => statement.reset().unwrap(),
                            "finalize" => {}
                            _ => unreachable!(),
                        }
                        if finish != "finalize" {
                            for path in [&main, &aux] {
                                assert_eq!(std::fs::read(path).unwrap()[18..20], new_header);
                            }
                        }
                        statement.finalize().unwrap();
                        for (path, locking) in [(&main, main_lock), (&aux, aux_lock)] {
                            assert_eq!(std::fs::read(path).unwrap()[18..20], new_header);
                            let journal = path.with_extension("db-journal");
                            if retains_target_journal || (target == "delete" && locking == "exclusive") {
                                assert_eq!(std::fs::metadata(journal).unwrap().len(), 0);
                            } else {
                                assert!(!journal.exists());
                            }
                        }
                        let data = db.query("SELECT m.a + x.a FROM main.t AS m, aux.t AS x", &[]).unwrap();
                        assert_eq!(data.rows[0].get_i64(0), Some(14));
                        db.try_close().unwrap();
                        for path in [&main, &aux] {
                            let journal = path.with_extension("db-journal");
                            if retains_target_journal {
                                assert_eq!(std::fs::metadata(journal).unwrap().len(), 0);
                            } else {
                                assert!(!journal.exists());
                            }
                        }
                    }
                }
            }
        }
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn attached_delete_mode_after_busy_releases_aux_rollback_journal_on_close() {
    let root = std::env::temp_dir().join(format!("v6b-attached-delete-busy-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    for main_lock in ["normal", "exclusive"] {
        let profile = root.join(main_lock);
        std::fs::create_dir(&profile).unwrap();
        let main = profile.join("main.db");
        let aux = profile.join("aux.db");
        for path in [&main, &aux] {
            let seed = Connection::open(path).unwrap();
            seed.execute_batch("CREATE TABLE t(a); INSERT INTO t VALUES(7);").unwrap();
            assert_eq!(text(&seed, "PRAGMA journal_mode=wal"), "wal");
            seed.try_close().unwrap();
        }

        let blocker = Connection::open(&main).unwrap();
        blocker.execute("BEGIN").unwrap();
        assert_eq!(blocker.query("SELECT a FROM t", &[]).unwrap().rows[0].get_i64(0), Some(7));
        let db = Connection::open(&main).unwrap();
        let aux_sql = aux.to_string_lossy().replace('\'', "''");
        db.execute_batch(&format!(
            "ATTACH '{aux_sql}' AS aux; PRAGMA main.locking_mode={main_lock};
             PRAGMA aux.locking_mode=exclusive; PRAGMA main.journal_mode=wal; PRAGMA aux.journal_mode=wal;"
        )).unwrap();
        let mut setter = db.prepare("PRAGMA journal_mode=delete").unwrap();
        assert_eq!(setter.step().unwrap_err().code, sqliters::ErrorCode::Busy);
        assert_eq!(setter.reset().unwrap_err().code, sqliters::ErrorCode::Busy);
        setter.finalize().unwrap();
        assert_eq!(std::fs::read(&aux).unwrap()[18..20], [2, 2]);
        blocker.execute("ROLLBACK").unwrap();
        blocker.try_close().unwrap();

        assert_eq!(text(&db, "PRAGMA journal_mode=delete"), "delete");
        assert_eq!(std::fs::read(&main).unwrap()[18..20], [1, 1]);
        assert_eq!(std::fs::read(&aux).unwrap()[18..20], [2, 2]);
        let journal = aux.with_extension("db-journal");
        assert!(std::fs::metadata(&journal).unwrap().len() > 0);
        db.try_close().unwrap();
        assert!(!journal.exists());
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn attached_mixed_journal_sources_keep_wal_header_until_done() {
    let root = std::env::temp_dir().join(format!("v6b-mixed-wal-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    for (main_mode, aux_mode, target) in [
        ("memory", "wal", "delete"),
        ("wal", "memory", "delete"),
        ("off", "wal", "delete"),
        ("wal", "off", "delete"),
        ("memory", "wal", "persist"),
        ("wal", "off", "truncate"),
        ("off", "wal", "memory"),
    ] {
        let profile = root.join(format!("{main_mode}-{aux_mode}-{target}"));
        std::fs::create_dir(&profile).unwrap();
        let main = profile.join("main.db");
        let aux = profile.join("aux.db");
        for path in [&main, &aux] {
            let seed = Connection::open(path).unwrap();
            seed.execute_batch("CREATE TABLE t(a); INSERT INTO t VALUES(7);").unwrap();
            seed.try_close().unwrap();
        }
        let db = Connection::open(&main).unwrap();
        let aux_sql = aux.to_string_lossy().replace('\'', "''");
        db.execute_batch(&format!(
            "ATTACH '{aux_sql}' AS aux; PRAGMA main.locking_mode=exclusive;
             PRAGMA aux.locking_mode=exclusive; PRAGMA main.journal_mode={main_mode};
             PRAGMA aux.journal_mode={aux_mode};"
        )).unwrap();
        let mut setter = db.prepare(&format!("PRAGMA journal_mode={target}")).unwrap();
        assert!(matches!(setter.step().unwrap(), StepResult::Row(ref row) if row.get_str(0) == Some(target)));
        for (path, previous) in [(&main, main_mode), (&aux, aux_mode)] {
            let version = if previous == "wal" { [2, 2] } else { [1, 1] };
            assert_eq!(std::fs::read(path).unwrap()[18..20], version);
        }
        assert!(matches!(setter.step().unwrap(), StepResult::Done));
        setter.finalize().unwrap();
        for path in [&main, &aux] {
            assert_eq!(std::fs::read(path).unwrap()[18..20], [1, 1]);
        }
        db.try_close().unwrap();
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn readonly_rollback_attachment_does_not_advance_writable_wal_exit() {
    let root = std::env::temp_dir().join(format!("v6b-readonly-wal-exit-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    for locking in ["normal", "exclusive"] {
        for target in ["delete", "persist", "truncate", "memory", "off"] {
            let profile = root.join(format!("{locking}-{target}"));
            std::fs::create_dir(&profile).unwrap();
            let main = profile.join("main.db");
            let aux = profile.join("aux.db");
            for path in [&main, &aux] {
                let seed = Connection::open(path).unwrap();
                seed.execute_batch("CREATE TABLE t(a); INSERT INTO t VALUES(7);").unwrap();
                seed.try_close().unwrap();
            }
            let original_aux = std::fs::read(&aux).unwrap();
            let flags = sqliters::OpenFlags::READWRITE | sqliters::OpenFlags::CREATE | sqliters::OpenFlags::URI;
            let db = Connection::open_with_flags(&main, flags).unwrap();
            let aux_path = aux.to_string_lossy().replace('\\', "/").replace('\'', "''");
            db.execute_batch(&format!(
                "ATTACH 'file:{aux_path}?mode=ro' AS aux; PRAGMA main.locking_mode={locking};
                 PRAGMA main.journal_mode=wal; PRAGMA aux.journal_mode=delete;"
            )).unwrap();
            let mut setter = db.prepare(&format!("PRAGMA journal_mode={target}")).unwrap();
            assert!(matches!(setter.step().unwrap(), StepResult::Row(ref row) if row.get_str(0) == Some(target)));
            assert_eq!(std::fs::read(&main).unwrap()[18..20], [2, 2]);
            assert_eq!(std::fs::read(&aux).unwrap(), original_aux);
            assert!(matches!(setter.step().unwrap(), StepResult::Done));
            setter.finalize().unwrap();
            assert_eq!(std::fs::read(&main).unwrap()[18..20], [1, 1]);
            assert_eq!(db.execute("INSERT INTO aux.t VALUES(8)").unwrap_err().code, sqliters::ErrorCode::ReadOnly);
            db.try_close().unwrap();
            assert_eq!(std::fs::read(&aux).unwrap(), original_aux);
        }
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn attached_empty_files_initialize_their_first_wal_page_on_completion() {
    let root = std::env::temp_dir().join(format!("v6b-attached-empty-wal-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    for (main_empty, aux_empty) in [(true, false), (false, true), (true, true)] {
        for (main_lock, aux_lock) in [
            ("normal", "normal"), ("exclusive", "exclusive"),
            ("normal", "exclusive"), ("exclusive", "normal"),
        ] {
            for mode in ["delete", "memory"] {
                let profile = root.join(format!("{main_empty}-{aux_empty}-{main_lock}-{aux_lock}-{mode}"));
                std::fs::create_dir(&profile).unwrap();
                let main = profile.join("main.db");
                let aux = profile.join("aux.db");
                for (path, empty) in [(&main, main_empty), (&aux, aux_empty)] {
                    if empty {
                        std::fs::write(path, []).unwrap();
                    } else {
                        let seed = Connection::open(path).unwrap();
                        seed.execute_batch("PRAGMA page_size=4096; CREATE TABLE t(a); INSERT INTO t VALUES(7);").unwrap();
                        seed.try_close().unwrap();
                    }
                }
                let db = Connection::open(&main).unwrap();
                let aux_sql = aux.to_string_lossy().replace('\'', "''");
                db.execute_batch(&format!(
                    "ATTACH '{aux_sql}' AS aux;
                     PRAGMA main.locking_mode={main_lock}; PRAGMA aux.locking_mode={aux_lock};
                     PRAGMA main.journal_mode={mode}; PRAGMA aux.journal_mode={mode};
                     PRAGMA main.page_size=4096; PRAGMA aux.page_size=4096;"
                )).unwrap();
                let mut setter = db.prepare("PRAGMA journal_mode=wal").unwrap();
                assert!(matches!(setter.step().unwrap(), StepResult::Row(ref row) if row.get_str(0) == Some("wal")));
                for (path, empty) in [(&main, main_empty), (&aux, aux_empty)] {
                    let image = std::fs::read(path).unwrap();
                    if empty {
                        assert!(image.is_empty(), "{path:?}");
                    } else {
                        assert_eq!(image[18..20], [1, 1], "{path:?}");
                    }
                }
                assert!(matches!(setter.step().unwrap(), StepResult::Done));
                setter.finalize().unwrap();
                for (path, empty) in [(&main, main_empty), (&aux, aux_empty)] {
                    let image = std::fs::read(path).unwrap();
                    if empty {
                        assert_eq!(image.len(), 4096, "{path:?}");
                    }
                    assert_eq!(image[18..20], [2, 2], "{path:?}");
                }
                db.try_close().unwrap();
            }
        }
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn attached_empty_wal_retry_keeps_headers_until_completion() {
    let root = std::env::temp_dir().join(format!("v6b-attached-empty-retry-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    for main_empty in [false, true] {
        let profile = root.join(main_empty.to_string());
        std::fs::create_dir(&profile).unwrap();
        let main = profile.join("main.db");
        let aux = profile.join("aux.db");
        let (empty, filled) = if main_empty { (&main, &aux) } else { (&aux, &main) };
        std::fs::write(empty, []).unwrap();
        let seed = Connection::open(filled).unwrap();
        seed.execute_batch("CREATE TABLE t(a); INSERT INTO t VALUES(7);").unwrap();
        seed.try_close().unwrap();

        let blocker = Connection::open(filled).unwrap();
        blocker.execute("BEGIN").unwrap();
        assert_eq!(blocker.query("SELECT a FROM t", &[]).unwrap().rows[0].get_i64(0), Some(7));
        let db = Connection::open(&main).unwrap();
        let aux_sql = aux.to_string_lossy().replace('\'', "''");
        db.execute_batch(&format!(
            "ATTACH '{aux_sql}' AS aux; PRAGMA main.locking_mode=exclusive;
             PRAGMA aux.locking_mode=exclusive; PRAGMA main.journal_mode=memory;
             PRAGMA aux.journal_mode=memory;"
        )).unwrap();
        let mut setter = db.prepare("PRAGMA journal_mode=wal").unwrap();
        assert_eq!(setter.step().unwrap_err().code, sqliters::ErrorCode::Busy);
        assert_eq!(setter.reset().unwrap_err().code, sqliters::ErrorCode::Busy);
        setter.finalize().unwrap();
        blocker.execute("ROLLBACK").unwrap();
        blocker.try_close().unwrap();

        let mut setter = db.prepare("PRAGMA journal_mode=wal").unwrap();
        assert!(matches!(setter.step().unwrap(), StepResult::Row(ref row) if row.get_str(0) == Some("wal")));
        assert_eq!(std::fs::read(filled).unwrap()[18..20], [1, 1]);
        assert!(std::fs::read(empty).unwrap().is_empty());
        assert!(matches!(setter.step().unwrap(), StepResult::Done));
        setter.finalize().unwrap();
        assert_eq!(std::fs::read(filled).unwrap()[18..20], [2, 2]);
        db.try_close().unwrap();
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn attached_wal_entry_stages_all_empty_named_databases() {
    let root = std::env::temp_dir().join(format!("v6b-attached-multifile-wal-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    for completion in ["done", "reset", "finalize"] {
        let profile = root.join(completion);
        std::fs::create_dir(&profile).unwrap();
        let paths = ["main", "aux", "third", "fourth"].map(|name| profile.join(format!("{name}.db")));
        for index in [0, 2] {
            let seed = Connection::open(&paths[index]).unwrap();
            seed.execute_batch("PRAGMA page_size=4096; CREATE TABLE t(a); INSERT INTO t VALUES(7);").unwrap();
            seed.try_close().unwrap();
        }
        for index in [1, 3] {
            std::fs::write(&paths[index], []).unwrap();
        }
        let before = paths.each_ref().map(|path| std::fs::read(path).unwrap());
        let db = Connection::open(&paths[0]).unwrap();
        for (path, schema) in paths[1..].iter().zip(["aux", "third", "fourth"]) {
            let sql_path = path.to_string_lossy().replace('\'', "''");
            db.execute_batch(&format!(
                "ATTACH '{sql_path}' AS {schema}; PRAGMA {schema}.page_size=4096;",
            )).unwrap();
        }
        db.execute_batch("PRAGMA aux.locking_mode=exclusive; PRAGMA third.journal_mode=memory;").unwrap();
        let mut setter = db.prepare_v1("PRAGMA journal_mode=wal").unwrap();
        assert!(matches!(setter.step().unwrap(), StepResult::Row(ref row) if row.get_str(0) == Some("wal")));
        for (path, expected) in paths.iter().zip(&before) {
            assert_eq!(&std::fs::read(path).unwrap(), expected, "{path:?}");
        }
        if completion == "done" {
            assert!(matches!(setter.step().unwrap(), StepResult::Done));
        } else if completion == "reset" {
            setter.reset().unwrap();
        }
        setter.finalize().unwrap();
        for (index, path) in paths.iter().enumerate() {
            let image = std::fs::read(path).unwrap();
            assert_eq!(image[18..20], [2, 2], "{path:?}");
            if before[index].is_empty() {
                assert_eq!(image.len(), 4096, "{path:?}");
            }
        }
        db.try_close().unwrap();
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn in_memory_slot_does_not_advance_named_wal_entry() {
    let root = std::env::temp_dir().join(format!("v6b-memory-slot-wal-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    for memory_main in [false, true] {
        let profile = root.join(if memory_main { "memory-main" } else { "memory-attached" });
        std::fs::create_dir(&profile).unwrap();
        let filled = profile.join("filled.db");
        let empty = profile.join("empty.db");
        let seed = Connection::open(&filled).unwrap();
        seed.execute_batch("PRAGMA page_size=4096; CREATE TABLE t(a); INSERT INTO t VALUES(7);").unwrap();
        seed.try_close().unwrap();
        let before = std::fs::read(&filled).unwrap();
        std::fs::write(&empty, []).unwrap();

        let db = if memory_main {
            let db = Connection::open_in_memory().unwrap();
            let sql_path = filled.to_string_lossy().replace('\'', "''");
            db.execute_batch(&format!("ATTACH '{sql_path}' AS filled")).unwrap();
            db
        } else {
            let db = Connection::open(&filled).unwrap();
            db.execute_batch("ATTACH ':memory:' AS scratch").unwrap();
            db
        };
        let memory_schema = if memory_main { "main" } else { "scratch" };
        let empty_sql = empty.to_string_lossy().replace('\'', "''");
        db.execute_batch(&format!(
            "CREATE TABLE {memory_schema}.probe(a); INSERT INTO {memory_schema}.probe VALUES(7);
             ATTACH '{empty_sql}' AS empty; PRAGMA empty.page_size=4096;",
        )).unwrap();
        let mut setter = db.prepare("PRAGMA journal_mode=wal").unwrap();
        let expected_mode = if memory_main { "memory" } else { "wal" };
        assert!(matches!(setter.step().unwrap(), StepResult::Row(ref row) if row.get_str(0) == Some(expected_mode)));
        assert_eq!(std::fs::read(&filled).unwrap(), before);
        assert!(std::fs::read(&empty).unwrap().is_empty());
        setter.finalize().unwrap();

        let mut probe = db.prepare(&format!("SELECT a FROM {memory_schema}.probe")).unwrap();
        assert!(matches!(probe.step().unwrap(), StepResult::Row(ref row) if row.values() == [Value::Integer(7)]));
        probe.finalize().unwrap();
        db.try_close().unwrap();
        for path in [filled, empty] {
            assert_eq!(std::fs::read(&path).unwrap()[18..20], [2, 2], "{path:?}");
        }
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn in_memory_attachment_does_not_advance_named_wal_exit() {
    assert_noncrossing_attachment_keeps_named_wal_headers(":memory:", "memory");
}

#[test]
fn private_temporary_attachment_does_not_advance_named_wal_exit() {
    assert_noncrossing_attachment_keeps_named_wal_headers("", "delete");
}

fn assert_noncrossing_attachment_keeps_named_wal_headers(scratch_path: &str, rollback_mode: &str) {
    let root = std::env::temp_dir().join(format!("v6b-noncrossing-slot-wal-exit-{rollback_mode}-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    let main = root.join("main.db");
    let aux = root.join("aux.db");
    let db = Connection::open(&main).unwrap();
    let aux_sql = aux.to_string_lossy().replace('\'', "''");
    db.execute_batch(&format!(
        "PRAGMA temp_store=FILE; ATTACH '{scratch_path}' AS scratch; ATTACH '{aux_sql}' AS aux;
         CREATE TABLE main.keep(a); INSERT INTO main.keep VALUES(7);
         CREATE TABLE aux.keep(a); INSERT INTO aux.keep VALUES(7);
         CREATE TABLE scratch.keep(a); INSERT INTO scratch.keep VALUES(7);
         PRAGMA scratch.journal_mode={rollback_mode}; PRAGMA main.journal_mode=wal; PRAGMA aux.journal_mode=wal;",
    )).unwrap();
    let mut setter = db.prepare_v1("PRAGMA journal_mode=delete").unwrap();
    assert!(matches!(setter.step().unwrap(), StepResult::Row(ref row) if row.get_str(0) == Some("delete")));
    for path in [&main, &aux] {
        assert_eq!(std::fs::read(path).unwrap()[18..20], [2, 2], "{path:?}");
    }
    setter.reset().unwrap();
    setter.finalize().unwrap();
    for path in [&main, &aux] {
        assert_eq!(std::fs::read(path).unwrap()[18..20], [1, 1], "{path:?}");
    }
    assert_eq!(text(&db, "PRAGMA scratch.journal_mode"), rollback_mode);
    let rows = db.query("SELECT a FROM scratch.keep", &[]).unwrap();
    assert_eq!(rows.rows[0].values(), [Value::Integer(7)]);
    db.try_close().unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn private_temporary_attachment_does_not_advance_named_wal_entry() {
    let root = std::env::temp_dir().join(format!("v6b-private-temp-slot-wal-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    let main = root.join("main.db");
    let aux = root.join("aux.db");
    let db = Connection::open(&main).unwrap();
    let aux_sql = aux.to_string_lossy().replace('\'', "''");
    db.execute_batch(&format!(
        "PRAGMA temp_store=FILE; ATTACH '' AS scratch; ATTACH '{aux_sql}' AS aux;
         CREATE TABLE main.keep(a); INSERT INTO main.keep VALUES(7);
         CREATE TABLE scratch.keep(a); INSERT INTO scratch.keep VALUES(7);
         PRAGMA scratch.journal_mode=off; PRAGMA aux.page_size=4096;",
    )).unwrap();
    let before = std::fs::read(&main).unwrap();
    let mut setter = db.prepare("PRAGMA journal_mode=wal").unwrap();
    assert!(matches!(setter.step().unwrap(), StepResult::Row(ref row) if row.get_str(0) == Some("wal")));
    assert_eq!(std::fs::read(&main).unwrap(), before);
    assert!(std::fs::read(&aux).unwrap().is_empty());
    setter.finalize().unwrap();
    assert_eq!(text(&db, "PRAGMA scratch.journal_mode"), "off");
    let rows = db.query("SELECT a FROM scratch.keep", &[]).unwrap();
    assert_eq!(rows.rows[0].values(), [Value::Integer(7)]);
    db.try_close().unwrap();
    for path in [&main, &aux] {
        assert_eq!(std::fs::read(path).unwrap()[18..20], [2, 2], "{path:?}");
    }
    std::fs::remove_dir_all(root).unwrap();
}
