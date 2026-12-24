//! `sqlite3_analyzer`: disk-space utilization analyzer for SQLite databases.
//! Port of `sqlite/tool/spaceanal.tcl`.
#![forbid(unsafe_code)]
#![allow(
    clippy::too_many_lines,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]

use std::env;
use std::fs::{self, File};
use std::io::{self, BufRead, BufWriter, Write};
use std::path::Path;
use std::process;

use sqliters::{Connection, FunctionFlags, OpenFlags, RuntimeValue, StepResult, Value};

const TABLEDEF: &str = "CREATE TABLE space_used(\n\
\x20  name clob,        -- Name of a table or index in the database file\n\
\x20  tblname clob,     -- Name of associated table\n\
\x20  is_index boolean, -- TRUE if it is an index, false for a table\n\
\x20  is_without_rowid boolean, -- TRUE if WITHOUT ROWID table  \n\
\x20  nentry int,       -- Number of entries in the BTree\n\
\x20  leaf_entries int, -- Number of leaf entries\n\
\x20  depth int,        -- Depth of the b-tree\n\
\x20  payload int,      -- Total amount of data stored in this table or index\n\
\x20  ovfl_payload int, -- Total amount of data stored on overflow pages\n\
\x20  ovfl_cnt int,     -- Number of entries that use overflow\n\
\x20  mx_payload int,   -- Maximum payload size\n\
\x20  int_pages int,    -- Number of interior pages used\n\
\x20  leaf_pages int,   -- Number of leaf pages used\n\
\x20  ovfl_pages int,   -- Number of overflow pages used\n\
\x20  int_unused int,   -- Number of unused bytes on interior pages\n\
\x20  leaf_unused int,  -- Number of unused bytes on primary pages\n\
\x20  ovfl_unused int,  -- Number of unused bytes on overflow pages\n\
\x20  gap_cnt int,      -- Number of gaps in the page layout\n\
\x20  compressed_size int  -- Total bytes stored on disk\n\
);";

