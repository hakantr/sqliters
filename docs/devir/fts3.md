# Devir notu: fts3 dalı (F4.4, FTS3/FTS4 portu)

Dal `fts3`, worktree `/home/hakan/github/sqliters-fts3`. Ölçümler: etiketler `fts3-b-*` (`target/c-ref-runs/`), taban `taban-c`.

## 1. Yapılanlar (commit sırası)
1. (önceki tur) FTS3 çekirdeği: `util.rs`, `tokenizer.rs` (simple), `expr.rs`, `table.rs`, `segment.rs`, `eval.rs`, `mod.rs`.
2. `9d5f1651` Yardımcı işlevler snippet/offsets/matchinfo/optimize: `fts3/aux.rs` = fts3_snippet.c. C'nin yolu: gizli kolon `sqlite3_result_pointer(.., "fts3cursor")` (fts3.c:3535), `fts3FindFunctionMethod` (fts3.c:3907). Çekirdekte yalnız genel kancalar: `VirtualCursor::column_pointer` (vtab_api.rs), `VTabScalarFunction::new_with_host` + `VdbeHost::vtab_scalar_call` (vdbe.rs OP_Function, vdbe_host.rs). FTS'ye özgü dağıtım yok. lib.rs: offsets/matchinfo/optimize için "unable to use function ... in the requested context" kayıtları.
3. `7e2e1ba5` porter (fts3_porter.c, `porter.rs`) ve unicode61 (fts3_unicode.c, `unicode.rs`; fold/diacritic fts5_unicode.rs ile ortak, `sqlite3FtsUnicodeIsalnum` tablosu yeni).
4. `5a82dec5` fts3ExprBalance/CheckDepth/ParseUnbalanced (fts3_expr.c:775-1052), test işlevleri fts3_exprtest/fts3_exprtest_rebalance/fts3_tokenizer_test (`fts3/test.rs`, kayıt `Connection::register_test_fts3_sql_functions`), `sqlite_fts3_enable_parentheses` bağlı değişkeni (interp.rs), `TokenizerRegistry` bağlantı düzeyinde paylaşılır (`VTabRegistry::fts3_tokenizer_registry`). Tcltest `do_malloc_test` taslağı artık C döngüsünün görünür yan etkisini (test.db'yi sıfırlamak) yapıyor.
5. `da8bb158` fts4aux (fts3_aux.c, `fts3/auxtab.rs`); `Fts3HashWrapper.pTabList` karşılığı kayıt defterinde (`tab_connected/tab_disconnected/tab_desc_idx`); modül SQL hatalarında yalnız sonuç kodu (`bare_rc`, fts3SqlStmt gibi: dış deyim "SQL logic error" verir).
6. (bu turun son commit'i) `rebuild` ve `integrity-check` özel girdileri (`fts3/special.rs`; fts3DoRebuild, sqlite3Fts3IntegrityCheck, fts3ChecksumIndex).
7. `fdb2f1a7` Artımlı birleştirme: `fts3/incrmerge.rs` = fts3_write.c:3675-5230 (`merge=A,B`, `automerge=N`, sync'te autoincrmerge, %_stat ipucu id=1/2). Ayrıca derleme uyarıları (expr.rs `p_root`, mod.rs `let p`, `table.rs registry`) temizlendi.
8. `09986b7b` Tcl kancaları: fts3_test_varint, fts3_near_match, fts3_configure_incr_load; malloc_common `do_select_test` ailesi (harness prelude).
9. `c952b6a0` fts3tokenize (fts3_tokenize_vtab.c) ve fts4term (fts3_term.c): `fts3/tokterm.rs`.
10. `670e965a` fts3InsertData hatası yalnız sonuç kodunu iletir (`bare_rc`).
11. `75c2c443` Kancalar read_fts3varint, make_fts3record (sonuç bytearray), install_fts3_rank_function (test_hexio.c:363/392, test_func.c:859/915).
12. `42bec422` xIntegrity (fts3.c:4082, `PRAGMA integrity_check`); harness `do_faultsim_test` `iFail`'i `-prep`'e açar.

13. `7b6168a8` Ertelenmiş belirteçler (fts3EvalSelectDeferred, fts3EvalDeferredPhrase, sqlite3Fts3CacheDeferredDoclists, matchinfo 'x'), `fts3_tokenizer()` (tutamaç kayıt defteri, DIRECTONLY, frombind), `fts3_test_tokenizer`, DBCONFIG ENABLE_FTS3_TOKENIZER, `sqlite3_drop_modules`, bLock/try_lock (içerik deyimi yeniden girişi), kurucu özyineleme koruması (`begin_construct`; fts4content yığın taşması gitti), fts3PrefixParameter taşma tuhaflığı.
14. `16b68f9e` fts3PromoteSegments: ikinci sorguda parametre 2 `iLast` kalır (fts3_write.c:2057; fts4opt 26/26, fts4growth 47/47); `filc_build` kancası.
15. `4fbef65f` Tokenizer'a uzunluk -1 ile verilen metin ilk NUL'da biter (strlen); fts3snippet2 9/9.
16. `ce6ee4c5` Segment birleştirmede liste baytları fts3ColumnFilter için görünür kalır (panik gitti); harness `rand()/srand()` Tcl'in Park-Miller üreteci (fts3sort 379/379).
17. `58687d36` **FTS3/FTS4 Cargo özellikleri** `fts3`, `fts4`, `fts3-parenthesis`, `fts3-tokenizer` (sqliters-types seçenek bitleri; `compile_options()`; çekirdek yalnız açıkken modül/işlev kaydeder; tclsuite testfixture gibi FTS3+FTS4 ile başlar, çalışma anında; CLI `--features fts3,fts4`). Kapı testleri: capability tablosu testfixture'ınki (fts3=1, fts4 yok). cargo test --workspace: d22 listesinden 11 test düzeldi, yeni başarısızlık yok (PATH=.../target/sqlite-ref/cbin gerekir; worktree'ye `sqlite -> ../sqliters/sqlite` simge bağı kondu, git'e girmez).
18. `6cbfd91d` misc005 810/830: fts3PoslistNearMerge bozuk listede sonucu yok sayar, yazılan baytlar yerinde kalır (`near_trim`); modülün kendi deyimlerinde UTF-8 olmayan metin aynı baytların blob'u olarak gider (`module_row_value`).
19. `1f3f4c41` Modül deyimleri iç içe deyim olarak izlenir ("-- <sql>", vdbe.c OP_Init nVdbeExec>1): trace2 13/13. (rtree/fts5/dbstat'ın modül deyimleri de artık izleniyor, C'deki gibi.)

20. (son) optimize() işlevi SAVEPOINT/RELEASE'i tablo durumu kilitsiz çalıştırır (xSavepoint yeniden girişi işlem içinde kilitlenmeye yol açıyordu; fts3f 4/4).

## 2. Durum
Gerileme kontrolü (fts3-d-5, tclsuite-d10; d22 ile): fts3/fts4/vtab/rtree/fts5/trace dosyalarında kötüleşen yok; fts4content, fts3prefix, fts3misc, fts3ao, fts4unicode, fts5savepoint iyileşti. Notlar: fts5multiclient yalnız ikili yolu nedeniyle düşer (testfixture kardeş ikilisi aranıyor; ikili `target/c-ref-runs/bin/<etiket>/` içinde değilse), fts5corrupt7/C aynı panikle (fts5_index.rs:932 taşma; d22'de de var, FTS3 dışı), fts3f d10'da kilitleniyordu, tclsuite-d11'de düzeldi (4/4).
fts3rnd.test: srand düzeltmesinden sonra gerçekten çalışıyor; C 2 dk 20 sn, Rust debug 15 dk'da bitmiyor (performans, Faz 7 / hata ayıklama derlemesi).
fts3-d-5 etiketi: fts3*/fts4*/vtab*/e_fts3*/rtree*/trace* + fts5 + rtree ext testleri, tclsuite-d10 ile. Sonuç aşağıda "Gerileme kontrolü".
Bu turda tam geçenler: fts3d, fts3defer*, fts3auto, fts3matchinfo, fts3cov, fts4langid, fts3atoken/2, fts3dropmod, fts3first, fts4noti, fts4opt, fts4growth, fts3sort, fts3snippet2, trace2.

## 3. Yarım iş
Yok; her şey commit'li. fts3-d-5 koşusu bitmemişse koordinatör `target/c-ref-runs/fts3-d-5.tsv`'ye bakar.

## 4. Kalan işler (öncelik sırasıyla)
1. fts3corrupt4 (13 alt test: 9.1, 11.1 beklenen bozulma yerine başarı; 24.7/25.6a/b "SQL logic error" yerine "malformed" ... fts3corrupt4-13.1 panik giderildi mi kontrol), fts3misc-7.1 (bozuk db hatası TCL Error).
2. fts3prefix-3.2/3.4: `set p [string range 12 0 0]` ile bağlanan Tcl değişkeni C'de TEXT bağlanır, harness INTEGER bağlıyor (Tcl nesne tipi bilgisi harness'te yok: dize "1" her zaman tamsayı sayılıyor). Harness bağlama sezgisi; FTS3'e özgü değil.
3. fts4content bölüm 10 (`register_fs_module`, test_fs.c: `fs` sanal tablosu harness'te yok), 13.1/13.2.2 (sqlite_dbpage içerik tablosu + trusted_schema=off: "SQL logic error" beklenir; SQLITE_PREPARE_FROM_DDL ile hazırlanan modül deyimi güvensiz sanal tablo kullanımını reddetmeli).
4. fts3comp1-3.4/4.2/4.3: modül deyimleri SQLITE_PREPARE_FROM_DDL ile hazırlanır (sqlite3Fts3PrepareStmt): -directonly/güvensiz işlev çağrısı "SQL logic error" olmalı. Hazırlama bayrağı çekirdeğe iletilmiyor (`query_sql`/`execute_sql` yolu).
5. Artımlı doclist (fts3MsrIncrNext; `iColFilter`), fts3.test (`slave_test_file`/`run_test_suite fts3`: atlandı, tclsuite bu yardımcıyı bilmiyor).
6. CLI betiği misc005: `capable('bytecode')` yok (bytecode vtab ayrı özellik), 23/24 testcase (FTS3 dışı).
7. fts3integrity-1.2 ve bayt eşliği ayrışması (önceki not: b-tree sayfa sırası/serbest liste, FTS3'e özgü değil).

## Kullanıcı kararı gereken
- Yok.

## Bayt eşliği betikleri (C testfixture ve Rust tclsuite, aynı SQL)
`cmp.sh <sql>` (H = betiklerin dizini; `/tmp/c.db`, `/tmp/r.db` karşılaştırılır; C `sqlite3` CLI'ında FTS yok, bu yüzden testfixture):
```sh
#!/bin/sh
D=/home/hakan/github/sqliters
S=$(realpath $1)
H=/tmp/claude-1000/-home-hakan-github-sqliters/4a3a993e-c5d0-42cb-acb5-fe607eed28c6/scratchpad/fts3
rm -f /tmp/c.db /tmp/r.db
for w in c r; do
  { echo "set DBFILE /tmp/$w.db"; echo "set SQLFILE $S"; echo "set OUTFILE /tmp/$w.out"; cat $H/drv.tcl; } > $H/drv_$w.tcl
done
$D/target/sqlite-ref/testfixture $H/drv_c.tcl >/dev/null 2>&1
(cd /tmp && CARGO_MANIFEST_DIR=/home/hakan/github/sqliters /home/hakan/github/sqliters-fts3/target/debug/tclsuite --verbose $H/drv_r.tcl) >/dev/null 2>&1
cmp /tmp/c.out /tmp/r.out && echo SAME || { diff /tmp/c.out /tmp/r.out | head -${2:-10}; }
cmp /tmp/c.db /tmp/r.db && echo DBSAME
```
`drv.tcl`:
```tcl
sqlite3 db $DBFILE
set fd [open $SQLFILE]; set sql [read $fd]; close $fd
set cur ""
set fo [open $OUTFILE w]
foreach line [split $sql "\n"] {
  append cur $line "\n"
  if {[db complete $cur]} {
    if {[catch {db eval $cur v { set l {}; foreach c $v(*) {lappend l $v($c)}; puts $fo [join $l |] }} e]} { puts $fo "ERR: $e" }
    set cur ""
  }
}
db close
close $fo
```

## Gerileme kontrolü
fts3-c-9 tam koşuda fts3 dışı dosyalara bakılmadı; önceki tur: fts5ab 286/286, fts5ea 32/32, fts5aa 1015/1021, rtree1 352/378, vtab1 1 hata, vtabA 18/18 (değişmedi).

## R70 (dal trunk-denetim, worktree sqliters-ref)
Yapılanlar (commit sırası):
1. `47364865` tcltest `lsort` kısaltılmış seçenekleri (`-int`, `-dec`) tanır (Tcl_GetIndexFromObj). **Y-48 fts3rnd kök nedeni:** `do_orderbydocid_test` `lsort -int -dec` kullanır; `-int` yok sayılınca beklenen DESC listeleri string sırasıyla üretiliyordu (42250 sahte düşme). FTS3 hatası değildi. Küçültülmüş fts3rnd (3 deneme, 50/DESC ve 50/ASC) 1560/1560 geçer.
2. `b0a81e56` fts3SpecialInsert (fts3_write.c:5486): `zVal` NUL'da biten C dizgisi, `nVal` tüm bayt sayısı; `merge=1\0\0\0` (fts3corrupt4-24.7, 25.6a/b, 28.8).
3. `35678b78` tcltest `register_fs_module` artık test_fs.c `fs` modülünü de kaydeder (`fs_metadata_fixture.rs`): fts4content bölüm 10 (136/136).
4. `b7d3f74a` **Artımlı doclist** (C'de `bIncr`; Rust'ta hiç yoktu, her öbek bütün yükleniyordu): `segment.rs` msr_incr_start/next/restart (fts3_write.c:2707-2900), `eval.rs` eval_phrase_start (fts3.c:4599 bIncrOk), incr_phrase_token_next/incr_phrase_next (4825-4960), `aux.rs` eval_restart (5876), msr_cancel (5917), eval_phrase_poslist'in bIncr parçası (6206), offsets()'te fts3ExprRestartIfCb. Yaprak düğümler hâlâ bütün okunur (fts3SegReaderIncrRead/nPopulate yok). fts3corrupt4 9.1, 43.2, 47.3, 51.1 düzeldi.
5. `eval.rs` poslist kuyruğu (fts3corrupt4-11.1): C okuyucuya doclist tamponuna işaretçi verir; bozuk sütun başlığı sonraki kayda taşar. `Phrase::poslist` artık 0x00'dan sonra 64 bayt kuyruk taşır (`POSLIST_TAIL`).
6. `a01096b1` tcltest `fts3_test_varint` 64 bit işaretsiz tamsayı kabul eder (fts3varint 67/67).

Sonuçlar (Rust, bu dal): fts3corrupt4 157/158, fts4content 136/136, fts3ao 40/40, fts3misc 50/50, fts4unicode 103/103, fts3varint 67/67, fts3comp1 34/34 (zaten geçiyordu; 3.4/4.2/4.3 sorunu yok).

Kalan / kaydedilenler:
- **fts3corrupt4-50.1: btree.** `SELECT count(*) FROM t1_segdir` (bozuk 7. sayfa: hücre göstergeleri içerik alanı dışında) C'de 2 döner, Rust btree `page::parse` "malformed" verir; C hücreyi yalnız erişirken ayrıştırır, içerik başlangıcı denetimi yalnız integrity_check'tedir. FTS3 dışı; btree sahibine.
- **fts4merge4 (C 17/17, Rust SKIP):** `ifcapable shared_cache` ve `sqlite3_enable_shared_cache`; kaldı (paylasim). fts3shared aynı.
- **vtab2-5.3:** şema yükleme ("malformed database schema ... already exists"); kaldı (paylasim).
- **Faultsim/malloc sayıları** (e_fts3 91734/5904, fts3cov, fts3fault*, fts3malloc, fts3snippet, fts3expr*, fts3tok_err, fts3defer, fts4merge2, vtab_err): hepsi `pass`; fark yalnız `do_malloc_test`/`do_faultsim_test` döngü sayısı (bellek-sayi, R+ kapsamı). Eksik alt test yok.
- fts3rnd: bkz. son rapor (koşu sonucu).
- Artımlı yaprak okuma (fts3SegReaderIncrRead, `fts3_configure_incr_load` etkisi) portlanmadı: yalnız çok büyük (>chunksize) düğümlerde bozuk veri davranışını etkiler.
- NEAR kırpma (fts3EvalNearTrim) C'de doclist tamponunu yerinde düzenler; artımlı okumada tampon düğümün kendisidir (fts3SegReaderNextDocid'deki "edited in place" notu). Rust kopya üzerinde çalışır; sonraki docid'in ayrıştırılması yalnız bozuk veride farklanabilir.
