//! Incremental merge (`ext/fts3/fts3_write.c:3675-5230`): `sqlite3Fts3Incrmerge`, the
//! appendable-segment writer (`IncrmergeWriter`, `NodeWriter`), `NodeReader`, the
//! `%_stat` merge hint, and the `merge=A,B` / `automerge=N` special inserts.
#![forbid(unsafe_code)]

use sqliters_types::{Result, VTabHostContext, Value};

use super::segment::*;
use super::table::*;
use super::util::*;

/// `FTS_MAX_APPENDABLE_HEIGHT` (fts3_write.c:28)
const FTS_MAX_APPENDABLE_HEIGHT: usize = 16;
/// `FTS3_NODE_PADDING`: the blocks of C carry this much zero padding; the port reads past the
/// end as zeros (`b()`), so no buffer is padded.
const _: usize = FTS3_VARINT_MAX * 2;

/// `NodeWriter`: `key` is the last key written to the current block, `block` the image.
#[derive(Default)]
struct NodeWriter {
    i_block: i64,
    key: Vec<u8>,
    block: Vec<u8>,
}

/// `IncrmergeWriter`
#[derive(Default)]
struct IncrmergeWriter {
    n_leaf_est: i64,
    n_work: i64,
    i_abs_level: i64,
    i_idx: i32,
    i_start: i64,
    i_end: i64,
    n_leaf_data: i64,
    b_no_leaf_data: bool,
    nodes: Vec<NodeWriter>,
}

impl IncrmergeWriter {
    fn new() -> Self {
        let mut w = IncrmergeWriter::default();
        w.nodes.resize_with(FTS_MAX_APPENDABLE_HEIGHT, NodeWriter::default);
        w
    }
}

/// `NodeReader` (fts3_write.c:3770). `a_node` is `None` at EOF (`aNode==0`).
struct NodeReader<'a> {
    a_node: Option<&'a [u8]>,
    n_node: usize,
    i_off: usize,
    i_child: i64,
    term: Vec<u8>,
    /// `aDoclist` as an offset into the node, and `nDoclist`
    a_doclist: usize,
    n_doclist: usize,
}

impl<'a> NodeReader<'a> {
    /// `nodeReaderInit` (fts3_write.c:3858)
    fn init(a_node: &'a [u8], n_node: usize) -> Result<Self> {
        let mut r = NodeReader {
            a_node: Some(a_node),
            n_node,
            i_off: 0,
            i_child: 0,
            term: Vec::new(),
            a_doclist: 0,
            n_doclist: 0,
        };
        if b(a_node, 0) != 0 {
            let (c, n) = get_varint(a_node, 1);
            r.i_child = c;
            r.i_off = 1 + n;
            // fts3_write.c:3883 (trunk 2845f9e): truncated internal-node child varint
            if r.i_off > n_node {
                return Err(corrupt());
            }
        } else {
            r.i_off = 1;
        }
        r.next()?;
        Ok(r)
    }

    /// `nodeReaderNext` (fts3_write.c:3813)
    fn next(&mut self) -> Result<()> {
        let node = self.a_node.expect("aNode");
        let b_first = self.term.is_empty();
        if self.i_child != 0 && !b_first {
            self.i_child += 1;
        }
        if self.i_off >= self.n_node {
            self.a_node = None;
        } else {
            let mut n_prefix = 0i32;
            if !b_first {
                let (v, n) = get_varint32(node, self.i_off);
                n_prefix = v;
                self.i_off += n;
            }
            let (n_suffix, n) = get_varint32(node, self.i_off);
            self.i_off += n;
            if n_prefix as i64 > self.term.len() as i64
                || n_suffix as i64 > self.n_node as i64 - self.i_off as i64
                || n_suffix == 0
                || n_prefix < 0
                || n_suffix < 0
            {
                return Err(corrupt());
            }
            let (n_prefix, n_suffix) = (n_prefix as usize, n_suffix as usize);
            self.term.truncate(n_prefix);
            self.term.extend_from_slice(&node[self.i_off..self.i_off + n_suffix]);
            self.i_off += n_suffix;
            if self.i_child == 0 {
                let (nd, n) = get_varint32(node, self.i_off);
                self.i_off += n;
                if (self.n_node as i64 - self.i_off as i64) < nd as i64 {
                    return Err(corrupt());
                }
                self.a_doclist = self.i_off;
                self.n_doclist = nd.max(0) as usize;
                self.i_off += self.n_doclist;
            }
        }
        Ok(())
    }
}

