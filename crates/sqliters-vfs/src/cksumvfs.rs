//! `cksmvfs`: a VFS shim that keeps an 8-byte checksum in the reserved bytes at the end of every
//! page of a database (a port of `sqlite/ext/misc/cksumvfs.c`, registered by
//! `sqlite3_register_cksumvfs()` as the default VFS on top of the previous default).
//!
//! The shim is a no-op unless the database header's reserve-bytes value (byte 20) is exactly 8.
//! Only main database files are wrapped (`cksmOpen`, cksumvfs.c:`cksmOpen`); journals, WAL files
//! and temporary files go to the underlying VFS untouched. `pPartner` of the C `CksmFile` is
//! never assigned in cksumvfs.c, so there is no partner file here either.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use sqliters_types::{LockGeometry, Result, SqliteError, extended};

use crate::{FetchPage, LockLevel, OpenFlags, ShmOpenOptions, SyncFlags, Vfs, VfsFile, WalShm};

/// `SQLITE_IOCAP_SUBPAGE_READ`
const IOCAP_SUBPAGE_READ: u32 = 0x0000_8000;

/// `cksmCompute` (cksumvfs.c): the checksum of `a`, whose length is a multiple of 8, as the two
/// native-endian 32-bit sums `s1`, `s2`.
fn cksm_compute(a: &[u8]) -> [u8; 8] {
    debug_assert!(a.len() >= 8 && a.len() % 8 == 0 && a.len() <= 65536);
    let (mut s1, mut s2) = (0u32, 0u32);
    for pair in a.chunks_exact(8) {
        let x0 = u32::from_ne_bytes([pair[0], pair[1], pair[2], pair[3]]);
        let x1 = u32::from_ne_bytes([pair[4], pair[5], pair[6], pair[7]]);
        s1 = s1.wrapping_add(x0).wrapping_add(s2);
        s2 = s2.wrapping_add(x1).wrapping_add(s1);
    }
    let mut out = [0u8; 8];
    out[..4].copy_from_slice(&s1.to_ne_bytes());
    out[4..].copy_from_slice(&s2.to_ne_bytes());
    out
}

/// The SQL function `verify_checksum(BLOB)` (cksmVerifyFunc): `None` when the argument is not a
/// page-sized blob, else whether the page's checksum is right.
#[must_use]
pub fn verify_checksum(data: &[u8]) -> Option<bool> {
    let n = data.len();
    if !(512..=65536).contains(&n) || !n.is_power_of_two() {
        return None;
    }
    Some(data[n - 8..] == cksm_compute(&data[..n - 8]))
}

/// `cksm_vfs`: the shim over the VFS that was the default when it was registered.
pub struct CksumVfs {
    orig: Arc<dyn Vfs>,
}

impl CksumVfs {
    /// `cksmRegisterVfs`: the shim over `orig`, the default VFS.
    pub fn new(orig: Arc<dyn Vfs>) -> Self {
        Self { orig }
    }
}

impl Vfs for CksumVfs {
    fn name(&self) -> &str {
        "cksmvfs"
    }

    fn is_sqlite_memdb(&self) -> bool {
        self.orig.is_sqlite_memdb()
    }

    fn temporary_directory_writable(&self, path: &Path) -> bool {
        self.orig.temporary_directory_writable(path)
    }

    fn lock_geometry(&self) -> LockGeometry {
        self.orig.lock_geometry()
    }

    /// `cksm_vfs.mxPathname`
    fn max_pathname(&self) -> usize {
        1024
    }

    /// `cksmOpen`: only a main database gets the shim.
    fn open(&self, path: Option<&Path>, flags: OpenFlags) -> Result<Box<dyn VfsFile>> {
        if !flags.contains(OpenFlags::MAIN_DB) {
            return self.orig.open(path, flags);
        }
        let inner = self.orig.open(path, flags)?;
        Ok(Box::new(CksumFile {
            inner: Some(inner),
            name: path.map(|p| p.to_string_lossy().into_owned()).unwrap_or_default(),
            compute: AtomicBool::new(false),
            verify: AtomicBool::new(false),
        }))
    }

    fn delete(&self, path: &Path, sync_dir: bool) -> Result<()> {
        self.orig.delete(path, sync_dir)
    }

    fn delete_existing(&self, path: &Path, sync_dir: bool) -> Result<()> {
        self.orig.delete_existing(path, sync_dir)
    }

    fn exists(&self, path: &Path) -> Result<bool> {
        self.orig.exists(path)
    }

    fn full_pathname(&self, path: &Path) -> Result<PathBuf> {
        self.orig.full_pathname(path)
    }

    fn randomness(&self, buf: &mut [u8]) {
        self.orig.randomness(buf);
    }

    fn sleep(&self, microseconds: u64) {
        self.orig.sleep(microseconds);
    }

    fn current_time_int64(&self) -> i64 {
        self.orig.current_time_int64()
    }

    fn current_unix_millis(&self) -> i64 {
        self.orig.current_unix_millis()
    }
}

