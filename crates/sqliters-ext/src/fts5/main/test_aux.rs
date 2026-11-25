//! Safe capabilities of a live FTS5 cursor for the SQLite Tcl fixture.

use super::{
    CsrCore, DetailMode, PoslistReader, Result, VTabHostContext, Value, get_varint32, range_err,
};
use std::any::Any;

pub type Fts5TestAuxCallback =
    dyn for<'a> Fn(&mut Fts5TestAuxContext<'a>, &[Value]) -> Result<Value> + Send + Sync;

pub struct Fts5TestAuxContext<'a> {
    cursor: &'a mut CsrCore,
    host: &'a mut dyn VTabHostContext,
    name: &'a str,
}

impl<'a> Fts5TestAuxContext<'a> {
    pub(super) fn new(
        cursor: &'a mut CsrCore,
        host: &'a mut dyn VTabHostContext,
        name: &'a str,
    ) -> Self {
        Self { cursor, host, name }
    }

    pub fn rowid(&self) -> i64 {
        self.cursor.cursor_rowid()
    }

    pub fn column_count(&self) -> i32 {
        self.cursor.api_column_count()
    }

    pub fn row_count(&mut self) -> Result<i64> {
        self.cursor.api_row_count(self.host)
    }

    pub fn column_total_size(&mut self, column: i32) -> Result<i64> {
        self.cursor.api_column_total_size(self.host, column)
    }

    pub fn column_size(&mut self, column: i32) -> Result<i32> {
        self.cursor.api_column_size(self.host, column)
    }

    pub fn column_text(&mut self, column: i32) -> Result<Option<Vec<u8>>> {
        self.cursor.api_column_text(self.host, column)
    }

    pub fn column_locale(&mut self, column: i32) -> Result<Option<Vec<u8>>> {
        self.cursor.api_column_locale(self.host, column)
    }

    pub fn phrase_count(&self) -> i32 {
        self.cursor.api_phrase_count()
    }

    pub fn phrase_size(&self, phrase: i32) -> i32 {
        self.cursor.api_phrase_size(phrase)
    }

    pub fn instance_count(&mut self) -> Result<i32> {
        self.cursor.api_inst_count(self.host)
    }

    pub fn instance(&mut self, index: i32) -> Result<(i32, i32, i32)> {
        self.cursor.api_inst(self.host, index)
    }

    pub fn instance_token(&mut self, index: i32, token: i32) -> Result<Option<Vec<u8>>> {
        self.cursor.api_inst_token(self.host, index, token)
    }

    pub fn query_token(&self, phrase: i32, token: i32) -> Result<Vec<u8>> {
        self.cursor
            .expr_ref(|expr| expr.query_token(phrase, token).map(<[u8]>::to_vec))
            .flatten()
            .ok_or_else(range_err)
    }

    pub fn phrase_positions(&mut self, phrase: i32) -> Result<Vec<(i32, i32)>> {
        let data = self.cursor.csr_poslist(self.host, phrase)?;
        let mut iter = PoslistReader::init(&data, data.len() as i32);
        let mut positions = Vec::new();
        while !iter.b_eof {
            let column = (iter.i_pos >> 32) as i32;
            let position = (iter.i_pos & 0x7fff_ffff) as i32;
            positions.push((column, position));
            iter.next(&data);
        }
        Ok(positions)
    }

    pub fn phrase_columns(&mut self, phrase: i32) -> Result<Vec<i32>> {
        if self.cursor.cfg.detail != DetailMode::Col {
            let mut columns: Vec<_> = self
                .phrase_positions(phrase)?
                .into_iter()
                .map(|(c, _)| c)
                .collect();
            columns.dedup();
            return Ok(columns);
        }
        if phrase < 0 || phrase >= self.phrase_count() {
            return Err(range_err());
        }
        let phrase = phrase as usize;
        let data = if let Some(sorter) = self.cursor.cur_sorter() {
            let end = sorter.a_idx[phrase] as usize;
            let begin = if phrase == 0 {
                0
            } else {
                sorter.a_idx[phrase - 1] as usize
            };
            sorter
                .a_poslist
                .get(begin..end)
                .unwrap_or_default()
                .to_vec()
        } else {
            self.cursor
                .expr_ref(|expr| expr.phrase_collist(phrase).into_owned())
                .unwrap_or_default()
        };
        let mut columns = Vec::new();
        let mut column = 0i32;
        let mut offset = 0;
        while offset < data.len() {
            let (delta, size) = get_varint32(&data, offset);
            column = column.wrapping_add(delta).wrapping_sub(2);
            columns.push(column);
            offset += size;
        }
        Ok(columns)
    }

    pub fn query_phrase(
        &mut self,
        phrase: i32,
        mut callback: impl FnMut(&mut Fts5TestAuxContext<'_>) -> Result<bool>,
    ) -> Result<()> {
        let name = self.name;
        self.cursor
            .api_query_phrase(self.host, phrase, &mut |cursor, host| {
                callback(&mut Fts5TestAuxContext::new(cursor, host, name))
            })
    }

    pub fn tokenize(&self, text: &[u8], emit: &mut dyn FnMut(&[u8], usize, usize)) -> Result<()> {
        self.cursor.cfg.tokenizer.get()?.tokenize(super::Fts5TokenizeMode::Auxiliary, text, None,
            &mut |token, start, end, _| emit(token, start, end))
    }

    pub fn set_auxdata(&mut self, value: Box<dyn Any + Send + Sync>) {
        self.cursor.set_auxdata(self.name.to_owned(), value);
    }

    pub fn auxdata<T: Any + Clone>(&mut self, clear: bool) -> Option<T> {
        let entry = self
            .cursor
            .auxdata
            .iter_mut()
            .find(|entry| entry.aux == self.name)?;
        if clear {
            entry.ptr.take()?.downcast::<T>().ok().map(|value| *value)
        } else {
            entry.ptr.as_ref()?.downcast_ref::<T>().cloned()
        }
    }
}
