# Devir notu: dal `modul-sql` (Y-52 / Y-53), worktree sqliters-wt

## 1. Yapılanlar
| Commit | İçerik |
|---|---|
| b6ce12c7 | Kapalı envanter: docs/tasarim/modul-golge-g-c.md (her yardımcı çağrı yeri -> C deyimi/blob çağrısı, C satırı) |
| 8b0c8227 | fts5 (+ fts3 ReadBlock) kısayolsuz: core `module_blob.rs` (vdbeblob.c:54-116, 154-336 programı: Init/Transaction/TableLock/OpenRead|Write/NotExists/Column/ResultRow/Halt; açılış 7 op, reopen pc 4'ten 3 op; geri alma imleci düşürür, reopen SQLITE_ABORT), `VTabHostContext::blob_open/reopen/bytes/read/write/close`; fts5 deyimleri C metniyle (tek tırnaklı `%Q`), idx_cache/wr_seek/observe_* kaldırıldı, sqlite3Fts5IndexCloseReader noktaları |
| c87270b5 | 1. tur devir notu |
| c5d59fda, 863e6140 (2. tur, aşağıda) | fts5interrupt tık eşitliği: vtabLockShadowTables, tek adımlı deyimler, SQLITE_DEBUG denetimleri, bInSync |

## 2. 2. tur (fts5interrupt tık eşitliği)

Yöntem: C testfixture gdb (python) altında her `sqlite3_step` için `sqlite3_stmt_status(VM_STEP)` farkını, `sqlite3_blob_open/reopen/close/read` çağrılarını ve `DbProgressHandler` vuruşlarını (çağıran yığınla) kaydeder; Rust tarafında geçici bir `ZZ_STEPLOG` (Vdbe::exec sarmalayıcısı; commit'e girmedi) her `exec` için op sayısını yazar. İki çıktı adım adım karşılaştırılır. NOT: C `testfixture` bir SQLITE_DEBUG derlemesidir; `#ifdef SQLITE_DEBUG` blokları (fts5AllocateSegid'deki `assert_nc(sqlite3_step(pIdxSelect))`, fts5TestTerm, fts5TestDlidxReverse) adımları ve ilerleme tıklarını değiştirir; port da bunları taşır. Araçlar scratch'te (`ref-m/st.py`, `cmp.sh`, `cmpt.sh`, `pc.test`, `fi2.test`), kalıcı değil.

Kapatılan farklar (C satırıyla):
1. **vtabLockShadowTables** (vtab.c:1235-1258, sqlite3VtabMakeWritable:1276): paylaşımlı önbellekli (SQLITE_DEBUG derlemede her kalıcı) veritabanında vtab'a yazan deyim, vtab'ın gölge tablolarına `OP_TableLock` ekler (tblHash sırasıyla). Portta yoktu: dış INSERT/UPDATE/DELETE 5 op eksik çalışıyor, EXPLAIN farklı çıkıyordu. `sqliters-codegen/src/vtab.rs` `vtab_lock_shadow_tables`.
2. **fts5IndexDataVersion** (fts5_index.c:1327-1352): tek `sqlite3_step` + `sqlite3_reset`. Port deyimi sonuna kadar çalıştırıyordu (+1 op). Yeni `VTabHostContext::query_sql_first_row_flags` (çekirdekte `ModuleFirstRowScope`: makine ilk satırdan sonra durur, `vm.halt` = sqlite3_reset). Aynı biçim C'nin tek adım attığı yerlerde: pIdxSelect (fts5_index.c:2755), pIdxNextSelect (2842), LOOKUP / LOOKUP_DOCSIZE (fts5_storage.c), `fts5StorageCount`, integrity docsize.
3. **fts5AllocateSegid SQLITE_DEBUG bloğu** (fts5_index.c:4248-4267): `assert_nc(sqlite3_step(pIdxSelect)!=SQLITE_ROW)` yalnız `sqlite3_fts5_may_be_corrupt==0` iken adımlanır (`assert( may_be_corrupt || (x) )`, fts5Int.h:130). `sqliters_types::FTS5_MAY_BE_CORRUPT` (C'deki gibi ilk değer 1; fts5_common.tcl 0 yapar; tclsuite komutu bunu okur/yazar).
4. **fts5 integrity-check SQLITE_DEBUG denetimleri** (fts5_index.c:8527-8567 fts5TestDlidxReverse, 8572-8611 fts5QueryCksum, 8620-8725 fts5TestUtf8/fts5TestTerm, 8986-9081): C her terim için ASC/DESC sorgusu ve önek dizinleri için FTS5INDEX_QUERY_TEST_NOIDX sorgusu çalıştırır; portta yoktu (3385 tıklık integrity-check portta 271). `Fts5Index::test_term/query_cksum/test_dlidx_reverse`, `fts5_test_utf8`; `query_inner` TEST_NOIDX (7744) ve `if( pConfig->bTokendata ) fts5IndexFlush(p)` (7724) noktalarını taşıyor.
5. **sqlite3Fts5IndexSync bInSync koruması** (fts5_index.c:7110-7114; Y-53 a).

Sonuç (`ref-m/pc.test`: `progress 1`, deyim başına tık, C / port önce / port sonra):
| Deyim | C | önce | sonra |
|---|---|---|---|
| ilk INSERT (şema yüklemeli) | 129 | 74 | 78 |
| INSERT#5 | 214 | 207 | 211 |
| COMMIT | 87 | 88 | 87 |
| SELECT MATCH | 87 | 88 | 81 |
| UPDATE | 210 | 209 | 210 |
| DELETE | 173 | 173 | 173 |
| integrity-check | 3385 | 271 | 3165 |
fts5interrupt döngüsü (fts5_common.tcl ile, `ref-m/fi2.test`): INSERT C 232 / port 212 -> 226 -> 232, COMMIT C 202 / port 182 -> 196 -> 202. Dosya alt test sayısı: C 438, port 379 -> 395 (R39) -> 398 -> **438 (eşit)** 863e6140 sonrası.

## 3. Kalan fark (kanıtlı, kapanmadı) = Kapsam bulguları
- **sqlite3ProgressCheck** (util.c:218) 863e6140 ile port edildi (where.c:3160, 3698; select.c:2428; `Host::progress_ops/progress_invoke`, `Parse.n_progress_steps`). Kalan: vdbeaux.c:637 (resizeResolveLabel, >=100 etiket) çağrısı yok. Sonuç: fts5interrupt 438/438 (C 438). pc.test: INSERT#5 214/214, COMMIT 87/87, UPDATE/DELETE eşit.
- **Hâlâ farklı tıklar** (pc.test/q1.test): ilk deyimde şema yükleme 129/78; `SELECT rowid FROM t1 WHERE rowid=3` 35/34 (fts5 rowid planı, neden bulunmadı); `MATCH` 87/84 (INSERT/COMMIT sonrası), integrity-check 3385/3173 (storage_scan akışı, aşağıda).
- **Şema yüklemesinin tıkları**: C, bağlantıda ilk deyim hazırlanırken `sqlite3InitOne` içinde `SELECT*FROM sqlite_master ORDER BY rowid`'i `sqlite3_exec` ile VDBE'de çalıştırır (ilk INSERT'te 51 tık = 14 + 5x7 + 2; kesinti de görür). Port satırları `host.schema_rows()` ile doğrudan okur (ikinci yol). Ayrı açık: ilerleme işleyicisi testlerini ve ilk deyimdeki kesintiyi etkiler.
- **SQLITE_DEBUG kararı**: referans `testfixture` debug derlemesi; debug blokları taşındı. Üretim (NDEBUG) C derlemesinde bu deyimler çalışmaz: karar bekleyen konu olarak DURUM.md'ye yazılmalı.
- fts5.rs `storage_scan` içerik taramasını belleğe alıp sonra satır satır docsize arar; C adım adım yürütür (SCAN adımı, docsize LOOKUP, SCAN adımı ...). Toplam aynı, sıra farklı (kesinti/trace görünümü). Düzeltme: akışa çevirmek.

## 4. Yapılmayan işler (öncelik sırası)
1. rtree: `pNodeBlob` tutamacı (rtree.c:723-797 nodeBlobReset/nodeAcquire) ve rtreeSqlInit (rtree.c:3490-3600, 8 kalıcı deyim). Yardımcı çağrıları `rtree.rs` satır 475, 605, 986, 1012, 1375, 1430, 1435, 1535, 1557, 1595, 1730, 2363, 3198, 3206 ve `rtree/geopoly.rs` 1092, 1124 (envanter: docs/tasarim/modul-golge-g-c.md).
2. Sonra geopoly, sonra yardımcıların (`shadow_*`, `observe_*`) ve çekirdek gerçeklemelerinin silinmesi.
3. Y-53 (b): `fts5SavepointMethod` `pzErrmsg` erken dönüşü (fts5_main.c:3223). `pConfig->pzErrmsg` xUpdate/xFilter/xSync/xColumn/xIntegrity/init sırasında set (fts5_main.c:421, 1515, 1994, 2159, 3141, 3797); portta karşılığı bir bayrak yok. Öneri: `Fts5Table`'da paylaşılan `AtomicBool pz_errmsg`, bu 6 giriş noktasında RAII ile set/geri yükle, `savepoint` başında `if pz_errmsg { return Ok }`. Not: port durum muteksini yeniden alacağı için iç içe xSavepoint'in portta ulaşılabilirliği ayrıca incelenmeli.
4. fts3 `pSegments` tutamacı ve `sqlite3Fts3SegmentsClose` noktaları.
5. Blob çöp toplama: düşen ModuleBlob'un Vdbe'si bir sonraki blob açılışında halt edilir; C kapatmayı `sqlite3Fts5IndexCloseReader` (fts5_index.c:842) gibi noktalarda `sqlite3_blob_close` ile yapar: `close_reader()` ve `MultiIter` Drop'u ctx almıyor.
6. `storage_scan`'in akışa çevrilmesi (yukarıda).

## 5. Koşular (2. tur)
- `ref-m2-s2` (503 dosya, frozen bin1 = 863e6140): koord-r38 ile durum/geçen aynı; tek fark alt test toplamları: fts5interrupt 379 -> 438 (C 438); fts5fault* (bellek-sayi, hepsi pass) +-; rtree3 +15; interrupt.test 3090 -> 3087 (C 3098, pass; nedeni incelenmedi, ilerleme işleyicisi tıkları ya da şema yükleme farkı olabilir).
- CLI betikleri `ref-m2-sql2`: koord-r37-sql ile aynı (27 betik).
- `cargo test --workspace --no-fail-fast -j 4`: 62 başarısız, koord-r38 listesiyle aynı adlar; tek yeni (`tombstone_rebuild_...`) round 1'den kalan sahte ctx blob_open eksiğiydi, da81cdea ile düzeldi (tek başına geçti, tam koşu tekrarlanmadı).
- Taban ref: koord-r38 / taban-c. `ref-m2-s1` yarıda durduruldu (yerine s2).


# 3. tur (Y-58, rtree/geopoly, yardımcıların silinmesi)

## 6. Yapılanlar (3. tur)
Y-58 (SQLITE_DEBUG kapısı, hepsi `sqliters_types::debug_enabled()`):
| Blok | C `#ifdef SQLITE_DEBUG` | Port |
|---|---|---|
| fts5AllocateSegid `assert_nc(sqlite3_step(pIdxSelect))` ve `fts5IdxSelectStmt` hazırlığı | fts5_index.c:4248-4267 | `fts5_index.rs` `alloc_segid` (kapı + `FTS5_MAY_BE_CORRUPT`) |
| fts5TestDlidxReverse / fts5TestTerm (boş makro, `#else`) | fts5_index.c:8527-8731 | `integrity_check_segment` ve `integrity_check` çağrı yerleri kapılı |
| TEST_NOIDX (`bPrefixIndex==0 \|\| flags&TEST_NOIDX`) | fts5_index.c:7743-7748 | `fts5_index/read.rs` `query_inner` (`bPrefixIndex==0` C'de yalnız DEBUG'da var; port'ta karşılığı olmayan `prefix-index` komutu aşağıda) |
| `cksum3/term/bTestFail` ve `bTestFail -> FTS5_CORRUPT` | fts5_index.c:8994-8999, 9068-9076 | `bTestFail` yalnız kapılı `test_term` ile kurulur |
| `sqlite3_fts5_may_be_corrupt` | fts5_main.c:25-27, fts5Int.h:128-133 | yalnız kapı içinde okunur; tclsuite komutu aynı (debug) |
| vtabLockShadowTables DEBUG kolu | vtab.c:1242, btree.c:2684 (`sqlite3BtreeSharable` DEBUG'da hep 1) | zaten `cgen.rs` `sharable: debug_enabled() && ...` ile kapılı; `vtab.rs` `vtab_lock_shadow_tables` buna bakar |
| `sqlite3ProgressCheck` | util.c:218 | DEBUG'a bağlı DEĞİL (where.c:3160, 3698, select.c:2428 koşulsuz); kapı yok |
Başka DEBUG portu yok (dal farkında `debug_enabled`/`SQLITE_DEBUG` taraması).

Kanıt (üretim `sqlite3_ext` ve port CLI/Connection, `tests/zz_y58.rs` silindi): ilerleme sayıları 1 tıkta. 2 satırlı fts5 tablosunda INSERT 109/109, integrity-check C 169 / port 170, ikinci INSERT 109/109, MATCH SELECT 130/130. Satır başına integrity-check C 38, port 39 (taban 55 ikisinde de): üretimde de fark var, +1/satır (columnsize=0 ve detail=none'da da): tarama sonucunun `query_sql` ile belleğe alınması (storage_scan) şüphesi; ilerlemiyle doğrulanmadı. Debug (tclsuite vs testfixture, pc.test): ilk INSERT 129/78, INSERT#5 214/214, COMMIT 87/87, MATCH 87/84, rowid sel 35/34, UPDATE 210/210, DELETE 173/173, integrity-check 3385/3173, optimize 341/341, rebuild 379/379: 2. turla aynı.
Ek bulgu (ic.test, debug, ic-c.txt/ic-r.txt): integrity-check içindeki her yinelemeli idx taraması (`SELECT segid, term ... WHERE segid=N`) port'ta C'den 1 tık fazla; `SELECT pgno ... LIMIT 1` (fts5TestTerm) deyim başı tıkları C 22,22,23 / port 19,19,23. Şema yükleme (`SELECT k,v FROM t1_config` C'de ilk deyimin hazırlığında, 44 tık ve "--" önekli değil) port'ta iç içe.

rtree (rtree.rs, geopoly.rs: tek commit): `Rtree.node_blob` (pNodeBlob) ve `nodeAcquire` yeniden aç/aç mantığı (rtree.c:756-797), `nodeBlobReset` noktaları: nodeAcquire hata kolu (834), rtreeRelease (Drop), rtreeDestroy (1120), rtreeClose `nCursor==0 && !inWrTrans` (1198; imleç Drop'unda, ctx yok: tutamak düşer, makinesi bir sonraki blob çağrısında durdurulur), rtreeEndTransaction (xSync/xCommit/xRollback, 3398), rtreeRename (3378), rtreeSavepoint (3404). rtreeSqlInit: 8 kalıcı deyim `stmts[8]` (C metni, `'%q'.'%q_node'` tırnaklı; aux varsa UPSERT `%w`), `SQLITE_PREPARE_PERSISTENT|NO_VTAB`, `zReadAuxSql` (bayrak 0). Yardımcı çağrıları `stmt_exec`/`stmt_read_int` (tek adım)/`read_aux_row` ile değişti; `rtreeNewRowid` `sqlite3_last_insert_rowid`.
Silinenler (vtab_api.rs): shadow_get_rowid, shadow_put_rowid, shadow_delete_rowid, shadow_rowid_blob_eq, shadow_max_rowid, shadow_blob_read, shadow_int_read, shadow_insert_row, shadow_replace_blob, shadow_replace_int, shadow_delete_counted, `ShadowHint`, `ShadowBlobRead`. `shadow_wr_seek` ve `observe_shadow_*` 1. turda silinmişti; çekirdekte (core) gerçeklemeleri zaten kalmamıştı.

## 7. Koşular ve doğrulama (3. tur)
- Tcl `ref-m3-a` (fts5/progress/interrupt/auth/trace/vtab/incrblob/alter ilişkili 193 dosya, fts5aj ve fts3rnd hariç, bin3a = d1c108c1 öncesi çalışma ağacı): koord-r41 ile durum/geçen eşit; yalnız alt test sayıları: fts5fault* (bellek-sayi, hepsi pass) ve fts5interrupt 379 -> 438 (C 438).
- Tcl `ref-m3-b` (27 rtree dosyası, rtree/geopoly commit'i): koord-r41 ile birebir aynı (durum ve sayılar).
- CLI betikleri `ref-m3-sql`: koord-r41-sql ile aynı; misc001.sql 40 -> 41 test yalnız betik trunk yenilemesiyle değiştiği için (aynı 2 başarısız).
- `cargo test --workspace --no-fail-fast` (`ref-m/cargo-m3a.log`): 62 başarısız = koord-r41 listesinin 61'i + `tek_c_yolu_tests::secure_delete_zeroes_the_gap_of_a_rebuilt_page_as_c_does`; bu test dalın tabanında (55faed8b, git stash ile) da düşüyor: btree-esit/tek-c-yolu birleşmesinden, bu turla ilgisiz. Çalıştırılmadı: fts5aj, fts3rnd (yavaş dosyalar, F7.5 süresi ölçülmedi); tam 503 dosyalık geniş liste.

## 8. Kapsam bulguları
- Y-53b (`fts5SavepointMethod` pzErrmsg erken dönüşü, fts5_main.c:3223): çekirdek `vtab_savepoint_all` modülün kendi geri çağrısı içindeyken (tablo ödünç alınmış) xSavepoint'i atlıyor (vtab.rs, `Err(Locked) => continue`); C'de pzErrmsg o geri çağrılarda kurulu olduğu için aynı sonuç (hiçbir şey yapmaz). Fark yalnız pzErrmsg kurulu olmayan geri çağrılarda (xBegin, xCommit...) olabilir; port'ta bayrak eklenmedi.
- fts5 `prefix-index` komutu (fts5_main.c:1832, yalnız DEBUG) ve `bPrefixIndex` port'ta yok; TEST_NOIDX yolu onsuz çalışır.
- Üretimde integrity-check satır başına +1 tık (C 38/satır, port 39), debug'da `SELECT segid,term..` taramalarında +1; `storage_scan` ve idx taramaları `query_sql` ile belleğe alınıyor (vdbe_host.rs `run_module_program`, ilerleme `add_ops` toplu). Akış (adım adım) çevirisi için ModuleBlob benzeri duraklatılmış deyim tutamağı gerekir; yapılmadı.
- fts3 `pSegments`: `read_block` her çağrıda aç/oku/kapa; C yeniden kullanır ve ilk `nPopulate` parçası (FTS3_NODE_CHUNK) ile okur (fts3_write.c:1231-1268, 1401): yapılmadı, SegmentsClose noktaları (~20) port'ta karşılıksız.
- Düşen ModuleBlob'un Vdbe'si bir sonraki blob açılışında durdurulur (rtree imleç Drop'u da bu yolu kullanır); yapılmadı.
- Şema yükleme tıkları ve `SELECT k,v FROM t1_config` iç içe çalışması (ilk deyimde) 2. turdan açık.

## 9. Kalan (öncelik)
1. fts5 storage_scan akışı + üretim tık eşitliği. 2. fts3 pSegments. 3. Blob Vdbe'sinin düşürülürken durdurulması. 4. fts5 şema yükleme tıkları.