/// `CksmFile`
struct CksumFile {
    inner: Option<Box<dyn VfsFile>>,
    /// `zFName`
    name: String,
    /// `computeCksm`: true to compute checksums (always when the reserve size is 8)
    compute: AtomicBool,
    /// `verifyCksm`: true to verify checksums
    verify: AtomicBool,
}

impl CksumFile {
    fn sub(&self) -> &dyn VfsFile {
        self.inner.as_deref().expect("cksumvfs file used after close")
    }

    /// `cksmSetFlags`
    fn set_flags(&self, has_correct_reserve_size: bool) {
        if has_correct_reserve_size != self.compute.load(Ordering::Relaxed) {
            self.compute.store(has_correct_reserve_size, Ordering::Relaxed);
            self.verify.store(has_correct_reserve_size, Ordering::Relaxed);
        }
    }

    /// The header test of `cksmRead` / `cksmWrite`: the first 100+ bytes of a database file.
    fn note_header(&self, buf: &[u8], offset: u64) {
        if offset == 0 && buf.len() >= 100 && (buf.starts_with(b"SQLite format 3\0") || buf.starts_with(b"ZV-")) {
            self.set_flags(buf[20] == 8);
        }
    }

    /// `cksmWrite`: the page with its checksum, `None` when the write is not checksummed.
    fn checksummed(&self, buf: &[u8], offset: u64) -> Option<Vec<u8>> {
        self.note_header(buf, offset);
        // If the write size is appropriate for a database page and checksums were ever enabled,
        // it is safe to compute them: the reserve size never decreases (cksumvfs.c cksmWrite).
        if buf.len() >= 512 && self.compute.load(Ordering::Relaxed) {
            let mut page = buf.to_vec();
            let n = page.len();
            let sum = cksm_compute(&page[..n - 8]);
            page[n - 8..].copy_from_slice(&sum);
            return Some(page);
        }
        None
    }
}

impl VfsFile for CksumFile {
    /// `cksmRead`
    fn read_at(&self, buf: &mut [u8], offset: u64) -> Result<usize> {
        let n = self.sub().read_at(buf, offset)?;
        if n == buf.len() {
            self.note_header(buf, offset);
            // verify the checksum of a complete database page when verification is enabled
            let amt = buf.len();
            if amt >= 512 && amt.is_power_of_two() && self.verify.load(Ordering::Relaxed) {
                let sum = cksm_compute(&buf[..amt - 8]);
                if buf[amt - 8..] != sum {
                    sqliters_types::test_diagnostics::log(extended::SQLITE_IOERR_DATA, || {
                        format!("checksum fault offset {offset} of \"{}\"", self.name)
                    });
                    return Err(SqliteError::with_extended(
                        extended::SQLITE_IOERR_DATA,
                        sqliters_types::ErrorCode::IoErr.as_str(),
                    ));
                }
            }
        }
        Ok(n)
    }

    fn write_at(&self, buf: &[u8], offset: u64) -> Result<()> {
        match self.checksummed(buf, offset) {
            Some(page) => self.sub().write_at(&page, offset),
            None => self.sub().write_at(buf, offset),
        }
    }

    fn write_at_lent(&self, buf: &[u8], offset: u64, lent: &mut dyn sqliters_types::LentSql) -> Result<()> {
        match self.checksummed(buf, offset) {
            Some(page) => self.sub().write_at_lent(&page, offset, lent),
            None => self.sub().write_at_lent(buf, offset, lent),
        }
    }

    fn truncate(&self, size: u64) -> Result<()> {
        self.sub().truncate(size)
    }

    fn truncate_lent(&self, size: u64, lent: &mut dyn sqliters_types::LentSql) -> Result<()> {
        self.sub().truncate_lent(size, lent)
    }

    fn sync(&self, flags: SyncFlags) -> Result<()> {
        self.sub().sync(flags)
    }

    fn sync_lent(&self, flags: SyncFlags, lent: &mut dyn sqliters_types::LentSql) -> Result<()> {
        self.sub().sync_lent(flags, lent)
    }

    fn file_size(&self) -> Result<u64> {
        self.sub().file_size()
    }

    fn best_effort_file_size(&self) -> Result<u64> {
        self.sub().best_effort_file_size()
    }

    fn lock(&self, level: LockLevel) -> Result<()> {
        self.sub().lock(level)
    }

    fn unlock(&self, level: LockLevel) -> Result<()> {
        self.sub().unlock(level)
    }

    fn check_reserved_lock(&self) -> Result<bool> {
        self.sub().check_reserved_lock()
    }

    fn lock_level(&self) -> LockLevel {
        self.sub().lock_level()
    }

    fn lock_state_for_diagnostics(&self) -> Result<Option<LockLevel>> {
        self.sub().lock_state_for_diagnostics()
    }

    fn lock_readonly_wal_exclusive(&self, shm: &WalShm) -> Option<Result<()>> {
        self.sub().lock_readonly_wal_exclusive(shm)
    }

    fn notify_sync(&self, super_journal: Option<&Path>) -> Result<()> {
        self.sub().notify_sync(super_journal)
    }

    fn notify_commit_phase_two(&self) -> Result<()> {
        self.sub().notify_commit_phase_two()
    }

