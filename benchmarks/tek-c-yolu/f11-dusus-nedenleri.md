# Motora düşüş nedenleri — F1.1 sonrası (2026-12-02)

Koşu: `f11` (C yolu varsayılan, `SQLITERS_ROUTE_STATS=1`, 1543 dosya), ikili `target/c-ref-runs/bin/f11/`.
Sonuç `taban-rsv` ile dosya dosya aynı: C ile tam eşit 788 dosya, 701 858 geçen alt test.

"Deyim" sütunu, motorda en az bir adım koşan hazırlanmış deyim sayısıdır. "not routed: X", çekirdeğin C yoluna hiç göndermediği deyim türüdür. "fallback: …", C yolunun reddettiği durumdur.
Sıra, etkilenen dosya sayısına göredir. Bu tablo Faz 1 (F1.2–F1.11) iş listesinin girdisidir.

| Neden | Deyim | Dosya | Örnek dosyalar |
|---|---|---|---|
| not routed: CreateTable | 29804 | 896 | fts5aa, fts5ak, fts5blob, fts5conflict, fts5connect, fts5content |
| not routed: DropTable | 11174 | 315 | fts5aa, fts5ab, fts5ad, fts5alter, fts5columnsize, fts5connect |
| not routed: CreateVirtualTable | 2865 | 248 | fts5aa, fts5ab, fts5ad, fts5ae, fts5af, fts5ag |
| not routed: Pragma integrity_check | 16197 | 213 | fts5aa, fts5aux, fts5blob, fts5corrupt, fts5corrupt2, fts5corruptA |
| not routed: CreateView | 1720 | 155 | fts5connect, fts5content, fts5error, fts5locale, rtree1, affinity3 |
| not routed: Explain | 1274 | 149 | fts5join, fts5plan, fts5trigram, fts5trigram2, fts5vocab, intck1 |
| not routed: CreateTrigger | 1471 | 134 | fts5circref, fts5conflict, fts5connect, fts5content, fts5contentless2, fts5misc |
| not routed: Pragma page_size | 1672 | 119 | fts5corrupt3, fts5corrupt7, fts5fault1, fts5origintext4, intckcorrupt, rtree3 |
| not routed: Pragma auto_vacuum | 7868 | 101 | autovacuum, autovacuum2, avtrans, backup, bestindexH, btreefault |
| not routed: AttachDatabase | 498 | 93 | fts5misc, fts5secure9, fts5vocab, rtree1, rtreeC, rtreedoc |
| not routed: Pragma journal_mode | 2056 | 90 | fts5corrupt7, fts5integrity, attach4, backupnpage, btreefault, cache |
| not routed: DropIndex | 341 | 75 | analyze, analyzeC, attach3, avtrans, boundary2, collate4 |
| not routed: Analyze | 168 | 73 | fts5misc, intck1, rtreeC, alter, altercol, analyze |
| not routed: AlterTable | 1053 | 67 | fts5alter, fts5fault4, fts5misc, rtree1, rtree3, alter |
| not routed: Pragma cache_size | 6443 | 65 | backup, cache, cachespill, conflict, conflict2, dbstatus2 |
| not routed: Pragma writable_schema | 163 | 60 | fts5aux, fts5corrupt, fts5corrupt3, fts5integrity, fts5tokenizer, fts5vocab |
| not routed: CreateTableAs | 10544 | 55 | fts5vocab, rtree1, rtreedoc, affinity3, alter3, alter4 |
| not routed: Vacuum | 1265 | 53 | rtree7, alter2, alter3, autovacuum2, backup, capi3d |
| not routed: Pragma encoding | 200 | 49 | fts5ab, fts5blob, fts5fault4, fts5faultI, fts5integrity, fts5misc |
| not routed: Pragma foreign_keys | 807 | 41 | fts5faultI, fts5misc, rtreedoc, alter4, altercol, alterlegacy |
| not routed: Select | 281 | 39 | intckbusy, intckcorrupt, alterlegacy, attach, avtrans, backup5 |
| not routed: DropTrigger | 142 | 35 | alter, altercol, alterdropcol, alterlegacy, altertab, altertab3 |
| fallback: UTF-16 database | 278 | 34 | fts5ab, fts5blob, fts5fault4, fts5faultI, fts5integrity, fts5misc |
| fallback: generator: sqlite_stat1 was written and not re-read by ANALYZE | 184 | 34 | intck1, rtreeC, analyze, analyzeC, autoindex1, autoindex2 |
| not routed: Pragma wal_checkpoint | 124 | 32 | chunksize, cksumvfs, corruptL, e_walckpt, fallocate, incrvacuum2 |
| not routed: DropView | 87 | 32 | alter2, altercol, alterdropcol, alterlegacy, altertab, altertab3 |
| not routed: Pragma synchronous | 122 | 25 | incrvacuum, io, memdb, mjournal, pager2, pagerfault |
| not routed: DetachDatabase | 84 | 24 | attach, attach2, attach3, attach4, auth, backup |
| not routed: Pragma table_info | 77 | 23 | fts5auto, fts5config, fts5synonym, fts5synonym2, fts5vocab, rtreedoc |
| not routed: Pragma page_count | 55 | 23 | altertab3, autovacuum, autovacuum2, backup, corruptI, corruptK |
| not routed: Insert | 40 | 23 | attach, attach2, e_fkey, e_uri, e_wal, incrblob4 |
| not routed: Pragma recursive_triggers | 43 | 22 | fts5conflict, attach3, autoinc, conflict3, conflict4, e_fkey |
| not routed: Pragma incremental_vacuum | 1466 | 20 | backup, btreefault, corrupt2, e_vacuum, incrblob, incrcorrupt |
| not routed: Pragma locking_mode | 167 | 20 | fts5integrity, fts5misc, dbfuzz001, e_wal, exclusive, exclusive2 |
| fallback: rtreecheck() | 97 | 20 | rtree1, rtree2, rtree4, rtree5, rtree7, rtree8 |
| fallback: generator error: no such function: randstr | 44023 | 19 | autovacuum, avtrans, backup, corrupt, corrupt2, exclusive |
| not routed: Pragma automatic_index | 1422 | 17 | intck1, intck2, intckcorrupt, intckfault, affinity3, autoindex1 |
| not routed: Pragma temp_store | 93 | 17 | fts5fault8, backup, conflict, conflict2, dbstatus2, io |
| not routed: Pragma default_cache_size | 7314 | 15 | fts5conflict, avtrans, exclusive, incrblob_err, incrvacuum, incrvacuum_ioerr |
| not routed: Reindex | 58 | 15 | rtree1, auth, collate9, collateA, e_reindex, gencol1 |
| not routed: Pragma wal_autocheckpoint | 56 | 15 | e_walauto, e_walhook, interrupt2, pagerfault, wal2, wal3 |
| not routed: Pragma count_changes | 40 | 15 | capi2, conflict, conflict2, delete, fkey2, insert2 |
| not routed: Pragma lock_status | 50 | 14 | attach2, backup, cache, e_blobclose, jrnlmode2, lock |
| not routed: Pragma quick_check | 24 | 14 | fts5secure8, bestindexG, corrupt2, corruptD, corruptM, index6 |
| fallback: authorizer | 152 | 11 | altercons2, auth, auth2, auth3, fkey2, fkey7 |
| fallback: open blob handle | 59 | 10 | e_blobclose, e_blobopen, e_blobwrite, incrblob, incrblob2, incrblob3 |
| not routed: Pragma freelist_count | 20 | 10 | autovacuum2, corrupt2, corrupt4, e_vacuum, fallocate, incrvacuum3 |
| not routed: Pragma default_synchronous | 6743 | 8 | fts5conflict, incrblob_err, incrvacuum_ioerr, interrupt, ioerr, vacuum |
| not routed: Pragma foreign_key_check | 79 | 7 | fkey1, fkey2, fkey5, fkey7, fkey8, pragma4 |
| not routed: Update | 28 | 7 | attach, attach2, corruptC, lock, savepointfault, tkt-5ee23731f |
| not routed: Pragma schema_version | 25 | 7 | alter3, alter4, altertab, corrupt, corruptN, memdb1 |
| not routed: Pragma secure_delete | 24 | 7 | corrupt, corruptH, corruptJ, recover, securedel, securedel2 |
| not routed: Pragma journal_size_limit | 19 | 7 | jrnlmode, pagerfault, wal7, walcrash3, walfault2, walpersist |
| not routed: Pragma reverse_unordered_selects | 14 | 7 | fts5corrupt3, fts5misc, delete4, in4, orderby1, rowid |
| not routed: Pragma foreign_key_list | 23 | 6 | e_fkey, fkey1, fkey5, parser1, pragma, without_rowid2 |
| not routed: Pragma fullfsync | 18 | 5 | avtrans, sync, trans, vacuum-into, wal2 |
| not routed: Pragma empty_result_callbacks | 5 | 5 | analyze, misc8, select1, tableapi, vacuum |
| not routed: Pragma trusted_schema | 23 | 4 | fts5content, dbpagefault, like, trustschema1 |
| not routed: Pragma user_version | 14 | 4 | exclusive, jrnlmode, pragma, tableapi |
| not routed: Pragma threads | 14 | 4 | sort, sort2, sort4, sortfault |
| not routed: Pragma full_column_names | 11 | 4 | auth, colname, misc1, select1 |
| not routed: Pragma max_page_count | 10 | 4 | fallocate, sqllimits1, tkt2686, tkt2920 |
| not routed: Pragma cell_size_check | 9 | 4 | corruptL, dbfuzz001, pcacheleak, pragma6 |
| not routed: Pragma legacy_alter_table | 15 | 3 | alterlegacy, altertab2, e_fkey |
| not routed: Delete | 15 | 3 | delete, ioerr, ioerr2 |
| not routed: Pragma index_info | 7 | 3 | pragma, vtab1, without_rowid7 |
| fallback: generator: schema object whose SQL text the generator could not load | 6 | 3 | corruptC, gencol1, trustschema1 |
| not routed: Pragma index_list | 6 | 3 | index7, pragma, without_rowid6 |
| not routed: Pragma index_xinfo | 6 | 3 | pragma, vtab1, without_rowid7 |
| not routed: Pragma vdbe_trace | 4 | 3 | fkey6, pragma, select7 |
| not routed: Pragma cache_spill | 20 | 2 | cachespill, pragma2 |
| not routed: Pragma data_version | 13 | 2 | fts5integrity, pragma3 |
| not routed: Pragma defer_foreign_keys | 12 | 2 | fts5misc, fkey6 |
| not routed: Pragma short_column_names | 6 | 2 | colname, select1 |
| fallback: generator: corrupt sqlite_sequence table | 5 | 2 | autoinc, corruptN |
| fallback: generator error: no such function: test_error | 4 | 2 | func, tempdb |
| not routed: Pragma vdbe_listing | 3 | 2 | coalesce, pragma |
| fallback: generator: table whose removed sqlite_stat1 rows C still remembers | 2 | 2 | analyzeC, existsexpr2 |
| not routed: Pragma autovacuum | 2 | 2 | corruptI, walcrash4 |
| not routed: (no statement) | 19 | 1 | auth |
| not routed: Pragma checkpoint_fullfsync | 14 | 1 | wal2 |
| not routed: Pragma soft_heap_limit | 5 | 1 | softheap1 |
| not routed: Pragma temp_store_directory | 4 | 1 | pragma |
| not routed: Pragma busy_timeout | 3 | 1 | lock |
| not routed: Pragma query_only | 3 | 1 | queryonly |
| not routed: Pragma optimize | 2 | 1 | busy |
| not routed: Pragma ignore_check_constraints | 2 | 1 | check |
| not routed: Pragma omit_readlock | 2 | 1 | misc7 |
| not routed: Pragma application_id | 2 | 1 | pragma |
| not routed: Pragma parser_trace | 2 | 1 | pragma |
| not routed: Pragma sql_trace | 2 | 1 | pragma |
| not routed: Pragma database_list | 1 | 1 | auth |
| not routed: Pragma bogus | 1 | 1 | pragma |
| not routed: Pragma filename | 1 | 1 | pragma |
| not routed: Pragma shrink_memory | 1 | 1 | pragma3 |
| not routed: Pragma table_list | 1 | 1 | pragma4 |
| not routed: Pragma incr_vacuum | 1 | 1 | savepoint |
