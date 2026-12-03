# Durum ve devir defteri

Bu dosya, işin nerede olduğunu gösteren tek yerdir. Her commit'ten sonra güncellenir. Yeni bir ajan buradan devam eder.

## Son durum

- **Dal:** `tek-c-yolu`. `c-esligi-acik-maddeler@775194a`'dan açıldı; eski dal olduğu gibi duruyor.
- **Faz:** 1. F1.1 tamam.
  - F1.3: bütün CREATE/DROP, CREATE TABLE AS, CREATE VIRTUAL TABLE, sanal tablo DROP'u, ANALYZE ve ALTER makinede. ALTER'da motora düşenler: `OP_VRename`, `sqlite_check_type()` (C-01) ve yetkilendirici (F1.6).
  - F1.4: ATTACH/DETACH ve VACUUM makinede.
  - F1.5: PRAGMA'ların hemen hepsi makinede.
  - F1.7: UTF-16 veritabanları makinede; yalnız uygulama collation'ı kayıtlıyken motor.
  - Faz 2'den 7 trunk düzeltmesi port edildi.
- **C referansı:** trunk `5af112c8` / 3.55.0 (`docs/REFERANS_C.md`).
- **Koşucu:** `tools/c-ref/` (tek hat).
- **Son tek yol denetimi:** d13 (`8e0bd1f`): 861 dosya C ile tam eşit; `cargo test` 72 başarısızlık; motora düşen deyim 653. Ayrıntı `benchmarks/tek-c-yolu/denetim.md`'de.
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

1. **Son tam denetim: d13** (`8e0bd1f`): 861 dosya C ile tam eşit, motora düşen deyim 653. d13'ten sonra f25-kabuk'ta 30'a yakın adım birikti (RETURNING, push-down kısıtı 13, pager, fts5vocab, json.c portu c45-json dalında …).
   - **Kullanıcı önerisi (2026-12-03):** eski motor tamamen kaldırılırsa C portundaki her eksik ilk denemede hata verir. Plan: ayrı worktree'de motora düşüşü sert hataya çeviren bir derlemeyle tam denetim; çıkan listeyi nedene göre gruplayıp her grubu C'den port etmek ve o grubun motor kodunu silmek; sonunda engine.rs/compiler.rs/fast_read.rs'i kaldırmak.
2. **ALTER'ın 5. adımı: motorun ALTER'ının silinmesi** (`exec_alter_*`, yaklaşık 3000 satır).
   - C-01 ve F1.6 tarafı tamam: VRename 40f62fa, check_type 4cbb779, yetkilendirici 902ff46 / 48cbbb8 / cdf125e.
   - Ama yazma deyimleri iki düşüşte hâlâ motora gidiyor, ALTER da dahil: "UTF-16 veritabanında uygulama collation'ı" (Y-01/F1.8) ve mutasyon izi (`set_mutation_trace_enabled`, C'de yok).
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
9. **CLI betik testleri (K-06):** `tools/c-ref/run-sql.sh`. misc002 ve misc005 hatasız; misc001 6, misc003 15, misc004 51 hata. Kalanların eşlemesi (trunk check-in'i):
   - json.c → C-45 (json.c'nin tam portu; alt ajana uygun büyük iş);
   - `.testctrl fp_digits` → C-46;
   - OP_NoWriter 95635a2 (misc003 1990, misc004 211/230), ALTER RENAME bdb4429 (misc004 800–830), 02f0219 (3100/3110), 2b69ca7 (3200–3220), 5ec1156 (3501–3520), FTS5 fe3fb0a/7581db8 (misc003 1940–1942, misc004 3910–3912), median 27eb88c (kabukta percentile yok), `.recover`/`.safe` f78c5af (misc001 400–420);
   - eşlenmemiş gruplar: misc003 1000–1090, 1930; misc004 1211–1396, 2100/2110, 2220, 2300–2340, 3300.
   - C kabuğuyla koşulan test sayısı farkı `configure-cli` profilinin eksik özelliklerinden (OZELLIKLER.md).

## Yarım iş

Yok. F1.6'nın ana kısmı tamam: 16840df, 902ff46, d0a7a37. Kalanı "Sıradaki iş"te.

## Karar bekleyen konular

- **Sıradaki görüşme (Faz U):** Tam C eşliği sağlanınca SQLite hata, şikâyet ve istek listesi ile ön rapor hazırlanır ve kullanıcıyla görüşülmek üzere sıraya konur. Kullanıcı kararı 2026-12-02: o noktaya kadar iş durmadan sürer.

Kullanıcı konuları teker teker konuşmak istiyor. Açık kararlar:

- `ICU`, `MEMSYS3/5`, `LOAD_EXTENSION` için yaklaşım (`docs/OZELLIKLER.md`, "karar" satırları).
- `simd`/`asm` performans izleri (`docs/ILERI_SURUM.md` §D): yalnız yaprak crate'te `core::arch` izni.
- PGO için `llvm-tools` kurulumu.