    fn persist_wal_mode(&self, mode: &mut i32) -> Option<Result<()>> {
        self.sub().persist_wal_mode(mode)
    }

    fn powersafe_overwrite_mode(&self, mode: &mut i32) -> Option<Result<()>> {
        self.sub().powersafe_overwrite_mode(mode)
    }

    fn has_moved(&self) -> Result<bool> {
        self.sub().has_moved()
    }

    /// `cksmFileControl` SQLITE_FCNTL_VFSNAME: `sqlite3_mprintf("cksm/%z", ...)`
    fn vfs_name_stack(&self) -> Option<String> {
        self.sub().vfs_name_stack().map(|inner| format!("cksm/{inner}"))
    }

    fn temp_filename(&self) -> Option<String> {
        self.sub().temp_filename()
    }

    fn mmap_size(&self, new_limit: i64) -> Result<Option<i64>> {
        self.sub().mmap_size(new_limit)
    }

    fn set_chunk_size(&self, size: u32) -> Result<()> {
        self.sub().set_chunk_size(size)
    }

    fn file_control_int(&self, op: i32, arg: &mut i32) -> Option<Result<()>> {
        self.sub().file_control_int(op, arg)
    }

    #[cfg(feature = "rbu-code")]
    fn file_control_rbu(&self, bridge: &Arc<crate::rbu_vfs::RbuVfsBridge>) -> Result<()> {
        self.sub().file_control_rbu(bridge)
    }

    #[cfg(feature = "rbu-code")]
    fn file_control_rbucnt(&self, bridge: &Arc<crate::rbu_vfs::RbuVfsBridge>) -> Result<()> {
        self.sub().file_control_rbucnt(bridge)
    }

    fn size_hint(&self, size: u64) -> Result<()> {
        self.sub().size_hint(size)
    }

    fn size_hint_lent(&self, size: u64, lent: &mut dyn sqliters_types::LentSql) -> Result<()> {
        self.sub().size_hint_lent(size, lent)
    }

    /// `cksmFileControl` SQLITE_FCNTL_PRAGMA for `checksum_verification` (cksumvfs.c): a value
    /// switches verification (only while checksums are computed) and the answer is the state.
    /// (`page_size` with a value on a checksummed database is answered by C with an OK that sets
    /// no result; the pragma interface here has no way to say that.)
    fn pragma_file_control(&self, name: &str, value: Option<&str>) -> Result<Option<String>> {
        if name.eq_ignore_ascii_case("checksum_verification") {
            if let Some(arg) = value {
                let lower = arg.to_ascii_lowercase();
                let on = matches!(arg.as_bytes().first(), Some(b'1'..=b'9'))
                    || lower.starts_with("enable")
                    || lower == "yes"
                    || lower == "on";
                self.verify.store(on && self.compute.load(Ordering::Relaxed), Ordering::Relaxed);
            }
            return Ok(Some(u8::from(self.verify.load(Ordering::Relaxed)).to_string()));
        }
        self.sub().pragma_file_control(name, value)
    }

    fn io_methods_version(&self) -> i32 {
        self.sub().io_methods_version()
    }

    fn supports_fetch(&self) -> bool {
        self.sub().supports_fetch()
    }

    /// `cksmFetch`: no mapped pages while checksums are computed
    fn fetch(&self, offset: u64, amount: usize) -> Result<Option<FetchPage>> {
        if self.compute.load(Ordering::Relaxed) {
            return Ok(None);
        }
        self.sub().fetch(offset, amount)
    }

    fn unfetch_all(&self) -> Result<()> {
        self.sub().unfetch_all()
    }

    fn close(&mut self) -> Result<()> {
        match self.inner.take() {
            Some(mut f) => f.close(),
            None => Ok(()),
        }
    }

    fn open_wal_shm(&self) -> Result<WalShm> {
        self.sub().open_wal_shm()
    }

    fn open_wal_shm_with_options(&self, options: ShmOpenOptions) -> Result<WalShm> {
        self.sub().open_wal_shm_with_options(options)
    }

    fn supports_wal_shm(&self) -> bool {
        self.sub().supports_wal_shm()
    }

    /// `cksmDeviceCharacteristics`: `devchar & ~SQLITE_IOCAP_SUBPAGE_READ`
    fn device_characteristics(&self) -> u32 {
        self.sub().device_characteristics() & !IOCAP_SUBPAGE_READ
    }

    fn sector_size(&self) -> u32 {
        self.sub().sector_size()
    }

    fn is_readonly(&self) -> bool {
        self.sub().is_readonly()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checksum_of_a_page_verifies() {
        let mut page = vec![0u8; 512];
        for (i, b) in page.iter_mut().enumerate().take(504) {
            *b = (i * 7) as u8;
        }
        let sum = cksm_compute(&page[..504]);
        page[504..].copy_from_slice(&sum);
        assert_eq!(verify_checksum(&page), Some(true));
        page[3] ^= 1;
        assert_eq!(verify_checksum(&page), Some(false));
        assert_eq!(verify_checksum(&page[..500]), None);
    }
}
