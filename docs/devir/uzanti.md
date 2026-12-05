# Devir notu: dal `uzanti` (worktree sqliters-fts3)

Başlangıç: 32c5b8c7. Görev: Y-20, Y-17, Y-19, Y-21.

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

## 2. Yarım iş / yapılmayanlar

### Y-19 (modül deyimlerinde UTF-8 olmayan metin BLOB oluyor) — yapılmadı, tasarım kararı gerek
Kaynak: `module_row_value` (sqliters-core/src/vdbe_host.rs). Test: `create virtual table t using fts5(a,b); insert into t values(cast(x'ff616263' as text),'x');
select typeof(c0),hex(c0) from t_content;` C: `text|FF616263`, port: `text|EFBFBD616263` (baytlar xUpdate girişinde kaybolur). `Value::Text` bir `String`, yalnız
geçerli UTF-8 tutar. Modül girişi yolları (VTabUpdateOperation değerleri, filter argümanları, VTabHostContext::execute_sql/query_sql satır ve parametreleri) yalnız `Value` taşır.
`RuntimeValue.raw_utf8_text` ve `VirtualCursor::column_raw_text` çıkış yönünde var.
Seçenekler: (a) Value'ya ham metin varyantı (geniş etki), (b) modül yolu için `RuntimeValue` taşıyan ikinci bir kanal, (c) metin için `Vec<u8>`'li özel bir tür.
Kullanıcı kararı gereken: C'ye en sadık seçenek (a)/(c) ama dokunulan yüzey çok geniş; karar bekliyor.

### Y-21 (Tcl `$var` bağlaması) — yarım, geri alındı
tclsqlite.c dbPrepareAndBind (1517-1545) Tcl nesne türüne göre bağlar. Denenen yaklaşım `docs/devir/uzanti-y21-wip.patch`'te: `TclScalar.num`
(0 yok, 1 int, 2 double), `last_result_num`, tek `$var`/`[cmd]` kelimelerinin türünü taşıma, `incr`/`expr`/`llength`/SQL sonucu için tür atama, `expr` içinde
değişkenin sayıya "shimmer" edilmesi, `tcl_scalar_to_sqlite_value` (sayı olmayan nesne = TEXT). Bu yama waloverwrite (22 → 12) ve with1 (117 → 112)
dosyalarını bozdu, çünkü türü olan nesnelerin hepsi (foreach/for değişkenleri, `string length`, `file size`, `lindex` sonuçları vb.) izlenmiyor: sayı türünü
`TclScalar` taşımalı ve her komutun sonucu doğru türü bildirmeli. Bu yüzden yama commit'lenmedi (çalışma ağacı temiz). fts3prefix-3.2/3.4 hâlâ açık.
Önerilen yol: önce hangi komutların sayı nesnesi döndürdüğünü tek tek listelemek (Tcl 9 kaynağı), sonra yamayı genişletip d22 ile geniş karşılaştırma.

## 3. Kalan işler (öncelik sırası)
1. Y-21'in tamamlanması (yukarıdaki yama başlangıç noktası; d22/d23 ile geniş doğrulama şart).
2. Y-19 için kullanıcı kararı sonrası uygulama.
3. fts5MergePrefixLists nTail<0 farkının kök nedeni; corruptC-8.1 için hata sonrası devam tasarımı.
4. rtree1-28.*, rtreefuzz001-500 farkları.
