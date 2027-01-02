//! Pure safe Rust TCL interpreter implementing the TCL 12-rule parser,
//! variable/array/upvar frames, procedures, and standard built-in commands.
#![forbid(unsafe_code)]

use std::cmp::Reverse;
use std::collections::{HashMap, VecDeque, hash_map::Entry};
use std::fs;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::rc::Rc;
use std::sync::OnceLock;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::expr::{eval_expr, parse_tcl_bool, parse_tcl_float, parse_tcl_int, parse_tcl_int128};
use crate::list::{
    collapse_backslash_newlines, format_list, is_tcl_list_space, parse_backslash_escape, parse_list,
};
use crate::regex::{Regex, glob_match};

#[derive(Debug, Clone)]
pub enum TclControl {
    Error(String),
    Return { code: i32, value: String },
    Break,
    Continue,
    FinishTest,
}

impl TclControl {
    pub fn err_msg(&self) -> String {
        match self {
            Self::Error(m) => m.clone(),
            Self::Return { value, .. } => value.clone(),
            Self::Break => "invoked \"break\" outside of a loop".to_string(),
            Self::Continue => "invoked \"continue\" outside of a loop".to_string(),
            Self::FinishTest => String::new(),
        }
    }
}

pub type TclResult<T> = Result<T, TclControl>;

#[derive(Debug, Clone)]
pub(crate) struct TclScalar {
    pub(crate) text: String,
    pub(crate) bytearray: bool,
    /// `text` is a canonical list that `lappend` built (`format_list` of its own elements):
    /// appending to it does not need the list parsed again.
    pub(crate) canonical_list: bool,
    /// The Tcl object's internal representation (`Obj.typePtr`), see `Rep`.
    pub(crate) rep: Rep,
}

/// A Tcl object's internal representation as far as dbPrepareAndBind (tclsqlite.c:1498-1545)
/// tells them apart: it binds by `typePtr`, not by what the string looks like.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum Rep {
    /// Provenance not modelled (list elements, results of host commands): bound by the text, as
    /// when the object came from a command that returns a number.
    #[default]
    Infer,
    /// A pure string object (no typePtr: `[string ...]`, a built string): TEXT.
    Str,
    /// A literal object of a script: Tcl's literal table shares one object per text across the
    /// interpreter, so it is TEXT until some use gives that text a numeric representation
    /// (`TclInterp::lit_reps`).
    Lit,
    /// A list object: binds as TEXT; its elements may carry numeric representations.
    List,
    /// `int` / `wideInt` / `boolean` (acquired by `incr`, `expr`, `llength`, ...): INTEGER.
    Int,
    /// `double`: REAL.
    Double,
    /// A byte-array object that has a string representation (`binary scan` shimmered a string
    /// to it, Tcl_GetByteArrayFromObj): `typePtr` is the byte-array type but `bytes` is set, so
    /// tclsqlite binds it as TEXT (tclsqlite.c:1524).
    ByteArray,
    /// A pure byte-array element inside a list (e.g. a BLOB returned by `db eval`): no string
    /// representation yet, so extracting it via `foreach`/`lindex` restores `bytearray = true`.
    PureByteArray,
}

impl From<String> for TclScalar {
    fn from(text: String) -> Self {
        Self { text, bytearray: false, canonical_list: false, rep: Rep::Infer }
    }
}

#[derive(Debug, Clone)]
enum VarSlot {
    Scalar(TclScalar),
    Array(TclArray),
    Link { frame_idx: usize, name: String },
}

#[derive(Debug, Clone)]
struct TclArrayEntry {
    value: TclScalar,
    chain_order: usize,
}

/// Reproduces Tcl 8.6's variable enumeration order without using its hash for lookups.
#[derive(Debug, Clone)]
struct TclArray {
    entries: HashMap<String, TclArrayEntry>,
    bucket_count: usize,
    next_order: usize,
}

impl Default for TclArray {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            bucket_count: 4,
            next_order: 0,
        }
    }
}

impl TclArray {
    fn insert(&mut self, key: String, value: TclScalar) {
        match self.entries.entry(key) {
            Entry::Occupied(mut entry) => entry.get_mut().value = value,
            Entry::Vacant(entry) => {
                let chain_order = self.next_order;
                self.next_order += 1;
                entry.insert(TclArrayEntry { value, chain_order });
                if self.entries.len() >= 3 * self.bucket_count {
                    self.bucket_count *= 4;
                    // RebuildTable prepends entries to their new buckets, reversing the
                    // entries that stay together. A new bucket has only one old bucket.
                    for entry in self.entries.values_mut() {
                        entry.chain_order = chain_order - entry.chain_order;
                    }
                }
            }
        }
    }

    fn matching_entries(&self, pattern: &str) -> Vec<(&str, &TclScalar)> {
        let mut matches: Vec<_> = self
            .entries
            .iter()
            .filter(|(key, _)| glob_match(pattern, key, false))
            .collect();
        matches.sort_by_cached_key(|(key, entry)| {
            let hash = key.bytes().fold(0u32, |hash, byte| {
                if byte == 0 {
                    // Tcl's UTF-8 string representation encodes NUL as C0 80.
                    hash.wrapping_mul(81).wrapping_add(0xc0 * 9 + 0x80)
                } else {
                    hash.wrapping_mul(9).wrapping_add(u32::from(byte))
                }
            });
            (hash as usize & (self.bucket_count - 1), Reverse(entry.chain_order))
        });
        matches
            .into_iter()
            .map(|(key, entry)| (key.as_str(), &entry.value))
            .collect()
    }
}

#[derive(Debug, Clone, Default)]
struct CallFrame {
    vars: HashMap<String, VarSlot>,
    caller_frame: usize,
    write_traces: HashMap<String, Vec<Rc<VariableWriteTrace>>>,
    active_write_traces: Vec<(String, Option<String>)>,
}

#[derive(Debug)]
struct VariableWriteTrace {
    element: Option<String>,
    command: String,
}

impl CallFrame {
    fn clear_write_traces(&mut self, name: &str, element: Option<&str>) {
        if let Some(element) = element {
            if let Some(traces) = self.write_traces.get_mut(name) {
                traces.retain(|trace| trace.element.as_deref() != Some(element));
                if traces.is_empty() {
                    self.write_traces.remove(name);
                }
            }
        } else {
            self.write_traces.remove(name);
        }
    }
}

#[derive(Debug, Clone)]
pub struct TclProc {
    pub params: Vec<(String, Option<String>)>,
    pub has_varargs: bool,
    pub body: String,
}

enum PipeOutput {
    Direct(BufReader<Box<dyn Read + Send>>),
    Async(PipeReader),
}

struct PipeReader {
    chunks: Receiver<Vec<u8>>,
    bytes: VecDeque<u8>,
    ended: bool,
    waiting_for_line: bool,
}

impl PipeOutput {
    fn into_async(self) -> Self {
        let Self::Direct(mut reader) = self else {
            return self;
        };
        let (sender, chunks) = mpsc::sync_channel(8);
        std::thread::spawn(move || {
            let mut buf = [0; 4096];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        if sender.send(buf[..n].to_vec()).is_err() {
                            break;
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        });
        Self::Async(PipeReader {
            chunks,
            bytes: VecDeque::new(),
            ended: false,
            waiting_for_line: false,
        })
    }

    fn read_line(&mut self, blocking: bool) -> (Vec<u8>, bool, bool) {
        match self {
            Self::Direct(reader) => {
                let mut line = Vec::new();
                let eof = reader.read_until(b'\n', &mut line).unwrap_or(0) == 0;
                (line, eof, false)
            }
            Self::Async(reader) => reader.line(blocking),
        }
    }

    fn read_bytes(&mut self, count: Option<usize>, blocking: bool) -> (Vec<u8>, bool) {
        match self {
            Self::Direct(reader) => {
                let mut bytes = Vec::new();
                if let Some(count) = count {
                    bytes.resize(count, 0);
                    let n = reader.read(&mut bytes).unwrap_or(0);
                    bytes.truncate(n);
                    (bytes, n < count)
                } else {
                    let _ = reader.read_to_end(&mut bytes);
                    (bytes, true)
                }
            }
            Self::Async(reader) => {
                let count = count.unwrap_or(usize::MAX);
                while reader.bytes.len() < count && reader.receive(blocking) {}
                let len = count.min(reader.bytes.len());
                reader.waiting_for_line = false;
                (reader.bytes.drain(..len).collect(), reader.ended && len < count)
            }
        }
    }
}

impl PipeReader {
    fn receive(&mut self, blocking: bool) -> bool {
        if self.ended {
            return false;
        }
        let chunk = if blocking {
            self.chunks.recv().map_err(|_| TryRecvError::Disconnected)
        } else {
            self.chunks.try_recv()
        };
        match chunk {
            Ok(bytes) => {
                self.bytes.extend(bytes);
                self.waiting_for_line = false;
                true
            }
            Err(TryRecvError::Disconnected) => {
                self.ended = true;
                false
            }
            Err(TryRecvError::Empty) => false,
        }
    }

    fn readable(&mut self) -> bool {
        if self.bytes.is_empty() || self.waiting_for_line {
            self.receive(false);
        }
        self.ended || (!self.bytes.is_empty() && !self.waiting_for_line)
    }

    fn line(&mut self, blocking: bool) -> (Vec<u8>, bool, bool) {
        let mut offset = 0;
        loop {
            if let Some(i) = self.bytes.iter().skip(offset).position(|b| *b == b'\n') {
                return (self.bytes.drain(..offset + i + 1).collect(), false, false);
            }
            offset = self.bytes.len();
            if !self.receive(blocking) {
                if self.ended {
                    return (self.bytes.drain(..).collect(), offset == 0, false);
                }
                self.waiting_for_line = true;
                return (Vec::new(), false, true);
            }
        }
    }
}

enum OpenChannel {
    File {
        file: fs::File,
        binary: bool,
        eof: bool,
    },
    Pipe {
        child: Child,
        stdin: Option<ChildStdin>,
        stdout: Option<PipeOutput>,
        blocking: bool,
        binary: bool,
        eof: bool,
    },
}

impl OpenChannel {
    fn is_binary(&self) -> bool {
        match self {
            Self::File { binary, .. } | Self::Pipe { binary, .. } => *binary,
        }
    }

    fn set_binary(&mut self, val: bool) {
        match self {
            Self::File { binary, .. } | Self::Pipe { binary, .. } => *binary = val,
        }
    }

    fn is_eof(&self) -> bool {
        match self {
            Self::File { eof, .. } | Self::Pipe { eof, .. } => *eof,
        }
    }

