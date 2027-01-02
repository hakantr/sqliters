//! The scalar functions of the fileio extension (ext/misc/fileio.c): readfile(X),
//! writefile(X,Y[,MODE[,MTIME]]), lsmode(M) and realpath(X). The shell's fsdir table is in
//! `sqliters-cli/src/fsdir.rs`.
use std::fs::{self, File, Metadata, ReadDir};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::sync::{
    Arc,
    atomic::{AtomicI32, Ordering},
};

use sqliters_types::{
    ErrorCode, FunctionFlags, Result, SqliteError, VTabConstraintOp, VTabHostContext,
    VTabIndexInfo, VTabRiskFlags, Value, VirtualCursor, VirtualTable, VirtualTableModule,
};

use crate::{Connection, RuntimeValue};

const S_IFMT: u32 = 0o170000;
const S_IFLNK: u32 = 0o120000;
const S_IFREG: u32 = 0o100000;
const S_IFDIR: u32 = 0o040000;

fn value_text(v: &RuntimeValue) -> Option<String> {
    match &v.value {
        Value::Null => None,
        Value::Blob(b) => Some(String::from_utf8_lossy(b).into_owned()),
        other => Some(other.to_text_lossy()),
    }
}

/// The text up to its first NUL, as C reads a `char*`.
fn c_path(s: &str) -> &str {
    s.split('\0').next().unwrap_or("")
}

/// A relative name is relative to the working directory of the host (the test harness keeps
/// one per thread; `fopen()` of C uses the process one).
fn host_path(name: &str) -> std::path::PathBuf {
    sqliters_vfs::rebase_relative(std::path::Path::new(name)).into_owned()
}

/// `readFileContents()`: the size ftell() reports is only a hint (-1 for a pipe or FIFO, 0 for
/// many files under /proc); the file is read until EOF.
fn read_file(name: &str) -> Result<RuntimeValue> {
    let Ok(mut f) = fs::File::open(host_path(name)) else { return Ok(RuntimeValue::null()) };
    // fseek(in, 0, SEEK_END); nIn = ftell(in); rewind(in); if( nIn<0 ) nIn = 0;
    let n_in = std::io::Seek::seek(&mut f, std::io::SeekFrom::End(0)).map_or(0, |p| p as i64);
    let _ = std::io::Seek::rewind(&mut f);
    let mx_blob = i64::from(sqliters_types::limits::current_length_limit());
    if n_in > mx_blob {
        return Err(SqliteError::new(ErrorCode::TooBig, ErrorCode::TooBig.as_str()));
    }
    let mut buf: Vec<u8> = Vec::with_capacity((n_in + 1) as usize);
    let mut chunk = vec![0u8; (n_in + 1).max(1) as usize];
    loop {
        // (one fread of the room left: a short read is EOF or an error)
        let want = chunk.len();
        let mut got = 0;
        let mut failed = false;
        while got < want {
            match std::io::Read::read(&mut f, &mut chunk[got..want]) {
                Ok(0) => break,
                Ok(n) => got += n,
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(_) => {
                    failed = true;
                    break;
                }
            }
        }
        buf.extend_from_slice(&chunk[..got]);
        if buf.len() as i64 > mx_blob {
            return Err(SqliteError::new(ErrorCode::TooBig, ErrorCode::TooBig.as_str()));
        }
        if failed {
            return Err(SqliteError::new(ErrorCode::IoErr, ErrorCode::IoErr.as_str()));
        }
        if got < want {
            break;
        }
        let next = (buf.len() as i64 * 2).min(mx_blob + 1) - buf.len() as i64;
        chunk = vec![0u8; next.max(1) as usize];
    }
    Ok(RuntimeValue::plain(Value::Blob(buf)))
}

