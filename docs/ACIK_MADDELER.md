# Açık maddeler (2026-12-02 devri)

Bu liste, 2026-11-28 ile 2026-12-02 arasında `c-esligi-acik-maddeler` dalında ertelenmiş açıklardır. Kaynağı ajan hafızasındaki iş kuyruğu ve `target/perf-work/f2a7b86-c-esligi.cSEJFQ/KAYIT.md` (b31–b38 denetimleri). Tek C yolu kararından sonra açıklar yeniden sınıflandırıldı.

Sınıflar:
- **M (motor)**: yalnız motor (OFF) hattında görülen fark. Motor silinince madde kendiliğinden kapanmaz. Aynı test, C yolunda yeniden ölçülür (Faz 1 → 1.6). Fark C yolunda da varsa madde C sınıfına taşınır.
- **C (C yolu)**: C portunda eksik ya da yanlış olan bir karar. Port edilerek kapatılır.
- **H (koşucu)**: Tcl test koşucusunda (`sqliters-tcltest`) eksik komut veya tip modeli.
- **K (CLI)**: `sqliters-cli` eksikleri.

Kapatılan madde silinmez. `[x]` işaretlenir ve commit kimliği yazılır. Böylece sonraki ajan neyin neden kapandığını görür.

## C — C yolunda port edilecek kararlar

- [ ] **C-01 Bağlantıya yeniden giriş.** C'de bir uygulama fonksiyonu, sanal tablo ya da geri çağrı aynı bağlantıda SQL hazırlayıp yürütebilir. İç içe DML statement journal kullanır.
  - Testler: tkt3718, misc8, hook-3, tkt3080, e_blobclose, bestindexE, progress-1.5/1.7, tkt-f7772, eval, bestindex6/B, misuse-1.4 (`x_sqlite_exec`), tkt-b72787b1 (fonksiyon başka bir deyimi adımlıyor), vtab1-23.x.
  - Tek yolda bu, `sqlite3_prepare`/`step`'in aynı `sqlite3*` üzerinde yeniden girilebilir olmasıdır (main.c/vdbeapi.c modeli).
  - Yapılanlar:
    - `OP_SqlExec` P1&1 (6db3cb4);
    - pragma sanal tablolarının PRAGMA'sı C'nin üreticisi ve makinesiyle (0d95489, 07c0e07). Kalan: makinenin koşamadığı program ve SQLITE_SCHEMA sonrası yeniden hazırlama motorun sorgusuna gidiyor.
    - `sqlite_check_type()` (4cbb779), `OP_VRename` (40f62fa).
  - **İç içe deyimlerin trace/profile olayları:** makinede koşan iç deyimlerde tamam (OP_SqlExec P1 0/2, checkTypeFunc, pragma tablosu; vdbe_host `nested_trace_*`). Kalan: `sqlite3AnalysisLoad`'ın stat1 sorgusu (motor iç deyim olarak koşmuyor) ve modüllerin gölge tablo deyimleri.
  - Eski not: C'de `sqlite3_exec`/`sqlite3_prepare` ile bağlantıda koşan her iç deyim bunları üretir; Rust iç deyimler için hiç olay üretmiyor. Bunlar:
    - `sqlite3AnalysisLoad`'ın stat1 sorgusu;
    - `OP_SqlExec` P1=0'ın ANALYZE'ı;
    - modüllerin gölge tablo deyimleri.
    - Örnek: `db profile` açıkken `ANALYZE`. C önce `SELECT tbl,idx,stat FROM 'main'.sqlite_stat1`, sonra `ANALYZE` bildiriyor; Rust yalnız `ANALYZE`'ı.
    - İç deyim için bir `sqlite3_stmt` kimliği ve OP_Init'te TRACE_STMT, sonlanışta PROFILE gerekiyor. `OP_SqlExec` P1&1 ve VACUUM `mTrace`'i sıfırlar.
  - R-Tree `xIntegrity` (`rtreeCheckTable`): C, `bInt`'i tablonun kendisinden "SELECT * FROM %Q.%Q" ile okur. Port tabloya yeniden giremediği için bunu tablonun koordinat türünden alıyor. Fark yalnız ilk satırı okunamayan bozuk bir `rtree_i32` ağacında (C'de `bInt` 0).
- [ ] **C-02** Eskimiş şemayla (SQLITE_SCHEMA) `OP_Transaction`'da düşen DDL programı yeniden hazırlanmıyor (schema3, exists-*-1.x.2). Bağa bağlı yeniden hazırlama kuralı (expmask; reprepare-1.2/1.3/1.4) da eksik.
- [x] **C-03 Yetkilendirici iki fazı.** F1.6 ile kapandı: yetkilendiriciyi artık C'nin üreticisi sorar (auth.c portu 16840df, yönlendirme bu adımda). auth.test 379/379, auth3 ve alterauth* C ile eşit.
  - Kalan iki fark, auth2-2.4 ve auth2-3.2, P-01'e bağlı. Başka bir bağlantı şemayı değiştirince C hazırlamada önbellekteki eski şemayı kullanır, `OP_Transaction`'da SQLITE_SCHEMA alıp deyimi yeniden hazırlar ve yetkilendiriciyi ikinci kez çağırır. Rust şemayı hazırlamada taze okuduğu için yeniden hazırlamıyor.
  - Henüz motorda: yetkilendiricili ATTACH/DETACH ve PRAGMA (pragma.rs'deki geçici ret, `FunctionListAuthorization` taklidi, lib.rs'deki pragma yardımcılarının `authorizer.is_some()` koşulları). Bunlarda motorun yürüyüşü yetkilendiriciyi soruyor.
- [ ] **C-04** `SF_NestedFrom`: parantezli join listesi sağ terim ya da takma adlı/ON'lu terim olarak gelince. Testler: join2-1.7, joinB/C/H/7/9, selectD (~400 alt test). Parser ve üretici birlikte ele alınır.
- [ ] **C-05** `OP_Column` TOOBIG kararı C'de yazmacın szMalloc/lookaside modeline bağlı (length-limit5 r4/r5/r7).
- [ ] **C-06** `SQLITE_LIMIT_LENGTH`'i aşan fonksiyon hata metni `""` olur.
- [ ] **C-07** Saklı CHECK içindeki bilinmeyen fonksiyon hatası prepare anında verilir: "unknown function: f()" (check-7.5).
- [ ] **C-08** SELECT çözümleme sırası: C, ON koşullarını sonuç kümesi ve HAVING'den sonra, WHERE içinde çözer.
- [ ] **C-09** `sqlite3TriggerStepSrc`, tetikleyici UPDATE hedefindeki takma adı atar.
- [ ] **C-10 Sanal tablo kilitleri.** DROP kilidi açık imleç sayısıyla belirlenir (vtab1-23.2). Yok edilmiş bir VTable, `VOpen`'da SQLITE_LOCKED verir.
- [ ] **C-11** LOCAL indeks hücresinin kayıt karşılaştırması: C `aKey1` ile sayfa içini okur, Rust sıfırla doldurur. Sonuç: pragma-22'de 2 fazla "row missing".
- [ ] **C-12** Hücre ofsetleri C'de `maskPage` ile, aralık denetimsiz okunur; Rust `raw_cell_offset` bunları reddediyor. Testler: pragma6-1.2, corruptE, corruptI-3.2. btree'de ~20 yer.
- [ ] **C-13** Bozuk sayfalarda btree delete/overwrite eşliği: corruptC-2.2/2.9, corruptN-4.2/7.x, rtreefuzz001 hata metinleri.
- [x] **C-14 Hata durumu modeli.** `ConnectionInner::poison_with()` kaldırılır; C'deki gibi yapılır. **Durum (2026-12-07):** `Poisoned`/`poison_with`/`VacuumFail::Poison` kaldırıldı (55ccf96, R13; R15 doğruladı, `414bb6b`'de birleşti). ioerr.test artık betik hatasıyla durmuyor: 10585/10655, C 10884/10884; görünür hale gelen 70 alt test düşüşü Y-33'te.
  - `sqlite3VdbeHalt` başarısız deyimde `sqlite3RollbackAll(SQLITE_ABORT_ROLLBACK)` yapar.
  - pager ERROR durumu bir sonraki unlock'ta temizlenir.
  - Test: ioerr2-6.
- [ ] **C-15** Pager `dbSize`/`dbOrigSize` C'deki gibi dosya boyutundan hesaplanır: journal başlığındaki ilk boyut, hangi sayfaların journal'a yazılacağı, geri alma kesme boyutu (fallocate-1.7, tkt2285 benzeri). `tx_orig_page_count` 26 yerde kullanılıyor.
- [ ] **C-16** Ekli veritabanında `ORDER BY x COLLATE app` bayat kapsayan indeksi taramalı (e_reindex). Nitelemesiz `REINDEX t1` yalnız ilk bulunan tabloyu yeniden kurmalı.
- [ ] **C-17** `PRAGMA optimize` için `TF_MaybeReanalyze` (busy-3.5/3.7).
- [ ] **C-18 ALTER yeniden adlandırma ayrıntıları.**
  - Yeniden adlandırma kipinde adlı WINDOW tanımları ve frame'ler (altertab3-19/20).
  - altertab-33.1: trigger UPDATE-FROM'un ON'undaki `(SELECT a)`.
  - `sqlite_rename_quotefix` (alterqf).
  - altercol-13.1.5/13.1.7/23.0/23.20.
  - fkey1-8.3.
- [ ] **C-19** Şema yüklenirken üretilmiş sütunlar çözümlenir; hatalı olan NULL ile değiştirilir (gencol1-15.20).
  - Neden (2026-12-03): codegen'in normal şema yüklemesi (`sqlite3_init_callback`, `init_check` yokken) başarısız satırı `bad` diye işaretliyor; deyim motora düşüyor ve motor "no such column" veriyor.
  - C ise `corruptSchema` ile şunu yapar: writable_schema açıksa tabloyu NULL ifadeyle yükler (`SQLITE_NoSchemaError`); kapalıysa her prepare "malformed database schema (t1) - no such column: unknown" verir.
  - Şema hatası kararının codegen'e geçmesi F1.2'nin parçası. `trusted_schema=OFF` iken güvensiz fonksiyonlu şemanın yeniden yüklenmesi "malformed database schema … unsafe use of f()" vermeli.
- [ ] **C-20** WAL başlıklı deserialize imajı EXCLUSIVE kipte WAL açmalı (memdb1-830).
- [ ] **C-21** `VfsFile` `io_methods_version` eksik; `pagerFixMaplimit` buna bakıyor (sort5-1.0, testvfs `-iversion`).
- [ ] **C-22** Collation'a verilen metnin C işaretçi hizası (utf16align-1.2). Mem tampon kimliği sınıfı.
- [ ] **C-23** Uygulama collation'ının geri çağrı hatası makinede bir hata yoluyla dönmeli (collate4; vdbe.rs "application-defined collation"). Bugün program reddediliyor.
- [ ] **C-24 `sqlite3_log` eşliği.** C'nin log mesajlarının tamamı:
  - prepare hataları
  - "statement aborts at"
  - CORRUPT/CANTOPEN/MISUSE BKPT satırları
  - autoindex uyarısı
  - WAL/journal kurtarma bildirimleri
  - os_unix hataları
- [ ] **C-25** Sanal tablolar için `table_column_metadata`.
- [ ] **C-26** `incrblob_err-4`: soğuk, çok taşma sayfalı blob okuması C'den çok daha az sayılan G/Ç yapıyor (5 ve 80 yineleme).
- [ ] **C-27** Tek işlemde CREATE TABLE deyim başına O(n): 2000 tablo dakikalar sürüyor (table-15). Artımlı ayrıştırma b7078d1 ile başladı; codegen şeması her deyimde baştan kuruluyor olabilir.
- [ ] **C-28** Sonuç satırlarındaki geçersiz UTF-8 TEXT ham baytlarıyla korunmalı. CLI C gibi ham baytı basmalı, `.sha3sum` aynı karmayı vermeli.
- [ ] **C-29** FTS5 kalanları: fts5aa-16.2 (yeniden giriş), fts5corrupt3/5, fts5vocab2. walcrash3 (1 alt test).

- [x] **C-30 Imposter tabloları (`SQLITE_TESTCTRL_IMPOSTER`).** C, deyimi `db->init.busy` ile hazırlar. `sqlite3EndTable()` tabloyu `init.newTnum` köküyle yalnız şemaya bağlar, kod üretmez. Kapandı (4c7dbd58): üreteç bu kipte `db->init.*` ile hazırlıyor (`imposterTable>=2` için TF_Readonly da), tablo hazırlama sırasında bağlantının şemasına bağlanıyor ve deyim C'deki gibi boş; motorun `exec_create_imposter_table`'ı silindi. Testler: imposter1, intreal, expridx1, intck1/2 (motor kapalıyken de C ile aynı).
- [ ] **C-31** Şema yüklenmemiş bir bağlantıda `SQLITE_LIMIT_COLUMN` < 5 iken C, şema tablosunun CREATE metnini ayrıştırırken "malformed database schema (sqlite_master) - too many columns on sqlite_master" verir (`sqlite3InitOne`). Rust bu durumda iç UPDATE'in "too many columns in set list" hatasını veriyor.

- [ ] **C-32 journal_mode değişimi pager'da C'nin yapısında değil.** `OP_JournalMode` makinede çalışıyor; mod değişimini motorun `engine::apply_journal_mode_on_slot`'u yapıyor (`set_journal_mode` → `stage_*_journal_mode`, "coordinated" çok veritabanlı sahneleme).
  - C'nin sırası: `sqlite3PagerOkToChangeJournalMode` → WAL'a giriş/çıkışta `sqlite3PagerCloseWal` → `sqlite3BtreeSetVersion` (işlem + sayfa 1 baytları 18/19) → `sqlite3PagerSetJournalMode`. İşlem, deyimin `sqlite3VdbeHalt` commit'inde biter.
  - Port edilecekler: bu fonksiyonlar pager/btree'de C'deki adlarıyla; sahneleme ve `coordinated_journal_mode` kalkar. Testler: jrnlmode*, wal*, e_walckpt, attach4.

