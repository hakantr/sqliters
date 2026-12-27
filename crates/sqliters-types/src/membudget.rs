//! The memory budget (decision "R+", 2026-12-05; `AGENTS.md`).
//!
//! C SQLite counts every `sqlite3Malloc()` in `mem0`/`sqlite3Stat` (`malloc.c`, `status.c`).
//! This port counts the REAL bytes of the buffers that hold SQLite data (page cache pages,
//! record buffers, sorter buffers ...): the values reported by `sqlite3_memory_used()`,
//! `sqlite3_status()` and friends are therefore the bytes SQLite holds in those buffers, not
//! the sizes of C's malloc blocks. Small fixed allocations (`Box::new`, small `Vec` growth)
//! are not budgeted: stable safe Rust cannot make them fail.
//!
//! A budgeted buffer is allocated through [`alloc_zeroed`] (or charged with [`charge`]):
//!
//! 1. the fault simulation of `test_malloc.c` (`faultsimStep`, `sqlite3_memdebug_fail`) is
//!    asked first, as `faultsimMalloc()` is asked in front of the real `xMalloc()`;
//! 2. the hard heap limit is checked (`mallocWithAlarm()`, `malloc.c`): the charge is
//!    refused when `nUsed >= hardLimit - nFull`;
//! 3. the buffer is reserved with `Vec::try_reserve_exact`;
//! 4. the counters are updated and the soft limit is looked at (`mem0.nearlyFull`).
//!
//! The returned [`MemGuard`] gives the bytes back in `Drop` (RAII), so the counters follow the
//! life of the buffer exactly.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};

/// A budgeted allocation was refused (injected failure, hard limit, or the system said no).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NoMem;

/// `SQLITE_STATUS_*` opcodes (`sqlite.h`).
pub const STATUS_MEMORY_USED: i32 = 0;
pub const STATUS_PAGECACHE_USED: i32 = 1;
pub const STATUS_PAGECACHE_OVERFLOW: i32 = 2;
pub const STATUS_SCRATCH_USED: i32 = 3;
pub const STATUS_SCRATCH_OVERFLOW: i32 = 4;
pub const STATUS_MALLOC_SIZE: i32 = 5;
pub const STATUS_PARSER_STACK: i32 = 6;
pub const STATUS_PAGECACHE_SIZE: i32 = 7;
pub const STATUS_SCRATCH_SIZE: i32 = 8;
pub const STATUS_MALLOC_COUNT: i32 = 9;
const N_STATUS: usize = 10;

static NOW: [AtomicI64; N_STATUS] = [const { AtomicI64::new(0) }; N_STATUS];
static MAX: [AtomicI64; N_STATUS] = [const { AtomicI64::new(0) }; N_STATUS];

/// `mem0.alarmThreshold` and `mem0.hardLimit`.
static SOFT_LIMIT: AtomicI64 = AtomicI64::new(0);
static HARD_LIMIT: AtomicI64 = AtomicI64::new(0);
/// Active heap ceiling from `SQLITE_CONFIG_HEAP` + `memsys5Init()` (`nBlock * szAtom`,
/// `mem5.c:495`). Zero means no fixed-heap cap is active (system allocator). Counts only real
/// budgeted buffers (no phantom bytes).
static HEAP_LIMIT: AtomicI64 = AtomicI64::new(0);

struct HeapConfig {
    /// `sqlite3GlobalConfig.nHeap`
    n_heap: i64,
    /// `sqlite3GlobalConfig.mnReq` (clamped 1..=4096 when `n_heap > 0`, `main.c:607-611`)
    mn_req: i64,
}

static HEAP_CFG: Mutex<HeapConfig> = Mutex::new(HeapConfig { n_heap: 0, mn_req: 0 });
/// `sqlite3GlobalConfig.bMemstat` (`SQLITE_CONFIG_MEMSTATUS`): when off, no counter changes
/// and no limit applies (`sqlite3Malloc()` calls `xMalloc()` directly).
static MEMSTATUS: AtomicBool = AtomicBool::new(true);
/// `mem0.nearlyFull`.
static NEARLY_FULL: AtomicBool = AtomicBool::new(false);

