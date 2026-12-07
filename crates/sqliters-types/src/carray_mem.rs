//! The memory a `"carray"` typed pointer designates (`sqlite3_bind_pointer(.., "carray", ..)`
//! in C), and the payload of a `"carray-bind"` pointer (`sqlite3_carray_bind()`). Safe Rust has
//! no raw addresses, so the test fixture's `intarray_addr` and friends allocate a block here and
//! `inttoptr()` hands out pointers into it; `carray()` reads the elements and `remember()`
//! writes into them.

use std::sync::{Arc, Mutex};

/// What a block holds: the bytes of an `int` / `sqlite3_int64` / `double` array (little-endian),
/// an array of `char*` (`None` is a NULL pointer) or of `struct iovec` (`None` is a NULL
/// `iov_base`).
#[derive(Debug, Clone)]
pub enum CarrayData {
    Bytes(Vec<u8>),
    Text(Vec<Option<Vec<u8>>>),
    Blob(Vec<Option<Vec<u8>>>),
}

/// A block of memory shared between the pointers into it.
pub type CarrayBlock = Arc<Mutex<CarrayData>>;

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
        Self::from_data(CarrayData::Bytes(bytes))
    }

    /// A pointer to the start of a new block holding `data`.
    #[must_use]
    pub fn from_data(data: CarrayData) -> Self {
        Self { block: Arc::new(Mutex::new(data)), offset: 0 }
    }

    /// `*(sqlite3_int64*)ptr = v`; a write that does not fit in the block is ignored.
    pub fn write_i64(&self, v: i64) {
        let mut b = self.block.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let CarrayData::Bytes(b) = &mut *b
            && let Some(dst) = b.get_mut(self.offset..self.offset + 8)
        {
            dst.copy_from_slice(&v.to_le_bytes());
        }
    }
}

/// `struct carray_bind`, the `"carray-bind"` pointer of `sqlite3_carray_bind()`.
#[derive(Debug, Clone)]
pub struct CarrayBind {
    pub data: CarrayBlock,
    /// `nData`
    pub n_data: i32,
    /// `mFlags`
    pub flags: i32,
    /// The budget shares of the buffers `sqlite3_carray_bind_v2()` keeps: the `carray_bind`
    /// object (carray.c:462) and, for `SQLITE_TRANSIENT`, its copy of the data (carray.c:490).
    /// Given back when the last clone of the pointer goes away (`carrayBindDel()`).
    pub guards: Arc<Vec<crate::membudget::MemGuard>>,
}

/// The addresses the test fixture hands to Tcl (`testPointerToString()` of test1.c): each
/// array it allocates gets a name `ptr:0x...`, which `inttoptr()` turns back into the pointer.
static TEST_POINTERS: Mutex<Vec<(String, CarrayMemory)>> = Mutex::new(Vec::new());

/// `testPointerToString()`: the name of a pointer to `mem`, or `0` for no pointer.
pub fn test_pointer_to_string(mem: Option<CarrayMemory>) -> String {
    let Some(mem) = mem else { return "0".to_owned() };
    let mut t = TEST_POINTERS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let addr = Arc::as_ptr(&mem.block) as usize + mem.offset;
    let name = format!("ptr:{addr:#x}");
    t.retain(|(n, _)| *n != name);
    t.push((name.clone(), mem));
    name
}

/// `testStringToPointer()`
#[must_use]
pub fn test_string_to_pointer(name: &str) -> Option<CarrayMemory> {
    if name.starts_with('0') {
        return None;
    }
    let t = TEST_POINTERS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    t.iter().find(|(n, _)| n == name).map(|(_, m)| m.clone())
}
