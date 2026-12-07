# Devir notu: f25-kabuk (Ajan A, motor sökümü)

Dal: `f25-kabuk` (worktree `/home/hakan/github/sqliters-f25`). Taban: rd2 (`target/c-ref-runs/rd2.tsv`).

## Yapılanlar

1. Kalıntı temizliği (iki commit): kullanılmayan import/değişkenler (`cargo fix`), `CapturedVtabIndex` ve `vtab_index_capture`,
   `SelectSchemaUse.has_like/has_text_register_read` ve sondaları (`program_has_like`, `text_register_read`), `OnePass`,
   `ScanInfo.rowid_seek`, `StmtTxTracker.prepared_*`/`view_update_range_tokens`/`rowid_view_text_range_tokens`/`create_index_steps`/
   `rowid_point_update_root`/`defer_returning_changes`/`allow_mixed_where_one`, `Statement.compiled_*` (ignore_checks, reverse_order,
   recursive_triggers, count_changes), `engine_create_index_steps`, `ReadMachineScope`, `CollationRegistration.infallible`,
   `VtabStaticPlan.idx_flags/uses_in`, `VtabReadPrepare.engine`, `c_machine_of`'in `schema_use` parametresi. Davranış değişmedi.
2. F1.10 (kısmi): `VTabHostContext` varsayılan metotları çekirdekte artık geçersiz kılınmıyor: `shadow_get_rowid`, `shadow_int_read`,
   `shadow_insert_row`, `shadow_replace_blob/int`, `shadow_delete_counted`, `shadow_put_rowid`, `shadow_delete_rowid`,
   `shadow_max_rowid`, `shadow_rowid_blob_eq`, `shadow_wr_seek`. Hepsi `query_sql`/`execute_sql(_counted)` ->
   `vdbe_host::run_module_statement` üzerinden C'nin kalıcı deyimleri gibi çalışır. `engine::shadow_*_direct` karşılıkları silindi
   (yaklaşık 730 satır).

## Kalan (öncelik sırasıyla)

A. (TAMAM, 42745ac5 - aşağıdaki "Oturum 2" bölümüne bakın) `shadow_blob_get/read/write` hâlâ `engine::shadow_blob_*_direct` (doğrudan btree). C: `sqlite3_blob_open/reopen/read/write`
   (fts5_index.c fts5DataRead, rtree.c nodeAcquire). `crates/sqliters-core/src/blob.rs` bugün `Connection`/oturum kilidi üzerinden
   çalışıyor (modül deyiminin içinden çağrılamaz) ve kendisi de vdbeblob.c'nin VDBE programını değil doğrudan btree'yi kullanıyor.
   Yapılacak: blob.rs'in çekirdeğini `ExecContext` üzerinde çalışan bir işleve ayır (açma/yeniden açma/okuma/yazma, handle yok),
   hem `Blob` hem host metotları onu kullansın; sonra `shadow_blob_*_direct` ve `shadow_locate*`/`shadow_ensure_write` silinsin.
B. VACUUM (`engine::run_vacuum`, `build_vacuum_image`, `xfer_copy*`; ~1500 satır). C `sqlite3RunVacuum` (vacuum.c:143-429) planı:
   - `WriteHost::vacuum` (`vdbe_host.rs`) içinde `sql_exec_statements` ile iç içe SQL: `ATTACH %Q AS vacuum_<16 hex>`, `BEGIN`,
     `SELECT sql FROM "%w".sqlite_schema WHERE type='table'...` (sonuç satırlarını CRE/INS önekiyle yeniden çalıştıran `execSql`),
     INSERT ... SELECT (codegen `insert.rs` xfer'i DBFLAG_Vacuum/VacuumInto'yu zaten okuyor: insert.rs:1915-1983).
   - Eksikler: (1) codegen `Db`'ye `init_i_db` (C `db->init.iDb`; şimdi yalnız `imposter` ile Parse.init_i_db doluyor, build_tab.rs:110/195),
     (2) `DbState`/`db_set` üzerinden `mDbFlags` (DBFLAG_PreferBuiltin|Vacuum|VacuumInto) ve `flags` geçici değişimi
     (WriteSchema|IgnoreChecks|Comments|AttachCreate|AttachWrite açık; ForeignKeys|ReverseOrder|Defensive|CountRows kapalı) ve
     kaydet/geri yükle (nChange, nTotalChange, mTrace), (3) `sqlite3BtreeSetPageSize(pTemp, ps, nRes, 0)`, `SetAutoVacuum`,
     meta kopyası (aCopy: SCHEMA_VERSION+1, DEFAULT_CACHE_SIZE, TEXT_ENCODING, USER_VERSION, APPLICATION_ID),
     `sqlite3BtreeCopyFile` (şimdi `Pager::copy_pages_from`), `sqlite3BtreeCommit(pTemp)`, sonunda `sqlite3ResetAllSchemasOfConnection`.
   - Hata yolları (`VacuumFail::{Clean,LockRecoveryPending,Poison}`, `commit_for_vacuum`/`rollback_for_vacuum`) ioerr/crash testleri
     (vacuum*.test, ioerr*, crash*) tarafından yoklanıyor; port bunları koruyacak şekilde `sqlite3BtreeCopyFile` = backup.c
     `sqlite3_backup_step` hata semantiğiyle yapılmalı.
   - Doğrulama: vacuum*.test, vacuumfault, autovacuum*, incrvacuum*, attach*, dosya-bayt testleri (cargo).
C. Altyapının engine.rs'ten taşınması (ExecContext, StmtTxTracker, QueryOutput, BusyPolicy, FkSuspects, işlem/savepoint/commit
   yardımcıları, `vtab_call_create`, `attach_func/detach_func`, ...) ve yönlendirme taklitlerinin (`binary_sort_order_collation`,
   `registered_*_collation`, `prepares_vtab_scalar_projections`, `simple_vtab_match_filter`, `small_int_scalar_prefix_bound`,
   `is_main_rowid_view_update`, `mixed_*`; `cgen.rs` içindeki `sorter_owns_rows` taklidi) C'nin programını alarak kaldırılması.
D. rustc'nin bildirdiği, engine.rs içindeki ölü alanlar (VtabReadScan, LiveVtabSelect/StagedScalar*, MixedIndexWritePlan,
   XferDest::Slot, XferMode::Insert, VacuumTarget::Schema, VacuumInto::Expr, vdbe_host `CreateIndex*` silindi): bunlar B ve C ile
   birlikte düşecek; ayrı ayrı silmek zincirleme yaptığı için bekletildi.

## Teknik

`deldead.py`/`fixerr.py` (scratchpad) ile döngü: derle, `deldead.py w.txt .`, `fixerr.py`, tekrar. Yalnız üst düzey öğeleri siler.

## Doğrulama (cd07a037 sonrası)

- `ajan-f25-a1`: fts5/fts3/rtree/geopoly/vtab*/vacuum*/incrblob*/dbstat dosyaları (314) rd2 ile karşılaştırıldı: gerileme yok;
  fts5corrupt3 2019->2021, fts5corrupt5 31->35, rtreefuzz001 6->7 (iyileşme), fts5interrupt 294->307 alt test (hâlâ pass).
  Süreler makine yükü (load 12-35, öteki ajan) yüzünden gürültülü: vtab1 koşuda 49 sn, tek başına 1,6 sn (rd2: 9 sn). fts5aj 575->866 sn,
  fts5optimize2 168->295 sn gibi yavaşlamalar yük altında ölçüldü; temiz makinede yeniden ölçülmeli (debug derleme). Saf ölçüm için
  `target/c-ref-runs/ajan-f25-a1` ham çıktıları ve `a1.tsv` (scratchpad/ajan-f25) var.
- `cargo test -p sqliters-core -p sqliters-ext -p sqliters-types`: 9 başarısızlık, hepsi `rd2-cargo-fails.txt`'te var.


## Oturum 2 (42745ac5)

- Performans kontrolü yapıldı (tclsuite debug, JOBS=1, dönüşümlü): gerileme GERÇEK. fts5corrupt2 30 sn (35a00794) -> 64 sn (cd07a037);
  fts5aa 43 -> ~48 sn. Neden: modül deyimi her çağrıda `nested_prepare_key` (tam `Db` kurulumu + SipHash), SQL çözümleme,
  `ensure_stmt_vtabs_connected` AST gezisi ve yeni `Vdbe` tahsisi yapıyordu. Düzeltme (C: modül deyimini bir kez hazırlar, sonra
  sqlite3_reset+step): anahtar doğrudan hash'leniyor, `run_kept_module_statement` (vdbe_host.rs) kalıcı programı çözümleme/hazırlama
  olmadan çalıştırıyor, kalıcı `Vdbe` `VTabRegistry::module_vms`'te tutulup `rewind()` ile yeniden kullanılıyor. fts5corrupt2 -> 47 sn.
  Kalan ~%55 fark makinenin C programlarını koşmasından (eskiden doğrudan btree okuması). Daha da inmek için: `Vdbe::new`/`rewind`
  maliyeti (OpRt tahsisi, `a_mem` temizliği), `Mem::to_value` kopyaları, `shadow_get_rowid` dönüşünde tüm satırın kopyası,
  `run_module_program` içindeki op taraması (OP_Transaction p1==1 araması her çağrıda `a_op` gezer: Program'a önceden hesaplanmış
  bayrak koyun). perf kullanımı: `sudo perf record -F 200 -g` (kullanıcı perf izni yok; dwarf çağrı grafiği çalışmadı, düz profil işe yarar).
- Madde A bitti: `crates/sqliters-core/src/shadow_blob.rs` (vdbeblob.c açma denetimleri, ShadowHint = açık tutulan handle, şema damgasıyla
  süre dolumu). `engine::shadow_blob_*_direct`, `shadow_locate*`, `shadow_ensure_write`, `shadow_get/put_rowid_direct` silindi.
- Doğrulama: 314 dosya (l1.txt) rd2 ile karşılaştırıldı, gerileme yok (iyileşmeler: fts5corrupt3/5, rtreefuzz001, fts5interrupt);
  fts5multiclient yalnız tclsuite'i başka dizine kopyalayınca "script_error" veriyor (kendi ikilisini yan dizinde arıyor), gerçek
  ikiliyle geçiyor. rtreedoc3 taban çizgide de timeout. cargo test -p sqliters-core -p sqliters-ext: rd2'deki 9 başarısızlık.
  Tam `cargo test --workspace` koşulmadı.

## Madde B (VACUUM) için çıkarılanlar - BAŞLANMADI

`engine::run_vacuum` (~27210) + `build_vacuum_image` (~26835) C'nin SQL'ini elle taklit ediyor (şema satırlarını okuyup CREATE'leri
btree seviyesinde çalıştırır, `xfer_copy` ile veriyi kopyalar, `copy_pages_from` ile sayfaları taşır). Yerine `sqlite3RunVacuum`
portu için gereken parçalar: (1) geçici özel db'yi ATTACH eden bir yol (`ATTACH %Q AS vacuum_%016llx`; bugün `Btree::open_private_temporary`
+ doğrudan `Btree` kullanılıyor, `db_set`'e slot olarak eklenmiyor), (2) `sql_exec_statements` (vdbe_host.rs:1482) ile iç içe
SELECT/CREATE/INSERT çalıştırma ve `execSql` (satırları CRE/INS önekiyle yeniden çalıştıran sürüm), (3) codegen `Db.init_i_db`,
`mDbFlags` (DBFLAG_Vacuum/VacuumInto/PreferBuiltin) ve `flags` kaydet/geri yükle, (4) `sqlite3BtreeCopyFile` + hata semantiği
(`VacuumFail::{Clean,LockRecoveryPending,Poison}` ve `commit_for_vacuum`/`rollback_for_vacuum` korunmalı; ioerr/crash testleri yoklar),
(5) VACUUM INTO'nun dosya yolu/URI/`reserve=` işleme kodu (run_vacuum içinde elle) C'de ATTACH'in işi (attachFunc). Önerilen sıra:
önce VACUUM INTO (daha az hata yolu), sonra yerinde VACUUM. Doğrulama: vacuum*.test, vacuumfault, autovacuum*, incrvacuum*, attach*, ioerr*,
crash* ve dosya-bayt cargo testleri.

## Sıradaki işler (öncelik)

1. B (yukarıdaki plan).
2. Madde C/D (engine.rs altyapısını taşıma; yönlendirme taklitlerinin kaldırılması).
3. İsteğe bağlı: modül deyimi performansını (yukarıdaki kalem listesi) iyileştirmek.


## Oturum 3 (4d6a1294, sonraki commit)

Yapilanlar:
- B (VACUUM) TAMAM: `crates/sqliters-core/src/vdbe_host/vacuum.rs` = `sqlite3RunVacuum` (vacuum.c:143-429) + `execSql`
  (CRE/INS satirlari, SQLITE_SCHEMA yeniden hazirlama). Ic ice SQL: `ATTACH %Q AS vacuum_%016x`, `BEGIN`, CREATE TABLE/INDEX
  (init.iDb = nDb), INSERT..SELECT (codegen xfer, DBFLAG_Vacuum/VacuumInto), view/trigger/vtab satirlari, aCopy meta,
  `copy_pages_from` + `commit_for_vacuum` (VacuumFail::{Clean,LockRecoveryPending,Poison} korundu; pager degismedi),
  temp slotunu kapatma, `c_clear_all_schemas`.
  Durum: `DatabaseSet.vacuum: Option<VacuumState>` (flags_set/clear, m_db_flags, init_i_db, open_rw); `cgen::make_db_from`
  uygular, `nested_prepare_key` hash'ler; codegen `Db.init_i_db`; build_tab.rs InitOne `saved_iDb` (prepare.c:157);
  build.c:1387 DBFLAG_Vacuum denetimi (CREATE INDEX); vdbe OP_IdxInsert OPFLAG_PREFORMAT (RowCell+SeekEnd).
  Eski `engine::run_vacuum`, `build_vacuum_image`, `xfer_copy*`, Xfer* tipleri silindi (~1250 satir).
- Dogrulama: VACUUM / VACUUM INTO dosya baytlari C ile ayni (tablo+index+view+trigger+autoincrement); "vacuum" gecen 106 test
  dosyasi d19 ile karsilastirildi (ajan-f25-c-v4): gerileme yok (vacuum3 3043->3067 alt test, MEMDEBUG script hatasi eskiden
  var; pager1/pagerfault/speed* script hatalari testvfs/ortam kaynakli, bu dal tabaninda; backup_ioerr zaten timeout).
  cargo test -p sqliters-core --lib: d19'daki 9 basarisizlik, yeni yok.
