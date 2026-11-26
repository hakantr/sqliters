//! Read-only directory metadata fixtures for `vtabH` (`sqlite/src/test_fs.c`).
#![forbid(unsafe_code)]

use std::collections::VecDeque;
use std::fs::{self, DirEntry, ReadDir};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use sqliters_core::Connection;
use sqliters_types::{
    ErrorCode, Result, SqliteError, VTabConstraintOp, VTabConstraintUsage, VTabHostContext,
    VTabIndexInfo, VTabRiskFlags, Value, VirtualCursor, VirtualTable, VirtualTableModule,
};

const TREE_ROOT: &str = "/";

pub(crate) fn register(conn: &Connection, cwd: &Path) -> Result<()> {
    conn.register_module(Arc::new(FsMetadataModule::Directory(cwd.to_path_buf())))?;
    conn.register_module(Arc::new(FsMetadataModule::Tree))
}

#[derive(Clone)]
enum FsMetadataModule {
    Directory(PathBuf),
    Tree,
}

impl VirtualTableModule for FsMetadataModule {
    fn name(&self) -> &str {
        match self {
            Self::Directory(_) => "fsdir",
            Self::Tree => "fstree",
        }
    }

    fn risk_flags(&self) -> VTabRiskFlags {
        VTabRiskFlags::DirectOnly
    }

    fn is_eponymous(&self) -> bool {
        true
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn create(
        &self,
        ctx: &mut dyn VTabHostContext,
        args: &[String],
    ) -> Result<Box<dyn VirtualTable>> {
        self.connect(ctx, args)
    }

    fn connect(
        &self,
        ctx: &mut dyn VTabHostContext,
        args: &[String],
    ) -> Result<Box<dyn VirtualTable>> {
        if !args.is_empty() {
            return Err(SqliteError::new(
                ErrorCode::Error,
                "wrong number of arguments",
            ));
        }
        ctx.declare_vtab(match self {
            Self::Directory(_) => "CREATE TABLE xyz(dir, name)",
            Self::Tree => "CREATE TABLE xyz(path, size, data)",
        })?;
        Ok(Box::new(self.clone()))
    }
}

impl VirtualTable for FsMetadataModule {
    fn best_index(&self, info: &mut VTabIndexInfo) -> Result<()> {
        info.estimated_cost = 1_000_000_000.0;
        let directory = matches!(self, Self::Directory(_));
        for (i, constraint) in info.constraints.iter().enumerate() {
            if constraint.i_column != 0 || !constraint.usable {
                continue;
            }
            let op = constraint.op;
            if op == VTabConstraintOp::Eq
                || (!directory && matches!(op, VTabConstraintOp::Glob | VTabConstraintOp::Like))
            {
                info.constraint_usage[i] = VTabConstraintUsage {
                    argv_index: 1,
                    omit: directory,
                };
                info.idx_num = if directory { 1 } else { i32::from(op.c_code()) };
                info.estimated_cost = if directory { 1.0 } else { 100_000.0 };
                break;
            }
        }
        Ok(())
    }

    fn open(&self) -> Result<Box<dyn VirtualCursor>> {
        match self {
            Self::Directory(cwd) => Ok(Box::new(DirectoryCursor {
                cwd: cwd.clone(),
                ..DirectoryCursor::default()
            })),
            Self::Tree => Ok(Box::<TreeCursor>::default()),
        }
    }
}

fn read_directory(path: &Path) -> Option<ReadDir> {
    let mut prefix = PathBuf::new();
    for component in path.components() {
        prefix.push(component.as_os_str());
        if matches!(component, Component::Normal(_))
            && !fs::symlink_metadata(&prefix).ok()?.is_dir()
        {
            return None;
        }
    }
    fs::read_dir(path).ok()
}

#[derive(Default)]
struct DirectoryCursor {
    cwd: PathBuf,
    dir: String,
    entries: Option<ReadDir>,
    name: Option<String>,
    rowid: i64,
}

impl VirtualCursor for DirectoryCursor {
    fn filter(
        &mut self,
        _ctx: &mut dyn VTabHostContext,
        idx_num: i32,
        _idx_str: Option<&str>,
        args: &[Value],
    ) -> Result<()> {
        self.entries = None;
        self.name = None;
        self.rowid = 0;
        let (1, [value]) = (idx_num, args) else {
            return Err(SqliteError::new(ErrorCode::Error, "SQL logic error"));
        };
        if let Value::Text(dir) = value
            && !dir.is_empty()
        {
            self.dir.clone_from(dir);
            self.entries = read_directory(&self.cwd.join(dir));
        }
        self.next()
    }

