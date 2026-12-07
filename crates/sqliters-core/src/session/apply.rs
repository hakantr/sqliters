//! `sqlite3changeset_apply[_v2/_v3][_strm]` ported from `ext/session/sqlite3session.c` lines
//! 4399-6125: the apply context, the conflict handler, the retry of deferred constraint
//! failures and the rebase blob. Line numbers in the comments are those of that file.

use std::collections::VecDeque;

use sqliters_types::Value;

use super::record::{ConnSql, SQLITE_ERROR, SQLITE_SCHEMA, rc_of, session_select_sql, session_table_info};
use super::*;
use crate::{Connection, Statement, StepResult};

pub const SQLITE_CONSTRAINT: i32 = 19;
pub const SQLITE_ABORT: i32 = 4;

pub const SQLITE_CHANGESET_DATA: i32 = 1;
pub const SQLITE_CHANGESET_NOTFOUND: i32 = 2;
pub const SQLITE_CHANGESET_CONFLICT: i32 = 3;
pub const SQLITE_CHANGESET_CONSTRAINT: i32 = 4;
pub const SQLITE_CHANGESET_FOREIGN_KEY: i32 = 5;

pub const SQLITE_CHANGESET_OMIT: i32 = 0;
pub const SQLITE_CHANGESET_REPLACE: i32 = 1;
pub const SQLITE_CHANGESET_ABORT: i32 = 2;

pub const SQLITE_CHANGESETAPPLY_NOSAVEPOINT: i32 = 0x0001;
pub const SQLITE_CHANGESETAPPLY_INVERT: i32 = 0x0002;
pub const SQLITE_CHANGESETAPPLY_IGNORENOOP: i32 = 0x0004;
pub const SQLITE_CHANGESETAPPLY_FKNOACTION: i32 = 0x0008;
pub const SQLITE_CHANGESETAPPLY_NOUPDATELOOP: i32 = 0x0010;

/// `SQLITE_DBSTATUS_DEFERRED_FKS`
const SQLITE_DBSTATUS_DEFERRED_FKS: i32 = 10;

/// `xConflict`
pub type XConflict<'a> = &'a mut dyn FnMut(i32, &ChangesetIter) -> i32;
/// `xFilter` (v1, v2)
pub type XFilter<'a> = Option<&'a mut dyn FnMut(&str) -> bool>;
/// `xFilterIter` (v3)
pub type XFilterIter<'a> = Option<&'a mut dyn FnMut(&ChangesetIter) -> bool>;

/// `SESSION_UPDATE_CACHE_SZ` (line 4468)
const SESSION_UPDATE_CACHE_SZ: usize = 12;

/// `struct SessionUpdate` (line 4447)
struct SessionUpdate {
    stmt: Statement,
    mask: Vec<u32>,
    /// The `sqlite3_malloc(nByte)` of the entry (line 4527)
    _guard: sqliters_types::membudget::MemGuard,
}

/// `struct SessionApplyCtx` (line 4455)
struct SessionApplyCtx<'a> {
    db: &'a Connection,
    p_delete: Option<Statement>,
    p_insert: Option<Statement>,
    p_select: Option<Statement>,
    /// The row `p_select` is positioned on
    select_row: Option<Vec<Value>>,
    n_col: usize,
    az_col: Vec<String>,
    ab_pk: Vec<u8>,
    /// The block `sessionTableInfo()` allocated for `az_col` (`sqlite3_free(sApply.azCol)`)
    tab_guard: Option<sqliters_types::membudget::MemGuard>,
    /// `pUp`: the cache of UPDATE statements, most recently used first
    p_up: VecDeque<SessionUpdate>,
    /// `aUpdateMask` (line 4441): the allocation of `sessionUpdateFind()`
    a_update_mask: Option<sqliters_types::membudget::MemGuard>,
    b_stat1: bool,
    b_defer_constraints: bool,
    b_invert_constraints: bool,
    constraints: SessionBuffer,
    rebase: SessionBuffer,
    b_rebase_started: bool,
    b_rebase: bool,
    b_ignore_noop: bool,
    b_no_update_loop: bool,
    b_rowid: bool,
    z_err: Option<String>,
}

/// `sessionPrepare()` (line 2864)
fn session_prepare(db: &Connection, z_err: Option<&mut Option<String>>, sql: &str) -> Result<Statement, i32> {
    match db.prepare(sql) {
        Ok(s) => Ok(s),
        Err(e) => {
            if let Some(z) = z_err {
                // *pzErrmsg = sqlite3_mprintf("%s", sqlite3_errmsg(db)) (line 2877): left 0 if refused
                *z = super::malloc64(e.message.len() + 1).is_ok().then(|| e.message.clone());
            }
            Err(rc_of(&e))
        }
    }
}

/// `sqlite3_step()` + `sqlite3_reset()`: the result code of the reset
fn step_reset(stmt: &mut Statement) -> i32 {
    let r = stmt.step();
    let rr = stmt.reset();
    match r {
        Err(e) => rc_of(&e),
        Ok(_) => match rr {
            Ok(()) => SQLITE_OK,
            Err(e) => rc_of(&e),
        },
    }
}

fn exec(db: &Connection, sql: &str) -> i32 {
    match db.execute(sql) {
        Ok(_) => SQLITE_OK,
        Err(e) => rc_of(&e),
    }
}

/// `sessionBindValue()` (line 4752)
fn session_bind_value(stmt: &mut Statement, i: usize, v: &Value) -> i32 {
    match stmt.bind(i, v.clone()) {
        Ok(_) => SQLITE_OK,
        Err(e) => rc_of(&e),
    }
}

/// `sessionBindRow()` (line 4768): `old` selects `sqlite3changeset_old` (else `_new`).
fn session_bind_row(it: &ChangesetIter, old: bool, n_col: usize, ab_pk: Option<&[u8]>, stmt: &mut Statement) -> i32 {
    let mut rc = SQLITE_OK;
    let mut i = 0;
    while rc == SQLITE_OK && i < n_col {
        if ab_pk.is_none_or(|pk| pk[i] != 0) {
            let v = if old { it.old(i as i32) } else { it.new_value(i as i32) };
            match v.ok().flatten() {
                None => rc = SQLITE_CORRUPT,
                Some(v) => rc = session_bind_value(stmt, i + 1, v),
            }
        }
        i += 1;
    }
    rc
}

