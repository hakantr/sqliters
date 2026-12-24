//! Key/Value VFS (`kvvfs`) ported from `sqlite/src/os_kv.c:1-1151` (`SQLITE_OS_KV_OPTIONAL`),
//! including trunk fixes `033e67e` (malformed page/journal decode bounds checks) and `9621574`
//! (hot-journal loading, `:` journal separator, immediate `sz` persistence on growth, header-based
//! page size inference in `xTruncate`, and preserving unopened hot journals in `xSync`).
//!
//! Each K/V entry is persisted as pure text in a separate file named `kvvfs-<zClass>-<zKey>`
//! (truncated to `KVRECORD_KEY_SZ - 1` = 31 bytes, matching `sqlite3_snprintf(KVRECORD_KEY_SZ, ...)`
//! in `os_kv.c:186-197`) in the configured directory (default: current working directory).
//! Only storage classes `"local"` and `"session"` (and their `-journal` companions) are accepted
//! on native targets, matching `os_kv.c:965-990`.

use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use sqliters_types::{ErrorCode, Result, SqliteError, extended};

use crate::{LockLevel, OpenFlags, SyncFlags, Vfs, VfsFile};

/// `SQLITE_KVOS_SZ` (`os_kv.c:78`): scratch buffer size for encoded page text.
const SQLITE_KVOS_SZ: usize = 133_073;

/// `KVRECORD_KEY_SZ` (`os_kv.c:181`): maximum key buffer size including NUL terminator (31 chars).
const KVRECORD_KEY_SZ: usize = 32;

/// Maximum journal size (`0x10000000` = 256 MiB, `os_kv.c:524, 710`).
const MAX_JRNL_SIZE: u64 = 0x1000_0000;

/// Low-level pure-text Key/Value record backend (`sqlite3_kvvfs_methods`, `os_kv.c:309-325`).
pub trait KvRecordStore: Send + Sync {
    /// Reads up to `max_bytes` of the text value for `(z_class, z_key)`.
    /// Returns `None` if the key does not exist or cannot be read.
    /// When `max_bytes == 0`, returns `Some(Vec::new())`? No — use `read_len` for size probing.
    fn read_len(&self, z_class: &str, z_key: &str) -> Option<usize>;

    /// Reads up to `max_bytes` bytes of text value for `(z_class, z_key)` into `out`.
    /// Returns `Some(n)` bytes read (at most `max_bytes`), or `None` if missing/unreadable.
    fn read(&self, z_class: &str, z_key: &str, out: &mut Vec<u8>, max_bytes: usize) -> Option<usize>;

    /// Writes `data` (pure ASCII text) into `(z_class, z_key)`. Returns `true` on success.
    fn write(&self, z_class: &str, z_key: &str, data: &[u8]) -> bool;

    /// Deletes `(z_class, z_key)`. No-op if absent.
    fn delete(&self, z_class: &str, z_key: &str);
}

/// Formats `kvvfs-<zClass>-<zKey>` truncated to `KVRECORD_KEY_SZ - 1` bytes (`os_kv.c:186-197`).
pub fn kvrecord_make_key(z_class: &str, z_key: &str) -> String {
    let mut full = format!("kvvfs-{z_class}-{z_key}");
    if full.len() >= KVRECORD_KEY_SZ {
        // Keys are pure ASCII (`local`/`session` + digits/`sz`/`jrnl`), truncate at byte boundary.
        let mut end = KVRECORD_KEY_SZ - 1;
        while end > 0 && !full.is_char_boundary(end) {
            end -= 1;
        }
        full.truncate(end);
    }
    full
}

/// Filesystem-backed KV store matching `kvrecordRead`/`kvrecordWrite`/`kvrecordDelete`
/// (`os_kv.c:213-295`).
pub struct FileKvRecordStore {
    /// Optional base directory (`None` = process current working directory, matching C `fopen`).
    dir: Option<PathBuf>,
}

impl FileKvRecordStore {
    /// Uses the process current working directory (matching `os_kv.c:220, 240, 267`).
    #[must_use]
    pub const fn new() -> Self {
        Self { dir: None }
    }

    /// Stores `kvvfs-*` files inside `dir` (useful for isolated tests without mutating cwd).
    #[must_use]
    pub fn with_dir(dir: PathBuf) -> Self {
        Self { dir: Some(dir) }
    }

