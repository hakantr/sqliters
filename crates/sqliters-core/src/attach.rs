//! `attach.c`: `attachFunc()` and `detachFunc()`, the SQL functions `sqlite_attach` / `sqlite_detach`
//! that the programs of ATTACH and DETACH call.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use sqliters_btree::{Btree};
use sqliters_pager::{LockingMode, PagerOpenOptions, TransactionState};
use sqliters_types::{DatabaseKind, ErrorCode, Result, SqliteError, Value};
use sqliters_vfs::{MemoryVfs, OpenFlags, Vfs};
use crate::exec_ctx::*;
use crate::uri::*;
use crate::schema::{Schema};

/// attach.c:292 `zErrDyn = sqlite3MPrintf(db, "unable to open database: %s", zFile)`, then
/// `sqlite3_result_error_code(context, rc)`: a TOOBIG result leaves zErrDyn NULL and the message is
/// `sqlite3ErrStr(SQLITE_CANTOPEN)`.
fn unable_to_open(ctx: &ExecContext<'_>, z_file: &str) -> SqliteError {
    SqliteError::new(
        ErrorCode::CantOpen,
        sqliters_vdbe::printf::db_message(
            b"unable to open database: %s",
            &[Value::RawText(z_file.as_bytes().to_vec())],
            ctx.inner.runtime.effective_length_limit(),
            ErrorCode::CantOpen,
        ),
    )
}

