//! The read-only `fts5_structure` module from the SQLite test fixture.

use super::{
    ErrorCode, Result, SqliteError, VTabConstraintOp, VTabHostContext, VTabIndexInfo, Value,
    VirtualCursor, VirtualTable, VirtualTableModule, fts5_value_bytes,
};
use crate::fts5_index::{Structure, structure_decode};

const STRUCTURE_COLUMN: i32 = 11;

pub struct Fts5StructureModule;

impl VirtualTableModule for Fts5StructureModule {
    fn name(&self) -> &str {
        "fts5_structure"
    }

    fn is_eponymous(&self) -> bool {
        true
    }

    fn is_eponymous_only(&self) -> bool {
        true
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn create(
        &self,
        _ctx: &mut dyn VTabHostContext,
        _args: &[String],
    ) -> Result<Box<dyn VirtualTable>> {
        Err(SqliteError::new(
            ErrorCode::Error,
            "no such module: fts5_structure",
        ))
    }

    fn connect(
        &self,
        ctx: &mut dyn VTabHostContext,
        _args: &[String],
    ) -> Result<Box<dyn VirtualTable>> {
        ctx.declare_vtab(
            "CREATE TABLE xyz(level, segment, merge, segid, leaf1, leaf2, loc1, loc2, \
                              npgtombstone, nentrytombstone, nentry, struct HIDDEN)",
        )?;
        Ok(Box::new(StructureTable))
    }
}

struct StructureTable;

impl VirtualTable for StructureTable {
    fn best_index(&self, info: &mut VTabIndexInfo) -> Result<()> {
        info.estimated_cost = 100.0;
        info.estimated_rows = 100;
        let Some(index) = info.constraints.iter().position(|constraint| {
            constraint.usable
                && constraint.op == VTabConstraintOp::Eq
                && constraint.i_column == STRUCTURE_COLUMN
        }) else {
            return Err(SqliteError::new(ErrorCode::Constraint, "no query solution"));
        };
        let usage = &mut info.constraint_usage[index];
        usage.argv_index = 1;
        usage.omit = true;
        Ok(())
    }

    fn open(&self) -> Result<Box<dyn VirtualCursor>> {
        Ok(Box::new(StructureCursor::default()))
    }
}

#[derive(Default)]
struct StructureCursor {
    structure: Structure,
    level: usize,
    segment: usize,
    rowid: i64,
}

impl StructureCursor {
    fn skip_empty_levels(&mut self) {
        while self
            .structure
            .a_level
            .get(self.level)
            .is_some_and(|level| self.segment >= level.a_seg.len())
        {
            self.level += 1;
            self.segment = 0;
        }
    }
}

impl VirtualCursor for StructureCursor {
    fn filter(
        &mut self,
        _ctx: &mut dyn VTabHostContext,
        _idx_num: i32,
        _idx_str: Option<&str>,
        args: &[Value],
    ) -> Result<()> {
        *self = Self::default();
        let bytes = args.first().and_then(fts5_value_bytes).unwrap_or_default();
        let (_, structure) = structure_decode(&bytes)?;
        self.structure = structure;
        self.rowid = 1;
        self.skip_empty_levels();
        Ok(())
    }

    fn next(&mut self) -> Result<()> {
        self.segment += 1;
        self.rowid += 1;
        self.skip_empty_levels();
        Ok(())
    }

    fn eof(&self) -> bool {
        self.level >= self.structure.a_level.len()
    }

    fn column(&self, col_idx: usize) -> Result<Value> {
        let Some(level) = self.structure.a_level.get(self.level) else {
            return Ok(Value::Null);
        };
        let Some(segment) = level.a_seg.get(self.segment) else {
            return Ok(Value::Null);
        };
        let value = match col_idx {
            0 => self.level as i64,
            1 => self.segment as i64,
            2 => i64::from((self.segment as i32) < level.n_merge),
            3 => i64::from(segment.i_segid),
            4 => i64::from(segment.pgno_first),
            5 => i64::from(segment.pgno_last),
            6 => segment.i_origin1 as i64,
            7 => segment.i_origin2 as i64,
            8 => i64::from(segment.n_pg_tombstone),
            9 => segment.n_entry_tombstone as i64,
            10 => segment.n_entry as i64,
            _ => return Ok(Value::Null),
        };
        Ok(Value::Integer(value))
    }

    fn rowid(&self) -> Result<i64> {
        Ok(self.rowid)
    }
}
