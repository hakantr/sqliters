//! The memory a `"carray"` typed pointer designates (`sqlite3_bind_pointer(.., "carray", ..)`
//! in C). Safe Rust has no raw addresses, so the test fixture's `intarray_addr` and friends
//! allocate a block here and `inttoptr()` hands out pointers into it; `carray()` reads the
//! elements and `remember()` writes into them.

use std::sync::{Arc, Mutex};

/// A block of memory shared between the pointers into it.
pub type CarrayBlock = Arc<Mutex<Vec<u8>>>;

/// A `"carray"` pointer: a block and the byte offset it points at.
#[derive(Debug, Clone)]
pub struct CarrayMemory {
    pub block: CarrayBlock,
    pub offset: usize,
}

impl CarrayMemory {
    /// A pointer to the start of a new block holding `bytes`.
    #[must_use]
    pub fn new(bytes: Vec<u8>) -> Self {
        Self { block: Arc::new(Mutex::new(bytes)), offset: 0 }
    }

    /// `*(sqlite3_int64*)ptr = v`; a write that does not fit in the block is ignored.
    pub fn write_i64(&self, v: i64) {
        let mut b = self.block.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(dst) = b.get_mut(self.offset..self.offset + 8) {
            dst.copy_from_slice(&v.to_le_bytes());
        }
    }
}