    fn key_path(&self, z_class: &str, z_key: &str) -> PathBuf {
        let name = kvrecord_make_key(z_class, z_key);
        match &self.dir {
            Some(dir) => dir.join(name),
            None => PathBuf::from(name),
        }
    }
}

impl Default for FileKvRecordStore {
    fn default() -> Self {
        Self::new()
    }
}

impl KvRecordStore for FileKvRecordStore {
    fn read_len(&self, z_class: &str, z_key: &str) -> Option<usize> {
        let path = self.key_path(z_class, z_key);
        let meta = fs::metadata(&path).ok()?;
        if !meta.is_file() {
            return None;
        }
        // Confirm readability (`access(zXKey, R_OK) == 0` in `os_kv.c:268`).
        let _ = File::open(&path).ok()?;
        usize::try_from(meta.len()).ok()
    }

    fn read(&self, z_class: &str, z_key: &str, out: &mut Vec<u8>, max_bytes: usize) -> Option<usize> {
        let path = self.key_path(z_class, z_key);
        let meta = fs::metadata(&path).ok()?;
        if !meta.is_file() {
            return None;
        }
        let mut f = File::open(&path).ok()?;
        let to_read = (meta.len() as usize).min(max_bytes);
        out.clear();
        if out.try_reserve(to_read).is_err() {
            return None;
        }
        out.resize(to_read, 0);
        let mut total = 0usize;
        while total < to_read {
            match f.read(&mut out[total..to_read]) {
                Ok(0) => break,
                Ok(n) => total += n,
                Err(_) => return None,
            }
        }
        out.truncate(total);
        Some(total)
    }

    fn write(&self, z_class: &str, z_key: &str, data: &[u8]) -> bool {
        let path = self.key_path(z_class, z_key);
        let Ok(mut f) = File::create(&path) else {
            return false;
        };
        f.write_all(data).is_ok()
    }

    fn delete(&self, z_class: &str, z_key: &str) {
        let path = self.key_path(z_class, z_key);
        let _ = fs::remove_file(path);
    }
}

/// Encodes binary `data` into the pure-text format of `kvvfsEncode` (`os_kv.c:395-420`):
/// - Non-zero bytes -> two uppercase hex digits (`0-9A-F`).
/// - Run of `k >= 1` zero bytes -> little-endian base-26 using `'a'..='z'` (`a`=0, `b`=1, ..., `z`=25).
pub fn kvvfs_encode(data: &[u8], out: &mut Vec<u8>) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut i = 0usize;
    let n = data.len();
    while i < n {
        let c = data[i];
        if c != 0 {
            out.push(HEX[(c >> 4) as usize]);
            out.push(HEX[(c & 0x0f) as usize]);
            i += 1;
        } else {
            let mut k = 1usize;
            while i + k < n && data[i + k] == 0 {
                k += 1;
            }
            i += k;
            while k > 0 {
                out.push(b'a' + (k % 26) as u8);
                k /= 26;
            }
        }
    }
}

#[inline]
const fn kvvfs_hex_value(b: u8) -> i8 {
    match b {
        b'0'..=b'9' => (b - b'0') as i8,
        b'A'..=b'F' => (b - b'A' + 10) as i8,
        _ => -1,
    }
}

/// Decodes pure-text `input` back into `out` (`kvvfsDecode`, `os_kv.c:454-496`),
/// including trunk fix `033e67e` (`n > nOut || mult > nOut` overflow/bounds guard).
///
/// Returns `Some(written)` on success or `None` for malformed/oversized input.
pub fn kvvfs_decode(input: &[u8], out: &mut [u8]) -> Option<usize> {
    let n_out = out.len() as i64;
    let mut i = 0usize;
    let mut j = 0usize;
    while i < input.len() {
        let b = input[i];
        if b == 0 {
            break;
        }
        let c = kvvfs_hex_value(b);
        if c < 0 {
            let mut n: i64 = 0;
            let mut mult: i64 = 1;
            let mut cur = b;
            while cur.is_ascii_lowercase() {
                n += i64::from(cur - b'a') * mult;
                // os_kv.c:478 (033e67e): mult > nOut also prevents integer overflow.
                if n > n_out || mult > n_out {
                    return None;
                }
                mult *= 26;
                i += 1;
                cur = input.get(i).copied().unwrap_or(0);
            }
            if (j as i64) + n > n_out {
                return None;
            }
            let count = n as usize;
            out[j..j + count].fill(0);
            j += count;
            if cur == 0 || mult == 1 {
                break;
            }
        } else if j < out.len() {
            let hi = (c as u8) << 4;
            i += 1;
            let b2 = input.get(i).copied().unwrap_or(0);
            let lo = kvvfs_hex_value(b2);
            if lo < 0 {
                return None;
            }
            out[j] = hi | (lo as u8);
            j += 1;
            i += 1;
        } else {
            return None;
        }
    }
    Some(j)
}

