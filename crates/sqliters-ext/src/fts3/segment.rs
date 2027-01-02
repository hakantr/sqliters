//! Segment readers, the segment writer and segment merging (`ext/fts3/fts3_write.c`:
//! `Fts3SegReader`, `Fts3MultiSegReader`, `SegmentWriter`, `fts3SegmentMerge`).
#![forbid(unsafe_code)]

use sqliters_types::{Result, SqliteError, VTabHostContext, Value};

use super::table::*;
use super::util::*;

pub(crate) const FTS3_SEGMENT_REQUIRE_POS: i32 = 0x00000001;
pub(crate) const FTS3_SEGMENT_IGNORE_EMPTY: i32 = 0x00000002;
pub(crate) const FTS3_SEGMENT_COLUMN_FILTER: i32 = 0x00000004;
pub(crate) const FTS3_SEGMENT_PREFIX: i32 = 0x00000008;
pub(crate) const FTS3_SEGMENT_SCAN: i32 = 0x00000010;
pub(crate) const FTS3_SEGMENT_FIRST: i32 = 0x00000020;
const FTS3_MAX_BTREE_HEIGHT: i32 = 12;
const FTS3_NODE_PADDING: usize = FTS3_VARINT_MAX * 2;

pub(crate) enum MergeErr {
    /// `SQLITE_DONE`
    Done,
    Err(SqliteError),
}

impl From<SqliteError> for MergeErr {
    fn from(e: SqliteError) -> Self {
        MergeErr::Err(e)
    }
}

/// `Fts3SegFilter`
#[derive(Debug, Clone, Default)]
pub(crate) struct SegFilter {
    pub z_term: Option<Vec<u8>>,
    pub flags: i32,
    pub i_col: i32,
}

/// `Fts3SegReader`
#[derive(Debug, Default, Clone)]
pub(crate) struct SegReader {
    pub i_idx: i32,
    pub b_lookup: bool,
    pub root_only: bool,
    pub i_start_block: i64,
    pub i_leaf_end_block: i64,
    pub i_end_block: i64,
    pub i_current_block: i64,
    /// `aNode`; `None` is NULL
    pub a_node: Option<Vec<u8>>,
    pub z_term: Vec<u8>,
    /// `aDoclist` as an offset into `a_node`, and `nDoclist`
    pub a_doclist: Option<usize>,
    pub n_doclist: usize,
    /// `pOffsetList` as an offset into `a_node`
    pub p_offset_list: Option<usize>,
    pub n_offset_list: i32,
    pub i_docid: i64,
    /// the pending-terms variant (`ppNextElem`): its elements and the next one
    pub pending: Option<(Vec<(Vec<u8>, Vec<u8>)>, usize)>,
}

impl SegReader {
    pub(crate) fn is_pending(&self) -> bool {
        self.pending.is_some()
    }
    fn node(&self) -> &[u8] {
        self.a_node.as_deref().unwrap_or(&[])
    }
    /// The doclist bytes.
    pub(crate) fn doclist(&self) -> &[u8] {
        match self.a_doclist {
            Some(o) => {
                let n = self.node();
                &n[o.min(n.len())..(o + self.n_doclist).min(n.len())]
            }
            None => &[],
        }
    }
}

/// `Fts3MultiSegReader`
#[derive(Debug, Default, Clone)]
pub(crate) struct MultiSegReader {
    pub segs: Vec<SegReader>,
    /// `iColFilter` (set by `sqlite3Fts3MsrIncrStart`)
    pub i_col_filter: i32,
    pub filter: SegFilter,
    pub n_advance: usize,
    pub b_restart: bool,
    pub b_lookup: bool,
    pub z_term: Vec<u8>,
    pub a_doclist: Vec<u8>,
}

/// `sqlite3Fts3SegReaderNew` (fts3_write.c:1041)
pub(crate) fn seg_reader_new(
    i_age: i32,
    b_lookup: bool,
    i_start_leaf: i64,
    i_end_leaf: i64,
    i_end_block: i64,
    root: &[u8],
) -> Result<SegReader> {
    let mut r = SegReader {
        i_idx: i_age,
        b_lookup,
        i_start_block: i_start_leaf,
        i_leaf_end_block: i_end_leaf,
        i_end_block,
        ..Default::default()
    };
    if i_start_leaf == 0 {
        if i_end_leaf != 0 {
            return Err(corrupt());
        }
        r.root_only = true;
        let mut node = root.to_vec();
        node.extend_from_slice(&[0u8; FTS3_NODE_PADDING]);
        // the padding is not part of nNode: remember the length through the vector
        r.a_node = Some(node);
        // nNode == nRoot
        r.n_doclist = 0;
        r.i_current_block = 0;
        r.p_offset_list = None;
        r.root_len_fix(root.len());
    } else {
        r.i_current_block = i_start_leaf - 1;
    }
    Ok(r)
}

impl SegReader {
    fn root_len_fix(&mut self, n: usize) {
        // keep `a_node` exactly nNode bytes long (the zero padding is implied by `b()`)
        if let Some(a) = &mut self.a_node {
            a.truncate(n);
        }
    }

    /// `fts3SegReaderSetEof` (fts3_write.c:~930)
    fn set_eof(&mut self) {
        if !self.root_only {
            // frees aNode
        }
        self.a_node = None;
    }

    /// `fts3SegReaderNext` (fts3_write.c:~870)
    pub(crate) fn next(&mut self, tab: &mut Fts3Table, ctx: &mut dyn VTabHostContext) -> Result<()> {
        let mut p_next: Option<usize>;
        match (self.a_doclist, &self.a_node) {
            (None, _) => p_next = Some(0),
            (Some(o), _) => p_next = Some(o + self.n_doclist),
        }
        if self.a_node.is_none() && self.a_doclist.is_none() {
            // aNode==0 && aDoclist==0: pNext = aNode (NULL)
            p_next = None;
        }
        let n_node = self.node().len();
        if p_next.is_none_or(|p| p >= n_node) {
            if self.is_pending() {
                let (elems, next) = self.pending.as_mut().unwrap();
                self.a_node = None;
                if let Some((term, doclist)) = elems.get(*next) {
                    self.z_term = term.clone();
                    let mut copy = doclist.clone();
                    copy.push(0);
                    self.n_doclist = copy.len();
                    self.a_node = Some(copy);
                    self.a_doclist = Some(0);
                    *next += 1;
                }
                return Ok(());
            }
            self.set_eof();
            if self.i_current_block >= self.i_leaf_end_block {
                return Ok(());
            }
            self.i_current_block += 1;
            let blk = tab.read_block(ctx, self.i_current_block)?;
            self.a_node = Some(blk);
            p_next = Some(0);
        }
        let node = self.a_node.as_deref().unwrap_or(&[]);
        let n_node = node.len();
        let mut pn = p_next.unwrap_or(0);
        let (n_prefix, l) = get_varint32(node, pn);
        pn += l;
        let (n_suffix, l) = get_varint32(node, pn);
        pn += l;
        if n_suffix <= 0 || (n_node as i64 - pn as i64) < n_suffix as i64 || n_prefix as usize > self.z_term.len() {
            return Err(corrupt());
        }
        let (n_prefix, n_suffix) = (n_prefix as usize, n_suffix as usize);
        self.z_term.truncate(n_prefix);
        self.z_term.extend_from_slice(&node[pn..pn + n_suffix]);
        pn += n_suffix;
        let (nd, l) = get_varint32(node, pn);
        pn += l;
        self.n_doclist = nd as usize;
        self.a_doclist = Some(pn);
        self.p_offset_list = None;
        if nd < 0
            || nd as usize > n_node.saturating_sub(pn)
            || b(node, pn + nd as usize - 1) != 0
            || nd == 0
        {
            return Err(corrupt());
        }
        Ok(())
    }

