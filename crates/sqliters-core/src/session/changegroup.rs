//! `sqlite3changegroup_*` and `sqlite3changeset_concat[_strm]`, ported from
//! `ext/session/sqlite3session.c` lines 6185-7000 (the hash of merged changes and its output).
//! Line numbers in the comments are those of that file. `sqlite3changegroup_schema()` and the
//! `sqlite3changegroup_change_*` APIs (lines 7357-7600) are not ported yet.

use super::record::{
    ConnSql, SQLITE_ERROR, SQLITE_SCHEMA, SessionSql, session_table_info,
    SessionChange, SessionTable, session_change_equal, session_change_hash, session_grow_hash, session_serial_len,
};
use super::*;
use crate::Connection;
use std::rc::Rc;
use sqliters_types::Value;

/// `SQLITE_CHANGEGROUP_CONFIG_PATCHSET`
pub const SQLITE_CHANGEGROUP_CONFIG_PATCHSET: i32 = 1;

/// `sessionSkipRecord()` (line 3556)
pub(super) fn session_skip_record(a: &[u8], n_col: usize) -> usize {
    let mut p = 0;
    for _ in 0..n_col {
        let e_type = a[p];
        p += 1;
        if e_type == SQLITE_TEXT || e_type == SQLITE_BLOB {
            let (n, l) = session_varint_get(&a[p..]);
            p += l + n as usize;
        } else if e_type == SQLITE_INTEGER || e_type == SQLITE_FLOAT {
            p += 8;
        }
    }
    p
}

/// `sessionMergeRecord()` (line 764)
fn session_merge_record(out: &mut Vec<u8>, n_col: usize, a_left: &[u8], a_right: &[u8]) {
    let (mut a1, mut a2) = (0usize, 0usize);
    for _ in 0..n_col {
        let n1 = session_serial_len(&a_left[a1..]);
        let n2 = session_serial_len(&a_right[a2..]);
        if a_right[a2] != 0 {
            out.extend_from_slice(&a_right[a2..a2 + n2]);
        } else {
            out.extend_from_slice(&a_left[a1..a1 + n1]);
        }
        a1 += n1;
        a2 += n2;
    }
}

/// `sessionMergeValue()` (line 801): the value of `*pa_two` if it is defined, else that of
/// `*pa_one`; both cursors move to the next value.
fn session_merge_value<'a>(pa_one: &mut &'a [u8], pa_two: &mut Option<&'a [u8]>) -> &'a [u8] {
    let a1 = *pa_one;
    let mut ret: Option<&'a [u8]> = None;
    if let Some(a2) = *pa_two {
        let n2 = session_serial_len(a2);
        if a2[0] != 0 {
            ret = Some(&a2[..n2]);
        }
        *pa_two = Some(&a2[n2..]);
    }
    let n1 = session_serial_len(a1);
    let r = match ret {
        Some(r) => r,
        None => &a1[..n1],
    };
    *pa_one = &a1[n1..];
    r
}

/// `sessionMergeUpdate()` (line 832): false when the merged UPDATE changes nothing.
fn session_merge_update(
    out: &mut Vec<u8>,
    tab: &SessionTable,
    b_patchset: bool,
    a_old_record1: &[u8],
    a_old_record2: Option<&[u8]>,
    a_new_record1: &[u8],
    a_new_record2: Option<&[u8]>,
) -> bool {
    let ab_pk = tab.ab_pk.as_ref().expect("PK");
    if !b_patchset {
        let (mut a_old1, mut a_old2, mut a_new1, mut a_new2) =
            (a_old_record1, a_old_record2, a_new_record1, a_new_record2);
        let mut b_required = false;
        // Write the old.* vector first.
        for i in 0..tab.n_col {
            let a_old = session_merge_value(&mut a_old1, &mut a_old2);
            let a_new = session_merge_value(&mut a_new1, &mut a_new2);
            if ab_pk[i] != 0 || a_old != a_new {
                if ab_pk[i] == 0 {
                    b_required = true;
                }
                out.extend_from_slice(a_old);
            } else {
                out.push(0);
            }
        }
        if !b_required {
            return false;
        }
    }
    // Write the new.* vector
    let (mut a_old1, mut a_old2, mut a_new1, mut a_new2) =
        (a_old_record1, a_old_record2, a_new_record1, a_new_record2);
    for i in 0..tab.n_col {
        let a_old = session_merge_value(&mut a_old1, &mut a_old2);
        let a_new = session_merge_value(&mut a_new1, &mut a_new2);
        if !b_patchset && (ab_pk[i] != 0 || a_old == a_new) {
            out.push(0);
        } else {
            out.extend_from_slice(a_new);
        }
    }
    true
}

