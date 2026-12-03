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
- **Son tek yol denetimi:** d9 (`dc9f7f4`): 827 dosya C ile tam eşit; `cargo test` 80 başarısızlık; motora düşen deyim 925. Ayrıntı `benchmarks/tek-c-yolu/denetim.md`'de. d9'dan sonra 6 açık kapandı (4cbb779 … 7eacecc).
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

1. **C-01: aynı bağlantıda iç içe yürütme (`docs/ACIK_MADDELER.md` C-01).** Makineden bağlantıya yeniden girerek bir deyim hazırlayıp adımlamak. Şunları açar:
   - `OP_SqlExec` (üretilmiş sütunlu CREATE TABLE, `PRAGMA optimize`);
   - `OP_VRename` (sanal tablo `xRename`'i iç SQL çalıştırıyor);
   - `sqlite_check_type()` (ADD COLUMN, STRICT);
   - VACUUM'un `execSql`'i;
   - ALTER'ın 5. adımı: motorun ALTER'ının silinmesi; ayrıca F1.6 yetkilendirici de gerekiyor.
   - Sayaç (wt-alter1 rotaları): "fallback: opcode SqlExec" 9 dosya, "opcode VRename" 8 dosya, "sqlite_check_type" 2 dosya.
   - Yapılanlar:
     - `OP_SqlExec` P1&1 (6db3cb4) ve P1 0/2, yani `PRAGMA optimize` (964a419);
     - pragma sanal tablolarının PRAGMA'sı C yolunda (0d95489, 07c0e07);
     - `sqlite_check_type` (4cbb779);
     - `OP_VRename` (40f62fa).
   - Kalanlar:
     - VACUUM'un `execSql`'i (büyük iş: `sqlite3BtreeCopyFile` ve backup çekirdeğinin iki btree üzerinde çalışması gerekiyor);
     - iç içe deyimlerin trace/profile olayları;
     - pragma tablosunda SQLITE_SCHEMA sonrası yeniden hazırlama.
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
4. **Workspace testleri:** bilinen başarısızlıklar `target/c-ref-runs/d9-cargo-fails.txt` (80).

## Yarım iş

F1.6 (yetkilendirici) sürüyor.
- **Tamam (16840df):** auth.c codegen'e port edildi; bütün C çağrı noktaları, `zAuthContext` ve DEFAULT fonksiyon denetimi. Henüz etkisiz:
  - `Host::authorize` varsayılan olarak SQLITE_OK dönüyor;
  - codegen'in "authorizer" retleri (parse.rs `dml_supported` / `ddl_supported`, pragma.rs) yerinde duruyor.
- **Sonraki adım: yönlendirme.**
  - `EngineHost::authorize` bağlantının `AuthorizerSlot`'unu çağıracak. Yuva `&self` ile çağrılabilir olmalı (Mutex).
  - Bir deyim hazırlanırken codegen birden fazla kez çalışabiliyor. Geri çağrının her C çağrısında bir kez yapılması için, `prepare_in_session` başında sıfırlanan bir not defteri gerekiyor: k. çağrı kayıtlıysa kayıtlı cevap verilir, değilse geri çağrı yapılıp kaydedilir.
  - Deyim C yolunda hazırlanacaksa motorun AST yürüyüşü (`driver::authorize_stmt_with_slot_and_fks`, lib.rs `compile_stmt`) atlanmalı. Motor yürüyüşü yalnız motora düşen deyimde çalışmalı.
  - Sonra codegen retleri ve çekirdekteki yaklaşık 60 `authorizer.is_some()` yönlendirme koşulu (lib.rs 38, vdbe_host.rs 16, engine.rs 5, cgen.rs 4) kaldırılır. `FunctionListAuthorization` taklidi de gider.
  - Ölçüt: auth, auth2, auth3, alterauth, alterauth2 ve C-03'teki testler.

## Karar bekleyen konular

- **Sıradaki görüşme (Faz U):** Tam C eşliği sağlanınca SQLite hata, şikâyet ve istek listesi ile ön rapor hazırlanır ve kullanıcıyla görüşülmek üzere sıraya konur. Kullanıcı kararı 2026-12-02: o noktaya kadar iş durmadan sürer.

Kullanıcı konuları teker teker konuşmak istiyor. Açık kararlar:

- `ICU`, `MEMSYS3/5`, `LOAD_EXTENSION` için yaklaşım (`docs/OZELLIKLER.md`, "karar" satırları).
- `simd`/`asm` performans izleri (`docs/ILERI_SURUM.md` §D): yalnız yaprak crate'te `core::arch` izni.
- PGO için `llvm-tools` kurulumu.
