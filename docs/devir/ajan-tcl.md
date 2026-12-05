# Devir notu: ajan-tcl (testfixture komutları ve statik uzantılar)

Dal: `ajan-tcl` (21834cf1'den). Hedef: d18 denetiminde 87 "script-error" dosyasından mümkün olduğu kadarını C ile eşit yapmak
(`target/c-ref-runs/d18.tsv` ↔ `taban-c.tsv`). Bu belge kendi başına yeterlidir; sonraki ajan buradan devam eder.

## Yapılanlar (commit, C kaynağı, sonuç)

| Commit | İş | C-eşit olan dosyalar |
|---|---|---|
| 885bab04 | testvfs: `xClose/xAccess/xFullPathname/xLock/xUnlock/xCheckReservedLock/xFileControl` olayları, `ioerr`/`cantopenerr` sayaçları (test_vfs.c tvfsInjectIoerr...), kısaltılabilir anahtarlar (`-szosfile`, `-mxpathname`), `vfs_shmlock` önek eşleme | journal2 (23/23), shmlock (37/37) |
| 1c2cc8f2 | `speed_trial*` (tester.tcl), `sqlite3_exec_nr`, `sqlite3_vfs_list`, `vfs_open_tempfile`, `file_control_tempfilename`, `clock_seconds`, `sqlite3_memdebug_vfs_oom_test` (yalnız bayrak), expr `int()`/`wide()` sayısal metinle ("2.0") | e_select2 (205/205), tempdb2 (12/12), speed3 (4/4), speed1p (3/3), speed4p (boş = C boş) |
| fe469cf2 | `csv`/`csv_wr` (ext/misc/csv.c, `sqliters-ext/src/csv.rs`) | csv01 467/469 (eşit değil; aşağıya bakın) |
| 448494c9 | `explain` vtab (`sqliters-ext/src/explain.rs`) + modülün iç deyimi EXPLAIN adımlayabilir (`vdbe_host.rs` run_module_statement_once, `engine.rs` is_module_dml_or_query) | indexexpr2 (127/127) |
| f52ac1c0 | `prefixes` + `prefix_length()` | prefixes (18/18) |
| 7015bdd0 | `transitive_closure` (closure.c) | closure01 (41/41) |

| 7993fa79 | Eponymous sanal tablo (ör. `temp.pragma_table_info('t')`) şema niteliğinden bağımsız main'e aittir (build.c sqlite3LocateTable + vtab.c sqlite3VtabEponymousTableInit `pSchema=aDb[0]`); `db_set.rs find_connected_vtab_entry_in_set` eponymous girişi main olarak döndürür (TEMP açılmamışken ana şemadan okuma işlemi başlamıyor, `OP_Transaction` Schema hatası → "not ported: Select" veriyordu) | csv01 (469/469) |
| (bu oturumun 2. commit'i, aşağıya bakın) | multiplex VFS + Tcl `db eval` ölçek düzeltmeleri | multiplex2 (8/8), multiplex4 (14/14), delete_db (10/10), speed1 (3/3), speed2 (3/3), speed4 (boş = C boş) |

Yardımcı: `sqliters_vfs::rebase_relative` artık `pub` (uzantılar göreli dosya adını harness'in çalışma dizinine göre çözer);
`sqliters-ext` artık `sqliters-vfs`'e bağlı. Yeni uzantılar `sqliters-ext/src/*.rs`'te, `sqliters-core` yeniden dışa aktarır,
`load_static_extension` (harness.rs `cmd_load_static_extension`) kaydeder.

Doğrulama: `tools/c-ref/run-all.sh rs ajan-tcl-N <liste>` ile testvfs kullanan 47 dosya + vtab/fts5 dosyaları koşuldu;
d18'e göre hiçbir dosya kötüleşmedi (ayrıntı: `target/c-ref-runs/ajan-tcl-{1,2,4,5}/`, ana ağaçta).

## Tur 3 (caa82160, 720c31d2)
- caa82160 Y-11: `VTabHostContext::resolve_path` (types; core `rebase_relative` ile uygular), csv bunu kullanır; `sqliters-ext` artık `sqliters-vfs`'e bağlı değil. phase7_gate_1 ve test_acyclic_workspace_crate_dependency_graph geçiyor; csv01 469/469. (phase7_gate_2 fts5limits sayım farkı d19'dan beri var, bu işten bağımsız.)
- 720c31d2 Y-12: `sys/{unix,macos,windows}.rs`, `fetch.rs`, `lib.rs` IOERR iletileri artık `ErrorCode::IoErr.as_str()` ("disk I/O error"), OS metni yok. 43 dosyalık testvfs/pager kümesi (label ajan-tcl-c-1) d19'a göre kötüleşmedi (ioerr3 162->177, multiplex2 8/8). walvfs (10/13 script-error: 3.2 memdebug, 4.0 "out of memory") bu değişiklik olmadan da aynı: entegrasyon tabanında var, memdebug ailesi. walfault 16 -> 221/227 (daha çok alt test koşuyor, C 6369).
- Yapılmadı: quota (test_quota.c, 1965 satır; Tcl komutları quota_initialize/shutdown/set/file/fopen..., quota_callback/list/check; multiplex.rs gibi sarmalayıcı VFS olarak yazılmalı; quota.test + quota2.test), ext/misc statik uzantılar, `-mxpathname`, nolock/immutable. Sıra bu.

## Tur 4 (4f69b03e, 1fda09e3, c23ffbef, 3fdf2a47, d937804a)
- 4f69b03e Y-12 devamı: `sqliters_vfs::{store_last_errno, last_errno, unix_log_error}` (os_unix.c:1384 unixLogErrorAtLine, 1464 storeLastErrno). unlink (6863), open (6721), mmap (5212) `sqlite3_log` ile "os_unix.c:LINE: (errno) func(path) - strerror" yazar; fstat/read/shm hataları errno'yu saklar. errno iş parçacığı başınadır (C: `unixFile.lastErrno`, dosya başına). `sqlite3_system_errno()` harness'te hâlâ yalnız başarısız `sqlite3_open` için (API_OPEN_ERRNO); dosya başına errno'ya bağlamak yapılmadı. sqliters-vfs uyarısız derlenir.
- 1fda09e3 quota: `crates/sqliters-tcltest/src/quota.rs` (test_quota.c; `gQuota` = tek mutex'li `Quota`, gruplar/dosyalar C sırasıyla en yeni başta; `QuotaVfs`/`QuotaConn`; quota_FILE = `QuotaStdio` + `HANDLES` tablosu, tutamaç metni `ptr:0x...`). Tcl komutları harness `cmd_quota` (+ `quota_default` bayrağı, `disk_vfs()` ve `Some("quota")` seçimi multiplex gibi). Aşırı kota geri çağrısı `tcl_quota_callback` (`::piLimit_N` değişkeni, `eval_global_in_active_interp`; fwrite için `enter_interp_scope`). `file_control_vfsname` (test1.c): yeni `VfsFile::vfs_name_stack` (unix "unix", quota/multiplex önek ekler, `HarnessVfsFile` gerçek dosyaya iletir) ve `Connection::file_control_vfsname`. **C-eşit:** quota2 (59/59), quota-glob (108/108). quota.test 100/100 geçiyor ama C 1432 (kalan: do_faultsim_test = bellek ailesi). multiplex.test 804 (önceki 784).
- c23ffbef fuzzer: `crates/sqliters-ext/src/fuzzer.rs` (fuzzer.c; kural/gövde listeleri indeks arenası, birleştirme sırası C ile aynı). **C-eşit:** fuzzer1 85/85, fuzzer2 5/5. (fuzzerfault malloc ailesi.) Boş veri tablosunda sütun sayısı `pragma_table_info` ile sorulur (`query_sql` sütun sayısı vermez).
- 3fdf2a47 fileio: CLI'daki `fileio_funcs.rs` `sqliters-core/src/misc_ext/fileio.rs` oldu (CLI oradan kaydeder; fsdir CLI'da kaldı). readfile trunk gibi EOF'a kadar okur (FIFO, /proc). Göreli adlar `rebase_relative` ile harness çalışma dizinine göre. **C-eşit:** extension01 12/12. CLI ve C kabuğu `readfile/writefile/lsmode` çıktısı aynı.
- d937804a `Vfs::max_pathname()` (varsayılan 512), pager.c:4887 denetimi (`sqlite3PagerOpen`), `testvfs -mxpathname`, `file_control_sizehint_test` (`Connection::file_control_size_hint`). pager1 1357 -> 1370/1372 (16.1.* hepsi geçer).

### Tur 4'te bakılıp bırakılanlar
- pager1-32.1 (SIZE_HINT): komut artık var ve dosyayı 20 MiB'a çıkarır, ama Rust pager commit sonunda dosyayı fiili boyuta göre kırpar (`commit_phase_two` içindeki `best_effort_file_size() > target_size` → `truncate`, lib.rs ~6800). C `pager_end_transaction` (pager.c:2209) `pPager->dbFileSize>pPager->dbSize` ile **pager'ın kendi izlediği** `dbFileSize`'a bakar; kullanıcı SIZE_HINT'i doğrudan dosyaya gittiği için dbFileSize büyümez, kırpma olmaz. Çözüm: pager'da `db_file_size` alanı (pagerPagecount'ta, pager_write_pagelist'te `pgno>dbFileSize`, pager_truncate'te, playback'te güncellenir) ve kırpmanın ona göre kararı. Karar eşliği riski var, pager çekirdeği; ayrı iş.
- pager1-44.3: `:memory:` + auto_vacuum + `PRAGMA max_page_count=2` sonra ROLLBACK: C `pager_playback` (pager.c:2986) `mxPgno<mxPg` ise yükseltir. Rust'ta `rollback_inner`'a koyulan `mx_pgno = max(mx_pgno, page_count)` etkisiz kaldı (bellek veritabanı başka bir yoldan geri alıyor; denemede geri alındı). `PRAGMA max_page_count` motor tarafında (engine.rs, pager.set_mx_pgno) uygulanıyor olabilir; engine ajanıyla çakışabilir.
- nolock (17/25), pendingrace, walroshm, incrblob3, uri 5.1.1: değişmedi. nolock için C yolu: pager.c:5072 `noLock = sqlite3_uri_boolean(zFilename,"nolock",0)`, 5073 IOCAP_IMMUTABLE → `act_like_temp_file`; pagerLockDb/pagerUnlockDb `noLock` iken Os çağrısı yapmaz; Rust: `lock_db_file`/`unlock_db_file`/`acquire_exclusive_lock_or_restore` (lib.rs ~909) `uses_temp_file_semantics()`'e bakıyor; URI parametreleri `sqliters_vfs::open_uri_params()` ile okunabilir (pager açılışında ayarlı olup olmadığı doğrulanmadı). nolock-1.0/1.1'deki "xLock 7" ≠ 11 farkı ayrı (Rust pager fazladan xLock çağırır: pagerLockDb yalnız `eLock<level` iken çağırır).
- walfault: 338/359 (21 OOM/NOMEM geri alma hatası) ana ağaç ikilisiyle de aynı (Y-10, motor), bu turdan bağımsız.

## Yarım iş
Yok. Çalışma ağacı temiz, her şey commit'li.

## Bu oturumun notları (ikinci commit)
- **multiplex** (`crates/sqliters-tcltest/src/multiplex.rs`, test_multiplex.c portu; komutlar harness.rs `cmd_multiplex_*`;
  `VfsFile::file_control_int` + `Connection::file_control_int` genel `int*` file_control yolu). `multiplex_control()` SQL işlevi
  auto-extension ile kaydolur ama bağlantının main dosyasını değil, çoklayıcının en son açtığı main DB grubunu kullanır
  (scalar callback'te db tutamacı yok; tek bağlantıda eşdeğer). 8_3_names derlenmiyor (testler zaten atlıyor).
  multiplex.test 784/784 geçiyor ama C 2033: kalan ~1250 alt test `do_faultsim_test` (malloc/io hata benzetimi = ASKIYA alınan aile).
  multiplex3 zaten boş (C de boş).
- **speed1/2/4**: yalnız `--release` tclsuite ile (debug çok yavaş). Asıl neden bellek/zaman karesel büyümeydi:
  `db eval` her deyim için kalan betiği anahtar/kopya yapıyordu (harness.rs EVAL_SORT_COUNTS anahtarı, prepare(rem),
  `rem.to_ascii_lowercase()`) ve Tcl `append` her çağrıda değişkeni 3 kez kopyalıyordu (interp.rs). Düzeltildi: deyim metni
  anahtar, `append` sonucu atılıyorsa yerinde ekleme (`discard_result`, `discard_next_eval`; for/while/foreach gövdeleri).
  Süre (release): speed1 70 sn, speed2 119 sn, speed4 22 sn. Release ikilisi için `testfixture` da aynı dizinde olmalı
  (lock_common.tcl çok-süreçli testler `info nameofexec` ile onu başlatır: `cargo build --bins`).
- Doğrulama: 126 örnek dosya (sqlite/test, `db eval`/append kullanan, rd2'de pass/fail) kötüleşmedi; cargo test -p sqliters-tcltest -p sqliters-vfs temiz;
  -p sqliters-core yalnız rd2-cargo-fails'teki eski hatalar.

## Hâlâ eşit olmayan, ama yaklaşılanlar (neden)
- **csv01 (467/469)**: csv01-5.1/5.3 `temp.pragma_table_info('t5_1')` (ana şemada sanal tablo) çekirdekte `not ported: Select`
  veriyor. `tclsuite` altında `SELECT name FROM temp.pragma_table_info('tt')` (tt main'de) "not ported: Select"; CLI'da çalışıyor.
  Neden: büyük olasılıkla `query_pragma`/iç deyim yolunda `temp.` önekli pragma tablosu (core). Çözülürse csv01 eşit olur.
- **nolock (17/25)**: pager `nolock=1`/`immutable=1` URI parametrelerini hiç uygulamıyor (pager.c `noLock`, 5072/5093;
  `sqlite3PagerWalSupported` noLock'ta 0). Rust pager `uses_temp_file_semantics()` yalnız geçici dosya için. Çekirdek iş:
  `crates/sqliters-pager/src/lib.rs` lock_db_file/unlock_db_file + açılışta URI okuma. nolock-1.0/1.1 (xLock sayısı 7 yerine 11) ayrıca
  Rust pager'ın C'den fazla xLock çağırdığını gösteriyor (karar eşliği: pagerLockDb yalnız `eLock<level` iken Os çağırır).
- **pager1 (1357/1372)**: pager1-16.1.* `-mxpathname` (Vfs trait'inde mxPathname yok; sqlite3PagerOpen
  `nPathname+8+1>mxPathname` ⇒ CANTOPEN), pager1-32.1, 44.3 ayrı bakılmalı.
- **pendingrace (4/5)**: `tvfs2 ioerr 1 1` artık var; pendingrace-1.3 hâlâ "database is locked" yerine ok: `xUnlock` ioerr'ı
  Rust pager'ın unlock hatasını yutuyor olabilir (pager.c pagerUnlockDb hatasını bırakma; PENDING kilidi tutma).
- **incrblob3 (66/72)**: incrblob3-7.2 (schema changed), 9.* ("cannot open indexed column for writing"), 10.* (table locked).
  Çekirdek (blob API) işi, testvfs ile ilgisiz.
- **walroshm (2/6)**: `xShmMap` SQLITE_READONLY döndüren VFS ile salt-okunur WAL (WAL_SHM_RDONLY) çekirdekte yok
  ("attempt to write a readonly database").
- **pagerfault (192/192 pass, C 31079)**: artık script-error değil ama faultsim (malloc/io hata enjeksiyonu) olmadan test sayısı farklı.
- **uri (71/…)**: 5.1.1 ATTACH 'file:...?vfs=tvfs2': çekirdek tek bir "custom VFS adı" biliyor (engine.rs ~1228
  `no such vfs`); bağlantı başına birden çok VFS (ATTACH ile farklı VFS) yok.
- **speed1/speed2/speed4**: komutlar tamam ama debug `tclsuite` altında 1500 sn zaman aşımı (C 3 alt test; 50000 satırlık döngüler).
  Denetim ikilisi (`target/c-ref-runs/bin/rd2`, optimize) ile koşulmalı; belki eşit çıkar.

## Atlanan aileler ve değerlendirme (hâlâ script-error)
1. **Bellek/malloc hata benzetimi (`sqlite3_memdebug_fail`, `MEMDEBUG`, `sqlite3_memory_used/highwater`, `sqlite3_status`,
   `sqlite3_config_pagecache`, `sqlite3_config_alt_pcache`, `memleak_check`, `pcache_stats`, `install_mutex_counters`):**
   malloc*.test (16 dosya: malloc, malloc3-9, mallocA-G, vacuum3), capi3/capi3c, printf, vtab_err, fuzz_malloc, fuzz3, memsubsys1/2,
   mutex1/2, dbstatus, vacuummem, shrink, zeroblob, incrblob2, memleak, pcache2, tkt2565, sortfault/tempfault/pagerfault2,
   ioerr. Gerekçe: C'de `sqlite3_malloc` sayaçlı/hatalı; Rust'ta global ayırıcıyı sarmak `unsafe` ister (`unsafe_code=forbid`)
   ve `std` ayırıcısı hata döndürmez. Sayaç uydurmak "taklit" olur (AGENTS kuralı). Gerçek çözüm çekirdekte kendi
   hesaplayan bir bellek muhasebesi (pcache/lookaside/Mem boyutları) ve her ayırma noktasında hata enjeksiyonu: büyük, kapsamı
   kullanıcıyla konuşulmalı. Komutların yalnız "var olması" yeterli olmaz; dosyalar C ile eşit sayıda alt test koşmalı.
2. **crash9 (`crashsql`, `sqlite3_crash_enable`)**: test6.c çökme VFS'i + alt süreç (testfixture'ı `exec` eder). Büyük; crash*.test
   dosyalarının çoğu zaten "empty/pass" görünüyor. Atlandı.
3. **carray01/02 ("no such table: carray", `sqlite3_carray_bind`, `bind_carray_intptr`)**: `carray` çekirdek eklentisi
   (src/carray.c) ve `sqlite3_bind_pointer`/işaretçi türü Rust'ta yok (docs/OZELLIKLER.md: "yok"). tabfunc01 de `remember`
   ile aynı işaretçi yolunu ister. İki dosya + tabfunc01.
4. **tryeval/schemareset, misc8-1.3**: `tryeval()` işlev içinden aynı bağlantıda `sqlite3_prepare_v2` çağırır; Rust `Connection`
   aynı iş parçacığında yeniden girişi `SQLITE_MISUSE` ("reentrant call into active Connection") sayar. Çekirdekte iç içe
   deyim (C'de serbest) olmadan tryeval/misc8 eşit olmaz. misc8-4 ayrıca `SQLITE_DBCONFIG_MAINDBNAME` ister (yalnız
   `resolve.rs`'te kullanılıyor, `Connection`'da yok).
5. **ext/misc modülleri (henüz yazılmadı; hepsi `sqliters-ext`/`misc_ext`'e, `load_static_extension`'a bağlanır)**:
   - `unionvtab`, `swarmvtab` (unionvtab.c 1383 satır; unionvtab, swarmvtab, swarmvtab2/3 = 4 dosya, ~187 alt test).
     swarmvtab kendi `sqlite3_open_v2` bağlantılarını açar ⇒ modül `sqliters-core`'da (misc_ext) olmalı (ext çekirdeğe
     bağlı olamaz). unionvtab aynı bağlantıda hazırlanmış deyim kullanır; `ctx.query_sql` ile (satırlar toplu) yapılabilir.
   - `fuzzer` (fuzzer.c 1195 satır; fuzzer1 85, fuzzer2 5 alt test; fuzzerfault malloc ister).
   - `spellfix` (spellfix.c 3097; spellfix, 2, 3, 4 = 4 dosya, 139 alt test). Eşleştirme sözlüğü ve edit-distance
     algoritmaları saf; shadow tablolar için `ctx.execute_sql`.
   - `fileio` (fileio.c 1356; extension01, 12 alt test): `readfile/writefile/lsmode/fsdir`.
   - `remember`, `cksumvfs` (sqlite3_register_cksumvfs: avfs? hayır; `cksumvfs` 2 dosya), `appendvfs` (avfs.test, 16 alt test).
6. **VFS ara katmanları**: `multiplex` (test_multiplex.c 1369 satır; multiplex 2033, multiplex2 8, multiplex4 14, delete_db 10 =
   4 dosya) ve `quota` (test_quota.c 1965; quota 1432, quota2 59). Bunlar `Vfs`/`VfsFile` sarmalayıcısı olarak yazılabilir
   (harness'te `HarnessVfs` örneği var) ama: (a) `VfsFile` trait'inde genel `file_control(op, arg)` yok (multiplex
   `sqlite3_multiplex_control` ve `multiplex_control()` SQL işlevi bunu kullanır), (b) `file_control_vfsname` (quota.test) bağlantının
   VFS yığın adını ister, (c) `sqlite3_multiplex_initialize(parent, makeDefault)` adlı VFS kaydı: harness `vfs_order`/`named_vfs`
   mekanizması buna uygun. En büyük tek getiri: multiplex.test (2033 alt test). Önerilen sıra: multiplex, sonra quota.
7. **init.test (`init_wrapper_*`)**, `sqlite3_vfs_list` sonrası `vfs_unregister_all` vb.: `sqlite3_initialize/shutdown` yaşam
   döngüsü ve `sqlite3_config(SQLITE_CONFIG_...)` sarmalayıcıları (test_init.c) çekirdekte yok.

## Sıradaki adımlar (öncelik sırası)
1. (yapıldı: speed1/2/4, csv01, multiplex/delete_db, quota, quota2, fuzzer, extension01, -mxpathname)
2. spellfix (spellfix, 2, 3, 4 = 4 dosya, 139 alt test): spellfix.c 3097 satır; saf algoritmalar (editdist1/editDist3Core/phoneticHash/translit tablosu ~400 satır) + vtab (spellfix1Update gölge tablo yazar: `ctx.execute_sql`/`query_sql`). `sqliters-ext/src/spellfix.rs`, fuzzer.rs şablon.
3. unionvtab/swarmvtab (unionvtab 117, swarmvtab 39+7+24 alt test, 4 dosya): unionvtab.c 1383 satır. swarmvtab kendi bağlantılarını açar ⇒ `sqliters-core/src/misc_ext/` altında yazılmalı (ext çekirdeğe bağlı olamaz); unionvtab ana bağlantıda `ctx.query_sql`.
4. appendvfs (avfs.test 16), cksumvfs (10/12), remember/tabfunc01 (carray, işaretçi bağlama), zipfile/zipfile2 (fileio + zlib portu).
5. nolock/immutable URI'si (pager; yukarıdaki not), pager1-32.1 `db_file_size`, pager1-44.3.
6. Bellek muhasebesi kararı (yukarıdaki madde 1): ayrı iz.

## Notlar
- `tclsuite` `puts` çıktısını göstermez; hata ayıklarken `do_test x {...} X` ile beklenen/çıkan değeri görün
  (`--verbose` ile). Hızlı tek dosya koşucusu: `scratchpad/ajan-tcl/runone.sh <ad>` (yerel, git'te değil).
- `cmp.py` (scratchpad) d18/taban-c ile karşılaştırır: EQUAL / NEWLY-EQUAL / WORSE!! / changed.
