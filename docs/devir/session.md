# Devir notu: dal `session` (F4.2: preupdate hook, ardından session eklentisi)

Çalışma ağacı: `/home/hakan/github/sqliters-wt` (eski yol `sqliters-fts3` artık yok), dal `session` (2. tur tabanı 4004aef5 = `tek-c-yolu`).
Bu not tek başına yeterli olacak şekilde yazıldı. Önce `AGENTS.md`, `docs/OZELLIKLER.md` (satırlar `SESSION`, `PREUPDATE_HOOK`) okunur.

## 1. Yapılanlar

### 1.1 Preupdate hook (özellik `preupdate-hook`) — bitti, doğrulandı
Çalışma anı seçeneği, FTS3/FTS5 ile aynı model: `sqliters_types::preupdate_hook_enabled()` / `session_enabled()`
(`crates/sqliters-types/src/compile_options.rs`, Cargo özellikleri `preupdate-hook`, `session` types→core→kök→cli'ye iletilir).
`default` ve `cli-ref` kapalı (referans `sqlite3`/`sqlite3_ext` ikililerinde yok), test ikilileri (`harness.rs`, `set_session_options(true, true)`) testfixture gibi açık başlar; `PRAGMA compile_options` açıkken `ENABLE_PREUPDATE_HOOK`, `ENABLE_SESSION` yazar. `sqlite_options(preupdate)` ve `(session)` yetenek tablosuna eklendi (test_config.c:207, :609).

C fonksiyonu → Rust yeri:
| C | Rust |
|---|---|
| `sqlite3_preupdate_hook` (main.c:2447) | `Connection::preupdate_hook` (core `lib.rs`), `MutationPipeline::set_preupdate_hook` (`execution_context.rs`) |
| `PreUpdate` yapısı, `sqlite3_preupdate_old/new/count/depth/blobwrite` (vdbeapi.c:2311-2584) | `sqliters_types::preupdate::PreUpdate` (`crates/sqliters-types/src/preupdate.rs`); callback `Fn(&PreUpdate, op, db, tbl, key1, key2)`; `old()/new_value()/count()/depth()/blobwrite()` |
| `sqlite3VdbePreUpdateHook` (vdbeaux.c:5793) | `Vdbe::make_preupdate` (`crates/sqliters-vdbe/src/vdbe.rs`) + `VdbeHost::preupdate_hook` (core `vdbe_host.rs`) |
| OP_Insert / OP_Delete `#ifdef` blokları (vdbe.c:5992, 6158) | aynı op kolları, `'op_insert` / `'op_delete` etiketli bloklar (ISNOOP çıkışı, `HAS_UPDATE_HOOK`, `pTab->aCol==0` için `P4Table.no_cols`) |
| `Table` alanları (nCol, iPKey, aCol[].affinity, ColumnToStorage, pPk->aiColumn, varsayılan değerler) | `P4Table.pre: Option<Arc<PreUpdateTable>>`, `p4_table_of` (`sqliters-codegen/src/schema.rs`) açıkken doldurur |
| insert.c: `OP_Delete ISNOOP` (REPLACE), WITHOUT ROWID çakışma atlamasının kapanması, `codeWithoutRowidPreupdate`, xfer'de `OP_RowData` | `sqliters-codegen/src/insert.rs` |
| update.c:1105 `OP_Delete OPFLAG_ISUPDATE\|ISNOOP`, `ONEPASS_MULTI` SAVEPOSITION | `sqliters-codegen/src/update.rs` |
| delete.c:475 truncate'in kapanması, analyze.c: `DELETE FROM` ve `sqlite_stat1` P4 | `delete.rs`, `analyze.rs` (`Db.x_preupdate_callback`, `cgen.rs`'te `DbState.has_preupdate`; ifade önbelleği anahtarına girer) |
| vdbeblob.c:499 incrblob yazması (SQLITE_DELETE, iBlobWrite=sütun) | `Blob::write_at` (core `blob.rs`), `TableSchema::preupdate_table` (`schema.rs`) |
| tclsqlite.c `db preupdate hook/old/new/count/depth` | `db_preupdate_cmd` (`sqliters-tcltest/src/harness.rs`), geçerli bağlam thread-local `CURRENT_PREUPDATE` |
| test1.c `sqlite3_bind_value_from_preupdate` | `cmd_bind_value_from_preupdate` (`harness.rs`) |

