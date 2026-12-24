//! Resumable Bulk Update (`ext/rbu/sqlite3rbu.c` & `sqlite3rbu.h`) in pure safe Rust.
//!
//! Ported line-by-line from `sqlite/ext/rbu/sqlite3rbu.c` (trunk 3.55.0).
#![forbid(unsafe_code)]

mod delta;
mod iter;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

use sqliters_types::{ErrorCode, FunctionFlags, Result, RuntimeValue, SqliteError, Value};
use sqliters_vfs::rbu_vfs::{
    RbuStage, RbuVfsBridge, rbu_create_vfs, rbu_destroy_vfs, rbu_file_suffix3,
    rbu_vfs_attach_owner, rbu_vfs_make_default,
};
use sqliters_vfs::{OpenFlags, SyncFlags, vfs_find};

use crate::{Connection, ConnectionOpenOptions, StepResult};

use self::delta::{apply_fossil_delta, escape_single_quoted, quote_sql_literal, target_name};
use self::iter::{RbuObjIter, exec_tmp_insert};

/// Public RBU states (`SQLITE_RBU_STATE_*` in `sqlite3rbu.h:350-354`).
pub const SQLITE_RBU_STATE_OAL: i32 = 1;
pub const SQLITE_RBU_STATE_MOVE: i32 = 2;
pub const SQLITE_RBU_STATE_CHECKPOINT: i32 = 3;
pub const SQLITE_RBU_STATE_DONE: i32 = 4;
pub const SQLITE_RBU_STATE_ERROR: i32 = 5;

const RBU_STATE_STAGE: i32 = 1;
const RBU_STATE_TBL: i32 = 2;
const RBU_STATE_IDX: i32 = 3;
const RBU_STATE_ROW: i32 = 4;
const RBU_STATE_PROGRESS: i32 = 5;
const RBU_STATE_CKPT: i32 = 6;
const RBU_STATE_COOKIE: i32 = 7;
const RBU_STATE_OALSZ: i32 = 8;
const RBU_STATE_PHASEONESTEP: i32 = 9;
const RBU_STATE_DATATBL: i32 = 10;

/// User-supplied callback for `sqlite3rbu_rename_handler` (`sqlite3rbu.h:628`).
pub type RbuRenameHandler = Box<dyn FnMut(&str, &str) -> i32 + Send + 'static>;

/// `sqlite3rbu_create_vfs(zName, zParent)` (`sqlite3rbu.c:5484`).
pub fn create_vfs(name: &str, parent: Option<&str>) -> Result<()> {
    rbu_create_vfs(name, parent)
}

/// Promotes a registered RBU VFS to default (`sqlite3rbu_create_vfs -default`).
pub fn make_vfs_default(name: &str) {
    rbu_vfs_make_default(name);
}

/// `sqlite3rbu_destroy_vfs(zName)` (`sqlite3rbu.c:5468`).
pub fn destroy_vfs(name: &str) {
    rbu_destroy_vfs(name);
}

/// `RbuState` loaded from `<zStateDb>.rbu_state` (`sqlite3rbu.c:224-235`).
#[derive(Default)]
struct SavedRbuState {
    e_stage: i32,
    z_tbl: Option<String>,
    z_data_tbl: Option<String>,
    z_idx: Option<String>,
    i_wal_cksum: i64,
    n_row: i32,
    n_progress: i64,
    i_cookie: u32,
    i_oal_sz: i64,
    n_phase_one_step: i64,
}

/// `sqlite3rbu` handle (`sqlite3rbu.c:395-441`).
pub struct Sqlite3Rbu {
    bridge: Arc<RbuVfsBridge>,
    db_main: Option<Arc<Connection>>,
    db_rbu: Option<Arc<Connection>>,
    z_target: Option<String>,
    z_rbu: String,
    z_state: Option<String>,
    z_state_db: &'static str,
    working_dir: Option<PathBuf>,
    rc: i32,
    z_errmsg: Option<String>,
    n_step: i32,
    n_progress: i64,
    objiter: RbuObjIter,
    z_vfs_name: Option<String>,
    n_page_per_sector: u32,
    phase_one_step: Arc<AtomicI64>,
    rename_handler: Option<RbuRenameHandler>,
    a_buf: Vec<u8>,
    _a_buf_mem: Option<sqliters_types::membudget::MemGuard>,
    i_wal_cksum: i64,
}

fn default_rename(old_path: &str, new_path: &str) -> i32 {
    if std::fs::rename(old_path, new_path).is_ok() {
        ErrorCode::Ok as i32
    } else {
        ErrorCode::IoErr as i32
    }
}

/// Extracts a boolean query parameter from a `file:` URI string (`sqlite3_uri_boolean`).
fn uri_bool_from_str(uri: &str, key: &str, default: bool) -> bool {
    let Some(rest) = uri.strip_prefix("file:") else {
        return default;
    };
    let no_frag = rest.split('#').next().unwrap_or(rest);
    let Some((_, query)) = no_frag.split_once('?') else {
        return default;
    };
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=')
            && k == key
        {
            let t = v.trim();
            if t.eq_ignore_ascii_case("true")
                || t.eq_ignore_ascii_case("yes")
                || t.eq_ignore_ascii_case("on")
            {
                return true;
            }
            if t.eq_ignore_ascii_case("false")
                || t.eq_ignore_ascii_case("no")
                || t.eq_ignore_ascii_case("off")
            {
                return false;
            }
            return t.parse::<i64>().is_ok_and(|n| n != 0);
        }
    }
    default
}

/// `rbuStrCompare` (`sqlite3rbu.c:3945-3949`): case-insensitive comparison with `None == None`.
fn rbu_str_ne(a: Option<&str>, b: Option<&str>) -> bool {
    match (a, b) {
        (None, None) => false,
        (Some(x), Some(y)) => !x.eq_ignore_ascii_case(y),
        _ => true,
    }
}

impl Sqlite3Rbu {
    fn misuse_handle() -> Self {
        let phase_one_step = Arc::new(AtomicI64::new(0));
        Self {
            bridge: RbuVfsBridge::new(false),
            db_main: None,
            db_rbu: None,
            z_target: None,
            z_rbu: String::new(),
            z_state: None,
            z_state_db: "main",
            working_dir: None,
            rc: ErrorCode::Misuse as i32,
            z_errmsg: None,
            n_step: 0,
            n_progress: 0,
            objiter: RbuObjIter::new(phase_one_step.clone()),
            z_vfs_name: None,
            n_page_per_sector: 0,
            phase_one_step,
            rename_handler: None,
            a_buf: Vec::new(),
            _a_buf_mem: None,
            i_wal_cksum: 0,
        }
    }

    /// `sqlite3rbu_open(zTarget, zRbu, zState)` (`sqlite3rbu.c:4121-4128`).
    pub fn open(target: Option<&str>, rbu: Option<&str>, state: Option<&str>) -> Self {
        Self::open_in_dir(target, rbu, state, None)
    }

    /// `sqlite3rbu_open` with an explicit working directory for relative `ATTACH` / state paths.
    pub fn open_in_dir(
        target: Option<&str>,
        rbu: Option<&str>,
        state: Option<&str>,
        working_dir: Option<PathBuf>,
    ) -> Self {
        let (Some(t), Some(r)) = (target, rbu) else {
            return Self::misuse_handle();
        };
        Self::open_handle(Some(t), r, state, working_dir)
    }