    /// `fts3SegReaderFirstDocid` (fts3_write.c:~1000)
    fn first_docid(&mut self, desc_idx: bool) {
        if desc_idx && self.is_pending() {
            self.i_docid = 0;
            self.n_offset_list = 0;
            let dl = self.doclist().to_vec();
            let mut it: Option<usize> = None;
            let mut eof = false;
            doclist_prev(false, &dl, &mut it, &mut self.i_docid, &mut self.n_offset_list, &mut eof);
            self.p_offset_list = it;
        } else {
            let o = self.a_doclist.unwrap_or(0);
            let (v, n) = get_varint(self.node(), o);
            self.i_docid = v;
            self.p_offset_list = Some(o + n);
        }
    }

    /// `fts3SegReaderNextDocid` (fts3_write.c:~1030). Returns the offset list as
    /// `(start, len)` within `a_node` when asked.
    fn next_docid(&mut self, desc_idx: bool, want: bool) -> Option<(usize, usize)> {
        let mut ret = None;
        let p0 = self.p_offset_list.unwrap_or(0);
        if desc_idx && self.is_pending() {
            if want {
                ret = Some((p0, (self.n_offset_list - 1).max(0) as usize));
            }
            let dl = self.doclist().to_vec();
            let mut it = Some(p0);
            let mut eof = false;
            doclist_prev(false, &dl, &mut it, &mut self.i_docid, &mut self.n_offset_list, &mut eof);
            self.p_offset_list = if eof { None } else { it };
        } else {
            let a = self.a_doclist.unwrap_or(0);
            let end = a + self.n_doclist;
            let node = self.a_node.as_deref().unwrap_or(&[]);
            let mut p = p0;
            let mut c = 0u8;
            while b(node, p) | c != 0 {
                c = b(node, p) & 0x80;
                p += 1;
            }
            p += 1;
            if want {
                ret = Some((p0, p - p0 - 1));
            }
            while p < end && b(node, p) == 0 {
                p += 1;
            }
            if p >= end {
                self.p_offset_list = None;
            } else {
                let (delta, n) = get_varint_u(node, p);
                self.p_offset_list = Some(p + n);
                if desc_idx {
                    self.i_docid = (self.i_docid as u64).wrapping_sub(delta) as i64;
                } else {
                    self.i_docid = (self.i_docid as u64).wrapping_add(delta) as i64;
                }
            }
        }
        ret
    }
}

/// `sqlite3Fts3DoclistNext` (fts3.c:4709)
pub(crate) fn doclist_next(desc_idx: bool, a: &[u8], iter: &mut Option<usize>, docid: &mut i64, eof: &mut bool) {
    match *iter {
        None => {
            let (v, n) = get_varint(a, 0);
            *docid = v;
            *iter = Some(n);
        }
        Some(mut p) => {
            poslist_copy(None, a, &mut p);
            while p < a.len() && a[p] == 0 {
                p += 1;
            }
            if p >= a.len() {
                *eof = true;
            } else {
                let (v, n) = get_varint(a, p);
                p += n;
                *docid = docid.wrapping_add(if desc_idx { v.wrapping_neg() } else { v });
            }
            *iter = Some(p);
        }
    }
}

/// `sqlite3Fts3DoclistPrev` (fts3.c:2850)
pub(crate) fn doclist_prev(
    desc_idx: bool,
    a: &[u8],
    iter: &mut Option<usize>,
    docid: &mut i64,
    n_list: &mut i32,
    eof: &mut bool,
) {
    match *iter {
        None => {
            let mut i_docid = 0i64;
            let mut p_next = 0usize;
            let mut p_docid = 0usize;
            let p_end = a.len();
            let mut i_mul = 1i64;
            while p_docid < p_end {
                let (delta, n) = get_varint(a, p_docid);
                p_docid += n;
                i_docid = i_docid.wrapping_add(i_mul.wrapping_mul(delta));
                p_next = p_docid;
                poslist_copy(None, a, &mut p_docid);
                while p_docid < p_end && a[p_docid] == 0 {
                    p_docid += 1;
                }
                i_mul = if desc_idx { -1 } else { 1 };
            }
            *n_list = (p_end - p_next) as i32;
            *iter = Some(p_next);
            *docid = i_docid;
        }
        Some(mut p) => {
            let i_mul = if desc_idx { -1i64 } else { 1 };
            // fts3GetReverseVarint (fts3.c:127)
            let mut q = p as isize - 2;
            while q >= 0 && b(a, q as usize) & 0x80 != 0 {
                q -= 1;
            }
            q += 1;
            p = q as usize;
            let (delta, _) = get_varint(a, p);
            *docid = docid.wrapping_sub(i_mul.wrapping_mul(delta));
            if p == 0 {
                *eof = true;
            } else {
                let save = p;
                reverse_poslist(a, &mut p);
                *n_list = (save - p) as i32;
            }
            *iter = Some(p);
        }
    }
}

/// `fts3ReversePoslist` (fts3.c:2198)
fn reverse_poslist(a: &[u8], pp: &mut usize) {
    let start = 0usize;
    let mut p = *pp as isize - 2;
    let mut c = 0u8;
    while p > start as isize {
        c = b(a, p as usize);
        p -= 1;
        if c != 0 {
            break;
        }
        c = 0;
    }
    while p > start as isize && ((b(a, p as usize) & 0x80) != 0 || c != 0) {
        c = b(a, p as usize);
        p -= 1;
    }
    let mut pu = p;
    if p > start as isize || (c == 0 && *pp as isize > p + 2) {
        pu = p + 2;
    }
    let mut pu = pu as usize;
    loop {
        let x = b(a, pu);
        pu += 1;
        if x & 0x80 == 0 {
            break;
        }
    }
    *pp = pu;
}

/// `fts3SegReaderCmp` (fts3_write.c:~1170)
fn seg_reader_cmp(l: &SegReader, r: &SegReader) -> i32 {
    let mut rc: i32;
    if l.a_node.is_some() && r.a_node.is_some() {
        let rc2 = l.z_term.len() as i32 - r.z_term.len() as i32;
        let n = l.z_term.len().min(r.z_term.len());
        rc = match l.z_term[..n].cmp(&r.z_term[..n]) {
            std::cmp::Ordering::Less => -1,
            std::cmp::Ordering::Equal => 0,
            std::cmp::Ordering::Greater => 1,
        };
        if rc == 0 {
            rc = rc2;
        }
    } else {
        rc = (l.a_node.is_none() as i32) - (r.a_node.is_none() as i32);
    }
    if rc == 0 {
        rc = r.i_idx - l.i_idx;
    }
    rc
}