/// `attachFunc(context, NotUsed, argv)` (attach.c): the SQL function `sqlite_attach(F, N, K)`
/// that an ATTACH program calls: attach the database file `z_file` as `z_name`, then
/// `sqlite3Init()` every schema of the connection.
pub(crate) fn attach_func(ctx: &mut ExecContext<'_>, z_file: &str, z_name: &str) -> Result<()> {
    let (z_file, z_name) = (z_file.to_owned(), z_name.to_owned());
    if ctx.inner.db_set.attached_count() >= ctx.inner.db_set.max_attached() {
        return Err(SqliteError::new(
            ErrorCode::Error,
            format!(
                "too many attached databases - max {}",
                ctx.inner.db_set.max_attached()
            ),
        ));
    }
    if ctx.inner.db_set.find_db_id(&z_name).is_some() {
        // attach.c:179 `zErrDyn = sqlite3MPrintf(db, "database %s is already in use", zName); goto attach_error;`
        // with `rc==0`: TOOBIG makes zErrDyn NULL, and attach_error then sets no error at all (attach.c:300-306).
        return match sqliters_vdbe::printf::sqlite3_vmprintf(
            b"database %s is already in use",
            &[Value::RawText(z_name.as_bytes().to_vec())],
            usize::try_from(ctx.inner.runtime.effective_length_limit()).unwrap_or(0),
        ) {
            Ok(b) => Err(SqliteError::new(ErrorCode::Error, String::from_utf8_lossy(&b).into_owned())),
            Err(_) => Ok(()),
        };
    }

    let custom_vfs_name = Some(ctx.inner.db_set.disk_vfs().name());
    // attachFunc opens the file with db->openFlags: a main database that fell back to
    // read-only (an unwritable file) does not make the attached one read-only
    // (VACUUM INTO: "db->openFlags &= ~SQLITE_OPEN_READONLY; |= CREATE|READWRITE", vacuum.c:206)
    let open_flags_readonly = ctx.inner.db_set.open_readonly
        && !ctx.inner.db_set.vacuum.is_some_and(|v| v.open_rw);
    let parsed = parse_sqlite_uri(
        &z_file,
        ctx.uri_enabled,
        open_flags_readonly,
        true,
        custom_vfs_name,
    )?;

    if ctx.inner.db_set.main_btree().pager().page_count() > 0 {
        ctx.inner.connection_encoding = ctx.inner.db_set.main_btree().encoding();
    }
    let expected_enc = ctx.inner.connection_encoding;

    let open_res: Result<Btree> = if parsed.is_memory {
        let mem_vfs: Arc<dyn Vfs> =
            Arc::new(MemoryVfs::with_lock_geometry(ctx.inner.db_set.lock_geometry()));
        let opts = PagerOpenOptions {
            default_page_size: ctx.inner.db_set.attach_page_size(),
            lock_geometry: Some(ctx.inner.db_set.lock_geometry()),
            db_kind: Some(DatabaseKind::Memory),
            ..PagerOpenOptions::default()
        };
        let mem_flags = OpenFlags::READWRITE | OpenFlags::CREATE | OpenFlags::MEMORY | OpenFlags::MAIN_DB;
        // btree.c:2640-2650: an `isMemdb` database is sharable only with SQLITE_OPEN_URI
        let share = ctx.uri_enabled
            && !parsed.path.is_empty()
            && crate::share_requested(ctx.inner.db_set.open_cache_flags, parsed.cache_shared);
        if share {
            let connected = |slot: &Arc<sqliters_btree::SharedSlot>| {
                ctx.inner.db_set.slots().iter().any(|s| {
                    s.btree.as_ref().and_then(|bt| bt.shared_slot()).is_some_and(|other| Arc::ptr_eq(other, slot))
                })
            };
            Btree::open_memory_sharing(mem_vfs, &parsed.path, Path::new(":memory:"), mem_flags, opts, connected)
        } else {
            Btree::open_with_options(mem_vfs, Some(Path::new(":memory:")), mem_flags, opts)
        }
    } else if parsed.is_private_temp {
        if parsed.readonly && !parsed.create_if_missing {
            Err(unable_to_open(ctx, &z_file))
        } else {
            let opts = PagerOpenOptions {
                default_page_size: ctx.inner.db_set.attach_page_size(),
                lock_geometry: Some(ctx.inner.db_set.lock_geometry()),
                db_kind: Some(DatabaseKind::PrivateTemporary),
                temp_in_memory: ctx.inner.db_set.temp_store().is_memory(),
                ..PagerOpenOptions::default()
            };
            let mut bt = Btree::open_private_temporary(Arc::clone(ctx.inner.db_set.disk_vfs()), opts)?;
            let _ = bt.pager_mut().set_locking_mode(LockingMode::Exclusive);
            Ok(bt)
        }
    } else {
        let vfs = parsed.named_vfs(ctx.inner.db_set.disk_vfs());
        let full_path = if parsed.sqlite_memdb {
            PathBuf::from(&parsed.path)
        } else {
            resolve_disk_path(&ctx.inner.working_dir, &parsed.path)
        };
        let opts = PagerOpenOptions {
            default_page_size: ctx.inner.db_set.attach_page_size(),
            lock_geometry: Some(ctx.inner.db_set.lock_geometry()),
            db_kind: Some(DatabaseKind::NamedDisk),
            ..PagerOpenOptions::default()
        };
        let nofollow = if ctx.inner.db_set.open_nofollow { OpenFlags::NOFOLLOW } else { OpenFlags(0) };
        // attach.c:203 `flags = db->openFlags`, then sqlite3ParseUri (`cache=`); the sharing
        // lookup of sqlite3BtreeOpen (btree.c:2622-2678), `SQLITE_CONSTRAINT` when this
        // connection already uses that BtShared.
        let share = crate::share_requested(ctx.inner.db_set.open_cache_flags, parsed.cache_shared);
        let connected = |slot: &Arc<sqliters_btree::SharedSlot>| {
            ctx.inner.db_set.slots().iter().any(|s| {
                s.btree.as_ref().and_then(|bt| bt.shared_slot()).is_some_and(|other| Arc::ptr_eq(other, slot))
            })
        };
        let sharing: Option<&dyn Fn(&Arc<sqliters_btree::SharedSlot>) -> bool> =
            if share { Some(&connected) } else { None };
        if parsed.readonly {
            parsed.open_named_btree(
                vfs,
                &full_path,
                OpenFlags::READONLY | OpenFlags::MAIN_DB | nofollow,
                opts,
                sharing,
            )
        } else {
            let mut primary_flags = OpenFlags::READWRITE | OpenFlags::MAIN_DB | nofollow;
            if parsed.create_if_missing {
                primary_flags = primary_flags | OpenFlags::CREATE;
            }
            // (the read-only retry of a read-write open that fails is the VFS's, unixOpen
            // os_unix.c:6707; sqlite3BtreeOpen/sqlite3PagerOpen take the failure as it comes)
            parsed.open_named_btree(vfs, &full_path, primary_flags, opts, sharing)
        }
    };

    let mut new_bt = match open_res {
        Ok(bt) => bt,
        Err(e) => {
            // attach.c:276-286: "if( rc ){ ... sqlite3ResetAllSchemasOfConnection(db); ... }"
            // after sqlite3BtreeOpen failed (the error paths before it, attach.c:175-190, do not)
            ctx.inner.db_set.c_reset_all_schemas();
            if e.code == ErrorCode::CantOpen {
                return Err(unable_to_open(ctx, &z_file));
            }
            if e.code == ErrorCode::Constraint {
                // attach.c:224-226
                return Err(SqliteError::new(ErrorCode::Error, "database is already attached"));
            }
            return Err(e);
        }
    };

    // the new handle joins the connection's entered handles (`sqlite3BtreeEnterAll` of the
    // ATTACH statement, attach.c:260-273); the session leaves it with the others
    new_bt.enter();
    new_bt.set_interrupt_flag(Some(Arc::clone(ctx.inner.db_set.interrupt_flag())));
    new_bt.set_writable_schema(ctx.inner.writable_schema);
    // `attach.c:240`: a newly attached database inherits the secure-delete mode of `main`.
    let main_secure_delete = ctx.inner.db_set.main_btree_mut().secure_delete(None);
    new_bt.secure_delete(Some(main_secure_delete));
    new_bt.set_cell_size_check(ctx.inner.db_set.cell_size_check());
    new_bt.set_cache_spill(ctx.inner.db_set.cache_spill);
    new_bt.pager_mut().set_full_sync_flags(ctx.inner.db_set.c_flags_toggled() & 8 != 0, ctx.inner.db_set.c_flags_toggled() & 16 != 0);
    if !parsed.is_private_temp && ctx.inner.default_locking_mode == LockingMode::Exclusive {
        let _ = new_bt.set_locking_mode(LockingMode::Exclusive);
    }

    // Eagerly read and validate schema (`sqlite3InitOne` in `attach.c:226-240`).
    let mut kept_rows: Option<crate::db_set::LoadRows> = None;
    // (one read transaction reads the schema table once for the catalog and for the load of C's
    // schema that follows, prepare.c:360-417, 392)
    let mut loaded_schema = match ctx
        .inner.busy_policy
        .retry_btree(&mut new_bt, |b| {
            let opened = b.transaction_state() == TransactionState::Open;
            if opened {
                b.begin_read()?;
            }
            let res = (|| {
                let (rows, raw) = crate::db_set::DbSlot::read_schema_rows(b)?;
                let (stat, stat_raw) = crate::db_set::DbSlot::read_stat1_rows(b, &rows);
                let load = crate::db_set::LoadRows { rows, stat, raw, stat_raw };
                Schema::load_with_rows(b, Some(&z_name), &load).map(|s| (s, load))
            })();
            if opened {
                let _ = b.end_read_if_unused();
            }
            res
        })
        .map(|(s, load)| {
            kept_rows = Some(load);
            s
        })
    {
        Ok(s) => s,
        Err(e) => {
            let _ = new_bt.close();
            ctx.inner.db_set.c_reset_all_schemas(); // attach.c:285
            return Err(e);
        }
    };
    loaded_schema.rebind_collations(&ctx.inner.collations);

    if new_bt.pager().page_count() > 0 {
        if new_bt.encoding() != expected_enc {
            let _ = new_bt.close();
            ctx.inner.db_set.c_reset_all_schemas(); // attach.c:285
            return Err(SqliteError::new(
                ErrorCode::Error,
                "attached databases must use the same text encoding as main database",
            ));
        }
    } else if let Err(e) = new_bt.pager_mut().set_encoding(expected_enc) {
        let _ = new_bt.close();
        ctx.inner.db_set.c_reset_all_schemas(); // attach.c:285
        return Err(e);
    }

    let attached = ctx.inner.db_set
        .attach_slot(z_name, new_bt, loaded_schema, parsed.enable_8_3_names)?;
    if let (Some(rows), Some(slot)) = (kept_rows, ctx.inner.db_set.slot_mut(attached)) {
        slot.c_store_schema_rows(rows);
    }
    // C's attachFunc() ends with sqlite3Init(): every schema of the connection, the new one
    // included, is loaded (state of C's connection mirrored for the code generator port)
    ctx.inner.db_set.c_mark_schemas_loaded();
    ctx.inner.db_set.rebind_all_collations(&ctx.inner.collations);
    // (sqlite3Init: the column CollSeq entries of every catalog, the new one included, are
    // created; they survive a later DETACH. The caller records them in the registry.)
    let n = ctx.inner.db_set.slot_count();
    for i in std::iter::once(0).chain((1..n).rev()) {
        ctx.stmt_tx.c_collation_entries.extend(ctx.inner.db_set.slots()[i].schema.c_collation_entries.iter().cloned());
    }
    // (ATTACH expires no statement: a statement keeps the databases it was prepared for)
    ctx.inner.schema_generation += 1;
    Ok(())
}

