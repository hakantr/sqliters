//! Port of SQLite's `ext/misc/zipfile.c` (ZIP archive virtual table, `zipfile()` aggregate,
//! and `zipfile_cds()` overloaded function).
//!
//! Pure safe `std` Rust (`#![forbid(unsafe_code)]`, zero external crates) using our RFC 1951
//! `deflate` module and `membudget` accounting for OOM fault-simulation parity.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use sqliters_types::membudget::{self, Kind, MemGuard};
use sqliters_types::{
    ErrorCode, FunctionFlags, Result, RuntimeValue, SqliteError, VTabConfigOption,
    VTabConflictMode, VTabConstraintOp, VTabHostContext, VTabIndexInfo, VTabScalarFunction,
    VTabUpdateOperation, Value, VirtualCursor, VirtualTable, VirtualTableModule,
};

use crate::Connection;
use crate::execution_context::WindowAggregateInstance;
use crate::misc_ext::deflate::{self, DeflateError, InflateError};

const S_IFDIR: u32 = 0o040000;
const S_IFREG: u32 = 0o100000;
const S_IFLNK: u32 = 0o120000;

const ZIPFILE_SCHEMA: &str = "CREATE TABLE y(\
    name PRIMARY KEY,\
    mode,\
    mtime,\
    sz,\
    rawdata,\
    data,\
    method,\
    z HIDDEN\
  ) WITHOUT ROWID;";

const ZIPFILE_F_COLUMN_IDX: i32 = 7;
const ZIPFILE_MX_NAME: usize = 250;
const ZIPFILE_MX_ENTRY: usize = 65535;
const ZIPFILE_BUFFER_SIZE: usize = 200 * 1024;

const ZIPFILE_EXTRA_TIMESTAMP: u16 = 0x5455;
const ZIPFILE_NEWENTRY_MADEBY: u16 = (3 << 8) + 30;
const ZIPFILE_NEWENTRY_REQUIRED: u16 = 20;
const ZIPFILE_NEWENTRY_FLAGS: u16 = 0x0800;
const ZIPFILE_SIGNATURE_CDS: u32 = 0x0201_4b50;
const ZIPFILE_SIGNATURE_LFH: u32 = 0x0403_4b50;
const ZIPFILE_SIGNATURE_EOCD: u32 = 0x0605_4b50;

const ZIPFILE_LFH_FIXED_SZ: usize = 30;
const ZIPFILE_EOCD_FIXED_SZ: usize = 22;
const ZIPFILE_CDS_FIXED_SZ: usize = 46;

#[derive(Clone, Copy, Default, Debug)]
struct ZipfileEOCD {
    i_disk: u16,
    i_first_disk: u16,
    n_entry: u16,
    n_entry_total: u16,
    n_size: u32,
    i_offset: u32,
}

#[derive(Clone, Default, Debug)]
struct ZipfileCDS {
    i_version_made_by: u16,
    i_version_extract: u16,
    flags: u16,
    i_compression: u16,
    m_time: u16,
    m_date: u16,
    crc32: u32,
    sz_compressed: u32,
    sz_uncompressed: u32,
    n_file: u16,
    n_extra: u16,
    n_comment: u16,
    i_disk_start: u16,
    i_internal_attr: u16,
    i_external_attr: u32,
    i_offset: u32,
    z_file: Vec<u8>,
}

#[derive(Clone, Copy, Default, Debug)]
struct ZipfileLFH {
    n_file: u16,
    n_extra: u16,
}

#[derive(Clone, Debug)]
struct ZipfileEntry {
    id: u64,
    cds: ZipfileCDS,
    m_unix_time: u32,
    a_extra: Option<Vec<u8>>,
    i_data_off: i64,
    a_data: Option<Vec<u8>>,
}

fn c_path(s: &str) -> &str {
    s.split('\0').next().unwrap_or("")
}

fn host_path(name: &str) -> PathBuf {
    sqliters_vfs::rebase_relative(Path::new(c_path(name))).into_owned()
}

fn try_alloc_bytes(n: usize) -> Result<(Vec<u8>, MemGuard)> {
    let guard = membudget::charge(n, Kind::Heap)
        .map_err(|_| SqliteError::new(ErrorCode::NoMem, ErrorCode::NoMem.as_str()))?;
    let mut v = Vec::new();
    v.try_reserve_exact(n)
        .map_err(|_| SqliteError::new(ErrorCode::NoMem, ErrorCode::NoMem.as_str()))?;
    Ok((v, guard))
}

fn try_alloc_zeroed(n: usize) -> Result<(Vec<u8>, MemGuard)> {
    let (mut v, g) = try_alloc_bytes(n)?;
    v.resize(n, 0);
    Ok((v, g))
}

fn get_u16(b: &[u8]) -> u16 {
    u16::from_le_bytes([b[0], b[1]])
}

fn get_u32(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}

fn put_u16(out: &mut Vec<u8>, v: u16) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn put_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

/// `zipfileDequote()` (`zipfile.c:273-286`).
fn zipfile_dequote(z_in: &str) -> String {
    let bytes = z_in.as_bytes();
    if bytes.is_empty() {
        return String::new();
    }
    let q = bytes[0];
    if matches!(q, b'"' | b'\'' | b'`' | b'[') {
        let close = if q == b'[' { b']' } else { q };
        let mut out = Vec::with_capacity(bytes.len());
        let mut i = 1usize;
        while i < bytes.len() {
            let c = bytes[i];
            i += 1;
            if c == close {
                if i < bytes.len() && bytes[i] == close {
                    i += 1;
                } else {
                    break;
                }
            }
            out.push(c);
        }
        String::from_utf8_lossy(&out).into_owned()
    } else {
        z_in.to_owned()
    }
}

/// `zipfileReadData()` (`zipfile.c:457-473`).
fn zipfile_read_data(file: &mut File, buf: &mut [u8], i_off: i64) -> Result<()> {
    if i_off < 0 || file.seek(SeekFrom::Start(i_off as u64)).is_err() {
        return Err(SqliteError::new(ErrorCode::Error, "error in fread()"));
    }
    if file.read_exact(buf).is_err() {
        return Err(SqliteError::new(ErrorCode::Error, "error in fread()"));
    }
    Ok(())
}

/// `zipfileReadCDS()` (`zipfile.c:529-558`).
fn zipfile_read_cds(buf: &[u8]) -> Option<ZipfileCDS> {
    if buf.len() < ZIPFILE_CDS_FIXED_SZ {
        return None;
    }
    let sig = get_u32(&buf[0..4]);
    if sig != ZIPFILE_SIGNATURE_CDS {
        return None;
    }
    Some(ZipfileCDS {
        i_version_made_by: get_u16(&buf[4..6]),
        i_version_extract: get_u16(&buf[6..8]),
        flags: get_u16(&buf[8..10]),
        i_compression: get_u16(&buf[10..12]),
        m_time: get_u16(&buf[12..14]),
        m_date: get_u16(&buf[14..16]),
        crc32: get_u32(&buf[16..20]),
        sz_compressed: get_u32(&buf[20..24]),
        sz_uncompressed: get_u32(&buf[24..28]),
        n_file: get_u16(&buf[28..30]),
        n_extra: get_u16(&buf[30..32]),
        n_comment: get_u16(&buf[32..34]),
        i_disk_start: get_u16(&buf[34..36]),
        i_internal_attr: get_u16(&buf[36..38]),
        i_external_attr: get_u32(&buf[38..42]),
        i_offset: get_u32(&buf[42..46]),
        z_file: Vec::new(),
    })
}

/// `zipfileReadLFH()` (`zipfile.c:564-589`).
fn zipfile_read_lfh(buf: &[u8]) -> Option<ZipfileLFH> {
    if buf.len() < ZIPFILE_LFH_FIXED_SZ {
        return None;
    }
    let sig = get_u32(&buf[0..4]);
    if sig != ZIPFILE_SIGNATURE_LFH {
        return None;
    }
    let n_file = get_u16(&buf[26..28]);
    if usize::from(n_file) > ZIPFILE_MX_NAME {
        return None;
    }
    Some(ZipfileLFH {
        n_file,
        n_extra: get_u16(&buf[28..30]),
    })
}

