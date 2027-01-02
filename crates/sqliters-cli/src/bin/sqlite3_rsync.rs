//! `sqlite3_rsync`: bandwidth-efficient live SQLite database replication utility.
//! Port of `sqlite/tool/sqlite3_rsync.c` (protocol v1/v2/v3, `--continuous`, all CLI & test flags).
#![forbid(unsafe_code)]
#![allow(
    clippy::too_many_lines,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::needless_range_loop
)]

use std::env;
use std::fs::{File, OpenOptions};
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::process::{self, Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Condvar, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[cfg(unix)]
use std::os::fd::{AsFd, AsRawFd};
#[cfg(unix)]
use std::os::unix::process::ExitStatusExt;

use sqliters::vdbe::printf::sqlite3_mprintf;
use sqliters::{
    Connection, ErrorCode, FunctionFlags, OpenFlags, RuntimeValue, SQLITE_SOURCE_ID, Statement,
    StepResult, Value, WalCheckpointMode, WindowAggregateInstance,
};

const USAGE: &str = "\
sqlite3_rsync ORIGIN REPLICA ?OPTIONS?

One of ORIGIN or REPLICA is a pathname to a database on the local
machine and the other is of the form \"USER@HOST:PATH\" describing
a database on a remote machine.  This utility makes REPLICA into a
copy of ORIGIN

OPTIONS:

   -c|--continuous Keep running.  Send changes to REPLICA as they occur
   --compress      Ask SSH to compress the connection (passes -C to it)
   --exe PATH      Name of the sqlite3_rsync program on the remote side
   --help          Show this help screen
   -p|--port PORT  Run SSH over TCP port PORT instead of the default 22
   --protocol N    Use sync protocol version N.
   --ssh PATH      Name of the SSH program used to reach the remote side
   -v              Verbose.  Multiple v's for increasing output
   --version       Show detailed version information
   --wal-only      Do not sync unless both databases are in WAL mode
";

const PROTOCOL_VERSION: u8 = 3;

// Protocol message tags (`sqlite3_rsync.c:96-119`).
const ORIGIN_BEGIN: u8 = 0x41;
const ORIGIN_END: u8 = 0x42;
const ORIGIN_ERROR: u8 = 0x43;
const ORIGIN_PAGE: u8 = 0x44;
const ORIGIN_TXN: u8 = 0x45;
const ORIGIN_MSG: u8 = 0x46;
const ORIGIN_DETAIL: u8 = 0x47;
const ORIGIN_READY: u8 = 0x48;

const REPLICA_BEGIN: u8 = 0x61;
const REPLICA_ERROR: u8 = 0x62;
const REPLICA_END: u8 = 0x63;
const REPLICA_HASH: u8 = 0x64;
const REPLICA_READY: u8 = 0x65;
const REPLICA_MSG: u8 = 0x66;
const REPLICA_CONFIG: u8 = 0x67;

const MX_MSG_TEXT: usize = 65_536;
const WATCH_CKPT_FRAMES: u32 = 1000;
const WATCH_MAX_WAL: i64 = 4 * 1024 * 1024 * 1024;
const WATCH_WRITE_TIMEOUT: u32 = 300;

// ---------------------------------------------------------------------------
// Safe deadline watchdog (`watchDeadline` / `watchAlarm`, `sqlite3_rsync.c:1605-1643`)
// ---------------------------------------------------------------------------

struct WatchdogState {
    deadline: Option<Instant>,
    msg: &'static str,
}

static WATCHDOG: OnceLock<(Mutex<WatchdogState>, Condvar)> = OnceLock::new();

fn watchdog_pair() -> &'static (Mutex<WatchdogState>, Condvar) {
    WATCHDOG.get_or_init(|| {
        let pair = (
            Mutex::new(WatchdogState {
                deadline: None,
                msg: "",
            }),
            Condvar::new(),
        );
        thread::spawn(|| {
            let (lock, cv) = watchdog_pair();
            let mut guard = lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            loop {
                match guard.deadline {
                    None => {
                        guard = cv.wait(guard).unwrap_or_else(std::sync::PoisonError::into_inner);
                    }
                    Some(dl) => {
                        let now = Instant::now();
                        if now >= dl {
                            let msg = guard.msg;
                            drop(guard);
                            let _ = io::stderr().write_all(msg.as_bytes());
                            let _ = io::stderr().flush();
                            process::exit(1);
                        }
                        let (g, _) = cv
                            .wait_timeout(guard, dl - now)
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        guard = g;
                    }
                }
            }
        });
        pair
    })
}

fn watch_alarm_text(msg: &'static str) {
    let (lock, _) = watchdog_pair();
    let mut guard = lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    guard.msg = msg;
}

fn watch_deadline(secs: u32) {
    let (lock, cv) = watchdog_pair();
    let mut guard = lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    guard.deadline = if secs == 0 {
        None
    } else {
        Some(Instant::now() + Duration::from_secs(u64::from(secs.min(4_000_000))))
    };
    cv.notify_all();
}

// ---------------------------------------------------------------------------
// Cross-platform signal wrappers (backing FFI lives exclusively in `sqliters-vfs/src/sys/unix.rs`)
// ---------------------------------------------------------------------------

fn ignore_sigpipe() {
    #[cfg(unix)]
    sqliters::vfs::rsync_ignore_sigpipe();
}

fn watch_ignore_ctrl_c(ignore: bool) {
    #[cfg(unix)]
    sqliters::vfs::rsync_ignore_ctrl_c(ignore);
    #[cfg(not(unix))]
    let _ = ignore;
}

fn install_stop_signals() {
    #[cfg(unix)]
    sqliters::vfs::rsync_install_stop_signals();
}

fn restore_default_signals() {
    #[cfg(unix)]
    sqliters::vfs::rsync_restore_default_signals();
}

fn watch_stop_requested() -> bool {
    #[cfg(unix)]
    {
        sqliters::vfs::rsync_stop_requested()
    }
    #[cfg(not(unix))]
    {
        false
    }
}

// ---------------------------------------------------------------------------
// 6-round Keccak-f[1600] 160-bit hash (`sqlite3_rsync.c:725-930`)
// ---------------------------------------------------------------------------

struct HashContext {
    s: [u64; 25],
    n_rate: usize,
    n_loaded: usize,
    initialized: bool,
}

impl HashContext {
    fn new(i_size: usize) -> Self {
        let n_rate = if (128..=512).contains(&i_size) {
            (1600 - ((i_size + 31) & !31) * 2) / 8
        } else {
            (1600 - 2 * 256) / 8
        };
        Self {
            s: [0; 25],
            n_rate,
            n_loaded: 0,
            initialized: true,
        }
    }

    fn keccak_f1600_step(&mut self) {
        const RC: [u64; 6] = [
            0x0000_0000_0000_0001,
            0x0000_0000_0000_8082,
            0x8000_0000_0000_808a,
            0x8000_0000_8000_8000,
            0x0000_0000_0000_808b,
            0x0000_0000_8000_0001,
        ];
        let a = &mut self.s;
        for &rc in &RC {
            let c0 = a[0] ^ a[5] ^ a[10] ^ a[15] ^ a[20];
            let c1 = a[1] ^ a[6] ^ a[11] ^ a[16] ^ a[21];
            let c2 = a[2] ^ a[7] ^ a[12] ^ a[17] ^ a[22];
            let c3 = a[3] ^ a[8] ^ a[13] ^ a[18] ^ a[23];
            let c4 = a[4] ^ a[9] ^ a[14] ^ a[19] ^ a[24];

            let d0 = c4 ^ c1.rotate_left(1);
            let d1 = c0 ^ c2.rotate_left(1);
            let d2 = c1 ^ c3.rotate_left(1);
            let d3 = c2 ^ c4.rotate_left(1);
            let d4 = c3 ^ c0.rotate_left(1);

            let b0 = a[0] ^ d0;
            let b1 = (a[6] ^ d1).rotate_left(44);
            let b2 = (a[12] ^ d2).rotate_left(43);
            let b3 = (a[18] ^ d3).rotate_left(21);
            let b4 = (a[24] ^ d4).rotate_left(14);
            a[0] = b0 ^ ((!b1) & b2) ^ rc;
            a[6] = b1 ^ ((!b2) & b3);
            a[12] = b2 ^ ((!b3) & b4);
            a[18] = b3 ^ ((!b4) & b0);
            a[24] = b4 ^ ((!b0) & b1);

            let b2 = (a[10] ^ d0).rotate_left(3);
            let b3 = (a[16] ^ d1).rotate_left(45);
            let b4 = (a[22] ^ d2).rotate_left(61);
            let b0 = (a[3] ^ d3).rotate_left(28);
            let b1 = (a[9] ^ d4).rotate_left(20);
            a[10] = b0 ^ ((!b1) & b2);
            a[16] = b1 ^ ((!b2) & b3);
            a[22] = b2 ^ ((!b3) & b4);
            a[3] = b3 ^ ((!b4) & b0);
            a[9] = b4 ^ ((!b0) & b1);

            let b4 = (a[20] ^ d0).rotate_left(18);
            let b0 = (a[1] ^ d1).rotate_left(1);
            let b1 = (a[7] ^ d2).rotate_left(6);
            let b2 = (a[13] ^ d3).rotate_left(25);
            let b3 = (a[19] ^ d4).rotate_left(8);
            a[20] = b0 ^ ((!b1) & b2);
            a[1] = b1 ^ ((!b2) & b3);
            a[7] = b2 ^ ((!b3) & b4);
            a[13] = b3 ^ ((!b4) & b0);
            a[19] = b4 ^ ((!b0) & b1);

            let b1 = (a[5] ^ d0).rotate_left(36);
            let b2 = (a[11] ^ d1).rotate_left(10);
            let b3 = (a[17] ^ d2).rotate_left(15);
            let b4 = (a[23] ^ d3).rotate_left(56);
            let b0 = (a[4] ^ d4).rotate_left(27);
            a[5] = b0 ^ ((!b1) & b2);
            a[11] = b1 ^ ((!b2) & b3);
            a[17] = b2 ^ ((!b3) & b4);
            a[23] = b3 ^ ((!b4) & b0);
            a[4] = b4 ^ ((!b0) & b1);

            let b3 = (a[15] ^ d0).rotate_left(41);
            let b4 = (a[21] ^ d1).rotate_left(2);
            let b0 = (a[2] ^ d2).rotate_left(62);
            let b1 = (a[8] ^ d3).rotate_left(55);
            let b2 = (a[14] ^ d4).rotate_left(39);
            a[15] = b0 ^ ((!b1) & b2);
            a[21] = b1 ^ ((!b2) & b3);
            a[2] = b2 ^ ((!b3) & b4);
            a[8] = b3 ^ ((!b4) & b0);
            a[14] = b4 ^ ((!b0) & b1);
        }
    }

    fn update(&mut self, data: &[u8]) {
        let mut i = 0usize;
        if self.n_loaded.is_multiple_of(8) {
            while i + 8 <= data.len() {
                let word = u64::from_le_bytes(data[i..i + 8].try_into().unwrap());
                self.s[self.n_loaded / 8] ^= word;
                self.n_loaded += 8;
                if self.n_loaded >= self.n_rate {
                    self.keccak_f1600_step();
                    self.n_loaded = 0;
                }
                i += 8;
            }
        }
        while i < data.len() {
            let lane = self.n_loaded / 8;
            let shift = (self.n_loaded % 8) * 8;
            self.s[lane] ^= u64::from(data[i]) << shift;
            self.n_loaded += 1;
            if self.n_loaded == self.n_rate {
                self.keccak_f1600_step();
                self.n_loaded = 0;
            }
            i += 1;
        }
    }

    fn finalize_20(&mut self) -> [u8; 20] {
        if self.n_loaded == self.n_rate - 1 {
            self.update(&[0x86]);
        } else {
            self.update(&[0x06]);
            self.n_loaded = self.n_rate - 1;
            self.update(&[0x80]);
        }
        let mut out = [0u8; 20];
        out[0..8].copy_from_slice(&self.s[0].to_le_bytes());
        out[8..16].copy_from_slice(&self.s[1].to_le_bytes());
        out[16..20].copy_from_slice(&self.s[2].to_le_bytes()[0..4]);
        out
    }
}

struct AggHashState {
    cx: HashContext,
}

impl WindowAggregateInstance for AggHashState {
    fn step(&mut self, args: &[RuntimeValue]) -> sqliters::Result<()> {
        let Some(arg) = args.first() else {
            return Ok(());
        };
        if matches!(arg.value, Value::Null) {
            return Ok(());
        }
        if !self.cx.initialized {
            self.cx = HashContext::new(160);
        }
        match &arg.value {
            Value::Blob(b) => self.cx.update(b),
            Value::Text(s) => self.cx.update(s.as_bytes()),
            Value::RawText(b) => self.cx.update(b),
            other => {
                let s = other.to_text_lossy();
                self.cx.update(s.as_bytes());
            }
        }
        Ok(())
    }

    fn finalize(&mut self) -> sqliters::Result<RuntimeValue> {
        if !self.cx.initialized {
            return Ok(RuntimeValue::plain(Value::Null));
        }
        let digest = self.cx.finalize_20();
        Ok(RuntimeValue::plain(Value::Blob(digest.to_vec())))
    }
}