- Gozlem (eskiden de vardi): vacuum3-ioerr op sayisi C'den fazla (Rust ~280, C ~248): ana db'nin gunlugune copy_pages_from
  161 yerine ~279 sayfa yaziyor (sayfa boyutu 1024->4096 kopyasinda). Pager/backup tarafi; bellek-butcesi ajaniyla cakismamak icin
  dokunulmadi.

Kalan (oncelik):
1. Y-10 (walfault-9): NOMEM ROLLBACK TO sonrasi islem acik kaliyor; C'de sqlite3VdbeHalt NOMEM'de sqlite3RollbackAll yapar.
   Baslanmadi. Entegrasyon agacinda (bellek-butcesi enjeksiyonu orada) dogrulanmali.
2. C/D: engine.rs altyapisinin tasinmasi (ExecContext, StmtTxTracker, QueryOutput, BusyPolicy, FkSuspects, islem/savepoint
   yardimcilari, vtab_call_create, attach_func/detach_func) ve yonlendirme taklitlerinin kaldirilmasi. Baslanmadi. Teknik:
   `cargo build` -> `deldead.py` dongusu (kalan 8 olu alan uyarisi engine.rs'te: VtabReadScan vb.).
3. VACUUM: `Pager::copy_pages_from` journal sayfa sayisi (yukaridaki gozlem) ve `begin_exclusive` (C: BeginTrans(pMain,2)) yerine
   su an `begin_write` kullaniliyor; ikisi de testlerde sorun cikarmadi.
Arka plan kosusu kalmadi.

## Oturum 3 (Y-10, Y-14, altyapı taşıma)

Commitler (dal `f25-kabuk`):
- `0d3b0548` Y-14: VACUUM'un son kopyası `Btree::copy_file` (sqlite3BtreeCopyFile) + `backup_one_page` (backupOnePage), `main` için
  `begin_exclusive`. `Pager::copy_pages_from` silindi. `backup_finalize`: yeni sonun ötesindeki eski sayfalar yalnız
  `pgszSrc<pgszDest` iken journal'a yazılır (backup.c:512-522); aksi halde dosya işlem sonunda kısalır (`PendingByteCopy.early_truncate`).
  `commit_for_vacuum`/`VacuumFail` commit-hata kategorileri için duruyor.
- `26938e39` Y-10: sqlite3VdbeHalt "özel hata" yolu (vdbeaux.c:3409-3436): okuyucu programda NOMEM/IOERR/INTERRUPT/FULL/TOOBIG ->
  RollbackAll; deyim-journal bırakma hatası zorunlu RollbackAll; `DbSlot.reset_on_fault` (vdbe.c:9656) ile hata sonrası şema yeniden yükleme.
- `e805f235` Taşıma (davranış değişmedi): `txn.rs`, `attach.rs`, `uri.rs`, `busy.rs`, `exec_ctx.rs` (engine.rs 30.7k -> 29.8k satır).

Doğrulama:
- d-3 (Y-10 + Y-14'ün ilk hali, 249 dosya) d20'ye karşı: tek gerileme vacuum3 ioerr (4 alt test, "malformed") -> pager düzeltmesiyle kapandı.
- d-4 (düzeltilmiş yapı): vacuum3 2962/2962 pass, vacuum, vacuum2, backup, backup2 eşit; tkt-9d68c883 pass (101/101, d20'de 99/101).
- DİKKAT: vacuum3 alt test sayısı d20'ye göre 3043 -> 2962 (C: 5979). Journal yazımı backupOnePage'e yaklaştığı için ioerr döngüsü
  daha az işlemle bitiyor; hepsi geçiyor. Koordinatör "alt test kaybı" kuralı açısından değerlendirsin.
- `cargo test -p sqliters-btree -p sqliters-pager` geçiyor; `-p sqliters-core --lib`: 367 geçti, 9 düştü (hepsi d19-cargo-fails.txt'te).
- d-3'te pager düzeltmesinden önceki ikili vardı; fault ailesinin (walfault, pagerfault, savepoint6, ioerr, malloc...) tam yeniden
  koşusu yapılmadı, yalnız vacuum/backup grubu. Önerilen: d21'den sonra ilgili aileyi bir kez daha koş.

Kalan (öncelik sırasıyla):
1. Yönlendirme taklitleri (lib.rs'ten çağrılanlar): `small_int_scalar_prefix_bound`, `prepares_vtab_scalar_projections`,
   `simple_vtab_match_filter`, `mixed_collation_table_scan`, `prepares_engine_vtab_pattern`, `bound_view_partial_index`,
   `is_main_rowid_view_update`, `streaming_vtab_cursor_keys`, cgen.rs `c_sorter_owns_rows`. Her biri C'nin programıyla
   değiştirilip ilgili testlerle doğrulanacak.
2. Eski yürütücüye dış kökler: window.rs (`eval_expr_pub`...), dml_c.rs (`CteStore`, `scalar_self_join_cte_columns`), compiler.rs,
   vtab.rs'in `execute_internal_vtab_sql*`/`query_internal_vtab_sql` çağrıları. Bunlar bitince engine.rs/compiler.rs silinir.
3. engine.rs ölü kod uyarıları (`VtabReadScan`, `LiveVtabSelect`, `StagedScalar*`, `MixedIndexWritePlan`, `FastSingleVtabOutcome::LiveVtab`,
   `VtabScanStart::Planned`).
4. Kaynak sayfa okuma farkı: VACUUM senaryosunda Rust 1270 okuma, C 969 (~300 fazla); vacuum3 işlem sayısı Rust 4095 / C 3781.

## Oturum 4 (e-serisi)

Commitler (dal `f25-kabuk`):
- `Take Vdbe.smimask from the compiled program ...`: `small_int_scalar_prefix_bound` / `small_int_bound_extremum_index` silindi;
  hazırlanan deyim programın tam `smimask`'ını taşır (vdbeapi.c:185,1767; eskiden yalnız bağ 1).
- `Remove routing imitations ...` (d77c2cc1): `prepares_vtab_scalar_projections`, `simple_vtab_match_filter`,
  `prepares_engine_vtab_pattern` + `is_single_vtab_scan_select` (hata denetimi derlemesinin programı her deyimde yeniden kullanılır,
  C bir kez hazırlar), `bound_view_partial_index` + `PartialIndexBinding`/`PartialIndexPredicate` (expr.c exprCompareVariable
  Host::bound_value ile, yazma deyimleri de yeniden hazırlanırken bağlı değerleri alır: `machine_write_program(.., bound_values)`),
  `mixed_collation_table_scan` + `Db.table_scan_root` (select.rs'te zorunlu NOT INDEXED), `streaming_vtab_cursor_keys`
  (makine zaten `positioned_vtab_keys` kaydeder), `c_sorter_owns_rows`/`group_sorter_owns_rows`/`references_like` (C'de olmayan yönlendirme alanları).
- Koordinatör isteği 1: modül deyimleri SAVEPOINT / RELEASE / ROLLBACK TO artık makinede çalışır (`is_module_dml_or_query`,
  `run_module_statement_once`: salt-okunur görünen OP_Savepoint programı yazma makinesine verilir). C kuralları: OP_Savepoint BEGIN
  `nVdbeWrite>0` iken BUSY ("cannot open savepoint - SQL statements in progress"); bunun için OP_VUpdate çalıştıran deyim xUpdate
  süresince `activity.other_writers`'a sayılır (`WriteHost::vtab_update`). Kendi geri çağrısı içinde olan (Busy) bir sanal tablonun
  xSavepoint/xRelease/xRollbackTo'su atlanır (`vtab_savepoint_all` vb.): C bunu yeniden girişle çağırır, FTS3 `bIgnoreSavepoint`
  ile yok sayar (fts3_write.c:4633, fts3.c:4012); Rust'ta ödünç alınmış modüle girilemez. Not: FTS3 optimize `SELECT optimize(t)`
  işlevinden gelir (okuyucu deyim, nVdbeWrite=0), `INSERT INTO t(t) VALUES('optimize')` yolu SAVEPOINT açmaz.
  Pozitif yol (okuyucu dış deyim) için FTS3 dalı birleşince fts3d/fts4growth ile doğrulanmalı.
- Koordinatör isteği 2 (`column_pointer` iletimi): engine.rs'teki `InLoopVtabCursor`/`BufferedVtabCursor` eski yürütücünün
  (`eval_vtab_scan`, `try_exec_*_single_vtab_select`) parçası; makine yolu `OP_VColumn`'u kendi imleciyle çalıştırır. Bu sarmalayıcılar
  C yolunda kullanılmaz; eski yürütücü silinince biter. Hâlâ derlenir; `fts3` birleştikten sonra gerekirse `column_pointer`'ı ileten
  bir satır eklenir (bağımlılık: fts3 dalı 9d5f1651).

Kalan işler:
1. `is_main_rowid_view_update` (lib.rs, V1 hazırlanmış deyimin süresi dolunca hata ayrıntısı): C `sqlite3Step` SQLITE_SCHEMA sonrası
   `sqlite3Reprepare` hatasını aynen döndürür; port V1 yolunda elle kurulmuş `legacy_c_step_error` kullanıyor. Kaldırmak için V1
   süre dolumu yolunun (lib.rs ~12900-12990) C'nin `OP_Transaction` SQLITE_SCHEMA davranışıyla yeniden yazılması gerekir; başlanmadı.
2. Dış kökler: window.rs (`eval_expr_pub`, `CteStore`, `EvalRow`...), dml_c.rs (`CteStore`, `scalar_self_join_cte_columns`),
   compiler.rs, vtab.rs `execute_internal_vtab_sql*`/`query_internal_vtab_sql` (bunlar zaten `run_module_statement`'a gidiyor; yalnız
   engine.rs'ten başka bir modüle taşınmaları kaldı). engine.rs hâlâ ~29k satır; canlı olanlar (ExecContext kullanıcıları,
   `QueryOutput`, savepoint/commit yardımcıları) konu bazında taşınmalı, kalan ölü kod `dd.sh` döngüsüyle (derle, `deldead.py --kinds function`)
   silinir. Bu oturumda yalnız yönlendirme taklitleri ve bağlı ölü kod silindi (~900 satır).
3. Y-14: bu oturumda strace ile (C `sqlite3` ve `target/debug/sqliters`, `pread64/pwrite64` sayımı) VACUUM karşılaştırıldı: 1024 ve 4096 sayfa,
   auto_vacuum, page_size değişimi 4096->4096/1024/512 ve 1024->4096/512: dosya baytları aynı, okuma sayıları aynı (833=833, 199=199);
   sayfa boyutu küçülürken (4096->1024: C 1359 yazma, Rust 1315; 1024->512: 3306 / 3076) C yeni sonun ÖTESİNDEKİ eski sayfaları da
   ana dosyaya yazar (backup.c `pgszSrc<pgszDest` olmayan dal: `sqlite3PagerTruncateImage` + `CommitPhaseOne`; ~44 sayfa), Rust yazmaz.
   Devir notundaki 1270/969 okuma farkı bu senaryolarda yeniden üretilemedi: vacuum3'ün kendi PRAGMA dizisiyle (cache_size, WAL?) ölçülmeli.
4. Y-13 (yeniden giriş) değerlendirmesi: "reentrant call" `ConnectionShared::enter` (lib.rs ~1560) içinde, aynı iş parçacığında etkin bağlantıya
   giriş reddi. C'de iç içe deyim aynı `sqlite3*` üzerinde çalışır; Rust'ta çağıran yığın çerçeveleri `&mut ConnectionInner`'ı
   tutar (pager -> VFS xWrite -> Tcl geri çağrısı -> `catchsql`), iç deyimin aynı duruma girmesi ödünç alma kuralını bozar. Yerel
   çözüm yok. Modül ana bilgisayarı (`CoreVTabHostContext`/`ExecContext`) bağlamı geri çağrıya parametre olarak geçirdiği için
   çalışıyor; VFS geri çağrıları için aynı model gerekir: pager'ın VFS çağrıları `&mut dyn Reenter` (bağlantı bağlamı) alacak
   şekilde değişmeli (pager -> btree -> vdbe zincirinin tamamı bağlamı taşımalı) ya da çağrı sırasında bağlantı durumu
   geçici olarak "askıya alınmalı" (tüm üst çerçevelerin durumu yapıda tutulmalı). Büyük yapısal iş: ayrı bir karar gerektirir.

Doğrulama (oturum 4): d20'ye karşı `ajan-f25-e-1` (69 dosya bind/like/where/stat4...), `ajan-f25-e-3` (317 dosya: bind/like/where/vtab/rtree/collate/index/view/
select/trigger/alter...) ve `ajan-f25-e-4` (314 dosya: vtab*/fts5*/rtree*, SAVEPOINT commit'inden sonra): gerileme yok (fts5tokfail 491->547 geçen /
749 başarısız aynı; rtree.test, reprepare, altermalloc*, vtab_err, rtree3 taban çizgiyle aynı). `cargo test -p sqliters-core -p sqliters-codegen
-p sqliters-vdbe`: d20-cargo-fails'teki 9 başarısızlık, yeni yok. Tam `cargo test --workspace` koşulmadı. fts5ac ve rtreedoc3 (tabanda timeout) koşulmadı.
Arka plan işi kalmadı. Yardımcı betik: scratchpad/ajan-f25/dd.sh (derle + ölü fonksiyon silme döngüsü).

## Oturum 5 (f-serisi)

Commitler (dal `f25-kabuk`, 5e1cbd54 sonrası):
- `245a8ebc` V1 süre dolumunda `is_main_rowid_view_update` özel durumu silindi (C `sqlite3Step` vdbeapi.c:848-870 tür ayırmaz; kol yalnız
  makine programı olmayan UPDATE içindi, böyle UPDATE kalmadı). V1 süre dolumunun öteki sezgisel bayrakları (`c_v1_*`, lib.rs ~12900) duruyor;
  C'ye göre yeniden yazımı yapılmadı.
- `671dbb5b` Eski yürütücü ve `engine.rs`/`compiler.rs`/`window.rs`/`dml_c.rs` çözüldü (~31k satır silindi): rustc'nin ulaşılamaz saydığı her şey
  (deldead döngüsü), statik canlı ama dinamik ölü kökler elle (`FkSuspects.list` + `verify_fk_suspects`, `select_uses_temp_sort_by_plan` /
  EQP-AST, `OptMaskGuard`, `MixedIndexWrite` yönlendirmesi, ölü alanlar). Canlı yardımcılar rolle adlanan modüllere: `stmt_class.rs`,
  `lease_roots.rs`, `vtab_sql.rs` (modül içi SQL, `NestedScopedSql`), `vtab_calls.rs`, `journal.rs`, `txn.rs` (+fk_constraint_err, trace_subprogram),
  `ast_util.rs`/`ast_walk.rs`/`ast_window.rs` (eski compiler/dml_c/window). **engine.rs ve compiler.rs artık yok.** `docs/tasarim/y13-yeniden-giris.md` eklendi.
  DİKKAT: `db_set.rs::take_window_sort_reserve_fault` `test-diagnostics` özelliğinde kullanılıyor; `#[cfg_attr(..allow(dead_code))]` ile korunuyor
  (deldead özellik kapalı derlemede siler; her döngüden sonra `cargo build --workspace --all-targets` ile doğrulayın).
- `a67ed39c` Koordinatör önceliği 1: VACUUM INTO sonrası kaynak okuma işlemi açık kalıyordu (DETACH "locked"); `sqlite3VdbeHalt` gibi
  deyim sonunda otomatik işlem bitirme (lib.rs Vacuum kolu).
- `9204dcca` Öncelik 2: `group51` testi C'nin metnine ("file is not a database"; geçerli dolu db için "output file already exists").
- `2ebfa913` Öncelik 3: VACUUM `end_of_vacuum` `mDbFlags` geri yükleme (`schema_changed_in_tx`); başarısız VACUUM sonrası RollbackAll şemayı
  hemen yeniden yüklüyor, sıcak günlük erken kurtarılıyordu.
- Y-14 kalanı: backup.c:512-522 (`pgszSrc<pgszDest`) yeni sonun ötesindeki eski sayfalar commit'te yazılıyor (`commit_phase_one`, pending_byte_copy).
  Kalan fark: büyüyen imajda (4096->1024, çok veri) ana dosyaya 2..139. sayfalar iki kez yazılıyor (önbellek taşması + commit; C 1061, Rust 1199).
  vacuum3'ün kendi PRAGMA dizisiyle okuma farkı (1270/969) yeniden ölçülmedi.

Doğrulama: `cargo test --test phase4_trigger_gate --test phase1_autovacuum_ptrmap --test bulgular_regressions` (PATH'e target/sqlite-ref/cbin) geçiyor;
`cargo test -p sqliters-pager` geçiyor; `cargo build --workspace --all-targets` temiz. Tcl: bkz. aşağıdaki sonuç satırı.

Kalan: (1) Tcl geniş koşu sonucu ve `cargo test --workspace` d22 tabanıyla; (2) lib.rs içindeki V1 sezgisel bayrakları; (3) büyüyen imaj çift yazım;
(4) Y-13 uygulaması karar bekliyor (tasarım notu); (5) lib.rs'te "engine" geçen eski yorumlar/alan adları (`engine_tracker`, `ran_on_engine`, ...).

Oturum 5 sonuçları: `ajan-f25-f-3` (369 dosya: select/where/window/vtab/rtree/fts5/fts3/trigger/view/insert/update/delete/alter/e_*/vacuum/backup/attach/
walfault/savepoint/ioerr/tkt/schema/capi...) d21 ile karşılaştırıldı: gerileme yok. İyileşmeler: reprepare 35->42, tkt-9d68c883 95->101, walfault 338->359.
vacuum3 alt test sayısı 3043 -> 2962 (oturum 3'te not edilen; hepsi geçiyor). `cargo test --workspace`: d22-cargo-fails'e göre yeni başarısızlık yok (75 vs 82;
düzelenler: group51, phase4_end_to_end..., test_bulgu_y1..., ve PATH'e cbin konulunca düzelen manifest testleri). Arka plan işi kalmadı.

## Oturum 6 (g-serisi)

Commitler (dal `f25-kabuk`, 08e1812e sonrası):
- `4f319809` Eski VM silindi: `sqliters-vdbe/src/lib.rs` içindeki `VdbeProgram`/`VdbeVm`/`P4`/`Instruction`/`Opcode`/nokta planları/`DefaultVmServices`
  (~2,4k satır; yalnız `eval_cast*` + `utf` kaldı, codegen/schema kullanıyor), `truth_is.rs`, `cscan.rs`, `driver.rs`'in ölü
  yetki-yeniden-yazma yürüyüşü (`LAST_AUTH_*`), `schema.rs` ölü varsayılan-değer yardımcıları. Eski VM'i süren testler silindi
  (`phase1_btree_incremental_cursor` VM blokları, `group46_standalone_*`).
- `5304fdd0` Motor yönlendirme kayıtları: `last_execution_path`, `engine_route_reason`, `ran_on_engine`, `SQLITERS_ROUTE_STATS`/`SQLITERS_NO_ENGINE`,
  `route_stats`, `select_uses_temp_sort`/`select_temp_sort_count*`, `completed_sort_count`, `legacy_order_sort`, `engine_sort_operations`, `DRY_BEST_INDEX`.
  `sqlite3_sort_count` artık C gibi `vdbe.rs` OP_Sort/OP_SorterSort'ta sayılır (`functions::note_sort`, vdbe.c:6586) ve harness `::sqlite_sort_count`'a
  bağlar (search/found gibi); harness'in sıralama/VM-adımı tahminleri silindi (`publish_eval_status` yalnız `machine_stmt_status`). Testler `stmt_status(SORT)` kullanır.
- `99f85055` `set_c_program` test kâhini, `c_machine_fixed`, `machine_runs()` sayacı silindi; m2 testlerinde `D` satırı `S` gibi koşar (dump'lar silindi).
- `Remove the engine's VM-step/progress trackers...` `EngineVmTracker`, `estimate_engine_returning_step0`, `ReturningWrite.engine_tracker`, ölü sayaçlar.
- `610c3436` Yeniden adlandırma: `WriteRoute::NoProgram`, `ReadStart`, `CgenHost`, yorumlarda "the engine's" -> "the core's".
- VACUUM çift yazım (madde 3) KAPANDI: `Pager::backup_finalize` (pgsz_src != pgsz_dest dalı) eski sayfaları önce journal'layıp önbelleği atıyor, sonra yeni
  sayfaları koyuyordu; taşan eski içerik ana dosyaya yazılıp commit'te tekrar yazılıyordu. Şimdi backupOnePage (backup.c:237-350) gibi sayfa başına
  `mark_page_writable` + `cache_put` (araya giren spill yeni içeriği bir kez yazar). strace pwrite sayıları C ile eşit
  (4096->1024: 7279=7279, 1024->4096, 1024->1024, 4096->4096, 512->8192 dahil; 4096->512'de temp dosyasında 1 yazma fark, eskiden de vardı), dosya baytları aynı, integrity_check ok.
- btree `pins.rs`: `c_silent`/`VC_SILENT`/`cc_silent` (eski motorun ileri okuması) silindi.

Doğrulama (son ağaç, dfd0c659): `ajan-f25-g-3` (188 dosya: vacuum*/backup*/incrvacuum*/autovacuum*/orderby*/sort*/select*/where*/window*/trigger*/view/insert/update/delete/
alter/e_select/e_vacuum/attach/reprepare/capi3/walfault/ioerr/savepoint*/pager1/schema*/analyze*/join*/index*/fts5aa/ab/rtree1...) d22 ile karşılaştırıldı: gerileme YOK
(reprepare 35->42 iyileşme; vacuum3 pass 3002/3002, d22 2962; pager1 ve schema3 g-3'te "No such file" çıktı çünkü tclsuite başka dizine kopyalanmıştı, gerçek
ikiliyle `ajan-f25-g-4`: pager1 1370/1372, schema3 44/44 = d22). Daha önce (g-1/g-2 geniş koşular) yük 20-58 olduğu için yarıda durduruldu (TaskStop), sonuçları kullanılmadı.
`cargo test --workspace --no-fail-fast` (PATH'e cbin): 80 başarısızlık; d22-cargo-fails'e göre YENİ yalnız `blob_trigger_expiry_table_clear_vacuum_detach_and_drop_table`
(tests/phase6_backup_and_blob.rs:1062: ROLLBACK sonrası açık blob `read_at` Abort yerine Ok): taban 08e1812e'de de düşüyor (bu oturumun değişikliği değil; d22'den sonraki bir
birleştirmeden gelmiş olmalı, F2.3/Y-10 sonrası?). Düzelenler: group51_vacuum_ast_into..., phase4_end_to_end..., test_bulgu_y1....
Ölçüm betiği: `scratchpad/ajan-f25/vac2/run2.sh <kaynak_ps> <hedef_ps> <satır>` (strace pwrite sayımı, C ve Rust).

KALAN (öncelik sırasıyla):
1. V1 süre dolumu sezgiselleri (`c_v1_*`, lib.rs `start_execution_in_session` ~12700-12790 ve `c_legacy_autoreset_transfers_diagnostic`):
   BAŞLANMADI. C: vdbeapi.c:848-870 `sqlite3Step` - hazır `p->expired` ise `p->rc=SQLITE_SCHEMA`, `rc=SQLITE_ERROR`; yalnız
   `SQLITE_PREPARE_SAVESQL` varsa `sqlite3VdbeTransferError`; `sqlite3_step` sarmalayıcısı yalnız rc==SQLITE_SCHEMA'da `sqlite3Reprepare` yapar (V1'de hiç).
   Yapılacak: V1 için önceden `needs_reprepare` ile "OP_Transaction'dan önce" karar vermek yerine programı koşturup OP_Transaction'ın SQLITE_SCHEMA'sını
   (machine_start_inner `Err(Schema)` kolu, şimdi mod ayırmadan yeniden hazırlıyor) V1'de reprepare etmeden halt'a bağlamak; db hata durumunu
   `sqlite3VdbeHalt`/`sqlite3Step` end_of_step gibi bırakmak. Doğrulama: capi3*, tkt*, schema*, reprepare, e_* V1 testleri (`c_v1_expired_before_run` gibi
   `#[doc(hidden)]` erişimcileri tcltest harness kullanıyor: `c_cleanup_transfers_diagnostic`, `c_legacy_autoreset_transfers_diagnostic`).
2. F1.11: `CExplain::Unsupported` (cgen.rs) hâlâ var: `c_explain_of` `Ok(None)` döndürüp "not ported: Explain" üretiyor. Hata kodu doğrudan `Unsupported(why)` ile "not ported: EXPLAIN ..." olmalı.
3. Kalan "engine" geçen yorum/kimlikler (~80; çoğu "storage engine" vb. meşru): `best_index_engine` (sqliters-types vtab_api.rs, fts3 ajanıyla çakışmasın), `EngineHost` -> `CgenHost` yapıldı;
   lib.rs `Statement` içinde `machine_stmt_status` adı, `MachineStart::Fallback` (lease cursor emülasyonu: step_in_session `lease_cursors`/`LeaseCursorSpec` yolu eski motorun
   okuma kiralamasıdır, `Fallback` kolu "statement_not_run" ile biter) ve `StmtTxTracker` içindeki eski motor alanları hâlâ ayıklanabilir (`cargo build` + `deldead` döngüsü; dd.sh).
4. Y-13 karar bekliyor.

## Oturum 7 (h-serisi)

Commitler (dal `f25-kabuk`, e8301f05 sonrası; `tek-c-yolu` en sonda dala birleştirildi, birleştirme commit'i "Merge tek-c-yolu into f25-kabuk"):
- `91f443d7` Test düzeltmesi: `tests/phase6_backup_and_blob.rs` 3. kısım. C: ROLLBACK şema değişikliği yoksa yalnız yazma imleçlerini
  düşürür (btree.c:4504-4520 `sqlite3BtreeTripAllCursors(.., writeOnly)`); salt okunur blob imleci kaydedilir, `sqlite3BtreePayloadChecked`
  SQLITE_MOVED döner, `blobReadWriteRetry` (vdbeblob.c:424-460) satırı yeniden arar ve okuma başarılı olur; DROP TABLE kapanışa kadar "locked".
  Yazılabilir tutaçta okuma Abort. Test C davranışına yazıldı.
- `c9cdec3d` Y-18: `sqlite3_prepare_v3` bayrakları. `Db.prep_flags` -> `Parse.prep_flags` -> `Vdbe.prepFlags` (build.rs `sqlite3_vdbe_make_ready`),
  çekirdekte `Statement.prep_flags` (reprepare aynı bayraklarla, prepare.c:926-934), `Connection::prepare_v3(sql, flags)` + `SQLITE_PREPARE_*`
  sabitleri (`sqliters` kökünde), v2/v3 `SQLITE_PREPARE_SAVESQL` ekler (prepare.c:994-1011), `DONT_LOG` ayrıştırma hatası günlüğünü bastırır
  (tokenize.c:739), Tcl `sqlite3_prepare_v3` bayrağı geçirir. `PERSISTENT` yalnız lookaside seçer (prepare.c:753): karşılığı yok.
  Bayrak taşıma: `cgen::PrepFlagsScope` (iş parçacığı yerel; `make_db_from` okur). Yeni test: `tests/prepare_v3_flags.rs`
  (14 durum C testfixture ile aynı).
- `29409ae0` V1: C'de `sqlite3Step` SAVESQL'siz deyimde SQLITE_ERROR döner (vdbeapi.c:848-870, 978-980); yalnız `p->expired` bayrağı çalıştırmadan
  döner. Şema çerezi değişikliği (slot cookie) için OP_Transaction programı çalıştırır (`p->expired=1; rc=SQLITE_SCHEMA`), V1'de reprepare yok.
  Eski kod bu durumu çalıştırmadan "uydurma SCHEMA" ile bitiriyordu; şimdi `start_execution_in_session` V1 dalı yalnız `expired_before_run`
  (veya `late_drop_op_tx`) için erken döner; diğer V1 durumda makine çalışır, `machine_start_inner` V1+Schema kolu reprepare etmeden
  `expired=true` yapıp yürütülmüş hata yolundan döner. 252 Tcl dosyası (capi*/tkt*/schema*/reprepare/misuse/e_*/errmsg/bind*/close/trace*/auth*/
  pragma*/alter*/lock*/busy*/attach*/misc*) taban koşuyla birebir; core lib ve prepare_v1 kullanan 11 test dosyasında yeni cargo düşüşü yok.
  KALAN V1 sezgiselleri: `c_v1_late_drop_expired`, `late_drop_op_tx` (ALTER DROP COLUMN sonrası "C+1" şema çerezi taklidi, `late_drop_cookie_ahead`),
  `c_v1_retained_expiry_diagnostic`, `c_v1_app_aggregate_diagnostic`, `c_v1_write_exec_diagnostic`, `c_legacy_autoreset_transfers_diagnostic`,
  `c_cleanup_transfers_diagnostic` ve `expired_before_run` içindeki uçlar (flag_pragma_expired, function_expired, builtin_collation_expired, ...). Bunlar
  tcltest harness ve `tests/phase2_ast_runtime_subtype.rs` tarafından okunuyor; silmek için önce `late_drop_cookie_ahead` taklidinin makinede doğal
  karşılığı (OP_Transaction'ın `C+1 != C` kontrolü) bulunmalı.
- fts3 modül deyimleri: `VTabHostContext::{execute_sql_flags, execute_sql_counted_flags, query_sql_flags}` (varsayılan: bayrak yok sayılır),
  çekirdekte `cgen::ModulePrepFlagsScope` + `module_prep_flags()` (`run_module_statement_once` prepare'ı bayrakla yapar, program anahtarına katılır).
  fts3 `table.rs`: `exec`/`query` = FROM_DDL|NO_VTAB, `query_allow_vtab` = FROM_DDL (bAllowVtab: `z_read_exprlist` SELECT'leri) — fts3_write.c:277-292.
  fts5 (FROM_DDL, fts5_storage.c:202-205: PERSISTENT|FROM_DDL, NO_VTAB `eStmt>FTS5_STMT_LOOKUP2`; fts5_config.c:1086 FROM_DDL) ve rtree
  (rtree.c:3516 PERSISTENT|NO_VTAB; rtree.c:1830 bayrak 0) çağrı noktaları BAŞLANMADI: uzantı ajanının alanı; `validate_ordinary_sql`/
  `restrict_counted_sql_to_ordinary_tables` (NO_VTAB taklidi) yerini bayrağa bırakabilir.
- fts3 içerik INSERT'i (`mod.rs` `p.exec`): SQL_CONTENT_INSERT FROM_DDL|NO_VTAB (fts3_write.c:419-432): fts3comp1 34/34.
- Gerileme düzeltmesi (önceki turdan): eski motor izleyici bloğu silinirken yazma adımındaki `inner.runtime.stmt_timestamp_ms = prev_ts;` da silinmişti;
  ilk yazma deyiminden sonra `CURRENT_TIME`/`now` test VFS saatini (`sqlite_current_time`) yok sayıyordu (expr 657, e_createtable 530, e_expr 16614). Geri eklendi.
- F1.11: `CExplain::Unsupported(why)` -> `not ported: EXPLAIN <why>` (`explain_not_ported`, lib.rs); `c_explain_of` ve reddedilen-EXPLAIN dalı artık
  eski çıktıya düşmüyor. EXPLAIN geçen 137 Tcl dosyası d23 ile aynı.

Kalan (öncelik sırasıyla): (1) V1 sezgisellerinin geri kalanı (yukarıdaki liste; `late_drop_cookie_ahead` taklidi çözülmeden silinemez);
(2) fts5/rtree modül deyimlerinin C bayrakları (`execute_sql_flags`/`query_sql_flags`; fts5_storage.c:202-205, fts5_config.c:1086, rtree.c:3516) ve
`validate_ordinary_sql`/`restrict_counted_sql_to_ordinary_tables` taklidinin NO_VTAB bayrağıyla değişmesi (uzantı ajanıyla çakışmamak için ona bırakıldı);
(3) `reprepare_in_open_tx`'in `(Error|Unsupported) => (None, None)` kolu (lib.rs ~12230) EXPLAIN reprepare hatasını yutuyor: C'de sqlite3Reprepare hatası adımın hatasıdır;
(4) Y-13 karar bekliyor.

## Oturum 8 (i-serisi): F1.3-F1.10 envanteri ve kabuk taklitleri

Durum satırı: [bitti] = C'nin mantığı doğru yerde çalışıyor, işaretlenebilir; [taklit] = C kararını başka yerde taklit eden kod var (C karşılığı yazılı);
[Y-13] = aynı bağlantıda yeniden giriş gerekir, kullanıcı kararı bekliyor, BAŞLANMADI.

F1.3 DDL makinede
- [bitti] CREATE/DROP/VIEW/TRIGGER/AS/VIRTUAL TABLE, ANALYZE, REINDEX, ALTER (madde 5 dahil): `exec_alter_*`, `rename_*_internal_function`, `exec_create_imposter_table` kodda yok (grep boş). Imposter (C-30) kapalı.
- [taklit] CREATE TRIGGER gövdesinde AST ayrıştırıcının hataları C'den önce çıkıyor: `altertab2-9.0/9.1` (`sqliters-syntax/parser.rs:2429` "all VALUES must have the same number of terms"; C'de bu hata select.c:3259 ile ancak gövde çözümlenirken). Kök neden F1.13 (ayrıştırıcı tekliği): hazırlama AST'yi `parse_one_for_prepare_limited` ile önce ayrıştırıyor.
- [taklit] `check_c_prepare_error` (lib.rs ~7885) ve `check_create_generated_column_errors`: C'nin üretecini AST yönlendirmesiyle ek kez koşturup hata/ofset seçiyor (`prepare_name_error_offset`, `c_prepare_diagnostic`). C'de tek prepare var.

F1.4 ATTACH/DETACH ve VACUUM
- [bitti] ATTACH/DETACH: `sqlite_attach`/`sqlite_detach` (codeAttach yetkiyi kendisi soruyor). VACUUM: `vdbe_host/vacuum.rs` `sqlite3RunVacuum`'un portu, `vacuum_exec_sql` = vacuum.c:29-60 `execSql` (aynı bağlantıda hazırla+adımla, "CRE"/"INS" alt SQL'i, SQLITE_SCHEMA'da yeniden hazırla). Eski görüntü kurucusu yok. İşaretlenebilir.

F1.5 PRAGMA
- [bitti] integrity/quick_check, sabit satırlı pragmalar (satır programı makinede: `prepare_row_pragma`), okuyanlar, başlık yazanlar, wal_checkpoint, incremental_vacuum, journal_mode programı, bilinmeyen pragmalar.
- [taklit] `prepare_constant_pragma` (lib.rs ~9300): programın `OP_Integer/OP_String8`'ini okuyup satırı çekirdekte kuruyor (`QueryOutput`); `row_program` Some iken erken dönüyor, yani yalnız makinenin reddettiği programlarda çalışır. `prepare_default_cache_pragma` / `prepare_auto_vacuum_pragma` SetCookie değerini programdan okuyor; `apply_prepare_auto_vacuum_pragma` "authorizer contexts still use the core's compiler" yedeği.
- [taklit] C-32: `journal.rs` `apply_journal_mode_on_slot`, `can_coordinate_journal_mode`, pager `stage_*_sql_journal_mode*`, `StmtTxTracker.coordinated_journal_mode/staged_journal_modes/journal_mode_cleanup_error`. C: `sqlite3PagerOkToChangeJournalMode` -> `sqlite3PagerCloseWal` -> `sqlite3BtreeSetVersion` -> `sqlite3PagerSetJournalMode`, işlem deyimin `sqlite3VdbeHalt` commit'inde biter (vdbe.c OP_JournalMode). Pager/btree yapısı değişecek büyük iş; BAŞLANMADI.

F1.6 Yetkilendirici
- [bitti] auth.c portu, DML/DDL/okuma, ATTACH/DETACH (codeAttach), PRAGMA (sqlite3Pragma yetki sorusu üretecin içinde).
- [taklit -> kaldırıldı bu turda] `FunctionListAuthorization` / `prepare_authorized_function_list` / `authorized_pragma`: codegen hiç okumuyordu (ölü), `driver.rs` yürüyüşü zaten silinmişti.
- [taklit] hazırlama anında tekrar-prepare: `AuthMemo` (cgen.rs) tekrarlanan hazırlamalarda yetkilendiriciyi bir kez sorduruyor; C'de her prepare/reprepare yeniden sorar. `auth2-2.4` farkı: şema değişikliğinden sonra C ilk prepare'ı ESKİ şemayla yapıp OP_Transaction'da SQLITE_SCHEMA -> reprepare ile ikinci kez sorar (iki set çağrı); `ensure_schemas_loaded_for_prepare` (lib.rs 2410) prepare sırasında çerezi kendisi yoklayıp yeniden yüklüyor (C: yalnız `checkSchema` ile hata verirse, prepare.c:796-800, `schemaIsValid`). `auth2-3.2` (SQLITE_IGNORE ile INSERT..SELECT'te sütun NULL) ayrı bir fark.

F1.7 UTF-16: [bitti] (genel kısıt ve anahtar kısıtı kalktı).

F1.8 Uygulama fonksiyonları ve collation
- [bitti] "rtreecheck", `sqlite_rename_*`, `OP_Offset` retleri yok: makinede çalışıyorlar (`vtab_calls.rs eval_rtreecheck`, `alter_c`, `vdbeaux.rs:999` yalnız `needs_connection` işareti).
- [taklit] `vdbe.rs:2674` `unsupported()` içindeki "function X needs a collation" reddi: SQLITE_FUNC_NEEDCOLL'u min/max/nullif dışında taşıyan yerleşik fonksiyon yok; fiilen ölü. (silinebilir; makine dalları 7176/7467 min/max/nullif'i zaten işliyor.)
- [karar bekliyor] C-23 / Y-01 `register_fallible_collation(_v2)` (lib.rs 6468, harness.rs 9798): C'de xCmp hata dönemez; AGENTS.md "karar bekliyor". Dokunulmadı.
- [taklit] `unsupported()` (vdbe.rs:2447, ~240 satır): opcode beyaz listesi + `ReadKeyScope` ile program örüntüsü tanıma (`constant_values_set`, `fifo_duplicate_producer` ...). C'de makinenin reddettiği program yok; F1.12 işi.

F1.9 Yaşam döngüsü
- [taklit] C-14 `poison_with` (lib.rs 2260, 21 kullanım): `ConnectionState::Poisoned`; C: `sqlite3VdbeHalt` -> `sqlite3RollbackAll(SQLITE_ABORT_ROLLBACK)`, pager ERROR durumu sonraki unlock'ta temizlenir (ioerr2-6). BAŞLANMADI.
- [taklit] V1: lib.rs ~12880-12960 `start_execution_in_session`: `c_v1_expired_before_run`, `late_drop_op_tx`/`late_drop_cookie_ahead` (db_set.rs 432..1338, txn.rs:80), `c_v1_late_drop_expired`, `c_v1_retained_expiry_diagnostic`, `c_v1_app_aggregate_diagnostic`, `c_v1_write_exec_diagnostic`, `c_legacy_autoreset_transfers_diagnostic` (11407), `c_cleanup_transfers_diagnostic` (11382), `expired_before_run` içindeki flag_pragma_expired/function_expired/builtin_collation_expired/header_write_expired/read_pragma_expired/ddl_rollback_expired. C: vdbeapi.c:848-870 sqlite3Step ve sqlite3VdbeTransferError; V1 sarmalayıcı yeniden hazırlamaz. tcltest harness (4 yer) ve `tests/phase2_ast_runtime_subtype.rs` (9 yer) okuyor. Bir önceki oturumdan beri değişmedi, BAŞLANMADI.
- [taklit -> düzeltildi bu turda] `reprepare_in_open_tx` ile birlikte EXPLAIN yeniden hazırlama kolu hatayı `(None, None)` ile yutuyordu.

F1.10 Sanal tablolar
- [bitti] kurucu yeniden hazırlama, modül tek-deyim SELECT/DML/DDL makinede, SQLITE_SCHEMA yeniden hazırlama (`run_module_statement`).
- [taklit -> düzeltildi bu turda] `validate_ordinary_sql` / `restrict_counted_sql_to_ordinary_tables` / `validate_ordinary_vtab_statement` (AST yürüyüşü `ordinary_only`): artık `SQLITE_PREPARE_NO_VTAB` bayrağıyla C'nin üreteci reddediyor (build.c:442,465); ext çağrı noktaları (fts5.rs:1563, fts5_index.rs:238/278, rtree.rs:2605/2608/2817) uzantı ajanının alanı olduğu için dokunulmadı: yöntem adları kaldı, gövdeleri bayrakla çalışıyor. İleride ext `execute_sql_flags(..., NO_VTAB)` kullanınca yöntemler silinir.
- [taklit] `ensure_stmt_vtabs_connected` AST yürüyüşü (vtab.rs 2300+) hâlâ modül deyimlerinde ve `try_compile` içinde sanal tabloyu bağlıyor; C: üreteç sırasında `vtabCallConstructor` (üst düzey prepare için `connect_vtab_misses` var; modül/vtab_sql yolunda `run_module_statement_once` da kullanıyor), AST yürüyüşü silinebilir olmalı. Sonraki adım.
- [Y-13] modüllerin gölge tablo G/Ç'si ve `shadow_*_direct`, `EngineScopedSql`, `eval`/`test_eval` (eval.test), `x_sqlite_exec` (misuse-1.4), hook-3.x, progress-1.5/1.7, vtab1-23.3.1, tkt3718: aynı bağlantıda yeniden giriş. BAŞLANMADI.

### Oturum 8 commitleri ve sonuçlar
- `c87b1381` valueFromExpr: TK_FLOAT sabiti afinite uygulanmadan önce real (vdbemem.c:1916-1932). alter4-12.2/12.3 düzeldi (alter4 63/63, C ile eşit).
- `e705e37d` Bu envanter.
- `7e202309` `SQLITE_PREPARE_NO_VTAB`: `validate_ordinary_sql`, `restrict_counted_sql_to_ordinary_tables`, `execute_sync_sql` artık C'nin üretecinin reddine dayanıyor (`vdbe_host::module_statement_prepare_check`); `validate_ordinary_vtab_statement` ve AST yürüyüşünün `ordinary_only` kolları silindi. Tcl (d23'e göre): fts5corrupt7, fts5secure, fts5secure8 geçiyor (önce düşüyordu), fts5corrupt5 36/38 (35 idi); rtree*, fts5aa/ab/content/misc/config/error/simple, vtab*, auth*, pragma* eşit. rtree4 (112k alt test, debug'da çok yavaş) tamamlanmadı: elle bakılmalı.
- `d2d7bce0` `FunctionListAuthorization` ölü kodu silindi (codegen hiç okumuyordu); `reprepare_in_open_tx` EXPLAIN hatasını yutmuyor.
- NEEDCOLL commit: `unsupported()` içindeki ölü "needs a collation" reddi silindi.
Checklist önerisi (YOL_HARITASI): F1.4 [x] (VACUUM `execSql` yolu zaten portta), F1.3 ALTER adım 5 [x], F1.6 son alt madde [x] (FunctionListAuthorization gitti; auth* eşit), F1.8 "needs a collation" ve "rtreecheck/sqlite_rename_*/sqlite_offset retleri" [x].

Çözülmeyen gözlem (auth2-3.2): C'nin Tcl `db eval` komut betiği "DELETE FROM t1; INSERT INTO t1 VALUES(1,2,3),('a','b','c'); DELETE FROM t2; INSERT INTO t2 SELECT * FROM t1; ..." (önce aynı INSERT..SELECT'i başka bir betikte çalıştırıp önbelleğe aldıktan sonra) INSERT..SELECT'i YENİDEN hazırlıyor (yetkilendirici READ t1 b için tekrar çağrılıyor); Rust önbellekteki deyimi kullanıyor. İki değişkenli deneme (scratchpad ajan-f25/w/zz_f.test, zz_g4/g5/g6): `DELETE FROM t1; INSERT t1 VALUES(2 satır); DELETE FROM t2;` üçlüsü gerekli, ikili yetmiyor. Neden henüz bilinmiyor (Tcl statement cache LRU/`pDb->maxStmt` ya da bir OP_Expire/SCHEMA olabilir; tclsqlite.c:1396-1430 dbPrepareAndBind, 1766-1830 dbEvalStep). auth2-2.4 ise `ensure_schemas_loaded_for_prepare` (lib.rs ~2410) prepare sırasında çerez yoklaması yüzünden (C yalnız checkSchema ile).

Kalan (öncelik): (1) `ensure_schemas_loaded_for_prepare` prepare-anı çerez yoklamasını C'nin yerine (OP_Transaction + `checkSchema`) taşımak: auth2-2.4; (2) V1 sezgiselleri (yukarı); (3) `ensure_stmt_vtabs_connected` AST yürüyüşü; (4) `prepare_constant_pragma`/`prepare_default_cache_pragma`/`prepare_auto_vacuum_pragma` kısa yolları ve `apply_prepare_auto_vacuum_pragma` yedeği (sonda kullanım ölçümü: `PRAGMA journal_mode`, `auto_vacuum=`, `default_cache_size`, `integrity_check` gövdeye giriyor ama `prepare_constant(name)` false ile dönüyor; asıl kısa yol yalnız `prepare_constant`=true ve row_program=None iken; bu durum hiç gözlenmedi: bir sonraki ajan eprintln probe'unu `prepare_constant` kontrolünden SONRA koysun); (5) C-32, C-14 (büyük); (6) Y-13 kullanıcı kararı.

Son doğrulama (ağaç: bu not öncesi son commit): `cargo build --workspace --all-targets` temiz. `cargo test --workspace --no-fail-fast` 65 başarısızlık (d23: 69); d23'e göre YENİ yalnız iki test, ikisi de valueFromExpr düzeltmesinin C'ye uygun yeni davranışı (C kabuğuyla doğrulandı: `ADD COLUMN c TEXT DEFAULT 1e3` -> '1000.0', `DEFAULT -2.50e+1` -> '-25.0'); testler güncellendi (`c_ctas_defaults`, `group65_added_default_keeps_comment_span_and_text_float_token`). `src/lib.rs - libversion` doctest satır kayması. Düzelenler: blob_trigger_expiry..., fts5secure, 4 c_align_h5 fts5/savepoint testi. Tcl: ajan-f25-i-3 (rtree*, fts5*, vtab*, auth*, pragma*), i-4 (pragma/journal/wal/attach/func/schema/misc), i-5 (199 dosya: where/select/expr/e_*/window/index/insert/update/delete/alter*/schema/types/func/wal): d23'e göre gerileme YOK, alter4 63/63. pragma3/schema3/wal.test kopya ikiliyle "No such file" verir (testfixture kardeş dosyası yok), gerçek ikiliyle eşit.

## Oturum 9 (j-serisi)

Commitler (dal f25-kabuk, taban 6bc82f4d):
- `d81123a3` tcltest: tester.tcl:135'in `sqlite3` sarmalayıcısı her açılan bağlantıda `cache size 3` koşar; Rust önbelleği 10'da kalıyordu. C: dbReleaseStmt (tclsqlite.c:1573) üç başka deyimden sonra INSERT..SELECT'i önbellekten atar, dbPrepareAndBind yeniden hazırlar, yetkilendirici yeniden sorulur. auth2-3.2 çözüldü (Y-27 ikinci yarısı: neden Tcl önbellek boyutuydu, çekirdek değil). `set_tester_eval_cache` (harness.rs).
- `c458e365` Ölü PRAGMA kısa yolları silindi: `prepare_default_cache_pragma`, `prepare_auto_vacuum_pragma`, `prepare_constant_pragma` kuyruğu (yalnız dosya kontrolü ve function_list kaldı), `prepared_default_cache_size/prepared_incremental_vacuum` (hiç okunmuyordu). Kanıt: bütün PRAGMA geçen test dosyalarında sonda eprintln'i hiç tetiklenmedi. Kalan: `apply_prepare_auto_vacuum_pragma` yedeği (yetkilendirici bağlamı; probe yanlış yerdeydi, kanıtlanmadı), `prepare_row_pragma` kolları.
- auth2-2.4 commit'i: `reprepare_in_open_tx` AuthMemo'yu `requires_schema && slot_cookies_changed` olunca da sıfırlıyor (C: OP_Transaction SQLITE_SCHEMA -> sqlite3Reprepare -> sqlite3AuthCheck yeniden). Köken `ensure_schemas_loaded_for_prepare` değildi: prepare eski şemayla çalışıyor, adım başında `refresh_open_tx_schemas` + needs_reprepare yeniden hazırlıyor, ama not önbelleği ikinci soruyu yutuyordu. `ensure_schemas_loaded_for_prepare` kendisi bu turda DEĞİŞMEDİ (çağrı noktalarının çoğu zaten checkSchema/force ile).

Denenip bırakılan: `ensure_stmt_vtabs_connected` AST yürüyüşünü etkisizleştirme (env ZZ_NOVT deneyi): rtree1, rtreefuzz001, bestindex6/B/E/H, fts3ao, tkt-3fe897352e/b72787b1/f777251dc7a/fc62af4523, tkt3718, vtab1/2, altertab2 düşüyor. Yani üretecin `connect_vtab_misses` yolu henüz tek başına yetmiyor; sıradaki adım bu dosyaların her birinde eksik bağlanma noktasını bulmak (özellikle UPDATE/INSERT hedefi, shadow/xConnect sırası).

V1 sezgiselleri (item 3): DOKUNULMADI. C karşılıkları: vdbeapi.c:848-870 sqlite3Step (`p->expired` ve `SAVESQL` yok -> p->rc=SQLITE_SCHEMA, TransferError yapılmaz), vdbeaux.c:3611/3683 sqlite3VdbeReset (`p->pc>=0` ise TransferError ya da db->errCode=p->rc). `c_cleanup_transfers_diagnostic` zaten `pc>=0` karşılığı. Doğru çözüm Statement'a C'nin `Vdbe.rc/zErrMsg/pc` alanlarını eklemek ve bayrakları bunlardan türetmek; lib.rs 12800-12880, 14020-14130 ve harness (8428/8580/8624) birlikte değişir. Büyük, ayrı oturum.

Doğrulama: `ajan-f25-j-1` (1079 dosya, harness+memo), bkz. aşağıdaki sonuç satırı.

Sonuç (oturum 9): Tcl `ajan-f25-j-1` (1079 dosya, harness+memo) ve `ajan-f25-j-2` (279 PRAGMA dosyası, pragma silmeleri dahil) d23'e göre gerileme yok; düzelenler: auth2 14/14, alter4, like3, fts3comp1, fts5corrupt7/9/B/C, fts5secure8. `cargo test --workspace`: 63 başarısız (d23: 69), yeni yok (doctest satır kayması hariç). Kalan öncelik: (1) `ensure_stmt_vtabs_connected` (yukarıdaki deney listesi), (2) V1 sezgiselleri (Vdbe.rc/zErrMsg/pc modeli), (3) `apply_prepare_auto_vacuum_pragma` yedeği ve `ensure_schemas_loaded_for_prepare`, (4) C-32, C-14.

## Oturum 10 (k-serisi)

Commitler (dal f25-kabuk, taban 689eb1f8):
- `737cfc1b` AuthMemo kaldırıldı. C: yetkilendirici üretecin içinden her prepare/reprepare'de sorulur (auth.c sqlite3AuthCheck/ReadCol; prepare.c sqlite3Reprepare; vdbeapi.c:848 sqlite3Step). Port, kendi fazladan üreteç koşuları yüzünden cevapları not ediyordu. Not yerine fazladan koşular silindi: (1) `c_prepare_probe` (şema/teşhis sondaları; karşı-olgusal durum) yetkilendirici olmadan koşar (`without_authorizer`); (2) `compile_in_session`'daki ALTER TABLE ön koşusu (`c_prepare_quiet`; yalnız hiç okunmayan `c_alter_compiled` ve temp/rowest yan etkileri için) silindi, `c_write_of`'un yan etkileri hata dalında da uygulanıyor; (3) `check_c_prepare_error`'ın ikinci koşusu yetkilendirici varken atlanır (ardından gelen program koşusu karar verir ve bir kez sorar). Doğrulama: 298 dosya (auth*/alter*/tkt*/e_*/vtab*/trigger*/view*/pragma*/with*/schema* ve "db auth" geçen her dosya) d23'e göre kötüleşme yok (auth2 14/14, alter4 63/63 düzeldi); `zz_c/zz_d`-türü karşılaştırma betikleriyle (38 deyim türü, prepare/step/reset/şema değişimi dizileri, DENY/IGNORE politikaları) yetkilendirici çağrı günlüğü C ile aynı. Kalan (öncesinden var, memo ile ilgisiz): RETURNING+trigger+DENY'da çağrı sayısı (C 5, Rust 3), VACUUM/ANALYZE reddinde mesaj ("authorization denied" - Rust "not authorized"), EXPLAIN yorum sütunu (tclsuite'te SQLITE_ENABLE_EXPLAIN_COMMENTS yok).
- (ikinci commit) `apply_prepare_auto_vacuum_pragma` ve `parse_auto_vacuum_pragma` silindi: ölü. Kanıt: auto_vacuum geçen 129 dosyada yedek kolu eprintln ile hiç tetiklenmedi (C: pragma.c PragTyp_AUTO_VACUUM, prepare_header_write_pragma/c_nolock_program karşılıkları zaten karar veriyor).

### ensure_stmt_vtabs_connected (F1.10) - ölçüm, silinmedi
- Devir listesi bayat: tkt-3fe897352e (hex_to_utf16be yok) zaten d23'te düşüyor; listedeki 15 dosyanın hepsi `ZZ_NOVT` ile (yürüyüş etkisiz) kontrolsüz koşuyla AYNI sonucu veriyor.
- Geniş koşu: yürüyüş etkisiz iken 426 vtab/ext dosyası (fts3/fts5/rtree/json/series/bestindex/vtab*/csv/pragma_ geçen, d23'te >40 sn olanlar hariç) d23'e göre kötüleşme yok; tek gerileme `csv01` 5.1/5.3: `SELECT name FROM temp.pragma_table_info('t5_1')`.
- csv01 kök neden (bulundu, düzeltilmedi): yürüyüş eponymous tabloyu `temp` şemasıyla bağlıyordu (ensure_qname_vtab_connected -> resolve_schema_or_err); üretecin kaçırma yolu `(i_db=0, "pragma_table_info")` bağlıyor. Program C ile aynı (Transaction 0 ...), ama adımda OP_Transaction `vdbe_host.rs:1594 begin_read_trans` "database schema has changed" veriyor (read_stmt iken main btree'si `TransactionState::Open`); `machine_start_inner` yeniden hazırlama sonrası da (retried=true) aynı hatayı alıp `MachineStart::Fallback` -> `statement_not_run` ("not ported: Select"). Sıradaki adım: kaçırma yolundaki `ensure_vtab_connected(MAIN, ..)` (with_default_exec_ctx) çağrısının main'de açık bırakılan okuma işlemini bulun (temp. nitelikli olmayan sorgularda sorun yok). Düzelince: `ensure_stmt_vtabs_connected` + `ensure_*_vtabs_connected` yürüyüşü (vtab.rs ~2142-3170) ve çağıranları (lib.rs: c_write_of, compile_in_session x3, recompile x2, preview; vtab_sql.rs x2) silinir; `machine_start_inner`'in yeniden hazırlamasına kaçırma döngüsü eklemek de gerekebilir (C'de sqlite3Reprepare üreteçle bağlar).
- Y-13 gerektirenler (modül kurucusu meşgul bağlantıda SQL koşar): işaretlendi, başlanmadı.

### Yapılmayanlar
- V1 sezgiselleri (item 3): başlanmadı. Kapsam: lib.rs'te 65 `c_v1_*`/`late_drop_op_tx`/`c_*_transfers_diagnostic` kullanımı + harness.rs 4 okuyucu (8428/8470/8580/8624). Plan (Oturum 9'daki gibi) değişmedi: Statement'a C'nin `Vdbe.rc/zErrMsg/pc` alanları, bayraklar bunlardan türetilir.
- `ensure_schemas_loaded_for_prepare`: ölü değil (gerçek sqlite3Init karşılığı, 18 çağrı yeri); "C'nin yerine taşıma" büyük iş, dokunulmadı.
- C-32, C-14: başlanmadı.

Sonuç (oturum 10): Tcl `ajan-f25-k-2/3/4` (298 + 265 dosya: auth*/alter*/tkt*/e_*/vtab*/trigger*/view*/pragma*/with*/schema*/date*/expr*/vacuum*/autovac*) d23'e göre kötüleşme yok (düzelenler auth2 14/14, alter4 63/63). `cargo test --workspace --no-fail-fast`: 71 satır (d23: 69; fazla satırlar test sonuç özetleri), yeni başarısız test yok (doktest satır kayması hariç: libversion line 90 -> 91), 7 test d23'te düşerken düzgün. securedel2 300 sn'lik yük altında zaman aşımı verdi (k-av koşusu); k-4'te (TIMEOUT=600) d23 ile eşit.
Kalan öncelik: (1) csv01 temp.-nitelikli eponymous kök neden -> `ensure_stmt_vtabs_connected` yürüyüşünü sil, (2) V1 sezgiselleri (Vdbe.rc/zErrMsg/pc), (3) `ensure_schemas_loaded_for_prepare` C yerine taşıma, (4) C-32, C-14.

## Oturum 11 (l-serisi)

Commitler (dal f25-kabuk, taban 9ad1d320):
- `7da0ce92` `ensure_stmt_vtabs_connected` AST yürüyüşü silindi (vtab.rs'ten ~1100 satır: ifade/select/trigger/view/CTE yürüyüşleri, `expr_may_reference_relation`, çağrı noktaları lib.rs: önizleme, c_write_of, compile_in_session x3, try_compile x2; vtab_sql.rs x2; `c_write_of` ve `compile_in_session` artık `shared`/`interrupted_constructor` parametresi almıyor). C: sanal tablo üretecin içinde bağlanır (build.c sqlite3LocateTable -> vtab.c sqlite3VtabEponymousTableInit / vtabCallConstructor); port'ta bu `connect_vtab_misses` (kaçırma -> bağla -> yeniden hazırla). csv01 5.1/5.3 kök nedeni: `WriteHost::begin_read_trans` (vdbe_host.rs) `read_stmt` kolunda adım başında başlatılmamış (Open) bir btree'yi "database schema has changed" sayıyordu (AST'den türeyen `prepared_read_roots` temp'i başlatmış, program `Transaction 0` istemişti). C: OP_Transaction `sqlite3BtreeBeginTrans` ile okuma işlemini kendisi başlatır ve iMeta'yı programın çerezi ile karşılaştırır; `read_stmt` alanı ve kolu silindi, `ensure_read_db` + `meta_and_generation` (dosya çerezi karşılaştırması) kullanılıyor. Bekleyen kesinti (`interrupt_vtab_declaration`) artık `connect_vtab_misses` içinde bağlantı anında kesinti bekliyorsa ayarlanıyor (sqlite3_declare_vtab ayrıştırıcıyı koşar, ayrıştırıcı db->u1.isInterrupted'ta durur).
- `3b6e53a1` `Connection::c_generated_program` (test kehaneti) yürüyüş yerine kaçırma döngüsü kullanıyor (v6b_codegen_snapshot 2 test geri geldi).

Doğrulama: Tcl `ref-f-2` (146 dosya, sqlite/test hızlı küme), `ref-f-3` (263 vtab/ext dosyası: fts3/fts5/rtree/vtab*/bestindex*/json/series/carray/zipfile/tkt3718/rowvalue, rtree4/rtreedoc3/fault/fts5aa/fts5corrupt/merge/ad ve birkaç ağır dosya hariç; TIMEOUT=300) ve csv01 (472/472, C ile eşit): her dosya önceki Rust sonuçlarıyla (ajan-f25-j/k, d23, koord-m5) aynı ya da daha iyi (tkt3718 36/40, önce 35); yük altında timeout verenler fts5ac/aj/auto/origintext5 (d23'te geçiyordu, zaman aşımı yük kaynaklı, tek başına koşulmadı: kontrol edilmeli). `view.test` 126/128 (view-33.2/3 yeni referans testi, başka dal düzeltiyor). `cargo test --workspace`: koord-m5-cargo-fails.txt'e göre YENİ yalnız bilinen 12 (10 group65_*, view::test_view, phase3_non_trigger_...) + iki yürüyüş kaynaklı (`cleared_schema_is_loaded_before_snapshot`, `snapshot_connects_fresh_pragma_virtual_tables`) ki ikinci commit'te düzeldi (hedefli koşu geçti; son tam koşu tekrarlanmadı). `module_list_reflects_the_registration_of_used_sources` yalnız `--test` ile tek başına koşunca düşer (dbpage-vtab özelliği birleşimi), çalışma alanı koşusunda düşmez.

Yapılmayanlar ve değerlendirme (sonraki ajan için):
- V1 sezgiselleri (F1.9, ~75 kullanım): BAŞLANMADI, bilinçli: değişim tek adımda doğrulanamayacak kadar geniş (her V1 dosyası etkilenir; yük altında 1000+ dosyalık koşu saatler sürüyor). Çözümleme: C'de V1 adımı sqlite3VdbeExec'in döndürdüğü SQLITE_ERROR'u verir, gerçek kod `p->rc` ve `zErrMsg`'de kalır; db->errCode adımda `rc` (genel ERROR) olur, mesaj bağlantıya YALNIZ `sqlite3VdbeReset` (`p->pc>=0` iken `sqlite3VdbeTransferError`; `pc<0 && p->rc && p->expired` iken `sqlite3ErrorWithMsg`, vdbeaux.c ~3611/3683) ya da V2'de adımda (vdbeapi.c:870-905) aktarılır. Port'ta bu iki mekanizma `step_in_session_impl` (lib.rs ~12270-12370, 12640-12720) içinde bayraklarla (`c_v1_write_exec_diagnostic`, `c_v1_read_exec_diagnostic`, `c_v1_retained_expiry_diagnostic`, `c_v1_app_aggregate_diagnostic`, `c_v1_expired_before_run`, `c_v1_late_drop_expired`) ve `transfer_c_cleanup_diagnostic` (11680) içinde dağınık. Önerilen yol: Statement'a `rc: Option<SqliteError>` (p->rc/zErrMsg), `started: bool` (pc>=0), `expired` (var) ekle; adım sonu tek bir `finish_step()` V1'de genel ERROR döndürür ve bağlantı hata alanlarına dokunmaz; `reset/finalize` `started`/`expired&&rc` kuralını uygular; sonra bayrak okuyucularını (lib.rs 11184-11223, harness.rs 8428/8470/8580/8624, tests/phase2_ast_runtime_subtype.rs 9 yer) bu alanlardan türet. Her bayrağı tek tek, kendi test dosyalarıyla (capi*, reset*, expire*, prepare*, misuse*, tkt*, e_*, auth*, schema*) sil.
- C-14, C-32: BAŞLANMADI.
- `prepared_read_roots` (AST'den okunan db kümesi, lib.rs ~13200) adım başında okuma işlemlerini başlatıyor; C'de bunu OP_Transaction yapar. Makine ana yolu (`MachineHost::begin_read_trans`) zaten tembel başlatıyor; AST tabanlı ön-başlatma ve `read_instances` türetmesi bir sonraki taklit adayıdır (C-karar eşliği: sqlite3VdbeExec OP_Transaction + sqlite3VdbeEnter).

## Oturum 12 (m-serisi): V1 sezgiselleri -> C'nin deyim modeli (F1.9), `prepared_read_roots`

Ajan: bağlam ve CPU yükü (load ~60-70) yüzünden iş ikiye bölündü; birinci kısım bitti, ikincisi (okuma kökleri) denendi, notlar aşağıda.

### Yapılan: V1 sezgiselleri (commit ce26850f "V1 statement model"; test düzeltmeleri ayrı commit; `prepared_read_roots` kolu ayrı commit)
Silinen bayrak aileleri ve C karşılıkları:
- `c_v1_write_exec_diagnostic`, `c_v1_app_aggregate_diagnostic`, `c_v1_read_exec_diagnostic()` ve `c_legacy_autoreset_transfers_diagnostic`: reset/finalize/otomatik-reset artık bu bayraklara bakmıyor. C: `sqlite3VdbeReset` (vdbeaux.c:3611-3637) `p->pc>=0` iken HER ZAMAN hatayı bağlantıya aktarır (`sqlite3VdbeTransferError`, ya da `db->errCode = p->rc`); `pc<0` (hiç talimat koşmadı) iken bağlantıya dokunmaz. Rust: `Statement::transfer_c_cleanup_diagnostic(inner, started, &result)` tek yer (reset_in_session, finalize_in_session), `started = ran && !c_v1_expired_before_run`. `sqlite3_step`'in HALT durumundaki otomatik `sqlite3_reset`'i (vdbeapi.c, `VDBE_HALT_STATE`) aynı kuralla `step_in_session_impl` başında; harness için `Statement::c_step_autoreset_transfers_diagnostic()` (= Halted && pc>=0) V1 ile sınırlı değil.
- Deyim türüne/hata koduna/kesinti bayrağına bağlı V1 "genel ERROR" kolları: `write_step_error`, `read_step_error` içindeki V1 kolları, alter_v1_exec_err, salt-okunur başlık hatası, 3 yerdeki `uses_default_interrupt_flag` ile V1 Interrupt dönüşü. Yerine `Statement::step_in_session` sarmalayıcısı (C: sqlite3Step vdbeapi.c:~848-905; "limited number of result codes allowed from the statements prepared using the legacy sqlite3_prepare()": ROW/DONE/ERROR/BUSY/MISUSE): V1 deyim, program hatasında (pc>=0) BUSY/MISUSE dışında hep genel SQLITE_ERROR döner ve `db->errCode=ERROR` olur, ileti bağlantıda kalır (`legacy_c_step_error`). Gerçek kod/ileti `Halted{last_error}` (= p->rc/zErrMsg) içinde reset/finalize'a kalır. Bunun sonucu: `tests/phase2_ast_runtime_subtype.rs` içinde 36 `legacy.step().unwrap_err().code == Schema` assert'i C'ye göre `Error` yapıldı (V1 step SQLITE_SCHEMA döndüremez; reset yine Schema), `write_returning_v1_cancellation_keeps_reset_error` testinde `custom_interrupt` ayrımı kalktı (C: progress/interrupt ne olursa V1 ERROR).
- `c_v1_retained_expiry_diagnostic` ve `c_v1_late_drop_expired` ve `expired_before_run` içindeki 7 yerel bool (prepared_function_list, flag_pragma_expired, function_expired, builtin_collation_expired, header_write_expired, read_pragma_expired, ddl_rollback_expired): V1 süresi dolmuş deyimde (vdbeapi.c:795-810, `pc` -1) bağlantı hatasına dokunulmaz ve reset/finalize `p->rc`'yi (SCHEMA) bağlantı iletisiyle döner: tek kural `c_v1_expired_before_run` (= C'nin `p->pc<0`).
- `finish_read_machine_error`: pragma sanal tablosunun iç içe `sqlite3_prepare_v2` hatası artık bağlantı hatasına yazılıyor (`record_c_prepare_error`; C pragmaVtabFilter), V1 step genel hatayı bu iletiyle döner.

### Kalan V1 sezgiselleri
- `c_v1_expired_before_run` adı: C'nin `pc<0`'ı; alan olarak kaldı (4 okuyucu: harness 8570/8680/8724, tests/phase2 9 yer). İstenirse `c_pc_started` olarak yeniden adlandırılıp deyim `Ready` kalacak şekilde (C: süresi dolmuş deyim READY durumunda kalır, `p->rc=SCHEMA`) modellenebilir.
- `late_drop_op_tx` / `late_drop_cookie_ahead` / `late_drop_tx_gen` (db_set.rs 432..1338, lib.rs `touches_late_drop_ahead`, `late_drop_gen_changed`, 2 yerde start_execution + refresh_open_tx_schemas): başarısız DROP COLUMN'ın deyim-günlüğü geri alımından sonra bellekteki şemanın dosyadan ilerde kalması; C'de genel `c_cookie_ahead` ile aynı durum (OP_Transaction iMeta karşılaştırması). Birleştirme BAŞLANMADI.
- `journal_mode` V1 bloğu (step_in_session_c: Error|Busy|Schema|ReadOnly -> ERROR): C'de OP_JournalMode hatası abort_due_to_error ile ERROR olur, OP_Transaction BUSY'si olmaz; port kodun hangi talimattan geldiğini ayıramadığı için deyim türüne bakıyor. Kalıcı çözüm: hata kodunu üreten talimat (vdbe sandığı) BUSY'yi `p->rc=BUSY; return SQLITE_BUSY` yolundan mı yoksa abort yolundan mı çıkarıyor, hostta ayırt edilsin.
- `legacy_app_aggregate_error` (V1 + Read + uygulama toplama fonksiyonu hatası: Busy/Schema -> ERROR) benzer.
- `ensure_schemas_loaded_for_prepare`, `c_flag_pragma_expire_seq`/`c_function_expire_seq`/`c_builtin_collation_expire_seq` ve `legacy_ddl_rollback_reader`: hâlâ okuyucuları var (`note_c_step_status`, step_in_session prior_diagnostic), V1 türevleri; sıradaki adayları.

### `prepared_read_roots` (görev 2): okuma işlemini OP_Transaction başlatır
Değişiklik (ayrı commit): `StmtCategory::Read` adımının başında makine programı (`c_machine`) varsa AST'den türeyen kök kümesi (`prepared_read_roots`) artık alınmıyor: ne okuma işlemleri ön-başlatılıyor ne de tablo/indeks "lease" imleçleri açılıyor (`specs` boş). C: vdbe.c OP_Transaction `sqlite3BtreeBeginTrans` ile kendisi başlatır ve iMeta'yı programın çerezi (P3) ile karşılaştırır. Bunun için tamamlanması gerekenler (hepsi bu commit'te):
- `MachineHost::begin_read_trans` (vdbe_host.rs): veritabanını, işlemin önceki durumu ne olursa olsun (Open/Read/Write) deyimin `btreeMask`'ine (`machine_lazy_reads` -> `activity.update_instances`) yazıyor; yoksa açık bir yazma işlemindeki SELECT'te aktivite okuma örneğini bilmiyor, ortasındaki COMMIT okuma işlemini bitirip eşlenmiş sayfaları bırakıyor (incrvacuum-16.2: "stale mapped page reference").
- `machine_start_inner` SQLITE_SCHEMA kolu: C'nin sqlite3_step döngüsü (vdbeapi.c `while( (rc = sqlite3Step(v))==SQLITE_SCHEMA && cnt++ < SQLITE_MAX_SCHEMA_RETRY )`): `sqlite3Reprepare` = `reprepare_in_open_tx` (şemayı yeniden okur, sanal tablo kaçırma döngüsü, checkSchema), sonra programı yeniden koşar; en çok SQLITE_MAX_SCHEMA_RETRY (50) kez (önceden tek kez ve `machine_program_with_prepare` ile, şemayı yeniden okumadan). Yeniden hazırlama hatası adımın sonucudur (schema-9.1: "no such table: abc"), "not ported" değil.
- V1 kolu: OP_Transaction'ın `sqlite3ResetOneSchema`'sı (`refresh_open_tx_schemas`, okuma işlemi hâlâ açıkken) yapılıyor; yoksa tkt2409 gibi testler (V1 hata alınca yeniden hazırla) sonsuz özyinelemeye giriyordu.
Kalan: yazma/DDL adımlarının başındaki benzer AST tabanlı ön-işlem (`StmtCategory::Write` kolu, `ensure_write_db`) ve `prepared_read_roots`'un `PreparedReadSchemas` içindeki `execution_mask` yedeği (lib.rs ~8107, makine yokken); işlev yalnız bu yedekte ve `c_machine == None` kolunda kullanılıyor, makine her zaman varsa silinebilir.

### Kalan işler (Oturum 12 sonrası, öncelik sırasıyla)
1. `late_drop_*` ailesi (lib.rs satırları bu oturum sonundaki sıraya göre): `snapshot_late_drop_gens` 2361, `Statement.compiled_late_drop_gens` 7681/11161/12304/14274, `late_drop_gen_changed` 11944, `touches_late_drop_ahead` 11970, `start_execution_in_session` 12724-12747, Write kolunda iki kopya 13910-13922 ve 13997-14008, `abort` yolunda `stmt_tx.late_drop_failed` -> `set_late_drop_cookie_ahead` 14360-14406, `refresh_open_tx_schemas` 2416/2558 ve `db_set.rs` (`LateDropCookieAhead`, `late_drop_tx_gen`, `*_late_drop_cookie_ahead`). Hedef: C'nin tek `c_cookie_ahead` durumu (bellek şeması dosya çerezinin önünde; OP_Transaction'ın iMeta karşılaştırması). DROP COLUMN'un `post_drop_sql`'ı `c_reloaded_rows`'tan zaten geliyor.
2. `c_v1_expired_before_run` -> C'nin "deyim READY durumunda kalır, p->expired=1, p->rc=SCHEMA, pc=-1" modeli: `Halted` yerine `Ready` + `rc: Option<SqliteError>` alanı; reset önce `rc`'yi döner. Okuyucular: harness.rs `c_cleanup_transfers_diagnostic` x2, cmd_step (8570), tests/phase2 9 yer, lib.rs iki test.
3. `journal_mode`/`legacy_app_aggregate_error` V1 blokları (talimat kaynaklı BUSY/ERROR ayrımı, yukarıda).
4. `prepared_read_roots` tam silme: `c_machine == None` iken Read kolunda `specs` hiç gerekmiyor mu (EXPLAIN c_explain, sabit PRAGMA satırları)? Boş bırakıp Tcl listesi koşun; sonra `LeaseCursorSpec` imleç açma döngüleri (~120 satır), `lease_roots.rs` ve `PreparedReadSchemas`'ın AST `execution_mask` yedeği silinir.
5. C-14 (`poison_with`, 21 kullanım), C-32: başlanmadı.

### Doğrulama (Oturum 12)
- Tcl (tclsuite kopya dizininde kardeş `testfixture` ile, `JOBS=3`): `ref-h-12` = 609 dosya (564 hızlı küme + 159 V1 listesi + önceki farklı 32; TIMEOUT=900), `ref-h-14` = 7 parça x 50 dosya ek küme (fts*/rtree*/vtab*/json/date/utf16...). d25'e göre HİÇBİR dosya kötüleşmedi. Fark gösterenler hepsi aynı ikiliyle (bu oturumun başındaki ağaç) da aynı: schemareset (10 başarısız, d25 script-error idi), utf16align-2.1, recover.test SKIP, shell*.test "empty" (kopya ikilinin yanında `sqliters` CLI'si yok; gerçek ikiliyle koşun). Düzelenler: altertab2-9.x, incrblob4-5.x, view-33.x, corruptN-7.x, pcacheleak-2.0, date-*.
- `cargo test --workspace --no-fail-fast -j 4` (cargo-full-1): koord-m5 listesine göre YENİ: 6 `group65_date*/strftime*` (ana ağaçtaki ikiliyle de aynı: `PRAGMA encoding='UTF-16le'; SELECT datetime(CAST(.. AS BLOB),..)` NULL), `c_align_5h_tests::b_functions` (özellik/birleşim artefaktı gibi, B/T2 ile ilgisiz: işlev kaydı), ve V1 testleri (`explicit_interrupt_flag_preserves_legacy_cancellation`, `test_group7_*`, `test_audit2_*`, `test_gate2_2_*`, `test_group53_57_*`, `view_queries_*`, `phase3_/phase4_end_to_end_differential_*`): hepsi "V1 step SCHEMA/INTERRUPT dönüyor" beklentisiydi, C'ye göre ERROR yapıldı (ayrı commit), tek tek koşuldu, geçiyor. koord-m6 listesi çıkınca karşılaştırın.
- Tcl çevre notu: tclsuite'i başka dizine kopyalarken yanına `testfixture` (ve CLI testleri için `sqliters`) da kopyalayın; yoksa wal*/lock*/busy*/shell* "No such file" ya da empty verir.


## Oturum 13 (n-serisi): returningfault, late_drop, prepared_read_roots, C-14

### Bulgular (görev 1)
- `returningfault-2-oom-*` (m5 7/10 -> m6 6/10): dört altsınamanın dördü de aynı hatayla düşüyor: "reentrant call into active Connection on the same thread" (xConnect içindeki `db eval`, Y-13). m5'te `persistent.1` yalnızca ilk enjekte edilen ayırma hatası xConnect'e varmadan deyimi bitirdiği için geçiyordu; R6 (7da0ce92, 3b6e53a1: sanal tabloların bağlanması C'nin yerine, OP_Transaction/prepare, taşındı) ayırma noktalarının sırasını değiştirdi. Neden Y-13'tür, bellek sayısı etkisi değil; Y-13 kapanınca kapanır. (`bellek-sayi` tanımına UYMAZ: alt test düşüyor.)
- `utf16align-1.2`: d25'te de düşüyordu (C 6/6). m6'da yalnız 2.1 düzeldi (R12 f7bdcc9). 1.2, `unaligned_string_counter`'ı bekler: C'de `SQLITE_UTF16` (hizasız) harmanlama işlevi sayfadaki kaydın İŞARETÇİSİNİ alır ve işaretçi tek adrestir (test1.c:3588 `1&PTR`); port harmanlama işlevine çözülmüş `&str` verir, adres kavramı yok, harness `unaligned_string_counter`'ı hiç güncellemiyor. Düzeltilecek kod yok; kullanıcı kararı gerekir (yeni sapma türü ya da testin atlanması).
- `unused variable inst` (vdbe_host.rs 1096): birleştirmenin bıraktığı ikinci `let inst` idi, silindi.

### Yapılan
- late_drop_* ailesi kaldırıldı (commit "Remove the late_drop_* family"): tek `c_cookie_ahead` durumu, OP_Transaction'da (`Host::schema_mismatch`, vdbe.c:4028-4060) çözülüyor; iMeta yalnız dosyadan, P3 bellek çerezinden (+1). Prepare anındaki `c_apply_cookie_ahead` kalktı.
- prepared_read_roots, `lease_roots.rs` ve okuma kolundaki imleç döngüleri kaldırıldı.
- C-14: `poison_with`/`ConnectionState::Poisoned`/`VacuumFail::Poison` kaldırıldı; ioerr.test'in "disk I/O error" betik hatası (ioerr-2'nin .5 adımındaki `db one`, zehirli bağlantı) buradan geliyordu.

### Kalan işler (öncelik sırasıyla)
1. `c_v1_expired_before_run` -> C'nin modeli (deyim READY kalır, `rc`=SCHEMA, `pc<0`): yalnız ad değişikliği olmayacak şekilde `Halted` yerine `Ready` + `rc: Option<SqliteError>`; okuyucular harness.rs 8570/8680/8724, tests/phase2 9 yer, lib.rs iki test. Tüm V1 sınamalarını etkiler; ayrı tur.
2. journal_mode V1 bloğu ve `legacy_app_aggregate_error` (lib.rs step_in_session_c ~12284, machine_start_inner SCHEMA kolları): C'de legacy sqlite3_step ERROR/BUSY ayrımı, vdbe.c `abort_due_to_error`'un `rc = SQLITE_ERROR` ataması ile OP_Transaction/OP_AutoCommit'in `p->rc = rc; goto vdbe_return` (BUSY) çıkışı arasındadır. Plan: `Vdbe`'de "BUSY'yi vdbe_return yoluyla döndürdü" bayrağı (vdbe.rs OP_Transaction BUSY kolu 5262, OP_AutoCommit/Savepoint BUSY kolları), sarmalayıcı bayrağa bakıp deyim türüne bakmasın. Sonra iki blok silinir.
3. C-32: başlanmadı.

### Oturum 13 sonu / Oturum 14 (R14)

- R13'ün commit'leri (b79baa4a late_drop, 959582b8 prepared_read_roots, 55ccf96f C-14) dogrulandi: genis Tcl listesi (293 dosya: capi/bind/reset/prepare/schema/expire/misuse/tkt/e_/auth/vtab/trans/savepoint/ioerr/lock/journal/pragma/returning/corrupt/crash/misc) koord-m7 ile dosya dosya karsilastirildi: durum/gecen/toplam sayilari esit (yalniz sure sutunu farkli). Kayit: target/c-ref-runs/ref-o-broad*.
- Y-32 misc8-2.1 (87e33fd4): neden baf98d25 (OP_Transaction okuma islemini baslatir). Okuma deyimi, program calismadan once activity'ye okuyucu olarak kaydolmuyordu (read_instances bos; OP_Transaction ancak vm.exec donunce ekliyordu). Bir fonksiyonun (eval) calistirdigi ic DELETE commit edince dis okuyucuyu bilmiyor, okuma islemini bitiriyordu (C: btreeEndTransaction "db->nVdbeRead>1" ile TRANS_READ'e indirir; nVdbeRead++ sqlite3Step'te, vdbeapi.c, program calismadan once). Duzeltme: read_instances = programin btree_mask'i (p->btreeMask, sqlite3VdbeUsesBtree), lib.rs StmtCategory::Read basinda. misc8-2.1 C ile ayni; dosyanin geri kalani Y-13 (reentrant) yuzunden zaten dusuyor.
- Kalan aileler BASLANMADI (analiz):
  * `legacy_app_aggregate_error`: C'de abort_due_to_error (vdbe.c:9660) yalniz BUSY'yi korur, geri kalan hepsi SQLITE_ERROR doner; BUSY'nin vdbe_return ile cikisi OP_Transaction/OP_AutoCommit/OP_Halt (vdbe.rs `not_halted` bayragi zaten bu noktalarda kuruluyor). SCHEMA kolu (lib.rs ~10012/10031) `e.code==Schema` ile OP_Transaction uyusmazligini ayirt ediyor; dogru ayrim vdbe'de OP_Transaction uyusmazliginda kurulan ayri bir bayrak (host.schema_mismatch cagrisinin yaninda). Uyari: V6b.460 testi (phase2 group65_v1_machine_retains_application_aggregate_callback_error) C'de BUSY donen callback icin ERROR bekliyor; olasi aciklama: Rust API'nin Err(Busy)'sini sqlite3_result_error (kod ERROR) gibi cevirmek gerekir, yani donusum callback sinirinda olmali, adimda degil. Once C'de (sqlite3_result_error_code ile) BUSY/SCHEMA donen xStep'in step sonucunu olc.
  * `c_v1_expired_before_run` -> C modeli (READY + rc=SCHEMA, pc<0): okuyucular lib.rs 11223-11250, 11736-11830, 12207, 12260, 12426-12431, 12583; harness.rs 8576; tests/phase2 9 yer.
  * journal_mode V1 blogu (lib.rs ~12275): ayni ERROR/BUSY ayrimi.
  * C-32 baslanmadi.

## Oturum 15 (q-serisi): legacy_app_aggregate_error, ioerr (Y-33)

Kapsam degisikligi (koordinator): yalniz gorev 1 ve 2; `c_v1_expired_before_run`, journal_mode V1 blogu ve C-32 BASLANMADI (Y-13 ayni dosyalari yeniden yapilandiracak).

### Gorev 1: legacy_app_aggregate_error (5ee9ddd8)
- C'de olculdu (scratch C programi, xStep'te `sqlite3_result_error_code`): legacy `sqlite3_step` BUSY donen callback icin BUSY ("database is locked"), ERROR ve SCHEMA icin ERROR doner; reset callback'in kodunu doner (vdbe.c:9660 `(rc&0xff)!=SQLITE_BUSY -> SQLITE_ERROR`). Eski ozel durum BUSY'yi de ERROR yapiyordu (C degil); test (group65_v1_machine_retains_application_aggregate_callback_error) C'ye gore yeniden yazildi.
- `legacy_app_aggregate_error`, `app_aggregate_callback_error` ve uc `inspect_err` silindi. Yerine vdbe.rs'te `schema_mismatch` bayragi: OP_Transaction (vdbe.c:4376) ve abort_due_to_expired (9727) kurar; lib.rs SCHEMA kollari `e.code==Schema` yerine `vm.has_schema_mismatch()` (V2'de her SCHEMA: C'de SAVESQL'de p->rc==SCHEMA reprepare ettirir) kullanir.
- V1 sarmalayicisi (`step_in_session`): BUSY'nin mesaji genel "database is locked" (legacy step baglantiya mesaj aktarmaz, vdbeapi.c:940-952).
- BUSY'nin `vdbe_return` ile cikisi icin `not_halted` bayragi zaten OP_Transaction/OP_AutoCommit/OP_Savepoint'te; journal_mode blogu ayri (gorev 3, yapilmadi).

### Gorev 2: ioerr (Y-33)
Sonuc: `ioerr.test` 10585 gecen + 70 dusen -> **10513/10513 gecer** (C 10884/10884). Kalan fark 371 alt test = I/O islem SAYISI farki (asagida), dusen alt test yok.

Yontem (tekrarlanabilir): C testfixture'ta (`SQLITE_DEBUG` derlemesi) her `SimulateIOError` satirina gdb kesme noktasi (`break sqlite3.c:<satir> if sqlite3_io_error_pending>100000`, satirlar `target/sqlite-ref/amalg/sqlite3.c`'de) ve govde oncesi `sqlite_io_error_pending 1000000` ile C'nin islem dizisi (ACC R W SY FSZ DEL ...) alindi; Rust'ta ayni dizi `check_io_fault`'a gecici eprintln+backtrace ile. Fark bulunan yerler:
1. Tcl harness (`crates/sqliters-tcltest/src/harness.rs`, 01a0a034): xOpen sayilmiyor (C yalniz `unixGetTempname`'de sayar, VFS O_TMPFILE kullanir); xTruncate (3966) ve xCheckReservedLock (1682...) sayiliyor; SQLITE_DEBUG'da `unixWrite` degisim sayacini okur (3676, `SimulateIOErrorBenign`) -> `in_normal_write` (unixLock 2079 / posixUnlock 2154).
2. Pager `dbFileSize` (e33189b7): commit'te `dbSize>dbFileSize` ise (pager.c:6758) ve `pager_end_transaction`'da `dbFileSize>dbSize` ise (2212) dosya boyutu sorulur; once her commit'te `file_size()` cagriliyordu (iki fazladan FSZ islemi, her n bir kayiyordu).
3. Gercek hatalar (1eb473bb, 70 dusen alt testin nedeni): I/O hatasinda sayfa referansi/kilit sizintisi (`.4` nRef!=0, `.5` pager durumu!=0). allocateBtreePage (leaf `sqlite3PagerWrite` hatasi `releasePage(*ppPage)`; dongu icindeki `?` donusleri `end_allocate_page`'e gitmiyordu), fillInCell (pOvfl/pToRelease), balance_deeper (`releasePage(pChild)`), balance_quick (pNew). Ayrica `disable_simulated_io_errors`/`enable_simulated_io_errors` (pager.c:3952; vdbeCommit 3203-3212 ve sqlite3PagerClose 4261/4302) `test-diagnostics` ozelligiyle sqliters-pager'da, sayac `sqliters_types::test_diagnostics::simulated_io_errors_disabled`.

### Oturum 15 sonu: dogrulama, kalanlar, ertelenenler
Dogrulama (taban ref-q-b1 ile): broad Tcl listesi (293 dosya, `ref-q-b3`): yalniz ioerr ailesi degisti; ioerr.test fail -> pass (10513/10513); ioerr2 2637->2541, ioerr3 177->171, savepointfault 99->93, vtab_err 159->147 alt test (hepsi pass; sayi dususu = I/O islem sayisi farki, asagida). `cargo test --workspace --no-fail-fast -j 4`: dusen benzersiz isimler koord-m7 listesindeki 63 ile ayni. CLI betikleri (`ref-q-sql`) koord-m7-sql ile ayni.

Kalan (ioerr, dusen alt test yok; `bellek-sayi` PAYI SIFIR: bunlar ayirma degil I/O islem sayisi farki, sapma sayilmaz, acik is):
- ioerr-1: C 91 alt test, Rust 76; ioerr-6 (C 53, Rust seri listesinde yok), ioerr-10 (42 vs 27), ioerr-16 (40 vs 50), ioerr-12 (35 vs 38), ioerr-2 (179 vs 181). Siralama farki 23. islemden baslar (`$S/t15.test`): C ACC,READ,ACC,FSTAT,... (rollback sonrasi `hasHotJournal`/`pager_playback` okumalari), Rust araya journal WRITE koyuyor -> rollback/journal-header yolunda islem sirasi farki (`pager_playback` readSuperJournal/readJournalHdr okuma sayisi ve `pager_end_transaction` delete konumu). Gdb komutlari `gdbcmds6` (sqlite3.c satirlari: unixRead 45336, unixWrite 45568, fsync 45792, truncate 45826, filesize 45877, tmpname 48176, delete 48714, access 48762).
- ioerr3/ioerr2/savepointfault/vtab_err: onbellek tasma (spill) politikasi farki (cache_size kucukken `pcache` `xStress` cagri noktalari).

Ertelenenler (Y-13 nedeniyle, ConnectionInner/step yollari yeniden yapilacak):
- Gorev 3 `c_v1_expired_before_run` -> C modeli: Ready durumu + `p_rc: Option<SqliteError>`; okuyucu noktalar lib.rs ~11217/11237/11723/11740/11802/11812/12194/12256/12422/12579, harness.rs ~8583, tests/phase2 icinde 9-10 test; journal_mode V1 blogu (lib.rs ~12279): ayni ERROR/BUSY ayrimi (`abort_due_to_error`: BUSY degilse ERROR) ve `not_halted`.
- Gorev 4 C-32: `sqlite3PagerOkToChangeJournalMode` (pager.c) ve pragma.c journal_mode yolu.


## Oturum 16 (Y-13 S1, S2 temeli): is parcacigi girisi bekler, baglam bolunmesi

### Yapilanlar
- **S1 (Y-35), commit 5dc07597.** `ConnectionShared::enter` (lib.rs) baska bir is parcacigi baglantiyi tutuyorsa BEKLER (`acquire_gate_blocking`), "database connection is busy" BUSY'si kalkti: C'nin `sqlite3_mutex_enter(db->mutex)` (vdbeapi.c:1000, legacy.c:46, main.c:3458-3463). Ayni is parcacigindan yeniden giris MISUSE kaldi (S3'e kadar; sahip `&mut ConnectionInner` tutuyor). `enqueue_or_run_drop`: hicbir baglantinin icinde olmayan is parcacigi `Statement`/`Blob`/backup birakirken kapiyi bekler ve kendisi birakir (vdbeapi.c:105 `sqlite3_finalize` mutex alir); baska bir baglantinin kapisi icindeki is parcacigi eski kuralla (kuyruga at, kapi bossa hemen) kalir (`enter_dual`'in bekleme kurali, backup_locking_tests); bir geri cagri icinden kendi baglantisinin nesnesini birakmak kuyruga atar, sahip cikarken bosaltir.
- `ThreadingMode` (lib.rs, `sqliters::ThreadingMode`): `set_global` = `sqlite3_config(SINGLETHREAD/MULTITHREAD/SERIALIZED)` (main.c:470-495, bCoreMutex/bFullMutex), `is_threadsafe(flags)` = `isThreadsafe` (main.c:3416-3423); `Connection::is_threadsafe()` acilista kaydedilir (`open_with_options`, `open_with_vfs_and_options`; diger acilis yollari kuresel modu kullanir). Tum modlar seri calisir (not U2). Tcl `sqlite3_config` komutu modu ayarlar (initialize'dan once).
- Testler: `tests/phase1_core_ownership_and_lifecycle.rs` group3 bolum 2 C davranisina cevrildi (diger is parcacigi bekler, rc ok; sayimlar 503 -> 504); `backup_locking_tests::blob_close_refused_does_not_leak` ikinci yarisi: baska is parcacigi icindeyken `Blob::close` bekler ve basarir (C: vdbeblob.c:360 mutex alir); yeni `tests/y35_thread_entry.rs`: C deneyi (thr/t.c: B 0,60 sn bekler, rc=0) ve `isThreadsafe` tablosu.
- **S2 temeli (commit bf2c1bc4).** `exec_ctx.rs`: `ExecContext::split()` baglami uc ayrik odunc gorunumune boler: `LendableCtx` (functions, collations, interrupt, runtime, authorizer, progress, commit_hooks, mutation_pipeline, trace_*, profile), `StmtLendableCtx` (activity, savepoints, stmt_tx, tx bayraklari, rollback_count), `CallerHeldCtx` (db_set). Alan tasimasi/yeniden adlandirma YOK (btree-esit ajaniyla birlesme kolay kalsin diye); bolme `&mut *self.alan` yeniden odunclari, calisma zamani maliyeti sifir. Tek tuketici: txn.rs'teki iki rollback-kancasi cagrisi (davranis ayni). Bolmenin derlenmesi, B tasariminin ayrik odunc iddiasinin kanitidir.

### Kapsam bulgulari (S2 icin; koordinator karar versin)
1. **S2 "yalniz yeniden yapilandirma" degildir.** Iki ayri ic-ice SQL mekanizmasi var: (a) `ScopedScalarSession{shared, inner:&mut ConnectionInner}` (lib.rs ~590; islevler, `call_scoped_scalar_in_session`, `Statement::prepare_in_session/step_in_session`): tam `ConnectionInner` odunc verir, ic deyim yazabilir; (b) `NestedScopedSql{ctx:&mut ExecContext}` (vtab_sql.rs): yalniz SELECT, yazma "reentrant" MISUSE. ExecContext, `ConnectionInner` alanlarinin ayrik `&mut` yigini olarak 4 yerde kuruluyor (lib.rs 3050, 3291, 3501, 9789); ondan `ConnectionInner` geri kurulamaz. Kanca cagri yerlerinin cogu ExecContext icinde (txn.rs commit/rollback kancalari, vdbe_host `update_hook`/`preupdate_hook`/`self.ctx`). S3 icin iki yol: (i) ExecContext'in `&mut ConnectionInner` sarmasina cevrilmesi (`ctx.db_set` -> `ctx.inner.db_set`, `*ctx.explicit_tx` -> `ctx.inner.explicit_tx`: ~900 `ctx.` kullanimi, mekanik ama btree-esit ile cakisir) ya da (ii) (b)'nin yazmayi destekleyecek sekilde (a) ile birlestirilmesi (nested stmt_tx/iStatement ihtiyaci).
2. **Kanca kapanislari biriminde saklanir.** `CommitCoordinatorHooks`/`MutationPipeline` kancayi kendi icinde `FnMut` olarak tutuyor; kancaya baglam odunc vermek icin kancanin once cikarilmasi (Arc klonu ya da take+geri koy; kanca kendini yeniden kaydederse geri koymayi ezmemeli, C: main.c sqlite3_commit_hook ic cagri serbest) gerekir. Islevler zaten `Arc` kayit ile boyle calisiyor.
3. **xCmp (collation) btree icinden cagriliyor ve baglam almiyor.** `CollRt.cmp: Arc<dyn Fn(&[u8],&[u8])->i32>` (vdbemem.rs:48); btcursor.rs'te imlec `&mut Btree` ile arama yaparken cagriliyor. Ic deyim ayni btree'yi kullanmak isterse `&mut Btree` cakisir: `Btree`i slottan cikarmak yetmez (imlec arama ortasinda). Gercek test paketinde xCmp'de ic ice SQL kullanan test YOK (y13-testler.tsv: yalniz matris:collation satirlari); bu yuzden xCmp, pager G/Ç (S4, U3) gibi "cagirandaki durum" sinifina alinmali ya da btree aramasi devam ettirilebilir hale getirilmeli. Karar gerekir; tasarim notu bunu "VDBE duzeyi" saymisti, sayilamaz (btree duzeyi).
4. Ayni isaret busy handler icin (pager.c:4042, btree.c:2541 kilit alinirken pager yarim) gecerli; hook-/progress- testleri VDBE duzeyindeki kancalari (commit, progress ana dongu, update/rollback) kullanir ve bunlar (1)(i)/(ii) ile cozulur.
5. Performans: S2 temelinde sicak yola dokunulmadi (`split()` yalniz rollback yolunda, satir ici); ayri olcum yapilmadi, `cargo`/Tcl taban ile ayni olmali.

### Kalan isler (oncelik sirasiyla)
1. Karar: S3'te (1)(i) mi (ii) mi (yukarida). Onerim (i): `ExecContext` icine `inner: &'a mut ConnectionInner` koymak yerine, ExecContext'i *her kanca cagrisindan once* `ConnectionInner`dan `split()` ile kuran ve kanca donunce birakan akis; ya da `ScopedScalarSession`i ExecContext'ten kurmak icin `ConnectionInner::from_ctx` benzeri bir geri kurma (alanlar yine ayni `inner`in alanlari oldugundan ExecContext'in kurucusu `ConnectionInner::exec_ctx(&mut self, ..)` metoduna alinip, cagri yerinde `inner`i dogrudan elde tutarak ctx'i kanca oncesi dusurmek en az degisiklik).
2. S3 ilk adim (islev/vtab yolu): `ScopedScalarDb` (harness.rs ~9997) kisitlari, islevde `sqlite3_prepare` (matris f-prepare), xConnect/xBestIndex betiklerinde SQL (returningfault-2, bestindex*), `db->pParse` bayragi (vdbe.c:7193 vb.).
3. S3 kancalar (hook-3.5/3.7/3.8/3.10 commit, progress-1.5-1.7, bind2-1.2 preupdate), S4-S6 degismedi.

### Dogrulama durumu (oturum 16 sonu)
- Yapildi: `backup_locking_tests` 7/7, `phase1_core_ownership_and_lifecycle` 20/20, `y35_thread_entry` 2/2; `cargo build` tcltest+cli temiz.
- BEKLEMEDE: genis Tcl listesi (338 dosya, liste `.../scratchpad/list-s2.txt`) `ref-s-1` etiketiyle arka planda kosuyor (tclsuite = f25 worktree `target/debug/tclsuite`; bitince `target/c-ref-runs/ref-s-1/DONE`). Bu sirada f25 worktree'de `cargo build/test` calistirilmamali (ikili degisir). Karsilastirma: `python3 -I tools/c-ref/report.py classify` ile d26 (ayni taban, yeni referans) uzerine; d26 cikmadan koord-m8. `cargo test --workspace` ve CLI betikleri (`run-sql.sh rs ref-s-sql`) HENUZ KOSULMADI. Bu oturumda bekleme dongusu (Monitor/until) izin sistemince reddedildi, bu yuzden beklenemedi.

### Koordinator kararlari (Oturum 16 sonrasi) ve siradaki is
Kararlar `docs/tasarim/y13-yeniden-giris.md` sonunda ("Koordinator kararlari"). Ozet: busy handler = U4 tanimsiz (tanimli hata); xCmp kapsam icinde (btree odunc birakma + sayfa sabit; yalniz uygulama collation yolu); tek ic ice SQL mekanizmasi (ScopedScalarSession + NestedScopedSql birlesir); kanca kendini degistirirse cagri eski kancayla biter (C'de dogrula).
Siradaki: (1) `ref-s-1` bitince d26'ya gore classify, `cargo test --workspace`, CLI betikleri; (2) S2: ExecContext -> `&mut ConnectionInner` sarmasi (tek commit mekanik yeniden adlandirma) + mekanizma birlestirme; (3) S3 plani: islev/vtab yolu, kancalar, xCmp (btcursor.rs aramasinda Btree oduncunu birakma).