    /// `sqlite3rbu_vacuum(zTarget, zState)` (`sqlite3rbu.c:4133-4146`).
    pub fn vacuum(target: Option<&str>, state: Option<&str>) -> Self {
        Self::vacuum_in_dir(target, state, None)
    }

    /// `sqlite3rbu_vacuum` with an explicit working directory for relative `ATTACH` / state paths.
    pub fn vacuum_in_dir(
        target: Option<&str>,
        state: Option<&str>,
        working_dir: Option<PathBuf>,
    ) -> Self {
        let Some(t) = target else {
            return Self::misuse_handle();
        };
        if let Some(st) = state
            && st.ends_with("-vactmp")
        {
            return Self::misuse_handle();
        }
        Self::open_handle(None, t, state, working_dir)
    }

    #[inline]
    fn is_vacuum(&self) -> bool {
        self.z_target.is_none()
    }

    fn set_err(&mut self, err: SqliteError) {
        if self.rc == ErrorCode::Ok as i32 {
            self.rc = err.code as i32;
            if !err.message.is_empty() {
                self.z_errmsg = Some(err.message);
            }
        }
    }

    fn set_err_code_msg(&mut self, code: ErrorCode, msg: impl Into<String>) {
        if self.rc == ErrorCode::Ok as i32 {
            self.rc = code as i32;
            self.z_errmsg = Some(msg.into());
        }
    }

    fn sync_bridge_rc(&mut self) {
        let brc = self.bridge.rc();
        if self.rc == ErrorCode::Ok as i32 && brc != ErrorCode::Ok as i32 {
            self.rc = brc;
        }
    }

    fn set_stage(&mut self, stage: RbuStage) {
        self.bridge.set_stage(stage);
    }

    fn stage(&self) -> RbuStage {
        self.bridge.stage()
    }

    /// `rbuCreateVfs` (`sqlite3rbu.c:4018-4032`).
    fn create_private_vfs(&mut self) {
        if self.rc != ErrorCode::Ok as i32 {
            return;
        }
        let mut rnd_bytes = [0u8; 4];
        sqliters_vfs::prng::randomness(&mut rnd_bytes);
        let rnd = i32::from_ne_bytes(rnd_bytes);
        let name = format!("rbu_vfs_{rnd}");
        match rbu_create_vfs(&name, None) {
            Ok(()) => {
                rbu_vfs_attach_owner(&name, &self.bridge);
                self.z_vfs_name = Some(name);
            }
            Err(e) => self.set_err(e),
        }
    }

    /// `rbuDeleteVfs` (`sqlite3rbu.c:4038-4043`).
    fn delete_private_vfs(&mut self) {
        if let Some(name) = self.z_vfs_name.take() {
            rbu_destroy_vfs(&name);
        }
    }

    /// `rbuOpenDbhandle` (`sqlite3rbu.c:2727-2741`).
    fn open_db_handle(&mut self, z_name: &str, use_vfs: bool) -> Option<Arc<Connection>> {
        if self.rc != ErrorCode::Ok as i32 {
            return None;
        }
        let flags = OpenFlags::READWRITE | OpenFlags::CREATE | OpenFlags::URI;
        let vfs = if use_vfs {
            self.z_vfs_name
                .as_deref()
                .and_then(|n| vfs_find(Some(n)))
                .or_else(|| vfs_find(None))
        } else {
            vfs_find(None)
        };
        let mut opts = ConnectionOpenOptions {
            uri: true,
            ..ConnectionOpenOptions::default()
        };
        if let Some(ref v) = vfs {
            opts.lock_geometry = v.lock_geometry();
        }
        let res = match vfs {
            Some(v) => Connection::open_with_vfs_and_options(v, Some(Path::new(z_name)), flags, opts),
            None => Connection::open_with_options(z_name, flags, opts),
        };
        match res {
            Ok(c) => {
                if let Some(ref wd) = self.working_dir {
                    let _ = c.set_working_dir(Some(wd.clone()));
                }
                Some(Arc::new(c))
            }
            Err(e) => {
                self.set_err(e);
                None
            }
        }
    }

    /// `rbuLoadState` (`sqlite3rbu.c:2764-2845`).
    fn load_state(&mut self) -> Option<SavedRbuState> {
        if self.rc != ErrorCode::Ok as i32 {
            return None;
        }
        let mut st = SavedRbuState::default();
        let db_rbu = self.db_rbu.clone()?;
        let sql = format!("SELECT k, v FROM {}.rbu_state", self.z_state_db);
        let mut stmt = match db_rbu.prepare(&sql) {
            Ok(s) => s,
            Err(e) => {
                self.set_err(e);
                return None;
            }
        };
        let mut rc = ErrorCode::Ok as i32;
        loop {
            match stmt.step() {
                Ok(StepResult::Row(r)) => {
                    let k = r.get_i64(0).unwrap_or(0) as i32;
                    match k {
                        RBU_STATE_STAGE => {
                            st.e_stage = r.get_i64(1).unwrap_or(0) as i32;
                            if !matches!(st.e_stage, 1 | 2 | 4 | 5) {
                                rc = ErrorCode::Corrupt as i32;
                            }
                        }
                        RBU_STATE_TBL => {
                            st.z_tbl = r.get_str(1).map(str::to_string);
                        }
                        RBU_STATE_IDX => {
                            st.z_idx = r.get_str(1).map(str::to_string);
                        }
                        RBU_STATE_ROW => {
                            st.n_row = r.get_i64(1).unwrap_or(0) as i32;
                            if st.n_row < 0 {
                                rc = ErrorCode::Corrupt as i32;
                                break;
                            }
                        }
                        RBU_STATE_PROGRESS => {
                            st.n_progress = r.get_i64(1).unwrap_or(0);
                        }
                        RBU_STATE_CKPT => {
                            st.i_wal_cksum = r.get_i64(1).unwrap_or(0);
                        }
                        RBU_STATE_COOKIE => {
                            st.i_cookie = r.get_i64(1).unwrap_or(0) as u32;
                        }
                        RBU_STATE_OALSZ => {
                            st.i_oal_sz = r.get_i64(1).unwrap_or(0);
                        }
                        RBU_STATE_PHASEONESTEP => {
                            st.n_phase_one_step = r.get_i64(1).unwrap_or(0);
                        }
                        RBU_STATE_DATATBL => {
                            st.z_data_tbl = r.get_str(1).map(str::to_string);
                        }
                        _ => {
                            rc = ErrorCode::Corrupt as i32;
                            break;
                        }
                    }
                }
                Ok(StepResult::Done) => break,
                Err(e) => {
                    self.set_err(e);
                    return None;
                }
            }
        }
        drop(stmt);
        if rc != ErrorCode::Ok as i32 && self.rc == ErrorCode::Ok as i32 {
            self.rc = rc;
        }
        Some(st)
    }

