# Devir notu: btree-esit

Dal `btree-esit`, worktree `/home/hakan/github/sqliters-wt`, yerel commit'ler, push yok. 1. tur taban `5f7ce207`; 2. tur taban `9ab2214e` (`tek-c-yolu`); 3. tur taban `55b331d4` (`tek-c-yolu`).

# 14. tur (F6.1: crash VFS test6.c, crashsql)

Taban `c9059658`. Ayrıntı ve son sonuçlar "14. tur sonuç" altında.

## 14. tur yapılanlar

- **Crash VFS** `crates/sqliters-tcltest/src/crash.rs` (test6.c portu):
  - `writeListSync` test6.c:152-298 (pFinal seçimi 175-190, eAction kararları 205-245, çöp sektörler 267-286, `exit(-1)` 291), `writeListAppend` 305, `cfRead/cfWrite/cfTruncate/cfFileSize` 405-466, `cfSync` ad eşleme ve `*` son eki 487-520, SIZE_HINT 553-563, sektör boyutu / aygıt özellikleri küreseller 575-581, io_methods iVersion 2, shm ve kilitler gerçek dosyaya geçer.
  - Rastgelelik C ile aynı yoldan: `sqliters_types::prng::randomness` (= `sqlite3_randomness`): pFinal için 4 bayt, yazım başına 1 bayt, çöp sektör başına `sectorSize` bayt. Testler akışa değil dağılıma bağlıdır (çocuk süreç her koşuda OS entropisiyle tohumlanır, C ile aynı).
  - Süreç davranışı: simüle çökme `std::process::exit(-1)` (C `exit(-1)`), ebeveyn `exec` "child process exited abnormally" görür.
  - Komutlar: `sqlite3_crash_enable`, `sqlite3_crashparams`, `sqlite3_crash_now` (harness.rs `cmd_crash_enable/cmd_crashparams`, `process_devsym_args` paylaşılan ayrıştırıcı; `sqlite3_simulate_device` da onu kullanır).
  - Kilit geometrisi: `sqlite3_test_control_pending_byte` sonrası sarılan VFS yenilenir (`crash::rebase`): C'de bekleyen bayt küreseldir, burada VFS değeridir.
- **crashsql** tester.tcl:1752 aynen `TESTER_TCL_PRELUDE`'a eklendi; `crashtest` yeteneği açıldı (test_config.c:405); `btree_set_cache_size` (test3.c:578; çekirdekte `test_btree_set_cache_size`, tek küçük ekleme).
- **writecrash VFS** (test_devsym.c:365-376, 514-523) `crash.rs` altında; `sqlite3_crash_on_write`, `crash_on_write` (tester.tcl:1843), `unregister_devsim` onu da kaldırır. `exec` artık sinyalle ölen çocuğu Tcl gibi bildirir: "child killed: SIGABRT" (TclCleanupChildren; `tcl_signal_msg`).

## 14. tur sonuç (C ve Rust, alt test sayıları)

