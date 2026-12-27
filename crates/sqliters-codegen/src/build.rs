//! `build.c`: the statement shell of the code generator (`sqlite3FinishCoding`,
//! `sqlite3CodeVerifySchema`, `sqlite3BeginWriteOperation`, `sqlite3MayAbort`) and the
//! transaction-control statements (BEGIN, COMMIT, ROLLBACK, SAVEPOINT, RELEASE).

use sqliters_vdbe::pf;
use sqliters_vdbe::opcodes::*;
use sqliters_vdbe::vdbeaux::{MakeReady, P4, Program};

use crate::consts::*;
use crate::exprcode::sqlite3_expr_code;
use crate::select::sqlite3_get_vdbe;
use crate::sqliteint::*;
use crate::tk::*;
use crate::util::sqlite3_dequote;

/// `sqlite3FinishCoding(pParse)`: this routine is called after a single SQL statement has
/// been parsed and a VDBE program to execute that statement has been prepared. This routine
/// puts the finishing touches on the VDBE program and resets the pParse structure for the
/// next parse.
///
/// Note that if an error occurred, it might be the case that no VDBE code was generated.
pub fn sqlite3_finish_coding(p: &mut Parse) {
    if p.nested != 0 {
        return;
    }
    if p.n_err != 0 {
        return;
    }
    if p.in_declare_vtab() {
        // The parse of sqlite3_declare_vtab() runs on a Parse object of its own whose program
        // is finalized unused: no code goes into the statement's program.
        p.rc = SQLITE_DONE;
        return;
    }
    // Begin by generating some termination code at the end of the vdbe program
    if !p.has_vdbe {
        if p.db.init_busy {
            p.rc = SQLITE_DONE;
            return;
        }
        sqlite3_get_vdbe(p);
    }
    if p.b_returning {
        let r = p.p_returning.clone().unwrap_or_default();
        if r.n_ret_col != 0 {
            p.v.add_op0(OP_FkCheck);
            let addr_rewind = p.v.add_op1(OP_Rewind, r.i_ret_cur);
            let reg = r.i_ret_reg;
            let mut i = 0;
            while i < r.n_ret_col {
                p.v.add_op3(OP_Column, r.i_ret_cur, i, reg + i);
                i += 1;
            }
            p.v.add_op2(OP_ResultRow, reg, i);
            p.v.add_op2(OP_Next, r.i_ret_cur, addr_rewind + 1);
            p.v.jump_here(addr_rewind);
        }
    }
    p.v.add_op0(OP_Halt);

    // The cookie mask contains one bit for each database file open. (Bit 0 is for main, bit 1
    // is for temp, and so forth.) Bits are set for each database that is used. Generate code
    // to start a transaction on each used database and to verify the schema cookie on each
    // used database.
    p.v.jump_here(0);
    for i_db in 0..p.db.a_db.len() {
        if (p.cookie_mask & (1u32 << i_db)) == 0 {
            continue;
        }
        let sharable = p.db.a_db[i_db].sharable;
        p.v.uses_btree(i_db as i32, sharable);
        let (cookie, generation) = (p.db.a_db[i_db].schema_cookie, p.db.a_db[i_db].i_generation);
        p.v.add_op4_int(
            OP_Transaction,                              // Opcode
            i_db as i32,                                 // P1
            ((p.write_mask & (1u32 << i_db)) != 0) as i32, // P2
            cookie,                                      // P3
            generation,                                  // P4
        );
        if !p.db.init_busy {
            p.v.change_p5(1);
        }
    }
    for i in 0..p.ap_vtab_lock.len() {
        let tab = p.ap_vtab_lock[i];
        let (vt, module_name) = crate::vtab::sqlite3_get_vtable(p, tab)
            .map(|v| (v.id, v.module_name.clone()))
            .unwrap_or_default();
        let name = p.tab(tab).z_name.clone();
        p.v.add_op4(OP_VBegin, 0, 0, 0, P4::Vtab(std::sync::Arc::new(sqliters_vdbe::vdbeaux::P4Vtab { id: vt, name, module_name })));
    }
    p.ap_vtab_lock.clear();
    // Once all the cookies have been verified and transactions opened, obtain the required
    // table-locks. This is a no-op unless the shared-cache feature is enabled. (build.c:245;
    // codeTableLocks, build.c:103)
    if !p.a_table_lock.is_empty() {
        for l in std::mem::take(&mut p.a_table_lock) {
            p.v.add_op4(OP_TableLock, l.i_db, l.i_tab as i32, l.is_write_lock as i32, P4::dynamic(&l.z_lock_name));
        }
    }

    // Initialize any AUTOINCREMENT data structures required.
    if p.uses_ainc {
        crate::insert::sqlite3_autoincrement_begin(p);
    }

    // Code constant expressions that were factored out of inner loops.
    if p.p_const_expr.nn() {
        let el = p.p_const_expr;
        p.ok_const_factor = false;
        let mut i = 0;
        while i < p.l(el).a.len() {
            let (e, reg) = {
                let it = &p.l(el).a[i];
                (it.p_expr, it.i_const_expr_reg)
            };
            sqlite3_expr_code(p, e, reg);
            i += 1;
        }
    }

    if p.b_returning {
        let r = p.p_returning.clone().unwrap_or_default();
        if r.n_ret_col != 0 {
            p.v.add_op2(OP_OpenEphemeral, r.i_ret_cur, r.n_ret_col);
        }
    }

    // Finally, jump back to the beginning of the executable code.
    p.v.goto(1);

    // Get the VDBE program ready for execution
    if p.n_err == 0 {
        p.rc = SQLITE_DONE;
    } else {
        p.rc = SQLITE_ERROR;
    }
}

