//! `diskused(SCHEMA)` (ext/misc/diskused.c): a text report of how much space the tables and
//! indexes of a database use, built from the dbstat virtual table through a temp table.
//!
//! The function runs its SQL on the calling connection, so it works where the core lends
//! the connection to a function (a statement that reads no table, such as the shell's
//! `SELECT diskused('main')`).

use sqliters_types::{ErrorCode, FunctionFlags, Result, RuntimeValue, SqliteError, Value};

use crate::{Connection, ScopedQuery, ScopedScalarSql};

/// `sqlite3_mprintf()` of a format and its arguments.
fn pf(fmt: &str, args: &[Value]) -> String {
    let bytes = sqliters_vdbe::printf::sqlite_printf(fmt.as_bytes(), args).unwrap_or_default();
    String::from_utf8_lossy(&bytes).into_owned()
}

fn text(s: &str) -> Value {
    Value::Text(s.to_owned())
}

/// `sqlite3_column_int64()`
fn col_i64(q: &[Value], i: usize) -> i64 {
    q.get(i).map_or(0, Value::to_integer_lossy)
}

/// `sqlite3_column_text()` (NULL: none)
fn col_text(q: &[Value], i: usize) -> Option<String> {
    match q.get(i) {
        None | Some(Value::Null) => None,
        Some(v) => Some(v.to_text_lossy()),
    }
}

/// `DiskUsed`: the state of one analysis.
struct DiskUsed<'a> {
    sql: &'a mut dyn ScopedScalarSql,
    /// `pOut`
    out: String,
    /// `zSU`: the name of the temp table
    z_su: Option<String>,
    /// `p->db==0`: the state was reset (after an error)
    db_gone: bool,
    /// `sqlite3_result_error()`: the last error message set
    error: Option<String>,
}

