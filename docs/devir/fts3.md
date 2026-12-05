# Devir notu: fts3 dalı (F4.4, FTS3/FTS4 portu)

Dal `fts3`, worktree `/home/hakan/github/sqliters-fts3`. Ölçümler: etiketler `fts3-b-*` (`target/c-ref-runs/`), taban `taban-c`.

## 1. Yapılanlar (commit sırası)
1. (önceki tur) FTS3 çekirdeği: `util.rs`, `tokenizer.rs` (simple), `expr.rs`, `table.rs`, `segment.rs`, `eval.rs`, `mod.rs`.
2. `9d5f1651` Yardımcı işlevler snippet/offsets/matchinfo/optimize: `fts3/aux.rs` = fts3_snippet.c. C'nin yolu: gizli kolon `sqlite3_result_pointer(.., "fts3cursor")` (fts3.c:3535), `fts3FindFunctionMethod` (fts3.c:3907). Çekirdekte yalnız genel kancalar: `VirtualCursor::column_pointer` (vtab_api.rs), `VTabScalarFunction::new_with_host` + `VdbeHost::vtab_scalar_call` (vdbe.rs OP_Function, vdbe_host.rs). FTS'ye özgü dağıtım yok. lib.rs: offsets/matchinfo/optimize için "unable to use function ... in the requested context" kayıtları.
3. `7e2e1ba5` porter (fts3_porter.c, `porter.rs`) ve unicode61 (fts3_unicode.c, `unicode.rs`; fold/diacritic fts5_unicode.rs ile ortak, `sqlite3FtsUnicodeIsalnum` tablosu yeni).
4. `5a82dec5` fts3ExprBalance/CheckDepth/ParseUnbalanced (fts3_expr.c:775-1052), test işlevleri fts3_exprtest/fts3_exprtest_rebalance/fts3_tokenizer_test (`fts3/test.rs`, kayıt `Connection::register_test_fts3_sql_functions`), `sqlite_fts3_enable_parentheses` bağlı değişkeni (interp.rs), `TokenizerRegistry` bağlantı düzeyinde paylaşılır (`VTabRegistry::fts3_tokenizer_registry`). Tcltest `do_malloc_test` taslağı artık C döngüsünün görünür yan etkisini (test.db'yi sıfırlamak) yapıyor.
5. `da8bb158` fts4aux (fts3_aux.c, `fts3/auxtab.rs`); `Fts3HashWrapper.pTabList` karşılığı kayıt defterinde (`tab_connected/tab_disconnected/tab_desc_idx`); modül SQL hatalarında yalnız sonuç kodu (`bare_rc`, fts3SqlStmt gibi: dış deyim "SQL logic error" verir).
6. (bu turun son commit'i) `rebuild` ve `integrity-check` özel girdileri (`fts3/special.rs`; fts3DoRebuild, sqlite3Fts3IntegrityCheck, fts3ChecksumIndex).

## 2. Durum (etiketler fts3-b-3 .. fts3-b-9; her dosya taban-c'de pass)
Tam geçen (Rust): fts3aa 58/58, fts3ab, fts3ac 28, fts3ad 11, fts3al, fts3b 20, fts3near 45, fts3expr 121, fts3expr2 1996, fts3expr3 335, fts3expr5 9, fts3aux1 104, fts3aux2 29, fts3corrupt2 3925, fts3corrupt3, fts3corrupt5 (+ önceki turdaki ab/ae-aj/e vb.). fts4unicode 100/103.
Kısmi (son bilinen): fts3ao 37/40, fts3f 3/4, fts3matchinfo 127/147, fts3matchinfo2 0/1, fts3offsets 9/10, fts3snippet2 8/9, fts3sort 353/379, fts4aa 51/52, fts3comp1 30/34, fts3corrupt7 16/17, fts3corrupt4 114/158. Son koşu sonuçları (b-9: fts4check, intck1, docid, onepass, noti, integrity, misc, langid, growth2, merge5, incr): bkz. `target/c-ref-runs/fts3-b-9/`; b-9 sonucu (rebuild/integrity-check sonrası; b-3'e göre): fts4check 20->36/41, fts4docid 146->186/192, fts4langid 207->247/308, fts4onepass 43->57/67, fts3misc 40->46/50, fts4intck1 5->6/8, fts4noti 77->79/82; fts4growth2 çok yavaş (koşu yarıda kesildi, sonuç yok).
Tam koşu listesi (92 dosya, fts3fault/malloc/rnd hariç) `fts3-b-3` etiketinde; en eski ölçüm.

## 3. Yarım iş
Yok (her şey commit'li). Çalışan arka plan işi bırakılmadı.

## 4. Kalan işler (öncelik sırasıyla)
1. **Modül içi `SAVEPOINT`/`RELEASE`/`ROLLBACK TO`** (engine.rs `is_module_dml_or_query` yalnız Select/Insert/Update/Delete/Explain/CreateTable/DropTable/AlterTable ve bazı pragmaları makinede çalıştırıyor; diğeri `module_statement_not_run` ile "not ported: module sql: Savepoint" veriyor). `optimize` (fts3_write.c sqlite3Fts3Optimize: `SAVEPOINT fts3`) buna dayanır. Etkilenen: fts3d, fts4growth, fts4noti, fts3first, fts3matchinfo-4.4, fts4langid-2.2, fts4opt vb. Çekirdek/engine alanı (A5 ajanı); bu dal dokunmadı. İstenen: Stmt::Savepoint/Release/Rollback(to) için C'nin OP_Savepoint programı modül SQL yoluna bağlanmalı.
2. **Artımlı birleştirme**: `merge=X,Y`, `automerge=N` (fts3DoIncrmerge, fts3DoAutoincrmerge, IncrmergeWriter, NodeWriter, fts3IncrmergeNext..., fts3_write.c:~3700-5230) ve sync'te autoincrmerge. fts4merge (539 alt test), fts4merge2, fts4growth, fts4incr, fts4opt bunu bekliyor. Şimdilik `special_insert` bu komutlar için "SQL logic error" döner.
3. Tcl kancaları (fts3_test.c): `fts3_test_varint`, `read_fts3varint`, `make_fts3record`, `fts3_near_match`, `fts3_configure_incr_load`, `fts3_test_tokenizer`, `install_fts3_rank_function`, `sqlite3_drop_modules`, `fts3_tokenizer()` SQL işlevi (+ `SQLITE_DBCONFIG_ENABLE_FTS3_TOKENIZER` = 0x3ec çekirdekte yok; `sqlite3_value_frombind` yolu). fts3varint 65, fts3c 86, fts3d 20, fts4record, fts3atoken/atoken2, fts4unicode-11/12, fts3conf, fts3dropmod, fts3rank, fts3auto bunlara bağlı. Tcl yardımcıları (`do_write_test`, `do_select_test`, `do_restart_select_test`) için malloc_common.tcl yerel taslak harness.rs'te; e_fts3/fts3defer/fts3query/fts3snippet/fts3cov bunları bekliyor.
4. Modüller: fts3tokenize (fts3_tokenize_vtab.c; fts3tok1, fts3tok_err, fts4unicode-11.1), fts4term (fts3_term.c; fts3prefix, fts3conf).
5. Ertelenmiş belirteçler (fts3defer*: fts3EvalSelectDeferred, MSR/incremental doclist) ve `fts3EvalPhraseStart` artımlı yolu; şu an doclist'ler tamamen yükleniyor.
6. Kalan yardımcı işlev farkları: fts3matchinfo 20, fts3sort 26, fts3ao-2.5/2.9/6.2.1, fts3f-1.3, fts3offsets-1.5.1, fts4aa-1.9, fts3snippet-3.1: tek tek incelenmedi.
7. fts3comp1-3.4/3.5/4.2/4.3: modülün kendi SQL'i `compress`/`uncompress` işlevlerini (trusted_schema=OFF, -directonly) çağırırken C "SQL logic error" veriyor (iç deyim SQLITE_PREPARE_FROM_DDL bayrağıyla hazırlanıyor olmalı; fts3_write.c fts3SqlStmt + sqlite3Fts3PrepareStmt'a bak). Rust'ta iç deyim bu bayrağı taşımıyor.
8. fts3onepass-3.1.1.a: C "constraint failed", Rust "UNIQUE constraint failed: ft2_content.docid": `bare_rc` Constraint koduna da uygulanmalı mı? (şu an yalnız Error kodlu mesajlar değil, tüm kodlar bare; b-9 sonucuna bak).
9. Bayt eşliği: %_content/%_segments/%_segdir/%_docsize/%_stat (hex) için C ile karşılaştırma yapılmadı (yalnız önceki turdaki basit betikler).
10. fts3corrupt4/6/8, fts3fuzz001, fts3misc (4.4, 4.6, 7.x, 8.x, 9.1), fts3corrupt-6.10/8.3: bozuk veritabanı denetimleri (doclist/segment doğrulaması) eksik; incelenmedi.
11. Temizlik: tokenizer.rs sonunda kullanılmayan SimpleCursor, table.rs pending_list_append artıkları, expr.rs `p_root` uyarısı (expr_balance'ta ilk atama).
12. engine.rs IN-döngüsü `BufferedVtabCursor` sarmalayıcısı `column_pointer` iletmiyor (engine izi; FTS3 yardımcı işlevleri IN altında çalışmaz).

## Kullanıcı kararı gereken
- Yok (yardımcı işlev dağıtımı koordinatör kararıyla C'nin işaretçi yoluna bağlandı).
- Bilgi: `fts3aa-10.1` (tetikleyici + modül SQL "Delete") b-8'den beri geçiyor; neden yukarıdaki işlemlerle kapandığı ayrıca incelenmedi.

## Gerileme kontrolü
b9 ikilisiyle: fts5ab 286/286, fts5ea 32/32, fts5aa 1015/1021 (d21 ile aynı), rtree1 352/378 (aynı), vtab1 1 hata (aynı), vtabA 18/18; vtab2-5.3 "table <bozuk bayt> already exists" hatası bu dalda görüldü (d21'de vtab2 pass, ama dalın tabanı daha eski; FTS ile ilgisi yok gibi, doğrulanmadı). `cargo test -p sqliters-ext -p sqliters-types` temiz.