/// attach.c:338-348 `sqlite3_snprintf(sizeof(zErr), zErr, fmt, zName)` with `char zErr[128]`: the message is cut at 127 bytes.
fn detach_msg(fmt: &[u8], z_name: &str) -> String {
    let b = sqliters_vdbe::printf::sqlite3_snprintf(128, fmt, &[Value::RawText(z_name.as_bytes().to_vec())]);
    String::from_utf8(b).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

/// `detachFunc(context, NotUsed, argv)` (attach.c): the SQL function `sqlite_detach(D)` that a
/// DETACH program calls.
pub(crate) fn detach_func(ctx: &mut ExecContext<'_>, z_name: &str) -> Result<()> {
    let z_name = z_name.to_owned();
    let Some(db_id) = ctx.inner.db_set.find_open_db_id_for_detach(&z_name) else {
        return Err(SqliteError::new(ErrorCode::Error, detach_msg(b"no such database: %s", &z_name)));
    };
    if db_id.index() < 2 {
        return Err(SqliteError::new(ErrorCode::Error, detach_msg(b"cannot detach database %s", &z_name)));
    }

    let bit = 1u16.checked_shl(db_id.index() as u32).unwrap_or(0);
    let busy_by_lease =
        ((ctx.activity.other_read_db_mask | ctx.activity.other_write_db_mask) & bit) != 0;
    let active_backups = ctx.inner.db_set.slot(db_id).map_or(0, |s| s.active_backups);
    let in_tx = ctx
        .inner.db_set
        .slot(db_id)
        .and_then(|s| s.btree.as_ref())
        .is_some_and(|bt| bt.transaction_state() != TransactionState::Open);

    if active_backups > 0 {
        return Err(SqliteError::new(ErrorCode::Locked, detach_msg(b"database %s is locked", &z_name)));
    }
    if in_tx || busy_by_lease {
        return Err(SqliteError::new(ErrorCode::Error, detach_msg(b"database %s is locked", &z_name)));
    }

    let (detached_inst_id, _) = ctx.inner.db_set.detach_slot(db_id)?;
    ctx.inner.db_set.invalidate_blobs_for_instance(detached_inst_id);
    // (the core's compiled statements are built for the old set of databases)
    ctx.inner.schema_generation += 1;
    ctx.inner.db_set.c_expire_all();
    Ok(())
}

fn resolve_disk_path(working_dir: &Option<PathBuf>, raw_path: &str) -> PathBuf {
    let p = Path::new(raw_path);
    if p.is_relative()
        && let Some(dir) = working_dir
    {
        dir.join(p)
    } else {
        p.to_path_buf()
    }
}
