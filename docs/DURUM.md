# Durum ve devir defteri

Bu dosya, işin nerede olduğunu gösteren tek yerdir. Her commit'ten sonra güncellenir. Yeni bir ajan buradan devam eder.

## Son durum

- **Dal:** `tek-c-yolu`. `c-esligi-acik-maddeler@775194a`'dan açıldı; eski dal olduğu gibi duruyor.
- **Faz:** 1. F1.1 tamam; F1.3'te CREATE TABLE makinede. Faz 2'den 6 trunk düzeltmesi port edildi.
- **C referansı:** trunk `5af112c8` / 3.55.0 (`docs/REFERANS_C.md`).
- **Koşucu:** `tools/c-ref/` (tek hat).
- **Son tek yol denetimi:** d1 (`1fb8ca6`), `benchmarks/tek-c-yolu/denetim.md`.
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

1. **F1.3 DROP TABLE / DROP INDEX / DROP VIEW / DROP TRIGGER makinede.**
   - Makinede `OP_Destroy` port edilecek. C'deki karşılıkları: `sqlite3BtreeDropTable`; autovacuum'da kök taşınırsa `sqlite3RootPageMoved` ve `resetSchemaOnFault`; `nVdbeRead > nVDestroy+1` ise SQLITE_LOCKED.
   - `OP_DropTable`, `OP_DropIndex` ve `OP_DropTrigger` port edilecek (`sqlite3UnlinkAndDelete*`).
   - Bunlar için `VdbeHost`'a yeni yöntemler gerekiyor; `WriteHost` bunları çekirdek kataloğuna uygulayacak.
   - Yönlendirme listeleri: `lib.rs` `c_write_of` ve `vdbe_host.rs` `machine_write_program`.
2. **Sonra:**
   - CREATE VIEW/TRIGGER/VIRTUAL TABLE, ALTER (F1.3);
   - `integrity_check` ve PRAGMA'lar (F1.5);
   - EXPLAIN (F1.11);
   - imposter kipi (C-30).
3. **Ölçüm düzeni.**
   - Uzun koşudan önce `tools/c-ref/freeze.sh <etiket>` ile ikililer dondurulur; tclsuite, testfixture ve sqliters birlikte kopyalanır.
   - Son tam denetim: d1, düzeltilmiş hâliyle 818 dosya C ile tam eşit.
   - `bae3a2b`'den sonra 5–9 açık daha kapanınca yeni tam denetim yapılır.
4. **Workspace testlerinde bilinen başarısızlıklar:**
   - T-01…T-06, Y-01…Y-05, M-11;
   - liste: `target/c-ref-runs/ct-cargo-fails.txt`, eksi bu commit'lerde düzelen iki test.

## Yarım iş

Yok.

## Karar bekleyen konular

- **Sıradaki görüşme (Faz U):** Tam C eşliği sağlanınca SQLite hata, şikâyet ve istek listesi ile ön rapor hazırlanır ve kullanıcıyla görüşülmek üzere sıraya konur. Kullanıcı kararı 2026-12-02: o noktaya kadar iş durmadan sürer.

Kullanıcı konuları teker teker konuşmak istiyor. Açık kararlar:

- `ICU`, `MEMSYS3/5`, `LOAD_EXTENSION` için yaklaşım (`docs/OZELLIKLER.md`, "karar" satırları).
- `simd`/`asm` performans izleri (`docs/ILERI_SURUM.md` §D): yalnız yaprak crate'te `core::arch` izni.
- PGO için `llvm-tools` kurulumu.
