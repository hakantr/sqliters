//! `sqlite3rebaser_*`, ported from `ext/session/sqlite3session.c` lines 7025-7380.
//! Line numbers in the comments are those of that file.

use super::changegroup::{Changegroup, session_skip_record};
use super::record::{SQLITE_ERROR, SQLITE_SCHEMA, session_change_equal, session_change_hash, session_serial_len};
use super::*;

/// `sessionAppendRecordMerge()` (line 7036)
fn append_record_merge(out: &mut SessionBuffer, n_col: usize, a1: &[u8], a2: &[u8], rc: &mut i32) {
    if out.grow((a1.len() + a2.len()) as i64, rc) {
        return;
    }
    let (mut p1, mut p2) = (0usize, 0usize);
    for _ in 0..n_col {
        let nn1 = if p1 < a1.len() { session_serial_len(&a1[p1..]) } else { 0 };
        let nn2 = if p2 < a2.len() { session_serial_len(&a2[p2..]) } else { 0 };
        if nn1 == 0 || (nn2 > 0 && (a1[p1] == 0 || a1[p1] == 0xFF)) {
            out.extend_from_slice(&a2[p2..p2 + nn2]);
        } else {
            out.extend_from_slice(&a1[p1..p1 + nn1]);
        }
        p1 += nn1;
        p2 += nn2;
    }
}

/// `sessionAppendPartialUpdate()` (line 7076)
fn append_partial_update(out: &mut SessionBuffer, it: &ChangesetIter, a_rec: &[u8], a_change: &[u8], rc: &mut i32) {
    if out.grow((2 + a_rec.len() + a_change.len()) as i64, rc) {
        return;
    }
    let start = out.len();
    out.push(SQLITE_UPDATE);
    out.push(it.b_indirect as u8);
    let mut b_data = false;
    let (mut a1, mut a2) = (0usize, 0usize);
    for i in 0..it.n_col {
        let n1 = session_serial_len(&a_rec[a1..]);
        let n2 = if a2 >= a_change.len() { 0 } else { session_serial_len(&a_change[a2..]) };
        if n2 == 0 || it.ab_pk[i] != 0 || a_change[a2] == 0 {
            if it.ab_pk[i] == 0 && a_rec[a1] != 0 {
                b_data = true;
            }
            out.extend_from_slice(&a_rec[a1..a1 + n1]);
        } else if a_change[a2] != 0xFF && a_rec[a1] != 0 {
            b_data = true;
            out.extend_from_slice(&a_change[a2..a2 + n2]);
        } else {
            out.push(0);
        }
        a1 += n1;
        a2 += n2;
    }
    if b_data {
        a2 = 0;
        for i in 0..it.n_col {
            let n1 = session_serial_len(&a_rec[a1..]);
            let n2 = if a2 >= a_change.len() { 0 } else { session_serial_len(&a_change[a2..]) };
            if it.ab_pk[i] != 0 || n2 == 0 || a_change[a2] != 0xFF {
                out.extend_from_slice(&a_rec[a1..a1 + n1]);
            } else {
                out.push(0);
            }
            a1 += n1;
            a2 += n2;
        }
    } else {
        // nBuf is not advanced: the partial record is dropped
        out.truncate(start);
    }
}

/// `sqlite3_rebaser` (line 7030)
#[derive(Default)]
pub struct Rebaser {
    grp: Changegroup,
    /// The `sqlite3_malloc(sizeof(sqlite3_rebaser))` of `sqlite3rebaser_create()` (7301)
    _guard: Option<sqliters_types::membudget::MemGuard>,
}

impl Rebaser {
    /// `sqlite3rebaser_create()` (line 7297)
    pub fn new() -> Result<Rebaser, i32> {
        let guard = malloc64(std::mem::size_of::<Rebaser>())?;
        Ok(Rebaser { _guard: Some(guard), ..Rebaser::default() })
    }

    /// `sqlite3rebaser_configure()` (line 7314)
    pub fn configure(&mut self, rebase: &[u8]) -> i32 {
        let mut it = match ChangesetIter::start_bytes(rebase) {
            Ok(it) => it,
            Err(rc) => return rc,
        };
        let rc = self.grp.changeset_to_hash(&mut it, true);
        it.finalize();
        rc
    }

