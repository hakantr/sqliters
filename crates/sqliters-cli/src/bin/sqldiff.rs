//! `sqldiff`: compute differences in content and schema between two SQLite databases.
//! Port of `sqlite/tool/sqldiff.c`.
#![forbid(unsafe_code)]
#![allow(
    clippy::too_many_lines,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::needless_range_loop
)]

use std::env;
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::process;

use sqliters::core::qrf;
use sqliters::vdbe::printf::sqlite3_mprintf;
use sqliters::{Connection, FunctionFlags, OpenFlags, RuntimeValue, StepResult, Value};

const DEBUG_COLUMN_NAMES: u32 = 0x0000_0001;
const DEBUG_DIFF_SQL: u32 = 0x0000_0002;

// SQLite authorizer/session operation codes (`sqlite.h.in`).
const SQLITE_DELETE: i32 = 9;
const SQLITE_INSERT: i32 = 18;
const SQLITE_UPDATE: i32 = 23;

#[derive(Clone, Copy, PartialEq, Eq)]
enum DiffMode {
    Sql,
    Rbu,
    Summary,
    Changeset,
}

struct GlobalVars {
    argv0: String,
    b_schema_only: bool,
    b_schema_pk: bool,
    b_handle_vtab: bool,
    f_debug: u32,
    b_unsafe: bool,
    b_schema_compare: bool,
}

impl GlobalVars {
    /// `cmdlineError` (`sqldiff.c:66-76`).
    fn cmdline_error(&self, msg: &str) -> ! {
        eprintln!("{}: {}", self.argv0, msg);
        eprintln!("\"{} --help\" for more help", self.argv0);
        process::exit(1);
    }

    /// `runtimeError` (`sqldiff.c:82-91`).
    fn runtime_error(&self, msg: &str) -> ! {
        eprintln!("{}: {}", self.argv0, msg);
        process::exit(1);
    }

    /// `showHelp` (`sqldiff.c:1975-1992`).
    fn show_help(&self) {
        println!("Usage: {} [options] DB1 DB2", self.argv0);
        print!(
            "Output SQL text that would transform DB1 into DB2.\n\
             Options:\n\
             \x20 --changeset FILE      Write a CHANGESET into FILE\n\
             \x20 -L|--lib LIBRARY      Load an SQLite extension library\n\
             \x20 --primarykey          Use schema-defined PRIMARY KEYs\n\
             \x20 --rbu                 Output SQL to create/populate RBU table(s)\n\
             \x20 --schema              Show only differences in the schema\n\
             \x20 --summary             Show only a summary of the differences\n\
             \x20 --table TAB           Show only differences in table TAB\n\
             \x20 --transaction         Show SQL output inside a transaction\n\
             \x20 --vtab                Handle fts3, fts4, fts5 and rtree tables\n\
             See https://sqlite.org/sqldiff.html for detailed explanation.\n"
        );
    }

    /// `db_prepare` (`sqldiff.c:127-146`).
    fn db_prepare(&self, db: &Connection, sql: &str) -> sqliters::Statement {
        match db.prepare(sql) {
            Ok(stmt) => stmt,
            Err(err) => {
                self.runtime_error(&format!("SQL statement error: {}\n\"{}\"", err.message, sql));
            }
        }
    }

    /// `columnNames` (`sqldiff.c:200-310`).
    fn column_names(
        &self,
        db: &Connection,
        z_db: &str,
        z_tab: &str,
    ) -> Option<(Vec<String>, usize, bool)> {
        let true_pk: bool;
        let mut n_pk: usize;
        let mut stmt;

        if !self.b_schema_pk {
            let mut pk_idx_name: Option<String> = None;
            let mut idx_stmt =
                self.db_prepare(db, &format!("PRAGMA {z_db}.index_list={}", sql_quote_q(z_tab)));
            while let Ok(StepResult::Row(row)) = idx_stmt.step() {
                if row
                    .get_str(3)
                    .is_some_and(|s| s.eq_ignore_ascii_case("pk"))
                {
                    pk_idx_name = Some(val_to_text_lossy(row.get(1)));
                    break;
                }
            }
            drop(idx_stmt);

            if let Some(pk_idx) = pk_idx_name {
                let mut n_key = 0usize;
                let mut n_col = 0usize;
                let mut is_true_pk = false;
                let mut xinfo = self.db_prepare(
                    db,
                    &format!("PRAGMA {z_db}.index_xinfo={}", sql_quote_q(&pk_idx)),
                );
                while let Ok(StepResult::Row(row)) = xinfo.step() {
                    n_col += 1;
                    if row.get_i64(5).unwrap_or(0) != 0 {
                        n_key += 1;
                        continue;
                    }
                    if row.get_i64(1).unwrap_or(0) >= 0 {
                        is_true_pk = true;
                    }
                }
                drop(xinfo);
                if n_col == n_key {
                    is_true_pk = true;
                }
                true_pk = is_true_pk;
                n_pk = if true_pk { n_key } else { 1 };
            } else {
                true_pk = true;
                n_pk = 1;
            }
            stmt = self.db_prepare(db, &format!("PRAGMA {z_db}.table_info={}", sql_quote_q(z_tab)));
        } else {
            n_pk = 0;
            stmt = self.db_prepare(db, &format!("PRAGMA {z_db}.table_info={}", sql_quote_q(z_tab)));
            while let Ok(StepResult::Row(row)) = stmt.step() {
                if row.get_i64(5).unwrap_or(0) > 0 {
                    n_pk += 1;
                }
            }
            let _ = stmt.reset();
            if n_pk == 0 {
                n_pk = 1;
            }
            true_pk = true;
        }

        let eff_true_pk = if self.b_schema_compare {
            n_pk = 2;
            false
        } else {
            true_pk
        };

        let mut az: Vec<Option<String>> = vec![None; n_pk];
        if self.b_schema_compare {
            az[0] = Some("type".to_string());
            az[1] = Some("name".to_string());
        }
        let mut i_pkey = 0usize;
        while let Ok(StepResult::Row(row)) = stmt.step() {
            let sid = safe_id(&val_to_text_lossy(row.get(1)));
            if eff_true_pk && row.get_i64(5).unwrap_or(0) > 0 {
                if i_pkey < az.len() {
                    az[i_pkey] = Some(sid);
                    i_pkey += 1;
                }
            } else if !self.b_schema_compare
                || !(sid == "rootpage" || sid == "name" || sid == "type")
            {
                az.push(Some(sid));
            }
        }
        drop(stmt);

        let b_rowid = az.first().is_none_or(Option::is_none);
        if b_rowid {
            let candidates = ["rowid", "_rowid_", "oid"];
            let mut chosen = None;
            for cand in candidates {
                let conflict = az.iter().skip(1).any(|opt| {
                    opt.as_deref()
                        .is_some_and(|s| s.eq_ignore_ascii_case(cand))
                });
                if !conflict {
                    chosen = Some(cand.to_string());
                    break;
                }
            }
            let chosen = chosen?;
            if az.is_empty() {
                az.push(Some(chosen));
            } else {
                az[0] = Some(chosen);
            }
        }

        let cols: Vec<String> = az.into_iter().map(|o| o.unwrap_or_default()).collect();
        Some((cols, n_pk, b_rowid))
    }

    /// `dump_table` (`sqldiff.c:379-435`).
    fn dump_table(&self, db: &Connection, z_tab: &str, out: &mut dyn Write) -> io::Result<()> {
        let z_id = safe_id(z_tab);
        let mut stmt = self.db_prepare(
            db,
            &format!(
                "SELECT shell_complete_sql(sql) FROM aux.sqlite_schema WHERE name={} COLLATE nocase",
                sql_quote_q(z_tab)
            ),
        );
        if let Ok(StepResult::Row(row)) = stmt.step() {
            writeln!(out, "{};", val_to_text_lossy(row.get(0)))?;
        }
        drop(stmt);

        if !self.b_schema_only {
            let (mut qstmt, p_ins) = match self.column_names(db, "aux", z_tab) {
                None => (
                    self.db_prepare(db, &format!("SELECT * FROM aux.{z_id}")),
                    format!("INSERT INTO {z_id} VALUES"),
                ),
                Some((az, n_pk, _)) => {
                    let mut sql = String::new();
                    let mut sep = "SELECT";
                    for col in &az {
                        sql.push_str(sep);
                        sql.push(' ');
                        sql.push_str(col);
                        sep = ",";
                    }
                    sql.push_str(&format!(" FROM aux.{z_id}"));
                    sep = " ORDER BY";
                    for i in 1..=n_pk {
                        sql.push_str(&format!("{sep} {i}"));
                        sep = ",";
                    }
                    let mut ins = format!("INSERT INTO {z_id}");
                    sep = "(";
                    for col in &az {
                        ins.push_str(sep);
                        ins.push_str(col);
                        sep = ",";
                    }
                    ins.push_str(") VALUES");
                    (self.db_prepare(db, &sql), ins)
                }
            };
            let n_col = qstmt.column_count();
            while let Ok(StepResult::Row(row)) = qstmt.step() {
                write!(out, "{p_ins}")?;
                let mut sep = "(";
                for i in 0..n_col {
                    write!(out, "{sep}")?;
                    print_quoted(out, row.get(i).unwrap_or(&Value::Null))?;
                    sep = ",";
                }
                writeln!(out, ");")?;
            }
            drop(qstmt);
            self.diff_sequence(db, z_tab, true, out)?;
        }

        let mut idx_stmt = self.db_prepare(
            db,
            &format!(
                "SELECT shell_complete_sql(sql) FROM aux.sqlite_schema\
                 \x20WHERE type='index' AND tbl_name={} COLLATE nocase\
                 \x20  AND sql IS NOT NULL",
                sql_quote_q(z_tab)
            ),
        );
        while let Ok(StepResult::Row(row)) = idx_stmt.step() {
            writeln!(out, "{};", val_to_text_lossy(row.get(0)))?;
        }
        drop(idx_stmt);
        Ok(())
    }

