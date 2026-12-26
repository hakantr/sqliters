#![forbid(unsafe_code)]
//! Pure safe Rust port of SQLite's standard `speedtest1.c` (`testset_main`, tests 100..990)
//! exercising the C-aligned public API (`Connection::prepare_v2`, `bind_*`, `step`, `reset`,
//! `column_*`) with identical PRNG, schemas, queries, and RC4-style verification hash.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use sqliters::{Connection, FunctionFlags, Statement, StepResult, StorageClass, Value};

struct VerifyHash {
    i: u8,
    j: u8,
    s: [u8; 256],
    r: [u8; 32],
}

impl VerifyHash {
    fn new() -> Self {
        let mut s = [0u8; 256];
        for (k, slot) in s.iter_mut().enumerate() {
            *slot = k as u8;
        }
        Self {
            i: 0,
            j: 0,
            s,
            r: [0u8; 32],
        }
    }

    fn update(&mut self, data: &[u8]) {
        let mut i = self.i;
        let mut j = self.j;
        for &b in data {
            j = j.wrapping_add(self.s[usize::from(i)]).wrapping_add(b);
            self.s.swap(usize::from(i), usize::from(j));
            i = i.wrapping_add(1);
        }
        self.i = i;
        self.j = j;
    }

    fn finalize(&mut self) -> String {
        self.update(b"\n");
        let mut i = self.i;
        let mut j = self.j;
        for slot in &mut self.r {
            i = i.wrapping_add(1);
            let t = self.s[usize::from(i)];
            j = j.wrapping_add(t);
            self.s.swap(usize::from(i), usize::from(j));
            let idx = t.wrapping_add(self.s[usize::from(i)]);
            *slot = self.s[usize::from(idx)];
        }
        let mut hex = String::with_capacity(48);
        for &b in &self.r[..24] {
            use std::fmt::Write;
            let _ = write!(&mut hex, "{b:02x}");
        }
        hex
    }
}

#[derive(Clone)]
struct RngState {
    x: u32,
    y: u32,
}

impl RngState {
    fn reset(&mut self) {
        self.x = 0xad13_1d0b;
        self.y = 0x44f9_eac8;
    }

    #[inline]
    fn next_u32(&mut self) -> u32 {
        let mask = 1u32.wrapping_add(!(self.x & 1));
        self.x = (self.x >> 1) ^ (mask & 0xd000_0001);
        self.y = self.y.wrapping_mul(1_103_515_245).wrapping_add(12_345);
        self.x ^ self.y
    }
}

#[inline]
fn swizzle(mut input: u32, mut limit: u32) -> u32 {
    let mut out = 0u32;
    while limit != 0 {
        out = (out << 1) | (input & 1);
        input >>= 1;
        limit >>= 1;
    }
    out
}

#[inline]
fn roundup_allones(limit: u32) -> u32 {
    let mut m = 1u32;
    while m < limit {
        m = (m << 1) + 1;
    }
    m
}

fn est_square_root(x: i32) -> i32 {
    let mut y0 = x / 2;
    for _ in 0..10 {
        if y0 <= 0 {
            break;
        }
        let y1 = (y0 + x / y0) / 2;
        if y1 == y0 {
            break;
        }
        y0 = y1;
    }
    y0
}

fn numbername(mut n: u32, out: &mut String) {
    const ONES: [&str; 20] = [
        "zero",
        "one",
        "two",
        "three",
        "four",
        "five",
        "six",
        "seven",
        "eight",
        "nine",
        "ten",
        "eleven",
        "twelve",
        "thirteen",
        "fourteen",
        "fifteen",
        "sixteen",
        "seventeen",
        "eighteen",
        "nineteen",
    ];
    const TENS: [&str; 10] = [
        "", "ten", "twenty", "thirty", "forty", "fifty", "sixty", "seventy", "eighty", "ninety",
    ];
    let start_len = out.len();
    if n >= 1_000_000_000 {
        numbername(n / 1_000_000_000, out);
        out.push_str(" billion");
        n %= 1_000_000_000;
    }
    if n >= 1_000_000 {
        if out.len() > start_len {
            out.push(' ');
        }
        numbername(n / 1_000_000, out);
        out.push_str(" million");
        n %= 1_000_000;
    }
    if n >= 1_000 {
        if out.len() > start_len {
            out.push(' ');
        }
        numbername(n / 1_000, out);
        out.push_str(" thousand");
        n %= 1_000;
    }
    if n >= 100 {
        if out.len() > start_len {
            out.push(' ');
        }
        out.push_str(ONES[(n / 100) as usize]);
        out.push_str(" hundred");
        n %= 100;
    }
    if n >= 20 {
        if out.len() > start_len {
            out.push(' ');
        }
        out.push_str(TENS[(n / 10) as usize]);
        n %= 10;
    }
    if n > 0 {
        if out.len() > start_len {
            out.push(' ');
        }
        out.push_str(ONES[n as usize]);
    }
    if out.len() == start_len {
        out.push_str("zero");
    }
}

