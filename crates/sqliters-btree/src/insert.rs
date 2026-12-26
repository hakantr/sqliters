//! Port of `sqlite3BtreeInsert()` of C SQLite 3.54.1 (`sqlite/src/btree.c`) and of what it
//! calls up to `balance()`: `fillInCell` (local / overflow split of the payload, overflow
//! chain allocation with its `nearby` hints and pointer-map entries), the overwrite
//! optimisation (`btreeOverwriteCell`, `btreeOverwriteContent`, `btreeOverwriteOverflowCell`),
//! the replace path (`BTREE_CLEAR_CELL`, the same-size in-place copy, `dropCell`) and
//! `insertCellFast` → `allocateSpace` (freeblock first-fit, gap, `defragmentPage`).
//!
//! C works on a `BtCursor`; here every entry point first finds the page and the cell index the
//! cursor would be on (`sqlite3BtreeTableMoveto` / `sqlite3BtreeIndexMoveto`, or the position a
//! caller already holds), recording the page path in a [`BalCursor`], and then performs C's
//! steps on the raw page. A cell that does not fit becomes an overflow cell of the page and
//! [`Btree::balance`] (`balance.rs`) redistributes — `balance_quick`, `balance_nonroot`,
//! `balance_deeper` exactly as for C.
//!
//! The common case — a new cell that fits into the gap of a page without freeblocks — is, as
//! in C, nothing but `insertCell`: `allocateSpace` then returns `top - size`, the cell is
//! written there and its pointer is inserted. That case is answered without computing the free
//! space of the page (`MemPage.nFree`): a cell that fits into the gap cannot be an overflow
//! cell. Only when the gap is too small is `nFree` computed, to choose between an overflow
//! cell and `defragmentPage` the way C does.

#![allow(unexpected_cfgs)]

use super::*;
use crate::balance::{
    BalCursor, CellInfo, OvflCells, PgKind, SLOT_GAP, allocate_space, at, compute_free_space,
    drop_cell, get2, get4, hdr_of, parse_cell, put2,
};

/// `SQLITE_CORRUPT_BKPT`: the caller sees only the code, whose message is sqlite3ErrStr()'s
/// "database disk image is malformed"; `_why` names the check for the reader.
#[cold]
fn corrupt(_why: &'static str) -> SqliteError {
    crate::corrupt_bkpt("database disk image is malformed")
}

/// The destination side of `sqlite3BtreeTransferRow` while it runs.
pub struct TransferDest {
    head: [u8; 24],
    n_head: usize,
    /// `nOut`: bytes the next chunk takes.
    n_out: usize,
    /// `nRem`.
    n_rem: usize,
    local: Vec<u8>,
    ovfl: Pgno,
    /// `pPageOut`: the overflow page being filled (a reference is held on it).
    page_out: Pgno,
    first: bool,
    overflow: bool,
}

impl TransferDest {
    /// Bytes the next chunk takes (`nOut`).
    pub fn chunk_len(&self) -> usize {
        self.n_out
    }
}

/// The cell `sqlite3BtreeTransferRow` leaves in `pBt->pTmpSpace` (`nPreformatSize`).
pub(crate) struct TransferCell {
    head: [u8; 24],
    n_head: usize,
    local: Vec<u8>,
    ovfl: Pgno,
    size: usize,
}

/// A cell as `fillInCell` builds it in `pBt->pTmpSpace`: header (child pointer on interior
/// pages, payload size, rowid on table leaves), the local part of the payload and the number
/// of the first overflow page.
pub(crate) struct NewCell<'a> {
    head: [u8; 24],
    n_head: usize,
    local: std::borrow::Cow<'a, [u8]>,
    /// Zero bytes after `local` (`nZero` reaching into the local part).
    local_zero: usize,
    /// First overflow page, 0 when the whole payload is local.
    ovfl: Pgno,
    /// Bytes the cell takes on a page (`*pnSize`, at least 4).
    size: usize,
}

