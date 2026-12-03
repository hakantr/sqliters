//! `json_each`, `json_tree`, `jsonb_each`, and `jsonb_tree` eponymous virtual table modules (`sqlite/src/json.c`).
#![forbid(unsafe_code)]

use sqliters_types::json::JsonEachCursor;
use sqliters_types::{
    ErrorCode, Result, SqliteError, VTabConfigOption, VTabConstraintOp, VTabHostContext,
    VTabIndexInfo, VTabRiskFlags, Value, VirtualCursor, VirtualTable, VirtualTableModule,
};

const JSON_EACH_SCHEMA: &str =
    "CREATE TABLE x(key,value,type,atom,id,parent,fullkey,path,json HIDDEN,root HIDDEN)";

const JEACH_JSON: i32 = 8;
const JEACH_ROOT: i32 = 9;

const IDX_HAS_JSON: i32 = 0x01;
const IDX_HAS_ROOT: i32 = 0x02;

/// Built-in `json_each(json [, root])` eponymous-only virtual table module.
#[derive(Debug, Default, Clone, Copy)]
pub struct JsonEachModule;

/// Built-in `json_tree(json [, root])` eponymous-only virtual table module.
#[derive(Debug, Default, Clone, Copy)]
pub struct JsonTreeModule;

/// Built-in `jsonb_each(json [, root])` eponymous-only virtual table module.
#[derive(Debug, Default, Clone, Copy)]
pub struct JsonbEachModule;

/// Built-in `jsonb_tree(json [, root])` eponymous-only virtual table module.
#[derive(Debug, Default, Clone, Copy)]
pub struct JsonbTreeModule;

macro_rules! impl_json_walk_module {
    ($ty:ty, $name:literal, $is_tree:expr, $as_blob:expr) => {
        impl VirtualTableModule for $ty {
            fn name(&self) -> &str {
                $name
            }

            fn risk_flags(&self) -> VTabRiskFlags {
                VTabRiskFlags::Innocuous
            }

            fn is_eponymous(&self) -> bool {
                true
            }

            fn is_eponymous_only(&self) -> bool {
                true
            }

            fn create(
                &self,
                _ctx: &mut dyn VTabHostContext,
                _args: &[String],
            ) -> Result<Box<dyn VirtualTable>> {
                Err(SqliteError::new(
                    ErrorCode::Error,
                    concat!("no such module: ", $name),
                ))
            }

            fn connect(
                &self,
                ctx: &mut dyn VTabHostContext,
                _args: &[String],
            ) -> Result<Box<dyn VirtualTable>> {
                ctx.declare_vtab(JSON_EACH_SCHEMA).map_err(|err| {
                    // jsonEachConnect returns the declaration failure without a pzErr.
                    if err.code == ErrorCode::Error && err.message == "interrupted" {
                        SqliteError::new(
                            ErrorCode::Error,
                            concat!("vtable constructor failed: ", $name),
                        )
                    } else {
                        err
                    }
                })?;
                let _ = ctx.set_vtab_config(VTabConfigOption::Innocuous);
                Ok(Box::new(JsonWalkTable {
                    is_tree: $is_tree,
                    as_blob_containers: $as_blob,
                }))
            }
        }
    };
}

impl_json_walk_module!(JsonEachModule, "json_each", false, false);
impl_json_walk_module!(JsonTreeModule, "json_tree", true, false);
impl_json_walk_module!(JsonbEachModule, "jsonb_each", false, true);
impl_json_walk_module!(JsonbTreeModule, "jsonb_tree", true, true);

#[derive(Debug, Clone, Copy)]
struct JsonWalkTable {
    is_tree: bool,
    as_blob_containers: bool,
}

impl VirtualTable for JsonWalkTable {
    /// `jsonEachBestIndex()` of json.c (3.54.1), used by the port of C's code generator; the
    /// engine's executor plans with [`Self::best_index`].
    fn best_index_calls(&self, info: &mut VTabIndexInfo, _calls: &mut dyn sqliters_types::VTabIndexInfoCalls) -> Result<()> {
        let mut a_idx = [-1i64; 2]; // Index of constraints for JSON and ROOT
        let mut unusable_mask = 0i32; // Mask of unusable JSON and ROOT constraints
        let mut idx_mask = 0i32; // Mask of usable == constraints JSON and ROOT
        // This implementation assumes that JSON and ROOT are the last two columns in the table
        for (i, c) in info.constraints.iter().enumerate() {
            if c.i_column < JEACH_JSON {
                continue;
            }
            let i_col = (c.i_column - JEACH_JSON) as usize;
            let i_mask = 1i32 << i_col;
            if !c.usable {
                unusable_mask |= i_mask;
            } else if c.op == VTabConstraintOp::Eq {
                a_idx[i_col] = i as i64;
                idx_mask |= i_mask;
            }
        }
        if !info.order_by.is_empty() && info.order_by[0].i_column < 0 && !info.order_by[0].desc {
            info.order_by_consumed = true;
        }

        if (unusable_mask & !idx_mask) != 0 {
            // If there are any unusable constraints on JSON or ROOT, then reject this entire
            // plan
            return Err(SqliteError::new(ErrorCode::Constraint, "unusable json_each/json_tree constraint"));
        }
        if a_idx[0] < 0 {
            // No JSON input. Leave estimatedCost at the huge value that it was initialized to
            // to discourage the query planner from selecting this plan.
            info.idx_num = 0;
        } else {
            info.estimated_cost = 1.0;
            let i = a_idx[0] as usize;
            info.constraint_usage[i].argv_index = 1;
            info.constraint_usage[i].omit = true;
            if a_idx[1] < 0 {
                info.idx_num = 1; // Only JSON supplied. Plan 1
            } else {
                let i = a_idx[1] as usize;
                info.constraint_usage[i].argv_index = 2;
                info.constraint_usage[i].omit = true;
                info.idx_num = 3; // Both JSON and ROOT are supplied. Plan 3
            }
        }
        Ok(())
    }

