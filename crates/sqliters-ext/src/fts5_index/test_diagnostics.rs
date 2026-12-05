//! Text output of the SQLite test fixture's `fts5_decode` functions.

use std::fmt::Write;

use super::{
    FTS5_AVERAGES_ROWID, FTS5_DATA_DLI_B, FTS5_DATA_HEIGHT_B, FTS5_DATA_PAGE_B, Result, corrupt,
    get_varint, get_varint32, structure_decode,
};

pub(crate) fn describe_record(rowid: i64, blob: &[u8], detail_none: bool) -> Result<String> {
    let page = rowid & ((1 << FTS5_DATA_PAGE_B) - 1);
    let height = (rowid >> FTS5_DATA_PAGE_B) & ((1 << FTS5_DATA_HEIGHT_B) - 1);
    let flags = rowid >> (FTS5_DATA_PAGE_B + FTS5_DATA_HEIGHT_B);
    let dlidx = flags & 1 != 0;
    let segment = (flags >> FTS5_DATA_DLI_B) & 0xffff;
    let tombstone = flags >> (16 + FTS5_DATA_DLI_B) & 1 != 0;

    let mut out = if segment == 0 {
        if rowid == FTS5_AVERAGES_ROWID {
            "{averages} ".to_owned()
        } else {
            "{structure}".to_owned()
        }
    } else {
        let index_label = if dlidx { "dlidx " } else { "" };
        let tombstone_label = if tombstone { "tombstone " } else { "" };
        format!("{{{index_label}{tombstone_label}segid={segment} h={height} pgno={page}}}")
    };
    if dlidx {
        describe_dlidx(&mut out, blob)?;
    } else if tombstone {
        describe_tombstones(&mut out, blob)?;
    } else if segment != 0 {
        if blob.len() < 4 && !detail_none {
            return Ok("corrupt".to_owned());
        }
        describe_leaf(&mut out, blob, detail_none)?;
    } else if rowid == FTS5_AVERAGES_ROWID {
        let mut input = blob;
        let mut separator = "";
        while !input.is_empty() {
            let value = varint(&mut input)?;
            let _ = write!(out, "{separator}{}", value as i32);
            separator = " ";
        }
    } else {
        let (_, structure) = structure_decode(blob)?;
        for (i, level) in structure.a_level.iter().enumerate() {
            let _ = write!(
                out,
                " {{lvl={i} nMerge={} nSeg={}",
                level.n_merge,
                level.a_seg.len()
            );
            for segment in &level.a_seg {
                let _ = write!(
                    out,
                    " {{id={} leaves={}..{}",
                    segment.i_segid, segment.pgno_first, segment.pgno_last
                );
                if segment.i_origin1 != 0 {
                    let _ = write!(
                        out,
                        " origin={}..{}",
                        segment.i_origin1 as i64, segment.i_origin2 as i64
                    );
                }
                out.push('}');
            }
            out.push('}');
        }
    }
    Ok(out)
}

fn varint(input: &mut &[u8]) -> Result<u64> {
    let (value, size) = get_varint(input, 0);
    *input = input.get(size..).ok_or_else(corrupt)?;
    Ok(value)
}

fn varint32(input: &mut &[u8]) -> Result<usize> {
    Ok((varint(input)? & 0x7fff_ffff) as usize)
}

/// `fts5DlidxLvlNext` over the record as fts5_decode passes it: the first entry is read
/// through the zero padding, each later one starts at a non-zero byte inside the record.
fn describe_dlidx(out: &mut String, blob: &[u8]) -> Result<()> {
    let (first_page, n1) = get_varint32(blob, 1);
    let (first_rowid, n2) = get_varint(blob, 1 + n1);
    let mut page = first_page;
    let mut rowid = first_rowid as i64;
    let mut off = 1 + n1 + n2;
    let _ = write!(out, " {page}({rowid})");
    loop {
        let mut i = off;
        while i < blob.len() && blob[i] == 0 {
            i += 1;
        }
        if i >= blob.len() {
            break;
        }
        page = super::add_pgno(page, (i - off) as i32 + 1);
        let (delta, n) = get_varint(blob, i);
        rowid = rowid.wrapping_add(delta as i64);
        off = i + n;
        let _ = write!(out, " {page}({rowid})");
    }
    Ok(())
}