/// Decodes a complete journal record (`kvvfsDecodeJournal`, `os_kv.c:515-545`),
/// including `033e67e` (`mult >= 0x10000000`, `n >= 0x10000000`, `nDec < 0 || nDec < nJrnl`)
/// and `9621574` (`':'` separator, rejecting pre-3.55.0 space separator).
pub fn kvvfs_decode_journal(txt: &[u8]) -> Option<Vec<u8>> {
    let mut n: u64 = 0;
    let mut mult: u64 = 1;
    let mut i = 0usize;
    while i < txt.len() && txt[i].is_ascii_lowercase() {
        if mult >= MAX_JRNL_SIZE {
            return None;
        }
        n += u64::from(txt[i] - b'a') * mult;
        mult *= 26;
        i += 1;
    }
    if n >= MAX_JRNL_SIZE || txt.get(i) != Some(&b':') {
        return None;
    }
    i += 1;
    let len = n as usize;
    let mut buf = Vec::new();
    buf.try_reserve_exact(len).ok()?;
    buf.resize(len, 0);
    let n_dec = kvvfs_decode(&txt[i..], &mut buf)?;
    if n_dec < len {
        return None;
    }
    Some(buf)
}

/// Encodes a journal buffer with the `<base26-len>:<encoded>` header (`kvvfsSyncJrnl`, `os_kv.c:831-840`).
pub fn kvvfs_encode_journal(jrnl: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    out.try_reserve(jrnl.len().saturating_mul(2).saturating_add(50))
        .map_err(|_| SqliteError::with_extended(extended::SQLITE_IOERR_NOMEM, "out of memory"))?;
    let mut n = jrnl.len();
    loop {
        out.push(b'a' + (n % 26) as u8);
        n /= 26;
        if n == 0 {
            break;
        }
    }
    out.push(b':');
    kvvfs_encode(jrnl, &mut out);
    Ok(out)
}

/// `sqlite3OsKvvfsObject` (`os_kv.c:115-135`).
pub struct KvVfs {
    store: Arc<dyn KvRecordStore>,
}

impl KvVfs {
    /// Creates a `kvvfs` VFS storing `kvvfs-*` text files in the current working directory.
    #[must_use]
    pub fn new() -> Self {
        Self {
            store: Arc::new(FileKvRecordStore::new()),
        }
    }

    /// Creates a `kvvfs` VFS storing `kvvfs-*` text files in `dir`.
    #[must_use]
    pub fn with_dir(dir: PathBuf) -> Self {
        Self {
            store: Arc::new(FileKvRecordStore::with_dir(dir)),
        }
    }

    /// Creates a `kvvfs` VFS backed by a custom [`KvRecordStore`].
    #[must_use]
    pub fn with_store(store: Arc<dyn KvRecordStore>) -> Self {
        Self { store }
    }
}

impl Default for KvVfs {
    fn default() -> Self {
        Self::new()
    }
}

/// `sqlite3KvvfsInit()` (`os_kv.c:1148-1150`): registers `"kvvfs"` as a non-default VFS.
pub fn kvvfs_init() {
    crate::vfs_register(Arc::new(KvVfs::new()), false);
}

struct KvFileState {
    is_journal: bool,
    z_class: &'static str,
    /// `None` corresponds to `pFile->aJrnl == 0` (`9621574` distinguishes unloaded/unwritten
    /// journal handles from handles with written bytes).
    jrnl: Option<Vec<u8>>,
    sz_page: i32,
    sz_db: i64,
    lock_level: LockLevel,
    readonly: bool,
    /// Scratch buffer matching `pFile->aData` (`SQLITE_KVOS_SZ`).
    scratch: Vec<u8>,
}