/// `sqlite3StatusUp()` / `sqlite3StatusDown()` / `sqlite3StatusHighwater()`.
fn status_up(op: usize, n: i64) {
    let now = NOW[op].fetch_add(n, Ordering::Relaxed) + n;
    MAX[op].fetch_max(now, Ordering::Relaxed);
}

fn status_down(op: usize, n: i64) {
    NOW[op].fetch_sub(n, Ordering::Relaxed);
}

fn status_highwater(op: usize, n: i64) {
    MAX[op].fetch_max(n, Ordering::Relaxed);
}

/// `sqlite3_status64()` (`status.c`): `(current, highwater)`, or `None` for an unknown opcode
/// (`SQLITE_MISUSE`). `reset` sets the highwater mark to the current value.
pub fn status(op: i32, reset: bool) -> Option<(i64, i64)> {
    if !(0..N_STATUS as i32).contains(&op) {
        return None;
    }
    let op = op as usize;
    let cur = NOW[op].load(Ordering::Relaxed);
    let hi = MAX[op].load(Ordering::Relaxed);
    if reset {
        MAX[op].store(cur, Ordering::Relaxed);
    }
    Some((cur, hi))
}

/// `sqlite3_config(SQLITE_CONFIG_MEMSTATUS, enable)`.
pub fn config_memstatus(enable: bool) {
    MEMSTATUS.store(enable, Ordering::Relaxed);
}

/// `sqlite3_memory_used()`.
pub fn memory_used() -> i64 {
    NOW[STATUS_MEMORY_USED as usize].load(Ordering::Relaxed)
}

/// `sqlite3_memory_highwater(resetFlag)`.
pub fn memory_highwater(reset: bool) -> i64 {
    status(STATUS_MEMORY_USED, reset).map_or(0, |(_, hi)| hi)
}

/// `sqlite3_soft_heap_limit64(n)` (`malloc.c:546`): the prior soft limit; a negative `n` only
/// reads. Under `SQLITE_ENABLE_MEMORY_MANAGEMENT`, calls `sqlite3_release_memory(excess)` when
/// current usage exceeds the new positive soft limit.
pub fn soft_heap_limit64(n: i64) -> i64 {
    let prior = SOFT_LIMIT.load(Ordering::Relaxed);
    if n < 0 {
        return prior;
    }
    let hard = HARD_LIMIT.load(Ordering::Relaxed);
    let n = if hard > 0 && (n > hard || n == 0) { hard } else { n };
    SOFT_LIMIT.store(n, Ordering::Relaxed);
    #[cfg(feature = "memory-management")]
    if n > 0 {
        let used = memory_used();
        if used > n {
            let excess = (used - n).min(i64::from(i32::MAX)) as i32;
            let _ = release_memory(excess);
        }
    }
    NEARLY_FULL.store(n > 0 && n <= memory_used(), Ordering::Relaxed);
    prior
}

#[cfg(feature = "memory-management")]
type ReleaseMemoryHook = fn(i32) -> i32;

#[cfg(feature = "memory-management")]
static RELEASE_MEMORY_HOOK: Mutex<Option<ReleaseMemoryHook>> = Mutex::new(None);
#[cfg(feature = "memory-management")]
static GROUP_N_PURGEABLE: AtomicI64 = AtomicI64::new(0);
#[cfg(feature = "memory-management")]
static GROUP_N_MAX_PAGE: AtomicI64 = AtomicI64::new(0);

/// Registers the page-cache memory releaser called by [`release_memory`]
/// (`sqlite3PcacheReleaseMemory`, `pcache1.c:1285`).
#[cfg(feature = "memory-management")]
pub fn set_release_memory_hook(hook: ReleaseMemoryHook) {
    *RELEASE_MEMORY_HOOK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(hook);
}