    /// `sessionRebase()` (line 7148)
    fn rebase(&self, it: &mut ChangesetIter, mut x_output: Option<XOutput<'_>>) -> (i32, Vec<u8>) {
        let mut rc = SQLITE_OK;
        let mut s_out = SessionBuffer::new();
        let mut p_tab: Option<usize> = None;
        loop {
            let mut one = NextOne::default();
            if it.next_internal(true, &mut one) != SQLITE_ROW {
                break;
            }
            let (ro, rn) = one.rec.expect("record");
            let a_rec = it.in_.buf[ro..ro + rn].to_vec();
            if one.b_new {
                let z_tab = it.z_tab.clone().unwrap_or_default();
                p_tab = self.grp.p_list.iter().position(|t| t.name.eq_ignore_ascii_case(&z_tab));
                if it.b_patchset {
                    rc = SQLITE_ERROR;
                }
                if let Some(t) = p_tab
                    && self.grp.p_list[t].n_col > it.n_col
                {
                    rc = SQLITE_SCHEMA;
                }
                if rc == SQLITE_OK {
                    append_table_hdr(&mut s_out, it.b_patchset, it.n_col, &it.ab_pk, &z_tab, &mut rc);
                }
            }
            let mut p_change = None;
            if let Some(t) = p_tab
                && rc == SQLITE_OK
            {
                let tab = &self.grp.p_list[t];
                let i_hash = session_change_hash(tab, false, &a_rec, tab.n_change());
                p_change = tab.ap_change[i_hash]
                    .iter()
                    .rev()
                    .find(|c| session_change_equal(tab, false, &a_rec, false, &c.record));
            }
            let mut b_done = false;
            if let Some(c) = p_change {
                match it.op {
                    SQLITE_INSERT => {
                        if c.op == SQLITE_INSERT {
                            b_done = true;
                            if !c.b_indirect {
                                append_byte(&mut s_out, SQLITE_UPDATE, &mut rc);
                                append_byte(&mut s_out, it.b_indirect as u8, &mut rc);
                                append_blob(&mut s_out, &c.record, &mut rc);
                                append_blob(&mut s_out, &a_rec, &mut rc);
                            }
                        }
                    }
                    SQLITE_UPDATE => {
                        b_done = true;
                        if c.op == SQLITE_DELETE {
                            if !c.b_indirect {
                                let off = session_skip_record(&a_rec, it.n_col);
                                append_byte(&mut s_out, SQLITE_INSERT, &mut rc);
                                append_byte(&mut s_out, it.b_indirect as u8, &mut rc);
                                append_record_merge(&mut s_out, it.n_col, &a_rec[off..], &c.record, &mut rc);
                            }
                        } else {
                            append_partial_update(&mut s_out, it, &a_rec, &c.record, &mut rc);
                        }
                    }
                    _ => {
                        b_done = true;
                        if c.op == SQLITE_INSERT {
                            append_byte(&mut s_out, SQLITE_DELETE, &mut rc);
                            append_byte(&mut s_out, it.b_indirect as u8, &mut rc);
                            append_record_merge(&mut s_out, it.n_col, &c.record, &a_rec, &mut rc);
                        }
                    }
                }
            }
            if !b_done {
                append_byte(&mut s_out, it.op, &mut rc);
                append_byte(&mut s_out, it.b_indirect as u8, &mut rc);
                append_blob(&mut s_out, &a_rec, &mut rc);
            }
            if rc == SQLITE_OK
                && let Some(out) = x_output.as_mut()
                && s_out.len() > strm_chunk_size()
            {
                rc = out(&s_out);
                s_out.clear();
            }
            if rc != SQLITE_OK {
                break;
            }
        }
        if rc != SQLITE_OK {
            s_out.clear();
        }
        let mut ret = Vec::new();
        if rc == SQLITE_OK {
            match x_output.as_mut() {
                Some(out) => {
                    if !s_out.is_empty() {
                        rc = out(&s_out);
                    }
                }
                None => ret = s_out.into_vec(),
            }
        }
        if rc == SQLITE_OK {
            rc = it.rc;
        }
        (rc, ret)
    }

    /// `sqlite3rebaser_rebase()` (line 7331)
    pub fn rebase_bytes(&self, input: &[u8]) -> (i32, Vec<u8>) {
        let mut it = match ChangesetIter::start_bytes(input) {
            Ok(it) => it,
            Err(rc) => return (rc, Vec::new()),
        };
        let r = self.rebase(&mut it, None);
        it.finalize();
        r
    }

    /// `sqlite3rebaser_rebase_strm()` (line 7350)
    pub fn rebase_strm(&self, x_input: XInput, x_output: XOutput<'_>) -> i32 {
        let mut it = match ChangesetIter::start_strm(x_input) {
            Ok(it) => it,
            Err(rc) => return rc,
        };
        let r = self.rebase(&mut it, Some(x_output)).0;
        it.finalize();
        r
    }
}