/// The `sqlite3VdbeMakeReady(v, pParse)` call at the end of `sqlite3FinishCoding()`: take the
/// finished program out of the Parse.
pub fn sqlite3_vdbe_make_ready(p: &mut Parse) -> Program {
    crate::trigger::finish_sub_programs(p);
    let mut v = std::mem::take(&mut p.v);
    // sqlite3VdbeSetSql(): p->prepFlags
    v.prep_flags = p.prep_flags;
    v.make_ready(MakeReady {
        n_var: p.n_var,
        n_mem: p.n_mem,
        n_tab: p.n_tab,
        n_max_arg: p.n_max_arg,
        is_multi_write: p.is_multi_write,
        may_abort: p.may_abort,
        omit_stmt_jrnl_disabled: p.db.optimization_disabled(SQLITE_OmitStmtJrnl),
        explain: p.explain,
        p_vlist: std::mem::take(&mut p.p_v_list),
        var_rep: std::mem::take(&mut *p.var_rep.borrow_mut()),
    })
}

/// `sqlite3BeginTransaction(pParse, type)`: generate VDBE code for a BEGIN statement.
pub fn sqlite3_begin_transaction(p: &mut Parse, ty: i32) {
    if crate::auth::sqlite3_auth_check(p, crate::auth::SQLITE_TRANSACTION, Some("BEGIN"), None, None)
        != SQLITE_OK
    {
        return;
    }
    let ty = if ty == 0 {
        if (p.db.x_flags & sqliters_types::xflags::XFLAG_DEFAULT_IMMEDIATE) != 0 {
            TK_IMMEDIATE as i32
        } else {
            TK_DEFERRED as i32
        }
    } else {
        ty
    };
    sqlite3_get_vdbe(p);
    if ty != TK_DEFERRED as i32 {
        for i in 0..p.db.a_db.len() {
            let (has_bt, read_only, sharable) = {
                let d = &p.db.a_db[i];
                (d.has_bt, d.read_only, d.sharable)
            };
            let e_txn_type = if has_bt && read_only {
                0 // Read txn
            } else if ty == TK_EXCLUSIVE as i32 {
                2 // Exclusive txn
            } else {
                1 // Write txn
            };
            p.v.add_op2(OP_Transaction, i as i32, e_txn_type);
            p.v.uses_btree(i as i32, sharable);
        }
    }
    p.v.add_op0(OP_AutoCommit);
}

/// `sqlite3EndTransaction(pParse, eType)`: generate VDBE code for a COMMIT or ROLLBACK
/// statement. Code for ROLLBACK is generated if eType==TK_ROLLBACK. Otherwise code is
/// generated for a COMMIT.
pub fn sqlite3_end_transaction(p: &mut Parse, e_type: i32) {
    let is_rollback = e_type == TK_ROLLBACK as i32;
    let z = if is_rollback { "ROLLBACK" } else { "COMMIT" };
    if crate::auth::sqlite3_auth_check(p, crate::auth::SQLITE_TRANSACTION, Some(z), None, None) != SQLITE_OK {
        return;
    }
    sqlite3_get_vdbe(p);
    p.v.add_op2(OP_AutoCommit, 1, is_rollback as i32);
}

/// `sqlite3Savepoint(pParse, op, pName)`: this function is called by the parser when it
/// parses a command to create, release or rollback an SQL savepoint.
pub fn sqlite3_savepoint(p: &mut Parse, op: i32, name: &Token) {
    // zName = sqlite3NameFromToken(pParse->db, pName)
    let z_name = sqlite3_dequote(p.tok_str(name));
    sqlite3_get_vdbe(p);
    const AZ: [&str; 3] = ["BEGIN", "RELEASE", "ROLLBACK"];
    if crate::auth::sqlite3_auth_check(p, crate::auth::SQLITE_SAVEPOINT, Some(AZ[op as usize]), Some(&z_name), None)
        != SQLITE_OK
    {
        return;
    }
    p.v.add_op4(OP_Savepoint, op, 0, 0, P4::dynamic(&z_name));
}

/// `sqlite3CodeVerifySchema(pParse, iDb)`: record the fact that the schema cookie will need
/// to be verified for database `i_db`. The code to actually verify the schema cookie is
/// coded only once at the end of the program by `sqlite3FinishCoding()`.
///
/// (`sqlite3OpenTempDatabase()` for the temp database: with `pParse->explain` set C does not
/// open it; for a normal prepare the core opens the temp database when the program runs.)
pub fn sqlite3_code_verify_schema(p: &mut Parse, i_db: i32) {
    // sqlite3CodeVerifySchemaAtToplevel(sqlite3ParseToplevel(pParse), iDb)
    if (p.cookie_mask & (1u32 << i_db)) == 0 {
        p.cookie_mask |= 1u32 << i_db;
        if i_db == 1 {
            sqlite3_open_temp_database(p);
        }
    }
}