impl DiskUsed<'_> {
    /// `diskusedReset()`
    fn reset(&mut self) {
        if let Some(su) = self.z_su.take()
            && !self.db_gone
        {
            let _ = self.sql.run_one(&format!("DROP TABLE temp.{su};"));
        }
        self.out.clear();
        self.db_gone = true;
    }

    /// `diskusedError()`
    fn error(&mut self, msg: String) {
        self.error = Some(msg);
        self.reset();
    }

    /// `sqlite3_errmsg(p->db)` after a failed step (`p->db` is NULL once reset).
    fn errmsg(&self, e: Option<&SqliteError>) -> String {
        if self.db_gone {
            "out of memory".to_owned()
        } else {
            e.map_or_else(|| "not an error".to_owned(), |e| e.message.clone())
        }
    }

    /// `diskusedPrepare()` / `diskusedVPrep()`, stepped to the end at once.
    fn prepare(&mut self, sql: &str) -> Option<ScopedQuery> {
        match self.sql.run_one(sql) {
            Ok(q) => Some(q),
            Err(e) => {
                self.error(format!("SQL parse error: {}\nOriginal SQL: {sql}", e.message));
                self.reset();
                None
            }
        }
    }

    /// `diskusedStmtFinish()`: `rc` is the loop's result (`None`: SQLITE_DONE).
    fn stmt_finish(&mut self, rc: Option<i32>, q: &ScopedQuery) -> i32 {
        let rc = rc.unwrap_or(0);
        // (sqlite3_reset() then reports the step's error)
        let reset_rc = q.step_error.as_ref().map_or(0, |e| e.code as i32);
        if rc != 0 || reset_rc != 0 {
            let msg = self.errmsg(q.step_error.as_ref());
            self.error(format!("SQL run-time error: {msg}\nOriginal SQL: {}", q.sql));
            self.reset();
            return if rc != 0 { rc } else { reset_rc };
        }
        0
    }

    /// The loop's result over a statement's rows: SQLITE_DONE or the step error's code.
    fn loop_rc(q: &ScopedQuery) -> Option<i32> {
        q.step_error.as_ref().map(|e| e.code as i32)
    }

    /// `diskusedSql()`
    fn run(&mut self, sql: &str) -> i32 {
        let Some(q) = self.prepare(sql) else { return 1 };
        if let Some(e) = &q.step_error {
            let msg = self.errmsg(Some(e));
            self.error(format!("SQL run-time error: {msg}\nOriginal SQL: {}", q.sql));
            self.reset();
            return e.code as i32;
        }
        0
    }

    /// `diskusedSqlInt()`
    fn sql_int(&mut self, res: &mut i64, sql: &str) -> i32 {
        let Some(q) = self.prepare(sql) else { return 1 };
        if let Some(row) = q.rows.first() {
            *res = col_i64(row.values(), 0);
            return 0;
        }
        if let Some(e) = &q.step_error {
            if !self.db_gone {
                let msg = self.errmsg(Some(e));
                self.error(format!("SQL run-time error: {msg}\nOriginal SQL: {}", q.sql));
            }
            self.reset();
            return e.code as i32;
        }
        0
    }

    /// `diskusedTitle()`
    fn title(&mut self, title: &str) {
        let first = if self.out.is_empty() { "/" } else { "\n*" };
        if title.len() >= 75 {
            self.out.push_str(&format!("{first}** {title}\n\n"));
        } else {
            let extra = 74 - title.len();
            self.out.push_str(&format!("{first}** {title} {}\n\n", "*".repeat(extra)));
        }
    }

    /// `diskusedLine()`: the description padded with dots to 50 columns, then `txt`.
    fn line(&mut self, desc: Option<&str>, txt: &str) {
        let desc = desc.unwrap_or("");
        if desc.len() >= 50 {
            self.out.push_str(&format!("{desc} {txt}"));
        } else {
            self.out.push_str(&format!("{desc}{} {txt}", ".".repeat(50 - desc.len())));
        }
    }

    fn line_int(&mut self, desc: &str, v: i64) {
        self.line(Some(desc), &format!("{v}\n"));
    }

    /// `diskusedLine(p, desc, "%-11lld ", v)`
    fn line_count(&mut self, desc: Option<&str>, v: i64) {
        self.line(desc, &format!("{v:<11} "));
    }

    /// `diskusedPercent()`
    fn percent(&mut self, num: i64, denom: i64) {
        let r = if num == 0 {
            0.0
        } else if denom == 0 {
            self.out.push('\n');
            return;
        } else {
            num as f64 * 100.0 / denom as f64
        };
        // diskused.c:272 (f565c8e): avoid exponential notation for very small percentages.
        let mut z_num = if r > 0.0 && r < 0.0001 {
            "<0.0001".to_string()
        } else {
            pf(if r >= 10.0 { "%.3g" } else { "%.2g" }, &[Value::Real(r)])
        };
        z_num.truncate(94);
        let n_leading = match z_num.find('.') {
            None => {
                let n = z_num.len();
                z_num.push_str(".0");
                n
            }
            Some(dp) => dp,
        };
        if n_leading < 3 {
            self.out.push_str(&" ".repeat(3 - n_leading));
        }
        self.out.push_str(&z_num);
        self.out.push_str("%\n");
    }

    /// `diskusedSubreport()`
    fn subreport(&mut self, title: &str, where_: &str, pgsz: i64, n_page: i64) -> i32 {
        let su = self.z_su.clone().unwrap_or_default();
        let Some(q) = self.prepare(&format!(
            concat!(
                "SELECT\n",
                "  sum(if(is_without_rowid OR is_index,nentry,leaf_entries)),\n",
                "  sum(payload),\n",
                "  sum(ovfl_payload),\n",
                "  max(mx_payload),\n",
                "  sum(ovfl_cnt),\n",
                "  sum(leaf_pages),\n",
                "  sum(int_pages),\n",
                "  sum(ovfl_pages),\n",
                "  sum(leaf_unused),\n",
                "  sum(int_unused),\n",
                "  sum(ovfl_unused),\n",
                "  max(depth),\n",
                "  count(*),\n",
                "  sum(int_entries)\n",
                " FROM temp.{} WHERE {}"
            ),
            su, where_
        )) else {
            return 1;
        };
        let mut rc = Self::loop_rc(&q);
        if let Some(row) = q.rows.first() {
            let v = row.values();
            self.title(title);
            let nentry = col_i64(v, 0);
            let payload = col_i64(v, 1);
            let ovfl_payload = col_i64(v, 2);
            let mx_payload = col_i64(v, 3);
            let ovfl_cnt = col_i64(v, 4);
            let leaf_pages = col_i64(v, 5);
            let int_pages = col_i64(v, 6);
            let ovfl_pages = col_i64(v, 7);
            let leaf_unused = col_i64(v, 8);
            let int_unused = col_i64(v, 9);
            let ovfl_unused = col_i64(v, 10);
            let depth = col_i64(v, 11);
            let cnt = col_i64(v, 12);
            let int_cell = col_i64(v, 13);
            rc = None;

            let total_pages = leaf_pages + int_pages + ovfl_pages;
            let pct = pf("%.3g%%\n", &[Value::Real((total_pages as f64 * 100.0) / n_page as f64)]);
            self.line(Some("Percentage of total database"), &pct);
            self.line_int("Number of entries", nentry);
            let storage = total_pages * pgsz;
            self.line_int("Bytes of storage consumed", storage);
            self.line_count(Some("Bytes of payload"), payload);
            self.percent(payload, storage);
            if ovfl_cnt > 0 {
                self.line_count(Some("Bytes of payload in overflow"), ovfl_payload);
                self.percent(ovfl_payload, payload);
            }
            let total_unused = leaf_unused + int_unused + ovfl_unused;
            let total_meta = storage - payload - total_unused;
            self.line_count(Some("Bytes of metadata"), total_meta);
            self.percent(total_meta, storage);
            if cnt == 1 {
                self.line_int("B-tree depth", depth);
                if int_cell > 1 {
                    let f = pf("%.1f\n", &[Value::Real((int_cell + int_pages) as f64 / int_pages as f64)]);
                    self.line(Some("Average fanout"), &f);
                }
            }
            if nentry > 0 {
                let f = pf("%.1f\n", &[Value::Real(payload as f64 / nentry as f64)]);
                self.line(Some("Average payload per entry"), &f);
                let f = pf("%.1f\n", &[Value::Real(total_unused as f64 / nentry as f64)]);
                self.line(Some("Average unused bytes per entry"), &f);
                let f = pf("%.1f\n", &[Value::Real(total_meta as f64 / nentry as f64)]);
                self.line(Some("Average metadata per entry"), &f);
            }
            self.line_int("Maximum single-entry payload", mx_payload);
            if nentry > 0 {
                self.line_count(Some("Entries that use overflow"), ovfl_cnt);
                self.percent(ovfl_cnt, nentry);
            }
            if int_pages > 0 {
                self.line_int("Index pages used", int_pages);
            }
            self.line_int("Primary pages used", leaf_pages);
            if ovfl_cnt != 0 {
                self.line_int("Overflow pages used", ovfl_pages);
            }
            self.line_int("Total pages used", total_pages);
            if int_pages > 0 {
                self.line_int("Unused bytes on index pages", int_unused);
            }
            self.line_int("Unused bytes on primary pages", leaf_unused);
            if ovfl_cnt != 0 {
                self.line_int("Unused bytes on overflow pages", ovfl_unused);
            }
            self.line_count(Some("Unused bytes on all pages"), total_unused);
            self.percent(total_unused, storage);
            // (the statement is not stepped again: its reset reports nothing)
            let done = ScopedQuery { step_error: None, ..q };
            return self.stmt_finish(rc, &done);
        }
        self.stmt_finish(rc, &q)
    }
}