fn seg_reader_doclist_cmp(l: &SegReader, r: &SegReader) -> i32 {
    let mut rc = (l.p_offset_list.is_none() as i32) - (r.p_offset_list.is_none() as i32);
    if rc == 0 {
        if l.i_docid == r.i_docid {
            rc = r.i_idx - l.i_idx;
        } else {
            rc = if l.i_docid > r.i_docid { 1 } else { -1 };
        }
    }
    rc
}

fn seg_reader_doclist_cmp_rev(l: &SegReader, r: &SegReader) -> i32 {
    let mut rc = (l.p_offset_list.is_none() as i32) - (r.p_offset_list.is_none() as i32);
    if rc == 0 {
        if l.i_docid == r.i_docid {
            rc = r.i_idx - l.i_idx;
        } else {
            rc = if l.i_docid < r.i_docid { 1 } else { -1 };
        }
    }
    rc
}

/// `fts3SegReaderTermCmp` (fts3_write.c:~1190)
fn seg_reader_term_cmp(seg: &SegReader, term: &[u8]) -> i32 {
    let mut res = 0;
    if seg.a_node.is_some() {
        let n = seg.z_term.len().min(term.len());
        res = match seg.z_term[..n].cmp(&term[..n]) {
            std::cmp::Ordering::Less => -1,
            std::cmp::Ordering::Equal => 0,
            std::cmp::Ordering::Greater => 1,
        };
        if res == 0 {
            res = seg.z_term.len() as i32 - term.len() as i32;
        }
    }
    res
}

/// `fts3SegReaderSort` (fts3_write.c:~1210)
fn seg_reader_sort(segs: &mut [SegReader], n_segment: usize, mut n_suspect: usize, cmp: fn(&SegReader, &SegReader) -> i32) {
    if n_suspect == n_segment {
        n_suspect = n_suspect.saturating_sub(1);
    }
    let mut i = n_suspect as isize - 1;
    while i >= 0 {
        let mut j = i as usize;
        while j + 1 < n_segment {
            if cmp(&segs[j], &segs[j + 1]) < 0 {
                break;
            }
            segs.swap(j, j + 1);
            j += 1;
        }
        i -= 1;
    }
}

/// `sqlite3Fts3SegReaderPending` (fts3_write.c:~1090)
pub(crate) fn seg_reader_pending(tab: &Fts3Table, i_index: usize, term: &[u8], b_prefix: bool) -> Option<SegReader> {
    let hash = &tab.indexes[i_index].pending;
    let elems: Vec<(Vec<u8>, Vec<u8>)> = if b_prefix {
        hash.iter()
            .filter(|(k, _)| term.is_empty() || (k.len() >= term.len() && k[..term.len()] == *term))
            .map(|(k, v)| (k.clone(), v.data.clone()))
            .collect()
    } else {
        match hash.get_key_value(term) {
            Some((k, v)) => vec![(k.clone(), v.data.clone())],
            None => Vec::new(),
        }
    };
    if elems.is_empty() {
        return None;
    }
    Some(SegReader { i_idx: 0x7FFF_FFFF, pending: Some((elems, 0)), ..Default::default() })
}

/// `fts3ScanInteriorNode` (fts3.c:1076)
fn scan_interior_node(
    term: &[u8],
    node: &[u8],
    mut first: Option<&mut i64>,
    mut last: Option<&mut i64>,
) -> Result<()> {
    let mut csr = 0usize;
    let end = node.len();
    let mut buffer: Vec<u8> = Vec::new();
    let mut is_first_term = true;
    let (_, n) = get_varint_u(node, csr);
    csr += n;
    let (child, n) = get_varint_u(node, csr);
    csr += n;
    let mut child = child as i64;
    if csr > end {
        return Err(corrupt());
    }
    while csr < end && (first.is_some() || last.is_some()) {
        let mut n_prefix = 0i32;
        if !is_first_term {
            let (v, n) = get_varint32(node, csr);
            n_prefix = v;
            csr += n;
            if n_prefix as usize > buffer.len() {
                return Err(corrupt());
            }
        }
        is_first_term = false;
        let (n_suffix, n) = get_varint32(node, csr);
        csr += n;
        if n_prefix as usize > csr || n_suffix as usize > end - csr.min(end) || n_suffix == 0 {
            return Err(corrupt());
        }
        buffer.truncate(n_prefix as usize);
        buffer.extend_from_slice(&node[csr..csr + n_suffix as usize]);
        csr += n_suffix as usize;
        let m = buffer.len().min(term.len());
        let cmp = match term[..m].cmp(&buffer[..m]) {
            std::cmp::Ordering::Less => -1,
            std::cmp::Ordering::Equal => 0,
            std::cmp::Ordering::Greater => 1,
        };
        if first.is_some() && (cmp < 0 || (cmp == 0 && buffer.len() > term.len())) {
            if let Some(f) = first.take() {
                *f = child;
            }
        }
        if last.is_some() && cmp < 0 {
            if let Some(l) = last.take() {
                *l = child;
            }
        }
        child += 1;
    }
    if let Some(f) = first {
        *f = child;
    }
    if let Some(l) = last {
        *l = child;
    }
    Ok(())
}

/// `fts3SelectLeaf` (fts3.c:1146)
fn select_leaf(
    tab: &mut Fts3Table,
    ctx: &mut dyn VTabHostContext,
    term: &[u8],
    node: &[u8],
    leaf: Option<&mut i64>,
    leaf2: Option<&mut i64>,
) -> Result<()> {
    let (height, _) = get_varint32(node, 0);
    if height > FTS3_MAX_BTREE_HEIGHT {
        return Err(corrupt());
    }
    let mut leaf = leaf;
    let mut leaf2 = leaf2;
    scan_interior_node(term, node, leaf.as_deref_mut(), leaf2.as_deref_mut())?;
    if height > 1 {
        let mut use_first = leaf.is_some();
        if let (Some(l1), Some(l2)) = (leaf.as_deref_mut(), leaf2.as_deref_mut()) {
            if *l1 != *l2 {
                let blob = tab.read_block(ctx, *l1)?;
                select_leaf(tab, ctx, term, &blob, Some(l1), None)?;
                use_first = false;
            }
        }
        let which = if use_first { leaf.as_deref().copied().unwrap() } else { leaf2.as_deref().copied().unwrap_or_else(|| leaf.as_deref().copied().unwrap_or(0)) };
        let blob = tab.read_block(ctx, which)?;
        let (new_height, _) = get_varint32(&blob, 0);
        if new_height >= height {
            return Err(corrupt());
        }
        select_leaf(tab, ctx, term, &blob, if use_first { leaf } else { None }, leaf2)?;
    }
    Ok(())
}