struct KvVfsFile {
    store: Arc<dyn KvRecordStore>,
    state: Mutex<KvFileState>,
}

impl KvVfsFile {
    fn read_file_size(&self, z_class: &str) -> i64 {
        let mut buf = Vec::new();
        if self.store.read(z_class, "sz", &mut buf, 49).is_none() {
            return 0;
        }
        let s = std::str::from_utf8(&buf).unwrap_or("").trim();
        parse_strtoll_decimal(s)
    }

    fn write_file_size(&self, z_class: &str, sz: i64) -> bool {
        let text = sz.to_string();
        self.store.write(z_class, "sz", text.as_bytes())
    }

    /// `kvvfsLoadJrnl` (`os_kv.c:594-610`, trunk `9621574`).
    fn load_jrnl(&self, st: &mut KvFileState) -> Result<()> {
        debug_assert!(st.is_journal);
        if st.jrnl.is_some() {
            return Ok(());
        }
        let Some(sz_txt) = self.store.read_len(st.z_class, "jrnl") else {
            return Ok(());
        };
        if sz_txt <= 4 {
            return Ok(());
        }
        let mut txt = Vec::new();
        txt.try_reserve_exact(sz_txt)
            .map_err(|_| SqliteError::new(ErrorCode::NoMem, "out of memory"))?;
        if self.store.read(st.z_class, "jrnl", &mut txt, sz_txt).is_some() {
            st.jrnl = kvvfs_decode_journal(&txt);
        }
        Ok(())
    }

    /// `kvvfsReadDb` (`os_kv.c:648-694`, including `033e67e`).
    fn read_db_locked(&self, st: &mut KvFileState, buf: &mut [u8], offset: u64) -> Result<usize> {
        let i_amt = buf.len();
        let i_ofst = offset;
        let end = i_ofst.saturating_add(i_amt as u64);
        let pgno: u64 = if end >= 512 {
            if i_amt == 0 || !i_ofst.is_multiple_of(i_amt as u64) {
                return Err(SqliteError::with_extended(
                    extended::SQLITE_IOERR_READ,
                    ErrorCode::IoErr.as_str(),
                ));
            }
            if (i_amt & (i_amt - 1)) != 0 || !(512..=65536).contains(&i_amt) {
                return Err(SqliteError::with_extended(
                    extended::SQLITE_IOERR_READ,
                    ErrorCode::IoErr.as_str(),
                ));
            }
            st.sz_page = i_amt as i32;
            1 + i_ofst / (i_amt as u64)
        } else {
            1
        };

        let key = pgno.to_string();
        let got = self
            .store
            .read(st.z_class, &key, &mut st.scratch, SQLITE_KVOS_SZ - 1);
        let n: usize = match got {
            None => 0,
            Some(got_len) => {
                if end < 512 {
                    let k = end as usize;
                    let limit = got_len.min(k * 2);
                    let mut tmp = vec![0u8; SQLITE_KVOS_SZ - 2000];
                    match kvvfs_decode(&st.scratch[..limit], &mut tmp) {
                        Some(dec) if dec >= k => {
                            let off = i_ofst as usize;
                            buf.copy_from_slice(&tmp[off..off + i_amt]);
                            i_amt
                        }
                        _ => 0,
                    }
                } else {
                    // os_kv.c:687-688 (033e67e): malformed decode -> n = 0 (short read zero-fill).
                    kvvfs_decode(&st.scratch[..got_len], buf).unwrap_or(0)
                }
            }
        };
        if n < i_amt {
            buf[n..].fill(0);
        }
        Ok(n)
    }
}

/// Parses C `strtoll(s, 0, 0)` behavior used by `kvvfsReadFileSize` (`os_kv.c:556`).
fn parse_strtoll_decimal(s: &str) -> i64 {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    let neg = if i < bytes.len() && bytes[i] == b'-' {
        i += 1;
        true
    } else {
        if i < bytes.len() && bytes[i] == b'+' {
            i += 1;
        }
        false
    };
    let mut acc: i64 = 0;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        acc = acc.saturating_mul(10).saturating_add(i64::from(bytes[i] - b'0'));
        i += 1;
    }
    if neg { acc.saturating_neg() } else { acc }
}

