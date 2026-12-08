# Module shadow-table I/O on C's path (Y-52, F1.10 remainder)

Status: step 1 (closed inventory), written before the code was changed.

## Why

C runs every shadow-table access of fts5, rtree and geopoly as a VDBE program on the
connection: a persistent prepared statement (`sqlite3_prepare_v3(.., SQLITE_PREPARE_PERSISTENT ..)`
+ `sqlite3_step`) or an incremental-blob handle (`sqlite3_blob_open/reopen/read/write/close`;
`sqlite3_blob_open` itself builds and runs a program, vdbeblob.c:154-363). The progress
handler, the authorizer, `sqlite3_trace` and the interrupt flag see each of them. The port
still has core helpers (`VTabHostContext::shadow_*`, `observe_shadow_*`, `observes_progress`)
that read the b-tree directly or rewrite the SQL text, so the step counts, trace text and
statement order differ (fts5interrupt: INSERT C 232 / port 200 steps, COMMIT C 202 / port 175).

Method used for this inventory: the same Tcl script run through C's testfixture and the port's
tclsuite with `db trace` + `db progress 1` logging the nested statements and the progress
ticks between them (scratch only). Observed differences before the change (rowid=0 insert
after four pending rows; C vs port ticks):

| nested statement (C text) | C | port |
|---|---|---|
| outer `INSERT` until the first nested statement | 11 | 6 |
| `INSERT INTO 'main'.'t1_content' VALUES(?1,?2)` | 16 | 22 |
| `PRAGMA 'main'.data_version` | 13 | not run |
| `SELECT k, v FROM 'main'.'t1_config'` | 19 | 16 |
| `REPLACE INTO 'main'.'t1_data'(id, block) VALUES(?,?)` | 15 | 15, but text `INSERT OR REPLACE INTO "main"."t1_data" VALUES(?1, ?2)` |
| `REPLACE INTO 'main'.'t1_docsize' VALUES(?,?)` | 22 | 22, text `INSERT OR REPLACE ... VALUES(?1, ?2)` |

Besides the missing steps the texts differ: C quotes with `%Q`/`'%q'` (single quotes), the port
with `quote_ident` (double quotes), and a shortcut helper rewrites the SQL altogether.

## Machinery the port already has (kept)

