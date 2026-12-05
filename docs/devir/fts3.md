# Devir notu: fts3 dalı (F4.4, FTS3/FTS4 portu)

## 1. Yapılanlar
Tek commit (adım 1): `crates/sqliters-ext/src/fts3/` altında C `ext/fts3` portunun çekirdeği.
- `util.rs`: fts3.c varint/poslist/doclist birleştirmeleri (fts3PoslistMerge, PhraseMerge, NearMerge, DoclistOrMerge, DoclistPhraseMerge, FirstFilter, ColumnFilter).
- `tokenizer.rs`: fts3_tokenizer.c (spec ayrıştırma, kayıt defteri), yalnız `simple` belirteçleyici.
- `expr.rs`: fts3_expr.c (OR/AND/NOT/NEAR, kolon öneki, -terim, ^, *, tırnaklı öbek). `fts3ExprBalance` YOK (yalnız derinlik denetimi).
- `table.rs`: Fts3Table, bekleyen terimler (fts3_write.c pending terms, flush).
- `segment.rs`: segment okuyucu/yazıcı, segment_merge, promote, do_optimize.
- `eval.rs`: fts3EvalStart/NextRow/TestExpr/NearTest (eager, ertelenmiş belirteç yok).
- `mod.rs`: fts3/fts4 modülü, fts3InitVtab, best_index, update, filter/next/column, işlem kancaları.
- Kayıt: `sqliters-core/src/vtab.rs` (fts3, fts4 FTS5'ten önce), tclsuite/harness'te fts3/fts4/e_fts3 dosyaları ve `fts3`, `fts3_unicode`, `fts4_deferred` yetenekleri.
- Doğrulama: basit CREATE/INSERT/MATCH betiğinde segdir kök baytları C ile aynı (t1.sql, t2.sql order=desc). FTS5/RTree/vtab1 sonuçları d20 ile aynı.

## 2. Durum (etiket fts3-a-1, 87 dosya; taban-c hepsi pass)
Tam geçen: fts3ab, ae, af, ag, ah, ai, aj, ak, am, fts3e, fts4lastrowid, fts4upfrom, fts4merge5 (4/5), fts4noti (80/82) vb. Kısmi: fts3aa 53/58 (8.x order=desc hâlâ yeniden denenmeli, 10.1 "not ported: module sql: Delete" = tetikleyicili modül SQL'i çekirdekte), fts3near 30/45, fts3misc 40/50, fts4langid 209/308.
Çalıştırılmayan (script-error): fts3.test, fts3auto, fts3c, fts3d, fts3corrupt4-8, fts3query, fts3rank, fts4check/docid/incr/merge*/min/onepass/opt/record/rename, fts3sort. Neden büyük ölçüde eksik Tcl komutları/kancalar (fts3_test.c: fts3_tokenizer, test_tokenizer, intarray vb.) ve eksik özellikler.
fts3rnd/fault/malloc/cov/corrupt2/snippet/defer koşulmadı.

## 3. Yarım iş / sonraki adım
Önce fts3-a-1 çıktılarından (`target/c-ref-runs/fts3-a-1/*.txt`) script-error nedenlerini oku; en çok dosyayı açan eksikleri kapat.

## 4. Kalan işler (öncelik)
1. Yardımcı fonksiyonlar: snippet/offsets/matchinfo/optimize (fts3_snippet.c); docsize/stat okuyan matchinfo. Ana kütüphanede FTS5'inki gibi çekirdek dağıtımı gerekir (`column()` işaretçi döndüremez; `column_ctx` nColumn kolonu şu an Null).
2. porter ve unicode61 belirteçleyicileri (fts4unicode, fts4umlaut; fts5_unicode.rs tabloları paylaşılabilir mi bak).
3. fts3ExprBalance; fts3_aux.c (fts4aux); fts3_tokenize_vtab.c; fts3_test.c Tcl kancaları; `fts3_tokenizer()` SQL işlevi.
4. Artımlı birleştirme (automerge/Incrmerge, `merge=`), rebuild, integrity-check özel komutları; sync'te autoincrmerge.
5. content= tablosu kolonları (`PRAGMA table_info` yolu denendi, doğrulanmadı), languageid ayrıntıları, hata/bellek enjeksiyonu.
6. Temizlik: tokenizer.rs sonunda kullanılmayan SimpleCursor, table.rs pending_list_append'te artık satırlar.

## Kullanıcı kararı gereken
- Yardımcı işlevler (snippet vb.) için çekirdekte FTS5 benzeri dağıtım eklemek (çekirdek dosyalarına dokunur).
- Tetikleyicili modül SQL'inin "not ported: module sql: Delete" hatası çekirdek işi (fts3aa-10.1); bu dalın kapsamı dışı.