/// `sessionChangeMerge()` (line 6249): the change that results from applying the change
/// (`op2`, `rec`) after `exist`; `None` when the two cancel out.
fn session_change_merge(
    tab: &SessionTable,
    b_rebase: bool,
    b_patchset: bool,
    exist: Option<SessionChange>,
    op2: u8,
    b_indirect: bool,
    rec: &[u8],
) -> Option<SessionChange> {
    let ab_pk = tab.ab_pk.as_ref().expect("PK");
    let blank = |op: u8, b_indirect: bool, record: Vec<u8>| SessionChange {
        op,
        b_indirect,
        n_record_field: 0,
        n_max_size: 0,
        record,
    };
    match exist {
        None => {
            let mut record = Vec::new();
            if !b_indirect || !b_rebase {
                record.extend_from_slice(rec);
            } else {
                let mut p_in = 0;
                for i in 0..tab.n_col {
                    let n_in = session_serial_len(&rec[p_in..]);
                    if rec[p_in] == 0 {
                        record.push(0);
                    } else if ab_pk[i] == 0 {
                        record.push(0xFF);
                    } else {
                        record.extend_from_slice(&rec[p_in..p_in + n_in]);
                    }
                    p_in += n_in;
                }
            }
            Some(blank(op2, b_indirect, record))
        }
        Some(p_exist) if b_rebase => {
            if p_exist.op == SQLITE_DELETE && p_exist.b_indirect {
                Some(p_exist)
            } else {
                let mut record = Vec::new();
                let (mut a1, mut a2) = (0usize, 0usize);
                for i in 0..tab.n_col {
                    let n1 = session_serial_len(&p_exist.record[a1..]);
                    let n2 = session_serial_len(&rec[a2..]);
                    if p_exist.record[a1] == 0xFF || (ab_pk[i] == 0 && b_indirect) {
                        record.push(0xFF);
                    } else if rec[a2] == 0 {
                        record.extend_from_slice(&p_exist.record[a1..a1 + n1]);
                    } else {
                        record.extend_from_slice(&rec[a2..a2 + n2]);
                    }
                    a1 += n1;
                    a2 += n2;
                }
                Some(blank(op2, b_indirect || p_exist.b_indirect, record))
            }
        }
        Some(p_exist) => {
            let op1 = p_exist.op;
            if (op1 == SQLITE_INSERT && op2 == SQLITE_INSERT)
                || (op1 == SQLITE_UPDATE && op2 == SQLITE_INSERT)
                || (op1 == SQLITE_DELETE && op2 == SQLITE_UPDATE)
                || (op1 == SQLITE_DELETE && op2 == SQLITE_DELETE)
            {
                // Two inserts, an insert after an update, an update after a delete or two
                // deletes: the first change stays (the changesets are not compatible).
                Some(p_exist)
            } else if op1 == SQLITE_INSERT && op2 == SQLITE_DELETE {
                None
            } else {
                let a_exist = &p_exist.record[..];
                let mut record = Vec::new();
                let new_op;
                let mut keep = true;
                let new_ind = b_indirect && p_exist.b_indirect;
                if op1 == SQLITE_INSERT {
                    // INSERT + UPDATE
                    new_op = SQLITE_INSERT;
                    let off = if !b_patchset { session_skip_record(rec, tab.n_col) } else { 0 };
                    session_merge_record(&mut record, tab.n_col, a_exist, &rec[off..]);
                } else if op1 == SQLITE_DELETE {
                    // DELETE + INSERT
                    new_op = SQLITE_UPDATE;
                    if b_patchset {
                        record.extend_from_slice(rec);
                    } else if !session_merge_update(&mut record, tab, b_patchset, a_exist, None, rec, None) {
                        keep = false;
                    }
                } else if op2 == SQLITE_UPDATE {
                    // UPDATE + UPDATE
                    let (mut o1, mut o2) = (0, 0);
                    if !b_patchset {
                        o1 = session_skip_record(a_exist, tab.n_col);
                        o2 = session_skip_record(rec, tab.n_col);
                    }
                    new_op = SQLITE_UPDATE;
                    if !session_merge_update(&mut record, tab, b_patchset, rec, Some(a_exist), &a_exist[o1..], Some(&rec[o2..])) {
                        keep = false;
                    }
                } else {
                    // UPDATE + DELETE
                    new_op = SQLITE_DELETE;
                    if b_patchset {
                        record.extend_from_slice(rec);
                    } else {
                        session_merge_record(&mut record, tab.n_col, rec, a_exist);
                    }
                }
                if keep { Some(blank(new_op, new_ind, record)) } else { None }
            }
        }
    }
}