- [x] **C-33 Şema yüklendikten sonra kaydedilen fonksiyon şema ifadelerini değiştiriyor (P-01'in davranış sonucu).** Kapandı (33f2585c): şema nesneleri C'deki gibi bir kez ayrıştırılıp saklanıyor; trustschema1 C ile aynı.
  - C şemayı bir kez ayrıştırır. Yükleme anında kayıtlı olmayan bir fonksiyon (`no_such_func`, `init.busy`'de hata değil) sonradan kaydedilince ifade yalnız kod üretiminde denetlenir (`sqlite3ExprFunctionUsable`, EP_FromDDL; trunk 40fed3d).
  - Rust her hazırlamada şemayı yeniden ayrıştırdığı için fonksiyonu o anki haliyle görüyor. DIRECTONLY ise yeniden ayrıştırma hata veriyor ("schema object whose SQL text the generator could not load") ve deyim motora düşüyor.
  - Test: trustschema1-5.1 (C hata veriyor, Rust INSERT'i yapıyor). Kalıcı şema (P-01) ile kapanır.

- [ ] **C-34 `SQLITE_DBCONFIG_ENABLE_ATTACH_CREATE` / `_WRITE` (trunk) yok.**
  - C: `db->flags`'ın `SQLITE_AttachCreate` ve `SQLITE_AttachWrite` bitleri. İkisi de varsayılan olarak açık (main.c 3502). `attachFunc` (attach.c 211) yazma kapalıysa dosyayı salt okunur, oluşturma kapalıysa `SQLITE_OPEN_CREATE`'siz açar. `sqlite3RunVacuum` ikisini de geçici olarak açar.
  - Rust'ta ATTACH her zaman oluşturur ve yazar. Varsayılanlarla fark yok; kullanıcı bunları kapatınca fark çıkar.
  - VACUUM'un C yolu portunda (C-01) bayraklarla birlikte gelir.

- [x] **C-35 İndeks yaprak sayfalarının boş alanındaki artık baytlar C'den farklı.** Kapandı: neden henüz port edilmemiş trunk check-in'i bbe31d3 idi (`editPage`'de önce `nCell -= nShift`, sonra kaydırma).
- [x] **C-36** `VALUES('a'),('A') EXCEPT SELECT 'A' COLLATE NOCASE` C'de boş, Rust'ta `a` (misc002.sql 120–230). Bileşik SELECT'te sütun harmanı. Kapandı: a8bdc0b'nin select.c kısmı (`multiSelectCollSeq`) eksik port edilmişti.
- [x] **C-37** `CREATE TABLE t8(a integer generated always, b)` C'de kabul edilir, Rust'ta sözdizimi hatası (misc002.sql 700–720). Lemon'da bir durumda açık eylemi olmayan anahtar sözcük ID'ye geri düşer (`yy_find_shift_action`); portun ayrıştırıcı tablosu ya da arama mantığı bu noktada C'den ayrılıyor. Kapandı: ayrıştırıcı tabloları ve `yy_find_shift_action` C ile aynıydı; fark, şema satırlarını ayrıştıran el yazması `sqliters-syntax` ayrıştırıcısındaydı: tür sözcüğü döngüsü `GENERATED`ta duruyordu, oysa C'de typename durumlarında `GENERATED` için eylem yoktur ve `%fallback` ile ID olur (lempar.c yy_find_shift_action, `iFallback`).
- [x] **C-38** `printf('%.0e %.0e', 8.5e2, 9.5e3)`: C `9e+02 1e+04`, Rust `8e+02 9e+03` (fptest01.sql). Kapandı: trunk bcbbcee (`sqlite3FpDecode` yuvarlamadan önce iki basamak fazla çeviriyor), port a77195c.
- [x] **C-39** `sha3_query()` içteki deyimin hatasını iletmiyor: `sha3_query('SELECT abs(-9223372036854775808)')` C'de "integer overflow" (sha1.sql). Kapandı: trunk eb14d27'nin portu (sha1.sql 16/0).
- [x] **C-40** `SQLITE_LIMIT_CTES` yok (trunk dac1b8d): `.limit` listesinde `ctes 50000` satırı eksik (`cli_c_parity_5j` `dot_limit`). Kapandı: bb85c91 (with1, with2 de C ile aynı).
- [x] **C-41** Ayrılmış şemada dbstat: C "no such database: aux2", Rust "no such table: aux2.sqlite_schema" (misc005.sql 1110). Kapandı: trunk dbstat.c farkı (5af112c, fbc8069, 9b0f74e).
- [x] **C-42 Panikler.** Kapandı (alt ajan, doğrulandı):
  - `select.rs:2330`: `countOfViewOptimization`'da C'nin pencere fonksiyonu denetimi (select.c:7558) eksikti (952c55a);
  - `fts5_index.rs`: bütünlük denetiminde sayfa numarası sınırı (fts5_index.c:8842) eksikti (70b2f36);
  - `rtree.rs`: `rtreeUpdate`'te REPLACE silmesi başarısızsa eski satır silinmemeli (rtree.c:3292) (228125b).
  - misc003.sql ve misc005.sql artık sonuna kadar koşuyor; select/window/rtree Tcl dosyaları d11 ile aynı.
- [x] **C-43** HAVING→WHERE eniyilemesi ve 64 bitlik eniyileme maskesi (trunk e275b41) yok; `.testctrl opt -HavingToWhere` etkisiz (havingtowhere.sql 21 hata). Kapandı: e275b41 + ad110ce (5b210a6), 7c8a0d3 (295a14f); havingtowhere.sql 50/0.
- [x] **C-44** negzero.sql'de 3 test farklıydı. Kapandı: trunk 7c7c4ef (REAL sütunda -0.0 işaretini korur; `sqlite3VdbeIntegerAffinity`), port dbad30d. nan.test de 47/47.
- [x] **C-45** `json.c` ve `json_each`/`json_tree` satır satır port değildi. Kapandı: `sqliters-types/src/json/` trunk json.c'nin (5af112c8) portu: JsonParse/JsonString, jsonTranslateTextToBlob, jsonbValidityCheck, jsonLookupStep (iLabel, iArrayIdx), jsonBlobEdit/JEDIT_*, jsonMergePatch, SQL fonksiyonları, toplamalar ve `JsonEachCursor`; ayrıştırma önbelleği deyimin auxdata'sında (JSON_CACHE_ID). Eski EditNode/`build_json_walk_rows` kodu silindi. misc003 560/565, misc004 2700–2760 ve 3400–3430 kapandı. misc001 810 JSON'dan değil, CASE içinde alt tür yayılımından (eski motor yolu) kalıyor. Kalan sınır: geçersiz UTF-8 bayt içeren TEXT sonuçlar API/CLI sınırında kayıplı (`Value::Text(String)`).
- [ ] **C-46** `db->nFpDigit` (SQLITE_TESTCTRL_FP_DIGITS) yok. C'de `vdbeMemRenderNum` "%!.*g" ile `p->db->nFpDigit` basamak kullanır; Rust'ta `Mem`'in bağlantıya erişimi yok, 17 sabit. Sonuç: fpconv1.test C'de 10, Rust'ta 6 test koşuyor; kabukta `.testctrl fp_digits` yok (misc001.sql 110/120). Yapılacak: bağlantı ayarı `Mem` dönüşümüne kadar taşınır (`sqlite3VdbeMemValidStrRep` dahil), sonra test1.c komutu ve kabuk kipi.
- [ ] **C-47** Geçersiz UTF-8 baytlı TEXT değerleri. C'de TEXT bir bayt dizisidir; `x'ff' || 'a'`, `readfile(..) || unhex(..)` ya da tek vekil (lone surrogate) içeren JSON dizgisi ham baytlarıyla taşınır ve fonksiyonlara, `writefile()`'a, CLI çıktısına aynen gider. Rust'ta VDBE `Mem` baytları tutuyor, ama fonksiyon arayüzü ve satır sınırı `Value::Text(String)` kullandığı için baytlar U+FFFD'ye dönüşüyor. Örnek: misc004.sql 1200–1223 süper-günlük adını `readfile()||unhex()` ile yazıyor, sihirli sayı bozuluyor (d8ab154'ün kendisi doğru: aynı betik baytlar Python'la yazılınca C ile aynı geçiyor). json ajanının raporunda da aynı sınır var (`json_extract('"\ud83d"','$')`). Yapılacak: fonksiyon/değer arayüzünde TEXT'in bayt olarak taşınması.
- [ ] **C-48** pager.c satır satır port değil. Sıcak günlük kurtarma (`replay_hot_journal_sections`, `finish_hot_journal`), commit ve günlük sonlandırma kendi yapısıyla yazılmış; trunk farkları (d8ab154, 63f025a, f282fbf) C'nin karar noktalarına karşılık gelen yerlere kondu. 936f407 (geçici veritabanında `eState<PAGER_WRITER_CACHEMOD` iken temizleme yok) ve 1a4affa (F2FS toplu atomik yazmadan dönüşte günlüğün eşitlenmesi; Rust'ta batch-atomic yok) için karşılık açıkça gösterilmedi. Yapılacak: pager.c'nin date.c/json.c gibi baştan portu.
- [ ] **C-49** Paylaşımlı önbellekte tablo kilitleri yok. `sqlite3TableLock()` (`crates/sqliters-codegen/src/schema.rs`) boş, OP_TableLock üretilmiyor; trunk 10c4e66/8500373'ün `vtabLockShadowTables()` adımı da bu yüzden taşınamadı. misc004.sql 2100/2110: `cache=shared` bağlantılarında ikinci bağlantı okurken R-Tree'ye yazma C'de "database table is locked" veriyor, Rust'ta geçiyor.
  - Hücre işaretçi dizisinin sonu ile hücre içeriğinin başı arasındaki baytlar farklı. C'de orada eski işaretçi baytları kalıyor; Rust'ta eski hücre içeriği kalıyor. Sayfa başlıkları ve hücreler aynı.
  - En küçük örnek: `CREATE TABLE t(v); CREATE INDEX tv ON t(v);`, ardından 2000 satır `INSERT INTO t SELECT x%7 FROM ...`. 5. sayfada 3 bayt fark var. 1000 satırda fark yok.
  - Muhtemel yer: btree.c'de ortadan bölünen eklemeler (`balance_nonroot` → `editPage` / `pageFreeArray` / `dropCell`'in işaretçi kaydırması). d9 öncesinden beri var (2026-12-03'te bulundu).

- [x] **P-01 Kod üretecinin şeması deyimler arasında kalıcı değil.** C şemayı bağlantı boyunca bir kez ayrıştırır (`DB_SchemaLoaded`). Rust kod üreteci her hazırlamada bütün `sqlite_schema` satırlarını yeniden ayrıştırıyordu; table.test (2000 tablo) d16'da 116 sn.
  - Kapandı (33f2585c): üretecin şema nesneleri (`sqliteint::SchemaCache`: arenalar ve `SchemaState`) bağlantıda saklanıyor.
  - Her veritabanı yuvası C'nin yüklü şemasına yaptığı değişikliklerin günlüğünü tutuyor (`DbSlot::c_schema_log`): `OP_ParseSchema`'nın seçtiği satırlar (`sqlite3InitCallback`), `OP_Drop*` (`sqlite3UnlinkAndDelete*`), `OP_LoadAnalysis` (okuduğu stat1 satırlarıyla `sqlite3AnalysisLoad`) ve `OP_Destroy`'un kök taşıması (`sqlite3RootPageMoved`). Sonraki hazırlama yalnız bunları uyguluyor.
  - Yeniden yükleme C'nin yaptığı yerde: `sqlite3SchemaClear` (yeni nesil) ya da şema yüklü değilken. Katalog günlük dışında değişmişse (parmak izi) güvenlik için yeniden yükleme.
  - Sonuçlar: table.test 116 → 44 sn; "silinmiş sqlite_stat1 satırları" reddi ve `table_list`'in gizli görünüm reddi kalktı, C-33 kapandı.
  - Kalan temizlik: yalnız taze yüklemede anlamı kalan taklitler (`c_stat_*`, `tbl_hash_log` tekrarı, `created_since_load`, `maybe_reanalyze_tables`, `rowest_clamped*`) sonraki adımda silinecek.
- [ ] **P-02 rtree4.test C'de 75 sn, Rust'ta ~1000 sn.** (`aggorderby` ve `sqllimits1`'in yavaşlığı koşucunun karesel `lappend`'inden geliyordu; 2026-12-03'te düzeldi: 973 → 8 sn, 565 → 98 sn.) rtree4 her sorguyu farklı sabitlerle yazıyor, yani yüz binden fazla ayrı deyim hazırlanıyor. Maliyet büyük olasılıkla hazırlamadan geliyor (P-01; ayrıca motor ve C derlemesi iki kez yapılıyor). Faz 7'de ölçülecek.

## T — Trunk farkları (Faz 2'de port edilecek)

Kaynak 3.54.1'den trunk'a geçince Rust testlerinde ortaya çıkan farklar (F0.6, 2026-12-02). Rust bu noktada 3.54.1 C ile aynıdır. Dosya karşılaştırma testleri artık C kabuğunu her koşuda çalıştırıyor (`crates/sqliters-core/src/c_reference_tests.rs`). Bu testlerin 88'inin 88'i, eski 3.54.1 kabuğuna karşı yalnız başlıktaki sürüm baytlarında ayrıştı.

- [ ] **T-01 Bayt düzeyi dosya farkları: 31 test.** Rust (3.54.1 davranışı) ile trunk C'nin yazdığı dosya aynı boyutta, ama farklı.
  - Etkilenen testler:
    - indeks ve WITHOUT ROWID sayfaları: `c_align_h2` ×4, `h3` ×10, `h6` ×2, `h6b` ×3, `5g` `file_g_v1_c23`;
    - R-Tree: `h4` ×2;
    - FTS5: `h5` ×6, `h6b` ×1, `h7b` ×1.
  - Aday trunk değişiklikleri:
    - 6 bayta sığan REAL değerlerin indeks ve WITHOUT ROWID kayıtlarında tamsayı saklanması (2026-11-24);
    - `balance_nonroot` (77e097e);
    - FTS5 bozuk kayıt ve flush düzeltmeleri;
    - R-Tree'nin double→float yeniden denetimi.
  - `alter_rename_table_and_column_1024`'te sayfa 1'deki şema metni farklı; `alter.c` değişiklikleri.
- [ ] **T-02** `altertrig-5.x`: geçici tetikleyicili tabloda RENAME ("error in trigger ttr after rename", "no such table: temp.tt").
- [ ] **T-03** `window1-59.x`: hiçbir çerçeveye girmeyen satırların toplamlara verilmemesi; kayan `sum()` taşma direnci (window.c).
- [ ] **T-04** `index6-10/11`: EQP'de C "USING COVERING INDEX", Rust "USING INDEX" diyor (where.c, kısmi indeks kapsaması).
- [ ] **T-05** `tempdb2-3`: koşucuda `vfs_open_tempfile` ve `sqlite3_vfs_list` yok (trunk test1.c).
- [x] **T-07** `PRAGMA integrity_check` programı trunk pragma.c'den geride: 1 tablo + 1 ifade indeksi için C 158, port 149 işlem üretiyor. Fark, satır sayısı yazmacının (`Integer 0 8`, `AddImm 8 1`) kalkması ve `Column … 128` tür denetimleri. Sonuçlar bugünkü testlerde aynı; EXPLAIN listesi farklı. Kapandı: pragma.c bütünlük denetimi trunk farkı port edildi; EXPLAIN C ile aynı.
- [ ] **T-06** `ALTER TABLE ADD COLUMN … CHECK(...)` trunk'ta var olan satırları tarayıp CHECK'i doğruluyor (2026-11-13). Rust'ta da port edilecek.
  - `tests/phase2_ast_runtime_subtype.rs` `integrity_check_distinguishes_blob_defaults_from_stored_values` bu yolla tohum dosya kuruyordu. Trunk C artık "CHECK constraint failed" veriyor; testin tohumu başka bir yolla kurulmalı.

## Y — Varsayılan yol C yolu olunca `cargo test`'te açığa çıkanlar (F1.1, 2026-12-02)

Bu testler motor varsayılanken geçiyordu ve şimdi C yolunda başarısız. Tcl tam koşusunda (`f11`) bu dosyalar zaten C yolunda başarısızdı; yani F1.1 yeni hata getirmedi, motorun örttüğünü gösterdi.

- [ ] **Y-01 Uygulama collation'ları (30 test).**
  - Testler: `tests/phase*` içindeki `group64_*` (29) ve `test_group21_fallible_and_panicking_collation_error_propagation_and_rollback`.
  - Belirtiler:
    - hatalı ya da paniğe giren collation geri çağrısının hatası sorguya yansımıyor (`unwrap_err` → `Ok`);
    - tutulan geri çağrı sırası farklı;
    - `group64_registered_binary_rowid_update_seeks_old_key_once`'ta SQLITE_CORRUPT var.
  - Okuyan pragmalar (integrity_check …) yerleşik bir collation (BINARY/NOCASE/RTRIM) uygulamaca değiştirilmişse geçici olarak motorda koşuyor ("fallback: application-defined built-in collation"). Makine bu üçünü kendisi bağlıyor; C ise değiştirilmiş olanı kullanır.
  - "UTF-16 database with an application collation" düşüşü kalktı (fb0a5775): `xDel` artık C'nin createCollation'ındaki gibi eski fonksiyon değiştirilince ya da silinince çalışıyor (`CollationDestroy`), önbellekteki program onu yaşatmıyor.
  - Uygulamanın BINARY/NOCASE/RTRIM değiştirmesi artık C'deki gibi CollSeq'in karşılaştırması (b83b098). Kalan: geri çağrısı hata dönen collation (`register_fallible_collation`) bekleyen testler. C'de `xCmp` hata dönemez; bu, karşılığı olmayan bir uzantı (karar F1.14'te: API'nin C portuyla değişmesi). Motor silinince 9'u daha bu gruba girdi: `group64_registered_binary_create_index_*` (2), `_integrity_stops_on_first_callback_error`, `_named_reindex_uses_c_memory_sort`, `_reindex_rolls_back_prior_nocase_index`, `_reindex_two_indexes_rolls_back_first_rebuild`, `group64_registered_builtin_collations_with_boolean_projections`, `_name_collations_on_scalar_reads`, `_memory_sort_tracks_current_temp_store` (yürütücü silinince; C'nin programı koşuyor, testler hata dönen geri çağrı kısmında takılıyor).
  - F1.8 ve C-23 ile kapanır.
- [ ] **Y-02 `integrity_check` prepare yaşam döngüsü (4 test).** `sqliters-core` `tests::main_check_pragma_*` ×3 ve `main_integrity_check_has_c_one_shot_prepare_lifecycle`. F1.5 ile kapanır.
- [ ] **Y-03 Tcl sarmalayıcıları.** `window1` (T-03), `with2`, `json502`, `altertrig` (T-02), `tempdb2` (T-05), `fts5limits`, `fts5secure`, `collate7` (`test_collation_v2_comparator_and_destructor_order`).
- [ ] **Y-04** `step4b_before_after_firing_order_old_new_rowid_affinities_generated_and_counters` (tetikleyici sayaçları).
- [ ] **Y-05** `test_without_rowid_virtual_table_single_and_composite_pk` (sanal tablo hatası beklenirken `Ok`).
- [x] **Y-06 3.54.1 beklentisi taşıyan `cargo test` testleri.** Kapandı: her senaryo trunk C kütüphanesiyle (UTF-8, UTF-16le, UTF-16be) koşulup beklentiler C'den alındı. 15 FK testi (e4c5d82), bea52d9 adım sayıları (a4208ba), "Inf" (c7f7267), REAL -0.0 (4781475). Tarih testleri `assert_rows_match_c` ile C'ye bağlandı (b6972d1). d12'den sonra iki test daha: `abort_without_statement_journal…` (trunk 52acf77) ve `m3_xfer_insert_select_on_the_machine` (trunk fkey.c), 8902440. (Bu commit'lerin iletileri maddeye yanlışlıkla "Y-02" diyor.)
- [x] **Y-08 Motorun derleyicisi silinince açığa çıkanlar (13 test, del1).** Motorun derleyicisi (`compile_parsed_stmt`), eski VM ve `fast_read` silinince (81e2e4f) C'nin programını yönlendirme kurallarının reddettiği yazmalar "not ported: <tür>" hatasıyla durdu. Tcl paketinde hiçbiri yoktu; yalnız `cargo test`. Kapananlar:
  - Uygulamanın değiştirdiği yerleşik collation, C'deki gibi CollSeq'in karşılaştırması (b83b098; 5 test). Hata dönen collation bekleyen 6 test Y-01'e kaldı.
  - Test fonksiyonları test düzeneğindeki gibi bağlantıya kaydediliyor (39ec676).
  - Motorun mutasyon izi API'siyle silindi (C'de yok; testi de).
- [x] **Y-09 Okuma tek C hazırlamasına inince açığa çıkan sıralayıcı farkları (15 test, rd1).** Özel okuma programları (`custom_sort_read_program`, `file_sort_read_program`, `custom_limit_sort_read_program` …) makinenin sıralayıcısına program bayraklarıyla (`fallible_file_sort_open`, `worker_file_sort`, `fallible_limit_sort_open`, `binary_sort_column`) davranış veriyordu. C'de bunlar vdbesort.c'nin ve geçici b-ağacının çalışma anı kararlarıdır. Kapandı (bu commit):
  - `OP_OpenEphemeral` C'deki gibi: `temp_store` bellek değilse VFS üzerinden geçici dosya (önbellek taşınca). `group64_file_limit_spills_only_to_a_transient_index` geçti.
  - İş parçacıklı sıralayıcı C'nin kuralıyla (`SQLITE_LIMIT_WORKER_THREADS`, en çok 15, bellekte geçici depoda 0); uygulama collation'ları işçi iş parçacığında da çağrılıyor.
  - Bayraklar, onları kuran üreticiler ve adım yolundaki varyant mekanizması silindi; bayrakları inceleyen 5 test silindi.
  - Kalan 13 test (rd1'deki 10 + rd2'de 4, biri ayrıca geri çağrının yalnız çağıran iş parçacığında çalışmasını bekliyor) hata dönen collation uzantısına dayanıyor: Y-01.
- [x] **Y-10 walfault-9: `ROLLBACK TO` sırasında NOMEM (bellek hattı bulgusu, 2026-12-05).** Hata enjeksiyonu açılınca görüldü: NOMEM'den sonra işlem açık kalıyor, sonraki COMMIT kısmen geri alınmış sayfaları yazıyor ve veritabanı "malformed" oluyor. C'de NOMEM, `sqlite3RollbackAll` ile bütün işlemi geri alır (vdbe.c / vdbeaux.c `sqlite3VdbeHalt`, "if( p->rc==SQLITE_NOMEM ... ) sqlite3RollbackAll"). Port'ta savepoint/işlem denetimi yolu (`vdbe_host` run_control ve motordan kalan yardımcılar) bu kuralı uygulamıyor. Motor hattında (f25-kabuk) ele alınacak. Aynı kural tkt-9d68c883'te de görünüyor (bellek hattı 3. tur): auto_vacuum=2, NOMEM'li DROP TABLE, ardından ROLLBACK → `integrity_check` "max rootpage (6) disagrees with header (7)"; yineleme betiği `docs/devir/bellek-butce.md`'de. **Kapandı (26938e3):** sqlite3VdbeHalt'ın "özel hata" yolu (vdbeaux.c:3409-3436) portlandı; tkt-9d68c883 101/101, walfault-9 143/143.
- [ ] **Y-11 `sqliters-ext` → `sqliters-vfs` bağımlılığı (d19).** csv uzantısı göreli dosya yolunu çözmek için `sqliters_vfs::rebase_relative`'i doğrudan kullanıyor (e027a73'ten önce fe469cf). Mimari kural: uzantılar yalnız `sqliters-types`'taki host arayüzünü görür, C'deki uzantıların yalnız sqlite3 API'sini görmesi gibi. İki gate testi düşüyor: `phase7_gate_1_capability_crate_dag_and_manifest_audit`, `test_acyclic_workspace_crate_dependency_graph`. Yapılacak: yol çözmeyi `VTabHostContext`'e bir yöntem olarak eklemek (çekirdek `rebase_relative` ile uygular), uzantıdaki bağımlılığı kaldırmak. Testfixture hattının sıradaki ilk işi.
- [ ] **Y-12 G/Ç hata iletileri "(os error N)" taşıyor (bellek hattı bulgusu, 2026-12-05).** C'de SQLITE_IOERR ailesinin iletisi `sqlite3ErrStr` ("disk I/O error" …); port işletim sisteminin iletisini ekliyor. Disk dolu (ENOSPC) iletisi 4bf6a6c ile C'ye eşitlendi; diğer G/Ç hataları için aynı iş. Testfixture hattına verildi.
- [ ] **Y-13 Aynı bağlantıda iç içe deyim (yeniden giriş).** **Karar (kullanıcı, 2026-12-07): A+B**, `docs/tasarim/y13-yeniden-giris.md` §4 adım planıyla. C bir VFS geri çağrısından, bir Tcl `eval`'den ya da fonksiyondan aynı bağlantıda deyim çalıştırmaya izin verir. Port'ta bunlar "reentrant call" hatası veriyor: walvfs-3.2 (VFS geri çağrısı), tryeval/schemareset, misc8, returningfault-2. F1.10 ve C-01 ile ilgili. walvfs'in d20'deki script hatası da buradan: walvfs-3.2 VFS `xWrite` geri çağrısında `catchsql` koşuyor, "reentrant call" yüzünden kurulan `sqlite3_memdebug_fail` tüketilmiyor ve 4.0'daki `sqlite3 db` düşüyor. **Durum (motor hattı 5. tur):**
  - Kök neden: `ConnectionShared::enter` aynı iş parçacığından ikinci girişi reddediyor; çağıran çerçeveler `&mut ConnectionInner` tutuyor.
  - Modül ana bilgisayarı bağlamı parametre olarak geçirdiği için orada iç içe deyim çalışıyor. VFS geri çağrıları, Tcl `eval` ve fonksiyonlar için pager→btree→vdbe zincirinin bağlamı taşıması gerekir.
  - Büyük yapısal iş. Önce bir tasarım notu yazılacak, sonra uygulanacak.
  - Bu kökün bir yan etkisi: kendi geri çağrısı içindeki sanal tablonun `xSavepoint`/`xRelease`/`xRollbackTo` çağrısı atlanıyor (444d9dd). C bunu yeniden girişle çağırır; FTS3 `bIgnoreSavepoint` ile yok sayar. Başka modüllerde fark doğurabilir.
  - **Durum (birleştirme `61d370e`, 2026-12-07):** S1 (R19, Y-35), S2 (R21: tek iç içe SQL mekanizması, VM başına deyim günlüğü yuvası, tkt3718), S3'ün fonksiyon yolu, `db->pParse` (yedi işlem kodu), `p->expired` (schemareset), kancalar (commit/rollback/update/preupdate/progress/trace/profile), blob, `db function/collate` geri çağrıdan (R23). Matris 128 → 45 fark. R25 (`y13`, f06b2b01, henüz birleşmedi): S3b, hazırlama bağlantıyı ödünç veriyor (yetkilendirici, xBestIndex, xConnect, xFindFunction); bestindex6/B/E/H ve returningfault C ile eşit; matris 33 (xCmp 12, busy 12 = U4, progress 5 = Y-42, U1 2). Kalan: xCmp (işlem kodu, sıralayıcı, btree araması; U6), S4 (VFS geri çağrıları, walvfs), gerçek WAL kancası (`doWalCallbacks`), S5, S6.
  - **Durum (birleştirme `59eb65b`, 2026-12-07):** R25 S3b (prepare bağlantıyı ödünç verir), R27 (gerçek `sqlite3_wal_hook`/`doWalCallbacks`, vdbeapi.c:816/955), R29 (uygulama harmanlaması bağlantıyla: işlem kodları, ana iş parçacığı sıralayıcısı, indeks araması `IndexSeekReplay`; U6, U7; varsayılan autocheckpoint `doWalCallbacks`'ta). Matris 31 → 19 (collate 12 → 0; kalan busy 12 = U4, progress 5, U1 2). Açık: btree içindeki öbür karşılaştırma yerleri (`bc_insert` içi moveto, `restore_cursor_position`, `vdbe_is_matching_index_key`, `find_index_key`), yeniden oynatmanın `restarts > 8 → CORRUPT`'u, yeniden oynatmanın maliyeti (her karşılaştırmada arama baştan; C ile ölçülecek, gerekirse gerçek devam ettirilebilir arama), S4 (VFS geri çağrıları), Y-44. R31'de.
  - **Durum (birleştirme `a9bdf73`, 2026-12-07, R31):** uygulama harmanlamasının çalıştığı yerlerin kapalı envanteri çıkarıldı (`docs/tasarim/y13-yeniden-giris.md`); bütün b-tree karşılaştırma yerleri bağlantıyı ödünç vererek çalışıyor (restore, IdxInsert, `vdbeIsMatchingIndexKey`, `find_index_key`, `handle_moved_cursor`). Yeniden oynatma kaldırıldı: indeks araması devam ettirilebilir durum makinesi, `SQLITE_CORRUPT` yolu yok. xCmp sırası ve sayısı hata ayıklamasız C derlemesiyle aynı (C'nin testfixture'ı DEBUG: `vdbeRecordCompareDebug` her sıfır olmayan karşılaştırmada xCmp'yi ikinci kez çağırır). Yeni tanımlı hata U6b: arama sürerken iç içe ROLLBACK / ROLLBACK TO. `vdbeIsMatchingIndexKey` KeyInfo kodlaması (vdbeaux.c:5546): ifade indeksinde `integrity_check` paniği düzeldi. Matris 14 fark: busy 12 (U4), preupdate 2 (U1); ikisi de tanımlı hata. Kalan: S4 (VFS geri çağrıları; ~300 VFS çağrı noktasına bağlam parametresi, `docs/tasarim/y13-yeniden-giris.md` §4), Y-44.
  - **Durum (birleştirme `fa2f01a`, 2026-12-07, R32):** S4 kapalı envanterle yapıldı: aynı bağlantıda VFS geri çağrısından SQL çalıştıran testler yalnız walvfs-3.2 ve 3.2.2 (4.0 zincirleme). Bağlantı, C'nin yolunda (`sqlite3_checkpoint` → `walCheckpoint`, wal.c:2287) checkpoint'in veritabanı dosyası G/Ç'sinde (xWrite, xTruncate, xSync, SIZE_HINT) geri çağrıya ödünç veriliyor (`VfsFile::*_lent`). walvfs 34/34 (d27: 10/13). `sqlite3_memdebug_fail` mevcut bütçe enjeksiyonuna oturdu; `db->mallocFailed` ve kesme anlamı eklendi (malloc.c:834/861, wal.c:2397). Kalan:
    - **S4b:** öbür VFS olaylarında (okuma, kilit, shm, günlük ve WAL dosyası G/Ç'si) ve `Connection::wal_checkpoint_v2` API yolunda iç içe SQL hâlâ "reentrant" MISUSE. C'de çalışır (kendi pager'ına dokunmadıkça); test yok, ama C'nin sonucu tanımlı olduğu için kullanıcı ölçütüne göre sapma değil, açık iş.
    - Ödünç süresince bağlantının meşgul işleyicisi boş (C'de `db->busyHandler` geçerli).
    - Port'ta VM'in gördüğü her NoMem `mallocFailed` kuruyor; C'de pager NOMEM'i kurmaz (Y-49).
    - Session tablo süzgecinden SQL çalıştıran oturum çağrısı: C `SQLITE_BUSY`, port `SQLITE_MISUSE` (R34 bulgusu).
- [ ] **Y-14 VACUUM'un son adımı C'nin yolundan gitmiyor (motor hattı 3. tur, 4d6a129).** `sqlite3RunVacuum` portlandı, ama ana veritabanına kopya hâlâ `Pager::copy_pages_from` + `commit_for_vacuum` ile yapılıyor; C'de `sqlite3BtreeCopyFile` (backup.c) ile. Sonuç: ana günlüğe C'nin 161 sayfası yerine ~279 sayfa yazılıyor, vacuum3-ioerr'deki G/Ç işlem sayısı C'den fazla (~280'e karşı 248). Ayrıca C ana veritabanında `sqlite3BtreeBeginTrans(pMain, 2)` (dışlayıcı) açar, port `begin_write` kullanıyor. İkisi de C karar eşliği açığı; backup.c'nin portuyla kapatılır. **Kısmen kapandı (0d3b054):** son kopya artık `Btree::copy_file` (sqlite3BtreeCopyFile) + `backup_one_page`, ana veritabanında dışlayıcı BEGIN; `Pager::copy_pages_from` silindi. **Kalan:** kaynak sayfa okuma sayısı C'den fazla (VACUUM senaryosunda 1270'e karşı 969; vacuum3'te G/Ç işlem sayısı 4095'e karşı 3781). Bu yüzden vacuum3'ün G/Ç hatası döngüsü C'den 23 alt test kısa (2869'a karşı 2892; d20'de 58 fazlaydı). **Güncelleme (motor hattı 5. tur):**
  - strace ile 1024/4096 sayfa boyutu, auto_vacuum ve page_size değişimi senaryolarında okuma sayıları C ile aynı çıktı (833=833, 199=199). 1270/969 farkı vacuum3'ün kendi PRAGMA dizisiyle yeniden ölçülecek.
  - Bulunan fark yazmada: sayfa boyutu küçülürken (4096→1024) C, yeni sonun ötesindeki eski sayfaları da ana dosyaya yazıyor (1359'a karşı 1315 yazma; backup.c).
- [x] **Y-15 Başka bağlantının şema değişikliğinden sonra eski şemayla koşan deyim (FTS3 hattı bulgusu, 2026-12-05).** `db2` aynı dosyada `CREATE TABLE` yapınca `db`'nin `PRAGMA integrity_check`'i eski şemayla koşuyor: "Page 6: never used" (C: ok; dosyalar aynı). C'de pragma `sqlite3CodeVerifySchema` ile `OP_Transaction`'a şema çerezini koyar; uyuşmazlıkta SQLITE_SCHEMA → yeniden hazırlama. Yineleme betiği düz tablolarla. `btree-esit` hattında. **Kapandı (4e05d00):** çerez uyuşmazlığında C'nin `sqlite3ResetOneSchema`'sı (vdbe.c OP_Transaction) port'ta yalnız günlük sayacını artırıyordu; `c_tbl_hash`, `c_incremental`, istatistik defteri ve `c_loaded` eski kalıyordu. `c_vtab_schema_clear` artık `c_clear_schema()` çağırıyor; fts3integrity 3/3.
- [x] **Y-16 Çok sayıda FTS3 INSERT'inden sonra dosya baytları C'den ayrışıyor (FTS3 hattı bulgusu).** ~529 INSERT'e kadar gölge tablolar bayt bayt aynı; sonra sayfa yerleşimi ve serbest liste farklı (sqlite_schema kök sayfa işaretçileri Rust'ta 63,65,…, C'de 63,66,…). b-tree/pager'ın sayfa ayırma kararı; FTS3'e özgü değil. `btree-esit` hattında. **Geçersiz:** karşılaştırma betiği iki tarafı farklı pending byte ile koşturuyordu (Rust tclsuite tester.tcl:102'de 0x10000, C testfixture 0x40000000). Düzeltilmiş betikle 1241 INSERT bayt bayt aynı. Araştırmada bulunan gerçek fark: `secure_delete` açıkken `rebuildPage`'in boşluğu sıfırlaması (btree.c:7753, 3.55.0'da eklendi) eksikti, 779c413 ile kapandı. Rastgele fark testi (~850 tohum) bayt bayt aynı.
- [x] **Y-17 FTS5, R-Tree ve öbür uzantılar Cargo feature'ına bağlı değil (FTS3 hattı bulgusu).** `docs/OZELLIKLER.md`'ye göre `default` profili bayraksız C'dir (FTS5/RTREE yok). Port'ta bu modüller ve fonksiyonları her derlemede kayıtlı; `PRAGMA compile_options`, `pragma_module_list` ve `pragma_function_list` bayraksız C'den farklı. FTS3'ün bağlanma biçimi örnek alınır (58687d3). Kapandı: d309ddb (uzanti): FTS5/R-Tree/DBSTAT/matematik fonksiyonları feature arkasında; `compile_options`, `pragma_module_list`, `pragma_function_list` iki profilde C ikilileriyle aynı.
- [x] **Y-18 `sqlite3_prepare_v3` bayrakları iletilmiyor.** `Parse.prep_flags` hiçbir yerde atanmıyor: SQLITE_PREPARE_PERSISTENT, NO_VTAB, FROM_DDL, DONT_LOG'un etkisi yok. Etkilenenler:
  - modül deyimleri, C'de `sqlite3_prepare_v3(…, SQLITE_PREPARE_PERSISTENT|SQLITE_PREPARE_NO_VTAB …)`;
  - fts3comp1 3.4/4.2/4.3;
  - fts4content 13.x.
  - Kapandı (f25-kabuk, A8): c9cdec3 (`Db.prep_flags` → `Parse` → `Vdbe`; `Connection::prepare_v3`; DONT_LOG; Tcl `sqlite3_prepare_v3`), 6758ce9 ve 7a73519 (FTS3 modül deyimleri `sqlite3Fts3PrepareStmt` bayraklarıyla). 14 prepare_v3 durumu C testfixture ile aynı; fts3comp1 34/34. Kalan: FTS5 ve R-Tree çağrı noktalarının bayrakları (fts5_storage.c:202-205, fts5_config.c:1086, rtree.c:3516) ve `validate_ordinary_sql` taklidinin NO_VTAB ile değişmesi.
- [x] **Y-19 Modül deyimlerinde geçersiz UTF-8 metin blob'a çevriliyor (6cbfd91).** C'de metin, baytları geçersiz olsa da TEXT kalır (MEM_Str). Port aynı baytları BLOB olarak bağlıyor; `typeof()` ve kayıttaki seri tür, dolayısıyla dosya baytları farklı olur. Port'un ham metin yolu (`RuntimeValue` ham UTF-8 baytları, `column_raw_text`) kullanılmalı. Kök neden (U1): `Value::Text` `String` olduğu için geçersiz UTF-8 xUpdate girişinde bile kayboluyor (C `text|FF616263`, port `text|EFBFBD616263`). Karar: `docs/DURUM.md` → Verilen kararlar. Kapandı: 4c81d22 (uzanti, U2): sanal tablo modüllerine TEXT ham baytlarla gidiyor (`Value::RawText`); 6cbfd91'deki BLOB geçici çözümü kalktı. fts3/fts4/fts5/rtree'de typeof/hex, gölge tablo ve dosya baytları C testfixture ile aynı. Ek: 01d16ec, skaler fonksiyonlar TEXT'i baytlarıyla alıyor; LIKE/GLOB/instr/printf geçersiz UTF-8'i `sqlite3Utf8Read` gibi çözüyor (like3 215/215).
- [x] **Y-20 fts5corrupt7 / fts5corruptC'de panik.** `fts5_index.rs:932`'de taşma; d22 ikilisinde de var. Panik süreç çökmesidir. C bozuk kayıtta SQLITE_CORRUPT verir. Kapandı: 18df900 (uzanti): fts5_index.c'nin güncel bozulma denetimleri port edildi; fts5secure 3567/3567, fts5corrupt7/9/B, fts5secure8, fts3corrupt7 C ile eşit.
- [ ] **Y-21 Tcl düzeneği sayıya benzeyen dizeleri tamsayı olarak bağlıyor.** tclsqlite.c değişkeni Tcl nesnesinin türüne göre bağlar: saf dize → metin, int nesnesi → tamsayı. Port `"1"` gibi dizeyi tamsayı bağlıyor (fts3prefix-3.2/3.4). Başka dosyaları da etkileyebilir. **Durum (2026-12-07):** düzenek Tcl nesnelerinin iç türlerini Tcl'deki gibi izliyor (fd69d2e, R14); `pure_str` kalktı. R16'nın kısmi koşusunda (631 dosya) gerileme yok; bütün dosyalarla doğrulama koord-m8'de.
- [x] **Y-22 `PRAGMA compile_options`'ta `MAX_MMAP_SIZE` C'den farklı.** Port `0x7fff0000`, C `0x1000000000` (sqliteLimit.h / sqliteInt.h `SQLITE_MAX_MMAP_SIZE`, 64 bit Linux). Değer mmap üst sınırını da belirler (`PRAGMA mmap_size` kırpması). Kapandı: 020445b, b4f2afa (uzanti, U2): `SQLITE_MAX_MMAP_SIZE` 0x1000000000 (sqliteInt.h:1135); `compile_options` iki profilde C ile aynı.
- [ ] **Y-23 GEOPOLY yok.** C testfixture `SQLITE_ENABLE_GEOPOLY` ile derli (geopoly*.test); port'ta modül yok. R-Tree'nin parçası olarak port edilir, `geopoly` feature'ı.
- [x] **Y-24 FTS5 `fts5MergePrefixLists` `nTail<0` denetimi (fts5_index.c:6554) port edilemedi.** Geçerli veride tetikleniyor: Rust'ta `i_off` C'den farklı bir değere varıyor (kök neden bulunmalı). fts5corrupt3-35.1/59.1/70.x/74.1/75.1. Kapandı: d254f47 (uzanti, U2): `nTail<0` denetimi port edildi. fts5corrupt3-35.1/59.1/70.x/74.1/75.1 artık C referansıyla aynı çıktıyı veriyor; C de bu 6 alt testte aynı metinlerle düşüyor (taban-c, koordinatör doğruladı).
- [x] **Y-25 FTS5'te hata sonrası devam.** fts5corruptC-8.1: C bozulmadan sonra çalışmayı sürdürüp hata metnini sonradan ezer ("corruption in table"), port ilk hatada döner ("corruption on page …"). C'nin `p->rc` deseni (hata yapıda tutulur, çağrılar `if( p->rc==SQLITE_OK )` ile atlanır) port edilmeli. Kapandı: d254f47 (uzanti, U2): `fts5MultiIterNext` xNext hatasından sonra C gibi devam ediyor (fts5_index.c:3438-3476); fts5corruptC 26/26.
- [ ] **Y-26 fts5corrupt3'te yalnız port'ta düşen 6 alt test (U2 bulgusu).**
  - [x] 77.1, 82.2, 82.3: btree'nin tembel `nFree<0` denetimi. C `sqlite3BtreeInsert`'te SQLITE_CORRUPT_PAGE verir, port vermiyordu. e2b1a3e (btree-esit, P3) ile C ile aynı; 220 bozuk başlıklı indeks denemesinde C ile fark 0 (önce 29).
  - 82.3: rtree "Too few columns" yerine C "malformed" verir.
  - 44.3: `ORDER BY rank` eşit sıra, sıralayıcı kararlılığı.
  - 32.1, 83.1: hata metni farkı.
  - Ayrıca açık: fts5corrupt5-11.3/14.1, rtree1-28.*, rtreefuzz001-500.
- [x] **Y-27 Yetkilendirici ve prepare anında şema yoklaması (A9 bulgusu).**
  - auth2-2.4: `ensure_schemas_loaded_for_prepare` (core lib.rs ~2410) şema çerezini C'nin yerine kendisi yokluyor.
  - auth2-3.2: C, Tcl önbelleğindeki INSERT..SELECT'i yeniden hazırlıyor, port hazırlamıyor; neden bilinmiyor.
  - En küçük örnekler `docs/devir/f25-kabuk.md` → Oturum 8.
  - Kapandı (f25-kabuk, A10): 3241b0b (auth2-2.4: yeniden hazırlamada yetkilendirici yeniden soruluyor) ve d81123a (auth2-3.2: kök neden düzenekte; tester.tcl:135'in her bağlantıda koştuğu `cache size 3` eksikti; C'de `dbReleaseStmt` (tclsqlite.c:1573) önbellekteki deyimi atıyor). auth2 14/14. Not: `AuthMemo`'nun kendisi taklit (C yetkilendiriciyi her kod üretiminde sorar); kaldırılması A11'e verildi.
- [ ] **Y-28 P3 birleştirmesinden gelen gerilemeler (koord-m3, 2026-12-05; ilk iş).** Kaynak: `ef23562` birleşik ağaçta `cargo test`, d24'e göre 5 yeni başarısızlık.
  - **Durum (koord-m5, 3f05f71):** 5 cargo testi kapandı (R1, `btree-esit`). Açık kalan: incrblob4-5.x (`uzanti` kuyruğunda) ve bind2-1.2 (Y-13).
    - Blob testi: koordinatörün ilk teşhisi yanlıştı. Testteki `blob_20` yazılabilir açılıyor (`read_write = true`); C'de yazılabilir blob açıkken ALTER `SQLITE_LOCKED` verir. Port doğruydu, test C'ye göre düzeltildi (668dd67).
    - group65 minmax: üç C farkı. EP_SubtArg aggregate tekilleştirmesi (391a143, C b2762e6/2b2b496/37a6d8d), V1 hazırlamada `smimask` 0 (fbc5dc1), `OP_TypeCheck` (7faf365, C efc2ea3).
    - `recursive_cte_listing`: beklenti C'nin listesine güncellendi (e38a3c2).
  - **`blob_expiry_on_row_mutation_reopen_and_schema_invalidation`: gerçek gerileme.** Salt okunur blob açıkken `ALTER TABLE c ADD COLUMN` port'ta "database table is locked" veriyor.
    - C testfixture'da (koordinatör denedi) `-readonly` blobla ALTER çalışıyor; yalnız yazılabilir blobla kilitli.
    - Kaynak büyük olasılıkla ad38c5c (b0d4fd0: açık incrblob tutamacı OP_NoWriter için çalışan deyim sayılıyor). Port bunu yazılabilir olup olmadığına bakmadan uyguluyor.
  - **group65_stock_minmax_{reprepares_on_small_integer_class_changes, uses_bound_type_for_text_prefix_reprepare}, group65_stock_scalar_minmax_reprepares_for_small_integer_prefix_class_changes:**
    - Biri yeniden hazırlama sayısında (4 ≠ 5), biri "database schema has changed" hatasıyla düşüyor; bu bir V2 deyiminde otomatik yeniden hazırlama olmaması demek.
    - Kaynak büyük olasılıkla 33e0d6e (78793be, `expmask`/`smimask`). C trunk ile karşılaştırılmalı.
  - **`plan_tests::recursive_cte_listing`: testin beklentisi eski.** C referansı (5af112c) 9. adımda `Stale` veriyor, port da öyle (802f993). Test C trunk'ın listesine güncellenir.
  - **Tcl:**
    - incrblob4-5.2.2/5.3.2/5.4.4: preupdate hook'la koşmaya başlayan alt testler. Tcl incrblob kanalında yazma tamponu yok (tclsqlite.c `incrblobOutput`); düzenek işi.
    - bind2-1.2: Y-13.
- [ ] **Y-07 `tests/sqlite_test/*.rs` gömülü test kopyaları 3.54.1'den.** `sqlite_test_suite` 562 `.test` dosyasının uyarlanmış eski metnini gömüyor (`run_test_script(name, r#"..."#)`). Trunk'ta değişen testler (ör. date2-330 artık `COVERING INDEX t3b1`, with1 "too many FROM clause terms") bu kopyalarda eski beklentiyle kalıyor: tclsuite C ile eşitken cargo test başarısız oluyor (d13: date2, index6, with1). Yapılacak: kopyaları trunk `sqlite/test`'ten yeniden üretmek ya da bu düzeneği `tools/c-ref` koşucusuna bırakmak (F2.9).
- [ ] **Y-29 Yeni referans turlarında bulunan küçük çekirdek açıkları (R3, R5; 2026-12-05).**
  - JSON/printf `SQLITE_LIMIT_LENGTH` sınırı (C 1a9b057 sonrası): **Karar (kullanıcı, 2026-12-07):** ayırıcı payı bandındaki fark `limit-uzunluk-ayirici` sapmasıdır. Ayırıcıdan bağımsız kısımlar port edilir: tek eklemede `N+1>mxAlloc`, sınırda `json_group_object` NULL. tam sınırda `json_group_object` C'de NULL, port "too big"; `printf` sonucu tam `LIMIT_LENGTH` uzunluğundayken C geçiriyor (sqlite3_str büyüme adımına bağlı), port "too big". Yalnız küçük `.limit length`'te görünür.
    - **Durum (R18, `f269b46`):** envanter `docs/tasarim/uzunluk-siniri.md`: 32 karar noktası, D/A sınıfları, bant tanımı.
      - Düzeltildi: printf genişlik ve kesinlik kuralları (printf.c:171, 508-514, 659-669), `quote(blob)` (func.c:1174), `json_group_*` (json.c:586-604, 5144, 5278).
      - Ölçülmedi: `sqlite3UniqueConstraint` (build.c:5636), vdbe.c:6347, uzantılar.
      - nested-parse'ın D kısmı kaldı.
    - **Durum (R20/R22/R24, `271889f`, 2026-12-07):** printf.c'nin `StrAccum`'ı birebir port edildi (`crates/sqliters-vdbe/src/printf.rs`). Ayırıcıya bağlı tek nokta Enlarge'daki `nAlloc` (C'de `sqlite3DbMallocSize`).
      - Kapalı envanter `docs/tasarim/uzunluk-siniri.md` §9.2: ErrorMsg 221, MPrintf+VMPrintf 77, VdbeError 24, ErrorWithMsg 23, NestedParse 35, StrAccum 55, snprintf 100; her satır dönüştürüldü / yapı gereği eşit / uygulanmaz.
      - Biçim taraması (§9.4): `%q`/`%Q`/`%w`… kaybı düzeltildi (ifade indeksi adı, rtree.c:3684, quote/unistr_quote). DETACH iletisi `sqlite3_snprintf(128)` ile kesiliyor.
      - Bant kanıtı (§9.5): C ayırıcı modeli (lookaside 128/1200, mem1.c `ROUND8`) geçici olarak takılınca u3 (83 248 durum) ve limscan ailelerinde fark 0; modelsiz farklar tam olarak modelin kaldırdıkları (2825). Model commit edilmedi.
      - Kalan küçük noktalar (R26'da): OP_VColumn iletisi (vdbe.c:8916), uzantı SQL kurucularında `limit_length` (rtree/geopoly/fts5_storage/dbstat/completion), vdbemem.c:1803/1915, alter.c:625; main.c:4187 (Y-13 alanı).
  - spellfix-7.4.2.3.3 / 7.5.2.3.3: sanal tablonun içinden çalışan `INSERT OR ROLLBACK` dış işlemi geri almalı.
  - tabfunc01-600: `a IN generate_series(...)` (IN'in sağında tablo değerli fonksiyon) port'ta sözdizimi hatası.
  - tabfunc01-1370: `generate_series(0,0,0)` testfixture'da `{}`, port 0 dönüyor; nedeni bulunmadı.
  - misc8: `dbconfig_maindbname_icecube` (Tcl komutu) yok.
  - btree yazma/silme yollarında (`lib.rs`, `cursor.rs`) ikili arama hâlâ C'nin `(lwr+upr)>>1` yoklamasıyla değil; `sqlite3BtreeTableMoveto`'nun `biasRight` ilk yoklaması da yok. Bozuk sayfada C'den farklı hücre yoklanabilir.
  - decimal.test (C 599, port 85): `do_faultsim_test 8400`'ün 316 OOM alt testi; decimal'da bütçeli ayırma noktası yok (kapsam eksiği, bellek-sayi).
- [ ] **Y-30 `ext/misc` portları Cargo feature'ına bağlı değil.** unionvtab, spellfix, amatch, tryeval, remember, next_char ve önceki misc_ext modülleri (`crates/sqliters-core/src/misc_ext/`) her derlemede kütüphanede. C'de bunlar kütüphanenin parçası değil; testfixture ve kabuk kendileri kaydeder. İkili boyutu hedefi (≤ C) ve OZELLIKLER.md ilkesi için her biri bir feature'a alınmalı; testfixture ve CLI profilleri C'deki gibi açar.

- [x] **Y-31 geopoly/carray feature anlamı (koordinatör, 2026-12-06).** R11'in 9650a83 commit'i ENABLE_GEOPOLY/ENABLE_CARRAY bitlerini Cargo feature'ından ayırıp yalnız `set_geopoly_option`/`set_carray_option` çağrısına bağladı. Amaç, workspace'te feature birleşmesinden doğan 5 test başarısızlığını önlemekti. Sonuç C'nin modeline aykırı: feature'ı açan kullanıcı kodu alıyor, modülü göremiyor; C'de `SQLITE_ENABLE_GEOPOLY` modülü doğrudan kullanılabilir yapar. Çözüm: kodu derleyen feature ile C'nin derleme seçeneğine karşılık gelen (kod + varsayılan açık bit) feature ayrılır; tclsuite bitleri fts3/fts5 gibi çalışma anında açar. `ext-*` feature'ları da aynı açıdan denetlenir. R14 2c00dd8'de uyguladı. R16 doğruladı: varsayılan derlemede modül yok; `--features geopoly,carray` ile modüller `set_*` çağrısı olmadan kullanılıyor ve compile_options'ta listeleniyor; Tcl ikilileri yalnız `*-code` feature'larını derliyor. `ext-*` feature'ları yalnız kod. `5854b7d`'de birleşti.

- [x] **Y-32 misc8-2.1 gerilemesi (koord-m7, 2026-12-06).** SELECT içinde `eval()` ile aynı bağlantıda `DELETE FROM t2 …` çalışıyor; C 10 satır, koord-m7 4 satır döndü. **Kapandı (87e33fd, R15):**
  - Neden: baf98d2 (R8). `prepared_read_roots` kalkınca okuma deyimi, programı çalışmadan önce okuyucu olarak kaydolmuyordu. İç DELETE commit edince okuma işlemini indirmek yerine bitiriyordu.
  - C'nin karşılığı: vdbeapi.c `sqlite3Step` `if( p->bIsReader ) db->nVdbeRead++` ve `p->btreeMask`; btree.c `btreeEndTransaction` `db->nVdbeRead>1`.

- [x] **Y-33 ioerr.test'in görünür hale gelen 70 alt test düşüşü (R15, 2026-12-07).** C-14 kapanınca ioerr.test sonuna kadar koşuyor: 10585/10655, C 10884/10884. Düşenler arasında ioerr-3.165-167.4/5, 5.47.3, 5.49.3, 12.10-12.12.4/5, 13.10, 16.22.5 var. Toplam farkın (229) ne kadarının bütçeli ayırma noktası sayısından geldiği de ayrıca belirlenecek.
  - **Kapandı (R17, `afd34c2`):** ioerr 10513/10513, düşen alt test yok.
    - Sayfa referansı ve kilit sızıntıları: btree.c `allocateBtreePage` `end_allocate_page`, `fillInCell`, `balance_deeper`, `balance_quick`.
    - Tcl düzeneğinin G/Ç işlem sayımı C'ye göre düzeltildi.
    - pager `dbFileSize` (pager.c:2212, 4571, 6063, 6758).
    - `disable_simulated_io_errors` noktaları (pager.c:3952, vdbeaux.c:3203).
  - `bellek-sayi` payı sıfır: kalan fark ayırma noktası değil, G/Ç işlem sayısı.

- [ ] **Y-33b G/Ç işlem sayısı farkları (R17, 2026-12-07).** Durum `pass`, ama alt test toplamları C'den farklı:

  | Dosya / seri | C | Rust |
  |---|---|---|
  | ioerr | 10884 | 10513 |
  | ioerr-1 | 91 | 76 |
  | ioerr-10 | 42 | 27 |
  | ioerr-16 | 40 | 50 |
  | ioerr2 | 2619 | 2541 |
  | ioerr3 | 165 | 171 |
  | savepointfault | 855 | 93 |
  | vtab_err | 3227 | 147 |

  - Nedenler: geri alma ve journal başlığı yolunda işlem sırası (ioerr-1'de 23. işlemden itibaren) ve sayfa önbelleği taşma (spill) politikası.
  - ioerr-6 serisi (C 53) Rust'ta görünmüyor.
  - Yöntem ve gdb satırları: `docs/devir/f25-kabuk.md` Oturum 15.

- [ ] **Y-34 İç içe PRAGMA programı temp b-tree'yi bulamıyor (R16, 2026-12-07).** `SELECT * FROM pragma_integrity_check` ve `pragma_quick_check` CLI'da ve Tcl'de "unknown error" veriyor; düz `PRAGMA integrity_check` çalışıyor. İç içe çalışan PRAGMA programı OP_IntegrityCk için temp veritabanını (P5=1) istiyor. `WriteHost::btree(1)` (vdbe_host.rs, `vtab.rs query_pragma`) temp b-tree'yi açık bulmuyor; vdbe.rs:4624 "IntegrityCk without its b-tree" veriyor. avfs-3.1..3.5 buna bağlı.

- [x] **Y-35 Başka iş parçacığından bağlantıya giriş (2026-12-07).** Port, bağlantı başka bir iş parçacığında kullanılırken beklemeden `SQLITE_BUSY` "database connection is busy" döndürüyor (`lib.rs` `enter`); bu metin C'de yok.
  - C (varsayılan serileştirilmiş kip, FULLMUTEX): ikinci iş parçacığı `db->mutex`'te bekler (main.c:3416-3463).
  - Port'ta açma bayrakları (`NOMUTEX`/`FULLMUTEX`) ve `sqlite3_config` kipleri hiç işlenmiyor.
  - Başka iş parçacığında düşen `Statement`/`Blob` kuyruğa atılıyor (`has_pending_drops`); C'de `sqlite3_finalize` bekler.
  - Y-13 S1'de yapılır. `tests/phase1_core_ownership_and_lifecycle.rs` 854-881 C'ye çevrilir.
  - **Kapandı (R19, 5dc0759, birleştirme `61d370e`):** `enter` C'nin `db->mutex`'i gibi bekliyor; aynı iş parçacığından giriş Y-13 kurallarında. `ThreadingMode` ve açma bayrakları kaydediliyor (main.c:470-495, 3416-3423); NOMUTEX/MULTITHREAD/SINGLETHREAD'de eşzamanlı kullanım (C'de tanımsız, U2) sıraya alınıyor. Başka iş parçacığında bırakılan deyim/blob `sqlite3_finalize` gibi bekliyor. Test: `tests/y35_thread_entry.rs`.

- [x] **Y-36 rtreedoc3 hızı (koord-m8, 2026-12-07).** C 2 sn, Rust 1449 sn (koord-m7); koord-m8'de 1500 sn sınırını aşıp zaman aşımına düştü. Gerileme değil, var olan bir karmaşıklık sorunu. Sonuç üretmeyen test açık sayılır.
  - **Durum (d26, 2026-12-07):** tek başına 1488 sn'de geçti (sınır 1500). R26'da.
  - **Kapandı (R26, 73f7ab7, birleştirme `d9460d3`):** neden SQL yolu değil, test düzeneğinin Tcl yorumlayıcısıydı. `llength`/`lindex` her çağrıda bütün listeyi kuruyordu; tek geçişe indi ve `sqliters-tcltest` dev profilinde opt-level 3. Tek başına 213 sn (C 3 sn). Kalan fark değerlerin paylaşılan iç gösterimi olmamasından (F6.2 H-03).

- [ ] **Y-37 Tcl iş parçacığı testleri koşmuyor (R18, 2026-12-07).** thread001-005, thread1-3, walthread ve shared*.test C'de geçiyor, Rust'ta 0 alt test ("empty"). Nedenler: Tcl iş parçacığı eklentisi (`sqlthread`, test_thread.c) ve paylaşımlı önbellek (C-49) yok. İş parçacığı davranışı Tcl düzeyinde sınanmıyor.

- [ ] **Y-38 Harmanlama kaydı reddinde bağlantı hata durumu (R18, 2026-12-07).** Etkin deyim varken `create_collation` reddedilince C hata durumunu yazar: "unable to delete/modify collation sequence due to active statements", BUSY (main.c `createCollation` → `sqlite3Error`). Port'ta bağlantı hata durumu değişmiyor ("another row available"); Tcl düzeneği reddi `let _ =` ile yutuyor (harness.rs ~4213). Envanter: `docs/tasarim/adres-bagimli-testler.md`.
  - **Durum (R20, ad0a8d0):** Tcl düzeneği reddi bağlantının (düzenekteki) hata durumuna yazıyor. Çekirdek tarafı Y-39'a bağlı.
- [ ] **Y-39 Bağlantı hata durumu çekirdekte yok (koordinatör, 2026-12-07).** C'de `db->errCode`, `db->pErr`, `db->errByteOffset` bağlantının durumudur; `sqlite3Error`/`sqlite3ErrorWithMsg`/`sqlite3ApiExit` yazar, `sqlite3_errcode`/`sqlite3_errmsg`/`sqlite3_extended_errcode` okur.
  - Port'ta bu durum Tcl düzeneğinde tutuluyor (`harness.rs` `set_db_error`, `last_errcode`/`last_errmsg`, 19 yer); çekirdek yalnız hata değeri döndürüyor. Uzunluk sınırı kuralı (`c_errmsg`, vdbemem.c:1331-1358) 9 API sınırında ayrı ayrı uygulanıyor.
  - C'nin yazdığı her yer (main.c, vdbeapi.c, vdbeaux.c `sqlite3VdbeTransferError`, prepare.c, legacy.c …) çekirdekte aynı yerde yazmalı; düzenek ve CLI çekirdekten okumalı.
  - `ConnectionInner`'a dokunduğu için Y-13 S3/S4'ten sonra.
- [x] **Y-40 Autocommit'te başarısız deyimde rollback kancası (R21, 2026-12-07).** hook-5.2.1: C `sqlite3RollbackAll` ile rollback kancasını çağırıyor (vdbeaux.c:3508, main.c:1561), port çağırmıyordu. **Kapandı:** R23, 2c770c75 (birleştirme `61d370e`).
- [x] **Y-41 fts5aj hızı (d26, 2026-12-07).** C 53 sn. Rust tek başına koord-m8 ikilisiyle 1046 sn, d26 ikilisiyle 1500 sn'yi aşıyor (zaman aşımı). Hem temel fark hem b7544e6 → 5414f6e0 arasındaki yavaşlama incelenecek. R26'da.
  - **Kapandı (R26):** koord-m8 ile d26 arasında yavaşlama yok, ikisi de tek başına 309 sn; önceki sayılar yükten. Tcl düzeltmesiyle tek başına 233 sn, 52/52 geçiyor. Kalan ~4x fark SQL crate'lerinin dev profilinde opt-level 0 olmasından (bütün çalışma alanında opt-level 1 ile 4 kat hızlanıyor); profil değişikliği Faz 7'de değerlendirilecek.
- [x] **Y-42 OP_Explain'in SQLITE_DEBUG kuralı (R23, 2026-12-07).** vdbeaux.c:513-519: hata ayıklama derlemesinde OP_Explain her zaman, değilse `explain==2 || IS_STMT_SCANSTATUS(db)` iken üretilir. Port (`build.rs` `sqlite3_vdbe_explain`) yalnız `explain==2`'ye bakıyor. C'nin testfixture'ı `--debug` ile derlendiği için progress kancası adım sayıları (Y-13 matrisinde 5 satır) ve EXPLAIN listeleri farklı. `DEBUG` ve `STMT_SCANSTATUS` feature'ları kısmi (`docs/OZELLIKLER.md`). R26'da.
  - **Kapandı (R26, 23618d1, 0d6348e, cfe3889; birleştirme `d9460d3`):** DEBUG'a bağlı kod üretimi kararları C'deki yerlerinde: OP_Explain (vdbeaux.c:513-519, wherecode.c:124/252, select.c:7127/7159), OP_Abortable, OP_ReleaseReg, OP_Noop yorumları, OPFLAG_NOCHNG_MAGIC, DEBUG'da paylaşılabilir btree (btree.c:2683-2691) ve `sqlite3TableLock`/`codeTableLocks`. Seçenek tclsuite/testfixture'da açık, CLI'de kapalı (referans derlemeleri gibi). 78 deyimlik EXPLAIN bataryası işlem kodu ve p1-p5 olarak C ile aynı, progress sayaçları aynı. Kalan: EXPLAIN yorum sütunu (`EXPLAIN_COMMENTS`), `sqlite3_stmt_scanstatus*` (iki referans derlemede de kapalı).
- [ ] **Y-43 Y-13 S3b'nin kapsam bulguları (R25, 2026-12-07).**
  - Çalışma anı yetkilendirmesi (`AuthorizerSlot::check/check_read`, vtab_sql.rs:256) kapsamlı yetkilendiriciye bağlantı vermiyor; C'de karşılığının ne olduğu (modül içi prepare'de xAuth) incelenecek.
  - `BEST_INDEX_MEMO` (thread-local, C'de karşılığı yok): iç içe prepare dış prepare'in notunu sıfırlıyor. C'nin yapısına (xBestIndex çağrı sayısı dahil) çevrilecek ya da kaldırılacak.
  - Aynı sanal tablo iç içe iki xBestIndex'e girince port `Locked` veriyor; C'de VTable paylaşılır. Test yok; C ile denenip port edilecek.
  - **Durum (R27, 722a6d8):** birinci madde: tek çağrı yeri `PRAGMA function_list`'in iç prepare'i; C'de de `pragmaVtabFilter` prepare eder ve `sqlite3AuthCheck` çağrılır (auth.c:228). Yer doğruydu, eksik olan bağlantının ödünç verilmesiydi; düzeltildi. İkinci madde Y-44'e taşındı.
- [x] **Y-44 Çok geçişli hazırlama (R27, 2026-12-07).** Çekirdek bir deyimi hazırlarken kod üretecini birden çok kez koşuyor (bir yoklama geçişi, bir program geçişi); thread-local `BEST_INDEX_MEMO` bunun için var. C tek geçişle hazırlar. Yoklama geçişinin hangi kararları verdiği bulunup C'deki yerlerine taşınacak, tek geçiş kalacak; xBestIndex ve xAuth çağrı sayıları C ile karşılaştırılacak.
  - **Kapandı (R32, c13303c, birleştirme `fa2f01a`):** sanal tablo bağlama kod üretimi sırasında (`CgenHost::vtab_connect_once`, build.c:3237 → vtab.c:698/559); `connect_vtab_misses` döngüleri ve `BEST_INDEX_MEMO` silindi. xConnect/xBestIndex/xFilter/xFindFunction ve yetkilendirici çağrı sayısı ve sırası C ile aynı (7 Tcl betiği; UTF-16, yeniden hazırlama, xConnect hatası, görünüm, tetikleyici, eponim tablo). Kalan ek üretimler (`c_prepare_probe`/`select_schema_use_of`, `c_prepare_diagnostic`/`c_explain_tail`/`schema_probe`) modül ya da yetkilendirici çağırmıyor; eski ön yüzün (Stmt AST, `stmt_class`) kalkmasıyla gider (Faz 1).
- [ ] **Y-45 Sayfa boyutu küçülen VACUUM'da journal sync sayısı (R28, 2026-12-07; Y-14 ile aynı kök).** Çökme VFS'iyle aynı veritabanında, `btree_set_cache_size 10` altında `PRAGMA page_size=512; VACUUM`: C 48, port 46 journal sync. 2048 ve düz VACUUM'da 46/46; önbellek büyükken ikisi de 2. Fark backup.c:495-546 (pgszSrc<pgszDest) yolunda: C `backupOnePage`'de hedef sayfaları tek tek `sqlite3PagerWrite` eder, port `backup_write_page` (sqliters-pager/src/lib.rs ~5440-5800) kaynak sayfaları bellekte birleştirip sonra yazılabilir işaretliyor; bir önbellek taşma döngüsü eksik kalıyor. Veri güvenli (crash testleri geçiyor), karar eşliği yok. backup.c satır satır port edilecek.
  - **Durum (R38 9784bdbd, birleştirme `3015f4a`):** fark backup.c'de değil vacuum.c:286-287'deydi: C `sqlite3BtreeSetPageSize`'ı iki kez çağırır ve her `sqlite3PcacheSetPageSize` önbelleği hemen eşler; port tek çağrı ve tembel eşleme yapıyordu. Şimdi C gibi; pending-byte sonrası kuyruk kaynak sayfa başına yazılıyor (backup.c:530-541). `PRAGMA page_size=512; VACUUM` (önbellek 10): geçici dosya yazma 1275, test.db 321, günlük 614/2 sync, C ile aynı. Çökme VFS'li 48/46 senaryosu yeniden üretilemedi. Kalan küçük sıra farkı: 512'ye küçültmede tek geçici sayfa (176128) başka yerde; 4096'ya büyütmede test.db yazma 195 (C 194). `backup_finalize` farklı sayfa boyutunda hâlâ bellekte birleştiriyor (C `backupOnePage` tek tek yazar).
- [ ] **Y-46 Rastgelelik akışı (R28 savepoint4 bulgusu, koordinatör denetimi, 2026-12-07).** C'nin test derlemesinde `unixRandomness` sıfır döner (os_unix.c:7136-7138, `SQLITE_TEST`), `sqlite3_randomness` akışı belirlenimlidir; testlerin sonucu akışın her tüketim noktasına bağlıdır. Port'un testfixture'ında `random()`/`randomblob()` ilk değerleri C ile aynı. Bulunan farklar:
  - select.c:2430: aynı adlı sütunda dördüncü çakışmadan sonra `sqlite3_randomness(sizeof(cnt))`. Port çekmiyor: C `a:4 a:2956161494 a:1981921066`, port `a:4 a:5 a:6`; sonraki bütün `random()` değerleri de kayıyor.
  - `sqliters-vfs/src/lib.rs` `make_temp_file_path` `/dev/urandom` okuyor; C'de geçici ad os_unix.c:6331'de akıştan çekilir.
  - savepoint4: C 3402 alt test (her koşuda aynı), port 3566; sabit veriyle sync sayıları eşit.
  - C'nin 19 çağrı yeri ile port'un akış tüketicilerinin kapalı envanteri çıkarılacak (fazla tüketici de fark: ör. `sqliters-btree` lib.rs:3311, `sqliters-tcltest` harness.rs:1741/1745).
  - **Durum (R30, birleştirme `4da0d16`):** envanter `docs/tasarim/prng-akisi.md`. Düzeltilen: select.c:2429-2431 sütun adı çekimi; tek geçici ad yolu `unixGetTempname` (os_unix.c:6312-6338); WAL RESTART tuzu (wal.c:2451-2453); `randstr(0,0)` sıfırlaması (test_func.c:68) ve quota geri çağrısı (test_quota.c:1309); testfixture çıkışta bağlantıları kapatmaz (C `exit()`). 22 tüketicili deneyde C ve port testfixture çıktıları özdeş (`scratchpad/prngchk/`). Açık:
    - savepoint4 3566 (C 3402): akış hizalı, crashsql çocuğunun veritabanı tek koşuda C ile bayt bayt aynı; bazı gecikmelerde iki önbellek taşma yazmasının sırası ters (C 130048 sonra 138240). Kurban seçimi `sqlite3PcacheFetchStress` / `pSynced` / kirli liste sırası incelenecek. İlk deneme kapanmadı, sıranın sonunda.
    - SIZE_HINT'i C gibi `Pager.dbSize` ile vermek (pager.c:4533-4540) pager1'de "database disk image is malformed" verdi, geri alındı: port'un SIZE_HINT işleyişinde ayrı bir kusur olabilir.
    - VACUUM'un geçici veritabanı: port günlük kipini `memory`'ye zorluyor (akış C'de 8+4+4, port 8+4 bayt); zorlamayı kaldırmak Y-47'ye bağlı.
    - Kapsam bulguları: os_unix.c:6622 `randomnessPid` sıfırlaması; CLI `.testctrl prng_*` ve `.ar` zip adı; `Btree::next_rowid` ayrı yol; recover.rs `>=100` (C `>=108`).
  - **Durum (R36, dal `btree-esit` 3d7adb17, birleşmedi; doğrulamayı R38 tamamlıyor):** SIZE_HINT C gibi `pageSize*dbSize` (5e4cbf8c); crash VFS ipuçları ve crashsql çocuklarının md5'i (gecikme 1..45) C ile aynı; R30'un pager1 hatası yeniden çıkmadı. VACUUM PRNG akışı 8+4+4 (Y-47 ile).
    - **savepoint4 ikinci deneme: kapanmadı, kullanıcıya raporlandı (2026-12-08).** Önbellek taşma sırasının nedeni bulundu ve düzeltildi: `pagerWriteLargeSector` (pager.c:6283-6304) Lookup+Unref yapmıyordu; gdb izinde 150 stress boyunca kurban sırası ve kirli liste C ile aynı. Port'a alt günlük dosyası (`sjfd`, pager.c:4601-4655) eklendi. 3566 → 3440 (C 3402). Kalan fark ayrı bir b-tree kusuru: Y-50.
- [ ] **Y-50 savepoint4 gecikme 27'de b-tree ekleme farkı (R36 bulgusu, 2026-12-08).** `sv/DBCD.1.26` veritabanında UPDATE sırasında port 7. yaprağa hücre eklerken taşma üretiyor (`free=115 ovf=1`); C'de aynı sayfada yalnız iki `dropCell` var (nFree 9 → 363), taşma yok; ITER1 2 iterasyon sayısı C 36, port 34. Sonraki adım: `sqlite3BtreeInsert` (btree.c ~9230-9330) ile port'un `insert_cell` (balance.rs:1181) girişinde `szNew`, `nFree`, `loc` izinin karşılaştırılması. Kanıt `docs/devir/btree-esit.md` "16. tur". savepoint4 iki denemede kapanmadığı için sıranın sonunda.
- [x] **Y-51 Yük altında dosya baytları C'den ayrışan test (2026-12-08).** `c_align_h2_tests::file_without_rowid_update_and_replace_in_place_512` tam `cargo test --workspace` koşusunda iki kez (R35 ve koord-r37) düştü: dosya boyu aynı, 29 tek baytlık fark (sayfa 32 …). Tek başına her koşuda geçiyor. Geçici adlar süreç kimliği ve test adıyla ayrı, yani dosya çakışması değil: port'ta yüke bağlı bir belirlenimsizlik var. İlk şüphe: aynı süreçteki testlerin paylaştığı süreç düzeyi bütçe ya da yumuşak yığın sınırı önbellek taşmasını tetikliyor ve taşma yolu farklı bayt yazıyor (savepoint4'ün taşma sırası bulgusuyla ilişkili olabilir). Paralel testlerle yeniden üretilecek.
  - **Kapandı (R41 7db5a95d, birleştirme `0ad2a3a`):** `session::tests::xoutput_may_call_the_session` süreç genelinde ENABLE_PREUPDATE_HOOK/SESSION'ı açıp geri almıyordu; aynı seçenekle C testfixture da port'un yazdığı baytları yazıyor (port doğru). C dosya karşılaştırmaları derleme seçenekleri üzerinde paylaşımlı kilit tutuyor; session testi özel kilit ve eski değeri geri yükleme. 8/8 koşuda düşmedi.
- [x] **Y-52 FTS5 ve öbür modüllerin gölge tablo G/Ç'si C'nin yolunda değil (R37 fts5interrupt bulgusu, 2026-12-08; F1.10 kalanı).** fts5, rtree ve geopoly gölge tablolarını çekirdeğin kısayol yardımcılarıyla (`vtab_api.rs`: `shadow_get_rowid/put_rowid/insert_row/replace_int/replace_blob/delete_counted/max_rowid/int_read/wr_seek`, `observe_shadow_lookup`, `observe_shadow_write_scan`) okuyup yazıyor; C aynı işleri kalıcı hazırlanmış deyimlerle (`sqlite3_prepare_v3` + `sqlite3_step`; fts5_storage.c, fts5_index.c, rtree.c) ya da `sqlite3_blob_*` ile yapar. Gözlenen sonuç: fts5interrupt'ta ilerleme işleyicisinin saydığı VDBE adımı az (INSERT #1 C 62 / port 50, COMMIT 87 / 80; dosya C 438 / port 379 alt test). `observe_shadow_lookup` ilerleme gözlenince ayrı yol açıyor: C kararını taklit eden kod.
  - **Kapandı (R39 8b0c8227, R40 c5d59fda/863e6140, R42 4e200eae/bc3a45d6; birleştirme `6a286ff`):** fts5 ve fts3 ReadBlock C'nin deyimleri ve `sqlite3_blob_*` portuyla (`module_blob.rs`, vdbeblob.c); rtree `pNodeBlob`/`nodeAcquire` (rtree.c:723-797) ve `rtreeSqlInit` deyimleri (3490-3600), geopoly aynı yolda; `shadow_*` yardımcıları, `ShadowHint`, `observe_shadow_*` silindi. `sqlite3ProgressCheck` hazırlama sırasında (util.c:218). fts5interrupt 438/438 = C. Kalan (Y-60): fts5 `storage_scan`'in belleğe alması (üretimde integrity-check satır başına +1 tık), fts3 `pSegments` tutamacının yeniden kullanımı, düşen blob'un Vdbe'sinin C'deki yerde kapanması, fts5 şema yükleme tıkları (debug: ilk INSERT 129/78).
- [ ] **Y-53 FTS5'te port edilmemiş trunk denetimleri (R37, 2026-12-08).** `sqlite3Fts5IndexSync` `bInSync` koruması (fts5_index.c:7110) ve `fts5SavepointMethod` `pzErrmsg` erken dönüşü (fts5_main.c:3131). Ayrıca fts4content 10.x "no such module: fs" (testfixture'ın `fs` sanal tablosu yok) ve FTS5 ayırma noktalarının R+ bütçesine bağlanması (fts5fault*/fts5tokfail sayıları).
  - **Durum (R40/R42, birleştirme `6a286ff`):** `bInSync` koruması port edildi (fts5_index.c:7110-7114). `pzErrmsg` erken dönüşü (fts5_main.c:3131): çekirdeğin `vtab_savepoint_all`'ı modülün kendi geri çağrısındaki iç içe xSavepoint'i atlıyor, C'de aynı sonuç; fark yalnız pzErrmsg kurulmamış geri çağrılarda olabilir, port'a bayrak eklenmedi (kanıt `docs/devir/modul-sql.md` §8). fts5 `prefix-index` komutu (yalnız DEBUG) ve `bPrefixIndex` yok. fts4content 10.x ve FTS5 bütçe noktaları açık.
- [x] **Y-54 backup_ioerr'de 9917 düşen alt test (R38 bulgusu, koordinatör doğrulaması, 2026-12-08).** Önceki bütün tam koşularda 1500 sn zaman aşımıydı. Yük olmadan R38 öncesi ikiliyle (`r37-807b6c6`, `TIMEOUT=7200`) 1379 sn'de bitiyor: 59498/69415, R38 ikilisiyle 59503/69421 (9918). Yani düşüşler R38'den değil, önceden var. Tür: `backup_ioerr-2.x.2` beklenen `SQLITE_OK`, gelen `SQLITE_IOERR`; `2.x.4` beklenen "disk I/O error", gelen "not an error"; 10.x ve 13.x serileri de aynı. C 81376/81376.
  - **Kapandı (R41 84bf96d0, birleştirme `0ad2a3a`):** Tcl düzeneği her başarısız adımda hedefe hata yazıp kodu errMask ile maskeliyordu (C: test_backup.c, backup.c:104/641 yalnız findBtree hatası ve finish yazar, maskesiz); `setDestPgsz` port'ta başlık yoklamasıyla enjekte G/Ç hatasını tüketip yutuyordu (C OPEN durumunda G/Ç yapmaz). backup_ioerr 68505/68505 geçiyor; C 81376: iError>12'den sonra port daha az G/Ç yapıyor, yeri belirlenmedi (kalan, `bellek-sayi` değil G/Ç sayısı).
- [x] **Y-55 Adlandırılmış geçici dosya kapanışta siliniyor (R38 bulgusu, 2026-12-08).** C, `SQLITE_OPEN_DELETEONCLOSE` dosyasını açtıktan hemen sonra siler (os_unix.c:6769 `osUnlink(zName)`); port kapanışta siliyor. O_TMPFILE olmayan yolda çöken süreç `etilqs_*` bırakıyor; çökme testlerinin çocukları aynı PRNG tohumuyla aynı adları üretiyor, eski dosyalarla çakışınca 11 denemeden sonra "SQL logic error" (savepoint4 zaman aşımının kökü buydu; R38 e17130a6 O_TMPFILE'ı her tür için C gibi deneyerek kapattı). Koordinatör 2026-12-08'de `/tmp` ve `/var/tmp`'deki 764 eski `etilqs_*` dosyasını sildi.
  - **Kapandı (R41 60a50807, birleştirme `0ad2a3a`):** unix'te her DELETEONCLOSE açılışı dosyayı hemen siler (os_unix.c:6759-6770); adla yeniden açan yer yok; geçici dosyanın açıkken var sandığı test C'ye çevrildi (741a61ad).
- [x] **Y-56 Canlı geri alma ve savepoint'in ana günlük kısmı `tx_preimages`'tan (R38 bulgusu, 2026-12-08).** C geri almayı ve savepoint oynatmasının ana günlük kısmını `jfd`'den `pager_playback_one_page` ile okur (pager.c `pager_playback`, `pagerPlaybackSavepoint`); `journal_mode=MEMORY`'de `jfd` bir `sqlite3MemJournalOpen` dosyasıdır. Port'ta günlük kaydı okuma yalnız sıcak günlük yolunda (`replay_hot_journal_sections`); canlı geri alma (lib.rs ~7033-7101), savepoint'in ana günlük kısmı ve backup'ın erken kesme yazımı (~6395) `tx_preimages`/`tx_journal_end`'den okuyor. İki yerde tutulan durum: C'nin yolu değil.
  - **Durum (R43 fa21daae/f2ff3be2/dd929da0, birleştirme `18b2a16`):** adım 1-4 bitti. `journal_mode=MEMORY` ve memdb gerçek `jfd` açıyor (pager.c:5942-5944); canlı geri alma `jfd`'den `pager_playback`/`pager_playback_one_page` akışıyla (2862-3013, 2355-2520); savepoint ana günlük kayıtları `iHdrOffset`'ten (3520-3560, 1509-1514); `tx_journal_end` silindi. Görünür olan yan kusur kapandı: `allocateBtreePage` PagerWrite hatasında yeni sayfayı bırakıyor (btree.c:6847-6850; ioerr-12.13.4/5). Kalan adım 5: backup'ın `early_truncate`'i sayfaları kirli bırakıp CommitPhaseOne ile yazdırmalı (backup.c:512-522), sonra `tx_preimages` silinir; R45'te.
  - **Kapandı (R45 006547a9, birleştirme `c1aa9cf`):** adım 5: backup'ın `early_truncate`'i imajın ötesindeki sayfaları kirli bırakıyor, `pager_write_pagelist` yazıyor (backup.c:512-522 PagerGet/PagerWrite + CommitPhaseOne); `tx_preimages` ve dokuz `clear()` silindi. backup_ioerr 68505 → 67605 (aşama ölçümünde kesme aşaması C'ye yaklaştı: 4096/dolu step5000 1652 → 1506, C 1542; kalan fark Y-61), vacuum3 3010 → 2970 (C 5979; bellek-sayi geçici, sayfalar C gibi önbellekte kalıyor).
- [x] **Y-57 `Pager::set_page_size` OPEN durumunda dosya başlığını yokluyor (R41 bulgusu, 2026-12-08).** C'nin `sqlite3PagerSetPagesize`'ı OPEN durumunda G/Ç yapmaz (`eState>PAGER_OPEN` koşulu); sayfa boyutunun sabit olup olmadığını btree sayfa 1'i okurken (`lockBtree`, `BTS_PAGESIZE_FIXED`) öğrenir. Port'un `set_page_size`'ı `begin_read` ile başlığı okuyup bu kararı erkenden veriyor; R41 (84bf96d0) yalnız backup için `set_page_size_without_probe` ekledi. `PRAGMA page_size` yolunda yoklama duruyor: C'nin kararı başka yerde taklit ediliyor. Yoklama kaldırılıp karar `lockBtree`'ye taşınacak.
  - **Kapandı (R43 deec8803, birleştirme `18b2a16`):** `set_page_size` OPEN durumunda G/Ç yapmıyor (pager.c:3872 `eState>PAGER_OPEN`); `set_page_size_without_probe` silindi. Sabit sayfa boyutu kararı `sqlite3BtreeOpen`'ın kilitsiz başlık okuması ve `lockBtree` karşılıklarında. `PRAGMA page_size` mevcut/boş/WAL/:memory:/ATTACH/temp/vacuum/vacuum into/.backup senaryolarında C ile aynı.
- [x] **Y-58 SQLITE_DEBUG bloklarının `debug_enabled()`'a bağlanması (R40 bulgusu, 2026-12-08).** R40 (modul-sql c5d59fda) fts5_index.c'nin `#ifdef SQLITE_DEBUG` bloklarını (fts5AllocateSegid adımı 4248-4267, integrity-check denetimleri 8527-9081, TEST_NOIDX 7744) ve `sqlite3_fts5_may_be_corrupt`'ı koşulsuz port etti; `vtabLockShadowTables`'ın DEBUG kolu da var. `docs/OZELLIKLER.md` DEBUG satırının kararı: DEBUG'a bağlı davranış `sqliters_types::debug_enabled()` ile; tclsuite açar (testfixture `--debug`), CLI açmaz. Birleştirmeden önce bağlanacak; CLI'de fts5 integrity-check'in üretim C ile aynı olduğu gösterilecek.
  - **Kapandı (R42 d1c108c1, birleştirme `6a286ff`):** fts5_index.c 4248-4267, 7743-7748, 8527-8731, 8994-8999/9068-9076 ve `sqlite3_fts5_may_be_corrupt` yalnız `debug_enabled()` altında; `vtabLockShadowTables`'ın DEBUG kolu zaten kapılıydı. Üretim C CLI ile port: INSERT 109/109, MATCH 130/130, integrity-check 169/170 tık (fark Y-60).
- [ ] **Y-59 Tcl yetenek tablosu C'nin testfixture'ından farklı (koordinatör, d28, 2026-12-08).** `harness.rs` `sqlite_options` tablosu ile C testfixture'ın `array get sqlite_options` çıktısı karşılaştırıldı: C 1 / port 0: `builtin_test` (malloc_common.tcl'de `$MEMDEBUG`'ı belirler: bitvec, mallocB/D/E/F/G/H/J, altermalloc, attachmalloc, fkey_malloc atlanıyor), `deprecated`, `lookaside`, `shared_cache` (shared*, temptrigger, ioerr4, thread001, fts3shared …), `load_ext`, `mem5`. `test_syscall` komutu yok (oserror, mmap2, syscall, sysfault). `unix-none` VFS yok (lock5). R44 ilk gruplarda; shared_cache F4.8, load_ext/mem5 F4.12 kararı, lookaside kullanıcı kararı (hayalet bayt yasağı) bekliyor.
  - **Ek (koordinatör, 2026-12-08):** port'un testfixture'ı bekleyen bayt sayfasıyla (pending byte) 0x10000'den başlıyor; C 0x40000000'den başlar, 0x10000'i tester.tcl kurar (tester.tcl:102). tester.tcl'siz betiklerde dosya boyu C'den bir sayfa büyük çıkıyor (ör. 64 satırlık populate: C 146, port 147 sayfa). Test paketinde tester.tcl her ikisinde de kurduğu için sonuç etkilenmiyor.
  - **Durum (R44, `yetenek` 4b8b0440..dd044215, birleştirilmedi):** `builtin_test` açık (bitvec.c `sqlite3BitvecBuiltinTest`; C'nin gerçek malloc_common.tcl'i yükleniyor): bitvec 71/71, mallocE/F/G/J tam; altermalloc 279/292, attachmalloc 84/90, fkey_malloc 252/266, mallocB 35/42, mallocD 43/44, mallocH 35/40 (eksik ayırma noktaları; bir kısmı pager `pcache_fetch_stress` eCreate==2, pcache.c:451). `test_syscall` (os_unix.c aSyscall, `sys/syscall.rs`) ve unix-none/dotfile/excl: syscall, mmap2, oserror, lock5, unixexcl, sysfault (1291, C 1380) geçiyor. `deprecated` (`sqlite3_transfer_bindings`, vdbeapi.c:2113). Gerileme: walfault shmerr-persistent'te takılıyor (R47). Kalan: `debug` (autoanalyze1 `PRAGMA stats`, TF_StatsUsed), `stmtvtab`, unix-excl yığın shm, `clang_sanitize_address`. Kapsam dışı kanıtlı liste `docs/devir/yetenek.md`: shared_cache (F4.8), load_ext/mem5 (F4.12), lookaside (lookaside.test, dbstatus; mallocA/C/I/M, attachmalloc, altermalloc kısmen).
  - **Birleştirildi (`7abc490`, 2026-12-09):** R44-R51 `tek-c-yolu`'nda. `builtin_test`, `test_syscall`, unix-none/dotfile/excl, `deprecated`, `debug` ve pending byte C'nin testfixture'ı gibi; bitvec, malloc*, syscall, sysfault, oserror, lock5, unixexcl, mmap2 koşuyor. Kalan: `shared_cache` (F4.8, R54 sonrası), `lookaside` (kullanıcı kararı), `load_ext`/`mem5` (F4.12), SQLITE_DEBUG SQL işlevleri ve `sqlite_stmt` (R56).

- [ ] **Y-60 Y-52'nin kalanları (R42, 2026-12-08).** fts5 `storage_scan` ve idx taramaları satırları `query_sql` ile belleğe alıyor; C deyimi adım adım yürütür (üretimde integrity-check satır başına +1 tık, debug'da 3385/3173). fts3 `read_block` her okumada blob açıp kapatıyor; C `pSegments`'i yeniden kullanır ve `nPopulate` parçasıyla okur, `sqlite3Fts3SegmentsClose` noktaları yok. İmleç kapanışında blob'un Vdbe'si bir sonraki blob çağrısında durduruluyor (C hemen). fts5 ilk deyimde `t1_config` okuması C'de hazırlık sırasında 44 tıkla, port'ta iç içe.
- [x] **Y-61 Yedeklemenin G/Ç sırası C'den farklı (koordinatör ölçümü, 2026-12-08; Y-54'ün kalanı).** backup_ioerr döngü gövdesi `sqlite_io_error_pending`=10⁹ ile koşulup aşama başına benzetimli G/Ç sayısı okundu (kaynak 1024 bayt, hedef `cache_size=10`; birikimli step100/upd/step5000). Boş hedef: C 104/723/791, port 103/574/791. Dolu hedef, farklı sayfa boyutu: 512'de C 1108/1881/2443, port 9/478/2145; 4096'da C 128/627/1542, port 9/480/1506. Dolu hedef, 1024: C 1165, port 1025 (step100 eşit). Yedekleme yokken UPDATE (470) ve DELETE (90) eşit. Yani kaynak yazılırken C değişen sayfaları hemen hedefe itiyor (`sqlite3BackupUpdate` → `backupOnePage`, backup.c ~640-690), port bunları sonradan yeniden kopyalıyor gibi; dolu ve farklı sayfa boyutlu hedefte `B step 100` C'nin okuma, günlük ve taşma G/Ç'sini yapmıyor. backup_ioerr C 81376, port 67605 (Y-56 adım 5'ten önce 68505). R46'da.
  - **Kapandı (R46 204a0568/71e536cd/7dac81ed, birleştirme `17c8ad5`):** kilit baytı sayfasından sonraki sayfa `sqlite3PagerGet` ile (backup.c:251-262); kaynak yazılırken kopyalanmış sayfalar hemen hedefe (`sqlite3BackupUpdate` → `backupOnePage(..,1)`, pager.c:4579/2504/3303; pager'da `BackupSink`, `publications` haritası silindi); farklı sayfa boyutlu hedef C'nin `iOff` döngüsüyle (staging silindi); `backupTruncateFile` yalnız `pgszSrc<pgszDest`te, diğerinde `PagerTruncateImage` yok (backup.c:300-310, 512-560); başarısız `backupUpdate` sonraki step'te ve `finish`te `p->rc`. Altı yapılandırmanın aşama sayıları C ile eşit; backup_ioerr 81376/81376 = C. Kalan (R48): `needs_restart`/`all_dirty`/`external_change` bayrakları `sqlite3BackupRestart`'ın yerinde değil sonraki step'te işleniyor; WAL/memdb/temp kaynakta güncelleme hâlâ sonraki step'te (C `pagerWalFrames`'te hemen).
- [ ] **Y-62 Şema iki yerde tutuluyor (R52 envanteri, 2026-12-08; Faz 1 kalıntısı).** C portu `sqlite3_init_callback`'i çalıştırıyor ama satırlarını eski motorun kataloğundan (`core/schema.rs`, ~4400 satır) `Host::schema_rows` (cgen.rs:797) ile uyduruyor; eski katalogdaki her değişiklik `c_schema_log` olaylarıyla C portuna yeniden oynatılıyor; çekirdekte ~270 `.schema` kullanımı. Paylaşımlı önbelleğin şema paylaşımı (D4) buna bağlı. Envanter ve altı adımlık plan `docs/tasarim/schema-tek.md`; R53'te.
  - **Durum (R60, R62; 2026-12-09):** dal `paylasim` `2da873e1`. Birleştirmeyi engelleyen dört dosya koord-r59'dan kötü: dbstatus2 28/32 (32/32), nolock 14/25 (17/25), fts3corrupt4 147/158 (148), e_fts3 5903 (5904).
    - **Kök (R62 ölçümü):** salt okunur bağlantıda `SELECT * FROM t1` hazırlanırken şema satırları üç kez okunuyor. Okumalar:
      - probe'un `c_prefetch_schema_rows`'u;
      - `ensure_schemas_loaded_for_prepare`'ın eski yükleyici okuması;
      - `c_check_schema_load` ve sonundaki ikinci prefetch.

      testvfs'te C 2, port 4 xLock/xUnlock çifti. dbstatus2-1.2..1.5 önbellek isabeti `{0 6 0}`, C `{0 2 0}`.
    - **İki turda kapanmadı (kural gereği kullanıcıya raporlandı):** SELECT probe'u (`select_schema_use_of`, `catalog_rows`, `Db.schema_probe`) ve çoklu prepare sürücüsünün tek `sqlite3Prepare`'a indirilmesi. R60 kısmen yaptı, R62'de 0 satır silindi.
    - **Sıra (`docs/devir/btree-esit.md` 29. tur):**
      1. eski yükleyiciyi `c_checked_rows`'tan beslemek ya da silmek;
      2. probe;
      3. `release_schema_cache` erken dönüşleri.
    - **Bu dalda C ile eşitlenenler:**
      - misc005.sql 3550;
      - fuzz3 45002/45002 (koord-r59 44842): bozuk şema hatası sarmalaması;
      - `pagerLockDb` (`1e47e4bc`, pager.c:1151-1161; nolock-1.0 xLock 12 → 8, C 7).
- [ ] **Y-63 WAL ve VFS'te C'nin G/Ç sırasından kalan farklar (R55/R56, 2026-12-09).**
  - **walfault tam akış:** bloklar tek başına C ile eşit, tam akışta farklı: 10-full 4/3, 10-ioerr 8/9 ve 10/9, 13.2 55/52, 13.3 43/46 ve 43/45, 14-ioerr-t 63/62, 15-ioerr-p 16/14, 9-ioerr 111/107 ve 112/109. Sayılan işlem dizisi C 28249, Rust 27287; ilk ayrılma işlem 4956: C WAL çerçevesi yazıyor, Rust okuyor.
  - **echo vtab iç deyimleri:** prepare sırasında ayrı okuma işlemi açmıyor (misc7-12/16: C 22 sayılı G/Ç, Rust 10; misc7 1092, C 1197).
  - **`sqlite_stmt` (stmt.c):** deyim listesi tasarımı gerekiyor; `docs/devir/yetenek.md` Tur 6 §4.
  - **SQLITE_DEBUG SQL işlevleri** (`parseuri`, `oom`, `sqlite_filestat`, `sqlite_walstat`, `datedebug`, `json_parse`): işlev tablosu DEBUG referansından üretilmeli.
  - **VFS kilitleri:** Unix aralık kilidi (tek fcntl) yok; exclusive kipte WAL kapanışında C `xShmLock` çağırmıyor (C 31, Rust 37 çağrı). `xShmMap`'in 3. argümanı C'de 0/1/2, port'ta bool.
- [ ] **Y-64 İlk trunk geçişi (3.54.1 → `5af112c8`) commit commit denetlenmedi (R59 bulgusu, 2026-12-09).**
  - **Bulgu:** O geçiş C dosyası bazında izlendi (F2.1 satır sayıları), commit bazında tablo çıkmadı. R59 üç trunk commit'inin port'ta hiç olmadığını buldu ve port etti:
    - bd27afc (2026-10-20) ve fa4cadf (2026-10-29): bileşik SELECT'te birleştirme sırasının harmanlaması; select.c:2975-2993, 3166-3168, 3549-3556, 3613-3618;
    - 27f8ba8 (2026-11-18): RANGE çerçevesi "0.0 PRECEDING"; window.c:2233.
  - **Gizlenme nedeni:** `explain_cases.txt` beklentileri eski bir C çıktısını kodluyordu (`k(1,)`; C'nin iki sürümü de `k(1,B)` veriyor). Port bayat beklentiyle eşleştiği için test geçiyordu.
  - **İş:** `git log --no-merges 5752022..5af112c -- src` aralığında `shell.c.in`, `treeview.c`, `test*.c` ve `os_win*` dışında 358 commit; ext/fts3, fts5, rtree, session, misc, recover, rbu, intck için 171 commit. Her biri F2.x sınıflarıyla tabloya dökülür, eksikler port edilir.
  - **Yöntem:** referans yenilemede C çıktısını kodlayan beklenti dosyaları (`explain_cases.txt` vb.) yeni C'den yeniden üretilir.
  - **İlerleme:** tur 1 (R61) birleştirildi (`9b8682e`): `y64-src` 326 birim sınıflandı, 8 eksik değişiklik port edildi. Ayrıntı ve sıra `docs/YOL_HARITASI.md` F2.16'da.
- [ ] **Y-65 TEXT değerleri geçersiz UTF-8 taşıyamıyor (R59 bulgusu).** `Value::Text` bir `String`. C TEXT'i bayt dizisi olarak saklar ve geçersiz UTF-8'i olduğu gibi döndürür; port U+FFFD'ye çeviriyor. badutf 9/36 (C 36) ve tkt-3fe897352e 0/4: C `{x 80}`, port `{x EFBFBD}`. C eşliği için metin değeri bayt tabanlı olmalı (vdbemem.c, utf.c).
- [ ] **Y-66 Test düzeneğinin kalanları (R59, Tur 7).**
  - **fuzz3 160 alt test:** bozuk indeks SQL'inde C "malformed database schema (i1) - no such column", port yalın "no such column"; şema yükleme, tek şema deposu işi.
  - **swarmvtab*:** ~1570 alt test; her kaynak için ayrı bağlantı.
  - **uri ve `ATTACH … vfs=`:** süreç çapında VFS kayıt defteri; uri.rs:296 tek VFS adı.
  - **dbpagefault-2-\*:** 9 alt test ve sayı farkı.
  - **walroshm:** SQLITE_READONLY dönen xShmMap sonrası WAL_SHM_RDONLY.
  - **mutex1/2 ve tkt2565:** mutex katmanı ve alternatif pcache.
  - **Diğerleri:** cksumvfs; misc8 `SQLITE_DBCONFIG_MAINDBNAME`; dbstatus LOOKASIDE/SCHEMA/STMT; types3-1.6.
- [ ] **Y-67 Sayfa başına paylaşılan `MemPage` yok (R66 bulgusu, 2026-12-10).** C'de bir sayfanın `MemPage`'i (isInit, intKey, …) sayfa önbelleğinin ek alanında durur ve sayfayı tutan herkesçe paylaşılır; `btreeInitPage`/`zeroPage` onu değiştirir, `moveToRoot` (btree.c:5290 civarı) yüklü kökte bu paylaşılan `intKey`/`isInit`'e bakar, trunk 0a4a0aa `isInit`'i temizler. Port'ta her imlecin kendi kopyası var. R66 (`c44215aa`) `moveToRoot` denetimini aynı yerde, sayfanın canlı bayrak baytını okuyarak yaptı (corruptH 9/9). Veri kaynağı C'den farklı: sayfa yeniden başlatılmadan yazıldığında ya da `isInit` temizlendiğinde ayrışabilir. Doğru port: pager sayfasının ek alanında paylaşılan `MemPage` durumu ve `btreePageFromDbPage`/`pageReinit`/`isInit` yaşam döngüsü.
- [x] **Y-47 Taşan bellek günlüğü yok (R30, 2026-12-07).** C geçici dosyaların ve deyim günlüklerinin günlüğünü `sqlite3JournalOpen(..., nSpill)` ile önce bellekte tutar, eşik aşılınca dosyaya taşırır (memjournal.c; `nStmtSpill` varsayılan 64 KB). Port'un geçici sayfalayıcısı günlük için hemen gerçek dosya açıyor: vacuum5-3.2'de beklenen açılış sırası `test.db test.db-journal test.db-journal {} test.db-journal`, port `… {} {}` (VACUUM'da zorlanan `memory` kipi kaldırılınca). memjournal.c port edilecek; deyim günlükleri de dahil kullanım yerleri envantere alınacak.
  - **Kapandı (R36 b89f39a0, birleştirme `3015f4a`):** memjournal.c portu (`sqlite3JournalOpen` nSpill: 0 doğrudan dosya, <0 hep bellek, >0 eşik aşılınca `memjrnlCreateFile`); geçici pager günlüğü nStmtSpill ile; VACUUM'un zorlanmış `journal_mode=memory`'si kalktı (vacuum5 21/21, PRNG akışı 8+4+4). Alt günlük dosyası ve oynatması (R38 58b37edc). Kalan ayrı iş: `journal_mode=MEMORY`'de ana günlük ve canlı geri alma hâlâ `tx_preimages`'tan (Y-56).
- [ ] **Y-48 fts3rnd DESC sıralamasında düşüyor (R32 bulgusu, 2026-12-07).** d27'de zaman aşımıydı; birleşik ağacın ikilisiyle de (ref-s-rnd-main) 42250 alt test düşüyor (DESC sıralaması). Y-13 ile ilgisiz. FTS3 kuyruğunda.
- [ ] **Y-49 `db->mallocFailed` anlamı (R32, 2026-12-07).** Port'ta VM'in gördüğü her `NoMem` `mallocFailed`'ı kuruyor; C'de yalnız `sqlite3OomFault` çağıran yerler kurar (malloc.c:834), pager/btree NOMEM'i kurmaz. Kuran yerlerin kapalı envanteri çıkarılıp C'deki yerlerine taşınacak; etkisi fault testlerinin alt test akışında.

## M — Motor hattına özgü farklar (Faz 1.6'da C yolunda yeniden ölçülecek)

- [ ] **M-01** VM sayaçları: `stmt_status` VM_STEP/SORT/AUTOINDEX, `sqlite_search_count`, `sqlite_found_count`, FULLSCAN_STEP. Testler: where, where9, autoindex1, fkey2-15, interrupt, notnull2, nulls1, pushdown, incrblob-2.x.9, rowid-4.5, like-9.2/10.x.
- [ ] **M-02** Kapsayan indeks taraması tabloyu okuyor (intck2 OFF 19/23).
- [ ] **M-03** İlişkisiz alt sorgular satır başına yeniden değerlendiriliyor (C: `OP_Once`).
- [ ] **M-04** `reverse_unordered_selects` aralık taramalarında uygulanmıyor (whereA-2.2/3.2).
- [ ] **M-05** Önceden hesaplanmış toplamlar alt tipi kaybediyor (subtype2-4.3.1).
- [ ] **M-06** trustschema1-1.140: sanal üretilmiş sütunlar her satırda çözülüyor.
- [ ] **M-07** Sıralamalar geçici dosyaya taşmıyor (dbstatus2 4.4/4.6).
- [ ] **M-08** Bozuk sayfaların okunma sırası (corruptL OFF), memdb-6.6 satır sırası, stat-2.1 indeks sayfa düzeni, selectH (kullanılmayan alt sorgu sütunları).
- [ ] **M-09** e_fkey yavaşlığı (OFF 149 s; C 0.5 s).
- [ ] **M-11** `tests::int_kernel_covering_aggregates_match_general_row_code` (`fast_read` tam sayı çekirdeği) 775194a'da da başarısız. Motorla birlikte silinir.
- [ ] **M-10** Motor derlenmiş programını inceleyen testler (`sqliters_core` group64_named_collation_*, `c_align_*_tests.rs` gibi) motorla birlikte kaldırılır ya da C yolu testlerine çevrilir.

## H — Tcl test koşucusu

- [ ] **H-01 Hata enjeksiyonu.**
  - `sqlite3_memdebug_fail` (malloc), `do_malloc_test` (bugün no-op), ioerr/`faultsim`, `crashsql`.
  - testvfs (`-iversion` dahil), `test_syscall` (syscall, sysfault, oserror, unixexcl, tkt3457, wal64k).
  - Rust'ta tahsis hatası modeli gerekir: C'deki `sqlite3Malloc` çağrı noktalarında sayaçlı hata (yalnız test feature'ında).
- [ ] **H-02 Eksik komutlar.**
  - `db serialize`, `btree_pager_stats` (~1500 alt test), `btree_cursor`, `btree_open`.
  - `sqlite3_status`, `sqlite3_memory_highwater/used`, `sqlite3_config` (ve `_cis`), `sqlite3_prepare_v3`.
  - `sorter_test_*`, `pcache_stats`, `file_control_*` (chunksize, reservebytes, data_version, lasterrno, lockproxy, tempfilename).
  - `sqlite_abort`, `sqlite3_delete_database`, `test_getsubtype`, `inttoptr`.
  - `sqlite3_register_cksumvfs`, `unregister_devsim`, `c_misuse_test`, `c_realloc_test`, `c_collation_test`.
  - `init_wrapper_*`, `test_superlock`, multiplex VFS shim, `SQLITE_CONFIG_PAGECACHE` (pcache2).
- [ ] **H-03** Tcl değişken/liste öğesi iç temsilleri ve saf metin tiplemesi (types3, index9-1.5/2.1, tclsqlite-9.2/9.3, e_expr-22.1.1).
- [ ] **H-04** `lappend` çağrı başına O(n): aggorderby'nin 70000 terimi debug derlemede ~16 dk sürüyor.
- [ ] **H-05** Sarmalayıcısı olmayan test dosyaları: 2026-11-27'de 643 dosya vardı. Trunk'ta 1211 `test/*.test` ve 207 `ext/*/test/*.test` var. Tek koşucu doğrudan bütün dosyaları koşar (Faz 0).

## K — CLI

- [ ] **K-01 Eksik nokta komutları.**
  - `.archive`/`.ar` (zipfile + sqlar + zlib'in saf Rust portu).
  - `.load`, `.recover`, `.expert`, `.selftest`, `.testctrl` (yalnız `optimizations` var), `.progress`, `.auth`, `.vfsname/.vfsinfo/.vfslist`.
  - `.filectrl` port edildi (a33cf26; misc004.sql 1800–1830).
  - `.recover` port edildi: ext/recover (sqlite3recover.c, dbdata.c), kabuk komutu ve test_recover.c Tcl komutları (k01-recover dalı). recover*.test 15 dosyanın 11'i C'ye eşit; kalanlar recover1-12.2/14.2 ve recoverold-2.6 ("database disk image is malformed", yalnız tclsuite ortamında, büyük yükleri olan C veritabanı), recovercorrupt2-4.1 (C "unable to open database file") ve recoverfault* (koşucuda OOM enjeksiyonu yok). `.dbinfo` port edilmedi.
  - Trunk'ta yeni olanlar: `.safe`, `.check -v`.
- [ ] **K-02** `.eqp full` için `sqlite3_stmt_explain`.
- [ ] **K-03** `.stats` bellek satırları ayırıcıya bağlı. Model kararı Faz 3'te (lookaside/memsys).
- [ ] **K-04** `test-diagnostics` olmadan yapılan derlemede 38 uyarı var.
- [ ] **K-05** Trunk'ta yeni CLI fonksiyonları: `dualrep()`, `capable()`, tryeval.
- [ ] **K-06 CLI betik testleri (`sqlite/test/*.sql`).**
  - testrunner.tcl bunları `sqlite3 --noinit FILE .q` ile koşuyor (`add_sql_jobs`). Koşucu: `tools/c-ref/run-sql.sh <c|rs> <etiket>`. C tarafı testrunner'ın kullandığı `sqlite/bld/sqlite3`'tür (varsayılan configure: math, dbstat, recover, percentile …).
  - C 25 betiğin 24'ünü geçiyor (misc004'ün tek hatası: o derlemede FTS5 yok).
  - F2.5 kabuk portundan (c01-ic-ice, 3374f95) sonra Rust'ta 12 betik C ile aynı: clierrors, complete_sql, dblwidth-a, dotcmd01, dump, import01, imposter1, intck01, modeA, overflow1, regexp1, vt100-a. fkey08 hatasız ama 37 yerine 33 test koşuyor; fkey09 erken çıkıyor (bytecode vtab yok).
  - Kalanların nedenleri:
    - çekirdek: C-36…C-44, C-01 yeniden giriş (`capable()`/`tryeval()` sanal tablo okuyan deyimin içinde; if.sql 810–830);
    - derleme seçeneği farkı: Rust CLI'si `sqlite3_ext` seçenekleriyle derleniyor, testrunner'ın CLI'sinde bytecode/stmt vtab, percentile, recover da var;
    - CLI: K-01 (`.recover`, `.filectrl`, zipfile/sqlar).
  - `cli_c_parity_5j`/`5h` beklentileri trunk C'den yeniden alındı (`tools/c-ref/regen_cli_expect.py`). Kalan 2 fark çekirdekte: `dot_limit` (C-40) ve `defensive_default` (`schema_version` C'de 12, Rust'ta 13; nedeni incelenecek).