//! Calls into virtual-table modules that the statement machine and the schema code make
//! (vtab.c: `sqlite3VtabCallCreate`/`CallDestroy`, `sqlite3VtabSavepoint` before a statement) and
//! the module helper functions (`fts5()`, `rtreecheck()`).
#![forbid(unsafe_code)]

use std::sync::Arc;

use sqliters_types::{
    DatabaseId, ErrorCode, Result, RuntimeValue, SqliteError, Value,
};


use crate::exec_ctx::*;
use crate::vtab_sql::*;

/// vdbe.c `OP_Transaction`: `sqlite3VtabSavepoint(db, SAVEPOINT_BEGIN, p->iStatement-1)` is
/// called before `sqlite3BtreeBeginStmt` — what a module writes from xSavepoint (FTS5 flushes
/// its pending data there) is not part of the statement and stays when the statement is
/// rolled back. The statement's own savepoint is opened by its first write, as before.
pub(crate) fn vtab_savepoint_before_stmt(ctx: &mut ExecContext<'_>, sp_slot: usize) -> Result<()> {
    let saved_slot = ctx.stmt_tx.stmt_sp_slot.take();
    let saved_mask = ctx.stmt_tx.touched_write_mask;
    let res = crate::vtab::vtab_savepoint_all(ctx, sp_slot);
    ctx.stmt_tx.touched_write_mask = saved_mask;
    ctx.stmt_tx.stmt_sp_slot = saved_slot;
    res
}

/// Identifies a virtual table in [`ActivitySummary::other_vtab_cursors`] (FNV-1a of the
/// lower-cased schema and table names; never 0 or 1).
pub(crate) fn vtab_cursor_key(db_name: &str, table_name: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in db_name
        .bytes()
        .chain(std::iter::once(0))
        .chain(table_name.bytes())
    {
        h = (h ^ u64::from(b.to_ascii_lowercase())).wrapping_mul(0x0000_0100_0000_01b3);
    }
    h | 2
}

/// `fts5ApiCallback` (fts5_main.c:3014, trunk 028c36f): runs auxiliary function `name` of
/// FTS5 on the cursor whose `"fts5cursor"` pointer is passed as the first argument.
pub(crate) fn call_fts5_aux(
    ctx: &mut ExecContext<'_>,
    name: &str,
    args: &[RuntimeValue],
) -> Result<Value> {
    let aux = ctx.inner.db_set.vtab_registry().fts5_aux_registry();
    let Some(first) = args.first() else {
        return Err(SqliteError::new(
            ErrorCode::Error,
            format!("unable to use function {name} in the requested context"),
        ));
    };
    let Some(target) = aux.resolve(first.pointer()) else {
        return Err(sqliters_ext::Fts5AuxRegistry::no_such_cursor());
    };
    let rest: Vec<Value> = args[1..].iter().map(|a| a.value.clone()).collect();
    let mut host = crate::vtab::CoreVTabHostContext::new(ctx, &target.db_name, &target.table_name);
    aux.invoke(&mut host, &target, name, &rest)
}











// ============================================================================
// Expression Evaluator (`eval_expr_rt` / `eval_expr`)
// ============================================================================

// ============================================================================
// Table Record <-> Logical Row Helpers & Constraints / Indexes
// ============================================================================