/// `ChangeData` (line 6192): the change built by the `sqlite3changegroup_change_*()` APIs
#[derive(Default)]
struct ChangeData {
    p_tab: Option<usize>,
    b_indirect: bool,
    e_op: u8,
    a_buf: Vec<Vec<u8>>,
    record: Vec<u8>,
}

/// `sqlite3_changegroup` (line 6197)
#[derive(Default)]
pub struct Changegroup {
    pub rc: i32,
    pub b_patch: bool,
    pub p_list: Vec<SessionTable>,
    /// `db` and `zDb`, configured by `sqlite3changegroup_schema()`
    pub db: Option<Rc<Connection>>,
    pub z_db: String,
    cd: ChangeData,
}

impl Changegroup {
    /// `sqlite3changegroup_new()` (line 6800)
    pub fn new() -> Changegroup {
        Changegroup::default()
    }

    /// `sqlite3changegroup_config()` (line 6823): the result code; `arg` is `*pArg`.
    pub fn config(&mut self, op: i32, arg: &mut i32) -> i32 {
        match op {
            SQLITE_CHANGEGROUP_CONFIG_PATCHSET => {
                if self.p_list.is_empty() && *arg >= 0 {
                    self.b_patch = *arg > 0;
                }
                *arg = self.b_patch as i32;
                SQLITE_OK
            }
            _ => SQLITE_MISUSE,
        }
    }

    /// `sqlite3changegroup_schema()` (line 6846)
    pub fn schema(&mut self, db: Rc<Connection>, z_db: &str) -> i32 {
        if !self.p_list.is_empty() || self.db.is_some() {
            SQLITE_MISUSE
        } else {
            self.z_db = z_db.to_owned();
            self.db = Some(db);
            SQLITE_OK
        }
    }