/// `fts3SegReaderCursor` (fts3.c:1752)
#[allow(clippy::too_many_arguments)]
pub(crate) fn seg_reader_cursor(
    tab: &mut Fts3Table,
    ctx: &mut dyn VTabHostContext,
    langid: i32,
    i_index: usize,
    i_level: i32,
    term: Option<&[u8]>,
    is_prefix: bool,
    is_scan: bool,
    csr: &mut MultiSegReader,
) -> Result<()> {
    if i_level < 0 && tab.i_prev_langid == langid {
        if let Some(seg) = seg_reader_pending(tab, i_index, term.unwrap_or(&[]), is_prefix || is_scan) {
            csr.segs.push(seg);
        }
    }
    if i_level != FTS3_SEGCURSOR_PENDING {
        // sqlite3Fts3AllSegdirs (fts3_write.c:~310)
        let rows = if i_level < 0 {
            tab.query(
                ctx,
                &format!(
                    "SELECT idx, start_block, leaves_end_block, end_block, root FROM {} WHERE level BETWEEN ? AND ?ORDER BY level DESC, idx ASC",
                    tab.tbl("segdir")
                ),
                &[
                    Value::Integer(tab.absolute_level(langid, i_index, 0)),
                    Value::Integer(tab.absolute_level(langid, i_index, FTS3_SEGDIR_MAXLEVEL as i32 - 1)),
                ],
            )?
        } else {
            tab.query(
                ctx,
                &format!(
                    "SELECT idx, start_block, leaves_end_block, end_block, root FROM {} WHERE level = ? ORDER BY idx ASC",
                    tab.tbl("segdir")
                ),
                &[Value::Integer(tab.absolute_level(langid, i_index, i_level))],
            )?
        };
        for row in rows {
            let mut start_block = value_int64(&row[1]);
            let mut leaves_end = value_int64(&row[2]);
            let end_block = value_int64(&row[3]);
            let root: Vec<u8> = match &row[4] {
                Value::Blob(b) | Value::RawText(b) => b.clone(),
                Value::Text(s) => s.as_bytes().to_vec(),
                _ => Vec::new(),
            };
            let has_root = !matches!(row[4], Value::Null);
            if start_block != 0 && term.is_some() && has_root {
                let t = term.unwrap();
                if is_prefix {
                    let mut l1 = start_block;
                    let mut l2 = leaves_end;
                    select_leaf(tab, ctx, t, &root, Some(&mut l1), Some(&mut l2))?;
                    start_block = l1;
                    leaves_end = l2;
                } else {
                    let mut l1 = start_block;
                    select_leaf(tab, ctx, t, &root, Some(&mut l1), None)?;
                    start_block = l1;
                }
                if !is_prefix && !is_scan {
                    leaves_end = start_block;
                }
            }
            let seg = seg_reader_new(
                csr.segs.len() as i32 + 1,
                !is_prefix && !is_scan,
                start_block,
                leaves_end,
                end_block,
                &root,
            )?;
            csr.segs.push(seg);
        }
    }
    Ok(())
}

/// `fts3MsrBufferData`-free port of `fts3SegReaderStart` (fts3_write.c:~1500)
fn seg_reader_start(
    tab: &mut Fts3Table,
    ctx: &mut dyn VTabHostContext,
    csr: &mut MultiSegReader,
    term: Option<&[u8]>,
) -> Result<()> {
    let n_seg = csr.segs.len();
    let mut i = 0;
    while !csr.b_restart && i < csr.segs.len() {
        let mut res;
        loop {
            csr.segs[i].next(tab, ctx)?;
            res = 0;
            if let Some(t) = term {
                res = seg_reader_term_cmp(&csr.segs[i], t);
                if res < 0 {
                    continue;
                }
            }
            break;
        }
        if csr.segs[i].b_lookup && res != 0 {
            csr.segs[i].set_eof();
        }
        i += 1;
    }
    seg_reader_sort(&mut csr.segs, n_seg, n_seg, seg_reader_cmp);
    Ok(())
}

/// `sqlite3Fts3SegReaderStart` (fts3_write.c:1537)
pub(crate) fn seg_reader_start_filter(
    tab: &mut Fts3Table,
    ctx: &mut dyn VTabHostContext,
    csr: &mut MultiSegReader,
    filter: SegFilter,
) -> Result<()> {
    let term = filter.z_term.clone();
    csr.filter = filter;
    seg_reader_start(tab, ctx, csr, term.as_deref())
}

/// `sqlite3Fts3MsrIncrStart` (fts3_write.c:2816). The leaf nodes are read whole: the
/// incremental BLOB reads of `fts3SegReaderIncrRead` (`nPopulate`) are not ported, so every
/// doclist is fully populated.
pub(crate) fn msr_incr_start(
    tab: &mut Fts3Table,
    ctx: &mut dyn VTabHostContext,
    csr: &mut MultiSegReader,
    i_col: i32,
    term: &[u8],
) -> Result<()> {
    let n_segment = csr.segs.len();
    let desc = tab.b_desc_idx;
    let cmp: fn(&SegReader, &SegReader) -> i32 = if desc { seg_reader_doclist_cmp_rev } else { seg_reader_doclist_cmp };
    // Advance each segment iterator until it points to the term zTerm/nTerm.
    seg_reader_start(tab, ctx, csr, Some(term))?;
    // Determine how many of the segments actually point to zTerm/nTerm.
    let mut i = 0;
    while i < n_segment {
        let seg = &csr.segs[i];
        if seg.a_node.is_none() || seg_reader_term_cmp(seg, term) != 0 {
            break;
        }
        i += 1;
    }
    csr.n_advance = i;
    // Advance each of the segments to point to the first docid.
    for j in 0..csr.n_advance {
        csr.segs[j].first_docid(desc);
    }
    seg_reader_sort(&mut csr.segs, i, i, cmp);
    csr.i_col_filter = i_col;
    Ok(())
}

/// One entry returned by [`msr_incr_next`].
pub(crate) struct IncrEntry {
    pub i_docid: i64,
    /// the position list, followed by the bytes that follow it in the node (they stay visible
    /// in C, which hands out a pointer into the node)
    pub list: Vec<u8>,
    /// the list length without the terminator
    pub n_list: usize,
    /// where the list lives in a segment node: `(Fts3SegReader.iIdx, offset in aNode)`, so that
    /// an in-place edit by `fts3EvalNearTrim()` can be written back (`None` for a pending-terms
    /// segment, whose list is copied into `aBuffer`)
    pub src: Option<(i32, usize)>,
}

impl MultiSegReader {
    /// Write `bytes` into the node of the segment `i_idx` at `off` (an in-place edit of a
    /// position list handed out by [`msr_incr_next`]).
    pub(crate) fn poke_node(&mut self, i_idx: i32, off: usize, bytes: &[u8]) {
        if let Some(seg) = self.segs.iter_mut().find(|s| s.i_idx == i_idx)
            && let Some(node) = seg.a_node.as_mut()
        {
            let end = (off + bytes.len()).min(node.len());
            if off < end {
                node[off..end].copy_from_slice(&bytes[..end - off]);
            }
        }
    }
}

