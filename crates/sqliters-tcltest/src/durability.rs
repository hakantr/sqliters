//! Deterministic durability test device. Named files have a working image and
//! an image last made durable by an explicit barrier.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use sqliters_types::{ErrorCode, LockGeometry, Result, SqliteError, extended};
use sqliters_vfs::{
    LockLevel, MemoryVfs, OpenFlags, ShmOpenOptions, SyncFlags, Vfs, VfsFile, WalShm,
};

pub(crate) struct DurabilityVfs {
    live: MemoryVfs,
    state: Arc<Mutex<DeviceState>>,
    sector_size: u32,
    characteristics: u32,
}

#[derive(Default)]
struct DeviceState {
    stable: HashMap<PathBuf, Vec<u8>>,
    names: HashMap<PathBuf, Arc<()>>,
    sync_failure: Option<SyncFailure>,
    lost: bool,
}

struct SyncFailure {
    path: PathBuf,
    remaining: usize,
}

struct DurabilityFile {
    live: Box<dyn VfsFile>,
    state: Arc<Mutex<DeviceState>>,
    name: Option<(PathBuf, Arc<()>)>,
    sector_size: u32,
    characteristics: u32,
}

fn active_device(state: &Mutex<DeviceState>) -> Result<MutexGuard<'_, DeviceState>> {
    let state = state
        .lock()
        .map_err(|_| SqliteError::new(ErrorCode::Internal, "durability device lock poisoned"))?;
    if state.lost {
        return Err(SqliteError::new(
            ErrorCode::IoErr,
            "durability device lost power",
        ));
    }
    Ok(state)
}

impl DurabilityVfs {
    pub(crate) fn new(geometry: LockGeometry, sector_size: u32, characteristics: u32) -> Self {
        Self {
            live: MemoryVfs::with_lock_geometry(geometry),
            state: Arc::new(Mutex::new(DeviceState::default())),
            sector_size,
            characteristics,
        }
    }

    /// Fail the selected sync before it promotes any bytes from this file.
    pub(crate) fn fail_sync(&self, path: &Path, nth: usize) -> Result<()> {
        if nth == 0 {
            return Err(SqliteError::misuse("sync failure index starts at one"));
        }
        active_device(&self.state)?.sync_failure = Some(SyncFailure {
            path: path.to_owned(),
            remaining: nth,
        });
        Ok(())
    }

    /// Bring up fresh files, locks and WAL-index memory from the durable images.
    /// The caller can keep its old connection alive across the boundary.
    pub(crate) fn power_loss(&self) -> Result<Arc<Self>> {
        let recovered = Self::new(self.lock_geometry(), self.sector_size, self.characteristics);
        let mut old = active_device(&self.state)?;
        let mut fresh = active_device(&recovered.state)?;
        for (path, image) in &old.stable {
            let mut file = recovered
                .live
                .open(Some(path), OpenFlags::READWRITE | OpenFlags::CREATE)?;
            file.write_at(image, 0)?;
            file.close()?;
            fresh.names.insert(path.clone(), Arc::new(()));
        }
        fresh.stable = std::mem::take(&mut old.stable);
        old.lost = true;
        drop(fresh);
        Ok(Arc::new(recovered))
    }
}

impl Vfs for DurabilityVfs {
    fn name(&self) -> &str {
        "durability"
    }

    fn lock_geometry(&self) -> LockGeometry {
        self.live.lock_geometry()
    }

    fn open(&self, path: Option<&Path>, flags: OpenFlags) -> Result<Box<dyn VfsFile>> {
        let mut state = active_device(&self.state)?;
        let live = self.live.open(path, flags)?;
        let name = path
            .filter(|path| {
                *path != Path::new(":memory:") && !flags.contains(OpenFlags::DELETEONCLOSE)
            })
            .map(|path| {
                let identity = state
                    .names
                    .entry(path.to_owned())
                    .or_insert_with(|| Arc::new(()));
                (path.to_owned(), Arc::clone(identity))
            });
        Ok(Box::new(DurabilityFile {
            live,
            state: Arc::clone(&self.state),
            name,
            sector_size: self.sector_size,
            characteristics: self.characteristics,
        }))
    }

