//! Thin handle-based wrapper over C's [`BtCursor`](crate::btcursor::BtCursor) (`Y-67`).
//!
//! All B-tree traversal, positioning, key saving/restoring, and tripping run through the single
//! `BtCursor` (`bc_*`) engine in [`crate::btcursor`]; this module only provides slot-table handle
//! management (`CursorId`) and `Value`-level index comparison helpers used by B-tree unit and
//! integration tests.

use std::cmp::Ordering;

use sqliters_types::{
    ErrorCode, KeySortOrder, Pgno, Result, SqliteError, TextEncoding, Value,
    decode_record_column_with_encoding, decode_record_with_encoding,
    decode_serial_value_with_encoding, extended, get_varint, serial_type_len,
};

use crate::BtShared;
use crate::btcursor::{
    BtCursor, CURSOR_FAULT, CURSOR_INVALID, CURSOR_REQUIRESEEK, CURSOR_SKIPNEXT, CURSOR_VALID,
    IdxKeyCompare,
};

/// Maximum B-tree cursor stack depth (`BTCURSOR_MAX_DEPTH` in `btreeInt.h`).
pub use crate::btcursor::BTCURSOR_MAX_DEPTH;

/// Owned opaque handle to a live cursor registered inside [`Btree`].
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CursorId(pub u64);

/// Distinguishes `INTKEY` Table B+Trees from `ZERODATA` Index / `WITHOUT ROWID` B-Trees.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CursorKind {
    /// `INTKEY` Table B+Tree (`0x0d` leaf / `0x05` interior); payloads live exclusively in leaves.
    Table,
    /// `ZERODATA` Index / `WITHOUT ROWID` B-Tree (`0x0a` leaf / `0x02` interior);
    /// both leaf and interior cells carry records in in-order sequence.
    Index { orders: Vec<KeySortOrder> },
}

/// [`IdxKeyCompare`] adapter comparing B-tree index records against `&[Value]` using
/// [`KeySortOrder`]s and the database [`TextEncoding`].
pub(crate) struct ValueKeyCompare<'a> {
    search: &'a [Value],
    orders: &'a [KeySortOrder],
    enc: TextEncoding,
    /// Returned when all `search.len()` prefix fields compare equal (`0` for exact, `+1` for
    /// lower-bound `>=` seek so binary search moves to the first matching entry).
    default_rc: i32,
    err: bool,
}

impl<'a> ValueKeyCompare<'a> {
    pub(crate) fn exact(search: &'a [Value], orders: &'a [KeySortOrder], enc: TextEncoding) -> Self {
        Self { search, orders, enc, default_rc: 0, err: false }
    }

    pub(crate) fn lower_bound(
        search: &'a [Value],
        orders: &'a [KeySortOrder],
        enc: TextEncoding,
    ) -> Self {
        Self { search, orders, enc, default_rc: 1, err: false }
    }
}

impl IdxKeyCompare for ValueKeyCompare<'_> {
    fn compare(&mut self, cell_key: &[u8]) -> i32 {
        let Ok(cell_vals) = decode_record_with_encoding(cell_key, self.enc) else {
            self.err = true;
            return 0;
        };
        let n = self.search.len().min(cell_vals.len());
        for i in 0..n {
            let ord = self.orders.get(i).cloned().unwrap_or_default();
            match compare_value_with_order(&cell_vals[i], &self.search[i], &ord, self.enc) {
                Ok(Ordering::Less) => return -1,
                Ok(Ordering::Greater) => return 1,
                Ok(Ordering::Equal) => {}
                Err(_) => {
                    self.err = true;
                    return 0;
                }
            }
        }
        self.default_rc
    }

    fn has_error(&self) -> bool {
        self.err
    }

    fn clear_error(&mut self) {
        self.err = false;
    }
}