fn hash_register(db: &Connection) -> sqliters::Result<()> {
    let flags = FunctionFlags::DETERMINISTIC | FunctionFlags::INNOCUOUS;
    db.create_scalar_function("hash", 1, flags, |args| {
        let Some(arg) = args.first() else {
            return Ok(RuntimeValue::plain(Value::Null));
        };
        if matches!(arg.value, Value::Null) {
            return Ok(RuntimeValue::plain(Value::Null));
        }
        let mut cx = HashContext::new(160);
        match &arg.value {
            Value::Blob(b) => cx.update(b),
            Value::Text(s) => cx.update(s.as_bytes()),
            Value::RawText(b) => cx.update(b),
            other => {
                let s = other.to_text_lossy();
                cx.update(s.as_bytes());
            }
        }
        Ok(RuntimeValue::plain(Value::Blob(cx.finalize_20().to_vec())))
    })?;
    db.create_aggregate_function("agghash", 1, flags, || {
        Box::new(AggHashState {
            cx: HashContext {
                s: [0; 25],
                n_rate: 0,
                n_loaded: 0,
                initialized: false,
            },
        })
    })
}

// ---------------------------------------------------------------------------
// Shell escaping & hex filename encoding (`sqlite3_rsync.c:410-650`)
// ---------------------------------------------------------------------------

const SAFE_CHAR: [u8; 256] = [
    2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, // 0x00
    2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, // 0x10
    1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, // 0x20
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 1, // 0x30
    1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // 0x40
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 0, // 0x50
    1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // 0x60
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 1, // 0x70
    2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, // 0x80
    2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, // 0x90
    2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, // 0xa0
    2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, // 0xb0
    3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, // 0xc0
    3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, // 0xd0
    4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, // 0xe0
    5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, // 0xf0
];

fn need_escape(z: &str) -> bool {
    z.bytes().any(|b| SAFE_CHAR[usize::from(b)] != 0)
}

fn is_ap_hex(z: &str) -> bool {
    z.len().is_multiple_of(2) && z.bytes().all(|b| (b'A'..=b'P').contains(&b))
}

/// `append_escaped_arg` (`sqlite3_rsync.c:511-585`).
fn append_escaped_arg(out: &mut String, z_in: &str, is_filename: i32, n_hex_encode: &mut i32) {
    if let Some(last) = out.as_bytes().last()
        && !last.is_ascii_whitespace()
    {
        out.push(' ');
    }
    if !need_escape(z_in) {
        if (is_filename >= 1 && z_in.starts_with('-')) || (is_filename == 2 && is_ap_hex(z_in)) {
            out.push_str("./");
        }
        out.push_str(z_in);
    } else if is_filename == 2 {
        for b in z_in.bytes() {
            out.push((b'A' + ((b >> 4) & 0x0f)) as char);
            out.push((b'A' + (b & 0x0f)) as char);
        }
        *n_hex_encode += 1;
    } else {
        out.push('\'');
        if is_filename != 0 && z_in.starts_with('-') {
            out.push_str("./");
        }
        let mut rest = z_in;
        while let Some(pos) = rest.find('\'') {
            out.push_str(&rest[..pos]);
            out.push_str("'\\''");
            rest = &rest[pos + 1..];
        }
        out.push_str(rest);
        out.push('\'');
    }
}

fn add_path_argument(out: &mut String, n_hex_encode: &mut i32) {
    append_escaped_arg(
        out,
        "PATH=$HOME/bin:/usr/local/bin:/opt/homebrew/bin:/opt/local/bin:$PATH",
        0,
        n_hex_encode,
    );
}

fn decode_filename(z_in: &str) -> String {
    if !is_ap_hex(z_in) {
        return z_in.to_string();
    }
    let bytes = z_in.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.as_chunks::<2>().0 {
        out.push(((pair[0] - b'A') << 4) | (pair[1] - b'A'));
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn file_tail(z: &str) -> &str {
    match z.rfind('/') {
        Some(pos) => &z[pos + 1..],
        None => z,
    }
}

/// `hostSeparator` (`sqlite3_rsync.c:3156-3173`).
fn host_separator(z: &str) -> Option<usize> {
    let colon = z.find(':')?;
    if z[..colon].contains('/') || z[..colon].contains('\\') {
        return None;
    }
    Some(colon)
}

fn num_vs(z: &str) -> u8 {
    let Some(mut rest) = z.strip_prefix('-') else {
        return 0;
    };
    if let Some(r) = rest.strip_prefix('-') {
        rest = r;
    }
    if !rest.is_empty() && rest.bytes().all(|b| b == b'v') {
        rest.len().min(255) as u8
    } else {
        0
    }
}

fn current_time_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn escape_single_quotes(s: &str) -> String {
    s.replace('\'', "''")
}

fn sql_quote_q(s: &str) -> String {
    format!("'{}'", escape_single_quotes(s))
}

fn parse_c_int(s: &str) -> i32 {
    let s = s.trim_start();
    let (neg, rest) = if let Some(r) = s.strip_prefix('-') {
        (true, r)
    } else if let Some(r) = s.strip_prefix('+') {
        (false, r)
    } else {
        (false, s)
    };
    let mut val: i64 = 0;
    for ch in rest.chars() {
        let Some(d) = ch.to_digit(10) else { break };
        val = val.saturating_mul(10).saturating_add(i64::from(d));
    }
    if neg {
        val.saturating_neg() as i32
    } else {
        val as i32
    }
}

fn parse_c_i64(s: &str) -> i64 {
    let s = s.trim_start();
    let (neg, rest) = if let Some(r) = s.strip_prefix('-') {
        (true, r)
    } else if let Some(r) = s.strip_prefix('+') {
        (false, r)
    } else {
        (false, s)
    };
    let mut val: i64 = 0;
    for ch in rest.chars() {
        let Some(d) = ch.to_digit(10) else { break };
        val = val.saturating_mul(10).saturating_add(i64::from(d));
    }
    if neg {
        val.saturating_neg()
    } else {
        val
    }
}

// ---------------------------------------------------------------------------
// Pipe / Stdio Wire Streams (`pIn` / `pOut`)
// ---------------------------------------------------------------------------

enum WireIn {
    #[cfg(not(unix))]
    Stdin(io::Stdin),
    #[cfg(unix)]
    RawFile(File),
    Pipe(ChildStdout),
}

impl Read for WireIn {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            #[cfg(not(unix))]
            WireIn::Stdin(s) => s.read(buf),
            #[cfg(unix)]
            WireIn::RawFile(f) => f.read(buf),
            WireIn::Pipe(p) => p.read(buf),
        }
    }
}

impl WireIn {
    fn stdio_in() -> Self {
        #[cfg(unix)]
        {
            let owned = io::stdin()
                .as_fd()
                .try_clone_to_owned()
                .expect("clone stdin fd");
            WireIn::RawFile(File::from(owned))
        }
        #[cfg(not(unix))]
        {
            WireIn::Stdin(io::stdin())
        }
    }

    #[cfg(unix)]
    fn raw_fd(&self) -> std::os::fd::RawFd {
        match self {
            WireIn::RawFile(f) => f.as_raw_fd(),
            WireIn::Pipe(p) => p.as_raw_fd(),
        }
    }
}

enum WireOut {
    #[cfg(not(unix))]
    Stdout(io::Stdout),
    #[cfg(unix)]
    RawFile(File),
    Pipe(ChildStdin),
}

impl Write for WireOut {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            #[cfg(not(unix))]
            WireOut::Stdout(s) => s.write(buf),
            #[cfg(unix)]
            WireOut::RawFile(f) => f.write(buf),
            WireOut::Pipe(p) => p.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            #[cfg(not(unix))]
            WireOut::Stdout(s) => s.flush(),
            #[cfg(unix)]
            WireOut::RawFile(f) => f.flush(),
            WireOut::Pipe(p) => p.flush(),
        }
    }
}

impl WireOut {
    fn stdio_out() -> Self {
        #[cfg(unix)]
        {
            let owned = io::stdout()
                .as_fd()
                .try_clone_to_owned()
                .expect("clone stdout fd");
            WireOut::RawFile(File::from(owned))
        }
        #[cfg(not(unix))]
        {
            WireOut::Stdout(io::stdout())
        }
    }

    #[cfg(unix)]
    fn raw_fd(&self) -> std::os::fd::RawFd {
        match self {
            WireOut::RawFile(f) => f.as_raw_fd(),
            WireOut::Pipe(p) => p.as_raw_fd(),
        }
    }
}

struct WireStream {
    in_buf: Option<BufReader<WireIn>>,
    in_raw: Option<WireIn>,
    out_buf: BufWriter<WireOut>,
}

impl WireStream {
    fn new(wire_in: WireIn, wire_out: WireOut, unbuffered_in: bool) -> Self {
        if unbuffered_in {
            Self {
                in_buf: None,
                in_raw: Some(wire_in),
                out_buf: BufWriter::new(wire_out),
            }
        } else {
            Self {
                in_buf: Some(BufReader::new(wire_in)),
                in_raw: None,
                out_buf: BufWriter::new(wire_out),
            }
        }
    }

    fn set_unbuffered_in(&mut self) {
        if let Some(br) = self.in_buf.take() {
            self.in_raw = Some(br.into_inner());
        }
    }

    fn has_buffered_in(&self) -> bool {
        self.in_buf
            .as_ref()
            .is_some_and(|b| !b.buffer().is_empty())
    }

    #[cfg(unix)]
    fn in_raw_fd(&self) -> std::os::fd::RawFd {
        if let Some(ref b) = self.in_buf {
            b.get_ref().raw_fd()
        } else {
            self.in_raw.as_ref().unwrap().raw_fd()
        }
    }

    #[cfg(unix)]
    fn out_raw_fd(&self) -> std::os::fd::RawFd {
        self.out_buf.get_ref().raw_fd()
    }