/// `sqlite3OpenTempDatabase(pParse)`: make sure the TEMP database is open and available for
/// use. C opens the btree while the statement is prepared (not under EXPLAIN; a nested parse
/// clears `explain`); the core is told so that it opens its temp database as well.
///
/// build.c:5482-5504: when `sqlite3BtreeOpen()` fails (always an allocation: the assert says
/// `rc==SQLITE_NOMEM`) C calls `sqlite3OomFault(db)` and returns 1; `aDb[1].pBt` stays unset
/// and the prepare ends with `SQLITE_NOMEM` (prepare.c: `if( db->mallocFailed ) rc = NOMEM`).
pub fn sqlite3_open_temp_database(p: &mut Parse) -> i32 {
    // build.c:5486 (trunk aaf3117): open TEMP even when p.explain != 0 (EXPLAIN PRAGMA temp.*)
    if p.db.a_db.len() > 1 && !p.db.a_db[1].has_bt && !p.is_nested_trigger {
        let rc = p.db.host.note_temp_opened();
        if rc != SQLITE_OK {
            // sqlite3OomFault(db)
            p.n_err += 1;
            p.z_err_msg = Some("out of memory".to_owned());
            p.rc = rc;
            return 1;
        }
        p.db.a_db[1].has_bt = true;
    }
    0
}

/// `sqlite3BeginWriteOperation(pParse, setStatement, iDb)`: generate VDBE code that prepares
/// for doing an operation that might change the database.
///
/// This routine starts a new transaction if we are not already within a transaction. If we
/// are already within a transaction, then a checkpoint is set if the `set_statement`
/// parameter is true. A checkpoint should be set for operations that might fail (due to a
/// constraint) part of the way through and which will need to undo some writes without
/// having to rollback the whole transaction. For operations where all constraints can be
/// checked before any changes are made to the database, it is never necessary to undo a
/// write and the checkpoint should not be set.
pub fn sqlite3_begin_write_operation(p: &mut Parse, set_statement: bool, i_db: i32) {
    sqlite3_code_verify_schema(p, i_db);
    p.write_mask |= 1u32 << i_db;
    p.is_multi_write |= set_statement;
}

/// `sqlite3MultiWrite(pParse)`: indicate that the statement currently under construction
/// might write more than one entry (example: deleting one row then inserting another,
/// inserting multiple rows in a table, or inserting a row and index entries.) If an abort
/// occurs after some of these writes have completed, then it will be necessary to undo the
/// completed writes.
pub fn sqlite3_multi_write(p: &mut Parse) {
    p.is_multi_write = true;
}

/// `sqlite3MayAbort(pParse)`: the code generator calls this routine if is discovers that it
/// is possible to abort a statement prior to completion. In order to perform this abort
/// without corrupting the database, we need to make sure that the statement is protected by
/// a statement transaction.
///
/// Technically, we only need to set the mayAbort flag if the isMultiWrite flag was
/// previously set. There is a time dependency such that the abort must occur after the
/// multiwrite. This makes some statement transactions unnecessary but always correct.
pub fn sqlite3_may_abort(p: &mut Parse) {
    p.may_abort = true;
}

/// `sqlite3NameFromToken(db, pName)`: given a token, return a string that consists of the
/// text of that token, dequoted. `None` for a NULL token.
pub fn sqlite3_name_from_token(p: &Parse, name: Option<&Token>) -> Option<String> {
    match name {
        Some(t) if t.z != Token::NO_Z => Some(sqlite3_dequote(p.tok_str(t))),
        _ => None,
    }
}

/// `sqlite3IdListAppend(pParse, pList, pToken)`: append a new element to the given IdList.
/// Create a new IdList if need be.
pub fn sqlite3_id_list_append(p: &mut Parse, list: IdListId, token: &Token) -> IdListId {
    let name = sqlite3_name_from_token(p, Some(token));
    let has_name = name.is_some();
    let list = sqlite3_id_list_append_str(p, list, name.unwrap_or_default());
    if p.in_rename_object() && has_name && list.nn() {
        // "sqlite3RenameTokenMap(pParse, (void*)pList->a[i].zName, pToken)"
        let i = p.a_idlist[list.ix()].a.len() as u32 - 1;
        crate::rename::sqlite3_rename_token_map(p, crate::rename::RenameKey::IdName(list, i), token);
    }
    list
}

/// [`sqlite3_id_list_append`] with the name given as a string (`sqlite3IdListAppend(pParse,
/// pList, 0)` followed by the assignment of `zName`).
pub fn sqlite3_id_list_append_str(p: &mut Parse, list: IdListId, name: String) -> IdListId {
    let list = if list.is_null() {
        p.a_idlist.push(IdList::default());
        IdListId(p.a_idlist.len() as u32 - 1)
    } else {
        list
    };
    p.a_idlist[list.ix()].a.push(name);
    list
}