pub(crate) fn compare_value_with_order(
    lhs: &Value,
    rhs: &Value,
    order: &KeySortOrder,
    enc: TextEncoding,
) -> Result<Ordering> {
    if matches!(lhs, Value::Null) && matches!(rhs, Value::Null) {
        return Ok(Ordering::Equal);
    }
    if matches!(lhs, Value::Null) {
        return Ok(if order.nulls_last { Ordering::Greater } else { Ordering::Less });
    }
    if matches!(rhs, Value::Null) {
        return Ok(if order.nulls_last { Ordering::Less } else { Ordering::Greater });
    }
    let ord = match &order.custom_collation {
        Some(cc) => {
            if let (Value::Text(_) | Value::RawText(_), Value::Text(_) | Value::RawText(_)) =
                (lhs, rhs)
            {
                let a = String::from_utf8_lossy(lhs.as_bytes().unwrap_or(b""));
                let b = String::from_utf8_lossy(rhs.as_bytes().unwrap_or(b""));
                (cc.comparator)(&a, &b)?
            } else {
                lhs.cmp_sqlite_with_encoding(rhs, order.collation, enc)
            }
        }
        None => lhs.cmp_sqlite_with_encoding(rhs, order.collation, enc),
    };
    Ok(if order.desc { ord.reverse() } else { ord })
}

/// Active cursor wrapped around C's [`BtCursor`].
#[derive(Clone, Debug)]
pub(crate) struct BtreeCursor {
    pub(crate) bt: BtCursor,
    pub(crate) root_pgno: Pgno,
    pub(crate) kind: CursorKind,
    pub(crate) writable: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct CursorSlot {
    pub(crate) generation: u32,
    pub(crate) cursor: Option<BtreeCursor>,
}

#[inline]
fn cursor_slot_index(id: CursorId) -> usize {
    (id.0 >> 32) as usize
}

#[inline]
fn cursor_generation(id: CursorId) -> u32 {
    (id.0 & 0xFFFF_FFFF) as u32
}

#[inline]
fn fault_error(code: i32) -> SqliteError {
    let msg = if code == extended::SQLITE_ABORT_ROLLBACK {
        "abort due to ROLLBACK"
    } else {
        ErrorCode::from_raw_primary(code).as_str()
    };
    SqliteError::with_extended(code, msg)
}

impl BtShared {
    #[inline]
    fn get_cursor(&self, id: CursorId) -> Option<&BtreeCursor> {
        let slot = cursor_slot_index(id);
        let generation = cursor_generation(id);
        let entry = self.cursor_slots.get(slot)?;
        if entry.generation == generation {
            entry.cursor.as_ref()
        } else {
            None
        }
    }

    fn take_cursor(&mut self, id: CursorId) -> Result<BtreeCursor> {
        let slot = cursor_slot_index(id);
        let generation = cursor_generation(id);
        let Some(entry) = self.cursor_slots.get_mut(slot) else {
            return Err(SqliteError::misuse("invalid or closed Btree cursor"));
        };
        if entry.generation != generation {
            return Err(SqliteError::misuse("invalid or closed Btree cursor"));
        }
        entry
            .cursor
            .take()
            .ok_or_else(|| SqliteError::misuse("invalid or closed Btree cursor"))
    }

    #[inline]
    fn put_cursor(&mut self, id: CursorId, cur: BtreeCursor) {
        let slot = cursor_slot_index(id);
        if let Some(entry) = self.cursor_slots.get_mut(slot)
            && entry.generation == cursor_generation(id)
        {
            entry.cursor = Some(cur);
        }
    }

    fn with_cursor<R>(
        &mut self,
        id: CursorId,
        f: impl FnOnce(&mut Self, &mut BtreeCursor) -> Result<R>,
    ) -> Result<R> {
        let mut cur = self.take_cursor(id)?;
        let res = f(self, &mut cur);
        self.put_cursor(id, cur);
        res
    }