/// `sqlite3Fts3MsrIncrNext` (fts3_write.c:2707): the next docid of an incrementally read
/// term, or `None` at the end.
pub(crate) fn msr_incr_next(desc_idx: bool, csr: &mut MultiSegReader) -> Option<IncrEntry> {
    let n_merge = csr.n_advance;
    let cmp: fn(&SegReader, &SegReader) -> i32 = if desc_idx { seg_reader_doclist_cmp_rev } else { seg_reader_doclist_cmp };
    if n_merge == 0 {
        return None;
    }
    loop {
        if csr.segs[0].p_offset_list.is_none() {
            return None;
        }
        let i_docid = csr.segs[0].i_docid;
        let seg_idx = csr.segs[0].i_idx;
        let (ls, ln) = csr.segs[0].next_docid(desc_idx, true).unwrap_or((0, 0));
        // the list as the node holds it (fts3ColumnFilter on a malformed list reads on into
        // the bytes that follow)
        let node_len = csr.segs[0].node().len();
        let mut list: Vec<u8> = csr.segs[0].node().get(ls.min(node_len)..).unwrap_or(&[]).to_vec();
        list.truncate(ln.max(list.len().min(ln + 64)));
        let mut j = 1;
        while j < n_merge && csr.segs[j].p_offset_list.is_some() && csr.segs[j].i_docid == i_docid {
            csr.segs[j].next_docid(desc_idx, false);
            j += 1;
        }
        seg_reader_sort(&mut csr.segs, n_merge, j, cmp);
        let mut n_list = ln;
        let mut src = Some((seg_idx, ls));
        if n_list > 0 && csr.segs[0].is_pending() {
            // fts3MsrBufferData: nList+1 bytes then zero padding
            list.truncate(n_list + 1);
            list.resize(n_list + 1 + FTS3_NODE_PADDING, 0);
            src = None;
        }
        let mut lstart = 0usize;
        if csr.i_col_filter >= 0 {
            let before = list.clone();
            let (s, l) = column_filter(csr.i_col_filter, true, &mut list, 0, n_list);
            lstart = s;
            n_list = l;
            // fts3ColumnFilter(.., bZero=1) zeroes the node's own bytes
            if let Some((idx, off)) = src
                && list != before
            {
                csr.poke_node(idx, off, &list[..ln.min(list.len())]);
            }
        }
        if n_list > 0 {
            let end = (lstart + n_list + 64).min(list.len());
            let out = list.get(lstart..end).unwrap_or(&[]).to_vec();
            return Some(IncrEntry { i_docid, list: out, n_list, src: src.map(|(i, o)| (i, o + lstart)) });
        }
    }
}

/// `sqlite3Fts3MsrIncrRestart` (fts3_write.c:2871)
pub(crate) fn msr_incr_restart(csr: &mut MultiSegReader) {
    csr.n_advance = 0;
    csr.b_restart = true;
    for seg in csr.segs.iter_mut() {
        seg.p_offset_list = None;
        seg.n_offset_list = 0;
        seg.i_docid = 0;
    }
}

/// `sqlite3Fts3SegReaderStep` (fts3_write.c:1684). `Ok(true)` is `SQLITE_ROW`.
pub(crate) fn seg_reader_step(
    tab: &mut Fts3Table,
    ctx: &mut dyn VTabHostContext,
    csr: &mut MultiSegReader,
) -> Result<bool> {
    let flags = csr.filter.flags;
    let is_ignore_empty = flags & FTS3_SEGMENT_IGNORE_EMPTY != 0;
    let is_require_pos = flags & FTS3_SEGMENT_REQUIRE_POS != 0;
    let is_col_filter = flags & FTS3_SEGMENT_COLUMN_FILTER != 0;
    let is_prefix = flags & FTS3_SEGMENT_PREFIX != 0;
    let is_scan = flags & FTS3_SEGMENT_SCAN != 0;
    let is_first = flags & FTS3_SEGMENT_FIRST != 0;
    let n_segment = csr.segs.len();
    let desc = tab.b_desc_idx;
    let cmp: fn(&SegReader, &SegReader) -> i32 = if desc { seg_reader_doclist_cmp_rev } else { seg_reader_doclist_cmp };
    if n_segment == 0 {
        return Ok(false);
    }
    loop {
        for i in 0..csr.n_advance {
            if csr.segs[i].b_lookup {
                csr.segs[i].set_eof();
            } else {
                csr.segs[i].next(tab, ctx)?;
            }
        }
        seg_reader_sort(&mut csr.segs, n_segment, csr.n_advance, seg_reader_cmp);
        csr.n_advance = 0;
        if csr.segs[0].a_node.is_none() {
            break;
        }
        csr.z_term = csr.segs[0].z_term.clone();
        if let Some(ft) = &csr.filter.z_term {
            if !is_scan {
                let nterm = csr.z_term.len();
                if nterm < ft.len() || (!is_prefix && nterm > ft.len()) || csr.z_term[..ft.len()] != ft[..] {
                    break;
                }
            }
        }
        let mut n_merge = 1;
        while n_merge < n_segment
            && csr.segs[n_merge].a_node.is_some()
            && csr.segs[n_merge].z_term == csr.z_term
        {
            n_merge += 1;
        }
        let mut got_row = false;
        if n_merge == 1
            && !is_ignore_empty
            && !is_first
            && (!desc || !csr.segs[0].is_pending())
        {
            csr.a_doclist = csr.segs[0].doclist().to_vec();
            got_row = true;
        } else {
            let mut doclist: Vec<u8> = Vec::new();
            let mut i_prev = 0i64;
            for i in 0..n_merge {
                csr.segs[i].first_docid(desc);
            }
            seg_reader_sort(&mut csr.segs, n_merge, n_merge, cmp);
            while csr.segs[0].p_offset_list.is_some() {
                let i_docid = csr.segs[0].i_docid;
                let ret = csr.segs[0].next_docid(desc, true);
                let (ls, ln) = ret.unwrap_or((0, 0));
                // (the bytes after the list stay visible: fts3ColumnFilter on a malformed list reads
                // into the following bytes and the zeroed node padding)
                let mut list: Vec<u8> = csr.segs[0].node()[ls.min(csr.segs[0].node().len())..].to_vec();
                list.truncate(ln.max(list.len().min(ln + 64)));
                // (the list is read before nextDocid moved on; copied above)
                let mut j = 1;
                while j < n_merge && csr.segs[j].p_offset_list.is_some() && csr.segs[j].i_docid == i_docid {
                    csr.segs[j].next_docid(desc, false);
                    j += 1;
                }
                let mut n_list = ln;
                let mut lstart = 0usize;
                if is_col_filter {
                    let (s, l) = column_filter(csr.filter.i_col, false, &mut list, 0, n_list);
                    lstart = s;
                    n_list = l;
                }
                let Some(list) = list.get(lstart..).filter(|l| l.len() >= n_list) else {
                    return Err(corrupt());
                };
                if !is_ignore_empty || n_list > 0 {
                    let delta;
                    if desc && !doclist.is_empty() {
                        if i_prev <= i_docid {
                            return Err(corrupt());
                        }
                        delta = (i_prev as u64).wrapping_sub(i_docid as u64) as i64;
                    } else {
                        if !doclist.is_empty() && i_prev >= i_docid {
                            return Err(corrupt());
                        }
                        delta = (i_docid as u64).wrapping_sub(i_prev as u64) as i64;
                    }
                    if is_first {
                        let n = first_filter(delta, list, n_list, &mut doclist);
                        if n > 0 {
                            i_prev = i_docid;
                        }
                    } else {
                        put_varint(&mut doclist, delta);
                        i_prev = i_docid;
                        if is_require_pos {
                            doclist.extend_from_slice(&list[..n_list]);
                            doclist.push(0);
                        }
                    }
                }
                seg_reader_sort(&mut csr.segs, n_merge, j, cmp);
            }
            if !doclist.is_empty() {
                csr.a_doclist = doclist;
                got_row = true;
            }
        }
        csr.n_advance = n_merge;
        if got_row {
            return Ok(true);
        }
    }
    Ok(false)
}