/// `sqlite3IdListIndex(pList, zName)`: return the index in pList of the identifier named
/// zId. Return -1 if not found.
pub fn sqlite3_id_list_index(p: &Parse, list: IdListId, z_name: &str) -> i32 {
    for (i, n) in p.a_idlist[list.ix()].a.iter().enumerate() {
        if n.eq_ignore_ascii_case(z_name) {
            return i as i32;
        }
    }
    -1
}

/// `sqlite3SrcListAppend(pParse, pList, pTable, pDatabase)`: append a new table name to the
/// given SrcList. Create a new SrcList if need be.
///
/// A SrcList is returned, or NULL if there is an OOM error or if the SrcList grows to large.
/// The returned SrcList might be the same as the SrcList that was input or it might be a new
/// one.
///
/// If pDatabase is not null, it means that the table has an optional database name prefix.
/// Like this: "database.table". The pDatabase points to the table name and the pTable points
/// to the database name. The SrcList.a[].zName field is filled with the table name which
/// might come from pTable (if pDatabase is NULL) or from pDatabase. SrcList.a[].zDatabase is
/// filled with the database name from pTable, or with NULL if no database is specified.
///
/// In other words, if call like this:
///
///         sqlite3SrcListAppend(D,A,B,0);
///
/// Then B is a table name and the database name is unspecified. If called like this:
///
///         sqlite3SrcListAppend(D,A,B,C);
///
/// Then C is the table name and B is the database name. If C is defined then so is B. In
/// other words, we never have a case where:
///
///         sqlite3SrcListAppend(D,A,0,C);
///
/// Both pTable and pDatabase are assumed to be quoted. They are dequoted before being added
/// to the SrcList.
pub fn sqlite3_src_list_append(p: &mut Parse, list: SrcListId, table: Option<&Token>, database: Option<&Token>) -> SrcListId {
    let list = if list.is_null() { p.new_src(SrcList::default()) } else { list };
    // sqlite3SrcListEnlarge(): "too many FROM clause terms, max: %d"
    if p.src(list).a.len() as i32 >= SQLITE_MAX_SRCLIST {
        p.error_msgf("too many FROM clause terms, max: %s", &pf![SQLITE_MAX_SRCLIST]);
        return SrcListId::NULL;
    }
    let database = match database {
        Some(d) if d.z != Token::NO_Z => Some(d),
        _ => None,
    };
    let mut item = SrcItem { i_cursor: -1, ..SrcItem::default() };
    if let Some(d) = database {
        item.z_name = sqlite3_name_from_token(p, Some(d));
        item.z_database = sqlite3_name_from_token(p, table);
    } else {
        item.z_name = sqlite3_name_from_token(p, table);
        item.z_database = None;
    }
    p.srcm(list).a.push(item);
    list
}

/// `SQLITE_MAX_SRCLIST`: maximum size of a SrcList object
pub const SQLITE_MAX_SRCLIST: i32 = 200;

/// `sqlite3SrcItemAttachSubquery(pParse, pItem, pSelect, dupSelect)`: attach a Subquery
/// object to pItem->uv.pSubq. Set the pSelect value but leave all the other values
/// initialized to zero.
///
/// A copy of the Select object is made if dupSelect is true, and the SrcItem takes
/// responsibility for deleting the copy. If dupSelect is false, ownership of the Select
/// passes to the SrcItem. Either way, the SrcItem will take responsibility for deleting the
/// Select.
///
/// When dupSelect is zero, that means the Select might get deleted right away if there is an
/// error. The pSelect might also be deleted even if there is no error, if the subquery is
/// later flattened or otherwise optimized away.
pub fn sqlite3_src_item_attach_subquery(p: &mut Parse, src: SrcListId, i: usize, select: SelectId, dup_select: bool) -> bool {
    {
        let it = &mut p.srcm(src).a[i];
        if it.fixed_schema {
            it.i_fixed_db = 0;
            it.fixed_schema = false;
        } else if it.z_database.is_some() {
            it.z_database = None;
        }
    }
    let select = if dup_select { crate::expr::sqlite3_select_dup(p, select, 0) } else { select };
    if select.is_null() {
        return false;
    }
    let it = &mut p.srcm(src).a[i];
    it.is_subquery = true;
    it.p_subq = Some(Box::new(Subquery { p_select: select, ..Subquery::default() }));
    true
}

