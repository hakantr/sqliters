//! Opt-in pure-`std` RFC 9562 UUID SQL functions (`x-uuid`, U-D04a).
//!
//! Provides `uuid4()`, `uuid4_blob()`, `uuid7()`, `uuid7_blob()`, `uuid_str(x)`,
//! `uuid_blob(x)`, and `uuid_version(x)` with zero external crates and zero `unsafe` code.
#![forbid(unsafe_code)]

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::io::Read;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use sqliters_types::Value;

static FALLBACK_COUNTER: AtomicU64 = AtomicU64::new(1);

struct Uuid7State {
    last_ms: u64,
    seq: u16,
}

static UUID7_STATE: Mutex<Uuid7State> = Mutex::new(Uuid7State { last_ms: 0, seq: 0 });

/// Fill `buf` with cryptographically strong OS entropy (`/dev/urandom` on Unix) with a pure-`std`
/// high-entropy fallback if `/dev/urandom` is unavailable.
fn fill_random_bytes(buf: &mut [u8]) {
    if let Ok(mut f) = std::fs::File::open("/dev/urandom")
        && f.read_exact(buf).is_ok()
    {
        return;
    }
    let mut i = 0usize;
    while i < buf.len() {
        let mut h = RandomState::new().build_hasher();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0u128, |d| d.as_nanos());
        h.write_u128(nanos);
        h.write_u64(FALLBACK_COUNTER.fetch_add(1, Ordering::Relaxed));
        let mut x = h.finish();
        // SplitMix64 finalizer
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        x ^= x >> 31;
        let bytes = x.to_le_bytes();
        let take = (buf.len() - i).min(8);
        buf[i..i + take].copy_from_slice(&bytes[..take]);
        i += take;
    }
}

/// Generate a 16-byte RFC 9562 UUIDv4.
pub fn uuid4_bytes() -> [u8; 16] {
    let mut b = [0u8; 16];
    fill_random_bytes(&mut b);
    b[6] = (b[6] & 0x0f) | 0x40; // version 4
    b[8] = (b[8] & 0x3f) | 0x80; // RFC 9562 variant 10xx
    b
}

/// Generate a 16-byte RFC 9562 UUIDv7 with 48-bit Unix epoch millisecond timestamp and strict
/// monotonic ordering within the same millisecond.
pub fn uuid7_bytes() -> [u8; 16] {
    let mut rand = [0u8; 10];
    fill_random_bytes(&mut rand);
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0u64, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        & 0x0000_ffff_ffff_ffff;

    let (ms, seq) = {
        let mut st = UUID7_STATE.lock().unwrap_or_else(|e| e.into_inner());
        if now_ms > st.last_ms {
            st.last_ms = now_ms;
            // Start in the lower half of the 12-bit space to leave ample monotonic headroom
            // within the millisecond while keeping randomness in `rand_a`.
            let init_seq = ((u16::from(rand[0]) << 8) | u16::from(rand[1])) & 0x07ff;
            st.seq = init_seq;
        } else {
            st.seq = st.seq.wrapping_add(1);
            if st.seq >= 0x1000 {
                st.last_ms = (st.last_ms + 1) & 0x0000_ffff_ffff_ffff;
                st.seq = 0;
            }
        }
        (st.last_ms, st.seq)
    };

    let mut b = [0u8; 16];
    b[0] = ((ms >> 40) & 0xff) as u8;
    b[1] = ((ms >> 32) & 0xff) as u8;
    b[2] = ((ms >> 24) & 0xff) as u8;
    b[3] = ((ms >> 16) & 0xff) as u8;
    b[4] = ((ms >> 8) & 0xff) as u8;
    b[5] = (ms & 0xff) as u8;
    b[6] = 0x70 | (((seq >> 8) & 0x0f) as u8); // version 7 + high 4 bits of rand_a
    b[7] = (seq & 0xff) as u8; // low 8 bits of rand_a
    b[8] = (rand[2] & 0x3f) | 0x80; // RFC 9562 variant 10xx
    b[9..16].copy_from_slice(&rand[3..10]);
    b
}

/// Format a 16-byte UUID into its canonical 36-character lowercase hyphenated string.
pub fn format_uuid(b: &[u8; 16]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(36);
    for (idx, &byte) in b.iter().enumerate() {
        if matches!(idx, 4 | 6 | 8 | 10) {
            out.push('-');
        }
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

#[inline]
fn hex_nibble(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

/// Parse a 32-hex or canonical 36-char hyphenated UUID string (case-insensitive; optional `{...}`
/// braces accepted for SQLite `ext/misc/uuid.c` compatibility).
pub fn parse_uuid_str(s: &str) -> Option<[u8; 16]> {
    let bytes = s.as_bytes();
    let inner = if bytes.len() >= 2 && bytes[0] == b'{' && bytes[bytes.len() - 1] == b'}' {
        &bytes[1..bytes.len() - 1]
    } else {
        bytes
    };
    let mut out = [0u8; 16];
    match inner.len() {
        32 => {
            for i in 0..16 {
                let hi = hex_nibble(inner[i * 2])?;
                let lo = hex_nibble(inner[i * 2 + 1])?;
                out[i] = (hi << 4) | lo;
            }
            Some(out)
        }
        36 => {
            if inner[8] != b'-' || inner[13] != b'-' || inner[18] != b'-' || inner[23] != b'-' {
                return None;
            }
            let mut pos = 0usize;
            for (i, slot) in out.iter_mut().enumerate() {
                if matches!(i, 4 | 6 | 8 | 10) {
                    pos += 1;
                }
                let hi = hex_nibble(inner[pos])?;
                let lo = hex_nibble(inner[pos + 1])?;
                *slot = (hi << 4) | lo;
                pos += 2;
            }
            Some(out)
        }
        _ => None,
    }
}

/// Extract a 16-byte UUID from an SQL `BLOB` (length 16) or `TEXT` (32/36 hex).
pub fn value_to_uuid_bytes(val: &Value) -> Option<[u8; 16]> {
    match val {
        Value::Blob(b) if b.len() == 16 => {
            let mut arr = [0u8; 16];
            arr.copy_from_slice(b);
            Some(arr)
        }
        Value::Text(s) => parse_uuid_str(s),
        Value::RawText(b) => std::str::from_utf8(b).ok().and_then(parse_uuid_str),
        _ => None,
    }
}

/// `uuid_str(x)` SQL function.
pub fn uuid_str_value(val: &Value) -> Value {
    match value_to_uuid_bytes(val) {
        Some(b) => Value::Text(format_uuid(&b)),
        None => Value::Null,
    }
}

/// `uuid_blob(x)` SQL function.
pub fn uuid_blob_value(val: &Value) -> Value {
    match value_to_uuid_bytes(val) {
        Some(b) => Value::Blob(b.to_vec()),
        None => Value::Null,
    }
}

/// `uuid_version(x)` SQL function: returns the 4-bit version integer for valid UUIDs, `NULL`
/// otherwise.
pub fn uuid_version_value(val: &Value) -> Value {
    match value_to_uuid_bytes(val) {
        Some(b) => Value::Integer(i64::from((b[6] >> 4) & 0x0f)),
        None => Value::Null,
    }
}