- `vdbe_host::run_module_statement` / `run_kept_module_statement` / `run_module_program`:
  C's generator prepares the module's statement (`cgen::prepare_nested`, flags from
  `ModulePrepFlagsScope`), the machine runs it, `progress.add_ops`, nested trace
  (`nested_trace_start/row/end`), statement journal (`usesStmtJournal`), SQLITE_SCHEMA
  re-prepare loop. The program is kept per SQL text and `cgen::nested_prepare_key`
  (connection state that would expire C's statement) = C's persistent statement handle.
- `VTabHostContext::query_sql[_flags]`, `execute_sql_counted[_flags]`, `execute_sql[_flags]`
  (Y-13 module prepare/step) run on that machinery. `LentSql::prepare_stmt/step_stmt/...`
  exist for constructors.
- `Blob` (`blob.rs`, `db_set.rs` `OpenBlobState`): the API of vdbeblob.c with its checks and
  error texts, but without a VDBE program (no steps, no interrupt, no progress).
- `shadow_blob.rs::blob_open`: vdbeblob.c:154-248 checks for a module-opened handle.

## Inventory of helper call sites (closed list: `grep` over `crates/`, 2026-12-08)

`VTabHostContext` helpers: `shadow_get_rowid`, `shadow_put_rowid`, `shadow_insert_row`,
`shadow_replace_int`, `shadow_replace_blob`, `shadow_delete_rowid`, `shadow_delete_counted`,
`shadow_rowid_blob_eq`, `shadow_max_rowid`, `shadow_int_read`, `shadow_wr_seek`,
`shadow_blob_get`, `shadow_blob_read`, `shadow_blob_write`, `observe_shadow_lookup`,
`observe_shadow_write_scan`, `observes_progress`. Overridden in `core/vtab.rs`:
`observes_progress`, `observe_*`, `shadow_blob_get/read/write`; the others are trait defaults
(they build their own SQL and call `execute_sql[_counted]`/`query_sql`).
`shadow_put_rowid`, `shadow_delete_rowid`, `shadow_rowid_blob_eq`, `shadow_max_rowid` have no
caller outside `vtab_api.rs`.

### fts5 (C: fts5_storage.c `fts5StorageGetStmt` 83-210, fts5_index.c, fts5_main.c)

| port call site | C statement / call |
|---|---|
| `fts5.rs read_content_row` `shadow_get_rowid(docsize)` (contentless, columnsize) | `FTS5_STMT_LOOKUP_DOCSIZE` `SELECT sz FROM %Q.'%q_docsize' WHERE id=?` (fts5_storage.c:172) |
| `fts5.rs read_content_row` `shadow_get_rowid(content)` | `FTS5_STMT_LOOKUP` `SELECT %s FROM %s T WHERE T.%Q=?` (fts5_storage.c:103, 138) |
| `fts5.rs read_saved_row_inner` `shadow_get_rowid(content)` (locale) | same LOOKUP (fts5_storage.c:503-548) |
| `fts5.rs storage_new_rowid` `shadow_replace_int(docsize, None, None)` | `FTS5_STMT_REPLACE_DOCSIZE` `REPLACE INTO %Q.'%q_docsize' VALUES(?,?)` with NULL, NULL (fts5_storage.c:1016-1020) |
| `fts5.rs content_insert` `shadow_insert_row(content)` | `FTS5_STMT_INSERT_CONTENT` / `REPLACE_CONTENT` (fts5_storage.c:1057-1102) |
| `fts5.rs insert_docsize` `shadow_replace_blob(docsize)` | `FTS5_STMT_REPLACE_DOCSIZE` (fts5_storage.c:786-798) |
| `fts5.rs delete_row` `shadow_delete_counted(docsize / content)` | `FTS5_STMT_DELETE_DOCSIZE` / `DELETE_CONTENT` (fts5_storage.c:844-861) |
| `fts5.rs contentless_delete_row` / rebuild `shadow_get_rowid(docsize)` | `FTS5_STMT_LOOKUP_DOCSIZE` (fts5_storage.c:735-739, 1491-1496) |
| `fts5/main.rs` `shadow_get_rowid(content/docsize)` (xFindFunction/rowid lookup) | `FTS5_STMT_LOOKUP` / docsize lookup |
| `fts5/main.rs` `observe_shadow_write_scan` (SCAN_ASC/DESC) | `FTS5_STMT_SCAN_ASC/DESC` stepped by `fts5SorterNext`/`fts5CursorFirstSorted` (fts5_main.c:902-1039) |
| `fts5/main.rs storage_docsize` `shadow_blob_get(docsize)` | `sqlite3Fts5StorageDocsize`: `FTS5_STMT_LOOKUP_DOCSIZE` step (fts5_storage.c:1491-1496) (a statement, not a blob handle) |
| `fts5_index.rs data_read` `shadow_blob_get(data)` | `fts5DataRead` blob handle `pReader`: `sqlite3_blob_reopen` / `sqlite3_blob_open(db, zDb, %_data, "block", iRowid, 0)` / `blob_bytes` / `blob_read` (fts5_index.c:852-912); closed by `fts5IndexCloseReader` (842) |
| `fts5_index.rs data_write` `shadow_replace_blob(data)` | `pWriter` `REPLACE INTO '%q'.'%q_data'(id, block) VALUES(?,?)` (fts5_index.c:994) |
| `fts5_index.rs idx_lookup_le` `observe_shadow_lookup` / `shadow_wr_seek` / `idx_cache` | `pIdxSelect` `SELECT pgno FROM '%q'.'%q_idx' WHERE segid=? AND term<=? ORDER BY term DESC LIMIT 1` (fts5_index.c:2725-2765) |
| `fts5_index/read.rs idx_lookup_gt` `observe_shadow_lookup` / `shadow_wr_seek` | `pIdxNextSelect` (fts5_index.c:2827-2858) |
| `fts5_index/read.rs index_data_version` `observe_shadow_lookup` | `pDataVersion` `PRAGMA %Q.data_version` (fts5_index.c:1338-1344) |
| `fts5_index.rs` 5181 `shadow_blob_write(data)` | `sqlite3Fts5IndexSetCookie` blob_open(wr)/`blob_write`/`blob_close` (fts5_index.c:8108-8113) |
| `fts5_index.rs` 5196, 5209 `shadow_get_rowid(data, STRUCTURE)` | `fts5StructureReadUncached` -> `fts5DataRead(p, FTS5_STRUCTURE_ROWID)` (blob handle); `sqlite3Fts5IndexGetCookie`-like read (fts5_index.c:8132-8143) |
| `fts3/table.rs` 214 `shadow_blob_get(segments)` | fts3_write.c `sqlite3Fts3ReadBlock` (`sqlite3_blob_open/reopen/read` of `%_segments.block`) |

### rtree / geopoly (C: rtree.c, geopoly.c)

| port call site | C statement / call |
|---|---|
| `rtree.rs` 475 `shadow_blob_read(node)` | `nodeAcquire` `pNodeBlob`: `sqlite3_blob_reopen` / `sqlite3_blob_open(.., zNodeName, "data", iNode, 0)` / `blob_bytes` / `blob_read` (rtree.c:757-797) |
| `rtree.rs` 605 `shadow_replace_blob(node)` | `nodeWrite` `pWriteNode` `INSERT OR REPLACE INTO '%q'.'%q_node' VALUES(?1, ?2)` (azSql[0], rtree.c:3499) |
| `rtree.rs` 986, 1012 `shadow_replace_int(parent / rowid)` | `rtreeInsertRowid`-side `pWriteParent` `INSERT OR REPLACE INTO '%q'.'%q_parent' VALUES(?1, ?2)`, `pWriteRowid` (azSql[3]) |
| `rtree.rs` 1375 `shadow_int_read(parent)` | `pReadParent` `SELECT parentnode FROM '%q'.'%q_parent' WHERE nodeno = ?1` |
| `rtree.rs` 1430, 1435 `shadow_delete_counted(node / parent)` | `pDeleteNode`, `pDeleteParent` |
| `rtree.rs` 1535 `shadow_replace_int(rowid, None, None)` | `pWriteRowid` with NULL |
| `rtree.rs` 1557, 1730 `shadow_int_read(rowid)` | `pReadRowid` `SELECT nodeno FROM '%q'.'%q_rowid' WHERE rowid = ?1` |
| `rtree.rs` 1595 `shadow_delete_counted(rowid)` | `pDeleteRowid` |
| `rtree.rs` 2363, 3198, 3206 `shadow_get_rowid(rowid)` | `pReadAux` `SELECT * FROM '%w'.'%w_rowid' WHERE rowid=?1` (zReadAuxSql, rtree.c:1830, 3598) |
| `geopoly.rs` 1092 `shadow_get_rowid(rowid)` | geopoly.c:1576, 1658 `zReadAuxSql` |
| `geopoly.rs` 1124 `shadow_int_read(rowid)` | `pReadRowid` |

## Plan

1. fts5: every call site above becomes the SQL text C builds (`%Q`/`'%q'` quoting), stepped
   through `query_sql` / `execute_sql_counted` (the kept-program machinery); the removed
   `idx_cache`, `shadow_wr_seek`, `observe_*` paths are the "second path" and go. The
   `pReader` handle is a blob handle on the port's blob machinery with C's open/reopen/close
   points. The blob handle runs vdbeblob.c's program (`Init, Transaction, TableLock, OpenRead/
   OpenWrite, NotExists, Column, ResultRow, Halt`) on the machine; a reopen resumes it at
   pc 4 (`blobSeekToRow`, vdbeblob.c:70-79).
2. rtree, geopoly: same, one commit per module.
3. Y-53: `sqlite3Fts5IndexSync` `bInSync` (fts5_index.c:7110) and the `fts5SavepointMethod`
   `pzErrmsg` early return (fts5_main.c:3131), checked against the new behaviour.
4. Delete the helpers, `observe_*`, `observes_progress`, `ShadowHint` and their core code.