/// `zipfileScanExtra()` (`zipfile.c:608-633`).
fn zipfile_scan_extra(extra: &[u8]) -> Option<u32> {
    let mut ret = None;
    let mut p = 0usize;
    while p + 9 <= extra.len() {
        let id = get_u16(&extra[p..p + 2]);
        let n_byte = usize::from(get_u16(&extra[p + 2..p + 4]));
        p += 4;
        if id == ZIPFILE_EXTRA_TIMESTAMP && p + 5 <= extra.len() && (extra[p] & 0x01) != 0 {
            ret = Some(get_u32(&extra[p + 1..p + 5]));
        }
        p = p.saturating_add(n_byte);
    }
    ret
}

/// `zipfileMtime()` (`zipfile.c:651-670`).
fn zipfile_mtime(cds: &ZipfileCDS) -> u32 {
    let mut y = 1980i64 + i64::from((cds.m_date >> 9) & 0x7F);
    let mut m = i64::from((cds.m_date >> 5) & 0x0F);
    let d = i64::from(cds.m_date & 0x1F);
    let sec = i64::from(cds.m_time & 0x1F) * 2;
    let min = i64::from((cds.m_time >> 5) & 0x3F);
    let hr = i64::from((cds.m_time >> 11) & 0x1F);
    if m <= 2 {
        y -= 1;
        m += 12;
    }
    let x1 = 36525 * (y + 4716) / 100;
    let x2 = 306001 * (m + 1) / 10000;
    let a = y / 100;
    let b = 2 - a + (a / 4);
    let jd_sec = (((x1 + x2 + d + b) as f64 - 1524.5) * 86400.0) as i64
        + hr * 3600
        + min * 60
        + sec;
    (jd_sec - 24_405_875i64 * 8640i64) as u32
}

/// `zipfileMtimeToDos()` (`zipfile.c:677-715`).
fn zipfile_mtime_to_dos(cds: &mut ZipfileCDS, m_unix_time: u32) {
    if m_unix_time <= 315_532_800 {
        cds.m_date = 0x0021;
        cds.m_time = 0x0001;
        return;
    }
    let jd = 2_440_588i64 + i64::from(m_unix_time) / (24 * 60 * 60);
    let a = ((jd as f64 - 1_867_216.25) / 36_524.25) as i64;
    let a = jd + 1 + a - (a / 4);
    let b = a + 1524;
    let c = ((b as f64 - 122.1) / 365.25) as i64;
    let d = (36525 * (c & 32767)) / 100;
    let e = ((b - d) as f64 / 30.6001) as i64;

    let day = b - d - (30.6001 * e as f64) as i64;
    let mon = if e < 14 { e - 1 } else { e - 13 };
    let yr = if mon > 2 { c - 4716 } else { c - 4715 };

    let hr = (i64::from(m_unix_time) % (24 * 60 * 60)) / (60 * 60);
    let min = (i64::from(m_unix_time) % (60 * 60)) / 60;
    let sec = i64::from(m_unix_time) % 60;

    cds.m_date = (day + (mon << 5) + ((yr - 1980) << 9)) as u16;
    cds.m_time = ((sec / 2) + (min << 5) + (hr << 11)) as u16;
}

fn zipfile_corrupt() -> SqliteError {
    SqliteError::new(ErrorCode::Corrupt, "zip archive is corrupt")
}

/// `zipfileReadEOCD()` (`zipfile.c:1174-1231`).
fn zipfile_read_eocd(blob: Option<&[u8]>, file: Option<&mut File>) -> Result<ZipfileEOCD> {
    let mut eocd = ZipfileEOCD::default();
    let owned_buf;
    let slice: &[u8] = if let Some(b) = blob {
        let n_read = b.len().min(ZIPFILE_BUFFER_SIZE);
        &b[b.len() - n_read..]
    } else if let Some(f) = file {
        let sz_file = match f.seek(SeekFrom::End(0)) {
            Ok(sz) => sz as i64,
            Err(_) => {
                return Err(SqliteError::new(
                    ErrorCode::Error,
                    "cannot determine the size of the archive",
                ));
            }
        };
        if sz_file == 0 {
            return Ok(eocd);
        }
        let n_read = (sz_file as usize).min(ZIPFILE_BUFFER_SIZE);
        let i_off = sz_file - n_read as i64;
        let (mut tmp, _g) = try_alloc_zeroed(n_read)?;
        zipfile_read_data(f, &mut tmp, i_off)?;
        owned_buf = tmp;
        &owned_buf
    } else {
        return Err(SqliteError::new(
            ErrorCode::Error,
            "cannot find end of central directory record",
        ));
    };

    if slice.len() < 20 {
        return Err(SqliteError::new(
            ErrorCode::Error,
            "cannot find end of central directory record",
        ));
    }

    let mut found = None;
    let mut i = slice.len() - 20;
    loop {
        if slice[i] == 0x50
            && slice[i + 1] == 0x4b
            && slice[i + 2] == 0x05
            && slice[i + 3] == 0x06
        {
            found = Some(i);
            break;
        }
        if i == 0 {
            break;
        }
        i -= 1;
    }
    let Some(pos) = found else {
        return Err(SqliteError::new(
            ErrorCode::Error,
            "cannot find end of central directory record",
        ));
    };

    let p = &slice[pos + 4..];
    eocd.i_disk = get_u16(&p[0..2]);
    eocd.i_first_disk = get_u16(&p[2..4]);
    eocd.n_entry = get_u16(&p[4..6]);
    eocd.n_entry_total = get_u16(&p[6..8]);
    eocd.n_size = get_u32(&p[8..12]);
    eocd.i_offset = get_u32(&p[12..16]);
    Ok(eocd)
}

