# Devir notu: btree-esit

Dal `btree-esit`, worktree `/home/hakan/github/sqliters-wt`, taban `5f7ce207` (`tek-c-yolu`). Yerel commit'ler, push yok.

## 1. Bulgu 1: başka bağlantı şemayı değiştirince eski şemayla çalışma (düzeldi)
- Belirti: `db` tabloları oluşturur, `db2` (aynı dosya) `CREATE TABLE t3`, sonra `db`: `PRAGMA integrity_check` → "Page N: never used" (C: ok). Aynı sorun fts3integrity-1.2.
- Neden: pragma'nın `sqlite3CodeVerifySchema`'sı, OP_Transaction'ın çerez karşılaştırması ve yeniden hazırlama halkaları çalışıyordu. Eksik olan, şema yeniden yüklenince C tarafı defterinin sıfırlanmasıydı: `DbSlot::c_tbl_hash` (C'nin `tblHash` sırasını yeniden oynatan geçmiş), `c_incremental`, istatistik defteri, `c_loaded` eski yüklemeden kalıyordu. `PRAGMA integrity_check` kök sayfa listesini bu hash sırasından kurar (`tbl_order`), yeni tabloyu görmüyordu.
- C: vdbe.c OP_Transaction `sqlite3ResetOneSchema(db, pOp->p1)` (çerez uyuşmazlığı) → sonraki `sqlite3Init` şemayı baştan okur.
- Düzeltme: `DbSlot::c_vtab_schema_clear` (`crates/sqliters-core/src/db_set.rs`) artık `note_c_schema_reset` yerine `c_clear_schema()` çağırıyor (db ve TEMP için; `reset_one_schema` makine yolu zaten böyle yapıyordu).
- Commit `4e05d00a`. Test: `tek_c_yolu_tests::schema_changed_by_another_connection_is_seen_by_table_hash_users` (düzeltmesiz düşer).
- Etkilenen diğer deyim türleri: `tbl_order`'ı kullananlar (integrity_check, ANALYZE analyze.rs:402, ddl.rs:1162, pragma table_list). Hepsi aynı hash'ten okuduğu için birlikte düzeldi. SELECT/DML iki bağlantı senaryosu zaten OP_Transaction + yeniden hazırlama ile çalışıyordu (schema*, shared*, tkt* dosyalarında değişiklik yok).

## 2. Bulgu 2: ~529 INSERT'ten sonra dosya baytları (FTS3 betiği): sahte bulgu
- `cmp.sh`/`drv.tcl` karşılaştırması hatalıydı: Rust `tclsuite`, `tester.tcl` satır 102'de `sqlite3_test_control_pending_byte 0x10000` ile açılıyor (1024 baytlık sayfada kilit sayfası = sayfa 65), C `testfixture` betiği ise varsayılan 0x40000000 ile. Sayfa 65 Rust'ta kilit sayfası sayılıp atlanıyordu; "63,65 / 63,66" ve "Page 8: never used" bundan. Pager/b-tree kararı farklı değil.
- Düzeltilmiş betik: scratchpad `btree/f2/cmp2.sh` (Rust sürücüsüne `sqlite3_test_control_pending_byte 0x40000000` ekler). `ins1.sql` 1241 satır: ham dosya bayt bayt AYNI. `b.sql` de aynı. merge1/opt1/m2..m5 farklı: FTS3 optimize/SAVEPOINT eksikleri ("SQL logic error"), b-tree ile ilgisi yok.

## 3. Bulgu 3 (yol üstünde bulundu): secure_delete'te rebuildPage boşluk sıfırlama (düzeldi)
- Rastgele fark testiyle (C ve Rust kabuğu, FTS3 gölge tablosu benzeri iş yükü) bulundu. Trunk 3.55.0 btree.c:7753 (rebuildPage): `if( btsFlags & BTS_FAST_SECURE ) memset(pCellptr, 0, pData - pCellptr)`. Rust `balance.rs` `rebuild_page` bunu yapmıyordu (referans 3.54.1'den 3.55.0'a geçişte eklenen davranış).
- İndirgenmiş repro: page_size=512, secure_delete=1, `seg(id INTEGER PRIMARY KEY, b BLOB)`; REPLACE 271(100),272(1100),273(100),274(12000),285(2500),294(1100) zeroblob; `DELETE FROM seg WHERE id BETWEEN 265 AND 280`. Sayfa 28 bayt 13: Rust 0xca, C 0.
- Commit `2daba0c0`. Testler: `tek_c_yolu_tests::secure_delete_zeroes_the_gap_of_a_rebuilt_page_as_c_does` (C kabuğunun yazdığı dosyanın FNV-1a özeti), sqliters-btree secure_delete birim testi güncellendi.

## 4. Fark testi aracı (yeniden kullanılabilir)
`/tmp/claude-1000/-home-hakan-github-sqliters/4a3a993e-c5d0-42cb-acb5-fe607eed28c6/scratchpad/btree/w/`: `gen.py`, `gen2.py` (rastgele SQL: sayfa boyutu 512–8192, auto_vacuum 0/1/2, secure_delete 0/1/2, journal modları, savepoint/rollback/incremental_vacuum/VACUUM/ANALYZE/REINDEX), `run.sh`/`run2.sh <başlangıç> <son>` (C `cbin/sqlite3` ile `target/debug/sqliters` çıktılarını ve dosyalarını karşılaştırır), `red.py` (satır indirgeyici). Düzeltmelerden sonra tohum 1–450 (gen/gen2) bayt bayt aynı.

## 5. Doğrulama
- Bulgu 1: 180 çok bağlantılı/şema/pragma Tcl dosyası (`btree-a-1`) taban ikiliyle (aynı commit, düzeltmesiz) aynı; fts3integrity 3/3 geçti (FTS3'lü ikili).
- Bulgu 3: 76 dosya (btree*, pager*, autovacuum*, incrvacuum*, vacuum*, bigrow*, corrupt*, trans*, savepoint*, delete*, insert*, secure_delete geçenler; `btree-a-2`) d21'e göre gerilemesiz (fark yalnız tabanda da olan dal farkları: pager1, pagerfault, recover, savepoint, vacuum3; insert2 29 -> 31 alt test). `cargo test -p sqliters-btree` 23/23. Rastgele fark testi: gen.py tohum 1–400, gen2.py tohum 1–450 bayt bayt aynı.
- `cargo test --workspace --no-fail-fast` (yalnız Bulgu 1 commit'iyle): 1631 geçti / 98 başarısız; d21 tabanında 67. Yeni görünenler başka dalların birleşimi: işlev/modül listesi sayıları, kapasite/manifest denetimleri, vtab2-5.3, c_align_h7b işlev listesi. phase4_trigger_gate ("database aux is locked") ve group51 tek başına geçiyor (paralelde dalgalı); test_bulgu_y1_failed_commit tabanda da düşüyor. Kesin karşılaştırma için d22 cargo sonuçlarına bakın.

## 6. Kalan / sonraki adımlar
- Bilinen kalan fark yok. Fark testini daha uzun/farklı üreteçlerle (ATTACH, temp tablolar, WAL + checkpoint sonrası dosya, çok bağlantılı) sürdürmek değerli.
- d22 çıktısı geldiğinde `cargo test --workspace` karşılaştırması: bu dalda 98 başarısız (taban d21: 67); yeni olanların çoğu birleştirilen dalların (işlev listesi, kapasite denetimleri, vtab2-5.3) etkisi; phase4_trigger_gate ve group51 tek başına geçiyor, test_bulgu_y1 tabanda da düşüyor.