    /// `sessionChangesetExtendRecord()` (line 6362): `a_rec` padded with the default values of
    /// the columns after the first `n_col`.
    fn extend_record(&mut self, ti: usize, n_col: usize, op: u8, a_rec: &[u8]) -> (i32, Vec<u8>) {
        let mut out = Vec::new();
        let n_tab_col = self.p_list[ti].n_col;
        if op == SQLITE_INSERT || (op == SQLITE_DELETE && !self.b_patch) {
            out.extend_from_slice(a_rec);
            if self.p_list[ti].dflt_row.is_none() {
                // sessionPrepareDfltStmt() + sqlite3_step()
                let tab = &self.p_list[ti];
                let mut z = String::from("SELECT");
                let mut sep = " ";
                for ii in 0..tab.n_col {
                    z.push_str(sep);
                    z.push_str(tab.az_dflt[ii].as_deref().unwrap_or("NULL"));
                    sep = ", ";
                }
                let db = self.db.clone().expect("db");
                match ConnSql(&db).rows(&z) {
                    Ok(mut rows) if !rows.is_empty() => self.p_list[ti].dflt_row = Some(rows.remove(0)),
                    Ok(_) => return (SQLITE_ERROR, out),
                    Err(rc) => return (rc, out),
                }
            }
            let row = self.p_list[ti].dflt_row.as_ref().expect("row");
            for v in &row[n_col..n_tab_col] {
                match v {
                    Value::Null => out.push(SQLITE_NULL),
                    Value::Integer(i) => {
                        out.push(SQLITE_INTEGER);
                        out.extend_from_slice(&i.to_be_bytes());
                    }
                    Value::Real(r) => {
                        out.push(SQLITE_FLOAT);
                        out.extend_from_slice(&r.to_bits().to_be_bytes());
                    }
                    Value::Text(t) => {
                        out.push(SQLITE_TEXT);
                        session_varint_put(&mut out, t.len() as i32);
                        out.extend_from_slice(t.as_bytes());
                    }
                    Value::RawText(t) => {
                        out.push(SQLITE_TEXT);
                        session_varint_put(&mut out, t.len() as i32);
                        out.extend_from_slice(t);
                    }
                    Value::Blob(t) => {
                        out.push(SQLITE_BLOB);
                        session_varint_put(&mut out, t.len() as i32);
                        out.extend_from_slice(t);
                    }
                }
            }
        } else if op == SQLITE_UPDATE {
            let mut i_off = 0;
            if !self.b_patch {
                i_off = session_skip_record(a_rec, n_col);
                out.extend_from_slice(&a_rec[..i_off]);
                out.extend(std::iter::repeat_n(0u8, n_tab_col - n_col));
            }
            out.extend_from_slice(&a_rec[i_off..]);
            out.extend(std::iter::repeat_n(0u8, n_tab_col - n_col));
        } else {
            // a patchset DELETE
            out.extend_from_slice(a_rec);
        }
        (SQLITE_OK, out)
    }

    /// `sessionChangesetFindTable()` (line 6486): the index of the table, or the result code.
    /// Without `it` the table must exist or be loadable through `db`.
    fn find_table(&mut self, z_tab: &str, it: Option<&ChangesetIter>) -> (i32, Option<usize>) {
        let mut idx = self.p_list.iter().position(|t| t.name.eq_ignore_ascii_case(z_tab));
        let (ab_pk, n_col) = match it {
            Some(it) => (it.pk().to_vec(), it.n_col),
            None => {
                if idx.is_none() && self.db.is_none() {
                    return (SQLITE_ERROR, None);
                }
                (Vec::new(), 0)
            }
        };
        if idx.is_none() {
            let mut tab = SessionTable {
                name: z_tab.to_owned(),
                n_col,
                ab_pk: Some(ab_pk[..n_col].to_vec()),
                ..SessionTable::default()
            };
            if let Some(db) = self.db.clone() {
                tab.n_col = 0;
                match session_table_info(&mut ConnSql(&db), &self.z_db, z_tab, true) {
                    Err(rc) => return (if rc != 0 { rc } else { SQLITE_ERROR }, None),
                    Ok(info) => {
                        if info.n_col == 0 {
                            return (SQLITE_ERROR, None);
                        }
                        tab.n_col = info.n_col;
                        tab.n_total_col = info.n_total_col;
                        tab.az_col = info.az_col;
                        tab.az_dflt = info.az_dflt;
                        tab.ai_idx = info.ai_idx;
                        tab.b_rowid = info.b_rowid;
                        tab.ab_pk = Some(info.ab_pk);
                        tab.b_stat1 = z_tab.eq_ignore_ascii_case("sqlite_stat1");
                    }
                }
            }
            self.p_list.push(tab);
            idx = Some(self.p_list.len() - 1);
        }
        let tab = &self.p_list[idx.expect("table")];
        let mut rc = SQLITE_OK;
        if it.is_some() {
            // sessionChangesetCheckCompat() (line 6460)
            let compat = if !tab.az_col.is_empty() && n_col < tab.n_col {
                let pk = tab.ab_pk.as_ref().expect("PK");
                (0..tab.n_col).all(|ii| pk[ii] == if ii < n_col { ab_pk[ii] } else { 0 })
            } else {
                tab.n_col == n_col && tab.ab_pk.as_deref() == Some(&ab_pk[..n_col])
            };
            if !compat {
                rc = SQLITE_SCHEMA;
            }
        }
        (rc, idx)
    }