/// `zipfileGetEntry()` (`zipfile.c:854-949`).
fn zipfile_get_entry(
    next_id: &mut u64,
    blob: Option<&[u8]>,
    mut file: Option<&mut File>,
    i_off: i64,
) -> Result<ZipfileEntry> {
    let mut fixed = [0u8; ZIPFILE_CDS_FIXED_SZ];
    let cds_bytes: &[u8] = if let Some(b) = blob {
        if i_off < 0 || (i_off as usize).saturating_add(ZIPFILE_CDS_FIXED_SZ) > b.len() {
            return Err(zipfile_corrupt());
        }
        &b[i_off as usize..i_off as usize + ZIPFILE_CDS_FIXED_SZ]
    } else if let Some(f) = file.as_deref_mut() {
        zipfile_read_data(f, &mut fixed, i_off)?;
        &fixed
    } else {
        return Err(zipfile_corrupt());
    };

    let mut cds = zipfile_read_cds(cds_bytes).ok_or_else(|| {
        SqliteError::new(ErrorCode::Error, format!("failed to read CDS at offset {i_off}"))
    })?;

    let n_file = usize::from(cds.n_file);
    let n_extra_total = usize::from(cds.n_extra) + usize::from(cds.n_comment);
    let n_alloc_est = std::mem::size_of::<ZipfileEntry>()
        + n_extra_total
        + if blob.is_some() {
            cds.sz_compressed as usize
        } else {
            0
        };
    let _entry_guard = membudget::charge(n_alloc_est, Kind::Heap)
        .map_err(|_| SqliteError::new(ErrorCode::NoMem, ErrorCode::NoMem.as_str()))?;

    let tail_owned;
    let tail: &[u8] = if let Some(b) = blob {
        let start = i_off as usize + ZIPFILE_CDS_FIXED_SZ;
        let end = start.saturating_add(n_file).saturating_add(n_extra_total);
        if end > b.len() {
            return Err(zipfile_corrupt());
        }
        &b[start..end]
    } else if let Some(f) = file.as_deref_mut() {
        let (mut tmp, _g) = try_alloc_zeroed(n_file + n_extra_total)?;
        zipfile_read_data(f, &mut tmp, i_off + ZIPFILE_CDS_FIXED_SZ as i64)?;
        tail_owned = tmp;
        &tail_owned
    } else {
        return Err(zipfile_corrupt());
    };

    let (mut z_file, _g_name) = try_alloc_bytes(n_file + 1)?;
    z_file.extend_from_slice(&tail[..n_file]);
    cds.z_file = z_file;

    let extra_slice = &tail[n_file..n_file + n_extra_total];
    let m_unix_time =
        zipfile_scan_extra(&extra_slice[..usize::from(cds.n_extra)]).unwrap_or_else(|| zipfile_mtime(&cds));
    let a_extra = Some(extra_slice.to_vec());

    // Read LFH at `cds.i_offset` (`zipfile.c:910-939`).
    let lfh_off = i64::from(cds.i_offset);
    let mut lfh_fixed = [0u8; ZIPFILE_LFH_FIXED_SZ];
    let lfh_res: Result<ZipfileLFH> = (|| {
        let lfh_bytes: &[u8] = if let Some(f) = file.as_deref_mut() {
            zipfile_read_data(f, &mut lfh_fixed, lfh_off)?;
            &lfh_fixed
        } else if let Some(b) = blob {
            if (lfh_off as usize).saturating_add(ZIPFILE_LFH_FIXED_SZ) > b.len() {
                return Err(zipfile_corrupt());
            }
            &b[lfh_off as usize..lfh_off as usize + ZIPFILE_LFH_FIXED_SZ]
        } else {
            return Err(zipfile_corrupt());
        };
        zipfile_read_lfh(lfh_bytes).ok_or_else(|| SqliteError::new(ErrorCode::Error, ""))
    })();

    let lfh = match lfh_res {
        Ok(lfh) => lfh,
        Err(e) => {
            // zipfile.c:934: format `(int)pNew->cds.iOffset` (e.g. -30 in zipfile-21.0).
            let msg = format!("failed to read LFH at offset {}", cds.i_offset as i32);
            return Err(SqliteError::new(e.code, msg));
        }
    };

    let i_data_off = lfh_off + ZIPFILE_LFH_FIXED_SZ as i64 + i64::from(lfh.n_file) + i64::from(lfh.n_extra);
    let a_data = if let Some(b) = blob {
        if cds.sz_compressed > 0 {
            let start = i_data_off as usize;
            let end = start.saturating_add(cds.sz_compressed as usize);
            if i_data_off < 0 || end > b.len() {
                return Err(zipfile_corrupt());
            }
            Some(b[start..end].to_vec())
        } else {
            None
        }
    } else {
        None
    };

    *next_id += 1;
    Ok(ZipfileEntry {
        id: *next_id,
        cds,
        m_unix_time,
        a_extra,
        i_data_off,
        a_data,
    })
}

/// `zipfileSerializeLFH()` (`zipfile.c:1430-1461`).
fn zipfile_serialize_lfh(entry: &mut ZipfileEntry, out: &mut Vec<u8>) {
    entry.cds.n_extra = 9;
    let c = &entry.cds;
    put_u32(out, ZIPFILE_SIGNATURE_LFH);
    put_u16(out, c.i_version_extract);
    put_u16(out, c.flags);
    put_u16(out, c.i_compression);
    put_u16(out, c.m_time);
    put_u16(out, c.m_date);
    put_u32(out, c.crc32);
    put_u32(out, c.sz_compressed);
    put_u32(out, c.sz_uncompressed);
    put_u16(out, c.n_file);
    put_u16(out, c.n_extra);
    out.extend_from_slice(&c.z_file[..usize::from(c.n_file)]);
    put_u16(out, ZIPFILE_EXTRA_TIMESTAMP);
    put_u16(out, 5);
    out.push(0x01);
    put_u32(out, entry.m_unix_time);
}

/// `zipfileSerializeCDS()` (`zipfile.c:1898-1940`).
fn zipfile_serialize_cds(entry: &mut ZipfileEntry, out: &mut Vec<u8>) {
    if entry.a_extra.is_none() {
        entry.cds.n_extra = 9;
    }
    let c = &entry.cds;
    put_u32(out, ZIPFILE_SIGNATURE_CDS);
    put_u16(out, c.i_version_made_by);
    put_u16(out, c.i_version_extract);
    put_u16(out, c.flags);
    put_u16(out, c.i_compression);
    put_u16(out, c.m_time);
    put_u16(out, c.m_date);
    put_u32(out, c.crc32);
    put_u32(out, c.sz_compressed);
    put_u32(out, c.sz_uncompressed);
    put_u16(out, c.n_file);
    put_u16(out, c.n_extra);
    put_u16(out, c.n_comment);
    put_u16(out, c.i_disk_start);
    put_u16(out, c.i_internal_attr);
    put_u32(out, c.i_external_attr);
    put_u32(out, c.i_offset);
    out.extend_from_slice(&c.z_file[..usize::from(c.n_file)]);
    if let Some(extra) = &entry.a_extra {
        let n = usize::from(c.n_extra) + usize::from(c.n_comment);
        out.extend_from_slice(&extra[..n.min(extra.len())]);
    } else {
        put_u16(out, ZIPFILE_EXTRA_TIMESTAMP);
        put_u16(out, 5);
        out.push(0x01);
        put_u32(out, entry.m_unix_time);
    }
}

/// `zipfileSerializeEOCD()` (`zipfile.c:1878-1889`).
fn zipfile_serialize_eocd(p: &ZipfileEOCD, out: &mut Vec<u8>) {
    put_u32(out, ZIPFILE_SIGNATURE_EOCD);
    put_u16(out, p.i_disk);
    put_u16(out, p.i_first_disk);
    put_u16(out, p.n_entry);
    put_u16(out, p.n_entry_total);
    put_u32(out, p.n_size);
    put_u32(out, p.i_offset);
    put_u16(out, 0);
}

fn value_text_bytes(v: &Value) -> Option<Vec<u8>> {
    match v {
        Value::Null => None,
        Value::Text(s) => Some(s.as_bytes().to_vec()),
        Value::RawText(b) | Value::Blob(b) => Some(b.clone()),
        other => Some(other.to_text_lossy().into_bytes()),
    }
}

fn value_blob_bytes(v: &Value) -> Option<Vec<u8>> {
    match v {
        Value::Null => None,
        Value::Blob(b) | Value::RawText(b) => Some(b.clone()),
        Value::Text(s) => Some(s.as_bytes().to_vec()),
        other => Some(other.to_text_lossy().into_bytes()),
    }
}

/// `zipfileGetMode()` (`zipfile.c:1482-1519`).
fn zipfile_get_mode(val: Option<&Value>, b_is_dir: bool) -> Result<u32> {
    let text_opt = val.and_then(|v| match v {
        Value::Null => None,
        other => Some(other.to_text_lossy()),
    });
    let mut mode: u32 = 0;
    match text_opt {
        None => {
            mode = if b_is_dir {
                S_IFDIR + 0o755
            } else {
                S_IFREG + 0o644
            };
        }
        Some(ref z) => {
            let b = z.as_bytes();
            if b.first().is_some_and(u8::is_ascii_digit) {
                mode = val.map_or(0, Value::to_integer_lossy) as u32;
            } else {
                const TEMPLATE: &[u8; 10] = b"-rwxrwxrwx";
                if b.len() != 10 {
                    return Err(SqliteError::new(
                        ErrorCode::Error,
                        format!("zipfile: parse error in mode: {z}"),
                    ));
                }
                match b[0] {
                    b'-' => mode |= S_IFREG,
                    b'd' => mode |= S_IFDIR,
                    b'l' => mode |= S_IFLNK,
                    _ => {
                        return Err(SqliteError::new(
                            ErrorCode::Error,
                            format!("zipfile: parse error in mode: {z}"),
                        ));
                    }
                }
                for i in 1..10 {
                    if b[i] == TEMPLATE[i] {
                        mode |= 1u32 << (9 - i);
                    } else if b[i] != b'-' {
                        return Err(SqliteError::new(
                            ErrorCode::Error,
                            format!("zipfile: parse error in mode: {z}"),
                        ));
                    }
                }
            }
        }
    }
    if ((mode & S_IFDIR) == 0) == b_is_dir {
        return Err(SqliteError::new(
            ErrorCode::Constraint,
            "zipfile: mode does not match data",
        ));
    }
    Ok(mode)
}

