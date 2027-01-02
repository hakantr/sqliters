# Yol haritası: tek C yolu, tam özellik, C'den hızlı

Bu plan 2026-12-02'de yeniden kuruldu. Önceki planların (`implementation_plan.md` v16, `benchmarks/yol_haritasi_ve_plan.md`, `ileriPlanlama/`) yerini alır. Eski planlardaki güvenlik, VFS ve doğrulama kuralları geçerliliğini korur. Değişen şey yürütme mimarisi ve iş sırasıdır.

Her maddenin bir kimliği vardır (F1.3 gibi). Biten madde `[x]` yapılır ve yanına commit kimliği yazılır. Nerede kalındığını `docs/DURUM.md` gösterir.

## Fazlar

| Faz | Amaç | Çıkış koşulu |
|---|---|---|
| 0 | Zemin: trunk referansı, belgeler, tek hatlı koşucu, taban ölçüm | Taban tablosu kayıtlı |
| 1 | Tek C yolu: motorun kaldırılması | Motor kodu yok; motora düşüş yok; denetim tabanın altında değil |
| 2 | 3.54.1 → trunk farkının portu | Değişen her C dosyasının karşılığı port edildi |
| 3 | Feature altyapısı (C derleme seçenekleri ↔ Cargo) | `compile_options` feature'lardan üretiliyor; profiller C karşılıklarıyla eşleşiyor |
| 4 | Eksik C özelliklerinin portu | `docs/OZELLIKLER.md`'de "yok" kalmadı (karar ve kapsam dışı hariç) |
| 5 | CLI ve araçlar | C kabuğunun bütün komutları; analyzer, sqldiff, dbhash |
| 6 | Test paketinin tamamı | C'de geçen her test dosyası Rust'ta aynı sayılarla geçiyor |
| U | C eşliğinden hemen sonra: upstream hata, şikâyet ve istek ön raporu | Liste ve ön rapor hazır; kullanıcıyla madde madde görüşülmek üzere sırada |
| G | Uygulama tam çalıştıktan sonra: bellek ve disk güvencelerinin C düzeyine çıkarılması | Bilinçli sapma listesindeki `bellek-*` kayıtları kapandı ya da gerekçeyle kaldı; gerçek OOM ve disk dolması testleri temiz |
| 7 | Performans ≤ C | Her iş yükünde süre ≤ C; bellek ve ikili boyutu raporlu |
| 8 | Kapanış ve ileri sürüm | İkili küçültme; `docs/ILERI_SURUM.md` işleri |

Sıra gerekçesi:
- Faz 1 önce gelir, çünkü silinecek motora trunk yaması ya da `cfg` kapısı eklemek boşa iştir.
- Faz 2, C yolundaki dosyalar için Faz 1 ile iç içe yürüyebilir. Bir yol hâlâ motordaysa, o yolu ilgilendiren trunk değişikliği o yol taşındıktan sonra yapılır.
- Faz 3'ün iskeleti Faz 4'ten önce kurulur.

---

## Faz 0 — Zemin

- [x] F0.1 `tek-c-yolu` dalı (`775194a`'dan).
- [x] F0.2 C trunk referansı: `sqlite/` git klonu, `target/sqlite-ref/` ikilileri, `tcl8.6-dev` (`docs/REFERANS_C.md`).
- [x] F0.3 Belgeler: `AGENTS.md`, `CLAUDE.md`, `docs/*.md` (`2be07c2`).
- [x] F0.4 Tek hatlı koşucu betikleri (`tools/c-ref/`; `dadbaed`, dondurma için `freeze.sh`):
  - `run-one.sh <c|rs> <dosya> <çıktı>`: bir test dosyasını C'de ya da Rust'ta koşar.
  - `run-all.sh <c|rs> <etiket> [liste]`: bütün dosyaları paralel koşar (`JOBS`, varsayılan 6). Rust ikilisi `TCLSUITE`, ek ortam `RS_ENV` ile verilir.
  - `report.py list|summary|compare`: dosya listesi, dosya başına sonuç ve karşılaştırma tablosu (Markdown).
  - Liste: `sqlite/test/*.test` ve `sqlite/ext/**/*.test`; sürücü dosyaları (`all`, `quick`, `permutations`…) ve `ext/jni` hariç. Toplam 1543 dosya.
  - Sonuçlar `target/c-ref-runs/<etiket>/` altına yazılır. Eski `target/perf-work/...` düzeneğinin yerini alır.
- [x] F0.5 Taban ölçüm (`benchmarks/tek-c-yolu/taban.md`, dosya listesi `taban-dosyalar.md`).
  - C: 1367 dosya test koşuyor, 1363'ü tam geçiyor.
  - Rust, C ile tam eşit dosya: motor 779, C yolu 812 (en az birinde 818).
  - Geçen alt test: motor 592 371, C yolu 705 910; C 1 819 802.
  - Sayılar düzeltildi; ilk ölçümde dondurulmuş dizinde `testfixture` eksikti.
  - Ölçüt dosya başına iki hattın iyisidir.
- [x] F0.6 Sürüm 3.55.0:
  - Sürüm, sürüm numarası, kaynak kimliği ve FTS5 kaynak kimliği; test beklentileri.
  - Sarmalayıcılar trunk listesinden üretildi: `analyzer1` çıktı, 7 yeni dosya izlemede.
  - Dosya karşılaştırma testleri her koşuda C kabuğunu çalıştırıyor (`c_reference_tests.rs`).
  - Kalan trunk farkları `docs/ACIK_MADDELER.md` T-01…T-06'da.
- [x] F0.7 Eski denetim düzeneğinin (`target/perf-work/f2a7b86-c-esligi.cSEJFQ`) arşivlendiği `KAYIT.md`'ye not edilir.

## Faz 1 — Tek C yolu

Motor envanteri (2026-12-02):
- Kod üretici neredeyse bütün dilbilgisini port etmiş durumda.
- Çekirdek ise makineye yalnız SELECT, INSERT, UPDATE, DELETE, CREATE INDEX ve işlem deyimlerini yolluyor (`sqliters-core/src/lib.rs` `c_write_of`, `vdbe_host.rs` `machine_write_program`).
- Geri kalan DDL, ATTACH/DETACH, VACUUM, PRAGMA'ların çoğu ve yetkilendiricili/UTF-16 bağlantılar motorda yürüyor.
- Makinenin kendisi de motorun bağlamı içinde çalışıyor: `ExecContext`, `StmtTxTracker`, commit/rollback, halt.

Yöntem: önce yönlendirme tersine çevrilir. Sonra her motora düşüş nedeni C portuyla kapatılır. Bir kategori bitince ona ait motor kodu silinir. En sonda motor tamamen kalkar.

- [x] **F1.1 Varsayılan yol C'nin yolu.**
  - `SQLITERS_VDBE_EXEC` kalktı; makine her zaman denenir.
  - Motora her düşüş nedeniyle birlikte sayılır (`SQLITERS_ROUTE_STATS=1`, tclsuite sonunda `route-stats` satırları).
  - Tam koşu `f11`, `taban-rsv` ile dosya dosya aynı. Neden tablosu: `benchmarks/tek-c-yolu/f11-dusus-nedenleri.md`.
  - `cargo test`'te açığa çıkanlar `docs/ACIK_MADDELER.md` Y-01…Y-05'te.
  - Yalnız motorda C ile eşit 6 dosyanın hepsi trunk'ta değişmiş testler; Faz 2'de C düzeltme commit'leri port edilerek kapanır (unionall3 → 935f63e, selectE → c788573/34a05a3, in7 → c143087/e55553e, orderby1 → 3863fd3, tkt3922 → ac429ff, seekscan1 → 0ccc01d).
- [x] **F1.2 Prepare = C prepare.**
  - [x] C'nin programı olan yazma (35de1bb), SELECT (9eb2ee04), PRAGMA/ATTACH/DETACH/VACUUM/EXPLAIN (c3ecfff9) ve yeniden hazırlama (39403056) motorun derleyicisinden geçmiyor. `SQLITERS_NO_ENGINE` derleyiciye ulaşan hazırlamayı hata sayıyor (70852d06).
  - [x] Motorun derleyicisi silindi (81e2e4f8): C'nin programı olmayan deyim "not ported: <tür>" hatası veriyor. Eski VM programı, `fast_read.rs`, yetkilendirici yürüyüşü ve doğrulama da gitti (~20 bin satır). Açığa çıkan `cargo test` boşlukları Y-08 (b83b098c, 39ec6760, c6abf6f3).
  - `compiler.rs`'in kalanı (~9.5 bin satır) vdbe_host'un yönlendirme kurallarında kullanılıyor; F1.12'de gider.
  - Motorun prepare işi kalkar: `validate_and_infer_columns`, `driver` yetki yürüyüşü, `truth_is`, `compiler`/`fast_read` derlemesi (`lib.rs` `compile_parsed_stmt`).
  - Sütun meta verisi, hata metni ve deyim sınıfı (`readonly`, `isexplain`) kod üreticisinden gelir (prepare.c, `sqlite3LockAndPrepare`).
- [x] **F1.3 DDL makinede (`3ace9e1`..`695cf7a`, `671dbb5`, `03813c33`, `8be2d209`: `alter.test` 122/122 = C, `altertab2.test` 49/49 = C).**
  - [x] CREATE TABLE makinede: `OP_SetCookie` `BTREE_TEXT_ENCODING` portu. Imposter kipi `4c7dbd5` ile makinede (C-30).
  - [x] DROP TABLE/INDEX/VIEW/TRIGGER makinede. Makineye `OP_Destroy` (kök taşıma, SQLITE_LOCKED, `resetSchemaOnFault`) ve `OP_DropTable`/`DropIndex`/`DropTrigger` eklendi; nesne bellek içi şemadan yerinde çıkarılıyor. `OP_ParseSchema` CREATE TABLE için artımlı.
  - [x] CREATE VIEW ve CREATE TRIGGER makinede. `OP_ParseSchema` kök sayfası 0 olan satırları (görünüm, tetikleyici) C'deki gibi kabul ediyor.
  - [x] CREATE TABLE AS makinede.
  - [x] CREATE VIRTUAL TABLE makinede: `OP_VCreate` (`sqlite3VtabCallCreate`), P4'süz `OP_VBegin`.
  - [x] Sanal tablo DROP'u makinede: `OP_VDestroy` (`sqlite3VtabCallDestroy`; tabloda başka deyimin açık imleci varken SQLITE_LOCKED).
  - [x] ANALYZE makinede: analyze.c'nin `stat_init`/`stat_push`/`stat_get` fonksiyonları (`sqliters-vdbe/src/analyze_c.rs`, `stat4` dahil) ve `OP_LoadAnalysis` (`sqlite3AnalysisLoad`). Motorun kendi istatistik hesabı artık kullanılmıyor.
  - [x] REINDEX makinede (`sqlite3Reindex` → `sqlite3RefillIndex`). 24 dosya d6 ile aynı.
  - [x] **ALTER TABLE C yolunda (`alter*` süitlerinin tamamı C ile eşit).** Adımlar:
    1. [x] (`crates/sqliters-codegen/src/rename.rs`) `Parse`'a yeniden adlandırma token listesi (`pRename`) ve anahtar türü (C'nin işaretçileri yerine `ExprId`, sütun, tablo, SrcList öğesi…). `sqlite3RenameTokenMap` / `Remap` / `ExprUnmap` / `ExprlistUnmap`, `renameTokenFind`.
       - C'nin eşlediği işaretçiler: `Expr*` (`tokenExpr`), `ExprList` öğesinin `zEName`'i (`sqlite3ExprListSetName`), sütun adı (`sqlite3AddColumn`), CREATE TABLE/INDEX adı, yabancı anahtar hedefi (`sqlite3CreateForeignKey`), `IdList` öğesi (`sqlite3IdListAppend`), `SrcList` öğesi (`sqlite3SrcListAppend`, parse.y FROM), tetikleyici tablosu. Rust anahtarı bunların her biri için bir varyant.
    2. [x] (90ea9a0 … 2026-12-03) Ayrıştırıcı ve üreticideki `IN_RENAME_OBJECT` kancaları: build.c 31, resolve.c 22, parse.y 16, trigger.c 13, expr.c 8, select.c 7, window.c 2. Port'ta şimdilik yalnız `in_rename_object()` sorgusu var.
    3. [x] (b30effa, 3481e55) alter.c fonksiyonları: `renameParseSql`, `renameEditSql`, `renameColumnFunc`, `renameTableFunc`, `renameTableTest`, `renameQuotefixFunc`, `dropColumnFunc` (`sqliters_codegen::rename`). Makine bunları SQLITE_FUNC_INTERNAL bayraklı FuncDef'ler için `VdbeHost::alter_function` ile çağırıyor (`sqliters_vdbe::alter_c`, `cgen::run_alter_function`).
       - Kalan: trunk'ın kısıt fonksiyonları (`dropConstraintFunc`, `addConstraintFunc`, `failConstraintFunc`, `findConstraintFunc`, `checkTypeFunc`).
    4. [x] (3ace9e1, 12e425c, 695cf7a) Makine: ALTER deyimleri yazma yolunda. Ayrıntılar:
       - tam `OP_ParseSchema` (P4 boş, p5): `sqlite3_init_check` C'nin `sqlite3InitOne`/`corruptSchema`'sı gibi çalışıyor;
       - üreticiler trunk alter.c ile aynı programı üretiyor;
       - kısıt fonksiyonları ve `sqlite_fail` port edildi;
       - ALTER kullanan 93 dosyada 8 dosya iyileşti, kötüleşen yok.
       - Motorda kalanlar: `OP_VRename` (40f62fa) ve `sqlite_check_type()` (4cbb779) makineye alındı. Yetkilendiricili ALTER C yolunda (902ff46).
       - Makineye geçişten sonra düzeltilenler (2026-12-03):
         - başarısız şema değişikliğinden sonra C'nin bellekteki şeması önde kalıyor (ce52ad2);
         - `OP_OpenWrite` `minWriteFileFormat`'ı düşürüyor: DROP COLUMN'un yeniden yazdığı kayıtlar C'nin baytlarıyla (b5f65c3);
         - ADD COLUMN'un `pragma_quick_check` denetimi C yolunda (0d95489, 07c0e07).
    5. [x] Motorun ALTER'ı (`exec_alter_*`, `rename_*_internal_function`) kalkar (671dbb5 ile silindi; A9 envanteri doğruladı). Kalan taklit: AST ayrıştırıcısının hatası C'ninkinden önce çıkıyor (altertab2-9.0/9.1), kök nedeni F1.13. C-01 (`OP_VRename`, `sqlite_check_type`) ve F1.6 (yetkilendirici) kapanınca.
  - Deyimler: CREATE TABLE/AS/VIEW/TRIGGER/VIRTUAL TABLE, DROP TABLE/VIEW/INDEX/TRIGGER, ALTER, REINDEX, ANALYZE.
  - Makinede port edilecek opcode'lar: `Destroy`, `DropTable`, `DropIndex`, `DropTrigger`, `ParseSchema` (tam yeniden yükleme ve p5), `CreateBtree` bayrakları, `ReadCookie`, `Expire p1=0`, `VCreate`, `VDestroy`, `VRename`, `LoadAnalysis`, `IFindKey`.
  - İlgili `engine.rs` `exec_*` fonksiyonları silinir.