    /// `diff_sequence` (`sqldiff.c:418-458`, trunk `b4ff217`): transfer table's AUTOINCREMENT
    /// counter by name rather than diffing `sqlite_sequence` as an ordinary table.
    fn diff_sequence(
        &self,
        db: &Connection,
        z_tab: &str,
        b_new: bool,
        out: &mut dyn Write,
    ) -> io::Result<()> {
        if db
            .table_column_metadata(Some("aux"), "sqlite_sequence", None)
            .is_err()
        {
            return Ok(());
        }
        let tab_q = sql_quote_q(z_tab);
        let mut stmt = if b_new {
            self.db_prepare(
                db,
                &format!(
                    "SELECT name, seq FROM aux.sqlite_sequence\
                     \x20WHERE name={tab_q} COLLATE nocase AND seq IS NOT NULL"
                ),
            )
        } else {
            if db
                .table_column_metadata(Some("main"), "sqlite_sequence", None)
                .is_err()
            {
                return Ok(());
            }
            self.db_prepare(
                db,
                &format!(
                    "SELECT T.name, (SELECT seq FROM aux.sqlite_sequence\
                     \x20                WHERE name={tab_q} COLLATE nocase) AS newseq\
                     \x20 FROM main.sqlite_schema T\
                     \x20WHERE T.type='table' AND T.name={tab_q} COLLATE nocase\
                     \x20  AND newseq IS NOT (SELECT seq FROM main.sqlite_sequence\
                     \x20                      WHERE name={tab_q} COLLATE nocase)"
                ),
            )
        };
        if let Ok(StepResult::Row(row)) = stmt.step() {
            let name_val = row.get(0).unwrap_or(&Value::Null);
            let seq_val = row.get(1).unwrap_or(&Value::Null);
            write!(out, "DELETE FROM sqlite_sequence WHERE name=")?;
            print_quoted(out, name_val)?;
            writeln!(out, ";")?;
            if !matches!(seq_val, Value::Null) {
                write!(out, "INSERT INTO sqlite_sequence(name,seq) VALUES(")?;
                print_quoted(out, name_val)?;
                write!(out, ",")?;
                print_quoted(out, seq_val)?;
                writeln!(out, ");")?;
            }
        }
        drop(stmt);
        Ok(())
    }

    /// `sameDeclType` (`sqldiff.c:488-499`, trunk `899de1b`).
    fn same_decl_type(&self, db: &Connection, z_id: &str, z_col: &str) -> bool {
        let stmt = self.db_prepare(
            db,
            &format!("SELECT A.{z_col}, B.{z_col} FROM main.{z_id} A, aux.{z_id} B"),
        );
        let z1 = stmt.column_decltype(0).unwrap_or_default();
        let z2 = stmt.column_decltype(1).unwrap_or_default();
        z1.eq_ignore_ascii_case(&z2)
    }

    /// `appendSameKey` (`sqldiff.c:513-519`, trunk `899de1b`).
    fn append_same_key(&self, db: &Connection, p_str: &mut String, z_id: &str, z_col: &str) {
        p_str.push_str(&format!(
            "A.{z_col}=B.{z_col} AND A.{z_col}=B.{z_col} COLLATE BINARY"
        ));
        if self.same_decl_type(db, z_id, z_col) {
            p_str.push_str(&format!(" AND typeof(A.{z_col})=typeof(B.{z_col})"));
        }
    }

    /// `appendIsChanged` (`sqldiff.c:527-537`, trunk `899de1b`).
    fn append_is_changed(&self, db: &Connection, p_str: &mut String, z_id: &str, z_col: &str) {
        p_str.push_str(&format!("(A.{z_col} IS NOT B.{z_col} COLLATE BINARY"));
        if self.same_decl_type(db, z_id, z_col) {
            p_str.push_str(&format!(" OR typeof(A.{z_col})<>typeof(B.{z_col})"));
        }
        p_str.push(')');
    }

    /// `drop_indexes` (`sqldiff.c:544-560`, trunk `28a1187`).
    fn drop_indexes(&self, db: &Connection, z_tab: &str, out: &mut dyn Write) -> io::Result<()> {
        let mut drop_idx = self.db_prepare(
            db,
            &format!(
                "SELECT name FROM main.sqlite_schema\
                 \x20WHERE type='index' AND tbl_name={t} COLLATE nocase\
                 \x20  AND sql IS NOT NULL\
                 \x20  AND sql NOT IN (SELECT sql FROM aux.sqlite_schema\
                 \x20                   WHERE type='index' AND tbl_name={t} COLLATE nocase\
                 \x20                     AND sql IS NOT NULL)",
                t = sql_quote_q(z_tab)
            ),
        );
        while let Ok(StepResult::Row(row)) = drop_idx.step() {
            let z = safe_id(&val_to_text_lossy(row.get(0)));
            writeln!(out, "DROP INDEX {z};")?;
        }
        drop(drop_idx);
        Ok(())
    }

    /// `diff_one_table` (`sqldiff.c:442-682`).
    fn diff_one_table(&self, db: &Connection, z_tab: &str, out: &mut dyn Write) -> io::Result<()> {
        let z_id = safe_id(z_tab);
        let z_lead = if self.b_schema_compare { "-- " } else { "" };

        if self.f_debug == DEBUG_COLUMN_NAMES {
            out.flush()?;
            match self.column_names(db, "aux", z_tab) {
                None => println!("Rowid not accessible for {z_id}"),
                Some((az, n_pk, _)) => {
                    print!("{z_id}:");
                    for (i, col) in az.iter().enumerate() {
                        print!(" {col}");
                        if i + 1 == n_pk {
                            print!(" *");
                        }
                    }
                    println!();
                }
            }
            return Ok(());
        }

        if db.table_column_metadata(Some("aux"), z_tab, None).is_err() {
            if db.table_column_metadata(Some("main"), z_tab, None).is_ok() {
                if self.b_schema_compare {
                    writeln!(out, "-- 2nd DB has no {z_tab} table")?;
                } else {
                    writeln!(out, "DROP TABLE {z_id};")?;
                }
            }
            return Ok(());
        }

        if db.table_column_metadata(Some("main"), z_tab, None).is_err() {
            if self.b_schema_compare {
                writeln!(out, "-- 1st DB has no {z_tab} table")?;
            } else {
                self.dump_table(db, z_tab, out)?;
            }
            return Ok(());
        }

        let main_cols = self.column_names(db, "main", z_tab);
        let aux_cols = self.column_names(db, "aux", z_tab);
        let (az, n_pk, az2, n_pk2) = match (main_cols, aux_cols) {
            (Some((az, n_pk, _)), Some((az2, n_pk2, _))) => {
                let mut n = 0usize;
                while n < az.len() && n < az2.len() {
                    if !az[n].eq_ignore_ascii_case(&az2[n]) {
                        break;
                    }
                    n += 1;
                }
                if n_pk != n_pk2 || n < az.len() {
                    writeln!(out, "{z_lead}DROP TABLE {z_id}; -- due to schema mismatch")?;
                    self.dump_table(db, z_tab, out)?;
                    return Ok(());
                }
                (az, n_pk, az2, n_pk2)
            }
            _ => {
                writeln!(out, "{z_lead}DROP TABLE {z_id}; -- due to schema mismatch")?;
                self.dump_table(db, z_tab, out)?;
                return Ok(());
            }
        };

        let n = az.len();
        let n2 = az2.len();
        for col in &az2[n..] {
            let z_ntab = safe_id(col);
            writeln!(out, "ALTER TABLE {z_id} ADD COLUMN {z_ntab};")?;
        }

        let n_q = n_pk2 + 1 + 2 * (n2 - n_pk2);
        let mut p_sql = String::new();
        if n2 > n_pk2 {
            let mut sep = "SELECT ";
            for i in 0..n_pk {
                p_sql.push_str(&format!("{sep}B.{}", az[i]));
                sep = ", ";
            }
            p_sql.push_str(", 2 /* changed row */");
            let mut i = n_pk;
            while i < n {
                p_sql.push_str(", ");
                self.append_is_changed(db, &mut p_sql, &z_id, &az[i]);
                p_sql.push_str(&format!(", B.{}", az2[i]));
                i += 1;
            }
            while i < n2 {
                p_sql.push_str(&format!(", B.{} IS NOT NULL, B.{}", az2[i], az2[i]));
                i += 1;
            }
            p_sql.push_str(&format!("\n  FROM main.{z_id} A, aux.{z_id} B\n"));
            sep = " WHERE";
            for i in 0..n_pk {
                p_sql.push_str(&format!("{sep} "));
                self.append_same_key(db, &mut p_sql, &z_id, &az[i]);
                sep = " AND";
            }
            sep = "\n   AND (";
            let mut i = n_pk;
            while i < n {
                let close = if i + 1 == n2 { ")" } else { "" };
                p_sql.push_str(sep);
                self.append_is_changed(db, &mut p_sql, &z_id, &az[i]);
                p_sql.push_str(&format!("{close}\n"));
                sep = "        OR ";
                i += 1;
            }
            while i < n2 {
                let close = if i + 1 == n2 { ")" } else { "" };
                p_sql.push_str(&format!("{sep}B.{} IS NOT NULL{close}\n", az2[i]));
                sep = "        OR ";
                i += 1;
            }
            p_sql.push_str(" UNION ALL\n");
        }
        let mut sep = "SELECT ";
        for i in 0..n_pk {
            p_sql.push_str(&format!("{sep}A.{}", az[i]));
            sep = ", ";
        }
        p_sql.push_str(", 1 /* deleted row */");
        for _ in n_pk..n2 {
            p_sql.push_str(", NULL, NULL");
        }
        p_sql.push_str(&format!("\n  FROM main.{z_id} A\n"));
        p_sql.push_str(&format!(" WHERE NOT EXISTS(SELECT 1 FROM aux.{z_id} B\n"));
        sep = "                   WHERE";
        for i in 0..n_pk {
            p_sql.push_str(&format!("{sep} "));
            self.append_same_key(db, &mut p_sql, &z_id, &az[i]);
            sep = " AND";
        }
        p_sql.push_str(")\n");
        sep = " UNION ALL\nSELECT ";
        for i in 0..n_pk {
            p_sql.push_str(&format!("{sep}B.{}", az[i]));
            sep = ", ";
        }
        p_sql.push_str(", 3 /* inserted row */");
        for i in n_pk..n2 {
            p_sql.push_str(&format!(", 1, B.{}", az2[i]));
        }
        p_sql.push_str(&format!("\n  FROM aux.{z_id} B\n"));
        p_sql.push_str(&format!(" WHERE NOT EXISTS(SELECT 1 FROM main.{z_id} A\n"));
        sep = "                   WHERE";
        for i in 0..n_pk {
            p_sql.push_str(&format!("{sep} "));
            self.append_same_key(db, &mut p_sql, &z_id, &az[i]);
            sep = " AND";
        }
        // sqldiff.c:706 (trunk 5ed6b28): output all deletes (1), then updates (2), then inserts (3).
        p_sql.push_str(&format!(")\n ORDER BY {}", n_pk + 1));
        for i in 1..=n_pk {
            p_sql.push_str(&format!(", {i}"));
        }
        p_sql.push_str(";\n");

        if self.f_debug & DEBUG_DIFF_SQL != 0 {
            out.flush()?;
            println!("SQL for {z_id}:\n{p_sql}");
            return Ok(());
        }

        // Run the query and output differences (`sqldiff.c:735-785`).
        if !self.b_schema_only {
            let mut stmt = self.db_prepare(db, &p_sql);
            while let Ok(StepResult::Row(row)) = stmt.step() {
                let i_type = row.get_i64(n_pk).unwrap_or(0);
                if i_type == 1 || i_type == 2 {
                    if i_type == 2 {
                        write!(out, "{z_lead}UPDATE {z_id}")?;
                        let mut sep = " SET";
                        let mut i = n_pk + 1;
                        while i < n_q {
                            if row.get_i64(i).unwrap_or(0) != 0 {
                                write!(out, "{sep} {}=", az2[(i + n_pk - 1) / 2])?;
                                sep = ",";
                                print_quoted(out, row.get(i + 1).unwrap_or(&Value::Null))?;
                            }
                            i += 2;
                        }
                    } else {
                        write!(out, "{z_lead}DELETE FROM {z_id}")?;
                    }
                    let mut sep = " WHERE";
                    for i in 0..n_pk {
                        write!(out, "{sep} {}=", az2[i])?;
                        print_quoted(out, row.get(i).unwrap_or(&Value::Null))?;
                        sep = " AND";
                    }
                    writeln!(out, ";")?;
                } else {
                    write!(out, "{z_lead}INSERT INTO {z_id}({}", az2[0])?;
                    for col in &az2[1..] {
                        write!(out, ",{col}")?;
                    }
                    write!(out, ") VALUES")?;
                    let mut sep = "(";
                    for i in 0..n_pk2 {
                        write!(out, "{sep}")?;
                        sep = ",";
                        print_quoted(out, row.get(i).unwrap_or(&Value::Null))?;
                    }
                    let mut i = n_pk2 + 2;
                    while i < n_q {
                        write!(out, ",")?;
                        print_quoted(out, row.get(i).unwrap_or(&Value::Null))?;
                        i += 2;
                    }
                    writeln!(out, ");")?;
                }
            }
            drop(stmt);
            self.diff_sequence(db, z_tab, false, out)?;
        }

        // Create indexes missing in source (`sqldiff.c:657-669`).
        let mut create_idx = self.db_prepare(
            db,
            &format!(
                "SELECT shell_complete_sql(sql) FROM aux.sqlite_schema\
                 \x20WHERE type='index' AND tbl_name={t} COLLATE nocase\
                 \x20  AND sql IS NOT NULL\
                 \x20  AND sql NOT IN (SELECT sql FROM main.sqlite_schema\
                 \x20                   WHERE type='index' AND tbl_name={t} COLLATE nocase\
                 \x20                     AND sql IS NOT NULL)",
                t = sql_quote_q(z_tab)
            ),
        );
        while let Ok(StepResult::Row(row)) = create_idx.step() {
            writeln!(out, "{};", val_to_text_lossy(row.get(0)))?;
        }
        drop(create_idx);
        Ok(())
    }