/// `zipfileComparePath()` (`zipfile.c:1526-1532`): compare paths ignoring a single trailing `'/'`.
fn zipfile_compare_path(a: &[u8], b: &[u8]) -> bool {
    let mut na = a.len();
    if na > 0 && a[na - 1] == b'/' {
        na -= 1;
    }
    let mut nb = b.len();
    if nb > 0 && b[nb - 1] == b'/' {
        nb -= 1;
    }
    a[..na] == b[..nb]
}

fn zipfile_time_now() -> u32 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as u32)
}

/// `zipfileGetTime()` (`zipfile.c:1615-1620`).
fn zipfile_get_time(val: Option<&Value>) -> u32 {
    match val {
        None | Some(Value::Null) => zipfile_time_now(),
        Some(v) => v.to_integer_lossy() as u32,
    }
}

fn zipfile_deflate(a_in: &[u8]) -> Result<Vec<u8>> {
    match deflate::raw_deflate(a_in) {
        Ok(out) => Ok(out),
        Err(DeflateError::NoMem) => Err(SqliteError::new(
            ErrorCode::NoMem,
            ErrorCode::NoMem.as_str(),
        )),
    }
}

fn format_cds_json(p: &ZipfileCDS) -> Result<String> {
    let _g = membudget::charge(384, Kind::Heap)
        .map_err(|_| SqliteError::new(ErrorCode::NoMem, ErrorCode::NoMem.as_str()))?;
    Ok(format!(
        "{{\
\"version-made-by\" : {}, \
\"version-to-extract\" : {}, \
\"flags\" : {}, \
\"compression\" : {}, \
\"time\" : {}, \
\"date\" : {}, \
\"crc32\" : {}, \
\"compressed-size\" : {}, \
\"uncompressed-size\" : {}, \
\"file-name-length\" : {}, \
\"extra-field-length\" : {}, \
\"file-comment-length\" : {}, \
\"disk-number-start\" : {}, \
\"internal-attr\" : {}, \
\"external-attr\" : {}, \
\"offset\" : {} }}",
        u32::from(p.i_version_made_by),
        u32::from(p.i_version_extract),
        u32::from(p.flags),
        u32::from(p.i_compression),
        u32::from(p.m_time),
        u32::from(p.m_date),
        p.crc32,
        p.sz_compressed,
        p.sz_uncompressed,
        u32::from(p.n_file),
        u32::from(p.n_extra),
        u32::from(p.n_comment),
        u32::from(p.i_disk_start),
        u32::from(p.i_internal_attr),
        p.i_external_attr,
        p.i_offset,
    ))
}

// ============================================================================
// Virtual Table: ZipfileModule / ZipfileTab / ZipfileCsr
// ============================================================================

enum CsrMode {
    Empty,
    File {
        file: File,
        i_next_off: i64,
        eocd: ZipfileEOCD,
        current: Option<ZipfileEntry>,
    },
    Blob {
        entries: Vec<ZipfileEntry>,
        idx: usize,
    },
    Table {
        current_id: Option<u64>,
        b_noop: bool,
    },
}

struct ZipfileCsrState {
    b_eof: bool,
    mode: CsrMode,
}

struct ZipfileTabState {
    z_file: Option<String>,
    _buf_guard: MemGuard,
    next_csr_id: i64,
    next_entry_id: u64,
    cursors: HashMap<i64, Arc<Mutex<ZipfileCsrState>>>,
    /// Write-transaction state (`pWriteFd != 0`).
    entries: Vec<ZipfileEntry>,
    write_fd: Option<File>,
    sz_current: i64,
    sz_orig: i64,
}

impl ZipfileTabState {
    fn append_data(&mut self, data: &[u8]) -> Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        let Some(f) = self.write_fd.as_mut() else {
            return Err(SqliteError::new(ErrorCode::Error, "error in fwrite()"));
        };
        if f.seek(SeekFrom::Start(self.sz_current as u64)).is_err() || f.write_all(data).is_err() {
            return Err(SqliteError::new(ErrorCode::Error, "error in fwrite()"));
        }
        self.sz_current += data.len() as i64;
        Ok(())
    }

    fn append_entry(&mut self, entry: &mut ZipfileEntry, data: &[u8]) -> Result<()> {
        let mut lfh_buf = Vec::with_capacity(ZIPFILE_LFH_FIXED_SZ + usize::from(entry.cds.n_file) + 9);
        zipfile_serialize_lfh(entry, &mut lfh_buf);
        self.append_data(&lfh_buf)?;
        entry.i_data_off = self.sz_current;
        self.append_data(data)
    }

    fn cleanup_transaction(&mut self) {
        for csr_arc in self.cursors.values() {
            let mut csr = csr_arc.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if let CsrMode::Table { current_id, .. } = &mut csr.mode {
                *current_id = None;
                csr.b_eof = true;
            }
        }
        self.write_fd = None;
        self.entries.clear();
        self.sz_current = 0;
        self.sz_orig = 0;
    }

    fn load_directory_from_write_fd(&mut self) -> Result<()> {
        let eocd = zipfile_read_eocd(None, self.write_fd.as_mut())?;
        let mut i_off = i64::from(eocd.i_offset);
        for _ in 0..eocd.n_entry {
            let entry = zipfile_get_entry(&mut self.next_entry_id, None, self.write_fd.as_mut(), i_off)?;
            i_off += ZIPFILE_CDS_FIXED_SZ as i64
                + i64::from(entry.cds.n_extra)
                + i64::from(entry.cds.n_file)
                + i64::from(entry.cds.n_comment);
            self.entries.push(entry);
        }
        Ok(())
    }

    fn begin_write(&mut self) -> Result<()> {
        if self.write_fd.is_some() {
            return Ok(());
        }
        let Some(ref z_file) = self.z_file else {
            return Err(SqliteError::new(
                ErrorCode::Error,
                "zipfile: missing filename",
            ));
        };
        if z_file.is_empty() {
            return Err(SqliteError::new(
                ErrorCode::Error,
                "zipfile: missing filename",
            ));
        }
        let path = host_path(z_file);
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .map_err(|_| {
                SqliteError::new(
                    ErrorCode::Error,
                    format!("zipfile: failed to open file {z_file} for writing"),
                )
            })?;
        let sz = match file.seek(SeekFrom::End(0)) {
            Ok(s) => s as i64,
            Err(_) => {
                return Err(SqliteError::new(
                    ErrorCode::Error,
                    "cannot determine the size of the archive",
                ));
            }
        };
        self.write_fd = Some(file);
        self.sz_current = sz;
        self.sz_orig = sz;
        if let Err(e) = self.load_directory_from_write_fd() {
            self.cleanup_transaction();
            return Err(e);
        }
        Ok(())
    }

    fn commit_write(&mut self) -> Result<()> {
        if self.write_fd.is_none() {
            return Ok(());
        }
        let i_offset = self.sz_current;
        let n_entry = self.entries.len();
        let mut cds_buf = Vec::new();
        let mut res = Ok(());
        for i in 0..n_entry {
            cds_buf.clear();
            zipfile_serialize_cds(&mut self.entries[i], &mut cds_buf);
            if let Err(e) = self.append_data(&cds_buf) {
                res = Err(e);
                break;
            }
        }
        if res.is_ok() {
            let eocd = ZipfileEOCD {
                i_disk: 0,
                i_first_disk: 0,
                n_entry: n_entry as u16,
                n_entry_total: n_entry as u16,
                n_size: (self.sz_current - i_offset) as u32,
                i_offset: i_offset as u32,
            };
            let mut eocd_buf = Vec::with_capacity(ZIPFILE_EOCD_FIXED_SZ);
            zipfile_serialize_eocd(&eocd, &mut eocd_buf);
            res = self.append_data(&eocd_buf);
        }
        self.cleanup_transaction();
        res
    }

    fn next_entry_id_after(&self, id: u64) -> Option<u64> {
        let pos = self.entries.iter().position(|e| e.id == id)?;
        self.entries.get(pos + 1).map(|e| e.id)
    }
}