    /// `rbuSaveState` (`sqlite3rbu.c:3669-3711`).
    fn save_state(&mut self, e_stage: RbuStage) {
        if self.rc != ErrorCode::Ok as i32 && self.rc != ErrorCode::Done as i32 {
            return;
        }
        let Some(db_rbu) = self.db_rbu.clone() else {
            return;
        };
        let cookie = if self.is_vacuum() {
            self.bridge.rbu_fd().map(|f| f.cookie()).unwrap_or(0)
        } else {
            self.bridge.target_fd().map(|f| f.cookie()).unwrap_or(0)
        };
        let sql = format!(
            "INSERT OR REPLACE INTO {}.rbu_state(k, v) VALUES \
             ({RBU_STATE_STAGE}, {}), \
             ({RBU_STATE_TBL}, {}), \
             ({RBU_STATE_IDX}, {}), \
             ({RBU_STATE_ROW}, {}), \
             ({RBU_STATE_PROGRESS}, {}), \
             ({RBU_STATE_CKPT}, {}), \
             ({RBU_STATE_COOKIE}, {}), \
             ({RBU_STATE_OALSZ}, {}), \
             ({RBU_STATE_PHASEONESTEP}, {}), \
             ({RBU_STATE_DATATBL}, {})",
            self.z_state_db,
            e_stage as i32,
            quote_sql_literal(self.objiter.z_tbl.as_deref()),
            quote_sql_literal(self.objiter.z_idx.as_deref()),
            self.n_step,
            self.n_progress,
            self.i_wal_cksum,
            i64::from(cookie),
            self.bridge.oal_sz(),
            self.phase_one_step.load(Ordering::Relaxed),
            quote_sql_literal(self.objiter.z_data_tbl.as_deref()),
        );
        if let Err(e) = db_rbu.execute(&sql) {
            self.rc = e.code as i32;
            if self.z_errmsg.is_none() {
                self.z_errmsg = Some(e.message);
            }
        }
    }

    /// `rbuOpenDatabase` (`sqlite3rbu.c:2915-3063`).
    fn open_database(&mut self, db_main_arg: Option<Arc<Connection>>, retry: Option<&mut bool>) {
        let z_rbu = self.z_rbu.clone();
        self.db_rbu = self.open_db_handle(&z_rbu, true);
        self.db_main = db_main_arg;

        if self.rc == ErrorCode::Ok as i32
            && self.is_vacuum()
            && let Some(ref db_rbu) = self.db_rbu
        {
            let _ = db_rbu.file_control_rbucnt(Some("main"), &self.bridge);
            if let Some(p) = db_rbu.db_filename("main") {
                let e83 = uri_bool_from_str(&self.z_rbu, "8_3_names", false);
                self.bridge.set_rbu_main_path(Some(p.clone()), e83);
                if self.z_state.is_none() {
                    let s = p.to_string_lossy();
                    let prefix = if s.starts_with('/') {
                        "file://"
                    } else {
                        "file:///"
                    };
                    self.z_state = Some(format!("{prefix}{s}-vacuum?modeof={s}"));
                }
            }
        }

        if let Some(ref z_state) = self.z_state.clone() {
            self.z_state_db = "stat";
            if self.rc == ErrorCode::Ok as i32
                && let Some(ref db_rbu) = self.db_rbu.clone()
                && let Err(e) = db_rbu.execute_params(
                    &format!("ATTACH {} AS stat", quote_sql_literal(Some(z_state))),
                    &[],
                )
            {
                self.set_err(e);
            }
        } else {
            self.z_state_db = "main";
        }

        if self.rc == ErrorCode::Ok as i32
            && let Some(ref db_rbu) = self.db_rbu.clone()
            && let Err(e) = db_rbu.execute(&format!(
                "CREATE TABLE IF NOT EXISTS {}.rbu_state(k INTEGER PRIMARY KEY, v)",
                self.z_state_db
            ))
        {
            self.set_err(e);
        }

        if self.rc == ErrorCode::Ok as i32 && self.is_vacuum() {
            self.bridge.reset_rbucnt();
            if let Some(ref db_rbu) = self.db_rbu.clone() {
                let res = db_rbu.file_control_rbucnt(Some("main"), &self.bridge);
                let ok_notfound = matches!(&res, Err(e) if e.code == ErrorCode::NotFound);
                if (!ok_notfound || self.bridge.rbu_fd().is_none())
                    && let Err(e) = res
                {
                    self.set_err(e);
                }
            }
            let b_open = if (self.stage() as i32) >= (RbuStage::Move as i32) {
                true
            } else if let Some(st) = self.load_state() {
                st.e_stage >= (RbuStage::Move as i32)
            } else {
                false
            };
            if b_open && self.rc == ErrorCode::Ok as i32 {
                let z_rbu = self.z_rbu.clone();
                let use_vfs = self.bridge.n_rbu() <= 1;
                self.db_main = self.open_db_handle(&z_rbu, use_vfs);
            }
        }

        self.set_stage(RbuStage::None);
        if self.rc == ErrorCode::Ok as i32 && self.db_main.is_none() {
            if !self.is_vacuum() {
                let z_target = self.z_target.clone().unwrap_or_default();
                self.db_main = self.open_db_handle(&z_target, true);
            } else if self.bridge.rbu_fd().is_some_and(|f| f.has_wal_fd()) {
                if let Some(pb_retry) = retry {
                    if let Some(rbu_fd) = self.bridge.rbu_fd() {
                        rbu_fd.set_nolock(false);
                    }
                    self.bridge.clear_fds();
                    self.db_rbu = None;
                    self.db_main = None;
                    *pb_retry = true;
                    return;
                }
                self.set_err_code_msg(ErrorCode::Error, "cannot vacuum wal mode database");
            } else if let Some(ref db_rbu) = self.db_rbu.clone() {
                let extra = self
                    .z_rbu
                    .strip_prefix("file:")
                    .and_then(|rest| rest.split_once('?').map(|(_, q)| q))
                    .filter(|q| !q.is_empty());
                let main_path = db_rbu
                    .db_filename("main")
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let z_target = match extra {
                    Some(q) => format!("file:{main_path}-vactmp?rbu_memory=1&{q}"),
                    None => format!("file:{main_path}-vactmp?rbu_memory=1"),
                };
                let use_vfs = self.bridge.n_rbu() <= 1;
                self.db_main = self.open_db_handle(&z_target, use_vfs);
            }
        }

        // Register SQL functions on `dbMain` and `dbRbu`.
        if self.rc == ErrorCode::Ok as i32
            && let Some(ref db_main) = self.db_main.clone()
        {
            let tmp_shared = Arc::clone(&self.objiter.tmp_insert);
            if let Err(e) = db_main.register_scalar_function(
                "rbu_tmp_insert",
                -1,
                FunctionFlags::NONE,
                move |args| exec_tmp_insert(&tmp_shared, args),
            ) {
                self.set_err(e);
            }
        }

        if self.rc == ErrorCode::Ok as i32
            && let Some(ref db_main) = self.db_main.clone()
            && let Err(e) = db_main.register_scalar_function(
                "rbu_fossil_delta",
                2,
                FunctionFlags::NONE,
                |args| {
                    let to_bytes = |v: &Value| -> Vec<u8> {
                        match v {
                            Value::Blob(b) => b.clone(),
                            Value::Text(s) => s.as_bytes().to_vec(),
                            Value::RawText(b) => b.clone(),
                            Value::Integer(i) => i.to_string().into_bytes(),
                            Value::Real(f) => format!("{f}").into_bytes(),
                            Value::Null => Vec::new(),
                        }
                    };
                    let orig = to_bytes(&args[0].value);
                    let delta = to_bytes(&args[1].value);
                    let out = apply_fossil_delta(&orig, &delta)?;
                    Ok(RuntimeValue::from(Value::Blob(out)))
                },
            )
        {
            self.set_err(e);
        }

        if self.rc == ErrorCode::Ok as i32
            && let Some(ref db_rbu) = self.db_rbu.clone()
        {
            let is_vac = self.is_vacuum();
            if let Err(e) = db_rbu.register_scalar_function(
                "rbu_target_name",
                -1,
                FunctionFlags::NONE,
                move |args| {
                    if args.is_empty() || args.len() > 2 {
                        return Ok(RuntimeValue::from(Value::Null));
                    }
                    let name = match &args[0].value {
                        Value::Null => return Ok(RuntimeValue::from(Value::Null)),
                        Value::Text(s) => s.clone(),
                        Value::RawText(b) | Value::Blob(b) => {
                            String::from_utf8_lossy(b).into_owned()
                        }
                        Value::Integer(i) => i.to_string(),
                        Value::Real(f) => format!("{f}"),
                    };
                    let is_view = args.get(1).map(|v| match &v.value {
                        Value::Integer(i) => *i,
                        Value::Real(f) => *f as i64,
                        Value::Text(s) => s.trim().parse::<i64>().unwrap_or(0),
                        _ => 0,
                    });
                    match target_name(is_vac, &name, is_view) {
                        Some(s) => Ok(RuntimeValue::from(Value::Text(s))),
                        None => Ok(RuntimeValue::from(Value::Null)),
                    }
                },
            ) {
                self.set_err(e);
            }
        }

        if self.rc == ErrorCode::Ok as i32
            && let Some(ref db_main) = self.db_main.clone()
            && let Err(e) = db_main.file_control_rbu(Some("main"), &self.bridge)
        {
            self.set_err(e);
        }
        if self.rc == ErrorCode::Ok as i32
            && let Some(ref db_main) = self.db_main.clone()
            && let Err(e) = db_main.execute_params("SELECT * FROM sqlite_schema", &[])
        {
            self.set_err(e);
        }
        if self.rc == ErrorCode::Ok as i32
            && let Some(ref db_main) = self.db_main.clone()
            && let Err(e) = db_main.file_control_rbu(Some("main"), &self.bridge)
        {
            self.set_err(e);
        }

        if self.rc == ErrorCode::NotFound as i32 {
            self.rc = ErrorCode::Error as i32;
            self.z_errmsg = Some("rbu vfs not found".to_string());
        }
    }