    /// Opens a new lazy [`BtCursor`]-backed cursor on `root_pgno`.
    pub fn open_cursor(&mut self, root_pgno: Pgno, kind: CursorKind, writable: bool) -> CursorId {
        let is_index = matches!(kind, CursorKind::Index { .. });
        let bt = self
            .bc_cursor(root_pgno, writable, is_index)
            .unwrap_or_else(|_| BtCursor::detached());
        let cur = BtreeCursor { bt, root_pgno, kind, writable };
        let generation = self.next_cursor_gen.wrapping_add(1).max(1);
        self.next_cursor_gen = generation;
        let slot = if let Some(free_idx) = self.free_cursor_slots.pop() {
            let idx = free_idx as usize;
            self.cursor_slots[idx] = CursorSlot { generation, cursor: Some(cur) };
            idx
        } else {
            let idx = self.cursor_slots.len();
            self.cursor_slots.push(CursorSlot { generation, cursor: Some(cur) });
            idx
        };
        self.open_cursor_count += 1;
        CursorId(((slot as u64) << 32) | u64::from(generation))
    }

    /// Convenience wrapper for opening a Table B+Tree cursor.
    pub fn open_table_cursor(&mut self, root_pgno: Pgno, writable: bool) -> CursorId {
        self.open_cursor(root_pgno, CursorKind::Table, writable)
    }

    /// Convenience wrapper for opening an Index / `WITHOUT ROWID` B-Tree cursor.
    pub fn open_index_cursor(
        &mut self,
        root_pgno: Pgno,
        orders: Vec<KeySortOrder>,
        writable: bool,
    ) -> CursorId {
        self.open_cursor(root_pgno, CursorKind::Index { orders }, writable)
    }

    /// Closes a registered cursor, releasing all its pinned pages via `bc_close_cursor`.
    pub fn close_cursor(&mut self, id: CursorId) -> bool {
        let slot = cursor_slot_index(id);
        let generation = cursor_generation(id);
        let Some(entry) = self.cursor_slots.get_mut(slot) else {
            return false;
        };
        if entry.generation != generation || entry.cursor.is_none() {
            return false;
        }
        let Some(mut cur) = entry.cursor.take() else {
            return false;
        };
        entry.generation = entry.generation.wrapping_add(1);
        self.free_cursor_slots.push(slot as u32);
        self.open_cursor_count = self.open_cursor_count.saturating_sub(1);
        self.bc_close_cursor(&mut cur.bt);
        true
    }

    /// Closes every registered cursor on this Btree.
    pub fn close_all_cursors(&mut self) {
        let mut to_close = Vec::new();
        for (idx, entry) in self.cursor_slots.iter_mut().enumerate() {
            if let Some(cur) = entry.cursor.take() {
                entry.generation = entry.generation.wrapping_add(1);
                self.free_cursor_slots.push(idx as u32);
                to_close.push(cur);
            }
        }
        self.open_cursor_count = 0;
        for mut cur in to_close {
            self.bc_close_cursor(&mut cur.bt);
        }
    }

    /// Invalidates cached cursor pages after an external page-cache reset.
    pub(crate) fn invalidate_all_cursor_caches(&mut self) {
        // `BtCursor::bc_live` automatically checks `pager.pcache_epoch()`; nothing else needed.
    }

    /// Remaps `root_pgno` on open cursors after `auto_vacuum` relocates a root page.
    pub(crate) fn remap_open_cursor_roots(&mut self, old_root: Pgno, new_root: Pgno) {
        for entry in &mut self.cursor_slots {
            if let Some(cur) = &mut entry.cursor
                && cur.root_pgno == old_root
            {
                cur.root_pgno = new_root;
                cur.bt.pgno_root = new_root;
            }
        }
        self.bc_remap_parked_roots(old_root, new_root);
    }

    /// Returns the raw `BtCursor.e_state` (`CURSOR_VALID` .. `CURSOR_FAULT`) of `id`.
    #[inline]
    pub fn cursor_e_state(&self, id: CursorId) -> Option<u8> {
        self.get_cursor(id).map(|c| c.bt.e_state)
    }

    /// Returns the `BtCursor.skip_next` directional skip value of `id`.
    #[inline]
    pub fn cursor_skip_next(&self, id: CursorId) -> Option<i32> {
        self.get_cursor(id).map(|c| c.bt.skip_next)
    }