impl NewCell<'_> {
    /// Copies the cell to `dst` (`dst.len() == self.size`).
    #[inline]
    fn write(&self, dst: &mut [u8]) {
        dst[..self.n_head].copy_from_slice(&self.head[..self.n_head]);
        let mut p = self.n_head;
        dst[p..p + self.local.len()].copy_from_slice(&self.local);
        p += self.local.len();
        dst[p..p + self.local_zero].fill(0);
        p += self.local_zero;
        if self.ovfl != 0 {
            dst[p..p + 4].copy_from_slice(&self.ovfl.to_be_bytes());
            p += 4;
        }
        // `if( n<4 ){ n = 4; pPayload[nPayload] = 0; }`
        dst[p..].fill(0);
    }
}

/// Bytes of an `n_payload`-byte payload that stay on a page of kind `k`
/// (`btreePayloadToLocal`).
#[inline]
fn local_len(k: &PgKind, usable: u32, n_payload: u32) -> u32 {
    if n_payload <= k.max_local {
        n_payload
    } else {
        let surplus = k.min_local + (n_payload - k.min_local) % (usable - 4);
        if surplus <= k.max_local {
            surplus
        } else {
            k.min_local
        }
    }
}

/// `sqlite3BtreeTableMoveto` on one leaf: `(idx, found)` — the cell holding `rowid`, or the
/// Whether `buf` equals the bytes of `payload ++ zeros` from `start` (`nZero` of
/// `sqlite3BtreeInsert`: bytes past `payload` are zero).
fn virt_eq(buf: &[u8], payload: &[u8], start: usize) -> bool {
    let n_data = payload.len().saturating_sub(start).min(buf.len());
    buf[..n_data] == payload[start.min(payload.len())..][..n_data] && buf[n_data..].iter().all(|&b| b == 0)
}

/// Copies `payload ++ zeros` from `start` into `buf`.
fn virt_copy(buf: &mut [u8], payload: &[u8], start: usize) {
    let n_data = payload.len().saturating_sub(start).min(buf.len());
    buf[..n_data].copy_from_slice(&payload[start.min(payload.len())..][..n_data]);
    buf[n_data..].fill(0);
}

