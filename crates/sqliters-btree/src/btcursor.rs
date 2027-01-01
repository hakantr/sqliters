//! `BtCursor`: the cursor of `btree.c`, for the port of C's virtual machine (`sqliters-vdbe`,
//! module `vdbe`).
//!
//! One traversal finds the data and holds the page references C holds: the cursor keeps the
//! page stack `apPage[0..=iPage]` with one pager reference per page (`getAndInitPage` /
//! `releasePage`), `aiIdx[]`, `ix`, `eState`, `curFlags`, the parsed cell (`info`), the saved
//! key of `CURSOR_REQUIRESEEK` and the overflow page list cache (`aOverflow`). The functions
//! are ports of the functions of the same name in `btree.c` (3.54.1), in C's order of
//! operations; they are methods of [`Btree`] that take the cursor as an argument because the
//! cursor is owned by the machine (`VdbeCursor.uc.pCursor`).
//!
//! Scope: the reading half (`sqlite3BtreeCursor`, `First`, `Last`, `Next`, `Previous`,
//! `TableMoveto`, `IndexMoveto`, `Payload`, `PayloadFetch`, `PayloadSize`, `IntegerKey`,
//! `Count`, `CursorHasMoved`, `CursorRestore`, `Eof`, `IsEmpty`, `saveCursorPosition`).
//! Writes still go through the functions of `insert.rs` / `lib.rs`; the machine saves the
//! positions of its cursors around them (`saveAllCursors`).

use sqliters_pager::PageSource;
use sqliters_types::{Pgno, Result, SqliteError};

use crate::BtShared;

/// The source side of `sqlite3BtreeTransferRow`: where the next payload byte comes from
/// (`aIn`/`nIn`/`ovflIn`/`pPageIn`).
pub struct TransferSrc {
    /// `pSrc->info.nPayload`.
    pub n_payload: u32,
    /// `pSrc->info.nLocal`.
    pub n_local: u32,
    page: Pgno,
    source: PageSource,
    off: usize,
    n_in: usize,
    ovfl_in: Pgno,
    held: Option<(Pgno, PageSource)>,
}

/// `BTCURSOR_MAX_DEPTH`
pub const BTCURSOR_MAX_DEPTH: usize = 20;

/// `CURSOR_VALID` …: `BtCursor.eState`.
pub const CURSOR_VALID: u8 = 0;
pub const CURSOR_INVALID: u8 = 1;
pub const CURSOR_SKIPNEXT: u8 = 2;
pub const CURSOR_REQUIRESEEK: u8 = 3;
pub const CURSOR_FAULT: u8 = 4;

/// `BTCF_*`: `BtCursor.curFlags`.
pub const BTCF_WRITE_FLAG: u8 = 0x01;
pub const BTCF_VALID_NKEY: u8 = 0x02;
pub const BTCF_VALID_OVFL: u8 = 0x04;
pub const BTCF_AT_LAST: u8 = 0x08;
pub const BTCF_INCRBLOB: u8 = 0x10;
pub const BTCF_MULTIPLE: u8 = 0x20;
pub const BTCF_PINNED: u8 = 0x40;

/// `BTREE_SEEK_EQ`, `BTREE_BULKLOAD`: `sqlite3BtreeCursorHintFlags`.
pub const BTREE_SEEK_EQ: u8 = 0x02;
pub const BTREE_BULKLOAD: u8 = 0x01;

/// The fields of `MemPage` a cursor reads (`decodeFlags`, `btreeInitPage`).
#[derive(Clone, Copy, Debug, Default)]
struct PageMeta {
    pgno: Pgno,
    source: PageSource,
    /// `hdrOffset`: 100 for page 1, 0 otherwise
    hdr: u16,
    leaf: bool,
    int_key: bool,
    /// `childPtrSize`: 0 on a leaf, 4 otherwise
    child_ptr_size: u8,
    n_cell: u16,
    /// `cellOffset`: offset of the cell pointer array
    cell_offset: u16,
    max_local: u16,
    min_local: u16,
    max1byte_payload: u8,
}

/// `struct CellInfo`.
#[derive(Clone, Copy, Debug, Default)]
struct CellInfo {
    /// `nKey`: the key for INTKEY tables, the payload size otherwise
    n_key: i64,
    /// Offset of `pPayload` in the page
    payload: u32,
    n_payload: u32,
    n_local: u16,
    /// `nSize`: size of the cell content on the main b-tree page; 0 = "not parsed"
    n_size: u16,
}

/// The comparison `sqlite3BtreeIndexMoveto` runs against the cells it probes
/// (`xRecordCompare(nCell, pCell, pIdxKey)` with the `errCode` of the `UnpackedRecord`).
pub trait IdxKeyCompare {
    /// `xRecordCompare(nKey1, pKey1, pIdxKey)`: <0, 0, >0 as the cell key is less than, equal
    /// to or greater than the search key.
    fn compare(&mut self, cell_key: &[u8]) -> i32;
    /// [`compare`](Self::compare) for a cell key of `n_key` bytes that starts `page_tail`, the
    /// rest of the b-tree page from the start of the key. C reads past the end of a corrupt
    /// record into the page that follows it, so the result can depend on those bytes.
    fn compare_on_page(&mut self, page_tail: &[u8], n_key: usize) -> i32 {
        self.compare(&page_tail[..n_key])
    }
    /// `sqlite3VdbeRecordCompare` (the general comparator, used for keys read from overflow
    /// pages).
    fn compare_general(&mut self, cell_key: &[u8]) -> i32 {
        self.compare(cell_key)
    }
    /// An application comparator may stop this private index search immediately.
    fn check_callback_error(&self) -> Result<()> {
        Ok(())
    }
    /// `pIdxKey->errCode != 0`
    fn has_error(&self) -> bool;
    /// `pIdxKey->errCode = 0`
    fn clear_error(&mut self);
}

/// How a probe of `sqlite3BtreeIndexMoveto` compares the cell key with the search key.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum IndexProbeKind {
    /// `xRecordCompare(nCell, pCell, pIdxKey)` on a record lying on the page: the compare
    /// may read the page bytes that follow the `n_key` of the record.
    OnPage(usize),
    /// `sqlite3VdbeRecordCompare` of a record that was read from overflow pages
    #[default]
    General,
}

/// A probe of `sqlite3BtreeIndexMoveto` the caller compares (see [`IndexSeek::lent`]).
#[derive(Clone, Debug, Default)]
pub struct IndexProbe {
    pub kind: IndexProbeKind,
    /// The cell key; for `OnPage` the rest of the page from the start of the key.
    pub bytes: Vec<u8>,
}

/// Where `sqlite3BtreeIndexMoveto` is, between two comparisons.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum SeekPhase {
    /// the beginning: the "skip a lot of work" check at the last cell
    #[default]
    Start,
    /// the comparison with the last cell of the leaf is being made by the caller
    AwaitLast,
    /// `c` is the result of that comparison (or 99): decide, then try the first cell of the leaf
    AfterLast,
    /// the comparison with the first cell of the leaf is being made by the caller
    AwaitFirst,
    /// `c` is the result of that comparison (or 99)
    AfterFirst,
    /// `moveToRoot`
    Root,
    /// a new page of the descent
    PageTop,
    /// the next probe of the binary search of the page
    Probe,
    /// the comparison of the probe is being made by the caller
    AwaitCell,
    /// the leaf or interior page is searched through
    PageEnd,
}

/// The state of one `sqlite3BtreeIndexMoveto`: the search of an index b-tree as a state
/// machine, so that it can stop at each comparison, let the caller make the comparison, and
/// go on from where it stopped ([`Btree::bc_index_seek`]). That is how a collating function
/// that runs SQL gets the connection (which the b-tree being searched is part of) lent to it:
/// no borrow of the b-tree is held while the comparison runs. The decisions, and their order,
/// are those of `sqlite3BtreeIndexMoveto` (btree.c).
#[derive(Debug, Default)]
pub struct IndexSeek {
    /// the caller makes the comparisons (an application collation is involved)
    lent: bool,
    phase: SeekPhase,
    m: PageMeta,
    lwr: i32,
    upr: i32,
    idx: i32,
    c: i32,
    bypass: bool,
    answer: Option<i32>,
    /// the probe of the comparison the caller makes (its buffer is reused by the next probe)
    probe: IndexProbe,
}

/// Where an [`IndexSeek`] stands.
#[derive(Debug)]
pub enum IndexSeekStep {
    /// `sqlite3BtreeIndexMoveto`'s `*pRes`
    Done(i32),
    /// Compare [`IndexSeek::probe`], give the result to [`IndexSeek::answer`] and step again.
    Compare,
}

impl IndexSeek {
    /// A search that makes its comparisons itself (`key` compares).
    pub fn new() -> Self {
        Self::default()
    }

    /// A search that stops at every comparison and returns [`IndexSeekStep::Compare`].
    pub fn lent() -> Self {
        IndexSeek { lent: true, ..Self::default() }
    }

    /// The result of comparing the probe [`IndexSeekStep::Compare`] returned
    /// (`xRecordCompare`).
    pub fn answer(&mut self, result: i32) {
        self.answer = Some(result);
    }

    /// The comparison the last [`IndexSeekStep::Compare`] asked for.
    pub fn probe(&self) -> &IndexProbe {
        &self.probe
    }
}

/// A comparison the search makes: its result, or a stop for the caller to make it
/// ([`IndexSeek::probe`]).
enum Cmp {
    Value(i32),
    Suspend,
}

/// `struct BtCursor`.
#[derive(Clone, Debug)]
pub struct BtCursor {
    /// `eState`
    pub e_state: u8,
    /// `curFlags`
    pub cur_flags: u8,
    /// `hints`
    pub hints: u8,
    /// `skipNext`
    pub skip_next: i32,
    /// `pgnoRoot`
    pub pgno_root: Pgno,
    /// `curIntKey`
    pub cur_int_key: bool,
    /// `pKeyInfo != 0`: the cursor was opened on an index b-tree
    pub has_key_info: bool,
    /// `iPage`: index of the current page in `ap`, -1 when the cursor holds no page
    i_page: i8,
    /// `ix`
    ix: u16,
    /// `aiIdx[]`
    ai_idx: [u16; BTCURSOR_MAX_DEPTH],
    /// `apPage[]` and `pPage` (`ap[i_page]`): one pager reference each
    ap: [PageMeta; BTCURSOR_MAX_DEPTH],
    info: CellInfo,
    /// `nKey`: saved integer key / size of `p_key`
    n_key: i64,
    /// `pKey`: saved key of an index cursor
    p_key: Option<Vec<u8>>,
    /// `aOverflow[]`
    a_overflow: Vec<Pgno>,
    /// Page-cache epoch at which the references were taken.
    epoch: u32,
}

#[inline]
fn get2(d: &[u8], off: usize) -> usize {
    (usize::from(d[off]) << 8) | usize::from(d[off + 1])
}
#[inline]
fn get4(d: &[u8], off: usize) -> u32 {
    u32::from_be_bytes([d[off], d[off + 1], d[off + 2], d[off + 3]])
}

#[cold]
fn corrupt() -> SqliteError {
    crate::corrupt_bkpt("database disk image is malformed")
}

/// The error of a cursor in `CURSOR_FAULT` (`pCur->skipNext` holds the error code): after a
/// ROLLBACK that changed the schema it is `SQLITE_ABORT_ROLLBACK`.
#[cold]
fn fault(code: i32) -> SqliteError {
    let msg = if code == 516 {
        "abort due to ROLLBACK"
    } else {
        sqliters_types::ErrorCode::from_raw_primary(code).as_str()
    };
    SqliteError::with_extended(code, msg)
}

/// A slot of the cursor list of a b-tree (`BtShared.pCursor`) for a cursor of a suspended
/// statement. `cur` is `Option<Box<BtCursor>>` so `bc_with_parked` / `bc_save_parked` /
/// `bc_trip_parked` can temporarily take it out without allocating a dummy `Box<BtCursor>`.
#[derive(Debug)]
pub(crate) struct BcSlot {
    cur: Option<Box<BtCursor>>,
    in_use: bool,
    generation: u32,
}

/// Handle of a cursor parked in the cursor list of its b-tree ([`Btree::bc_park`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BcParked {
    slot: u32,
    generation: u32,
}

/// `getVarint32` at `off`: `(value, bytes)`. The bytes past the end of the page read as zero:
/// C's `btreeParseCellPtr` has no end check and reads what follows the page buffer, which the
/// pager keeps free of data of the process (pcacheleak.test 2.0: the third cell of that file
/// reads rowid 0).
#[inline]
fn varint32(d: &[u8], off: usize) -> Option<(u32, usize)> {
    let b0 = d.get(off).copied().unwrap_or(0);
    if b0 < 0x80 {
        return Some((u32::from(b0), 1));
    }
    let (v, n) = varint64(d, off)?;
    Some((if v > u64::from(u32::MAX) { u32::MAX } else { v as u32 }, n))
}