pub(crate) fn eval_rtreecheck(
    ctx: &mut ExecContext<'_>,
    args: &[RuntimeValue],
) -> Result<RuntimeValue> {
    let (db_name, tbl_name) = match args.len() {
        1 => ("main".to_owned(), args[0].value.to_text_lossy()),
        2 => (args[0].value.to_text_lossy(), args[1].value.to_text_lossy()),
        _ => {
            return Err(SqliteError::new(
                ErrorCode::Error,
                "wrong number of arguments to function rtreecheck()",
            ));
        }
    };
    // `rtreeCheckTable` prepares "SELECT * FROM db.tab_rowid" (auxiliary column count; a
    // failure is ignored) and "SELECT * FROM db.tab": when the latter cannot be prepared the
    // function fails with that result code and no message of its own
    // (`sqlite3_result_error_code`), so the text is the one of SQLITE_ERROR.
    let logic_error = || SqliteError::new(ErrorCode::Error, "SQL logic error");
    let Some(db_id) = ctx.inner.db_set.find_db_id(&db_name) else {
        return Err(logic_error());
    };
    ctx.ensure_read_db(db_id, true)?;
    crate::vtab::vtab_flush_shadow_all(ctx)?;
    let column_count = |ctx: &mut ExecContext<'_>, name: &str, allow_vtab: bool| -> Option<i64> {
        use sqliters_codegen::mainapi::SchemaTableKind;
        let info = crate::cgen::c_find_table(ctx.inner, db_id, name)?;
        if info.kind == SchemaTableKind::Ordinary {
            return Some(info.n_col as i64);
        }
        if info.kind == SchemaTableKind::Virtual {
            if !allow_vtab {
                return None;
            }
            let (_, _, declared, _) =
                crate::vtab::ensure_vtab_connected_unheld(ctx, db_id, name, false).ok()??;
            return Some(declared.visible_columns().len() as i64);
        }
        if info.kind == SchemaTableKind::View {
            let _flags = (!allow_vtab).then(|| {
                crate::cgen::ModulePrepFlagsScope::enter(
                    sqliters_codegen::consts::SQLITE_PREPARE_NO_VTAB as u32,
                )
            });
            let q = format!(
                "SELECT * FROM {}.{} LIMIT 1",
                quote_shadow_ident(&db_name),
                quote_shadow_ident(name)
            );
            // (sqlite3_column_count() of the prepared statement)
            return crate::vdbe_host::module_statement_column_count(ctx, &q);
        }
        None
    };
    // rtree.c:4286 (trunk b44d57e): shadow table %_rowid must not be a virtual table.
    let rowid_name = format!("{tbl_name}_rowid");
    if crate::cgen::c_find_table(ctx.inner, db_id, &rowid_name)
        .is_some_and(|info| info.kind == sqliters_codegen::mainapi::SchemaTableKind::Virtual)
    {
        return Err(logic_error());
    }
    let n_aux = column_count(ctx, &rowid_name, false).map_or(0, |n| n - 2);
    let Some(n_col) = column_count(ctx, &tbl_name, true) else {
        return Err(logic_error());
    };
    let n_dim = (n_col - 1 - n_aux) / 2;
    if n_dim < 1 {
        return Ok(RuntimeValue::plain(Value::Text(
            "Schema corrupt or not an rtree".to_owned(),
        )));
    }
    // `check.bInt`: the type of the second column of the first row. The statement is stepped
    // once and finalized; `if( rc!=SQLITE_CORRUPT ) check.rc = rc;` — a corrupt tree is left
    // for the node walk below to describe.
    let first = match query_internal_vtab_sql(
        ctx,
        &format!(
            "SELECT * FROM {}.{} LIMIT 1",
            quote_shadow_ident(&db_name),
            quote_shadow_ident(&tbl_name)
        ),
        &[],
    ) {
        Ok(rows) => rows,
        Err(e) if e.code == ErrorCode::Corrupt => Vec::new(),
        Err(e) if e.code == ErrorCode::Error => return Err(logic_error()),
        Err(e) => return Err(e),
    };
    let is_int = first
        .first()
        .and_then(|r| r.get(1))
        .is_some_and(|v| matches!(v, Value::Integer(_)));
    let report = {
        // rtree.c:3991 (trunk b44d57e): shadow-table queries run with SQLITE_PREPARE_NO_VTAB.
        let _no_vtab = crate::cgen::ModulePrepFlagsScope::enter(
            sqliters_codegen::consts::SQLITE_PREPARE_NO_VTAB as u32,
        );
        sqliters_ext::run_rtreecheck(
            |sql, p| query_internal_vtab_sql(ctx, sql, p),
            &db_name,
            &tbl_name,
            n_dim as usize,
            is_int,
        )
    }
    .map_err(|e| {
        if e.code == ErrorCode::Error {
            logic_error()
        } else {
            e
        }
    })?;
    Ok(RuntimeValue::plain(Value::Text(report)))
}



// ============================================================================
// DDL Executors: `CREATE/DROP TABLE`, `CREATE/DROP INDEX`, `ALTER TABLE`
// ============================================================================

/// `sqlite3VtabCallDestroy(db, iDb, zTab)` (`OP_VDestroy`): SQLITE_LOCKED while a cursor of
/// another statement is open on the table (`pVtab->nRef>0`); else the module's xDestroy runs
/// and the table is disconnected. The program removes it from the schema (OP_DropTable).
pub(crate) fn vtab_call_destroy(ctx: &mut ExecContext<'_>, db_id: DatabaseId, table: &str) -> Result<()> {
    let db_name = ctx
        .inner.db_set
        .slot(db_id)
        .map(|s| s.name.clone())
        .ok_or_else(|| SqliteError::misuse("database slot closed"))?;
    let key = vtab_cursor_key(&db_name, table);
    // (an entry 1 stands for "a virtual table", when more tables have cursors than fit)
    if ctx.activity.other_vtab_cursors.iter().any(|&k| k == key || k == 1) {
        return Err(SqliteError::new(ErrorCode::Locked, "database table is locked"));
    }
    // vtab.c:955 (trunk 0fe0bc3): the table might already be gone if SQL run by a virtual
    // table method dropped it while this DROP TABLE was running.
    if crate::cgen::c_find_table(ctx.inner, db_id, table).is_none() {
        return Ok(());
    }
    crate::vtab::ensure_vtab_connected_unheld(ctx, db_id, table, false)?;
    let mut vt = ctx
        .inner.db_set
        .vtab_registry_mut()
        .checkout_vtab_instance(&db_name, table)
        .map_err(|e| {
            // vtab.c:979, vdbe.c:8730/8787/9029/9103 (trunk ddce6cc/0fe0bc3):
            // an in-progress callback (xOpen/xUpdate/xIntegrity/xBegin/xRename/xDestroy/xSavepoint)
            // holds nRef++, so a recursive DROP TABLE fails with SQLITE_LOCKED.
            if e.code == ErrorCode::Locked {
                SqliteError::new(ErrorCode::Locked, "database table is locked")
            } else {
                e
            }
        })?;
    let destroy_res = {
        let mut host_ctx = crate::vtab::CoreVTabHostContext::new(ctx, &db_name, table);
        crate::vtab::catch_callback_panic("virtual table destroy", || vt.destroy(&mut host_ctx))
    };
    if let Err(e) = destroy_res {
        ctx.inner.db_set.vtab_registry_mut().restore_vtab(&db_name, table, vt);
        return Err(e);
    }
    ctx.inner.db_set.vtab_registry_mut().remove_connected(&db_name, table);
    Ok(())
}

