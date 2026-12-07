# Y-13: aynı bağlantıda iç içe kullanım ve iş parçacığı girişi: kapalı envanter ve adım planı

Durum: tasarım + envanter (9. tur, `btree-esit`). Karar: A+B (kullanıcı, 2026-12-07, `docs/DURUM.md` → "Verilen kararlar"). Bu belge
önceki tasarım notunun yerine geçer; seçenekler (A, B, C, D) ve gerekçeleri §7'de korunmuştur.

Bu turda iki boşluk çıktı ve kapsam değişti:

1. **Kancalar kapsam içi.** Önceki not "belge yasak diyor" diye commit/update/progress/authorizer/collation/busy kancalarını kapsam
   dışı bıraktı. Oysa C'nin kendi testleri bunları kullanıyor (hook-3.5/3.7/3.8/3.10 commit kancasında `SELECT`, progress-1.5/1.6/1.7
   progress kancasında `SELECT`, bind2-1.2 preupdate kancasında prepare/step). Belgenin "yasak" demesi C'de bir sonuç doğurmuyor:
   C yalnız kendi durum denetimleriyle (§2) reddeder ya da izin verir. Karar: **C'nin bütün geri çağrıları kapsam içi**; yalnız C'nin
   kendisinde tanımsız olanlar (§6) dışarıda.
2. **İş parçacığı girişi C'de engellemedir, BUSY değil.** C'nin varsayılan derlemesi (THREADSAFE=1) ve `SQLITE_OPEN_FULLMUTEX`
   bağlantısında ikinci iş parçacığı `db->mutex` üzerinde **bekler** ve işi tamamlar (C deneyi, §5). Port'un bugünkü "database
   connection is busy" (`ConnectionShared::enter`, `lib.rs` ~1656) C'de var olmayan bir sonuçtur ve bir kusurdur.

## 0. Yöntem ve sayılar (yeniden üretilebilir)