    /// `sessionOneChangeToHash()` (line 6563)
    fn one_change_to_hash(
        &mut self,
        ti: usize,
        op: u8,
        b_indirect: bool,
        n_col: usize,
        a_rec_in: &[u8],
        b_rebase: bool,
    ) -> i32 {
        let mut ext;
        let mut rec = a_rec_in;
        if n_col < self.p_list[ti].n_col {
            let (rc, r) = self.extend_record(ti, n_col, op, a_rec_in);
            if rc != SQLITE_OK {
                return rc;
            }
            ext = r;
            rec = &mut ext;
        }
        let rec = rec.to_vec();
        let rec = &rec[..];
        let b_patch = self.b_patch;
        let tab = &mut self.p_list[ti];
        session_grow_hash(tab, b_patch);
        let i_hash = session_change_hash(tab, b_patch && op == SQLITE_DELETE, rec, tab.n_change());
        let mut p_exist = None;
        let bucket_len = tab.ap_change[i_hash].len();
        for pos in (0..bucket_len).rev() {
            let (mut pk_only1, mut pk_only2) = (false, false);
            if b_patch {
                pk_only1 = tab.ap_change[i_hash][pos].op == SQLITE_DELETE;
                pk_only2 = op == SQLITE_DELETE;
            }
            if session_change_equal(tab, pk_only1, &tab.ap_change[i_hash][pos].record, pk_only2, rec) {
                p_exist = Some(tab.ap_change[i_hash].remove(pos));
                tab.n_entry -= 1;
                break;
            }
        }
        let tab_ro = &self.p_list[ti];
        let p_change = session_change_merge(tab_ro, b_rebase, b_patch, p_exist, op, b_indirect, rec);
        if let Some(c) = p_change {
            let tab = &mut self.p_list[ti];
            tab.ap_change[i_hash].push(c);
            tab.n_entry += 1;
        }
        SQLITE_OK
    }

    /// `sqlite3changegroup_change_begin()` (line 7399): the result code and the error message
    pub fn change_begin(&mut self, e_op: u8, z_tab: &str, b_indirect: bool, want_err: bool) -> (i32, Option<String>) {
        let mut z_err = None;
        if self.cd.p_tab.is_some() {
            return (SQLITE_MISUSE, None);
        }
        if e_op != SQLITE_INSERT && e_op != SQLITE_UPDATE && e_op != SQLITE_DELETE {
            return (SQLITE_ERROR, None);
        }
        let (rc, p_tab) = self.find_table(z_tab, None);
        if p_tab.is_none() && want_err {
            z_err = Some(format!("no such table: {z_tab}"));
        }
        if rc == SQLITE_OK {
            let ti = p_tab.expect("table");
            let n_req = self.p_list[ti].n_col * if e_op == SQLITE_UPDATE { 2 } else { 1 };
            if self.cd.a_buf.len() < n_req {
                self.cd.a_buf.resize(n_req, Vec::new());
            }
            self.cd.p_tab = Some(ti);
            self.cd.e_op = e_op;
            self.cd.b_indirect = b_indirect;
        }
        (rc, z_err)
    }