    /// `checkSchemasMatch` (`sqldiff.c:687-703`).
    fn check_schemas_match(&self, db: &Connection, z_tab: &str) {
        let mut stmt = self.db_prepare(
            db,
            &format!(
                "SELECT A.sql=B.sql FROM main.sqlite_schema A, aux.sqlite_schema B\
                 \x20WHERE A.name={t} COLLATE nocase\
                 \x20  AND B.name={t} COLLATE nocase",
                t = sql_quote_q(z_tab)
            ),
        );
        if let Ok(StepResult::Row(row)) = stmt.step() {
            if row.get_i64(0).unwrap_or(0) == 0 {
                self.runtime_error(&format!("schema changes for table {}", safe_id(z_tab)));
            }
        } else {
            self.runtime_error(&format!(
                "table {} missing from one or both databases",
                safe_id(z_tab)
            ));
        }
    }

    /// `rbudiff_one_table` (`sqldiff.c:1166-1305`).
    fn rbudiff_one_table(
        &mut self,
        db: &Connection,
        z_tab: &str,
        out: &mut dyn Write,
    ) -> io::Result<()> {
        self.b_schema_pk = true;
        self.check_schemas_match(db, z_tab);

        let (az_col, n_pk, b_ota_rowid) = match self.column_names(db, "main", z_tab) {
            Some(v) => v,
            None => self.runtime_error(&format!("table {z_tab} has no usable PK columns")),
        };
        let n_col = az_col.len();
        let rowid_off = usize::from(b_ota_rowid);
        let tab_q = escape_single_quotes(z_tab);

        let mut p_ct = format!("CREATE TABLE IF NOT EXISTS 'data_{tab_q}'(");
        if b_ota_rowid {
            p_ct.push_str("rbu_rowid, ");
        }
        str_printf_array(&mut p_ct, ", ", |s| s.to_string(), &az_col[rowid_off..]);
        p_ct.push_str(", rbu_control);");

        let p_sql = get_rbudiff_query(z_tab, &az_col, n_pk, b_ota_rowid);

        let mut p_insert = format!("INSERT INTO 'data_{tab_q}' (");
        if b_ota_rowid {
            p_insert.push_str("rbu_rowid, ");
        }
        str_printf_array(&mut p_insert, ", ", |s| s.to_string(), &az_col[rowid_off..]);
        p_insert.push_str(", rbu_control) VALUES(");

        let mut stmt = self.db_prepare(db, &p_sql);
        let mut n_row = 0i64;
        while let Ok(StepResult::Row(row)) = stmt.step() {
            if !p_ct.is_empty() {
                writeln!(out, "{p_ct}")?;
                p_ct.clear();
            }
            write!(out, "{p_insert}")?;
            n_row += 1;

            if matches!(row.get(n_col), Some(Value::Integer(_))) {
                for i in 0..=n_col {
                    if i > 0 {
                        write!(out, ", ")?;
                    }
                    print_quoted(out, row.get(i).unwrap_or(&Value::Null))?;
                }
            } else {
                let mut ota_control: Vec<u8> = val_to_text_lossy(row.get(n_col)).into_bytes();
                for i in 0..n_col {
                    let mut b_done = false;
                    if i >= n_pk
                        && let (Some(Value::Blob(a_final)), Some(Value::Blob(a_src))) =
                            (row.get(i), row.get(n_col + 1 + i))
                    {
                        let delta = rbu_delta_create(a_src, a_final);
                        if !delta.is_empty() && delta.len() < a_final.len() {
                            write!(out, "x'")?;
                            for &b in &delta {
                                write!(out, "{b:02x}")?;
                            }
                            write!(out, "'")?;
                            if let Some(slot) = ota_control.get_mut(i - rowid_off) {
                                *slot = b'f';
                            }
                            b_done = true;
                        }
                    }
                    if !b_done {
                        print_quoted(out, row.get(i).unwrap_or(&Value::Null))?;
                    }
                    write!(out, ", ")?;
                }
                write!(out, "'")?;
                out.write_all(&ota_control)?;
                write!(out, "'")?;
            }
            writeln!(out, ");")?;
        }
        drop(stmt);

        if n_row > 0 {
            writeln!(out, "INSERT INTO rbu_count VALUES('data_{tab_q}', {n_row});")?;
        }
        Ok(())
    }