/// `sqlite3GetVarint` at `off` (see [`varint32`] for the bytes past the page).
#[inline(always)]
fn varint64(d: &[u8], off: usize) -> Option<(u64, usize)> {
    let b0 = d.get(off).copied().unwrap_or(0);
    if b0 < 0x80 {
        return Some((u64::from(b0), 1));
    }
    let b1 = d.get(off + 1).copied().unwrap_or(0);
    if b1 < 0x80 {
        return Some((((u64::from(b0 & 0x7f)) << 7) | u64::from(b1), 2));
    }
    let b2 = d.get(off + 2).copied().unwrap_or(0);
    if b2 < 0x80 {
        return Some((
            ((u64::from(b0 & 0x7f)) << 14) | ((u64::from(b1 & 0x7f)) << 7) | u64::from(b2),
            3,
        ));
    }
    varint64_slow(d, off)
}

#[cold]
fn varint64_slow(d: &[u8], off: usize) -> Option<(u64, usize)> {
    let mut v: u64 = 0;
    for i in 0..9 {
        let b = d.get(off + i).copied().unwrap_or(0);
        if i == 8 {
            return Some(((v << 8) | u64::from(b), 9));
        }
        v = (v << 7) | u64::from(b & 0x7f);
        if b & 0x80 == 0 {
            return Some((v, i + 1));
        }
    }
    None
}

impl BtCursor {
    /// A cursor that is not open on any b-tree (`sqlite3BtreeCursorZero`).
    pub fn detached() -> BtCursor {
        BtCursor {
            e_state: CURSOR_INVALID,
            cur_flags: 0,
            hints: 0,
            skip_next: 0,
            pgno_root: 0,
            cur_int_key: true,
            has_key_info: false,
            i_page: -1,
            ix: 0,
            ai_idx: [0; BTCURSOR_MAX_DEPTH],
            ap: [PageMeta::default(); BTCURSOR_MAX_DEPTH],
            info: CellInfo::default(),
            n_key: 0,
            p_key: None,
            a_overflow: Vec::new(),
            epoch: 0,
        }
    }

    /// `sqlite3BtreeCursorIsValidNN`
    #[inline]
    pub fn is_valid(&self) -> bool {
        self.e_state == CURSOR_VALID
    }

    /// `sqlite3BtreeCursorHasMoved`: "CURSOR_VALID != eState".
    #[inline]
    pub fn has_moved(&self) -> bool {
        self.e_state != CURSOR_VALID
    }

    /// `sqlite3BtreeEof`
    #[inline]
    pub fn eof(&self) -> bool {
        self.e_state != CURSOR_VALID
    }

    /// `sqlite3BtreeCursorHintFlags`
    #[inline]
    pub fn hint_flags(&mut self, x: u8) {
        self.hints = x;
    }

    /// `sqlite3BtreeCursorHasHint`
    #[inline]
    pub fn has_hint(&self, mask: u8) -> bool {
        self.hints & mask != 0
    }

    /// `sqlite3BtreeClearCursor`
    #[inline]
    pub fn clear_cursor(&mut self) {
        self.p_key = None;
        self.e_state = CURSOR_INVALID;
    }

    /// Page number of the page the cursor is on (0: none) — for traces.
    #[inline]
    pub fn page_no(&self) -> Pgno {
        if self.i_page < 0 { 0 } else { self.ap[self.i_page as usize].pgno }
    }

    /// Fault code when `e_state == CURSOR_FAULT` (`pCur->skipNext` in `btree.c`).
    #[inline]
    pub fn fault_code(&self) -> Option<i32> {
        (self.e_state == CURSOR_FAULT).then_some(self.skip_next)
    }

    /// `ix` — for traces.
    #[inline]
    pub fn cell_index(&self) -> u16 {
        self.ix
    }

    #[inline]
    fn pg(&self) -> &PageMeta {
        &self.ap[self.i_page as usize]
    }
}

impl BtShared {
    /// `sqlite3BtreeCursor(p, iTable, wrFlag, pKeyInfo, pCur)`: no page is fetched.
    pub fn bc_cursor(&mut self, i_table: Pgno, wr_flag: bool, has_key_info: bool) -> Result<BtCursor> {
        // btreeCursor: "if( iTable<=1 ){ if( iTable<1 ){ return SQLITE_CORRUPT_BKPT; } else if(
        // btreePagecount(pBt)==0 ){ iTable = 0; } }": a root page below 1 is a corrupt schema;
        // the schema table of an empty database file has no root page.
        if i_table < 1 {
            return Err(crate::corrupt_bkpt("database disk image is malformed"));
        }
        let i_table = if i_table <= 1 && self.pager.page_count() == 0 { 0 } else { i_table };
        // `btreeCursor` (`btree.c:5255`): "if( wrFlag && pBt->pTmpSpace==0 ) rc = allocateTempSpace(pBt);"
        if wr_flag {
            self.allocate_temp_space()?;
        }
        Ok(BtCursor {
            e_state: CURSOR_INVALID,
            cur_flags: if wr_flag { BTCF_WRITE_FLAG } else { 0 },
            hints: 0,
            skip_next: 0,
            pgno_root: i_table,
            cur_int_key: !has_key_info,
            has_key_info,
            i_page: -1,
            ix: 0,
            ai_idx: [0; BTCURSOR_MAX_DEPTH],
            ap: [PageMeta::default(); BTCURSOR_MAX_DEPTH],
            info: CellInfo::default(),
            n_key: 0,
            p_key: None,
            a_overflow: Vec::new(),
            epoch: self.pager.pcache_epoch(),
        })
    }

    /// A statement is suspended (`sqlite3_step` returned a row): its cursor joins the cursor
    /// list of the b-tree (`BtShared.pCursor`), where a write through another cursor saves its
    /// position (`saveAllCursors`) and a rollback trips it (`sqlite3BtreeTripAllCursors`).
    /// `cur` is left holding a spare cursor; [`Self::bc_unpark`] swaps the real one back.
    pub fn bc_park(&mut self, cur: &mut Box<BtCursor>) -> BcParked {
        let slot = match self.bcs.iter().position(|s| !s.in_use) {
            Some(i) => i,
            None => {
                self.bcs.push(BcSlot { cur: None, in_use: false, generation: 0 });
                self.bcs.len() - 1
            }
        };
        let s = &mut self.bcs[slot];
        if let Some(existing) = s.cur.as_mut() {
            std::mem::swap(existing, cur);
        } else {
            let detached = Box::new(BtCursor::detached());
            let parked = std::mem::replace(cur, detached);
            s.cur = Some(parked);
        }
        s.in_use = true;
        s.generation = s.generation.wrapping_add(1);
        BcParked { slot: slot as u32, generation: s.generation }
    }

    /// The statement runs again: its cursor leaves the list. `false`: the cursor is gone (the
    /// b-tree was replaced); `cur` is then a cursor in `CURSOR_FAULT` with `SQLITE_ABORT`.
    pub fn bc_unpark(&mut self, id: BcParked, cur: &mut Box<BtCursor>) -> bool {
        match self.bcs.get_mut(id.slot as usize) {
            Some(s) if s.in_use && s.generation == id.generation => {
                if let Some(existing) = s.cur.as_mut() {
                    std::mem::swap(existing, cur);
                }
                s.in_use = false;
                true
            }
            _ => {
                **cur = BtCursor::detached();
                cur.e_state = CURSOR_FAULT;
                cur.skip_next = 4;
                false
            }
        }
    }

    /// `saveAllCursors(pBt, iRoot, 0)` for the cursors of suspended statements: called by the
    /// write paths of this layer before a b-tree is modified.
    pub(crate) fn bc_save_parked(&mut self, root: Option<Pgno>) -> Result<()> {
        for i in 0..self.bcs.len() {
            if !self.bcs[i].in_use
                || root.is_some_and(|r| self.bcs[i].cur.as_ref().is_none_or(|c| r != c.pgno_root))
            {
                continue;
            }
            let Some(mut c) = self.bcs[i].cur.take() else { continue };
            let r = self.bc_save_for_write(&mut c);
            self.bcs[i].cur = Some(c);
            r?;
        }
        Ok(())
    }

    /// `sqlite3BtreeTripAllCursors(pBtree, errCode, writeOnly)` (`btree.c:4510-4536`) for parked
    /// cursors (both suspended read cursors and cursors parked across nested SQL calls such as
    /// `tryeval()`): when `write_only` is set and the cursor is read-only (`BTCF_WRITE_FLAG == 0`),
    /// save its position; otherwise fault it with `CURSOR_FAULT` and `err_code`. Either way
    /// release its page references (`btreeReleaseAllCursorPages`).
    pub(crate) fn bc_trip_parked(&mut self, err_code: i32, write_only: bool) {
        for i in 0..self.bcs.len() {
            if !self.bcs[i].in_use {
                continue;
            }
            let Some(mut c) = self.bcs[i].cur.take() else { continue };
            let mut fault_code = err_code;
            let mut faulted = !write_only || (c.cur_flags & BTCF_WRITE_FLAG) != 0;
            if !faulted
                && (c.e_state == CURSOR_VALID || c.e_state == CURSOR_SKIPNEXT)
                && let Err(save_err) = self.bc_save_cursor_position(&mut c)
            {
                fault_code = save_err.extended_code;
                faulted = true;
            }
            if faulted {
                c.clear_cursor();
                c.e_state = CURSOR_FAULT;
                c.skip_next = fault_code;
            }
            self.bc_release_all_cursor_pages(&mut c);
            self.bcs[i].cur = Some(c);
        }
    }

    /// Number of cursors of suspended statements on this b-tree.
    pub fn bc_parked_count(&self) -> usize {
        self.bcs.iter().filter(|s| s.in_use).count()
    }

    /// Remaps `pgno_root` on any parked cursor matching `old_root` (used by `auto_vacuum`
    /// root-page relocation).
    pub(crate) fn bc_remap_parked_roots(&mut self, old_root: Pgno, new_root: Pgno) {
        for slot in &mut self.bcs {
            if slot.in_use
                && let Some(c) = slot.cur.as_mut()
                && c.pgno_root == old_root
            {
                c.pgno_root = new_root;
            }
        }
    }

    /// The references of the cursor are still the ones the cache knows about.
    #[inline]
    fn bc_live(&mut self, cur: &mut BtCursor) -> bool {
        let e = self.pager.pcache_epoch();
        if cur.epoch != e {
            cur.epoch = e;
            cur.i_page = -1;
            if cur.e_state == CURSOR_VALID || cur.e_state == CURSOR_SKIPNEXT {
                cur.e_state = CURSOR_INVALID;
            }
            cur.cur_flags &= !(BTCF_VALID_NKEY | BTCF_VALID_OVFL | BTCF_AT_LAST);
            cur.info.n_size = 0;
            return false;
        }
        true
    }

    /// `btreeReleaseAllCursorPages`
    fn bc_release_all_cursor_pages(&mut self, cur: &mut BtCursor) {
        if self.bc_live(cur) && cur.i_page >= 0 {
            for i in 0..cur.i_page as usize {
                let page = cur.ap[i];
                self.pager.unpin_page(page.pgno, page.source);
            }
            let page = cur.ap[cur.i_page as usize];
            self.pager.unpin_page(page.pgno, page.source);
        }
        cur.i_page = -1;
    }

    /// `sqlite3BtreeCloseCursor`
    pub fn bc_close_cursor(&mut self, cur: &mut BtCursor) {
        self.bc_release_all_cursor_pages(cur);
        cur.p_key = None;
        cur.a_overflow = Vec::new();
        cur.e_state = CURSOR_INVALID;
    }

    /// `getAndInitPage` + `btreeInitPage` (`decodeFlags`): a reference on `pgno` and its
    /// `MemPage` fields.
    fn bc_get_and_init_page(&mut self, pgno: Pgno, readonly: bool) -> Result<PageMeta> {
        if pgno == 0 || pgno > self.pager.page_count() {
            return Err(corrupt());
        }
        let usable = self.pager.usable_size();
        let page_size = self.pager.page_size();
        let hdr: usize = if pgno == 1 { 100 } else { 0 };
        let was_init = self.bc_page_is_init(pgno);
        let (source, d) = self.pager.pin_btree_page_data(pgno, readonly)?;
        let mut ok = d.len() >= hdr + 12;
        let mut m = PageMeta { pgno, source, hdr: hdr as u16, ..PageMeta::default() };
        if ok {
            let flag = d[hdr];
            m.leaf = flag & 0x08 != 0;
            m.child_ptr_size = if m.leaf { 0 } else { 4 };
            let idx_max_local = (usable - 12) * 64 / 255 - 23;
            let min_local = (usable - 12) * 32 / 255 - 23;
            match flag & !0x08 {
                0x05 => {
                    m.int_key = true;
                    m.max_local = (usable - 35) as u16;
                    m.min_local = min_local as u16;
                }
                0x02 => {
                    m.int_key = false;
                    m.max_local = idx_max_local as u16;
                    m.min_local = min_local as u16;
                }
                _ => ok = false,
            }
            m.max1byte_payload = if idx_max_local > 127 { 127 } else { idx_max_local as u8 };
            m.cell_offset = (hdr + 8 + usize::from(m.child_ptr_size)) as u16;
            let n_cell = get2(d, hdr + 3);
            // MX_CELL(pBt) = (pageSize-8)/6; btreeInitPage runs only for a page whose isInit is 0
            if n_cell > (page_size as usize - 8) / 6 && !was_init {
                ok = false;
            }
            m.n_cell = n_cell as u16;
            if usize::from(m.cell_offset) + 2 * n_cell > d.len() {
                ok = false;
            }
        }
        if !ok {
            self.pager.unpin_page(pgno, source);
            return Err(corrupt());
        }
        self.bc_mark_page_init(pgno);
        Ok(m)
    }