/// `fts3TermCmp` (fts3_write.c:4248)
fn term_cmp(l: &[u8], r: &[u8]) -> i32 {
    let n = l.len().min(r.len());
    let mut res = 0;
    if n > 0 {
        res = match l[..n].cmp(&r[..n]) {
            std::cmp::Ordering::Less => -1,
            std::cmp::Ordering::Equal => 0,
            std::cmp::Ordering::Greater => 1,
        };
    }
    if res == 0 {
        // nLhs - nRhs (both are int in C)
        let d = l.len() as i64 - r.len() as i64;
        return d.clamp(i32::MIN as i64, i32::MAX as i64) as i32;
    }
    res
}

/// `fts3WriteSegment` (fts3_write.c:1946) with a NULL buffer: `sqlite3_bind_blob(.., 0, 0)`
/// binds NULL (the append marker of an appendable segment).
fn write_segment_null(tab: &Fts3Table, ctx: &mut dyn VTabHostContext, block: i64) -> Result<()> {
    tab.exec(
        ctx,
        &format!("REPLACE INTO {}(blockid, block) VALUES(?, ?)", tab.tbl("segments")),
        &[Value::Integer(block), Value::Null],
    )
}

fn value_blob(v: &Value) -> Option<Vec<u8>> {
    match v {
        Value::Null => None,
        other => value_text_bytes(other),
    }
}

/// `fts3IncrmergeCsr` (fts3_write.c:3675)
fn incrmerge_csr(
    p: &mut Fts3Table,
    ctx: &mut dyn VTabHostContext,
    i_abs_level: i64,
    n_seg: i32,
    csr: &mut MultiSegReader,
) -> Result<()> {
    *csr = MultiSegReader::default();
    let rows = p.query(
        ctx,
        &format!(
            "SELECT idx, start_block, leaves_end_block, end_block, root FROM {} WHERE level = ? ORDER BY idx ASC",
            p.tbl("segdir")
        ),
        &[Value::Integer(i_abs_level)],
    )?;
    for (i, row) in rows.iter().enumerate() {
        if i as i64 >= n_seg as i64 {
            break;
        }
        let root = value_blob(&row[4]).unwrap_or_default();
        let seg = seg_reader_new(
            i as i32,
            false,
            value_int64(&row[1]),
            value_int64(&row[2]),
            value_int64(&row[3]),
            &root,
        )?;
        csr.segs.push(seg);
    }
    Ok(())
}

/// `fts3IncrmergePush` (fts3_write.c:3894)
fn incrmerge_push(
    p: &Fts3Table,
    ctx: &mut dyn VTabHostContext,
    w: &mut IncrmergeWriter,
    term: &[u8],
) -> Result<()> {
    let mut i_ptr = w.nodes[0].i_block;
    for i_layer in 1..FTS_MAX_APPENDABLE_HEIGHT {
        let mut i_next_ptr = 0i64;
        let node = &mut w.nodes[i_layer];
        let n_prefix = prefix_compress(&node.key, term);
        let n_suffix = term.len() as i64 - n_prefix as i64;
        if n_suffix <= 0 {
            return Err(corrupt());
        }
        let n_suffix = n_suffix as usize;
        let n_space = varint_len(n_prefix as u64) + varint_len(n_suffix as u64) + n_suffix;
        if node.key.is_empty() || (node.block.len() + n_space) as i64 <= p.n_node_size as i64 {
            if node.block.is_empty() {
                node.block.push(i_layer as u8);
                put_varint(&mut node.block, i_ptr);
            }
            if !node.key.is_empty() {
                put_varint(&mut node.block, n_prefix as i64);
            }
            put_varint(&mut node.block, n_suffix as i64);
            node.block.extend_from_slice(&term[n_prefix..]);
            node.key = term.to_vec();
        } else {
            write_segment(p, ctx, node.i_block, &node.block)?;
            node.block.clear();
            node.block.push(i_layer as u8);
            put_varint(&mut node.block, i_ptr + 1);
            i_next_ptr = node.i_block;
            node.i_block += 1;
            node.key.clear();
        }
        if i_next_ptr == 0 {
            return Ok(());
        }
        i_ptr = i_next_ptr;
    }
    Ok(())
}

/// `fts3AppendToNode` (fts3_write.c:4006)
fn append_to_node(node: &mut Vec<u8>, prev: &mut Vec<u8>, term: &[u8], doclist: Option<&[u8]>) -> Result<()> {
    let b_first = prev.is_empty();
    let n_prefix = prefix_compress(prev, term);
    let n_suffix = term.len() as i64 - n_prefix as i64;
    if n_suffix <= 0 {
        return Err(corrupt());
    }
    *prev = term.to_vec();
    if !b_first {
        put_varint(node, n_prefix as i64);
    }
    put_varint(node, n_suffix);
    node.extend_from_slice(&term[n_prefix..]);
    if let Some(dl) = doclist {
        put_varint(node, dl.len() as i64);
        node.extend_from_slice(dl);
    }
    Ok(())
}