/// Formats `%<numbername(n) truncated by 1 char>%` matching C `speedtest1.c:883-886`.
fn like_pattern_for(n: u32, buf: &mut String) {
    buf.clear();
    buf.push('%');
    numbername(n, buf);
    // In C: `len = speedtest1_numbername(i, zNum+1, ...); zNum[len] = '%';`
    // overwriting the last character written at `zNum[1 + len - 1]`.
    buf.pop();
    buf.push('%');
}

struct TaskResult {
    id: u32,
    name: String,
    elapsed_ms: f64,
}

struct Runner {
    conn: Connection,
    rng: Arc<Mutex<RngState>>,
    verify: bool,
    hash: VerifyHash,
    n_res_byte: u64,
    results: Vec<TaskResult>,
    cur_id: u32,
    cur_name: String,
    cur_start: Instant,
    json_mode: bool,
}

impl Runner {
    fn new(db_path: Option<&Path>, verify: bool, json_mode: bool) -> Result<Self, String> {
        let conn = match db_path {
            Some(p) => Connection::open(p).map_err(|e| format!("open failed: {e}"))?,
            None => Connection::open_in_memory().map_err(|e| format!("open_in_memory failed: {e}"))?,
        };
        let rng = Arc::new(Mutex::new(RngState {
            x: 0xad13_1d0b,
            y: 0x44f9_eac8,
        }));
        let rng_cb = Arc::clone(&rng);
        conn.register_scalar_function(
            "random",
            0,
            FunctionFlags::default(),
            move |_args| {
                let v = rng_cb.lock().unwrap().next_u32();
                Ok(Value::Integer(i64::from(v)).into())
            },
        )
        .map_err(|e| format!("register random failed: {e}"))?;
        conn.execute_batch("PRAGMA threads=0;")
            .map_err(|e| format!("PRAGMA threads=0 failed: {e}"))?;
        Ok(Self {
            conn,
            rng,
            verify,
            hash: VerifyHash::new(),
            n_res_byte: 0,
            results: Vec::new(),
            cur_id: 0,
            cur_name: String::new(),
            cur_start: Instant::now(),
            json_mode,
        })
    }

    fn begin_test(&mut self, id: u32, name: String) {
        self.cur_id = id;
        self.cur_name = name;
        self.rng.lock().unwrap().reset();
        self.cur_start = Instant::now();
    }

    fn end_test(&mut self) {
        let elapsed_ms = self.cur_start.elapsed().as_secs_f64() * 1000.0;
        if !self.json_mode {
            let secs = elapsed_ms / 1000.0;
            let dots = 60usize.saturating_sub(self.cur_name.len());
            println!(
                "  {:3} - {}{} {:8.3}s",
                self.cur_id,
                self.cur_name,
                ".".repeat(dots),
                secs
            );
        }
        self.results.push(TaskResult {
            id: self.cur_id,
            name: std::mem::take(&mut self.cur_name),
            elapsed_ms,
        });
    }

    #[inline]
    fn next_rand(&self) -> u32 {
        self.rng.lock().unwrap().next_u32()
    }

    fn exec(&self, sql: &str) -> Result<(), String> {
        self.conn
            .execute_batch(sql)
            .map_err(|e| format!("exec `{sql}` failed: {e}"))
    }

    fn prepare(&self, sql: &str) -> Result<Statement, String> {
        self.conn
            .prepare_v2(sql)
            .map_err(|e| format!("prepare `{sql}` failed: {e}"))
    }