// ---- segment writer (fts3_write.c:1254-1620) ------------------------------------------

#[derive(Default)]
struct SegmentNode {
    parent: Option<usize>,
    right: Option<usize>,
    leftmost: usize,
    n_entry: i32,
    z_term: Option<Vec<u8>>,
    data: Vec<u8>,
}

/// `SegmentWriter`
#[derive(Default)]
pub(crate) struct SegmentWriter {
    nodes: Vec<SegmentNode>,
    /// `pTree`: the index of the last node of the lowest level, if any
    tree: Option<usize>,
    i_first: i64,
    i_free: i64,
    z_term: Vec<u8>,
    data: Vec<u8>,
    n_leaf_data: i64,
}

/// `fts3PrefixCompress` (fts3_write.c:1233)
pub(crate) fn prefix_compress(prev: &[u8], next: &[u8]) -> usize {
    let mut n = 0;
    while n < prev.len() && n < next.len() && prev[n] == next[n] {
        n += 1;
    }
    n
}

/// `fts3WriteSegment` (fts3_write.c:1259)
pub(crate) fn write_segment(tab: &Fts3Table, ctx: &mut dyn VTabHostContext, block: i64, z: &[u8]) -> Result<()> {
    tab.exec(
        ctx,
        &format!("REPLACE INTO {}(blockid, block) VALUES(?, ?)", tab.tbl("segments")),
        &[Value::Integer(block), Value::Blob(z.to_vec())],
    )
}

/// `fts3NodeAddTerm` (fts3_write.c:1330). `tree` is `*ppTree`.
fn node_add_term(
    tab: &Fts3Table,
    nodes: &mut Vec<SegmentNode>,
    tree: &mut Option<usize>,
    term: &[u8],
) -> Result<()> {
    if let Some(t) = *tree {
        let n_data = nodes[t].data.len();
        let (n_prefix, n_suffix);
        {
            let nd = &nodes[t];
            n_prefix = prefix_compress(nd.z_term.as_deref().unwrap_or(&[]), term);
            n_suffix = term.len() - n_prefix;
        }
        if n_suffix == 0 && !term.is_empty() && false {
            return Err(corrupt());
        }
        if term.len() <= n_prefix {
            return Err(corrupt());
        }
        let n_req = n_data + varint_len(n_prefix as u64) + varint_len(n_suffix as u64) + n_suffix;
        if n_req as i32 <= tab.n_node_size || nodes[t].z_term.is_none() {
            let nd = &mut nodes[t];
            if nd.z_term.is_some() {
                put_varint(&mut nd.data, n_prefix as i64);
            }
            put_varint(&mut nd.data, n_suffix as i64);
            nd.data.extend_from_slice(&term[n_prefix..]);
            nd.n_entry += 1;
            nd.z_term = Some(term.to_vec());
            return Ok(());
        }
    }
    // a new node
    let mut new = SegmentNode::default();
    // nData = 1 + FTS3_VARINT_MAX: header space
    new.data = vec![0u8; 1 + FTS3_VARINT_MAX];
    let new_idx = nodes.len();
    let rc;
    if let Some(t) = *tree {
        let parent_in = nodes[t].parent;
        nodes.push(new);
        let mut parent = parent_in;
        rc = node_add_term(tab, nodes, &mut parent, term);
        if nodes[t].parent.is_none() {
            nodes[t].parent = parent;
        }
        nodes[t].right = Some(new_idx);
        nodes[new_idx].leftmost = nodes[t].leftmost;
        nodes[new_idx].parent = parent;
    } else {
        new.leftmost = new_idx;
        nodes.push(new);
        let mut nn = Some(new_idx);
        rc = node_add_term(tab, nodes, &mut nn, term);
    }
    *tree = Some(new_idx);
    rc
}

/// `fts3TreeFinishNode` (fts3_write.c:1448)
fn tree_finish_node(nd: &mut SegmentNode, height: i32, left_child: i64) -> usize {
    let start = FTS3_VARINT_MAX - varint_len(left_child as u64);
    nd.data[start] = height as u8;
    let mut tmp = Vec::new();
    put_varint(&mut tmp, left_child);
    nd.data[start + 1..start + 1 + tmp.len()].copy_from_slice(&tmp);
    start
}

/// `fts3NodeWrite` (fts3_write.c:1467). Returns `(iLast, root)`.
fn node_write(
    tab: &Fts3Table,
    ctx: &mut dyn VTabHostContext,
    nodes: &mut Vec<SegmentNode>,
    tree: usize,
    height: i32,
    i_leaf: i64,
    i_free: i64,
) -> Result<(i64, Vec<u8>)> {
    if nodes[tree].parent.is_none() {
        let start = tree_finish_node(&mut nodes[tree], height, i_leaf);
        Ok((i_free - 1, nodes[tree].data[start..].to_vec()))
    } else {
        let mut next_free = i_free;
        let mut next_leaf = i_leaf;
        let mut it = Some(nodes[tree].leftmost);
        while let Some(i) = it {
            let start = tree_finish_node(&mut nodes[i], height, next_leaf);
            let data = nodes[i].data[start..].to_vec();
            write_segment(tab, ctx, next_free, &data)?;
            next_free += 1;
            next_leaf += nodes[i].n_entry as i64 + 1;
            it = nodes[i].right;
        }
        let parent = nodes[tree].parent.unwrap();
        node_write(tab, ctx, nodes, parent, height + 1, i_free, next_free)
    }
}

