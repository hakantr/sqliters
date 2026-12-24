//! The special inserts `rebuild` and `integrity-check` (`fts3_write.c`: `fts3DoRebuild`,
//! `fts3DoIntegrityCheck`, `sqlite3Fts3IntegrityCheck`, `fts3ChecksumIndex`).
#![forbid(unsafe_code)]

use sqliters_types::{ErrorCode, Result, SqliteError, VTabHostContext, Value, extended};

use super::Fts3Vtab;
use super::segment::*;
use super::table::*;
use super::util::{get_varint, get_varint_u, get_varint32};

/// `langidFromSelect` (fts3_write.c:1075)
fn langid_from_select(p: &Fts3Table, row: &[Value]) -> i32 {
    if p.languageid.is_some() { value_int64(&row[p.az_column.len() + 1]) as i32 } else { 0 }
}

/// `fts3DoRebuild` (fts3_write.c:3595)
pub(crate) fn do_rebuild(p: &mut Fts3Table, ctx: &mut dyn VTabHostContext) -> Result<()> {
    Fts3Vtab::delete_all(p, ctx, false)?;
    let n_col = p.az_column.len();
    let rows = p.query_allow_vtab(ctx, &format!("SELECT {}", p.z_read_exprlist), &[])?;
    let mut a_sz = vec![0u32; n_col + 1];
    let mut a_sz_ins = vec![0u32; n_col + 1];
    let a_sz_del = vec![0u32; n_col + 1];
    let mut n_entry = 0;
    let mut rc: Result<()> = Ok(());
    for row in &rows {
        let langid = langid_from_select(p, row);
        let r = (|| -> Result<()> {
            p.pending_terms_docid(ctx, false, langid, value_int64(&row[0]))?;
            a_sz.iter_mut().for_each(|x| *x = 0);
            for i_col in 0..n_col {
                if !p.ab_notindexed[i_col] {
                    let z = value_text_bytes(&row[i_col + 1]);
                    p.pending_terms_add(langid, z.as_deref(), i_col as i64, &mut a_sz[i_col])?;
                    a_sz[n_col] += z.map(|z| z.len() as u32).unwrap_or(0);
                }
            }
            if p.b_has_docsize {
                Fts3Vtab::insert_docsize(p, ctx, &a_sz)?;
            }
            Ok(())
        })();
        if let Err(e) = r {
            rc = Err(e);
            break;
        }
        n_entry += 1;
        for i in 0..=n_col {
            a_sz_ins[i] += a_sz[i];
        }
    }
    if p.b_fts4 {
        let r = Fts3Vtab::update_doc_totals(p, ctx, &a_sz_ins, &a_sz_del, n_entry);
        if rc.is_ok() {
            rc = r;
        }
    }
    rc
}

/// `fts3ChecksumEntry` (fts3_write.c:5236)
fn checksum_entry(term: &[u8], langid: i32, index: i32, docid: i64, col: i32, pos: i32) -> u64 {
    let mut ret = docid as u64;
    ret = ret.wrapping_add(ret << 3).wrapping_add(langid as i64 as u64);
    ret = ret.wrapping_add(ret << 3).wrapping_add(index as i64 as u64);
    ret = ret.wrapping_add(ret << 3).wrapping_add(col as i64 as u64);
    ret = ret.wrapping_add(ret << 3).wrapping_add(pos as i64 as u64);
    for &c in term {
        // zTerm is a `const char *`: a byte above 0x7f is added as a negative number
        ret = ret.wrapping_add(ret << 3).wrapping_add(c as i8 as i64 as u64);
    }
    ret
}