    /// `rbuDeleteOalFile` (`sqlite3rbu.c:4001-4009`).
    fn delete_oal_file(&mut self) {
        if self.rc != ErrorCode::Ok as i32 {
            return;
        }
        let Some(ref z_target) = self.z_target else {
            return;
        };
        let Some(ref db_main) = self.db_main else {
            return;
        };
        let oal = PathBuf::from(format!("{z_target}-oal"));
        let _ = db_main.rbu_vfs_delete(&oal);
    }

    /// `rbuInitPhaseOneSteps` (`sqlite3rbu.c:4103-4148`).
    fn init_phase_one_steps(&mut self) {
        if self.rc != ErrorCode::Ok as i32 {
            return;
        }
        self.phase_one_step.store(-1, Ordering::Relaxed);
        let Some(db_rbu) = self.db_rbu.clone() else {
            return;
        };
        let Some(db_main) = self.db_main.clone() else {
            return;
        };
        let is_vac = self.is_vacuum();

        // Check if `rbu_count` exists.
        let mut stmt = match db_rbu
            .prepare("SELECT 1 FROM sqlite_schema WHERE tbl_name = 'rbu_count'")
        {
            Ok(s) => s,
            Err(e) => {
                self.set_err(e);
                return;
            }
        };
        let exists = match stmt.step() {
            Ok(StepResult::Row(_)) => true,
            Ok(StepResult::Done) => false,
            Err(e) => {
                self.set_err(e);
                return;
            }
        };
        drop(stmt);
        if !exists {
            return;
        }

        // Read `(rbu_target_name(tbl), cnt)` rows from `rbu_count` and compute
        // `sum(cnt * (1 + rbu_index_cnt(target)))`, matching `sqlite3rbu.c:4135`.
        let mut s2 = match db_rbu.prepare("SELECT rbu_target_name(tbl), cnt FROM rbu_count") {
            Ok(s) => s,
            Err(e) => {
                self.set_err(e);
                return;
            }
        };
        let mut pairs: Vec<(Option<String>, i64)> = Vec::new();
        loop {
            match s2.step() {
                Ok(StepResult::Row(r)) => {
                    pairs.push((r.get_str(0).map(str::to_string), r.get_i64(1).unwrap_or(0)));
                }
                Ok(StepResult::Done) => break,
                Err(e) => {
                    self.set_err(e);
                    return;
                }
            }
        }
        drop(s2);

        let idx_db = if is_vac { &db_rbu } else { &db_main };
        let mut total: i64 = 0;
        for (tbl, cnt) in pairs {
            let sql = format!(
                "SELECT count(*) FROM sqlite_schema WHERE type='index' AND tbl_name = {}",
                quote_sql_literal(tbl.as_deref())
            );
            let mut s3 = match idx_db.prepare(&sql) {
                Ok(s) => s,
                Err(e) => {
                    self.set_err(e);
                    return;
                }
            };
            let n_idx = match s3.step() {
                Ok(StepResult::Row(r)) => r.get_i64(0).unwrap_or(0),
                Ok(StepResult::Done) => 0,
                Err(e) => {
                    self.set_err(e);
                    return;
                }
            };
            total = total.wrapping_add(cnt.wrapping_mul(1 + n_idx));
        }
        self.phase_one_step.store(total, Ordering::Relaxed);
    }

    /// `rbuCopyPragma` (`sqlite3rbu.c:3730-3744`).
    fn copy_pragma(&mut self, pragma: &str) {
        if self.rc != ErrorCode::Ok as i32 {
            return;
        }
        let (Some(db_rbu), Some(db_main)) = (self.db_rbu.clone(), self.db_main.clone()) else {
            return;
        };
        let mut stmt = match db_rbu.prepare(&format!("PRAGMA main.{pragma}")) {
            Ok(s) => s,
            Err(e) => {
                self.set_err(e);
                return;
            }
        };
        match stmt.step() {
            Ok(StepResult::Row(r)) => {
                let val = r.get_i64(0).unwrap_or(0);
                drop(stmt);
                if let Err(e) =
                    db_main.execute_params(&format!("PRAGMA main.{pragma} = {val}"), &[])
                {
                    self.set_err(e);
                }
            }
            Ok(StepResult::Done) => {}
            Err(e) => self.set_err(e),
        }
    }

    /// `rbuCreateTargetSchema` (`sqlite3rbu.c:3751-3806`).
    fn create_target_schema(&mut self) {
        let (Some(db_main), Some(db_rbu)) = (self.db_main.clone(), self.db_rbu.clone()) else {
            return;
        };
        if let Err(e) = db_main.execute("PRAGMA writable_schema=1") {
            self.set_err(e);
            return;
        }
        let mut p_sql = match db_rbu.prepare(
            "SELECT sql FROM sqlite_schema WHERE sql!='' AND rootpage!=0 \
             AND name!='sqlite_sequence' ORDER BY type DESC",
        ) {
            Ok(s) => s,
            Err(e) => {
                self.set_err(e);
                return;
            }
        };
        loop {
            match p_sql.step() {
                Ok(StepResult::Row(r)) => {
                    if let Some(sql) = r.get_str(0)
                        && let Err(e) = db_main.execute_params(sql, &[])
                    {
                        self.set_err(e);
                        return;
                    }
                }
                Ok(StepResult::Done) => break,
                Err(e) => {
                    self.set_err(e);
                    return;
                }
            }
        }
        drop(p_sql);

        let mut p_sql = match db_rbu
            .prepare("SELECT * FROM sqlite_schema WHERE rootpage=0 OR rootpage IS NULL")
        {
            Ok(s) => s,
            Err(e) => {
                self.set_err(e);
                return;
            }
        };
        let mut p_insert = match db_main.prepare("INSERT INTO sqlite_schema VALUES(?,?,?,?,?)") {
            Ok(s) => s,
            Err(e) => {
                self.set_err(e);
                return;
            }
        };
        loop {
            match p_sql.step() {
                Ok(StepResult::Row(r)) => {
                    for i in 0..5 {
                        let v = r.get(i).cloned().unwrap_or(sqliters_types::Value::Null);
                        if let Err(e) = p_insert.bind(i + 1, v) {
                            self.set_err(e);
                            return;
                        }
                    }
                    let sr = p_insert.step();
                    let rr = p_insert.reset();
                    if let Err(e) = sr.and(rr) {
                        self.set_err(e);
                        return;
                    }
                }
                Ok(StepResult::Done) => break,
                Err(e) => {
                    self.set_err(e);
                    return;
                }
            }
        }
        drop(p_sql);
        drop(p_insert);
        if let Err(e) = db_main.execute("PRAGMA writable_schema=0") {
            self.set_err(e);
        }
    }

