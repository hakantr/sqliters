# Devir notu: dal `modul-sql` (Y-52 / Y-53), worktree sqliters-wt

## 1. Yapılanlar
| Commit | İçerik |
|---|---|
| b6ce12c7 | Kapalı envanter: docs/tasarim/modul-golge-g-c.md (her yardımcı çağrı yeri -> C deyimi/blob çağrısı, C satırı) |
| 8b0c8227 | fts5 (+ fts3 ReadBlock) kısayolsuz: core `module_blob.rs` (vdbeblob.c:54-116, 154-336 programı: Init/Transaction/TableLock/OpenRead|Write/NotExists/Column/ResultRow/Halt; açılış 7 op, reopen pc 4'ten 3 op; geri alma imleci düşürür, reopen SQLITE_ABORT), `VTabHostContext::blob_open/reopen/bytes/read/write/close`; fts5 deyimleri C metniyle (tek tırnaklı `%Q`), idx_cache/wr_seek/observe_* kaldırıldı, sqlite3Fts5IndexCloseReader noktaları (fts5_main.c:873,2145,3812; fts5_index.c:7113,7125,7342,7790) |

## 2. Durum
- Derleniyor; fts5 (153 dosya), progress/interrupt/auth/trace/vtab/incrblob/blob/fts3/fts4/rtree/geopoly/bestindex/tkt (326 dosya) Tcl: taban ikiliyle aynı sonuç, kötüleşen dosya yok (yalnız rtree3 alt test sayısı rastgele 1364/1379). fts5interrupt 379 -> 395 (C 438), fts5fault6 289 -> 287, fts5fault9 57->59, fts5faultI 387->389, fts5securefault 267->275 (hepsi 0 başarısız). fts5aj 539 s (taban) / 579 s (yeni), 600 s zaman aşımının eşiğinde: tek başına koşulmalı (TIMEOUT=1500).
- `cargo test --workspace --lib c_align`: 282 geçti (rtree/geopoly/fts5 dosya baytı c_align_* dahil). DİKKAT: `-p sqliters-core` tek başına koşulunca "no such module: rtree" verir (eklenti kayıtlı değil); `--workspace` kullanın.
- Koşucu tuzağı: `tools/c-ref/run-one.sh rs` varsayılan olarak ANA ağacın `target/debug/tclsuite`'ini kullanır; worktree için `TCLSUITE=<yol>` verin.
- Tam `cargo test --workspace` ve geniş (>=500 dosya) Tcl listesi KOŞULMADI.

## 3. Yarım / kalan işler (öncelik sırası)
1. fts5interrupt eşitliği: tıklar hâlâ farklı (scratch harness: pc.test; INSERT#1 C 129 / Rust 74, integrity-check C 3385 / Rust 271, dış deyim INSERT#5 C 11 / Rust 6 tık, `PRAGMA data_version` C 13 / Rust 14, config SELECT C 19 / Rust 16). C sırası (gdb): config SELECT -> PRAGMA data_version -> content INSERT -> BLOB_OPEN(row 1) -> docsize REPLACE -> BLOB_CLOSE x2. Fark kaynakları: dış INSERT programının adımları (C `VUpdate` öncesi), integrity-check C taraması (fts5 xIntegrity -> verify: tüm index/docsize/content karşılaştırması deyim-deyim), Y-53.
2. rtree (rtree.c:3499-3600; pNodeBlob handle + reopen, pWriteNode/pWriteRowid/pWriteParent/pDelete*/pRead* deyimleri) ve geopoly (geopoly.rs ~1092, 1124): yardımcıları (`shadow_get_rowid, shadow_put_rowid, shadow_insert_row, shadow_replace_int/blob, shadow_delete_rowid/counted, shadow_rowid_blob_eq, shadow_max_rowid, shadow_int_read, shadow_wr_seek`, `observe_shadow_lookup`, `observe_shadow_write_scan`) hâlâ trait ve core'da duruyor; bunlar silinecek.
3. Y-53: sqlite3Fts5IndexSync bInSync koruması (fts5_index.c:369, 7110-7114) ve fts5SavepointMethod pzErrmsg erken dönüşü (fts5_main.c:3131).
4. fts3 `pSegments` tutamacı: şimdi her okuma kendi tutamacını açıp kapatır (C: p->pSegments yeniden kullanılır, sqlite3Fts3SegmentsClose noktaları yok) -> fts3 tık sayısı C'den farklı olabilir.
5. Blob çöp toplama: düşen ModuleBlob'un Vdbe'si `blob_garbage`'a girer, bir sonraki blob açılışında halt edilir; modül callback girişinde (CoreVTabHostContext::new) drain henüz yok.

## 4. Kapsam bulguları
- `idx_cache` (idx sorgusu önbelleği) C'de yok; kaldırıldı, sorgu her seferinde C deyimiyle çalışır.
- Kapatılmayan okuyucu zamanlaması: C okuyucuyu belirli noktalarda kapatır (yukarıdaki satırlar); port şimdi aynı noktalarda kapatıyor, ama fts5 integrity ve MultiIter Drop'ta kapanış C'nin fts5IterClose'una (7342) karşılık geliyor; tam eşlik tık karşılaştırmasıyla doğrulanmadı.
- Betik ölçüsü: `progress 1` başına P sayısı ve trace metni C ile karşılaştırılır; scratch dosyaları oturum scratchpad'indeydi (ref-m/), kalıcı değil.