    fn best_index(&self, info: &mut VTabIndexInfo) -> Result<()> {
        let mut json_idx: Option<usize> = None;
        let mut root_idx: Option<usize> = None;
        let mut unusable_mask = 0i32;

        for (i, c) in info.constraints.iter().enumerate() {
            if c.op != VTabConstraintOp::Eq {
                continue;
            }
            match c.i_column {
                JEACH_JSON => {
                    if c.usable {
                        json_idx = Some(i);
                    } else {
                        unusable_mask |= IDX_HAS_JSON;
                    }
                }
                JEACH_ROOT => {
                    if c.usable {
                        root_idx = Some(i);
                    } else {
                        unusable_mask |= IDX_HAS_ROOT;
                    }
                }
                _ => {}
            }
        }

        let mut idx_num = 0i32;
        let mut argv_pos = 0usize;
        if let Some(ji) = json_idx {
            argv_pos += 1;
            info.constraint_usage[ji].argv_index = argv_pos;
            info.constraint_usage[ji].omit = true;
            idx_num |= IDX_HAS_JSON;
        }
        if let Some(ri) = root_idx {
            argv_pos += 1;
            info.constraint_usage[ri].argv_index = argv_pos;
            info.constraint_usage[ri].omit = true;
            idx_num |= IDX_HAS_ROOT;
        }

        if (unusable_mask & !idx_num) != 0 {
            return Err(SqliteError::new(
                ErrorCode::Constraint,
                "unusable json_each/json_tree constraint",
            ));
        }

        if (idx_num & IDX_HAS_JSON) == 0 {
            info.estimated_cost = 1.0e99;
            info.estimated_rows = 2_147_483_647;
        } else {
            info.estimated_cost = 1.0;
            info.estimated_rows = 25;
            if info.order_by.len() == 1 && info.order_by[0].i_column == -1 && !info.order_by[0].desc
            {
                info.order_by_consumed = true;
            }
        }
        info.idx_num = idx_num;
        Ok(())
    }

    fn open(&self) -> Result<Box<dyn VirtualCursor>> {
        // jsonEachOpen()
        Ok(Box::new(JsonWalkCursor {
            cursor: JsonEachCursor::new(if self.as_blob_containers { 2 } else { 1 }, self.is_tree),
        }))
    }
}

/// The cursor of the json_each virtual table: `JsonEachCursor` of json.c.
#[derive(Debug)]
struct JsonWalkCursor {
    cursor: JsonEachCursor,
}

impl VirtualCursor for JsonWalkCursor {
    /// `jsonEachFilter()`
    fn filter(
        &mut self,
        _ctx: &mut dyn VTabHostContext,
        idx_num: i32,
        _idx_str: Option<&str>,
        args: &[Value],
    ) -> Result<()> {
        // The executor's plan (`best_index`) numbers the plans 1 (JSON) and 2 (ROOT) as bits;
        // jsonEachFilter() uses 1 (JSON) and 3 (JSON and ROOT).
        let idx_num = match idx_num {
            n if n & IDX_HAS_JSON == 0 => 0,
            n if n & IDX_HAS_ROOT != 0 => 3,
            _ => 1,
        };
        self.cursor.filter(idx_num, args)
    }

    fn filter_c(
        &mut self,
        _ctx: &mut dyn VTabHostContext,
        idx_num: i32,
        _idx_str: Option<&str>,
        args: &[Value],
        _in_lists: &[Option<Vec<Value>>],
    ) -> Result<()> {
        // the plan of best_index_calls() (jsonEachBestIndex): idxNum 0, 1 or 3
        self.cursor.filter(idx_num, args)
    }

    /// `jsonEachNext()`
    fn next(&mut self) -> Result<()> {
        self.cursor.next()
    }

    /// `jsonEachEof()`
    fn eof(&self) -> bool {
        self.cursor.eof()
    }

    /// `jsonEachColumn()`
    fn column(&self, col_idx: usize) -> Result<Value> {
        Ok(self.cursor.column(col_idx as i32)?.0)
    }

    fn column_raw_text(&self, col_idx: usize) -> Option<Vec<u8>> {
        self.cursor.column_raw_text(col_idx as i32)
    }

    fn column_subtype(&self, col_idx: usize) -> u8 {
        self.cursor.column_subtype(col_idx as i32)
    }

    /// `jsonEachRowid()`
    fn rowid(&self) -> Result<i64> {
        Ok(self.cursor.rowid())
    }
}