    /// `summarize_one_table` (`sqldiff.c:1318-1450`).
    fn summarize_one_table(
        &self,
        db: &Connection,
        z_tab: &str,
        out: &mut dyn Write,
    ) -> io::Result<()> {
        let z_id = safe_id(z_tab);
        if db.table_column_metadata(Some("aux"), z_tab, None).is_err() {
            if db.table_column_metadata(Some("main"), z_tab, None).is_ok() {
                writeln!(out, "{z_tab}: missing from second database")?;
            }
            return Ok(());
        }
        if db.table_column_metadata(Some("main"), z_tab, None).is_err() {
            writeln!(out, "{z_tab}: missing from first database")?;
            return Ok(());
        }

        let main_cols = self.column_names(db, "main", z_tab);
        let aux_cols = self.column_names(db, "aux", z_tab);
        let (az, n_pk, az2, n_pk2) = match (main_cols, aux_cols) {
            (Some((az, n_pk, _)), Some((az2, n_pk2, _))) => {
                let mut n = 0usize;
                while n < az.len() && n < az2.len() {
                    if !az[n].eq_ignore_ascii_case(&az2[n]) {
                        break;
                    }
                    n += 1;
                }
                if n_pk != n_pk2 || n < az.len() {
                    writeln!(out, "{z_tab}: incompatible schema")?;
                    return Ok(());
                }
                (az, n_pk, az2, n_pk2)
            }
            _ => {
                writeln!(out, "{z_tab}: incompatible schema")?;
                return Ok(());
            }
        };

        let n = az.len();
        let n2 = az2.len();
        let mut p_sql = String::from("SELECT 1, count(*)");
        if n2 == n_pk2 {
            p_sql.push_str(", 0\n");
        } else {
            let mut sep = ", sum(";
            for i in n_pk..n {
                p_sql.push_str(sep);
                self.append_is_changed(db, &mut p_sql, &z_id, &az[i]);
                sep = " OR ";
            }
            for i in n..n2 {
                p_sql.push_str(&format!("{sep}B.{} IS NOT NULL", az2[i]));
                sep = " OR ";
            }
            p_sql.push_str(")\n");
        }
        p_sql.push_str(&format!("  FROM main.{z_id} A, aux.{z_id} B\n"));
        let mut sep = " WHERE";
        for i in 0..n_pk {
            p_sql.push_str(&format!("{sep} "));
            self.append_same_key(db, &mut p_sql, &z_id, &az[i]);
            sep = " AND";
        }
        p_sql.push_str(" UNION ALL\nSELECT 2, count(*), 0\n");
        p_sql.push_str(&format!("  FROM main.{z_id} A\n"));
        p_sql.push_str(&format!(
            " WHERE NOT EXISTS(SELECT 1 FROM aux.{z_id} B "
        ));
        sep = "WHERE";
        for i in 0..n_pk {
            p_sql.push_str(&format!("{sep} "));
            self.append_same_key(db, &mut p_sql, &z_id, &az[i]);
            sep = " AND";
        }
        p_sql.push_str(")\n UNION ALL\nSELECT 3, count(*), 0\n");
        p_sql.push_str(&format!("  FROM aux.{z_id} B\n"));
        p_sql.push_str(&format!(
            " WHERE NOT EXISTS(SELECT 1 FROM main.{z_id} A "
        ));
        sep = "WHERE";
        for i in 0..n_pk {
            p_sql.push_str(&format!("{sep} "));
            self.append_same_key(db, &mut p_sql, &z_id, &az[i]);
            sep = " AND";
        }
        p_sql.push_str(")\n ORDER BY 1;\n");

        if self.f_debug & DEBUG_DIFF_SQL != 0 {
            out.flush()?;
            println!("SQL for {z_id}:\n{p_sql}");
            return Ok(());
        }

        let mut stmt = self.db_prepare(db, &p_sql);
        let mut n_update = 0i64;
        let mut n_insert = 0i64;
        let mut n_delete = 0i64;
        let mut n_unchanged = 0i64;
        while let Ok(StepResult::Row(row)) = stmt.step() {
            match row.get_i64(0).unwrap_or(0) {
                1 => {
                    n_update = row.get_i64(2).unwrap_or(0);
                    n_unchanged = row.get_i64(1).unwrap_or(0) - n_update;
                }
                2 => n_delete = row.get_i64(1).unwrap_or(0),
                3 => n_insert = row.get_i64(1).unwrap_or(0),
                _ => {}
            }
        }
        drop(stmt);
        writeln!(
            out,
            "{z_tab}: {n_update} changes, {n_insert} inserts, {n_delete} deletes, {n_unchanged} unchanged"
        )?;
        Ok(())
    }

    /// `changeset_one_table` (`sqldiff.c:1554-1745`).
    fn changeset_one_table(
        &self,
        db: &Connection,
        z_tab: &str,
        out: &mut dyn Write,
    ) -> io::Result<()> {
        self.check_schemas_match(db, z_tab);

        let z_id = safe_id(z_tab);
        let mut az_col: Vec<String> = Vec::new();
        let mut ai_flg: Vec<i32> = Vec::new();
        let mut ai_pk: Vec<usize> = Vec::new();

        let mut stmt =
            self.db_prepare(db, &format!("PRAGMA main.table_info={}", sql_quote_q(z_tab)));
        while let Ok(StepResult::Row(row)) = stmt.step() {
            let col_idx = az_col.len();
            az_col.push(safe_id(&val_to_text_lossy(row.get(1))));
            let pk_pos = row.get_i64(5).unwrap_or(0) as i32;
            ai_flg.push(pk_pos);
            if pk_pos > 0 {
                let pos = pk_pos as usize;
                if pos > ai_pk.len() {
                    ai_pk.resize(pos, 0);
                }
                ai_pk[pos - 1] = col_idx;
            }
        }
        drop(stmt);

        let n_col = az_col.len();
        let n_pk = ai_pk.len();
        if n_pk == 0 {
            return Ok(());
        }

        let mut p_sql = String::new();
        if n_col > n_pk {
            p_sql.push_str(&format!("SELECT {SQLITE_UPDATE}"));
            for i in 0..n_col {
                if ai_flg[i] != 0 {
                    p_sql.push_str(&format!(",\n       A.{}", az_col[i]));
                } else {
                    p_sql.push_str(",\n       ");
                    self.append_is_changed(db, &mut p_sql, &z_id, &az_col[i]);
                    p_sql.push_str(&format!(", A.{}, B.{}", az_col[i], az_col[i]));
                }
            }
            p_sql.push_str(&format!("\n  FROM main.{z_id} A, aux.{z_id} B\n"));
            let mut sep = " WHERE";
            for &pk_i in &ai_pk {
                p_sql.push_str(&format!("{sep} "));
                self.append_same_key(db, &mut p_sql, &z_id, &az_col[pk_i]);
                sep = " AND";
            }
            sep = "\n   AND (";
            for i in 0..n_col {
                if ai_flg[i] != 0 {
                    continue;
                }
                p_sql.push_str(sep);
                self.append_is_changed(db, &mut p_sql, &z_id, &az_col[i]);
                sep = " OR\n        ";
            }
            p_sql.push_str(")\n UNION ALL\n");
        }

        p_sql.push_str(&format!("SELECT {SQLITE_DELETE}"));
        for i in 0..n_col {
            if ai_flg[i] != 0 {
                p_sql.push_str(&format!(",\n       A.{}", az_col[i]));
            } else {
                p_sql.push_str(&format!(",\n       1, A.{}, NULL", az_col[i]));
            }
        }
        p_sql.push_str(&format!("\n  FROM main.{z_id} A\n"));
        p_sql.push_str(&format!(
            " WHERE NOT EXISTS(SELECT 1 FROM aux.{z_id} B\n"
        ));
        let mut sep = "                   WHERE";
        for &pk_i in &ai_pk {
            p_sql.push_str(&format!("{sep} "));
            self.append_same_key(db, &mut p_sql, &z_id, &az_col[pk_i]);
            sep = " AND";
        }
        p_sql.push(')');
        // sqldiff.c:1644 (trunk ecd9d4e): ignore rows with NULL in any PK column.
        for &pk_i in &ai_pk {
            p_sql.push_str(&format!("\n   AND A.{} IS NOT NULL", az_col[pk_i]));
        }
        p_sql.push_str("\n UNION ALL\n");

        p_sql.push_str(&format!("SELECT {SQLITE_INSERT}"));
        for i in 0..n_col {
            if ai_flg[i] != 0 {
                p_sql.push_str(&format!(",\n       B.{}", az_col[i]));
            } else {
                p_sql.push_str(&format!(",\n       1, NULL, B.{}", az_col[i]));
            }
        }
        p_sql.push_str(&format!("\n  FROM aux.{z_id} B\n"));
        p_sql.push_str(&format!(
            " WHERE NOT EXISTS(SELECT 1 FROM main.{z_id} A\n"
        ));
        sep = "                   WHERE";
        for &pk_i in &ai_pk {
            p_sql.push_str(&format!("{sep} "));
            self.append_same_key(db, &mut p_sql, &z_id, &az_col[pk_i]);
            sep = " AND";
        }
        p_sql.push(')');
        for &pk_i in &ai_pk {
            p_sql.push_str(&format!("\n   AND B.{} IS NOT NULL", az_col[pk_i]));
        }
        p_sql.push_str("\n ORDER BY");
        sep = " ";
        for &pk_i in &ai_pk {
            p_sql.push_str(&format!("{sep} {}", pk_i + 2));
            sep = ",";
        }
        p_sql.push_str(";\n");

        if self.f_debug & DEBUG_DIFF_SQL != 0 {
            out.flush()?;
            println!("SQL for {z_id}:\n{p_sql}");
            return Ok(());
        }

        // Write changeset table header (`sqldiff.c:1671-1675`).
        out.write_all(b"T")?;
        puts_varint(out, n_col as u64)?;
        for &flg in &ai_flg {
            out.write_all(&[flg as u8])?;
        }
        out.write_all(z_tab.as_bytes())?;
        out.write_all(&[0])?;

        let mut qstmt = self.db_prepare(db, &p_sql);
        while let Ok(StepResult::Row(row)) = qstmt.step() {
            let i_type = row.get_i64(0).unwrap_or(0) as i32;
            out.write_all(&[i_type as u8, 0])?;
            match i_type {
                SQLITE_UPDATE => {
                    let mut k = 1usize;
                    for i in 0..n_col {
                        if ai_flg[i] != 0 {
                            put_value(out, row.get(k).unwrap_or(&Value::Null))?;
                            k += 1;
                        } else if row.get_i64(k).unwrap_or(0) != 0 {
                            put_value(out, row.get(k + 1).unwrap_or(&Value::Null))?;
                            k += 3;
                        } else {
                            out.write_all(&[0])?;
                            k += 3;
                        }
                    }
                    k = 1;
                    for i in 0..n_col {
                        if ai_flg[i] != 0 {
                            out.write_all(&[0])?;
                            k += 1;
                        } else if row.get_i64(k).unwrap_or(0) != 0 {
                            put_value(out, row.get(k + 2).unwrap_or(&Value::Null))?;
                            k += 3;
                        } else {
                            out.write_all(&[0])?;
                            k += 3;
                        }
                    }
                }
                SQLITE_INSERT => {
                    let mut k = 1usize;
                    for i in 0..n_col {
                        if ai_flg[i] != 0 {
                            put_value(out, row.get(k).unwrap_or(&Value::Null))?;
                            k += 1;
                        } else {
                            put_value(out, row.get(k + 2).unwrap_or(&Value::Null))?;
                            k += 3;
                        }
                    }
                }
                SQLITE_DELETE => {
                    let mut k = 1usize;
                    for i in 0..n_col {
                        if ai_flg[i] != 0 {
                            put_value(out, row.get(k).unwrap_or(&Value::Null))?;
                            k += 1;
                        } else {
                            put_value(out, row.get(k + 1).unwrap_or(&Value::Null))?;
                            k += 3;
                        }
                    }
                }
                _ => {}
            }
        }
        drop(qstmt);
        Ok(())
    }

