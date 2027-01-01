//! `sqlite3RunVacuum()` (vacuum.c:143-429): the VACUUM and VACUUM INTO statements, run the way C
//! runs them - as SQL on the connection (ATTACH of the vacuum database, BEGIN, the CREATE and
//! INSERT statements built from `sqlite_schema`), then the copy of the new file over the old.

use super::*;
use crate::db_set::VacuumState;
use sqliters_btree::VacuumCommitFailure;
use sqliters_codegen::consts::{
    DBFLAG_PreferBuiltin, DBFLAG_Vacuum, DBFLAG_VacuumInto, SQLITE_AttachCreate, SQLITE_AttachWrite,
    SQLITE_Comments, SQLITE_CountRows, SQLITE_Defensive, SQLITE_ForeignKeys, SQLITE_IgnoreChecks,
    SQLITE_ReverseOrder, SQLITE_WriteSchema,
};
use crate::schema::Schema;
use sqliters_pager::{JournalMode, VacuumErrorCleanup};

/// How `sqlite3RunVacuum` failed: the kind decides what the statement's halt does with the
/// databases.
pub(crate) enum VacuumFail {
    Clean(SqliteError),
    LockRecoveryPending(SqliteError),
}

/// vacuum.c:206-236 and :246: the page size VACUUM gives the new file - the page size of the
/// database, or the one `PRAGMA page_size` asked for when it is valid and leaves room for the
/// reserved bytes (`sqlite3BtreeSetPageSize`, btree.c:3115).
fn effective_page_size(base_ps: u32, requested: Option<u32>, reserve: u8) -> u32 {
    let Some(mut req) = requested else {
        return base_ps;
    };
    if !sqliters_pager::DatabaseHeader::is_valid_page_size(req) {
        return base_ps;
    }
    if req == 512 && reserve > 32 {
        req = 1024;
    }
    if req.saturating_sub(u32::from(reserve)) >= 480 { req } else { base_ps }
}