    /// `checkChangeParams()` (line 7453): the buffer index
    fn check_change_params(&mut self, b_new: bool, i_col: i32) -> Result<usize, i32> {
        let Some(ti) = self.cd.p_tab else {
            return Err(SQLITE_MISUSE);
        };
        let n_col = self.p_list[ti].n_col;
        if i_col < 0 || i_col as usize >= n_col {
            return Err(SQLITE_RANGE);
        }
        if (b_new && self.cd.e_op == SQLITE_DELETE) || (!b_new && self.cd.e_op == SQLITE_INSERT) {
            return Err(SQLITE_ERROR);
        }
        let mut i = i_col as usize;
        if self.cd.e_op == SQLITE_UPDATE && b_new {
            i += n_col;
        }
        self.cd.a_buf[i].clear();
        Ok(i)
    }

    /// `sqlite3changegroup_change_int64()` (line 7493)
    pub fn change_int64(&mut self, b_new: bool, i_col: i32, v: i64) -> i32 {
        match self.check_change_params(b_new, i_col) {
            Err(rc) => rc,
            Ok(i) => {
                let b = &mut self.cd.a_buf[i];
                b.push(SQLITE_INTEGER);
                b.extend_from_slice(&v.to_be_bytes());
                SQLITE_OK
            }
        }
    }

    /// `sqlite3changegroup_change_null()` (line 7511)
    pub fn change_null(&mut self, b_new: bool, i_col: i32) -> i32 {
        match self.check_change_params(b_new, i_col) {
            Err(rc) => rc,
            Ok(i) => {
                self.cd.a_buf[i].push(SQLITE_NULL);
                SQLITE_OK
            }
        }
    }

    /// `sqlite3changegroup_change_double()` (line 7528)
    pub fn change_double(&mut self, b_new: bool, i_col: i32, v: f64) -> i32 {
        match self.check_change_params(b_new, i_col) {
            Err(rc) => rc,
            Ok(i) => {
                let b = &mut self.cd.a_buf[i];
                b.push(SQLITE_FLOAT);
                b.extend_from_slice(&v.to_bits().to_be_bytes());
                SQLITE_OK
            }
        }
    }

    /// `sqlite3changegroup_change_text()` (line 7546)
    pub fn change_text(&mut self, b_new: bool, i_col: i32, v: &[u8]) -> i32 {
        match self.check_change_params(b_new, i_col) {
            Err(rc) => rc,
            Ok(i) => {
                let b = &mut self.cd.a_buf[i];
                b.push(SQLITE_TEXT);
                session_varint_put(b, v.len() as i32);
                b.extend_from_slice(v);
                SQLITE_OK
            }
        }
    }

    /// `sqlite3changegroup_change_blob()` (line 7570)
    pub fn change_blob(&mut self, b_new: bool, i_col: i32, v: &[u8]) -> i32 {
        match self.check_change_params(b_new, i_col) {
            Err(rc) => rc,
            Ok(i) => {
                let b = &mut self.cd.a_buf[i];
                b.push(SQLITE_BLOB);
                session_varint_put(b, v.len() as i32);
                b.extend_from_slice(v);
                SQLITE_OK
            }
        }
    }