impl VfsFile for KvVfsFile {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> Result<usize> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.is_journal {
            // kvvfsReadJrnl (os_kv.c:615-642, 9621574)
            self.load_jrnl(&mut st)?;
            let jrnl_len = st.jrnl.as_ref().map_or(0, Vec::len) as u64;
            let end = offset.saturating_add(buf.len() as u64);
            if end > jrnl_len {
                let avail = if offset < jrnl_len {
                    (jrnl_len - offset) as usize
                } else {
                    0
                };
                if avail > 0
                    && let Some(jrnl) = &st.jrnl
                {
                    let off = offset as usize;
                    buf[..avail].copy_from_slice(&jrnl[off..off + avail]);
                }
                buf[avail..].fill(0);
                return Ok(avail);
            }
            if let Some(jrnl) = &st.jrnl {
                let off = offset as usize;
                buf.copy_from_slice(&jrnl[off..off + buf.len()]);
            }
            Ok(buf.len())
        } else {
            self.read_db_locked(&mut st, buf, offset)
        }
    }

    fn write_at(&self, buf: &[u8], offset: u64) -> Result<()> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.is_journal {
            // kvvfsWriteJrnl (os_kv.c:702-722)
            let i_end = offset.saturating_add(buf.len() as u64);
            if i_end >= MAX_JRNL_SIZE {
                return Err(SqliteError::new(ErrorCode::Full, ErrorCode::Full.as_str()));
            }
            let end = i_end as usize;
            let off = offset as usize;
            let jrnl = st.jrnl.get_or_insert_with(Vec::new);
            if jrnl.len() < end {
                let grow = end - jrnl.len();
                jrnl.try_reserve(grow).map_err(|_| {
                    SqliteError::with_extended(extended::SQLITE_IOERR_NOMEM, "out of memory")
                })?;
                jrnl.resize(end, 0);
            }
            jrnl[off..end].copy_from_slice(buf);
            Ok(())
        } else {
            // kvvfsWriteDb (os_kv.c:728-762, 9621574)
            let i_amt = buf.len();
            debug_assert!((512..=65536).contains(&i_amt) && (i_amt & (i_amt - 1)) == 0);
            st.sz_page = i_amt as i32;
            let pgno = 1 + offset / (i_amt as u64);
            let key = pgno.to_string();
            st.scratch.clear();
            kvvfs_encode(buf, &mut st.scratch);
            if !self.store.write(st.z_class, &key, &st.scratch) {
                return Err(SqliteError::with_extended(
                    extended::SQLITE_IOERR_WRITE,
                    ErrorCode::IoErr.as_str(),
                ));
            }
            let new_end = offset.saturating_add(i_amt as u64) as i64;
            if new_end > st.sz_db {
                // 9621574: record new size immediately so hot-journal rollback knows about new pages.
                st.sz_db = new_end;
                if !self.write_file_size(st.z_class, st.sz_db) {
                    return Err(SqliteError::new(ErrorCode::IoErr, ErrorCode::IoErr.as_str()));
                }
            }
            Ok(())
        }
    }

    fn truncate(&self, size: u64) -> Result<()> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.is_journal {
            // kvvfsTruncateJrnl (os_kv.c:768-778)
            self.store.delete(st.z_class, "jrnl");
            st.jrnl = None;
            Ok(())
        } else {
            // kvvfsTruncateDb (os_kv.c:780-812, 9621574)
            if st.sz_page <= 0 {
                let mut hdr = [0u8; 100];
                if self.read_db_locked(&mut st, &mut hdr, 0)? == 100 {
                    let sz_page = (i32::from(hdr[16]) << 8) | (i32::from(hdr[17]) << 16);
                    if (512..=65536).contains(&sz_page) && (sz_page & (sz_page - 1)) == 0 {
                        st.sz_page = sz_page;
                    }
                }
            }
            let sz_i64 = size as i64;
            if st.sz_db > sz_i64
                && st.sz_page > 0
                && size.is_multiple_of(st.sz_page as u64)
            {
                let page_sz = st.sz_page as u64;
                let mut pgno = 1 + size / page_sz;
                let pgno_max = 2 + (st.sz_db as u64) / page_sz;
                while pgno <= pgno_max {
                    self.store.delete(st.z_class, &pgno.to_string());
                    pgno += 1;
                }
                st.sz_db = sz_i64;
                if self.write_file_size(st.z_class, sz_i64) {
                    Ok(())
                } else {
                    Err(SqliteError::new(ErrorCode::IoErr, ErrorCode::IoErr.as_str()))
                }
            } else {
                Err(SqliteError::new(ErrorCode::IoErr, ErrorCode::IoErr.as_str()))
            }
        }
    }

    fn sync(&self, _flags: SyncFlags) -> Result<()> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.is_journal {
            // kvvfsSyncJrnl (os_kv.c:817-844, 9621574):
            // If nothing was written through this handle (`aJrnl == 0`), preserve any existing
            // hot journal record instead of deleting it.
            let Some(jrnl) = &st.jrnl else {
                return Ok(());
            };
            let encoded = kvvfs_encode_journal(jrnl)?;
            if self.store.write(st.z_class, "jrnl", &encoded) {
                Ok(())
            } else {
                Err(SqliteError::new(ErrorCode::IoErr, ErrorCode::IoErr.as_str()))
            }
        } else {
            // kvvfsSyncDb (os_kv.c:845-847)
            Ok(())
        }
    }

    fn notify_sync(&self, _super_journal: Option<&Path>) -> Result<()> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.is_journal {
            // kvvfsFileControlJrnl (os_kv.c:910-913)
            Err(SqliteError::new(ErrorCode::NotFound, ErrorCode::NotFound.as_str()))
        } else {
            // kvvfsFileControlDb SQLITE_FCNTL_SYNC (os_kv.c:914-926)
            if st.sz_db > 0 && !self.write_file_size(st.z_class, st.sz_db) {
                return Err(SqliteError::new(ErrorCode::IoErr, ErrorCode::IoErr.as_str()));
            }
            Ok(())
        }
    }

    fn file_size(&self) -> Result<u64> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.is_journal {
            // kvvfsFileSizeJrnl (os_kv.c:852-859, 9621574)
            self.load_jrnl(&mut st)?;
            Ok(st.jrnl.as_ref().map_or(0, Vec::len) as u64)
        } else {
            // kvvfsFileSizeDb (os_kv.c:860-869)
            let sz = if st.sz_db >= 0 {
                st.sz_db
            } else {
                self.read_file_size(st.z_class)
            };
            Ok(sz.max(0) as u64)
        }
    }

    fn lock(&self, level: LockLevel) -> Result<()> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.lock_level = level;
        if level != LockLevel::NoLock {
            st.sz_db = self.read_file_size(st.z_class);
        }
        Ok(())
    }

    fn unlock(&self, level: LockLevel) -> Result<()> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.lock_level = level;
        if level == LockLevel::NoLock {
            st.sz_db = -1;
        }
        Ok(())
    }

    fn check_reserved_lock(&self) -> Result<bool> {
        Ok(false)
    }

    fn lock_level(&self) -> LockLevel {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).lock_level
    }

    fn io_methods_version(&self) -> i32 {
        1
    }

    fn sector_size(&self) -> u32 {
        512
    }

    fn device_characteristics(&self) -> u32 {
        0
    }

    fn is_readonly(&self) -> bool {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).readonly
    }

    fn close(&mut self) -> Result<()> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.jrnl = None;
        st.scratch.clear();
        st.sz_page = -1;
        st.sz_db = -1;
        st.lock_level = LockLevel::NoLock;
        Ok(())
    }
}

