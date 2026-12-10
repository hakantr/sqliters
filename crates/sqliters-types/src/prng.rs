//! Port of `src/random.c` (SQLite 3.54.1): the single process-wide ChaCha20 generator behind
//! `sqlite3_randomness()`, with the test controls PRNG_SAVE / PRNG_RESTORE / PRNG_RESET /
//! PRNG_SEED. C seeds it on first use from the default VFS's xRandomness
//! (`sqlite3OsRandomness`), which in a SQLITE_TEST build (testfixture) yields zeros, so the
//! sequence repeats from run to run.

use std::sync::Mutex;

/// `struct sqlite3PrngType`
#[derive(Clone, Copy)]
struct PrngState {
    /// 64 bytes of chacha20 state
    s: [u32; 16],
    /// Output bytes
    out: [u8; 64],
    /// Output bytes remaining
    n: u8,
}

const ZERO: PrngState = PrngState { s: [0; 16], out: [0; 64], n: 0 };

struct Global {
    prng: PrngState,
    saved: PrngState,
    /// `sqlite3Config.iPrngSeed`
    seed: i32,
    /// The default VFS's xRandomness returns zeros (os_unix.c unixRandomness under SQLITE_TEST).
    zero_entropy: bool,
    /// `randomnessPid` (os_unix.c:314): the pid when unixRandomness last ran.
    randomness_pid: u32,
}

static GLOBAL: Mutex<Global> = Mutex::new(Global { prng: ZERO, saved: ZERO, seed: 0, zero_entropy: false, randomness_pid: 0 });

fn global() -> std::sync::MutexGuard<'static, Global> {
    GLOBAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn qr(x: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize) {
    x[a] = x[a].wrapping_add(x[b]);
    x[d] ^= x[a];
    x[d] = x[d].rotate_left(16);
    x[c] = x[c].wrapping_add(x[d]);
    x[b] ^= x[c];
    x[b] = x[b].rotate_left(12);
    x[a] = x[a].wrapping_add(x[b]);
    x[d] ^= x[a];
    x[d] = x[d].rotate_left(8);
    x[c] = x[c].wrapping_add(x[d]);
    x[b] ^= x[c];
    x[b] = x[b].rotate_left(7);
}

/// `chacha_block()`: the RFC-7539 ChaCha20 block function.
fn chacha_block(input: &[u32; 16]) -> [u8; 64] {
    let mut x = *input;
    for _ in 0..10 {
        qr(&mut x, 0, 4, 8, 12);
        qr(&mut x, 1, 5, 9, 13);
        qr(&mut x, 2, 6, 10, 14);
        qr(&mut x, 3, 7, 11, 15);
        qr(&mut x, 0, 5, 10, 15);
        qr(&mut x, 1, 6, 11, 12);
        qr(&mut x, 2, 7, 8, 13);
        qr(&mut x, 3, 4, 9, 14);
    }
    let mut out = [0u8; 64];
    for i in 0..16 {
        out[i * 4..i * 4 + 4].copy_from_slice(&x[i].wrapping_add(input[i]).to_ne_bytes());
    }
    out
}

/// `sqlite3OsRandomness(sqlite3_vfs_find(0), n, buf)`
fn os_randomness(g: &mut Global, buf: &mut [u8]) {
    if g.seed != 0 {
        buf.fill(0);
        let k = buf.len().min(4);
        buf[..k].copy_from_slice(&g.seed.to_ne_bytes()[..k]);
    } else if g.zero_entropy {
        // unixRandomness(): "randomnessPid = osGetpid(0)"
        g.randomness_pid = std::process::id();
        buf.fill(0);
    } else {
        g.randomness_pid = std::process::id();
        os_entropy(buf);
    }
}

/// unixOpen() (os_unix.c:6636): "Detect a pid change and reset the PRNG": when
/// `randomnessPid` is not the current pid (also before the generator was ever seeded),
/// `randomnessPid = osGetpid(0); sqlite3_randomness(0,0)`.
pub fn unix_open_pid_check() {
    let pid = std::process::id();
    let mut g = global();
    if g.randomness_pid != pid {
        g.randomness_pid = pid;
        g.prng.s[0] = 0;
    }
}