/// `fts3IncrmergeAppend` (fts3_write.c:4051)
fn incrmerge_append(
    p: &Fts3Table,
    ctx: &mut dyn VTabHostContext,
    w: &mut IncrmergeWriter,
    csr: &MultiSegReader,
) -> Result<()> {
    let term = csr.z_term.as_slice();
    let doclist = csr.a_doclist.as_slice();
    let n_term = term.len();
    let n_doclist = doclist.len();
    let n_prefix = prefix_compress(&w.nodes[0].key, term);
    let mut n_suffix = n_term as i64 - n_prefix as i64;
    if n_suffix <= 0 {
        return Err(corrupt());
    }
    let mut n_space = varint_len(n_prefix as u64) as i64
        + varint_len(n_suffix as u64) as i64
        + n_suffix
        + varint_len(n_doclist as u64) as i64
        + n_doclist as i64;
    let leaf_block_n = w.nodes[0].block.len() as i64;
    if leaf_block_n > 0
        && leaf_block_n + n_space > p.n_node_size as i64
        && w.nodes[0].i_block < w.i_start + w.n_leaf_est
    {
        let r = write_segment(p, ctx, w.nodes[0].i_block, &w.nodes[0].block);
        w.n_work += 1;
        r?;
        incrmerge_push(p, ctx, w, &term[..n_prefix + 1])?;
        let leaf = &mut w.nodes[0];
        leaf.i_block += 1;
        leaf.key.clear();
        leaf.block.clear();
        n_suffix = n_term as i64;
        n_space = 1 + varint_len(n_suffix as u64) as i64 + n_suffix + varint_len(n_doclist as u64) as i64 + n_doclist as i64;
    }
    w.n_leaf_data += n_space;
    let leaf = &mut w.nodes[0];
    if leaf.block.is_empty() {
        leaf.block.push(0);
    }
    append_to_node(&mut leaf.block, &mut leaf.key, term, Some(doclist))
}

/// `fts3IncrmergeRelease` (fts3_write.c:4141). Only called when no error is pending.
fn incrmerge_release(p: &Fts3Table, ctx: &mut dyn VTabHostContext, w: &mut IncrmergeWriter) -> Result<()> {
    let mut i_root: i32 = FTS_MAX_APPENDABLE_HEIGHT as i32 - 1;
    while i_root >= 0 {
        if !w.nodes[i_root as usize].block.is_empty() {
            break;
        }
        i_root -= 1;
    }
    if i_root < 0 {
        return Ok(());
    }
    if i_root == 0 {
        let first = w.nodes[0].i_block;
        let blk = &mut w.nodes[1].block;
        blk.clear();
        blk.push(0x01);
        put_varint(blk, first);
        i_root = 1;
    }
    let i_root = i_root as usize;
    for i in 0..i_root {
        let node = &w.nodes[i];
        if !node.block.is_empty() {
            write_segment(p, ctx, node.i_block, &node.block)?;
        }
    }
    write_segdir(
        p,
        ctx,
        w.i_abs_level + 1,
        w.i_idx,
        w.i_start,
        w.nodes[0].i_block,
        w.i_end,
        if !w.b_no_leaf_data { w.n_leaf_data } else { 0 },
        &w.nodes[i_root].block,
    )
}

/// `fts3IsAppendable` (fts3_write.c:4287)
fn is_appendable(p: &Fts3Table, ctx: &mut dyn VTabHostContext, i_end: i64) -> Result<bool> {
    let rows = p.query(
        ctx,
        &format!("SELECT 1 FROM {} WHERE blockid=? AND block IS NULL", p.tbl("segments")),
        &[Value::Integer(i_end)],
    )?;
    Ok(!rows.is_empty())
}