/// `writeFile()`: 0 on success, 1 or 2 on failure (with the result left as it is on
/// failure); `written` receives the byte count of a regular file.
fn write_file(file: &str, data: &RuntimeValue, mode: u32, mtime: i64, written: &mut Option<i64>) -> (i32, bool) {
    if mode & S_IFMT == S_IFLNK {
        let Some(to) = value_text(data) else { return (1, false) };
        let _ = fs::remove_file(file);
        if let Err(e) = std::os::unix::fs::symlink(c_path(&to), file) {
            return (1, e.kind() == ErrorKind::NotFound);
        }
    } else if mode & S_IFMT == S_IFDIR {
        if let Err(e) = fs::DirBuilder::new().mode(mode).create(file) {
            let exists = e.kind() == ErrorKind::AlreadyExists;
            let ok = exists
                && fs::metadata(file).is_ok_and(|m| {
                    m.is_dir()
                        && (m.permissions().mode() & 0o777 == mode & 0o777
                            || fs::set_permissions(file, fs::Permissions::from_mode(mode & 0o777)).is_ok())
                });
            if !ok {
                return (1, e.kind() == ErrorKind::NotFound);
            }
        }
    } else {
        let mut out = match fs::File::create(file) {
            Ok(f) => f,
            Err(e) => return (1, e.kind() == ErrorKind::NotFound),
        };
        // fileio.c writefile(): `sqlite3_value_blob(argv[1])`: the bytes of the value as they are,
        // also for TEXT that is not valid UTF-8 (a blob || blob result).
        let bytes: Vec<u8> = super::sha::value_bytes(data);
        let mut rc = out.write_all(&bytes).is_err();
        // fileio.c:496 (trunk 78a3a3b): also check flush/close failures.
        if !rc && out.flush().is_err() {
            rc = true;
        }
        drop(out);
        if !rc && mode != 0 && fs::set_permissions(file, fs::Permissions::from_mode(mode & 0o777)).is_err() {
            rc = true;
        }
        if rc {
            return (2, false);
        }
        *written = Some(bytes.len() as i64);
    }
    if mtime >= 0 && mode & S_IFMT != S_IFLNK {
        // utimes(): access time now, modification time MTIME
        let when = std::time::UNIX_EPOCH + std::time::Duration::from_secs(mtime as u64);
        let times = fs::FileTimes::new().set_accessed(std::time::SystemTime::now()).set_modified(when);
        let set = fs::File::options().write(true).open(file).or_else(|_| fs::File::open(file))
            .and_then(|f| f.set_times(times));
        if set.is_err() {
            return (1, false);
        }
    }
    (0, false)
}

/// `makeDirectory()`: create the missing parent directories of `file`.
fn make_directory(file: &str) -> bool {
    let bytes = file.as_bytes();
    let mut i = 1;
    loop {
        while i < bytes.len() && bytes[i] != b'/' {
            i += 1;
        }
        if i >= bytes.len() {
            return true;
        }
        let prefix = &file[..i];
        match fs::metadata(prefix) {
            Err(_) => {
                if fs::DirBuilder::new().mode(0o777).create(prefix).is_err() {
                    return false;
                }
            }
            Ok(m) if !m.is_dir() => return false,
            Ok(_) => {}
        }
        i += 1;
    }
}

fn writefile(args: &[RuntimeValue]) -> Result<RuntimeValue> {
    if !(2..=4).contains(&args.len()) {
        return Err(SqliteError::new(ErrorCode::Error, "wrong number of arguments to function writefile()"));
    }
    let Some(file) = value_text(&args[0]) else { return Ok(RuntimeValue::null()) };
    let file = c_path(&file).to_owned();
    // (the host's working directory applies to the operations, not to the messages)
    let real_file = host_path(&file).to_string_lossy().into_owned();
    let mode = if args.len() >= 3 { args[2].value.to_integer_lossy() as i32 as u32 } else { 0 };
    let mtime = if args.len() == 4 { args[3].value.to_integer_lossy() } else { -1 };
    let mut written = None;
    let (mut res, mut enoent) = write_file(&real_file, &args[1], mode, mtime, &mut written);
    if res == 1 && enoent && make_directory(&real_file) {
        (res, enoent) = write_file(&real_file, &args[1], mode, mtime, &mut written);
    }
    let _ = enoent;
    if args.len() > 2 && res != 0 {
        let what = match mode & S_IFMT {
            S_IFLNK => "failed to create symlink",
            S_IFDIR => "failed to create directory",
            _ => "failed to write file",
        };
        return Err(SqliteError::new(ErrorCode::Error, format!("{what}: {file}")));
    }
    Ok(written.map_or_else(RuntimeValue::null, |n| RuntimeValue::plain(Value::Integer(n))))
}