impl BtShared {
    /// Decision trace only: `ins` inside an insert, `del` inside a delete (C: which of
    /// `sqlite3BtreeInsert` / `sqlite3BtreeDelete` is running).
    #[inline]
    #[allow(dead_code)]
    pub(crate) const fn tr_ctx(&self) -> &'static str {
        if self.tr_ins { "ins" } else { "del" }
    }

    /// The overflow part of `fillInCell`: stores `rest` (the payload after its local part) on
    /// newly allocated overflow pages and returns the first one. Every page is allocated near
    /// the previous page of the chain (`nearby` = 0 for the first; in auto-vacuum mode the page
    /// after it, pointer-map and pending-byte pages skipped) and gets its pointer-map entry at
    /// once — the first page as `PTRMAP_OVERFLOW1` of page 0, corrected by `insertCell` (or by
    /// the balancer) once the page of the cell is known.
    fn fill_overflow_chain(&mut self, rest: &[u8], rest_zero: usize) -> Result<Pgno> {
        let usable = self.pager.usable_size();
        let chunk_cap = usable as usize - 4;
        let auto_vac = self.is_auto_vacuum();
        let lock_pg = self.lock_byte_page();
        let mut first: Pgno = 0;
        let mut prev: Pgno = 0;
        // `sqlite3BtreeTransferRow` (`BTREE_PREFORMAT`): every overflow page of a transferred
        // cell is allocated with `nearby = 0`.
        let transfer = self.preformat;
        // `pToRelease`: the overflow page being filled stays referenced until the next one is
        // allocated ("releasePage(pToRelease); pToRelease = pOvfl").
        let mut to_release: Pgno = 0;
        let total = rest.len() + rest_zero;
        let mut done = 0usize;
        while done < total {
            let n_chunk = chunk_cap.min(total - done);
            let chunk = if done < rest.len() { &rest[done..rest.len().min(done + n_chunk)] } else { &[][..] };
            done += n_chunk;
            let mut nearby = prev;
            if transfer {
                nearby = 0;
            } else if auto_vac {
                nearby += 1;
                while is_ptrmap_page(nearby, usable, lock_pg) || nearby == lock_pg {
                    nearby += 1;
                }
            }
            // fillInCell: "rc = allocateBtreePage(pBt, &pOvfl, &pgnoOvfl, pgnoOvfl, 0); ... if( rc ){
            // releasePage(pToRelease); return rc; }"
            let pg = match self.allocate_btree_page(AllocMode::Near(nearby)) {
                Ok(pg) => pg,
                Err(e) => {
                    if to_release != 0 {
                        self.unpin(to_release);
                    }
                    return Err(e);
                }
            };
            // an error from here on: "if( rc ){ releasePage(pOvfl); } ... releasePage(pToRelease)"
            let filled: Result<()> = (|| {
                if auto_vac {
                    let e_type = if prev != 0 {
                        PtrmapType::Overflow2
                    } else {
                        PtrmapType::Overflow1
                    };
                    self.ptrmap_put(pg, e_type, prev)?;
                }
                if prev == 0 {
                    first = pg;
                } else {
                    self.pager.write_page(prev)?[..4].copy_from_slice(&pg.to_be_bytes());
                }
                let d = self.pager.write_page(pg)?;
                d[..4].fill(0);
                d[4..4 + chunk.len()].copy_from_slice(chunk);
                // (`nZero`: the zero tail of the payload, written straight to the page)
                d[4 + chunk.len()..4 + n_chunk].fill(0);
                Ok(())
            })();
            if let Err(e) = filled {
                self.unpin(pg);
                if to_release != 0 {
                    self.unpin(to_release);
                }
                return Err(e);
            }
            if to_release != 0 {
                self.unpin(to_release);
            }
            to_release = pg;
            prev = pg;
        }
        if to_release != 0 {
            self.unpin(to_release);
        }
        Ok(first)
    }

    /// `fillInCell(pPage, pCell, pX, &szNew)` for a page of kind `k`. `child` is the left child
    /// pointer of the cell being replaced on an interior index page.
    fn fill_in_cell<'a>(
        &mut self,
        k: &PgKind,
        child: [u8; 4],
        rowid: i64,
        payload: &'a [u8],
    ) -> Result<NewCell<'a>> {
        // `BTREE_PREFORMAT`: the cell `sqlite3BtreeTransferRow` left in `pBt->pTmpSpace`
        if self.preformat
            && let Some(tc) = self.transfer_cell.take()
        {
            return Ok(NewCell {
                head: tc.head,
                n_head: tc.n_head,
                local: std::borrow::Cow::Owned(tc.local),
                local_zero: 0,
                ovfl: tc.ovfl,
                size: tc.size,
            });
        }
        let usable = self.pager.usable_size();
        let n_payload = u32::try_from(payload.len() + self.pay_zero)
            .map_err(|_| SqliteError::new(ErrorCode::TooBig, "row payload exceeds 4GiB"))?;
        let mut head = [0u8; 24];
        let total = payload.len() + self.pay_zero;
        let mut n = 0;
        if !k.leaf {
            head[..4].copy_from_slice(&child);
            n = 4;
        }
        n += put_varint(&mut head[n..], u64::from(n_payload));
        if k.int_key {
            n += put_varint(&mut head[n..], rowid as u64);
        }
        let n_local = local_len(k, usable, n_payload) as usize;
        if self.preformat && self.dtrace_persistent() {
            sqliters_types::dtrace!(
                "TR|xf|row|pay={} local={} o={}",
                n_payload,
                n_local,
                if n_local == total {
                    "local"
                } else {
                    "overflow"
                }
            );
        }
        if n_local == total {
            return Ok(NewCell {
                head,
                n_head: n,
                local: std::borrow::Cow::Borrowed(payload),
                local_zero: self.pay_zero,
                ovfl: 0,
                size: (n + n_local).max(4),
            });
        }
        // `nZero` reaching into the local part: the first `n_local` bytes of data ++ zeros
        let local_data = n_local.min(payload.len());
        let local_zero = n_local - local_data;
        let first = self.fill_overflow_chain(&payload[local_data..], self.pay_zero - local_zero)?;
        Ok(NewCell {
            head,
            n_head: n,
            local: std::borrow::Cow::Borrowed(&payload[..local_data]),
            local_zero,
            ovfl: first,
            size: n + n_local + 4,
        })
    }

    /// `insertCellFast(pPage, i, pCell, sz)` on page `pgno` holding `n_cell` cells. Returns
    /// `false` when the cell does not fit (`sz+2 > pPage->nFree`): the page is then not
    /// touched and the caller makes the cell an overflow cell.
    fn page_insert_cell(
        &mut self,
        pgno: Pgno,
        k: &PgKind,
        n_cell: usize,
        i: usize,
        cell: &NewCell<'_>,
        known_free: Option<i32>,
    ) -> Result<bool> {
        let usable = self.pager.usable_size() as usize;
        let hdr = hdr_of(pgno);
        let sz = cell.size;
        let ptr0 = hdr + 8 + k.child_ptr;
        // Read-only part: get or compute `pPage->nFree` (btree.c:9716 `if( pPage->nFree<0 )
        // btreeComputeFreeSpace(pPage)`).
        let cached_free = known_free.or_else(|| self.pager.page_n_free(pgno));
        let (gap_only, n_free, fits) = {
            let d = self.pager.read_page(pgno)?;
            if d.len() < usable || ptr0 + 2 * n_cell + 2 > d.len() {
                return Err(corrupt("b-tree page buffer too small"));
            }
            let gap = ptr0 + 2 * n_cell;
            let mut top = get2(d, hdr + 5);
            if top == 0 && usable == 65_536 {
                top = 65_536;
            }
            let has_freeblock = d[hdr + 1] != 0 || d[hdr + 2] != 0;
            let n_free = match cached_free {
                Some(n) => n,
                None if !has_freeblock && gap + 2 + sz <= top && top <= usable => {
                    if usize::from(d[hdr + 7]) + top > usable {
                        return Err(corrupt("free space of page out of range"));
                    }
                    (usize::from(d[hdr + 7]) + top - gap) as i32
                }
                None => compute_free_space(d, hdr, k.child_ptr, n_cell, usable)?,
            };
            if sz as i32 + 2 > n_free {
                (false, n_free, false)
            } else {
                let gap_only = !has_freeblock && gap + 2 + sz <= top && top <= usable;
                (gap_only, n_free, true)
            }
        };
        if !fits {
            // Keep the computed nFree cached on overflow just as C does (btree.c:9716).
            self.pager.set_page_n_free(pgno, n_free);
            if self.dtrace_persistent() {
                sqliters_types::dtrace!(
                    "TR|ins|slot|ctx={} pg={} i={} sz={} o=overflow",
                    self.tr_ctx(),
                    pgno,
                    i,
                    sz
                );
            }
            return Ok(false);
        }
        let mut tmp = std::mem::take(&mut self.bal_tmp);
        let res = (|| -> Result<(usize, u8)> {
            let d = self.pager.write_page(pgno)?;
            let (off, how) = if gap_only {
                let mut top = get2(d, hdr + 5);
                if top == 0 {
                    top = 65_536;
                }
                let off = top - sz;
                put2(d, hdr + 5, off);
                (off, SLOT_GAP)
            } else {
                allocate_space(d, hdr, k, usable, n_cell, n_free, sz, &mut tmp)?
            };
            if off + sz > d.len() {
                return Err(corrupt("allocateSpace returned a slot past page end"));
            }
            cell.write(&mut d[off..off + sz]);
            // insertCellFast (btree.c:7502, 7543-7548; trunk 15644ae):
            // On a corrupt database where two trees share a page, `i` may exceed `n_cell`.
            // C asserts `i <= nCell+nOverflow || CORRUPT_DB` and only shifts existing pointers
            // when `i < n_cell`.
            let ins = ptr0 + 2 * i;
            if ins + 2 > usable {
                return Err(corrupt("insertCell index out of range"));
            }
            if i < n_cell {
                d.copy_within(ins..ptr0 + 2 * n_cell, ins + 2);
            }
            put2(d, ins, off);
            put2(d, hdr + 3, n_cell + 1);
            Ok((off, how))
        })();
        self.bal_tmp = tmp;
        let (_off, _how) = res?;
        // insertCellFast (btree.c:7542): pPage->nFree -= (u16)(2 + sz)
        self.pager.set_page_n_free(pgno, n_free - (2 + sz as i32));
        if self.dtrace_persistent() {
            sqliters_types::dtrace!(
                "TR|ins|slot|ctx={} pg={} i={} sz={} o={} off={}",
                self.tr_ctx(),
                pgno,
                i,
                sz,
                crate::balance::slot_name(_how),
                _off
            );
        }
        if cell.ovfl != 0 && self.is_auto_vacuum() {
            // `ptrmapPutOvflPtr`: the overflow chain now belongs to this page.
            self.ptrmap_put(cell.ovfl, PtrmapType::Overflow1, pgno)?;
        }
        Ok(true)
    }

    /// The end of `sqlite3BtreeInsert` for a new entry: `insertCellFast` at index `idx` of the
    /// page `cur` is on and, when the page then has an overflow cell, `balance()`.
    fn insert_new_cell(
        &mut self,
        cur: &mut BalCursor,
        k: &PgKind,
        n_cell: usize,
        idx: usize,
        cell: &NewCell<'_>,
    ) -> Result<()> {
        let pgno = cur.page();
        if self.page_insert_cell(pgno, k, n_cell, idx, cell, None)? {
            return Ok(());
        }
        let mut ovfl = OvflCells::default();
        ovfl.push_with(idx, cell.size, |dst| cell.write(dst))?;
        cur.set_ovfl(cur.i_page, ovfl);
        self.balance(cur)
    }

    /// [`Self::replace_cell`] for a cursor of the machine (`sqlite3BtreeInsert`, `loc==0`).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn bc_replace_cell(
        &mut self,
        cur: &mut BalCursor,
        root_pgno: Pgno,
        pgno: Pgno,
        k: &PgKind,
        idx: usize,
        rowid: i64,
        payload: &[u8],
        overwrite: bool,
    ) -> Result<()> {
        self.replace_cell(Some(cur), root_pgno, pgno, k, idx, rowid, payload, overwrite).map(|_| ())
    }

    /// `fillInCell` + `insertCellFast` + `balance()` for a cursor of the machine
    /// (`sqlite3BtreeInsert`, `loc!=0`): a new cell at index `idx` of the page `cur` is on.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn bc_insert_new(
        &mut self,
        cur: &mut BalCursor,
        root_pgno: Pgno,
        k: &PgKind,
        n_cell: usize,
        idx: usize,
        rowid: i64,
        payload: &[u8],
    ) -> Result<()> {
        let _ = root_pgno;
        let cell = self.fill_in_cell(k, [0; 4], rowid, payload)?;
        if self.dtrace_persistent() {
            sqliters_types::dtrace!(
                "TR|ins|cell|root={} pg={} idx={} o=new sz={}",
                root_pgno,
                cur.page(),
                idx,
                cell.size
            );
        }
        self.insert_new_cell(cur, k, n_cell, idx, &cell)
    }

    /// `btreeOverwriteCell`: the cell at `off` of page `pgno` (parsed as `info`) has a payload
    /// of exactly `payload.len()` bytes; write `payload` over it, local part and overflow pages,
    /// making a page writable only when its bytes change (`btreeOverwriteContent`).
    fn overwrite_cell(
        &mut self,
        pgno: Pgno,
        cell_offset: usize,
        off: usize,
        info: &CellInfo,
        payload: &[u8],
    ) -> Result<()> {
        let usable = self.pager.usable_size() as usize;
        let n_local = info.n_local as usize;
        let n_total = payload.len() + self.pay_zero;
        let pay = off + info.n_hdr;
        let (same, ovfl) = {
            let d = self.pager.read_page(pgno)?;
            // `pCur->info.pPayload + pCur->info.nLocal > pPage->aDataEnd
            //  || pCur->info.pPayload < pPage->aData + pPage->cellOffset`
            if pay + n_local > d.len() || pay < cell_offset || n_local > n_total {
                return Err(corrupt("cell to overwrite lies outside its page"));
            }
            let same = virt_eq(&d[pay..pay + n_local], payload, 0);
            let ovfl = if n_local == n_total {
                0
            } else {
                if pay + n_local + 4 > d.len() {
                    return Err(corrupt("cell to overwrite lies outside its page"));
                }
                get4(d, pay + n_local)
            };
            (same, ovfl)
        };
        if !same {
            virt_copy(&mut self.pager.write_page(pgno)?[pay..pay + n_local], payload, 0);
        }
        if n_local == n_total {
            return Ok(());
        }
        // `btreeOverwriteOverflowCell`
        let chunk = usable - 4;
        let page_count = self.pager.page_count();
        let mut i_offset = n_local;
        let mut ovfl_pgno = ovfl;
        loop {
            if ovfl_pgno < 2 || ovfl_pgno > page_count {
                return Err(crate::corrupt_bkpt(format!(
                    "overflow page {ovfl_pgno} out of range"
                )));
            }
            let more = i_offset + chunk < n_total;
            let n = if more { chunk } else { n_total - i_offset };
            let (next, same) = {
                let raw = self.pager.read_page_unchecked(ovfl_pgno)?;
                (
                    get4(raw, 0),
                    virt_eq(&raw[4..4 + n], payload, i_offset),
                )
            };
            if !same {
                virt_copy(&mut self.pager.write_page(ovfl_pgno)?[4..4 + n], payload, i_offset);
            }
            if more {
                ovfl_pgno = next;
            }
            i_offset += n;
            if i_offset >= n_total {
                break;
            }
        }
        Ok(())
    }

    ///
    /// * `overwrite` and a payload of the same size → `btreeOverwriteCell`.
    /// * Otherwise `fillInCell` builds the new cell (allocating its overflow pages), the old
    ///   cell's overflow chain is freed (`BTREE_CLEAR_CELL`), and the new cell either takes the
    ///   place of the old one (same cell size, no old overflow, and — in auto-vacuum mode — no
    ///   new overflow) or the old cell is dropped and the new one inserted; a page that then
    ///   has an overflow cell is balanced.
    ///
    /// With `cur == None` the caller has no page path: `Ok(false)` is returned, with nothing
    /// modified, when the replacement could need `balance()`.
    #[allow(clippy::too_many_arguments)]
    fn replace_cell(
        &mut self,
        cur: Option<&mut BalCursor>,
        _root_pgno: Pgno,
        pgno: Pgno,
        k: &PgKind,
        idx: usize,
        rowid: i64,
        payload: &[u8],
        overwrite: bool,
    ) -> Result<bool> {
        let usable = self.pager.usable_size() as usize;
        let mask_page = self.pager.page_size() as usize - 1;
        let hdr = hdr_of(pgno);
        let ptr0 = hdr + 8 + k.child_ptr;
        let auto_vac = self.is_auto_vacuum();
        let total_new = payload.len() + self.pay_zero;
        let n_payload_new = u32::try_from(total_new)
            .map_err(|_| SqliteError::new(ErrorCode::TooBig, "row payload exceeds 4GiB"))?;
        let (mut n_cell, off, info, child, same_size) = {
            let d = self.pager.read_page(pgno)?;
            if d.len() < usable || hdr + 8 > usable {
                return Err(corrupt("b-tree page buffer too small"));
            }
            let n_cell = get2(d, hdr + 3);
            // "if( idx>=pPage->nCell ) return SQLITE_CORRUPT_PAGE(pPage)" (btree.c:9693)
            if idx >= n_cell {
                return Err(corrupt("cell index out of range in insert"));
            }
            // findCell(): "(P)->aData + ((P)->maskPage & get2byteAligned(&(P)->aCellIdx[2*(I)]))";
            // C never range-checks the pointer here (only PRAGMA cell_size_check does, in
            // btreeInitPage), a pointer past the page wraps into it.
            let off = get2(d, ptr0 + 2 * idx) & mask_page;
            let info = parse_cell(k, usable as u32, d, off)?;
            if overwrite && info.n_payload == n_payload_new {
                (n_cell, off, info, [0u8; 4], true)
            } else {
                let child = [at(d, off), at(d, off + 1), at(d, off + 2), at(d, off + 3)];
                // Size of the cell `fillInCell` is going to build.
                let n_local_new = local_len(k, usable as u32, n_payload_new) as usize;
                let n_head = k.child_ptr
                    + varint_len(u64::from(n_payload_new))
                    + if k.int_key {
                        varint_len(rowid as u64)
                    } else {
                        0
                    };
                let sz_new = if n_local_new == total_new {
                    (n_head + n_local_new).max(4)
                } else {
                    n_head + n_local_new + 4
                };
                let in_place = info.n_size == sz_new
                    && info.n_local == info.n_payload
                    && (!auto_vac || (sz_new as u32) < k.min_local);
                if !in_place && cur.is_none() {
                    // Would `dropCell` + `insertCell` leave an overflow cell? After the drop
                    // the page has `nFree + old size + 2` free bytes (an emptied page is reset).
                    let fits = if n_cell == 1 {
                        sz_new + 2 <= usable - ptr0
                    } else {
                        let gap = ptr0 + 2 * n_cell;
                        let top = match get2(d, hdr + 5) {
                            0 => 65_536,
                            t => t,
                        };
                        if top >= gap && sz_new <= top - gap + info.n_size {
                            true
                        } else {
                            let n_free = compute_free_space(d, hdr, k.child_ptr, n_cell, usable)?;
                            sz_new as i32 <= n_free + info.n_size as i32
                        }
                    };
                    if !fits {
                        return Ok(false);
                    }
                }
                (n_cell, off, info, child, false)
            }
        };
        if same_size {
            if self.dtrace_persistent() {
                sqliters_types::dtrace!(
                    "TR|ins|cell|root={} pg={} idx={} o=overwrite n={}",
                    root_pgno,
                    pgno,
                    idx,
                    info.n_payload
                );
            }
            self.overwrite_cell(pgno, ptr0, off, &info, payload)?;
            return Ok(true);
        }

        let cell = self.fill_in_cell(k, child, rowid, payload)?;
        let sz_new = cell.size;
        self.pager.write_page(pgno)?;
        // BTREE_CLEAR_CELL
        if info.n_local != info.n_payload {
            if off + info.n_size > usable {
                return Err(corrupt("cell extends past end of page"));
            }
            let first = get4(self.pager.read_page(pgno)?, off + info.n_size - 4);
            let n_ovfl = (info.n_payload - info.n_local).div_ceil(usable as u32 - 4);
            self.free_overflow_chain_n(first, n_ovfl)?;
        }
        if info.n_size == sz_new
            && info.n_local == info.n_payload
            && (!auto_vac || (sz_new as u32) < k.min_local)
        {
            // "Overwrite the old cell with the new if they are the same size."
            if off < hdr + 10 || off + sz_new > self.pager.page_size() as usize {
                return Err(corrupt("cell to replace lies outside its page"));
            }
            if self.dtrace_persistent() {
                sqliters_types::dtrace!(
                    "TR|ins|cell|root={} pg={} idx={} o=replace-same sz={}",
                    root_pgno,
                    pgno,
                    idx,
                    sz_new
                );
            }
            let d = self.pager.write_page(pgno)?;
            cell.write(&mut d[off..off + sz_new]);
            return Ok(true);
        }
        if self.dtrace_persistent() {
            sqliters_types::dtrace!(
                "TR|ins|cell|root={} pg={} idx={} o=replace-drop sz={} old={}",
                root_pgno,
                pgno,
                idx,
                sz_new,
                info.n_size
            );
        }
        let n_free_after_drop;
        {
            let secure = self.zero_freed_cells();
            // sqlite3BtreeInsert: "if( pPage->nFree<0 ) btreeComputeFreeSpace(pPage)" before
            // the page changes; dropCell then keeps pPage->nFree up to date.
            let mut nf = self.page_n_free_or_compute(pgno, k.child_ptr, n_cell, usable)?;
            let d = self.pager.write_page(pgno)?;
            drop_cell(
                d,
                hdr,
                k.child_ptr,
                usable,
                &mut n_cell,
                &mut nf,
                idx,
                info.n_size,
                secure,
            )?;
            self.pager.set_page_n_free(pgno, nf);
            n_free_after_drop = nf;
        }
        if self.page_insert_cell(pgno, k, n_cell, idx, &cell, Some(n_free_after_drop))? {
            return Ok(true);
        }
        let Some(cur) = cur else {
            return Err(corrupt("replaced cell does not fit its page"));
        };
        let mut ovfl = OvflCells::default();
        ovfl.push_with(idx, cell.size, |dst| cell.write(dst))?;
        cur.set_ovfl(cur.i_page, ovfl);
        self.balance(cur)?;
        Ok(true)
    }

    /// `moveToChild` of a balance path whose pages the cursor `cur.vc` holds.
    #[inline]
    pub(crate) fn bc_descend(&mut self, cur: &mut BalCursor, idx: usize, child: Pgno) -> Result<()> {
        cur.descend(idx, child)?;
        if cur.vc != usize::MAX {
            self.vc_move_to_child_at(cur.vc, child, idx)?;
        }
        Ok(())
    }

    /// The destination half of `sqlite3BtreeTransferRow` (btree.c:9814-9899), start. `is_table`:
    /// `pDest->pKeyInfo==0`, `key`: `iKey`. Returns `None` when the whole payload stays on
    /// the page (`nIn==nRem && nIn<pDest->pPage->maxLocal`): the caller then only copies the
    /// payload and the insert builds the cell.
    pub fn bc_transfer_dest_begin(
        &mut self,
        is_table: bool,
        key: i64,
        n_payload: u32,
        n_local_src: u32,
    ) -> Result<Option<TransferDest>> {
        let usable = self.pager.usable_size();
        let k = PgKind::decode(if is_table { 0x0d } else { 0x0a }, usable)?;
        if n_local_src == n_payload && n_payload < k.max_local {
            return Ok(None);
        }
        let mut head = [0u8; 24];
        let mut n = put_varint(&mut head, u64::from(n_payload));
        if is_table {
            n += put_varint(&mut head[n..], key as u64);
        }
        let n_out = local_len(&k, usable, n_payload);
        Ok(Some(TransferDest {
            head,
            n_head: n,
            n_out: n_out as usize,
            n_rem: n_payload as usize,
            local: Vec::new(),
            ovfl: 0,
            page_out: 0,
            first: true,
            overflow: n_out < n_payload,
        }))
    }

    /// One pass of the outer loop of `sqlite3BtreeTransferRow` on the destination side, after
    /// the source has delivered `chunk` (`td.n_out` bytes): the chunk goes to the local part of
    /// the cell or to the overflow page being filled, and a new overflow page is allocated
    /// when payload remains. Returns whether more payload is to come.
    pub fn bc_transfer_dest_store(&mut self, td: &mut TransferDest, chunk: &[u8]) -> Result<bool> {
        // "nRem -= nOut;"
        td.n_rem -= td.n_out;
        if td.page_out == 0 {
            td.local.extend_from_slice(chunk);
        } else {
            let d = self.pager.write_page(td.page_out)?;
            d[4..4 + chunk.len()].copy_from_slice(chunk);
        }
        if td.n_rem > 0 && td.overflow {
            // "rc = allocateBtreePage(pBt, &pNew, &pgnoNew, 0, 0); put4byte(pPgnoOut, pgnoNew);"
            let pgno_new = self.allocate_btree_page(AllocMode::Near(0))?;
            let linked = (|| -> Result<()> {
                if td.page_out == 0 {
                    td.ovfl = pgno_new;
                } else {
                    self.pager.write_page(td.page_out)?[..4].copy_from_slice(&pgno_new.to_be_bytes());
                }
                // "if( ISAUTOVACUUM(pBt) && pPageOut ) ptrmapPut(pBt, pgnoNew, PTRMAP_OVERFLOW2, pPageOut->pgno, &rc);"
                if self.is_auto_vacuum() && td.page_out != 0 {
                    self.ptrmap_put(pgno_new, PtrmapType::Overflow2, td.page_out)?;
                }
                Ok(())
            })();
            // "releasePage(pPageOut); pPageOut = pNew;"
            if td.page_out != 0 {
                self.unpin(td.page_out);
            }
            td.page_out = pgno_new;
            linked?;
            // "put4byte(pPgnoOut, 0); nOut = MIN(pBt->usableSize - 4, nRem);"
            self.pager.write_page(pgno_new)?[..4].fill(0);
            td.n_out = (self.pager.usable_size() as usize - 4).min(td.n_rem);
        }
        td.first = false;
        Ok(td.n_rem > 0)
    }

    /// The end of `sqlite3BtreeTransferRow` on the destination side: "releasePage(pPageOut)",
    /// and with `ok` the cell is left for the `BTREE_PREFORMAT` insert that follows.
    pub fn bc_transfer_dest_finish(&mut self, td: TransferDest, ok: bool) {
        if td.page_out != 0 {
            self.unpin(td.page_out);
        }
        self.transfer_cell = if ok && td.overflow {
            Some(TransferCell {
                head: td.head,
                n_head: td.n_head,
                size: td.n_head + td.local.len() + 4,
                local: td.local,
                ovfl: td.ovfl,
            })
        } else {
            None
        };
    }

}