/// Adjusts global purgeable page count (`pGroup->nPurgeable`, `pcache1.c:276, 438, 470, 481`).
#[cfg(feature = "memory-management")]
#[inline]
pub fn group_add_purgeable(delta: i64) {
    GROUP_N_PURGEABLE.fetch_add(delta, Ordering::Relaxed);
}

/// Adjusts global purgeable `nMaxPage` sum (`pGroup->nMaxPage`, `pcache1.c:747`).
#[cfg(feature = "memory-management")]
#[inline]
pub fn group_add_max_page(delta: i64) {
    GROUP_N_MAX_PAGE.fetch_add(delta, Ordering::Relaxed);
}

/// `pGroup->nPurgeable + 1 >= pGroup->nMaxPage` (`pcache1.c:934`, trunk `4460306`).
#[cfg(feature = "memory-management")]
#[inline]
pub fn group_over_max_page() -> bool {
    let max_p = GROUP_N_MAX_PAGE.load(Ordering::Relaxed);
    max_p > 0 && GROUP_N_PURGEABLE.load(Ordering::Relaxed) + 1 >= max_p
}

/// `sqlite3_release_memory(n)` (`malloc.c:110-124`): releases up to `n` bytes of clean unpinned
/// page-cache memory when `SQLITE_ENABLE_MEMORY_MANAGEMENT` is enabled, or returns `0` otherwise.
#[allow(unused_variables)]
pub fn release_memory(n: i32) -> i32 {
    #[cfg(not(feature = "memory-management"))]
    {
        0
    }
    #[cfg(feature = "memory-management")]
    {
        thread_local! {
            static IN_RELEASE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        }
        IN_RELEASE.with(|in_rel| {
            if in_rel.replace(true) {
                return 0;
            }
            let hook = *RELEASE_MEMORY_HOOK
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let freed = hook.map_or(0, |f| f(n));
            in_rel.set(false);
            freed
        })
    }
}

/// `sqlite3_hard_heap_limit64(n)` (`malloc.c`): the prior hard limit; a negative `n` only
/// reads. A hard limit below the soft one (or with no soft limit) lowers the soft limit.
pub fn hard_heap_limit64(n: i64) -> i64 {
    let prior = HARD_LIMIT.load(Ordering::Relaxed);
    if n >= 0 {
        HARD_LIMIT.store(n, Ordering::Relaxed);
        let soft = SOFT_LIMIT.load(Ordering::Relaxed);
        if n < soft || soft == 0 {
            SOFT_LIMIT.store(n, Ordering::Relaxed);
        }
    }
    prior
}

/// `sqlite3_config(SQLITE_CONFIG_HEAP, pBuf, nByte, mnReq)` (`main.c:597-625`):
/// `n_byte <= 0` clears the heap configuration; otherwise `mn_req` is clamped to `1..=4096`.
pub fn config_heap(n_byte: i64, mn_req: i64) {
    let mut cfg = HEAP_CFG.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if n_byte <= 0 {
        cfg.n_heap = 0;
        cfg.mn_req = 0;
        HEAP_LIMIT.store(0, Ordering::Relaxed);
    } else {
        let mn = mn_req.clamp(1, 1 << 12);
        cfg.n_heap = n_byte;
        cfg.mn_req = mn;
    }
}

/// `memsys5Init()` (`mem5.c:480-505`), called by `sqlite3_initialize()`: validates the
/// configured heap size against the power-of-two atom size (`szAtom = max(mnReq, sizeof(Mem5Link))`
/// rounded up, `nBlock = nHeap / (szAtom + 1)`), returning `Err(NoMem)` if `nBlock == 0` and
/// otherwise binding the R+ memory budget ceiling to `nBlock * szAtom`.
pub fn init_heap() -> Result<(), NoMem> {
    let (n_heap, mn_req) = {
        let cfg = HEAP_CFG.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        (cfg.n_heap, cfg.mn_req)
    };
    if n_heap <= 0 {
        HEAP_LIMIT.store(0, Ordering::Relaxed);
        return Ok(());
    }
    // mem5.c:488-496: sizeof(Mem5Link) == 2 * sizeof(int*) (16 on 64-bit, 8 on 32-bit).
    let min_atom = (2 * std::mem::size_of::<usize>()) as u64;
    let sz_atom = (mn_req as u64).max(min_atom).next_power_of_two();
    let n_block = (n_heap as u64) / (sz_atom + 1);
    if n_block == 0 {
        HEAP_LIMIT.store(0, Ordering::Relaxed);
        return Err(NoMem);
    }
    let usable = n_block.saturating_mul(sz_atom).min(i64::MAX as u64) as i64;
    HEAP_LIMIT.store(usable, Ordering::Relaxed);
    Ok(())
}

