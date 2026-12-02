# Durum ve devir defteri

Bu dosya, işin nerede olduğunu gösteren tek yerdir. Her commit'ten sonra güncellenir. Yeni bir ajan buradan devam eder.

## Son durum

- **Dal:** `tek-c-yolu`. `c-esligi-acik-maddeler@775194a`'dan açıldı; eski dal olduğu gibi duruyor.
- **Faz:** 1. F1.1 tamam; F1.3'te CREATE TABLE ve DROP TABLE/INDEX/VIEW/TRIGGER makinede. Faz 2'den 6 trunk düzeltmesi port edildi.
- **C referansı:** trunk `5af112c8` / 3.55.0 (`docs/REFERANS_C.md`).
- **Koşucu:** `tools/c-ref/` (tek hat).
- **Son tek yol denetimi:** d2, `benchmarks/tek-c-yolu/denetim.md`.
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

1. **F1.3: CREATE VIEW ve CREATE TRIGGER makinede (tamam, `docs/YOL_HARITASI.md`). Sırada CREATE TABLE AS ve CREATE INDEX'in artımlı `OP_ParseSchema`'sı.**
   - Kod üreteci bunlar için de `OP_ParseSchema` üretiyor (WHERE `tbl_name=… AND type!='trigger'` ve `type='trigger' AND name=…`).
   - Yönlendirme listeleri: `lib.rs` `c_write_of`, `vdbe_host.rs` `machine_write_program`.
   - `parse_schema` şimdilik yalnız CREATE TABLE için artımlı; diğer WHERE'lerde tam yeniden yükleme yapıyor. Gerekirse artımlı hâle getirilir.
2. **Sonra:**
   - CREATE INDEX'in `OP_ParseSchema`'sı da artımlı yapılabilir;
   - CREATE VIRTUAL TABLE ve sanal tablo DROP'u (`OP_VCreate`/`OP_VDestroy`, F1.10);
   - ALTER (tam `OP_ParseSchema`, p5);
   - ANALYZE (`OP_LoadAnalysis`);
   - VACUUM (`OP_Vacuum`);
   - ATTACH/DETACH;
   - `integrity_check` ve PRAGMA'lar (F1.5);
   - EXPLAIN (F1.11).
3. **Ölçüm.**
   - Son tam denetim: d2 (`benchmarks/tek-c-yolu/denetim.md`); 818 dosya C ile tam eşit.
   - Uzun koşulardan önce `tools/c-ref/freeze.sh <etiket>`.
4. **Workspace testleri:** bilinen başarısızlıkların listesi `target/c-ref-runs/d2-cargo-fails.txt` (82: T, Y, M-11 ve c_align trunk farkları).

## Yarım iş

Yok.

## Karar bekleyen konular

- **Sıradaki görüşme (Faz U):** Tam C eşliği sağlanınca SQLite hata, şikâyet ve istek listesi ile ön rapor hazırlanır ve kullanıcıyla görüşülmek üzere sıraya konur. Kullanıcı kararı 2026-12-02: o noktaya kadar iş durmadan sürer.

Kullanıcı konuları teker teker konuşmak istiyor. Açık kararlar:

- `ICU`, `MEMSYS3/5`, `LOAD_EXTENSION` için yaklaşım (`docs/OZELLIKLER.md`, "karar" satırları).
- `simd`/`asm` performans izleri (`docs/ILERI_SURUM.md` §D): yalnız yaprak crate'te `core::arch` izni.
- PGO için `llvm-tools` kurulumu.