/// `fts3IncrmergeLoad` (fts3_write.c:4292)
fn incrmerge_load(
    p: &mut Fts3Table,
    ctx: &mut dyn VTabHostContext,
    i_abs_level: i64,
    i_idx: i32,
    key: &[u8],
    w: &mut IncrmergeWriter,
) -> Result<()> {
    let rows = p.query(
        ctx,
        &format!(
            "SELECT idx, start_block, leaves_end_block, end_block, root FROM {} WHERE level = ? AND idx = ?",
            p.tbl("segdir")
        ),
        &[Value::Integer(i_abs_level + 1), Value::Integer(i_idx as i64)],
    )?;
    let Some(row) = rows.first() else {
        return Ok(());
    };
    let i_start = value_int64(&row[1]);
    let i_leaf_end = value_int64(&row[2]);
    let (i_end, n_leaf_data) = read_end_block_field(&row[3]).unwrap_or((0, 0));
    w.n_leaf_data = n_leaf_data;
    if w.n_leaf_data == i64::MIN {
        w.n_leaf_data = 0;
        return Err(corrupt());
    }
    if w.n_leaf_data < 0 {
        w.n_leaf_data = -w.n_leaf_data;
    }
    w.b_no_leaf_data = w.n_leaf_data == 0;
    let a_root = match value_blob(&row[4]) {
        Some(r) if !r.is_empty() => r,
        // sqlite3_column_blob() of an empty blob is NULL in C: nRoot==0 -> corrupt
        _ => return Err(corrupt()),
    };
    let n_root = a_root.len();

    let mut b_appendable = is_appendable(p, ctx, i_end)?;
    if b_appendable {
        let leaf = p.read_block(ctx, i_leaf_end)?;
        let mut reader = NodeReader::init(&leaf, leaf.len())?;
        while reader.a_node.is_some() {
            reader.next()?;
        }
        if term_cmp(key, &reader.term) <= 0 {
            b_appendable = false;
        }
    }

    if b_appendable {
        let n_height = a_root[0] as i32;
        if n_height < 1 || n_height as usize >= FTS_MAX_APPENDABLE_HEIGHT {
            return Err(corrupt());
        }
        if i_start < 0 || i_end < i_start || i_end == i64::MAX {
            return Err(corrupt());
        }
        let n_height = n_height as usize;
        w.n_leaf_est = ((i_end - i_start) + 1) / FTS_MAX_APPENDABLE_HEIGHT as i64;
        w.i_start = i_start;
        w.i_end = i_end;
        w.i_abs_level = i_abs_level;
        w.i_idx = i_idx;
        for i in (n_height + 1)..FTS_MAX_APPENDABLE_HEIGHT {
            w.nodes[i].i_block = w.i_start + i as i64 * w.n_leaf_est;
        }
        w.nodes[n_height].i_block = w.i_start + w.n_leaf_est * n_height as i64;
        w.nodes[n_height].block = a_root;
        let _ = n_root;

        for i in (0..=n_height).rev() {
            let (term, child) = {
                let blk = &w.nodes[i].block;
                let mut reader = NodeReader::init(blk, blk.len())?;
                while reader.a_node.is_some() {
                    reader.next()?;
                }
                (reader.term, reader.i_child)
            };
            w.nodes[i].key = term;
            if i > 0 {
                let node = &mut w.nodes[i - 1];
                node.i_block = child;
                node.block = p.read_block(ctx, child)?;
            }
        }
    }
    Ok(())
}

/// `fts3IncrmergeOutputIdx` (fts3_write.c:4458)
fn incrmerge_output_idx(p: &Fts3Table, ctx: &mut dyn VTabHostContext, i_abs_level: i64) -> Result<i32> {
    let rows = p.query(
        ctx,
        &format!("SELECT (SELECT max(idx) FROM {} WHERE level = ?) + 1", p.tbl("segdir")),
        &[Value::Integer(i_abs_level + 1)],
    )?;
    Ok(rows.first().map(|r| value_int64(&r[0]) as i32).unwrap_or(0))
}

/// `fts3IncrmergeWriter` (fts3_write.c:4503)
fn incrmerge_writer(
    p: &Fts3Table,
    ctx: &mut dyn VTabHostContext,
    i_abs_level: i64,
    i_idx: i32,
    n_segment: usize,
    w: &mut IncrmergeWriter,
) -> Result<()> {
    let rows = p.query(
        ctx,
        &format!(
            "SELECT 2 * total(1 + leaves_end_block - start_block)   FROM (SELECT * FROM {} WHERE level = ? ORDER BY idx ASC LIMIT ?  )",
            p.tbl("segdir")
        ),
        &[Value::Integer(i_abs_level), Value::Integer(n_segment as i64)],
    )?;
    let mut n_leaf_est = 0i64;
    if let Some(r) = rows.first() {
        n_leaf_est = value_int64(&r[0]);
    }
    let rows = p.query(
        ctx,
        &format!("SELECT coalesce((SELECT max(blockid) FROM {}) + 1, 1)", p.tbl("segments")),
        &[],
    )?;
    if let Some(r) = rows.first() {
        w.i_start = value_int64(&r[0]);
        w.i_end = w.i_start.wrapping_sub(1);
        w.i_end = w.i_end.wrapping_add(n_leaf_est.wrapping_mul(FTS_MAX_APPENDABLE_HEIGHT as i64));
    }
    write_segment_null(p, ctx, w.i_end)?;
    w.i_abs_level = i_abs_level;
    w.n_leaf_est = n_leaf_est;
    w.i_idx = i_idx;
    for i in 0..FTS_MAX_APPENDABLE_HEIGHT {
        w.nodes[i].i_block = w.i_start.wrapping_add(i as i64 * w.n_leaf_est);
    }
    Ok(())
}