    fn read_some(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let mut total = 0usize;
        while total < buf.len() {
            let res = if let Some(ref mut br) = self.in_buf {
                br.read(&mut buf[total..])
            } else {
                self.in_raw.as_mut().unwrap().read(&mut buf[total..])
            };
            match res {
                Ok(0) => break,
                Ok(n) => total += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(total)
    }

    fn write_all(&mut self, data: &[u8]) -> io::Result<()> {
        self.out_buf.write_all(data)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.out_buf.flush()
    }
}

struct ChildProcess {
    child: Child,
}

fn popen2(z_cmd: &str) -> io::Result<(WireStream, ChildProcess)> {
    ignore_sigpipe();
    let mut child = Command::new("/bin/sh")
        .arg("-c")
        .arg(z_cmd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()?;
    let c_in = child.stdin.take().ok_or_else(|| io::Error::other("missing stdin"))?;
    let c_out = child.stdout.take().ok_or_else(|| io::Error::other("missing stdout"))?;
    Ok((
        WireStream::new(WireIn::Pipe(c_out), WireOut::Pipe(c_in), false),
        ChildProcess { child },
    ))
}

fn pclose2(wire: Option<WireStream>, mut cp: ChildProcess) -> i32 {
    drop(wire);
    match cp.child.wait() {
        Ok(status) => {
            if let Some(code) = status.code() {
                code
            } else {
                #[cfg(unix)]
                {
                    status.signal().unwrap_or(0)
                }
                #[cfg(not(unix))]
                {
                    1
                }
            }
        }
        Err(_) => 0,
    }
}

// ---------------------------------------------------------------------------
// SQLiteRsync context (`sqlite3_rsync.c:48-87`)
// ---------------------------------------------------------------------------

struct SqliteRsync {
    z_origin: String,
    z_replica: String,
    z_err_file: Option<String>,
    z_debug_file: Option<String>,
    wire: Option<WireStream>,
    log_file: Option<BufWriter<File>>,
    debug_file: Option<BufWriter<File>>,
    db: Option<Connection>,
    n_err: i32,
    n_wr_err: i32,
    e_verbose: u8,
    b_comm_check: bool,
    is_remote: bool,
    is_replica: bool,
    i_protocol: u8,
    wrong_encoding: bool,
    b_wal_only: bool,
    b_watch: bool,
    b_synced: bool,
    b_first_copy: bool,
    n_out: u64,
    n_in: u64,
    n_page: u32,
    sz_page: u32,
    n_hash_sent: u64,
    n_round: u32,
    n_page_sent: u32,
    n_fault: u32,
    n_wr_timeout: u32,
    mx_wal: i64,
    ms_delay: u32,
    b_stall: bool,
    b_flood: bool,
    b_ckpt_fault: bool,
    b_stall_hash: bool,
    b_stall_origin: bool,
}

impl SqliteRsync {
    fn new() -> Self {
        Self {
            z_origin: String::new(),
            z_replica: String::new(),
            z_err_file: None,
            z_debug_file: None,
            wire: None,
            log_file: None,
            debug_file: None,
            db: None,
            n_err: 0,
            n_wr_err: 0,
            e_verbose: 0,
            b_comm_check: false,
            is_remote: false,
            is_replica: false,
            i_protocol: PROTOCOL_VERSION,
            wrong_encoding: false,
            b_wal_only: false,
            b_watch: false,
            b_synced: false,
            b_first_copy: false,
            n_out: 0,
            n_in: 0,
            n_page: 0,
            sz_page: 0,
            n_hash_sent: 0,
            n_round: 0,
            n_page_sent: 0,
            n_fault: 0,
            n_wr_timeout: 0,
            mx_wal: 0,
            ms_delay: 0,
            b_stall: false,
            b_flood: false,
            b_ckpt_fault: false,
            b_stall_hash: false,
            b_stall_origin: false,
        }
    }

    fn log_error(&mut self, msg: &str) {
        if let Some(ref path) = self.z_err_file
            && let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path)
        {
            let _ = f.write_all(msg.as_bytes());
        }
        self.n_err += 1;
    }

    fn debug_message(&mut self, msg: &str) {
        if let Some(ref path) = self.z_debug_file {
            if self.debug_file.is_none()
                && let Ok(f) = File::create(path)
            {
                self.debug_file = Some(BufWriter::new(f));
            }
            if let Some(ref mut df) = self.debug_file {
                let _ = df.write_all(msg.as_bytes());
                let _ = df.flush();
            }
        }
    }

    fn watch_timeout(&self) -> u32 {
        if self.n_wr_timeout != 0 {
            self.n_wr_timeout
        } else {
            WATCH_WRITE_TIMEOUT
        }
    }

    fn watch_send_timeout(&self, n_new: u32) -> u32 {
        let mut n = i64::from(self.watch_timeout());
        n += n * ((i64::from(n_new) * i64::from(self.sz_page)) >> 22);
        n.min(100_000_000) as u32
    }

    fn replica_deadline(&self, on: bool) {
        if self.b_synced || self.b_first_copy {
            watch_deadline(if on { self.watch_timeout() } else { 0 });
        }
    }

    fn flush_out(&mut self) {
        if let Some(ref mut w) = self.wire
            && w.flush().is_err()
        {
            self.n_wr_err += 1;
            self.n_err += 1;
        }
    }

    fn write_byte(&mut self, c: u8) {
        if let Some(ref mut lf) = self.log_file {
            let _ = lf.write_all(&[c]);
        }
        if let Some(ref mut w) = self.wire {
            if w.write_all(&[c]).is_err() {
                self.n_wr_err += 1;
                self.n_err += 1;
                return;
            }
            self.n_out += 1;
        }
    }

    fn write_u32(&mut self, x: u32) -> bool {
        let buf = x.to_be_bytes();
        if let Some(ref mut lf) = self.log_file {
            let _ = lf.write_all(&buf);
        }
        if let Some(ref mut w) = self.wire {
            if w.write_all(&buf).is_err() {
                self.log_error(&format!("failed to write 32-bit integer 0x{x:x}\n"));
                self.n_wr_err += 1;
                return false;
            }
            self.n_out += 4;
            true
        } else {
            false
        }
    }

    fn write_pow2(&mut self, mut c: u32) {
        if c == 0 || (c & (c - 1)) != 0 {
            self.log_error(&format!("trying to read invalid page size {c}\n"));
        }
        let mut n = 0u8;
        while c > 1 {
            c /= 2;
            n += 1;
        }
        self.write_byte(n);
    }

    fn write_bytes(&mut self, data: &[u8]) {
        if let Some(ref mut lf) = self.log_file {
            let _ = lf.write_all(data);
        }
        if let Some(ref mut w) = self.wire {
            if w.write_all(data).is_ok() {
                self.n_out += data.len() as u64;
            } else {
                self.log_error(&format!("failed to write {} bytes\n", data.len()));
                self.n_wr_err += 1;
            }
        }
    }

    fn read_byte(&mut self) -> Option<u8> {
        let mut b = [0u8; 1];
        let w = self.wire.as_mut()?;
        match w.read_some(&mut b) {
            Ok(1) => {
                self.n_in += 1;
                Some(b[0])
            }
            _ => None,
        }
    }

    fn read_u32(&mut self) -> Option<u32> {
        let mut buf = [0u8; 4];
        let w = self.wire.as_mut()?;
        match w.read_some(&mut buf) {
            Ok(4) => {
                self.n_in += 4;
                Some(u32::from_be_bytes(buf))
            }
            _ => {
                self.log_error("failed to read a 32-bit integer\n");
                None
            }
        }
    }

    fn read_pow2(&mut self) -> u32 {
        match self.read_byte() {
            Some(x) if x <= 16 => 1u32 << x,
            other => {
                let v = other.map_or(-1, i32::from);
                self.log_error(&format!("read invalid page size {v}\n"));
                0
            }
        }
    }

    fn read_bytes(&mut self, buf: &mut [u8]) -> bool {
        let Some(ref mut w) = self.wire else {
            self.log_error(&format!("failed to read {} bytes\n", buf.len()));
            return false;
        };
        match w.read_some(buf) {
            Ok(n) if n == buf.len() => {
                self.n_in += n as u64;
                true
            }
            _ => {
                self.log_error(&format!("failed to read {} bytes\n", buf.len()));
                false
            }
        }
    }

    fn discard_bytes(&mut self, mut n_byte: usize) {
        let mut buf = [0u8; 4096];
        while n_byte > 0 {
            let chunk = n_byte.min(buf.len());
            let got = match self.wire.as_mut() {
                Some(w) => w.read_some(&mut buf[..chunk]).unwrap_or(0),
                None => 0,
            };
            self.n_in += got as u64;
            if got < chunk {
                self.log_error(&format!("failed to read {n_byte} bytes\n"));
                return;
            }
            n_byte -= chunk;
        }
    }

    fn report_error(&mut self, msg: &str) {
        let bytes = msg.as_bytes();
        if self.is_remote {
            let tag = if self.is_replica {
                REPLICA_ERROR
            } else {
                ORIGIN_ERROR
            };
            if let Some(ref mut w) = self.wire {
                let _ = w.write_all(&[tag]);
            }
            self.write_u32(bytes.len() as u32);
            self.write_bytes(bytes);
            self.flush_out();
        } else {
            eprintln!("{msg}");
        }
        self.log_error(&format!("{msg}\n"));
    }

    fn info_msg(&mut self, msg: &str) {
        let bytes = msg.as_bytes();
        if self.is_remote {
            let tag = if self.is_replica {
                REPLICA_MSG
            } else {
                ORIGIN_MSG
            };
            if let Some(ref mut w) = self.wire {
                let _ = w.write_all(&[tag]);
            }
            self.write_u32(bytes.len() as u32);
            self.write_bytes(bytes);
            self.flush_out();
        } else {
            println!("{msg}");
            let _ = io::stdout().flush();
        }
    }

    fn read_and_display_message(&mut self, c: u8) -> u32 {
        let is_err = c == ORIGIN_ERROR || c == REPLICA_ERROR;
        let prefix = if is_err { "ERROR: " } else { "" };
        let n = self.read_u32().unwrap_or(0);
        if n == 0 {
            if is_err {
                eprintln!("ERROR: unknown (possibly out-of-memory)");
            }
            return 0;
        }
        let n_usize = n as usize;
        let n_keep = n_usize.min(MX_MSG_TEXT);
        let mut msg = vec![0u8; n_keep];
        let got = match self.wire.as_mut() {
            Some(w) => w.read_some(&mut msg).unwrap_or(0),
            None => 0,
        };
        self.n_in += got as u64;
        if got < n_keep {
            self.log_error(&format!("failed to read {n_keep} bytes\n"));
        } else if n_usize > n_keep {
            self.discard_bytes(n_usize - n_keep);
        }
        msg.truncate(got);
        for b in &mut msg {
            if (*b < 0x20 && *b != b'\n' && *b != b'\t') || *b == 0x7f {
                *b = b'?';
            }
        }
        let text = String::from_utf8_lossy(&msg);
        let trunc = if n_usize > n_keep { " (truncated)" } else { "" };
        eprintln!("{prefix}{text}{trunc}");
        if is_err {
            self.log_error(&format!("{prefix}{text}\n"));
        }
        n
    }

    fn prepare_stmt(&mut self, sql: &str) -> Option<Statement> {
        let res = self.db.as_ref().map(|db| db.prepare(sql));
        match res {
            Some(Ok(stmt)) => Some(stmt),
            Some(Err(err)) => {
                self.report_error(&format!("unable to prepare SQL [{sql}]: {}", err.message));
                None
            }
            None => {
                self.report_error(&format!("unable to prepare SQL [{sql}]: no database"));
                None
            }
        }
    }

    fn run_sql(&mut self, sql: &str) {
        let Some(mut stmt) = self.prepare_stmt(sql) else {
            return;
        };
        let mut rc = stmt.step();
        if matches!(rc, Ok(StepResult::Row(_))) {
            rc = stmt.step();
        }
        if let Err(err) = rc {
            if sql.starts_with("ATTACH ") && err.message.contains("must use the same text encoding")
            {
                self.wrong_encoding = true;
            } else {
                self.report_error(&format!("SQL statement [{sql}] failed: {}", err.message));
            }
        }
    }

    fn run_sql_return_u32(&mut self, sql: &str) -> Option<u32> {
        let mut stmt = self.prepare_stmt(sql)?;
        match stmt.step() {
            Ok(StepResult::Row(row)) => Some((row.get_i64(0).unwrap_or(0) as u64 & 0xffff_ffff) as u32),
            Ok(StepResult::Done) => {
                self.report_error(&format!("SQL statement [{sql}] failed: no row"));
                None
            }
            Err(err) => {
                self.report_error(&format!("SQL statement [{sql}] failed: {}", err.message));
                None
            }
        }
    }

    fn run_sql_return_text(&mut self, sql: &str) -> Option<String> {
        let mut stmt = self.prepare_stmt(sql)?;
        match stmt.step() {
            Ok(StepResult::Row(row)) => {
                let mut s = match row.get(0) {
                    Some(Value::Null) | None => String::new(),
                    Some(v) => v.to_text_lossy(),
                };
                if s.len() > 99 {
                    s.truncate(99);
                }
                Some(s)
            }
            Ok(StepResult::Done) => {
                self.report_error(&format!("SQL statement [{sql}] failed: no row"));
                None
            }
            Err(err) => {
                self.report_error(&format!("SQL statement [{sql}] failed: {}", err.message));
                None
            }
        }
    }

    fn close_db(&mut self) {
        self.db = None;
    }

    /// `walPosition` (`sqlite3_rsync.c:1716-1737`).
    fn wal_position(&mut self) -> Option<(u32, [u8; 8])> {
        let res = self.db.as_ref().map(|db| db.snapshot_get("main"));
        match res {
            Some(Ok(snap)) => {
                let raw = snap.to_bytes();
                let n_frame = u32::from_ne_bytes(raw[16..20].try_into().unwrap());
                let mut salt = [0u8; 8];
                salt.copy_from_slice(&raw[32..40]);
                Some((n_frame, salt))
            }
            Some(Err(err)) if err.code == ErrorCode::Error => Some((0, [0u8; 8])),
            Some(Err(err)) => {
                self.report_error(&format!(
                    "cannot determine the WAL position: {}",
                    err.message
                ));
                None
            }
            None => {
                self.report_error("cannot determine the WAL position: no database");
                None
            }
        }
    }

    /// `recordWalPages` (`sqlite3_rsync.c:1749-1786`).
    fn record_wal_pages(&mut self, i_first: u32, i_last: u32, a_salt: &[u8; 8]) {
        if i_first > i_last {
            return;
        }
        let wal_path = self.wal_path_for_main();
        let mut wal_file = match wal_path.and_then(|p| File::open(p).ok()) {
            Some(f) => f,
            None => {
                self.report_error("cannot access the WAL file of the origin");
                return;
            }
        };
        let Some(mut ins) = self.prepare_stmt("INSERT OR IGNORE INTO newPage VALUES(?1)") else {
            return;
        };
        let mut hdr = [0u8; 16];
        for i in i_first..=i_last {
            let offset = 32u64 + u64::from(i - 1) * (u64::from(self.sz_page) + 24);
            if wal_file.seek(SeekFrom::Start(offset)).is_err()
                || wal_file.read_exact(&mut hdr).is_err()
            {
                self.report_error(&format!("cannot read frame {i} of the WAL: error 10"));
                break;
            }
            if &hdr[8..16] != a_salt {
                self.report_error(&format!("frame {i} of the WAL has been overwritten"));
                break;
            }
            let pgno = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
            let _ = ins.bind(1, Value::Integer(i64::from(pgno)));
            match ins.step() {
                Ok(StepResult::Done) => {}
                Ok(StepResult::Row(_)) => {}
                Err(err) => {
                    self.report_error(&format!(
                        "SQL statement [INSERT OR IGNORE INTO newPage VALUES(?1)] failed: {}",
                        err.message
                    ));
                    break;
                }
            }
            let _ = ins.reset();
        }
    }

    fn wal_path_for_main(&self) -> Option<PathBuf> {
        let p = self.db.as_ref()?.db_filename("main")?;
        let mut os = p.into_os_string();
        os.push("-wal");
        Some(PathBuf::from(os))
    }

    /// `pageStep` (`sqlite3_rsync.c:1794-1800`).
    fn page_step(&mut self, stmt: &mut Statement) -> sqliters::Result<StepResult> {
        if self.n_fault > 0 && self.n_page_sent >= self.n_fault {
            self.report_error(&format!("simulated failure after {} pages", self.n_page_sent));
            return Err(sqliters::SqliteError::new(
                ErrorCode::IoErr,
                "simulated failure",
            ));
        }
        stmt.step()
    }

    /// `sendNewPages` (`sqlite3_rsync.c:1819-1870`).
    fn send_new_pages(&mut self, n_page: u32) {
        let Some(n_new) = self.run_sql_return_u32("SELECT count(*) FROM newPage") else {
            return;
        };
        let sql = "SELECT pgno, data FROM newPage CROSS JOIN sqlite_dbpage('main') USING(pgno)";
        let Some(mut stmt) = self.prepare_stmt(sql) else {
            return;
        };
        watch_deadline(self.watch_send_timeout(n_new));
        let mut n_sent = 0u32;
        loop {
            if self.n_err != 0 || self.n_wr_err != 0 {
                break;
            }
            match self.page_step(&mut stmt) {
                Ok(StepResult::Row(row)) => {
                    let pgno = row.get_i64(0).unwrap_or(0) as u32;
                    let content = row.get_blob(1);
                    let Some(bytes) = content else {
                        self.report_error(&format!(
                            "page {pgno} of the origin is not {} bytes",
                            self.sz_page
                        ));
                        break;
                    };
                    if bytes.len() != self.sz_page as usize {
                        self.report_error(&format!(
                            "page {pgno} of the origin is not {} bytes",
                            self.sz_page
                        ));
                        break;
                    }
                    self.write_byte(ORIGIN_PAGE);
                    self.write_u32(pgno);
                    self.write_bytes(bytes);
                    self.n_page_sent += 1;
                    n_sent += 1;
                    if self.z_debug_file.is_some() {
                        self.debug_message(&format!("-> ORIGIN_PAGE {pgno}\n"));
                    }
                }
                Ok(StepResult::Done) => break,
                Err(err) => {
                    if self.n_err == 0 {
                        self.report_error(&format!(
                            "SQL statement [{sql}] failed: {}",
                            err.message
                        ));
                    }
                    break;
                }
            }
        }
        drop(stmt);
        if n_sent > 0 && self.n_err == 0 && self.n_wr_err == 0 {
            self.write_byte(ORIGIN_TXN);
            self.write_u32(n_page);
            if self.z_debug_file.is_some() {
                self.debug_message(&format!("-> ORIGIN_TXN {n_page}\n"));
            }
            self.flush_out();
            self.n_page = n_page;
            if self.e_verbose >= 2 {
                self.info_msg(&format!(
                    "sent {n_sent} pages, database is now {n_page} pages"
                ));
            }
        }
        watch_deadline(0);
        self.run_sql("DELETE FROM newPage");
    }

    fn watch_wait(
        &self,
        #[cfg(unix)] watcher: &sqliters::vfs::RsyncWalWatcher,
        ms: i32,
    ) -> u8 {
        if self
            .wire
            .as_ref()
            .is_some_and(WireStream::has_buffered_in)
        {
            return 0x01;
        }
        #[cfg(unix)]
        {
            let in_fd = self.wire.as_ref().unwrap().in_raw_fd();
            watcher.wait(in_fd, ms)
        }
        #[cfg(not(unix))]
        {
            thread::sleep(Duration::from_millis(ms.clamp(0, 100) as u64));
            0
        }
    }

    /// `originWatch` (`sqlite3_rsync.c:1961-2204`).
    fn origin_watch(&mut self) {
        install_stop_signals();
        let mx_wal = if self.mx_wal != 0 {
            self.mx_wal
        } else {
            WATCH_MAX_WAL
        };
        let n_timeout = self.watch_timeout();
        let ms_beat: i64 = (if n_timeout >= 10 { 100 } else { 250 }) * i64::from(n_timeout);
        let ms_wait: i32 = if ms_beat >= 2000 {
            1000
        } else {
            (ms_beat / 2) as i32
        };
        let mut tm_beat = current_time_ms() - ms_beat;
        let mut tm_asked: i64 = 0;
        let mut tm_due: i64 = 0;
        let mut n_last = self.n_page_sent;
        let mut rc_ckpt: Option<ErrorCode> = None;

        if self.n_err != 0 || self.n_wr_err != 0 {
            return;
        }
        let Some((mut n_frame, mut a_salt)) = self.wal_position() else {
            return;
        };
        self.run_sql("CREATE TEMP TABLE newPage(pgno INTEGER PRIMARY KEY)");
        let db_alt = match Connection::open_with_flags(&self.z_origin, OpenFlags::READWRITE) {
            Ok(c) => {
                let _ = c.busy_timeout(5000);
                c
            }
            Err(err) => {
                self.report_error(&format!(
                    "cannot open origin \"{}\": {}",
                    self.z_origin, err.message
                ));
                return;
            }
        };
        let mut db_alt = Some(db_alt);
        std::mem::swap(&mut self.db, &mut db_alt);
        self.run_sql("CREATE TEMP TABLE newPage(pgno INTEGER PRIMARY KEY)");
        std::mem::swap(&mut self.db, &mut db_alt);

        #[cfg(unix)]
        let watcher = {
            let wp = self.wal_path_for_main().unwrap_or_default();
            sqliters::vfs::RsyncWalWatcher::open(&wp)
        };

        let mut n_quick: i32 = 0;
        let mut b_ckpt = true;
        let mut n_over: u32 = 0;
        let mut b_no_wait = true;

        while self.n_err == 0 && self.n_wr_err == 0 && !watch_stop_requested() {
            let ms = if n_quick >= 4 {
                1
            } else if n_quick > 0 {
                10
            } else {
                ms_wait
            };
            let w = self.watch_wait(
                #[cfg(unix)]
                &watcher,
                if b_no_wait { 0 } else { ms },
            );
            b_no_wait = false;

            if w & 0x01 != 0 {
                let mut n = 1u32;
                watch_alarm_text("the replica took too long to send a message; stopping\n");
                watch_deadline(n_timeout);
                let c = self.read_byte();
                if let Some(ch) = c
                    && (ch == REPLICA_MSG || ch == REPLICA_ERROR)
                {
                    n = self.read_and_display_message(ch);
                }
                watch_deadline(0);
                if c.is_none() {
                    self.report_error("the connection to the replica closed unexpectedly");
                }
                if c != Some(REPLICA_MSG) {
                    break;
                }
                tm_asked = 0;
                n_last = 0;
                if n == 0 {
                    self.b_synced = true;
                }
            }
            watch_alarm_text("the replica took too long to accept data; stopping\n");
            if w & 0x02 != 0 {
                n_quick = 5;
            } else if n_quick > 0 {
                n_quick -= 1;
            }

            if self.b_synced {
                std::mem::swap(&mut self.db, &mut db_alt);
                self.run_sql("BEGIN");
                let Some(n_page) = self.run_sql_return_u32("PRAGMA page_count") else {
                    break;
                };
                let Some((n_new, a_new)) = self.wal_position() else {
                    break;
                };

                if n_new != n_frame || a_new != a_salt {
                    let n_before = self.n_page_sent;
                    if a_new != a_salt {
                        n_frame = 0;
                    }
                    self.record_wal_pages(n_frame + 1, n_new, &a_new);
                    self.send_new_pages(n_page);
                    if self.n_page_sent != n_before {
                        n_last += self.n_page_sent - n_before;
                        let tm_end = current_time_ms()
                            + 1000 * i64::from(self.watch_send_timeout(n_last));
                        if tm_asked != 0 && tm_end > tm_due {
                            tm_due = tm_end;
                        }
                    }
                    n_frame = n_new;
                    a_salt = a_new;
                    if n_frame >= WATCH_CKPT_FRAMES {
                        b_no_wait = true;
                    }
                    b_ckpt = true;
                    n_quick = 5;
                } else if b_ckpt && n_quick == 0 && n_frame >= WATCH_CKPT_FRAMES {
                    b_ckpt = false;
                    b_no_wait = true;
                }

                let sz_frame = i64::from(self.sz_page) + 24;
                if 32 + i64::from(n_frame) * sz_frame <= mx_wal {
                    n_over = 0;
                } else if n_over == 0 || n_frame < n_over {
                    n_over = n_frame;
                } else if i64::from(n_frame - n_over) * sz_frame > mx_wal / 4 {
                    self.report_error(&format!(
                        "the WAL of the origin has grown past {mx_wal} bytes; stopping"
                    ));
                }

                if let Some(ref old_db) = db_alt {
                    let _ = old_db.execute("COMMIT");
                }
            }

            let tm_now = current_time_ms();
            if tm_asked != 0 && tm_now < tm_asked {
                tm_asked = 0;
            }
            if self.n_err == 0 && tm_asked != 0 && tm_now > tm_due {
                self.report_error("the replica stopped answering; stopping");
            }
            if self.n_err == 0 && (tm_now - tm_beat >= ms_beat || tm_now < tm_beat || b_no_wait) {
                watch_deadline(n_timeout);
                self.write_byte(ORIGIN_MSG);
                self.write_u32(0);
                self.flush_out();
                watch_deadline(0);
                tm_beat = tm_now;
                if tm_asked == 0 {
                    tm_asked = tm_now;
                    tm_due = tm_now + 1000 * i64::from(self.watch_send_timeout(n_last));
                }
            }
            if b_no_wait && self.n_err == 0 {
                let ckpt_res: Result<(), ErrorCode> = if self.b_ckpt_fault {
                    Err(ErrorCode::IoErr)
                } else if let Some(ref old_db) = db_alt {
                    match old_db.wal_checkpoint_v2(Some("main"), WalCheckpointMode::Passive) {
                        Ok(_) => Ok(()),
                        Err(e) if matches!(e.code, ErrorCode::Busy | ErrorCode::Locked) => Ok(()),
                        Err(e) => Err(e.code),
                    }
                } else {
                    Ok(())
                };
                match ckpt_res {
                    Ok(()) => rc_ckpt = None,
                    Err(code) if rc_ckpt != Some(code) => {
                        rc_ckpt = Some(code);
                        watch_deadline(n_timeout);
                        self.info_msg(&format!(
                            "warning: checkpoint of the origin failed: {}; its WAL may grow",
                            code.as_str()
                        ));
                        watch_deadline(0);
                    }
                    Err(_) => {}
                }
                let tm_end = current_time_ms();
                if tm_asked != 0 && tm_end > tm_now {
                    tm_due += tm_end - tm_now;
                }
            }
        }
        drop(db_alt);
    }

    /// `originSide` (`sqlite3_rsync.c:2250-2575`).
    fn origin_side(&mut self) {
        let mut n_page = 0u32;
        let mut i_hash = 1u32;
        let mut n_hash = 1u32;
        let mut mx_hash = 0u32;
        let mut lock_byte_page = 0u32;
        let mut sz_pg = 0u32;
        let mut p_ck_hash: Option<Statement> = None;
        let mut p_ck_hash_n: Option<Statement> = None;
        let mut p_ins_hash: Option<Statement> = None;
        let mut b_timed = 0u8;
        let mut n_timeout = 0u32;
        let mut ms_beat = 0i64;
        let mut tm_wrote = 0i64;

        self.is_replica = false;
        if self.b_comm_check {
            let msg = format!(
                "origin  zOrigin={} zReplica={} isRemote={} protocol={}",
                sql_quote_q(&self.z_origin),
                sql_quote_q(&self.z_replica),
                u8::from(self.is_remote),
                self.i_protocol
            );
            self.info_msg(&msg);
            self.write_byte(ORIGIN_END);
            self.flush_out();
        } else {
            match Connection::open_with_flags(&self.z_origin, OpenFlags::READWRITE) {
                Ok(db) => {
                    let _ = db.busy_timeout(5000);
                    let _ = hash_register(&db);
                    self.db = Some(db);
                }
                Err(err) => {
                    self.report_error(&format!(
                        "cannot open origin \"{}\": {}",
                        self.z_origin, err.message
                    ));
                    self.close_db();
                    return;
                }
            }
            self.run_sql("BEGIN");
            if (self.b_wal_only || self.b_watch)
                && let Some(jm) = self.run_sql_return_text("PRAGMA journal_mode")
                && !jm.eq_ignore_ascii_case("wal")
            {
                self.report_error("Origin database is not in WAL mode");
            }
            if self.n_err == 0
                && let Some(np) = self.run_sql_return_u32("PRAGMA page_count")
            {
                n_page = np;
            }
            if self.n_err == 0
                && let Some(sp) = self.run_sql_return_u32("PRAGMA page_size")
            {
                sz_pg = sp;
            }
            if self.n_err == 0 {
                self.write_byte(ORIGIN_BEGIN);
                self.write_byte(self.i_protocol);
                self.write_pow2(sz_pg);
                self.write_u32(n_page);
                self.flush_out();
                if self.z_debug_file.is_some() {
                    let proto = self.i_protocol;
                    self.debug_message(&format!("-> ORIGIN_BEGIN {proto} {sz_pg} {n_page}\n"));
                }
                self.n_page = n_page;
                self.sz_page = sz_pg;
                lock_byte_page = (1u32 << 30) / sz_pg + 1;
            }
            if (self.b_watch || self.i_protocol >= 3) && self.n_err == 0 {
                n_timeout = self.watch_timeout();
                ms_beat = (if n_timeout >= 10 { 100 } else { 250 }) * i64::from(n_timeout);
                tm_wrote = current_time_ms() - ms_beat;
                b_timed = 1;
                watch_alarm_text("the replica took too long to send its hashes; stopping\n");
                watch_deadline(n_timeout);
            }
        }

        while self.n_err <= self.n_wr_err {
            let Some(c) = self.read_byte() else {
                break;
            };
            if c == REPLICA_END {
                break;
            }
            if b_timed == 1
                && self.n_err == 0
                && self.i_protocol >= 3
                && matches!(c, REPLICA_HASH | REPLICA_CONFIG | REPLICA_READY)
                && current_time_ms() - tm_wrote >= ms_beat
            {
                self.write_byte(ORIGIN_MSG);
                self.write_u32(0);
                self.flush_out();
                tm_wrote = current_time_ms();
                if self.b_stall_origin {
                    watch_deadline(0);
                    while self.read_byte().is_some() {}
                    break;
                }
            }
            match c {
                REPLICA_BEGIN => {
                    let new_protocol = self.read_byte().unwrap_or(0);
                    if self.z_debug_file.is_some() {
                        self.debug_message(&format!("<- REPLICA_BEGIN {new_protocol}\n"));
                    }
                    if self.b_watch && new_protocol < 3 {
                        self.report_error("the replica does not support --continuous");
                    } else if new_protocol < self.i_protocol {
                        self.i_protocol = new_protocol;
                        if new_protocol < 3 && b_timed != 0 {
                            watch_deadline(0);
                            b_timed = 0;
                        }
                        self.write_byte(ORIGIN_BEGIN);
                        self.write_byte(self.i_protocol);
                        self.write_pow2(self.sz_page);
                        self.write_u32(self.n_page);
                        self.flush_out();
                        if self.z_debug_file.is_some() {
                            let proto = self.i_protocol;
                            let sp = self.sz_page;
                            let np = self.n_page;
                            self.debug_message(&format!("-> ORIGIN_BEGIN {proto} {sp} {np}\n"));
                        }
                    } else {
                        self.report_error("Invalid REPLICA_BEGIN reply");
                    }
                }
                REPLICA_MSG | REPLICA_ERROR => {
                    self.read_and_display_message(c);
                }
                REPLICA_CONFIG => {
                    i_hash = self.read_u32().unwrap_or(0);
                    n_hash = self.read_u32().unwrap_or(0);
                    if self.z_debug_file.is_some() {
                        self.debug_message(&format!("<- REPLICA_CONFIG {i_hash} {n_hash}\n"));
                    }
                    if i_hash == 0 || n_hash == 0 {
                        self.report_error(&format!("invalid REPLICA_CONFIG {i_hash} {n_hash}"));
                    }
                }
                REPLICA_HASH => {
                    if p_ck_hash.is_none() {
                        self.run_sql(
                            "CREATE TEMP TABLE badHash(pgno INTEGER PRIMARY KEY, sz INT)",
                        );
                        p_ck_hash = self.prepare_stmt(
                            "SELECT hash(data)==?3 FROM sqlite_dbpage('main') WHERE pgno=?1",
                        );
                        if p_ck_hash.is_none() {
                            break;
                        }
                        p_ins_hash = self.prepare_stmt("INSERT INTO badHash VALUES(?1,?2)");
                        if p_ins_hash.is_none() {
                            break;
                        }
                    }
                    self.n_hash_sent += 1;
                    let mut hash_buf = [0u8; 20];
                    self.read_bytes(&mut hash_buf);
                    if i64::from(i_hash) + i64::from(n_hash) > 0xffff_ffff {
                        self.report_error(&format!("REPLICA_HASH past page {i_hash}"));
                        break;
                    }
                    let mut b_match = false;
                    if n_hash > 1 {
                        if p_ck_hash_n.is_none() {
                            p_ck_hash_n = self.prepare_stmt(
                                "WITH c(n) AS \
                                   (VALUES(?1) UNION ALL SELECT n+1 FROM c WHERE n<?2) \
                                 SELECT agghash(hash(data))==?3 \
                                   FROM c CROSS JOIN sqlite_dbpage('main') ON pgno=n",
                            );
                            if p_ck_hash_n.is_none() {
                                break;
                            }
                        }
                        let mut i_last = i64::from(i_hash) + i64::from(n_hash) - 1;
                        if i_last > i64::from(self.n_page) {
                            i_last = i64::from(self.n_page);
                        }
                        let stmt = p_ck_hash_n.as_mut().unwrap();
                        let _ = stmt.bind(1, Value::Integer(i64::from(i_hash)));
                        let _ = stmt.bind(2, Value::Integer(i_last));
                        let _ = stmt.bind(3, Value::Blob(hash_buf.to_vec()));
                        match stmt.step() {
                            Ok(StepResult::Row(row)) => {
                                b_match = row.get_i64(0).unwrap_or(0) != 0;
                            }
                            Ok(StepResult::Done) => {}
                            Err(err) => {
                                let msg = format!("SQL statement failed: {}", err.message);
                                self.report_error(&msg);
                            }
                        }
                        let _ = stmt.reset();
                    } else {
                        let stmt = p_ck_hash.as_mut().unwrap();
                        let _ = stmt.bind(1, Value::Integer(i64::from(i_hash)));
                        let _ = stmt.bind(3, Value::Blob(hash_buf.to_vec()));
                        match stmt.step() {
                            Ok(StepResult::Row(row)) => {
                                b_match = row.get_i64(0).unwrap_or(0) != 0;
                            }
                            Ok(StepResult::Done) => {}
                            Err(err) => {
                                let msg = format!("SQL statement failed: {}", err.message);
                                self.report_error(&msg);
                            }
                        }
                        let _ = stmt.reset();
                    }
                    if self.z_debug_file.is_some() {
                        let word = u32::from_ne_bytes(hash_buf[0..4].try_into().unwrap());
                        let tag = if b_match { "match" } else { "fail" };
                        self.debug_message(&format!(
                            "<- REPLICA_HASH {i_hash} {n_hash} {tag} {word:08x}...\n"
                        ));
                    }
                    if !b_match {
                        let stmt = p_ins_hash.as_mut().unwrap();
                        let _ = stmt.bind(1, Value::Integer(i64::from(i_hash)));
                        let _ = stmt.bind(2, Value::Integer(i64::from(n_hash)));
                        if let Err(err) = stmt.step() {
                            self.report_error(&format!(
                                "SQL statement [INSERT INTO badHash VALUES(?1,?2)] failed: {}",
                                err.message
                            ));
                        }
                        let _ = stmt.reset();
                    }
                    if i_hash + n_hash > mx_hash {
                        mx_hash = i_hash + n_hash;
                    }
                    i_hash += n_hash;
                }
                REPLICA_READY => {
                    if self.z_debug_file.is_some() {
                        self.debug_message("<- REPLICA_READY\n");
                    }
                    self.n_round += 1;
                    let mut n_multi = 0usize;
                    let Some(mut stmt) =
                        self.prepare_stmt("SELECT pgno, sz FROM badHash WHERE sz>1")
                    else {
                        break;
                    };
                    while let Ok(StepResult::Row(row)) = stmt.step() {
                        let pgno = row.get_i64(0).unwrap_or(0) as u32;
                        let cnt = row.get_i64(1).unwrap_or(0) as u32;
                        self.write_byte(ORIGIN_DETAIL);
                        self.write_u32(pgno);
                        self.write_u32(cnt);
                        n_multi += 1;
                        if self.z_debug_file.is_some() {
                            self.debug_message(&format!("-> ORIGIN_DETAIL {pgno} {cnt}\n"));
                        }
                    }
                    drop(stmt);
                    if n_multi > 0 {
                        self.run_sql("DELETE FROM badHash WHERE sz>1");
                        self.write_byte(ORIGIN_READY);
                        if self.z_debug_file.is_some() {
                            self.debug_message("-> ORIGIN_READY\n");
                        }
                    } else {
                        p_ck_hash = None;
                        p_ck_hash_n = None;
                        p_ins_hash = None;
                        if mx_hash <= self.n_page {
                            let start = if mx_hash == 0 { 1 } else { mx_hash };
                            let sql = format!(
                                "WITH RECURSIVE c(n) AS \
                                   (VALUES({start}) UNION ALL SELECT n+1 FROM c WHERE n<{}) \
                                 INSERT INTO badHash SELECT n, 1 FROM c",
                                self.n_page
                            );
                            if mx_hash == 0 {
                                // Ensure badHash exists when replica sent 0 hashes
                                self.run_sql(
                                    "CREATE TEMP TABLE IF NOT EXISTS badHash(pgno INTEGER PRIMARY KEY, sz INT)",
                                );
                            }
                            self.run_sql(&sql);
                        }
                        self.run_sql(&format!(
                            "DELETE FROM badHash WHERE pgno={lock_byte_page}"
                        ));
                        if b_timed != 0 {
                            let n_send = self
                                .run_sql_return_u32("SELECT count(*) FROM badHash")
                                .unwrap_or(0);
                            watch_alarm_text(
                                "the replica took too long to accept data; stopping\n",
                            );
                            watch_deadline(self.watch_send_timeout(n_send));
                        }
                        let page_sql =
                            "SELECT pgno, data FROM badHash JOIN sqlite_dbpage('main') USING(pgno)";
                        let Some(mut p_stmt) = self.prepare_stmt(page_sql) else {
                            break;
                        };
                        loop {
                            if self.n_err != 0 || self.n_wr_err != 0 {
                                break;
                            }
                            match self.page_step(&mut p_stmt) {
                                Ok(StepResult::Row(row)) => {
                                    let pgno = row.get_i64(0).unwrap_or(0) as u32;
                                    let Some(bytes) = row.get_blob(1) else {
                                        self.report_error(&format!(
                                            "page {pgno} of the origin is not {sz_pg} bytes"
                                        ));
                                        break;
                                    };
                                    if bytes.len() != sz_pg as usize {
                                        self.report_error(&format!(
                                            "page {pgno} of the origin is not {sz_pg} bytes"
                                        ));
                                        break;
                                    }
                                    self.write_byte(ORIGIN_PAGE);
                                    self.write_u32(pgno);
                                    self.write_bytes(bytes);
                                    self.n_page_sent += 1;
                                    if self.z_debug_file.is_some() {
                                        self.debug_message(&format!("-> ORIGIN_PAGE {pgno}\n"));
                                    }
                                }
                                Ok(StepResult::Done) => break,
                                Err(err) => {
                                    if self.n_err == 0 {
                                        self.report_error(&format!(
                                            "SQL statement [{page_sql}] failed: {}",
                                            err.message
                                        ));
                                    }
                                    break;
                                }
                            }
                        }
                        drop(p_stmt);

                        if self.n_err == 0 && self.n_wr_err == 0 {
                            self.write_byte(ORIGIN_TXN);
                            self.write_u32(n_page);
                            if self.z_debug_file.is_some() {
                                self.debug_message(&format!("-> ORIGIN_TXN {n_page}\n"));
                            }
                            if self.b_watch {
                                self.flush_out();
                                watch_deadline(0);
                                b_timed = 0;
                                self.origin_watch();
                                restore_default_signals();
                                watch_alarm_text("the replica side did not finish; stopping\n");
                                watch_deadline(self.watch_timeout());
                            }
                        }
                        self.write_byte(ORIGIN_END);
                        if b_timed != 0 {
                            b_timed = 2;
                        }
                    }
                    self.flush_out();
                }
                other => {
                    let n_in = self.n_in;
                    self.report_error(&format!(
                        "Unknown message 0x{other:02x} {n_in} bytes into conversation"
                    ));
                }
            }
            if b_timed != 0 {
                if b_timed == 1 {
                    watch_alarm_text(
                        "the replica took too long to send its hashes; stopping\n",
                    );
                } else {
                    watch_alarm_text("the replica side did not finish; stopping\n");
                }
                watch_deadline(n_timeout);
            }
        }
        if b_timed != 0 {
            watch_deadline(0);
        }
        drop(p_ck_hash);
        drop(p_ck_hash_n);
        drop(p_ins_hash);
        self.close_db();
    }

    /// `sendHashMessages` (`sqlite3_rsync.c:2593-2653`).
    fn send_hash_messages(&mut self, mut i_hash: u32, mut n_hash: u32) {
        let mut tm_flush = current_time_ms();
        let Some(mut stmt) = self.prepare_stmt(
            "SELECT if(npg==1, \
               (SELECT hash(data) FROM sqlite_dbpage('replica') WHERE pgno=fpg), \
               (WITH RECURSIVE c(n) AS \
                  (SELECT fpg UNION ALL SELECT n+1 FROM c WHERE n<fpg+npg-1) \
                SELECT agghash(hash(data)) \
                  FROM c CROSS JOIN sqlite_dbpage('replica') ON pgno=n)) AS hash, \
               fpg, \
               npg \
             FROM sendHash ORDER BY fpg",
        ) else {
            return;
        };
        while self.n_err == 0 && self.n_wr_err == 0 {
            match stmt.step() {
                Ok(StepResult::Row(row)) => {
                    let pgno = row.get_i64(1).unwrap_or(0) as u32;
                    let npg = row.get_i64(2).unwrap_or(0) as u32;
                    if pgno != i_hash || npg != n_hash {
                        self.write_byte(REPLICA_CONFIG);
                        self.write_u32(pgno);
                        self.write_u32(npg);
                        if self.z_debug_file.is_some() {
                            self.debug_message(&format!("-> REPLICA_CONFIG {pgno} {npg}\n"));
                        }
                    }
                    match row.get_blob(0) {
                        None => {
                            if self.z_debug_file.is_some() {
                                self.debug_message(&format!("# Oops: No hash for {pgno} {npg}\n"));
                            }
                        }
                        Some(a) if a.len() >= 20 => {
                            self.write_byte(REPLICA_HASH);
                            self.write_bytes(&a[..20]);
                            if self.z_debug_file.is_some() {
                                let word = u32::from_ne_bytes(a[0..4].try_into().unwrap());
                                self.debug_message(&format!(
                                    "-> REPLICA_HASH {pgno} {npg} ({word:08x}...)\n"
                                ));
                            }
                        }
                        Some(_) => {}
                    }
                    self.n_hash_sent += 1;
                    i_hash = pgno + npg;
                    n_hash = npg;
                    if current_time_ms() - tm_flush >= 1000 {
                        self.flush_out();
                        tm_flush = current_time_ms();
                    }
                }
                Ok(StepResult::Done) | Err(_) => break,
            }
        }
        drop(stmt);
        self.run_sql("DELETE FROM sendHash");
        self.write_byte(REPLICA_READY);
        self.flush_out();
        self.n_round += 1;
        if self.z_debug_file.is_some() {
            self.debug_message("-> REPLICA_READY\n");
        }
    }

    /// `subdivideHashRange` (`sqlite3_rsync.c:2660-2684`).
    fn subdivide_hash_range(&mut self, fpg: u32, npg: u32) {
        let n_chunk: u32 = if npg <= 30 {
            1
        } else if npg <= 1000 {
            30
        } else {
            1000
        };
        let i_end: u64 = u64::from(fpg) + u64::from(npg);
        let limit = i_end - u64::from(n_chunk);
        self.run_sql(&format!(
            "WITH RECURSIVE c(n) AS \
               (VALUES({fpg}) UNION ALL SELECT n+{n_chunk} FROM c WHERE n<{limit}) \
             REPLACE INTO sendHash(fpg,npg) \
              SELECT n, min({i_end}-n,{n_chunk}) FROM c"
        ));
    }

    /// `replicaStall` (`sqlite3_rsync.c:2691-2699`).
    fn replica_stall(&mut self) {
        self.replica_deadline(false);
        self.write_byte(REPLICA_MSG);
        self.write_u32(100);
        self.write_bytes(b"incomplete");
        self.flush_out();
        while self.read_byte().is_some() {}
    }

    /// `replicaFlood` (`sqlite3_rsync.c:2707-2727`).
    #[cfg(unix)]
    fn replica_flood(&mut self) {
        while self.n_err == 0 && self.n_wr_err == 0 {
            let Some(ref w) = self.wire else { break };
            if w.has_buffered_in() {
                return;
            }
            let rc = sqliters::vfs::rsync_poll_flood(w.in_raw_fd(), w.out_raw_fd());
            if rc != 0 {
                return;
            }
            self.write_byte(REPLICA_MSG);
            self.write_u32(0);
            self.flush_out();
        }
    }

    /// `replicaChanged` (`sqlite3_rsync.c:2737-2749`).
    fn replica_changed(&mut self, i_data_version: u32) -> bool {
        if self.n_err != 0 {
            return true;
        }
        let Some(i_now) = self.run_sql_return_u32("PRAGMA replica.data_version") else {
            return true;
        };
        if self.n_err != 0 {
            return true;
        }
        if i_now != i_data_version {
            self.report_error(
                "the replica was written by another connection and no longer matches the origin",
            );
            return true;
        }
        false
    }

    /// `cookieInit` (`sqlite3_rsync.c:2810`, trunk `cfac330` / `24abe16`).
    fn cookie_init(&mut self, ck: &mut SchemaCookie, n_page: u32) {
        *ck = SchemaCookie::default();
        if self.n_err != 0 || n_page == 0 {
            return;
        }
        let Some(mut stmt) =
            self.prepare_stmt("SELECT data FROM sqlite_dbpage('replica') WHERE pgno=1")
        else {
            return;
        };
        let sz = self.sz_page as usize;
        match stmt.step() {
            Ok(StepResult::Row(row))
                if row.get_blob(0).is_some_and(|b| b.len() == sz) =>
            {
                let b = row.get_blob(0).unwrap();
                ck.a_pg1 = b.to_vec();
                ck.i_replica = cookie_get(&ck.a_pg1);
                ck.i_origin = ck.i_replica;
            }
            Ok(_) => {
                self.report_error("cannot read page 1 of the replica: not an error");
            }
            Err(err) => {
                self.report_error(&format!(
                    "cannot read page 1 of the replica: {}",
                    err.message
                ));
            }
        }
        drop(stmt);
    }

    /// `cookieUpdate` (`sqlite3_rsync.c:2855`, trunk `24abe16`).
    fn cookie_update(&self, ck: &mut SchemaCookie, a_new: &mut [u8]) {
        let i_new = cookie_get(a_new);
        let inc = if self.b_synced {
            i_new != ck.i_origin
        } else {
            !ck.b_done
        };
        if inc {
            ck.i_replica = ck.i_replica.wrapping_add(1);
        }
        ck.i_origin = i_new;
        ck.b_done = true;
        cookie_put(a_new, ck.i_replica);
    }

    /// `cookieFinish` (`sqlite3_rsync.c:2873`, trunk `24abe16`).
    fn cookie_finish(&mut self, ck: &mut SchemaCookie, stmt: &mut Statement) {
        ck.b_done = true;
        ck.i_replica = ck.i_replica.wrapping_add(1);
        cookie_put(&mut ck.a_pg1, ck.i_replica);
        let sz = self.sz_page as usize;
        let _ = stmt.bind(1, Value::Integer(1));
        let _ = stmt.bind(2, Value::Blob(ck.a_pg1[..sz].to_vec()));
        if let Err(err) = stmt.step() {
            self.report_error(&format!(
                "cannot update the schema cookie: {}",
                err.message
            ));
        }
        let _ = stmt.reset();
    }

    /// `replicaSide` (`sqlite3_rsync.c:2808-3086`).
    fn replica_side(&mut self) {
        let mut p_ins: Option<Statement> = None;
        let mut e_jmode: u8 = 0;
        let mut i_data_version: u32 = 0;
        let mut n_replica_page: u32 = 0;
        let mut ck = SchemaCookie::default();
        let mut page_buf = vec![0u8; 65_536];

        self.is_replica = true;
        if self.b_flood
            && let Some(ref mut w) = self.wire
        {
            w.set_unbuffered_in();
        }
        if self.b_comm_check {
            let msg = format!(
                "replica zOrigin={} zReplica={} isRemote={} protocol={}",
                sql_quote_q(&self.z_origin),
                sql_quote_q(&self.z_replica),
                u8::from(self.is_remote),
                self.i_protocol
            );
            self.info_msg(&msg);
            self.write_byte(REPLICA_END);
            self.flush_out();
        }
        if self.i_protocol == 0 {
            self.i_protocol = PROTOCOL_VERSION;
        }

        while self.n_err <= self.n_wr_err {
            #[cfg(unix)]
            if self.b_flood && self.b_synced {
                self.replica_flood();
            }
            self.replica_deadline(true);
            let c = self.read_byte();
            if c.is_none() && self.b_watch && self.b_synced && self.n_err == 0 {
                self.report_error("the connection to the origin closed unexpectedly");
            }
            let Some(c) = c else { break };
            if c == ORIGIN_END {
                break;
            }
            match c {
                ORIGIN_MSG | ORIGIN_ERROR => {
                    let len = self.read_and_display_message(c);
                    if len != 0 || c != ORIGIN_MSG || self.n_err != 0 {
                        continue;
                    }
                    if self.b_synced {
                        if self.replica_changed(i_data_version) {
                            continue;
                        }
                        self.write_byte(REPLICA_MSG);
                        self.write_u32(0);
                        self.flush_out();
                    } else if self.db.is_some() && !self.b_first_copy {
                        watch_alarm_text("the origin sent no data for too long; stopping\n");
                        self.b_first_copy = true;
                    }
                }
                ORIGIN_BEGIN => {
                    p_ins = None;
                    self.close_db();
                    let i_protocol = self.read_byte().unwrap_or(0);
                    let sz_o_page = self.read_pow2();
                    let n_o_page = self.read_u32().unwrap_or(0);
                    if self.z_debug_file.is_some() {
                        self.debug_message(&format!(
                            "<- ORIGIN_BEGIN {i_protocol} {sz_o_page} {n_o_page}\n"
                        ));
                    }
                    if self.n_err != 0 {
                        continue;
                    }
                    self.replica_deadline(false);
                    if i_protocol > self.i_protocol {
                        let proto = self.i_protocol;
                        self.write_byte(REPLICA_BEGIN);
                        self.write_byte(proto);
                        self.flush_out();
                        if self.z_debug_file.is_some() {
                            self.debug_message(&format!("-> REPLICA_BEGIN {proto}\n"));
                        }
                        continue;
                    }
                    self.i_protocol = i_protocol;
                    self.n_page = n_o_page;
                    self.sz_page = sz_o_page;
                    match Connection::open_in_memory() {
                        Ok(db) => {
                            let _ = db.db_config_writable_schema(Some(true));
                            let _ = db.busy_timeout(5000);
                            self.db = Some(db);
                        }
                        Err(err) => {
                            self.report_error(&format!(
                                "cannot open in-memory database: {}",
                                err.message
                            ));
                            self.close_db();
                            p_ins = None;
                            continue;
                        }
                    }
                    let attach_q = sql_quote_q(&self.z_replica);
                    self.run_sql(&format!("ATTACH {attach_q} AS 'replica'"));
                    if self.wrong_encoding {
                        self.wrong_encoding = false;
                        self.run_sql("PRAGMA encoding=utf16le");
                        self.run_sql(&format!("ATTACH {attach_q} AS 'replica'"));
                        if self.wrong_encoding {
                            self.wrong_encoding = false;
                            self.run_sql("PRAGMA encoding=utf16be");
                            self.run_sql(&format!("Attach {attach_q} AS 'replica'"));
                        }
                    }
                    if self.n_err != 0 {
                        self.close_db();
                        p_ins = None;
                        continue;
                    }
                    self.run_sql("CREATE TABLE sendHash(fpg INTEGER PRIMARY KEY, npg INT)");
                    if let Some(ref db) = self.db {
                        let _ = hash_register(db);
                    }
                    let Some(mut n_r_page) = self.run_sql_return_u32("PRAGMA replica.page_count")
                    else {
                        continue;
                    };
                    if n_r_page == 0 {
                        self.run_sql(&format!("PRAGMA replica.page_size={sz_o_page}"));
                        self.run_sql("SELECT * FROM replica.sqlite_schema");
                    }
                    self.run_sql("BEGIN IMMEDIATE");
                    if let Some(jm) = self.run_sql_return_text("PRAGMA replica.journal_mode") {
                        if jm != "wal" {
                            if self.b_wal_only && n_r_page > 0 {
                                self.report_error("replica is not in WAL mode");
                                continue;
                            }
                            e_jmode = 1;
                        } else {
                            e_jmode = 2;
                        }
                    }
                    if let Some(np) = self.run_sql_return_u32("PRAGMA replica.page_count") {
                        n_r_page = np;
                    }
                    let sz_r_page = self
                        .run_sql_return_u32("PRAGMA replica.page_size")
                        .unwrap_or(0);
                    n_replica_page = n_r_page;
                    if sz_r_page != sz_o_page {
                        self.report_error(&format!(
                            "page size mismatch; origin is {sz_o_page} bytes and replica is {sz_r_page} bytes"
                        ));
                        continue;
                    }
                    self.cookie_init(&mut ck, n_r_page);
                    if self.n_err != 0 {
                        continue;
                    }
                    if self.i_protocol < 2 || n_r_page <= 100 {
                        if n_r_page > 0 {
                            self.run_sql(&format!(
                                "WITH RECURSIVE c(n) AS \
                                   (VALUES(1) UNION ALL SELECT n+1 FROM c WHERE n<{n_r_page}) \
                                 INSERT INTO sendHash(fpg, npg) SELECT n, 1 FROM c"
                            ));
                        }
                    } else {
                        self.run_sql("INSERT INTO sendHash VALUES(1,1)");
                        self.subdivide_hash_range(2, n_r_page - 1);
                    }
                    if self.b_stall_hash {
                        while self.read_byte().is_some() {}
                        self.n_err += 1;
                        continue;
                    }
                    self.send_hash_messages(1, 1);
                    self.run_sql("PRAGMA writable_schema=ON");
                }
                ORIGIN_DETAIL => {
                    let fpg = self.read_u32().unwrap_or(0);
                    let mut npg = self.read_u32().unwrap_or(0);
                    if self.z_debug_file.is_some() {
                        self.debug_message(&format!("<- ORIGIN_DETAIL {fpg} {npg}\n"));
                    }
                    if self.n_err != 0 {
                        continue;
                    }
                    if npg == 0 || fpg == 0 || fpg > n_replica_page {
                        self.report_error(&format!(
                            "invalid ORIGIN_DETAIL {fpg} {npg} for a replica of {n_replica_page} pages"
                        ));
                        continue;
                    }
                    if npg > n_replica_page - fpg + 1 {
                        npg = n_replica_page - fpg + 1;
                    }
                    self.subdivide_hash_range(fpg, npg);
                }
                ORIGIN_READY => {
                    if self.z_debug_file.is_some() {
                        self.debug_message("<- ORIGIN_READY\n");
                    }
                    self.replica_deadline(false);
                    self.send_hash_messages(0, 0);
                }
                ORIGIN_TXN => {
                    let n_o_page = self.read_u32().unwrap_or(0);
                    self.replica_deadline(false);
                    if self.z_debug_file.is_some() {
                        self.debug_message(&format!("<- ORIGIN_TXN {n_o_page}\n"));
                    }
                    let in_autocommit = self.db.as_ref().is_none_or(Connection::is_autocommit);
                    if in_autocommit {
                        self.report_error("ORIGIN_TXN received outside a transaction");
                        continue;
                    }
                    if self.n_err != 0 {
                        if p_ins.is_some() {
                            self.run_sql("ROLLBACK");
                        } else {
                            self.run_sql("COMMIT");
                        }
                    } else if let Some(stmt) = p_ins.as_mut() {
                        if !self.b_synced && !ck.b_done && n_replica_page > 0 {
                            self.cookie_finish(&mut ck, stmt);
                        }
                        if n_o_page < 0xffff_ffff {
                            let _ = stmt.bind(1, Value::Integer(i64::from(n_o_page) + 1));
                            let _ = stmt.bind(2, Value::Null);
                            if let Err(err) = stmt.step() {
                                self.report_error(&format!(
                                    "SQL statement [INSERT INTO sqlite_dbpage(pgno,data,schema)VALUES(?1,?2,'replica')] failed (pgno={n_o_page}, data=NULL): {}",
                                    err.message
                                ));
                            }
                            let _ = stmt.reset();
                        }
                        self.n_page = n_o_page;
                        self.run_sql("COMMIT");
                    } else {
                        self.run_sql("COMMIT");
                    }
                    if self.n_err == 0 {
                        if let Some(dv) = self.run_sql_return_u32("PRAGMA replica.data_version") {
                            i_data_version = dv;
                        }
                        if !self.b_synced {
                            watch_alarm_text("the origin sent no data for too long; stopping\n");
                        }
                        self.b_synced = true;
                        if self.b_stall {
                            self.replica_stall();
                        }
                    }
                }
                ORIGIN_PAGE => {
                    if self.ms_delay > 0 {
                        thread::sleep(Duration::from_millis(u64::from(self.ms_delay)));
                    }
                    let pgno = self.read_u32().unwrap_or(0);
                    if self.z_debug_file.is_some() {
                        self.debug_message(&format!("<- ORIGIN_PAGE {pgno}\n"));
                    }
                    if self.n_err != 0 {
                        continue;
                    }
                    let Some(ref db) = self.db else {
                        self.report_error("ORIGIN_PAGE received before ORIGIN_BEGIN");
                        continue;
                    };
                    if db.is_autocommit() {
                        self.replica_deadline(false);
                        self.run_sql("BEGIN IMMEDIATE");
                        if self.replica_changed(i_data_version) {
                            continue;
                        }
                        self.replica_deadline(true);
                    }
                    let sz = self.sz_page as usize;
                    if page_buf.len() < sz {
                        page_buf.resize(sz, 0);
                    }
                    self.read_bytes(&mut page_buf[..sz]);
                    if self.n_err != 0 {
                        continue;
                    }
                    if pgno == 1 && e_jmode == 2 && page_buf[18] == 1 {
                        page_buf[18] = 2;
                        page_buf[19] = 2;
                    }
                    self.n_page_sent += 1;
                    if pgno == 1 {
                        if !self.b_synced
                            && self.n_page == n_replica_page
                            && ck.a_pg1.len() >= sz
                            && same_page_one(&ck.a_pg1, &page_buf, sz)
                        {
                            // sqlite3_rsync.c:3227 (trunk 24abe16): do not write page 1 unless
                            // some other page changes too.
                            ck.i_origin = cookie_get(&page_buf);
                            continue;
                        }
                        self.cookie_update(&mut ck, &mut page_buf);
                    }
                    if p_ins.is_none() {
                        p_ins = self.prepare_stmt(
                            "INSERT INTO sqlite_dbpage(pgno,data,schema)VALUES(?1,?2,'replica')",
                        );
                        if p_ins.is_none() {
                            continue;
                        }
                    }
                    let stmt = p_ins.as_mut().unwrap();
                    let _ = stmt.bind(1, Value::Integer(i64::from(pgno)));
                    let _ = stmt.bind(2, Value::Blob(page_buf[..sz].to_vec()));
                    if let Err(err) = stmt.step() {
                        self.report_error(&format!(
                            "SQL statement [INSERT INTO sqlite_dbpage(pgno,data,schema)VALUES(?1,?2,'replica')] failed (pgno={pgno}): {}",
                            err.message
                        ));
                    }
                    let _ = stmt.reset();
                }
                other => {
                    let n_in = self.n_in;
                    self.report_error(&format!(
                        "Unknown message 0x{other:02x} {n_in} bytes into conversation"
                    ));
                }
            }
        }
        self.replica_deadline(false);
        drop(p_ins);
        self.close_db();
    }
}

/// `struct SchemaCookie` (`sqlite3_rsync.c:2781`, trunk `cfac330` / `24abe16`).
#[derive(Default)]
struct SchemaCookie {
    i_replica: u32,
    i_origin: u32,
    b_done: bool,
    a_pg1: Vec<u8>,
}

const COOKIE_OFFSET: usize = 40;

fn cookie_get(a: &[u8]) -> u32 {
    u32::from_be_bytes([
        a[COOKIE_OFFSET],
        a[COOKIE_OFFSET + 1],
        a[COOKIE_OFFSET + 2],
        a[COOKIE_OFFSET + 3],
    ])
}

fn cookie_put(a: &mut [u8], i_cookie: u32) {
    let b = i_cookie.to_be_bytes();
    a[COOKIE_OFFSET..COOKIE_OFFSET + 4].copy_from_slice(&b);
}

fn same_page_one(a: &[u8], b: &[u8], n: usize) -> bool {
    a[..24] == b[..24]
        && a[28..COOKIE_OFFSET] == b[28..COOKIE_OFFSET]
        && a[COOKIE_OFFSET + 4..92] == b[COOKIE_OFFSET + 4..92]
        && a[100..n] == b[100..n]
}

fn format_commas_i64(n: i64) -> String {
    sqlite3_mprintf(b"%,lld", &[Value::Integer(n)])
        .and_then(|b| String::from_utf8(b).ok())
        .unwrap_or_else(|| n.to_string())
}

fn format_commas_f64(r: f64) -> String {
    sqlite3_mprintf(b"%,.2f", &[Value::Real(r)])
        .and_then(|b| String::from_utf8(b).ok())
        .unwrap_or_else(|| format!("{r:.2}"))
}

fn cmdline_option_value(args: &[String], i: &mut usize) -> String {
    *i += 1;
    if *i >= args.len() {
        eprintln!(
            "{}: Error: missing argument to {}",
            args[0],
            args[args.len() - 1]
        );
        process::exit(1);
    }
    args[*i].clone()
}

fn main() {
    // Enable sqlite_dbpage and sqlite3_snapshot at runtime without changing default `sqliters`
    // CLI's `PRAGMA compile_options`.
    sqliters::types::set_dbpage_option(true);
    sqliters::types::set_snapshot_option(true);
    ignore_sigpipe();

    let args: Vec<String> = env::args().collect();
    let mut ctx = SqliteRsync::new();
    let mut is_origin = false;
    let mut is_replica = false;
    let mut z_ssh = "ssh".to_string();
    let mut i_port: i32 = 0;
    let mut b_compress = false;
    let mut z_exe = "sqlite3_rsync".to_string();
    let mut n_ssh_try: i32 = 0;
    let mut z_remote_err_file: Option<String> = None;
    let mut z_remote_debug_file: Option<String> = None;
    let mut n_encoded: i32 = 0;
    let mut b_dry_run = false;
    let mut has_origin = false;
    let mut has_replica = false;

    let mut i = 1usize;
    while i < args.len() {
        let raw = &args[i];
        let z = if raw.starts_with("--") && raw.len() > 2 {
            &raw[1..]
        } else {
            raw.as_str()
        };
        if z == "-origin" {
            is_origin = true;
        } else if z == "-replica" {
            is_replica = true;
        } else if num_vs(z) > 0 {
            ctx.e_verbose = ctx.e_verbose.saturating_add(num_vs(z));
        } else if z == "-protocol" {
            let v = parse_c_int(&cmdline_option_value(&args, &mut i));
            ctx.i_protocol = v.clamp(1, i32::from(PROTOCOL_VERSION)) as u8;
        } else if z == "-ssh" {
            z_ssh = cmdline_option_value(&args, &mut i);
        } else if z == "-port" || z == "-p" {
            let z_port = cmdline_option_value(&args, &mut i);
            i_port = parse_c_int(&z_port);
            if !(1..=65535).contains(&i_port) {
                eprintln!("invalid TCP port number: \"{z_port}\"");
                process::exit(1);
            }
        } else if z == "-exe" {
            z_exe = cmdline_option_value(&args, &mut i);
            if need_escape(&z_exe) {
                eprintln!("executable name uses special characters: \"{z_exe}\"");
                process::exit(1);
            }
        } else if z == "-wal-only" {
            ctx.b_wal_only = true;
        } else if z == "-compress" {
            b_compress = true;
        } else if z == "-continuous" || z == "-c" {
            ctx.b_watch = true;
        } else if z == "-fault-after" {
            let flag = args[i].clone();
            let n = parse_c_int(&cmdline_option_value(&args, &mut i));
            if n < 1 {
                eprintln!("invalid argument to {flag}");
                process::exit(1);
            }
            ctx.n_fault = n as u32;
        } else if z == "-write-timeout" {
            let flag = args[i].clone();
            let n = parse_c_int(&cmdline_option_value(&args, &mut i));
            if n < 1 {
                eprintln!("invalid argument to {flag}");
                process::exit(1);
            }
            ctx.n_wr_timeout = n as u32;
        } else if z == "-max-wal" {
            let flag = args[i].clone();
            let n = parse_c_i64(&cmdline_option_value(&args, &mut i));
            if n < 1 {
                eprintln!("invalid argument to {flag}");
                process::exit(1);
            }
            ctx.mx_wal = n;
        } else if z == "-slow-replica" {
            let flag = args[i].clone();
            let n = parse_c_int(&cmdline_option_value(&args, &mut i));
            if n < 1 {
                eprintln!("invalid argument to {flag}");
                process::exit(1);
            }
            ctx.ms_delay = n as u32;
        } else if z == "-stall-replica" {
            ctx.b_stall = true;
        } else if z == "-flood-replica" {
            ctx.b_flood = true;
        } else if z == "-fault-checkpoint" {
            ctx.b_ckpt_fault = true;
        } else if z == "-stall-hashes" {
            ctx.b_stall_hash = true;
        } else if z == "-stall-origin" {
            ctx.b_stall_origin = true;
        } else if z == "-encoded-filenames" {
            let flag = args[i].clone();
            n_encoded = parse_c_int(&cmdline_option_value(&args, &mut i));
            if n_encoded < 1 {
                eprintln!("invalid argument to {flag}");
                process::exit(1);
            }
        } else if z == "-version" {
            println!("{SQLITE_SOURCE_ID}");
            return;
        } else if z == "-help" || z == "--help" || z == "-?" {
            print!("{USAGE}");
            return;
        } else if z == "-logfile" {
            let z_log = cmdline_option_value(&args, &mut i);
            match File::create(&z_log) {
                Ok(f) => ctx.log_file = Some(BufWriter::new(f)),
                Err(_) => {
                    eprintln!("cannot open \"{z_log}\" for writing");
                    process::exit(1);
                }
            }
        } else if z == "-errorfile" {
            ctx.z_err_file = Some(cmdline_option_value(&args, &mut i));
        } else if z == "-remote-errorfile" {
            z_remote_err_file = Some(cmdline_option_value(&args, &mut i));
        } else if z == "-debugfile" {
            ctx.z_debug_file = Some(cmdline_option_value(&args, &mut i));
        } else if z == "-remote-debugfile" {
            z_remote_debug_file = Some(cmdline_option_value(&args, &mut i));
        } else if z == "-commcheck" {
            ctx.b_comm_check = true;
        } else if z == "-dryrun" || z == "-dry-run" {
            b_dry_run = true;
        } else if z == "-arg-escape-check" {
            let mut s1 = String::new();
            let mut dummy = 0;
            for (k, a) in args.iter().enumerate() {
                append_escaped_arg(&mut s1, a, i32::from(i != k), &mut dummy);
            }
            println!("{s1}");
            let mut s2 = String::new();
            let mut n_hex = 0;
            for (k, a) in args.iter().enumerate() {
                append_escaped_arg(&mut s2, a, i32::from(i != k) * 2, &mut n_hex);
            }
            println!("{s2}");
            println!("nHexEncode: {n_hex}");
            return;
        } else if z.starts_with('-') {
            eprintln!("unknown option: \"{z}\". Use --help for more detail.");
            process::exit(1);
        } else if !has_origin {
            ctx.z_origin = z.to_string();
            has_origin = true;
        } else if !has_replica {
            ctx.z_replica = z.to_string();
            has_replica = true;
        } else {
            eprintln!("Unknown argument: \"{z}\"");
            process::exit(1);
        }
        i += 1;
    }

    if !has_origin {
        eprintln!("missing ORIGIN database filename");
        process::exit(1);
    }
    if !has_replica {
        eprintln!("missing REPLICA database filename");
        process::exit(1);
    }
    if ctx.b_watch && ctx.i_protocol < 3 {
        eprintln!("--continuous requires protocol 3 or later");
        process::exit(1);
    }

    if is_origin || is_replica {
        if is_origin && is_replica {
            eprintln!("bad option combination");
            process::exit(1);
        }
        if n_encoded > 0 {
            ctx.z_origin = decode_filename(&ctx.z_origin);
            ctx.z_replica = decode_filename(&ctx.z_replica);
            ctx.z_err_file = ctx.z_err_file.as_deref().map(decode_filename);
            ctx.z_debug_file = ctx.z_debug_file.as_deref().map(decode_filename);
        }
        if b_dry_run {
            return;
        }
    }

    if is_origin {
        ctx.wire = Some(WireStream::new(
            WireIn::stdio_in(),
            WireOut::stdio_out(),
            false,
        ));
        ctx.is_remote = true;
        ctx.origin_side();
        return;
    }
    if is_replica {
        ctx.wire = Some(WireStream::new(
            WireIn::stdio_in(),
            WireOut::stdio_out(),
            ctx.b_flood,
        ));
        ctx.is_remote = true;
        ctx.replica_side();
        return;
    }

    let tm_start = current_time_ms();
    let mut child_proc: Option<ChildProcess> = None;

    if let Some(colon) = host_separator(&ctx.z_origin) {
        if host_separator(&ctx.z_replica).is_some() {
            eprintln!("At least one of ORIGIN and REPLICA must be a local database");
            eprintln!("You provided two remote databases.");
            process::exit(1);
        }
        let host = ctx.z_origin[..colon].to_string();
        let remote_path = ctx.z_origin[colon + 1..].to_string();
        ctx.z_origin = host.clone();

        for i_retry in 0.. {
            let mut n_hex_encode = 0;
            let mut cmd = String::new();
            append_escaped_arg(&mut cmd, &z_ssh, 1, &mut n_hex_encode);
            if i_port > 0 {
                cmd.push_str(&format!(" -p {i_port}"));
            }
            if b_compress {
                cmd.push_str(" -C");
            }
            cmd.push_str(" -e none --");
            append_escaped_arg(&mut cmd, &host, 1, &mut n_hex_encode);
            if i_retry > 0 {
                add_path_argument(&mut cmd, &mut n_hex_encode);
            }
            append_escaped_arg(&mut cmd, &z_exe, 1, &mut n_hex_encode);
            append_escaped_arg(&mut cmd, "--origin", 0, &mut n_hex_encode);
            if ctx.b_comm_check {
                append_escaped_arg(&mut cmd, "--commcheck", 0, &mut n_hex_encode);
                if ctx.e_verbose == 0 {
                    ctx.e_verbose = 1;
                }
            }
            if let Some(ref f) = z_remote_err_file {
                append_escaped_arg(&mut cmd, "--errorfile", 0, &mut n_hex_encode);
                append_escaped_arg(&mut cmd, f, 2, &mut n_hex_encode);
            }
            if let Some(ref f) = z_remote_debug_file {
                append_escaped_arg(&mut cmd, "--debugfile", 0, &mut n_hex_encode);
                append_escaped_arg(&mut cmd, f, 2, &mut n_hex_encode);
            }
            if ctx.b_wal_only {
                append_escaped_arg(&mut cmd, "--wal-only", 0, &mut n_hex_encode);
            }
            if ctx.b_watch {
                append_escaped_arg(&mut cmd, "--continuous", 0, &mut n_hex_encode);
            }
            if ctx.n_fault > 0 {
                cmd.push_str(&format!(" --fault-after {}", ctx.n_fault));
            }
            if ctx.b_ckpt_fault {
                append_escaped_arg(&mut cmd, "--fault-checkpoint", 0, &mut n_hex_encode);
            }
            if ctx.b_stall_origin {
                append_escaped_arg(&mut cmd, "--stall-origin", 0, &mut n_hex_encode);
            }
            if ctx.n_wr_timeout > 0 {
                cmd.push_str(&format!(" --write-timeout {}", ctx.n_wr_timeout));
            }
            if ctx.mx_wal > 0 {
                cmd.push_str(&format!(" --max-wal {}", ctx.mx_wal));
            }
            append_escaped_arg(&mut cmd, &remote_path, 2, &mut n_hex_encode);
            append_escaped_arg(&mut cmd, file_tail(&ctx.z_replica), 2, &mut n_hex_encode);
            if n_hex_encode > 0 {
                cmd.push_str(&format!(" --encoded-filenames {n_hex_encode}"));
            }
            if ctx.e_verbose < 2 && i_retry == 0 {
                append_escaped_arg(&mut cmd, "2>/dev/null", 0, &mut n_hex_encode);
            }
            if b_dry_run {
                println!("{cmd}");
                if i_retry >= 1 {
                    return;
                }
                continue;
            }
            if ctx.e_verbose >= 2 {
                println!("ssh attempt {}: {cmd}", i_retry + 1);
                let _ = io::stdout().flush();
            }
            n_ssh_try = i_retry + 1;
            match popen2(&cmd) {
                Ok((wire, cp)) => {
                    ctx.wire = Some(wire);
                    child_proc = Some(cp);
                }
                Err(_) => {
                    if i_retry >= 1 {
                        eprintln!("Could not start auxiliary process: {cmd}");
                        process::exit(1);
                    }
                    if ctx.e_verbose >= 2 {
                        println!("ssh FAILED.  Retry with a PATH= argument...");
                    }
                    continue;
                }
            }
            ctx.replica_side();
            if ctx.n_hash_sent == 0 && ctx.n_in == 0 && i_retry == 0 {
                if let Some(cp) = child_proc.take() {
                    pclose2(ctx.wire.take(), cp);
                }
                continue;
            }
            if ctx.b_watch && ctx.n_in == 0 {
                eprintln!(
                    "the sqlite3_rsync on the ORIGIN host sent nothing; it may be too old for --continuous"
                );
            }
            break;
        }
    } else if let Some(colon) = host_separator(&ctx.z_replica) {
        let host = ctx.z_replica[..colon].to_string();
        let remote_path = ctx.z_replica[colon + 1..].to_string();
        ctx.z_replica = host.clone();

        for i_retry in 0.. {
            let mut n_hex_encode = 0;
            let mut cmd = String::new();
            append_escaped_arg(&mut cmd, &z_ssh, 1, &mut n_hex_encode);
            if i_port > 0 {
                cmd.push_str(&format!(" -p {i_port}"));
            }
            if b_compress {
                cmd.push_str(" -C");
            }
            cmd.push_str(" -e none --");
            append_escaped_arg(&mut cmd, &host, 1, &mut n_hex_encode);
            if i_retry == 1 {
                add_path_argument(&mut cmd, &mut n_hex_encode);
            }
            append_escaped_arg(&mut cmd, &z_exe, 1, &mut n_hex_encode);
            append_escaped_arg(&mut cmd, "--replica", 0, &mut n_hex_encode);
            if ctx.b_comm_check {
                append_escaped_arg(&mut cmd, "--commcheck", 0, &mut n_hex_encode);
                if ctx.e_verbose == 0 {
                    ctx.e_verbose = 1;
                }
            }
            if let Some(ref f) = z_remote_err_file {
                append_escaped_arg(&mut cmd, "--errorfile", 0, &mut n_hex_encode);
                append_escaped_arg(&mut cmd, f, 2, &mut n_hex_encode);
            }
            if let Some(ref f) = z_remote_debug_file {
                append_escaped_arg(&mut cmd, "--debugfile", 0, &mut n_hex_encode);
                append_escaped_arg(&mut cmd, f, 2, &mut n_hex_encode);
            }
            if ctx.b_wal_only {
                append_escaped_arg(&mut cmd, "--wal-only", 0, &mut n_hex_encode);
            }
            if ctx.n_wr_timeout > 0 {
                cmd.push_str(&format!(" --write-timeout {}", ctx.n_wr_timeout));
            }
            if ctx.ms_delay > 0 {
                cmd.push_str(&format!(" --slow-replica {}", ctx.ms_delay));
            }
            if ctx.b_stall {
                append_escaped_arg(&mut cmd, "--stall-replica", 0, &mut n_hex_encode);
            }
            if ctx.b_stall_hash {
                append_escaped_arg(&mut cmd, "--stall-hashes", 0, &mut n_hex_encode);
            }
            if ctx.b_flood {
                append_escaped_arg(&mut cmd, "--flood-replica", 0, &mut n_hex_encode);
            }
            append_escaped_arg(&mut cmd, file_tail(&ctx.z_origin), 2, &mut n_hex_encode);
            append_escaped_arg(&mut cmd, &remote_path, 2, &mut n_hex_encode);
            if n_hex_encode > 0 {
                cmd.push_str(&format!(" --encoded-filenames {n_hex_encode}"));
            }
            if ctx.e_verbose < 2 && i_retry == 0 {
                append_escaped_arg(&mut cmd, "2>/dev/null", 0, &mut n_hex_encode);
            }
            if b_dry_run {
                println!("{cmd}");
                if i_retry >= 1 {
                    return;
                }
                continue;
            }
            if ctx.e_verbose >= 2 {
                println!("ssh attempt {}: {cmd}", i_retry + 1);
                let _ = io::stdout().flush();
            }
            n_ssh_try = i_retry + 1;
            if ctx.b_watch {
                watch_ignore_ctrl_c(true);
            }
            match popen2(&cmd) {
                Ok((wire, cp)) => {
                    ctx.wire = Some(wire);
                    child_proc = Some(cp);
                }
                Err(_) => {
                    if i_retry >= 1 {
                        eprintln!("Could not start auxiliary process: {cmd}");
                        process::exit(1);
                    }
                    if ctx.e_verbose >= 2 {
                        println!("ssh FAILED.  Retry with a PATH= argument...");
                    }
                    continue;
                }
            }
            if ctx.b_watch {
                watch_ignore_ctrl_c(false);
            }
            ctx.origin_side();
            if ctx.n_hash_sent == 0 && ctx.n_in == 0 && i_retry == 0 {
                if let Some(cp) = child_proc.take() {
                    pclose2(ctx.wire.take(), cp);
                }
                continue;
            }
            break;
        }
    } else {
        // Local ORIGIN and local REPLICA (`sqlite3_rsync.c:3737-3783`).
        let mut n_hex_encode = 0;
        let mut cmd = String::new();
        append_escaped_arg(&mut cmd, &args[0], 1, &mut n_hex_encode);
        append_escaped_arg(&mut cmd, "--replica", 0, &mut n_hex_encode);
        if ctx.b_comm_check {
            append_escaped_arg(&mut cmd, "--commcheck", 0, &mut n_hex_encode);
        }
        if let Some(ref f) = z_remote_err_file {
            append_escaped_arg(&mut cmd, "--errorfile", 0, &mut n_hex_encode);
            append_escaped_arg(&mut cmd, f, 2, &mut n_hex_encode);
        }
        if let Some(ref f) = z_remote_debug_file {
            append_escaped_arg(&mut cmd, "--debugfile", 0, &mut n_hex_encode);
            append_escaped_arg(&mut cmd, f, 2, &mut n_hex_encode);
        }
        if ctx.n_wr_timeout > 0 {
            cmd.push_str(&format!(" --write-timeout {}", ctx.n_wr_timeout));
        }
        if ctx.ms_delay > 0 {
            cmd.push_str(&format!(" --slow-replica {}", ctx.ms_delay));
        }
        if ctx.b_stall {
            append_escaped_arg(&mut cmd, "--stall-replica", 0, &mut n_hex_encode);
        }
        if ctx.b_stall_hash {
            append_escaped_arg(&mut cmd, "--stall-hashes", 0, &mut n_hex_encode);
        }
        if ctx.b_flood {
            append_escaped_arg(&mut cmd, "--flood-replica", 0, &mut n_hex_encode);
        }
        append_escaped_arg(&mut cmd, &ctx.z_origin, 2, &mut n_hex_encode);
        append_escaped_arg(&mut cmd, &ctx.z_replica, 2, &mut n_hex_encode);
        if n_hex_encode > 0 {
            cmd.push_str(&format!(" --encoded-filenames {n_hex_encode}"));
        }
        if b_dry_run {
            println!("{cmd}");
            return;
        }
        if ctx.e_verbose >= 2 {
            println!("{cmd}");
        }
        if ctx.b_watch {
            watch_ignore_ctrl_c(true);
        }
        match popen2(&cmd) {
            Ok((wire, cp)) => {
                ctx.wire = Some(wire);
                child_proc = Some(cp);
            }
            Err(_) => {
                eprintln!("Could not start auxiliary process: {cmd}");
                process::exit(1);
            }
        }
        if ctx.b_watch {
            watch_ignore_ctrl_c(false);
        }
        ctx.origin_side();
    }

    if let Some(cp) = child_proc.take() {
        let rc = pclose2(ctx.wire.take(), cp);
        if rc != 0 {
            ctx.n_err += 1;
        }
    }
    watch_deadline(0);
    if let Some(mut lf) = ctx.log_file.take() {
        let _ = lf.flush();
    }
    let tm_elapse = current_time_ms() - tm_start;
    if ctx.n_err != 0 && n_ssh_try >= 2 && ctx.n_hash_sent == 0 && ctx.e_verbose < 2 {
        eprintln!(
            "the first ssh attempt got no answer, so it was tried again with PATH set; \
             any errors above are from the second attempt (-vv shows both)"
        );
    }
    if ctx.n_err != 0 && ctx.b_watch && ctx.b_synced {
        eprintln!(
            "Replication stopped due to errors; the replica holds the last complete transaction"
        );
    } else if ctx.n_err != 0 {
        eprintln!("Databases were not synced due to errors");
    }
    if ctx.e_verbose >= 1 {
        let sz_total = i64::from(ctx.n_page) * i64::from(ctx.sz_page);
        let n_io = (ctx.n_out + ctx.n_in) as i64;
        print!(
            "sent {} bytes, received {} bytes",
            format_commas_i64(ctx.n_out as i64),
            format_commas_i64(ctx.n_in as i64)
        );
        if tm_elapse > 0 {
            let rate = 1000.0 * (n_io as f64) / (tm_elapse as f64);
            println!(", {} bytes/sec", format_commas_f64(rate));
        } else {
            println!();
        }
        if ctx.n_err == 0 {
            if n_io <= sz_total && n_io > 0 {
                println!(
                    "total size {}  speedup is {:.2}",
                    format_commas_i64(sz_total),
                    (sz_total as f64) / (n_io as f64)
                );
            } else {
                println!("total size {}", format_commas_i64(sz_total));
            }
        }
        if ctx.e_verbose >= 3 {
            println!(
                "hashes: {}  hash-rounds: {}  page updates: {}  protocol: {}",
                ctx.n_hash_sent, ctx.n_round, ctx.n_page_sent, ctx.i_protocol
            );
        }
    }
    if ctx.n_err != 0 {
        process::exit(1);
    }
}