fn describe_tombstones(out: &mut String, blob: &[u8]) -> Result<()> {
    let Some((header, entries)) = blob.split_first_chunk::<8>() else {
        return Err(corrupt());
    };
    let count = i32::from_be_bytes(header[4..8].try_into().unwrap());
    let _ = write!(out, " nElem={count}");
    if header[1] != 0 {
        out.push_str(" 0");
    }
    let size = if header[0] == 4 { 4 } else { 8 };
    for entry in entries.chunks_exact(size) {
        let rowid = match entry.try_into() {
            Ok(bytes) => i64::from_be_bytes(bytes),
            Err(_) => i64::from(u32::from_be_bytes(entry.try_into().unwrap())),
        };
        if rowid != 0 {
            let _ = write!(out, " {rowid}");
        }
    }
    Ok(())
}

fn describe_leaf(out: &mut String, blob: &[u8], detail_none: bool) -> Result<()> {
    let header = blob.first_chunk::<4>().ok_or_else(corrupt)?;
    let leaf_end = usize::from(u16::from_be_bytes([header[2], header[3]]));
    let mut page_index = blob.get(leaf_end..).ok_or_else(corrupt)?;
    let mut term_offset = if page_index.is_empty() {
        leaf_end
    } else {
        varint32(&mut page_index)?
    };
    if term_offset < 4 || term_offset > leaf_end {
        return Err(corrupt());
    }
    if detail_none {
        describe_rowids(out, &blob[4..term_offset])?;
    } else {
        let continuation = usize::from(u16::from_be_bytes([header[0], header[1]]));
        let rowids_start = if continuation == 0 {
            term_offset
        } else {
            continuation
        };
        let position_tail = blob.get(4..rowids_start).ok_or_else(corrupt)?;
        describe_positions(out, position_tail)?;
        describe_doclist(
            out,
            blob.get(rowids_start..term_offset).ok_or_else(corrupt)?,
        )?;
    }

    let mut previous_term = Vec::new();
    while term_offset < leaf_end {
        let end = if page_index.is_empty() {
            leaf_end
        } else {
            term_offset
                .checked_add(varint32(&mut page_index)?)
                .ok_or_else(corrupt)?
        };
        if end <= term_offset || end > leaf_end {
            return Err(corrupt());
        }
        let mut entry = &blob[term_offset..end];
        let keep = if previous_term.is_empty() {
            0
        } else {
            varint32(&mut entry)?
        };
        if keep > previous_term.len() {
            return Err(corrupt());
        }
        let len = varint32(&mut entry)?;
        let (suffix, doclist) = entry.split_at_checked(len).ok_or_else(corrupt)?;
        previous_term.truncate(keep);
        previous_term.extend_from_slice(suffix);
        out.push_str(" term=");
        out.push_str(&String::from_utf8_lossy(&previous_term).replace('\0', "\\0"));
        if detail_none {
            describe_rowids(out, doclist)?;
        } else {
            describe_doclist(out, doclist)?;
        }
        term_offset = end;
    }
    if !page_index.is_empty() {
        return Err(corrupt());
    }
    Ok(())
}

fn describe_positions(out: &mut String, mut input: &[u8]) -> Result<()> {
    while !input.is_empty() {
        let value = varint32(&mut input)?;
        let _ = write!(out, " {value}");
    }
    Ok(())
}

fn describe_doclist(out: &mut String, mut input: &[u8]) -> Result<()> {
    let mut rowid = 0i64;
    while !input.is_empty() {
        rowid = rowid.wrapping_add(varint(&mut input)? as i64);
        let _ = write!(out, " id={rowid}");
        if !input.is_empty() {
            let flags = varint32(&mut input)?;
            let size = flags >> 1;
            let deleted = if flags & 1 == 0 { "" } else { "*" };
            let _ = write!(out, " nPos={size}{deleted}");
            let (positions, rest) = input.split_at(size.min(input.len()));
            describe_positions(out, positions)?;
            input = rest;
        }
    }
    Ok(())
}

fn describe_rowids(out: &mut String, mut input: &[u8]) -> Result<()> {
    let mut rowid = 0i64;
    while !input.is_empty() {
        rowid = rowid.wrapping_add(varint(&mut input)? as i64);
        let deleted = if let Some(rest) = input.strip_prefix(&[0, 0]) {
            input = rest;
            "+"
        } else if let Some(rest) = input.strip_prefix(&[0]) {
            input = rest;
            "*"
        } else {
            ""
        };
        let _ = write!(out, " {rowid}{deleted}");
    }
    Ok(())
}