Çalıştırma anında hook yoksa ek maliyet yok (`has_preupdate_hook()` önce bakılır). Hook varken eski satır ve yeni kayıt, C'nin tembel okumasının yerine hemen kopyalanır (davranış aynı; yalnız hook kayıtlıyken ek iş).

Sonuçlar (C testfixture / Rust): hook2 34/34 = 34/34; bind2 15/15, Rust 14/15 (bind2-1.2: aşağıdaki "yeniden giriş" sorunu); incrblob4 25/25, Rust 22/25 (5.2.2/5.3.2/5.4.4: Tcl kanalı yazmaları tamponlamıyor, "error flushing ...: I/O error" metni yerine "blob handle has expired"); hook 107/107, Rust 102/107 (aynı 5 alt test hook'tan önce de düşüyordu: komut kancası içinde `execsql`, "yeniden giriş" sorunu); tclsqlite C ile eşit.

### 1.2 Session eklentisi — başlandı (`crates/sqliters-core/src/session/mod.rs`)
Eklenti `sqliters-ext`'e değil çekirdeğe kondu: `sqlite3session.c` bağlantıyı (prepare/step/bind) kullanır, `sqliters-ext` ise çekirdeğe bağımlı değildir. Hazır olan (C satır başvuruları dosyadaki yorumlarda):
- `varint/i64` yardımcıları (333-421), `session_append_value` (`sessionSerializeValue`, 423), `SessionInput` + `input_buffer`/`discard_data` (3476-3523; yığın boyutu `strm_chunk_size()`, test ikilileri 64 olmalı, bkz. 2.4), `session_read_record` (3592), `session_changeset_buffer_tblhdr/record` (3673, 3724).
- `ChangesetIter` (`sqlite3_changeset_iter`): `start*`, `next_one`/`next` (3827-4012), `op`, `pk`, `old`, `new_value`, `finalize` (4021-4167). `pConflict` (conflict/fk_conflicts) henüz yok.
- `session_changeset_invert`, `changeset_invert`, `changeset_invert_strm` (4182-4380). Birim testleri: `cargo test -p sqliters-core --lib session::` (2 test geçiyor).

## 2. Kalan işler (öncelik sırası)

1. **Kayıt (session nesnesi)**: `sqlite3session_create/attach/enable/indirect/isempty/object_config/table_filter/delete`, `sessionPreupdateOneChange`/`sessionUpdateOneChange` (1336-1930), hash tablosu: `sessionPreupdateHash` (567), `sessionChangeHash` (660), `sessionChangeEqual` (709), `sessionGrowHash` (996, yeniden zincirleme sırası aynen korunmalı: değişiklik kümesi çıktı sırası kovaların sırasına bağlı), `sessionTableInfo` (1063), `sessionInitTable` (1230), `sessionGenerateChangeset` (3111), `sqlite3session_changeset/patchset[_strm]` (3241-3290), `sessionMergeUpdate` (832).
   - **Tasarım sorunu:** C hook içinde `PRAGMA table_xinfo` çalıştırır (`sessionTableInfo`). Çekirdek, hook geri çağrısı sırasında aynı bağlantıya yeniden girişe izin vermiyor (`enter()`: "reentrant call into active Connection"). Öneri: `PreUpdate`'e tablo bilgisini taşıtın (sütun adı, `table_xinfo` pk/hidden/dflt alanları, `cid`); `vdbe_host::preupdate_hook`, `slot.schema.tables`'tan her çağrıda küçük bir `Arc` kurar. `sqlite_stat1` için C'nin sahte PRAGMA'sı (`tbl`,`idx`,`stat`) aynen.
   - Tek hook yuvası: C'de `sqlite3_preupdate_hook` oturumları bağlantı başına bağlı liste olarak paylaşır; Rust'ta `Connection::preupdate_hook` tek yuva (C ile aynı: Tcl `db preupdate hook` ile session birbirini ezer).
2. **Uygulama**: `sqlite3changeset_apply[_v2/_v3][_strm]` (4426-6125: `sessionApplyOneOp`, `sessionConflictHandler`, `sessionSeekToRow`, `sessionUpdateToUpdate`, `sessionRetryConstraints`, yeniden deneme tamponu, rebase blob'u, FK ve `SQLITE_CHANGESETAPPLY_*` bayrakları). `sqlite3changeset_conflict/fk_conflicts` için yineleyiciye `pConflict` eklenmeli.
3. **changegroup / concat** (6185-7000: `sessionChangeMerge`, `sessionChangesetToHash`, `sqlite3changegroup_*`, `sqlite3changeset_concat[_strm]`, `sqlite3changegroup_change_*` 7357-7600), **rebaser** (6994-7330), `sqlite3session_diff` (2236), `sqlite3session_config` (7336).
4. **Tcl komutları** (`ext/session/test_session.c`, `sqliters-tcltest`): `sqlite3session CMD DB DBNAME` nesne komutu (attach, changeset, patchset, diff, table_filter, enable, indirect, isempty, memory_used, changeset_size, object_config, delete), `sqlite3changeset_*` (start/next/op/pk/old/new/conflict/fk_conflicts/finalize/invert/concat/apply/apply_v2/apply_replace...), `sqlite3rebaser_*`, `sqlite3changegroup_*`, `sql_exec_changeset`, `sqlite3session_foreach`, `test_changeset_*` yardımcıları. Test ikilileri `set_strm_chunk_size(64)` çağırmalı (SQLITE_TEST: satır 20-24) — henüz çağrılmıyor, ekleyin.
5. **Test sırası:** session1 → session2 → session3 … sessionG-I → session_gen → sessionalter/at/big/blob/change/conflict/corrupt/diff/invert/mem/noact/noop/rebase/rowid/size/stat1/wor → sessionfault* (en son; OOM enjeksiyonu, `bellek-sayi` sapması olabilir, `docs/SAPMALAR.md`'ye yazılmaz, koordinatöre bildirilir).
6. **Çekirdek sorunları (dışarıda):** (a) hook geri çağrısı içinde bağlantıya yeniden giriş (bind2-1.2, hook-3.5/3.7/3.8/3.10/5.2.1 ve session testleri hook içinden `execsql` yapmaz ama bind2 yapar); (b) Tcl incrblob kanalı yazma tamponlaması (incrblob4-5.2.2, 5.3.2, 5.4.4).

## 3. Kullanıcı kararı gereken
- Yok (C'ye sadık seçimler yapıldı). Not: session modülü `sqliters-core` içinde (sqliters-ext değil) — isteğe göre sonradan `sqliters-session` sandık olarak ayrılabilir.

## 4. Test tablosu (ext/session/*.test): C (taban-c) / Rust bu dalda
Rust sütunu: bu oturumun sonunda `session-a-5` koşusundan (hepsi Tcl komut eksikliğinden düşer; 'geçti' sayıları rastlantısal); session komutları (Tcl) henüz yok, hepsi komut hatasıyla düşer.

| dosya | C (taban-c) | Rust (session-a-5) |
|---|---|---|
| changesetfuzz1.test | empty 0/0 | 0 geçti, 0 düştü, betik hatası |
| session1.test | pass 216/216 | 3 geçti, 33 düştü, betik hatası |
| session2.test | pass 91/91 | 1 geçti, 0 düştü, betik hatası |
| session3.test | pass 14/14 | 3 geçti, 11 düştü, betik hatası |
| session4.test | pass 61/61 | 1 geçti, 60 düştü |
| session5.test | pass 145/145 | 1 geçti, 0 düştü, betik hatası |
| session6.test | pass 3/3 | 0 geçti, 3 düştü, betik hatası |
| session8.test | pass 19/19 | 1 geçti, 0 düştü, betik hatası |
| session9.test | pass 86/86 | 47 geçti, 28 düştü, betik hatası |
| sessionA.test | pass 7/7 | 3 geçti, 4 düştü |
| sessionB.test | pass 124/124 | 1 geçti, 3 düştü, betik hatası |
| sessionC.test | pass 38/38 | 3 geçti, 8 düştü, betik hatası |
| sessionD.test | pass 31/31 | 1 geçti, 2 düştü, betik hatası |
| sessionE.test | pass 11/11 | 1 geçti, 2 düştü, betik hatası |
| sessionF.test | pass 28/28 | 1 geçti, 0 düştü, betik hatası |
| sessionG.test | pass 21/21 | 7 geçti, 14 düştü |
| sessionH.test | pass 6/6 | 2 geçti, 4 düştü |
| sessionI.test | pass 7/7 | 1 geçti, 0 düştü, betik hatası |
| session_gen.test | pass 78/78 | 1 geçti, 2 düştü, betik hatası |
| sessionalter.test | pass 39/39 | 2 geçti, 0 düştü, betik hatası |
| sessionat.test | pass 86/86 | 10 geçti, 6 düştü, betik hatası |
| sessionbig.test | pass 5/5 | 3 geçti, 2 düştü |
| sessionbig2.test | pass 6/6 | 1 geçti, 0 düştü, betik hatası |
| sessionblob.test | pass 3/3 | 2 geçti, 1 düştü, betik hatası |
| sessionchange.test | pass 8/8 | 1 geçti, 4 düştü, betik hatası |
| sessionchange2.test | pass 66/66 | 3 geçti, 12 düştü, betik hatası |
| sessionconflict.test | pass 4/4 | 3 geçti, 1 düştü |
| sessionconflict2.test | pass 105/105 | 32 geçti, 73 düştü |
| sessioncorrupt.test | pass 23/23 | 5 geçti, 2 düştü, betik hatası |
| sessiondiff.test | empty 0/0 | 0 geçti, 0 düştü, betik hatası |
| sessionfault.test | pass 11893/11893 | 0 geçti, 4 düştü, betik hatası |
| sessionfault2.test | pass 5167/5167 | 3 geçti, 11 düştü, betik hatası |
| sessionfault3.test | pass 1453/1453 | 1 geçti, 0 düştü, betik hatası |
| sessioninvert.test | pass 41/41 | 1 geçti, 0 düştü, betik hatası |
| sessionmem.test | pass 12/12 | 1 geçti, 1 düştü, betik hatası |
| sessionnoact.test | pass 31/31 | 1 geçti, 0 düştü, betik hatası |
| sessionnoop.test | pass 10/10 | 3 geçti, 7 düştü |
| sessionnoop2.test | pass 54/54 | 2 geçti, 0 düştü, betik hatası |
| sessionrebase.test | pass 116/116 | 1 geçti, 0 düştü, betik hatası |
| sessionrebase2.test | pass 8/8 | 1 geçti, 4 düştü, betik hatası |
| sessionrowid.test | pass 53/53 | 1 geçti, 1 düştü, betik hatası |
| sessionsize.test | pass 23/23 | 1 geçti, 0 düştü, betik hatası |
| sessionstat1.test | pass 34/34 | 1 geçti, 0 düştü, betik hatası |
| sessionwor.test | pass 30/30 | 1 geçti, 0 düştü, betik hatası |
