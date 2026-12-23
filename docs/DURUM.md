# Durum ve devir defteri

Bu dosya, işin nerede olduğunu gösteren tek yerdir. Her commit'ten sonra güncellenir. Yeni bir ajan buradan devam eder.

**Koordinatör devri (2026-12-09):** koordinatörün anlık durumu, doğrulama yöntemi ve sıradaki adımları `docs/devir/koordinator.md`'dedir. "Sıradaki iş" bölümünün Faz 1 maddeleri eski tarihlidir; güncel sıra o nottadır.

## Son durum

- **Dal:** `main` (kullanıcı kararı 2026-12-23: `tek-c-yolu` kullanımdan kaldırıldı, doğrulanmış birleştirmeler ve tam denetimler doğrudan `main` dalında yürütülür).
- **Faz:** 1. F1.1 ve F1.2 tamam (motorun derleyicisi silindi, 81e2e4f).
  - F1.3: bütün CREATE/DROP, CREATE TABLE AS, CREATE VIRTUAL TABLE, sanal tablo DROP'u, ANALYZE ve ALTER makinede. ALTER'da motora düşenler: `OP_VRename`, `sqlite_check_type()` (C-01) ve yetkilendirici (F1.6).
  - F1.4: ATTACH/DETACH ve VACUUM makinede.
  - F1.5: PRAGMA'ların hemen hepsi makinede.
  - F1.7: UTF-16 veritabanları makinede, uygulama collation'ı kayıtlıyken de (fb0a577).
  - F1.10: üretecin istediği sanal tablo bağlanıp deyim yeniden hazırlanıyor (8d75c74). C-30 imposter tabloları makinede (4c7dbd5).
  - Faz 2'den 7 trunk düzeltmesi port edildi.