/// `fts3SegWriterAdd` (fts3_write.c:1514)
pub(crate) fn seg_writer_add(
    tab: &mut Fts3Table,
    ctx: &mut dyn VTabHostContext,
    writer: &mut Option<SegmentWriter>,
    term: &[u8],
    doclist: &[u8],
) -> Result<()> {
    if writer.is_none() {
        let mut w = SegmentWriter::default();
        let rows = tab.query(
            ctx,
            &format!("SELECT coalesce((SELECT max(blockid) FROM {}) + 1, 1)", tab.tbl("segments")),
            &[],
        )?;
        if let Some(r) = rows.first() {
            w.i_free = value_int64(&r[0]);
            w.i_first = w.i_free;
        }
        *writer = Some(w);
    }
    let w = writer.as_mut().unwrap();
    let mut n_data = w.data.len();
    let mut n_prefix = prefix_compress(&w.z_term, term);
    let mut n_suffix = term.len() - n_prefix.min(term.len());
    if term.len() <= n_prefix {
        return Err(corrupt());
    }
    let mut n_req = (varint_len(n_prefix as u64) + varint_len(n_suffix as u64) + n_suffix + varint_len(doclist.len() as u64) + doclist.len()) as i64;
    if n_data > 0 && n_data as i64 + n_req > tab.n_node_size as i64 {
        if w.i_free == i64::MAX {
            return Err(corrupt());
        }
        write_segment(tab, ctx, w.i_free, &w.data)?;
        w.i_free += 1;
        tab.n_leaf_add += 1;
        let mut tree = w.tree;
        node_add_term(tab, &mut w.nodes, &mut tree, &term[..n_prefix + 1])?;
        w.tree = tree;
        n_data = 0;
        w.data.clear();
        w.z_term.clear();
        n_prefix = 0;
        n_suffix = term.len();
        n_req = (1 + varint_len(term.len() as u64) + term.len() + varint_len(doclist.len() as u64) + doclist.len()) as i64;
    }
    let _ = n_data;
    // fts3_write.c:2350 (trunk 8a7ca3d): reject leaf entries larger than i32::MAX.
    if n_req > 0x7FFF_FFFF {
        return Err(corrupt());
    }
    w.n_leaf_data += n_req;
    put_varint(&mut w.data, n_prefix as i64);
    put_varint(&mut w.data, n_suffix as i64);
    w.data.extend_from_slice(&term[n_prefix..]);
    put_varint(&mut w.data, doclist.len() as i64);
    w.data.extend_from_slice(doclist);
    w.z_term = term.to_vec();
    Ok(())
}

/// `fts3WriteSegdir` (fts3_write.c:1290)
#[allow(clippy::too_many_arguments)]
pub(crate) fn write_segdir(
    tab: &Fts3Table,
    ctx: &mut dyn VTabHostContext,
    level: i64,
    idx: i32,
    start_block: i64,
    leaf_end_block: i64,
    end_block: i64,
    n_leaf_data: i64,
    root: &[u8],
) -> Result<()> {
    let end = if n_leaf_data == 0 {
        Value::Integer(end_block)
    } else {
        Value::Text(format!("{end_block} {n_leaf_data}"))
    };
    tab.exec(
        ctx,
        &format!("REPLACE INTO {} VALUES(?,?,?,?,?,?)", tab.tbl("segdir")),
        &[
            Value::Integer(level),
            Value::Integer(idx as i64),
            Value::Integer(start_block),
            Value::Integer(leaf_end_block),
            end,
            Value::Blob(root.to_vec()),
        ],
    )
}

/// `fts3SegWriterFlush` (fts3_write.c:1597)
fn seg_writer_flush(
    tab: &mut Fts3Table,
    ctx: &mut dyn VTabHostContext,
    w: &mut SegmentWriter,
    level: i64,
    idx: i32,
) -> Result<()> {
    let rc;
    if let Some(tree) = w.tree {
        let last_leaf = w.i_free;
        write_segment(tab, ctx, w.i_free, &w.data)?;
        w.i_free += 1;
        let (i_last, root) = node_write(tab, ctx, &mut w.nodes, tree, 1, w.i_first, w.i_free)?;
        rc = write_segdir(tab, ctx, level, idx, w.i_first, last_leaf, i_last, w.n_leaf_data, &root);
    } else {
        rc = write_segdir(tab, ctx, level, idx, 0, 0, 0, w.n_leaf_data, &w.data);
    }
    tab.n_leaf_add += 1;
    rc
}

/// `fts3AllocateSegdirIdx` (fts3_write.c:~590)
fn allocate_segdir_idx(
    tab: &mut Fts3Table,
    ctx: &mut dyn VTabHostContext,
    langid: i32,
    i_index: usize,
    i_level: i32,
) -> Result<i32> {
    let rows = tab.query(
        ctx,
        &format!("SELECT (SELECT max(idx) FROM {} WHERE level = ?) + 1", tab.tbl("segdir")),
        &[Value::Integer(tab.absolute_level(langid, i_index, i_level))],
    )?;
    let i_next = rows.first().map(|r| value_int64(&r[0]) as i32).unwrap_or(0);
    if i_next >= tab.merge_count() {
        match segment_merge(tab, ctx, langid, i_index, i_level) {
            Ok(()) | Err(MergeErr::Done) => {}
            Err(MergeErr::Err(e)) => return Err(e),
        }
        Ok(0)
    } else {
        Ok(i_next)
    }
}

/// `fts3DeleteSegment` (fts3_write.c:1810)
pub(crate) fn delete_segment(tab: &Fts3Table, ctx: &mut dyn VTabHostContext, seg: &SegReader) -> Result<()> {
    if seg.i_start_block != 0 {
        tab.exec(
            ctx,
            &format!("DELETE FROM {} WHERE blockid BETWEEN ? AND ?", tab.tbl("segments")),
            &[Value::Integer(seg.i_start_block), Value::Integer(seg.i_end_block)],
        )?;
    }
    Ok(())
}

/// `fts3DeleteSegdir` (fts3_write.c:1829)
fn delete_segdir(
    tab: &Fts3Table,
    ctx: &mut dyn VTabHostContext,
    langid: i32,
    i_index: usize,
    i_level: i32,
    segs: &[SegReader],
) -> Result<()> {
    for s in segs {
        delete_segment(tab, ctx, s)?;
    }
    if i_level == FTS3_SEGCURSOR_ALL {
        tab.exec(
            ctx,
            &format!("DELETE FROM {} WHERE level BETWEEN ? AND ?", tab.tbl("segdir")),
            &[
                Value::Integer(tab.absolute_level(langid, i_index, 0)),
                Value::Integer(tab.absolute_level(langid, i_index, FTS3_SEGDIR_MAXLEVEL as i32 - 1)),
            ],
        )
    } else {
        tab.exec(
            ctx,
            &format!("DELETE FROM {} WHERE level = ?", tab.tbl("segdir")),
            &[Value::Integer(tab.absolute_level(langid, i_index, i_level))],
        )
    }
}

/// `fts3SegmentMaxLevel` (fts3_write.c:1735)
fn segment_max_level(tab: &Fts3Table, ctx: &mut dyn VTabHostContext, langid: i32, i_index: usize) -> Result<i64> {
    let rows = tab.query(
        ctx,
        &format!("SELECT max(level) FROM {} WHERE level BETWEEN ? AND ?", tab.tbl("segdir")),
        &[
            Value::Integer(tab.absolute_level(langid, i_index, 0)),
            Value::Integer(tab.absolute_level(langid, i_index, FTS3_SEGDIR_MAXLEVEL as i32 - 1)),
        ],
    )?;
    Ok(rows.first().map(|r| value_int64(&r[0])).unwrap_or(0))
}