    /// Returns the current page number the cursor is positioned on (`0` if none).
    #[inline]
    pub fn cursor_current_pgno(&self, id: CursorId) -> Option<Pgno> {
        self.get_cursor(id).map(|c| c.bt.page_no())
    }

    /// Returns the fault error code if `id` is in `CURSOR_FAULT`.
    #[inline]
    pub fn cursor_fault_code(&self, id: CursorId) -> Option<i32> {
        self.get_cursor(id).and_then(|c| c.bt.fault_code())
    }

    #[inline]
    pub fn cursor_root_pgno(&self, id: CursorId) -> Option<Pgno> {
        self.get_cursor(id).map(|c| c.root_pgno)
    }

    #[inline]
    pub fn open_cursor_count(&self) -> usize {
        self.open_cursor_count
    }

    #[inline]
    pub fn has_open_cursors(&self) -> bool {
        self.open_cursor_count > 0
    }

    pub fn has_other_cursors_on_root(&self, root_pgno: Pgno, exclude: Option<CursorId>) -> bool {
        let exclude_pair = exclude.map(|id| (cursor_slot_index(id), cursor_generation(id)));
        self.cursor_slots.iter().enumerate().any(|(slot, entry)| {
            if Some((slot, entry.generation)) == exclude_pair {
                return false;
            }
            entry.cursor.as_ref().is_some_and(|c| c.root_pgno == root_pgno)
        })
    }

    pub fn has_any_other_open_cursor(&self, exclude: Option<CursorId>) -> bool {
        match exclude {
            Some(id) => {
                let is_live = self.get_cursor(id).is_some();
                if is_live { self.open_cursor_count > 1 } else { self.open_cursor_count > 0 }
            }
            None => self.open_cursor_count > 0,
        }
    }

    /// Sequence counter bumped on every full `trip_cursors(code, false)`.
    #[inline]
    pub fn read_trip_seq(&self) -> u64 {
        self.read_trip_seq
    }

    /// Reads `len` bytes starting at `offset` from `cur.bt` in page-sized chunks, checking
    /// `interrupt_flag` between overflow pages.
    fn read_bt_payload_range_interruptible(
        &mut self,
        cur: &mut BtCursor,
        offset: usize,
        len: usize,
    ) -> Result<Vec<u8>> {
        self.check_interrupted()?;
        if len == 0 {
            return Ok(Vec::new());
        }
        let step = (self.pager.usable_size() as usize).saturating_sub(4).max(1);
        let mut out = vec![0u8; len];
        let mut done = 0usize;
        while done < len {
            self.check_interrupted()?;
            let take = (len - done).min(step);
            self.bc_payload(cur, (offset + done) as u32, &mut out[done..done + take])?;
            done += take;
        }
        Ok(out)
    }

    /// Reads the entire payload of `cur.bt` in page-sized chunks, checking `interrupt_flag`
    /// between overflow pages so mid-overflow interrupts fire promptly.
    pub(crate) fn read_bt_payload_interruptible(&mut self, cur: &mut BtCursor) -> Result<Vec<u8>> {
        self.check_interrupted()?;
        let total = self.bc_payload_size(cur)? as usize;
        self.read_bt_payload_range_interruptible(cur, 0, total)
    }

    /// Restores a `CURSOR_REQUIRESEEK` cursor (table or index) via `BtCursor`.
    fn restore_bt_cursor(&mut self, cur: &mut BtreeCursor) -> Result<bool> {
        self.check_interrupted()?;
        if cur.bt.e_state == CURSOR_FAULT {
            return Err(fault_error(cur.bt.skip_next));
        }
        if cur.bt.e_state < CURSOR_REQUIRESEEK {
            return Ok(cur.bt.e_state == CURSOR_VALID || cur.bt.e_state == CURSOR_SKIPNEXT);
        }
        match &cur.kind {
            CursorKind::Table => {
                let _diff = self.bc_cursor_restore(&mut cur.bt)?;
                Ok(cur.bt.e_state == CURSOR_VALID || cur.bt.e_state == CURSOR_SKIPNEXT)
            }
            CursorKind::Index { orders } => {
                let Some(key_bytes) = self.bc_restore_index_begin(&mut cur.bt)? else {
                    return Ok(
                        cur.bt.e_state == CURSOR_VALID || cur.bt.e_state == CURSOR_SKIPNEXT,
                    );
                };
                let enc = self.encoding();
                let key_vals = decode_record_with_encoding(&key_bytes, enc)?;
                let mut cmp = ValueKeyCompare::exact(&key_vals, orders, enc);
                let moved = self.bc_index_moveto(&mut cur.bt, &mut cmp);
                self.bc_restore_index_end(&mut cur.bt, key_bytes, moved)?;
                Ok(cur.bt.e_state == CURSOR_VALID || cur.bt.e_state == CURSOR_SKIPNEXT)
            }
        }
    }