impl Vfs for KvVfs {
    fn name(&self) -> &str {
        "kvvfs"
    }

    fn max_pathname(&self) -> usize {
        1024
    }

    fn open(&self, path: Option<&Path>, flags: OpenFlags) -> Result<Box<dyn VfsFile>> {
        let z_name = path.and_then(Path::to_str).unwrap_or("");
        let (is_journal, z_class) = if z_name.ends_with("-journal") {
            let class = match z_name {
                "session-journal" => "session",
                "local-journal" => "local",
                _ => {
                    return Err(SqliteError::new(
                        ErrorCode::CantOpen,
                        format!("unable to open database file: {z_name}"),
                    ));
                }
            };
            (true, class)
        } else {
            let class = match z_name {
                "local" => "local",
                "session" => "session",
                _ => {
                    return Err(SqliteError::new(
                        ErrorCode::CantOpen,
                        format!("unable to open database file: {z_name}"),
                    ));
                }
            };
            (false, class)
        };

        let mut scratch = Vec::new();
        scratch
            .try_reserve(SQLITE_KVOS_SZ)
            .map_err(|_| SqliteError::new(ErrorCode::NoMem, "out of memory"))?;

        Ok(Box::new(KvVfsFile {
            store: Arc::clone(&self.store),
            state: Mutex::new(KvFileState {
                is_journal,
                z_class,
                jrnl: None,
                sz_page: -1,
                sz_db: -1,
                lock_level: LockLevel::NoLock,
                readonly: flags.is_readonly(),
                scratch,
            }),
        }))
    }