/// `fts3RemoveSegdirEntry` (fts3_write.c:4592)
fn remove_segdir_entry(p: &Fts3Table, ctx: &mut dyn VTabHostContext, i_abs_level: i64, i_idx: i32) -> Result<()> {
    p.exec(
        ctx,
        &format!("DELETE FROM {} WHERE level = ? AND idx = ?", p.tbl("segdir")),
        &[Value::Integer(i_abs_level), Value::Integer(i_idx as i64)],
    )
}

/// `fts3RepackSegdirLevel` (fts3_write.c:4619)
fn repack_segdir_level(p: &mut Fts3Table, ctx: &mut dyn VTabHostContext, i_abs_level: i64) -> Result<()> {
    let rows = p.query(
        ctx,
        &format!("SELECT idx FROM {} WHERE level=? ORDER BY 1 ASC", p.tbl("segdir")),
        &[Value::Integer(i_abs_level)],
    )?;
    let a_idx: Vec<i64> = rows.iter().map(|r| value_int64(&r[0]) as i32 as i64).collect();
    p.b_ignore_savepoint = true;
    let mut rc = Ok(());
    for (i, &idx) in a_idx.iter().enumerate() {
        if idx != i as i64 {
            rc = p.exec(
                ctx,
                &format!("UPDATE {} SET idx = ? WHERE level=? AND idx=?", p.tbl("segdir")),
                &[Value::Integer(i as i64), Value::Integer(i_abs_level), Value::Integer(idx)],
            );
            if rc.is_err() {
                break;
            }
        }
    }
    p.b_ignore_savepoint = false;
    rc
}

/// `fts3StartNode` (fts3_write.c:4673)
fn start_node(node: &mut Vec<u8>, i_height: u8, i_child: i64) {
    node.clear();
    node.push(i_height);
    if i_child != 0 {
        put_varint(node, i_child);
    }
}

/// `fts3TruncateNode` (fts3_write.c:4690)
fn truncate_node(a_node: &[u8], new: &mut Vec<u8>, term: &[u8], i_block: &mut i64) -> Result<()> {
    if a_node.is_empty() {
        return Err(corrupt());
    }
    let b_leaf = a_node[0] == 0;
    new.clear();
    let mut prev: Vec<u8> = Vec::new();
    let mut r = NodeReader::init(a_node, a_node.len())?;
    while r.a_node.is_some() {
        if new.is_empty() {
            let res = term_cmp(&r.term, term);
            if res < 0 || (!b_leaf && res == 0) {
                r.next()?;
                continue;
            }
            start_node(new, a_node[0], r.i_child);
            *i_block = r.i_child;
        }
        // aDoclist is set only for leaf entries (iChild==0)
        let doclist = if r.i_child == 0 { Some(&a_node[r.a_doclist..r.a_doclist + r.n_doclist]) } else { None };
        append_to_node(new, &mut prev, &r.term, doclist)?;
        r.next()?;
    }
    if new.is_empty() {
        start_node(new, a_node[0], r.i_child);
        *i_block = r.i_child;
    }
    Ok(())
}

