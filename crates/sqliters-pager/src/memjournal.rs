//! Port of `sqlite/src/memjournal.c`: a journal file that lives in a chunk list in heap memory
//! and is spilled to a real file of the underlying VFS once it grows past `nSpill` bytes.
//!
//! `sqlite3JournalOpen(pVfs, zName, pJfd, flags, nSpill)` is [`journal_open`]:
//! `nSpill == 0` opens the real file at once (memjournal.c:370-372), `nSpill < 0` keeps the
//! content in memory for ever (`sqlite3MemJournalOpen`, memjournal.c:391-393), and
//! `nSpill > 0` starts in memory and flushes to the file when a write ends past `nSpill`
//! (`memjrnlWrite`, memjournal.c:243-251).

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use sqliters_types::{ErrorCode, Result, SqliteError, extended};
use sqliters_vfs::{LockLevel, OpenFlags, SyncFlags, Vfs, VfsFile};

/// `SQLITE_STMTJRNL_SPILL` (global.c:201-203), the default of `sqlite3GlobalConfig.nStmtSpill`.
pub const DEFAULT_STMT_SPILL: i32 = 64 * 1024;

static STMT_SPILL: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(DEFAULT_STMT_SPILL);

/// `sqlite3_config(SQLITE_CONFIG_STMTJRNL_SPILL, n)` (main.c:734-736).
pub fn set_stmt_spill(n: i32) {
    STMT_SPILL.store(n, std::sync::atomic::Ordering::Relaxed);
}

/// `sqlite3Config.nStmtSpill`.
pub fn stmt_spill() -> i32 {
    STMT_SPILL.load(std::sync::atomic::Ordering::Relaxed)
}

/// `8 + MEMJOURNAL_DFLT_FILECHUNKSIZE - sizeof(FileChunk)` (memjournal.c:383-385) with a
/// 16-byte `FileChunk` header: the chunk size of a journal that is never spilled.
const MEM_ONLY_CHUNK_SIZE: usize = 8 + 1024 - 16;

struct Mem {
    /// `MemJournal.nChunkSize`.
    chunk_size: usize,
    /// `MemJournal.nSpill`.
    spill: i32,
    /// `MemJournal.pFirst` list; every chunk is `chunk_size` bytes on the `MemBudget`.
    chunks: Vec<(Vec<u8>, sqliters_types::membudget::MemGuard)>,
    /// `MemJournal.endpoint.iOffset`.
    end: u64,
}

enum State {
    /// `pMethods == &MemJournalMethods`.
    Mem(Mem),
    /// The journal was flushed to (or opened as) a real file.
    Real(Box<dyn VfsFile>),
    /// After `xClose`.
    Closed,
}

/// The `MemJournal` file handle.
pub struct MemJournal {
    vfs: Option<Arc<dyn Vfs>>,
    /// `MemJournal.zJournal`.
    name: Option<PathBuf>,
    /// `MemJournal.flags`.
    flags: OpenFlags,
    state: Mutex<State>,
}

/// `sqlite3JournalOpen`, for a caller that keeps the concrete handle (the sub-journal asks
/// `sqlite3JournalIsInMemory`).
pub fn journal_open_handle(
    vfs: &Arc<dyn Vfs>,
    name: Option<&Path>,
    flags: OpenFlags,
    n_spill: i32,
) -> Result<MemJournal> {
    if n_spill == 0 {
        // "sqlite3OsOpen(pVfs, zName, pJfd, flags, 0)": none of this module's code runs.
        return Ok(MemJournal {
            vfs: Some(Arc::clone(vfs)),
            name: name.map(Path::to_path_buf),
            flags,
            state: Mutex::new(State::Real(vfs.open(name, flags)?)),
        });
    }
    let chunk_size = if n_spill > 0 { n_spill as usize } else { MEM_ONLY_CHUNK_SIZE };
    Ok(MemJournal {
        vfs: Some(Arc::clone(vfs)),
        name: name.map(Path::to_path_buf),
        flags,
        state: Mutex::new(State::Mem(Mem { chunk_size, spill: n_spill, chunks: Vec::new(), end: 0 })),
    })
}

/// `sqlite3JournalOpen` (memjournal.c:353-389).
pub fn journal_open(
    vfs: &Arc<dyn Vfs>,
    name: Option<&Path>,
    flags: OpenFlags,
    n_spill: i32,
) -> Result<Box<dyn VfsFile>> {
    if n_spill == 0 {
        return vfs.open(name, flags);
    }
    Ok(Box::new(journal_open_handle(vfs, name, flags, n_spill)?))
}

/// `sqlite3MemJournalOpen`: `sqlite3JournalOpen(0, 0, pJfd, 0, -1)`.
pub fn mem_journal_open() -> Box<dyn VfsFile> {
    Box::new(MemJournal {
        vfs: None,
        name: None,
        flags: OpenFlags::READWRITE,
        state: Mutex::new(State::Mem(Mem {
            chunk_size: MEM_ONLY_CHUNK_SIZE,
            spill: -1,
            chunks: Vec::new(),
            end: 0,
        })),
    })
}

