# Durum ve devir defteri

Bu dosya, işin nerede olduğunu gösteren tek yerdir. Her commit'ten sonra güncellenir. Yeni bir ajan buradan devam eder.

## Son durum

- **Dal:** `tek-c-yolu`. `c-esligi-acik-maddeler@775194a`'dan açıldı; eski dal olduğu gibi duruyor.
- **Faz:** 1. F1.1 tamam.
  - F1.3: bütün CREATE/DROP, CREATE TABLE AS, CREATE VIRTUAL TABLE, sanal tablo DROP'u ve ANALYZE makinede. ALTER kalıyor.
  - F1.4: ATTACH/DETACH ve VACUUM makinede.
  - F1.5: PRAGMA'ların hemen hepsi makinede.
  - F1.7: UTF-16 veritabanları makinede; yalnız uygulama collation'ı kayıtlıyken motor.
  - Faz 2'den 7 trunk düzeltmesi port edildi.
- **C referansı:** trunk `5af112c8` / 3.55.0 (`docs/REFERANS_C.md`).
- **Koşucu:** `tools/c-ref/` (tek hat).
- **Son tek yol denetimi:** d7 (819 dosya C ile tam eşit; `cargo test` 82 başarısızlık, REINDEX düzeltmesinden sonra), `benchmarks/tek-c-yolu/denetim.md`.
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

1. **ALTER TABLE'ı C yoluna almak (F1.3'ün kalanı, sayaçta 68 dosya). Adımlar `docs/YOL_HARITASI.md`'de (F1.3, "ALTER TABLE C yolunda").** Kod üreteci `alter.rs`'te ALTER'ın kendi kodunu üretiyor. Eksikler:
   - **alter.c'nin SQL fonksiyonları:** `renameTableFunc`, `renameColumnFunc`, `renameTestFunc`, `dropColumnFunc`, `renameQuotefixFunc`. Bunlar ayrıştırıcının `PARSE_MODE_RENAME` kipinde token eşlemesine (`sqlite3RenameTokenMap`/`sqlite3RenameExprUnmap`/`renameTokenFind`), `renameEditSql`'e ve deyim yürüyücülerine (`renameWalkTrigger`, `renameColumnExprCb`, …) dayanıyor. Bu düzenek kod üretecinde yok; motorun kendi ALTER'ı ayrı bir uygulama. Önce ayrıştırıcıda token eşleme port edilecek, sonra fonksiyonlar. Makine bunları analyze_c/attach_c'deki gibi işaretli FuncDef'lerle çağıracak.
   - **Makinede:** tam `OP_ParseSchema` (P4 boş, p5 – `renameReloadSchema`), `OP_VRename` (sanal tablo `xRename`), `OP_SqlExec` (ADD COLUMN'un CHECK doğrulaması; iç içe yürütme, C-01).
2. **Diğer kalanlar (sayaç: `target/c-ref-runs/d6-routes.md`, deyim örnekleri `SQLITERS_ROUTE_SQL=1` ile):**
   - "generator: sqlite_stat1 was written and not re-read by ANALYZE" (100 deyim);
   - ~~`rtreecheck()`~~: 2026-12-03'te makineye alındı (ikinci deneme). Fonksiyon `call_function` yolundan çağrılıyordu.
   - `lock_status` ve hata ayıklama pragmaları (Faz 3, `SQLITE_DEBUG`);
   - yetkilendirici (F1.6, C-03);
   - REINDEX;
   - "open blob handle".
   - Hata senaryolarında (BUSY, IOERR) motorda sayılan deyimler var. Nedeni: okuma işlemi VM'den önce çekirdekte açılıyor; C'de `OP_Transaction`'da. Bu, motorun kaldırılması (F1.12) ile birlikte VM'e taşınacak.
3. **Ölçüm.**
   - Son tam denetim: d7. Sonraki tam denetim 5–9 adım sonra. Denetim sırasında makinede başka ağır iş koşulmaz; süre karşılaştırması bozuluyor.
   - Uzun koşulardan önce `tools/c-ref/freeze.sh <etiket>`.
   - Paralel geliştirme gerekirse ayrı worktree (`sqlite` için sembolik bağ; test ikilileri `target/c-ref-runs/bin/<etiket>/` altında birlikte).
4. **Workspace testleri:** bilinen başarısızlıklar `target/c-ref-runs/d7-cargo-fails.txt` (87; bunlardan 5 group64 REINDEX testi 07e221c ile düzeldi).

## Yarım iş

**ALTER portu, adım 4: ALTER deyimlerini makineye almak.**

Adım 3 tamam:
- `sqliters_codegen::rename`'de alter.c'nin beş fonksiyonu var (b30effa).
- Makine bunları host üzerinden çalıştırıyor (3481e55): `VdbeHost::alter_function` → `cgen::run_alter_function`. `DbState` ile bağlantıdan ya da `ExecContext`'ten aynı bayraklı `Db` kuruluyor.
- alterqf'in `sqlite_rename_quotefix` çağrıları makinede (14/14).

ALTER deyimleri hâlâ motorda ("not routed: AlterTable"). Sıradakiler:
- `Stmt::AlterTable`'ı yazma yoluna eklemek (`lib.rs` `c_write_of`, `vdbe_host.rs` `machine_write_program`);
- üretilen programdaki opcode'ları portlamak: `OP_ParseSchema` (P4 boş, p5 = INITFLAG_Alter*: hata metni "after rename" vb.), `OP_VRename`, `OP_SqlExec` (C-01; ADD COLUMN'un CHECK/NOT NULL denetimi);
- trunk'ın kısıt fonksiyonları (`sqlite_add_constraint`, `sqlite_find_constraint`, `sqlite_drop_constraint`, `failConstraintFunc`, `checkTypeFunc`).

C, yeniden adlandırma belirtecini işaretçiye bağlar. Bir ad başka bir yapıya taşınırken Rust'ta açık remap gerekir (expr.c 2158, build.c `sqlite3SrcListAppendList`, parse.y seltablist, selectExpander). Yeni bir taşıma görülürse aynı yol izlenir.

## Karar bekleyen konular

- **Sıradaki görüşme (Faz U):** Tam C eşliği sağlanınca SQLite hata, şikâyet ve istek listesi ile ön rapor hazırlanır ve kullanıcıyla görüşülmek üzere sıraya konur. Kullanıcı kararı 2026-12-02: o noktaya kadar iş durmadan sürer.

Kullanıcı konuları teker teker konuşmak istiyor. Açık kararlar:

- `ICU`, `MEMSYS3/5`, `LOAD_EXTENSION` için yaklaşım (`docs/OZELLIKLER.md`, "karar" satırları).
- `simd`/`asm` performans izleri (`docs/ILERI_SURUM.md` §D): yalnız yaprak crate'te `core::arch` izni.
- PGO için `llvm-tools` kurulumu.