/// `fts3ReadEndBlockField` (fts3_write.c:1970)
pub(crate) fn read_end_block_field(v: &Value) -> Option<(i64, i64)> {
    let z: Vec<u8> = match v {
        Value::Text(s) => s.as_bytes().to_vec(),
        Value::Integer(i) => i.to_string().into_bytes(),
        Value::Blob(b) | Value::RawText(b) => b.clone(),
        Value::Real(f) => f.to_string().into_bytes(),
        Value::Null => return None,
    };
    let mut i = 0;
    let mut val: u64 = 0;
    while i < z.len() && z[i].is_ascii_digit() {
        val = val.wrapping_mul(10).wrapping_add((z[i] - b'0') as u64);
        i += 1;
    }
    let end_block = val as i64;
    while i < z.len() && z[i] == b' ' {
        i += 1;
    }
    let mut mul = 1i64;
    val = 0;
    if i < z.len() && z[i] == b'-' {
        i += 1;
        mul = -1;
    }
    while i < z.len() && z[i].is_ascii_digit() {
        val = val.wrapping_mul(10).wrapping_add((z[i] - b'0') as u64);
        if val > (1u64 << 48) {
            return Some((end_block, i64::MIN));
        }
        i += 1;
    }
    Some((end_block, (val as i64).wrapping_mul(mul)))
}

/// `fts3PromoteSegments` (fts3_write.c:2010)
pub(crate) fn promote_segments(tab: &mut Fts3Table, ctx: &mut dyn VTabHostContext, abs_level: i64, n_byte: i64) -> Result<()> {
    let i_last = (abs_level / FTS3_SEGDIR_MAXLEVEL + 1) * FTS3_SEGDIR_MAXLEVEL - 1;
    let n_limit = (n_byte * 3) / 2;
    let sel = format!(
        "SELECT level, idx, end_block FROM {} WHERE level BETWEEN ? AND ? ORDER BY level DESC, idx ASC",
        tab.tbl("segdir")
    );
    let rows = tab.query(ctx, &sel, &[Value::Integer(abs_level + 1), Value::Integer(i_last)])?;
    let mut ok = false;
    for r in &rows {
        let n_size = read_end_block_field(&r[2]).map(|x| x.1).unwrap_or(0);
        if n_size <= 0 || n_size > n_limit {
            ok = false;
            break;
        }
        ok = true;
    }
    if ok {
        let rows = tab.query(ctx, &sel, &[Value::Integer(abs_level), Value::Integer(i_last)])?; // (parameter 2 keeps iLast: fts3_write.c:2057)
        let mut i_idx = 0;
        for r in &rows {
            tab.exec(
                ctx,
                &format!("UPDATE OR FAIL {} SET level=-1,idx=? WHERE level=? AND idx=?", tab.tbl("segdir")),
                &[Value::Integer(i_idx), Value::Integer(value_int64(&r[0])), Value::Integer(value_int64(&r[1]))],
            )?;
            i_idx += 1;
        }
        tab.exec(
            ctx,
            &format!("UPDATE OR FAIL {} SET level=? WHERE level=-1", tab.tbl("segdir")),
            &[Value::Integer(abs_level)],
        )?;
    }
    Ok(())
}

/// `fts3SegmentMerge` (fts3_write.c:2077)
pub(crate) fn segment_merge(
    tab: &mut Fts3Table,
    ctx: &mut dyn VTabHostContext,
    langid: i32,
    i_index: usize,
    i_level: i32,
) -> std::result::Result<(), MergeErr> {
    let mut csr = MultiSegReader::default();
    seg_reader_cursor(tab, ctx, langid, i_index, i_level, None, true, false, &mut csr)?;
    if csr.segs.is_empty() {
        return Ok(());
    }
    let mut i_max_level = 0i64;
    if i_level != FTS3_SEGCURSOR_PENDING {
        i_max_level = segment_max_level(tab, ctx, langid, i_index)?;
    }
    let mut i_idx = 0;
    let i_new_level;
    let b_ignore_empty;
    if i_level == FTS3_SEGCURSOR_ALL {
        if csr.segs.len() == 1 && !csr.segs[0].is_pending() {
            return Err(MergeErr::Done);
        }
        i_new_level = i_max_level;
        b_ignore_empty = true;
    } else {
        // fts3_write.c:3305 (trunk a5414f9): prevent infinite recursion on corrupt %_segdir
        if i_level + 1 >= FTS3_SEGDIR_MAXLEVEL as i32 {
            return Err(MergeErr::Err(corrupt()));
        }
        i_new_level = tab.absolute_level(langid, i_index, i_level + 1);
        i_idx = allocate_segdir_idx(tab, ctx, langid, i_index, i_level + 1)?;
        b_ignore_empty = i_level != FTS3_SEGCURSOR_PENDING && i_new_level > i_max_level;
    }
    let filter = SegFilter {
        z_term: None,
        flags: FTS3_SEGMENT_REQUIRE_POS | if b_ignore_empty { FTS3_SEGMENT_IGNORE_EMPTY } else { 0 },
        i_col: 0,
    };
    seg_reader_start_filter(tab, ctx, &mut csr, filter)?;
    let mut writer: Option<SegmentWriter> = None;
    while seg_reader_step(tab, ctx, &mut csr)? {
        let term = csr.z_term.clone();
        let dl = std::mem::take(&mut csr.a_doclist);
        seg_writer_add(tab, ctx, &mut writer, &term, &dl)?;
    }
    if i_level != FTS3_SEGCURSOR_PENDING {
        delete_segdir(tab, ctx, langid, i_index, i_level, &csr.segs)?;
    }
    if let Some(mut w) = writer {
        seg_writer_flush(tab, ctx, &mut w, i_new_level, i_idx)?;
        if i_level == FTS3_SEGCURSOR_PENDING || i_new_level < i_max_level {
            promote_segments(tab, ctx, i_new_level, w.n_leaf_data)?;
        }
    }
    Ok(())
}

/// `fts3DoOptimize` (fts3_write.c:2461). Returns whether some index was already
/// optimal (`bSeenDone`).
pub(crate) fn do_optimize(tab: &mut Fts3Table, ctx: &mut dyn VTabHostContext) -> Result<bool> {
    let mut seen_done = false;
    tab.pending_terms_flush(ctx)?;
    let rows = tab.query(
        ctx,
        &format!("SELECT ? UNION SELECT level / (1024 * ?) FROM {}", tab.tbl("segdir")),
        &[Value::Integer(tab.i_prev_langid as i64), Value::Integer(tab.n_index() as i64)],
    )?;
    for r in rows {
        let langid = value_int64(&r[0]) as i32;
        for i in 0..tab.n_index() {
            match segment_merge(tab, ctx, langid, i, FTS3_SEGCURSOR_ALL) {
                Ok(()) => {}
                Err(MergeErr::Done) => seen_done = true,
                Err(MergeErr::Err(e)) => return Err(e),
            }
        }
    }
    Ok(seen_done)
}