    /// `rbuIncrSchemaCookie` (`sqlite3rbu.c:3644-3662`).
    fn incr_schema_cookie(&mut self) {
        if self.rc != ErrorCode::Ok as i32 {
            return;
        }
        let db_read = if self.is_vacuum() {
            self.db_rbu.clone()
        } else {
            self.db_main.clone()
        };
        let (Some(db_read), Some(db_main)) = (db_read, self.db_main.clone()) else {
            return;
        };
        let mut i_cookie: i64 = 1_000_000;
        let mut stmt = match db_read.prepare("PRAGMA schema_version") {
            Ok(s) => s,
            Err(e) => {
                self.set_err(e);
                return;
            }
        };
        match stmt.step() {
            Ok(StepResult::Row(r)) => {
                i_cookie = r.get_i64(0).unwrap_or(1_000_000);
            }
            Ok(StepResult::Done) => {}
            Err(e) => {
                self.set_err(e);
                return;
            }
        }
        drop(stmt);
        if let Err(e) =
            db_main.execute_params(&format!("PRAGMA schema_version = {}", i_cookie + 1), &[])
        {
            self.set_err(e);
        }
    }

    /// `rbuSetupOal` (`sqlite3rbu.c:3960-3991`).
    fn setup_oal(&mut self, st: &SavedRbuState) {
        if self.rc != ErrorCode::Ok as i32 || st.z_tbl.is_none() {
            return;
        }
        let (Some(db_main), Some(db_rbu)) = (self.db_main.clone(), self.db_rbu.clone()) else {
            return;
        };
        while self.rc == ErrorCode::Ok as i32
            && self.objiter.z_tbl.is_some()
            && (self.objiter.b_cleanup
                || rbu_str_ne(self.objiter.z_idx.as_deref(), st.z_idx.as_deref())
                || (st.z_data_tbl.is_none()
                    && rbu_str_ne(self.objiter.z_tbl.as_deref(), st.z_tbl.as_deref()))
                || (st.z_data_tbl.is_some()
                    && rbu_str_ne(self.objiter.z_data_tbl.as_deref(), st.z_data_tbl.as_deref())))
        {
            if let Err(e) = self.objiter.next(&db_main) {
                self.set_err(e);
                return;
            }
        }
        if self.rc == ErrorCode::Ok as i32 && self.objiter.z_tbl.is_none() {
            self.set_err_code_msg(ErrorCode::Error, "rbu_state mismatch error");
            return;
        }
        if self.rc == ErrorCode::Ok as i32 {
            self.n_step = st.n_row;
            if let Err(e) = self.objiter.prepare_all(
                &db_main,
                &db_rbu,
                self.is_vacuum(),
                self.z_state_db,
                self.n_step,
            ) {
                self.set_err(e);
            }
        }
    }

    /// `rbuExclusiveCheckpoint` (`sqlite3rbu.c:3333-3336`).
    fn exclusive_checkpoint(&self) -> bool {
        let uri = self.z_target.as_deref().unwrap_or(&self.z_rbu);
        uri_bool_from_str(uri, "rbu_exclusive_checkpoint", false)
    }

    /// `rbuSetupCheckpoint` (`sqlite3rbu.c:3166-3230`).
    fn setup_checkpoint(&mut self, st: Option<&SavedRbuState>) {
        let Some(db_main) = self.db_main.clone() else {
            return;
        };
        if st.is_none() {
            self.set_stage(RbuStage::None);
            if self.rc == ErrorCode::Ok as i32
                && let Err(e) = db_main.execute("SELECT * FROM sqlite_schema")
            {
                self.set_err(e);
            }
        }

        if self.rc == ErrorCode::Ok as i32 {
            self.bridge.reset_capture();
            self.set_stage(RbuStage::Capture);
            match db_main.execute("PRAGMA main.wal_checkpoint=restart") {
                Ok(_) => {}
                Err(e) if e.code == ErrorCode::Notice => {
                    #[cfg(feature = "test-diagnostics")]
                    sqliters_types::test_diagnostics::log(e.extended_code, || {
                        "statement aborts at 1: [PRAGMA main.wal_checkpoint=restart] notification message"
                            .to_string()
                    });
                }
                Err(e) => self.set_err(e),
            }
            self.sync_bridge_rc();
        }

        let n_frame = self.bridge.frames_len();
        if self.rc == ErrorCode::Ok as i32 && n_frame > 0 {
            self.set_stage(RbuStage::Ckpt);
            self.n_step = st.map(|s| s.n_row).unwrap_or(0);
            let pgsz = self.bridge.pgsz().max(0) as usize;
            match sqliters_types::membudget::charge(pgsz, sqliters_types::membudget::Kind::Heap) {
                Ok(guard) => {
                    let mut buf = Vec::new();
                    if buf.try_reserve_exact(pgsz).is_err() {
                        self.set_err_code_msg(ErrorCode::NoMem, ErrorCode::NoMem.as_str());
                    } else {
                        buf.resize(pgsz, 0u8);
                        self.a_buf = buf;
                        self._a_buf_mem = Some(guard);
                    }
                }
                Err(_) => self.set_err_code_msg(ErrorCode::NoMem, ErrorCode::NoMem.as_str()),
            }
            if self.rc == ErrorCode::Ok as i32
                && let Some(tfd) = self.bridge.target_fd()
            {
                match tfd.shm_checksum() {
                    Ok(cksum) => self.i_wal_cksum = cksum,
                    Err(e) => self.set_err(e),
                }
            }
        }

        if self.rc == ErrorCode::Ok as i32 {
            if n_frame == 0 || st.is_some_and(|s| s.i_wal_cksum != self.i_wal_cksum) {
                self.rc = ErrorCode::Done as i32;
                self.set_stage(RbuStage::Done);
            } else if let Some(tfd) = self.bridge.target_fd() {
                let pgsz = self.bridge.pgsz().max(1) as u32;
                let sector = tfd.real_sector_size();
                self.n_page_per_sector = if sector > pgsz { sector / pgsz } else { 1 };
                if let Err(e) = tfd.real_sync_wal(SyncFlags::Normal) {
                    self.set_err(e);
                }
            }
        }
    }

