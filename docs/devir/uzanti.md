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


# Tur 3: F2.10 uzantılar (ext/) commit denetimi, `5af112c..9118365` (referans 9118365b)

Yöntem: `git -C sqlite log --no-merges 5af112c..9118365b -- ext` (35 commit). Her commit için portta karşılığı arandı; çökme düzeltmelerinin girdisi C ve port CLI/tclsuite ile çalıştırıldı. Durum: `var` / `port edildi` / `özellik gelince` / `geçerli değil`.
Rust ikilileri: `CARGO_TARGET_DIR=<worktree>/target-dev` (yalnız yerel). Hex veritabanı yeniden üretimi: testten `| ...` satırlarını bir dosyaya çıkarıp `.open --hexdb dosya`.

| C commit | Başlık | Durum |
|---|---|---|
| fce5d43 | fts5 PoslistFilterCallback taşması | port edildi: `408c2d93` (read.rs ChunkCb::Filter; fts5corruptC-15.1) |
| 0bd04ad | fts5 `ORDER BY rowid DESC` iOff>=szLeaf | port edildi: `408c2d93` (corruptC-14.2, corrupt3-35.1/59.1/70.x/74.1/75.1 yeni C beklentisiyle geçer) |
| 8e878f8 | fts5 ExprAnd derinlik hatası sızıntısı | port edildi (davranış kısmı): `edc5e611`; ExprAnd derinlik aşımı artık yalın SQLITE_ERROR (fts5misc-33.1); sızıntı kısmı geçerli değil |
| eca6b00 | boş seviye OOM sanılmasın (StructureMakeWritable) | geçerli değil (Vec klonu, boş seviye sorun değil) |
| 985af5e | içerik tablosu LOOKUP adımı bLock | var: fts5.rs read_content_row (External) `lock_guard`. Sınanamadı: misc005.sql `bytecode()` ister (F4.3) |
| 915a0db | imleç varsayılan rank kopyası | var: imleç kendi `z_rank` Stringlerini tutar (main.rs). Sınanamadı: misc005.sql bytecode ister |
| d60b630 | fts3 OOM sızıntısı | geçerli değil (OOM + sızıntı) |
| d0c118d | fts3 sıfıra bölme (%_stat) | port edildi: `517d1e4c` (fts3/eval.rs; fts3corrupt-9.x) |
| 7bc8f5b | rtree fixLeafParent derinlik | port edildi: `a6fd1906` (rtreeA-9.x CORRUPT_VTAB) |
| ad06758 | session: PK tam eşleşme | özellik gelince: F4.2 `session` (kayıt/changeset üretimi portta yok; yalnız yineleyici+invert) |
| 9118365, 5f41e81 | rbu sızıntı / taşma | özellik gelince: F4.6 `rbu` |
| 269fe65, 6c16732, 54c7302 | vec1 | özellik gelince: F4.10 `vec1` |
| 2f4e072 | appendvfs/cksumvfs/tmstmpvfs/vfsstat xShm | özellik gelince: F4.11 (`cksumvfs` öncelikli) |
| 0efadf7 | zipfile UAF | özellik gelince: F5.2 (zlib) + `zipfile` |
| 08755a8, 16030c6, 43891bc | amatch / btreeinfo / spellfix UAF | özellik gelince: F4.11 (`amatch`, `spellfix`, `btreeinfo`; testfixture static extension) |
| bdb1d84 | btreeinfo | özellik gelince: F4.11 |
| 5cd2f20 | fossildelta | özellik gelince: F4.11 (fossildelta.clitest) |
| 04f07f0 | eval sızıntısı | geçerli değil (sızıntı). Davranış misc8-1.11 portta çekirdeğin "reentrant call" eksiği yüzünden koşamıyor (core, A10) |
| aa8ecca | csv sızıntısı | geçerli değil; csv01 472/472 |
| fb6eb13 | decimal OOM/NaN | geçerli değil (OOM); decimal.test C'de 599 alt test, portta 85 (faultsim alt testleri koşmuyor, hepsi geçer) |
| 6f2a869 | ieee754 NULL blob | geçerli değil (yalnız OOM'da NULL) |
| 0835c54 | ieee754(Y,E) yuvarlama | port edildi: `c766b5f3` (ieee754.test 39/39; ayrıca önceki 25ba73b `m==0` kolu eksikti, aynı commit) |
| a68922f | generate_series ±2^63 REAL | port edildi: `c766b5f3` (misc005 2400-2450 CLI eşit) |
| 5264ae4 | sha1 column_bytes | geçerli değil |
| 6e28cec | diskused OOM | geçerli değil |
| 54728c3 | REGEXP iç içe derinlik | port edildi: `1e5edbd5` (regexp2 81/81) |
| 247022b | intck WITHOUT ROWID anahtar sırası | port edildi: `1e5edbd5` (intck1 77/77) |
| 2cb96ee | tryeval derinliği 10 | port edildi: `1e5edbd5` (CLI shell_funcs.rs; misc005 2700-2720 CLI eşit). Tcl `load_static_extension db tryeval` portta hâlâ yok |
| e3e7f05 | qrfEscape int taşması | geçerli değil (usize) |
| feab0b7 | qrf CSV BLOB | port edildi: `4d404497` (modeA 2100-2130 CLI eşit) |
| f063a17 | fts5bigtok2 Apple | geçerli değil |

Ek (önceki referans noktalarından kalan açıklar, bu turda kapandı): rtree f1196b5 (rowid/oid/_rowid_ ile yeni rowid; nochange sütun 0; `vdbe_host.rs vtab_column_skips_nochange` içine `rtree|rtree_i32 => i_col==0` kancası, core alanına küçük dokunuş) ve 2082281 (rtreeRowidEqValue: '0.6e1'/'1e1'), `a6332714`: rtree1 378/378 (28.x, 30.8, 30.9). fts5 `edc5e611`: df881a7 (tablo adı sütunu `BLOB HIDDEN`, fts5misc-31.2), 4f6dc90 (detail=none UNINDEXED poslist üretme), 01f9950 (ZeroPoslistAt, NOT bEof; fts5aux-16/17: 116/116). Sonuç: 17 `port edildi`/kapanan, 9 `özellik gelince` küme, 8 `geçerli değil`, 2 `var`.

## Bulgular
- fts5corrupt3-32.1 ve 83.1: C "fts5: corruption found reading blob N" verir, port "database disk image is malformed". Kök neden FTS5'te değil: `sqliters-btree/src/lib.rs:2808 with_table_row_payload` (emu_seek_rowid_pos + `table_leaf_cell_layout`) bozuk sayfada satırı reddediyor; aynı satır `SELECT ... WHERE id=` ile (gerçek imleç) okunuyor ve C'deki `sqlite3_blob_open` de okuyor (83.1: %_data rowid 412316860417, sayfa 6 hücre 1-2 bozuk). Gerçek çözüm: `shadow_blob_get` C'nin yolu (blob_open programı + imleç) üzerinden olmalı (core/btree alanı, `btree-esit` ajanı). Hex veritabanları: testlerin 32.0/83.0 bloklarından.
- fts5corrupt3-44.3: sıralayıcı eşit rank sırası (değişmedi).
- fts5corrupt5-11.3 (C malformed, port 0 {}), 14.1 (OOM beklenir, port "corrupt structure record"): değişmedi; 13.1 bu turda düzeldi.
- Testfixture static extension eksikleri (testlerde `load_static_extension`): zipfile 17, unionvtab 11, amatch 5, spellfix 4, nextchar 4, appendvfs 3, tryeval 1, remember 1 (tabfunc01 script-error), diskused 1, carray 1. Tabloda yok ama sıradaki F4.11 işi.
- misc8: `dbconfig_maindbname_icecube` komutu ve iç içe `eval` yeniden girişi (core). shellB-fpdigits/shell7: CLI `dualrep`/fp_digits (başka iz).

## Tur 3 doğrulama ve kalanlar
- Tcl (yeni C taban `taban-c.tsv`, etiket `ref-b-r7`, 319 ext dosyası, 120 sn üstü süren 23 ağır dosya hariç): hiçbir dosya d24'e göre kötüleşmedi. İyileşenler: fts5aux 116/116, fts5misc 130/130, rtree1 378/378, ieee754 39/39. fts5corrupt3 2018/2021 (kalan 32.1, 44.3, 83.1), fts5corrupt5 36/38 (11.3, 14.1). session* d24'te `empty` idi, şimdi script-error/fail: session kodu bu turda değişmedi (özellik gelince F4.2); `ifcapable session` d24 ikilisinde kapalıydı.
- C'den farklı kalan fts5 dosyaları (bu turda dokunulmadı, önceden var): fts5aa (1015/1021), fts5config, fts5content, fts5error, fts5near, fts5savepoint, fts5secure9, fts5simple, fts5tokendata, fts5tokfail, fts5trigram, fts5unindexed2; rtreeD (empty), rtreefuzz001-500.
- **fts5corrupt3-44.3** (kök neden bulundu, çözülmedi): `ORDER BY rank` sıralayıcısı C'de satır başına sıralama anındaki rank'i kullanır; bozuk veride sıralama anı rank'i (satır 1: ~ -2.x) görüntülenen rank'ten (-1.0e-06) farklıdır, C sırası 2,1,3, port 2,3,1. Hexdb gerekmez: `.dbconfig defensive off` + testin 44.1 SQL'i (`s44.sql` mantığı). Gerekli: fts5SorterNext/fts5CursorFirstSorted'ta rank'in ne zaman hesaplandığı (fts5_main.c:1500 civarı) ve bozuk poslist'te phrase sayımının sıralama sırasında farklı olması.
- **rtreefuzz001-500**: `db deserialize` sonrası "no such column: nodeno" (C: boş döner). CLI `.open --hexdb` hatasız; hata Tcl harness yolunda (deserialize sonrası şema/rtree bağlantısı); `t1_rowid` tablosu bozuk adlı olduğundan C tembel.
- fts5corrupt3-32.1/83.1: yukarıdaki btree `with_table_row_payload` bulgusu (core/btree alanı).
- Öncelik sırası: (1) core/btree: `shadow_blob_get`'i C'nin blob_open yoluna al (32.1, 83.1); (2) 44.3; (3) rtreefuzz001-500; (4) Y-21 ve incrblob4-5.* (dokunulmadı); (5) F4.11 testfixture uzantıları: unionvtab(11 test dosyası kullanımı), amatch, spellfix, tryeval(Tcl; `register_tryeval` CLI'dan core'a taşınmalı), remember (carray işaretçisi ister), zipfile (zlib).


# Tur 4 (referans bb144c77; dal uzanti, 9ad1d320 üzerine)

## Görev 1: F2.11 ext, 033e67e (kvvfs)
Port'ta kvvfs yok (`os_kv.c` karşılığı arandı: crates ve tests içinde "kvvfs" geçmiyor; yol haritasında da maddesi yok). Durum: `özellik gelince`; satır `docs/OZELLIKLER.md` §2.3'e eklendi (feature `kvvfs`). Koordinatör YOL_HARITASI'na bir F4.x maddesi açmalı.

## Görev 2: session* durumu
d24'te `empty`, şimdi script-error/fail: gerileme değil. Harness `ifcapable session` için artık true döndürüyor (`set_session_options(true,true)`), dosyalar koşuyor ve ilk bilinmeyen komutta düşüyor: `sqlite3session` (76), `sqlite3changeset_apply` (58), `sql_exec_changeset` (11), `sqlite3changegroup`, `sqlite3rebaser_create`, ayrıca harness yardımcıları `test_find_sqldiff`, `test_find_binary`, `slave_test_file` (session.test, sessiondiff). Hepsi kaydın/changeset üretiminin portlanmamış olmasından (Y-13 kararı bekliyor). Taklit edilmedi.

## Görev 3: Y-26 kalanı
| Commit | İçerik |
|---|---|
| 8c9a62b7 | fts5corrupt3-44.3: `MultiIter::data_ext` / `Fts5Expr::poslist_ext`. C `pData` sayfa içine işaret eder; `sqlite3Fts5PoslistNext64` son varintlerini sınırsız okur, bozuk liste (44.1'de rowid 1 'h': bDel, nPos=2 `01 02`, ardından `03`) sayfanın sonraki baytlarıyla tamamlanır (`1.2.1`). Rust nData'ya kırpıyordu; rank -1e-6 çıkıyordu (C -2e-6). Okuyucular (cache_inst_array, phrase/NEAR eşleşmesi, eş anlamlı birleştirme) uzun dilimi n ile birlikte alır. fts5_test_poslist ile C'ye karşı doğrulandı; kalan fark: `NEAR(g h) ORDER BY rowid DESC` satır 1 (C `{0.2.0 1.2.0}`, port satırı atlıyor; ters yönde poslist tamponunun eski baytlarına bağlı). |
| ec4936e1 | rtreefuzz001-500: rtreeSqlInit (rtree.c:3561-3606) ilk hazırlanamayan deyimde döngüyü bırakır, ama nAux>0 ise write-aux deyimi yine hazırlanır ve rc'yi ezer; NULL deyimler sessizce hiçbir şey yapmaz. Port: `first_bad_stmt` + `stmt_ok` kapıları (rowid okuma/yazma/silme, parent okuma/yazma/silme, node silme). node yazma (index 0) kapılanmadı. C'nin prepare dizisi gdb ile çıkarıldı. |
- **fts5corrupt5-11.3: çözülmedi, kök neden belirlendi.** Test `do_catchsql_test 11.2` içindeki betik hata verince ROLLBACK çalışmaz; 11.3 açık işlemde koşar. 11.2: BEGIN; REPLACE (ok, bekleyen hash'te kalır); `PRAGMA writable_schema=RESET` (şemayı sıfırlar, eski vtab örneği aVTrans'te kalır); INSERT ... (xSync'te flush: CORRUPT). C'de 11.3'teki REPLACE, deyim başında eski (retired) örneğe `xSavepoint` gidip FlushToDisk'in hatasıyla malformed döner (gdb: 11.3'te fts5IndexFlush/BeginWrite/StructureRead hiç çağrılmıyor, hata savepoint'ten geliyor). Port'ta 11.3 `0 {}`: ya retired örneğe savepoint gitmiyor ya da hata yutuluyor ya da bekleyen veri sync başarısızlığında kayboluyor. Bakılacak: `vtab_savepoint_all`'a retired + in_tx örneğin girişi, `Fts5SharedState.storage_sync` başarısızlıkta hash'i temizliyor mu (C temizlemez: fts5FlushOneHash hata sonrası hash durur). Tek başına yeniden üretim: scratch'te `zc11b.test` mantığı (BEGIN; REPLACE; PRAGMA writable_schema=RESET; INSERT INTO t1(t1) SELECT x FROM t2 [malformed]; REPLACE [C: malformed, port: ok]).
- **fts5corrupt5-14.1**: dokunulmadı (C `out of memory`: ayırma boyutu, kapsam dışı).

## Görev 4: harness
| Commit | İçerik |
|---|---|
| 480541e5 | incrblob kanalı Tcl'in çıktı tamponunu taklit eder (puts tampona yazar; flush/seek/read/gets/close/`fconfigure -buffering`/sqlite3_blob_* test komutları boşaltır; `-buffering none` her puts'ta, `line` satır sonunda). Başarısız yazma: `error flushing "<kanal>": input/output error`. Ön-güncelleme kancası Tcl betiği çalıştırdığı için çağrılar `enter_interp_scope` içinde. incrblob4 25/25; incrblob/2/3/_err/fault, tclsqlite değişmedi. |
- **Y-21: yapılmadı.** `docs/devir/uzanti-y21-wip.patch` hâlâ eski; yeni kod tabanına uygulanmadı (expr.rs/harness.rs değişti).

## Görev 5 (F4.11): yapılmadı (bağlam bitti)
Sıra önerisi aynı: unionvtab (11 test), amatch/spellfix, tryeval (Tcl; `register_tryeval` CLI'dan core'a), remember, zipfile.

## Doğrulama (tur 4)
- Tcl (taban-c.tsv, bb144c77): aile koşusu `ref-d-fam` (75 dosya: rtree*, fts5corrupt*, fts5 aux/misc/config/...): hiçbir dosya koord-m5'ten kötü değil; rtreefuzz001 8/8 (C 10: geopoly), fts5corrupt3 2019/2021 (32.1, 83.1: btree, diğer ajan), fts5corrupt5 36/38 (11.3, 14.1). `ref-d-inc3/4` incrblob ailesi + incrblob geçen 27 dosya. session: `ref-d-sess`.
- cargo test --workspace: koord-m5-cargo-fails.txt (63) + 10 group65 tarih testi dışında yeni başarısızlık yok, tek ek: `view::test_view` + `phase3_non_trigger_sections_of_ignored_phase3_tcl_suites` (view-33.2/33.3 "nested too deep": C bb144c7, core/diğer ajan alanı, bu turda değişmedi).

# Tur 5 (referans bb144c77; dal uzanti)

## Görev 1: F4.11, ext/misc (testfixture'ın statik yüklediği eklentiler)
| Commit | İçerik |
|---|---|
| (git log: "unionvtab: port ...") | unionvtab (unionvtab.test 117/117, C 117); `VTabHostContext::table_column_metadata` |
| (git log: "tryeval ... remember ...") | tryeval (`register_tryeval` CLI'dan core'a taşındı, CLI devreder), remember, `CarrayMemory` (sqliters-types), series TEXT/BLOB işlenenleri (series.c 2026-10-26; tabfunc01-1540..1550) |
| (git log: "spellfix1 ... next_char") | spellfix1 + nextchar (spellfix 98/100, spellfix2 9/9, spellfix3 10/10, spellfix4 23/23) |
| cebdeca6 | amatch (amatch1 34/34) + fts4aux'un TEMP şemadan (`CREATE VIRTUAL TABLE temp.x USING fts4aux(main,t1)`) shadow tabloları FTS tablosunun şeması üzerinden okuması (`with_table`) |

Çekirdeğe dokunan küçük kancalar: `vtab_sql.rs` `is_module_dml_or_query` listesine `Stmt::CreateIndex` (spellfix xCreate); `VTabHostContext::table_column_metadata` + `table_column_metadata_in`.

Kalanlar: swarmvtab (ana db tutacağı + kapanışta UDF yok), carray (src/carray.c, çekirdek yerleşik) ve `intarray_addr/inttoptr/...` Tcl yardımcıları (tabfunc01-700..751), `a IN generate_series(...)` sözdizimi hatası (tabfunc01-600, çekirdek), `generate_series(0,0,0)` (tabfunc01-1370), spellfix 7.4.2.3.3/7.5.2.3.3 (iç içe `INSERT OR ROLLBACK` dış işlemi geri almalı, çekirdek), appendvfs (avfs.test 18), zipfile (zlib, atlandı), misc8 (`dbconfig_maindbname_icecube`, çekirdek).

## Görev 2-4: yapılmadı (bağlam)
Y-21 (WIP yama eski), fts5corrupt5-11.3/14.1 (kök neden Tur 4'te), Y-23 GEOPOLY.

## Doğrulama
Tek tek dosyalar C ile karşılaştırıldı (yukarıdaki sayılar). Tam `cargo test --workspace` ve aile koşusu bu turda KOŞULMADI.

# Tur 6 (referans bb144c77; dal uzanti, başlangıç 170f6bf1)

## Yapılanlar
| Commit | İçerik |
|---|---|
| 4abc1b4a | **Y-30**: `ext/misc` ve `ext/recover` portları `ext-<C dosya adı>` Cargo feature'larının arkasında. `sqliters-core` `misc_ext/*` (decimal, ieee754, regexp, basexx, sha, stmtrand, intck, diskused, totype, optname, dbdata, recover, unionvtab, amatch, nextchar, spellfix, tryeval, remember, fileio) ve `sqliters-ext` (series=`GenerateSeriesModule`, csv, closure, explain, fuzzer, prefixes) yalnız feature açıkken derlenir; kök crate iletir. `sqliters-cli`, `shell.c.in`'in INCLUDE ettiklerini (sha, stmtrand, decimal, basexx, regexp, ieee754, series, diskused, tryeval, fileio, optname, intck, dbdata, recover) bağımlılık özelliği olarak açar; tclsuite hepsini açar. Çekirdeğin kendi testlerinden `GenerateSeriesModule` kullananlar (`c_align_5h/h7b/m3c_tests`) `cfg(feature="ext-series")` arkasında; kök crate'in dev-bağımlılığı `ext-series`'i açar. OZELLIKLER.md 2.2'ye tablo eklendi. Boyut: release CLI 8146592 B (önce) -> 8146560 B (sonra); fark yok denecek kadar küçük çünkü kabuk zaten bu uzantıları içerir, kullanılmayan unionvtab/spellfix/amatch/... bağlayıcıda atılıyordu. Kazanım yapısal: `cargo build -p sqliters` bu uzantıları hiç derlemez. |
| 13283789 | **Y-29** spellfix-7.4.2.3.3 / 7.5.2.3.3: modülün kendi deyimi (spellfix'in `INSERT OR ROLLBACK INTO t4_vocab`) OE_Rollback ile durunca `sqlite3VdbeHalt` (vdbeaux.c, "else{ sqlite3RollbackAll(db, SQLITE_ABORT_ROLLBACK); sqlite3CloseSavepoints(db); db->autoCommit = 1;") tüm işlemi geri alır. Karşılığı `vdbe_host::run_module_program` hata dalı (`rollback_all_databases` + explicit_tx/savepoints temizliği + rollback kancası). spellfix 100/100 (C 100). |
| 14003742 | **fts5corrupt5-11.3**: kök neden Tur 4 notundaki tahmin yanlıştı. C testfixture gdb'de: 11.3'ün REPLACE'i hiçbir vtab geri çağrısına varmadan `OP_Transaction`'da `SQLITE_CorruptRdOnly` yüzünden CORRUPT alır; bu bayrağı 11.2'nin başarısız INSERT'i koyar (vdbe.c `abort_due_to_error`: `if( rc==SQLITE_CORRUPT && db->autoCommit==0 ) db->flags |= SQLITE_CorruptRdOnly`). Port'ta hata `begin_write_vm` içinde (OP_Transaction'ın xSavepoint çağrısı) `note_corrupt_in_transaction`'dan önce dönüyordu. fts5corrupt5 37/38; 14.1 (C `out of memory`: ayırma boyutu) kapsam dışı kaldı. |
| d84c9ac2 | **Y-21 (kısmi)**: tclsqlite.c dbPrepareAndBind (1498-1545) yalnız int/wideInt/double nesnelerini sayı bağlar, gerisi metin. `TclScalar.pure_str`: `set VAR [string range|index|tolower|...]` ile oluşan saf dize nesnesi sayıya benzese de TEXT bağlanır (`interp.rs` `is_string_command_substitution`, `next_set_pure`; `harness.rs` `tcl_sql_parameter_value`). fts3prefix 40/40 (3.2/3.4; kök neden: `$prefix` = `[string range $term 0 0]` = "1" tamsayı bağlanıyordu). Genel nesne türü izlemesi (WIP yama, `uzanti-y21-wip.patch`) hâlâ yapılmadı: `incr`/`expr`/`db eval` sonuçlarının tamsayı nesnesi olduğunu ve `set y $x` kopyasını izlemek gerekir; metne bağlı bir küme (`numeric_reps` gibi) aynı metinli başka değerle çakışır (fts3prefix'te `col = $a(col)` ile `$prefix` aynı "1" metnini taşır), bu yüzden değer başına bayrak gerekti. |
| 0254d273 | `c_align_5h_tests::b_functions` beklentisi series.c (2026-10-26) TEXT işlenen davranışına çevrildi (C referansı sqlite3_ext aynı satırları verir); 23b337a2'den kalan bayat beklenti. |

## Yapılmayanlar
- **fts5corrupt5-14.1**: C `out of memory` (ayırma boyutu), kapsam dışı.
- **Görev 5**: Y-23 GEOPOLY (ext/rtree/geopoly.c) ve carray (src/carray.c, tabfunc01-700..751 için `intarray_addr/...` Tcl yardımcıları) başlanmadı (bağlam).
- Y-21'in genel hâli (yukarıda).

## Doğrulama (tur 6)
- Tcl: `ref-i-d` = 400 dosya (koord-uz.tsv'deki 120 sn altı dosyalar, dondurulmuş tclsuite kopyasıyla). koord-uz'a göre kötüleşen dosya yok: görünen 3 "kötü" tek başına yeniden koşuldu (fts5multiclient 24/24: dondurulmuş kopya alt süreç ikilisini bulamıyordu; fts5faultG 36 ve fts3fault3 46: do_faultsim alt test sayıları, birleştirilmiş durumda (koord-m6 de fts3fault3 46) değişti, benim kodumla ilgisiz). İyileşenler: spellfix 100/100, fts3prefix 40/40, fts5corrupt3 2021/2021, fts5corrupt5 37/38, vtabD 8/8, tabfunc01 +1, fts4merge2 / fts5fault* toplamları.
- CLI: `run-sql.sh rs ref-i-sql` d25-sql.tsv ile aynı (misc001 3 -> 2 hata); `cargo check` varsayılan `sqliters`, `sqliters-cli --no-default-features`, `sqliters-core --tests` tamam.
- `cargo test --workspace --no-fail-fast -j 4` (PATH'te cbin): 70 benzersiz başarısız ad; koord-m5-cargo-fails.txt (63) ile fark: yeni görünenler 6 `group65_*` tarih/NUL testi (Tur 4 notundaki "10 group65 tarih testi", benim değişikliklerimle ilgisiz), `c_align_5h_tests::b_functions` (düzeltildi, 0254d273) ve doktest satır numarası (`src/lib.rs - libversion (line 93)`, aynı test, +2 satır). koord-m6-cargo-fails.txt geldiğinde karşılaştırılmalı.
- Boyut: release CLI 8146592 -> 8146560 bayt (ext-* ile ayrıştırma bağlayıcıda zaten atılan kodu etkilemiyor; kazanım `cargo build -p sqliters` kütüphanesinde).

## Kalan (öncelik sırasıyla)
1. Y-21 genel nesne türü izlemesi (değer başına tür bayrağı; WIP yamanın `num` alanı fikri geçerli, ama `expr.rs` shimmer ve `numeric_reps` ile birleştirilmeli).
2. Y-23 GEOPOLY, ardından carray.
3. fts5corrupt5-14.1 (OOM sınıfı).

# Tur 7 (referans bb144c77; dal uzanti)

## Yapılanlar
| Commit | İçerik |
|---|---|
| af2a8f2c | **Y-23 GEOPOLY** (`ext/rtree/geopoly.c`, `crates/sqliters-ext/src/rtree/geopoly.rs`): geopoly modülü R-Tree üstünde (nDim=2, nAux `_shape` dahil, `a0=coalesce(?2,a0)` yazma SQL'i), `geopoly_*` işlevleri, `geopoly_group_bbox`, geopolyOverlap taraması, xBestIndex/xFilter/xUpdate/xFindFunction. Feature `geopoly` (rtree ister), seçenek ENABLE_GEOPOLY, `geopoly_enabled()`. iVersion 3 olduğundan integrity_check atlar (pragma.c:2236). İşlev bayrakları `tools/funcdump.c` + `gen_funcs.py`, `builtin_funcs.rs` yeniden üretildi. **carray** (`src/carray.c`, `crates/sqliters-ext/src/carray.rs`): eponim modül (build.c:452'deki gibi aramada kaydolur), `"carray-bind"` ve `"carray"` işaretçileri, `Statement::bind_pointer` (BoundParams'a 4. eleman `param_ptr`, `Vdbe::bind_pointer`), `CarrayMemory` metin/blob dizilerine genişledi (`CarrayData`), Tcl: `sqlite3_carray_bind`, `bind_carray_intptr`, `intarray_addr` vb., `inttoptr()`, `ifcapable carray`. Ayrıca `x IN tvf(?)` argümanlarındaki parametreler artık sayılıyor (`collect_expr_params`). ENABLE_CARRAY yalnız Tcl ikililerinde açık, CLI varsayılanında kapalı. |
| 493dc9c1 | `SQLITE_SERIES_CONSTRAINT_VERIFY=1` (main.mk:1848, yalnız testfixture): `set_series_constraint_verify`, `generate_series(0,0,0)` boş döner (tabfunc01-1370). |

## Doğrulama
- Ad hoc geo1/geo2 betikleri C testfixture ile birebir (pragma function_list/module_list, gölge tablolar, rename, update, replace, savepoint, 300 satırlık ağaç).
- Tcl (run-all.sh, etiket ref-k-*): rtree*.test taban ile eşit (rtree3 sayı farkı eskiden de vardı; rtreeD eskiden de boş). carray01 30/30, carray02 25/25, carrayfault 17/17 (C 181: carray ayırma noktaları bütçeye bağlı değil, `bellek-sayi` kapsam eksiği), tabfunc01 262/262.
- generate_series kullanan 8 dosyada merge1 (8/16) ve schemareset (19/29) önceki Rust koşularıyla aynı, yeni bozulma yok.
- CLI varsayılan ve `--no-default-features` derlenir; ikisinde de geopoly/carray modülü yok. `cargo check -p sqliters-core --features geopoly,carray --tests` tamam.

## Yapılmayanlar / kalan
1. **Y-21 genel nesne türü izlemesi** (Görev 3) bu turda BAŞLANMADI. `pure_str` (interp.rs:55, harness.rs:5977) yerinde duruyor. Plan: TclScalar'a tür bayrağı (int/double iç temsili: sayısal kullanımda kazanılır, `set y $x` paylaşır), dbPrepareAndBind (tclsqlite.c:1498-1545) karar noktası bayrakla verilir. Etkisi tüm Tcl dosyalarında ölçülmeli (tam koşu ~70 dk).
2. fts5corrupt5-14.1 (OOM sınıfı) yapılmadı.
3. carrayfault: C'nin 181 alt testine ulaşmak için carray ayırma noktalarının bütçeye bağlanması (sqlite3_carray_bind malloc, metin kopyası) gerekir.
4. `-static`/`-malloc` carray bağlamalarında veri her zaman kopyalanır (güvenli Rust'ta Tcl ile paylaşılan bellek yok); seçenek denetimleri C'deki gibi.

## Tam cargo testi (tur 7)
`cargo test --workspace --no-fail-fast -j 4` (cbin PATH'te): koord-m6-cargo-fails.txt (70) ile karşılaştırma: tek yeni gerçek fark, Cargo feature birleşmesiyle geopoly/carray'ın çalışma anında varsayılan açık olmasıydı (5 test: compile_options, module_list, 3 group65 function_list). Düzeltme: ENABLE_GEOPOLY / ENABLE_CARRAY bitleri Cargo feature'ından değil yalnız `set_geopoly_option` / `set_carray_option` çağrısından açılır (Tcl harness çağırır). Bu 5 test düzeltmeden sonra ayrı koşuldu ve geçti; ardından tam koşu yinelenmedi. `c_align_5h_tests::b_functions` artık geçiyor. (`src/lib.rs - libversion` doctest satır numarası 91 -> 93 kaydı, aynı başarısızlık.)

# Tur 8 (referans bb144c77; dal uzanti)

## Yapılanlar
| Commit | İçerik |
|---|---|
| 2c00dd8c | **Y-31 özellik anlamı.** `sqliters-core`: `geopoly-code` / `carray-code` yalnız modülü derler (tclsuite bunları açar, ENABLE bitini çalışma anında `set_*_option` ile açar); kullanıcı özelliği `geopoly` = `geopoly-code` + `rtree` + `sqliters-types/geopoly` (bit varsayılan açık), `carray` = `carray-code` + `sqliters-types/carray`. Aynı kusur `dbpage-vtab`te de vardı (tclsuite özelliği açıyor, sabit dizi cfg ile ikiye bölünüyordu): ENABLE_DBPAGE_VTAB artık EXT_OPTIONS bit 7, `set_dbpage_option`/`dbpage_enabled`, çekirdekteki ayrı AtomicBool kalktı, tclsuite `dbpage-vtab` özelliğini açmıyor. `ext-*` özellikleri yalnız koddur (hiçbiri bağlantıya kendiliğinden kaydolmaz), ayrıma gerek yok. docs/OZELLIKLER.md 1.4 madde 6. |
| (Y-21 turu, aşağıda) | **Y-21 genel nesne iç temsili.** `crates/sqliters-tcltest/src/interp.rs`: `TclScalar.rep: Rep` (`Infer` eski davranış: metne bakarak, `Str` saf metin, `Lit` betik değişmezi, `List` liste nesnesi, `Int`, `Double`). `pure_str` kalktı. Kaynaklar: değişmez sözcükler (`Lit`), `$var` tek başına sözcük (değişkenin temsili aktarılır, `set y $x`, proc argümanı, `return $x`), komut sonuçları yan kanalla (`last_result_rep`, `last_result_is_bytearray` gibi): `expr` (Int/Double/Str), `incr`/`llength`/`string length…` (Int), diğer `string` alt komutları, `join`, `split`, `subst`, `append` (Str), `list`/`lrange`/`lsort`/`lindex`/`dict get`/`foreach`/`array set` (kaynak Str/Lit ise elemanlar Str, değilse Infer/List), `db one`/satır değişkenleri (SQL türüne göre Int/Double/Str), `db eval` listesi (List). `expr` işleneni olan `$var` kendi nesnesini sayısal yapar (`shimmer_last_var`); değişmez nesne ise `lit_reps` (metin → Rep) tablosuna girer: Tcl'de aynı metinli değişmez nesne yorumlayıcı boyunca paylaşılır (`incr`, `expr` işleneni, `expr` içindeki sayı sabitleri). Bağlama: `tcl_sql_parameter_value` (harness.rs) `eff_rep` ile tclsqlite.c:1498-1545'teki `typePtr` kararını verir. Araç: scratchpad'de `zz_rep2.test` + `cmp.sh` (C testfixture ile 71 durum karşılaştırması: 5 fark kaldı, aşağıda). |

# Tur 9 (dal uzanti; referans bb144c77)

## Yapılanlar
| Commit | İçerik |
|---|---|
| c71a1679 | **carray bellek bütçesi.** carray.c:131 (carrayConnect nesnesi), :151 (carrayOpen imleci), :462 (carray_bind), :490 (SQLITE_TRANSIENT kopyası, boyut mFlags'e göre) ve test1.c:4620-4780 `sqlite3_carray_bind` (dizi, metin başına mprintf, blob başına malloc64; sıfır uzunluklu blob NULL, yani NOMEM; `-malloc` n+16) C sırasıyla `membudget::charge` ile bütçeye bağlandı (`CarrayBind.guards`). carrayfault 17 -> 49 alt test (C 181: kalanı open/prepare ve VFS kilit ayırmaları, yani başka katmanlar; carray payı C ile aynı: bind 2/3/4/5 nokta, imleç 1). `tests/v6b_compile_options.rs` kullanıcı özelliği açıkken ENABLE_GEOPOLY/CARRAY'ı sayar. |
| 6f5ad2b2 | **appendvfs.** `sqliters_vfs::appendvfs::AppendVfs` (appendvfs.c apndOpen/ReadMark/Write/Truncate/FileSize/Fetch/FileControl). Özellik: `sqliters-vfs/appendvfs` = kök `ext-appendvfs` (CLI ve tclsuite açar). CLI: `-append`, `.open --append`, dosya sonunda `Start-Of-SQLite3-` işareti varsa bayraksız (shell.c.in:5241 deduceDatabaseType). Tcl: `load_static_extension db appendvfs` ("apndvfs", kapalı db olabilir), `vfs=apndvfs` URI/`sqlite3 -vfs`; `::tcl::mathfunc::NAME` komutları. CLI ile üretilen dosya C kabuğununkiyle bayt bayt aynı (page_size, 2000 insert, delete, vacuum). avfs.test script-error -> 13/18. |

## Doğrulama (bu tur)
- Y-31 matrisi: varsayılan `cargo test -p sqliters` (geopoly/carray modülü yok, compile_options yalın: `no such table: carray`, ENABLE_* 0); `--features geopoly,carray` (modüller çağrısız kullanılır, compile_options 2 ek satır, 13 geopoly_* işlevi). Tcl ikilileri yalnız `*-code` derler. OZELLIKLER.md 1.4 madde 6 zaten matrisi anlatıyor.
- fts5corrupt5-14.1 (eaf668d0): fts5_index.c:1197-1200 `sqlite3Fts5MallocZero(&rc, nTotal*sizeof(Fts5StructureSegment))` nTotal<nMerge denetiminden SONRA, nSegment denetiminden ÖNCE; port aynı sırada (kod okundu; dosya sonuçları tam koşuda).
- `pure_str` zaten kaldırılmış (grep boş).
- Tam Tcl koşusu (Y-21): `ref-p-y21full` (donmuş ikili scratchpad/ref-p/bin1, carray ve appendvfs değişikliklerinden ÖNCE): bakınız son rapor.

## Bulunan, bu turda kapatılmayan
1. **`SELECT * FROM pragma_integrity_check` / `pragma_quick_check`** (hem CLI hem Tcl): "unknown error". Neden: iç içe PRAGMA programı `vdbe_host.rs` `WriteHost::btree(1)` ister (OP_IntegrityCk p5=1, temp veritabanı), temp b-tree henüz açık değil (`slot.btree` None), `vdbe.rs:4624` "IntegrityCk without its b-tree". Düz `PRAGMA integrity_check` çalışıyor (adım temp'i önceden açıyor). Çözüm statement yaşam döngüsü alanında (f25 ajanı; vdbe_host.rs/db_set.rs). avfs-3.1..3.5 bunu bekliyor.
2. **swarmvtab** (unionvtab.c:196-760, 893-1000; swarmvtab/2/3 testleri) başlanmadı. Plan: `misc_ext/unionvtab.rs`e `bSwarm` kolu: UnionSrc.zFile/zContext/nUser/db, LRU `pClosable`, `nMaxOpen` (9), `unionOpenDatabaseInner` (ayrı salt-okunur bağlantı `Connection::open_with_flags(file, READONLY|URI)`, bulunamazsa `pNotFound` UDF'i), `unionInvokeOpenClose`, "swarmvtab: ..." seçenek hataları; `sqlite3_create_module(db,"swarmvtab")`.
3. carrayfault'un kalan 132 alt testi open/prepare/VFS-kilit ayırma noktalarına bağlı (carray dışı).

## Doğrulama sonucu (Tur 9)
- Tam `cargo test --workspace --no-fail-fast`: benzersiz başarısız test adları koord-m7'nin 63'üyle AYNI (yeni yok, düzelen yok; `result: FAILED` özet satırları ad değil). Not: carray bütçe değişikliğinden sonra koşuldu.
- CLI betikleri (`run-sql.sh rs ref-p-sql`): 28 dosyanın hepsi koord-m7-sql ile aynı.
- Y-21 tam Tcl koşusu YARIM BIRAKILDI (yük altında ~35 dk'da 631/1543 dosya; ikili: R14 birleşik durum, carray/appendvfs ÖNCESİ; dizin `target/c-ref-runs/ref-p-y21full`, `files.txt` listesi). Biten ilk ~620 dosya (a..~pager) koord-m7 ile eşit; farklar: carray01/02/carrayfault (R11 iyileşme), ctime 75->77 (C 89), e_fts3 5813->5817, fts3snippet 1634->1682 (iyileşme yönünde; Y-21'in fts3 bağlama düzeltmeleri); mmap4/pagerfault/fuzz/backup_ioerr/fts3rnd "no-result" = durdurulduğunda işlemdeydi veya koord-m7'de de timeout. Kalan dosyalar için `tools/c-ref/run-all.sh rs <etiket> <liste>` ile liste verilerek sürdürülebilir (yeni derlemeyle, appendvfs dahil: avfs.test script-error -> 13/18).