/// `fts3ChecksumIndex` (fts3_write.c:5263)
fn checksum_index(p: &mut Fts3Table, ctx: &mut dyn VTabHostContext, langid: i32, index: usize) -> Result<u64> {
    let mut cksum = 0u64;
    let mut csr = MultiSegReader::default();
    let filter = SegFilter {
        z_term: None,
        flags: FTS3_SEGMENT_REQUIRE_POS | FTS3_SEGMENT_IGNORE_EMPTY | FTS3_SEGMENT_SCAN,
        i_col: 0,
    };
    seg_reader_cursor(p, ctx, langid, index, FTS3_SEGCURSOR_ALL, None, false, true, &mut csr)?;
    seg_reader_start_filter(p, ctx, &mut csr, filter)?;
    while seg_reader_step(p, ctx, &mut csr)? {
        let a = &csr.a_doclist;
        let end = a.len();
        let mut pos = 0usize;
        let (d, n) = get_varint(a, pos);
        let mut docid = d;
        pos += n;
        let mut col = 0i32;
        let mut ipos = 0u64;
        while pos < end {
            let (v, n) = get_varint_u(a, pos);
            pos += n;
            if pos < end {
                if v == 0 || v == 1 {
                    col = 0;
                    ipos = 0;
                    if v != 0 {
                        let (c, n) = get_varint32(a, pos);
                        col = c;
                        pos += n;
                    } else {
                        let (dv, n) = get_varint_u(a, pos);
                        pos += n;
                        docid = if p.b_desc_idx {
                            (docid as u64).wrapping_sub(dv) as i64
                        } else {
                            (docid as u64).wrapping_add(dv) as i64
                        };
                    }
                } else {
                    ipos = ipos.wrapping_add(v.wrapping_sub(2));
                    if ipos > 0x7FFF_FFFF {
                        return Err(corrupt());
                    }
                    cksum ^= checksum_entry(&csr.z_term, langid, index as i32, docid, col, ipos as i32);
                }
            }
        }
    }
    Ok(cksum)
}

/// `sqlite3Fts3IntegrityCheck` (fts3_write.c:5349); returns `bOk`.
pub(crate) fn integrity_check(p: &mut Fts3Table, ctx: &mut dyn VTabHostContext) -> Result<bool> {
    let bcontentless = p.content_tbl.as_deref() == Some("");
    let r = (|| -> Result<(u64, u64)> {
        let mut cksum1 = 0u64;
        let mut cksum2 = 0u64;
        let rows = p.query(
            ctx,
            &format!("SELECT ? UNION SELECT level / (1024 * ?) FROM {}", p.tbl("segdir")),
            &[Value::Integer(p.i_prev_langid as i64), Value::Integer(p.n_index() as i64)],
        )?;
        for r in rows {
            let langid = value_int64(&r[0]) as i32;
            for i in 0..p.n_index() {
                cksum1 ^= checksum_index(p, ctx, langid, i)?;
            }
        }
        if !bcontentless {
            let rows = p.query_allow_vtab(ctx, &format!("SELECT {}", p.z_read_exprlist), &[])?;
            let tokenizer = std::sync::Arc::clone(&p.tokenizer);
            for row in rows {
                let docid = value_int64(&row[0]);
                let lang = langid_from_select(p, &row);
                for i_col in 0..p.az_column.len() {
                    if p.ab_notindexed[i_col] {
                        continue;
                    }
                    let text = value_text_bytes(&row[i_col + 1]).unwrap_or_default();
                    // sqlite3Fts3OpenTokenizer(p->pTokenizer, iLang, zText, -1, &pT)
                    // (fts3_write.c:5397): the text ends at the first NUL (strlen), as when indexed.
                    let prefix = text.split_once(|&c| c == 0).map_or(text.as_slice(), |(h, _)| h);
                    let mut cur = tokenizer.open(prefix)?;
                    if tokenizer.version() >= 1 {
                        cur.set_languageid(lang)?;
                    }
                    while let Some(tok) = cur.next()? {
                        cksum2 ^= checksum_entry(&tok.text, lang, 0, docid, i_col as i32, tok.position);
                        for i in 1..p.n_index() {
                            let np = p.indexes[i].n_prefix as usize;
                            if np <= tok.text.len() {
                                cksum2 ^= checksum_entry(&tok.text[..np], lang, i as i32, docid, i_col as i32, tok.position);
                            }
                        }
                    }
                }
            }
        }
        Ok((cksum1, cksum2))
    })();
    match r {
        Ok((c1, c2)) => Ok(bcontentless || c1 == c2),
        Err(e) if e.extended_code == extended::SQLITE_CORRUPT_VTAB => Ok(false),
        Err(e) => Err(e),
    }
}

/// `fts3DoIntegrityCheck` (fts3_write.c:5468)
pub(crate) fn do_integrity_check(p: &mut Fts3Table, ctx: &mut dyn VTabHostContext) -> Result<()> {
    if integrity_check(p, ctx)? { Ok(()) } else { Err(corrupt()) }
}

#[allow(dead_code)]
fn _unused(_: ErrorCode, _: SqliteError) {}
