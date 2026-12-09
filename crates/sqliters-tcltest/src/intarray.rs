//! Port of `src/test_intarray.c`: the `intarray` virtual table module of the test fixture and its
//! Tcl commands `sqlite3_intarray_create` and `sqlite3_intarray_bind`.
//!
//! C hands the Tcl script the address of a `sqlite3_intarray`; here a handle is the text
//! `ptr:0x...` of a stand-in address naming an entry of [`ARRAYS`].

use std::cell::RefCell;
use std::sync::{Arc, Mutex, PoisonError};

use sqliters_types::{
    Result, VTabHostContext, VTabIndexInfo, Value, VirtualCursor, VirtualTable, VirtualTableModule,
};

/// `struct sqlite3_intarray`: the content (`n` and `a[]`; `xFree` is the drop of the `Vec`).
type IntArray = Arc<Mutex<Vec<i64>>>;

thread_local! {
    /// The intarray objects `sqlite3_intarray_create` made, in creation order.
    static ARRAYS: RefCell<Vec<IntArray>> = const { RefCell::new(Vec::new()) };
}

const PTR_BASE: u64 = 0x5620_0000_0000;
const PTR_STRIDE: u64 = 0x20;

/// `sqlite3TestMakePointerStr()` of the `n`th array.
fn ptr_text(n: usize) -> String {
    format!("ptr:0x{:x}", PTR_BASE + n as u64 * PTR_STRIDE)
}

/// `sqlite3TestTextToPtr()` of a handle made by [`ptr_text`].
fn array_of(text: &str) -> Option<IntArray> {
    let addr = u64::from_str_radix(text.strip_prefix("ptr:0x").or_else(|| text.strip_prefix("0x"))?, 16).ok()?;
    let off = addr.checked_sub(PTR_BASE)?;
    if off % PTR_STRIDE != 0 {
        return None;
    }
    ARRAYS.with(|a| a.borrow().get((off / PTR_STRIDE) as usize).cloned())
}

/// `intarrayModule`: `pAux` is the array the module was created for.
struct IntArrayModule {
    name: String,
    content: IntArray,
}

struct IntArrayTable {
    content: IntArray,
}

struct IntArrayCursor {
    content: IntArray,
    /// `intarray_cursor.i`
    i: usize,
}

impl IntArrayCursor {
    fn n(&self) -> usize {
        self.content.lock().unwrap_or_else(PoisonError::into_inner).len()
    }
}

impl VirtualTableModule for IntArrayModule {
    fn name(&self) -> &str {
        &self.name
    }

    /// `intarrayCreate()` (also `xConnect`): "CREATE TABLE x(value INTEGER PRIMARY KEY)".
    fn create(&self, ctx: &mut dyn VTabHostContext, _args: &[String]) -> Result<Box<dyn VirtualTable>> {
        ctx.declare_vtab("CREATE TABLE x(value INTEGER PRIMARY KEY)")?;
        Ok(Box::new(IntArrayTable { content: Arc::clone(&self.content) }))
    }

    fn connect(&self, ctx: &mut dyn VTabHostContext, args: &[String]) -> Result<Box<dyn VirtualTable>> {
        self.create(ctx, args)
    }
}

impl VirtualTable for IntArrayTable {
    /// `intarrayBestIndex()` sets nothing.
    fn best_index(&self, _info: &mut VTabIndexInfo) -> Result<()> {
        Ok(())
    }

    /// `intarrayOpen()`
    fn open(&self) -> Result<Box<dyn VirtualCursor>> {
        Ok(Box::new(IntArrayCursor { content: Arc::clone(&self.content), i: 0 }))
    }
}

impl VirtualCursor for IntArrayCursor {
    /// `intarrayFilter()`
    fn filter(&mut self, _ctx: &mut dyn VTabHostContext, _idx_num: i32, _idx_str: Option<&str>, _args: &[Value]) -> Result<()> {
        self.i = 0;
        Ok(())
    }

    /// `intarrayNext()`
    fn next(&mut self) -> Result<()> {
        self.i += 1;
        Ok(())
    }

    /// `intarrayEof()`
    fn eof(&self) -> bool {
        self.i >= self.n()
    }

    /// `intarrayColumn()`: no result is set when the cursor is past the end (NULL).
    fn column(&self, _col_idx: usize) -> Result<Value> {
        let a = self.content.lock().unwrap_or_else(PoisonError::into_inner);
        Ok(a.get(self.i).map_or(Value::Null, |v| Value::Integer(*v)))
    }

    /// `intarrayRowid()`
    fn rowid(&self) -> Result<i64> {
        Ok(self.i as i64)
    }
}

/// `sqlite3_intarray_create(db, zName, &p)` + `test_intarray_create()`: register the module
/// `zName` for a new array and create `temp.zName` with it; the result is the array's handle.
pub(crate) fn create(conn: &sqliters_core::Connection, name: &str) -> std::result::Result<String, sqliters_types::SqliteError> {
    let content: IntArray = Arc::new(Mutex::new(Vec::new()));
    conn.register_module(Arc::new(IntArrayModule { name: name.to_owned(), content: Arc::clone(&content) }))?;
    // zSql = sqlite3_mprintf("CREATE VIRTUAL TABLE temp.%Q USING %Q", zName, zName)
    let q = |s: &str| format!("'{}'", s.replace('\'', "''"));
    conn.execute_batch(&format!("CREATE VIRTUAL TABLE temp.{} USING {}", q(name), q(name)))?;
    let n = ARRAYS.with(|a| {
        let mut a = a.borrow_mut();
        a.push(content);
        a.len() - 1
    });
    Ok(ptr_text(n))
}

/// `sqlite3_intarray_bind()`: replace the content of the array the handle names. `None`: the
/// handle names no array.
pub(crate) fn bind(handle: &str, values: Vec<i64>) -> Option<()> {
    let array = array_of(handle)?;
    *array.lock().unwrap_or_else(PoisonError::into_inner) = values;
    Some(())
}