    /// `pPage->isInit` of a page of the cache.
    #[inline(always)]
    fn bc_page_is_init(&self, pgno: Pgno) -> bool {
        self.init_epoch == self.pager.pcache_epoch() && self.init_pages.contains(pgno)
    }

    #[inline(always)]
    fn bc_mark_page_init(&mut self, pgno: Pgno) {
        let e = self.pager.pcache_epoch();
        if self.init_epoch != e {
            self.init_pages.clear();
            self.init_epoch = e;
        }
        self.init_pages.insert(pgno);
    }

    /// `findCell(pPage, iCell)`: offset of cell `i`.
    #[inline]
    fn bc_find_cell(d: &[u8], m: &PageMeta, i: usize) -> usize {
        get2(d, usize::from(m.cell_offset) + 2 * i) & (d.len() - 1)
    }

    /// `btreeParseCell(pPage, iCell, pInfo)`.
    fn bc_parse_cell(&mut self, m: PageMeta, i_cell: usize) -> Result<CellInfo> {
        let usable = self.pager.usable_size();
        let d = self.pager.pinned_page(m.pgno, m.source)?;
        if i_cell >= usize::from(m.n_cell) {
            return Err(corrupt());
        }
        let cell = Self::bc_find_cell(d, &m, i_cell);
        let mut info = CellInfo::default();
        if m.int_key && !m.leaf {
            // btreeParseCellPtrNoPayload
            let (k, n) = varint64(d, cell + 4).ok_or_else(corrupt)?;
            info.n_key = k as i64;
            info.n_payload = 0;
            info.n_local = 0;
            info.payload = 0;
            info.n_size = (4 + n) as u16;
            return Ok(info);
        }
        let mut p = cell + usize::from(m.child_ptr_size);
        let (n_payload, n) = varint32(d, p).ok_or_else(corrupt)?;
        p += n;
        if m.int_key {
            // btreeParseCellPtr
            let (k, n) = varint64(d, p).ok_or_else(corrupt)?;
            p += n;
            info.n_key = k as i64;
        } else {
            // btreeParseCellPtrIndex
            info.n_key = i64::from(n_payload);
        }
        info.n_payload = n_payload;
        info.payload = p as u32;
        if n_payload <= u32::from(m.max_local) {
            let mut sz = n_payload as usize + (p - cell);
            if sz < 4 {
                sz = 4;
            }
            info.n_size = sz as u16;
            info.n_local = n_payload as u16;
        } else {
            // btreeParseCellAdjustSizeForOverflow
            let min_local = u32::from(m.min_local);
            let surplus = min_local + (n_payload - min_local) % (usable - 4);
            info.n_local = if surplus <= u32::from(m.max_local) { surplus as u16 } else { min_local as u16 };
            info.n_size = ((p + usize::from(info.n_local) - cell) + 4) as u16;
        }
        Ok(info)
    }

    /// `getCellInfo`
    #[inline]
    fn bc_get_cell_info(&mut self, cur: &mut BtCursor) -> Result<()> {
        if cur.info.n_size == 0 {
            cur.cur_flags |= BTCF_VALID_NKEY;
            cur.info = self.bc_parse_cell(*cur.pg(), usize::from(cur.ix))?;
        }
        Ok(())
    }

    /// `sqlite3BtreeIntegerKey`
    #[inline]
    pub fn bc_integer_key(&mut self, cur: &mut BtCursor) -> Result<i64> {
        self.bc_get_cell_info(cur)?;
        Ok(cur.info.n_key)
    }

    /// `sqlite3BtreePayloadSize`
    #[inline]
    pub fn bc_payload_size(&mut self, cur: &mut BtCursor) -> Result<u32> {
        self.bc_get_cell_info(cur)?;
        Ok(cur.info.n_payload)
    }

    /// `sqlite3BtreeOffset`
    pub fn bc_offset(&mut self, cur: &mut BtCursor) -> Result<i64> {
        self.bc_get_cell_info(cur)?;
        Ok(i64::from(self.pager.page_size()) * (i64::from(cur.pg().pgno) - 1) + i64::from(cur.info.payload))
    }

    /// `sqlite3BtreeMaxRecordSize`
    pub fn bc_max_record_size(&mut self) -> i64 {
        i64::from(self.pager.page_size()) * i64::from(self.pager.page_count())
    }

    /// `sqlite3BtreePayloadSize` + `sqlite3BtreePayloadFetch` combined into a single
    /// cell-info + pinned-page access for zero-copy `OP_Column` reads.
    #[inline]
    pub fn bc_payload_local(&mut self, cur: &mut BtCursor) -> Result<(u32, &[u8])> {
        self.bc_get_cell_info(cur)?;
        let m = *cur.pg();
        let info = cur.info;
        let d = self.pager.pinned_page(m.pgno, m.source)?;
        let start = info.payload as usize;
        if start > d.len() {
            return Ok((info.n_payload, &[]));
        }
        let amt = usize::from(info.n_local).min(d.len() - start);
        Ok((info.n_payload, &d[start..start + amt]))
    }

    /// `sqlite3BtreePayloadFetch`: the part of the payload that is on the b-tree page.
    /// (`getCellInfo` must have run: call [`Self::bc_payload_size`] first, as C does.)
    #[inline]
    pub fn bc_payload_fetch(&mut self, cur: &BtCursor) -> Result<&[u8]> {
        let m = *cur.pg();
        let info = cur.info;
        let d = self.pager.pinned_page(m.pgno, m.source)?;
        let start = info.payload as usize;
        let mut amt = usize::from(info.n_local);
        if start > d.len() {
            return Ok(&[]);
        }
        if amt > d.len() - start {
            amt = d.len() - start;
        }
        Ok(&d[start..start + amt])
    }

    /// `getOverflowPage(pBt, ovfl, 0, &next)`: the number of the overflow page after `ovfl`.
    pub(crate) fn bc_get_overflow_page(&mut self, ovfl: Pgno) -> Result<Pgno> {
        if self.is_auto_vacuum() {
            let usable = self.pager.usable_size();
            let lock_page = self.pager.lock_byte_page();
            let mut i_guess = ovfl + 1;
            while crate::ptrmap::is_ptrmap_page(i_guess, usable, lock_page) || i_guess == lock_page {
                i_guess += 1;
            }
            if i_guess <= self.pager.page_count() {
                let (e_type, pgno) = self.ptrmap_get(i_guess)?;
                if e_type == crate::ptrmap::PtrmapType::Overflow2 && pgno == ovfl {
                    return Ok(i_guess);
                }
            }
        }
        let source = self.pager.pin_readonly_page(ovfl)?;
        let next = match self.pager.pinned_page(ovfl, source) {
            Ok(d) => get4(d, 0),
            Err(e) => {
                self.pager.unpin_page(ovfl, source);
                return Err(e);
            }
        };
        self.pager.unpin_page(ovfl, source);
        Ok(next)
    }

    /// `accessPayload(pCur, offset, amt, pBuf, 0)`: reads `buf.len()` bytes of the payload of
    /// the entry the cursor is on, starting `offset` bytes in.
    fn bc_access_payload(&mut self, cur: &mut BtCursor, offset: u32, buf: &mut [u8]) -> Result<()> {
        self.bc_access_payload_op(cur, offset, buf, false)
    }

    /// `accessPayload(pCur, offset, amt, pBuf, eOp)`: `write` is `eOp==1` (`buf` is then the
    /// data to store; it is not changed).
    fn bc_access_payload_op(&mut self, cur: &mut BtCursor, mut offset: u32, buf: &mut [u8], write: bool) -> Result<()> {
        let m = *cur.pg();
        if cur.ix >= m.n_cell {
            return Err(corrupt());
        }
        self.bc_get_cell_info(cur)?;
        let usable = self.pager.usable_size();
        let info = cur.info;
        if info.payload > usable - u32::from(info.n_local) {
            return Err(corrupt());
        }
        let n_local = u32::from(info.n_local);
        let mut amt = buf.len() as u32;
        let mut out = 0usize;
        let mut next_page: Pgno = 0;
        {
            let pl = info.payload as usize;
            if write {
                if offset < n_local {
                    // copyPayload eOp==1: "rc = sqlite3PagerWrite(pDbPage)" before the copy
                    let d = self.pager.write_page(m.pgno)?;
                    let mut a = amt;
                    if a + offset > n_local {
                        a = n_local - offset;
                    }
                    let s = pl + offset as usize;
                    if s + a as usize > d.len() {
                        return Err(corrupt());
                    }
                    d[s..s + a as usize].copy_from_slice(&buf[..a as usize]);
                    offset = 0;
                    out += a as usize;
                    amt -= a;
                    if amt > 0 {
                        if pl + n_local as usize + 4 > d.len() {
                            return Err(corrupt());
                        }
                        next_page = get4(d, pl + n_local as usize);
                    }
                } else {
                    // the leaf page is only read (its overflow pointer)
                    offset -= n_local;
                    let d = self.pager.pinned_page(m.pgno, m.source)?;
                    if pl + n_local as usize + 4 > d.len() {
                        return Err(corrupt());
                    }
                    next_page = get4(d, pl + n_local as usize);
                }
            } else {
                let d = self.pager.pinned_page(m.pgno, m.source)?;
                if offset < n_local {
                    let mut a = amt;
                    if a + offset > n_local {
                        a = n_local - offset;
                    }
                    let s = pl + offset as usize;
                    if s + a as usize > d.len() {
                        return Err(corrupt());
                    }
                    buf[..a as usize].copy_from_slice(&d[s..s + a as usize]);
                    offset = 0;
                    out += a as usize;
                    amt -= a;
                } else {
                    offset -= n_local;
                }
                if amt > 0 {
                    if pl + n_local as usize + 4 > d.len() {
                        return Err(corrupt());
                    }
                    next_page = get4(d, pl + n_local as usize);
                }
            }
        }
        if amt > 0 {
            let ovfl_size = usable - 4;
            let mut i_idx: usize = 0;
            if cur.cur_flags & BTCF_VALID_OVFL == 0 {
                let n_ovfl = ((u64::from(info.n_payload) - u64::from(n_local) + u64::from(ovfl_size) - 1)
                    / u64::from(ovfl_size)) as usize;
                cur.a_overflow.clear();
                cur.a_overflow.resize(n_ovfl + 1, 0);
                cur.cur_flags |= BTCF_VALID_OVFL;
            } else if cur.a_overflow.get((offset / ovfl_size) as usize).copied().unwrap_or(0) != 0 {
                i_idx = (offset / ovfl_size) as usize;
                next_page = cur.a_overflow[i_idx];
                offset %= ovfl_size;
            }
            let n_page = self.pager.page_count();
            while next_page != 0 {
                if next_page > n_page {
                    return Err(corrupt());
                }
                if i_idx + 1 >= cur.a_overflow.len() {
                    cur.a_overflow.resize(i_idx + 2, 0);
                }
                cur.a_overflow[i_idx] = next_page;
                if offset >= ovfl_size {
                    // The only reason to read this page is to obtain the page number of the
                    // next page in the overflow chain.
                    if cur.a_overflow[i_idx + 1] != 0 {
                        next_page = cur.a_overflow[i_idx + 1];
                    } else {
                        next_page = self.bc_get_overflow_page(next_page)?;
                    }
                    offset -= ovfl_size;
                } else {
                    let mut a = amt;
                    if a + offset > ovfl_size {
                        a = ovfl_size - offset;
                    }
                    // SQLITE_DIRECT_OVERFLOW_READ: (1) read (2) offset==0 (3,4,5) the pager
                    // allows it (6) at least 4 bytes have already been written to the buffer.
                    let direct = !write && offset == 0 && out >= 4 && self.pager.direct_overflow_read_ok(next_page);
                    if write {
                        // copyPayload eOp==1: sqlite3PagerGet without PAGER_GET_READONLY, then
                        // sqlite3PagerWrite; the link is read before the data is stored
                        let d = self.pager.write_page(next_page)?;
                        let s = offset as usize + 4;
                        if s + a as usize > d.len() {
                            return Err(corrupt());
                        }
                        let link = get4(d, 0);
                        d[s..s + a as usize].copy_from_slice(&buf[out..out + a as usize]);
                        next_page = link;
                    } else if direct {
                        // accessPayload reads a+4 bytes at the page start. Preserve
                        // the preceding four payload bytes used for the link.
                        let start = out - 4;
                        let read_buf = &mut buf[start..out + a as usize];
                        let saved = [read_buf[0], read_buf[1], read_buf[2], read_buf[3]];
                        let result = self.pager.read_direct_overflow_prefix(next_page, read_buf);
                        let link = get4(read_buf, 0);
                        read_buf[..4].copy_from_slice(&saved);
                        result?;
                        next_page = link;
                    } else {
                        let source = self.pager.pin_readonly_page(next_page)?;
                        let res = match self.pager.pinned_page(next_page, source) {
                            Ok(d) => {
                                let s = offset as usize + 4;
                                if s + a as usize > d.len() {
                                    Err(corrupt())
                                } else {
                                    buf[out..out + a as usize].copy_from_slice(&d[s..s + a as usize]);
                                    Ok(get4(d, 0))
                                }
                            }
                            Err(e) => Err(e),
                        };
                        self.pager.unpin_page(next_page, source);
                        next_page = res?;
                    }
                    offset = 0;
                    amt -= a;
                    if amt == 0 {
                        return Ok(());
                    }
                    out += a as usize;
                }
                i_idx += 1;
            }
        }
        if amt > 0 {
            return Err(corrupt());
        }
        Ok(())
    }