/// `sqlite3SrcListAppendFromTerm(pParse, p, pTable, pDatabase, pAlias, pSubquery,
/// pOnUsing)`: this routine is called by the parser to add a new term to the end of a growing
/// FROM clause. The "p" parameter is the part of the FROM clause that has already been
/// constructed. "p" is NULL if this is the first term of the FROM clause. pTable and
/// pDatabase are the name of the table and database named in the FROM clause term. pDatabase
/// is NULL if the database name qualifier is missing - the usual case. If the term has an
/// alias, then pAlias points to the alias token. If the term is a subquery, then pSubquery is
/// the SELECT statement that the subquery encodes. The pTable and pDatabase parameters are
/// NULL for subqueries. The pOnUsing parameter is the content of the ON and USING clauses.
///
/// Return a new SrcList which encodes is the FROM with the new term added.
pub fn sqlite3_src_list_append_from_term(
    p: &mut Parse,
    list: SrcListId,
    table: Option<&Token>,
    database: Option<&Token>,
    alias: &Token,
    subquery: SelectId,
    on_using: Option<&OnOrUsing>,
) -> SrcListId {
    if list.is_null()
        && let Some(ou) = on_using
        && (ou.p_on.nn() || ou.p_using.nn())
    {
        p.error_msgf("a JOIN clause is required before %s", &pf![if ou.p_on.nn() { "ON" } else { "USING" }]);
        return SrcListId::NULL;
    }
    let list = sqlite3_src_list_append(p, list, table, database);
    if list.is_null() {
        return SrcListId::NULL;
    }
    let i = p.src(list).a.len() - 1;
    if p.in_rename_object() && p.src(list).a[i].z_name.is_some() {
        // "Token *pToken = (ALWAYS(pDatabase) && pDatabase->z) ? pDatabase : pTable;"
        let tok = match database {
            Some(d) if d.z != Token::NO_Z => Some(*d),
            _ => table.copied(),
        };
        if let Some(tok) = tok {
            crate::rename::sqlite3_rename_token_map(p, crate::rename::RenameKey::SrcName(list, i as u32), &tok);
        }
    }
    if alias.n != 0 {
        let a = sqlite3_name_from_token(p, Some(alias));
        p.srcm(list).a[i].z_alias = a;
    }
    if subquery.nn()
        && sqlite3_src_item_attach_subquery(p, list, i, subquery, false)
        && (p.s(subquery).sel_flags & SF_NestedFrom) != 0
    {
        p.srcm(list).a[i].is_nested_from = true;
    }
    let it = &mut p.srcm(list).a[i];
    match on_using {
        None => it.p_on = ExprId::NULL,
        Some(ou) if ou.p_using.nn() => {
            it.is_using = true;
            it.p_using = ou.p_using;
        }
        Some(ou) => it.p_on = ou.p_on,
    }
    list
}

/// `sqlite3SrcListIndexedBy(pParse, p, pIndexedBy)`: add an INDEXED BY or NOT INDEXED clause
/// to the most recently added element of the source-list passed as the second argument.
pub fn sqlite3_src_list_indexed_by(p: &mut Parse, list: SrcListId, indexed_by: &Token) {
    if list.nn() && indexed_by.n > 0 {
        if indexed_by.n == 1 && indexed_by.z == Token::NO_Z {
            // A "NOT INDEXED" clause was supplied. See parse.y construct "indexed_opt" for
            // details.
            p.srcm(list).a.last_mut().expect("item").not_indexed = true;
        } else {
            let name = sqlite3_name_from_token(p, Some(indexed_by));
            let it = p.srcm(list).a.last_mut().expect("item");
            it.z_indexed_by = name;
            it.is_indexed_by = true;
        }
    }
}

/// `sqlite3SrcListAppendList(pParse, p1, p2)`: append the contents of SrcList p2 to SrcList
/// p1 and return the resulting SrcList. Or, if an error occurs, return NULL. In all cases,
/// p1 and p2 are freed by this function.
pub fn sqlite3_src_list_append_list(p: &mut Parse, p1: SrcListId, p2: SrcListId) -> SrcListId {
    if p2.nn() {
        let items = std::mem::take(&mut p.srcm(p2).a);
        let jt = items.first().map_or(0, |i| i.jointype) & JT_LTORJ as u8;
        let n_old = p.src(p1).a.len();
        let n2 = items.len();
        let l = &mut p.srcm(p1).a;
        l.extend(items);
        l[0].jointype |= jt;
        if p.in_rename_object() {
            // C moves the items with memcpy: the rename tokens of their zName go along
            for i in 0..n2 {
                crate::rename::sqlite3_rename_token_remap(
                    p,
                    Some(crate::rename::RenameKey::SrcName(p1, (n_old + i) as u32)),
                    crate::rename::RenameKey::SrcName(p2, i as u32),
                );
            }
        }
    }
    p1
}

/// `sqlite3SrcListFuncArgs(pParse, p, pList)`: add the list of function arguments to the
/// SrcList entry for a table-valued function.
pub fn sqlite3_src_list_func_args(p: &mut Parse, list: SrcListId, args: ExprListId) {
    if list.nn() {
        let it = p.srcm(list).a.last_mut().expect("item");
        it.p_func_arg = args;
        it.is_tab_func = true;
    }
}

/// `sqlite3SrcListShiftJoinType(pParse, p)`: when building up a FROM clause in the parser,
/// the join operator is initially attached to the left operand. But the code generator
/// expects the join operator to be on the right operand. This routine shifts all join
/// operators from left to right for an entire FROM clause.
///
/// Example: Suppose the join is like this:
///
///           A natural cross join B
///
/// The operator is "natural cross join". The A and B operands are stored in p->a[0] and
/// p->a[1], respectively. The parser initially stores the operator with A. This routine
/// shifts that operator over to B.
///
/// Additional changes:
///
///   *   All tables to the left of the right-most RIGHT JOIN are tagged with JT_LTORJ (mnemonic:
///       Left Table Of Right Join) so that the code generator can easily tell that the table
///       is part of the left operand of at least one RIGHT JOIN.
pub fn sqlite3_src_list_shift_join_type(p: &mut Parse, list: SrcListId) {
    if list.nn() && p.src(list).a.len() > 1 {
        let a = &mut p.srcm(list).a;
        let mut i = a.len() - 1;
        let mut all_flags: u8 = 0;
        loop {
            a[i].jointype = a[i - 1].jointype;
            all_flags |= a[i].jointype;
            i -= 1;
            if i == 0 {
                break;
            }
        }
        a[0].jointype = 0;

        // All terms to the left of a RIGHT JOIN should be tagged with the JT_LTORJ flags
        if all_flags & JT_RIGHT as u8 != 0 {
            let mut i = a.len() as isize - 1;
            while i > 0 && (a[i as usize].jointype & JT_RIGHT as u8) == 0 {
                i -= 1;
            }
            i -= 1;
            loop {
                a[i as usize].jointype |= JT_LTORJ as u8;
                i -= 1;
                if i < 0 {
                    break;
                }
            }
        }
    }
}