    /// `all_tables_sql` (`sqldiff.c:1922-1970`).
    fn all_tables_sql(&self, db: &Connection) -> &'static str {
        if self.b_handle_vtab {
            let _ = db.execute(
                "CREATE TEMP TABLE tblmap(module COLLATE nocase, postfix);\
                 INSERT INTO temp.tblmap VALUES\
                 ('fts3', '_content'), ('fts3', '_segments'), ('fts3', '_segdir'),\
                 ('fts4', '_content'), ('fts4', '_segments'), ('fts4', '_segdir'),\
                 ('fts4', '_docsize'), ('fts4', '_stat'),\
                 ('fts5', '_data'), ('fts5', '_idx'), ('fts5', '_content'),\
                 ('fts5', '_docsize'), ('fts5', '_config'),\
                 ('rtree', '_node'), ('rtree', '_rowid'), ('rtree', '_parent');",
            );
            let _ = db.create_scalar_function("module_name", 1, FunctionFlags::NONE, |args| {
                let sql = match args.first().map(|a| &a.value) {
                    Some(Value::Null) | None => return Ok(RuntimeValue::plain(Value::Null)),
                    Some(v) => v.to_text_lossy(),
                };
                match module_name_from_sql(&sql) {
                    Some(m) => Ok(RuntimeValue::plain(Value::Text(m))),
                    None => Ok(RuntimeValue::plain(Value::Null)),
                }
            });
            "SELECT name COLLATE nocase AS name FROM main.sqlite_schema\n\
             \x20WHERE type='table' AND (\n\
             \x20   module_name(sql) IS NULL OR \n\
             \x20   module_name(sql) IN (SELECT module FROM temp.tblmap)\n\
             \x20) AND name NOT IN (\n\
             \x20 SELECT a.name || b.postfix \n\
             FROM main.sqlite_schema AS a, temp.tblmap AS b \n\
             WHERE module_name(a.sql) = b.module\n\
             \x20)\n\
             UNION \n\
             SELECT name FROM aux.sqlite_schema\n\
             \x20WHERE type='table' AND (\n\
             \x20   module_name(sql) IS NULL OR \n\
             \x20   module_name(sql) IN (SELECT module FROM temp.tblmap)\n\
             \x20) AND name NOT IN (\n\
             \x20 SELECT a.name || b.postfix \n\
             FROM aux.sqlite_schema AS a, temp.tblmap AS b \n\
             WHERE module_name(a.sql) = b.module\n\
             \x20)\n\
             \x20ORDER BY name COLLATE binary"
        } else {
            "SELECT name COLLATE nocase AS name FROM main.sqlite_schema\n\
             \x20WHERE type='table' AND sql NOT LIKE 'CREATE VIRTUAL%'\n\
             \x20UNION\n\
             SELECT name FROM aux.sqlite_schema\n\
             \x20WHERE type='table' AND sql NOT LIKE 'CREATE VIRTUAL%'\n\
             \x20ORDER BY name COLLATE binary"
        }
    }
}

/// `safeId` (`sqldiff.c:103-121`).
fn safe_id(z_id: &str) -> String {
    if z_id.is_empty() {
        return "\"\"".to_string();
    }
    let bytes = z_id.as_bytes();
    let mut x = 0usize;
    for (i, &c) in bytes.iter().enumerate() {
        if !c.is_ascii_alphabetic() && c != b'_' {
            if i > 0 && c.is_ascii_digit() {
                x += 1;
            } else {
                return format!("\"{}\"", escape_double_quotes(z_id));
            }
        }
    }
    if x > 0 || !qrf::keyword_check(z_id) {
        z_id.to_string()
    } else {
        format!("\"{}\"", escape_double_quotes(z_id))
    }
}

fn escape_single_quotes(s: &str) -> String {
    s.replace('\'', "''")
}

fn escape_double_quotes(s: &str) -> String {
    s.replace('"', "\"\"")
}

/// `%Q` SQL string literal quoting.
fn sql_quote_q(s: &str) -> String {
    format!("'{}'", escape_single_quotes(s))
}

fn val_to_text_lossy(v: Option<&Value>) -> String {
    match v {
        Some(v) => v.to_text_lossy(),
        None => String::new(),
    }
}

/// `printQuoted` (`sqldiff.c:315-373`).
fn print_quoted(out: &mut dyn Write, val: &Value) -> io::Result<()> {
    match val {
        Value::Real(r1) => {
            let rendered = sqlite3_mprintf(b"%!0.17g", &[Value::Real(*r1)])
                .unwrap_or_else(|| sqliters::types::format_sqlite_real(*r1).into_bytes());
            out.write_all(&rendered)
        }
        Value::Integer(i) => write!(out, "{i}"),
        Value::Blob(bytes) => {
            if bytes.is_empty() {
                // sqldiff.c:339: zero-byte blob yields NULL pointer from sqlite3_value_blob -> X''
                out.write_all(b"X''")
            } else {
                out.write_all(b"x'")?;
                for &b in bytes {
                    write!(out, "{b:02x}")?;
                }
                out.write_all(b"'")
            }
        }
        Value::Text(s) => print_quoted_text(out, s.as_bytes()),
        Value::RawText(b) => print_quoted_text(out, b),
        Value::Null => out.write_all(b"NULL"),
    }
}

/// `printQuoted` SQLITE_TEXT branch (`sqldiff.c:343-368`).
fn print_quoted_text(out: &mut dyn Write, raw: &[u8]) -> io::Result<()> {
    let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
    let bytes = &raw[..end];
    let mut inctl = false;
    let mut j = 0usize;
    out.write_all(b"'")?;
    for (i, &c) in bytes.iter().enumerate() {
        let ctl = c < 0x20 || c == 0x7f;
        if ctl && !inctl {
            inctl = true;
            out.write_all(&bytes[j..i])?;
            write!(out, "'||X'{c:02x}")?;
            j = i + 1;
        } else if ctl {
            write!(out, "{c:02x}")?;
            j = i + 1;
        } else {
            if inctl {
                inctl = false;
                out.write_all(b"'\n||'")?;
            }
            if c == b'\'' {
                out.write_all(&bytes[j..=i])?;
                out.write_all(b"'")?;
                j = i + 1;
            }
        }
    }
    out.write_all(&bytes[j..])?;
    out.write_all(b"'")
}

/// `putsVarint` (`sqldiff.c:1503-1522`).
fn puts_varint(out: &mut dyn Write, mut v: u64) -> io::Result<()> {
    let mut p = [0u8; 10];
    if v & (0xff00_0000u64 << 32) != 0 {
        p[8] = v as u8;
        v >>= 8;
        for i in (0..=7).rev() {
            p[i] = ((v & 0x7f) | 0x80) as u8;
            v >>= 7;
        }
        out.write_all(&p[..9])
    } else {
        let mut n = 9usize;
        loop {
            p[n] = ((v & 0x7f) | 0x80) as u8;
            v >>= 7;
            if v == 0 {
                break;
            }
            n -= 1;
        }
        p[9] &= 0x7f;
        out.write_all(&p[n..=9])
    }
}

/// `putValue` (`sqldiff.c:1527-1551`).
fn put_value(out: &mut dyn Write, val: &Value) -> io::Result<()> {
    match val {
        Value::Integer(i) => {
            out.write_all(&[1])?;
            out.write_all(&(*i as u64).to_be_bytes())
        }
        Value::Real(r) => {
            out.write_all(&[2])?;
            out.write_all(&r.to_bits().to_be_bytes())
        }
        Value::Text(s) => {
            out.write_all(&[3])?;
            puts_varint(out, s.len() as u64)?;
            out.write_all(s.as_bytes())
        }
        Value::RawText(b) => {
            out.write_all(&[3])?;
            puts_varint(out, b.len() as u64)?;
            out.write_all(b)
        }
        Value::Blob(b) => {
            out.write_all(&[4])?;
            puts_varint(out, b.len() as u64)?;
            out.write_all(b)
        }
        Value::Null => out.write_all(&[5]),
    }
}

/// `strPrintfArray` helper (`sqldiff.c:1085-1096`).
fn str_printf_array<F: Fn(&str) -> String>(
    out: &mut String,
    sep: &str,
    fmt: F,
    az: &[String],
) {
    for (i, item) in az.iter().enumerate() {
        if i != 0 {
            out.push_str(sep);
        }
        out.push_str(&fmt(item));
    }
}