    fn run_stmt(&mut self, stmt: &mut Statement) -> Result<(), String> {
        loop {
            match stmt.step().map_err(|e| format!("step failed: {e}"))? {
                StepResult::Row(_) => {
                    let n = stmt.column_count();
                    if self.verify {
                        for i in 0..n {
                            let ty = stmt.column_type(i);
                            let type_code = match ty {
                                StorageClass::Integer => 1usize,
                                StorageClass::Float => 2usize,
                                StorageClass::Text => 3usize,
                                StorageClass::Blob => 4usize,
                                StorageClass::Null => 5usize,
                            };
                            const TYPE_CH: [u8; 6] = *b"-IFTBN";
                            let prefix = [b'\n', TYPE_CH[type_code]];
                            if self.n_res_byte != 0 {
                                self.hash.update(&prefix);
                            } else {
                                self.hash.update(&prefix[1..]);
                            }
                            match ty {
                                StorageClass::Float => {
                                    self.n_res_byte += 2;
                                }
                                StorageClass::Blob => {
                                    let bytes = stmt.column_blob(i);
                                    let slice = bytes.as_deref().unwrap_or(&[]);
                                    const HEX: &[u8; 16] = b"0123456789abcdef";
                                    let mut pair = [0u8; 2];
                                    for &b in slice {
                                        pair[0] = HEX[(b >> 4) as usize];
                                        pair[1] = HEX[(b & 0x0f) as usize];
                                        self.hash.update(&pair);
                                    }
                                    self.n_res_byte += (slice.len() as u64) * 2 + 2;
                                }
                                StorageClass::Null => {
                                    self.hash.update(b"nil");
                                    self.n_res_byte += 5;
                                }
                                StorageClass::Integer | StorageClass::Text => {
                                    let s = stmt.column_text(i).unwrap_or_default();
                                    let b = s.as_bytes();
                                    self.hash.update(b);
                                    self.n_res_byte += (b.len() as u64) + 2;
                                }
                            }
                        }
                    } else {
                        // Match C `speedtest1_run()` reading every output column text per row.
                        for i in 0..n {
                            let _ = stmt.column_text(i);
                        }
                    }
                }
                StepResult::Done => break,
            }
        }
        stmt.reset().map_err(|e| format!("reset failed: {e}"))?;
        Ok(())
    }