    /// `rbuCheckpointFrame` (`sqlite3rbu.c:3277-3288`).
    fn checkpoint_frame(&mut self, frame: sqliters_vfs::rbu_vfs::RbuFrame) {
        let Some(tfd) = self.bridge.target_fd() else {
            self.set_err_code_msg(ErrorCode::IoErr, "missing target file");
            return;
        };
        let pgsz = self.bridge.pgsz() as u64;
        let wal_off = u64::from(frame.wal_frame - 1) * (pgsz + 24) + 32 + 24;
        match tfd.real_read_wal(&mut self.a_buf, wal_off) {
            Ok(n) if n == self.a_buf.len() => {}
            Ok(_) => {
                self.set_err_code_msg(ErrorCode::IoErr, "short read on wal frame");
                return;
            }
            Err(e) => {
                self.set_err(e);
                return;
            }
        }
        let db_off = u64::from(frame.db_page - 1) * pgsz;
        if let Err(e) = tfd.real_write_db(&self.a_buf, db_off) {
            self.set_err(e);
        }
    }

    /// `rbuMoveOalFile` (`sqlite3rbu.c:3370-3422`).
    fn move_oal_file(&mut self) {
        let base_path = self
            .db_main
            .as_ref()
            .and_then(|c| c.db_filename("main"))
            .unwrap_or_default();
        let move_path = if self.is_vacuum() {
            self.db_rbu
                .as_ref()
                .and_then(|c| c.db_filename("main"))
                .unwrap_or_default()
        } else {
            base_path.clone()
        };
        let enable_8_3 = uri_bool_from_str(
            self.z_target.as_deref().unwrap_or(&self.z_rbu),
            "8_3_names",
            false,
        );
        let oal_path = rbu_file_suffix3(
            enable_8_3,
            Path::new(&format!("{}-oal", move_path.to_string_lossy())),
        );
        let wal_path = rbu_file_suffix3(
            enable_8_3,
            Path::new(&format!("{}-wal", move_path.to_string_lossy())),
        );
        let oal_s = oal_path.to_string_lossy().into_owned();
        let wal_s = wal_path.to_string_lossy().into_owned();

        // Re-open the databases: finalize statements and drop old connections first.
        self.objiter.finalize();
        self.bridge.clear_fds();
        self.db_rbu = None;
        self.db_main = None;

        let lock_target = if self.is_vacuum() {
            self.z_rbu.clone()
        } else {
            self.z_target.clone().unwrap_or_default()
        };
        // Note: in C (`sqlite3rbu.c:3398`), `rbuOpenDbhandle(p, p->zTarget, 1)` for vacuum passes
        // `p->zTarget == NULL`, which opens an unnamed temp db (`""`) so locking is a no-op!
        let mut db_main_lock = if self.is_vacuum() {
            self.open_db_handle("", true)
        } else {
            self.open_db_handle(&lock_target, true)
        };
        let mut held_exclusive = false;
        if let Some(ref db_lock) = db_main_lock
            && self.rc == ErrorCode::Ok as i32
            && !self.is_vacuum()
        {
            match db_lock.rbu_lock_main_exclusive() {
                Ok(()) => held_exclusive = true,
                Err(e) => self.rc = e.code as i32,
            }
        }

        if self.rc == ErrorCode::Ok as i32 {
            let rename_rc = match self.rename_handler.as_mut() {
                Some(h) => h(&oal_s, &wal_s),
                None => default_rename(&oal_s, &wal_s),
            };
            if rename_rc != ErrorCode::Ok as i32 {
                self.rc = rename_rc;
            }
        }

        let keep_lock = self.rc == ErrorCode::Ok as i32
            && !self.is_vacuum()
            && self.exclusive_checkpoint();
        if !keep_lock {
            db_main_lock = None;
        }

        if self.rc == ErrorCode::Ok as i32 {
            if keep_lock && held_exclusive && let Some(ref db_lock) = db_main_lock {
                let _ = db_lock.file_control_rbu(Some("main"), &self.bridge);
                if let Some(tfd) = self.bridge.target_fd() {
                    tfd.set_hold_exclusive(true);
                }
            }
            self.open_database(db_main_lock, None);
            self.setup_checkpoint(None);
        }
    }

    /// `openRbuHandle` (`sqlite3rbu.c:4152-4293`).
    fn open_handle(
        target: Option<&str>,
        rbu: &str,
        state: Option<&str>,
        working_dir: Option<PathBuf>,
    ) -> Self {
        let is_vacuum = target.is_none();
        let phase_one_step = Arc::new(AtomicI64::new(0));
        let bridge = RbuVfsBridge::new(is_vacuum);
        let mut h = Self {
            bridge,
            db_main: None,
            db_rbu: None,
            z_target: target.map(str::to_string),
            z_rbu: rbu.to_string(),
            z_state: state.map(str::to_string),
            z_state_db: "main",
            working_dir,
            rc: ErrorCode::Ok as i32,
            z_errmsg: None,
            n_step: 0,
            n_progress: 0,
            objiter: RbuObjIter::new(phase_one_step.clone()),
            z_vfs_name: None,
            n_page_per_sector: 0,
            phase_one_step,
            rename_handler: None,
            a_buf: Vec::new(),
            _a_buf_mem: None,
            i_wal_cksum: 0,
        };

        if sqliters_types::membudget::charge(
            std::mem::size_of::<Self>()
                + target.map_or(0, str::len)
                + rbu.len()
                + 2,
            sqliters_types::membudget::Kind::Heap,
        )
        .is_err()
        {
            h.rc = ErrorCode::NoMem as i32;
            return h;
        }

        h.create_private_vfs();

        if h.rc == ErrorCode::Ok as i32 {
            let mut b_retry = false;
            h.open_database(None, Some(&mut b_retry));
            if b_retry {
                h.open_database(None, None);
            }
        }

        let saved = if h.rc == ErrorCode::Ok as i32 {
            h.load_state()
        } else {
            None
        };

        if h.rc == ErrorCode::Ok as i32
            && let Some(ref st) = saved
        {
            if st.e_stage == 0 {
                h.delete_oal_file();
                h.init_phase_one_steps();
                h.set_stage(RbuStage::Oal);
            } else {
                let stage = RbuStage::from_i32(st.e_stage).unwrap_or(RbuStage::None);
                h.set_stage(stage);
                h.phase_one_step
                    .store(st.n_phase_one_step, Ordering::Relaxed);
            }
            h.n_progress = st.n_progress;
            h.bridge.set_oal_sz(st.i_oal_sz);
        }

        if h.rc == ErrorCode::Ok as i32
            && h.bridge.target_fd().is_some_and(|f| f.has_wal_fd())
        {
            if h.stage() == RbuStage::Oal {
                h.set_err_code_msg(ErrorCode::Error, "cannot update wal mode database");
            } else if h.stage() == RbuStage::Move {
                h.set_stage(RbuStage::Ckpt);
                h.n_step = 0;
            }
        }

        if h.rc == ErrorCode::Ok as i32
            && matches!(h.stage(), RbuStage::Oal | RbuStage::Move)
            && let Some(ref st) = saved
            && st.e_stage != 0
        {
            let cur_cookie = if h.is_vacuum() {
                h.bridge.rbu_fd().map(|f| f.cookie()).unwrap_or(0)
            } else {
                h.bridge.target_fd().map(|f| f.cookie()).unwrap_or(0)
            };
            if cur_cookie != st.i_cookie {
                let kind = if h.is_vacuum() { "vacuum" } else { "update" };
                h.set_err_code_msg(ErrorCode::Busy, format!("database modified during rbu {kind}"));
            }
        }

        if h.rc == ErrorCode::Ok as i32 {
            match h.stage() {
                RbuStage::Oal => {
                    if let Some(ref db_rbu) = h.db_rbu.clone()
                        && let Err(e) = db_rbu.execute("BEGIN")
                    {
                        h.set_err(e);
                    }
                    if h.rc == ErrorCode::Ok as i32
                        && let (Some(db_main), Some(db_rbu)) =
                            (h.db_main.clone(), h.db_rbu.clone())
                        && let Err(e) = h.objiter.first(&db_main, &db_rbu, h.is_vacuum())
                    {
                        h.set_err(e);
                    }
                    if h.rc == ErrorCode::Ok as i32 && h.objiter.z_tbl.is_none() {
                        h.rc = ErrorCode::Done as i32;
                        h.set_stage(RbuStage::Done);
                    } else {
                        if h.rc == ErrorCode::Ok as i32
                            && saved.as_ref().is_some_and(|s| s.e_stage == 0)
                            && h.is_vacuum()
                        {
                            h.copy_pragma("page_size");
                            h.copy_pragma("auto_vacuum");
                        }
                        if h.rc == ErrorCode::Ok as i32
                            && let Some(ref db_main) = h.db_main.clone()
                            && let Err(e) = db_main.execute("BEGIN IMMEDIATE")
                        {
                            h.set_err(e);
                        }
                        if h.rc == ErrorCode::Ok as i32
                            && let Some(ref st) = saved
                        {
                            h.setup_oal(st);
                        }
                    }
                }
                RbuStage::Move => {}
                RbuStage::Ckpt => {
                    if !h.is_vacuum()
                        && h.exclusive_checkpoint()
                        && let Some(ref db_main) = h.db_main.clone()
                    {
                        h.set_stage(RbuStage::Done);
                        if db_main.rbu_lock_main_exclusive().is_ok()
                            && let Some(tfd) = h.bridge.target_fd()
                        {
                            tfd.set_hold_exclusive(true);
                        }
                        h.set_stage(RbuStage::Ckpt);
                    }
                    h.setup_checkpoint(saved.as_ref());
                }
                RbuStage::Done => {
                    h.rc = ErrorCode::Done as i32;
                }
                _ => {
                    h.rc = ErrorCode::Corrupt as i32;
                }
            }
        }

        h
    }

