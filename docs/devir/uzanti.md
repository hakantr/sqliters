# Devir notu: dal `uzanti` (worktree sqliters-fts3)

Başlangıç: 32c5b8c7. Tur 1: Y-20, Y-17 (tek başına birleştirildi). Tur 2 (aşağıda): Y-19, Y-24, Y-25 (kısmen), Y-22, like3 (UTF-8 çözümü). Dal tek-c-yolu (e2cf44ea) ile birleştirildi (33c685a9).

## 1. Yapılanlar

| Commit | İçerik |
|---|---|
| 18df9004 | Y-20: FTS5 bozulma denetimleri güncel C'ye getirildi |
| d309ddb7 | Y-17: FTS5, R-Tree, DBSTAT, matematik fonksiyonları Cargo feature'larının arkasında |

### Y-20 (fts5_index.rs, fts5_index/read.rs, fts5_index/test_diagnostics.rs)
Rust portu referans C'nin gerisindeydi. Taşınanlar (fts5_index.c satırları): fts5AddPgno (1617), fts5DoSecureDelete'in yeni denetimleri +
fts5SecureUpdateIdxEntry + fts5SecureClearDlidxFlag (5403+), fts5SegIterNext `iOff>=szLeaf` (2410), fts5SegIterGotoPage'de
"başka terim var, rowid yok" kolu (3194; fts5secure8-4.1.5..7'yi düzeltti), fts5PoslistOffsetsCallback/FilterCallback/ChunkIterate
denetimleri (3588, 3655, 3684), bDelDup (3141, 4942). Birleştirme çıktısı fts5secure-8 dizisinde C ile bayt bayt aynı doğrulandı.
Sonuç (d22'ye göre): fts5corrupt7 58/58, corrupt9 14/14, corruptB 16/16, corruptC 25/26, fts5secure 3567/3567, secure8 46/46,
fts3corrupt7 17/17, fts5corrupt5 36/38; fts5corrupt3 değişmedi (d22'deki aynı 8 başarısızlık); gerileme yok. Panik kalmadı.

Açık kalanlar:
- fts5MergePrefixLists `nTail<0` denetimi (6554) PORT EDİLMEDİ: geçerli veride tetikleniyor (fts5corrupt3-35.1, 59.1, 70.x, 74.1, 75.1 gerilerdi).
  Rust'ta `i_off` C'dekinden farklı bir değere varıyor demek; nedeni bulunmalı (read.rs `merge_prefix_lists`, `poslist_next64` kullanımı).
- fts5corruptC-8.1: C "corruption in table" (CORRUPT_IDX) verir, port "corruption on page..." (CORRUPT_ITER, fts5_index.rs seg_iter_next_full). C
  hata sonrası çalışmaya devam edip sonradan CORRUPT_IDX ile errmsg'i ezer; Rust ilk hatada döner. Genel bir "hata sonrası devam" tasarımı gerek.
- fts5corrupt5-11.3 (C malformed bekliyor, port 0 {}), 14.1 ("out of memory" bekleniyor; ayırma boyutu NOMEM'i, kapsam dışı).
- R-Tree: panik bulunmadı; rtree1-28.* ve rtreefuzz001-500 C'den farklı ama d22 ile karşılaştırılmadı.

### Y-17
`sqliters-types/compile_options.rs`: EXT_OPTIONS bit kümesi (`set_ext_options`, `fts5_enabled()` ...), Cargo feature'ları `fts5 rtree dbstat-vtab math-functions`.
Kayıt: `sqliters-core/src/vtab.rs`, `lib.rs` (register_builtin_extension_functions), yeni `sqliters-codegen/src/builtin_gate.rs` (BUILTIN_FUNCS /
CONNECTION_FUNCS süzgeci; üretilmiş `builtin_funcs.rs`'e dokunulmadı). `sqliters-cli`: `default = ["cli-ref"]`; `--no-default-features` = çıplak C.
Test ikilileri (tclsuite) seçenekleri başlangıçta açar. Kök Cargo.toml dev-dependency ile entegrasyon testleri özellikleri alır.
Doğrulama: PRAGMA compile_options / pragma_module_list / pragma_function_list her iki profilde C ikilileriyle aynı (yalnız önceden var olan
MAX_MMAP_SIZE metni farklı: port 0x7fff0000, C 0x1000000000). cargo test --workspace: d22 kümesine ek yeni başarısızlık yok; görünen
yeniler önceden var olan ya da ortam kaynaklı: `blob_trigger_expiry_table_clear_vacuum_detach_and_drop_table` (taban 32c5b8c7'de de düşüyor: açık blob
varken DROP TABLE Locked dönmüyor), `pragma_programs_match_c_for_schema_headers_and_flags` (worktree'de target/sqlite-ref/sqlite3_test yok),
`selectG` (süre ölçümü, yük altında), geçici dalgalanmalar. Not: testfixture'da geopoly var, portta yok.


## 1b. Tur 2: yapılanlar (tek-c-yolu e2cf44ea üzerine birleştirilmiş dalda)

| Commit | İçerik |
|---|---|
| 4c81d22f | Y-19: `Value::RawText(Vec<u8>)` (TEXT, UTF-8 olmayan baytlar). `Mem::to_module_value` OP_VUpdate/OP_VFilter argümanlarında ve modülün kendi deyim satırlarında; `Mem::set_from_value` baytları yazar; kayıt kodlama/karşılaştırma, json, yerleşik işlev argümanları, FTS3/FTS5/R-Tree okuyucuları RawText'i metin baytı sayar. 6cbfd91d'nin BLOB geçici çözümü kalktı. |
| 020445bc | Y-22: `SQLITE_MAX_MMAP_SIZE` = 0x1000000000 (sqliteInt.h:1135); tek sabit `sqliters_vfs::SQLITE_MAX_MMAP_SIZE`; os_unix.c:4232 kıskacı, vdbesort.c:1486 ipucu, compile_options metni. |
| d254f472 | Y-24 + Y-25: fts5MergePrefixLists `nTail<0` (6554) denetimi; fts5MultiIterNext (3454) xNext hatasından sonra devam eder, son FTS5_CORRUPT_* iletiyi ezer. |
| 27ea51b8 | sqlite_schema satırının sql'i ilk NUL'da biter (sqlite3InitCallback argv C dizgesi): fts5corrupt3-31.1/31.2. |
| e974f947 | sqliters-syntax: `x BETWEEN a<>b AND c` (alt sınır BETWEEN düzeyindeki işleçleri de alır): fts5corrupt3-83.1 sorgusu. |
| 33c685a9 | tek-c-yolu ile birleştirme (motorun silinen kodunda RawText kolları gitti). |
| 01d16ece | like3: yerleşik işlevler TEXT'i tuttuğu baytlarla alır (`RuntimeValue::value_with_raw_text`); LIKE/GLOB/instr/printf C'nin sqlite3Utf8Read çözümüyle; Tcl harness UTF-8 olmayan metni Latin-1 yazımıyla verir ve bağlarken TEXT olarak geri bağlar (`RAW_TEXT_REPS`, harness.rs). |

Bulgular:
- **Y-24 kök neden:** `i_off` sapması yok. Güncel C kendisi de fts5corrupt3-35.1/59.1/70.1/70.2/74.1/75.1'i "fts5: corruption in table" ile geçemiyor (taban-c: 6 başarısız); testler eski beklentiyi taşıyor. nTail<0 denetimiyle port C ile aynı. Bu 6 alt test hem C'de hem portta düşer = eşit.
- **Y-25:** corruptC 26/26. gdb ile C: fts5SegIterNext ITER hatası, fts5MultiIterNext devam eder, fts5IterSetOutputs -> fts5ChunkIterate CORRUPT_IDX iletiyi ezer.
- Tcl harness'in `db eval` yolu `module_row_value` kullanıyordu (BLOB geçici çözümü); RawText ile Latin-1 + `RAW_TEXT_REPS` kümesi (numeric_reps örneği gibi: metne bağlı) TEXT'e geri bağlar. Uygun Tcl nesne türü izlemesi Y-21 ile gelirse bu küme kalkabilir.
- Geçici yer: `CARGO_TARGET_DIR=<worktree>/target-dev` (git'e girmez; `.git/info/exclude` yok, `git add crates tests docs` kullanın).

Doğrulama (tur 2): CLI karşılaştırması (length/substr/instr/unicode/upper/lower/replace/trim/like/glob/printf/quote/hex, FFBFBF C0 80 EDB080 C328 61E282) C kabuğuyla aynı; fts3/fts4/fts5/rtree RawText eklemeleri C testfixture ile bayt bayt aynı dosya; fts5corruptC 26/26, fts5corrupt3 sonrası fark yalnız aşağıdaki 6 (+C'nin de düştüğü 6). Geniş Tcl koşusu `uzanti-b-2` (469 dosya: like*, func*, substr*, utf16*, instr, printf, e_expr, e_select, misc*, fts3/4/5*, rtree*, vtab*, with*, wal*, mmap*, pragma*, sort*, fts5corrupt*, expr*, in*): sonuç koordinatörün `report.py classify taban-c uzanti-b-2` çıktısındadır (target/c-ref-runs/uzanti-b-2). cargo test --workspace: bkz. rapor.

## 2. Yarım iş / yapılmayanlar

### fts5corrupt3'te kalan Rust'a özgü başarısızlıklar (C geçiyor)
- 32.1 (snippet+highlight bozuk dizinde "corrupt" bekler, port "database disk image is malformed" verir)
- 44.3 (`ORDER BY rank` eşit sıralı satırların sırası: C `{.g.. .h..} {.g.. h} {.g.. .h..}`; sıralayıcı kararlılığı/ tie sırası)
- 77.1, 82.2 (C: btree `pPage->nFree<0` -> sqlite3BtreeInsert'te SQLITE_CORRUPT_PAGE, btreeComputeFreeSpace tembel; port hata vermiyor: btree insert.rs'te tembel nFree denetimi)
- 82.3 (rtree: "Too few columns" yerine C'nin "malformed" hatası; şema yükü sırası)
- 83.1 (BETWEEN düzeltmesinden sonra beklenen "fts5: corruption found" yerine "malformed")
- fts5corrupt5-11.3 (C malformed bekliyor, port 0 {}), 14.1 (OOM; kapsam dışı).

### Y-21 (Tcl `$var` bağlaması) — YAPILMADI
Tur 1 notu geçerli (docs/devir/uzanti-y21-wip.patch yeni kod tabanına uygulanmadı; harness.rs/interp.rs birleştirme sonrası değişti). Not: tur 2'de `RAW_TEXT_REPS` ile TEXT'e bağlama çözüldü; Y-21 yalnız int/double nesne türleri için kaldı (fts3prefix-3.2/3.4).

### Y-23 GEOPOLY — başlanmadı.

### Kullanıcı kararı gereken
- Yok. (Y-19 koordinatör kararıyla `Value::RawText` olarak uygulandı. Sınırlar: RawText yalnız UTF-8 veritabanında ham baytları tutar; UTF-16 veritabanında kayıt kodlaması kayıplı metne çevirir. record.rs karşılaştırması RawText sağ tarafı kayıplı metne çevirir: yalnız nadir yollarda.)

## 3. Kalan işler (öncelik sırası)
1. Y-21 (int/double Tcl nesne türü), sonra `RAW_TEXT_REPS`'i kaldırmayı düşün.
2. fts5corrupt3 32.1/44.3/77.1/82.2/82.3/83.1 (yukarıda nedenleriyle).
3. Y-23 GEOPOLY (ext/rtree/geopoly.c).
4. rtree1-28.*, rtreefuzz001-500 farkları (tur 1 notu).
