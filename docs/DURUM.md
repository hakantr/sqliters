# Durum ve devir defteri

Bu dosya, işin nerede olduğunu gösteren tek yerdir. Her commit'ten sonra güncellenir. Yeni bir ajan buradan devam eder.

## Son durum

- **Dal:** `tek-c-yolu`. `c-esligi-acik-maddeler@775194a`'dan açıldı; eski dal olduğu gibi duruyor.
- **Faz:** 1. F1.1 tamam.
  - F1.3: bütün CREATE/DROP, CREATE TABLE AS, CREATE VIRTUAL TABLE, sanal tablo DROP'u ve ANALYZE makinede.
  - F1.5: sabit satırlı, okuyan ve başlık yazan PRAGMA'lar, integrity_check, wal_checkpoint ve incremental_vacuum makinede.
  - Faz 2'den 6 trunk düzeltmesi port edildi.
- **C referansı:** trunk `5af112c8` / 3.55.0 (`docs/REFERANS_C.md`).
- **Koşucu:** `tools/c-ref/` (tek hat).
- **Son tek yol denetimi:** d4 (819 dosya C ile tam eşit), `benchmarks/tek-c-yolu/denetim.md`.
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

1. **F1.4: ATTACH/DETACH makinede.**
   - Kod üreteci `codeAttach`'i üretiyor: `sqlite_attach`/`sqlite_detach` çağrısı ve `OP_Expire`.
   - Yapılacak:
     - motorun `exec_attach_database`/`exec_detach_database`'ini değer alan `attachFunc`/`detachFunc` portlarına ayırmak;
     - makinede bu iki FuncDef'i `analyze_c` gibi işaretle ayırıp (`FuncDef.user_data`) bağlantı bağlamıyla çağırmak (`Program::needs_connection`).
2. **F1.5'in kalanı:**
   - `journal_mode` değişimi: C'nin `OP_JournalMode` sırası (`sqlite3PagerCloseWal`, `sqlite3BtreeSetVersion`, `sqlite3PagerSetJournalMode`) pager'a port edilecek.
   - `lock_status` ve hata ayıklama bayrakları (Faz 3).
   - `default_synchronous` (C'de olmayan pragma), argümansız `table_info`, `index_xinfo`, `data_version`.
3. **Sonra:**
   - VACUUM (`OP_Vacuum`, `OP_SqlExec`);
   - ALTER (tam `OP_ParseSchema`, p5; `OP_VRename`);
   - REINDEX;
   - yetkilendirici (F1.6), UTF-16 (F1.7), uygulama collation'ları (F1.8).
4. **Ölçüm.**
   - Son tam denetim: d4 (`benchmarks/tek-c-yolu/denetim.md`). Sonraki tam denetim 5–9 adım sonra.
   - Uzun koşulardan önce `tools/c-ref/freeze.sh <etiket>`.
   - Paralel geliştirme gerekirse ayrı worktree: `git worktree add ../sqliters-wt` ve `sqlite` için sembolik bağ. Test ikilileri `target/c-ref-runs/bin/<etiket>/` altında `tclsuite`, `testfixture` ve `sqliters` birlikte durmalı.
5. **Workspace testleri:** bilinen başarısızlıklar `target/c-ref-runs/d4-cargo-fails.txt`. Ondan 10'u d4'ten sonra düzeldi (9fc9769).

## Yarım iş

Yok.

## Karar bekleyen konular

- **Sıradaki görüşme (Faz U):** Tam C eşliği sağlanınca SQLite hata, şikâyet ve istek listesi ile ön rapor hazırlanır ve kullanıcıyla görüşülmek üzere sıraya konur. Kullanıcı kararı 2026-12-02: o noktaya kadar iş durmadan sürer.

Kullanıcı konuları teker teker konuşmak istiyor. Açık kararlar:

- `ICU`, `MEMSYS3/5`, `LOAD_EXTENSION` için yaklaşım (`docs/OZELLIKLER.md`, "karar" satırları).
- `simd`/`asm` performans izleri (`docs/ILERI_SURUM.md` §D): yalnız yaprak crate'te `core::arch` izni.
- PGO için `llvm-tools` kurulumu.