/// `lsModeFunc()`
fn lsmode(m: i32) -> String {
    let m = m as u32;
    let mut z = String::with_capacity(10);
    z.push(match m & S_IFMT {
        S_IFLNK => 'l',
        S_IFREG => '-',
        S_IFDIR => 'd',
        _ => '?',
    });
    for i in 0..3 {
        let bits = m >> ((2 - i) * 3);
        z.push(if bits & 4 != 0 { 'r' } else { '-' });
        z.push(if bits & 2 != 0 { 'w' } else { '-' });
        z.push(if bits & 1 != 0 { 'x' } else { '-' });
    }
    z
}

/// `portable_realpath()`
fn real(path: &str) -> Option<String> {
    fs::canonicalize(path).ok().map(|p| p.to_string_lossy().into_owned())
}

/// `realpathFunc()`
fn realpath(args: &[RuntimeValue]) -> Option<String> {
    let path = value_text(&args[0])?;
    let mut path = c_path(&path).to_owned();
    if path.is_empty() {
        path = ".".to_owned();
    }
    let mut copy: Vec<u8> = path.into_bytes();
    let mut len = copy.len();
    while len > 1 && copy[len - 1] == b'/' {
        len -= 1;
    }
    copy.truncate(len);
    let mut tail: Vec<u8> = Vec::new();
    let out = loop {
        let head = String::from_utf8_lossy(&copy[..len]).into_owned();
        if let Some(out) = real(&head) {
            break Some(format!("{out}{}", String::from_utf8_lossy(&tail)));
        }
        let mut i = len.saturating_sub(1);
        while i > 0 && copy[i] != b'/' {
            i -= 1;
        }
        if i == 0 {
            let whole = format!("{}{}", String::from_utf8_lossy(&copy[..len]), String::from_utf8_lossy(&tail));
            break if copy[0] == b'/' { Some(whole) } else { real(".").map(|d| format!("{d}/{whole}")) };
        }
        let mut t = copy[i..len].to_vec();
        t.extend_from_slice(&tail);
        tail = t;
        len = i;
    };
    // Simplify "//", "/./" and "/../"
    let z = out?.into_bytes();
    let n = z.len();
    let mut o: Vec<u8> = Vec::with_capacity(n);
    let mut i = 0;
    while i < n {
        if z[i] == b'/' {
            if z.get(i + 1) == Some(&b'/') {
                i += 1;
                continue;
            }
            if z.get(i + 1) == Some(&b'.') && i + 2 < n && z[i + 2] == b'/' {
                i += 2;
                continue;
            }
            if z.get(i + 1) == Some(&b'.') && i + 3 < n && z[i + 2] == b'.' && z[i + 3] == b'/' {
                while o.last().is_some_and(|&c| c != b'/') {
                    o.pop();
                }
                o.pop();
                i += 3;
                continue;
            }
        }
        o.push(z[i]);
        i += 1;
    }
    Some(String::from_utf8_lossy(&o).into_owned())
}

/// POSIX `fsdir` virtual table module (`ext/misc/fileio.c`).
pub struct FsDirModule {
    max_length: Option<Arc<AtomicI32>>,
}

impl FsDirModule {
    pub fn new(max_length: Arc<AtomicI32>) -> Self {
        Self {
            max_length: Some(max_length),
        }
    }

    pub fn new_default() -> Self {
        Self { max_length: None }
    }
}

impl VirtualTableModule for FsDirModule {
    fn name(&self) -> &str {
        "fsdir"
    }