    fn run_testset_main(&mut self, sz_test: u32) -> Result<(), String> {
        let mut z_num = String::with_capacity(128);
        let sz = sz_test * 500;
        let maxb = roundup_allones(sz);

        // 100: INSERTs into table with no index
        self.begin_test(100, format!("{sz} INSERTs into table with no index"));
        self.exec("BEGIN")?;
        self.exec("CREATE TABLE z1(a INTEGER, b INTEGER, c TEXT);")?;
        {
            let mut stmt = self.prepare("INSERT INTO z1 VALUES(?1,?2,?3);")?;
            for i in 1..=sz {
                let x1 = swizzle(i, maxb);
                z_num.clear();
                numbername(x1, &mut z_num);
                stmt.bind_int64(1, i64::from(x1)).map_err(|e| e.to_string())?;
                stmt.bind_int(2, i as i32).map_err(|e| e.to_string())?;
                stmt.bind_text(3, &z_num).map_err(|e| e.to_string())?;
                self.run_stmt(&mut stmt)?;
            }
            stmt.finalize().map_err(|e| e.to_string())?;
        }
        self.exec("COMMIT")?;
        self.end_test();

        // 110: ordered INSERTs with one index/PK
        self.begin_test(110, format!("{sz} ordered INSERTS with one index/PK"));
        self.exec("BEGIN")?;
        self.exec("CREATE TABLE z2(a INTEGER UNIQUE, b INTEGER, c TEXT);")?;
        {
            let mut stmt = self.prepare("INSERT INTO z2 VALUES(?1,?2,?3);")?;
            for i in 1..=sz {
                let x1 = swizzle(i, maxb);
                z_num.clear();
                numbername(x1, &mut z_num);
                stmt.bind_int(1, i as i32).map_err(|e| e.to_string())?;
                stmt.bind_int64(2, i64::from(x1)).map_err(|e| e.to_string())?;
                stmt.bind_text(3, &z_num).map_err(|e| e.to_string())?;
                self.run_stmt(&mut stmt)?;
            }
            stmt.finalize().map_err(|e| e.to_string())?;
        }
        self.exec("COMMIT")?;
        self.end_test();

        // 120: unordered INSERTs with one index/PK
        self.begin_test(120, format!("{sz} unordered INSERTS with one index/PK"));
        self.exec("BEGIN")?;
        self.exec("CREATE TABLE t3(a INTEGER UNIQUE, b INTEGER, c TEXT);")?;
        {
            let mut stmt = self.prepare("INSERT INTO t3 VALUES(?1,?2,?3);")?;
            for i in 1..=sz {
                let x1 = swizzle(i, maxb);
                z_num.clear();
                numbername(x1, &mut z_num);
                stmt.bind_int(2, i as i32).map_err(|e| e.to_string())?;
                stmt.bind_int64(1, i64::from(x1)).map_err(|e| e.to_string())?;
                stmt.bind_text(3, &z_num).map_err(|e| e.to_string())?;
                self.run_stmt(&mut stmt)?;
            }
            stmt.finalize().map_err(|e| e.to_string())?;
        }
        self.exec("COMMIT")?;
        self.end_test();

        // 130: 25 SELECTS, numeric BETWEEN, unindexed
        self.begin_test(130, "25 SELECTS, numeric BETWEEN, unindexed".to_owned());
        self.exec("BEGIN")?;
        {
            let mut stmt = self.prepare(
                "SELECT count(*), avg(b), sum(length(c)), group_concat(c) FROM z1 WHERE b BETWEEN ?1 AND ?2;",
            )?;
            for _ in 1..=25 {
                let x1 = self.next_rand() % maxb;
                let x2 = self.next_rand() % 10 + sz / 5000 + x1;
                stmt.bind_int(1, x1 as i32).map_err(|e| e.to_string())?;
                stmt.bind_int(2, x2 as i32).map_err(|e| e.to_string())?;
                self.run_stmt(&mut stmt)?;
            }
            stmt.finalize().map_err(|e| e.to_string())?;
        }
        self.exec("COMMIT")?;
        self.end_test();

        // 140: 10 SELECTS, LIKE, unindexed
        self.begin_test(140, "10 SELECTS, LIKE, unindexed".to_owned());
        self.exec("BEGIN")?;
        {
            let mut stmt = self.prepare(
                "SELECT count(*), avg(b), sum(length(c)), group_concat(c) FROM z1 WHERE c LIKE ?1;",
            )?;
            for i in 1..=10u32 {
                let _ = self.next_rand() % maxb;
                like_pattern_for(i, &mut z_num);
                stmt.bind_text(1, &z_num).map_err(|e| e.to_string())?;
                self.run_stmt(&mut stmt)?;
            }
            stmt.finalize().map_err(|e| e.to_string())?;
        }
        self.exec("COMMIT")?;
        self.end_test();

        // 142: 10 SELECTS w/ORDER BY, unindexed
        self.begin_test(142, "10 SELECTS w/ORDER BY, unindexed".to_owned());
        self.exec("BEGIN")?;
        {
            let mut stmt = self.prepare("SELECT a, b, c FROM z1 WHERE c LIKE ?1 ORDER BY a;")?;
            for i in 1..=10u32 {
                let _ = self.next_rand() % maxb;
                like_pattern_for(i, &mut z_num);
                stmt.bind_text(1, &z_num).map_err(|e| e.to_string())?;
                self.run_stmt(&mut stmt)?;
            }
            stmt.finalize().map_err(|e| e.to_string())?;
        }
        self.exec("COMMIT")?;
        self.end_test();

        // 145: 10 SELECTS w/ORDER BY and LIMIT, unindexed
        self.begin_test(145, "10 SELECTS w/ORDER BY and LIMIT, unindexed".to_owned());
        self.exec("BEGIN")?;
        {
            let mut stmt =
                self.prepare("SELECT a, b, c FROM z1 WHERE c LIKE ?1 ORDER BY a LIMIT 10;")?;
            for i in 1..=10u32 {
                let _ = self.next_rand() % maxb;
                like_pattern_for(i, &mut z_num);
                stmt.bind_text(1, &z_num).map_err(|e| e.to_string())?;
                self.run_stmt(&mut stmt)?;
            }
            stmt.finalize().map_err(|e| e.to_string())?;
        }
        self.exec("COMMIT")?;
        self.end_test();

        // 150: CREATE INDEX five times
        self.begin_test(150, "CREATE INDEX five times".to_owned());
        self.exec(
            "BEGIN;\
             CREATE UNIQUE INDEX t1b ON z1(b);\
             CREATE INDEX t1c ON z1(c);\
             CREATE UNIQUE INDEX t2b ON z2(b);\
             CREATE INDEX t2c ON z2(c DESC);\
             CREATE INDEX t3bc ON t3(b,c);\
             COMMIT;",
        )?;
        self.end_test();

        // 160: sz/5 SELECTS, numeric BETWEEN, indexed
        let n_q = sz / 5;
        self.begin_test(160, format!("{n_q} SELECTS, numeric BETWEEN, indexed"));
        self.exec("BEGIN")?;
        {
            let mut stmt = self.prepare(
                "SELECT count(*), avg(b), sum(length(c)), group_concat(a) FROM z1 WHERE b BETWEEN ?1 AND ?2;",
            )?;
            for _ in 1..=n_q {
                let x1 = self.next_rand() % maxb;
                let x2 = self.next_rand() % 10 + sz / 5000 + x1;
                stmt.bind_int(1, x1 as i32).map_err(|e| e.to_string())?;
                stmt.bind_int(2, x2 as i32).map_err(|e| e.to_string())?;
                self.run_stmt(&mut stmt)?;
            }
            stmt.finalize().map_err(|e| e.to_string())?;
        }
        self.exec("COMMIT")?;
        self.end_test();

        // 161: sz/5 SELECTS, numeric BETWEEN, PK
        self.begin_test(161, format!("{n_q} SELECTS, numeric BETWEEN, PK"));
        self.exec("BEGIN")?;
        {
            let mut stmt = self.prepare(
                "SELECT count(*), avg(b), sum(length(c)), group_concat(a) FROM z2 WHERE a BETWEEN ?1 AND ?2;",
            )?;
            for _ in 1..=n_q {
                let x1 = self.next_rand() % maxb;
                let x2 = self.next_rand() % 10 + sz / 5000 + x1;
                stmt.bind_int(1, x1 as i32).map_err(|e| e.to_string())?;
                stmt.bind_int(2, x2 as i32).map_err(|e| e.to_string())?;
                self.run_stmt(&mut stmt)?;
            }
            stmt.finalize().map_err(|e| e.to_string())?;
        }
        self.exec("COMMIT")?;
        self.end_test();

        // 170: sz/5 SELECTS, text BETWEEN, indexed
        self.begin_test(170, format!("{n_q} SELECTS, text BETWEEN, indexed"));
        self.exec("BEGIN")?;
        {
            let mut stmt = self.prepare(
                "SELECT count(*), avg(b), sum(length(c)), group_concat(a) FROM z1 WHERE c BETWEEN ?1 AND (?1||'~');",
            )?;
            for i in 1..=n_q {
                let x1 = swizzle(i, maxb);
                z_num.clear();
                numbername(x1, &mut z_num);
                stmt.bind_text(1, &z_num).map_err(|e| e.to_string())?;
                self.run_stmt(&mut stmt)?;
            }
            stmt.finalize().map_err(|e| e.to_string())?;
        }
        self.exec("COMMIT")?;
        self.end_test();

        // 180: sz INSERTS with three indexes
        self.begin_test(180, format!("{sz} INSERTS with three indexes"));
        self.exec(
            "BEGIN;\
             CREATE TABLE t4(a INTEGER UNIQUE, b INTEGER, c TEXT);\
             CREATE INDEX t4b ON t4(b);\
             CREATE INDEX t4c ON t4(c);\
             INSERT INTO t4 SELECT * FROM z1;\
             COMMIT;",
        )?;
        self.end_test();

        // 190: DELETE and REFILL one table
        self.begin_test(190, "DELETE and REFILL one table".to_owned());
        self.exec("DELETE FROM z2; INSERT INTO z2 SELECT * FROM z1;")?;
        self.end_test();

        // 200: VACUUM
        self.begin_test(200, "VACUUM".to_owned());
        self.exec("VACUUM")?;
        self.end_test();

        // 210: ALTER TABLE ADD COLUMN, and query
        self.begin_test(210, "ALTER TABLE ADD COLUMN, and query".to_owned());
        self.exec("ALTER TABLE z2 ADD COLUMN d INT DEFAULT 123")?;
        self.exec("SELECT sum(d) FROM z2")?;
        self.end_test();

        // 230: sz/5 UPDATES, numeric BETWEEN, indexed
        self.begin_test(230, format!("{n_q} UPDATES, numeric BETWEEN, indexed"));
        self.exec("BEGIN")?;
        {
            let mut stmt = self.prepare("UPDATE z2 SET d=b*2 WHERE b BETWEEN ?1 AND ?2;")?;
            for _ in 1..=n_q {
                let x1 = self.next_rand() % maxb;
                let x2 = self.next_rand() % 10 + sz / 5000 + x1;
                stmt.bind_int(1, x1 as i32).map_err(|e| e.to_string())?;
                stmt.bind_int(2, x2 as i32).map_err(|e| e.to_string())?;
                self.run_stmt(&mut stmt)?;
            }
            stmt.finalize().map_err(|e| e.to_string())?;
        }
        self.exec("COMMIT")?;
        self.end_test();

        // 240: sz UPDATES of individual rows
        self.begin_test(240, format!("{sz} UPDATES of individual rows"));
        self.exec("BEGIN")?;
        {
            let mut stmt = self.prepare("UPDATE z2 SET d=b*3 WHERE a=?1;")?;
            for _ in 1..=sz {
                let x1 = self.next_rand() % sz + 1;
                stmt.bind_int(1, x1 as i32).map_err(|e| e.to_string())?;
                self.run_stmt(&mut stmt)?;
            }
            stmt.finalize().map_err(|e| e.to_string())?;
        }
        self.exec("COMMIT")?;
        self.end_test();

        // 250: One big UPDATE of the whole table
        self.begin_test(250, format!("One big UPDATE of the whole {sz}-row table"));
        self.exec("UPDATE z2 SET d=b*4")?;
        self.end_test();

        // 260: Query added column after filling
        self.begin_test(260, "Query added column after filling".to_owned());
        self.exec("SELECT sum(d) FROM z2")?;
        self.end_test();

        // 270: sz/5 DELETEs, numeric BETWEEN, indexed
        self.begin_test(270, format!("{n_q} DELETEs, numeric BETWEEN, indexed"));
        self.exec("BEGIN")?;
        {
            let mut stmt = self.prepare("DELETE FROM z2 WHERE b BETWEEN ?1 AND ?2;")?;
            for _ in 1..=n_q {
                let x1 = self.next_rand() % maxb + 1;
                let x2 = self.next_rand() % 10 + sz / 5000 + x1;
                stmt.bind_int(1, x1 as i32).map_err(|e| e.to_string())?;
                stmt.bind_int(2, x2 as i32).map_err(|e| e.to_string())?;
                self.run_stmt(&mut stmt)?;
            }
            stmt.finalize().map_err(|e| e.to_string())?;
        }
        self.exec("COMMIT")?;
        self.end_test();

        // 280: sz DELETEs of individual rows
        self.begin_test(280, format!("{sz} DELETEs of individual rows"));
        self.exec("BEGIN")?;
        {
            let mut stmt = self.prepare("DELETE FROM t3 WHERE a=?1;")?;
            for _ in 1..=sz {
                let x1 = self.next_rand() % sz + 1;
                stmt.bind_int(1, x1 as i32).map_err(|e| e.to_string())?;
                self.run_stmt(&mut stmt)?;
            }
            stmt.finalize().map_err(|e| e.to_string())?;
        }
        self.exec("COMMIT")?;
        self.end_test();

        // 290: Refill two tables using REPLACE
        self.begin_test(290, format!("Refill two {sz}-row tables using REPLACE"));
        self.exec(
            "REPLACE INTO z2(a,b,c) SELECT a,b,c FROM z1;\
             REPLACE INTO t3(a,b,c) SELECT a,b,c FROM z1;",
        )?;
        self.end_test();

        // 300: Refill a table using (b&1)==(a&1)
        self.begin_test(300, format!("Refill a {sz}-row table using (b&1)==(a&1)"));
        self.exec(
            "DELETE FROM z2;\
             INSERT INTO z2(a,b,c) SELECT a,b,c FROM z1 WHERE (b&1)==(a&1);\
             INSERT INTO z2(a,b,c) SELECT a,b,c FROM z1 WHERE (b&1)<>(a&1);",
        )?;
        self.end_test();

        // 310: sz/5 four-ways joins
        self.begin_test(310, format!("{n_q} four-ways joins"));
        self.exec("BEGIN")?;
        {
            let mut stmt = self.prepare(
                "SELECT z1.c FROM z1, z2, t3, t4 \
                 WHERE t4.a BETWEEN ?1 AND ?2 \
                   AND t3.a=t4.b \
                   AND z2.a=t3.b \
                   AND z1.c=z2.c;",
            )?;
            for _ in 1..=n_q {
                let x1 = self.next_rand() % sz + 1;
                let x2 = self.next_rand() % 10 + x1 + 4;
                stmt.bind_int(1, x1 as i32).map_err(|e| e.to_string())?;
                stmt.bind_int(2, x2 as i32).map_err(|e| e.to_string())?;
                self.run_stmt(&mut stmt)?;
            }
            stmt.finalize().map_err(|e| e.to_string())?;
        }
        self.exec("COMMIT")?;
        self.end_test();

        // 320: subquery in result set
        self.begin_test(320, "subquery in result set".to_owned());
        {
            let mut stmt = self.prepare(
                "SELECT sum(a), max(c), \
                        avg((SELECT a FROM z2 WHERE 5+z2.b=z1.b) AND rowid<?1), max(c) \
                 FROM z1 WHERE rowid<?1;",
            )?;
            stmt.bind_int(1, est_square_root(sz_test as i32) * 50)
                .map_err(|e| e.to_string())?;
            self.run_stmt(&mut stmt)?;
            stmt.finalize().map_err(|e| e.to_string())?;
        }
        self.end_test();

        // 400 & 410: REPLACE and SELECTS on an IPK
        let sz_pk = sz_test * 700;
        let maxb_pk = roundup_allones(sz_pk / 3);
        self.begin_test(400, format!("{sz_pk} REPLACE ops on an IPK"));
        self.exec("BEGIN")?;
        self.exec("CREATE TABLE t5(a INTEGER PRIMARY KEY, b);")?;
        {
            let mut stmt = self.prepare("REPLACE INTO t5 VALUES(?1,?2);")?;
            for i in 1..=sz_pk {
                let x1 = swizzle(i, maxb_pk);
                z_num.clear();
                numbername(i, &mut z_num);
                stmt.bind_int64(1, i64::from(x1)).map_err(|e| e.to_string())?;
                stmt.bind_text(2, &z_num).map_err(|e| e.to_string())?;
                self.run_stmt(&mut stmt)?;
            }
            stmt.finalize().map_err(|e| e.to_string())?;
        }
        self.exec("COMMIT")?;
        self.end_test();

        self.begin_test(410, format!("{sz_pk} SELECTS on an IPK"));
        {
            let mut stmt = self.prepare("SELECT b FROM t5 WHERE a=?1;")?;
            for i in 1..=sz_pk {
                let x1 = swizzle(i, maxb_pk);
                stmt.bind_int64(1, i64::from(x1)).map_err(|e| e.to_string())?;
                self.run_stmt(&mut stmt)?;
            }
            stmt.finalize().map_err(|e| e.to_string())?;
        }
        self.end_test();

        // 500 & 510: REPLACE and SELECTS on a TEXT PK WITHOUT ROWID
        self.begin_test(500, format!("{sz_pk} REPLACE on TEXT PK"));
        self.exec("BEGIN")?;
        self.exec("CREATE TABLE t6(a TEXT PRIMARY KEY, b) WITHOUT ROWID;")?;
        {
            let mut stmt = self.prepare("REPLACE INTO t6 VALUES(?1,?2);")?;
            for i in 1..=sz_pk {
                let x1 = swizzle(i, maxb_pk);
                z_num.clear();
                numbername(x1, &mut z_num);
                stmt.bind_int(2, i as i32).map_err(|e| e.to_string())?;
                stmt.bind_text(1, &z_num).map_err(|e| e.to_string())?;
                self.run_stmt(&mut stmt)?;
            }
            stmt.finalize().map_err(|e| e.to_string())?;
        }
        self.exec("COMMIT")?;
        self.end_test();

        self.begin_test(510, format!("{sz_pk} SELECTS on a TEXT PK"));
        {
            let mut stmt = self.prepare("SELECT b FROM t6 WHERE a=?1;")?;
            for i in 1..=sz_pk {
                let x1 = swizzle(i, maxb_pk);
                z_num.clear();
                numbername(x1, &mut z_num);
                stmt.bind_text(1, &z_num).map_err(|e| e.to_string())?;
                self.run_stmt(&mut stmt)?;
            }
            stmt.finalize().map_err(|e| e.to_string())?;
        }
        self.end_test();

        // 520: SELECT DISTINCT
        self.begin_test(520, format!("{sz_pk} SELECT DISTINCT"));
        self.exec("SELECT DISTINCT b FROM t5; SELECT DISTINCT b FROM t6;")?;
        self.end_test();

        // 980: PRAGMA integrity_check
        self.begin_test(980, "PRAGMA integrity_check".to_owned());
        self.exec("PRAGMA integrity_check")?;
        self.end_test();

        // 990: ANALYZE
        self.begin_test(990, "ANALYZE".to_owned());
        self.exec("ANALYZE")?;
        self.end_test();

        Ok(())
    }
}