    fn set_lazy(&mut self, lazy: bool) -> bool {
        lazy
    }

    fn next(&mut self) -> Result<()> {
        self.name = self.entries.as_mut().and_then(|entries| {
            match self.rowid {
                // std::fs omits the two directory entries that POSIX readdir returns.
                0 => Some(".".to_owned()),
                1 => Some("..".to_owned()),
                _ => entries
                    .next()
                    .and_then(|entry| entry.ok())
                    .map(|entry| entry.file_name().to_string_lossy().into_owned()),
            }
        });
        if self.name.is_some() {
            self.rowid += 1;
        } else {
            self.entries = None;
        }
        Ok(())
    }

    fn eof(&self) -> bool {
        self.name.is_none()
    }

    fn column(&self, col_idx: usize) -> Result<Value> {
        Ok(match (col_idx, &self.name) {
            (0, Some(_)) => Value::Text(self.dir.clone()),
            (1, Some(name)) => Value::Text(name.clone()),
            _ => Value::Null,
        })
    }

    fn rowid(&self) -> Result<i64> {
        Ok(self.rowid)
    }
}

#[derive(Default)]
struct TreeCursor {
    pending: VecDeque<PathBuf>,
    entries: Option<ReadDir>,
    current: Option<DirEntry>,
}

fn tree_directory(idx_num: i32, args: &[Value]) -> Option<PathBuf> {
    let root = Path::new(TREE_ROOT);
    if idx_num == 0 {
        return Some(root.to_path_buf());
    }
    let [Value::Text(pattern)] = args else {
        return None;
    };
    let glob = idx_num == i32::from(VTabConstraintOp::Glob.c_code());
    let like = idx_num == i32::from(VTabConstraintOp::Like.c_code());
    let wildcard =
        |ch| (glob && matches!(ch, '*' | '?' | '[')) || (like && matches!(ch, '_' | '%'));
    let literal = pattern.split(wildcard).next().unwrap_or_default();
    if !literal.starts_with(TREE_ROOT) {
        return Some(root.to_path_buf());
    }
    let (dir, _) = literal.rsplit_once('/').unwrap_or_default();
    Some(if dir.is_empty() { root } else { Path::new(dir) }.to_path_buf())
}

impl VirtualCursor for TreeCursor {
    fn filter(
        &mut self,
        _ctx: &mut dyn VTabHostContext,
        idx_num: i32,
        _idx_str: Option<&str>,
        args: &[Value],
    ) -> Result<()> {
        self.pending.clear();
        self.entries = None;
        self.pending.extend(tree_directory(idx_num, args));
        self.next()
    }

    fn set_lazy(&mut self, lazy: bool) -> bool {
        lazy
    }

    fn next(&mut self) -> Result<()> {
        self.current = None;
        loop {
            if let Some(entries) = &mut self.entries {
                for entry in entries.flatten() {
                    if entry.file_name().as_encoded_bytes().starts_with(b".") {
                        continue;
                    }
                    // Queue directories without reading them. The current level is emitted in
                    // native order and LIMIT can stop before any queued directory is opened.
                    if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                        self.pending.push_back(entry.path());
                    }
                    self.current = Some(entry);
                    return Ok(());
                }
            }
            let Some(dir) = self.pending.pop_front() else {
                self.entries = None;
                return Ok(());
            };
            self.entries = read_directory(&dir);
        }
    }

    fn eof(&self) -> bool {
        self.current.is_none()
    }

    fn column(&self, col_idx: usize) -> Result<Value> {
        let Some(entry) = &self.current else {
            return Ok(Value::Null);
        };
        Ok(match col_idx {
            0 => Value::Text(entry.path().to_string_lossy().into_owned()),
            1 => entry
                .metadata()
                .ok()
                .filter(|metadata| metadata.is_file())
                .and_then(|metadata| i64::try_from(metadata.len()).ok())
                .map_or(Value::Null, Value::Integer),
            // This fixture exposes metadata. C's file content column is out of scope.
            _ => Value::Null,
        })
    }

    fn rowid(&self) -> Result<i64> {
        Ok(0)
    }
}
