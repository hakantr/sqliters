# Tam denetimler — tek C yolu

Her 5–9 kapanan açıkta bir tam denetim yapılır: 1543 Tcl dosyası C ve Rust ile karşılaştırılır, ardından `cargo test --workspace` koşulur. Ölçüt `taban.md`'dir.

## d1 (`1fb8ca6`, 2026-12-02)

- **Kapsam:** F1.1 ve altı trunk düzeltmesinin portu sonrası. Bu düzeltmeler 935f63e, c788573+34a05a3, 3863fd3, e55553e+c143087, ac429ff ve 0ccc01d.
- **Tcl (1367 test koşan dosya):**
  - C ile tam eşit dosya: 812'den (`f11`) 818'e çıktı.
  - Geçen alt test: 705 910'dan 705 933'e çıktı.
  - Düzeltilmiş sayılar: ilk kayıtta 788 → 794 ve 701 858 → 701 881 yazıyordu. 29 dosya, dondurulmuş dizinde `testfixture` eksik olduğu için yanlışlıkla betik hatası sayılmıştı; ayrıntı `taban.md`'de.
  - Gerileme yok. Değişen dosyalar: `unionall3`, `selectE`, `orderby1`, `in7`, `tkt3922` ve `seekscan1` tam geçiyor; `indexA` 152'den 153'e çıktı.
- **`cargo test`:** 84 başarısızlık.
  - Bilinenler: T-01…T-06, Y-01…Y-05, M-11.
  - Yeni iki başarısızlık, ac429ff'nin trunk davranışıyla eskimiş 3.54.1 beklentileriydi; beklentiler trunk C'nin çıktısına çekildi.
    - `c_align_h1b_tests::real_remainder_blob_arithmetic_and_int64_min_affinity`: trunk CLI `integer|integer` verir.
    - `distinct2::test_group_minmax_representative`: trunk testfixture `-9223372036854775808` tamsayısını verir.
- **Ham sonuçlar:**
  - `target/c-ref-runs/d1/` ve `d1.tsv`;
  - `d1-cargo-test.log`;
  - ikililer `target/c-ref-runs/bin/d1-1fb8ca6/`.

## d2 (2026-12-02; CREATE TABLE ve DROP makinede, geri alma tripCode kuralı, hash.c portu)

- **Tcl:** C ile tam eşit dosya 818, d1 ile aynı; gerileme yok. Alt test sayısı farkları yalnız ioerr2, interrupt ve autovacuum_ioerr2'nin G/Ç ve kesme döngülerinden geliyor.
- **`cargo test`:** 82 bilinen başarısızlık; yeni yok. Bu tur `defensive_protects_shadow_tables` ve `test_column_limit_prepare_boundaries` düzeldi.
- **Süre:**
  - e_fkey 507 s → 359 s.
  - table.test 59 s → 110 s; kod üretecinin her hazırlamada şemayı yeniden ayrıştırması, `docs/ACIK_MADDELER.md` P-01.
  - Tam koşuda daha yavaş görünen FTS5 dosyaları (fts5update 81 → 278 s) yük dalgalanmasıydı: tek başına koşulunca eski ve yeni ikili 68 s.
- **İkililer:** `target/c-ref-runs/bin/d2/`. Düşüş tablosu `target/c-ref-runs/d2-routes.md`.

## d3 (2026-12-02; CREATE VIEW/TRIGGER, CREATE TABLE AS, CREATE VIRTUAL TABLE, sanal tablo DROP'u ve ANALYZE makinede)