    /// `sqlite3changegroup_change_finish()` (line 7593): the result code and the error message
    pub fn change_finish(&mut self, b_discard: bool) -> (i32, Option<String>) {
        let mut rc = SQLITE_OK;
        let mut z_err = None;
        if let Some(ti) = self.cd.p_tab {
            let n_tab_col = self.p_list[ti].n_col;
            let ab_pk = self.p_list[ti].ab_pk.clone().expect("PK");
            if !b_discard {
                let mut n_buf = n_tab_col;
                let mut e_undef = SQLITE_NULL;
                let a_buf = &self.cd.a_buf;
                if self.cd.e_op == SQLITE_UPDATE {
                    for ii in 0..n_buf {
                        if ab_pk[ii] != 0 {
                            if a_buf[ii].len() <= 1 {
                                z_err = Some(format!(
                                    "invalid change: {} value in PK of old.* record",
                                    if a_buf[ii].len() == 1 { "null" } else { "undefined" }
                                ));
                                rc = SQLITE_ERROR;
                                break;
                            } else if !a_buf[ii + n_buf].is_empty() {
                                z_err = Some("invalid change: defined value in PK of new.* record".to_owned());
                                rc = SQLITE_ERROR;
                                break;
                            }
                        } else if !self.b_patch && a_buf[ii].is_empty() != a_buf[ii + n_buf].is_empty() {
                            z_err = Some(format!(
                                "invalid change: column {} - old.* value is {}defined but new.* is {}defined",
                                ii,
                                if a_buf[ii].is_empty() { "un" } else { "" },
                                if a_buf[ii + n_buf].is_empty() { "un" } else { "" }
                            ));
                            rc = SQLITE_ERROR;
                            break;
                        }
                    }
                    e_undef = 0x00;
                    if !self.b_patch {
                        n_buf *= 2;
                    }
                } else {
                    for ii in 0..n_buf {
                        let is_pk = ab_pk[ii] != 0;
                        if (self.cd.e_op == SQLITE_INSERT || !self.b_patch || is_pk) && a_buf[ii].is_empty() {
                            z_err = Some(format!("invalid change: column {ii} is undefined"));
                            rc = SQLITE_ERROR;
                            break;
                        }
                        if a_buf[ii].len() == 1 && is_pk {
                            z_err = Some("invalid change: null value in PK".to_owned());
                            rc = SQLITE_ERROR;
                            break;
                        }
                    }
                }
                self.cd.record.clear();
                for ii in 0..n_buf {
                    let mut pi = ii;
                    if self.b_patch && ab_pk[ii] == 0 {
                        // (patchsets do not double nBuf, so ii < nCol)
                        if self.cd.e_op == SQLITE_UPDATE {
                            pi += n_tab_col;
                        } else if self.cd.e_op == SQLITE_DELETE {
                            continue;
                        }
                    }
                    let p = self.cd.a_buf[pi].clone();
                    if !p.is_empty() {
                        self.cd.record.extend_from_slice(&p);
                    } else {
                        self.cd.record.push(e_undef);
                    }
                }
                if rc == SQLITE_OK {
                    let rec = std::mem::take(&mut self.cd.record);
                    rc = self.one_change_to_hash(ti, self.cd.e_op, self.cd.b_indirect, n_tab_col, &rec, false);
                    self.cd.record = rec;
                }
            }
            let mut n_zero = n_tab_col;
            if self.cd.e_op == SQLITE_UPDATE {
                n_zero += n_zero;
            }
            for b in self.cd.a_buf.iter_mut().take(n_zero) {
                b.clear();
            }
            self.cd.p_tab = None;
        }
        (rc, z_err)
    }

    /// `sessionOneChangeIterToHash()` (line 6644)
    pub fn one_change_iter_to_hash(&mut self, it: &ChangesetIter, b_rebase: bool) -> i32 {
        let a_rec = it.in_.buf[it.in_.i_current + 2..it.in_.i_next].to_vec();
        let mut rc = SQLITE_OK;
        if self.p_list.is_empty() {
            self.b_patch = it.b_patchset;
        } else if it.b_patchset != self.b_patch {
            rc = SQLITE_ERROR;
        }
        let mut p_tab = None;
        let (z_tab, _, op, b_indirect) = it.op();
        if rc == SQLITE_OK {
            let (r, t) = self.find_table(z_tab, Some(it));
            rc = r;
            p_tab = t;
        }
        if rc == SQLITE_OK {
            rc = self.one_change_to_hash(p_tab.expect("table"), op, b_indirect, it.n_col, &a_rec, b_rebase);
        }
        if rc == SQLITE_OK {
            rc = it.rc;
        }
        rc
    }