    /// `sqlite3BtreePayload(pCur, offset, amt, pBuf)` (`amt` = `buf.len()`).
    #[inline]
    pub fn bc_payload(&mut self, cur: &mut BtCursor, offset: u32, buf: &mut [u8]) -> Result<()> {
        self.bc_access_payload(cur, offset, buf)
    }

    /// The source half of `sqlite3BtreeTransferRow` (btree.c:9814-9899), start: `getCellInfo(pSrc)`
    /// and the checks that the local part (and the overflow pointer) lie on the page. The
    /// driver then alternates [`Self::bc_transfer_src_read`] on this b-tree with the
    /// destination half on the destination's.
    pub fn bc_transfer_src_begin(&mut self, cur: &mut BtCursor) -> Result<TransferSrc> {
        let m = *cur.pg();
        if cur.ix >= m.n_cell {
            return Err(corrupt());
        }
        self.bc_get_cell_info(cur)?;
        let usable = self.pager.usable_size();
        let info = cur.info;
        // "if( aIn+nIn>pSrc->pPage->aDataEnd ) return SQLITE_CORRUPT_PAGE(pSrc->pPage)"
        if info.payload > usable - u32::from(info.n_local) {
            return Err(corrupt());
        }
        let mut ovfl_in = 0;
        if info.n_payload > u32::from(info.n_local) {
            // sqlite3BtreeTransferRow (btree.c:9918; trunk bc35c61):
            // "if( aIn+nIn+4>pSrc->pPage->aDataEnd
            //  || (nRem-nIn)/(pSrc->pBt->usableSize-4)>=btreePagecount(pSrc->pBt) )"
            if info.payload + u32::from(info.n_local) + 4 > usable
                || (info.n_payload - u32::from(info.n_local)) / (usable - 4)
                    >= self.pager.page_count()
            {
                return Err(corrupt());
            }
            let d = self.pager.pinned_page(m.pgno, m.source)?;
            ovfl_in = get4(d, (info.payload + u32::from(info.n_local)) as usize);
        }
        Ok(TransferSrc {
            n_payload: info.n_payload,
            n_local: u32::from(info.n_local),
            page: m.pgno,
            source: m.source,
            off: info.payload as usize,
            n_in: info.n_local as usize,
            ovfl_in,
            held: None,
        })
    }

    /// The inner `do{ .. }while( rc==SQLITE_OK && nOut>0 )` of `sqlite3BtreeTransferRow`:
    /// `out.len()` bytes of the payload, taken from the local part and then from the overflow
    /// pages, each fetched read-only (`PAGER_GET_READONLY`) after the previous one is released.
    pub fn bc_transfer_src_read(&mut self, st: &mut TransferSrc, out: &mut [u8]) -> Result<()> {
        let mut done = 0usize;
        while done < out.len() {
            if st.n_in > 0 {
                let n = (out.len() - done).min(st.n_in);
                let d = self.pager.pinned_page(st.page, st.source)?;
                if st.off + n > d.len() {
                    return Err(corrupt());
                }
                out[done..done + n].copy_from_slice(&d[st.off..st.off + n]);
                st.off += n;
                st.n_in -= n;
                done += n;
            }
            if done < out.len() {
                // sqlite3PagerUnref(pPageIn); pPageIn = 0;
                self.bc_transfer_src_finish(st);
                // rc = sqlite3PagerGet(pSrcPager, ovflIn, &pPageIn, PAGER_GET_READONLY);
                let source = self.pager.pin_readonly_page(st.ovfl_in)?;
                st.held = Some((st.ovfl_in, source));
                let usable = self.pager.usable_size() as usize;
                let d = self.pager.pinned_page(st.ovfl_in, source)?;
                let next = get4(d, 0);
                st.page = st.ovfl_in;
                st.source = source;
                st.ovfl_in = next;
                st.off = 4;
                st.n_in = usable - 4;
            }
        }
        Ok(())
    }

    /// `sqlite3PagerUnref(pPageIn)`: the overflow page the source half holds, if any.
    pub fn bc_transfer_src_finish(&mut self, st: &mut TransferSrc) {
        if let Some((pgno, source)) = st.held.take() {
            self.pager.unpin_page(pgno, source);
        }
    }

    /// `sqlite3BtreePutData(pCsr, offset, amt, z)` (btree.c:11579): overwrites `data.len()`
    /// bytes of the payload of the row the (incrblob) cursor is on.
    pub fn bc_put_data(&mut self, cur: &mut BtCursor, offset: u32, data: &[u8]) -> Result<()> {
        self.bc_restore_cursor_position(cur)?;
        if cur.e_state != CURSOR_VALID {
            return Err(SqliteError::new(sqliters_types::ErrorCode::Abort, "query aborted"));
        }
        // saveAllCursors(pCsr->pBt, pCsr->pgnoRoot, pCsr): the other cursors on the table
        self.save_cursors_for_mutation(Some(cur.pgno_root), None)?;
        if cur.cur_flags & BTCF_WRITE_FLAG == 0 {
            return Err(SqliteError::new(sqliters_types::ErrorCode::ReadOnly, "attempt to write a readonly database"));
        }
        self.invalidate_all_cursor_caches();
        let mut copy = data.to_vec();
        self.bc_access_payload_op(cur, offset, &mut copy, true)
    }

    /// The work `blobSeekToRow` (vdbeblob.c:54-116) has the VDBE do once the cursor is on the
    /// row: OP_Column's header scan for column `col_idx`. Returns `(offset of the value in the
    /// payload, its length)`, or the error of "cannot open value of type %s".
    pub fn bc_blob_column(&mut self, cur: &mut BtCursor, col_idx: usize) -> Result<(usize, usize)> {
        use sqliters_types::{get_varint, serial_type_len};
        let size = self.bc_payload_size(cur)? as usize;
        if size == 0 {
            return Err(crate::corrupt_bkpt("empty record payload"));
        }
        // the header varint, then the rest of the header
        let mut first = [0u8; 9];
        let n_first = size.min(9);
        self.bc_payload(cur, 0, &mut first[..n_first])?;
        let (hdr_u64, mut hdr_pos) = get_varint(&first[..n_first])?;
        let hdr_len = usize::try_from(hdr_u64)
            .map_err(|_| crate::corrupt_bkpt("record header length overflow"))?;
        if hdr_len > size || hdr_len < hdr_pos {
            return Err(crate::corrupt_bkpt(format!(
                "record header length ({hdr_len}) out of bounds (payload len {size})"
            )));
        }
        let mut header = vec![0u8; hdr_len];
        if hdr_len <= n_first {
            header.copy_from_slice(&first[..hdr_len]);
        } else {
            self.bc_payload(cur, 0, &mut header)?;
        }
        let mut body_offset = hdr_len;
        let mut cur_col = 0usize;
        while hdr_pos < hdr_len {
            let (st, n) = get_varint(&header[hdr_pos..hdr_len])?;
            hdr_pos += n;
            let byte_len = serial_type_len(st)?;
            if body_offset.checked_add(byte_len).is_none_or(|end| end > size) {
                return Err(crate::corrupt_bkpt("record column extends past payload"));
            }
            if cur_col == col_idx {
                if st < 12 {
                    let ty_name = match st {
                        0 => "null",
                        7 => "real",
                        _ => "integer",
                    };
                    return Err(SqliteError::new(
                        sqliters_types::ErrorCode::Error,
                        format!("cannot open value of type {ty_name}"),
                    ));
                }
                return Ok((body_offset, byte_len));
            }
            body_offset += byte_len;
            cur_col += 1;
        }
        // Trailing omitted column (e.g. `ALTER TABLE ADD COLUMN` on an older row): serial type 0 (`NULL`).
        Err(SqliteError::new(sqliters_types::ErrorCode::Error, "cannot open value of type null"))
    }

    /// Runs `f` with the cursor parked as `id` (see [`Self::bc_park`]) taken out of the cursor
    /// list in place without heap allocation, and returns it to the same slot: the blob handle's
    /// cursor (vdbeblob.c keeps it open in the handle's statement). `None`: the cursor is gone.
    pub fn bc_with_parked<R>(
        &mut self,
        id: &mut BcParked,
        f: impl FnOnce(&mut BtShared, &mut BtCursor) -> R,
    ) -> Option<R> {
        let slot = id.slot as usize;
        let mut cur = {
            let s = self.bcs.get_mut(slot)?;
            if !s.in_use || s.generation != id.generation {
                return None;
            }
            s.in_use = false;
            s.cur.take()?
        };
        let r = f(self, &mut cur);
        if let Some(s) = self.bcs.get_mut(slot)
            && !s.in_use
            && s.cur.is_none()
        {
            s.cur = Some(cur);
            s.in_use = true;
            s.generation = s.generation.wrapping_add(1);
            id.generation = s.generation;
        } else {
            *id = self.bc_park(&mut cur);
        }
        Some(r)
    }

    /// Closes a cursor parked as `id` without allocating a temporary `Box<BtCursor>`.
    pub fn bc_close_parked(&mut self, id: BcParked) {
        let slot = id.slot as usize;
        let cur = self.bcs.get_mut(slot).and_then(|s| {
            if s.in_use && s.generation == id.generation {
                s.in_use = false;
                s.cur.take()
            } else {
                None
            }
        });
        if let Some(mut cur) = cur {
            self.bc_close_cursor(&mut cur);
            if let Some(s) = self.bcs.get_mut(slot)
                && !s.in_use
                && s.cur.is_none()
            {
                s.cur = Some(cur);
            }
        }
    }

    /// `moveToChild`
    fn bc_move_to_child(&mut self, cur: &mut BtCursor, new_pgno: Pgno) -> Result<()> {
        if cur.i_page as usize >= BTCURSOR_MAX_DEPTH - 1 {
            return Err(corrupt());
        }
        cur.info.n_size = 0;
        cur.cur_flags &= !(BTCF_VALID_NKEY | BTCF_VALID_OVFL);
        cur.ai_idx[cur.i_page as usize] = cur.ix;
        cur.ix = 0;
        let m = self.bc_get_and_init_page(new_pgno, cur.cur_flags & BTCF_WRITE_FLAG == 0)?;
        if m.n_cell < 1 || m.int_key != cur.cur_int_key {
            self.pager.unpin_page(new_pgno, m.source);
            return Err(corrupt());
        }
        cur.i_page += 1;
        cur.ap[cur.i_page as usize] = m;
        Ok(())
    }

    /// `moveToParent`
    fn bc_move_to_parent(&mut self, cur: &mut BtCursor) {
        cur.info.n_size = 0;
        cur.cur_flags &= !(BTCF_VALID_NKEY | BTCF_VALID_OVFL);
        cur.ix = cur.ai_idx[cur.i_page as usize - 1];
        let leaf = cur.ap[cur.i_page as usize];
        cur.i_page -= 1;
        self.pager.unpin_page(leaf.pgno, leaf.source);
    }

