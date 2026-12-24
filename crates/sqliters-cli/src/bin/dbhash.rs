//! `dbhash`: compute a SHA-1 hash on the content of an SQLite database.
//! Port of `sqlite/tool/dbhash.c`.
#![forbid(unsafe_code)]

use std::env;
use std::io::{self, Write};
use std::process;

use sqliters::types::format_sqlite_real;
use sqliters::{Connection, OpenFlags, StepResult, Value};

const DEBUG_FULLTRACE: u32 = 0x0000_0001;

/// Context for the SHA-1 hash (`SHA1Context` in `dbhash.c:29-34`).
struct Sha1Context {
    state: [u32; 5],
    count: [u32; 2],
    buffer: [u8; 64],
}

impl Sha1Context {
    fn new() -> Self {
        let mut cx = Self {
            state: [0; 5],
            count: [0; 2],
            buffer: [0; 64],
        };
        cx.init();
        cx
    }

    /// `hash_init` (`dbhash.c:139-147`).
    fn init(&mut self) {
        self.state[0] = 0x6745_2301;
        self.state[1] = 0xEFCD_AB89;
        self.state[2] = 0x98BA_DCFE;
        self.state[3] = 0x1032_5476;
        self.state[4] = 0xC3D2_E1F0;
        self.count = [0, 0];
    }

    /// `SHA1Transform` (`dbhash.c:96-135`).
    fn transform(state: &mut [u32; 5], buffer: &[u8; 64]) {
        let mut block = [0u32; 16];
        for (i, chunk) in buffer.as_chunks::<4>().0.iter().enumerate() {
            block[i] = u32::from_be_bytes(*chunk);
        }

        let mut a = state[0];
        let mut b = state[1];
        let mut c = state[2];
        let mut d = state[3];
        let mut e = state[4];

        for i in 0..80 {
            let w = if i < 16 {
                block[i]
            } else {
                let v = (block[(i + 13) & 15]
                    ^ block[(i + 8) & 15]
                    ^ block[(i + 2) & 15]
                    ^ block[i & 15])
                    .rotate_left(1);
                block[i & 15] = v;
                v
            };
            let (f, k) = match i {
                0..=19 => (((b & (c ^ d)) ^ d), 0x5A82_7999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1u32),
                40..=59 => (((b | c) & d) | (b & c), 0x8F1B_BCDC_u32),
                _ => (b ^ c ^ d, 0xCA62_C1D6_u32),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(w);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }

        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
        state[4] = state[4].wrapping_add(e);
    }

    /// `hash_step` (`dbhash.c:150-169`).
    fn step(&mut self, data: &[u8]) {
        let mut offset = 0usize;
        while offset < data.len() {
            // Process in chunks fitting u32 bit-length arithmetic identically to C.
            let chunk_len = (data.len() - offset).min(0x1000_0000);
            let chunk = &data[offset..offset + chunk_len];
            let len = chunk.len() as u32;
            let j = self.count[0];
            let new_c0 = j.wrapping_add(len << 3);
            self.count[0] = new_c0;
            if new_c0 < j {
                self.count[1] = self.count[1].wrapping_add((len >> 29) + 1);
            }
            let mut j_idx = ((j >> 3) & 63) as usize;
            let mut i = 0usize;
            if j_idx + chunk.len() > 63 {
                i = 64 - j_idx;
                self.buffer[j_idx..64].copy_from_slice(&chunk[..i]);
                Self::transform(&mut self.state, &self.buffer);
                while i + 63 < chunk.len() {
                    let block: &[u8; 64] = chunk[i..i + 64].try_into().unwrap();
                    Self::transform(&mut self.state, block);
                    i += 64;
                }
                j_idx = 0;
            }
            let rem = chunk.len() - i;
            self.buffer[j_idx..j_idx + rem].copy_from_slice(&chunk[i..]);
            offset += chunk_len;
        }
    }

    /// `hash_finish` (`dbhash.c:173-194`).
    fn finish_hex(&mut self) -> String {
        let mut finalcount = [0u8; 8];
        for (i, byte) in finalcount.iter_mut().enumerate() {
            let word = self.count[usize::from(i < 4)];
            *byte = ((word >> ((3 - (i & 3)) * 8)) & 0xff) as u8;
        }
        self.step(&[0x80]);
        while (self.count[0] & 504) != 448 {
            self.step(&[0x00]);
        }
        self.step(&finalcount);

        const ENCODE: &[u8; 16] = b"0123456789abcdef";
        let mut out = String::with_capacity(40);
        for i in 0..20 {
            let b = ((self.state[i >> 2] >> ((3 - (i & 3)) * 8)) & 0xff) as u8;
            out.push(ENCODE[(b >> 4) as usize] as char);
            out.push(ENCODE[(b & 0x0f) as usize] as char);
        }
        out
    }
}

struct GlobalVars {
    argv0: String,
    f_debug: u32,
    cx: Sha1Context,
}

impl GlobalVars {
    /// `cmdlineError` (`dbhash.c:200-209`).
    fn cmdline_error(&self, msg: &str) -> ! {
        eprintln!("{}: {}", self.argv0, msg);
        eprintln!("\"{} --help\" for more help", self.argv0);
        process::exit(1);
    }

