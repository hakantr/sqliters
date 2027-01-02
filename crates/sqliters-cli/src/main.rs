//! `sqliters` command-line shell: a port of SQLite's `shell.c.in` (3.54.1) for the parts this
//! shell implements. Structure and names follow the C source: `ShellState`, `Mode`,
//! `modeChange`, `process_input`, `runOneSqlLine`, `shell_exec`, `do_meta_command`.
#![forbid(unsafe_code)]
// The code follows the C functions it ports statement by statement (index loops over argv,
// explicit prefix tests): the lints below would only move it away from the original.
#![allow(
    clippy::too_many_lines,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::needless_range_loop,
    clippy::manual_strip,
    clippy::sliced_string_as_bytes,
    clippy::while_let_loop
)]

/// `cli_output_capture`: while it is set (`.testcase`, `.output memory`), the text the shell
/// writes to stdout or stderr through cli_printf()/cli_puts()/cli_write() is appended to it
/// instead.
static CLI_OUTPUT_CAPTURE: std::sync::Mutex<Option<Vec<u8>>> = std::sync::Mutex::new(None);

fn cli_output_capture() -> std::sync::MutexGuard<'static, Option<Vec<u8>>> {
    CLI_OUTPUT_CAPTURE.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Appends `b` to the capture; false when no capture is active.
pub fn capture_append(b: &[u8]) -> bool {
    match cli_output_capture().as_mut() {
        Some(v) => {
            v.extend_from_slice(b);
            true
        }
        None => false,
    }
}

/// `cli_output_capture = sqlite3_str_new(0)` (any previous capture is dropped).
pub fn capture_begin() {
    *cli_output_capture() = Some(Vec::new());
}

/// Ends the capture, returning its text.
pub fn capture_end() -> Option<Vec<u8>> {
    cli_output_capture().take()
}

/// The captured text so far (`sqlite3_str_value(cli_output_capture)`), if capturing.
pub fn capture_value() -> Option<Vec<u8>> {
    cli_output_capture().clone()
}

/// `cli_printf(stderr, ...)`: captured while a capture is active.
macro_rules! ceprint {
    ($($arg:tt)*) => {{
        let text = format!($($arg)*);
        if !$crate::capture_append(text.as_bytes()) {
            eprint!("{text}");
        }
    }};
}

/// `cli_printf(stderr, "...\n", ...)`.
macro_rules! ceprintln {
    () => {
        ceprint!("\n")
    };
    ($($arg:tt)*) => {{
        let mut text = format!($($arg)*);
        text.push('\n');
        if !$crate::capture_append(text.as_bytes()) {
            eprint!("{text}");
        }
    }};
}

mod archive;
mod completion;
mod prompt;
mod shell_funcs;
#[cfg(unix)]
mod fsdir;
mod collations;
mod dotcmd;
mod help;
mod import;
use sqliters::core::qrf;
mod util;

use std::env;
use std::fs::File;
use std::io::{self, BufRead, BufReader, IsTerminal, Write};
use std::process::{Child, ExitCode};

use qrf::{
    QRF_ALWAYS, QRF_AUTO, QRF_BLOB_AUTO, QRF_BLOB_JSON, QRF_BLOB_SQL, QRF_BLOB_TEXT, QRF_NO,
    QRF_STYLE_AUTO, QRF_STYLE_EQP, QRF_STYLE_EXPLAIN, QRF_STYLE_HTML, QRF_TEXT_JSON,
    QRF_TEXT_RELAXED, QRF_TEXT_SQL, QRF_YES, QrfSpec,
};
use sqliters::{Connection, OpenFlags, SQLITE_SOURCE_ID, SQLITE_VERSION, SqliteError, Value};

pub const MFLG_ECHO: u8 = 0x01;
pub const MFLG_CRLF: u8 = 0x02;
pub const MFLG_HDR: u8 = 0x04;

pub const CLISTAT_VMSTEP: u8 = 0x01;
pub const CLISTAT_STMT: u8 = 0x02;
pub const CLISTAT_MEM: u8 = 0x04;
pub const CLISTAT_XSTMT: u8 = 0x08;
pub const CLISTAT_XMEM: u8 = 0x10;
pub const CLISTAT_IO: u8 = 0x20;
pub const CLISTAT_ZIPVFS: u8 = 0x40;
pub const CLISTAT_ON: u8 = 0x17;
pub const CLISTAT_ALL: u8 = 0x7f;
pub const CLISTAT_RESET: u8 = 0x80;

pub const SHFLG_PAGECACHE: u32 = 0x0000_0001;
pub const SHFLG_LOOKASIDE: u32 = 0x0000_0002;
pub const SHFLG_BACKSLASH: u32 = 0x0000_0004;
pub const SHFLG_PRESERVE_ROWID: u32 = 0x0000_0008;
pub const SHFLG_COUNT_CHANGES: u32 = 0x0000_0020;
pub const SHFLG_DUMP_DATA_ONLY: u32 = 0x0000_0100;
pub const SHFLG_DUMP_NO_SYS: u32 = 0x0000_0200;
pub const SHFLG_TESTING_MODE: u32 = 0x0000_0400;
pub const SHFLG_VERBOSE: u32 = 0x0000_0800;
/// `SHFLG_SchemaUnsafe` (shell.c.in:568, trunk 9598b32): schema lines may start with ".".
pub const SHFLG_SCHEMA_UNSAFE: u32 = 0x0000_1000;

/// Bits in `ProgressState::flg_progress` (`shell.c.in:541-547`).
pub const SHELL_PROGRESS_QUIET: u32 = 0x01;
pub const SHELL_PROGRESS_RESET: u32 = 0x02;
pub const SHELL_PROGRESS_ONCE: u32 = 0x04;
pub const SHELL_PROGRESS_TMOUT: u32 = 0x08;

/// Shared state for `.progress` (`shell.c.in:434, 445-447`).
#[derive(Default)]
pub struct ProgressState {
    pub n_progress: u32,
    pub mx_progress: u32,
    pub flg_progress: u32,
    pub tm_progress: f64,
    pub start_time: Option<std::time::Instant>,
}

/// Active `.expert` mode state (`ExpertInfo`, `shell.c.in:352-355`).
pub struct ExpertInfo {
    pub expert: sqliters::core::misc_ext::expert::SqliteExpert,
    pub verbose: bool,
}

pub const MODE_ASCII: u8 = 0;
pub const MODE_COLUMN: u8 = 3;
pub const MODE_CSV: u8 = 5;
pub const MODE_INSERT: u8 = 7;
pub const MODE_LIST: u8 = 12;
pub const MODE_QBOX: u8 = 16;
pub const MODE_SPLIT: u8 = 18;
/// `MODE_Www` (22, shell.c.in:604, trunk cf1d625): full web-page output, last row of `A_MODE_INFO`.
pub const MODE_WWW: u8 = 22;
pub const MODE_BATCH: u8 = 50;
pub const MODE_TTY: u8 = 51;
pub const MODE_USER: u8 = 75;
pub const MODE_N_USER: usize = 25;

pub const DFLT_CHAR_LIMIT: i32 = 300;
pub const DFLT_LINE_LIMIT: i16 = 5;
pub const DFLT_TITLE_LIMIT: i16 = 20;
pub const DFLT_MULTI_INSERT: u32 = 3000;

const MAX_INPUT_NESTING: i32 = 25;

/// `ModeInfo`: a built-in display mode.
pub struct ModeInfo {
    pub name: &'static str,
    pub e_csep: u8,
    pub e_rsep: u8,
    pub e_null: u8,
    pub e_text: u8,
    pub e_hdr: u8,
    pub e_blob: u8,
    pub b_hdr: u8,
    pub e_style: u8,
    pub e_cx: u8,
    pub m_flg: u8,
}

/// `aModeStr[]`.
pub const A_MODE_STR: [Option<&str>; 14] = [
    None,
    Some("\n"),
    Some("|"),
    Some(" "),
    Some(","),
    Some("\r\n"),
    Some("\x1e"),
    Some("\x1f"),
    Some("\t"),
    Some(""),
    Some("NULL"),
    Some("null"),
    Some("\"\""),
    Some(": "),
];

macro_rules! mi {
    ($n:expr, $c:expr, $r:expr, $nu:expr, $t:expr, $h:expr, $b:expr, $bh:expr, $s:expr, $cx:expr, $f:expr) => {
        ModeInfo {
            name: $n,
            e_csep: $c,
            e_rsep: $r,
            e_null: $nu,
            e_text: $t,
            e_hdr: $h,
            e_blob: $b,
            b_hdr: $bh,
            e_style: $s,
            e_cx: $cx,
            m_flg: $f,
        }
    };
}

/// `aModeInfo[]`.
pub static A_MODE_INFO: [ModeInfo; 23] = [
    mi!("ascii", 7, 6, 9, 1, 1, 0, 1, 12, 0, 0),
    mi!("box", 0, 0, 9, 1, 1, 0, 3, 1, 2, 0),
    mi!("c", 4, 1, 10, 5, 5, 4, 1, 12, 0, 0),
    mi!("column", 0, 0, 9, 1, 1, 0, 3, 2, 2, 0),
    mi!("count", 0, 0, 0, 0, 0, 0, 0, 3, 0, 0),
    mi!("csv", 4, 5, 9, 3, 3, 0, 1, 12, 0, 0),
    mi!("html", 0, 0, 11, 4, 4, 0, 3, 7, 0, 0),
    mi!("insert", 0, 0, 10, 2, 2, 0, 1, 8, 0, 0),
    mi!("jatom", 4, 1, 11, 6, 6, 0, 1, 12, 0, 0),
    mi!("jobject", 0, 1, 11, 6, 6, 0, 0, 10, 0, 0),
    mi!("json", 0, 0, 11, 6, 6, 0, 0, 9, 0, 0),
    mi!("line", 13, 1, 9, 1, 1, 0, 0, 11, 1, 0),
    mi!("list", 2, 1, 9, 1, 1, 0, 1, 12, 0, 0),
    mi!("markdown", 0, 0, 9, 1, 1, 0, 3, 13, 2, 0),
    mi!("off", 0, 0, 0, 0, 0, 0, 0, 14, 0, 0),
    mi!("psql", 0, 0, 9, 1, 1, 0, 3, 19, 2, 5),
    mi!("qbox", 0, 0, 10, 2, 1, 0, 3, 1, 2, 0),
    mi!("quote", 4, 1, 10, 2, 2, 0, 1, 12, 0, 0),
    mi!("split", 0, 0, 9, 1, 1, 0, 1, 2, 2, 2),
    mi!("table", 0, 0, 9, 1, 1, 0, 3, 19, 2, 0),
    mi!("tabs", 8, 1, 9, 3, 3, 0, 1, 12, 0, 0),
    mi!("tcl", 3, 1, 12, 5, 5, 4, 1, 12, 0, 0),
    mi!("www", 0, 0, 11, 4, 4, 0, 3, 7, 0, 0),
];

/// `aModeInfo[eMode]` (`ArraySize(aModeInfo) == MODE_BUILTIN + 1`, trunk cf1d625).
pub fn mode_info(e_mode: u8) -> &'static ModeInfo {
    A_MODE_INFO.get(usize::from(e_mode)).unwrap_or(&A_MODE_INFO[A_MODE_INFO.len() - 1])
}

/// `Mode`: everything that determines how query results are rendered.
#[derive(Clone, Default)]
pub struct Mode {
    pub auto_explain: u8,
    pub auto_eqp: u8,
    pub scanstats_on: u8,
    pub b_auto_screen_width: bool,
    pub m_flags: u8,
    pub e_mode: u8,
    pub spec: QrfSpec,
}

/// Where `p->out` goes when it is not standard output.
pub enum Redirect {
    File(StdioBuf<File>),
    Pipe(Child),
    Null,
}

/// The buffer of a C `FILE*` on a non-terminal: a fixed buffer that is filled completely
/// before it is written out (so the chunk boundaries are those of stdio).
pub struct StdioCore<W: Write> {
    inner: W,
    buf: Vec<u8>,
    cap: usize,
}

impl<W: Write> StdioCore<W> {
    /// fwrite()
    pub fn put(&mut self, data: &[u8]) {
        let mut d = data;
        if self.buf.len() + d.len() < self.cap {
            self.buf.extend_from_slice(d);
            return;
        }
        // Fill the buffer, write it, then write whole blocks directly.
        if !self.buf.is_empty() {
            let room = self.cap - self.buf.len();
            self.buf.extend_from_slice(&d[..room]);
            d = &d[room..];
            let _ = self.inner.write_all(&self.buf);
            self.buf.clear();
        }
        let whole = d.len() - d.len() % self.cap;
        if whole > 0 {
            let _ = self.inner.write_all(&d[..whole]);
            d = &d[whole..];
        }
        self.buf.extend_from_slice(d);
    }

    /// fflush()
    pub fn flush(&mut self) -> io::Result<()> {
        if !self.buf.is_empty() {
            let _ = self.inner.write_all(&self.buf);
            self.buf.clear();
        }
        self.inner.flush()
    }
}

/// A C `FILE*` (stdout, a pipe) with stdio buffering; callbacks that write to the same
/// `FILE*` (`.trace stdout`, `.log stdout`) share its buffer through [`StdioBuf::handle`].
pub struct StdioBuf<W: Write> {
    core: std::sync::Arc<std::sync::Mutex<StdioCore<W>>>,
}

impl<W: Write> StdioBuf<W> {
    pub fn new(inner: W, cap: usize) -> Self {
        Self {
            core: std::sync::Arc::new(std::sync::Mutex::new(StdioCore {
                inner,
                buf: Vec::with_capacity(cap),
                cap,
            })),
        }
    }