impl SessionApplyCtx<'_> {
    /// `sessionUpdateFind()` (line 4468): the UPDATE statement for the current change, moved to
    /// the front of the cache.
    fn update_find(&mut self, it: &ChangesetIter, b_patchset: bool) -> Result<(), i32> {
        let n_col = it.n_col;
        let n_u32 = (n_col + 33) / 32;
        // p->aUpdateMask = sqlite3_malloc(nU32*sizeof(u32)) (line 4478), once per table
        if self.a_update_mask.is_none() {
            self.a_update_mask = Some(super::malloc64(n_u32 * 4)?);
        }
        let mut mask = vec![0u32; n_u32];
        let mut rc = SQLITE_CORRUPT;
        for ii in 0..n_col {
            if it.ap_value[n_col + ii].is_some() {
                mask[ii / 32] |= 1 << (ii % 32);
                rc = SQLITE_OK;
            }
        }
        if rc != SQLITE_OK {
            return Err(rc);
        }
        if b_patchset {
            mask[n_col / 32] |= 1 << (n_col % 32);
        }
        if let Some(pos) = self.p_up.iter().position(|u| u.mask == mask) {
            let u = self.p_up.remove(pos).expect("cached statement");
            self.p_up.push_front(u);
            return Ok(());
        }
        if self.p_up.len() >= SESSION_UPDATE_CACHE_SZ {
            self.p_up.pop_back();
        }
        // pUp = sqlite3_malloc(nByte), nByte = sizeof(SessionUpdate) * nU32*sizeof(u32) (line 4526)
        let guard = super::malloc64(std::mem::size_of::<SessionUpdate>() * n_u32 * 4)?;
        let z_tab = it.z_tab.as_deref().unwrap_or("");
        let b_stat1 = z_tab.eq_ignore_ascii_case("sqlite_stat1");
        let mut rc = SQLITE_OK;
        let mut buf = SessionBuffer::new();
        append_str(&mut buf, "UPDATE main.", &mut rc);
        append_ident(&mut buf, z_tab, &mut rc);
        append_str(&mut buf, " SET ", &mut rc);
        // Create the assignments part of the UPDATE
        let mut z_sep = "";
        for ii in 0..n_col {
            if self.ab_pk[ii] == 0 && it.ap_value[n_col + ii].is_some() {
                append_str(&mut buf, z_sep, &mut rc);
                append_ident(&mut buf, &self.az_col[ii], &mut rc);
                append_str(&mut buf, " = ?", &mut rc);
                append_integer(&mut buf, (ii * 2 + 1) as i32, &mut rc);
                z_sep = ", ";
            }
        }
        // Create the WHERE clause part of the UPDATE
        z_sep = "";
        append_str(&mut buf, " WHERE ", &mut rc);
        for ii in 0..n_col {
            if self.ab_pk[ii] != 0 || (!b_patchset && it.ap_value[ii].is_some()) {
                append_str(&mut buf, z_sep, &mut rc);
                if b_stat1 && ii == 1 {
                    append_str(
                        &mut buf,
                        "idx IS CASE WHEN length(?4)=0 AND typeof(?4)='blob' THEN NULL ELSE ?4 END ",
                        &mut rc,
                    );
                } else {
                    append_ident(&mut buf, &self.az_col[ii], &mut rc);
                    append_str(&mut buf, " IS ?", &mut rc);
                    append_integer(&mut buf, (ii * 2 + 2) as i32, &mut rc);
                }
                z_sep = " AND ";
            }
        }
        if rc != SQLITE_OK {
            return Err(rc);
        }
        let buf = String::from_utf8_lossy(&buf).into_owned();
        let stmt = session_prepare(self.db, Some(&mut self.z_err), &buf)?;
        self.p_up.push_front(SessionUpdate { stmt, mask, _guard: guard });
        Ok(())
    }

    /// `sessionUpdateFree()` (line 4604)
    fn update_free(&mut self) {
        self.p_up.clear();
        self.a_update_mask = None;
    }

    /// `sessionDeleteRow()` (line 4612)
    fn delete_row(&mut self, z_tab: &str) -> i32 {
        let mut rc = SQLITE_OK;
        let mut buf = SessionBuffer::new();
        append_str(&mut buf, "DELETE FROM main.", &mut rc);
        append_ident(&mut buf, z_tab, &mut rc);
        append_str(&mut buf, " WHERE ", &mut rc);
        let mut z_sep = "";
        let mut n_pk = 0;
        for i in 0..self.n_col {
            if self.ab_pk[i] != 0 {
                n_pk += 1;
                append_str(&mut buf, z_sep, &mut rc);
                append_ident(&mut buf, &self.az_col[i], &mut rc);
                append_str(&mut buf, " = ?", &mut rc);
                append_integer(&mut buf, (i + 1) as i32, &mut rc);
                z_sep = " AND ";
            }
        }
        if n_pk < self.n_col {
            append_str(&mut buf, " AND (?", &mut rc);
            append_integer(&mut buf, (self.n_col + 1) as i32, &mut rc);
            append_str(&mut buf, " OR ", &mut rc);
            z_sep = "";
            for i in 0..self.n_col {
                if self.ab_pk[i] == 0 {
                    append_str(&mut buf, z_sep, &mut rc);
                    append_ident(&mut buf, &self.az_col[i], &mut rc);
                    append_str(&mut buf, " IS ?", &mut rc);
                    append_integer(&mut buf, (i + 1) as i32, &mut rc);
                    z_sep = "AND ";
                }
            }
            append_str(&mut buf, ")", &mut rc);
        }
        if rc != SQLITE_OK {
            return rc;
        }
        let buf = String::from_utf8_lossy(&buf).into_owned();
        match session_prepare(self.db, Some(&mut self.z_err), &buf) {
            Ok(s) => {
                self.p_delete = Some(s);
                SQLITE_OK
            }
            Err(rc) => rc,
        }
    }

    /// `sessionSelectRow()` (line 4658)
    fn select_row_stmt(&mut self, z_tab: &str) -> i32 {
        let sql = match session_select_sql(self.b_ignore_noop, "main", z_tab, self.n_col, &self.az_col, &self.ab_pk, true) {
            Ok(s) => s,
            Err(rc) => return rc,
        };
        match session_prepare(self.db, Some(&mut self.z_err), &sql) {
            Ok(s) => {
                self.p_select = Some(s);
                SQLITE_OK
            }
            Err(rc) => rc,
        }
    }

    /// `sessionInsertRow()` (line 4672)
    fn insert_row(&mut self, z_tab: &str) -> i32 {
        let mut rc = SQLITE_OK;
        let mut buf = SessionBuffer::new();
        append_str(&mut buf, "INSERT INTO main.", &mut rc);
        append_ident(&mut buf, z_tab, &mut rc);
        append_str(&mut buf, "(", &mut rc);
        for i in 0..self.n_col {
            if i != 0 {
                append_str(&mut buf, ", ", &mut rc);
            }
            append_ident(&mut buf, &self.az_col[i], &mut rc);
        }
        append_str(&mut buf, ") VALUES(?", &mut rc);
        for _ in 1..self.n_col {
            append_str(&mut buf, ", ?", &mut rc);
        }
        append_str(&mut buf, ")", &mut rc);
        if rc != SQLITE_OK {
            return rc;
        }
        let buf = String::from_utf8_lossy(&buf).into_owned();
        match session_prepare(self.db, Some(&mut self.z_err), &buf) {
            Ok(s) => {
                self.p_insert = Some(s);
                SQLITE_OK
            }
            Err(rc) => rc,
        }
    }

    /// `sessionStat1Sql()` (line 4702)
    fn stat1_sql(&mut self) -> i32 {
        let mut rc = self.select_row_stmt("sqlite_stat1");
        if rc == SQLITE_OK {
            match session_prepare(
                self.db,
                None,
                "INSERT INTO main.sqlite_stat1 VALUES(?1, \
                 CASE WHEN length(?2)=0 AND typeof(?2)='blob' THEN NULL ELSE ?2 END, ?3)",
            ) {
                Ok(s) => self.p_insert = Some(s),
                Err(r) => rc = r,
            }
        }
        if rc == SQLITE_OK {
            match session_prepare(
                self.db,
                None,
                "DELETE FROM main.sqlite_stat1 WHERE tbl=?1 AND idx IS \
                 CASE WHEN length(?2)=0 AND typeof(?2)='blob' THEN NULL ELSE ?2 END \
                 AND (?4 OR stat IS ?3)",
            ) {
                Ok(s) => self.p_delete = Some(s),
                Err(r) => rc = r,
            }
        }
        rc
    }

    /// `sessionSeekToRow()` (line 4806): `SQLITE_ROW` (the row is in `select_row`), or the
    /// result of the reset.
    fn seek_to_row(&mut self, it: &ChangesetIter) -> i32 {
        let n_col = it.n_col;
        let op = it.op;
        let b_ignore_noop = self.b_ignore_noop;
        let p_select = self.p_select.as_mut().expect("SELECT statement");
        let _ = p_select.clear_bindings();
        let mut rc = session_bind_row(it, op != SQLITE_INSERT, n_col, Some(&self.ab_pk), p_select);
        if op != SQLITE_DELETE && b_ignore_noop {
            let mut ii = 0;
            while rc == SQLITE_OK && ii < n_col {
                if self.ab_pk[ii] == 0 {
                    let p_val = it.new_value(ii as i32).ok().flatten();
                    let _ = p_select.bind(ii + 1 + n_col, Value::Integer(p_val.is_none() as i64));
                    if let Some(v) = p_val {
                        rc = session_bind_value(p_select, ii + 1, v);
                    }
                }
                ii += 1;
            }
        }
        if rc == SQLITE_OK {
            match p_select.step() {
                Ok(StepResult::Row(r)) => {
                    self.select_row = Some(r.into_values());
                    rc = SQLITE_ROW;
                }
                Ok(StepResult::Done) => rc = if p_select.reset().is_ok() { SQLITE_OK } else { SQLITE_ERROR },
                Err(e) => {
                    let _ = p_select.reset();
                    rc = rc_of(&e);
                }
            }
        }
        rc
    }

    /// `sessionRebaseAdd()` (line 4900)
    fn rebase_add(&mut self, e_type: i32, it: &ChangesetIter) -> i32 {
        let mut rc = SQLITE_OK;
        if self.b_rebase {
            let e_op = it.op;
            if !self.b_rebase_started {
                // Append a table-header to the rebase buffer
                let z_tab = it.z_tab.as_deref().unwrap_or("");
                append_byte(&mut self.rebase, b'T', &mut rc);
                append_varint(&mut self.rebase, self.n_col as i32, &mut rc);
                append_blob(&mut self.rebase, &self.ab_pk[..self.n_col], &mut rc);
                let mut z = z_tab.as_bytes().to_vec();
                z.push(0);
                append_blob(&mut self.rebase, &z, &mut rc);
                self.b_rebase_started = true;
            }
            append_byte(&mut self.rebase, if e_op == SQLITE_DELETE { SQLITE_DELETE } else { SQLITE_INSERT }, &mut rc);
            append_byte(&mut self.rebase, (e_type == SQLITE_CHANGESET_REPLACE) as u8, &mut rc);
            for i in 0..self.n_col {
                let p_val = if e_op == SQLITE_DELETE || (e_op == SQLITE_UPDATE && self.ab_pk[i] != 0) {
                    it.old(i as i32).ok().flatten()
                } else {
                    it.new_value(i as i32).ok().flatten()
                };
                append_value(&mut self.rebase, p_val, &mut rc);
            }
        }
        rc
    }

    /// `sessionConflictHandler()` (line 4957)
    fn conflict_handler(
        &mut self,
        e_type: i32,
        it: &mut ChangesetIter,
        x_conflict: XConflict<'_>,
        mut pb_replace: Option<&mut bool>,
    ) -> i32 {
        let mut res = SQLITE_CHANGESET_OMIT;
        let op = it.op;
        if self.b_defer_constraints && e_type == SQLITE_CHANGESET_CONFLICT {
            // We are in the first pass. Defer this change until a later pass
            let (a, b) = (it.in_.i_current, it.in_.i_next);
            let mut rc = SQLITE_OK;
            append_blob(&mut self.constraints, &it.in_.buf[a..b], &mut rc);
            return rc;
        }
        let mut rc = if pb_replace.is_some() { self.seek_to_row(it) } else { SQLITE_OK };
        if rc == SQLITE_ROW {
            // There exists another row with the new.* primary key.
            let noop = self.b_ignore_noop && {
                let row = self.select_row.as_ref().expect("conflict row");
                vint_of(row.last()) != 0
            };
            if !noop {
                it.conflict = self.select_row.clone();
                res = x_conflict(e_type, it);
                it.conflict = None;
            }
            rc = match self.p_select.as_mut().expect("SELECT statement").reset() {
                Ok(()) => SQLITE_OK,
                Err(e) => rc_of(&e),
            };
        } else if rc == SQLITE_OK {
            if !self.b_ignore_noop || op != SQLITE_DELETE || e_type == SQLITE_CHANGESET_CONFLICT {
                // No other row with the new.* primary key.
                res = x_conflict(e_type + 1, it);
                if res == SQLITE_CHANGESET_REPLACE {
                    rc = SQLITE_MISUSE;
                }
            }
        }
        if rc == SQLITE_OK {
            match res {
                SQLITE_CHANGESET_REPLACE => {
                    if let Some(b) = pb_replace.as_mut() {
                        **b = true;
                    }
                }
                SQLITE_CHANGESET_OMIT => {}
                SQLITE_CHANGESET_ABORT => rc = SQLITE_ABORT,
                _ => rc = SQLITE_MISUSE,
            }
            if rc == SQLITE_OK {
                rc = self.rebase_add(res, it);
            }
        }
        rc
    }

    /// `sessionApplyOneOp()` (line 5053)
    fn apply_one_op(
        &mut self,
        it: &mut ChangesetIter,
        x_conflict: XConflict<'_>,
        pb_replace: Option<&mut bool>,
        pb_retry: Option<&mut bool>,
    ) -> i32 {
        let n_col = it.n_col;
        let op = it.op;
        let mut rc;
        if op == SQLITE_DELETE {
            // Bind values to the DELETE statement. If conflict handling is required, bind
            // values for all columns and set bound variable (nCol+1) to true. Otherwise, only
            // bind the PK columns and set (nCol+1) to false.
            let b_patch = it.b_patchset;
            let has_retry = pb_retry.is_some();
            let ab_pk = self.ab_pk.clone();
            let p_delete = self.p_delete.as_mut().expect("DELETE statement");
            rc = session_bind_row(it, true, n_col, if b_patch { Some(&ab_pk) } else { None }, p_delete);
            if rc == SQLITE_OK && p_delete.parameter_count() > n_col {
                rc = session_bind_value(p_delete, n_col + 1, &Value::Integer((!has_retry || b_patch) as i64));
            }
            if rc != SQLITE_OK {
                return rc;
            }
            rc = step_reset(p_delete);
            if rc == SQLITE_OK && self.db.changes() == 0 {
                rc = self.conflict_handler(SQLITE_CHANGESET_DATA, it, x_conflict, pb_retry);
            } else if (rc & 0xff) == SQLITE_CONSTRAINT {
                rc = self.conflict_handler(SQLITE_CHANGESET_CONFLICT, it, x_conflict, None);
            }
        } else if op == SQLITE_UPDATE {
            let b_patchset = pb_retry.is_none() || it.b_patchset;
            rc = match self.update_find(it, b_patchset) {
                Ok(()) => SQLITE_OK,
                Err(r) => r,
            };
            if rc == SQLITE_OK {
                let ab_pk = self.ab_pk.clone();
                let p_up = &mut self.p_up.front_mut().expect("UPDATE statement").stmt;
                let mut i = 0;
                while rc == SQLITE_OK && i < n_col {
                    let p_old = it.ap_value[i].as_ref();
                    let p_new = it.ap_value[n_col + i].as_ref();
                    if let Some(o) = p_old
                        && (ab_pk[i] != 0 || !b_patchset)
                    {
                        rc = session_bind_value(p_up, i * 2 + 2, o);
                    }
                    if rc == SQLITE_OK
                        && let Some(n) = p_new
                    {
                        rc = session_bind_value(p_up, i * 2 + 1, n);
                    }
                    i += 1;
                }
            }
            if rc != SQLITE_OK {
                return rc;
            }
            rc = step_reset(&mut self.p_up.front_mut().expect("UPDATE statement").stmt);
            if rc == SQLITE_OK && self.db.changes() == 0 {
                rc = self.conflict_handler(SQLITE_CHANGESET_DATA, it, x_conflict, pb_retry);
            } else if (rc & 0xff) == SQLITE_CONSTRAINT {
                rc = self.conflict_handler(SQLITE_CHANGESET_CONFLICT, it, x_conflict, None);
            }
        } else {
            // INSERT
            rc = SQLITE_OK;
            if self.b_stat1 {
                // Check if there is a conflicting row. For sqlite_stat1, this needs to be
                // done using a SELECT, as there is no PRIMARY KEY in the database schema.
                rc = self.seek_to_row(it);
                if rc == SQLITE_ROW {
                    rc = SQLITE_CONSTRAINT;
                    let _ = self.p_select.as_mut().expect("SELECT statement").reset();
                }
            }
            if rc == SQLITE_OK {
                let p_insert = self.p_insert.as_mut().expect("INSERT statement");
                rc = session_bind_row(it, false, n_col, None, p_insert);
                if rc != SQLITE_OK {
                    return rc;
                }
                rc = step_reset(p_insert);
            }
            if (rc & 0xff) == SQLITE_CONSTRAINT {
                rc = self.conflict_handler(SQLITE_CHANGESET_CONFLICT, it, x_conflict, pb_replace);
            }
        }
        rc
    }

    /// `sessionApplyOneWithRetry()` (line 5180)
    fn apply_one_with_retry(&mut self, it: &mut ChangesetIter, x_conflict: XConflict<'_>) -> i32 {
        let mut b_replace = false;
        let mut b_retry = false;
        let mut rc = self.apply_one_op(it, &mut *x_conflict, Some(&mut b_replace), Some(&mut b_retry));
        if rc == SQLITE_OK {
            if b_retry {
                rc = self.apply_one_op(it, &mut *x_conflict, None, None);
            } else if b_replace {
                // Conflict handler returned CHANGESET_REPLACE. Delete the conflicting row and
                // then retry the insert, in a savepoint.
                rc = exec(self.db, "SAVEPOINT replace_op");
                if rc == SQLITE_OK {
                    let n_col = self.n_col;
                    let ab_pk = self.ab_pk.clone();
                    let p_delete = self.p_delete.as_mut().expect("DELETE statement");
                    rc = session_bind_row(it, false, n_col, Some(&ab_pk), p_delete);
                    let _ = p_delete.bind(n_col + 1, Value::Integer(1));
                    if rc == SQLITE_OK {
                        rc = step_reset(p_delete);
                    }
                    if rc == SQLITE_OK {
                        rc = self.apply_one_op(it, &mut *x_conflict, None, None);
                    }
                    if rc != SQLITE_OK {
                        exec(self.db, "ROLLBACK TO replace_op");
                    }
                    let rc2 = exec(self.db, "RELEASE replace_op");
                    if rc == SQLITE_OK {
                        rc = rc2;
                    }
                }
            }
        }
        rc
    }

    /// `sessionRetryIterInit()` (line 5240)
    fn retry_iter_init(&self, retry: &[u8], b_patchset: bool, z_tab: &str) -> Result<ChangesetIter, i32> {
        let mut it =
            ChangesetIter::start(SessionInput::from_bytes(retry), self.b_invert_constraints, true)?;
        it.b_patchset = b_patchset;
        it.z_tab = Some(z_tab.to_owned());
        it.n_col = self.n_col;
        it.ab_pk = self.ab_pk.clone();
        let rc = it.grow_tblhdr_for_retry(self.n_col);
        if rc != SQLITE_OK {
            it.finalize();
            return Err(rc);
        }
        it.ap_value = vec![None; 2 * self.n_col];
        Ok(it)
    }

    /// `sessionApplyRetryBuffer()` (line 5282)
    fn apply_retry_buffer(
        &mut self,
        retry: &[u8],
        i_skip: i64,
        b_patchset: bool,
        z_tab: &str,
        x_conflict: XConflict<'_>,
    ) -> i32 {
        let mut it = match self.retry_iter_init(retry, b_patchset, z_tab) {
            Ok(it) => it,
            Err(rc) => return rc,
        };
        let mut rc = SQLITE_OK;
        let mut ii: i64 = 0;
        while rc == SQLITE_OK && it.next() == SQLITE_ROW {
            if ii != i_skip {
                rc = self.apply_one_with_retry(&mut it, &mut *x_conflict);
            }
            ii += 1;
        }
        let rc2 = it.finalize();
        if rc == SQLITE_OK {
            rc = rc2;
        }
        rc
    }

    /// `sessionUniqueColumns()` (line 5330)
    fn unique_columns(&mut self, z_tab: &str) -> Result<Vec<u8>, i32> {
        let mut a_unique = vec![0u8; self.n_col];
        let q = |s: &str| s.replace('\'', "''");
        let list = match ConnSql(self.db).rows_for_apply(&format!("PRAGMA main.index_list('{}')", q(z_tab))) {
            Ok(r) => r,
            Err((rc, msg)) => {
                self.z_err = Some(msg);
                return Err(rc);
            }
        };
        for row in &list {
            let z_idx = text_of(row.get(1));
            let b_unique = vint_of(row.get(2));
            let b_partial = vint_of(row.get(4));
            if b_unique == 0 {
                continue;
            }
            let info = match ConnSql(self.db)
                .rows_for_apply(&format!("PRAGMA main.index_xinfo('{}')", q(z_idx.as_deref().unwrap_or(""))))
            {
                Ok(r) => r,
                Err((rc, msg)) => {
                    self.z_err = Some(msg);
                    return Err(rc);
                }
            };
            for r in &info {
                let i_cid = vint_of(r.get(1));
                let z_col = text_of(r.get(2));
                let b_key = vint_of(r.get(5));
                if b_key == 0 {
                    continue;
                }
                for ii in 0..self.n_col {
                    if b_partial != 0
                        || i_cid == -2
                        || z_col.as_deref().is_some_and(|c| c.eq_ignore_ascii_case(&self.az_col[ii]))
                    {
                        a_unique[ii] = 1;
                    }
                }
            }
        }
        Ok(a_unique)
    }

    /// `sessionUpdateToUpdate()` (line 5370): the UPDATE that sets the final values, after an
    /// UPDATE that sets random values for UNIQUE columns.
    fn update_to_update(&mut self, z_tab: &str, p_up: &ChangesetIter) -> (i32, Option<Statement>) {
        // aUnique = sqlite3_malloc64(pApply->nCol) (line 5464); freed when the function returns
        let _a_unique_guard = match super::malloc64(self.n_col) {
            Ok(g) => g,
            Err(rc) => return (rc, None),
        };
        let a_unique = match self.unique_columns(z_tab) {
            Ok(a) => a,
            Err(rc) => return (rc, None),
        };
        let mut rc = SQLITE_OK;
        let mut randset = SessionBuffer::new();
        let mut upset = SessionBuffer::new();
        let mut where_ = SessionBuffer::new();
        for ii in 0..self.n_col {
            if rc != SQLITE_OK {
                break;
            }
            if self.ab_pk[ii] != 0 {
                if !where_.is_empty() {
                    append_str(&mut where_, " AND ", &mut rc);
                }
                append_ident(&mut where_, &self.az_col[ii], &mut rc);
                append_printf(&mut where_, &mut rc, &format!(" IS ?{}", ii + 1));
            } else if let Some(p_new) = p_up.ap_value[p_up.n_col + ii].as_ref() {
                if a_unique[ii] != 0 {
                    let z_rand = match p_new {
                        Value::Null => "NULL",
                        Value::Text(_) | Value::RawText(_) => "CAST(random() AS TEXT)",
                        Value::Blob(_) => "unhex(hex(random()))",
                        _ => "random()",
                    };
                    if !randset.is_empty() {
                        append_str(&mut randset, ", ", &mut rc);
                    }
                    append_ident(&mut randset, &self.az_col[ii], &mut rc);
                    append_str(&mut randset, " = ", &mut rc);
                    append_str(&mut randset, z_rand, &mut rc);
                }
                if !upset.is_empty() {
                    append_str(&mut upset, ", ", &mut rc);
                }
                append_ident(&mut upset, &self.az_col[ii], &mut rc);
                append_printf(&mut upset, &mut rc, &format!(" = ?{}", ii + 1));
            }
        }
        if rc == SQLITE_OK && randset.is_empty() {
            // None of the columns modified by this change are part of a UNIQUE constraint.
            rc = SQLITE_CONSTRAINT;
        }
        // sessionPrepareMprintf(&rc, db, &pRand, &zErr, "UPDATE main.\"%w\" SET %s WHERE %s", ...)
        let z_w = z_tab.replace('"', "\"\"");
        let text = |b: &SessionBuffer| String::from_utf8_lossy(b).into_owned();
        let prepare_mprintf = |this: &mut Self, rc: &mut i32, set: &SessionBuffer| -> Option<Statement> {
            if *rc != SQLITE_OK {
                return None;
            }
            let z_sql = format!("UPDATE main.\"{z_w}\" SET {} WHERE {}", text(set), text(&where_));
            match super::mprintf(z_sql) {
                Err(e) => {
                    *rc = e;
                    None
                }
                Ok((z_sql, _g)) => match session_prepare(this.db, Some(&mut this.z_err), &z_sql) {
                    Ok(s) => Some(s),
                    Err(e) => {
                        *rc = e;
                        None
                    }
                },
            }
        };
        let p_rand = prepare_mprintf(self, &mut rc, &randset);
        let p_ret = prepare_mprintf(self, &mut rc, &upset);
        if rc != SQLITE_OK {
            if let Some(s) = p_rand {
                let _ = s.finalize();
            }
            return (rc, None);
        }
        let (mut p_rand, mut p_ret) = (p_rand.expect("pRand"), p_ret.expect("pRet"));
        rc = session_bind_row(p_up, true, self.n_col, Some(&self.ab_pk), &mut p_rand);
        if rc == SQLITE_OK {
            rc = session_bind_row(p_up, true, self.n_col, Some(&self.ab_pk), &mut p_ret);
        }
        let mut ii = 0;
        while rc == SQLITE_OK && ii < self.n_col {
            let p_new = p_up.ap_value[p_up.n_col + ii].as_ref();
            if self.ab_pk[ii] == 0
                && let Some(n) = p_new
            {
                rc = session_bind_value(&mut p_ret, ii + 1, n);
            }
            ii += 1;
        }
        if rc == SQLITE_OK {
            rc = step_reset(&mut p_rand);
        }
        let _ = p_rand.finalize();
        if rc != SQLITE_OK {
            return (rc, None);
        }
        (rc, Some(p_ret))
    }

    /// `sessionRetryConstraints()` (line 5524)
    fn retry_constraints(&mut self, b_patchset: bool, z_tab: Option<&str>, x_conflict: XConflict<'_>) -> i32 {
        let mut rc = SQLITE_OK;
        let mut i_update: i64 = 0;
        let tab = z_tab.unwrap_or("");
        // Loop until no more constraints can be retried.
        while !self.constraints.is_empty() {
            let cons = std::mem::take(&mut self.constraints);
            rc = self.apply_retry_buffer(&cons, -1, b_patchset, tab, &mut *x_conflict);
            if rc != SQLITE_OK {
                break;
            }
            if self.constraints.len() >= cons.len() {
                break;
            }
        }
        // If there are still constraint failures, try ordering the UPDATE operations.
        while rc == SQLITE_OK && !self.constraints.is_empty() && !self.b_no_update_loop {
            let mut cons = SessionBuffer::new();
            let mut p_update: Option<Statement> = None;
            let mut i_skip: i64 = 0;
            let mut b_constraint = false;
            let mut p_up = match self.retry_iter_init(&self.constraints.to_vec(), b_patchset, tab) {
                Ok(it) => it,
                Err(e) => {
                    rc = e;
                    break;
                }
            };
            let mut i_this: i64 = -1;
            while p_up.next() == SQLITE_ROW {
                if p_up.op == SQLITE_UPDATE {
                    i_this += 1;
                }
                if i_this == i_update {
                    break;
                }
                i_skip += 1;
            }
            if i_this == i_update {
                rc = exec(self.db, "SAVEPOINT update_op");
                if rc == SQLITE_OK {
                    let (r, st) = self.update_to_update(tab, &p_up);
                    rc = r;
                    p_update = st;
                    if (rc & 0xff) == SQLITE_CONSTRAINT {
                        b_constraint = true;
                        rc = SQLITE_OK;
                    }
                }
            }
            let _ = p_up.finalize();
            if i_this != i_update {
                break;
            }
            if rc == SQLITE_OK {
                // (C: `cons = pApply->constraints`, the buffer is kept by the first `app` when
                // there was no constraint failure, so a later ROLLBACK can restore it)
                // `cons` owns the buffer; without a constraint failure `pApply->constraints`
                // keeps aliasing it (same aBuf, no allocation of its own).
                cons = std::mem::take(&mut self.constraints);
                if !b_constraint {
                    self.constraints = cons.share();
                }
                while rc == SQLITE_OK && !self.constraints.is_empty() {
                    let app = std::mem::take(&mut self.constraints);
                    rc = self.apply_retry_buffer(&app, i_skip, b_patchset, tab, &mut *x_conflict);
                    if self.constraints.len() >= app.len() {
                        break;
                    }
                    i_skip = -1;
                }
            }
            i_update += 1;
            if rc == SQLITE_OK {
                if !b_constraint {
                    if let Some(mut st) = p_update.take() {
                        let _ = st.step();
                        rc = match st.finalize() {
                            Ok(()) => SQLITE_OK,
                            Err(e) => rc_of(&e),
                        };
                    }
                    if (rc & 0xff) == SQLITE_CONSTRAINT {
                        b_constraint = true;
                        rc = SQLITE_OK;
                    }
                }
                if b_constraint {
                    rc = exec(self.db, "ROLLBACK TO update_op");
                    self.constraints = std::mem::take(&mut cons);
                } else if rc == SQLITE_OK {
                    i_update = 0;
                }
                if rc == SQLITE_OK {
                    rc = exec(self.db, "RELEASE update_op");
                }
            }
        }
        if rc == SQLITE_OK && !self.constraints.is_empty() {
            let cons = std::mem::take(&mut self.constraints);
            self.b_defer_constraints = false;
            rc = self.apply_retry_buffer(&cons, -1, b_patchset, tab, &mut *x_conflict);
        }
        rc
    }
}