/// Virtual table module `"zipfile"` (`sqlite/ext/misc/zipfile.c`).
pub struct ZipfileModule;

impl VirtualTableModule for ZipfileModule {
    fn name(&self) -> &str {
        "zipfile"
    }

    fn is_eponymous(&self) -> bool {
        true
    }

    fn create(
        &self,
        ctx: &mut dyn VTabHostContext,
        args: &[String],
    ) -> Result<Box<dyn VirtualTable>> {
        self.connect(ctx, args)
    }

    fn connect(
        &self,
        ctx: &mut dyn VTabHostContext,
        args: &[String],
    ) -> Result<Box<dyn VirtualTable>> {
        // zipfile.c:308-311
        let tbl_name = ctx.table_name();
        if (!tbl_name.eq_ignore_ascii_case("zipfile") && args.is_empty()) || args.len() > 1 {
            return Err(SqliteError::new(
                ErrorCode::Error,
                "zipfile constructor requires one argument",
            ));
        }

        ctx.declare_vtab(ZIPFILE_SCHEMA)?;
        let z_file = args.first().map(|s| zipfile_dequote(s));
        let alloc_bytes = ZIPFILE_BUFFER_SIZE + z_file.as_ref().map_or(0, |s| s.len() + 1);
        let buf_guard = membudget::charge(alloc_bytes, Kind::Heap)
            .map_err(|_| SqliteError::new(ErrorCode::NoMem, ErrorCode::NoMem.as_str()))?;
        ctx.set_vtab_config(VTabConfigOption::DirectOnly)?;

        Ok(Box::new(ZipfileTable {
            state: Arc::new(Mutex::new(ZipfileTabState {
                z_file,
                _buf_guard: buf_guard,
                next_csr_id: 0,
                next_entry_id: 0,
                cursors: HashMap::new(),
                entries: Vec::new(),
                write_fd: None,
                sz_current: 0,
                sz_orig: 0,
            })),
        }))
    }
}

struct ZipfileTable {
    state: Arc<Mutex<ZipfileTabState>>,
}

struct ZipfileCursor {
    tab: Arc<Mutex<ZipfileTabState>>,
    csr_id: i64,
    csr: Arc<Mutex<ZipfileCsrState>>,
    _csr_guard: MemGuard,
}

impl Drop for ZipfileCursor {
    fn drop(&mut self) {
        let mut tab = self.tab.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        tab.cursors.remove(&self.csr_id);
    }
}

impl VirtualTable for ZipfileTable {
    fn has_scalar_overloads(&self) -> bool {
        true
    }

    fn find_function(&self, name: &str, _n_arg: usize) -> Option<VTabScalarFunction> {
        if !name.eq_ignore_ascii_case("zipfile_cds") {
            return None;
        }
        let tab = Arc::clone(&self.state);
        Some(VTabScalarFunction::new(1, move |args| {
            let Some(arg0) = args.first() else {
                return Ok(RuntimeValue::null());
            };
            let i_id = arg0.value.to_integer_lossy();
            let guard = tab.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(csr_arc) = guard.cursors.get(&i_id) else {
                return Ok(RuntimeValue::null());
            };
            let csr = csr_arc.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if csr.b_eof {
                return Ok(RuntimeValue::null());
            }
            let cds = match &csr.mode {
                CsrMode::Empty => None,
                CsrMode::File { current, .. } => current.as_ref().map(|e| &e.cds),
                CsrMode::Blob { entries, idx } => entries.get(*idx).map(|e| &e.cds),
                CsrMode::Table { current_id, .. } => current_id
                    .and_then(|cid| guard.entries.iter().find(|e| e.id == cid))
                    .map(|e| &e.cds),
            };
            match cds {
                Some(p) => Ok(RuntimeValue::plain(Value::Text(format_cds_json(p)?))),
                None => Ok(RuntimeValue::null()),
            }
        }))
    }

    fn best_index(&self, info: &mut VTabIndexInfo) -> Result<()> {
        // zipfile.c:1395-1416 (`zipfileBestIndex`)
        let mut idx: Option<usize> = None;
        let mut unusable = false;
        for (i, cons) in info.constraints.iter().enumerate() {
            if cons.i_column != ZIPFILE_F_COLUMN_IDX {
                continue;
            }
            if !cons.usable {
                unusable = true;
            } else if cons.op == VTabConstraintOp::Eq {
                idx = Some(i);
            }
        }
        info.estimated_cost = 1000.0;
        if let Some(i) = idx {
            info.constraint_usage[i].argv_index = 1;
            info.constraint_usage[i].omit = true;
            info.idx_num = 1;
        } else if unusable {
            return Err(SqliteError::new(ErrorCode::Constraint, ""));
        }
        Ok(())
    }

    fn open(&self) -> Result<Box<dyn VirtualCursor>> {
        let csr_guard = membudget::charge(std::mem::size_of::<ZipfileCsrState>(), Kind::Heap)
            .map_err(|_| SqliteError::new(ErrorCode::NoMem, ErrorCode::NoMem.as_str()))?;
        let mut tab = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        tab.next_csr_id += 1;
        let csr_id = tab.next_csr_id;
        let csr = Arc::new(Mutex::new(ZipfileCsrState {
            b_eof: true,
            mode: CsrMode::Empty,
        }));
        tab.cursors.insert(csr_id, Arc::clone(&csr));
        Ok(Box::new(ZipfileCursor {
            tab: Arc::clone(&self.state),
            csr_id,
            csr,
            _csr_guard: csr_guard,
        }))
    }

    fn begin(&mut self, _ctx: &mut dyn VTabHostContext) -> Result<()> {
        let mut tab = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        tab.begin_write()
    }

    fn commit(&mut self, _ctx: &mut dyn VTabHostContext) -> Result<()> {
        let mut tab = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        tab.commit_write()
    }

    fn rollback(&mut self, _ctx: &mut dyn VTabHostContext) -> Result<()> {
        // zipfile.c:1978: `zipfileRollback` calls `zipfileCommit`.
        let mut tab = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        tab.commit_write()
    }

    fn disconnect(&mut self) -> Result<()> {
        let mut tab = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        tab.cleanup_transaction();
        Ok(())
    }

    fn destroy(&mut self, _ctx: &mut dyn VTabHostContext) -> Result<()> {
        self.disconnect()
    }