/// `sqlite3_mprintf("%Q")`: the text in single quotes, quotes doubled.
fn quote_q(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// `sqlite3_mprintf("%w")`: quotes doubled.
fn quote_w(s: &str) -> String {
    s.replace('"', "\"\"")
}

impl WriteHost<'_, '_> {
    /// `execSql(db, pzErrMsg, zSql)` (vacuum.c:29-60): prepare the first statement of `sql` and
    /// run it; a row of a SELECT whose text starts with "CRE" or "INS" is run in turn.
    fn vacuum_exec_sql(&mut self, sql: &str) -> Result<()> {
        // sqlite3_step(): "while( (rc = sqlite3Step(v))==SQLITE_SCHEMA && cnt++ <
        // SQLITE_MAX_SCHEMA_RETRY ){ ... sqlite3Reprepare(v) ... }"
        for _ in 0..crate::SQLITE_MAX_SCHEMA_RETRY {
            match self.vacuum_exec_sql_once(sql) {
                Err(e) if e.code == ErrorCode::Schema => reload_changed_schemas(self.ctx)?,
                r => return r,
            }
        }
        Err(SqliteError::new(ErrorCode::Schema, "database schema has changed"))
    }

    fn vacuum_exec_sql_once(&mut self, sql: &str) -> Result<()> {
        self.ctx.inner.c_read_pending_schema_rows()?;
        let (res, _) = {
            let ctx = &*self.ctx;
            crate::cgen::prepare_nested(
                &crate::cgen::DbState::of_ctx(ctx),
                crate::exec_ctx::ctx_functions!(ctx),
                &ctx.inner.collations,
                sql,
                false,
                None,
            )
        };
        let prog = match res {
            PrepareResult::Program(p) => p,
            // vacuum.c:38-39: execSql() returns rc directly when sqlite3_prepare_v2() fails,
            // without setting *pzErrMsg, so sqlite3_errmsg() yields sqlite3_errstr(rc).
            PrepareResult::Error { code, .. } => {
                return Err(SqliteError::with_extended(code, ErrorCode::from_raw_primary(code).as_str()));
            }
            PrepareResult::Unsupported(why) => {
                return Err(SqliteError::new(ErrorCode::Internal, format!("VACUUM: {why}")));
            }
        };
        let mut vm = Vdbe::new(Arc::new(*prog));
        vm.rewind();
        // 7379e92: "bSelect = sqlite3_strnicmp(zSql,"SELECT",6)==0": only rows from a SELECT
        // are run, so that rows returned by a corrupt INSERT...RETURNING cannot cause
        // unbounded recursion.
        let b_select = sql.len() >= 6 && sql.as_bytes()[..6].eq_ignore_ascii_case(b"SELECT");
        let r = (|| -> Result<()> {
            while vm.exec(self)? {
                let sub = vm.result_row().first().and_then(sqliters_vdbe::attach_c::value_text);
                // vacuum.c:54-58 (trunk 077dcbf): only allow the exact SQL prefixes that SQLite
                // writes for tables, indexes, and data copy so corrupt schemas cannot execute
                // CREATE TRIGGER / CREATE VIRTUAL TABLE / arbitrary SQL during VACUUM.
                let fault601 = || sqliters_types::fault::fault_sim(601) != 0;
                if b_select
                    && let Some(sub) = sub
                    && (sub.starts_with("CREATE TABLE ")
                        || sub.starts_with("CREATE INDEX ")
                        || sub.starts_with("CREATE UNIQUE INDEX ")
                        || sub.starts_with("INSERT INTO ")
                        || fault601())
                {
                    self.vacuum_exec_sql(&sub)?;
                }
            }
            Ok(())
        })();
        self.ctx.inner.progress.add_ops(vm.n_vm_step);
        if vm.not_halted {
            vm.halt(self);
        }
        r
    }

    /// `sqlite3RunVacuum(&p->zErrMsg, db, iDb, pOut)`.
    pub(crate) fn run_vacuum(&mut self, i_db: usize, into: Option<Value>) -> std::result::Result<(), VacuumFail> {
        use VacuumFail::Clean;
        // "if( !db->autoCommit )"
        if self.ctx.inner.explicit_tx || self.ctx.inner.implicit_savepoint_tx {
            return Err(Clean(SqliteError::new(ErrorCode::Error, "cannot VACUUM from within a transaction")));
        }
        // "if( db->nVdbeActive>1 )"
        if self.ctx.activity.other_active > 0 {
            return Err(Clean(SqliteError::new(ErrorCode::Error, "cannot VACUUM - SQL statements in progress")));
        }
        let z_out = match &into {
            Some(Value::Text(t)) => t.clone(),
            Some(_) => return Err(Clean(SqliteError::new(ErrorCode::Error, "non-text filename"))),
            None => String::new(),
        };
        let p_out = into.is_some();

        // vacuum.c:222-238: the flags and counters restored at `end_of_vacuum`
        let saved_changes = (self.ctx.inner.runtime.last_changes, self.ctx.inner.runtime.total_changes);
        let saved_next_page_size = self.ctx.inner.db_set.next_page_size;
        // "saved_mDbFlags = db->mDbFlags" (vacuum.c:194): DBFLAG_SchemaChange, which the CREATE
        // statements of the rebuild set, is not left behind ("db->mDbFlags = saved_mDbFlags", :400)
        let saved_schema_change = self.ctx.inner.schema_changed_in_tx;
        let mut state = VacuumState {
            flags_set: SQLITE_WriteSchema | SQLITE_IgnoreChecks | SQLITE_Comments | SQLITE_AttachCreate
                | SQLITE_AttachWrite,
            flags_clear: SQLITE_ForeignKeys | SQLITE_ReverseOrder | SQLITE_Defensive | SQLITE_CountRows,
            m_db_flags: (DBFLAG_PreferBuiltin | DBFLAG_Vacuum) as u32,
            init_i_db: 0,
            open_rw: p_out,
        };
        self.ctx.inner.db_set.vacuum = Some(state);
        let r = self.vacuum_body(i_db, p_out, &z_out, &mut state);
        // end_of_vacuum:
        self.ctx.inner.db_set.vacuum = None;
        self.ctx.inner.runtime.last_changes = saved_changes.0;
        self.ctx.inner.runtime.total_changes = saved_changes.1;
        let _ = saved_next_page_size;
        self.ctx.inner.schema_changed_in_tx = saved_schema_change;
        // "db->autoCommit = 1"
        self.ctx.inner.explicit_tx = false;
        self.ctx.inner.implicit_savepoint_tx = false;
        self.ctx.inner.in_user_btree_tx = false;
        self.ctx.publish();
        r
    }

    fn set_vacuum_state(&mut self, state: &VacuumState) {
        self.ctx.inner.db_set.vacuum = Some(*state);
    }

    fn vacuum_body(
        &mut self,
        i_db: usize,
        p_out: bool,
        z_out: &str,
        state: &mut VacuumState,
    ) -> std::result::Result<(), VacuumFail> {
        use VacuumFail::{Clean, LockRecoveryPending};
        let main_id = DatabaseId(i_db);
        let (z_db_main, is_mem_db) = {
            let Some(slot) = self.ctx.inner.db_set.slot(main_id) else {
                return Err(Clean(SqliteError::misuse("vacuum slot closed")));
            };
            let Some(bt) = slot.btree.as_ref() else {
                return Err(Clean(SqliteError::misuse("vacuum btree closed")));
            };
            (slot.name.clone(), bt.pager().is_pager_memdb())
        };
        // "sqlite3_randomness(sizeof(iRandom),&iRandom); 'vacuum_%016llx'"
        let z_db_vacuum = format!("vacuum_{:016x}", sqliters_vfs::prng::random_i64() as u64);
        let n_db = self.ctx.inner.db_set.slot_count();

        // The pieces of C's `end_of_vacuum` that depend on how far the run got.
        let mut main_tx_open = false;
        let res = self.vacuum_steps(
            main_id, &z_db_main, is_mem_db, &z_db_vacuum, n_db, p_out, z_out, state, &mut main_tx_open,
        );

        // "sqlite3BtreeClose(pDb->pBt)": the vacuum database goes away, its transaction with it.
        let had_vacuum_db = self.ctx.inner.db_set.slot_count() > n_db;
        if had_vacuum_db {
            // vacuum.c:422 (trunk 07d717b): end virtual table transactions before closing vacuum db
            crate::vtab::vtab_rollback_all(self.ctx);
            if let Some(bt) = self.ctx.inner.db_set.slots_mut()[n_db].btree.as_mut()
                && bt.transaction_state() != TransactionState::Open
            {
                let _ = bt.rollback();
            }
            if let Ok((inst, _)) = self.ctx.inner.db_set.detach_slot(DatabaseId(n_db)) {
                self.ctx.inner.db_set.invalidate_blobs_for_instance(inst);
            }
        }
        // "sqlite3ResetAllSchemasOfConnection(db)"
        self.ctx.inner.db_set.c_clear_all_schemas();
        self.ctx.inner.schema_generation += 1;
        self.ctx.inner.v1_expire_generation += 1;

        match res {
            Ok(()) => {
                // (the catalogue of the new file is read by the next prepare)
                let ctx = &mut *self.ctx;
                if let Some(slot) = ctx.inner.db_set.slot_mut(main_id) {
                    slot.replace_schema(Schema::default());
                }
                if let Some(inst) = ctx.inner.db_set.slot(main_id).map(|s| s.schema_instance_id) {
                    ctx.inner.db_set.invalidate_blobs_for_instance(inst);
                }
                Ok(())
            }
            Err(e) => {
                // the statement's halt rolls the main database back (sqlite3RollbackAll)
                if main_tx_open
                    && let Some(bt) = self.ctx.inner.db_set.slot_mut(main_id).and_then(|s| s.btree.as_mut())
                    && bt.transaction_state() != TransactionState::Open
                    && let Err(rb_err) = bt.rollback()
                {
                    return Err(Clean(rb_err));
                }
                match e {
                    Clean(e) => Err(Clean(e)),
                    LockRecoveryPending(e) => Err(LockRecoveryPending(e)),
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn vacuum_steps(
        &mut self,
        main_id: DatabaseId,
        z_db_main: &str,
        is_mem_db: bool,
        z_db_vacuum: &str,
        n_db: usize,
        p_out: bool,
        z_out: &str,
        state: &mut VacuumState,
        main_tx_open: &mut bool,
    ) -> std::result::Result<(), VacuumFail> {
        use VacuumFail::{Clean, LockRecoveryPending};
        let wrap = |e: SqliteError| Clean(e);

        // "rc = execSqlF(db, pzErrMsg, "ATTACH %Q AS %s", zOut, zDbVacuum);"
        self.vacuum_exec_sql(&format!("ATTACH {} AS {}", quote_q(z_out), z_db_vacuum)).map_err(wrap)?;
        // vacuum.c:241 (trunk d673c95): if the authorizer returned SQLITE_IGNORE for the
        // ATTACH, fail with SQLITE_AUTH just as for SQLITE_DENY.
        if self.ctx.inner.db_set.slot_count() != n_db + 1 {
            return Err(Clean(SqliteError::new(ErrorCode::Auth, ErrorCode::Auth.as_str())));
        }
        let temp_id = DatabaseId(n_db);
        let mut n_res = self
            .ctx
            .inner.db_set
            .slot(main_id)
            .and_then(|s| s.btree.as_ref())
            .map_or(0, |bt| bt.requested_reserve());
        // "pgflags = PAGER_SYNCHRONOUS_OFF"; for VACUUM INTO "the same values as the database
        // being vacuumed" (vacuum.c:259-267)
        let mut synchronous = 0u8;
        let mut full_sync = (false, false);
        if p_out {
            // "if( id->pMethods!=0 && (sqlite3OsFileSize(id, &sz)!=SQLITE_OK || sz>0) )"
            let exists = self
                .ctx
                .inner.db_set
                .slot(temp_id)
                .and_then(|s| s.btree.as_ref())
                .is_some_and(|bt| bt.pager().page_count() > 0);
            if exists {
                return Err(Clean(SqliteError::new(ErrorCode::Error, "output file already exists")));
            }
            state.m_db_flags |= DBFLAG_VacuumInto as u32;
            self.set_vacuum_state(state);
            synchronous = self
                .ctx
                .inner.db_set
                .slot(main_id)
                .and_then(|s| s.btree.as_ref())
                .map_or(0, |bt| bt.pager().synchronous());
            let flags = self.ctx.inner.db_set.c_flags_toggled();
            full_sync = (
                flags & sqliters_codegen::consts::SQLITE_FullFSync != 0,
                flags & sqliters_codegen::consts::SQLITE_CkptFullFSync != 0,
            );
            // "sqlite3_uri_int64(zFilename, "reserve", nRes)"
            if let Some(rest) = z_out.strip_prefix("file:")
                && let Some((_, query)) = rest.split_once('?')
            {
                for pair in query.split('&') {
                    if let Some(("reserve", v)) = pair.split_once('=')
                        && let Ok(r) = v.parse::<i64>()
                        && (0..=255).contains(&r)
                    {
                        n_res = r as u8;
                    }
                }
            }
        }
        {
            // "sqlite3BtreeSetCacheSize(pTemp, db->aDb[iDb].pSchema->cache_size);
            //  sqlite3BtreeSetSpillSize(pTemp, sqlite3BtreeSetSpillSize(pMain,0));
            //  sqlite3BtreeSetPagerFlags(pTemp, pgflags|PAGER_CACHESPILL);"
            let (cache_size, spill) = {
                let bt = self.ctx.inner.db_set.slot_mut(main_id).and_then(|s| s.btree.as_mut()).ok_or_else(|| Clean(SqliteError::misuse("vacuum btree closed")))?;
                (bt.cache_size(), bt.set_spill_size(0))
            };
            let legacy = self.ctx.inner.db_set.legacy_file_format();
            let bt = self.ctx.inner.db_set.slot_mut(temp_id).and_then(|s| s.btree.as_mut()).ok_or_else(|| Clean(SqliteError::misuse("vacuum btree closed")))?;
            bt.set_cache_size(cache_size);
            bt.set_spill_size(spill);
            bt.pager_mut().set_synchronous(synchronous);
            bt.pager_mut().set_full_sync_flags(full_sync.0, full_sync.1);
            bt.set_cache_spill(true);
            // (its CREATE statements run under the connection's SQLITE_LegacyFileFmt)
            bt.pager_mut().set_legacy_file_format(legacy);
        }

        // "rc = execSql(db, pzErrMsg, "BEGIN"); rc = sqlite3BtreeBeginTrans(pMain, pOut==0 ? 2 : 0, 0);"
        self.vacuum_exec_sql("BEGIN").map_err(wrap)?;
        {
            let ctx = &mut *self.ctx;
            let slot = ctx.inner.db_set.slot_mut(main_id).ok_or_else(|| Clean(SqliteError::misuse("vacuum slot closed")))?;
            let bt = slot.btree.as_mut().ok_or_else(|| Clean(SqliteError::misuse("vacuum btree closed")))?;
            if p_out {
                if bt.transaction_state() == TransactionState::Open {
                    ctx.inner.busy_policy.retry_btree(bt, |b| b.begin_read()).map_err(wrap)?;
                }
            } else {
                ctx.inner.busy_policy.retry_btree(bt, |b| b.begin_exclusive()).map_err(wrap)?;
                *main_tx_open = true;
            }
        }

        // "Do not attempt to change the page size for a WAL database"
        let (src_ps, orig_hdr, is_wal) = {
            let bt = self.ctx.inner.db_set.slot(main_id).and_then(|s| s.btree.as_ref()).ok_or_else(|| Clean(SqliteError::misuse("vacuum btree closed")))?;
            (
                bt.pager().page_size(),
                bt.pager().header().clone(),
                bt.journal_mode() == JournalMode::Wal || bt.pager().is_wal_mode(),
            )
        };
        if is_wal && !p_out {
            self.ctx.inner.db_set.next_page_size = 0;
        }
        let next_ps = u32::try_from(self.ctx.inner.db_set.next_page_size).ok();
        let target_autovac = {
            let bt = self.ctx.inner.db_set.slot(main_id).and_then(|s| s.btree.as_ref()).ok_or_else(|| Clean(SqliteError::misuse("vacuum btree closed")))?;
            self.ctx.inner.db_set.next_auto_vacuum.unwrap_or_else(|| bt.auto_vacuum_mode())
        };
        let target_ps = effective_page_size(src_ps, if is_mem_db { None } else { next_ps }, n_res);
        {
            let bt = self.ctx.inner.db_set.slot_mut(temp_id).and_then(|s| s.btree.as_mut()).ok_or_else(|| Clean(SqliteError::misuse("vacuum btree closed")))?;
            // vacuum.c:286-287: "sqlite3BtreeSetPageSize(pTemp, sqlite3BtreeGetPageSize(pMain), nRes, 0)
            // || (!isMemDb && sqlite3BtreeSetPageSize(pTemp, db->nextPagesize, nRes, 0))": two
            // calls; each one resizes the page cache with the page size the cache had before it
            // (`sqlite3PcacheSetPageSize`: `numberOfCachePages(pCache)` ahead of `szPage = szPage`).
            if target_ps != src_ps {
                bt.pager_mut().set_page_size(src_ps).map_err(wrap)?;
            }
            bt.pager_mut().set_page_size(target_ps).map_err(wrap)?;
            bt.pager_mut().set_reserved_bytes(n_res).map_err(wrap)?;
            let _ = bt.set_configured_auto_vacuum(target_autovac);
        }

        // "Query the schema of the main database. Create a mirror schema in the temporary
        // database." (`db->init.iDb = nDb` forces the new CREATE statements into vacuum_db)
        let w_main = quote_w(z_db_main);
        state.init_i_db = n_db;
        self.set_vacuum_state(state);
        let r = self
            .vacuum_exec_sql(&format!(
                "SELECT sql FROM \"{w_main}\".sqlite_schema WHERE type='table'AND name<>'sqlite_sequence' AND coalesce(rootpage,1)>0"
            ))
            .and_then(|()| {
                self.vacuum_exec_sql(&format!("SELECT sql FROM \"{w_main}\".sqlite_schema WHERE type='index'"))
            });
        state.init_i_db = 0;
        self.set_vacuum_state(state);
        r.map_err(wrap)?;

        // "Loop through the tables in the main database. For each, do an "INSERT INTO
        // vacuum_db.xxx SELECT * FROM main.xxx;" to copy the contents."
        let r = self.vacuum_exec_sql(&format!(
            "SELECT'INSERT INTO {z_db_vacuum}.'||quote(name)||' SELECT*FROM\"{w_main}\".'||quote(name)FROM {z_db_vacuum}.sqlite_schema WHERE type='table'AND coalesce(rootpage,1)>0"
        ));
        state.m_db_flags &= !(DBFLAG_Vacuum as u32);
        self.set_vacuum_state(state);
        r.map_err(wrap)?;

        // "Copy the triggers, views, and virtual tables from the main database over to the
        // temporary database."
        self.vacuum_exec_sql(&format!(
            "INSERT INTO {z_db_vacuum}.sqlite_schema SELECT*FROM \"{w_main}\".sqlite_schema WHERE type IN('view','trigger')OR(type='table'AND rootpage=0)"
        ))
        .map_err(wrap)?;

        // The meta values of `aCopy[]`: the schema cookie plus one, the default cache size, the
        // text encoding, the user version, the application id.
        {
            let bt = self.ctx.inner.db_set.slot_mut(temp_id).and_then(|s| s.btree.as_mut()).ok_or_else(|| Clean(SqliteError::misuse("vacuum btree closed")))?;
            let fhdr = bt.pager_mut().header_mut().map_err(wrap)?;
            fhdr.schema_cookie = orig_hdr.schema_cookie.wrapping_add(1);
            fhdr.default_cache_size = orig_hdr.default_cache_size;
            fhdr.text_encoding = orig_hdr.text_encoding;
            fhdr.text_encoding_unset = orig_hdr.text_encoding_unset;
            fhdr.user_version = orig_hdr.user_version;
            fhdr.application_id = orig_hdr.application_id;
        }

        if !p_out {
            // "rc = sqlite3BtreeCopyFile(pMain, pTemp);" (backup.c: the pages, then the commit
            // of the destination, whose failures keep their kind)
            let (head, tail) = self.ctx.inner.db_set.slots_mut().split_at_mut(n_db);
            let main_bt = head[main_id.index()].btree.as_mut().ok_or_else(|| Clean(SqliteError::misuse("vacuum btree closed")))?;
            let temp_bt = tail[0].btree.as_mut().ok_or_else(|| Clean(SqliteError::misuse("vacuum btree closed")))?;
            main_bt.copy_file(temp_bt).map_err(wrap)?;
            let (commit, failure) = main_bt.commit_for_vacuum();
            *main_tx_open = false;
            if let Err(cm_err) = commit {
                let bt = main_bt;
                let (rollback, cleanup) = match failure {
                    VacuumCommitFailure::MainWrite => bt.rollback_for_vacuum(true),
                    VacuumCommitFailure::PhaseTwoCleanup => bt.rollback_for_vacuum(false),
                    VacuumCommitFailure::Other => (bt.rollback(), VacuumErrorCleanup::Incomplete),
                };
                if let Err(rb_err) = rollback {
                    // sqlite3_backup_finish preserves the copy error. When the unlock failed,
                    // the pager retains it until lock revalidation.
                    let can_retry = match failure {
                        VacuumCommitFailure::MainWrite => true,
                        VacuumCommitFailure::PhaseTwoCleanup => rb_err == cm_err,
                        VacuumCommitFailure::Other => false,
                    };
                    if can_retry && cleanup == VacuumErrorCleanup::Released && bt.pager().vacuum_error_cleanup_completed() {
                        return Err(Clean(cm_err));
                    }
                    if can_retry
                        && cleanup == VacuumErrorCleanup::LockUnknown
                        && bt.pager_mut().defer_vacuum_lock_recovery(&cm_err)
                    {
                        return Err(LockRecoveryPending(cm_err));
                    }
                    let root = if cm_err.code == ErrorCode::Busy { rb_err } else { cm_err };
                    return Err(Clean(root));
                }
                return Err(Clean(cm_err));
            }
        }
        // "rc = sqlite3BtreeCommit(pTemp);"
        {
            let bt = self.ctx.inner.db_set.slot_mut(temp_id).and_then(|s| s.btree.as_mut()).ok_or_else(|| Clean(SqliteError::misuse("vacuum btree closed")))?;
            bt.commit().map_err(wrap)?;
        }
        Ok(())
    }
}
