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

## 5. 2. tur (kayıt, uygulama, changegroup, rebaser, Tcl komutları) — yapılanlar

Dal `session`, taban 4004aef5. Her commit derlenir, yeni uyarı yok. Dosya/satır başvuruları kodda yorum olarak durur.

### 5.1 Commit'ler
| Commit | İçerik |
|---|---|
| 9369d727 | Kayıt: `Session::create/attach/enable/indirect/isempty/object_config/table_filter/delete/changeset/patchset[_strm]/diff/memory_used/changeset_size`, hash tablosu, `session_preupdate_one_change`; Tcl: `sqlite3session`, session nesne komutları, `sqlite3changeset_start` + `csiterN`, `sqlite3session_foreach`, `sqlite3changeset_invert`, `sql_exec_changeset`, `sqlite3session_config` |
| 51443c81 | `changeset_apply[_v2/_v3][_strm]` (apply.rs), changegroup add/output/add_change/config, `changeset_concat[_strm]`, Tcl apply/concat/changegroup komutları |
| deb5547f | Rebaser (rebaser.rs), apply'da şema uyuşmazlığı `sqlite3_log` iletileri, `sessionReadRecord` varint taşması, `test_changeset`, `sqlite3rebaser_create` |
| a6f459d2 | changegroup `schema` ve `change_begin/int64/null/double/text/blob/finish`, `sessionChangesetExtendRecord` (varsayılan değerlerle genişletme) |
| 990660ac | apply sonunda `sqlite3_set_errmsg` (tcltest `set_db_error_by_conn`), `sql_exec_changeset`'te Tcl SQL işlevleri |
| 8a9a7d91 | `SQLITE_CHANGESETAPPLY_FKNOACTION`: `Connection::session_fk_no_action` (`SQLITE_FkNoAction` biti, ifadeleri süresini doldurur) |
| e26dece8 | INSERT kaydında tanımsız değer = CORRUPT (3956); `retry_constraints`'te ROLLBACK için önceki tamponun saklanması (C'de `cons` takma adı) |
| b96fcda3 | tcltest: `reset_db` artık `db cache size 3` uygular (tester.tcl:135); C'nin LRU çıkarması olmadan "DELETE FROM t1" truncate programı önbellekte kalıyordu |
| (sonraki) | preupdate: kayıtlar veritabanı metin kodlamasında çözülür (`PreUpdate::with_encoding`), UTF-16 veritabanında oturum boş kalıyordu |
| (sonraki) | tcltest: `faultsim_test_result_strict` |
| (sonraki) | `SESSION_MAX_BUFFER_SZ` sınırı (changeset üretimi) |