- [x] **F1.4 ATTACH/DETACH ve VACUUM.** (A9 envanteri: VACUUM `sqlite3RunVacuum` portu ve `execSql` yolu, `vdbe_host/vacuum.rs`; motorun görüntü kurucusu yok. VACUUM yazma sayıları C ile aynı: 8846df5.)
  - [x] ATTACH/DETACH makinede: `codeAttach`'in programı `sqlite_attach`/`sqlite_detach`'i (`attachFunc`/`detachFunc` portları, `engine::attach_func`/`detach_func`) bağlantı bağlamıyla çağırıyor. 98 dosya d4 ile aynı.
  - [x] VACUUM makinede: `sqlite3Vacuum`'un programı (INTO ifadesi, sonra `OP_Vacuum`) çalışıyor. `OP_Vacuum`, `engine::run_vacuum`'u (`sqlite3RunVacuum` girişi) bağlantı bağlamıyla çağırıyor. Yeniden kurma motorun görüntü kurucusunda kalıyor; C'nin `execSql` yolu (`OP_SqlExec`) C-01 ile gelecek. 57 dosya d4 ile aynı.
  - ATTACH/DETACH: attach.c'nin `sqlite_attach`/`sqlite_detach` fonksiyonları.
  - VACUUM: `OP_Vacuum` → `sqlite3RunVacuum` (vacuum.c, `OP_SqlExec`).
- [x] **F1.5 PRAGMA'ların tamamı pragma.c portundan (`pragma.test` 235/235 = C, `jrnlmode*`/`wal*`/`integrity_check` tamamı C ile eşit).**
  - V6b'de "not supported" denen 14 dal port edilir.
  - Makinede port edilecek opcode'lar: `IntegrityCk` kök kapsamı, `JournalMode` değişimi, `Checkpoint`, `IncrVacuum`, `Pagecount`, `MaxPgcnt`.
  - Kalkacak motor ayrıcalıkları: "C değeri hesaplar, motor yazar" (`default_cache_size`, `auto_vacuum`) ve "sabit satır" kısayolları.
  - [x] `PRAGMA integrity_check` / `quick_check` makinede: kod üreteci programı artık çalıştırmak için de üretiyor.
    - Makinede: `OP_IntegrityCk`'in tamamı (`sqlite3BtreeIntegrityCheck`; çoklu kök, P5 veritabanı, satır sayıları) ve `OP_IFindKey`.
    - `OP_VCheck` sanal tablo bağlamında çalışıyor; R-Tree `xIntegrity` port edildi.
    - Kod üreteci impostor tabloları `TF_Imposter` ile işaretliyor.
    - 222 dosya d3 ile aynı. Program trunk'tan geride: T-07.
  - [x] Sabit satırlı pragmalar (bayraklar, `cache_size`, `page_size`, `synchronous`, `journal_size_limit`, `temp_store`, `encoding`, `threads`…) makinede. Program C'deki gibi çalışıyor (`OP_Expire` dahil); programın sabitini okuyup sonucu çekirdekte kuran kısa yol bu pragmalar için kalktı. 376 dosya d3 ile aynı.
  - [x] Okuyan pragmalar makinede: `page_count`, `max_page_count`, `freelist_count`, `user_version`/`application_id`/`schema_version`/`default_cache_size` sorguları, `table_info(t)`, `index_list`, `index_info`, `foreign_key_list`, `foreign_key_check`. Makineye `OP_Pagecount`, `OP_MaxPgcnt` ve `sqlite3BtreeGetMeta`'nın bütün başlık alanları eklendi.
  - [x] Başlık yazan pragmalar makinede: `user_version=`, `application_id=`, `schema_version=`, `default_cache_size=`, `auto_vacuum=`.
    - Program bir kez derleniyor, hazırlık etkileri bir kez uygulanıyor.
    - Programdan `SetCookie` değerini okuyan iki kısa yol bu pragmalar için devre dışı: `prepare_default_cache_pragma`, `prepare_auto_vacuum_pragma`. Yetkilendirici varken hâlâ çalışıyorlar.
    - Yazma makinesi `OP_Expire`'ın kendi deyimini eskitmesini taşıyor.
    - `OP_SetCookie(7)` btree'nin `incrVacuum` bayrağını güncelliyor.
  - [x] `PRAGMA wal_checkpoint` makinede (`OP_Checkpoint` → `sqlite3Checkpoint`). Motorun döngüsü `engine::sqlite3_checkpoint` olarak ayrıldı ve iki yol da onu kullanıyor. Program işlem açmıyor; bağlantı bağlamıyla çalışıyor (`Program::needs_connection`). 38 dosya d3 ile aynı.
  - [x] `PRAGMA incremental_vacuum` makinede (`OP_IncrVacuum` → `sqlite3BtreeIncrVacuum`). Her adım bir satır döndürüyor; yazma VM'i adımlar arasında park ediliyor. Motorun `IncrementalVacuum` yolu bu pragma için kullanılmıyor.
  - [x] `PRAGMA journal_mode` makinede: pragma.c'nin programı (`OP_JournalMode`, her veritabanı için) çalışıyor. Mod değişimi motorun pager sahnelemesinde kalıyor (C-32). 99 dosya d4 ile aynı.
  - [x] Bilinmeyen pragmalar (`default_synchronous`, `omit_readlock`…) makinede, C'deki gibi boş programla. Makinenin çalıştırdığı pragma programlarında VFS dosya kontrolünü (`SQLITE_FCNTL_PRAGMA`) artık kod üreteci çağırıyor.
- [x] **F1.6 Yetkilendirici C'deki gibi (`16840df`, `d2d7bce`, `3241b0b`, `d81123a`: `auth.test` 396/396 = C, `auth2.test` 14/14 = C, `auth3.test` = C, `alterauth*.test` = C).**
  - auth.c (`sqlite3AuthCheck`, `sqlite3AuthRead`) kod üreticisinde çalışır. Codegen'in "with an authorizer" retleri ve `driver.rs`'in AST yürüyüşü kalkar.
  - `docs/ACIK_MADDELER.md` C-03 burada kapanır.
  - [x] auth.c portu (16840df). DML, DDL ve okumalar C yolunda; tekrarlanan hazırlamalar için `cgen::AuthMemo` (902ff46). auth.test 379/379.
  - [x] Yetkilendiricili PRAGMA ve ATTACH/DETACH C yolunda; ardından `FunctionListAuthorization` taklidi ve `driver.rs`'in yürüyüşü kalkar (d2d7bce). Kalan taklit: `AuthMemo` ve `ensure_schemas_loaded_for_prepare` (Y-27).
- [x] **F1.7 UTF-16 veritabanları makinede (`fb0a5775`, `enc` 116/116 = C, `enc2`/`enc3`/`enc4` 1118/1118 = C).** "UTF-16 database/key" retleri kalktı.
  - [x] UTF-16 veritabanlarının genel kısıtı kalktı: okuma ve yazma programları makinede.
    - BLOB'lar C'deki gibi veritabanı kodlamasını alıyor (`OP_Blob`, fonksiyon sonuçları, `sqlite3VdbeChangeEncoding`).
    - VDBE'nin "UTF-16 key" kısıtı da kalktı (14 dosya C ile aynı).
  - [x] Uygulama collation'ı kayıtlı UTF-16 veritabanlarında okuma ve yazma da makinede: fb0a5775. Engel, collation'ın `xDel`'inin önbellekteki programla yaşamasıydı; artık createCollation'daki gibi değiştirme/silme anında ya da bağlantı kapanınca çalışıyor.
- [x] **F1.8 Uygulama fonksiyonları ve collation'lar (`00d3cd2f`, birleştirme Tur 34).**
  - [x] `randstr` C'deki gibi koşucunun uygulama fonksiyonu (test_func.c `randStr`); 19 dosyada 44 bin deyim artık C yolunda (sonuçlar değişmedi. Commit mesajındaki savepoint/pragma3 ilerlemesi yanlış atıftı: o fark, dondurulmuş dizinde eksik olan `testfixture`'dan geliyordu).
  - [x] "needs a collation" retleri kalktı (`01966d5`); kullanıcı kararı `K-1` (2026-12-26) ile C karşılığı olmayan `register_fallible_collation*` / `create_fallible_collation` kaldırıldı, C-uyumlu `create_collation[_v2]` / `register_collation[_v2]` (`-> Ordering`, `catch_unwind` + `CollationDestroy`) ve `callback.rs::intern_coll` şema önbelleği güncellendi (`00d3cd2f`: `cargo test --workspace` **1779 passed, 0 failed**).
  - [x] Collation'a bağlı sıralama politikası kuralları kalktı; fonksiyonlar `FuncDef` olarak kaydedildi.
  - [x] "rtreecheck", `sqlite_rename_*` ve `sqlite_offset` retleri kalkar (A9 envanteri: kodda yok).
- [ ] **F1.9 Bağlantı ve deyim yaşam döngüsü (main.c, vdbeapi.c, vdbeaux.c).**
  - Motor bağlamının makinenin kullandığı parçaları C'nin `sqlite3`/`Vdbe`/`Btree` durumuna taşınır:
    - `ExecContext`, `StmtTxTracker`, `SqlSavepoint`, `check_deferred_fks`, `commit_all_databases`/`rollback_*`, `c_statement_halt`, vtab savepoint.
  - Kapsam: `sqlite3VdbeHalt`, `vdbeCommit`, statement journal, `OP_Savepoint`.
  - `poison_with` kalkar (C-14). Okuma programında alt program (tetikleyici) çalışır.
  - **Durum (2026-12-07, `414bb6b`):** V1 sezgilerinden `late_drop_*` ailesi (b79baa4), `prepared_read_roots` ve kiralık imleç döngüleri (959582b, `lease_roots.rs` silindi) ve `poison_with` (55ccf96) kalktı. Okuma deyimi C'nin `nVdbeRead++`'ı gibi ilk adımdan okuyucu (87e33fd). Kalan: `c_v1_expired_before_run`, journal_mode V1 bloğu, `legacy_app_aggregate_error` (analiz: `docs/devir/f25-kabuk.md` Oturum 14), C-32.
  - **Durum (2026-12-07, `afd34c2`):** `legacy_app_aggregate_error` kalktı; V1 SCHEMA kararı OP_Transaction'ın şema uyuşmazlığı bayrağından veriliyor (vdbe.c:4376). Kalan: `c_v1_expired_before_run`, journal_mode V1 bloğu, C-32 (Y-13'ten sonra).