/// `fts3TruncateSegment` (fts3_write.c:4750)
fn truncate_segment(
    p: &mut Fts3Table,
    ctx: &mut dyn VTabHostContext,
    i_abs_level: i64,
    i_idx: i32,
    term: &[u8],
) -> Result<()> {
    let mut root: Vec<u8> = Vec::new();
    let mut block: Vec<u8> = Vec::new();
    let mut i_height = 0i32;
    let mut i_block = 0i64;
    let mut i_new_start = 0i64;
    let mut i_old_start = 0i64;
    let rows = p.query(
        ctx,
        &format!(
            "SELECT idx, start_block, leaves_end_block, end_block, root FROM {} WHERE level = ? AND idx = ?",
            p.tbl("segdir")
        ),
        &[Value::Integer(i_abs_level), Value::Integer(i_idx as i64)],
    )?;
    if let Some(row) = rows.first() {
        let a_root = value_blob(&row[4]).unwrap_or_default();
        i_old_start = value_int64(&row[1]);
        truncate_node(&a_root, &mut root, term, &mut i_block)?;
        let (h, _) = get_varint32(&a_root, 0);
        i_height = h;
    }
    while i_block != 0 {
        i_new_start = i_block;
        let a_block = p.read_block(ctx, i_block)?;
        truncate_node(&a_block, &mut block, term, &mut i_block)?;
        // fts3_write.c:4771 (trunk f2fdd38): each descent must strictly decrease b-tree height
        // by 1; otherwise a corrupt segment b-tree could loop forever.
        let (i_new, _) = get_varint32(&a_block, 0);
        if i_new != i_height - 1 {
            return Err(corrupt());
        }
        write_segment(p, ctx, i_new_start, &block)?;
        i_height = i_new;
    }
    if i_new_start != 0 {
        p.exec(
            ctx,
            &format!("DELETE FROM {} WHERE blockid BETWEEN ? AND ?", p.tbl("segments")),
            &[Value::Integer(i_old_start), Value::Integer(i_new_start - 1)],
        )?;
    }
    p.exec(
        ctx,
        &format!("UPDATE {} SET start_block = ?, root = ?WHERE level = ? AND idx = ?", p.tbl("segdir")),
        &[
            Value::Integer(i_new_start),
            if rows.is_empty() { Value::Null } else { Value::Blob(root) },
            Value::Integer(i_abs_level),
            Value::Integer(i_idx as i64),
        ],
    )
}

/// `fts3IncrmergeChomp` (fts3_write.c:4811). Returns the number of segments not deleted
/// together with the result (`*pnRem` is assigned also on error).
fn incrmerge_chomp(
    p: &mut Fts3Table,
    ctx: &mut dyn VTabHostContext,
    i_abs_level: i64,
    csr: &MultiSegReader,
) -> (i32, Result<()>) {
    let mut n_rem = 0i32;
    let mut rc: Result<()> = Ok(());
    let n_seg = csr.segs.len();
    for i in (0..n_seg).rev() {
        let seg = match csr.segs.iter().find(|s| s.i_idx == i as i32) {
            Some(s) => s,
            None => break,
        };
        if seg.a_node.is_none() {
            rc = delete_segment(p, ctx, seg).and_then(|_| remove_segdir_entry(p, ctx, i_abs_level, seg.i_idx));
        } else {
            rc = truncate_segment(p, ctx, i_abs_level, seg.i_idx, &seg.z_term);
            n_rem += 1;
        }
        if rc.is_err() {
            break;
        }
    }
    if rc.is_ok() && n_rem as usize != n_seg {
        rc = repack_segdir_level(p, ctx, i_abs_level);
    }
    (n_rem, rc)
}

/// `fts3IncrmergeHintLoad` (fts3_write.c:4886)
fn hint_load(p: &Fts3Table, ctx: &mut dyn VTabHostContext) -> Result<Vec<u8>> {
    let rows = p.query(
        ctx,
        &format!("SELECT value FROM {} WHERE id=?", p.tbl("stat")),
        &[Value::Integer(FTS_STAT_INCRMERGEHINT)],
    )?;
    Ok(rows.first().and_then(|r| value_blob(&r[0])).unwrap_or_default())
}

/// `fts3IncrmergeHintStore` (fts3_write.c:4862)
fn hint_store(p: &Fts3Table, ctx: &mut dyn VTabHostContext, hint: &[u8]) -> Result<()> {
    p.exec(
        ctx,
        &format!("REPLACE INTO {} VALUES(?,?)", p.tbl("stat")),
        &[Value::Integer(FTS_STAT_INCRMERGEHINT), Value::Blob(hint.to_vec())],
    )
}

/// `fts3IncrmergeHintPush` (fts3_write.c:4922)
fn hint_push(hint: &mut Vec<u8>, i_abs_level: i64, n_input: i32) {
    put_varint(hint, i_abs_level);
    put_varint(hint, n_input as i64);
}

/// `fts3IncrmergeHintPop` (fts3_write.c:4943)
fn hint_pop(hint: &mut Vec<u8>) -> Result<(i64, i32)> {
    let n_hint = hint.len();
    let mut i = n_hint - 1;
    if hint[i] & 0x80 != 0 {
        return Err(corrupt());
    }
    while i > 0 && hint[i - 1] & 0x80 != 0 {
        i -= 1;
    }
    if i == 0 {
        return Err(corrupt());
    }
    i -= 1;
    while i > 0 && hint[i - 1] & 0x80 != 0 {
        i -= 1;
    }
    let (lvl, n) = get_varint(hint, i);
    let mut j = i + n;
    let (n_in, n2) = get_varint32(hint, j);
    j += n2;
    hint.truncate(i);
    if j != n_hint {
        return Err(corrupt());
    }
    Ok((lvl, n_in))
}