/// `sqlite3HeapNearlyFull()`: `mem0.nearlyFull`.
pub fn heap_nearly_full() -> bool {
    NEARLY_FULL.load(Ordering::Relaxed)
}

// ---------------------------------------------------------------------------------------
// `SQLITE_CONFIG_PAGECACHE`: `pcache1.szSlot/nSlot/nFreeSlot`.

struct PageSlots {
    /// `sqlite3GlobalConfig.szPage` / `nPage` as configured.
    cfg_sz: i64,
    cfg_n: i64,
    /// `pcache1.szSlot`, `nSlot`, `nFreeSlot`, `nReserve`.
    sz: i64,
    n: i64,
    free: i64,
    reserve: i64,
}

static SLOTS: Mutex<PageSlots> =
    Mutex::new(PageSlots { cfg_sz: 0, cfg_n: 20, sz: 0, n: 0, free: 0, reserve: 0 });
/// `pcache1.bUnderPressure`.
static UNDER_PRESSURE: AtomicBool = AtomicBool::new(false);

/// `sqlite3_config(SQLITE_CONFIG_PAGECACHE, buf, sz, n)` followed by the initialization
/// (`sqlite3MallocInit()` + `sqlite3PCacheBufferSetup()`); `sz <= 0` removes the slots.
/// Returns the prior `(szPage, nPage)` of `sqlite3GlobalConfig` as `test_config_pagecache`
/// reports them.
pub fn config_pagecache(sz: i64, n: i64) -> (i64, i64) {
    let mut s = SLOTS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let prior = (s.cfg_sz, s.cfg_n);
    let (sz, n) = if sz < 0 { (0, 0) } else { (sz, n) };
    s.cfg_sz = sz;
    s.cfg_n = n;
    // sqlite3MallocInit(): "if( pPage==0 || szPage<512 || nPage<=0 ) szPage = 0"
    let (sz, n) = if sz < 512 || n <= 0 { (0, 0) } else { (sz & !7, n) };
    s.sz = sz;
    s.n = n;
    s.free = n;
    s.reserve = if n > 90 { 10 } else { n / 10 + 1 };
    UNDER_PRESSURE.store(false, Ordering::Relaxed);
    prior
}

/// `pcache1UnderMemoryPressure()` for a page of `sz_alloc` bytes (`szPage + szExtra`).
pub fn under_memory_pressure(sz_alloc: i64) -> bool {
    let sl = SLOTS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let (nslot, szslot) = (sl.n, sl.sz);
    drop(sl);
    if nslot > 0 && sz_alloc <= szslot {
        UNDER_PRESSURE.load(Ordering::Relaxed)
    } else {
        heap_nearly_full()
    }
}

// ---------------------------------------------------------------------------------------
// Fault simulation (`test_malloc.c` `struct MemFault`).

struct MemFault {
    countdown: i64,
    repeat: i64,
    benign: i64,
    fail: i64,
    enable: bool,
    benign_mode: i64,
}

static FAULT: Mutex<MemFault> =
    Mutex::new(MemFault { countdown: 0, repeat: 0, benign: 0, fail: 0, enable: false, benign_mode: 0 });
/// Quick check so the hot path pays one relaxed load while no fault is armed.
static FAULT_ARMED: AtomicBool = AtomicBool::new(false);