    /// `sqlite3rbu_step` (`sqlite3rbu.c:3812-3937`).
    pub fn step(&mut self) -> i32 {
        match self.stage() {
            RbuStage::Oal => {
                if self.is_vacuum() && self.n_progress == 0 && self.rc == ErrorCode::Ok as i32 {
                    self.create_target_schema();
                    self.copy_pragma("user_version");
                    self.copy_pragma("application_id");
                }

                while self.rc == ErrorCode::Ok as i32 && self.objiter.z_tbl.is_some() {
                    let (Some(db_main), Some(db_rbu)) =
                        (self.db_main.clone(), self.db_rbu.clone())
                    else {
                        break;
                    };

                    if self.objiter.b_cleanup {
                        if !self.is_vacuum()
                            && self.objiter.indexed.is_some()
                            && let Some(ref dt) = self.objiter.z_data_tbl
                        {
                            let sql = format!(
                                "DELETE FROM {}.'rbu_tmp_{}'",
                                self.z_state_db,
                                escape_single_quoted(dt)
                            );
                            if let Err(e) = db_rbu.execute_params(&sql, &[]) {
                                self.set_err(e);
                                break;
                            }
                        }
                    } else {
                        if let Err(e) = self.objiter.prepare_all(
                            &db_main,
                            &db_rbu,
                            self.is_vacuum(),
                            self.z_state_db,
                            0,
                        ) {
                            self.set_err(e);
                            break;
                        }
                        if self.rc == ErrorCode::Ok as i32 {
                            let step_out = match self.objiter.p_select.as_mut() {
                                Some(s) => s.step(),
                                None => Err(SqliteError::new(
                                    ErrorCode::Internal,
                                    "missing RBU select stmt",
                                )),
                            };
                            match step_out {
                                Ok(StepResult::Row(row)) => {
                                    self.n_progress += 1;
                                    self.n_step += 1;
                                    let is_vac = self.is_vacuum();
                                    if let Err(e) = self.objiter.step_row(
                                        &db_main,
                                        &row,
                                        is_vac,
                                        &self.phase_one_step,
                                    ) {
                                        self.set_err(e);
                                    }
                                    return self.rc;
                                }
                                Ok(StepResult::Done) => {
                                    if let Some(ref mut s) = self.objiter.p_select
                                        && let Err(e) = s.reset()
                                    {
                                        // sqlite3rbu.c:3848: `p->rc = sqlite3_reset(pIter->pSelect)`
                                        // sets only `p->rc`, not `p->zErrmsg`.
                                        self.rc = e.code as i32;
                                        break;
                                    }
                                    self.n_step = 0;
                                }
                                Err(e) => {
                                    if let Some(ref mut s) = self.objiter.p_select {
                                        let _ = s.reset();
                                    }
                                    // sqlite3rbu.c:3848: `p->rc = sqlite3_reset(pIter->pSelect)`
                                    // sets only `p->rc`, not `p->zErrmsg`.
                                    self.rc = e.code as i32;
                                    break;
                                }
                            }
                        }
                    }

                    if let Err(e) = self.objiter.next(&db_main) {
                        self.set_err(e);
                        break;
                    }
                }

                if self.rc == ErrorCode::Ok as i32 {
                    self.save_state(RbuStage::Move);
                    self.incr_schema_cookie();
                    if self.rc == ErrorCode::Ok as i32
                        && let Some(ref db_main) = self.db_main.clone()
                        && let Err(e) = db_main.execute("COMMIT")
                    {
                        self.set_err(e);
                    }
                    if self.rc == ErrorCode::Ok as i32
                        && let Some(ref db_rbu) = self.db_rbu.clone()
                        && let Err(e) = db_rbu.execute("COMMIT")
                    {
                        self.set_err(e);
                    }
                    self.set_stage(RbuStage::Move);
                }
            }

            RbuStage::Move => {
                if self.rc == ErrorCode::Ok as i32 {
                    self.move_oal_file();
                    self.n_progress += 1;
                }
            }

            RbuStage::Ckpt if self.rc == ErrorCode::Ok as i32 => {
                let n_frame = self.bridge.frames_len() as i32;
                if self.n_step >= n_frame {
                    if let Some(tfd) = self.bridge.target_fd() {
                        if let Err(e) = tfd.real_sync_db(SyncFlags::Normal) {
                            self.set_err(e);
                        }
                        if self.rc == ErrorCode::Ok as i32 {
                            let max_f = self.bridge.max_frame();
                            if let Err(e) = tfd.shm_set_nbackfill(max_f) {
                                self.set_err(e);
                            }
                        }
                    }
                    if self.rc == ErrorCode::Ok as i32 {
                        self.set_stage(RbuStage::Done);
                        self.rc = ErrorCode::Done as i32;
                    }
                } else {
                    let pps = self.n_page_per_sector.max(1);
                    let mut first_sector: Option<u32> = None;
                    while self.n_step < n_frame && self.rc == ErrorCode::Ok as i32 {
                        let Some(frame) = self.bridge.frame_at(self.n_step as usize) else {
                            break;
                        };
                        let i_sector = (frame.db_page - 1) / pps;
                        if let Some(prev) = first_sector
                            && prev != i_sector
                        {
                            break;
                        }
                        first_sector = Some(i_sector);
                        self.checkpoint_frame(frame);
                        self.n_step += 1;
                    }
                }
                self.n_progress += 1;
            }

            _ => {}
        }
        self.rc
    }