    /// `sessionChangesetToHash()` (line 6687)
    pub fn changeset_to_hash(&mut self, it: &mut ChangesetIter, b_rebase: bool) -> i32 {
        let mut rc = SQLITE_OK;
        it.in_.b_no_discard = true;
        let mut out = NextOne::default();
        while it.next_internal(true, &mut out) == SQLITE_ROW {
            rc = if b_rebase && it.b_patchset { SQLITE_ERROR } else { self.one_change_iter_to_hash(it, b_rebase) };
            if rc != SQLITE_OK {
                break;
            }
        }
        if rc == SQLITE_OK {
            rc = it.rc;
        }
        rc
    }

    /// `sqlite3changegroup_add()` (line 6860)
    pub fn add(&mut self, changeset: &[u8]) -> i32 {
        let mut it = ChangesetIter::start_bytes(changeset);
        let rc = self.changeset_to_hash(&mut it, false);
        it.finalize();
        rc
    }

    /// `sqlite3changegroup_add_strm()` (line 6914)
    pub fn add_strm(&mut self, x_input: XInput) -> i32 {
        let mut it = ChangesetIter::start_strm(x_input);
        let rc = self.changeset_to_hash(&mut it, false);
        it.finalize();
        rc
    }

    /// `sqlite3changegroup_add_change()` (line 6881)
    pub fn add_change(&mut self, it: &mut ChangesetIter) -> i32 {
        if it.in_.i_current == it.in_.i_next || it.rc != SQLITE_OK || it.b_invert {
            SQLITE_ERROR
        } else {
            it.in_.b_no_discard = true;
            self.one_change_iter_to_hash(it, false)
        }
    }

    /// `sessionChangegroupOutput()` (line 6720)
    pub fn output(&self, mut x_output: Option<XOutput<'_>>) -> (i32, Vec<u8>) {
        let mut buf: Vec<u8> = Vec::new();
        let mut rc = SQLITE_OK;
        for tab in &self.p_list {
            if rc != SQLITE_OK {
                break;
            }
            if tab.n_entry == 0 {
                continue;
            }
            // sessionAppendTableHdr()
            buf.push(if self.b_patch { b'P' } else { b'T' });
            session_varint_put(&mut buf, tab.n_col as i32);
            buf.extend_from_slice(&tab.ab_pk.as_ref().expect("PK")[..tab.n_col]);
            buf.extend_from_slice(tab.name.as_bytes());
            buf.push(0);
            for bucket in &tab.ap_change {
                for p in bucket.iter().rev() {
                    buf.push(p.op);
                    buf.push(p.b_indirect as u8);
                    buf.extend_from_slice(&p.record);
                    if let Some(out) = x_output.as_mut()
                        && rc == SQLITE_OK
                        && buf.len() >= strm_chunk_size()
                    {
                        rc = out(&buf);
                        buf.clear();
                    }
                }
            }
        }
        let mut ret = Vec::new();
        if rc == SQLITE_OK {
            match x_output.as_mut() {
                Some(out) => {
                    if !buf.is_empty() {
                        rc = out(&buf);
                    }
                }
                None => ret = buf,
            }
        }
        (rc, ret)
    }
}

/// `sqlite3changeset_concat()` (line 6993)
pub fn changeset_concat(left: &[u8], right: &[u8]) -> Result<Vec<u8>, i32> {
    let mut grp = Changegroup::new();
    let mut rc = grp.add(left);
    if rc == SQLITE_OK {
        rc = grp.add(right);
    }
    if rc != SQLITE_OK {
        return Err(rc);
    }
    match grp.output(None) {
        (SQLITE_OK, b) => Ok(b),
        (rc, _) => Err(rc),
    }
}

/// `sqlite3changeset_concat_strm()` (line 7027)
pub fn changeset_concat_strm(x_input_a: XInput, x_input_b: XInput, x_output: XOutput<'_>) -> i32 {
    let mut grp = Changegroup::new();
    let mut rc = grp.add_strm(x_input_a);
    if rc == SQLITE_OK {
        rc = grp.add_strm(x_input_b);
    }
    if rc == SQLITE_OK {
        rc = grp.output(Some(x_output)).0;
    }
    rc
}