/// `IS_STMT_SCANSTATUS(db)` (sqliteInt.h:6082-6085): `db->flags & SQLITE_StmtScanStatus` in a
/// SQLITE_ENABLE_STMT_SCANSTATUS build, 0 otherwise.
#[inline]
pub fn is_stmt_scanstatus(db_flags: u64) -> bool {
    sqliters_types::stmt_scanstatus_enabled() && (db_flags & crate::consts::SQLITE_StmtScanStatus) != 0
}

/// `sqlite3ParseToplevel(pParse)->explain` (`wherecode.c:125, 253`).
#[inline]
pub fn toplevel_explain(p: &Parse) -> u8 {
    p.sub_parse_stack.first().map_or(p.explain, |s| s.explain)
}

/// The condition `#if !defined(SQLITE_DEBUG) if( pParse->explain==2 || IS_STMT_SCANSTATUS(db) )`
/// that vdbeaux.c:514 puts in front of the code that adds an OP_Explain:
/// always true in a SQLITE_DEBUG build.
#[inline]
pub fn explain_opcodes_wanted(p: &Parse) -> bool {
    sqliters_types::debug_enabled() || p.explain == 2 || is_stmt_scanstatus(p.db.flags)
}

/// The condition `#if !defined(SQLITE_DEBUG) if( sqlite3ParseToplevel(pParse)->explain==2 || IS_STMT_SCANSTATUS(db) )`
/// that wherecode.c:125 and wherecode.c:253 put in front of OP_Explain for table scans (including
/// scans inside trigger sub-programs when `EXPLAIN QUERY PLAN` runs with `SQLITE_TriggerEQP`).
#[inline]
pub fn explain_opcodes_wanted_toplevel(p: &Parse) -> bool {
    sqliters_types::debug_enabled() || toplevel_explain(p) == 2 || is_stmt_scanstatus(p.db.flags)
}

/// `sqlite3VdbeExplain(pParse, bPush, zFmt, ...)` (vdbeaux.c): add a new OP_Explain opcode.
///
/// If the bPush flag is true, then make this opcode the parent for subsequent Explains until
/// sqlite3VdbeExplainPop() is called.
///
/// vdbeaux.c:513-519: "Always include the OP_Explain opcodes if SQLITE_DEBUG is defined. But omit
/// them (for performance) during production builds": the opcode is added when `DEBUG` is on, for
/// EXPLAIN QUERY PLAN (`explain==2`) and when `IS_STMT_SCANSTATUS(db)`.
pub fn sqlite3_vdbe_explain(p: &mut Parse, b_push: bool, z_msg: String) -> i32 {
    let mut addr = 0;
    if explain_opcodes_wanted(p) {
        let i_this = p.v.current_addr();
        addr = p.v.add_op4(OP_Explain, i_this, p.addr_explain, 0, P4::dynamic(&z_msg));
        if b_push {
            p.addr_explain = i_this;
        }
        sqlite3_vdbe_scan_status(p, i_this, -1, -1, 0, None);
    }
    addr
}

/// `sqlite3VdbeScanStatus()` (`vdbeaux.c:1240-1263`, `SQLITE_ENABLE_STMT_SCANSTATUS`).
#[inline]
pub fn sqlite3_vdbe_scan_status(
    #[allow(unused_variables)] p: &mut Parse,
    #[allow(unused_variables)] addr_explain: i32,
    #[allow(unused_variables)] addr_loop: i32,
    #[allow(unused_variables)] addr_visit: i32,
    #[allow(unused_variables)] n_est: i16,
    #[allow(unused_variables)] z_name: Option<&str>,
) {
    #[cfg(feature = "stmt-scanstatus")]
    if is_stmt_scanstatus(p.db.flags) {
        p.v.scan_status(addr_explain, addr_loop, addr_visit, n_est, z_name);
    }
}

/// `sqlite3VdbeScanStatusRange()` (`vdbeaux.c:1272-1297`, `SQLITE_ENABLE_STMT_SCANSTATUS`).
#[inline]
pub fn sqlite3_vdbe_scan_status_range(
    #[allow(unused_variables)] p: &mut Parse,
    #[allow(unused_variables)] addr_explain: i32,
    #[allow(unused_variables)] addr_start: i32,
    #[allow(unused_variables)] addr_end: i32,
) {
    #[cfg(feature = "stmt-scanstatus")]
    if is_stmt_scanstatus(p.db.flags) {
        p.v.scan_status_range(addr_explain, addr_start, addr_end);
    }
}