| Dosya | C | Rust önce | Rust sonra |
|---|---|---|---|
| crash | 869-914 (koşuya göre) | boş | 881 |
| crash2 | 83 | boş | 83 |
| crash3 | 991 | boş | 991 |
| crash4 | 1653 | boş | 1653 |
| crash6 | 140 | boş | 140 |
| crash7 | 293 | boş | 293 |
| crash8 | 45 | boş | 45 |
| crash9 | 2401 | betik hatası | 2401 |
| walcrash | 2970 | 792 | 2970 |
| walcrash2 | 1025 | 1025 | 1025 |
| walcrash3 | 20996 | 1001/1002 | 20996 |
| walcrash4 | 201 | 100 | 201 |
| writecrash | 994 | zaman aşımı | 994 |
| savepoint4 | 3402 | boş | 3566 (hepsi geçer; veri rastgele, sayı farkı aşağıda) |
| ioerr | 10884 | 10513 | 10777 |
| pagerfault | 31079 | 2721 | 2819 (faultsim kısmı ayrı iş) |
| crash5, crashM | boş (C'de de atlanır: memorymanage, 8_3_names) | boş | boş |

crashsql kullanan testlerin hepsi geçti: dayanıklılık (journal/WAL sıralaması) kusuru bulunmadı, düzeltilen yok. Çökme noktası sayımları C ile ölçüldü (aşağıdaki kapsam bulgusu hariç).

## Kapsam bulguları

1. **VACUUM sayfa boyutu küçülürken journal sync sayısı (backup.c:495-546, pgszSrc<pgszDest).** Çökme VFS'si ile ölçüm (`-file test.db-journal`, aynı veritabanı, `btree_set_cache_size 10`):
   - `PRAGMA page_size=512; VACUUM;` C 48, Rust 46 sync (journal).
   - `PRAGMA page_size=2048; VACUUM;` C 46, Rust 46; düz `VACUUM` 46/46; önbellek 5000 sayfa iken ikisi de 2.
   - Fark yalnız pgszSrc<pgszDest yolunda ve yalnız önbellek taşmasında: C'de `backupOnePage` hedef sayfaları tek tek `sqlite3PagerWrite` eder, taşma ile journal sync araya girer; Rust `backup_write_page` (sqliters-pager lib.rs ~5440-5800) tüm kaynak sayfaları bellekte birleştirip sonra sayfaları yazılabilir işaretler. Sonuç: bir taşma döngüsü (2 sync) eksik. Veri güvenli (crash testleri geçer) ama C karar eşliği yok. Düzeltme backup'ın satır satır portunu ister (Y-13 dışı, ayrı iş).
   - Ölçüm betikleri scratch'te: `sp4/st/{cc2.tcl,cr2.test}` (C ve Rust sürücüsü), taban `base.db` pending-byte 64K altında üretilmeli (tester.tcl kaynakla).
2. **savepoint4 sayı farkı (3402 C, 3566 Rust):** 1. döngü (savepoint4-1) iki tarafta aynı: toplam gecikme 1091 (C) / 1089 (Rust), yinelemelerin çoğu bire bir (`sv4/logc.txt`, `logr.txt`). Fark 2. döngüde (590 / 674 satır): tablo `DELETE ... random()%10` ile küçüldüğü için sync sayısı rastgele veriye bağlı. C'nin 4 koşuda hep 3402 vermesi C testfixture'ın `sqlite3_randomness` akışının sabit olduğunu düşündürür (kanıtlanmadı); Rust akışı koşuya göre değişir. Sabit veriyle sync sayıları eşit çıktı (savepoint, düz DELETE/UPDATE, WAL ve checkpoint, ATTACH çok-dosyalı commit: 42/28/34, 13/131 C=Rust). Bu yüzden kusur sayılmadı.
3. `sqlite3_simulate_device` C'de writecrash VFS'ini de kaydeder (test_devsym.c:490-492); Rust yalnız `devsym`i kaydediyor. `-vfs writecrash`i yalnız `sqlite3_crash_on_write` ile açan testler var, fark gözlenmedi.
4. cfSync `nWrite==0` ile `sqlite3_randomness(..) % nWrite` (test6.c:189): C'de sıfıra bölme (SIGFPE), Rust'ta panik; yalnız yazma listesi boşken SEQUENTIAL/SAFE_APPEND çökmesinde olur, testlerde yok.

# 10. tur (F2.12: 33 trunk commits, uzunluk sınırı envanterinin kapanışı, Y-38)

Taban `5414f6e0` (`tek-c-yolu`, referans b5cfd9aa).

## F2.12 karar tablosu (C commit -> karar, kanıt)

| C commit | Karar | Kanıt |
|---|---|---|
| 64c6b83 `x IS NULL` ilk VALUES satırı | port edildi | `sqlite3_expr_list_is_constant` bNoIs kalktı, hep eCode 6 (expr.c:2805-2812; insert.c:609-619, 701-706); values.test 22.x geçer |
| fd27955 XFER tüm indeks sütunları | port edildi | `xfer_compatible_index` döngüsü `n_column` (insert.c:3033); insert4.test 13.x geçer |
| 0d8421c preupdate_new varsayılan | port edildi | `PreUpdate::column_default` (vdbeapi.c:2333-2375, 2564-2570); hook.test 14.x geçer; hook-3.5/3.7/3.8/3.10/5.2.1 eski bilinen düşenler |
| f287777 Bloom süzgeci | port'ta var | modül zaten `u64` (`n*8`); yalnız 10MB assert'i eklendi (vdbe.c:9287, 9325); davranış değişmez |
| c81af0a CLI güvenli kip | port edildi | `-safe` ilk geçişte `b_safe_mode`/`persist` (shell.c.in:15372-15377); `.safe` döngüsü p.db'yi zaten kapsıyor (`disable_unsafe_features`); shell2.test 3.1-3.3 geçer; safemode/shell-parse/fpdigits/shell-prompt clitest 0 hata (C ile aynı) |
| 18fddd4 fts5_hash +1 bayt | geçerli değil | Rust `Fts5Hash` `HashMap`+`Vec` kullanır, `nAlloc` payı gözlenmez; `pnByte` yalnız `nData`'dan hesaplanır (fts5_hash.c:391) |
| 8f1b2bc FTS5 OOM/rank poslist | port edildi / var | REQUIRE_INST bayrağı yalnız başarıda temizlenir (fts5_main.c:2495-2499); snippet döngüsü `rc==OK` koşulu (fts5_aux.c:492); `poslist_blob()` hatayı `?` ile taşır (kısmi blob yok); fts5faultI 397/397 (14.x dahil) |
| 502f757 recover page_is_used | port edildi | bitmap yokken NULL (sqlite3recover.c:711-717); recover1.test 23.x geçer (recover1 139/141, eski 2 düşen aynı) |
| 4682786 expert vtab | özellik gelince | CLI `.expert` ve expert1.test yok (`unsupported`) |
| e48c8ca zipfile | özellik gelince | zipfile modülü yok (C CLI ile aynı "no such table: zipfile" yalnız güvenli kip/kurulumda; modül portu yok) |


## 10. tur: uzunluk sınırı envanterinin kapanışı

- Ayrıntı ve tablolar: `docs/tasarim/uzunluk-siniri.md` §8. Özet:
  - #26 (OP_RowData) ve #30 (base64/base85/readfile/FTS5 highlight-snippet-sütun): ölçüldü, fark 0 (576 + 120 durum).
  - #20: bağlantı hata iletisi > L saklanmaz (`c_errmsg`) kuralı `execute_batch/query/query_row` yollarına eklendi (lib.rs, 3 küçük yer); UNIQUE/rowid/NOT NULL iletisi ve OP_Halt `"%s"` için StrAccum'un D kısmı (yalnız ilk ek, zBase 70 / nAlloc 0) + printf.c:140 `sqlite3ErrorToParser(TOOBIG)` yazıldı (`printf::str_accum_first_append_too_big`, `build::sqlite3_error_to_parser_toobig`).
  - R18'in `nAlloc=szNew` modeli bu yerlerde varsayılan lookaside'ta C'den fazla reddettiği için kullanılmadı.
  - Kalan: `sqlite3NestedParse` D kısmı (parça dizisi API'si gerekir, 35 çağrı noktası), `select.c:2312/6735`, `auth.c:117` `%s.%s` iletileri ölçülmedi.
- **Y-38:** Tcl düzeneği `create_collation` reddini artık bağlantı hata durumuna yazıyor (`record_collation_failure`, harness.rs). Çekirdek API'nin kendisi hata durumu tutmuyor (durum düzenekte); Y-13 bölünmesinden sonra gerekirse çekirdeğe taşınır.
- **Doğrulama (10. tur):** Tcl (116 dosya: insert*/values/hook/notnull/conflict/check/e_*/sqllimits1/limit*/printf*/quote/misc*/fkey*/vtab*/capi3*...): koord-m8'e göre kötüleşen yok; hook 108/113 (14.x geçer, 5 eski düşen), insert4 104/104, values 138/138; vtab_err 147 (başlangıç commit ikilisinde de 147: bellek-sayi sapması, bu işten değil). FTS5/recover 39 dosya: fts5faultI 397/397, recover1 139/141 (eski 2 düşen), diğerleri eşit. CLI betikleri (run-sql): koord-m8 ile aynı. `cargo test --workspace`: d26-cargo-fails listesine göre yeni düşen yalnız `c_align_h7b_tests::fts5_auxiliary_functions_on_rowid_and_scan_cursors` idi: beklenen çıktı eski C'ye aitti (snippet() fraz yok imlecinde yeni C'de OOM verir, C ikilisiyle doğrulandı); test yeni C'ye göre yazıldı. Kalan liste = d26-cargo-fails.
- Not: commit `ad0a8d0c` bu işin ilk (derlenmemiş) taslağını da içeriyor; son hâl sonraki commit'tedir.

# 9. tur (Y-13 envanteri, uzunluk sınırı, adres bağımlı testler)

Bu bölümü koordinatör R18'in raporundan yazdı: ajanın yazma araçları sınıflandırıcı hatasıyla düştü.

- **Yapılanlar:**
  - `79e70a2a`: Y-13 kapalı envanteri. `docs/tasarim/y13-yeniden-giris.md` yeniden yazıldı; `docs/tasarim/y13-testler.tsv` eklendi.
    - 26 C geri çağrı ailesi; C ve Rust testfixture'la 192 durumluk matris (128'inde fark var); 53 test satırı.
    - Kancalar kapsam içi. İş parçacığı girişi C gibi bekler.
    - Tanımsız durumlar U1-U3.
    - Adım planı S1-S6.
  - `f40a68ba`: printf/format StrAccum modeli (`%0Nd`, `%N.1f`, `%0Nx`; printf.c:171, 508-514, 659-669) ve `quote(blob)` kuralı (func.c:1174).
  - `1f2787b8`: `json_group_*` için `jsonStringGrow` sınırı ve `}`/`]` iki bayt eklemesi (json.c:586-604, 5144-5145, 5278-5286). Ayrıca `docs/tasarim/uzunluk-siniri.md`: 32 karar noktası, D/D+A/A sınıfları, bant tanımı.
  - Adres envanteri: `docs/tasarim/adres-bagimli-testler.md`.
- **Doğrulama:**
  - C CLI taramaları: 168 durum ve 59 işlev ailesi, L ∈ {100…3000}, lookaside açık ve `0 0`.
  - Tcl, koord-m7 ile aynı: printf*, quote, func*, sqllimits1, limit, json*, jsonb01, window*, e_expr, e_select, misc1.
  - `cargo test -p sqliters-vdbe --lib` 15/15. Tam `cargo test --workspace`'i koordinatör koşuyor.
- **Kalan:**
  - Uzunluk sınırı:
    - nested-parse'ın D kısmı (parçalı biçimleme gerekir);
    - `sqlite3UniqueConstraint` iletisi (build.c:5636);
    - vdbe.c:6347 ve uzantılar ölçülmedi.
  - `add_alignment_test_collations` hata durumu (adres dışı fark).
  - Y-13 uygulaması: S1 iş parçacığı girişi, S2 bağlam bölünmesi, S3 VDBE kancaları, S4 VFS, S5 modül `xSavepoint`, S6 session.
- **Notlar:** Rust Tcl'de `apply` yok. Deney betikleri scratch'te: `ref-r/` (`bat1.tcl`, `bat2.tcl`, `limgen.py`, `limrun.py`, `limscan.py`, `thr/t.c`).

# 8. tur: group65 gerilemesi, had_pages sezgisinin silinmesi, schemareset, `.testctrl extra_schema_checks`

Taban `48c7929d` (7. tur) = `tek-c-yolu` 170f6bf1 + 7. tur.

## Gerileme: 6 group65 testi (UTF-16 DB'de blob girdili date/strftime)
- Neden: `7da0ce92` (f25-kabuk birleşimi, "OP_Transaction begins the read transaction itself") okuma deyimlerini `MachineHost`ta koşturur. `with_exec_ctx`in `runtime.text_encoding = effective_encoding()` atamasını atlıyordu; date.c `isDate`/`strftimeFunc` blob argümanı `sqlite3_value_text` ile veritabanı kodlamasında okur (port: `date.rs value_text(v, ctx.rt.text_encoding)`), kodlama UTF-8 kaldığından UTF-16 blob NUL'da kesiliyordu. date.rs'e (R3 cd8fdd9/00f330b) ya da fp_digits'e bağlı değildi.
- Düzeltme: `vdbe_host.rs step()` (C'nin `sqlite3VdbeExec`inin giriş noktası) deyim zamanı atamasının yanında `inner.runtime.text_encoding = inner.effective_encoding()`. C CLI ile karşılaştırıldı (`PRAGMA encoding='UTF-16le'; strftime(CAST('öl %l/%U/%W' AS BLOB), ...)` = `öl  1/05/05`); tests/phase2_ast_runtime_subtype.rs group65_* 251/251 (PATH'e C cbin eklenmeli, yoksa 20 test "sqlite3 on PATH" ile düşer).

## `DBFLAG_SchemaChange` / tazelik sezgisi (`had_pages`) silindi
- C'de "dosyada sayfa var mı" karşılaştırması yoktur: karar `mDbFlags & DBFLAG_SchemaChange` (main.c:1534 `sqlite3RollbackAll`; build.c:687 RESET siler) ve OP_Transaction çerez karşılaştırmasıdır (vdbe.c). Portun bayrağı `ConnectionInner.schema_changed_in_tx` zaten DBFLAG_SchemaChange karşılığıdır (vdbe_host.rs OP_ParseSchema / SetCookie / DDL, txn.rs rollback/commit temizler).
- `Schema.had_pages` alanı, `ensure_fresh_in_tx*` ve `lib.rs` tazelik/`compiled_slot_cookies` karşılaştırmaları (üçlü -> ikili `(SchemaInstanceId, cookie)`), ve 7. turda eklenen `txn.rs` yaması silindi; çerez karşılaştırması kaldı. `rollback_all_databases` yalnız `schema_changed_in_tx || late_drop` ise şemayı sıfırlar (main.c:1534).
- Doğrulama: bkz. aşağıdaki Tcl/cargo sonuçları.

## schemareset.test (F2.2 bPendingSchemaReset)
- 19/29: kalan 10 alt test (1.1, 1.2, 1.4.2, 1.4.3, 1.5.2, 1.5.3, 1.6.2, 1.6.3, 1.7.2, 1.7.4) hepsi `tryeval()` ile bir UPDATE (yazma deyimi) İÇİNDE iç içe DDL/SELECT çalıştırır. Rust: yazma deyimi `WriteHost`ta, `NestedScopedSql` (vtab_sql.rs) yalnız `execute_one` ile SELECT çalıştırır; `run_statement`/`run_one` (tryeval'in kullandığı) yok -> "no SQL access here" (misuse), tryeval NULL döner, `b+1` yolu. Ayrıca iç içe DDL için deyim günlüğü gerekir (Y-13). C: aynı UPDATE'te `tryeval('FAIL','SELECT sum(a) FROM t1')` 3 döner; `DROP INDEX` bir kez dışarıdan açıkken "database table is locked".
- bPendingSchemaReset düzeneğinin parçaları: `DB_ResetWanted` (build.c:640-663), `nSchemaLock`, `sqlite3VdbeSchemaInUse`, `sqlite3ExpireStmtsUsingSchema`, vdbeaux.c:3586 (`sqlite3VdbeHalt` sonunda `nVdbeActive==0` ise `sqlite3ResetOneSchema(db,-1,0)`). Bunlar için iç içe deyim koşturulabilmesi (NestedScopedSql::run_statement + yazma) gerekir; bu olmadan sınanamaz, bu yüzden kodlanmadı. 2.x alt testleri (EXPLAIN, ikinci bağlantı) zaten geçiyor.

## `.testctrl extra_schema_checks`
- C: shell.c.in:13365 tabloda var ama `switch`te case'i yok (13811 `isOk==0 && iCtrl>=0`): her çağrı (BOOLEAN verilse de, "on"/"off"/"0"/"1"/boş) `Usage: .testctrl extra_schema_checks BOOLEAN` basar, rc=1. Rust CLI da aynısını yapar (dotcmd.rs). Bayrağı gerçekten kuran tek yol testfixture `sqlite3_test_control` (tclsuite'te var).

## Doğrulama (8. tur)
- Tcl `ref-l-1` (314 dosya, 7. turun `ref-j-1` listesi; index5, incrblob_err, vacuummem hariç): `ref-j-1` ile durum ve alt test sayıları dosya dosya AYNI (hiçbir dosya iyileşmedi/kötüleşmedi; had_pages silinmesi davranışı değiştirmedi). Bitmeyen/kalan tabloda: corruptC, corruptH 6/9, schemareset 19/29, misc7/misc8, uri, tkt*.
- `cargo test --workspace --no-fail-fast` (PATH: ana ağaç cbin): 64 benzersiz başarısız ad. 6 group65 testi düzeldi. d25-cargo-fails ile karşılaştırma: yeni yalnız `c_align_5h_tests::b_functions` (özelliksiz tek başına derleme, 7. turdan beri bilinen); d25'te düşen 11 test geçiyor. `koord-m6-cargo-test.log` yarım kalmış (33 sonuç satırı) olduğundan onunla tam karşılaştırma yapılamadı.

## Kalan (8. tur sonrası)
1. schemareset 1.x: önce `NestedScopedSql::run_statement` (yazma deyimi içinde tryeval SELECT/DDL, Y-13: iç içe deyim günlüğü), sonra `bPendingSchemaReset` düzeneği (build.c:640-663, vdbeaux.c:3586).
2. UTF-16 dışındaki 7. tur kalanları: printf/JSON sınırı kararı, fpdecode/parseuri/oom debug işlevleri, spellfix iç içe ROLLBACK.

# 7. tur: corruptN-4.2/7.x, corruptL-14.2, corruptI-3.2, incrblob3-7.2 (kapandı), printf/JSON sınırı çözümlemesi

Taban `170f6bf1` (`tek-c-yolu`). Commit'ler (en eskiden yeniye): c08d78d5 (corruptN-4.2), 3d581ee5 (corruptN-7.x), bebe752c (corruptL-14.2), a675982d (corruptI-3.2), 65ae431e (incrblob3-7.2), ardından devir notu.

## Karar tabloları ve düzeltmeler
| Açık | C kararı (koşul -> sonuç) | Rust düzeltmesi |
|---|---|---|
| corruptN-4.2 | btree.c:9569-9573 `sqlite3BtreeDelete`: `eState>=CURSOR_REQUIRESEEK` ise `btreeRestoreCursorPosition`; `rc \|\| eState!=CURSOR_VALID` -> `return rc` (OK, silmez). İki indeks aynı kök sayfayı paylaşınca ilk `IdxDelete` öbür imleci kaydeder, yeniden konumlama (btree.c:~1030 `skipNext`) imleci SKIPNEXT bırakır. OP_Delete (vdbe.c) `pC->cacheStatus=CACHE_STALE; seekResult=0` ve nChange/hook yine işler | `vdbe.rs` OP_Delete: restore sonrası `e_state!=VALID` ise `bc_delete` çağrılmaz (Ok). Çıktı `3|3|4 4|5|6 5|2|3` = C |
| corruptN-7.1..3 | main.c:1534 `schemaChange=(mDbFlags&DBFLAG_SchemaChange)!=0`; yalnız o zaman `sqlite3ResetAllSchemasOfConnection`. build.c:687 RESET bayrağı siler; RESET sonrası yüklenen şema (p1 dahil) ROLLBACK'te korunur | `txn.rs rollback_all_databases_trip`: şema sıfırlanmayan dalda `schema.had_pages` dosyanın şimdiki durumuna eşitlenir (port'un tazelik sınaması "sayfa var mı"yı da karşılaştırıyordu; boş dosyaya dönen şemayı yeniden yüklüyordu). C ile aynı: `table_info(p1)` dolu, `SELECT` malformed, `integrity_check` malformed |
| corruptL-14.2 | (a) btree.c:1945 `freeSpace`: `x=get2byte(hdr+5)` ham (0, 65536 sayılmaz); `iStart<x` yalnız `iStart<=x` dalında bozuk; (b) `pPage->nFree` dropCell/insertCell boyunca korunur, bayt'lardan yeniden hesaplanmaz; (c) prepare.c:104/328/337 InitOne kodlama denetimi, `DBFLAG_EncodingFixed` callback'ten; OP_ParseSchema P4==0 -> `sqlite3InitOne`; (d) prepare.c:147,194 `bExtraSchemaChecks`; build.c:1131 `sqlite3CheckObjectName` | `page.rs raw_page_free_space` C'nin sırası; `insert.rs replace_cell` önceden `compute_free_space`, `drop_cell`le güncellenen `n_free` -> `page_insert_cell(.., known_free)`; `build_tab.rs` küresel `set_extra_schema_checks` (çekirdeğin ayarı iletir) ve üç denetimde koşul; `vdbe_host.rs parse_schema_reload` kodlama denetimi + `c_set_encoding_fixed`; `lib.rs ensure_schemas_loaded_for_prepare` Open-olmayan dalına aynı denetim (`c_init_one_encoding_mismatch`). Kök neden: ALTER'in UPDATE'i `freeSpace`te erken reddediliyordu; C'de başarılı olup `renameReloadSchema`nın InitOne'ında kodlama hatası veriyor |
| corruptI-3.2 | btree.c `btreeInitPage` MX_CELL denetimi yalnız `isInit==0` sayfada; yazma `nCell`i 85 yapar, C yeniden bakmaz, önbellekteki MemPage `isInit=1` kalır (3.3'te kapanıp açılınca bozuk) | `btree/lib.rs init_pages` (+`init_epoch=pager.pcache_epoch`): `bc_get_and_init_page` MX_CELL'i atlar, `bc_page_meta` (yazma sonrası) denetlemez; rollback ve alt-kayıt noktası geri almada küme boşalır (`pageReinit`) |
| incrblob3-7.2 | vdbeblob.c:177-363 döngü `SQLITE_MAX_SCHEMA_RETRY`(50) kez; her denemede OP_Transaction çerezi karşılaştırır; sonunda "database schema has changed". Test VFS her xAccess'te çerez artırır: C testfixture 200 xAccess çağrısı | `blob.rs Blob::open` 50 denemeli döngü, çerez denetimi her denemede; Tcl koşucusu `db incrblob`'u `enter_interp_scope` içine aldı (aksi halde VFS betiği hiç çağrılmıyordu). Rust da 200 çağrı |

## printf/JSON `SQLITE_LIMIT_LENGTH` (Y-29) çözümlemesi: bilinçli sapma önerisi
- C kuralı (printf.c:1221 `sqlite3StrAccumEnlarge`): `szNew=nChar+N+1` (+`nChar` ikiye katlama, `szNew+nChar<=mxAlloc` ise); `szNew>mxAlloc` -> TOOBIG. Yeniden ayırmadan sonra `nAlloc=sqlite3DbMallocSize(db,zNew)` (printf.c:1256). Enlarge yalnız `nChar+N>=nAlloc` iken çağrılır.
- `sqlite3DbMallocSize` (malloc.c:359): lookaside yuvasında `szTrue` (varsayılan 1200) ya da `LOOKASIDE_SMALL` (128), aksi halde sistem ayırıcının `xSize`'ı (glibc `malloc_usable_size`: 501 bayt istenince 504). Yani sınıra yakın sonuç uzunluğunda karar, (1) lookaside yapılandırması ve o an boş yuva olup olmadığına, (2) sistem ayırıcının boyut sınıfına bağlıdır. Örnekler (C CLI/testfixture ile doğrulandı): `.limit length 1000` iken tek 1000 baytlık ekleme TOOBIG (N+1>mxAlloc, kesin), 500+500 lookaside açıkken geçer (nAlloc=1200), lookaside kapalıyken (`sqlite3_db_config_lookaside db 0 0 0`) 504 -> ikinci ekleme Enlarge -> szNew=1001>1000 TOOBIG.
- Port'ta ne var: `printf.rs MX_ALLOC` sabit 1e9, sınır sonradan genel denetimle; ne lookaside ne ayırıcı boyutu var. Kuralın değişmez kısmı (tek ekleme `N+1>mxAlloc`) taklit edilebilir ama geri kalanı için lookaside yuvası ve `malloc_usable_size` durumu uydurmak gerekir: AGENTS.md "hayalet bayt yasak". Kodlanmadı.
- Öneri (kullanıcı kararı gerekir, yeni sapma türü): `limit-uzunluk-ayirici`: yalnız sonuç uzunluğu tam `SQLITE_LIMIT_LENGTH` ± ayırıcı payı bandında (printf/json/concat birleşimleri) C ile fark; izin verilen fark: C geçer/Rust "string or blob too big" ya da tersi, yalnız bu bantta; her iki tarafta başka hata/çıktı farkı olmayacak. Tanım dışı fark kodlama hatasıdır.

## Kalan (7. tur sonrası, öncelik)
1. UTF-16 DB'de blob girdili strftime/date NUL testleri (6 group65 testi, tabanda da düşüyor): date.c blob girdisinin kodlama dönüşümü.
2. printf/JSON sınırı: kullanıcı kararı (yukarıdaki sapma önerisi); Rust sonuç tam sınırda iken C'den sıkı ("string or blob too big", C 500+500=1000'i lookaside açıkken geçirir).
3. F2.2 artığı: bPendingSchemaReset/schemareset (19/29), fpdecode/parseuri/oom debug işlevleri, spellfix iç içe ROLLBACK.
4. `.testctrl extra_schema_checks` Rust CLI'de yok ("not supported"); C CLI'nin kendisi de BOOLEAN'ı kabul etmiyor gibi görünüyor, yalnız tclsuite'te var.

## Doğrulama (7. tur)
- Tcl `ref-j-1` (316 dosya: corrupt*, btree*, incrblob*, schema*, pragma*, rollback*, savepoint*, rowid*, insert*, alter*, trans*, attach*, fkey*, index*, tkt*, misc* ...): d25'e göre hiçbir dosya kötüleşmedi. İyileşen: corruptN 34->38/38, corruptL 62->63/63, corruptI 22->23/23, incrblob3 72->73/73, incrblob4 22->25/25, altertab2 -> 49/49 (önceki turdan), schemareset script-error -> 19/29. Kalan (tabanda da): corruptC, corruptH 6/9, schemareset 19/29 (F2.2 bPendingSchemaReset), misc7/misc8, uri (script-error), tkt* boş/hata. incrblob_err ve index5 yük altında çok yavaş ama bitti.
- Tam `cargo test --workspace --no-fail-fast -j 4` (PATH: ana ağaç cbin) koşuldu: 70 benzersiz başarısız ad. d25-cargo-fails (75) ve koord-m5 (63) ile farkı: yalnız 7 ad "yeni": `group65_date_*`/`group65_strftime_*` (6, `tests/phase2_ast_runtime_subtype.rs`; UTF-16 DB'de blob girdili strftime) ve `c_align_5h_tests::b_functions` ("no such function: ln": özelliksiz tek-başına derleme). Altı group65 testi 170f6bf1 (başlangıç) çalışma ağacında da AYNI düşüyor (`git checkout 170f6bf1 -- crates` ile denendi): bu turun kaydı değil, `tek-c-yolu` birleşimlerinden gelen önceden var olan açık; koord-m6 listesiyle karşılaştırılmalı. Yeni test dosyası `tests/btree_esit_r7.rs` (2 test) geçiyor; `-p sqliters-btree` 23/23.

# 6. tur: C-46 (nFpDigit), Y-29 kalemleri, F2.2 artığı (kısmi)

Taban `d9091937` (`tek-c-yolu`). Commit'ler: b3532349, 051597c3, abc481fb, 93a7b01f.

## Yapılanlar
- **C-46 kapandı** (b3532349): `db->nFpDigit` (main.c:3480/4905, vdbemem.c:131, printf.c:641). Port'ta `Mem`te db yok: bağlantı `enter()`'da `fp::set_fp_digits` ile kurar (metin kodlaması/uzunluk sınırı gibi), `fp::write_real_text` okur (üstel biçim eşiği `exp>digits-1`). `Connection::test_control_fp_digits`, tclsuite `sqlite3_test_control SQLITE_TESTCTRL_FP_DIGITS`, CLI `.testctrl fp_digits`. misc001.sql 110/120 geçti (misc001 3 hata -> 1: kalan testcase 420, "- incomplete input" eki, ayrı iş). fpconv1: 6 -> 6 çünkü 4.1-4.4 `ifcapable debug` + SQL işlevi `fpdecode()` (func.c:3348, SQLITE_DEBUG) ister; portta debug işlevleri (fpdecode, parseuri, oom) yok: sıradaki iş.
- **tabfunc01-600** (051597c3): `Expr::InTable` `args` taşıyor (parse.y:1563); C CLI ile aynı (view, trigger, RENAME dahil). tabfunc01.test `remember` eklentisi (uzanti dalı) yüzünden burada koşmaz.
- **btree ikili arama** (abc481fb): `page::c_table_probe` (idx=upr>>(1-biasRight), sonra (lwr+upr)>>1); insert.rs table_leaf_search ve find_table_interior_child_append_hint buna bağlandı (biasRight yalnız APPEND/preformat yolunda). Index tarafındaki okuma yolları (lib.rs 4199.., cursor.rs 2903/2956 lower-bound) dokunulmadı (ikinci yol, Faz 1'de silinecek). `btcursor::varint32/64` sayfa sonunu aşan baytları 0 okur (btreeParseCellPtr'de bitiş denetimi yok): pcacheleak-2.0 geçti.
- **sqlite3_stmt_explain** (93a7b01f): `Statement::c_stmt_explain` + tclsuite komutu; C testfixture çıktısıyla aynı.
- Tam `cargo test --workspace` BU TURDA KOŞULMADI (başlatıldı, yük altında bitmedi, durduruldu); koordinatör koşmalı. `-p sqliters-btree` 23/23 geçti; sqliters-core --lib yalnız ext özelliksiz derlemede fts5/rtree testleri düşüyor (tek başına anlamsız).
- Doğrulama: `ref-g-2` (262 dosya: corrupt*, btree*, rowid*, insert*, incrblob*, fts5corrupt*, rtree*) d25'e göre hiçbir dosya kötüleşmedi; bitmeyenler (yük altında yavaş, kendim durdurdum): index5, tkt2686, vacuum3-6, vacuummem, fts5corrupt3 (tekrar koşulmalı).

## Denendi, kapanmadı
- corruptN-7.1..7.3: `PRAGMA writable_schema=RESET` yeni yüklemeden sonra ROLLBACK şemayı sıfırlamamalı (DBFLAG_SchemaChange RESET'te silinir, build.c:687). `schema_changed_in_tx=false` eklendi ama 7.x hâlâ düşüyor ("no such table: p1"): RESET'in sıfırladığı şema ROLLBACK'ten sonra yeniden yüklenmeli ama tx içi yükleme DDL'siz kopyayı tutmuyor; `txn.rs rollback_before_autocommit`/`c_note_explicit_ddl_rollback` yolunu izle.
- corruptL-14.2: `ensure_schemas_loaded_for_prepare` düzeltmesi (EncodingFixed, kodlama denetimi satırlardan önce) yetmedi; `PRAGMA integrity_check`in şema yüklemesi başka yolda (ikinci dal, tx_state!=Open) olabilir; orada kodlama denetimi yok.
- corruptN-4.2: iki indeks aynı kök sayfayı paylaşınca `REPLACE`: Rust `OP_Delete` (cursor 2, pc 39) `bc_delete` içinde CORRUPT veriyor; C IdxDelete sonrası öbür imleç kaydedilir (saveAllCursors), BtreeDelete CURSOR_SKIPNEXT/geri yükleme sonrası VALID değilse OK döner. Çoğaltma: scratch `n42.sql` (`.dbconfig defensive off`). C çıktısı 3|3|4 4|5|6 5|2|3.
- corruptI-3.2 (bozuk yaprak nCell=84, INSERT): probe sırası değişikliği yetmedi.
- incrblob3-7.2: tvfs xAccess her çağrıda şema çerezini artırır; C blob_open SQLITE_SCHEMA'yı yeniden dener ve sonunda "database schema has changed" verir; port blob açışı xAccess'e ve çerez denetimine gitmiyor.
- spellfix-7.4.2.3.3/7.5.2.3.3: spellfix `uzanti` dalında; burada çoğaltılamadı. Çözüm yeri: `vdbe_host::run_module_program` hata dönüşünde `conflict_effect==Rollback` ise C'nin `sqlite3VdbeHalt` (RollbackAll + autoCommit=1) yapılmalı; `vtab.rs execute_sync_write` `sync_error` ile dış deyime taşıyor, sınanmadı.
- JSON/printf LIMIT_LENGTH: kural bulundu. `sqlite3StrAccumEnlarge` (printf.c:1221): szNew=nChar+N+1 (+nChar ise ikiye katlanır), `>mxAlloc` ise TOOBIG; nAlloc = `sqlite3DbMallocSize` = lookaside yuvası (varsayılan 1200 bayt) olduğundan `.limit length 1000` iken 500+500 geçer, tek 1000 geçmez. Portta `printf.rs` MX_ALLOC sabit 1e9 ve sınır sonradan genel denetimle; C'yi taklit etmek için db sınırı + lookaside boyutu modellenmeli (lookaside sayacı gerekir). Düşük öncelik.
- F2.2 kümesi (bPendingSchemaReset, aa20b91.. , 01c844d): yapılmadı; port şemaları SchemaInstanceId ile sayıyor, `sqlite3ResetOneSchema` ertelemesi (vdbeaux.c:3586, build.c:640) için "etkin deyim şemayı kullanıyor" bilgisi gerekiyor; schemareset.test ayrıca tryeval (Y-13) ister. `ensure_stmt_vtabs_connected` alanı f25-kabuk ile çakışır.
- tabfunc01-1370, misc8 dbconfig_maindbname_icecube, decimal 8400: bakılmadı.

## Kalan (öncelik)
1. corruptN-4.2/7.x, corruptL-14.2, corruptI-3.2, incrblob3-7.2 (yukarıdaki ipuçları).
2. `fpdecode()`/parseuri/oom debug işlevleri (fpconv1-4.x).
3. spellfix nested ROLLBACK (uzanti birleşince), printf/json sınırı, F2.2 şema sıfırlama kümesi.

# 5. tur: F2.11 (referans 9118365b -> bb144c77), F2.10 kalanı, fts5corrupt3

Taban `9ad1d320` (`tek-c-yolu`). Yöntem aynı: her C değişikliği için C CLI/testfixture ile Rust karşılaştırıldı (C ikilisi bb144c77: `target/sqlite-ref/cbin/sqlite3`, `testfixture`). Test koşusu için scratchpad `ft/rr.sh c|rs <dosya>` (geçici dizinde, `--verbose`).

## F2.11 tablosu (6 C commit'i)
| C commit | Başlık | Durum |
|---|---|---|
| cd8fdd9 | date.c "end of month" basitleştirme (D=daysOfMonth, nFloor=0) | port edildi: `date.rs` parse_modifier (date.c:823) |
| 00f330b | date.c uç durumlar: aralık dışı tarihte localtime yok; utc döngüsünde `new.isError`; isDate'de `isError` | port edildi: `to_localtime`, utc döngüsü, `is_date` (date.c:650, 930, 1237). 15 group65 testi eski referansı kodluyordu; C CLI çıktısına çevrildi (Rust CLI C ile aynı) |
| bb144c7 | selectExpander FROM alt sorgusu `nNestSel` sayar | port edildi: `select.rs` (select.c:6431); test `view_chain_with_from_subqueries_hits_the_nesting_depth_limit` (düzeltmesiz düşer); C: v900 çalışır, v950 "nested too deep", Rust aynı |
| 1a9b057 | json.c SQLITE_LIMIT_LENGTH: sonlandırıcı payı, "too big" | geçerli değil / kısmen: portta `JsonString` yok; sonuç uzunluğu genel sınır denetiminden geçer. Sınırda 1000+ sorgu C ile karşılaştırıldı; fark yalnız (a) `printf` sonucu tam sınırda (C `sqlite3StrAccumEnlarge` malloc boyut sınıfına bağlı: 500+500 geçer, tek 1000 geçmez; Rust `printf.rs` sınırı 1e9 sabit, sonra genel denetim `> limit` yerine `>=`?), (b) `json_group_object` sonucu sınırda: C NULL (eski bağlam yazılıyor), Rust "too big". Düşük öncelik; bkz. Kalan |
| 258e9f7 | CLI heredoc `shell_fgets` taşması | geçerli değil: Rust `.read <<EOF` betiği dizge olarak işliyor, tampon parçalama yok; 90..5000 baytlık satırlar C ile aynı çıktı |
| 033e67e | kvvfs | `uzanti` dalı |

## F2.10 kalanı
- misc003-1990, misc004-211: `tryeval()` yazma deyimi içinden aynı bağlantıda yürütür: Y-13 (yeniden giriş), karar bekliyor. misc004-2100: rtree paylaşımlı önbellek (uzantı). misc8-1.x: `load_static_extension db eval` = SQL işlevinden `db eval` (Y-13).
- altertab2-9.0/9.1: kapandı. Neden: `sqliters-syntax` ayrıştırıcısı (`parse_values_rows`) "all VALUES must have the same number of terms" hatasını her uyuşmazlıkta ayrıştırma sırasında veriyordu. C yalnız `sqlite3MultiValues` (insert.c:697) ortak yordam yolunu seçtiğinde (sabit satırlar) ayrıştırmada, aksi hâlde UNION ALL'a düşüp çözümlemede (resolve.c:2204) verir. Eager denetim kaldırıldı; 24 deyim C CLI ile aynı.
- decimal.test: C 599, Rust 85: fark `do_faultsim_test 8400` (316 OOM alt testi): decimal uzantısında bütçeli ayırma noktası yok (bellek-sayi, kapsam eksik; uzantı `uzanti` alanı).
- shellB-fpdigits: `.testctrl fp_digits` için `db->nFpDigit` (main.c:4905, vdbemem.c:131 `%!.*g` basamak) bağlantı durumu ve `Mem::stringify`'a taşınmalı; `Mem` db işaretçisi taşımıyor (stringify/format_sqlite_real 32 çağrı yeri). Yapılmadı. misc001-110/120 ve fpconv1 (C 10, Rust 6) buna bağlı.
- crash.test: boş; incelenmedi.

## fts5corrupt3-32.1 / 83.1 (btree)
- Kök neden 1 (C karar eşliği): `page.rs` ikili aramaları orta noktayı `lo+(hi-lo)/2` (hi dışlayan) alıyordu; C `idx=(lwr+upr)>>1` (upr=hi-1, btree.c:5846 `sqlite3BtreeTableMoveto`, `upr>>1` ilk). Sıralı sayfada sonuç aynı, bozuk (sıralanmamış) sayfada farklı hücreler yoklanır. 9 yer `(lo+hi-1)/2` yapıldı.
- Kök neden 2: `with_table_row_payload` (FTS5/rtree gölge tablo okuması, `shadow_blob.rs`) C'nin imleç yolunu izlemiyordu: hücre ofsetini `off<ptr_end||off>=usable` ile doğruluyor, C ise `findCellPastPtr` ile `maskPage` uyguluyor ve yalnız anahtarı okuyor. Şimdi `bc_cursor` + `bc_table_moveto` + `bc_payload_fetch`/`bc_payload` (C'nin blobSeekToRow/accessPayload yolu); `emu_seek_rowid_pos` bu yoldan çıktı.
- Doğrulama: yeni c32/c83 betikleri (scratchpad `ft/`) C ile aynı iletiler. fts5corrupt3 2020/2021 (kalan: 44.3, sıralama; uzantı alanı). Aile koşusu `ref-c-v4` (82 dosya: fts5corrupt*, fts5aa-ad, rtree*, incrblob*, corrupt*, btree*, rowid*, e_delete/insert/update) koord-m5/d24 Rust tabanına göre hiçbir dosya kötüleşmedi: fts5corrupt3 2009->2020, fts5corruptC 26->31, rtree1 352->378 (geçer), rtreeA 54->57, rowid 247->248; fts5ac tabanda da timeout (kendim durdurdum).

## Son doğrulama (5. tur)
- Tam `cargo test --workspace --no-fail-fast -j 4` (PATH: ana ağaç cbin): 1661 geçti / 63 başarısız; başarısız küme `koord-m5-cargo-fails.txt` (63) ile birebir aynı, yeni düşen yok. Önceden düşen 10 date testi (group65_*) artık geçiyor.
- Tcl: `ref-c-v1` (47 dosya select/insert/trigger/with/misc/values): altertab2 49/49, diğerleri koord-m5 ile aynı (e_select 630/631, misc7, misc8 değişmedi); `ref-c-v4` (82 dosya) yukarıda.

## Kalan (öncelik sırasıyla)
1. Y-13 (aynı bağlantıda yeniden giriş) kararı: misc003-1990, misc004-211, misc8-1.x, bestindexH, schemareset.
2. `.testctrl fp_digits` / `db->nFpDigit` (Mem stringify bağlantı basamağı): shellB-fpdigits, misc001-110/120, fpconv1 (C 10 / Rust 6).
3. JSON sınır köşeleri: `json_group_object` sonucu tam sınırda C NULL döner (eski bağlama yazılan "too big", jsonObjectCompute `jsonAppendRawNZ` önce `pCtx` atanmadan); `printf` sonucu tam `SQLITE_LIMIT_LENGTH` uzunluğunda C geçer (malloc boyut sınıfı), Rust "too big". Bu iki fark yalnız `.limit length` küçükken görülür.
4. fts5corrupt3-44.3 (sıralama), rtree4/rtreedoc3 çok uzun (800-1400 sn), decimal 8400 OOM alt testleri (uzantı).
5. F2.2 artığı (YOL_HARITASI F2.2): şema sıfırlama kümesi, `bPendingSchemaReset`, `sqlite3_stmt_explain`, corruptI-3.2 (bc_page_meta isInit), pcacheleak-2.0, corruptN/L, incrblob3-7.2 (bu tur başlanmadı). Not: `ref-c-v4` koşusunda corruptH 6/9, corruptI 22/23, corruptL 62/63, corruptN 34/38, incrblob3 72/73, incrblob4 22/25 tabanla aynı (yeni gerileme yok).
6. Not: `page.rs` dışındaki ikili aramalarda (lib.rs 4196.., cursor.rs 2903/2956: yazma/silme hızlı yolları) hâlâ `lo+(hi-lo)/2` var; bozuk sayfada yazma yolunda farklı hücre yoklayabilir. C'nin yazma yolu da `sqlite3BtreeTableMoveto`/`IndexMoveto`; ikinci yol olarak kaldırılması Faz 1 işi.

# 4. tur: Y-28 ve F2.10 (çekirdek yarısı), referans 5af112c -> 9118365b

Taban `ada76719` (`tek-c-yolu`, yeni referans). Yöntem: `git -C sqlite log --no-merges 5af112c..9118365b -- src tool` (39) ve yalnız `test/` değiştirenler (11). Her C değişikliği için C CLI/testfixture ve Rust karşılaştırıldı; değişen test dosyaları (misc003/004/005.sql, modeA.sql, date, intreal, join, mjournal, vacuum2, alterdropcol, backup5 ...) yeni C sonucuyla karşılaştırıldı. CLI betik koşucusu: scratchpad `ref-a/sqlrun.sh c|rs <ad>...` (sqlite/test/<ad>.sql). Durum: `var`, `port edildi`, `özellik gelince`, `geçerli değil`, `kaldı`.

## Y-28 (ilk iş)
- `blob_expiry_on_row_mutation_reopen_and_schema_invalidation`: gerileme değil, test C'den farklıydı. C testfixture: yazılabilir incrblob açıkken `ALTER TABLE ADD COLUMN` "database table is locked" (b0d4fd0), salt okunur tutamakla geçer. Port zaten aynı; test yazılabilir `blob_20`yi ALTER'dan önce kapatmıyordu. Test C davranışına çevrildi.
- `group65_stock_*minmax*` (3 test): iki neden. (a) `sqlite3_clear_bindings` V1 (SAVESQL'siz) deyimde expmask/smimask 0 olmalı (vdbeaux.c:73-75); port smimask'ı V1'de sıfırlamıyordu, bu "database schema has changed" doğuruyordu (düzeltildi). (b) testler ikinci `clear_bindings`ın yeniden hazırlama saymasını bekliyordu; C 9118365b'de saymıyor (C programıyla doğrulandı: 4 -> 4); beklenti 4'e çekildi.
- `plan_tests::recursive_cte_listing`: C CLI'de 9. adım `Stale`; beklenti güncellendi. (Not: `cargo test -p sqliters-codegen` tek başına `explain_tests::explain_equals_c` "no such function: sqrt" ile düşer; çalışma alanı testinde geçer, özellik birleşimi farkı.)

## Tablo (39 + 11)
| C commit | Başlık | Durum |
|---|---|---|
| 107cbc8 | FULL JOIN USING sütunu TEXT ama sayı olabilir (push-down) | port edildi: `sqlite3ExprTextMayBeNumeric`, COLFLAG_NOTTEXT (misc005 3400-3450) |
| 34975cd | LIKE iyileştirmesi UTF-16BE, DEL ile biten önek | port edildi (misc003 171-176) |
| 082dea3 | zaman kaydırma değiştiricisinden sonra boşluk | port edildi (date.test 24.13-20 C CLI ile) |
| 49ddb71 | ALTER sonrası şema denetiminde DQS kapalı kalır | port edildi (alterdropcol 108/108) |
| e1c5821, f44e342 | TEMP veritabanı journal'ına super-journal adı yazılmaz | port edildi (mjournal 98/98) |
| efc2ea3 | OP_TypeCheck VIRTUAL sütunda gerçek REAL | port edildi (intreal 68/68) |
| b73de4d | IN listesindeki GROUP BY terimi ilgisiz (push-down) | port edildi (misc005 3300/3310) |
| b003241, 8951c5b | vektör alt sorgu sütununun harmanlaması yok | port edildi: `sqlite3_vector_field_coll_expr`, exprVectorRegister (misc005 1900/1910) |
| b2762e6, 2b2b496 | takma ad EP_SubtArg, toplama aynılığı | port edildi + 37a6d8d eksikleri (analyzeAggregate'in indeks-ifadesi dalı: walkerDepth, bMaybeNullRow, EP_SubtArg) (misc005 1800-1850) |
| 4f052ec | üretilmiş sütun iç içeliği EXPR_DEPTH ile sınırlı | port edildi (misc005 3000-3040) |
| 5fcc3da | RIGHT JOIN sınırı | port edildi (join 199/199) |
| 7379e92 | VACUUM yalnız SELECT satırlarını çalıştırır | port edildi (vacuum2 37/37) |
| 821617a | büyük TEXT/BLOB önbelleği: iType, HandleMovedCursor | port edildi; ayrıca çalışan deyimin imleçleri kullanıcı işlevi çağrısı sırasında "park" ediliyor (C'de hepsi BtShared.pCursor'da) (misc005 1500-1520) |
| a6a782d | UPSERT hedefi > 64 terim | port edildi (misc005 2000/2010) |
| c7db54d | VACUUM temp INTO | port edildi (misc005 2300-2330) |
| 4a3d077 | tetikleyici adımı SELECT DISTINCT ... LIMIT | port edildi (misc005 2500-2530) |
| 11f44a0 | dbstat/dbpage schema=? yalnız BINARY/NOCASE | port edildi (misc005 2600-2630) |
| 2cb96ee | tryeval() derinliği 10 | port edildi (CLI) (misc005 2700-2720; yığın taşması bitti) |
| feab0b7 | QRF CSV: BLOB tırnaklanır | port edildi (modeA 139/139) |
| c490851 | gizli sütunlar IPK'dan önce | port edildi (HIDDEN_COLUMNS özelliği yok; davranışsız ama C'nin koşulu) |
| fd07996 | renameColumnJoinCheck nCol>0 | port edildi |
| 6d1d312 | backup: genişletilmiş BUSY/LOCKED yeniden denenebilir | var (`error.code` birincil kod); backup5-4.x paylaşımlı önbellek ister (portta shared-cache testi 19/23) |
| d95803c | concat/JSON uzunluk sınırı | var (C CLI ile 11 probe aynı) |
| 09d7113 | sqlite3Reprepare OOM ApiExit | geçerli değil (OOM yolu, bütçe modeli) |
| 1322a54 | ATTACH / paylaşımlı önbellek yarışı | geçerli değil (kilit sırası; Rust'ta sahiplik) |
| 07c55dd | SORTER_REFERENCES seçenekleri | özellik gelince: `sorter-references` (sorterref.test C 8 alt test; portta özellik yok) |
| 0835c54, a68922f, 5cd2f20, 6f2a869, fb6eb13, 6e28cec, 5264ae4, 04f07f0, 0efadf7, 08755a8, 16030c6, 43891bc, aa8ecca, d0c118d, d60b630, eca6b00, 985af5e, 915a0db, 54728c3, 2f4e072 | ext/misc, fts3/fts5, rtree: uzantı yarısı | `uzanti` dalı (sqliters-ext). misc005 2400-2440 (generate_series), 2800 (sha1_query), regexp2 9.x bu kümede |
| 694d904, ebf9188 | bytecode()/tables_used() vtab | özellik gelince: `bytecode-vtab` |
| a87eb97, 97e9560 | sandbox(N1,E,N2) deneysel işlev | özellik gelince: `SQLITE_ENABLE_SANDBOX_FUNCTION` (sandbox1.sql C varsayılan derlemede abort) |
| e44b26c, 691c35d, 18213f9, 4656dbc, cddd666, 1e3f584, fd07996 (uyarı), d53b48a, f9c94ba, 821bed3, 8f22cb5, 07ea4cd, ea893ee, bba0334, 1739514, 68b8d1b | uyarı/belge/yalnız test uyarlaması | geçerli değil (test dosyaları yeni C sonucuyla koşuldu; mjournal, misc004 ve shellB C ile aynı sınıf, aşağı bkz.) |

## Kalan (bu turun açıkları)
- misc003.sql testcase 1990: `tryeval('CREATE INDEX ...')` çalışan bir yazma deyimi (CREATE TABLE AS) içinden; `NestedScopedSql` yazma deyimlerini çalıştırmıyor ("no SQL access here"). Aynı küme: misc004 211/2100, misc8-1.x, bestindexH (01c844d). Çözüm: çalışan yazma deyimi içinden iç içe yürütme (core, A10).
- shellB-fpdigits: `.testctrl fp_digits` kabukta yok (57cf19c, önceki referans).
- crash.test (empty), altertab2-9.0/9.1 ("all VALUES must have the same number of terms"), misc004 percentile/rtree: önceden var.
- shared-cache (backup5-4.x) ve SORTER_REFERENCES, bytecode, sandbox: özellikler.

# 3. tur: F2.2 vdbe*.c commit denetimi (3.54.1 -> trunk, 60 commit) ve Y-26 btree kısmı

Aralık `5752022..5af112c`, dosyalar `vdbe.c vdbeaux.c vdbemem.c vdbeblob.c vdbesort.c vdbeapi.c vdbevtab.c vdbeInt.h`, birleştirme dışı 60 commit. Yöntem: C farkı okunur; portta karşılığı aranır; davranış C CLI (`sqlite/bld/sqlite3`), C `testfixture` ve Rust CLI/`tclsuite` ile sınanır. Durum: `var` = portta zaten var, `port edildi` = bu turdaki commit, `özellik gelince` = C derleme seçeneği portta yok, `geçerli değil` = gerekçe, `kaldı` = neden.

| C commit | Başlık | Durum |
|---|---|---|
| 617b873 | bytecode()/tables_used() kötüye kullanıma karşı sertleştirme | özellik gelince: `bytecode-vtab` (OZELLIKLER, F4.3); Rust CLI'de `bytecode`/`tables_used` yok |
| 01c844d | Hazırlama sürerken DDL yok (`abort_due_to_schema_busy`, `db->pParse`) | kaldı: xBestIndex içinden iç içe `db eval` portta "reentrant call into active Connection" veriyor (bestindexH 17 alt test); önce iç içe yürütme (core, A10 alanı) gerek |
| 91390e6 | `sqlite3VdbeSorterClose` veri yarışı | geçerli değil (Rust'ta paylaşımlı değişken yok, sahiplik) |
| a950340 | EXPLAIN `OP_VCheck` P4_TABLEREF | var: `explain pragma integrity_check` VCheck satırı C ile aynı |
| 2821eab | RETURNING'li UPDATE'lerde deyim işlemi sırası | var: returning1 98/98 |
| 0345404 | TOOBIG yalnız deyim günlüğü yoksa tüm işlemi geri alır | var: core lib.rs "special errors" (`ErrorCode::TooBig`), table.test 96/96 |
| ad110ce | `SQLITE_OmitStmtJrnl` testctrl biti | var: codegen consts.rs, vdbeaux.rs |
| 52acf77 | STRICT satır hatasında deyimi geri al (`sqlite3MayAbort`) | var: codegen insert.rs |
| a0fc633 | TOOBIG özel hata | var: 0345404 ile aynı yerde |
| 84a04f9 | BUSY'de açık kalan deyim işlemi | var: busy.test 21/21 |
| 581417a | OP_Affinity P5, IntReal | var: vdbe.rs; intreal.test 62/62 |
| 795e28a | reprepare sonrası expmask/smimask | var: reprepare.test 42/42 (port programı bütünüyle değiştiriyor) |
| 26419bd | yorum, VDBE coverage | geçerli değil |
| 9b61dde | `vdbeProgramOpensWriter` koşul sırası | var (davranışsız); codegen ddl.rs OP_NoWriter |
| b0d4fd0 | OP_NoWriter, `sqlite3VdbeOtherWriter` | port edildi (blob kısmı): `ad38c5c1`. OP_NoWriter/codegen vardı; açık incrblob yazma tutamağı "çalışan deyim" sayılmıyordu (incrblob3-10.x) |
| 812ef7c | transient binding sonlandırma taşması | geçerli değil (C int taşması) |
| 9e7e99e | OP_MakeRecord `serial_type` u64 | geçerli değil (varsayılan MAX_LENGTH 1e9: u32 taşmaz) |
| 5f5624c | `Vdbe.expired` bit alanı -> u8 | geçerli değil |
| 689ad79 | affinity'de "Inf" kabul edilmez | var: value.rs; probe C ile aynı |
| 7c7c4ef | -0.0 REAL sütunda +0.0 olmaz | var: negzero.sql, nan.test 47/47 |
| a837fbd | incrblob yazma: kısmi indeks WHERE sütunu | port edildi: `ad38c5c1` (blob.rs; incrblob3-9.x) |
| ee31b82 | ON CONFLICT çok satırlı INSERT bozulması | var: vdbe.rs; misc003.sql |
| 83a2765 | özyinelemeli tetikleyici/FK için deyim günlüğü | var: codegen trigger.rs, window.rs |
| cb6a35b | ROLLBACK sonrası incrblob iletisi | var: 2. tur `0d3d1da6` |
| b4b5ba2 | incrblob ROLLBACK sonrası kurtarma | var: 2. tur `0d3d1da6` |
| 00658c7 | DEFAULT CAST önce `type`, sonra sütun affinity | var: build_tab.rs; misc002.sql |
| e0b8a4a | aggregate/window/vtab için may-abort | var: codegen window.rs, wherecode.rs |
| 695a96e | CAST(.. AS NUMERIC) ön ek | var: fp.rs; cast.test 136/136 |
| bf331a4 | çift gösterimli değer (MEM_Int+MEM_Str) | var: misc001.sql 200.x geçer |
| b1f0aa4 | OP_SeekRowid çift gösterimli değer | var: misc001.sql geçer |
| b739568 | OP_IfNullRow `p3>0` | port edildi: `abb65e00` |
| 578f753 | DROP COLUMN, başka okuyucu varken SQLITE_LOCKED | var: codegen alter.rs; alterdropcol3 12/12 |
| 1e51465 | DISPOSAL_NOTIFIER'dan sqlite3_context | özellik gelince: `SQLITE_DISPOSAL_NOTIFIER` (wasm bağları için; OZELLIKLER'de yok) |
| 3044c8b | tables_used(): DROP/truncate | özellik gelince: `bytecode-vtab` |
| 9e2a308 | DISPOSAL_NOTIFIER sqlite3_context | özellik gelince (1e51465 ile aynı) |
| 98ddcd3 | DISPOSAL_NOTIFIER kanıt-kavram | özellik gelince (aynı) |
| 802f993 | RCE'de kendine başvuru tablosu dış birleşimin boş tarafında: OP_Stale, OP_NullRow sahte imleç | port edildi: `abb65e00` |
| fdae0f5 | salt okunur veritabanında tetikleyici ayrıştırılmaz | port edildi: `406f680a` |
| aa20b91 | şema temizlenince onu kullanan her deyimi sona erdir | kaldı: port şemaları `SchemaInstanceId` ile sayıyor, C'nin `bPendingSchemaReset`/`sqlite3ExpireStmtsUsingSchema` düzeneği yok; schemareset.test `tryeval` ister (iç içe yazma yok) |
| 51dcf20 | etkin deyimlerde şema sıfırlama | kaldı (aa20b91 ile aynı küme) |
| 06e89d6 | çerez uyuşmazlığında izin verici sıfırlama | kaldı (aynı küme) |
| 37623e8 | sıfırlamayı denetleme | kaldı (aynı küme) |
| 9b3f957 | kök sayfayı çerezden önce sil | kaldı (aynı küme; build.c tarafı F2.1) |
| f7564c5 | bekleyen sıfırlamada reprepare sınırı | kaldı (aynı küme; `sqlite3_step` içi `bPendingSchemaReset` portta yok) |
| 4303eaf | OP_MakeRecord int taşması | geçerli değil |
| ac308db | `tSerial` geri alındı | geçerli değil |
| 2692a56 | Insert `loc=0` (btree) + vdbeapi `bPendingSchemaReset` | btree parçası 2. tur `d92d2c4f`; vdbeapi parçası kaldı (aa20b91 kümesi) |
| 005a586 | bekleyen şema sıfırlaması (`nVdbeActive==0`) | kaldı (aynı küme) |
| 42c9401 | `tSerial` | geçerli değil |
| 5285494 | `sqlite3_bind_value` BOM'u silmez | var: UTF-16 BOM probları C ile aynı (metin bayt+kodlama; ENC_KEEPBOM karşılığı gereksiz); API'de `bind_value` yok |
| 0bb1247 | zeroblob UTF-16 metne çevrilince | var: zeroblob-14.2..14.12; 14.13/15.13 `sqlite3_bind_zeroblob64` Tcl komutu eksik (test düzeneği) |
| de805a8 | preupdate_old güvenlik payı | geçerli değil (sınır denetimli okuma, taşma yok); preupdate dalı `session` |
| 7f91834 | `sqlite3VdbeMemFromBtree` 8 bayt payı | var: sınır dışı okuma 0 döner |
| ac429ff | indeks aramada -9223372036854775808.0 | var: tkt3922 8/8; probe C ile aynı |
| 23b355f | `sqlite3_stmt_explain` reprepare hatası | kaldı: `sqlite3_stmt_explain` API'si portta yok |
| 12b80e7 | TEXT sütuna REAL varsayılan | var: alter4-12.x geçer (alter4 63/63) |
| 78793be | `sqlite3_clear_bindings` gereksiz reprepare yapmaz | port edildi: `33e0d6ec` (core lib.rs `clear_bindings_expires`) |
| 7fd436e | UTF-16 BOM sütun önbelleği | var: probe C ile aynı |
| ef3e33c | DEFAULT BLOB veritabanı kodlaması | var: enc-15.0 geçer |
| 349d143 | ağaç izleyici (tree-tracker) optimizasyonu | var: codegen where_.rs, wherecode.rs |

**Sayım (60):** var 30 · port edildi 6 (b0d4fd0 ve a837fbd `ad38c5c1`; 802f993 ve b739568 `abb65e00`; 78793be `33e0d6ec`; fdae0f5 `406f680a`) · özellik gelince 5 (617b873, 3044c8b bytecode-vtab; 1e51465, 9e2a308, 98ddcd3 DISPOSAL_NOTIFIER) · geçerli değil 9 · kaldı 10 (01c844d; şema sıfırlama kümesi aa20b91 51dcf20 06e89d6 37623e8 9b3f957 f7564c5 005a586; 2692a56 vdbeapi yarısı, btree yarısı 2. turda yapıldı; 23b355f). Tabloda 2692a56 tek satır; sayımda "kaldı" altında.

Y-26 btree kısmı: `e2b1a3e8` (sqlite3BtreeInsert nFree + karşılaştırma kuyruğu; fts5corrupt3-77.1/82.2/82.3 C ile eşit). Test düzeneği: `eda2b03c` (`sqlite3_bind_zeroblob64`, `test_zeroblob`).

**Doğrulama:** `btree-c-f22c` (146 dosya: corrupt*, btree*, insert*, index*, rowid*, without*, upsert*, delete*, update*, vacuum*, incrvacuum*, autovacuum*, e_*, fts5corrupt*, rtree) d23 ile karşılaştırıldı: hiçbir dosya kötüleşmedi; fts5corrupt5/7/9/B/C iyileşti. fts5corrupt3'te 35.1, 59.1, 70.x, 74.1, 75.1 d23'te geçiyordu ama bugünkü `tek-c-yolu` ikilisinde de düşüyor (bu işin değişikliği değil; d23'ten sonra gelen kayma, koordinatör bakmalı). Geniş aile koşusu `btree-c-f22d` (select/where/with/cte/trigger/bind/capi/schema/alter/misc/tkt/expr/func, 406 dosya) not yazılırken sürüyordu; sonuç `target/c-ref-runs/btree-c-f22d.tsv`, d23'e karşı bakılır.

**Kalan (öncelik sırasıyla):**
1. İç içe yürütme (xBestIndex/işlev içinden DDL ve yazma) + `bPendingSchemaReset`: 01c844d ve şema sıfırlama kümesi (bestindexH, schemareset, misc003/004 tryeval). Core (A10) alanı.
2. corruptI-3.2: C, sayfa başlığı bozuk (`isInit`) tabloya INSERT'i kabul ediyor; Rust `bc_page_meta` (btcursor.rs) `corrupt()` veriyor. Sonra pcacheleak-2.0, corruptN-4.2/7.x, corruptL-14.2.
3. incrblob3-7.2: blob açma yolunda xAccess (sıcak günlük) yoklaması yok; `Blob::open` C'deki gibi 50 kez değil 1 kez yeniden deniyor (core şema yükleme).
4. `sqlite3_stmt_explain` API'si; `bytecode`/`tables_used` (F4.3).
5. misc004 1211/1221: var olmayan super-journal'ı anan sıcak günlük PERSIST/TRUNCATE kipinde kesilmiyor (pager; incelenmedi). misc001-420: Rust " - incomplete input" ekliyor (prepare.c, F2.1/core). `.testctrl fp_digits` (shell). zeroblob.test: `sqlite3_max_blobsize` değişkeni. enc-11.2: Tcl geçersiz UTF-8 çözümü (düzenek).
6. F2.1 (codegen trunk farkları) başlanmadı.

Birleştirme notu: `33e0d6ec` core `lib.rs`'e (A10 dosyası) küçük bir parça ekler (`clear_bindings_expires`); `406f680a` `schema.rs` `load_inner`'a. `session` dalı OP_Insert/OP_Delete'a dokunur; bu turdaki vdbe.rs değişikliği yalnız OP_NullRow/OP_IfNullRow'da, çakışmaz.




---

# 2. tur: F2.3 depolama commit denetimi (3.54.1 -> trunk, 44 commit)

Aralık `5752022..5af112c`, dosyalar `btree.c btreeInt.h wal.c wal.h pager.c pager.h pcache.c pcache1.c memdb.c os_unix.c backup.c btmutex.c vacuum.c`, birleştirme dışı 44 commit. Durum: `var` = portta zaten var (yer belirtilir), `port edildi` = bu turdaki commit, `geçerli değil` = gerekçe, `kaldı` = neden.

| C commit | Başlık | Durum |
|---|---|---|
| b712057 | WAL'a yazarken önce sayfa verisi, sonra çerçeve başlığı | port edildi: `83475b9d` (wal.rs `wal_write_one_frame`; test `tests/tcl/walorder.test`, C testfixture ile aynı yazma sırası) |
| e485cae | `sqlite3_snapshot_cmp` salt bayt sarılması | geçerli değil: SNAPSHOT özelliği portta yok (`docs/OZELLIKLER.md` "doğrulanacak"), snapshot2.test iki tarafta boş. Özellik gelince bu fark alınacak (wal.c:4679 işaretli fark) |
| 8d36587 | btreeOverwriteCell iki bozulma denetimi | var: insert.rs `overwrite_cell` (`pay + n_local + 4 > d.len()`, `ovfl_pgno > page_count`); corruptN-8.x geçer |
| f282fbf | süper-günlük sağlama toplamı işaretli/işaretsiz | var: super_journal.rs:166 |
| fbb1eee | `get2byteNotZero` | var: `96482b9e` |
| bbe31d3 | secure_delete veri sızıntıları | var: lib.rs `allocate_btree_page` (sıfırlama) ve balance.rs `edit_page` (`nCell -= nShift` sonra memmove); securedel2.test 23/23 |
| 63f025a | `PRAGMA mmap_size=0` kullanımdayken | var: `beb4fc6f` |
| 4460306 | pcache1 `MEMORY_MANAGEMENT` koşulu | geçerli değil: `memory-management` özelliği yok (OZELLIKLER) |
| 949d63c | VACUUM `reserve=` taşması | var: vdbe_host/vacuum.rs:294 (`i64` ayrıştırma, 0..=255 aralığı) |
| cb31e9d | salt okunur WAL: çerçeve sağlama zinciri başlığın sağlamasından başlar | var: wal.rs `scan_wal_file_for_recovery` (`running_cksum`/`last_commit_cksum = file_hdr.cksum`) |
| 117c6e5 | rebuildPage secure_delete boşluk | var: 1. tur `779c4132` |
| d8ab154 | kayıp süper-günlükte günlüğü kes/sıfırla | var: pager lib.rs:7951; mjournal.test 94/94 |
| 19093c0 | integrity_check'te OOM bozulma sayılmasın (checkList) | port edildi: integrity.rs `check_oom` (aşağıda commit) |
| fe0b2bc | FCNTL_NULL_IO sonrası fd çift kapama | geçerli değil: NULL_IO dosya kontrolü portta yok; fd'ler Rust `File` ile bir kez kapanır |
| 476e16e | vxworks yazım hatası | geçerli değil (OS_VXWORKS) |
| ef1ce9f | deserialize `API_ARMOR` MISUSE | geçerli değil: `api-armor` özelliği yok |
| ac7a959 | backup: `BtShared.nPage` yenileme | geçerli değil: portta `BtShared.nPage` yok (btree sayfa sayısını pager'dan okur); backupnpage.test 4/4 |
| a3d05a5 | `modeof=` URI parametresi | port edildi: `8d8e8acc` (portta `modeof` hiç yoktu; test `tests/tcl/modeof.test`) |
| 1855865 | unixShmPurge munmap boyutu | geçerli değil (Rust shm eşlemeleri Drop ile bırakılır) |
| 3d0c703 | integrity_check aşırı köşe OOM (`checkOom(pCheck, rc)`) | port edildi: 19093c0 ile aynı commit |
| b4b5ba2 | incrblob ROLLBACK sonrası kurtarma (`SQLITE_MOVED`) | port edildi: `0d3d1da6` (incrblob.test 114/114) |
| 3d26d25 | incrblob satır boyutu değişimi | port edildi: `0d3d1da6` |
| 1a4affa | batch-atomic-write geri düşüşte günlüğü eşzamanla | geçerli değil: `batch-atomic-write` yok (OZELLIKLER) |
| 936f407 | geçici dosya DB: sıfır sayfalık commit | var: pager lib.rs:6153 (`!cache_modified` iken kirli sayfalar kalır); tempdb.test 19/19 |
| 2692a56 | Insert: REQUIRESEEK sonrası `loc = 0` (+ vdbeapi `bPendingSchemaReset`) | port edildi (btree kısmı): btcursor.rs `bc_insert_inner`. kaldı: `vdbeapi.c` `sqlite3_step` içindeki `db->bPendingSchemaReset && cnt>2` sınırı (portta `bPendingSchemaReset` yok; F2.2/F2.4) |
| 3ba6a65 | vxworks | geçerli değil |
| 5a7949b | vxworks | geçerli değil |
| e5672e2 | clearCellOverflow `u64` taşma | var: `div_ceil` taşmaz (lib.rs `free_overflow_chain_n` çağrıları); corruptI-6.1 geçer |
| 834c87f | `unixShmNode.nRegion` 32 bit | geçerli değil (Rust `usize`) |
| 9626d89 | unixSleep saniye taşması | geçerli değil (sleep `std`) |
| 0a4a0aa | cell_size_check başarısız sayfa `isInit=0` | var, farklı mekanizmayla: pager `page_ref_btree` başarısız sayfayı önbellekten atar (`cache_drop`); corruptL-20.x geçer |
| 30be364 | O_TMPFILE `*pOutFlags` | var: tempdb2.test 3.* (`vfs_open_tempfile`) iki tarafta geçer |
| 9410bfb | unixSleep 64 bit | geçerli değil |
| 98fced6 | PgHdr1 alan sırası | geçerli değil (Rust'ta PgHdr1 yok); ama pcacheleak-2.0 düşüyor, bkz. "Kalan" |
| 31b1a10 | PgHdr1 alan sırası (ikinci) | geçerli değil, aynı |
| 9a9446f | salt okunur -shm: yazıcıyla yarış, `READONLY_RECOVERY` | port edildi: aşağıdaki commit (`ReadonlyHeaderProbe::HeaderNowValid`); Tcl testi walroshm.test için test düzeneği eksik, bkz. "Kalan" |
| 196f6a9 | salt okunur -shm: `READONLY_CANTINIT` yarışı | port edildi: aynı commit (wal.rs `mx_i == 0` dalı); aynı test eksiği |
| ac1dd97 | -shm'e kopyalanan içerik sıfırlanır | geçerli değil (Rust tamponları sıfırlanarak ayrılır) |
| 02225da | aynı | geçerli değil |
| 3e97799 | `sqlite3_serialize` okuma hatasında NULL | port edildi: `d548ea2b` (test `tests/tcl/serializeio.test`) |
| 5a1da0a | Delete: `info.nSize = 0` | var: btcursor.rs `bc_delete` (tüm dallarda `cur.info.n_size = 0`); delete4.test 40/40 |
| 739ac50 | uzunluk 0 memmove | geçerli değil (saf güvenlik, davranış yok) |
| aa39569 | THREADSAFE=0 noSharedCache hızlı yolu | geçerli değil |
| 77e097e | balance_nonroot hücre işaretçisi derlemesi | geçerli değil (davranışsız performans düzenlemesi) |

Sayım (44): var 15, port edildi 11 satır (6 commit: b712057, 3e97799, a3d05a5, b4b5ba2+3d26d25, 19093c0+3d0c703, 2692a56, 9a9446f+196f6a9 toplam 10 C commit), geçerli değil 19, kaldı 0 (iki kısmi: 2692a56 vdbeapi parçası ve walroshm test düzeneği).

## Bu turun commit'leri
- `83475b9d` WAL: sayfa verisi başlıktan önce (b712057)
- `d548ea2b` serialize: okuma hatasında NULL (3e97799)
- `8d8e8acc` `modeof=` (a3d05a5)
- `0d3d1da6` incrblob ROLLBACK/`SQLITE_MOVED` yeniden deneme (b4b5ba2, 3d26d25, cb6a35b iletisi): ayrıca tclsuite incrblob kanalı 4096'lık tampon okuması (tclsqlite.c `incrblobInput`)
- `cb626861` pager crash-atomic testleri yeni yazma sırasına uyduruldu (b712057 sonrası)
- `d92d2c4f` Insert `loc = 0` (2692a56)
- `429189ed` integrity_check OOM (19093c0, 3d0c703)
- `62f6d8bf` salt okunur -shm yarışları (9a9446f, 196f6a9)

Doğrulama: 349 depolama dosyası Rust koşusu (`btree-b-3`) d22 ile karşılaştırıldı: yalnız backup_ioerr (d22'de timeout, şimdi fail; C ile aynı sınıf) ve vacuum3 (alt test sayısı 2962->3002) değişti, gerileme yok. `cargo test -p sqliters-btree -p sqliters-pager -p sqliters-vfs` geçer. `cargo test --workspace` koşulmadı.

Yeni test düzeneği: `crates/sqliters-tcltest/tests/f23_storage.rs` + `tests/tcl/*.test`. Betikler hem C testfixture'da (`SQLITE_TESTDIR=sqlite/test`) hem tclsuite'te çalışır; beklenen değerler C'den alındı.

## Rastgele bayt farkı testi (3. madde)
Betikler scratchpad `btree/w/`: `gen3.py` + `run3.sh <ilk> <son>` (ATTACH, TEMP tablo+indeks, WAL, `wal_checkpoint` PASSIVE/FULL/RESTART/TRUNCATE, `journal_size_limit`, `mmap_size`, `auto_vacuum`, `secure_delete`, VACUUM/VACUUM aux, `incremental_vacuum`); `drive2.py <tohum>` (iki ayrı kabuk süreci, aynı dosya, `.timeout 0`, sıralı sorgular; çıktı ve `t.db`/`t.db-wal` bayt bayt). Sonuçlar: gen3 tohum 1–300 bayt bayt AYNI (db, aux.db, wal, çıktı). drive2 tohum 1–260: ilk koşuda 4 tohumda fark göründü (8, 15, 68, 116), hepsi test düzeneğinin yarışıydı (iki kabuk aynı anda açılırken `database is locked`); her kabuğun açılışını eşitleyince (`SELECT 1` + `.print @@READY@@`) fark kalmadı. Rust ile C arasında gerçek bir sapma bulunmadı.

## Kalan
1. walroshm.test (4 alt test, 1.x ve 2.x): test düzeneğinde `testvfs` `xShmMap` betiğinin `SQLITE_READONLY` dönmesi `WAL_SHM_RDONLY` kurmuyor (harness.rs `observe_wal_index` yalnız izliyor), `xFileControl(LOCK_TIMEOUT)` çağrıları yok (testvfs filter + say). Bunlar yapılınca 9a9446f/196f6a9 mantığı Tcl'le sınanır. Mantık commit'te.
2. pcacheleak-2.0, corruptI-3.2, corruptN-4.2/7.x, corruptL-14.2: C-12/C-13 (`docs/ACIK_MADDELER.md`); corruptI-3.2/pcacheleak: `bc_page_meta` her seferinde sayfadan yeniden hesaplıyor, C'de `MemPage.isInit` önbellekte kalıyor (sayfa yükleme sırasında bir kez denetlenir); corruptL-14.2 ALTER mesajı (F2.1); corruptN-7.x PRAGMA schema_version/ROLLBACK (F2.4).
3. incrblob3-7.2/9.1/9.5/10.1/10.2/10.4: vdbeblob.c'nin diğer commit'leri (a837fbd "cannot open indexed column for writing", şema değişimi ve kilit denetimleri); F2.2.
4. walcrash.test (792/2970): `crashsql` komutu yok (F2.7 test kodu).
5. F2.2 (vdbe*.c) commit denetimi başlamadı: aynı yöntem, `git log --no-merges 5752022..5af112c -- src/vdbe.c src/vdbeaux.c src/vdbemem.c src/vdbeblob.c src/vdbesort.c`.


---

# 1. tur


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

## Son doğrulama (4. tur)

- Tam `cargo test --workspace --no-fail-fast -j 4` (PATH: ana ağacın cbin'i): d24/m4 taban listesine göre yeni düşen testler yalnız şunlardı ve düzeltildi/açıklandı:
  - `mode_tabs`, `optmode_csv_header_m1`, `optmode_tabs_m1`: beklenen çıktı C ile eşitlendi (C CLI'si boş olmayan/yazdırılamaz blob'u CSV/tabs'ta tırnaklıyor; port C ile aynı).
  - `phase7_gate_1`: `tests/sqlite_test_manifest.json` yeni referansın sha256 değerleriyle yeniden üretildi.
  - Kaynak-kimliği testleri (`c_reference_*`, `group46_65_*`, `test_*lock*`/`unix_suite::*`, `phase1_pager_journal_modes`): ana ağaçtaki `target/sqlite-ref/cbin` ikilileri eski referanstan (2026-12-01) derlendiği için düşüyor; kod değil ortam. Koordinatör cbin'i 9118365b'den yeniden derleyince geçer.
- Y-28'in 5 testi artık geçiyor.

## 11. tur: StrAccum portu, kapalı envanter, biçim denetimi, bant

Ayrıntı ve tablolar: `docs/tasarim/uzunluk-siniri.md` §9.

- Commit'ler: bcae43c8 (StrAccum portu; UNIQUE/rowid/NOT NULL/OP_Halt), 054dbbeb (NestedParse + ErrorMsg, %q/%w düzeltmeleri), a4935efd (kalan MPrintf yerleri), 6e1aa800 (OP_Halt NULL ileti = sqlite3ErrStr), docs commit, CREATE TABLE/INDEX metni (build.c:3026,4605).
- `printf.rs`: `StrAccum` (zBase 70, nAlloc, mxAlloc, accError, printfFlags), Enlarge'ın üstel `szNew += nChar` kuralı, SetError+ErrorToParser, `%z` yeniden kullanımı, `%T`, `%c` döngüsü, printfTempBuf. Tek ayırıcı noktası: `enlarge` içinde `n_alloc = sz_new` (ve `%z` len+1). `str_accum_first_append_too_big` silindi.
- Envanter: ErrorMsg 221, MPrintf 75, VMPrintf 10, VdbeError 24, NestedParse 39 (35 çağrı), StrAccumInit 29, str_new 61. Codegen'de hepsi dönüştürüldü; ErrorMsg+TOOBIG kullanıcıya "SQL logic error" gösterir (C ile doğrulandı).
- Biçim denetimi: yalnız gerçek fark rtree.c:3684 `%q` ikilemesi (düzeltildi). Diğerleri C ile aynı.
- Bant: allocator modeli (lookaside 128/1200 yuvası + malloc yuvarlama) geçici yamayla Rust'a takıldığında rowid/rowid2/unique2/notnull/nosuch*/dup/alter/drop/star aileleri C ile bire bir; kalanlar yalnız CREATE metni (build.c:3026/4605) idi, bu turda dönüştürüldü. Modelsiz ikiliyle kalan farklar (ör. CREATE UNIQUE INDEX L=180/181: C geçer, Rust TOOBIG) yalnız nAlloc'ın ayırma sonrası değerine bağlı; Rust nAlloc'ı en küçük (szNew) tuttuğundan Rust C'den ya eşit ya daha erken reddeder.
- Performans (opt-level 2 mikro ölçüm): vmprintf("%s constraint failed") 111 ns/op vs format! 39 ns; SQL printf döngüsü 8.38 s vs 8.51 s (gürültü içinde); başarısız INSERT döngüsü dev derlemede +%4.

### Kapsam bulguları
- Dönüştürülmedi: sqliters-core (txn.rs savepoint iletileri, blob.rs vdbeblob.c iletileri, attach), vdbe.c işlev/vtab hata iletileri, ext (fts3/fts5/rtree/dbstat) iletileri, `sqlite3_expanded_sql`, rename.rs `renameEditSql` zQuot/`%.*s` MPrintf'leri (alter.c:347,1393,2451,2930,3338), analyze.c:1780,1842,1974 (sqlite_stat SQL metinleri).
- `%S`/`%T` hata ofseti kayıtları `%s` + ayrı Token ile yapılıyor.
- Where-explain metinleri (SQLITE_MAX_LENGTH StrAccum'ları) L'ye bağlı değil.
- Model yaması (ZZMODEL) geri alındı; scratchpad `ref-v/bin6-sqliters-model` ve `u3.py` (MODEL=1) yeniden üretir.

### 11. tur doğrulama
- `cargo test --workspace --no-fail-fast -j 4` (son kod commit'inden sonra, PATH cbin): 1666 geçti / 63 başarısız; başarısız isimler d26-cargo-fails.txt ile (sıralı tekil) aynı, yeni düşen ve düzelen yok.
- Tcl (271 dosya listesi, koord-m8'e göre): insert4 95 -> 104 (C ile aynı), vtab_err 159 -> 147 (bellek-sayi, iki tarafta pass; C 3227). Başka fark yok (schema3/tkt-5d863f876e/tkt-fc62af4523 ilk koşuda "No such file" verdi: bin dizinine `testfixture` kopyalanmamıştı, düzenek hatası; kopyalanınca taban ile aynı). Ek: func*, printf*, quote, limit, e_expr/e_select/e_resolve son ikiliyle taban ile aynı.
- CLI betikleri (`run-sql.sh`): taban ikiliyle aynı tsv (C'den eksik olanlar önceden de vardı: fkey08/09, if, misc00x).
- Performans: bkz. yukarıda; ölçümler `benchmarks/`'a yazılmadı (yasak alan), ham sayılar bu notta.


## 12. tur: kapalı envanter, bant kanıtı (C ayırıcı modeli), performans

Ayrıntı: `docs/tasarim/uzunluk-siniri.md` §9.2 (kapalı tablo) ve §9.5 (aile başına bant sayıları).

- Commit'ler: 69ddb0ff (işlev/SQL-exec/vtab hata iletileri `sqlite3VMPrintf`+L, `db_message`), 2d158ce7 (ATTACH, blob open, şema zSql, `sqlite3VdbeExpandSql`, iç içe trace), 2b60e111 (strftime, ALTER add/drop constraint/column, `sqlite_check_type`, renameEditSql zQuot), 812c5397 (DETACH `sqlite3_snprintf(128)`: C 127 baytta keser), 71b3dac7 (PRAGMA `-%T`, ANALYZE metni), 8db8f860 (quote ve group_concat StrAccum'da; printf/format/quote/strftime sonrası `n>=L` denetimi silindi), 559891ab (`%s` doğrudan ekleme, `sqlite3_snprintf` portu), ve docs commit'i.
- Model düzeltmesi: C referansı `nAlloc = ROUND8(szNew)` (mem1.c boyut başlığı, gdb ile doğrulandı), lookaside yalnız DDL dışında. R22 modeli (glibc usable size) yanlıştı.
- Bant kanıtı: u3 83 248 durum, modelli 0 fark / modelsiz 2825; limscan 9 ayar x 767 durum, modelli 0 / modelsiz 2-6 aile (yalnız n=L). Model altında kalan farklar band DEĞİLDİ ve düzeltildi (printf/group_concat sonradan denetimi, quote, strftime, DETACH kesmesi).
- Performans (release, 3 tekrar, başka yük altında; 8e1835a9 -> HEAD): 100 bin başarısız INSERT betiği 4.29/4.33/4.21 s -> 4.14/4.20/4.17 s; 500 bin satırlık `printf('%s-%d-%5.2f')` döngüsü 1.15/1.16/1.13 s -> 1.14/1.15/1.16 s (gürültü içinde eşit). Kazanç: `%s` doğrudan ekleme (ara kopya yok), vmprintf("%s constraint failed") ~107 ns -> ~77 ns (mikro ölçüm; format! 33 ns). `benchmarks/`'a yazılmadı.

### Kapsam bulguları (12. tur)
- vdbe.c:8916 OP_VColumn iletisi: Rust vtab hatası `sContext.isError` ile `zErrMsg`'yi ayıramıyor, dönüştürülmedi.
- main.c:4187 "no such table column: %s.%s": `table_column_metadata_in` (core lib.rs) L'ye erişmiyor; imza değişikliği y13 alanı. C'de TOOBIG'de ileti "SQL logic error" olur.
- Ext SQL kurucuları (rtree.c:3523,3587,3770; geopoly.c:392,420,1294; fts5_storage.c:379; dbstat.c:801; completion.c:241,275): L'ye erişim için `VTabHostContext::limit_length()` gerekir.
- vdbemem.c:1803/1915 (`valueFromFunction`, `sqlite3ValueFromExpr`) Rust'ta port edilmemiş.
- alter.c:625 `sqlite_altertab_%s` Rust'ta `format!` (C'de L sonradan düşürülürse tanımsız).
- ATTACH: "database %s is already in use" + TOOBIG'de C hiç hata kurmaz (rc==0); Rust aynı (attach.rs).

### 12. tur doğrulama
- Tcl (271 dosya listesi, son ikili, etiket ref-x-full): d26'ya göre yalnız iyileşme: insert4 (99/104 -> 104/104), tkt-fc62af4523 (4/6 -> 6/6); koord-m8'e göre ek olarak vtab_err 159 -> 147 (bellek-sayi, iki tarafta pass). Kötüleşen yok.
- CLI betikleri (`run-sql.sh`, etiket ref-x-sql): d26-sql.tsv ve koord-m8-sql.tsv ile aynı.
- `cargo test --workspace --no-fail-fast -j 4` (son kod commit'inden sonra): 1666 geçti / 63 başarısız; sıralı tekil başarısız isimler d26-cargo-fails.txt ile aynı.



## 13. tur: rtreedoc3/fts5aj hızı, DEBUG'a bağlı kod üretimi kararları, uyarılar

Commit'ler (btree-esit): 73f7ab7b (Tcl yorumlayıcısı), 36393e50 (uyarılar), 23618d1d (DEBUG kararları), 0d6348e2 (TableLock + sharable), ve bu not.

### Y-36 rtreedoc3 ve fts5aj: neden yavaşlardı
- Çıkarım: ikisi de SQL motorundan çok **Tcl yorumlayıcısının** (`sqliters-tcltest`) maliyeti. rtreedoc3'te Tcl'de ~4000 girdilik bir "öncelik kuyruğu" listesi her çıkarmada `llength`/`lindex` ile baştan sona taranır (C Tcl'de liste nesnesi öğeleri ayrıştırılmış tutar, `lindex` O(1); burada değerler düz dizgedir, her çağrı tüm listeyi `Vec<String>`e ayrıştırıyordu). Ölçüm: callgrind (valgrind kuruldu: `sudo apt-get install valgrind`, `docs/REFERANS_C.md`'ye yazılmalı).
  - Neden 1 (5x): `target/debug/tclsuite` içindeki yorumlayıcı opt-level 0 derleniyordu (jenerik std kodu: Vec/HashMap/iteratörler). `Cargo.toml`: `[profile.dev.package.sqliters-tcltest] opt-level = 3`.
  - Neden 2 (~1.7x): `llength` ve `lindex` her öğeyi kurup dizi olarak döndürüyordu. `list.rs` `scan_list`/`list_len`: yalnız istenen öğe kurulur, hatalı liste hatası aynı kalır (liste her yerinde doğrulanır).
- Süreler (tek başına, aynı makine): rtreedoc3 ~1450-1490 s -> 213 s (C 2-3 s). fts5aj: m8 ikilisi 309 s, d26 ikilisi 309 s (aynı), şimdi 233 s (C 53 s). m8 ile d26 arasında **gerileme yok**: "1046 s / >1500 s" değerleri yük altında (JOBS=3 + öbür işler) ölçülmüştü; aynı dosya tek başına 309 s.
- Kalan fark ve nedeni (Kapsam bulgusu): rtreedoc3'te yorumlayıcı hâlâ O(liste uzunluğu) iş yapar (değişken okuma `String` kopyası + tarama); C'nin liste nesnesi gibi önbelleğe alınmış ayrıştırma ancak değerlerin `Rc` ile paylaşılmasıyla (`TclScalar.text`, `parse_word` `String` döndürüyor) mümkün; yorumlayıcı Tcl nesne temsilini dizgeler üzerinde taklit ediyor (`Rep`, `lit_reps`, `numeric_reps`...) ve bu yeniden yazım ayrı bir iş. fts5aj'nin kalan 4.4x'i SQL motorunun dev profilinde opt-level 0 olması: `profile.dev.opt-level=1` ölçümü aşağıda.

### OP_Explain ve öbür DEBUG kararları (Y-13 progress satırları dahil)
- Seçenekler: `sqliters-types` `debug_enabled()`/`set_debug_option` (Cargo özelliği `debug`) ve `stmt_scanstatus_enabled()` (özellik `stmt-scanstatus`); `compile_options`'ta `DEBUG`. `tclsuite`/`testfixture` başta `set_debug_option(true)` der (testfixture `--debug`), CLI açmaz (referans CLI'de DEBUG yok: `pragma compile_options` ve `EXPLAIN` yorum sütunu boş). Çalışma zamanı seçeneği, çünkü `cargo test --workspace` özellikleri birleştirir.
- Port edilen C kararları (hepsi C'nin yerinde ve aynı koşulla):
  - `sqlite3VdbeExplain` vdbeaux.c:513-519, `sqlite3WhereAddExplainText` wherecode.c:124, `sqlite3WhereExplainOneScan` wherecode.c:252: `DEBUG || explain==2 || IS_STMT_SCANSTATUS(db)` (`build.rs` `explain_opcodes_wanted`). select.c:7127/7159'daki çift `explain==2` korumaları kaldırıldı.
  - `sqlite3VdbeVerifyAbortable` (vdbeaux.c:1139): fkey.c:336,915; insert.c:2119,2357,2582,3422; build.c:3965; upsert.c:347.
  - `sqlite3VdbeReleaseRegisters` (vdbeaux.c:1532): insert.c:1376,2524, insert.c:1655 (Goto p5), expr.c:5913, `sqlite3ReleaseTempReg/Range` expr.c:8093,8122.
  - `VdbeNoopComment` (DEBUG, EXPLAIN_COMMENTS'i açar: sqliteInt.h:486): insert.c:2356,2473; expr.c:4436; upsert.c:326,368; select.c:3836,3845,3858,3875,8636,8851. (wherecode.c:2868 WHERETRACE_ENABLED + `sqlite3WhereTrace` çalışma zamanı: port edilmedi.)
  - `OPFLAG_NOCHNG_MAGIC` p5: select.c:1430, update.c:1352 (select.c:3380 `SQLITE_ENABLE_UPDATE_DELETE_LIMIT`: seçenek yok).
  - btree.c:2684-2690: DEBUG'da her kalıcı veritabanı "sharable"; böylece `sqlite3TableLock` (build.c:87) kaydeder ve `codeTableLocks` (build.c:103/245) `OP_TableLock` yazar. `schema.rs` `sqlite3_table_lock` artık gerçek; eklenen yerler build.c:1005,3927, analyze.c:227,1052, pragma.c:1592,1601; cgen.rs `sharable` DEBUG ve bellek-dışı pager'dan.
  - (DEBUG değil, trunk) select.c:8591-8601: gerçekleştirilmiş CTE'yi yeniden kullanırken `OP_Once` + `OP_NullRow`.
- Doğrulama:
  - 78 deyimlik EXPLAIN bataryası (DML/DDL/join/CTE/bileşik/pencere/tetikleyici/upsert/FK/RETURNING), bellek ve dosya veritabanı, testfixture ile tclsuite: işlem kodu dizisi, p1-p5 ve EQP satırları özdeş (yalnız yorum sütunu hariç). Betik: scratchpad `ref-z/ex/gen.py`, `ops.py`.
  - `progress` geri çağrı sayıları: 6 deyim biçiminde eşit; iç içe (geri çağrıda başka deyim) dosya veritabanında 17/170 = C.
  - 168 dosya (EXPLAIN/progress/stmt_status geçenler), d26'ya göre: progress, schemareset, values, vtab1 C'ye eşitlendi (önceden düşüyordu); interrupt 2568->3078 (C 3098), fts5interrupt 322->360 (C 438); gerileme yok.
- Port edilmeyenler (Kapsam bulguları):
  - EXPLAIN **yorum sütunu** (`VdbeComment`, `sqlite3VdbeDisplayComment`, vdbeaux.c:1745-1871): testfixture'da dolu, port'ta boş. Yalnız `EXPLAIN` çıktısının 8. sütununu etkiler.
  - `sqlite3_stmt_scanstatus*`, `OP_Explain` sayaçları, `explainAutomaticIndex` (where.c:1014; yalnız `ENABLE_STMT_SCANSTATUS`, hiçbir C referansında açık değil), `PRAGMA vdbe_trace/addoptrace`.
  - vtab.c:1236 `vtabLockShadowTables` (trunk'ın yeni işlevi; DEBUG'da `OP_TableLock` yazar) ve insert.c:38/2977 `db->noSharedCache` koşulu (port'ta `within_rj_subrtn==0`; btmutex.c:198 `sqlite3BtreeEnterAll` `skipOk` hesabı): trunk farkı, koordinatörün tablosuna.
  - `sqlite3VdbeNoJumpsOutsideSubrtn`, `sqlite3VdbeVerifyNoMallocRequired`: yalnız iddia, kod üretmez.

### Küçük uzunluk-sınırı kalemleri
- alter.c:625 yapıldı (`sqlite3MPrintf`, TOOBIG'de C `goto exit_begin_add_column`).
- Yapılmadı (neden): ext oluşturucuları (rtree.c:3523,3587,3770; geopoly.c:392,420,1294; fts5_storage.c:379; dbstat.c:801; completion.c:241,275): bunlar `sqlite3_str_new(db)` (StrAccum, mxAlloc=db->aLimit[LENGTH]) kullanıyor; `sqliters-ext` `sqliters-vdbe`'ye bağlı değil, `StrAccum` `sqliters-vdbe/src/printf.rs`'de. Önkoşul: `StrAccum`'u `sqliters-types`'a taşımak (ya da bağımlılık eklemek) + `VTabHostContext::limit_length()` (tek gerçekleme `CoreVTabHostContext`, vtab.rs:1423) + geopoly SQL işlevleri için işlev bağlamından sınır. TOOBIG'de C'nin sonucu NULL → rtree xCreate `SQLITE_NOMEM`. Gözlenebilir yalnız çok küçük `SQLITE_LIMIT_LENGTH` ile.
- vdbe.c:8916 OP_VColumn: port'ta vtab hatası `isError`/`zErrMsg` ayrımını taşımıyor (önceki not).
- vdbemem.c:1803/1915 (`valueFromFunction`, `sqlite3ValueFromExpr`): port edilmedi; çağıranlar (`ALTER ... ADD COLUMN` varsayılan değer denetimi, stat4) başka yoldan çalışıyor.

### Uyarılar
- 36393e50: kullanılmayan import/değişken/işlev, yinelenen `#[cold]`, `fetch_update` -> `try_update` (23618d1d içinde). Kalan: `sqliters-core` `exec_ctx.rs` (`v1_expire_gen_at_open`, `split`) ve `vdbe_host.rs` (`prog`, 3 kullanılmayan `catch_infallible_callback_panic` içe aktarımı): Y-13'ün prepare yeniden yapılandırması alanı, dokunulmadı.

### fts5aj ve dev profili (ölçüm)
`--config profile.dev.opt-level=1` (tüm çalışma alanı) ile aj4000 (fts5aj'nin 4000 yinelemesi): 3.65 s; mevcut dev (opt 0): 15.3 s; C 2.28 s. Yani kalan fts5aj farkı dev profilinin opt-level 0 olmasından; `[profile.dev] opt-level = 1` tek satır, karar koordinatörün (derleme süresi/hata ayıklama etkisi).

### 13. tur: son doğrulama
- Tcl `ref-z-2` (1182 dosya, JOBS=3, bin2 = 0d6348e2 ikilileri): koord-m10 ve d26'ya göre hiçbir dosya kötüleşmedi. İyileşenler: rtreedoc3 pass (228 s, yükte), fts5aj pass 52/52 (1028 s yükte, tek başına ~233 s), progress, values, vtab1, schemareset, hook, insert4, eval, bind2 ... (d26 karşısında), interrupt 2568->3087, fts5interrupt 322->379, ctime 77->78. `ref-z-1` (168 dosya explain/progress/stmt_status): kötüleşme yok, fuzz pass.
- cargo test --workspace: tek yeni hata `covering_index_vdbe_no_table_cursor_and_execution`: aynı süreçteki bir sibling test harness'i çalıştırıp süreç çapında DEBUG bayrağını açıyordu. DEBUG artık yalnız tclsuite/testfixture `main`'inde açılır (commit "tcltest: enable DEBUG only in the tclsuite/testfixture binaries"); test tek başına ve dosya olarak geçti. Kalan 63 hata koord-m10 listesiyle aynı.
- CLI betikleri: koord-m10 CLI'si ile aynı sonuç (misc003 4 hata, misc005 1, if.sql 0); d26'dan farklar y13 birleşmesinden.

# 15. tur (Y-46: sqlite3_randomness akışı)

Taban `b9f375e8`. Envanter ve eşleme tablosu: `docs/tasarim/prng-akisi.md`.

## Yapılanlar (hepsi C ile ölçüldü; C testfixture gdb `sqlite3_randomness` kesme noktası + Tcl)

- `903df3be` select.c:2429-2431: üçüncü çakışmadan sonra `sqlite3_randomness(sizeof(cnt))`.
- `b94774c0` os_unix.c:6312-6338: geçici dosya adının tek yolu `unixGetTempname` (`make_temp_file_path` `/dev/urandom` yolu kaldırıldı; `OsVfs::open` `sys::unix::unix_get_tempname` çağırır).
- `998443ce` wal.c:2451-2453: RESTART denetim noktası da salt çeker (yalnız TRUNCATE çekiyordu), iki WAL yolunda (paylaşımlı ve heap dizin), kilitlemeden önce.
- `42600d1f` test_func.c:68 `randstr(0,0)` üreteci sıfırlar (`sqlite3_randomness(0,..)`); test_quota.c:1309 callback değişken adı akıştan 4 bayt (sayaç kullanıyordu).
- `820e4cca` vacuum.c: geçici vacuum veritabanına zorlanan `journal_mode=memory` kaldırıldı (C'de yok; C 8+4+4 bayt çeker, port 8+4 çekiyordu).
- testfixture ikilisi çıkışta bağlantıları kapatmıyor (C'de `exit()`: bağlantı kapanmaz, WAL temizlenmez, crash VFS `cfClose` yazma listesini boşaltmaz). Commit kimliği aşağıda "Doğrulama".

## Kanıt (akış konumu)

`/tmp/claude-1000/-home-hakan-github-sqliters/4a3a993e-c5d0-42cb-acb5-fe607eed28c6/scratchpad/prngchk/`: `p.tcl` (22 tüketici, her biri `reset_prng_state` sonra `select random()`), `v.tcl` (vacuum), `w.tcl` (WAL salt/günlük nonce baytları, sütun adları): C testfixture ve port `testfixture` çıktıları **özdeş** (`bash run.sh p.tcl`). Önce yalnız vacuum ayrılıyordu; select.c ve WAL RESTART farkları gdb ile bayt sayısından bulundu.

## savepoint4 (3402 C, 3566 port): kök neden akış değil

- Akış hizalı: crashsql çocuğunda ilk `random()` değerleri C ile aynı; ilk veritabanı (`ITERATIONS=0`) bayt bayt aynı (`cmp`).
- Fark `savepoint4-1` 2. yinelemede başlıyor (C 35 gecikme, port 33): crash VFS altında deyim bitince dosya boyu farklı (C 314368, port 254976 ya da 319488).
  - Neden 1 (düzeltildi, `testfixture.rs`): port çıkışta bağlantıları kapatıp yazma listesini boşaltıyordu, C boşaltmaz; bekleyen `truncate` uygulanıyordu.
  - Neden 2 (açık): SIZE_HINT değerleri. `cfFileControl` (test6.c:519) her ipucunu yazma listesine ekler; `pager_write_pagelist` (pager.c:4533-4540) ipucunu `dbSize*pageSize` ile verir. C: 262, 274, 285, 296, 307 sayfa; port: 263, 276, 288, 300, 312 (fark 1,2,3,4,5). Sayfa sayısı, `CACHE_WRITE`/`CACHE_SPILL`, `page_count` crash VFS ile de **aynı** (`tx5.tcl`). Yani port'un taşma (spill) yazması C'den farklı gruplanıyor: C `pagerStress` tek sayfa yazar (her taşmada ipucu o anki `dbSize`), port `pager_write_pagelist` karşılığı `pgnos` toplu (lib.rs:2730 `pgnos.len()>1`) ve `db_size.max(page_count)` kullanıyor (b-tree görüntüsü pager'dan ileride). Sonraki adım: taşma yolunu pager.c:pagerStress / pcache `sqlite3PcacheFetchStress` ile birebir hizalamak; ipucu sırasını `cfFileControl` izinden doğrulamak (gdb kesme noktası `cfFileControl` C, `crash.rs size_hint` port).
  - Sonuç: savepoint4 hâlâ 3566. Y-46'nın ayrı kalemi olarak açık.

## Kapsam bulguları

- os_unix.c:6622 `randomnessPid` sıfırlaması port'ta yok: yalnız `prng_seed` ile tohumlanmışken ilk dosya açılışında gözlenir (C üreteci sıfırlar). Test paketi `prng_seed` kullanmıyor.
- CLI `.testctrl prng_save/prng_restore/prng_seed` "not supported" (shell.c.in:13539-13575); `.ar` zip tablo adı (shell.c.in:7898) port'ta yok. Üreteç tarafı hazır (`prng::save_state/restore_state/set_seed`).
- `Vfs::randomness` (varsayılan VFS'nin xRandomness'i) üretecin tohumuna bağlı değil (`prng::os_randomness` kendi kaynağını kullanır); gözlenebilir fark yok (test VFS'leri delege eder), ama C'nin "varsayılan VFS'nin yöntemi" kararının port'ta yeri yok.
- `schema.rs:3134,3264` sqlite_schema ekleri `Btree::next_rowid` (btree lib.rs:3311) ile rowid alır; C'de OP_NewRowid. Aynı bayt sayısı, ayrı yol.
- recover.rs:676 `n_byte >= 100`; C sqlite3recover.c:2435 `nByte>=108` (akıştan bağımsız, düzeltilmedi).
- `explain_tests::explain_equals_c` `-p sqliters-codegen` tek başına koşulunca "no such function" ile düşer (özellik birleşimi; çalışma alanı koşusunda geçer): bu turun değişikliğiyle ilgisi yok.

## 15. tur: son durum (devir)

- Ek commit'ler: `232ea7f6` (testfixture çıkışta bağlantı kapatmaz), `832fd247` (SIZE_HINT `Pager.dbSize`; crashsql çocuğu sonrası veritabanı C ile bayt bayt aynı: md5 eşit).
- savepoint4 hâlâ 3566 (C 3402). Kalan kök neden: crash VFS yazma listesinde taşma yazmalarının **sırası** (crashsql gecikme 16/19/20..., doğrudan `db0` üzerinde: C ve port yazma listesi aynı girişleri aynı bayt sayısıyla içeriyor, yalnız iki taşma yazması yer değiştiriyor: C 130048 sonra 138240, port tersi). Taşma kurbanı seçimi `sqlite3PcacheFetchStress` / `pSynced` / kirli liste sırası (pcache.rs 797-1064, 1032/1049 `p_synced`) ile ya da sayfa bırakmada kirli listenin önüne alma (`PCACHE_DIRTYLIST_FRONT`) sırasıyla ilgili olmalı; sonraki adım: C'de gdb ile `sqlite3PcacheFetchStress` kurban sırası ve port'ta aynı iz. Betikler: scratchpad `ref-n/sp/` (`csl_*.test` gecikme listesi, `gdbw` yazma listesi dökümü, `w16.c/w16.r`).
- Çalışan doğrulama (bitmemiş olabilir; ikililer `scratchpad/ref-n/bin4/`): Tcl `ref-n-f1` (488 dosya, `listF.txt`), `cargo test --workspace` günlüğü `scratchpad/ref-n/cargo-final.log`. CLI betikleri `ref-n-sql1`: koord-m11-sql'e göre misc003 fail -> ok, başka fark yok.

## 15. tur: geri alınanlar (son doğrulama, ref-n-f1 / bin4)

Kötüleştirdikleri için `832fd247` ve `820e4cca` geri alındı (`81fec993`, `c3fd39f6`):
- `820e4cca` (vacuum geçici veritabanı günlük kipi): vacuum5-3.2 düştü. Beklenen açılış sırası `test.db test.db-journal test.db-journal {} test.db-journal`, port `... {} {}`: C'de geçici sayfalayıcının günlüğü bellekte (`sqlite3JournalOpen` nSpill = `sqlite3Config.nStmtSpill`, 64 KB'ye kadar bellek) tutuluyor; port'ta geçici sayfalayıcı günlüğü gerçek dosya açıyor. Port'ta bellek+taşma günlüğü (TEMP_JOURNAL) yok; önce o yazılmalı, sonra vacuum'daki zorlama kaldırılıp akış (8+4+4 bayt) C'ye eşitlenir. Bu yüzden vacuum'da akış farkı (port 8+4) AÇIK.
- `832fd247` (SIZE_HINT `db_size`): pager1 "database disk image is malformed" (411. alt testte betik hatası; önce 1371/1372). Kök neden incelenmedi; bu değişiklik savepoint4'ün veritabanı baytlarını C'ye eşitliyordu, sonra tekrar denenmeli (pager1 ile birlikte).
Kalan commit'ler (select.c, geçici ad, WAL RESTART, randstr/quota, testfixture çıkışı) bu iki dosyada gerileme yapmadı. Cargo: 63 benzersiz hata = koord-m11 (aynı küme; bu sayım geri almadan ÖNCEKİ kodla).

# 16. tur (Y-47 memjournal, Y-46 SIZE_HINT ve savepoint4, Y-45)

Ajan: `btree-esit` dalı, worktree `/home/hakan/github/sqliters-y13`. Betikler ve ham çıktılar:
`scratchpad/ref-p/` (kendi alt dizinim). Koşu etiketleri `ref-p7-*`.

## Y-47: memjournal.c (commit b89f39a0)

C çağrı yerleri (kapalı envanter: `grep -n "sqlite3JournalOpen\|sqlite3MemJournalOpen\|sqlite3JournalCreate\|sqlite3JournalIsInMemory\|nStmtSpill" sqlite/src/*.c`):

| C yeri | koşul | nSpill | port |
|---|---|---|---|
| pager.c:5944 `pager_open_journal` | `journalMode==MEMORY` | -1 (`sqlite3MemJournalOpen`) | port günlük dosyası açmaz, kayıtlar `tx_preimages`'ta (gözlenemez fark; kapsam bulgusu 1) |
| pager.c:5952 | `tempFile` (özel geçici veritabanı) | `nStmtSpill` (64 KB; `SQLITE_CONFIG_STMTJRNL_SPILL` main.c:734) | `ensure_journal_started` PrivateTemporary dalı: `memjournal::journal_open(.., stmt_spill())` |
| pager.c:5956 | adlı dosya | `jrnlBufferSize` = 0 (`SQLITE_ENABLE_ATOMIC_WRITE` yok) | `vfs.open` (nSpill 0 = doğrudan gerçek dosya, memjournal.c:370-372) |
| pager.c:4613 `openSubJournal` | her zaman; `journalMode==MEMORY \|\| subjInMemory` ise -1, değilse `nStmtSpill` | | Pager.sjfd (`subjournal_write`), aşağıya bak |
| pager.c:1856, 7147 | `sqlite3JournalIsInMemory(sjfd)` | | `release_all_savepoints`, `release` truncate |
| pager.c:4738, 6638-6728 | `sqlite3JournalCreate` yalnız `SQLITE_ENABLE_ATOMIC_WRITE`/`BATCH_ATOMIC_WRITE` derlemelerinde | | özellik yok (derleme seçeneği) |
| pager.c:4846 `sqlite3JournalSize` | struct boyutu | | geçerli değil |

`crates/sqliters-pager/src/memjournal.rs`: `journal_open` / `journal_open_handle` (sqlite3JournalOpen), `mem_journal_open`
(sqlite3MemJournalOpen), `MemJournal` (VfsFile: memjrnlRead/Write/Truncate/Sync/FileSize/Close, `create_file` =
memjrnlCreateFile), `is_in_memory` (sqlite3JournalIsInMemory), `stmt_spill`/`set_stmt_spill`.
vacuum.rs'te geçici veritabanına zorlanan `journal_mode=memory` kaldırıldı (820e4cca'nın niyeti): vacuum5-3.2 geçer,
VACUUM akışı 8+4+4 bayt (`prngchk/v.tcl` çıktısı C testfixture ile özdeş).

## Y-46 SIZE_HINT (commit 5e4cbf8c)

`pager_write_pagelist`: ipucu `pageSize * Pager.dbSize` (pager.c:4533-4540; koşul `dbHintSize<dbSize &&
(pList->pDirty || pList->pgno>dbHintSize)` zaten `pgnos.len()>1 || pgno>db_hint_size` olarak vardı). Port `db_size.max(page_count)`
veriyordu. R30'un "database disk image is malformed"i bu ağaçta üretilmedi: pager1 1371/1372 (tek düşen d27'deki
pager1-44.3, ilgisiz), `unixFileControl` karşılığı (`sqliters-vfs/src/fetch.rs size_hint`) os_unix.c fcntlSizeHint ile
aynı (yalnız `szChunk>0` iken genişletir, `ftruncate` yalnız mmap açık ve szChunk<=0). tx5.tcl ile crash VFS ipucu değerleri
C'nin 262,274,285,296,307 sayfası; csl (gecikme 1..45) bayt bayt C ile aynı.

## Y-46 savepoint4 (ikinci deneme)

Kanıt zinciri (scratchpad `ref-p/s3/`, gdb `gdbc*`, port tarafında geçici eprintln, kaldırıldı):
1. `pagerStress` kurban sırası (gecikme 16): `sqlite3PcacheFetchStress`/`pSynced` karar mantığı DOĞRUYDU. Sapma:
   `pagerWriteLargeSector` (pager.c:6283-6304) `sqlite3PagerLookup` + `sqlite3PagerUnrefNotNull` yapar; Unref, referansı
   sıfırlanan kirli sayfayı kirli listenin önüne alır (pcache.c:555-558, PCACHE_DIRTYLIST_FRONT). Port `mark_sector_writable`
   yalnız `slot_of` bakıyordu. Düzeltildi (`sector_lookup_unref`, `sector_set_need_sync`). Sonuç: kirli liste sırası C ile birebir
   (iz karşılaştırması: 150 taşma, `nRef` hariç özdeş), savepoint4 3566 -> 3440.
2. Kalan fark: C'nin sub-journal'ı 64 KB'ı aşınca gerçek dosyaya taşıyor (`openSubJournal`, pager.c:4601-4616; yazma listesinde
   "(null)" adlı 386 kayıt, `W (null) 0 64768`), port'ta sub-journal dosyası hiç yoktu (görüntüler `saved_pages` bellekte). Bu,
   crash VFS yazma listesini ve `sqlite3_randomness` tüketimini değiştirir. `Pager.sjfd` eklendi (`subjournal_write`:
   openSubJournal bayrakları SUBJOURNAL|READWRITE|CREATE|EXCLUSIVE|DELETEONCLOSE, nSpill = nStmtSpill ya da -1 (journal_mode=memory
   ya da `subjInMemory` = `sqlite3TempInMemory`, db_set.rs `apply_subj_in_memory`), kayıt = 4 bayt pgno + sayfa, `rec*(4+pageSize)`
   konumunda; `release_all_savepoints` = pager.c:1850-1865; in-memory sub-journal release'te kesilir pager.c:7147-7152).
   Okuma (playback) hâlâ `saved_pages`'ten: sjfd yazma aynasıdır (kapsam bulgusu 2).
3. Kalan (kapanmadı): delay 27'de (db = `DBCD.1.26`) C ve port yazma listesi 512. girişte ayrılıyor. Olay izi (`S` taşma, `J` sub-journal):
   C `J 5 J 6 J 7 J 8 J 10 J 11 J 13 J 136`, port `J 5 J 6 J 7 J 136 J 8 J 1 J 9 J 12 J 10 J 11`. Yani DELETE sırasında port yaprak
   7'den sonra ana sayfayı (136) yazıyor (dengeleme), C 13'ten sonra. Pager değil b-tree katmanı: `Btree` silme yolu
   (`lib.rs:3727`/`btcursor.rs:2054` `n_free+sz+2 > usable*2/3` ve `try_delete_table_row_at` dönüşü `needs_balance`) ile
   `sqlite3BtreeDelete` (btree.c `balance()`, nFree>nMin) karşılaştırılmalı; dtrace derlemesi (`TR|bal|del`, cfg
   `sqliters_dtrace`) hazır. Betikler: `ref-p/sv/*.test` (sp4 yinelemeleri; `iter.c`/`iter.r`: ITER1 2 C 36, port 34).

## Y-45 / Y-14 (backup.c sayfa boyutu değişimi): YAPILMADI

Bağlam bütçesi savepoint4 ve memjournal'a gitti. Plan (sonraki ajan için): `Pager::backup_write_page` (lib.rs ~5470) `pgsz_src != pgsz_dest`
dalında kaynak sayfayı `backup_raw_staging`'e atıyor, `backup_finalize` (~5580-5800) hepsini bellekte birleştirip `mark_page_writable` +
`cache_put` ile yazıyor. C (backup.c:255-290 `backupOnePage`): her kaynak sayfa için `iOff=iEnd-nSrcPgsz; iOff<iEnd; iOff+=nDestPgsz`,
`iDest=iOff/nDestPgsz+1`, kilit sayfası atlanır, `sqlite3PagerGet(dest)` + `sqlite3PagerWrite` + `memcpy(zOut, zIn, nCopy)` +
`PagerUnref`; yani hedef sayfalar kopya sırasında tek tek yazılır, önbellek taşmaları (ve journal sync'leri) o sırada olur.
`backup_finalize` ise backup.c:495-546'nın karşılığı olmalı (pgszSrc<pgszDest: `nDestTruncate`'dan `nDstPage`'e kadar `PagerWrite`,
`CommitPhaseOne(0,1)`, kilit sayfasındaki fazla kaynak sayfaların `sqlite3OsWrite`'ı, `backupTruncateFile`, `PagerSync`). Hedef: crash VFS +
`btree_set_cache_size 10` altında `PRAGMA page_size=512; VACUUM`: journal sync C 48, port 46; Y-14 yazma sayısı 1359'a karşı 1315.

## Kapsam bulguları (16. tur)

1. Journal modu MEMORY: C `sqlite3MemJournalOpen` ile günlüğü bellekte tutar (kayıtlar gerçek bir `jfd` içinde); port günlük dosyası açmaz,
   kayıtlar `tx_preimages`'ta. Dosya sistemi/VFS'ten gözlenemez; `journal_file` hâlâ `None` olduğundan `sqlite3JournalIsInMemory(jfd)` kararları
   (pager.c:1447, 1570, 2140, 2170) port'ta ayrı koşullarla (`journal_mode==Memory`) verilir.
2. Sub-journal: yazma yolu C'nin yerinde (`subjournalPage`), ama kayıtlar geri okunmuyor (rollback `saved_pages` görüntülerinden). C'de
   playback `sjfd`'den okur (pager.c:3578); bellek tüketimi C'den fazla (görüntüler hem `saved_pages`'te hem sjfd'de).
3. `SQLITE_CONFIG_STMTJRNL_SPILL`: `memjournal::set_stmt_spill` var, Tcl/CLI/C-API yolu yok (test paketi kullanmıyor: `grep STMTJRNL sqlite/test sqlite/src/test*.c` boş).
4. savepoint4 kalan farkı b-tree katmanında (yukarıdaki "Y-46 savepoint4" 3. madde): UPDATE sırasında yaprak 7'ye hücre eklerken port taşma
   (`nOverflow=1`, `nFree=115`) üretip `balance`'a gidiyor, C aynı noktada taşma üretmiyor (C ilk taşmayı yaprak 13'te veriyor). Büyük olasılıkla
   `insertCell`/`allocateSpace` (defragment ile yer açma) ya da `OP_Insert`'ün aynı boyutlu hücreyi yerinde yazma kararı (btreeOverwriteCell /
   `sqlite3BtreeInsert` btree.c:~9200) farkı. Kanıt: `ref-p/s3/b27.c` (C `balance` girişleri) ve `b27.r` (port), `e27.c` ve `e27c.r` (S/J olayları).
5. pager1-44.3 (`max_page_count` ROLLBACK'te yukarı ayarlanmıyor, 2022-03-01 forum gönderisi): d27 taban çizgisinde zaten düşüyor; pager.c
   `pager_end_transaction`/`sqlite3PagerRollback` ile `mxPgno` düzeltmesi port'ta yok (bu turda dokunulmadı).

## 16. tur: ek kanıt (savepoint4 b-tree farkı)

gdb (C, `ref-p/s3/gdbi`): delay 27 koşusunda C'de 7. sayfaya yalnız iki `dropCell` olur (nFree 9 -> 363, nCell 4 -> 3) ve 7. sayfada hiç
taşma/balance yok; port aynı noktada 7. sayfaya `balance` girişi `free=115 ovf=1` yapıyor (hücre eklemesi taşıyor). Yani UPDATE'in
yerine koyduğu hücrenin 7. yaprağa sığması C'de farklı karar veriyor (hücre boyu ya da nFree). Sonraki adım: C'de `sqlite3BtreeInsert`
(btree.c ~9230-9330) girişinde `szNew`, `pPage->nFree`, `loc` ve port'taki `Btree::insert`/`replace` yolunda aynı değerleri yazdırıp ilk
ayrılan satırı bulmak. Bu pager değil, `btree-esit` dalının b-tree işi.

## 16. tur: doğrulama sonucu

- Commit'ler: b89f39a0 (Y-47), 5e4cbf8c (SIZE_HINT), 3d7adb17 (savepoint4: pagerWriteLargeSector Lookup/Unref + sjfd), docs commit'leri.
- Tcl: ref-p7-a1 (311 dosya) + ref-p7-q1 (18) koord-m12/d27'ye karşı gerileme yok; ref-p7-f1 (A+C listesi) ~401 dosyada
  tamamlanmadan durduruldu (ioerr/backup_ioerr çok yavaş): yalnız fts3fault3 farklı (46 -> 48, iyileşme).
- cargo test --workspace (ref-p/cargo-final.log): 63 başarısız ad, d27/koord-m12 listesinin altkümesi (yeni ad yok).
  Not: `-p sqliters-core --lib` tek başına koşulunca h5/h4 testlerinden 3'ü düşüyor (savepoint_rollbacks_follow_the_sub_journal_of_c,
  rtree_five_dimensions_savepoints_4096, fts5_flush_before_statement_savepoint_survives_rollback); tam koşuda düşmüyorlar,
  nedeni (ortam mı sub-journal mı) ayrılmadı: sonraki ajan bakmalı.
- CLI betikleri (ref-p7-sql1) ve savepoint4 son sayımı (h4/h5) bu turda sonuçlanmadı.

# 17. tur (R36 doğrulaması, sub-journal okuma yolu, Y-45)

Ajan: `btree-esit`, worktree `/home/hakan/github/sqliters-y13`; betikler `scratchpad/ref-p/` (alt dizin `y45/`). Koşu etiketleri `ref-p8-*`.

## 1a. `-p sqliters-core --lib` tek başına düşen 3 test: neden

Neden Cargo feature birleşmesi, R36'nın commit'leri değil. `cargo test -p sqliters-core --lib` yalnız çekirdeğin
varsayılan feature'larıyla derler: `fts5` ve `rtree` kapalı olduğundan 109 test düşer (üçü bunlardan: fts5/rtree kullanan
`savepoint_rollbacks_follow_the_sub_journal_of_c`, `rtree_five_dimensions_savepoints_4096`,
`fts5_flush_before_statement_savepoint_survives_rollback`; "0 bytes (Rust) vs 24576 bytes (C)" = tablo hiç oluşmadı). `--workspace`
koşusunda diğer paketler feature'ları açar (birleşme), testler geçer. `--features fts5,rtree` ile tek başına: 340 geçti, 5 düştü
(`fts5_rebuild_delete_all_external_content_512`, üç `main_*_one_shot_prepare_lifecycle`, `file_without_rowid_update_and_replace_in_place_512`);
aynı 5, R36'dan önceki taban (67f14ef0, `b89f39a0^`) ile de düşüyor: R36 kaynaklı değil (kalan feature'lar workspace
koşusunda açılıyor, ilk dördü d27 listesinde). Düzeltilecek kod yok; tek paket koşusu için `--features fts5,rtree` kullanılır.

## 2. Sub-journal okuma yolu (commit 58b37edc)

C karar tablosu (pager.c):

| C yeri | karar | port |
|---|---|---|
| 3485-3591 `pagerPlaybackSavepoint` | önce ana günlükte `iOffset`ten sona, sonra `sjfd`de `iSubRec..nSubRec` kayıtları; `pDone` ile her sayfa bir kez; `pgno>dbSize(nOrig)` atlanır | `apply_subsavepoint_undo`: ana günlük kısmı `tx_journal_end` (kayıt sonu >= `journal_off`+kayıt boyu) sırasıyla; sub-journal kısmı `sjfd.read_at` ile kayıt kayıt, `done` kümesi |
| 3527 `pSavepoint && !pagerUseWal` | WAL'de ana günlük kısmı yok | `if !wal` |
| 3571-3578 | `pSavepoint` NULL (işlem savepoint'i) ise sub-journal okunmaz | `is_tx_slot` (`index < transaction_savepoint`) |
| 7160 `pagerUseWal \|\| isOpen(jfd)` | `journal_mode=OFF`'ta jfd açılmaz: playback yok, `dbSize` kalır | `skip_playback` artık her OFF'ta (önceden yalnız özel geçici + OFF) |
| 4629-4664 `subjournalPage` | OFF'ta kayıt yazılmaz ama `nSubRec++` ve `addToSavepointBitvecs` olur | `subjournal_write` OFF'ta döner, `subjournal_note` sayacı artırır, kümeler güncellenir (zaten böyleydi) |
| 4658-4661 `addToSavepointBitvecs` | bit TÜM savepoint'lerde atılır | `pager_write`/`subjournal_page_if_required`/NOCONTENT: tüm slotlara `saved_pages.insert` |
| 7136-7139 | bırakılan savepoint'in `pInSavepoint`i yok edilir (üst savepoint zaten tüm bitleri taşır) | `release_subsavepoint` birleştirme yapmıyor, yalnız atıyor |

Kaldırılan ikinci kopya: `SubsavepointSlot.saved_pages` artık `FastPgnoMap<()>` (yalnız küme), `saved_seq` ve "iç görüntüleri üst slota katla"
mantığı silindi (C'de sjfd kayıtları rollback'te kısaltılmaz, iç savepoint kayıtları `iSubRec` arkasında kalır ve sonraki rollback'te
yeniden oynatılır; bu kendiliğinden C'nin davranışı). Ana günlük görüntüsü hâlâ `tx_preimages`'ten (Kapsam bulgusu 1).
`journal_mode=OFF` + ROLLBACK TO artık sayfaları geri yüklemiyor (C: jfd kapalı; savepoint-13.4 yalnız tam ROLLBACK'i dener).

## 3. journal_mode=MEMORY: yapılmadı, neden

`tx_preimages` (+ `tx_journal_end`) okuyucuları: (a) canlı rollback `rollback_internal` (lib.rs ~7033-7101: sayfaları db dosyasına yazar,
`tx_journal_end > journal_hdr` ile senkron sınırı denetler, önbellekteki sayfalara görüntüyü kopyalar), (b) savepoint playback ana günlük
kısmı (yukarıdaki), (c) `pending_byte_copy.early_truncate` yazımı (~6395), (d) pager birim testleri (10131-10208). C'de üçü de `jfd`den
`pager_playback_one_page` ile okur (jfd: dosya ya da `sqlite3MemJournalOpen`). Port'ta kayıt okuma kodu yalnız sıcak-günlük yolunda
(`replay_hot_journal_sections`, dosya yoluna ve kilitlere bağlı) var; canlı rollback onu kullanmıyor. `tx_preimages`'ı kaldırmak =
canlı rollback'i (senkron sınırı, `db_file_modified`, sayfa 1 `dbFileVers`, bellek veritabanı, özel geçici, backup yayınları) bu ortak
`pager_playback`a taşımak: ayrı, büyük bir iş (bkz. Kapsam bulgusu 1); bu turda başlatılmadı.

## 4. Y-45 / Y-14 backup.c sayfa boyutu değişimi (commit 9784bdbd)

Bulgu: fark `backup.c` yolunda değil, vacuum.c:286-287 ve `sqlite3PagerSetPagesize`te. C `sqlite3BtreeSetPageSize(pTemp, pMain sayfa boyutu)` ve
sonra `(nextPagesize)` olmak üzere iki çağrı yapar; her `sqlite3PcacheSetPageSize` yeni önbelleği ESKİ sayfa boyutuyla
`numberOfCachePages` hesabıyla boyutlandırır (pcache.c, `sqlite3GlobalConfig.pcache2.xCachesize(pNew, numberOfCachePages(pCache))`, sonra
`szPage = szPage`). Port tek çağrı yapıyor ve önbelleği tembel (`pcache_sync_page_size`, ilk fetch'te) eşliyordu: geçici veritabanının
önbelleği yanlış sayfa boyutuyla hesaplanıp C'deki taşmalar olmuyordu. Ölçüm (testvfs, `ref-p/y45/t2.test`: 2048'lik veritabanı,
600 satır, `btree_set_cache_size 10`, `PRAGMA page_size=512; VACUUM`):

| | C | port önce | port sonra |
|---|---|---|---|
| anon (geçici dosya) yazma | 1275 | 0 | 1275 |
| test.db yazma | 321 | 319 | 321 |
| test.db-journal yazma / sync | 614 / 2 | 614 / 2 | 614 / 2 |

`PRAGMA cache_size=10; page_size=512; VACUUM`: sync 52/52, anon 1397/1397, test.db 321/321 (önce 319). Kalan: tek bir geçici sayfanın
(176128) yazılma yeri 940 satır geç (C 342. satır, port 1282); 4096'ya büyütmede (`cache_size=10`) C 194 test.db yazması, port 195 ve
bir anon yazma yeri farklı (`ref-p/y45/c|r` karşılaştırmaları). Çökme VFS'li 48/46 senaryosu bu ağaçta yeniden üretilemedi
(testvfs ile sync sayıları eşit); `backup_write_page`/`backup_finalize` yeniden yazımı gerekmedi, ama `backup_finalize` hâlâ kaynak sayfaları
bellekte birleştiriyor (kapsam bulgusu 2).

## 5. R36'dan kalan gerileme: savepoint4 zaman aşımı (commit e17130a6)

R36'nın 3d7adb17'si savepoint4'ü (d27/koord-m13: 3566 geçti, 195 sn) 1500 sn zaman aşımına düşürüyordu (ref-p8-a1/f1/b2/sv4: `timeout`);
R36 bunu görmemişti (`ref-p7-q1` 3d7adb17 öncesi). Neden: alt sürecin sub-journal'ı artık 64 KB'ı aşınca gerçek geçici dosyaya taşıyor;
`sqliters-vfs` `open_internal` adsız geçici dosyada O_TMPFILE'ı yalnız `TEMP_JOURNAL|TRANSIENT_DB` bayraklarında deniyordu (C: `!zName`
dalı, os_unix.c:6649-6669, her dosya türü için). SUBJOURNAL adlandırılmış `etilqs_*` yedeğine düşüyor; çökme VFS testlerinde her çocuk
süreç PRNG'yi aynı tohumla başlatır, çökmüş çocukların bıraktığı dosyalar (`/var/tmp` 146, `/tmp` 683 adet `etilqs_*` birikmişti) aynı adlarla
çakışır, `unixGetTempname` 11 denemeden sonra "SQL logic error" döner (C ile aynı sınır), her çocuk hata ile çıkar, test döngüsü bitmez.
Düzeltme: bayrak koşulu kaldırıldı (`READWRITE|CREATE|EXCLUSIVE|DELETEONCLOSE` + ad yok). savepoint4 tek başına 123 sn, 3440/3440 (C 3402).
**Kapsam bulgusu 6 (aşağıda): adlandırılmış geçici dosya yedeği** hâlâ C'den ayrılıyor (C unlink'i açıştan hemen sonra yapar,
os_unix.c:6769; port kapanışta siler); O_TMPFILE desteklenmeyen dosya sistemlerinde çökme sonrası sızıntı olur.

## 17. tur: doğrulama sonuçları

- `cargo test --workspace` (ref-p/cargo18.log, son kod): 64 başarısız ad; koord-m13 listesine göre yeni ad yalnız
  `c_align_h2_tests::file_without_rowid_update_and_replace_in_place_512`: tabanda (73391132, R36 birleşimi) da düşüyor (2/2 koşuda), tek başına geçiyor,
  `--workspace --lib` ve çok iş parçacıklı koşuda düşüyor, `--test-threads=1`'de geçiyor: sıraya/zamanlamaya bağlı, önceden var olan kararsızlık, bu turun işi değil.
  `tests/phase1_pager_journal_modes.rs` OFF + ROLLBACK TO beklentisi C'ye (pager.c:7160) çevrildi (f75cf243).
- Tcl: ref-p8-g1 (1033 dosya, son ikili), koord-m13'e göre yalnız sayı farkları, geçen/düşen dosya yok: interrupt 3087->3090 (C 3098), mmapfault 26->33 (C 200),
  pagerfault 2819->2816 (C 31079), savepoint4 3566->3440 (C 3402), tempfault 2007->2006 (C 16312), walfault eşit. ioerr3 171->165 = C (165).
  ref-p8-s2 (ioerr*, backup_ioerr): ioerr*, ioerr2..6 eşit; backup_ioerr zaman aşımı yerine bitti: fail 59503/69421 (C 81376 geçti), 9918 alt test düşüyor
  (`backup_ioerr-2.x.y`), ilk kez ölçülebildi: sonraki tur incelemeli.
- CLI betikleri (ref-p8-sql2): koord-m13-sql ile özdeş (27 betik).
- Koşturulmadı: ioerr/backup_ioerr dışında listF'in dışındaki ~200 dosya (listB'nin tamamı), `d<N>` tam denetimi.

## Kapsam bulguları (17. tur)

1. (tekrar) Ana günlük görüntüleri `tx_preimages`'ta: canlı rollback, savepoint playback ana günlük kısmı ve backup erken kesme yazımı bu haritadan okuyor; C'de `jfd`den
   `pager_playback_one_page` ile. Kaldırmak için canlı rollback ortak bir `pager_playback`a taşınmalı (bkz. 3. bölüm).
2. `backup_finalize` farklı sayfa boyutunda kaynak sayfaları bellekte (`backup_raw_staging`) birleştiriyor; C `backupOnePage`'de hedef sayfaları tek tek yazar. Y-45'in sayısal
   hedefi (sync) bu ağaçta zaten eşit çıktı, ama yapı C'nin yolu değil.
3. `pagerWriteLargeSector`, `sqlite3_stmtjrnl_spill` yapılandırması test paketince kullanılmıyor (R36 bulgusu 3).
4. Y-45 kalan: 4096'ya büyütmede (`cache_size=10`, VACUUM) test.db yazma 195/194 ve bir anon yazma yeri; 512'ye küçültmede tek anon sayfa (176128) yeri.
5. `file_without_rowid_update_and_replace_in_place_512` sıraya bağlı kararsız (yukarıda).
6. Adlandırılmış geçici dosya yedeği (yukarıda), `/tmp` ve `/var/tmp`'de eski `etilqs_*` sızıntıları (kullanıcı ortamı, silinmedi).
7. backup_ioerr: 9918 düşen alt test (bkz. doğrulama).

# 18. tur (Y-55 unlink at open, Y-54 backup_ioerr, Y-51 yük altında bayt farkı, Y-56 planı)

Worktree `/home/hakan/github/sqliters-y13`, dal `btree-esit`, taban 37d814cd. Ham sonuçlar: `ref-p/` altında (scratch), etiketler `ref-p9-a` (list18, 111 dosya), `ref-p9-b` (backup*.test), `ref-p/cargo-p9.log`.

## Y-55: DELETEONCLOSE dosyası açıştan hemen sonra silinir (commit 60a50807)
C (os_unix.c:6759-6770) `isDelete` için `osUnlink(zName)` yapar ve `zPath` boş kalır (taşınma denetimi, WAL-shm yok). Port yalnız O_TMPFILE'ın yedek adını siliyordu
(`linked = !has_unnamed_inode && (!anonymous_temp || remove_file().is_err())`); şimdi `delete_on_close` olan her unix açılışı siler (`crates/sqliters-vfs/src/lib.rs`, `linked`).
Silme başarısızsa kapanışta silme korunur (C sonucu yok sayar). Adla yeniden açan yer: port'ta yok (temp dosya adı yalnız açıştaki `target_path`; `has_moved`/`supports_wal_shm`
`path` yoksa C gibi false). Doğrulama: list18 (111 dosya), koord-r38'e göre özdeş sayılar (savepoint4, crash*, pager*, vacuum*, temp* dahil).

## Y-54: backup_ioerr (commit: aşağıdaki "Commit'ler")
İki neden, ikisi de port'un araç/ön katmanında, C kararı doğru yerde değildi:
1. `crates/sqliters-tcltest/src/harness.rs` `dispatch_backup_method`: `step` başarısızlığında hedef bağlantının hata durumunu (`set_db_error`) yazıyordu ve dönüş kodunu
   bağlantının `errMask`ıyla maskeliyordu. C (test_backup.c `backupTestCmd`) hedefe dokunmaz: yalnız `sqlite3_backup_finish` hedefe `sqlite3Error(p->pDestDb, rc)` yazar
   (backup.c:641) ve ikisi de `p->rc`yi maskesiz döndürür. Düzeltildi (`step`: hata durumu değişmez, ad `extended_code`dan; `finish`: ad maskesiz). 2.x.2/2.x.4 buradan.
2. `crates/sqliters-core/src/backup.rs` ilk adımda `pager.set_page_size(src_ps)` çağırıyor ve `Pager::set_page_size` dosya başlığını okumak için `begin_read` (ACCESS/READ/FSTAT)
   yapıyordu (`header_probe`); sonucu `let _ =` ile yutuluyordu. C'de `setDestPgsz` → `sqlite3PagerSetPagesize` OPEN durumunda G/Ç yapmaz (pager.c: `eState>PAGER_OPEN`
   koşulu), yani C'nin enjekte G/Ç hatası sayacına girmez ve hata yutulmaz. Yeni `Pager::set_page_size_without_probe` (backup.rs yalnız onu çağırır); G/Ç hata dizisi
   (iError 1..12) C ile aynı: ACCESS, READ, ACCESS, FSTAT, ACCESS, READ, ACCESS, FSTAT, WRITE, READ, ?, WRITE. 2.5.x..2.8.x buradan (hata yutuluyordu: step OK dönüyordu).
Kayıtlı yan etki: hedef boş olmayan dosyada sayfa boyutu `begin_exclusive`'in başlık okumasıyla belirlenir, backup*.test hepsi koşuldu (aşağıda).

## Y-51: neden (commit 7db5a95d)
`session::tests::xoutput_may_call_the_session` `set_session_options(true,true)` ile **süreç genelinde** `ENABLE_PREUPDATE_HOOK`/`ENABLE_SESSION` derleme seçeneğini açıyordu ve
geri almıyordu; `sqliters-core --lib` testleri çok iş parçacıklı koşunca açık seçenekle çalışan `file_without_rowid_update_and_replace_in_place_512` farklı bayt yazıyordu.
Rust doğru: C testfixture'ı (ENABLE_PREUPDATE_HOOK ile derli) bu betik için tam olarak Rust'ın açık seçenekle yazdığı baytları yazıyor (`cmp` eşit), `sqlite3_ext`/cbin kabuğu
(seçeneksiz) beklenen baytları yazıyor. Sadece `--list` süzgeciyle ikili arama: `session::tests::xoutput_may_call_the_session` + h2 testi = her seferinde düşüyor.
Çözüm: `c_reference_tests::COMPILE_OPTIONS` RwLock; C dosya karşılaştırmaları (8 yardımcı) paylaşımlı, seçenekleri açan test `SessionOptionsOn` ile özel kilit + geri yükleme.
Kapsam bulgusu: preupdate-hook açıkken değişen kod üretimi/bayt farkı C'de gerçek (test paketinde testfixture ile aynı); karşılaştıran başka test yok.
Bilinen ayrı: `-p sqliters-core --lib` tek başına her koşuda düşen 3 test (`main_check_pragma_decimal/numeric_limit...`, `main_integrity_check_has_c_one_shot_prepare_lifecycle`), önceki turlarda da (1a).

## Y-56: canlı geri alma `jfd`'den: YAPILMADI, plan ve kapalı envanter
Neden yapılmadı: değişiklik pager'in rollback, savepoint, backup ve memdb yollarının hepsine dokunuyor; Y-54/Y-55/Y-51 sonrası bağlam bütçesi yetmedi. Yapılacak iş:
**Okuyucular (tamamı, `crates/sqliters-pager/src/lib.rs`, 18. tur başı numaraları):**
- `rollback_internal` ~7020-7100: `tx_preimages.keys()` + `tx_journal_end[pgno]` ile sıralama (7031), senkron sınırı `tx_journal_end[pgno] > journal_hdr` (7038), `db_file.write_at(orig_data)` (7044),
  sayfa 1 `db_file_vers` (7077), önbelleğe kopya (7084) ve `publish_backup_page` (7054). C karşılığı: `pager_playback` → `readJournalHdr` + döngü `pager_playback_one_page` (pager.c, `isSynced`,
  `pDone` Bitvec, `cksum`, `pPager->dbFileVers` güncellemesi `pgno==1`, `sqlite3BackupUpdate`, `pPg` varsa `memcpy` + `sqlite3PcacheMakeClean`/`pPager->xReiniter`).
- `pagerPlaybackSavepoint` karşılığı ~7545-7630: ana günlük kısmı `tx_journal_end` + `tx_preimages` (7560, 7613); C `jfd`'yi `sp.journal_off`'tan `journal_off`'a kadar sırayla okur.
- `pending_byte_copy.early_truncate` yazımı ~6383: sayfaları `tx_preimages.get` ile okur; C'de bu sayfalar `sqlite3PagerWrite` ile yazılabilir yapılmış (kirli) ve `CommitPhaseOne` geri yazar.
- Birim testleri ~10108-10109 ve 10185 (`tx_journal_end`) ve 10131-10208.
**Yazıcılar/temizleyiciler:** ekleme 5130 (`mark_single_page_writable`), `tx_journal_end.insert` 7992 (`append_journal_page`), temizleme 4588/4592, 6077, 6617, 6800, 6921, 7206, 7873.
**Önkoşul: günlük her yerde bir `jfd` olmalı.** Bugün `journal_file` yalnız NamedDisk dosyası ve PrivateTemporary `memjournal::journal_open` (4696-4716) için var; `JournalMode::Memory` (4663-4672) ve
`DatabaseKind::Memory` (MEMDB) için yok, kayıtlar hiç yazılmıyor (yalnız `journal_off` ilerliyor, 7968 notu). C: `journal_mode=MEMORY` → `sqlite3MemJournalOpen(pPager->jfd)`
(pager.c pager_open_journal), `memDb` için günlük de `jfd` (MEMDB sayfa kopyalarını geri almak için) açılır; `memjournal.rs::mem_journal_open()` (satır 105) hazır.
**Adımlar (her biri ayrı commit, aralarda tüm pager/savepoint/vacuum/backup/ioerr/crash dosyaları):**
1. `JournalMode::Memory` ve MEMDB için `journal_file = Some(mem_journal_open())`, `append_journal_page` kayıtları yazsın (artık `tx_preimages`la iki yerde: geçici). Kayıt biçimi/sağlama toplamı diskle aynı.
2. `pager_playback_one_page(offset, &mut pDone, isSavepoint, ...)`'ın port'u (readJournalHdr sonrası yalnız kayıt okuma): kayıt okur, cksum doğrular, `pDone`, `isSynced = no_sync || off <= journal_hdr`,
   `pgno==1` → `db_file_vers`, `db` dosyasına yazım (senkron + `!isSavepoint`...), `pcache` sayfasına `memcpy`, `sqlite3BackupUpdate` (= `publish_backup_page`). `replay_hot_journal_sections`'ın kayıt
   döngüsüyle ortaklaştır (şu an ayrı kod).
3. Savepoint ana günlük kısmını bu fonksiyona taşı (sıralı tarama `sp.journal_off..journal_off`), `tx_journal_end` kullanımını kaldır.
4. Canlı rollback'i `pager_playback`'e taşı (`end_playback` sonrası: dbSize, `pager_truncate`, `sync_db_after_playback`); `restore_pgnos` sıralaması ve senkron sınırı gider.
5. `early_truncate` yazımını kirli sayfa yoluna çevir (`sqlite3PagerWrite` ile kirli, `CommitPhaseOne` yazar), `tx_preimages` ve `tx_journal_end` alanlarını sil, birim testlerini jfd üzerinden yeniden yaz.
Risk noktaları (R38 analizi): senkron sınırı (`ioerr*`, `crash*`, `pagerfault*`), `db_file_modified`, sayfa 1 `dbFileVers` (değişim sayacı → backup/`PRAGMA data_version`), özel geçici veritabanı (`clear_writable`),
memdb (`journal_mode=OFF` benzeri yol 7120+), backup yayınları (`backup_publications`). Tam doğrulama: listF + backup_ioerr (23 dk) + cargo pager birim testleri.

## 18. tur: doğrulama ve kapsam bulguları
- Tcl: ref-p9-a (list18, 111) ve ref-p9-f (listF, 1040 dosya, son ikili bin-p9c) koord-r38'e göre sayı farkı yok; tek fark backup_ioerr (listF'te 1500 sn zaman aşımı, ayrı koşuldu).
  ref-p9-io (son ikili, TIMEOUT=3000): backup_ioerr **68505/68505 geçti** (önce 59503/69421). backup*.test (ref-p9-c) tabanla eşit (backup.test'in 4 eski düşüşü hariç).
- CLI betikleri (ref-p9-sql): koord-r38-sql ile özdeş. cargo test --workspace (cargo-p9.log): tabana göre yeni ad yalnız `test_database_kind_named_private_temporary_and_memory_lifecycle`
  (temp dosya açıkken var sanıyordu; C açıştan sonra siler; test C'ye çevrildi, 741a61ad); yeni gerileme yok, geçen/düşen eski ad farkı yok.
- Kapsam bulgusu: backup_ioerr C'de 81376 alt test, port'ta 68505 (hepsi geçiyor): iError döngüsü `sqlite_io_error_pending<=0` ile bitiyor, yani port daha az G/Ç işlemi yapıyor
  (G/Ç işlem sayısı C'den az). İlk 12 iError dizisi C ile aynı; sonraki farkın yeri belirlenmedi (sonraki tur: iError>12 için C ve port işlem dizisi izi).
- Koşturulmadı: listF dışındaki ~200 dosya, d<N> tam denetimi, Y-56.

# 19. tur (trunk 40ef503 / 2da5f51, Y-57, Y-56 kısmen)

Worktree `/home/hakan/github/sqliters-y13`, dal `btree-esit`, taban ff882549. Ham sonuçlar `ref-p/` (scratch); etiketler `ref-p10-*` (`target/c-ref-runs/` altında).

## 1. Trunk 40ef503 (`.recover` ASCII olmayan tanımlayıcılar)
C: sqlite3recover.c:1288 ve 1354 `(unsigned char)zSql[n-1]<=' '`. Port (`misc_ext/recover.rs`) baytları `u8` ile karşılaştırıyor (`bytes[n-1] <= b' '`), yani `unsigned char`: davranış zaten C'dir.
`misc001.sql` testcase 415 (café/bé) C ile aynı çıktıyı veriyor. Yalnız yorum eklendi. `misc001.sql` 41 testin 2'si düşüyor (C 0): testcase 420 ve 610, ikisi de bu turdan önceki farklar
(koord-r41-sql'de misc001 "40 tests run with 2 errors"): 420 = "malformed database schema (...) - incomplete input" metni C'de "- incomplete input" olmadan; 610 = `generate_series(0,32,5) ORDER BY rowid DESC LIMIT 3` (modul-sql ajanının alanı).

## 2. Trunk 2da5f51 (OP_Column): gözlemlenebilir değişiklik YOK
Fark (vdbe.c 3208-3400): (a) başlık döngüsü `while(i<=p2 && zHdr<zEndHdr)` iki koşulu ayrı denetliyor (`if(zHdr>=zEndHdr) break; } while(i<=p2)`), aynı çıkış koşulu; (b) `t` önceden iki dalda atanıyordu
(`else{t=0}` ve `else{t=pC->aType[p2]}`), şimdi her zaman `t=pC->aType[p2]`: `t` yalnız nHdrParsed>p2 iken kullanılır ve o zaman döngü i==p2+1'de bitmiştir, yani son ayrıştırılan tür aType[p2]'dir; eski `t=0`
yolu `nHdrParsed<=p2` ile null/varsayılan dalına giderdi ve `t` okunmazdı; (c) `aOffset += p2` ve `char *z` yerel değişkeni: yalnız kod boyutu/hız. Bozuk kayıt (SQLITE_CORRUPT) denetimleri, ilerleme sayacı, sonuç ve hata yolları değişmedi. Port'ta karşılığı gerekmez.

## 3. Y-57 (commit: aşağıda)
`Pager::set_page_size`'ın OPEN'daki başlık yoklaması (`begin_read`) kaldırıldı; `set_page_size_without_probe` silindi, backup.rs `set_page_size`'ı çağırıyor. C: `sqlite3PagerSetPagesize` (pager.c:3850-3899) OPEN'da G/Ç yapmaz (`eState>PAGER_OPEN` koşulu, 3872);
sayfa boyutunun sabitliği C'de `sqlite3BtreeOpen`'ın kilitsiz başlık okumasında (BTS_PAGESIZE_FIXED) ve `lockBtree`'de verilir; port'ta aynı yerler `read_btree_header_at_open` ve `begin_read_under_shared_lock` (zaten vardı).
`PRAGMA page_size` yolu (`set_pragma_page_size`) yoklamasızdı; `set_page_size`'ı yalnız vacuum.rs (temp b-tree) ve backup.rs çağırıyor.
Doğrulama: `PRAGMA page_size` mevcut, boş (`: > z.db`), WAL, :memory:, ATTACH, temp, vacuum, vacuum into, .backup senaryoları C ile satır satır aynı (ps/t.sh, ps/t2.sh; rastgele bloblu dosya hariç bayt eşit).

## 4. Y-56: adım 1, 2+4 (canlı geri alma), 3 (savepoint ana günlük kısmı) YAPILDI; adım 5 (early_truncate, `tx_preimages`) KALDI
**Adım 1 (pager.c:5942-5944 `pager_open_journal`: `if(!isOpen(jfd) && journalMode==MEMORY) sqlite3MemJournalOpen(jfd)`):** `ensure_journal_started` Memory kolu `journal_file = Some(memjournal::mem_journal_open())`
açıyor (memdb dahil: DatabaseKind::Memory hep Memory kipinde). Kayıtlar (`append_journal_page`) artık gerçekten `jfd`ye yazılıyor; `finalize_journal_after_tx` Memory/Off kolu zaten kapatıyordu.
**Adım 2+4 (`playback_live_main_journal` / `playback_live_sections`, lib.rs):** `pager_playback` (pager.c:2862-3013) + `pager_playback_one_page` (2355-2520) portu, `jfd`den okur:
`sqlite3OsFileSize(jfd)`; `readJournalHdr` (1635-1700: son başlığın (`off == journalHdr`) sihirli baytı denetlenmez, ilk başlıktan sektör boyutu, `off+HDR_SZ>szJ` DONE);
`nRec==0xffffffff` ya da son başlıkta `nRec==0` ise `(szJ-journalOff)/JOURNAL_PG_SZ`; kayıt: `pgno==0 || pgno==PAGER_SJ_PGNO` DONE (eskisi kilit-bayt sayfasını `continue` ile atlıyordu), `pgno>dbSize` atla,
sağlama toplamı (başlıktaki cksumInit) uyuşmazsa DONE, `isSynced = noSync || offset<=journalHdr`, dosyaya yaz + `sqlite3BackupUpdate` (= `publish_backup_page`), sayfa 1 için `dbFileVers`, önbellekteki sayfaya kopya.
`pDone` yok (savepoint olmayan geri almada NULL). Eski `restore_pgnos` sıralaması/`tx_journal_end` ve `tx_preimages.drain()` ile önbellek geri yükleme kalktı; tek geçiş (G/Ç sırası C'ninki: günlük okuması ile db yazması iç içe).
Yan etki: canlı geri alma artık C gibi `jfd` için `FileSize` ve okumalar yapar (G/Ç hata enjeksiyon sayacına girer).
**Adım 3 (`read_savepoint_main_records`):** `pagerPlaybackSavepoint` (3520-3560) ana günlük kısmı: `iOffset`'ten `iHdrOffset`'e (yoksa `szJ=journalOff`), sonra sonraki bölümlerin başlıkları;
yeni alan `SubsavepointSlot.hdr_offset` = `PagerSavepoint.iHdrOffset` (pager.c:424-434), `write_journal_hdr`te 0 olanlara `journalOff` yazılır (1509-1514). `tx_journal_end` alanı silindi; birim testleri
(`spill_rollback_writes_only_synced_journal_records...`, journal-record testi) `journal_off` anlık görüntüleriyle yeniden yazıldı.
**Adım 5 yapılmadı:** `tx_preimages` alanı hâlâ yalnız `early_truncate` (backup, `pgsz_src<pgsz_dest`, lib.rs ~6372) için dolduruluyor ve okunuyor. Neden: `stage_backup_raw_copy` (lib.rs ~5875) o sayfaları
`cache_drop` ile önbellekten atıyor, `pager_write_pagelist` imajın ötesindekileri yazmıyor; C'de bu sayfalar `sqlite3PagerWrite` ile kirli kalır ve `CommitPhaseOne` geri yazar. Yapılacak: bu sayfaları atmak yerine kirli bırakıp
`pager_write_pagelist`te "imajın ötesi ama `pending_byte_copy.early_truncate`" için yazdırmak (C: backup.c:512-522, pager.c pager_write_pagelist `pgno<=dbSize` koşulu `dbSize` hâlâ eski). Günlükten okumak G/Ç sayacını C'den ayırır (C okumaz).
Sonra `tx_preimages` alanı, ekleme (lib.rs ~5119) ve bütün `clear()`ler silinir.

## 19. tur: doğrulama ve kapsam bulguları
- Etiketler: `ref-p10-y57` (233 pager/journal/wal/savepoint/vacuum/backup/crash/ioerr/... dosyası, Y-57 ikilisi), `ref-p10-broad` (1195 dosya, son ikili `bin-y56b`), `ref-p10-io` (backup_ioerr, TIMEOUT=3000), `ref-p10-sql-final` (CLI betikleri).
- Tcl: y57 233 dosya koord-r41 ile özdeş. Son ikili 1195 dosya: koord-r41'e göre durum/alt test sayısı özdeş, yalnız iki dosyada alt test TOPLAMI C'ye yaklaştı: ioerr.test 10777 -> 10862 (C 10884, hepsi geçiyor; canlı geri alma artık `jfd`den okuyor, G/Ç işlemi sayısı C'ye yakın),
  misc7.test 1036 -> 1141 (C 1197; aynı 4 eski düşüş: misc7-1-misuse, -2, -3, -8). backup_ioerr 68505/68505 geçti (koord-r41 ile aynı). Çalıştırılmayanlar: fts3rnd, fuzz4, fuzz.test, speed2.
- İlk deneme ioerr-12.13.4/5 (13..15. yineleme) düştü: neden `allocate_raw_page`in `mark_page_writable` hatasında sayfa referansını bırakmamasıydı (C: btree.c:6847-6850 `releasePage`); önceden başarılı geri alma `set_state(Open)` ile sızan referansı siliyordu.
  Ayrı commit (f2ff3be2) ile düzeltildi. Aynı sınıf: port'ta başka "hata dönüşünde referans bırakan" yollar olabilir; geri alma artık hata verebildiği için görünür olurlar (ioerr*/*_ioerr ailesi temiz).
- CLI betikleri: koord-r41-sql ile özdeş (misc001.sql yalnız yeni testcase 415 eklendi, 41 test, aynı 2 eski hata: 420 ve 610).
- cargo test --workspace: 1675 geçti, 62 düştü; adlar d28-cargo-fails.txt ile özdeş (62). koord-r41'e göre tek yeni ad `tek_c_yolu_tests::secure_delete_zeroes_the_gap_of_a_rebuilt_page_as_c_does`: d28'de de düşüyor; test 0xccf1c7a3ea61b1a0 bekliyor, mevcut C kabuğu ve port aynı dosyayı yazıyor (FNV 0xf2dfc3b36a15c0bc, md5 10693245...): test sabiti bayat, C ref. değişimiyle ilgisiz (btree değişmedi) - koordinatör incelemeli.
- Rastgele savepoint/rollback betikleri (journal kipleri delete/truncate/persist/memory, synchronous 0-3, cache_size 3-100, sayfa 512-4096, :memory:): ~5000 betik C ile çıktı özdeş (fz/ scratch'te).
- Kapsam bulguları: (a) misc001.sql testcase 420: port "malformed database schema (...) - incomplete input" yazıyor, C "- incomplete input" eklemiyor (corruptSchema zExtra boş; port parse hatası metnini veriyor). (b) 610 generate_series ORDER BY rowid DESC LIMIT (modul-sql alanı).
- Adım 5 notu (C backup.c:512-522): `for iPg=nDestTruncate..nDstPage: sqlite3PagerGet+sqlite3PagerWrite` sonra `CommitPhaseOne(pDest,0,1)`; yani sayfalar kirli yapılıp pager_write_pagelist ile yazılır, günlükten okunmaz.

# 20. tur (Y-56 adım 5, misc001 420, ortak önbellek envanteri)

Worktree `/home/hakan/github/sqliters-y13`, dal `btree-esit`, taban e44da707. Ham sonuçlar `ref-s/` (scratch); etiketler `ref-s-*` (`target/c-ref-runs/` altında).

## 1. Y-56 adım 5 YAPILDI (`tx_preimages` silindi)
C: backup.c:512-522 (`pgszSrc<pgszDest`): `for iPg=nDestTruncate..nDstPage: sqlite3PagerGet + sqlite3PagerWrite`, sonra `sqlite3PagerCommitPhaseOne(pDestPager,0,1)`;
sayfalar kirli kalır, `pager_write_pagelist` (pager.c:4486-) `pPager->dbSize` hâlâ eski iken ascending sırayla yazar.
Port (`stage_backup_raw_copy`, pager lib.rs): imajın ötesindeki eski sayfalar (`n_dest_pages+1..=journal_upto`) artık `cache_drop` edilmiyor, `mark_page_writable` ile kirli bırakılıyor
(yalnız `pgsz_src >= pgsz_dest` iken atılırlar); `commit_phase_one`'daki `early_truncate` bloğu (günlük öncesi imajları `tx_preimages`'ten okuyup yazan) silindi: sayfalar
`pager_write_pagelist` ile (`pager.db_size` eski, `db_size.max(page_count)`) yazılıyor. `tx_preimages` alanı ve 9 `clear()` silindi; `append_journal_page` için çekilen tampon `sp_page_buf_pool`'a geri dönüyor.
G/Ç dizisi: önce yazılan 1..n_dest_pages sayfaları, sonra kuyruk sayfaları, aynı artan sırada (eski kod da öyleydi), ama artık günlükten imaj okumuyor; sayfalar C gibi `sqlite3PagerGet` (db okuma) + yazma.

## 2. misc001.sql testcase 420 YAPILDI
C: prepare.c:154-167 `sqlite3InitCallback`: `corruptSchema(pData, argv, sqlite3_errmsg(db))`; `sqlite3_errmsg` o satırın `sqlite3Prepare`'inin hatasıdır. C'nin ayrıştırıcısı `db->init.busy` ile çalışır ve ilk hatada durur
(tokenize.c:662 `if( pParse->rc!=SQLITE_OK ) break`): satırın SQL'i başka bir nesne adlandırıyorsa (`CREATE TABLE junk(`, satır adı `x*/...`), `sqlite3StartTable` içindeki `sqlite3CheckObjectName`
(build.c:1141) BOŞ iletiyi (`sqlite3ErrorMsg(pParse, "")`, "corruptSchema() will supply the error") üretir ve sözdizimi hatası ("incomplete input") hiç görülmez. gdb ile C CLI'da doğrulandı:
`corruptSchema(zExtra="")`. Port'ta eski yükleyici (`schema.rs`, iki yer) sözdizimi paketinin hata metnini kullanıyordu. Düzeltme: `sqliters_codegen::build_tab::sqlite3_init_row_error(sql, ty, name, tbl_name)`
(boş `Parse` + `init_parse`, yani C portunun kendi ayrıştırması) iletiyi verir; C'nin ayrıştırıcısı satırı hatasız kabul ederse eski metin yedek olarak kalır. Birim testi `build_tab::init_row_error_tests`.
`corrupt_schema_ddl_err` boş ek metni zaten atlıyor (prepare.c:51 `zExtra[0]`).
Doğrulama: writable_schema ile 11 değişken (table/index/view/trigger; junk/zz adları) C CLI ile bayt bayt aynı; 26 CLI betiği (`ref-s-sql1`) d28-sql ile özdeş, yalnız misc001 "2 hata"dan "1 hata"ya (testcase 610 kaldı, modul-sql alanı).
Not: iki yükleyici (eski `schema.rs` ve codegen `build_tab` `init_parse`) hâlâ yan yana; ilk yükleme eski olanla yapılıyor (Faz 1 kalıntısı). Metin farkları bu yüzden yeniden çıkabilir; kalıcı çözüm eski yükleyicinin kaldırılması.

## 3. Ortak önbellek: YALNIZ ENVANTER VE TASARIM (uygulama YAPILMADI, `shared_cache` yeteneği KAPALI)
`docs/tasarim/shared-cache.md` (commit: aşağıda): C'deki kapalı site listesi (btree.c, btmutex.c, main.c, prepare.c, build.c, vdbe.c, vdbeaux.c, vdbeblob.c, status.c, vtab.c, test*.c), her biri port karşılığı ya da YOK,
tasarım (BtShared/BtreeHandle ayrımı, `Mutex<Option<BtShared>>` "ödünç alma", tablo kilitleri, şema paylaşımı, imleçler) ve altı adımlık plan (D1-D6).
Neden uygulanmadı: D1 (bağlantıya özel durum `Btree`'den ayrılmadan hiçbir paylaşım doğru çalışamaz) pager/btree/core'u birlikte değiştiriyor; yarım bırakılırsa tek bağlantılı davranış bozulur.
Port'ta bugün hazır olanlar (yeniden yazmaya gerek yok): `OP_TableLock` üretimi (`cg/build.rs:93-96`, `cg/schema.rs:455-470`, `sqlite3TableLock` çağıranları ddl/fkey/insert/vtab'ta), `DbInfo.sharable` (yalnız debug'da true),
`SQLITE_ReadUncommit` bayrağı ve `PRAGMA read_uncommitted`, `SQLITE_OPEN_SHAREDCACHE/PRIVATECACHE` sabitleri, `core/uri.rs:216` `cache=` doğrulaması (bayrak düşürülüyor).
Ortak önbellek testleri (46 dosya, `grep shared_cache|sqlite3_enable_shared_cache|cache=shared|read_uncommitted`): backup5, attachmalloc, attach, dbstatus, enc3, e_uri, fts3shared, incrvacuum_ioerr, fts4merge4, incrblob2, ioerr4, ioerr5, notify1-3 (kapsam dışı),
mutex1, sharedA, mallocAll, pagerfault, shared, shared2-4, shared6-9, sharedB, sharedlock, shared_err, pager1, pager2, pragma3, pragma4, uri, thread001/002/004/005 (kapsam dışı), tkt3793, tkt3093, tkt-f7b4edec, tkt2854, vtab_shared, temptrigger, walshared.
Uygulayacak ajanın ilk işi: `docs/tasarim/shared-cache.md` D1; `harness.rs`'te yalnız `sqlite_options shared_cache` ve `sqlite3_enable_shared_cache`/`sqlite3_shared_cache_report` Tcl komutlarına dokunulmalı (öbür ajan `yetenek` dalıyla aynı dosyada).

## Kalan işler (öncelik sırasıyla)
1. Ortak önbellek D1-D6 (yukarıdaki belge). Büyük; ayrı bir ajan turu, kendi başına.
2. backup_ioerr alt test toplamı C 81376, port 68505 (19. tur kapsam bulgusu): iError>12 için işlem dizisi izi. Bu turda adım 5 sonrası toplam: aşağıdaki doğrulama bölümünde.
3. misc001.sql 610 (generate_series ORDER BY rowid DESC LIMIT): modul-sql alanı.
4. Eski yükleyici (`schema.rs`) ile codegen `init_parse` ikiliği: ileti farklarının asıl nedeni.

## 20. tur: doğrulama ve kapsam bulguları
- Son ikili `bin3` (HEAD 5c0c59a8 kodu), önceki `bin2` (misc001 düzeltmesinin ilk sürümü; yalnız schema.rs farkı, sonra daraltıldı), `bin-base` (adım 5 geri alınmış, kıyas için), `bin1` (adım 5 yalnız). Ham sonuçlar scratch `ref-s/`.
- Tcl `ref-s-t1` (72 dosya: backup*, ioerr*, savepoint*, pagerfault*, pager*, vacuum*, trans*, walcrash*, attach*, journal, crash... bin1): d28'e göre özdeş; farklar yalnız vacuum3 (aşağıda) ve ioerr.test 10777 -> 10862 (19. turdan; C 10884, hepsi geçiyor).
- Tcl `ref-s-broad` (1105 dosya, d28'in süresi <=8 sn ya da pager/btree/backup/wal/ioerr/savepoint/journal/vacuum/trans/attach/crash/incrv/memdb/lock/sync/cache/corrupt/dbstat/pragma/mmap/uri... aileleri <400 sn; bin2): d28 ile 1103 dosya özdeş, yalnız vacuum3 ve ioerr.test (yukarıdaki). Dışarıda: backup_ioerr (ayrı), fts3rnd, fts5aj, fuzz4, fuzz.test, speed2, d28'de 400 sn'den uzun aile dışı dosyalar.
- vacuum3.test 3010 -> 2970 alt test (hepsi geçiyor; C 5979, sapmalar.tsv `bellek-sayi` geçici kaydı). `bin-base` (adım 5 yok) ile aynı dosya 3010: fark adım 5'ten (`ref-s-v3base` / `ref-s-t1`).
  Neden (belirlenen kısım): VACUUM'un sayfa boyutu değiştiren yolu `stage_backup_raw_copy`'de `pgsz_src<pgsz_dest` dalına giriyor; imajın ötesindeki eski sayfalar artık önbellekte kirli kalıyor
  (C'de de `sqlite3PagerGet`+`sqlite3PagerWrite` ile önbellekte), önceden `cache_drop` edilip günlükten okunuyordu. Bütçeli ayırma noktası sayısı değişti; alt testlerin hiçbiri düşmüyor. Tanıma (`bellek-sayi`: iki tarafta da geçiyor, yalnız toplam farklı) uyuyor.
- backup_ioerr (TIMEOUT=3000, tek başına, `ref-s-bio`, bin2): 67605/67605 geçti (19. turdaki 68505'e göre 900 az; C 81376). `backup_ioerr` hedef sayfa boyutu <= kaynak (4096) olduğundan `pgsz_src<pgsz_dest` hiç çalışmıyor,
  adım 5 bu dosyayı etkileyemez; fark e44da707 birleştirmesindendir (tek-c-yolu cdec0fc9). Kanıt: `ref-s-biobase` (adım 5 geri alınmış ikili, bin-base) aşağıda.
- CLI betikleri (`ref-s-sql2`, bin3): d28-sql ile özdeş; misc001.sql yalnız "2 hata"dan "1 hata"ya (420 kapandı; 610 kaldı).
- cargo test --workspace --no-fail-fast -j 4 (`cargo-s2.log`, son kod değişikliğinden sonra): 61 düşen ad = koord-r43-cargo-fails.txt (61) ile özdeş; yeni ad yok, düzelen ad yok. (İlk deneme 62 idi: `vdbe_trunk_changes_clear_bindings_readonly_triggers_and_rce_stale`,
  çıplak ayrıştırmanın şema bilmemesinden "no such table" iletisi gelmesi; düzeltme 5c0c59a8: yalnız sqlite3CheckObjectName'in boş iletisi alınıyor.)
- Çalıştırılmayanlar: fts3rnd, fts5aj, fuzz4, fuzz.test, speed2; d<N> tam denetimi (koordinatörde).
- Kapsam bulguları: (a) trigger satırı, tablosu yok: C "malformed database schema (X) - no such table: main.T", eski yükleyici "incomplete input"/"near ... syntax error" (11 değişkenli betikte 2 fark, bu turdan önce de vardı; kök neden eski yükleyici ile codegen `init_parse` ikiliği);
  (b) iki yükleyicinin varlığı (eski `schema.rs` ve C portu `build_tab.rs::sqlite3_init_one`); ilk yükleme eski olanla, ALTER yeniden yüklemesi C portuyla (`run_init_check`).
- AÇIK KOŞU: `ref-s-biobase` (backup_ioerr, bin-base = adım 5 geri alınmış, TIMEOUT=3000) devir anında hâlâ çalışıyor (Bash arka plan görevi, `target/c-ref-runs/ref-s-biobase/`). Beklenen: 67605 (= bin2 ile aynı; adım 5 backup_ioerr'i etkilemez, hedef sayfa <= kaynak). Farklıysa adım 5 ile ilgilidir. Koordinatör sonucu `head -n 1 target/c-ref-runs/ref-s-biobase/sqlite__test__backup_ioerr.test.txt` ile okur.
- SONUÇ `ref-s-biobase` (adım 5 geri alınmış, bin-base): backup_ioerr **68505**/68505. Yani 900 alt test düşüşü ADIM 5'TEN GELİYOR (67605); önceki "birleştirmeden" tahmini ve "pgsz_src<pgsz_dest çalışmıyor" gerekçesi YANLIŞ (kaynak sayfa boyutu 4096 olmayabilir ya da başka bir dal etkilendi). Hepsi geçiyor, C 81376; fark C'den uzaklaştı. İlk iş: adım 5'in hangi iError dizisini kısalttığını bulmak (iTest başına iError üst sınırı, C: 2:784 3:2416 4:459 5:909 6:786 7:1538 8:787 9:2432 10:793 11:1464 12:793 13:1540) ve C'nin PagerGet/Write/WriteList G/Ç sırasıyla karşılaştırmak.

# 21. tur (backup G/Ç dizisi: backup_ioerr C 81376 / port 67605)

Worktree `/home/hakan/github/sqliters-y13`, dal `btree-esit`. Ham sonuçlar scratch `ref-b/`, etiketler `ref-b-*`.

## Yöntem
`ops.tcl` (koordinatörün betiği, scratch `ref-b/ops.tcl`) ile her satır ölçüldü. Op-op iz: C tarafı gdb `watch sqlite3_io_error_pending` (komut betiği `ref-b/gdbc.cmd`, `bt 2`), port tarafı harness VFS'ine geçici `IOTRACE` yazdırması (COMMIT EDİLMEDİ). `ref-b/cmp.py` iki izi hizalar.

## Bulunan farklar ve düzeltmeler
1. Boş hedef step100 103/104: kilit baytı sayfasından (65) sonraki sayfa port'ta `backup_write_sequential_page` hızlı yolundan çıkıp `cache_put`a düşüyordu (sqlite3PagerGet/pagerStress yok). C backup.c:251-262 `backupOnePage` her hedef sayfa için `sqlite3PagerGet+Write` yapar, yalnız `iDest==PENDING_BYTE_PAGE` atlanır. Commit 204a0568.
2. `upd` aşaması (+150 G/Ç): C, kaynak sayfa yazılırken `sqlite3BackupUpdate`->`backupUpdate`->`backupOnePage(p,iPage,aData,1)` (pager.c:4579 pager_write_pagelist, 2504 playback, 3303 WAL) ile hedefe hemen yazar; port yayın görüntülerini biriktirip sonraki `step`te kopyalıyordu (toplam aynı, zamanlama farklı: step5000 217 vs 68). Düzeltme: pager `BackupSink` özelliği (`BackupTracker.sink`), `publish_backup_page` hemen `sink.update` çağırır (`iPage<iNext` koşulu, `next_page`); core `BackupLink` hedef bağlantıya `ConnectionShared::with_inner_for_backup_update` ile girer (C backup.c:694 `sqlite3_mutex_enter(p->pDestDb->mutex)`), hatayı `p->rc` gibi saklar, sonraki `step` başında okunur. `publications` haritası silindi. `enter_dual`: ikinci kapıyı bekleyen iş parçacığı birinci kapıyı bırakıp bekler (kaynak yazarı hedefi beklerken ABBA olmasın).
3. Hedef doluyken farklı sayfa boyutu (512/4096 satırları): port kaynak sayfaları `backup_raw_staging`de biriktirip bitişte tümünü kuruyordu; C her kaynak sayfayı hemen hedef sayfalara `PagerGet+PagerWrite+memcpy(min(nSrc,nDest))` ile yazar (backup.c:237-295). `backup_write_sequential_page` artık C'nin `iOff` döngüsüdür (farklı boyutlar dahil); `backup_finalize` yalnız meta/başlık, `pgszSrc<pgszDest` için nDestTruncate..nDstPage günlükleme (512-522) ve pending-byte kuyruk sayfaları (kaynak sayfaları çağıran okuyup verir: `backup_tail_pages`). `staging` silindi.
4. `backupTruncateFile` (backup.c:300-310) yalnız `pgszSrc<pgszDest` için `size` + gerekirse `truncate`; diğerinde `commit_phase_one`da fazladan `size` çağrısı vardı: kaldırıldı. `pgszSrc<pgszDest` iken C `sqlite3PagerTruncateImage` çağırmaz, `Pager.dbSize` eski kalır: `commit_phase_one_inner`daki `db_size = page_count` o durumda atlanıyor (8 sayfa eksik yazılıyordu: 4096/dolu 1534 -> 1542).

## Ölçüm (ops.tcl, step100/upd/step5000, hepsi C ile eşit)
512/boş 104/723/791; 512/dolu 1108/1881/2443; 1024/boş 104/731/800; 1024/dolu 553/1165/1457; 4096/boş 104/729/797; 4096/dolu 128/627/1542.

5. Başarısız `backupUpdate` (hedef G/Ç hatası) `p->rc` gibi sonraki `step`e döner ve `finish` bildirir (backup.c:677-701); önceden finish OK dönüyordu (backup_ioerr .14/.15, 638 alt test). Commit sonrası kimliği: son commit.
6. `pcache_fetch_stress`: C pcache.c:451 `eCreate==2` ise 0 (pager.c:5646 NOMEM). Commit a7b67d4e (koordinatör isteği).

## 21. tur: doğrulama
- backup_ioerr tek başına (`ref-b-bio2`, TIMEOUT=3000): 81376/81376 geçti (C 81376; önceki 67605).
- Tcl `ref-b-t5` (1329 dosya, son ikili `bin4`; `ref-b-t3` ile özdeş) koord-r43.tsv'ye göre: fark yalnız (a) vacuum3 3010->3006 (hepsi geçiyor, bellek-sayi); (b) fts5fault3/7/8/B/E/F/G/H, fts5interrupt, pagerfault 2816->2819, temptrigfault 85->86, walfault 366->365 alt test toplamları (hepsi geçiyor; `ref-b-t4` bin2 [eCreate düzeltmesiz] aynı fts5 sayıları, yani çoğu önceki turların/başka dalların etkisi, baz tsv eski); (c) capi3c 288->291 (capi3c-10-1..3 kapandı; eCreate düzeltmesinden), (d) fuzzerfault 60->59/75: yeni düşen `fuzzerfault-2-oom-transient.2` (aynı dosyada 15 eski oom düşüşü; eCreate==2 düzeltmesiyle ortaya çıktı, harness'in oom enjeksiyonu yetenek dalında; incelenmedi).
- CLI betikleri `ref-b-sql`: koord-r43-sql ile özdeş, yalnız misc001.sql "2 hata"dan "1 hata"ya.
- cargo test --workspace (son kod değişikliğinden sonra, `cargo2.log`): 61 düşen ad = koord-r45-cargo-fails.txt, değişiklik yok.
- Çalıştırılmayanlar: fts3rnd, fts5aj, fuzz4, fuzz.test, speed2 ve ~210 uzun dosya (listb'den 1329'a indirildi: d28 süresi <=6 sn + backup/ioerr/pager/wal/... ailesi); mallocB/altermalloc (eCreate düzeltmesinin hedefi, yetenek dalı koşturacak).

## Kapsam bulguları / kalan
1. fuzzerfault-2-oom-transient.2 (yukarıda): eCreate düzeltmesi sonrası C ile karşılaştırılmalı.
2. Ayrı iki durum hâlâ eski izleme (dirty_pages, `all_dirty`, `needs_restart`, `external_change`) ile; C'de `sqlite3BackupRestart` pager_reset'te anında `iNext=1` yapar, port bayrağı sonraki step'te işler (G/Ç farkı yok, zamanlama farkı).
3. WAL/memdb/temp kaynaklarında `sqlite3BackupUpdate` hâlâ sonraki step'te yeniden kopya (publication yolu yalnız rollback adlandırılmış dosya); C pagerWalFrames:3303 hemen günceller.
4. İzleme betikleri scratch'te (`ref-b/gdbc.cmd`, `norm.py`, `cmp.py`); harness'e geçici IOTRACE yamaları commit edilmedi.

# 22. tur (backup artıkları, ortak önbellek D1)

Worktree `/home/hakan/github/sqliters-y13`, dal `btree-esit`, taban 520238e3. Scratch `ref-b/`, etiketler `ref-b-*`; dondurulmuş ikililer `ref-b/bin5` (D1 dahil son kod).

## 1. Backup artıkları YAPILDI (commit d4963902)
- `iNext` artık `BackupTracker.i_next` (C: `sqlite3_backup.iNext`, `Pager.pBackup` ile ortak). `sqlite3BackupRestart` (backup.c:737-743) `notify_backup_restart` = `i_next = 1`, C'nin çağırdığı yerde: pager_reset (pager.c:1835), CommitPhaseOne bellek-içi/temp (6588; port'ta sayfa yazımından ÖNCEYE alındı, yoksa bellek dosyasına yazım hedefe yayınlanıyordu), VACUUM'un ana veritabanına yeni sayfa boyutu vermesi (vacuum.c:399 -> `sqlite3PagerSetPagesize` -> pager_reset; port: `commit_phase_two`'da `pending.new_header.page_size` değişimi). gdb ile C'de doğrulandı (backup-5.1.4 senaryosu).
- Silindi: `needs_restart`, `all_dirty`, `dirty_pages`, `generation`, `last_self_cc/wal`, `next_page`, `advance_backup_copy`, `tracks_backup_publications`, `notify_backup_*` (restart hariç), core'da `external_change`/`ps_changed`/yeniden kopya döngüsü, `has_started_copy`, `last_src_*`.
- `sqlite3BackupUpdate` (pager.c:2504, 3303, 4579) her pager yazımında koşulsuz: `pager_wal_frames_one` ve commit `write_frames` sonrası `publish_wal_frames_to_backups` (pagerWalFrames 3302-3306), eski "yalnız adlandırılmış rollback dosyası" kapısı kalktı.
- Bilinen sapma (davranış değişmedi): Done/ölümcül hatada `i_next = 1` (eski port davranışı; C `iNext`i bırakır ve `isFatalError` ile durur, backup.c:705). C'de DONE'dan sonra kaynak yazımının hedefe yazması tartışmalı; incelenmedi.
- Ölçüm (`ref-b/w/ops.tcl`, `ops2.tcl`: WAL, bellek-içi, temp, checkpoint sonrası WAL; hepsi C ile birebir): wal 41/118/123/124/308/580, memdb 41/41/49/49/49/308, temp aynı, walc 41/130/135/138/346/618; rollback ops.tcl önceki tur sayıları.

## 2. Ortak önbellek D1 YAPILDI (commit 7860feb9)
`docs/tasarim/shared-cache.md` "E. Durum". Eski `Btree` = `BtShared`; yeni `Btree` = C `Btree` tutamacı (`shared: Option<BtShared>`, `slot`, `sharable`, `locked`, `want_to_lock`), `Deref`/`DerefMut` ile `BtShared`'e; `SharedSlot` = kayıt girdisi (`Mutex<Option<BtShared>>` + `Condvar` + `nRef`); `enter/leave/holds_mutex` = btmutex.c:105-182. Hiçbir tutamaç sharable değil; tek bağlantıda davranış aynı. Core'da yalnız `Btree::yöntem` yol-ifadeleri kapanışa çevrildi (db_set, journal, lib, txn). Birim testi `shared_slot_tests`.
Tasarım denetimi: C'de imleç listesi `BtShared`'te olduğundan imleç tabloları orada kalır (belge güncellendi, "bağlantıya özel durumu ayır" işi C'nin ayrımına indirgendi).
D4 önkoşulu belgeye yazıldı: eski `schema.rs` yükleyicisi kalkmadan şema `BtShared`'e taşınamaz (codegen/core işi).

## 3. Doğrulama (d29'a göre)
- Tcl tam koşu `ref-b-full` (1543 dosya, backup_ioerr hariç, TIMEOUT=3000, JOBS=3): durum/geçen/toplam d29.tsv ile 0 fark. backup_ioerr tek başına `ref-b-bio`: 81376/81376 (C 81376).
- cargo test --workspace: 61 düşen ad = d29-cargo-fails.txt (fark yok). CLI `ref-b-sql` = d29-sql.tsv (fark yok).
- Ara koşular: `ref-b-u1`, `ref-b-u2` (backup*, vacuum*, incrvacuum*, memdb*, wal*, temp*, ioerr*): d29 ile eşit (u1'de backup.test 5.1.4.5 gerilemesi bulunup düzeltildi).

## Kalan (öncelik sırasıyla)
1. D2: `Btree::enter/leave` noktalarını C'nin `EnterAll/LeaveAll/EnterCursor` yerlerine koy (belge A3/A4), `sqlite3BtreeOpen` ortaklık araması + `SHARED_CACHE_LIST`, `sqlite3_enable_shared_cache`, `cache=shared`, `SQLITE_OPEN_SHAREDCACHE/PRIVATECACHE`. Sharable tutamaç `leave`ten sonra Deref'te paniklediği için her giriş noktası çevrelenmeli; btmutex.c:200-222 sırası. `shared_cache` yeteneği D6'ya kadar KAPALI.
2. D3-D6 (belge bölüm D).
3. Backup Done sonrası `i_next` davranışı (yukarıdaki sapma notu).
Çalıştırılmayan: fts3rnd/fts5aj/fuzz dahil her şey koştu (tam liste, backup_ioerr ayrı); D2 yapılmadı.

# 23. tur (backup iNext, ortak önbellek D2 ve D3)

Worktree `/home/hakan/github/sqliters-sc`, dal `paylasim` (taban 7ee580ea = btree-esit). Scratch `ref-b/`, etiketler `ref-b-*`; dondurulmuş ikililer `ref-b/bin10` (son kod).

## 1. Backup `iNext` YAPILDI (commit bdca86fb)
- C: `backupUpdate` (backup.c:705) `!isFatalError(p->rc) && iPage<p->iNext`; `sqlite3_backup_step` DONE/ölümcül hatada `p->rc`'yi ölümcül yapar, `iNext`e dokunmaz. Gözlenen sonuç eskisiyle aynıydı (`iNext=1` yazım yayınını da durduruyordu) ama karar C'nin koşuluyla verilmiyordu.
- Şimdi: `BackupTracker.fatal` (pager lib.rs), `publish_backup_page` C koşulunu uygular, `i_next` DONE/hatada korunur (core/backup.rs). Ölçüm: `ref-b/t1.tcl` (step -1 DONE, kaynağa yaz, step, finish) C ve port: aynı hedef md5, remaining/pagecount, I/O sayıları (upd=73 finish=73). backup*.test d29 ile eşit (`ref-b-t1`).

## 2. Ortak önbellek D2 YAPILDI (commit 1a13eacd)
- btree.c:2622-2790 `sqlite3BtreeOpen` araması: `Btree::open_sharable`/`open_with_options_sharing` (anahtar = tam yol + VFS adı; aynı bağlantı ikinci kez ise `SQLITE_CONSTRAINT`; yeni BtShared liste başına). `SHARED_CACHE_LIST` (`sqlite3SharedCacheList`), `removeFromSharingList` (2866-2900), `sqlite3BtreeClose` (2984-3010: BtShared'i son referans kapatır; `Btree::close_with_wal_checkpoint` Deref'i gölgeler), `Drop for Btree`.
- `sqlite3_enable_shared_cache` (btree.c:91-104), main.c:3291-3296 `cache=shared|private` (uri.rs `cache_shared`), main.c:3426-3430 (`apply_shared_cache_default`), `db_set.open_cache_flags` (= `db->openFlags`, attach.c:203). ATTACH aynı bayrakla paylaşır (attach.rs), `SQLITE_CONSTRAINT` -> "database is already attached" (attach.c:224-226).
- `sqlite3BtreeEnterAll/LeaveAll` (btmutex.c:200-222): `DatabaseSet::enter_btrees/leave_btrees`, bağlantı oturumunun başında/sonunda (`ConnectionShared::enter`, `ConnSession::drop`, `enter_dual`, bekleyen bırakmalar, `ConnectionShared::drop`, `from_btree_with_disk_vfs`). Kilit sırası: `btreeLockCarefully`nin adres sırası yerine artan slot kimliği (`SharedSlot.id`).
- Tcl: `sqlite3_enable_shared_cache`, `sqlite3_shared_cache_report` (test1.c:1750, test_btree.c:20); `shared_cache` yeteneği HÂLÂ KAPALI (harness.rs tablosu).
- Sapma/eksik: C'de oturum boyunca değil API noktalarında girilir; port bağlantı oturumu boyunca (daha kaba). Adlandırılmış ortak bellek-içi veritabanı (`file:x?mode=memory&cache=shared`) paylaşılmaz (named_memory VFS ayrı). `sqlite3ConnectionBlocked`/unlock_notify yok.

## 3. D3 (bu turda yazıldı; commit aşağıdaki durumdadır)
- BtLock işlevleri btree.c:339-539: `BtShared.sc_locks/sc_writer/sc_exclusive/sc_pending/sc_n_transaction/sc_in_transaction`; `Btree::query_table_lock`, `set_table_lock`, `lock_table` (= `sqlite3BtreeLockTable` 11526), `schema_locked` (11510), `sc_end_trans` (`clearAllSharedCacheTableLocks` + `btreeEndTransaction` 4380-4396).
- `sqlite3BtreeBeginTrans` el düzeyi (3647-3802): `Btree::begin_read/begin_write/begin_exclusive/begin_write_with_savepoint_depth` gölgeleri (`sc_begin_trans_with`): pBlock sınaması, sayfa-1 okuma kilidi, `nTransaction++`, kilit bağlama, `pWriter`, `BTS_EXCLUSIVE`. `commit_phase_one/two`, `commit`, `rollback*`, `rollback_retaining_read`, `end_read_if_unused`, `transaction_state` aynı gölgeler; yalnız sharable tutamaçta C'nin el-düzeyi mantığı (`in_trans` per tutamaç), özel tutamaçta eski yol aynen. `commit_btrees_two_phase` artık `&mut [&mut Btree]` alır.
- `OP_TableLock` (vdbe.c:8592-8609): `VdbeHost::table_lock/read_uncommitted` (vdbe.rs), iki ana bilgisayarda (MachineHost, WriteHost) uygulandı; "database table is locked: %s". `cgen.rs` `DbInfo.sharable` = `bt.sharable()` (ya da debug). prepare.c:772-795 şema kilidi (cgen.rs `c_prepare_impl`): "database schema is locked: %s".
- Ölçüm (yerel anahtarla `shared_cache` açık, `ref-b-sh6`; C taban `taban-c.tsv` shared*: 210/12/15/16/39/4/10/19/8/101): shared 198/208, shared2 12/12, shared3 15/15, shared4 16/16, shared6 34/39, shared7 4/4, shared8 5/10, shared9 19/19, sharedA 7/8, sharedB 101/101, shared_err 6415/6418 (142 sn), sharedlock 11/12.
- Kalan düşenler ve nedenleri: shared8 (v1 görünümü: "no such table", D4 şema paylaşımı), sharedA-2.4 (SQLITE_SCHEMA beklenir: şema bağlantıya özel), shared6-2.x (read_uncommitted + cross-connection saveAllCursors, D5), shared-1-16.x, sharedlock-1.2, shared_err 3 alt test.

## Doğrulama (d29'a göre)
Bkz. aşağıdaki "Sonuç" bölümü (koşular bittikten sonra yazılır).

## Kapsam bulguları
- pagerfault.test (cache=shared kullanan 1528-1529. satırlar): artık gerçekten paylaşıldığından 2825 alt test koşar (d29: 2819), hepsi geçer; C 31079 (tam koşu).
- Port'ta transaction durumu pager düzeyindeydi; C'de `Btree.inTrans` el düzeyindedir. Bu tur yalnız sharable tutamaçta el düzeyi durumu tutar (özel tutamaçta pager durumu): iki yerde durum yok, çünkü özel tutamaçta `in_trans` kullanılmaz. D4/D5 sonrası bunun tek yola indirilmesi değerlendirilmeli.

## Kalan (öncelik sırasıyla)
1. D4 şema paylaşımı (`schema.rs` yükleyicisi kalkınca): shared8, sharedA-2.4, shared_err'in kalanı.
2. D5: `read_uncommitted` yolları, bağlantılar arası `saveAllCursors` (BtShared.pCursor ortak), shared6-2.x.
3. `shared_cache` yeteneğini aç + shared*/thread*/notify* dosyalarını tabana ekle (D6).
4. Adlandırılmış ortak bellek-içi veritabanı; `sqlite3ConnectionBlocked`.

## Sonuç (doğrulama, kod son değişiklikten sonra `ref-b/bin10`)
- Tam Tcl koşusu `ref-b-full2` (1543 dosya, backup_ioerr hariç, TIMEOUT=3000, JOBS=3): d29.tsv ile fark yok, yalnız pagerfault.test 2819 -> 2824 alt test (hepsi geçer; `cache=shared` kullanan 1528-1529. satırlar artık gerçekten paylaşır).
- cargo test --workspace --no-fail-fast: 61 düşen ad = d29-cargo-fails.txt (yeni düşen yok). CLI `ref-b-sql3` = d29-sql.tsv (fark yok).
- backup_ioerr tek başına `ref-b-bio3`: 81376/81376 (C 81376).
- Koşulmayan: shared*.test'in `shared_cache` KAPALI olduğu için d29'da boş; ölçüm yerel anahtarla yapıldı (anahtar commit'te yok).

# 24. tur (şema deposu envanteri)

Dal `paylasim`. Bu turda yalnız adım 1a yapıldı: `docs/tasarim/schema-tek.md` (commit 28be93c1). Kod değişmedi; çalışan koşu yok.

## Bulgu
- codegen `schema.rs` C portudur (build.c), ikinci kopya değil; başlık yorumu eski (TableDef artık yok), düzeltilecek.
- Asıl ikilik: C portu `sqlite3_init_callback`ı çalıştırır ama satırları `Host::schema_rows` (cgen.rs:797) ile ESKİ kataloğun alanlarından uydurur; eski katalogdaki değişiklikler `c_schema_log` olaylarıyla C portuna yeniden oynatılır. Eski katalog ~270 `.schema` kullanımına sahip (db_set 90, lib 86, vdbe_host 29, ...).
- Belgedeki C satır numaralarının bir kısmı "~" ile yaklaşıktır; taşıma sırasında kaynakta doğrulanacak.

## Sonraki adım (sıra)
1. `schema_rows`'u `sqlite_schema` b-tree taramasına çevir (belge §3.1); eski katalogtan bağımsız yükleme.
2. B listesi kullanıcılarını `SchemaState`/`Table`'a çevir, C listesini (DDL) tek yola indir, `schema.rs`'i sil.
3. D4 (BtShared.pSchema, btree.c:11488), D5 (read_uncommitted, ortak imleç listesi), EnterAll noktaları, `shared_cache` yeteneği: adım 1 bitmeden başlanmadı.

## Koşulmayan
Tam Tcl, CLI, cargo: kod değişmediği için koşulmadı.

# 25. tur (şema deposu: adım 1, 4 ve 2/6 kısmen)

Dal `paylasim`. Worktree `/home/hakan/github/sqliters-sc`. Scratch `ref-b/`, etiketler `ref-b-*`.

## Yapılanlar
(commit 87606aac)
- Adım 1 (kısmen): C'nin `SELECT*FROM"%w".sqlite_master ORDER BY rowid` (prepare.c:392-395, salt okunurda `WHERE type<>'trigger'`) sorgusunun satırları `sqlite_schema` b-tree'sinden okunur: `DbSlot::read_schema_rows` (db_set.rs), `ConnectionInner::c_read_schema_rows` (lib.rs; prepare.c:360-368 `openedTransaction`). `Host::schema_rows` (cgen.rs): bağlantıyı ödünç alan (`Source::Lent`) derlemede doğrudan b-tree; yalnız `&ConnectionInner` gören (`Source::Refs`) yollarda `ConnectionInner::c_prefetch_schema_rows` ile önceden okunmuş tampon (`DbSlot.c_schema_rows`, damga = c_clear_seq + örnek kimliği + şema çerezi); tampon yoksa eski kataloğun uydurduğu satırlar (`cgen::catalog_rows`) GEÇİCİ YEDEK.
- Adım 4 (kısmen): `SchemaEvent` günlüğü (`DbSlot.c_schema_log`, `schema_events_since`) silindi. OP_ParseSchema/OP_Drop*/OP_LoadAnalysis/OP_Destroy (`vdbe_host.rs`) değişikliği C'deki gibi o anda uygular: `cgen::c_apply_schema_event` -> `build_tab::apply_schema_event` (kalıcı nesneleri alır, uygular, geri bırakır). `Drop for Parse` kalıcı nesneleri geri bırakır; alter.c işlevleri (`rename.rs`: sqlite_rename_*/drop_column/quotefix) artık her çağrıda şemayı baştan yüklemez, kalıcı nesneleri alır (`adopt_schema_cache`).
- Adım 2/6 (kısmen): `DB_SchemaLoaded` kurulu değilken (`!slot.c_loaded`, prepare.c:504-520) düzenli yükleme önce C portunun denetleyen yüklemesinden geçer (`ConnectionInner::c_check_schema_load` -> `run_init_check` -> `sqlite3_init_check`); hata iletisi `corruptSchema()` yolundan gelir. `SchemaRow.name_null/root_null` (prepare.c:114, 170: `argv[3]==0`, `argv[1]==0`; `zObj = azObj[1] ? azObj[1] : "?"`).
- codegen `schema.rs` başlık yorumu düzeltildi.

## Bulgular (kanıtlı)
- Eski katalog ve C portu arasındaki gerçek yapıştırıcı `catalog_fingerprint` + `c_clear_seq`: `slot.schema = ...` ile katalog yer değiştirince (deserialize, backup, attach, rollback ...) C portunun kalıcı nesnelerini geçersiz kılan tek şey parmak izi. Bunu silmenin (adım 5) önkoşulu: `slot.schema = ` atayan her yerde (`lib.rs` ~25 yer, `db_set.rs`, `backup.rs`, `exec_ctx.rs`, `txn.rs`, `journal.rs`) C'nin karşılığı (`sqlite3ResetOneSchema`/`SchemaClear`, `DbSlot::note_c_schema_reset`) açıkça çağrılmalı. Kanıt: parmak izi geçici olarak kaldırıldığında corruptL-18.1 düştü (deserialize C portunun nesnelerini yenilemedi).
- Bir yükleme C'nin kalıcı şemasına dokunmayan yerde yapılırsa (OP_ParseSchema P4==0 sırasında kalıcı nesneleri atmak, `c_check_schema_load`ı `c_loaded` koşuluna bağlamamak) corruptN-7.3 ve corrupt5-1.1 düşer: C yeniden yüklemez (vdbe.c:7457-7459 yalnız iDb'yi temizler; DB_SchemaLoaded kurulu iken sqlite3Init yük yapmaz, prepare.c:504-520).
- Derleme sırasında yalnız `&ConnectionInner` gören (`Source::Refs`) yollar b-tree okuyamaz (`Btree` imleçleri `&mut`): `select_schema_probe`, `c_prepare_diagnostic`, `prepare_nested*`, `run_alter_function`, `run_init_check`. Bunlar için ya çağıran yerde `c_prefetch_schema_rows` çağrılmalı ya da imza `&mut ConnectionInner` almalı; o zaman `cgen::catalog_rows` (yedek) silinir. `SQLITERS_SCHEMA_ROWS_CHECK=1` ile koşunca `SCHEMA_ROWS_FALLBACK` bu yolların sayısını gösterir (alter.test: 118; trigger1/view: 0).

## Şu anki durum
- Yarım iş yok, her şey commit'te (87606aac). Adım 3 (katalog sorguları SchemaState/Table'a) ve adım 5 (core schema.rs'nin silinmesi, Table üzerinde küçük API) BAŞLANMADI. Adım 4'ün parmak izi/`SchemaCache.sync` kısmı ve adım 6 (`init_row_check_name_message` çift kullanımı) açık.
- `.schema` kullanım sayıları: db_set 90, lib 87, vdbe_host 29, exec_ctx 11, trigger 10, blob 9, cgen 6, vtab 5, vtab_calls 5. Dış crate (cli, tcltest, ext, tests) `ColumnSchema/TableSchema` yeniden dışa aktarımını kullanmıyor: adım 5 yalnız lib.rs:139-141.

## Doğrulama (87606aac)
- Hedefli Tcl (635 dosya, `ref-b/tgt.lst`) d29'a karşı: 2 fark. vtab_err iyileşti (147 -> 171). fts3corrupt4-29.1 düştü.
- cargo test --workspace: d29-cargo-fails.txt'e göre yeni düşen yok (son küçük düzeltmeden sonra yalnız `cold_scalar_reads_schema...` tek başına koşuldu, geçti).
- CLI betikleri (run-sql.sh) d29-sql.tsv ile aynı (düzeltmelerin bir kısmından önceki ikiliyle).
- KOŞULMADI: tam 1544 dosyalık Tcl takımı; son düzeltmeler (okuma işleminin her durumda bitirilmesi, hata yayılımı, select_schema_use hatası) sonrası CLI betikleri ve tam cargo yeniden koşulmadı.

## Kapsam bulguları
- fts3corrupt4-29.1: C'de ilk `INSERT INTO t1(a) ...` başarılı olur, son `INSERT INTO t1(t1) SELECT x FROM t2` "database disk image is malformed" verir (testfixture ile doğrulandı). Port artık ilk üçünde C gibi başarılı (eskiden ilk INSERT yanlışlıkla malformed verip testi tesadüfen geçiriyordu); son deyim "SQL logic error" veriyor. Bu 24.7, 25.6a/b, 28.8 ile aynı eski fts3 bozuk-veri boşluğu (SQL logic error yerine malformed); şema işinden bağımsız. Sonraki adım: fts3 xUpdate özel komut yolunda bozuk segdir okunurken SQLITE_CORRUPT_VTAB yerine SQLITE_ERROR dönen yeri bul.
- `SQLITERS_SCHEMA_ROWS_CHECK=1` ile `SCHEMA_ROWS_FALLBACK` yedek kullanımını sayar (alter.test: 118).

## Kalan işler (öncelik sırası)
1. Yedek `cgen::catalog_rows`'u sil: Refs yollarında (`select_schema_probe`, `c_prepare_diagnostic`, `prepare_nested*`, `run_alter_function`, `run_init_check`) çağıran yerde `c_prefetch_schema_rows` ya da `&mut ConnectionInner` ver.
2. Adım 5'in önkoşulu: `slot.schema = ` atayan her yerde `note_c_schema_reset` açıkça çağrılsın; sonra `catalog_fingerprint`, `SchemaPos.fingerprint`, `SchemaCache.sync` silinir (kanıt: parmak izi kalkınca corruptL-18.1 düştü).
3. Adım 3: db_set.rs, blob.rs, vtab*.rs, trigger.rs, cgen.rs katalog aramaları `SchemaState`/`Table`'a.
4. Adım 5: core schema.rs silinir; Table üzerinde bildirilen tür, notnull, pk, autoinc API'si.
5. Adım 6: `init_row_check_name_message` (prepare.c:167) çift kullanımı; eski yükleyici (schema.rs:1386, 1628) kalkınca kendiliğinden kapanır.
6. Bitişte tam 1544 dosyalık takım, CLI betikleri ve tam cargo.

# 26. tur (şema deposu: yedek satırlar ve parmak izi kalktı)

Dal `paylasim`. Worktree `/home/hakan/github/sqliters-sc`. Scratch `ref-b/`, etiketler `ref-b-*`. Ayrıntı: `docs/tasarim/schema-tek.md` §5.

## Yapılanlar
- Madde 1 (KISMEN): `cgen::catalog_rows` yedeği hâlâ var ama yalnız bir durumda çalışır: sanal tablo xConnect'i (fts5) içinde `Connection::prepare` ile hazırlanan iç deyim (`PRAGMA integrity_check` fts5 tablolu veritabanında ilk deyimken; tests/phase7_json_fts5_rtree.rs). Yedeği silince iç `SELECT k, v FROM ft_c_config` 'no such table' verdi; neden: iç prepare'ın `c_take_schema_rows`u boş dönüyor (tampon `ensure_schemas_loaded_for_prepare`in `c_prefetch_schema_rows` `!wanted` dalında siliniyor olabilir; ZZ izleriyle: PEND çağrısı iki kez STORE yapıyor, sonraki iç prepare'da tampon yok). Sonraki adım: o iç prepare'ın hangi `DatabaseSet`/kalıcı önbellekle çalıştığını bul (ya `Connection::prepare` yolunun `take_schema_cache` ile dıştan alınmış önbelleği, ya tampon silinmesi) ve yedeği sil. Diğer yollar için: `Host::schema_rows`: bağlantıyı ödünç alan derleme b-tree'yi doğrudan okur (prepare.c:392-404); yalnız `&ConnectionInner` gören yollar için satırlar C'nin yükleme noktasında okunur: `ConnectionInner::c_read_pending_schema_rows` her iç `prepare`dan önce (nested_select, sql_exec_statements, check_type, query_pragma, module deyimleri, VACUUM deyimleri) ve `c_check_schema_load`da diğer veritabanları için. alter.test'te yedek kullanımı 118 -> 0 (`SQLITERS_SCHEMA_ROWS_CHECK` tanı anahtarı silindi).
- `OP_ParseSchema` P4==0 (vdbe.c:7457-7459): önce eski katalog tazelenir (denetleyen yükleme istatistik/`c_tbl_hash` için ona bakar; sırası ters olunca ALTER RENAME sonrası `PRAGMA integrity_check` 'never used' verdi), sonra `sqlite3SchemaClear` (`note_c_schema_reset`) ve denetleyen yükleme; `sqlite3_init_check` başarılı olunca nesneleri KALICI şema olarak bırakır (eskiden atıp bir sonraki prepare'da yeniden yüklüyordu; alter işlevleri bu yüzden yedeğe düşüyordu).
- Madde 2: `slot.schema = ...` atamaları `DbSlot::replace_schema` (atama + `note_c_schema_reset`; C: `sqlite3ResetOneSchema`/`SchemaClear`, build.c:652-690) oldu (23 yer). `reload_schema`/`reload_schema_for_parse` eski kataloğu C olayından sonra tazeler, sıfırlama çağırmaz. `catalog_fingerprint`, `SchemaPos.fingerprint`, `check_catalog`, `adopt_event_db`, `SchemaCache.sync`, `Parse.schema_sync` silindi; "hangi şema" bilgisi `SchemaState.at` (veritabanı kimliği + `c_clear_seq`).
- corruptL-18.1'in bağlı olduğu karar: sqlite_stat1 satırları YÜKLEME ANINDA okunmalı (analyze.c:1850). Karşı-olgusal probe (`select_schema_use_of`) eski katalog yüklenmeden koşar, `stat1_rows` boş döner ve yanlış istatistikli şema kalıcı kalırdı. Probe'un kendi yüklediği şema artık kalıcı bırakılmaz (`Db.schema_probe`, `Parse.schema_loaded_here`, `release_schema_cache`).
- imposter (SQLITE_TESTCTRL_IMPOSTER): `sqlite3EndTable` init_busy kolunda tabloyu şema tblHash'ine ekledikten sonra `note_schema_arena_end` (build.c EndTable "Add the table to the in-memory representation"); yoksa nesneler deyim sonunda kırpılır, imposter1.sql CLI betiği panikliyordu (fingerprint bunu örtüyordu).

- memdb1-1430/1450: `detach_temp_triggers` TEMP şemasının tetikleyicilerini değiştirir, fingerprint bunu yakalıyordu; artık `note_c_schema_reset` (sqlite3DetachTempTriggers eşdeğeri) açıkça çağrılıyor.

## Doğrulama (bin26g, son ikili)
- Tam 1544 dosyalık Tcl takımı (TIMEOUT=3000, JOBS=3) d29'a karşı: yeni düşen dosya yok. Fark kalanlar yalnız dbstatus2, ioerr3, nolock (bin18'le, yani 25. turun ikilisiyle AYNI, bu işten değil), fts3corrupt4 (bilinen), alt test sayısı oynayan hata-enjeksiyon dosyaları (artış) ve e_fts3 5816/5817. vtab_err 147->171 iyileşme.
- cargo test --workspace: 61 düşen ad = d29-cargo-fails.txt, yeni yok. CLI betikleri d29-sql.tsv ile aynı.

## Şu anki durum
Yarım iş yok (yedek `catalog_rows` tek durumda duruyor, yukarıda). Kalan: madde 3 (B listesi), 4 (core schema.rs ~4400 satır + lib.rs:139-141), 5 (adım 6, `init_row_check_name_message`) BAŞLANMADI.

## Kalan işler (öncelik sırası)
0. Madde 1'in kalanı: fts5 xConnect içi iç prepare'da satır tamponu (yukarıya bak), sonra `catalog_rows` silinir.
1. `Host::stat1_rows` (cgen.rs) ve `c_stat_rows`: hâlâ eski kataloğun `schema.stat1_rows`ından okuyor. C gibi yükleme anında `sqlite_stat1`i b-tree'den okumalı: `c_read_schema_rows_res` aynı okuma işleminde stat1 satırlarını da okuyup yuvaya koyabilir (Lent: doğrudan; Refs: önceden okunmuş tampon). Bu, probe geçici çözümünü ve eski katalog bağımlılığını kaldırır.
2. Adım 3: db_set.rs (66 `.schema.`), lib.rs (56), vdbe_host.rs (24), exec_ctx.rs (10), trigger.rs (7), blob.rs (6), cgen.rs (5: `table_imposter`, `temp_trigger_detached`), vtab.rs/vtab_calls.rs (4+4) katalog aramaları `SchemaState`/`Table`'a.
3. Adım 5: core schema.rs silinir; `Table` üzerinde küçük API.
4. Adım 6: `init_row_check_name_message` eski yükleyiciyle birlikte; misc001 testcase 420 yeniden denetlenir.

## Kapsam bulguları
- fts3corrupt4-29.1 önceki turdaki gibi düşüyor (fts3 bozuk-veri boşluğu; bu işin dışı).

# 27. tur (şema deposu: satırlar bir kez okunur, yedek ve probe geçici çözümü kalktı)

Dal `paylasim`, worktree `/home/hakan/github/sqliters-sc`. Scratch `ref-b/`, etiketler `ref-b-*`. Ayrıntı: `docs/tasarim/schema-tek.md` §6.

## Yapılanlar
- Madde 0: birleşmiş ağaç derlendi. R51'in şema değişiklikleriyle (ROLLBACK sonrası sıfırlama, `sqlite3ReadSchema` çağıranlar) çakışma bulunmadı: dbstatus2/ioerr3/nolock/e_fts3 dışında yeni fark yok (bkz. Doğrulama).
- Madde 1 (gerileme nedeni): 25-26. turlarda C'nin yükleme okuması (prepare.c:392) eski yükleyicinin ve probe'un okumalarının ÜSTÜNE eklenmişti: bir SELECT'in ilk prepare'ı şema tablosunu 5 ayrı okuma işleminde okuyordu (C: 1). Sonuçlar: nolock-1.3/2.2/2.12 (xLock 2 -> 5), dbstatus2-1.2.. (ilk sorguda fazladan CACHE_HIT), ioerr3-2.8..11.3 (fazladan okumalardaki enjekte IO hataları yutuluyordu). Düzeltme: satırlar bir yüklemede BİR kez okunur ve üreticiye devredilir (`LoadRows`, `c_checked_rows`, `c_take_schema_rows` önce, `c_has_schema_rows` ile prefetch atlanır); probe'un yüklediği şema artık atılmıyor. Okuma sayısı 5 -> 3 (probe/C yüklemesi, eski yükleyici, yürütme); C 2. ioerr3 geçiyor ama 177 alt test (C 165): kalan fazla okuma eski yükleyici ve probe'dan. dbstatus2/nolock hâlâ düşüyor (nolock zaten d29/r51'de düşüyordu: nolock-1.0 xLock 7 yerine 12, uri nolock=1 yok sayılıyor).
- e_fts3 5903 (r51: 5904, d29: 5817): sayı sürümler arasında oynuyor; hangi alt testin eksik olduğu bulunamadı (tclsuite geçen alt test adlarını yazmıyor). KAPANMADI.
- Madde 2 (KISMEN): fts5vocab içi iç prepare için `catalog_rows` ihtiyacı kalktı, ama SELECT probe'u (`select_schema_use_of`, C'ye göre yüklü şemayla 'yüklü değilmiş gibi' derler, satır okumaz) hâlâ yedeğe ihtiyaç duyuyor: `catalog_rows` GERİ KONDU (yalnız probe; stat satırı da eski kataloğtan). Probe'un yüklediği şema yine kalıcı bırakılmıyor (`Db.schema_probe`, `Parse.schema_loaded_here` geri kondu: yedek satırlar eski kataloğun olabilir; bırakınca walnoshm-2.1.5, fts5faultA/I düştü). Probe kalkınca ikisi de silinir. Eski gerekçe: Neden: fts5vocab xConnect'i `connect_vtab_misses` içinde iç deyim hazırlıyordu; dıştaki prepare kalıcı nesneleri tuttuğundan iç prepare yeni yükleme istiyor, satır yoktu. `connect_vtab_misses` artık xConnect'ten önce `c_read_pending_schema_rows` çağırıyor (prepare.c:392-404'ün okuma noktası).
- Madde 3: `Host::stat1_rows` b-tree'den okur: `DbSlot::read_stat1_rows` (analyze.c:1850), şema satırlarıyla AYNI okuma işleminde; `c_stat_load` yuvası `schema_rows` ile `stat1_rows` arasında. `DbSlot.c_stat_rows` ve `c_mark_stat_dirty`in anlık görüntüsü silindi; OP_LoadAnalysis olayı satırları iç SELECT'ten alır. corruptL-18.1 geçiyor (probe çözümü korunuyor, yukarıya bak).
- `vdbe_host/vacuum.rs`: `slot.schema = schema` -> `replace_schema`.

## Yapılmayanlar
- Adım 3 (katalog aramaları), adım 4/5 (core schema.rs, lib.rs:139-141) ve adım 6 BAŞLANMADI: hepsi eski yükleyicinin silinmesine bağlı; kalan fazla okumalar (eski yükleyici, probe) da öyle.

## Kapsam bulguları
- `c_read_schema_rows` (Lent yolu) IO hatasını yutar (`.ok().flatten()`): C'de `sqlite3_exec` hatası yükleme hatasıdır. `Host::schema_rows` Result dönemez; Host imzası değişmeli.
- Probe (`select_schema_use_of`) bir SELECT'i "şema yüklü değilmiş gibi" baştan derleyen, C'de karşılığı olmayan karardır; ilk prepare'da şemayı ayrıca yükler.

## Doğrulama (27. tur, son ikili bin31)
- Tam Tcl (1543 dosya, backup_ioerr hariç) koord-r51'e karşı: kötüleşen yalnız dbstatus2 (ilk sorguda fazla okuma), nolock (r51'den 3 alt test fazla; ana neden eski yükleyici + probe okuması), fts3corrupt4 (147/148, bilinen) ve walfault. walfault-4-ioerr-persistent.29+ ("malformed") 42ca1306'da (birleşme, benim değişikliklerimden ÖNCE) da düşüyor: kaynak yetenek R44-R51 ya da D2/D3 birleşimi, bu işten değil; ayrıca koşturulup doğrulandı. like, fuzz4, walnoshm tek başına geçiyor. İyileşen: like. Alt test sayısı artan hata-enjeksiyon dosyaları (ioerr, sysfault, ...) fazladan IO noktaları nedeniyle.
- cargo test --workspace: 61 düşen = d29-cargo-fails.txt. CLI betikleri d29-sql.tsv ile aynı.
- backup_ioerr tek başına: 81376/81376 geçti (1550 sn; özet aracı "timeout" gösterdi, ham dosya geçti).
- dbstatus2/nolock/e_fts3(5903 vs 5904) KAPANMADI.

# 28. tur (walfault-4 kök neden, yükleme okuma hatası, misc005 3550)

Dal `paylasim`, worktree `/home/hakan/github/sqliters-sc`, başlangıç 6292b34b (tek-c-yolu 4855fb93 birleşmesi). Scratch `ref-b/`, etiketler `ref-b-*`.

## Madde 1: walfault-4-ioerr-persistent.29+ ("malformed")
- 6292b34b'de walfault 2110/2110 geçiyor; 27. tur ikilisi (bin31, 42ca1306 + 27. tur) aynı dosyada 9 alt test düşürüyor (.29-.37). Tek alt testle tekrarlandı (`ref-b/zz_wf4.test`, `zz_wf5.test`).
- Belirti: enjekte kalıcı IO hatasından sonra AYNI bağlantıda `select * from t1` / `integrity_check` "malformed"; yeni bağlantıda `integrity_check` ok ve dosya sağlam. Yani bozuk olan dosya değil, bağlantının sayfa önbelleği.
- Kök neden: `pagerRollbackWal` (pager.c:2532-2556) readDbPage hatasını yutup başvurulan sayfayı sıfırlarla önbellekte bırakıyordu (`pager_rollback_wal`: `entry_data_mut(slot).fill(0)`); C'de ilk başarısız `readDbPage` döngüyü bitirir, sonuç olur ve `pager_error` ile pager hatalı duruma girer (sonraki kilit önbelleği boşaltır). Düzeltme dae10dc4 (yetenek R56: "pagerRollbackWal's readDbPage failure is no longer swallowed", pager.c:2532-2556) ile birleşmeyle geldi; 6292b34b onu içeriyor. Bu dalın şema deposu işleri nedeni değil, yalnız hangi IO noktasında düştüğünü kaydırdı (d30 78bc7039'da aynı hatayı farklı IO sayısında gizliyordu). 1..70 arası her kalıcı IO enjeksiyon noktası 6292b34b'de temiz (`zz_wf5`).
- Bu turda kod değişikliği gerekmedi.

## Madde 2 (KISMEN): yükleme okuma hatası
- `Host::schema_rows` artık `Result<Vec<SchemaRow>, SchemaReadError>` döner (build_tab.rs). `init_one`: hata C'nin `rc = sqlite3_exec(...)` sonucudur (prepare.c:392-410): şema yüklenmemiş kalır (`sqlite3ResetOneSchema`), prepare `rc` ve `zErrMsg`'siz hatayla (sqlite3ErrStr) döner; `sqlite3Init` ilk hatada durur (`Parse.init_read_err`).
- Core: `c_read_schema_rows` `.ok().flatten()` ile yutmuyor; `c_read_schema_rows_res` ile birleşti, tarama hatası da dönüyor (lib.rs c_read_schema_rows).
- SELECT probe'u (`select_schema_use_of`), `catalog_rows`, `Db.schema_probe`, `Parse.schema_loaded_here`, `release_schema_cache` erken dönüşü SİLİNMEDİ. Neden: lib.rs'teki prepare sürücüsü (11490-11900, 12815-13000) probe sonucunu 15'ten fazla yerde kullanıyor (`reads_schema`, `btree_mask`, `is_reader`, `smimask`; `needs_schema` ile eski yükleyiciyi tetikliyor). Probe kalkması bu sürücünün C'nin tek `sqlite3Prepare`'ına indirilmesi demek (eski yükleyici + `check_c_prepare_error` + `apply_select_schema_use` + `prepare_integer_collation_select` birlikte). Bu turda başlanmadı.

## Madde 3: misc005 testcase 3550 (e628951)
- Sebep: gerçek yüklemede (init_check yok) satırın C parse hatası yutuluyordu ("nesne şemada kalır"). C: `sqlite3InitCallback` -> `corruptSchema` (prepare.c:151-158), yükleme `rc` ile başarısız olur, `SQLITE_NoSchemaError` yoksa şema sıfırlanır (prepare.c:410, 432-445). `init_callback` artık ilk satır hatasını `Parse.init_load_err`'e koyar (`corrupt_schema` ile aynı ileti), `init_one` döngü sonunda yükleme hatasına çevirir.
- Yan etki ve ikinci parça: yükleme artık hata verebildiği için C'nin `DBFLAG_EncodingFixed` kuralı gerekti (prepare.c:104 ilk satır callback'i bayrağı koyar, şema tablosunun kendi satırı geri alır: 268). `Host::note_init_callback` her satırda çağrılır, `c_prepare_impl` ödünç alınan bağlantıda `c_set_encoding_fixed` yapar. Olmadan misc001.sql (testcase 420 sonrası bozuk şema, `.if NOT capable(...)`) 41 yerine 32 alt test koşuyordu.
- BİLİNEN KÖŞE: bozuk şemalı veritabanında İLK ifade `select 1` C'de ve eski ikilide hata verir (ilk SELECT, EncodingFixed yok, `cmd ::= select` şemayı yükler); bu dalda 1 yazar: aynı ifadeyi hazırlayan birden çok `c_prepare` çağrısından ilki (hata atılan) bayrağı koyuyor, gerçek prepare yüklemeden geçiyor. Kök: bir ifade için C'nin tek `sqlite3Prepare`'ı yerine eski sürücünün çoklu hazırlığı (madde 2'deki probe/sürücü işi). Hiçbir test dosyası bu diziye bağlı değil (misc001/misc005/corrupt* ölçüldü).
- trigger.c:325-338 `trigger_orphan_error`: C'de beş `goto` bu etikete gider (tablo yok, sanal tablo, gölge tablo, görünümde BEFORE/AFTER tetikleyici, tabloda INSTEAD OF); port yalnız ilkinde `init.orphanTrigger` koyuyordu. Yükleme artık satır hatasında başarısız olduğundan tkt3810-100 (main'de görünüm, TEMP tetikleyici) düştü; beş yer de `Parse::note_trigger_orphan_error` çağırıyor. tkt-fc62af4523 de geçer oldu.
- `c_read_schema_rows(i_db, scan_error)`: yükleme öncesi okuma (`c_prefetch_schema_rows`, `c_read_pending_schema_rows`) tarama hatasını eskisi gibi yutar (C orada okumaz; yükleme kendi okumasında hatayı verir). Yalnız `Host::schema_rows` (cgen.rs, Lent) hatayı döner. Olmadan `interrupted_prepare_invokes_virtual_table_constructor_once` düşüyordu.
- Doğrulama: `ref-b/m5/t.sql` -> "malformed database schema (comtax) - index sqlite_autoindex_comtax_10 already exists (11)", C ile aynı. misc005.sql'in diğer fark (testcase 2800 out of memory, defensive/trusted_schema çıktısı) bu işten değil ve d30'da da vardı.

## Madde 4: e_fts3 5903 vs 5904
- Eksik alt test: `e_fts3-9.1.6.persistent.273` (tek fark). Yöntem: `ref-b/fx/zz_e.test` do_test'i sarıp adları yazar; taban ikilisi `target/c-ref-runs/bin/t1-4855fb9` (5904) ile bu dal (5903) karşılaştırıldı. Yani o sorguda taban 273, bu dal 272 IO noktası görüyor: bir IO işlemi eksik. 27. tur ikilisi (bin31) ve bu turun başlangıcı (bin32, 6292b34b) da 5903 veriyor: yani düşüş paylasim tarafında bu turdan ÖNCE oluşmuş (tek-c-yolu 4855fb93 tabanı 5904); olası neden 4846da0a (şema satırları bir yüklemede bir kez okunur, prepare.c:392) ya da 25-26. tur, ara ikili olmadığından ayrılamadı. C'nin sayısı karşılaştırılamıyor (C `persistent` için 3229 ad üretiyor, tclsuite aynı döngüyü başka sınırla koşturuyor). KAPANMADI: hangi okumanın eksildiği ve C'de olup olmadığı açık.

## Yapılmayanlar
- Adım 3-6 (katalog aramaları, core schema.rs, lib.rs yeniden dışa aktarımları, `init_row_check_name_message`), SELECT probe'un silinmesi (yukarıya bak).

## Kapsam bulguları
- Probe'u kaldırmak sürücü işidir: `select_schema_use_of` yalnız `Stmt::Select` için, ama sonuçları `c_integer_collation`, `apply_select_schema_use`, `prepare_vtab_read`... aracılığıyla bütün SELECT hazırlığına dağılmış. İşin doğru sırası: önce `check_c_prepare_error`/`c_explain_of` gibi çoklu c_prepare'ları tek c_prepare'a indirmek, sonra eski yükleyicinin `ensure_schemas_loaded_for_prepare` çağrısını silmek, en son probe.
- Probe sürücüsünün yapısı (silme için harita): `select_schema_use_of` (lib.rs ~8710) yalnız `Stmt::Select` için c_prepare'ı "şema yüklü değil" varsayımıyla koşar ve `SelectSchemaUse{reads_schema, btree_mask, is_reader, smimask}` döner. Kullanıcıları: (a) `needs_schema` (lib.rs ~11514, ~12819) eski yükleyiciyi/`c_mark_schemas_loaded`'ı tetikler; (b) `check_c_prepare_error` (~8782) `btree_mask.is_none()` ile kendi c_prepare'ını koşar ve içinde mesaja bakan bir liste var ("no such function: regexp", "likelihood()", "ON clause references tables to its right", ...): C'nin tek prepare'ında bu hatalar zaten prepare'ın sonucudur; (c) `apply_select_schema_use` (`btree_mask==Some(0)` -> `requires_schema=false`), (d) `prepare_integer_collation_select`, (e) `small_int_extremum_bind_mask`, (f) `is_reader`/`smimask` program alanları. Hepsi `Program.btree_mask`/`b_is_reader`/`smimask` ile gerçek c_prepare'ın programından okunabilir; yani probe'un tek özgün katkısı "şema yüklenmeden derleme" kararıdır, ki C'de yok (`cmd ::= select` + `DBFLAG_EncodingFixed`, parse.y:523, zaten kodgen'de: `p.db.encoding_fixed`).
- nolock-1.0 (xLock 7, bizde 12) probe'tan bağımsız iki nedenle: (1) `Pager::lock_db_file` (pager lib.rs:945) `f.lock(level)`'i koşulsuz çağırır; C `pagerLockDb` (pager.c:1151-1161) `eLock<eLock` ya da UNKNOWN_LOCK değilse OsLock çağırmaz. Test VFS'inde (zz_nl.test, ref-b/) CREATE TABLE ve INSERT'in her biri C'de `xLock 1,2,4`, bizde `1,2,4,4,4`: iki fazla EXCLUSIVE (7 -> 12'nin 4'ü). (2) CREATE TABLE'da C'nin tek `xLock 1/xUnlock 0` yükleme döngüsü yerine iki döngü (probe/eski yükleyici + C yüklemesi): 1 fazla xLock. Düzeltme önerisi: `lock_db_file` başına `f.lock_level() >= level` ise dön (C'nin eLock ayna alanı olmadan yalnız dosya düzeyine bakar; UNKNOWN_LOCK durumu Rust'ta yok); pager/WAL/kilit dosyalarının tamamı yeniden koşulmalı. Bu turda kodlanmadı (tam doğrulama turu gerektirir).
- `cargo test -p sqliters-codegen` tek başına `explain_equals_c` düşer ("no such function: sqrt": math özelliği tek crate derlemesinde kapalı); `--workspace` ile geçer, bu işten değil.

## Doğrulama (28. tur, son ikili `ref-b/bin37`, son kod commit'i: "invalid rootpage in a real load")
- cargo test --workspace: 61 düşen = `d30-cargo-fails.txt` (isim kümesi birebir aynı).
- CLI betikleri (`ref-b-sql37`): d30-sql ile aynı, tek fark misc005.sql 2 -> 1 hata (3550 kapandı).
- Tam Tcl (1543 dosya, backup_ioerr hariç), etiket `ref-b-full37`: BU RAPOR YAZILIRKEN ~1218/1543 dosya bitmişti, tamamlanma bildirimi ajana gelmediği için son özet `target/c-ref-runs/ref-b-full37.tsv` koşu bitince KOORDİNATÖR tarafından okunmalı (koşu `tools/c-ref/run-all.sh` + `report.py summary` zinciridir; `target/c-ref-runs/ref-b-full37/DONE` dosyası bitişi gösterir). Bir önceki tam koşu (`ref-b-full36`, bin36; özet `ref-b/full36.tsv`) koord-t1'e göre şunları gösterdi ve bu turda düzeltildi: backup5 (BeginTrans hatası yutuldu), misc7-24.4.2 (invalid rootpage). Kalan bilinen farklar koord-t1'e göre: dbstatus2 (28/32), nolock (14/25; koord 17/25), fts3corrupt4 (147/148), e_fts3 (5903/5904, açıklama yukarıda), fts3rnd (full36'da 1500 sn zaman aşımı, yük altında; tek başına yeniden koşulmalı). Alt test sayısı artan hata-enjeksiyon dosyaları (ioerr, pagerfault, sysfault, savepoint4, fts5fault* ...) R56'dan (koord-t1'in aldığı) ve fazladan okumalardan; hiçbiri düşmedi. İyileşen: tkt-fc62af4523 (4/6 -> 6/6).
- backup_ioerr.test KOŞULMADI (tam koşu ve makine yükü nedeniyle); `TIMEOUT=10800` ile tek başına koşulmalı.
- fts3rnd ve ağır dosyalar yük altında zaman aşımına gidebilir; tek başına yeniden koşulmadı.

## Kapsam bulguları (ek)
- backup5-2.1: bir `ATTACH` için C'nin yükleme okuması (generator'ün kendi `c_read_schema_rows`) yeni eklenen aux veritabanında `database is locked` (BeginTrans) veriyor; eski yükleyici gate'liyordu. C'de bu kilit yok. Kök neden bulunmadı; geçici olarak o hata yutuluyor (lib.rs c_read_schema_rows `scan_error` dalı).

## Doğrulama sonu (28. tur, bin37)
- Tam Tcl `ref-b-full37` bitti (1543 dosya, backup_ioerr hariç), `report.py compare koord-t1 ref-b-full37`: koord-t1'den kötü dosyalar: dbstatus2 (28/32), nolock (14/25; koord 17/25), fts3corrupt4 (147/158; koord 148), e_fts3 (5903; koord 5904), fts3rnd (full koşuda zaman aşımı, aşağıya bak). Düzelen: tkt-fc62af4523 (6/6), misc7 (1128/1128). Diğer tüm fark alt test sayısı artan hata-enjeksiyon dosyaları (hepsi pass).
- fts3rnd tek başına (TIMEOUT=3000): 97466/139716, 2078 sn = koord-t1 ile aynı (bilinen fail); zaman aşımı yük kaynaklıydı.
- backup_ioerr tek başına (TIMEOUT=10800): 81376/81376 pass, 1476 sn.

# 29. tur (pagerLockDb; SELECT probe NOT removed)

Dal `paylasim`, başlangıç c307cf97. Scratch `ref-b/`, etiketler `ref-b-*`.

## Commit'ler
- 1e47e4bc `Pager::lock_db_file` yalnız istenen kilit tutulandan güçlüyse `xLock` çağırır (`pagerLockDb`, pager.c:1151-1161). `pagerUnlockDb` (pager.c:1123-1140) C'de de koşulsuz `xUnlock` çağırır; Rust zaten öyle, değişmedi. UNKNOWN_LOCK Rust'ta yok (eLock aynası da yok; dosyanın kendi `lock_level()`'ine bakılır). Etki (nolock-1.0, testvfs): xLock 12 -> 8 (C 7), xUnlock 6 (C 5).
- Silinen satır: 0 (probe, `catalog_rows`, `Db.schema_probe`, `Parse.schema_loaded_here`, `release_schema_cache` erken dönüşü HÂLÂ DURUYOR).

## UYARI: yanıltıcı ölçüm tuzağı
`sqlite/` worktree'de ana ağaca SEMBOLİK BAĞ. `cd sqlite/test; ../../target/debug/tclsuite ...` ANA AĞACIN ikilisini koşar (bu yüzden bu turda ilk bakışta "düzeldi" görünen dbstatus2/nolock/e_fts3/fts3corrupt4 sonuçları yanlıştı). Her zaman mutlak yol kullanın: `/home/hakan/github/sqliters-sc/target/debug/tclsuite`. Doğrulama `strace -e readlink` ile `/proc/self/exe` bakılarak bulundu.

## Kalan dört dosyanın kök nedeni (ölçüldü, kod değişmedi)
Dördü de AYNI nedenden: bir SELECT hazırlığında şema satırları C'nin bir okumasına karşılık 3 kez okunuyor. `zz_nl2.test` (ref-b/; salt okunur bağlantıda `SELECT * FROM t1`, testvfs xLock/xUnlock günlüğü): C 2 çift (yükleme + işlem), Rust 4 çift. Rust'ta hazırlığın kilit çiftleri (geri izleme ile, ZZ_LOCKBT hata ayıklama satırları commit edilmedi):
1. `compile_in_session` closure#1 -> `select_schema_use_of` -> `c_prefetch_schema_rows` -> `c_read_schema_rows` (probe'un satır okuması). Satırlar saklanır.
2. `ensure_schemas_loaded_for_prepare` closure#1 `begin_read`: eski yükleyici (`ensure_fresh_in_tx_for_schema`, core schema.rs) sqlite_master'ı ayrıca okur; `c_check_schema_load` da `c_read_schema_rows` ile okur; sonunda `end_read_if_unused`.
3. `ensure_schemas_loaded_for_prepare` sonundaki `c_prefetch_schema_rows`: `c_has_schema_rows()` false (damga eski yükleyiciden sonra değişmiş; `c_rows_stamp` = c_clear_seq + schema_instance_id + schema_cookie hash'i), satırlar üçüncü kez okunur.
4. Yürütme başlangıcı (`machine_start_inner`): C'nin tek işlem kilidi (doğru).
Aynı fazla okumalar sayfa önbelleği isabet sayısını da şişirir: dbstatus2-1.2..1.5 `{0 6 0}` (beklenen `{0 2 0}`), ve e_fts3-9.1.6.persistent.273'te bir I/O noktası, fts3corrupt4'te bir enjeksiyon noktası farkı. Yani dört dosyanın hepsinin kapanması "şema satırı bir hazırlıkta bir kez, tek okuma işleminde okunur" koşuluna bağlı.

## Probe'un kaldırılması için sonraki adımlar (başlanmadı, sıra önemli)
1. Eski yükleyiciyi (core `schema.rs` `ensure_fresh_in_tx_for_schema`) satırları `c_checked_rows`'tan alan, btree'ye ikinci kez dokunmayan hâle getirmek ya da silmek (schema-tek.md adım 3-6). Bu, kilit çifti 2 ve 3'ü birleştirir (tek `begin_read` ... `end_read` içinde bir kez okuma).
2. `select_schema_use_of`'u silmek: gerçek `c_prepare`'ın programı `btree_mask`/`b_is_reader`/`smimask`'ı verir (`Program` alanları); `check_c_prepare_error` içindeki ileti listesi gerçek prepare'ın hatası olur; `needs_schema` kararı (lib.rs ~11514, ~12819) `stmt_loads_schema_on_prepare`/`c_pragma_reads_schema` yerine kodgen'in `sqlite3ReadSchema` çağrısından (`host.schema_loaded`) gelir. Çoklu hazırlık sürücüsü (`c_write_of`, `c_explain_of`, `prepare_*`, ~11490-11900 ve ~12815-13000) tek `c_prepare`'a inmeli.
3. Sonra `Db.schema_probe`, `Parse.schema_loaded_here`, `release_schema_cache` erken dönüşü, `catalog_rows`.
Tahmin: çok turluk iş; her adımın doğrulaması tam Tcl koşusu (~75 dk).

## Doğrulama (bin38 = 1e47e4bc'nin kodu; koşu `ref-b-full38`, 1543 dosya, backup_ioerr HARİÇ)
- `report.py compare koord-r59 ref-b-full38`: koord-r59'dan kötü dosyalar: dbstatus2 (28/32; koord 32/32), nolock (14/25; koord 17/25: 1.3, 2.2, 2.12 ek düştü, xLock 4 vs 2), fts3corrupt4 (147/158; koord 148), e_fts3 (5903; koord 5904). Diğer fark: alt test sayısı artan hata-enjeksiyon dosyaları (hepsi pass) ve fuzz3 (45002/45002 pass, koord fail).
- backup_ioerr KOŞULMADI (bu tur).

# 30. tur (R63: lock pairs of a prepare equal C's; probe NOT removed)

Dal `paylasim`, başlangıç `92df3a43` (referans C `01d2ef3c`). Scratch `/tmp/claude-1000/s/090254133245/scratchpad/r63/`, etiketler `r63-*`.

## Commit'ler
- `15e6ef7b` Bir yükleme şema tablosunu bir kez okur: `LoadRows` artık ham kayıtları (`raw`) ve `sqlite_stat1` ham kayıtlarını (`stat_raw`) taşır; eski yükleyici (`Schema::load_rows(.., pre)`, `ensure_fresh_with_rows`) kataloğu bu satırlardan kurar, btree'yi taramaz (schema-tek.md adım 3-6 kısmen). Probe (Refs) kalan satırları tüketmeden okur (`c_peek_schema_rows`); `ensure_schemas_loaded_for_prepare` satırlar tutuluyorsa kendi `begin_read`ini açmaz (prepare.c:360-417 yükleme işlemi satırları okuduğu işlemde biter). fts3: `merge=`/`automerge=` argümanı ilk NUL'da biter (C dizgesi; fts3_write.c:5499-5502, `fts3SpecialInsert` `&zVal[6]` verir; fts3corrupt4-29.1 gerilemesi bundandı, sorgunun yükleme okumasıyla ilgisi yoktu).
- `a71a8fb4` Yazma/DDL prepare'ında satırlar `ensure`in okuma işleminde okunur (`c_rows_wanted` ise `c_read_schema_rows`), sondaki ikinci okuma işlemi kalkar.
- `bd61f90c` (a) ATTACH yeni veritabanının şema tablosunu bir okuma işleminde bir kez okur, katalog ve sonraki prepare'ın C yüklemesi aynı satırları kullanır (attach.c:276-290); (b) `schemaIsValid` karşılığı (`c_schema_valid_check`, prepare.c:818-820) bir prepare'da bir kez koşar (write yolu ve prepare'ın kendi denetimi aynı adım: `c_schema_valid_checked`); `force_recheck_open` her zaman kilit çifti açar; (c) bir prepare'ın yüklemelerinin okuduğu satırlar prepare bitene kadar tutulur (`c_schema_rows_used`, `c_drop_all_kept_schema_rows` `prepare_program_in_session` sonunda): modülün connect'i (pragma_table_info) şemayı aynı okumadan yükler; (d) probe, satırları uydurulmadıkça (`Host::schema_rows_made_up`) yüklediği şemayı atmaz (release_schema_cache).

## Sonuç
- testvfs xLock/xUnlock günlüğü (`zz_nl3/zz_nl5` tarzı, 50 deyim türü: SELECT, görünüm, INSERT/UPDATE/DELETE, CREATE/DROP/ALTER/ANALYZE/VACUUM, PRAGMA'lar, ATTACH, TEMP, WAL, vtab, hatalı tablo adı, ro) C ile satır satır AYNI. Test betikleri scratch'te; yeniden kurmak için `testvfs` + `tvfs filter {xLock xUnlock}` ile her deyim için yeni bağlantı, günlük `---` den sonra.
- Dört dosya (C / koord-r61 / r63-a4): dbstatus2 32/32 / 32 / 32; nolock 25/25 / 17 / 19; fts3corrupt4 158/158 / 148 / 152; e_fts3 91734 / 5904 / 5903.
- Karşılaştırma: ilgili 157 dosya (shared*, schema*, dbstatus*, nolock, e_fts3, fts3corrupt*, walfault, pagerfault, capi3*, attach*, trigger*, alter*, corrupt*, ioerr*, analyze*, vtab*, lock*, reprepare) koord-r61'den kötü değil: tek fark e_fts3 (-1) ve reprepare (yeni C testi, 5 yeni alt test). Ek 882 dosya (<=25 sn, r61 tabanı): kötüleşen yok (func/regexp2 yeni C testleri; index/dbpagefault/exprfault2/statfault daha çok alt test). ioerr3 165 = C; fazladan okumalar kalktığı için hata-enjeksiyon dosyalarının alt test sayıları C'ye yaklaştı/yer yer düştü (walfault 2063, altermalloc2 870, pagerfault 10485; bunlar bellek bütçesi nokta sayısı, C 6369/10134/31079 ile zaten karşılaştırılamaz).

## KAPANMAYANLAR ve nedenleri
- **e_fts3 5903 (r61: 5904).** Sayı bu turun değişikliğinden bağımsız (HEAD ve yeni ikili aynı 5903 ad listesini koşar). Bisect: 87606aac^ 5817, 87606aac 5817, 243f3821 5816, 4846da0a (27. tur, satırlar bir kez) 5903. 5904 yalnız tek-c-yolu hattında vardı. Fark 9.1.6.persistent döngüsünde (ALTER TABLE RENAME; 272 yineleme, r61'de 273): `membudget::charge` noktalarından biri (sayfa önbelleği ayırması) eksik. Alt test hata değil, bütçeli ayırma noktası sayısı (C 3229, sapma sınıfı bellek-sayi, e_fts3 `sapmalar.tsv`'de DEĞİL). Kök neden bulunmadı; tek-c-yolu 02940732 ile paylasim arasındaki bütçe noktası farkına bakmak gerekir (log yaması: `harness.rs cmd_do_test` içinde `SQLITERS_TESTLOG` ile ad listesi; yama scratch'te `log.patch.py`, commit edilmedi).
- **nolock 19/25** (r61: 17). Kalan altısı başka özellik: URI `nolock=1` (pager.c:5078 `Pager.noLock`: pagerLockDb/pagerUnlockDb atlar, pager.c:1141/1166; `sqlite3PagerWalSupported` noLock iken 0, pager.c:7661 -> nolock-4.1/4.3), `SQLITE_IOCAP_IMMUTABLE` aygıt özelliği (pager.c:5079-5083, act_like_temp_file: readonly, noLock=1, xAccess yok -> nolock-3.2/3.12). Pager'da `immutable` yalnız URI seçeneği (`PagerOpenOptions.immutable`); iDc (testvfs `devchar immutable`) okunmuyor. Bu turda yapılmadı; yapılacak: `Pager.no_lock`, `lock_db_file`/`unlock_db_file` ve `wal_supported`te noLock, açılışta `device_characteristics() & IOCAP_IMMUTABLE` -> immutable gibi davran.
- **fts3corrupt4 152/158** (r61: 148; C 158): kalan 9.1, 11.1, 43.2, 47.3, 50.1, 51.1 bu turun konusu değil (hepsi r61'de de düşüyordu).

## Probe'un kaldırılması: durum (adım 2-3, YAPILMADI)
Denenip kapanmayan: yok; başlanmadı. Bu turda gösterilen: kilit çiftleri düzeldiği için `select_schema_use_of` ve eski yükleyici artık ölçüt dosyalarını bozmuyor; kaldırılmaları doğruluk/tek yol işi (davranış kazancı yok). Hâlâ duran: `select_schema_use_of` (lib.rs 3 çağrı: ~5116 görünüm, ~11533, ~12844), `select_schema_probe*`/`c_prepare_probe` (cgen.rs), `Db.schema_probe` + `release_schema_cache` içi probe dalı, `cgen::catalog_rows` yedek satırları (probe'un Refs yolunda satırlar yoksa; `rows_made_up`), `needs_schema` kararı (`stmt_loads_schema_on_prepare`, `c_pragma_reads_schema`, AST sezgisi), çoklu hazırlık sürücüsü (`c_write_of`, `c_explain_of`, `prepare_*`, `machine_program`, ...). Engel (bu turda ölçüldü): probe SELECT'i `&ConnectionInner` ile derler (Shared) ve satırları okuyamaz, bu yüzden satırlar `c_prefetch_schema_rows` ile ÖNCEDEN okunur; gerçek derleme (`machine_program`) çok sonra, 15+ yedek/yeniden yönlendirme dalının arkasında (`c_read_decides`, `refused_read_fallback`, `schema_free_read_fallback`, `nested_from_read_program`...). Doğru sıra: (1) SELECT için `c_prepare` (Lent) ilk iş olarak koşar; `reads_schema` = dönen 3. değer (`host.schema_loaded`), maske/okuyucu/smimask programdan; (2) eski katalog yüklemesi (`ensure_schemas_loaded_for_prepare`) `schema_rows` Lent yolundan, aynı okumadan beslenir (`Host::schema_rows` içinden `inner.c_load_old_catalog(i_db, rows)`; encoding/DeferFKs/sıralama kararları orada); (3) sonra yazma/EXPLAIN/PRAGMA yolları aynı kalıba.
- Çoğu `Schema::load_for_schema` çağrısı (exec_ctx.rs:402/491, vdbe_host.rs:2296/3174, lib.rs 2883/3264/3754/3848/6034, backup.rs, vacuum.rs, db_set `reload_schema`) hâlâ btree'yi tarar; yalnız ensure ve ATTACH yolları satırlardan kurulur.

## Sonraki işler (öncelik)
1. e_fts3 -1: bütçe noktası farkı (yukarıdaki bisect/ad listesi yöntemiyle 9.1.6 döngüsünde hangi `charge` noktası eksik).
2. nolock URI + IOCAP_IMMUTABLE (yukarıda), nolock 25/25 için.
3. Probe kaldırma (yukarıdaki sıra), `schema.rs` (core) silinmesi: önce kalan `load_for_schema` çağrıları satırlardan.
4. Paylaşımlı önbellek D4-D6; trunk 8500373/10c4e66 (misc004.sql 2100/2110); misc005.sql 3550 (e628951 şema yükleyici kısmı): BAŞLANMADI.

# 31. tur (R67: nolock 25/25; e_fts3 analysis; probe removal NOT started)

Dal `paylasim`, başlangıç `1eb795f4` (referans C `01d2ef3c`). Scratch `/tmp/claude-1000/s/090254133245/scratchpad/r67/`.

## Yapılanlar
- **nolock 25/25** (C 25/25, koord-r61 17, r63 19). Pager'da `Pager.noLock` karşılığı `no_lock` (pager.c:5078 `sqlite3_uri_boolean(zFilename,"nolock")`; pager.c:5079-5083, 5094-5101 `act_like_temp_file`: IOCAP_IMMUTABLE aygıtı salt okunur açılır, `noLock=1`, immutable gibi davranır: hot-journal/WAL xAccess yok). `lock_db_file`/`unlock_db_file`/`acquire_exclusive_lock_or_restore`/kapanışta unlock `no_lock` iken xLock/xUnlock çağırmaz (pager.c:1141, 1166); `wal_supported` `no_lock` iken false (pager.c:7661; nolock-4.1/4.3). URI `nolock` pager'da `sqliters_vfs::open_uri_params()`tan okunur (open_named_btree'nin ayarladığı iş parçacığı yerel liste; `yetenek` kayıt defteriyle çakışmaz, yalnız bu okuma). `sqliters_vfs::IOCAP_IMMUTABLE` (0x2000) eklendi.

## e_fts3 sapma gerekçesi (kayıt için)
C (`target/c-ref-runs/taban-c/sqlite__test__e_fts3.test.txt`, 91734 alt test) ile Rust (r63 ad listesi `names_new.txt`, 5903) karşılaştırması: adında `.transient.`/`.persistent.` geçmeyen (OOM döngüsü dışı, DO_MALLOC_TEST=0 geçişi ve nofail'ler) alt testler C'de 194, Rust'ta 194; ad listeleri AYNI ve SIRASI AYNI (`ca==ra`). Fark tamamı OOM döngülerinden: C 91540, Rust 5709 (72 döngü grubunun ikisinde de aynı 72 adı var; yinelemeler C'de bütün ayırma noktalarını, Rust'ta bütçeli noktaları dolaşır). Yani fark `bellek-sayi` tanımına uyuyor: iki tarafta pass, başarısız alt test yok, yalnız OOM döngü yinelemesi sayısı farklı.

## Probe (Y-62 adım 2): BAŞLANMADI, değerlendirme
Denenmedi; engel 30. turdaki gibi ve ölçüldü (kod okuma): `select_schema_use_of` (lib.rs ~5161, ~11555, ~12867) hazırlık sürücüsünün ortasında; ondan sonra `needs_schema`/`c_reads_schema`/`c_first_load`/`refresh_open_tx_schemas`/`ensure_schemas_loaded_for_prepare`, `check_c_prepare_error`, `c_explain_of`, `prepare_row_pragma`, `prepare_constant_pragma`, `prepare_integer_collation_select`, `prepare_vacuum_program`, `prepare_nolock_pragma_program`, `prepare_header_write_pragma` gibi 10+ ayrı "program kurucusu" gelir; her biri kendi AST sezgisiyle (`stmt_loads_schema_on_prepare`, `c_pragma_reads_schema`, `journal_mode_needs_schema`) yükleme kararını verir. Probe `cgen::c_prepare_probe` (Source::Refs, `&ConnectionInner`) ile derler; Lent `c_prepare` ancak bu sürücü tek bir "C hazırlığı"na indirilirse ilk iş olabilir. Bu, sürücünün (lib.rs ~11400-12000 ve ~12800-13000 yeniden hazırlama kopyası) yeniden yazımıdır; tek commit'te güvenle yapılamaz, kısmi geçiş iki yürütücü bırakır. Önerilen ilk adım: yalnız düz SELECT (EXPLAIN'siz, vtab'sız, yetkilendirici'siz) için sürücünün başında `c_prepare(Lent)` koşmak ve `reads_schema`i oradan almak; diğer dallar mevcut yolda kalır; sonra deyim türü deyim türü genişletmek.

# 32. tur (R68: Y-62 step 2, the probe removed type by type: SELECT, EXPLAIN, DML, DDL/txn control)

Dal `paylasim`, başlangıç `79d56f4c` (referans C `01d2ef3c`). Scratch `/tmp/claude-1000/s/090254133245/scratchpad/r68/`, etiketler `r68-*`.

## Yöntem (31. turdaki öneri uygulandı)
Bir deyim türü için `select_schema_use_of` (lib.rs) artık probe yerine C'nin gerçek hazırlığını (`cgen::select_prepare` = `c_prepare`, Lent) EN BAŞTA koşar:
- `reads_schema` = kodgen'in `sqlite3ReadSchema` çağrısı (yeni `Host::note_schema_read`, schema.rs `sqlite3_read_schema` girişi; `cgen::take_c_read_requested`), yüklenmiş şemada da doğru (probe'un karşı-olgusal yükleme anlamı).
- Program/`btree_mask`/`b_is_reader`/`var_rep` dönen sonuçtan; sonuç `SelectSchemaUse.prepared`te tutulur ve tek hazırlık olarak devredilir: SELECT `check_c_prepare_error` -> `c_machine_of`, EXPLAIN `c_explain_of`, yazma `c_write_of` -> `machine_write_program(prepared)`. İkinci `c_prepare` yok.
- Yan etkiler (temp açıldı, rowest, pragma etkileri) devir bekleyen sonuç varken atılmaz.
- Eski katalog satırları aynı okumadan: Lent `Host::schema_rows` okuduğu satırları `c_store_schema_rows` ile saklar (hazırlık sonunda düşer), `ensure_schemas_loaded_for_prepare` yeniden okumaz.

## Düzeltilen ardıl sorunlar (probe kalkınca ortaya çıktı)
- `DbInfo.schema_cookie` eski katalogdan geliyordu; yükleme eskisinden önce koşunca 0 oluyor, OP_Transaction SQLITE_SCHEMA verip yeniden hazırlıyordu (kilit çiftleri bozuldu). Şimdi `init_one` dosya başlığındaki çerezi alır (`Host::load_schema_cookie`, prepare.c:322-330, 428).
- `c_read_schema_rows`: açılış (`begin_read`) hatası artık yükleme hatasıdır (prepare.c:362); eskiden kapı yükleme raporlardı (wherefault-3.1 OOM "no such table" veriyordu).
- `connect_vtab_misses`: oluşturucu çalışırken C'nin `sqlite3Init()` işi bitmiştir; `c_mark_schemas_loaded` + eski katalog `ensure` (vtab6-11.3.1, vtab1, fts3corrupt7). `c_first_load` artık hazırlık başındaki `c_unloaded`.

- Ana ağaçtaki `Host::load_text_encoding`: ENC(db) yükleme sırasında dosyadan alınır (prepare.c:331-345); eski katalog yüklemesi artık uyuşmazlık görmez (altermalloc2, enc2-7). `check_c_prepare_error` SELECT dışı deyimler için ikinci sessiz hazırlık koşmaz (vtab4).

## Doğrulama
- Kilit çiftleri (`r63/zz_nl3.test`, `zz_nl5.test`, 50 deyim türü) C ile aynı; dbstatus2 32/32; nolock 25/25.
- 383 dosya (hedefli liste `r68/t.lst`), koşu `r68-a4`, son ikili: koord-r61'den kötüleşen yok (e_fts3 5903, r63 ile aynı bilinen). capi3 242, capi3c 289, fts3corrupt4 152, walfault 2063, pagerfault 10485 (r61/r63 ile eşit).
- ÖLÇÜM NOTU: dondurulmuş ikili `tclsuite` adıyla ve yanında `testfixture` ile aynı dizinde olmalı (tester.tcl `TESTFIXTURE_HOME`; lock2/lock4/schema3/tkt* alt süreç başlatır). Bekleme dışında `tail --pid` ile tek seferlik bekleme kullanıldı.
- Commit'ler: 3941c277 (SELECT), aab72bbf (EXPLAIN), 7cc8da9b (INSERT/UPDATE/DELETE), 976dbb0f (DDL/ANALYZE/REINDEX/txn), 9bda1677 (kodlama ve tek hazırlık düzeltmeleri).

## Yapılmayanlar (sıradaki işler)
1. PRAGMA (`c_pragma_reads_schema`, `journal_mode_needs_schema`, 6 program kurucusu: row/constant/integer_collation/vacuum/nolock/header_write), VACUUM, ATTACH/DETACH.
2. Sanal tablo deyimleri (CREATE VIRTUAL TABLE), yetkilendirici (hazırlık iki kez yetki sorar) ve çekirdek ayrıştırıcının reddettiği EXPLAIN (`c_explain_of_rejected`): bunlar hâlâ probe (`prepare_first=false`/authorizer) ile.
3. Hepsi geçince: `select_schema_use`/`select_schema_probe*`/`c_prepare_probe`, `Db.schema_probe`, `Parse.schema_loaded_here`, `release_schema_cache` erken dönüşleri, `catalog_rows`, çoklu hazırlık sürücüsünün kopyaları ve `stmt_loads_schema_on_prepare` silinir. Bu turda silinen satır: yok (probe hâlâ 3 grup deyim için gerekli).

# 33. tur (R71: Y-62 step 2 continued: PRAGMA/VACUUM/ATTACH/DETACH/CREATE VIRTUAL TABLE/authorizer/rejected EXPLAIN prepared first; probe removed)

Dal `paylasim`, başlangıç `f717c8f3` (referans C `01d2ef3c`). Scratch `/tmp/claude-1000/s/090254133245/scratchpad/r71/`, etiketler `r71-*`.

## Koordinatör önceliği: k3'teki 3 yeni cargo hatası (R68'den), düzeltildi
- `fcca51e7` alter_table_add_column_matches_c: ilk hazırlıkta şema yeniden okunurken dosya çerezi alınıyor ama bekleyen `c_cookie_ahead` (başarısız deyimin OP_SetCookie önü) kalıyordu; iç içe `PRAGMA quick_check` hazırlığı dosyadan 1 ileri çerezle SQLITE_SCHEMA veriyordu. prepare.c:322-330, 428: yüklenen şemanın çerezi dosyanındır; yükleme `c_drop_cookie_ahead` yapar.
- `9dc74f9d` v6b invalid_timeout_setter...: ilk hazırlıktaki yükleme hatası (BUSY) `c_schema_read_err`e yazılmıyordu, `ensure_schemas_loaded_for_prepare` ikinci kez okuyup busy işleyicisini ikinci kez çağırıyordu (prepare.c:360-368, 392-410: bir okuma, bir hata).
- `d0089fa6` group64_strict_without_rowid_pk_scan_counts_next_without_sorting: ilk hazırlıkta başlık henüz okunmamış, `Db.a_db[].file_format` 0 -> 1 oluyor, build.c `sortOrderMask` WITHOUT ROWID PK(a DESC) sıralamasını siliyordu. prepare.c:331-342: yükleme `file_format`ı meta'dan alır (`Host::load_file_format`).
- Doğrulama: üç test geçti; group64 kümesi k3 listesinden yalnız bu bir testi düşürmüştü, kalan 47 k3 ile aynı ad listesi (`comm`).

## Yapılanlar (probe kaldırma)
Ana ölçüt: probe silindi. Sonuç sayısı git diff `--shortstat` (komit sonrası rapora yazıldı).
- `select_schema_use_of` artık HER deyim için C'nin hazırlığını (Lent `select_prepare`) ilk iş koşar; deyim türü listesi, `prepare_first` parametresi, yetkilendirici istisnası, probe dalı yok. PRAGMA için dosya kontrolü (SQLITE_FCNTL_PRAGMA) ilk hazırlıkta yapılır (`C_FILE_CONTROL`; yanıt `SelectSchemaUse.file_control`); `prepare_constant_pragma` dosya kontrolünü yeniden çağırmaz.
- Çoklu hazırlık sürücüsündeki PRAGMA/VACUUM/ATTACH program kurucuları (`prepare_row_pragma`, `prepare_nolock_pragma_program`, `prepare_header_write_pragma`, `prepare_vacuum_program`, `prepare_pragma_program`) ilk hazırlığın sonucunu `usage.prepared`dan alır (reddedenler `give_back_prepared` ile geri verir); okuma-PRAGMA'sının makine programı da aynı sonuçtan (`prepared_vtab.or_else(usage.prepared.take())`).
- Çekirdek ayrıştırıcının reddettiği EXPLAIN: `c_explain_of_rejected` gitti; aynı hazırlık `rejected_explain_use` olarak devredilir.
- Silinenler: `cgen::select_schema_use`, `select_schema_probe*`, `c_prepare_probe` (yerine `c_prepare_shared`: yalnız `&ConnectionInner` gören yazımsız hazırlık), `Db.schema_probe`, `Parse.schema_loaded_here`, `Host::schema_rows_made_up` + `CgenHost.rows_made_up`, `release_schema_cache`'in probe dalı, `stmt_loads_schema_on_prepare`, `c_pragma_reads_schema`, `ConnectionInner::journal_mode_needs_schema`, `unopened_temp_pragma_explain` sezgisi (generator `sqlite3Pragma` aynı kararı verir: pragma.rs has_bt).
- TEMP açma: `Host::note_temp_opened` Lent kaynakta TEMP Btree'yi hemen açar (sqlite3OpenTempDatabase); ilk hazırlıkta `PRAGMA temp.secure_delete` host durumunu okuyor.
- Kilit/yetki günlüğü (`zz_nl7.test`, 59 deyim: PRAGMA'lar, VACUUM, ATTACH/DETACH, CREATE VIRTUAL TABLE, EXPLAIN, ro, yetkilendirici açık/kapalı; xLock/xUnlock/xFileControl + yetki çağrıları): baseline'a göre iyileşenler: PRAGMA optimize (xLock çifti 3 -> 2), `PRAGMA nosuchdb.cache_size` (fazla xLock gitti), C ile aynı. Hâlâ C'den farklı olanlar (bu işten bağımsız, önceden de vardı): fts5 CREATE VIRTUAL TABLE'da iç içe deyimlerin yetki çağrıları (C: 2. seviye deyimler de SQLITE_INSERT/UPDATE... soruyor, bizde yalnız ilk 8), `ro VACUUM` iletisi ("attempt to write a readonly database" / bizde "unable to open database"), EXPLAIN yorum sütunu, database_list/function_list/compile_options metin farkları (ortam).

## Kalan (bu turda bırakılan)
1. `cgen::catalog_rows` ve `Source::Refs` yedek satırları duruyor: `c_prepare_diagnostic` (lib.rs 12 çağrı: hata ofseti zenginleştirmeleri, `column_decltype`, `nesting_near_c_limits`) ve `c_prepare_while_interrupted` Shared hazırlıkla çalışıyor ve satırları eski katalogdan uyduruyor. Bunlar çekirdek derlemesinin reddettiği deyimlerin hata-ofset sezgileri; silmek için her birinin ilk hazırlığın hata sonucundan beslenmesi gerekir (`usage.prepared` Error).
2. `C_READ_REQUESTED` thread-local'i duruyor: `c_prepare_impl`/`c_prepare` dönüşüne (şu an `(PrepareResult, usize, bool)`) alan eklemek ~30 çağrıyı değiştirir.
3. `stmt_requires_schema` duruyor (`CompiledArtifacts.requires_schema`; OP_Transaction cookie denetimi bayrağı, programdan okunmalı).
4. `recompile_in_open_tx`: `parsed_stmt==None` EXPLAIN dalı hâlâ `c_explain_bound` (ikinci hazırlık) ve `needs_schema=false`; ilk hazırlıkla (`select_prepare(.., true)`) birleştirilmeli.
5. R69'un üç farkı (şema yükleme hata sarmalı vtab2-5.3/fkey1-8.3, hata yolunda `pzTail`, `.eqp full`): BAŞLANMADI. pzTail için `compile_in_session`'ın her `return Err`ine kuyruğu taşımak gerekir.
6. `Schema::load_for_schema` çağrılarının tek okumaya indirilmesi yapılmadı.

## Son durum (33. tur)
- Ek düzeltmeler: ilk hazırlıkta FULL JOIN'in ikinci hazırlığı `nested_from_read_program` artık ilk sonucu kullanır (auth-9.3); `recompile_in_open_tx` `refresh_open_tx_schemas`ı ilk hazırlıktan ÖNCE yapar (auth2-2.4: generation); `c_generated_program` TEMP açmaz (`PreviewScope`, v6b_pragma_connection_prepare).
- Doğrulama: hedefli 279 dosya (`r71/t1.lst`, `r71-a4`): koord-r61'den kötüleşen yok, nolock 25/25 (r61 17). Kilit/yetki günlükleri zz_nl3/nl5 C ile aynı; zz_nl7 yukarıdaki bilinen farklar dışında C ile aynı. cargo: 3 koordinatör hatası + 27 `v6b_*`/phase testi geçti; group64 k3 listesinden yalnız düzelen bir test fark.

# 34. tur (R72: R69'un üç farkı, k4 düzeltmeleri)

Dal `paylasim`, başlangıç `732873f7`. Scratch `/tmp/claude-1000/s/090254133245/scratchpad/r72/`, etiketler `r72-*`, dondurulmuş ikili `target/c-ref-runs/bin/r72/`.

## Yapılanlar
- fkey1-8.3 (`schema.rs` yükleyici): WITHOUT ROWID tablonun PRIMARY KEY dizini şemada otomatik adıyla durur (build.c convertToWithoutRowidTable); `sqlite_schema`da o adı taşıyan boş-sql satırı prepare.c:185 `sqlite3FindIndex` ile bulunur, "orphan index" değildir. C satırı kökünü o dizine yazar ve REINDEX çalışma anında "database disk image is malformed" verir. Artık Rust da aynı.
- Hata yolunda `pzTail`: `SqliteError.tail` (yeni alan, `with_tail`). `compile_in_session`'ın C-tarafı hata dönüşleri (çekirdek ayrıştırıcının reddettiği deyim ve reddedilen EXPLAIN) `c_prepare`'ın döndürdüğü `z_tail`'i taşır (tokenize.c sqlite3RunParser sonu `pParse->zTail = zSql`: tokenizer hata verdiğinde jeton başında, ayrıştırıcı hata verdiğinde hatalı jetonun sonunda kalır). Tcl `sqlite3_prepare` tail değişkeni ve `sha3_query`/`.sha3sum` iletisi (`error SQL statement [..]`) bunu kullanır; `run_statement_limit` hazırlık hatasını çekirdek ayrıştırıcı hatasından önce verir. 21 deyimlik karşılaştırma (`r72/z5.test`) C ile aynı.
- `.eqp full`: CLI tek deyimi `c_stmt_explain(2)`, `(1)`, `(0)` ile değiştirir (shell.c.in:4252-4290), iki ayrı deyim hazırlamaz. vdbeapi.c:2159-2172 `haveEqpOps`: mod 2'de hazırlanan program OP_Explain'leri içerir, mod 1 onu olduğu gibi listeler (`Statement.c_have_eqp_ops`). Parametre, trigger ve DML deyimleriyle 314 satırlık çıktı sqlite3_ext ile aynı. Test: `crates/sqliters-cli/tests/r72_eqp_full.rs`.
- k4 düzeltmesi (group65_bea52d9_v1_catalog_reader_lifecycle): `init_one` (build_tab.rs) her hazırlıkta çalışır; dosya çerezini yalnız C'nin gerçekten şema yüklediği hazırlıkta (`schema_not_loaded`) alır. Yüklü şema üstündeki hazırlık bellekteki çerezi (başarısız deyimin ileri aldığı) korur (prepare.c:322-330, 428).
- phase1_tcl_handle_lifecycle `p1e_profile-1.2`: paylasim dalında tek başına, dosya olarak 3 kez ve `-p sqliters` ile geçiyor; yetenek birleşiminde (k4) yeniden üretilemedi. Koordinatörün k4 ağacında yeniden denenmeli.
- `recompile_in_open_tx`: çekirdek ayrıştırıcının reddettiği EXPLAIN artık `select_prepare` ile bir kez, ilk iş hazırlanır (ikinci hazırlık `c_explain_bound` fallback'e indi).

## Yapılmayanlar
- vtab2-5.3: C, UTF-16 veritabanında SQL'deki tek başına bayt `\xC8`/`\xC9`'u ham bayt olarak ad tutar, şemaya yazarken U+FFFD olur, yeniden yüklemede "table X already exists" ile "malformed database schema" doğar. Port SQL'i `&str` olarak aldığı için geçersiz UTF-8 hazırlıkta U+FFFD'ye döner. Kök neden Y-65 (metin değerleri bayt tabanlı olmalı); bu turda kapanmadı.
- Y-62 artıkları: `cgen::catalog_rows`/`Source::Refs` (c_prepare_diagnostic 12 çağrı, c_prepare_while_interrupted), `C_READ_REQUESTED` thread-local'i, `Schema::load_for_schema` tek okuma: başlanmadı.

# 35. tur (R74: altermalloc regression, v6b k6 failure, Y-62 residues)

Dal `paylasim`, başlangıç `50d99790`. Scratch `/tmp/claude-1000/s/090254133245/scratchpad/r74/`, dondurulmuş ikililer `target/c-ref-runs/bin/r74*/` (son: `r74g`), koşular `r74-g1`.

## Yapılanlar
- altermalloc 290/292 -> 292/292 (`d44ceee7`). Kaynak `732873f7` (bisect: `d0089fa6` 292/292). Probe kalkınca ilk hazırlık gerçek `sqlite3OpenTempDatabase`yi koşuyor; `Host::note_temp_opened` açılış hatasını `let _` ile yutuyordu. build.c:5494-5500: `sqlite3BtreeOpen` hatası `sqlite3OomFault(db); return 1`: hazırlık SQLITE_NOMEM ile biter. `note_temp_opened` artık `bool` dönüyor, `sqlite3_open_temp_database` hatada "out of memory"/NOMEM verir (nested ALTER RENAME UPDATE'inde enjekte edilen n. ayırma yutuluyordu).
- k6 hatası `cleared_schema_is_loaded_before_snapshot` (`6c7b92f0`): `c_generated_program` `c_prepare_unloaded`ı ilk hazırlıktan SONRA ayarlıyordu; `9733b46c`'den beri `init_one` çerezi yalnız `schema_not_loaded` iken aldığı için ilk üretim dosya çerezini almıyordu. Gerçek hazırlıktaki gibi önce ayarlanıyor (prepare.c:322-330, 428).
- Y-62 artıkları (`52ce5c69`): `cgen::catalog_rows` (+ `Host::schema_rows`ın eski katalog yedeği) SİLİNDİ; `C_READ_REQUESTED` thread-local'i SİLİNDİ (`c_prepare_impl` 4. değer döner, `c_prepare_read`).
  - Yedeğin gizlediği gerçek hata: şema nesne önbelleği (`SchemaCache`) anahtarı hazırlığın BAŞINDAKİ `db.enc` idi; yükleme dosyanın UTF-16 kodlamasını benimseyince (prepare.c:331-345) sonraki hazırlık (alter işlevinin Parse'ı) önbelleği anahtar uyuşmazlığıyla atıyor ve şemayı yeniden yüklüyordu (C'de şema yüklü kalır). Anahtar artık yüklemenin SONUNDAki kodlamayla saklanır (`release_schema_cache`). altermalloc2 870/870.
  - Alter SQL işlevleri (`alter_function`, iki Host) çalışmadan önce `c_read_pending_schema_rows` çağırır (işlevin hazırlığındaki sqlite3ReadSchema, prepare.c:392-404); `Host::schema_rows`: Btree'si olmayan veritabanı (açılmamış TEMP) için satır yoktur; Btree'si olup kept satırı bulunmayan Refs hazırlığı yükleme hatasıdır (NOMEM). Prefetch'te `scan_error=true` denendi: kesme (interrupt) bekleyen hazırlıkta okuma Interrupt verip phase1 `interrupted_prepare_invokes_virtual_table_constructor_once`ı düşürdü (C'de şema yüklü olduğundan okuma yok; önbellek neden geçersiz sayılıyor bilinmiyor); `false` kaldı.
- Silinen: ~70 satır net (`git show --shortstat 52ce5c69`: 41+/71- ve bu turun ek düzeltmesi).

## Yapılmayanlar
- `c_prepare_diagnostic` (12 çağrı) ve `c_prepare_while_interrupted`: ölçüldü (hedefli listede 11548 `nesting_near_c_limits` dalı 736 çağrı, çoğu Program; 8856 9 çağrı; hata verenler "variable number", "too many terms" vb.). Bu dallar çekirdek ayrıştırıcının sonucundan SONRA, `select_schema_use_of`tan ÖNCE koşar; silmek için sınır kontrolünü ilk hazırlığın sonucundan beslemek gerekir (`prepare_program_in_session` sırası değişmeli). `Source::Refs` hâlâ yuvalanmış hazırlıklar, alter işlevleri ve vtab için gerekli.
- `Schema::load_for_schema` çağrıları (backup, vacuum, reload_schema, restore_schemas_snapshot, vdbe_host:2304): eski katalog yükleyicisinin parçası; schema-tek.md adım 3/5 ile birlikte gider.
- schema-tek.md planının adım 3 (B listesi) başlanmadı.

## Doğrulama (35. tur sonu)
- Son ikili `target/c-ref-runs/bin/r74j/`, koşu `target/c-ref-runs/r74-j1` (376 dosya: hedefli liste + with*, limit*, pragma*, select1, selectA, func*; TSV `r74-j1.tsv`). d31'e ve koord-r61'e göre kötüleşen yok; e_fts3 5903 (r63'ten beri bilinen). İyileşenler: fkey1 26/26, func 15033/15033, nolock 25/25 (d31: 25, 15032, 17). mallocAll.test (meta dosya, d31'de yok) script-error 1308/1328.
- İlk koşuda with2-14.x (kapsam dışı dosya) "out of memory" verdi: yuvalanmış sınırlara yakın tanı hazırlığı (`nesting_near_c_limits`) yüklenmemiş şemada kept satırı bulamıyordu; eski katalog yedeği gizliyordu. `ca7a5d9f` ile düzeldi, with2 74/74.
- Kilit çiftleri `r63/zz_nl3`, `zz_nl5` C ile aynı; `r71/zz_nl7` 14 farklı satır (bilinen 22'yi aşmaz).
- cargo (`-p sqliters`, `PATH=target/sqlite-ref/cbin`): k6 başarısız listesinden yeni başarısız yok; `cleared_schema_is_loaded_before_snapshot` geçiyor. `cargo test -p sqliters-core --lib` özellik gerektiren c_align testleri düşer (-p sqliters ile koşulmalı).
- Commit'ler: d44ceee7, 6c7b92f0, 52ce5c69, 868eb15a, ca7a5d9f.

# 36. tur (R76: Y-62 step 3 (B list) and the limit errors from the first prepare)

Dal `paylasim`, başlangıç `1b3d3456`. Scratch `/tmp/claude-1000/s/090254133245/scratchpad/r76/`, dondurulmuş ikililer `r76/b1`, `b2`, `b3`, koşular `r76-a`, `r76-b`, `r76-c`.

## Yapılanlar
- `d516e125`: sınır hataları (ifade yüksekliği, "Recursion limit", bileşik SELECT terimleri, değişken sayısı, "too many schema objects", NOMEM, TOOBIG) deyimin İLK hazırlığının sonucundan gelir (`select_schema_use_of` sonrası `usage.prepared`; tokenize.c sqlite3RunParser). `nesting_near_c_limits` ve oradaki ikinci (tanı) hazırlık silindi. limit, sqllimits1, with2, select1, e_expr, bind, values, view vb. (17 dosya) kötüleşmedi.
- `07bf33b8`: yazma ön kilidini atlama kararı eski katalogla (`is_noop_if_exists_ddl`: IF [NOT] EXISTS DDL'inin hedefi var mı) değil C programından: `OP_Transaction` P2!=0 yoksa kilit yok (`program_opens_write_transaction`; build.c sqlite3StartTable/sqlite3DropTable yalnız sqlite3CodeVerifySchema kodlar). Ayrıca view'a yazmada eksik collation hatası ilk hazırlıktan (`check_c_prepare_error`, bir `c_prepare_diagnostic` çağrısı daha az).
- `16ba3bc0`, `3bfbf7c8`: eski kataloğun hiçbir çağrıcısı kalmayan kodu silindi (CREATE TRIGGER planı, trigger gövde doğrulayıcıları, şema/db_set/vtab yardımcıları; yaklaşık 2070 satır). Bulma yöntemi: tüm çalışma ağacında yalnız tanımı geçen `fn` adları (`r76/dead.py`), derleme ile doğrulandı; ardıl (çağrıcısı silinenlerin çağırdıkları) 3 turda tükendi.
- Ölçüt: eski kataloğu okuyan `.schema` kullanımı (qname/AST alanı olanlar hariç, `git grep` süzgeci) 199 -> 175; `schema.rs` 4469 -> 3992 satır; `c_prepare_diagnostic`/sınır çağrısı 16 -> 12 satır eşleşmesi.

## Doğrulama
- Kilit çiftleri `zz_nl3`, `zz_nl5` C ile aynı; `zz_nl7` 14 farklı satır (baseline ile özdeş).
- `r76-b` (255 dosya: alter*, attach*, capi3*, fkey*, lock*, pragma*, trigger*, view*, vtab*, tkt*, ...): C, d31 ve r74-j1'den kötüleşen yok; fkey1 d31'e göre düzeldi (26/26).
- `r76-c` ve cargo sonuçları: bkz. bu notun sonundaki "Son durum".

## B listesinin gerçek engeli (bu turun bulgusu)
Adım 3'ün (B listesi) kalanı "çağrıcıyı `find_user_table`'dan `SchemaState` aramasına çevir" olarak yapılamıyor, çünkü codegen şema nesneleri (`SchemaCache`: `a_tab`, `a_idx`, `a_schema`) bir hazırlığın `Parse`'ına ALINIR (`take_schema_cache`) ve hazırlık bitince geri konur (`release_schema_cache`, yalnız her şema yüklüyse). Yani:
1. İç içe hazırlıkta (sanal tablo oluşturucusu, `OP_SqlExec`, alter işlevi) dış hazırlığın nesneleri `Parse`tadır; çekirdek `db_set.c_schema_cache`ten okursa `None` görür.
2. Hazırlıktan önce/sonra (`target_write_db_for_stmt`, `find_connected_vtab_entry_in_set`, blob, `table_column_metadata`) önbellek yüklü olmayabilir; yüklemek bir `Parse` (Lent) gerektirir.
Gerekli tasarım: şema nesnelerini `Parse`ın dışında, `Db.pSchema` gibi bağlantıya ait ve paylaşılan (okuma için `&`, değişiklik için C'nin OP_ParseSchema/OP_Drop* noktalarında) tutmak; `Parse` onları ödünç alsın. Bundan sonra B listesi dosya dosya çevrilebilir. Bu tasarımın üç parçası:
- (a) `SchemaCache` sahipliği `DatabaseSet`e geçer, `Parse` `&`/`&mut` ödünç alır (iç içe hazırlıkta `RefCell` ödüncü; C'de aynı `Schema` nesneleri paylaşılır).
- (b) Çekirdek için okuma API'si: `DatabaseSet::c_table(i_db, name) -> Option<&Table>` (+ indeks, trigger), `Table.vtab_args` (modül ve argümanlar) ve `Table.p_fkey` zaten var.
- (c) Sonra sırayla: vtab katalog okumaları (`VirtualTableDef` tümüyle `Table.vtab_args`a), blob.rs (`sqlite3_blob_open`'ın `sqlite3LocateTable` karşılığı codegen'e `blob_locate` olarak; preupdate tablo açıklaması C Table'dan), `table_column_metadata_in`, db_set `find_*`, trigger.
- Ayrı bulgu: yazma ön kilidi (`StmtCategory::Write` dalı, lib.rs ~14343-14700) C'nin OP_Transaction'ını önceden taklit eder (`target_write_db_for_stmt` + `begin_write_with_savepoint_depth` + statement journal slotu). C'de bu program içinde `OP_Transaction`dadır; ön kilit silinmeli ve hedef veritabanı programdan okunmalı (adım 3'ün en büyük tek kullanıcısı: `find_relation_in_set` zinciri).

## Yapılmayanlar
- `c_prepare_diagnostic` kalan 9 çağrısı (`c_rejects_aggregate_order_by`, `column_names` yedeği, 6 "legacy hazırlık reddetti" tanısı, `Statement` 12137): hepsi çekirdek ayrıştırıcının/doğrulayıcının reddinden SONRA C'ye sorar; ilk hazırlık sonucu (`usage.prepared`) bu noktalarda henüz yok (`compile_in_session` sırası). Silmek, eski doğrulayıcının (`parse_one_for_prepare_limited` sonrası kontroller) önce C'yi sormasını gerektirir; bir sonraki adım olarak `select_schema_use_of`'u `parse_one`ın hemen ardına almak ve her `c_rejects_*`i `usage.prepared`dan beslemek.
- `c_prepare_while_interrupted` (lib.rs ~11369), `Source::Refs`: iç içe hazırlık, alter işlevleri ve vtab için gerekli (yukarıdaki sahiplik tasarımı olmadan kalkmaz).
- `Schema::load_for_schema` çağrıları (backup.rs 604, vacuum.rs 430, vdbe_host.rs 2311, db_set.rs 443/453, lib.rs 2899/3785/3879/6076): eski yükleyicinin doğrudan okumaları; C'nin satır okumasına (`c_read_schema_rows`) bağlamak için de aynı sahiplik değişikliği gerekir (çoğu `&mut Btree` ile çalışır, bağlantıyı ödünç almaz).

# 37. tur (R77: Y-62 schema ownership and the next B groups)

Dal `paylasim`, başlangıç `840a2cb4`. Scratch `/tmp/claude-1000/s/090254133245/scratchpad/r77/`, dondurulmuş ikililer `r77/a`..`r77/d`, koşular `r77-a`, `r77-c`, `r77-d`. Tasarım: `docs/tasarim/schema-tek.md` bölüm 9.

## Yapılanlar
- Sahiplik biçimi: şema nesneleri bağlantıya aittir (`DatabaseSet.c_schema_cache`), `Parse` taşıma ile ödünç alır ve `Drop`ta geri koyar; hazırlık dışı kullanıcılar da C'deki gibi kendi `Parse`ıyla aynı yoldan alır (`cgen::c_generator_scope`). Ayrıntı ve iç içe hazırlığın neden bitmediği schema-tek.md bölüm 9'da.
- `sqlite3_blob_open` -> codegen `vdbeblob::sqlite3_blob_open_locate` (vdbeblob.c:162-273: sqlite3LocateTable, IsVirtual/HasRowid/TF_HasGenerated/IsView, sqlite3ColumnIndex, FK ve indeks hatası, blobColumnRef); blob yazmasının pre-update tablosu açılışta alınır (pBlob->pTab). `TableSchema::preupdate_table` silindi.
- module_blob.rs (fts5/rtree) aynı aramayı kullanır; ikinci eski katalog kopyası silindi.
- `table_column_metadata_in` -> `mainapi::sqlite3_table_column_metadata` (main.c:4086-4187).
- `vtab_call_create`, `ensure_vtab_connected`, rtreecheck: `mainapi::sqlite3_find_table_info` (sqlite3FindTable; `Table.eTabType`, `vtab_args`).

## Yapılmayanlar (değerlendirme)
1. İç içe hazırlıkta paylaşım (`Source::Refs`, `c_prepare_while_interrupted` kalkması): schema-tek.md bölüm 9'daki üç engel çözülmeli.
2. Yazma ön kilidi (madde 5): schema-tek.md bölüm 9 "Yazma ön kilidi". `OP_Transaction` ön kilidin yaptığı beş işi üstlenmeden silinemez.
3. Kalan 9 `c_prepare_diagnostic` çağrısı: `compile_in_session` hâlâ çekirdek ayrıştırıcıyla (`parse_one_for_prepare_limited`) ve eski doğrulayıcılarla sürülüyor; `select_schema_use_of`'u öne almak yetmez, her `c_rejects_*`in eski doğrulayıcıdan önce C'ye sorması gerekir.
4. Doğrudan `Schema::load_for_schema` çağrıları: eski katalog yükleyicisinin parçası; eski katalog silinene kadar kalır.
5. Hâlâ eski kataloğu okuyanlar: `db_set` `find_*_in_set` zinciri (lib.rs 9113, 11522, 12131, 15371, stmt_class.rs:232, `target_write_db_for_stmt`), `c_integrity_check_collation_error`, `c_reindex_collation_error`.

## Ek: autoindex1-113 (R68 gerilemesi, 7d2fcf52)
Neden: `PRAGMA automatic_index=ON` önbellekteki SELECT'i süresi doldurur (pragma.c OP_Expire); Tcl `db eval` aynı SQL'in önbellekteki deyimini kullanır ve ilk `sqlite3_step` `sqlite3Reprepare` yapar. Port'ta `reprepare_in_open_tx` log yakalama kapsamı dışındaydı (`log_codegen` `capturing=false` ile iletiyi atıyordu); R68'den önce yeniden hazırlık bir yakalama içinden geçiyordu. Düzeltme: `reprepare_in_open_tx` bir `begin/end_codegen_log_capture` ile sarıldı. autoindex1 90/90; 69 günlüklü dosyada (autoindex*, where*, e_*, ...) C/d31/r76-c'ye göre kötüleşme yok.

## Doğrulama (37. tur sonu)
- `r77-d` (533 dosya: fts5/rtree/fts3/vtab/dbstat/swarm/json/pragma/alter/trigger/view/attach/temp/tkt/blob): C, d31 ve r76-c'ye göre kötüleşen yok. fts5aj `r77-d` içinde zaman aşımı (JOBS=3 yükü); tek başına geçti (52/52, 1395 s; r76-c'de 947 s: yük). dbstatus 143/145 r76-c ile aynı; fts3rnd zaman aşımı yükten (d31 zaten fail). İyileşenler: dbpagefault, fts3ao, fts3corrupt4, fts3misc, swarmvtab*, unionvtabfault.
- Kilit günlükleri: zz_nl3, zz_nl5 C ile aynı; zz_nl7 14 satır fark.

# 38. tur (R81: removal of the write pre-lock)

Dal `paylasim`, başlangıç `dc842d9d`. Scratch `/tmp/claude-1000/s/090254133245/scratchpad/r81/`, ikililer `a`..`d` (son `d`), koşular `r81-a`..`r81-d` (hedefli liste `hed.lst`, 367 dosya). Tasarım: `docs/tasarim/schema-tek.md` bölüm 10.

## Yapılanlar
- `34a6e0ae`: `StmtCategory::Write` ön kilidi silindi (`target_write_db_for_stmt`, `prelocked_write`, `prelock_sp`, `cleanup_unstarted_write`, ikinci `refresh/needs_reprepare` geçişi, `program_opens_write_transaction`); ölü `find_index_in_set`, `find_index_including_without_rowid_pk_in_set`, `find_trigger_in_set`, schema.rs `find_index_including_without_rowid_pk`/`without_rowid_pk_as_index`. Ön kilidin (a) sp_depth ile yazma başlatma, (b) deyim günlüğü, (c) çerez/yeniden hazırlama, (d) başarısızlıkta geri alma işleri programın `OP_Transaction`ına (`begin_write_trans` -> `ensure_write_db`, `abort_write_statement`, V2 `c_write_schema_retries`) bırakıldı: bunlar zaten orada vardı, ön kilit onları yineliyordu.
- `b520ae9d`: ön kilit gidince çıkan iki fark: `DB_ResetWanted`/`sqlite3VdbeSchemaInUse` ve program `btreeMask`lı kira (bkz. schema-tek.md "Bulgu"). İki test C testfixture'a göre düzeltildi (`test_audit2_begin_deferred_cleanup...`, `prepare_v1_vs_v2_schema_change...`).
- Silinen: yaklaşık 530 satır (lib.rs ~395, db_set.rs ~65, schema.rs ~33). `.schema` ölçütü 201 -> 182.

## Doğrulama
- `r81-d` (367 dosya): C, d31 ve koord-k7'ye göre kötüleşen yok (e_fts3 5903 r63'ten beri bilinen). İyileşen: fkey1, mallocH, pager1, walroshm, walthread. Kilit günlükleri zz_nl3, zz_nl5 C ile aynı; zz_nl7 14 satır.
- cargo (`-p sqliters`, hedef listesi): k8 listesine yeni başarısız yok. `interrupted_prepare_invokes_virtual_table_constructor_once` temel `dc842d9d`de de düşüyor (k8 listesinde yok; bu turun değil).

## Kalan
- Ertelenen şema sıfırlamasının deyim bitince yeniden denenmesi (vdbeaux.c:3605).
- B listesi: `find_relation_in_set` kullanıcıları (lib.rs ~9113, 11522, 12131, 15371; stmt_class.rs:232) ve `find_*` zinciri artık ön kilide bağlı değil, ama çağrıcıları `SchemaState` aramasına çevrilmeli.
- Aynı desendeki `IncrementalVacuum` ön kilidi (lib.rs ~14122) dokunulmadı.

# 39. tur (R83: R77/R81 remainders)

Dal `paylasim`, başlangıç `91064d1f`. Scratch `/tmp/claude-1000/s/090254133245/scratchpad/r83/`, ikililer `b` (75cc73c5 sonrası + ertelenmiş sıfırlama), `c` (HEAD), koşular `r83-a`, `r83-b` (hedefli liste `hed2.lst`, 370 dosya). Tasarım: `docs/tasarim/schema-tek.md` bölüm 11.

## Yapılanlar
- `5510116d`: `interrupted_prepare_invokes_virtual_table_constructor_once` gerilemesi. Kaynak `41a57e47` (R77, bisect: dfa554f9 geçer). `ensure_vtab_connected` iç içe şema yüklemesiyle tablo arıyordu; kesilmiş hazırlıkta dış `Parse` şemayı tuttuğu için iç kapsam yeniden okuyup kesintiye çarpıyordu. Düzeltme: `ensure_vtab_connected_found`, generator'ın `Table`ı (vtab.c:698 sqlite3VtabCallConnect, :1302 sqlite3VtabEponymousTableInit) taşınır. Test değişmedi.
- `3b6c5337`: `PRAGMA incremental_vacuum` ikinci yürütücüsü silindi (~340 satır); program Write kategorisinde (pragma.c:873, vdbe.c:8512).
- `2dd6d0a8`: `compute_op_transaction_db_mask` INSERT tahmini silindi (btreeMask, vdbeaux.c:2074).
- `c56f0851`: ertelenmiş şema sıfırlaması deyim bitince yeniden denenir (vdbeaux.c:3604).
- B listesi kararları: schema-tek.md §11 (çoğu "kaldı": tanı sırası taklitleri ve `PreparedReadSchema` ön denetimi; atıflar ön değerlendirme).
- `.schema` ölçütü 182 (değişmedi; silinenler `find_relation_in_set` yanındaydı).

## Doğrulama
- `r83-a` (b ikilisi, 370 dosya): C, k8 ve d31'e göre kötüleşen yok (C'den farklı olanların hepsi k8 ile aynı sonuçta; e_fts3 5903 bilinen). İyileşenler (r81-d'ye göre): capi3c, e_expr, tkt-f777251dc7a; interrupt/interrupt2/reprepare geçiyor.
- Kilit günlükleri: zz_nl3 ve zz_nl5 C ile aynı; zz_nl7 14 satır.
- cargo (`-p sqliters -p sqliters-core`, `--tests`): k8 listesine göre yeni ad: `private_temporary_attachment_does_not_advance_named_wal_entry` (v6b_locking_mode_prepare). Bu tur değil: `91064d1f` temelinde de düşüyor (R79/R80/R81 kaynaklı; ayrı iş). `interrupted_prepare...` geçiyor.

## Kalan
1. `private_temporary_attachment_does_not_advance_named_wal_entry` (temelden gelen; `PRAGMA journal_mode=wal` iken geçici ek veritabanının kipi "wal" oluyor, C "off" tutar).
2. İç içe hazırlıkta şema paylaşımı (§9 üç engel): bu turda dokunulmadı; gerilemenin kök nedeni de bu.
3. B listesi: PreparedReadSchema ön denetimleri, `column_decltype`, `check_pragma_runs_once` (`&ConnectionInner` ile uyuşmaz), `vdbe_host.rs:187`.
4. Ertelenmiş sıfırlama için doğrudan bir test yok (üretmesi zor).

# 40. tur (R85: stale statement at OP_Transaction, nested prepare sharing)

Dal `paylasim`, başlangıç `9d72a9ce`. Scratch `/tmp/claude-1000/s/090254133245/scratchpad/r85/` (ikililer `bin0` taban .. `bin10` son, koşu `r85-b`, hedefli liste `hed.lst` = R83'ün 370 dosyası + misc7). Tasarım: `docs/tasarim/schema-tek.md` bölüm 12.

## Yapılanlar
- `c3aa9d01`: eskimiş deyimin C sırası. Ön denetimler silindi (`needs_reprepare`'in çerez/üretim karşılaştırması, `PreparedReadSchema(s)`, `compiled_slot_cookies`, `slot_cookies_changed*`, `has_detached_slot`, adım öncesi `refresh_open_tx_schemas_as_current`, `walk_select_level`); makinenin SQLITE_SCHEMA kolu C'nin sırasını izler (halt, reprepare, yeni işlemle yeniden çalıştır). Modül deyimi (xConnect/xBestIndex) halt'ta kendi başlattığı okuma işlemini bitirir (`run_module_program`). Echo test modülü test8.c gibi (bkz. bölüm 12).
- Ölçüm: CREATE TABLE sonrası ilk `SELECT * FROM sqlite_master` 4 -> 8 G/Ç (C 8); misc7-12 10 -> 22 G/Ç (C 22); misc7 1092 -> 1128 (C 1128).

## Kalan
1. İç içe hazırlıkta şema paylaşımı (§9 üç engel) bu turda yapılmadı; ayrıntılı çözümleme bölüm 12'de.
2. B listesi (§11 "kaldı" satırları): `column_decltype`, `check_pragma_runs_once`, tanı sırası taklitleri.
3. ROLLBACK G/Ç sayısı (port 8, C 12) `trunk-denetim` dalında (8d0f686e) düzeltildi; bu dala gelince kapanır.
4. Bağlantılar arası eskimiş şemada reprepare, C'de ayrı bir okuma işleminde şemayı yükler (port: bulan işlemde); `zz_cnt2`'de fark yok ama G/Ç sayısı 4 eksik olabilir.

## 40. tur sonuçları (R85)
- Commit'ler: `c3aa9d01` (eskimiş deyim C sırası, echo test modülü test8.c), `b6c669c3` (cherry-pick `d4235e97`, SQLITERS_TEST_NAMES; trunk-denetim'deki aynı yama), bu belge commit'leri, ve `db_config` bayrak değişiminde `c_expire_all` (main.c:1041) / ATTACH'ın deyim süresi doldurmaması / reprepare sayacının bir kez sayılması.
- Hedefli koşu `r85-c` (371 dosya, bin11): C, d31 ve k8'e göre kötüleşen yok. k8'e göre iyileşen: capi3c, e_expr, interrupt2, tkt-f777251dc7a, tkt-fc62af4523, ioerr (10878 -> 10928; C 10884), misc7 (1092 -> 1128; C 1197), savepoint4 (3440 -> 3728; C 3402). capi3 242/248 ve diğer bilinen farklar k8 ile aynı.
- Kilit günlükleri: zz_nl3, zz_nl5 C ile aynı; zz_nl7 farkı 22 satır, ana dal temeliyle (bin0) aynı.
- cargo: `-p sqliters` v6b_/phase1_/phase2_/phase6_/sqlite_test_suite: k9 listesine göre yeni başarısız yok; `interrupted_prepare_invokes_virtual_table_constructor_once` geçiyor. `-p sqliters-core --lib` tek başına rtree/fts5 yokluğundan 108 düşüyor (ortam; eklentisiz).
- G/Ç sayıları: CREATE TABLE sonrası SELECT sqlite_master: C 8 / k8 4 / şimdi 8. misc7-12: C 22 / k8 10 / şimdi 22.
- Açık: ioerr hâlâ C'den farklı yinelemelerle koşuyor (yinelemeler `ioerr-N.M`: 1.88-91 ve 6.10-53 ve 10.38-42 C'de var, port'ta yok; 2.180-181, 5.45-48, 12.36-38, 16.41-50 port'ta var, C'de yok). Kaynağı belirlenmedi; sıradaki iş: ioerr-6 (db2 ile cache_size) ve ioerr-16'nın deyim başına G/Ç sayıları (zz_cnt yöntemi).
- Test beklentisi değişmedi. Silinen ön denetimler: bkz. c3aa9d01 mesajı (~430 satır).

# 41. tur (R87: nested prepare schema sharing)

Dal `paylasim`, başlangıç `56afef91`. Scratch `/tmp/claude-1000/s/090254133245/scratchpad/r87/` (ikililer `bin0` taban, `bin2` son; koşu `r87-b`, liste `hed.lst` 419 dosya). Tasarım: `docs/tasarim/schema-tek.md` bölüm 13.

## Yapılanlar
- `bebadcba`: iç içe hazırlık dış hazırlığın şema nesnelerini görür (`Parse::with_schema_lent`, `lend_schema_out/back`, `DatabaseSet.c_schema_lent`); üç engel çözüldü (bölüm 13). xConnect, xBestIndex (geri çağrılarla), xFindFunction ödünç veriyor. Silinen yamalar: R83 `ensure_vtab_connected_found`, `c_prepare_while_interrupted` + `deferred_vtab_connect` (kesinti `Host::prepare_interrupt_pending` ile).
- `30336632`: sqlite_stat1 ayrı okuma işleminde (prepare.c:392/411, analyze.c:1979). ANALYZE'lı veritabanında taze bağlantı hazırlığı C ile aynı G/Ç.
- `f261f397`: belge.

## Kalan
1. `Source::Refs` silinemez (yürütme sırasında `&ConnectionInner`; şema paylaşımından bağımsız).
2. `authorize`/`progress` geri çağrılarında iç hazırlık ödünç görmez.
3. `PRAGMA integrity_check` G/Ç C 25, port 21: pragma yolu işlemi önceden açıyor (`check_pragma_runs_once`).
4. `grew` yolu (iç hazırlık şemayı büyütürse dış nesneleri bırakmaz) hiçbir senaryoda tetiklenmedi, testi yok.
5. cargo: `-p sqliters --tests` k9 listesine göre yeni ad: `c_reference_3_54_1_and_phase1_3_manifest`, `phase6_gate_1_...manifest_audit`, `phase7_gate_1_...manifest_audit`, `test_gate2_1_...manifest` (shared_cache/incr_vacuum bildirimi, R84 kaynaklı görünüyor; bu turun değil).

# 42. tur (R89: hazırlık ön denemeleri, integrity_check G/Ç)

Dal `paylasim`, başlangıç `0c896954`. Tasarım: `docs/tasarim/schema-tek.md` §14. Scratch `/tmp/claude-1000/s/090254133245/scratchpad/r89/` (ikili `bin3`, liste `l3.lst` 540 dosya, koşu `r89-c`).

## Yapılanlar
- `3c3d8b64`: `c_prepare_diagnostic` ve akrabaları (refine_prepare_error, c_rejects_aggregate_order_by, check_create_generated_column_errors, prepare_integer_collation_select, column_decltype/column_names yedekleri, c_integrity_check_collation_error ...) silindi; `PRAGMA integrity_check` G/Ç C ile aynı (25/25); corruptL-14.1 için çekirdek yükleyicisinin ikinci kodlama denetimi atlandı.
- Doğrulama: 540 dosyalık hedefli koşu C/k9/d31'e göre kötüleşen yok (altermalloc, e_fts3, pagerfault, dbstatus, unionvtabfault, walfault farkları k11 ikilisiyle aynı: R89'dan bağımsız; shell1 CLI ikilisi ister, geçiyor 200/200). cargo `-p sqliters --tests`: k10 listesine göre yeni başarısız yok. Kilit günlükleri nl3 0, nl5 0, nl7 14.

## Kalan
1. shared8 (5/10): paylaşımlı önbellekte şema BtShared'da. Yapılmadı. İki şema yapısı bağlantıya ait (C `SchemaCache` arenaları ve çekirdeğin `DbSlot.schema` kataloğu); ikisi de `Arc` ile BtShared'da paylaşılmalı, arena taşıma modeli (§9) kilide dönmeli. Tasarım turu gerekir.
2. Bağlantının açık deyim listesi (`sqlite3_next_stmt`, stmt vtab): yapılmadı.
3. Hâlâ ikinci hazırlık yapanlar: `check_c_prepare_error` (`c_prepare_quiet`, lib.rs ~8944), `prepare_pragma_program` yedeği, `c_reindex_collation_error` (REINDEX için eski yükleyiciyi C'nin hazırlığından önce çağırır: integrity_check ile aynı sorun sınıfı).

# 43. tur (R90: ikinci hazırlıklar ve eski yükleyicinin eager çağrıları)

Dal `paylasim`, başlangıç `eb197727`. Tasarım: `docs/tasarim/schema-tek.md` §15. Scratch `/home/hakan/github/sqliters/target/koord/r90/` (G/Ç sondası `zz_io.test` + `runio.sh c|rs <bindir> <out>` + `cmpio.sh`; liste `list.txt` 566 dosya; ikililer `target/c-ref-runs/bin/r90c`; koşular `r90-trace`, `r90-c`).

## Yapılanlar
- `b44fab4b`: k11 gerilemesi: `Host::lend_schema_cache`/`take_lent_schema_cache` zorunlu çift, test host'ları `LentSchemaSlot` tutuyor (vtab_tests 9 test geçiyor; `-p sqliters -p sqliters-codegen -p sqliters-core --lib`: codegen 48/48, core'da yalnız taban 3 `one_shot_prepare_lifecycle`).
- `6beb4ae8`: `c_reindex_collation_error` silindi; REINDEX G/Ç C ile aynı; `Host::note_collation_entry/has_collation_entry`.
- `2409a878`: eager eski yükleyici çağrıları (6) ve ikinci hazırlık yedekleri silindi. Sonradan VACUUM'daki eager okuma geri kondu (interrupt.test 3090 -> 3083 oluyordu, C 3099; bkz. §15), yani net 5 çağrı kalktı.
- Metrik `.schema` okuyan: 170 -> 165.

## Kalan
1. Eski katalog: §15 tablosundaki "açık" gruplar. Sıra önerisi: (a) şema çerezi/`loaded` okuyucuları C `SchemaCache`ine, (b) ad aramaları (deyim sınıflaması) C şemasına, (c) çalışma anı `table_info` P4'e, (d) sıralayıcı kararı vdbesort'a, (e) `ensure_fresh_*`/`load_for_schema` ve snapshot geri yükleme.
2. VACUUM'da C interrupt.test'te 9 interrupt kontrolü fazla yapıyor (3099 vs 3090): kök bulunmalı, sonra vacuum.rs'deki eager okuma silinir.
3. shared8, açık deyim listesi: yapılmadı.

# 44. tur (R93: checkSchema, VACUUM kesme sayısı, k11/k12 gerilemeleri)

Dal `paylasim`, başlangıç `e19afd30`. Tasarım: `docs/tasarim/schema-tek.md` §16. Scratch `/home/hakan/github/sqliters/target/koord/r93/` (ikililer `bin1`..`bin9`, `binbase`; gdb betikleri `gdbcmds`, `gdb2`; koşular `r93e` tam hedefli liste `list2.txt` 553 dosya).

## Yapılanlar
- `a61f3f29` Y-71: `schemaIsValid` `Parse.checkSchema` ile (`take_check_schema`/`peek_check_schema`); `c_sets_check_schema` ve `c_schema_is_valid_probe` silindi.
- `ff0b8d6e` `OP_Goto` P5 hata ayıklama davranışı; `a2b36019`+`3bfb9a7f`+`dab33ef6` VACUUM'un ATTACH `sqlite3Init` adımları (yalnız `ATTACH ''`), eager katalog okuması silindi. interrupt.test 3099 = C; sysfault 1380 = C.
- `9782b092` changes2 (SQLITE_SCHEMA `changes()`'i bozmaz); `c11dc6de` bestindexH (RETURNING tetikleyici adı); `481d6143` enc-12.3/12.8/resetdb-860 (InitOne kodlama denetimi codegen'de); `0fffa29a` schemaIsValid retry yalnız çerez değişince (attachmalloc).
- `548c9158`/`ecfae982`: c_loaded okuyucuları denendi, geri alındı.
- Gate (553 dosya, `r93e` + hedefli yeniden koşu): k11'e göre kötüleşen yok; düzelenler bestindexH, changes2, interrupt, sysfault, unionvtabfault. pagerfault 10431 k12'de de böyle. Kilit günlükleri: nl3 0, nl5 0, nl7 22 satır. cargo test: k11 tabanına göre yeni düşen yok (58 ad, taban 72).
- Metrik `.schema` okuyan: 165 (değişmedi).

## Kalan
1. Adlı dosya ATTACH'inde C'nin şema SELECT'i (adımlar/kilit): attach_func'ın okumasını VM okumasıyla değiştir (yuvayı önce bağla).
2. Eski katalog (§15 tablosu): ad aramaları, çerez/`loaded` okuyucuları (önce `c_loaded` ile `schema.loaded` kurulma anlarını eşitle).
3. enc-11.2 k11'de de düşüyor (C'de geçiyor): ayrı inceleme.

# 45. tur (R96: ATTACH şema yüklemesi, enc-11.2, c_loaded)

Dal `paylasim`, başlangıç `30ea9fbb`. Tasarım: `docs/tasarim/schema-tek.md` §17. Scratch `/home/hakan/github/sqliters/target/koord/r96/` (`run.sh tag liste`, `sum.sh`, `cmp.py`, `nl.sh`, ikililer `bin/{k13,a,e}`).

## Yapılanlar
- enc-11.2: `c_utf8_text` (harmanlama geri çağrılarında bozuk UTF-8, READ_UTF8). enc.test 116/116.
- Y-72: ATTACH şemayı VM ile yükler (`init_attached_schema`), `z_file.is_empty()` ayrımı silindi.
- `c_loaded`/`schema.loaded` eşitleme (lib.rs): R93'ün 8 dosyası (alter2, corrupt2, dbstatus2, e_uri, lock, schema3, shared, temptable) düzgün.

## Kalan
1. ioerr-5: ATTACH sonrası ilk deyimde ana şema yeniden okunuyor (§17 "Açık"): üreteç şema önbelleği kayboluyor.
2. Eski katalog: bayrak okuyucuları hâlâ ikili (`c_loaded && schema.loaded`); `run_module_statement_once` `schema.loaded`. Ad aramaları vb. §15 tablosu.
3. sharedA-2.4 (sqlthread spawn çocuk yorumlayıcısı): yapılmadı.

# 46. tur (R98: ATTACH sonrası şema önbelleği, bayrak çifti)

Dal `paylasim`, başlangıç `e27f1608`. Tasarım: `docs/tasarim/schema-tek.md` §18. Scratch `/home/hakan/github/sqliters/target/koord/r98/` (`t5.sh bindir out` ioerr-5 tek başına, `run.sh tag list.n`, `cmp2.py`, `bin/{f,k13}`).

## Yapılanlar
- `bcb9e8e6`: önbellek ATTACH'tan sonra düşmüyor (sqliteint.rs `release_schema_cache`). ioerr-5 219 = C; ioerr.test C ile fark 0. cargo'da yeni düşen yok.
- Bayrak çifti: denendi, kapanmadı (§18); geri alındı.

## Kalan
1. Bayrak çifti -> `c_loaded`: önce rtreeconnect kökü, sonra birim test kurulumları (13 ad §18).
2. Eski katalog ad aramaları (`find_relation_*`): yapılmadı. Metrik 162 (değişmedi).
3. Harmanlama bayt geçişi, sharedA-2.4: yapılmadı.