    fn delete(&self, path: &Path, sync_dir: bool) -> Result<()> {
        let mut state = active_device(&self.state)?;
        self.live.delete(path, sync_dir)?;
        state.names.remove(path);
        if sync_dir {
            state.stable.remove(path);
        }
        Ok(())
    }

    fn exists(&self, path: &Path) -> Result<bool> {
        let _device = active_device(&self.state)?;
        self.live.exists(path)
    }

    fn full_pathname(&self, path: &Path) -> Result<PathBuf> {
        self.live.full_pathname(path)
    }
}

impl DurabilityFile {
    fn current_path<'a>(&'a self, state: &DeviceState) -> Option<&'a Path> {
        let (path, identity) = self.name.as_ref()?;
        state
            .names
            .get(path)
            .is_some_and(|current| Arc::ptr_eq(current, identity))
            .then_some(path.as_path())
    }
}

impl VfsFile for DurabilityFile {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> Result<usize> {
        let _device = active_device(&self.state)?;
        self.live.read_at(buf, offset)
    }

    fn write_at(&self, buf: &[u8], offset: u64) -> Result<()> {
        let _device = active_device(&self.state)?;
        self.live.write_at(buf, offset)
    }

    fn truncate(&self, size: u64) -> Result<()> {
        let _device = active_device(&self.state)?;
        self.live.truncate(size)
    }

    fn sync(&self, flags: SyncFlags) -> Result<()> {
        let mut state = active_device(&self.state)?;
        let Some(path) = self.current_path(&state) else {
            return self.live.sync(flags);
        };
        if let Some(failure) = &mut state.sync_failure
            && failure.path.as_path() == path
        {
            failure.remaining -= 1;
            if failure.remaining == 0 {
                state.sync_failure = None;
                return Err(SqliteError::with_extended(
                    extended::SQLITE_IOERR_FSYNC,
                    ErrorCode::IoErr.as_str(),
                ));
            }
        }
        self.live.sync(flags)?;
        let no_memory = || SqliteError::new(ErrorCode::NoMem, ErrorCode::NoMem.as_str());
        let len = usize::try_from(self.live.file_size()?).map_err(|_| no_memory())?;
        let mut image = Vec::new();
        image.try_reserve_exact(len).map_err(|_| no_memory())?;
        image.resize(len, 0);
        if self.live.read_at(&mut image, 0)? != len {
            return Err(SqliteError::with_extended(
                extended::SQLITE_IOERR_SHORT_READ,
                ErrorCode::IoErr.as_str(),
            ));
        }
        state.stable.insert(path.to_owned(), image);
        Ok(())
    }

    fn file_size(&self) -> Result<u64> {
        let _device = active_device(&self.state)?;
        self.live.file_size()
    }

    fn has_moved(&self) -> Result<bool> {
        let device = active_device(&self.state)?;
        Ok(self.name.is_some() && self.current_path(&device).is_none())
    }

    fn lock(&self, level: LockLevel) -> Result<()> {
        let _device = active_device(&self.state)?;
        self.live.lock(level)
    }

    fn unlock(&self, level: LockLevel) -> Result<()> {
        self.live.unlock(level)
    }

    fn check_reserved_lock(&self) -> Result<bool> {
        let _device = active_device(&self.state)?;
        self.live.check_reserved_lock()
    }

    fn lock_level(&self) -> LockLevel {
        self.live.lock_level()
    }

    fn close(&mut self) -> Result<()> {
        self.live.close()
    }

    fn open_wal_shm_with_options(&self, options: ShmOpenOptions) -> Result<WalShm> {
        let _device = active_device(&self.state)?;
        self.live.open_wal_shm_with_options(options)
    }

    fn supports_wal_shm(&self) -> bool {
        self.live.supports_wal_shm()
    }