    fn update(
        &mut self,
        ctx: &mut dyn VTabHostContext,
        op: VTabUpdateOperation,
    ) -> Result<Option<i64>> {
        // zipfile.c:1645-1875 (`zipfileUpdate`)
        let mut tab = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if tab.write_fd.is_none() {
            tab.begin_write()?;
        }

        let (old_pk, new_pk, values) = match op {
            VTabUpdateOperation::Delete { old_rowid } => (Some(old_rowid), None, None),
            VTabUpdateOperation::Insert { new_rowid, values } => (None, new_rowid, Some(values)),
            VTabUpdateOperation::Update {
                old_rowid,
                new_rowid,
                values,
            } => (Some(old_rowid), Some(new_rowid), Some(values)),
        };

        let mut old_id: Option<u64> = None;
        let mut old2_id: Option<u64> = None;
        let mut b_update = false;

        if let Some(ref old_val) = old_pk {
            let z_delete = value_text_bytes(old_val).unwrap_or_default();
            if let Some(ref new_val) = new_pk
                && let Some(z_upd) = value_text_bytes(new_val)
                && !zipfile_compare_path(&z_upd, &z_delete)
            {
                b_update = true;
            }
            match tab
                .entries
                .iter()
                .find(|e| zipfile_compare_path(&e.cds.z_file, &z_delete))
            {
                Some(e) => old_id = Some(e.id),
                None => return Ok(None),
            }
        }

        if let Some(vals) = values {
            // Check sz (col 3) and rawdata (col 4) are NULL (`zipfile.c:1703-1710`).
            // C checks `sz` first, then `rawdata` (overwriting zErrMsg when both are non-NULL).
            if vals.get(4).is_some_and(|v| !matches!(v, Value::Null)) {
                return Err(SqliteError::new(
                    ErrorCode::Constraint,
                    "rawdata must be NULL",
                ));
            }
            if vals.get(3).is_some_and(|v| !matches!(v, Value::Null)) {
                return Err(SqliteError::new(ErrorCode::Constraint, "sz must be NULL"));
            }

            let mut b_is_dir = false;
            let mut sz: u32 = 0;
            let mut i_method: i32 = 0;
            let mut i_crc32: u32 = 0;
            let mut data_bytes: Vec<u8> = Vec::new();

            match vals.get(5) {
                None | Some(Value::Null) => {
                    b_is_dir = true;
                }
                Some(data_val) => {
                    let a_in = value_blob_bytes(data_val).unwrap_or_default();
                    let n_in = a_in.len();
                    let method_val = vals.get(6);
                    let b_auto = method_val.is_none_or(|v| matches!(v, Value::Null));
                    i_method = method_val.map_or(0, Value::to_integer_lossy) as i32;
                    sz = n_in as u32;
                    if i_method != 0 && i_method != 8 {
                        return Err(SqliteError::new(
                            ErrorCode::Constraint,
                            format!("unknown compression method: {i_method}"),
                        ));
                    }
                    i_crc32 = deflate::crc32(0, &a_in);
                    if b_auto || i_method != 0 {
                        let compressed = zipfile_deflate(&a_in)?;
                        if i_method != 0 || compressed.len() < n_in {
                            i_method = 8;
                            data_bytes = compressed;
                        } else {
                            data_bytes = a_in;
                        }
                    } else {
                        data_bytes = a_in;
                    }
                }
            }

            let mode = zipfile_get_mode(vals.get(1), b_is_dir)?;
            let mut z_path = vals
                .first()
                .and_then(value_text_bytes)
                .unwrap_or_default();
            if z_path.len() > ZIPFILE_MX_NAME {
                return Err(SqliteError::new(
                    ErrorCode::Constraint,
                    format!("filename too long; max: {ZIPFILE_MX_NAME} bytes"),
                ));
            }
            let m_time = zipfile_get_time(vals.get(2));

            if b_is_dir && (z_path.is_empty() || *z_path.last().unwrap() != b'/') {
                let _g = membudget::charge(z_path.len() + 2, Kind::Heap)
                    .map_err(|_| SqliteError::new(ErrorCode::NoMem, ErrorCode::NoMem.as_str()))?;
                z_path.push(b'/');
            }

            if old_id.is_none() || b_update {
                let n_entry = tab.entries.len();
                let dup = tab
                    .entries
                    .iter()
                    .find(|e| zipfile_compare_path(&e.cds.z_file, &z_path))
                    .map(|e| e.id);
                if let Some(dup_id) = dup {
                    match ctx.vtab_on_conflict() {
                        VTabConflictMode::Ignore => return Ok(None),
                        VTabConflictMode::Replace => {
                            old2_id = Some(dup_id);
                        }
                        _ => {
                            let disp = String::from_utf8_lossy(&z_path);
                            return Err(SqliteError::new(
                                ErrorCode::Constraint,
                                format!("duplicate name: \"{disp}\""),
                            ));
                        }
                    }
                } else if old_id.is_none() && n_entry >= ZIPFILE_MX_ENTRY {
                    return Err(SqliteError::new(
                        ErrorCode::Constraint,
                        format!("too many entries; max: {ZIPFILE_MX_ENTRY}"),
                    ));
                }
            }

            let _new_guard = membudget::charge(
                std::mem::size_of::<ZipfileEntry>() + z_path.len() + 1,
                Kind::Heap,
            )
            .map_err(|_| SqliteError::new(ErrorCode::NoMem, ErrorCode::NoMem.as_str()))?;

            tab.next_entry_id += 1;
            let new_id = tab.next_entry_id;
            let mut cds = ZipfileCDS {
                i_version_made_by: ZIPFILE_NEWENTRY_MADEBY,
                i_version_extract: ZIPFILE_NEWENTRY_REQUIRED,
                flags: ZIPFILE_NEWENTRY_FLAGS,
                i_compression: i_method as u16,
                m_time: 0,
                m_date: 0,
                crc32: i_crc32,
                sz_compressed: data_bytes.len() as u32,
                sz_uncompressed: sz,
                n_file: z_path.len() as u16,
                n_extra: 0,
                n_comment: 0,
                i_disk_start: 0,
                i_internal_attr: 0,
                i_external_attr: mode << 16,
                i_offset: tab.sz_current as u32,
                z_file: z_path,
            };
            zipfile_mtime_to_dos(&mut cds, m_time);
            let mut entry = ZipfileEntry {
                id: new_id,
                cds,
                m_unix_time: m_time,
                a_extra: None,
                i_data_off: 0,
                a_data: None,
            };
            tab.append_entry(&mut entry, &data_bytes)?;

            if let Some(before_id) = old_id {
                if let Some(pos) = tab.entries.iter().position(|e| e.id == before_id) {
                    tab.entries.insert(pos, entry);
                } else {
                    tab.entries.push(entry);
                }
            } else {
                tab.entries.push(entry);
            }
        }

        if old_id.is_some() || old2_id.is_some() {
            for csr_arc in tab.cursors.values() {
                let mut csr = csr_arc.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                if let CsrMode::Table { current_id, b_noop } = &mut csr.mode {
                    while let Some(cid) = *current_id {
                        if Some(cid) == old_id || Some(cid) == old2_id {
                            *current_id = tab.next_entry_id_after(cid);
                            *b_noop = true;
                        } else {
                            break;
                        }
                    }
                }
            }
            if let Some(oid) = old_id {
                tab.entries.retain(|e| e.id != oid);
            }
            if let Some(oid2) = old2_id {
                tab.entries.retain(|e| e.id != oid2);
            }
        }

        Ok(None)
    }
}

impl ZipfileCursor {
    fn step_locked(tab: &mut ZipfileTabState, csr: &mut ZipfileCsrState) -> Result<()> {
        match &mut csr.mode {
            CsrMode::Empty => {
                csr.b_eof = true;
                Ok(())
            }
            CsrMode::File {
                file,
                i_next_off,
                eocd,
                current,
            } => {
                let i_eof = i64::from(eocd.i_offset) + i64::from(eocd.n_size);
                *current = None;
                if *i_next_off >= i_eof {
                    csr.b_eof = true;
                    Ok(())
                } else {
                    let entry =
                        zipfile_get_entry(&mut tab.next_entry_id, None, Some(file), *i_next_off)?;
                    *i_next_off += ZIPFILE_CDS_FIXED_SZ as i64
                        + i64::from(entry.cds.n_extra)
                        + i64::from(entry.cds.n_file)
                        + i64::from(entry.cds.n_comment);
                    *current = Some(entry);
                    csr.b_eof = false;
                    Ok(())
                }
            }
            CsrMode::Blob { entries, idx } => {
                if !csr.b_eof {
                    *idx += 1;
                }
                if *idx >= entries.len() {
                    csr.b_eof = true;
                }
                Ok(())
            }
            CsrMode::Table { current_id, b_noop } => {
                if !*b_noop && !csr.b_eof {
                    *current_id = current_id.and_then(|cid| tab.next_entry_id_after(cid));
                }
                if current_id.is_none() {
                    csr.b_eof = true;
                }
                *b_noop = false;
                Ok(())
            }
        }
    }
}