/// `fts3SegmentIsMaxLevel` (fts3_write.c:2525)
fn segment_is_max_level(p: &Fts3Table, ctx: &mut dyn VTabHostContext, i_abs_level: i64) -> Result<bool> {
    let rows = p.query(
        ctx,
        &format!("SELECT max(level) FROM {} WHERE level BETWEEN ? AND ?", p.tbl("segdir")),
        &[
            Value::Integer(i_abs_level + 1),
            Value::Integer((((i_abs_level as u64) / FTS3_SEGDIR_MAXLEVEL as u64) + 1).wrapping_mul(FTS3_SEGDIR_MAXLEVEL as u64) as i64),
        ],
    )?;
    Ok(rows.first().map(|r| matches!(r[0], Value::Null)).unwrap_or(false))
}

/// `sqlite3Fts3Incrmerge` (fts3_write.c:4973)
pub(crate) fn incrmerge(p: &mut Fts3Table, ctx: &mut dyn VTabHostContext, n_merge: i32, n_min: i32) -> Result<()> {
    let mut n_rem = n_merge as i64;
    let mut hint = hint_load(p, ctx)?;
    let mut b_dirty_hint = false;
    let mut i_abs_level = 0i64;
    let n_mod: i64 = FTS3_SEGDIR_MAXLEVEL * p.n_index() as i64;

    while n_rem > 0 {
        let mut b_use_hint = false;
        let mut n_seg: i32;

        let rows = p.query(
            ctx,
            &format!(
                "SELECT level, count(*) AS cnt FROM {}   GROUP BY level HAVING cnt>=?  ORDER BY (level % 1024) ASC, 2 DESC LIMIT 1",
                p.tbl("segdir")
            ),
            &[Value::Integer(n_min.max(2) as i64)],
        )?;
        if let Some(r) = rows.first() {
            i_abs_level = value_int64(&r[0]);
            n_seg = value_int64(&r[1]) as i32;
        } else {
            n_seg = -1;
        }

        if !hint.is_empty() {
            let saved = hint.clone();
            let (i_hint_abs_level, n_hint_seg) = hint_pop(&mut hint)?;
            if n_seg < 0 || (i_abs_level % n_mod) >= (i_hint_abs_level % n_mod) {
                i_abs_level = i_hint_abs_level;
                n_seg = n_min.max(n_seg).min(n_hint_seg);
                b_use_hint = true;
                b_dirty_hint = true;
            } else {
                // undo the pop: the entry stays in the hint
                hint = saved;
            }
        }

        if n_seg <= 0 {
            break;
        }

        // fts3_write.c:5085 (trunk a5414f9): reject output level crossing into next index
        if i_abs_level < 0
            || i_abs_level > (n_mod << 32)
            || (i_abs_level % FTS3_SEGDIR_MAXLEVEL) == FTS3_SEGDIR_MAXLEVEL - 1
        {
            return Err(corrupt());
        }

        let mut flags = FTS3_SEGMENT_REQUIRE_POS;
        let i_idx = incrmerge_output_idx(p, ctx, i_abs_level)?;
        if i_idx == 0 || (b_use_hint && i_idx == 1) {
            let b_ignore = segment_is_max_level(p, ctx, i_abs_level + 1)?;
            if b_ignore {
                flags |= FTS3_SEGMENT_IGNORE_EMPTY;
            }
        }

        let mut csr = MultiSegReader::default();
        incrmerge_csr(p, ctx, i_abs_level, n_seg, &mut csr)?;
        if csr.segs.len() as i64 == n_seg as i64 {
            let mut w = IncrmergeWriter::new();
            seg_reader_start_filter(p, ctx, &mut csr, SegFilter { z_term: None, flags, i_col: 0 })?;
            let mut b_empty = false;
            let mut more = seg_reader_step(p, ctx, &mut csr)?;
            if !more {
                b_empty = true;
            }
            let r: Result<()> = (|| {
                if b_use_hint && i_idx > 0 {
                    let key = csr.z_term.clone();
                    incrmerge_load(p, ctx, i_abs_level, i_idx - 1, &key, &mut w)?;
                } else {
                    incrmerge_writer(p, ctx, i_abs_level, i_idx, csr.segs.len(), &mut w)?;
                }
                if w.n_leaf_est != 0 {
                    // fts3LogMerge() is empty unless FTS3_LOG_MERGES is defined
                    if !b_empty {
                        loop {
                            incrmerge_append(p, ctx, &mut w, &csr)?;
                            more = seg_reader_step(p, ctx, &mut csr)?;
                            if w.n_work >= n_rem && more {
                                more = false;
                                // rc = SQLITE_OK: leave the loop
                                break;
                            }
                            if !more {
                                break;
                            }
                        }
                    }
                    n_rem -= 1 + w.n_work;
                    let (rem, rc) = incrmerge_chomp(p, ctx, i_abs_level, &csr);
                    n_seg = rem;
                    rc?;
                    if n_seg != 0 {
                        b_dirty_hint = true;
                        hint_push(&mut hint, i_abs_level, n_seg);
                    }
                }
                Ok(())
            })();
            if n_seg != 0 {
                w.n_leaf_data = -w.n_leaf_data;
            }
            let rel = if r.is_ok() { incrmerge_release(p, ctx, &mut w) } else { Ok(()) };
            if n_seg == 0 && !w.b_no_leaf_data {
                // the result of fts3PromoteSegments() is ignored in C
                let _ = promote_segments(p, ctx, i_abs_level + 1, w.n_leaf_data);
            }
            r?;
            rel?;
        }
    }

    if b_dirty_hint {
        hint_store(p, ctx, &hint)?;
    }
    Ok(())
}