/// `sqlite3VtabCallCreate(db, iDb, zTab, pzErr)` (`OP_VCreate`): the virtual table `table`,
/// read into the schema by the statement's OP_ParseSchema, is created by its module
/// (`vtabCallConstructor` with xCreate) and joins the transaction (`addToVTrans`).
pub(crate) fn vtab_call_create(ctx: &mut ExecContext<'_>, db_id: DatabaseId, table: &str) -> Result<()> {
    let (db_name, module_name, args) = {
        let db_name = ctx
            .inner.db_set
            .slot(db_id)
            .ok_or_else(|| SqliteError::misuse("database slot closed"))?
            .name
            .clone();
        // (OP_VCreate finds the table OP_ParseSchema linked into the schema: vtab.c:1060
        // sqlite3FindTable)
        let def = crate::cgen::c_find_table(ctx.inner, db_id, table)
            .filter(|t| t.kind == sqliters_codegen::mainapi::SchemaTableKind::Virtual)
            .ok_or_else(|| SqliteError::new(ErrorCode::Internal, format!("OP_VCreate: no virtual table {table}")))?;
        (db_name, def.module_name, def.args)
    };
    // "if( pMod==0 || pMod->pModule->xCreate==0 || pMod->pModule->xDestroy==0 )"
    let module = match ctx.inner.db_set.vtab_registry().get_module(&module_name) {
        Some(m) if !m.is_eponymous_only() => m,
        _ => {
            return Err(SqliteError::new(
                ErrorCode::Error,
                format!("no such module: {module_name}"),
            ));
        }
    };
    ctx.inner.db_set.vtab_registry_mut().begin_construct(&db_name, table)?;
    let built = (|| {
        let mut host_ctx = crate::vtab::CoreVTabHostContext::new(ctx, &db_name, table);
        host_ctx.module_has_update = !module.is_read_only();
        let vt = crate::vtab::catch_callback_panic("virtual table create", || {
            module.create(&mut host_ctx, &args)
        })
        .map_err(|e| crate::vtab::constructor_failed(e, table))?;
        let declared = Arc::new(host_ctx.take_declared_schema()?);
        Ok::<_, SqliteError>((vt, declared))
    })();
    ctx.inner.db_set.vtab_registry_mut().end_construct();
    let (vt, declared) = built?;
    // (the catalogue now holds the table and whatever xCreate added)
    if db_id == DatabaseId::TEMP {
        ctx.inner.db_set.reload_temp_schema_preserving_bindings()?;
    } else {
        ctx.inner.db_set
            .slot_mut(db_id)
            .ok_or_else(|| SqliteError::misuse("database slot closed"))?
            .reload_schema()?;
    }
    let shadow_suffixes = module
        .shadow_table_suffixes()
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
    let table_name = crate::cgen::c_find_table(ctx.inner, db_id, table)
        .filter(|t| t.kind == sqliters_codegen::mainapi::SchemaTableKind::Virtual)
        .map_or_else(|| table.to_owned(), |t| t.z_name);
    ctx.inner.db_set
        .vtab_registry_mut()
        .insert_connected(crate::vtab::ConnectedVTabEntry {
            db_name: db_name.clone(),
            table_name: table_name.clone(),
            module_name: module_name.clone(),
            module_risk_flags: module.risk_flags(),
            is_eponymous: module.is_eponymous(),
            is_eponymous_only: module.is_eponymous_only(),
            is_read_only: module.is_read_only(),
            shadow_suffixes,
            declared,
            state: crate::vtab::VTabInstanceState::Available(vt),
            in_tx: false,
            tx_seq: 0,
            instance_id: 0,
            busy_addr: 0,
            busy_caps: None,
            busy_best_index_err: None,
            busy_reentrant_err: None,
            busy_best_index_fn: None,
            p4_id: 0,
            stmt_refs: 0,
            unlock_pending: false,
        });
    // addToVTrans(): the new table joins the transaction without an xBegin call
    ctx.inner.db_set.vtab_registry_mut().mark_joined_tx(&db_name, &table_name);
    crate::vtab::vtab_open_savepoint_after_create(ctx, &db_name, &table_name)?;
    ctx.inner.db_set.rebind_all_collations(&ctx.inner.collations);
    ctx.inner.schema_generation += 1;
    ctx.inner.v1_expire_generation += 1;
    ctx.inner.schema_changed_in_tx = true;
    Ok(())
}