/// `sqlite3VdbeScanStatusCounters()` (`vdbeaux.c:1304-1323`, `SQLITE_ENABLE_STMT_SCANSTATUS`).
#[inline]
pub fn sqlite3_vdbe_scan_status_counters(
    #[allow(unused_variables)] p: &mut Parse,
    #[allow(unused_variables)] addr_explain: i32,
    #[allow(unused_variables)] addr_loop: i32,
    #[allow(unused_variables)] addr_visit: i32,
) {
    #[cfg(feature = "stmt-scanstatus")]
    if is_stmt_scanstatus(p.db.flags) {
        p.v.scan_status_counters(addr_explain, addr_loop, addr_visit);
    }
}

/// `sqlite3VdbeVerifyAbortable(v, onError)` (vdbeaux.c:1139, `#if defined(SQLITE_DEBUG)`): code
/// a single OP_Abortable opcode that verifies that the VDBE program can safely call Abort in the
/// current context. A no-op macro in a production build (vdbe.h:228-234).
pub fn sqlite3_vdbe_verify_abortable(p: &mut Parse, on_error: i32) {
    if sqliters_types::debug_enabled() && on_error == OE_Abort {
        p.v.add_op0(OP_Abortable);
    }
}

/// `sqlite3VdbeNoopComment(v, ...)` (`vdbeaux.c:1707`, `SQLITE_ENABLE_EXPLAIN_COMMENTS`, which
/// `sqliteInt.h:498` turns on with `SQLITE_DEBUG`): add an `OP_Noop` that carries a comment.
pub fn sqlite3_vdbe_noop_comment(p: &mut Parse) {
    if sqliters_types::debug_enabled() || sqliters_types::explain_comments_enabled() {
        p.v.add_op0(OP_Noop);
    }
}

/// `sqlite3VdbeNoopComment(v, msg)` with an explicit comment string (`vdbeaux.c:1707`).
#[inline]
pub fn sqlite3_vdbe_noop_comment_msg(p: &mut Parse, msg: impl FnOnce() -> String) {
    if sqliters_types::explain_comments_enabled() {
        p.v.noop_comment(msg());
    } else if sqliters_types::debug_enabled() {
        p.v.add_op0(OP_Noop);
    }
}

/// `sqlite3VdbeComment(v, msg)` (`vdbeaux.c:1693`, `SQLITE_ENABLE_EXPLAIN_COMMENTS`).
#[inline]
pub fn sqlite3_vdbe_comment(p: &mut Parse, msg: impl FnOnce() -> String) {
    if sqliters_types::explain_comments_enabled() {
        p.v.comment(msg());
    }
}

/// `VdbeModuleComment(X)` (`vdbe.h:351`, `SQLITE_ENABLE_MODULE_COMMENTS` under
/// `SQLITE_ENABLE_EXPLAIN_COMMENTS`): emits a no-op comment identifying the generating module.
#[inline]
pub fn sqlite3_vdbe_module_comment(p: &mut Parse, msg: impl FnOnce() -> String) {
    #[cfg(feature = "module-comments")]
    if sqliters_types::explain_comments_enabled() {
        p.v.noop_comment(msg());
    }
    #[cfg(not(feature = "module-comments"))]
    let _ = (p, msg);
}

/// `sqlite3VdbeReleaseRegisters(pParse, iFirst, N, mask, bUndefine)` (vdbeaux.c:1532,
/// `#ifdef SQLITE_DEBUG`): generate an OP_ReleaseReg opcode to indicate that a range of
/// registers, except any identified by mask, are no longer in use.
pub fn sqlite3_vdbe_release_registers(p: &mut Parse, mut i_first: i32, mut n: i32, mut mask: u32, b_undefine: bool) {
    if !sqliters_types::debug_enabled() {
        return;
    }
    if n == 0 || !p.db.optimization_enabled(SQLITE_ReleaseReg) {
        return;
    }
    debug_assert!(i_first >= 1);
    debug_assert!(i_first + n - 1 <= p.n_mem);
    if n <= 31 && mask != 0 {
        while n > 0 && (mask & 1) != 0 {
            mask >>= 1;
            i_first += 1;
            n -= 1;
        }
        // MASKBIT32(N-1)
        while n > 0 && n <= 32 && (mask & (1u32 << (n - 1))) != 0 {
            mask &= !(1u32 << (n - 1));
            n -= 1;
        }
    }
    if n > 0 {
        p.v.add_op3(OP_ReleaseReg, i_first, n, mask as i32);
        if b_undefine {
            p.v.change_p5(1);
        }
    }
}

/// `sqlite3VdbeExplainPop(pParse)`: pop the EXPLAIN QUERY PLAN stack one level.
pub fn sqlite3_vdbe_explain_pop(p: &mut Parse) {
    p.addr_explain = sqlite3_vdbe_explain_parent(p);
}

/// `sqlite3VdbeExplainParent(pParse)`: return the address of the current EXPLAIN QUERY PLAN
/// baseline. 0 means "none".
pub fn sqlite3_vdbe_explain_parent(p: &Parse) -> i32 {
    if p.addr_explain == 0 {
        return 0;
    }
    p.v.get_op(p.addr_explain).p2
}