/// `sqlite3_randomness(N, pBuf)`: an empty buffer resets the generator (it re-seeds on next
/// use).
pub fn randomness(buf: &mut [u8]) {
    let mut g = global();
    if buf.is_empty() {
        g.prng.s[0] = 0;
        return;
    }
    if g.prng.s[0] == 0 {
        const CHACHA20_INIT: [u32; 4] = [0x6170_7865, 0x3320_646e, 0x7962_2d32, 0x6b20_6574];
        let mut seed = [0u8; 44];
        os_randomness(&mut g, &mut seed);
        let p = &mut g.prng;
        p.s[..4].copy_from_slice(&CHACHA20_INIT);
        for (i, w) in seed.chunks_exact(4).enumerate() {
            p.s[4 + i] = u32::from_ne_bytes([w[0], w[1], w[2], w[3]]);
        }
        p.s[15] = p.s[12];
        p.s[12] = 0;
        p.n = 0;
    }
    let p = &mut g.prng;
    let mut rest = buf;
    loop {
        let n = usize::from(p.n);
        if rest.len() <= n {
            let k = rest.len();
            rest.copy_from_slice(&p.out[n - k..n]);
            p.n -= k as u8;
            break;
        }
        if n > 0 {
            rest[..n].copy_from_slice(&p.out[..n]);
            rest = &mut rest[n..];
        }
        p.s[12] = p.s[12].wrapping_add(1);
        p.out = chacha_block(&p.s);
        p.n = 64;
    }
}

/// `sqlite3_randomness(8, &v)` read as a native `i64`.
pub fn random_i64() -> i64 {
    let mut b = [0u8; 8];
    randomness(&mut b);
    i64::from_ne_bytes(b)
}

/// `sqlite3_randomness(4, &v)` read as a native `u32`.
pub fn random_u32() -> u32 {
    let mut b = [0u8; 4];
    randomness(&mut b);
    u32::from_ne_bytes(b)
}

/// `sqlite3PrngSaveState()` (SQLITE_TESTCTRL_PRNG_SAVE)
pub fn save_state() {
    let mut g = global();
    g.saved = g.prng;
}

/// `sqlite3PrngRestoreState()` (SQLITE_TESTCTRL_PRNG_RESTORE): without a save this is a reset.
pub fn restore_state() {
    let mut g = global();
    g.prng = g.saved;
}

/// `sqlite3_randomness(0, 0)` (reset_prng_state)
pub fn reset() {
    randomness(&mut []);
}

/// SQLITE_TESTCTRL_PRNG_SEED: `sqlite3Config.iPrngSeed = x` and a reset.
pub fn set_seed(x: i32) {
    global().seed = x;
    reset();
}

/// The default VFS of a SQLITE_TEST build: xRandomness fills zeros (testfixture), so the
/// generator's sequence is the same in every run. Also resets the generator.
pub fn set_zero_entropy(on: bool) {
    let mut g = global();
    // The generator is process-wide, as in C: switching the source again (another harness
    // in the same process) must not restart a sequence other connections are drawing from.
    if g.zero_entropy == on {
        return;
    }
    g.zero_entropy = on;
    g.prng = ZERO;
    g.saved = ZERO;
}

/// The default VFS's xRandomness outside a test build: /dev/urandom, else time and pid.
fn os_entropy(buf: &mut [u8]) {
    use std::io::Read;
    if let Ok(mut f) = std::fs::File::open("/dev/urandom")
        && f.read_exact(buf).is_ok()
    {
        return;
    }
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);
    let pid = u64::from(std::process::id());
    let mut x = t ^ (pid << 32) ^ 0x9e37_79b9_7f4a_7c15;
    for b in buf.iter_mut() {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *b = x as u8;
    }
}