### 5.2 C -> Rust eşlemesi (özet)
- `crates/sqliters-core/src/session/record.rs`: sqlite3session.c 42-2470 (sessionTableInfo 1063, hash 567-1000, sessionInitTable 1230, UpdateOneChange 1335, PreupdateOneChange 1744, xPreUpdate 1967, attach 2455, generateChangeset 3111, diff 2250+, append update/delete 2700/2799, select SQL 2905).
- `session/apply.rs`: 4399-6125 (SessionApplyCtx 4455, update find 4468, delete/select/insert/stat1 4612-4730, bind 4752-4806, seek 4806, rebase add 4900, conflict handler 4957, apply one op 5053, with retry 5180, retry buffer 5240-5300, unique columns 5330, update-to-update 5370, retry constraints 5524, changeset apply 5758, V23 5990).
- `session/changegroup.rs`: 764-900 (merge record/value/update), 6249 (change merge), 6362-6700 (extend record, find table, one change to hash), 6720 output, 6800-7040 API, 7399-7740 change_* API.
- `session/rebaser.rs`: 7025-7380.
- Tcl: `crates/sqliters-tcltest/src/session_cmds.rs` (test_session.c 60-1540: komutlar `DEFAULT_HOST_BUILTINS`'te `session_cmd` olarak kayıtlı; nesne komutları `HostCmdTarget::{Session,SessionIter,Changegroup,Rebaser}`).

### 5.3 Hook paylaşımı (tasarım)
C'de `sqlite3session_create` tek preupdate yuvasını kullanır, oturumlar `pNext` zinciriyle paylaşır. Rust: `static CHAINS: Mutex<HashMap<conn_id, Arc<SessionChain>>>` (`Connection::conn_id()`), zincir yeni oturum önde. `install_hook` `Connection::preupdate_hook_scoped` ile tek kapanış kurar; kapanış zinciri dolaşıp `x_pre_update` çağırır. `session_delete` oturumu çıkarır, kancayı `sqlite3_preupdate_hook(db,0,0)` gibi kaldırır, oturum kalmışsa yeniden kurar. Tcl `db preupdate hook` ile oturum birbirini ezer (C gibi). Kanca içinde SQL (PRAGMA table_xinfo) `ScopedScalarSql` ile ödünç bağlantı üstünden (Y-13); `SessionSql` iki gerçekleme: `ConnSql` (bağlantı) ve `ScopedSql` (kanca).

### 5.4 Kapsam bulguları
- `sqlite3_log` iletileri yalnız apply'daki üç şema uyuşmazlığı için var; başka `sqlite3_log` yok.
- Geri çağırmalar (table_filter, conflict) oturum `Mutex`'i tutulurken Tcl çalıştırır; aynı oturumu geri çağırma içinde kullanmak kilitlenir (C'de serbest).
- `nMalloc` (memory_used) yaklaşık: boyutlar 8'e yuvarlanır; sessionmem yalnız tek yönlü ilişkileri sınar.
- `SESSION_MAX_BUFFER_SZ` (1434) yalnız `generate_changeset`'te uygulanıyor (sessionbig 5/5 geçer, ~6 dk debug); changegroup/rebaser/apply tamponlarında yok. sessionbig'in süresi performans fazında (Faz 7) yeniden bakılmalı.
- OOM: session kodunda bütçeli ayırma noktası yok; sessionfault 1649/11893, sessionfault2 273/5167, sessionfault3 158/1453 alt test (hepsi geçiyor, sayı farkı `bellek-sayi` türünde ama kapsam eksik olduğu için "geçici (kapsam eksik)" olmalı; SAPMALAR'a koordinatör işler).
- `changesetfuzz1.test`, `sessiondiff.test`: `test_find_binary`/`test_find_sqldiff` tcltest'te tanımlı değil (koord-m12'de de script-error; C'de "empty"). tester.tcl yordamları `host.sqlite_test_dir` ile yükleniyor; ext/session'dan çalışınca bulunamıyor, nedeni incelenmedi.
- `blob.rs` incrblob yazması `PreUpdate`'e kodlama vermiyor (UTF-16 veritabanında metin sütunu için yanlış olur).
- Tcl `sqlite3changeset_apply` bayrakları (`-nosavepoint`, `-noaction`, `-invert`, `-ignorenoop`, `-noupdateloop`) C'deki önek kuralıyla.

### 5.5 Kalan işler
1. Session koduna R+ bütçe noktaları (sessionfault* sayı eşliği), `SESSION_MAX_BUFFER_SZ` öbür tamponlarda.
2. sessionbig performansı (debug ikilide ~385 s).
3. `test_find_binary` sorunu (changesetfuzz1, sessiondiff, sqldiff1) ve `blob.rs` kodlama.
4. Geri çağırma sırasında Mutex tutmama.

### 5.6 Sonuçlar (ext/session/*.test)

C = taban-c, önce = koord-m12, sonra = bu dal.

| Dosya | C | Rust önce (koord-m12) | Rust sonra |
|---|---|---|---|
| changesetfuzz1.test | empty 0/0 | script-error 0/0 | script-error 0/0 |
| session1.test | pass 216/216 | script-error 3/36 | pass 216/216 |
| session2.test | pass 91/91 | script-error 1/1 | pass 91/91 |
| session3.test | pass 14/14 | script-error 3/14 | pass 14/14 |
| session4.test | pass 61/61 | fail 1/61 | pass 61/61 |
| session5.test | pass 187/187 | script-error 1/1 | pass 187/187 |
| session6.test | pass 3/3 | script-error 0/3 | pass 3/3 |
| session8.test | pass 19/19 | script-error 1/1 | pass 19/19 |
| session9.test | pass 86/86 | script-error 47/75 | pass 86/86 |
| sessionA.test | pass 7/7 | fail 3/7 | pass 7/7 |
| sessionB.test | pass 124/124 | script-error 1/4 | pass 124/124 |
| sessionC.test | pass 38/38 | script-error 3/11 | pass 38/38 |
| sessionD.test | pass 31/31 | script-error 1/3 | pass 31/31 |
| sessionE.test | pass 11/11 | script-error 1/3 | pass 11/11 |
| sessionF.test | pass 28/28 | script-error 1/1 | pass 28/28 |
| sessionG.test | pass 21/21 | fail 7/21 | pass 21/21 |
| sessionH.test | pass 6/6 | fail 2/6 | pass 6/6 |
| sessionI.test | pass 7/7 | script-error 1/1 | pass 7/7 |
| session_gen.test | pass 78/78 | script-error 1/3 | pass 78/78 |
| sessionalter.test | pass 39/39 | script-error 2/2 | pass 39/39 |
| sessionat.test | pass 86/86 | script-error 10/16 | pass 86/86 |
| sessionbig.test | pass 5/5 | fail 3/5 | pass 5/5 |
| sessionbig2.test | pass 6/6 | script-error 1/1 | pass 6/6 |
| sessionblob.test | pass 3/3 | script-error 2/3 | pass 3/3 |
| sessionchange.test | pass 8/8 | script-error 1/5 | pass 8/8 |
| sessionchange2.test | pass 66/66 | script-error 3/15 | pass 66/66 |
| sessionconflict.test | pass 4/4 | fail 3/4 | pass 4/4 |
| sessionconflict2.test | pass 105/105 | fail 32/105 | pass 105/105 |
| sessioncorrupt.test | pass 26/26 | script-error 5/7 | pass 26/26 |
| sessiondiff.test | empty 0/0 | script-error 0/0 | script-error 0/0 |
| sessionfault.test | pass 12432/12432 | script-error 0/4 | pass 1649/1649 |
| sessionfault2.test | pass 5347/5347 | script-error 3/14 | pass 273/273 |
| sessionfault3.test | pass 1467/1467 | script-error 1/1 | pass 158/158 |
| sessioninvert.test | pass 41/41 | script-error 1/1 | pass 41/41 |
| sessionmem.test | pass 12/12 | script-error 1/2 | pass 12/12 |
| sessionnoact.test | pass 31/31 | script-error 1/1 | pass 31/31 |
| sessionnoop.test | pass 10/10 | fail 3/10 | pass 10/10 |
| sessionnoop2.test | pass 54/54 | script-error 2/2 | pass 54/54 |
| sessionrebase.test | pass 116/116 | script-error 1/1 | pass 116/116 |
| sessionrebase2.test | pass 8/8 | script-error 1/5 | pass 8/8 |
| sessionrowid.test | pass 53/53 | script-error 1/2 | pass 53/53 |
| sessionsize.test | pass 23/23 | script-error 1/1 | pass 23/23 |
| sessionstat1.test | pass 34/34 | script-error 1/1 | pass 34/34 |
| sessionwor.test | pass 30/30 | script-error 1/1 | pass 30/30 |

Doğrulama (son kod değişikliğinden sonra, etiketler `target/c-ref-runs/` altında):
- Tcl: `ref-e-broad2` (524 dosya: 480 çekirdek/ext + 44 session, dondurulmuş ikili): koord-m12'ye göre kötüleşen yok. like.test like-14.2 zaman ölçümlü, yük altında düştü, tek başına geçer. Düşmeyen: changesetfuzz1, sessiondiff (tabanda da script-error; `test_find_*`). `ref-e-broad` (222 dosya, 3 commit eski ikili) de kötüleşmedi.
- CLI betikleri `ref-e-sql`: 27/27, koord-m12-sql ile aynı.
- `cargo test --workspace --no-fail-fast -j 4`: 63 benzersiz düşen test, koord-m12-cargo-fails.txt ile aynı küme.
- hook, hook2, bind2, incrblob4: C ile aynı sayıda geçer (113, 34, 15, 25).
- sessionfault* alt test sayıları C'den az (158, 273, 1649; C 1467, 5167, 11893), hepsi geçer: session kodunda bütçeli ayırma noktası yok (kapsam eksik).


## 6. 3. tur

Dal `session`, taban fbbfba42. Etiketler `target/c-ref-runs/` altında: `ref-e3-i1` (madde 1), `ref-e3-s1` (44 session, 2. tur ikilisi), `ref-e3-s2` (madde 1-3 sonrası ikili `bin/ref-e3-b`), `ref-e3-s3` (bütçe sonrası). Liste dosyaları `scratchpad/ref-e/*.lst`.

### 6.1 Madde 1: test_find_*
Neden: ext/* betiklerinde `sqlite_test_dir` betik dizinidir, tester.tcl orada yok, yordamlar tanımlanmıyordu (`harness.rs` bootstrap, kaynak köklerinden aranır). tester.tcl:2529-2596 aynen dosyadan alınır; `test_binary_name` yalnız `sqlite3`->`sqliters` eşlemesiyle geçersiz kılınır (önceden vardı). Önce/sonra (C / Rust): changesetfuzz1 empty/empty (önce script-error), sessiondiff empty/empty (önce script-error), sqldiff1 empty/empty (önce script-error), recover pass 20/20 (C: no-result), shell2 28/28, rbudiff/expert1 atlanır. avfs: C 18/18, Rust 13/18 (avfs-3.x "TCL Error: unknown error"); önceki ikiliyle (r33-eb41c29) de aynı: bu işin bozduğu değil, ayrı iş.
Commit c130d315.

### 6.2 Madde 2: geri çağırma sırasında kilit
Geri çağırma envanteri (C): xTableFilter 1945 (`sessionFindTable`, DML içinde, ayrıca `sqlite3session_diff` 2250 `bAutoAttach++`), xOutput 3234/3255, 4359/4371, 6761/6786, 7280; xConflict 5026/5035; xFilter 5812/xFilterIter; xInput 3536. test_session.c yalnız 193 (table filter), 602/625 (apply filter), 775 (conflict) satırlarında Tcl çalıştırır; stream giriş/çıkış geri çağırmaları (testStreamInput/Output) betik çalıştırmaz.
- Table filter: oturum kilidi bırakılarak çağrılır (`record.rs` `find_table(&Mutex<SessionState>, ..)`, `x_pre_update` ve `Session::diff`); `TableFilter = Arc<dyn Fn + Send + Sync>`. Deney (`scratchpad/ref-e/x/zz_reent.test`): filtre içinde `S enable/indirect/isempty/memory_used/attach`: C ve Rust aynı sonuç (önceden Rust kilitlenip zaman aşımı). Conflict/filter işleyicisi içinde `S2 changeset`, `G add/output`: C ve Rust aynı; apply kilit tutmaz.
- xOutput: oturum durumu kilitli; kendi xOutput'unda oturum çağrısı kilitlenme yerine tanımlı sonuç: rc dönenler SQLITE_MISUSE, `enable/indirect` 0, `isempty` false, `memory_used/changeset_size` 0 (`Session::s()` None, `IN_OUTPUT`). C'de bu çağrının sonucu tanımsız (tablo değiştiren) ya da pratikte denenmemiş; test_session.c xOutput'u betik çalıştırmadığı için hiçbir test bunu gerektirmiyor. Birim test `xoutput_may_call_the_session`.
- KAPSAM BULGUSU: filtre içinden `S changeset` (SQL çalıştıran çağrı): C `SQLITE_BUSY` (SAVEPOINT, yürüyen deyim var), Rust `SQLITE_MISUSE` (çekirdek yeniden-giriş korumasından, `enter()`); bu çekirdek/Y-13 işi (bağlantı geri çağırmada yeniden girişe izin vermiyor), session kodunda düzeltilmez.
- Filtre içinde `S delete`: C'de serbest bırakılmış bellek kullanımı (tanımsız); Rust'ta oturum `Arc` ile yaşar, tanımlı.

### 6.3 Madde 3: SESSION_MAX_BUFFER_SZ
`mod.rs`: `buffer_grow` (1433-1455: nBuf+nByte > sınır -> NOMEM, `*pRc` hatalıysa hiç iş yapmaz), `append_byte/varint/blob/value/table_hdr` (2566-2700, 3123), `max_buffer_sz/set_max_buffer_sz` (C'de sabit; yalnız birim test için ayar). Uygulanan yerler (C satırı): invert çıktısı 4276-4317; changegroup çıktısı 6776-6778 + `sessionAppendTableHdr`; changeset üretimi 3211-3214, 2735-2808 (`session_append_update/delete` rc döner); rebase çıktısı 7196-7263 + `sessionAppendRecordMerge` 7050 + `sessionAppendPartialUpdate` 7099; `sessionRebaseAdd` 4919-4932; apply `constraints` 5009; `sessionChangesetExtendRecord` 6448-6513; `checkChangeParams` 7490 (`change_*` nReq); akış girişi `sessionInputBuffer` 3535. Birim test `buffers_stop_at_the_limit` (sınır küçültülerek: invert, changegroup output, rebase, change_blob). Uygulanmayan: SQL metni tamponları (2944-3019, 4538-4740, 5486-5504): Rust'ta `String` ile kuruluyor, veriye bağlı büyümüyor. Tam 2 GB testi yalnız sessionbig (changeset üretimi) ile yapılır; apply/changegroup/rebaser için 2 GB testi pratik değil, sınır birim testle denendi.

### 6.4 Madde 4: R+ bütçe noktaları (kısmen)
Bağlananlar (`record.rs`, `malloc64` = sqlite3_malloc64 karşılığı, koruma RAII `SessionState.guards`):
| C | Rust | durum |
|---|---|---|
| 2392 sqlite3session_create | `Session::create` (Result) | bağlı |
| 1006 sessionGrowHash (apNew) | `grow_hash` (başarısızlıkta tablo büyümez; nChange==0 ise ERROR) | bağlı |
| 1146 sessionTableInfo pAlloc | `init_table` | bağlı |
| 1368 sessionUpdateOneChange pNew | `update_one_change` (rc döner, eski serbest) | bağlı |
| 1861 sessionPreupdateOneChange pC | `preupdate_one_change_body` (nEntry++ C gibi önce) | bağlı |
| 2513 sqlite3session_attach pTab | `attach` | bağlı |
Bağlanmayanlar: 1457 sessionBufferGrow realloc64 (hit sayısı C'nin nAlloc ikiye katlamasına bağlı; Rust `Vec<u8>`'de nAlloc yok: `SessionBuffer{buf,n_alloc,guard}` yapısı gerekir, mekanik ama ~100 çağrı yeri), 3447 iter, 3592 sessionValueSetStr (Value yükünde koruma yuvası yok), 4307 apVal, 4478 aUpdateMask, 4527 SessionUpdate, 5464 aUnique, 6245/6279/6346 changegroup değişiklikleri, 6556 tablo, 6807 changegroup, 7301 rebaser, 7427 cd.aBuf, mprintf (1106-3000) ve prepare çekirdek noktaları (çekirdeğin işi). sessionfault* sayıları: bkz. sonuç tablosu (6.5). C sayıları çekirdeğin prepare/step ayırmalarını da içerdiğinden session noktaları tek başına eşliği sağlamaz; sayı uydurulmadı.

### 6.5 Sonuçlar
C (taban-c) / Rust sonra (ref-e3-s2: madde 1-3; ref-e3-s3: bütçe + blob.rs). Önceki (koord-r33/2. tur sonu) Rust: changesetfuzz1, sessiondiff script-error; diğer 42 session dosyası C ile eşit.
| Dosya | C | Rust önce | Rust sonra |
|---|---|---|---|
| changesetfuzz1.test | empty | script-error | empty |
| sessiondiff.test | empty | script-error | empty |
| sqldiff1.test | empty | script-error | empty |
| sessionfault.test | pass 12432 | pass 1649 | pass 1826 |
| sessionfault2.test | pass 5347 | pass 273 | pass 291 |
| sessionfault3.test | pass 1467 | pass 158 | pass 163 |
| incrblob4 / hook / bind2 | pass 25 / 113 / 15 | aynı | aynı |
Kalan 41 session dosyası ref-e3-s2'de C ile eşit. avfs (13/18) ve expert1 (atlanır) bu işten önce de farklıydı.

### 6.6 Madde 5: blob.rs
`Blob::write_at` preupdate kaydını artık veritabanının metin kodlamasında verir (`with_encoding(inner.effective_encoding())`, blob.rs ~790). core/lib.rs'e dokunulmadı.

### 6.7 Kalan işler
1. `SessionBuffer{buf,n_alloc,guard}` ile 1457 realloc64 noktaları ve 6.4'teki bağlanmamış noktalar (sessionfault sayıları C'ye yaklaşır; tam eşlik çekirdek prepare/step ayırma noktalarına da bağlı).
2. Filtre içinden SQL çalıştıran çağrıda BUSY/MISUSE farkı (çekirdek yeniden girişi, Y-13).
3. avfs-3.x "unknown error" (session dışı).
4. sessionbig süresi (Faz 7).

## 7. 4. tur (R+ bellek bütçesi: SessionBuffer ve kalan ayırma noktaları)

### 7.1 Yapılanlar (commit, dal `session`)
- 1abf53f6 `SessionBuffer {buf, n_alloc, guard}`: C `sessionBufferGrow` (1433-1457), nAlloc 128'den ikiye katlama, `SESSION_MAX_BUFFER_SZ` kırpması; bütün ekleme noktaları (apVal 4307 ve cd.aBuf dahil) bütçeli/hata dönen.
- 2ce1668b yineleyici 3447, tblhdr 3824 ve 5302.
- 20601919 Value nesneleri/yükleri 3647/3592, pZeroBlob 1800.
- 1a8df6d1 sessionTableInfo bloğu 1146 (her çağıran için), apply zTab 5814.
- e9eef3f6 aUpdateMask 4478, SessionUpdate 4527, aUnique 5464.
- 26165a5a changegroup/rebaser: 6245/6279/6346, 1006, 6556, 6807, 6859, 7301, 7420, 7427, kalıcı `rec`.
- 49c96543 SQL metin kurucuları C sırasıyla `append_str/ident/integer/printf` ile (sessionSelectStmt 2905-3011, UpdateFind, DeleteRow, InsertRow, UpdateToUpdate, PrepareDfltStmt 2955, sessionPrepare 2877 hata kopyası).
- 20161715 `change_finish`: kalıcı `cd.record` SessionBuffer (7698) ve mprintf hata iletileri.

### 7.2 Nokta tablosu (C satırı -> Rust)
| C | Rust | durum |
|---|---|---|
| 1433 sessionBufferGrow | `SessionBuffer::grow` | bağlı |
| 1146 table info | `session_table_info` | bağlı |
| 1800 pZeroBlob | `SessionState.zero_blob` | bağlı |
| 3447 yineleyici | `ChangesetIter::start*` | bağlı |
| 3592/3647 Value | `session_read_record` ValueGuard | bağlı |
| 4307 apVal | invert `ap_val` | bağlı |
| 4478 aUpdateMask / 4527 SessionUpdate | apply.rs `update_find` | bağlı |
| 5464 aUnique | `update_to_update` | bağlı |
| 6245/6279/6346 | `session_change_merge` | bağlı |
| 6556, 6807, 6859, 7301, 7427 | changegroup/rebaser | bağlı |
| mprintf/prepare | `append_printf`, `mprintf`, `session_prepare` | bağlı; prepare'in kendi ayırmaları çekirdek (kapsam eksik) |

### 7.3 Boşluk kanıtı
Yöntem: C testfixture kopyasında `test_malloc.c` yamalı (FAULTLOG: her başarısız malloc'ta `backtrace_symbols_fd`), `addr2line -a -i -f` ile çerçeveler çözülür (amalgamation'da session fonksiyonları sqlite3.c içinde, static'ler satır içi). Rust tarafında aynı şey `faultsim_step`te `Backtrace`. Her olayın ilk başarısızlığı gruplanır: A session sahipli ayırma, B1 printf, B2 prepare, B3 step, B4 diğer çekirdek, D yalnız çekirdek. Betikler scratch'te (`ref-e/e4/analyze.py`).

| grup | sf C | sf Rust | sf2 C | sf2 Rust | sf3 C | sf3 Rust |
|---|---|---|---|---|---|---|
| A session | 1670 | 820 | 620 | 579 | 226 | 253 |
| B1 printf | 386 | 0 | 458 | 0 | 188 | 0 |
| B2 prepare | 2921 | 1293 | 2813 | 223 | 544 | 138 |
| B3 step | 1354 | 0 | 608 | 0 | 406 | 0 |
| B4 diğer | 65 | 0 | 70 | 0 | 38 | 0 |
| D çekirdek | 5996 | 316 | 756 | 28 | 46 | 1 |
| toplam ilk hata | 12392 | 2429 | 5325 | 830 | 1448 | 392 |

Not: Rust'ta B1 (printf) A grubuna düşer (malloc64 session içinde). Alt test sayıları: C 12432/5347/1467; 3. tur sonrası Rust 2162/616/327; 4. tur sonu sessionfault 2469 (diğerleri raporda).
Bulgu: kalan fark B2/B3/B4/D, yani çekirdek (prepare, step, pager, VDBE) ayırmaları; session kodunun kendi noktaları bağlı. Çekirdek bütçe kapsamı kapanmadan `bellek-sayi` sapması önerilmez (AGENTS.md: kapsam eksikliği sapma değildir).

### 7.4 Kalan işler
1. Çekirdek ayırma noktaları (prepare/step/OP_Column Mem, pager) bütçeye bağlanınca sessionfault* yeniden ölçülür.
2. sessionDiff mprintf zinciri (sessionDiffFindNew vb.) ve sessionStat1Sql ayrıca gözden geçirilmeli.
3. Doğrulama sonuçları: etiketler `ref-e4-s*` (target/c-ref-runs).