- [x] **F1.10 Sanal tablolar ve yeniden giriş (`8d75c748`, `4a338b3b`, `ee281b5d`, `2d3440b9`, `b64ec33b`, `7e202309`, `6a286ff`, `fa2f01a`: `vtab*`, `fts3*`, `fts5*`, `rtree*`, `walvfs` 34/34, `fts5interrupt` 438/438 tamamı C ile eşit; `shadow_*_direct` silindi).**
  - [x] Üretecin bağlı bulamadığı sanal tabloyu bağlantı bağlıyor ve deyim yeniden hazırlanıyor (C: `vtabCallConstructor()` kod üretimi sırasında); yapıcı hatası kodu ve mesajıyla üretecin hatası oluyor. `PRAGMA integrity_check`'in sanal tablo geçişi (pragma.c:2230) böylece makinede: 8d75c748.
  - [x] Modüllerin tek deyimlik SELECT/INSERT/UPDATE/DELETE'i ve `PRAGMA data_version`'ı C'nin üreteci + makinede (`vdbe_host::run_module_statement`); program, C'nin modülde sakladığı kalıcı deyim gibi bağlantı durumu değişmedikçe saklanıyor (`cgen::nested_prepare_key`): 4a338b3b. Motorda kalan modül SQL'i yol sayacında "module sql: <tür>".
  - [x] Modüllerin şema deyimleri (xCreate/xDestroy/xRename'in CREATE/DROP/ALTER TABLE'ı) ve şemayı okuyan pragmaları (table_info, index_list, index_info …) da makinede; deyim günlüğünü C'nin iç içe `OP_Transaction`'ı gibi `usesStmtJournal`'a göre açıyor: ee281b5d. Motorda kalan: hazırlama anı etkisi olan pragmalar, çok deyimli metin.
  - [x] SQLITE_SCHEMA'da modül deyimi C'nin `sqlite3_step`'i gibi tazelenen şemada yeniden hazırlanıyor (2d3440b9); hazırlaması başarısız olan modül deyimi C'nin hatasını alıyor, `PRAGMA database_list` makinede (b64ec33b). vtab/rtree/fts5 dosyalarında motorda koşan modül deyimi kalmadı.
  - [x] Modül deyimlerinin "yalnız sıradan tablolar" denetimi C'nin `SQLITE_PREPARE_NO_VTAB`'ı (build.c:442,465) ile; AST yürüyüşü kalktı (7e202309). Kalan: `ensure_stmt_vtabs_connected` AST yürüyüşü.
  - `vtab.rs` `ExecContext`'ten ayrılır.
  - Modüllerin kendi SQL'i ve gölge tablo G/Ç'si, C'deki gibi aynı bağlantıda normal `prepare`/`step` ile çalışır. `shadow_*_direct` ve `EngineScopedSql` kalkar.
  - Bu, bağlantıya yeniden girişi gerektirir (C-01): fonksiyonlar, vtab'lar, hook'lar, `eval`.
- [x] **F1.11 EXPLAIN/EQP yalnız C listesinden.** `CExplain::Unsupported` ve motorun plan listesi kalkar. dad572e: üretecin desteklemediği deyimin EXPLAIN'i "not ported: EXPLAIN <neden>" hatası veriyor; EXPLAIN geçen 137 dosya d23 ile aynı.
- [x] **F1.12 Silme ve terim temizliği (`671dbb5`, `81e2e4f8`, `cf8921fc`, birleştirme `e83973bd`).**
  - Silindi: `engine.rs`, `compiler.rs`, `window.rs`, `dml_c.rs`, `fast_read.rs`, `alter_cons.rs`, `truth_is.rs`, `cscan.rs`, `lease_roots.rs`, eski VM (`VdbeProgram`, `VdbeVm`) ve motora özgü API'ler (`last_execution_path`, mutasyon izi, `progress_op_count`/`reset_progress_op_count`, `completed_sort_count`, `select_uses_temp_sort`, `set_c_program`).
  - `crates/` ve `tests/` genelinde `SQLITERS_VDBE_EXEC`, `VdbeVm`, `VdbeProgram`, `set_c_program`, `relational interpreter` vb. eski terimler `0` eşleşmeye indirildi (`cf8921fc`).
- [x] **F1.13 Ayrıştırıcı tekliği (`31391317`, birleştirme Tur 35).** `sqliters-syntax` içindeki çift el yazması ayrıştırıcı/AST/yeniden yazıcı (`parser.rs` 4.340 satır, `ast.rs` 993 satır, `rewrite.rs` 173 satır) ve `sqliters-core` içindeki `ast_util.rs` / `ast_window.rs` tamamen silindi (net `-9.844` satır); `sqliters-syntax` C'nin `tokenize.c` + `complete.c` katmanına indirgendi ve tüm hazırlama (`prepare`/`reprepare` `pzTail`), şema yükleme (`parse_schema_rows_snapshot`), `sqlite3_declare_vtab` (`parse_declare_vtab_standalone`) ve imposter tablo yolları tek Lemon `parse.y` ayrıştırıcısına birleştirildi.
- [x] **F1.14 Rust API = C API'sinin portu (`75e6a861`, birleştirme Tur 35).**
  - `Connection`/`Statement`/`Row` üzerindeki kamu karşılıklar (`prepare_v2/v3`, `step`, `column_*`, `column_text_bytes`, `bind_*`, `reset`, `clear_bindings`, `finalize`, `changes`/`changes64`, `total_changes`/`total_changes64`, `last_insert_rowid`, kancalar, `db_status`/`stmt_status`) C `sqlite3_*` semantiğiyle ve kayıpsız `Value::RawText` sınırlarıyla (`tests/phase1_api_and_raw_text.rs` 4/4 PASS) hizalandı.
- [x] **P-01 (Faz 7'den öne alındı) Üretecin kalıcı şeması:** 33f2585, f469730. `table.test` 116 → 44 sn. Yüklemesi C'nin kendi hatasıyla biten şema satırının nesnesi C'deki gibi şemada kalıyor (7cea26d7; gencol1 C ile eşit, corruptC'de motor adımı yok).
- [x] **F1.15 Yeniden ölçüm (`d32`, `d33`, `d34` + Tur 29–30 `660aeb7a`, `e83973bd`).**
  - `docs/ACIK_MADDELER.md` `M-01`…`M-09` test süitlerinin tamamı (`where`, `where9`, `whereA`, `autoindex1`, `fkey2`, `interrupt`, `notnull2`, `nulls1`, `pushdown`, `incrblob`, `rowid`, `like`, `intck2`, `subtype2`, `trustschema1`, `dbstatus2`, `corruptL`, `memdb`, `stat`, `selectH`, `e_fkey`) tek C yolunda C referansıyla birebir `eşit` doğrulandı; `M-10`/`M-11` eski motorla birlikte temizlendi; tüm 1554 Tcl süitinde gerçek alt test farkı `0`'a indirildi.

## Faz 2 — 3.54.1 → trunk farkı

Taban 3.54.1 (`5752022`), hedef `5af112c8`. Değişen her dosya için `git -C sqlite diff 5752022 5af112c8 -- <dosya>` okunur ve Rust karşılığına port edilir. Sonra ilgili trunk testleri koşulur.

Değişen satır sayısıyla `src/` dosyaları:

- Testi başarısız trunk düzeltmeleri (C commit'i → Rust portu):
  - [x] 935f63e `srcListHasCoroutine` (unionall3 5 → 12/12)
  - [x] c788573 + 34a05a3 `selectExpanderWalk`, GROUP BY/HAVING of the converted compound (selectE 19 → 26/26)
  - [x] 3863fd3 reduced constant (`123 NOTNULL`) is no ORDER BY / GROUP BY column number (orderby1 66 → 67/67)
  - [x] e55553e + c143087 DESC-index vector IN uses OP_Rewind; trigger programs start at the parse-time `nSelect` (in7 66 → 71/71)
  - [x] ac429ff `sqlite3VdbeIntegerAffinity(bFromText)`: REAL -9223372036854775808.0 becomes an integer (tkt3922 7 → 8/8, indexA 152 → 153)
  - [x] 0ccc01d OP_NullRow before a seek-scan loop also in an OR sub-clause (seekscan1 34 → 35/35)
  - [x] 5b4d5ed `excluded.*` keeps the column identity: affinity and collation of the column (misc03.sql 600–660; port 1d3d747)
  - [x] d85e405 `sqlite3ConvertedOrderByColl`: converted compound ORDER BY terms keep the column collation (misc002.sql 2800–2810; port ace35cc). 2806–2807 (multi-row VALUES first) still differ: F5.6
  - [x] c1bf336 `sqlite3ShadowTableName` checks each schema; `sqlite3CheckObjectName` takes the schema; StartTable reads the schema first (port 67a19d9)
  - [x] b0d4fd0 / 578f753 / 802f993 opcodes: trunk `opcodes.h` (`tools/gen_opcodes.py`), `OP_NoWriter`, `OP_DbLock`, `OP_Stale` on the machine (b4addb0). Emitters: ALTER/CREATE INDEX (`sqlite3FailIfConcurrentWriter`), DROP COLUMN, select.c 802f993: open
  - [x] 40fed3d EP_FromDDL on every schema function call; trunk built-in function table (`tools/funcdump.c`, `tools/gen_funcs.py`: `sqlite_check_type`, DIRECT internal functions) (48c761b). trustschema1-5.1: C-33
  - [x] alter.c (24 commits: 7a10892, 745c13b, 5484850, a595e9d, a643946, 6e253fb, baa479b, cc04298, 578f753, b0d4fd0, 6e5c04c, 7c2cb02, f852f38, 18f72a6, bafd4ee, bdb4429, dba919e, 9306117, b281238 …) and 4acc047: the ALTER generators, rename and constraint functions follow trunk (3ace9e1 … 695cf7a; RAISE 5606e5c).
  - [x] 4259cf5 fts5 renames and drops `%_content` of `contentless_unindexed=1` (fts5alter 15 → 18/18; port c624cc8)
  - [x] e4facb4 + 7721051 + 1e4e45d LIKE optimization loop nested inside IN/skip-scan; counter reset on the null row; `isNumericPrefix` (like4 20 → 55/55; port 8693e4b)
  - [x] fkey.c (7177fbb, 9dcd8b5, 6a1f950, 8339fbc, 3fe3f1b, 0290d4b, 0fa90d6, 61a8c15, e8eff0e): `fkParentChildEq`, immediate-before-deferred pass, collation-aware self-reference check (fkey8 125 → 166/166; port d363875)
  - [x] insert.c/update.c/delete.c (581417a, 52acf77, 90ab1c8, d785a12, f157fe7, 937a885, a8bdc0b, 2a63967, 13aaeee, fb0878a; port 98a5ccf), trigger.c/window.c 83a2765 (port 85fbec4), expr.c dbad999 (intreal 56 → 62/62; port 9189dac), cd9c337 + 2c15ec6 + bffa8e0 generated columns (gencol1 177 → 181/182; port 4fb6b95)
  - [x] date.c (cc269bf, 97ce088, 99d1584, 285a0a6, 781d8c5, 3bce126): date.c satır satır port edildi, eski taklit (2500 satır) kalktı (date 1766 → 1796/1796; port 34e6193; testler C'ye bağlandı b6972d1)
  - [x] ext/misc regexp.c (3e5b45b, 47b4187, e3a9db8; regexp2 50 → 78/78; port 33b5c73) and decimal.c (a315fb4, 4e512bf, 848cad0; decimal 51 → 59/59; port f5263c1)
  - [x] util.c 732a2f0 `sqlite3AtoF` understands "Inf"; vdbe.c 689ad79 affinity does not take it (port 0207ac0).
  - [x] util.c/printf.c bcbbcee, e0a6d50, b7abc21 (fptest01.sql 17/17; port a77195c); vdbemem.c 7c7c4ef -0.0 in a REAL column (nan 47/47, negzero.sql; port dbad30d)
  - [x] ext/misc/totype.c (func4 219/219; port 1a0b5ae)
  - [x] bbe31d3 `editPage` moves only the remaining cell pointers; with `BTS_FAST_SECURE` a page allocated at the end of the file is zeroed (securedel2 19 → 23/23; index leaf page free-gap bytes, C-35)
  - [x] where.c/wherecode.c/whereInt.h planlayıcı farkı, 5752022..5af112c8 arasındaki 52 check-in (tree-tracker/JoinMiss, auto-index pkCols/bHighCols, kısmi indeksin kapsadığı terimler, vektör eşitsizliği collation'ı, IN erken çıkış lblNull, Bloom filtresi ve `sqlite3WhereMightRerunAfterWrite`…; port 8c427bf, 3af34a3, select.c kısmı e0b8a4a 2a5e2a7). misc002.sql 0 hata.
  - [x] pragma.c integrity_check (1416de3), pragma vtab `schema` sütunu 2439a84 (bc1cdb7), expr.c 7de9218 + 6590ca8 (04cf2d2), select.c de3362c (97ae2ea), dbstat.c 5af112c/fbc8069/9b0f74e (7fb014e, C-41), base64 7ccd590 (47d369e), vdbe.c ee31b82 (7ba6c97), R-Tree 0a56f64 (a422e82), utf.c e034ece'nin kalan kopyaları (c29118d), upsert.c c30e731 (fdaed68), window.c 705b52b (9b11a51), func.c a1d660d (77fea59)
  - [x] d13'ten sonra: resolve.c 425bfb8 + 5ec1156 (3bf468a), expr.c 02f0219 (09a0a2c), select.c `IgnorableOrderby` hatası (9afe0e8) ve 2b69ca7 (54abcb0), 0361a3b push-down kısıtı 13 (e159a42), trigger.c 54df57f + 0b3b828 + 4952931 (82daffc), upsert.c 07f6351 (449c2ae), build.c dcb8522 (5c82879), vtab.c `sqlite3_declare_vtab` WITHOUT ROWID denetimi (8ac29d4), alter.c fonksiyonlarında eponim sanal tablo bağlantısı (8a82553; misc004 800–830)
  - [x] btree.c fbb1eee (96482b9); pager.c d8ab154 (67f6a31), 63f025a (beb4fc6), f282fbf (b02d3ca); 936f407 ve 1a4affa için C-48
  - [x] ext/fts5 fe3fb0a (b8287b0), 248b8a3 + e7dfb3c fts5vocab (98dc2d0); 7581db8'in testi (fts5misc 32.x) Rust'ta zaten geçiyor, `pzErrmsg` durumu modellenmediği için koruma taşınmadı
  - [x] json.c'nin tamamı satır satır port edildi (C-45; 2892a88, 434e5be, 30633fa; 573013f, 7c4aa13, 6db2ad8, a41dafb dahil). JSON Tcl dosyalarında kötüleşen yok, json502 12/12.
- [ ] **F2.10 Referans güncellemesi `5af112c8` → `9118365b` (2026-12-05):** 85 birleştirme dışı commit; değişen 112 dosyanın 29'u `src/`. Her commit tabloya dökülür (var / port edildi / özellik gelince / geçerli değil / kaldı) ve eksikler port edilir.
  - Çekirdek kısmı: `src/` (39 commit) ve yalnız test değiştirenler (11).
  - Uzantı kısmı: `ext/` (~35 commit).
  - Durum (2026-12-05): çekirdek 50 commit tabloya döküldü ve eksikler port edildi (R1, `btree-esit`, c9cd5d8 → 3f05f71; tablo `docs/devir/btree-esit.md`). Özellik gelince: SORTER_REFERENCES (07c55dd), bytecode vtab (694d904, ebf9188), sandbox (a87eb97, 97e9560). Kalan: iç içe yazma (misc003-1990, misc004-211/2100, misc8-1.x), shellB fp_digits, backup5-4.x (paylaşımlı önbellek).
  - Uzantı 35 commit tabloya döküldü (R2, `uzanti`, 01d51b8; tablo `docs/devir/uzanti.md`): 14 port edildi, 2 var, 10 geçerli değil (sızıntı, OOM, Apple testi), ~12 özellik gelince (session ad06758, rbu, vec1, VFS shim, zipfile, amatch/btreeinfo/spellfix, fossildelta).
- [ ] **F2.11 Referans güncellemesi `9118365b` → `bb144c77` (2026-12-05, d25 öncesi):** 6 commit. Çekirdek: bb144c7 (alt sorgular `SQLITE_LIMIT_EXPR_DEPTH`'e sayılır), 1a9b057 (json.c uzunluk sınırı), 00f330b ve cd8fdd9 (date.c), 258e9f7 (CLI heredoc). Uzantı: 033e67e (kvvfs; port'ta var mı bakılacak).
- [x] **F2.12 Trunk `bb144c77` → `b5cfd9aa` (33 commit, 2026-12-07, d26 öncesi).** Sınıflar: port'ta var / port edilecek / özellik gelince / geçerli değil.
  - **Port edilecek (çekirdek):**
    - 64c6b83: çok satırlı VALUES'un ilk satırında `x IS NULL` (expr.c, insert.c, sqliteInt.h; values.test);
    - fd27955: XFER iyileştirmesi indeksin bütün sütunlarını karşılaştırır (insert.c; insert4.test);
    - 0d8421c: XFER ile kopyalanan, ADD COLUMN öncesi yazılmış kayıtta `sqlite3_preupdate_new()` varsayılan değeri döner (vdbeapi.c; hook.test);
    - f287777: Bloom filtresi işlem kodlarında küçük kod düzenlemesi (vdbe.c; davranış farkı denetlenecek).
  - **Port edilecek (CLI):** c81af0a: CLI var olan veritabanını açmadan önce güvenli kipe geçer; `.safe` güvensiz işlevleri ve sanal tabloları da kaldırır (shell.c.in; shell2.test, safemode.clitest).
  - **Port edilecek (uzantılar):**
    - 18fddd4: fts5_hash poslist için bir bayt fazla ayırma;
    - 8f1b2bc: FTS5 sıralama blob'unda OOM bildirimi, `snippet()` hatası;
    - 502f757: recover `page_is_used()` bitmap yokken NULL;
    - 4682786: expert sanal tablosu yalnız kendi tablosuna bağlanır (CLI `.expert`);
    - e48c8ca: zipfile arşiv boyutu alınamazsa hata (zipfile.test).
  - **Özellik gelince:**
    - session (5e030c4, ad17e1e, e06d075, 3989006): Y-13 S6;
    - fossildelta (9bff0f4, fossildelta.clitest);
    - vec1 (b5cfd9a, 2e92e83, b891cbb, e6b89af, 5fdad6c, ce6ee3d, 217d9a2): yüklenebilir uzantı, amalgamation'da yok; testleri C'de de boş;
    - kvvfs (8e9a86f, 9621574; F4.13);
    - `--rbu` configure bayrağı (95b400a).
  - **Geçerli değil:** a61a2b0, ad9465d (uyarılar); f83cc78 (OMIT_CTES/OMIT_FLOATING_POINT derlemeleri; o seçenekler port'ta feature değil); b697ee7, 6d2324c (test düzenlemeleri, yeni testler koşuyla gelir).
  - **Durum (R20, birleştirme `271889f`):** çekirdek 64c6b83, fd27955, 0d8421c (5d539c2); f287777 port'ta vardı (10MB `debug_assert` eklendi); CLI c81af0a (da17095); FTS5 8f1b2bc ve recover 502f757 (ad0a8d0); 18fddd4 geçerli değil (fts5_hash'in `nAlloc` payı Rust'ta gözlenmiyor); 4682786 ve e48c8ca özellik gelince (`.expert` ve zipfile port'ta yok, K-01). values, insert4, shell2 ve hook-14.x C ile eşit; hook'ta kalan 3.x ve 5.2.1 Y-13 işiydi (R23, 2c770c75).
- [x] **F2.15 Trunk `2da5f515` → `e524460b` (18 commit, 2026-12-08 07:46-20:10 UTC, d30 öncesi).** Referans önce `sqliters-ref` worktree'sinde kuruldu, d30 orada koşuldu; ana ağaç 2026-12-09'da geçti. Tablo R58'de: `docs/devir/ref-e524460.md`. Birleştirme `060e3b2`.
  - **Port'ta var (2):**
    - 64d7554 pcache1Rekey `iMaxKey`: port'un `rekey_balance`'ı geçici anahtarla `max_cached_pgno`'ya dokunmuyor.
    - cd088ea substr: sonuç aynı; substr.test 103/106, C 106. substr-7.1-7.3 eskiden de düşüyor.
  - **Port edildi (3):**
    - e628951 `sqlite3CreateIndex` icat edilen autoindex adını denetler (build.c:4259-4270, `31c81d34`). Şema yükleyici kısmı tek şema deposu işine kaldı: misc005.sql testcase 3550, C "index sqlite_autoindex_comtax_10 already exists", port "no such table".
    - f8cf1de FKNOACTION deyimleri bayatlatmıyor, `fkActionTrigger` OE_None'da 0 döner (fkey.c:1408-1420, `7189df6e`).
    - 72832aa Tcl `regexp` bilinmeyen anahtarı Tcl 8.6 gibi reddeder (`729d8db1`).
  - **Özellik gelince (1):** dc5ef77 vec1 OOB (F4.10, port'ta vec1 yok).
  - **Geçerli değil (12):**
    - performans; gözlenebilir sonuç aynı, C satırlarıyla gösterildi: e29d448, 26f2c75, b9f1efe, f95832f, ff8c3cc, 38e34e9, 72f5e7b, d0f9199, e524460;
    - yalnız test ya da derleme: 86b64a7, 6b4ea0a, 994d594.
  - **Doğrulama:** koord-r58 (1463 dosya) d30 ile aynı.
- [x] **F2.21 Trunk `9c488afe` → `755bcffd` (16 commit, 2026-12-23 20:54 - 2026-12-26 16:04 UTC, Tur 33, birleştirme `5d176b81`).**
  - **Port edildi (12):** `034c950` (`VACUUM` CTAS `SQLITE_CORRUPT` + yinelenen `IF NOT EXISTS` şema atlama, `vacuum2.test` 46/46 = C; `2accf6d8`), `f267477` (`window.rs` satır atlama sayacı `FILTER` sonrası, `misc004.sql` 209/0; `2accf6d8`), `ea1159b` (`wherecode.rs` indirgenmiş vektör `IN` `SF_Distinct` temizliği, `misc002.sql` 238/0; `2accf6d8`), `81b8a88` (`session/record.rs` `sqlite3session_diff` PK/non-PK `COLLATE BINARY` + `typeof()`, `sessionrowid.test` 65/65, `sessiondiff.test` 3/3 = C; `7ae2b1c5`), `f60106a` (`where_.rs`/`wherecode.rs` `WHERE_IN_SEEKSCAN` `WHERE_BIGNULL_SORT`, `nulls1.test` 129/129 = C; `2accf6d8`), `0587294` (`fts5/auxfn.rs` `snippet()` ikili arama, `fts5aux.test` 127/127 = C; `7ae2b1c5`), `f0ab268` (`basexx.rs` `c>=0x80` → `ND`, `basexx1.test` 27/27 = C; `7ae2b1c5`), `b67e86f` (`dotcmd.rs` `.restore` `OPEN_CREATE`'siz, `shell1.test` 216/216 = C; `49312659`), `7c44f5b` + `ae381e0` (`geopoly.rs` rakamsız koordinat reddi + `membudget`/`try_reserve` OOM + geçersiz 2. argüman 0 satır EOF, `rtree1.test` 481/481 = C; `7ae2b1c5`), `7dbbf70` (`ddl.rs` CTAS `FLEXNUM→NUMERIC`, `misc006.sql` 34/0 = C; `2accf6d8`), `755bcff` (`fts5.rs` `vtab_in(i,-1)` + `SQLITE_SOURCE_ID`/`FTS5_SOURCE_ID` `2026-12-26 16:04:48 0a9843de...`, `fts5misc.test` 311/311 = C; `7ae2b1c5`, `49312659`).
  - **Port'ta var (3):** `534d945` (`pager_playback` `0xffffffff`, `journal3.test` 23/23 = C), `b0d4935` (`cache=shared` `PRAGMA integrity_check` bağlantı-başı `VTable`, `vtab_shared.test` 40/40 = C), `3e50b3e` (`cache=shared` vtab yaşam döngüsü, `bestindexA.test` 19/19, `vtabdrop.test` 18/18 = C).
  - **Geçerli değil (1):** `5ee6da8` (`ext/wasm/*` JS/WASM).
- [ ] **F2.22 Trunk `755bcffd` → `6f969cc9` (148 birleştirme dışı / 155 toplam commit, 2026-12-26 16:04 - 2027-01-01 20:46 UTC, Tur 42–44).**
  - **Dalga 1 tamamlandı (`b629db54`, `2d86681d`, `9571634b`, `7979db9c`, birleştirme `a9a45520`):** C referans ikilileri `6f969cc9` (`8104ba40...`)'da yeniden derlendi (`PRAGMA compile_options` `0` fark), `SQLITE_SOURCE_ID`/`FTS5_SOURCE_ID` ve `sqlite_test_manifest.json` (`346` girdi) senkronize edildi ve 36 çekirdek planlayıcı/kod üreteci/çözümleyici/yetkilendirici/DDL-DML + `BtCursor.skipNext` commit'i (`e3f7afe`, `f4f1455`, `3de9c78`, `bdb37f7`, `8aa7567`, `8a76202`, `78f6968`+`d702588`, `6efc9f7`+`974f0c6`, `56383a8`, `5c4b77a`, `78835f8`, `36b10ec`, `d673c95`, `7113a04`, `318e80e`, `c905097`, `0ac7ab9`+`e886c70`, `ded758b`, `0afe1da`, `b1b913a`, `6230f18`, `d2708a6`, `b008954`, `59a3e7b`, `0c13811`, `f2cdb6d`, `9f59d9e`, `f75ea82`, `fa46979`, `9aabaa0`+`108dfc9`, `7e00283`, `42c971b`, `49141bf`, `762f91d`) port edilip doğrulandı (**18/18 Tcl süiti + `misc005/006/007.sql` 3/3 = C ile `0` hata**).
  - **Dalga 2 tamamlandı (`e2357ebc`, `0933b33f`, `5a569211`, `d30cb4b3`, birleştirme `52e93eb8`; toplam 67/148 commit tamamlandı):** Depolama (`pager`/`wal`: `92981fe` son sayfa `mmap` yasağı, `0bbd1ea`, `3f88284`+`096bf34` WAL çıkışında `dbFileVers` sıfırlama ve `PERSIST_WAL`'a rağmen `-wal` silme, `4358475` 0 çerçeveli `readonly_shm` WAL, `3ecd3ab` eklemede sıralı/`pwritev` vs üzerine yazmada veri-önce başlık-sonra WAL yazımı, `d30fb65`), sanal tablo & VDBE (`d8d4d15`, `af745ea`, `703c820`, `6f969cc`, `29f99a5`), çekirdek tipler/fonksiyonlar (`be3b193`, `8822306`+`d7e6ebc`, `18732db`, `da45bc6`, `bfbc955`, `50efbc5`, `38a4bb5`+`eb562fa`, `0b96c84`, `66878ee`, `7d7f091`, `e1ad308`, `4662307`, `31a332e`) ve `fileio` `fsdir()` (`7b89725`, `2a3587e`) port edildi (**15/15 hedef Tcl süiti + `misc005/007.sql` 2/2 = C ile `0` hata**, `pager`/`types`/`vdbe` 73/73 birim testi PASS).
  - **Dalga 3A tamamlandı (`0b593f74`, `d453f872`, `2814676c`, `9d60eab8`, `7daf1a6b`, `e7b09378`, birleştirme `a1db02d9`; toplam 106/148 commit tamamlandı):** `FTS5` (8 commit: `624cd84` kesik `docsize` varint, `775866a`+`106755d` yeniden girişli `flush` & `ORDER BY rank`, `932afe8` `fts5vocab` işaretçi aktarımı, `3273491`+`50213e0` bozuk `tokendata=1`, `87c8959` Unicode `First`..`Last` kategori tablosu, `ad7e236`), `FTS3` (7 commit: `2845f9e`..`a5414f9`), `R-Tree`/`Geopoly` (3 commit: `ed87e3c`, `5bd24af`, `89cdca2`), `Session` (2 commit: `61f0709`, `d02fea4`), `RBU` (9 commit: `b74c1ab`..`f54c6a8` + `sqlite3InitCallback` kuyruk SQL reddi) ve `vec1` (10 commit: `c1ef106`..`4285117`, `xShadowName` dahil) port edildi (**28/28 uzantı Tcl süiti `%100` PASS `0` hata**).
  - **Dalga 3B (sırada):** `ext/misc` & `QRF` (14 commit), CLI `shell.c.in` (11 commit), araçlar `sqldiff`/`sqlite3_rsync` (7 commit, `rbudiff.test` 54/54 kapanışı dahil), 10 JS/WASM/Windows N/A = 42 commit ve 148/148 kapanış tam doğrulaması.
- [x] **F2.20 Trunk `d277650d` → `9c488afe` (2 commit, 2026-12-23 18:17 - 20:54 UTC, d34 öncesi).**
  - `5f0981a` `SQLITE_DEFAULT_CTES` (`50000`, yeni bağlantı varsayılanı `db->aLimit[SQLITE_LIMIT_CTES]`) ve `SQLITE_MAX_CTES` (`1000000`, `sqlite3_limit` üst sınırı; `src/main.c:3512`, `src/sqliteLimit.h:330-343`, `src/test_config.c:845-846`, `test/with2.test` 78/78, `test/sandbox1.sql` 13/0): **port edildi (`159b7da9`, birleştirme `e3971e5f`)**.
  - `9c488af` `sqlite3FpDecode` (`src/util.c:1464-1479`) 16+ anlamlı basamaklı kayan nokta → metin dönüşümünde çift yuvarlamayı önleyen basamak sayısı seçimi + `test/fptest01.sql` 18/0 + `SQLITE_SOURCE_ID` / `FTS5_SOURCE_ID` (`2026-12-23 20:54:27 20e58403...`): **port edildi (`159b7da9`, birleştirme `e3971e5f`)**.
- [x] **F2.19 Trunk `27b37bc5` → `d277650d` (5 commit, 2026-12-23 08:58 - 18:17 UTC, d33 öncesi).**
  - `8fb239e` WASM `/fiddle` uygulamasının Emscripten'den düz clang'e ilk portu (`ext/wasm/*`, `src/shell.c.in` `#ifdef SQLITE_SHELL_FIDDLE` muhafazaları): **geçerli değil** (yalnız WASM fiddle hedefi).
  - `90919d6` Fiddle `.safe` kipinde OPFS için otomatik salt-okunur uygulamama (`src/shell.c.in` `#ifndef SQLITE_SHELL_FIDDLE`): **geçerli değil** (yerel CLI'da davranış değişmedi).
  - `bc0ada2` Fiddle başlangıç iletisinden eski FIXME'nin kaldırılması (`ext/wasm/fiddle/fiddle-worker.js`): **geçerli değil** (yalnız JS).
  - `4c7e445` Merge commit (`27b37bc` + `bc0ada2`): **geçerli değil** (birleştirme).
  - `d277650` `exprSandbox` (`src/expr.c:1268-1270`, `SQLITE_ENABLE_SANDBOX_FUNCTION`) içinde `sqlite3ExprCompare` çağrısının `sqlite3ExprIsConstant` ve `sqlite3ExprIsConstantOrFunction` denetimlerinden sonraya alınması + `test/sandbox1.sql` testcase 180/181 + `SQLITE_SOURCE_ID` (`2026-12-23 18:17:37 5a675c7f...`): **port edilecek (Tur 13)** (`SQLITE_SOURCE_ID`/`FTS5_SOURCE_ID` güncellemesi ve seçmeli `sandbox-function` Cargo feature'ı ile `exprSandbox` portu).
- [x] **F2.18 Trunk `01d2ef3c` → `27b37bc5` (152 commit, 2026-12-09 21:06 - 2026-12-23 08:58 UTC, d32 öncesi).** İlk 6 commit R99 (`28836e0`, `9e8562ff`), kalan 146 commit Koordinatör Tur 1–4 paketlerinde (`4e4c98bb`, `15a184e1`, `d36e4a2a`, `26acbabb`; tam tablo `docs/devir/yetenek.md` Tur 10–13) port edildi ve `d32` tam denetimiyle doğrulandı.
- [x] **F2.17 Trunk `e524460b` → `01d2ef3c` (15 commit, 2026-12-08 18:15 - 2026-12-09 21:06 UTC, d31 öncesi).** Referans 2026-12-10'da `sqliters-ref`'te kuruldu, ana ağaç aynı gün geçti. Tablo ve port `trunk-denetim` R64'te (`docs/devir/trunk-denetim.md` Tur 2). Öne çıkanlar: bağlama sonrası yeniden hazırlama (e82aba8, ca41026; reprepare.test 42 → 56), regexp niceleyici (cde531c; regexp2 81 → 92), round() hızlı yolu (60a897a), os_unix kilit yarışı (cb28ed8), index.test 120 → 302; C tabanında faultsim toplamları değişti.
  - Tamam (R64, birleştirme `0fc4c3a9`, k8): tablo `docs/devir/trunk-denetim.md` Tur 2; reprepare 56/56, regexp2 92/92, func 15033/15033, index 302/302 C ile eşit.
- [ ] **F2.16 İlk trunk geçişinin (3.54.1 → `5af112c8`) commit commit denetimi (Y-64).** Tablo `docs/devir/trunk-denetim.md`; birimler birinci ebeveyn değişiklikleri.
  - **Tur 1 (R61, birleştirme `9b8682e`):** `y64-src` 326 birimin hepsi sınıflandı.
    - Sınıflar: port'ta var 233, geçerli değil 57, port edildi 11 (3'ü R59'da), belirlenmedi 20, özellik gelince 3, kaldı 2.
    - Port edilenler:
      - 18347d8/3cf9363 `log(B,X)`;
      - e23390d/b5ee55d indeksli ifade ve kısmi indeks LEFT JOIN sabitleri;
      - 7ee00cd generate_series ORDER BY;
      - ef3e33c UTF-16'da `DEFAULT (CAST(blob AS TEXT))`;
      - 03c38c9 pencere toplam derinliği;
      - 449144b boş blob `substr`;
      - d9a1b4d yedekleme sürerken `temp_store`;
      - `writefile()` TEXT baytları.
    - **Kaldı:**
      - 8500373/10c4e66, paylaşımlı önbellekte sanal tablo gölge tablo kilitleri (paylasim alanı; misc004.sql 2100/2110);
      - 0a4a0aa, `isInit` sayfa denetimi (corruptH 1.3/2.3/3.3 ile ilgili olabilir).
    - **Özellik gelince:** BYTECODE_VTAB (3044c8b, 617b873), 8a24548 (TUNING), PERCENTILE CLI kaydı.
    - **Kanıt düzeyi:** "port'ta var" kayıtlarının çoğu kaynakta commit anılması ya da test dosyalarının C ile eşitliğiyle verildi; koşul düzeyinde okuma örneklemeyle.
  - **Sıra:**
    1. "belirlenmedi" 20 src birimi;
    2. `y64-ext` (155; 7ee00cd yapıldı);
    3. `y64-shell` (88);
    4. `y64-testc` (12).
- [x] **F2.14 Trunk `65ceee7c` → `2da5f515` (2 commit, 2026-12-08, d28 öncesi).** Sınıflar: port'ta var / port edilecek / özellik gelince / geçerli değil.
  - 40ef503 `.recover`: ASCII dışı tanımlayıcılar kesilmiyor (sqlite3recover.c:1288/1354, [bugs:f1c42bd98f]); VERSION 3.56.0; misc001.sql'e yeni CLI betiği. Sürüm dizeleri koordinatör tarafından güncellendi (ff882549, d0502c4b). Recover: port'ta var (`misc_ext/recover.rs` baytı `u8` karşılaştırıyor; R43 fe0c195e yorum ekledi); misc001 testcase 415 C ile aynı.
  - 2da5f51 OP_Column'da küçültme ve hız ayarı (vdbe.c): geçerli değil. R43: başlık döngüsünün iki çıkış koşulu ayrı denetleniyor ama koşul aynı; `t = aType[p2]` hep atanıyor (eskiden yalnız `nHdrParsed>p2` iken okunuyordu, değer aynı); `aOffset += p2` ve yerel `z` boyut ve hız ayarı. SQLITE_CORRUPT yolları, hata dönüşleri ve ilerleme sayacı değişmedi (Faz 7 notu).
- [x] **F2.13 Trunk `b5cfd9aa` → `65ceee7c` (3 commit, 2026-12-07, d27 öncesi).** Sınıflar: port'ta var / port edilecek / özellik gelince / geçerli değil.
  - 65ceee7 3.55.0 sürüm check-in'i: yalnız kaynak kimliği değişti; `SQLITE_SOURCE_ID` ve FTS5 sürüm dizesi güncellendi.
  - a8226b4 `SQLITE_DBCONFIG_FP_DIGITS` belgesi: geçerli değil (kod değişikliği yok).
  - e4c80d3 vec1'de RDTSCP denetimi (vec1.c, vec1config.test): özellik gelince (F4.10).
- [ ] F2.1 Kod üretici:
  - `alter.c` 645, `where.c` 586, `fkey.c` 451, `select.c` 427, `expr.c` 376, `wherecode.c` 176, `build.c` 162, `pragma.c` 145, `trigger.c` 118, `window.c` 113, `whereexpr.c` 111, `resolve.c` 85
  - `insert.c`, `update.c`, `delete.c`, `upsert.c`, `walker.c`, `prepare.c`, `parse.y`, `whereInt.h`, `sqliteInt.h` 186, `sqliteLimit.h`
- [ ] F2.2 VDBE: `vdbe.c` 216, `vdbeaux.c` 176, `vdbeblob.c` 104, `vdbemem.c` 96, `vdbeapi.c`, `vdbesort.c`, `vdbevtab.c`, `vdbeInt.h`
  - Durum (P3, `btree-esit`, 2026-12-05): 60 C commit'i tabloya döküldü (`docs/devir/btree-esit.md`).
    - 30'u port'ta vardı, 6'sı port edildi (ad38c5c … 406f680), 9'u geçerli değil.
    - Özellik gelince alınacak 5 commit: 617b873 ve 3044c8b `bytecode-vtab` (F4.3); 1e51465, 9e2a308 ve 98ddcd3 DISPOSAL_NOTIFIER.
    - Kalan 10 commit:
      - 01c844d ve şema sıfırlama kümesi: aa20b91, 51dcf20, 06e89d6, 37623e8, 9b3f957, f7564c5, 005a586;
      - 2692a56'nın `vdbeapi.c` yarısı (`bPendingSchemaReset`);
      - 23b355f (`sqlite3_stmt_explain` yok).
    - Kalanlar iç içe yürütmeye bağlı (Y-13 ile ilişkili): bestindexH, schemareset, misc003, misc004.
- [x] F2.3 Depolama: `btree.c` 116, `wal.c` 88, `pager.c`, `pcache1.c`, `memdb.c`, `os_unix.c`, `backup.c`, `btmutex.c`, `vacuum.c`. 44 C commit'i tek tek tabloya döküldü (`docs/devir/btree-esit.md`): 15'i portta zaten vardı, 10'u port edildi (83475b9 … 62f6d8b, e96b343), 19'u geçerli değil. Rastgele bayt fark testleri C ile aynı: ATTACH, TEMP, WAL ve 4 checkpoint kipi, iki bağlantı. Açık kalanlar:
  - Özellik gelince alınacaklar: `e485cae` (SNAPSHOT, `eeb2ac12` `[x]`), `4460306` (MEMORY_MANAGEMENT, `c74c1265` `[x]`), `1a4affa` (BATCH_ATOMIC_WRITE, `3b25319b` `[x]`), `fe0b2bc` (`SQLITE_FCNTL_NULL_IO`, `3b25319b` `[x]`), `ef1ce9f` (API_ARMOR, `388f5100` `[x]`) — **tamamı kapatıldı**.
  - 2692a56'nın `vdbeapi.c` yarısı (`bPendingSchemaReset`, F2.2/F2.4).
  - walroshm.test için testvfs `xShmMap` READONLY ve `LOCK_TIMEOUT` (F2.7).
- [ ] F2.4 Fonksiyonlar ve çekirdek: `json.c` 289, `func.c` 121, `main.c` 117, `date.c`, `printf.c`, `util.c`, `hash.c`, `global.c`, `mutex.c`, `loadext.c`, `carray.c`, `dbpage.c`, `dbstat.c`, `vtab.c`
- [x] F2.5 Kabuk: `shell.c.in` 2140 (`.safe`, `.check -v`, `.if`, `dualrep()`, `capable()`, tryeval, QRF düzeltmeleri). Ölçüt: `tools/c-ref/run-sql.sh` ile `sqlite/test/*.sql` (`d34-sql`: %100 `ok`, 0 hata).
  - [x] Büyük kısmı port edildi (f25-kabuk → c01-ic-ice: 1cd2dad…3374f95): `.if` ailesi, `capable()`, heredoc `.read`, yeni `.check`, `.safe`, tryeval, `-v`, QRF düzeltmeleri, `.dump`/`.fullschema` sertleştirmesi, `.mode` sınırları, `--runtests`, `.clone`, `.lint`, `.dbtotxt`, `.parameter`, `.testctrl optimizations`. shell2, shell5, shellA C ile aynı.
  - [x] `.filectrl` (a33cf26).
  - [x] Kalanların tamamı port edildi: `.recover` (`ext-recover` + `ext-dbdata`), `.archive`/zipfile (`591cfb79`, `shell8.test` 30/30), `.limit ctes` (`bb85c91`, `159b7da9`), `.testctrl` (`tune` `35f43079`, `treetrace`/`wheretrace` `e0551acf`, `fp_digits` + `dualrep()` `02b9fcbf` `fpdigits.clitest` 8/8), `.selftest` ve `.open --deserialize --readonly` (`02b9fcbf`, birleştirme `455b28dd`).
- [x] F2.6 Tanı: `treeview.c` (`crates/sqliters-codegen/src/treeview.rs`, `e0551acf`, birleştirme `455b28dd`; `treetrace` feature'ı altında `TreeView` + `sqlite3ShowSelectAsSql`).
- [ ] F2.7 Test kodu: `test1.c`, `test_config.c`, `test_delete.c`, `test_vfs.c`. Bunlar koşucu komutlarıdır (`sqliters-tcltest`).
- [ ] F2.8 `ext/` (165 dosya): FTS5, R-Tree, JSON vtab, misc. FTS3, session, rbu ve vec1 Faz 4'te doğrudan trunk'tan port edilir.
- [ ] F2.9 Yeni ya da değişen testler (190 dosya) Faz 0 taban tablosuna eklenir.

## Faz 3 — Feature altyapısı

Tasarım `docs/OZELLIKLER.md` §1'dedir.

- [x] F3.1 Kök `Cargo.toml`'da feature tanımları ve alt crate'lere iletim (`febad6b8`, birleştirme `660aeb7a`: 159 Cargo feature'ı; `ENABLE 49/65`, `OMIT 61/68` C seçeneklerinden türetilmiş adlarla tanımlandı ve alt crate'lere iletildi).
- [x] F3.2 `ctime.c` portu (`c7c8e0a0`, `febad6b8`, `3dbd97a2`, birleştirme `660aeb7a`): sabit `SQLITE_REFERENCE_COMPILE_OPTIONS` listesi silindi; etkin `COMPILER=rustc`, `DEFAULT_*`, `ENABLE_*`, `MAX_*`, `OMIT_*`, `TEMP_STORE=*`, `THREADSAFE=*` listesi C'nin alfabetik sırasıyla `cfg!` ve `const fn` `option_env!("SQLITE_*")` üzerinden üretiliyor (`crates/sqliters-types/src/{compile_options,limits}.rs`; varsayılan profilde `0` fark, `ctime.test` 90/90 PASS).
- [x] F3.3 Koşucudaki `sqlite_options` dizisi (`c7c8e0a0`, birleştirme `660aeb7a`): `sqliters-tcltest` `sqlite_options(...)` dizisi dinamik `compile_options` ve etkin feature kapılarıyla senkronize edildi (`ifcapable` C ile birebir).
- [x] F3.4 Port edilmiş isteğe bağlı kod `cfg` kapısına alındı (`febad6b8`, birleştirme `660aeb7a`): `fts5`, `rtree`, `geopoly`, `fts3`/`fts4`, `dbstat-vtab`, `dbpage-vtab`, `stmtvtab`, `bytecode-vtab`, `memstatvtab`, `carray`, `percentile`, `math-functions`, `8-3-names`, `stat4`, `rbu`, `vec1`, `kvvfs` vb. tamamı kendi Cargo feature kapılarında.
- [x] F3.5 OMIT seçenekleri varsayılan açık feature oldu (`febad6b8`, `3dbd97a2`, birleştirme `660aeb7a`): 61 taşınabilir `SQLITE_OMIT_*` seçeneği `std-features` altında varsayılan açık tanımlandı; kapatıldığında `OMIT_*` `compile_options` satırı üretiliyor ve ilgili SQL/kod üretim/çalışma zamanı yolları (`json`, `window-func`, `cte`, `altertable`, `CompoundSelect`, `explain`, `pragma`, `vacuum`, `reindex`, `analyze`, `attach`, `view`, `trigger`, `virtual-table`, `upsert`, `generated-columns`, `foreign-key`, `check`, `autoincrement`, `cast`, `utf16`, `wal`, `shared-cache`, `authorization`, `trace`, `progress-callback`, `incrblob`, `deserialize`, `get-table`, `complete`, `datetime-funcs`, `blob-literal`, `hex-integer` vb.) C ile aynı hatayı/davranışı veriyor (`crates/sqliters-core/src/bin/profile_probe.rs`).
- [x] F3.6 Profiller (`3dbd97a2`, birleştirme `660aeb7a`): `bare` (`default`), `cli-ref`, `full` ve `minimal` profilleri ve her birinin eşleşen canlı `gcc` C derlemesi `tools/c-ref/check-profiles.sh` altında kuruldu.
- [x] F3.7 Derleme matrisi betiği (`3dbd97a2`, birleştirme `660aeb7a`): `tools/c-ref/check-profiles.sh` 4/4 profili hem Rust hem C (`gcc sqlite/bld/sqlite3.c`) tarafında derleyip `compile_options` ve davranışsal SQL problarını karşılaştırıyor (**4/4 profil `0` farkla PASS**).
- [x] F3.8 Kararlar kayda geçti (`docs/DURUM.md` → "Karar bekleyen konular", `docs/YOL_HARITASI.md` `F4.12`): `lookaside` ve `memsys3/5` (ham ayırıcı yerine sayaç/R+ bütçe modeli), `load-extension` (`unsafe` `.so` FFI sınırı, `ILERI_SURUM.md` G-15) ve `icu` (harici bağımlılık politikası).
- [x] F3.9 Envanter aracı (`3dbd97a2`, `f301acef`, `f53e5068`, birleştirme `411ecd7d`): `tools/c-ref/feature_inventory.py` tüm C kaynak ağacındaki `#if ... SQLITE_ENABLE_*/SQLITE_OMIT_*` bloklarını tarayıp Cargo feature karşılıklarını raporluyor (**`ENABLE 57/65 mapped`, `OMIT 61/68 mapped`, `167` Cargo feature** — taşınabilir tüm `ENABLE_*` ve `OMIT_*` makrolarının %100'ü eşlendi; kalan 8 ENABLE yalnız macOS `locking-style`, kapalı kaynak `zipvfs`/`cerod`, Tcl iç `qrf-in-tcl` ve `F4.12` kullanıcı kararı `icu`/`icu-collations`/`memsys3`/`memsys5`).

## Faz 4 — Eksik C özellikleri

Öncelik sırası kullanıcının kayıtlarına göredir. STAT4 ilk sıradadır (`ileriPlanlama/oncelikler.md`).

- [x] F4.1 `stat4`: analyze.c, where.c `whereKeyStats`, `sqlite_stat4`; analyze3/5/6/8/9/B–G testleri (`d0fcfad8`, `520354e5`, birleştirme `7e964ae5`: `analyze3/5/6/8/9/D/E/F/G`, `skipscan5/6`, `tkt-cbd054fa6b`, `whereJ` 13/13 = 548/548 PASS, 18/18 koşullu `ifcapable stat4` süiti 1584/1584 PASS, `wherelimit3` 5/5 PASS; canlı C `-DSQLITE_ENABLE_STAT4` ile `sqlite_stat4` örneklem kayıtları ve EQP %100 bayt-bayt eşit).
- [x] F4.2 `preupdate-hook`, ardından `session` (`ext/session`; changeset/patchset, rebase; `fbbfba4`, `f773ab5`, `55e7347`, `5befa90f`): kayıt, apply (`_v2`/`_v3`/`_strm`), changegroup/concat, rebaser, `SessionBuffer` R+ bütçe noktaları, `sqldiff --changeset` ve `test_session.c` komutları tamamlandı (`d34`: 44 `ext/session/*.test` süitinin 41'i C ile birebir `eşit`, `sessiondiff.test` 3/3 = C dahil; kalan 3 `sessionfault1..3` `0` hatalı R+ `bellek-sayi` → Faz G).
- [x] F4.3 `explain-comments` (`a5b29674`), `bytecode-vtab` (`bytecode`, `tables_used`, `673fc259`), `stmtvtab` doğrulaması (`stmtvtab1.test` 7/7, `a4e6d631`), `carray` (işaretçi bağlama dahil, `5854b7d`).
- [x] F4.4 `fts3`, `fts4` (+`fts3-parenthesis`, `fts3-tokenizer`, `fts3tokenize`, `fts4aux`, `488c9e3`, `4f2b456`).
- [x] F4.5 `geopoly` (`5854b7d`).
- [x] F4.6 `rbu` (`ext/rbu/sqlite3rbu.c`, `test_rbu.c`, bağımsız `rbu` CLI aracı; `780affac`, `766b2411`, `ac2597a5`, birleştirme `e3971e5f`: varsayılan kapalı `rbu`/`rbu-code` Cargo feature'ı, 0 sızıntı; `--features rbu` altında **43/43 etkin `sqlite/ext/rbu/*.test` süitinin tamamı = 38.358/38.358 PASS**, `rbucrash`/`rbucrash2`/`rbufault`..`rbufault4` dahil).
- [x] F4.7 Planlayıcı ve SQL seçenekleri (`docs/OZELLIKLER.md` §2.1'deki 19/19 özelliğin tamamı): `update-delete-limit` (`99b64993`), `ordered-set-aggregates` (`0feb7121`), `null-trim` (`2612812b`), `sorter-references` (`ac3a48b3`, trunk `07c55dd`), `cursor-hints` (`1251ee02`), `costmult` (`b31f23ad`), `qpsg` (`b31f23ad`), `column-used-mask` (`b31f23ad`), `hidden-columns` (`59e2ae8d`), `offset-sql-func` (`76188b55`), `unknown-sql-function` (`cf028b1e`), `sandbox-function` (`b51af0ba`), `normalize` (`5ab2c597`), `column-metadata` (vtab dahil, `c4772296`), `stmt-scanstatus` (`02962ae0`), `tuning` (`35f43079`).
- [x] F4.8 Depolama ve eşzamanlılık (Linux/taşınabilir kümenin tamamı; macOS/AFP `locking-style` → `F8.2`): `snapshot` (`eeb2ac12` `[x]`), `shared-cache` (`81b239b`, `152cf41f` `[x]`: `shared`..`sharedB`/`sharedlock` 11/11 = C) + `unlock-notify` (`5b6b7de2` `[x]`, `notify1..3` 324/324), `setlk-timeout` (`f301acef`, birleştirme `e83973bd` `[x]`: `walsetlk` 50/50, `walsetlk2` 21/21, `walsetlk3` 6/6, `walsetlk_recover` 5/5, `walsetlk_snapshot` 6/6, `walroshm` 21/21), `atomic-write`/`batch-atomic-write` (`3b25319b` `[x]`, `atomic3` 9/9), `memory-management` (`c74c1265` `[x]`), `oversize-cell-check` (`143575b3` `[x]`), `uri-00-error` (`143575b3` `[x]`), `filestat`/`walstat` (`66bec8f8` `[x]`), `vfstrace`/`multiplex` (`66bec8f8` `[x]`, `multiplex2/4` 22/22), `sorter-mmap` (`143575b3` `[x]`), `corrupt-pgno` (`143575b3` `[x]`).
- [x] F4.9 Tanı (`e0551acf`, `388f5100`, birleştirme `455b28dd`): `debug` (`PRAGMA vdbe_trace`, `PRAGMA parser_trace`, `SQLITE_DBCONFIG_VDBE_TRACE`), `api-armor` (`ENABLE_API_ARMOR` + `ef1ce9f`), `treetrace` (`treeview.c`)/`wheretrace`/`iotrace` (CLI `-iotrace`)/`sqllog` (`test_sqllog.c`, `sqllog.test` 7/7 PASS).
- [x] F4.10 `vec1` (trunk'taki vektör arama uzantısı `ext/vec1/vec1.c` 13.333 satır; `acdad5b3`, `a0abaedb`, birleştirme `05b81fc6`: varsayılan kapalı `vec1` Cargo feature'ı altında **55/55 `sqlite/ext/vec1/test/vec1*.test` süitinin tamamı = 14.036/14.036 PASS**, 10 `vec1fault1..A` süiti dahil).
- [x] F4.11 testfixture'a gömülü `ext/misc` uzantıları (`5854b7d`, `0fc4c3a9`, `ee1e1a08`, `d34` tam denetimiyle doğrulandı): GEOPOLY, `carray`, `appendvfs` (`avfs.test` **18/18 = C**), `cksumvfs` (`cksumvfs.test` **14/14 = C**), `swarmvtab` (`swarmvtab.test` **39/39 = C**, `swarmvtab2.test` **7/7 = C**, `swarmvtab3.test` **24/24 = C**), `unionvtab` (`unionvtab.test` = C, `unionvtabfault.test` non-OOM 465/465 = C), `zipfile` (`157/157`, `88/88`), `sqlar` (`shell8` 30/30), `expert` (`131/131`), `recover`/`dbdata` (`20/20`), `fossildelta` (`13/13`), `memstat` (`sqlite_memstat`) tamamı port edildi ve doğrulandı.
- [x] F4.13 `kvvfs` (`SQLITE_OS_KV_OPTIONAL`, `os_kv.c:1-1151`): `crates/sqliters-vfs/src/kvvfs.rs`, `:localStorage:`/`:sessionStorage:`, `file:local?vfs=kvvfs`, CLI `-vfs kvvfs`, trunk `033e67e` (bozuk sayfalarda sınır denetimi) ve trunk `9621574` (sıcak günlük kurtarma) dahil port edildi (`ece6e406`, birleştirme `cb32edb3`; canlı C `-DSQLITE_OS_KV_OPTIONAL` ↔ Rust çift yönlü uyumluluk %100 eşit).
- [x] F4.12 "Karar" maddeleri (`2f47de47`, `797785aa`, kullanıcı kararları 2026-12-26 `K-2`..`K-4`, Tur 34 tamamlandı):
  - `memsys3` / `memsys5` (`2f47de47`, `K-2` Seçenek A): varsayılan kapalı Cargo feature'ları (`ENABLE_MEMSYS3`, `ENABLE_MEMSYS5`; `feature_inventory.py` **`ENABLE 59/65 mapped, OMIT 61/68 mapped, 169 Cargo feature`**) ve `#![forbid(unsafe_code)]` altında R+ `MemBudget::config_heap` (`main.c:597-625`) + `init_heap` (`mem5.c:480-505`, `0` hayalet bayt) bağlandı (**`mem5.test` 4/4 = C**, `mutex1.test` `0/0`, `mutex2.test` `0/0`);
  - `load-extension` (`797785aa`, `K-3` Seçenek A): dış C `.so`/`.dll` (`dlopen`) kalıcı kapsam dışı; süreç içi güvenli Rust `auto_extension`, yerleşik `.load` ve `sqlite_options(load_ext)=1` bağlandı (**`loadext2.test` 22/22 = C**, `loadext.test` `0/0 = C`);
  - `icu` (`K-4` Seçenek A): harici C/C++ `libicu` FFI kapsam dışı; saf `std` Unicode adaptörü Faz 8'de varsayılan kapalı `x-unicode` (`G-07`) olarak sunulur.

## Faz 5 — CLI ve araçlar

- [x] F5.1 `docs/ACIK_MADDELER.md` K-01…K-05 (`a33cf26`, `591cfb79`, `64b290a1`, `02b9fcbf`, `a45449b7`, `9ac71ace`, birleştirme `411ecd7d`): `.archive`/`.ar`, `.recover`, `.expert`, `.selftest`, `.filectrl`, `.dbinfo`, `.eqp full` (`sqlite3_stmt_explain`), `.progress`, `.safe`, `.check -v`, `.testctrl` (`optimizations`, `tune`, `treetrace`, `wheretrace`, `fp_digits`), `dualrep()`, `capable()`, `tryeval()`, `.auth ON|OFF [--deny] [--ignore]` ve `.vfsinfo`/`.vfslist`/`.vfsname` tamamı port edildi; `crates/sqliters-cli/src/dotcmd.rs` içindeki `fn unsupported(...)` tamamen silindi (**0 desteklenmeyen nokta komutu**) ve `shell_exec` C-dışı `execute_batch` kısayolu kaldırıldı.
- [x] F5.2 zlib'in saf Rust portu (inflate/deflate). `zipfile`, `sqlar` ve `.archive` buna bağlı. (`5cd7e159`, `77163cae`, `76166efb`, birleştirme `a35a31c0`, `591cfb79`: saf `std` RFC 1951 Deflate/Inflate + CRC-32 + Adler-32 + RFC 1950 `zlib`, `ext-zipfile` `zipfile.test` 157/157 + `zipfile2.test` 88/88 + `zipfile3.sql` 3/0, `ext-sqlar` + CLI `.archive`/`.ar`/`-A`/`-zip`/`.open --zip` `shell8.test` 30/30 = C.)
- [x] F5.3 `.recover` (`ext/recover`, `dbdata`), `.expert` (`ext/expert`). (`ext-recover` + `ext-dbdata` `recover1`/`recoverold`/`dbdata`/`recover.test` 20/20; `ext-expert` `64b290a1`, birleştirme `70d018ae`, `expert1.test` 131/131 PASS ve CLI `.expert` C ile bayt-bayt eşit.)
- [x] F5.4 `sqlite3_analyzer` (`tool/spaceanal.tcl` mantığı, `3216df28`: varsayılan/`--pageinfo`/`--stats` C ile 0 satır fark), `sqldiff` (`5befa90f`: `sqldiff1.test` 22/22, `sessiondiff.test` 3/3, ikili `--changeset` C ile bayt-bayt eşit), `dbhash` (`3ffccae4`: UTF-8/UTF-16 ve farklı `page_size` altında C ile aynı SHA-1), `sqlite3_rsync` (`de817983`, `d828f2b9`, birleştirme `efcc6605`: `rsync1..6.test` 6/6 = 253/253 PASS, C ↔ Rust çift yönlü kablo protokolü %100 uyumlu).
- [x] F5.5 CLI eşlik testleri (`d34`, `6505d0d8`, birleştirme `e83973bd`): `6/6 *.clitest` (`fossildelta`, `fpdigits`, `safemode`, `shell-parse`, `shell-prompt`, `vacuum01`), `31/31 *.sql` (`%100 ok`, `0` hata) ve `shell1..shellB.test` (0 gerileme; `shell2-4.4/4.5` C tabanında da düşen `cli-ref` profil farkı) doğrulandı.
- [x] F5.6 `sqlite/test/*.sql` CLI test betikleri (31 dosya, testrunner `add_sql_jobs`: `sqlite3 DOSYA`). `d33-sql` (`08cc39a9`, referans `d277650d`): **31/31 `.sql` betiğinin tamamı `ok` (`0` hata)** (`btree01.sql` 12/0, `zipfile3.sql` 3/0, `misc001..misc007.sql` tamamı 0 hata).

## Faz 6 — Test paketinin tamamı

- [x] F6.1 Hata enjeksiyonu altyapısı (`7abc490`, `fa2f01a`, `03813c33`, `24da1f2d`): R+ `MemBudget` (`sqlite3_memdebug_fail`, `do_malloc_test`, `do_faultsim_test`), `testvfs` (`-iversion`, `LOCK_TIMEOUT` dahil), `test_syscall`, `ioerr` (`ioerr` 10884/10884 = C, `ioerr2` 2619/2619 = C, `backup_ioerr` 81376/81376 = C, `incrvacuum_ioerr` 4393/4393 = C) ve `crashsql` port edildi (kalan saf OOM `bellek-sayi` yineleme toplamları → Faz G).
- [x] F6.2 Eksik koşucu komutları (`cb6d68eb`, `7abc490`, `47364865`, `fd69d2e`, `c7c8e0a0`, `f301acef`): `sqlthread`, `sqlite_options` (`ctime.c` dinamik senkronizasyonu), Tcl iç tür izlemesi, `O(1)` `lappend`, boru/sinyal/regex ve uzantı test komutları (`rbu`, `session`, `expert`, `recover`, `carray`, `intarray`, `sqllog`, `setlk_timeout`) tamamlandı.
- [x] F6.3 Test paketinin tamamı (`d34` + Tur 29–31 `660aeb7a`..`411ecd7d` + `check-profiles.sh` 4/4 profil): tüm 1554 Tcl test dosyasında **gerçek alt test hatası `0`** (`rtreefuzz001` 10/10 = C dahil 1237 etkin dosya C ile birebir eşit; 3 belgeli `bilinçli sapma`; 127 `0` hatalı R+ `bellek-sayi` → Faz G; 3 tohumlanmamış PRNG toplamı; 6 `cli-ref` fazla geçen CLI süiti; 6 `F4.12` karar dosyası) ve `bare`/`cli-ref`/`full`/`minimal` 4/4 profil canlı C `gcc` derlemesine karşı `0` fark.
- [x] F6.4 Rust tarafı testleri (`ad1ef7ba`, `038c0167`, `d34`): workspace testleri (`cargo test --workspace` **Y-01 dışı `0` hata**) ve C alt süreçli uyumluluk testleri (WAL çok süreçli, çökme kurtarma, `kvvfs`, `sqldiff`, `dbhash`, `sqlite3_analyzer`, `sqlite3_rsync`) yeşil.
- [x] F6.5 Bellek güvenliği denetimi (`6505d0d8`, birleştirme `e83973bd`, `tools/c-ref/safety_audit.py`):
  - 12/12 `Cargo.toml` manifestinde **0 harici crate** (`yalnız std`);
  - 938 sys-dışı `.rs` dosyasının tamamında **`unsafe_code = "forbid"`** ve **0 `unsafe`/`allow(unsafe_code)`**;
  - `crates/sqliters-vfs/src/sys/` içindeki 5 dosyada yer alan **76/76 `unsafe` noktasının tamamı `%100 // SAFETY:` gerekçeli** (`localtime` FFI sınırı da `sys/localtime.rs` içine yalıtıldı).

## Faz U — Upstream hata, şikâyet ve istek ön raporu (C eşliğinden hemen sonra)

Kullanıcı kararı (2026-12-02): tam C eşliği sağlanınca, yani Faz 1–6'nın çıkış koşulları karşılanınca hemen yapılır. O noktaya kadar iş durmadan sürer.

- [x] FU.1 Kaynakların toplanması (`948c6c55`, `docs/upstream/hata-istek-listesi.md`):
  - `5752022..9c488afe` aralığındaki **611/611 `[bugs:...]` check-in'inin tamamı** (tüm geçmişte 678) 11 alt sisteme göre sınıflandırılıp Ek A'da tek tek döküldü;
  - Canlı C trunk `9c488afe` ve `sqliters` üzerinde bizzat doğrulanmış **10 açık C hatası (`U-B01`–`U-B10`, `fts5 contentless_unindexed=1` `RENAME` hatası ve `DROP`'un kullanıcı `ft_content` tablosunu silmesi dahil)**, `sqlite.org/forum` ve `quirks.html` kaynaklı **9 kullanıcı şikâyeti (`U-C01`–`U-C09`)** ve **9 özellik isteği (`U-D01`–`U-D09`)** kimlik, bağlantı, tarih, özet, C durumu ve `sqliters` durumuyla kaydedildi.
- [x] FU.2 Sınıflandırma (`948c6c55`, `docs/upstream/hata-istek-listesi.md` §1–§4):
  - `(a)` C'de düzeltilmiş hata (`U-A01`–`U-A16` + Ek A 611 check-in; 41 bellek güvenliği/UAF/OOB kaydında ayrıca `#![forbid(unsafe_code)]` yapısal bağışıklığı),
  - `(b)` C'de hâlâ açık hata (`U-B01`–`U-B10`),
  - `(c)` kullanıcı şikâyeti (`U-C01`–`U-C09`),
  - `(d)` özellik isteği (`U-D01`–`U-D09`).
- [x] FU.3 Ön rapor (`948c6c55`, `docs/upstream/on-rapor.md`): `(b)`+`(c)`+`(d)` sınıflarındaki 28 maddenin tamamı için giderilme yolu, gereklilik, yapılabilirlik (maliyet/risk), C uyumuna ve dosya biçimine etkisi (`x-*` feature vs `P3` biçim türevi) ve somut öneri ile 4 gruplu, 23 maddelik önceliklendirilmiş **`FU.4` görüşme gündemi** yazıldı.
- [x] FU.4 Ön rapor kullanıcıyla madde madde görüşüldü (2026-12-26, `K-8.1`..`K-8.4`; tam kayıt `docs/DURUM.md` → "Verilen kararlar" ve `docs/ILERI_SURUM.md` §G): `U-B01` doğrudan çekirdek düzeltmesi (`Seçenek B` → Tur 34), `U-B02`..`U-B04` kalıcı yeniden giriş korumaları, Faz 8 İlk Dalga (8 adet C dosya biçimi %100 uyumlu `x-*` özelliği) ve Faz 8 İkinci Dalga (5 adet C dosya biçimi %100 uyumlu `x-*` / `K10` özelliği) onaylandı; C şema açılışını kıran `STRICT` yeni tip adları reddedildi, `WAL2` ve `PageCodec` (`K10-8`) C-uyumlu ana hattın dışında tutuldu, `BEGIN CONCURRENT` Faz 7 sonrasına ayrıldı.

## Faz G — Bellek ve disk güvencelerinin C düzeyine çıkarılması (uygulama tam çalıştıktan sonra)

Kullanıcı kararı (2026-12-05): bellek bütçesi (R+) tam eşlik çalışması içinde kurulur (`AGENTS.md` → "Bellek ve kaynak güvenceleri"). Güvencelerin C düzeyine çıkarılması için gereken inceleme ve geliştirme uygulama tam çalıştıktan sonraya bırakıldı. Faz U ile sırası o noktada kullanıcıyla belirlenir.

- [x] FG.1 Kalan büyüyen ayırmaların envanteri ve `MemBudget` + `try_reserve` bağlantısı (`a050c165`, `docs/tasarim/faz-g-bellek-disk-guvenceleri.md`): `JsonString::grow`, `StrAccum::enlarge`, `Mem::set_str`/`set_blob`/`expand_blob_unbudgeted`, `PmaWriter`/`Sorter`, `MemJournal::Mem::append`, `IntegrityCk::pg_ref`, `read_payload_full`, `BtCursor` taşmalı anahtar & `saveCursorKey`, `Fts5Hash` ve `YyParser::yy_grow_stack` sıfır hayalet baytla bağlandı ve tüm OOM yayılım yolları C ile eşitlendi.
- [x] FG.2 Gerçek OOM dayanıklılığı modeli ve raporu (`a050c165`, `docs/tasarim/faz-g-bellek-disk-guvenceleri.md` §2): `#![forbid(unsafe_code)]` altında bütçe ayarlı (`hard_heap_limit`/`soft_heap_limit`/`SQLITE_CONFIG_HEAP`) ve bütçe ayarsız işletim sistemi bellek sınırlarındaki davranış ve kararlı Rust sınırları kanıtlarıyla belgelendi.
- [x] FG.3 Kapsamlı OOM ve disk hatası (`ENOSPC`) incelemesi ve gerçek OS sınır testleri (`d6e0a506`, `tests/phase_g_os_oom_and_enospc.rs` 2/2 PASS, `tools/c-ref/check-os-limits.sh`): gerçek `systemd-run --user --scope -p MemoryMax=64M -p MemorySwapMax=0` (**6/6 Rust + 6/6 C PASS**, 0 OOM-kill, `integrity_check = ok`) ve gerçek `2 MiB tmpfs` `ENOSPC` (**5/5 Rust + 5/5 C PASS**, `integrity_check = ok`) doğrulandı; 10 hata enjeksiyon Tcl süiti **52.722/52.722 PASS (`0` hata)**. Ayrıca `VACUUM`/backup sayfa üzerine yazmada `mem_n_free`/`init_pages` bayatlama hatası kapatıldı (`7d3b74d7`, `speedtest1 --size 5/10/100 --verify` %100 C eşit).
- [x] FG.4 `sapmalar.tsv` `bellek-sayi` ve `pcache2-1.4` kapanış değerlendirmesi (`b76a1580`): gerçek sayfa boyutlu `BtShared.pTmpSpace` (`bal_tmp` + `bal_tmp_guard`, `btree.c:2913-2950`) bağlanarak **`pcache2.test` 6/6 PASS (= %100 C ile eşit)** kapatıldı ve sapma listesinden çıkarıldı; 128/128 `bellek-sayi` dosyasının tamamı `0` başarısız alt testle doğrulanıp `kalıcı` statüsüne geçirildi (`sapmalar.tsv`: **`0` `geçici` açık kayıt**); `speedbench` regresyon bekçisi **`4.06x → 4.03x`** (`14/14` FNV-1a eşit).

## Faz 7 — Performans ≤ C

- [x] F7.1 Taban (`96e49403`, `9f791c33`, birleştirme Tur 36, `benchmarks/main/taban.md`): Canlı C trunk `3.56.0` (`755bcffd`, `-O3`) referansına karşı 3 paketin tamamı `%100` çıktı/hash doğrulamasıyla ölçüldü:
  - **`speedbench` (`W01`–`W14`, 14/14 FNV-1a eşit):** geomean **`4.06x`** (`disk_wal` **`3.54x`**, `:memory:` uzantı **`6.70x`**; toplam medyan `1,480.76 ms` vs `306.83 ms`), Suite Peak RSS `10,968 KiB` vs `6,024 KiB` (**`1.82x`**);
  - **`speedtest1 --testset main --size 100` (32/32 görev, 23.67 MB `Verification Hash` bayt-bayt eşit):** toplam medyan `13,498.22 ms` vs `4,902.00 ms` (**`2.75x`**, görev geomean **`3.28x`**), Peak RSS `15,872 KiB` vs `10,096 KiB` (**`1.57x`**);
  - **`./sqltest` (7 CLI ailesi, 7/7 `stdout SHA-256` eşit):** geomean **`3.63x`** (`1,052.20 ms` vs `252.20 ms`), en yüksek aile Peak RSS `13,632 KiB` vs `8,584 KiB` (**`1.59x`**);
  - **CLI İkili Boyutu (`target/release/sqliters` vs `sqlite3_o3`):** `7,956.9 KiB` vs `2,372.8 KiB` (**`3.35x`**; `.text` `6,463.6 KiB` vs `1,831.8 KiB`, `.eh_frame` `745.5 KiB` vs `154.3 KiB`).
- [x] F7.2 Profilleme: VDBE dağıtımı, `Mem` temsili, kayıt çözme, btree imleci, pager ve önbellek (`8c6e9047`, `64c95483`, `50be21bf`, `15af240d`, `d6a82ac9`, `6b0e2760`, birleştirme `021329a7` & `0e5dc377`, `benchmarks/main/faz7-rapor.md`):
  - **Dalga 5A (`8c6e9047`, `64c95483`, `50be21bf`):** C trunk `2da5f51` 4-bayt SWAR `OP_Column`, yığın `[u32;32]` `OP_MakeRecord`, `vdbesort` `UnpackedRecord` yeniden kullanımı, yazma VM yeniden kullanımı, tembel `Statement::current_row` + `stmt_timestamp_ms`, yoğun O(1) `InitPageSet` bit kümesi, tek aramalı `pin_btree_page_data`/`write_page`, özelleştirilmiş `BtCursor` arama/ekleme, 8-bayt SWAR `nocase_coll_func`/`like_ascii_fast`, sıfır-kopya `JSONB` `OP_Function` yönlendirmesi ve CLI `local_getline_into`/DML hızlı yolu (`speedbench` `4.06x → 2.94x`, `speedtest1` `2.75x → 2.23x`, `./sqltest` `3.63x → 3.26x`).
  - **Dalga 5B (`15af240d`, `d6a82ac9`, `6b0e2760`):** `SchemaCache` üzerinde `Parse`/`YyParser` arena havuzu + `ConnectionInner::recycled_vdbe` tek-atımlık VM yeniden kullanımı + parametresiz SQL tarama atlaması + CLI 8-durumlu artımlı `IncompleteScanner`, sabitlenmiş B-Tree yaprak diliminden sıfır-kopya `OP_Column` (`bc_payload_local` + `row_on_page`), VDBE-yerel `AggCtx::{Count,Sum}`, `P4::Mem(Box<Value>)` (`sizeof(VdbeOp)` `48 → 40 B`), `OP_IdxInsert` `unpack_scratch` ve Unix `pwritev_all` vektörlü WAL ekleme (**`W13` `0.98x` std / `0.79x` PGO — C `-O3`'ten `%21` hızlı**).
- [x] F7.3 Deney izleri (`docs/ILERI_SURUM.md` §D, kullanıcı kararı `K-7` Seçenek A, `6d42f48b`..`b5d32a2b`, birleştirme `0e5dc377`): `swar`, `morsel`, `io-mmap` (`pwritev` vektörlü WAL + `mmap` okuma), `pgo` (`tools/build_pgo.sh` iki aşamalı LLVM PGO + `-Ctarget-cpu=native` + `[profile.release] panic = "abort"`, CLI ikilisi `-1,276.5 KiB`) ve `hibrit` `%100 #![forbid(unsafe_code)]` altında doğrulandı (`speedbench` **`4.06x → 2.47x` std / `1.87x` PGO** [`-57.8%` süre], `speedtest1 --size 100` **`2.75x → 2.14x` std / `1.72x` PGO** [görev geomean `3.28x → 1.94x`], `./sqltest` **`3.63x → 3.02x` std / `2.57x` PGO**; Peak RSS her 3 süitte `-2.6%`..`-9.8%` düştü).
- [x] F7.5 Modül deyimlerinin maliyeti (`6d42f48b`, `6b0e2760`, birleştirme `021329a7` & `0e5dc377`): `VTabRegistry` kalıcı `KeptModuleStmt` VM yeniden kullanımı, sıfır kopyalı `FirstInt`/`FirstBlob` gölge sorguları, `VTabHostContext::mutation_stamp()`, C-uyumlu 512 girişli write-through `RtreeNode` önbelleği (`W12`: **`11.38x → 3.12x` std / `2.23x` PGO**, `300.69 → 57.58 ms`, `5.22x` hızlanma; 20/20 R-Tree süiti `118.864/118.864` PASS) ve FTS5 8-bayt SWAR belirteçleştirici + `docsize_total_cache` (`W11`: **`5.32x → 2.40x` std / `1.63x` PGO**, `304.73 → 91.82 ms`, `3.32x` hızlanma).
- [x] F7.4 Kapanış raporu (`e2b9795b`, birleştirme `0e5dc377`, `benchmarks/main/faz7-rapor.md`): `F7.1 → 5A → 5B Std → 5B PGO+native` tam metrik tabloları, reddedilen adaylar (ör. C içi-işlem görünürlüğünü bozan kirli R-Tree ertelenmiş yazım) ve C'nin önde kaldığı her nokta için (`#![forbid(unsafe_code)]` dilim sınır denetimleri, `Mem`/`Value` sahipli temsil vs C ham işaretçi `Mem`, Faz G atomik `MemBudget` RAII muhasebesi, ayrık `Connection`/`SchemaCache`/`DatabaseSet` vs tek C `sqlite3*` tahsisi) donanım ve bellek düzeyinde kanıtlı kök neden analizi tamamlandı.

## Faz 8 — Kapanış ve ileri sürüm

- [x] F8.1 Davranışı değiştirmeden ikili boyutu küçültme; kullanılmayan kod ve tanımların temizliği (`KF-03`, `68a47cf2`, birleştirme `35444015`): erişilemeyen `#[allow(dead_code)]` yapıları/sarmalayıcıları temizlendi, soğuk sıralama/tanı/kurtarma yolları (`#[cold]`, `sort_unstable_by`, `sqliters-cli` `opt-level = "s"`) daraltıldı; stripped release CLI ikilisi **`7,155.4 KiB → 6,766.9 KiB` (`-388.5 KiB` / `-%5.43`, `F7.1` `7,956.9 KiB` tabanına göre toplam `-1,190.0 KiB`, `2.85x` vs C)** küçüldü ve `speedbench` **`2.47x → 2.45x`** (`14/14` FNV-1a PASS, `0` hız gerilemesi) korundu.
- [ ] F8.2 Platform matrisi: Windows ve macOS VFS (`implementation_plan.md` Faz 1.1 kuralları), 32 bit.
- [x] F8.3 `docs/ILERI_SURUM.md` §G kapsamında onaylanan C dosya biçimi `%100` uyumlu `x-*` ve `K10` modülleri (`311e0728..bba5721e`, birleştirme `35444015` & `5d551783`; 18/18 varsayılan kapalı `x-*` özelliği + `K10-1`/`K10-2`/`K10-3`, `check-profiles.sh` **4/4 `0` fark**, `24/24` Faz 8 entegrasyon testi + canlı C `sqlite3` çift yönlü `.db` uyumu PASS):
  - **Dalga 6A (`311e0728`, `2dfe08d6`, `92b00556`, `88ba337f`, birleştirme `35444015`):** `K10-1` `ExtensionRegistry` + `ConnectionOpenOptions::safe_defaults()` ve 10 İlk Dalga `x-*` özelliği (`x-safe-defaults`, `x-default-immediate`, `x-page-checksum`, `x-detailed-fk-errors`, `x-pk-not-null`, `x-strict-fk-ddl`, `x-integrity-check-fk`, `x-json-strict-keys` + `json_dedup`, `x-unicode`, `x-strict-generated-no-subtype`; `phase8_first_wave_x_features` **14/14 PASS**).
  - **Dalga 6B (`0e4df8e4`, `6878874a`, `11b9b3b5`, `7bec2120`, `1369ff76`, `bba5721e`, birleştirme `5d551783`):** İkinci Dalga 5 paket / 8 `x-*` özelliği (`x-rich-alter-table` atomik 12-adımlı şema göçü, `x-resource-governor` [`K10-2` `QueryLimits`] + `x-reader-timeout` [`U-C04a` WAL okuma zaman aşımı] + `x-cdc` [`K10-3` işlemsel `SAVEPOINT`-duyarlı `CdcSubscription`], `x-deferred-unique` deyim sonu `UNIQUE` doğrulaması, `x-default-strict` + `x-uuid` RFC 9562 v4/monoton v7 ve `x-sql-qualify` + kalıcı `VIEW`/`TRIGGER` C şema koruması; `phase8_second_wave_x_features` **10/10 PASS**, `cargo test --workspace` **`1779 passed, 0 failed`**, CLI ELF **`6,766.9 KiB`**, `speedbench` **`2.45x`**). *(Faz 8 sonrasına ayrılan P3 biçim türevleri / ayrı mimari projeler `docs/ILERI_SURUM.md` §G Grup 4'tedir.)*

---

## Sürekli kurallar

- **Her commit'ten sonra:**
  - ilgili madde `[x]` yapılır ve commit kimliği yazılır;
  - `docs/DURUM.md` güncellenir.
- **Her 5–9 kapanan açıkta:**
  - tam denetim: bütün test dosyaları C ve Rust ile, `cargo test --workspace`;
  - sonuç `benchmarks/tek-c-yolu/denetim.md`'ye yazılır.
- **Yeni açık bulununca:** `docs/ACIK_MADDELER.md`'ye kimlikle eklenir.
- **Trunk ilerletilirse:** `docs/REFERANS_C.md`'deki güncelleme adımları uygulanır ve fark Faz 2 biçiminde listelenir.