/// `getRbudiffQuery` (`sqldiff.c:1220-1305`, trunk `899de1b` / `5ed6b28`).
fn get_rbudiff_query(z_tab: &str, az_col: &[String], n_pk: usize, b_ota_rowid: bool) -> String {
    let tab_q = sql_quote_q(z_tab);
    let mut p_sql = String::new();
    let same_key = |s: &str| {
        format!("(n.{s} = o.{s} AND n.{s} = o.{s} COLLATE BINARY AND typeof(n.{s}) = typeof(o.{s}))")
    };

    // Newly inserted rows (`sqldiff.c:1230-1240`).
    p_sql.push_str("SELECT ");
    str_printf_array(&mut p_sql, ", ", |s| s.to_string(), az_col);
    p_sql.push_str(", 0, ");
    str_printf_array(&mut p_sql, ", ", |_| "NULL".to_string(), az_col);
    p_sql.push_str(&format!(
        " FROM aux.{tab_q} AS n WHERE NOT EXISTS (\n    SELECT 1 FROM  main.{tab_q} AS o WHERE "
    ));
    str_printf_array(&mut p_sql, " AND ", same_key, &az_col[..n_pk]);
    p_sql.push_str("\n) AND ");
    str_printf_array(
        &mut p_sql,
        " AND ",
        |s| format!("(n.{s} IS NOT NULL)"),
        &az_col[..n_pk],
    );

    // Deleted rows (`sqldiff.c:1242-1256`).
    p_sql.push_str("\nUNION ALL\nSELECT ");
    str_printf_array(&mut p_sql, ", ", |s| s.to_string(), &az_col[..n_pk]);
    if n_pk < az_col.len() {
        p_sql.push_str(", ");
        str_printf_array(&mut p_sql, ", ", |_| "NULL".to_string(), &az_col[n_pk..]);
    }
    p_sql.push_str(", 1, ");
    str_printf_array(&mut p_sql, ", ", |_| "NULL".to_string(), az_col);
    p_sql.push_str(&format!(
        " FROM main.{tab_q} AS n WHERE NOT EXISTS (\n    SELECT 1 FROM  aux.{tab_q} AS o WHERE "
    ));
    str_printf_array(&mut p_sql, " AND ", same_key, &az_col[..n_pk]);
    p_sql.push_str("\n) AND ");
    str_printf_array(
        &mut p_sql,
        " AND ",
        |s| format!("(n.{s} IS NOT NULL)"),
        &az_col[..n_pk],
    );

    // Updated rows (`sqldiff.c:1261-1295`).
    if n_pk < az_col.len() {
        p_sql.push_str("\nUNION ALL\nSELECT ");
        str_printf_array(&mut p_sql, ", ", |s| format!("n.{s}"), &az_col[..n_pk]);
        p_sql.push_str(",\n");
        str_printf_array(
            &mut p_sql,
            " ,\n",
            |s| {
                format!(
                    "    CASE WHEN n.{s} IS o.{s} COLLATE BINARY AND typeof(n.{s})=typeof(o.{s}) THEN NULL ELSE n.{s} END"
                )
            },
            &az_col[n_pk..],
        );

        if !b_ota_rowid {
            p_sql.push_str(", '");
            str_printf_array(&mut p_sql, "", |_| ".".to_string(), &az_col[..n_pk]);
            p_sql.push_str("' ||\n");
        } else {
            p_sql.push_str(",\n");
        }
        str_printf_array(
            &mut p_sql,
            " ||\n",
            |s| {
                format!(
                    "    CASE WHEN n.{s} IS o.{s} COLLATE BINARY AND typeof(n.{s})=typeof(o.{s}) THEN '.' ELSE 'x' END"
                )
            },
            &az_col[n_pk..],
        );
        p_sql.push_str("\nAS ota_control, ");
        str_printf_array(&mut p_sql, ", ", |_| "NULL".to_string(), &az_col[..n_pk]);
        p_sql.push_str(",\n");
        str_printf_array(
            &mut p_sql,
            " ,\n",
            |s| {
                format!(
                    "    CASE WHEN n.{s} IS o.{s} COLLATE BINARY AND typeof(n.{s})=typeof(o.{s}) THEN NULL ELSE o.{s} END"
                )
            },
            &az_col[n_pk..],
        );
        p_sql.push_str(&format!("\nFROM main.{tab_q} AS o, aux.{tab_q} AS n\nWHERE "));
        str_printf_array(&mut p_sql, " AND ", same_key, &az_col[..n_pk]);
        p_sql.push_str(" AND ota_control LIKE '%x%'");
    }

    // sqldiff.c:1300 (trunk 899de1b): delete (1) before insert (0) for PK-equal keys.
    p_sql.push_str("\nORDER BY ");
    for i in 1..=n_pk {
        if i > 1 {
            p_sql.push_str(", ");
        }
        p_sql.push_str(&i.to_string());
    }
    p_sql.push_str(&format!(", {} DESC", az_col.len() + 1));
    p_sql
}

// ---------------------------------------------------------------------------
// Fossil delta algorithm for RBU blobs (`sqldiff.c:760-1080`)
// ---------------------------------------------------------------------------

const NHASH: usize = 16;

struct RollingHash {
    a: u16,
    b: u16,
    i: usize,
    z: [i8; NHASH],
}

impl RollingHash {
    fn init(z: &[u8]) -> Self {
        let mut a: u16 = 0;
        let mut b: u16 = 0;
        let mut buf = [0i8; NHASH];
        for i in 0..NHASH {
            let v = z[i] as i8;
            let vu = v as i16 as u16;
            a = a.wrapping_add(vu);
            b = b.wrapping_add(((NHASH - i) as u16).wrapping_mul(vu));
            buf[i] = v;
        }
        Self { a, b, i: 0, z: buf }
    }

    fn next(&mut self, c: u8) {
        let old = self.z[self.i] as i16 as u16;
        let cv = c as i8;
        self.z[self.i] = cv;
        self.i = (self.i + 1) & (NHASH - 1);
        let cu = cv as i16 as u16;
        self.a = self.a.wrapping_sub(old).wrapping_add(cu);
        self.b = self
            .b
            .wrapping_sub((NHASH as u16).wrapping_mul(old))
            .wrapping_add(self.a);
    }

    fn hash_32bit(&self) -> u32 {
        u32::from(self.a) | (u32::from(self.b) << 16)
    }
}

fn put_int_b64(mut v: u32, out: &mut Vec<u8>) {
    const DIGITS: &[u8; 64] =
        b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ_abcdefghijklmnopqrstuvwxyz~";
    if v == 0 {
        out.push(b'0');
        return;
    }
    let mut buf = [0u8; 20];
    let mut i = 0usize;
    while v > 0 {
        buf[i] = DIGITS[(v & 0x3f) as usize];
        v >>= 6;
        i += 1;
    }
    for j in (0..i).rev() {
        out.push(buf[j]);
    }
}

fn digit_count_b64(v: usize) -> usize {
    let mut i = 1usize;
    let mut x = 64u64;
    while (v as u64) >= x {
        i += 1;
        x <<= 6;
    }
    i
}

fn fossil_checksum(z: &[u8]) -> u32 {
    let mut sum0 = 0u32;
    let mut sum1 = 0u32;
    let mut sum2 = 0u32;
    let mut sum3 = 0u32;
    let mut idx = 0usize;
    let mut n = z.len();
    while n >= 16 {
        sum0 = sum0.wrapping_add(
            u32::from(z[idx])
                + u32::from(z[idx + 4])
                + u32::from(z[idx + 8])
                + u32::from(z[idx + 12]),
        );
        sum1 = sum1.wrapping_add(
            u32::from(z[idx + 1])
                + u32::from(z[idx + 5])
                + u32::from(z[idx + 9])
                + u32::from(z[idx + 13]),
        );
        sum2 = sum2.wrapping_add(
            u32::from(z[idx + 2])
                + u32::from(z[idx + 6])
                + u32::from(z[idx + 10])
                + u32::from(z[idx + 14]),
        );
        sum3 = sum3.wrapping_add(
            u32::from(z[idx + 3])
                + u32::from(z[idx + 7])
                + u32::from(z[idx + 11])
                + u32::from(z[idx + 15]),
        );
        idx += 16;
        n -= 16;
    }
    while n >= 4 {
        sum0 = sum0.wrapping_add(u32::from(z[idx]));
        sum1 = sum1.wrapping_add(u32::from(z[idx + 1]));
        sum2 = sum2.wrapping_add(u32::from(z[idx + 2]));
        sum3 = sum3.wrapping_add(u32::from(z[idx + 3]));
        idx += 4;
        n -= 4;
    }
    sum3 = sum3
        .wrapping_add(sum2 << 8)
        .wrapping_add(sum1 << 16)
        .wrapping_add(sum0 << 24);
    if n >= 3 {
        sum3 = sum3.wrapping_add(u32::from(z[idx + 2]) << 8);
    }
    if n >= 2 {
        sum3 = sum3.wrapping_add(u32::from(z[idx + 1]) << 16);
    }
    if n >= 1 {
        sum3 = sum3.wrapping_add(u32::from(z[idx]) << 24);
    }
    sum3
}

