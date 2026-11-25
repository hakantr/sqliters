//! The SQLite fixture's read-only `fts5tokenize` module.

use super::{
    Arc, ErrorCode, Fts5AuxRegistry, Fts5TokenizeMode, Result, SqliteError, Tokenizer, VTabConstraintOp,
    VTabHostContext, VTabIndexInfo, Value, VirtualCursor, VirtualTable, VirtualTableModule,
    cfg_dequote_word, fts5_value_bytes,
};

pub struct Fts5TokenizeModule {
    registry: Arc<Fts5AuxRegistry>,
}

impl Fts5TokenizeModule {
    pub fn new(registry: Arc<Fts5AuxRegistry>) -> Self {
        Self { registry }
    }
}

impl VirtualTableModule for Fts5TokenizeModule {
    fn name(&self) -> &str {
        "fts5tokenize"
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn create(
        &self,
        ctx: &mut dyn VTabHostContext,
        args: &[String],
    ) -> Result<Box<dyn VirtualTable>> {
        self.connect(ctx, args)
    }

    fn connect(
        &self,
        ctx: &mut dyn VTabHostContext,
        args: &[String],
    ) -> Result<Box<dyn VirtualTable>> {
        ctx.declare_vtab("CREATE TABLE x(input HIDDEN, token, start, end, position)")?;
        let spec: Vec<_> = args
            .iter()
            .map(|arg| String::from_utf8_lossy(&cfg_dequote_word(arg.as_bytes())).into_owned())
            .collect();
        let tokenizer = self.registry.load_test_tokenizer(&spec).map_err(|_| {
            SqliteError::new(
                ErrorCode::Error,
                format!("vtable constructor failed: {}", ctx.table_name()),
            )
        })?;
        Ok(Box::new(TokenizeTable {
            tokenizer: Arc::new(tokenizer),
        }))
    }
}

struct TokenizeTable {
    tokenizer: Arc<Tokenizer>,
}

impl VirtualTable for TokenizeTable {
    fn best_index(&self, info: &mut VTabIndexInfo) -> Result<()> {
        if let Some(index) = info.constraints.iter().position(|constraint| {
            constraint.usable && constraint.i_column == 0 && constraint.op == VTabConstraintOp::Eq
        }) {
            info.idx_num = 1;
            info.estimated_cost = 1.0;
            info.constraint_usage[index].argv_index = 1;
            info.constraint_usage[index].omit = true;
        }
        Ok(())
    }

    fn open(&self) -> Result<Box<dyn VirtualCursor>> {
        Ok(Box::new(TokenizeCursor {
            tokenizer: Arc::clone(&self.tokenizer),
            input: String::new(),
            rows: Vec::new(),
            index: 0,
        }))
    }
}

struct TokenRow {
    token: String,
    start: i64,
    end: i64,
    position: i64,
}

struct TokenizeCursor {
    tokenizer: Arc<Tokenizer>,
    input: String,
    rows: Vec<TokenRow>,
    index: usize,
}

fn column_text(bytes: &[u8]) -> String {
    let text = bytes.split(|&byte| byte == 0).next().unwrap_or_default();
    String::from_utf8_lossy(text).into_owned()
}

impl VirtualCursor for TokenizeCursor {
    fn filter(
        &mut self,
        _ctx: &mut dyn VTabHostContext,
        idx_num: i32,
        _idx_str: Option<&str>,
        args: &[Value],
    ) -> Result<()> {
        self.index = 0;
        self.rows.clear();
        if idx_num != 1 {
            return Err(SqliteError::new(ErrorCode::Error, "SQL logic error"));
        }
        let bytes = args.first().and_then(fts5_value_bytes).unwrap_or_default();
        self.input = column_text(&bytes);
        self.tokenizer.tokenize(Fts5TokenizeMode::Auxiliary, &bytes, None, &mut |token, start, end, colocated| {
            let position = self.rows.last().map_or(0, |row| row.position + i64::from(!colocated));
            self.rows.push(TokenRow {
                token: column_text(token),
                start: start as i64,
                end: end as i64,
                position,
            });
        })
    }

    fn next(&mut self) -> Result<()> {
        self.index += 1;
        Ok(())
    }

    fn eof(&self) -> bool {
        self.index >= self.rows.len()
    }

    fn column(&self, col_idx: usize) -> Result<Value> {
        let Some(row) = self.rows.get(self.index) else {
            return Ok(Value::Null);
        };
        Ok(match col_idx {
            0 => Value::text(self.input.as_str()),
            1 => Value::text(row.token.as_str()),
            2 => Value::Integer(row.start),
            3 => Value::Integer(row.end),
            4 => Value::Integer(row.position),
            _ => Value::Null,
        })
    }

    fn rowid(&self) -> Result<i64> {
        Ok(self.index as i64 + 1)
    }
}