/// `fts3Getint` (fts3_write.c:5148): parses the leading digits of `z`, returns the value and
/// the rest.
fn getint(z: &[u8]) -> (i32, &[u8]) {
    let mut i = 0i32;
    let mut k = 0;
    while k < z.len() && z[k].is_ascii_digit() && i < 214748363 {
        i = 10 * i + (z[k] - b'0') as i32;
        k += 1;
    }
    (i, &z[k..])
}

/// `fts3DoIncrmerge` (fts3_write.c:5166)
pub(crate) fn do_incrmerge(p: &mut Fts3Table, ctx: &mut dyn VTabHostContext, param: &[u8]) -> Result<()> {
    let mut n_min = p.merge_count() / 2;
    let (n_merge, mut z) = getint(param);
    if z.len() > 1 && z[0] == b',' {
        let (m, rest) = getint(&z[1..]);
        n_min = m;
        z = rest;
    }
    if !z.is_empty() || n_min < 2 {
        return Err(super::err("SQL logic error"));
    }
    if p.b_has_stat == 0 {
        create_stat_table(p, ctx)?;
    }
    incrmerge(p, ctx, n_merge, n_min)
}

/// `sqlite3Fts3CreateStatTable` (fts3.c:679)
pub(crate) fn create_stat_table(p: &mut Fts3Table, ctx: &mut dyn VTabHostContext) -> Result<()> {
    p.exec(
        ctx,
        &format!("CREATE TABLE IF NOT EXISTS {}(id INTEGER PRIMARY KEY, value BLOB);", p.tbl("stat")),
        &[],
    )?;
    p.b_has_stat = 1;
    Ok(())
}

/// `fts3DoAutoincrmerge` (fts3_write.c:5209)
pub(crate) fn do_autoincrmerge(p: &mut Fts3Table, ctx: &mut dyn VTabHostContext, param: &[u8]) -> Result<()> {
    p.n_autoincrmerge = getint(param).0;
    if p.n_autoincrmerge == 1 || p.n_autoincrmerge > p.merge_count() {
        p.n_autoincrmerge = 8;
    }
    if p.b_has_stat == 0 {
        create_stat_table(p, ctx)?;
    }
    p.exec(
        ctx,
        &format!("REPLACE INTO {} VALUES(?,?)", p.tbl("stat")),
        &[Value::Integer(FTS_STAT_AUTOINCRMERGE), Value::Integer(p.n_autoincrmerge as i64)],
    )
}

/// The auto-merge part of `fts3SyncMethod` (fts3.c:3614).
pub(crate) fn sync_automerge(p: &mut Fts3Table, ctx: &mut dyn VTabHostContext) -> Result<()> {
    const N_MIN_MERGE: u32 = 64;
    if p.n_leaf_add > N_MIN_MERGE / 16 && p.n_autoincrmerge != 0 && p.n_autoincrmerge != 0xff {
        let rows = p.query(ctx, &format!("SELECT max( level % 1024 ) FROM {}", p.tbl("segdir")), &[])?;
        let mx_level = rows.first().map(|r| value_int64(&r[0]) as i32).unwrap_or(0);
        let mut a = (p.n_leaf_add as i32).wrapping_mul(mx_level);
        a = a.wrapping_add(a / 2);
        if a > N_MIN_MERGE as i32 {
            incrmerge(p, ctx, a, p.n_autoincrmerge)?;
        }
    }
    Ok(())
}