fn nomem() -> SqliteError {
    SqliteError::with_extended(extended::SQLITE_IOERR_NOMEM, "out of memory")
}

impl Mem {
    /// memjrnlWrite's in-memory branch (memjournal.c:253-304).
    fn write(&mut self, buf: &[u8], offset: u64) -> Result<()> {
        // "if( iOfst>0 && iOfst!=p->endpoint.iOffset ) memjrnlTruncate(pJfd, iOfst);"
        if offset > 0 && offset != self.end {
            self.truncate(offset);
        }
        if offset > self.end {
            // C asserts `iOfst<=p->endpoint.iOffset`; a gap reads back as zeros here.
            let (gap, _guard) = sqliters_types::membudget::alloc_zeroed(
                (offset - self.end) as usize,
                sqliters_types::membudget::Kind::Heap,
            )
            .map_err(|_| nomem())?;
            self.append(&gap)?;
        }
        if offset == 0 && !self.chunks.is_empty() {
            // "memcpy((u8*)p->pFirst->zChunk, zBuf, iAmt)": overwrite at the start. A write
            // that would not fit in the first chunk (C asserts nChunkSize>iAmt) spills
            // over into the following chunks.
            let mut done = 0usize;
            let mut idx = 0usize;
            while done < buf.len() && idx < self.chunks.len() {
                let n = (buf.len() - done).min(self.chunk_size);
                self.chunks[idx].0[..n].copy_from_slice(&buf[done..done + n]);
                done += n;
                idx += 1;
            }
            if done < buf.len() {
                let rest = &buf[done..];
                self.append(rest)?;
            }
            return Ok(());
        }
        self.append(buf)
    }

    /// The `while( nWrite>0 )` loop at the end of the file (memjournal.c:268-300).
    fn append(&mut self, mut buf: &[u8]) -> Result<()> {
        while !buf.is_empty() {
            let chunk_off = (self.end % self.chunk_size as u64) as usize;
            let space = buf.len().min(self.chunk_size - chunk_off);
            if chunk_off == 0 {
                // "New chunk is required to extend the file." (`memjournal.c:278` `sqlite3Malloc`)
                let (chunk, guard) = sqliters_types::membudget::alloc_zeroed(
                    self.chunk_size,
                    sqliters_types::membudget::Kind::Heap,
                )
                .map_err(|_| nomem())?;
                self.chunks.try_reserve(1).map_err(|_| nomem())?;
                self.chunks.push((chunk, guard));
            }
            let last = &mut self.chunks.last_mut().expect("chunk exists").0;
            last[chunk_off..chunk_off + space].copy_from_slice(&buf[..space]);
            buf = &buf[space..];
            self.end += space as u64;
        }
        Ok(())
    }

    /// `memjrnlTruncate` (memjournal.c:310-336).
    fn truncate(&mut self, size: u64) {
        if size < self.end {
            if size == 0 {
                self.chunks.clear();
            } else {
                // keep the chunk that holds byte `size - 1`
                let keep = (size as usize).div_ceil(self.chunk_size);
                self.chunks.truncate(keep);
            }
            self.end = size;
        }
    }

    /// `memjrnlRead` (memjournal.c:75-119).
    fn read(&self, buf: &mut [u8], offset: u64) -> usize {
        if offset >= self.end {
            buf.fill(0);
            return 0;
        }
        let avail = (self.end - offset).min(buf.len() as u64) as usize;
        let mut done = 0usize;
        let mut pos = offset;
        while done < avail {
            let idx = (pos / self.chunk_size as u64) as usize;
            let in_chunk = (pos % self.chunk_size as u64) as usize;
            let n = (avail - done).min(self.chunk_size - in_chunk);
            buf[done..done + n].copy_from_slice(&self.chunks[idx].0[in_chunk..in_chunk + n]);
            done += n;
            pos += n as u64;
        }
        buf[avail..].fill(0);
        avail
    }
}

impl MemJournal {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// `memjrnlCreateFile` (memjournal.c:131-165): open the real file and copy the chunks.
    /// On an error the in-memory state is kept ("restore the original").
    fn create_file(&self, state: &mut State) -> Result<()> {
        let State::Mem(mem) = &*state else { return Ok(()) };
        let vfs = self.vfs.as_ref().expect("a spilling journal has a VFS");
        // "sqlite3OsOpen(copy.pVfs, copy.zJournal, pReal, copy.flags, 0)"
        let real = vfs.open(self.name.as_deref(), self.flags)?;
        let mut off = 0u64;
        for (chunk, _) in &mem.chunks {
            let mut n = chunk.len() as u64;
            if off + n > mem.end {
                n = mem.end - off;
            }
            if let Err(e) = real.write_at(&chunk[..n as usize], off) {
                let mut real = real;
                let _ = real.close();
                return Err(e);
            }
            off += n;
        }
        *state = State::Real(real);
        Ok(())
    }
}

