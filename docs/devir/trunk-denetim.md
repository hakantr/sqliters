# Trunk denetimi (Y-64), tur 1: `y64-src.txt`

Dal `trunk-denetim` (taban `tek-c-yolu` 810de590), referans C e524460b. Birimler: C trunk'ın first-parent değişiklikleri, `5752022..5af112c`, `src/` (shell.c.in, treeview.c, test*.c, os_win*, tclsqlite.c hariç), en eskiden yeniye, 326 birim.

## Kanıt kademeleri (sütun "kanıt")

1. **port edildi**: bu turda port edildi; commit sütununda.
2. **port'ta var, kaynakta anılır**: Rust kaynağında C commit kimliği yorumda geçer (dosya:satır). Koşulun C ile eşit olduğu bu turda yalnız örneklemeyle okundu (fc96a3c, a32ed5c, 4226522, 9de75a1 parçaları, c1ee4b4, 0ccc01d, 03c38c9'un select.c kısmı, 27eb88c, d8ab154); geri kalanı işaretin doğruluğuna dayanır.
3. **port'ta var, test**: birimin dokunduğu test dosyalarının hepsi `koord-t1` ile `taban-c`'de aynı sonucu veriyor (dosya düzeyinde aynı). Alt test düzeyinde aynılık değil; yeni alt testler bu dosyalardadır.
4. **port'ta var, sonda**: SQL sondası C CLI (`sqlite/bld/sqlite3`, EXPLAIN için `sqlite3_ext`) ile Rust CLI'da koşuldu, çıktı aynı: a1 (3863fd3, 0168a3f, 99774ca), a2 (4242856, dd8f6a7, 17f128f), a3 (alter), b1 (696155a, 732a2f0), b4 (0bb1247), inreg (9d1806e), jtree/gcw/dt24/j1/d1/pg1/pi (json, date, pragma), mbi (5bab74a, ac429ff).
5. **belirlenmedi**: kanıt yok; sonraki tur (aşağıda).

## Bu turda bulunan ve kapatılan açıklar (dal commit'leri)

| commit | C | düzeltme | kapanan test |
|---|---|---|---|
| a1c0181f | 18347d8, 3cf9363 (d7e0a47) | `log(B,X)`: ikinci argümanın türü, yalnız `b==0.0` durdurur | func7 74/74 (func7-220) |
| a26825e6 | e23390d, b5ee55d (+9d7c5b1 koşulu) | indeksli ifadede sabit `-1` döner; kısmi indeks sabiti `okConstFactor=0` | indexexpr1 144/144, indexA 158/158 |
| 26b3c22f | (d8ab154 testi misc004.sql 1211/1221 ile ortaya çıktı) | `writefile()` TEXT baytlarını olduğu gibi yazar (Y-65 ile ilgili) | misc004.sql 1211, 1221 |
| 3517bef9 | 7ee00cd (ext/misc/series.c) | `ORDER BY rowid/value` tüketilir, başka sütunda LIMIT/OFFSET düşer | misc001.sql 610 |
| 5749f68d | ef3e33c | DEFAULT (CAST(blob AS TEXT)) veritabanı kodlamasıyla | sonda pbom, trunk_denetim.rs |
| e737732a | 03c38c9 (window.c) | pencere yeniden yazımında toplam derinliği (`op2==walkerDepth`) | window1 355/355 (T-03: 59.1.1, 80.4, 81.1) |
| 07603644 | 449144b | `substr(x'',..)` sıfır uzunluklu blob | substr 106/106 (substr-7.1..7.3) |
| 9f32c63f | d9a1b4d | yedekleme sürerken `PRAGMA temp_store` hatası (`db_set.rs`, paylasim alanı, 7 satır) | backup 873/873 |

Her biri için odaklı test `tests/trunk_denetim.rs` içindedir (6 test; backup için Tcl alt testleri).

## Kalan, port'a yazılmayan

- **8500373 / 10c4e66** (vtab.c, ext shared-cache): paylaşımlı önbellekte sanal tablo yazısı gölge tablolarını kilitlemeli; misc004.sql 2100/2110. **kaldı (paylasim alanı)**.
- **0a4a0aa**: C `MemPage.isInit`'i temizliyor; port'ta MemPage yok, sayfa yükleme denetimi `page.rs:909`. corruptH 1.3/2.3/3.3 ile ilgili olabilir. **kaldı (btree-esit alanı)**.
- **PERCENTILE CLI'da kayıtlı değil** (27eb88c'nin percentile.rs kısmı port'ta var, ama CLI `register_percentile_functions` çağırmıyor, `compile_options`'ta `ENABLE_PERCENTILE` yok): misc004.sql 2000-2004. Özellik düzeni işi (OZELLIKLER `configure-cli`).
- **BYTECODE_VTAB** (3044c8b, 617b873): `tables_used`/`bytecode` yok. Özellik gelince.
- misc005.sql 3550 (e628951, önceki devir notu) paylasim alanında bekliyor.

## Bayat beklenti dosyası