    /// `moveToRoot`: `Ok(false)` is `SQLITE_EMPTY`.
    fn bc_move_to_root(&mut self, cur: &mut BtCursor) -> Result<bool> {
        self.bc_live(cur);
        let was_loaded = cur.i_page >= 0;
        let mut skip_init = false;
        if cur.i_page >= 0 {
            if cur.i_page > 0 {
                while cur.i_page > 0 {
                    let page = cur.ap[cur.i_page as usize];
                    self.pager.unpin_page(page.pgno, page.source);
                    cur.i_page -= 1;
                }
                skip_init = true;
            }
        } else if cur.pgno_root == 0 {
            cur.e_state = CURSOR_INVALID;
            return Ok(false);
        } else {
            if cur.e_state >= CURSOR_REQUIRESEEK {
                if cur.e_state == CURSOR_FAULT {
                    return Err(fault(cur.skip_next));
                }
                cur.clear_cursor();
            }
            match self.bc_get_and_init_page(cur.pgno_root, cur.cur_flags & BTCF_WRITE_FLAG == 0) {
                Ok(m) => {
                    cur.ap[0] = m;
                    cur.i_page = 0;
                    cur.cur_int_key = m.int_key;
                }
                Err(e) => {
                    cur.e_state = CURSOR_INVALID;
                    return Err(e);
                }
            }
        }
        let mut root = cur.ap[0];
        if !skip_init && was_loaded {
            // C's `MemPage` of a page the cursor still holds is shared with every other user of
            // the page: when another statement reuses it (the free list, a page of a second
            // b-tree) `btreeInitPage` / `zeroPage` change `intKey`, and this check is what
            // sees it ("page pRoot is linked into a second b-tree table or the freelist").
            let d = self.pager.pinned_page(root.pgno, root.source)?;
            let flag = d[if root.pgno == 1 { 100 } else { 0 }] & !0x08;
            match flag {
                0x05 => root.int_key = true,
                0x02 => root.int_key = false,
                _ => return Err(corrupt()),
            }
        }
        if !skip_init && cur.has_key_info == root.int_key {
            return Err(corrupt());
        }
        cur.ix = 0;
        cur.info.n_size = 0;
        cur.cur_flags &= !(BTCF_AT_LAST | BTCF_VALID_NKEY | BTCF_VALID_OVFL);
        if root.n_cell > 0 {
            cur.e_state = CURSOR_VALID;
            Ok(true)
        } else if !root.leaf {
            if root.pgno != 1 {
                return Err(corrupt());
            }
            let subpage = {
                let d = self.pager.pinned_page(root.pgno, root.source)?;
                get4(d, usize::from(root.hdr) + 8)
            };
            cur.e_state = CURSOR_VALID;
            self.bc_move_to_child(cur, subpage)?;
            Ok(true)
        } else {
            cur.e_state = CURSOR_INVALID;
            Ok(false)
        }
    }

    /// The child pointer of cell `i` (`get4byte(findCell(pPage, i))`), or the right-most
    /// pointer when `i == nCell`.
    #[inline]
    fn bc_child(&mut self, m: PageMeta, i: usize) -> Result<Pgno> {
        let d = self.pager.pinned_page(m.pgno, m.source)?;
        if i >= usize::from(m.n_cell) {
            Ok(get4(d, usize::from(m.hdr) + 8))
        } else {
            let c = Self::bc_find_cell(d, &m, i);
            if c + 4 > d.len() {
                return Err(corrupt());
            }
            Ok(get4(d, c))
        }
    }

    /// `moveToLeftmost`
    fn bc_move_to_leftmost(&mut self, cur: &mut BtCursor) -> Result<()> {
        loop {
            let m = *cur.pg();
            if m.leaf {
                return Ok(());
            }
            let pgno = self.bc_child(m, usize::from(cur.ix))?;
            self.bc_move_to_child(cur, pgno)?;
        }
    }

    /// `moveToRightmost`
    fn bc_move_to_rightmost(&mut self, cur: &mut BtCursor) -> Result<()> {
        loop {
            let m = *cur.pg();
            if m.leaf {
                cur.ix = m.n_cell - 1;
                return Ok(());
            }
            let pgno = self.bc_child(m, usize::from(m.n_cell))?;
            cur.ix = m.n_cell;
            self.bc_move_to_child(cur, pgno)?;
        }
    }

    /// `sqlite3BtreeFirst`: returns `*pRes` (true: the table is empty).
    pub fn bc_first(&mut self, cur: &mut BtCursor) -> Result<bool> {
        if self.bc_move_to_root(cur)? {
            self.bc_move_to_leftmost(cur)?;
            Ok(false)
        } else {
            Ok(true)
        }
    }

    /// `sqlite3BtreeIsEmpty`
    pub fn bc_is_empty(&mut self, cur: &mut BtCursor) -> Result<bool> {
        if cur.e_state == CURSOR_VALID {
            return Ok(false);
        }
        Ok(!self.bc_move_to_root(cur)?)
    }

    /// `sqlite3BtreeLast`: returns `*pRes` (true: the table is empty).
    pub fn bc_last(&mut self, cur: &mut BtCursor) -> Result<bool> {
        if cur.e_state == CURSOR_VALID && cur.cur_flags & BTCF_AT_LAST != 0 && self.bc_live(cur) {
            return Ok(false);
        }
        // btreeLast
        if self.bc_move_to_root(cur)? {
            match self.bc_move_to_rightmost(cur) {
                Ok(()) => {
                    cur.cur_flags |= BTCF_AT_LAST;
                    Ok(false)
                }
                Err(e) => {
                    cur.cur_flags &= !BTCF_AT_LAST;
                    Err(e)
                }
            }
        } else {
            Ok(true)
        }
    }

    /// `sqlite3BtreeTableMoveto(pCur, intKey, biasRight, &res)`.
    pub fn bc_table_moveto(&mut self, cur: &mut BtCursor, int_key: i64, bias_right: bool) -> Result<i32> {
        // If the cursor is already positioned at the point we are trying to move to, then
        // just return without doing any work.
        if cur.e_state == CURSOR_VALID && cur.cur_flags & BTCF_VALID_NKEY != 0 && self.bc_live(cur) {
            if cur.info.n_key == int_key {
                return Ok(0);
            }
            if cur.info.n_key < int_key {
                if cur.cur_flags & BTCF_AT_LAST != 0 {
                    return Ok(-1);
                }
                // If the requested key is one more than the previous key, then try to get
                // there using sqlite3BtreeNext() rather than a full binary search.
                if cur.info.n_key.wrapping_add(1) == int_key {
                    if self.bc_next(cur)? {
                        self.bc_get_cell_info(cur)?;
                        if cur.info.n_key == int_key {
                            return Ok(0);
                        }
                    }
                }
            }
        }
        if !self.bc_move_to_root(cur)? {
            return Ok(-1);
        }
        loop {
            let m = *cur.pg();
            let mut lwr: i32 = 0;
            let mut upr: i32 = i32::from(m.n_cell) - 1;
            let mut idx: i32 = if bias_right { upr } else { upr >> 1 };
            let c: i32;
            let mut found_interior = false;
            {
                let d = self.pager.pinned_page(m.pgno, m.source)?;
                let cell_base = usize::from(m.cell_offset);
                let mask = d.len() - 1;
                if m.leaf {
                    loop {
                        let ptr_off = cell_base + ((idx as usize) << 1);
                        let mut p = get2(d, ptr_off) & mask;
                        // Fast skip of payload length varint (single-byte for payloads < 128 B).
                        let b0 = *d.get(p).ok_or_else(corrupt)?;
                        p += 1;
                        if b0 >= 0x80 {
                            loop {
                                let b = *d.get(p).ok_or_else(corrupt)?;
                                p += 1;
                                if b < 0x80 {
                                    break;
                                }
                                if p >= d.len() {
                                    return Err(corrupt());
                                }
                            }
                        }
                        let (v, _) = varint64(d, p).ok_or_else(corrupt)?;
                        let n_cell_key = v as i64;
                        if n_cell_key < int_key {
                            lwr = idx + 1;
                            if lwr > upr {
                                c = -1;
                                break;
                            }
                        } else if n_cell_key > int_key {
                            upr = idx - 1;
                            if lwr > upr {
                                c = 1;
                                break;
                            }
                        } else {
                            cur.ix = idx as u16;
                            cur.cur_flags |= BTCF_VALID_NKEY;
                            cur.info.n_key = n_cell_key;
                            cur.info.n_size = 0;
                            return Ok(0);
                        }
                        idx = (lwr + upr) >> 1;
                    }
                } else {
                    loop {
                        let ptr_off = cell_base + ((idx as usize) << 1);
                        let p = (get2(d, ptr_off) & mask) + 4;
                        let (v, _) = varint64(d, p).ok_or_else(corrupt)?;
                        let n_cell_key = v as i64;
                        if n_cell_key < int_key {
                            lwr = idx + 1;
                            if lwr > upr {
                                c = -1;
                                break;
                            }
                        } else if n_cell_key > int_key {
                            upr = idx - 1;
                            if lwr > upr {
                                c = 1;
                                break;
                            }
                        } else {
                            cur.ix = idx as u16;
                            lwr = idx;
                            found_interior = true;
                            c = 0;
                            break;
                        }
                        idx = (lwr + upr) >> 1;
                    }
                }
            }
            if !found_interior && m.leaf {
                cur.ix = idx as u16;
                cur.info.n_size = 0;
                return Ok(c);
            }
            // moveto_table_next_layer
            let chld = self.bc_child(m, lwr as usize)?;
            cur.ix = lwr as u16;
            if let Err(e) = self.bc_move_to_child(cur, chld) {
                cur.info.n_size = 0;
                return Err(e);
            }
        }
    }

    /// `xRecordCompare(nKey, tail, pIdxKey)` of a record lying on the page, or, for a search
    /// the caller makes the comparisons of, the probe for it.
    fn bc_probe_on_page(st: &mut IndexSeek, key: &mut dyn IdxKeyCompare, tail: &[u8], n_key: usize) -> Result<Cmp> {
        if st.lent {
            st.probe.kind = IndexProbeKind::OnPage(n_key);
            st.probe.bytes.clear();
            st.probe.bytes.extend_from_slice(tail);
            return Ok(Cmp::Suspend);
        }
        let order = key.compare_on_page(tail, n_key);
        key.check_callback_error()?;
        Ok(Cmp::Value(order))
    }

    /// `indexCellCompare`: 99 when the cell does not lie entirely on the page.
    fn bc_index_cell_compare(&mut self, m: PageMeta, idx: usize, key: &mut dyn IdxKeyCompare, st: &mut IndexSeek) -> Result<Cmp> {
        let d = self.pager.pinned_page(m.pgno, m.source)?;
        let cell = Self::bc_find_cell(d, &m, idx) + usize::from(m.child_ptr_size);
        if cell + 2 > d.len() {
            return Ok(Cmp::Value(99));
        }
        let mut n_cell = usize::from(d[cell]);
        let (start, n_key) = if n_cell <= usize::from(m.max1byte_payload) {
            if cell + n_cell >= d.len() {
                return Ok(Cmp::Value(99));
            }
            (cell + 1, n_cell)
        } else if d[cell + 1] & 0x80 == 0 && {
            n_cell = ((n_cell & 0x7f) << 7) + usize::from(d[cell + 1]);
            n_cell <= usize::from(m.max_local)
        } {
            if cell + n_cell >= d.len() {
                return Ok(Cmp::Value(99));
            }
            (cell + 2, n_cell)
        } else {
            return Ok(Cmp::Value(99));
        };
        Self::bc_probe_on_page(st, key, &d[start..], n_key)
    }

    /// `cursorOnLastPage`
    fn bc_cursor_on_last_page(cur: &BtCursor) -> bool {
        for i in 0..cur.i_page as usize {
            if cur.ai_idx[i] < cur.ap[i].n_cell {
                return false;
            }
        }
        true
    }

    /// `sqlite3BtreeIndexMoveto(pCur, pIdxKey, &res)`. The caller checks the error state of
    /// the key afterwards where C does.
    pub fn bc_index_moveto(&mut self, cur: &mut BtCursor, key: &mut dyn IdxKeyCompare) -> Result<i32> {
        let mut st = IndexSeek::new();
        match self.bc_index_seek(cur, &mut st, key)? {
            IndexSeekStep::Done(c) => Ok(c),
            IndexSeekStep::Compare => Err(corrupt()),
        }
    }