    fn save_bt_cursor(&mut self, cur: &mut BtreeCursor) -> Result<bool> {
        self.check_interrupted()?;
        if cur.bt.e_state == CURSOR_FAULT {
            return Err(fault_error(cur.bt.skip_next));
        }
        if cur.bt.e_state != CURSOR_VALID && cur.bt.e_state != CURSOR_SKIPNEXT {
            return Ok(false);
        }
        if matches!(cur.kind, CursorKind::Index { .. }) {
            // Walk overflow pages with interrupt checks before `bc_save_cursor_position`.
            let _ = self.read_bt_payload_interruptible(&mut cur.bt)?;
        }
        self.bc_save_cursor_position(&mut cur.bt)?;
        Ok(true)
    }

    pub fn save_cursor_position(&mut self, id: CursorId) -> Result<bool> {
        self.with_cursor(id, |bt, cur| bt.save_bt_cursor(cur))
    }

    pub fn restore_cursor_position(&mut self, id: CursorId) -> Result<bool> {
        self.with_cursor(id, |bt, cur| bt.restore_bt_cursor(cur))
    }

    /// Saves all valid cursors matching `root_filter` (or all cursors if `None`), excluding
    /// `exclude_cursor`.
    pub fn save_all_cursors(
        &mut self,
        root_filter: Option<Pgno>,
        exclude_cursor: Option<CursorId>,
    ) -> Result<usize> {
        let exclude_pair = exclude_cursor.map(|id| (cursor_slot_index(id), cursor_generation(id)));
        let mut ids = Vec::new();
        for (slot, entry) in self.cursor_slots.iter().enumerate() {
            if Some((slot, entry.generation)) == exclude_pair {
                continue;
            }
            if let Some(cur) = &entry.cursor
                && root_filter.is_none_or(|r| cur.root_pgno == r)
                && (cur.bt.e_state == CURSOR_VALID || cur.bt.e_state == CURSOR_SKIPNEXT)
            {
                ids.push(CursorId(((slot as u64) << 32) | u64::from(entry.generation)));
            }
        }
        let mut saved = 0usize;
        for id in ids {
            if self.save_cursor_position(id)? {
                saved += 1;
            }
        }
        Ok(saved)
    }

    /// Saves all registered cursors and parked `BtCursor`s before a B-tree mutation.
    #[inline]
    pub fn save_cursors_for_mutation(
        &mut self,
        root_filter: Option<Pgno>,
        exclude_cursor: Option<CursorId>,
    ) -> Result<usize> {
        if self.cursor_slots.is_empty() && self.bcs.is_empty() {
            return Ok(0);
        }
        let n = self.save_all_cursors(root_filter, exclude_cursor)?;
        self.bc_save_parked(root_filter)?;
        Ok(n)
    }