    /// `runtimeError` (`dbhash.c:215-223`).
    fn runtime_error(&self, msg: &str) -> ! {
        eprintln!("{}: {}", self.argv0, msg);
        process::exit(1);
    }

    /// `showHelp` (`dbhash.c:383-396`).
    fn show_help(&self) {
        println!("Usage: {} [options] FILE ...", self.argv0);
        print!(
            "Compute a SHA1 hash on the content of database FILE.  System tables such as\n\
             sqlite_stat1, sqlite_stat4, and sqlite_sequence are omitted from the hash.\n\
             Options:\n\
             \x20  --debug N           Set debugging flags to N (experts only)\n\
             \x20  --like PATTERN      Only hash tables whose name is LIKE the pattern\n\
             \x20  --schema-only       Only hash the schema - omit table content\n\
             \x20  --without-schema    Only hash table content - omit the schema\n"
        );
    }

    /// `hash_one_query` (`dbhash.c:262-336`).
    fn hash_one_query(&mut self, db: &Connection, sql: &str) {
        let mut stmt = match db.prepare(sql) {
            Ok(s) => s,
            Err(err) => {
                self.runtime_error(&format!("SQL statement error: {}\n\"{}\"", err.message, sql));
            }
        };
        let n_col = stmt.column_count();
        loop {
            match stmt.step() {
                Ok(StepResult::Row(row)) => {
                    for i in 0..n_col {
                        match row.get(i).unwrap_or(&Value::Null) {
                            Value::Null => {
                                self.cx.step(b"0");
                                if self.f_debug & DEBUG_FULLTRACE != 0 {
                                    eprintln!("NULL");
                                }
                            }
                            Value::Integer(v) => {
                                let x = (*v as u64).to_be_bytes();
                                self.cx.step(b"1");
                                self.cx.step(&x);
                                if self.f_debug & DEBUG_FULLTRACE != 0 {
                                    eprintln!("INT {v}");
                                }
                            }
                            Value::Real(r) => {
                                let x = r.to_bits().to_be_bytes();
                                self.cx.step(b"2");
                                self.cx.step(&x);
                                if self.f_debug & DEBUG_FULLTRACE != 0 {
                                    eprintln!("FLOAT {}", format_sqlite_real(*r));
                                }
                            }
                            Value::Text(s) => {
                                self.cx.step(b"3");
                                self.cx.step(s.as_bytes());
                                if self.f_debug & DEBUG_FULLTRACE != 0 {
                                    eprintln!("TEXT '{s}'");
                                }
                            }
                            Value::RawText(bytes) => {
                                self.cx.step(b"3");
                                self.cx.step(bytes);
                                if self.f_debug & DEBUG_FULLTRACE != 0 {
                                    let _ = write!(io::stderr(), "TEXT '");
                                    let _ = io::stderr().write_all(bytes);
                                    let _ = writeln!(io::stderr(), "'");
                                }
                            }
                            Value::Blob(bytes) => {
                                self.cx.step(b"4");
                                self.cx.step(bytes);
                                if self.f_debug & DEBUG_FULLTRACE != 0 {
                                    eprintln!("BLOB ({} bytes)", bytes.len());
                                }
                            }
                        }
                    }
                }
                Ok(StepResult::Done) => break,
                Err(_) => break,
            }
        }
    }
}

/// `%q` escaping for SQL single-quoted string literals (`'` -> `''`).
fn escape_single_quotes(s: &str) -> String {
    s.replace('\'', "''")
}

/// `%w` escaping for SQL double-quoted identifiers (`"` -> `""`).
fn escape_double_quotes(s: &str) -> String {
    s.replace('"', "\"\"")
}

/// C `strtol(s, 0, 0)` cast to `unsigned int` (`dbhash.c:415`).
fn parse_c_uint_base0(s: &str) -> u32 {
    let s = s.trim_start();
    let (neg, rest) = if let Some(r) = s.strip_prefix('-') {
        (true, r)
    } else if let Some(r) = s.strip_prefix('+') {
        (false, r)
    } else {
        (false, s)
    };
    let (radix, digits) = if let Some(r) = rest.strip_prefix("0x").or_else(|| rest.strip_prefix("0X")) {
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
        val = val.saturating_mul(i64::from(radix)).saturating_add(i64::from(d));
    }
    if neg {
        val.wrapping_neg() as u32
    } else {
        val as u32
    }
}

fn main() {
    let args: Vec<String> = env::args().collect();
    let mut g = GlobalVars {
        argv0: args.first().cloned().unwrap_or_else(|| "dbhash".to_string()),
        f_debug: 0,
        cx: Sha1Context::new(),
    };

    let mut z_like: Option<String> = None;
    let mut omit_schema = false;
    let mut omit_content = false;
    let mut files: Vec<String> = Vec::new();

    let mut i = 1usize;
    while i < args.len() {
        let arg = &args[i];
        if let Some(rest) = arg.strip_prefix('-') {
            let opt = rest.strip_prefix('-').unwrap_or(rest);
            if opt == "debug" {
                if i == args.len() - 1 {
                    g.cmdline_error(&format!("missing argument to {arg}"));
                }
                i += 1;
                g.f_debug = parse_c_uint_base0(&args[i]);
            } else if opt == "help" {
                g.show_help();
                return;
            } else if opt == "like" {
                if i == args.len() - 1 {
                    g.cmdline_error(&format!("missing argument to {arg}"));
                }
                if z_like.is_some() {
                    g.cmdline_error("only one --like allowed");
                }
                i += 1;
                z_like = Some(args[i].clone());
            } else if opt == "schema-only" {
                omit_content = true;
            } else if opt == "without-schema" {
                omit_schema = true;
            } else {
                g.cmdline_error(&format!("unknown option: {arg}"));
            }
        } else {
            files.push(arg.clone());
        }
        i += 1;
    }

    if files.is_empty() {
        g.cmdline_error("no input files specified - nothing to do");
    }
    if omit_schema && omit_content {
        g.cmdline_error("only one of --without-schema and --omit-schema allowed");
    }
    let like_pattern = z_like.unwrap_or_else(|| "%".to_string());
    let like_escaped = escape_single_quotes(&like_pattern);

    // dbhash.c:448-451: SQLITE_OPEN_READWRITE | SQLITE_OPEN_URI (no CREATE)
    let open_flags = OpenFlags::READWRITE | OpenFlags::URI;
    for z_db in &files {
        let db = match Connection::open_with_flags(z_db, open_flags) {
            Ok(conn) => conn,
            Err(_) => {
                eprintln!("cannot open database file '{z_db}'");
                continue;
            }
        };
        if db.execute("SELECT * FROM sqlite_schema").is_err() {
            drop(db);
            eprintln!("'{z_db}' is not a valid SQLite database");
            continue;
        }

        // Start the hash (`dbhash.c:465`).
        g.cx.init();

        // Hash table content (`dbhash.c:468-485`).
        if !omit_content {
            let table_sql = format!(
                "SELECT name FROM sqlite_schema\n\
                 \x20WHERE type='table' AND sql NOT LIKE 'CREATE VIRTUAL%'\n\
                 \x20  AND name NOT LIKE 'sqlite_%'\n\
                 \x20  AND name LIKE '{like_escaped}'\n\
                 \x20ORDER BY name COLLATE nocase;\n"
            );
            let mut stmt = match db.prepare(&table_sql) {
                Ok(s) => s,
                Err(err) => {
                    g.runtime_error(&format!(
                        "SQL statement error: {}\n\"{}\"",
                        err.message, table_sql
                    ));
                }
            };
            let mut table_names = Vec::new();
            while let Ok(StepResult::Row(row)) = stmt.step() {
                if let Some(name) = row.get_str(0) {
                    table_names.push(name.to_string());
                }
            }
            drop(stmt);
            for name in &table_names {
                let q = format!("SELECT * FROM \"{}\"", escape_double_quotes(name));
                g.hash_one_query(&db, &q);
            }
        }

        // Hash the database schema (`dbhash.c:488-495`).
        if !omit_schema {
            let schema_sql = format!(
                "SELECT type, name, tbl_name, sql FROM sqlite_schema\n\
                 \x20WHERE tbl_name LIKE '{like_escaped}'\n\
                 \x20ORDER BY name COLLATE nocase;\n"
            );
            g.hash_one_query(&db, &schema_sql);
        }

        // Finish and output the hash (`dbhash.c:498-499`).
        let hex = g.cx.finish_hex();
        println!("{hex} {z_db}");
        drop(db);
    }
}