    /// `sqlite3BtreeIndexMoveto(pCur, pIdxKey, &res)` as a state machine: runs from where `st`
    /// stands up to the end of the search or, for a [`IndexSeek::lent`] search, to the next
    /// comparison, which the caller makes (`key` still holds the error state and is what the
    /// caller compares against). The cursor must not be touched between the steps.
    pub fn bc_index_seek(&mut self, cur: &mut BtCursor, st: &mut IndexSeek, key: &mut dyn IdxKeyCompare) -> Result<IndexSeekStep> {
        loop {
            match st.phase {
                SeekPhase::Start => {
                    key.clear_error();
                    st.bypass = false;
                    // Check to see if we can skip a lot of work.
                    if cur.e_state == CURSOR_VALID && self.bc_live(cur) && cur.pg().leaf && Self::bc_cursor_on_last_page(cur) {
                        let m = *cur.pg();
                        st.m = m;
                        st.c = 99;
                        st.phase = SeekPhase::AfterLast;
                        if cur.ix == m.n_cell - 1 {
                            match self.bc_index_cell_compare(m, usize::from(cur.ix), key, st)? {
                                Cmp::Suspend => {
                                    st.phase = SeekPhase::AwaitLast;
                                    return Ok(IndexSeekStep::Compare);
                                }
                                Cmp::Value(c) => st.c = c,
                            }
                        }
                    } else {
                        st.phase = SeekPhase::Root;
                    }
                }
                SeekPhase::AwaitLast => {
                    st.c = st.answer.take().ok_or_else(corrupt)?;
                    key.check_callback_error()?;
                    st.phase = SeekPhase::AfterLast;
                }
                SeekPhase::AfterLast => {
                    // "pCur->ix==pCur->pPage->nCell-1 && (c = indexCellCompare(...))<=0 &&
                    // pIdxKey->errCode==SQLITE_OK"
                    if st.c <= 0 && !key.has_error() {
                        return Ok(IndexSeekStep::Done(st.c));
                    }
                    st.c = 99;
                    st.phase = SeekPhase::AfterFirst;
                    if cur.i_page > 0 {
                        match self.bc_index_cell_compare(st.m, 0, key, st)? {
                            Cmp::Suspend => {
                                st.phase = SeekPhase::AwaitFirst;
                                return Ok(IndexSeekStep::Compare);
                            }
                            Cmp::Value(c) => st.c = c,
                        }
                    }
                }
                SeekPhase::AwaitFirst => {
                    st.c = st.answer.take().ok_or_else(corrupt)?;
                    key.check_callback_error()?;
                    st.phase = SeekPhase::AfterFirst;
                }
                SeekPhase::AfterFirst => {
                    // "if( pCur->iPage>0 && indexCellCompare(pCur, 0, ...)<=0 && errCode==SQLITE_OK )
                    // { pCur->curFlags &= ~(BTCF_ValidOvfl|BTCF_AtLast); goto bypass_moveto_root; }
                    // pIdxKey->errCode = SQLITE_OK;"
                    if cur.i_page > 0 && st.c <= 0 && !key.has_error() {
                        cur.cur_flags &= !(BTCF_VALID_OVFL | BTCF_AT_LAST);
                        st.bypass = true;
                    } else {
                        key.clear_error();
                    }
                    st.phase = SeekPhase::Root;
                }
                SeekPhase::Root => {
                    if !st.bypass && !self.bc_move_to_root(cur)? {
                        return Ok(IndexSeekStep::Done(-1));
                    }
                    st.phase = SeekPhase::PageTop;
                }
                SeekPhase::PageTop => {
                    let m = *cur.pg();
                    st.m = m;
                    st.lwr = 0;
                    st.upr = i32::from(m.n_cell) - 1;
                    st.idx = st.upr >> 1;
                    st.phase = SeekPhase::Probe;
                }
                SeekPhase::Probe => {
                    let m = st.m;
                    let idx = st.idx;
                    // Some: compared on the page; None: the record flows over onto overflow pages.
                    let on_page: Option<Cmp> = {
                        let d = self.pager.pinned_page(m.pgno, m.source)?;
                        let cell = Self::bc_find_cell(d, &m, idx as usize) + usize::from(m.child_ptr_size);
                        if cell + 2 > d.len() {
                            cur.info.n_size = 0;
                            return Err(corrupt());
                        }
                        let mut n_cell = usize::from(d[cell]);
                        if n_cell <= usize::from(m.max1byte_payload) {
                            if cell + n_cell >= d.len() {
                                cur.info.n_size = 0;
                                return Err(corrupt());
                            }
                            Some(Self::bc_probe_on_page(st, key, &d[cell + 1..], n_cell)?)
                        } else if d[cell + 1] & 0x80 == 0
                            && {
                                n_cell = ((n_cell & 0x7f) << 7) + usize::from(d[cell + 1]);
                                n_cell <= usize::from(m.max_local)
                            }
                            && cell + n_cell < d.len()
                        {
                            Some(Self::bc_probe_on_page(st, key, &d[cell + 2..], n_cell)?)
                        } else {
                            None
                        }
                    };
                    let cmp = match on_page {
                        Some(c) => c,
                        None => {
                            cur.info = match self.bc_parse_cell(m, idx as usize) {
                                Ok(i) => i,
                                Err(e) => {
                                    cur.info.n_size = 0;
                                    return Err(e);
                                }
                            };
                            let n_cell = cur.info.n_key;
                            let usable = i64::from(self.pager.usable_size());
                            if n_cell < 2 || n_cell / usable > i64::from(self.pager.page_count()) {
                                cur.info.n_size = 0;
                                return Err(corrupt());
                            }
                            let (mut cell_key, _cell_key_guard) =
                                match sqliters_types::membudget::alloc_zeroed(
                                    n_cell as usize,
                                    sqliters_types::membudget::Kind::Heap,
                                ) {
                                    Ok(pair) => pair,
                                    Err(_) => {
                                        cur.info.n_size = 0;
                                        return Err(SqliteError::new(
                                            sqliters_types::ErrorCode::NoMem,
                                            "out of memory",
                                        ));
                                    }
                                };
                            cur.ix = idx as u16;
                            let rc = self.bc_access_payload(cur, 0, &mut cell_key);
                            cur.cur_flags &= !BTCF_VALID_OVFL;
                            if let Err(e) = rc {
                                cur.info.n_size = 0;
                                return Err(e);
                            }
                            if st.lent {
                                st.probe.kind = IndexProbeKind::General;
                                st.probe.bytes = cell_key;
                                Cmp::Suspend
                            } else {
                                let c = key.compare_general(&cell_key);
                                key.check_callback_error()?;
                                Cmp::Value(c)
                            }
                        }
                    };
                    match cmp {
                        Cmp::Value(c) => {
                            st.c = c;
                            st.phase = SeekPhase::AwaitCell;
                            st.answer = Some(c);
                        }
                        Cmp::Suspend => {
                            st.phase = SeekPhase::AwaitCell;
                            return Ok(IndexSeekStep::Compare);
                        }
                    }
                }
                SeekPhase::AwaitCell => {
                    let c = st.answer.take().ok_or_else(corrupt)?;
                    // (a lent comparison's callback failure is checked as the inline one is)
                    if st.lent {
                        key.check_callback_error()?;
                    }
                    st.c = c;
                    let idx = st.idx;
                    if c < 0 {
                        st.lwr = idx + 1;
                    } else if c > 0 {
                        st.upr = idx - 1;
                    } else {
                        cur.ix = idx as u16;
                        cur.info.n_size = 0;
                        if key.has_error() {
                            return Err(corrupt());
                        }
                        return Ok(IndexSeekStep::Done(0));
                    }
                    if st.lwr > st.upr {
                        st.phase = SeekPhase::PageEnd;
                    } else {
                        st.idx = (st.lwr + st.upr) >> 1;
                        st.phase = SeekPhase::Probe;
                    }
                }
                SeekPhase::PageEnd => {
                    let m = st.m;
                    if m.leaf {
                        cur.ix = st.idx as u16;
                        cur.info.n_size = 0;
                        return Ok(IndexSeekStep::Done(st.c));
                    }
                    let chld = self.bc_child(m, st.lwr as usize)?;
                    // (an in-lined moveToChild with aiIdx = lwr)
                    cur.ix = st.lwr as u16;
                    if let Err(e) = self.bc_move_to_child(cur, chld) {
                        cur.info.n_size = 0;
                        return Err(e);
                    }
                    st.phase = SeekPhase::PageTop;
                }
            }
        }
    }

    /// `btreeNext`: `Ok(false)` is `SQLITE_DONE`.
    fn bc_btree_next(&mut self, cur: &mut BtCursor) -> Result<bool> {
        if cur.e_state != CURSOR_VALID {
            self.bc_restore_cursor_position(cur)?;
            if cur.e_state == CURSOR_INVALID {
                return Ok(false);
            }
            if cur.e_state == CURSOR_SKIPNEXT {
                cur.e_state = CURSOR_VALID;
                if cur.skip_next > 0 {
                    return Ok(true);
                }
            }
        }
        if !self.bc_live(cur) || cur.i_page < 0 {
            cur.e_state = CURSOR_INVALID;
            return Ok(false);
        }
        let mut m = *cur.pg();
        cur.ix += 1;
        let idx = cur.ix;
        if idx >= m.n_cell {
            if !m.leaf {
                let child = self.bc_child(m, usize::from(m.n_cell))?;
                self.bc_move_to_child(cur, child)?;
                return self.bc_move_to_leftmost(cur).map(|()| true);
            }
            loop {
                if cur.i_page == 0 {
                    cur.e_state = CURSOR_INVALID;
                    return Ok(false);
                }
                self.bc_move_to_parent(cur);
                m = *cur.pg();
                if cur.ix < m.n_cell {
                    break;
                }
            }
            if m.int_key {
                return self.bc_next(cur);
            }
            return Ok(true);
        }
        if m.leaf {
            Ok(true)
        } else {
            self.bc_move_to_leftmost(cur).map(|()| true)
        }
    }

    /// `sqlite3BtreeNext(pCur, flags)`: `Ok(true)` is `SQLITE_OK`, `Ok(false)` is
    /// `SQLITE_DONE` (the cursor is then `CURSOR_INVALID`).
    #[inline]
    pub fn bc_next(&mut self, cur: &mut BtCursor) -> Result<bool> {
        cur.info.n_size = 0;
        cur.cur_flags &= !(BTCF_VALID_NKEY | BTCF_VALID_OVFL);
        if cur.e_state != CURSOR_VALID {
            return self.bc_btree_next(cur);
        }
        let m = *cur.pg();
        cur.ix += 1;
        if cur.ix >= m.n_cell {
            cur.ix -= 1;
            return self.bc_btree_next(cur);
        }
        if m.leaf { Ok(true) } else { self.bc_move_to_leftmost(cur).map(|()| true) }
    }

    /// `btreePrevious`
    fn bc_btree_previous(&mut self, cur: &mut BtCursor) -> Result<bool> {
        if cur.e_state != CURSOR_VALID {
            self.bc_restore_cursor_position(cur)?;
            if cur.e_state == CURSOR_INVALID {
                return Ok(false);
            }
            if cur.e_state == CURSOR_SKIPNEXT {
                cur.e_state = CURSOR_VALID;
                if cur.skip_next < 0 {
                    return Ok(true);
                }
            }
        }
        if !self.bc_live(cur) || cur.i_page < 0 {
            cur.e_state = CURSOR_INVALID;
            return Ok(false);
        }
        let m = *cur.pg();
        if !m.leaf {
            let child = self.bc_child(m, usize::from(cur.ix))?;
            self.bc_move_to_child(cur, child)?;
            self.bc_move_to_rightmost(cur)?;
            Ok(true)
        } else {
            while cur.ix == 0 {
                if cur.i_page == 0 {
                    cur.e_state = CURSOR_INVALID;
                    return Ok(false);
                }
                self.bc_move_to_parent(cur);
            }
            cur.ix -= 1;
            let m = *cur.pg();
            if m.int_key && !m.leaf { self.bc_previous(cur) } else { Ok(true) }
        }
    }

    /// `sqlite3BtreePrevious(pCur, flags)`: `Ok(false)` is `SQLITE_DONE`.
    #[inline]
    pub fn bc_previous(&mut self, cur: &mut BtCursor) -> Result<bool> {
        cur.cur_flags &= !(BTCF_AT_LAST | BTCF_VALID_OVFL | BTCF_VALID_NKEY);
        cur.info.n_size = 0;
        if cur.e_state != CURSOR_VALID || cur.ix == 0 || !cur.pg().leaf {
            return self.bc_btree_previous(cur);
        }
        cur.ix -= 1;
        Ok(true)
    }

    /// `sqlite3BtreeCount`
    pub fn bc_count(&mut self, cur: &mut BtCursor) -> Result<i64> {
        let mut n_entry: i64 = 0;
        if !self.bc_move_to_root(cur)? {
            return Ok(0);
        }
        loop {
            self.check_interrupted()?;
            let mut m = *cur.pg();
            if m.leaf || !m.int_key {
                n_entry += i64::from(m.n_cell);
            }
            if m.leaf {
                loop {
                    if cur.i_page == 0 {
                        self.bc_move_to_root(cur)?;
                        return Ok(n_entry);
                    }
                    self.bc_move_to_parent(cur);
                    if cur.ix < cur.pg().n_cell {
                        break;
                    }
                }
                cur.ix += 1;
                m = *cur.pg();
            }
            let child = self.bc_child(m, usize::from(cur.ix))?;
            self.bc_move_to_child(cur, child)?;
        }
    }

    /// `saveCursorPosition` (with `saveCursorKey`): the cursor gives its pages back and
    /// remembers the key it was on (`CURSOR_REQUIRESEEK`).
    pub fn bc_save_cursor_position(&mut self, cur: &mut BtCursor) -> Result<()> {
        if cur.cur_flags & BTCF_PINNED != 0 {
            return Err(SqliteError::with_extended(
                sqliters_types::extended::SQLITE_CONSTRAINT_PINNED,
                "constraint failed",
            ));
        }
        if cur.e_state == CURSOR_SKIPNEXT {
            cur.e_state = CURSOR_VALID;
        } else {
            cur.skip_next = 0;
        }
        // saveCursorKey
        if cur.cur_int_key {
            cur.n_key = self.bc_integer_key(cur)?;
        } else {
            let n = self.bc_payload_size(cur)?;
            cur.n_key = i64::from(n);
            let (mut k, _k_guard) = sqliters_types::membudget::alloc_zeroed(
                n as usize,
                sqliters_types::membudget::Kind::Heap,
            )
            .map_err(|_| SqliteError::new(sqliters_types::ErrorCode::NoMem, "out of memory"))?;
            self.bc_access_payload(cur, 0, &mut k)?;
            cur.p_key = Some(k);
        }
        self.bc_release_all_cursor_pages(cur);
        cur.e_state = CURSOR_REQUIRESEEK;
        cur.cur_flags &= !(BTCF_VALID_NKEY | BTCF_VALID_OVFL | BTCF_AT_LAST);
        Ok(())
    }