    fn risk_flags(&self) -> VTabRiskFlags {
        VTabRiskFlags::DirectOnly
    }

    fn is_eponymous(&self) -> bool {
        true
    }

    fn is_eponymous_only(&self) -> bool {
        true
    }

    fn create(
        &self,
        _ctx: &mut dyn VTabHostContext,
        _args: &[String],
    ) -> Result<Box<dyn VirtualTable>> {
        Err(SqliteError::new(ErrorCode::Error, "no such module: fsdir"))
    }

    fn connect(
        &self,
        ctx: &mut dyn VTabHostContext,
        _args: &[String],
    ) -> Result<Box<dyn VirtualTable>> {
        ctx.declare_vtab(
            "CREATE TABLE x(name, mode, mtime, data, level, path HIDDEN, dir HIDDEN)",
        )?;
        Ok(Box::new(FsDirTable(self.max_length.clone())))
    }
}

struct FsDirTable(Option<Arc<AtomicI32>>);

impl VirtualTable for FsDirTable {
    fn best_index(&self, info: &mut VTabIndexInfo) -> Result<()> {
        use VTabConstraintOp::{Eq, Le, Lt};
        let mut path_and_dir = [None, None];
        let mut blocked = [false, false];
        let mut level = None;
        for (i, c) in info.constraints.iter().enumerate() {
            match (c.i_column, c.op) {
                (5 | 6, Eq) => {
                    let slot = (c.i_column - 5) as usize;
                    if c.usable {
                        path_and_dir[slot] = Some(i);
                        blocked[slot] = false;
                    } else if path_and_dir[slot].is_none() {
                        blocked[slot] = true;
                    }
                }
                (4, Eq | Le | Lt) if c.usable && level.is_none() => {
                    // fileio.c:1036: LEVEL constraint is never omitted.
                    level = Some((i, if c.op == Lt { 4 } else { 8 }));
                }
                _ => {}
            }
        }
        if blocked.into_iter().any(|value| value) {
            return Err(SqliteError::new(
                ErrorCode::Constraint,
                "unusable fsdir constraint",
            ));
        }
        let [Some(path), dir] = path_and_dir else {
            info.idx_num = 0;
            info.estimated_rows = i64::from(i32::MAX);
            return Ok(());
        };
        info.constraint_usage[path].argv_index = 1;
        info.constraint_usage[path].omit = true;
        info.idx_num = 1;
        info.estimated_cost = 1.0e9;
        let mut argc = 1;
        if let Some(dir) = dir {
            argc += 1;
            info.constraint_usage[dir].argv_index = argc;
            info.constraint_usage[dir].omit = true;
            info.idx_num |= 2;
            info.estimated_cost /= 1.0e4;
        }
        if let Some((level, bit)) = level {
            info.constraint_usage[level].argv_index = argc + 1;
            info.constraint_usage[level].omit = false;
            info.idx_num |= bit;
            info.estimated_cost /= 1.0e4;
        }
        Ok(())
    }

    fn open(&self) -> Result<Box<dyn VirtualCursor>> {
        Ok(Box::new(FsDirCursor {
            max_length: self.0.clone(),
            current: None,
            levels: Vec::new(),
            base: 0,
            max_level: 0,
            rowid: 0,
        }))
    }
}

struct FsDirEntry {
    path: String,
    stat: Metadata,
}

impl FsDirEntry {
    fn open(path: String) -> Result<Self> {
        let stat = fs::symlink_metadata(host_path(&path))
            .map_err(|_| SqliteError::new(ErrorCode::Error, format!("cannot stat file: {path}")))?;
        Ok(Self { path, stat })
    }

