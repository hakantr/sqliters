//! The `carray` table-valued function (`SQLITE_ENABLE_CARRAY`): a port of `sqlite/src/carray.c`.
//!
//! `SELECT * FROM carray($ptr, 5, 'int32')` returns the values of a C array. Safe Rust has no
//! raw addresses, so the pointer is a [`CarrayMemory`] (`sqlite3_bind_pointer(.., "carray", ..)`)
//! or a [`CarrayBind`] (`sqlite3_carray_bind()`, pointer type `"carray-bind"`).

use sqliters_types::membudget::{self, Kind, MemGuard, NoMem};
use sqliters_types::{
    CarrayBind, CarrayData, CarrayMemory, ErrorCode, Result, RuntimePointer, SqliteError, VTabConstraintOp,
    VTabHostContext, VTabIndexInfo, VTabRiskFlags, Value, VirtualCursor, VirtualTable, VirtualTableModule,
};

/// `azCarrayType`
const CARRAY_TYPES: [&str; 5] = ["int32", "int64", "double", "char*", "struct iovec"];

const CARRAY_INT32: u8 = 0;
const CARRAY_INT64: u8 = 1;
const CARRAY_DOUBLE: u8 = 2;
const CARRAY_TEXT: u8 = 3;

// Column numbers
const CARRAY_COLUMN_POINTER: usize = 1;
const CARRAY_COLUMN_COUNT: usize = 2;
const CARRAY_COLUMN_CTYPE: usize = 3;

/// The `carray` module (`carrayModule`): eponymous only, registered by `sqlite3CarrayRegister()`
/// when `carray` is looked up as a table (build.c:452).
#[derive(Debug, Clone, Copy, Default)]
pub struct CarrayModule;

impl VirtualTableModule for CarrayModule {
    fn name(&self) -> &str {
        "carray"
    }

    fn risk_flags(&self) -> VTabRiskFlags {
        VTabRiskFlags::Normal
    }

    fn is_eponymous(&self) -> bool {
        true
    }

    fn is_eponymous_only(&self) -> bool {
        true
    }

    /// `carrayModule.xCreate` is 0
    fn create(&self, _ctx: &mut dyn VTabHostContext, _args: &[String]) -> Result<Box<dyn VirtualTable>> {
        Err(SqliteError::new(ErrorCode::Error, "no such module: carray"))
    }

    /// `carrayConnect`
    fn connect(&self, ctx: &mut dyn VTabHostContext, _args: &[String]) -> Result<Box<dyn VirtualTable>> {
        ctx.declare_vtab("CREATE TABLE x(value,pointer hidden,count hidden,ctype hidden)")?;
        // pNew = sqlite3_malloc( sizeof(*pNew) ) (carray.c:131): the table object is budgeted
        let guard = charge(std::mem::size_of::<CarrayTable>()).map_err(|_| nomem())?;
        Ok(Box::new(CarrayTable { _guard: guard }))
    }
}

/// The budget share of a heap allocation (`sqlite3_malloc()`): `Err` is `SQLITE_NOMEM`.
fn charge(n: usize) -> std::result::Result<MemGuard, NoMem> {
    membudget::charge(n, Kind::Heap)
}

fn nomem() -> SqliteError {
    SqliteError::new(ErrorCode::NoMem, "out of memory")
}

/// `sqlite3_vtab` as `carrayConnect()` allocates it
#[derive(Debug)]
struct CarrayTable {
    _guard: MemGuard,
}