fn remove_db_family(p: &Path) {
    let _ = fs::remove_file(p);
    for suf in ["-journal", "-wal", "-shm"] {
        let mut s = p.as_os_str().to_os_string();
        s.push(suf);
        let _ = fs::remove_file(PathBuf::from(s));
    }
}

fn escape_json(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            _ => out.push(c),
        }
    }
    out
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let mut size: u32 = 100;
    let mut verify = false;
    let mut json_mode = false;
    let mut db_path: Option<PathBuf> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--size" if i + 1 < args.len() => {
                i += 1;
                size = args[i].parse().unwrap_or(100);
            }
            "--verify" => verify = true,
            "--json" => json_mode = true,
            "--memdb" => db_path = None,
            arg if !arg.starts_with('-') => db_path = Some(PathBuf::from(arg)),
            other => {
                eprintln!("Unknown argument: {other}");
                return ExitCode::from(2);
            }
        }
        i += 1;
    }

    if let Some(ref p) = db_path {
        remove_db_family(p);
    }

    let mut runner = match Runner::new(db_path.as_deref(), verify, json_mode) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("speedtest1 init error: {e}");
            return ExitCode::from(1);
        }
    };

    if let Err(e) = runner.run_testset_main(size) {
        eprintln!("speedtest1 error: {e}");
        return ExitCode::from(1);
    }

    let total_ms: f64 = runner.results.iter().map(|r| r.elapsed_ms).sum();
    let verify_hash = if verify {
        Some((runner.n_res_byte, runner.hash.finalize()))
    } else {
        None
    };

    if json_mode {
        println!("{{");
        println!("  \"engine\": \"sqliters-rust-release\",");
        println!("  \"size\": {size},");
        println!("  \"total_ms\": {total_ms:.3},");
        if let Some((n_bytes, ref hex)) = verify_hash {
            println!("  \"verify_bytes\": {n_bytes},");
            println!("  \"verify_hash\": \"{hex}\",");
        }
        println!("  \"tests\": [");
        for (idx, r) in runner.results.iter().enumerate() {
            let comma = if idx + 1 < runner.results.len() { "," } else { "" };
            println!(
                "    {{\"id\": {}, \"name\": \"{}\", \"elapsed_ms\": {:.3}}}{comma}",
                r.id,
                escape_json(&r.name),
                r.elapsed_ms
            );
        }
        println!("  ]");
        println!("}}");
    } else {
        println!(
            "       TOTAL{} {:8.3}s",
            ".".repeat(55),
            total_ms / 1000.0
        );
        if let Some((n_bytes, hex)) = verify_hash {
            println!("Verification Hash: {n_bytes} {hex}");
        }
    }

    ExitCode::SUCCESS
}