impl VirtualCursor for ZipfileCursor {
    fn filter(
        &mut self,
        _ctx: &mut dyn VTabHostContext,
        idx_num: i32,
        _idx_str: Option<&str>,
        args: &[Value],
    ) -> Result<()> {
        // zipfile.c:1322-1388 (`zipfileFilter`)
        let mut tab = self.tab.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut csr = self.csr.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        csr.b_eof = false;
        csr.mode = CsrMode::Empty;

        let z_file_opt: Option<Option<String>> = if let Some(ref zf) = tab.z_file {
            Some(Some(zf.clone()))
        } else if idx_num == 0 {
            return Err(SqliteError::new(
                ErrorCode::Error,
                "zipfile() function requires an argument",
            ));
        } else if let Some(Value::Blob(blob)) = args.first() {
            let eocd = zipfile_read_eocd(Some(blob), None)?;
            let mut entries = Vec::new();
            let mut i_off = i64::from(eocd.i_offset);
            for _ in 0..eocd.n_entry {
                let entry = zipfile_get_entry(&mut tab.next_entry_id, Some(blob), None, i_off)?;
                i_off += ZIPFILE_CDS_FIXED_SZ as i64
                    + i64::from(entry.cds.n_extra)
                    + i64::from(entry.cds.n_file)
                    + i64::from(entry.cds.n_comment);
                entries.push(entry);
            }
            if entries.is_empty() {
                csr.b_eof = true;
                csr.mode = CsrMode::Empty;
            } else {
                csr.b_eof = false;
                csr.mode = CsrMode::Blob { entries, idx: 0 };
            }
            return Ok(());
        } else {
            let name = match args.first() {
                None | Some(Value::Null) => None,
                Some(v) => Some(v.to_text_lossy()),
            };
            Some(name)
        };

        if tab.write_fd.is_none() {
            let Some(Some(z_file)) = z_file_opt else {
                return Err(SqliteError::new(ErrorCode::Error, "cannot open file: "));
            };
            let path = host_path(&z_file);
            let mut file = File::open(&path).map_err(|_| {
                SqliteError::new(ErrorCode::Error, format!("cannot open file: {z_file}"))
            })?;
            let eocd = zipfile_read_eocd(None, Some(&mut file))?;
            if eocd.n_entry == 0 {
                csr.b_eof = true;
                csr.mode = CsrMode::Empty;
                return Ok(());
            }
            let i_next_off = i64::from(eocd.i_offset);
            csr.mode = CsrMode::File {
                file,
                i_next_off,
                eocd,
                current: None,
            };
            Self::step_locked(&mut tab, &mut csr)
        } else {
            let first = tab.entries.first().map(|e| e.id);
            csr.b_eof = first.is_none();
            csr.mode = CsrMode::Table {
                current_id: first,
                b_noop: false,
            };
            Ok(())
        }
    }

    fn next(&mut self) -> Result<()> {
        let mut tab = self.tab.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut csr = self.csr.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        Self::step_locked(&mut tab, &mut csr)
    }

    fn eof(&self) -> bool {
        self.csr
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .b_eof
    }

    fn column(&self, col_idx: usize) -> Result<Value> {
        let mut tab = self.tab.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut csr = self.csr.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if csr.b_eof {
            return Ok(Value::Null);
        }

        // Handle `z` without touching entry payload.
        if col_idx == 7 {
            return Ok(Value::Integer(self.csr_id));
        }

        // Snapshot needed metadata or read from file while holding locks.
        let (cds_clone, m_unix_time, i_data_off, a_data_opt) = match &csr.mode {
            CsrMode::Empty => return Ok(Value::Null),
            CsrMode::File { current, .. } => {
                let Some(e) = current.as_ref() else {
                    return Ok(Value::Null);
                };
                (e.cds.clone(), e.m_unix_time, e.i_data_off, e.a_data.clone())
            }
            CsrMode::Blob { entries, idx } => {
                let Some(e) = entries.get(*idx) else {
                    return Ok(Value::Null);
                };
                (e.cds.clone(), e.m_unix_time, e.i_data_off, e.a_data.clone())
            }
            CsrMode::Table { current_id, .. } => {
                let Some(cid) = *current_id else {
                    return Ok(Value::Null);
                };
                let Some(e) = tab.entries.iter().find(|e| e.id == cid) else {
                    return Ok(Value::Null);
                };
                (e.cds.clone(), e.m_unix_time, e.i_data_off, e.a_data.clone())
            }
        };

        match col_idx {
            0 => {
                // zipfile.c:1093: `sqlite3_result_text(ctx, pCDS->zFile, -1, SQLITE_TRANSIENT)`
                // stops at first NUL byte (`zipfile-22.0`).
                let nul_pos = cds_clone
                    .z_file
                    .iter()
                    .position(|&b| b == 0)
                    .unwrap_or(cds_clone.z_file.len());
                let slice = &cds_clone.z_file[..nul_pos];
                match std::str::from_utf8(slice) {
                    Ok(s) => Ok(Value::Text(s.to_owned())),
                    Err(_) => Ok(Value::RawText(slice.to_vec())),
                }
            }
            1 => Ok(Value::Integer(i64::from(cds_clone.i_external_attr >> 16))),
            2 => Ok(Value::Integer(i64::from(m_unix_time))),
            3 => Ok(Value::Integer(i64::from(cds_clone.sz_uncompressed))),
            4 | 5 => {
                if col_idx == 4
                    || cds_clone.i_compression == 0
                    || cds_clone.i_compression == 8
                {
                    let sz = cds_clone.sz_compressed as usize;
                    let sz_final = cds_clone.sz_uncompressed as usize;
                    if sz_final > 0 {
                        let raw_buf = if let Some(d) = a_data_opt {
                            d
                        } else {
                            let (mut buf, _g) = try_alloc_zeroed(sz)?;
                            let file_opt = match &mut csr.mode {
                                CsrMode::File { file, .. } => Some(file),
                                _ => tab.write_fd.as_mut(),
                            };
                            let Some(f) = file_opt else {
                                return Err(SqliteError::new(ErrorCode::Error, "error in fread()"));
                            };
                            zipfile_read_data(f, &mut buf, i_data_off)?;
                            buf
                        };
                        if col_idx == 5 && cds_clone.i_compression != 0 {
                            match deflate::raw_inflate(&raw_buf, sz_final) {
                                Ok(uncompressed) => Ok(Value::Blob(uncompressed)),
                                Err(InflateError::NoMem) => Err(SqliteError::new(
                                    ErrorCode::NoMem,
                                    ErrorCode::NoMem.as_str(),
                                )),
                                Err(InflateError::Zlib(err)) => Err(SqliteError::new(
                                    ErrorCode::Error,
                                    format!("inflate() failed ({err})"),
                                )),
                            }
                        } else {
                            Ok(Value::Blob(raw_buf))
                        }
                    } else {
                        let mode = cds_clone.i_external_attr >> 16;
                        if (mode & S_IFDIR) == 0
                            && cds_clone.n_file >= 1
                            && cds_clone.z_file.get(usize::from(cds_clone.n_file) - 1)
                                != Some(&b'/')
                        {
                            Ok(Value::Blob(Vec::new()))
                        } else {
                            Ok(Value::Null)
                        }
                    }
                } else {
                    Ok(Value::Null)
                }
            }
            6 => Ok(Value::Integer(i64::from(cds_clone.i_compression))),
            _ => Ok(Value::Null),
        }
    }

    fn rowid(&self) -> Result<i64> {
        Ok(0)
    }
}

// ============================================================================
// Aggregate Function: zipfile(name, [mode, mtime,] data [, method])
// ============================================================================

#[derive(Default)]
struct ZipfileBuf {
    data: Vec<u8>,
    guard: MemGuard,
}

impl ZipfileBuf {
    fn grow(&mut self, add: usize) -> Result<()> {
        let need = self
            .data
            .len()
            .checked_add(add)
            .ok_or_else(|| SqliteError::new(ErrorCode::NoMem, ErrorCode::NoMem.as_str()))?;
        if need > self.data.capacity() {
            let mut new_cap = if self.data.is_empty() {
                512usize
            } else {
                self.data.len().saturating_mul(2)
            };
            while new_cap < need {
                new_cap = new_cap
                    .checked_mul(2)
                    .ok_or_else(|| SqliteError::new(ErrorCode::NoMem, ErrorCode::NoMem.as_str()))?;
            }
            // zipfile.c:2054 `nAlloc` is `int` (max i32::MAX; zipfile-23.0).
            if new_cap > i32::MAX as usize {
                return Err(SqliteError::new(ErrorCode::NoMem, ErrorCode::NoMem.as_str()));
            }
            let new_guard = membudget::charge(new_cap, Kind::Heap)
                .map_err(|_| SqliteError::new(ErrorCode::NoMem, ErrorCode::NoMem.as_str()))?;
            self.data
                .try_reserve_exact(new_cap - self.data.len())
                .map_err(|_| SqliteError::new(ErrorCode::NoMem, ErrorCode::NoMem.as_str()))?;
            self.guard = new_guard;
        }
        Ok(())
    }
}