    fn delete(&self, path: &Path, _sync_dir: bool) -> Result<()> {
        match path.to_str() {
            Some("local-journal") => self.store.delete("local", "jrnl"),
            Some("session-journal") => self.store.delete("session", "jrnl"),
            _ => {}
        }
        Ok(())
    }

    fn exists(&self, path: &Path) -> Result<bool> {
        let present = match path.to_str() {
            Some("local-journal") => self.store.read_len("local", "jrnl").is_some_and(|n| n > 0),
            Some("session-journal") => self.store.read_len("session", "jrnl").is_some_and(|n| n > 0),
            Some("local") => self.store.read_len("local", "sz").is_some_and(|n| n > 0),
            Some("session") => self.store.read_len("session", "sz").is_some_and(|n| n > 0),
            _ => false,
        };
        Ok(present)
    }

    fn full_pathname(&self, path: &Path) -> Result<PathBuf> {
        let s = path.to_str().unwrap_or("");
        let limit = self.max_pathname().saturating_sub(1);
        if s.len() <= limit {
            Ok(PathBuf::from(s))
        } else {
            let mut end = limit;
            while end > 0 && !s.is_char_boundary(end) {
                end -= 1;
            }
            Ok(PathBuf::from(&s[..end]))
        }
    }

    fn randomness(&self, buf: &mut [u8]) {
        // os_kv.c:1102-1105: kvvfsRandomness zero-fills output.
        buf.fill(0);
    }