/// `diskusedFunc()`: the report, `None` for a NULL result, or the error message.
fn diskused(sql: &mut dyn ScopedScalarSql, schema: Option<String>) -> std::result::Result<Option<String>, String> {
    let mut s = DiskUsed { sql, out: String::new(), z_su: None, db_gone: false, error: None };
    macro_rules! fail {
        () => {
            return Err(s.error.take().unwrap_or_default())
        };
    }
    let z_schema = match schema {
        None => "main".to_owned(),
        Some(z) => {
            if sqliters_vdbe::sqlite_like_match("temp", &z, None) {
                s.reset();
                return Ok(Some("cannot analyze \"temp\"".to_owned()));
            }
            z
        }
    };
    let sch = || text(&z_schema);
    let mut ii = 0;
    let rc = s.sql_int(
        &mut ii,
        &pf("SELECT 1 FROM pragma_database_list WHERE name=%Q COLLATE nocase", &[sch()]),
    );
    // diskused.c:474-478: propagate SQL/OOM error before checking whether the schema exists.
    if rc != 0 {
        fail!();
    }
    if ii == 0 {
        s.reset();
        return Ok(Some("no such database".to_owned()));
    }
    let mut r = [0u8; 16];
    sqliters_types::prng::randomness(&mut r);
    let r0 = u64::from_ne_bytes(r[..8].try_into().unwrap_or_default());
    let r1 = u64::from_ne_bytes(r[8..].try_into().unwrap_or_default());
    let su = format!("diskused{r0:016x}{r1:016x}");
    s.z_su = Some(su.clone());

    // The s.zSU table holds the data used for the analysis.
    let rc = s.run(&format!(
        concat!(
            "CREATE TABLE temp.{}(\n",
            "   name text,                -- A table or index\n",
            "   tblname text,             -- Table that owns name\n",
            "   is_index boolean,         -- TRUE if it is an index\n",
            "   is_without_rowid boolean, -- TRUE if WITHOUT ROWID table\n",
            "   nentry int,               -- Number of entries in the BTree\n",
            "   leaf_entries int,         -- Number of leaf entries\n",
            "   depth int,                -- Depth of the b-tree\n",
            "   payload int,              -- Total data stored in this table/index\n",
            "   ovfl_payload int,         -- Total data stored on overflow pages\n",
            "   ovfl_cnt int,             -- Number of entries that use overflow\n",
            "   mx_payload int,           -- Maximum payload size\n",
            "   int_pages int,            -- Interior pages used\n",
            "   leaf_pages int,           -- Leaf pages used\n",
            "   ovfl_pages int,           -- Overflow pages used\n",
            "   int_unused int,           -- Unused bytes on interior pages\n",
            "   leaf_unused int,          -- Unused bytes on primary pages\n",
            "   ovfl_unused int,          -- Unused bytes on overflow pages\n",
            "   int_entries int           -- Btree cells on internal pages\n",
            ");"
        ),
        su
    ));
    if rc != 0 {
        fail!();
    }
    let populate = pf(
        concat!(
            "WITH\n",
            "  allidx(idxname) AS (\n",
            "    SELECT name FROM \"%w\".sqlite_schema WHERE type='index'\n",
            "  ),\n",
            "  allobj(allname,tblname,isidx,isworowid) AS (\n",
            "    SELECT 'sqlite_schema',\n",
            "           'sqlite_schema',\n",
            "           0,\n",
            "           0\n",
            "    UNION ALL\n",
            "    SELECT name,\n",
            "           tbl_name,\n",
            "           type='index',\n",
            "           EXISTS(SELECT 1\n",
            "                    FROM pragma_index_list(sqlite_schema.name,%Q)\n",
            "                   WHERE pragma_index_list.origin='pk'\n",
            "                     AND pragma_index_list.name NOT IN allidx)\n",
            "      FROM \"%w\".sqlite_schema\n",
            "  )\n",
            "INSERT INTO temp.%s\n",
            "  SELECT\n",
            "    allname,\n",
            "    tblname,\n",
            "    isidx,\n",
            "    isworowid,\n",
            "    sum(ncell),\n",
            "    sum((pagetype='leaf')*ncell),\n",
            "    max((length(if(path GLOB '*+*','',path))+3)/4),\n",
            "    sum(payload),\n",
            "    sum((pagetype='overflow')*payload),\n",
            "    sum(path GLOB '*+000000'),\n",
            "    max(mx_payload),\n",
            "    sum(pagetype='internal'),\n",
            "    sum(pagetype='leaf'),\n",
            "    sum(pagetype='overflow'),\n",
            "    sum((pagetype='internal')*unused),\n",
            "    sum((pagetype='leaf')*unused),\n",
            "    sum((pagetype='overflow')*unused),\n",
            "    sum(if(pagetype='internal',ncell))\n",
            "  FROM allobj CROSS JOIN dbstat(%Q) \n",
            "  WHERE dbstat.name=allobj.allname\n",
            "  GROUP BY allname;\n"
        ),
        &[sch(), sch(), sch(), text(&su), sch()],
    );
    if s.run(&populate) != 0 {
        fail!();
    }

    let mut n_page = 0;
    if s.sql_int(&mut n_page, &pf("PRAGMA \"%w\".page_count", &[sch()])) != 0 {
        fail!();
    }
    if n_page <= 0 {
        // a very brief reply for an empty database
        s.reset();
        return Ok(Some("empty database".to_owned()));
    }

    // Begin generating the report
    s.title("Database storage utilization report");
    let mut pgsz = 0;
    if s.sql_int(&mut pgsz, &pf("PRAGMA \"%w\".page_size", &[sch()])) != 0 {
        fail!();
    }
    s.line_int("Page size in bytes", pgsz);
    s.line_int("Pages in the database", n_page);

    let mut n_page_in_use = 0;
    if s.sql_int(&mut n_page_in_use, &format!("SELECT sum(leaf_pages+int_pages+ovfl_pages) FROM temp.{su}")) != 0 {
        fail!();
    }
    s.line_count(Some("Pages that store data"), n_page_in_use);
    s.percent(n_page_in_use, n_page);

    let mut n_free_list = 0;
    if s.sql_int(&mut n_free_list, &pf("PRAGMA \"%w\".freelist_count", &[sch()])) != 0 {
        fail!();
    }
    s.line_count(Some("Pages on the freelist"), n_free_list);
    s.percent(n_free_list, n_page);

    let mut ii = 0;
    if s.sql_int(&mut ii, &pf("PRAGMA \"%w\".auto_vacuum", &[sch()])) != 0 {
        fail!();
    }
    if ii == 0 || n_page <= 1 {
        ii = 0;
    } else {
        let r_ptrs_per_page = (pgsz / 5) as f64;
        let r_av_page = (n_page as f64 - 1.0) / (r_ptrs_per_page + 1.0);
        ii = r_av_page.ceil() as i64;
    }
    s.line_count(Some("Pages of auto-vacuum overhead"), ii);
    s.percent(ii, n_page);

    let mut ii = 0;
    if s.sql_int(&mut ii, &pf("SELECT count(*)+1 FROM \"%w\".sqlite_schema WHERE type='table'", &[sch()])) != 0 {
        fail!();
    }
    s.line_int("Number of tables", ii);
    let mut n_wo_rowid = 0;
    if s.sql_int(&mut n_wo_rowid, &pf("SELECT count(*) FROM \"%w\".pragma_table_list WHERE wr", &[sch()])) != 0 {
        fail!();
    }
    if n_wo_rowid > 0 {
        s.line_int("Number of WITHOUT ROWID tables", n_wo_rowid);
        s.line_int("Number of rowid tables", ii - n_wo_rowid);
    }
    let mut n_index = 0;
    if s.sql_int(&mut n_index, &pf("SELECT count(*) FROM \"%w\".sqlite_schema WHERE type='index'", &[sch()])) != 0 {
        fail!();
    }
    s.line_int("Number of indexes", n_index);
    let mut ii = 0;
    if s.sql_int(
        &mut ii,
        &pf(
            "SELECT count(*) FROM \"%w\".sqlite_schema WHERE name GLOB 'sqlite_autoindex_*' AND type='index'",
            &[sch()],
        ),
    ) != 0
    {
        fail!();
    }
    s.line_int("Number of defined indexes", n_index - ii);
    s.line_int("Number of implied indexes", ii);
    s.line_int("Size of the database in bytes", pgsz * n_page);
    let mut ii = 0;
    if s.sql_int(
        &mut ii,
        &format!("SELECT sum(payload) FROM temp.{su} WHERE NOT is_index AND name NOT LIKE 'sqlite_schema'"),
    ) != 0
    {
        fail!();
    }
    s.line_count(Some("Bytes of payload"), ii);
    s.percent(ii, pgsz * n_page);

    for (title, col) in [
        ("Page counts for all tables with their indexes", "tblname"),
        ("Page counts for all tables and indexes separately", "name"),
    ] {
        s.title(title);
        let Some(q) = s.prepare(&format!(
            concat!(
                "SELECT upper({col}),\n",
                "       sum(int_pages+leaf_pages+ovfl_pages)\n",
                "  FROM temp.{su}\n",
                " WHERE {col} IS NOT NULL\n",
                " GROUP BY 1\n",
                " ORDER BY 2 DESC, 1;"
            ),
            col = col,
            su = su
        )) else {
            fail!();
        };
        for row in &q.rows {
            let v = row.values();
            let nn = col_i64(v, 1);
            s.line_count(col_text(v, 0).as_deref(), nn);
            s.percent(nn, n_page);
        }
        if s.stmt_finish(DiskUsed::loop_rc(&q), &q) != 0 {
            fail!();
        }
    }

    if s.subreport("All tables and indexes", "1", pgsz, n_page) != 0 {
        fail!();
    }
    if s.subreport("All tables", "NOT is_index", pgsz, n_page) != 0 {
        fail!();
    }
    if n_wo_rowid > 0 {
        if s.subreport("All WITHOUT ROWID tables", "is_without_rowid", pgsz, n_page) != 0 {
            fail!();
        }
        if s.subreport("All rowid tables", "NOT is_without_rowid AND NOT is_index", pgsz, n_page) != 0 {
            fail!();
        }
    }
    if s.subreport("All indexes", "is_index", pgsz, n_page) != 0 {
        fail!();
    }

    let Some(q) = s.prepare(&format!(
        "SELECT upper(tblname), tblname, sum(is_index) FROM temp.{su} GROUP BY 1 ORDER BY 1"
    )) else {
        fail!();
    };
    let mut rc = DiskUsed::loop_rc(&q);
    for row in &q.rows {
        let v = row.values();
        let z_upper = col_text(v, 0).unwrap_or_default();
        let z_name = col_text(v, 1);
        let qn = || z_name.as_deref().map_or(Value::Null, text);
        let n_sub_index = col_i64(v, 2) as i32;
        if n_sub_index == 0 {
            let r = s.subreport(&format!("Table {z_upper}"), &pf("name=%Q", &[qn()]), pgsz, n_page);
            if r != 0 {
                rc = Some(r);
                break;
            }
        } else {
            let r = s.subreport(
                &format!("Table {z_upper} and all its indexes"),
                &pf("tblname=%Q", &[qn()]),
                pgsz,
                n_page,
            );
            if r != 0 {
                rc = Some(r);
                break;
            }
            let r = s.subreport(&format!("Table {z_upper} w/o any indexes"), &pf("name=%Q", &[qn()]), pgsz, n_page);
            if r != 0 {
                rc = Some(r);
                break;
            }
            if n_sub_index > 1 {
                let r = s.subreport(
                    &format!("All indexes of table {z_upper}"),
                    &pf("tblname=%Q AND is_index", &[qn()]),
                    pgsz,
                    n_page,
                );
                if r != 0 {
                    rc = Some(r);
                    break;
                }
            }
            let Some(q2) = s.prepare(&pf(
                "SELECT name, upper(name) FROM temp.%s WHERE is_index AND tblname=%Q",
                &[text(&su), qn()],
            )) else {
                // (SQLITE_NOMEM)
                rc = Some(ErrorCode::NoMem as i32);
                break;
            };
            let mut rc2 = DiskUsed::loop_rc(&q2);
            for r2 in &q2.rows {
                let v2 = r2.values();
                let z_u = col_text(v2, 1).unwrap_or_default();
                let z_n = col_text(v2, 0);
                let r = s.subreport(
                    &format!("Index {z_u}"),
                    &pf("name=%Q", &[z_n.as_deref().map_or(Value::Null, text)]),
                    pgsz,
                    n_page,
                );
                if r != 0 {
                    rc2 = Some(r);
                    break;
                }
            }
            let r = s.stmt_finish(rc2, &q2);
            if r != 0 {
                rc = Some(r);
                break;
            }
        }
    }
    if s.stmt_finish(rc, &q) != 0 {
        fail!();
    }

    // SQL statements that recreate the raw data used for the analysis
    s.title("Raw data used to generate this report");
    s.out.push_str(concat!(
        "The following SQL will create a table named \"space_used\" which\n",
        "contains most of the information used to generate the report above.\n"
    ));
    s.out = s.out.replace("*/", "+/");
    s.out.push_str(concat!(
        "*/\n",
        "BEGIN;\n",
        "CREATE TABLE space_used(\n",
        "   name text,                -- A table or index\n",
        "   tblname text,             -- Table that owns name\n",
        "   is_index boolean,         -- TRUE if it is an index\n",
        "   is_without_rowid boolean, -- TRUE if WITHOUT ROWID table\n",
        "   nentry int,               -- Number of entries in the BTree\n",
        "   leaf_entries int,         -- Number of leaf entries\n",
        "   depth int,                -- Depth of the b-tree\n",
        "   payload int,              -- Total data in this table/index\n",
        "   ovfl_payload int,         -- Total data on overflow pages\n",
        "   ovfl_cnt int,             -- Entries that use overflow\n",
        "   mx_payload int,           -- Maximum payload size\n",
        "   int_pages int,            -- Interior pages used\n",
        "   leaf_pages int,           -- Leaf pages used\n",
        "   ovfl_pages int,           -- Overflow pages used\n",
        "   int_unused int,           -- Unused bytes on interior pages\n",
        "   leaf_unused int,          -- Unused bytes on primary pages\n",
        "   ovfl_unused int,          -- Unused bytes on overflow pages\n",
        "   int_entries int           -- B-tree entries on internal pages\n",
        ");\n",
        "INSERT INTO space_used VALUES\n"
    ));
    let Some(q) = s.prepare(&format!(
        concat!(
            "SELECT quote(name), quote(tblname),\n",
            "       is_index, is_without_rowid, nentry, leaf_entries,\n",
            "       depth, payload, ovfl_payload, ovfl_cnt, mx_payload,\n",
            "       int_pages, leaf_pages, ovfl_pages, int_unused,\n",
            "       leaf_unused, ovfl_unused, int_entries\n",
            "  FROM temp.{};"
        ),
        su
    )) else {
        fail!();
    };
    for (n, row) in q.rows.iter().enumerate() {
        let v = row.values();
        if n > 0 {
            s.out.push_str(",\n");
        }
        // (%s of a NULL column text prints as an empty string in sqlite3_str_appendf)
        let mut line = format!(
            " ({},{}",
            col_text(v, 0).unwrap_or_default(),
            col_text(v, 1).unwrap_or_default()
        );
        for i in 2..18 {
            line.push_str(&format!(",{}", col_i64(v, i)));
        }
        line.push(')');
        s.out.push_str(&line);
    }
    if let Some(e) = &q.step_error {
        let msg = s.errmsg(Some(e));
        s.error(format!("SQL run-time error: {msg}\nSQL: {}", q.sql));
        fail!();
    }
    s.out.push_str(";\nCOMMIT;");

    let result = (!s.out.is_empty()).then(|| std::mem::take(&mut s.out));
    s.reset();
    Ok(result)
}

/// Registers `diskused(SCHEMA)` (`sqlite3_diskused_init`).
pub fn register_diskused(conn: &Connection) -> Result<()> {
    conn.register_scoped_scalar_function("diskused", 1, FunctionFlags::DIRECTONLY, |args, sql| {
        let schema = match &args[0].value {
            Value::Null => None,
            v => Some(v.to_text_lossy()),
        };
        let Some(sql) = sql else {
            return Err(SqliteError::new(ErrorCode::Error, "diskused() cannot run SQL from here"));
        };
        match diskused(sql, schema) {
            Ok(Some(t)) => Ok(RuntimeValue::plain(Value::Text(t))),
            Ok(None) => Ok(RuntimeValue::null()),
            Err(msg) => Err(SqliteError::new(ErrorCode::Error, msg)),
        }
    })
}