/// `faultsimStep()`: true when this allocation must fail.
fn faultsim_step() -> bool {
    if !FAULT_ARMED.load(Ordering::Relaxed) {
        return false;
    }
    let mut f = FAULT.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if !f.enable {
        return false;
    }
    if f.countdown > 0 {
        f.countdown -= 1;
        return false;
    }
    f.fail += 1;
    if f.benign_mode > 0 {
        f.benign += 1;
    }
    f.repeat -= 1;
    if f.repeat <= 0 {
        f.enable = false;
        FAULT_ARMED.store(false, Ordering::Relaxed);
    }
    true
}

/// `faultsimConfig(nDelay, nRepeat)` after reading the counters: the `(benign, fail)` counts
/// seen since the previous configuration (`sqlite3_memdebug_fail`).
pub fn memdebug_fail(delay: i64, repeat: i64) -> (i64, i64) {
    let mut f = FAULT.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let seen = (f.benign, f.fail);
    f.countdown = delay;
    f.repeat = repeat;
    f.benign = 0;
    f.fail = 0;
    f.enable = delay >= 0;
    f.benign_mode = 0;
    FAULT_ARMED.store(f.enable, Ordering::Relaxed);
    seen
}

/// The process-wide configuration back to the start-up state: no armed fault, no heap limits,
/// no `SQLITE_CONFIG_PAGECACHE` slots, memory statistics on (what a fresh testfixture process
/// has; `sqlite3_shutdown()` + `sqlite3_initialize()` of a script that changed it).
pub fn reset_config() {
    memdebug_fail(-1, 0);
    HARD_LIMIT.store(0, Ordering::Relaxed);
    SOFT_LIMIT.store(0, Ordering::Relaxed);
    NEARLY_FULL.store(false, Ordering::Relaxed);
    MEMSTATUS.store(true, Ordering::Relaxed);
    config_heap(0, 0);
    config_pagecache(0, 0);
}

/// `faultsimPending()`: successes before the next failure, -1 when none is scheduled.
pub fn memdebug_pending() -> i64 {
    let f = FAULT.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if f.enable { f.countdown } else { -1 }
}

/// `faultsimBeginBenign()` / `faultsimEndBenign()`.
pub fn begin_benign() {
    FAULT.lock().unwrap_or_else(std::sync::PoisonError::into_inner).benign_mode += 1;
}

pub fn end_benign() {
    FAULT.lock().unwrap_or_else(std::sync::PoisonError::into_inner).benign_mode -= 1;
}

// ---------------------------------------------------------------------------------------

/// The share of the budget one buffer holds; given back in `Drop`.
#[derive(Debug, Default)]
pub struct MemGuard {
    bytes: usize,
    /// The buffer lives in a `SQLITE_CONFIG_PAGECACHE` slot (not heap).
    slot: bool,
    /// A heap page cache page (counted in `SQLITE_STATUS_PAGECACHE_OVERFLOW`).
    page: bool,
    /// Charged while memory statistics were off: nothing to give back.
    untracked: bool,
}

impl MemGuard {
    pub const fn none() -> Self {
        Self { bytes: 0, slot: false, page: false, untracked: false }
    }

    pub fn bytes(&self) -> usize {
        self.bytes
    }

    /// Bytes currently charged to `SQLITE_STATUS_MEMORY_USED` by this guard (0 if untracked or
    /// backed by a fixed `SQLITE_CONFIG_PAGECACHE` slot).
    pub fn tracked_bytes(&self) -> usize {
        if self.untracked || self.slot {
            0
        } else {
            self.bytes
        }
    }
}

impl Drop for MemGuard {
    fn drop(&mut self) {
        if self.bytes == 0 || self.untracked {
            return;
        }
        let n = self.bytes as i64;
        if self.slot {
            // pcache1Free(): a slot is returned
            status_down(STATUS_PAGECACHE_USED as usize, 1);
            let mut sl = SLOTS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            sl.free += 1;
            UNDER_PRESSURE.store(sl.free < sl.reserve, Ordering::Relaxed);
        } else {
            status_down(STATUS_MEMORY_USED as usize, n);
            status_down(STATUS_MALLOC_COUNT as usize, 1);
            if self.page {
                status_down(STATUS_PAGECACHE_OVERFLOW as usize, n);
            }
        }
    }
}