    fn sleep(&self, _microseconds: u64) {
        // os_kv.c:1111-1113: kvvfsSleep is a no-op.
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[derive(Default)]
    struct MemKvStore {
        map: Mutex<HashMap<String, Vec<u8>>>,
    }

    impl KvRecordStore for MemKvStore {
        fn read_len(&self, z_class: &str, z_key: &str) -> Option<usize> {
            let k = kvrecord_make_key(z_class, z_key);
            self.map.lock().unwrap().get(&k).map(Vec::len)
        }

        fn read(&self, z_class: &str, z_key: &str, out: &mut Vec<u8>, max_bytes: usize) -> Option<usize> {
            let k = kvrecord_make_key(z_class, z_key);
            let map = self.map.lock().unwrap();
            let v = map.get(&k)?;
            let n = v.len().min(max_bytes);
            out.clear();
            out.extend_from_slice(&v[..n]);
            Some(n)
        }

        fn write(&self, z_class: &str, z_key: &str, data: &[u8]) -> bool {
            let k = kvrecord_make_key(z_class, z_key);
            self.map.lock().unwrap().insert(k, data.to_vec());
            true
        }

        fn delete(&self, z_class: &str, z_key: &str) {
            let k = kvrecord_make_key(z_class, z_key);
            self.map.lock().unwrap().remove(&k);
        }
    }

    #[test]
    fn encode_decode_roundtrip_and_zero_runs() {
        let mut raw = vec![0u8; 4096];
        raw[0..16].copy_from_slice(b"SQLite format 3\0");
        raw[16] = 0x10;
        raw[17] = 0x00;
        raw[4095] = 0xAB;
        let mut enc = Vec::new();
        kvvfs_encode(&raw, &mut enc);
        assert!(enc.iter().all(|b| b.is_ascii_alphanumeric()));
        let mut dec = vec![0xffu8; 4096];
        let n = kvvfs_decode(&enc, &mut dec).expect("valid decode");
        assert_eq!(n, 4096);
        assert_eq!(dec, raw);
    }

    #[test]
    fn decode_rejects_malformed_and_overflow_033e67e() {
        let mut out = vec![0u8; 512];
        // Odd hex digit
        assert_eq!(kvvfs_decode(b"A", &mut out), None);
        // Oversized zero-run base-26 number (triggers mult > nOut / n > nOut from 033e67e)
        assert_eq!(kvvfs_decode(b"zzzzzzzzzzzzzzzzzzzz", &mut out), None);
        // Zero-run overflowing output length
        assert_eq!(kvvfs_decode(b"aaab", &mut out), None); // 26^3 = 17576 > 512
        // Oversized journal header (033e67e)
        assert_eq!(kvvfs_decode_journal(b"zzzzzzzzzzzzz:b"), None);
        // Pre-3.55.0 space separator rejected (9621574)
        assert_eq!(kvvfs_decode_journal(b"b b"), None);
        // Valid 3.55.0 ':' separator accepted (9621574)
        assert_eq!(kvvfs_decode_journal(b"b:b"), Some(vec![0u8]));
    }

    #[test]
    fn vfs_rejects_invalid_names_and_handles_corrupt_page_033e67e() {
        let store = Arc::new(MemKvStore::default());
        let vfs = KvVfs::with_store(Arc::clone(&store) as Arc<dyn KvRecordStore>);
        assert!(vfs.open(Some(Path::new("other")), OpenFlags::READWRITE).is_err());
        assert!(vfs.open(Some(Path::new("other-journal")), OpenFlags::READWRITE).is_err());

        let db = vfs.open(Some(Path::new("local")), OpenFlags::READWRITE | OpenFlags::CREATE).unwrap();
        let page = vec![0x5Au8; 4096];
        db.write_at(&page, 0).unwrap();
        assert_eq!(db.file_size().unwrap(), 4096);
        assert!(vfs.exists(Path::new("local")).unwrap());

        // Inject corrupt oversized base-26 page 1 record (033e67e): must not panic/overflow,
        // returns short read of 0 bytes with zero-filled output buffer.
        store.write("local", "1", b"zzzzzzzzzzzzzzzzzzzz");
        let mut buf = vec![0xCCu8; 4096];
        let n = db.read_at(&mut buf, 0).unwrap();
        assert_eq!(n, 0);
        assert!(buf.iter().all(|&b| b == 0));
    }

    #[test]
    fn vfs_hot_journal_and_truncate_9621574() {
        let store = Arc::new(MemKvStore::default());
        let vfs = KvVfs::with_store(Arc::clone(&store) as Arc<dyn KvRecordStore>);

        // Write a 2-page db and a hot journal with ':' separator
        let db = vfs.open(Some(Path::new("session")), OpenFlags::READWRITE | OpenFlags::CREATE).unwrap();
        let mut p1 = vec![0u8; 4096];
        p1[..16].copy_from_slice(b"SQLite format 3\0");
        p1[16] = 0x10; // page size 4096
        p1[17] = 0x00;
        db.write_at(&p1, 0).unwrap();
        db.write_at(&vec![0x11u8; 4096], 4096).unwrap();
        assert_eq!(db.file_size().unwrap(), 8192);

        let jrnl = vfs
            .open(Some(Path::new("session-journal")), OpenFlags::READWRITE | OpenFlags::CREATE)
            .unwrap();
        jrnl.write_at(b"journal-data", 0).unwrap();
        jrnl.sync(SyncFlags::Full).unwrap();
        assert!(vfs.exists(Path::new("session-journal")).unwrap());

        // Fresh handle: xSync without writes must NOT delete existing hot journal (9621574)
        let jrnl2 = vfs
            .open(Some(Path::new("session-journal")), OpenFlags::READWRITE)
            .unwrap();
        jrnl2.sync(SyncFlags::Full).unwrap();
        assert!(vfs.exists(Path::new("session-journal")).unwrap());
        assert_eq!(jrnl2.file_size().unwrap(), 12);
        let mut jbuf = [0u8; 16];
        assert_eq!(jrnl2.read_at(&mut jbuf, 0).unwrap(), 12);
        assert_eq!(&jbuf[..12], b"journal-data");
        assert_eq!(&jbuf[12..], &[0, 0, 0, 0]);

        // Fresh db handle: xTruncate before any whole-page read/write derives page size from header (9621574)
        let db2 = vfs
            .open(Some(Path::new("session")), OpenFlags::READWRITE)
            .unwrap();
        db2.lock(LockLevel::Exclusive).unwrap();
        db2.truncate(4096).unwrap();
        assert_eq!(db2.file_size().unwrap(), 4096);
        assert!(store.read_len("session", "2").is_none());
    }
}