    /// The part of `saveAllCursors` that concerns one other cursor on the b-tree that is
    /// about to be written: a positioned cursor saves its position, any other gives its
    /// pages back.
    pub fn bc_save_for_write(&mut self, cur: &mut BtCursor) -> Result<()> {
        if cur.e_state == CURSOR_VALID || cur.e_state == CURSOR_SKIPNEXT {
            if self.bc_live(cur) {
                return self.bc_save_cursor_position(cur);
            }
            Ok(())
        } else {
            self.bc_release_all_cursor_pages(cur);
            Ok(())
        }
    }

    /// The cursor a write went through, when the write was done by a function that does not
    /// know this cursor: its pages are given back and it is `CURSOR_INVALID`.
    pub fn bc_invalidate(&mut self, cur: &mut BtCursor) {
        self.bc_release_all_cursor_pages(cur);
        cur.p_key = None;
        cur.e_state = CURSOR_INVALID;
        cur.info.n_size = 0;
        cur.cur_flags &= !(BTCF_VALID_NKEY | BTCF_VALID_OVFL | BTCF_AT_LAST);
    }

    /// The saved key of a cursor in `CURSOR_REQUIRESEEK`: `(pKey, nKey)`.
    pub fn bc_saved_key<'a>(&self, cur: &'a BtCursor) -> (Option<&'a [u8]>, i64) {
        (cur.p_key.as_deref(), cur.n_key)
    }

    /// `btreeRestoreCursorPosition` for a table cursor; an index cursor is restored by the
    /// machine through [`Self::bc_restore_index_begin`], which has the key comparator.
    fn bc_restore_cursor_position(&mut self, cur: &mut BtCursor) -> Result<()> {
        if cur.e_state < CURSOR_REQUIRESEEK {
            return Ok(());
        }
        if cur.e_state == CURSOR_FAULT {
            return Err(fault(cur.skip_next));
        }
        if cur.p_key.is_some() {
            // An index cursor: the owner restores it (it holds the KeyInfo); a cursor that
            // was not restored behaves as one whose entry is gone.
            cur.e_state = CURSOR_INVALID;
            return Ok(());
        }
        cur.e_state = CURSOR_INVALID;
        let skip_next = self.bc_table_moveto(cur, cur.n_key, false)?;
        cur.p_key = None;
        if skip_next != 0 {
            cur.skip_next = skip_next;
        }
        if cur.skip_next != 0 && cur.e_state == CURSOR_VALID {
            cur.e_state = CURSOR_SKIPNEXT;
        }
        Ok(())
    }

    /// The first half of `btreeRestoreCursorPosition` of an index cursor in `CURSOR_REQUIRESEEK`:
    /// the saved key to seek with (`btreeMoveto`; the owner of the cursor has the `KeyInfo` to
    /// unpack it with), the cursor left `CURSOR_INVALID`; [`Self::bc_restore_index_end`]
    /// follows. `Ok(None)`: not an index cursor with a saved key (restored here, or nothing to do).
    pub fn bc_restore_index_begin(&mut self, cur: &mut BtCursor) -> Result<Option<Vec<u8>>> {
        if cur.e_state < CURSOR_REQUIRESEEK {
            return Ok(None);
        }
        if cur.e_state == CURSOR_FAULT {
            return Err(fault(cur.skip_next));
        }
        let Some(k) = cur.p_key.take() else {
            self.bc_restore_cursor_position(cur)?;
            return Ok(None);
        };
        cur.e_state = CURSOR_INVALID;
        Ok(Some(k))
    }

    /// The second half: `moved` is what `sqlite3BtreeIndexMoveto` of `key` (from
    /// [`Self::bc_restore_index_begin`]) returned (`*pRes` of `btreeMoveto`).
    pub fn bc_restore_index_end(&mut self, cur: &mut BtCursor, key: Vec<u8>, moved: Result<i32>) -> Result<()> {
        let skip_next = match moved {
            Ok(r) => r,
            Err(e) => {
                cur.p_key = Some(key);
                cur.e_state = CURSOR_REQUIRESEEK;
                return Err(e);
            }
        };
        if skip_next != 0 {
            cur.skip_next = skip_next;
        }
        if cur.skip_next != 0 && cur.e_state == CURSOR_VALID {
            cur.e_state = CURSOR_SKIPNEXT;
        }
        Ok(())
    }

    /// `sqlite3BtreeCursorRestore(pCur, &differentRow)` of a table cursor (see
    /// [`Self::bc_restore_index_begin`] for index cursors): returns `*pDifferentRow`.
    pub fn bc_cursor_restore(&mut self, cur: &mut BtCursor) -> Result<bool> {
        self.bc_restore_cursor_position(cur)?;
        Ok(cur.e_state != CURSOR_VALID)
    }

    /// `sqlite3BtreeRowCountEst` (btree.c:6352-6368; trunk b615d93): compute product as
    /// `f64` and convert via `sqlite3RealToI64` so it cannot overflow `i64`.
    pub fn bc_row_count_est(&self, cur: &BtCursor) -> i64 {
        if cur.e_state != CURSOR_VALID {
            return 0;
        }
        if !cur.pg().leaf {
            return -1;
        }
        let mut n = f64::from(cur.pg().n_cell);
        for i in 0..cur.i_page as usize {
            n *= f64::from(cur.ap[i].n_cell) + 1.0;
        }
        if n > 9223372036854774784.0 {
            i64::MAX
        } else {
            n as i64
        }
    }

    /// True when a cursor in `CURSOR_REQUIRESEEK` carries an index key.
    #[inline]
    pub fn bc_needs_index_restore(&self, cur: &BtCursor) -> bool {
        cur.e_state == CURSOR_REQUIRESEEK && cur.p_key.is_some()
    }
}

// ---------------------------------------------------------------------------------------------
// Writes through a cursor: `sqlite3BtreeInsert`, `sqlite3BtreeDelete`, `sqlite3BtreeClearTable`.
//
// The page work is the b-tree layer's port of C's functions (`insert.rs`: `fillInCell`,
// `insertCell`, the overwrite / replace path; `balance.rs`; the leaf and interior steps of the
// delete in `lib.rs`). What is ported here is the part of the two functions that works on the
// cursor: where the entry goes, what the cursor is afterwards. While the page work runs, the
// page stack of the cursor is lent to it as a `VCursor` (`pins.rs`), so that `balance()` gives
// the references back as C does (`releasePage(pPage); pCur->iPage--`).
// ---------------------------------------------------------------------------------------------

/// `BTREE_SAVEPOSITION`, `BTREE_AUXDELETE`, `BTREE_APPEND`, `BTREE_PREFORMAT`: flags of
/// `sqlite3BtreeInsert` / `sqlite3BtreeDelete`.
pub const BTREE_SAVEPOSITION: u8 = 0x02;
pub const BTREE_AUXDELETE: u8 = 0x04;
pub const BTREE_APPEND: u8 = 0x08;
pub const BTREE_PREFORMAT: u8 = 0x80;

impl BtShared {
    /// The `MemPage` fields of `pgno` as they are now (no reference is taken).
    fn bc_page_meta(&mut self, pgno: Pgno) -> Result<PageMeta> {
        let usable = self.pager.usable_size();
        let page_size = self.pager.page_size();
        let hdr: usize = if pgno == 1 { 100 } else { 0 };
        let d = self.pager.read_page(pgno)?;
        if d.len() < hdr + 12 {
            return Err(corrupt());
        }
        let mut m = PageMeta { pgno, hdr: hdr as u16, ..PageMeta::default() };
        let flag = d[hdr];
        m.leaf = flag & 0x08 != 0;
        m.child_ptr_size = if m.leaf { 0 } else { 4 };
        let idx_max_local = (usable - 12) * 64 / 255 - 23;
        let min_local = (usable - 12) * 32 / 255 - 23;
        match flag & !0x08 {
            0x05 => {
                m.int_key = true;
                m.max_local = (usable - 35) as u16;
                m.min_local = min_local as u16;
            }
            0x02 => {
                m.int_key = false;
                m.max_local = idx_max_local as u16;
                m.min_local = min_local as u16;
            }
            _ => return Err(corrupt()),
        }
        m.max1byte_payload = if idx_max_local > 127 { 127 } else { idx_max_local as u8 };
        m.cell_offset = (hdr + 8 + usize::from(m.child_ptr_size)) as u16;
        let n_cell = get2(d, hdr + 3);
        // (a page the caller has just written is initialised: C keeps nCell in the MemPage and
        // does not compare it with MX_CELL again; page 2 of corruptI-3.2 holds 85 cells)
        let _ = page_size;
        if usize::from(m.cell_offset) + 2 * n_cell > d.len() {
            return Err(corrupt());
        }
        m.n_cell = n_cell as u16;
        self.bc_mark_page_init(pgno);
        Ok(m)
    }

    /// The page stack of `cur` becomes a `VCursor` for the duration of a write (the references
    /// stay the ones the cursor took).
    fn bc_lend(&mut self, cur: &BtCursor) -> (usize, crate::balance::BalCursor) {
        let n = (cur.i_page + 1).max(0) as usize;
        let mut pages = [0 as Pgno; BTCURSOR_MAX_DEPTH];
        for (i, p) in pages.iter_mut().enumerate().take(n) {
            debug_assert_eq!(cur.ap[i].source, PageSource::CACHE);
            *p = cur.ap[i].pgno;
        }
        let vc = self.vc_lend(cur.pgno_root, &pages[..n], &cur.ai_idx[..n]);
        let mut bal = crate::balance::BalCursor::new(cur.pgno_root);
        bal.pg[..n].copy_from_slice(&pages[..n]);
        bal.ai[..n].copy_from_slice(&cur.ai_idx[..n]);
        bal.i_page = n.saturating_sub(1);
        bal.bulk = cur.hints & BTREE_BULKLOAD != 0;
        bal.vc = vc;
        (vc, bal)
    }

    /// The end of [`Self::bc_lend`]: the cursor takes its page stack back as the write left it
    /// and reads the fields of those pages again. Returns whether `balance()` ran.
    fn bc_take_back(&mut self, cur: &mut BtCursor, vc: usize) -> Result<bool> {
        let (pages, n, valid) = self.vc_take_back(vc);
        let epoch = self.pager.pcache_epoch();
        // Fast path when `balance()` did not run: the page stack is unchanged and only the top
        // page's `n_cell` may have changed, so skip re-reading/decoding every ancestor page.
        if valid
            && n > 0
            && cur.epoch == epoch
            && cur.i_page as usize + 1 == n
            && (0..n).all(|i| cur.ap[i].pgno == pages[i])
        {
            let last = n - 1;
            let pgno = pages[last];
            let hdr = usize::from(cur.ap[last].hdr);
            let d = self.pager.read_page(pgno)?;
            if d.len() >= hdr + 12 {
                let n_cell = get2(d, hdr + 3);
                if usize::from(cur.ap[last].cell_offset) + 2 * n_cell <= d.len() {
                    cur.ap[last].n_cell = n_cell as u16;
                    return Ok(false);
                }
            }
        }
        cur.epoch = epoch;
        cur.i_page = n as i8 - 1;
        // (every page of the stack stays the cursor's, with its reference, even when reading
        // its fields fails after a pager error: C's apPage[i] are the pages themselves, and
        // `btreeReleaseAllCursorPages` gives each of them back when the cursor is closed)
        let mut failed = None;
        for i in 0..n {
            match self.bc_page_meta(pages[i]) {
                Ok(m) => cur.ap[i] = m,
                Err(e) => {
                    cur.ap[i].pgno = pages[i];
                    cur.ap[i].source = PageSource::CACHE;
                    failed.get_or_insert(e);
                }
            }
        }
        if let Some(e) = failed {
            return Err(e);
        }
        Ok(!valid)
    }

    /// `saveCursorKey`
    fn bc_save_cursor_key(&mut self, cur: &mut BtCursor) -> Result<()> {
        if cur.cur_int_key {
            cur.n_key = self.bc_integer_key(cur)?;
        } else {
            let n = self.bc_payload_size(cur)?;
            cur.n_key = i64::from(n);
            let (mut k, _k_guard) = sqliters_types::membudget::alloc_zeroed(
                n as usize,
                sqliters_types::membudget::Kind::Heap,
            )
            .map_err(|_| SqliteError::new(sqliters_types::ErrorCode::NoMem, "out of memory"))?;
            self.bc_access_payload(cur, 0, &mut k)?;
            cur.p_key = Some(k);
        }
        Ok(())
    }