    /// `sqlite3BtreeTripAllCursors(pBtree, errCode, writeOnly)` (`btree.c:4510-4536`).
    pub fn trip_cursors(&mut self, trip_code: i32, write_only: bool) -> Result<()> {
        if !write_only {
            self.read_trip_seq = self.read_trip_seq.wrapping_add(1);
        }
        let mut ro_to_save = Vec::new();
        let mut all_ids = Vec::new();
        for (slot, entry) in self.cursor_slots.iter().enumerate() {
            if let Some(cur) = &entry.cursor {
                let id = CursorId(((slot as u64) << 32) | u64::from(entry.generation));
                all_ids.push((id, cur.writable, cur.bt.e_state));
                if write_only
                    && !cur.writable
                    && (cur.bt.e_state == CURSOR_VALID || cur.bt.e_state == CURSOR_SKIPNEXT)
                {
                    ro_to_save.push(id);
                }
            }
        }
        if write_only {
            for id in ro_to_save {
                if let Err(err) = self.save_cursor_position(id) {
                    // C `btree.c:4530`: if saving a read-only cursor fails, escalate EVERY open
                    // cursor to `CURSOR_FAULT` with `err.extended_code` and return `Err(err)`.
                    let fault_code = err.extended_code;
                    for (cid, _, _) in &all_ids {
                        let _ = self.with_cursor(*cid, |bt, cur| {
                            bt.bc_close_cursor(&mut cur.bt);
                            cur.bt.clear_cursor();
                            cur.bt.e_state = CURSOR_FAULT;
                            cur.bt.skip_next = fault_code;
                            Ok(())
                        });
                    }
                    self.bc_trip_parked(fault_code, false);
                    return Err(err);
                }
            }
        }
        for (id, writable, _) in all_ids {
            if !write_only || writable {
                let _ = self.with_cursor(id, |bt, cur| {
                    bt.bc_close_cursor(&mut cur.bt);
                    cur.bt.clear_cursor();
                    cur.bt.e_state = CURSOR_FAULT;
                    cur.bt.skip_next = trip_code;
                    Ok(())
                });
            }
        }
        self.bc_trip_parked(trip_code, write_only);
        Ok(())
    }

    pub fn cursor_first(&mut self, id: CursorId) -> Result<bool> {
        self.with_cursor(id, |bt, cur| {
            bt.check_interrupted()?;
            if cur.bt.e_state == CURSOR_FAULT {
                return Err(fault_error(cur.bt.skip_next));
            }
            let empty = bt.bc_first(&mut cur.bt)?;
            Ok(!empty)
        })
    }

    pub fn cursor_last(&mut self, id: CursorId) -> Result<bool> {
        self.with_cursor(id, |bt, cur| {
            bt.check_interrupted()?;
            if cur.bt.e_state == CURSOR_FAULT {
                return Err(fault_error(cur.bt.skip_next));
            }
            let empty = bt.bc_last(&mut cur.bt)?;
            Ok(!empty)
        })
    }

    pub fn cursor_next(&mut self, id: CursorId) -> Result<bool> {
        self.with_cursor(id, |bt, cur| {
            bt.check_interrupted()?;
            if cur.bt.e_state == CURSOR_FAULT {
                return Err(fault_error(cur.bt.skip_next));
            }
            if cur.bt.e_state == CURSOR_REQUIRESEEK && !bt.restore_bt_cursor(cur)? {
                return Ok(false);
            }
            if cur.bt.e_state == CURSOR_INVALID {
                return Ok(false);
            }
            bt.bc_next(&mut cur.bt)
        })
    }

    pub fn cursor_prev(&mut self, id: CursorId) -> Result<bool> {
        self.with_cursor(id, |bt, cur| {
            bt.check_interrupted()?;
            if cur.bt.e_state == CURSOR_FAULT {
                return Err(fault_error(cur.bt.skip_next));
            }
            if cur.bt.e_state == CURSOR_REQUIRESEEK && !bt.restore_bt_cursor(cur)? {
                return Ok(false);
            }
            if cur.bt.e_state == CURSOR_INVALID {
                return Ok(false);
            }
            bt.bc_previous(&mut cur.bt)
        })
    }

    pub fn cursor_seek_rowid(&mut self, id: CursorId, rowid: i64) -> Result<bool> {
        self.with_cursor(id, |bt, cur| {
            bt.check_interrupted()?;
            if cur.bt.e_state == CURSOR_FAULT {
                return Err(fault_error(cur.bt.skip_next));
            }
            let res = bt.bc_table_moveto(&mut cur.bt, rowid, false)?;
            if res == 0 && cur.bt.e_state == CURSOR_VALID {
                Ok(true)
            } else {
                bt.bc_invalidate(&mut cur.bt);
                Ok(false)
            }
        })
    }

