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

## 2. Durum (etiket fts3-c-9 tam koşu; fts3-c-10 son doğrulama)
Yeni tam geçen: fts4merge 820/820, fts4merge2 340/340, fts4check 41/41, fts4intck1 8/8, fts4record 14/14, fts3c 94/94, fts3rank 6/6.
Kısmi (c-9, c-10 öncesi sayılar): e_fts3 5776/5786, fts3ao 38/40, fts3auto 851/921, fts3comp1 30/34, fts3corrupt4 126/158, fts3corrupt6 9/11, fts3corrupt7 16/17, fts3cov 400/404, fts3defer 363/412, fts3defer2 13/19, fts3defer3 5/7, fts3f 3/4, fts3first 68/70, fts3fuzz001 6/8, fts3matchinfo 133/147, fts3misc 47/50, fts3prefix 30/35, fts3snippet2 8/9, fts3sort 353/379, fts4aa 51/52, fts4growth 37/47, fts4incr 12/13, fts4langid 251/308, fts4noti 79/82, fts4opt 18/26, fts4unicode 102/103.
Betik hatası: fts3.test (`slave_test_file` yok), fts3d (modül içi SAVEPOINT), fts3atoken/atoken2 (`fts3_tokenizer()` yok), fts3dropmod (`sqlite3_drop_modules`), fts4content (yığın taşması/sonuçsuz).
Gerileme yok.

## 3. Yarım iş
Yok; her şey commit'li, çalışan işlem yok.

## 4. Kalan işler (öncelik sırasıyla)
1. **Ertelenmiş belirteçler** (fts3.c fts3EvalDeferredPhrase/fts3EvalSelectDeferred/sqlite3Fts3EvalTestDeferred; fts3_write.c sqlite3Fts3DeferToken/CacheDeferredDoclists). Kapatır: fts3defer*, fts3auto 3.x.4 "malformed", matchinfo 'x', muhtemelen fts3matchinfo. En büyük kazanç.
2. **`fts3_tokenizer()` SQL işlevi** (fts3_tokenizer.c:64, `fts3TokenizerFunc`) + `fts3_test_tokenizer` (fts3_test.c) + DBCONFIG ENABLE_FTS3_TOKENIZER (0x3ec). Tasarım önerisi: 8 baytlık tutamaç kayıt defteri; `sqlite3_value_frombind` için `RuntimeValue::is_from_bind()` var; "unsafe use of fts3_tokenizer()" için DIRECTONLY bayrağı. Kapatır: fts3atoken, fts3atoken2, fts4langid-4.x, fts4unicode-12.2.
3. `sqlite3_drop_modules` (core; fts3dropmod).
4. **Modül içi SAVEPOINT/RELEASE/ROLLBACK TO** ("not ported: module sql: Savepoint"; optimize kullanır): motor hattının işi. fts3d, fts4growth, fts4noti, fts3first, fts4opt, fts3prefix alt testleri buna bağlı. Ayrıca engine.rs IN-döngüsü sarmalayıcısı `column_pointer` iletmiyor.
5. Artımlı doclist (fts3MsrIncrNext, fts3_write.c:2759): `iColFilter` yalnız burada okunur; bu port edilirken `MultiSegReader.i_col_filter` alanı geri eklenmeli (uyarı nedeniyle kaldırıldı).
6. fts3comp1 prepare bayrakları (modül SQL'i `compress`/`uncompress` -directonly işlevlerini çağırırken SQLITE_PREPARE_FROM_DDL), vtab2-5.3, fts3corrupt4/6/7, fts3fuzz001, fts3misc 4.4/4.6/8.2 bozuk veritabanı denetimleri, fts3matchinfo/fts3sort/fts4langid-2.2/fts4aa-1.9/fts3f-1.3/fts3snippet-3.1 incelenmedi.
7. fts3cov-2.1 (nodesize=24 + optimize sonrası segdir kökü; "SQL logic error", muhtemelen optimize'ın SAVEPOINT'i) ve fts3cov-5.2/5.6.persistent, fts3cov-9.5.
8. fts3integrity-1.2 FTS3'e özgü değil: iki bağlantılı `CREATE TABLE` sonrası Rust "Page 8: never used" (C: ok); düz tablolarla da çıkıyor (motor/pager, serbest sayfa listesi). Koordinatöre: ham dosya baytları ~530 INSERT'ten sonra C'den ayrışıyor (b-tree sayfa sırası/serbest liste farkı, FTS3'e özgü değil; db sayfası 2 (sqlite_master) rootpage işaretçileri 63,65,.. vs 63,66,..). 
9. Bayt eşliği: aşağıdaki betikle; 529 INSERT'e kadar (merge1.sql tipi) FTS3 gölge tabloları bayt bayt aynı, 529'dan sonra sayfa ayrımı yukarıdaki nedenle.
10. fts4content: Rust'ta yığın taşması (incelenmedi).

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