C kaynağı: `/home/hakan/github/sqliters/sqlite` (referans bb144c77). Port: bu çalışma ağacı (38aaae9b'den sonra b7544e6e).

| Komut (kaynak dizini `sqlite/`) | Sonuç |
|---|---|
| `grep -nE 'xAuth\(' src/auth.c` (çağrı yerleri: auth.c:115, 228) | 2 |
| `grep -nE 'xSFunc\)?\(|xInverse\)?\(|xFinalize\(|xValue\(' src/vdbe.c src/vdbemem.c` | vdbe.c:8247,8250,9204; vdbemem.c:524,553,1798 = 6 |
| `grep -nE 'xCmp\(' src/vdbeaux.c` | vdbeaux.c:4509, 4524 = 2 |
| `grep -n 'xProgress(' src/*.c` (çağrı) | vdbe.c:1163, 9686; btree.c:10690 = 3 |
| `grep -n 'xBusyHandler(' src/*.c` | main.c:1810 (sqlite3InvokeBusyHandler), pager.c:4042 = 2; çağıranlar: btree.c:2541, pager.c:4042 |
| hook çağrıları (`xCommitCallback(`, `xRollbackCallback(`, `xUpdateCallback(`, `xPreUpdateCallback(`, `xWalCallback(`, `xAutovacPages(`, `xCollNeeded(`, `xCollNeeded16(`, `trace.xV2(`, `xProfile(`, `xUnlockNotify(`) | vdbeaux.c:3027, main.c:1561, vdbe.c:6042/6211, vdbeaux.c:5862, vdbeapi.c:828, btree.c:4273, callback.c:28/38, vdbe.c:1845/9405/9408, main.c:1302, vdbeapi.c:78/82, notify.c:253/294/318 = 22 |
| `grep -nE '(pModule\|->pModule)->x[A-Z]\w*\(' src/*.c` (+ `vtab.c` yapıcı/sonlandırıcı) | 23 çağrı yeri (vtab.c:217,720,795,813,963,1022,1036,1045,1088,1094,1211; vdbe.c:6391,8703,8717,8756,8853,8856,8913,8957,8960,8996,9068; vdbeaux.c:2830; where.c:1775; build.c:2648,2679) |
| `sqlite3Os*`/`pMethods->x*` sarmalayıcıları `src/os.c` | 34 `sqlite3Os*` işlevi + 15 `xOpen/xDelete/…` VFS çağrısı; çağıran `sqlite3Os*` sayısı: pager.c 131, wal.c 56, btree.c 4, vdbeaux.c 12, main.c 6 |
| `grep -c 'sqlite3_log(' src/*.c` | 69 çağrı yeri; tek çıkış printf.c:1627 `sqlite3GlobalConfig.xLog` |
| `grep -n 'xConflict(\|xFilter(' ext/session/sqlite3session.c` | 5002, 5011, 5788, 5879 |
| Test taraması (`python` ile `sqlite/test/**/*.test` + `sqlite/ext/**/*.test`, 1588 dosya) | `db function` 124 dosya; `db collate` 31; authorizer 9; progress 8; busy 17; commit_hook 2; rollback_hook 3; update_hook 3; preupdate 5; wal_hook 5; trace 18; profile 4; unlock_notify 4; testvfs/vfs script 51; Tcl sanal tablo 58; collation_needed 4; incrblob 30 |

C deneyleri (betikler: `/tmp/claude-1000/-home-hakan-github-sqliters/4a3a993e-c5d0-42cb-acb5-fe607eed28c6/scratchpad/ref-r/bat1.tcl`, `bat2.tcl`, `thr/t.c`):
C `testfixture` ile 12 geri çağrı türü × 20 işlem = 192 durum; Rust `testfixture` (bu ağaç) ile aynısı. Sonuçlar `docs/tasarim/y13-testler.tsv`
içinde `matrix:` satırlarıdır (192 satır; C ile eşit 64, **fark 128**).

## 1. C'nin geri çağrıları: kapalı envanter

Ortak kural (kanıt: `sqlite3_step` vdbeapi.c:1000 `sqlite3_mutex_enter(db->mutex)`; `sqlite3_exec` legacy.c:46; `sqlite3_prepare`
`sqlite3LockAndPrepare`; `sqlite3_close` main.c:1288...; bu giriş noktalarının hepsi `db->mutex`'i tutar): **bütün geri çağrılar
`db->mutex` tutulurken çalışır** ve muteks özyinelemelidir (`SQLITE_MUTEX_RECURSIVE`, main.c:3463), yani geri çağrı aynı iş parçacığından
aynı bağlantıya serbestçe girer. Girişi yalnızca C'nin kendi durum denetimleri (§2) sınırlar. "Durum" sütunu geri çağrı anında
pager/btree/VDBE'nin neresinde olunduğunu verir.

| # | Geri çağrı | C çağrı yeri | Durum (geri çağrı anında) | Deneyle ölçüldü (§3) |
|---|---|---|---|---|
| 1 | Skaler/özel `xFunc` | vdbe.c:9204 (OP_Function), vdbemem.c:1798 (varsayılan değer) | işlem kodları arasında; çağıran VM'nin imleçleri açık, tablo okuma kilidi tutuluyor | evet |
| 2 | Aggregate `xStep`/`xInverse`, `xFinalize`, `xValue` | vdbe.c:8247/8250 (OP_AggStep), vdbemem.c:524 (Finalize), 553 (Value) | aynı; `xFinalize` OP_AggFinal/OP_Halt içinde olabilir | kod okuma (aynı yol) |
| 3 | `xCmp` (collation) | vdbeaux.c:4509, 4524 (`sqlite3MemCompare`, `vdbeCompareMemString`) | btree dizin araması/sıralayıcı/OP_Compare **içinde**; btree imleci arama ortasında | evet |
| 4 | `xCollNeeded`/`xCollNeeded16` | callback.c:28, 38 (`sqlite3CheckCollSeq`/`sqlite3GetCollSeq`) | **hazırlama (prepare) sırasında**; `db->pParse` dolu | evet |
| 5 | `xAuth` | auth.c:115, 228 | hazırlama sırasında (ayrıştırıcı etkin, `db->pParse` dolu) | evet |
| 6 | `xProgress` | vdbe.c:1163 (ana döngüde `nVmStep>=nProgressLimit`), 9686 (`check_for_interrupt`); btree.c:10690 (integrity_check) | işlem kodları arasında; btree.c:10690'da integrity_check ortasında | evet |
| 7 | `xBusyHandler` | main.c:1810 ← btree.c:2541 (`btreeInvokeBusyHandler`), pager.c:4042 | kilit alınırken: pager `PAGER_OPEN/NONE`'dan kilit istiyor, yarım durumda | evet |
| 8 | commit kancası | vdbeaux.c:3027 (`vdbeCommit`, `sqlite3VdbeHalt` içinden, vtab `xSync` ve `sqlite3PagerExclusiveLock` sonrası, aşama 1'den önce) | işlem açık, committing VM hâlâ aktif (`nVdbeActive>=1`) | evet |
| 9 | rollback kancası | main.c:1561 (`sqlite3RollbackAll` sonu) | btree'ler geri alındı | evet |
| 10 | update kancası | vdbe.c:6042 (OP_Insert), 6211 (OP_Delete) | `sqlite3BtreeInsert/Delete` döndükten hemen sonra | evet |
| 11 | preupdate kancası | vdbeaux.c:5862 (`sqlite3VdbePreUpdateHook`), 5861-5863 arası `db->pPreUpdate` dolu | btree yazımından **önce** | evet |
| 12 | WAL kancası | vdbeapi.c:828 (`doWalCallbacks`, çağrı vdbeapi.c:957 `sqlite3Step`) | deyim bitti ve işlendi; VM sıfırlanmadan önce | evet |
| 13 | trace/profile | vdbe.c:1845 (ROW), 9405/9408 (STMT), vdbeapi.c:78/82 (PROFILE), main.c:1302 (CLOSE) | işlem kodları arasında / deyim bitişinde | evet (STMT/ROW/PROFILE) |
| 14 | unlock_notify | notify.c:253, 294, 318 | başka bağlantının kilidi bırakması sırasında `sqlite3ConnectionUnlocked`; **bildirilen** bağlantının mutex'i tutuluyor | hayır (paylaşımlı önbellek gerekir; port'ta yok) |
| 15 | autovacuum sayfa kancası | btree.c:4273 (`autoVacuumCommit`) | işlem sonlandırma (CommitPhaseOne) içinde, pager yarım | hayır (kod okuma; test: `autovacuum_pages`, tclsqlite `db`'de komut yok) |
| 16 | `sqlite3_exec` geri çağrısı | legacy.c:98 | exec'in deyimi `SQLITE_ROW`'da, adım ortasında; mutex legacy.c:46-139 tutuluyor | evet |
| 17 | sanal tablo yöntemleri | `xCreate/xConnect` vtab.c:720/795 (vtabCallConstructor 559); `xBestIndex` where.c:1775 (**hazırlama sırasında**); `xOpen/xClose/xFilter/xEof/xColumn/xNext/xRowid/xUpdate/xRename/xIntegrity` vdbe.c:8703-9068; `xBegin/xSync/xCommit/xRollback/xSavepoint/xRelease/xRollbackTo` vtab.c:813,1022,1036,1045,1088,1094; `xDisconnect/xDestroy` vtab.c:217,963; `xFindFunction` vtab.c:1211; `xShadowName` build.c:2648 | modülün yöntemleri VM işlem kodları içinde (xFilter OP_VFilter), hazırlamada (xBestIndex, xCreate/xConnect), işlem sonu aşamalarında (xSync/xCommit) | kısmi (Tcl `register_tcl_module` testleri, §4) |
| 18 | VFS ve `sqlite3_io_methods` | `src/os.c` 34 sarmalayıcı; çağıranlar pager.c (131 yer), wal.c (56), vdbeaux.c (12), btree.c (4), main.c (6) | **pager G/Ç ortasında** (ör. xWrite `pagerWalFrames`/`writeJournalHdr`/`pager_write_pagelist`; xShmMap `walIndexPage`; xLock `pagerLockDb`) | evet (walvfs) |
| 19 | `xDestroy` (işlev, modül, collation) | main.c:1233 (close), 2131/2143 (yeniden kayıtta), vtab.c:169 (modül) | close içinde `db->mutex` altında; yeniden kayıtta `nVdbeActive==0` zorunlu (main.c:2058, 2944) | kod okuma |
| 20 | aux-data ve bind/değer yıkıcıları | vdbeaux.c:3781 (`sqlite3VdbeDeleteAuxData`), vdbe.c:9212, vdbeaux.c:2426/2868/2900; vdbeapi.c:457 (`xDel`) | Halt/Reset/OP_Function içinde; çoğu zaman VM sonlanırken | kod okuma |
| 21 | uzantı başlatıcısı (`xInit`, `sqlite3_auto_extension`) | main.c:3697 (`sqlite3AutoLoadExtensions`, loadext.c:922) | `sqlite3_open_v2` içinde, `db->mutex` altında, bağlantı tam kuruldu | kod okuma |
| 22 | `sqlite3_log` | printf.c:1627 (`sqlite3GlobalConfig.xLog`), 69 çağrı yeri | herhangi bir noktadan; bağlantı **parametre olarak verilmez** | n/a |
| 23 | FTS3/4 tokenizer ve yardımcı işlevler | `xCreate` ext/fts3/fts3_tokenizer.c:212/312; `xOpen/xNext` fts3 yöntemleri içinden | modül yöntemi (#17) içinde | #17 gibi |
| 24 | FTS5 tokenizer/yardımcı işlev (`xTokenize`, `xRowCount`, `xInst` …) | fts5_main.c:3418/3435, fts5_expr.c:3066 | modül `xColumn`/`xUpdate` içinde; yardımcı işlev OP_Function içinden `fts5ApiCallback` | #1 + #17 |
| 25 | R-Tree geometri (`xGeom`, `xQueryFunc`) | ext/rtree/rtree.c:350-411, `rtreeCallbackConstraint` | modülün `xFilter`/`xNext` yürüyüşü içinde | #17 gibi |
| 26 | Oturum (session) geri çağrıları | sqlite3session.c:5002/5011 (xConflict), 5788 (xFilter), 5879; ayrıca kütüphanenin kendi `sqlite3_prepare_v2/exec` çağrıları: 1123, 1544, 2152, 2215, 2282, 3154, 3244, 4553, 5231-5247, 5619-5674, 5746-5896 | preupdate kancası ve changeset_apply içinden; apply sırasında uygulamanın kendi deyimleri aktif | hayır (eklenti port'ta yok; 44 dosya) |

Toplam: 26 geri çağrı ailesi; 192 Tcl-ulaşılabilir durum çalıştırıldı (#1,3-13,16); kalanı kod okumayla işaretli.

## 2. C'nin karar veren denetimleri (iç içe girişte neyin yasak olduğunu bunlar belirler)

| Denetim | Kaynak | Etki |
|---|---|---|
| `nVdbeActive/nVdbeRead/nVdbeWrite` sayaçları: `sqlite3Step` artırır, `sqlite3VdbeHalt` azaltır | vdbeapi.c:892-894; vdbeaux.c:3563-3565 | tüm aşağıdakilerin girdisi; **VM bazlıdır**, iç içe VM'ler ayrı sayılır |
| `BEGIN`: `nVdbeWrite>0` | vdbe.c:4035 | "cannot open savepoint - SQL statements in progress" (SQLITE_BUSY) |
| `RELEASE`: `nVdbeWrite>0` | vdbe.c:4093 | "cannot release savepoint - SQL statements in progress" |
| COMMIT: `nVdbeWrite>0` | vdbe.c:4218 | "cannot commit transaction - SQL statements in progress" (BUSY) |
| ROLLBACK/AutoCommit "no transaction" | vdbe.c OP_AutoCommit | "cannot commit/rollback - no transaction is active" |
| `OP_Transaction`: `p->inTrans>TRANS_NONE && nVdbeRead>1` | btree.c:4381; vdbe.c:4326 (`autoCommit==0 \|\| nVdbeRead>1`) | işlem açma/yükseltme sınırı |
| OP_Destroy: `nVdbeRead > nVDestroy+1` | vdbe.c:7199 | SQLITE_LOCKED "database table is locked" |
| OP_DbLock: `nVdbeRead>1` | vdbe.c:7230 | SQLITE_LOCKED |
| OP_JournalMode: `!autoCommit \|\| nVdbeRead>1` | vdbe.c:8423 | journal_mode değişimi reddi |
| şema değişimi sırasında `db->pParse` | vdbe.c:4437 (OP_SetCookie), 7193 (OP_Destroy), 7428, 7511, 7527, 7543, 7559, 8664 → 9735 | "cannot change the schema while another statement is being prepared" (hazırlama sırasındaki geri çağrılarda: authorizer, collation_needed, xBestIndex, xConnect) |
| vacuum: `nVdbeActive>1` | vacuum.c:177 | "cannot VACUUM - SQL statements in progress" |
| vacuum: `!autoCommit` | vacuum.c:172 | "cannot VACUUM from within a transaction" |
| `sqlite3_close`: `db->pVdbe` ya da yedek | main.c:1274-1330 | BUSY "unable to close due to unfinalized statements or unfinished backups"; `sqlite3_close_v2` zombi (main.c:1388-1408) |
| işlev/collation yeniden kaydı: `nVdbeActive` | main.c:2058; 2944 | BUSY "unable to delete/modify user-function / collation sequence due to active statements" |
| `sqlite3_trace` iç içe: `nVdbeExec>1` | vdbe.c:9403; vdbetrace.c:90 | iç içe çalışmada özet metin farkı |
| `sqlite3_interrupt` bayrağı `nVdbeActive==0` iken sıfırlanır | tokenize.c:616 | iç içe prepare kesmeyi silmez |
| preupdate yeniden girişi | vdbeaux.c:5828 `assert(db->pPreUpdate==0)` | C testfixture (assert açık) DML'de **SIGABRT** verir: C-tanımsız (§6) |
| `sqlite3_step` yeniden girişi (aynı deyim) | vdbeapi.c `vdbeSafetyNotNull`, `p->eVdbeState` | aynı VM'nin iç içe adımı MISUSE ("bad parameter or other API misuse") |

## 3. C deneyi: geri çağrı × işlem (özet matris)

Her hücre: geri çağrının içinde `db eval`/ilgili komut aynı bağlantıda çalıştırılıyor; C'nin sonucu ve port'un sonucu.
Ayrıntı (192 satır, tam metin): `docs/tasarim/y13-testler.tsv`, `matrix:*`.

C sonuçları (özet, tüm geri çağrı türlerinde aynı kural):

| İşlem (geri çağrı içinde) | C |
|---|---|
| (a) `SELECT` başka tablo / aynı tablo | **çalışır** (hepsinde, `busy` hariç: başka bağlantı kilitliyse "database is locked") |
| (b) `INSERT`/`UPDATE` | **çalışır** (preupdate'te `INSERT` C-tanımsız: assert) |
| (c) `CREATE TABLE` | hazırlama sırasındaki geri çağrılarda (authorizer, collation_needed): "cannot change the schema while another statement is being prepared"; diğerlerinde çalışır |
| (c) `DROP TABLE t2` | okuma açıkken (`function`, `progress`, `commit`, `rollback`, `update`, `execcb`): "database table is locked"; hazırlamada: schema hatası; `wal`/`trace`/`profile`: çalışır (VM bitmiş) |
| (d) `BEGIN` | işlem zaten açıksa "cannot start a transaction within a transaction"; `busy`/`function`: çalışır |
| (d) `COMMIT`/`ROLLBACK` | işlem yoksa "cannot commit/rollback - no transaction is active" |
| (d) `SAVEPOINT` | `commit`/`update` kancasında "cannot open savepoint - SQL statements in progress" (yazan VM var); diğerlerinde çalışır |
| (e) `sqlite3_close` | **SQLITE_BUSY** (çalışan VM var); `sqlite3_close_v2` SQLITE_OK ve bağlantı zombi: dış deyim sonunda "bad parameter or other API misuse" |
| (f) yalnız `sqlite3_prepare` + finalize | **SQLITE_OK** her yerde |
| `VACUUM` | "cannot VACUUM - SQL statements in progress" |
| `sqlite3_interrupt` | çalışır |
| `PRAGMA user_version=…`, `ATTACH`, `db function zz`, `db collate zz` (yeni ad) | çalışır |

Port (Rust `testfixture`, 192 durumun 128'i farklı):

| Geri çağrı | Port bugün | Sonuç |
|---|---|---|
| işlev (`db function`) | `ScopedScalarDb`: `eval`/`exec` çalışır; `sqlite3_prepare` MISUSE | 12/13 eşit; **f-prepare farklı** |
| `exec` geri çağrısı, WAL kancası | çalışır | 13/13 eşit |
| collation_needed | çalışır ama C'nin hazırlama denetimi yok | 14/18 eşit; **c-create, c2-drop, g4-vacuum, e3** farklı (`db->pParse` modellenmemiş) |
| collation (`xCmp`), authorizer, progress, commit, rollback, update, trace, profile, busy, preupdate | **hepsi** "reentrant call into active Connection on the same thread" (MISUSE) | 12'şer durumdan 11-12'si farklı; yalnız `sqlite3_close` ve `sqlite3_interrupt` eşit |

Sonuç: Port'ta yeniden giriş yalnızca **işlev / sanal tablo / exec** yolunda çalışıyor; **10 kanca türünün hiçbirinde yok**.
Önceki not bunu "kapsam dışı" saymıştı; yanlıştı.

## 4. Test paketinde kullanım (bir satır = bir test durumu)

Tam liste: `docs/tasarim/y13-testler.tsv` (`kind=test` 53 satır, `kind=matrix` 192 satır). Özet (koord-m7 ağacında C ile fark):

| Dosya | Alt testler | C mekanizması | Adım |
|---|---|---|---|
| walvfs.test | 3.2, 3.2.2, 4.0 | tvfs `xWrite` içinde `catchsql` (pager G/Ç ortası) | S4 |
| misc8.test | 1.0-1.11 (10 alt test), 2.1 | `eval` işlevi iç içe `sqlite3_exec` | S3 |
| eval.test | 1.2-5.2 (8) | `test_eval()` (test_func.c:290) iç içe prepare/step; DELETE okuma imlecinin altından satırı siler | S3 |
| tkt3718.test | 2.3, 3.1, 4.1, 4.2 | iç içe deyim hatası dış deyimin deyim-işlemini geri almaz (VM başına `iStatement`, vdbeaux.c:3460-3530) | S3 |
| e_blobclose.test | 2.3.2, 2.3.3, 2.3.5 | işlev içinde `sqlite3_blob_close` + `PRAGMA lock_status` | S3 |
| vtab1.test | 23.3.1 | işlevden `DROP TABLE`: OP_Destroy SQLITE_LOCKED (vdbe.c:7199) | S3 |
| fts5aa.test | 16.2 × 6 | `funk()` içinde `UPDATE n1_config` + `db incrblob` yazma | S3 |
| bestindex6/B/E/H.test | 6-1.0, B-1.4, E-3.1.x, E-3.2.3, H-1.x.2 (9+), H-2.x.2, H-3.x.1 | xBestIndex Tcl betiği içinde SQL; DDL için `db->pParse` | S3 |
| returningfault.test | 2-oom-* (4) | xConnect betiği içinde `SELECT * FROM sqlite_schema` | S3 |
| hook.test | 3.5, 3.7, 3.8, 3.10 | commit kancasında `SELECT` | S3 |
| hook.test | 5.2.1 | rollback kancası sayısı; **yeniden giriş olduğu kanıtlanmadı** | (ayrı) |
| progress.test | 1.5, 1.6, 1.7 | progress kancasında `SELECT`; iptal sonrası bağlantı sağlam | S3 |
| bind2.test | 1.2 | preupdate kancasında `sqlite3_prepare` + `bind_value_from_preupdate` + step | S3 |
| ext/session/*.test | 44 dosya | preupdate kancasında `PRAGMA table_xinfo` (session.c:1123) + apply'da `SAVEPOINT`/`prepare`/`xConflict` | S6 |
| misuse.test | 65-75 | `x_sqlite_exec()` SQL işlevi aynı db'de `sqlite3_exec` | S3 (şu an geçiyor) |

C'de çalışan, port'ta bugün **geçen** yeniden giriş testleri (regresyon koruması, listeden çıkarılamaz): hook-4.x, tkt3718-1.x, misc8-2.x'in
geçen kısmı, walroshm (`db eval` başka bağlantıdan), e_walckpt (`db5`), thread*/walthread (iş parçacığı, port'ta "empty").

Ek bulgu (iş parçacığı testleri): thread001-005, thread1-3, walthread, shared*.test C'de geçiyor; Rust'ta **0 alt test** ("empty": Tcl iş
parçacığı eklentisi ve paylaşımlı önbellek yok), yani iş parçacığı davranışı Tcl düzeyinde hiç sınanmıyor; yalnız cargo testleri var (§5).

## 5. İş parçacığı girişi

### C'nin davranışı (C deneyi: `thr/t.c`, `-DSQLITE_THREADSAFE=1`, amalgamation bb144c77)

Senaryo: A iş parçacığı 0,8 sn uyuyan bir işlev çalıştırıyor; 0,2 sn sonra B aynı bağlantıda `sqlite3_exec`.

| Mod | B `exec` | B bekleme | B `close` |
|---|---|---|---|
| `SQLITE_OPEN_FULLMUTEX` (ve varsayılan THREADSAFE=1) | rc=0 | **0,60 sn (bekledi)** | rc=0 (A bitince) |
| `SQLITE_OPEN_NOMUTEX` | rc=0 | 0 (hemen, A ile **eşzamanlı**) | rc=5 BUSY (A etkin) |

C kuralı (kaynak): main.c:3416-3423 `isThreadsafe` = (bCoreMutex && !NOMUTEX && (FULLMUTEX \|\| bFullMutex)); main.c:3458-3463
`db->mutex = sqlite3MutexAlloc(SQLITE_MUTEX_RECURSIVE)` yalnız `isThreadsafe` iken, aksi halde `db->mutex==0` ve
`sqlite3_mutex_enter(0)` işlemsizdir. `sqlite3_config(SQLITE_CONFIG_SINGLETHREAD)` (main.c:473: bCoreMutex=0, bFullMutex=0),
`MULTITHREAD` (482: 1/0), `SERIALIZED` (491: 1/1). Bu referans derlemesi `THREADSAFE=1`, `MUTEX_PTHREADS`
(`PRAGMA compile_options`). `SQLITE_THREAD_MISUSE_WARNINGS` tanımsız (mutex.c:30-223 derlenmez).

| C modu | İkinci iş parçacığı | Port için C-özdeş hedef |
|---|---|---|
| SERIALIZED (varsayılan, FULLMUTEX) | **bekler**, işi tamamlar | `enter` kilidi bırakılana kadar bekler; BUSY yok |
| MULTITHREAD/NOMUTEX | tanımsız (aynı bağlantıda eşzamanlı kullanım yasak; C hiçbir şey denetlemez) | seri çalıştırmak (bekleme) geçerli; C'nin tanımsız sonucu tanımlı olur |
| SINGLETHREAD | tanımsız | aynı |

### Port'un bugünkü durumu

| Yer | Davranış | C'ye göre |
|---|---|---|
| `lib.rs` `enter` (1656) | başka iş parçacığı içerideyse `ErrorCode::Busy` "database connection is busy" (1649/1669) | **kusur**: C bekler |
| `lib.rs` `enter` ayn. iş parçacığı | MISUSE "reentrant call…" (1659) | C'de özyinelemeli muteks: izin verilir |
| `enter_dual` (1728) | iki bağlantı: dış çağrı bekler (`acquire_gate_blocking` 1623), iç çağrıda BUSY (1649), yeniden girişte MISUSE | `backup.c:164-165,334-337,606-609` ile uyumlu: backup'ta bekleme zaten var |
| `acquire_gate_blocking` | `GATE_WAIT_CV` ile engelleme (yalnız `enter_dual`) | `enter` de bunu kullanmalı |
| `vtab_sql.rs:73`, `harness.rs:9979` | MISUSE metni | Y-13 kapsamı |
| `vdbe_host.rs:1048` | `is_conn_active_on_current_thread` ile "etkin değilse kilit al" | S2'de kaldırılacak |
| `ConnectionShared` ertelenmiş bırakma yolu (`has_pending_drops`) | başka iş parçacığında `Statement`/`Blob` düşerse kuyruğa atar, kilit beklemez | C'de `sqlite3_finalize` bekler; kuyruk C'de yok (davranış farkı: kaynakların serbest kalma zamanı) |

Sınayan testler: `tests/phase1_core_ownership_and_lifecycle.rs` satır 854-881 (`test_group3_entry_gate_reentrancy_...`: "başka iş parçacığı
BUSY alır" iddiası: **C'ye aykırı, S1'de C davranışına çevrilecek**); `crates/sqliters-core/src/backup_locking_tests.rs` (7 test, `enter_dual`).
Tcl: thread001-005, thread1-3, walthread: Rust'ta "empty".

**C-özdeş hedef:** (1) `enter`: bağlantı başka bir iş parçacığı içindeyse bekle (BUSY yok); (2) aynı iş parçacığı: özyinelemeli giriş
(sahip iş parçacığı + derinlik sayacı); (3) kilit sırası: C'de iki bağlantı birbirini beklerse (A'nın geri çağrısı B'ye, B'ninki A'ya girer)
**C de kilitlenir** (ABBA; tanımsız değil, belgelenmiş sonuç: kilitlenme). Port da kilitlenebilir; `enter_dual`'ın `conn_id` sıralaması
bunu yalnız backup için önler ve C'den iyidir (sapma değil, yalnız kilitlenmeyi azaltır).

## 6. Gerçekten tanımsız durumlar (kapsam dışı; kanıtlı)

Ölçüt: C'nin kendisinde sonuç tanımsız VE hiçbir test/belgelenmiş C davranışı sonucu sabitlemiyor.

| # | Durum | Kanıt | Port'ta karşılığı |
|---|---|---|---|
| U1 | preupdate kancasında DML (iç içe `sqlite3VdbePreUpdateHook`) | vdbeaux.c:5828 `assert(db->pPreUpdate==0)`; C `testfixture` DML'de SIGABRT (bat2: b-insert, b2-update-same, preupdate) | tanımlı hata (MISUSE) |
| U2 | `SQLITE_OPEN_NOMUTEX`/MULTITHREAD/SINGLETHREAD bağlantısında eşzamanlı iki iş parçacığı | C hiçbir şey denetlemez (§5; sqlite.org belgesi "must not"); C deneyi B'nin eşzamanlı çalıştığını gösterdi, sonuç yarışa bağlı | seri çalıştır (bekle) |
| U3 | VFS geri çağrısından, **geri çağırdığı pager'ın** durumunu değiştiren deyim (ör. xWrite içinde aynı db'ye `INSERT`/`COMMIT`) | C'de pager yarım durumdadır (`pager_write_pagelist` ortası); test yok, belge yok; yalnız bellek ayırıp pager'a dokunmayan `SELECT hex(randomblob())` (walvfs-3.2) sabitli | tanımlı hata; **yalnız VFS geri çağrılarında** (DURUM kararı) |
| U4 | busy işleyicisinin (`sqlite3_busy_handler`) aynı bağlantıda SQL çalıştırması | sqlite.h.in:3089-3092 "should not take any actions which modify the database connection ... not reentrant ... undefined behavior"; test yok; pager kilit döngüsünden çağrılır | tanımlı hata (koordinatör kararı); **henüz yapılmadı** |
| U5 | aynı `sqlite3_stmt`'ı kendi geri çağrısından yeniden adımlamak/sıfırlamak/kesinleştirmek | C deneyi (`ref-u/u4b.tcl`: `SELECT f(a) FROM t1`, `f` içinde `sqlite3_step $S`): iç adım **SQLITE_ROW** döner, `sqlite3_errmsg`="another row available", `sqlite3_column_text`="1"; dış adımlar sonra normal ilerler (üç satır; 'final' SQLITE_OK). Yani C çalışan VM'i yeniden sürer; durumu `p->pc`/`p->rc` üzerinde belirsiz bırakır (sqlite3_step `p->eVdbeState==VDBE_RUN_STATE` için `db->nVdbeExec` güvencesi yok); u4c.tcl'de dış `while` döngüsü bu yüzden satır 1'i `n=2` ile, satır 2'yi `n=3` ile görür (iç adım bir satırı tüketmiş gibi); reset/finalize denenmedi | tanımlı: iç `sqlite3_step` SQLITE_MISUSE (deney: port u4b betiğinde iç adım `SQLITE_MISUSE`; dış adımlar ve finalize C'deki gibi) |
| U6 | xCmp'in, konumlandığı **aynı b-ağacına** yazması (aynı indekse/tabloya iç içe INSERT) | C deneyi (`ref-u/xc.tcl`, auto_vacuum=FULL, `CREATE INDEX i1 ON t1(a)`; `a` sütunu xCmp'i içinde `INSERT INTO t1` çalıştıran bir collation kullanır): 464 iç içe INSERT sorunsuz döner, ama `PRAGMA integrity_check` = `wrong # of entries in index i1`; t1 satır sayısı 56 (beklenen 50+6). C indeksi bozar. Oturum 28 deneyi (`scratchpad/xc2/u6.tcl`, 30 satırlık indeks, `a = 'x010'` araması sırasında xCmp'ten `INSERT INTO t1`): C hata ayıklama derlemesi `sqlite3.c:81611: insertCellFast: Assertion i>=0 && i<=pPage->nCell+pPage->nOverflow failed` ile SIGABRT | tanımlı hata, yalnız aranan b-ağacının köküne yazma için (`OP_OpenWrite`/`OP_Clear`/`OP_Destroy`: `VdbeHost::index_search_conflict`, `DatabaseSet::index_searches`); öteki tablolara yazma/okuma C gibi; BINARY/NOCASE/RTRIM hızlı yol aynı. **Yapıldı (oturum 28)** |
| U7 | xCmp'in **sıralayıcı işçi iş parçacığında** (`PRAGMA threads>0`; C varsayılanı `SQLITE_DEFAULT_WORKER_THREADS`=0) iç içe `sqlite3_prepare/exec` çalıştırması | vdbesort.c: ana iş parçacığı `db->mutex`'i (özyinelemeli) tutarak işçileri `vdbeSorterJoinThread` ile bekler. C deneyi (`scratchpad/u7/u7.c`, amalgamation, `-DSQLITE_THREADSAFE=1`, 60000 satır, `PRAGMA threads=4`, `sqlite3_config(SQLITE_CONFIG_PMASZ,10)`, `ORDER BY b COLLATE cc`; xCmp'te 5. çağrıda `sqlite3_exec(db,"SELECT 1")`): FULLMUTEX (serileştirilmiş) bağlantıda işçi iş parçacığındaki iç `sqlite3_exec` **kilitlenir** (`timeout 20` → rc=124; yalnız "worker entering nested exec" yazar); NOMUTEX bağlantıda kilitsiz yarışla "rc=0" döner (bağlantı yapıları korumasız; tanımsız). Ana iş parçacığındaki karşılaştırmalar (threads=4'te de) iç SQL'i çalıştırır (`nested_main=1`) | tanımlı hata: işçi iş parçacığındaki karşılaştırma iç içe SQL'de `SQLITE_MISUSE` ("reentrant call into active Connection on the same thread"; `find_worker_sort_collation` `ActiveConnStackGuard`). Ana iş parçacığı (işçi sıralama dahil, ana iş parçacığının payı) C gibi: `CollHost` sıralayıcı zincirinde taşınır. **Yapıldı (oturum 28)** |

U1-U3 dışında hiçbir geri çağrı/işlem birleşimi "tanımsız" sayılmaz: §3'teki matrisin her hücresi C'de belirli bir sonuç verdi
(çalışır ya da C'nin kendi hata metni).

## 7. Tasarım (A+B) ve düzeltilmiş kapsam

Seçenekler ve gerekçeler önceki nottan aynen geçerli:

- **A**: bağlamı pager→btree→VDBE zincirinde açık parametre olarak taşımak. **B**: `ConnectionInner`/`DatabaseSet`'i çağıranın tuttuğu parça
  ve geri çağrıya verilebilen parça olarak bölmek. **C** (`RefCell` ile içsel değişkenlik) ve **D** (ertelenmiş yürütme) reddedildi.
- Geri çağrının **kendi çağıranının pager'ına dokunması** yalnız VFS geri çağrılarında (U3) tanımlı hatadır. VDBE düzeyindeki geri
  çağrılarda (işlev, collation, authorizer, progress, kancalar, vtab) iç deyim C gibi aynı veritabanını, taranan tabloyu bile kullanır.
- **Yeni gereksinimler** (bu turda bulundu):
  1. `db->pParse` karşılığı: "hazırlama sürüyor" bayrağı; şema değiştiren işlem kodları bunu denetler (vdbe.c:7193 vb.). Bugünkü port'ta yok
     (collneeded@c-create farkı).
  2. VM başına deyim-işlemi (`iStatement`/`nStatement`) iç içe VM'lerde bağımsız (tkt3718).
  3. `nVdbeActive/Read/Write` sayaçlarının iç içe VM'leri sayması (vdbeapi.c:892-894). Port'ta eşdeğerleri `activity`/`stmt_tx`; iç içe
     girişte doğru artış/azalış kanıtlanacak.
  4. Kanca çağrıları tutarlı bir noktadan yapılmalı: commit kancası `vdbeCommit` içinde VM hâlâ aktif ve işlem açıkken (vdbeaux.c:3027);
     update kancası `BtreeInsert` sonrası (vdbe.c:6042); preupdate kancası yazımdan önce (vdbeaux.c:5862); WAL kancası VM sıfırlanmadan
     önce (vdbeapi.c:957).
  5. Özyinelemeli bağlantı kilidi (sahip iş parçacığı + derinlik) ve diğer iş parçacıkları için engelleyici bekleme (§5).
  6. `sqlite3_close` (BUSY) ve `sqlite3_close_v2` (zombi) geri çağrıdan çağrılabilir: dış deyim bitince kapatma gerçekleşir (main.c:1388-1408);
     port'ta zaten aynı sonuç (matris e-close eşit).

## 8. Adım planı (kapalı; her adımın test listesi)

| Adım | İş | Testler (C = port beklenen) |
|---|---|---|
| **S1** İş parçacığı girişi | `enter` bekler (özyinelemeli kilit: sahip+derinlik); BUSY "database connection is busy" kaldırılır; açma bayrakları `NOMUTEX/FULLMUTEX` ve `sqlite3_config` modları kaydedilir (U2: tüm modlar seri); `tests/phase1_core_ownership_and_lifecycle.rs` 854-881 C davranışına çevrilir | thr/t.c deneyinin Rust karşılığı (B bekler, rc=0); `backup_locking_tests`; cargo tam; thread*.test'ler Rust'ta çalışmıyor (eklenti yok): `empty` kalır |
| **S2** Bağlam bölünmesi (B) ve `Reenter` | `ExecContext` üç gruba bölünür (her zaman verilebilir / deyim sırasında verilebilir / çağıranda kalır); yalnız yeniden yapılandırma | davranış aynı: cargo tam, `bat1/bat2` farkı değişmez |
| **S3** VDBE düzeyi geri çağrılar | `ScopedScalarDb` kısıtları kalkar; collation/authorizer/progress/commit/rollback/update/preupdate/WAL/trace/profile/busy kancaları aynı bağlamı alır; `db->pParse` bayrağı; `iStatement` VM başına; `sqlite3_prepare` işlev içinde | matrix:128 fark → 0 (U1 hariç); misc8, eval, tkt3718, e_blobclose, vtab1-23.3.1, fts5aa-16.2, bestindex6/B/E/H, returningfault-2, hook-3.5/3.7/3.8/3.10, progress-1.5-1.7, bind2-1.2 |
| **S4** VFS geri çağrıları | `Vfs`/`VfsFile` isteğe bağlı bağlam; pager yalnız G/Ç öncesi kendi durumunu tutarlı bırakıp bağlamı verir; U3 tanımlı hata | walvfs-3.2, 3.2.2, 4.0; walroshm, e_walckpt, snapshot (regresyon) |
| **S5** Modül `xSavepoint` yeniden girişi | FTS3 `bIgnoreSavepoint` (fts3_write.c:4633, fts3.c:4012) C gibi çalışır | fts3d, fts4growth, savepoint6, vtab1-24.x |
| **S6** Oturum eklentisi | S3 tamamlanınca session uzantısı port edilir (preupdate kancası + iç içe `PRAGMA table_xinfo` + apply geri çağrıları) | ext/session/*.test (44 dosya) |

Sıra: S1 küçük ve bağımsızdır; S2 en büyük ve S3'ün önkoşuludur. S3'ün ölçüsü: `bat1.tcl`/`bat2.tcl` matrisinin Rust ile C'ye eşitlenmesi
(`diff` boş), U1 hücreleri hariç.

### Adim durumu (oturum 16, `f25-kabuk`)
- **S1 tamam** (5dc07597): `enter` ve el birakma bekler; modlar kaydedilir; testler `tests/y35_thread_entry.rs`, `tests/phase1_core_ownership_and_lifecycle.rs` group3, `backup_locking_tests`.
- **S2 kismi:** `ExecContext::split()` (uc ayrik odunc gorunumu) eklendi; tam bolunme icin devir notundaki "Kapsam bulgulari" 1-4 (iki ic-ice SQL mekanizmasi, kanca saklama, xCmp btree icinde) karar bekliyor.

### Koordinator kararlari (oturum 16, kapsam bulgularina yanit)
- **U4 (busy handler) tanimsiz sinifa girer:** sqlite.h.in:3089-3092 "The busy callback should not take any actions which modify the database connection ... not reentrant. Any such actions result in undefined behavior"; testi yok; pager kilit dongusunden cagrilir (U3 gibi). Port: tanimli hata. (Onceki U4 "ayni stmt'yi yeniden adimlamak" notu U5 olarak yeniden numaralanacak.)
- **Collation xCmp kapsam icinde:** sqlite.h.in:6755-6795 yeniden giris yasagi yok, R18 C matrisi 12 islemin hepsi icin tanimli sonuc veriyor. Yalniz uygulama collation yolu degisir (BINARY/NOCASE/RTRIM hizli yol ayni); indeks aramasi xCmp cagrisi etrafinda Btree oduncunu birakir, sayfa sabit kalir (C sayfa referansini tutar); ic ice deyim (yazma dahil) C gibi calisir (saveAllCursors vb.). Alt durumu tanimsiz saymadan once C'de kanitlanir (ornek: autovacuum'da ic ice yazma dis agacin sayfalarini tasir). S3'te planlanir.
- **Tek ic ice SQL mekanizmasi:** `ScopedScalarSession` ve `NestedScopedSql` birlestirilecek; RefCell/calisma zamani odunc denetimi sicak yolda yok; btree-esit'in dosyalarina (codegen insert/expr, CLI, uzantilar, preupdate_new) buyuk dokunus yok; ~900 `ctx.` mekanik yeniden adlandirmasi tek commit'te kabul.
- **Kanca degisimi:** kanca kendi icinden degistirilir/kaldirilirsa calisan cagri eski kancayla biter (C eski isaretciyi tutar); C'de dogrulanacak; Arc klonu ya da take/geri koy.

### Adim durumu (oturum 17, `y13`, R20)
- **S2 tamam** (c1b08df7): `ExecContext` baglantiyi (`inner`) tasir; tek ic ice SQL mekanizmasi (`ScopedScalarSession`; `NestedScopedSql` silindi); ayni cagri noktasindan baglanti odunc verilebilir. Beklenmeyen kazanc: ic ice yazma artik gorunur oldugu icin `iStatement` (VM basina deyim gunlugu: `ConnectionInner::stmt_journal_slot`) ayni commit'te (tkt3718 40/40).
- **S3 kismi:** islev yolu (eval eklentisi, `test_eval`, islevde `sqlite3_prepare/finalize`: matris islev sutunu 0 fark), `db->pParse` (aec92892), `iStatement`. Kalan: kancalar (commit, rollback, update, preupdate, WAL, progress, authorizer, trace, profile), xCmp, Tcl vtab modul betiklerinde SQL, busy (U4), kapsamli komut kumesi. Ayrintilar ve C deneyleri (U5, xCmp bozulmasi): `docs/devir/y13.md`.

### Adim durumu (oturum 18, `y13`, R21)
- **schemareset-1.7.2/3/4 geri gelisi kapandi** (253ae86c): C'nin karar noktasi `p->expired` (vdbeaux.c:5396 `sqlite3ExpirePreparedStatements`, 5407 `sqlite3ExpireStmtsUsingSchema`; vdbe.c abort_due_to_expired). Port: `DatabaseSet::c_expire_seq` + veritabani basina `c_expire_using` sayaclari; VM ilk calismada taban damgasini alir, `OP_OpenRead/Write/TypeCheck/Insert/Delete/IFindKey`te `is_expired`. savepoint, savepoint7, schemareset tam.
- **Kancalar (C ile esit):** commit/rollback (vdbeaux.c:3508 -> main.c:1561 dahil, hook-5.2.1), update, preupdate (U1 tanimli hata), progress (`db progress` kanca icinden: progress-1.5-1.7), trace/trace_v2/profile; kanca icinden `prepare/step/reset/finalize`, `bind`, `db function`, `db collate`, `db incrblob`, `close CHAN`, `sqlite3_blob_close`, `preupdate count/depth/new/old`. bind2-1.2, fts5aa-16.2 (6 dosya), e_blobclose-2.3.5, e3-close-v2 (collation_needed) kapandi. e_blobclose-2.3.5 Y-13'tu: blob kapatma isleviyle baglantinin odunc verildigi yerde calismiyordu.
- **Acik (S3 kalan):** authorizer (prepare, sema/islev/collation/yetkilendirici odunclarini tuttugu icin iç içe SQL baglanti degisebilir odunc ister: yapisal), busy (U4), xCmp (U6), Tcl vtab betikleri (bestindex6/B/E/H, returningfault-2: xBestIndex ve xConnect prepare sirasinda SQL calistirir; prepare ayni yapisal engele takilir), VFS xWrite (walvfs, S4). Ayrintilar ve kanit: `docs/devir/y13.md` "Oturum 2".


### Adim durumu (oturum 19, `y13`, R24)
- **S3b tamam** (prepare baglantiyi odunc verir). C'nin prepare sirasinda kullanici geri cagrilarini calistirdigi yerler: yetkilendirici
  (`sqlite3AuthCheck`, auth.c:228), `xBestIndex` (where.c:1775, `vtabBestIndex`), `xConnect` (vtab.c:559 `vtabCallConstructor`),
  `xFindFunction` (vtab.c:1241 `sqlite3VtabOverloadFunction`). Port: `cgen.rs` `CgenHost` bir `Source` tasir: `Refs` (calisan bir deyimin
  icindeki ic ice prepare, yalniz okur) ya da `Lent` (`RefCell<&mut ConnectionInner>`: prepare baglantiyi `&mut` sahiplenir, her `Host`
  cagrisi hucreyi kisa sure odunc alir, geri cagri sirasinda hicbir parca odunc alinmis degildir). RefCell yalniz prepare'de ve Host cagrisi
  basina bir bayrak denetimidir; VDBE sicak yolunda yok. `c_prepare*`/`c_explain*` ve `vdbe_host::*_program` zinciri `&mut ConnectionInner` alir.
  - Yetkilendirici: `AuthorizerSlot` iki tur tutar (`Plain` FnMut, `Scoped` `Arc<dyn Fn(&mut dyn ScopedScalarSql, ..)>`); kapsamli olan slottan
    klonlanir (C'nin eski isaretcisi gibi; ic ice prepare yetkilendiriciyi yeniden cagirir). `LentHook::Authorizer`, `Connection::set_authorizer_scoped`.
  - xBestIndex/xFindFunction: ornek kayit defterinden cikarilir (`checkout_vtab_instance`), `LazyLent` yalniz modul bir deyim calistirirken
    baglantiyi alir (modul, generatorun `$hdl collation` gibi geri cagrilarini deyimler arasinda yapar). Ayni tabloyu adlandiran ic ice deyim
    icin `busy_caps` (C'nin VTable'i yerinde kalir). `VirtualTable::best_index_lent/find_function_lent`, `VTabHostContext::with_lent_sql`
    (xConnect), types'ta `LentSql` (execute_one + prepare/step/finalize/reset; Statement opak `Box<dyn Any>`).
  - `db->pParse` zaten ayarli (aec92892): ic ice DDL "cannot change the schema while another statement is being prepared".
  - Tcl: `$hdl constraints/orderby/mask` int nesneler dondurur (test_bestindex.c Tcl_NewIntObj): `$C(column)` INTEGER baglanir (bestindex6-1.2-1.4).
- Matris: 45 -> 31 fark (authorizer 12 kapandi; kalan: collate/xCmp 12, busy 12 [U4 tanimli hata], progress sayi 5 [OP_Explain, Y-13 degil], U1 2).
- **Yapilmadi:** xCmp (asagidaki not), S4, S5, S6, gercek WAL kancasi.
- **xCmp bulgusu (kanitli):** `CollRt.cmp` (vdbemem.rs:62) bagimsiz bir `Fn(&[u8],&[u8])->i32` kapanisidir; uygulama collation cagrisi uc yoldan gelir:
  (1) VDBE islem kodlari (`sqlite3_mem_compare`, vdbe.rs:2782/4525/4570/7305/7424/7440: host elde), (2) siralayici (vdbesort.rs `SorterComparator`,
  coklu is parcacigi/PMA birlestirmesi, kopyalanabilir kapanis), (3) b-agaci indeks aramasi (`IdxKeyCompare`, btcursor.rs:80: arama `&mut Btree`
  odunc alirken karsilastirma yapilir). Baglanti (3) ve (2) icin ancak karsilastirma adimlarini arama dongusunden cikaran bir API ile verilebilir
  (arama dongusu cagirana "su anahtari karsilastir" diye doner); bu btcursor/vdbesort yeniden yazimidir, yapilmadi.

## Adim durumu (oturum 26, R26)
- **misc003 1990/1991:** kapandi (a98d9c9e). Neden Y-13 degil: `OP_ParseSchema` WHERE'li sorgusu (vdbe.c:7468) yalniz sectigi satirlari okur; port tum sema tablosunu okudugu icin `CREATE TABLE AS SELECT`in en basta ekledigi tum-NULL satiri (sqlite3StartTable nullRow) goruyordu.
- **Gercek WAL kancasi:** kapandi (36591d5c). `sqlite3_wal_hook` cekirdekte; `do_wal_callbacks` `step_in_session_c` sonunda (vdbeapi.c:955). Kalan sapma: varsayilan autocheckpoint kancasi (main.c:2509) hala deyim bitis noktalarinda `maybe_run_wal_autocheckpoint` ile calisir (C'de yalniz sqlite3Step sonunda). Tum noktalari `step_in_session_c` sonuna tasimak ayri bir is (yalniz Statement::step disi yollar - exec/execute_batch - denetlenmeli).
- **main.c:4187:** kapandi (ecae291f).
- **xCmp (U6): yapilmadi; tasarim.** Uc yol ve yapilmasi gerekenler:
  1. VDBE islem kodlari (6 yer): `sqlite3_mem_compare(.., coll)` -> `coll.custom.is_some()` ise `host` uzerinden kapsamli cagri (`ScopedScalarInvocation::call` deseni: `host.call_scoped_collation(coll, a, b)`); yerlesik BINARY/NOCASE/RTRIM `coll.cmp` hizli yolunda kalir. `CustomCollation.comparator` imzasi `Fn(&str,&str)->Result<Ordering>`; kapsamli surum `Fn(&mut dyn ScopedScalarSql,&str,&str)->Result<Ordering>` gerekir (`ScopedCollationCallback`, `Connection::register_collation_scoped`, Tcl `db collate`).
  2. Siralayici: `SorterComparator::compare` (vdbesort.rs:421) `sqlite3_vdbe_record_compare_with_skip` -> `compare_text_bytes` -> `coll.cmp`. Siralayici `Vdbe` metotlarindan (host elde) cagrilir: `&mut dyn CollHost` parametresi `sort_list/merge/PmaMerge::{choose,pop,refill}` zincirine eklenmeli (yaklasik 10 islev). Is parcacigi (PMA) yolunda uygulama collation cagrisi baska is parcacigindan olur ve baglanti odunc verilemez: C bunu vdbesort.c'de verir (`nWorker`), bir "program varyanti" yazilmaz; uygulama collation + calisan is parcacigi icin tanimli hata ya da is parcacigi sayisi karari vdbesort.c karsiligina baglanmali (kullanici karari gerekir: Kapsam bulgusu).
  3. B-agaci indeks aramasi: `bc_index_moveto` (btcursor.rs:1103) dongusu `key.compare_on_page` cagirir; `Btree` `inner.db_set` icindedir, yani baglanti odunc verilince `&mut Btree` cakisir. Cozum: aramayi devam ettirilebilir hale getirmek (`IndexSeekState` + `step(result_of_compare) -> NeedCompare(cell_key) | Done(res)`), karsilastirmayi cagiran (host) yapar; `IdxKeyCompare` yalniz yerlesik collation icin dogrudan kalir. Cagri yerleri: `bc_index_moveto`, `bc_index_cell_compare` (hizli yol), imlec geri yukleme (`restoreCursorPosition`), `sqlite3BtreeInsert` icindeki `indexMoveto`.
  U6 tanimli hata: karsilastirma sirasinda aranan btree'nin kokune yazan ic ice deyim -> MISUSE ("wrong # of entries" bozulmasi C'de tanimsiz, U6).
- **Y-43 bulgulari (kanitli, kod degismedi):**
  - `AuthorizerSlot::check` (vtab_sql.rs:256): tek cagri yeri `PRAGMA function_list` sanal tablosunun ic prepare'i. C karsiligi: `pragmaVtabFilter` (pragma.c) `sqlite3_prepare_v2(pTab->db, ...)` yapar; ic prepare `sqlite3Pragma` icinde `sqlite3AuthCheck(pParse, SQLITE_PRAGMA, zLeft, zRight, zDb)` cagirir (auth.c:199; `db->init.busy` ise cagrilmaz). Yani calisma zamaninda xAuth C'de de cagrilir; port'un yeri C'ninkiyle ayni olay. Eksik: kapsamli yetkilendirici icin baglanti odunc verilmiyor (`NoScopedSql`): `ctx.shared` var; `AuthorizerSlot::run` `&self` + oturum `&mut inner` cakismasi icin geri cagri `Arc` klonlanarak cagrilmali (`AuthorizerFn::Scoped(cb)` zaten klonlanir, driver.rs:259).
  - `BEST_INDEX_MEMO` (cgen.rs:214): bellek notu, port'a ozgu; nedeni cekirdegin ayni deyim icin kod uretecini birden fazla gecis (once yoklama, sonra program) calistirmasi (lib.rs:10625 `prepare_with_flags_logged`). C xBestIndex'i tek geciste her plan icin bir kez cagirir (`whereLoopAddVirtual`, where.c:1775). Notu kaldirmak tek geciste hazirlamaya (yoklama geciisini silmeye) baglidir; yoklama gecisinin neden var oldugu incelenmedi (kapsam bulgusu).
  - Paylasilan VTable: `with_lent_instance` ayni sanal tablo icin ic ice xBestIndex'te `Locked` doner (checkout Busy); C `VTable` nesnesini paylasir (vtab.c sqlite3GetVTable). Test yok; yapilmadi.
- **S4 (VFS geri cagrilari):** yapilmadi (walvfs-3.2/3.2.2/4.0 icin pager `&mut` tutarken VFS cagrisi icinden baglanti odunc vermek `DatabaseSet`'ten calisan yuvanin ayrilmasini ister; `sqlite3_memdebug_fail` ayrica bellek enjeksiyonu).
- **prepare perf (S3b `RefCell<&mut ConnectionInner>`):** release, 30000 hazirlama agirlikli deyim, 5 koşu yuklu makinede: onceki ikili (bin-base/sqliters-rel) en iyi 1.71 s (1.71-2.04), simdiki en iyi 1.68 s (1.68-2.86). Fark gurultu icinde; calisma zamani odunc denetimi kaldirilmadi.

## Adim durumu (oturum 6, R30): xCmp kapali envanter, devam ettirilebilir arama

### 1. Uygulama collation'i karsilastirma yerleri (kapali envanter)

Yontem: `grep` ile `coll.cmp`, `.cmp)(`, `compare_text_bytes`, `sqlite3_mem_compare`, `record_compare`, `x_record_compare`, `IdxKeyCompare`, `bc_index_moveto`, `custom_collation`, `from_custom` butun `crates/` (tests dahil) uzerinde. Tek bir yerde `(coll.cmp)(a, b)` calisir: `compare_text_bytes_h` (vdbemem.rs, C `vdbeCompareMemString` vdbeaux.c:4515) ve ev sahibinin `custom_collation_impl`i (vdbe_host.rs, kapsamli cagri yoksa yedek). Ona giden butun yollar:

| # | Port yeri | C karsiligi | Uygulama collation'ina ulasir mi | Baglanti odunc |
|---|---|---|---|---|
| 1 | `sqlite3_mem_compare_h` <- OP_Eq/Ne/Lt/Le/Gt/Ge (vdbe.rs), OP_Compare | vdbe.c OP_Eq.. -> `sqlite3MemCompare` vdbeaux.c:4618 | evet | evet (R29) |
| 2 | `sqlite3_mem_compare_h` <- `minmaxStep`, `minmaxFunc`, `nullifFunc` | func.c | evet | evet (R29) |
| 3 | `vdbe_is_matching_index_key` -> `sqlite3_mem_compare_h` | vdbeaux.c:5533 `vdbeIsMatchingIndexKey` (`sqlite3VdbeFindIndexKey` :5631) | evet (OP_IFindKey, OP_IdxDelete `sqlite3VdbeFindIndexKey`) | **evet (R30; once host'suz)** |
| 4 | `UnpackedRecord::x_record_compare*` <- `bc_index_seek` (btcursor.rs) <- `index_moveto` (OP_SeekGE/GT/LE/LT, OP_Found/NotFound/NoConflict/IfNoHope, OP_IdxDelete, OP_SeekScan, OP_IdxInsert) | btree.c:6077 `sqlite3BtreeIndexMoveto` -> `xRecordCompare` -> `sqlite3VdbeRecordCompareWithSkip` vdbeaux.c:4772 -> `vdbeCompareMemString` | evet | evet (R30: durum makinesi) |
| 5 | `restore_cursor_position` (vdbe.rs) -> `index_moveto` | btree.c:906 `btreeRestoreCursorPosition` -> :918 `btreeMoveto` (:870) -> `sqlite3BtreeIndexMoveto` | evet (kaydedilmis indeks imleci) | **evet (R30; once host'suz)** |
| 6 | `bc_insert_inner` ici moveto (btcursor.rs) | btree.c:9467 `sqlite3BtreeInsert`: :9601 `btreeMoveto` "if( loc==0 && (flags & BTREE_SAVEPOSITION)==0 )" | evet (OP_IdxInsert, USESEEKRESULT yok) | **evet (R30)**: VDBE aramayi `index_moveto` ile yapar, `bc_insert_positioned` ayni aramayi tekrarlamaz |
| 7 | `sqlite3_vdbe_idx_key_compare` <- OP_IdxGE/GT/LE/LT, OP_SeekScan | vdbeaux.c:5286 `sqlite3VdbeIdxKeyCompare` | evet | evet (`compare_with_host`) |
| 8 | siralayici: `SorterComparator::compare`, `compare_with_h`, `PmaMerge::*` (vdbesort.rs) | vdbesort.c `vdbeSorterCompare`, `vdbeMergeEngineStep` | evet | evet (ana is parcacigi; is parcacigi isleri U7) |
| 9 | `sqlite3_mem_compare(.., None)` expr.rs:2124 | expr.c:6980 `exprCompareVariable` -> `sqlite3MemCompare(pL, pR, 0)` | **hayir**: C de `pColl=0` verir | gerekmez |
| 10 | `compare_records_with_encoding`, `compare_raw_*`, `seek_index_*`, `index_contains_prefix_raw` (sqliters-types/record.rs, btree lib.rs/page.rs) | eski btree yardimcilari | `delete_index` yalniz btree testlerinde; `seek_index_equal` ve ekibi cekirdek/VDBE'den cagrilmaz (grep: 0 cagri disinda testler) | olu kod, yurutmede ulasilmaz |

Kalan yer yok. Genel kural (R30): bir anahtarin alanlarindan biri **kapsamli** (baglanti alan) geri cagrili collation ise (`CollRt.scoped`) arama durum makinesi her karsilastirmada durur ve ev sahibi `xCmp`yi baglanti odunc vererek calistirir; duz `Fn(&str,&str)` kapanislarinin SQL calistiracak baglantisi yoktur (`enter()` MISUSE verir), onlar yerinde karsilastirilir (onceki arama davranisi, performans).

### 2. Devam ettirilebilir arama (replay kalkti)

`bc_index_moveto` artik `bc_index_seek`in satir ici surucusudur. `bc_index_seek(cur, &mut IndexSeek, key)` C'nin `sqlite3BtreeIndexMoveto`sunun durum makinesidir: fazlar `Start / AwaitLast / AfterLast / AwaitFirst / AfterFirst / Root / PageTop / Probe / AwaitCell / PageEnd`; kararlar ve sirasi btree.c:6077-6250: son hucreyi dene (`cursorOnLastPage`, `indexCellCompare` 99 kurali), ilk hucreyi dene (iPage>0, `BTCF_ValidOvfl|AtLast` temizligi), `moveToRoot`, sayfada ikili arama (`lwr/upr/idx`), tasan kayit `bc_access_payload` + genel karsilastirma, `c==0` ise `errCode` denetimi, yaprakta `*pRes=c`, aksi halde `moveToChild(lwr)`. `IndexSeek::lent()` ile karsilastirma yerine `IndexSeekStep::Compare(probe)` doner; cagiran `answer_probe` ile (host uzerinden) karsilastirir, `IndexSeek::answer(c)` verir, ayni durumdan devam eder. Yeniden oynatma, bellek (`memo`), klonlanan imlec ve `restarts>8 -> corrupt()` **silindi**.

**`restarts > 8` analizi.** Eski tasarimda her karsilastirma aramayi bastan, bellekteki yanitlarla yeniden calistiriyordu; uyusmazlik ancak imlec/sayfa karsilastirmalar arasinda degisirse olusurdu (yanitlanan probe baska bir hucreyi gosterirdi). Imleci ve sayfalari karsilastirma sirasinda degistirebilecek tek sey arama sirasinda calisan ic ice SQL'dir. Yeni makinede uyusmazlik kavrami yoktur: `cur` ve `st` cagirandadir, aralarda dokunulmaz. Kalan tehlike ic ice SQL'in **aranan b-agacinin sayfalarini** degistirmesidir; C'de sonuc tanimsizdir (U6) ve tanimli hatalar bunu kapatir: (a) aranan koke yazan `OP_OpenWrite`/`OP_Clear`/`OP_Destroy` -> MISUSE (`index_search_conflict`); `OP_Destroy`da C'nin kendi `SQLITE_LOCKED` denetimi (`nVdbeRead > nVDestroy+1`, vdbe.c:7199) once gelir ve etkin bir dis deyimle her zaman tetiklenir; (b) **yeni:** ic ice `ROLLBACK` ve `ROLLBACK TO` (`sqlite3RollbackAll`/`sqlite3BtreeSavepoint` btree.c:4651 hepsi imleci "FAULT" yapar, sayfalari birakir; C aramayi birakilmis sayfa isaretcileriyle surdurur: tanimsiz) -> MISUSE ("cannot roll back while a collating function is running in an index search"). `SQLITE_CORRUPT` artik bu yoldan hic uretilmez.

### 3. Deneyler (C = `configure --all --memsys5`, hata ayiklamasiz, ayri dizinde derlendi; testfixture'in kendisi `SQLITE_DEBUG`tur ve `vdbeRecordCompareDebug` ile her sifir olmayan karsilastirmada `xCmp`yi ikinci kez cagirir)
- `y13b/e1.tcl` (kaydedilmis indeks imlecinin geri yuklenmesi + ic SQL), `e2.tcl` (UNIQUE/REPLACE/IGNORE/UPDATE/DELETE/join, ic SQL): sonuc ve karsilastirma **sirasi ve sayisi** C ile ayni (`diff` bos). Birim testi: `crates/sqliters-core/src/y13_collation_tests.rs` (beklenen sayilar C'den).
- `e3.tcl` (ic SQL baska tabloya yazar, DROP, ROLLBACK, COMMIT, DROP INDEX, ayni indekse INSERT, VACUUM): COMMIT, baska tabloya yazma, VACUUM sonucu ve hata metni C ile ayni; `DROP`: C `database table is locked`, port ayni; `ROLLBACK` ve ayni indekse INSERT tanimsiz C davranisi icin tanimli hatadir.

### 4. S4 (VFS geri cagrilari): sayilar ve kalan tasarim (yapilmadi)
Ayrintili plan devir notu §24'tedir. Bu oturumun olcumu: pager+btree kutuphanesinde dosya yontemi cagri yeri sayisi (testler haric): `read_at` 31, `write_at` 42, `truncate` 34, `sync` 18, `file_size` 34, `lock`/`unlock` 115, `device_characteristics`/`sector_size` 12; yani `VfsFile` yontemlerine baglam parametresi eklemek ~300 cagri yerine dokunur ve her birinin ustundeki `&mut Pager`/`&mut Btree` zinciri, baglanti `ConnectionInner`i ile ayni nesne agacinda oldugundan (`inner.db_set` -> yuva -> btree -> pager) `&mut ConnectionInner`in odunc verilebilmesi icin calisan yuvanin `DatabaseSet`ten gecici ayrilmasini (`Option::take`) ve dis deyimin her yuva erisiminin bunu tolere etmesini ister. walvfs-3.2/3.2.2 ic ice deyimi (`SELECT hex(randomblob(4000))`) tablo ve sayfaya dokunmaz, yani U3 tanimli hatasi ile uyumludur; 3.2.2 ayrica `sqlite3_memdebug_fail` ister (belleklenmis N'inci ayirma basarisizligi: `membudget` enjeksiyonu, R+ karari). Ayni kapsamda U3 hatasi: ayrilan yuvaya dokunan her deyim `SQLITE_MISUSE` ("the database is being written by a VFS callback"). Bir oturumdan buyuk is; btree-esit dalinin pager/WAL degisiklikleri birlestikten sonra yapilmali.

### 5. Y-44 (cok gecisli hazirlama): karar tablosu (kod degismedi)
Ortak neden: cekirdegin eski on yuzu (`Stmt` AST'si, eski cozumleme ve dogrulama: `check_c_prepare_error` vb.) C boru hattindan once calisir; C ile ayni hata kodu/metni/ofseti gerektigi yerde C'nin kod uretecini ikinci kez calistirip yanitini ister (`c_prepare_diagnostic`). C'de bu kararlarin hepsi tek `sqlite3Prepare` gecisinde, kod uretimi sirasinda verilir.

| Yer (lib.rs) | Ne karar veriyor | C'deki yeri | Hedef |
|---|---|---|---|
| 4842, 10882, 12440 `connect_vtab_misses` | hangi sanal tablolarin once baglanacagi (uretec bagli ornege salt okur bakar) | `sqlite3LocateTable` -> `sqlite3VtabCallConnect` (build.c/vtab.c), kod uretimi sirasinda | uretecin tablo aramasi bagli olmayan sanal tabloyu odunc baglantiyla (`with_lent_instance`, S3b) kendisi baglasin; tekrar hazirlama kalkar |
| 8463 | gorunume DML'de `SQLITE_ERROR_MISSING_COLLSEQ` | `sqlite3ViewGetColumnNames`/resolve.c | on yuz denetimi silinince uretecin hatasi dogrudan |
| 8778 | SELECT sutun adlari (makine yoksa) | `generateColumnNames` select.c | program zaten sutun adlarini tasir; on yuz yedegi silinir |
| 9391 | ORDER BY'da toplama ("misuse of aggregate") | resolve.c `resolveOrderGroupBy`/`sqlite3ExprAnalyzeAggregates` | uretecin hatasi |
| 9420, 9448, vdbe_host.rs:321 | "row value misused" / "sub-select returns N columns" (hangisi, nerede) | expr.c `sqlite3ExprCheckHeight`/resolve.c `resolveExprStep` | uretecin hatasi |
| 9494, 9849 | "unknown database" (qualifier, ofset) | build.c `sqlite3TwoPartName` | uretecin hatasi |
| 9517 | ALTER TABLE ... ofset | alter.c | uretecin hatasi |
| 9590 | `no such function` / argüman sayisi | resolve.c `resolveExprStep` | uretecin hatasi |
| 11088 | "Recursion limit" / ayristirici sinirlari | parse.y / `sqlite3ErrorMsg` | uretecin hatasi |
| 11111-11128 `c_explain_tail` | cekirdegin ayristiricisi reddettigi deyimde C'nin mesaji/ofseti, EXPLAIN | parse.y, `sqlite3Prepare` | on yuz silinince tek gecis |
| 11787 | sutun decltype'i (makine yoksa) | `generateColumnTypes` select.c | program tasir; yedek silinir |
| cgen.rs:1686 `schema_probe` | sema yuklu degilken hata ofsetinin davranisi (karsi olgusal onbellek durumu) | `sqlite3Init` `EncodingFixed` (parse.y:523) | on yuz silinince gerekmez |

Hepsi bagimsiz kararlar degil, ayni kok nedene (eski on yuz) bagli; tek tek tasimak yerine on yuzun hata uretimi Faz 1 ile kalkinca satir satir silinir. `BEST_INDEX_MEMO` (cgen.rs:214) tek gecise baglidir: `connect_vtab_misses` ve `prepare_program_in_session` ikinci gecisi kalkmadan silinemez (xBestIndex cagri sayisi C'den fazla olur).

## Adim durumu (oturum 7, R32): S4 (VFS geri cagrilari) kapali envanter ve tasarim

### 1. Kapali envanter: VFS/shm geri cagrisi, kendi pager'i konusurken ayni baglantida SQL calistirir mi
Tarama: `sqlite/test/*.test` icinde `testvfs` kullanan 57 dosyadan `script` kaydi olan 39'u (atomic2/3, e_uri, e_walckpt, journal2, incrblob3,
indexfault, interrupt2, index5, nolock, mjournal, pagerfault, pendingrace, walprotocol/2, snapshot, tkt-f3e5abed55, vacuum5, walsetlk/2/3/_recover/_snapshot,
pager1, walro/2, wal2, wal3, sharedA, walvfs, walroshm, sort5, vacuum-into, walcrash3, walblock, waliter, windowfault, zerodamage, uri); her geri cagri
yordami (`proc ...`) tek tek okundu; `ext/` altinda testvfs kullanan yalniz rbu3/rbumisc (kendi VFS'i, Tcl geri cagrisi yok). Sonuc:

| Dosya | Geri cagri ne yapar | Ayni baglantida SQL | Port (ref-s-s4a) |
|---|---|---|---|
| walvfs 3.2, 3.2.2 | xWrite (checkpoint db yazimi) icinde `catchsql {SELECT hex(randomblob(4000))}` + `sqlite3_memdebug_fail 1 -repeat 0` + `sqlite3_interrupt db` | **evet** | 3.2 `interrupted` (beklenen `out of memory`), 3.2.2 reentrant MISUSE |
| walvfs 4.0 | (yok) 3.2.2'de tuketilmemis `sqlite3_memdebug_fail` kalir: sonraki ilk ayirma OOM | hayir (zincirleme) | `TCL Error: out of memory` |
| wal3 lock_callback/method_callback, walprotocol2, walro tv_hook, walro2 handle_read, e_walckpt write_callback | `db2 eval` / `checkpoint db2` / `sqlite3 db2` | **baska baglanti** (db2); C'de de baska mutex | gecer (regresyon korumasi) |
| snapshot write_callback | `execsql BEGIN; snapshot_open db main` yapan baglanti `db`, checkpoint yapan `db2` | baska baglanti | gecer |
| walblock barrier_callback | `testfixture $::C {db eval ...}`: baska SURECTE | - | gecer |
| sharedA read_callback | baska is parcacigi (`sqlthread spawn`) | baska is parcacigi/baglanti | (kapsam: is parcacigi, 5. bolum) |
| pager1, pagerfault, zerodamage, mjournal, atomic2/3, journal2, vacuum5, interrupt2 (yalniz `sqlite3_interrupt`), index5, indexfault, uri, e_uri, nolock, sort5, windowfault, walcrash3, walsetlk*, walroshm, wal2 (`set_tvfs_hdr`: shm dosyasina dogrudan yazar), waliter, vacuum-into, pendingrace (`db2 eval`), tkt-f3e5abed55 | dosya kopyalama (`faultsim_save`), sayac, `after`, hata dondurme, shm baslik yazimi | hayir | - |

Yani S4'un kapali kumesi: **walvfs-3.2, 3.2.2 (ve onlardan zincirleme 4.0)**; ucu de `xWrite` geri cagrisi, `PRAGMA wal_checkpoint` (OP_Checkpoint, vdbe.c:8339)
icinden, db dosyasina checkpoint yazimi sirasinda (wal.c:2409 `sqlite3OsWrite(pWal->pDbFd...)`).

### 2. C'nin o anki durumu
`sqlite3_step` db->mutex'i tutar (recursive); OP_Checkpoint -> `sqlite3Checkpoint` (main.c:2683) -> `sqlite3BtreeCheckpoint` (btree.c:11443; `sqlite3BtreeEnter`) ->
`sqlite3PagerCheckpoint` (pager.c:7620) -> `sqlite3WalCheckpoint` (wal.c:4420; WAL_CKPT_LOCK exclusive tutulur, `walCheckpoint` wal.c:2287) -> xWrite (wal.c:2409). Geri cagri `db`yi
Tcl komutu uzerinden cagirir; recursive mutex nedeniyle girer. Ic ice deyim yasal olarak db'ye ve sema onbellegine dokunur (nVdbeExec>1, vdbe.c:9407 yalniz
`sqlite3VdbeExec` giris sayaci). Sayfa/WAL durumunu bozacak bir ic ice deyim (db'ye yazma, ayni WAL'a okuma islemi baslatma) C'de tanimsiz/yasakli
degildir ama checkpoint WAL_CKPT_LOCK'u tuttugu icin yazma BUSY/LOCKED ile sonuclanir; ayni pager'a dokunan her sey U3 (tanimli hata).
`sqlite3_memdebug_fail` + ic ice `SELECT`: ilk malloc basarisiz -> `sqlite3OomFault` (malloc.c:834): `db->mallocFailed=1`, `nVdbeExec>0` oldugu icin `isInterrupted=1`;
`sqlite3OomClear` (malloc.c:861) `nVdbeExec==0` olmadikca bayragi silmez (dis deyim hala calisiyor), bu yuzden `sqlite3_interrupt` sonrasi walCheckpoint
`rc = db->mallocFailed ? SQLITE_NOMEM_BKPT : SQLITE_INTERRUPT` (wal.c:2396-2397) NOMEM verir. Test yorumu: "error code is NOMEM, not INTERRUPT".

### 3. Secilen tasarim (300 cagri yeri yerine dar yol)
Gozlem: yalniz checkpoint yolu baglanti ister; pager&mut -> btree&mut -> `inner.db_set` zinciri, `&mut ConnectionInner` odunc vermeyi engeller. Cozum, S3b'nin
odunc verme desenini checkpoint'a uygulamak:
1. `sqlite3_checkpoint` (journal.rs) calisan yuvanin `Btree`sini `Option::take` ile alir; yuvaya yerine **kullanilamaz bir yer tutucu** `Btree` koyar (bellek ici, pager
   `pager_error` = MISUSE "the database is being written by a VFS callback": C'nin pager hata durumu, pager.c `pPager->errCode`, ayni yerde okunur: begin_read/begin_write/sayfa edinme). Ic ice deyim yer tutucuya
   dokunursa tanimli hata alir (U3); yazma hicbir zaman sessizce yer tutucuya gitmez.
2. `Btree::wal_checkpoint(.., lent: Option<&mut dyn LentSql>)` -> `Pager::wal_checkpoint_with_hook` -> `Wal::checkpoint_with_hook` -> `backfill_frames_under_read0`
   (wal.c:2287 walCheckpoint karsiligi): db dosyasina giden dort cagri (`size_hint` wal.c:2383, `write_at` :2409, `truncate` :2419, `sync` :2421) lent parametreli
   `VfsFile::*_lent` yontemleri uzerinden gider. Varsayilan uygulama `lent`i yoksayip eski yontemi cagirir (unix/memory VFS degismez).
3. Harness `TestVfsFile` `*_lent` yontemlerini ezer: ayni olay (`TestVfsEvent::call`) betigi `eval_global_lent` ile calistirir: betikteki `db ...` komutlari odunc verilen
   baglantiya gider (S3b ile ayni `ScopedScalarDb`; baglanti kimligi `LentSql::connection_id`).
4. `db->mallocFailed` (malloc.c:834-866): `sqlite3OomFault`/`sqlite3OomClear` karsiligi, `sqlite3_memdebug_fail` ile ayni yerden (membudget'te kota reddi): bkz. 4.

Kapsam siniri (acik yazilir): baglanti yalniz checkpoint'in db dosyasi G/C'sinde (xWrite, xTruncate, xSync, xFileControl SIZE_HINT) odunc verilir. Diger VFS
olaylarinda (okuma, kilit, shm, journal) ic ice SQL hala "reentrant" MISUSE'tur; testlerde kullanan yoktur (envanter). Genellestirme: ayni `*_lent` deseni her pager yoluna
eklenebilir; her yol icin once yuva `take` edilmelidir.

### 5. Y-44 (tek gecisli hazirlama): oturum 7 karar tablosu ve sonuc
Gozlenebilir olcut: bir `prepare`in xConnect / xBestIndex / xAuth cagri sayisi ve sirasi C ile ayni (Tcl deneyi `scratchpad/y13s4/cnt*.test`, C testfixture ve tclsuite ayni
betik; `runcmp.sh`). Eski durumda iki fark vardi: (1) bagli olmayan sanal tablo icin uretec "ıskaladi", cekirdek tabloyu baglayip deyimi **yeniden uretti**: yetkilendirici
`SQLITE_SELECT`i/`SQLITE_ALTER_TABLE`i iki kez gordu (C bir kez; cnt2.test); (2) `BEST_INDEX_MEMO` ikinci gecisin xBestIndex cagrilarini saklayip tekrar oynatiyordu.

| Ek gecis (eski) | Ne karar veriyordu | C'deki yeri | Sonuc |
|---|---|---|---|
| `connect_vtab_misses` dongusu (`prepare_in_session_parsing`, `reprepare_in_open_tx`, `c_generated_program`) | hangi sanal tablolarin baglanacagi; sonra deyim yeniden uretilir | `sqlite3ViewGetColumnNames` (build.c:3237) -> `sqlite3VtabCallConnect` (vtab.c:698) -> `vtabCallConstructor` (vtab.c:559): kod uretimi sirasinda baglar, uretim surer | **tasindi**: `CgenHost::vtab_connect_once` (cgen.rs), baglanti odunc veren (`Source::Lent`) hazirlikta tabloyu uretecin kendi cagrisinda baglar (xConnect, odunc baglantiyla SQL calistirabilir) ve uretim devam eder. Uc dongu tek cagriya indi. Yapici hata verirse `VtabConnect::Err` (C: pParse->zErrMsg). |
| `BEST_INDEX_MEMO` (cgen.rs) | ayni deyimin ikinci uretiminde xBestIndex cevabini tekrar oynatir | C'de yok (C bir kez uretir; SQLITE_SCHEMA yeniden denemesinde xBestIndex yeniden cagrilir) | **silindi** (+ `begin/end_best_index_memo`, harness `BestIndexMemoGuard`). Ikinci uretim bu yuzden silinebildi cunku: |
| `check_c_prepare_error` ikinci uretimi (yalniz sanal tabloya dokunan SELECT, yetkilendirici yok) | C'nin hatasi + programi | `sqlite3Prepare` tek gecis | SELECT'te program `prepared_vtab` olarak yeniden kullanilir (tek uretim); **UTF-16 veritabanında kullanilmiyordu** (`effective_encoding()==Utf8` kosulu) -> kosul kalkti, uretim bir kez; EXPLAIN'de `c_explain_of` ayni deyimi bir daha uretiyordu -> `check_c_prepare_error` EXPLAIN'i atlar (hata `c_explain_of`un `CExplain::Error`undan gelir). |
| `c_prepare_probe` / `select_schema_use_of` (kaynak `Source::Refs`, `suppress_vtab_callbacks`, yetkilendiricisiz, sessiz) | sema yukleme/btree maskesi/okuma-yazma karari (cekirdegin on yuzu) | sqlite3Init + `sqlite3ReadSchema` kod uretimi icinde (sqlite3LocateTable) | **kaldi (yapisal)**: modul/yetkilendirici cagirmaz (askiya alinmis), gozlenebilir cagri sayisini etkilemez; tek gecise inmesi on yuzun (`Stmt` AST, `stmt_class`, `select_schema_use_of`) Faz 1'de kalkmasina baglidir. |
| `c_prepare_diagnostic` / `c_explain_tail` / `schema_probe` (lib.rs ~15 yer) | hata kodu/mesaji/ofset ve EXPLAIN yedegi | parse.y / `sqlite3Prepare` | **kaldi (yapisal)**: `Source::Refs` + `suppress_vtab_callbacks`, hic modul/yetkilendirici cagirmaz; gozlenebilir etkisi yok. Silinmeleri on yuzun hata uretimiyle birlikte (Faz 1). |

Deney sonuclari (C ve Rust ayni betik, ciktilar bayt bayt ayni): `cnt` (xCreate/xConnect/xBestIndex/xFilter + yetkilendirici, SELECT/UPDATE/DELETE/EXPLAIN QUERY PLAN/gorunum/iki kez
bagli tablo), `cnt2` (kapali-acik baglanti: xConnect hazirlik sirasinda; DROP/ALTER; yetkilendiricili), `cnt3/cnt3b` (yetkilendiricisiz; IN alt sorgusu; kosul; JOIN; hazirlanmis deyim
ve `sqlite3_step`te yeniden hazirlama), `cnt4` (UTF-16 veritabani, sema degisikligi sonrasi `sqlite3_step` yeniden hazirlamasi, bagli parametre, CTE/UNION/LIKE xFindFunction),
`cnt5` (xConnect hatasi: bir deyimde uc tablo; gorunum; tetikleyici; ALTER/ANALYZE/CREATE INDEX; yetkilendiricili ve yetkilendiricisiz), `cnt6` (pragma_/json_each/generate_series
eponim tablolari). Hepsi `SAME`.