impl VirtualTable for CarrayTable {
    /// `carrayBestIndex`
    fn best_index(&self, info: &mut VTabIndexInfo) -> Result<()> {
        let mut ptr_idx: Option<usize> = None;
        let mut cnt_idx: Option<usize> = None;
        let mut ctype_idx: Option<usize> = None;
        let mut seen = 0u32; // Bitmask of == constrainted columns
        for (i, c) in info.constraints.iter().enumerate() {
            if c.op != VTabConstraintOp::Eq {
                continue;
            }
            if c.i_column >= 0 {
                seen |= 1 << c.i_column;
            }
            if !c.usable {
                continue;
            }
            match usize::try_from(c.i_column) {
                Ok(CARRAY_COLUMN_POINTER) => ptr_idx = Some(i),
                Ok(CARRAY_COLUMN_COUNT) => cnt_idx = Some(i),
                Ok(CARRAY_COLUMN_CTYPE) => ctype_idx = Some(i),
                _ => {}
            }
        }
        if let Some(p) = ptr_idx {
            info.constraint_usage[p].argv_index = 1;
            info.constraint_usage[p].omit = true;
            info.estimated_cost = 1.0;
            info.estimated_rows = 100;
            info.idx_num = 1;
            if let Some(c) = cnt_idx {
                info.constraint_usage[c].argv_index = 2;
                info.constraint_usage[c].omit = true;
                info.idx_num = 2;
                if let Some(t) = ctype_idx {
                    info.constraint_usage[t].argv_index = 3;
                    info.constraint_usage[t].omit = true;
                    info.idx_num = 3;
                } else if seen & (1 << CARRAY_COLUMN_CTYPE) != 0 {
                    // In a three-argument carray(), we need to know the value of all three
                    // arguments
                    return Err(SqliteError::new(ErrorCode::Constraint, "constraint failed"));
                }
            } else if seen & (1 << CARRAY_COLUMN_COUNT) != 0 {
                // In a two-argument carray(), we need to know the value of both arguments
                return Err(SqliteError::new(ErrorCode::Constraint, "constraint failed"));
            }
        } else {
            info.estimated_cost = 2_147_483_647.0;
            info.estimated_rows = 2_147_483_647;
            info.idx_num = 0;
        }
        Ok(())
    }

    fn best_index_calls(&self, info: &mut VTabIndexInfo, _calls: &mut dyn sqliters_types::VTabIndexInfoCalls) -> Result<()> {
        self.best_index(info)
    }

    fn open(&self) -> Result<Box<dyn VirtualCursor>> {
        // pCur = sqlite3_malloc( sizeof(*pCur) ) (carray.c:151)
        let guard = charge(std::mem::size_of::<CarrayCursor>()).map_err(|_| nomem())?;
        Ok(Box::new(CarrayCursor {
            _guard: guard,
            i_rowid: 0,
            data: None,
            offset: 0,
            i_cnt: 0,
            e_type: CARRAY_INT32,
            pointers: Vec::new(),
        }))
    }
}

/// `struct carray_cursor`
struct CarrayCursor {
    /// the budget share of `sqlite3_malloc( sizeof(*pCur) )`
    _guard: MemGuard,
    i_rowid: i64,
    /// `pPtr`: the block and the byte offset the pointer designates
    data: Option<sqliters_types::CarrayBlock>,
    offset: usize,
    i_cnt: i64,
    e_type: u8,
    pointers: Vec<Option<RuntimePointer>>,
}

/// `%Q` of `sqlite3_mprintf()`
fn quote_q(z: Option<&str>) -> String {
    match z {
        None => "NULL".to_owned(),
        Some(z) => format!("'{}'", z.replace('\'', "''")),
    }
}

fn text_value(bytes: &[u8]) -> Value {
    // sqlite3_result_text(ctx, z, -1, ..): up to the first NUL
    let z = &bytes[..bytes.iter().position(|&c| c == 0).unwrap_or(bytes.len())];
    match std::str::from_utf8(z) {
        Ok(s) => Value::Text(s.to_owned()),
        Err(_) => Value::RawText(z.to_vec()),
    }
}