- **C referansı:** trunk `27b37bc5` / 3.56.0 (fossil `cd9619ac`), GitHub `master` 2026-12-23 08:58:10 UTC (`docs/REFERANS_C.md`).
- **Referans güncellendi (2026-12-23, d32 öncesi):** `01d2ef3c` → `27b37bc5` (152 commit: ilk 6'sı R99 `28836e0`, kalan 146'sı Tur 1–4 paketlerinde). Yeni C tabanı `taban-c` (1554 dosya) ve `c-sql` (31 dosya); eskiler `taban-c-01d2ef3c`, `c-sql-01d2ef3c`, `target/sqlite-ref-01d2ef3c/`. `compile_options` listesine `MAX_RECURSION=1000` eklendi (`0fe0bc3`).
- **Son tam denetim: d32 (2026-12-23):** kod `26acbabb` (`main`), referans `27b37bc5` (3.56.0, fossil `cd9619ac`). Eşit 1379, sapma 3, kapsam eksik 108, fark 64; **1207 dosya C ile tam eşit** (k13: 1204, d31: 1134); `backup_ioerr` 81376/81376 = C; koord-k13'e göre 62 iyi (`enc`, `ioerr`, `ioerr2`, `incrvacuum_ioerr`, yeni trunk dosyaları `fts5corruptD`, `autoindex6`, `mxhash`, `vtabrecurse`, `window1` 395/395, `auth*`, `alterauth`, `schemareset`, `shell1` 214/214…).
- **Son birleştirme (`main`, 2026-12-23, Tur 12 `152cf41f`):** (1) `pcache` üzerinde `MemPage.nFree` önbelleklemesi (`btree.c:2125-2207`) ve `insertCellFast` (`btree.c:7543-7548`, `15644ae`) hizalamasıyla **`btree01.sql` 12/0 `ok` (= C)** kapatıldı → **CLI `.sql` betik paketinin tamamı (31/31 `.sql` betiği, 0 hata) `ok`** düzeyine ulaştı; (2) `SharedSlot` üzerinde paylaşımlı bellek-içi şema (`BtShared.pSchema`, `btree.c:11586`), `sqlite3RollbackAll`/`vdbeCommit` tam b-tree kilit kapsamı (`main.c:1522`) ve `sqlthread` işçileri arasında `$::STMT` / bağlantı tanı paylaşımıyla **`shared8.test` 10/10 = C**, **`sharedA.test` 8/8 = C** ve **`shared9.test` 19/19 = C** kapatıldı; (3) `koord-tur11`'de `cargo test --workspace` **57 → 49**'a indikten sonra kalan tek Y-01 dışı test (`phase3_gate_c_reference_and_manifest_audit`, 3/3 PASS) de güncellenerek **Y-01 (`48`) dışı workspace başarısızlığı `0`'a indirildi**. Sıradaki adım: `d33` tam denetimi öncesi C referansının `27b37bc5` → `d277650d` (5 commit) güncellenmesi ve Tur 13 (`SQLITE_SOURCE_ID` + `sandbox-function`).
- **Önceki birleştirme (`7562e41e`, 2026-12-23, `main`, Tur 11 `3a1703c7`):** (1) Y-01 dışı 9 `cargo test --workspace` başarısızlığı (`date2`/`index6`/`with1` wrapper ve manifest senkronizasyonu, `phase5`/`phase6`/`phase7` kapıları, `libversion` doctest, T-06 UTF-16be BLOB DEFAULT `CHECK` taraması ve Y-02 açık `COLLATE BINARY` `integrity_check` testi) canlı C trunk `27b37bc5` ile hizalanarak kapatıldı; (2) `ext/misc/zipfile.c` + saf `std` güvenli Rust (`#![forbid(unsafe_code)]`, sıfır harici crate) RFC 1951 Deflate/Inflate + CRC-32 + çekirdek `fsdir` (`7faad02e` `LEVEL` düzeltmesi) port edildi: **`zipfile.test` 157/157 PASS = C**, **`zipfile2.test` 88/88 PASS = C**, **`zipfilefault.test` 247/247 PASS**, **`shell2.test` 45/47 PASS** (`4.20`/`4.21` PASS) ve **`zipfile3.sql` `ok` (3/0)**.
- **Önceki birleştirme (`70d018ae`, 2026-12-23, `main`, Tur 10 `64b290a1`):** `ext/expert` (`sqlite3expert.c` indeks öneri motoru, `test_expert.c` `sqlite3_expert_new`, `SQLITE_DBCONFIG_TRIGGER_EQP`, `init_busy` çoklu deyim durdurma, `declare_vtab` `MISSING_COLLSEQ` yayılımı ve CLI `.expert` / `.dbconfig trigger_eqp` komutları) port edildi; **`expert1.test` 131/131 PASS** ve CLI `.expert` çıktısı C `sqlite3_ext` ile 18/18 senaryoda bayt-bayt eşit. Ayrıca `koord-tur9` `cargo test --workspace` **57**'ye indi (48'i karar bekleyen Y-01 `register_fallible_collation`).
- **Önceki birleştirme (`38747204`, 2026-12-23, `main`, Tur 9 `3f053fb8`):** `malloc` (1222/1222 PASS) ve `malloc4` (28/28 PASS) `columnMallocFailure` düzeltmesiyle `d32`'deki son 2 gerileme de sıfırlandı; `vtab2` (18/18 = C, `phase7_vtab_json_fts5_rtree_gate` 4/4 PASS), `uri` (122/122 = C) ve `shell2` (43/45 = C tabanı) kapatıldı; CLI `.sql` betik paketinde **`misc001..misc007.sql` tamamı 0 hata** olmak üzere **29/31 `.sql` betiği `ok`** düzeyine ulaştı.
- **Önceki birleştirme (`e440f6e1`, 2026-12-23, `main`, Tur 7+8 `15a982b6`):** `d32` ve Tur 5+6 üstüne **12 dosya daha** C ile eşitlendi/kapatıldı: `interrupt` (3098/3098 = C), `thread001` (51/51 = C), `thread002` (14/14 = C; `btreeLockCarefully` ve `sqlite3VdbeEnter` `lockMask` portu), `thread005` (502/502 = C), `thread1` (23/23 = C), `thread2` (17/17 = C), `shared_err` (6550/6550 PASS), `tkt-3fe897352e` (4/4 = C), `badutf2` (49/49 = C), `badutf` (36/36 = C), `shell7` (909/909 PASS), `shellB` (5/5 PASS).
- **Önceki birleştirme (`e2e99f20`, 2026-12-23, `main`, Tur 5+6 `a4e6d631`):** `d32` üstüne 16 dosya daha C ile eşitlendi (`vtabH` 26/26, `tkt-fc62af4523` 6/6, `misc8` 18/18, `capi3` 256/256, `stmtvtab1` 7/7, `ctime` 90/90, `tkt2565` 30/30 ve 9 koşucu `no-result` dosyası), `d32`'deki `fts5faultG`/`fts3conf`/`fts3fault3` gerilemeleri kapatıldı ve `koord-tur6` `cargo test --workspace` **59** (`d30`/`k13`'e göre yeni düşen 0; 2 pencere testi kapandı). Ayrıntı `benchmarks/tek-c-yolu/denetim.md`.
- **Referans güncellendi (2026-12-10, d31 öncesi):** `e524460b` → `01d2ef3c` (15 commit; tablo ve port R64'te, `docs/YOL_HARITASI.md` F2.17). C ikilileri `sqliters-ref`'te derlenip ana ağaca kopyalandı; eskiler `target/sqlite-ref-e524460b/`. Yeni C tabanı `taban-c` (1544 dosya) ve `c-sql` (eskisiyle aynı); eskiler `taban-c-e524460b`, `c-sql-e524460b`. `compile_options` değişmedi. C'de sayısı değişen 28 dosya: index 120 → 302, reprepare 42 → 56, regexp2 81 → 92, func +3, tkt-9f2eb3abac 220 → 222 ve faultsim toplamları (fts5fault*, fts3fault*, fts4merge2, rtree3, crash).
- **Son tam denetim: d31 (2026-12-10):** kod `df2a503b` (= `9b8682e`), referans `01d2ef3c`. Eşit 1300, sapma 2, kapsam eksik 82, fark 160; 1134 dosya C ile tam eşit. koord-r61'e göre kötü 3'ü yeni C testleri (func-4.41, regexp2-10.*, reprepare-1.5.x; R64 kapatır), index 302/302 iyi; backup_ioerr = C. `cargo test` 64 (yeni 5'i kaynak kimliği; R64 kapatır). CLI koord-r61 ile aynı. Ayrıntı `benchmarks/tek-c-yolu/denetim.md`.
- **Koşucu:** `tools/c-ref/` (tek hat).
- **Referans güncellendi (2026-12-07, d26 öncesi):** `bb144c77` → `b5cfd9aa` (33 commit, tablo `docs/YOL_HARITASI.md` F2.12). C ikilileri yeniden derlendi (eskiler `target/sqlite-ref-bb144c77/`). Yeni C tabanı `taban-c` (1544 dosya) ve `c-sql`; eskiler `taban-c-bb144c77`, `c-sql-bb144c77`. `compile_options` değişmedi.
- **Son birleştirme (`1102db8f`, 2026-12-10):** `yetenek` k13 `30ea9fbb` = k9 + paylasim R81, R83, R85, R87, R89, R90, R93 + trunk-denetim R82, R84, R86, R88, R91, R92, R94 (ara haller k10-k12 birleşmedi; `benchmarks/tek-c-yolu/denetim.md`).
  - koord-k13: eşit 1370, sapma 3, kapsam eksik 110, fark 61; **1204 dosya C ile tam eşit**.
  - koord-k12'ye göre iyi 7, kötü 4. Kötülerin hepsi pass, yalnız yineleme sayısı; G/Ç toplamları C'ye yaklaştı.
  - `cargo test` 59. CLI aynı.
  - dbstatus 4.x `bellek-bayt` (kalıcı) olarak kaydedildi.
- **Önceki birleştirme (`64ad2eed`, 2026-12-10):** `yetenek` k9 `90cba1ae` = k8 + R79, R80 (`trunk-denetim` `c4f6f892`) + R77 (`paylasim` `dc842d9d`). koord-k9 (tam Tcl, backup_ioerr tek başına, CLI, cargo; koord-k8'e göre): eşit 1336, sapma 2, kapsam eksik 82, fark 124; **1170 dosya C ile tam eşit**; iyi 17 (recover1, recoverold, autoindex1, avfs, capi3c, dbstatus, e_expr, fallocate, fordelete, fuzzerfault, interrupt2, memdb1, misuse, pendingrace, tkt-f777251dc7a, types, zeroblob); kötü 11, hepsi faultsim toplamı, alt testlerin hepsi geçiyor (fts5fault1/3/6/7/8/A/E/I, fts5tokfail, fts3fault, sysfault; d31 değerlerine döndüler). CLI k8 ile aynı. `cargo test` 61: k8'e göre yeni `interrupted_prepare_…` (R77; `paylasim` `5510116d` düzeltti) ve `private_temporary_attachment_…` (R84'te). Öncesi:
  **`0fc4c3a9` (2026-12-10):** `yetenek` k8 `2121a5a6` = R63-R67, R69 (k2) + R68, R71, R70, R72, R73, R74, R76 (`paylasim`) + R75, R78 (`trunk-denetim`): trunk `01d2ef3c` portları (F2.17), şema kullanım yoklamasının ve başlık yoklamasının kaldırılması (Y-62), `OP_Destroy` `saveAllCursors` (Y-67 kısmen), Y-48 (Tcl `lsort -int`), thread3/mallocH/altermalloc gerilemelerinin düzeltilmesi, dalgalı `p1e_*` testinin yalıtımı. koord-k8 (tam Tcl, backup_ioerr tek başına, CLI, cargo; d31'e göre): eşit 1321, sapma 2, kapsam eksik 82, fark 139; **1155 dosya C ile tam eşit** (d31: 1134); iyi 43 (fts3rnd 139716/139716, swarmvtab*, unionvtabfault, dbpagefault, uri, walroshm, nolock, reprepare, regexp2, func, cksumvfs …); kötü 5: recoverfault/recoverfault2 faultsim toplamı (hepsi geçiyor), dbstatus script-error → 143/145 (iyileşme), e_fts3 bilinen sayı, **autoindex1-113** (R68'den; `paylasim` `7d2fcf52`'de düzeltildi, k9'da girecek). CLI misc005 2 → 1 hata. `cargo test` 59, koord-r61 ile aynı adlar. Öncesi:
  **`9b8682e` (2026-12-09):** `trunk-denetim` R61 `179fbc07`: ilk trunk geçişinin commit denetimi, tur 1 (Y-64, F2.16); 8 eksik trunk değişikliği port edildi. koord-r61 (birleşik hal; tam Tcl, backup_ioerr tek başına, CLI, cargo; koord-r59'a göre): 1137 dosya C ile tam eşit (+6: backup, func7, indexA, indexexpr1, substr, window1); kötüleşen yok; CLI misc001 hatasız, misc004 9 → 7 hata; `cargo test` 59 (d30'a göre yeni yok, iki pencere testi düzeldi). Öncesi:
  **`dee94f9` (2026-12-09):** `yetenek` R59 `cb6d68eb`: test düzeneği komutları (`lassign`, test1.c/test_func.c/test_intarray.c, `-vfs memdb`), port'ta olmayan trunk bd27afc/fa4cadf (bileşik SELECT harmanlaması) ve 27f8ba8 (RANGE 0.0 PRECEDING), bayat EXPLAIN beklentileri yenilendi. koord-r59 (tam Tcl, backup_ioerr tek başına, CLI, cargo; koord-t1'e göre): 1131 dosya C ile tam eşit (+5); winrange, merge1, filectrl, intarray, e_select C ile eşit; fuzz3 2 → 44842, dbpagefault 60 → 131, capi3 242, types3 17; kötüleşen yok; CLI aynı; `cargo test` 61, d30 ile aynı adlar.
  **`060e3b2` (2026-12-09):** `ref-e524460` R58: referans `e524460b` ve 3 trunk portu (F2.15). koord-r58 (yeni referans, 1463 dosya) d30 ile aynı; `cargo test` 61; CLI aynı. Ana ağaç aynı gün yeni referansa geçti.
  **`69f78fe` (2026-12-09):** `yetenek` R55+R56 `b848fd35`: WAL okuma başında tek `sqlite3PagerGet(1)`, okuyucu kilitleri tek `xShmLock` aralığı, unix-excl yığın shm, lockBtree sayfa boyutu uyuşmazlığı, misc7 komutları. koord-r56 (268 ilgili dosya + backup_ioerr + CLI + cargo, eski referans): koord-r51'e göre yeni düşen yok; misc7 1092/1092 geçiyor; walfault/walfault2/pagerfault sayıları blok blok C'ye yaklaştı. Öncesi:
  **`81b239b` (2026-12-09):** `paylasim` R50 `d64e5042`: paylaşımlı önbellek D2 (açılışta BtShared paylaşımı, `cache=shared`, btree.c:2622-2678) ve D3 (tablo kilitleri, OP_TableLock), backup iNext. koord-r50: d29 ile dosya dosya aynı, yalnız pagerfault 2819 → 2824 (`cache=shared` satırları artık paylaşıyor); backup_ioerr disk yükünde zaman aşımı, tek başına 81376/81376. Hemen öncesi `7abc490`: `yetenek` R44-R51 `acd16133` (yetenek tablosu, C'nin gerçek malloc_common.tcl'i, hata yolu düzeltmeleri). koord-r51: eşit 1273 → 1290, tam eşit 1107 → 1124, 79 dosya iyi; kötü 8'in hepsi açıklandı (capi3c/e_fkey/select7/sort2 C'nin alt test sayısına indi; like-14.1/14.2 yük altında 1 ms süre ölçümü, tek başına 158/158; unionvtabfault/windowfault faultsim sayıları; backup_ioerr disk yükü, tek başına 81376/81376). İki dalda `cargo test` 61, CLI d29 ile aynı. Birleşik ağaç d30'da doğrulanacak. Öncekiler: `fb6f01c` `btree-esit` R48, `17c8ad5` `btree-esit` R46, `c1aa9cf` `btree-esit` R45, `18b2a16` `btree-esit` R43, `6a286ff` `modul-sql` R39+R40+R42, `0ad2a3a` `btree-esit` R41, `3015f4a` `btree-esit` R36+R38.
- **Son tam koşu:** koord-k13 (`1102db8f`, 2026-12-10): eşit 1370, fark 61; 1204 dosya C ile tam eşit; `cargo test` 59. Ajanların yeni tabanı: `koord-k13.tsv`, `koord-k13-sql.tsv`, `koord-k13-cargo-fails.txt`. Öncesi: koord-k9 (`64ad2eed`, 2026-12-10): eşit 1336, fark 124; 1170 dosya C ile tam eşit; `cargo test` 61. Ajanların yeni tabanı: `koord-k9.tsv`, `koord-k9-sql.tsv`, `koord-k9-cargo-fails.txt`. Öncesi: koord-k8 (`0fc4c3a9` birleşik hal, referans `01d2ef3c`, 2026-12-10): eşit 1321, sapma 2, kapsam eksik 82, fark 139; 1155 dosya C ile tam eşit; `cargo test` 59. Ajanların yeni tabanı: `target/c-ref-runs/koord-k8.tsv`, `koord-k8-sql.tsv`, `koord-k8-cargo-fails.txt`. Öncesi: koord-r61 (`9b8682e` öncesi birleşik hal = tek-c-yolu + R61, referans `e524460b`, 2026-12-09): eşit 1303, sapma 2, kapsam eksik 82, fark 157; 1137 dosya C ile tam eşit; `cargo test` 59. Ajanların yeni tabanı (`target/c-ref-runs/koord-r61.tsv`, `koord-r61-sql.tsv`, `koord-r61-cargo-fails.txt`). Önceki: koord-r59 (1131), koord-t1 (1126).
- **Son tam denetim:** d30 (2026-12-09). Ham sonuçlar `/home/hakan/github/sqliters-ref/target/c-ref-runs/d30*`.
  - **Kod ve referans:** kod `78bc7039`, kaynak kimliği `3cd28ff`; referans `e524460b` (3.56.0 trunk, 2026-12-08 20:10:26 UTC, fossil `f7d808fe`). Koşu `sqliters-ref` worktree'sinde yapıldı.
  - **Koşu ayarları:** Rust Tcl `TIMEOUT=3000`; backup_ioerr tek başına `TIMEOUT=10800`.
  - **Sonuç:** 1126 dosya C ile tam eşit (d29: 1107). Sınıflar: eşit 1292, bilinçli sapma 2, kapsam eksik 82, fark 168 (d29: 1273/2/84/185).
  - **d29'a göre:** 83 iyi. Kötü 6, hepsi R51 birleştirmesinde açıklandı: capi3c/e_fkey/select7/sort2 C'nin alt test sayılarında; unionvtabfault/windowfault faultsim sayıları.
  - **koord-r51'e göre:** farklar yalnız yeni referansın testleri (sessionnoact 41 = C, json101 295 = C, pcache2 6/7, substr 103/106) ve backup_ioerr (81376 = C).
  - **fuzz4:** UTC 00-02 penceresinde boş çıktı; sonra C ve Rust 9/9.
  - **`cargo test`:** 61, d29 adları.
  - **CLI:** yeni misc005.sql testleri; C 120 ok, Rust 110/2 hata (F2.15).
  - **Ana ağaç:** `sqlite/`, ajanlar `sqlite/test`'i bırakınca `e524460b`'ye geçer.
- **Önceki tam denetim:** d29 (`17c8ad5` kodu = `520238e3`, referans `2da5f515` 3.56.0 değişmedi: `origin/master`'da yeni commit yok, C tabanı d28'inki; 2026-12-08, Rust Tcl `TIMEOUT=3000`): 1107 dosya C ile tam eşit (d28: 1105). Sınıflar: eşit 1273, bilinçli sapma 2, kapsam eksik 84, fark 185 (d28: 1271/2/84/187). d28'e göre 18 iyi (backup_ioerr 81376 = C, fts5interrupt = C, capi3c 291/292, ioerr, misc7, fts5fault*, pagerfault, temptrigfault); kötü 7, hepsi faultsim toplamı (fts5fault4/B/H, rtree3, vacuum3, walfault; hepsi geçiyor) ve fuzzerfault'ta bilinen fuzzer OOM iletisi sınıfından bir alt test. `cargo test` 61 (d28'in 62'sinden sürüm özeti testi düzeldi). CLI: misc001 2 → 1 hata.
- **Önceki tam denetim:** d28 (`ff88254`, referans `2da5f515` 3.56.0, 2026-12-08, Rust Tcl `TIMEOUT=3000`): 1105 dosya C ile tam eşit (d27: 1053). Sınıflar: eşit 1271, bilinçli sapma 2, kapsam eksik 84, fark 187 (d27: 1217/2/81/244). koord-r41 ile dosya dosya aynı. d27'ye göre 65 iyi; "kötü" 12: fts5fault1/3/7/8/A/E/I, pagerfault, tempfault faultsim toplamları (geçici kayıtlar, hepsi geçiyor), savepoint4 3440 ve ioerr3 165 (C'ye yaklaşan/eşit sayılar), fts3rnd zaman aşımı → fail (Y-48, uzun sınırla görünür). `cargo test` 62: d27'nin 63'ünden iki fts5 testi çıktı, sürüm güncellemesinin bozduğu `secure_delete_zeroes_the_gap_of_a_rebuilt_page_as_c_does` eklendi (d0502c4b ile C 3.56'nın dosya özetine çevrildi, geçiyor). CLI betikleri koord-r41 ile aynı (misc001.sql'e trunk'ta bir test eklendi: C 41 ok, Rust 41/2 hata, önceki 2 hata). C tabanı eski referansa göre yalnız rastgele sayı oynaması (fts5fault1/2, crash, rtree3, fts5bigtok).
- **Önceki tam denetim:** d26 (`5414f6e`, referans `b5cfd9aa`): 1019 dosya C ile tam eşit (koord-m8 eski referansla 1026; fark yeni C testleri, `btree-esit`'te kapandı). Sınıflar: eşit 1183, bilinçli sapma 2, kapsam eksik 81, fark 278. `cargo test` 63. Yük altında süreye takılan dosyalar tek başına tabanla aynı; gerçek yavaşlık fts5aj (Y-41) ve rtreedoc3 (Y-36). Ayrıntı: `benchmarks/tek-c-yolu/denetim.md`. Birleşik ağacın tam koşusu koord-m10 sürüyor.
- **Son tam koşu:** rd2 (`86e0eb4` öncesi çalışma ağacı, Y-09): 878 dosya C ile tam eşit, rd1/d18 ile dosya dosya aynı; CLI betikleri d17 ile aynı; `cargo test` 68 başarısızlık (Y-01'in hata dönen collation testleri dahil). Ham sonuçlar `target/c-ref-runs/rd2*`.
- **Son tek yol denetimi:** d18 (`f43aeec`, motorun derleyicisi ve yürütücüsü silindikten sonra): 878 dosya C ile tam eşit; `cargo test` 55 başarısızlık (9 yeni, hepsi Y-01'in hata dönen collation'ı); CLI misc002'de pragma tablosu düzeltildi. Ayrıntı `benchmarks/tek-c-yolu/denetim.md`'de.
- **Son iki hatlı denetim:** b38 (`deae7f7`, 2026-12-02). İki hatlı eski düzenekle yapıldı; ayrıntısı `target/perf-work/f2a7b86-c-esligi.cSEJFQ/KAYIT.md`'de. Tek yol tabanı: `benchmarks/tek-c-yolu/taban.md` (2026-12-02; C yolu 788/1367 dosya C ile tam eşit).

## Yapılanlar

### 2026-12-02 — yön değişikliği ve zemin
- Kullanıcı kararı: OFF (motor) hattı kaldırılacak, yalnız C portu kalacak. "ON hattı" terimi kalkacak. C'nin son trunk yamaları alınıp iş baştan başlayacak. C'nin bütün özellikleri Cargo feature'larıyla eklenebilir olacak. İleri sürüm/yol haritası işleri plana dahil edilecek.
- `tek-c-yolu` dalı açıldı.
- C trunk klonlandı (`sqlite/`, git). 3.54.1 kopyası `target/upstream/sqlite-3.54.1/`'e taşındı.
- `tcl8.6-dev` kuruldu. testfixture (`--all --debug --memsys5`), `sqlite3_ext`, `sqlite3`, `sqlite3_analyzer` trunk'tan derlendi. Eski ikililer `target/sqlite-ref-3.54.1/`'e taşındı.
- Belgeler yazıldı: `AGENTS.md`, `CLAUDE.md`, `docs/YOL_HARITASI.md`, `docs/DURUM.md`, `docs/OZELLIKLER.md`, `docs/ACIK_MADDELER.md`, `docs/REFERANS_C.md`, `docs/ILERI_SURUM.md`.

### 2026-11-08 → 2026-12-02 — özet (önceki dallar)
- 2026-11-08: motor yürütücüsü (OFF) ile 7 fazlı port. Plan `implementation_plan.md`'de (yerel, v16).
- 2026-11-12 → 11-16: performans dalları (`performans-A*`), bedelli hizalamalar (H1–H7: dengeleme, DML stratejisi, R-Tree ve FTS5 portları, sayfa önbelleği). C kod üreteci + VDBE portu başladı (`performans-A-vdbe`, V1–V6, M1–M3).
- 2026-11-26 → 12-02: `c-esligi-acik-maddeler` dalında iki hatlı C eşliği. Denetimler b11–b38; son commit `775194a`.

## Sıradaki iş

1. **Motoru kaldırma (Faz 1, kullanıcı önerisi 2026-12-03).** `SQLITERS_NO_ENGINE=1` motorda çalışan her adımı hataya çeviriyor (c3a0db0). Durum (ne2 ve sonrası):
   - P-01 tamam (33f2585): üretecin şema nesneleri C'deki gibi kalıcı; stat1, Explain ve `table_list` düşüşleri kalktı (f469730), C-33 kapandı. "Yüklenemeyen şema metni" düşüşü de kalktı (7cea26d7): C'nin kendi hatasıyla biten satırın nesnesi şemada kalıyor; gencol1 C ile eşit, corruptC'de motor adımı yok. Sayılan deyim düşüşü kalmadı (d17 ile doğrulanacak). Sıradaki temizlik: yalnız taze yüklemede okunan taklitlerin (`c_stat_*`, `tbl_hash_log` tekrarı, `created_since_load`, `maybe_reanalyze_tables`, `rowest_clamped*`) silinmesi; `CollationRegistry::has_application_collation` artık kullanılmıyor.
   - Sayılmayan iç kullanımlar (F1.10): modüllerin SQL'i büyük ölçüde makinede (4a338b3, ee281b5); dbstat'ın uydurma pragması kalktı (a3552cc). SQLITE_SCHEMA sonrası yeniden hazırlama (2d3440b9) ve hazırlaması başarısız modül deyimi + `PRAGMA database_list` (b64ec33b) da makinede; vtab/rtree/fts5 setinde motorda modül deyimi kalmadı. Kalan: `shadow_*_direct` doğrudan btree erişimleri (C'de modülün kalıcı deyimleri ve `sqlite3_blob_*`), CREATE VIRTUAL TABLE'ın xCreate yolu, VACUUM'un yeniden kurulumu.
   - F1.2 (hazırlama = C hazırlaması): çekirdek her hazırlamada motorun derleyicisini (`compile_parsed_stmt`: doğrulama, yetkilendirici yürüyüşü, eski VM programı) hâlâ koşuyor; C'nin programı olduğunda yalnız AST'den gelen bilgiler (`read_artifacts`/`write_artifacts`) yeterli. `compile_in_session`'ın sırası değişmeli: önce C'nin programı, motor derlemesi yalnız C'nin "desteklemiyor" dediği yerde.
     - Yazmalar tamam (35de1bb): C'nin programı varken motor derlemesi yok.
     - SELECT'ler de tamam (9eb2ee04): motor derlemesinin hatasının yaptığı bayat şema yeniden denetimi artık C'deki gibi hazırlamanın kendi hatasından (`schemaIsValid` → yeniden hazırlama). Tam koşu f12b: 877 dosya, p01c ile birebir aynı.
     - PRAGMA, ATTACH/DETACH, VACUUM ve C'nin listelediği EXPLAIN de tamam (c3ecfff); yeniden hazırlama yolu da aynı (3940305). 250 dosyalık örnekte derleyiciye ulaşan deyim kalmadı; 768 dosyalık sette 1 (bir ALTER TABLE).
     - ne5: derleyiciye ulaşan yalnız 2 deyim kaldı (eponim tablo bağlama, 1e531a3 ile kalktı). Derleyici silindi (bu commit): `compile_parsed_stmt` yerine "not ported: <tür>" hatası; eski VM programı (`compiled_vdbe`, `compiled_fast_read`, `try_fast_*`, `RunningExec::Vdbe`), `fast_read.rs` tamamen, `compiler.rs`/`driver.rs`/`engine.rs`/`window.rs`'in kullanılmayan kısmı (~18 bin satır). Tam koşu del1: 878 dosya C ile eşit; `cargo test`'te açığa çıkan 13 boşluğun 7'si kapandı (b83b098 yerleşik collation değişikliği, 39ec676 test fonksiyonları, c6abf6f mutasyon izi), 6'sı C karşılığı olmayan hata dönen collation (Y-01). `cargo test` yeniden 52.
     - F1.12 b tamam: makine anahtarı (`exec_switch_on`/`ForceMachine`, 3a5b792) ve motorun deyim yürütücüsü silindi (bu commit): C'nin programı olmayan adım "not ported" hatası veriyor; modüllerin çok deyimli SQL'i de makinede. engine.rs 62 → 35 bin, compiler.rs 9.5 → 4.8 bin satır; alter_cons.rs gitti. Tam koşu del2: 878 dosya, del1 ile aynı.
     - Kalan motor kodu (~35 bin satır engine.rs + compiler.rs 4.8 bin): vdbe_host'un özel program seçim kuralları (`custom_sort_read_program`, `ReadRule` dizisi …) ve onların karar taklitleri, VACUUM'un yeniden kurulumu (`run_vacuum`), `shadow_*_direct`, CREATE VIRTUAL TABLE'ın xCreate yolu (`vtab_call_create`), ATTACH/DETACH fonksiyonları, savepoint/commit yardımcıları. Sıradaki: bu kuralların kaldırılıp her okumada doğrudan C'nin programının kullanılması (`c_machine_of` → tek `c_prepare`).
   - Adım yolundaki `try_fast_*` kısayolları yalnız motor programı olan deyimlerde çalışıyor; düşüşler bitince silinir.
   - Her grup kapanınca motor kodu aynı commit'te silinir; sonunda engine.rs/compiler.rs/fast_read.rs (84 bin satır) kalkar. Her adımdan sonra `SQLITERS_NO_ENGINE=1` ile ilgili dosyalar, 5–9 adımda bir tam ne koşusu.
2. **ALTER'ın 5. adımı: motorun ALTER'ının silinmesi** (`exec_alter_*`, yaklaşık 3000 satır).
   - C-01 ve F1.6 tarafı tamam: VRename 40f62fa, check_type 4cbb779, yetkilendirici 902ff46 / 48cbbb8 / cdf125e.
   - Ama yazma deyimleri bir düşüşte hâlâ motora gidiyor, ALTER da dahil: mutasyon izi (`set_mutation_trace_enabled`, C'de yok). "UTF-16 veritabanında uygulama collation'ı" düşüşü fb0a5775 ile kalktı.
   - Silmeden önce bunlar kapanmalı. Yol sayacında "AlterTable" kalmamalı.
3. **C-01'in kalanı (`docs/ACIK_MADDELER.md` C-01).**
   - Tamamlananlar:
     - `OP_SqlExec` bütün P1 değerleriyle (6db3cb4, 964a419);
     - pragma tabloları (0d95489, 07c0e07; deyim metni C'nin `=%Q` biçiminde, 89f2991);
     - check_type ve VRename;
     - iç içe trace/profile (89f2991);
     - `sqlite3AnalysisLoad`'ın stat1 SELECT'i (492b6a2).
   - Kalanlar:
     - VACUUM'un `execSql`'i. Büyük iş: `sqlite3BtreeCopyFile` için backup çekirdeğinin iki btree üzerinde çalışabilmesi gerekiyor.
     - Modüllerin gölge tablo deyimleri. Hâlâ motorun iç SQL yolundan koşuyorlar.
     - Pragma tablosunda SQLITE_SCHEMA sonrası yeniden hazırlama.
4. **F1.6'nın kalanı.** Codegen'in desteklemediği deyimlerde motorun yürüyüşü (`driver.rs`) ve `FunctionListAuthorization` taklidi yalnız o durumlarda çalışıyor. Motor kalkınca bunlar da kalkar.
5. **Diğer kalanlar** (sayaç `target/c-ref-runs/d9-routes.md`; deyim örnekleri `SQLITERS_ROUTE_SQL=1` ile):
   - Hata senaryolarındaki "not routed" SELECT/INSERT/UPDATE/DELETE: corrupt*, ioerr*, intckbusy. Nedeni: okuma işlemi VM'den önce çekirdekte açılıyor (F1.12).
   - `lock_status` ve hata ayıklama pragmaları. `SQLITE_DEBUG`/`SQLITE_TEST` için bir Cargo feature gerekiyor (Faz 3).
   - Imposter tabloları (C-30), "virtual table the engine cannot connect", "removed sqlite_stat1 rows".
6. **Ölçüm.**
   - Tam denetim 5–9 adımda bir. Denetim sırasında makinede başka ağır iş koşulmaz; o sırada geliştirme ayrı worktree'de `nice -n 19`, `-j 4` ve `JOBS=3` ile yapılır.
   - Uzun koşulardan önce `tools/c-ref/freeze.sh <etiket>`.
7. **Workspace testleri:** d12 listesi `target/c-ref-runs/d12-cargo-fails.txt` (79; 20'si sonradan kapandı, iki beklenti 8902440'ta güncellendi). Bilinen kalıcılar: `defensive_default`, `dml_tests::upsert_returning`, `explain_tests::explain_equals_c`.
8. **Port edilmemiş trunk farkları** (`docs/YOL_HARITASI.md` F2 listesi). Kalan: shell.c.in'in küçük kalanı (F2.5) ve listede işaretsiz dosyalar. Tamamlanan bu oturumda: LIKE (8693e4b), AtoF "Inf" (0207ac0), fkey.c (d363875), insert/update/delete (98a5ccf), 83a2765 (85fbec4), dbad999 (9189dac), gencol (4fb6b95), regexp (33b5c73), decimal (f5263c1), date.c (34e6193), F2.5 kabuk (3374f95).
9. **CLI betik testleri (K-06):** `tools/c-ref/run-sql.sh`. f34906a'da misc002 ve misc005 hatasız; misc001 6, misc003 1, misc004 20 hata. Kalanlar:
   - misc001 110/120 `.testctrl fp_digits` → C-46; 400–420 `.recover`/`.safe` (K-01, f78c5af);
   - misc003 1990, misc004 211/230: `tryeval()` deyimin içinden SQL çalıştırıyor → C-01;
   - misc004 1210–1223: TEXT'te ham bayt (C-47); 1300–1396: aynı blok + SQLITE_TOOBIG (8abc8ee9f75e296a) incelenmedi;
   - misc004 2000–2004: kabukta percentile/median yok (`configure-cli` profili); 2100/2110: paylaşımlı önbellek kilitleri (C-49).
   - C kabuğuyla koşulan test sayısı farkı `configure-cli` profilinin eksik özelliklerinden (OZELLIKLER.md).

## Etkin ajanlar

Koordinasyon kuralları `AGENTS.md` → "Çalışma düzeni ve kararlar" bölümündedir. Her satır bir alt ajanın worktree'sini, dalını, işini ve devir notunu gösterir. Koordinatör ajan başlatınca ya da birleştirince günceller.

Worktree temizliği (kullanıcı isteği, 2026-12-07): dalı `tek-c-yolu`'na tamamen birleşmiş, boştaki `sqliters-f25`, `sqliters-fts3`, `sqliters-json` (`c45-json`), `sqliters-recover` (`k01-recover`) kaldırıldı (~246G). Dallar duruyor; iş verilince worktree `git worktree add` ile yeniden açılır ve `sqlite`, `target/sqlite-ref` ana ağaca bağlanır.

| Worktree | Dal | İş | Devir notu | Durum (2026-12-07 akşam) |
|---|---|---|---|---|
| `/home/hakan/github/sqliters` | `tek-c-yolu` | Birleştirme dalı; tam denetimler (`d<N>`) | — | koordinatör |
| (worktree kaldırıldı, bekliyor) | `f25-kabuk` | Ertelenen: `c_v1_expired_before_run`, journal_mode V1 bloğu, C-32. Y-13 işi `y13` dalında sürüyor | `docs/devir/f25-kabuk.md` | R19'un S1/S2 commit'leri `y13` üzerinden birleşti (`61d370e`) |
| `/home/hakan/github/sqliters-sc` | `paylasim` | **R98 (46. tur, 2026-12-10'dan beri çalışıyor):** ATTACH sonrası şema önbelleği kaybı (ioerr-5, Y-72), `c_loaded`/`schema.loaded` çiftinin tek C bayrağına inmesi (`DB_SchemaLoaded`), eski katalog ad aramaları (metrik 162), Y-73 kapsamı, sharedA-2.4; taban `e27f1608` | `docs/devir/btree-esit.md` (46. tur) | R96 bitti (`e27f1608`, birleşmedi): enc-11.2 (UTF-16 harmanlamaya UTF-8 değer C'nin `READ_UTF8` çevirisiyle) → enc 116/116; ATTACH şemayı C sırasıyla tek VM okumasıyla yüklüyor (eski okuma ve `z_file` ayrımı silindi); `c_loaded`/`schema.loaded` eşitlendi (R93'ün düşürdüğü 8 dosya geçiyor). Metrik 165 → 162. |
| `/home/hakan/github/sqliters-wt` | `yetenek` | (ajan yok) k13 (`30ea9fbb`) `tek-c-yolu`'na birleşti (`1102db8f`). Sıradaki birleşik hal k14 = k13 + R95/R97 (trunk-denetim) + R96/R98 (paylasim). | — | — |
| `/home/hakan/github/sqliters-ref` | `trunk-denetim` | **R99 (18. tur, 2026-12-10'dan beri çalışıyor, taban `6c4cd449` = R97 `27344549` + k13):** (A) F2.18 referans yenileme trunk `01d2ef3c` → `28836e0` (6 commit: sum() 128 bit, reverse_unordered_selects/SF_OrderByReqd, CLI `.parameter` ve `.help`, vec1, MSVC); C ikilileri ve C tabanı bu worktree'de (`target/koord/ref32.sh`); (B) `sqlite3_randomness` tüketim noktalarının C ile eşlenmesi (tempfault 172, pagerfault 233); (C) R97 kalanları. R97 bitti: incrvacuum_ioerr ve windowfault bellek dışı adları C ile eşit; k13'e girmedi. | `docs/devir/trunk-denetim.md` | — |
| (worktree kaldırıldı, bekliyor) | `uzanti` | Kalan: swarmvtab, Y-34 sonrası avfs 3.x, FTS3 kuyruğu | `docs/devir/uzanti.md` | R11, R14, R16 birleştirildi (`5854b7d`): GEOPOLY, carray ve bütçe noktaları, Y-31, fts5corrupt5-14.1, Y-21, appendvfs. Bütün Tcl dosyalarıyla doğrulama koord-m8'de |
| (bekliyor) | `fts3` | FTS3/FTS4: fts3corrupt4, fts3misc-7.1, `register_fs_module` (fts4content 10), artımlı doclist, fts3.test `slave_test_file` | `docs/devir/fts3.md` | 4. tur bitti ve birleştirildi (488c9e3, 4f2b456: Cargo feature'ları, ertelenmiş belirteçler, `fts3_tokenizer()`, `sqlite3_drop_modules`, iç içe deyim izi) |
| (sqliters-wt, bekliyor) | `ajan-tcl` | testfixture: spellfix, unionvtab/swarmvtab, appendvfs/cksumvfs/carray, nolock, pager1-32.1 (`dbFileSize`), pager1-44.3 | `docs/devir/ajan-tcl.md` | 4. tur bitti (e18d7bd: Y-12 artığı, quota, fuzzer, fileio, `-mxpathname`); koordinatör doğrulamasında, d21'den sonra birleştirilecek |
| (sqliters-wt, bekliyor) | `bellek-butce` | Bellek bütçesi (R+): `bind_text`/`bind_blob` NOMEM'i, PmaReader kuyruğu, kullanıcı aggregate bağlamı, faultsim toplamlarının yeniden ölçümü | `docs/devir/bellek-butce.md` | 3. tur birleştirildi (3f5cd52); yuva boşalınca devam |

## Verilen kararlar

- **Y-13, aynı bağlantıda iç içe deyim: A+B (kullanıcı, 2026-12-07).** Tasarım notu `docs/tasarim/y13-yeniden-giris.md` §4:
  - bağlam pager→btree→vdbe zincirinde açık parametre olarak taşınır;
  - `ConnectionInner`/`DatabaseSet` çağıranın tuttuğu parça ile geri çağrıya verilebilen parça olarak bölünür.
  - Geri çağrının kendi çağıranının pager'ına dokunması tanımlı bir hata olur; C'de bu durum zaten güvenilir değil.
  - Bu kısıt yalnız pager'ın kendi G/Ç'si sırasındaki geri çağrı (VFS, tasarım notu §1 madde 1) içindir. VDBE düzeyindeki geri çağrılarda (uygulama işlevi, sanal tablo, preupdate hook) iç deyim C'deki gibi aynı veritabanını, taranan tabloyu bile kullanabilir (misc8-2.1). Sınırları C'nin kendi denetimleri çizer: `nVdbeRead`/`nVdbeWrite` sayaçları (vdbeapi.c:892-894), OP_Destroy "database table is locked" (vdbe.c:7199), OP_Savepoint/OP_AutoCommit "SQL statements in progress", "cannot change the schema while another statement is being prepared" (vdbe.c:9737).
  - Reddedilenler: C (`RefCell` ile içsel değişkenlik) ve D (ertelenmiş yürütme).
  - Uygulama, notun adım planıyla çekirdek hattında, R17'nin turundan sonra (aynı dosyalara dokunuyor).
  - **Kapalı envanter (R18, 2026-12-07, kullanıcının istediği tam değerlendirme):** `docs/tasarim/y13-yeniden-giris.md` ve `docs/tasarim/y13-testler.tsv`.
    - 26 C geri çağrı ailesi; C ve Rust testfixture'la 192 durumluk matris, 128'inde fark var; 53 test satırı.
    - Kapsam: C'nin bütün geri çağrıları. Commit, rollback, update, preupdate, progress, authorizer, busy, trace, profile kancaları ve harmanlama da içeride.
    - Kapalı listede şunlar da var:
      - iş parçacığı girişinde C gibi bekleme (Y-35);
      - hazırlama sürerken şema değişikliğini reddeden `db->pParse` karşılığı;
      - VM başına deyim işlemi (`iStatement`, tkt3718);
      - başka iş parçacığında düşen deyimin kuyruğa atılması yerine C gibi beklenmesi.
    - Tanımsız (kapsam dışı) yalnız üç durum. Port üçünde de tanımlı davranır:
      - U1: preupdate kancasında DML (C'de assert);
      - U2: NOMUTEX/tek iş parçacığı kipinde eşzamanlı kullanım; port seri çalıştırır;
      - U3: VFS geri çağrısının kendi pager'ına dokunması.
    - Açık kalan iki C deneyi S3'te yapılacak: aynı deyimi geri çağrıdan yeniden adımlamak (U4) ve hook-5.2.1.
    - Adımlar S1-S6: iş parçacığı girişi, bağlam bölünmesi, VDBE kancaları, VFS, modül `xSavepoint`, session.
  - **Engellediği işler (2026-12-05, S1 bulgusu ile genişledi):**
    - session uzantısının kaydı (43 dosya). C, preupdate hook'un içinden aynı bağlantıda `PRAGMA table_xinfo` çalıştırır (sqlite3session.c `sessionTableInfo`). Tablo bilgisini hook'a başka yoldan taşımak taklit olur, kabul edilmedi.
    - bind2-1.2 ve hook'un 5 alt testi: geri çağrı içinde `prepare`.
    - eval, `x_sqlite_exec`, progress, vtab1-23.3.1, tkt3718.

- **Y-13 kapsam kararları (koordinatör, 2026-12-07; kullanıcının "tanımsız = C'nin kendi sonucu tanımsız ve hiçbir test ona dayanmıyor" ölçütünün uygulaması):**
  - **U4, busy handler içinde bağlantıyı değiştiren eylem: tanımsız.** sqlite.h.in:3089-3092 "not reentrant … undefined behavior"; test yok; çağrı pager'ın kilit döngüsünden gelir. Port tanımlı hata verir.
  - **Harmanlama `xCmp`: kapsam içinde.** C belgesinde yasak yok, C deneyinde 12 işlemin hepsi tanımlı. Yerleşik BINARY/NOCASE/RTRIM hızlı yolda kalır.
  - **U6, `xCmp` içinde aranan b-ağacına iç içe yazma: tanımsız.** C hata vermiyor, indeks bozuluyor (`integrity_check` "wrong # of entries in index"). Okuma ve başka tabloya yazma C gibi.
  - **U5, çalışan deyimi kendi geri çağrısından yeniden adımlamak, sıfırlamak ya da sonlandırmak: tanımsız.** sqlite.h.in:5866-5869 sıfırlama/sonlandırmayı yasaklar; yeniden adımlamada C, iç çağrının değiştirdiği yazmaçlarla devam eder.
  - **Tek iç içe SQL mekanizması:** C'de yalnız aynı bağlantıda normal prepare/step var (R21'de birleşti).
  - **Kendini değiştiren kanca:** süren çağrı eski kancayla biter (C çağrı için eski işaretçiyi tutar).
  - **S3b onaylandı:** hazırlama bağlantıyı ödünç verir (yetkilendirici, xBestIndex, xConnect).
  - **Yeni worktree `y13`:** R19'un `f25` worktree'si süren bir Tcl koşusuna bağlıydı; iş aynı commit'ten açılan `y13` dalında sürdü.
- **U7 ve Y-44 (koordinatör, 2026-12-07; aynı ölçüt):**
  - **U7, sıralayıcının yardımcı iş parçacığında çalışan uygulama harmanlamasından iç içe SQL: tanımsız.** C'de ana iş parçacığı yardımcıları beklerken `db->mutex`'i tutar (vdbesort.c `vdbeSorterJoinThread`); yardımcıdaki iç SQL serileştirilmiş kipte bu kilitte bekler (karşılıklı kilitlenme), NOMUTEX'te yarışır. Test yok. C deneyiyle kanıtlanacak; port tanımlı hata verir. Ana iş parçacığında C gibi.
  - **Y-44 çok geçişli hazırlama açık iş:** C tek geçişle hazırlar; yoklama geçişinin kararları C'deki yerlerine taşınır.
- **d28 bitti (2026-12-08):** sonuç "Son tam denetim" satırında.
- **d28 başladı (2026-12-08):** referans `2da5f515` (3.56.0; ff882549 sürüm dizeleri), tek-c-yolu `ff882549`; Rust Tcl `TIMEOUT=3000`. R42 ve R43 d28 sürerken güncel referansla başladı.
- **d28 zamanlaması (koordinatör, 2026-12-08):** d27'den bu yana kapanan açıklar 5'i geçti (S4/walvfs, Y-44, session R33-R35, Y-47, Y-45'in kökü, on FTS5 dosyası, ioerr3). Referans `sqlite/test`'i kullanan ajan varken güncellenemez: R40 ve R41 bitince yeni ajan başlatılmadan referans `origin/master`'a güncellenir, C tabanı yeniden koşulur ve d28 başlar; yeni ajanlar d28 sürerken güncel referansla başlar.
- **d27 zamanlaması (koordinatör, 2026-12-07):** d26'dan bu yana kapanan açık sayısı 5'i geçti (R25 bestindex, Y-36, Y-41, Y-42, misc003, WAL kancası, çökme VFS'i, harmanlama yeniden girişi). Referans güncellemesi `sqlite/test`'i kullanan ajan varken yapılamadığı için R30 ve R31 bitince yeni ajan başlatılmadan referans güncellenir ve d27 koşulur; yeni ajanlar güncel referansla d27 sürerken başlar.
- **Dev profili (koordinatör, 2026-12-07):** yalnız `sqliters-tcltest` dev profilinde opt-level 3 (R26). Bütün çalışma alanında opt-level 1 (fts5aj'de 4 kat hız) derleme süresini her ajan için uzattığı ve C eşliğini etkilemediği için şimdilik yapılmıyor; Faz 7'de yeniden bakılacak.
- **Uzunluk sınırı bandının kanıtı kabul edildi (koordinatör, 2026-12-07):** C ayırıcı modeli (lookaside 128/1200, mem1.c `ROUND8`) geçici olarak takılınca bütün ölçüm ailelerinde fark 0; modelsiz kalan farklar tam olarak modelin kaldırdıkları. Port'ta ayırıcıya bağlı tek nokta `StrAccum::enlarge`'daki `nAlloc` (`docs/tasarim/uzunluk-siniri.md` §9).
- **Uzunluk sınırı: yeni sapma türü `limit-uzunluk-ayirici` (kullanıcı, 2026-12-07).** `SQLITE_LIMIT_LENGTH` sınırında C'nin kararı ayırıcının gerçek blok boyutuna bağlı. Port bu bandı taklit etmez (hayalet bayt yasak).
  - C kuralının ayırıcıdan bağımsız kısmı yine port edilir: tek eklemede `N+1>mxAlloc`, `json_group_object`'in sınırda NULL dönmesi (Y-29).
  - Tanım: `docs/SAPMALAR.md`, `AGENTS.md`.

- **utf16align-1.2: yeni sapma türü `bellek-adres` (kullanıcı, 2026-12-07).** Test C'nin bellek adresine bakıyor. Kalıcı kayıt: `tools/c-ref/sapmalar.tsv`, `docs/SAPMALAR.md`.

- **Y-19, sanal tablo arayüzünde metin değerleri (koordinatör, 2026-12-05):** ajan U1 "kullanıcı kararı" istedi. Karar C'den çıkıyor: C'de `sqlite3_value` metni ham baytlarla taşır, xUpdate/xFilter/xColumn/sqlite3_result_text geçersiz UTF-8'i de olduğu gibi iletir. Dosya baytlarının C ile aynı olması da zorunlu. Port'ta VDBE'nin `RuntimeValue`'su ham baytları zaten taşıyor; sanal tablo arayüzü değerleri aynı yoldan (ham baytlı metin) taşır. `Value::Text`'in `String` olması modül sınırında bayt kaybettirmemeli. Uygulama biçimi C'ye en yakın ve en dar değişiklik olacak şekilde ajanca seçilir.

- **FTS3 yardımcı fonksiyonları (koordinatör, 2026-12-05):** ajan F1 "çekirdeğe FTS5 benzeri dağıtım" için kullanıcı kararı istedi. Karar C'den çıkıyor, kullanıcıya gerek yok: C'de imleç gizli sütundan `sqlite3_result_pointer(…, "fts3cursor")` ile verilir, `xFindFunction` ile aşırı yüklenen fonksiyon onu `sqlite3_value_pointer` ile alır. Port'ta türlü işaretçi değeri (`RuntimePointer`) ve `find_function` zaten var. Yalnız `xColumn`'un işaretçi döndürebilmesi eklenir; FTS'ye özgü çekirdek dağıtımı eklenmez. (son)

- **2026-12-05, bellek ve kaynak güvenceleri: "R+".** Rust'a özgü bellek bütçesi (`try_reserve`, RAII payları, gerçek baytlar, soft/hard sınır), bütçeli noktalar C'nin ayırma yerlerine hizalı. Önceki (b) kararının yerine geçer. Ayrıntı `AGENTS.md` → "Bellek ve kaynak güvenceleri" ve "Bilinçli sapmalar".
  - Etkilenen testler: 22 `malloc*.test`, `do_faultsim_test` kullanan 116 dosya, capi3/memsubsys/mutex/dbstatus/shrink/pcache2 …
  - Tasarım gereği C'den farklı kalan testler `docs/SAPMALAR.md` ve `tools/c-ref/sapmalar.tsv`'de işaretlenir. Tanıma uymayan her fark kodlama hatası olarak incelenir.
  - Güvencelerin C düzeyine çıkarılması uygulama tam çalıştıktan sonraya bırakıldı: Faz G (`docs/YOL_HARITASI.md`).
  - Hat, ilk boşalan ajan yuvasında başlar.

## Karar bekleyen konular

- **Sıradaki görüşme (Faz U):** Tam C eşliği sağlanınca SQLite hata, şikâyet ve istek listesi ile ön rapor hazırlanır ve kullanıcıyla görüşülmek üzere sıraya konur. Kullanıcı kararı 2026-12-02: o noktaya kadar iş durmadan sürer.

- **Y-67 ikinci denemede kapanmadı (2026-12-10, AGENTS.md "ikinci denemede kapanmayan açık"):** sayfa başına paylaşılan `MemPage` (`intKey`/`leaf`/`nCell`) ve eski hevesli ayrıştırma yolları. R75 kökü kısmen kapattı (`OP_Destroy` `saveAllCursors`); R80 62 ölü public fonksiyonu ve yardımcılarını sildi (-1964 satır). Engel: BtShared'de yalnız `tests/` altındaki ~100 çağrının kullandığı paralel bir eski gerçekleme (`insert_table`, `delete_*`, `scan_table`, `vc_*` VCursor, `BalCursor` tabanlı `insert.rs`, `ParsedPage::parse`) duruyor; önce bunların `bc_*` üstünde ince sarmalayıcılara çevrilmesi (btree'de `IdxKeyCompare`), sonra paylaşılan MemPage gerekiyor. Üretim yolu zaten C'nin `BtCursor`'u; açık davranış farkı ölçülmedi (corruptH 9/9). Koordinatörün önerisi: üçüncü denemeyi ayrı, dar kapsamlı iki tura bölmek (1: test sarmalayıcıları ve eski yolların silinmesi; 2: paylaşılan MemPage); sıranın sonunda kalır, iş durmaz.

Kullanıcı konuları teker teker konuşmak istiyor. Açık kararlar:

- **Mutex katmanı ve alternatif pcache (R73, 2026-12-10).** mutex1/mutex2 C'nin `sqlite3_mutex_methods` katmanını (SQLITE_CONFIG_MUTEX) ve test_mutex.c'nin mutex türü başına giriş sayaçlarını, tkt2565 test_pcache.c'nin alternatif sayfa önbelleğini (SQLITE_CONFIG_PCACHE2, `sqlite3_pcache_methods2`) ister; port'ta ikisi de yok. Öneri (koordinatör): ikisi de C'nin genel API'si olduğu için port edilir; mutex yöntemleri, bellek bütçesindeki R+ kararı gibi C'nin `sqlite3_mutex_enter` noktalarında çağrılır (Rust'ın kendi eşzamanlılığı ayrıca durur), sayaç uydurulmaz, noktası tutmayan fark `bellek-sayi` benzeri bilinçli sapma olur; bu yeni bir sapma türü (`mutex-sayi`) demektir ve kullanıcı kararı gerektirir. Karar gelene kadar pcache2 portu (karar gerektirmeyen kısım) sıraya alınabilir.
- `ICU`, `MEMSYS3/5`, `LOAD_EXTENSION` için yaklaşım (`docs/OZELLIKLER.md`, "karar" satırları).
- `simd`/`asm` performans izleri (`docs/ILERI_SURUM.md` §D): yalnız yaprak crate'te `core::arch` izni.
- PGO için `llvm-tools` kurulumu.