fn exe_stem() -> String {
    env::current_exe()
        .ok()
        .and_then(|p| p.file_stem().map(|s| s.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "sqlite3_analyzer".to_string())
}

/// `usage` (`spaceanal.tcl:54-73`).
fn usage() -> ! {
    let argv0 = exe_stem();
    eprintln!("Usage: {argv0} ?--pageinfo? ?--stats? database-filename");
    eprintln!(
        "\n\
         Analyze the SQLite3 database file specified by the \"database-filename\"\n\
         argument and output a report detailing size and storage efficiency\n\
         information for the database and its constituent tables and indexes.\n\
         \n\
         Options:\n\
         \n\
         \x20  --pageinfo   Show how each page of the database-file is used\n\
         \n\
         \x20  --stats      Output SQL text that creates a new database containing\n\
         \x20               statistics about the database that was analyzed\n\
         \n\
         \x20  --tclsh      Run the built-in TCL interpreter interactively (for debugging)\n\
         \n\
         \x20  --version    Show the version number of SQLite\n"
    );
    process::exit(1);
}

fn quote_sql_str(s: &str) -> String {
    s.replace('\'', "''")
}

fn val_to_str(v: Option<&Value>) -> String {
    match v {
        Some(Value::Null) | None => String::new(),
        Some(v) => v.to_text_lossy(),
    }
}

fn query_one_i64(db: &Connection, sql: &str) -> Result<i64, sqliters::SqliteError> {
    let mut stmt = db.prepare(sql)?;
    if let StepResult::Row(row) = stmt.step()? {
        Ok(match row.get(0) {
            Some(Value::Integer(i)) => *i,
            Some(Value::Real(r)) => *r as i64,
            Some(Value::Text(s)) => s.trim().parse::<i64>().unwrap_or(0),
            _ => 0,
        })
    } else {
        Ok(0)
    }
}

fn query_one_str(db: &Connection, sql: &str) -> Result<String, sqliters::SqliteError> {
    let mut stmt = db.prepare(sql)?;
    if let StepResult::Row(row) = stmt.step()? {
        Ok(val_to_str(row.get(0)))
    } else {
        Ok(String::new())
    }
}

/// `is_without_rowid` (`spaceanal.tcl:13-25`).
fn is_without_rowid(db: &Connection, tname: &str) -> Result<bool, sqliters::SqliteError> {
    let t = quote_sql_str(tname);
    let mut stmt = db.prepare(&format!("PRAGMA index_list = '{t}'"))?;
    let mut pk_names = Vec::new();
    while let StepResult::Row(row) = stmt.step()? {
        if row.get_str(3) == Some("pk") {
            pk_names.push(val_to_str(row.get(1)));
        }
    }
    drop(stmt);
    for n in pk_names {
        let mut cstmt = db.prepare("SELECT count(*) FROM sqlite_schema WHERE name=?1")?;
        cstmt.bind(1, Value::Text(n))?;
        if let StepResult::Row(row) = cstmt.step()?
            && row.get_i64(0).unwrap_or(0) == 0
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// `titleline` (`spaceanal.tcl:371-380`).
fn titleline(out: &mut dyn Write, title: &str) -> io::Result<()> {
    let title = title.replace("*/", "+/");
    if title.is_empty() {
        writeln!(out, "{}", "*".repeat(79))
    } else {
        let len = title.chars().count();
        let n_stars = 79usize.saturating_sub(len + 5);
        writeln!(out, "*** {title} {}", "*".repeat(n_stars))
    }
}

/// `statline` (`spaceanal.tcl:384-393`).
fn statline(out: &mut dyn Write, title: &str, value: &str, extra: &str) -> io::Result<()> {
    let title = title.replace("*/", "+/");
    let tlen = title.chars().count();
    let dots = ".".repeat(50usize.saturating_sub(tlen));
    let vlen = value.chars().count();
    let sp2 = " ".repeat(10usize.saturating_sub(vlen));
    if extra.is_empty() {
        writeln!(out, "{title}{dots} {value}{sp2}")
    } else {
        writeln!(out, "{title}{dots} {value}{sp2} {extra}")
    }
}

/// `percent` (`spaceanal.tcl:396-406`).
fn percent(num: f64, denom: f64) -> String {
    if denom == 0.0 {
        return String::new();
    }
    let v = num * 100.0 / denom;
    // Matches `format {%5.1f%% %s} $v {}` (includes trailing space from `%s` with empty `$of`).
    if v == 100.0 || v < 0.001 || (v > 1.0 && v < 99.0) {
        format!("{v:5.1}% ")
    } else if v < 0.1 || v > 99.9 {
        format!("{v:7.3}% ")
    } else {
        format!("{v:6.2}% ")
    }
}

/// `divide` (`spaceanal.tcl:408-411`).
fn divide(num: i64, denom: i64) -> String {
    if denom == 0 {
        "0.0".to_string()
    } else {
        format!("{:.2}", (num as f64) / (denom as f64))
    }
}

/// `autovacuum_overhead` (`spaceanal.tcl:545-564`).
fn autovacuum_overhead(db: &Connection, file_pages: i64, page_size: i64) -> Result<i64, sqliters::SqliteError> {
    let autovacuum = query_one_i64(db, "PRAGMA auto_vacuum")?;
    if autovacuum == 0 || file_pages == 1 {
        return Ok(0);
    }
    let ptrs_per_page = (page_size / 5) as f64;
    Ok((((file_pages as f64) - 1.0) / (ptrs_per_page + 1.0)).ceil() as i64)
}

/// `subreport` (`spaceanal.tcl:416-537`).
#[allow(clippy::too_many_arguments)]
fn subreport(
    out: &mut dyn Write,
    mem: &Connection,
    title: &str,
    where_clause: &str,
    show_frag: bool,
    page_size: i64,
    file_pgcnt: i64,
    compress_overhead: i64,
) -> Result<(), Box<dyn std::error::Error>> {
    let sql = format!(
        "SELECT\n\
         \x20 int(sum(CASE WHEN (is_without_rowid OR is_index) THEN nentry ELSE leaf_entries END)),\n\
         \x20 int(sum(payload)),\n\
         \x20 int(sum(ovfl_payload)),\n\
         \x20 max(mx_payload),\n\
         \x20 int(sum(ovfl_cnt)),\n\
         \x20 int(sum(leaf_pages)),\n\
         \x20 int(sum(int_pages)),\n\
         \x20 int(sum(ovfl_pages)),\n\
         \x20 int(sum(leaf_unused)),\n\
         \x20 int(sum(int_unused)),\n\
         \x20 int(sum(ovfl_unused)),\n\
         \x20 int(sum(gap_cnt)),\n\
         \x20 int(sum(compressed_size)),\n\
         \x20 int(max(depth)),\n\
         \x20 count(*)\n\
         FROM space_used WHERE {where_clause}"
    );
    let mut stmt = mem.prepare(&sql)?;
    let row = match stmt.step()? {
        StepResult::Row(r) => r,
        StepResult::Done => return Ok(()),
    };
    let nentry = row.get_i64(0).unwrap_or(0);
    let payload = row.get_i64(1).unwrap_or(0);
    let _ovfl_payload = row.get_i64(2).unwrap_or(0);
    let mx_payload_str = val_to_str(row.get(3));
    let ovfl_cnt = row.get_i64(4).unwrap_or(0);
    let leaf_pages = row.get_i64(5).unwrap_or(0);
    let int_pages = row.get_i64(6).unwrap_or(0);
    let ovfl_pages = row.get_i64(7).unwrap_or(0);
    let leaf_unused = row.get_i64(8).unwrap_or(0);
    let int_unused = row.get_i64(9).unwrap_or(0);
    let ovfl_unused = row.get_i64(10).unwrap_or(0);
    let gap_cnt = row.get_i64(11).unwrap_or(0);
    let mut compressed_size = row.get_i64(12).unwrap_or(0);
    let depth = row.get_i64(13).unwrap_or(0);
    let cnt = row.get_i64(14).unwrap_or(0);
    drop(stmt);

    writeln!(out)?;
    titleline(out, title)?;
    writeln!(out)?;

    let total_pages = leaf_pages + int_pages + ovfl_pages;
    let total_pages_percent = percent(total_pages as f64, file_pgcnt as f64);
    let storage = total_pages * page_size;
    let payload_percent = percent(payload as f64, storage as f64);
    let total_unused = ovfl_unused + int_unused + leaf_unused;
    let avg_payload = divide(payload, nentry);
    let avg_unused = divide(total_unused, nentry);
    let total_meta = (storage - payload - total_unused) + 4 * (ovfl_pages - ovfl_cnt);
    let meta_percent = percent(total_meta as f64, storage as f64);
    let avg_meta = divide(total_meta, nentry);

    let avg_fanout = if int_pages > 0 {
        let n_tab = query_one_i64(
            mem,
            &format!(
                "SELECT count(*) FROM (SELECT DISTINCT tblname FROM space_used WHERE {where_clause} AND is_index=0)"
            ),
        )?;
        let fanout_val = query_one_i64(
            mem,
            &format!(
                "SELECT (sum(leaf_pages+int_pages)-{n_tab})/sum(int_pages) FROM space_used WHERE {where_clause}"
            ),
        )?;
        Some(format!("{:.2}", fanout_val as f64))
    } else {
        None
    };
    let ovfl_cnt_percent = percent(ovfl_cnt as f64, nentry as f64);

    statline(out, "Percentage of total database", &total_pages_percent, "")?;
    statline(out, "Number of entries", &nentry.to_string(), "")?;
    statline(out, "Bytes of storage consumed", &storage.to_string(), "")?;
    if compressed_size != storage {
        compressed_size += compress_overhead * total_pages;
        let pct = format!("{:5.1}%", (compressed_size as f64) * 100.0 / (storage as f64));
        statline(
            out,
            "Bytes used after compression",
            &compressed_size.to_string(),
            &pct,
        )?;
    }
    statline(out, "Bytes of payload", &payload.to_string(), &payload_percent)?;
    statline(out, "Bytes of metadata", &total_meta.to_string(), &meta_percent)?;
    if cnt == 1 {
        statline(out, "B-tree depth", &depth.to_string(), "")?;
    }
    statline(out, "Average payload per entry", &avg_payload, "")?;
    statline(out, "Average unused bytes per entry", &avg_unused, "")?;
    statline(out, "Average metadata per entry", &avg_meta, "")?;
    if let Some(ref af) = avg_fanout {
        statline(out, "Average fanout", af, "")?;
    }
    if show_frag && total_pages > 1 {
        let frag = percent(gap_cnt as f64, (total_pages - 1) as f64);
        statline(out, "Non-sequential pages", &gap_cnt.to_string(), &frag)?;
    }
    statline(out, "Maximum payload per entry", &mx_payload_str, "")?;
    statline(
        out,
        "Entries that use overflow",
        &ovfl_cnt.to_string(),
        &ovfl_cnt_percent,
    )?;
    if int_pages > 0 {
        statline(out, "Index pages used", &int_pages.to_string(), "")?;
    }
    statline(out, "Primary pages used", &leaf_pages.to_string(), "")?;
    statline(out, "Overflow pages used", &ovfl_pages.to_string(), "")?;
    statline(out, "Total pages used", &total_pages.to_string(), "")?;
    if int_unused > 0 {
        let pct = percent(int_unused as f64, (int_pages * page_size) as f64);
        statline(out, "Unused bytes on index pages", &int_unused.to_string(), &pct)?;
    }
    statline(
        out,
        "Unused bytes on primary pages",
        &leaf_unused.to_string(),
        &percent(leaf_unused as f64, (leaf_pages * page_size) as f64),
    )?;
    statline(
        out,
        "Unused bytes on overflow pages",
        &ovfl_unused.to_string(),
        &percent(ovfl_unused as f64, (ovfl_pages * page_size) as f64),
    )?;
    statline(
        out,
        "Unused bytes on all pages",
        &total_unused.to_string(),
        &percent(total_unused as f64, storage as f64),
    )?;
    Ok(())
}

/// Checks whether a filename suffix is `[0-3][0-9][0-9]` (`spaceanal.tcl:133-146`).
fn is_multiplex_suffix(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 3
        && (b'0'..=b'3').contains(&b[0])
        && b[1].is_ascii_digit()
        && b[2].is_ascii_digit()
}

/// Sums sizes of any multiplex chunk files matching `spaceanal.tcl:132-146`.
fn multiplex_extra_bytes(root_filename: &str) -> u64 {
    let root_path = Path::new(root_filename);
    let parent = root_path.parent().unwrap_or_else(|| Path::new("."));
    let dir = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    let Some(base_name) = root_path.file_name().and_then(|s| s.to_str()) else {
        return 0;
    };
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    let mut total = 0u64;
    let mut found_direct = false;
    let mut file_sizes: Vec<(String, u64)> = Vec::new();
    for entry in entries.flatten() {
        if let Some(name) = entry.file_name().to_str()
            && let Ok(meta) = entry.metadata()
        {
            file_sizes.push((name.to_string(), meta.len()));
        }
    }
    for (name, len) in &file_sizes {
        if let Some(rest) = name.strip_prefix(base_name)
            && is_multiplex_suffix(rest)
        {
            total += *len;
            found_direct = true;
        }
    }
    if !found_direct
        && let Some(dot) = base_name.rfind('.')
    {
        let ext = &base_name[dot..];
        if (2..=4).contains(&ext.len()) {
            let stem_dot = format!("{}.", &base_name[..dot]);
            for (name, len) in &file_sizes {
                if let Some(rest) = name.strip_prefix(&stem_dot)
                    && is_multiplex_suffix(rest)
                {
                    total += *len;
                }
            }
        }
    }
    total
}

/// Matches Tcl's `string is double` (non-strict: empty is true, handled separately by caller).
fn tcl_is_double(s: &str) -> bool {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return true;
    }
    trimmed.parse::<f64>().is_ok()
}

fn strip_leading_dashes(s: &str) -> Option<&str> {
    if !s.starts_with('-') {
        return None;
    }
    Some(s.trim_start_matches('-'))
}

/// Extract root filename from a `file:...` URI (`spaceanal.tcl:116`).
fn extract_uri_root(s: &str) -> &str {
    if let Some(rest) = s.strip_prefix("file:") {
        let rest = rest.strip_prefix("//").unwrap_or(rest);
        match rest.find('?') {
            Some(q) => &rest[..q],
            None => rest,
        }
    } else {
        s
    }
}

fn run_tclsh_stub() {
    let stdin = io::stdin();
    let mut stdout = io::stdout();
    for line in stdin.lock().lines() {
        let _ = write!(stdout, "% ");
        let _ = stdout.flush();
        if line.is_err() {
            break;
        }
    }
}

fn write_definitions(out: &mut dyn Write, page_size: i64) -> io::Result<()> {
    writeln!(out)?;
    titleline(out, "Definitions")?;
    write!(
        out,
        r#"
Page size in bytes

    The number of bytes in a single page of the database file.  
    Usually 1024.

Number of pages in the whole file

    The number of {page_size}-byte pages that go into forming the complete
    database

Pages that store data

    The number of pages that store data, either as primary B*Tree pages or
    as overflow pages.  The number at the right is the data pages divided by
    the total number of pages in the file.

Pages on the freelist

    The number of pages that are not currently in use but are reserved for
    future use.  The percentage at the right is the number of freelist pages
    divided by the total number of pages in the file.

Pages of auto-vacuum overhead

    The number of pages that store data used by the database to facilitate
    auto-vacuum. This is zero for databases that do not support auto-vacuum.

Number of tables in the database

    The number of tables in the database, including the SQLITE_SCHEMA table
    used to store schema information.

Number of indices

    The total number of indices in the database.

Number of defined indices

    The number of indices created using an explicit CREATE INDEX statement.

Number of implied indices

    The number of indices used to implement PRIMARY KEY or UNIQUE constraints
    on tables.

Size of the file in bytes

    The total amount of disk space used by the entire database files.

Bytes of user payload stored

    The total number of bytes of user payload stored in the database. The
    schema information in the SQLITE_SCHEMA table is not counted when
    computing this number.  The percentage at the right shows the payload
    divided by the total file size.

Percentage of total database

    The amount of the complete database file that is devoted to storing
    information described by this category.

Number of entries

    The total number of B-Tree key/value pairs stored under this category.

Bytes of storage consumed

    The total amount of disk space required to store all B-Tree entries
    under this category.  The is the total number of pages used times
    the pages size.

Bytes of payload

    The amount of payload stored under this category.  Payload is the data
    part of table entries and the key part of index entries.  The percentage
    at the right is the bytes of payload divided by the bytes of storage 
    consumed.

Bytes of metadata

    The amount of formatting and structural information stored in the
    table or index.  Metadata includes the btree page header, the cell pointer
    array, the size field for each cell, the left child pointer or non-leaf
    cells, the overflow pointers for overflow cells, and the rowid value for
    rowid table cells.  In other words, metadata is everything that is neither
    unused space nor content.  The record header in the payload is counted as
    content, not metadata.

Average payload per entry

    The average amount of payload on each entry.  This is just the bytes of
    payload divided by the number of entries.

Average unused bytes per entry

    The average amount of free space remaining on all pages under this
    category on a per-entry basis.  This is the number of unused bytes on
    all pages divided by the number of entries.

Non-sequential pages

    The number of pages in the table or index that are out of sequence.
    Many filesystems are optimized for sequential file access so a small
    number of non-sequential pages might result in faster queries,
    especially for larger database files that do not fit in the disk cache.
    Note that after running VACUUM, the root page of each table or index is
    at the beginning of the database file and all other pages are in a
    separate part of the database file, resulting in a single non-
    sequential page.

Maximum payload per entry

    The largest payload size of any entry.

Entries that use overflow

    The number of entries that user one or more overflow pages.

Total pages used

    This is the number of pages used to hold all information in the current
    category.  This is the sum of index, primary, and overflow pages.

Index pages used

    This is the number of pages in a table B-tree that hold only key (rowid)
    information and no data.

Primary pages used

    This is the number of B-tree pages that hold both key and data.

Overflow pages used

    The total number of overflow pages used for this category.

Unused bytes on index pages

    The total number of bytes of unused space on all index pages.  The
    percentage at the right is the number of unused bytes divided by the
    total number of bytes on index pages.

Unused bytes on primary pages

    The total number of bytes of unused space on all primary pages.  The
    percentage at the right is the number of unused bytes divided by the
    total number of bytes on primary pages.

Unused bytes on overflow pages

    The total number of bytes of unused space on all overflow pages.  The
    percentage at the right is the number of unused bytes divided by the
    total number of bytes on overflow pages.

Unused bytes on all pages

    The total number of bytes of unused space on all primary and overflow 
    pages.  The percentage at the right is the number of unused bytes 
    divided by the total number of bytes.

"#
    )
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    // Ensure dbstat virtual table is enabled at runtime (without changing default CLI features).
    sqliters::types::set_ext_options(true, true, true, true);

    let mut file_to_analyze: Option<String> = None;
    let mut flag_pageinfo = false;
    let mut flag_stats = false;
    let mut flag_debug = false;

    for arg in env::args().skip(1) {
        if let Some(opt) = strip_leading_dashes(&arg) {
            if opt == "pageinfo" {
                flag_pageinfo = true;
            } else if opt == "stats" {
                flag_stats = true;
            } else if opt == "debug" {
                flag_debug = true;
            } else if opt == "tclsh" {
                run_tclsh_stub();
                return Ok(());
            } else if opt == "version" {
                let mem = Connection::open_in_memory()?;
                let ver = query_one_str(&mem, "SELECT sqlite_version()||' '||sqlite_source_id()")?;
                println!("{ver}");
                return Ok(());
            } else {
                eprintln!("Unknown option: {arg}");
                usage();
            }
        } else if file_to_analyze.is_some() {
            usage();
        } else {
            file_to_analyze = Some(arg);
        }
    }

    let Some(file_to_analyze) = file_to_analyze else {
        usage();
    };
    let root_filename = extract_uri_root(&file_to_analyze).to_string();
    let root_path = Path::new(&root_filename);
    if !root_path.exists() {
        eprintln!("No such file: {root_filename}");
        process::exit(1);
    }
    if File::open(root_path).is_err() {
        eprintln!("File is not readable: {root_filename}");
        process::exit(1);
    }
    let mut true_file_size = fs::metadata(root_path).map(|m| m.len()).unwrap_or(0);
    if true_file_size < 512 {
        eprintln!("Empty or malformed database: {root_filename}");
        process::exit(1);
    }
    true_file_size += multiplex_extra_bytes(&root_filename);

    let db = match Connection::open_with_flags(
        &file_to_analyze,
        OpenFlags::READWRITE | OpenFlags::CREATE | OpenFlags::URI,
    )
    .or_else(|_| Connection::open_with_flags(&file_to_analyze, OpenFlags::READONLY | OpenFlags::URI))
    {
        Ok(c) => c,
        Err(err) => {
            eprintln!("error trying to open {file_to_analyze}: {}", err.message);
            process::exit(1);
        }
    };
    if flag_debug {
        let _ = db.set_trace_hook(Some(Box::new(|sql| {
            println!("{sql}");
            let _ = io::stdout().flush();
        })));
    }

    let has_dbstat = query_one_i64(
        &db,
        "SELECT count(*) FROM pragma_compile_options WHERE compile_options='ENABLE_DBSTAT_VTAB'",
    )?;
    if has_dbstat == 0 {
        println!(
            "The SQLite database engine linked with this application \
             lacks required capabilities. Recompile using the \
             -DSQLITE_ENABLE_DBSTAT_VTAB compile-time option to fix \
             this problem."
        );
        process::exit(1);
    }

    let _ = query_one_i64(&db, "SELECT count(*) FROM sqlite_schema")?;
    let page_size = query_one_i64(&db, "PRAGMA page_size")?;

    let stdout_handle = io::stdout();
    let mut out = BufWriter::new(stdout_handle.lock());

    if flag_pageinfo {
        db.execute("CREATE VIRTUAL TABLE temp.stat USING dbstat")?;
        let mut stmt = db.prepare("SELECT name, path, pageno FROM temp.stat ORDER BY pageno")?;
        while let StepResult::Row(row) = stmt.step()? {
            let name = val_to_str(row.get(0));
            let path = val_to_str(row.get(1));
            let pageno = val_to_str(row.get(2));
            writeln!(out, "{pageno} {name} {path}")?;
        }
        out.flush()?;
        return Ok(());
    }

    if flag_stats {
        db.execute("CREATE VIRTUAL TABLE temp.stat USING dbstat")?;
        writeln!(out, "BEGIN;")?;
        writeln!(out, "CREATE TABLE stats(")?;
        writeln!(out, "  name       STRING,           /* Name of table or index */")?;
        writeln!(out, "  path       INTEGER,          /* Path to page from root */")?;
        writeln!(out, "  pageno     INTEGER,          /* Page number */")?;
        writeln!(out, "  pagetype   STRING,           /* 'internal', 'leaf' or 'overflow' */")?;
        writeln!(out, "  ncell      INTEGER,          /* Cells on page (0 for overflow) */")?;
        writeln!(out, "  payload    INTEGER,          /* Bytes of payload on this page */")?;
        writeln!(out, "  unused     INTEGER,          /* Bytes of unused space on this page */")?;
        writeln!(out, "  mx_payload INTEGER,          /* Largest payload size of all cells */")?;
        writeln!(out, "  pgoffset   INTEGER,          /* Offset of page in file */")?;
        writeln!(out, "  pgsize     INTEGER           /* Size of the page */")?;
        writeln!(out, ");")?;
        let mut stmt = db.prepare(
            "SELECT quote(name) || ',' ||\
                    quote(path) || ',' ||\
                    quote(pageno) || ',' ||\
                    quote(pagetype) || ',' ||\
                    quote(ncell) || ',' ||\
                    quote(payload) || ',' ||\
                    quote(unused) || ',' ||\
                    quote(mx_payload) || ',' ||\
                    quote(pgoffset) || ',' ||\
                    quote(pgsize) AS x FROM stat",
        )?;
        while let StepResult::Row(row) = stmt.step()? {
            writeln!(out, "INSERT INTO stats VALUES({});", val_to_str(row.get(0)))?;
        }
        writeln!(out, "COMMIT;")?;
        out.flush()?;
        return Ok(());
    }

    let mem = Connection::open_in_memory()?;
    if flag_debug {
        let _ = mem.set_trace_hook(Some(Box::new(|sql| {
            println!("{sql}");
            let _ = io::stdout().flush();
        })));
    }
    mem.execute(TABLEDEF)?;
    mem.create_scalar_function("int", 1, FunctionFlags::NONE, |args| {
        let v = match args.first().map(|a| &a.value) {
            Some(Value::Integer(i)) => *i,
            Some(Value::Real(r)) => *r as i64,
            Some(Value::Text(s)) => {
                let t = s.trim();
                if let Ok(i) = t.parse::<i64>() {
                    i
                } else if let Ok(r) = t.parse::<f64>() {
                    r as i64
                } else {
                    0
                }
            }
            _ => 0,
        };
        Ok(RuntimeValue::plain(Value::Integer(v)))
    })?;

    db.execute("CREATE VIRTUAL TABLE temp.stat USING dbstat")?;
    db.execute("CREATE TEMP TABLE dbstat AS SELECT * FROM temp.stat ORDER BY name, path")?;
    db.execute("DROP TABLE temp.stat")?;

    let mut is_compressed = false;
    let mut compress_overhead: i64 = 0;

    let mut objects: Vec<(String, String)> = vec![(
        "sqlite_schema".to_string(),
        "sqlite_schema".to_string(),
    )];
    {
        let mut stmt = db.prepare("SELECT name, tbl_name FROM sqlite_schema WHERE rootpage>0")?;
        while let StepResult::Row(row) = stmt.step()? {
            objects.push((val_to_str(row.get(0)), val_to_str(row.get(1))));
        }
    }

    let mut agg_stmt = db.prepare(
        "SELECT\n\
         \x20 sum(ncell) AS nentry,\n\
         \x20 sum((pagetype=='leaf')*ncell) AS leaf_entries,\n\
         \x20 sum(payload) AS payload,\n\
         \x20 sum((pagetype=='overflow') * payload) AS ovfl_payload,\n\
         \x20 sum(path LIKE '%+000000') AS ovfl_cnt,\n\
         \x20 max(mx_payload) AS mx_payload,\n\
         \x20 sum(pagetype=='internal') AS int_pages,\n\
         \x20 sum(pagetype=='leaf') AS leaf_pages,\n\
         \x20 sum(pagetype=='overflow') AS ovfl_pages,\n\
         \x20 sum((pagetype=='internal') * unused) AS int_unused,\n\
         \x20 sum((pagetype=='leaf') * unused) AS leaf_unused,\n\
         \x20 sum((pagetype=='overflow') * unused) AS ovfl_unused,\n\
         \x20 sum(pgsize) AS compressed_size,\n\
         \x20 max((length(CASE WHEN path LIKE '%+%' THEN '' ELSE path END)+3)/4) AS depth\n\
         FROM temp.dbstat WHERE name = ?1",
    )?;
    let mut gap_stmt = db.prepare(
        "SELECT pageno, pagetype FROM temp.dbstat WHERE name=?1 ORDER BY pageno",
    )?;
    let mut ins_stmt = mem.prepare(
        "INSERT INTO space_used VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19)",
    )?;

    for (name, tblname) in &objects {
        let is_index = i64::from(name != tblname);
        let is_wr = i64::from(is_without_rowid(&db, name)?);

        agg_stmt.reset()?;
        agg_stmt.bind(1, Value::Text(name.clone()))?;
        let agg_row = match agg_stmt.step()? {
            StepResult::Row(r) => r,
            StepResult::Done => continue,
        };
        let nentry = agg_row.get_i64(0).unwrap_or(0);
        let leaf_entries = agg_row.get_i64(1).unwrap_or(0);
        let payload = agg_row.get_i64(2).unwrap_or(0);
        let ovfl_payload = agg_row.get_i64(3).unwrap_or(0);
        let ovfl_cnt = agg_row.get_i64(4).unwrap_or(0);
        let mx_payload = agg_row.get_i64(5).unwrap_or(0);
        let int_pages = agg_row.get_i64(6).unwrap_or(0);
        let leaf_pages = agg_row.get_i64(7).unwrap_or(0);
        let ovfl_pages = agg_row.get_i64(8).unwrap_or(0);
        let int_unused = agg_row.get_i64(9).unwrap_or(0);
        let leaf_unused = agg_row.get_i64(10).unwrap_or(0);
        let ovfl_unused = agg_row.get_i64(11).unwrap_or(0);
        let compressed_size = agg_row.get_i64(12).unwrap_or(0);
        let depth = agg_row.get_i64(13).unwrap_or(0);

        let total_pages = leaf_pages + int_pages + ovfl_pages;
        let storage = total_pages * page_size;
        if !is_compressed && storage > compressed_size {
            is_compressed = true;
            compress_overhead = 14;
        }

        let mut gap_cnt = 0i64;
        let mut prev = 0i64;
        gap_stmt.reset()?;
        gap_stmt.bind(1, Value::Text(name.clone()))?;
        while let StepResult::Row(row) = gap_stmt.step()? {
            let pageno = row.get_i64(0).unwrap_or(0);
            let pagetype = row.get_str(1).unwrap_or("");
            if prev > 0 && pagetype == "leaf" && pageno != prev + 1 {
                gap_cnt += 1;
            }
            prev = pageno;
        }

        ins_stmt.reset()?;
        ins_stmt.bind(1, Value::Text(name.clone()))?;
        ins_stmt.bind(2, Value::Text(tblname.clone()))?;
        ins_stmt.bind(3, Value::Integer(is_index))?;
        ins_stmt.bind(4, Value::Integer(is_wr))?;
        ins_stmt.bind(5, Value::Integer(nentry))?;
        ins_stmt.bind(6, Value::Integer(leaf_entries))?;
        ins_stmt.bind(7, Value::Integer(depth))?;
        ins_stmt.bind(8, Value::Integer(payload))?;
        ins_stmt.bind(9, Value::Integer(ovfl_payload))?;
        ins_stmt.bind(10, Value::Integer(ovfl_cnt))?;
        ins_stmt.bind(11, Value::Integer(mx_payload))?;
        ins_stmt.bind(12, Value::Integer(int_pages))?;
        ins_stmt.bind(13, Value::Integer(leaf_pages))?;
        ins_stmt.bind(14, Value::Integer(ovfl_pages))?;
        ins_stmt.bind(15, Value::Integer(int_unused))?;
        ins_stmt.bind(16, Value::Integer(leaf_unused))?;
        ins_stmt.bind(17, Value::Integer(ovfl_unused))?;
        ins_stmt.bind(18, Value::Integer(gap_cnt))?;
        ins_stmt.bind(19, Value::Integer(compressed_size))?;
        ins_stmt.step()?;
    }
    drop(agg_stmt);
    drop(gap_stmt);
    drop(ins_stmt);

    let file_pgcnt = query_one_i64(&db, "PRAGMA page_count")?;
    let file_bytes = file_pgcnt * page_size;
    let av_pgcnt = autovacuum_overhead(&db, file_pgcnt, page_size)?;
    let av_percent = percent(av_pgcnt as f64, file_pgcnt as f64);
    let inuse_pgcnt = query_one_i64(&mem, "SELECT sum(leaf_pages+int_pages+ovfl_pages) FROM space_used")?;
    let inuse_percent = percent(inuse_pgcnt as f64, file_pgcnt as f64);

    let mut free_pgcnt = file_pgcnt - inuse_pgcnt - av_pgcnt;
    if file_bytes > 1_073_741_824 && free_pgcnt > 0 {
        free_pgcnt -= 1;
    }
    let free_percent = percent(free_pgcnt as f64, file_pgcnt as f64);
    let free_pgcnt2 = query_one_i64(&db, "PRAGMA freelist_count")?;
    let free_percent2 = percent(free_pgcnt2 as f64, file_pgcnt as f64);

    let mut file_pgcnt2 = inuse_pgcnt + free_pgcnt2 + av_pgcnt;
    if file_pgcnt2 * page_size > 1_073_742_335 {
        file_pgcnt2 += 1;
    }

    let ntable = query_one_i64(&db, "SELECT count(*)+1 FROM sqlite_schema WHERE type='table'")?;
    let nindex = query_one_i64(&db, "SELECT count(*) FROM sqlite_schema WHERE type='index'")?;
    let nautoindex = query_one_i64(
        &db,
        "SELECT count(*) FROM sqlite_schema WHERE name LIKE 'sqlite_autoindex%'",
    )?;
    let nmanindex = nindex - nautoindex;
    let nwithoutrowid = query_one_i64(&db, "SELECT count(*) FROM pragma_table_list WHERE wr")?;
    let user_payload = query_one_i64(
        &mem,
        "SELECT int(sum(payload)) FROM space_used WHERE NOT is_index AND name NOT LIKE 'sqlite_schema'",
    )?;
    let user_percent = percent(user_payload as f64, file_bytes as f64);

    let sanitized_filename: String = root_filename
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ',' | '~' | '.' | '/') {
                c
            } else {
                '_'
            }
        })
        .collect();

    writeln!(out, "/** Disk-Space Utilization Report For {sanitized_filename}")?;
    writeln!(out)?;
    statline(&mut out, "Page size in bytes", &page_size.to_string(), "")?;
    statline(
        &mut out,
        "Pages in the whole file (measured)",
        &file_pgcnt.to_string(),
        "",
    )?;
    statline(
        &mut out,
        "Pages in the whole file (calculated)",
        &file_pgcnt2.to_string(),
        "",
    )?;
    statline(
        &mut out,
        "Pages that store data",
        &inuse_pgcnt.to_string(),
        &inuse_percent,
    )?;
    statline(
        &mut out,
        "Pages on the freelist (per header)",
        &free_pgcnt2.to_string(),
        &free_percent2,
    )?;
    statline(
        &mut out,
        "Pages on the freelist (calculated)",
        &free_pgcnt.to_string(),
        &free_percent,
    )?;
    statline(
        &mut out,
        "Pages of auto-vacuum overhead",
        &av_pgcnt.to_string(),
        &av_percent,
    )?;
    statline(
        &mut out,
        "Number of tables in the database",
        &ntable.to_string(),
        "",
    )?;
    statline(
        &mut out,
        "Number of WITHOUT ROWID tables",
        &nwithoutrowid.to_string(),
        "",
    )?;
    statline(&mut out, "Number of indices", &nindex.to_string(), "")?;
    statline(&mut out, "Number of defined indices", &nmanindex.to_string(), "")?;
    statline(
        &mut out,
        "Number of implied indices",
        &nautoindex.to_string(),
        "",
    )?;
    if is_compressed {
        statline(
            &mut out,
            "Size of uncompressed content in bytes",
            &file_bytes.to_string(),
            "",
        )?;
        let efficiency = percent(true_file_size as f64, file_bytes as f64);
        statline(
            &mut out,
            "Size of compressed file on disk",
            &true_file_size.to_string(),
            &efficiency,
        )?;
    } else {
        statline(
            &mut out,
            "Size of the file in bytes",
            &file_bytes.to_string(),
            "",
        )?;
    }
    statline(
        &mut out,
        "Bytes of user payload stored",
        &user_payload.to_string(),
        &user_percent,
    )?;

    writeln!(out)?;
    titleline(&mut out, "Page counts for all tables with their indices")?;
    writeln!(out)?;
    {
        let mut stmt = mem.prepare(
            "SELECT tblname, count(*) AS cnt, int(sum(int_pages+leaf_pages+ovfl_pages)) AS size\
             \x20FROM space_used GROUP BY tblname ORDER BY size+0 DESC, tblname",
        )?;
        while let StepResult::Row(row) = stmt.step()? {
            let tblname = val_to_str(row.get(0)).to_uppercase();
            let size = row.get_i64(2).unwrap_or(0);
            statline(
                &mut out,
                &tblname,
                &size.to_string(),
                &percent(size as f64, file_pgcnt as f64),
            )?;
        }
    }

    writeln!(out)?;
    titleline(&mut out, "Page counts for all tables and indices separately")?;
    writeln!(out)?;
    {
        let mut stmt = mem.prepare(
            "SELECT upper(name) AS nm, int(int_pages+leaf_pages+ovfl_pages) AS size\
             \x20FROM space_used ORDER BY size+0 DESC, name",
        )?;
        while let StepResult::Row(row) = stmt.step()? {
            let nm = val_to_str(row.get(0));
            let size = row.get_i64(1).unwrap_or(0);
            statline(
                &mut out,
                &nm,
                &size.to_string(),
                &percent(size as f64, file_pgcnt as f64),
            )?;
        }
    }

    if is_compressed {
        writeln!(out)?;
        titleline(&mut out, "Bytes of disk space used after compression")?;
        writeln!(out)?;
        let mut csum: i64 = 0;
        let mut stmt = mem.prepare(&format!(
            "SELECT tblname, int(sum(compressed_size)) + {compress_overhead}*sum(int_pages+leaf_pages+ovfl_pages) AS csize\
             \x20FROM space_used GROUP BY tblname ORDER BY csize+0 DESC, tblname"
        ))?;
        while let StepResult::Row(row) = stmt.step()? {
            let tblname = val_to_str(row.get(0)).to_uppercase();
            let csize = row.get_i64(1).unwrap_or(0);
            csum += csize;
            statline(
                &mut out,
                &tblname,
                &csize.to_string(),
                &percent(csize as f64, true_file_size as f64),
            )?;
        }
        let overhead = (true_file_size as i64) - csum;
        if overhead > 0 {
            statline(
                &mut out,
                "Header and free space",
                &overhead.to_string(),
                &percent(overhead as f64, true_file_size as f64),
            )?;
        }
    }

    if nindex > 0 {
        subreport(
            &mut out,
            &mem,
            "All tables and indices",
            "1",
            false,
            page_size,
            file_pgcnt,
            compress_overhead,
        )?;
    }
    subreport(
        &mut out,
        &mem,
        "All tables",
        "NOT is_index",
        false,
        page_size,
        file_pgcnt,
        compress_overhead,
    )?;
    if nwithoutrowid > 0 {
        subreport(
            &mut out,
            &mem,
            "All WITHOUT ROWID tables",
            "is_without_rowid",
            false,
            page_size,
            file_pgcnt,
            compress_overhead,
        )?;
        let nrowidtab = query_one_i64(
            &db,
            "SELECT count(*) FROM pragma_table_list WHERE type='table' AND NOT wr",
        )?;
        if nrowidtab > 0 {
            subreport(
                &mut out,
                &mem,
                "ALL rowid tables",
                "NOT is_without_rowid AND NOT is_index",
                false,
                page_size,
                file_pgcnt,
                compress_overhead,
            )?;
        }
    }
    if nindex > 0 {
        subreport(
            &mut out,
            &mem,
            "All indices",
            "is_index",
            false,
            page_size,
            file_pgcnt,
            compress_overhead,
        )?;
    }

    let mut tbls = Vec::new();
    {
        let mut stmt = mem.prepare("SELECT DISTINCT tblname name FROM space_used ORDER BY name")?;
        while let StepResult::Row(row) = stmt.step()? {
            tbls.push(val_to_str(row.get(0)));
        }
    }
    for tbl in &tbls {
        let qn = quote_sql_str(tbl);
        let name = tbl.to_uppercase();
        let n = query_one_i64(
            &mem,
            &format!("SELECT count(*) FROM space_used WHERE tblname='{qn}'"),
        )?;
        if n > 1 {
            let mut idxlist = Vec::new();
            let mut stmt = mem.prepare(&format!(
                "SELECT name FROM space_used WHERE tblname='{qn}' AND is_index ORDER BY 1"
            ))?;
            while let StepResult::Row(row) = stmt.step()? {
                idxlist.push(val_to_str(row.get(0)));
            }
            drop(stmt);
            subreport(
                &mut out,
                &mem,
                &format!("Table {name} and all its indices"),
                &format!("tblname='{qn}'"),
                false,
                page_size,
                file_pgcnt,
                compress_overhead,
            )?;
            subreport(
                &mut out,
                &mem,
                &format!("Table {name} w/o any indices"),
                &format!("name='{qn}'"),
                true,
                page_size,
                file_pgcnt,
                compress_overhead,
            )?;
            if idxlist.len() > 1 {
                subreport(
                    &mut out,
                    &mem,
                    &format!("Indices of table {name}"),
                    &format!("tblname='{qn}' AND is_index"),
                    false,
                    page_size,
                    file_pgcnt,
                    compress_overhead,
                )?;
            }
            for idx in &idxlist {
                let qidx = quote_sql_str(idx);
                subreport(
                    &mut out,
                    &mem,
                    &format!("Index {} of table {name}", idx.to_uppercase()),
                    &format!("name='{qidx}'"),
                    true,
                    page_size,
                    file_pgcnt,
                    compress_overhead,
                )?;
            }
        } else {
            subreport(
                &mut out,
                &mem,
                &format!("Table {name}"),
                &format!("name='{qn}'"),
                true,
                page_size,
                file_pgcnt,
                compress_overhead,
            )?;
        }
    }

    write_definitions(&mut out, page_size)?;

    titleline(&mut out, "")?;
    writeln!(
        out,
        "The entire text of this report can be sourced into any SQL database"
    )?;
    writeln!(
        out,
        "engine for further analysis.  All of the text above is an SQL comment."
    )?;
    writeln!(out, "The data used to generate this report follows:")?;
    writeln!(out, "*/")?;
    writeln!(out, "BEGIN;")?;
    writeln!(out, "{TABLEDEF}")?;
    {
        let mut stmt = mem.prepare("SELECT * FROM space_used")?;
        let n_col = stmt.column_count();
        while let StepResult::Row(row) = stmt.step()? {
            write!(out, "INSERT INTO space_used VALUES")?;
            let mut sep = "(";
            for i in 0..n_col {
                let v = val_to_str(row.get(i));
                if v.is_empty() || !tcl_is_double(&v) {
                    write!(out, "{sep}'{}'", quote_sql_str(&v))?;
                } else {
                    write!(out, "{sep}{v}")?;
                }
                sep = ",";
            }
            writeln!(out, ");")?;
        }
    }
    writeln!(out, "COMMIT;")?;
    out.flush()?;
    Ok(())
}

fn main() {
    if let Err(err) = run() {
        println!("ERROR: {err}");
        process::exit(1);
    }
}