- **Tcl:** C ile tam eşit dosya 818, d2 ile aynı.
  - İlerleyen: `tkt3080` 5 → 6/6 (C ile eşit), `vtab1` 210 → 211.
  - Gerileyen: `createtab-4.1` (SQLITE_LIMIT_SCHEMA, makinenin `OP_ParseSchema`'sında eksikti). Denetimden sonra düzeltildi; `createtab` 63/63.
- **`cargo test`:** 82 bilinen başarısızlık; yeni yok.
- **Süre:** tam koşuda %50'den fazla yavaşlayan dosya yok.

## d4 (2026-12-02; F1.5: sabit satırlı, okuyan ve başlık yazan pragmalar ile integrity_check makinede, EXPLAIN sayacı)

- **Tcl:** C ile tam eşit dosya 819 (d3: 818); yeni eşitlenen `createtab`. `ioerr2` alt test sayısı 2640 → 2637 (C: 2619).
- **`cargo test`:** 92 başarısızlık (d3: 82). 10 yeni başarısızlık denetimden sonra düzeltildi:
  - backup sonrası C şema geçmişi temizlenmiyordu: `backup_page_size_conversion_and_wal_page_size_mismatch_guard`;
  - yerleşik collation'ı değiştiren uygulamada okuyan pragmalar (Y-01): `group64_registered_binary_*` ×6;
  - kaldırılan quick_check kısa yolunun yönlendirme testleri: `tests::*quick_check*` ×3.
- **Denetimden sonra bulunan veri kaybı:** açık işlem içinde ifade günlüksüz bir yazma programı, kapatılmayan bir ifade savepoint'i bırakıyordu (2c2920b ile başladı). Örnek: `BEGIN; PRAGMA user_version=5; INSERT …; SAVEPOINT b; ROLLBACK TO b` INSERT'ü siliyordu. 22100aa ile düzeltildi; regresyon testi eklendi. Tcl dosyaları bu durumu yakalamamıştı; savepoint6 ancak incremental_vacuum makineye geçince yakaladı.
- **Süre:** %50'den fazla yavaşlayan dosya yok.

## d5 (2026-12-02; wal_checkpoint, incremental_vacuum, ATTACH/DETACH, VACUUM makinede; savepoint ve backup düzeltmeleri)

- **Tcl:** C ile tam eşit dosya 818 (d4: 819). Tek fark `aggorderby` zaman aşımı (1500 sn). Aynı ikili tek başına 981 sn'de 32/32 geçiyor; d4 ikilisi de 988 sn. Fark, denetim sırasında paralel worktree derleme ve koşularının yarattığı yükten. Aynı yük birçok dosyayı yaklaşık 2 kat yavaş gösterdi; `trans.test` iki ikiliyle de tek başına 94 sn.
- **`cargo test`:** 83 başarısızlık (d4: 92). d4'ün 10 yeni başarısızlığı düzeldi. 1 yeni: `group51_vacuum_ast_into_modes_errors_and_rowid_semantics`. Test, `VACUUM into;` için eski C'nin "unknown database into" iletisini bekliyordu; trunk C ve artık Rust "near \";\": syntax error" veriyor. Test güncellendi.
- **Ders:** tam denetim sırasında aynı makinede başka derleme ya da koşu yapılmamalı; süre karşılaştırması bozuluyor.

## d6 (2026-12-03; UTF-16 makinede, küçük pragmalar, sayaç düzeltmeleri)

- **Tcl:** C ile tam eşit dosya 819 (d5: 818; d5'in tek farkı yükten gelen `aggorderby` zaman aşımıydı). d4'e göre yavaşlayan dosya yok (bu denetim sırasında makinede başka iş koşmadı).
- **`cargo test`:** 83 başarısızlık (d5: 83). `group51_vacuum_*` düzeldi. Yeni çıkan `group65_bea52d9_create_index_off_on_utf16_and_engine_parity`, UTF-16'nın motorda kalacağını varsayıyordu; beklenti güncellendi. VM adımı ve geri çağrı sayaçları C ile aynı.

## d7 (2026-12-03; koşucunun lappend'i, sqlite_stat1 anlık görüntüsü, REINDEX, artımlı BLOB geçersiz kılma ve rtreecheck makinede)

- **Tcl:** C ile tam eşit dosya 819 (d6 ile aynı). Toplam süre 22514 → 20814 sn (`lappend`). Dört dosya yavaş göründü (avtrans, backup, corrupt, e_walauto). Yan yana ölçümde d6 ve d7 ikilileri aynı sürede (107/108, 47/47, 54/55, 72/73 sn); fark koşu sırasındaki yükten.
- **`cargo test`:** 87 başarısızlık. 5 yeni `group64_registered_binary_*reindex*`: REINDEX makineye geçince uygulamanın değiştirdiği yerleşik collation'la sıralama farkı (Y-01). Denetimden sonra REINDEX bu durumda motorda bırakıldı; 5'i de geçiyor. Kalan 4 group64 başarısızlığı d6'dan beri var.

## d8 (2026-12-03; ALTER portunun 1–3. adımları, opcode ve fonksiyon tabloları trunk'tan, 5b4d5ed / d85e405 / c1bf336 / 40fed3d)

- **Tcl:** C ile tam eşit dosya 819 (d7 ile aynı). fuzz4 artık koşuyor (9/9; C'de bu dosya boş).
  - Toplam süre 20819 → 19721 sn. Yavaşlayan dosya yok.
  - Denetim sırasında ayrı worktree'de `nice -n 19`, `-j 4` derleme ve 3 paralel koşu yapıldı; zaman aşımı olmadı.
  - Bu denetimde ALTER hâlâ motordaydı ("not routed: AlterTable", 68 dosya).
- **`cargo test`:** 84 başarısızlık (d7: 87).
  - Kapananlar: 5 `group64_registered_binary_*reindex*` (d7'den sonraki düzeltme).
  - Yeni 1: `src/lib.rs - libversion` doctest'i hâlâ "3.54.1" bekliyordu; sürüm 3.55.0. Beklenti güncellendi.
  - Yeni 2: `group65_rename_column_reparses_partial_indexes_with_temp_binding`. Beklentileri 3.54.1'e aitti: trunk C, beş durumun hepsinde ALTER'ı hatasız yapıyor. ALTER makineye geçince Rust da aynı sonucu veriyor; beklentiler C trunk'a göre güncellendi (`alter-trunk` dalı).

## d9 (2026-12-03, `dc9f7f4`; ALTER makinede, pragma tabloları C yolunda, OP_SqlExec P1&1, 4acc047, şema önde kalması, minWriteFileFormat)

- **Tcl:** C ile tam eşit dosya 827 (d8: 819).
  - Yeni eşitlenenler: alter3, altercol, altercons, altercons3, alterdropcol3, altertab3, altertrig, corruptE.
  - İlerleyenler: intreal 55 → 56/62, strict1 71 → 73/74.
  - Kötüleşen yok. corruptC'nin alt test sayısı rastgele kısmından dolayı her koşuda değişiyor; başarısız alt test 2'den 1'e indi.
- **Motora düşen deyim:** 2101 → 925.
  - Kalkanlar: "not routed: AlterTable" (1069 deyim, 68 dosya) ve "fallback: opcode SqlExec" (130 deyim, 26 dosya).
  - En büyük kalanlar: yetkilendirici (259 deyim, 14 dosya) ve hata senaryolarındaki "not routed" SELECT/INSERT/UPDATE/DELETE.
  - Ayrıntı: `target/c-ref-runs/d9-routes.md`.
- **Süre:** dosya sürelerinin toplamı 19721 → 21304 sn, duvar saati 4576 sn. Karşılaştırılamaz: denetimin büyük kısmında makinede başka bir projenin yaklaşık 49 çekirdeklik işi koştu (yük ortalaması 65). Zaman aşımı olmadı.
- **`cargo test`:** 80 başarısızlık (d8: 84); yeni yok.
  - Kapananlar: altertrig, `c_align_h3_tests::alter_rename_table_and_column_1024`, `group65_rename_column_reparses_partial_indexes_with_temp_binding`, `step4a_reference_tcl_suites_altertrig_alterdropcol_and_attach4`.
- **Ham sonuçlar:** `target/c-ref-runs/d9/`, `d9.tsv`, `d9-routes.md`, `d9-cargo-test.log`; ikililer `target/c-ref-runs/bin/d9/`.
- **d9'dan sonra** (`c01-ic-ice` dalında yapıldı, sonra `tek-c-yolu`'ya alındı):
  - check_type (4cbb779), VRename (40f62fa), fts5 4259cf5 (c624cc8), mTrace (514dfd5), PRAGMA optimize (964a419), bbe31d3 (7eacecc).
  - Bu adımlarda ayrıca: fts5alter, busy ve securedel2 C ile tam eşit oldu; strict1 74/74.

## d10 (2026-12-03, `caa6273`; F1.6 yetkilendirici, VRename, check_type, PRAGMA optimize, mTrace, bbe31d3, fts5 4259cf5)

- **Tcl:** C ile tam eşit dosya 833 (d9: 827).
  - Yeni eşitlenenler: fts5alter, auth, auth3, busy, securedel2, strict1.
  - İlerleyen: auth2 10 → 12/14. Kalan iki fark P-01'e bağlı.
  - Kötüleşen yok.
- **Motora düşen deyim:** 925 → 658.
  - Kalkanlar: "fallback: authorizer" (259), "opcode VRename" (18), "sqlite_check_type" (8), "ALTER TABLE RENAME of a virtual table without a connection" (8).
  - "not routed: Select" 237 → 263. Artışın hepsi thread3'ten geliyor; oradaki sayı iş parçacığı zamanlamasına bağlı.
- **Süre:** dosya sürelerinin toplamı 21304 → 21052 sn, duvar saati 4526 sn.
- **`cargo test`:** 57 başarısızlık (d9: 80); yeni yok.
  - Kapanan 23 test, dosya baytlarını C ile karşılaştıran c_align testleri (bbe31d3'ün `editPage` düzeltmesi).
- **Ham sonuçlar:** `target/c-ref-runs/d10/`, `d10.tsv`, `d10-routes.md`, `d10-cargo-test.log`; ikililer `target/c-ref-runs/bin/d10/`.
- **d10'dan sonra:** 48cbbb8 (yetkilendiricili ATTACH/DETACH), cdf125e (yetkilendiricili PRAGMA), 89f2991 (iç içe trace/profile), 492b6a2 (AnalysisLoad'ın stat1 SELECT'i).

## d11 (2026-12-03, `0437077`; LIKE trunk portları 8693e4b, AtoF "Inf" 0207ac0, yetkilendiricili ATTACH/DETACH ve PRAGMA, iç içe trace, AnalysisLoad)

- **Tcl:** C ile tam eşit dosya 834 (d10: 833). Yeni eşitlenen: like4. Kötüleşen yok.
- **Motora düşen deyim:** 658 → 632.
- **Süre:** dosya sürelerinin toplamı 21052 → 20017 sn, duvar saati 4238 sn.
- **CLI betikleri (yeni ölçüt, K-06):** `tools/c-ref/run-sql.sh`; sonuç `target/c-ref-runs/d11-sql.tsv`. Bu commit'te F2.5 henüz yoktu.
- **`cargo test`:** 58 başarısızlık (d10: 57). Yeni: `test_p1a_c_sqlite_3541_equivalence_edge_cases` (3.54.1 beklentisi; AtoF'un "Inf" okuması, Y-06).
- **Ham sonuçlar:** `target/c-ref-runs/d11/`, `d11.tsv`, `d11-routes.md`, `d11-cargo-test.log`; ikililer `target/c-ref-runs/bin/d11/`.
- **d11'den sonra (c01-ic-ice):** fkey.c (d363875), insert/update/delete (98a5ccf), 83a2765 (85fbec4), dbad999 (9189dac), gencol (4fb6b95), regexp (33b5c73), decimal (f5263c1), F2.5 kabuk (1cd2dad…3374f95), date.c portu (34e6193), C-42 panikleri.

## d12 (2026-12-03, `722c899`; fkey.c, DML, date.c, F2.5 kabuk, C-42 panikleri, regexp/decimal/totype, 64 bit optimizasyon maskesi, SQLITE_LIMIT_CTES)

- **Tcl:** C ile tam eşit dosya 846 (d11: 834). Yeni eşitlenenler: date, decimal, fkey8, func4, intreal, nan, qrf01, regexp1, regexp2, shell2, shell5, shellA. Kötüleşen yok.
- **Motora düşen deyim:** 632 → 640. Artışın tamamı thread3.test'te ("not routed: Select" 143 → 151); çok iş parçacıklı test olduğu için sayı koşudan koşuya değişiyor.
- **Süre:** dosya sürelerinin toplamı 19992 → 18948 sn, duvar saati 4137 sn.
- **CLI betikleri:** `target/c-ref-runs/d12-sql.tsv`. Sonradan (c01-ic-ice `8902440`): misc002 0, misc005 0, misc001 6, misc003 15, misc004 51 hata; C ile koşulan test sayısı farkı eksik özelliklerden (bytecode vtab, FTS3/4, zipfile, percentile; `configure-cli` profili).
- **`cargo test`:** 79 başarısızlık (d11: 58). 23 yeninin 20'si d12'den sonra commit edilen trunk beklentileriyle kapandı (e4c5d82, a4208ba, 4781475, Y-06). Kalan üçü HEAD'de: `dot_limit` geçiyor; `abort_without_statement_journal…` (trunk 52acf77) ve `m3_xfer_insert_select_on_the_machine` (trunk fkey.c) beklentileri C trunk çıktısına göre güncellendi (8902440).
- **Ham sonuçlar:** `target/c-ref-runs/d12/`, `d12.tsv`, `d12-routes.md`, `d12-cargo-test.log`; ikililer `target/c-ref-runs/bin/d12/`.
- **d12'den sonra (c01-ic-ice):** where.c/wherecode.c planlayıcı farkı (52 check-in; 8c427bf, 3af34a3, 2a5e2a7), C-36/37/39/41 kapanışları, pragma integrity_check, dbstat, base64, R-Tree, `.filectrl`, e034ece, c30e731, 705b52b, a1d660d ve diğerleri (`git log 722c899..8902440`).

## d13 (2026-12-03, `8e0bd1f`; where.c/wherecode.c planlayıcı farkı 52 check-in, pragma integrity_check, dbstat, base64, R-Tree, `.filectrl`, upsert, window, sum ve diğer trunk farkları)

- **Tcl:** C ile tam eşit dosya 861 (d12: 846). Yeni eşitlenenler: autoindex1, basexx1, collate4, date2, fts5plan, in, index6, indexedby, nulls1, orderbyB, rowvalue9, stat, where9, with1, with2. Kötüleşen yok.
- **Motora düşen deyim:** 640 → 653.
- **Süre:** dosya sürelerinin toplamı 18948 → 18943 sn, duvar saati 4144 sn.
- **CLI betikleri:** `d13-sql.tsv`. misc002 ve misc005 hatasız; misc001 7, misc003 15, misc004 51 hata. d13'ten sonra f25'te misc003 3, misc004 29 hataya indi.
- **`cargo test`:** 72 başarısızlık (d12: 79). 24'ü d12'ye göre düzeldi, 17'si yeni:
  - 13'ü 3.54.1 beklentisi taşıyordu; trunk kabuğuyla karşılaştırılıp güncellendi (b402388).
  - Biri, bileşik PK'lı WITHOUT ROWID sanal tablo testi, eski motorun uydurduğu bir davranıştı; sqlite3_declare_vtab denetimi port edildi (8ac29d4).
  - date2/index6/with1, `tests/sqlite_test/*.rs` içindeki 3.54.1 kopyalarından (Y-07).
- **Ham sonuçlar:** `target/c-ref-runs/d13/`, `d13.tsv`, `d13-routes.md`, `d13-cargo-test.log`; ikililer `target/c-ref-runs/bin/d13/`.

## d14 (2026-12-03, `f34906a`; json.c portu C-45, RETURNING, push-down kısıtı 13, pager d8ab154/63f025a/f282fbf, fts5vocab, upsert, IgnorableOrderby, declare_vtab, TOOBIG öncesi)

- **Tcl:** C ile tam eşit dosya 864 (d13: 861). Yeni eşitlenenler: fts5vocab3, json502, mjournal. Kötüleşen yok.
- **Motora düşen deyim:** 653 → 670. Artışın tamamı "not routed: Select"te (274 → 291).
- **Süre:** dosya sürelerinin toplamı 21271 sn, duvar saati 4546 sn. d13'ten yüksek, çünkü aynı anda ne1 koştu.
- **CLI betikleri:** misc001 6, misc003 1, misc004 20 hata; misc002/misc005 hatasız.
- **`cargo test`:** 59 başarısızlık (d13: 72). 3 yeni: fts5vocab plan testi, fts5 tombstone testi (ikisi trunk e7dfb3c) ve süper-günlük çökme matrisi (trunk d8ab154). Üçünün beklentisi trunk C'ye göre güncellendi (1d7ea86).

## ne1 — motor kapalı ölçüm (2026-12-03, `c3a0db0`, `SQLITERS_NO_ENGINE=1`)

Kullanıcı önerisi: eski motor kalkarsa C portundaki her eksik ilk denemede hata verir. Bu koşuda motorda çalışan her adım "engine fallback: <neden>" hatasıyla bitti.

- **Bağımlılık:** C ile tam eşit dosya 864 → 802. 62 dosya bugün motora bağımlı; 81 dosyada en az bir düşüş var.
- **Nedenler** (deyim / dosya):
  - lock_status 91/15 (port edildi, 51e018e);
  - not routed: Select 47/19, Insert 36/21, Update 15/5, Delete 3/1, CreateTable 4/4. Kilit, attach, wal ve bozuk veritabanı testlerinde toplanıyor;
  - Pragma data_version 20/2, table_info 18/4, index_xinfo 6/2, quick_check 4/1, auto_vacuum 3/2, integrity_check 2/2 ve tekil pragmalar;
  - UTF-16 + uygulama collation'ı 17/4 (Y-01);
  - bağlanamayan sanal tablo 10/6, imposter 9/5 (C-30), silinmiş sqlite_stat1 satırları 7/4, bozuk sqlite_sequence 5/2, Explain 4/1, şema metni yüklenemeyen nesne 2/2, DETACH 1.
- **Sayılmayanlar:** iç kullanımlar bu sayaçta yok: modüllerin gölge tablo G/Ç'si (`shadow_*_direct`), CREATE VIRTUAL TABLE'ın xCreate yolu, VACUUM'un yeniden kurulumu, adım yolundaki `try_fast_*` kısayolları.
- **Ham sonuçlar:** `target/c-ref-runs/ne1/`, `ne1.tsv`, `ne1-routes.md`.

## d15 (2026-12-03, `419f5c1`; json/recover/dbdata, dbpage-vtab feature, lock_status, okuma işlemini makinenin açması, "pre-vm" sayımı)

- **Tcl:** C ile tam eşit dosya 875 (d14: 864). Yeni eşitlenenler: fts5limits, dbdata ve recover* (recoverbuild, recoverclobber, recovercorrupt, recovercorrupt3, recovercorrupt4, recoverpgsz, recoverrowid, recoverslowidx, recoversql). Kötüleşen yok.
- **Motora düşen deyim:** 670 → 94. Düşüşün çoğu, VM'den önceki kilit/işlem hatalarının artık motor sayılmaması ve okuma işlemini makinenin kendisinin açması (419f5c1).
- **Süre:** dosya sürelerinin toplamı 19674 sn (d14: 21270), duvar saati 4152 sn.
- **CLI betikleri:** misc001 3, misc003 1, misc004 12 hata (d14: 6, 1, 20); if.sql 3 hata (d14 ile aynı); misc002/misc005 hatasız.
- **`cargo test`:** 56 başarısızlık (d14: 59). 3 yeni, üçü de `cargo test --workspace`'in feature birleşmesinden (kabuğun açtığı `dbpage-vtab`, tcltest'in açtığı `test-diagnostics`); testler derlemenin C karşılığına bağlandı (05b5f92).
- **Ham sonuçlar:** `target/c-ref-runs/d15/`, `d15.tsv`, `d15-routes.md`, `d15-cargo-test.log`; ikililer `target/c-ref-runs/bin/d15/`.

## ne2 — motor kapalı ölçüm (2026-12-03, `419f5c1`, `SQLITERS_NO_ENGINE=1`)

- **Bağımlılık:** C ile tam eşit dosya 855 (ne1: 802; d15 normal: 875). 20 dosya motora bağlı.
- **Nedenler** (deyim): UTF-16 + uygulama collation'ı 17, bağlanamayan sanal tablo 10, imposter 9, silinmiş sqlite_stat1 satırları 7, bozuk sqlite_sequence 5, Explain 4, şema metni yüklenemeyen nesne 2, temp_store/table_list/DETACH birer.
- **Sonra kapananlar** (419f5c1 sonrası, dosya dosya C ve motor kapalı koşularla doğrulandı): UTF-16 collation (fb0a577), sanal tablo bağlama (8d75c74), imposter C-30 (4c7dbd5), sqlite_sequence (df4af25), yeniden hazırlama ve V1 SQLITE_SCHEMA sayımı (696b734, e4dbd85). auth ve pragma da motor kapalıyken tam. Motora bağlı kalan 4 dosya (analyze, analyzeC, existsexpr2, pragma4) ile şema metni düşüşü P-01'e (kalıcı şema) bağlı.
- **Ham sonuçlar:** `target/c-ref-runs/ne2/`, `ne2.tsv`.

## d16 (2026-12-04, `fdca98e`; UTF-16 collation, sanal tablo bağlama, C-30, sqlite_sequence, modül SQL'inin ilk adımı)

- **Tcl:** C ile tam eşit dosya 876 (d15: 875). Yeni eşitlenen: fts5vocab. Kötüleşen yok.
- **Motora düşen deyim:** sayılan deyim düşüşleri 94 → 13 (silinmiş sqlite_stat1 satırları 5, yüklenemeyen şema metni 6, Explain 1, table_list 1; hepsi P-01'e bağlı). Bu denetimden itibaren modüllerin motorda kalan SQL'i de sayılıyor ("module sql: <tür>", 9187 deyim): CREATE TABLE 7633, PRAGMA 925, DROP TABLE 522, ALTER TABLE 74, SELECT 33. CREATE/DROP/ALTER ve şema okuyan pragmalar ee281b5'te makineye geçti (bu denetimden sonra).
- **Süre:** dosya sürelerinin toplamı 19285 sn (d15: 19674), duvar saati 4072 sn.
- **CLI betikleri:** d15 ile aynı (misc001 3, misc003 1, misc004 12, if.sql 3 hata).
- **`cargo test`:** 52 başarısızlık (d15: 56). Yeni yok; düzelenler: collation v2 yıkıcı sırası (fb0a577) ve feature birleşmesine bağlanan üç test (05b5f92).
- **Ham sonuçlar:** `target/c-ref-runs/d16/`, `d16.tsv`, `d16-routes.md`, `d16-cargo-test.log`; ikililer `target/c-ref-runs/bin/d16/`.

## ne3 — motor kapalı ölçüm (2026-12-04, `fdca98e`, `SQLITERS_NO_ENGINE=1`)

- **Bağımlılık:** C ile tam eşit dosya 872 (ne2: 855; d16 normal: 876). Motora bağlı 4 dosya: analyze, analyzeC, existsexpr2 (silinmiş sqlite_stat1 satırları) ve pragma4 (`table_list`). Düşüş görülen 7 dosya.
- **Nedenler** (deyim): silinmiş stat1 satırları 7, Explain 4 (aynı neden), yüklenemeyen şema metni 2, table_list 1. Modül SQL'i bu sayaca girmiyor (ayrıca "module sql: <tür>").
- **Sonra:** P-01 (üretecin kalıcı şeması) dördünü de kapattı. P-01'in tam koşusu p01c (`target/c-ref-runs/p01c.tsv`): 877 dosya C ile tam eşit (d16: 876; kazanılan trustschema1, kaybedilen yok), `cargo test` 52 başarısızlık (yeni yok), dosya sürelerinin toplamı 19285 → 18243 sn (table 116 → 44, e_fkey 394 → 122). Sayılan deyim düşüşü yalnız gencol1-15.20 ve corruptC'deki "yüklenemeyen şema metni".
- **Ham sonuçlar:** `target/c-ref-runs/ne3/`, `ne3.tsv`.

## d17 (2026-12-04, `b64ec33`; P-01, F1.2 yazma ve SELECT, modül SQL'i makinede, SQLITE_SCHEMA'da modül deyiminin yeniden hazırlanması)

- **Tcl:** C ile tam eşit dosya 877 (d16: 876). p01c ve f12b ile dosya dosya aynı; tek fark ctime 71 → 70 alt test: d17'nin tclsuite'i tek başına derlendiği için `ENABLE_DBPAGE_VTAB`'sız kaldı (feature birleşmesi, 09a0437 ile düzeldi).
- **Motora düşen deyim:** sayılan 9 (yüklenemeyen şema metni, corruptC ve gencol1-15.20; 7cea26d ile kalktı). Modül SQL'i 9187 → 3 (`PRAGMA` dbdata'da).
- **Süre:** dosya sürelerinin toplamı 19413 sn (f12b: 17458). Koşu boyunca makinede başka bir projenin süreci ~50 çekirdek kullandı (yük 63); süreler karşılaştırılamaz.
- **CLI betikleri:** d16 ile aynı.
- **`cargo test`:** 52 başarısızlık, f12b ile aynı liste.
- **Ham sonuçlar:** `target/c-ref-runs/d17/`, `d17.tsv`, `d17-routes.md`, `d17-cargo-test.log`; ikililer `target/c-ref-runs/bin/d17/`.

## ne4 — motor kapalı ölçüm (2026-12-04, `b64ec33`, `SQLITERS_NO_ENGINE=1`)

- **Bağımlılık:** C ile tam eşit dosya 877, d17 ile dosya dosya aynı (ne3: 872). Motor düşüşü görülen tek dosya gencol1 (7cea26d ile kalktı). Sayılan adımlar bakımından motor artık hiçbir dosyanın sonucunu belirlemiyor.
- **Sayılmayanlar:** motorun derleyicisi hazırlamada hâlâ koşuyordu (PRAGMA, EXPLAIN, ATTACH/DETACH, VACUUM ve yeniden hazırlama; c3ecfff, 3940305 ile kalktı). Ondan sonra `SQLITERS_NO_ENGINE` derleyiciye ulaşan hazırlamayı da hata sayıyor (70852d0): sonraki motor kapalı koşu derleyicinin silinmesinin neyi kıracağını gösterir.
- **Ham sonuçlar:** `target/c-ref-runs/ne4/`, `ne4.tsv`.

## ne5 — motor kapalı ölçüm, derleyici de kapalı (2026-12-04, `5d4868c`, `SQLITERS_NO_ENGINE=1`)

- **Ne ölçüldü:** motorun yürütücüsüne ek olarak motorun derleyicisine (`compile_parsed_stmt`) ulaşan her hazırlama da hata (70852d0). Derleyici ve eski VM silinirse neyin kırılacağını gösterir.
- **Bağımlılık:** C ile tam eşit dosya 877 (d17: 877; gencol1 kazanıldı, 7cea26d). Derleyiciye ulaşan yalnız 2 deyim: altertab-25.2 (`ALTER TABLE json_each ...`) ve stat-9.1 (`DROP TABLE nosuchdb.dbstat`). İkisinde de üreteç eponim tabloyu bağlayamadı (hazırlama döngüsü hatayla biten hazırlamayı yeniden denemiyordu); bütün dosyaların sonucunu motorun derleyicisi bu iki alt test dışında belirlemiyor.
- **Motorda koşan modül deyimi:** 3 (`PRAGMA page_count`, dbdata; 4de8a05 ile kalktı).
- **Ham sonuçlar:** `target/c-ref-runs/ne5/`, `ne5.tsv`, `ne5-routes.md`; ikililer `target/c-ref-runs/bin/ne5/`.

## d18 (2026-12-04, `f43aeec`; motorun derleyicisi, eski VM, fast_read, makine anahtarı ve deyim yürütücüsü silindi)

- **Tcl:** C ile tam eşit dosya 878 (d17: 877; gencol1). del1 ve del2 ile dosya dosya aynı. Sayılan motor düşüşü yok: motorun derleyicisi ve yürütücüsü yok, C'nin programı olmayan deyim "not ported" hatası veriyor; tam koşuda böyle bir hata çıkmadı.
- **Süre:** dosya sürelerinin toplamı 17716 sn (d17: 19413, o koşuda makine başka bir projeyle yüklüydü; del1: 17509).
- **CLI betikleri:** misc002 2 hata (yeni): `pragma_journal_mode('temp')` gibi pragma tabloları iç SQL'i (`PRAGMA temp.journal_mode`) makinede koşamadı, motor da yoktu. Düzeltme: modülün değersiz pragmaları da makinede (bu kaydın commit'i).
- **`cargo test`:** 55 başarısızlık. d17'ye göre 9 yeni: hepsi hata dönen collation geri çağrısı bekliyor (Y-01; C'de `xCmp` hata dönemez). 6 test kapandı/silindi (eski VM'i inceleyen 4 test silindi; `int_kernel` testi silindi; `main_check_pragma_resolves_double_quoted_table_name` düzeldi).
- **Silinen kod:** d17'den bu yana ~45 bin satır (engine.rs 66 → 35 bin, compiler.rs 10.5 → 4.8 bin, fast_read.rs ve alter_cons.rs tamamen, driver.rs 3.4 → 0.35 bin).
- **Ham sonuçlar:** `target/c-ref-runs/d18/`, `d18.tsv`, `d18-routes.md`, `d18-cargo-test.log`; ikililer `target/c-ref-runs/bin/d18/`.

## d19 (2026-12-05, `9c4a881`; testfixture hattının 1. turu)

- **Tcl:** C ile tam eşit dosya 887 (rd2: 878). Yeni eşit: journal2, shmlock, e_select2, tempdb2, speed3, speed1p, indexexpr2, prefixes, closure01 …; gerileme yok (önceki script hataları ilerledi: pager1 1027 → 1357).
- **`cargo test`:** 69; iki yeni = Y-11 (crate grafiği, caa8216 ile kapandı).
- **Süre:** 24728 sn (iki ajan aynı anda derliyordu; karşılaştırılamaz).

## d20 (2026-12-05, `d94f3cd`; motor 1. tur, bellek bütçesi 1. dilim, testfixture 2. tur birleşik)

- **Tcl:** C ile tam eşit dosya 900 (d19: 887); C eşitliğini kaybeden yok. Yeni eşit: memsubsys1/2, pcache2, shrink, softheap1, malloc4, multiplex2/4, delete_db, csv01, vacuummem, speed1, speed2.
- **Hata benzetimi:** 105 dosyada alt test sayısı arttı; `do_faultsim_test` artık gerçekten koşuyor (pagerfault 192 → 1367, C 31079). İlk kez koşan gövdeler açık gösterdi: walfault (Y-10), walvfs (gerileme, bellek hattında), fts5fault6, sortfault, dbpagefault, swarmvtabfault, returningfault.
- **Sınıflar** (`report.py classify`): eşit 1065, bilinçli sapma 81 (bu birleşimde henüz "geçici" durumu yoktu; 29ffa53 ile "fark (kapsam eksik)" sayılır), fark 397.
- **`cargo test`:** 102 (d19: 69). 33 yeni, hepsi gömülü `sqlite_test_suite` betikleri, "out of memory": bellek bütçesinin süreç düzeyi durumu (hata enjeksiyonu, heap sınırı) aynı süreçte paralel koşan betiklere sızıyor. Bellek hattına öncelikli iş olarak verildi.
- **CLI betikleri:** d19 ile aynı.
- **Ham sonuçlar:** `target/c-ref-runs/d20/`, `d20.tsv`, `d20-classes.txt`, `d20-cargo-test.log`; ikililer `target/c-ref-runs/bin/d20/`.

## d21 (2026-12-05, `cde4ab7`; motor 2. tur, bellek 2.–3. tur, testfixture 3. tur birleşik)

- **Tcl:** C ile tam eşit dosya 898 (d20: 900). İki kayıp gerçek gerileme değil:
  - pcache2: 1.4, kalıcı `bellek-bayt` kaydı (BtShared.pTmpSpace yuvası; FG.4'te yeniden değerlendirilecek). Sınıf raporunda "bilinçli sapma (tanıma uyuyor)" olarak görünüyor.
  - fts5aj: zaman aşımı (1500 sn). Tek başına d20 ikilisiyle 296 sn, d21 ikilisiyle 279 sn; denetimdeki makine yüküyle sınırı aşıyor. C 48 sn: F7.5 (modül deyimlerinin maliyeti).
- 58 dosyada alt test sayısı arttı. tkt-9d68c883 99 → 95: Y-10, 26938e3 ile kapandı (101/101; d22'de görünecek).
- **Sınıflar:** eşit 1064; bilinçli sapma (tanıma uyuyor) 1; fark (kapsam eksik, geçici kayıt) 81; fark 397.
- **`cargo test`:** 67 (d19: 69). Yeni başarısızlık yok; d20'deki 33 betik sızıntısı 3f5cd52 ile gitti. Y-11 ile iki kapı testi düzeldi.
- **CLI betikleri:** d20 ile aynı.
- **Süre:** Tcl 5354 sn, cargo 560 sn. İki ajan aynı anda derleme ve koşu yaptı.

## d22 (2026-12-05, `3bdde53`; motor 3.–4. tur, testfixture 4. tur, FTS3 1.–2. tur birleşik)

- **Tcl:** C ile tam eşit dosya 948 (d21: 898, +50; 37'si FTS3/FTS4), kayıp yok. Diğer yeni eşitler: fts5aj, fts5vocab2, altertab, extension01, fuzzer1/2, quota2, insert2, orderby7, schema4, shadowname, tkt-9d68c883 (Y-10), values, vtabdrop.
- **Alt testi azalan 3 dosya:**
  - vacuum3 3043 → 2962: C'ye yaklaşma. G/Ç hatası döngüsü 58 fazladan 23 eksiğe indi (Y-14).
  - vtab2: FTS3 ile açılan 5.x testleri.
  - trace2: FTS3 iç deyim izi.
  Mevcut alt testlerde kayıp yok.
- **Sınıflar:** eşit 1113; bilinçli sapma 1; fark (kapsam eksik, geçici) 81; fark 348.
- **`cargo test`:** 82 (d21: 67). 15 yeni:
  - FTS3 hiçbir Cargo feature'ına bağlı değil, her derlemede kayıtlı. `pragma function_list`/`module_list` C'nin FTS3'süz derlemelerinden (`default`, `cli-ref`) farklı; yetenek ve manifest kapıları da bu yüzden düşüyor. FTS3 hattına verildi.
  - `VACUUM aux INTO` sonrası `DETACH aux` "database aux is locked" veriyor (C'de çalışıyor). Gerçek gerileme; motor hattına verildi.
  - group51'in beklediği "output file already exists" C'nin iletisi değil; C "file is not a database" veriyor, test düzeltilecek.
  - bulgu_y1: VACUUM'daki G/Ç hatasından sonra günlük durumu; C ile karşılaştırılacak.
- **CLI betikleri:** misc005'in `.if capable('fts4')` bloğu FTS4 her derlemede açık olduğu için koşuyor; 810 ve 830 FTS3 bozuk kayıt farkları. misc002/misc004'te koşan test sayısı arttı, hata sayısı aynı.
- **Süre:** Tcl 5279 sn, cargo 544 sn.

## d23 (2026-12-05, `4f2b456`; motor 6. tur (engine.rs silindi), F2.3 depolama farkları (`btree-esit` 2. tur), FTS3 3.–4. tur birleşik)

- **Tcl:** C ile tam eşit dosya 990 (d22: 948, +42). Durumu iyileşen 59 dosya.
- **Kötüleşen görünen 5 dosya:**
  - **like3, gerçek fark (gerileme değil, açığa çıkan hata):** 215/215 → 207/215 (like3-8.utf8.{3,4,7,8}.{5,7}).
    - Tcl düzeneği artık geçersiz UTF-8 metni C gibi ham baytlarla geri bağlıyor: `hex($x)` = `FFBFBF25`, C ile aynı. d22'de U+FFFD'ye çeviriyordu ve LIKE tesadüfen eşleşiyordu.
    - Port'un LIKE'ı geçersiz UTF-8'i C'nin `sqlite3Utf8Read`'inden farklı çözüyor: C `FF BF BF`'yi tek karakter (U+0FFF) okur.
    - Uzantı hattına (U2) verildi.
  - **fts5aj:** zaman aşımı. Yükten: d23 ikilisiyle tek başına 52/52, 290 sn (yük ~14; d21'de 279 sn). Debug ikilide sınıra yakın; modül deyimlerinin maliyeti F7.5'te.
  - **fts5corrupt3 ve corruptC:** başarısız alt test sayısı aynı (8 ve 1), toplam değişti.
  - **fts4content:** sonuçsuzdan 127/136'ya çıktı.
- **Sınıflar:** eşit 1155 (d22: 1113); bilinçli sapma 1; fark (kapsam eksik, geçici) 81; fark 306 (d22: 348).
- **`cargo test`:** 69 (d22: 82). 14 düzeldi (FTS3 feature'ları, DETACH kilidi, group51, bulgu_y1 …).
  - Tek yeni başarısızlık `blob_trigger_expiry_table_clear_vacuum_detach_and_drop_table`. Testin beklentisi C trunk'a aykırı. Testfixture ile doğrulandı: salt okunur blob ROLLBACK sonrası satırı yeniden bulup okur (b4b5ba2, vdbeblob.c `blobReadWriteRetry`); ABORT yalnız yazılabilir blobda çıkar. Test düzeltmesi motor hattına (A8) verildi.
- **CLI betikleri:**
  - misc005 artık hatasız (FTS3/FTS4 feature'a bağlandı; `.if capable('fts4')` bloğu C'deki gibi atlanıyor).
  - misc004'te hata 12 → 11.
  - misc002/misc004'te koşan test sayısı azaldı (233, 203).
- **Süre:** Tcl 6420 sn (yük altında), cargo 550 sn.

### d23 sonrası birleştirme doğrulamaları (2026-12-05)

- **koord-m1** (`e2cf44e`: A7 `f25-kabuk` 6. tur + U1 `uzanti` 1. tur), 381 dosya:
  - Kapsam: vacuum, backup, fts3/4/5, rtree, select, sort, orderby, window, capi3, schema, like, func, dbstat, incrblob, reprepare, pager1, savepoint, trans.
  - d23'e göre kötüleşen yok, 7 iyileşme. Eşitlenenler: fts5corrupt7, fts5corrupt9, fts5corruptB, fts5secure, fts5secure8. fts5corrupt5 36/38, fts5corruptC 25/26.
- **koord-m2** (`7b21ddc`: + A8), 106 dosya:
  - Kapsam: capi2/3, reprepare, schema, misuse, e_createtable, expr, e_expr, date, explain, eqp, tkt-*, trigger, fts3comp1, fts4content.
  - Kötüleşen yok. fts3comp1 34/34 (C ile eşit), fts4content 129/136.
  - `cargo test --test prepare_v3_flags --test phase6_backup_and_blob` yeşil.

## d24 (2026-12-05, `461d56e`; A7, U1, A8, U2, A9 birleşik)

- **Tcl:** C ile tam eşit dosya 999 (d23: 990, +9).
  - Yeni eşitler: fts5corrupt7, fts5corrupt9, fts5corruptB, fts5corruptC, fts5secure, fts5secure8, alter4, fts3comp1, like3, fts5aj.
  - İyileşen: fts5corrupt5 36/38, fts4content 129/136.
- **Kötüleşen görünen 2 dosya, ikisi de gerileme değil:**
  - **fts5corrupt3:** 2013 → 2009/2021.
    - Yeni düşen 6 alt test (35.1, 59.1, 70.1, 70.2, 74.1, 75.1) C referansında da aynı hata metinleriyle düşüyor (taban-c). Port artık C'nin kodu gibi davranıyor (Y-24).
    - Kalan port'a özgü farklar Y-26'da.
  - **fts4merge:** zaman aşımı. Yükten: d24 ikilisiyle tek başına 820/820, 184 sn.
    - Koşu sırasında başka bir projenin (`cebir`) süreci 56 çekirdeğin ~47'sini kullanıyordu (yük ~49).
- **Sınıflar:** eşit 1164 (d23: 1155); bilinçli sapma 1; fark (kapsam eksik, geçici) 81; fark 297 (d23: 306).
- **`cargo test`:** 63 (d23: 69).
  - Yeni başarısızlık yok. `src/lib.rs - libversion` aynı doctest; satır numarası 90'dan 91'e kaydı.
- **CLI betikleri:** d23 ile aynı.
- **Süre:** Tcl 6235 sn, cargo 641 sn.
- **Not:** bu denetim C referansı `5af112c` (2026-12-01) ile yapıldı. GitHub `master`'da 85 yeni commit var. Bundan sonra referans her tam denetimden önce güncellenecek (AGENTS.md, 2026-12-05).

### d24 sonrası birleştirme doğrulaması (koord-m3, `ef23562`: A10 + P3 + S1)

- **Tcl, 278 dosya** (insert, delete, update, trigger, hook, incrblob, corrupt, fts5corrupt, auth, pragma, bind, capi, with, upsert, returning, without_rowid, fkey, blob, schema, alter, e_*, tkt-*, join, select):
  - İyileşenler: auth2 14/14, hook2 34/34 (önce koşmuyordu), hook 102/107, incrblob3 72/73, zeroblob 77/81, fts5corrupt3 2012/2021.
  - Kötüleşen görünenler, preupdate hook'la yeni koşan alt testler:
    - bind2-1.2: Y-13;
    - incrblob4: 13/13 → 22/25; 3 alt test Tcl kanalında yazma tamponu olmadığı için düşüyor.
- **`cargo test`:** 68 (d24: 63). 5 yeni başarısızlık, Y-28:
  - 1 gerçek gerileme: salt okunur blob açıkken ALTER kilitli;
  - 3 group65_minmax yeniden hazırlama testi;
  - 1 eski EXPLAIN beklentisi.

### Referans güncellemesi ve R1 birleştirme doğrulaması (koord-m5, `3f05f71`, 2026-12-05)

- **C referansı:** `5af112c8` → `9118365b` (GitHub `master`, 2026-12-05 11:40 UTC). Yeni C tabanı `taban-c`: 1543 dosya (pass 1366, empty 165, no-result 10, fail 2). 39 dosyanın alt test sayısı değişti; fts5corrupt3 C'de artık 2021/2021.
- **Ortam düzeltmesi:** `cargo test`'in kendi derlediği C ara ürünleri (`target/sqlite-ref/amalg`, `c_*_helper`, `sqlite3.o`) 2026-12-02'den, eski kaynaktandı. `target/sqlite-ref-5af112c8/test-artifacts/`'e taşındı; testler yeni kaynaktan yeniden derledi.
- **`cargo test`:** 63 başarısızlık (koord-m4: 68). Yeni yok; Y-28'in 5 testi geçiyor.
- **Tcl, 402 çekirdek dosya** (select, where, expr, join, with, in, rowvalue, upsert, vacuum, alter, date, like, misc, trigger, view, insert/update/delete, func, collate, e_*, tkt-*, journal, pager, attach, window, json …): yeni C tabanına göre 340 eşit, 23 kapsam eksik (bellek-sayi geçici), 39 fark.
  - d24'e göre iyileşen 12: alterdropcol 108/108, date 1804/1804, intreal 68/68, join 199/199, mjournal 98/98, rowvalueA 49/49, sorterref 8/8, vacuum2 37/37 (yeni testler), indexexpr1 132 → 141, incrblob3 72/73, misc8, tkt-f777251dc7a.
  - Kötüleşen 2, ikisi de R1'den değil: intck1-8.1 (yeni referansın testi; port'u `uzanti`'de), incrblob4-5.x (koord-m3'ten beri, Y-28).

### d25 (`9ad1d320`, referans `bb144c77`, 2026-12-05)

Referans d25'ten hemen önce `9118365b` → `bb144c77`'ye güncellendi (6 commit, F2.11). C tabanı `taban-c` yeniden koşuldu: 1543 dosya, 632 sn; C'de geçen 1366 dosya. Ağaç: R1 (Y-28, F2.10 çekirdek) ve R2 (F2.10 uzantı) birleşik.

- **Tcl** (5344 sn, JOBS=6, makinede başka projenin ~47 çekirdeklik yükü): C ile tam eşit 1002 dosya (d24: 999; C tabanı da değişti). Sınıflar: C ile eşit 1165, bilinçli sapma 1, kapsam eksik (geçici) 81, fark 296.
  - d24'e göre iyileşen 50 dosya.
  - Kötüleşen 32 dosyanın nedeni belli:
    - 27 session dosyası d24'te `empty`. Harness artık `ifcapable session` için doğru dönüyor; dosyalar koşup port edilmemiş ilk komutta düşüyor (`sqlite3session`, `sqlite3changeset_apply`, `sqlite3changegroup` …). Gerileme değil, kayıt Y-13'ü bekliyor.
    - date-6.33..35/22.8..10 ve view-33.2/33.3: yeni referansın testleri, `btree-esit`'te (R3) port edildi.
    - incrblob4-5.x: `uzanti`'de (R4) düzeldi.
    - bind2-1.2: Y-13.
    - rtreedoc3: yük altında zaman aşımı.
- **CLI betikleri:** misc005.sql 1 hata (C'de test vakası 24'ten 118'e çıktı; yeni vakalar). if, misc001, misc003, misc004 d24 ile aynı. Yeni sandbox1.sql C gibi `abort`.
- **`cargo test`** (437 sn): 75 başarısızlık = koord-m5'in 63'ü + yeni referansın 12 testi (10 `group65_*` tarih testi, `view::test_view`, `phase3_non_trigger_sections_of_ignored_phase3_tcl_suites`). R3'ün dalında 63'e iniyor.

### Birleştirme doğrulaması koord-m6 (`170f6bf1`: R3 + R4/R5 + R6 + R7, 2026-12-05)

Tam koşu (bütün Tcl dosyaları, CLI betikleri, `cargo test`), referans `bb144c77`.

- **Tcl** (5901 sn): C ile tam eşit 1014 dosya (d25: 1002). Sınıflar: eşit 1177, bilinçli sapma 1, kapsam eksik 81, fark 284 (d25: 296).
  - d25'e göre iyileşen 23 dosya.
  - Kötüleşen görünen 9 dosyanın 7'si d25'te betik hatasıyla duran ve artık koşan dosyalar: schemareset 19/29 (kalanı Y-13), spellfix 98/100, swarmvtab*, tabfunc01, unionvtabfault.
  - İncelenecek 2 dosya:
    - utf16align-1.2: R6'nın okuma yolundaki kodlama hatası; `btree-esit` f7bdcc9'da düzeltildi.
    - returningfault: 7/10 → 6/10.
- **CLI betikleri:** misc001 3 → 2 hata; diğerleri d25 ile aynı.
- **`cargo test`** (544 sn): 70 başarısızlık. d25'e göre 12 düzelen, 7 yeni:
  - 6 `group65_*` tarih testi: R6'nın 7da0ce9 commit'i, okuma deyimlerinde `runtime.text_encoding` atanmıyordu; R12 f7bdcc9'da düzeltti.
  - `c_align_5h_tests::b_functions`: series.c'nin yeni çıktısı; R9 0254d27'de beklentiyi C'ye çevirdi.

### Birleştirme doğrulaması koord-m7 (`38aaae9`: koord-m6 + R8 + R9 + R10/R12, 2026-12-06)

Tam koşu, referans `bb144c77`.

- **Tcl** (5585 sn): C ile tam eşit 1021 dosya (koord-m6: 1014). Sınıflar: eşit 1184, bilinçli sapma 1, kapsam eksik 81, fark 277 (koord-m6: 284). koord-m6'ya göre 11 dosya iyileşti, 1 dosya kötüleşti:
  - misc8 5/16 → 4/16. misc8-2.1 artık düşüyor: SELECT içinde `eval()` ile aynı bağlantıda DELETE; 10 satır yerine 4 satır dönüyor. Birleşen dallardan birinden gelen gerçek gerileme, incelenecek.
- **CLI betikleri:** koord-m6 ile aynı.
- **`cargo test`** (554 sn): 63 başarısızlık (koord-m6: 70). 8 test düzeldi. Tek "yeni" ad libversion doctest'i: aynı başarısızlık, yalnız satır numarası 91'den 93'e kaydı.

### Birleştirme doğrulaması koord-m8 (`b7544e6`: koord-m7 + R13/R15 + R11/R14/R16, 2026-12-07)

Tam koşu, referans `bb144c77`.

- **Tcl** (5405 sn): C ile tam eşit 1026 dosya (koord-m7: 1021). Sınıflar: eşit 1189, bilinçli sapma 2, kapsam eksik 81, fark 271 (koord-m7: 276; utf16align artık `bellek-adres` sapması).
- koord-m7'ye göre 11 dosya iyileşti. Kötüleşen görünen 3 dosya:
  - avfs: betik hatasından 13/18'e çıktı; kalanı Y-34.
  - ioerr: betik hatasından 10585/10655'e çıktı; kalanı R17'de kapandı.
  - rtreedoc3: zaman aşımı. Gerileme değil, var olan hız sorunu: C 2 sn, Rust koord-m7'de 1449 sn (sınır 1500), tek başına koşuda da 1200 sn'yi geçiyor (Y-36).
- **CLI betikleri:** koord-m7 ile aynı.
- **`cargo test`:** 63, koord-m7 ile aynı.

### Birleştirme doğrulaması koord-m9 (`f269b46`: koord-m8 + R17 + R18, 2026-12-07)

- **`cargo test`:** 63, koord-m8 ile birebir aynı; yeni düşen yok.
- **Tcl:** R17'nin 293 dosyalık listesinde yalnız ioerr ailesi değişti: ioerr geçiyor (10513/10513), kötüleşen yok.
  - Alt test toplamları G/Ç işlem sayısı farkı yüzünden C'den farklı: ioerr2 2541 (C 2619), ioerr3 171 (C 165), savepointfault 93 (C 855), vtab_err 147 (C 3227); Y-33 kalanı.
- R18'in printf/quote/JSON uzunluk sınırı düzeltmeleri C CLI ile doğrulandı; ilgili Tcl dosyaları koord-m7 ile aynı.

### d26 (`5414f6e0`, referans `b5cfd9aa`, 2026-12-07)

Referans d26'dan hemen önce `bb144c77` → `b5cfd9aa`'ya güncellendi (33 commit, F2.12). C tabanı `taban-c` yeniden koşuldu: 1544 dosya, 1058 sn (yük altında). Ağaç: koord-m9 + referans güncellemesi.

- **`cargo test`** (492 sn): 63 başarısızlık, koord-m9 ile aynı.
- **Tcl** (7980 sn, JOBS=5; aynı anda iki ajanın koşuları): C ile tam eşit 1019 dosya (koord-m8: 1026, eski referansla). Sınıflar: eşit 1183, bilinçli sapma 2, kapsam eksik 81, fark 278.
  - Kötüleşen görünen 11 dosya:
    - Yeni referansın testleri: insert4-13.x, values-22.2, shell2-3.1, hook-14.x, recover1. Hepsi `btree-esit`'te (R20) kapandı.
    - Yük kaynaklı: fts5ab, fts5aa-9.5, walsetlk, walslow, walthread. d26 ikilisiyle tek başına tabanla aynı.
    - Gerçek yavaşlık: fts5aj. C 53 sn; tek başına koord-m8 ikilisiyle 1046 sn, d26 ikilisiyle >1500 sn (Y-41).
  - rtreedoc3 1488 sn'de geçti (Y-36).
- **CLI betikleri:** koord-m8 ile aynı (fkey08/09 ve if.sql farkları önceden vardı).

### Birleştirme doğrulaması: `btree-esit` (`6da44b9f`, R20 + R22 + R24)

Dondurulmuş ikili `bin/r24-6da44b9`; 451 Tcl dosyası (R22'nin 271 dosyalık listesi, fts5*, recover*, shell*, hook*, insert*, values*, rtree*) d26'ya karşı.

- 0 kötüleşen, 8 iyileşen: insert4, values, shell2, fts5ab, fts5ac, fts5aa, recover1, hook.
- CLI betikleri d26 ile aynı.
- `cargo test` (R24, son kod commit'inden sonra): d26'nın 63 adı.
- Birleştirildi: `271889f`.

### Birleştirme doğrulaması koord-m10 (`61d370e`: d26 + `btree-esit` R20/R22/R24 + `y13` R19/R21/R23, 2026-12-07)

Tam koşu, referans `b5cfd9aa`.

- **`cargo test`** (506 sn): 63, d26 ile aynı adlar (yalnız libversion doc-test'inin satır numarası 93 → 94).
- **Tcl** (4998 sn, JOBS=8): C ile tam eşit 1035 dosya (d26: 1019). Sınıflar: eşit 1199, bilinçli sapma 2, kapsam eksik 81, fark 262 (d26: 278). d26'ya göre 19 dosya iyileşti. Kötüleşen tek dosya rtreedoc3 (zaman aşımı; R26'nın Tcl liste düzeltmesiyle tek başına 213 sn).
- **CLI betikleri:** if.sql düzeldi (3 → 0 hata). misc003'te 1 → 2 hata: iç içe CREATE INDEX içeren CREATE TABLE AS. R27'de düzeldi (a98d9c9, OP_ParseSchema yalnız WHERE'in seçtiği satırları okur).

### Birleştirme doğrulaması: `y13` R25 (`a7ba0b6d`, S3b) ve R27 (`722a6d82`)

- **R25:** Tcl `ref-y-1` (339 dosya) d26'ya göre 0 kötü, 19 iyi (bestindex6/B/E/H, returningfault, hook, schemareset, tkt3718, eval, progress, e_blobclose, fts5aa …). Tam `cargo test`'te 63 tekil ad, koord-m10 ile aynı; ham "FAILED" satır sayısı 71, yinelenen adlarla. Birleştirildi: `9f16ee2`.
- **R27:** 339 dosya ve 48 WAL dosyası R25 ile aynı; `cargo test` 63; CLI'de misc003 0 hata, misc004 11 → 9. Birleştirildi: `50b88ec`.

### Birleştirme doğrulaması koord-m11 (`d9460d3`: koord-m10 + `y13` R25 + `btree-esit` R26, 2026-12-07)

Tam koşu, referans `b5cfd9aa`.

- **`cargo test`** (533 sn): 63, koord-m10 ile aynı tekil adlar.
- **Tcl** (3983 sn, JOBS=8): C ile tam eşit 1043 dosya (koord-m10: 1035). Sınıflar: eşit 1207, bilinçli sapma 2, kapsam eksik 81, fark 254 (koord-m10: 262). koord-m10'a göre 12 dosya iyileşti, kötüleşen yok:
  - zaman aşımından geçişe: fts5ac, fts5aj, rtreedoc3, fuzz (35035 alt test);
  - bestindex6/B/E/H ve returningfault geçiyor (R25 S3b);
  - interrupt, fts5interrupt, ctime: alt test sayısı C'ye yaklaştı (DEBUG kod üretimi; C 3098/438/89, port 3087/379/78).
- **CLI betikleri:** koord-m10 ile aynı (misc003 düzeltmesi R27'de, koord-m11'in dondurulmasından sonra birleşti).

### Birleştirme doğrulaması koord-m12 (`59eb65b`: koord-m11 + `y13` R27/R29 + `btree-esit` R28, 2026-12-07)

Tam koşu, referans `b5cfd9aa`.

- **`cargo test`** (517 sn): 63, koord-m11 ile aynı tekil adlar.
- **Tcl** (4788 sn, JOBS=8): C ile tam eşit 1052 dosya (koord-m11: 1043). Sınıflar: eşit 1216, bilinçli sapma 2, kapsam eksik 81, fark 245. 15 dosya iyileşti: crash, crash2-4, crash6-9, walcrash, walcrash3, walcrash4, writecrash, savepoint4 (boş → 3566, C 3402), ioerr, pagerfault.
- **İki zaman aşımı** (fts5aj, fts4merge): aynı yük altında iki ikili yan yana: fts4merge koord-m11 1277 sn, koord-m12 1280 sn (820/820); fts5aj ikisi de 1589 sn (52/52). Yavaşlama yok, sınır 1500 sn'ye yakın dosyalar yükte aşıyor.
- **CLI betikleri:** misc003 2 → 0 hata, misc004 11 → 9.

### Birleştirme doğrulaması: `y13` R31 (`dfef8d7f`) ve `btree-esit` R30 (`21245cc1`)

- **R31:** tam `cargo test` 63 (= koord-m11); 482 dosya koord-m11'e göre 477 eşit, 5 iyi (çökme VFS'i birleşmesinden), kötü yok; CLI'de gerileme yok. Birleştirildi: `a9bdf73`.
- **R30** (koordinatör, son ikili `r30-21245cc`, 488 dosya, koord-m11'e göre): 16 iyi; speed2 (betik hatası "cannot commit") ve walthread (1 alt test) bir kez kötü. İkisi de r30 ve koord-m12 ikilileriyle yan yana yeniden koşuda geçti (speed2 3/3, walthread 57/57); aralıklı, tekrarlanmadı. İlk koşu disk temizliğinden önce (~31 GB boş) ve yoğun yükte yapıldı. CLI: yalnız misc003/misc004 iyi. Tam `cargo test` iki geri almadan önceki kodla 63. Birleştirildi: `4da0d16`.

### Birleştirme doğrulaması: `session` R33 (`eb41c292`)

- Koordinatör, son ikili `r33-eb41c29`: 49 dosya (`ext/session/*.test`, preupdate kullanan dosyalar, hook*, bind2, incrblob4). 44 dosya d27'nin yeni C tabanıyla tam eşit; koord-m12'ye göre kötü yok. Kalan 5: changesetfuzz1 ve sessiondiff (betik hatası, C boş: `test_find_binary` eksik), sessionfault 1649/12432, sessionfault2 273/5347, sessionfault3 158/1467 (geçiyor; bütçe noktası yok, kapsam eksik). CLI betikleri koord-m12 ile aynı.
- R33: 524 dosyalık liste koord-m12'ye göre kötüsüz (like-14.2 süre ölçümü yükte düştü, tek başına geçti); son kod değişikliğinden sonra tam `cargo test` 63 (= koord-m12). Birleştirildi: `fbbfba4`.

## d27 (`4004aef`, referans `65ceee7c`, 2026-12-07)

Referans `b5cfd9aa` → `65ceee7c` (3.55.0 sürüm check-in'i; 3 commit, `docs/YOL_HARITASI.md` F2.13). İçerik: d26 + R25–R31 birleştirmeleri (S3b, DEBUG kod üretimi, OP_ParseSchema, WAL kancası, çökme VFS'i, harmanlama yeniden girişi, rastgelelik akışı). Session (`fbbfba4`) dondurmadan sonra birleşti, bu koşuda yok.

- **`cargo test`** (587 sn): 63, koord-m12 ile aynı tekil adlar.
- **C Tcl** (1068 sn, JOBS=4): yeni taban `taban-c.tsv`. Eskiye göre yalnız koşudan koşuya oynayan sayılar değişti: fts5bigtok 294 → 286, fts5fault1 33623 → 33733, fts5fault2 5679 → 5667, rtree3 26109 → 26096, crash 869 → 893. C CLI betikleri aynı.
- **Rust Tcl** (6323 sn, JOBS=5, C ile paralel): C ile tam eşit 1053 dosya (d26: 1019, koord-m12: 1052). Sınıflar: eşit 1217, bilinçli sapma 2, kapsam eksik 81, fark 244 (d26: 278). d26'ya göre 45 dosya iyi, kötü yok; koord-m12'ye göre fts4merge (yükte zaman aşımı → geçiş) ve tempfault (+1) iyi, kötü yok.
- **CLI betikleri:** koord-m12 ile aynı: misc001 2, misc004 9, misc005 1 hata; sandbox1 ve zipfile3 abort.
- **Not:** koordinatörün scratchpad'deki `cmp.py`'si bir ajan tarafından ezildi (21:33). Ezilmiş sürümle yapılan R33 "koord-m12'ye göre" satırı geçersizdi. Aynı koşudaki C'ye karşı dosya dosya liste (44/49 eşit, kalan 5 koord-m12'de de başarısız) sonucu değiştirmedi. Karşılaştırma betikleri artık `scratchpad/koord/` altında.

### Birleştirme doğrulaması: `session` R34 (`c3291544`)

- Koordinatör, son ikili `r34-c329154`, 53 dosya (session, preupdate, hook, sqldiff1, avfs, expert1, recover): koord-r33'e göre 5 iyi (changesetfuzz1 ve sessiondiff boş, sessionfault* sayıları arttı), kötü yok; d27'ye göre 44 iyi, kötü yok; 44 dosya C ile tam eşit. CLI betikleri d27 ile aynı.
- R34: 480 session dışı dosya kötüsüz; son kod değişikliğinden sonra tam `cargo test` d27'nin 63 adı içinde. Not: dört adım tek commit'te (c3291544), "her adım ayrı commit" kuralına aykırı; R35'e açıkça yazıldı. Birleştirildi: `f773ab5`.

### Birleştirme doğrulaması: `session` R35 (`913a8fef`)

- Koordinatör, son ikili `r35-913a8fe`, aynı 53 dosya: koord-r34'e göre 3 iyi (sessionfault/2/3 1826/291/163 → 2469/852/411, hepsi geçiyor), kötü yok; 44 dosya C ile tam eşit. CLI betikleri d27 ile aynı. R35'in tam `cargo test`'inde d27'nin 63 adına ek olarak düşen `c_align_h2_tests::file_without_rowid_update_and_replace_in_place_512` tek başına 3 kez geçti (yük kaynaklı).
- C'deki farkın kaynağı: yamalı C testfixture her başarısız malloc'un çağıranını yazdı; C'nin ilk-hata olaylarının ~%65-90'ı çekirdek ayırmaları. sessionfault* `sapmalar.tsv`'ye geçici (kapsam eksik) olarak eklendi. Birleştirildi: `55e7347`.

### Tam koşu koord-m13 (`fa2f01a`, R32 birleştirmesi)

- Sınıflar: eşit 1255, sapma 2, kapsam eksik 84, fark 203; 1089 dosya C ile tam eşit. `cargo test` 63, d27 ile aynı adlar. CLI betikleri d27 ile aynı. Süre: cargo 514 sn, Tcl 5149 sn (JOBS=8).
- d27'ye göre 49 iyi (session ailesi, walvfs, fts3fault, fts5faultG); "kötü" 13: fts5fault1/3/6/7/8/A/E/I ve fts5tokfail'de yalnız faultsim toplamı düştü (R32'nin tek geçişli hazırlaması yinelenen ayırmaları kaldırdı; düşen alt test sayısı aynı), dört zaman aşımı (rtree4, recovercorrupt, fts5origintext5, fts4merge) koşunun sonunda R37 doğrulaması ve `cargo test` ile aynı anda koşarken; koord-r37'de (aynı kod + R35 + R37) dördü de geçti.

### Birleştirme doğrulaması: `fts5` R37 (`807b6c6c`)

- Tam Tcl koşusu `r37-807b6c6` (JOBS=5): eşit 1270, sapma 2, kapsam eksik 84, fark 188; 1104 dosya C ile tam eşit. koord-m13'e göre 20 iyi, kötü yok. d27'ye göre 62 iyi; kötü yalnız yukarıdaki fts5fault* toplamları.
- Tam `cargo test`: 62 ad; d27'nin 63'ünden `fts5_rebuild_delete_all_external_content_512` ve `fts5_locale_tables_write_the_file_c_writes` çıktı; `c_align_h2_tests::file_without_rowid_update_and_replace_in_place_512` yük altında düştü (R35'te de; tek başına geçiyor; Y-51). CLI betikleri d27 ve koord-m13 ile aynı.
- Not: 5a9adeb6 iki kök nedeni bir commit'te taşıyor. Birleştirildi: `afc64f7`.

### Birleştirme doğrulaması: `btree-esit` R36+R38 (`7430a6e8`, tek-c-yolu `5addb19a` ile birleşik)

- Tam Tcl koşusu `r38m-7430a6e` (JOBS=5): eşit 1270, sapma 2, kapsam eksik 84, fark 188; 1104 dosya C ile tam eşit. koord-r37'ye göre iyi: interrupt 3087 → 3090, mmapfault 26 → 33. "Kötü" 6: pagerfault 2819 → 2816 ve tempfault 2007 → 2006 (faultsim toplamı, hepsi geçiyor); savepoint4 3566 → 3440 (C 3402) ve ioerr3 171 → 165 (= C), sayılar C'ye yaklaştı; backup_ioerr zaman aşımı → 59503/69421 (R38 öncesi `r37-807b6c6` ikilisi `TIMEOUT=7200` ile 59498/69415, aynı 9917 düşüş: önceden var, Y-54); fuzz4 kendi `cast(current_time as int)<2` koşuluyla atlandı (koşu 00-02 arasında; C de atlar).
- Tam `cargo test`: 61 ad, koord-r37'nin 62'sinden yüke bağlı Y-51 testi çıktı (bu koşuda geçti). CLI betikleri koord-r37 ile aynı.
- R38 ayrıca R36'nın savepoint4 zaman aşımını buldu ve düzeltti (alt günlük taşınca adlandırılmış geçici dosyaya düşüyor, çökmüş çocukların bıraktığı `etilqs_*` adlarıyla çakışıyordu; e17130a6). Birleştirildi: `3015f4a`.

### Birleştirme doğrulaması: `btree-esit` R41 (`74efcd2`, tek-c-yolu `1ad9c559` ile birleşik)

- Tam Tcl koşusu `r41m-74efcd2` (JOBS=5, TIMEOUT=3000): eşit 1271, sapma 2, kapsam eksik 84, fark 187; 1105 dosya C ile tam eşit. koord-r38'e göre iyi: backup_ioerr (fail 59503/69421 → pass 68505), fuzz4 (koord-r38 saat 00-02 arasında atlamıştı). Kötü yalnız fts3rnd: zaman aşımı → 97466/139716 (Y-48, önceden var; 3000 sn sınırıyla ilk kez sonuna kadar koştu).
- Tam `cargo test`: 61 ad, koord-r38 ile aynı. CLI betikleri aynı. Birleştirildi: `0ad2a3a`.

## d28 (`ff882549`, referans `2da5f515` 3.56.0, 2026-12-08)

- Referans tazeleme `65ceee7c` → `2da5f515` (2 commit: 40ef503 `.recover` ASCII dışı adlar + VERSION 3.56.0 + misc001.sql; 2da5f51 OP_Column). C ikilileri yeniden derlendi, testfixture `compile_options` değişmedi. Port'ta sürüm dizeleri ff882549.
- Süreler: cargo 600 sn, C Tcl 1102 sn (JOBS=4), Rust Tcl 5866 sn (JOBS=5, TIMEOUT=3000; R42/R43 ve koord-r42 ile aynı anda).
- Sınıflar: eşit 1271, bilinçli sapma 2, kapsam eksik 84, fark 187; 1105 dosya C ile tam eşit (d27: 1053). koord-r41 ile dosya dosya aynı.
- d27'ye göre 65 iyi (session ailesi, walvfs, on FTS5 dosyası, fts5tokfail/fault6, backup_ioerr, fts3fault/3, walfault …). "Kötü" 12: faultsim toplamları (fts5fault1/3/7/8/A/E/I: R32'nin tek geçişli hazırlaması; pagerfault −3, tempfault −1), savepoint4 3566 → 3440 (C 3402) ve ioerr3 171 → 165 (= C), fts3rnd zaman aşımı → 97466/139716 (Y-48).
- `cargo test` 62: d27'ye göre `fts5_rebuild_delete_all_external_content_512` ve `fts5_locale_tables_write_the_file_c_writes` geçiyor; `secure_delete_zeroes_the_gap_of_a_rebuilt_page_as_c_does` sürüm güncellemesiyle düştü (C 3.55'in dosya özetini bekliyordu; d0502c4b C 3.56'nın özetine çevirdi).
- CLI: misc001.sql trunk'ta 40 → 41 test; C 41 ok, Rust 41 test 2 hata (önceki 2 hata). C tabanı eski referansa göre yalnız rastgele sayı oynaması.

### Birleştirme doğrulaması: `modul-sql` R39+R40+R42 (`8e65843`, tek-c-yolu `d0502c4b` ile birleşik)

- Tam Tcl koşusu `r42m-8e65843` (JOBS=5, TIMEOUT=3000): eşit 1272, sapma 2, kapsam eksik 84, fark 186; 1106 dosya C ile tam eşit. d28'e göre iyi: fts5interrupt 379 → 438 (= C) ve dokuz fts5fault* toplamı; kötü yalnız fts5fault4/B/H toplamları (601→599, 58→54, 19→17; hepsi geçiyor, faultsim).
- Tam `cargo test`: 61 ad, koord-r41 ile aynı. CLI betikleri d28 ile aynı. Birleştirildi: `6a286ff`.

### Birleştirme doğrulaması: `btree-esit` R43 (`c272f10`, tek-c-yolu `30915fbb` ile birleşik; modul-sql öncesi)

- Tam Tcl koşusu `r43m-c272f10` (JOBS=5, TIMEOUT=3000): eşit 1271, sapma 2, kapsam eksik 84, fark 187; 1105 dosya C ile tam eşit. d28'e göre iyi: ioerr 10777 → 10862 (C 10884, hepsi geçiyor), misc7 1032/1036 → 1137/1141 (C 1197; aynı 4 eski düşüş); kötü yok. koord-r42'ye göre fts5 farkları modul-sql değişiklikleri (bu ağaçta yok).
- Tam `cargo test`: 61 ad (d28'in 62'si eksi d0502c4b ile düzelen sürüm özeti testi). CLI betikleri d28 ile aynı. Birleştirildi: `18b2a16`; birleşik ağaç (modul-sql + R43) derlemesi temiz, bir sonraki tam denetimde (d29) koşulacak.

### Birleştirme doğrulaması: `btree-esit` R45 (`76054ca4`, tek-c-yolu `cdec0fc9` ile birleşik)

- Tam Tcl koşusu `r45-76054ca` (JOBS=5, TIMEOUT=3000): eşit 1272, sapma 2, kapsam eksik 84, fark 186; 1106 dosya C ile tam eşit. koord-r42'ye göre iyi: ioerr 10862, misc7 1137/1141; kötü: backup_ioerr 68505 → 67605, vacuum3 3010 → 2970 (ikisi de geçiyor). Koordinatörün aşama ölçümü (backup_ioerr döngü gövdesi, `sqlite_io_error_pending`=10⁹): kesme aşaması C'ye yaklaştı (4096/dolu step5000 1652 → 1506, C 1542); asıl fark yedekleme sırasında kaynak yazımı ve dolu, farklı sayfa boyutlu hedefte (Y-61).
- Tam `cargo test`: 61 ad, değişmedi. CLI: misc001 2 → 1 hata. Birleştirildi: `c1aa9cf`.

## d29 (`17c8ad5`; kod `520238e3` = btree-esit R46 + tek-c-yolu, referans `2da5f515` 3.56.0, 2026-12-08)

- Referans değişmedi: `origin/master`'da `2da5f515`'ten sonra commit yok; C tabanı (`taban-c`, `c-sql`) d28'inki. Rust tarafı R46 birleştirme doğrulaması olarak koşuldu (`r46-520238e`, JOBS=5, TIMEOUT=3000) ve d29 olarak kaydedildi.
- Sınıflar: eşit 1273, bilinçli sapma 2, kapsam eksik 84, fark 185; 1107 dosya C ile tam eşit (d28: 1105). d27'ye göre 75 iyi, 14 kötü (faultsim toplamları ve fuzzerfault); d28'e göre 18 iyi, 7 kötü.
- d28'e göre iyi: backup_ioerr 68505 → 81376 (= C), fts5interrupt 438 (= C), capi3c 288 → 291/292, ioerr 10862, misc7 1137/1141, pagerfault, temptrigfault, dokuz fts5fault* toplamı. Kötü: fts5fault4/B/H, rtree3 (1364 → 1362), vacuum3 (3010 → 3006), walfault (366 → 365) faultsim toplamları (hepsi geçiyor; C'nin çok altında, kapsam eksik); fuzzerfault 60 → 59/75: yeni düşen `fuzzerfault-2-oom-transient.2` bilinen 15 düşüşle aynı sınıf (fuzzer kurucusunun `sqlite3_mprintf` iletisi port'ta bütçe noktası değil, C'de NULL dönünce "vtable constructor failed").
- `cargo test` 61 (d28'in 62'si eksi sürüm özeti testi). CLI: misc001 2 → 1 hata, gerisi aynı.

### Birleştirme doğrulaması: `btree-esit` R48 (`7ee580ea`)

- Tam Tcl koşusu `r48-7ee580e` (JOBS=5, TIMEOUT=3000): d29 ile her dosyada aynı (eşit 1273, tam eşit 1107). Tam `cargo test` 61, d29'un adları. CLI d29 ile aynı. Birleştirildi.

### Birleştirme doğrulaması: `yetenek` R44-R51 (`acd16133`, tek-c-yolu `b44e8ace` ile birleşik)

- Tam Tcl koşusu `koord-r51` (ikililer `r51m-acd1613`, JOBS=5, TIMEOUT=3000): eşit 1290, bilinçli sapma 2, kapsam eksik 82, fark 170; 1124 dosya C ile tam eşit (d29: 1273/2/84/185, 1107).
- d29'a göre 79 iyi (malloc*, bitvec, syscall, sysfault, unixexcl, lock5, mmap2, oserror, tempfault, pagerfault, walfault, sortfault, init, tkt-313723c356 …).
- Kötü 8:
  - capi3c 289/290, e_fkey 930, select7 24, sort2 10: C'nin alt test sayıları (`clang_sanitize_address` C gibi 1, ENABLE_MISUSE atlamaları); capi3c-14.1 d29'da da düşüyordu.
  - like-14.1/14.2: 1 ms süre ölçümü yük altında aşıldı; tek başına 158/158.
  - unionvtabfault 24/133 (d29 26/133, aynı "out of memory" sınıfı, iki transient yineleme daha) ve windowfault 438 (d29 443, C 5555): faultsim sayıları, bütçe kapsamı.
  - backup_ioerr: zaman aşımı; disk yükünde tek başına 81376/81376 (3652 s).
- `cargo test` 61, d29 adları. CLI d29 ile aynı. Birleştirildi (`7abc490`).
- Yavaşlık kod kaynaklı değil: ioerr2 aynı yükte r46/r48/r50/r51 ikilileriyle 177-179 s (d29'da 37 s). Paralel tam koşuların fsync yükü; medyan dosya süresi ~1.1×.

### Birleştirme doğrulaması: `paylasim` R50 (`d64e5042`, D2/D3)

- Tam Tcl koşusu `koord-r50` (ikililer `r50-d64e504`): d29 ile dosya dosya aynı (eşit 1272: backup_ioerr'in zaman aşımı yüzünden d29'un 1273'ünden bir eksik). Farklar yalnız pagerfault 2819 → 2824 (`cache=shared` satırları paylaşıyor, hepsi geçiyor) ve backup_ioerr zaman aşımı (tek başına 81376/81376, 3668 s).
- `cargo test` 61, d29 adları. CLI d29 ile aynı.
- Birleştirildi (`81b239b`; `attach.rs` çakışması: salt-okunur yeniden deneme yok + paylaşım araması). Birleşik ağaç d30'da doğrulanacak.

## d30 (kod `78bc7039` + kaynak kimliği `3cd28ff`, referans `e524460b` 3.56.0 trunk, 2026-12-09)

- **Referans yenileme:** `2da5f515` → `e524460b`, 18 commit (F2.15).
  - Ajanlar eski referansı kullanırken ana ağaç değişmesin diye referans ayrı bir worktree'de kuruldu: `/home/hakan/github/sqliters-ref` (dal `ref-e524460`).
  - Orada `sqlite/`, C deposunun `e524460b`'deki ayrı bir worktree'si; `target/sqlite-ref/` yeni C ikilileri. `tools/c-ref` betiklerinin ROOT'u yerel olarak oraya çevrili.
  - testfixture'ın `compile_options` listesi değişmedi.
- **C tabanı** (`taban-c`, JOBS=6, TIMEOUT=3000): eski referansa göre değişen dosyalar sessionnoact 31 → 41, json101 281 → 295, pcache2 6 → 7, substr 99 → 106; CLI misc005.sql 118 → 120. Diğerleri rastgele sayı oynaması: fts5bigtok, fts5fault1/2, recoverfault/2, rtree3, crash, sortfault.
- **Rust** (ikililer `d30-3cd28ff`, JOBS=5, TIMEOUT=3000; backup_ioerr tek başına TIMEOUT=10800):
  - eşit 1292, bilinçli sapma 2, kapsam eksik 82, fark 168; 1126 dosya C ile tam eşit;
  - d29'a göre 83 iyi; kötü 6, hepsi R51 birleştirmesinde açıklandı;
  - koord-r51'e göre farklar: yeni testler (sessionnoact = C, json101 = C, pcache2 6/7, substr 103/106), pagerfault 10483 (D2/D3 `cache=shared` paylaşımı) ve backup_ioerr = C.
- **fuzz4:** UTC 00:00-02:00 arasında kendini atladı (C ve Rust boş); 02:33 UTC'de ikisi de 9/9.
- **`cargo test --workspace`:** 61, d29 adları. Test manifestinde yalnız json101.test'in özeti değişti (`b4bde76b`).
- **CLI:** d29'a göre yalnız misc005.sql 108/1 → 110/2 (C'nin yeni iki testi; C 120 ok). Yeni C ile farklar: önceki fark listesi (fkey08/09, misc001/002/003/004, zipfile3) ve misc005.

### Birleştirme doğrulaması: `yetenek` R55+R56 (`b848fd35`, eski referans `2da5f515`)

- **Ajanın koşusu** (`ref-y-full7`, 1543 dosya + backup_ioerr): koord-r51'e göre düşen yok.
- **Koordinatörün doğrulaması** (koord-r56, ikililer `r56-b848fd3`):
  - 268 ilgili dosya (wal*, pager*, lock*, journal*, savepoint*, malloc*, capi3*, vtab*, shared* …), backup_ioerr tek başına, CLI ve `cargo test`.
  - koord-r51'e göre yeni düşen yok.
  - İyi: misc7 1137/1140 → 1092/1092 geçiyor, ioerr2 2541 → 2568, backup_ioerr 81376.
  - Sayı düşüşleri:
    - walfault 2102 → 2063 ve walfault2 304 → 292: 14-shmerr ve walfault2-1-shmerr blokları C ile eşit;
    - pagerfault 10435 → 10429: R55'in tek sayfa-1 okuması.
  - Ajanın koşusunda geçen savepoint4 3728 ve tkt-fc62af4523 6/6, koordinatör koşusunda koord-r51 ile aynı (3440, 4/6): bu iki dosya koşudan koşuya değişiyor.
  - `cargo test` 61, d29 adları. CLI d29 ile aynı.
- Birleştirildi (`69f78fe`, çakışmasız).

### Birleştirme doğrulaması: `ref-e524460` R58 (`15a61e1e`, yeni referans `e524460b`)

- Ajanın koşusu: tam takım; d30'a göre tek fark fts3rnd zaman aşımıydı, tek başına d30 ile aynı. backup_ioerr 81376. `cargo test` 61. CLI d30 ile aynı.
- Koordinatörün doğrulaması (koord-r58, ikililer `r58-15a61e1`, `sqliters-ref`'te): d30'da 60 s'den kısa süren 1463 dosya d30 ile aynı (iyi 0, kötü 0); `cargo test` 61, d30 adları; CLI d30 ile aynı. Port edilen üç trunk değişikliği test paketinde gözlenebilir bir sayı değiştirmedi: yeni C testleri d30'da zaten geçiyordu, misc005.sql 3550 şema yükleyici kısmını bekliyor.
- Birleştirildi (`060e3b2`). Aynı gün ana ağacın `sqlite/`'i `e524460b`'ye geçti; eski ikililer `target/sqlite-ref-2da5f515/`, eski C tabanı `taban-c-2da5f515*`.

### Taban koşusu koord-t1 (`4855fb9`, referans `e524460b`)

- `tek-c-yolu` = d30 kodu + R55/R56 + R58; ikililer `t1-4855fb9`. Tam Tcl: JOBS=5, TIMEOUT=3000; backup_ioerr tek başına, TIMEOUT=10800.
- Sonuç: eşit 1292, sapma 2, kapsam eksik 82, fark 168; 1126 dosya C ile tam eşit.
- d30'a göre yalnız R56'nın beklenen farkları:
  - misc7 1137/1140 → 1092/1092 geçiyor;
  - ioerr2 2541 → 2568;
  - walfault 2102 → 2063, walfault2 304 → 292, pagerfault 10483 → 10476.
- CLI d30 ile aynı.
- Ajanların karşılaştırma tabanı.

### R59 birleştirmesi (`dee94f9`, yetenek `cb6d68eb`)

- Koordinatör doğrulaması koord-r59: ikililer `r59-cb6d68e`; tam Tcl JOBS=5, TIMEOUT=3000; backup_ioerr tek başına; CLI; `cargo test --workspace`.
- Sonuç: eşit 1297, sapma 2, kapsam eksik 82, fark 163; 1131 dosya C ile tam eşit (koord-t1: 1126).
- koord-t1'e göre iyileşen:
  - winrange script-error 27 → 329/329;
  - merge1 8 → 16/16, filectrl 0 → 6/6, intarray 1 → 10/10, e_select 630 → 631/631;
  - capi3 240 → 242/248, types3 6 → 17/18;
  - fuzz3 script-error 2 → 44842/45002, dbpagefault script-error 60 → 131/140.

  fuzz3 ve dbpagefault'ta betik hatası kalktı. Koşmaya başlayan alt testlerin bir kısmı düşüyor, bu yüzden araç bu ikisini "worse" sayıyor; geçen sayısı arttı.
- Kötüleşen dosya yok. CLI koord-t1 ile aynı. `cargo test` 61 hata, d30 ile aynı adlar.

### R61 birleştirmesi (`9b8682e`, trunk-denetim `179fbc07`)

- Doğrulanan hal: R61 dalı + tek-c-yolu (R59) birleşik (`179fbc07`), ikililer `r61-179fbc0`. Tam Tcl JOBS=5, TIMEOUT=3000; backup_ioerr tek başına; CLI; `cargo test --workspace`.
- Sonuç (koord-r61): eşit 1303, sapma 2, kapsam eksik 82, fark 157; 1137 dosya C ile tam eşit (koord-r59: 1131).
- koord-r59'a göre iyileşen: backup 869 → 873/873, func7 73 → 74/74, indexA 157 → 158/158, indexexpr1 141 → 144/144, substr 103 → 106/106, window1 352 → 355/355. Kötüleşen yok.
- CLI: misc001.sql 1 → 0 hata, misc004.sql 9 → 7 hata, diğerleri aynı.
- `cargo test`: 59 hata; d30'a göre yeni ad yok; `upstream_window_tcl_suites_audit` ve `window1::test_window1` düzeldi.

## d31 (kod `df2a503b` = `9b8682e`, referans `01d2ef3c` 3.56.0 trunk, 2026-12-10)

- **Referans yenileme:** `e524460b` → `01d2ef3c`, 15 commit (F2.17; port R64'te). C ikilileri `sqliters-ref`'te derlendi (`target/koord/ref31.sh`), ana ağaç aynı gün geçti (`ref31-main.sh`). testfixture'ın `compile_options` listesi değişmedi.
- **C tabanı** (`taban-c`, JOBS=6, TIMEOUT=3000): 28 dosyanın sayısı değişti: index 120 → 302, reprepare 42 → 56, regexp2 81 → 92, func 15030 → 15033, tkt-9f2eb3abac 220 → 222 ve faultsim toplamları (fts5fault*, fts5securefault, fts3fault/2/3, fts4merge2, rtree3, crash). R64'e göre faultsim değişimi ca41026/e82aba8'in `aVarRep` ayırmasından (kaynak okuması). CLI tabanı aynı.
- **Rust** (ikililer `d31-df2a503`, JOBS=5, TIMEOUT=3000; backup_ioerr tek başına TIMEOUT=10800; aynı sırada iki ajan çalışıyordu):
  - eşit 1300, bilinçli sapma 2, kapsam eksik 82, fark 160; 1134 dosya C ile tam eşit;
  - koord-r61'e göre kötü 3, üçü de yeni C testleri: func-4.41, regexp2-10.*, reprepare-1.5.x/1.7 (R64 portları kapatır); iyi 1: index 302/302;
  - backup_ioerr 81376 = C; fts3rnd 97466/139716 (Y-48, koord-r61 ile aynı); fuzz4 9/9.
- **`cargo test --workspace`:** 64; koord-r61'e göre yeni 5'in hepsi kaynak kimliği uyuşmazlığı (Rust `e524460b`'nin kimliğini veriyordu; R64 `bf93918b` kapatır).
- **CLI:** koord-r61 ile aynı.
- Ham sonuçlar: `target/c-ref-runs/d31/`, `d31.tsv`, `d31-classes.txt`, `d31-sql.tsv`, `d31-cargo-test.log`, `d31-cargo-fails.txt`; günlük `target/koord/d31-tcl.log`.

## koord-k8 (birleştirme `0fc4c3a9` = `yetenek` `2121a5a6`, referans `01d2ef3c`, 2026-12-10)

Ara birleşik hal; tam denetim değil, birleştirme doğrulaması. k8 = R63-R67, R69 (k2) + R68, R71, R70, R72, R73, R74, R76 (`paylasim`) + R75, R78 (`trunk-denetim`).

- **Rust** (ikililer `k8-2121a5a`, JOBS=5, TIMEOUT=3000; backup_ioerr tek başına; aynı sırada iki ajan çalışıyordu):
  - eşit 1321, bilinçli sapma 2, kapsam eksik 82, fark 139; **1155 dosya C ile tam eşit** (d31: 1134);
  - d31'e göre iyi 43: fts3rnd 97466 → 139716/139716 (Y-48), swarmvtab/2/3, swarmvtabfault, unionvtabfault, dbpagefault, uri, walroshm, nolock, reprepare, regexp2, func, fkey1, fts3ao/corrupt4/misc, fts4content, fts4unicode, readonly, types3, cksumvfs, corruptH, recovercorrupt2 ve faultsim toplamları;
  - kötü 5: recoverfault 1338 → 1334, recoverfault2 412 → 409 (faultsim toplamı, hepsi geçiyor, geçici kayıt), dbstatus script-error → 143/145 (iyileşme), e_fts3 5904 → 5903 (bilinen), autoindex1-113 (R68'den; `sqlite3_log` AUTOINDEX uyarısı yeniden hazırlamada atılıyordu, `paylasim` `7d2fcf52` düzeltti).
  - Ara ölçüm k7 (`41ce291f`, R63-R73) kötü 10 gösterdi; altermalloc, mallocH, thread3 (R65'in VFS listesini her host'ta yeniden tohumlaması) ve walthread k8'de düzeldi.
- **`cargo test --workspace`:** 59, koord-r61 ile aynı adlar; dalgalı `phase1_tcl_handle_lifecycle` (pending byte) R78 ile yalıtıldı.
- **CLI:** misc005 2 → 1 hata; gerisi d31 ile aynı.
- **Kayıt dışı pass/pass toplam farkları:** 64 dosya (Y-68): enjeksiyon döngüleri, G/Ç sayısı (ioerr*, misc7, incrvacuum_ioerr, incrblob_err) ve öbürleri.
- Ham sonuçlar: `target/c-ref-runs/koord-k8/`, `koord-k8.tsv`, `koord-k8-sql.tsv`, `koord-k8-cargo-fails.txt`; günlük `target/koord/koord-k8-tcl.log`. Ara hal: `koord-k7*`.

## koord-k9 (birleştirme `64ad2eed` = `yetenek` `90cba1ae`, referans `01d2ef3c`, 2026-12-10)

Ara birleşik hal. k9 = k8 + R79, R80 (`trunk-denetim` `c4f6f892`) + R77 (`paylasim` `dc842d9d`).

- **Rust** (ikililer `k9-90cba1a`, JOBS=5, TIMEOUT=3000; backup_ioerr tek başına; aynı sırada iki ajan çalışıyordu): eşit 1336, bilinçli sapma 2, kapsam eksik 82, fark 124; **1170 dosya C ile tam eşit** (k8: 1155).
  - koord-k8'e göre iyi 17: recover1, recoverold, autoindex1, avfs, capi3c, dbstatus 145/145, e_expr, fallocate, fordelete, fuzzerfault, interrupt2, memdb1, misuse, pendingrace, tkt-f777251dc7a, types, zeroblob.
  - kötü 11, hepsi faultsim toplamı (alt testlerin hepsi geçiyor): fts5fault1/3/6/7/8/A/E/I, fts5tokfail, fts3fault, sysfault; d31'deki değerlere döndüler (R79 `f2d67516` iç PRAGMA'nın TEMP'i erken açması ayırma noktalarını kaydırıyor; R80 ölçümü).
- **`cargo test --workspace`:** 61; k8'e göre yeni 2: `interrupted_prepare_invokes_virtual_table_constructor_once` (R77, `paylasim` `5510116d` düzeltti), `private_temporary_attachment_does_not_advance_named_wal_entry` (C testfixture: geçici ek "off" kalır; R84).
- **CLI:** k8 ile aynı.
- Ham sonuçlar: `target/c-ref-runs/koord-k9/`, `koord-k9.tsv`, `koord-k9-sql.tsv`, `koord-k9-cargo-fails.txt`; günlük `target/koord/koord-k9-tcl.log`.

## koord-k11, koord-k12 (ara haller, birleşmedi; referans `01d2ef3c`, 2026-12-10)

- **k10** (`56afef91` = k9 + paylasim R81/R83/R85 + trunk-denetim R82/R84): yalnız `cargo test` 63 bitti. Tcl koşusu oturum tmux'a taşınırken sahipsiz kaldı ve durduruldu.
- **k11** (`0c896954` = k10 + R87 + R86):
  - **Tcl:** 1190 C ile tam eşit; koord-k9'a göre iyi 54, kötü 27.
  - **11 dosya disk dolu iken koştu:** fts5aj, fts5secure7, fts5update, recovercorrupt, recoverfault, rtree1/2/3/4/8/9. Tek başına hepsi k9 sayılarıyla geçti.
  - **Gerçek gerilemeler:** bestindexH paniği ve changes2 1.3/2.4; R93 düzeltti.
  - **İlk kez koşanlar** (`shared_cache`=1): shared8, sharedA, shared_err, thread001/002/005, dbstatus 4.x.
  - **cargo:** 72; 9 codegen `vtab_tests` paniği, R90 düzeltti.
- **k12** (`c9aaff5b` = k11 + R88 + R91 + R89):
  - **Tcl:** 1200 C ile tam eşit; koord-k11'e göre iyi 15, kötü 7.
  - **Gerileme:** enc-12.3/12.8 ve resetdb-860, kodlama denetimi; R93 düzeltti.
  - **Yalnız sayı farkı (5 dosya):** faultsim toplamı.
  - **cargo:** 69. `pragma_programs_match_c_*` ortamdan düştü: cargo clean `target/sqlite-ref` bağını silmişti.
- Ham sonuçlar: `target/c-ref-runs/koord-k11*`, `koord-k12*`, `koord-k11-rerun/`.

## koord-k13 (birleştirme `1102db8f` = `yetenek` `30ea9fbb`, referans `01d2ef3c`, 2026-12-10)

Birleşik hal. k13 = k12 + paylasim `cf31d6ee` (R90, R93) + trunk-denetim `d5eb8ac3` (R92, R94).

- **Rust** (ikililer `k13-30ea9fb`, JOBS=5, TIMEOUT=3000; backup_ioerr tek başına; iki ajan çalışıyordu):
  - eşit 1370, bilinçli sapma 3 (dbstatus `bellek-bayt` kaydıyla), kapsam eksik 110, fark 61;
  - **1204 dosya C ile tam eşit** (k9: 1170, k12: 1200).
  - **koord-k12'ye göre iyi 7.**
  - **Kötü 4, hepsi pass, yalnız yineleme sayısı:**
    - btreefault 298 → 262 (C 530);
    - incrvacuum_ioerr 4965 → 4561 (C 4393);
    - ioerr 10952 → 10900 (C 10884);
    - vacuum3 3322 → 3298 (C 5979).
    - G/Ç toplamları C'ye yaklaştı. btreefault ve vacuum3'te bellek yinelemeleri azaldı; bellek dışı adlar R94/R95'te C'ye eşitlendi.
- **`cargo test --workspace`:** 59 (k12: 69; 9 `vtab_tests` ve `pragma_programs_match_c_*` düzeldi; yeni ad yok).
- **CLI:** k12 ile aynı.
- **Ham sonuçlar:** `target/c-ref-runs/koord-k13/`, `koord-k13.tsv`, `koord-k13-sql.tsv`, `koord-k13-cargo-fails.txt`.

## d32 (`main` `26acbabb`, referans `27b37bc5`, 2026-12-23) ve koord-tur6 (`a4e6d631`)

Tam denetim (`d32`): k14 + R99 + Koordinatör Tur 1–4 (`01d2ef3c..27b37bc5` arasındaki 152 upstream C commit'inin tamamı port edildi/denetlendi; C referansı `27b37bc5` / 3.56.0, fossil `cd9619ac`, 2026-12-23 08:58:10 UTC; 1554 Tcl dosyası, 31 CLI `.sql` betiği).

- **Rust (`d32`, ikililer `d32-26acbab`, JOBS=5, TIMEOUT=3000; `backup_ioerr` tek başına 81376/81376 = C):**
  - **C ile eşit: 1379** (k13: 1370), **bilinçli sapma: 3**, **kapsam eksik: 108**, **fark: 64**; **1207 dosya C ile tam eşit** (k13: 1204, d31: 1134).
  - **koord-k13'e göre iyi 62:** `enc` (116/116), `ioerr` (10884/10884), `ioerr2` (2619/2619), `incrvacuum_ioerr` (4393/4393), yeni/büyüyen `fts5aux/aux2/content/corruptC/corruptD/misc/rank/secure/vocab/vocab2`, `rtreeE`, `rtreeconnect` (11/11), `sessioncorrupt` (29/29), `alterauth` (32/32), `auth/auth2/auth3`, `corruptL/N`, `dbdata` (23/23), `delete4` (48/48), `enc3/enc4` (1118/1118), `fts4content` (145/145), `func/func9`, `insert4`, `jsonb01`, `main` (104/104), `memdb1` (62/62), `mxhash` (25/25), `autoindex6` (12/12), `vtabrecurse` (68/68), `pager1` (1378/1378), `schemareset` (51/51), `shell1` (214/214), `sort5` (41/41), `sqllimits1` (3151/3151), `vacuum2` (40/40), `vtab3/4`, `window1` (395/395), `windowE` (29/29).
  - **Gerçek düşüşler ve çözümleri:**
    - `fts5faultG`, `fts3conf`, `fts3fault3`: `16ae66b4` içindeki `OP_Transaction` sanal tablo deyim savepoint sırasındandı → **Tur 6 (`c6fd2e2f`) ile kapatıldı** (tek başına 50/50, 104/104, 52/52 PASS doğrulandı).
    - `shellB`: yeni `vacuum01.clitest` → **Tur 7 (`89f51620`) ile kapatıldı** (5/5 PASS).
    - `malloc.test` (`malloc-malloc-8.*`), `malloc4.test` (`malloc4-1.0.4.2..6`) ve `ptrchng.test` (30 → 13): Tur 9 kuyruğuna alındı.
- **`cargo test --workspace`:** `d32`'de 76 (15 yeni C beklentisi + 2 gerçek karar farkı); **Tur 6 (`a4e6d631`, `koord-tur6`) ile 17 farkın tamamı sıfırlanıp `59`'a indirildi** (`d30`/`k13`'e göre yeni düşen 0; `window1::test_window1` ve `upstream_window_tcl_suites_audit` kapandı).
- **CLI (31 `.sql` betiği):** yeni/büyüyen `complete_sql.sql` (29/0), `if.sql` (85/0), `json01.sql` (23/0), `misc001.sql` (42/0), `negzero.sql` (8/0), `sandbox1.sql` (1/0) tam geçti; kalan farklar `misc002.sql` (4: CLI `percentile`), `misc004.sql` (5: CLI `percentile`), `misc005.sql` (2: `.progress` + 2800), `misc006.sql` (2: yerleşik `vfs=memdb`), `misc007.sql` (1: testcase 100), `btree01.sql` (2: Y-67).
- **Tur 5 + Tur 6 (`a4e6d631`, `main` `e2e99f20`):** `d32` üstüne 16 ek dosya daha C ile eşitlendi (`vtabH` 26/26, `tkt-fc62af4523` 6/6, `misc8` 18/18, `capi3` 256/256, `stmtvtab1` 7/7, `ctime` 90/90, `tkt2565` 30/30 ve 9 koşucu `no-result` dosyası: `memleak`, `soak`, `qrf04`, `alias`, `win32*`).
- **Tur 7 + Tur 8 (`15a982b6`, `main` `e440f6e1`):** 12 ek dosya daha kapatıldı: `interrupt` (3098/3098 = C), `thread001` (51/51 = C), `thread002` (14/14 = C; `btreeLockCarefully` + `sqlite3VdbeEnter` `lockMask`), `thread005` (502/502 = C), `thread1` (23/23 = C), `thread2` (17/17 = C), `shared_err` (6550/6550 PASS), `tkt-3fe897352e` (4/4 = C), `badutf2` (49/49 = C), `badutf` (36/36 = C), `shell7` (909/909 PASS), `shellB` (5/5 PASS).
- **Tur 9 (`3f053fb8`, `main` `38747204`):** `d32`'deki son 2 gerileme (`malloc` 1222/1222 PASS, `malloc4` 28/28 PASS) kapatıldı; `vtab2` (18/18 = C), `uri` (122/122 = C), `shell2` (43/45 = C tabanı) eşitlendi; CLI `.sql` paketinde `misc001..misc007.sql` tamamı 0 hata (29/31 `.sql` `ok`, kalan yalnız `zipfile3.sql` ve `btree01.sql` Y-67). `koord-tur9` `cargo test --workspace` **57** (48 Y-01 + 9 kalan; `phase7_gate_2` ve `vtab2::test_vtab2` kapandı).
- **Tur 10 (`64b290a1`, `main` `70d018ae`):** `ext/expert` (`sqlite3expert.c`, `test_expert.c`, `SQLITE_DBCONFIG_TRIGGER_EQP`, CLI `.expert`) port edildi (`expert1.test` 131/131 PASS, CLI `.expert` C ile bayt-bayt eşit).
- **Tur 11 (`3a1703c7`, `main` `a35a31c0`):** Y-01 dışı 9 `cargo test --workspace` başarısızlığı (`date2`/`index6`/`with1`, `phase5`/`phase6`/`phase7` kapıları, `libversion` doctest, T-06, Y-02) kapatıldı (`koord-tur11` `cargo test` **57 → 49**); saf `std` güvenli Rust RFC 1951 Deflate/Inflate + `ext/misc/zipfile.c` + `fsdir` (`7faad02e`) port edildi (`zipfile.test` 157/157 = C, `zipfile2.test` 88/88 = C, `zipfilefault.test` 247/247 PASS, `shell2.test` 45/47 PASS, `zipfile3.sql` 3/0 `ok` → 30/31 CLI `.sql` `ok`).
- **Tur 12 (`152cf41f`, `main` `ad1ef7ba`):** `MemPage.nFree` `pcache` önbelleklemesi + `insertCellFast` (`15644ae`) hizalamasıyla **`btree01.sql` 12/0 `ok` (= C)** kapatıldı (**31/31 CLI `.sql` betiği 0 hata `ok`**); `SharedSlot` bellek-içi şema paylaşımı (`BtShared.pSchema`) + `sqlite3RollbackAll` tam b-tree kilidi + `sqlthread` `$::STMT` paylaşımıyla **`shared8.test` 10/10 = C**, **`sharedA.test` 8/8 = C**, **`shared9.test` 19/19 = C** kapatıldı; `phase3_gate_c_reference_and_manifest_audit` (3/3 PASS) güncellenerek **Y-01 (`48`) dışı `cargo test --workspace` hatası `0`'a indirildi**.
- **Tur 13 (`65f1862c`, `main` `246def11`, referans `d277650d`):** F2.19 kaynak kimlikleri (`2026-12-23 18:17:37 5a675c7f...`) ve seçmeli `sandbox-function` (`exprSandbox`, `sandbox1.sql` 12/0) port edildi; `unionvtabfault.test` non-OOM `-interrupt` farkı sıfırlandı (`465/465 = C`); `SQLITERS_TEST_NAMES=1` ile `0` non-OOM farkı kanıtlanan 10 saf OOM dosyası `sapmalar.tsv` (`Y-68`) kaydına alındı.
- **Ham sonuçlar:** `target/c-ref-runs/d32*`, `target/c-ref-runs/koord-tur6-cargo*`, `target/c-ref-runs/koord-tur8-cargo*`, `target/c-ref-runs/koord-tur9*`, `target/c-ref-runs/koord-tur11*`.

## d33 (`main` `08cc39a9`, referans `d277650d`, 2026-12-23) ve Tur 14–15 (`24da1f2d`)

Tam denetim (`d33`): Tur 5–13 birleştirmeleri + F2.19 C referans yenilemesi (`27b37bc5` → `d277650deb2b3b29f8d8cfdce2469a29a240849e`, 3.56.0, fossil `5a675c7f`, 2026-12-23 18:17:37 UTC; 1554 Tcl dosyası, 31 CLI `.sql` betiği).

- **Rust (`d33`, ikililer `d33-08cc39a9`, JOBS=5, TIMEOUT=3000; `backup_ioerr` tek başına 81376/81376 = C):**
  - **`d33` anı:** **C ile eşit: 1407** (`d32`: 1379, `k13`: 1370), **bilinçli sapma: 2**, **kapsam eksik: 120**, **fark: 25**; **1226 etkin dosya C ile tam eşit** (`d32`: 1207, `k13`: 1204, `d31`: 1134).
  - **Tur 14–15 (`24da1f2d`) non-OOM düzeltmeleri ve `sapmalar.tsv` güncellemesiyle aynı `d33` koşusunun sınıflaması:** **C ile eşit: 1407**, **bilinçli sapma: 2**, **kapsam eksik: 126**, **fark: 19**.
  - **`d32`'ye göre 152 dosya iyi:** `badutf` (36/36), `badutf2` (49/49), `capi3` (256/256), `ctime` (90/90), `expert1` (131/131), `fts3conf` (104/104), `fts3fault3` (52/52), `fts5faultG` (50/50), `interrupt` (3098/3098 = C), `malloc` (1222/1222), `malloc4` (28/28), `misc8` (18/18), `shared8` (10/10), `sharedA` (8/8), `shared_err` (6550/6550), `shell2` (45/47), `shell7` (909/909), `shellB` (5/5), `stmtvtab1` (7/7), `thread001` (51/51), `thread002` (14/14), `thread005` (502/502), `thread1` (23/23), `thread2` (17/17), `tkt-3fe897352e` (4/4), `tkt-fc62af4523` (6/6), `tkt2565` (30/30), `vtab2` (18/18), `vtabH` (26/26), `zipfile` (157/157), `zipfile2` (88/88), `zipfilefault` (247/247), 9 `no-result` dosyası (`alias`, `memleak`, `qrf04`, `soak`, `win32*`) ve faultsim toplamları.
  - **`d32`'ye göre yakalanan 5 yeni gerileme (kök nedenleri belirlendi, Tur 17'de kapatılacak):**
    1. `alter.test` (122/122 → 115/122, `alter-11.2..11.10`): `%c6%c6` / `%81%82%83` ham UTF-8 dışı sütun adlarında `ALTER TABLE ADD COLUMN` şema yeniden yazımı.
    2. `dbstatus.test` (147/153 → 135/153, `dbstatus-3.*.b`): Tur 5 `Program`/`Vdbe` `MemGuard` sonrası `SQLITE_DBSTATUS_STMT_USED` (`status.c:299`) `0` döndürmeye devam ettiği için `$nStmt1 == $nFree` eşleşmemesi (kapatılınca `dbstatus.test` tekrar `bilinçli sapma` sınıfına döner).
    3. `memsubsys1.test` (23/23 → 22/23, `memsubsys1-4.5`): tekil `Program`/`Vdbe` `MemGuard` ayırmasının `SQLITE_STATUS_MALLOC_SIZE` tepe değerini `>= 9000` yapması (C'de `Vdbe`, `aOp`, `aMem` ayrı bloklardır).
    4. `tableapi.test` (30/30 → 36/38, `tableapi-7.transient.0/1`): `sqlite3_get_table` hazırlama aşamasındaki geçici `NoMem` yayılımı.
    5. `walvfs.test` (34/34 → 33/34, `walvfs-3.2`): `xWrite` içinde kalıcı OOM (`-repeat 0`) + `sqlite3_interrupt` sonrası `PRAGMA wal_checkpoint` dönüşünde `out of memory` yerine `interrupted` dönmesi (`db->mallocFailed` / `sqlite3ApiExit` önceliği).
  - **Kalan 19 `fark` dosyasının tam dökümü:**
    - 5 yukarıdaki `d33` gerilemesi (`alter`, `dbstatus`, `memsubsys1`, `tableapi`, `walvfs` → Tur 17);
    - 3 C'nin kendi tohumlanmamış `/dev/urandom` PRNG sayısına bağlı `pass/pass` dosyası (`crash` 881 vs 917, `fts5bigtok` 300 vs 304, `savepoint4` 3398 vs 3402 — `0` hata);
    - 5 düz `cbin/sqlite3` profil farkı — Rust CLI C `sqlite3_ext` ile eşit olup düz C `cbin/sqlite3`'ten daha çok test geçiriyor (`expert1` 131/131, `recover` 20/20, `shell2` 45/47, `shell7` 909/909, `shellB` 5/5);
    - 6 belgeli kullanıcı kararı / C ayırıcı / FFI kapsam maddesi (`loadext2`, `lookaside`, `ptrchng` `ifcapable lookaside`, `mem5`, `mutex1`, `mutex2`).
- **`cargo test --workspace` (`d33`):** `08cc39a9`'da **49** (`48` Y-01 + `1` `prepare_v1_v2_utf8_tail_and_unstepped_handle_semantics`); Tur 14 `038c0167` ile `10/10 PASS` doğrulandı (**Y-01 dışı `0` hata**).
- **CLI (`d33-sql`, 31 `.sql` betiği):** **31/31 = %100 `ok` (`0` hata)**!
- **Tur 14 + Tur 15 (`03813c33`, `main` `24da1f2d`):** `fts3fault` (`636/636` non-OOM = C), `dbpagefault` (`92/92` non-OOM = C), `sortfault` (`6374/6374` non-OOM = C), `walfault` (`13.2/13.3` + izole non-OOM `0` fark), `pagerfault` (`pf2/16/17b/17e/34` + izole non-OOM `0` fark) ve `fts3rnd` (`129,480` non-OOM = C) tamamlandı.
- **Tur 16 (`c1f922d6`, `main` `591cfb79`):** `F5.2` (Adler-32 + RFC 1950 `zlib` + `ext-sqlar` + CLI `.archive`/`.ar`/`-A`/`-zip`/`.open --zip`) tamamlandı (`shell8.test` 30/30 = C, C ↔ Rust SQLAR ve ZIP bayt-bayt eşit, `sqliters-cli` 100/100 PASS).
- **Tur 17 (`edf49d49`, `main` `8be2d209`):** `d33`'teki **5 gerilemenin tamamı kapatıldı**: `alter.test` **122/122 = C**, `dbstatus.test` **147/153** (`3.*.b` 12/12 PASS → tekrar `bilinçli sapma`), `memsubsys1.test` **23/23 = C**, `tableapi.test` **40/40 PASS (0 hata → tekrar `kapsam eksik`)**, `walvfs.test` **34/34 = C** (`capi3.test` **256/256 = C** korundu).
- **Tur 18 (`f6e891fa`, `main` `1ecc30c5`):** `SQLITE_ENABLE_BYTECODE_VTAB` (`bytecode-vtab`, `vdbevtab.c` `bytecode` & `tables_used`, `fkey08/09.sql` + `misc004/005.sql` 0 hata), `SQLITE_ENABLE_UNKNOWN_SQL_FUNCTION` (`unknown-sql-function`) ve `SQLITE_ENABLE_ORDERED_SET_AGGREGATES` (`ordered-set-aggregates` `WITHIN GROUP`, `percentile.test` 215/215 PASS) port edildi.
- **Tur 19 (`7636c542`, `main` `b006cd8b`):** `DbInfo.sharable` (`OP_TableLock`) C `sqlite3BtreeOpen` ile hizalandı (`:memory:` `bytecode()` C `testfixture` ile bayt-bayt eşit); `hidden-columns` (`hidden.test` 28/28), `offset-sql-func` (`func6.test` 11/11, `offset1.test` 27/27), `update-delete-limit` (`wherelimit` 60/60, `wherelimit2` 33/33, `wherelfault` 245/245) ve `normalize` (`normalize.test` 69/69, CLI `.trace --normalized`) port edildi.
- **Tur 20 (`72bdee8f`, `main` `52b07273`):** `cursor-hints` (`cursorhint` 21/21, `cursorhint2` 16/16), `null-trim` (C `-DSQLITE_ENABLE_NULL_TRIM` ile disk `.db` baytları birebir eşit), `qpsg`, `costmult`, `column-used-mask` ve `column-metadata` (sanal tablolar + `sqlite3_column_{database,table,origin}_name[16]` + CLI `.stats stmt`; `colmeta` 51/51, `capi2` 144/144, `capi3` 292/292, `capi3c` 320/320, `thread004` 2/2) port edildi (varsayılan `PRAGMA compile_options` 0 sızıntı).
- **Tur 21 (`0770be44`, `main` `7e964ae5`, `F4.1` `[x]`):** `SQLITE_ENABLE_STAT4` (`stat4`, varsayılan kapalı Cargo feature'ı, 0 sızıntı) uçtan uca port edildi: 13/13 doğrudan STAT4 süiti (`analyze3/5/6/8/9/D/E/F/G`, `skipscan5/6`, `tkt-cbd054fa6b`, `whereJ`) **548/548 PASS**, 18/18 koşullu `ifcapable stat4` süiti **1584/1584 PASS**, `wherelimit3` **5/5 PASS**, ve canlı C `-DSQLITE_ENABLE_STAT4` ile `sqlite_stat4` örneklem kayıtları + EQP **%100 bayt-bayt eşit**.
- **Tur 22 (`3bf49e1e`, `main` `ddaade81`, `F4.3` & `F4.7` `[x]` — `OZELLIKLER.md` §2.1 19/19 tamam):** `stmt-scanstatus` (`scanstatus` 62/62, `scanstatus2` 23/23, CLI `.scanstats on|est`), `sorter-references` (`sorterref` 8/8, trunk `07c55dd` & `ff62274`, CLI `-sorterref`), `explain-comments` (`EXPLAIN` & `bytecode()` `comment` sütunu, `explain_tests` 5/5 PASS) ve `tuning` (27/27 `Tuning(D,ID)` noktası, CLI `.testctrl tune`) port edildi (varsayılan `PRAGMA compile_options` 0 sızıntı).
- **Tur 23 (`654a2524`, `main` `96b93939`, §2.3 depolama & eşzamanlılık + `F2.3` `e485cae`/`4460306`):** `snapshot` (`snapshot` 126/126, `snapshot2` 32/32, `snapshot3` 17/17, `snapshot4` 5/5, `snapshot_up` 22/22, `snapshot_fault` 352/352), `unlock-notify` (`notify1` 272/272, `notify2` 19/19, `notify3` 33/33), `memory-management` (`softheap1` 7/7, `memdb` 333/333), `8-3-names` (`8_3_names` 19/19), `oversize-cell-check`, `uri-00-error` (`uri` 104/104, `uri2` 21/21), `corrupt-pgno` ve `sorter-mmap` port edildi (varsayılan `PRAGMA compile_options` 0 sızıntı).
- **Tur 24 (`8521871e`, `main` `cb32edb3`, `F4.13` `[x]` + §2.3 VFS/depolama & `F2.3` `1a4affa`/`fe0b2bc`):** `VdbeOp` `op_comments` yan tablosu (`memsubsys1.test` **23/23 = C**, Clippy 0 uyarı), `kvvfs` (`os_kv.c` + trunk `033e67e` & `9621574`, canlı C `-DSQLITE_OS_KV_OPTIONAL` ↔ Rust çift yönlü %100 eşit), `atomic-write`/`batch-atomic-write` + trunk `1a4affa` (`atomic3.test` 9/9), `SQLITE_FCNTL_NULL_IO` + trunk `fe0b2bc` (`unix_nullio1_fe0b2bc` 1/1), `vfstrace` (`PRAGMA vfstrace`, CLI `-vfstrace`), `multiplex` (CLI `-multiplex`, `multiplex2` 8/8, `multiplex4` 14/14), `filestat` (`sqlite_filestat`) ve `walstat` (`sqlite_walstat`) port edilip doğrulandı (varsayılan `PRAGMA compile_options` 0 sızıntı).
- **Tur 25 (`a3326e5d`, `main` `efcc6605`, `F5.4` `[x]` — 4 bağımsız araç tamam):** `dbhash` (`3ffccae4`: UTF-8/UTF-16le & farklı `page_size` C `dbhash` ile aynı SHA-1), `sqldiff` (`5befa90f`: SQL + ikili `--changeset` C ile %100 bayt-bayt eşit, **`sqldiff1.test` 22/22 PASS**, **`sessiondiff.test` 3/3 PASS**), `sqlite3_analyzer` (`3216df28`: varsayılan/`--pageinfo`/`--stats` C ile `0` satır fark) ve `sqlite3_rsync` (`de817983`, `d828f2b9`: **`rsync1..6.test` 6/6 = 253/253 PASS**, C ↔ Rust çift yönlü kablo protokolü %100 uyumlu; varsayılan `PRAGMA compile_options` `0` sızıntı) port edilip doğrulandı.
- **Tur 26 (`8244ec66`, `main` `e3971e5f`, `F2.20` `[x]` & `F4.6` `[x]` — `9c488afe` hizalaması + `ext/rbu` tamam):** `F2.20` (`d277650d → 9c488afe`, `159b7da9`: `5f0981a` `SQLITE_DEFAULT_CTES=50000`/`SQLITE_MAX_CTES=1000000` `with2` **78/78**, `sandbox1.sql` **13/0**; `9c488af` `sqlite3FpDecode` `fptest01.sql` **18/0**; `SQLITE_SOURCE_ID` + `FTS5_SOURCE_ID` `0` fark) ve `F4.6` `ext/rbu` (`780affac`, `766b2411`, `ac2597a5`: `rbu_vfs.rs` + `core/src/rbu/` + `rbu_cmds.rs` + bağımsız `rbu` CLI aracı; `--features rbu` altında **43/43 etkin `ext/rbu/*.test` süiti = 38.358/38.358 PASS**, varsayılan `PRAGMA compile_options` `0` sızıntı) port edilip doğrulandı.
- **Ham sonuçlar:** `target/c-ref-runs/d33*`, `target/c-ref-runs/bin/d33-08cc39a9/`.

## d34 (`main` `dd1bcd4e`, referans `9c488afe`, 2026-12-24) ve Tur 27–31 (`05b81fc6`, `455b28dd`, `660aeb7a`, `e83973bd`, `411ecd7d`)

Tam denetim (`d34`): Tur 14–26 birleştirmeleri + F2.20 C referans yenilemesi (`d277650d` → `9c488afe6367398d55235aa8cc542c7fada4f2d0`, 3.56.0, fossil `20e58403`, 2026-12-23 20:54:27 UTC; 1554 Tcl dosyası, CLI `.sql` betikleri, bağımsız C/Rust araçları `dbhash`/`sqldiff`/`sqlite3_analyzer`/`sqlite3_rsync` yerinde).

- **Rust (`d34`, dondurulmuş ikililer `d34-dd1bcd4e`, JOBS=4, TIMEOUT=3000; `backup_ioerr` tek başına 81376/81376 = C):**
  - **C ile eşit: 1408** (`d33`: 1407, `d32`: 1379, `k13`: 1370), **bilinçli sapma: 3** (`dbstatus`, `pcache2`, `utf16align`), **kapsam eksik: 127**, **fark: 16**; **1236 etkin dosya C ile tam eşit** (`d33`: 1226, `d32`: 1207, `k13`: 1204, `d31`: 1134).
  - **`d33`'teki 5 yeni gerilemenin tamamı sıfırlandı:** `alter.test` **122/122 = C**, `memsubsys1.test` **23/23 = C**, `walvfs.test` **34/34 = C**, `dbstatus.test` **147/153** (`bilinçli sapma`), `tableapi.test` **40/40 pass** (`kapsam eksik`).
  - **Yeni etkinleşen ve C ile birebir eşitlenen süitler (+10 etkin dosya):** `sqldiff1` (**22/22 = C**), `ext/session/sessiondiff` (**3/3 = C**), `rsync1` (**67/67 = C**), `rsync2` (**44/44 = C**), `rsync3` (**35/35 = C**), `rsync4` (**52/52 = C**), `rsync5` (**23/23 = C**), `rsync6` (**32/32 = C**), `with2` (**78/78 = C**).
  - **Kalan 16 `fark` dosyasının tam dökümü:**
    - 6 düz `cbin/sqlite3` profil farkı — Rust CLI (`cli-ref`) düz C `cbin/sqlite3`'ten daha çok test geçiriyor (`expert1` 131/131, `recover` 20/20, `shell2` 45/47, `shell7` 1055/1055, `shell8` 30/30, `shellB` 5/5);
    - 3 C'nin tohumlanmamış `/dev/urandom` PRNG sayısına bağlı `pass/pass` dosyası (`crash` 881 vs 902, `fts5bigtok` 300 vs 296, `savepoint4` 3398 vs 3402 — `0` hata);
    - 6 belgeli `F4.12` C ayırıcı / `.so` FFI / C mutex dosyası (`loadext2`, `lookaside`, `ptrchng`, `mem5`, `mutex1`, `mutex2`);
    - **Tüm 1554 dosyadaki tek gerçek alt test farkı:** `rtreefuzz001.test` (`9/10`, `rtreefuzz001-500` → Tur 29A `8a0b1ce9` / `660aeb7a` ile **10/10 = C** kapatıldı!).
- **`cargo test --workspace` (`d34`):** **48** (yalnız 48 Y-01; **Y-01 dışı `0` hata**).
- **CLI (`d34-sql`, tüm `.sql` betikleri):** **%100 `ok` (`0` hata, yeni `fptest01.sql` 18/0 dahil)**!
- **Tur 27 (`b5b5eaa7`, `main` `05b81fc6`, `F4.10` `[x]` — `ext/vec1` tamam):** `ext/vec1/vec1.c` (13.333 satır, v0.8) varsayılan kapalı `vec1` Cargo feature'ı altında saf güvenli skaler Rust (`sqliters-core/src/vec1/`, R+ `membudget`, `0` sızıntı) olarak port edildi: **55/55 `vec1*.test` süiti = 14.036/14.036 PASS (0 hata, 10 `vec1fault1..A` dahil)**, canlı C `vec1.so` ile %100 eşit.
- **Tur 28 (`75d4e364`, `main` `455b28dd`, `F2.5`, `F2.6`, `F4.9`, `C-46` `[x]`):** `memstatvtab` (`sqlite_memstat`), `ext-fossildelta` (`fossildelta.clitest` **13/13 PASS**), `debug` `PRAGMA vdbe_trace`/`parser_trace` + `SQLITE_DBCONFIG_VDBE_TRACE`, `treetrace` (`treeview.c`) & `wheretrace`, `iotrace` (CLI `-iotrace`), `sqllog` (`sqllog.test` **7/7 PASS**), `api-armor` + `F2.3` `ef1ce9f`, `C-46` `fp_digits`/`dualrep()` (`fpconv1` **10/10 = C**, `fpdigits.clitest` **8/8 PASS**), CLI `.open --deserialize --readonly` ve `.selftest` port edilip doğrulandı (varsayılan `PRAGMA compile_options` `0` sızıntı).
- **Tur 29 (`ce94c16b`, `main` `660aeb7a`, `rtreefuzz001` 10/10 = C + Faz 3 `F3.1`–`F3.9` `[x]`):** `Column::z_cn_name_raw` `SELECT *` genişletmesinde korunarak **`rtreefuzz001.test` 10/10 = C** kapatıldı (**1554 Tcl dosyasının tamamında gerçek alt test hatası `0`**); statik `SQLITE_REFERENCE_COMPILE_OPTIONS` kaldırılıp dinamik `ctime.c` + `option_env!("SQLITE_*")` + `sqlite_options(...)` senkronizasyonu (`F3.2`, `F3.3`), **61 varsayılan açık `SQLITE_OMIT_*` Cargo feature'ı** + derleme kapıları + `profile_probe` (`F3.1`, `F3.4`, `F3.5`), `tools/c-ref/feature_inventory.py` (`ENABLE 49/65, OMIT 61/68, 159 Cargo feature`, `F3.9`) ve `tools/c-ref/check-profiles.sh` (**4/4 profil `bare`, `cli-ref`, `full`, `minimal` canlı `gcc` C derlemesine karşı `0` fark**, varsayılan `compile_options` `0` fark, `ctime` 90/90, `memsubsys1` 23/23, `pragma` 235/235; `F3.6`, `F3.7`) tamamlandı.
- **Tur 30 (`30f64337`, `main` `e83973bd`, `setlk-timeout` `F4.8` + `F1.12`–`F1.15` + `F5.5`/`F6.5` `[x]`):** `SQLITE_ENABLE_SETLK_TIMEOUT` (`setlk-timeout`, `f301acef`: `walsetlk` 50/50, `walsetlk2` 21/21, `walsetlk3` 6/6, `walsetlk_recover` 5/5, `walsetlk_snapshot` 6/6, `walroshm` 21/21 PASS; `check-profiles.sh` 4/4 `0` fark), `F1.12`–`F1.15` eski `progress_op_count` / `SQLITERS_VDBE_EXEC` / `VdbeVm` temizliği (`cf8921fc`: `0` eşleşme, `group46` PASS) ve `F6.5` `tools/c-ref/safety_audit.py` + `sys/localtime.rs` yalıtımı (`6505d0d8`: 12/12 `Cargo.toml`'da `0` harici crate, 938 sys-dışı dosyada `0` `unsafe`, `sys/` içinde 76/76 `%100 // SAFETY:`, `6/6 *.clitest` ve `shell1..shellB` PASS) tamamlandı.
- **Tur 31 (`9ac71ace`, `main` `411ecd7d`, `F5.1` son CLI komutları `.auth`/`.vfs*` + `shell_exec` tek-yol + son 7 taşınabilir `ENABLE_*` feature'ı `[x]`):** `sqliters-cli` içindeki son 2 `unsupported` nokta komutu (`.auth`, `.vfsinfo`/`.vfslist`/`.vfsname`) port edilerek `fn unsupported(...)` silindi (`a45449b7`), `shell_exec` içindeki 216 satırlık eski C-dışı `execute_batch` kısayolu kaldırıldı (`9ac71ace`, `SQL_AUTH` `2>&1` ve `.vfs*` canlı C `sqlite3_ext` ile `0` fark) ve kalan son 7 taşınabilir `SQLITE_ENABLE_*` feature'ı (`percentile`, `stmtvtab`, `expensive-assert`, `internal-functions`, `module-comments`, `multithreaded-checks`, `orderedsetfunc`, `f53e5068`: `ENABLE 57/65 mapped, OMIT 61/68 mapped, 167 Cargo feature`, `check-profiles.sh` 4/4 `0` fark) tamamlandı.
- **Ham sonuçlar:** `target/c-ref-runs/d34*`, `target/c-ref-runs/bin/d34-dd1bcd4e/`.

## d35 (`main` `6037a23b` + `52375dec`, referans `9c488afe`, 2026-12-24 — Faz 1–6 Kapanış Denetimi ve Faz U)

Tam denetim (`d35`): Tur 27–31 birleştirmeleri (`vec1`, `memstatvtab`/`fossildelta`/`F4.9`/`F2.6`/`F2.5`/`C-46`, `rtreefuzz001-500` + Faz 3 dinamik `ctime.c` + 61 `SQLITE_OMIT_*` + `check-profiles.sh`, `setlk-timeout` + `F1.12`–`F1.15` + `safety_audit.py` + `sys/localtime.rs`, CLI `.auth`/`.vfs*` + `shell_exec` tek-yol temizliği + son 7 taşınabilir `ENABLE_*` feature'ı, toplam `167` Cargo feature) ve `52375dec` `UnixShmSession` düzeltmesi sonrası kapanış denetimi (referans `9c488afe6367398d55235aa8cc542c7fada4f2d0`, 3.56.0, fossil `20e58403`; 1554 Tcl dosyası, 30 CLI `.sql` betiği).

- **Rust (`d35`, dondurulmuş ikililer `d35-6037a23b` + `52375dec` `walthread` doğrulaması, JOBS=5, TIMEOUT=3000; `backup_ioerr` tek başına 81376/81376 = C):**
  - **C ile eşit: 1409** (`d34`: 1408, `d33`: 1407, `d32`: 1379, `k13`: 1370), **bilinçli sapma: 3** (`dbstatus`, `pcache2`, `utf16align`), **kapsam eksik: 127** (127/127 `pass/pass` R+ `bellek-sayi` → Faz G), **fark: 15**; **1373 tam geçen dosya, 1237 etkin dosya C ile tam eşit** (`d34`: 1236, `d33`: 1226, `d32`: 1207, `d1`: 818).
  - **`d34`'teki son tek gerçek alt test farkı kapatıldı:** `rtreefuzz001.test` **10/10 PASS = C**; ayrıca `d35` sırasında yakalanan `setlk-timeout` kapalı derlemedeki `UnixShmNode.state` mutex erken bırakma yarışı `52375dec` ile kapatılarak `walthread.test` **57/57 PASS = C** ve `phase1_vfs_shm_safety` **13/13 PASS** doğrulandı.
  - **Kalan 15 `fark` dosyasının tam dökümü (tüm 1554 Tcl süitinde gerçek alt test hatası `0`!):**
    - 6 `cli-ref` profil farkı — Rust CLI düz C `cbin/sqlite3`'ten fazla test geçiriyor (`expert1` 131/131, `recover` 20/20, `shell2` 45/47, `shell7` 1055/1055, `shell8` 30/30, `shellB` 5/5);
    - 3 tohumlanmamış `/dev/urandom` PRNG sayısına bağlı `pass/pass` dosyası (`crash` 881/881, `fts5bigtok` 300/300, `savepoint4` 3398/3398 — `0` hata);
    - 6 belgeli `F4.12` C ayırıcı / `.so` FFI / C mutex kullanıcı kararı dosyası (`loadext2`, `lookaside`, `ptrchng`, `mem5`, `mutex1`, `mutex2`).
- **`cargo test --workspace` (`d35` + `52375dec`):** **48** (yalnız 48 Y-01; **Y-01 dışı `0` hata**).
- **CLI (`d35-sql`, 30 `.sql` betiği):** **30/30 = %100 `ok` (`0` hata)**!
- **Derleme profilleri ve güvenlik denetimi:** `tools/c-ref/check-profiles.sh` **4/4 profil (`bare`, `cli-ref`, `full`, `minimal`) canlı `gcc` C derlemesine karşı `0` fark** (`ENABLE 57/65`, `OMIT 61/68`, `167` Cargo feature); `tools/c-ref/safety_audit.py` **12/12 `Cargo.toml` `0` harici crate, 938 sys-dışı dosya `0` `unsafe`, `sys/` 76/76 `%100 // SAFETY:` PASS**.
- **Faz U (`948c6c55`):** `docs/upstream/hata-istek-listesi.md` (`611/611` `[bugs:...]` + 28 açık hata/şikâyet/istek) ve `docs/upstream/on-rapor.md` (`FU.4` 23 maddelik önceliklendirilmiş karar gündemi) tamamlandı.
- **Ham sonuçlar:** `target/c-ref-runs/d35*`, `target/c-ref-runs/bin/d35-6037a23b/`.