thread_local! {
    /// `db->mallocFailed`: a budgeted allocation inside an operation that cannot report it
    /// (the register setters of the VDBE) failed. The statement loop looks at it in front of
    /// every opcode and ends the statement with SQLITE_NOMEM.
    static MALLOC_FAILED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// `db->mallocFailed = 1`.
#[cold]
pub fn set_malloc_failed() {
    MALLOC_FAILED.with(|c| c.set(true));
}

/// True (and cleared) when `set_malloc_failed()` was called since the last look.
#[inline]
pub fn take_malloc_failed() -> bool {
    MALLOC_FAILED.with(|c| c.replace(false))
}

/// What a budgeted buffer is, for the status counters.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A page cache page (`pcache1Alloc()`: a `SQLITE_CONFIG_PAGECACHE` slot or an overflow).
    Page,
    /// Any other data buffer (`sqlite3Malloc()`).
    Heap,
}

/// Charge `n` bytes (see the module comment for the order of the checks).
pub fn charge(n: usize, kind: Kind) -> Result<MemGuard, NoMem> {
    if kind == Kind::Page {
        let mut s = SLOTS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if s.n > 0 && (n as i64) <= s.sz && s.free > 0 {
            // pcache1Alloc(): "if( nByte<=pcache1.szSlot ){ p = pcache1.pFree; if( p ){ ..."
            s.free -= 1;
            UNDER_PRESSURE.store(s.free < s.reserve, Ordering::Relaxed);
            drop(s);
            status_highwater(STATUS_PAGECACHE_SIZE as usize, n as i64);
            status_up(STATUS_PAGECACHE_USED as usize, 1);
            return Ok(MemGuard { bytes: n.max(1), slot: true, page: true, untracked: false });
        }
    }
    if !MEMSTATUS.load(Ordering::Relaxed) {
        // sqlite3Malloc(): "else p = sqlite3GlobalConfig.m.xMalloc((int)n)"
        if faultsim_step() {
            return Err(NoMem);
        }
        return Ok(MemGuard { bytes: n.max(1), slot: false, page: false, untracked: true });
    }
    // mallocWithAlarm() (malloc.c): the soft limit sets `nearlyFull`, the hard limit refuses
    status_highwater(STATUS_MALLOC_SIZE as usize, n as i64);
    let soft = SOFT_LIMIT.load(Ordering::Relaxed);
    if soft > 0 {
        let used = memory_used();
        if used >= soft - n as i64 {
            NEARLY_FULL.store(true, Ordering::Relaxed);
            #[cfg(feature = "memory-management")]
            {
                let req = n.min(i32::MAX as usize) as i32;
                let _ = release_memory(req);
            }
            let hard = HARD_LIMIT.load(Ordering::Relaxed);
            if hard != 0 && memory_used() >= hard - n as i64 {
                return Err(NoMem);
            }
        } else {
            NEARLY_FULL.store(false, Ordering::Relaxed);
        }
    }
    let heap_lim = HEAP_LIMIT.load(Ordering::Relaxed);
    if heap_lim > 0 && memory_used() >= heap_lim - n as i64 {
        return Err(NoMem);
    }
    // xMalloc() = faultsimMalloc(): the simulated failure
    if faultsim_step() {
        return Err(NoMem);
    }
    status_up(STATUS_MEMORY_USED as usize, n as i64);
    status_up(STATUS_MALLOC_COUNT as usize, 1);
    if kind == Kind::Page {
        status_highwater(STATUS_PAGECACHE_SIZE as usize, n as i64);
        status_up(STATUS_PAGECACHE_OVERFLOW as usize, n as i64);
    }
    Ok(MemGuard { bytes: n.max(1), slot: false, page: kind == Kind::Page, untracked: false })
}

/// Updates `SQLITE_STATUS_PARSER_STACK` highwater (`parse.y` `yyGrowStack`).
pub fn status_parser_stack_highwater(bytes: usize) {
    if MEMSTATUS.load(Ordering::Relaxed) {
        status_highwater(STATUS_PARSER_STACK as usize, bytes as i64);
    }
}