`crates/sqliters-codegen/src/explain_cases.txt` (346 durum, 273'ü hata dışı) güncel C ikilisiyle (`sqlite3_ext -cmd '.explain off'`) yeniden üretildi, **13 durum farklı**:
- 9 durum: bileşik SELECT'te `Compare ... k(1,)` yerine `k(1,B)` (bd27afc/fa4cadf);
- 3 durum: en sağdaki işleci UNION ALL olan bileşikler tamamen farklı program (multiSelectOrderBy yolu, fa4cadf), 164-243 satır fark;
- 1 durum çıktı biçimi (`Blob` P4 kaçışı, karşılaştırma yapıntısı) ve çok deyimli girdi (yapıntı).
Dosya bu dalda **değiştirilmedi**: fa4cadf port'u `yetenek` dalında ve o dal dosyayı yenileyecek; burada yenilemek `explain_equals_c`'yi (taban: geçiyor) kırar. Birleştirmeden sonra dosya C ikilisinden yeniden üretilmeli, yukarıdaki 13 durum karşılaştırma listesidir. Başka `*cases*.txt` yok.

## Tablo

| # | birim | tarih | konu | C dosyaları | sınıf | kanıt | port commit |
|---|---|---|---|---|---|---|---|
| 1 | fc96a3c | 2026-10-09 | Add the tree-tracker optimization. | M expr.c(2) sqliteInt.h(4) vdbe.c(33) where.c(11) whereInt.h(1) wherec | port'ta var | crates/sqliters-codegen/src/wherecode.rs:974 find_no_match_continuation; where_.rs addrDeleteCont; vdbe.rs:6003 OpenAutoindex hint |  |
| 2 | d76e14d | 2026-10-10 | Add comments to help remind developers to keep the table of optimization disable bit value | - sqliteInt.h(8) | geçerli değil | yalnız yorum (sqliteInt.h opt tablosu) |  |
| 3 | a32ed5c | 2026-10-10 | Minor refinements to the TreeTracker (aka "JoinMiss") optimization. | - wherecode.c(19) | port'ta var | wherecode.rs:1026 JoinMiss denetimi koşullardan sonra (C wherecode.c:1607) |  |
| 4 | 4c7729a | 2026-10-10 | New extension ext/misc/optname.c provides the canonical mapping between optimization bitma | - sqliteInt.h(82) | port'ta var | crates/sqliters-core/src/misc_ext/optname.rs |  |
| 5 | 6e35c19 | 2026-10-10 | Merge branch-3.54 fixes into trunk. | M sqliteInt.h(1) vdbeaux.c(6) | geçerli değil | szOpAlloc: Op dizisi artık bayt sayımı, port Op dizisini Vec tutar (hayalet bayt yok) |  |
| 6 | c5115c7 | 2026-10-12 | Merge fixes from branch-3.54 | M json.c(7) select.c(4) where.c(10) | port'ta var | dokunulan testler C ile aynı (koord-t1==taban-c): joinI.test:ID json102.test:ID orderby1.test:ID |  |
| 7 | 9d7c5b1 | 2026-10-12 | Merge recent branch-3.54 fixes into trunk. | M expr.c(14) select.c(2) | port'ta var (sonradan e23390d ile değişti) | expr.c:4902 koşulu e23390d ile değişti | a26825e6 |
| 8 | 9de75a1 | 2026-10-12 | Merge fixes from branch-3.54 onto trunk. | M expr.c(30) os_unix.c(41) vdbeapi.c(25) vdbeaux.c(6) | port'ta var | testler C ile aynı: aggorderby.test:ID mmapleak.test:ID reprepare.test:ID subtype2.test:ID testrunner_data.tcl:- |  |
| 9 | 264c92b | 2026-10-12 | Speed up substr() for the common case of ASCII text. | M func.c(22) | geçerli değil | performans (ASCII hızlı yolu), sonuç aynı |  |
| 10 | 4226522 | 2026-10-13 | Fix the implementation of Tree-Tracker. [bugs:/info/2026-10-13T02:17:32Z/Bug 2026-10-13T02 | - expr.c(2) sqliteInt.h(1) wherecode.c(12) | port'ta var | wherecode.rs:1034-1050 (sqlite3ExprIsTableConstant döngüsü) |  |
| 11 | 5bab74a | 2026-10-13 | Merge the latest fixes on branch-3.54 into trunk | M vdbe.c(13) | port'ta var | testler C ile aynı: intpkey.test:ID modeA.sql:- |  |
| 12 | 39315a4 | 2026-10-13 | Enhancements to the partial-index constraint reuse logic of check-in [8d4160910d651246] to | - where.c(60) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/where_.rs:2218 |  |
| 13 | cf95559 | 2026-10-13 | Merge all recent branch-3.54 fixes into trunk | M vdbeaux.c(1) | port'ta var | dokunulan testler C ile aynı (koord-t1==taban-c): fts5tok1.test:ID fts5tok2.test:ID |  |
| 14 | 9919c36 | 2026-10-13 | Avoid incorrectly marking an index used by an OR-scan as a covering index leading to an "i | - where.c(4) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/where_.rs:2471 |  |
| 15 | b99380f | 2026-10-14 | Reduce per-cell bookkeeping in balance_nonroot. Use an advancing destination pointer in wh | M btree.c(13) | geçerli değil | performans (balance_nonroot) |  |
| 16 | 9d1806e | 2026-10-14 | Merge bug fix from branch-3.54 into trunk. | M expr.c(8) | port'ta var | dokunulan testler C ile aynı (koord-t1==taban-c): rowvalue.test:ID |  |
| 17 | 77a30f6 | 2026-10-14 | Ensure the internal DBFLAG_SchemaKnownOk flag is always cleared after a database schema is | M build.c(1) | port'ta var | dokunulan testler C ile aynı (koord-t1==taban-c): bestindexG.test:ID |  |
| 18 | 2023a2b | 2026-10-14 | Fix json_tree() when it is given a root that ends with an array index so that it returns t | - json.c(7) | port'ta var | dokunulan testler C ile aynı (koord-t1==taban-c): json501.test:ID |  |
| 19 | fb0878a | 2026-10-14 | Fix indexes on typeless generated columns that pull from REAL columns so that they correct | - delete.c(5) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/delete.rs:642 |  |
| 20 | 90687aa | 2026-10-14 | Ensure the correct collation sequence is used for expressions like "a IN (SELECT b COLLATE | - where.c(12) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/where_.rs:175 |  |
| 21 | e9183c5 | 2026-10-15 | Merge the 24:00:00 fix from branch-3.54 into trunk | M date.c(49) | port'ta var | dokunulan testler C ile aynı (koord-t1==taban-c): date.test:ID |  |
| 22 | c2d796b | 2026-10-15 | Remove code that is no longer reachable after [bbdd13370de93035].  Add an assert() to veri | - expr.c(3) | geçerli değil | erişilemez kod + assert |  |
| 23 | e4facb4 | 2026-10-15 | When a single loop uses an IN(...) expression and a LIKE/GLOB expression with an index, ne | - where.c(28) wherecode.c(17) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/where_.rs:5522, sqliters-codegen/src/wherecode.rs:1359 |  |
| 24 | 4132f00 | 2026-10-15 | Fix a missing term on an assert() added by the previous check-in. | - where.c(8) | geçerli değil | assert |  |
| 25 | ef3e33c | 2026-10-15 | Fix DEFAULT so that BLOB values cast to text use the database encoding. [bugs:/info/2026-1 | - vdbemem.c(1) | port edildi | vdbemem.c:1932 pVal->enc = enc | 5749f68d (build_tab.rs value_from_expr) |
| 26 | 8351ef7 | 2026-10-15 | Avoid a spurious corruption report in some cases when processing an ORDER BY .. NULLS LAST | - where.c(9) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/where_.rs:3888 |  |
| 27 | 14913b9 | 2026-10-15 | Avoid a crash processing "ORDER BY rowid NULLS LAST" introduced by the previous commit. | - where.c(7) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/where_.rs:3743, sqliters-codegen/src/where_.rs:3888 |  |
| 28 | 848cad0 | 2026-10-15 | Deal with harmless 32-bit integer overflow on parameters to some extension SQL functions.  | - func.c(12) | port'ta var | kaynakta C kimliği anılır: sqliters-core/src/misc_ext/decimal.rs:614, sqliters-core/src/misc_ext/decimal.rs:701 |  |
| 29 | b495f75 | 2026-10-16 | New optimizations to GLOB/LIKE and to mutex locking on shared-cache. | M btmutex.c(6) func.c(11) | geçerli değil | performans (LIKE ön eleme, btmutex noSharedCache) |  |
| 30 | 6c2d8c8 | 2026-10-16 | Avoid unnecessary zero-length calls to memmove(). | M btree.c(4) | geçerli değil | performans (memmove) |  |
| 31 | 88c7cc0 | 2026-10-16 | Fix a problem handling zero-length strings in some cases in group_concat() when it is used | - func.c(2) | port'ta var | dokunulan testler C ile aynı (koord-t1==taban-c): windowE.test:ID |  |
| 32 | 7fd436e | 2026-10-16 | Fix a problem with reading large UTF16 strings with a BOM out of the VDBE column cache. [b | - vdbe.c(10) vdbemem.c(17) | belirlenmedi (sonraki tur) | UTF-16 BOM + sütun önbelleği (vdbe.c:798-810, vdbemem.c); sonda yazılmadı |  |
| 33 | 34e5f2e | 2026-10-16 | Add two new assert()s to document invariants within selectExpander(). | - select.c(2) | geçerli değil | assert |  |
| 34 | 3bc2ad3 | 2026-10-17 | Merge the latest fixes from branch-3.54 onto trunk. | M vdbeapi.c(12) | belirlenmedi (sonraki tur) | vdbeapi.c C API (bind/BOM); yalnız C API yüzeyi, sonda yok |  |
| 35 | 3bce126 | 2026-10-17 | Fix 24:00:00 rounding of dates with negative years. [forum:/info/2026-10-17T12:57:32Z/Foru | - date.c(3) | port'ta var | kaynakta C kimliği anılır: sqliters-vdbe/src/date.rs:355 |  |
| 36 | d7e0a47 | 2026-10-18 | Merge recent branch-3.54 fixes into trunk | M func.c(2) select.c(10) | port edildi (18347d8 logFunc) | func.c:2631-2643; func7-220 | a1c0181f (func_c.rs) |
| 37 | e58a5a9 | 2026-10-18 | Limit the size of the second argument of the (testing use only) SQL function fpdecode() to | - func.c(1) util.c(5) | port'ta var | dokunulan testler C ile aynı (koord-t1==taban-c): fpconv1.test:ID |  |
| 38 | dac1b8d | 2026-10-18 | Add the SQLITE_LIMIT_CTES option to sqlite3_limit().  The default is 50K. Setting to zero  | - main.c(4) select.c(6) sqlite.h.in(10) sqliteInt.h(2) sqliteLimit.h(2 | port'ta var | kaynakta C kimliği anılır: sqliters-cli/src/dotcmd.rs:76, sqliters-codegen/src/consts.rs:465 |  |
| 39 | b1f3151 | 2026-10-18 | If terms on the SELECT on the RHS of a vector IN are removed, then the subquery cannot be  | - wherecode.c(3) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/wherecode.rs:491 |  |
| 40 | 58626f6 | 2026-10-18 | Merge branch-3.54 fixes into trunk | M where.c(2) | belirlenmedi (sonraki tur) | where.c(2 satır); sonda yok |  |
| 41 | ea1e275 | 2026-10-19 | Merge the latest branch-3.54 fixes onto trunk | M json.c(7) select.c(39) update.c(12) | port'ta var | testler C ile aynı: rbu3.test:ID json501.test:ID modeA.sql:- selectE.test:ID sqldiff1.test:ID |  |
| 42 | 17f128f | 2026-10-20 | Fix an adverse interaction between triggers changing a table that uses ON DELETE SET NULL  | - fkey.c(7) sqliteInt.h(1) trigger.c(1) | port'ta var | sonda a2 (ON DELETE SET NULL + tetik) C ile aynı |  |
| 43 | 1f3e5e7 | 2026-10-20 | Merge the latest branch-3.54 fixes into trunk | M alter.c(10) | belirlenmedi (sonraki tur) | testler/kanıt yok: sessionfault2.test:DIFF(pass/5347/5347|pass/852/852) sessionrebase2.test:ID malloc_common. |  |
| 44 | 1f3577b | 2026-10-20 | Remove an ALWAYS() that can sometimes be true when using sqlite3_collation_needed() and dr | - whereexpr.c(2) | geçerli değil | ALWAYS() makrosu |  |
| 45 | 5484850 | 2026-10-20 | Minor fix to ALTER TABLE RENAME COLUMN so that it works on TEMP tables. [bugs:/info/2026-1 | - alter.c(15) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/alter.rs:495 |  |
| 46 | bf1c107 | 2026-10-20 | Fix ALTER TABLE RENAME so that it works on triggers that contain UPSERT. [bugs:/info/2026- | - resolve.c(3) | port'ta var | dokunulan testler C ile aynı (koord-t1==taban-c): alter4.test:ID |  |
| 47 | 3863fd3 | 2026-10-20 | Do not allow a simplified constant expression (example: "123 ISNULL" &rarr; "1") to be use | - expr.c(28) parse.y(6) resolve.c(6) | port'ta var | dokunulan testler C ile aynı (koord-t1==taban-c): orderby1.test:ID |  |
| 48 | a6f89b9 | 2026-10-20 | Add an extra sqlite3MemoryBarrier() call in sqlite3_initialize() to avoid a race condition | - mutex.c(6) | geçerli değil | iş parçacığı bellek bariyeri (C mutex) |  |
| 49 | 5eb5ab7 | 2026-10-20 | Provide auto-init for the sqlite3_cancel_auto_extension(). [bugs:/info/2026-10-20T13:51:06 | - loadext.c(35) | geçerli değil | sqlite3_cancel_auto_extension C API, port yüzeyinde yok |  |
| 50 | 2f0c895 | 2026-10-20 | Fix the sqlite3_carray_bind() interface so that it works with SQLITE_TRANSIENT and an arra | - carray.c(4) | port'ta var | dokunulan testler C ile aynı (koord-t1==taban-c): carray02.test:ID |  |
| 51 | 03c38c9 | 2026-10-20 | Merge branch-3.54 fixes into trunk | M btree.c(6) select.c(6) vdbemem.c(11) window.c(28) | port edildi (window.c kısmı; btree/select/vdbemem kısımları port'ta var) | window.c:757-778,849-851,959-969,1008-1012; select.rs:312-330 convertCompound; window1 355/355 | e737732a |
| 52 | bd27afc | 2026-10-20 | Be sure to use the correct collating sequence when doing a balanced merge of a four-way or | - select.c(15) | port edildi (başka dal) | yetenek 415808af/9b9bd06c (merge1 16/16) | yetenek |
| 53 | 3e97799 | 2026-10-20 | Change the sqlite3_serialize() interface to return a NULL pointer if the database is file- | - memdb.c(9) sqlite.h.in(2) | geçerli değil | sqlite3_serialize C API (G/Ç hatasında NULL); memdb1 farkı 3.54 öncesi (memdb1-830) |  |
| 54 | b6b600a | 2026-10-21 | Improvements to vtab handling of SAVEPOINT. | M vtab.c(12) | port'ta var | dokunulan testler C ile aynı (koord-t1==taban-c): fts5savepoint.test:ID rtree1.test:ID fts3aa.test:ID |  |
| 55 | 23b355f | 2026-10-21 | If a reprepare fails in sqlite3_stmt_explain(), do not leave the prepared statement in an  | - vdbeapi.c(7) | geçerli değil | sqlite3_stmt_explain C API, port yüzeyinde yok |  |
| 56 | 4242856 | 2026-10-21 | Ensure that all (parent_key = child_key) comparisons performed as part of foreign key proc | - fkey.c(76) | port'ta var | dokunulan testler C ile aynı (koord-t1==taban-c): fkey8.test:ID |  |
| 57 | dd8f6a7 | 2026-10-21 | Allow the foreign key code to use child indexes even when there are affinity mismatches be | M fkey.c(143) | port'ta var | dokunulan testler C ile aynı (koord-t1==taban-c): fkey8.test:ID |  |
| 58 | 0168a3f | 2026-10-21 | Mark the AND optimization as "not-a-real-0-or-1" so as not to confuse ORDER BY and GROUP B | - expr.c(5) | port'ta var | sonda a1 (AND/ORDER BY/GROUP BY) C ile aynı |  |
| 59 | 99774ca | 2026-10-21 | Make the NOT INDEXED key phrase work for WITHOUT ROWID tables. [bugs:/info/2026-10-21T17:4 | - where.c(20) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/where_.rs:2307, sqliters-codegen/src/where_.rs:2333 |  |
| 60 | ac429ff | 2026-10-21 | Index lookup of an integer column using value -9223372036854775808.0 now works. [bugs:/inf | - vdbe.c(4) vdbeInt.h(2) vdbemem.c(28) | port'ta var | dokunulan testler C ile aynı (koord-t1==taban-c): tkt3922.test:ID |  |
| 61 | bc766d9 | 2026-10-22 | Merge branch-3.54 fixes into trunk | M vdbeapi.c(3) vdbemem.c(4) | port'ta var | dokunulan testler C ile aynı (koord-t1==taban-c): fts5simple.test:ID |  |
| 62 | 7c2cb02 | 2026-10-22 | Improve ALTER TABLE DROP CONSTRAINT so that it is better able to deal with some corner cas | - alter.c(47) | port'ta var | dokunulan testler C ile aynı (koord-t1==taban-c): altercons.test:ID altercons3.test:ID |  |
| 63 | 31ebfdf | 2026-10-22 | Performance improvements in PRAGMA integrity_check and in materialized CTEs. | M pragma.c(8) select.c(10) | belirlenmedi (sonraki tur) | integrity_check sayaçları (perf) + CTE OP_Once/OP_NullRow (EXPLAIN farkı olabilir): select.c:8255-8266 |  |
| 64 | 02225da | 2026-10-23 | Ensure that all content that is copied into the -shm file during recovery has been initial | - wal.c(1) | port'ta var | dokunulan testler C ile aynı (koord-t1==taban-c): walcksum.test:ID |  |
| 65 | 38fff5f | 2026-10-23 | Cap the sleep time for sqlite3_sleep() at 2147483 milliseconds to avoid overflowing the mi | - main.c(9) sqlite.h.in(4) | geçerli değil | sqlite3_sleep C API sınırı |  |
| 66 | 0ccc01d | 2026-10-23 | Fix query planner error in the case of a multi-index OR on a WITHOUT ROWID table where the | - wherecode.c(4) | port'ta var | dokunulan testler C ile aynı (koord-t1==taban-c): seekscan1.test:ID |  |
| 67 | 0bb1247 | 2026-10-23 | Follow documented behavior when casting a zeroblob() to text on a UTF-16 database. [bugs:/ | - vdbeapi.c(2) | port'ta var | sonda b4 (UTF-16 zeroblob/blob->text) C ile aynı; zeroblob.test farkı test düzeneği (sqlite3_max_blobsize) |  |
| 68 | 1778ff4 | 2026-10-23 | Merge BOM handling fixes. | M sqlite.h.in(4) sqliteInt.h(5) vdbe.c(10) vdbeapi.c(6) vdbemem.c(25) | belirlenmedi (sonraki tur) | testler/kanıt yok: recover1.test:DIFF(pass/141/141|fail/139/141) bind2.test:ID |  |
| 69 | 19e832b | 2026-10-24 | Merge WAL race condition fixes from branch-3.54 | M wal.c(46) | belirlenmedi (sonraki tur) | testler/kanıt yok: walroshm.test:DIFF(pass/12/12|fail/2/6) |  |
| 70 | 31b1a10 | 2026-10-24 | Change the order of fields in an internal structure to avoid the possibility of leaking he | - pcache1.c(62) | port'ta var | dokunulan testler C ile aynı (koord-t1==taban-c): pcacheleak.test:ID |  |
| 71 | 9410bfb | 2026-10-24 | Use 64-bit math to avoid integer overflow in unixSleep() on the rare systems that lack bot | - os_unix.c(2) | geçerli değil | unixSleep taşma (usleep yok sistemleri) |  |
| 72 | 30be364 | 2026-10-24 | Always report back the output flags from the xOpen method of the unix VFS. [bugs:/info/202 | - os_unix.c(3) | port'ta var | dokunulan testler C ile aynı (koord-t1==taban-c): tempdb2.test:ID |  |
| 73 | 0a4a0aa | 2026-10-24 | Pages that fail the cell-size-check should be marked as uninitialized so they are not reus | - btree.c(5) | kaldı (btree-esit alanı) | btree'de MemPage.isInit yok; corruptH 1.3/2.3/3.3 farkı bununla ilgili olabilir; sayfa yükleme denetimi page.rs:909 |  |
| 74 | 9626d89 | 2026-10-24 | Rework the classic seconds-only sleep computations in [458351f9725a423b] to avoid any chan | - os_unix.c(7) | geçerli değil | sleep taşma |  |
| 75 | c1ee4b4 | 2026-10-25 | Fix a bug in the whereOrInsert() routine of the query planner that caused a sub-optimal qu | M where.c(6) | port'ta var | dokunulan testler C ile aynı (koord-t1==taban-c): where9.test:ID |  |
| 76 | 732a2f0 | 2026-10-25 | Teach SQLite's internal sqlite3AtoF() routine to understand "Inf" and in so doing fix [bug | - util.c(13) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/whereexpr.rs:1673, sqliters-types/src/fp.rs:563 |  |
| 77 | 1820def | 2026-10-25 | Merge all recent branch-3.54 fixes into trunk | M btree.c(6) expr.c(6) os_unix.c(31) sqliteInt.h(10) vdbe.c(4) vdbeInt | port'ta var | testler C ile aynı: recovercorrupt4.test:ID randomshape.tcl:- corruptI.test:ID pcacheleak.test:ID spellfix2.test:ID |  |
| 78 | 77f8caa | 2026-10-26 | Merge corrections from branch-3.54 into trunk | M sqliteInt.h(10) vdbe.c(4) vdbeInt.h(6) vdbeaux.c(12) | port'ta var | dokunulan testler C ile aynı (koord-t1==taban-c): recovercorrupt4.test:ID pcacheleak.test:ID |  |
| 79 | 076ab6c | 2026-10-27 | Prevent application-defined functions that invoke DDL statement or perform other mischief  | M btree.c(9) build.c(31) hash.c(1) main.c(22) prepare.c(6) sqlite.h.in | port'ta var | dokunulan testler C ile aynı (koord-t1==taban-c): schemareset.test:ID |  |
| 80 | 814fd8e | 2026-10-27 | Merge branch-3.54 fixes into trunk | M parse.y(2) | belirlenmedi (sonraki tur) | testler/kanıt yok: expert1.test:DIFF(fail/130/131|empty/0/0) fts5secure.test:ID vec1rollback.test:ID in.test: |  |
| 81 | ab6b5f2 | 2026-10-27 | Remove an ALWAYS() in the query planner that can be false for a truly ridiculous 350K+ cha | - where.c(2) | geçerli değil | ALWAYS() |  |
| 82 | 7721051 | 2026-10-27 | Fix a problem introduced by [08e979525ff1eef8] and reported by [bugs:/forumpost/70e3174f54 | - where.c(10) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/where_.rs:5606 |  |
| 83 | 37a6d8d | 2026-10-28 | When aggregate content passes through the sorter to implement GROUP BY it loses its subtyp | - expr.c(5) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/expr.rs:2550 |  |
| 84 | 3cf9363 | 2026-10-28 | Fix the log(B,N) function so that it works for 0.0&lt;B&lt;1.0. [bugs:/info/2026-10-26T16: | - func.c(2) | port edildi (log(B,N) 0<B<1) | func.c:2631-2643 | a1c0181f |
| 85 | 1a43412 | 2026-10-28 | Add commented-out code that *would* support +NaN and -NaN literals in JSON were we to choo | - json.c(13) | geçerli değil | yorum satırı içinde kod |  |
| 86 | 1e4e45d | 2026-10-29 | Fixes to the LIKE optimization to catch new corner cases where it cannot be applied if the | - whereexpr.c(77) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/whereexpr.rs:114, sqliters-codegen/src/whereexpr.rs:328 |  |
| 87 | fa4cadf | 2026-10-29 | Ensure that all operations in a compound SELECT use the correct collation sequence, even w | - select.c(13) | port edildi (başka dal) | yetenek 415808af/9b9bd06c; explain_cases.txt bayat (aşağıya bak) | yetenek |
| 88 | 1e9190a | 2026-10-29 | Add the SQLITE_DBCONFIG_VDBE_TRACE as an alternative to "PRAGMA vdbe_trace" and use it to  | - main.c(3) sqlite.h.in(10) | geçerli değil | SQLITE_DEBUG: DBCONFIG_VDBE_TRACE |  |
| 89 | 456ef2d | 2026-10-29 | Omit code in generateOutputSubroutine() that is dead due to [659805b27cef273d] when not us | - select.c(8) | port'ta var | dokunulan testler C ile aynı (koord-t1==taban-c): upfrom2.test:ID |  |
| 90 | b281238 | 2026-10-29 | Fix RENAME COLUMN on an IPK column that is also part of a UNIQUE constraint. Report [bugs: | - alter.c(4) resolve.c(13) | port'ta var | dokunulan testler C ile aynı (koord-t1==taban-c): altertab3.test:ID |  |
| 91 | c1bf336 | 2026-10-29 | Do not let a TEMP table or an uninitialized schema prevent unauthorized writes to a shadow | - alter.c(2) build.c(54) sqliteInt.h(6) trigger.c(10) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/vtab.rs:716, sqliters-core/src/tek_c_yolu_tests.rs:122 |  |
| 92 | fdae0f5 | 2026-10-30 | Optimization:  Do not parse or record trigger definitions on a read-only database. | - prepare.c(17) vdbe.c(3) | port'ta var | kaynakta C kimliği anılır: sqliters-core/src/schema.rs:1267 |  |
| 93 | c335152 | 2026-10-30 | Improvements to the detection of partial indexes working as covering indexes. [bugs:/info/ | - where.c(63) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/where_.rs:2049, sqliters-codegen/src/where_.rs:2088 |  |
| 94 | cb2ed4c | 2026-10-30 | Small performance optimization and size reduction to covering index detection. | - where.c(20) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/where_.rs:2483 |  |
| 95 | 9306117 | 2026-10-30 | Fix ALTER TABLE so that it works when a trigger contains an UPSERT with more than one ON C | - alter.c(17) | port'ta var | dokunulan testler C ile aynı (koord-t1==taban-c): altercol.test:ID |  |
| 96 | 802f993 | 2026-10-31 | Fix RCEs so that if the self-reference table in the recursive section is on the nullable s | - select.c(2) vdbe.c(25) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/select.rs:3036, sqliters-vdbe/src/vdbe.rs:6912 |  |
| 97 | 6e253fb | 2026-10-31 | Have ALTER TABLE ADD CHECK handle the case where input ends with an unterminated C-style c | - alter.c(30) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/alter.rs:724 |  |
| 98 | a643946 | 2026-10-31 | Handle ALTER TABLE ADD COLUMN statements when the new column definition ends with a commen | - alter.c(101) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/alter.rs:724 |  |
| 99 | 08389a7 | 2026-10-31 | Make the "-DevTest" optimization flag available for testing purposes.  Don't actually use  | - sqliteInt.h(2) | belirlenmedi (sonraki tur) | -DevTest optimizasyon bayrağı (optname.rs ile karşılaştırılmadı) |  |
| 100 | dba919e | 2026-10-31 | Fix ALTER TABLE RENAME COLUMN statements to correctly rename column references that appear | - alter.c(19) | port'ta var | dokunulan testler C ile aynı (koord-t1==taban-c): altertab.test:ID altertrig.test:ID |  |
| 101 | 745c13b | 2026-10-31 | When renaming a non-temp table using ALTER TABLE RENAME TO, do not also modify references  | - alter.c(30) | port'ta var | dokunulan testler C ile aynı (koord-t1==taban-c): altertrig.test:ID |  |
| 102 | e275b41 | 2026-10-31 | Expand the optimization disable mask from 32 to 64 bits. Add a new bit to disable the havi | - main.c(8) select.c(2) sqliteInt.h(7) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/consts.rs:119, sqliters-codegen/src/select.rs:4589 |  |
| 103 | 7a10892 | 2026-10-31 | Fix an ALTER TABLE problem with renaming a temp table when there is a temp trigger defined | - alter.c(46) | port'ta var | dokunulan testler C ile aynı (koord-t1==taban-c): altertrig.test:ID corruptL.test:ID |  |
| 104 | 8701cfd | 2026-10-31 | Add a the SQLITE_DISPOSAL_NOTIFIER internal-use hook to alert callers when certain objects | M main.c(3) vdbeapi.c(3) | geçerli değil | SQLITE_DISPOSAL_NOTIFIER iç kanca |  |
| 105 | 9e2a308 | 2026-10-31 | Add SQLITE_DISPOSAL_NOTIFIER call for sqlite3_context. Experimentally use that to provide  | - vdbeaux.c(3) | geçerli değil | SQLITE_DISPOSAL_NOTIFIER |  |
| 106 | 0e5046b | 2026-11-01 | Fix a slightly incorrect assert() in [afa137dbeb020fae]. | - prepare.c(3) | geçerli değil | assert |  |
| 107 | 3044c8b | 2026-11-01 | Enhance the tables_used() table-valued function so that reports tables and indexes deleted | - vdbe.c(5) vdbeaux.c(2) vdbevtab.c(25) | özellik gelince (BYTECODE_VTAB, OZELLIKLER 2.2 "yok") | CLI sondası b2: `tables_used` Rust CLI'de yok; C ikilisinde var |  |
| 108 | 6cdee32 | 2026-11-02 | Fix sqlite3_carray_bind() with SQLITE_TRANSIENT so that it correctly differentiates betwee | - carray.c(9) | geçerli değil | sqlite3_carray_bind C API (TRANSIENT); carray02.test C ile aynı |  |
| 109 | 53c0bc9 | 2026-11-02 | Avoid errors that sometimes occur when running ALTER TABLE or VACUUM when there are tables | - build.c(10) trigger.c(14) | port'ta var | dokunulan testler C ile aynı (koord-t1==taban-c): altertrig.test:ID vacuum2.test:ID |  |
| 110 | 1e51465 | 2026-11-02 | Strip the sqlite3_context support from SQLITE_DISPOSAL_NOTIFIER because those pointers are | - vdbeaux.c(3) | geçerli değil | SQLITE_DISPOSAL_NOTIFIER geri alındı |  |
| 111 | 696155a | 2026-11-02 | Minor changes to the abs() and round() SQL functions to better deal with negative zeros. [ | - func.c(6) | port'ta var | sonda b1 (abs/round negatif sıfır) C ile aynı |  |
| 112 | 7b667bb | 2026-11-02 | Return SQLITE_LOCKED if an ALTER TABLE DROP COLUMN statement is attempted when there are o | M alter.c(123) vdbe.c(15) | port'ta var | dokunulan testler C ile aynı (koord-t1==taban-c): alterdropcol3.test:ID |  |
| 113 | 2a9537b | 2026-11-03 | Ensure that all automatic-indexes constructed on WITHOUT ROWID tables always include all P | - where.c(29) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/where_.rs:738 |  |
| 114 | d9af1e2 | 2026-11-03 | Fix a problem with automatic indexes on WITHOUT ROWID tables where at least one field of t | - where.c(8) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/where_.rs:785 |  |
| 115 | 4aec069 | 2026-11-03 | Ensure that ALTER TABLE may be used with a schema that includes one or more UPDATE or DELE | - parse.y(6) | port'ta var | dokunulan testler C ile aynı (koord-t1==taban-c): altertrig.test:ID |  |
| 116 | 8640db8 | 2026-11-03 | Fix a problem with renaming a table using ALTER TABLE when that table is part of an "expr  | - parse.y(3) | port'ta var | dokunulan testler C ile aynı (koord-t1==taban-c): altertab3.test:ID |  |
| 117 | 936f407 | 2026-11-03 | Fix corruption of a file-backed temporary database caused by committing a transaction that | - pager.c(7) | port'ta var | dokunulan testler C ile aynı (koord-t1==taban-c): tempdb.test:ID |  |
| 118 | 0290d4b | 2026-11-03 | Fix foreign key processing for the case where a row is its own parent and the parent key u | - fkey.c(14) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/fkey.rs:233 |  |
| 119 | 38b4005 | 2026-11-03 | Merge branch-3.54 fixes into trunk. | M where.c(16) | port'ta var | dokunulan testler C ile aynı (koord-t1==taban-c): orderbyB.test:ID |  |
| 120 | dbad999 | 2026-11-04 | A large integer that has no exact floating point representation ought not be converted to  | - expr.c(6) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/exprcode.rs:525 |  |
| 121 | 3fe3f1b | 2026-11-04 | Fix some cases in self-referencing FK processing. Report [bugs:/info/2026-11-03T02:15:48Z  | - fkey.c(8) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/fkey.rs:835 |  |
| 122 | 5ff9f22 | 2026-11-04 | Reverse the order of two conditions in a single "if()" to help make it more easily testabl | - parse.y(2) | geçerli değil | koşul sırası (okunabilirlik) |  |
| 123 | f4ebb99 | 2026-11-04 | Fix a problem with ALTER TABLE in cases where an identifier in a view or trigger's ORDER B | - resolve.c(28) select.c(1) sqliteInt.h(1) | port'ta var | dokunulan testler C ile aynı (koord-t1==taban-c): altercol.test:ID |  |
| 124 | a595e9d | 2026-11-04 | Do not allow ALTER TABLE to add a NOT NULL column with a default expression that is not a  | - alter.c(37) | port'ta var | dokunulan testler C ile aynı (koord-t1==taban-c): alter3.test:ID fkey2.test:ID without_rowid3.test:ID |  |
| 125 | e55553e | 2026-11-04 | Reintroduce the patch from [e1b09510df4860d3] that got clobbered by the merge at [65091cea | - expr.c(3) | port'ta var | dokunulan testler C ile aynı (koord-t1==taban-c): in7.test:ID |  |
| 126 | 4acc047 | 2026-11-04 | Do not allow ALTER TABLE to add columns with CHECK constraints that use RAISE() expression | - alter.c(10) expr.c(5) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/exprcode.rs:2188 |  |
| 127 | 04f1c2c | 2026-11-04 | Put ALWAYS() around two recently added conditionals that cannot be FALSE as far as we can  | - resolve.c(2) | geçerli değil | ALWAYS() |  |
| 128 | edb4999 | 2026-11-04 | Enhance the JSON interface so that it will accept integer literals larger than what will f | - json.c(158) | port'ta var | sonda j1 (büyük tam sayı sabitleri) + json*.test C ile aynı |  |
| 129 | b739568 | 2026-11-05 | Fix a harmless assertion fault caused by [f43294a5582b540a]. [bugs:/info/2026-11-04T20:28: | - vdbe.c(2) | port'ta var | kaynakta C kimliği anılır: sqliters-vdbe/src/vdbe.rs:4904 |  |
| 130 | 93f9f2f | 2026-11-05 | Do not run the WHERE_IN_SEEKSCAN optimization and the WHERE_BIGNULL_SORT optimization at t | - wherecode.c(1) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/wherecode.rs:1378 |  |
| 131 | c33afc8 | 2026-11-05 | Fix the json_each() and json_tree() table-valued functions to respond better to malformed  | - json.c(7) | port'ta var | sonda j1 (json_each/tree) C ile aynı |  |
| 132 | b9fa286 | 2026-11-05 | Fix an off-by-one error in an assert().  Harmless. [bugs:/info/2026-11-04T20:21:55Z/Bug 20 | - printf.c(2) | geçerli değil | assert |  |
| 133 | fc71c13 | 2026-11-05 | Merge all branch-3.54 fixes into trunk. | M sqlite.h.in(2) | geçerli değil | sqlite.h.in belgesi |  |
| 134 | adb82e4 | 2026-11-05 | Include the sNameToken field of Parse in the reset-after-recursion section in order to avo | - sqliteInt.h(4) | belirlenmedi (sonraki tur) | Parse.sNameToken özyineleme sıfırlaması; sonda yok |  |
| 135 | b1f0aa4 | 2026-11-05 | Fix the OP_SeekRowid opcode so that it works even in a debugging build if the key value ha | - vdbe.c(2) | belirlenmedi (sonraki tur) | testler/kanıt yok: misc01.sql:- shellB.test:DIFF(pass/64/64|pass/4/4) |  |
| 136 | bf331a4 | 2026-11-05 | Fix cases where a dual-representation sqlite3_value can cause problems. [bugs:/info/2026-1 | - vdbe.c(6) | port'ta var | testler C ile aynı: misc01.sql:- |  |
| 137 | 1d41e2d | 2026-11-05 | Fix overly aggressive recursion depth limitations in json_pretty(). [bugs:/info/2026-11-04 | - json.c(1) | port'ta var | sonda j1 (json_pretty derinliği) C ile aynı |  |
| 138 | 9d4b8be | 2026-11-06 | Change an assert() into a testcase().  New test case added to TH3 for coverage.  [bugs:/in | - where.c(2) | geçerli değil | assert/testcase |  |
| 139 | b6d79d5 | 2026-11-06 | Early out of the sqlite3ProcessJoin() procedure if there is nothing for it to do.  Fix for | - select.c(1) | geçerli değil | performans (erken çıkış) |  |
| 140 | b12a990 | 2026-11-06 | Do not perform the optimization of combining disjuncts if either side comes from the LIKE  | - whereexpr.c(8) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/whereexpr.rs:430 |  |
| 141 | cd9c337 | 2026-11-06 | Do not substitute a value read from an index on a generated column for an identical expres | - expr.c(39) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/expr.rs:2531, sqliters-codegen/src/exprcode.rs:1490 |  |
| 142 | 8125580 | 2026-11-06 | Merge the fix for [bugs:/info/2026-11-05T22:23:54Z/bug 2026-11-05T22:23:54Z] onto turnk. | M select.c(25) | port'ta var | dokunulan testler C ile aynı (koord-t1==taban-c): unionall3.test:ID |  |
| 143 | 3085c28 | 2026-11-06 | Fix an off-by-one error in the documentation for the lower bound of SQLITE_DBCONFIG_FP_DIG | - sqlite.h.in(2) | geçerli değil | belge |  |
| 144 | 9f024d9 | 2026-11-06 | Change the comment on the SQLITE_JSON_MAX_DEPTH compile-time option to make it clear that  | - json.c(6) | geçerli değil | yorum |  |
| 145 | cb5e5b1 | 2026-11-07 | Fix an inaccuracy in the LIKE optimization for the corner case of a UTF-16be database and  | - whereexpr.c(17) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/whereexpr.rs:278, tests/v6b_utf_collation.rs:90 |  |
| 146 | 425bfb8 | 2026-11-07 | Subtypes should pass through a CASE expression. [forum:/info/2026-11-07T10:10:46Z/Forum po | - resolve.c(4) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/resolve.rs:829 |  |
| 147 | 3d3ce25 | 2026-11-07 | In aggregate queries, if the RHS of a LEFT JOIN uses an index on an expression, do not ass | - expr.c(7) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/expr.rs:2526 |  |
| 148 | c143087 | 2026-11-07 | Ensure trigger programs that use views do not end up with duplicate select-ids in the pars | - sqliteInt.h(8) trigger.c(2) | port'ta var | dokunulan testler C ile aynı (koord-t1==taban-c): in7.test:ID |  |
| 149 | 406fe5f | 2026-11-07 | Take care not to take the negative of -9223372036854775808 in json decoding, which though  | - json.c(2) | port'ta var | sonda j1 (jsonb -9223372036854775808) C ile aynı |  |
| 150 | e23390d | 2026-11-07 | Avoiding using an index expression to evaluate a constant expression, even if the cursor o | - expr.c(20) | port edildi | expr.c:5227-5232; indexexpr1 144/144 | a26825e6 |
| 151 | 5753ef1 | 2026-11-07 | Fix sqlite3ExprAnalyzeAggregate() so that it does not translate expression in subqueries,  | - expr.c(3) | belirlenmedi (sonraki tur) | testler/kanıt yok: indexexpr1.test:DIFF(pass/144/144|fail/141/144) |  |
| 152 | b5ee55d | 2026-11-07 | Avoid factoring out constant expressions when replacing a column from the RHS of a LEFT JO | - expr.c(5) | port edildi | expr.c:5278-5298; indexA 158/158 | a26825e6 |
| 153 | 449144b | 2026-11-07 | Have the substr() function correctly handle zero-length blobs. Report [bugs:/info/2026-11- | - func.c(11) | port edildi | func.c:369-377; substr 106/106 | 07603644 |
| 154 | 6511c6e | 2026-11-07 | Add NEVER() to an unreachable branch. | - expr.c(2) | geçerli değil | NEVER() |  |
| 155 | a8bdc0b | 2026-11-09 | When a VALUES clause is part of a compound SELECT, do not ignore collation sequences attac | - insert.c(32) select.c(10) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/insert.rs:363, sqliters-codegen/src/merge.rs:30 |  |
| 156 | 90ab1c8 | 2026-11-09 | Ensure that affinities are applied to the excluded.* values in a DO UPDATE clause associat | - insert.c(6) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/insert.rs:1280, tests/phase2_ast_runtime_subtype.rs:16082 |  |
| 157 | 2c15ec6 | 2026-11-09 | Avoid truncating declared column types that end in "always". Report [bugs:/info/2026-11-04 | - build.c(15) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/build_tab.rs:343 |  |
| 158 | e0a6d50 | 2026-11-10 | Enhance the TEXT&rarr;REAL converter so that it works even for ridiculous AI-generated flo | - util.c(10) | port'ta var | kaynakta C kimliği anılır: sqliters-types/src/fp.rs:148, sqliters-types/src/fp.rs:502 |  |
| 159 | 6ddf633 | 2026-11-10 | Only intepret "WHERE x=y" as allowing the substitution of "x" for "y" in other parts of th | - where.c(24) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/where_.rs:218, sqliters-codegen/src/where_.rs:253 |  |
| 160 | 2072693 | 2026-11-10 | Fix an adverse interaction between outer-join strength reduction and query flattening. [bu | - select.c(39) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/select.rs:530, sqliters-codegen/src/select.rs:540 |  |
| 161 | 016f94d | 2026-11-10 | Avoid unnecessary scanning of subqueries in the previous check-in. Move the sqlite3SelectW | - expr.c(13) select.c(2) walker.c(13) | belirlenmedi (sonraki tur) | expr.c/walker.c: alt sorgu taramasını azaltma (5753ef1 devamı); expr.rs:2516 var |  |
| 162 | c6241a2 | 2026-11-10 | Fix harmless compiler warning in [ab6f3665f960aa12]. | - build.c(2) | geçerli değil | derleyici uyarısı |  |
| 163 | d758154 | 2026-11-10 | Fix another adverse interaction between outer join strength reduction and query flattening | - select.c(51) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/flatten.rs:388, sqliters-codegen/src/flatten.rs:439 |  |
| 164 | a3efe34 | 2026-11-10 | If the RHS of a vector IN() expression is a sub-query with a LIMIT clause, do not allow th | - whereexpr.c(4) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/whereexpr.rs:1213 |  |
| 165 | 444f34c | 2026-11-10 | Ensure that expressions like "x IS (y IN ())" are equivalent to "x IS 0", not "x IS FALSE" | - parse.y(4) | port'ta var | testler C ile aynı: in.test:ID misc02.sql:- |  |
| 166 | a421680 | 2026-11-10 | Do not propagate a constant gleaned from a no affinity WHERE clause term to the RHS of ano | - select.c(7) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/flatten.rs:142 |  |
| 167 | 0665865 | 2026-11-10 | Within an EXISTS(...) subquery, do not ignore DISTINCT if there is an OFFSET clause. Repor | - select.c(15) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/select.rs:2385, sqliters-codegen/src/select.rs:3917 |  |
| 168 | 8339fbc | 2026-11-10 | Process all immediate FK constraints before all deferred ones. Otherwise, if there is no s | - fkey.c(201) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/fkey.rs:591 |  |
| 169 | 955a4fa | 2026-11-10 | Put an ALWAYS() on an always-true condition in [c41e45677d75bf49]. | - expr.c(2) select.c(5) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/select.rs:3917 |  |
| 170 | 6a1f950 | 2026-11-10 | When processing immediate FK constraints, do not assume a CASCADE or SET NULL action resol | - fkey.c(36) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/fkey.rs:560, sqliters-codegen/src/fkey.rs:740 |  |
| 171 | e7faf6c | 2026-11-10 | Fix corner-case issues in date/time functions as described by bugs [bugs:/info/2026-11-05T | M date.c(28) | port'ta var | dokunulan testler C ile aynı (koord-t1==taban-c): date.test:ID |  |
| 172 | f0b267e | 2026-11-11 | Fix a boundary case in substr(). [bugs:/info/2026-11-04T20:19:36Z/Bug 2026-11-04T20:19:36Z | - func.c(2) | port'ta var | kaynakta C kimliği anılır: sqliters-vdbe/src/func_c.rs:251 |  |
| 173 | 695a96e | 2026-11-11 | Fix CAST(TO NUMERIC) so that it correctly understand the entire prefix in all circumstance | - vdbemem.c(6) | port'ta var | kaynakta C kimliği anılır: sqliters-types/src/fp.rs:636 |  |
| 174 | 1a4affa | 2026-11-11 | If an error during a batch-atomic-write (F2FS) commit causes SQLite to fall back to a regu | - pager.c(5) | port'ta var | dokunulan testler C ile aynı (koord-t1==taban-c): atomic3.test:ID |  |
| 175 | e0b8a4a | 2026-11-11 | Ensure a statement is marked as may-abort if it uses an aggregate or window function, or i | - select.c(3) vdbeaux.c(3) wherecode.c(1) window.c(1) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/select.rs:3394, sqliters-codegen/src/wherecode.rs:1119 |  |
| 176 | d785a12 | 2026-11-11 | Ensure a statement that uses REPLACE conflict handling uses a statement journal if a later | - insert.c(8) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/insert.rs:1394 |  |
| 177 | 3d26d25 | 2026-11-12 | When reading from an incrblob, make sure the underlying row has not changed size and resul | - btree.c(20) | port'ta var | dokunulan testler C ile aynı (koord-t1==taban-c): incrblob.test:ID |  |
| 178 | 937a885 | 2026-11-12 | Do not use the xfer optimization if FKs are enabled and the target table is the parent tab | - insert.c(18) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/insert.rs:1968 |  |
| 179 | f157fe7 | 2026-11-12 | Do not use the xfer optimization if there is an INDEXED BY clause attached to the source t | - insert.c(3) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/insert.rs:1829 |  |
| 180 | 00658c7 | 2026-11-12 | When processing a "DEFAULT CAST(const AS type)" clause, apply the cast to "type" before th | - vdbemem.c(2) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/build_tab.rs:2803 |  |
| 181 | 8c7ca7d | 2026-11-12 | Avoid integer overflows when calculating DESC RANGE windows. Report [bugs:/info/2026-11-04 | - window.c(50) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/window.rs:1362, sqliters-codegen/src/window.rs:1411 |  |
| 182 | b4b5ba2 | 2026-11-12 | Improved incrblob recovery when the content of the row it is reading is change by ROLLBACK | - btree.c(30) sqlite.h.in(1) vdbeblob.c(78) | port'ta var | kaynakta C kimliği anılır: sqliters-core/src/blob.rs:507 |  |
| 183 | cb6a35b | 2026-11-12 | Provide an error message when a ROLLBACK changes content out from under an active incrblob | - vdbeblob.c(4) | port'ta var | kaynakta C kimliği anılır: sqliters-core/src/blob.rs:510 |  |
| 184 | 13f31dd | 2026-11-12 | Fix integrity-check problem causing an invalid corruption report on a table with (a) a VIR | - pragma.c(33) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/pragma.rs:960, sqliters-codegen/src/pragma.rs:1139 |  |
| 185 | 815fb4e | 2026-11-12 | Fix a branch that became always true due to [c82b41a9c6623630]. Change it into an assert() | - pragma.c(7) | belirlenmedi (sonraki tur) | pragma.c(7) her zaman doğru dal; sonda yok |  |
| 186 | 7c8a0d3 | 2026-11-13 | Fix long-standing problems with the having-to-where optimization identified by reports [bu | - expr.c(169) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/expr.rs:1744, sqliters-codegen/src/expr.rs:1813 |  |
| 187 | 7de9218 | 2026-11-13 | Fix processing of "x IS TRUE" and similar expressions within DEFAULT clauses. Report [bugs | - expr.c(12) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/expr.rs:1221 |  |
| 188 | de3362c | 2026-11-13 | Fix a problem allowing a SELECT to reuse the materialization of a view even when it was ma | - select.c(7) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/flatten.rs:1340 |  |
| 189 | 5964010 | 2026-11-13 | For a row-value inequality in a WHERE clause (e.g. WHERE (a, b) > (...)), do not incorrect | - where.c(14) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/where_.rs:290 |  |
| 190 | baa479b | 2026-11-13 | When adding a column to a table using ALTER TABLE, do a full scan of the table only if eit | - alter.c(85) | port'ta var | dokunulan testler C ile aynı (koord-t1==taban-c): strict1.test:ID |  |
| 191 | c44ecfd | 2026-11-13 | Minor simplification to the previous in support of testing. | - alter.c(2) | geçerli değil | test desteği |  |
| 192 | 5feff8c | 2026-11-13 | Fix the IN-early-out optimization for row-value cases when the NULL bypass skips a require | - where.c(68) whereInt.h(1) wherecode.c(4) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/where_.rs:5535, sqliters-codegen/src/wherecode.rs:595 |  |
| 193 | 8f524bd | 2026-11-13 | Make the dbpage virtual table strict about requiring an integer for the page number, not s | - dbpage.c(7) | belirlenmedi (sonraki tur) | dbpage sanal tablosu tamsayı sıkılığı; sonda yok |  |
| 194 | 73ed981 | 2026-11-13 | The pragma virtual table mechanism preserves datatype on the pragma argument. [bugs:/info/ | - pragma.c(8) | port'ta var | sonda pg1 (pragma_* typeof) C ile aynı |  |
| 195 | 6590ca8 | 2026-11-13 | Avoid applying RealAffinity to a USING column of a FULL JOIN subquery if it is materialize | - expr.c(11) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/expr.rs:51 |  |
| 196 | 11eab66 | 2026-11-13 | Fix up some corner cases in json_valid(...,8). [bugs:/info/2026-11-05T22:17:43Z/Bug 2026-1 | - json.c(3) | port'ta var | sonda j1 (json_valid(,8)) C ile aynı |  |
| 197 | 627dcf2 | 2026-11-13 | Improved parsing of unquoted PATH elements in JSON. [bugs:/info/2026-11-05T22:16:57Z/Bug 2 | - json.c(2) | port'ta var | testler C ile aynı: misc02.sql:- |  |
| 198 | 7bcc9ad | 2026-11-14 | Correctly issue an error in an attempt to array-insert against PATH '$', which is never an | - json.c(5) | port'ta var | testler C ile aynı: misc02.sql:- |  |
| 199 | 97ce088 | 2026-11-14 | The 'utc' time modifier should not cancel 'subsec'. [bugs:/info/2026-11-05T22:11:32Z/Bug 2 | - date.c(3) | port'ta var | kaynakta C kimliği anılır: sqliters-vdbe/src/date.rs:746 |  |
| 200 | 33fd659 | 2026-11-14 | Fix the json_error_position() interface so that it gives the correct offset to surplus tex | - json.c(1) | port'ta var | testler C ile aynı: misc02.sql:- |  |
| 201 | 9b0f74e | 2026-11-14 | Fix the dbstat virtual table so that it shows the correct number of unused bytes on a 6553 | - dbstat.c(4) | port'ta var | kaynakta C kimliği anılır: sqliters-core/src/vtab.rs:2945 |  |
| 202 | ae2104f | 2026-11-14 | When comparing expressions, require that a bound value be the same type and bit-for-bit id | - expr.c(14) | port'ta var | testler C ile aynı: misc02.sql:- |  |
| 203 | 4042a19 | 2026-11-14 | Fix a harmless compiler warning added by [116a220245803639]. | - expr.c(3) | geçerli değil | derleyici uyarısı |  |
| 204 | 2e54a1b | 2026-11-14 | Remove an unnecessary branch added by [116a220245]. | - expr.c(7) | port'ta var | testler C ile aynı: misc02.sql:- |  |
| 205 | 09a527a | 2026-11-15 | Ensure that EXPLAIN and EXPLAIN QUERY PLAN statements are expired after the schema changes | - build.c(1) | port'ta var | dokunulan testler C ile aynı (koord-t1==taban-c): schemareset.test:ID |  |
| 206 | 1e54a70 | 2026-11-15 | Fix documentation that describes what happens when you access a floating-point query resul | - sqlite.h.in(2) | geçerli değil | belge |  |
| 207 | 8a24548 | 2026-11-16 | Make most tunable parameters in the query planner adjustable using SQLITE_TESTCTRL_TUNE on | - global.c(46) main.c(37) select.c(2) sqliteInt.h(33) where.c(69) | özellik gelince (TUNING, OZELLIKLER "yok") | Tuning(x,n) varsayılanları eski sabitlerle aynı (diff satır satır okundu); SQLITE_TESTCTRL_TUNE yok |  |
| 208 | 530016b | 2026-11-16 | New debugging interface, callable from gdb or similar: sqlite3ShowSelectAsSql().  Similar  | - main.c(1) sqliteInt.h(1) treeview.c(914) | geçerli değil | SQLITE_DEBUG: sqlite3ShowSelectAsStr/treeview |  |
| 209 | d85e405 | 2026-11-16 | Ensure that the collations used by an ORDER BY attached to a compound SELECT are determine | - resolve.c(1) select.c(29) sqliteInt.h(5) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/merge.rs:43, sqliters-core/src/tek_c_yolu_tests.rs:98 |  |
| 210 | f1db7c2 | 2026-11-16 | In JSON5, allow an unquoted label to be a JSON keyword or special constant like "Infinity" | - json.c(8) | port'ta var | sonda j1 (JSON5 anahtar sözcükleri) C ile aynı |  |
| 211 | 5a0a664 | 2026-11-16 | When opening a TEMP db fails due to OOM, report it as OOM instead of as a failed open. | - build.c(10) | geçerli değil | yalnız bellek yetersizliği iletisi (R+ bütçesi ayrı) |  |
| 212 | d1d932c | 2026-11-16 | Put ALWAYS() around an always-true conditional added by [485b7480fcb80f62]. | - resolve.c(4) | geçerli değil | ALWAYS() |  |
| 213 | f825caa | 2026-11-16 | Remove dead code from [83fc83e36c906ad4].  See proof sketch in the associated wiki. | - build.c(10) | geçerli değil | ölü kod silme |  |
| 214 | 2439a84 | 2026-11-16 | Enhance the pragma vtab so that it returns the schema hidden column. [bugs:/info/2026-11-0 | - pragma.c(4) | port'ta var | kaynakta C kimliği anılır: sqliters-core/src/vtab.rs:3900, tests/v6b_codegen_snapshot.rs:132 |  |
| 215 | 3d0c703 | 2026-11-17 | Fix an extreme corner case OOM problem in PRAGMA integrity_check. | - btree.c(23) | port'ta var | kaynakta C kimliği anılır: sqliters-btree/src/integrity.rs:285 |  |
| 216 | 943360d | 2026-11-17 | Correct an always-true assert() spotted by gcc 15.2. | - vtab.c(2) | geçerli değil | assert |  |
| 217 | 8246349 | 2026-11-17 | Remove the invalid assert() which [2e834294b65] modified. | - vtab.c(1) | geçerli değil | assert |  |
| 218 | bcbbcee | 2026-11-17 | In sqlite3FpDecode() with a low rounding precision, add a couple of extra digits to the en | - util.c(2) | port'ta var | kaynakta C kimliği anılır: sqliters-types/src/fp.rs:260 |  |
| 219 | 83a2765 | 2026-11-17 | Use a statement journal if any trigger program or FK action recursively calls itself. Also | - trigger.c(7) vdbeaux.c(37) window.c(3) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/trigger.rs:1380, sqliters-codegen/src/window.rs:1061 |  |
| 220 | b7abc21 | 2026-11-17 | Fix the format() function (and its related printf() routines) so that the alternate-form f | - printf.c(34) | port'ta var | kaynakta C kimliği anılır: sqliters-vdbe/src/printf.rs:662 |  |
| 221 | 6abdfa6 | 2026-11-17 | Enhance PRAGMA integrity check to find surplus entries in a partial index. [bugs:/info/202 | M pragma.c(47) | port'ta var | dokunulan testler C ile aynı (koord-t1==taban-c): index6.test:ID |  |
| 222 | 7f4f548 | 2026-11-17 | Remove a harmless code redundancy and compiler warning left over from [0c67cf34dc85f28e] | - printf.c(2) | geçerli değil | derleyici uyarısı |  |
| 223 | fbc8069 | 2026-11-18 | Fix two dbstat bugs: NOCASE name lookups and pgsize/pgoffset for non-default schemas. Bugs | - dbstat.c(7) | port'ta var | kaynakta C kimliği anılır: sqliters-core/src/vtab.rs:2578 |  |
| 224 | 4c8eb82 | 2026-11-18 | Do not accept U+d7ff as a prefix character for the LIKE optimization since on UTF16be data | - whereexpr.c(7) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/whereexpr.rs:278 |  |
| 225 | ad20823 | 2026-11-18 | If a generated column has a different datatype from the expression that defines it, then d | - where.c(4) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/where_.rs:4822 |  |
| 226 | 573013f | 2026-11-18 | Improved quoting of PATH results coming out of json_tree() and json_each(). [bugs:/info/20 | - json.c(25) | port'ta var | testler C ile aynı: misc03.sql:- |  |
| 227 | 5b4d5ed | 2026-11-18 | Fix the "excluded.*" columns of UPSERT so that they have the same affinity and collating s | - resolve.c(7) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/resolve.rs:497, sqliters-core/src/tek_c_yolu_tests.rs:53 |  |
| 228 | 27f8ba8 | 2026-11-18 | Fix processing of window function RANGE frames that end at "0.0 PRECEDING". | - window.c(10) | port edildi (başka dal) | yetenek (winrange 329) | yetenek |
| 229 | 13aaeee | 2026-11-18 | Disable the before-trigger-read optimization if the trigger uses a generated column. [bugs | - update.c(14) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/update.rs:659 |  |
| 230 | ee31b82 | 2026-11-18 | Fix possible btree corruption caused by a multirow INSERT that deletes conflicting rows us | - vdbe.c(1) | port'ta var | kaynakta C kimliği anılır: sqliters-vdbe/src/vdbe.rs:6416 |  |
| 231 | 57eb96a | 2026-11-18 | Merge fixes from the bugs-ac23256beb.  This completes everything needed to fix all of the  | M os_unix.c(2) | port'ta var | testler C ile aynı: session6.test:ID sessionconflict.test:ID permutations.test:- |  |
| 232 | a3d05a5 | 2026-11-18 | Fix the modeof= query parameter to URI filenames so that misuse does not cause an assertio | - os_unix.c(2) | port'ta var | kaynakta C kimliği anılır: sqliters-vfs/src/sys/unix.rs:201 |  |
| 233 | c30e731 | 2026-11-18 | Fix issues on UPSERT with a UNIQUE index with duplicate columns. [bugs:/info/2026-11-16T13 | - upsert.c(22) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/upsert.rs:136 |  |
| 234 | ac7a959 | 2026-11-19 | Improvements to sqlite3_backup so that it does not corrupt the destination database if the | - backup.c(5) | port'ta var | dokunulan testler C ile aynı (koord-t1==taban-c): backupnpage.test:ID |  |
| 235 | 0361a3b | 2026-11-19 | Do not push-down WHERE clause terms into DISTINCT subqueries or into compound subqueries o | - select.c(60) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/flatten.rs:1135, sqliters-codegen/src/flatten.rs:1166 |  |
| 236 | ef1ce9f | 2026-11-19 | In sqlite3_deserialize(), when built with SQLITE_ENABLE_API_ARMOR return SQLITE_MISUSE if  | - memdb.c(1) | geçerli değil | SQLITE_ENABLE_API_ARMOR |  |
| 237 | aa48138 | 2026-11-19 | Fix a jump destination resolution bug in the code generator that results from the findNoMa | - where.c(3) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/where_.rs:5495 |  |
| 238 | 28c1e46 | 2026-11-19 | Fix a subtle problem with the transitive constraint optimization reported in [bugs:/info/2 | - where.c(2) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/where_.rs:222 |  |
| 239 | 7dd0055 | 2026-11-20 | Disable the SQLITE_DBCONFIG_FP_DIGITS settings, as it causes far more problems than it sol | M main.c(27) sqlite.h.in(24) | belirlenmedi (sonraki tur) | testler/kanıt yok: fpconv1.test:ID misc01.sql:- shellB.test:DIFF(pass/64/64|pass/4/4) |  |
| 240 | a837fbd | 2026-11-20 | Do not allow incrblob writes to a column that appears in the WHERE clause of a partial ind | - vdbeblob.c(24) | port'ta var | kaynakta C kimliği anılır: sqliters-core/src/blob.rs:241 |  |
| 241 | 476e16e | 2026-11-20 | Fix a typo in [5eb1662fbb3af945]. | - os_unix.c(2) | geçerli değil | yazım hatası düzeltmesi (os_unix.c) |  |
| 242 | d086768 | 2026-11-20 | Prevent excess recursion on a ridiculous USING clause. [bugs:/info/2026-11-20T13:10:07Z/Bu | - select.c(1) | port'ta var | dokunulan testler C ile aynı (koord-t1==taban-c): sqllimits1.test:ID |  |
| 243 | 7c7c4ef | 2026-11-21 | Do not convert -0.0 to +0.0 when storing in a REAL column of a table. Requires the signbit | - vdbemem.c(2) | port'ta var | kaynakta C kimliği anılır: tests/sqltest_parity.rs:687 |  |
| 244 | d9a1b4d | 2026-11-21 | Do not allow PRAGMA temp_store changes during a backup. [bugs:/info/2026-11-21T08:23:41Z/B | - pragma.c(5) | port edildi | pragma.c:169-173; backup 873/873 | 9f32c63f (db_set.rs, paylasim alanı 7 satır) |
| 245 | 0af1180 | 2026-11-21 | Improved accuracy in conversion of oversize JSON integer literals. [bugs:/info/2026-11-21T | - json.c(10) | port'ta var | testler C ile aynı: misc03.sql:- |  |
| 246 | dbc6a24 | 2026-11-21 | Fix an uninitialized return value in sqlite3_db_config() - a problem introduced by [90ba17 | - main.c(3) | geçerli değil | sqlite3_db_config C API ilklendirme |  |
| 247 | fe0b2bc | 2026-11-21 | Minor bug fix with SQLITE_FCNTL_NULL_IO on unix. [bugs:/info/2026-11-21T08:10:04Z/Bug 2026 | - os_unix.c(5) | port'ta var | testler C ile aynı: testrunner.tcl:- |  |
| 248 | 1d2b2b4 | 2026-11-21 | Fix another code generator defect associated with the changes in the EXISTS-to-JOIN optimi | - where.c(46) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/where_.rs:5413, sqliters-codegen/src/where_.rs:5636 |  |
| 249 | 260ea5c | 2026-11-21 | A CAST expression in a generated column is not necessarily a valid substitute for the actu | M where.c(6) | port'ta var | testler C ile aynı: misc03.sql:- |  |
| 250 | 689ad79 | 2026-11-21 | Do not accept "Inf" as a valid float when applying affinity. [bugs:/info/2026-11-20T23:57: | - vdbe.c(1) | port'ta var | kaynakta C kimliği anılır: sqliters-types/src/value.rs:768, sqliters-vdbe/src/vdbemem.rs:612 |  |
| 251 | 5f5624c | 2026-11-21 | Small performance gain and size reduction by changing Vdbe.expired from a bit field to an  | - vdbeInt.h(2) | geçerli değil | performans (Vdbe.expired bit alanı) |  |
| 252 | d8d097a | 2026-11-22 | Avoid optimizations that persist (such as Bloom filters) on correlated subqueries which ar | - where.c(14) whereInt.h(1) wherecode.c(1) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/where_.rs:5169, sqliters-codegen/src/where_.rs:5425 |  |
| 253 | 9e7e99e | 2026-11-22 | Increase the size of a variable in OP_MakeRecord to u64 to ensure that it does not overflo | - vdbe.c(7) | geçerli değil | MakeRecord u64 (iç taşma koruması) |  |
| 254 | 812ef7c | 2026-11-22 | Avoid signed integer overflow when trying to zero-terminate a transient binding and corner | - vdbemem.c(8) | geçerli değil | imzalı taşma koruması |  |
| 255 | 774768a | 2026-11-22 | Use sqlite3_value_int64() instead of sqlite3_value_int() in one place deep inside Window f | - window.c(2) | belirlenmedi (sonraki tur) | window.c int64; sonda yok |  |
| 256 | d837115 | 2026-11-22 | Disallow the count-of-view optimization on compound queries if any arm of the compound use | - select.c(4) | port'ta var | testler C ile aynı: misc03.sql:- |  |
| 257 | dc9b322 | 2026-11-23 | Fix a minor inaccuracy how the [135ed9e2cc9bd37c] reimplementation of the internal Optimiz | - select.c(2) sqliteInt.h(7) | port'ta var | testler C ile aynı: misc03.sql:- |  |
| 258 | 19093c0 | 2026-11-23 | Avoid misinterpreting an OOM in integrity-check as corruption. Report [bugs:/info/2026-11- | - btree.c(4) | port'ta var | kaynakta C kimliği anılır: sqliters-btree/src/integrity.rs:285 |  |
| 259 | 795e28a | 2026-11-23 | Fix recalculation of expmask and smimask made as part of a reprepare operation. Report [bu | - vdbeaux.c(2) | port'ta var | dokunulan testler C ile aynı (koord-t1==taban-c): reprepare.test:ID |  |
| 260 | 95635a2 | 2026-11-24 | New OP_NoWriter opcode blocks some DDL statements if there are concurrent writes to the sa | M alter.c(9) build.c(15) sqliteInt.h(1) vdbe.c(23) vdbeInt.h(1) vdbeau | port'ta var | testler C ile aynı: incrblob3.test:ID misc03.sql:- misc04.sql:- |  |
| 261 | b6dd816 | 2026-11-24 | Fix a possible NULL pointer dereference in the (undocumented, untested, unused, and unsupp | - func.c(5) | geçerli değil | belgesiz işlev NULL korunması |  |
| 262 | 67a23f5 | 2026-11-24 | Fix PRAGMA quick_check so that it verifies PRIMARY KEY order on WITHOUT ROWID tables. [bug | - pragma.c(37) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/pragma.rs:1108 |  |
| 263 | a1d660d | 2026-11-24 | Increase SQLite's resistance to having overflow problems with a moving window sum().  Part | - func.c(33) | port'ta var | kaynakta C kimliği anılır: sqliters-vdbe/src/functions.rs:2111, sqliters-vdbe/src/functions.rs:2120 |  |
| 264 | 705b52b | 2026-11-24 | Avoid feeding Window Function rows that are part of no frames into aggregates. [bugs:/info | - window.c(23) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/window.rs:961, sqliters-codegen/src/window.rs:963 |  |
| 265 | 581417a | 2026-11-24 | Ensure that real values that can be stored as integers in 6 bytes or less are stored that  | - insert.c(1) vdbe.c(20) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/insert.rs:72, sqliters-vdbe/src/vdbe.rs:5201 |  |
| 266 | bdb4429 | 2026-11-24 | Enhance ALTER TABLE RENAME COLUMN so that if the column appears in the USING clause of a s | - alter.c(41) | port'ta var | testler C ile aynı: misc04.sql:- |  |
| 267 | bafd4ee | 2026-11-24 | Fix ALTER TABLE RENAME COLUMN for an UPDATE FROM within a TRIGGER. [bugs:/info/2026-11-02T | - alter.c(31) | port'ta var | testler C ile aynı: altertrig.test:ID misc04.sql:- |  |
| 268 | 84a04f9 | 2026-11-24 | Avoid leaving an open statement transaction when an SQL statement that modifies two or mor | - vdbe.c(14) | port'ta var | dokunulan testler C ile aynı (koord-t1==taban-c): busy.test:ID |  |
| 269 | 18f72a6 | 2026-11-24 | Fix ALTER TABLE RENAME COLUMN so that it correctly handles references to the column in tab | - alter.c(11) | port'ta var | testler C ile aynı: misc04.sql:- |  |
| 270 | 1fbc68e | 2026-11-25 | For a row-value inequality against a virtual table column in a WHERE clause (e.g. WHERE (a | - where.c(32) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/where_.rs:197, sqliters-codegen/src/where_.rs:290 |  |
| 271 | f852f38 | 2026-11-25 | Reject ALTER TABLE RENAME COLUMN requests if the column participates in a USING clause or  | - alter.c(65) resolve.c(2) | port'ta var | kaynakta C kimliği anılır: tests/phase3_views_and_alter.rs:951, tests/phase3_views_and_alter.rs:981 |  |
| 272 | 52acf77 | 2026-11-25 | Rollback all changes for the current statement, even statements within a transaction, if a | - expr.c(1) insert.c(3) vdbeaux.c(2) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/insert.rs:42, sqliters-core/src/c_align_h1b_tests.rs:170 |  |
| 273 | b3b913b | 2026-11-25 | Fixes to corner cases in the UNION-LIMIT optimization. [bugs:/info/2026-11-25T20:39:28Z/Bu | - select.c(22) | belirlenmedi (sonraki tur) | UNION-LIMIT köşe durumları (select.c 22 satır); sonda yok |  |
| 274 | d969ced | 2026-11-26 | Improved bounds checking on bitmasks in the virtual table implementation. Fix for [bugs:/i | - where.c(6) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/where_.rs:3258 |  |
| 275 | d8ab154 | 2026-11-26 | Recovery from a journal with a missing super-journal should truncate or zero the journal i | - pager.c(4) | port'ta var | kaynakta C kimliği anılır: sqliters-pager/src/lib.rs:8032, tests/phase2_super_journal_2pc.rs:2243 |  |
| 276 | 9dcd8b5 | 2026-11-26 | Do not use the IN(...) workaround for affinity mismatches on FK child keys introduced by [ | - fkey.c(26) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/fkey.rs:365 |  |
| 277 | ad110ce | 2026-11-26 | Add a bit to SQLITE_TESTCTRL_OPTIMIZATIONS that will disable the omit-statement-journal op | - sqliteInt.h(1) vdbeaux.c(3) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/consts.rs:121, sqliters-vdbe/src/vdbeaux.rs:894 |  |
| 278 | 6eaef90 | 2026-11-26 | If an SQLITE_TOOBIG error occurs on a statement that does not have a statement transaction | M vdbeaux.c(22) | port'ta var | kaynakta C kimliği anılır: sqliters-core/src/lib.rs:3741 |  |
| 279 | 8ff8b39 | 2026-11-26 | Do not try to create an automatic index on a WITHOUT ROWID table where the PRIMARY KEY use | - where.c(20) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/where_.rs:738 |  |
| 280 | 2821eab | 2026-11-26 | Prevent multiple UPDATE...RETURNING statements from closing their statement txns in the wr | - vdbe.c(10) vdbeInt.h(1) vdbeaux.c(18) | port'ta var | dokunulan testler C ile aynı (koord-t1==taban-c): returning1.test:ID |  |
| 281 | 117c6e5 | 2026-11-26 | Fix an edge case where old data could be left in the database after it was deleted even wi | - btree.c(5) | port'ta var | testler C ile aynı: misc004.sql:- |  |
| 282 | cb31e9d | 2026-11-26 | Fix a problem with read-only WAL mode in which a reader without out access to a reliable * | - wal.c(5) | port'ta var | dokunulan testler C ile aynı (koord-t1==taban-c): walro2.test:ID |  |
| 283 | 3068666 | 2026-11-26 | Fix a problem with an omitted-ORDER-BY optimization that deletes a Window function out fro | - resolve.c(8) select.c(31) sqliteInt.h(2) | port'ta var | testler C ile aynı: misc004.sql:- |  |
| 284 | 89fcb22 | 2026-11-27 | Remove a NEVER() in trigger processing that can be true. [bugs:/info/2026-11-27T09:45:55Z/ | - trigger.c(2) | geçerli değil | NEVER() kaldırıldı |  |
| 285 | 775f787 | 2026-11-27 | Abort sqlite3ExprIsConstantOrGroupBy() early if there are prior errors as it might assert( | - expr.c(1) | belirlenmedi (sonraki tur) | ExprIsConstantOrGroupBy erken çıkış; sonda yok |  |
| 286 | 949d63c | 2026-11-27 | Do not let the numeric argument to the reserve= query parameter on a VACUUM uri wrap. [bug | - vacuum.c(2) | port'ta var | testler C ile aynı: misc004.sql:- |  |
| 287 | 27eb88c | 2026-11-27 | Make the median() family of functions more resistant to floating-point overflow. [bugs:/in | - func.c(12) | port'ta var | kaynakta C kimliği anılır: sqliters-core/src/percentile.rs:74 |  |
| 288 | 4460306 | 2026-11-27 | New conditional in the page cache with SQLITE_ENABLE_MEMORY_MANAGEMENT as discussed at [bu | - pcache1.c(8) | geçerli değil | SQLITE_ENABLE_MEMORY_MANAGEMENT (pcache1) |  |
| 289 | 63f025a | 2026-11-27 | Do not allow "PRAGMA mmap_size=0" while still in use. [bugs:/info/2026-11-27T17:53:16Z/Bug | - pager.c(6) | port'ta var | kaynakta C kimliği anılır: sqliters-pager/src/lib.rs:3561 |  |
| 290 | 8500373 | 2026-11-27 | When writing to a virtual table in a shared-cache database, lock all shadow tables before  | M vtab.c(30) | kaldı (paylasim alanı) | vtab.c:30 satır: paylaşımlı önbellekte sanal tablo yazısında gölge tablo kilitleri; misc004.sql 2100/2110 |  |
| 291 | bbe31d3 | 2026-11-27 | Fix obscure data leaks in PRAGMA secure_delete=on.  Bugs [bugs:/info/2026-11-27T19:39:50Z/ | - btree.c(6) | port'ta var | kaynakta C kimliği anılır: sqliters-btree/src/balance.rs:1038, sqliters-btree/src/lib.rs:2210 |  |
| 292 | fbb1eee | 2026-11-28 | Use get2byteNotZero() instead of get2byte() at strategic places in btree.c in order to han | - btree.c(4) | port'ta var | kaynakta C kimliği anılır: sqliters-btree/src/balance.rs:1053, sqliters-btree/src/balance.rs:1302 |  |
| 293 | 54df57f | 2026-11-28 | Correctly identify correlated subqueries that are deeply nexted in RETURNING.  [bugs:/info | - trigger.c(29) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/trigger.rs:276 |  |
| 294 | 6e5c04c | 2026-11-28 | Do not allow an ALTER TABLE DROP CONSTRAINT on a constraint that has pending unresolved co | - alter.c(8) | port'ta var | testler C ile aynı: misc004.sql:- |  |
| 295 | cc269bf | 2026-11-28 | Enhance the strfime() SQL function to work better with years before 1AD. [bugs:/info/2026- | - date.c(22) | port'ta var | kaynakta C kimliği anılır: sqliters-vdbe/src/date.rs:1260 |  |
| 296 | 7c4aa13 | 2026-11-28 | Enhance json_each() and json_tree() so that they render the key better when given a ROOT a | - json.c(26) | port'ta var | testler C ile aynı: json502.test:ID misc004.sql:- |  |
| 297 | 2a63967 | 2026-11-28 | Fix UPDATE FROM so that it reads the correct column for the rowid when operating on a VIEW | - update.c(3) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/update.rs:623 |  |
| 298 | 77fe55c | 2026-11-28 | The sqlite3_incomplete symbol is not available with SQLITE_OMIT_COMPLETE. [bugs:/info/2026 | - loadext.c(4) | geçerli değil | SQLITE_OMIT_COMPLETE |  |
| 299 | df59a85 | 2026-11-29 | Remove incorrect ALWAYS() and NEVER() macros. | - alter.c(4) select.c(5) | port'ta var | testler C ile aynı: misc004.sql:- |  |
| 300 | 02f0219 | 2026-11-29 | Ensure that even a compound subquery does not return a subtype. [bugs:/info/2026-11-29T00: | - expr.c(16) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/exprcode.rs:877 |  |
| 301 | 2b69ca7 | 2026-11-29 | Apply the COLLATE-on-ORDER-BY compound conversion inside recursive CTEs. [bugs:/info/b41be | - select.c(12) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/select.rs:278, sqliters-codegen/src/select.rs:937 |  |
| 302 | 07f6351 | 2026-11-29 | Ensure the UPSERT works correctly in cases where there are a ridiculous number of terms in | - upsert.c(4) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/upsert.rs:165 |  |
| 303 | 6db2ad8 | 2026-11-29 | Disallow leading zeros on JSON5 floating-point literals in JSONB.  SQLite never generated  | - json.c(12) | port'ta var | testler C ile aynı: misc004.sql:- |  |
| 304 | c63fc2d | 2026-11-30 | Update API docs to reflect that unregistering an in-use VFS results in undefined behavior. | - sqlite.h.in(8) | geçerli değil | belge |  |
| 305 | f282fbf | 2026-11-30 | Enhance the super-journal recovery logic so that it accepts the super-journal hash compute | - pager.c(16) | port'ta var | kaynakta C kimliği anılır: sqliters-pager/src/super_journal.rs:165 |  |
| 306 | 8d36587 | 2026-11-30 | Add two corruption checks in btreeOverwriteCell(): (1) The 4-byte pointer to the first ove | - btree.c(9) | port'ta var | dokunulan testler C ile aynı (koord-t1==taban-c): corruptN.test:ID |  |
| 307 | 5ec1156 | 2026-11-30 | Have resolveSetExprSubtypeArg() look through CAST and COLLATE operators, so that a functio | - resolve.c(5) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/resolve.rs:823 |  |
| 308 | a41dafb | 2026-11-30 | Reject JSONB FLOAT and FLOAT5 values that have an exponent but no significand when the val | - json.c(2) | port'ta var | testler C ile aynı: misc004.sql:- |  |
| 309 | bffa8e0 | 2026-11-30 | If GENERATE ALWAYS has a comment in the middle, do not confuse it for a datatype. [bugs:/i | - build.c(25) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/build_tab.rs:343 |  |
| 310 | 9ab9d68 | 2026-11-30 | Change the default value of SQLITE_MAX_MMAP_SIZE on 64-bit hosts to 64GiB. | - sqliteInt.h(10) | belirlenmedi (sonraki tur) | MAX_MMAP_SIZE varsayılanı 64 GiB; PRAGMA mmap_size sınırı port'ta karşılaştırılmadı |  |
| 311 | e485cae | 2026-11-30 | Fix a problem leading to sqlite3_snapshot_cmp() returning the wrong answer if the least si | - wal.c(17) | port'ta var | dokunulan testler C ile aynı (koord-t1==taban-c): snapshot2.test:ID |  |
| 312 | 7177fbb | 2026-11-30 | When processing a CASCADE action, use a statement journal if the child table has any trigg | - fkey.c(20) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/fkey.rs:560, sqliters-codegen/src/fkey.rs:740 |  |
| 313 | b86c166 | 2026-11-30 | Enhance commit [9138223013] to have the planner treat virtual tables in joins even more si | - where.c(7) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/where_.rs:4508 |  |
| 314 | a950340 | 2026-11-30 | Fix EXPLAIN output for OP_VCheck. [bugs:/info/2026-11-30T15:07:45Zz/Bug 2026-11-30T15:07:4 | - vdbeaux.c(2) | port'ta var | testler C ile aynı: misc004.sql:- |  |
| 315 | dcb8522 | 2026-11-30 | Do not allow CREATE INDEX on a shadow table in defensive mode. [bugs:/info/2026-11-30T15:0 | - build.c(13) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/build_tab.rs:1431 |  |
| 316 | 74819fc | 2026-12-01 | On a DROP VIEW, reset the views at run-time, not at prepare-time.  Fix for bugs [bugs:/inf | - build.c(6) | port'ta var | testler C ile aynı: misc005.sql:- |  |
| 317 | dc811d2 | 2026-12-01 | Fix a harmless compiler warning. | - build.c(2) | geçerli değil | derleyici uyarısı |  |
| 318 | c4a7aa7 | 2026-12-01 | Defer schema resets while a virtual table xCreate method is running [bugs:/info/2026-11-30 | - vtab.c(2) | port'ta var | testler C ile aynı: misc005.sql:- |  |
| 319 | 91390e6 | 2026-12-01 | Avoid a data race condition in sqlite3VdbeSorterClose() that could lead to an inaccurate S | - vdbesort.c(1) | port'ta var | testler C ile aynı: misc005.sql:- |  |
| 320 | 0b3b828 | 2026-12-01 | In sqlite3TriggerList(), ignore RETURNING triggers that belong to a different statement. [ | - trigger.c(14) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/trigger.rs:28 |  |
| 321 | 01c844d | 2026-12-01 | Do not allow DDL statements while a prepare is in process, for example via a recursive cal | - vdbe.c(25) | port'ta var | dokunulan testler C ile aynı (koord-t1==taban-c): bestindexH.test:ID |  |
| 322 | 4952931 | 2026-12-01 | More aftershocks from the [fda1ef97ba5678a3] RETURNING trigger bug fix. | - trigger.c(45) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/trigger.rs:28 |  |
| 323 | b712057 | 2026-12-01 | When writing to WAL, write page data before the frame header in most cases. | - wal.c(21) | port'ta var | kaynakta C kimliği anılır: sqliters-pager/src/wal.rs:1738, sqliters-pager/src/lib.rs:9312 |  |
| 324 | 617b873 | 2026-12-01 | Harden the bytecode() and tables_used() virtual tables against malicious misuse.  Issues 4 | - vdbevtab.c(28) | özellik gelince (BYTECODE_VTAB) | bytecode()/tables_used() yok |  |
| 325 | 40fed3d | 2026-12-01 | Do not allow the internal SQL functions created for ALTER TABLE to be evaluated by express | - resolve.c(8) sqliteInt.h(2) | port'ta var | kaynakta C kimliği anılır: sqliters-codegen/src/resolve.rs:983 |  |
| 326 | 5af112c | 2026-12-01 | Fix the dbstat virtual table so that it tracks its schema by name, not by number, so that  | - dbstat.c(29) | port'ta var | kaynakta C kimliği anılır: sqliters-core/src/vtab.rs:2521, sqliters-core/src/vtab.rs:2532 |  |

## Sıra

- `y64-src.txt` 326 birimin hepsine sınıf verildi; **20 birim "belirlenmedi"** (7fd436e, 3bc2ad3, 58626f6, 31ebfdf, 08389a7, adb82e4, 016f94d, 815fb4e, 8f524bd, 774768a, b3b913b, 775f787, 9ab9d68 ve tabloda "belirlenmedi" yazan diğerleri): sonraki tur önce bunları sonda/okumayla kapatır.
- Kademe 2 ve 3 ile "port'ta var" sayılan 233 birimin koşul düzeyinde doğrulaması yapılmadı; sonda yazılabilecekler (SQL'den görünenler) için sonraki tur sonda dosyaları ekler. Tur 1'in en verimli bulgu kaynağı **test düzeyi farklar** oldu (koord-t1 ile taban-c farkı olan dosyaların alt testleri): `fts3*`, `types`, `badutf`, `zeroblob`, `recover*`, `fts4*` farkları bu turda trunk ile ilişkilendirilmedi (çoğu test düzeneği ya da ext).
- **Sonraki tur `y64-ext.txt` birim 1'den başlar** (155 birim), ardından `y64-shell.txt` (88), `y64-testc.txt` (12). Ext'te iki bulgu bu turda erken görüldü: 7ee00cd (port edildi) ve 27eb88c (port'ta var).

# Tur 2 (R64)

Dal `trunk-denetim`, worktree `/home/hakan/github/sqliters-ref`, taban `tek-c-yolu` acb2e108 (referans C `01d2ef3c`).

## F2.17: trunk `e524460b` -> `01d2ef3c` (15 commit, 2026-12-08 .. 2026-12-09)

Sayım: **port edildi 7** (ca41026, e6f06a2, e82aba8, eb1e19b, 4739a1f, cde531c, 60a897a), **port'ta var 1** (cb28ed8), **port edildi (test düzeyinde doğrulandı) 1** (8e6c3d1), **geçerli değil 5** (b4925aa, 1827d15, 0df8a19, 693d346, 01d2ef3), **özellik gelince 1** (3e11a82), **kaldı 0**. Toplam 15.

| C commit | Konu | C dosyası:satır | Sınıf | Kanıt | Port commit'i |
|---|---|---|---|---|---|
| b4925aa | Cygwin düzeltmeleri (Jan Nijtmans) | os_win.c (cyg* adları, osGetenv), os_win.h, shell.c.in:843, fp-speed-1/2.c | geçerli değil (platform) | Yalnız `__CYGWIN__` ve `_WIN64` derleme koşulları; port'un Windows VFS'i `os_win.c`'nin Cygwin kolunu taşımaz, `timeOfDay` yalnız `_WIN64` kolunda `GetSystemTimePreciseAsFileTime` seçer (CLI `.timer` süresi, çıktı biçimi aynı). Gözlenebilir çıktı aynı. | - |
| 3e11a82 | vec1: VEC1_THREADS=0 derlemesi | ext/vec1/vec1.c:2227 | özellik gelince | `grep -ri vec1 crates` boş; OZELLIKLER'de vec1 "yok". Düzeltme yalnız derleme hatası (kullanılmayan `vec1JobQueueNew`) ve iş parçacığı sayısı. | - |
| cb28ed8 | unixClose: POSIX danışma kilidi yarışı | os_unix.c:2356-2376 (unixClose), 3403-3421 (afpClose) | port'ta var | C düzeltmesi: sürücüyü `pLockMutex` tutarken kapatmak. Port `UnixFile::close` (sqliters-vfs/src/lib.rs:3666-3705) `inode_info` kilidini bütün blok boyunca tutar: `n_lock>0` ise dosya `pending_close_fds`'e, değilse `close_unix_files(closed)` aynı kilit altında çağrılır (`close_res = {...}` bloğu `inode` korumasını `close_file_fd` dönene kadar bırakmaz). `lock()` (lib.rs:3225) aynı mutex'i tutarak fcntl'i çağırır; yani başka bağlantının kilidi, kapatma ile araya giremez. afp macOS'a özgü (port'ta yok). `test/c/unix-closerace1.c` C iş parçacığı programı, Tcl paketinde değil. | - |
| 60a897a | round(X): tek argümanlı hızlı yol | func.c:512-520, func.test 4.41-4.43 | port edildi | Port, 439cec3'ten önceki `r+0.5` kesmesini taşıyordu (0.49999999999999994 -> 1.0, yanlış). C'nin yeni yolu `(i64)r` kesme + `f>=0.5`/`f<=-0.5` ile `i++/i--`. func.test: eski port 15032/15033, yeni 15033/15033. | 1ea0b318 |
| 1827d15 | Cygwin düzeltmeleri 2 | os_win.c, os_win.h, shell.c.in, fp-speed-*.c | geçerli değil (platform) | b4925aa ile aynı dosyalar; walsetlk testi Cygwin'e özgü. | - |
| ca41026 | bağlama değişince yeniden hazırlama: bayraklar Mem.uTemp'te | expr.c:3274, prepare.c:621, sqliteInt.h:4033, vdbeInt.h:229-280, vdbeapi.c:155-185, 1745-1765, 1883-1902, 2080-2116, vdbeaux.c:2205-2222, 2793-2800, 5480-5520 | port edildi | Port'taki u32 `expmask`/`smimask` (vdbeaux.rs `Vdbe`/`Program`, core `c_small_int_bind_mask`) kalktı. `Parse.var_rep` (aVarRep, `Parse::reprepare_on_bind` = `sqlite3VdbeReprepareOnBind`) -> `Program.var_rep` (MakeReady: yalnız SAVESQL ve `min(nVarRep,nVar)`) -> `Statement.c_var_rep`. `expire_for_binding` = vdbeUnbind + bind_int64 (ANY: tür/değer değişti; SMALL: `(0..=1)!=WAS01`), `clear_bindings_expires` = `uTemp&ANY`, `transfer_bindings` = `uTemp!=0`. Alt ayrıştırma (tetikleyici) kendi `var_rep`'ini taşır, atılır (C: sSubParse.aVarRep). `sqlite3_expr_is_integer` bağlı tamsayıyı bRSI=0'da da döndürür, `vv<=1` ise bRSI=2. Test: reprepare.test C 56/56, eski port 51/56 (1.5, 1.6, 1.7 düşüyordu), yeni 56/56; `tests/trunk_denetim.rs::reprepare_on_bind_per_parameter_flags`. | 61b6f97a |
| eb1e19b | sqlite3VdbeSetSql aVar'a dokunmaz | vdbeaux.c:70-76 | port edildi | Eski `expmask=0` sıfırlaması SAVESQL'siz deyim içindi; port'ta bayraklar yalnız SAVESQL ise programa girer (`make_ready`), `c_var_rep_of` V1'de 0 döner. | 61b6f97a |
| 0df8a19 | msys için UNUSED_PARAMETER | os_win.c | geçerli değil (platform) | Yalnız derleyici uyarısı. | - |
| 4739a1f | ca41026'nın performans düzeltmeleri | vdbeaux.c:2205-2222 (`initVarArray`) | geçerli değil (performans) | `initVarArray` yalnız `initMemArray`'in gereksiz alanlarını atlar; sonuç (`flags=MEM_Null`, `uTemp=0`) aynı. Port'ta aVar `Vec<Value>`, başlatma Null. | - |
| cde531c | regexp: niceleyiciden sonra niceleyici | ext/misc/regexp.c:504-515, 553-603 (`re_end_quantifier`), regexp2.test | port edildi | `a*?`, `a+?`, `a??`, `a{m,n}?` ve `X+*` artık bozuk atlama üretmez. Eski port regexp2: 84/92; yeni 92/92. C `sqlite3_ext` ile 9 desen karşılaştırıldı. | 4f372d59 |
| e6f06a2 | kod sadeleştirme ve açıklamalar | vdbeInt.h, vdbeapi.c, vdbeaux.c | port edildi | ca41026/e82aba8'in net sonucu uygulandı. | 61b6f97a |
| e82aba8 | bağlama-expire mekanizması: gereksiz yeniden hazırlamayı azalt, genelleştir | expr.c, prepare.c, sqliteInt.h, vdbeInt.h, vdbeapi.c, vdbeaux.c, analyze3.test, reprepare.test | port edildi | ca41026 ile aynı mekanizma; WAS01 ölçütü (`bRSI==2`) ve `sqlite3_clear_bindings`'in yalnız ANY ile expire etmesi bu commit'te. analyze3.test: stat4 derlenmediği için C'de de boş (0 alt test). | 61b6f97a |
| 8e6c3d1 | vdbeRecordCompareString küçültme/hızlandırma | vdbeaux.c:5110-5125, index.test 24 | port edildi | İki baytlık seri tür satır içi çözülür, `aKey1[2]>=0x80` ise genel rutine düşülür. index.test: 302/302 (eski port da 302/302, davranış aynı). | 8dfb7033 |
| 693d346 | gereksiz memset'i atla | btree.c:7173 | geçerli değil (performans) | `memset(p,0,0)` işlem yapmaz; `fillInCell` çıktısı aynı. Port `fill_in_cell` (btree/src/insert.rs:343) yerel yükü `memset` ile değil `local_zero` ile (sıfır baytları ayrı sayılır) kurar; yerel veride gözlenebilir fark yok. | - |
| 01d2ef3 | balance_nonroot döngü açma | btree.c:8253-8283, 8545-8563 (`balanceLoadCells`) | geçerli değil (performans) | `apCell[]` dolumunun dörderli açılımı, aynı işaretçileri aynı sırayla yazar; yalnız `assert(b.nCell+limit<=nMaxCells)` eklenir. Gözlenebilir sonuç aynı; port `balance_nonroot_inner` (btree/src/balance.rs:1655) hücreleri kendi vektör yapısıyla toplar, açılım karşılığı gerekmez. | - |

### Faultsim toplamları ve tkt-9f2eb3abac

Yeni C tabanında değişen faultsim dosyaları (fts5fault1-9/A/B/E/F/G/H/I, fts5securefault, rtree3, crash, fts3fault*, fts4merge2) ve tkt-9f2eb3abac (220 -> 222) **rastgelelik değil, ayırma noktası değişikliğidir**. Aralıkta C'nin hazırlık yolunda ayırma ekleyen tek değişiklik ca41026/e82aba8: `sqlite3VdbeReprepareOnBind` (vdbeaux.c:5503-5509) ilk işaretlemede `sqlite3DbRealloc(aVarRep)` yapar ve `sqlite3ParseObjectReset` (prepare.c:621) serbest bırakır; bu SAVESQL ile hazırlanan ve WHERE/LIMIT/LIKE'ta bağlı parametre kullanan her deyimde (FTS5 ve rtree'nin kendi deyimleri dahil) bir OOM noktası ekler. tkt-9f2eb3abac 3.x gövdesi `a=? AND b=? ...` (beş parametre, `OP_Variable` yerine eşitlik kısıtı) bu yolu kullanır: ayırma sayısı +1 (ilk işaretlemede realloc); +2 farkı bu realloc'un iki ayrı hazırlamada (ilk hazırlama ve schema sonrası yeniden hazırlama) çalışmasından beklenir. Bu bölüm kaynak okumasına dayanır: aralığın eski C ikilisi `d31-df2a503/testfixture` yeni test dizinini kuramadığı için ara C derlemesi (commit bisect) yapılmadı. Diğer 13 commit ayırma yolunu değiştirmez (vdbeRecordCompareString, balance, round, regexp, Windows). Port tarafı: bayraklar `Vec<u8>`, ayırma bütçeli nokta değil (küçük sabit ayırma, "hayalet bayt yasak" ile uyumlu); faultsim sayıları zaten `bellek-sayi` sapma sınıfında (docs/SAPMALAR.md) ve bu fark yeni bir kapsam eksiği doğurmaz. Bu dosyaların Rust toplamı değişmez.

### Doğrulama

- C (testfixture 01d2ef3c) / koord-r61 (eski port, eski referans) / bu dal (`target/debug/tclsuite`): reprepare 56/56 | 42/42 | 56/56; regexp2 92/92 | 81/81 | 92/92; func 15033 | 15030 | 15033/15033; index 302 | 120 | 302/302; regexp1 106/106; bind 118, bindxfer 8; tkt-9f2eb3abac 222 | 6 | 6/6 (sayı bellek-sayi). where*/like*/limit/select*/analyze*/rowvalue*/indexedby/e_resolve/e_select/e_vacuum/expr/bestindex*/corrupt*: koord-r61 ile aynı (e_expr-22.1.1 ve corruptH 1.3/2.3/3.3 koord-r61'de de düşüyor, bu turdan bağımsız).
- `cargo test --test trunk_denetim`: 9/9. `explain_equals_c` (`-p sqliters -p sqliters-codegen`, özellik birleşimi için): geçiyor; `explain_cases.txt` yeni C ikilisinden yeniden üretildi, gerçek fark yok (3 fark: regexp'in `sqlite3_ext`'te yüklü olması, `Blob` P4 kaçışı yapıntısı, çok deyimli girdi yapıntısı).
- `tests/sqlite_test_manifest.json` yeniden üretildi (`--check` 341 giriş senkron), kaynak kimlikleri `ffdcaad7...` (`sqlite_source_id` ve `fts5_source_id`).

## Iş B (F2.16 "Sıra"): 20 "belirlenmedi" birim kapatıldı

Kanıt: C ikilisi (`sqlite3_ext`) ile Rust CLI/tclsuite aynı girdide karşılaştırıldı (scratch `p*.sql`). Sınıf sayımı: **port edildi 4** (016f94d, 8f524bd, 774768a, 775f787), **port'ta var 13**, **geçerli değil 3**; kaldı 0.

| # | C commit | Konu | Sınıf | Kanıt | Port commit'i |
|---|---|---|---|---|---|
| 32 | 7fd436e | UTF-16 BOM, sütun önbelleği | port'ta var | BOM'lu 3000 karakterlik UTF-16 metin (taşma sayfası), `length`/`hex`/`substr`: C ile aynı; bind2.test 15/15. Port metni bayt tamponu olarak taşır, BOM'u `MemSetStr` gibi yutmaz. | - |
| 34 | 3bc2ad3 | branch-3.54 birleştirme (= 78793be, clear_bindings) | port'ta var | vdbetrunk.test 78793be; e82aba8 ile yeniden yazıldı (61b6f97a). | - |
| 40 | 58626f6 | where.c whereLoopAddOr: `EP_OuterON` | port'ta var | where_.rs:2606 (trunk 58f8fe5 yorumu): aynı koşul. | - |
| 43 | 1f3e5e7 | ALTER DROP COLUMN: RealAffinity silinir | port'ta var | alter.rs:629 `delete_prior_opcode(OP_RealAffinity)` (trunk cc04298). | - |
| 63 | 31ebfdf | integrity_check sayaçları, materialize CTE `OP_Once` | port'ta var | select.rs:4311-4325 ve pragma.rs:1120; `EXPLAIN PRAGMA integrity_check` (153 satır) ve materialize CTE EXPLAIN'i C ile bayt bayt aynı (p63). | - |
| 68 | 1778ff4 | ENC_KEEPBOM (bind_value UTF-16) | port'ta var | bind2.test 15/15 (UTF-16 `bind_value` BOM testleri). | - |
| 69 | 19e832b | WAL salt okunur -shm yarışları | port'ta var | wal.rs:882 (`memcmp` başlık denetimi, READONLY_CANTINIT) ve wal.rs:1016 (`HeaderNowValid`). walroshm.test 2/6 yalnız test düzeneği yüzünden (testvfs `xShmMap` READONLY `WAL_SHM_RDONLY` kurmuyor; ACIK_MADDELER Y-66, devir btree-esit.md "Kalan 1"); olay enjeksiyonsuz tek okuma bile düşüyor (scratch `ro1.test`). | - |
| 80 | 814fd8e | parse.y BETWEEN: `EP_Collate` | port'ta var | parse.rs:1040. | - |
| 99 | 08389a7 | `-DevTest` optimizasyon bayrağı | port'ta var | optname.rs:29 (`1<<20`); `.testctrl optimizations` listesi C ile aynı. | - |
| 134 | adb82e4 | Parse.sNameToken alan yeri | geçerli değil | Yalnız struct düzeni, "harmless UBSAN". | - |
| 135 | b1f0aa4 | OP_SeekRowid, derleme-hata ayıklama | geçerli değil | vdbe.c:5726 koşulu yalnız `assert` düşürür: `Str|Int` birlikte iken önceki kod metni yeniden çözüp aynı tamsayıyı verir; `Str|Real` için ikinci dal aynı sonucu verir. | - |
| 151 | 5753ef1 | analyzeAggregate: alt sorguda indeks ifadesi çevirme | port'ta var | expr.rs:2520 (`walker_depth>0`); indexexpr1 144/144. | - |
| 161 | 016f94d | clearOuterOnExpr: seçim geri çağrısı yok | port edildi | select.c:522; walker `x_select_callback=None` alt sorguyu gezmez (walker.rs:164). Gözlenebilir fark yok (alt sorgu imleç numaraları dış `iTable` ile çakışmaz); test yok. | 0455f5fb |
| 185 | 815fb4e | pragma.c her zaman doğru dal -> assert | geçerli değil | `mxCol>=0` her zaman; kod aynı programı üretir (integrity_check EXPLAIN aynı). | - |
| 193 | 8f524bd | dbpage: pgno tamsayı olmalı | port edildi | **Gerçek fark bulundu**: `pgno='2abc'`, `2.0`, `2.5`, `'3e0'` port'ta sayfa 2'yi/3'ü seçiyordu, C hiçbir satır. `numeric_integer()` = `sqlite3_value_numeric_type()==SQLITE_INTEGER`. `tests/trunk_denetim.rs::dbpage_pgno_must_be_an_integer`. | 5cbc704e |
| 239 | 7dd0055 | DBCONFIG_FP_DIGITS kapalı, TESTCTRL_FP_DIGITS | port'ta var | `.testctrl fp_digits`, `-unsafe-testing` ve `capable('unsafe-testing')` C ile aynı çıktı; `test_control_fp_digits` (tek_c_yolu_tests.rs:198); `.dbconfig`'te fp_digits yok. | - |
| 255 | 774768a | windowExprGtZero int64 | port edildi | `ROWS BETWEEN 4294967296 FOLLOWING ...` programı iki komut eksikti (84/82); artık `1 FOLLOWING` ile aynı. `window_frame_offset_beyond_32_bits`. | 9aab4d7b |
| 273 | b3b913b | UNION-LIMIT köşe durumları | port'ta var | select.rs:3090 `select_is_union_and_union_all`, merge.rs:151 `SRT_Table` koşulsuz; 4 bileşik için EXPLAIN (360 satır) ve sonuç C ile aynı. | - |
| 285 | 775f787 | ExprIsConstantOrGroupBy önceki hatada çıkar | port edildi | expr.c:3027; `constant_or_group_by_after_error` (kendi başına düşmeyen bir bekçi, hata mesajı aynı). | 9aab4d7b |
| 310 | 9ab9d68 | MAX_MMAP_SIZE 64 GiB | port'ta var | `PRAGMA mmap_size` ilk değer 0, 999999999999999 -> 68719476736; C ile aynı. | - |

Not: `cargo test -p sqliters-core --lib` içinde üç test (`main_integrity_check_has_c_one_shot_prepare_lifecycle`, `main_check_pragma_{decimal,numeric}_limit_has_c_one_shot_prepare_lifecycle`) düşüyor; bunlar d31 tam denetiminde de düşüyor (`d31-cargo-fails.txt`), bu turun değişikliklerinden bağımsız (vdbeRecordCompareString'i geri alarak ayrıca denendi).

## Tur 2: durum ve kalan işler (R64 sonu)

**Yapılan (dal commit'leri, tabana göre):** 1ea0b318 (round), 4f372d59 (regexp), 8dfb7033 (vdbeRecordCompareString), 61b6f97a (bağlama-expire bayrakları, 5 C commit), bf93918b (kaynak kimlikleri + manifest), 7b498a7c (F2.17 tablosu), 0455f5fb (clearOuterOnExpr), 5cbc704e (dbpage pgno), 9aab4d7b (window int64 + ExprIsConstantOrGroupBy), bu not. `tests/trunk_denetim.rs`: 12/12.

**Şu anki durum:** çalışma ağacı temiz (yalnız koordinatörün yerel `ROOT=` değişikliği olan `tools/c-ref/{run-one.sh,run-all.sh,report.py}` ve `ref-*.log` izlenmeyen dosyaları var; commit edilmedi). Yarım iş yok.

**Değişen paylasim alanı dosyaları:** `crates/sqliters-core/src/lib.rs` içinde yalnız bağlama/expire yolu: `Statement.c_var_rep` alanı (:8375 çevresi), `bind_var_rep()` (eski `small_int_extremum_bind_mask`, :8570), `c_var_rep_of`/`c_any_var_rep`/`clear_bindings_expires`/`expire_for_binding` (:10423 çevresi, eski `c_bind_expmask` ailesi), `transfer_bindings` (:12372). Hazırlama sürücüsünün (:11400-13100) içinde yalnız iki satır: `let c_var_rep = bind_var_rep(...)` (:11713) ve `self.c_var_rep = bind_var_rep(...)` (:12838) çağrıları. `cgen.rs`: `SelectSchemaUse.smimask` -> `var_rep`. Birleştirmede paylasim dalı bu satırlara dokunduysa elle çözülmeli.

**Kalan işler (öncelik sırasıyla):**

1. **Test düzeyi fark listesi (en verimli kaynak).** `taban-c.tsv` ile `koord-r61.tsv` arasında 245 dosya farklı; bellek-sayi, Y-65 (badutf), Y-66 (swarmvtab, uri, mutex, cksumvfs, dbstatus, walroshm, misc8, dbpagefault) dışında trunk'la ilişkilendirilmemiş, kısa alt test listeleri: recover1-12.2/14.2, recovercorrupt2-4.1, recoverold-2.6 (recover.rs; "database disk image is malformed", ACIK_MADDELER:332 `>=100` / C `>=108` ile ilişkili olabilir; recover trunk commit'leri d246ad4, cc6c325, 1c59e60, ccfe1df, 007df2b, a4b453a), capi3-10-1..6 ve capi3c-14.1, fts3ao-2.5/2.9, fts3corrupt4 (10 alt test), fts4content-10.x, fts3misc-7.1, fts4unicode-12.1, interrupt2-3.1.2, misuse-1.4, readonly-1.3, tkt-f7772-2.2, tkt-fc62af4523.5/.6, vtab2-5.3, fkey1-8.3, fordelete-3.1/3.2, memdb1-830, types-2.x.3, types3-1.6, zeroblob-1.x, fuzz3-261.*, fuzzerfault, unionvtabfault. Her biri C karar noktasına bağlanıp kapatılmalı (C ile aynı çıktı kuralı).
2. **`y64-ext.txt` (155), `y64-shell.txt` (88), `y64-testc.txt` (12) birimleri sistematik geçilmedi.** Bu turda yalnız SQL'den görünen ext birimleri C `sqlite3_ext` ile Rust CLI'de karşılaştırıldı (aynı): decimal (NULL, -0, decimal_cmp, collation), ieee754*, uint collation, regexp `|`/`^` önceliği, generate_series dize/blob kısıtı ve `ORDER BY rowid DESC`, `.testctrl optimizations`. CLI'de `csv`, `zipfile`, `fts4` yok; bunlar için Tcl testleri (`zipfile*.test` 0 alt test, port'ta "empty": test düzeneği) gerekir. Shell tarafında `c-sql.tsv` ile `koord-r61-sql.tsv` farkı yalnız bilinen misc004/misc005/zipfile3 ve fkey08/09/misc002/003 alt test sayıları (özellik varlığına bağlı).
3. **0a4a0aa** (`MemPage.isInit` sayfa denetimi, corruptH 1.3/2.3/3.3): bu turda dokunulmadı; btree-esit alanı.
4. **walroshm.test (Y-66):** kod tarafı (wal.rs:882, 1016) var; eksik olan testvfs `xShmMap` SQLITE_READONLY -> `WAL_SHM_RDONLY` ve `xFileControl(LOCK_TIMEOUT)` düzeneği (harness.rs). Olay enjeksiyonsuz tek okuma düşüyor (scratch `ro1.test`: `sqlite3 db2 test.db -vfs tvfs -readonly 1` + xShmMap READONLY -> "attempt to write a readonly database").
5. Ara C derlemesi: faultsim sayı değişiminin ca41026/e82aba8'e bağlanması kaynak okumasına dayanır; kanıt için commit-başına testfixture derlemesi (instrumented) yapılabilir (düşük öncelik, R+ kararı sayıları taklit etmeyi yasaklar).

# Tur 3 (R66)

Dal `trunk-denetim`, başlangıç d8f89600, referans C 01d2ef3c. Ajan: R66. Bağlam dolduğu için not erken yazıldı; **y64-ext/y64-shell/y64-testc birim listeleri birim birim tabloya dökülmedi** (aşağıda "Kalan"). Yapılanlar test düzeyi fark -> kök neden -> port yoluyla yürütüldü; her satır bir commit.

## Yapılanlar (test düzeyi fark -> birim bağlantısı)

| # | birim | konu | C dosyaları | sınıf | kanıt | port commit |
|---|---|---|---|---|---|---|
| 1 | recovercorrupt2-4.1 (ext/recover) | WAL başlıklı memdb açılışı CANTOPEN | btree.c:3371 lockBtree, pager.c:7754 | port edildi | tests/trunk_denetim.rs `memdb_with_wal_header_cannot_open`; memdb1-810/820 korunur | git log: "memdb" |
| 2 | fts3misc-7.1, fts4unicode-12.1 | integrity-check metni ilk NUL'da kesilir (tokenizer nText=-1) | fts3_write.c / fts3.c | port edildi | `fts3_integrity_check_stops_at_nul` | git log |
| 3 | fts3ao-2.5/2.9 | xRename hatası çıplak rc (fts3DbExec) | fts3.c:3969 | port edildi | `fts3_rename_failure_reports_bare_result_code` | git log |
| 4 | shell.c.in: .help usage (.check/.testcase/.clone/.eqp/.safe), `.selftest`, hexdb stdin kilit, `-v` .check | CLI | shell.c.in | port edildi | crates/sqliters-cli/tests/cli_trunk_denetim.rs (3 test) | git log |
| 5 | corruptH-1.3/2.3/3.3; 0a4a0aa ailesi | clearDatabasePage refcount, clearCellOverflow refcount, moveToRoot'ta yüklü kök sayfanın intKey denetimi; `Btree::mark_single` (BTREE_SINGLE) | btree.c:10313, 7024, 5595 | port edildi (MemPage.isInit yok: canlı bayrak baytı okunur) | `shared_page_reuse_is_detected_like_c`; corruptH 9/9, delete*, corrupt2, tkt3918 geçer | c44215aa |
| 6 | readonly-1.3 | RDWR açılış düşünce salt okunur park edilmiş fd'yi yeniden kullan | os_unix.c:6730 findReusableFd | port edildi | `readonly_fallback_reuses_parked_descriptor`; readonly 4/4 | abefffb9 |

## Test düzeyi farklar: bağlantı / durum

- recover1-12.2/14.2, recoverold-2.6: recover çıktı bağlantısı varsayılan VFS'te, tester pending-byte sayfası (0x10000) yalnız harness VFS'inde -> **kaldı (R65/yetenek alanı)**.
- fts4content-10: `fs` modülü (tcltest harness) -> kaldı (R65).
- capi3-10 (OOM enjeksiyonu), capi3c-14.1 (sqlite3_bind_text 0: Tcl tarafı MISUSE'u hata saymıyor), interrupt2-3.1.2, misuse-1.4 (`x_sqlite_exec`, tcltest komutu), tkt-fc62af4523.5/6 (`sqlite_abort`, tcltest), fordelete-3.x ve types-2.x (`btree_cursor`/`btree_open` tcltest komutları yok), zeroblob-1.x, types3-1.6 (bytearray tipi): tcltest/test*.c alanı -> **kaldı (R65/yetenek)**; hiçbiri bu turda trunk birimine bağlanmadı.
- vtab2-5.3: hata metninde bozuk ad ("table \xNN already exists") -> yalnız C'de "malformed database schema ... already exists"; inceleme bekliyor (şema yükleme, paylasim alanı olabilir).
- fkey1-8.3: C `database disk image is malformed`, port `malformed database schema (sqlite_autoindex_sqlite_stat1_1) - orphan index`; REINDEX yolu; incelenmedi (paylasim/schema).
- memdb1-830: önceden açık, incelenmedi.
- corruptC-2.2, fuzz3-261/962: koord-r61'de de aynı (beklenen), yeni gerileme yok.

## Doğrulama

- Dar Tcl koşuları (JOBS=2/3): r66reg (corrupt*, btree*, delete*, insert*, update, vacuum*, savepoint*, trans*, index* ... 72 dosya) tamamlanan 35+ dosyada taban-c'ye göre yeni fark yok (collate1 bellek-sayi, corruptC-2.2, fuzz3 = bilinen); r66ext (155'e yakın ext/fts3/rtree/geopoly dosyası) tamamlananlarda yeni başarısızlık yok; fts5aj timeout (I/O yükü), expert1 empty bilinen.
- C ile karşılaştırma betikleri (rtree/geopoly 27 test, fts3/4/aux 25 test): fark 0.
- `cargo test -p sqliters-btree`, `-p sqliters-vfs`, `--test trunk_denetim` (17 test) geçer.

## Kalan (öncelik sırasıyla)

1. y64-ext (155) / y64-shell (88) / y64-testc (12) birimlerinin tek tek tablosu (tur 1 biçimi). Elde: ext SQL davranışları C ile eşit (rtree, geopoly, fts3/4/aux, csv, recover SQL); CLI bu turda yalnız yukarıdaki 4 kalem farklıydı. Önceden açık: percentile/bytecode/zipfile/fossildelta/vtablog/vfslog/.dbinfo/.archive/.load yok.
2. vtab2-5.3, fkey1-8.3, memdb1-830 inceleme.
3. r66ext ve r66reg tamamlanınca `report.py summary r66ext taban-c` ile tam karşılaştırma (iş bitiminde arka planda sürüyordu).

# Tur 4 (R69)

Dal `trunk-denetim`. Birim tabloları ayrı dosyada: `docs/devir/trunk-denetim-tur4.md` (y64-ext 155, y64-shell 88, y64-testc 12; hiçbiri "belirlenmedi").

## Öncelikli düzeltme (koordinatör isteği): sahte SQLITE_CORRUPT

Commit 3fb1cfbe: c44215aa'nın `clearDatabasePage` referans sayısı denetimi (`page_refcount(pgno) != 1+(pgno==1)`) kaldırıldı. Port'un sayfa sabitlemeleri (deyim düzeyinde sanal imleçler, `read_scans`, `wr_roots`) C'nin `nRef`'i değil; aynı deyim dizisi DROP TABLE'da sahte "database disk image is malformed" veriyordu (`dc.sql` yeniden üretimi artık `ok`). `clearCellOverflow` ve `moveToRoot` denetimleri kaldı. corruptH 9/9 geçiyor (`shared_page_reuse_is_detected_like_c`, Tcl). Denetim, yalnız açık BtCursor'ları sayan model (Y-67, paylaşılan MemPage/nRef) gelince geri konur; `BtShared.single` alanı bu yüzden duruyor (şimdilik kullanılmıyor).
Doğrulama: `v6b_defer_foreign_keys` (7), `phase5_analyze_and_planner`, `trunk_denetim` (17), `-p sqliters-cli --test cli_c_parity_5j` (76) geçer; Tcl corrupt2/corruptH/delete*/fkey*(fkey1-8.3 bilinen)/savepoint* geçer.

## Port edilenler (commit 0863a3f1, `crates/sqliters-cli`, `misc_ext/diskused.rs`)

| birim | C | düzeltme | test |
|---|---|---|---|
| f565c8e (bug 23d77b5d47908a41) | diskused.c:272 | %0.0001 altı `<0.0001` (Rust `1e-05.0%` yazıyordu); shell7-2.4 | `dualrep_blob_diskused_percent_and_uri_vfs_error` ve `.diskused` sondası |
| Y-64 shell `.dbinfo` | shell.c.in:6397 | `.dbinfo ?DB?` + yardım satırı (HAVE_RECOVER; port'ta dbpage var) | `dbinfo_lists_the_header_and_schema_counts` |
| 482fb15 dualrep | shell.c.in:5426 | `sqlite3_value_text()` BLOB'u TEXT yapar (`dualrep(x'00')` quote modda `''`) | aynı test |
| URI açılış hatası | main.c openDatabase | `.open file:x?vfs=bogus` iletisi "no such vfs: bogus" (Rust genel "unable to open") | aynı test |

## Bulunan, port edilmeyen (kök nedenli)

- **eb14d27 / prepare kuyruğu (paylasim alanı):** hata veren deyimde `pzTail` C'de hatayı tetikleyen belirtecin sonudur (`sqlite3RunParser`: `zTail = zSql` döngü kırıldığında); core hata yolu kuyruk döndürmüyor (codegen `Parse.z_tail` var, `PrepareResult::Error` taşımıyor). Tcl sondası (`sqlite3_prepare db $sql -1 TAIL`): `garbage here; select 1` C `{ here; select 1}`, Rust `{}`; `select 1 2 3; select 4` C `{ 3; select 4}`, Rust `{}`; `create table x(a,a); select 5` C `{; select 5}`, Rust `{ select 5}`; `select 'abc` C `'abc`. Görünür sonuç: `sha3_query('select 1; garbage here')` iletisi (C ` garbage`, Rust ` garbage here`).
- **b895bb3 / `.eqp full` (core stmt_explain):** C aynı deyimi mod 2 ile hazırlayıp `sqlite3_stmt_explain(1)` ile yeniden hazırlamadan listeler (vdbeapi.c:2163); EQP modunda derlenmiş programdaki `OP_Explain` satırları görünür. Rust CLI iki ayrı deyim hazırlıyor (main.rs:2014) ve `c_stmt_explain` (lib.rs:10513) her zaman yeniden hazırlıyor: `.eqp full` çıktısında `Explain` satırları ve kaymış adresler yok.
- **vtab2-5.3 (şema yükleme):** UTF-16 veritabanında `CREATE VIRTUAL TABLE %C9` C: rc 11 "malformed database schema (X) - table X already exists" (OP_ParseSchema hatası initCallback sarmalıyla CORRUPT olur); port rc 1 "table X already exists" (sarmal yok). fkey1-8.3 (REINDEX, C düz "malformed", port "orphan index") aynı aileden: init sırasındaki hata sarmalı/kod eşlemesi. Her ikisi paylasim (şema yükleme).
- **memdb1-830:** deserialize edilmiş (20 KB kesik) WAL başlıklı memdb, `PRAGMA locking_mode=exclusive` altında açılıyor (heap -shm); C `PRAGMA wal_checkpoint` "malformed" verir, port `0 -1 -1`. Kök neden aranmadı: pager/wal (btree-esit); olası yol lockBtree -> sqlite3PagerOpenWal -> checkpoint sırasında kesik sayfa 3.
- **misc004.sql 2000-2004:** `percentile()` CLI'da kayıtlı değil (27eb88c); `misc005.sql 2800`: `PRAGMA hard_heap_limit` + `sha1_query(zeroblob(10000000))` C OOM, port özet verir (bellek-bayt, zeroblob bütçe dışı); 3550 (e628951) paylasim.
- CLI profili: Rust CLI = `sqlite3_ext` (modül/işlev kümeleri birebir aynı). `bld/sqlite3`'te fazla olanlar: fts3/fts4/fts4aux/fts3tokenize, bytecode/tables_used, sqlite_stmt, zipfile, percentile*/median, sqlar_*, sqlite_offset, unknown. Özellik gelince.

## Sayım

y64-ext: port'ta var 127, özellik gelince 15, geçerli değil 10, port edildi 1, kaldı 2. y64-shell: port'ta var 70, geçerli değil 13, port edildi 2, özellik gelince 2, kaldı 1. y64-testc: port'ta var 10, geçerli değil 2.
Not: kademe 3 ("testler C ile aynı") dosya düzeyinde; fts5/fts3 bozuk-kayıt sertleştirmelerinde Rust sınır denetimi CORRUPT_VTAB döndürüyor, kanıt ilgili corrupt*/secure* testleri.

## Kalan

1. Prepare kuyruğu (eb14d27), `.eqp full` (b895bb3), şema-yükleme sarmalı (vtab2-5.3, fkey1-8.3): paylasim.
2. memdb1-830.
3. `clearDatabasePage` referans denetimi: Y-67 ile.
4. `.archive/-A`, `.load`, zipfile, percentile, bytecode, fossildelta, vtablog/vfslog/vfsstat, btreeinfo, RBU, expert, vec1: özellik gelince.

# Tur 5 (R75, btree/pager: sayfa modeli, tembel hücre, OP_JournalMode)

Dal `trunk-denetim`, başlangıç 74a96045, referans C 01d2ef3c. Commitler: bb93739e, bff01275, 200894ff, 71b3cf87 (+ bu not).

## Yapılanlar

| # | konu | C karar noktası | sonuç | commit |
|---|---|---|---|---|
| 3 | OP_JournalMode yoklaması kaldırıldı (`transition_journal_mode`, `apply_journal_mode_on_slot`, `Pager.header_probed_once`) | vdbe.c:8392 OP_JournalMode dosyayı okumaz; WAL kipi yalnız `lockBtree` (btree.c:3371-3386) öğrenir; `journal_mode` pragma bayrağı `NeedSchema` (tool/mkpragmatab.tcl:186), yani hazırlık şemayı okur | dbpagefault 148/148 kaldı; journal*/pager*/pragma*/wal* d31'le aynı; CLI WAL açılış denemeleri C ile aynı | bb93739e |
| 1 | `clearDatabasePage` referans denetimi geri kondu | btree.c:10320 `(openFlags&BTREE_SINGLE)==0 && PagerPageRefcount != 1+(pgno==1)`; `sqlite3BtreeDropTable` (10447) önce `sqlite3BtreeClearTable` (10385) çağırır, o da `saveAllCursors` ile açık imleçlerin sayfalarını bırakır | Sahte CORRUPT'un kökü denetim değil, port'un OP_Destroy'unda `saveAllCursors`'un olmamasıydı (FK düşürme programının imleci sayfa 3'te ikinci başvuruyu tutuyordu). `OP_Destroy` artık `save_db_cursors` çağırıyor. dc.sql `ok`, corruptH 9/9 | bff01275 |
| 2 | corruptC-2.2: `replace_cell` hücre göstergesini `findCell` gibi maskeler, aralık denetimi yok | btree.c:9693 yalnız `idx>=nCell`; `findCell` = `aData + (maskPage & get2byteAligned(..))`; aralık denetimi yalnız `PRAGMA cell_size_check` altında `btreeCellSizeCheck`'te (btree.c:2208) | UPDATE geçer, integrity_check çıktısı ve veritabanı baytları C ile aynı; corruptC 99676/99676 | 200894ff |

Testler: `tests/trunk_denetim.rs` `drop_table_with_open_cursor_passes_clear_database_page_check`, `replace_through_wrapped_cell_pointer_like_c` (71b3cf87).

## Y-67 değerlendirmesi (paylaşılan MemPage)

- Port'ta `isInit` paylaşımı kısmen var: `bc_page_is_init`/`bc_mark_page_init` (btcursor.rs, `init_pages` + `pcache_epoch`) C'nin `MemPage.isInit` baytını sayfa önbelleği dönemine bağlı küme olarak tutar. Eksik olan sayfa başına paylaşılan `intKey/leaf/nCell` kopyası: her `PageMeta` imleç başınadır, yazma yolları (`PgKind::decode`) ham bayttan yeniden çözer.
- `clearDatabasePage` denetimini gerektiren asıl neden (açık imleç sayfası) C'nin `saveAllCursors` akışıyla çözüldü; başka pin (`read_scans`, `wr_roots`) bu denetime girmiyor (dc.sql, delete*/drop*/fkey* sonuçları aşağıda).
- `moveToRoot`'taki canlı bayrak okuması (c44215aa) kalır: imlecin kendi `PageMeta`'sını sayfanın o anki bayt değeriyle tazeler. C ile ayrım yalnız sayfa baytlarının `btreeInitPage`/`pageReinit` olmadan değişmesinde (sqlite_dbpage UPDATE gibi) görünür; C orada eski `intKey`'i kullanır, port yeni baytı. Tam model (pcache ek alanında paylaşılan MemPage) kalan iş.
- `ParsedPage::parse` (page.rs) yalnız `scan_table` (testlerde), `ptrmap::relocate` ve eski indeks silme yolunda (lib.rs `Step::Parsed`) kalıyor; hepsi hücreleri hevesle çözer ve `raw_cell_offset` ile `off < ptr_end || off >= usable` reddeder. C'de bu denetim yok (findCell maskeler). corrupt*.test dosyalarında bunlar görünür fark üretmiyor; ayrıca `insert.rs` eski yollarında (satır ~104-119, ~1158-1183, ~1367, ~1651) benzer aralık denetimleri var. Kapsamlı lazy-cell portu için sonraki adım: bu fonksiyonları `bc_find_cell` (maskeli) üzerine kurmak.

## Bulgu (kapsam dışı): pager1-44.3

d31'de de düşüyor (`[31 16]`, C `[31 31]`). Neden: `PRAGMA max_page_count` sınırı core'da `slot.max_page_count` olarak tutuluyor ve her yazma deyiminde pager'a itilip sonra sıfırlanıyor (`with_write_host`, vdbe_host.rs:3018-3039); C'de `Pager.mxPgno` pager'da kalıcıdır ve `pager_playback` (pager.c:2990) ile `pagerPagecount` (pager.c:3391) onu yukarı çeker. ROLLBACK sonrası bu yükseltme slot'a yansımıyor. Düzeltme: `mxPgno`'yu pager'a taşımak (slot alanını kaldırmak; VACUUM'da pager değişimi dikkate alınmalı).

## Kalan

1. Tam paylaşılan MemPage modeli (yukarıda), `ParsedPage` ve eski `raw_cell_offset` yollarının `bc_find_cell` maskesine geçirilmesi.
2. pager1-44.3 (mxPgno taşıma).

# Tur 6 (R78, btree/pager)

Dal `trunk-denetim`, başlangıç d299f51b.

| konu | C karar noktası | sonuç | commit |
|---|---|---|---|
| mallocH-5.transient.0 (kök: R71 732873f7, k3 40/40 -> k4 39/40) | build.c:5482-5504 `sqlite3OpenTempDatabase`: `sqlite3BtreeOpen` hatası `sqlite3OomFault` + `return 1`; pragma.c:471 ve vacuum.c:131 kodüretimi keser | prepare-first TEMP'i üretecin içinde açıp sonucu atıyordu; `Host::note_temp_opened` artık rc döner, prepare "out of memory" ile biter. malloc*, vacuum, pragma, attach geçiyor | 6ae60dfd |
| thread3 1/3 (kök: R65 c0294ea8 süreç VFS kaydı) | os.c:373-456 `vfsList` süreçte bir kez tohumlanır | her `SqliteTestHost` listeyi boşaltıp yeniden tohumluyordu; worker iş parçacığı listeyi boşaltınca öbür iş parçacığında `vfs_find(None)==None` -> MISUSE. Worker artık tohumlamaz (`new_worker_shared`). thread3 3/3 x4 | 94a21c6f |
| pager1-44.3 | pager.c:3929, 5140, 2990, 3391 | `mxPgno` pager'da kalıcı; `DbSlot.max_page_count` ve `with_write_host` itme/sıfırlama silindi | (mxPgno commit) |
| phase1_tcl_handle_lifecycle dalgalanması | sqlite3PendingByte süreç geneli | dosya içi `RwLock`; 10 koşu art arda 10/10 | (test commit) |

Doğrulama: pager1 1372/1372, pager*, pragma*, attach*, vacuum*, savepoint*, wal*, journal*, trans*, backup*, malloc* geçiyor; memdb1-830 d31'de de düşüyordu; capi3/capi3c d31 ile aynı; corrupt*, btree*, ioerr* d31'le aynı. `cargo test -p sqliters-btree -p sqliters-pager`, `--test trunk_denetim` geçti.

Kalan: Y-67 (paylaşılan MemPage, `ParsedPage::parse`/`raw_cell_offset`/`insert.rs` eski yolların `bc_find_cell` maskesine geçirilmesi) bu turda yapılmadı.

## Tur 7 (R79, küçük işlevsel farklar)

Commits (branch trunk-denetim, base e8494ba1):
- a78e12c0 testfixture: x_sqlite_exec() (test1.c:910, 1290) -> capi3c/misuse
- ad696c72 testfixture: sqlite3_bind_* with NULL statement is a Tcl error (test1.c:4241) -> misuse
- 73c955de pager: journal header holds the pager's own db size (pager.c:1576, 6065) -> fallocate-1.7
- cb24e7ed wal: checkpoint at close stops on the interrupt flag (wal.c:2597, 2622, 2396) -> interrupt2-3.1.2
- 662cd966 core: abort with schema change expires statements (main.c:1548-1550) -> tkt-f777251dc7a-2.2 (full file not yet re-run)
- fca7a30f vdbe: UPDATE_MAX_BLOBSIZE + sqlite3_max_blobsize (vdbe.c:90-95, 124) -> zeroblob, types
- 7f1d7c60 recover: output handles use the input's lock-byte geometry -> recover1-12.2/14.2, recoverold-2.6
- 7adc9f68 testfixture: test3.c btree_* commands -> fordelete-3.1/3.2
- fb84ebcf stmt_status MEMUSED (vdbeapi.c:2233-2243), real structural bytes -> dbstatus 145/145, dbstatus2 ok. Bytes-dependent: candidate for a `bellek-bayt` note.
- f2d67516 pragma vtab: open TEMP for nested PRAGMA integrity_check (OP_IntegrityCk vdbe.c:7626) -> avfs 18/18

Uncommitted (harness.rs): `db function` result typed by the Tcl object's rep (tclsqlite.c:1108-1127), for e_expr-22.1.1. Waiting on the funcs batch (128 files) before committing; if any file regresses against koord-k2, narrow to Rep::Int only.

Not closed:
- capi3-10-1..6: memdebug_fail allocation-point count (bellek-sayi / coverage).
- enc-11.2: Y-65.
- pcache2-1.4: PAGECACHE_USED 12 vs 13 (one slot fewer in use; page accounting).
- pendingrace-1.3: integrity_check after a hot journal with a failed PENDING upgrade should give "database is locked", Rust gives "malformed" (pager hot-journal path with tvfs2 ioerr).
- memdb1-830: C opens a WAL on a deserialized memdb in exclusive locking mode (page1[19]==2, btree.c:3374, pager.c:7753) and wal_checkpoint then reports malformed; Rust never opens the WAL (journal_mode memory; pager lib.rs ~4190 and wal_supported() reject memdb). Needs WAL over memdb VFS with heap shm.
- tkt-fc62af4523: 6/6 in three solo runs (flaky under load only).

## Tur 8 (R80, pager/btree kalan farklar, Y-67 ikinci deneme)

Commits (dal trunk-denetim, taban 875f2505):
- cca92e75 pager: WAL over a deserialized memdb in exclusive mode (btree.c:3374, pager.c:7659/7691, memdb.c:176/331) -> memdb1 56/56
- 4953fa29 vfs: unixLock takes PENDING only for a SHARED request or RESERVED->EXCLUSIVE (os_unix.c:1972-1991); SHARED->EXCLUSIVE with nShared>1 leaves the level unchanged -> pendingrace 5/5
- a8bda383 (REVERTED by e143f55c on coordinator order): pcache2-1.4 is a permanent bellek-bayt deviation; the charged buffer was bal_tmp (defragment scratch), a phantom byte
- f021f4ed vtab: constructor NOMEM ends in "out of memory" (vtab.c:620) -> fuzzerfault 79/79 (C iterates far more alloc points: bellek-sayi)
- 0b5ffa43 stmt_status MEMUSED counts capacity() of the real containers (Vdbe::memory_used); dbstatus 145/145, dbstatus2 32/32; byte value differs from C: `bellek-bayt` candidate
- (btree) removal of 62 dead public fns + cascade (Y-67 old eager paths)

fts3fault 1199 -> 1192 (R79): bisected (base e8494ba1 1199, 662cd966 1199, 7adc9f68 1199, fb84ebcf 1199) to f2d67516 (nested PRAGMA opens TEMP earlier; allocation points shift). bellek-sayi, all pass.

Y-67 remaining (not closed, second attempt): the production write path is BtCursor (btcursor.rs, bc_*), but BtShared still carries a parallel old implementation used only by tests/ and unit tests: insert_table/delete_table/insert_index(_c)/delete_index(_raw/_impl), scan_table (ParsedPage), `vc_*` VCursor layer (pins.rs), insert.rs BalCursor-based index insert, ParsedPage::parse (ptrmap::relocate, lib.rs read_parsed_page). core still calls scan_index/create_index/create_table. Next step: re-express those test wrappers as thin wrappers over bc_cursor/bc_insert/bc_delete/bc_index_moveto (needs an IdxKeyCompare impl in btree), then run the dead-code loop (tools in R80 scratch: rmfn.py/deadloop.py idea: cargo warnings "never used" -> delete). The shared per-page MemPage (intKey/leaf/nCell in the pcache extra area) and the raw_cell_offset mask change were not started: raw_cell_offset's readers slice raw[off..usable], so the C mask needs an off<usable guard.

## Tur 9 (R82, Y-68 kaydı olmayan pass/pass toplam farkları; önce G/Ç sayısı)

Tooling: `SQLITERS_TEST_NAMES=1` (tclsuite ortam değişkeni) her geçen alt testi tester.tcl gibi `ad... Ok` olarak basar; varsayılan çıktı ve report.py ayrıştırması değişmedi. `run-one.sh` için `RS_ENV="SQLITERS_TEST_NAMES=1"`. Karşılaştırma: C ham çıktısı `target/c-ref-runs/taban-c/<dosya>.txt` ile satır satır `ad` farkı (scratchpad'deki cmp.sh/cmpall.py mantığı: `grep '\.\.\. Ok$'`).
İz yöntemi (G/Ç sayısı farkı): (1) `sqlite_io_error_pending` 100000 ile her deyimin G/Ç sayısı = 100000-kalan (C ve Rust aynı betik); (2) `strace -f -e trace=pread64,pwrite64,...` ile iki ikili, deyim arası işaret (`file exists /MARK/..`) ile bölümlere ayır; (3) C tarafında gdb ile `unixAccess/unixRead/...` kırılma noktaları (testfixture --debug, sqlite3.c amalgamation) ve `pager_reset`/`pager_error` çağıranları.

Commits (dal trunk-denetim):
- d4235e97 tcltest: SQLITERS_TEST_NAMES
- ddcadba3 btree: btreeDropTable, taşınan kökün eski sayfa numarasını dosyadan yeniden okur (btree.c btreeDropTable + sqlite3PagerMovepage) -> autovacuum_ioerr2 1551/1551 (C 1551)
- 8d0f686e pager: pager_open_journal başarısız writeJournalHdr'da jfd'yi kapatıp silmez (pager.c:5922-5992); canlı geri alma pager_playback gibi okur (readSuperJournal, dbSize +16, sayfa boyutu +24; pager.c:1677-1690, 2920). ROLLBACK G/Ç sayısı 8 -> 12 (C 12). Ayrıca iki enjeksiyonda pager_error (journal DELETE hatası) C gibi oluşuyor.
- a357d51b tcltest: fake_big_file (test2.c:495) -> bigfile2 3/3, walbig 4/4
- f3d13c71 tcltest: `info` alt komutları tek anlamlı önekle (`info command db`), `info nameofexecutable` -> bigfile 16/16; tester.tcl do_ioerr_test'in `[info commands db]` kullanımları

Kapanmayan G/Ç farkları (kök neden bulundu, bu turda alana girmedi):
1. ioerr-1.19..22 / ioerr-1.39..42 `.5` eksik, misc7-12 (11 vs 23 yineleme): C'de tclsqlite'ın önbellekten çıkan, şeması eskimiş deyim (`SELECT * FROM sqlite_master`, CREATE TABLE'dan sonra) iki OP_Transaction döngüsü yapar: ilk adım şema çerezi uyuşmazlığı SQLITE_SCHEMA verir, ardından reprepare (2. SharedLock: Access, Read24, Access, FileSize = 8 G/Ç). Rust eskimiş deyimi bellekte (şema üretimi) fark edip tek döngü yapar (4 G/Ç). Çekirdek (OP_Transaction + sqlite3Step reprepare; R81 alanı). Ölçüm: zz_cnt betiği, C `SELECT=8`, Rust 4. Aynı kökten: vtab echo xConnect iç deyimleri (misc7-12'de C 4 `pread 3 24`, Rust 1).
2. incrblob_err-4/7/8 (Rust 19/2055/2119 ad, C 319/59/123): Blob (crates/sqliters-core/src/blob.rs) C'nin vdbeblob.c'sini taklit etmiyor: kalıcı imleç (`pBlob->pCsr`) yerine her read/write'ta `inspect_table_row_column` + `read_table_payload_slice`/`write_table_payload_slice` (satırı baştan arar, taşma zincirini yürür). -7/-8'de C ptrmap kısayolu (getOverflowPage) ile ~12 G/Ç yapar, Rust ~410. Tek-C-yolu kuralı: blob open/read/write C'nin programı + imleciyle yeniden yazılmalı. (incrblob_err-malloc-* adları Rust'ta hiç yok: do_malloc_test kısmı ayrı sınıf.)
3. incrvacuum_ioerr-2 (Rust 1128 yineleme, C 975) ve ioerr2-4.3 / ioerr-4 sayıları: sayfa önbelleği (cache_size=10) sayfa çıkarma sırası ve getPage/sqlite3PagerWrite sırası C'den farklı (iz: C journal kaydı sonra sonraki sayfa okunur; Rust önce okur; Rust ptrmap sayfasını (1024) tekrar okur). Y-63 ailesi (pcache LRU/stress politikası, btree getPage-önce-yaz sırası). Tekrarlayıcı: tt/zz_iv2.test (scratch r82), iz karşılaştırma mantığı yukarıda.

R82 sonuç (r82b, bin7, 263 dosya; gate: C/d31/k8'e göre kötüleşen yok): autovacuum_ioerr2 1551 (C 1551), bigfile 16 (16), bigfile2 3 (3), walbig 4 (4). ioerr 10898 (C 10884, k8 10878): .5 adları kısmen düzeldi, kalan fark 1. maddedeki OP_Transaction/SQLITE_SCHEMA döngüsü + önbellek sırası. ioerr2 2568/2619, misc7 1092/1197, incrvacuum_ioerr 4893/4393, incrblob_err 5565/2699 değişmedi (nedenleri yukarıda 1-3). savepoint6 806/8006: harness `G(savepoint6_iterations)=100` (C 1000): döngü sayısı. ctime-2.5.6, e_uri-11.*, uri-4.2, enc3-3.*, pragma3-30*..-34*, backup5-4.*, incrblob2-5.*, pager2-3.*, vtabH: `ifcapable shared_cache` blokları (özellik yok). fts3defer/fts3snippet/fts3malloc/malloc*/pagerfault/...: yalnız enjeksiyon adları eksik (bellek-sayi adayı; fts3defer'da C-only adlar hep `.transient.100000.*`/`.persistent.100000.*`). Zaman aşımı (yük, rc=124): backup_ioerr, fts3rnd. cargo test (pager/vfs/btree/tcltest ve trunk_denetim) temiz. fts5fault6 293, fts5tokfail 1296, sysfault 1273 k8'den düşük ama ilk (yalnız adlar) ikilide de aynı: k9 tabanından, bu turdan değil.

## Tur 10 (R84, test düzeneği `sqlite_options` eşliği, shared_cache açıkları, savepoint6, Y-68 adları)

Commits (dal trunk-denetim, taban 3ef6a7f4):
- 20d702c8 tcltest: `sqlite_options` = test_config.c anahtar kümesi ve değerleri (shared_cache=1, sandbox/batchatomicwrite eklendi, Rust'a özgü 22 anahtar kaldırıldı); tanımsız `ifcapable` adı tester.tcl gibi "no such element in array" hatası verir. lookaside/load_ext/mem5 0 kalır (OZELLIKLER kararı, tabloda yorumlu), stmtvtab henüz 0 (aşağıda).
- (btree/core) paylaşımlı bellek veritabanı: `file::memory:` / `file:NAME?mode=memory` + shared cache + URI, ad anahtarıyla paylaşılır (btree.c:2640-2650); ATTACH da -> shared 210/210
- (tcltest) errorName: SQLITE_LOCKED_SHAREDCACHE/CONSTRAINT_FUNCTION/CONSTRAINT_VTAB/NOTICE_RBU (main.c sqlite3ErrName); G(savepoint6_iterations) sabitlemesi kaldırıldı
- (core/pager) OP_JournalMode: dosya adı boş veritabanında WAL isteği eski kipi korur (vdbe.c:8428-8431) -> v6b_locking_mode_prepare 25/25 (koordinatörün ek işi; k9 gerilemesi cca92e75 sonrası ATTACH '' WAL oluyordu)
- (btree) sharable tutamak: diğer deyimler okurken commit okuma işlemine düşer (btree.c:4381-4386, 523-537) -> sharedlock 12/12; e_uri/uri (sqlite3_open_v2 SHAREDCACHE/PRIVATECACHE bayrakları düzenekte atılıyordu)
- (core) sqlite3_blob_open tablo kilidi alır (OP_TableLock) -> incrblob2 81/81
- (btree) data_version: pager.raw_data_version - handle commit sayısı (btree.c:4454, 10562) -> pragma3 28/28
- (core) başarısız BEGIN IMMEDIATE/EXCLUSIVE önceki OP_Transaction'ların başlattığını geri alır (sqlite3VdbeHalt vdbeaux.c:3409-3436; lib.rs step_machine_control hata dalı + vdbe_host::rollback_failed_control) -> tkt2854 21/21
- (tcltest) echo vtab xFilter adım hatasında yalnız kod metni (vtab_shared-1.8.2), sqlite3_thread_cleanup komutu

Sonuç (r84-c, 50+1 dosya; C / d31 / k8): hiçbir dosyada başarısız alt test artmadı. Yeni koşan shared_cache dosyaları: shared 210/210, shared2-4,6,7,9,A?,B, backup5 23/23, e_uri 82/82, enc3 11/11, incrblob2 81/81, pager2 2003/2003, pragma3 28/28, savepoint6 8006/8006 (913 sn, ~15 dk; C tabanıyla aynı), sharedlock, tkt2854, vtab_shared, walshared, fts3shared 30/30, fts4merge4 17/17 (436 sn), thread004, tkt*, temptrigger.

Kapanmayan (shared_cache ile ortaya çıkan):
1. shared8 (5/10): C'de `Schema` BtShared'a ait, bağlantılar arasında paylaşılır; port'ta şema bağlantının (R77). Paylaşımlı şema gerekir: R83 alanı.
2. sharedA-2.4: `sqlthread spawn` çocuk yorumlayıcısı ana deyim tablosunu görmüyor (sqlite3_step $::STMT -> MISUSE); iş parçacığı düzeneği.
3. thread001/002/005 ve mutex1: test_mutex.c komutları (`enter_db_mutex`, `leave_db_mutex`, `clear_mutex_counters`) yok; `enter_db_mutex` bağlantı kilidini tutmak ister (std Mutex yeniden girişli değil). thread005: sqlthread içinden `sqlite3_connection_pointer` ile bağlantı paylaşımı.
4. shared_err 6509/9033: -9 (PRAGMA page_size OOM) enjeksiyonu 0 yineleme (bellek-sayi tipi); shared_ioerr-1.16/48/64.cleanup.2 `integrity_check` "disk I/O error" (G/Ç hatasından sonra paylaşımlı pager hata durumu temizlenmiyor olabilir; incelenmedi).
5. incrvacuum_ioerr script-error 4949 (k8 4893 geçiyordu): TIMEOUT/yük mü? tek başına incelenmedi.
6. stmtvtab: `sqlite_stmt` yok. Gerekçe: port'ta bağlantının açık deyim listesi (`sqlite3_next_stmt`) ve başka deyimin `stmt_status`/`busy`/`readonly` sorgusu yok (yalnız düzenekte host tablosu var). Önce bağlantı düzeyinde deyim kayıt defteri gerekir (core), sonra ext/misc/stmt.c (347 satır) küçük. Anahtar C'de 1, port'ta 0 kaldı (stmtvtab1.test atlanıyor).

Y-68 enjeksiyon sınıfı (r84-n, SQLITERS_TEST_NAMES=1, 42 dosya): enjeksiyon dışı adlar C ile birebir aynı (R-only ad yok; enjeksiyon örüntüsü dışında C-only ad yok) -> `bellek-sayi` geçici adayı: fts5fault6 fts5tokfail altermalloc attachmalloc carrayfault dbpagefault decimal e_fts3 fkey_malloc fts3cov fts3expr fts3expr3 fts3fault3 fts3malloc fts3snippet fts3tok_err fts4merge2 init malloc malloc3 mallocA-J multiplex quota returningfault swarmvtabfault walfault. Bellek dışı enjeksiyon sayısı da farklı olanlar (incelenmeli, saf bellek-sayi değil): fts3fault, fts3fault2, fuzzerfault (`-full.` disk dolması 5-20 ad), pagerfault (full 6 C-only; ioerr/shmerr 11 R-only), sortfault (full 172 C-only), sysfault (vfsfault 11 C-only), unionvtabfault (full 2, interrupt 43, cantopen 2), mallocJ (R-only 2), malloc3 (R-only 3). Ham liste: r84-n adları + `cmp.py` (scratch r84).

## Tur 11 (R86, paylaşımlı önbellek G/Ç hatası, blob G/Ç'si C yolundan, enjeksiyon sınıfları)

Commits (dal trunk-denetim, taban e5cd0bf1):
- 71e7fe26 pager/btree: (a) exclusive kipinde tutulan PAGER_READER `-wal` yoklamasını yeniden yapmaz (pager.c:5357, 5504-5508 `pagerOpenWalIfPresent` yalnız eState==OPEN bloğunda); (b) `sqlite3BtreeCommitPhaseTwo(bCleanup==0)` hata ile erken döner (btree.c:4447-4450): paylaşımlı Btree'de iş bitmiş sayılıp rollback pager'a ulaşmıyor, errCode kalıcı kalıyordu; (c) `pager_truncate` xFileSize hatasını yutmuyor (pager.c:2761-2765). incrvacuum_ioerr: vacuum başına 19 G/Ç (C ile aynı), betik hatası kapandı.
- 94f173a6 blob: `sqlite3_blob_read/write` tutamağın açık b-tree imleciyle (`Incrblob.pCsr`: BtShared imleç listesinde park edilmiş); okuma `sqlite3BtreePayloadChecked` (accessPayload + aOverflow önbelleği + ptrmap kısayolu), yazma yeni `bc_put_data` (sqlite3BtreePutData, accessPayload eOp==1), SQLITE_MOVED'da `blobSeekToRow` ile yeniden arama. Modül blob'ları (fts5, rtree) duraklamış programın imlecini/`aOffset`'ini kullanır (`Vdbe::blob_cursor`, `blob_column`). Silinen eski yol: `read_table_payload_slice`, `write_table_payload_slice`, `inspect_table_row_column`, `locate_table_leaf_cell_*`, `record_column_span`, "live_len != byte_len" yeniden denetimi. incrblob_err ioerr adları C ile aynı (yalnız malloc adları farklı: bellek-sayi).
- 15f59883 tcltest: `source tester.tcl` artık `malloc_common.tcl`'yi de yükler (tester.tcl:2624). Düzenek tester.tcl'yi boş geçip kendi önsözünü kullanıyordu; yalnız tester.tcl'yi kaynak alan dosyalar (sortfault, fts3fault*, fuzzerfault, unionvtabfault, ioerr*, autovacuum_ioerr2, ...) yalnız oom enjeksiyonu koşuyordu. Y-63'ün ana nedeni bu.

Sonuçlar (frozen: target/c-ref-runs/bin/r86-a,b,c; koşular r86-a/b/c): bkz. rapor. Kapanmayan / yeni görünen:
1. fuzzerfault (C 2387, şimdi 224/238 fail) ve unionvtabfault (590/606): ioerr enjeksiyonunda hata metni vtab modülünce önekleniyor ("fuzzer: disk I/O error", "sql error: disk I/O error"); C yalnız "disk I/O error" (xConnect hata metni/modül sarmalama). Düzenek değişikliğiyle ortaya çıktı, gerçek eşlik açığı.
2. sysfault vfsfault: fstat/open sayıları C'den az (C 1.2.1'de ~4 yineleme fazla); C'nin her osFstat noktası ile `sys/unix.rs fstat` çağrıları karşılaştırılmadı.
3. pagerfault full/ioerr/shmerr ad farkları, dbpagefault/walfault ioerr yineleme sayıları: incelenmedi.
4. shared8 (şema BtShared'da, R83/R85), sharedA-2.4 (sqlthread çocuk yorumlayıcı), shared_err-9 (bellek-sayi, 0 yineleme).

## Tur 12 (R88, enjeksiyon açıkları, manifest testleri, sysfault)

Commits (dal trunk-denetim, taban 0c896954):
- c0098e39 vtab modülleri: adım (step) hatası modülün hazırlık (prepare) önekini almaz. fuzzer.c:381-383 yalnız `sqlite3_prepare_v2` hatasını "%s: %s" ile önekler; `sqlite3_step` hatası `sqlite3_finalize` ile rc'ye gelir, `pzErr` boş kalır, `vtabCallConstructor` "vtable constructor failed: %s" üretir. unionvtab.c:565-583: `unionSourceToStr` adım hatası `unionFinalize` (:414-422) ile düz `sqlite3_errmsg`, yalnız `unionPrepare` "sql error: " ekler. Yeni `VTabHostContext::query_sql_staged` (dış Err = prepare, iç Err = step). fuzzerfault 246/246, fuzzer1/unionvtab geçiyor.
- 218b8349 core: bir prepare'ın içinde başlayan iç prepare şema tablosunu yeniden okumaz. `DbSet::c_rows_wanted` yalnız `c_schema_cache`a bakıyordu; iç prepare onu `take` ettiği için lent edilmiş önbelleği (`c_schema_lent`) de görmeli (prepare.c:392 yalnız yüklü olmayan şema için okur). unionvtabfault ioerr 1.1.1-8 koşuları "sql error: disk I/O error" veriyordu; 617/617. Not: R89 alanına (db_set.rs) dar dokunuş, tek fonksiyon.
- d4bab3e7 testler: 4 manifest kapısı C testfixture'ın `sqlite_options`ına uyar (shared_cache=1, `incr_vacuum` anahtarı yok). C gösterimi: koordinatör dökümü c-opts.txt. Başka C dışı varsayım: `load_ext` C'de 1, tablo ve kapılarda false (belgelenmiş karar, dokunulmadı); lookaside/mem5/stmtvtab de tabloda false, C'de 1.
- 41e6b68c dbstatus: `CACHE_USED_SHARED` her pager'ı `sqlite3BtreeConnectionCount`a böler (status.c:264-282); test komutu `CACHE_USED_SHARED` için "0 cur hi" döner. dbstatus 147/153 -> 147+? bkz. rapor: kalan 6 alt test (4.0.1 ... 4.2.4) `sqlite3PagerMemUsed`in `MallocSize(pPager)` terimi: Rust `size_of::<Pager>()` 2064, C ~1224/1088; sayfa başı terim ve paylaşım bölmesi C ile aynı. `bellek-bayt` adayı.
- a0f8998d vfs: `os_unix.c` ile aynı osFstat/osOpen noktaları + SQLITE_NO_SYNC. Referans testfixture `-DSQLITE_NO_SYNC=1` ile derlenir (main.mk:1865): `full_fsync` fsync yapmaz, yalnız `osFstat` (os_unix.c:3826-3832), dizin için de (unixSync :3961-3969). `sqliters_vfs::set_no_sync` süreç başına; tcltest açar (aa059e4d). Eklenen sayımlar: verifyDbFile (open :6282, close :2349), unixOpenSharedMemory db fstat (:5003), unixShmMap -shm fstat (:5174), openDirectory->osOpen, `robust_open` yalnız `m!=0` iken fstat (:861; düz ana veritabanı ve dizin m==0), -shm `robust_open`.
- aa059e4d tcltest: testfixture NO_SYNC; göreli ad `osGetcwd` sorar (`sqliters_vfs::getcwd_fails`, os_unix.c:7060).
- 5d3587ac vfs: fcntlSizeHint (:4074) ve unixMapfile (:5700) fstat sayılır; unixWrite'ın SQLITE_DEBUG değişim-sayacı okuması (:3690-3699) test_syscall pread64'e de gider.

Sonuç: sysfault vfsfault yinelemeleri test 1, 1.2.*, 2.1, 2.2, 3'te C ile aynı; kalan: `1.3.unix-excl.*-persistent` Rust 26, C 25 (kalıcı fcntl hatasından sonraki fcntl sayısı: C'de ilk hatadan sonra bir fcntl daha var, ör. n=1: C 2 hata, Rust 1; kilit yolu farkı, nl.sh günlükleriyle bakılmalı).

Açık, kök bulundu, düzeltilmedi (walfault/pagerfault ioerr/shmerr yineleme farkları): `PRAGMA journal_mode=delete` (ve locking_mode=exclusive) yolunda C `walLockExclusive`/`walUnlockShared` WAL_EXCLUSIVE_MODE'da xShmLock çağırmaz (wal.c); Rust `WalShm::acquire_checkpoint_with_busy` ve checkpoint'in okuma işareti kilitleri exclusive modda da backend `lock_slot` çağırır: testvfs günlüğünde C'de olmayan "1 excl, 3 excl/unlock, 1 unlock" satırları (tools: zz testvfs script günlüğü). Ayrıca testvfs xShmMap'in 3. argümanı (isWrite) C'de ikinci çağrıda 2 (`pWal->writeLock` değeri), Rust 1. Düzeltme için `WalShm`e exclusive-mod bayrağı (backend kilit/kilit açma çağrılarını atlayan, state kaydını koruyan) gerekir; bellek-sayı dışı pagerfault 10a/b, 11, 12a, 16, 17a-e ve walfault 9, 10, 13.2/3, 14, 15 yineleme farklarının büyük kısmı buna bağlı olabilir (doğrulanmadı).

R88 sonu (koşular r88-a: 162 dosya eski ikili, r88-b: 184 dosya son ikili; frozen target/c-ref-runs/bin/r88-a,b): C'ye/d31/k9'a göre başarısız alt testi artan dosya yok. Kalan başarısızlar: dbstatus 147/153 (bellek-bayt adayı), shared8 5/10, shared_err 6514/6518 (bunlar k9'da boştu). Y-68 yeniden denetim: 28 dosyadan yalnız multiplex ve quota bellek dışı enjeksiyon (ioerr/full/cantopen) koşuyor; ad kümeleri C ile aynı. Kalan ad farkları: pagerfault 38, walfault 12, ioerr 30 ve ioerr2 51 bellek dışı grup; sysfault yalnız 1.3.unix-excl persistent. Kök: yukarıdaki WAL exclusive-mod xShmLock notu.

## Tur 13 (R91, WAL exclusive kilitleri, xShmMap argümanı, sysfault, dbstatus)

Commits (dal trunk-denetim, taban d22edc6f):
- 05bc684f pager: `sqlite3PagerMemUsed` (pager.c:6945, MallocSize pager.c:4953-4966) Pager değeri + sahip olunan dosya nesneleri + yol adı kapasiteleri. dbstatus 4.* hâlâ 6 düşüyor (bellek-bayt): main pager Rust 6440 (Pager 1824, dosya nesnesi 104, adlar 928, sayfa 1024, önbellek 2*1280), C 4568; fark yapı boyutları ve ad kapasiteleri (PathBuf kapasitesi yol uzunluğundan büyük).
- a307d6dd wal: `ExclusiveGate` (vfs shm/mod.rs): `Wal::set_exclusive_mode` exclusiveMode atanan yerlerde (wal.c:4608-4625, 2619) backend `lock_slot/unlock_slot/update_exclusive_range` çağrılarını düşürür (wal.c:1119-1155); durum makinesi kaydı sürer. `WalShmEvent::Map` artık C'nin `pWal->writeLock` değerini (0/1, walIndexReadHdr içinde 2: wal.c:2813) taşır. testvfs günlüğü (wal1 senaryosu, locking_mode exclusive/normal) C ile aynı.
- 66e805c3 vfs: başarısız F_UNLCK ve downgrade F_RDLCK sabit IOERR_UNLOCK / IOERR_RDLOCK (haritalama yok).
- b1cf3b57 pager/btree: başarısız downgrade sonrası durum Read, `pager_unlock` sonucu yok sayılır, btree rollback hata sonrası da `end_read_if_unused` çağırır (btreeEndTransaction).
- 013ca47b core: CREATE TABLE/VIEW/vtab şema okuma hatasında `schemaIsValid` yoklaması (ek read-txn denemesi); sqlite3RollbackAll hataları ifade hatasını ezmez. (R90 alanına dar dokunuş: lib.rs `c_schema_is_valid_probe` + 2 küçük hunk.)

Sonuç: sysfault 1380/1380, tüm adlar C ile aynı (1.3.unix-excl persistent 25=25). Kalan fark: sys4 betiğinde (target/koord/r91/sys4.test) n=9,10,18,19 hata metni C "database is locked", Rust "disk I/O error" (pending-kilit hatasından sonra rollback'in IOERR_RDLOCK'ı ifade hatasına karışıyor; yol core abort/pager rollback, bulunamadı).
Ad grubu sayıları (walfault 432, pagerfault 2015, ioerr 24, ioerr2 51, dbpagefault 74 toplam fark adı, bellek grupları dahil) r88'e göre değişmedi: exclusive-mod kilit farkı bu gruplardaki büyük kümelerin kökü DEĞİL (yalnız testvfs günlüğü eşitlendi). pagerfault 10473 -> 10431 Ok. Kalan kümelerin kökü araştırılmadı.
Doğrulama: r91-b 133 dosya; r88-b'ye göre kötüleşen yok (walcrash2/3, savepoint6 koşuda disk dolu (%97) yüzünden düştü, tek başına geçti). cargo test (pager/btree/vfs/tcltest + trunk_denetim) hepsi geçti. nl3/nl5 farksız, nl7 14 satır.
Kalan: (5) sharedA-2.4 yapılmadı; pagerfault/walfault ad kümelerinin kökü; dbstatus bellek-bayt kaydı.

## Tur 14 (R92, G/Ç enjeksiyonu ad farklarının kökleri, sys4)

Commits (dal trunk-denetim, taban aabd8062):
- 8cc1618d core: başarısız otomatik commit, `sqlite3RollbackAll()` ne dönerse dönsün commit hatasını bildirir (vdbeaux.c:3508-3513). `finish_activity` BUSY commit hatasını rollback'in IOERR_RDLOCK/IOERR_UNLOCK'ı ile değiştiriyordu (R91'in aynı düzeltmesi öbür çağrı yerinde kalmıştı). sys4 n=1..28 C ile aynı.
- c2f5028c pager: savepoint geri alma ana günlük kaydının sağlama toplamını okur, alt günlük sayfasını `pgno` testinden önce okur (pager.c:2380-2413). `pgno>dbSize` ya da `pDone` kaydı sağlama toplamı okumadan atlanır. ioerr-10 gövdesi 36 -> 41 G/Ç (C 41).
- 5d7cad99 pager: işlem savepoint'i (C'de `pSavepoint==NULL`) geri alınırken `journalOff=0`: ilk günlük başlığı okunur (magic, nRec, cksumInit, dbSize, sektör, sayfa boyutu: pager.c:3526-3535, 3290-3307), `pDone` yok. pagerfault-11 gövdesi 391 -> 405 G/Ç (C 405); pagerfault-11 ad grupları kapandı.

Ölçüm düzeneği (scratch target/koord/r92/): cnt*.test dosyaları (`cntrun.sh c|rs ../cntN.test`), C ve Rust'ta gövdenin sayılı G/Ç işlem sayısını verir (`sqlite_io_error_pending=1000000`, persist 0; sayılan ops = 1000000-kalan). strace ile süzülmüş (pread/pwrite/fsync/ftruncate/fcntl) iki iz yan yana (paste) karşılaştırılır. `runr.sh <etiket> dosya...` + `dn.sh`/`grp.py` ad grubu farkı.

Bulgular, düzeltilmedi (kök biliniyor):
1. **ioerr-5 (ATTACH + BEGIN; CREATE TABLE ...)**: C n=1..4'te `db eval` hata sonrası `sqlite3_get_autocommit`=1, hit n; Rust autocommit=0, hit 2n. Kök (ZZ_BT geri izi, scratch io5c.test): Rust'ta `CREATE TABLE` hazırlığında `sqlite3StartTable -> sqlite3ReadSchema -> sqlite3Init -> init_one(main)` çalışıyor (xAccess hot-journal denetimi IOERR veriyor, hazırlık hatası, Halt yok, işlem açık kalıyor). C'de ATTACH deyiminin hazırlığı `sqlite3ReadSchema` (attach.c:382) ve `attachFunc` `sqlite3Init(db)` (attach.c:271) ile TÜM şemaları (main dahil) yükler; `CREATE TABLE`ın hazırlığı G/Ç yapmaz, ilk G/Ç `OP_Transaction`da olur ve `sqlite3VdbeHalt` special-error kolu (vdbeaux.c:3434-3470) işlemi geri alıp `autoCommit=1` yapar. Port'ta ATTACH sonrası main şeması yüklü değil. Düzeltme core alanında (R90, şema/ATTACH).
2. **pagerfault-17a/b/c/e (ioerr, Rust bir G/Ç fazla; 17a gövdesi C 37, Rust 38)**: `PRAGMA journal_mode=wal; journal_mode=delete`. WAL nesnesi yokken WAL->delete geçişi (`close_wal_for_mode_switch` else kolu, lib.rs ~2995 ve `change_journal_mode` Transition 2, ~3290) C'deki gibi değil: C `sqlite3PagerCloseWal` pWal yokken kilit almaz (pager.c:7746-7782), yalnız `pagerLockDb(SHARED)` + xAccess; sayfa 1 önbellekte kalır, `sqlite3BtreeSetVersion` normal yazma işlemi açar. Rust EXCLUSIVE alıp SHARED'a düşürüyor, `pcache_reset()` ile sayfa 1'i atıp `pread 1024@0` ile yeniden okuyor (+1 sayılan G/Ç, +3 fcntl). Düzeltme: bu geçişin C akışına (BtreeSetVersion yolu) yeniden yazılması.
3. **ioerr-16, ioerr2-4.3, pagerfault-10a/b, 12a (sayfa önbelleği sırası, Y-63)**: ioerr-16 gövdesi (incremental_vacuum, `cache_size=10`) C 39, Rust 49 G/Ç. İlk ayrım: C ilk günlük eşitlemesinden (syncJournal) önce 8 kayıt yazıyor, Rust 9; `incrVacuumStep`/ptrmap okumalarının günlük yazmalarına göre sırası farklı (C: R 13312,R 11264, W kayıt2 ... ; Rust'ta sayfa okumaları ile `sqlite3PagerWrite` çağrıları farklı sırada). Kök btree `incrVacuumStep`/`relocatePage` ile pager `pager_write` sırası; ayrıntı için cnt16.test ve c16.b/r16.b izleri.
4. **ioerr-2 (VACUUM)**: gövde C 178, Rust 180 sayılan G/Ç. İz karşılaştırması `statx(AT_EMPTY_PATH)` ~ `fstat` eşlemesi gerektirir (norm betiğine eklenmedi); yazma/okuma izi gövdede aynı görünüyor, fark fstat/ftruncate sayısında olabilir.
5. **walfault-15 (ioerr-persistent C 16, Rust 14 yineleme)**: tek başına C ve Rust 14; walfault-13 testlerinden sonra C 16 (wf15_457.test). C'de 13.x sonrası kalan `test.db-shm`/`sv_test.db-shm` kopyası yeniden açılışı etkiliyor gibi; kök bulunmadı.

Doğrulama: bkz. aşağıdaki "R92 sonu".

R92 sonu: koşu r92-c (168 dosya: R91 listesi + malloc*/crash*/journal*/*ioerr*, ikili target/koord/r92/bin/c). C'ye, d31'e, k9'a ve r91-b'ye göre başarısız alt testi artan dosya yok (kalanlar önceden bilinen: dbstatus 6, shared8 5, sharedA 1, shared_err 4; r91-b ile aynı). Bellek dışı ad farkları r91-b -> r92-c: ioerr 33 -> 27, pagerfault 64 -> 55 (pagerfault-11 kapandı), ioerr2 51, walfault 13, dbpagefault/sysfault/ioerr3-6 0. nl3 0, nl5 0, nl7 14 satır. cargo test (pager/btree/vfs/tcltest ve trunk_denetim) geçti. Kalan işler: yukarıdaki 1-5 bulgular; sharedA-2.4 yapılmadı.

## Tur 15 (R94, WAL -> delete geçişi, Y-63 sayfa önbelleği sırası, VACUUM G/Ç)

Commits (dal trunk-denetim):
- f3df2f3b pager: Wal nesnesi yokken WAL -> rollback geçişi `sqlite3PagerCloseWal` gibi (pager.c:7780-7810): yalnız SHARED + xAccess(-wal); EXCLUSIVE yok, sayfa 1 önbellekte kalır, `sqlite3BtreeSetVersion` normal yazma işlemi açar. pagerfault-17a gövdesi C 37 / Rust 38 -> 37.
- 0e21b3ef btree/pager (Y-63): `incrVacuumStep` pLastPg'yi allocate'ten önce alır ve tutar (btree.c:4113-4147); `relocatePage`'in `sqlite3PagerMovepage` kısmı temiz sayfayı günlüğe yazmaz (pager.c:7283-7313, `Pager::movepage_prepare`); `ptrmapPut` PagerGet/Unref yapar (btree.c:1106,1136; Unref kirli sayfayı kirli listenin başına taşır, cache_size=10'da taşan sayfayı belirler). ioerr-16 gövdesi C 39 / Rust 49 -> 39.
- e64475d9 `OP_RowCell` kaynak taşma sayfalarını önbellekten okur (btree.c:9893; `bc_transfer_payload`), doğrudan okuma yok. ioerr-2 (VACUUM) gövdesi C 178 / Rust 180 -> 178.
- e00d1f3f pager: `sqlite3BtreeSetVersion` başarısız olursa eski günlük kipi geri konur (vdbe.c:8466-8476). Wal nesnesi yokken BUSY artık page-one yazımından geliyor; walmode-4.10/4.17/4.18 bunsuz düşüyordu.
- (son) btree: pLastPg'yi erken tutma yalnız `PRAGMA incremental_vacuum` adımında; `autoVacuumCommit`'te (bCommit) ioerr2-7 gövdesi C 405 / Rust 407 oluyordu.

Ölçüm düzeneği: scratch target/koord/r94/ (cnt*.test, tr.sh + ev2.py: strace'ten sayfa düzeyinde olay listesi; ZZMARK ile gövde ayrımı; cmp.py ad karşılaştırması; nl/ ve bin/{a..e}).

Bulgular:
- walfault-15 (C 16, Rust 14): bağlam etkisi bellek sınıfından. Aynı dosya yalnız `-faults {ioerr-persistent}` ile (tüm bloklar) C = Rust = 14; C'de önceki herhangi bir bloğu çıkarmak 16 -> 14 yapıyor. Neden: testfixture'da sqlite3_randomness sıfırdan tohumlu, oom sınıfı yinelemeleri (C 64, Rust 7: bellek-sayi) PRNG'yi farklı ilerletiyor; `randomblob(1500)` indeks anahtarı sırası ve G/Ç sayısı değişiyor. G/Ç kararı farkı değil.
- ioerr-2: kök OP_RowCell'in doğrudan taşma okuması idi (C'nin TransferRow'u PagerGet kullanır). Kalan: hedef taşma sayfası tahsisi kaynak okumalarıyla iç içe değil (fillInCell sırası), `sqlite3BtreeTransferRow` birebir değil.
- bCommit'te sqlite3PagerMovepage önbellek girdisini yeniden numaralandırır, port bayt kopyalar; autoVacuumCommit için pLastPg erken tutma bu yüzden kapalı. Kalıcı çözüm: Movepage'i pager'da gerçekten yazmak.

Doğrulama (181 dosya hedefli liste, bin d; autovacuum alt kümesi bin e): C'ye, r92-c'ye göre başarısız alt testi artan dosya yok (kalanlar önceden bilinen: dbstatus 6, shared8 5, sharedA 1, shared_err 4). Bellek dışı ad farkı r92-c -> yeni: ioerr 101 -> 24, incrvacuum_ioerr 596 -> 168, btreefault 32 -> 4, pagerfault 234 -> 230, ioerr2 51 = 51, walfault 25 = 25. nl3 0, nl5 0, nl7 14. cargo test (pager/btree/vfs/tcltest + trunk_denetim) hepsi geçti.

Kalan: sharedA-2.4 yapılmadı; ioerr2-4.3 (211-214 iterasyonları C'de var) kapanmadı; vacuum3-ioerr-1.221 bir ad farkı; pagerfault-10a/b, 12a, incrvacuum_ioerr 168 farkı incelenmedi; Movepage portu.

## Tur 16 (R95, gerçek sqlite3PagerMovepage, TransferRow, integrity pin)

Commits: fa8a601f (Movepage + hold_last ayrımı kaldırıldı), cd627ed9 (checkTreePage sayfayı end_of_check'e kadar tutar), 7196fcb8 (TransferRow, delete'te PagerWrite -> clearCell sırası).
- Movepage: `PageCache::move_page` (sqlite3PcacheMove), `Pager::movepage`; `relocate_page(&mut held, ..)` tutulan başvuruyu yeni numaraya taşır; `restore_stored_image` silindi (sayfa gerçekten yeniden okunur). Hata yolunda başvuru yeni numarada kalır (btreefault-1 ioerr-persistent.35/.57 bunsuz düşüyordu).
- Ölçüm (scratch target/koord/r95): ioerr2-7 405=C, ioerr-16 39=C, ioerr-2 178=C, cnt10a/11/12/15/17a = C. cargo test (pager/btree/vfs/tcltest) temiz. 181 dosyalık liste: başarısız alt test artışı yok (dbstatus 6, shared8 5, sharedA 1, shared_err 4 önceden var). Bellek dışı ad farkı: toplam r94 5615 -> 4959; ioerr2 51 -> 0, savepoint4 502 -> 0, btreefault 4 -> 0, incrvacuum_ioerr 168 -> 148, tempfault 254 -> 172, pagerfault 230 -> 233. nl3/nl5/nl7 farkı 0.
Kalan:
- ioerr2-4.3: integrity_check pin düzeltmesiyle ilk ayrılma kalktı; sonraki fark ioerr2-3 5.4. yinelemesi (C ilk işlemde sayfa 1'i okuyup sonra 16@24; Rust tersi). zzio3.test + seg2.py ile bakılır.
- pagerfault-10a/b: tek başına koşunca bütün G/Ç sınıfları C ile aynı (78/314/314); fark pagerfault.test'in önceki bağlamından geliyor, kök bulunmadı.
- incrvacuum-ioerr-2 gövdesi C 973 / Rust 1008 (cnt18.test): ilk fark artık ilk sayfa taşması (spill) sırası: C 10. sayfayı, Rust 48'i yazıyor; ayrıca Rust journal açılışında fazladan fstat.
- vacuum3-ioerr-1.221 bakılmadı. TransferRow'un sapma sayımı ayrıca ölçülmedi (vacuum/ioerr-2 = C).

## Tur 17 (R97, önbellek taşması sırası, ioerr2-3, incrvacuum_ioerr)

Commits (dal trunk-denetim, taban 285de3ba):
- a3d73ed8 btree: `relocatePage` iPtrPage'i önce alır, `modifyPagePointer` sonrası bırakır (btree.c:4040-4054); bırakma kirli sayfayı kirli listenin başına taşır, küçük önbellekte taşan sayfayı belirler.
- 77d5e00d vdbe: anahtarsız `OP_OpenEphemeral` kök sayfa 1'i kullanır (vdbe.c, `pgnoRoot = SCHEMA_ROOT`); Rust `create_table()` ile kök 2 yaratıyordu.
- 6d7a2358 core: geçici (ephemeral) veritabanı bağlantının varsayılan sayfa boyutunu alır (Rust 4096 alıyordu, C testfixture 1024); bu yüzden Rust'ta taşma sayfası ayrılmıyordu.
- 74b82c9a pager: `allocate_raw_page` yeni sayfayı `dbSize<pgno` koluyla (sıfırla-doldur, okuma yok) alır (pager.c getPageNormal); `bDoTruncate` sonrası fazladan dosya okuması kalktı.
- a393d2f2 tcltest: simüle okuma hatası gerçek `pread`'den sonra uygulanır (os_unix.c seekAndRead).
- 6f23ae5b pager: WRITER_LOCKED (başarısız `writeJournalHdr`) geri alma yalnız `pager_end_transaction`, günlük okunmaz (pager.c:2519-2543).
- 436600d8 vfs/tcltest: `unixSync` önce fsync sonucunu (ve simüle hatayı) denetler, dizini sonra açar (`sync_file_only` / `sync_dir_if_pending`); unixWrite'ın SQLITE_DEBUG değişim sayacı okuması gerçek pread.

Sonuçlar: incrvacuum-ioerr-2 gövdesi C 973 / önce 1008 / sonra 973 (cnt18). incrvacuum_ioerr ad farkı 148 -> 0, windowfault 24 -> 0. ioerr2-3: bPersist=0 döngüsünün tamamı (5.x) C ile aynı G/Ç sırası (zzio3.test + seg2.py). Hedefli liste (181 dosya, bin/d): toplam bellek dışı ad farkı 4959 -> 4787; başarısız alt test artışı yok (önceden bilinen: dbstatus 6, shared8 5, sharedA 1, shared_err 4, mallocAll rc=1). cargo test (pager/btree/vfs/tcltest ve trunk_denetim) geçti. nl3 18/18 satır fark 0, nl5 36/36 fark 0, nl7 59/59 fark 14.

Bulgular, düzeltilmedi:
- tempfault (172) ve büyük olasılıkla pagerfault-10a/b bağlam etkisi: aynı C testfixture'ı, yalnız `randomblob` ile PRNG durumunu değiştirince tempfault 2.1 gövdesinin sayılan G/Ç sayısı 507 ile 546 arasında değişiyor (tf22/tf23.test). Veri bağımlı (indeks bölünmeleri); Rust ile C'nin PRNG tüketimi (geçici dosya adı, oom yinelemeleri) farklı olduğu sürece ad sayıları farklı kalır. G/Ç kararı farkı değil; sapma sınıfı kararı kullanıcıya ait.
- ioerr2-3 6.208 (bPersist=1): strace sırası ayrılıyor (C `R journal 4@8` okuyor, Rust yok); aynı gövdenin z5.test yeniden üretiminde sayılan işlem türü dizisi C ile aynı (208/208), yani durum bağımlı; bulunamadı.
- Gerçek ama sayılmayan sistem çağrıları: Rust journal açılışında 2. fstat (OsVfs::open `file.metadata()` ve bir tane daha) ve açılıştan önce 2 `stat(journal)`, `stat(/tmp)` ve `stat(dizin)` (database_is_unmoved yolu); C'de yok. Hata enjeksiyonu sayılarını etkilemiyor.
- pagerfault 233, vacuum3-ioerr-1.221 bakılmadı.

Ölçüm düzeneği: scratch target/koord/r97/ (cnt18.test, z18.test + cmpev2.py + g*.cmd: gdb ile C pcache olay izi; gate97.py; cmpg.py: fcntl/stat dahil strace karşılaştırması; trs.sh/trg.sh/seg2.py; z4/z5.test: sayılan işlem dökümü).

## Tur 18 (R99, F2.18 trunk 01d2ef3c -> 28836e0, PRNG)

### F2.18: trunk `01d2ef3c` -> `28836e0` (6 commit, 2026-12-10)

Kaynak kimliği `2026-12-10 18:16:21 71c644e4...` (`sqlite_source_id`, `fts5_source_id`; manifest 341 giriş senkron). `compile_options`: SAME.

| C commit | Konu | C dosyası:satır | Sınıf | Kanıt | Port commit'i |
|---|---|---|---|---|---|
| 13c5b82 | sum(): tamsayı ara toplamı işaretli 128 bit | func.c:1944-2175 (SumCtx iLo/iHi/nAll/nNonInt, sumAddInt128, sumSubInt128, sumInt128ToDouble, sumInitApprox, sumAsDouble, sumStep/Inverse/Finalize, avg/total) | port edildi | C CLI ile Rust CLI: taşan sum, total/avg, pencere çerçevesi aynı; func.test C 15040 (Rust 15039/15039), windowE 29/29. `AggCtx` bayt boyutu 40 -> 48 (sizeof SumCtx). `tests/trunk_denetim.rs::sum_keeps_a_128_bit_integer_total` | c943fe5c (test: trunk_denetim.rs, c_align_m1_tests.rs güncellemesi ayrı commit) |
| bb8de29 | reverse_unordered_selects: SF_OrderByReqd alt sorguları ve MATERIALIZED CTE ters çevrilmez | where.c:6942-6962 whereReverseScanOrder | port edildi | C ve Rust aynı çıktı (pencere, MATERIALIZED CTE, ORDER BY..LIMIT alt sorgusu). `reverse_unordered_selects_spares_order_by_required_subqueries` | 75254da6 |
| dba2ea5 | CLI: başarılı `.parameter` hata bildirmez (d2ad6f7b68 gerilemesi) | shell.c.in:12219 | port'ta var (gerileten commit port'a girmemiş) | Port `.parameter` rc=1'i yalnız sözdizimi hatasında verir (dotcmd.rs). shell1.test C 203 / Rust 202/202 (14.1, 14.2 dahil) | - |
| 51bbafa | CLI `.help`: `.if/.else/.elseif/.endif`, iki geçişli önek araması, `.help *` | shell.c.in:4744-4776, 4995-5060, 10470-10530 | port edildi | azHelp'e 4 satır, `aUsage` bütünüyle yeni `shell.c`'den yeniden üretildi (C sırası), `show_help` k=0/k=1 döngüsü. if.sql C 85/85, Rust 85/85 (900-932 dahil) | 450ed94f |
| 28836e0 | vec1 assert | ext/vec1/vec1.c:11567 | özellik gelince | `grep -ri vec1 crates` boş | - |
| a736bec | MSVC uyarıları | src/msvc.h | geçerli değil (platform) | yalnız `#pragma warning` | - |

Sayım: port edildi 3, port'ta var 1, özellik gelince 1, geçerli değil 1, kaldı 0.

Diğer: `explain_cases.txt` yeni C amalgamasıyla (`-DSQLITE_ENABLE_FTS5/RTREE/DBSTAT/MATH/DBPAGE`, scratch `target/koord/r99/ex/cex.c`) yeniden üretildi: eski dosyayla bayt bayt aynı (6 commit EXPLAIN'i değiştirmiyor). CLI .sql betiklerinde misc002/misc004 yeni test metni `percentile()` kullanıyor; Rust CLI percentile'sız derleniyor (bilinen derleme seçeneği farkı, ACIK_MADDELER CLI `.sql` bölümü): her iki dosyada Rust'ın tek hatası "no such function: percentile" (4 + 5).

### İş B: PRNG tüketim noktaları (tempfault, pagerfault)

**Sonuç: PRNG tüketim noktaları C ile aynı; tempfault farkı PRNG kaynaklı değil, OOM yineleme sayısı farkının (bellek-sayi) basamaklanmasıdır. R97'nin "PRNG gürültüsü" sapma önerisi geri alınır: gerek yok.** Tek gerçek fark bulundu ve kapandı: `unixOpen` PRNG sıfırlaması.

Kapalı envanter (`grep sqlite3_randomness|sqlite3OsRandomness|xRandomness src ext`, Windows ve JNI/wasm/derleme dışı hariç) ve port karşılığı:

| C | bayt / koşul | Port |
|---|---|---|
| os_unix.c:6348 unixGetTempname | 8 (u64), `access` çakışırsa döngü, `iLimit>10` | sqliters-vfs/src/sys/unix.rs:110 |
| os_unix.c:6639 unixOpen | `randomnessPid!=getpid` ise `sqlite3_randomness(0,0)` | **yoktu**; `prng::unix_open_pid_check()` (OsVfs::open başı) |
| os_unix.c:7137 unixRandomness | SQLITE_TEST: yalnız sıfırlar, `randomnessPid` atar | prng.rs `os_randomness` (zero_entropy / os_entropy kolu `randomness_pid` atar; iPrngSeed kolu atamaz, os.c:282 gibi) |
| pager.c:1553 writeJournalHdr | 4 (cksumInit), `journalMode!=MEMORY` | pager/lib.rs:2683 |
| wal.c:2453 / 3990 / 4215 | 4 (checkpoint RESTART+: salt1), 4 (walRestartLog nBackfill>0), 8 (nCkpt==0 başlık salt'ı) | wal.rs:2590, 2887 / 1441, 1476 / 1564 |
| vdbe.c:5916 OP_NewRowid | 8, rastgele rowid | btree/lib.rs:3174, vdbe_host.rs:1817 |
| vdbeaux.c:3122 super-journal adı | 8 | pager/super_journal.rs:212 |
| vacuum.c:228 | 8, `vacuum_%016llx` | vdbe_host/vacuum.rs:180 |
| func.c:621, 655 random(), randomblob() | 8, n | functions.rs:857 |
| select.c:2434 | `sizeof(cnt)` | codegen/select.rs:1553 |
| bitvec.c:451 (test), test_func.c:63,68 (randstr), test_quota.c:1309, test6.c:211/239/324 (crash), main.c:4343 (PRNG_RESET) / 4330s (SAVE, RESTORE, SEED), fts5_main.c:3866 | | prng.rs, functions.rs:874-881, quota.rs:134, crash.rs, fts5/main.rs:1845 |
| ext: appendvfs/cksumvfs/rbu/tmstmpvfs/uuid/diskused/expert/recover | | diskused.rs:334, recover.rs:675; geri kalan eklentiler port'ta yok |

Üreteç: random.c ChaCha20 (`chacha_block`, QR, `s[15]=s[12]; s[12]=0`, n=0, çıktı sondan okunur), tohum 44 bayt `sqlite3OsRandomness`; SAVE/RESTORE/RESET/SEED aynı. Rust `prng.rs` bunların hepsini taşır.

Ölçüm (gdb `break sqlite3_randomness` C testfixture'ında, Rust'ta geçici arka iz; scratch `target/koord/r99/w/`): (1) tempfault 2.1 gövdesi hatasız tek koşuda çağrı dizisi (N, çağıran, aradaki randomblob sayısı) C ile **aynı** (`z1c`/`z1r`: N=16,16,4,4,4(rb=2),4(rb=199)); (2) tempfault 1. test: 22 alt testin ilk 90 çağrısı aynı, ilk fark 4 vs 3 `writeJournalHdr` (hata yinelemesinin başarısızlık noktasına bağlı); (3) 2.1: ilk 130 olay aynı, ilk fark C `...56,56,58,58,58,59` / Rust `...56,58,56,59,58,59` randomblob/jh ara sayıları: yani journal başlığının hangi satırda yazıldığı (önbellek taşması sırası, cache_size=10), PRNG noktası değil. (4) tempfault alt test adı sayıları (C 16313 kararlı 3 koşuda; Rust 14043): test 1 ioerr/full aynı, `oom` yinelemeleri 2.1'de C 714/673, Rust 304/304 (bellek ayırma noktası sayısı; docs/SAPMALAR.md `bellek-sayi`). 2.1'de ioerr/full farkı (558/510, 545/575) bu OOM yinelemelerinin tükettiği PRNG akışından sonra başlar: veri farkı -> indeks bölünmesi -> G/Ç sayısı.

Kapanmayan kısım: OOM yineleme sayısı = bellek-sayi (kapsam eksiği değil, bütçeli nokta sayısı farkı). pagerfault 233 için aynı mekanizma beklenir; ayrıca ölçülmedi. Ek not: C tabanında fts5bigtok, crash, rtree3, fts5fault1/2 koşudan koşuya değişiyor (C kendi içinde: fts5fault2 5663/5669/5662/5650, rtree3 26134/26099/26096, crash 905/884/891, fts5bigtok 292/280/295), yani "C-CHANGED" listesindeki bu 5 dosya değişiklik değil gürültü; tempfault ve pagerfault C'de kararlı.

### Doğrulama ve kalan işler (R99 sonu)

- C tabanı yenilendi (`target/c-ref-runs/taban-c.tsv`, 1544 dosya). C-CHANGED 8 dosya: func 15033 -> 15039 (13c5b82 testleri), windowE 19 -> 29 (13c5b82/bb8de29 testleri), shell1 200 -> 202 (dba2ea5, 14.1/14.2), if.sql 73 -> 85 (CLI, 51bbafa .help testleri 900-932); fts5bigtok, fts5fault1/2, rtree3, crash: C'nin kendi koşudan koşuya gürültüsü (üçer koşuda farklı sayılar), değişiklik değil. C-SQL: yalnız if.sql değişti.
- Hedef dosyalar (C yeni / k13 / bu dal): func 15039/15033/15039, windowE 29/19/29, window1-7 aynı, where*/select*/pragma*/eqp aynı, shell1 202/200/202, incrvacuum_ioerr 4393/4561/4393 (C ile eşitlendi), ioerr2 2619/2568/2619 (C ile eşitlendi), ioerr 10884/10900/10900, tempfault 16312/13904/14043 (bellek-sayi), pagerfault 31079/10491/10499, vacuum3 5979/3298/3298 (bellek-sayi), enc-11.2 k13'teki gibi düşüyor. Başarısız alt test artışı yok.
- Kilit günlükleri: nl3 C 18 / Rust 18 fark 0; nl5 36/36 fark 0; nl7 59/59 fark 14.
- cargo test --workspace: k13'e göre 11 yeni ad düştü, hepsi eski C yardımcı ikilileri (amalg/, c_*_helper) yüzündendi (kaynak kimliği eski); `target/sqlite-ref-01d2ef3c/test-artifacts/`'e taşınıp yeniden derlenince geçti (phase1_pager_journal_modes, phase1_vfs_shm_safety, phase1_autovacuum_ptrmap, phase1_wal_concurrent_c_compat, trunk_denetim 21/21). Geriye k13'teki 59 bilinen düşen ad kaldı. Koordinatör ana ağaçta da C yardımcılarını yeniden derlemeli (sqlite/ yenilenince aynı).
- Frozen `tclsuite`'in `launch_testfixture` kullanan testlerde (pagerfault 17e) çalışması dondurulmuş dizinden ENOENT veriyor; bu testler `target/debug/tclsuite` ile koşulmalı.
- C (Is C): allocate_page sadeleştirmesi yapıldı (pager commit); fazladan sistem çağrıları (journal açılışı fstat, stat(journal)x2, stat(/tmp)), ioerr2-3 6.208 ve vacuum3-ioerr-1.221 ELE ALINMADI. Sıra: (1) fazla stat/fstat, (2) 6.208 `journal 4@8` okuması, (3) vacuum3-ioerr-1.221, (4) CLI'ye `percentile` (misc002/misc004 .sql: Rust'ta 4+5 hata, derleme seçeneği farkı), (5) pagerfault 233 / tempfault bellek-sayi (OOM yineleme sayıları) için bütçeli nokta eşlemesi.