impl VirtualCursor for CarrayCursor {
    /// `carrayFilter`
    fn filter(&mut self, _ctx: &mut dyn VTabHostContext, idx_num: i32, _idx_str: Option<&str>, argv: &[Value]) -> Result<()> {
        let pointers = std::mem::take(&mut self.pointers);
        self.data = None;
        self.offset = 0;
        self.i_cnt = 0;
        match idx_num {
            1 => {
                let bind = pointers
                    .first()
                    .and_then(Option::as_ref)
                    .and_then(|p| p.downcast_ref::<CarrayBind>("carray-bind"));
                if let Some(b) = bind {
                    self.data = Some(b.data.clone());
                    self.i_cnt = i64::from(b.n_data);
                    self.e_type = (b.flags & 0x07) as u8;
                }
            }
            2 | 3 => {
                let ptr = pointers
                    .first()
                    .and_then(Option::as_ref)
                    .and_then(|p| p.downcast_ref::<CarrayMemory>("carray"));
                if let Some(p) = ptr {
                    self.data = Some(p.block.clone());
                    self.offset = p.offset;
                    self.i_cnt = argv.get(1).map_or(0, Value::to_integer_lossy);
                }
                if idx_num < 3 {
                    self.e_type = CARRAY_INT32;
                } else {
                    let z_type = match argv.get(2) {
                        None | Some(Value::Null) => None,
                        Some(v) => Some(v.to_text_lossy()),
                    };
                    let found = z_type
                        .as_deref()
                        .and_then(|z| CARRAY_TYPES.iter().position(|t| t.eq_ignore_ascii_case(z)));
                    match found {
                        Some(i) => self.e_type = i as u8,
                        None => {
                            return Err(SqliteError::new(
                                ErrorCode::Error,
                                format!("unknown datatype: {}", quote_q(z_type.as_deref())),
                            ));
                        }
                    }
                }
            }
            _ => {}
        }
        self.i_rowid = 1;
        Ok(())
    }

    fn set_arg_pointers(&mut self, pointers: &[Option<RuntimePointer>]) {
        self.pointers.clear();
        self.pointers.extend_from_slice(pointers);
    }

    /// `carrayNext`
    fn next(&mut self) -> Result<()> {
        self.i_rowid += 1;
        Ok(())
    }

    /// `carrayEof`
    fn eof(&self) -> bool {
        self.i_rowid > self.i_cnt
    }

    /// `carrayColumn`
    fn column(&self, col_idx: usize) -> Result<Value> {
        match col_idx {
            CARRAY_COLUMN_POINTER => return Ok(Value::Null),
            CARRAY_COLUMN_COUNT => return Ok(Value::Integer(self.i_cnt)),
            CARRAY_COLUMN_CTYPE => {
                return Ok(match CARRAY_TYPES.get(usize::from(self.e_type)) {
                    Some(t) => Value::Text((*t).to_owned()),
                    None => Value::Null,
                });
            }
            _ => {}
        }
        let Some(block) = &self.data else { return Ok(Value::Null) };
        let guard = block.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let i = (self.i_rowid - 1) as usize;
        Ok(match &*guard {
            CarrayData::Bytes(b) => {
                let width = match self.e_type {
                    CARRAY_INT32 => 4,
                    CARRAY_INT64 | CARRAY_DOUBLE => 8,
                    _ => return Ok(Value::Null),
                };
                let at = self.offset + i * width;
                let Some(raw) = b.get(at..at + width) else { return Ok(Value::Null) };
                match self.e_type {
                    CARRAY_INT32 => Value::Integer(i64::from(i32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]))),
                    CARRAY_INT64 => Value::Integer(i64::from_le_bytes(raw.try_into().unwrap_or([0; 8]))),
                    _ => Value::real(f64::from_le_bytes(raw.try_into().unwrap_or([0; 8]))),
                }
            }
            CarrayData::Text(t) if self.e_type == CARRAY_TEXT => {
                match t.get(self.offset / 8 + i).and_then(Option::as_ref) {
                    Some(z) => text_value(z),
                    None => Value::Null,
                }
            }
            // an array of struct iovec read as char*, ... (not the memory it is in C)
            CarrayData::Blob(t) if self.e_type > CARRAY_TEXT => {
                match t.get(self.offset / 16 + i).and_then(Option::as_ref) {
                    Some(z) => Value::Blob(z.clone()),
                    None => Value::Null,
                }
            }
            _ => Value::Null,
        })
    }

    /// `carrayRowid`
    fn rowid(&self) -> Result<i64> {
        Ok(self.i_rowid)
    }
}