/// Reserves an empty byte vector with exact capacity `cap` on the budget (no phantom charge
/// when `cap == 0`).
pub fn try_alloc_bytes(cap: usize, kind: Kind) -> Result<(Vec<u8>, MemGuard), NoMem> {
    if cap == 0 {
        return Ok((Vec::new(), MemGuard::none()));
    }
    let guard = charge(cap, kind)?;
    let mut v: Vec<u8> = Vec::new();
    if v.try_reserve_exact(cap).is_err() {
        #[cfg(feature = "memory-management")]
        if SOFT_LIMIT.load(Ordering::Relaxed) > 0 {
            let _ = release_memory(cap.min(i32::MAX as usize) as i32);
            if v.try_reserve_exact(cap).is_ok() {
                return Ok((v, guard));
            }
        }
        return Err(NoMem);
    }
    Ok((v, guard))
}

/// Reserves an empty `Vec<T>` with exact capacity `cap` on the budget (no phantom charge when
/// `cap == 0` or `T` is zero-sized).
pub fn try_alloc_vec<T>(cap: usize, kind: Kind) -> Result<(Vec<T>, MemGuard), NoMem> {
    let bytes = cap.checked_mul(std::mem::size_of::<T>()).ok_or(NoMem)?;
    if bytes == 0 {
        return Ok((Vec::new(), MemGuard::none()));
    }
    let guard = charge(bytes, kind)?;
    let mut v: Vec<T> = Vec::new();
    if v.try_reserve_exact(cap).is_err() {
        #[cfg(feature = "memory-management")]
        if SOFT_LIMIT.load(Ordering::Relaxed) > 0 {
            let _ = release_memory(bytes.min(i32::MAX as usize) as i32);
            if v.try_reserve_exact(cap).is_ok() {
                return Ok((v, guard));
            }
        }
        return Err(NoMem);
    }
    Ok((v, guard))
}

/// Grows `v` to hold at least `additional` more elements, charging `MemBudget` and calling
/// `Vec::try_reserve` only when current capacity is insufficient (zero atomic traffic on the
/// fast path).
#[inline]
pub fn try_reserve_guarded<T>(
    v: &mut Vec<T>,
    guard: &mut MemGuard,
    additional: usize,
    kind: Kind,
) -> Result<(), NoMem> {
    if v.capacity() - v.len() >= additional {
        return Ok(());
    }
    try_reserve_guarded_slow(v, guard, additional, kind)
}

#[cold]
fn try_reserve_guarded_slow<T>(
    v: &mut Vec<T>,
    guard: &mut MemGuard,
    additional: usize,
    kind: Kind,
) -> Result<(), NoMem> {
    let needed = v.len().checked_add(additional).ok_or(NoMem)?;
    let target_cap = needed.max(v.capacity().saturating_mul(2));
    let bytes = target_cap.checked_mul(std::mem::size_of::<T>()).ok_or(NoMem)?;
    let new_guard = charge(bytes, kind)?;
    let reserve_extra = target_cap.saturating_sub(v.len());
    if v.try_reserve(reserve_extra).is_err() {
        #[cfg(feature = "memory-management")]
        if SOFT_LIMIT.load(Ordering::Relaxed) > 0 {
            let _ = release_memory(bytes.min(i32::MAX as usize) as i32);
            if v.try_reserve(reserve_extra).is_ok() {
                *guard = new_guard;
                return Ok(());
            }
        }
        return Err(NoMem);
    }
    *guard = new_guard;
    Ok(())
}

/// A zero-filled buffer of `len` bytes on the budget.
pub fn alloc_zeroed(len: usize, kind: Kind) -> Result<(Vec<u8>, MemGuard), NoMem> {
    if len == 0 {
        return Ok((Vec::new(), MemGuard::none()));
    }
    let (mut v, guard) = try_alloc_bytes(len, kind)?;
    v.resize(len, 0);
    Ok((v, guard))
}