#[derive(Default)]
struct ZipfileAggregate {
    n_entry: usize,
    body: ZipfileBuf,
    cds: ZipfileBuf,
}

impl WindowAggregateInstance for ZipfileAggregate {
    fn step(&mut self, args: &[RuntimeValue]) -> Result<()> {
        // zipfile.c:2070-2246 (`zipfileStep`)
        let n_val = args.len();
        if n_val != 2 && n_val != 4 && n_val != 5 {
            return Err(SqliteError::new(
                ErrorCode::Error,
                "wrong number of arguments to function zipfile()",
            ));
        }

        let p_name = &args[0].value;
        let (p_mode, p_mtime, p_data, p_method) = if n_val == 2 {
            (None, None, &args[1].value, None)
        } else {
            (
                Some(&args[1].value),
                Some(&args[2].value),
                &args[3].value,
                args.get(4).map(|r| &r.value),
            )
        };

        let Some(mut z_name) = value_text_bytes(p_name) else {
            return Err(SqliteError::new(
                ErrorCode::Error,
                "first argument to zipfile() must be non-NULL",
            ));
        };
        if z_name.len() > ZIPFILE_MX_NAME {
            return Err(SqliteError::new(
                ErrorCode::Error,
                format!("filename argument to zipfile() too big; max: {ZIPFILE_MX_NAME} bytes"),
            ));
        }
        if self.n_entry >= ZIPFILE_MX_ENTRY {
            return Err(SqliteError::new(
                ErrorCode::Error,
                format!("too many entries for zipfile(); max: {ZIPFILE_MX_ENTRY}"),
            ));
        }

        let mut i_method: i32 = -1;
        if let Some(mv) = p_method
            && !matches!(mv, Value::Null)
        {
            i_method = mv.to_integer_lossy() as i32;
            if i_method != 0 && i_method != 8 {
                return Err(SqliteError::new(
                    ErrorCode::Error,
                    format!("illegal method value: {i_method}"),
                ));
            }
        }

        let mut b_is_dir = false;
        let mut sz_uncompressed: u32 = 0;
        let mut i_crc32: u32 = 0;
        let mut data_bytes: Vec<u8> = Vec::new();

        if matches!(p_data, Value::Null) {
            b_is_dir = true;
            i_method = 0;
        } else {
            let a_in = value_blob_bytes(p_data).unwrap_or_default();
            sz_uncompressed = a_in.len() as u32;
            i_crc32 = deflate::crc32(0, &a_in);
            if i_method < 0 || i_method == 8 {
                let compressed = zipfile_deflate(&a_in)?;
                if i_method == 8 || compressed.len() < a_in.len() {
                    data_bytes = compressed;
                    i_method = 8;
                } else {
                    data_bytes = a_in;
                    i_method = 0;
                }
            } else {
                data_bytes = a_in;
            }
        }

        let mode = zipfile_get_mode(p_mode, b_is_dir)?;
        let m_unix_time = zipfile_get_time(p_mtime);

        if !b_is_dir {
            if z_name.last() == Some(&b'/') {
                return Err(SqliteError::new(
                    ErrorCode::Error,
                    "non-directory name must not end with /",
                ));
            }
        } else if z_name.is_empty() || z_name.last() != Some(&b'/') {
            let _g = membudget::charge(z_name.len() + 2, Kind::Heap)
                .map_err(|_| SqliteError::new(ErrorCode::NoMem, ErrorCode::NoMem.as_str()))?;
            z_name.push(b'/');
        } else {
            while z_name.len() > 1 && z_name[z_name.len() - 2] == b'/' {
                z_name.pop();
            }
        }

        let mut cds = ZipfileCDS {
            i_version_made_by: ZIPFILE_NEWENTRY_MADEBY,
            i_version_extract: ZIPFILE_NEWENTRY_REQUIRED,
            flags: ZIPFILE_NEWENTRY_FLAGS,
            i_compression: i_method as u16,
            m_time: 0,
            m_date: 0,
            crc32: i_crc32,
            sz_compressed: data_bytes.len() as u32,
            sz_uncompressed,
            n_file: z_name.len() as u16,
            n_extra: 0,
            n_comment: 0,
            i_disk_start: 0,
            i_internal_attr: 0,
            i_external_attr: mode << 16,
            i_offset: self.body.data.len() as u32,
            z_file: z_name,
        };
        zipfile_mtime_to_dos(&mut cds, m_unix_time);

        let mut entry = ZipfileEntry {
            id: 0,
            cds,
            m_unix_time,
            a_extra: None,
            i_data_off: 0,
            a_data: None,
        };

        let n_lfh = ZIPFILE_LFH_FIXED_SZ + usize::from(entry.cds.n_file) + 9;
        self.body.grow(n_lfh)?;
        zipfile_serialize_lfh(&mut entry, &mut self.body.data);

        if !data_bytes.is_empty() {
            self.body.grow(data_bytes.len())?;
            self.body.data.extend_from_slice(&data_bytes);
        }

        let n_cds = ZIPFILE_CDS_FIXED_SZ + usize::from(entry.cds.n_file) + 9;
        self.cds.grow(n_cds)?;
        zipfile_serialize_cds(&mut entry, &mut self.cds.data);

        self.n_entry += 1;
        Ok(())
    }

    fn value(&self) -> Result<RuntimeValue> {
        self.build_result()
    }

    fn inverse(&mut self, _args: &[RuntimeValue]) -> Result<()> {
        Err(SqliteError::new(
            ErrorCode::Error,
            "zipfile() may not be used as a window function",
        ))
    }

    fn finalize(&mut self) -> Result<RuntimeValue> {
        let res = self.build_result();
        self.body = ZipfileBuf::default();
        self.cds = ZipfileBuf::default();
        self.n_entry = 0;
        res
    }
}

impl ZipfileAggregate {
    fn build_result(&self) -> Result<RuntimeValue> {
        if self.n_entry == 0 {
            return Ok(RuntimeValue::null());
        }
        let n_zip = self
            .body
            .data
            .len()
            .checked_add(self.cds.data.len())
            .and_then(|v| v.checked_add(ZIPFILE_EOCD_FIXED_SZ))
            .ok_or_else(|| SqliteError::new(ErrorCode::NoMem, ErrorCode::NoMem.as_str()))?;
        if n_zip > i32::MAX as usize {
            return Err(SqliteError::new(ErrorCode::NoMem, ErrorCode::NoMem.as_str()));
        }
        let (mut out, _g) = try_alloc_bytes(n_zip)?;
        out.extend_from_slice(&self.body.data);
        out.extend_from_slice(&self.cds.data);
        let eocd = ZipfileEOCD {
            i_disk: 0,
            i_first_disk: 0,
            n_entry: self.n_entry as u16,
            n_entry_total: self.n_entry as u16,
            n_size: self.cds.data.len() as u32,
            i_offset: self.body.data.len() as u32,
        };
        zipfile_serialize_eocd(&eocd, &mut out);
        Ok(RuntimeValue::plain(Value::Blob(out)))
    }
}

/// Registers the `zipfile` virtual table module, `zipfile_cds` overload placeholder, and
/// `zipfile()` aggregate function on `db` (`sqlite3_zipfile_init`, `zipfile.c:2303-2355`).
pub fn register_zipfile(db: &Connection) -> Result<()> {
    db.register_module(Arc::new(ZipfileModule))?;
    db.create_scalar_function("zipfile_cds", -1, FunctionFlags::NONE, |_args| {
        Err(SqliteError::new(
            ErrorCode::Error,
            "unable to use function zipfile_cds in the requested context",
        ))
    })?;
    db.create_aggregate_function("zipfile", -1, FunctionFlags::NONE, || {
        Box::new(ZipfileAggregate::default())
    })?;
    Ok(())
}