    fn data(&self, max_length: i32) -> Result<Value> {
        if self.stat.is_dir() {
            return Ok(Value::Null);
        }
        if self.stat.is_symlink() {
            return Ok(fs::read_link(host_path(&self.path))
                .ok()
                .filter(|path| !path.as_os_str().is_empty())
                .map_or(Value::Null, |path| {
                    Value::Text(path.to_string_lossy().into_owned())
                }));
        }
        let Ok(mut file) = File::open(host_path(&self.path)) else {
            return Ok(Value::Null);
        };
        let length = file
            .seek(SeekFrom::End(0))
            .map_err(|_| SqliteError::new(ErrorCode::IoErr, "disk I/O error"))?;
        if length > max_length as u64 {
            return Err(SqliteError::new(
                ErrorCode::TooBig,
                "string or blob too big",
            ));
        }
        let mut contents = Vec::new();
        contents
            .try_reserve_exact(length as usize)
            .map_err(|_| SqliteError::new(ErrorCode::NoMem, "out of memory"))?;
        contents.resize(length as usize, 0);
        file.rewind()
            .and_then(|_| file.read_exact(&mut contents))
            .map_err(|_| SqliteError::new(ErrorCode::IoErr, "disk I/O error"))?;
        Ok(Value::Blob(contents))
    }
}

struct FsDirectory {
    path: String,
    entries: ReadDir,
}

struct FsDirCursor {
    max_length: Option<Arc<AtomicI32>>,
    current: Option<FsDirEntry>,
    levels: Vec<FsDirectory>,
    base: usize,
    max_level: i64,
    rowid: i64,
}

fn fsdir_as_c_path(value: &Value) -> Option<String> {
    if value.is_null() {
        return None;
    }
    let mut path = value.to_text_lossy();
    if let Some(index) = path.find('\0') {
        path.truncate(index);
    }
    Some(path)
}

/// `fsdirIsAbsolute()` (`ext/misc/fileio.c:936`, trunk `7b89725`).
fn fsdir_is_absolute(path: &str) -> bool {
    let bytes = path.as_bytes();
    #[cfg(windows)]
    {
        if bytes.first() == Some(&b'\\') {
            return true;
        }
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            return true;
        }
    }
    bytes.first() == Some(&b'/')
}

impl VirtualCursor for FsDirCursor {
    fn filter(
        &mut self,
        _ctx: &mut dyn VTabHostContext,
        idx_num: i32,
        _idx_str: Option<&str>,
        args: &[Value],
    ) -> Result<()> {
        self.levels.clear();
        self.current = None;
        self.base = 0;
        self.rowid = 1;
        let Some(path) = args.first().filter(|_| idx_num & 1 != 0) else {
            return Err(SqliteError::new(
                ErrorCode::Error,
                "table function fsdir requires an argument",
            ));
        };
        let Some(mut path) = fsdir_as_c_path(path) else {
            return Err(SqliteError::new(
                ErrorCode::Error,
                "table function fsdir requires a non-NULL argument",
            ));
        };
        let mut arg_index = 1;
        if idx_num & 2 != 0 {
            if let Some(base) = args.get(arg_index).and_then(fsdir_as_c_path) {
                // fileio.c:1017 (trunk 7b89725): ignore second argument if first is absolute.
                if !fsdir_is_absolute(&path) {
                    self.base = base.len() + 1;
                    path = format!("{base}/{path}");
                }
            }
            arg_index += 1;
        }
        // fileio.c:969-1001 (bug 7faad02e21dced4d): LEVEL only limits traversal depth.
        self.max_level = 1_000_000_000;
        if idx_num & 0x0c != 0 {
            match args.get(arg_index) {
                None | Some(Value::Null) => {
                    self.max_level = 1;
                }
                Some(Value::Integer(v)) => {
                    let r = *v as f64;
                    if r < 1.0 {
                        self.max_level = 1;
                    } else if r < 1.0e9 {
                        let mut i_mx = r as i32;
                        if (idx_num & 0x08) != 0 || f64::from(i_mx) < r {
                            i_mx += 1;
                        }
                        self.max_level = i64::from(i_mx);
                    }
                }
                Some(Value::Real(r)) => {
                    let r = *r;
                    if r < 1.0 {
                        self.max_level = 1;
                    } else if r < 1.0e9 {
                        let mut i_mx = r as i32;
                        if (idx_num & 0x08) != 0 || f64::from(i_mx) < r {
                            i_mx += 1;
                        }
                        self.max_level = i64::from(i_mx);
                    }
                }
                _ => {
                    // TEXT or BLOB: do not limit the search.
                }
            }
        }
        let mut entry = FsDirEntry::open(path)?;
        // fileio.c:1032-1039 (trunk 2a3587e): remove trailing '/' after symlink_metadata so
        // "link/" still resolves the link target without doubling slashes in child names;
        // preserve "/" and "C:/".
        while entry.path.len() > self.base + 1
            && entry.path.as_bytes()[entry.path.len() - 1] == b'/'
            && entry.path.as_bytes()[entry.path.len() - 2] != b':'
        {
            entry.path.pop();
        }
        self.current = Some(entry);
        Ok(())
    }