    /// `sqlite3BtreeInsert(pCur, pX, flags, seekResult)`. For a table b-tree `n_key` is the
    /// rowid and `payload` the record; for an index b-tree `payload` is the key (`pX->pKey`,
    /// `pX->nKey`) and `key` compares it with the cells of the tree (`pX->aMem` / the
    /// unpacked `pX->pKey`), needed when the insert has to search (`seekResult==0` without
    /// `BTREE_SAVEPOSITION`).
    ///
    /// The other cursors of the caller on the same b-tree must have been saved
    /// (`saveAllCursors`, see [`Self::bc_save_for_write`]); the cursors of suspended
    /// statements are saved here.
    pub fn bc_insert(
        &mut self,
        cur: &mut BtCursor,
        n_key: i64,
        payload: &[u8],
        flags: u8,
        seek_result: i32,
        key: Option<&mut dyn IdxKeyCompare>,
    ) -> Result<()> {
        let res = self.bc_insert_inner(cur, n_key, payload, flags, seek_result, key, false);
        self.pay_zero = 0;
        res
    }

    /// [`Self::bc_insert`] of an index key whose cursor the caller has already positioned with
    /// `sqlite3BtreeIndexMoveto` (`seek_result` is its `*pRes`): `sqlite3BtreeInsert`'s own
    /// `btreeMoveto` (btree.c "if( loc==0 && (flags & BTREE_SAVEPOSITION)==0 )") has run, with
    /// the connection lent to the application collation the key compares with.
    pub fn bc_insert_positioned(
        &mut self,
        cur: &mut BtCursor,
        n_key: i64,
        payload: &[u8],
        flags: u8,
        seek_result: i32,
    ) -> Result<()> {
        let res = self.bc_insert_inner(cur, n_key, payload, flags, seek_result, None, true);
        self.pay_zero = 0;
        res
    }

    fn bc_insert_inner(
        &mut self,
        cur: &mut BtCursor,
        n_key: i64,
        payload: &[u8],
        flags: u8,
        seek_result: i32,
        key: Option<&mut dyn IdxKeyCompare>,
        positioned: bool,
    ) -> Result<()> {
        let mut loc = seek_result;
        let root = cur.pgno_root;
        self.tr_ins = true;
        // "if( pCur->curFlags & BTCF_Multiple ){ rc = saveAllCursors(pBt, pCur->pgnoRoot, pCur);
        //  if( loc && pCur->iPage<0 ) return SQLITE_CORRUPT_PGNO(pCur->pgnoRoot); }"
        self.save_cursors_for_mutation(Some(root), None)?;
        self.bc_live(cur);
        if loc != 0 && cur.i_page < 0 {
            return Err(corrupt());
        }
        // "if( pCur->eState>=CURSOR_REQUIRESSEEK ){ rc = moveToRoot(pCur);
        //  if( rc && rc!=SQLITE_EMPTY ) return rc; }"
        if cur.e_state >= CURSOR_REQUIRESEEK {
            self.bc_move_to_root(cur)?;
            // "loc = 0;  /* Indicate the the cursor is not in a known position */" (trunk
            // 2692a56, btree.c:9495)
            loc = 0;
        }
        let mut overwrite = false;
        if !cur.has_key_info {
            if self.dtrace_persistent() {
                sqliters_types::dtrace!("TR|w|ins|root={} rowid={}", root, n_key);
            }
            if cur.cur_flags & BTCF_VALID_NKEY != 0 && n_key == cur.info.n_key {
                // "The cursor is pointing to the entry that is to be overwritten": with a
                // payload of the same size, btreeOverwriteCell.
                overwrite = cur.info.n_size != 0;
                debug_assert!(loc == 0);
                loc = 0;
            } else if loc == 0 {
                loc = self.bc_table_moveto(cur, n_key, flags & BTREE_APPEND != 0)?;
            }
        } else {
            if self.dtrace_persistent() {
                sqliters_types::dtrace!("TR|w|ins|root={} len={}", root, payload.len());
            }
            if loc == 0 && flags & BTREE_SAVEPOSITION == 0 && !positioned {
                let Some(key) = key else {
                    return Err(corrupt());
                };
                loc = self.bc_index_moveto(cur, key)?;
            }
            if loc == 0 {
                // "getCellInfo(pCur); if( pCur->info.nKey==pX->nKey ) return
                //  btreeOverwriteCell(pCur, &x2);"
                self.bc_get_cell_info(cur)?;
                overwrite = true;
            }
        }
        if cur.i_page < 0 {
            return Err(corrupt());
        }
        let top_meta = cur.ap[cur.i_page as usize];
        let pg = top_meta.pgno;
        let (k, n_cell) = {
            let flags = match (top_meta.leaf, top_meta.int_key) {
                (true, true) => 0x0d,
                (false, true) => 0x05,
                (true, false) => 0x0a,
                (false, false) => 0x02,
            };
            (
                crate::balance::PgKind {
                    flags,
                    leaf: top_meta.leaf,
                    int_key: top_meta.int_key,
                    int_key_leaf: top_meta.leaf && top_meta.int_key,
                    child_ptr: usize::from(top_meta.child_ptr_size),
                    max_local: u32::from(top_meta.max_local),
                    min_local: u32::from(top_meta.min_local),
                },
                usize::from(top_meta.n_cell),
            )
        };
        let mut idx = usize::from(cur.ix);
        cur.info.n_size = 0;
        let (vc, mut bal) = self.bc_lend(cur);
        let res = if loc == 0 {
            if idx >= n_cell {
                Err(corrupt())
            } else {
                // (testcase BTCF_ValidOvfl) invalidateOverflowCache(pCur)
                cur.cur_flags &= !BTCF_VALID_OVFL;
                self.bc_replace_cell(&mut bal, root, pg, &k, idx, n_key, payload, overwrite)
            }
        } else {
            if loc < 0 && n_cell > 0 {
                cur.ix += 1;
                idx = usize::from(cur.ix);
                cur.cur_flags &= !(BTCF_VALID_NKEY | BTCF_VALID_OVFL);
            }
            self.bc_insert_new(&mut bal, root, &k, n_cell, idx, n_key, payload)
        };
        let balanced = self.bc_take_back(cur, vc);
        res?;
        if balanced? {
            // "pCur->curFlags &= ~(BTCF_ValidNKey|BTCF_ValidOvfl); rc = balance(pCur);
            //  pCur->pPage->nOverflow = 0; pCur->eState = CURSOR_INVALID;"
            cur.cur_flags &= !(BTCF_VALID_NKEY | BTCF_VALID_OVFL);
            cur.e_state = CURSOR_INVALID;
            if flags & BTREE_SAVEPOSITION != 0 {
                self.bc_release_all_cursor_pages(cur);
                if cur.has_key_info {
                    cur.p_key = Some(payload.to_vec());
                    cur.n_key = payload.len() as i64;
                } else {
                    cur.n_key = n_key;
                }
                // btree.c:9851 (trunk 762f91d): clear stale skipNext when entering CURSOR_REQUIRESEEK
                cur.skip_next = 0;
                cur.e_state = CURSOR_REQUIRESEEK;
            }
        }
        Ok(())
    }

    /// `BtreePayload.nZero` for the next [`Self::bc_insert`] (cleared by it): the payload is
    /// `payload` followed by `n_zero` zero bytes (fillInCell / btreeOverwriteCell take them
    /// from `nZero`, no buffer holds them).
    pub fn bc_set_zero(&mut self, n_zero: usize) {
        self.pay_zero = n_zero;
    }

    /// `BTREE_PREFORMAT` for the next [`Self::bc_insert`]: the payload is a cell that
    /// `sqlite3BtreeTransferRow` copied (its overflow pages are allocated with `nearby` 0).
    pub fn bc_set_preformat(&mut self, on: bool) {
        self.preformat = on;
        if !on {
            self.transfer_cell = None;
        }
    }

    /// `sqlite3BtreeDelete(pCur, flags)`: the entry the cursor is on. An index cursor in
    /// `CURSOR_REQUIRESEEK` must have been restored by the caller.
    pub fn bc_delete(&mut self, cur: &mut BtCursor, flags: u8) -> Result<()> {
        self.tr_ins = false;
        let root = cur.pgno_root;
        if cur.e_state != CURSOR_VALID {
            if cur.e_state >= CURSOR_REQUIRESEEK {
                self.bc_restore_cursor_position(cur)?;
                if cur.e_state != CURSOR_VALID {
                    return Ok(());
                }
            } else {
                return Err(corrupt());
            }
        }
        if !self.bc_live(cur) || cur.i_page < 0 {
            return Err(corrupt());
        }
        let usable = self.pager.usable_size() as usize;
        let i_cell_depth = cur.i_page;
        let i_cell_idx = usize::from(cur.ix);
        let pg = cur.ap[cur.i_page as usize].pgno;
        let hdr = if pg == 1 { 100 } else { 0 };
        let (kind, n_cell, n_free, sz) = {
            let (kind, n_cell, n_free) = self.page_state_cached(pg, usable)?;
            let d = self.pager.read_page(pg)?;
            if n_cell <= i_cell_idx {
                return Err(corrupt());
            }
            let p = hdr + 8 + kind.child_ptr + 2 * i_cell_idx;
            let off = get2(d, p);
            if off < hdr + 8 + kind.child_ptr + 2 * n_cell {
                return Err(corrupt());
            }
            (kind, n_cell, n_free, crate::balance::cell_size(&kind, usable as u32, d, off))
        };
        // "If the BTREE_SAVEPOSITION bit is on, then the cursor position must be preserved
        // following this delete operation. If the current delete will cause a rebalance, then
        // the cursor will need to be explicitly saved (bPreserve==1); otherwise the cursor is
        // left pointing at the next entry (CURSOR_SKIPNEXT, bPreserve==2)."
        let mut preserve = u8::from(flags & BTREE_SAVEPOSITION != 0);
        if preserve != 0 {
            if !kind.leaf || (n_free as usize + sz + 2) > usable * 2 / 3 || n_cell == 1 {
                self.bc_save_cursor_key(cur)?;
            } else {
                preserve = 2;
            }
        }
        if self.dtrace_persistent() {
            if cur.has_key_info {
                sqliters_types::dtrace!("TR|w|del|root={} len=?", root);
            } else {
                let _rowid = self.bc_integer_key(cur)?;
                sqliters_types::dtrace!("TR|w|del|root={} rowid={}", root, _rowid);
            }
        }
        // (interior page: `sqlite3BtreePrevious` is the descent of the page work below)
        // "if( pCur->curFlags & BTCF_Multiple ) rc = saveAllCursors(pBt, pCur->pgnoRoot, pCur);"
        self.save_cursors_for_mutation(Some(root), None)?;
        let (vc, mut bal) = self.bc_lend(cur);
        let res = if kind.leaf {
            match self.delete_leaf_cell_general(pg, i_cell_idx) {
                Ok(needs_balance) => {
                    self.dtrace_delete_decision(root, pg);
                    if needs_balance && bal.i_page != 0 { self.balance(&mut bal) } else { Ok(()) }
                }
                Err(e) => Err(e),
            }
        } else {
            self.delete_index_interior_cell(&mut bal, i_cell_idx)
        };
        let back = self.bc_take_back(cur, vc);
        res?;
        back?;
        cur.info.n_size = 0;
        cur.cur_flags &= !(BTCF_VALID_NKEY | BTCF_VALID_OVFL | BTCF_AT_LAST);
        if preserve > 1 && cur.i_page == i_cell_depth && cur.ap[cur.i_page as usize].pgno == pg {
            let n_now = usize::from(cur.ap[cur.i_page as usize].n_cell);
            cur.e_state = CURSOR_SKIPNEXT;
            if i_cell_idx >= n_now {
                cur.skip_next = -1;
                cur.ix = n_now.saturating_sub(1) as u16;
            } else {
                cur.skip_next = 1;
            }
        } else {
            // "rc = moveToRoot(pCur); if( bPreserve ){ btreeReleaseAllCursorPages(pCur);
            //  pCur->eState = CURSOR_REQUIRESSEEK; } if( rc==SQLITE_EMPTY ) rc = SQLITE_OK;"
            let saved_key = cur.p_key.take();
            let saved_n = cur.n_key;
            cur.e_state = CURSOR_INVALID;
            let rc = self.bc_move_to_root(cur);
            if preserve != 0 {
                self.bc_release_all_cursor_pages(cur);
                cur.p_key = saved_key;
                cur.n_key = saved_n;
                // btree.c:10201 (trunk 762f91d): clear stale skipNext when entering CURSOR_REQUIRESEEK
                cur.skip_next = 0;
                cur.e_state = CURSOR_REQUIRESEEK;
            }
            rc?;
        }
        Ok(())
    }

    /// `sqlite3BtreeClearTable(p, iTable, pnChange)`; the caller has saved or invalidated its
    /// own cursors on the b-tree.
    pub fn bc_clear_table(&mut self, root: Pgno, count: bool) -> Result<u64> {
        self.save_cursors_for_mutation(Some(root), None)?;
        if count {
            self.clear_tree_counting(root)
        } else {
            self.clear_tree(root)?;
            Ok(0)
        }
    }
}