    pub fn cursor_seek_index_ge(&mut self, id: CursorId, key_values: &[Value]) -> Result<bool> {
        self.with_cursor(id, |bt, cur| {
            bt.check_interrupted()?;
            if cur.bt.e_state == CURSOR_FAULT {
                return Err(fault_error(cur.bt.skip_next));
            }
            let CursorKind::Index { orders } = &cur.kind else {
                return Err(SqliteError::misuse(
                    "cursor_seek_index_ge requires an Index cursor",
                ));
            };
            let enc = bt.encoding();
            let mut cmp = ValueKeyCompare::lower_bound(key_values, orders, enc);
            let res = bt.bc_index_moveto(&mut cur.bt, &mut cmp)?;
            if cur.bt.e_state != CURSOR_VALID {
                return Ok(false);
            }
            if res < 0 {
                bt.bc_next(&mut cur.bt)
            } else {
                Ok(true)
            }
        })
    }

    fn current_index_prefix_matches(
        &mut self,
        cur: &mut BtreeCursor,
        prefix_values: &[Value],
    ) -> Result<bool> {
        let CursorKind::Index { orders } = &cur.kind else {
            return Err(SqliteError::misuse("index prefix match requires an Index cursor"));
        };
        let enc = self.encoding();
        let rec = self.read_bt_payload_interruptible(&mut cur.bt)?;
        let vals = decode_record_with_encoding(&rec, enc)?;
        if vals.len() < prefix_values.len() {
            return Ok(false);
        }
        for (i, target) in prefix_values.iter().enumerate() {
            let ord = orders.get(i).cloned().unwrap_or_default();
            if compare_value_with_order(&vals[i], target, &ord, enc)? != Ordering::Equal {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub fn cursor_seek_index_equal_first(
        &mut self,
        id: CursorId,
        prefix_values: &[Value],
    ) -> Result<bool> {
        if !self.cursor_seek_index_ge(id, prefix_values)? {
            return Ok(false);
        }
        self.with_cursor(id, |bt, cur| {
            if bt.current_index_prefix_matches(cur, prefix_values)? {
                Ok(true)
            } else {
                bt.bc_invalidate(&mut cur.bt);
                Ok(false)
            }
        })
    }

    pub fn cursor_next_index_matching(
        &mut self,
        id: CursorId,
        prefix_values: &[Value],
    ) -> Result<bool> {
        if !self.cursor_next(id)? {
            return Ok(false);
        }
        self.with_cursor(id, |bt, cur| {
            if bt.current_index_prefix_matches(cur, prefix_values)? {
                Ok(true)
            } else {
                bt.bc_invalidate(&mut cur.bt);
                Ok(false)
            }
        })
    }

    pub fn cursor_is_eof(&mut self, id: CursorId) -> Result<bool> {
        self.with_cursor(id, |bt, cur| {
            if cur.bt.e_state == CURSOR_FAULT {
                return Err(fault_error(cur.bt.skip_next));
            }
            if cur.bt.e_state == CURSOR_REQUIRESEEK {
                bt.restore_bt_cursor(cur)?;
            }
            Ok(cur.bt.e_state == CURSOR_INVALID)
        })
    }

    pub fn cursor_rowid(&mut self, id: CursorId) -> Result<i64> {
        self.with_cursor(id, |bt, cur| {
            bt.check_interrupted()?;
            if cur.bt.e_state == CURSOR_FAULT {
                return Err(fault_error(cur.bt.skip_next));
            }
            if cur.bt.e_state == CURSOR_REQUIRESEEK {
                bt.restore_bt_cursor(cur)?;
            }
            if cur.bt.e_state != CURSOR_VALID && cur.bt.e_state != CURSOR_SKIPNEXT {
                return Err(SqliteError::misuse("cursor_rowid on invalid/EOF cursor"));
            }
            match cur.kind {
                CursorKind::Table => bt.bc_integer_key(&mut cur.bt),
                CursorKind::Index { .. } => {
                    let payload = bt.read_bt_payload_interruptible(&mut cur.bt)?;
                    let enc = bt.encoding();
                    let vals = decode_record_with_encoding(&payload, enc)?;
                    match vals.last() {
                        Some(Value::Integer(rid)) => Ok(*rid),
                        _ => Err(crate::corrupt_bkpt("index record missing trailing integer rowid")),
                    }
                }
            }
        })
    }

    pub fn cursor_payload(&mut self, id: CursorId) -> Result<Vec<u8>> {
        self.with_cursor(id, |bt, cur| {
            bt.check_interrupted()?;
            if cur.bt.e_state == CURSOR_FAULT {
                return Err(fault_error(cur.bt.skip_next));
            }
            if cur.bt.e_state == CURSOR_REQUIRESEEK {
                bt.restore_bt_cursor(cur)?;
            }
            if cur.bt.e_state != CURSOR_VALID && cur.bt.e_state != CURSOR_SKIPNEXT {
                return Err(SqliteError::misuse("cursor_payload on invalid/EOF cursor"));
            }
            bt.read_bt_payload_interruptible(&mut cur.bt)
        })
    }

    pub fn cursor_column(&mut self, id: CursorId, col_idx: usize) -> Result<Option<Value>> {
        self.with_cursor(id, |bt, cur| {
            bt.check_interrupted()?;
            if cur.bt.e_state == CURSOR_FAULT {
                return Err(fault_error(cur.bt.skip_next));
            }
            if cur.bt.e_state == CURSOR_REQUIRESEEK {
                bt.restore_bt_cursor(cur)?;
            }
            if cur.bt.e_state != CURSOR_VALID && cur.bt.e_state != CURSOR_SKIPNEXT {
                return Err(SqliteError::misuse("cursor_column on invalid/EOF cursor"));
            }
            let enc = bt.encoding();
            let total = bt.bc_payload_size(&mut cur.bt)? as usize;
            if total == 0 {
                return Ok(None);
            }
            // Fast path: header and target column both fit in the local leaf slice (zero overflow reads).
            let hdr_size = {
                let local = bt.bc_payload_fetch(&cur.bt)?;
                if local.len() >= total {
                    return decode_record_column_with_encoding(&local[..total], col_idx, enc);
                }
                if let Ok(val) = decode_record_column_with_encoding(local, col_idx, enc) {
                    return Ok(val);
                }
                let (h, _) = get_varint(local)?;
                usize::try_from(h)
                    .map_err(|_| crate::corrupt_bkpt("record header size overflow"))?
            };
            if hdr_size > total {
                return Err(crate::corrupt_bkpt("record header exceeds record length"));
            }
            // Read only the record header bytes, locate `(serial_type, body_pos, len)` for `col_idx`,
            // then fetch only `[body_pos..body_pos + len]` via `bc_payload`.
            let hdr_buf = bt.read_bt_payload_range_interruptible(&mut cur.bt, 0, hdr_size)?;
            let (_, mut hdr_pos) = get_varint(&hdr_buf)?;
            if hdr_pos > hdr_size {
                return Err(crate::corrupt_bkpt("record header exceeds record length"));
            }
            let mut body_pos = hdr_size;
            let mut idx = 0usize;
            while hdr_pos < hdr_size {
                let (st, used) = get_varint(&hdr_buf[hdr_pos..hdr_size])?;
                hdr_pos += used;
                let len = serial_type_len(st)?;
                let end = body_pos
                    .checked_add(len)
                    .ok_or_else(|| crate::corrupt_bkpt("record body offset overflow"))?;
                if end > total {
                    return Err(crate::corrupt_bkpt(ErrorCode::Corrupt.as_str()));
                }
                if idx == col_idx {
                    let col_buf = bt.read_bt_payload_range_interruptible(&mut cur.bt, body_pos, len)?;
                    return Ok(Some(decode_serial_value_with_encoding(st, &col_buf, enc)?));
                }
                body_pos = end;
                idx += 1;
            }
            Ok(None)
        })
    }
}