    /// `rbuEditErrmsg` (`sqlite3rbu.c:4170-4186`): strips `rbu_imp_[0-9]*` from constraint errors.
    fn edit_errmsg(&mut self) {
        if self.rc != ErrorCode::Constraint as i32 {
            return;
        }
        let Some(ref msg) = self.z_errmsg else {
            return;
        };
        let bytes = msg.as_bytes();
        let mut out = String::with_capacity(msg.len());
        let mut i = 0usize;
        while i < bytes.len() {
            if bytes[i..].starts_with(b"rbu_imp_") {
                i += 8;
                while i < bytes.len() && bytes[i].is_ascii_digit() {
                    i += 1;
                }
            } else {
                let ch = msg[i..].chars().next().unwrap();
                out.push(ch);
                i += ch.len_utf8();
            }
        }
        self.z_errmsg = Some(out);
    }

    /// `sqlite3rbu_close` (`sqlite3rbu.c:4192-4252`).
    pub fn close(mut self) -> (i32, Option<String>) {
        if self.rc == ErrorCode::Ok as i32
            && self.stage() == RbuStage::Oal
            && let Some(ref db_main) = self.db_main.clone()
            && let Err(e) = db_main.execute("COMMIT")
        {
            self.set_err(e);
        }

        if self.rc == ErrorCode::Ok as i32
            && self.stage() == RbuStage::Ckpt
            && let Some(tfd) = self.bridge.target_fd()
            && let Err(e) = tfd.real_sync_db(SyncFlags::Normal)
        {
            self.set_err(e);
        }

        let cur_stage = self.stage();
        self.save_state(cur_stage);

        if self.rc == ErrorCode::Ok as i32
            && self.stage() == RbuStage::Oal
            && let Some(ref db_rbu) = self.db_rbu.clone()
            && let Err(e) = db_rbu.execute("COMMIT")
        {
            self.set_err(e);
        }

        self.objiter.finalize();

        if self.is_vacuum()
            && self.rc != ErrorCode::Ok as i32
            && let Some(ref db_rbu) = self.db_rbu.clone()
        {
            let res = db_rbu.execute("DELETE FROM stat.rbu_state");
            if self.rc == ErrorCode::Done as i32
                && let Err(e) = res
            {
                self.rc = e.code as i32;
            }
        }

        self.bridge.clear_fds();
        self.db_rbu = None;
        self.db_main = None;
        self.delete_private_vfs();
        self.a_buf.clear();
        self._a_buf_mem = None;

        self.edit_errmsg();
        (self.rc, self.z_errmsg.take())
    }

    /// `sqlite3rbu_savestate` (`sqlite3rbu.c:4300-4332`).
    pub fn savestate(&mut self) -> i32 {
        let mut rc = self.rc;
        if rc == ErrorCode::Done as i32 {
            return ErrorCode::Ok as i32;
        }
        let stage = self.stage();
        if stage == RbuStage::Oal
            && rc == ErrorCode::Ok as i32
            && let Some(ref db_main) = self.db_main.clone()
            && let Err(e) = db_main.execute("COMMIT")
        {
            rc = e.code as i32;
        }
        if rc == ErrorCode::Ok as i32
            && stage == RbuStage::Ckpt
            && let Some(tfd) = self.bridge.target_fd()
            && let Err(e) = tfd.real_sync_db(SyncFlags::Normal)
        {
            rc = e.code as i32;
        }

        self.rc = rc;
        self.save_state(stage);
        rc = self.rc;

        if stage == RbuStage::Oal {
            if rc == ErrorCode::Ok as i32
                && let Some(ref db_rbu) = self.db_rbu.clone()
                && let Err(e) = db_rbu.execute("COMMIT")
            {
                rc = e.code as i32;
            }
            if rc == ErrorCode::Ok as i32
                && let Some(ref db_rbu) = self.db_rbu.clone()
            {
                let z_begin = if self.is_vacuum() {
                    "BEGIN"
                } else {
                    "BEGIN IMMEDIATE"
                };
                if let Err(e) = db_rbu.execute(z_begin) {
                    rc = e.code as i32;
                }
            }
            if rc == ErrorCode::Ok as i32
                && let Some(ref db_main) = self.db_main.clone()
                && let Err(e) = db_main.execute("BEGIN IMMEDIATE")
            {
                rc = e.code as i32;
            }
        }
        self.rc = rc;
        rc
    }

    /// `sqlite3rbu_db(pRbu, bRbu)` (`sqlite3rbu.c:4152-4158`).
    pub fn db(&self, is_rbu: bool) -> Option<&Arc<Connection>> {
        if is_rbu {
            self.db_rbu.as_ref()
        } else {
            self.db_main.as_ref()
        }
    }

    /// `sqlite3rbu_progress` (`sqlite3rbu.c:4260-4262`).
    pub fn progress(&self) -> i64 {
        self.n_progress
    }

    /// `sqlite3rbu_bp_progress` (`sqlite3rbu.c:4268-4296`).
    pub fn bp_progress(&self) -> (i32, i32) {
        const MAX_PROGRESS: i64 = 10_000;
        match self.stage() {
            RbuStage::Oal => {
                let p1 = self.phase_one_step.load(Ordering::Relaxed);
                let one = if p1 > 0 {
                    ((MAX_PROGRESS * self.n_progress) / p1) as i32
                } else {
                    -1
                };
                (one, 0)
            }
            RbuStage::Move => (MAX_PROGRESS as i32, 0),
            RbuStage::Ckpt => {
                let n_frame = self.bridge.frames_len().max(1) as i64;
                let two = ((MAX_PROGRESS * i64::from(self.n_step)) / n_frame) as i32;
                (MAX_PROGRESS as i32, two)
            }
            RbuStage::Done => (MAX_PROGRESS as i32, MAX_PROGRESS as i32),
            _ => (0, 0),
        }
    }

    /// `sqlite3rbu_state` (`sqlite3rbu.c:4302-4326`).
    pub fn state(&self) -> i32 {
        if self.rc != ErrorCode::Ok as i32 && self.rc != ErrorCode::Done as i32 {
            return SQLITE_RBU_STATE_ERROR;
        }
        match self.stage() {
            RbuStage::Oal => SQLITE_RBU_STATE_OAL,
            RbuStage::Move => SQLITE_RBU_STATE_MOVE,
            RbuStage::Ckpt => SQLITE_RBU_STATE_CHECKPOINT,
            RbuStage::Done => SQLITE_RBU_STATE_DONE,
            _ => SQLITE_RBU_STATE_ERROR,
        }
    }

    /// `sqlite3rbu_temp_size` (`sqlite3rbu.c:5566-5568`).
    pub fn temp_size(&self) -> i64 {
        self.bridge.sz_temp()
    }

    /// `sqlite3rbu_temp_size_limit` (`sqlite3rbu.c:5559-5564`).
    pub fn temp_size_limit(&self, n: i64) -> i64 {
        self.bridge.set_sz_temp_limit(n)
    }

    /// `sqlite3rbu_rename_handler` (`sqlite3rbu.c:4376-4388`).
    pub fn set_rename_handler(&mut self, handler: Option<RbuRenameHandler>) {
        self.rename_handler = handler;
    }
}

impl Drop for Sqlite3Rbu {
    fn drop(&mut self) {
        self.objiter.finalize();
        self.bridge.clear_fds();
        self.db_rbu = None;
        self.db_main = None;
        self.delete_private_vfs();
    }
}