    /// The shared buffer, for a callback.
    pub fn handle(&self) -> std::sync::Arc<std::sync::Mutex<StdioCore<W>>> {
        std::sync::Arc::clone(&self.core)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, StdioCore<W>> {
        self.core.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl<W: Write> Write for StdioBuf<W> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.lock().put(data);
        Ok(data.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        self.lock().flush()
    }
}

/// `p->out` as an SQL function sees it (shell_putsnl()): [`ShellState::sync_out_sink`] keeps
/// it in step with `.output` / `.once`.
#[derive(Clone)]
pub enum OutSink {
    Stdout(std::sync::Arc<std::sync::Mutex<StdioCore<io::Stdout>>>),
    File(std::sync::Arc<std::sync::Mutex<StdioCore<File>>>),
    Pipe(std::sync::Arc<std::sync::Mutex<StdioCore<std::process::ChildStdin>>>),
    Null,
}

impl OutSink {
    /// `cli_printf(p->out, ...)`
    pub fn write(&self, b: &[u8]) {
        fn put<W: Write>(core: &std::sync::Mutex<StdioCore<W>>, b: &[u8]) {
            core.lock().unwrap_or_else(std::sync::PoisonError::into_inner).put(b);
        }
        match self {
            OutSink::Stdout(core) => {
                if !capture_append(b) {
                    put(core, b);
                }
            }
            OutSink::File(core) => put(core, b),
            OutSink::Pipe(core) => put(core, b),
            OutSink::Null => {}
        }
    }
}

/// `p->traceOut`: where `.trace` writes (output_file_open()).
#[derive(Clone)]
pub enum TraceOut {
    /// `stdout`: the shell's own stdout buffer (see [`StdioBuf::handle`])
    Stdout(std::sync::Arc<std::sync::Mutex<StdioCore<io::Stdout>>>),
    Stderr,
    File(std::sync::Arc<std::sync::Mutex<File>>),
}

impl TraceOut {
    fn write(&self, text: &str) {
        match self {
            TraceOut::Stdout(core) => {
                // (cli_printf(stdout, ...): captured while a capture is active)
                if !capture_append(text.as_bytes()) {
                    core.lock().unwrap_or_else(std::sync::PoisonError::into_inner).put(text.as_bytes());
                }
            }
            TraceOut::Stderr => {
                if !capture_append(text.as_bytes()) {
                    let _ = io::stderr().write_all(text.as_bytes());
                }
            }
            TraceOut::File(f) => {
                let _ = f.lock().unwrap_or_else(|e| e.into_inner()).write_all(text.as_bytes());
            }
        }
    }

    /// fflush()
    fn flush(&self) {
        match self {
            TraceOut::Stdout(core) => {
                let _ = core.lock().unwrap_or_else(std::sync::PoisonError::into_inner).flush();
            }
            TraceOut::Stderr => {}
            TraceOut::File(f) => {
                let _ = f.lock().unwrap_or_else(|e| e.into_inner()).flush();
            }
        }
    }
}

/// `SHELL_TRACE_PLAIN` / `SHELL_TRACE_EXPANDED` / `SHELL_TRACE_NORMALIZED` (`p->eTraceType`).
pub const SHELL_TRACE_PLAIN: u8 = 0;
pub const SHELL_TRACE_EXPANDED: u8 = 1;
#[cfg(feature = "normalize")]
pub const SHELL_TRACE_NORMALIZED: u8 = 2;

/// `sql_trace_callback()`: the `sqlite3_trace_v2` callback of `.trace`.
pub fn sql_trace_callback(out: &TraceOut, e_trace_type: u8, ev: sqliters::core::TraceV2Event<'_>) {
    use sqliters::core::TraceV2Event;
    let (text, px) = match ev {
        TraceV2Event::Close { .. } => {
            out.write("-- closing database connection\n");
            return;
        }
        TraceV2Event::Stmt { sql, text, .. } => (text, Some(sql)),
        TraceV2Event::Profile { text, .. } | TraceV2Event::Row { text, .. } => (text, None),
    };
    let z_sql = match px {
        Some(x) if x.starts_with('-') => x,
        _ if e_trace_type == SHELL_TRACE_EXPANDED => text.expanded,
        #[cfg(feature = "normalize")]
        _ if e_trace_type == SHELL_TRACE_NORMALIZED => text.normalized,
        _ => text.sql,
    };
    let z_sql = z_sql.trim_end_matches(';');
    match ev {
        TraceV2Event::Profile { nanos, .. } => out.write(&format!("{z_sql}; -- {nanos} ns\n")),
        _ => out.write(&format!("{z_sql};\n")),
    }
}

/// `struct AuxDb`.
#[derive(Default)]
pub struct AuxDb {
    pub db: Option<Connection>,
    pub z_db_filename: Option<String>,
}

/// `struct DotCmdLine`.
#[derive(Default)]
pub struct DotCmdLine {
    pub z_orig: String,
    pub az_arg: Vec<String>,
    pub ai_ofst: Vec<usize>,
    pub ab_quot: Vec<bool>,
    pub n_arg: usize,
}

pub(crate) const SHELL_OPEN_UNSPEC: u8 = 0;
pub(crate) const SHELL_OPEN_NORMAL: u8 = 1;
pub(crate) const SHELL_OPEN_APPENDVFS: u8 = 2;
pub(crate) const SHELL_OPEN_ZIPFILE: u8 = 3;

/// `ShellState`.
pub struct ShellState {
    pub db: Option<Connection>,
    pub open_readonly: bool,
    pub open_create: bool,
    pub open_flags_set: bool,
    pub open_nofollow: bool,
    pub open_deserialize: bool,
    /// `p->openMode`: SHELL_OPEN_APPENDVFS (`-append`, `.open --append`): 2; an explicit
    /// SHELL_OPEN_NORMAL (`.open --normal`): 1; SHELL_OPEN_UNSPEC (the type is deduced from the
    /// file's content, deduceDatabaseType()): 0
    pub open_kind: u8,
    /// `p->openMode==SHELL_OPEN_HEXDB`: the database is "dbtotxt" output (`.open --hexdb`).
    pub open_hexdb: bool,
    /// `szMax`: the --maxsize of a deserialized database (0: none)
    pub sz_max: i64,
    pub b_safe_mode: bool,
    /// `p->traceOut` (None: tracing is off)
    pub trace_out: Option<TraceOut>,
    /// `p->eTraceType`
    pub e_trace_type: u8,
    pub b_safe_mode_persist: bool,
    /// `p->zNonce`: nonce for temporary safe-mode escapes via `.nonce`.
    pub z_nonce: Option<String>,
    /// Shared mirror of `SHFLG_SCHEMA_UNSAFE` for schema helper SQL functions (trunk 9598b32).
    pub schema_unsafe: std::sync::Arc<std::sync::atomic::AtomicBool>,
    pub e_restore_state: u8,
    pub m_stats: u8,
    pub n_pop_output: u8,
    pub n_pop_mode: u8,
    pub enable_timer: u8,
    pub input_nesting: i32,
    pub prev_timer: f64,
    pub lineno: i64,
    pub z_in_file: Option<String>,
    pub input: Option<Box<dyn BufRead>>,
    pub stdout: StdioBuf<io::Stdout>,
    pub redirect: Option<Redirect>,
    pub pipe_out: Option<StdioBuf<std::process::ChildStdin>>,
    pub n_err: i32,
    pub writable_schema: bool,
    pub shell_flgs: u32,
    pub z_err_prefix: Option<String>,
    pub mode: Mode,
    pub mode_stack: Vec<Mode>,
    pub saved_modes: Vec<(String, Mode)>,
    pub aux: [AuxDb; 5],
    pub i_aux: usize,
    pub dot: DotCmdLine,
    pub outfile: String,
    pub bail_on_error: bool,
    pub stdin_is_interactive: bool,
    pub stdout_is_console: bool,
    pub stdout_tty_width: i32,
    pub argv0: String,
    pub prompts: [Option<String>; 2],
    /// What `expand_prompt()` reads, shared with the shell_prompt_test() SQL function.
    pub prompt_env: prompt::SharedPromptEnv,
    pub busy_timeout: i64,
    /// Shell-side copies of `sqlite3_db_config` booleans the core has no switch for (shown
    /// by `.dbconfig`; index = position in the `.dbconfig` list).
    pub dbcfg_shadow: [i32; dotcmd::DBCFG_LEN],
    /// Shell-side copies of `sqlite3_limit` values the core has no setting for.
    pub limits: [i32; 17],
    #[cfg(unix)]
    pub fsdir_max_length: std::sync::Arc<std::sync::atomic::AtomicI32>,
    pub exit_code: Option<i32>,
    /// `p->pLog`: where shellLog() writes the library's log messages (`.log`).
    pub log_out: std::sync::Arc<std::sync::Mutex<Option<TraceOut>>>,
    /// `p->out` for the SQL functions that write to it (see [`OutSink`])
    pub out_sink: std::sync::Arc<std::sync::Mutex<OutSink>>,
    /// State for `.progress` (`shell.c.in:434, 445-447`).
    pub progress_state: std::sync::Arc<std::sync::Mutex<ProgressState>>,
    /// True while a `.progress` handler is installed on the connection.
    pub has_progress_handler: bool,
    /// Active `.expert` analysis session (`p->expert`, `shell.c.in:422`).
    pub expert: Option<ExpertInfo>,
    /// What safeModeAuth() objected to while the current statement was prepared.
    pub safe_mode_violation: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    /// `.auth --deny GLOB` / `.auth --ignore GLOB` patterns (`shell.c.in:441-442`).
    pub z_auth_deny: Option<String>,
    pub z_auth_ignore: Option<String>,
    /// `nTestRun` / `nTestErr`: the `.check` commands run and failed.
    pub n_test_run: u32,
    pub n_test_err: u32,
    /// `zTestcase`: the name of the active `.testcase` (empty: none).
    pub z_testcase: String,
    /// The sink `p->out` is while a capture is active.
    pub capture_writer: CaptureWriter,
    /// `mIf`: mask of the `.if` levels whose condition is false.
    pub m_if: u32,
    /// `mElse`: an `.else` was seen at this level.
    pub m_else: u32,
    /// `mIfHasBeenTrue`: a true branch was seen in this if-elseif-else chain.
    pub m_if_has_been_true: u32,
    /// `nIfLevel`: the current number of `.if` levels.
    pub n_if_level: usize,
    /// `nIfAtStart`: the `.if` level at the start of the current script.
    pub n_if_at_start: usize,
    /// `lnIf[]` / `lnElse[]`: the line numbers starting an `.if` / its `.else`.
    pub ln_if: [i64; MX_IF],
    pub ln_else: [i64; MX_IF],
    /// What `capable('unsafe')` and `capable('unsafe-testing')` read: bit 0 is
    /// `p->bSafeMode`, bit 1 is `SHFLG_TestingMode`.
    /// `zEqpFile`: append the `.eqp` output to this file, if set.
    pub z_eqp_file: Option<String>,
    /// `bTestParse`: the undocumented --test-parse flag.
    pub b_test_parse: bool,
    pub capable_state: std::sync::Arc<std::sync::atomic::AtomicU8>,
}

/// `modeClamp16()`: clamp a user-supplied value into the range 0..32767.
pub fn mode_clamp16(x: i64) -> i16 {
    x.clamp(0, 0x7fff) as i16
}

/// `modeClamp32()`: clamp a user-supplied value into the range 0..2147483647.
pub fn mode_clamp32(x: i64) -> i32 {
    x.clamp(0, 0x7fff_ffff) as i32
}

/// `MX_IF`: maximum nested depth for `.if` statements.
pub const MX_IF: usize = 10;

/// Writes into `cli_output_capture`.
#[derive(Default)]
pub struct CaptureWriter;

impl Write for CaptureWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        capture_append(data);
        Ok(data.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl ShellState {
    /// Updates `b_safe_mode` and keeps bit 0 of `capable_state` in sync.
    pub fn set_safe_mode(&mut self, on: bool) {
        self.b_safe_mode = on;
        if on {
            self.capable_state.fetch_or(1, std::sync::atomic::Ordering::Relaxed);
        } else {
            self.capable_state.fetch_and(!1, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// `resumeSafeMode()` (shell.c.in:3286, trunk b11a745): restore safe mode after the one
    /// command that follows `.nonce`, removing unsafe features from any opened connections.
    pub fn resume_safe_mode(&mut self) {
        if self.b_safe_mode != self.b_safe_mode_persist {
            self.set_safe_mode(self.b_safe_mode_persist);
            self.disable_unsafe_features();
        }
    }

    /// `removeUnsafeFeatures()` (shell.c.in:3247, trunk b11a745): install `safeModeAuth`,
    /// remove unsafe functions (`fts3_tokenizer`, `readfile`, `writefile`, `lsmode`,
    /// `realpath`, `zipfile`, `tryeval`, `expire`) and modules (`fsdir`, `zipfile`), and
    /// reset the schema so already-connected virtual tables are disconnected.
    pub fn disable_unsafe_features(&mut self) {
        let violation_src = std::sync::Arc::clone(&self.safe_mode_violation);
        let dbs = self.db.iter().chain(self.aux.iter().filter_map(|a| a.db.as_ref()));
        for db in dbs {
            let violation = std::sync::Arc::clone(&violation_src);
            let _ = db.set_authorizer(Some(Box::new(move |op, _a1, a2, _a3, _a4| {
                if let Some(msg) = safe_mode_auth(op, a2) {
                    *violation.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(msg);
                }
                sqliters::AuthorizerResult::Ok
            })));
            for (name, n) in [
                ("fts3_tokenizer", 1),
                ("fts3_tokenizer", 2),
                ("readfile", 1),
                ("writefile", -1),
                ("lsmode", 1),
                ("realpath", 1),
                ("zipfile", -1),
                ("tryeval", -1),
                ("expire", 1),
                ("expire", 2),
            ] {
                let _ = db.unregister_scalar_function(name, n);
            }
            let _ = db.unregister_module("fsdir");
            let _ = db.unregister_module("zipfile");
            let b_writable = db.db_config_writable_schema(None);
            let _ = db.execute_batch("PRAGMA writable_schema=RESET");
            let _ = db.db_config_writable_schema(Some(b_writable));
        }
    }

    /// `p->out`.
    pub fn out(&mut self) -> &mut dyn Write {
        match &mut self.redirect {
            None if cli_output_capture().is_some() => &mut self.capture_writer,
            None => &mut self.stdout,
            Some(Redirect::File(f)) => f,
            Some(Redirect::Pipe(_)) => match &mut self.pipe_out {
                Some(w) => w,
                None => &mut self.stdout,
            },
            Some(Redirect::Null) => &mut self.stdout,
        }
    }

    /// Points [`Self::out_sink`] at the current `p->out`.
    pub fn sync_out_sink(&self) {
        let sink = match &self.redirect {
            None => OutSink::Stdout(self.stdout.handle()),
            Some(Redirect::File(f)) => OutSink::File(f.handle()),
            Some(Redirect::Pipe(_)) => match &self.pipe_out {
                Some(w) => OutSink::Pipe(w.handle()),
                None => OutSink::Stdout(self.stdout.handle()),
            },
            Some(Redirect::Null) => OutSink::Null,
        };
        *self.out_sink.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = sink;
    }

    pub fn out_bytes(&mut self, b: &[u8]) {
        if matches!(self.redirect, Some(Redirect::Null)) {
            return;
        }
        let _ = self.out().write_all(b);
    }

    pub fn outs(&mut self, s: &str) {
        self.out_bytes(s.as_bytes());
    }

    /// `cli_exit(rc)`: the captured output goes to stdout, then the process exits.
    pub fn cli_exit(&mut self, rc: i32) -> ! {
        if let Some(b) = capture_end() {
            let _ = self.stdout.write_all(&b);
        }
        let _ = self.stdout.flush();
        std::process::exit(rc)
    }

    /// `shell_out_of_memory()`.
    pub fn shell_out_of_memory(&mut self) -> ! {
        ceprint!("Error: out of memory\n");
        self.cli_exit(1)
    }

    /// `readHexDb()`: the database image in "dbtotxt" format read from the database file name,
    /// or else from the current input (whose line number advances); `None` after reporting an
    /// error.
    pub fn read_hex_db(&mut self) -> Option<Vec<u8>> {
        // (sqlite3_fgets(zLine, 1000, in): lines of at most 999 bytes)
        fn fgets(r: &mut dyn BufRead) -> Option<Vec<u8>> {
            let mut line = Vec::new();
            while line.len() < 999 {
                let Ok(buf) = r.fill_buf() else { break };
                if buf.is_empty() {
                    break;
                }
                let window = &buf[..buf.len().min(999 - line.len())];
                let n = window.iter().position(|&c| c == b'\n').map_or(window.len(), |i| i + 1);
                line.extend_from_slice(&window[..n]);
                r.consume(n);
                if line.ends_with(b"\n") {
                    break;
                }
            }
            if line.is_empty() { None } else { Some(line) }
        }
        let mut file_in: Option<BufReader<File>> = None;
        let mut n_line: i64;
        if let Some(name) = self.db_filename().map(str::to_owned) {
            match File::open(&name) {
                Ok(f) => file_in = Some(BufReader::new(f)),
                Err(_) => {
                    ceprintln!("cannot open \"{name}\" for reading");
                    return None;
                }
            }
            n_line = 0;
        } else {
            n_line = self.lineno;
        }
        let stdin = io::stdin();
        // (one lock of stdin at a time: the lock is not reentrant)
        let mut stdin_lock: Option<io::StdinLock<'_>> = None;
        let from_input = file_in.is_none();
        let r: &mut dyn BufRead = if let Some(f) = file_in.as_mut() {
            f
        } else if let Some(i) = self.input.as_mut() {
            i.as_mut()
        } else {
            stdin_lock.get_or_insert_with(|| stdin.lock())
        };
        let result = (|| {
            n_line += 1;
            let line = fgets(r)?;
            let mut v = [0i64; 2];
            if c_sscanf(&line, "| size %d pagesize %d", &mut v) != 2 {
                return None;
            }
            let (n, pgsz) = (v[0], v[1]);
            if n < 0 {
                return None;
            }
            if !(512..=65536).contains(&pgsz) || pgsz & (pgsz - 1) != 0 {
                ceprint!("invalid pagesize\n");
                return None;
            }
            let sz = (n + pgsz - 1) & !(pgsz - 1);
            Some(sz)
        })();
        let sz = match result {
            // (sqlite3_malloc64() refuses more than SQLITE_MAX_ALLOCATION_SIZE)
            Some(sz) if sz > 2_147_483_391 => {
                drop(file_in);
                self.shell_out_of_memory();
            }
            Some(sz) => sz,
            None => {
                if from_input {
                    let r: &mut dyn BufRead = if let Some(i) = self.input.as_mut() {
                        i.as_mut()
                    } else {
                        stdin_lock.get_or_insert_with(|| stdin.lock())
                    };
                    while let Some(line) = fgets(r) {
                        n_line += 1;
                        if line.starts_with(b"| end ") {
                            break;
                        }
                    }
                    self.lineno = n_line;
                }
                ceprintln!("Error on line {n_line} of --hexdb input");
                return None;
            }
        };
        let mut a = vec![0u8; sz as usize];
        let r: &mut dyn BufRead = if let Some(f) = file_in.as_mut() {
            f
        } else if let Some(i) = self.input.as_mut() {
            i.as_mut()
        } else {
            stdin_lock.get_or_insert_with(|| stdin.lock())
        };
        let mut i_offset: i64 = 0;
        n_line += 1;
        while let Some(line) = fgets(r) {
            let mut v = [0i64; 17];
            if c_sscanf(&line, "| page %d offset %d", &mut v) == 2 {
                i_offset = v[1];
            } else if line.starts_with(b"| end ") {
                break;
            } else if c_sscanf(&line, "| %d: %x %x %x %x %x %x %x %x %x %x %x %x %x %x %x %x", &mut v) == 17 {
                let i_off = i_offset + v[0];
                if i_off >= 0 && i_off + 16 <= sz {
                    for ii in 0..16 {
                        a[(i_off as usize) + ii] = (v[ii + 1] & 0xff) as u8;
                    }
                }
            }
            n_line += 1;
        }
        if from_input {
            self.lineno = n_line;
        }
        Some(a)
    }

    /// `sqlite3_fgets(zLine, 2000, p->in)`: the next raw line of input with its newline (at
    /// most 1999 bytes), `None` at the end of the input.
    pub fn read_raw_input_line(&mut self) -> Option<Vec<u8>> {
        let r = self.input.as_mut()?;
        let mut line = Vec::new();
        while line.len() < 1999 {
            let Ok(buf) = r.fill_buf() else { break };
            if buf.is_empty() {
                break;
            }
            let room = 1999 - line.len();
            let window = &buf[..buf.len().min(room)];
            let n = window.iter().position(|&c| c == b'\n').map_or(window.len(), |i| i + 1);
            line.extend_from_slice(&window[..n]);
            r.consume(n);
            if line.ends_with(b"\n") {
                break;
            }
        }
        if line.is_empty() { None } else { Some(line) }
    }

    /// `cli_printf(stdout, ...)`.
    pub fn stdouts(&mut self, s: &str) {
        if !capture_append(s.as_bytes()) {
            let _ = self.stdout.write_all(s.as_bytes());
        }
    }

    pub fn has_flag(&self, f: u32) -> bool {
        self.shell_flgs & f != 0
    }

    pub fn db(&self) -> &Connection {
        self.db.as_ref().expect("database is open")
    }

    /// `modeSetLimit()`: 0 on success.
    pub fn mode_set_limit(&mut self, z_arg: Option<&str>) -> bool {
        let k = match z_arg {
            None | Some("off") => 1,
            Some("on") => 0,
            Some(_) => -1,
        };
        if k == 0 {
            self.mode.spec.n_line_limit = DFLT_LINE_LIMIT;
            self.mode.spec.n_char_limit = DFLT_CHAR_LIMIT;
            self.mode.spec.n_title_limit = DFLT_TITLE_LIMIT;
        } else if k == 1 {
            self.mode.spec.n_line_limit = 0;
            self.mode.spec.n_char_limit = 0;
            self.mode.spec.n_title_limit = 0;
        } else {
            // sscanf(zArg, "%d,%d,%d", &L, &C, &T)
            let mut nums: Vec<i64> = Vec::new();
            let mut rest = z_arg.unwrap_or("");
            loop {
                let t = rest.trim_start();
                let b = t.as_bytes();
                let mut i = usize::from(!b.is_empty() && (b[0] == b'-' || b[0] == b'+'));
                let ds = i;
                while i < b.len() && b[i].is_ascii_digit() {
                    i += 1;
                }
                if i == ds {
                    break;
                }
                nums.push(t[..i].parse::<i64>().unwrap_or(i64::MAX));
                rest = &t[i..];
                if nums.len() == 3 || !rest.starts_with(',') {
                    break;
                }
                rest = &rest[1..];
            }
            if nums.len() < 2 || nums.iter().any(|&x| x < 0) {
                return true;
            }
            self.mode.spec.n_line_limit = mode_clamp16(nums[0]);
            self.mode.spec.n_char_limit = nums[1] as i32;
            if nums.len() == 3 {
                self.mode.spec.n_title_limit = mode_clamp16(nums[2]);
            }
        }
        false
    }

    /// `modeFree()`.
    pub fn mode_free(&mut self) {
        let auto_explain = self.mode.auto_explain;
        self.mode = Mode::default();
        self.mode.auto_explain = auto_explain;
    }

    /// `modeChange()`.
    pub fn mode_change(&mut self, e_mode: u8) {
        if usize::from(e_mode) < A_MODE_INFO.len() {
            let pi = mode_info(e_mode);
            let pm = &mut self.mode;
            pm.e_mode = e_mode;
            if pi.e_csep != 0 {
                pm.spec.z_column_sep = A_MODE_STR[usize::from(pi.e_csep)].map(str::to_owned);
            }
            if pi.e_rsep != 0 {
                pm.spec.z_row_sep = A_MODE_STR[usize::from(pi.e_rsep)].map(str::to_owned);
            }
            if pi.e_null != 0 {
                pm.spec.z_null = A_MODE_STR[usize::from(pi.e_null)].map(str::to_owned);
            }
            pm.spec.e_text = pi.e_text;
            pm.spec.e_blob = pi.e_blob;
            if pm.m_flags & MFLG_HDR == 0 {
                pm.spec.b_titles = pi.b_hdr;
            }
            pm.spec.e_title = pi.e_hdr;
            pm.spec.b_border = if pi.m_flg & 0x01 != 0 {
                QRF_NO
            } else {
                QRF_AUTO
            };
            if pi.m_flg & 0x02 != 0 {
                pm.spec.b_split_column = QRF_YES;
                pm.b_auto_screen_width = true;
            } else {
                pm.spec.b_split_column = QRF_NO;
            }
            pm.spec.b_row_count = if pi.m_flg & 0x04 != 0 {
                QRF_YES
            } else {
                QRF_NO
            };
        } else if e_mode >= MODE_USER && usize::from(e_mode - MODE_USER) < self.saved_modes.len() {
            self.mode = self.saved_modes[usize::from(e_mode - MODE_USER)].1.clone();
        } else if e_mode == MODE_BATCH {
            let m_flags = self.mode.m_flags;
            self.mode_free();
            self.mode_change(MODE_LIST);
            self.mode_set_limit(Some("off"));
            self.mode.m_flags = m_flags;
        } else if e_mode == MODE_TTY {
            let m_flags = self.mode.m_flags;
            self.mode_free();
            self.mode_change(MODE_QBOX);
            self.mode.b_auto_screen_width = true;
            self.mode.spec.e_text = QRF_TEXT_RELAXED;
            self.mode.spec.n_char_limit = DFLT_CHAR_LIMIT;
            self.mode.spec.n_line_limit = DFLT_LINE_LIMIT;
            self.mode.spec.b_text_jsonb = QRF_YES;
            self.mode.spec.n_title_limit = DFLT_TITLE_LIMIT;
            self.mode.spec.n_multi_insert = DFLT_MULTI_INSERT;
            self.mode.m_flags = m_flags;
        }
    }

    /// `modeDefault()`.
    fn mode_default(&mut self) {
        self.mode.auto_explain = 1;
        if self.stdin_is_interactive || self.stdout_is_console {
            self.mode_change(MODE_TTY);
        } else {
            self.mode_change(MODE_BATCH);
        }
    }

    /// `modeFind()`.
    pub fn mode_find(&self, name: &str) -> i32 {
        if let Some(i) = A_MODE_INFO.iter().position(|m| m.name == name) {
            return i as i32;
        }
        if let Some(i) = self.saved_modes.iter().position(|m| m.0 == name) {
            return i as i32 + i32::from(MODE_USER);
        }
        match name {
            "batch" => i32::from(MODE_BATCH),
            "tty" => i32::from(MODE_TTY),
            _ => -1,
        }
    }

    pub fn mode_push(&mut self) {
        self.mode_stack.push(self.mode.clone());
    }

    pub fn mode_pop(&mut self) {
        if let Some(m) = self.mode_stack.pop() {
            self.mode = m;
        }
    }

    /// `shellErrorLocation()`.
    pub fn error_location(&self) -> String {
        if let Some(p) = &self.z_err_prefix {
            p.clone()
        } else {
            match self.z_in_file.as_deref() {
                None | Some("<stdin>") => format!("line {}:", self.lineno),
                Some(f) => format!("{f}:{}:", self.lineno),
            }
        }
    }

    /// `dotCmdError()`.
    pub fn dot_cmd_error(&mut self, i_arg: usize, z_brief: Option<&str>, z_detail: Option<&str>) {
        let loc = self.error_location();
        if let Some(brief) = z_brief
            && i_arg < self.dot.n_arg
        {
            let i = self.dot.ai_ofst[i_arg];
            let n_prompt = brief.len() + 5;
            ceprintln!("{loc} {}", self.dot.z_orig);
            if i > n_prompt {
                ceprintln!("{loc} {:w$}{brief} ---^", "", w = 1 + i - n_prompt);
            } else {
                ceprintln!("{loc} {:i$}^--- {brief}", "");
            }
        }
        if let Some(d) = z_detail {
            ceprintln!("{loc} {d}");
        }
    }

    /// The safe-mode violation the authorizer saw while the last statement was prepared,
    /// cleared.
    pub fn take_safe_mode_violation(&self) -> Option<String> {
        if !self.b_safe_mode {
            return None;
        }
        self.safe_mode_violation.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take()
    }

    /// `failIfSafeMode()`: prints the message and returns true when the shell must exit(1).
    pub fn fail_if_safe_mode(&mut self, msg: &str) -> bool {
        if self.b_safe_mode {
            let loc = self.error_location();
            ceprintln!("{loc} {msg}");
            self.exit_code = Some(1);
            return true;
        }
        false
    }

    /// `shellScreenWidth()`.
    pub fn screen_width(&self) -> i32 {
        if self.stdout_tty_width > 0 {
            return self.stdout_tty_width;
        }
        if let Ok(c) = env::var("COLUMNS")
            && let Ok(n) = c.trim().parse::<i32>()
            && n > 0
        {
            return n;
        }
        80
    }

    /// `output_reset()`.
    pub fn output_reset(&mut self) {
        let _ = self.stdout.flush();
        match self.redirect.take() {
            Some(Redirect::Pipe(mut child)) => {
                if let Some(mut w) = self.pipe_out.take() {
                    let _ = w.flush();
                    drop(w);
                }
                let _ = child.wait();
            }
            Some(Redirect::File(mut f)) => {
                if self.mode.e_mode == MODE_WWW {
                    let _ = f.write_all(b"</PRE></BODY></HTML>\n");
                }
                let _ = f.flush();
            }
            Some(Redirect::Null) | None => {
                if self.mode.e_mode == MODE_WWW {
                    self.stdouts("</PRE></BODY></HTML>\n");
                }
            }
        }
        self.outfile.clear();
        capture_end();
        self.sync_out_sink();
    }

    /// Copies into `prompt_env` the state `expand_prompt()` reads.
    pub fn sync_prompt_env(&self) {
        let mut env = self.prompt_env.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        env.prompts.clone_from(&self.prompts);
        env.aux_filename = self.db_filename().map(str::to_owned);
        env.aux_m_flgs = 0;
        env.delimit_nonprint = false;
        env.db_open = self.db.is_some();
        if let Some(db) = &self.db {
            env.autocommit = db.is_autocommit();
            env.readonly = db.db_readonly("main");
            env.db_filename = db.db_filename("main").map(|f| f.to_string_lossy().into_owned());
        } else {
            env.autocommit = true;
            env.readonly = -1;
            env.db_filename = None;
        }
    }

    /// `prompt_string(p, bContinue)` with the current state.
    pub fn prompt_string(&self, b_continue: bool) -> String {
        self.sync_prompt_env();
        let env = self.prompt_env.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        prompt::prompt_string(&env, b_continue)
    }

    /// The database file name of the active connection (`p->pAuxDb->zDbFilename`).
    pub fn db_filename(&self) -> Option<&str> {
        self.aux[self.i_aux].z_db_filename.as_deref()
    }

    /// `open_db()`. With `keep_alive` an open failure falls back to an in-memory database;
    /// otherwise the shell exits (returns false with `exit_code` set).
    pub fn open_db(&mut self, keep_alive: bool) -> bool {
        self.open_db_with_flags(keep_alive, false)
    }

    /// `open_db(p, openFlags)` (`shell.c.in:5725`): `prefer_zip` corresponds to `OPEN_DB_ZIPFILE`.
    pub fn open_db_with_flags(&mut self, keep_alive: bool, prefer_zip: bool) -> bool {
        if self.db.is_none() {
            let mut name = self.db_filename().map(str::to_owned);
            if let Some(n) = &name
                && n.starts_with("~/")
                && !std::path::Path::new(n).exists()
                && let Ok(home) = env::var("HOME")
                && !home.is_empty()
            {
                name = Some(format!("{home}{}", &n[1..]));
            }
            if self.open_kind == SHELL_OPEN_UNSPEC && !self.open_deserialize && !self.open_hexdb {
                if name.as_deref().is_none_or(str::is_empty) {
                    self.open_kind = SHELL_OPEN_NORMAL;
                } else if let Some(n) = name.as_deref() {
                    self.open_kind = deduce_database_type(n, prefer_zip);
                }
            }
            if !self.open_flags_set {
                self.open_create = true;
                self.open_readonly = false;
                self.open_flags_set = true;
            }
            let res = if self.open_hexdb {
                // sqlite3_open(0, &p->db), then the "dbtotxt" image is deserialized into it
                let res = Connection::open_in_memory_with_options(cli_open_options());
                if let Ok(c) = &res
                    && let Some(data) = self.read_hex_db()
                {
                    if let Err(e) = c.deserialize(&data, self.open_readonly) {
                        ceprintln!("Error: sqlite3_deserialize() returns {}", e.code as i32);
                    }
                    if self.sz_max > 0 {
                        let _ = c.file_control_size_limit("main", self.sz_max);
                    }
                }
                res
            } else if self.open_kind == SHELL_OPEN_ZIPFILE {
                // shell.c.in:5774: SHELL_OPEN_ZIPFILE opens :memory: and creates `zip` vtab below.
                Connection::open_in_memory_with_options(cli_open_options())
            } else {
                let append = self.open_kind == SHELL_OPEN_APPENDVFS;
                open_connection(
                    name.as_deref(),
                    self.open_readonly,
                    self.open_create,
                    self.open_nofollow,
                    self.open_deserialize,
                    append,
                    self.sz_max,
                )
            };
            match res {
                Ok(c) => self.db = Some(c),
                Err(e) => {
                    // sqlite3_errmsg() of a failed open is the text of the result code, except
                    // that sqlite3ParseUri() failures (SQLITE_ERROR: "no such vfs: X",
                    // "invalid uri authority: X") keep their own message (main.c openDatabase,
                    // sqlite3ErrorWithMsg(db, rc, "%s", zErrMsg)).
                    let msg = match e.code {
                        sqliters::ErrorCode::NoMem
                        | sqliters::ErrorCode::NotADb
                        | sqliters::ErrorCode::Error
                        | sqliters::ErrorCode::Misuse => e.message.clone(),
                        _ => "unable to open database file".to_owned(),
                    };
                    ceprintln!(
                        "Error: unable to open database \"{}\": {}",
                        name.as_deref().unwrap_or(""),
                        msg
                    );
                    if !keep_alive {
                        self.exit_code = Some(1);
                        return false;
                    }
                    match Connection::open_in_memory_with_options(cli_open_options()) {
                        Ok(c) => {
                            ceprintln!(
                                "Notice: using substitute in-memory database instead of \"{}\"",
                                name.as_deref().unwrap_or("")
                            );
                            self.db = Some(c);
                        }
                        Err(_) => {
                            ceprintln!("Also: unable to open substitute in-memory database.");
                            self.exit_code = Some(1);
                            return false;
                        }
                    }
                }
            }
            let testmode_on = self.has_flag(SHFLG_TESTING_MODE);
            if let Some(db) = &self.db {
                // shell.c.in:5236–5238: these collations belong to each shell DB.
                let _ = db.register_collation("uint", collations::uint);
                let _ = sqliters::core::misc_ext::sha::register_sha(db);
                let _ = sqliters::core::misc_ext::sha::register_sha_query(db);
                let _ = sqliters::core::misc_ext::diskused::register_diskused(db);
                let _ = sqliters::core::misc_ext::stmtrand::register_stmtrand(db);
                // func.c:3607 (SQLITE_ENABLE_PERCENTILE, enabled in standard CLI build):
                let _ = db.register_percentile_functions();
                self.capable_state.store(
                    u8::from(self.b_safe_mode) | (u8::from(testmode_on) << 1),
                    std::sync::atomic::Ordering::Relaxed,
                );
                let _ = shell_funcs::register_capable(db, std::sync::Arc::clone(&self.capable_state));
                let _ = shell_funcs::register_shell_funcs(db);
                let _ = shell_funcs::register_dualrep(db);
                let _ = shell_funcs::register_prompt_test(db, std::sync::Arc::clone(&self.prompt_env));
                let _ = dotcmd::register_schema_helpers(
                    db,
                    std::sync::Arc::clone(&self.out_sink),
                    std::sync::Arc::clone(&self.schema_unsafe),
                );
                #[cfg(unix)]
                let _ = shell_funcs::register_edit(
                    db,
                    std::sync::Arc::clone(&self.capable_state),
                    std::sync::Arc::clone(&self.safe_mode_violation),
                );
                let _ = sqliters::core::misc_ext::decimal::register_decimal(db);
                let _ = sqliters::core::misc_ext::basexx::register_basexx(db);
                let _ = sqliters::core::misc_ext::regexp::register_regexp(db);
                let _ = sqliters::core::misc_ext::ieee754::register_ieee754(db);
                let _ = db.register_module(std::sync::Arc::new(sqliters::ext::GenerateSeriesModule));
                if !self.b_safe_mode {
                    let _ = shell_funcs::register_tryeval(db);
                } else {
                    // shell.c.in:5703 (trunk b11a745): remove fts3_tokenizer() in safe mode.
                    let _ = db.unregister_scalar_function("fts3_tokenizer", 1);
                    let _ = db.unregister_scalar_function("fts3_tokenizer", 2);
                }
                #[cfg(unix)]
                if !self.b_safe_mode {
                    let _ = sqliters::core::misc_ext::fileio::register_fileio_functions(db);
                    let _ = db.register_module(std::sync::Arc::new(fsdir::FsDirModule::new(std::sync::Arc::clone(&self.fsdir_max_length))));
                    let _ = sqliters::core::misc_ext::zipfile::register_zipfile(db);
                    let _ = sqliters::core::misc_ext::sqlar::register_sqlar(db);
                }
                let _ = db.register_module(std::sync::Arc::new(completion::CompletionModule));
                if self.open_kind == SHELL_OPEN_ZIPFILE {
                    // shell.c.in:5917-5922
                    let sql = format!(
                        "CREATE VIRTUAL TABLE zip USING zipfile({});",
                        archive::sql_quote_opt(name.as_deref())
                    );
                    let _ = db.execute(&sql);
                }
                let _ = db.set_trusted_schema(testmode_on);
                let _ = db.db_config_defensive(Some(!testmode_on));
                let _ = db.db_config_stmt_scanstatus(Some(self.mode.scanstats_on != 0));
                if self.busy_timeout > 0 {
                    let _ = db.busy_timeout(self.busy_timeout as u64);
                }
                if self.b_safe_mode_persist {
                    // sqlite3_set_authorizer(p->db, safeModeAuth, p)
                    let violation = std::sync::Arc::clone(&self.safe_mode_violation);
                    let _ = db.set_authorizer(Some(Box::new(move |op, _a1, a2, _a3, _a4| {
                        if let Some(msg) = safe_mode_auth(op, a2) {
                            *violation.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(msg);
                        }
                        sqliters::AuthorizerResult::Ok
                    })));
                }
            }
            self.dbcfg_shadow = dotcmd::DBCFG_DEFAULTS;
            self.limits = dotcmd::LIMIT_DEFAULTS;
            #[cfg(unix)]
            self.fsdir_max_length.store(self.limits[0], std::sync::atomic::Ordering::Relaxed);
        }
        true
    }
}

/// `deduceDatabaseType()` (`shell.c.in:5434-5474`): deduce whether `name` is an ordinary SQLite
/// database, an `apndvfs` appended database, or a ZIP archive.
pub(crate) fn deduce_database_type(name: &str, dflt_zip: bool) -> u8 {
    use std::io::{Read, Seek, SeekFrom};
    let is_zip_ext = |s: &str| {
        s.len() >= 4 && s[s.len() - 4..].eq_ignore_ascii_case(".zip")
    };
    let by_name = || {
        if dflt_zip && is_zip_ext(name) {
            SHELL_OPEN_ZIPFILE
        } else {
            SHELL_OPEN_NORMAL
        }
    };
    if !std::path::Path::new(name).exists() {
        return by_name();
    }
    let Ok(mut f) = File::open(name) else {
        return by_name();
    };
    let mut hdr = [0u8; 16];
    if f.read_exact(&mut hdr).is_ok() && &hdr == b"SQLite format 3\0" {
        return SHELL_OPEN_NORMAL;
    }
    let mut mark = [0u8; 25];
    if f.seek(SeekFrom::End(-25)).is_ok()
        && f.read_exact(&mut mark).is_ok()
        && &mark[..17] == b"Start-Of-SQLite3-"
    {
        return SHELL_OPEN_APPENDVFS;
    }
    let mut eocd = [0u8; 22];
    if f.seek(SeekFrom::End(-22)).is_ok() && f.read_exact(&mut eocd).is_ok() {
        if eocd[0] == 0x50 && eocd[1] == 0x4b && eocd[2] == 0x05 && eocd[3] == 0x06 {
            return SHELL_OPEN_ZIPFILE;
        }
    } else if dflt_zip && is_zip_ext(name) {
        return SHELL_OPEN_ZIPFILE;
    }
    SHELL_OPEN_UNSPEC
}

/// `shell.c.in:15171`: `sqlite3_config(SQLITE_CONFIG_URI, 1)` enables URI filenames for every
/// connection opened by the shell, including `:memory:` and private temporary databases.
pub(crate) fn cli_open_options() -> sqliters::ConnectionOpenOptions {
    sqliters::ConnectionOpenOptions {
        uri: true,
        ..sqliters::ConnectionOpenOptions::default()
    }
}

/// `sqlite3_open_v2()` for the shell: `None` / "" = private temporary database, ":memory:" =
/// in-memory database, anything else a file (or a `file:` URI).
pub(crate) fn open_connection(
    name: Option<&str>,
    readonly: bool,
    create: bool,
    nofollow: bool,
    deserialize: bool,
    append: bool,
    sz_max: i64,
) -> sqliters::Result<Connection> {
    match name {
        None | Some("") => Connection::open_private_temporary_with_options(cli_open_options()),
        Some(":memory:") => Connection::open_in_memory_with_options(cli_open_options()),
        Some(path) => {
            if deserialize {
                let c = Connection::open_in_memory_with_options(cli_open_options())?;
                // readFile() failure: the connection stays an empty database.
                if let Ok(data) = std::fs::read(path)
                {
                    if let Err(e) = c.deserialize(&data, readonly) {
                        ceprintln!("Error: sqlite3_deserialize() returns {}", e.code as i32);
                    }
                    if sz_max > 0 {
                        let _ = c.file_control_size_limit("main", sz_max);
                    }
                }
                return Ok(c);
            }
            if append {
                // sqlite3_open_v2(zDbFilename, &p->db, p->openFlags, "apndvfs")
                let flags = if readonly {
                    OpenFlags::READONLY
                } else if create {
                    OpenFlags(OpenFlags::READWRITE.0 | OpenFlags::CREATE.0)
                } else {
                    OpenFlags::READWRITE
                };
                let flags = OpenFlags(flags.0 | OpenFlags::URI.0);
                let disk: std::sync::Arc<dyn sqliters::Vfs> = std::sync::Arc::new(sqliters::OsVfs::new());
                let vfs: std::sync::Arc<dyn sqliters::Vfs> =
                    std::sync::Arc::new(sqliters::vfs::appendvfs::AppendVfs::new(disk));
                return Connection::open_with_vfs(vfs, Some(std::path::Path::new(path)), flags);
            }
            let mut flags = if readonly {
                OpenFlags::READONLY
            } else if create {
                OpenFlags(OpenFlags::READWRITE.0 | OpenFlags::CREATE.0)
            } else {
                OpenFlags::READWRITE
            };
            flags = OpenFlags(flags.0 | OpenFlags::URI.0);
            if nofollow {
                flags = OpenFlags(flags.0 | OpenFlags::NOFOLLOW.0);
            }
            if let Some(default_vfs) = sqliters::vfs::vfs_find(None) {
                Connection::open_with_vfs(default_vfs, Some(std::path::Path::new(path)), flags)
            } else {
                Connection::open_with_flags(path, flags)
            }
        }
    }
}

/// The part of sscanf() readHexDb() uses: literal characters, white space (any amount,
/// including none), `%d` and `%x` (an int, as glibc stores a long into it). Returns the number
/// of conversions made before the first mismatch.
fn c_sscanf(input: &[u8], fmt: &str, out: &mut [i64]) -> usize {
    let mut i = 0usize;
    let mut n = 0usize;
    let f = fmt.as_bytes();
    let mut k = 0usize;
    while k < f.len() {
        let c = f[k];
        if c.is_ascii_whitespace() {
            while i < input.len() && input[i].is_ascii_whitespace() {
                i += 1;
            }
            k += 1;
        } else if c == b'%' && k + 1 < f.len() {
            let radix = if f[k + 1] == b'x' { 16 } else { 10 };
            k += 2;
            while i < input.len() && input[i].is_ascii_whitespace() {
                i += 1;
            }
            let start = i;
            let neg = i < input.len() && input[i] == b'-';
            if i < input.len() && (input[i] == b'-' || input[i] == b'+') {
                i += 1;
            }
            if radix == 16 && i + 1 < input.len() && input[i] == b'0' && (input[i + 1] | 0x20) == b'x'
                && input.get(i + 2).is_some_and(u8::is_ascii_hexdigit)
            {
                i += 2;
            }
            let digits_start = i;
            let mut val: i64 = 0;
            while i < input.len() && (input[i] as char).is_digit(radix) {
                val = val.saturating_mul(i64::from(radix)).saturating_add(i64::from((input[i] as char).to_digit(radix).unwrap_or(0)));
                i += 1;
            }
            if i == digits_start {
                let _ = start;
                return n;
            }
            let val = if neg { val.saturating_neg() } else { val };
            out[n] = i64::from(val as i32);
            n += 1;
            if n == out.len() {
                return n;
            }
        } else {
            if i >= input.len() || input[i] != c {
                return n;
            }
            i += 1;
            k += 1;
        }
    }
    n
}

/// `line_is_all_whitespace()`.
fn line_is_all_whitespace(z: &[u8]) -> bool {
    let at = |i: usize| z.get(i).copied().unwrap_or(0);
    let mut i = 0usize;
    while at(i) != 0 {
        let c = at(i);
        if is_space(c) {
            i += 1;
            continue;
        }
        if c == b'/' && at(i + 1) == b'*' {
            i += 2;
            while at(i) != 0 && (at(i) != b'*' || at(i + 1) != b'/') {
                i += 1;
            }
            if at(i) == 0 {
                return false;
            }
            i += 2;
            continue;
        }
        if c == b'-' && at(i + 1) == b'-' {
            i += 2;
            while at(i) != 0 && at(i) != b'\n' {
                i += 1;
            }
            if at(i) == 0 {
                return true;
            }
            i += 1;
            continue;
        }
        return false;
    }
    true
}

/// C `isspace()` in the "C" locale.
pub fn is_space(c: u8) -> bool {
    matches!(c, b' ' | 9..=13)
}

/// `sqlite3_complete()`: true if `z` ends in one or more complete statements.
pub fn sqlite3_complete(z: &[u8]) -> bool {
    sqlite3_incomplete(z) == 0
}

/// `sqlite3_incomplete()` (complete.c of 3.54.1): 0 when `z` is one or more complete
/// statements, `SQLITE_EMPTY` (16) when it holds nothing, otherwise a description of what is
/// missing: bits 0-7 = 1, bits 8-15 = what ends the statement (1 `;`, 2 `END;`, 3 `;END;`),
/// bits 16-23 = the unmatched structure character, bits 32.. = open parentheses.
pub fn sqlite3_incomplete(z: &[u8]) -> i64 {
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
    // (A C string ends at its first NUL.)
    let z = if z.contains(&0) {
        crate::qrf::cstr(z)
    } else {
        z
    };
    let n = z.len();
    let id_char = |c: u8| c.is_ascii_alphanumeric() || c == b'_' || c == b'$' || c >= 0x80;
    let mut state = 0u8;
    let mut pending = 0u8;
    let mut n_paren: i32 = 0;
    let mut i = 0usize;
    'outer: while i < n {
        // In the states NORMAL (2) and TRIGGER (5) every token but a semicolon leaves the
        // state as it is, so only the bytes that start something to skip or to count matter.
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
            // complete.c:262-292 (trunk d26214a): Tcl-style variables ($a(...), ::)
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
                // complete.c:307 (trunk d26214a): UTF-8 BOM is white space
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

/// Incremental statement-completion scanner matching `sqlite3_incomplete()` / `line_is_complete()`
/// (`complete.c`) across lines so multi-line SQL avoids quadratic rescanning and single-line
/// statements execute directly without copying into a scratch buffer.
#[derive(Default)]
struct IncompleteScanner {
    state: u8,
    pending: u8,
    saw_nul: bool,
    has_semi: bool,
}

impl IncompleteScanner {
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

    fn reset(&mut self) {
        self.state = 0;
        self.pending = 0;
        self.saw_nul = false;
        self.has_semi = false;
    }

    fn feed_line(&mut self, line: &[u8], prepend_newline: bool) {
        if self.saw_nul {
            return;
        }
        if prepend_newline {
            if self.pending == b'-' {
                self.pending = 0;
                self.state = Self::TRANS[usize::from(self.state)][1];
            } else if self.pending == 0 {
                self.state = Self::TRANS[usize::from(self.state)][1];
            }
        }
        let z = match line.iter().position(|&b| b == 0) {
            Some(pos) => {
                self.saw_nul = true;
                &line[..pos]
            }
            None => line,
        };
        let n = z.len();
        let mut i = 0usize;
        if self.pending != 0 {
            match self.pending {
                b'/' => {
                    while i < n && (z[i] != b'*' || i + 1 >= n || z[i + 1] != b'/') {
                        i += 1;
                    }
                    if i >= n {
                        return;
                    }
                    i += 2;
                    self.pending = 0;
                    self.state = Self::TRANS[usize::from(self.state)][1];
                }
                b'-' => {
                    while i < n && z[i] != b'\n' {
                        i += 1;
                    }
                    if i >= n {
                        return;
                    }
                    i += 1;
                    self.pending = 0;
                    self.state = Self::TRANS[usize::from(self.state)][1];
                }
                b']' => {
                    while i < n && z[i] != b']' {
                        i += 1;
                    }
                    if i >= n {
                        return;
                    }
                    i += 1;
                    self.pending = 0;
                    self.state = Self::TRANS[usize::from(self.state)][2];
                }
                delim => {
                    while i < n && z[i] != delim {
                        i += 1;
                    }
                    if i >= n {
                        return;
                    }
                    i += 1;
                    self.pending = 0;
                    self.state = Self::TRANS[usize::from(self.state)][2];
                }
            }
        }
        let id_char = |c: u8| c.is_ascii_alphanumeric() || c == b'_' || c == b'$' || c >= 0x80;
        'outer: while i < n {
            if self.state == 2 || self.state == 5 {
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
                b';' => {
                    self.has_semi = true;
                    token = 0;
                }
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
                            self.pending = b'/';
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
                            self.pending = b'-';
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
                        self.pending = b']';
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
                        self.pending = c;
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
                b'(' | b')' => token = 2,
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
            self.state = Self::TRANS[usize::from(self.state)][token];
            i += 1;
        }
    }

    #[inline]
    fn is_complete_for_shell(&self) -> bool {
        (self.pending == 0 || self.pending == b'-') && (self.state == 0 || self.state == 1)
    }
}

/// `fgets()`: reads up to `max-1` bytes, stopping after a newline. `None` at end of file.
fn fgets(r: &mut dyn BufRead, max: usize) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    while out.len() + 1 < max {
        let buf = match r.fill_buf() {
            Ok(b) => b,
            Err(_) => break,
        };
        if buf.is_empty() {
            break;
        }
        let room = max - 1 - out.len();
        let take = buf.len().min(room);
        if let Some(p) = buf[..take].iter().position(|&c| c == b'\n') {
            out.extend_from_slice(&buf[..=p]);
            r.consume(p + 1);
            return Some(out);
        }
        out.extend_from_slice(&buf[..take]);
        r.consume(take);
    }
    if out.is_empty() { None } else { Some(out) }
}

/// `local_getline()` reusing the caller's `Vec<u8>` buffer to avoid per-line heap allocation.
pub fn local_getline_into(r: &mut dyn BufRead, z: &mut Vec<u8>) -> bool {
    z.clear();
    if let Ok(buf) = r.fill_buf()
        && let Some(pos) = buf
            .split(|&c| c == b'\n')
            .next()
            .map(<[u8]>::len)
            .filter(|&n| n < buf.len())
    {
        let line = &buf[..pos];
        if !line.contains(&0) {
            let end = if pos > 0 && line[pos - 1] == b'\r' {
                pos - 1
            } else {
                pos
            };
            z.extend_from_slice(&line[..end]);
            r.consume(pos + 1);
            return true;
        }
    }
    match local_getline(r) {
        Some(line) => {
            *z = line;
            true
        }
        None => false,
    }
}

/// `local_getline()`: one line of input without its line terminator (LF or CR LF). Like the C
/// function it works on C strings: a NUL in the input hides the rest of that read chunk.
pub fn local_getline(r: &mut dyn BufRead) -> Option<Vec<u8>> {
    // The common case: the whole line is in the reader's buffer and holds no NUL. Then the
    // chunked reads below produce exactly the line without its terminator.
    if let Ok(buf) = r.fill_buf()
        && let Some(pos) = buf
            .split(|&c| c == b'\n')
            .next()
            .map(<[u8]>::len)
            .filter(|&n| n < buf.len())
    {
        let line = &buf[..pos];
        if !line.contains(&0) {
            let end = if pos > 0 && line[pos - 1] == b'\r' {
                pos - 1
            } else {
                pos
            };
            let z = line[..end].to_vec();
            r.consume(pos + 1);
            return Some(z);
        }
    }
    let mut z: Vec<u8> = Vec::new();
    let mut n_line = 0usize;
    let mut n = 0usize;
    loop {
        if n + 100 > n_line {
            n_line = n_line * 2 + 100;
        }
        let Some(chunk) = fgets(r, n_line - n) else {
            if n == 0 {
                return None;
            }
            z.truncate(n);
            break;
        };
        z.truncate(n);
        let len = chunk.iter().position(|&c| c == 0).unwrap_or(chunk.len());
        z.extend_from_slice(&chunk[..len]);
        n += len;
        if n > 0 && z[n - 1] == b'\n' {
            n -= 1;
            if n > 0 && z[n - 1] == b'\r' {
                n -= 1;
            }
            z.truncate(n);
            break;
        }
    }
    Some(z)
}

/// `integerValue()`.
pub fn integer_value(z_arg: &str) -> i64 {
    const MULT: [(&str, u64); 9] = [
        ("KiB", 1024),
        ("MiB", 1024 * 1024),
        ("GiB", 1024 * 1024 * 1024),
        ("KB", 1000),
        ("MB", 1_000_000),
        ("GB", 1_000_000_000),
        ("K", 1000),
        ("M", 1_000_000),
        ("G", 1_000_000_000),
    ];
    let mut z = z_arg.as_bytes();
    let mut is_neg = false;
    if z.first() == Some(&b'-') {
        is_neg = true;
        z = &z[1..];
    } else if z.first() == Some(&b'+') {
        z = &z[1..];
    }
    let overflow = if is_neg { i64::MIN } else { i64::MAX };
    let mut v: u64 = 0;
    if z.len() >= 2 && z[0] == b'0' && z[1] == b'x' {
        z = &z[2..];
        while let Some(x) = z.first().and_then(|c| (*c as char).to_digit(16)) {
            if v > 0x0fff_ffff_ffff_ffff {
                return overflow;
            }
            v = (v << 4) + u64::from(x);
            z = &z[1..];
        }
    } else {
        while let Some(&c) = z.first() {
            if !c.is_ascii_digit() {
                break;
            }
            if v >= 922_337_203_685_477_580 && (v > 922_337_203_685_477_580 || c >= b'8') {
                return overflow;
            }
            v = v * 10 + u64::from(c - b'0');
            z = &z[1..];
        }
    }
    for (suffix, mult) in MULT {
        if z.eq_ignore_ascii_case(suffix.as_bytes()) {
            if 0x7fff_ffff_ffff_ffff / mult < v {
                return overflow;
            }
            v *= mult;
            break;
        }
    }
    if is_neg && v > 0x7fff_ffff_ffff_ffff {
        return overflow;
    }
    if is_neg {
        (v as i64).wrapping_neg()
    } else {
        v as i64
    }
}

/// `booleanValue()`.
pub fn boolean_value(z_arg: &str) -> i32 {
    let b = z_arg.as_bytes();
    let i = if b.len() >= 2 && b[0] == b'0' && b[1] == b'x' {
        2 + b[2..].iter().take_while(|c| c.is_ascii_hexdigit()).count()
    } else {
        b.iter().take_while(|c| c.is_ascii_digit()).count()
    };
    if i > 0 && i == b.len() {
        return (integer_value(z_arg) & 0xffff_ffff) as i32;
    }
    if z_arg.eq_ignore_ascii_case("on") || z_arg.eq_ignore_ascii_case("yes") {
        return 1;
    }
    if z_arg.eq_ignore_ascii_case("off") || z_arg.eq_ignore_ascii_case("no") {
        return 0;
    }
    ceprintln!("ERROR: Not a boolean value: \"{z_arg}\". Assuming \"no\".");
    0
}

/// `resolve_backslashes()`.
pub fn resolve_backslashes(z: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(z.len());
    let mut i = 0usize;
    while i < z.len() {
        let mut c = z[i];
        if c == b'\\' && i + 1 < z.len() {
            i += 1;
            c = z[i];
            match c {
                b'a' => c = 7,
                b'b' => c = 8,
                b't' => c = b'\t',
                b'n' => c = b'\n',
                b'v' => c = 0x0b,
                b'f' => c = 0x0c,
                b'r' => c = b'\r',
                b'x' => {
                    let mut nhd = 0usize;
                    let mut hv = 0u8;
                    while nhd < 2 {
                        let Some(d) = z.get(i + 1 + nhd).and_then(|x| (*x as char).to_digit(16))
                        else {
                            break;
                        };
                        hv = (hv << 4) | d as u8;
                        nhd += 1;
                    }
                    i += nhd;
                    c = hv;
                }
                b'0'..=b'7' => {
                    let mut v = u32::from(c - b'0');
                    if z.get(i + 1).is_some_and(|x| (b'0'..=b'7').contains(x)) {
                        i += 1;
                        v = (v << 3) + u32::from(z[i] - b'0');
                        if z.get(i + 1).is_some_and(|x| (b'0'..=b'7').contains(x)) {
                            i += 1;
                            v = (v << 3) + u32::from(z[i] - b'0');
                        }
                    }
                    c = v as u8;
                }
                _ => {}
            }
        }
        if c == 0 {
            // (The result is a C string.)
            break;
        }
        out.push(c);
        i += 1;
    }
    out
}

/// `output_c_string()` / `append_c_string()`.
pub fn c_string(z: &str) -> String {
    let mut out = String::from("\"");
    for ch in z.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\x0c' => out.push_str("\\f"),
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                out.push_str(&format!("\\{:03o}", c as u32))
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// A failed SQL "line" (`shell_exec`): the error, whether it came from preparing a statement,
/// and the SQL text that was being prepared (for the caret context).
pub struct ShellSqlError {
    pub err: SqliteError,
    pub in_prepare: bool,
    pub sql: String,
    /// The error has no message of its own (`save_err_msg(db, "stepping", ...)`): it is
    /// reported as "Runtime error".
    pub stepping: bool,
}

/// CPU times of this process in seconds (user, system), from /proc.
fn cpu_times() -> (f64, f64) {
    let Ok(s) = std::fs::read_to_string("/proc/self/stat") else {
        return (0.0, 0.0);
    };
    let Some(pos) = s.rfind(')') else {
        return (0.0, 0.0);
    };
    let f: Vec<&str> = s[pos + 1..].split_whitespace().collect();
    let tick = 100.0;
    let u = f.get(11).and_then(|x| x.parse::<f64>().ok()).unwrap_or(0.0) / tick;
    let sy = f.get(12).and_then(|x| x.parse::<f64>().ok()).unwrap_or(0.0) / tick;
    (u, sy)
}

/// `bind_prepared_stmt()`.
fn bind_prepared_stmt(p: &ShellState, stmt: &mut sqliters::Statement) {
    let n_var = stmt.parameter_count();
    if n_var == 0 {
        return;
    }
    let db = p.db();
    let mut names: Vec<Option<String>> = vec![None; n_var + 1];
    for (name, idx) in stmt.named_parameters() {
        if *idx <= n_var {
            names[*idx] = Some(name.clone());
        }
    }
    let have_table = db
        .prepare("SELECT key FROM temp.sqlite_parameters LIMIT 0")
        .map(|s| s.finalize())
        .is_ok();
    for i in 1..=n_var {
        let z_var = names[i].clone().unwrap_or_else(|| format!("?{i}"));
        let mut bound = false;
        if have_table
            && let Ok(Some(row)) = db.query_row(
                "SELECT value FROM temp.sqlite_parameters WHERE key=?1",
                &[Value::Text(z_var.clone())],
            )
            && let Some(v) = row.get(0)
        {
            let _ = stmt.bind(i, v.clone());
            bound = true;
        }
        if bound {
            continue;
        }
        let like = |pat: &str| sqliters::vdbe::sqlite_like_match(pat, &z_var, None);
        if like("_NAN") {
            let _ = stmt.bind(i, Value::Null);
        } else if like("_INF") {
            let _ = stmt.bind(i, Value::Real(f64::INFINITY));
        } else if let Some(rest) = z_var.strip_prefix("$int_") {
            let n: i64 = rest
                .bytes()
                .take_while(u8::is_ascii_digit)
                .fold(0i64, |a, c| {
                    a.wrapping_mul(10).wrapping_add(i64::from(c - b'0'))
                });
            let _ = stmt.bind(i, Value::Integer(i64::from(n as i32)));
        } else if let Some(rest) = z_var.strip_prefix("$text_") {
            let _ = stmt.bind(i, Value::Text(rest.to_owned()));
        } else if z_var == "$TIMER" {
            let _ = stmt.bind(i, Value::Real(p.prev_timer));
        } else {
            let _ = stmt.bind(i, Value::Null);
        }
    }
}

/// `shell_exec()`: runs every statement of `z_sql` and renders the results.
pub fn shell_exec(p: &mut ShellState, z_sql: &str) -> Result<(), ShellSqlError> {
    if p.stdin_is_interactive || z_sql.as_bytes().windows(6).any(|w| w.eq_ignore_ascii_case(b"prompt")) {
        p.sync_prompt_env();
    }
    // shell.c.in:4354-4357: while `.expert` is armed, feed the next SQL input to sqlite3expert
    // and emit the recommendation report (or cancel on error).
    if let Some(mut exp) = p.expert.take() {
        use sqliters::core::misc_ext::expert::{
            EXPERT_REPORT_CANDIDATES, EXPERT_REPORT_INDEXES, EXPERT_REPORT_PLAN, EXPERT_REPORT_SQL,
        };
        if let Err((code, msg)) = exp.expert.add_sql(z_sql) {
            return Err(ShellSqlError {
                err: SqliteError::new(code, msg),
                in_prepare: false,
                stepping: false,
                sql: z_sql.to_owned(),
            });
        }
        if let Err((code, msg)) = exp.expert.analyze() {
            return Err(ShellSqlError {
                err: SqliteError::new(
                    code,
                    msg.unwrap_or_else(|| code.as_str().to_owned()),
                ),
                in_prepare: false,
                stepping: false,
                sql: z_sql.to_owned(),
            });
        }
        let n_query = exp.expert.count();
        if exp.verbose {
            let z_cand = exp.expert.report(0, EXPERT_REPORT_CANDIDATES).unwrap_or("");
            p.outs("-- Candidates -----------------------------\n");
            p.outs(&format!("{z_cand}\n"));
        }
        for i in 0..n_query {
            let z_sql = exp.expert.report(i as i32, EXPERT_REPORT_SQL).unwrap_or("");
            let z_idx = exp
                .expert
                .report(i as i32, EXPERT_REPORT_INDEXES)
                .unwrap_or("(no new indexes)\n");
            let z_eqp = exp.expert.report(i as i32, EXPERT_REPORT_PLAN).unwrap_or("");
            if exp.verbose {
                p.outs(&format!(
                    "-- Query {} --------------------------------\n{z_sql}\n\n",
                    i + 1
                ));
            }
            p.outs(&format!("{z_idx}\n{z_eqp}\n"));
        }
        return Ok(());
    }
    let mut spec: Option<QrfSpec> = None;
    let e_style = mode_info(p.mode.e_mode).e_style;
    let mut z = z_sql;
    while !z.is_empty() {
        // SQLITE_LIMIT_SQL_LENGTH (`.limit sql_length`): the tokenizer of the C library gives
        // up once the tokens of a statement exceed it.
        let mx_sql = p.limits[1];
        let prep = if mx_sql < 1_000_000_000
            && sqliters::syntax::first_statement_end_offset(z) > mx_sql.max(0) as usize
        {
            Err(SqliteError::new(
                sqliters::ErrorCode::TooBig,
                "string or blob too big",
            ))
        } else {
            let _ = p.take_safe_mode_violation();
            p.db().prepare(z)
        };
        let mut stmt = match prep {
            Ok(s) => s,
            Err(err) => {
                return Err(ShellSqlError {
                    err,
                    in_prepare: true,
                    sql: z.to_owned(),
                    stepping: false,
                });
            }
        };
        let tail_len = stmt.tail().len();
        let cur_len = z.len();
        let stmt_sql = &z[..cur_len - tail_len];
        if stmt_sql.bytes().all(|c| is_space(c) || c == b';')
            || line_is_all_whitespace(stmt_sql.as_bytes())
        {
            // "this happens for a comment or white-space"
            let _ = stmt.finalize();
            z = &z[cur_len - tail_len..];
            z = z.trim_start_matches(|c: char| c.is_ascii() && is_space(c as u8));
            if tail_len == cur_len {
                break;
            }
            continue;
        }
        let is_explain = qrf::stmt_isexplain(stmt_sql);
        if let Some(msg) = p.take_safe_mode_violation()
            && p.b_safe_mode
        {
            // safeModeAuth(): failIfSafeMode() exits while the statement is prepared
            let _ = stmt.finalize();
            p.fail_if_safe_mode(&msg);
            return Ok(());
        }
        // (shell.c.in:4252-4290: "Show the EXPLAIN QUERY PLAN if .eqp is on": the statement itself
        // is switched with sqlite3_stmt_explain(), the parameters stay bound)
        if stmt.parameter_count() > 0 {
            bind_prepared_stmt(p, &mut stmt);
        }
        // Fast path for non-returning statements (INSERT/UPDATE/DELETE/DDL/BEGIN/COMMIT) when
        // neither `.eqp` nor a zero-column-emitting style (COUNT/STATS*/EQP/EXPLAIN/WWW) is
        // active: step directly without cloning `QrfSpec`.
        // Exclude `PRAGMA` statements because some (e.g. `PRAGMA journal_mode = WAL`) report 0
        // columns at prepare time yet yield a result row at step time.
        let is_pragma = stmt_sql
            .trim_start()
            .as_bytes()
            .get(..6)
            .is_some_and(|b| b.eq_ignore_ascii_case(b"pragma"));
        let rc = if stmt.column_count() == 0
            && !is_pragma
            && p.mode.auto_eqp == 0
            && is_explain == 0
            && p.mode.e_mode != MODE_WWW
            && !matches!(
                e_style,
                qrf::QRF_STYLE_COUNT
                    | qrf::QRF_STYLE_STATS
                    | qrf::QRF_STYLE_STATSEST
                    | qrf::QRF_STYLE_STATSVM
                    | qrf::QRF_STYLE_EQP
                    | qrf::QRF_STYLE_EXPLAIN
            )
        {
            let mut step_rc = Ok(());
            loop {
                match stmt.step() {
                    Ok(sqliters::StepResult::Row(_)) => {}
                    Ok(sqliters::StepResult::Done) => break,
                    Err(e) => {
                        step_rc = Err(e);
                        break;
                    }
                }
            }
            step_rc
        } else {
            let base_spec = spec.get_or_insert_with(|| {
                let mut s = p.mode.spec.clone();
                if p.mode.e_mode == MODE_INSERT && p.has_flag(SHFLG_PRESERVE_ROWID) {
                    s.b_titles = QRF_YES;
                }
                if p.mode.b_auto_screen_width {
                    s.n_screen_width = p.screen_width().min(i32::from(i16::MAX)) as i16;
                }
                if p.mode.m_flags & MFLG_CRLF != 0 && s.z_row_sep.as_deref() == Some("\r\n") {
                    // shell.c.in:4413 (trunk daf60c0): text-mode output already turns \n into \r\n.
                    s.z_row_sep = Some("\n".to_owned());
                }
                if s.e_blob == QRF_BLOB_AUTO
                    && e_style != qrf::QRF_STYLE_JSON
                    && e_style != qrf::QRF_STYLE_JOBJECT
                    && e_style != qrf::QRF_STYLE_INSERT
                    && e_style != qrf::QRF_STYLE_HTML
                {
                    s.e_blob = match s.e_text {
                        QRF_TEXT_RELAXED | QRF_TEXT_SQL => QRF_BLOB_SQL,
                        QRF_TEXT_JSON => QRF_BLOB_JSON,
                        _ => QRF_BLOB_TEXT,
                    };
                }
                s
            });
            if p.mode.auto_eqp != 0 && is_explain == 0 && p.dot.n_arg == 0 {
                let saved_timer = p.enable_timer;
                p.enable_timer = 0;
                let mut s2 = base_spec.clone();
                s2.e_style = QRF_STYLE_AUTO;
                let _ = stmt.reset();
                let _ = stmt.c_stmt_explain(2);
                let mut buf = Vec::new();
                let _ = qrf::format_query_result(&mut stmt, 2, &s2, &mut buf);
                eqp_write(p, &buf);
                if p.mode.auto_eqp >= 3 {
                    let _ = stmt.reset();
                    let _ = stmt.c_stmt_explain(1);
                    let mut buf = Vec::new();
                    let _ = qrf::format_query_result(&mut stmt, 1, &s2, &mut buf);
                    eqp_write(p, &buf);
                }
                let _ = stmt.reset();
                let _ = stmt.c_stmt_explain(0);
                p.enable_timer = saved_timer;
            }
            let mut s2 = base_spec.clone();
            if is_explain != 0 && p.mode.auto_explain != 0 {
                s2.e_style = if is_explain == 1 {
                    QRF_STYLE_EXPLAIN
                } else {
                    QRF_STYLE_EQP
                };
                run_qrf(p, &mut stmt, is_explain, &s2)
            } else if p.mode.e_mode == MODE_WWW {
                p.outs("</PRE>\n<TABLE border='1' cellspacing='0' cellpadding='2'>\n");
                s2.e_style = QRF_STYLE_HTML;
                let _ = run_qrf(p, &mut stmt, is_explain, &s2);
                p.outs("</TABLE>\n<PRE>");
                Ok(())
            } else {
                s2.e_style = e_style;
                run_qrf(p, &mut stmt, is_explain, &s2)
            }
        };
        if p.m_stats != 0 {
            dotcmd::display_stats(p, Some(&mut stmt));
        }
        if p.mode.scanstats_on != 0 {
            #[cfg(feature = "stmt-scanstatus")]
            {
                let _ = stmt.reset();
                render_scanstats(p, &stmt);
            }
            #[cfg(not(feature = "stmt-scanstatus"))]
            {
                // The scan-status styles are "not available in this build" of the C shell either:
                // the message goes to stderr and the SQL line fails with the connection's
                // (unset) error message.
                ceprintln!("Stats query failed: not available in this build");
                let _ = stmt.finalize();
                return Err(ShellSqlError {
                    err: SqliteError::new(sqliters::ErrorCode::Error, "not an error"),
                    in_prepare: false,
                    sql: String::new(),
                    stepping: true,
                });
            }
        }
        let fin = stmt.finalize();
        if let Some(msg) = p.take_safe_mode_violation()
            && p.b_safe_mode
        {
            // editFunc() (shell.c.in:2811, trunk b11a745): runtime failIfSafeMode() exit.
            p.fail_if_safe_mode(&msg);
            return Ok(());
        }
        if let Err(err) = rc.and(fin) {
            return Err(ShellSqlError {
                err,
                in_prepare: false,
                sql: String::new(),
                stepping: false,
            });
        }
        if tail_len == cur_len {
            break;
        }
        z = &z[cur_len - tail_len..];
        z = z.trim_start_matches(|c: char| c.is_ascii() && is_space(c as u8));
    }
    Ok(())
}

/// The `.eqp` output goes to `p->zEqpFile` (appended) when there is one, else to `p->out`.
#[cfg(feature = "stmt-scanstatus")]
fn qrf_approx_int64(out: &mut String, mut n: i64) {
    const SUFFIX: [char; 6] = ['K', 'M', 'G', 'T', 'P', 'E'];
    if n < 0 {
        n = if n == i64::MIN { i64::MAX } else { -n };
        out.push('-');
    }
    if n < 10_000 {
        use std::fmt::Write;
        let _ = write!(out, "{n:4} ");
        return;
    }
    if n >= 9_223_372_036_854_775_800 {
        use std::fmt::Write;
        let _ = write!(out, "{:.2}E", 1e-18 * (n as f64));
        return;
    }
    for i in 1..=18usize {
        n = (n + 5) / 10;
        if n < 10_000 {
            use std::fmt::Write;
            match i % 3 {
                0 => {
                    let _ = write!(out, "{}.{:02}", n / 1000, (n % 1000) / 10);
                }
                1 => {
                    let _ = write!(out, "{:2}.{}", n / 100, (n % 100) / 10);
                }
                _ => {
                    let _ = write!(out, "{:4}", n / 10);
                }
            }
            out.push(SUFFIX[i / 3]);
            break;
        }
    }
}

/// `.scanstats on|est` (`qrf.c:366-505`, `SQLITE_ENABLE_STMT_SCANSTATUS`).
#[cfg(feature = "stmt-scanstatus")]
fn render_scanstats(p: &mut ShellState, stmt: &sqliters::Statement) {
    use sqliters::core::{
        ScanStatusValue, SQLITE_SCANSTAT_COMPLEX, SQLITE_SCANSTAT_EST, SQLITE_SCANSTAT_EXPLAIN,
        SQLITE_SCANSTAT_NCYCLE, SQLITE_SCANSTAT_NLOOP, SQLITE_SCANSTAT_NVISIT,
        SQLITE_SCANSTAT_PARENTID, SQLITE_SCANSTAT_SELECTID,
    };
    if p.mode.scanstats_on == 3 {
        if !sqliters::types::bytecode_vtab_enabled() {
            ceprintln!("Stats query failed: not available in this build");
        }
        return;
    }
    let f = SQLITE_SCANSTAT_COMPLEX;
    let is_est = p.mode.scanstats_on == 2;

    let stats_height = |i_entry: i32| -> usize {
        let mut i_pid = match stmt.scanstatus_v2(i_entry, SQLITE_SCANSTAT_SELECTID, f) {
            Some(ScanStatusValue::Int32(v)) => v,
            _ => 0,
        };
        let mut ret = 1usize;
        let mut guard = 0usize;
        while i_pid != 0 && guard < 128 {
            guard += 1;
            let mut ii = 0i32;
            while let Some(ScanStatusValue::Int32(i_id)) =
                stmt.scanstatus_v2(ii, SQLITE_SCANSTAT_SELECTID, f)
            {
                if i_id == i_pid {
                    if let Some(ScanStatusValue::Int32(par)) =
                        stmt.scanstatus_v2(ii, SQLITE_SCANSTAT_PARENTID, f)
                    {
                        i_pid = par;
                    }
                    break;
                }
                ii += 1;
            }
            ret += 1;
        }
        ret
    };

    let mut n_width = 0usize;
    let mut i = 0i32;
    while let Some(ScanStatusValue::Text(z_opt)) = stmt.scanstatus_v2(i, SQLITE_SCANSTAT_EXPLAIN, f)
    {
        let n = z_opt.as_ref().map_or(0, String::len) + stats_height(i) * 3;
        if n > n_width {
            n_width = n;
        }
        i += 1;
    }
    if i == 0 {
        return;
    }
    n_width += 2;

    let n_total = match stmt.scanstatus_v2(-1, SQLITE_SCANSTAT_NCYCLE, f) {
        Some(ScanStatusValue::Int64(v)) => v,
        _ => 0,
    };

    let mut rows: Vec<(i32, i32, String)> = Vec::new();
    let mut prev_pid = -1i32;
    let mut r_est_cum = 1.0_f64;
    let mut i = 0i32;
    while let Some(ScanStatusValue::Text(zo_opt)) =
        stmt.scanstatus_v2(i, SQLITE_SCANSTAT_EXPLAIN, f)
    {
        let zo = zo_opt.unwrap_or_default();
        let i_pid = match stmt.scanstatus_v2(i, SQLITE_SCANSTAT_PARENTID, f) {
            Some(ScanStatusValue::Int32(v)) => v,
            _ => 0,
        };
        if i_pid != prev_pid {
            prev_pid = i_pid;
            r_est_cum = 1.0;
        }
        let r_est = match stmt.scanstatus_v2(i, SQLITE_SCANSTAT_EST, f) {
            Some(ScanStatusValue::Float(v)) => v,
            _ => 0.0,
        };
        r_est_cum *= r_est;
        let n_loop = match stmt.scanstatus_v2(i, SQLITE_SCANSTAT_NLOOP, f) {
            Some(ScanStatusValue::Int64(v)) => v,
            _ => -1,
        };
        let n_row = match stmt.scanstatus_v2(i, SQLITE_SCANSTAT_NVISIT, f) {
            Some(ScanStatusValue::Int64(v)) => v,
            _ => -1,
        };
        let n_cycle = match stmt.scanstatus_v2(i, SQLITE_SCANSTAT_NCYCLE, f) {
            Some(ScanStatusValue::Int64(v)) => v,
            _ => -1,
        };
        let i_id = match stmt.scanstatus_v2(i, SQLITE_SCANSTAT_SELECTID, f) {
            Some(ScanStatusValue::Int32(v)) => v,
            _ => 0,
        };
        if n_cycle >= 0 || n_loop >= 0 || n_row >= 0 {
            let mut stats = String::new();
            let mut n_sp = 0usize;
            if n_cycle >= 0 && n_total > 0 {
                qrf_approx_int64(&mut stats, n_cycle);
                use std::fmt::Write;
                let pct = ((100.0 * (n_cycle as f64)) + (n_total as f64) / 2.0) / (n_total as f64);
                let _ = write!(stats, " {pct:3.0}%");
                n_sp = 2;
            }
            if n_loop >= 0 {
                for _ in 0..n_sp {
                    stats.push(' ');
                }
                qrf_approx_int64(&mut stats, n_loop);
                n_sp = 2;
                if is_est {
                    stats.push_str("  ");
                    qrf_approx_int64(&mut stats, (r_est_cum / r_est) as i64);
                }
            }
            if n_row >= 0 {
                for _ in 0..n_sp {
                    stats.push(' ');
                }
                qrf_approx_int64(&mut stats, n_row);
                if is_est {
                    stats.push_str("  ");
                    qrf_approx_int64(&mut stats, r_est_cum as i64);
                }
            }
            let pad_w = n_width.saturating_sub(stats_height(i) * 3);
            let line = format!("{zo:<pad_w$} {stats}");
            rows.push((i_id, i_pid, line));
        } else {
            rows.push((i_id, i_pid, zo));
        }
        i += 1;
    }

    let mut out = String::new();
    if n_total > 0 {
        let n_sp = n_width.saturating_sub(2);
        let sp: String = " ".repeat(n_sp);
        if is_est {
            out.push_str(&sp);
            out.push_str("Cycles      Loops  (est)  Rows   (est)\n");
            out.push_str(&sp);
            out.push_str("----------  ------------  ------------\n");
        } else {
            out.push_str(&sp);
            out.push_str("Cycles      Loops  Rows \n");
            out.push_str(&sp);
            out.push_str("----------  -----  -----\n");
        }
        out.push_str("QUERY PLAN");
        for _ in 0..n_sp.saturating_sub(10) {
            out.push(' ');
        }
        qrf_approx_int64(&mut out, n_total);
        out.push_str(" 100%\n");
    } else {
        out.push_str("QUERY PLAN\n");
    }

    fn render_level(
        out: &mut String,
        rows: &[(i32, i32, String)],
        parent_id: i32,
        prefix: &str,
    ) {
        let children: Vec<usize> = rows
            .iter()
            .enumerate()
            .filter(|(_, (_, pid, _))| *pid == parent_id)
            .map(|(idx, _)| idx)
            .collect();
        for (pos, &idx) in children.iter().enumerate() {
            let has_next = pos + 1 < children.len();
            let (id, _, ref text) = rows[idx];
            out.push_str(prefix);
            out.push_str(if has_next { "|--" } else { "`--" });
            out.push_str(text);
            out.push('\n');
            if prefix.len() < 90 {
                let mut next_prefix = prefix.to_owned();
                next_prefix.push_str(if has_next { "|  " } else { "   " });
                render_level(out, rows, id, &next_prefix);
            }
        }
    }
    render_level(&mut out, &rows, 0, "");
    p.outs(&out);
}

fn eqp_write(p: &mut ShellState, buf: &[u8]) {
    if let Some(f) = p.z_eqp_file.clone() {
        match std::fs::OpenOptions::new().append(true).create(true).open(&f) {
            Ok(mut file) => {
                let _ = file.write_all(buf);
                return;
            }
            Err(_) => {
                p.stdouts(&format!("cannot open .eqp output file \"{f}\"\n"));
            }
        }
    }
    p.out_bytes(buf);
}

/// Runs the formatter with the shell's current output as the sink.
fn run_qrf(
    p: &mut ShellState,
    stmt: &mut sqliters::Statement,
    is_explain: u8,
    spec: &QrfSpec,
) -> Result<(), SqliteError> {
    if matches!(p.redirect, Some(Redirect::Null)) {
        let mut sink = io::sink();
        return qrf::format_query_result(stmt, is_explain, spec, &mut sink);
    }
    qrf::format_query_result(stmt, is_explain, spec, p.out())
}

/// `doAutoDetectRestore()`.
fn do_auto_detect_restore(p: &mut ShellState, z_sql: &str) {
    if p.e_restore_state >= 7 {
        return;
    }
    match p.e_restore_state {
        0 => {
            let expect = "PRAGMA foreign_keys=OFF;";
            p.e_restore_state = if !p.b_safe_mode && z_sql == expect {
                1
            } else {
                7
            };
        }
        1 => {
            let mut is_dump = false;
            if z_sql == "BEGIN TRANSACTION;" {
                is_dump = !matches!(
                    p.db().query_row("SELECT 1 FROM sqlite_schema LIMIT 1", &[]),
                    Ok(Some(_))
                );
            }
            if is_dump {
                let defense = p.db().db_config_defensive(None);
                let dqs_ddl = p.dbcfg_shadow[dotcmd::DBCFG_DQS_DDL] != 0;
                p.db().db_config_defensive(Some(false));
                p.dbcfg_shadow[dotcmd::DBCFG_DQS_DDL] = 1;
                p.e_restore_state = (if defense { 2 } else { 0 }) + (if dqs_ddl { 4 } else { 0 });
                if p.e_restore_state == 0 {
                    // (State 0 would restart the detection; C has the same quirk.)
                }
            } else {
                p.e_restore_state = 7;
            }
        }
        _ => {
            if p.db().is_autocommit() {
                if p.e_restore_state & 2 != 0 {
                    p.db().db_config_defensive(Some(true));
                }
                if p.e_restore_state & 4 != 0 {
                    p.dbcfg_shadow[dotcmd::DBCFG_DQS_DDL] = 0;
                }
                p.e_restore_state = 7;
            }
        }
    }
}

/// `runOneSqlLine()`: returns the number of errors (0 or 1).
pub fn run_one_sql_line(
    p: &mut ShellState,
    z_sql: &[u8],
    z_filename: Option<&str>,
    startline: i64,
) -> i32 {
    if !p.open_db(false) {
        return 1;
    }
    let owned;
    let bytes: &[u8] = if p.has_flag(SHFLG_BACKSLASH) {
        owned = resolve_backslashes(z_sql);
        &owned
    } else {
        z_sql
    };
    let sql_cow;
    let sql: &str = match std::str::from_utf8(bytes) {
        Ok(s) => s,
        Err(_) => {
            sql_cow = String::from_utf8_lossy(bytes);
            &sql_cow
        }
    };
    if p.has_progress_handler {
        // shell.c.in:14456 & 2316: reset per-statement progress count and record timeout start.
        let mut ps = p.progress_state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if ps.flg_progress & SHELL_PROGRESS_RESET != 0 {
            ps.n_progress = 0;
        }
        if ps.flg_progress & SHELL_PROGRESS_TMOUT != 0 {
            ps.start_time = Some(std::time::Instant::now());
        }
    }
    let timer = p.enable_timer != 0 && !p.b_test_parse;
    let (t0, cpu0) = if timer {
        (Some(std::time::Instant::now()), cpu_times())
    } else {
        (None, (0.0, 0.0))
    };
    let res = if p.b_test_parse {
        run_test_parse(p, sql.as_bytes());
        Ok(())
    } else {
        shell_exec(p, sql)
    };
    if p.enable_timer != 0
        && let Some(t0) = t0
    {
        let cpu1 = cpu_times();
        p.prev_timer = t0.elapsed().as_secs_f64();
        let line = format!(
            "Run Time: real {:.6} user {:.6} sys {:.6}\n",
            p.prev_timer,
            cpu1.0 - cpu0.0,
            cpu1.1 - cpu0.1
        );
        p.outs(&line);
        if p.enable_timer == 1 {
            p.enable_timer = 0;
        }
    }
    match res {
        Err(e) => {
            let kind = if e.in_prepare {
                "Parse error"
            } else if e.stepping {
                "Runtime error"
            } else {
                "Error"
            };
            let mut tail = e.err.message.clone();
            if e.in_prepare {
                let rc = e.err.code as i32;
                if rc > 1 {
                    tail.push_str(&format!(" ({rc})"));
                }
                // An error of C's code generator carries C's own answer (an offset, or
                // "none"): nothing is guessed for it.
                let offset = match e.err.offset {
                    Some(o) if o == sqliters::SqliteError::NO_OFFSET => None,
                    Some(o) => Some(o),
                    None => util::guess_error_offset(&e.sql, &e.err.message),
                };
                tail.push_str(&util::shell_error_context(&e.sql, offset));
            }
            let prefix = if z_filename.is_some() || !p.stdin_is_interactive {
                match z_filename {
                    Some("cmdline") => format!(
                        "{kind} in {} command line argument:",
                        util::ordinal(startline as usize)
                    ),
                    Some("<stdin>") => format!("{kind} near line {startline}:"),
                    Some(f) => format!("{kind} near line {startline} of {f}:"),
                    None => format!("{kind} near line {startline} of (null):"),
                }
            } else {
                format!("{kind}:")
            };
            ceprintln!("{prefix} {tail}");
            1
        }
        Ok(()) => {
            if p.has_flag(SHFLG_COUNT_CHANGES) {
                let line = format!(
                    "changes: {}   total_changes: {}\n",
                    p.db().changes(),
                    p.db().total_changes()
                );
                p.outs(&line);
            }
            do_auto_detect_restore(p, sql);
            0
        }
    }
}

/// `echo_group_input()`.
fn echo_group_input(p: &mut ShellState, z: &[u8]) {
    if p.mode.m_flags & MFLG_ECHO != 0 {
        // (.echo should not be captured by .testcase)
        let saved = capture_end();
        p.out_bytes(z);
        p.out_bytes(b"\n");
        let _ = p.out().flush();
        *cli_output_capture() = saved;
    }
}

/// `alwaysRun()`: true if `z_line` is a dot-command that is run even inside the false leg
/// of an `.if` (shell.c.in:14356).
fn always_run(z_line: &[u8]) -> bool {
    const AZ: [&[u8]; 6] = [b"if", b"elseif", b"else", b"endif", b"check", b"read"];
    AZ.iter().any(|w| {
        z_line.get(1..=w.len()) == Some(*w)
            && z_line.get(1 + w.len()).is_none_or(|&c| is_space(c) || c == 0)
    })
}

/// `process_input()`: reads `p.input` to its end. Returns true when there was an error.
pub fn process_input(p: &mut ShellState, z_src: &str) -> bool {
    if p.input_nesting == MAX_INPUT_NESTING {
        ceprintln!(
            "{z_src}: Input nesting limit ({MAX_INPUT_NESTING}) reached at line {}. Check recursion.",
            p.lineno
        );
        return true;
    }
    p.input_nesting += 1;
    let saved_in_file = p.z_in_file.replace(z_src.to_owned());
    let saved_lineno = p.lineno;
    p.lineno = 0;
    let saved_n_if_at_start = p.n_if_at_start;
    p.n_if_at_start = p.n_if_level;
    let mut z_sql: Vec<u8> = Vec::new();
    let mut z_line: Vec<u8> = Vec::new();
    let mut have_sql = false;
    let mut err_cnt = 0i32;
    let mut scanner = IncompleteScanner::default();
    let mut startline = 0i64;
    let interactive_in = p.input.is_none() && p.stdin_is_interactive;
    while err_cnt == 0 || !p.bail_on_error || interactive_in {
        let _ = p.out().flush();
        if interactive_in {
            // one_input_line(): the prompt expanded with the statement text so far
            p.sync_prompt_env();
            let prompt = {
                let env = p.prompt_env.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                let z_base = prompt::prompt_string(&env, have_sql);
                prompt::expand_prompt(&env, Some(&String::from_utf8_lossy(&z_sql)), &z_base)
            };
            p.stdouts(&prompt);
            let _ = p.stdout.flush();
        }
        let got_line = match &mut p.input {
            Some(r) => local_getline_into(r.as_mut(), &mut z_line),
            None => {
                let stdin = io::stdin();
                let mut lock = stdin.lock();
                local_getline_into(&mut lock, &mut z_line)
            }
        };
        if !got_line {
            if interactive_in {
                p.outs("\n");
            }
            break;
        }
        p.lineno += 1;
        if p.lineno == 1 && z_line.starts_with(b"\xef\xbb\xbf") {
            // shell.c.in:14704 (trunk d76e2e6): strip UTF-8 BOM at start of input script.
            z_line.drain(..3);
        }
        if !have_sql && line_is_all_whitespace(&z_line) {
            echo_group_input(p, &z_line);
            continue;
        }
        if !have_sql && matches!(z_line.first(), Some(b'.' | b'#')) {
            echo_group_input(p, &z_line);
            if z_line[0] == b'.' && (p.m_if == 0 || always_run(&z_line)) {
                let rc = dotcmd::do_meta_command(&z_line, p);
                if rc == 2 || p.exit_code.is_some() {
                    p.n_if_level = p.n_if_at_start;
                    break;
                } else if rc != 0 {
                    err_cnt += 1;
                }
            }
            continue;
        }
        if !have_sql {
            let i = z_line.iter().take_while(|&&c| is_space(c)).count();
            let trimmed = &z_line[i..];
            if trimmed.is_empty() {
                continue;
            }
            startline = p.lineno;
            scanner.reset();
            scanner.feed_line(trimmed, false);
            if scanner.has_semi && scanner.is_complete_for_shell() {
                // Fast path: single-line complete statement executes directly from `z_line`
                // without copying into `z_sql`.
                echo_group_input(p, trimmed);
                if p.m_if == 0 {
                    let src = p.z_in_file.take();
                    err_cnt += run_one_sql_line(p, trimmed, src.as_deref(), startline);
                    p.z_in_file = src;
                }
                scanner.reset();
                if p.n_pop_output != 0 {
                    p.output_reset();
                    p.n_pop_output = 0;
                }
                if p.n_pop_mode != 0 {
                    p.mode_pop();
                    p.n_pop_mode = 0;
                }
                p.resume_safe_mode();
                if p.exit_code.is_some() {
                    break;
                }
                continue;
            }
            z_sql.clear();
            z_sql.extend_from_slice(trimmed);
            have_sql = true;
            if line_is_all_whitespace(&z_sql) {
                echo_group_input(p, &z_sql);
                have_sql = false;
                z_sql.clear();
                scanner.reset();
            }
            continue;
        }
        z_sql.push(b'\n');
        z_sql.extend_from_slice(&z_line);
        scanner.feed_line(&z_line, true);
        if scanner.has_semi && scanner.is_complete_for_shell() {
            echo_group_input(p, &z_sql);
            if p.m_if == 0 {
                let src = p.z_in_file.take();
                err_cnt += run_one_sql_line(p, &z_sql, src.as_deref(), startline);
                p.z_in_file = src;
            }
            have_sql = false;
            z_sql.clear();
            scanner.reset();
            if p.n_pop_output != 0 {
                p.output_reset();
                p.n_pop_output = 0;
            }
            if p.n_pop_mode != 0 {
                p.mode_pop();
                p.n_pop_mode = 0;
            }
            p.resume_safe_mode();
            if p.exit_code.is_some() {
                break;
            }
        } else if line_is_all_whitespace(&z_sql) {
            echo_group_input(p, &z_sql);
            have_sql = false;
            z_sql.clear();
            scanner.reset();
        }
    }
    if have_sql {
        echo_group_input(p, &z_sql);
        if p.m_if == 0 {
            let src = p.z_in_file.clone();
            err_cnt += run_one_sql_line(p, &z_sql, src.as_deref(), startline);
        }
        if p.n_pop_mode != 0 {
            p.mode_pop();
            p.n_pop_mode = 0;
        }
        p.resume_safe_mode();
    }
    p.input_nesting -= 1;
    while p.n_if_level > p.n_if_at_start {
        p.n_if_level -= 1;
        let ii = p.n_if_level;
        ceprintln!("{z_src}:{}: unterminated .if", p.ln_if[ii]);
        p.m_if &= !(1 << ii);
        p.m_else &= !(1 << ii);
        p.m_if_has_been_true &= !(1 << ii);
        err_cnt += 1;
    }
    p.z_in_file = saved_in_file;
    p.lineno = saved_lineno;
    p.n_if_at_start = saved_n_if_at_start;
    let _ = p.out().flush();
    err_cnt > 0
}

/// `fileSize()`.
fn file_size(z: &str) -> i64 {
    std::fs::metadata(z).map_or(-1, |m| if m.is_file() { m.len() as i64 } else { -1 })
}

/// `isDatabaseFile()`.
fn is_database_file(z: &str) -> bool {
    let sz = file_size(z);
    if sz < 512 || sz % 512 != 0 {
        return false;
    }
    match Connection::open_with_flags(z, OpenFlags::READONLY) {
        Ok(c) => matches!(
            c.query_row("SELECT count(*) FROM sqlite_schema", &[]),
            Ok(Some(_))
        ),
        Err(_) => false,
    }
}

/// `runTestParse()` (shell.c.in:14160): with --test-parse, a one-line summary of the SQL that
/// would have run.
fn run_test_parse(p: &mut ShellState, z_sql: &[u8]) {
    let n_nl = z_sql.iter().filter(|&&c| c == b'\n').count();
    let n = z_sql.len();
    let mx_pre = if n < 40 { 40 } else { 20 };
    let esc = |out: &mut Vec<u8>, c: u8| {
        if c == b'\n' {
            out.extend_from_slice(b"\\n");
        } else if c > 0 && c < b' ' {
            out.push(b'^');
            out.push(c + 0x40);
        } else {
            out.push(c);
        }
    };
    let mut pre = Vec::new();
    let mut i = 0;
    while pre.len() < mx_pre && i < n {
        esc(&mut pre, z_sql[i]);
        i += 1;
    }
    let mut suf = Vec::new();
    let j = if n <= i + 20 {
        i
    } else {
        suf.extend_from_slice(b" ... ");
        n - 20
    };
    for &c in &z_sql[j..] {
        esc(&mut suf, c);
    }
    pre.extend_from_slice(&suf);
    let mut line = format!("{} line{}: ", n_nl + 1, if n_nl != 0 { "s" } else { "" }).into_bytes();
    line.extend_from_slice(&pre);
    line.push(b'\n');
    p.out_bytes(&line);
}

/// `isScriptFile()`.
fn is_script_file(z: &str) -> bool {
    let sz = file_size(z);
    if sz <= 0 {
        return false;
    }
    if sz % 512 == 0 && is_database_file(z) {
        return false;
    }
    let l = z.to_ascii_lowercase();
    l.ends_with(".sql") || l.ends_with(".txt") || l.ends_with(".clitest")
}

/// `openChrSource()`.
pub fn open_chr_source(z: &str) -> Option<Box<dyn BufRead>> {
    use std::os::unix::fs::FileTypeExt;
    let md = std::fs::metadata(z).ok()?;
    let ft = md.file_type();
    if ft.is_file() || ft.is_fifo() || ft.is_char_device() {
        File::open(z)
            .ok()
            .map(|f| Box::new(BufReader::new(f)) as Box<dyn BufRead>)
    } else {
        None
    }
}

/// `find_home_dir()`: the home directory of the user in the password database
/// (`getpwuid(getuid())`), else `$HOME`.
pub(crate) fn find_home_dir() -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    if let Ok(md) = std::fs::metadata("/proc/self") {
        let uid = md.uid();
        if let Ok(pw) = std::fs::read_to_string("/etc/passwd") {
            let uid_text = uid.to_string();
            for line in pw.lines() {
                let mut f = line.split(':');
                if f.nth(2) == Some(uid_text.as_str()) {
                    // name:passwd:uid:gid:gecos:dir:shell
                    if let Some(dir) = f.nth(2) {
                        return Some(dir.to_owned());
                    }
                }
            }
        }
    }
    env::var("HOME").ok()
}

/// `process_sqliterc()`.
fn process_sqliterc(p: &mut ShellState, override_file: Option<&str>) {
    let mut rc_file = override_file.map(str::to_owned);
    if rc_file.is_none() {
        // find_xdg_file("XDG_CONFIG_HOME", ".config", "sqlite3/sqliterc")
        let f = match env::var("XDG_CONFIG_HOME") {
            Ok(x) => Some(format!("{x}/sqlite3/sqliterc")),
            Err(_) => find_home_dir().map(|h| format!("{h}/.config/sqlite3/sqliterc")),
        };
        if let Some(f) = f
            && std::path::Path::new(&f).exists()
        {
            rc_file = Some(f);
        }
    }
    if rc_file.is_none() {
        match find_home_dir() {
            Some(h) => rc_file = Some(format!("{h}/.sqliterc")),
            None => {
                ceprintln!("-- warning: cannot find home directory; cannot read ~/.sqliterc");
                return;
            }
        }
    }
    let rc_file = rc_file.unwrap_or_default();
    let saved_in = p.input.take();
    let saved_lineno = p.lineno;
    match File::open(&rc_file) {
        Ok(f) => {
            p.input = Some(Box::new(BufReader::new(f)));
            if p.stdin_is_interactive {
                ceprintln!("-- Loading resources from {rc_file}");
            }
            if process_input(p, &rc_file) && p.bail_on_error {
                p.exit_code = Some(1);
            }
        }
        Err(_) => {
            if override_file.is_some() {
                ceprintln!("cannot open: \"{rc_file}\"");
                if p.bail_on_error {
                    p.exit_code = Some(1);
                }
            }
        }
    }
    p.input = saved_in;
    p.lineno = saved_lineno;
}

const Z_OPTIONS: &str = concat!(
    "   --                   treat no subsequent arguments as options\n",
    "   -A ARGS...           run \".archive ARGS\" and exit\n",
    "   -append              append the database to the end of the file\n",
    "   -ascii               set '.mode ascii'\n",
    "   -bail                stop after hitting an error\n",
    "   -batch               force batch I/O\n",
    "   -box                 set '.mode box'\n",
    "   -cmd COMMAND         run \"COMMAND\" before reading stdin\n",
    "   -cmdline-edit BOOL   enable or disable command-line editing\n",
    "   -column              set '.mode column'\n",
    "   -csv                 set '.mode csv -limits off'\n",
    "   -deserialize         open the database using sqlite3_deserialize()\n",
    "   -echo                print inputs before execution\n",
    "   -escape T            ctrl-char escape; T is one of: symbol, ascii, off\n",
    "   -init FILENAME       read/process named file\n",
    "   -[no]header          turn headers on or off\n",
    "   -help                show this message\n",
    "   -html                set '.mode html'\n",
    "   -ifexists            only open if database already exists\n",
    "   -interactive         force interactive I/O\n",
    "   -json                set '.mode json'\n",
    "   -line                set '.mode line'\n",
    "   -list                set '.mode list'\n",
    "   -lookaside SIZE N    use N entries of SZ bytes for lookaside memory\n",
    "   -markdown            set '.mode markdown'\n",
    "   -maxsize N           maximum size for a --deserialize database\n",
    "   -memtrace            trace all memory allocations and deallocations\n",
    "   -mmap N              default mmap size set to N\n",
);
#[cfg(feature = "multiplex")]
const Z_OPT_MULTIPLEX: &str = "   -multiplex           enable the multiplexor VFS\n";
#[cfg(not(feature = "multiplex"))]
const Z_OPT_MULTIPLEX: &str = "";
const Z_OPTIONS_MID: &str = concat!(
    "   -newline SEP         set output row separator. Default: '\\n'\n",
    "   -nofollow            refuse to open symbolic links to database files\n",
    "   -noinit              Do not read the ~/.sqliterc file at startup\n",
    "   -nonce STRING        set the safe-mode escape nonce\n",
    "   -no-rowid-in-view    Disable rowid-in-view using sqlite3_config()\n",
    "   -nullvalue TEXT      set text string for NULL values. Default ''\n",
    "   -pagecache SIZE N    use N slots of SZ bytes each for page cache memory\n",
    "   -pcachetrace         trace all page cache operations\n",
    "   -quote               set '.mode quote'\n",
    "   -readonly            open the database read-only\n",
    "   -runtests SCRIPT...  Run multiple *.sql test script in subprocesses\n",
    "   -safe                enable safe-mode\n",
    "   -screenwidth N       use N as the default screenwidth \n",
    "   -separator SEP       set output column separator. Default: '|'\n",
);
#[cfg(feature = "sorter-references")]
const Z_OPT_SORTERREF: &str = "   -sorterref SIZE      sorter references threshold size\n";
#[cfg(not(feature = "sorter-references"))]
const Z_OPT_SORTERREF: &str = "";
const Z_OPTIONS_POST: &str = concat!(
    "   -stats               print memory stats before each finalize\n",
    "   -table               set '.mode table'\n",
    "   -tabs                set '.mode tabs'\n",
    "   -unsafe-testing      allow unsafe commands and modes for testing\n",
    "   -v                   show each passing .check command\n",
    "   -version             show SQLite version\n",
    "   -vfs NAME            use NAME as the default VFS\n",
    "   -vfstrace            enable tracing of all VFS calls\n",
    "   -zip                 open the file as a ZIP Archive\n",
);

/// `usage()`.
fn usage(argv0: &str, show_detail: bool) {
    ceprint!(
        "Usage: {argv0} [OPTIONS] [FILENAME [SQL...]]\n\
         FILENAME is the name of an SQLite database. A new database is created\n\
         if the file does not previously exist. Defaults to :memory:.\n"
    );
    if show_detail {
        ceprint!("OPTIONS include:\n{Z_OPTIONS}{Z_OPT_MULTIPLEX}{Z_OPTIONS_MID}{Z_OPT_SORTERREF}{Z_OPTIONS_POST}");
    } else {
        ceprintln!("Use the -help option for additional information");
    }
}

pub(crate) fn atoi(z: &str) -> i32 {
    let t = z.trim_start();
    let b = t.as_bytes();
    let mut i = usize::from(!b.is_empty() && (b[0] == b'-' || b[0] == b'+'));
    let mut v: i64 = 0;
    while i < b.len() && b[i].is_ascii_digit() {
        v = (v * 10 + i64::from(b[i] - b'0')).min(i64::from(i32::MAX) + 1);
        i += 1;
    }
    if b.first() == Some(&b'-') {
        (-v) as i32
    } else {
        v.min(i64::from(i32::MAX)) as i32
    }
}

fn main() -> ExitCode {
    let argv: Vec<String> = env::args_os()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    // The core recurses where C loops (nested triggers up to SQLITE_MAX_TRIGGER_DEPTH,
    // deep expressions), with larger frames: the shell runs on a thread with the stack the
    // test executables use.
    let rc = std::thread::Builder::new()
        .stack_size(256 * 1024 * 1024)
        .spawn(move || shell_main(&argv))
        .expect("spawn the shell thread")
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
    ExitCode::from((rc & 0xff) as u8)
}

fn shell_main(argv: &[String]) -> i32 {
    let argc = argv.len();
    let argv0 = argv
        .first()
        .cloned()
        .unwrap_or_else(|| "sqliters".to_owned());
    let mut p = ShellState {
        db: None,
        open_readonly: false,
        open_create: false,
        open_flags_set: false,
        open_nofollow: false,
        open_deserialize: false,
        open_kind: 0,
        open_hexdb: false,
        sz_max: 0,
        b_safe_mode: false,
        trace_out: None,
        e_trace_type: SHELL_TRACE_PLAIN,
        b_safe_mode_persist: false,
        z_nonce: None,
        schema_unsafe: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        e_restore_state: 0,
        m_stats: 0,
        n_pop_output: 0,
        n_pop_mode: 0,
        enable_timer: 0,
        input_nesting: 0,
        prev_timer: 0.0,
        lineno: 0,
        z_in_file: None,
        input: None,
        stdout: StdioBuf::new(io::stdout(), 4096),
        redirect: None,
        pipe_out: None,
        n_err: 0,
        writable_schema: false,
        // (main_init: lookaside memory is used unless -lookaside turns it off)
        shell_flgs: SHFLG_LOOKASIDE,
        z_err_prefix: None,
        mode: Mode::default(),
        mode_stack: Vec::new(),
        saved_modes: Vec::new(),
        aux: Default::default(),
        i_aux: 0,
        dot: DotCmdLine::default(),
        outfile: String::new(),
        bail_on_error: false,
        stdin_is_interactive: io::stdin().is_terminal(),
        stdout_is_console: io::stdout().is_terminal(),
        stdout_tty_width: -1,
        argv0: argv0.clone(),
        prompts: [None, None],
        prompt_env: std::sync::Arc::default(),
        busy_timeout: 0,
        dbcfg_shadow: dotcmd::DBCFG_DEFAULTS,
        limits: dotcmd::LIMIT_DEFAULTS,
        #[cfg(unix)]
        fsdir_max_length: std::sync::Arc::new(std::sync::atomic::AtomicI32::new(dotcmd::LIMIT_DEFAULTS[0])),
        exit_code: None,
        safe_mode_violation: std::sync::Arc::default(),
        z_auth_deny: None,
        z_auth_ignore: None,
        log_out: std::sync::Arc::default(),
        out_sink: std::sync::Arc::new(std::sync::Mutex::new(OutSink::Null)),
        progress_state: std::sync::Arc::new(std::sync::Mutex::new(ProgressState::default())),
        has_progress_handler: false,
        expert: None,
        n_test_run: 0,
        n_test_err: 0,
        z_testcase: String::new(),
        capture_writer: CaptureWriter,
        m_if: 0,
        m_else: 0,
        m_if_has_been_true: 0,
        n_if_level: 0,
        n_if_at_start: 0,
        ln_if: [0; MX_IF],
        ln_else: [0; MX_IF],
        capable_state: std::sync::Arc::default(),
        z_eqp_file: None,
        b_test_parse: false,
    };
    p.sync_out_sink();
    // main_init(): sqlite3_config(SQLITE_CONFIG_LOG, shellLog, p); shellLog() writes
    // "(CODE) MESSAGE" to p->pLog while `.log` has one open
    {
        let log_out = std::sync::Arc::clone(&p.log_out);
        sqliters::types::log::config_log(Some(std::sync::Arc::new(move |code: i32, msg: &str| {
            if let Some(out) = log_out.lock().unwrap_or_else(std::sync::PoisonError::into_inner).as_ref() {
                out.write(&format!("({code}) {msg}\n"));
                out.flush();
            }
        })));
    }
    let mut z_init_file: Option<String> = None;
    let mut warn_inmemory_db = false;
    let mut read_stdin = true;
    let mut no_init = false;
    let mut b_test_mode = false; // --runtests option
    let mut az_cmd: Vec<(String, usize)> = Vec::new();
    let mut n_opts_end = argc;
    let mut rc = 0i32;
    #[cfg(feature = "vfstrace")]
    let mut b_enable_vfstrace = false;

    macro_rules! option_value {
        ($i:expr) => {{
            if $i >= argc {
                ceprintln!("{}: Error: missing argument to {}", argv0, argv[argc - 1]);
                return 1;
            }
            argv[$i].as_str()
        }};
    }

    // First pass: the database name, the init file and the options that must be known early.
    let mut i = 1usize;
    while i < argc {
        let z_full = argv[i].as_str();
        if !z_full.starts_with('-') || i > n_opts_end {
            if p.aux[0].z_db_filename.is_none()
                && !b_test_mode
                && !is_dot_command_arg(z_full)
                && !is_script_file(z_full)
            {
                p.aux[0].z_db_filename = Some(z_full.to_owned());
            } else {
                read_stdin = false;
                p.stdin_is_interactive = false;
                az_cmd.push((z_full.to_owned(), i));
            }
            i += 1;
            continue;
        }
        let z = if z_full.as_bytes().get(1) == Some(&b'-') {
            &z_full[1..]
        } else {
            z_full
        };
        match z {
            "-" => n_opts_end = i,
            "-separator" | "-nullvalue" | "-newline" | "-cmd" => {
                i += 1;
                let _ = option_value!(i);
            }
            "-init" => {
                i += 1;
                z_init_file = Some(option_value!(i).to_owned());
            }
            "-batch" => {
                p.stdin_is_interactive = false;
                p.stdout_is_console = false;
                p.mode_change(MODE_BATCH);
            }
            "-screenwidth" => {
                i += 1;
                let n = atoi(option_value!(i));
                if n < 2 {
                    // (sqlite3_fprintf(stderr): not captured)
                    eprintln!("minimum --screenwidth is 2");
                    return 1;
                }
                p.stdout_tty_width = n;
            }
            #[cfg(feature = "sorter-references")]
            "-sorterref" => {
                i += 1;
                let sz = integer_value(option_value!(i));
                sqliters::types::set_sorterref_size(sz as i32);
            }
            #[cfg(feature = "vfstrace")]
            "-vfstrace" => {
                b_enable_vfstrace = true;
            }
            #[cfg(feature = "iotrace")]
            "-iotrace" => {
                i += 1;
                let file = option_value!(i);
                if let Err(err) = sqliters::types::iotrace::set_file(&file) {
                    ceprintln!("Error: cannot open iotrace file \"{file}\": {err}");
                    return finish(&mut p, 1);
                }
            }
            #[cfg(feature = "multiplex")]
            "-multiplex" => {
                // shell.c.in:15583-15585 (`SQLITE_ENABLE_MULTIPLEX`):
                // `sqlite3_multiplex_initialize(0, 1);`
                let orig = sqliters::vfs::vfs_find(None)
                    .unwrap_or_else(|| std::sync::Arc::new(sqliters::OsVfs::new()));
                if let Ok(mvfs) = sqliters::vfs::multiplex::initialize_vfs(orig) {
                    sqliters::vfs::vfs_register(mvfs, true);
                }
            }
            "-heap" | "-mmap" | "-vfs" | "-nonce" | "-cmdline-edit" | "-threadsafe" => {
                i += 1;
                let v = option_value!(i);
                if z == "-vfs" {
                    let chosen: Option<std::sync::Arc<dyn sqliters::Vfs>> = match v {
                        "unix" => Some(std::sync::Arc::new(sqliters::OsVfs::new())),
                        "unix-none" => Some(std::sync::Arc::new(
                            sqliters::OsVfs::new().with_lock_style(sqliters::vfs::UnixLockStyle::None),
                        )),
                        "unix-dotfile" => Some(std::sync::Arc::new(
                            sqliters::OsVfs::new().with_lock_style(sqliters::vfs::UnixLockStyle::Dotfile),
                        )),
                        "unix-excl" => Some(std::sync::Arc::new(
                            sqliters::OsVfs::new().with_lock_style(sqliters::vfs::UnixLockStyle::Excl),
                        )),
                        #[cfg(feature = "kvvfs")]
                        "kvvfs" => Some(std::sync::Arc::new(sqliters::vfs::kvvfs::KvVfs::new())),
                        other => sqliters::vfs::vfs_find(Some(other)),
                    };
                    if let Some(vfs) = chosen {
                        sqliters::vfs::vfs_register(vfs, true);
                    } else {
                        ceprintln!("no such VFS: \"{v}\"");
                        return 1;
                    }
                }
                if z == "-nonce" {
                    p.z_nonce = Some(v.to_owned());
                }
                if z == "-cmdline-edit" {
                    let _ = boolean_value(v);
                }
            }
            "-pagecache" => {
                i += 1;
                let _ = option_value!(i);
                i += 1;
                let _ = option_value!(i);
                p.shell_flgs |= SHFLG_PAGECACHE;
            }
            "-lookaside" => {
                i += 1;
                let sz = integer_value(option_value!(i)).max(0) as i32;
                i += 1;
                let n = integer_value(option_value!(i)).max(0) as i32;
                if i64::from(sz) * i64::from(n) == 0 {
                    p.shell_flgs &= !SHFLG_LOOKASIDE;
                }
            }
            "-deserialize" => {
                p.open_deserialize = true;
                p.open_kind = SHELL_OPEN_UNSPEC;
                p.open_hexdb = false;
            }
            // (the last of -append, -zip, -deserialize and -hexdb wins: p->openMode)
            "-append" => {
                p.open_kind = SHELL_OPEN_APPENDVFS;
                p.open_deserialize = false;
                p.open_hexdb = false;
            }
            "-zip" => {
                p.open_kind = SHELL_OPEN_ZIPFILE;
                p.open_deserialize = false;
                p.open_hexdb = false;
            }
            _ if z.starts_with("-A") => {
                // shell.c.in:15625-15628: remaining arguments belong to `.archive`.
                break;
            }
            "-maxsize" if i + 1 < argc => {
                i += 1;
                p.sz_max = integer_value(option_value!(i));
            }
            "-readonly" => {
                p.open_readonly = true;
                p.open_create = false;
                p.open_flags_set = true;
            }
            "-nofollow" => p.open_nofollow = true,
            "-noinit" => no_init = true,
            "-ifexists" => {
                p.open_create = false;
                p.open_flags_set = true;
            }
            "-bail" => p.bail_on_error = true,
            "-unsafe-testing" | "-unsafe" => p.shell_flgs |= SHFLG_TESTING_MODE,
            "-safe" => {
                no_init = true; // --safe implies --noinit
                // Set safe mode now, as the database might be opened before the second pass
                // (shell.c.in:15372-15377, trunk c81af0a).
                p.b_safe_mode = true;
                p.b_safe_mode_persist = true;
            }
            "-v" => p.shell_flgs |= SHFLG_VERBOSE,
            "-runtests" => b_test_mode = true,
            "-test-parse" => p.b_test_parse = true,
            "-escape" if i + 1 < argc => i += 1,
            "-test-argv" => {
                for (kk, a) in argv.iter().enumerate() {
                    println!("argv[{kk}] = \"{a}\"");
                }
                return 0;
            }
            _ => {}
        }
        i += 1;
    }
    if b_test_mode {
        // --runtests: run each script in a subprocess and summarize
        let (mut n_err, mut n_test, mut n_script) = (0i64, 0i64, 0i64);
        for (script, _) in &az_cmd {
            run_shell_subprocess(&argv0, script, &mut n_err, &mut n_test);
            n_script += 1;
        }
        p.stdouts(&format!(
            "{:<24} tests {n_test:>5}   errors {n_err:>5}   scripts {n_script:>5}\n",
            "TOTAL"
        ));
        return finish(&mut p, i32::from(n_err > 0));
    }
    if p.aux[0].z_db_filename.is_none() {
        p.aux[0].z_db_filename = Some(":memory:".to_owned());
        warn_inmemory_db = argc == 1;
    }
    #[cfg(feature = "vfstrace")]
    if b_enable_vfstrace {
        // shell.c.in:15764-15766: `vfstrace_register("trace", 0, vfstraceOut, &data, 1);`
        let out: sqliters::vfs::vfstrace::VfsTraceOut = std::sync::Arc::new(|msg: &str| {
            eprint!("{msg}");
        });
        let _ = sqliters::vfs::vfstrace::vfstrace_register("trace", None, out, true);
    }
    p.mode_default();

    // Open the database now if the file exists; otherwise the open is delayed so that a
    // mistyped name does not create an empty file.
    if p.db_filename()
        .is_some_and(|f| std::path::Path::new(f).exists())
        && !p.open_db(false)
    {
        return finish(&mut p, 1);
    }

    if !no_init {
        process_sqliterc(&mut p, z_init_file.as_deref());
        if let Some(c) = p.exit_code {
            return finish(&mut p, c);
        }
    }

    // Second pass: options that override the init file, and the -cmd commands.
    let mut i = 1usize;
    'second: while i < argc {
        let z_full = argv[i].as_str();
        if !z_full.starts_with('-') || i >= n_opts_end {
            i += 1;
            continue;
        }
        let z = if z_full.as_bytes().get(1) == Some(&b'-') {
            &z_full[1..]
        } else {
            z_full
        };
        match z {
            "-init" => i += 1,
            "-html" => p.mode_change(6),
            "-list" => p.mode_change(MODE_LIST),
            "-quote" => p.mode_change(17),
            "-line" => p.mode_change(11),
            "-column" => p.mode_change(MODE_COLUMN),
            "-json" => p.mode_change(10),
            "-markdown" => p.mode_change(13),
            "-table" => p.mode_change(19),
            "-psql" => p.mode_change(15),
            "-box" => p.mode_change(1),
            "-csv" => {
                p.mode_change(MODE_CSV);
                p.mode_set_limit(Some("off"));
            }
            "-escape" if i + 1 < argc => {
                i += 1;
                let z_esc = argv[i].as_str();
                match dotcmd::QRF_ESC_NAMES
                    .iter()
                    .position(|n| n.eq_ignore_ascii_case(z_esc))
                {
                    Some(k) => p.mode.spec.e_esc = k as u8,
                    None => {
                        ceprintln!(
                            "unknown control character escape mode \"{z_esc}\" - choices: {}",
                            dotcmd::QRF_ESC_NAMES.join(" ")
                        );
                        return 1;
                    }
                }
            }
            "-zip" => {
                p.open_kind = SHELL_OPEN_ZIPFILE;
                p.open_deserialize = false;
                p.open_hexdb = false;
            }
            "-append" | "-deserialize" | "-nofollow" | "-noinit" | "-exclusive" | "-bail"
            | "-batch" | "-utf8" | "-no-utf8" | "-no-rowid-in-view" | "-unsafe-testing"
            | "-unsafe" | "-v" | "-runtests" | "-test-parse" => {}
            "-maxsize" if i + 1 < argc => {
                i += 1;
                p.sz_max = integer_value(option_value!(i));
            }
            "-readonly" => {
                p.open_readonly = true;
                p.open_create = false;
                p.open_flags_set = true;
            }
            "-ifexists" => {
                p.open_create = false;
                p.open_flags_set = true;
            }
            "-ascii" => p.mode_change(MODE_ASCII),
            "-tabs" => p.mode_change(20),
            "-separator" => {
                i += 1;
                p.mode.spec.z_column_sep = Some(option_value!(i).to_owned());
            }
            "-newline" => {
                i += 1;
                p.mode.spec.z_row_sep = Some(option_value!(i).to_owned());
            }
            "-nullvalue" => {
                i += 1;
                p.mode.spec.z_null = Some(option_value!(i).to_owned());
            }
            "-header" => {
                p.mode.spec.b_titles = QRF_ALWAYS;
                p.mode.m_flags |= MFLG_HDR;
            }
            "-noheader" => {
                p.mode.spec.b_titles = QRF_NO;
                p.mode.m_flags |= MFLG_HDR;
            }
            "-echo" => p.mode.m_flags |= MFLG_ECHO,
            "-eqp" => p.mode.auto_eqp = 1,
            "-eqpfull" => p.mode.auto_eqp = 3,
            "-stats" => p.m_stats = CLISTAT_ON,
            "-scanstats" => p.mode.scanstats_on = 1,
            "-backslash" => p.shell_flgs |= SHFLG_BACKSLASH,
            "-version" => {
                p.stdouts(&format!("{SQLITE_VERSION} {} (64-bit)\n", source_id()));
                return finish(&mut p, 0);
            }
            "-interactive" => p.stdin_is_interactive = true,
            #[cfg(feature = "sorter-references")]
            "-sorterref" => i += 1,
            #[cfg(feature = "iotrace")]
            "-iotrace" => i += 1,
            "-vfstrace" | "-memtrace" | "-pcachetrace" => {}
            #[cfg(feature = "multiplex")]
            "-multiplex" => {}
            "-screenwidth" | "-heap" | "-mmap" | "-vfs"
            | "-nonce" | "-cmdline-edit" | "-threadsafe" => i += 1,
            "-pagecache" | "-lookaside" => i += 2,
            "-help" => {
                usage(&argv0, true);
                return finish(&mut p, 0);
            }
            "-cmd" => {
                if i == argc - 1 {
                    break 'second;
                }
                i += 1;
                let zc = argv[i].clone();
                if zc.starts_with('.') {
                    rc = dotcmd::do_meta_command(zc.as_bytes(), &mut p);
                    if let Some(c) = p.exit_code {
                        return finish(&mut p, c);
                    }
                    if rc != 0 && (p.bail_on_error || rc == 2) {
                        if rc == 2 {
                            rc = 0;
                        }
                        return finish(&mut p, rc);
                    }
                } else {
                    rc = run_one_sql_line(&mut p, zc.as_bytes(), Some("cmdline"), i as i64);
                    if p.n_pop_mode != 0 {
                        p.mode_pop();
                        p.n_pop_mode = 0;
                    }
                    if p.n_pop_output != 0 {
                        p.output_reset();
                        p.n_pop_output = 0;
                    }
                    p.resume_safe_mode();
                    if let Some(c) = p.exit_code {
                        return finish(&mut p, c);
                    }
                    if rc != 0 && p.bail_on_error {
                        return finish(&mut p, rc);
                    }
                }
            }
            _ if z.starts_with("-A") => {
                // shell.c.in:15984-16003
                if !az_cmd.is_empty() {
                    ceprintln!("Error: cannot mix regular SQL or dot-commands with \"{z}\"");
                    return finish(&mut p, 1);
                }
                if !p.open_db_with_flags(false, true) {
                    return finish(&mut p, 1);
                }
                let ar_args: Vec<String> = if z.len() > 2 {
                    let mut v = Vec::with_capacity(argc - i + 1);
                    v.push(argv[i - 1].clone());
                    v.push(z[2..].to_owned());
                    v.extend_from_slice(&argv[i + 1..]);
                    v
                } else {
                    argv[i..].to_vec()
                };
                rc = archive::ar_dot_command(&mut p, true, &ar_args);
                read_stdin = false;
                p.stdin_is_interactive = false;
                break 'second;
            }
            "-safe" => {
                p.b_safe_mode = true;
                p.b_safe_mode_persist = true;
            }
            _ => {
                ceprintln!("{argv0}: Error: unknown option: {z}");
                ceprintln!("Use -help for a list of options.");
                return finish(&mut p, 1);
            }
        }
        i += 1;
    }

    if !read_stdin {
        let n_cmd = az_cmd.len();
        let mut k = 0usize;
        while k < n_cmd {
            let (cmd, argi) = az_cmd[k].clone();
            echo_group_input(&mut p, cmd.as_bytes());
            if is_script_file(&cmd) {
                let saved_in = p.input.take();
                let saved_lineno = p.lineno;
                let mut res = true;
                if let Some(r) = open_chr_source(&cmd) {
                    p.input = Some(r);
                    res = process_input(&mut p, &cmd);
                }
                p.input = saved_in;
                p.lineno = saved_lineno;
                if let Some(c) = p.exit_code {
                    return finish(&mut p, c);
                }
                if res && p.bail_on_error {
                    k = n_cmd;
                }
            } else if cmd.starts_with('.') {
                p.z_in_file = Some("<cmdline>".to_owned());
                p.z_err_prefix = Some(format!("argv[{argi}]:"));
                rc = dotcmd::do_meta_command(cmd.as_bytes(), &mut p);
                p.z_err_prefix = None;
                if let Some(c) = p.exit_code {
                    return finish(&mut p, c);
                }
                if rc != 0 {
                    if rc == 2 {
                        rc = 0;
                    }
                    return finish(&mut p, rc);
                }
            } else {
                rc = run_one_sql_line(&mut p, cmd.as_bytes(), Some("cmdline"), argi as i64);
                if p.n_pop_mode != 0 {
                    p.mode_pop();
                    p.n_pop_mode = 0;
                }
                if let Some(c) = p.exit_code {
                    return finish(&mut p, c);
                }
                if rc != 0 {
                    return finish(&mut p, rc);
                }
            }
            if p.n_pop_output != 0 && !cmd.starts_with('.') {
                p.output_reset();
                p.n_pop_output = 0;
            }
            k += 1;
        }
    } else if p.stdin_is_interactive {
        p.stdouts(&format!(
            "SQLite version {SQLITE_VERSION} {:.19}\nEnter \".help\" for usage hints.\n",
            source_id()
        ));
        if warn_inmemory_db {
            p.stdouts("Connected to a ");
            if env::var_os("NO_COLOR").is_some() {
                p.stdouts("transient in-memory database");
            } else {
                p.stdouts("\x1b[1;36m\x1b[3mtransient in-memory database\x1b[0m");
            }
            p.stdouts(".\nUse \".open FILENAME\" to reopen on a persistent database.\n");
        }
        p.input = None;
        if !p.open_db(false) {
            return finish(&mut p, 1);
        }
        rc = i32::from(process_input(&mut p, "<stdin>"));
    } else {
        // Standard input is read through one buffered reader so that `.import <<END` and
        // the line reader see the same stream position.
        p.input = Some(Box::new(BufReader::with_capacity(64 * 1024, io::stdin())));
        rc = i32::from(process_input(&mut p, "<stdin>"));
    }
    if let Some(c) = p.exit_code {
        return finish(&mut p, c);
    }
    finish(&mut p, rc)
}

/// `runShellSubprocess()` (shell.c.in:14804): run a copy of this program on one script and
/// report the "N tests run with M errors" line it writes.
fn run_shell_subprocess(z_prog: &str, z_script: &str, n_err: &mut i64, n_test: &mut i64) {
    let tail = z_script.rsplit('/').next().unwrap_or(z_script);
    print!("{tail:<24} ");
    let _ = io::stdout().flush();
    if !is_script_file(z_script) {
        println!("not an SQL script");
        *n_err += 1;
        return;
    }
    let cmd = format!("\"{z_prog}\" \"{z_script}\" 2>/dev/null");
    let child = std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg(&cmd)
        .stdout(std::process::Stdio::piped())
        .spawn();
    let Ok(mut child) = child else {
        println!("cannot start subprocess");
        *n_err += 1;
        return;
    };
    let mut found = None;
    if let Some(out) = child.stdout.take() {
        let mut r = BufReader::new(out);
        loop {
            let Some(line) = fgets(&mut r, 1000) else { break };
            let z = String::from_utf8_lossy(&line).into_owned();
            let Some(pos) = z.find(" run with ") else { continue };
            if !z.as_bytes().first().is_some_and(u8::is_ascii_digit) {
                continue;
            }
            if !z.as_bytes().get(pos + 10).is_some_and(u8::is_ascii_digit) {
                continue;
            }
            found = Some((i64::from(atoi(&z)), i64::from(atoi(&z[pos + 10..]))));
            break;
        }
    }
    let _ = child.wait();
    match found {
        Some((n, m)) => {
            if m == 0 {
                println!("tests {n:>5}");
            } else {
                println!("tests {n:>5}   errors {m:>5}");
            }
            *n_err += m;
            *n_test += n;
        }
        None => {
            println!("did not complete");
            *n_err += 1;
        }
    }
}

/// `sqlite3_sourceid()` as the C shell prints it: the core's identifier without the
/// " (sqliters)" marker that the port appends.
/// `isDotCommandArg()` (shell.c.in:5415, trunk 50502b3 + bac8282):
/// true if command-line argument `z` looks like a dot-command name (or prefix of an entry
/// in `help::AZ_HELP`) rather than a database filename.
fn is_dot_command_arg(z: &str) -> bool {
    let b = z.as_bytes();
    if b.len() < 2 || b[0] != b'.' || !b[1].is_ascii_lowercase() {
        return false;
    }
    let mut i = 2usize;
    while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
        i += 1;
    }
    let n = i;
    if i < b.len() && b[i] == b';' {
        i += 1;
    }
    if i < b.len() && !is_space(b[i]) {
        return false;
    }
    let prefix = &b[1..n];
    for h in help::AZ_HELP {
        let hb = h.as_bytes();
        if (hb.first() == Some(&b'.') || hb.first() == Some(&b','))
            && hb.len() >= n
            && &hb[1..n] == prefix
        {
            return true;
        }
    }
    false
}

/// `safeModeAuth()`: the message failIfSafeMode() prints for an operation safe mode forbids
/// (ATTACH, and the functions that reach the file system or load code).
pub(crate) fn safe_mode_auth(op: sqliters::AuthorizerAction, z_a2: Option<&str>) -> Option<String> {
    const AZ_PROHIBITED_FUNCTIONS: [&str; 8] = [
        "edit", "fts3_tokenizer", "load_extension", "readfile", "realpath", "writefile",
        "zipfile", "zipfile_cds",
    ];
    match op {
        sqliters::AuthorizerAction::Attach => Some("cannot run ATTACH in safe mode".to_owned()),
        sqliters::AuthorizerAction::Function => {
            let name = z_a2?;
            AZ_PROHIBITED_FUNCTIONS
                .iter()
                .find(|f| f.eq_ignore_ascii_case(name))
                .map(|f| format!("cannot use the {f}() function in safe mode"))
        }
        _ => None,
    }
}

pub fn source_id() -> &'static str {
    SQLITE_SOURCE_ID
        .strip_suffix(" (sqliters)")
        .unwrap_or(SQLITE_SOURCE_ID)
}

/// The tail of `main()`: closes everything and returns the exit code.
fn finish(p: &mut ShellState, rc: i32) -> i32 {
    let mut rc = rc;
    p.output_reset();
    let _ = p.stdout.flush();
    if let Some(db) = p.db.take()
        && let Err(e) = db.try_close()
    {
        ceprintln!("Error: sqlite3_close() returns {}: {}", 5, e);
    }
    #[cfg(feature = "vfstrace")]
    sqliters::vfs::vfstrace::vfstrace_unregister("trace");
    if p.n_test_run != 0 {
        let _ = write!(
            p.stdout,
            "{} test{} run with {} error{}\n",
            p.n_test_run,
            if p.n_test_run == 1 { "" } else { "s" },
            p.n_test_err,
            if p.n_test_err == 1 { "" } else { "s" }
        );
        let _ = p.stdout.flush();
        rc = i32::from(p.n_test_err > 0);
    }
    rc
}

/// The `Value` an SQL literal argument denotes when it is used as text by a dot-command.
pub fn text_of(v: &Value) -> String {
    String::from_utf8_lossy(&qrf::value_text(v)).into_owned()
}