/// `sqlite3HaltConstraint(pParse, errCode, onError, p4, p4type, p5Errmsg)`: code an OP_Halt
/// that causes the vdbe to return an SQLITE_CONSTRAINT error.
pub fn sqlite3_halt_constraint(p: &mut Parse, err_code: i32, on_error: i32, p4: P4, p5_errmsg: i32) {
    sqlite3_get_vdbe(p);
    if on_error == OE_Abort {
        sqlite3_may_abort(p);
    }
    p.v.add_op4(OP_Halt, err_code, on_error, 0, p4);
    p.v.change_p5(p5_errmsg as u16);
}

/// `sqlite3UniqueConstraint(pParse, onError, pIdx)`: code an OP_Halt due to UNIQUE or
/// PRIMARY KEY constraint violation.
pub fn sqlite3_unique_constraint(p: &mut Parse, on_error: i32, idx: IndexId) {
    use sqliters_vdbe::printf::{ACC_TOOBIG, StrAccum, str_vappendf};
    let tab = p.idx(idx).p_table;
    // build.c:5635 sqlite3StrAccumInit(&errMsg, db, 0, 0, aLimit[SQLITE_LIMIT_LENGTH])
    let mx = usize::try_from(p.db.a_limit[SQLITE_LIMIT_LENGTH as usize]).unwrap_or(0);
    let mut err = StrAccum::new(0, mx);
    if p.idx(idx).a_col_expr.nn() {
        // sqlite3_str_appendf(&errMsg, "index '%q'", pIdx->zName)
        str_vappendf(&mut err, b"index '%q'", &sqliters_vdbe::pf![p.idx(idx).z_name]);
    } else {
        for j in 0..p.idx(idx).n_key_col as usize {
            let c = p.idx(idx).ai_column[j] as usize;
            if j != 0 {
                err.append(b", ");
            }
            err.append(p.tab(tab).z_name.as_bytes());
            err.append(b".");
            err.append(p.tab(tab).a_col[c].z_cn_name.as_bytes());
        }
    }
    // build.c:5650 sqlite3StrAccumFinish(): NULL after SQLITE_TOOBIG (sqlite3StrAccumSetError() ->
    // sqlite3ErrorToParser(), printf.c:140), so OP_Halt has no P4 text
    let p4 = match err.finish() {
        Ok(z) => P4::Dynamic(z),
        Err(e) => {
            if e == sqliters_vdbe::printf::ACC_NOMEM {
                p.oom_fault();
            } else if e == ACC_TOOBIG {
                sqlite3_error_to_parser_toobig(p);
            }
            P4::NotUsed
        }
    };
    let code = if p.idx(idx).is_primary_key() { SQLITE_CONSTRAINT_PRIMARYKEY } else { SQLITE_CONSTRAINT_UNIQUE };
    sqlite3_halt_constraint(p, code, on_error, p4, P5_ConstraintUnique);
}

/// `sqlite3ErrorToParser(db, SQLITE_TOOBIG)` (util.c:280-286), called by `sqlite3StrAccumSetError()`
/// (printf.c:140): a StrAccum rejected while the connection is parsing fails the parse.
pub fn sqlite3_error_to_parser_toobig(p: &mut Parse) {
    p.rc = SQLITE_TOOBIG;
    p.n_err += 1;
}

/// `sqlite3MPrintf(db, "%s.%s", z1, z2)`.
pub fn sqlite3_mprintf_s_dot_s(p: &mut Parse, z1: &str, z2: &str) -> Option<Vec<u8>> {
    p.vmprintf("%s.%s", &sqliters_vdbe::pf![z1, z2])
}

/// `sqlite3RowidConstraint(pParse, onError, pTab)`: code an OP_Halt due to non-unique rowid.
pub fn sqlite3_rowid_constraint(p: &mut Parse, on_error: i32, tab: TableId) {
    let (z_name, pk_col) = {
        let t = p.tab(tab);
        (t.z_name.clone(), if t.i_p_key >= 0 { Some(t.a_col[t.i_p_key as usize].z_cn_name.clone()) } else { None })
    };
    let (msg, rc) = match pk_col {
        // sqlite3MPrintf(db, "%s.%s", pTab->zName, pTab->aCol[pTab->iPKey].zCnName)
        Some(c) => (sqlite3_mprintf_s_dot_s(p, &z_name, &c), SQLITE_CONSTRAINT_PRIMARYKEY),
        // sqlite3MPrintf(db, "%s.rowid", pTab->zName)
        None => (p.vmprintf("%s.rowid", &sqliters_vdbe::pf![z_name]), SQLITE_CONSTRAINT_ROWID),
    };
    let p4 = match msg {
        Some(z) => P4::Dynamic(z),
        None => P4::NotUsed,
    };
    sqlite3_halt_constraint(p, rc, on_error, p4, P5_ConstraintUnique);
}

/// `sqlite3WritableSchema(db)`: true if PRAGMA writable_schema=ON and not defensive.
pub fn sqlite3_writable_schema(p: &Parse) -> bool {
    (p.db.flags & (SQLITE_WriteSchema | SQLITE_Defensive)) == SQLITE_WriteSchema
}