/// `rbuDeltaCreate` (`sqldiff.c:918-1075`).
fn rbu_delta_create(z_src: &[u8], z_out: &[u8]) -> Vec<u8> {
    let len_src = z_src.len();
    let len_out = z_out.len();
    let mut delta = Vec::with_capacity(len_out + 60);

    put_int_b64(len_out as u32, &mut delta);
    delta.push(b'\n');

    if len_src <= NHASH {
        put_int_b64(len_out as u32, &mut delta);
        delta.push(b':');
        delta.extend_from_slice(z_out);
        put_int_b64(fossil_checksum(z_out), &mut delta);
        delta.push(b';');
        return delta;
    }

    let n_hash = len_src / NHASH;
    let mut collide = vec![-1i32; n_hash];
    let mut landmark = vec![-1i32; n_hash];
    let mut i = 0usize;
    while i < len_src - NHASH {
        let h = RollingHash::init(&z_src[i..]);
        let hv = (h.hash_32bit() as usize) % n_hash;
        collide[i / NHASH] = landmark[hv];
        landmark[hv] = (i / NHASH) as i32;
        i += NHASH;
    }

    let mut base = 0usize;
    while base + NHASH < len_out {
        let mut h = RollingHash::init(&z_out[base..]);
        let mut i = 0usize;
        let mut best_cnt = 0usize;
        let mut best_ofst = 0usize;
        let mut best_litsz = 0usize;
        loop {
            let hv = (h.hash_32bit() as usize) % n_hash;
            let mut i_block = landmark[hv];
            let mut limit = 250;
            while i_block >= 0 && limit > 0 {
                limit -= 1;
                let i_src = (i_block as usize) * NHASH;
                let mut j = 0usize;
                let mut x = i_src;
                let mut y = base + i;
                while x < len_src && y < len_out && z_src[x] == z_out[y] {
                    j += 1;
                    x += 1;
                    y += 1;
                }
                let j = j as isize - 1;

                let mut k = 1usize;
                while k < i_src && k <= i && z_src[i_src - k] == z_out[base + i - k] {
                    k += 1;
                }
                let k = k - 1;

                let ofst = i_src - k;
                let cnt = (j + k as isize + 1).max(0) as usize;
                let litsz = i - k;
                let sz = digit_count_b64(litsz) + digit_count_b64(cnt) + digit_count_b64(ofst) + 3;
                if cnt >= sz && cnt > best_cnt {
                    best_cnt = cnt;
                    best_ofst = ofst;
                    best_litsz = litsz;
                }
                i_block = collide[i_block as usize];
            }

            if best_cnt > 0 {
                if best_litsz > 0 {
                    put_int_b64(best_litsz as u32, &mut delta);
                    delta.push(b':');
                    delta.extend_from_slice(&z_out[base..base + best_litsz]);
                    base += best_litsz;
                }
                base += best_cnt;
                put_int_b64(best_cnt as u32, &mut delta);
                delta.push(b'@');
                put_int_b64(best_ofst as u32, &mut delta);
                delta.push(b',');
                break;
            }

            if base + i + NHASH >= len_out {
                let rem = len_out - base;
                put_int_b64(rem as u32, &mut delta);
                delta.push(b':');
                delta.extend_from_slice(&z_out[base..]);
                base = len_out;
                break;
            }

            h.next(z_out[base + i + NHASH]);
            i += 1;
        }
    }

    if base < len_out {
        let rem = len_out - base;
        put_int_b64(rem as u32, &mut delta);
        delta.push(b':');
        delta.extend_from_slice(&z_out[base..]);
    }
    put_int_b64(fossil_checksum(z_out), &mut delta);
    delta.push(b';');
    delta
}

// ---------------------------------------------------------------------------
// SQL helper functions registered on the sqldiff connection
// ---------------------------------------------------------------------------

fn is_ws(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r')
}

/// `gobble_token` (`sqldiff.c:1761-1792`).
fn gobble_token(input: &[u8]) -> Option<(String, &[u8])> {
    let mut p = 0usize;
    while p < input.len() && is_ws(input[p]) {
        p += 1;
    }
    let q = match input.get(p).copied() {
        Some(b'"') => Some(b'"'),
        Some(b'\'') => Some(b'\''),
        Some(b'`') => Some(b'`'),
        Some(b'[') => Some(b']'),
        _ => None,
    };
    let mut out = Vec::with_capacity(31);
    if let Some(qch) = q {
        p += 1;
        while p < input.len() && out.len() < 31 {
            if input[p] == qch {
                p += 1;
                if input.get(p).copied() != Some(qch) {
                    break;
                }
            }
            if out.len() < 31 {
                out.push(input[p]);
            }
            p += 1;
        }
    } else {
        while p < input.len() && !is_ws(input[p]) && input[p] != b'(' {
            if out.len() < 31 {
                out.push(input[p]);
            }
            p += 1;
        }
    }
    Some((String::from_utf8_lossy(&out).into_owned(), &input[p..]))
}

/// `module_name_func` (`sqldiff.c:1804-1827`).
fn module_name_from_sql(sql: &str) -> Option<String> {
    let (tok, rest) = gobble_token(sql.as_bytes())?;
    if !tok.eq_ignore_ascii_case("create") {
        return None;
    }
    let (tok, rest) = gobble_token(rest)?;
    if !tok.eq_ignore_ascii_case("virtual") {
        return None;
    }
    let (tok, rest) = gobble_token(rest)?;
    if !tok.eq_ignore_ascii_case("table") {
        return None;
    }
    let (_, rest) = gobble_token(rest)?;
    let (tok, rest) = gobble_token(rest)?;
    if !tok.eq_ignore_ascii_case("using") {
        return None;
    }
    let (tok, _) = gobble_token(rest)?;
    Some(tok)
}

/// `sqlite3_incomplete()` (`complete.c`, used by `shell_complete_sql`).
fn sqlite3_incomplete(z: &[u8]) -> i64 {
    const TRANS: [[u8; 8]; 8] = [
        [1, 0, 2, 3, 4, 2, 2, 2],
        [1, 1, 2, 3, 4, 2, 2, 2],
        [1, 2, 2, 2, 2, 2, 2, 2],
        [1, 3, 3, 2, 4, 2, 2, 2],
        [1, 4, 2, 2, 2, 4, 5, 2],
        [6, 5, 5, 5, 5, 5, 5, 5],
        [6, 6, 5, 5, 5, 5, 5, 7],
        [1, 7, 5, 5, 5, 5, 5, 5],
    ];
    const STATEMAP: [u8; 8] = [0, 0, 1, 1, 1, 3, 2, 1];
    let end = z.iter().position(|&b| b == 0).unwrap_or(z.len());
    let z = &z[..end];
    let n = z.len();
    let id_char = |c: u8| c.is_ascii_alphanumeric() || c == b'_' || c == b'$' || c >= 0x80;
    let is_space = |c: u8| matches!(c, b' ' | b'\r' | b'\t' | b'\n' | 0x0b | 0x0c);
    let mut state = 0u8;
    let mut pending = 0u8;
    let mut n_paren: i32 = 0;
    let mut i = 0usize;
    'outer: while i < n {
        if state == 2 || state == 5 {
            while i < n
                && !matches!(
                    z[i],
                    b';' | b'/' | b'-' | b'[' | b'`' | b'"' | b'\'' | b'(' | b')' | b'$' | b'@' | b':' | b'#'
                )
            {
                i += 1;
            }
            if i >= n {
                break;
            }
        }
        let token: usize;
        match z[i] {
            b';' => token = 0,
            b' ' | b'\r' | b'\t' | b'\n' | 0x0b | 0x0c => token = 1,
            b'/' => {
                if i + 1 >= n || z[i + 1] != b'*' {
                    token = 2;
                } else {
                    i += 2;
                    while i < n && (z[i] != b'*' || i + 1 >= n || z[i + 1] != b'/') {
                        i += 1;
                    }
                    if i >= n {
                        pending = b'/';
                        break 'outer;
                    }
                    i += 1;
                    token = 1;
                }
            }
            b'-' => {
                if i + 1 >= n || z[i + 1] != b'-' {
                    token = 2;
                } else {
                    while i < n && z[i] != b'\n' {
                        i += 1;
                    }
                    if i >= n {
                        pending = b'-';
                        break 'outer;
                    }
                    token = 1;
                }
            }
            b'[' => {
                i += 1;
                while i < n && z[i] != b']' {
                    i += 1;
                }
                if i >= n {
                    pending = b']';
                    break 'outer;
                }
                token = 2;
            }
            c @ (b'`' | b'"' | b'\'') => {
                i += 1;
                while i < n && z[i] != c {
                    i += 1;
                }
                if i >= n {
                    pending = c;
                    break 'outer;
                }
                token = 2;
            }
            b'$' | b'@' | b':' | b'#' => {
                let mut k = 1usize;
                let mut n_id = 0usize;
                while i + k < n {
                    let b = z[i + k];
                    if id_char(b) {
                        n_id += 1;
                        k += 1;
                    } else if b == b'(' && n_id > 0 {
                        k += 1;
                        while i + k < n && !is_space(z[i + k]) && z[i + k] != b')' {
                            k += 1;
                        }
                        if i + k < n && z[i + k] == b')' {
                            k += 1;
                        }
                        break;
                    } else if b == b':' && i + k + 1 < n && z[i + k + 1] == b':' {
                        k += 2;
                    } else {
                        break;
                    }
                }
                i += k - 1;
                token = 2;
            }
            b'(' => {
                n_paren += 1;
                token = 2;
            }
            b')' => {
                n_paren -= 1;
                token = 2;
            }
            c => {
                if c == 0xef && i + 2 < n && z[i + 1] == 0xbb && z[i + 2] == 0xbf {
                    i += 2;
                    token = 1;
                } else if id_char(c) {
                    let mut n_id = 1usize;
                    while i + n_id < n && id_char(z[i + n_id]) {
                        n_id += 1;
                    }
                    token = if matches!(c, b'c' | b'C' | b't' | b'T' | b'e' | b'E') {
                        let w = &z[i..i + n_id];
                        match c {
                            b'c' | b'C' if w.eq_ignore_ascii_case(b"create") => 4,
                            b't' | b'T' if w.eq_ignore_ascii_case(b"trigger") => 6,
                            b't' | b'T'
                                if w.eq_ignore_ascii_case(b"temp")
                                    || w.eq_ignore_ascii_case(b"temporary") =>
                            {
                                5
                            }
                            b'e' | b'E' if w.eq_ignore_ascii_case(b"end") => 7,
                            b'e' | b'E' if w.eq_ignore_ascii_case(b"explain") => 3,
                            _ => 2,
                        }
                    } else {
                        2
                    };
                    i += n_id - 1;
                } else {
                    token = 2;
                }
            }
        }
        state = TRANS[usize::from(state)][token];
        i += 1;
    }
    if state == 0 && pending == 0 {
        return 16;
    }
    if state == 1 {
        n_paren = 0;
    }
    ((i64::from(n_paren as u32)) << 32)
        | (i64::from(pending) << 16)
        | (i64::from(STATEMAP[usize::from(state)]) << 8)
        | i64::from(state > 1 || pending != 0)
}