impl VfsFile for MemJournal {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> Result<usize> {
        match &*self.lock() {
            State::Mem(m) => Ok(m.read(buf, offset)),
            State::Real(f) => f.read_at(buf, offset),
            State::Closed => Err(SqliteError::new(ErrorCode::Misuse, "journal is closed")),
        }
    }

    fn write_at(&self, buf: &[u8], offset: u64) -> Result<()> {
        let mut st = self.lock();
        if let State::Mem(m) = &mut *st {
            // "if( p->nSpill>0 && (iAmt+iOfst)>p->nSpill ){ memjrnlCreateFile(p) ..."
            if m.spill > 0 && (buf.len() as u64 + offset) > m.spill as u64 {
                self.create_file(&mut st)?;
            } else {
                return m.write(buf, offset);
            }
        }
        match &*st {
            State::Real(f) => f.write_at(buf, offset),
            _ => Err(SqliteError::new(ErrorCode::Misuse, "journal is closed")),
        }
    }

    fn truncate(&self, size: u64) -> Result<()> {
        match &mut *self.lock() {
            State::Mem(m) => {
                m.truncate(size);
                Ok(())
            }
            State::Real(f) => f.truncate(size),
            State::Closed => Err(SqliteError::new(ErrorCode::Misuse, "journal is closed")),
        }
    }

    /// `memjrnlSync`: a no-op until the real file exists.
    fn sync(&self, flags: SyncFlags) -> Result<()> {
        match &*self.lock() {
            State::Real(f) => f.sync(flags),
            _ => Ok(()),
        }
    }

    fn file_size(&self) -> Result<u64> {
        match &*self.lock() {
            State::Mem(m) => Ok(m.end),
            State::Real(f) => f.file_size(),
            State::Closed => Err(SqliteError::new(ErrorCode::Misuse, "journal is closed")),
        }
    }

    fn lock(&self, level: LockLevel) -> Result<()> {
        match &*MemJournal::lock(self) {
            State::Real(f) => f.lock(level),
            _ => Ok(()),
        }
    }

    fn unlock(&self, level: LockLevel) -> Result<()> {
        match &*MemJournal::lock(self) {
            State::Real(f) => f.unlock(level),
            _ => Ok(()),
        }
    }

    fn lock_level(&self) -> LockLevel {
        match &*MemJournal::lock(self) {
            State::Real(f) => f.lock_level(),
            _ => LockLevel::NoLock,
        }
    }

    /// `memjrnlClose` frees the chunks; a spilled journal closes the real file.
    fn close(&mut self) -> Result<()> {
        let st = self.state.get_mut().unwrap_or_else(|e| e.into_inner());
        let old = std::mem::replace(st, State::Closed);
        match old {
            State::Real(mut f) => f.close(),
            _ => Ok(()),
        }
    }

    fn device_characteristics(&self) -> u32 {
        match &*MemJournal::lock(self) {
            State::Real(f) => f.device_characteristics(),
            _ => 0,
        }
    }

    fn sector_size(&self) -> u32 {
        match &*MemJournal::lock(self) {
            State::Real(f) => f.sector_size(),
            _ => 4096,
        }
    }

    fn is_readonly(&self) -> bool {
        false
    }

    /// `sqlite3JournalIsInMemory` (`memjournal.c:432`).
    fn is_in_memory_journal(&self) -> bool {
        self.is_in_memory()
    }

    /// `sqlite3JournalCreate` (`memjournal.c:399-424`).
    fn journal_create(&self) -> Result<()> {
        let mut st = self.lock();
        let should_create = match &*st {
            State::Mem(m) => {
                let atomic_spill = cfg!(feature = "atomic-write") && m.spill > 0;
                let batch_main = cfg!(feature = "batch-atomic-write")
                    && self.flags.contains(OpenFlags::MAIN_JOURNAL);
                atomic_spill || batch_main
            }
            _ => false,
        };
        if should_create {
            self.create_file(&mut st)?;
        }
        Ok(())
    }
}

impl MemJournal {
    /// `sqlite3JournalIsInMemory` on a `MemJournal`.
    pub fn is_in_memory(&self) -> bool {
        matches!(&*self.lock(), State::Mem(_))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mem_journal_roundtrip_and_truncate() {
        let j = mem_journal_open();
        j.write_at(&[1u8; 600], 0).unwrap();
        j.write_at(&[2u8; 2000], 600).unwrap();
        assert_eq!(j.file_size().unwrap(), 2600);
        let mut b = [0u8; 10];
        assert_eq!(j.read_at(&mut b, 595).unwrap(), 10);
        assert_eq!(b, [1, 1, 1, 1, 1, 2, 2, 2, 2, 2]);
        j.write_at(&[9u8; 4], 0).unwrap();
        j.truncate(1500).unwrap();
        assert_eq!(j.file_size().unwrap(), 1500);
        let mut c = [0u8; 8];
        assert_eq!(j.read_at(&mut c, 1496).unwrap(), 4);
        assert_eq!(&c[..4], &[2, 2, 2, 2]);
        assert_eq!(&c[4..], &[0; 4]);
    }
}