    fn close_bounded(&mut self) -> Option<(u32, std::process::ExitStatus)> {
        if let Self::Pipe {
            child,
            stdin,
            stdout,
            ..
        } = self
        {
            let pid = child.id();
            drop(stdin.take());
            drop(stdout.take());
            for _ in 0..500 {
                if let Ok(Some(status)) = child.try_wait() {
                    return Some((pid, status));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            let _ = child.kill();
            if let Ok(status) = child.wait() {
                return Some((pid, status));
            }
        }
        None
    }
}

impl Drop for OpenChannel {
    fn drop(&mut self) {
        if let Self::Pipe {
            child,
            stdin,
            stdout,
            ..
        } = self
        {
            drop(stdin.take());
            drop(stdout.take());
            for _ in 0..50 {
                if let Ok(Some(_)) = child.try_wait() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

const DEFAULT_TCL_BUILTINS: &[(&str, &str)] = &[
    ("set", "set"),
    ("unset", "unset"),
    ("unset_nocomplain", "unset_nocomplain"),
    ("incr", "incr"),
    ("append", "append"),
    ("lappend", "lappend"),
    ("trace", "trace"),
    ("global", "global"),
    ("variable", "variable"),
    ("upvar", "upvar"),
    ("proc", "proc"),
    ("rename", "rename"),
    ("if", "if"),
    ("for", "for"),
    ("foreach", "foreach"),
    ("lmap", "lmap"),
    ("while", "while"),
    ("switch", "switch"),
    ("break", "break"),
    ("continue", "continue"),
    ("return", "return"),
    ("error", "error"),
    ("catch", "catch"),
    ("eval", "eval"),
    ("uplevel", "uplevel"),
    ("subst", "subst"),
    ("expr", "expr"),
    ("list", "list"),
    ("concat", "concat"),
    ("split", "split"),
    ("join", "join"),
    ("llength", "llength"),
    ("lindex", "lindex"),
    ("lrange", "lrange"),
    ("linsert", "linsert"),
    ("lreplace", "lreplace"),
    ("lset", "lset"),
    ("lassign", "lassign"),
    ("lsearch", "lsearch"),
    ("lsort", "lsort"),
    ("string", "string"),
    ("array", "array"),
    ("info", "info"),
    ("format", "format"),
    ("scan", "scan"),
    ("regexp", "regexp"),
    ("regsub", "regsub"),
    ("binary", "binary"),
    ("file", "file"),
    ("glob", "glob"),
    ("cd", "cd"),
    ("pwd", "pwd"),
    ("open", "open"),
    ("puts", "puts"),
    ("puts_override", "puts_override"),
    ("gets", "gets"),
    ("read", "read"),
    ("close", "close"),
    ("flush", "flush"),
    ("fconfigure", "fconfigure"),
    ("fileevent", "fileevent"),
    ("eof", "eof"),
    ("seek", "seek"),
    ("tell", "tell"),
    ("chan", "chan"),
    ("time", "time"),
    ("clock", "clock"),
    ("namespace", "namespace"),
    ("encoding", "encoding"),
    ("dict", "dict"),
    ("after", "after"),
    ("vwait", "vwait"),
    ("update", "update"),
    ("pid", "pid"),
    ("exec", "exec"),
    ("exit", "exit"),
];

pub(crate) trait ScopedTclCommand {
    fn accepts(&self, name: &str) -> bool;
    fn shadows_script_command(&self) -> bool { true }
    fn invoke(&mut self, interp: &mut TclInterp<'_>, name: &str, args: &[String], bytearrays: &[bool])
        -> TclResult<String>;
}

struct TimerEvent {
    id: u64,
    due: Instant,
    script: String,
}

struct VariableWatch {
    name: String,
    element: Option<String>,
    fired: bool,
}

struct SqlThreadJob {
    variable: String,
    result: Receiver<TclResult<String>>,
}

const FUNCTION_ARGUMENT_LIMIT_VAR: &str = "SQLITE_MAX_FUNCTION_ARG";

pub struct TclInterp<'scope> {
    frames: Vec<CallFrame>,
    current_frame: usize,
    pub procs: HashMap<String, TclProc>,
    pub builtins: HashMap<String, &'static str>,
    pub cwd: PathBuf,
    channels: HashMap<String, OpenChannel>,
    next_chan_id: usize,
    pub host: Option<crate::harness::SharedHost>,
    pub script_path: String,
    pub subprocess_mode: bool,
    pub last_result_is_bytearray: bool,
    /// The next `eval` is a loop body: its last command's result is dropped by the loop.
    discard_next_eval: bool,
    /// The command being dispatched has its result dropped (see `cmd_append`).
    discard_result: bool,
    /// While a Tcl SQL function runs: the strings that carry a numeric internal representation
    /// in C Tcl (results of `expr` / `incr`, numeric SQL arguments), with `true` for a double.
    /// tclSqlFunc types the result by that representation, so other strings are TEXT.
    pub numeric_reps: Option<std::collections::HashMap<String, bool>>,
    /// The representation of the object the last command (or `$var` substitution) produced
    /// (`Rep`), like `last_result_is_bytearray`.
    pub(crate) last_result_rep: Rep,
    /// The representation of the word `parse_word` returned last.
    last_word_rep: Rep,
    /// The representations of the words of the command being dispatched (see `call_proc`,
    /// `cmd_set`); empty when the command did not come from a script.
    cur_word_reps: Vec<Rep>,
    /// The variable a word consisted of (`$var` alone), like `last_word_rep`.
    last_word_var: Option<String>,
    cur_word_vars: Vec<Option<String>>,
    /// The variable the last `$var` substitution read (to give it the representation an
    /// `expr` operand acquires).
    pub(crate) last_var_name: Option<String>,
    /// The representation of the values `array set` stores (from the list word).
    array_set_elem: Rep,
    /// The element representations of the last lists a host command returned (`db eval`): a
    /// list is a string here, so `lindex` / `foreach` find the element types by its text.
    list_types: Vec<(String, Vec<Rep>)>,
    /// Nesting depth of `eval` (a script evaluated at depth 0 or read from a file is parsed and
    /// evaluated command by command; every other script is compiled whole).
    eval_depth: usize,
    /// The next `eval` is a script file: not compiled as a whole (see `eval_depth`).
    uncompiled_next: bool,
    /// Hashes of the scripts whose numeric constants are registered.
    prescanned: std::collections::HashSet<u64>,
    /// Literal texts that acquired a numeric representation (an `expr` constant, `incr` or an
    /// `expr` operand reading a variable that holds the literal): every `Rep::Lit` object with
    /// that text has it from then on.
    pub(crate) lit_reps: HashMap<String, Rep>,
    /// Variables whose value is still the literal object of a `set VAR LITERAL` command, by
    /// (frame, name): Tcl shares literal objects, so reading such a value as an integer
    /// (`incr`) gives every later use of that literal an integer representation.
    literal_vars: std::collections::HashMap<(usize, String), String>,
    /// Literal strings that have acquired an integer representation that way.
    pub shimmered_literals: std::collections::HashSet<String>,
    /// The last result when it is a literal object itself (`return LITERAL`, or `set VAR` while
    /// VAR still holds the literal of its `set VAR LITERAL`): only such a result shares the
    /// representation a shimmered literal has. Not swapped with the interpreter state.
    pub result_literal: Option<String>,
    /// The namespaces of the `namespace eval` scripts being run, innermost last (qualified
    /// without the leading `::`).
    namespace_stack: Vec<String>,
    stdin_eof: bool,
    bg_children: Vec<Child>,
    timers: Vec<TimerEvent>,
    next_timer_id: u64,
    variable_watches: Vec<VariableWatch>,
    readable_events: Vec<(String, String)>,
    sql_threads: Vec<SqlThreadJob>,
    scoped_command: Option<&'scope mut dyn ScopedTclCommand>,
}

impl Drop for TclInterp<'_> {
    fn drop(&mut self) {
        self.channels.clear();
        self.kill_bg_children();
    }
}

struct ScopedInterpGuard<'eval, 'outer, 'scope> {
    original: &'eval mut TclInterp<'outer>,
    scoped: TclInterp<'scope>,
}

impl Drop for ScopedInterpGuard<'_, '_, '_> {
    fn drop(&mut self) {
        self.original.swap_state(&mut self.scoped);
        // (the result of the scoped evaluation is the interpreter's result: keep whether it is
        // a literal object, which is not part of the swapped state)
        self.original.result_literal = self.scoped.result_literal.take();
    }
}

const TCL_VERSION: &str = "8.6";

impl<'scope> TclInterp<'scope> {
    pub(crate) fn new_dummy() -> Self {
        Self {
            frames: Vec::new(),
            current_frame: 0,
            procs: HashMap::new(),
            builtins: HashMap::new(),
            cwd: PathBuf::new(),
            channels: HashMap::new(),
            next_chan_id: 1,
            host: None,
            script_path: String::new(),
            subprocess_mode: false,
            last_result_is_bytearray: false,
            discard_next_eval: false,
            discard_result: false,
            numeric_reps: None,
            last_result_rep: Rep::Infer,
            last_word_rep: Rep::Infer,
            cur_word_reps: Vec::new(),
            last_word_var: None,
            cur_word_vars: Vec::new(),
            last_var_name: None,
            array_set_elem: Rep::Infer,
            list_types: Vec::new(),
            eval_depth: 0,
            uncompiled_next: false,
            prescanned: std::collections::HashSet::new(),
            lit_reps: HashMap::new(),
            literal_vars: std::collections::HashMap::new(),
            shimmered_literals: std::collections::HashSet::new(),
            result_literal: None,
            namespace_stack: Vec::new(),
            stdin_eof: false,
            bg_children: Vec::new(),
            timers: Vec::new(),
            next_timer_id: 0,
            variable_watches: Vec::new(),
            readable_events: Vec::new(),
            sql_threads: Vec::new(),
            scoped_command: None,
        }
    }

    pub(crate) fn kill_bg_children(&mut self) {
        for mut child in self.bg_children.drain(..) {
            if let Ok(None) = child.try_wait() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    /// Move the Tcl state between interpreters without moving a borrowed command
    /// into a longer-lived scope.
    pub(crate) fn swap_state(&mut self, other: &mut TclInterp<'_>) {
        std::mem::swap(&mut self.frames, &mut other.frames);
        std::mem::swap(&mut self.current_frame, &mut other.current_frame);
        std::mem::swap(&mut self.procs, &mut other.procs);
        std::mem::swap(&mut self.builtins, &mut other.builtins);
        std::mem::swap(&mut self.cwd, &mut other.cwd);
        std::mem::swap(&mut self.channels, &mut other.channels);
        std::mem::swap(&mut self.next_chan_id, &mut other.next_chan_id);
        std::mem::swap(&mut self.host, &mut other.host);
        std::mem::swap(&mut self.script_path, &mut other.script_path);
        std::mem::swap(&mut self.subprocess_mode, &mut other.subprocess_mode);
        std::mem::swap(&mut self.last_result_is_bytearray, &mut other.last_result_is_bytearray);
        std::mem::swap(&mut self.numeric_reps, &mut other.numeric_reps);
        std::mem::swap(&mut self.last_result_rep, &mut other.last_result_rep);
        std::mem::swap(&mut self.lit_reps, &mut other.lit_reps);
        std::mem::swap(&mut self.list_types, &mut other.list_types);
        std::mem::swap(&mut self.prescanned, &mut other.prescanned);
        std::mem::swap(&mut self.literal_vars, &mut other.literal_vars);
        std::mem::swap(&mut self.shimmered_literals, &mut other.shimmered_literals);
        std::mem::swap(&mut self.namespace_stack, &mut other.namespace_stack);
        std::mem::swap(&mut self.stdin_eof, &mut other.stdin_eof);
        std::mem::swap(&mut self.bg_children, &mut other.bg_children);
        std::mem::swap(&mut self.timers, &mut other.timers);
        std::mem::swap(&mut self.next_timer_id, &mut other.next_timer_id);
        std::mem::swap(&mut self.variable_watches, &mut other.variable_watches);
        std::mem::swap(&mut self.readable_events, &mut other.readable_events);
        std::mem::swap(&mut self.sql_threads, &mut other.sql_threads);
    }

    pub(crate) fn with_scoped_command<R>(
        &mut self,
        command: &mut dyn ScopedTclCommand,
        eval: impl FnOnce(&mut TclInterp<'_>) -> R,
    ) -> R {
        let mut scoped = TclInterp::new_dummy();
        scoped.scoped_command = Some(command);
        self.swap_state(&mut scoped);
        let mut guard = ScopedInterpGuard { original: self, scoped };
        eval(&mut guard.scoped)
    }

    pub fn new(cwd: PathBuf, host: Option<crate::harness::SharedHost>) -> Self {
        if host.is_some() && !cwd.as_os_str().is_empty() {
            sqliters_vfs::set_thread_relative_base(Some(cwd.clone()));
        }
        let mut global = CallFrame::default();
        if host.is_some() {
            global.vars.insert(
                FUNCTION_ARGUMENT_LIMIT_VAR.to_owned(),
                VarSlot::Scalar(sqliters_types::SQLITE_MAX_FUNCTION_ARG.to_string().into()),
            );
        }
        global.vars.insert(
            "tcl_version".to_owned(),
            VarSlot::Scalar(TCL_VERSION.to_owned().into()),
        );
        let mut platform = TclArray::default();
        platform.insert("platform".to_string(), "unix".to_string().into());
        platform.insert("os".to_string(), "Linux".to_string().into());
        platform.insert("byteOrder".to_string(), "littleEndian".to_string().into());
        platform.insert("wordSize".to_string(), "8".to_string().into());
        platform.insert("pointerSize".to_string(), "8".to_string().into());
        platform.insert("machine".to_string(), "x86_64".to_string().into());
        global
            .vars
            .insert("tcl_platform".to_string(), VarSlot::Array(platform));
        global
            .vars
            .insert("env".to_string(), VarSlot::Array(TclArray::default()));
        global
            .vars
            .insert("errorInfo".to_string(), VarSlot::Scalar(String::new().into()));
        global
            .vars
            .insert("errorCode".to_string(), VarSlot::Scalar("NONE".to_string().into()));

        let mut builtins = HashMap::with_capacity(DEFAULT_TCL_BUILTINS.len());
        for &(name, target) in DEFAULT_TCL_BUILTINS {
            builtins.insert(name.to_string(), target);
        }

        Self {
            frames: vec![global],
            current_frame: 0,
            procs: HashMap::new(),
            builtins,
            cwd,
            channels: HashMap::new(),
            next_chan_id: 1,
            host,
            script_path: String::new(),
            subprocess_mode: false,
            last_result_is_bytearray: false,
            discard_next_eval: false,
            discard_result: false,
            numeric_reps: None,
            last_result_rep: Rep::Infer,
            last_word_rep: Rep::Infer,
            cur_word_reps: Vec::new(),
            last_word_var: None,
            cur_word_vars: Vec::new(),
            last_var_name: None,
            array_set_elem: Rep::Infer,
            list_types: Vec::new(),
            eval_depth: 0,
            uncompiled_next: false,
            prescanned: std::collections::HashSet::new(),
            lit_reps: HashMap::new(),
            literal_vars: std::collections::HashMap::new(),
            shimmered_literals: std::collections::HashSet::new(),
            result_literal: None,
            namespace_stack: Vec::new(),
            stdin_eof: false,
            bg_children: Vec::new(),
            timers: Vec::new(),
            next_timer_id: 0,
            variable_watches: Vec::new(),
            readable_events: Vec::new(),
            sql_threads: Vec::new(),
            scoped_command: None,
        }
    }

    pub(crate) fn remove_non_host_cmd(&mut self, name: &str) {
        self.procs.remove(name);
        self.builtins.remove(name);
    }

    pub fn resolve_path(&self, p: &str) -> PathBuf {
        let path = Path::new(p);
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.cwd.join(path)
        }
    }

    pub(crate) fn frame_idx_internal(&self) -> usize {
        self.current_frame
    }

    pub(crate) fn set_frame_idx_internal(&mut self, idx: usize) {
        self.current_frame = idx;
    }

    pub(crate) fn record_script_error(&mut self, msg: String) {
        if let Some(ref host_rc) = self.host {
            host_rc.borrow_mut().report.script_error = Some(msg);
        }
    }

    // -------------------------------------------------------------------------
    // Variable & Array resolution
    // -------------------------------------------------------------------------

    fn parse_var_ref<'a>(&self, raw: &'a str) -> (bool, &'a str, Option<&'a str>) {
        let (is_global, rest) = if let Some(stripped) = raw.strip_prefix("::") {
            (true, stripped)
        } else {
            // (a qualified name `ns::var` names a namespace variable, not a local)
            (raw.split('(').next().is_some_and(|base| base.contains("::")), raw)
        };
        if let Some(open_paren) = rest.find('(')
            && rest.ends_with(')')
        {
            let base = &rest[..open_paren];
            let key = &rest[open_paren + 1..rest.len() - 1];
            return (is_global, base, Some(key));
        }
        (is_global, rest, None)
    }

    fn resolve_target(&self, mut frame_idx: usize, mut name: String) -> (usize, String) {
        if let Some(stripped) = name.strip_prefix("::") {
            frame_idx = 0;
            name = stripped.to_string();
        }
        for _ in 0..16 {
            if let Some(VarSlot::Link {
                frame_idx: tf,
                name: tn,
            }) = self.frames.get(frame_idx).and_then(|f| f.vars.get(&name))
            {
                frame_idx = *tf;
                name = tn.clone();
            } else {
                break;
            }
        }
        (frame_idx, name)
    }

    pub fn get_var(&self, raw_name: &str) -> Result<String, String> {
        self.get_scalar(raw_name).map(|value| value.text)
    }

    /// A command converted the object of a word to a string object: a variable holding it, or
    /// the shared literal, no longer has a numeric representation.
    fn drop_numeric_rep(&mut self, var: Option<&str>, text: &str, rep: Rep) {
        match (var, rep) {
            (_, Rep::Lit) => {
                if self.lit_reps.contains_key(text) {
                    self.lit_reps.insert(text.to_owned(), Rep::Str);
                }
            }
            (Some(name), Rep::Int | Rep::Double | Rep::Infer) => {
                let (is_global, base, idx) = self.parse_var_ref(name);
                let start_frame = if is_global { 0 } else { self.current_frame };
                let (fidx, bname) = self.resolve_target(start_frame, base.to_string());
                if let Some(frame) = self.frames.get_mut(fidx) {
                    match (frame.vars.get_mut(&bname), idx) {
                        (Some(VarSlot::Scalar(v)), None) => v.rep = Rep::Str,
                        (Some(VarSlot::Array(a)), Some(key)) => {
                            if let Some(entry) = a.entries.get_mut(key) {
                                entry.value.rep = Rep::Str;
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    /// Records the element representations of a list a host command returned.
    pub(crate) fn note_list_types(&mut self, text: &str, types: Vec<Rep>) {
        if types.is_empty() || types.len() > 4096 {
            return;
        }
        if self.list_types.len() >= 32 {
            self.list_types.remove(0);
        }
        self.list_types.push((text.to_owned(), types));
    }

    fn list_elem_type(&self, list: &str, idx: usize) -> Option<Rep> {
        self.list_types.iter().rev().find(|(t, _)| t == list).and_then(|(_, v)| v.get(idx).copied())
    }

    /// A variable an `expr` operand read acquires the numeric representation of its value
    /// (Tcl shimmers the variable's object: `Tcl_GetNumberFromObj`).
    pub(crate) fn shimmer_last_var(&mut self, rep: Rep) {
        let Some(name) = self.last_var_name.clone() else { return };
        self.shimmer_var(&name, rep);
    }

    /// The object of variable `name` acquires representation `rep`.
    pub(crate) fn shimmer_var(&mut self, name: &str, rep: Rep) {
        let name = name.to_owned();
        if rep == Rep::Str {
            return;
        }
        let (is_global, base, idx) = self.parse_var_ref(&name);
        let start_frame = if is_global { 0 } else { self.current_frame };
        let (fidx, bname) = self.resolve_target(start_frame, base.to_string());
        let mut lit = None;
        let Some(frame) = self.frames.get_mut(fidx) else { return };
        let target = match (frame.vars.get_mut(&bname), idx) {
            (Some(VarSlot::Scalar(v)), None) => Some(v),
            (Some(VarSlot::Array(a)), Some(key)) => a.entries.get_mut(key).map(|e| &mut e.value),
            _ => None,
        };
        if let Some(v) = target {
            if v.rep == Rep::Lit {
                // (the shared literal object itself acquires the representation)
                lit = Some(v.text.clone());
            } else {
                v.rep = rep;
            }
        }
        if let Some(text) = lit {
            self.lit_reps.insert(text, rep);
        }
    }

    /// The representation a scalar's object has now (a shared literal has what its text has
    /// acquired).
    pub(crate) fn eff_rep(&self, v: &TclScalar) -> Rep {
        if v.rep == Rep::Lit {
            self.lit_reps.get(&v.text).copied().unwrap_or(Rep::Str)
        } else {
            v.rep
        }
    }

    pub(crate) fn get_scalar(&self, raw_name: &str) -> Result<TclScalar, String> {
        let (is_global, base, idx) = self.parse_var_ref(raw_name);
        let start_frame = if is_global { 0 } else { self.current_frame };
        let (fidx, bname) = self.resolve_target(start_frame, base.to_string());
        if fidx == 0
            && let Some(ref host_rc) = self.host
        {
            if bname == "sqlite_pending_byte" {
                return match idx {
                    None => Ok(crate::harness::get_pending_byte_str(host_rc).into()),
                    Some(_) => Err(format!("can't read \"{raw_name}\": variable isn't array")),
                };
            }
            if let Some(counter_val) = crate::harness::get_vfs_counter_str(host_rc, &bname) {
                return match idx {
                    None => Ok(counter_val.into()),
                    Some(_) => Err(format!("can't read \"{raw_name}\": variable isn't array")),
                };
            }
        }
        let slot = self.frames.get(fidx).and_then(|f| f.vars.get(&bname));
        match (slot, idx) {
            (Some(VarSlot::Scalar(v)), None) => Ok(v.clone()),
            (Some(VarSlot::Array(_)), None) => {
                Err(format!("can't read \"{raw_name}\": variable is array"))
            }
            (Some(VarSlot::Array(map)), Some(k)) => map
                .entries
                .get(k)
                .map(|entry| entry.value.clone())
                .ok_or_else(|| format!("can't read \"{raw_name}\": no such element in array")),
            (Some(VarSlot::Scalar(_)), Some(_)) => {
                Err(format!("can't read \"{raw_name}\": variable isn't array"))
            }
            _ => Err(format!("can't read \"{raw_name}\": no such variable")),
        }
    }

    pub fn set_var(&mut self, raw_name: &str, val: String) -> Result<String, String> {
        self.set_scalar(raw_name, val.into()).map(|value| value.text)
    }

    pub(crate) fn set_scalar(&mut self, raw_name: &str, val: TclScalar) -> Result<TclScalar, String> {
        // (a new value object: no longer the literal of a `set VAR LITERAL`)
        self.literal_vars.remove(&(self.current_frame, raw_name.to_owned()));
        let (is_global, base, idx) = self.parse_var_ref(raw_name);
        let start_frame = if is_global { 0 } else { self.current_frame };
        let (fidx, bname) = self.resolve_target(start_frame, base.to_string());
        if fidx == 0 && bname == "tcl_precision" && idx.is_none() {
            // (tcl_precision is linked to the precision Tcl_PrintDouble uses)
            let n = val.text.trim().parse::<i64>()
                .map_err(|_| format!("can't set \"{raw_name}\": variable must have integer value"))?;
            if !(0..=17).contains(&n) {
                return Err(format!("can't set \"{raw_name}\": improper value for precision"));
            }
            crate::expr::set_tcl_precision(n as u32);
        }
        if fidx == 0
            && let Some(host_rc) = self.host.clone()
        {
            if bname == FUNCTION_ARGUMENT_LIMIT_VAR {
                let reason = if idx.is_none() { "linked variable is read-only" } else { "variable isn't array" };
                return Err(format!("can't set \"{raw_name}\": {reason}"));
            }
            if bname == "sqlite_pending_byte" {
                return match idx {
                    None => {
                        crate::harness::set_pending_byte_str(&host_rc, &val.text)?;
                        Ok(val.text.into())
                    }
                    Some(_) => Err(format!("can't set \"{raw_name}\": variable isn't array")),
                };
            }
            if crate::harness::is_vfs_counter_var(&bname) {
                return match idx {
                    None => {
                        crate::harness::set_vfs_counter_str(&host_rc, &bname, &val.text)?;
                        Ok(val.text.into())
                    }
                    Some(_) => Err(format!("can't set \"{raw_name}\": variable isn't array")),
                };
            }
        }
        let watched = fidx == 0 && !self.variable_watches.is_empty();
        let traced = self.frames[fidx].write_traces.contains_key(&bname);
        let notify_name = (watched || traced).then(|| bname.clone());
        let result = match idx {
            None => {
                if matches!(self.frames[fidx].vars.get(&bname), Some(VarSlot::Array(_))) {
                    return Err(format!("can't set \"{raw_name}\": variable is array"));
                }
                // test1.c Tcl_LinkVar(sqlite_fts3_enable_parentheses, TCL_LINK_INT)
                if fidx == 0 && bname == "sqlite_fts3_enable_parentheses" {
                    match crate::expr::parse_tcl_int(val.text.trim()) {
                        Some(v) => sqliters_core::FTS3_ENABLE_PARENTHESES
                            .store(v != 0, std::sync::atomic::Ordering::Relaxed),
                        None => {
                            return Err(format!(
                                "can't set \"{raw_name}\": variable must have integer value"
                            ));
                        }
                    }
                }
                if fidx == 0
                    && bname == "sqlite_current_time"
                    && let Some(host) = &self.host
                {
                    let host = host.borrow();
                    if host.set_clock_seconds(&val.text).is_none() {
                        let seconds = host.clock_seconds().to_string();
                        self.frames[fidx]
                            .vars
                            .insert(bname, VarSlot::Scalar(seconds.into()));
                        return Err(format!(
                            "can't set \"{raw_name}\": variable must have integer value"
                        ));
                    }
                }
                self.frames[fidx]
                    .vars
                    .insert(bname, VarSlot::Scalar(val.clone()));
                Ok(val)
            }
            Some(k) => {
                let entry = self.frames[fidx]
                    .vars
                    .entry(bname)
                    .or_insert_with(|| VarSlot::Array(TclArray::default()));
                match entry {
                    VarSlot::Array(map) => {
                        map.insert(k.to_string(), val.clone());
                        Ok(val)
                    }
                    _ => Err(format!("can't set \"{raw_name}\": variable isn't array")),
                }
            }
        };
        let value = result?;
        if let Some(name) = notify_name {
            if watched {
                self.signal_variable_write(&name, idx);
            }
            if traced {
                let access_name = if is_global { &raw_name[..base.len() + 2] } else { base };
                if self.run_write_traces(fidx, &name, idx, access_name)
                    .map_err(|err| format!("can't set \"{raw_name}\": {}", err.err_msg()))?
                {
                    return Ok(self.get_scalar(raw_name).unwrap_or_else(|_| String::new().into()));
                }
            }
        }
        Ok(value)
    }

    fn run_write_traces(
        &mut self,
        frame_idx: usize,
        name: &str,
        element: Option<&str>,
        access_name: &str,
    ) -> TclResult<bool> {
        let frame = &mut self.frames[frame_idx];
        if frame.active_write_traces.iter().any(|(active, key)| {
            active == name && key.as_deref() == element
        }) {
            return Ok(false);
        }
        let Some(traces) = frame.write_traces.get(name) else {
            return Ok(false);
        };
        // Tcl invokes array-level traces before element traces, each newest first.
        let callbacks: Vec<_> = traces.iter().rev()
            .filter(|trace| trace.element.is_none())
            .chain(traces.iter().rev().filter(|trace| {
                element.is_some() && trace.element.as_deref() == element
            }))
            .cloned()
            .collect();
        if callbacks.is_empty() {
            return Ok(false);
        }
        frame.active_write_traces.push((name.to_owned(), element.map(str::to_owned)));
        let args = format_list(&[access_name, element.unwrap_or(""), "write"]);
        let saved_bytearray = self.last_result_is_bytearray;
        let result = callbacks.iter().try_for_each(|trace| {
            // A callback may remove one of the callbacks still waiting to run.
            if self.frames[frame_idx].write_traces.get(name).is_some_and(|traces| {
                traces.iter().any(|registered| Rc::ptr_eq(registered, trace))
            }) {
                self.eval(&format!("{} {args}", trace.command))?;
            }
            Ok(())
        });
        self.last_result_is_bytearray = saved_bytearray;
        self.frames[frame_idx].active_write_traces.pop();
        result.map(|()| true)
    }

    pub fn unset_var(&mut self, raw_name: &str, nocomplain: bool) -> Result<(), String> {
        let (is_global, base, idx) = self.parse_var_ref(raw_name);
        let start_frame = if is_global { 0 } else { self.current_frame };
        let (fidx, bname) = self.resolve_target(start_frame, base.to_string());
        if fidx == 0 && bname == FUNCTION_ARGUMENT_LIMIT_VAR && self.host.is_some() {
            // Tcl_LinkVar restores a linked variable when it is unset.
            return if idx.is_none() || nocomplain {
                Ok(())
            } else {
                Err(format!("can't unset \"{raw_name}\": variable isn't array"))
            };
        }
        if fidx == 0 && bname == "sqlite_pending_byte" && self.host.is_some() {
            return match idx {
                None => Err(format!(
                    "can't unset \"{raw_name}\": linked test-domain variable cannot be unset"
                )),
                Some(_) if nocomplain => Ok(()),
                Some(_) => Err(format!("can't unset \"{raw_name}\": variable isn't array")),
            };
        }
        if fidx == 0
            && bname == "sqlite_current_time"
            && idx.is_none()
            && let Some(host) = &self.host
        {
            let seconds = host.borrow().clock_seconds().to_string();
            self.frames[fidx]
                .vars
                .insert(bname, VarSlot::Scalar(seconds.into()));
            return Ok(());
        }
        self.frames[fidx].clear_write_traces(&bname, idx);
        match idx {
            None => {
                if self.frames[fidx].vars.remove(&bname).is_some() {
                    if fidx == 0 {
                        self.signal_variable_write(&bname, None);
                    }
                } else if !nocomplain {
                    return Err(format!("can't unset \"{raw_name}\": no such variable"));
                }
                Ok(())
            }
            Some(k) => {
                if let Some(VarSlot::Array(map)) = self.frames[fidx].vars.get_mut(&bname) {
                    if map.entries.remove(k).is_some() {
                        if fidx == 0 {
                            self.signal_variable_write(&bname, Some(k));
                        }
                    } else if !nocomplain {
                        return Err(format!(
                            "can't unset \"{raw_name}\": no such element in array"
                        ));
                    }
                    Ok(())
                } else if nocomplain {
                    Ok(())
                } else {
                    Err(format!("can't unset \"{raw_name}\": no such variable"))
                }
            }
        }
    }

    pub fn var_exists(&self, raw_name: &str) -> bool {
        let (is_global, base, idx) = self.parse_var_ref(raw_name);
        let start_frame = if is_global { 0 } else { self.current_frame };
        let (fidx, bname) = self.resolve_target(start_frame, base.to_string());
        if fidx == 0 && bname == "sqlite_pending_byte" && self.host.is_some() {
            return idx.is_none();
        }
        match (self.frames.get(fidx).and_then(|f| f.vars.get(&bname)), idx) {
            (Some(VarSlot::Scalar(_)), None) => true,
            (Some(VarSlot::Array(_)), None) => true,
            (Some(VarSlot::Array(map)), Some(k)) => map.entries.contains_key(k),
            _ => false,
        }
    }

    pub fn set_array_entry(&mut self, arr_name: &str, key: &str, val: String) {
        self.set_array_scalar(arr_name, key, val.into());
    }

    pub(crate) fn set_array_scalar(&mut self, arr_name: &str, key: &str, val: TclScalar) {
        let (is_global, base, _) = self.parse_var_ref(arr_name);
        let start_frame = if is_global { 0 } else { self.current_frame };
        let (fidx, bname) = self.resolve_target(start_frame, base.to_string());
        let slot = self.frames[fidx]
            .vars
            .entry(bname)
            .or_insert_with(|| VarSlot::Array(TclArray::default()));
        if !matches!(slot, VarSlot::Array(_)) {
            *slot = VarSlot::Array(TclArray::default());
        }
        if let VarSlot::Array(map) = slot {
            map.insert(key.to_string(), val);
        }
    }

    // -------------------------------------------------------------------------
    // TCL 12-rule Script Parser & Evaluator
    // -------------------------------------------------------------------------

    /// Evaluates the contents of a script file: parsed and run command by command, not
    /// compiled as a whole, so its numeric constants are not registered ahead of time.
    pub fn eval_file(&mut self, script: &str) -> TclResult<String> {
        self.uncompiled_next = true;
        self.eval(script)
    }

    pub fn eval(&mut self, script: &str) -> TclResult<String> {
        let uncompiled = std::mem::take(&mut self.uncompiled_next);
        if self.eval_depth > 0 && !uncompiled {
            self.register_compiled_constants(script);
        }
        self.eval_depth += 1;
        let res = self.eval_commands(script);
        self.eval_depth -= 1;
        res
    }

    /// Compiling a script (a procedure body, a `do_test` body, an `if` body ...) registers the
    /// numeric constants of its expressions (`expr {..}`, `if {..}`, `while {..}`) as literal
    /// objects with a numeric representation, which every literal of the same text shares
    /// (`lit_reps`) before the script runs.
    fn register_compiled_constants(&mut self, script: &str) {
        use std::hash::{Hash, Hasher};
        if script.len() < 6 || script.len() > 200_000 {
            return;
        }
        let mut h = std::collections::hash_map::DefaultHasher::new();
        script.hash(&mut h);
        if !self.prescanned.insert(h.finish()) {
            return;
        }
        let b = script.as_bytes();
        let mut i = 0;
        while i < b.len() {
            // a command word `expr`, `if`, `elseif`, `while` followed by a braced expression
            let at_word = i == 0 || !(b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_' || b[i - 1] == b'$' || b[i - 1] == b':');
            if at_word {
                for kw in ["expr", "elseif", "if", "while"] {
                    let k = kw.as_bytes();
                    if b[i..].starts_with(k) {
                        let mut j = i + k.len();
                        let ws = j;
                        while j < b.len() && (b[j] == b' ' || b[j] == b'\t') {
                            j += 1;
                        }
                        if j > ws && j < b.len() && b[j] == b'{' {
                            let start = j + 1;
                            let mut depth = 1;
                            let mut e = start;
                            while e < b.len() && depth > 0 {
                                match b[e] {
                                    b'\\' => e += 1,
                                    b'{' => depth += 1,
                                    b'}' => depth -= 1,
                                    _ => {}
                                }
                                e += 1;
                            }
                            if depth == 0 {
                                self.register_expr_constants(&script[start..e - 1]);
                            }
                        }
                        break;
                    }
                }
            }
            i += 1;
        }
    }

    fn register_expr_constants(&mut self, expr: &str) {
        #[derive(PartialEq, Clone, Copy)]
        enum Tok {
            Num,
            Op,
            Other,
        }
        let b = expr.as_bytes();
        let mut toks: Vec<(Tok, usize, usize, bool)> = Vec::new();
        let mut i = 0;
        while i < b.len() {
            let c = b[i];
            if c.is_ascii_whitespace() {
                i += 1;
            } else if c == b'$' {
                let st = i;
                i += 1;
                while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_' || b[i] == b':') {
                    i += 1;
                }
                toks.push((Tok::Other, st, i, false));
            } else if c == b'"' {
                let st = i;
                i += 1;
                while i < b.len() && b[i] != b'"' {
                    i += 1;
                }
                i += 1;
                toks.push((Tok::Other, st, i.min(b.len()), false));
            } else if c.is_ascii_digit() {
                let st = i;
                let mut is_float = false;
                if c == b'0' && i + 1 < b.len() && matches!(b[i + 1], b'x' | b'X') {
                    i += 2;
                    while i < b.len() && b[i].is_ascii_hexdigit() {
                        i += 1;
                    }
                } else {
                    while i < b.len() && b[i].is_ascii_digit() {
                        i += 1;
                    }
                    if i < b.len() && b[i] == b'.' {
                        is_float = true;
                        i += 1;
                        while i < b.len() && b[i].is_ascii_digit() {
                            i += 1;
                        }
                    }
                    if i < b.len() && matches!(b[i], b'e' | b'E') {
                        let mut j = i + 1;
                        if j < b.len() && matches!(b[j], b'+' | b'-') {
                            j += 1;
                        }
                        if j < b.len() && b[j].is_ascii_digit() {
                            is_float = true;
                            while j < b.len() && b[j].is_ascii_digit() {
                                j += 1;
                            }
                            i = j;
                        }
                    }
                }
                toks.push((Tok::Num, st, i, is_float));
            } else if c.is_ascii_alphabetic() || c == b'_' {
                let st = i;
                while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                    i += 1;
                }
                toks.push((Tok::Other, st, i, false));
            } else {
                let st = i;
                i += 1;
                // two-character operators
                if i < b.len() && matches!((c, b[i]), (b'*', b'*') | (b'<', b'<') | (b'>', b'>') | (b'<', b'=') | (b'>', b'=') | (b'=', b'=') | (b'!', b'=') | (b'&', b'&') | (b'|', b'|')) {
                    i += 1;
                }
                let op = !matches!(c, b'(' | b')' | b',' | b'?' | b':' | b'[' | b']' | b'{' | b'}');
                toks.push((if op { Tok::Op } else { Tok::Other }, st, i, false));
            }
        }
        // (an operator with numeric constants for all its operands is folded at compile time:
        // its constants are not literal objects of the script)
        for k in 0..toks.len() {
            let (kind, st, en, is_float) = toks[k];
            if kind != Tok::Num {
                continue;
            }
            let binary_left = k >= 2 && toks[k - 1].0 == Tok::Op && toks[k - 2].0 == Tok::Num;
            let binary_right = k + 2 < toks.len() + 0 && toks[k + 1].0 == Tok::Op && toks[k + 2].0 == Tok::Num;
            let unary = k >= 1
                && toks[k - 1].0 == Tok::Op
                && (k < 2 || toks[k - 2].0 == Tok::Op || (toks[k - 2].0 == Tok::Other && b[toks[k - 2].1] == b'('));
            if binary_left || binary_right || unary {
                continue;
            }
            self.lit_reps.insert(expr[st..en].to_owned(), if is_float { Rep::Double } else { Rep::Int });
        }
    }

    fn eval_commands(&mut self, script: &str) -> TclResult<String> {
        let body_discards = std::mem::take(&mut self.discard_next_eval);
        let bytes = script.as_bytes();
        let len = bytes.len();
        let mut i = 0usize;
        let mut last_result = String::new();
        self.last_result_is_bytearray = false;

        while i < len {
            // Skip command separators and whitespace
            while i < len {
                let b = bytes[i];
                if b == b' ' || b == b'\t' || b == b'\r' || b == b'\n' || b == b';' {
                    i += 1;
                } else if b == b'\\' && i + 1 < len && bytes[i + 1] == b'\n' {
                    i += 2;
                } else {
                    break;
                }
            }
            if i >= len {
                break;
            }

            // Comment at start of command
            if bytes[i] == b'#' {
                while i < len {
                    if bytes[i] == b'\\' && i + 1 < len && bytes[i + 1] == b'\n' {
                        i += 2;
                    } else if bytes[i] == b'\n' {
                        i += 1;
                        break;
                    } else {
                        i += 1;
                    }
                }
                continue;
            }

            // Parse words of a single command
            let mut words: Vec<String> = Vec::new();
            let mut bytearrays = Vec::new();
            let mut last_word_literal = false;
            let mut word_reps: Vec<Rep> = Vec::new();
            let mut word_vars: Vec<Option<String>> = Vec::new();
            while i < len {
                // Skip horizontal whitespace (and backslash-newline)
                while i < len {
                    if bytes[i] == b' ' || bytes[i] == b'\t' || bytes[i] == b'\r' {
                        i += 1;
                    } else if bytes[i] == b'\\' && i + 1 < len && bytes[i + 1] == b'\n' {
                        i += 2;
                    } else {
                        break;
                    }
                }
                if i >= len || bytes[i] == b'\n' || bytes[i] == b';' {
                    if i < len {
                        i += 1;
                    }
                    break;
                }

                // Check for `{*}` argument expansion
                let mut expand = false;
                if i + 3 < len
                    && &bytes[i..i + 3] == b"{*}"
                    && !matches!(bytes[i + 3], b' ' | b'\t' | b'\r' | b'\n' | b';')
                {
                    expand = true;
                    i += 3;
                }

                let word_start = i;
                let (word, next_i, bytearray) = self.parse_word(script, i)?;
                let literal_word = script.get(word_start..next_i)
                    .is_some_and(|raw| raw.starts_with('{') || !raw.contains(['$', '[']));
                i = next_i;
                if expand {
                    let items = parse_list(&word).map_err(TclControl::Error)?;
                    words.extend(items);
                    bytearrays.resize(words.len(), false);
                    word_reps.resize(words.len(), Rep::Infer);
                    word_vars.resize(words.len(), None);
                } else {
                    words.push(word);
                    bytearrays.push(bytearray);
                    word_reps.push(self.last_word_rep);
                    word_vars.push(self.last_word_var.take());
                }
                last_word_literal = literal_word && !expand;
            }

            if !words.is_empty() {
                // (literal sharing: remember `set VAR LITERAL`, see `literal_vars`)
                let literal_set = words.len() == 3 && words[0] == "set" && last_word_literal;
                let set_var = (words.len() == 3 && words[0] == "set").then(|| words[1].clone());
                if words[0] == "return" && words.len() == 2 {
                    // (`return LITERAL` returns the literal object; `return [cmd]` / `return
                    // $var` the object the substitution produced)
                    if last_word_literal {
                        self.result_literal = Some(words[1].clone());
                    } else if self.result_literal.as_deref() != Some(words[1].as_str()) {
                        self.result_literal = None;
                    }
                }
                let is_proc = self.procs.contains_key(words[0].as_str());
                // (the result of a command that is not the last of the script, or of the last
                // one of a loop body, is dropped: `append` need not build it)
                self.discard_result = body_discards || script_has_more_commands(bytes, i);
                self.cur_word_reps = word_reps;
                self.cur_word_vars = word_vars;
                let dispatched = self.dispatch_command_with_types(&words, &bytearrays);
                self.cur_word_reps.clear();
                self.cur_word_vars.clear();
                self.discard_result = false;
                last_result = dispatched?;
                // (these commands return a new string object: a numeric representation another
                // object with the same text had is not this result's)
                if matches!(words[0].as_str(),
                    "lindex" | "lrange" | "string" | "format" | "join" | "concat" | "list"
                        | "append" | "lappend" | "subst" | "regsub" | "split" | "lsort" | "lreverse")
                    && let Some(reps) = self.numeric_reps.as_mut()
                {
                    reps.remove(&last_result);
                }
                if let Some(var) = set_var {
                    let key = (self.current_frame, var);
                    if literal_set {
                        self.literal_vars.insert(key, words[2].clone());
                    } else {
                        self.literal_vars.remove(&key);
                    }
                }
                if words.len() == 2 && words[0] == "set" {
                    let key = (self.current_frame, words[1].clone());
                    self.result_literal =
                        self.literal_vars.get(&key).filter(|lit| **lit == last_result).cloned();
                } else if !is_proc {
                    self.result_literal = None;
                }
            }
        }

        Ok(last_result)
    }

    fn parse_word(&mut self, src: &str, mut i: usize) -> TclResult<(String, usize, bool)> {
        let bytes = src.as_bytes();
        let len = bytes.len();

        if bytes[i] == b'{' {
            i += 1;
            let start = i;
            let mut depth = 1usize;
            let mut has_bs_nl = false;
            while i < len && depth > 0 {
                if bytes[i] == b'\\' && i + 1 < len {
                    if bytes[i + 1] == b'\n' {
                        has_bs_nl = true;
                    }
                    i += 2;
                    continue;
                }
                if bytes[i] == b'{' {
                    depth += 1;
                } else if bytes[i] == b'}' {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                i += 1;
            }
            if depth != 0 {
                return Err(TclControl::Error("missing close-brace".to_string()));
            }
            let raw = &src[start..i];
            i += 1;
            let val = if has_bs_nl {
                collapse_backslash_newlines(raw)
            } else {
                raw.to_string()
            };
            self.last_word_rep = Rep::Lit;
            self.last_word_var = None;
            return Ok((val, i, false));
        }

        if bytes[i] == b'"' {
            i += 1;
            let start = i;
            let mut bytearray_end = None;
            let mut single_sub: Option<(usize, Rep)> = None;
            let mut single_var: Option<String> = None;
            let mut had_subst = false;
            let mut out = String::new();
            let mut closed = false;
            while i < len {
                match bytes[i] {
                    b'"' => {
                        closed = true;
                        i += 1;
                        break;
                    }
                    b'\\' => {
                        let (esc, nxt) = parse_backslash_escape(src, i);
                        out.push_str(&esc);
                        i = nxt;
                    }
                    b'$' | b'[' => {
                        let (val, nxt) = self.subst_word_component(src, i)?;
                        if i == start && self.last_result_is_bytearray {
                            bytearray_end = Some(nxt);
                        }
                        had_subst = true;
                        if i == start {
                            single_sub = Some((nxt, self.last_result_rep));
                            single_var = if bytes[i] == b'$' { self.last_var_name.clone() } else { None };
                        }
                        out.push_str(&val);
                        i = nxt;
                    }
                    _ => {
                        let ch = src[i..].chars().next().unwrap();
                        out.push(ch);
                        i += ch.len_utf8();
                    }
                }
            }
            self.last_word_var = if matches!(single_sub, Some((end, _)) if end == i - 1) { single_var } else { None };
            self.last_word_rep = match single_sub {
                Some((end, rep)) if end == i - 1 => rep,
                _ if !had_subst => Rep::Lit,
                _ => Rep::Str,
            };
            if !closed {
                return Err(TclControl::Error("missing \"".to_string()));
            }
            return Ok((out, i, bytearray_end == Some(i - 1)));
        }

        let start = i;
        let mut bytearray_end = None;
        let mut single_sub: Option<(usize, Rep)> = None;
        let mut single_var: Option<String> = None;
        let mut had_subst = false;
        let mut out = String::new();
        while i < len {
            let b = bytes[i];
            if b == b' ' || b == b'\t' || b == b'\r' || b == b'\n' || b == b';' {
                break;
            }
            match b {
                b'\\' => {
                    if i + 1 < len && bytes[i + 1] == b'\n' {
                        break;
                    }
                    let (esc, nxt) = parse_backslash_escape(src, i);
                    out.push_str(&esc);
                    i = nxt;
                }
                b'$' | b'[' => {
                    let (val, nxt) = self.subst_word_component(src, i)?;
                    if i == start && self.last_result_is_bytearray {
                        bytearray_end = Some(nxt);
                    }
                    had_subst = true;
                    if i == start {
                        single_sub = Some((nxt, self.last_result_rep));
                        single_var = if bytes[i] == b'$' { self.last_var_name.clone() } else { None };
                    }
                    out.push_str(&val);
                    i = nxt;
                }
                _ => {
                    let ch = src[i..].chars().next().unwrap();
                    out.push(ch);
                    i += ch.len_utf8();
                }
            }
        }
        self.last_word_var = if matches!(single_sub, Some((end, _)) if end == i) { single_var } else { None };
        self.last_word_rep = match single_sub {
            Some((end, rep)) if end == i => rep,
            _ if !had_subst => Rep::Lit,
            _ => Rep::Str,
        };
        Ok((out, i, bytearray_end == Some(i)))
    }

    fn subst_word_component(&mut self, src: &str, i: usize) -> TclResult<(String, usize)> {
        if src.as_bytes()[i] == b'$' {
            self.subst_dollar(src, i, true)
        } else {
            self.subst_bracket(src, i, true)
        }
    }

    fn subst_scalar_var(&mut self, name: &str) -> TclResult<String> {
        let value = self.get_scalar(name).map_err(TclControl::Error)?;
        self.last_result_is_bytearray = value.bytearray;
        self.last_result_rep = value.rep;
        self.last_var_name = Some(name.to_owned());
        Ok(value.text)
    }

    pub fn subst_dollar(
        &mut self,
        src: &str,
        idx: usize,
        do_eval: bool,
    ) -> TclResult<(String, usize)> {
        self.last_result_is_bytearray = false;
        self.last_result_rep = Rep::Infer;
        self.last_var_name = None;
        // src.as_bytes()[idx] == b'$'
        let bytes = src.as_bytes();
        let len = bytes.len();
        let mut i = idx + 1;
        if i >= len {
            return Ok(("$".to_string(), i));
        }

        // `${varname}`
        if bytes[i] == b'{' {
            i += 1;
            let start = i;
            while i < len && bytes[i] != b'}' {
                i += 1;
            }
            if i >= len {
                return Err(TclControl::Error(
                    "missing close-brace for variable name".to_string(),
                ));
            }
            let name = &src[start..i];
            i += 1;
            if !do_eval {
                return Ok((String::new(), i));
            }
            let val = self.subst_scalar_var(name)?;
            return Ok((val, i));
        }

        // `$varname` or `$::varname` or `$arr(index)`
        let name_start = i;
        while i < len
            && (bytes[i].is_ascii_alphanumeric()
                || bytes[i] == b'_'
                || (bytes[i] == b':' && i + 1 < len && bytes[i + 1] == b':'))
        {
            if bytes[i] == b':' {
                i += 2;
            } else {
                i += 1;
            }
        }

        if i == name_start {
            // Bare `$` not followed by varname
            return Ok(("$".to_string(), idx + 1));
        }

        let base_name = &src[name_start..i];

        // Array index `$arr(...)`
        if i < len && bytes[i] == b'(' {
            i += 1;
            let mut key = String::new();
            let mut closed = false;
            while i < len {
                match bytes[i] {
                    b')' => {
                        closed = true;
                        i += 1;
                        break;
                    }
                    b'\\' => {
                        let (esc, nxt) = parse_backslash_escape(src, i);
                        key.push_str(&esc);
                        i = nxt;
                    }
                    b'$' => {
                        let (v, nxt) = self.subst_dollar(src, i, do_eval)?;
                        key.push_str(&v);
                        i = nxt;
                    }
                    b'[' => {
                        let (v, nxt) = self.subst_bracket(src, i, do_eval)?;
                        key.push_str(&v);
                        i = nxt;
                    }
                    _ => {
                        let ch = src[i..].chars().next().unwrap();
                        key.push(ch);
                        i += ch.len_utf8();
                    }
                }
            }
            if !closed {
                return Err(TclControl::Error(
                    "missing ')' in array variable".to_string(),
                ));
            }
            if !do_eval {
                return Ok((String::new(), i));
            }
            let full = format!("{base_name}({key})");
            let val = self.subst_scalar_var(&full)?;
            return Ok((val, i));
        }

        if !do_eval {
            return Ok((String::new(), i));
        }
        let val = self.subst_scalar_var(base_name)?;
        Ok((val, i))
    }

    pub fn subst_bracket(
        &mut self,
        src: &str,
        idx: usize,
        do_eval: bool,
    ) -> TclResult<(String, usize)> {
        // Find matching `]` respecting TCL quoting/braces/nested brackets
        let end = find_matching_bracket(src, idx).map_err(TclControl::Error)?;
        let inner = &src[idx + 1..end];
        if !do_eval {
            return Ok((String::new(), end + 1));
        }
        let res = self.eval(inner)?;
        Ok((res, end + 1))
    }

    pub fn subst_string(
        &mut self,
        src: &str,
        do_backslashes: bool,
        do_vars: bool,
        do_cmds: bool,
    ) -> TclResult<String> {
        let bytes = src.as_bytes();
        let mut i = 0;
        let mut out = String::new();
        while i < bytes.len() {
            if do_backslashes && bytes[i] == b'\\' {
                let (esc, nxt) = parse_backslash_escape(src, i);
                out.push_str(&esc);
                i = nxt;
            } else if do_vars && bytes[i] == b'$' {
                let (val, nxt) = self.subst_dollar(src, i, true)?;
                out.push_str(&val);
                i = nxt;
            } else if do_cmds && bytes[i] == b'[' {
                let (val, nxt) = self.subst_bracket(src, i, true)?;
                out.push_str(&val);
                i = nxt;
            } else {
                let ch = src[i..].chars().next().unwrap();
                out.push(ch);
                i += ch.len_utf8();
            }
        }
        Ok(out)
    }

    // -------------------------------------------------------------------------
    // Command Dispatcher
    // -------------------------------------------------------------------------

    pub fn dispatch_command(&mut self, words: &[String]) -> TclResult<String> {
        self.dispatch_command_with_types(words, &[])
    }

    pub(crate) fn dispatch_command_with_types(&mut self, words: &[String], bytearrays: &[bool]) -> TclResult<String> {
        let raw_cmd = words[0].as_str();
        let cmd = raw_cmd.strip_prefix("::").unwrap_or(raw_cmd);
        let args = &words[1..];
        let arg_types = bytearrays.get(1..).unwrap_or_default();
        self.last_result_is_bytearray = false;
        let word_reps = std::mem::take(&mut self.cur_word_reps);
        let word_vars = std::mem::take(&mut self.cur_word_vars);
        self.last_result_rep = Rep::Infer;

        if self.scoped_command.as_ref().is_some_and(|command| {
            command.accepts(cmd) && (command.shadows_script_command() || !self.procs.contains_key(cmd))
        }) {
            let command = self.scoped_command.take().expect("matched scoped command");
            let result = command.invoke(self, cmd, args, arg_types);
            self.scoped_command = Some(command);
            return result;
        }

        // 1. User/tester.tcl defined procs take precedence over built-ins when overridden
        //    (e.g., `proc puts` in tester.tcl!)
        if let Some(proc_def) = self.procs.get(cmd).cloned() {
            return self.call_proc(cmd, &proc_def, args, arg_types, &word_reps);
        }

        // 2. Host commands (`sqlite3`, `db`, `do_test`, `hexio_*`, etc.)
        if let Some(host_rc) = self.host.clone()
            && let Some(res) = crate::harness::invoke_host_cmd(&host_rc, self, cmd, args)
        {
            return res;
        }

        // (Tcl defines each math function as a command too: ::tcl::mathfunc::srand ...)
        if let Some(func) = cmd.strip_prefix("::").unwrap_or(cmd).strip_prefix("tcl::mathfunc::") {
            let val = crate::expr::math_func_command(func, args).map_err(TclControl::Error)?;
            self.last_result_is_bytearray = false;
            self.last_result_rep = match val {
                crate::expr::ExprVal::Int(_) => Rep::Int,
                crate::expr::ExprVal::Float(_) => Rep::Double,
                crate::expr::ExprVal::Str(_) => Rep::Lit,
            };
            return Ok(val.to_tcl_string());
        }

        // 3. Built-in TCL commands (resolved through command-identity table)
        let Some(target) = self.builtins.get(cmd).copied() else {
            return Err(TclControl::Error(format!(
                "invalid command name \"{}\"",
                words[0]
            )));
        };

        match target {
            "set" => self.cmd_set(args, arg_types, word_reps.get(2).copied().unwrap_or_default()),
            "unset" | "unset_nocomplain" => self.cmd_unset(target == "unset_nocomplain", args),
            "incr" => {
                if let Some(var) = args.first() {
                    let key = (self.current_frame, var.clone());
                    if let Some(lit) = self.literal_vars.remove(&key)
                        && self.get_var(var).is_ok_and(|v| v == lit)
                    {
                        self.shimmered_literals.insert(lit);
                    }
                }
                // (incr on a shared object duplicates it: the literal keeps its representation)
                let out = self.cmd_incr(args)?;
                self.last_result_rep = Rep::Int;
                if let Some(reps) = self.numeric_reps.as_mut() {
                    reps.insert(out.clone(), false);
                }
                Ok(out)
            }
            "append" => self.cmd_append(args),
            "lappend" => {
                let out = self.cmd_lappend(args)?;
                self.last_result_rep = Rep::List;
                Ok(out)
            }
            "trace" => self.cmd_trace(args),
            "global" => self.cmd_global(args),
            "variable" => self.cmd_variable(args),
            "upvar" => self.cmd_upvar(args),
            "proc" => self.cmd_proc(args),
            "rename" => self.cmd_rename(args),
            "if" => self.cmd_if(args),
            "for" => self.cmd_for(args),
            "foreach" => {
                let elem: Vec<Rep> = word_reps.iter().skip(1).map(|r| elem_rep(Some(r))).collect();
                self.cmd_foreach(args, &elem)
            }
            "lmap" => {
                let elem: Vec<Rep> = word_reps.iter().skip(1).map(|r| elem_rep(Some(r))).collect();
                self.cmd_lmap(args, &elem)
            }
            "while" => self.cmd_while(args),
            "switch" => self.cmd_switch(args),
            "break" => Err(TclControl::Break),
            "continue" => Err(TclControl::Continue),
            "return" => self.cmd_return(args, arg_types, &word_reps),
            "error" => {
                let msg = args.first().cloned().unwrap_or_default();
                Err(TclControl::Error(msg))
            }
            "catch" => self.cmd_catch(args),
            "eval" => {
                let joined = if args.len() == 1 {
                    args[0].clone()
                } else {
                    args.iter()
                        .map(|s| s.trim_matches([' ', '\t', '\r', '\n', '\x0b', '\x0c']))
                        .filter(|s| !s.is_empty())
                        .collect::<Vec<_>>()
                        .join(" ")
                };
                self.eval(&joined)
            }
            "uplevel" => self.cmd_uplevel(args),
            "subst" => {
                let out = self.cmd_subst(args)?;
                self.last_result_rep = Rep::Str;
                Ok(out)
            }
            "expr" => {
                let expr_str = args.join(" ");
                let val = eval_expr(self, &expr_str)?;
                // (expr's result is a new number or string object, never a byte array)
                self.last_result_is_bytearray = false;
                let out = val.to_tcl_string();
                self.last_result_rep = match val {
                    crate::expr::ExprVal::Int(_) => Rep::Int,
                    crate::expr::ExprVal::Float(_) => Rep::Double,
                    crate::expr::ExprVal::Str(_) => Rep::Lit,
                };
                if let Some(reps) = self.numeric_reps.as_mut() {
                    match val {
                        crate::expr::ExprVal::Int(_) => { reps.insert(out.clone(), false); }
                        crate::expr::ExprVal::Float(_) => { reps.insert(out.clone(), true); }
                        crate::expr::ExprVal::Str(_) => {}
                    }
                }
                Ok(out)
            }
            "list" => {
                // (the elements are the argument objects: pure strings when all arguments are)
                self.last_result_rep = if word_reps.iter().skip(1).all(|r| matches!(r, Rep::Str | Rep::Lit)) {
                    Rep::Str
                } else {
                    Rep::List
                };
                Ok(format_list(args))
            }
            "concat" => {
                let mut parts = Vec::new();
                for a in args {
                    let t = a.trim();
                    if !t.is_empty() {
                        parts.push(t);
                    }
                }
                Ok(parts.join(" "))
            }
            "split" => {
                let out = self.cmd_split(args)?;
                self.last_result_rep = Rep::Str;
                Ok(out)
            }
            "join" => {
                let out = self.cmd_join(args)?;
                self.last_result_rep = Rep::Str;
                Ok(out)
            }
            "llength" => {
                let n = crate::list::list_len(args.first().map_or("", String::as_str))
                    .map_err(TclControl::Error)?;
                self.last_result_rep = Rep::Int;
                Ok(n.to_string())
            }
            "lindex" => {
                let out = self.cmd_lindex(args)?;
                self.last_result_rep = elem_rep(word_reps.get(1));
                if self.last_result_rep == Rep::Infer
                    && args.len() == 2
                    && let Ok(idx) = args[1].trim().parse::<usize>()
                    && let Some(r) = self.list_elem_type(&args[0], idx)
                {
                    if r == Rep::PureByteArray {
                        self.last_result_is_bytearray = true;
                        self.last_result_rep = Rep::Infer;
                    } else {
                        self.last_result_rep = r;
                    }
                }
                Ok(out)
            }
            "lrange" => {
                let out = self.cmd_lrange(args)?;
                self.last_result_rep = list_rep(word_reps.get(1));
                Ok(out)
            }
            "linsert" => self.cmd_linsert(args),
            "lreplace" => self.cmd_lreplace(args),
            "lset" => self.cmd_lset(args),
            // Tcl 8.6 lassign: each variable takes the next element ("" when the list is
            // exhausted); the result is the list of the elements left over
            "lassign" => {
                if args.is_empty() {
                    return Err(TclControl::Error(
                        "wrong # args: should be \"lassign list ?varName ...?\"".to_string(),
                    ));
                }
                let items = parse_list(&args[0]).map_err(TclControl::Error)?;
                for (i, name) in args[1..].iter().enumerate() {
                    let v = items.get(i).cloned().unwrap_or_default();
                    self.set_var(name, v).map_err(TclControl::Error)?;
                }
                let rest = items.get(args.len() - 1..).unwrap_or(&[]);
                Ok(format_list(rest))
            }
            "lsearch" => self.cmd_lsearch(args),
            "lsort" => {
                let out = self.cmd_lsort(args)?;
                self.last_result_rep = list_rep(word_reps.last());
                Ok(out)
            }
            "string" => {
                // (these subcommands convert their string operands to the `string` object type,
                // which replaces a numeric internal representation)
                if matches!(
                    args.first().map(String::as_str),
                    Some("length" | "index" | "range" | "tolower" | "toupper" | "totitle" | "repeat" | "reverse" | "first" | "last" | "replace")
                ) {
                    let operands: &[usize] = match args.first().map(String::as_str) {
                        Some("first" | "last") => &[2, 3],
                        _ => &[2],
                    };
                    for &w in operands {
                        if w < words.len() {
                            self.drop_numeric_rep(word_vars.get(w).and_then(|v| v.as_deref()), &words[w], word_reps.get(w).copied().unwrap_or_default());
                        }
                    }
                }
                let out = self.cmd_string(args)?;
                // (Tcl 8.6 StringRangeCmd / StringReplaceCmd: operating on a pure byte-array
                // produces a pure byte-array when the replacement, if any, is also byte-array)
                if args.first().map(String::as_str) == Some("range")
                    && arg_types.get(1).copied().unwrap_or(false)
                {
                    self.last_result_is_bytearray = true;
                    self.last_result_rep = Rep::Infer;
                    return Ok(out);
                }
                if args.first().map(String::as_str) == Some("replace")
                    && arg_types.get(1).copied().unwrap_or(false)
                    && (args.len() < 5 || arg_types.get(4).copied().unwrap_or(false))
                {
                    self.last_result_is_bytearray = true;
                    self.last_result_rep = Rep::Infer;
                    return Ok(out);
                }
                // (length/first/last/compare/... return numbers; the others new string objects)
                self.last_result_rep = if matches!(
                    args.first().map(String::as_str),
                    Some("length" | "bytelength" | "first" | "last" | "compare" | "equal" | "match" | "is" | "wordstart" | "wordend")
                ) { Rep::Int } else { Rep::Str };
                // (trim, map, range ... return their argument object when nothing changed)
                if matches!(
                    args.first().map(String::as_str),
                    Some("trim" | "trimleft" | "trimright" | "map" | "range" | "replace")
                ) && let Some(i) = args.iter().skip(1).position(|a| *a == out)
                {
                    self.last_result_rep = word_reps.get(i + 2).copied().unwrap_or(Rep::Str);
                }
                Ok(out)
            }
            "array" => {
                self.array_set_elem = elem_rep(word_reps.get(3));
                self.cmd_array(args)
            }
            "info" => self.cmd_info(args),
            "format" => {
                let out = self.cmd_format(args)?;
                // (a new string; `%d` alone gives the integer object)
                self.last_result_rep = if args.first().is_some_and(|f| f == "%d") { Rep::Int } else { Rep::Str };
                Ok(out)
            }
            "scan" => self.cmd_scan(args),
            "regexp" => self.cmd_regexp(args),
            "regsub" => self.cmd_regsub(args),
            "binary" => {
                let r = self.cmd_binary(args);
                // (`binary scan DATA ...` takes the byte array of DATA: a variable's string
                // object becomes a byte-array object that keeps its string representation)
                if r.is_ok()
                    && args.first().is_some_and(|a| a == "scan")
                    && let Some(Some(var)) = word_vars.get(2)
                    && self.get_scalar(var).is_ok_and(|v| !v.bytearray)
                {
                    self.shimmer_var(var, Rep::ByteArray);
                }
                r
            }
            "file" => self.cmd_file(args),
            "glob" => self.cmd_glob(args),
            "cd" => {
                if let Some(dir) = args.first() {
                    let p = self.resolve_path(dir);
                    sqliters_vfs::set_thread_relative_base(Some(p.clone()));
                    self.cwd = p;
                }
                Ok(String::new())
            }
            "pwd" => Ok(self.cwd.to_string_lossy().into_owned()),
            "open" => self.cmd_open(args),
            "puts" | "puts_override" => self.cmd_puts(args),
            "gets" => self.cmd_gets(args),
            "read" => self.cmd_read(args),
            "close" => self.cmd_close(args),
            "flush" => self.cmd_flush(args),
            "fconfigure" => self.cmd_fconfigure(args),
            "fileevent" => self.cmd_fileevent(args),
            "eof" => self.cmd_eof(args),
            "seek" => self.cmd_seek(args),
            "tell" => self.cmd_tell(args),
            "chan" => self.cmd_chan(args),
            "time" => self.cmd_time(args),
            "clock" => self.cmd_clock(args),
            "namespace" => self.cmd_namespace(args),
            "encoding" => self.cmd_encoding(args),
            "dict" => {
                let out = self.cmd_dict(args)?;
                if args.first().is_some_and(|a| a == "get") {
                    self.last_result_rep = elem_rep(word_reps.get(2));
                } else if args.first().is_some_and(|a| matches!(a.as_str(), "create" | "set" | "replace" | "merge" | "remove" | "filter")) {
                    // (the values are the argument objects)
                    self.last_result_rep = if word_reps.iter().skip(2).all(|r| matches!(r, Rep::Str | Rep::Lit)) { Rep::Str } else { Rep::List };
                }
                Ok(out)
            }
            "after" => self.cmd_after(args),
            "vwait" => self.cmd_vwait(args),
            "update" => self.cmd_update(args),
            "pid" => {
                if let Some(chan_id) = args.first() {
                    if let Some(OpenChannel::Pipe { child, .. }) = self.channels.get(chan_id) {
                        Ok(child.id().to_string())
                    } else if self.channels.contains_key(chan_id) {
                        Ok(String::new())
                    } else {
                        Err(TclControl::Error(format!(
                            "can not find channel named \"{chan_id}\""
                        )))
                    }
                } else {
                    Ok(std::process::id().to_string())
                }
            }
            "exec" => self.cmd_exec(args),
            "exit" => self.cmd_exit(args),
            _ => Err(TclControl::Error(format!(
                "invalid command name \"{}\"",
                words[0]
            ))),
        }
    }

    fn call_proc(&mut self, _name: &str, proc_def: &TclProc, args: &[String], bytearrays: &[bool], word_reps: &[Rep]) -> TclResult<String> {
        let mut frame = CallFrame::default();
        let min_args = proc_def
            .params
            .iter()
            .filter(|(_, def)| def.is_none())
            .count();
        if args.len() < min_args || (!proc_def.has_varargs && args.len() > proc_def.params.len()) {
            return Err(TclControl::Error(format!(
                "wrong # args: should be \"{_name} ...\""
            )));
        }

        for (i, (pname, def_val)) in proc_def.params.iter().enumerate() {
            let val = if let Some(a) = args.get(i) {
                a.clone()
            } else {
                def_val.clone().unwrap_or_default()
            };
            frame.vars.insert(pname.clone(), VarSlot::Scalar(TclScalar {
                text: val,
                bytearray: bytearrays.get(i).copied().unwrap_or(false),
                canonical_list: false,
                rep: word_reps.get(i + 1).copied().unwrap_or_default(),
            }));
        }

        if proc_def.has_varargs {
            let rest = if args.len() > proc_def.params.len() {
                &args[proc_def.params.len()..]
            } else {
                &[]
            };
            frame
                .vars
                .insert("args".to_string(), VarSlot::Scalar(format_list(rest).into()));
        }

        let prev_frame = self.current_frame;
        frame.caller_frame = prev_frame;
        let new_idx = self.frames.len();
        self.frames.push(frame);
        self.current_frame = new_idx;

        let res = self.eval(&proc_def.body);

        self.frames.truncate(new_idx);
        self.current_frame = prev_frame;

        match res {
            Ok(v) => Ok(v),
            Err(TclControl::Return { code, value }) => match code {
                0 => Ok(value),
                // `return -code return`: the caller of the procedure returns too (TCL_RETURN)
                2 => Err(TclControl::Return { code: 0, value }),
                1 => Err(TclControl::Error(value)),
                3 => Err(TclControl::Break),
                4 => Err(TclControl::Continue),
                _ => Ok(value),
            },
            Err(other) => Err(other),
        }
    }

    // -------------------------------------------------------------------------
    // Individual Built-in Commands
    // -------------------------------------------------------------------------

    fn cmd_set(&mut self, args: &[String], bytearrays: &[bool], rep: Rep) -> TclResult<String> {
        let value = match args {
            [name] => self.get_scalar(name),
            [name, text] => self.set_scalar(name, TclScalar {
                text: text.clone(),
                bytearray: bytearrays.get(1).copied().unwrap_or(false),
                canonical_list: false,
                rep,
            }),
            _ => return Err(TclControl::Error(
                "wrong # args: should be \"set varName ?newValue?\"".to_string(),
            )),
        }.map_err(TclControl::Error)?;
        self.last_result_is_bytearray = value.bytearray;
        self.last_result_rep = value.rep;
        Ok(value.text)
    }

    fn cmd_unset(&mut self, mut nocomplain: bool, args: &[String]) -> TclResult<String> {
        let mut idx = 0;
        while idx < args.len() {
            if args[idx] == "-nocomplain" {
                nocomplain = true;
                idx += 1;
            } else if args[idx] == "--" {
                idx += 1;
                break;
            } else {
                break;
            }
        }
        for name in &args[idx..] {
            self.unset_var(name, nocomplain)
                .map_err(TclControl::Error)?;
        }
        Ok(String::new())
    }

    fn cmd_incr(&mut self, args: &[String]) -> TclResult<String> {
        if args.is_empty() || args.len() > 2 {
            return Err(TclControl::Error(
                "wrong # args: should be \"incr varName ?increment?\"".to_string(),
            ));
        }
        let delta = if args.len() == 2 {
            parse_tcl_int128(args[1].trim()).ok_or_else(|| {
                TclControl::Error(format!("expected integer but got \"{}\"", args[1]))
            })?
        } else {
            1
        };
        let cur = match self.get_var(&args[0]) {
            Ok(s) => parse_tcl_int128(s.trim())
                .ok_or_else(|| TclControl::Error(format!("expected integer but got \"{s}\"")))?,
            Err(_) => 0,
        };
        let next = cur.checked_add(delta)
            .ok_or_else(|| TclControl::Error("integer value too large to represent".to_owned()))?
            .to_string();
        self.set_scalar(&args[0], TclScalar { text: next, bytearray: false, canonical_list: false, rep: Rep::Int })
            .map(|value| value.text)
            .map_err(TclControl::Error)
    }

    fn cmd_append(&mut self, args: &[String]) -> TclResult<String> {
        if args.is_empty() {
            return Err(TclControl::Error(
                "wrong # args: should be \"append varName ?value ...?\"".to_string(),
            ));
        }
        // (Tcl appends to the variable's object in place; with the result dropped, a plain
        // variable is extended without copying it)
        if std::mem::take(&mut self.discard_result) && self.append_in_place(&args[0], &args[1..]) {
            return Ok(String::new());
        }
        let mut cur = self.get_var(&args[0]).unwrap_or_default();
        for v in &args[1..] {
            cur.push_str(v);
        }
        self.last_result_rep = Rep::Str;
        self.set_scalar(&args[0], TclScalar { text: cur, bytearray: false, canonical_list: false, rep: Rep::Str })
            .map(|v| v.text)
            .map_err(TclControl::Error)
    }

    /// `append` on an existing plain scalar of the current frame that nothing watches or traces;
    /// false when the variable is anything else (the general path then runs).
    fn append_in_place(&mut self, raw_name: &str, parts: &[String]) -> bool {
        if raw_name.contains(['(', ':']) || self.current_frame == 0 && !self.variable_watches.is_empty() {
            return false;
        }
        // (variables the host links to the library are set through `set_scalar`)
        if self.current_frame == 0
            && (raw_name.starts_with("sqlite") || raw_name == "tcl_precision" || raw_name == FUNCTION_ARGUMENT_LIMIT_VAR)
        {
            return false;
        }
        let frame = self.current_frame;
        if self.frames[frame].write_traces.contains_key(raw_name)
            || (!self.literal_vars.is_empty() && self.literal_vars.contains_key(&(frame, raw_name.to_owned())))
        {
            return false;
        }
        match self.frames[frame].vars.get_mut(raw_name) {
            Some(VarSlot::Scalar(scalar)) if !scalar.bytearray => {
                for part in parts {
                    scalar.text.push_str(part);
                }
                scalar.canonical_list = false;
                // (appending builds a new string object)
                scalar.rep = Rep::Str;
                true
            }
            _ => false,
        }
    }

    /// `lappend` on an existing plain scalar of the current frame that nothing watches or traces;
    /// false when the variable is anything else (the general path then runs).
    fn lappend_in_place(&mut self, raw_name: &str, parts: &[String]) -> bool {
        if raw_name.contains(['(', ':']) || self.current_frame == 0 && !self.variable_watches.is_empty() {
            return false;
        }
        if self.current_frame == 0
            && (raw_name.starts_with("sqlite") || raw_name == "tcl_precision" || raw_name == FUNCTION_ARGUMENT_LIMIT_VAR)
        {
            return false;
        }
        let frame = self.current_frame;
        if self.frames[frame].write_traces.contains_key(raw_name)
            || (!self.literal_vars.is_empty() && self.literal_vars.contains_key(&(frame, raw_name.to_owned())))
        {
            return false;
        }
        match self.frames[frame].vars.get_mut(raw_name) {
            Some(VarSlot::Scalar(scalar)) if !scalar.bytearray && (scalar.canonical_list || scalar.text.is_empty()) => {
                crate::list::append_list_elems(&mut scalar.text, parts);
                scalar.canonical_list = true;
                scalar.rep = Rep::Infer;
                true
            }
            _ => false,
        }
    }

    fn cmd_lappend(&mut self, args: &[String]) -> TclResult<String> {
        if args.is_empty() {
            return Err(TclControl::Error(
                "wrong # args: should be \"lappend varName ?value ...?\"".to_string(),
            ));
        }
        // (Tcl_ListObjAppendElement mutates the list object in place; with the result dropped,
        // a plain canonical-list variable is extended without cloning its entire text)
        if std::mem::take(&mut self.discard_result) && self.lappend_in_place(&args[0], &args[1..]) {
            return Ok(String::new());
        }
        // (Tcl_ListObjAppendElement keeps the list representation; a value lappend built is a
        // canonical list, so the new elements are formatted onto its text)
        let formatted = match self.get_scalar(&args[0]) {
            Ok(current) if current.canonical_list && !current.bytearray => {
                let mut text = current.text;
                crate::list::append_list_elems(&mut text, &args[1..]);
                text
            }
            Ok(current) => {
                let mut items = parse_list(&current.text).map_err(TclControl::Error)?;
                items.extend(args[1..].iter().cloned());
                format_list(&items)
            }
            Err(_) => format_list(&args[1..]),
        };
        self.set_scalar(&args[0], TclScalar { text: formatted, bytearray: false, canonical_list: true, rep: Rep::Infer })
            .map(|value| value.text)
            .map_err(TclControl::Error)
    }

    fn cmd_trace(&mut self, args: &[String]) -> TclResult<String> {
        let [action, kind, raw_name, operations, command] = args else {
            return Err(TclControl::Error(
                "wrong # args: should be \"trace add|remove variable name opList command\"".to_owned(),
            ));
        };
        if kind != "variable" || !matches!(action.as_str(), "add" | "remove") {
            return Err(TclControl::Error("unsupported trace subcommand".to_owned()));
        }
        let ops = parse_list(operations).map_err(TclControl::Error)?;
        if ops.is_empty() || ops.iter().any(|op| op != "write") {
            return Err(TclControl::Error("only variable write traces are supported".to_owned()));
        }

        let (is_global, base, element) = self.parse_var_ref(raw_name);
        let start_frame = if is_global { 0 } else { self.current_frame };
        let (frame_idx, name) = self.resolve_target(start_frame, base.to_owned());
        let frame = &mut self.frames[frame_idx];
        if action == "add" {
            if element.is_some() {
                let slot = frame.vars.entry(name.clone())
                    .or_insert_with(|| VarSlot::Array(TclArray::default()));
                if !matches!(slot, VarSlot::Array(_)) {
                    return Err(TclControl::Error(format!(
                        "can't trace \"{raw_name}\": variable isn't array"
                    )));
                }
            }
            frame.write_traces.entry(name).or_default().push(Rc::new(VariableWriteTrace {
                element: element.map(str::to_owned),
                command: command.clone(),
            }));
        } else if let Entry::Occupied(mut entry) = frame.write_traces.entry(name) {
            let traces = entry.get_mut();
            if let Some(pos) = traces.iter().rposition(|trace| {
                trace.element.as_deref() == element && trace.command == *command
            }) {
                traces.remove(pos);
            }
            if traces.is_empty() {
                entry.remove();
            }
        }
        Ok(String::new())
    }

    /// `variable ?name value ...? ?name?`: the variables of the current namespace (the global
    /// namespace outside `namespace eval`), set when a value is given; inside a procedure the
    /// names are linked as `global` does.
    fn cmd_variable(&mut self, args: &[String]) -> TclResult<String> {
        let ns = self.namespace_stack.last().filter(|ns| !ns.is_empty()).cloned();
        let mut i = 0;
        while i < args.len() {
            let name = &args[i];
            let qualified = if let Some(stripped) = name.strip_prefix("::") {
                stripped.to_owned()
            } else if let Some(ns) = &ns {
                format!("{ns}::{name}")
            } else {
                name.clone()
            };
            if self.current_frame != 0 {
                let local_name = qualified.rsplit("::").next().unwrap_or(&qualified).to_owned();
                self.frames[self.current_frame].vars.insert(
                    local_name,
                    VarSlot::Link { frame_idx: 0, name: qualified.clone() },
                );
            }
            if let Some(value) = args.get(i + 1) {
                self.set_var(&format!("::{qualified}"), value.clone()).map_err(TclControl::Error)?;
            }
            i += 2;
        }
        Ok(String::new())
    }

    fn cmd_global(&mut self, args: &[String]) -> TclResult<String> {
        if self.current_frame == 0 {
            return Ok(String::new());
        }
        for raw in args {
            let clean = raw.strip_prefix("::").unwrap_or(raw);
            let local_name = clean.rsplit("::").next().unwrap_or(clean).to_string();
            self.frames[self.current_frame].vars.insert(
                local_name,
                VarSlot::Link {
                    frame_idx: 0,
                    name: clean.to_string(),
                },
            );
        }
        Ok(String::new())
    }

    fn cmd_upvar(&mut self, args: &[String]) -> TclResult<String> {
        if args.len() < 2 {
            return Err(TclControl::Error("wrong # args to upvar".to_string()));
        }
        let (target_frame, rest) = if args.len() % 2 == 1 {
            let lvl = self.resolve_level(&args[0])?;
            (lvl, &args[1..])
        } else {
            let caller = if self.current_frame == 0 {
                0
            } else {
                self.frames[self.current_frame].caller_frame
            };
            (caller, args)
        };

        for pair in rest.as_chunks::<2>().0 {
            let other = &pair[0];
            let my_var = &pair[1];
            let (tf, tname) = self.resolve_target(target_frame, other.clone());
            if tf != self.current_frame || tname != *my_var {
                self.frames[self.current_frame].vars.insert(
                    my_var.clone(),
                    VarSlot::Link {
                        frame_idx: tf,
                        name: tname,
                    },
                );
            }
        }
        Ok(String::new())
    }

    fn resolve_level(&self, spec: &str) -> TclResult<usize> {
        if let Some(abs) = spec.strip_prefix('#') {
            let idx: usize = abs
                .parse()
                .map_err(|_| TclControl::Error(format!("bad level \"{spec}\"")))?;
            if idx == 0 {
                return Ok(0);
            }
            let mut chain = Vec::new();
            let mut cur = self.current_frame;
            while cur > 0 {
                chain.push(cur);
                cur = self.frames[cur].caller_frame;
            }
            chain.push(0);
            chain.reverse();
            chain
                .get(idx)
                .copied()
                .ok_or_else(|| TclControl::Error(format!("bad level \"{spec}\"")))
        } else {
            let rel: usize = spec
                .parse()
                .map_err(|_| TclControl::Error(format!("bad level \"{spec}\"")))?;
            let mut cur = self.current_frame;
            for _ in 0..rel {
                if cur == 0 {
                    return Err(TclControl::Error(format!("bad level \"{spec}\"")));
                }
                cur = self.frames[cur].caller_frame;
            }
            Ok(cur)
        }
    }

    fn cmd_proc(&mut self, args: &[String]) -> TclResult<String> {
        if args.len() != 3 {
            return Err(TclControl::Error(
                "wrong # args: should be \"proc name args body\"".to_string(),
            ));
        }
        let name = args[0].strip_prefix("::").unwrap_or(&args[0]).to_string();
        let raw_params = parse_list(&args[1]).map_err(TclControl::Error)?;
        let mut params = Vec::new();
        let mut has_varargs = false;
        for (i, p) in raw_params.iter().enumerate() {
            if i + 1 == raw_params.len() && p == "args" {
                has_varargs = true;
                break;
            }
            let parts = parse_list(p).map_err(TclControl::Error)?;
            match parts.len() {
                1 => params.push((parts[0].clone(), None)),
                2 => params.push((parts[0].clone(), Some(parts[1].clone()))),
                _ => {
                    return Err(TclControl::Error(format!(
                        "argument with too many fields: \"{p}\""
                    )));
                }
            }
        }
        self.builtins.remove(&name);
        if let Some(host_rc) = self.host.clone() {
            crate::harness::delete_host_cmd_if_exists(&host_rc, self, &name);
        }
        self.procs.insert(
            name,
            TclProc {
                params,
                has_varargs,
                body: args[2].clone(),
            },
        );
        Ok(String::new())
    }

    fn cmd_rename(&mut self, args: &[String]) -> TclResult<String> {
        if args.len() != 2 {
            return Err(TclControl::Error("wrong # args to rename".to_string()));
        }
        let old = args[0].strip_prefix("::").unwrap_or(&args[0]);
        let new = args[1].strip_prefix("::").unwrap_or(&args[1]);

        let in_procs = self.procs.contains_key(old);
        let in_host = self
            .host
            .as_ref()
            .is_some_and(|h| crate::harness::has_host_cmd(h, old));
        let in_builtins = self.builtins.contains_key(old);

        if !in_procs && !in_host && !in_builtins {
            return Err(TclControl::Error(format!(
                "can't rename \"{}\": command doesn't exist",
                args[0]
            )));
        }

        if !new.is_empty() {
            let new_exists = self.procs.contains_key(new)
                || self.builtins.contains_key(new)
                || self
                    .host
                    .as_ref()
                    .is_some_and(|h| crate::harness::has_host_cmd(h, new));
            if new_exists {
                return Err(TclControl::Error(format!(
                    "can't rename to \"{}\": command already exists",
                    args[1]
                )));
            }
        }

        if in_procs {
            if let Some(p) = self.procs.remove(old)
                && !new.is_empty()
            {
                self.procs.insert(new.to_string(), p);
            }
        } else if in_host {
            if let Some(host_rc) = self.host.clone() {
                crate::harness::rename_or_delete_host_cmd(&host_rc, self, old, new)?;
            }
        } else if let Some(target) = self.builtins.remove(old)
            && !new.is_empty()
        {
            self.builtins.insert(new.to_string(), target);
        }

        Ok(String::new())
    }

    fn cmd_if(&mut self, args: &[String]) -> TclResult<String> {
        let mut i = 0;
        while i < args.len() {
            let cond_str = &args[i];
            i += 1;
            if i < args.len() && args[i] == "then" {
                i += 1;
            }
            if i >= args.len() {
                return Err(TclControl::Error(
                    "wrong # args: no script following if condition".to_string(),
                ));
            }
            let body = &args[i];
            i += 1;

            let cond_val = eval_expr(self, cond_str)?;
            if cond_val.as_bool().map_err(TclControl::Error)? {
                return self.eval(body);
            }

            if i < args.len() {
                if args[i] == "elseif" {
                    i += 1;
                    continue;
                } else if args[i] == "else" {
                    i += 1;
                    if i < args.len() {
                        return self.eval(&args[i]);
                    }
                } else if i + 1 == args.len() {
                    // Implicit else block: `if {cond} {thenBody} {elseBody}`
                    return self.eval(&args[i]);
                }
            }
        }
        Ok(String::new())
    }

    fn cmd_for(&mut self, args: &[String]) -> TclResult<String> {
        if args.len() != 4 {
            return Err(TclControl::Error(
                "wrong # args: should be \"for start test next command\"".to_string(),
            ));
        }
        self.eval(&args[0])?;
        loop {
            let cond = eval_expr(self, &args[1])?
                .as_bool()
                .map_err(TclControl::Error)?;
            if !cond {
                break;
            }
            self.discard_next_eval = true;
            match self.eval(&args[3]) {
                Ok(_) => {}
                Err(TclControl::Continue) => {}
                Err(TclControl::Break) => break,
                Err(other) => return Err(other),
            }
            self.eval(&args[2])?;
        }
        Ok(String::new())
    }

    fn cmd_foreach(&mut self, args: &[String], elem_reps: &[Rep]) -> TclResult<String> {
        if args.len() < 3 || args.len().is_multiple_of(2) {
            return Err(TclControl::Error(
                "wrong # args: should be \"foreach varList list ?varList list ...? command\""
                    .to_string(),
            ));
        }
        let body = args.last().unwrap();
        let pairs_slice = &args[..args.len() - 1];
        let mut specs: Vec<(Vec<String>, Vec<String>, Rep)> = Vec::new();
        let mut max_iters = 0usize;

        for (pair_idx, pair) in pairs_slice.as_chunks::<2>().0.iter().enumerate() {
            let vars = parse_list(&pair[0]).map_err(TclControl::Error)?;
            if vars.is_empty() {
                return Err(TclControl::Error("foreach varlist is empty".to_string()));
            }
            let vals = parse_list(&pair[1]).map_err(TclControl::Error)?;
            let iters = vals.len().div_ceil(vars.len());
            if iters > max_iters {
                max_iters = iters;
            }
            specs.push((vars, vals, elem_reps.get(pair_idx * 2 + 1).copied().unwrap_or_default()));
        }

        let types: Vec<Option<Vec<Rep>>> = pairs_slice
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| self.list_types.iter().rev().find(|(t, _)| *t == pair[1]).map(|(_, v)| v.clone()))
            .collect();
        for iter_idx in 0..max_iters {
            for (spec_idx, (vars, vals, elem)) in specs.iter().enumerate() {
                let base = iter_idx * vars.len();
                for (vi, vname) in vars.iter().enumerate() {
                    let val = vals.get(base + vi).cloned().unwrap_or_default();
                    let rep = if *elem == Rep::Infer {
                        types[spec_idx].as_ref().and_then(|t| t.get(base + vi)).copied().unwrap_or(Rep::Infer)
                    } else {
                        *elem
                    };
                    let (bytearray, rep) = if rep == Rep::PureByteArray {
                        (true, Rep::Infer)
                    } else {
                        (false, rep)
                    };
                    self.set_scalar(vname, TclScalar { text: val, bytearray, canonical_list: false, rep })
                        .map_err(TclControl::Error)?;
                }
            }
            if !body.trim().is_empty() {
                self.discard_next_eval = true;
                match self.eval(body) {
                    Ok(_) => {}
                    Err(TclControl::Continue) => {}
                    Err(TclControl::Break) => break,
                    Err(other) => return Err(other),
                }
            }
        }
        Ok(String::new())
    }

    fn cmd_lmap(&mut self, args: &[String], elem_reps: &[Rep]) -> TclResult<String> {
        if args.len() < 3 || args.len().is_multiple_of(2) {
            return Err(TclControl::Error(
                "wrong # args: should be \"lmap varList list ?varList list ...? command\""
                    .to_string(),
            ));
        }
        let body = args.last().unwrap();
        let pairs_slice = &args[..args.len() - 1];
        let mut specs: Vec<(Vec<String>, Vec<String>, Rep)> = Vec::new();
        let mut max_iters = 0usize;

        for (pair_idx, pair) in pairs_slice.as_chunks::<2>().0.iter().enumerate() {
            let vars = parse_list(&pair[0]).map_err(TclControl::Error)?;
            if vars.is_empty() {
                return Err(TclControl::Error("lmap varlist is empty".to_string()));
            }
            let vals = parse_list(&pair[1]).map_err(TclControl::Error)?;
            let iters = vals.len().div_ceil(vars.len());
            if iters > max_iters {
                max_iters = iters;
            }
            specs.push((vars, vals, elem_reps.get(pair_idx * 2 + 1).copied().unwrap_or_default()));
        }

        let types: Vec<Option<Vec<Rep>>> = pairs_slice
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| self.list_types.iter().rev().find(|(t, _)| *t == pair[1]).map(|(_, v)| v.clone()))
            .collect();
        let mut results: Vec<String> = Vec::with_capacity(max_iters);
        for iter_idx in 0..max_iters {
            for (spec_idx, (vars, vals, elem)) in specs.iter().enumerate() {
                let base = iter_idx * vars.len();
                for (vi, vname) in vars.iter().enumerate() {
                    let val = vals.get(base + vi).cloned().unwrap_or_default();
                    let rep = if *elem == Rep::Infer {
                        types[spec_idx].as_ref().and_then(|t| t.get(base + vi)).copied().unwrap_or(Rep::Infer)
                    } else {
                        *elem
                    };
                    let (bytearray, rep) = if rep == Rep::PureByteArray {
                        (true, Rep::Infer)
                    } else {
                        (false, rep)
                    };
                    self.set_scalar(vname, TclScalar { text: val, bytearray, canonical_list: false, rep })
                        .map_err(TclControl::Error)?;
                }
            }
            match self.eval(body) {
                Ok(val) => results.push(val),
                Err(TclControl::Continue) => {}
                Err(TclControl::Break) => break,
                Err(other) => return Err(other),
            }
        }
        Ok(format_list(&results))
    }

    fn cmd_while(&mut self, args: &[String]) -> TclResult<String> {
        if args.len() != 2 {
            return Err(TclControl::Error(
                "wrong # args: should be \"while test command\"".to_string(),
            ));
        }
        loop {
            let cond = eval_expr(self, &args[0])?
                .as_bool()
                .map_err(TclControl::Error)?;
            if !cond {
                break;
            }
            self.discard_next_eval = true;
            match self.eval(&args[1]) {
                Ok(_) => {}
                Err(TclControl::Continue) => {}
                Err(TclControl::Break) => break,
                Err(other) => return Err(other),
            }
        }
        Ok(String::new())
    }

    fn cmd_switch(&mut self, args: &[String]) -> TclResult<String> {
        #[derive(Clone, Copy)]
        enum Mode {
            Exact,
            Glob,
            Regexp,
        }
        let mut mode = Mode::Exact;
        let mut nocase = false;
        let mut idx = 0;
        while idx < args.len() && args[idx].starts_with('-') {
            match args[idx].as_str() {
                "-exact" => mode = Mode::Exact,
                "-glob" => mode = Mode::Glob,
                "-regexp" => mode = Mode::Regexp,
                "-nocase" => nocase = true,
                "--" => {
                    idx += 1;
                    break;
                }
                _ => break,
            }
            idx += 1;
        }
        if idx >= args.len() {
            return Err(TclControl::Error("wrong # args to switch".to_string()));
        }
        let target = &args[idx];
        let rest = &args[idx + 1..];
        let branches: Vec<String> = if rest.len() == 1 {
            parse_list(&rest[0]).map_err(TclControl::Error)?
        } else {
            rest.to_vec()
        };
        if !branches.len().is_multiple_of(2) {
            return Err(TclControl::Error(
                "extra switch pattern with no body".to_string(),
            ));
        }

        let mut matched = false;
        let num_pairs = branches.len() / 2;
        for (pi, pair) in branches.as_chunks::<2>().0.iter().enumerate() {
            let pat = &pair[0];
            let body = &pair[1];
            if !matched {
                matched = if pi + 1 == num_pairs && pat == "default" {
                    true
                } else {
                    match mode {
                        Mode::Exact => {
                            if nocase {
                                target.eq_ignore_ascii_case(pat)
                            } else {
                                target == pat
                            }
                        }
                        Mode::Glob => glob_match(pat, target, nocase),
                        Mode::Regexp => Regex::compile(pat, nocase)
                            .map_err(TclControl::Error)?
                            .is_match(target),
                    }
                };
            }
            if matched && body != "-" {
                return self.eval(body);
            }
        }
        Ok(String::new())
    }

    fn cmd_return(&mut self, args: &[String], bytearrays: &[bool], word_reps: &[Rep]) -> TclResult<String> {
        let mut code = 0i32;
        let mut i = 0;
        while i + 1 < args.len() && args[i].starts_with('-') {
            match args[i].as_str() {
                "-code" => {
                    code = match args[i + 1].as_str() {
                        "ok" => 0,
                        "error" => 1,
                        "return" => 2,
                        "break" => 3,
                        "continue" => 4,
                        n => n.parse::<i32>().unwrap_or(0),
                    };
                    i += 2;
                }
                "-level" | "-errorinfo" | "-errorcode" => {
                    i += 2;
                }
                _ => break,
            }
        }
        let value = args.get(i).cloned().unwrap_or_default();
        let return_rep = word_reps.get(i + 1).copied().unwrap_or(Rep::Str);
        self.last_result_is_bytearray = bytearrays.get(i).copied().unwrap_or(false);
        self.last_result_rep = return_rep;
        Err(TclControl::Return { code, value })
    }

    fn cmd_catch(&mut self, args: &[String]) -> TclResult<String> {
        if args.is_empty() || args.len() > 3 {
            return Err(TclControl::Error(
                "wrong # args: should be \"catch script ?resultVarName? ?optionVarName?\""
                    .to_string(),
            ));
        }
        self.frames[0]
            .vars
            .insert("errorCode".to_string(), VarSlot::Scalar("NONE".to_string().into()));
        let (code, val) = match self.eval(&args[0]) {
            Ok(v) => (0, v),
            Err(TclControl::FinishTest) => return Err(TclControl::FinishTest),
            Err(TclControl::Error(msg)) => (1, msg),
            Err(TclControl::Return { code, value }) => (if code == 0 { 2 } else { code }, value),
            Err(TclControl::Break) => (3, String::new()),
            Err(TclControl::Continue) => (4, String::new()),
        };
        if let Some(var_name) = args.get(1)
            && !var_name.is_empty()
        {
            let bytearray = matches!(code, 0 | 2) && self.last_result_is_bytearray;
            self.set_scalar(
                var_name,
                TclScalar {
                    text: val.clone(),
                    bytearray,
                    canonical_list: false,
                    rep: Rep::Infer,
                },
            )
            .map_err(TclControl::Error)?;
        }
        if let Some(opt_name) = args.get(2)
            && !opt_name.is_empty()
        {
            let mut pairs = vec![
                "-code".to_string(),
                code.to_string(),
                "-level".to_string(),
                "0".to_string(),
            ];
            if code == 1 {
                let err_code = match self.frames[0].vars.get("errorCode") {
                    Some(VarSlot::Scalar(s)) => s.text.clone(),
                    _ => "NONE".to_string(),
                };
                pairs.push("-errorcode".to_string());
                pairs.push(err_code);
                pairs.push("-errorinfo".to_string());
                pairs.push(val);
                pairs.push("-errorline".to_string());
                pairs.push("1".to_string());
            }
            let opts = format_list(&pairs);
            self.set_scalar(
                opt_name,
                TclScalar {
                    text: opts,
                    bytearray: false,
                    canonical_list: true,
                    rep: Rep::List,
                },
            )
            .map_err(TclControl::Error)?;
        }
        self.last_result_is_bytearray = false;
        Ok(code.to_string())
    }

    fn cmd_uplevel(&mut self, args: &[String]) -> TclResult<String> {
        if args.is_empty() {
            return Err(TclControl::Error("wrong # args to uplevel".to_string()));
        }
        let (target_frame, script_parts) = if args.len() > 1
            && (args[0].starts_with('#') || args[0].bytes().all(|b| b.is_ascii_digit()))
        {
            (self.resolve_level(&args[0])?, &args[1..])
        } else {
            let caller = if self.current_frame == 0 {
                0
            } else {
                self.frames[self.current_frame].caller_frame
            };
            (caller, args)
        };
        let script = if script_parts.len() == 1 {
            script_parts[0].clone()
        } else {
            script_parts.join(" ")
        };
        let prev = self.current_frame;
        self.current_frame = target_frame;
        let res = self.eval(&script);
        self.current_frame = prev;
        res
    }

    fn cmd_subst(&mut self, args: &[String]) -> TclResult<String> {
        let mut do_bs = true;
        let mut do_vars = true;
        let mut do_cmds = true;
        let mut i = 0;
        while i + 1 < args.len() && args[i].starts_with('-') {
            let opt = args[i].as_str();
            if opt.len() >= 4 && "-nobackslashes".starts_with(opt) {
                do_bs = false;
            } else if opt.len() >= 4 && "-novariables".starts_with(opt) {
                do_vars = false;
            } else if opt.len() >= 4 && "-nocommands".starts_with(opt) {
                do_cmds = false;
            } else {
                break;
            }
            i += 1;
        }
        let s = args.get(i).map_or("", String::as_str);
        self.subst_string(s, do_bs, do_vars, do_cmds)
    }

    fn cmd_split(&mut self, args: &[String]) -> TclResult<String> {
        if args.is_empty() || args.len() > 2 {
            return Err(TclControl::Error("wrong # args to split".to_string()));
        }
        let s = &args[0];
        if s.is_empty() {
            return Ok(String::new());
        }
        if args.len() == 2 && args[1].is_empty() {
            let chars: Vec<String> = s.chars().map(|c| c.to_string()).collect();
            return Ok(format_list(&chars));
        }
        let sep_chars: Vec<char> = if args.len() == 2 {
            args[1].chars().collect()
        } else {
            vec![' ', '\t', '\n', '\r']
        };
        let parts: Vec<&str> = s.split(|c: char| sep_chars.contains(&c)).collect();
        Ok(format_list(&parts))
    }

    fn cmd_join(&mut self, args: &[String]) -> TclResult<String> {
        if args.is_empty() || args.len() > 2 {
            return Err(TclControl::Error("wrong # args to join".to_string()));
        }
        let items = parse_list(&args[0]).map_err(TclControl::Error)?;
        let sep = args.get(1).map_or(" ", String::as_str);
        Ok(items.join(sep))
    }

    fn cmd_lindex(&mut self, args: &[String]) -> TclResult<String> {
        if args.is_empty() {
            return Err(TclControl::Error("wrong # args to lindex".to_string()));
        }
        let mut cur = args[0].clone();
        let indices: Vec<String> = if args.len() == 2 {
            parse_list(&args[1]).unwrap_or_else(|_| vec![args[1].clone()])
        } else {
            args[1..].to_vec()
        };
        for idx_str in indices {
            // (only the indexed element is built; an end-relative index needs the length first)
            let len = match parse_tcl_int(idx_str.trim()) {
                Some(_) => 0,
                None => crate::list::list_len(&cur).map_err(TclControl::Error)?,
            };
            let idx = parse_tcl_index(&idx_str, len).map_err(TclControl::Error)?;
            let target = if idx < 0 { usize::MAX } else { idx as usize };
            let (count, mut picked) =
                crate::list::scan_list(&cur, |i| i == target).map_err(TclControl::Error)?;
            if idx < 0 || target >= count {
                return Ok(String::new());
            }
            cur = picked.pop().unwrap_or_default();
        }
        Ok(cur)
    }

    fn cmd_lrange(&mut self, args: &[String]) -> TclResult<String> {
        if args.len() != 3 {
            return Err(TclControl::Error("wrong # args to lrange".to_string()));
        }
        let items = parse_list(&args[0]).map_err(TclControl::Error)?;
        if items.is_empty() {
            return Ok(String::new());
        }
        let first = parse_tcl_index(&args[1], items.len())
            .map_err(TclControl::Error)?
            .max(0) as usize;
        let last_i = parse_tcl_index(&args[2], items.len()).map_err(TclControl::Error)?;
        if last_i < 0 || first >= items.len() || (last_i as usize) < first {
            return Ok(String::new());
        }
        let last = (last_i as usize).min(items.len() - 1);
        Ok(format_list(&items[first..=last]))
    }

    fn cmd_linsert(&mut self, args: &[String]) -> TclResult<String> {
        if args.len() < 2 {
            return Err(TclControl::Error("wrong # args to linsert".to_string()));
        }
        let mut items = parse_list(&args[0]).map_err(TclControl::Error)?;
        let idx = parse_tcl_index(&args[1], items.len() + 1)
            .map_err(TclControl::Error)?
            .clamp(0, items.len() as i64) as usize;
        for (off, elem) in args[2..].iter().enumerate() {
            items.insert(idx + off, elem.clone());
        }
        Ok(format_list(&items))
    }

    fn cmd_lreplace(&mut self, args: &[String]) -> TclResult<String> {
        if args.len() < 3 {
            return Err(TclControl::Error("wrong # args to lreplace".to_string()));
        }
        let mut items = parse_list(&args[0]).map_err(TclControl::Error)?;
        let first = parse_tcl_index(&args[1], items.len())
            .map_err(TclControl::Error)?
            .clamp(0, items.len() as i64) as usize;
        let last = parse_tcl_index(&args[2], items.len()).map_err(TclControl::Error)?;
        let end = if last < first as i64 {
            first
        } else {
            ((last as usize) + 1).min(items.len())
        };
        items.splice(first..end, args[3..].iter().cloned());
        Ok(format_list(&items))
    }

    fn cmd_lset(&mut self, args: &[String]) -> TclResult<String> {
        if args.len() < 3 {
            return Err(TclControl::Error("wrong # args to lset".to_string()));
        }
        let cur = self.get_var(&args[0]).map_err(TclControl::Error)?;
        let mut items = parse_list(&cur).map_err(TclControl::Error)?;
        let idx = parse_tcl_index(&args[1], items.len()).map_err(TclControl::Error)?;
        if idx < 0 || (idx as usize) >= items.len() {
            return Err(TclControl::Error("list index out of range".to_string()));
        }
        items[idx as usize] = args.last().unwrap().clone();
        let formatted = format_list(&items);
        self.set_var(&args[0], formatted).map_err(TclControl::Error)
    }

    fn cmd_lsearch(&mut self, args: &[String]) -> TclResult<String> {
        #[derive(Clone, Copy)]
        enum Mode {
            Glob,
            Exact,
            Regexp,
        }
        let mut mode = Mode::Glob;
        let mut nocase = false;
        let mut inline = false;
        let mut all = false;
        let mut invert = false;
        let mut i = 0;
        while i + 2 < args.len() && args[i].starts_with('-') {
            match args[i].as_str() {
                "-exact" => mode = Mode::Exact,
                "-glob" => mode = Mode::Glob,
                "-regexp" => mode = Mode::Regexp,
                "-nocase" => nocase = true,
                "-inline" => inline = true,
                "-all" => all = true,
                "-not" => invert = true,
                "-integer" | "-ascii" | "-dictionary" => {}
                "--" => {
                    i += 1;
                    break;
                }
                _ => break,
            }
            i += 1;
        }
        if i + 2 > args.len() {
            return Err(TclControl::Error("wrong # args to lsearch".to_string()));
        }
        let items = parse_list(&args[i]).map_err(TclControl::Error)?;
        let pat = &args[i + 1];
        let compiled_re = if matches!(mode, Mode::Regexp) {
            Some(Regex::compile(pat, nocase).map_err(TclControl::Error)?)
        } else {
            None
        };

        let mut results = Vec::new();
        for (idx, item) in items.iter().enumerate() {
            let mut hit = match mode {
                Mode::Exact => {
                    if nocase {
                        item.eq_ignore_ascii_case(pat)
                    } else {
                        item == pat
                    }
                }
                Mode::Glob => glob_match(pat, item, nocase),
                Mode::Regexp => compiled_re.as_ref().unwrap().is_match(item),
            };
            if invert {
                hit = !hit;
            }
            if hit {
                if inline {
                    results.push(item.clone());
                } else {
                    results.push(idx.to_string());
                }
                if !all {
                    break;
                }
            }
        }
        if all {
            Ok(format_list(&results))
        } else if let Some(first) = results.into_iter().next() {
            Ok(first)
        } else if inline {
            Ok(String::new())
        } else {
            Ok("-1".to_string())
        }
    }

    fn cmd_lsort(&mut self, args: &[String]) -> TclResult<String> {
        #[derive(Clone, Copy)]
        enum SortKind {
            Ascii,
            Integer,
            Real,
        }
        let mut kind = SortKind::Ascii;
        let mut decreasing = false;
        let mut unique = false;
        let mut nocase = false;
        let mut index_opt: Option<String> = None;
        let mut command_opt: Option<String> = None;
        let mut i = 0;
        while i + 1 < args.len() && args[i].starts_with('-') {
            // Tcl accepts any unambiguous prefix of the lsort options
            // (tclCmdIL.c Tcl_LsortObjCmd uses Tcl_GetIndexFromObj).
            const OPTS: [&str; 12] = [
                "-ascii", "-command", "-decreasing", "-dictionary", "-increasing", "-index",
                "-indices", "-integer", "-nocase", "-real", "-stride", "-unique",
            ];
            let arg = args[i].as_str();
            let full = if OPTS.contains(&arg) {
                arg
            } else {
                let m: Vec<&str> = OPTS
                    .iter()
                    .copied()
                    .filter(|o| arg.len() >= 2 && o.starts_with(arg))
                    .collect();
                if m.len() == 1 { m[0] } else { arg }
            };
            match full {
                "-integer" => kind = SortKind::Integer,
                "-real" => kind = SortKind::Real,
                "-ascii" | "-dictionary" => kind = SortKind::Ascii,
                "-decreasing" => decreasing = true,
                "-increasing" => decreasing = false,
                "-unique" => unique = true,
                "-nocase" => nocase = true,
                "-index" if i + 2 < args.len() => {
                    index_opt = Some(args[i + 1].clone());
                    i += 1;
                }
                "-command" if i + 2 < args.len() => {
                    command_opt = Some(args[i + 1].clone());
                    i += 1;
                }
                "--" => {
                    i += 1;
                    break;
                }
                _ => {}
            }
            i += 1;
        }
        let list_str = args
            .get(i)
            .or_else(|| args.last())
            .map_or("", String::as_str);
        let mut items = parse_list(list_str).map_err(TclControl::Error)?;

        let extract_key = |elem: &str| -> String {
            if let Some(ref idx_s) = index_opt
                && let Ok(sub) = parse_list(elem)
                && let Ok(k) = parse_tcl_index(idx_s, sub.len())
                && k >= 0
                && (k as usize) < sub.len()
            {
                return sub[k as usize].clone();
            }
            elem.to_string()
        };

        if let Some(ref cmd_prefix) = command_opt {
            // Stable merge/insertion sort via custom TCL comparison command
            for idx in 1..items.len() {
                let mut pos = idx;
                while pos > 0 {
                    let ka = extract_key(&items[pos - 1]);
                    let kb = extract_key(&items[pos]);
                    let script = format!(
                        "{cmd_prefix} {} {}",
                        format_list(std::slice::from_ref(&ka)),
                        format_list(std::slice::from_ref(&kb))
                    );
                    let res = self.eval(&script)?;
                    let cmp_n = parse_tcl_int(res.trim()).unwrap_or(0);
                    let ord = cmp_n.cmp(&0);
                    let eff = if decreasing { ord.reverse() } else { ord };
                    if eff == std::cmp::Ordering::Greater {
                        items.swap(pos - 1, pos);
                        pos -= 1;
                    } else {
                        break;
                    }
                }
            }
        } else {
            items.sort_by(|a, b| {
                let ka = extract_key(a);
                let kb = extract_key(b);
                let ord = match kind {
                    SortKind::Integer => {
                        let ia = parse_tcl_int(ka.trim()).unwrap_or(0);
                        let ib = parse_tcl_int(kb.trim()).unwrap_or(0);
                        ia.cmp(&ib)
                    }
                    SortKind::Real => {
                        let fa = parse_tcl_float(ka.trim()).unwrap_or(0.0);
                        let fb = parse_tcl_float(kb.trim()).unwrap_or(0.0);
                        fa.partial_cmp(&fb).unwrap_or(std::cmp::Ordering::Equal)
                    }
                    SortKind::Ascii => {
                        if nocase {
                            ka.to_ascii_lowercase().cmp(&kb.to_ascii_lowercase())
                        } else {
                            ka.cmp(&kb)
                        }
                    }
                };
                if decreasing { ord.reverse() } else { ord }
            });
        }

        if unique {
            items.dedup_by(|a, b| {
                if nocase {
                    a.eq_ignore_ascii_case(b)
                } else {
                    a == b
                }
            });
        }
        Ok(format_list(&items))
    }

    fn cmd_string(&mut self, args: &[String]) -> TclResult<String> {
        if args.is_empty() {
            return Err(TclControl::Error("wrong # args to string".to_string()));
        }
        let sub = args[0].as_str();
        let rest = &args[1..];
        match sub {
            "length" => Ok(rest.first().map_or(0, |s| s.chars().count()).to_string()),
            "bytelength" => Ok(rest.first().map_or(0, String::len).to_string()),
            "cat" => Ok(rest.concat()),
            "tolower" => Ok(rest.first().map_or(String::new(), |s| s.to_lowercase())),
            "toupper" => Ok(rest.first().map_or(String::new(), |s| s.to_uppercase())),
            "trim" | "trimleft" | "trimright" => {
                let s = rest.first().map_or("", String::as_str);
                let chars_opt = rest.get(1).map(|c| c.chars().collect::<Vec<char>>());
                let pred = |ch: char| {
                    if let Some(ref set) = chars_opt {
                        set.contains(&ch)
                    } else {
                        ch.is_whitespace()
                    }
                };
                let out = match sub {
                    "trim" => s.trim_matches(pred),
                    "trimleft" => s.trim_start_matches(pred),
                    _ => s.trim_end_matches(pred),
                };
                Ok(out.to_string())
            }
            "index" => {
                if rest.len() != 2 {
                    return Err(TclControl::Error(
                        "wrong # args to string index".to_string(),
                    ));
                }
                let chars: Vec<char> = rest[0].chars().collect();
                let idx = parse_tcl_index(&rest[1], chars.len()).map_err(TclControl::Error)?;
                if idx < 0 || (idx as usize) >= chars.len() {
                    Ok(String::new())
                } else {
                    Ok(chars[idx as usize].to_string())
                }
            }
            "range" => {
                if rest.len() != 3 {
                    return Err(TclControl::Error(
                        "wrong # args to string range".to_string(),
                    ));
                }
                let chars: Vec<char> = rest[0].chars().collect();
                if chars.is_empty() {
                    return Ok(String::new());
                }
                let first = parse_tcl_index(&rest[1], chars.len())
                    .map_err(TclControl::Error)?
                    .max(0) as usize;
                let last_i = parse_tcl_index(&rest[2], chars.len()).map_err(TclControl::Error)?;
                if last_i < 0 || first >= chars.len() || (last_i as usize) < first {
                    return Ok(String::new());
                }
                let last = (last_i as usize).min(chars.len() - 1);
                Ok(chars[first..=last].iter().collect())
            }
            "replace" => {
                if rest.len() < 3 {
                    return Err(TclControl::Error(
                        "wrong # args to string replace".to_string(),
                    ));
                }
                let mut chars: Vec<char> = rest[0].chars().collect();
                if chars.is_empty() {
                    return Ok(String::new());
                }
                let first = parse_tcl_index(&rest[1], chars.len())
                    .map_err(TclControl::Error)?
                    .max(0) as usize;
                let last_i = parse_tcl_index(&rest[2], chars.len()).map_err(TclControl::Error)?;
                if last_i < (first as i64) || first >= chars.len() {
                    return Ok(rest[0].clone());
                }
                let end = ((last_i as usize) + 1).min(chars.len());
                let rep: Vec<char> = rest.get(3).map_or("", String::as_str).chars().collect();
                chars.splice(first..end, rep);
                Ok(chars.into_iter().collect())
            }
            "repeat" => {
                if rest.len() != 2 {
                    return Err(TclControl::Error(
                        "wrong # args to string repeat".to_string(),
                    ));
                }
                let n = parse_tcl_int(rest[1].trim()).unwrap_or(0).max(0) as usize;
                Ok(rest[0].repeat(n))
            }
            "reverse" => Ok(rest
                .first()
                .map_or(String::new(), |s| s.chars().rev().collect())),
            "map" => {
                let (nocase, map_str, target) = if rest.len() == 3 && rest[0] == "-nocase" {
                    (true, &rest[1], &rest[2])
                } else if rest.len() == 2 {
                    (false, &rest[0], &rest[1])
                } else {
                    return Err(TclControl::Error("wrong # args to string map".to_string()));
                };
                let pairs = parse_list(map_str).map_err(TclControl::Error)?;
                if pairs.len() % 2 != 0 {
                    return Err(TclControl::Error("char map list unbalanced".to_string()));
                }
                let mut out = String::with_capacity(target.len());
                let mut pos = 0usize;
                while pos < target.len() {
                    let rem = &target[pos..];
                    let mut matched = false;
                    for kv in pairs.as_chunks::<2>().0 {
                        let k = &kv[0];
                        let v = &kv[1];
                        if k.is_empty() {
                            continue;
                        }
                        let hit = if nocase {
                            rem.len() >= k.len()
                                && rem.is_char_boundary(k.len())
                                && rem[..k.len()].eq_ignore_ascii_case(k)
                        } else {
                            rem.starts_with(k.as_str())
                        };
                        if hit {
                            out.push_str(v);
                            pos += k.len();
                            matched = true;
                            break;
                        }
                    }
                    if !matched {
                        let ch = rem.chars().next().unwrap();
                        out.push(ch);
                        pos += ch.len_utf8();
                    }
                }
                Ok(out)
            }
            "match" => {
                let (nocase, pat, txt) = if rest.len() == 3 && rest[0] == "-nocase" {
                    (true, &rest[1], &rest[2])
                } else if rest.len() == 2 {
                    (false, &rest[0], &rest[1])
                } else {
                    return Err(TclControl::Error(
                        "wrong # args to string match".to_string(),
                    ));
                };
                Ok(if glob_match(pat, txt, nocase) {
                    "1".to_string()
                } else {
                    "0".to_string()
                })
            }
            "compare" | "equal" => {
                let mut nocase = false;
                let mut len_limit: Option<usize> = None;
                let mut i = 0;
                while i + 2 < rest.len() && rest[i].starts_with('-') {
                    match rest[i].as_str() {
                        "-nocase" => nocase = true,
                        "-length" if i + 3 <= rest.len() => {
                            len_limit =
                                Some(parse_tcl_int(&rest[i + 1]).unwrap_or(0).max(0) as usize);
                            i += 1;
                        }
                        _ => break,
                    }
                    i += 1;
                }
                if i + 2 != rest.len() {
                    return Err(TclControl::Error(format!("wrong # args to string {sub}")));
                }
                let mut a: String = rest[i].clone();
                let mut b: String = rest[i + 1].clone();
                if let Some(lim) = len_limit {
                    a = a.chars().take(lim).collect();
                    b = b.chars().take(lim).collect();
                }
                if nocase {
                    a = a.to_lowercase();
                    b = b.to_lowercase();
                }
                if sub == "equal" {
                    Ok(if a == b { "1" } else { "0" }.to_string())
                } else {
                    let c = match a.cmp(&b) {
                        std::cmp::Ordering::Less => "-1",
                        std::cmp::Ordering::Equal => "0",
                        std::cmp::Ordering::Greater => "1",
                    };
                    Ok(c.to_string())
                }
            }
            "first" | "last" => {
                if rest.len() < 2 {
                    return Err(TclControl::Error(format!("wrong # args to string {sub}")));
                }
                let needle = &rest[0];
                let hay_chars: Vec<char> = rest[1].chars().collect();
                let needle_chars: Vec<char> = needle.chars().collect();
                if needle_chars.is_empty() || needle_chars.len() > hay_chars.len() {
                    return Ok("-1".to_string());
                }
                if sub == "first" {
                    let start = if let Some(st) = rest.get(2) {
                        parse_tcl_index(st, hay_chars.len()).unwrap_or(0).max(0) as usize
                    } else {
                        0
                    };
                    for i in start..=(hay_chars.len() - needle_chars.len()) {
                        if hay_chars[i..i + needle_chars.len()] == needle_chars[..] {
                            return Ok(i.to_string());
                        }
                    }
                    Ok("-1".to_string())
                } else {
                    let max_i = hay_chars.len() - needle_chars.len();
                    for i in (0..=max_i).rev() {
                        if hay_chars[i..i + needle_chars.len()] == needle_chars[..] {
                            return Ok(i.to_string());
                        }
                    }
                    Ok("-1".to_string())
                }
            }
            "is" => {
                if rest.len() < 2 {
                    return Err(TclControl::Error("wrong # args to string is".to_string()));
                }
                let cls = &rest[0];
                let mut strict = false;
                let mut i = 1;
                while i + 1 < rest.len() && rest[i].starts_with('-') {
                    if rest[i] == "-strict" {
                        strict = true;
                    }
                    i += 1;
                }
                let val = &rest[i];
                if val.is_empty() {
                    return Ok(if strict { "0" } else { "1" }.to_string());
                }
                let ok = match cls.as_str() {
                    "integer" | "wideinteger" | "entier" => parse_tcl_int(val.trim()).is_some(),
                    "double" => parse_tcl_float(val.trim()).is_some(),
                    "boolean" => parse_tcl_bool(val).is_ok(),
                    "true" => matches!(parse_tcl_bool(val), Ok(true)),
                    "false" => matches!(parse_tcl_bool(val), Ok(false)),
                    "digit" => val.chars().all(|c| c.is_ascii_digit()),
                    "alpha" => val.chars().all(|c| c.is_alphabetic()),
                    "alnum" => val.chars().all(|c| c.is_alphanumeric()),
                    "upper" => val.chars().all(char::is_uppercase),
                    "lower" => val.chars().all(char::is_lowercase),
                    "ascii" => val.is_ascii(),
                    "space" => val.chars().all(|c| c.is_whitespace()),
                    "xdigit" => val.chars().all(|c| c.is_ascii_hexdigit()),
                    "print" => val.chars().all(|c| !c.is_control()),
                    "graph" => val.chars().all(|c| !c.is_control() && !c.is_whitespace()),
                    "control" => val.chars().all(|c| c.is_control()),
                    "punct" => val.chars().all(|c| c.is_ascii_punctuation()),
                    _ => true,
                };
                Ok(if ok { "1" } else { "0" }.to_string())
            }
            other => Err(TclControl::Error(format!(
                "unknown string subcommand \"{other}\""
            ))),
        }
    }

    fn cmd_array(&mut self, args: &[String]) -> TclResult<String> {
        if args.len() < 2 {
            return Err(TclControl::Error("wrong # args to array".to_string()));
        }
        let sub = args[0].as_str();
        let arr_name = &args[1];
        let (is_global, base, _) = self.parse_var_ref(arr_name);
        let start_frame = if is_global { 0 } else { self.current_frame };
        let (fidx, bname) = self.resolve_target(start_frame, base.to_string());

        match sub {
            "args" => {
                let name = args.get(1).map_or("", String::as_str);
                let clean = name.strip_prefix("::").unwrap_or(name);
                let Some(def) = self.procs.get(clean) else {
                    return Err(TclControl::Error(format!("\"{name}\" isn't a procedure")));
                };
                let mut params: Vec<String> = def.params.iter().map(|(p, _)| p.clone()).collect();
                if def.has_varargs {
                    params.push("args".to_string());
                }
                Ok(format_list(&params))
            }
            "body" => {
                let name = args.get(1).map_or("", String::as_str);
                let clean = name.strip_prefix("::").unwrap_or(name);
                let Some(def) = self.procs.get(clean) else {
                    return Err(TclControl::Error(format!("\"{name}\" isn't a procedure")));
                };
                Ok(def.body.clone())
            }
            "exists" => {
                let exists = matches!(self.frames[fidx].vars.get(&bname), Some(VarSlot::Array(_)));
                Ok(if exists { "1" } else { "0" }.to_string())
            }
            "size" => {
                let sz = match self.frames[fidx].vars.get(&bname) {
                    Some(VarSlot::Array(map)) => map.entries.len(),
                    _ => 0,
                };
                Ok(sz.to_string())
            }
            "set" => {
                let list_str = args.get(2).map_or("", String::as_str);
                let items = parse_list(list_str).map_err(TclControl::Error)?;
                if items.len() % 2 != 0 {
                    return Err(TclControl::Error(
                        "list must have an even number of elements".to_string(),
                    ));
                }
                let slot = self.frames[fidx]
                    .vars
                    .entry(bname)
                    .or_insert_with(|| VarSlot::Array(TclArray::default()));
                if !matches!(slot, VarSlot::Array(_)) {
                    return Err(TclControl::Error(format!(
                        "can't array set \"{arr_name}\": variable isn't array"
                    )));
                }
                for kv in items.as_chunks::<2>().0 {
                    let elem = TclScalar { text: kv[1].clone(), bytearray: false, canonical_list: false, rep: self.array_set_elem };
                    self.set_scalar(&format!("{arr_name}({})", kv[0]), elem)
                        .map_err(TclControl::Error)?;
                }
                Ok(String::new())
            }
            "get" => {
                let pat = args.get(2).map_or("*", String::as_str);
                let mut out = Vec::new();
                let mut all_str = true;
                if let Some(VarSlot::Array(map)) = self.frames[fidx].vars.get(&bname) {
                    for (key, value) in map.matching_entries(pat) {
                        all_str &= matches!(value.rep, Rep::Str | Rep::Lit);
                        out.extend([key, value.text.as_str()]);
                    }
                }
                self.last_result_rep = if all_str { Rep::Str } else { Rep::List };
                Ok(format_list(&out))
            }
            "names" => {
                let pat = args
                    .last()
                    .filter(|_| args.len() >= 3)
                    .map_or("*", String::as_str);
                let mut out = Vec::new();
                if let Some(VarSlot::Array(map)) = self.frames[fidx].vars.get(&bname) {
                    out.extend(map.matching_entries(pat).into_iter().map(|(key, _)| key));
                }
                Ok(format_list(&out))
            }
            "unset" => {
                if let Some(pat) = args.get(2) {
                    let frame = &mut self.frames[fidx];
                    if let Some(VarSlot::Array(map)) = frame.vars.get_mut(&bname) {
                        if let Some(traces) = frame.write_traces.get_mut(&bname) {
                            traces.retain(|trace| trace.element.as_ref().is_none_or(|key| {
                                !map.entries.contains_key(key) || !glob_match(pat, key, false)
                            }));
                            if traces.is_empty() {
                                frame.write_traces.remove(&bname);
                            }
                        }
                        map.entries.retain(|k, _| !glob_match(pat, k, false));
                    }
                } else if matches!(self.frames[fidx].vars.get(&bname), Some(VarSlot::Array(_))) {
                    self.unset_var(arr_name, true).map_err(TclControl::Error)?;
                }
                Ok(String::new())
            }
            other => Err(TclControl::Error(format!(
                "unknown array subcommand \"{other}\""
            ))),
        }
    }

    pub(crate) fn has_registered_command(&self, name: &str) -> bool {
        let name = name.strip_prefix("::").unwrap_or(name);
        self.procs.contains_key(name)
            || self.builtins.contains_key(name)
            || self.scoped_command.as_ref().is_some_and(|command| command.accepts(name))
            || self.host.as_ref().is_some_and(|host| {
                crate::harness::list_host_cmds(host).iter().any(|command| command == name)
            })
    }

    fn cmd_info(&mut self, args: &[String]) -> TclResult<String> {
        if args.is_empty() {
            return Err(TclControl::Error("wrong # args to info".to_string()));
        }
        // Tcl_GetIndexFromObj: an unambiguous prefix names the subcommand (`info command db`).
        const INFO_SUBCOMMANDS: [&str; 24] = [
            "args", "body", "cmdcount", "commands", "complete", "coroutine", "default",
            "errorstack", "exists", "frame", "functions", "globals", "hostname", "level",
            "library", "loaded", "locals", "nameofexecutable", "patchlevel", "procs", "script",
            "sharedlibextension", "tclversion", "vars",
        ];
        let sub = if INFO_SUBCOMMANDS.contains(&args[0].as_str()) {
            args[0].as_str()
        } else {
            let mut hits = INFO_SUBCOMMANDS.iter().filter(|name| name.starts_with(args[0].as_str()));
            match (hits.next(), hits.next()) {
                (Some(name), None) if !args[0].is_empty() => name,
                _ => args[0].as_str(),
            }
        };
        match sub {
            "args" => {
                let name = args.get(1).map_or("", String::as_str);
                let clean = name.strip_prefix("::").unwrap_or(name);
                let Some(def) = self.procs.get(clean) else {
                    return Err(TclControl::Error(format!("\"{name}\" isn't a procedure")));
                };
                let mut params: Vec<String> = def.params.iter().map(|(p, _)| p.clone()).collect();
                if def.has_varargs {
                    params.push("args".to_string());
                }
                Ok(format_list(&params))
            }
            "body" => {
                let name = args.get(1).map_or("", String::as_str);
                let clean = name.strip_prefix("::").unwrap_or(name);
                let Some(def) = self.procs.get(clean) else {
                    return Err(TclControl::Error(format!("\"{name}\" isn't a procedure")));
                };
                Ok(def.body.clone())
            }
            "exists" => {
                let name = args.get(1).map_or("", String::as_str);
                Ok(if self.var_exists(name) { "1" } else { "0" }.to_string())
            }
            "procs" => {
                let pat = args.get(1).map_or("*", String::as_str);
                let mut hits: Vec<String> = self
                    .procs
                    .keys()
                    .filter(|k| glob_match(pat, k, false))
                    .cloned()
                    .collect();
                hits.sort();
                Ok(format_list(&hits))
            }
            "commands" => {
                let pat = args.get(1).map_or("*", String::as_str);
                let mut hits: Vec<String> = Vec::new();
                for k in self.procs.keys() {
                    if glob_match(pat, k, false) {
                        hits.push(k.clone());
                    }
                }
                for k in self.builtins.keys() {
                    if glob_match(pat, k, false) {
                        hits.push(k.clone());
                    }
                }
                if let Some(ref host_rc) = self.host {
                    for k in crate::harness::list_host_cmds(host_rc) {
                        if glob_match(pat, &k, false) {
                            hits.push(k);
                        }
                    }
                }
                hits.sort();
                hits.dedup();
                Ok(format_list(&hits))
            }
            "vars" | "globals" | "locals" => {
                let pat = args.get(1).map_or("*", String::as_str);
                let fidx = if args[0] == "globals" {
                    0
                } else {
                    self.current_frame
                };
                let mut hits: Vec<String> = self.frames[fidx]
                    .vars
                    .keys()
                    .filter(|k| glob_match(pat, k, false))
                    .cloned()
                    .collect();
                if fidx == 0 && self.host.is_some() && glob_match(pat, "sqlite_pending_byte", false)
                {
                    hits.push("sqlite_pending_byte".to_string());
                }
                hits.sort();
                hits.dedup();
                Ok(format_list(&hits))
            }
            "level" => {
                let mut depth = 0usize;
                let mut c = self.current_frame;
                while c > 0 {
                    depth += 1;
                    c = self.frames[c].caller_frame;
                }
                Ok(depth.to_string())
            }
            "script" => Ok(self.script_path.clone()),
            "nameofexec" | "nameofexecutable" => Ok(resolve_testfixture_binary().to_string_lossy().into_owned()),
            "patchlevel" | "tclversion" => Ok(TCL_VERSION.to_owned()),
            _ => Ok(String::new()),
        }
    }

    fn cmd_format(&mut self, args: &[String]) -> TclResult<String> {
        if args.is_empty() {
            return Err(TclControl::Error("wrong # args to format".to_string()));
        }
        tcl_format(&args[0], &args[1..]).map_err(TclControl::Error)
    }

    /// Tcl `scan string format ?varName ...?`: conversions %d %i %u %x %o %c %s %f %e %g
    /// %[set] with optional `*` and field width; white space in the format skips white space in
    /// the input, other characters must match. With variables it returns how many conversions
    /// it stored (-1 when the input ended before the first one), otherwise the list of values.
    fn cmd_scan(&mut self, args: &[String]) -> TclResult<String> {
        if args.len() < 2 {
            return Err(TclControl::Error(
                "wrong # args: should be \"scan string format ?varName ...?\"".to_string(),
            ));
        }
        let input: Vec<char> = args[0].chars().collect();
        let fmt: Vec<char> = args[1].chars().collect();
        let mut pos = 0usize;
        let mut fi = 0usize;
        let mut values: Vec<String> = Vec::new();
        let mut hit_end = false;
        'outer: while fi < fmt.len() {
            let fc = fmt[fi];
            if fc.is_whitespace() {
                while pos < input.len() && input[pos].is_whitespace() {
                    pos += 1;
                }
                fi += 1;
                continue;
            }
            if fc != '%' {
                if pos < input.len() && input[pos] == fc {
                    pos += 1;
                    fi += 1;
                    continue;
                }
                if pos >= input.len() {
                    hit_end = true;
                }
                break;
            }
            fi += 1;
            if fi < fmt.len() && fmt[fi] == '%' {
                if pos < input.len() && input[pos] == '%' {
                    pos += 1;
                    fi += 1;
                    continue;
                }
                break;
            }
            let suppress = fi < fmt.len() && fmt[fi] == '*';
            if suppress {
                fi += 1;
            }
            let mut width = 0usize;
            while fi < fmt.len() && fmt[fi].is_ascii_digit() {
                width = width * 10 + fmt[fi].to_digit(10).unwrap_or(0) as usize;
                fi += 1;
            }
            while fi < fmt.len() && matches!(fmt[fi], 'l' | 'L' | 'h') {
                fi += 1;
            }
            let Some(&conv) = fmt.get(fi) else { break };
            fi += 1;
            let limit = |start: usize| if width > 0 { (start + width).min(input.len()) } else { input.len() };
            if conv != 'c' && conv != '[' {
                while pos < input.len() && input[pos].is_whitespace() {
                    pos += 1;
                }
            }
            if pos >= input.len() {
                hit_end = true;
                break;
            }
            let start = pos;
            let end = limit(start);
            let value: String = match conv {
                'c' => {
                    pos += 1;
                    (input[start] as u32).to_string()
                }
                's' => {
                    while pos < end && !input[pos].is_whitespace() {
                        pos += 1;
                    }
                    input[start..pos].iter().collect()
                }
                'd' | 'u' | 'i' | 'x' | 'X' | 'o' => {
                    let mut k = pos;
                    let neg = k < end && (input[k] == '-' || input[k] == '+');
                    let sign = if neg && input[k] == '-' { -1i128 } else { 1 };
                    if neg {
                        k += 1;
                    }
                    let mut radix = match conv {
                        'x' | 'X' => 16,
                        'o' => 8,
                        _ => 10,
                    };
                    if conv == 'i' && k < end && input[k] == '0' {
                        if k + 1 < end && (input[k + 1] == 'x' || input[k + 1] == 'X') {
                            radix = 16;
                            k += 2;
                        } else {
                            radix = 8;
                        }
                    } else if radix == 16 && k + 1 < end && input[k] == '0' && (input[k + 1] == 'x' || input[k + 1] == 'X') {
                        k += 2;
                    }
                    let ds = k;
                    while k < end && input[k].is_digit(radix) {
                        k += 1;
                    }
                    if k == ds {
                        break 'outer;
                    }
                    pos = k;
                    let digits: String = input[ds..k].iter().collect();
                    let v = i128::from_str_radix(&digits, radix).unwrap_or(0) * sign;
                    v.to_string()
                }
                'f' | 'e' | 'g' | 'E' | 'G' => {
                    let mut k = pos;
                    if k < end && (input[k] == '-' || input[k] == '+') {
                        k += 1;
                    }
                    let ds = k;
                    while k < end && (input[k].is_ascii_digit() || input[k] == '.') {
                        k += 1;
                    }
                    if k == ds {
                        break 'outer;
                    }
                    if k < end && (input[k] == 'e' || input[k] == 'E') {
                        let mut m = k + 1;
                        if m < end && (input[m] == '-' || input[m] == '+') {
                            m += 1;
                        }
                        let es = m;
                        while m < end && input[m].is_ascii_digit() {
                            m += 1;
                        }
                        if m > es {
                            k = m;
                        }
                    }
                    pos = k;
                    let text: String = input[start..k].iter().collect();
                    crate::harness::format_tcl_double(text.parse::<f64>().unwrap_or(0.0))
                }
                '[' => {
                    let mut negate = false;
                    if fi < fmt.len() && fmt[fi] == '^' {
                        negate = true;
                        fi += 1;
                    }
                    let mut set: Vec<char> = Vec::new();
                    if fi < fmt.len() && fmt[fi] == ']' {
                        set.push(']');
                        fi += 1;
                    }
                    while fi < fmt.len() && fmt[fi] != ']' {
                        if fi + 2 < fmt.len() && fmt[fi + 1] == '-' && fmt[fi + 2] != ']' {
                            for c in fmt[fi]..=fmt[fi + 2] {
                                set.push(c);
                            }
                            fi += 3;
                        } else {
                            set.push(fmt[fi]);
                            fi += 1;
                        }
                    }
                    fi += 1;
                    while pos < end && set.contains(&input[pos]) != negate {
                        pos += 1;
                    }
                    if pos == start {
                        break 'outer;
                    }
                    input[start..pos].iter().collect()
                }
                other => {
                    return Err(TclControl::Error(format!("bad scan conversion character \"{other}\"")));
                }
            };
            if !suppress {
                values.push(value);
            }
        }
        let vars = &args[2..];
        if vars.is_empty() {
            return Ok(format_list(&values));
        }
        if values.is_empty() && hit_end {
            return Ok("-1".to_string());
        }
        for (var, value) in vars.iter().zip(values.iter()) {
            self.set_var(var, value.clone()).map_err(TclControl::Error)?;
        }
        Ok(values.len().min(vars.len()).to_string())
    }

    fn cmd_regexp(&mut self, args: &[String]) -> TclResult<String> {
        let mut nocase = false;
        let mut inline = false;
        let mut all = false;
        let mut line_mode = false;
        let mut i = 0;
        while i < args.len() && args[i].starts_with('-') {
            match args[i].as_str() {
                "-nocase" => nocase = true,
                "-inline" => inline = true,
                "-all" => all = true,
                "-line" => line_mode = true,
                "-start" => {
                    i += 1;
                }
                "--" => {
                    i += 1;
                    break;
                }
                // Tcl 8.6 switches this subset does not implement: left as before.
                "-about" | "-indices" | "-expanded" | "-linestop" | "-lineanchor" => break,
                // trunk 72832aa: tester.tcl now calls `regexp -- $re $result` because a pattern
                // that begins with "-" is a switch to Tcl, which rejects an unknown one.
                other => {
                    return Err(TclControl::Error(format!(
                        "bad option \"{other}\": must be -all, -about, -indices, -inline, -expanded, -line, -linestop, -lineanchor, -nocase, -start, or --"
                    )));
                }
            }
            i += 1;
        }
        if i + 2 > args.len() {
            return Err(TclControl::Error("wrong # args to regexp".to_string()));
        }
        let pat = &args[i];
        let txt = &args[i + 1];
        let match_vars = &args[i + 2..];
        let re = Regex::compile(pat, nocase).map_err(TclControl::Error)?;

        let matched: Option<(&str, crate::regex::Captures)> = if line_mode {
            txt.split('\n')
                .find_map(|line| re.find_captures(line).map(|caps| (line, caps)))
        } else {
            re.find_captures(txt).map(|caps| (txt.as_str(), caps))
        };

        if inline {
            if let Some((src, caps)) = matched {
                let chars: Vec<char> = src.chars().collect();
                let mut out = Vec::new();
                for grp in caps.groups {
                    if let Some((s, e)) = grp {
                        out.push(chars[s..e].iter().collect::<String>());
                    } else {
                        out.push(String::new());
                    }
                }
                return Ok(format_list(&out));
            }
            return Ok(String::new());
        }

        if let Some((src, caps)) = matched {
            let chars: Vec<char> = src.chars().collect();
            for (vi, vname) in match_vars.iter().enumerate() {
                let sub = caps
                    .groups
                    .get(vi)
                    .copied()
                    .flatten()
                    .map(|(s, e)| chars[s..e].iter().collect::<String>())
                    .unwrap_or_default();
                self.set_scalar(vname, TclScalar { text: sub, bytearray: false, canonical_list: false, rep: Rep::Str })
                    .map_err(TclControl::Error)?;
            }
            if all {
                let cnt: usize = if line_mode {
                    txt.split('\n').map(|line| re.replace(line, "", true).1).sum()
                } else {
                    re.replace(txt, "", true).1
                };
                return Ok(cnt.max(1).to_string());
            }
            Ok("1".to_string())
        } else {
            Ok("0".to_string())
        }
    }

    fn cmd_regsub(&mut self, args: &[String]) -> TclResult<String> {
        let mut nocase = false;
        let mut all = false;
        let mut i = 0;
        while i < args.len() && args[i].starts_with('-') {
            match args[i].as_str() {
                "-nocase" => nocase = true,
                "-all" => all = true,
                "--" => {
                    i += 1;
                    break;
                }
                _ => break,
            }
            i += 1;
        }
        if i + 3 > args.len() {
            return Err(TclControl::Error("wrong # args to regsub".to_string()));
        }
        let pat = &args[i];
        let txt = &args[i + 1];
        let rep = &args[i + 2];
        let var_opt = args.get(i + 3);
        let re = Regex::compile(pat, nocase).map_err(TclControl::Error)?;
        let (replaced, count) = re.replace(txt, rep, all);
        if let Some(var_name) = var_opt {
            self.set_var(var_name, replaced)
                .map_err(TclControl::Error)?;
            Ok(count.to_string())
        } else {
            Ok(replaced)
        }
    }

    /// Tcl `dict`: create, get, set, unset, exists, keys, values, size, for, append,
    /// lappend, incr, merge, remove, replace over key/value lists (keys in insertion order).
    fn cmd_dict(&mut self, args: &[String]) -> TclResult<String> {
        fn pairs(d: &str) -> TclResult<Vec<(String, String)>> {
            let items = crate::list::parse_list(d).map_err(TclControl::Error)?;
            if items.len() % 2 != 0 {
                return Err(TclControl::Error("missing value to go with key".to_string()));
            }
            Ok(items.chunks(2).map(|kv| (kv[0].clone(), kv[1].clone())).collect())
        }
        fn render(p: &[(String, String)]) -> String {
            let flat: Vec<String> = p.iter().flat_map(|(k, v)| [k.clone(), v.clone()]).collect();
            format_list(&flat)
        }
        fn put(d: &str, path: &[String], value: &str) -> TclResult<String> {
            let mut p = pairs(d)?;
            let (key, rest) = path.split_first().expect("non-empty key path");
            let new_value = if rest.is_empty() {
                value.to_string()
            } else {
                let inner = p.iter().find(|(k, _)| k == key).map_or(String::new(), |(_, v)| v.clone());
                put(&inner, rest, value)?
            };
            match p.iter_mut().find(|(k, _)| k == key) {
                Some(slot) => slot.1 = new_value,
                None => p.push((key.clone(), new_value)),
            }
            Ok(render(&p))
        }
        fn get(d: &str, path: &[String]) -> TclResult<Option<String>> {
            let mut cur = d.to_string();
            for key in path {
                let p = pairs(&cur)?;
                match p.into_iter().find(|(k, _)| k == key) {
                    Some((_, v)) => cur = v,
                    None => return Ok(None),
                }
            }
            Ok(Some(cur))
        }
        let sub = args.first().map_or("", String::as_str);
        let a = &args[1.min(args.len())..];
        let wrong = |u: &str| TclControl::Error(format!("wrong # args: should be \"dict {sub} {u}\""));
        match sub {
            "create" => {
                if a.len() % 2 != 0 {
                    return Err(wrong("?key value ...?"));
                }
                let mut p: Vec<(String, String)> = Vec::new();
                for kv in a.chunks(2) {
                    match p.iter_mut().find(|(k, _)| *k == kv[0]) {
                        Some(slot) => slot.1 = kv[1].clone(),
                        None => p.push((kv[0].clone(), kv[1].clone())),
                    }
                }
                Ok(render(&p))
            }
            "get" => {
                let Some((d, path)) = a.split_first() else { return Err(wrong("dictionary ?key ...?")) };
                if path.is_empty() {
                    return Ok(render(&pairs(d)?));
                }
                get(d, path)?.ok_or_else(|| {
                    TclControl::Error(format!("key \"{}\" not known in dictionary", path[path.len() - 1]))
                })
            }
            "args" => {
                let name = args.get(1).map_or("", String::as_str);
                let clean = name.strip_prefix("::").unwrap_or(name);
                let Some(def) = self.procs.get(clean) else {
                    return Err(TclControl::Error(format!("\"{name}\" isn't a procedure")));
                };
                let mut params: Vec<String> = def.params.iter().map(|(p, _)| p.clone()).collect();
                if def.has_varargs {
                    params.push("args".to_string());
                }
                Ok(format_list(&params))
            }
            "body" => {
                let name = args.get(1).map_or("", String::as_str);
                let clean = name.strip_prefix("::").unwrap_or(name);
                let Some(def) = self.procs.get(clean) else {
                    return Err(TclControl::Error(format!("\"{name}\" isn't a procedure")));
                };
                Ok(def.body.clone())
            }
            "exists" => {
                if a.len() < 2 {
                    return Err(wrong("dictionary key ?key ...?"));
                }
                Ok(if get(&a[0], &a[1..]).ok().flatten().is_some() { "1" } else { "0" }.to_string())
            }
            "keys" | "values" => {
                let Some(d) = a.first() else { return Err(wrong("dictionary ?pattern?")) };
                let p = pairs(d)?;
                let out: Vec<String> = p
                    .into_iter()
                    .filter(|(k, _)| a.get(1).is_none_or(|pat| crate::regex::glob_match(pat, k, false)))
                    .map(|(k, v)| if sub == "keys" { k } else { v })
                    .collect();
                Ok(format_list(&out))
            }
            "size" => {
                let Some(d) = a.first() else { return Err(wrong("dictionary")) };
                Ok(pairs(d)?.len().to_string())
            }
            "set" => {
                if a.len() < 3 {
                    return Err(wrong("dictVarName key ?key ...? value"));
                }
                let cur = self.get_var(&a[0]).unwrap_or_default();
                let v = put(&cur, &a[1..a.len() - 1], &a[a.len() - 1])?;
                self.set_var(&a[0], v.clone()).map_err(TclControl::Error)?;
                Ok(v)
            }
            "unset" => {
                if a.len() < 2 {
                    return Err(wrong("dictVarName key ?key ...?"));
                }
                let cur = self.get_var(&a[0]).unwrap_or_default();
                let mut p = pairs(&cur)?;
                p.retain(|(k, _)| *k != a[1]);
                let v = render(&p);
                self.set_var(&a[0], v.clone()).map_err(TclControl::Error)?;
                Ok(v)
            }
            "remove" => {
                let Some((d, keys)) = a.split_first() else { return Err(wrong("dictionary ?key ...?")) };
                let mut p = pairs(d)?;
                p.retain(|(k, _)| !keys.contains(k));
                Ok(render(&p))
            }
            "replace" => {
                let Some((d, kvs)) = a.split_first() else { return Err(wrong("dictionary ?key value ...?")) };
                let mut cur = render(&pairs(d)?);
                for kv in kvs.chunks(2) {
                    if kv.len() == 2 {
                        cur = put(&cur, &kv[..1], &kv[1])?;
                    }
                }
                Ok(cur)
            }
            "merge" => {
                let mut cur = String::new();
                for d in a {
                    for (k, v) in pairs(d)? {
                        cur = put(&cur, &[k], &v)?;
                    }
                }
                Ok(cur)
            }
            "append" | "lappend" | "incr" => {
                if a.len() < 2 {
                    return Err(wrong("dictVarName key ?value ...?"));
                }
                let cur = self.get_var(&a[0]).unwrap_or_default();
                let old = get(&cur, &a[1..2])?.unwrap_or_default();
                let new = match sub {
                    "append" => format!("{old}{}", a[2..].concat()),
                    "lappend" => {
                        let mut l = crate::list::parse_list(&old).map_err(TclControl::Error)?;
                        l.extend(a[2..].iter().cloned());
                        format_list(&l)
                    }
                    _ => {
                        let by = a.get(2).map_or(Ok(1), |n| n.trim().parse::<i64>()).map_err(|_| TclControl::Error(format!("expected integer but got \"{}\"", a[2])))?;
                        let base = if old.is_empty() { 0 } else { old.trim().parse::<i64>().map_err(|_| TclControl::Error(format!("expected integer but got \"{old}\"")))? };
                        (base + by).to_string()
                    }
                };
                let v = put(&cur, &a[1..2], &new)?;
                self.set_var(&a[0], v.clone()).map_err(TclControl::Error)?;
                Ok(v)
            }
            "for" => {
                if a.len() != 3 {
                    return Err(wrong("{keyVarName valueVarName} dictionary script"));
                }
                let names = crate::list::parse_list(&a[0]).map_err(TclControl::Error)?;
                if names.len() != 2 {
                    return Err(TclControl::Error("must have exactly two variable names".to_string()));
                }
                for (k, v) in pairs(&a[1])? {
                    self.set_var(&names[0], k).map_err(TclControl::Error)?;
                    self.set_var(&names[1], v).map_err(TclControl::Error)?;
                    match self.eval(&a[2]) {
                        Ok(_) | Err(TclControl::Continue) => {}
                        Err(TclControl::Break) => break,
                        Err(e) => return Err(e),
                    }
                }
                Ok(String::new())
            }
            _ => Err(TclControl::Error(format!(
                "unknown or ambiguous subcommand \"{sub}\": must be append, create, exists, for, get, incr, keys, lappend, merge, remove, replace, set, size, unset, or values"
            ))),
        }
    }

    /// Tcl `encoding`: `convertto` / `convertfrom` between strings and byte arrays (`unicode`
    /// is UTF-16 in the native byte order), `system`, `names`.
    fn cmd_encoding(&mut self, args: &[String]) -> TclResult<String> {
        let sub = args.first().map_or("", String::as_str);
        match sub {
            "system" => Ok("utf-8".to_string()),
            "names" => Ok("ascii binary identity iso8859-1 unicode utf-16 utf-16le utf-8".to_string()),
            "convertto" | "convertfrom" => {
                let (enc, data) = match args.len() {
                    2 => ("utf-8", args[1].as_str()),
                    3 => (args[1].as_str(), args[2].as_str()),
                    _ => {
                        return Err(TclControl::Error(format!(
                            "wrong # args: should be \"encoding {sub} ?encoding? data\""
                        )));
                    }
                };
                let enc_l = enc.to_ascii_lowercase();
                if sub == "convertto" {
                    let bytes: Vec<u8> = match enc_l.as_str() {
                        "unicode" | "utf-16" | "utf-16le" => {
                            data.encode_utf16().flat_map(u16::to_le_bytes).collect()
                        }
                        "utf-16be" => data.encode_utf16().flat_map(u16::to_be_bytes).collect(),
                        "utf-8" | "identity" => data.as_bytes().to_vec(),
                        "binary" | "iso8859-1" | "ascii" => {
                            data.chars().map(|c| if (c as u32) < 256 { c as u32 as u8 } else { b'?' }).collect()
                        }
                        _ => return Err(TclControl::Error(format!("unknown encoding \"{enc}\""))),
                    };
                    self.last_result_is_bytearray = true;
                    Ok(bytes.into_iter().map(char::from).collect())
                } else {
                    let bytes: Vec<u8> = data.chars().map(|c| (c as u32 & 0xff) as u8).collect();
                    let text = match enc_l.as_str() {
                        "unicode" | "utf-16" | "utf-16le" | "utf-16be" => {
                            let be = enc_l == "utf-16be";
                            let units: Vec<u16> = bytes
                                .chunks_exact(2)
                                .map(|c| if be { u16::from_be_bytes([c[0], c[1]]) } else { u16::from_le_bytes([c[0], c[1]]) })
                                .collect();
                            String::from_utf16_lossy(&units)
                        }
                        "utf-8" | "identity" => String::from_utf8_lossy(&bytes).into_owned(),
                        "binary" | "iso8859-1" | "ascii" => bytes.into_iter().map(char::from).collect(),
                        _ => return Err(TclControl::Error(format!("unknown encoding \"{enc}\""))),
                    };
                    Ok(text)
                }
            }
            _ => Err(TclControl::Error(format!(
                "bad option \"{sub}\": must be convertfrom, convertto, dirs, names, or system"
            ))),
        }
    }

    fn cmd_binary(&mut self, args: &[String]) -> TclResult<String> {
        if args.len() < 2 {
            return Err(TclControl::Error("wrong # args to binary".to_string()));
        }
        match args[0].as_str() {
            "format" => {
                let fmt = &args[1];
                let vals = &args[2..];
                let bytes = tcl_binary_format(fmt, vals)?;
                self.last_result_is_bytearray = true;
                Ok(bytes.into_iter().map(char::from).collect())
            }
            "scan" => {
                if args.len() < 3 {
                    return Err(TclControl::Error("wrong # args to binary scan".to_string()));
                }
                let data_bytes: Vec<u8> =
                    args[1].chars().map(|ch| (ch as u32 & 0xff) as u8).collect();
                let fmt = &args[2];
                let vars = &args[3..];
                let assigned = tcl_binary_scan(&data_bytes, fmt, vars.len())?;
                let count = assigned.len();
                for (var_name, val_opt) in vars.iter().zip(assigned) {
                    if let Some(v) = val_opt {
                        self.set_var(var_name, v).map_err(TclControl::Error)?;
                    }
                }
                Ok(count.to_string())
            }
            // Tcl 8.6 `binary encode hex DATA`: the bytes of DATA as lower-case hex digits
            "encode" if args[1] == "hex" => {
                let Some(data) = args.get(2).filter(|_| args.len() == 3) else {
                    return Err(TclControl::Error(
                        "wrong # args: should be \"binary encode hex data\"".to_string(),
                    ));
                };
                Ok(data.chars().map(|ch| format!("{:02x}", ch as u32 & 0xff)).collect())
            }
            // `binary decode hex ?-strict? DATA`: white space is skipped unless -strict; a
            // lone trailing digit is dropped
            "decode" if args[1] == "hex" => {
                let (strict, data) = match &args[2..] {
                    [d] => (false, d),
                    [opt, d] if opt == "-strict" => (true, d),
                    _ => {
                        return Err(TclControl::Error(
                            "wrong # args: should be \"binary decode hex ?options? data\"".to_string(),
                        ));
                    }
                };
                let mut out: Vec<u8> = Vec::new();
                let mut nib: Option<u8> = None;
                for (pos, ch) in data.chars().enumerate() {
                    let Some(d) = ch.to_digit(16) else {
                        if !strict && ch.is_whitespace() {
                            continue;
                        }
                        return Err(TclControl::Error(format!(
                            "invalid hexadecimal digit \"{ch}\" at position {pos}"
                        )));
                    };
                    match nib.take() {
                        Some(hi) => out.push((hi << 4) | d as u8),
                        None => nib = Some(d as u8),
                    }
                }
                let _ = nib; // (a lone trailing digit is dropped)
                self.last_result_is_bytearray = true;
                Ok(out.into_iter().map(char::from).collect())
            }
            _ => Ok(String::new()),
        }
    }

    fn cmd_file(&mut self, args: &[String]) -> TclResult<String> {
        if args.is_empty() {
            return Err(TclControl::Error("wrong # args to file".to_string()));
        }
        // (`file` is an ensemble: a subcommand may be abbreviated to a unique prefix)
        const SUBCOMMANDS: [&str; 34] = [
            "atime", "attributes", "channels", "copy", "delete", "dirname", "executable",
            "exists", "extension", "isdirectory", "isfile", "join", "link", "lstat", "mkdir",
            "mtime", "nativename", "normalize", "owned", "pathtype", "readable", "readlink",
            "rename", "rootname", "separator", "size", "split", "stat", "system", "tail",
            "tempfile", "type", "volumes", "writable",
        ];
        let sub = args[0].as_str();
        let sub = if SUBCOMMANDS.contains(&sub) {
            sub
        } else {
            let mut matches = SUBCOMMANDS.iter().filter(|c| !sub.is_empty() && c.starts_with(sub));
            match (matches.next(), matches.next()) {
                (Some(only), None) => only,
                _ => {
                    let (last, init) = SUBCOMMANDS.split_last().expect("subcommands");
                    return Err(TclControl::Error(format!(
                        "unknown or ambiguous subcommand \"{sub}\": must be {}, or {last}",
                        init.join(", ")
                    )));
                }
            }
        };
        match sub {
            "args" => {
                let name = args.get(1).map_or("", String::as_str);
                let clean = name.strip_prefix("::").unwrap_or(name);
                let Some(def) = self.procs.get(clean) else {
                    return Err(TclControl::Error(format!("\"{name}\" isn't a procedure")));
                };
                let mut params: Vec<String> = def.params.iter().map(|(p, _)| p.clone()).collect();
                if def.has_varargs {
                    params.push("args".to_string());
                }
                Ok(format_list(&params))
            }
            "body" => {
                let name = args.get(1).map_or("", String::as_str);
                let clean = name.strip_prefix("::").unwrap_or(name);
                let Some(def) = self.procs.get(clean) else {
                    return Err(TclControl::Error(format!("\"{name}\" isn't a procedure")));
                };
                Ok(def.body.clone())
            }
            "exists" => {
                let p = self.resolve_path(args.get(1).map_or("", String::as_str));
                Ok(if p.exists() { "1" } else { "0" }.to_string())
            }
            "isfile" => {
                let p = self.resolve_path(args.get(1).map_or("", String::as_str));
                Ok(if p.is_file() { "1" } else { "0" }.to_string())
            }
            "isdir" | "isdirectory" => {
                let p = self.resolve_path(args.get(1).map_or("", String::as_str));
                Ok(if p.is_dir() { "1" } else { "0" }.to_string())
            }
            op if op.starts_with("exe") && "executable".starts_with(op) => {
                let p = self.resolve_path(args.get(1).map_or("", String::as_str));
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let ok = fs::metadata(&p)
                        .map(|m| (m.permissions().mode() & 0o111) != 0)
                        .unwrap_or(false);
                    Ok(if ok { "1" } else { "0" }.to_string())
                }
                #[cfg(not(unix))]
                {
                    Ok(if p.exists() { "1" } else { "0" }.to_string())
                }
            }
            "readable" => {
                let p = self.resolve_path(args.get(1).map_or("", String::as_str));
                let ok = if p.is_dir() {
                    fs::read_dir(&p).is_ok()
                } else {
                    fs::File::open(&p).is_ok()
                };
                Ok(if ok { "1" } else { "0" }.to_string())
            }
            "writable" => {
                let p = self.resolve_path(args.get(1).map_or("", String::as_str));
                let ok = if !p.exists() {
                    false
                } else if p.is_dir() {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        fs::metadata(&p)
                            .map(|m| (m.permissions().mode() & 0o222) != 0)
                            .unwrap_or(false)
                    }
                    #[cfg(not(unix))]
                    {
                        !fs::metadata(&p)
                            .map(|m| m.permissions().readonly())
                            .unwrap_or(true)
                    }
                } else {
                    fs::OpenOptions::new().write(true).open(&p).is_ok()
                };
                Ok(if ok { "1" } else { "0" }.to_string())
            }
            op if op.starts_with("att") && "attributes".starts_with(op) => {
                let p = self.resolve_path(args.get(1).map_or("", String::as_str));
                if args.len() == 3 {
                    match args[2].as_str() {
                        opt if opt.starts_with("-p") && "-permissions".starts_with(opt) => {
                            #[cfg(unix)]
                            {
                                use std::os::unix::fs::PermissionsExt;
                                let m = fs::metadata(&p)
                                    .map_err(|e| TclControl::Error(e.to_string()))?;
                                return Ok(format!("0{:04o}", m.permissions().mode() & 0o7777));
                            }
                            #[cfg(not(unix))]
                            {
                                return Ok("00644".to_string());
                            }
                        }
                        "-readonly" => {
                            let m =
                                fs::metadata(&p).map_err(|e| TclControl::Error(e.to_string()))?;
                            return Ok(
                                if m.permissions().readonly() { "1" } else { "0" }.to_string()
                            );
                        }
                        _ => return Ok(String::new()),
                    }
                }
                let mut i = 2;
                while i + 1 < args.len() {
                    match args[i].as_str() {
                        opt if opt.starts_with("-p") && "-permissions".starts_with(opt) => {
                            let raw_perm = args[i + 1].trim();
                            let mode_opt = if let Some(rest) = raw_perm
                                .strip_prefix("0o")
                                .or_else(|| raw_perm.strip_prefix("0O"))
                            {
                                u32::from_str_radix(rest, 8).ok()
                            } else if raw_perm.starts_with('0')
                                && raw_perm.chars().all(|c| ('0'..='7').contains(&c))
                            {
                                u32::from_str_radix(raw_perm, 8).ok()
                            } else if raw_perm.len() == 9
                                && raw_perm.chars().all(|c| "rwx-".contains(c))
                            {
                                // (Tcl's "rwxr-xr-x" form)
                                Some(raw_perm.chars().enumerate().fold(0u32, |m, (i, c)| {
                                    if c == '-' { m } else { m | (1 << (8 - i)) }
                                }))
                            } else {
                                parse_tcl_int(raw_perm).map(|v| v as u32)
                            };
                            if let Some(mode) = mode_opt {
                                #[cfg(unix)]
                                {
                                    use std::os::unix::fs::PermissionsExt;
                                    fs::set_permissions(&p, fs::Permissions::from_mode(mode))
                                        .map_err(|e| TclControl::Error(e.to_string()))?;
                                }
                                #[cfg(not(unix))]
                                {
                                    let mut perms = fs::metadata(&p)
                                        .map_err(|e| TclControl::Error(e.to_string()))?
                                        .permissions();
                                    perms.set_readonly((mode & 0o200) == 0);
                                    fs::set_permissions(&p, perms)
                                        .map_err(|e| TclControl::Error(e.to_string()))?;
                                }
                            }
                        }
                        "-readonly" => {
                            let ro = parse_tcl_bool(&args[i + 1]).unwrap_or(false);
                            let mut perms = fs::metadata(&p)
                                .map_err(|e| TclControl::Error(e.to_string()))?
                                .permissions();
                            perms.set_readonly(ro);
                            fs::set_permissions(&p, perms)
                                .map_err(|e| TclControl::Error(e.to_string()))?;
                        }
                        _ => {}
                    }
                    i += 2;
                }
                Ok(String::new())
            }
            "size" => {
                let p = self.resolve_path(args.get(1).map_or("", String::as_str));
                let sz = fs::metadata(p)
                    .map(|m| m.len())
                    .map_err(|e| TclControl::Error(e.to_string()))?;
                Ok(sz.to_string())
            }
            "delete" => {
                let mut i = 1;
                let mut force = false;
                while i < args.len() && args[i].starts_with('-') {
                    if args[i] == "--" {
                        i += 1;
                        break;
                    }
                    force |= args[i] == "-force";
                    i += 1;
                }
                for f in &args[i..] {
                    // (Tcl ignores an empty name; resolving it would name the working directory)
                    if f.is_empty() {
                        continue;
                    }
                    let p = self.resolve_path(f);
                    if p.is_dir() && !p.is_symlink() {
                        // (without -force Tcl deletes only an empty directory)
                        let r = if force { tcl_remove_dir_all(&p) } else { fs::remove_dir(&p) };
                        if let Err(e) = r
                            && !force
                        {
                            let _ = e;
                            return Err(TclControl::Error(format!(
                                "error deleting \"{f}\": directory not empty"
                            )));
                        }
                    } else {
                        let _ = fs::remove_file(&p);
                    }
                }
                Ok(String::new())
            }
            "copy" | "rename" => {
                let mut i = 1;
                let mut force = false;
                while i < args.len() && args[i].starts_with('-') {
                    if args[i] == "-force" {
                        force = true;
                    }
                    if args[i] == "--" {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
                if i + 2 <= args.len() {
                    let src = self.resolve_path(&args[i]);
                    let dst = self.resolve_path(&args[i + 1]);
                    if args[0] == "copy" {
                        // tclFCmd.c CopyRenameOneFile(): with -force an existing target that is
                        // not a directory is deleted first (it may not be writable)
                        if force && fs::symlink_metadata(&dst).is_ok_and(|m| !m.is_dir()) {
                            let _ = fs::remove_file(&dst);
                        }
                        fs::copy(src, dst).map_err(|e| TclControl::Error(e.to_string()))?;
                    } else {
                        fs::rename(src, dst).map_err(|e| TclControl::Error(e.to_string()))?;
                    }
                }
                Ok(String::new())
            }
            "link" => {
                // file link ?-symbolic|-hard? linkName ?target?
                let mut i = 1;
                let mut hard = false;
                while i < args.len() && args[i].starts_with('-') {
                    match args[i].as_str() {
                        "-hard" => hard = true,
                        "-symbolic" => hard = false,
                        "--" => {
                            i += 1;
                            break;
                        }
                        other => {
                            return Err(TclControl::Error(format!(
                                "bad option \"{other}\": must be -symbolic or -hard"
                            )));
                        }
                    }
                    i += 1;
                }
                let Some(link) = args.get(i) else {
                    return Err(TclControl::Error(
                        "wrong # args: should be \"file link ?-linktype? linkname ?target?\"".to_owned(),
                    ));
                };
                let link_path = self.resolve_path(link);
                match args.get(i + 1) {
                    None => fs::read_link(&link_path)
                        .map(|t| t.to_string_lossy().into_owned())
                        .map_err(|_| TclControl::Error(format!(
                            "could not read link \"{link}\": invalid argument"
                        ))),
                    Some(target) => {
                        if link_path.exists() || link_path.is_symlink() {
                            return Err(TclControl::Error(format!(
                                "could not create new link \"{link}\": that path already exists"
                            )));
                        }
                        let r = if hard {
                            fs::hard_link(self.resolve_path(target), &link_path)
                        } else {
                            #[cfg(unix)]
                            {
                                // (the target is stored as given, relative to the link)
                                std::os::unix::fs::symlink(target, &link_path)
                            }
                            #[cfg(not(unix))]
                            {
                                fs::hard_link(self.resolve_path(target), &link_path)
                            }
                        };
                        r.map_err(|e| TclControl::Error(format!(
                            "could not create new link \"{link}\" pointing to \"{target}\": {e}"
                        )))?;
                        Ok(target.clone())
                    }
                }
            }
            "mkdir" => {
                for d in &args[1..] {
                    let p = self.resolve_path(d);
                    fs::create_dir_all(p).map_err(|e| TclControl::Error(e.to_string()))?;
                }
                Ok(String::new())
            }
            "dirname" => {
                let p = Path::new(args.get(1).map_or(".", String::as_str));
                let parent = p
                    .parent()
                    .filter(|pp| !pp.as_os_str().is_empty())
                    .unwrap_or_else(|| Path::new("."));
                Ok(parent.to_string_lossy().into_owned())
            }
            "tail" => {
                let p = Path::new(args.get(1).map_or("", String::as_str));
                Ok(p.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default())
            }
            "join" => {
                let mut buf = PathBuf::new();
                for part in &args[1..] {
                    buf.push(part);
                }
                Ok(buf.to_string_lossy().into_owned())
            }
            "normalize" => {
                let p = self.resolve_path(args.get(1).map_or(".", String::as_str));
                Ok(p.to_string_lossy().into_owned())
            }
            "nativename" => {
                let [_, name] = args else {
                    return Err(TclControl::Error("wrong # args: should be \"file nativename name\"".to_owned()));
                };
                let expanded;
                let path = if name == "~" || name.starts_with("~/") {
                    let home = std::env::home_dir().ok_or_else(|| {
                        TclControl::Error("couldn't find HOME environment variable to expand path".to_owned())
                    })?;
                    expanded = home.join(name.get(2..).unwrap_or_default());
                    expanded.to_string_lossy()
                } else {
                    std::borrow::Cow::Borrowed(name.as_str())
                };
                #[cfg(windows)]
                return Ok(path.replace('/', "\\"));
                #[cfg(not(windows))]
                {
                    let mut native = String::new();
                    if path.starts_with('/') {
                        native.push('/');
                    }
                    native.push_str(&path.split('/').filter(|part| !part.is_empty()).collect::<Vec<_>>().join("/"));
                    Ok(native)
                }
            }
            "extension" => {
                let p = Path::new(args.get(1).map_or("", String::as_str));
                Ok(p.extension()
                    .map(|e| format!(".{}", e.to_string_lossy()))
                    .unwrap_or_default())
            }
            "rootname" => {
                let s = args.get(1).map_or("", String::as_str);
                if let Some(dot) = s.rfind('.') {
                    Ok(s[..dot].to_string())
                } else {
                    Ok(s.to_string())
                }
            }
            _ => Ok(String::new()),
        }
    }

    fn cmd_glob(&mut self, args: &[String]) -> TclResult<String> {
        let mut nocomplain = false;
        let mut dir = self.cwd.clone();
        let mut tails = false;
        let mut i = 0;
        while i < args.len() && args[i].starts_with('-') {
            match args[i].as_str() {
                "-nocomplain" => nocomplain = true,
                "-tails" => tails = true,
                "-directory" if i + 1 < args.len() => {
                    dir = self.resolve_path(&args[i + 1]);
                    i += 1;
                }
                "--" => {
                    i += 1;
                    break;
                }
                _ => {}
            }
            i += 1;
        }
        let mut matches = Vec::new();
        for pat in &args[i..] {
            let (search_dir, file_pat, prefix) = if let Some(slash) = pat.rfind('/') {
                let d = self.resolve_path(&pat[..=slash]);
                (d, &pat[slash + 1..], Some(&pat[..=slash]))
            } else {
                (dir.clone(), pat.as_str(), None)
            };
            match fs::read_dir(&search_dir) {
                Ok(entries) => {
                    for entry in entries.flatten() {
                        let fname = entry.file_name().to_string_lossy().into_owned();
                        if fname.starts_with('.') && !file_pat.starts_with('.') {
                            continue;
                        }
                        if glob_match(file_pat, &fname, false) {
                            if tails {
                                matches.push(fname);
                            } else if let Some(pfx) = prefix {
                                matches.push(format!("{pfx}{fname}"));
                            } else {
                                matches.push(fname);
                            }
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                    return Err(TclControl::Error(format!(
                        "couldn't read directory \"{}\": permission denied",
                        search_dir.display()
                    )));
                }
                Err(_) => {}
            }
        }
        matches.sort();
        if matches.is_empty() && !nocomplain {
            return Err(TclControl::Error(
                "no files matched glob pattern".to_string(),
            ));
        }
        Ok(format_list(&matches))
    }

    fn cmd_open(&mut self, args: &[String]) -> TclResult<String> {
        if args.is_empty() {
            return Err(TclControl::Error("wrong # args to open".to_string()));
        }
        let target_arg = &args[0];
        let mode = args.get(1).map_or("r", String::as_str);
        let binary = mode.contains('b');

        if let Some(pipe_cmd) = target_arg.strip_prefix('|') {
            let raw_words = parse_list(pipe_cmd)
                .ok()
                .filter(|w| !w.is_empty())
                .unwrap_or_else(|| pipe_cmd.split_whitespace().map(str::to_string).collect());
            let mut cmd_words = Vec::with_capacity(raw_words.len());
            let mut stderr_to_stdout = false;
            let mut stderr_file: Option<(String, bool)> = None;
            let mut wi = 0usize;
            while wi < raw_words.len() {
                let w = raw_words[wi].as_str();
                if w == "2>@1" || w == "2>@stdout" {
                    stderr_to_stdout = true;
                } else if let Some(rest) = w.strip_prefix("2>>") {
                    let f = if !rest.is_empty() {
                        rest.to_string()
                    } else if wi + 1 < raw_words.len() {
                        wi += 1;
                        raw_words[wi].clone()
                    } else {
                        return Err(TclControl::Error(
                            "can't specify \"2>>\" as last word in command".to_string(),
                        ));
                    };
                    stderr_file = Some((f, true));
                } else if let Some(rest) = w.strip_prefix("2>") {
                    let f = if !rest.is_empty() {
                        rest.to_string()
                    } else if wi + 1 < raw_words.len() {
                        wi += 1;
                        raw_words[wi].clone()
                    } else {
                        return Err(TclControl::Error(
                            "can't specify \"2>\" as last word in command".to_string(),
                        ));
                    };
                    stderr_file = Some((f, false));
                } else {
                    cmd_words.push(raw_words[wi].clone());
                }
                wi += 1;
            }
            if cmd_words.is_empty() {
                return Err(TclControl::Error(
                    "illegal must specify command".to_string(),
                ));
            }
            let mut cmd = Command::new(&cmd_words[0]);
            cmd.args(&cmd_words[1..])
                .current_dir(&self.cwd)
                .stdin(Stdio::piped());
            let (mut child, stdout): (Child, Option<PipeOutput>) = if stderr_to_stdout {
                let (rx, tx) = std::io::pipe().map_err(|e| TclControl::Error(e.to_string()))?;
                let tx_err = tx.try_clone().map_err(|e| TclControl::Error(e.to_string()))?;
                cmd.stdout(Stdio::from(tx)).stderr(Stdio::from(tx_err));
                let child = cmd.spawn().map_err(|e| TclControl::Error(e.to_string()))?;
                (child, Some(PipeOutput::Direct(BufReader::new(Box::new(rx)))))
            } else {
                cmd.stdout(Stdio::piped());
                if let Some((f, append)) = stderr_file {
                    let path = self.resolve_path(&f);
                    let err_f = if append {
                        fs::OpenOptions::new().create(true).append(true).open(path)
                    } else {
                        fs::File::create(path)
                    }
                    .map_err(|e| TclControl::Error(e.to_string()))?;
                    cmd.stderr(Stdio::from(err_f));
                } else {
                    cmd.stderr(Stdio::null());
                }
                let mut child = cmd.spawn().map_err(|e| TclControl::Error(e.to_string()))?;
                let out = child
                    .stdout
                    .take()
                    .map(|out| PipeOutput::Direct(BufReader::new(Box::new(out))));
                (child, out)
            };
            let stdin = child.stdin.take();
            let id = format!("file{}", self.next_chan_id);
            self.next_chan_id += 1;
            self.channels.insert(
                id.clone(),
                OpenChannel::Pipe {
                    child,
                    stdin,
                    stdout,
                    blocking: true,
                    binary,
                    eof: false,
                },
            );
            return Ok(id);
        }

        let path = self.resolve_path(target_arg);
        let mut opts = fs::OpenOptions::new();
        match mode {
            "r" | "rb" => {
                opts.read(true);
            }
            "r+" | "rb+" => {
                opts.read(true).write(true);
            }
            "w" | "wb" => {
                opts.write(true).create(true).truncate(true);
            }
            "w+" | "wb+" => {
                opts.read(true).write(true).create(true).truncate(true);
            }
            "a" | "ab" => {
                opts.read(true).append(true).create(true);
            }
            // (Tcl 8.6 TclGetOpenModeEx: "a+" is O_RDWR|O_CREAT with the access position set
            // to the end once, not O_APPEND, so a later seek moves where writes land.)
            "a+" | "ab+" | "a+b" => {
                opts.read(true).write(true).create(true);
            }
            _ => {
                opts.read(true).write(true).create(true);
            }
        }
        let mut file = opts
            .open(path)
            .map_err(|e| TclControl::Error(e.to_string()))?;
        if matches!(mode, "a+" | "ab+" | "a+b") {
            use std::io::Seek;
            file.seek(std::io::SeekFrom::End(0))
                .map_err(|e| TclControl::Error(e.to_string()))?;
        }
        let id = format!("file{}", self.next_chan_id);
        self.next_chan_id += 1;
        self.channels.insert(
            id.clone(),
            OpenChannel::File {
                file,
                binary,
                eof: false,
            },
        );
        Ok(id)
    }

    fn cmd_fconfigure(&mut self, args: &[String]) -> TclResult<String> {
        if args.is_empty() {
            return Ok(String::new());
        }
        let chan_id = &args[0];
        if args.len() == 2 {
            let opt = args[1].as_str();
            if opt == "-blocking" && let Some(OpenChannel::Pipe { blocking, .. }) = self.channels.get(chan_id) {
                return Ok(u8::from(*blocking).to_string());
            }
            if let Some(ch) = self.channels.get(chan_id)
                && (opt == "-translation" || opt == "-encoding")
            {
                return Ok(if ch.is_binary() {
                    "binary".to_string()
                } else if opt == "-translation" {
                    "auto".to_string()
                } else {
                    "utf-8".to_string()
                });
            }
            return Ok(String::new());
        }
        let mut i = 1;
        while i + 1 < args.len() {
            let opt = args[i].as_str();
            let val = args[i + 1].as_str();
            if (opt == "-translation" || opt == "-encoding")
                && let Some(ch) = self.channels.get_mut(chan_id)
            {
                // (iso8859-1 maps characters 0-255 to the same bytes, as the binary encoding does)
                ch.set_binary(
                    val.eq_ignore_ascii_case("binary")
                        || (opt == "-encoding" && val.eq_ignore_ascii_case("iso8859-1")),
                );
            }
            if opt == "-buffering"
                && let Some(host_rc) = self.host.clone()
                && crate::harness::has_incrblob_channel(&host_rc, chan_id)
            {
                { let _scope = crate::harness::enter_interp_scope(self); crate::harness::incrblob_set_buffering(&host_rc, chan_id, val) }?;
            }
            if opt == "-blocking"
                && let Some(OpenChannel::Pipe { blocking, stdout, .. }) = self.channels.get_mut(chan_id)
            {
                *blocking = parse_tcl_bool(val).map_err(TclControl::Error)?;
                if !*blocking {
                    *stdout = stdout.take().map(PipeOutput::into_async);
                }
            }
            i += 2;
        }
        Ok(String::new())
    }

    fn cmd_puts(&mut self, args: &[String]) -> TclResult<String> {
        let mut nonewline = false;
        let mut i = 0;
        if args.first().map(String::as_str) == Some("-nonewline") {
            nonewline = true;
            i += 1;
        }
        let rem = &args[i..];
        let (chan, msg) = match rem.len() {
            1 => ("stdout", rem[0].as_str()),
            2 => (rem[0].as_str(), rem[1].as_str()),
            _ => return Ok(String::new()),
        };
        if chan == "stdout" {
            if self.subprocess_mode {
                let mut out = std::io::stdout().lock();
                let _ = out.write_all(msg.as_bytes());
                if !nonewline {
                    let _ = out.write_all(b"\n");
                }
                let _ = out.flush();
            }
            return Ok(String::new());
        }
        if chan == "stderr" {
            if self.subprocess_mode {
                let mut err = std::io::stderr().lock();
                let _ = err.write_all(msg.as_bytes());
                if !nonewline {
                    let _ = err.write_all(b"\n");
                }
                let _ = err.flush();
            }
            return Ok(String::new());
        }
        if let Some(host_rc) = self.host.clone()
            && crate::harness::has_incrblob_channel(&host_rc, chan)
        {
            // (a blob write runs the pre-update hook, a Tcl script)
            let _scope = crate::harness::enter_interp_scope(self);
            return crate::harness::incrblob_puts(&host_rc, chan, msg, nonewline);
        }
        if let Some(ch) = self.channels.get_mut(chan) {
            let is_bin = ch.is_binary();
            match ch {
                OpenChannel::File { file, .. } => {
                    if is_bin {
                        let raw: Vec<u8> = msg.chars().map(|c| (c as u32 & 0xff) as u8).collect();
                        let _ = file.write_all(&raw);
                    } else {
                        let _ = file.write_all(msg.as_bytes());
                    }
                    if !nonewline {
                        let _ = file.write_all(b"\n");
                    }
                }
                OpenChannel::Pipe {
                    stdin: Some(sin), ..
                } => {
                    if is_bin {
                        let raw: Vec<u8> = msg.chars().map(|c| (c as u32 & 0xff) as u8).collect();
                        let _ = sin.write_all(&raw);
                    } else {
                        let _ = sin.write_all(msg.as_bytes());
                    }
                    if !nonewline {
                        let _ = sin.write_all(b"\n");
                    }
                    let _ = sin.flush();
                }
                OpenChannel::Pipe { stdin: None, .. } => {}
            }
        }
        Ok(String::new())
    }

    fn cmd_flush(&mut self, args: &[String]) -> TclResult<String> {
        let chan = args.first().map_or("stdout", String::as_str);
        if chan == "stdout" {
            if self.subprocess_mode {
                let _ = std::io::stdout().flush();
            }
            return Ok(String::new());
        }
        if chan == "stderr" {
            if self.subprocess_mode {
                let _ = std::io::stderr().flush();
            }
            return Ok(String::new());
        }
        if let Some(host_rc) = self.host.clone()
            && crate::harness::has_incrblob_channel(&host_rc, chan)
        {
            { let _scope = crate::harness::enter_interp_scope(self); crate::harness::incrblob_flush(&host_rc, chan) }?;
            return Ok(String::new());
        }
        if let Some(ch) = self.channels.get_mut(chan) {
            match ch {
                OpenChannel::File { file, .. } => {
                    let _ = file.flush();
                }
                OpenChannel::Pipe {
                    stdin: Some(sin), ..
                } => {
                    let _ = sin.flush();
                }
                OpenChannel::Pipe { stdin: None, .. } => {}
            }
        }
        Ok(String::new())
    }

    fn cmd_gets(&mut self, args: &[String]) -> TclResult<String> {
        if args.is_empty() {
            return Err(TclControl::Error("wrong # args to gets".to_string()));
        }
        let chan = args[0].as_str();
        if let Some(host_rc) = self.host.clone()
            && crate::harness::has_incrblob_channel(&host_rc, chan)
        {
            let (line, at_eof) = { let _scope = crate::harness::enter_interp_scope(self); crate::harness::incrblob_gets(&host_rc, chan) }?;
            return match args.get(1) {
                Some(var) => {
                    let n = if at_eof && line.is_empty() { -1 } else { line.chars().count() as i64 };
                    self.set_var(var, line).map_err(TclControl::Error)?;
                    Ok(n.to_string())
                }
                None => Ok(line),
            };
        }
        let mut content = String::new();
        let mut hit_eof = false;
        let mut would_block = false;

        if chan == "stdin" {
            if self.subprocess_mode {
                let stdin = std::io::stdin();
                let mut lock = stdin.lock();
                let mut line = String::new();
                match lock.read_line(&mut line) {
                    Ok(0) | Err(_) => {
                        self.stdin_eof = true;
                        hit_eof = true;
                    }
                    Ok(_) => {
                        if line.ends_with("\r\n") {
                            line.truncate(line.len() - 2);
                        } else if line.ends_with('\n') {
                            line.pop();
                        }
                        content = line;
                    }
                }
            } else {
                self.stdin_eof = true;
                hit_eof = true;
            }
        } else if let Some(ch) = self.channels.get_mut(chan) {
            match ch {
                OpenChannel::File { file, eof, .. } => {
                    let mut byte = [0u8; 1];
                    let mut buf = Vec::new();
                    let mut read_any = false;
                    while let Ok(1) = file.read(&mut byte) {
                        read_any = true;
                        if byte[0] == b'\n' {
                            break;
                        }
                        if byte[0] != b'\r' {
                            buf.push(byte[0]);
                        }
                    }
                    if !read_any {
                        *eof = true;
                        hit_eof = true;
                    } else {
                        content = String::from_utf8_lossy(&buf).into_owned();
                    }
                }
                OpenChannel::Pipe {
                    stdout: Some(sout),
                    blocking,
                    eof,
                    ..
                } => {
                    let (line, ended, pending) = sout.read_line(*blocking);
                    *eof = ended;
                    hit_eof = ended;
                    would_block = pending;
                    let line = line.strip_suffix(b"\r\n").or_else(|| line.strip_suffix(b"\n")).unwrap_or(&line);
                    content = String::from_utf8_lossy(line).into_owned();
                }
                OpenChannel::Pipe {
                    stdout: None, eof, ..
                } => {
                    *eof = true;
                    hit_eof = true;
                }
            }
        }

        if let Some(var) = args.get(1) {
            if hit_eof || would_block {
                self.set_var(var, String::new())
                    .map_err(TclControl::Error)?;
                Ok("-1".to_string())
            } else {
                let len = content.chars().count();
                self.set_var(var, content).map_err(TclControl::Error)?;
                Ok(len.to_string())
            }
        } else {
            Ok(content)
        }
    }

    fn cmd_eof(&mut self, args: &[String]) -> TclResult<String> {
        let Some(chan) = args.first().map(String::as_str) else {
            return Err(TclControl::Error("wrong # args to eof".to_string()));
        };
        if chan == "stdin" {
            return Ok(if self.stdin_eof { "1" } else { "0" }.to_string());
        }
        if let Some(ref host_rc) = self.host
            && crate::harness::has_incrblob_channel(host_rc, chan)
        {
            return Ok(if crate::harness::incrblob_eof(host_rc, chan) {
                "1"
            } else {
                "0"
            }
            .to_string());
        }
        if let Some(ch) = self.channels.get(chan) {
            return Ok(if ch.is_eof() { "1" } else { "0" }.to_string());
        }
        Ok("0".to_string())
    }

    fn cmd_read(&mut self, args: &[String]) -> TclResult<String> {
        let mut i = 0;
        let mut nonewline = false;
        if args.first().map(String::as_str) == Some("-nonewline") {
            nonewline = true;
            i += 1;
        }
        let Some(chan_id) = args.get(i) else {
            return Err(TclControl::Error("wrong # args to read".to_string()));
        };
        if let Some(host_rc) = self.host.clone()
            && crate::harness::has_incrblob_channel(&host_rc, chan_id)
        {
            return { let _scope = crate::harness::enter_interp_scope(self); crate::harness::incrblob_read(
                &host_rc,
                chan_id,
                args.get(i + 1).map(String::as_str),
                nonewline,
            ) };
        }
        let mut buf = Vec::new();
        let mut is_binary = false;
        if let Some(ch) = self.channels.get_mut(chan_id) {
            is_binary = ch.is_binary();
            match ch {
                OpenChannel::File { file, eof, .. } => {
                    if let Some(n_str) = args.get(i + 1) {
                        let n = parse_tcl_int(n_str).unwrap_or(0).max(0) as usize;
                        buf.resize(n, 0);
                        let k = file.read(&mut buf).unwrap_or(0);
                        if k < n {
                            *eof = true;
                        }
                        buf.truncate(k);
                    } else {
                        let _ = file.read_to_end(&mut buf);
                        *eof = true;
                    }
                }
                OpenChannel::Pipe {
                    stdout: Some(sout),
                    blocking,
                    eof,
                    ..
                } => {
                    let count = args.get(i + 1).map(|s| parse_tcl_int(s).unwrap_or(0).max(0) as usize);
                    (buf, *eof) = sout.read_bytes(count, *blocking);
                }
                OpenChannel::Pipe {
                    stdout: None, eof, ..
                } => {
                    *eof = true;
                }
            }
        }
        let mut s = if is_binary {
            buf.into_iter().map(char::from).collect()
        } else {
            String::from_utf8_lossy(&buf).into_owned()
        };
        if nonewline && s.ends_with('\n') {
            s.pop();
        }
        if is_binary {
            self.last_result_is_bytearray = true;
        }
        Ok(s)
    }

    pub(crate) fn cmd_close(&mut self, args: &[String]) -> TclResult<String> {
        if let Some(id) = args.first() {
            if let Some(host_rc) = self.host.clone()
                && crate::harness::has_incrblob_channel(&host_rc, id)
            {
                return { let _scope = crate::harness::enter_interp_scope(self); crate::harness::incrblob_close(&host_rc, id) };
            }
            if let Some(dir) = args.get(1) {
                if let Some(OpenChannel::Pipe { stdin, stdout, .. }) = self.channels.get_mut(id) {
                    if dir.starts_with('w') {
                        drop(stdin.take());
                        return Ok(String::new());
                    } else if dir.starts_with('r') {
                        drop(stdout.take());
                        self.readable_events.retain(|(channel, _)| channel != id);
                        return Ok(String::new());
                    }
                }
                return Err(TclControl::Error(format!(
                    "bad direction \"{dir}\": must be \"read\" or \"write\""
                )));
            }
            if let Some(mut ch) = self.channels.remove(id) {
                self.readable_events.retain(|(channel, _)| channel != id);
                if let Some((child_pid, status)) = ch.close_bounded() {
                    #[cfg(unix)]
                    let signal = {
                        use std::os::unix::process::ExitStatusExt;
                        status.signal()
                    };
                    #[cfg(not(unix))]
                    let signal: Option<i32> = None;
                    if let Some(sig) = signal {
                        let err_code = format_list(&[
                            "CHILDKILLED".to_string(),
                            child_pid.to_string(),
                            tcl_signal_name(sig),
                            tcl_signal_msg(sig).to_string(),
                        ]);
                        self.frames[0]
                            .vars
                            .insert("errorCode".to_string(), VarSlot::Scalar(err_code.into()));
                        return Err(TclControl::Error(format!(
                            "child killed: {}",
                            tcl_signal_msg(sig)
                        )));
                    } else if !status.success() {
                        if let Some(code) = status.code() {
                            let err_code = format!("CHILDSTATUS {child_pid} {code}");
                            self.frames[0]
                                .vars
                                .insert("errorCode".to_string(), VarSlot::Scalar(err_code.into()));
                        }
                        return Err(TclControl::Error(
                            "child process exited abnormally".to_string(),
                        ));
                    }
                }
            } else if !matches!(id.as_str(), "stdin" | "stdout" | "stderr") {
                return Err(TclControl::Error(format!("can not find channel named \"{id}\"")));
            }
        } else {
            return Err(TclControl::Error("wrong # args: should be \"close channelId ?direction?\"".to_owned()));
        }
        Ok(String::new())
    }

    fn cmd_seek(&mut self, args: &[String]) -> TclResult<String> {
        if args.len() >= 2 {
            if let Some(host_rc) = self.host.clone()
                && crate::harness::has_incrblob_channel(&host_rc, &args[0])
            {
                return { let _scope = crate::harness::enter_interp_scope(self); crate::harness::incrblob_seek(&host_rc, &args[0], &args[1..]) };
            }
            if let Some(OpenChannel::File { file, eof, .. }) = self.channels.get_mut(&args[0]) {
                let off = parse_tcl_int(&args[1]).unwrap_or(0);
                let pos = match args.get(2).map_or("start", String::as_str) {
                    "current" => SeekFrom::Current(off),
                    "end" => SeekFrom::End(off),
                    _ => SeekFrom::Start(off.max(0) as u64),
                };
                let _ = file.seek(pos);
                *eof = false;
            }
        }
        Ok(String::new())
    }

    /// Tcl's `chan`: `chan truncate channelId ?length?`, and the subcommands that are the
    /// channel commands under another name.
    fn cmd_chan(&mut self, args: &[String]) -> TclResult<String> {
        let Some(sub) = args.first() else {
            return Err(TclControl::Error(
                "wrong # args: should be \"chan subcommand ?arg ...?\"".to_string(),
            ));
        };
        let rest = &args[1..];
        match sub.as_str() {
            "truncate" => {
                let Some(id) = rest.first() else {
                    return Err(TclControl::Error(
                        "wrong # args: should be \"chan truncate channelId ?length?\"".to_string(),
                    ));
                };
                let Some(OpenChannel::File { file, .. }) = self.channels.get_mut(id) else {
                    return Err(TclControl::Error(format!("can not find channel named \"{id}\"")));
                };
                let len = match rest.get(1) {
                    Some(v) => parse_tcl_int(v).map_or(0, |n| n.max(0) as u64),
                    None => file.stream_position().unwrap_or(0),
                };
                let _ = file.flush();
                file.set_len(len).map_err(|e| {
                    TclControl::Error(format!("error during truncate on \"{id}\": {e}"))
                })?;
                Ok(String::new())
            }
            "close" => self.cmd_close(rest),
            "configure" => self.cmd_fconfigure(rest),
            "eof" => self.cmd_eof(rest),
            "flush" => self.cmd_flush(rest),
            "gets" => self.cmd_gets(rest),
            "puts" => self.cmd_puts(rest),
            "read" => self.cmd_read(rest),
            "seek" => self.cmd_seek(rest),
            "tell" => self.cmd_tell(rest),
            _ => Err(TclControl::Error(format!(
                "unknown or ambiguous subcommand \"{sub}\": must be close, configure, eof, flush, gets, puts, read, seek, tell, or truncate"
            ))),
        }
    }

    fn cmd_tell(&mut self, args: &[String]) -> TclResult<String> {
        if let Some(id) = args.first() {
            if let Some(ref host_rc) = self.host
                && crate::harness::has_incrblob_channel(host_rc, id)
            {
                return crate::harness::incrblob_tell(host_rc, id);
            }
            if let Some(OpenChannel::File { file, .. }) = self.channels.get_mut(id)
                && let Ok(pos) = file.stream_position()
            {
                return Ok(pos.to_string());
            }
        }
        Ok("0".to_string())
    }

    fn cmd_after(&mut self, args: &[String]) -> TclResult<String> {
        match args {
            [sub, tail @ ..] if sub == "cancel" && !tail.is_empty() => {
                let target = tail.join(" ");
                if let Some(index) = self.timers.iter().position(|timer| {
                    target == format!("after#{}", timer.id) || target == timer.script
                }) {
                    self.timers.remove(index);
                }
                Ok(String::new())
            }
            [sub, script @ ..] if sub == "idle" && !script.is_empty() => {
                let id = self.next_timer_id;
                self.next_timer_id += 1;
                self.timers.push(TimerEvent {
                    id,
                    due: Instant::now(),
                    script: script.join(" "),
                });
                Ok(format!("after#{id}"))
            }
            [delay, script @ ..] => {
                let millis = parse_tcl_int(delay).ok_or_else(|| {
                    TclControl::Error(format!("bad argument \"{delay}\": expected a timer delay"))
                })?;
                let delay = Duration::from_millis(millis.max(0) as u64);
                if script.is_empty() {
                    std::thread::sleep(delay);
                    return Ok(String::new());
                }
                let due = Instant::now().checked_add(delay).ok_or_else(|| {
                    TclControl::Error("timer delay is too large".to_owned())
                })?;
                let id = self.next_timer_id;
                self.next_timer_id += 1;
                self.timers.push(TimerEvent { id, due, script: script.join(" ") });
                Ok(format!("after#{id}"))
            }
            [] => Err(TclControl::Error("wrong # args: should be \"after option ?arg ...?\"".to_owned())),
        }
    }

    fn signal_variable_write(&mut self, name: &str, element: Option<&str>) {
        for watch in &mut self.variable_watches {
            if name == watch.name && watch.element.as_deref().is_none_or(|key| {
                element.is_none_or(|changed| changed == key)
            }) {
                watch.fired = true;
            }
        }
    }

    fn cmd_fileevent(&mut self, args: &[String]) -> TclResult<String> {
        let ([channel, event] | [channel, event, _]) = args else {
            return Err(TclControl::Error(
                "wrong # args: should be \"fileevent channelId event ?script?\"".to_owned(),
            ));
        };
        if event != "readable" {
            return Ok(String::new());
        }
        let old = self.readable_events.iter().position(|(id, _)| id == channel);
        let Some(script) = args.get(2) else {
            return Ok(old.map(|i| self.readable_events[i].1.clone()).unwrap_or_default());
        };
        if let Some(i) = old {
            self.readable_events.remove(i);
        }
        if !script.is_empty()
            && let Some(OpenChannel::Pipe { stdout, .. }) = self.channels.get_mut(channel)
        {
            *stdout = stdout.take().map(PipeOutput::into_async);
            self.readable_events.push((channel.clone(), script.clone()));
        }
        Ok(String::new())
    }

    fn next_readable_event(&mut self) -> Option<(String, String)> {
        for (channel, script) in &self.readable_events {
            if let Some(OpenChannel::Pipe { stdout: Some(PipeOutput::Async(reader)), .. }) =
                self.channels.get_mut(channel)
                && reader.readable()
            {
                return Some((channel.clone(), script.clone()));
            }
        }
        None
    }

    pub(crate) fn spawn_sql_thread(
        &mut self,
        variable: String,
        script: String,
        sqlite_test_dir: PathBuf,
        source_roots: Vec<PathBuf>,
        pending_byte: u64,
        shared_ptrs: std::sync::Arc<std::sync::Mutex<crate::harness::SharedDbPtrs>>,
    ) -> TclResult<String> {
        let cwd = self.cwd.clone();
        let (send, result) = mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("sqlite-tcl-worker".to_owned())
            .spawn(move || {
                let host = crate::harness::SqliteTestHost::new_worker_shared(
                    "sqlthread", sqlite_test_dir, source_roots, shared_ptrs,
                );
                // sqlite3PendingByte is one global of the process (sqliteInt.h): a worker
                // thread's connections use the value the spawning interpreter has set
                let _ = crate::harness::set_pending_byte_str(&host, &pending_byte.to_string());
                let mut worker = TclInterp::new(cwd, Some(host));
                let output = worker.eval(&script);
                drop(worker);
                let _ = send.send(output);
            })
            .map_err(|error| TclControl::Error(error.to_string()))?;
        self.sql_threads.push(SqlThreadJob { variable, result });
        Ok(String::new())
    }

    fn next_sql_thread_event(&mut self) -> Option<(String, TclResult<String>)> {
        for (index, job) in self.sql_threads.iter().enumerate() {
            let result = match job.result.try_recv() {
                Ok(result) => result,
                Err(TryRecvError::Empty) => continue,
                Err(TryRecvError::Disconnected) => {
                    Err(TclControl::Error("SQL worker terminated without a result".to_owned()))
                }
            };
            return Some((self.sql_threads.remove(index).variable, result));
        }
        None
    }

    fn dispatch_ready_event(&mut self) -> bool {
        let now = Instant::now();
        let timer = self.timers.iter().enumerate()
            .filter(|(_, timer)| timer.due <= now)
            .min_by_key(|(_, timer)| (timer.due, timer.id))
            .map(|(index, _)| index);
        let (channel, script) = if let Some(index) = timer {
            (None, self.timers.remove(index).script)
        } else if let Some((variable, result)) = self.next_sql_thread_event() {
            let saved_frame = std::mem::replace(&mut self.current_frame, 0);
            let value = result.unwrap_or_else(|error| {
                let value = error.err_msg();
                let _ = self.eval(&format_list(&["bgerror", &value]));
                value
            });
            let _ = self.set_var(&variable, value);
            self.current_frame = saved_frame;
            return true;
        } else if let Some((channel, script)) = self.next_readable_event() {
            (Some(channel), script)
        } else {
            return false;
        };
        let saved_frame = std::mem::replace(&mut self.current_frame, 0);
        if let Err(error) = self.eval(&script) {
            if let Some(channel) = channel {
                self.readable_events.retain(|(id, _)| *id != channel);
            }
            let _ = self.eval(&format_list(&["bgerror", &error.err_msg()]));
        }
        self.current_frame = saved_frame;
        true
    }

    fn cmd_update(&mut self, args: &[String]) -> TclResult<String> {
        match args {
            [] => while self.dispatch_ready_event() {},
            [flag] if flag == "idletasks" => {},
            _ => return Err(TclControl::Error("wrong # args: should be \"update ?idletasks?\"".to_owned())),
        }
        Ok(String::new())
    }

    fn cmd_vwait(&mut self, args: &[String]) -> TclResult<String> {
        let [variable] = args else {
            return Err(TclControl::Error("wrong # args: should be \"vwait name\"".to_owned()));
        };
        let (_, name, element) = self.parse_var_ref(variable);
        let index = self.variable_watches.len();
        self.variable_watches.push(VariableWatch {
            name: name.to_owned(),
            element: element.map(str::to_owned),
            fired: false,
        });
        let result = loop {
            if self.variable_watches[index].fired {
                break Ok(String::new());
            }
            if self.dispatch_ready_event() {
                continue;
            }
            let now = Instant::now();
            let timer = self.timers.iter().map(|timer| timer.due.saturating_duration_since(now)).min();
            if !self.readable_events.is_empty() || !self.sql_threads.is_empty() {
                let poll_delay = Duration::from_millis(4);
                std::thread::sleep(timer.map_or(poll_delay, |delay| delay.min(poll_delay)));
            } else if let Some(delay) = timer {
                std::thread::sleep(delay);
            } else {
                break Err(TclControl::Error(format!("can't wait for variable \"{variable}\": would wait forever")));
            }
        };
        self.variable_watches.pop();
        result
    }

    fn cmd_exec(&mut self, args: &[String]) -> TclResult<String> {
        if args.is_empty() {
            return Err(TclControl::Error("wrong # args to exec".to_string()));
        }
        if args.last().map(String::as_str) == Some("&") {
            let cmd_args = &args[..args.len() - 1];
            if cmd_args.is_empty() {
                return Err(TclControl::Error("wrong # args to exec".to_string()));
            }
            let child = Command::new(&cmd_args[0])
                .args(&cmd_args[1..])
                .current_dir(&self.cwd)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| TclControl::Error(e.to_string()))?;
            let pid = child.id().to_string();
            self.bg_children.push(child);
            return Ok(pid);
        }
        self.exec_with_redirections(args)
    }

    /// Tcl `exec` with its leading switches (-keepnewline, -ignorestderr, --) and I/O
    /// redirections (<, <<, >, >>, 2>, 2>>, 2>@1, >@chan, 2>@chan, >&), its result built as
    /// TclCleanupChildren() does.
    fn exec_with_redirections(&mut self, args: &[String]) -> TclResult<String> {
        let mut i = 0;
        let mut keep_newline = false;
        let mut ignore_stderr = false;
        while i < args.len() && args[i].starts_with('-') {
            match args[i].as_str() {
                "-keepnewline" => keep_newline = true,
                "-ignorestderr" => ignore_stderr = true,
                "--" => {
                    i += 1;
                    break;
                }
                _ => break,
            }
            i += 1;
        }
        let rest = &args[i..];
        let mut words: Vec<String> = Vec::new();
        let mut stdin_data: Option<Vec<u8>> = None;
        let mut stdin_inherit = false;
        let mut stdout_file: Option<(String, bool)> = None;
        let mut stderr_file: Option<(String, bool)> = None;
        let mut stdout_chan: Option<String> = None;
        let mut stderr_chan: Option<String> = None;
        let mut stderr_to_stdout = false;
        let mut j = 0;
        // (the target of a redirection is the rest of its word, or the next word)
        let target = |j: &mut usize, op_len: usize| -> Option<String> {
            let word = &rest[*j];
            if word.len() > op_len {
                Some(word[op_len..].to_owned())
            } else {
                *j += 1;
                rest.get(*j).cloned()
            }
        };
        while j < rest.len() {
            let w = rest[j].as_str();
            if w == "|" {
                return Err(TclControl::Error("exec pipelines are not supported".to_owned()));
            } else if w.starts_with("<@") {
                let Some(ch) = target(&mut j, 2) else { return Err(TclControl::Error("can't specify \"<@\" as last word in command".to_owned())) };
                if ch == "stdin" {
                    stdin_inherit = true;
                }
            } else if w.starts_with("<<") {
                let Some(v) = target(&mut j, 2) else { return Err(TclControl::Error("can't specify \"<<\" as last word in command".to_owned())) };
                stdin_data = Some(v.into_bytes());
            } else if w.starts_with('<') {
                let Some(f) = target(&mut j, 1) else { return Err(TclControl::Error("can't specify \"<\" as last word in command".to_owned())) };
                match std::fs::read(self.resolve_path(&f)) {
                    Ok(data) => stdin_data = Some(data),
                    Err(_) => return Err(TclControl::Error(format!("couldn't read file \"{f}\": no such file or directory"))),
                }
            } else if w == "2>@1" {
                stderr_to_stdout = true;
            } else if w.starts_with("2>@") {
                stderr_chan = Some(target(&mut j, 3).ok_or_else(|| TclControl::Error(format!("can't specify \"{w}\" as last word in command")))?);
            } else if w.starts_with(">@") {
                stdout_chan = Some(target(&mut j, 2).ok_or_else(|| TclControl::Error(format!("can't specify \"{w}\" as last word in command")))?);
            } else if w.starts_with("2>>") {
                let f = target(&mut j, 3).ok_or_else(|| TclControl::Error(format!("can't specify \"{w}\" as last word in command")))?;
                stderr_file = Some((f, true));
            } else if w.starts_with("2>") {
                let f = target(&mut j, 2).ok_or_else(|| TclControl::Error(format!("can't specify \"{w}\" as last word in command")))?;
                stderr_file = Some((f, false));
            } else if w.starts_with(">&") {
                let f = target(&mut j, 2).ok_or_else(|| TclControl::Error(format!("can't specify \"{w}\" as last word in command")))?;
                stdout_file = Some((f, false));
                stderr_to_stdout = true;
            } else if w.starts_with(">>") {
                let f = target(&mut j, 2).ok_or_else(|| TclControl::Error(format!("can't specify \"{w}\" as last word in command")))?;
                stdout_file = Some((f, true));
            } else if w.starts_with('>') {
                let f = target(&mut j, 1).ok_or_else(|| TclControl::Error(format!("can't specify \"{w}\" as last word in command")))?;
                stdout_file = Some((f, false));
            } else {
                words.push(rest[j].clone());
            }
            j += 1;
        }
        let Some((prog, prog_args)) = words.split_first() else {
            return Err(TclControl::Error("wrong # args: should be \"exec ?-option ...? arg ?arg ...?\"".to_owned()));
        };
        let mut cmd = Command::new(prog);
        cmd.args(prog_args).current_dir(&self.cwd);
        if stdin_data.is_some() {
            cmd.stdin(Stdio::piped());
        } else if stdin_inherit {
            cmd.stdin(Stdio::inherit());
        } else {
            cmd.stdin(Stdio::null());
        }
        let inherit_stdout = self.subprocess_mode && stdout_chan.as_deref() == Some("stdout");
        let inherit_stderr = self.subprocess_mode && stderr_chan.as_deref() == Some("stderr");
        let mut merged_rx: Option<std::io::PipeReader> = None;
        if stderr_to_stdout && !inherit_stdout && !inherit_stderr {
            let (rx, tx) = std::io::pipe().map_err(|e| TclControl::Error(e.to_string()))?;
            let tx_err = tx.try_clone().map_err(|e| TclControl::Error(e.to_string()))?;
            cmd.stdout(Stdio::from(tx)).stderr(Stdio::from(tx_err));
            merged_rx = Some(rx);
        } else {
            if inherit_stdout {
                cmd.stdout(Stdio::inherit());
                stdout_chan = None;
            } else {
                cmd.stdout(Stdio::piped());
            }
            if inherit_stderr {
                cmd.stderr(Stdio::inherit());
                stderr_chan = None;
            } else {
                cmd.stderr(Stdio::piped());
            }
        }
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => return Err(TclControl::Error(format!("couldn't execute \"{prog}\": {e}"))),
        };
        drop(cmd);
        let child_pid = child.id();
        if let Some(mut rx) = merged_rx {
            let writer = if let Some(data) = stdin_data
                && let Some(mut stdin) = child.stdin.take()
            {
                Some(std::thread::spawn(move || {
                    use std::io::Write as _;
                    let _ = stdin.write_all(&data);
                }))
            } else {
                None
            };
            let mut merged = Vec::new();
            let _ = rx.read_to_end(&mut merged);
            if let Some(w) = writer {
                let _ = w.join();
            }
            let output = child.wait().map(|status| std::process::Output {
                status,
                stdout: merged,
                stderr: Vec::new(),
            });
            return self.finish_exec(
                child_pid,
                output,
                keep_newline,
                ignore_stderr,
                stdout_file,
                stderr_file,
                stdout_chan,
                stderr_chan,
                false,
            );
        }
        if let Some(data) = stdin_data
            && let Some(mut stdin) = child.stdin.take()
        {
            let writer = std::thread::spawn(move || {
                use std::io::Write as _;
                let _ = stdin.write_all(&data);
            });
            let output = child.wait_with_output();
            let _ = writer.join();
            return self.finish_exec(child_pid, output, keep_newline, ignore_stderr, stdout_file, stderr_file, stdout_chan, stderr_chan, stderr_to_stdout);
        }
        let output = child.wait_with_output();
        self.finish_exec(child_pid, output, keep_newline, ignore_stderr, stdout_file, stderr_file, stdout_chan, stderr_chan, stderr_to_stdout)
    }

    /// Writes `data` to the open Tcl channel `chan` (`>@chan`, `2>@chan`): the interpreter's
    /// stdout / stderr, or a file channel.
    fn write_to_channel(&mut self, chan: &str, data: &[u8]) {
        match chan {
            "stdout" | "stderr" => {
                // (puts to the standard channels only reaches them in subprocess mode)
                if self.subprocess_mode {
                    if chan == "stdout" {
                        let _ = std::io::stdout().write_all(data);
                        let _ = std::io::stdout().flush();
                    } else {
                        let _ = std::io::stderr().write_all(data);
                    }
                }
            }
            _ => {
                if let Some(OpenChannel::File { file, .. }) = self.channels.get_mut(chan) {
                    let _ = file.write_all(data);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_exec(
        &mut self,
        child_pid: u32,
        output: std::io::Result<std::process::Output>,
        keep_newline: bool,
        ignore_stderr: bool,
        stdout_file: Option<(String, bool)>,
        stderr_file: Option<(String, bool)>,
        stdout_chan: Option<String>,
        stderr_chan: Option<String>,
        stderr_to_stdout: bool,
    ) -> TclResult<String> {
        let output = output.map_err(|e| TclControl::Error(e.to_string()))?;
        let write_to = |this: &Self, file: &(String, bool), data: &[u8]| {
            use std::io::Write as _;
            let path = this.resolve_path(&file.0);
            let f = if file.1 {
                std::fs::OpenOptions::new().append(true).create(true).open(path)
            } else {
                std::fs::File::create(path)
            };
            if let Ok(mut f) = f {
                let _ = f.write_all(data);
            }
        };
        let mut out = output.stdout.clone();
        let mut err = output.stderr.clone();
        if stderr_to_stdout {
            // (the two streams interleave in C; the harness appends stderr after stdout)
            out.extend_from_slice(&err);
            err.clear();
        }
        if let Some(f) = &stdout_file {
            write_to(self, f, &out);
            out.clear();
        }
        if let Some(f) = &stderr_file {
            write_to(self, f, &err);
            err.clear();
        }
        if let Some(chan) = &stdout_chan {
            self.write_to_channel(chan, &out);
            out.clear();
        }
        if let Some(chan) = &stderr_chan {
            self.write_to_channel(chan, &err);
            err.clear();
        }
        // (the pipe and the error file are read with -translation auto: CR LF and a lone CR
        // become LF)
        let out = tcl_auto_translate(&out);
        let err = tcl_auto_translate(&err);
        // TclCleanupChildren: the result is stdout, then the standard error output; an abnormal
        // exit without error output adds "child process exited abnormally"
        let mut result = String::from_utf8_lossy(&out).into_owned();
        let abnormal = !output.status.success();
        let has_err = !err.is_empty() && !ignore_stderr;
        if has_err {
            result.push_str(&String::from_utf8_lossy(&err));
        }
        if !keep_newline && result.ends_with('\n') {
            result.pop();
        }
        // (TclCleanupChildren: a child killed by a signal reports "child killed: " and
        // Tcl_SignalMsg(); a nonzero exit without error output "child process exited abnormally")
        #[cfg(unix)]
        let signal = {
            use std::os::unix::process::ExitStatusExt;
            output.status.signal()
        };
        #[cfg(not(unix))]
        let signal: Option<i32> = None;
        if let Some(signal) = signal {
            let err_code = format_list(&[
                "CHILDKILLED".to_string(),
                child_pid.to_string(),
                tcl_signal_name(signal),
                tcl_signal_msg(signal).to_string(),
            ]);
            self.frames[0]
                .vars
                .insert("errorCode".to_string(), VarSlot::Scalar(err_code.into()));
            if !result.is_empty() {
                result.push('\n');
            }
            result.push_str("child killed: ");
            result.push_str(tcl_signal_msg(signal));
        } else if abnormal {
            if let Some(exit_code) = output.status.code() {
                let err_code = format!("CHILDSTATUS {child_pid} {exit_code}");
                self.frames[0]
                    .vars
                    .insert("errorCode".to_string(), VarSlot::Scalar(err_code.into()));
            }
            if !has_err {
                if !result.is_empty() {
                    result.push('\n');
                }
                result.push_str("child process exited abnormally");
            }
        }
        if abnormal || has_err {
            Err(TclControl::Error(result))
        } else {
            Ok(result)
        }
    }

    fn cmd_exit(&mut self, args: &[String]) -> TclResult<String> {
        let code = args.first().and_then(|s| parse_tcl_int(s)).unwrap_or(0) as i32;
        if self.subprocess_mode {
            self.channels.clear();
            self.kill_bg_children();
            if let Some(ref host_rc) = self.host {
                crate::harness::close_all_host_connections(host_rc);
            }
            let _ = std::io::stdout().flush();
            let _ = std::io::stderr().flush();
            std::process::exit(code);
        }
        Err(TclControl::FinishTest)
    }

    fn cmd_time(&mut self, args: &[String]) -> TclResult<String> {
        if args.is_empty() {
            return Err(TclControl::Error("wrong # args to time".to_string()));
        }
        let count = args
            .get(1)
            .and_then(|s| parse_tcl_int(s))
            .unwrap_or(1)
            .max(1);
        let t0 = Instant::now();
        for _ in 0..count {
            self.eval(&args[0])?;
        }
        let micros = t0.elapsed().as_micros() as u64 / (count as u64);
        Ok(format!("{micros} microseconds per iteration"))
    }

    fn cmd_clock(&mut self, args: &[String]) -> TclResult<String> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        match args.first().map_or("seconds", String::as_str) {
            "seconds" => Ok(now.as_secs().to_string()),
            "milliseconds" => Ok(now.as_millis().to_string()),
            "microseconds" | "clicks" => Ok(now.as_micros().to_string()),
            _ => Ok("0".to_string()),
        }
    }

    fn cmd_namespace(&mut self, args: &[String]) -> TclResult<String> {
        match args.first().map_or("", String::as_str) {
            "eval" if args.len() >= 3 => {
                let script = args[2..].join(" ");
                let name = args[1].strip_prefix("::").unwrap_or(&args[1]);
                let qualified = match self.namespace_stack.last() {
                    Some(outer) if !args[1].starts_with("::") && !name.is_empty() => format!("{outer}::{name}"),
                    _ => name.to_owned(),
                };
                self.namespace_stack.push(qualified);
                let result = self.eval(&script);
                self.namespace_stack.pop();
                result
            }
            "current" => Ok("::".to_string()),
            // namespace code SCRIPT: "::namespace inscope <current> SCRIPT"
            "code" if args.len() == 2 => Ok(crate::list::format_list(&[
                "::namespace".to_owned(),
                "inscope".to_owned(),
                "::".to_owned(),
                args[1].clone(),
            ])),
            // namespace inscope NS SCRIPT ?ARG ...?: SCRIPT with the extra args appended as
            // list elements, run in NS (only the global namespace exists here)
            "inscope" if args.len() >= 3 => {
                let mut script = args[2].clone();
                if args.len() > 3 {
                    script.push(' ');
                    script.push_str(&crate::list::format_list(&args[3..]));
                }
                self.eval(&script)
            }
            _ => Ok(String::new()),
        }
    }
}

/// Finds the matching `]` for `[` at `src[start_idx]`, honoring nested braces, quotes, and brackets.
fn find_matching_bracket(src: &str, start_idx: usize) -> Result<usize, String> {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut i = start_idx + 1;
    let mut cmd_start = true;

    while i < len {
        // Skip command whitespace
        while i < len && (bytes[i] == b' ' || bytes[i] == b'\t' || bytes[i] == b'\r') {
            i += 1;
        }
        if i >= len {
            break;
        }
        if bytes[i] == b']' {
            return Ok(i);
        }
        if bytes[i] == b'\n' || bytes[i] == b';' {
            cmd_start = true;
            i += 1;
            continue;
        }
        if cmd_start && bytes[i] == b'#' {
            while i < len {
                if bytes[i] == b'\\' && i + 1 < len {
                    i += 2;
                } else if bytes[i] == b'\n' {
                    i += 1;
                    break;
                } else {
                    i += 1;
                }
            }
            cmd_start = true;
            continue;
        }
        cmd_start = false;

        if bytes[i] == b'{' {
            let mut depth = 1usize;
            i += 1;
            while i < len && depth > 0 {
                if bytes[i] == b'\\' && i + 1 < len {
                    i += 2;
                    continue;
                }
                if bytes[i] == b'{' {
                    depth += 1;
                } else if bytes[i] == b'}' {
                    depth -= 1;
                }
                i += 1;
            }
        } else if bytes[i] == b'"' {
            i += 1;
            while i < len && bytes[i] != b'"' {
                if bytes[i] == b'\\' && i + 1 < len {
                    i += 2;
                } else if bytes[i] == b'[' {
                    i = find_matching_bracket(src, i)? + 1;
                } else {
                    i += 1;
                }
            }
            if i < len {
                i += 1;
            }
        } else {
            while i < len && !is_tcl_list_space(bytes[i]) && bytes[i] != b';' && bytes[i] != b']' {
                if bytes[i] == b'\\' && i + 1 < len {
                    i += 2;
                } else if bytes[i] == b'[' {
                    i = find_matching_bracket(src, i)? + 1;
                } else {
                    i += 1;
                }
            }
        }
    }

    Err("missing close-bracket".to_string())
}

/// Parses TCL index expressions (`0`, `end`, `end-1`, `end+1`, `2+1`, `5-2`).
pub fn parse_tcl_index(spec: &str, len: usize) -> Result<i64, String> {
    let t = spec.trim();
    if t == "end" {
        return Ok((len as i64) - 1);
    }
    if let Some(rest) = t.strip_prefix("end-") {
        let off = parse_tcl_int(rest).ok_or_else(|| format!("bad index \"{spec}\""))?;
        return Ok((len as i64) - 1 - off);
    }
    if let Some(rest) = t.strip_prefix("end+") {
        let off = parse_tcl_int(rest).ok_or_else(|| format!("bad index \"{spec}\""))?;
        return Ok((len as i64) - 1 + off);
    }
    if let Some(i) = parse_tcl_int(t) {
        return Ok(i);
    }
    if let Some(plus) = t.get(1..).and_then(|s| s.find('+')).map(|p| p + 1) {
        let a = parse_tcl_int(&t[..plus]).ok_or_else(|| format!("bad index \"{spec}\""))?;
        let b = parse_tcl_int(&t[plus + 1..]).ok_or_else(|| format!("bad index \"{spec}\""))?;
        return Ok(a + b);
    }
    if let Some(minus) = t.get(1..).and_then(|s| s.find('-')).map(|p| p + 1) {
        let a = parse_tcl_int(&t[..minus]).ok_or_else(|| format!("bad index \"{spec}\""))?;
        let b = parse_tcl_int(&t[minus + 1..]).ok_or_else(|| format!("bad index \"{spec}\""))?;
        return Ok(a - b);
    }
    Err(format!("bad index \"{spec}\""))
}

/// Implements TCL `[format fmt arg1 arg2 ...]`.
fn tcl_format(fmt: &str, args: &[String]) -> Result<String, String> {
    let chars: Vec<char> = fmt.chars().collect();
    let mut i = 0usize;
    let mut arg_idx = 0usize;
    let mut out = String::with_capacity(fmt.len() + 16);

    while i < chars.len() {
        if chars[i] != '%' {
            out.push(chars[i]);
            i += 1;
            continue;
        }
        i += 1;
        if i < chars.len() && chars[i] == '%' {
            out.push('%');
            i += 1;
            continue;
        }

        let mut left_align = false;
        let mut zero_pad = false;
        let mut plus_sign = false;
        let mut space_sign = false;
        while i < chars.len() {
            match chars[i] {
                '-' => left_align = true,
                '0' => zero_pad = true,
                '+' => plus_sign = true,
                ' ' => space_sign = true,
                '#' => {}
                _ => break,
            }
            i += 1;
        }

        let width: Option<usize> = if i < chars.len() && chars[i] == '*' {
            i += 1;
            let w = args
                .get(arg_idx)
                .and_then(|s| parse_tcl_int(s.trim()))
                .unwrap_or(0);
            arg_idx += 1;
            if w < 0 {
                left_align = true;
            }
            Some(w.unsigned_abs() as usize)
        } else {
            let ws = i;
            while i < chars.len() && chars[i].is_ascii_digit() {
                i += 1;
            }
            if i > ws {
                chars[ws..i].iter().collect::<String>().parse().ok()
            } else {
                None
            }
        };

        let prec: Option<usize> = if i < chars.len() && chars[i] == '.' {
            i += 1;
            if i < chars.len() && chars[i] == '*' {
                i += 1;
                let p = args
                    .get(arg_idx)
                    .and_then(|s| parse_tcl_int(s.trim()))
                    .unwrap_or(0)
                    .max(0) as usize;
                arg_idx += 1;
                Some(p)
            } else {
                let ps = i;
                while i < chars.len() && chars[i].is_ascii_digit() {
                    i += 1;
                }
                Some(chars[ps..i].iter().collect::<String>().parse().unwrap_or(0))
            }
        } else {
            None
        };

        // Skip length modifiers `l`, `ll`, `w`, `h`
        while i < chars.len() && matches!(chars[i], 'l' | 'w' | 'h') {
            i += 1;
        }
        if i >= chars.len() {
            return Err("format string ended in middle of field specifier".to_string());
        }
        let spec = chars[i];
        i += 1;

        let raw_arg = args.get(arg_idx).map_or("", String::as_str);
        arg_idx += 1;

        let formatted = match spec {
            's' => {
                if let Some(p) = prec {
                    raw_arg.chars().take(p).collect::<String>()
                } else {
                    raw_arg.to_string()
                }
            }
            'c' => {
                let code = parse_tcl_int(raw_arg.trim()).unwrap_or(0) as u32;
                char::from_u32(code).unwrap_or('\0').to_string()
            }
            'd' | 'i' => {
                let v = parse_tcl_int(raw_arg.trim()).unwrap_or(0);
                let mut digits = v.unsigned_abs().to_string();
                if let Some(p) = prec {
                    while digits.len() < p {
                        digits.insert(0, '0');
                    }
                }
                if v < 0 {
                    format!("-{digits}")
                } else if plus_sign {
                    format!("+{digits}")
                } else if space_sign {
                    format!(" {digits}")
                } else {
                    digits
                }
            }
            'u' => {
                let v = parse_tcl_int(raw_arg.trim()).unwrap_or(0) as u64;
                v.to_string()
            }
            'x' | 'X' => {
                let v = parse_tcl_int(raw_arg.trim()).unwrap_or(0) as u64;
                let mut s = if spec == 'x' {
                    format!("{v:x}")
                } else {
                    format!("{v:X}")
                };
                if let Some(p) = prec {
                    while s.len() < p {
                        s.insert(0, '0');
                    }
                }
                s
            }
            'o' => {
                let v = parse_tcl_int(raw_arg.trim()).unwrap_or(0) as u64;
                if let Some(precision) = prec {
                    zero_pad = false;
                    format!("{v:0precision$o}")
                } else {
                    format!("{v:o}")
                }
            }
            'b' => {
                let v = parse_tcl_int(raw_arg.trim()).unwrap_or(0) as u64;
                if let Some(precision) = prec {
                    zero_pad = false;
                    format!("{v:0precision$b}")
                } else {
                    format!("{v:b}")
                }
            }
            'f' | 'F' => {
                let v = parse_tcl_float(raw_arg.trim()).unwrap_or(0.0);
                let p = prec.unwrap_or(6);
                format!("{v:.p$}")
            }
            'e' | 'E' => {
                let v = parse_tcl_float(raw_arg.trim()).unwrap_or(0.0);
                crate::expr::c_format_e(v, prec.unwrap_or(6), spec == 'E')
            }
            'g' | 'G' => {
                let v = parse_tcl_float(raw_arg.trim()).unwrap_or(0.0);
                crate::expr::c_format_g(v, prec.unwrap_or(6), spec == 'G')
            }
            other => other.to_string(),
        };

        if let Some(w) = width {
            let char_len = formatted.chars().count();
            if char_len < w {
                let pad_len = w - char_len;
                if left_align {
                    out.push_str(&formatted);
                    for _ in 0..pad_len {
                        out.push(' ');
                    }
                } else if zero_pad
                    && matches!(spec, 'd' | 'i' | 'u' | 'x' | 'X' | 'o' | 'b' | 'f' | 'e' | 'g')
                {
                    if let Some(rest) = formatted.strip_prefix('-') {
                        out.push('-');
                        for _ in 0..pad_len {
                            out.push('0');
                        }
                        out.push_str(rest);
                    } else {
                        for _ in 0..pad_len {
                            out.push('0');
                        }
                        out.push_str(&formatted);
                    }
                } else {
                    for _ in 0..pad_len {
                        out.push(' ');
                    }
                    out.push_str(&formatted);
                }
            } else {
                out.push_str(&formatted);
            }
        } else {
            out.push_str(&formatted);
        }
    }

    Ok(out)
}

#[derive(Clone, Copy)]
enum BinCount {
    DefaultOne,
    Exact(usize),
    Star,
}

fn parse_bin_spec(chars: &[char], idx: &mut usize) -> Option<(char, bool, BinCount)> {
    while *idx < chars.len() && chars[*idx].is_ascii_whitespace() {
        *idx += 1;
    }
    if *idx >= chars.len() {
        return None;
    }
    // (t, n and m are the machine-order 16, 32 and 64-bit forms: little-endian here, as
    // tcl_platform(byteOrder) says)
    let cmd = match chars[*idx] {
        't' => 's',
        'n' => 'i',
        'm' => 'w',
        c => c,
    };
    *idx += 1;
    let mut unsigned = false;
    if *idx < chars.len() && chars[*idx] == 'u' {
        unsigned = true;
        *idx += 1;
    }
    let count = if *idx < chars.len() && chars[*idx] == '*' {
        *idx += 1;
        BinCount::Star
    } else if *idx < chars.len() && chars[*idx].is_ascii_digit() {
        let start = *idx;
        while *idx < chars.len() && chars[*idx].is_ascii_digit() {
            *idx += 1;
        }
        let s: String = chars[start..*idx].iter().collect();
        BinCount::Exact(s.parse::<usize>().unwrap_or(0))
    } else {
        BinCount::DefaultOne
    };
    Some((cmd, unsigned, count))
}

fn tcl_binary_format(fmt: &str, vals: &[String]) -> TclResult<Vec<u8>> {
    let chars: Vec<char> = fmt.chars().collect();
    let mut idx = 0usize;
    let mut arg_idx = 0usize;
    let mut out: Vec<u8> = Vec::new();
    let mut cursor = 0usize;

    let write_bytes = |out: &mut Vec<u8>, cursor: &mut usize, bytes: &[u8]| {
        if *cursor + bytes.len() > out.len() {
            out.resize(*cursor + bytes.len(), 0);
        }
        out[*cursor..*cursor + bytes.len()].copy_from_slice(bytes);
        *cursor += bytes.len();
    };

    while let Some((cmd, _unsigned, count)) = parse_bin_spec(&chars, &mut idx) {
        match cmd {
            'x' => {
                let n = match count {
                    BinCount::DefaultOne => 1,
                    BinCount::Exact(n) => n,
                    BinCount::Star => 0,
                };
                let zeros = vec![0u8; n];
                write_bytes(&mut out, &mut cursor, &zeros);
            }
            '@' => {
                cursor = match count {
                    BinCount::Star => out.len(),
                    BinCount::Exact(n) => n,
                    BinCount::DefaultOne => 0,
                };
                if cursor > out.len() {
                    out.resize(cursor, 0);
                }
            }
            'a' | 'A' => {
                let Some(val) = vals.get(arg_idx) else {
                    return Err(TclControl::Error(
                        "not enough arguments for all format specifiers".to_string(),
                    ));
                };
                arg_idx += 1;
                let raw: Vec<u8> = val.chars().map(|c| (c as u32 & 0xff) as u8).collect();
                let pad = if cmd == 'A' { b' ' } else { 0u8 };
                match count {
                    BinCount::Star => write_bytes(&mut out, &mut cursor, &raw),
                    BinCount::DefaultOne => {
                        let b = raw.first().copied().unwrap_or(pad);
                        write_bytes(&mut out, &mut cursor, &[b]);
                    }
                    BinCount::Exact(n) => {
                        let mut buf = vec![pad; n];
                        let copy_len = n.min(raw.len());
                        buf[..copy_len].copy_from_slice(&raw[..copy_len]);
                        write_bytes(&mut out, &mut cursor, &buf);
                    }
                }
            }
            'H' | 'h' => {
                let Some(val) = vals.get(arg_idx) else {
                    return Err(TclControl::Error(
                        "not enough arguments for all format specifiers".to_string(),
                    ));
                };
                arg_idx += 1;
                let hex_chars: Vec<char> = val.chars().filter(|c| !c.is_whitespace()).collect();
                let n_nibbles = match count {
                    BinCount::Star => hex_chars.len(),
                    BinCount::DefaultOne => 1,
                    BinCount::Exact(n) => n,
                };
                let mut bytes = Vec::with_capacity(n_nibbles.div_ceil(2));
                let mut j = 0usize;
                while j < n_nibbles {
                    let d1 = hex_chars.get(j).and_then(|c| c.to_digit(16)).unwrap_or(0) as u8;
                    let d2 = if j + 1 < n_nibbles {
                        hex_chars
                            .get(j + 1)
                            .and_then(|c| c.to_digit(16))
                            .unwrap_or(0) as u8
                    } else {
                        0u8
                    };
                    let b = if cmd == 'H' {
                        (d1 << 4) | d2
                    } else {
                        d1 | (d2 << 4)
                    };
                    bytes.push(b);
                    j += 2;
                }
                write_bytes(&mut out, &mut cursor, &bytes);
            }
            'c' | 'C' | 's' | 'S' | 'i' | 'I' | 'w' | 'W' => {
                let Some(val) = vals.get(arg_idx) else {
                    return Err(TclControl::Error(
                        "not enough arguments for all format specifiers".to_string(),
                    ));
                };
                arg_idx += 1;
                let nums: Vec<i64> = match count {
                    BinCount::DefaultOne => {
                        let n = parse_tcl_int(val.trim()).or_else(|| {
                            parse_list(val)
                                .ok()
                                .and_then(|l| l.first().and_then(|s| parse_tcl_int(s.trim())))
                        });
                        vec![n.ok_or_else(|| {
                            TclControl::Error(format!("expected integer but got \"{val}\""))
                        })?]
                    }
                    BinCount::Star => {
                        let items = parse_list(val).map_err(TclControl::Error)?;
                        let mut parsed = Vec::with_capacity(items.len());
                        for item in items {
                            let n = parse_tcl_int(item.trim()).ok_or_else(|| {
                                TclControl::Error(format!("expected integer but got \"{item}\""))
                            })?;
                            parsed.push(n);
                        }
                        parsed
                    }
                    BinCount::Exact(n_req) => {
                        let items = parse_list(val).map_err(TclControl::Error)?;
                        if items.len() < n_req {
                            return Err(TclControl::Error(
                                "number of elements in list does not match count".to_string(),
                            ));
                        }
                        let mut parsed = Vec::with_capacity(n_req);
                        for item in items.into_iter().take(n_req) {
                            let n = parse_tcl_int(item.trim()).ok_or_else(|| {
                                TclControl::Error(format!("expected integer but got \"{item}\""))
                            })?;
                            parsed.push(n);
                        }
                        parsed
                    }
                };
                for v in nums {
                    match cmd {
                        'c' | 'C' => write_bytes(&mut out, &mut cursor, &[(v & 0xff) as u8]),
                        's' => write_bytes(&mut out, &mut cursor, &(v as i16).to_le_bytes()),
                        'S' => write_bytes(&mut out, &mut cursor, &(v as i16).to_be_bytes()),
                        'i' => write_bytes(&mut out, &mut cursor, &(v as i32).to_le_bytes()),
                        'I' => write_bytes(&mut out, &mut cursor, &(v as i32).to_be_bytes()),
                        'w' => write_bytes(&mut out, &mut cursor, &v.to_le_bytes()),
                        'W' => write_bytes(&mut out, &mut cursor, &v.to_be_bytes()),
                        _ => unreachable!(),
                    }
                }
            }
            'f' | 'r' | 'R' | 'd' | 'q' | 'Q' => {
                let Some(val) = vals.get(arg_idx) else {
                    return Err(TclControl::Error(
                        "not enough arguments for all format specifiers".to_string(),
                    ));
                };
                arg_idx += 1;
                let parse_f = |s: &str| -> TclResult<f64> {
                    s.trim().parse::<f64>().map_err(|_| {
                        TclControl::Error(format!("expected floating-point number but got \"{s}\""))
                    })
                };
                let nums: Vec<f64> = match count {
                    BinCount::DefaultOne => {
                        let f = parse_f(val).or_else(|e| {
                            parse_list(val)
                                .ok()
                                .and_then(|l| l.first().cloned())
                                .map_or(Err(e), |s| parse_f(&s))
                        })?;
                        vec![f]
                    }
                    BinCount::Star => {
                        let items = parse_list(val).map_err(TclControl::Error)?;
                        let mut parsed = Vec::with_capacity(items.len());
                        for item in items {
                            parsed.push(parse_f(&item)?);
                        }
                        parsed
                    }
                    BinCount::Exact(n_req) => {
                        let items = parse_list(val).map_err(TclControl::Error)?;
                        if items.len() < n_req {
                            return Err(TclControl::Error(
                                "number of elements in list does not match count".to_string(),
                            ));
                        }
                        let mut parsed = Vec::with_capacity(n_req);
                        for item in items.into_iter().take(n_req) {
                            parsed.push(parse_f(&item)?);
                        }
                        parsed
                    }
                };
                for v in nums {
                    match cmd {
                        'f' | 'r' => write_bytes(&mut out, &mut cursor, &(v as f32).to_le_bytes()),
                        'R' => write_bytes(&mut out, &mut cursor, &(v as f32).to_be_bytes()),
                        'd' | 'q' => write_bytes(&mut out, &mut cursor, &v.to_le_bytes()),
                        'Q' => write_bytes(&mut out, &mut cursor, &v.to_be_bytes()),
                        _ => unreachable!(),
                    }
                }
            }
            other => {
                return Err(TclControl::Error(format!(
                    "bad field specifier \"{other}\" in binary format"
                )));
            }
        }
    }
    Ok(out)
}

fn tcl_binary_scan(data: &[u8], fmt: &str, max_vars: usize) -> TclResult<Vec<Option<String>>> {
    let chars: Vec<char> = fmt.chars().collect();
    let mut idx = 0usize;
    let mut pos = 0usize;
    let mut out: Vec<Option<String>> = Vec::new();

    while let Some((cmd, unsigned, count)) = parse_bin_spec(&chars, &mut idx) {
        match cmd {
            'x' => {
                let n = match count {
                    BinCount::DefaultOne => 1,
                    BinCount::Exact(n) => n,
                    BinCount::Star => data.len().saturating_sub(pos),
                };
                if pos + n > data.len() {
                    break;
                }
                pos += n;
            }
            '@' => {
                let next_pos = match count {
                    BinCount::Star => data.len(),
                    BinCount::Exact(n) => n,
                    BinCount::DefaultOne => 0,
                };
                if next_pos > data.len() {
                    break;
                }
                pos = next_pos;
            }
            'a' | 'A' => {
                if out.len() >= max_vars {
                    return Err(TclControl::Error(
                        "not enough arguments for all format specifiers".to_string(),
                    ));
                }
                let n = match count {
                    BinCount::DefaultOne => 1,
                    BinCount::Exact(n) => n,
                    BinCount::Star => data.len().saturating_sub(pos),
                };
                if pos + n > data.len() {
                    break;
                }
                let mut slice = &data[pos..pos + n];
                pos += n;
                if cmd == 'A' {
                    while let Some(&last) = slice.last() {
                        if last == b' ' || last == 0 {
                            slice = &slice[..slice.len() - 1];
                        } else {
                            break;
                        }
                    }
                }
                let s: String = slice.iter().map(|&b| char::from(b)).collect();
                out.push(Some(s));
            }
            'H' | 'h' => {
                if out.len() >= max_vars {
                    return Err(TclControl::Error(
                        "not enough arguments for all format specifiers".to_string(),
                    ));
                }
                let n_nibbles = match count {
                    BinCount::DefaultOne => 1,
                    BinCount::Exact(n) => n,
                    BinCount::Star => data.len().saturating_sub(pos) * 2,
                };
                let bytes_needed = n_nibbles.div_ceil(2);
                if pos + bytes_needed > data.len() {
                    break;
                }
                let mut hex = String::with_capacity(n_nibbles);
                for i in 0..n_nibbles {
                    let b = data[pos + i / 2];
                    let nib = if cmd == 'H' {
                        if i % 2 == 0 { b >> 4 } else { b & 0x0f }
                    } else if i % 2 == 0 {
                        b & 0x0f
                    } else {
                        b >> 4
                    };
                    hex.push(char::from_digit(u32::from(nib), 16).unwrap_or('0'));
                }
                pos += bytes_needed;
                out.push(Some(hex));
            }
            'c' | 'C' | 's' | 'S' | 'i' | 'I' | 'w' | 'W' | 'f' | 'r' | 'R' | 'd' | 'q' | 'Q' => {
                if out.len() >= max_vars {
                    return Err(TclControl::Error(
                        "not enough arguments for all format specifiers".to_string(),
                    ));
                }
                let elem_size = match cmd {
                    'c' | 'C' => 1usize,
                    's' | 'S' => 2usize,
                    'i' | 'I' | 'f' | 'r' | 'R' => 4usize,
                    _ => 8usize,
                };
                let is_unsigned = unsigned || cmd == 'C';
                let decode_one = |chunk: &[u8]| -> String {
                    match cmd {
                        'c' | 'C' => {
                            if is_unsigned {
                                chunk[0].to_string()
                            } else {
                                (chunk[0] as i8).to_string()
                            }
                        }
                        's' => {
                            let u = u16::from_le_bytes([chunk[0], chunk[1]]);
                            if is_unsigned {
                                u.to_string()
                            } else {
                                (u as i16).to_string()
                            }
                        }
                        'S' => {
                            let u = u16::from_be_bytes([chunk[0], chunk[1]]);
                            if is_unsigned {
                                u.to_string()
                            } else {
                                (u as i16).to_string()
                            }
                        }
                        'i' => {
                            let u = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                            if is_unsigned {
                                u.to_string()
                            } else {
                                (u as i32).to_string()
                            }
                        }
                        'I' => {
                            let u = u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                            if is_unsigned {
                                u.to_string()
                            } else {
                                (u as i32).to_string()
                            }
                        }
                        'w' => {
                            let mut b = [0u8; 8];
                            b.copy_from_slice(chunk);
                            let u = u64::from_le_bytes(b);
                            if is_unsigned {
                                u.to_string()
                            } else {
                                (u as i64).to_string()
                            }
                        }
                        'W' => {
                            let mut b = [0u8; 8];
                            b.copy_from_slice(chunk);
                            let u = u64::from_be_bytes(b);
                            if is_unsigned {
                                u.to_string()
                            } else {
                                (u as i64).to_string()
                            }
                        }
                        'f' | 'r' => {
                            let v = f64::from(f32::from_le_bytes([
                                chunk[0], chunk[1], chunk[2], chunk[3],
                            ]));
                            crate::expr::ExprVal::Float(v).to_tcl_string()
                        }
                        'R' => {
                            let v = f64::from(f32::from_be_bytes([
                                chunk[0], chunk[1], chunk[2], chunk[3],
                            ]));
                            crate::expr::ExprVal::Float(v).to_tcl_string()
                        }
                        'd' | 'q' => {
                            let mut b = [0u8; 8];
                            b.copy_from_slice(chunk);
                            crate::expr::ExprVal::Float(f64::from_le_bytes(b)).to_tcl_string()
                        }
                        'Q' => {
                            let mut b = [0u8; 8];
                            b.copy_from_slice(chunk);
                            crate::expr::ExprVal::Float(f64::from_be_bytes(b)).to_tcl_string()
                        }
                        _ => unreachable!(),
                    }
                };
                match count {
                    BinCount::DefaultOne => {
                        if pos + elem_size > data.len() {
                            break;
                        }
                        let val_str = decode_one(&data[pos..pos + elem_size]);
                        pos += elem_size;
                        out.push(Some(val_str));
                    }
                    BinCount::Exact(n) => {
                        if pos + n * elem_size > data.len() {
                            break;
                        }
                        let mut vals = Vec::with_capacity(n);
                        for _ in 0..n {
                            vals.push(decode_one(&data[pos..pos + elem_size]));
                            pos += elem_size;
                        }
                        out.push(Some(format_list(&vals)));
                    }
                    BinCount::Star => {
                        let n = data.len().saturating_sub(pos) / elem_size;
                        let mut vals = Vec::with_capacity(n);
                        for _ in 0..n {
                            vals.push(decode_one(&data[pos..pos + elem_size]));
                            pos += elem_size;
                        }
                        out.push(Some(format_list(&vals)));
                    }
                }
            }
            other => {
                return Err(TclControl::Error(format!(
                    "bad field specifier \"{other}\" in binary scan"
                )));
            }
        }
    }

    Ok(out)
}

static TESTFIXTURE_BIN_PATH: OnceLock<PathBuf> = OnceLock::new();

pub fn resolve_testfixture_binary() -> PathBuf {
    TESTFIXTURE_BIN_PATH
        .get_or_init(|| {
            let bin_name = if cfg!(windows) {
                "testfixture.exe"
            } else {
                "testfixture"
            };
            if let Ok(exe) = std::env::current_exe() {
                if exe.file_name().is_some_and(|n| n == bin_name) && exe.exists() {
                    return exe;
                }
                if let Some(parent) = exe.parent() {
                    let profile_dir = if parent.file_name().is_some_and(|n| n == "deps") {
                        parent.parent().unwrap_or(parent)
                    } else if parent.file_name().is_some_and(|n| n == "out")
                        && parent.ancestors().nth(3).is_some_and(|b| b.file_name().is_some_and(|n| n == "build"))
                    {
                        // Cargo 1.100 build-dir layout of test binaries:
                        // <profile>/build/<package>/<hash>/out/<test binary>
                        parent.ancestors().nth(4).unwrap_or(parent)
                    } else {
                        parent
                    };
                    let candidate = profile_dir.join(bin_name);
                    if candidate.exists() {
                        return candidate;
                    }
                    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_string());
                    let manifest_dir =
                        std::env::var("CARGO_MANIFEST_DIR").unwrap_or_else(|_| ".".to_string());
                    let _ = Command::new(cargo)
                        .current_dir(manifest_dir)
                        .args([
                            "build",
                            "--quiet",
                            "-p",
                            "sqliters-tcltest",
                            "--bin",
                            "testfixture",
                        ])
                        .status();
                    if candidate.exists() {
                        return candidate;
                    }
                }
            }
            PathBuf::from(bin_name)
        })
        .clone()
}

/// Tcl's `-translation auto` on input: CR LF and a lone CR become LF.
fn tcl_auto_translate(b: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\r' {
            out.push(b'\n');
            if b.get(i + 1) == Some(&b'\n') {
                i += 1;
            }
        } else {
            out.push(b[i]);
        }
        i += 1;
    }
    out
}

/// `file delete -force` of a directory (tclUnixFCmd.c DoRemoveDirectory + TraverseUnixTree):
/// a directory the user cannot write is made writable first, then its entries go.
fn tcl_remove_dir_all(p: &std::path::Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = fs::symlink_metadata(p) {
            let mode = meta.permissions().mode();
            if mode & 0o200 == 0 {
                let _ = fs::set_permissions(p, fs::Permissions::from_mode((mode & 0o777) | 0o200));
            }
        }
    }
    for entry in fs::read_dir(p)? {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            tcl_remove_dir_all(&path)?;
        } else {
            fs::remove_file(&path)?;
        }
    }
    fs::remove_dir(p)
}

/// Whether a command follows at or after `i` in the script `bytes` (not just separators and
/// comments).
fn script_has_more_commands(bytes: &[u8], mut i: usize) -> bool {
    let len = bytes.len();
    loop {
        while i < len {
            match bytes[i] {
                b' ' | b'\t' | b'\r' | b'\n' | b';' => i += 1,
                b'\\' if i + 1 < len && bytes[i + 1] == b'\n' => i += 2,
                _ => break,
            }
        }
        if i < len && bytes[i] == b'#' {
            while i < len {
                if bytes[i] == b'\\' && i + 1 < len && bytes[i + 1] == b'\n' {
                    i += 2;
                } else if bytes[i] == b'\n' {
                    i += 1;
                    break;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        return i < len;
    }
}

/// The representation of an element of a list held by an object of representation `src`:
/// a list parsed from a pure string has pure string elements; otherwise unknown.
fn elem_rep(src: Option<&Rep>) -> Rep {
    match src {
        Some(Rep::Str | Rep::Lit) => Rep::Str,
        _ => Rep::Infer,
    }
}

/// The representation of a list built from the elements of a list of representation `src`.
fn list_rep(src: Option<&Rep>) -> Rep {
    match src {
        Some(Rep::Str | Rep::Lit) => Rep::Str,
        _ => Rep::List,
    }
}

/// `Tcl_SignalMsg` (tclPosixStr.c).
fn tcl_signal_name(signal: i32) -> String {
    match signal {
        1 => "SIGHUP".to_string(),
        2 => "SIGINT".to_string(),
        3 => "SIGQUIT".to_string(),
        4 => "SIGILL".to_string(),
        5 => "SIGTRAP".to_string(),
        6 => "SIGABRT".to_string(),
        7 => "SIGBUS".to_string(),
        8 => "SIGFPE".to_string(),
        9 => "SIGKILL".to_string(),
        11 => "SIGSEGV".to_string(),
        13 => "SIGPIPE".to_string(),
        14 => "SIGALRM".to_string(),
        15 => "SIGTERM".to_string(),
        _ => format!("SIG{signal}"),
    }
}

fn tcl_signal_msg(signal: i32) -> &'static str {
    match signal {
        1 => "hangup",
        2 => "interrupt",
        3 => "quit signal",
        4 => "illegal instruction",
        5 => "trace trap",
        6 => "SIGABRT",
        7 => "bus error",
        8 => "arithmetic exception",
        9 => "kill signal",
        11 => "segmentation violation",
        13 => "write on pipe with no readers",
        14 => "alarm clock",
        15 => "software termination signal",
        _ => "unknown signal",
    }
}