    fn sector_size(&self) -> u32 {
        self.sector_size
    }

    fn device_characteristics(&self) -> u32 {
        self.characteristics
    }

    fn is_readonly(&self) -> bool {
        self.live.is_readonly()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TempTestDir;
    use sqliters_core::Connection;
    use std::fs::{self, OpenOptions};
    use std::io::{self, Write};
    use std::path::Component;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    const FLAGS: OpenFlags = OpenFlags(OpenFlags::READWRITE.0 | OpenFlags::CREATE.0);
    const CHILD_PHASE: &str = "SQLITERS_DURABILITY_TEST_CHILD_PHASE";
    const CHILD_TEST: &str = "durability::tests::wal_recovery_after_child_exit";
    const POWER_LOSS_EXIT: i32 = 255;
    const LEDGER_DB: &str = "ledger.db";

    fn device() -> Arc<DurabilityVfs> {
        Arc::new(DurabilityVfs::new(LockGeometry::PRODUCTION, 512, 0))
    }

    fn assert_rows(db: &Connection, expected: &[i64]) {
        let result = db.query("SELECT id FROM ledger ORDER BY id", &[]).unwrap();
        let actual: Vec<_> = result
            .rows
            .iter()
            .map(|row| row.get_i64(0).unwrap())
            .collect();
        assert_eq!(actual, expected);
        let check = db.query("PRAGMA integrity_check", &[]).unwrap();
        assert_eq!(check.rows.len(), 1);
        assert_eq!(check.rows[0].get_str(0), Some("ok"));
    }

    fn wal_ledger(vfs: &Arc<DurabilityVfs>, path: &Path, durable_wal_setup: bool) -> Connection {
        let db = Connection::open_with_vfs(vfs.clone(), Some(path), FLAGS).unwrap();
        // The initial journal-mode change is a rollback transaction. EXTRA
        // makes its journal unlink durable before the WAL workload begins.
        db.execute_batch(if durable_wal_setup {
            "PRAGMA synchronous=EXTRA;"
        } else {
            "PRAGMA synchronous=FULL;"
        })
        .unwrap();
        let mode = db.query("PRAGMA journal_mode=WAL", &[]).unwrap();
        assert_eq!(mode.rows[0].get_str(0), Some("wal"));
        db.execute_batch(
            "PRAGMA synchronous=FULL;
             PRAGMA wal_autocheckpoint=0;
             CREATE TABLE ledger(id INTEGER PRIMARY KEY);
             INSERT INTO ledger VALUES(1);",
        )
        .unwrap();
        db
    }

    fn export_stable_images(device: &DurabilityVfs, directory: &Path) -> io::Result<()> {
        let mut state = active_device(&device.state).map_err(io::Error::other)?;
        for (path, image) in &state.stable {
            let mut parts = path.components();
            let name = match (parts.next(), parts.next()) {
                (Some(Component::Normal(name)), None) => name,
                _ => return Err(io::Error::other("expected a simple durability image name")),
            };
            let mut file = OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(directory.join(name))?;
            file.write_all(image)?;
            file.sync_all()?;
        }
        state.lost = true;
        Ok(())
    }

    fn run_power_loss_child(phase: &str) -> ! {
        let (commit, durable_wal_setup) = match phase {
            "pending" => (false, true),
            "commit" => (true, true),
            "retained" => (true, false),
            _ => panic!("unexpected durability child phase: {phase:?}"),
        };
        let directory = std::env::current_dir().unwrap();
        assert!(fs::read_dir(&directory).unwrap().next().is_none());
        let vfs = device();
        let writer = wal_ledger(&vfs, Path::new(LEDGER_DB), durable_wal_setup);
        writer
            .execute_batch("PRAGMA cache_spill=OFF; BEGIN; INSERT INTO ledger VALUES(2);")
            .unwrap();
        if commit {
            writer.execute_batch("COMMIT;").unwrap();
        }
        assert_rows(&writer, &[1, 2]);

        export_stable_images(&vfs, &directory).unwrap();
        // Leave the real writer alive across loss so close cannot checkpoint or roll back.
        std::process::exit(POWER_LOSS_EXIT);
    }

    fn assert_retained_journal_recovery(directory: &Path) {
        let path = directory.join(LEDGER_DB);
        let journal = directory.join("ledger.db-journal");
        let wal = directory.join("ledger.db-wal");
        assert!(journal.is_file());
        let readonly = Connection::open_with_flags(&path, OpenFlags::READONLY).unwrap();
        let error = readonly
            .query("SELECT id FROM ledger ORDER BY id", &[])
            .unwrap_err();
        assert_eq!(error.extended_code, extended::SQLITE_READONLY_ROLLBACK);
        assert_eq!(error.message, ErrorCode::ReadOnly.as_str());
        drop(readonly);
        assert!(journal.is_file());
        assert!(wal.is_file());

        let reader = Connection::open_with_flags(path, OpenFlags::READWRITE).unwrap();
        let mode = reader.query("PRAGMA journal_mode", &[]).unwrap();
        assert_eq!(mode.rows[0].get_str(0), Some("delete"));
        let schema = reader
            .query("SELECT name FROM sqlite_schema WHERE type='table'", &[])
            .unwrap();
        assert!(schema.rows.is_empty());
        let check = reader.query("PRAGMA integrity_check", &[]).unwrap();
        assert_eq!(check.rows[0].get_str(0), Some("ok"));
        assert!(!journal.exists());
        assert!(!wal.exists());
    }

    #[test]
    fn power_loss_retains_only_synchronized_data_and_names() {
        let vfs = device();
        let path = Path::new("data.txt");
        let file = vfs.open(Some(path), FLAGS).unwrap();
        file.write_at(b"pear", 0).unwrap();
        file.sync(SyncFlags::Normal).unwrap();
        file.truncate(3).unwrap();
        file.sync(SyncFlags::Normal).unwrap();
        file.write_at(b"plum", 0).unwrap();
        file.truncate(1).unwrap();
        assert_eq!(file.file_size().unwrap(), 1);

        let volatile = Path::new("volatile.txt");
        vfs.open(Some(volatile), FLAGS).unwrap();
        assert!(vfs.exists(volatile).unwrap());

        let removed = Path::new("removed.txt");
        vfs.open(Some(removed), FLAGS)
            .unwrap()
            .sync(SyncFlags::Normal)
            .unwrap();
        vfs.delete(removed, true).unwrap();

        let removed_without_barrier = Path::new("unsynced-delete.txt");
        let retired = vfs.open(Some(removed_without_barrier), FLAGS).unwrap();
        retired.sync(SyncFlags::Normal).unwrap();
        vfs.delete(removed_without_barrier, false).unwrap();
        vfs.open(Some(removed_without_barrier), FLAGS).unwrap();
        retired.write_at(b"retired handle", 0).unwrap();
        assert!(retired.has_moved().unwrap());
        retired.sync(SyncFlags::Normal).unwrap();

        let recovered = vfs.power_loss().unwrap();
        assert!(file.sync(SyncFlags::Normal).is_err());
        let open = recovered.open(Some(path), OpenFlags::READONLY).unwrap();
        let mut output = [0u8; 4];
        assert_eq!(open.read_at(&mut output, 0).unwrap(), 3);
        assert_eq!(&output, b"pea\0");
        assert!(!recovered.exists(volatile).unwrap());
        assert!(!recovered.exists(removed).unwrap());
        assert_eq!(
            recovered
                .open(Some(removed_without_barrier), OpenFlags::READONLY)
                .unwrap()
                .file_size()
                .unwrap(),
            0,
        );
    }

    #[test]
    fn wal_recovery_keeps_committed_sql_rows_without_closing_the_writer() {
        let path = Path::new("ledger.db");
        let vfs = device();
        let db = wal_ledger(&vfs, path, true);
        db.execute_batch("BEGIN; INSERT INTO ledger VALUES(2);")
            .unwrap();
        assert_rows(&db, &[1, 2]);
        let recovered = vfs.power_loss().unwrap();
        let reader = Connection::open_with_vfs(recovered.clone(), Some(path), FLAGS).unwrap();
        assert_rows(&reader, &[1]);

        reader
            .execute_batch("PRAGMA synchronous=FULL; INSERT INTO ledger VALUES(2);")
            .unwrap();
        let recovered_again = recovered.power_loss().unwrap();
        let reader_again = Connection::open_with_vfs(recovered_again, Some(path), FLAGS).unwrap();
        assert_rows(&reader_again, &[1, 2]);
        drop((db, reader));
    }

    #[test]
    fn wal_recovery_after_child_exit() {
        if let Some(phase) = std::env::var_os(CHILD_PHASE) {
            run_power_loss_child(phase.to_str().expect("valid durability child phase"));
        }

        let directory = TempTestDir::new("wal_durability_child");
        for (phase, expected) in [
            ("pending", Some(&[1][..])),
            ("commit", Some(&[1, 2][..])),
            ("retained", None),
        ] {
            let child_directory = directory.path.join(phase);
            fs::create_dir(&child_directory).unwrap();
            let mut child = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", CHILD_TEST])
                .env(CHILD_PHASE, phase)
                .current_dir(&child_directory)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            let deadline = Instant::now() + Duration::from_secs(10);
            while child.try_wait().unwrap().is_none() {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    child.wait().unwrap();
                    panic!("durability child timed out in phase {phase}");
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            let child = child.wait_with_output().unwrap();
            assert_eq!(
                child.status.code(),
                Some(POWER_LOSS_EXIT),
                "phase {phase}: stdout={:?}, stderr={:?}",
                String::from_utf8_lossy(&child.stdout),
                String::from_utf8_lossy(&child.stderr),
            );
            assert!(
                fs::metadata(child_directory.join("ledger.db-wal"))
                    .unwrap()
                    .len()
                    > 32
            );
            if let Some(expected) = expected {
                assert!(!child_directory.join("ledger.db-journal").exists());
                let reader = Connection::open_with_flags(
                    child_directory.join(LEDGER_DB),
                    OpenFlags::READWRITE,
                )
                .unwrap();
                assert_rows(&reader, expected);
            } else {
                assert_retained_journal_recovery(&child_directory);
            }
        }
    }

    #[test]
    fn failed_wal_sync_leaves_the_last_durable_commit() {
        let path = Path::new("ledger.db");
        let vfs = device();
        let db = wal_ledger(&vfs, path, true);
        vfs.fail_sync(Path::new("ledger.db-wal"), 1).unwrap();
        let err = db
            .execute_batch("INSERT INTO ledger VALUES(2);")
            .unwrap_err();
        assert_eq!(err.extended_code, extended::SQLITE_IOERR_FSYNC);

        let recovered = vfs.power_loss().unwrap();
        let reader = Connection::open_with_vfs(recovered, Some(path), FLAGS).unwrap();
        assert_rows(&reader, &[1]);
        drop(db);
    }

    #[test]
    fn extra_sync_commits_the_rollback_journal_removal() {
        let path = Path::new("ledger.db");
        let vfs = device();
        let db = Connection::open_with_vfs(vfs.clone(), Some(path), FLAGS).unwrap();
        db.execute_batch(
            "PRAGMA journal_mode=DELETE;
             PRAGMA synchronous=EXTRA;
             CREATE TABLE ledger(id INTEGER PRIMARY KEY);
             INSERT INTO ledger VALUES(1);",
        )
        .unwrap();
        let journal = Path::new("ledger.db-journal");
        assert!(!vfs.exists(journal).unwrap());
        let recovered = vfs.power_loss().unwrap();
        assert!(!recovered.exists(journal).unwrap());
        let reader = Connection::open_with_vfs(recovered, Some(path), FLAGS).unwrap();
        assert_rows(&reader, &[1]);
        drop(db);
    }
}
