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