    fn set_lazy(&mut self, _lazy: bool) -> bool {
        true
    }

    fn next(&mut self) -> Result<()> {
        self.rowid += 1;
        if let Some(entry) = self.current.take()
            && entry.stat.is_dir()
            && self.levels.len() as i64 + 2 < self.max_level
        {
            let entries = fs::read_dir(host_path(&entry.path)).map_err(|_| {
                SqliteError::new(
                    ErrorCode::Error,
                    format!("cannot read directory: {}", entry.path),
                )
            })?;
            self.levels.push(FsDirectory {
                path: entry.path,
                entries,
            });
        }
        while let Some(level) = self.levels.last_mut() {
            if let Some(Ok(entry)) = level.entries.next() {
                let path = format!("{}/{}", level.path, entry.file_name().to_string_lossy());
                self.current = Some(FsDirEntry::open(path)?);
                return Ok(());
            }
            self.levels.pop();
        }
        Ok(())
    }

    fn eof(&self) -> bool {
        self.current.is_none()
    }

    fn column(&self, column: usize) -> Result<Value> {
        let Some(entry) = self.current.as_ref() else {
            return Ok(Value::Null);
        };
        Ok(match column {
            0 => Value::Text(entry.path[self.base..].to_owned()),
            1 => Value::Integer(i64::from(entry.stat.mode())),
            2 => Value::Integer(entry.stat.mtime()),
            3 => {
                let lim = self
                    .max_length
                    .as_ref()
                    .map_or_else(sqliters_types::limits::current_length_limit, |a| {
                        a.load(Ordering::Relaxed)
                    });
                return entry.data(lim);
            }
            4 => Value::Integer(self.levels.len() as i64 + 1),
            _ => Value::Null,
        })
    }

    fn rowid(&self) -> Result<i64> {
        Ok(self.rowid)
    }
}

/// `sqlite3_fileio_init()` (`ext/misc/fileio.c`): registers `readfile`, `writefile`, `lsmode`,
/// `realpath`, and the `fsdir` virtual table module.
pub fn register_fileio(db: &Connection) -> Result<()> {
    register_fileio_functions(db)?;
    db.register_module(Arc::new(FsDirModule::new_default()))?;
    Ok(())
}

/// Registers only the scalar functions of `fileio` (for callers like the CLI that register
/// `FsDirModule` with a custom `max_length` atomic).
pub fn register_fileio_functions(db: &Connection) -> Result<()> {
    db.create_scalar_function("readfile", 1, FunctionFlags::DIRECTONLY, |args| match value_text(&args[0]) {
        None => Ok(RuntimeValue::null()),
        Some(name) => read_file(c_path(&name)),
    })?;
    db.create_scalar_function("writefile", -1, FunctionFlags::DIRECTONLY, writefile)?;
    db.create_scalar_function("lsmode", 1, FunctionFlags::NONE, |args| {
        Ok(RuntimeValue::plain(Value::Text(lsmode(args[0].value.to_integer_lossy() as i32))))
    })?;
    db.create_scalar_function("realpath", 1, FunctionFlags::NONE, |args| {
        Ok(realpath(args).map_or_else(RuntimeValue::null, |s| RuntimeValue::plain(Value::Text(s))))
    })?;
    Ok(())
}