fn vint_of(v: Option<&Value>) -> i64 {
    match v {
        Some(Value::Integer(i)) => *i,
        Some(Value::Real(r)) => *r as i64,
        _ => 0,
    }
}

fn text_of(v: Option<&Value>) -> Option<String> {
    match v {
        Some(Value::Text(s)) => Some(s.clone()),
        Some(Value::Blob(b)) | Some(Value::RawText(b)) => Some(String::from_utf8_lossy(b).into_owned()),
        _ => None,
    }
}

trait RowsForApply {
    fn rows_for_apply(&mut self, sql: &str) -> Result<Vec<Vec<Value>>, (i32, String)>;
}

impl RowsForApply for ConnSql<'_> {
    fn rows_for_apply(&mut self, sql: &str) -> Result<Vec<Vec<Value>>, (i32, String)> {
        match self.0.query(sql, &[]) {
            Ok(r) => Ok(r.rows.into_iter().map(|r| r.into_values()).collect()),
            Err(e) => Err((rc_of(&e), e.message.clone())),
        }
    }
}

/// `sessionChangesetApply()` (line 5758). Returns the result code and, with `want_rebase`
/// and no error on a changeset, the rebase blob.
#[allow(clippy::too_many_arguments)]
pub fn changeset_apply(
    db: &Connection,
    mut it: ChangesetIter,
    mut x_filter: XFilter<'_>,
    mut x_filter_iter: XFilterIter<'_>,
    x_conflict: XConflict<'_>,
    want_rebase: bool,
    flags: i32,
) -> (i32, Option<Vec<u8>>, Option<String>) {
    let mut rc = SQLITE_OK;
    let mut z_tab: Option<String> = None;
    let mut b_new = false;
    let mut schema_mismatch = false;
    it.in_.b_no_discard = true;
    let mut s = SessionApplyCtx {
        db,
        p_delete: None,
        p_insert: None,
        p_select: None,
        select_row: None,
        n_col: 0,
        az_col: Vec::new(),
        tab_guard: None,
        ab_pk: Vec::new(),
        p_up: VecDeque::new(),
        a_update_mask: None,
        b_stat1: false,
        b_defer_constraints: false,
        b_invert_constraints: flags & SQLITE_CHANGESETAPPLY_INVERT != 0,
        constraints: SessionBuffer::new(),
        rebase: SessionBuffer::new(),
        b_rebase_started: false,
        b_rebase: want_rebase,
        b_ignore_noop: flags & SQLITE_CHANGESETAPPLY_IGNORENOOP != 0,
        b_no_update_loop: flags & SQLITE_CHANGESETAPPLY_NOUPDATELOOP != 0,
        b_rowid: false,
        z_err: None,
    };
    // SQLITE_CHANGESETAPPLY_FKNOACTION (line 5758): `db->flags |= SQLITE_FkNoAction`
    let saved_fk_no_action = if flags & SQLITE_CHANGESETAPPLY_FKNOACTION != 0 {
        let saved = db.session_fk_no_action(None);
        db.session_fk_no_action(Some(true));
        saved
    } else {
        false
    };
    if flags & SQLITE_CHANGESETAPPLY_NOSAVEPOINT == 0 {
        rc = exec(db, "SAVEPOINT changeset_apply");
    }
    if rc == SQLITE_OK {
        // Do not enforce foreign keys until the whole changeset is applied.
        rc = exec(db, "PRAGMA defer_foreign_keys = 1");
    }
    while rc == SQLITE_OK && {
        let mut out = NextOne::default();
        let r = it.next_internal(false, &mut out);
        b_new |= out.b_new;
        r == SQLITE_ROW
    } {
        let n_col = it.n_col;
        let z_new = it.z_tab.clone().unwrap_or_default();
        if b_new {
            b_new = false;
            // It is possible that the change of the new table is a noop that was skipped.
            rc = s.retry_constraints(it.b_patchset, z_tab.as_deref(), &mut *x_conflict);
            if rc != SQLITE_OK {
                break;
            }
            s.update_free();
            s.p_delete = None;
            s.p_insert = None;
            s.p_select = None;
            s.select_row = None;
            s.n_col = 0;
            s.az_col = Vec::new();
            s.tab_guard = None;
            s.ab_pk = Vec::new();
            s.b_stat1 = false;
            s.b_defer_constraints = true;
            s.b_rebase_started = false;
            s.b_rowid = false;
            s.constraints.free();

            // If an xFilter() callback was specified, invoke it now. If the xFilter callback
            // returns zero, skip this table. If it returns non-zero, proceed.
            schema_mismatch = x_filter.as_mut().is_some_and(|f| !f(&z_new));
            if schema_mismatch {
                // zTab = sqlite3_mprintf("%s", zNew) (line 5814)
                match super::malloc64(z_new.len() + 1) {
                    Ok(g) => s.tab_guard = Some(g),
                    Err(e) => {
                        rc = e;
                        break;
                    }
                }
                z_tab = Some(z_new.clone());
            } else {
                let mut n_min_col = 0;
                let ab_pk_in = it.ab_pk.clone();
                match session_table_info(&mut ConnSql(db), "main", &z_new, true) {
                    Err(r) => {
                        rc = r;
                        break;
                    }
                    Ok(info) => {
                        s.tab_guard = Some(info.guard);
                        s.n_col = info.n_col;
                        s.az_col = info.az_col;
                        s.ab_pk = info.ab_pk;
                        s.b_rowid = info.b_rowid;
                        z_tab = Some(z_new.clone());
                    }
                }
                for i in 0..s.n_col {
                    if s.ab_pk[i] != 0 {
                        n_min_col = i + 1;
                    }
                }
                let tab = z_tab.clone().unwrap_or_default();
                if s.n_col == 0 {
                    schema_mismatch = true;
                    sqliters_types::log::log(SQLITE_SCHEMA, || format!("sqlite3changeset_apply(): no such table: {tab}"));
                } else if s.n_col < n_col {
                    schema_mismatch = true;
                    let nc = s.n_col;
                    sqliters_types::log::log(SQLITE_SCHEMA, || {
                        format!("sqlite3changeset_apply(): table {tab} has {nc} columns, expected {n_col} or more")
                    });
                } else if n_col < n_min_col || s.ab_pk[..n_col] != ab_pk_in[..n_col] {
                    schema_mismatch = true;
                    sqliters_types::log::log(SQLITE_SCHEMA, || {
                        format!("sqlite3changeset_apply(): primary key mismatch for table {tab}")
                    });
                } else {
                    s.n_col = n_col;
                    if tab.eq_ignore_ascii_case("sqlite_stat1") {
                        rc = s.stat1_sql();
                        if rc != SQLITE_OK {
                            break;
                        }
                        s.b_stat1 = true;
                    } else {
                        rc = s.select_row_stmt(&tab);
                        if rc == SQLITE_OK {
                            rc = s.delete_row(&tab);
                        }
                        if rc == SQLITE_OK {
                            rc = s.insert_row(&tab);
                        }
                        if rc != SQLITE_OK {
                            break;
                        }
                        s.b_stat1 = false;
                    }
                }
            }
        }
        // If there is a schema mismatch on the current table, proceed to the next change. A
        // log message has already been issued.
        if schema_mismatch {
            continue;
        }
        // If this is a call to apply_v3(), invoke xFilterIter here.
        if let Some(f) = x_filter_iter.as_mut()
            && !f(&it)
        {
            continue;
        }
        rc = s.apply_one_with_retry(&mut it, &mut *x_conflict);
    }

    let b_patchset = it.b_patchset;
    let rc_fin = it.finalize();
    if rc == SQLITE_OK {
        rc = rc_fin;
    }
    if rc == SQLITE_OK {
        rc = s.retry_constraints(b_patchset, z_tab.as_deref(), &mut *x_conflict);
    }
    if rc == SQLITE_OK {
        let n_fk = db.db_status64(SQLITE_DBSTATUS_DEFERRED_FKS, false).map(|r| r.0).unwrap_or(0);
        if n_fk != 0 {
            let mut s_iter = ChangesetIter::local(SessionInput::from_bytes(&[]));
            s_iter.n_col = n_fk as usize;
            let res = x_conflict(SQLITE_CHANGESET_FOREIGN_KEY, &s_iter);
            if res != SQLITE_CHANGESET_OMIT {
                rc = SQLITE_CONSTRAINT;
            }
        }
    }
    let rc2 = exec(db, "PRAGMA defer_foreign_keys = 0");
    if rc == SQLITE_OK {
        rc = rc2;
    }
    if flags & SQLITE_CHANGESETAPPLY_NOSAVEPOINT == 0 {
        if rc == SQLITE_OK {
            rc = exec(db, "RELEASE changeset_apply");
        }
        if rc != SQLITE_OK {
            exec(db, "ROLLBACK TO changeset_apply");
            exec(db, "RELEASE changeset_apply");
        }
    }
    let mut rebase = None;
    if rc == SQLITE_OK && !b_patchset && s.b_rebase {
        rebase = Some(std::mem::take(&mut s.rebase).into_vec());
    }
    if flags & SQLITE_CHANGESETAPPLY_FKNOACTION != 0 && !saved_fk_no_action {
        // (line 5940)
        db.session_fk_no_action(Some(false));
    }
    // (the caller does the `sqlite3_set_errmsg(db, rc, sApply.zErr)` of line 5947)
    (rc, rebase, s.z_err.take())
}

/// `sessionChangesetApplyV23()` (line 5990): the iterator over `input` (inverted with
/// `SQLITE_CHANGESETAPPLY_INVERT`, skipping no-op UPDATEs), then [`changeset_apply`].
#[allow(clippy::too_many_arguments)]
pub fn changeset_apply_v23(
    db: &Connection,
    input: SessionInput,
    x_filter: XFilter<'_>,
    x_filter_iter: XFilterIter<'_>,
    x_conflict: XConflict<'_>,
    want_rebase: bool,
    flags: i32,
) -> (i32, Option<Vec<u8>>, Option<String>) {
    let b_inverse = flags & SQLITE_CHANGESETAPPLY_INVERT != 0;
    let it = match ChangesetIter::start(input, b_inverse, true) {
        Ok(it) => it,
        Err(rc) => return (rc, None, None),
    };
    changeset_apply(db, it, x_filter, x_filter_iter, x_conflict, want_rebase, flags)
}