/// `appendCompletion` (`sqldiff.c:1836-1869`).
fn append_completion(out: &mut String, z_base: &str, e_flags: i32) {
    let r = sqlite3_incomplete(z_base.as_bytes());
    let cc = ((r >> 16) & 0xff) as u8;
    let n_paren = (r >> 32) as i32;
    let e_semi = (r >> 8) & 0xff;
    let e_stat = r & 0xff;
    let b_semi = e_flags & 0x01 != 0;
    if cc == 0 {
    } else if cc == b'-' {
        if e_flags & 0x04 == 0 {
            out.push('\n');
        }
    } else if cc == b'/' {
        out.push_str("*/");
    } else {
        out.push(cc as char);
    }
    if n_paren > 0 {
        for _ in 0..n_paren {
            out.push(')');
        }
    }
    if e_stat == 0 || e_stat == 16 {
    } else if e_semi == 1 {
        if b_semi {
            out.push(';');
        }
    } else if e_semi == 2 {
        out.push_str(if b_semi { "END;" } else { "END" });
    } else if e_semi == 3 {
        out.push_str(if b_semi { ";END;" } else { ";END" });
    }
}

/// C `strtol(s, 0, 0)` cast to `unsigned int`.
fn parse_c_uint_base0(s: &str) -> u32 {
    let s = s.trim_start();
    let (neg, rest) = if let Some(r) = s.strip_prefix('-') {
        (true, r)
    } else if let Some(r) = s.strip_prefix('+') {
        (false, r)
    } else {
        (false, s)
    };
    let (radix, digits) = if let Some(r) = rest.strip_prefix("0x").or_else(|| rest.strip_prefix("0X"))
    {
        (16, r)
    } else if rest.starts_with('0') && rest.len() > 1 {
        (8, &rest[1..])
    } else {
        (10, rest)
    };
    let mut val: i64 = 0;
    for ch in digits.chars() {
        let Some(d) = ch.to_digit(radix) else {
            break;
        };
        val = val
            .saturating_mul(i64::from(radix))
            .saturating_add(i64::from(d));
    }
    if neg {
        val.wrapping_neg() as u32
    } else {
        val as u32
    }
}

fn main() {
    // Enable FTS3/FTS4/FTS5/R-Tree at runtime for `--vtab`, without polluting `sqliters` CLI's
    // compile_options.
    sqliters::types::set_fts3_options(true, true, false, true);
    sqliters::types::set_ext_options(true, true, true, true);

    let args: Vec<String> = env::args().collect();
    let mut g = GlobalVars {
        argv0: args.first().cloned().unwrap_or_else(|| "sqldiff".to_string()),
        b_schema_only: false,
        b_schema_pk: false,
        b_handle_vtab: false,
        f_debug: 0,
        b_unsafe: false,
        b_schema_compare: false,
    };

    let mut z_db1: Option<String> = None;
    let mut z_db2: Option<String> = None;
    let mut z_tab: Option<String> = None;
    let mut changeset_file: Option<String> = None;
    let mut mode = DiffMode::Sql;
    let mut exts: Vec<String> = Vec::new();
    let mut use_transaction = false;
    let mut never_use_transaction = false;

    let mut i = 1usize;
    while i < args.len() {
        let arg = &args[i];
        if let Some(rest) = arg.strip_prefix('-') {
            let opt = rest.strip_prefix('-').unwrap_or(rest);
            if opt == "changeset" {
                if i == args.len() - 1 {
                    g.cmdline_error(&format!("missing argument to {arg}"));
                }
                i += 1;
                changeset_file = Some(args[i].clone());
                mode = DiffMode::Changeset;
                never_use_transaction = true;
            } else if opt == "debug" {
                if i == args.len() - 1 {
                    g.cmdline_error(&format!("missing argument to {arg}"));
                }
                i += 1;
                g.f_debug = parse_c_uint_base0(&args[i]);
            } else if opt == "help" {
                g.show_help();
                return;
            } else if opt == "lib" || opt == "L" {
                if i == args.len() - 1 {
                    g.cmdline_error(&format!("missing argument to {arg}"));
                }
                i += 1;
                exts.push(args[i].clone());
            } else if opt == "primarykey" {
                g.b_schema_pk = true;
            } else if opt == "rbu" {
                mode = DiffMode::Rbu;
            } else if opt == "schema" {
                g.b_schema_only = true;
            } else if opt == "summary" {
                mode = DiffMode::Summary;
            } else if opt == "table" {
                if i == args.len() - 1 {
                    g.cmdline_error(&format!("missing argument to {arg}"));
                }
                i += 1;
                let t = args[i].clone();
                g.b_schema_compare = t.eq_ignore_ascii_case("sqlite_schema")
                    || t.eq_ignore_ascii_case("sqlite_master");
                z_tab = Some(t);
            } else if opt == "transaction" {
                use_transaction = true;
            } else if opt == "unsafe" {
                g.b_unsafe = true;
            } else if opt == "vtab" {
                g.b_handle_vtab = true;
            } else {
                g.cmdline_error(&format!("unknown option: {arg}"));
            }
        } else if z_db1.is_none() {
            z_db1 = Some(arg.clone());
        } else if z_db2.is_none() {
            z_db2 = Some(arg.clone());
        } else {
            g.cmdline_error(&format!("unknown argument: {arg}"));
        }
        i += 1;
    }

    let (Some(z_db1), Some(z_db2)) = (z_db1, z_db2) else {
        g.cmdline_error("two database arguments required");
    };
    if g.b_schema_only
        && g.b_schema_compare
        && let Some(ref t) = z_tab
    {
        g.cmdline_error(&format!("The --schema option is useless with --table {t} ."));
    }

    // Open changeset output file if requested (`sqldiff.c:2026-2029`).
    let mut file_out: Option<BufWriter<File>> = if let Some(ref path) = changeset_file {
        match File::create(path) {
            Ok(f) => Some(BufWriter::new(f)),
            Err(_) => g.cmdline_error(&format!("cannot open: {path}")),
        }
    } else {
        None
    };

    let db = match Connection::open_with_flags(&z_db1, OpenFlags::READONLY) {
        Ok(c) => c,
        Err(_) => g.cmdline_error(&format!("cannot open database file \"{z_db1}\"")),
    };
    if g.b_unsafe {
        let _ = db.db_config_writable_schema(Some(true));
    } else {
        let _ = db.set_defensive(true);
        let _ = db.set_trusted_schema(false);
    }
    let _ = db.create_scalar_function("shell_complete_sql", 1, FunctionFlags::NONE, |args| {
        let sql = match args.first().map(|a| &a.value) {
            Some(Value::Null) | None => return Ok(RuntimeValue::plain(Value::Null)),
            Some(v) => v.to_text_lossy(),
        };
        let mut out = sql.clone();
        append_completion(&mut out, &sql, 0);
        Ok(RuntimeValue::plain(Value::Text(out)))
    });

    if db.execute("SELECT * FROM sqlite_schema").is_err() {
        g.cmdline_error(&format!(
            "\"{z_db1}\" does not appear to be a valid SQLite database"
        ));
    }
    match Connection::open_with_flags(&z_db2, OpenFlags::READONLY) {
        Ok(db2) => drop(db2),
        Err(_) => g.cmdline_error(&format!("cannot open database file \"{z_db2}\"")),
    }

    if let Some(ext) = exts.first() {
        g.cmdline_error(&format!(
            "error loading {ext}: load_extension is not supported"
        ));
    }

    let attach_sql = format!("ATTACH {} as aux;", sql_quote_q(&z_db2));
    if db.execute(&attach_sql).is_err() {
        g.cmdline_error(&format!("cannot attach database \"{z_db2}\""));
    }
    if db.execute("SELECT * FROM aux.sqlite_schema").is_err() {
        g.cmdline_error(&format!(
            "\"{z_db2}\" does not appear to be a valid SQLite database"
        ));
    }

    if never_use_transaction {
        use_transaction = false;
    }

    let stdout_handle = io::stdout();
    let mut stdout_writer = BufWriter::new(stdout_handle.lock());
    let out: &mut dyn Write = match file_out.as_mut() {
        Some(f) => f,
        None => &mut stdout_writer,
    };

    let run = (|| -> io::Result<()> {
        if use_transaction {
            writeln!(out, "BEGIN TRANSACTION;")?;
        }
        if mode == DiffMode::Rbu {
            writeln!(
                out,
                "CREATE TABLE IF NOT EXISTS rbu_count\
                 (tbl TEXT PRIMARY KEY COLLATE NOCASE, cnt INTEGER) WITHOUT ROWID;"
            )?;
        }

        let b_drop_idx = mode == DiffMode::Sql && g.f_debug == 0;
        let single_tab = z_tab.is_some();
        let tables: Vec<String> = if let Some(ref tab) = z_tab {
            vec![tab.clone()]
        } else {
            let sql = g.all_tables_sql(&db);
            let mut stmt = g.db_prepare(&db, sql);
            let mut list = Vec::new();
            while let Ok(StepResult::Row(row)) = stmt.step() {
                list.push(val_to_text_lossy(row.get(0)));
            }
            list
        };
        if b_drop_idx {
            // sqldiff.c:2255 (trunk 28a1187): drop old indexes from all tables first.
            for tab in &tables {
                g.drop_indexes(&db, tab, out)?;
            }
        }
        for tab in &tables {
            if !single_tab
                && mode == DiffMode::Sql
                && tab.eq_ignore_ascii_case("sqlite_sequence")
            {
                // sqldiff.c:2313 (trunk b4ff217): already handled per-table by diff_sequence().
                continue;
            }
            match mode {
                DiffMode::Sql => g.diff_one_table(&db, tab, out)?,
                DiffMode::Rbu => g.rbudiff_one_table(&db, tab, out)?,
                DiffMode::Summary => g.summarize_one_table(&db, tab, out)?,
                DiffMode::Changeset => g.changeset_one_table(&db, tab, out)?,
            }
        }
        out.flush()?;
        Ok(())
    })();

    if let Err(e) = run {
        g.runtime_error(&format!("I/O error: {e}"));
    }

    if use_transaction {
        let _ = writeln!(stdout_writer, "COMMIT;");
    }
    let _ = stdout_writer.flush();
    if let Some(mut f) = file_out {
        let _ = f.flush();
    }
}
