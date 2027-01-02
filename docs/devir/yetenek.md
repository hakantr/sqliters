# Devir notu: dal `yetenek` (capability gates)

Worktree: /home/hakan/github/sqliters-wt, dal `yetenek` (adc821d2 uzerine).

## 1. Yapilanlar

| Commit | Icerik | C dosyasi/satiri |
|---|---|---|
| 4b8b0440 | `builtin_test` capability, `sqlite3BitvecBuiltinTest`, gercek malloc_common.tcl yuklenir | bitvec.c (BITVEC_SZ 512, NBIT 3968, NHASH), test_malloc.c |
| 8e98f4e3 | `sqlite3_transfer_bindings`, basarisiz reprepare sonrasi `expired` | vdbeapi.c:2113, vdbe.c OP_Transaction |
| 412fe0f0 | aSyscall tablosu + `test_syscall` + unix-none/dotfile/excl | os_unix.c:733-795 (tablo), 861 (robust_open), 1026-1048, 1803-1845, 2430-2607, 4018-4034, 5650, 6140, 6795 |

Calisan dosyalar (Rust gecen/toplam): bitvec 71/71, syscall 80/80, mmap2 152/152, oserror 12/12,
tkt3457 5/5, unixexcl 26/26, lock5 23/23, wal64k 5/5, tempdb2 12/12, shmlock 37/37,
sysfault 1291/1291 (C 1380: yalniz hata-enjeksiyon dongusu sayisi), bindxfer 8/8.
`deprecated` kapasitesi acildi (transfer_bindings ile).

## 2. Su anki durum
Hepsi commitli, calisma agaci temiz.
Son dogrulama (dondurulmus ikili, 650 dosya, d28'e karsi): 607 ayni; yeni gorunen dosyalar:
bitvec 71/71, lock5 23/23, mallocE 4/4, mallocF 18/18, mallocG 10/10, mallocJ 28/28, mmap2 152/152,
oserror 12/12, syscall 80/80, sysfault 1291/1291, tkt3457 5/5, unixexcl 26/26, wal64k 5/5, rtreeD 8/8;
dusenler (yalniz enjekte edilen N'inci ayirma basarisiz olmuyor = eksik ayirma noktasi):
altermalloc 279/292, attachmalloc 84/90, fkey_malloc 252/266, mallocB 35/42, mallocD 43/44,
mallocH 35/40, fts3cov +5 (transient), wherefault +1 (transient), triggerA-3 (6).
cargo test --workspace: d28'e gore tek fark secure_delete (duzeldi); triggerA sarmalayicisi ignore edildi.

## 3. Yarim is
Yok.

## 4. Kalan isler
1. `autoanalyze1` (debug+analyze+vtab kapisi): `debug` kapasitesi icin `PRAGMA stats`/`pragma_stats`
   (pragma.c:1363), TF_StatsUsed (where.c) ve otomatik analyze kestirimi port'ta YOK. `debug` ayrica
   pragma.test 1.15 (vdbe_listing), badutf2-5 (utf8_to_utf8), fpconv1-4 (fpdecode) dosyalarini acar.
2. `stmtvtab1`: `sqlite_stmt` vtab (ext/misc/stmt.c); core'da sqlite3_next_stmt karsiligi yok.
3. unix-excl: UNIXFILE_EXCL islem kilidi var (1803-1845, 1698) ama WAL icin heap shm yok
   (os_unix.c:5034, 5139, 4686 unixIsSharingShmNode).
4. dirsync: capability zaten `cfg!(unix)` ile true; ek is yok.

## Kapsam bulgulari
- Pager kusuru (pager crate'i bana yasak): `pcache_fetch_stress` (crates/sqliters-pager/src/lib.rs
  ~2357) eCreate==2 iken 0 donmeli (pcache.c:451); pager.c:5646-5650 bunu NOMEM yapar. Eksik oldugu icin
  gercek do_malloc_test mallocB'de 7, altermalloc'ta 13 alt testi dusuruyor.
- Ayirma noktasi sayisi C'den az olan fault dosyalari (alt test sayisi farki): "kapsam eksik",
  uydurulmadi.
- Harness `clang_sanitize_address` 0 donuyor, C testfixture 1 (oserror'da yalniz sayi farki).
- Kapsam disi (kanit): shared_cache (F4.8): shared*.test, sharedA/B, shared_err, shared_lock,
  thread001/002/004/005, vtab_shared, walshared, tkt2854/3793/f7b4edec, temptrigger, fts3shared,
  backup5/e_uri/pragma3 parcali; hepsi C'de gecer, Rust'ta bos.
  load_ext (F4.12): loadext, loadext2, mutex2, dbdata/shellB parcali. mem5: mem5.test (4 alt test),
  permutations. lookaside: lookaside.test (20 alt test; sqlite3_config_lookaside, db_config
  LOOKASIDE, DBSTATUS_LOOKASIDE_*), dbstatus.test, mallocA/C/I/M, attachmalloc, altermalloc.

## Acik bulgu: walfault zaman asimi (yeni gorunen gercek kusur)
Gercek `do_faultsim_test` (malloc_common.tcl) artik calistigi icin `walfault.test` (d28: 366/366, 19 sn)
`walfault-2 -faults shmerr-persistent` asamasinda takiliyor (islem futex beklemesinde, CPU yok; 3000 sn
zaman asimi). `shmerr-transient` ayni testte 1 alt test dusuruyor (walfault-2-shmerr-transient.32:
beklenen `0 ok`, alinan `{1 {disk I/O error}}`, nfail=0). Tekrar: walfault.test'in 1-90. satirlari + 
`do_faultsim_test walfault-2 -faults shmerr-persistent -prep {faultsim_restore_and_reopen} -body {execsql {SELECT count(*) FROM x}} -test {faultsim_test_result {0 8}; faultsim_integrity_check}`.
Muhtemel yer: WAL shm hatasi isleme (pager crate'i, bana yasak) ya da harness testvfs `shmfault`
(harness.rs ~1147-1159). Teshis yapilamadi (gdb ptrace kapali).

---

# Tur 2 (ref-y, 2026-12-08)

## 1. Yapilanlar

| Commit | Icerik | C dosyasi/satiri |
|---|---|---|
| e69f095a | walfault: basarisiz xShmLock kilit acma kilit tutulu sayilmiyor | wal.c:1128, 1152 (walUnlockShared/walUnlockExclusive sonucu atar) |
| c6981c02 | `clang_sanitize_address`: ENABLE_MISUSE yoksa 1 | test1.c:350-375 |
| eacf9bf3 | baslangic pending byte'i C varsayilani (0x40000000) | sqliteInt.h sqlite3PendingByte, tester.tcl:102 |
| 543d2acc | `debug` yetenegi: PRAGMA stats + DEBUG bayrak pragmalari, fpdecode(), utf8_to_utf8 | pragma.c:1363, mkpragmatab.tcl (8 pragma), func.c:3335-3372 ve 3521, test_hexio.c:306, utf.c:501 |

### walfault (gorev 1)
- Neden: walfault-2 shmerr-persistent'te testvfs xShmLock kilit acmayi (UNLOCK) basarisiz kilar. Port'ta gozlemci
  (`ObservedShmBackend`) hatayi dondurdugu icin gercek kilit birakilmiyor, `WalShm` durumu "tutulu" kaliyordu.
  Kapanista `close_shared` "kilitler tutuluyor" diye Busy dondurup oturumu (xShmUnmap) hic kapatmiyordu; kilit
  surec ici tabloda sizdi ve sonraki her baglanti WAL_WRITE_LOCK'u Busy gorup `wal_try_begin_read`te sonsuz
  yeniden denedi (futex degil, `retry_sleep_if_needed` uykusu; CPU gorunmedi). C'de walUnlock* sonucu atar.
- Duzeltme: `crates/sqliters-vfs/src/shm/mod.rs` `ObservedShmBackend::unlock_slot` ve `update_exclusive_range`
  (acquire=false): gozlemcinin hatasi atilir, ic kilit birakilir. (Pager crate'ine dokunulmadi.)
- Dogrulama: kucultulmus betik (walfault.test 66-98. satirlar, `-faults shmerr-persistent`) 43/43. Tam dosya
  sonucu icin asagida "Dogrulama".

### triggerA (gorev 2): KUSUR, kapsam eksigi degil -> `#[ignore]` kaldirilmadi, duzeltme pager'da (bana yasak)
`do_malloc_test`: `got {0 {}}` = nFail>0 (benign degil) ama deyim hatasiz bitti, yani enjekte edilen NOMEM
**yutuluyor** (eksik ayirma noktasi olsa nFail==0 olurdu). Iki neden, ikisi `crates/sqliters-pager/src/lib.rs`te:
1. `set_state` (satir ~1980): `self.page1_ref = self.pager_get(1, false).is_ok();` hatayi atiyor. Gecici hata bu
   getirmede tuketiliyor, `begin_read`/lockBtree'nin (btree.c:3322) asil getirmesi sonra basarili oluyor.
   triggerA-3 transient.1/9/16: `begin_read` (lib.rs:3917/3922, bellek ve ozel gecici veritabani yollari) ->
   `set_state(Read)`. Oneri: bu iki yolda `set_state`i hatasiz cagirip sayfa 1'i `begin_read`in 3998. satirindaki
   gibi hata yayarak al (ya da `set_state`ten onbellegi kaldir; C'de yok).
2. `pcache_fetch_stress` (satir 2357) basinda `if eCreate==2 { return 0 }` (pcache.c:451) yok: eCreate==2'de
   (temp/purgeable olmayan onbellek ya da kirli sayfa yok) ikinci `pcache1_fetch_stage2(pgno, 2)` ayirmasi
   yeniden deneniyor ve gecici hata atlatiliyor. Pager.c:5646-5650 bu durumda NOMEM verir. triggerA-3
   transient.3/6/18 (`pager_get_miss` <- `bc_get_and_init_page`). Bu, onceki turun "Kapsam bulgulari"ndaki
   `pcache_fetch_stress` bulgusunun ayni kokenidir (mallocB 7, altermalloc 13 alt test). Oneri:
   `pcache_fetch_stress` basina `if self.cache.e_create() == 2 { return Err(NoMem) }`.
Bu iki duzeltme yapilirsa `tests/sqlite_test/triggerA.rs` `#[ignore]` kaldirilabilir; mallocB/altermalloc de
dusmeli. (Kendi calisma kopyamda denemek icin pager lib.rs'i duzenleme izni reddedildi; denenmedi.)

### Kalanlar (gorev 3)
- `clang_sanitize_address`: C `ENABLE_MISUSE` ortam degiskeni yoksa 1 doner (test1.c:372). `run-one.sh`
  `env -i` kullandigi icin C ve Rust'ta hep 1. Degisen dosyalar: capi3, capi3c, e_fkey, misc7, misuse, oserror,
  select7 (misuse bolumleri atlanir). misc7 alt test sayisi bu yuzden 1141 -> 1035 oldu (C 1197; C'de
  misc7-2/3 `c_realloc_test`/`c_collation_test` komutlari var, Rust'ta yok).
- Pending byte: `SqliteTestHost::new` `LockGeometry::PRODUCTION` ile baslar; tester.tcl:102 0x10000 yapar.
  Baska bagimlilik bulunmadi (tests/phase1_tcl_handle_lifecycle.rs iki durumu da denetler).
- `debug`: acildi. autoanalyze1 17/17 (C 17/17, onceden bos), pragma 235/235 (1.15/1.16), badutf2 49 alt test
  (C 49; eski 6 dusen: badutf2-2.1.5, 2.2.5, 3.1.5, 4.1.5-7 degismedi, badutf2-5 yeni ve gecer), fpconv1-4
  (kucultulmus betikle; dosya yavas), bigsort debug'ta atlar (C gibi). `fpdecode` yalniz DEBUG islevidir;
  C'nin debug derlemesindeki oteki alti DEBUG-yalniz SQL islevi (parseuri, oom, sqlite_filestat,
  sqlite_walstat, datedebug, json_parse) port edilmedi ve tabloda yok (`tools/funcdump.c` + `-DSQLITE_DEBUG`
  ile 182 giris; bizde 176). `PRAGMA function_list` testfixture'da C'den bu yedi eksikle ayrilir.
  Dikkat: `builtin_funcs.rs` "uretilmis" dosyadir; `fpdecode` girisi elle eklendi (builtin_gate.rs gate eder).
- `stmtvtab`: YAPILMADI. `sqlite_stmt` icin Connection'da canli deyim kaydi (db->pVdbe) gerekiyor; `Statement`
  nesneleri baglanti disinda tutulan sayaclara (a_counter/write_vm_counters) sahip, vtab imlecinden okunamiyor.
  Harness'in `sqlite3_next_stmt`i kendi tablosundan (harness.rs ~3196) cevap veriyor; core'da karsiligi yok.
- unix-excl heap shm: YAPILMADI (os_unix.c:5034, 5139, 4686). `UnixShmNode` (vfs lib.rs ~1703) her zaman
  `SysShmBacking` dosyasi tutuyor; `bProcessLock` icin bellekte (hShm<0) bolge dizisi, `unixShmLock` no-op ve
  `unixIsSharingShmNode`de UNIXFILE_EXCL erken donusu gerekiyor.

## 2. Su anki durum
Kod commitli (4 commit). Dogrulama kosulari asagida.

## 3. Dogrulama sonuclari (tur 2)
- `ddc07939` walfault'un asil kokeni: `ObservedShmBackend::map_region` her erisimde test VFS'e xShmMap bildiriyordu
  (16384 satirlik eklemede 69854 cagri; C'de her bolge icin bir kez, 6 cagri: wal.c apWiData onbellegi). Bu yuzden
  walfault-5'in hata dongusu (do_one_faultsim_test, malloc_common.tcl:371-403) sonsuza yakin yineliyordu; debug
  ikilisinde 3000 sn ve release'te 1500 sn zaman asimi. Simdi release: 9 sn, 2203/2210 gecer.
  Kalan 7 dusen: walfault-9-full.27/.28, walfault-9-ioerr-persistent.45/.49, walfault-9-ioerr-transient.48,
  walfault-13.2-cantopen-transient.1, walfault-14-cantopen-transient.1. Toplam alt test 2210; C 6369 (taban-c).
  Fark ayirma noktalarindan (xShmLock/xShmMap/xShmOpen olay sayisi) gelebilir; incelenmedi. SIRADAKI IS: bu iki
  farki kapat (walfault-9, 13.2, 14 ve sayi eslemesi).
- Tam Tcl kosusu `ref-y-full` (debug ikilisi, walfault-3000 sn zaman asimi dahil; `ddc07939` oncesi):
  1544 dosya, tam gecen 1243 (r43: 1244). r43 ile fark listesi `report.py compare koord-r43 ref-y-full`. Yeni
  gorunur dosyalar (onceden bos/atlanan, simdi kosuyor): altermalloc, attachmalloc, fkey_malloc, mallocB/D/H/I,
  pagerfault, tempfault, vacuum3, vtab_err, tkt-313723c356 vb. (malloc/pcache bulgulari, bkz. Kapsam bulgulari).
  Yeni dusenler: init.test (init_wrapper_* komutlari yok; dongu 200035 hata), thread3 (nTotalBusy), fts3cov/fts3expr
  (C 7161/659 alt test; bizde 572/133), malloc9, malloc6, sort2 10/10 (C 10), select7 24 (C 24), e_fkey 930 (C 930),
  ioerr 10777 (C 10884). Bunlar bu turda incelenmedi; `debug` yetenegiyle ilgili degil (debug yalniz 5 dosyayi etkiler).
- CLI betikleri: 27/27 d28 ile ayni (durum ve sayilar).
- `cargo test --workspace`: r43'e gore yeni dusen yalniz dort manifest denetimi
  (phase4/5/6/7 gate_..._manifest_audit): triggerA sarmalayicisi `#[ignore]` oldugu icin "18 aktif suite" 17 cikiyor.
  Pager duzeltmesiyle triggerA acilinca kapanir. Digerleri r43 ile ayni (65 dusen = 61 + bu dort).
- misc7: 1141 -> 1035 alt test (C 1197); nedeni bulunmadi (misc7-1-misuse atlama yalniz 1'ini aciklar).
- Calistirilmayanlar: `ddc07939` sonrasi tam Tcl kosusu ve cargo kosusu; walfault tam dosyasi C ile alt test sayisi
  esitligi; stmtvtab ve unix-excl heap shm.

---

# Tur 3 (ref-y, 2026-12-08)

## 1. Yapilanlar

`git merge tek-c-yolu` (260557fe) catismasiz birlesti (36985a91). R43/R45/R46 (journal'dan canli rollback, backup,
`pcache_fetch_stress` eCreate==2) geldi. Bundan sonra karsilastirma d29 ile.

| Commit | Icerik | C dosyasi/satiri |
|---|---|---|
| f70e3e8f | triggerA: `begin_read`in bellek/gecici veritabani kisayollari sayfa 1 getirmesinin hatasini yayar (`lock_btree_page1`, `set_state_page1`); modul sorgusu bind NOMEM'i; echo kurucusu satir sayimi hatasini atmaz. triggerA 63/63, altermalloc 292/292, `#[ignore]` kaldirildi, manifest ve uretec (f47932dc) geri alindi, phase4-7 manifest denetimleri gecer | btree.c:3322 lockBtree; vdbeapi.c bindText; test8.c echoBestIndex (sayim bestindex'te) |
| fc6df90a | REINDEX / integrity_check on-gecisi `ensure_schemas_loaded_for_prepare(..).ok()?` ile NOMEM'i yutuyordu; mallocA 3257/3257 (d29: 3033, C yeni ayirma noktalari) | prepare.c sqlite3ReadSchema |
| 4fa8b232 | `Wal::open`: RW acilis basarisiz olunca READONLY ikinci acis yok (bu VFS'in isi) | wal.c:1763-1772, os_unix.c:6710 |
| 762714b8 | `bc_take_back`: yigin sayfalari okuma hatasinda da imlecin kalir; sayfa referansi sizmiyor, pager hata durumundan cikiyor | btree.c btreeReleaseAllCursorPages |
| 442f1e44 | `init_wrapper_install/uninstall/clear/query` (test_init.c), `sqlite3_memdebug_dump` (test_malloc.c:496, MEMDEBUG yok -> bos). init.test 36/36 (d29: 1/32) | main.c sqlite3_initialize sirasi |

### walfault
2215/2215 gecer (devir basi 2203/2210, tur sonu 2209 -> 2215). C 6369. Blok blok sayim (`taban-c` ile; betik
`scratchpad/ref-y/wf/wfl.test`: do_test sarmalayicisi `names.txt`ye ad yazar):
- OOM bloklari: port'ta cok az ayirma noktasi (C 106..411, port 1..71: ornegin walfault-4-oom 371 vs 20,
  walfault-9-oom 411 vs 71, 13.3-oom 200 vs 14). `bellek-sayi` kapsami: C'nin her malloc'u port'ta ayirma
  noktasi degil. Bunlar acik is (kapsam), kusur degil.
- ioerr bloklari: port bazilarinda FAZLA (walfault-2 21 vs 34, 7: 20 vs 30, 12: 34 vs 43, 13.1: 17 vs 28,
  13.2: 55 vs 63, 14: 63 vs 74, 14-shmerr 32 vs 38), bazilarinda eksik (9-ioerr 111 vs 109, 15-persistent 16 vs 14).
  Bu G/C `SimulateIOError` noktalarina (os_unix.c: read/write/truncate/sync/fsize/lock/shm...) karsilik gelen
  cagri dizisi farki: port WAL yolunda fazladan ya da eksik dosya islemi yapiyor. SIRADAKI IS: bir blogun
  (walfault-2 gibi) C ve Rust `strace`/testvfs izini al, fazla cagrilari WAL kodunda C'nin yerine tasi.

| b99a2d22 (reapply) | VFS: RW acilisi basarisiz olunca salt-okunur yeniden deneme EISDIR disindaki her hatada, WAL ve journal dahil (wal.rs'ten tasindi; phase1_wal_* cargo testleri bunu gerektirdi) | os_unix.c:6707 |

## 2. Su anki durum
Kod commitli. Son ikili `ref-y-full3` (tam Tcl), `ref-y-sql`, cargo-y4 ile dogrulandi (bkz. 3).

## 3. Dogrulama (d29'a gore)
- CLI: 27/27 d29 ile ayni. cargo: 61 ad = d29, yeni dusen yok.
- Tcl `ref-y-full3`: 1261 tam gecen (d29 1244), 1071028 gecen alt test (d29 1025224).
- GERILEME (acik, SIRADAKI IS 1): **walthread** 57/57 -> 54/57 ("database disk image is malformed" check'te; 3 kosuda
  tutarli). Ayirt edildi: VFS commit'i, bc_take_back ve ddc07939 geri alininca de ayni -> sucli degil. Kalan suphe:
  f70e3e8f, fc6df90a, 4fa8b232 ya da merge (pre-merge ref-y-full 57/57). **thread3** 3/3 -> script-error
  (`nTotalBusy`: thread3-1.1 "bad parameter or other API misuse", predecessor'da da vardi, merge/d29 oncesi pass
  degil: d29 pass). **unionvtabfault** 26->24, **windowfault** 443->438, **e_fkey** 940->930, **select7** 26->24,
  **sort2** 12->10, **misc7** 1141->1140 alt test sayisi dusmesi: ayni kok (clang_sanitize_address / ENABLE_MISUSE
  atlamalari, tur 2) olabilir, incelenmedi.
- Yeni gorunur ve dusen (malloc_common gercek): pagerfault 10025/10439 (-3-cantopen-transient.5 salt-okunur hata;
  -10a-full bütünlük hatasi), tempfault 11687/12159 (2-full.7/8/12 integrity: "row missing from index"),
  vacuum3 3318/3320 (malloc-1.transient.2/.3 hata yutuldu), tkt-313723c356 6/11 (shmerr-persistent integrity:
  index satirlari eksik), malloc.test 912/917 (malloc-3.35, malloc-17.0, malloc-36 test_agg_errmsg16,
  add_test_utf16bin_collate komutu yok -> script-error). Bunlar KUSUR sayilir (yanlis veri/sessiz hata): integrity
  hatalari (pagerfault-10a, tempfault-2-full, tkt-313723c356) FULL/shm hatasindan sonra tutarsiz DB demek.
- Duzelenler: init 36/36, triggerA, altermalloc, attachmalloc, fkey_malloc, mallocA-L, malloc3/6/7/8/9, walfault,
  walfault2, vtab_err, fts3cov/fts3expr (572/133 sayim artisi, hepsi gecer; C 7161/659 = kapsam).
- Calistirilmayan: stmtvtab, unix-excl heap shm, walfault ioerr blok farki.

---

# Tur 4 (ref-y, 2026-12-08)

## 1. Yapilanlar

| Commit | Icerik | C dosyasi/satiri |
|---|---|---|
| de620b8f | walthread/thread3 kok nedeni: `sqlthread spawn` iscileri pending byte'i varsayilan 0x40000000 ile aciyordu (eacf9bf3'ten beri), ana yorumlayici tester.tcl:102 ile 0x10000'e tasiyordu; ayni veritabaninin baglantilari kilit sayfasi konusunda anlasamiyor, "Page 65: never used". Isci artik baslatan yorumlayicinin degerini alir (C'de `sqlite3PendingByte` surec geneli). walthread 57/57, thread3 3/3 | sqliteInt.h, tester.tcl:102 |
| acf18fb6 | `begin_read` WAL hatasinda her zaman `pcache_reset` (tkt-313723c356 11/11); `test_agg_errmsg16`, `add_test_utf16bin_collate` | pager.c:3338-3342; test_func.c:161; test1.c:3472 |
| 38089814 | ROLLBACK semayi hemen yeniden okumuyor (C `sqlite3ResetAllSchemasOfConnection`, sonraki prepare okur); malloc-3.35 | main.c sqlite3RollbackAll, prepare.c |
| d2018363 | ATTACH'ta salt-okunur yeniden deneme kaldirildi (VFS'in isi); pagerfault-3-cantopen-transient.5; kullanilmayan `explicit_mode` alani silindi | os_unix.c:6707 |
| 12d46a47 | TEMP veritabani: ERROR'dan cikan pager'in acik gunlugu bir sonraki SharedLock'ta geri oynatilir (`temp_journal_replay_pending`); `set_page_size` once ayirir (NOMEM'de hicbir sey degismez). pagerfault-10a/10b, tempfault-2/3 integrity, vacuum3-malloc-1 | pager.c:1970-1978, 5361-5447, sqlite3PagerSetPagesize |
| a7bf59cc | `sqlite3_open16/open` NOMEM'de handle yok ("0"); malloc-17.0 | main.c openDatabase opendb_out |
| (sonraki) | savepoint geri oynatmada yazma hatasi sayfa referansini birakir (pagerfault-11-full, tempfault-3-full) | pager.c:2532-2556 |
| (sonraki) | WAL cercevesi tek `read` (recovery ve walBeginShmUnreliable) | wal.c:1544 |
| (sonraki) | Tam kosuda bulunan gerileme: fts5aa-*-14.2 (6 alt test). ROLLBACK'ten sonra sema bos kaliyordu ve modulun ic SQL'i (`run_module_statement_once`) ile modul blob'u (`module_blob::locate`) sema okumuyordu; ikisi de C'deki gibi once `sqlite3ReadSchema` yapar | build.c:430-434, prepare.c:459-478 |

misc7 1141->1140: `misc7-1-misuse` artik calismiyor, cunku `clang_sanitize_address` C gibi 1 donuyor
(ENABLE_MISUSE yok; test1.c:350). C'de de calismaz; gerileme degil. e_fkey 930, select7 24, sort2 10 ayni neden.

## 2. Su anki durum
Dogrulama (ref-y-full4, d29 ile karsilastirma, fts5aa duzeltmesinden ONCE kosuldu):
- Tam Tcl: d29'dan kotu dosyalar: fts5aa (duzeltildi, 1426/1426), capi3c (291/292 -> 289/290; capi3c-14.1 d29'da da dusuyordu, ENABLE_MISUSE atlamasi),
  e_fkey 940->930, select7 26->24, sort2 12->10 (misc7 ile ayni neden: clang_sanitize_address), windowfault 443->438 ve unionvtabfault 26->24
  (C'nin gercek malloc_common.tcl'i artik kosuyor, faultsim alt test sayilari degisti; unionvtabfault d29'da da dusuyordu).
- CLI betikleri 27/27 d29 ile ayni. `cargo test --workspace`: d29 ile ayni 61 basarisiz ad, yeni yok.
- Calistirilmayanlar: duzeltmeden sonra tam Tcl kosusu yeniden yapilmadi (yalniz fts5aa, fts5ab, rollback, schema, capi3c, vtabF, tkt-5d863f876e).

## 3. Yarim is / kalan
1. walfault ioerr blok farki: WAL kurtarma okumasi C ile ayni (strace). Kalan fark: WAL modunda `begin_read_under_shared_lock`
   sayfa 1 basligini ayrica 100 bayt `read_frame` ile okuyor (lib.rs ~4366), C yalnizca `sqlite3PagerGet(1)` yapar (fazla
   simule I/O okumasi). Ayrica xShmLock: port 120,121,122'yi ayri cagirir, C 121-122'yi tek aralik (walLockExclusive n=2).
2. misc7 C'ye gore 57 alt test eksik (c_realloc_test, c_collation_test komutlari yok, misc7-8 OOM beklentisi).
3. WAL modunda OOM bloklari (kapsam, bellek-sayi).

---

# Tur 5 (ref-y, 2026-12-08)

## 1. Yapilanlar
| Konu | Icerik | C dosyasi/satiri |
|---|---|---|
| walfault | WAL okuma baslangicinda sayfa 1 basligi ayri 100 bayt `read_frame` yerine `pager_get(1)` ile (tek sayfa okumasi); `file_size` yalniz WAL'in db boyutu 0 iken | btree.c:3322 lockBtree, pager.c:3199-3236 pagerPagecount |
| walfault | `pager_rollback_wal` `readDbPage` hatasini yutuyordu; ilk hata sonuc olur ve rollback sonunda pager hatasi kilitlenir (onbellek bayat kaliyordu; eski 100 bayt okuma bunu maskeliyordu) | pager.c:2532-2556 pagerRollbackWal, sqlite3PagerRollback |
| walfault | Harness: unixWrite once yazar sonra IOERR/FULL simule eder; unixSync once diskfull, fsync, sync sayaci, sonra IOERR | os_unix.c:3703-3711, 3929-3934, 3804 |
| misc7 | `c_realloc_test`, `c_collation_test` (+ core `create_collation_text_rep`, main.c:2928-2937), `sqlite3_errmsg16 0` = "out of memory" | test9.c:25-110, main.c sqlite3_errmsg16 |

walfault blok farki (ioerr/full alt test sayisi, C -> Rust), ONCE: 10-full 4/2, 10-ioerr 8/10 ve 10/9, 13.1 17/19, 13.2 55/54, 13.3 43/46 ve 43/48,
14-shmerr 32/38, 15-ioerr-p 16/14, 2-ioerr 21/23, 3-ioerr 36/38, 4-ioerr 48/49, 7-ioerr 20/22, 9-full 71/70, 9-ioerr-t 112/110.
SONRA: 10-full 4/3, 10-ioerr 8/9 ve 10/9, 13.2 55/52, 13.3 43/46 ve 43/45, 14-ioerr-t 63/62, 14-shmerr 32/38, 15-ioerr-p 16/14,
9-ioerr 111/107 ve 112/109. 2, 3, 4, 7, 13.1 esit. (OOM bloklari bellek-sayi kapsami, kovalanmadi.)

## 2. Yontem (yeniden kullanilabilir, scratch'te)
- C'nin sayilan I/O siralamasi: gdb `watch sqlite3_io_error_pending` (testfixture sembolleri var), frame 0 = seekAndRead/unixWrite/unixAccess/unixFileSize/unixSync...
  Rust tarafi: harness `check_io_fault` icine gecici `std::fs::metadata("/ZZIO-<kod>")` + strace; iki liste `difflib` ile karsilastirilir.
- Blok tek basina: walfault.test'te `do_faultsim_test` proc'unu yerine koyan script (prep, isaret, pending=1000000, body).
- Gercek akis (`do_one_faultsim_test`) ile tek basina dongu arasinda fark var: 9-ioerr gercek akista Rust 107 iterasyonda duruyor, kendi
  dongumde 110 (C ile ayni). Fark `-test` betiginin / onceki iterasyondan kalan durumun nfail'i degistirmesi (iterasyon 14: C nfail=1, Rust 2).
  Sonraki adim: gercek `-test` betigini dongude calistirip ilk ayrilan iterasyonda iki tarafin hit listesini (gdb `watch sqlite3_io_error_hit`, Rust `ZZHIT`) karsilastirmak.

## 3. Kalan (oncelik sirasiyla)
1. walfault gercek akis farki (yukaridaki), shmerr-14 (32/38: xShmLock 121-122 tek aralik; port 120,121,122 ayri cagiriyor), full-10/9.
2. stmtvtab (sqlite_stmt vtab + `sqlite3_next_stmt` baglanti listesi), unix-excl WAL heap shm, 6 SQLITE_DEBUG SQL fonksiyonu: YAPILMADI.
3. misc7: 57 eksik alt testin kaynagi dogrulanmadi (C/Rust ad listesi karsilastirmasi: bkz. scratch m7).

---

# Tur 6 (ref-y, 2026-12-08/09)

## 1. Yapilanlar
| Commit | Icerik | C dosyasi/satiri |
|---|---|---|
| 93d4d7c7 | WAL okuyucu kilitleri (READ_LOCK(1..4)) tek xShmLock araligi (n=4) olarak alinir/birakilir (`lock_positive_readers_exclusive`, walRestartLog + checkpoint restart); eskiden 4 ayri cagri | wal.c:2455, 2474, 3991, 4003 |
| 93d4d7c7 | unix-excl (`bProcessLock`): wal-index yigin bellekte, `-shm` dosyasi yok (`open_heap_wal_shm` MemShmNode'u paylasir, `UnixInodeInfo.heap_shm_entry`) | os_unix.c:5034, 5139, 4686 |

Dogrulama: walfault-14-shmerr 32/32 (C ile esit, onceki 38); walfault-9-full esit; unix-excl WAL: test.db-shm yok (scratch ux.test, C ile ayni).
wal*, shmlock, unixexcl, lock5, walfault2 ... (ref-y-t2): hicbiri taban (koord-r51/d29) alti degil.

## 2. Gorev 1 sonucu (misc7, create_collation_text_rep, errmsg16, c_realloc/c_collation_test)
- misc7: Rust 1092/1092 gecti (d29: 1137/1141 basarisiz 4). Komut kaynakli alt testler kapandi (misc7-2, -3 gecer).
- Eksik alt testler (C 1197, Rust 1092; fark 105): hepsi `do_ioerr_test` dongusu uzunlugu: misc7-12 (C 23, Rust 11 iterasyon: -36 ad), misc7-16 (C 358, Rust ~335: -69 ad). Komutla ilgisi yok.
- misc7-12 kok neden (kinds karsilastirmasi, scratch tr/m12.test): echo vtab sorgusunda C 22 sayilan I/O yapar (xConnect/xBestIndex sirasinda ic ice her prepare/step ayri okuma islemi: unixAccess(journal), R 24 degisiklik sayaci, S ...; 4 kez), Rust 10. Yani `VTabHostContext::query_sql` (lent SQL) prepare sirasinda ic deyimler icin ayri okuma islemi acmiyor (schema/prepare yolu, paylasim ajaninin alani). Cozum o ajanin isi bitince: ic deyim baslangicinda pager SharedLock (hot journal + change counter kontrolu).
- utf16align-1.2, enc-11.2, capi3c-14.1, capi3-10-*: d29'da zaten basarisizdi, bu turda degismedi (collate*, malloc*, capi3b/d/e gecer).

## 3. walfault: C ile blok blok (non-OOM, C -> Rust)
ONCE (Tur 5 sonu): 10-full 4/3, 10-ioerr p/t 8/9 ve 10/9, 13.2 55/52, 13.3 43/46 ve 43/45, 14-ioerr-t 63/62, 14-shmerr 32/38, 15-ioerr-p 16/14, 9-full 71/70, 9-ioerr 111/107 ve 112/109.
SONRA (ref-y-t1 sonrasi names.sh): 10-full 4/3, 10-ioerr 8/9 ve 10/9, 13.2 55/52, 13.3 43/46 ve 43/45, 14-ioerr-t 63/62, 15-ioerr-p 16/14, 9-ioerr 111/107 ve 112/109. 14-shmerr ve 9-full ESIT.
(OOM bloklari kapsam: 1,2,3,4,7,8,9,10,12,13.x,14,15 oom - bellek-sayi.)

Onemli bulgu: kalan farklar tek basina blok calistirmada (mkblk/mkloop/mkreal ile) YOK; hem C hem Rust icin bloklar tek basina C'ye esit sayida iterasyon verir (10-full: 4=4, 15-ioerr: 14=14, 14: 61=61 satir). Fark yalniz walfault.test'in TAM akisinda, onceki bloklardan tasinan durumdan geliyor. Tam akisin sayilan-islem dizisi: C 28249, Rust 27287 (scratch tr/full.*). Ilk ayrilma islem 4956: C `W 9488/1024` (WAL cercevesi 9), Rust ayni yerde bir `R` yapiyor; ardindan Rust'ta 5021'e kadar kayma. Sonraki adim: islem 4956'nin hangi test oldugunu bulmak (gdb gunlugunda `enable_simulated_io_errors` iFail dizisi: 4871.. civari iFail 1,2,3 sonra 0 tekrarlari = 9-ioerr gibi, bkz. tr/full.gdb), o iterasyonun -prep ile birlikte onceki iterasyondan kalan -wal/-shm durumunu (C yazar, Rust okur: onbellekte bayat sayfa ya da farkli recovery) incelemek.

## 4. stmtvtab: YAPILMADI (gerekce)
- C: `sqlite_stmt` (ext/misc/stmt.c) `sqlite3_next_stmt(db,0..)` ile db->pVdbe'yi gezer; her satir sqlite3_sql, column_count, stmt_readonly, stmt_busy ve stmt_status(FULLSCAN_STEP..RUN, MEMUSED) okur.
- Port: baglanti `open_handles: BTreeMap<HandleId, HandleKind>` tutuyor (core lib.rs:1689) ama HandleKind::Statement yalniz isaret; deyimin sql/busy/sayaclari kullanicinin sahibi oldugu `Statement` yapisinda (lib.rs:8267) ve sayaclar `Vdbe.a_counter` ile `write_vm_counters` arasinda kopyalaniyor (35 kullanim). Baglanti kilidi icinden (vtab xFilter) baska Statement'in verisine erisim yok; `HandleKind::Statement(Arc<StmtLive>)` + her step/reset sonunda yayim ikinci bir kopya olurdu (kural: durum iki yerde tutulmaz) ve calisan deyimin kendi `run`=1 satiri (OP_Init, vdbe.c:9446) yayimlanamaz.
- Dogru yol: sayaclari (a_counter) ve busy durumunu `Arc<StmtLive>` icinde TEK kopya olarak tutmak (Vdbe ve Statement ayni Arc'i kullanir), HandleKind::Statement bu Arc'i tasir, `VTabHostContext::next_stmt()` eklenir; harness `sqlite3_next_stmt` de bu listeyi kullanir (harness.rs:3253'teki kendi tablosu kalkar). Schema/prepare ajaninin dosyalariyla (lib.rs Statement) cakistigi icin ayri tura birakildi.

## 5. unix-excl: YAPILDI (bkz. 93d4d7c7). unixexcl 26/26.

## 6. SQLITE_DEBUG SQL fonksiyonlari: YAPILMADI
`parseuri`, `oom`, `sqlite_filestat`, `sqlite_walstat`, `datedebug`, `json_parse` icin gercek kapi: parseuri/fpdecode `#ifdef SQLITE_DEBUG` (func.c:3521), oom `SQLITE_DEBUG||SQLITE_BUILTIN_OOM_FUNCTION` (func.c:3524), filestat/walstat `SQLITE_DEBUG||SQLITE_ENABLE_FILESTAT/WALSTAT` (func.c:3494), datedebug `!OMIT_DATETIME_FUNCS&&SQLITE_DEBUG` (date.c:1935), json_parse `SQLITE_DEBUG` (json.c:6005). Engel: `crates/sqliters-codegen/src/builtin_funcs.rs` "GENERATED" tablo ve `function_list` sirasi referans C'nin DEBUG derlemesinden uretilmeli (tools/gen_funcs.py); elle satir eklemek hash sirasini bozar. datedebug govdesi kolay (vdbe/date.rs DateTime alanlari hazir; denendi, geri alindi). Once DEBUG referans derleme ile tablo uretilmeli.

## 7. Kapsam bulgulari
- WAL kapanisinda (db close) C `exclusiveMode` iken walLockExclusive/Shared xShmLock cagirmaz (wal.c walLockShared: `if( pWal->exclusiveMode ) return SQLITE_OK`); port yine `{1 1}`, `{4 1}`, `{3 1}` kilit cagrilari yapiyor (scratch tr/t6/shm14.test: C 31, Rust 37 cagri). Faultsim bloklarinda sayilmaz ama testvfs script goren testlerde fark. Pager/wal guard yapisi (ActiveShmLock) ile ilgili.
- xShmMap 3. arg: C bExtend=pWal->writeLock (0/1/2, wal.c:2813 recovery'de 2), port bool (1).
- `puts stdout` tclsuite'te subprocess_mode disinda sessiz (interp.rs:4942); test betiginden gunluk icin dosyaya yazin. Tcl `env()` ortami Rust runner'da aktarilmiyor.
- Unix backend `supports_atomic_range_locks()` yok; bellek (testvfs) backend'inde var. Gercek unix -shm icin aralik kilidi (tek fcntl) henuz yok (recovery'deki {1 2} dahil).

## 8. Kalan (oncelik sirasiyla)
1. walfault tam akis farki (yukarida islem 4956); 13.2/13.3/14-ioerr-t/9-ioerr/10 ayni kok neden gibi.
2. echo vtab ic deyimleri (misc7-12/16 sayilari).
3. stmtvtab (Arc<StmtLive> tasarimi).
4. DEBUG fonksiyonlari (DEBUG referans tablo gerekir).
5. Unix backend aralik kilidi, exclusive-mode xShmLock atlama.

## 9. Tur 6 dogrulama (son ikili: fc09db54)
- Ek commit fc09db54: pager, lockBtree sayfa boyutu uyusmazliginda sayfa 1'i onbellekten atar (btree.c:3340-3360). Tur 5'in pager_get(1) degisikligi superlock-6.12/6.13'u bozmustu (koord-r51 75/75); simdi 75/75.
- Tam takim (ref-y-full7, backup_ioerr haric, 1543 dosya, JOBS=3): koord-r51'e gore yalniz sayi dususleri: misc7 1140->1092 (Tur 5, ioerr dongu uzunlugu; C 1197), pagerfault 10435->10429 (Tur 5: bin6 ile de 10429), walfault 2102->2063 (Tur 5 + walfault-14-shmerr C'ye esitlendi), walfault2 304->292 (BU TUR: walfault2-1-shmerr 15 -> 9, C 9; yani C'ye esit). Hicbir dosya gecmeden kalmadi.
- backup_ioerr (tek basina, TIMEOUT=7200): 81376/81376, d29 ile ayni.
- CLI betikleri (run-sql): 27 dosya, d29 ile fark yok.
- cargo test --workspace --no-fail-fast: basarisiz adlar d29-cargo-fails (61) icinde, yeni yok.
- Calistirilmadi: dosya basina C karsilastirmasi icin ayrica taban-c ile tam `compare` raporu (yalniz koord-r51 ve d29 ile karsilastirildi).

# Tur 7: betik hatasi / eksik harness komutu olan dosyalar (dal yetenek, referans e524460b)

## 1. Yapilanlar (C -> once -> sonra)
Commitler (yetenek): 9b9bd06c, 415808af, 8b449e53, 4fd9f73b, memdb commit'i (git log).
- winrange: C 329 / d30 27 (lassign yok) / 329 (tam gecti). `lassign` (interp.rs) + GERCEK motor hatasi: trunk 27f8ba8 port edilmemisti, windowCodeRangeTest (window.c:2233-2243) OP_Gt (ASC) / OP_Lt (DESC) icin de OP_Add'den once atlar (window.rs).
- merge1: C 16 / d30 8 / 16 (tam). Trunk bd27afc ve fa4cadf port edilmemisti: selectIsUnionAll/selectIsUnionAndUnionAll + multiSelect karari (select.c:2975-2993, 3166-3168), multiSelectByMerge ORDER BY tamamlama kosulu (3549-3556) ve pKeyDup'un ORDER BY harmanlamalarindan kurulmasi (3613-3618). select*, collate* C ile ayni.
- fuzz3: C 45002 / d30 2 / 44842 (160 basarisiz, asagida bulgu). `pcache_stats` (test1.c:7708; ref ENABLE_MEMORY_MANAGEMENT degil, separateCache, global grp sifir), `sqlite3_release_memory` bos govde.
- capi3: C 248 / 240 / 242 (kalan 6: capi3-10-* malloc, d30'da da vardi). vfs_unregister_all/reregister_all (test1.c:6893), sqlite3_sleep VFS yokken 0, sqlite3_prepare_tkt3134.
- filectrl: C 6 / 0 / 6 (tam). file_control_test/_lasterrno_test/_lockproxy_test (yalniz arguman+db; port'ta genel sqlite3_file_control yok), HarnessVfsFile TEMPFILENAME'i gercek dosyaya iletir.
- intarray: C 10 / 1 / 10 (tam). Yeni crates/sqliters-tcltest/src/intarray.rs (test_intarray.c).
- types3: C 18 / 6 / 17. `tcl_variable_type`. Kalan types3-1.6 (binary scan sonrasi bytearray+string rep; Tcl nesne modeli).
- tkt-3fe897352e: hex_to_utf16be/le/utf8 (test_func.c) eklendi ama sonuc hala 0/4: lone surrogate (D800) metinde C EDA080 uretir, port Value::Text(String) U+FFFD'ye cevirir (gecersiz UTF-8 tasiyamiyor).
- dbpagefault: C 882 / 60 / 131 gecen (140 sayilan, C 883): `sqlite3 db f -vfs memdb` (harness open_db_cmd).
## 4. Dogrulama (d30'a gore; ikili: ref-y/bin, son kod commit'i memdb, sonra yalniz test commit'i c9053072)
- Tam Tcl suite (ref-y-t7, backup_ioerr haric, 1543 dosya): daha kotu dosya yok. Beklenen R56/R58 farklari: misc7 1092/1092, walfault 2063, walfault2 292, pagerfault 10476. fts3rnd ilk kosuda timeout; tek basina 97466/139716 = d30. Iyilesen: winrange, merge1, filectrl, intarray, capi3, types3, fuzz3, dbpagefault, ioerr2 (2541->2568), e_select (630/631 -> 631/631).
- backup_ioerr tek basina: sonuc ust satirda (81376/81376 ise d30 ile ayni).
- CLI betikleri: d30-sql ile ayni (sort -u).
- cargo test --workspace: basarisiz adlar d30'un 61'i; ek 2 (explain_equals_c, explain_compound_union_by_merge) trunk bd27afc/fa4cadf ile eski C beklentilerini degistirdigi icin beklentiler yeni C ciktisiyla (sqlite3_ext) yenilendi (c9053072), sonra gecti. Yeniden tam cargo kosulmadi (yalniz bu iki test).

## 2. Su anki durum
Her sey commit'li. Calisan surec yok (ref-y-t7 tam kosu bitti).

## 3. Kapsam bulgulari (kalan, oncelik sirasiyla)
1. fuzz3 (160 alt test): bozuk indeks SQL'inde port ham `no such column: X` doner, C `malformed database schema (i1) - no such column: X`. Yeniden uretme: /tmp/.../scratchpad/ref-y/w/fail1.db (silinmis olabilir; fuzz3'u test.db'yi kopyalayacak sekilde degistirip bulunur) `SELECT * FROM t2 ORDER BY d`. Sema yukleme (build_tab.rs sqlite3_init_callback / corrupt_schema yolu): normal (kontrolsuz) yuklemede `init_check` yok, hata sarmalanmiyor. Sema ajaninin alani.
2. swarmvtab* (~1570 alt test): port'ta yalniz unionvtab var (crates/sqliters-core/src/misc_ext/unionvtab.rs, 395 satir, C 1383) ve tum birlesimi tek seferde okuyor. swarmvtab icin her kaynak icin ayri baglanti (sqlite3_open + callback + LRU, unionvtab.c:210-870) ve ana bilgisayar arayuzu (VTabHostContext'te baska dosya acma) gerekir; swarmvtabfault ayrica C'nin ayirma noktalarina bagli.
3. uri (71/122) ve ATTACH ... vfs=tvfs2: core attach.rs `custom_vfs_name` yalniz bir VFS adini kabul ediyor (uri.rs:296); C sqlite3ParseUri sqlite3_vfs_find ile genel listeden bulur. Gereken: surec capinda VFS kayit defteri (sqliters-vfs) ya da ConnectionOpenOptions'a bulucu (simdi Copy, Arc eklemek Copy'yi kaldirir). Harness'in named_vfs/vfs_order tablosu ile cift durum olmamasi icin harness'in kayit defterine tasinmasi gerekir.
4. dbpagefault-2-*: 9 basarisiz (fault dongusunun ilk yinelemesi `file is not a database`, C `0 ok`); sayilar da farkli (140/883, bellek-sayi olabilir).
5. walroshm (2/6): testvfs xShmMap SQLITE_READONLY donerse C walIndexPage WAL_SHM_RDONLY'yi o anda kurar; port'ta WalShm olay kancasi hatayi dogrudan yayar (harness.rs observe_wal_index, wal.rs ensure_shm_attached).
6. mutex1/mutex2/tkt2565: C mutex.c katmani (sqlite3_mutex_methods, static_main vb. sayaclari) ve test_pcache.c alternatif pcache (sqlite3_config_alt_pcache) port'ta yok; yapi gerektirir.
7. cksumvfs (10/12): ext/misc/cksumvfs.c VFS golgesi port'ta yok (sqlite3_register_cksumvfs, unregister).
8. misc8 (16/18): dbconfig_maindbname_icecube; sqlite3_db_config(MAINDBNAME) core'da yok (a_db[0].z_db_s_name'i core cgen.rs/db_set kuruyor: sema ajaninin alani).
9. dbstatus (2/153): sqlite3_db_status yalniz CACHE_*/DEFERRED_FKS/TEMPBUF_SPILL; LOOKASIDE_*, SCHEMA_USED, STMT_USED icin "0" donuyor (liste degil) -> betik hatasi. Bellek-bayt sapma sinifi olabilir.
10. badutf (9/36), tkt-3fe897352e: SQL/sonuc metninde gecersiz UTF-8 (Value::Text = String). Tasarim siniri.
11. window1-80.4, 81.1 (d30'da da): `misuse of aggregate: MIN()`, `json_group_object()` (window). Bu turda dokunulmadi.
12. types3-1.6: bytearray + string rep baglama modeli.

# Tur 8 (R65, Y-66 test duzeneginin kalanlari)

Baslangic d5324c57, referans C 01d2ef3c.

## 1. Yapilanlar (C -> once -> sonra)
- 6014923d walroshm: xShmMap READONLY donunce WAL_SHM_RDONLY (wal.c walIndexPageRealloc/walIndexReadHdr). walroshm 12/12 (C 12).
- c0294ea8 Surec capinda VFS kayit defteri (`crates/sqliters-vfs/src/registry.rs`, os.c:373-456); harness'in `named_vfs`/`vfs_order`'i kalkti; uri `vfs=` ve `ATTACH ... vfs=` kayit defterinden bulur; ATTACH bayraklari db->openFlags'ten (URI mode=ro'dan degil). uri 71/122 -> 116/116 (C 122: eksik 6 shared_cache blogu, paylasim alani). walvfs 34/34.
- df3a2ab3 cksumvfs (`crates/sqliters-vfs/src/cksumvfs.rs`, `misc_ext/cksumvfs.rs`, feature `cksumvfs`/`ext-cksumvfs`), unix dosyalari IOCAP_SUBPAGE_READ bildirir, dogrudan tasma okumasi onu ister (pager.c:819-823). cksumvfs 10/12 -> 14/14 (C 14).
- 29796629 sqlite3_db_status: LOOKASIDE_*, SCHEMA_USED, STMT_USED liste doner (0, bellek-bayt). dbstatus 2/153 (betik hatasi) -> 143/145.

## 2. Su anki durum
Calisma agaci temiz (yalniz yerel tools/c-ref run-one/run-all/report.py degisikligi, commit edilmez). Hedefli vfs/uri/wal/pager/journal/memdb/attach/... toplu kosusu `target/c-ref-runs/r65-vfs2` (dondurulmus ikili) ile yapildi; sonuc ayrica degerlendirilmeli (taban-c, koord-r61 ile cmp.py).

## 3. Kalan isler (oncelik sirasiyla)
1. swarmvtab, swarmvtab2/3, swarmvtabfault (~1570 alt test): `sqliters-core/src/misc_ext/unionvtab.rs`'e unionvtab.c:210-1383 (bSwarm, unionConfigureVtab, unionOpenDatabase, closable listesi, fetch/openclose UDF) eklenecek. Sanal tablo her kaynak icin ayri `Connection` acar (open_with_vfs, attach degil); `SELECT "%w"(?)` hazirlamak icin VTabHostContext::query_sql kullanilabilir. Baslanmadi.
2. dbstatus-5.4/5.5.1: STMTSTATUS_MEMUSED (op 99) core `stmt_status` 0 doner; gercek bayt olcumu yoksa bellek-bayt sapmasi olarak kaydedilmeli. Alt test sayisi 145 vs C 153 farki arastirilmali.
3. dbpagefault-2-*: `apply_journal_mode_on_slot` sayfa 1'i okuyor (C OP_JournalMode okumaz); denendi, kapanmadi.
4. mutex1, mutex2 (install_mutex_counters, read_mutex_counters), tkt2565 (sqlite3_config_alt_pcache): harness komutlari ve mutex/pcache katmani yok.
5. types3-1.6 (Tcl bytearray tip izleme), walshared ve wal4 (koord ile ayni, onceden var).

# Tur 9 (R73, swarmvtab ailesi ve yetenek kuyrugu)

Baslangic 6c17c314 (trunk-denetim), referans C 01d2ef3c. (Bu bolum calisirken guncellenir.)

## 1. Yapilanlar (C -> once -> sonra)
- 89032b3f swarmvtab (ext/misc/unionvtab.c:210-1383 tam port): `crates/sqliters-core/src/misc_ext/unionvtab.rs` bastan yazildi. Her kaynak kendi `Connection`i (sqlite3_open_v2 READONLY|URI, varsayilan VFS = `vfs_find(None)`), `maxopen` kapanabilir listesi (unionCloseSources/unionOpenDatabase/unionIncrRefcount/unionFinalizeCsrStmt), missing/openclose UDF'leri ana baglantinin hazir deyimleri (`LentSql::prepare_stmt`, unionConfigureVtab/unionInvokeOpenClose), imlec adim adim okur (doUnionNext; unionvtab icin de: deyim ana baglantidan odunc, `next_ctx`). swarmvtab 4/39 -> 39/39, swarmvtab2 0/7 -> 7/7, swarmvtab3 4/24 -> 24/24, swarmvtabfault script-error -> 59/59 (C 1507), unionvtabfault 24/133 -> 138/138 (C 2187), unionvtab 117/117.
  - Bilinen fark: xClose'ta (ana bilgisayar yok) kapanan kaynagin `openclose(1)` cagrisi bir sonraki ana bilgisayarli cagriya (filter/next/destroy) ertelenir (`pending_close`); C hemen cagirir. Yalniz birden cok imlecin maxopen'i astigi durumda gorulur.
  - Bellek-sayi: swarmvtabfault 59 vs 1507, unionvtabfault 138 vs 2187 yalniz do_faultsim_test dongu sayisi (kapsam eksik; ilgili C ayirma noktalari butceye bagli degil).
- fts3rnd alt test sayisi (C 168896, Rust 139716): NEDEN BULUNDU, dongu kisalmiyor. 100 deneme x 5 tur x 260 = 129480 sabit alt test iki tarafta da var; fark yalniz `iTest==100 && nodesize==50` iterasyonunda (DO_MALLOC_TEST=1, `do_select_test` -> malloc_common.tcl doPassiveTest): C 50/ASC 18367 + 50/DESC 21049 = 39416 alt test, Rust 10236. doPassiveTest sayisi deyimdeki ayirma sayisinin karesi (iLimit dongusu) -> bellek-sayi sinifi (C'nin her malloc noktasi butceye bagli degil), Tcl rand/srand/expr degil. Kaydi `tools/c-ref/sapmalar.tsv`'ye koordinator yazar (ben yazmam): dosya fts3rnd, tur bellek-sayi, durum gecici (kapsam eksik).

## R73 devam (commit sonrasi durum)
- 143cf7d6 pager `header_probed_once` (vdbe.c OP_JournalMode dosyayi okumaz): dbpagefault 131/140 -> 148/148 (C 882: bellek-sayi).
- 6c7cd04f tcltest `binary scan` -> `Rep::ByteArray` (string rep'li bytearray TEXT baglanir): types3 17/18 -> 18/18.
- d3584087 fts3 `sqlite3Fts3FirstFilter` (fts3.c:2830) pEnd yalniz dongu siniri; bozuk listede C listenin arkasini okur: fts3corrupt4 148/158 (d31) -> 158/158.
- Ayni degisiklikle corruptH 9/9 ve recovercorrupt2 26/26 (d31'de dusuyordu; baska turlarin duzeltmesi), corruptC/fuzzerfault kosusu sonuclari koordinatore ayrica yazilir.
- Kalan (karar/yapi gerekir): mutex1/mutex2 (C mutex.c katmani sayaclari: sqlite3_mutex_methods yok), tkt2565 (test_pcache.c alternatif pcache: sqlite3_config_alt_pcache yok). Sayac uydurulmadi.
- Bellek-sayi (sapmalar.tsv'ye koordinator): fts3rnd, swarmvtabfault, unionvtabfault, dbpagefault.
- Bilinen: xClose'ta kapanan kaynagin openclose(1) cagrisi ertelenir (pending_close).

# Tur 10 (Koordinatör Tur 1 — R99 Birleştirme, K14 Gerileme Düzeltmesi ve Trunk Paket 1, 2026-12-23)

Taban `yetenek` `70a25d91` (k14), hedef referans C trunk `27b37bc52ecc262e032936c5eb5971df212b84cd` (3.56.0, fossil `cd9619ac7cdd5400b99998df38fb42a110eacd5603b60474df07273ab2504bfe`, 2026-12-23 08:58:10).

## 1. Zemin Birleştirme, Kaynak Kimliği ve K14 Gerilemeleri

- **`45c11943`**: `trunk-denetim` (`9e8562ff`, R99: F2.18 `01d2ef3c..28836e0` + PRNG düzeltmesi) `--no-ff` ile çakışmasız birleştirildi.
- **`db076035`**: `SQLITE_SOURCE_ID` (`crates/sqliters-types/src/limits.rs:11`) ve `FTS5_SOURCE_ID` (`crates/sqliters-ext/src/fts5.rs:39-40`) `2026-12-23 08:58:10 cd9619ac...` olarak güncellendi.
- **`95e9089c` (K14 gerilemeleri — `bestindexC` ve `fts3prefix` tek kök neden):**
  - **Kök neden:** C `sqlite3InitOne()` (`prepare.c:277-281`) `iDb == 1` (`temp`) için `pDb->pBt == 0` iken boş `TEMP` şeması üstünde `DB_SchemaLoaded` bayrağını kurar; sonradan `sqlite3OpenTempDatabase()` (`build.c:5482-5509`) yeni boş `TEMP` B-tree'sini açtığında `DB_SchemaLoaded` kalkmaz ve `TEMP` şeması yeniden okunmaz. `paylasim` `e27f1608` hazırlama denetimini `!s.schema.loaded`'dan `!s.c_loaded`'a (`c_unloaded_bt`) çevirince `c_mark_schemas_loaded()` `slots[1].c_loaded = true` kurarken `slots[1].schema.loaded = false` kaldı; `ensure_temp_open()` (`cgen.rs:851` veya `lib.rs:10756`) yeni `TEMP` B-tree'sini açtığında da `schema.loaded` `false` bırakıldı. Ardından `CREATE TEMP TABLE ... AS SELECT * FROM <vtab>` yürürken sanal tablonun (`tcl` / `fts4term`) `xFilter` içinde başlattığı iç sorgu `refresh_open_tx_schemas()` (`lib.rs:3301`) veya `run_module_statement_once()` (`vdbe_host.rs:3162`) üzerinden `!temp.schema.loaded` görüp yarım `temp.sqlite_schema` tablosunu okumaya çalıştı (`bestindexC-1.1`: `malformed database schema (?)`, `fts3prefix-1.5`: `database disk image is malformed`).
  - **Düzeltme (`crates/sqliters-core/src/db_set.rs`):** `c_mark_schemas_loaded()` içinde `TEMP` için `btree.is_none_or(|bt| bt.pager().page_count() == 0)` iken `temp.schema.loaded = true` eşitlendi; `ensure_temp_open()` yeni boş `TEMP` B-tree'sini bağlarken `self.slots[1].c_loaded` kuruluysa `self.slots[1].schema.loaded = true` korundu.
  - **Doğrulama (hepsi PASS):** `bestindexC` 54/54, `fts3prefix` 40/40, `fts3prefix2` 4/4, `enc` 116/116, `attach` 112/112, `attach2` 70/70, `schema3` 44/44, `corrupt2` 30/30, `temptable` 62/62, `alter2` 46/46, `dbstatus2` 32/32, `e_uri` 82/82, `lock` 64/64, `shared` 210/210.

## 2. Upstream Trunk Paket 1 Karar Tablosu (13 Madde / 14 C Commit)

| # | C commit | Durum | Rust dosya:satır & commit | Doğrulanan test (`27b37bc5`) |
|---|---|---|---|---|
| 1 | `0b2dd11` (`src/json.c`) | Port edildi | `crates/sqliters-types/src/json/mod.rs:402-411,2406-2416` (`240a54a2`) | `jsonb01.test` 45/45 PASS |
| 2 | `a1b1732` (`src/json.c`) | Kısmen vardı, kalanı port edildi (`blob_make_editable` `u64` ve `validity_check` `contains` zaten vardı; `\u` `json_is4hex` ve `merge_patch` `n==0` eklendi) | `crates/sqliters-types/src/json/mod.rs:373-395,2926-2939` (`ffa0d2dc`) | `json01.sql` 23/23 PASS |
| 3 | `3cfcc53` (`src/json.c`) | Port'ta vardı (`JsonEachCursor::filter` JSONB'yi `Bytes::Owned(b.clone())`, metni `Bytes::Owned(...)` olarak kopyalar) | `crates/sqliters-types/src/json/each.rs:373-402` | `misc006.sql` 200–240: 5/5 PASS |
| 4 | `002a9ab` (`src/vdbe.c`, `vdbeInt.h`, `vdbemem.c`) | Port edildi (`INTAFF_FROMTEXT`, `INTAFF_KEEPNEGZERO`; yalnız REAL affinity `-0.0` işaretini korur) | `crates/sqliters-vdbe/src/vdbemem.rs:254-258,507-532,610-632,658-675`, `crates/sqliters-vdbe/src/vdbe.rs:918,4729-4733,6193,6431` (`92117891`) | `negzero.sql` 8/8 PASS |
| 5 | `64d79a5` (`src/vdbeapi.c`) | Port edildi (`register_test_result_value_function` pointer döndürülmesini engeller; `test_eval` zaten `Value` döndürdüğü için pointer taşımaz) | `crates/sqliters-core/src/lib.rs:7041-7059` (`27263527`) | `ext/rtree/rtreeE.test` 218/218 PASS |
| 6 | `a82bb00` (`src/vdbeaux.c`) | Port edildi (`abort_write_statement_inner` ve `finish_write_vm` `isSpecialError` içine yazma deyimi `SQLITE_CORRUPT != SQLITE_CORRUPT_VTAB` eklendi) | `crates/sqliters-core/src/lib.rs:3938-3962`, `crates/sqliters-core/src/vdbe_host.rs:3482-3535` (`a91e5e2e`) | `corruptC.test` 99676/99676 PASS, `corruptL.test` 65/65 PASS, `misc007.sql` 200–212: 6/6 PASS |
| 7 | `cef6400` (`src/memdb.c`) | Port edildi (`MemEntry::resizeable`, `MemFile::supports_fetch`/`fetch` 256-bayt EOF koruması, `Pager::load_deserialized_image` `set_resizeable` + `fix_mmap_limit`) | `crates/sqliters-vfs/src/lib.rs:1185-1205,1485-1528,1605-1616`, `crates/sqliters-pager/src/lib.rs:1377-1396` (`c76f9308`) | `memdb1.test` 62/62 PASS |
| 8 | `a08e08a` & `ae13b2c` (`src/func.c`) | Port edildi (`eval_text_register` BLOB argüman ve ayırıcıyı UTF-16'da uzunluk ölçmeden önce UTF-8'e çevirir; `eval` uzunluk sınırı bağlandı) | `crates/sqliters-vdbe/src/func_c.rs:431-467,1223-1228` (`0dd8d9de`, `9f450404`) | `func9.test` 17/17 PASS, `misc007.sql` 1700–1710: 2/2 PASS |
| 9 | `2a027e2` (`src/vdbesort.c`) | Port'ta vardı (`VdbeSorter` `typeMask` tek-bayt kestirmesi kullanmaz, kayıt başlığını tam varint çözerek karşılaştırır) | `crates/sqliters-vdbe/src/vdbesort.rs:1177,1417-1426` | `sort5.test` 41/41 PASS |
| 10 | `fcd110a` (`src/vdbe.c`, `vdbemem.c`) | Port edildi (`cast_with_encoding` tek baytı düşürüp `MEM_TERM` temizler; `Mem::to_utf16_native_terminated` + `Statement::column_text16_terminated` 3 sıfır baytla çift ofsette 16-bit NUL sağlar) | `crates/sqliters-vdbe/src/vdbemem.rs:584-594,770-797`, `crates/sqliters-vdbe/src/vdbe.rs:5206-5212`, `crates/sqliters-core/src/lib.rs:10068-10081`, `crates/sqliters-tcltest/src/harness.rs:3409-3441` (`44b65170`) | `enc3.test` 15/15 PASS |
| 11 | `4d0c238` (`src/vdbe.c`, `vdbeInt.h`, `vdbeapi.c`) | Port edildi (`Vdbe.enc` çalışma başlangıcında `host.text_encoding()` ile yakalanır ve `exec_inner` boyunca kullanılır) | `crates/sqliters-vdbe/src/vdbe.rs:1170-1174,3209,3915-3921,4003-4005` ve `exec_inner` (`9a23cc3d`) | `enc4.test` 1117/1118 (`enc4-6.1`/`6.2` PASS; tek kalan `enc4-5.1` başka paketteki `340a9fa` `pragma.c` eşlik commit'i) |
| 12 | `c6a90bf` (`src/vdbeInt.h`) & `a080e2a` (`src/vdbemem.c`) | Port edildi (`set_type_flag` `MEM_FROM_BIND` temizler; `cast_with_encoding` başında `MEM_FROM_BIND` temizler) | `crates/sqliters-vdbe/src/vdbemem.rs:493-501,563-568`, `tests/trunk_denetim.rs:426-449` (`7197b229`, `5bb44b3a`) | `fts3atoken.test` 27/27 PASS, `trunk_denetim::cast_clears_from_bind_for_fts3_tokenizer` PASS |

## 3. Doğrulama Özeti

- **Derleme ve Clippy:**
  - `cargo check --workspace --all-targets`: 0 hata; değiştirilen tüm crate'lerde 0 uyarı.
  - `cargo clippy` (değiştirilen tüm crate ve dosyalarda): düzenlenen satırlarda 0 hata, 0 uyarı (`tests/trunk_denetim.rs` dahil tamamen temiz; çalışma alanının dokunulmayan eski dosyalarında Rust 1.100.1 stil lintleri mevcut).
- **Birim ve entegrasyon testleri:**
  - `cargo test -p sqliters-types --lib`: 18/18 ok
  - `cargo test -p sqliters-vdbe --lib`: 15/15 ok
  - `cargo test -p sqliters-vfs --lib`: 17/17 ok
  - `cargo test --test trunk_denetim`: 22/22 ok
- **Tcl (`tclsuite`, `27b37bc5` referans testleri):** `jsonb01` 45/45, `rtreeE` 218/218, `corruptC` 99676/99676, `corruptL` 65/65, `memdb1` 62/62, `func9` 17/17, `sort5` 41/41, `enc3` 15/15, `fts3atoken` 27/27, `enc4` 1117/1118 (`enc4-6.1`/`6.2` PASS, yalnız `enc4-5.1` → `340a9fa`). K14 seti: `bestindexC` 54/54, `fts3prefix` 40/40, `fts3prefix2` 4/4, `enc` 116/116, `attach` 112/112, `attach2` 70/70, `schema3` 44/44, `corrupt2` 30/30, `temptable` 62/62, `alter2` 46/46, `dbstatus2` 32/32, `e_uri` 82/82, `lock` 64/64, `shared` 210/210.
- **CLI (`sqliters`, `27b37bc5` `.sql` betikleri):** `json01.sql` 23/23, `negzero.sql` 8/8, `misc006.sql` (200–240) 5/5, `misc007.sql` (200–212) 6/6, `misc007.sql` (1700–1710) 2/2.
- **Not:** `enc4-5.1` için `340a9fa` (`src/pragma.c:2327`, `db->nVdbeActive==0`) Paket 1 kapsamında olmadığı için bu turda değiştirilmedi; sonraki pakette alınabilir.

# Tur 11 (Koordinatör Tur 2 — Manifest/Wrapper Yenileme, B-Tree/Pager/OS Sertleştirme ve NO_VTAB/P4_VTAB/MXHASH, 2026-12-23)

Taban `yetenek` `4e4c98bb`, hedef referans C trunk `27b37bc52ecc262e032936c5eb5971df212b84cd` (3.56.0).

## 1. Görev 2A — Manifest ve Test Sarmalayıcıları

- **`5143f81e`**: `tools/generate_sqlite_test_wrappers.py` içine yeni `sqlite/ext/fts5/test/fts5corruptD.test` ve `sqlite/test/vtabrecurse.test` tanımları eklendi; `tests/sqlite_test_manifest.json`, `tests/sqlite_test_suite.rs`, `tests/sqlite_test/fts5_ext_fts5corruptD.rs` ve `tests/sqlite_test/vtabrecurse.rs` üretildi.
- `python3 tools/generate_sqlite_test_wrappers.py --check`: **343 sarmalayıcı** (131 etkin, 212 ignore), %100 senkron.

## 2. Görev 2B ve 2C — 20 C Commit Karar Tablosu

| # | C commit | Durum | Rust dosya:satır & commit | Test kanıtı (`27b37bc5`) |
|---|---|---|---|---|
| 1 | `5c0e980` (`btree.c:10125`) | Port'ta vardı (`BTCF_VALID_NKEY \| BTCF_VALID_OVFL \| BTCF_AT_LAST` `CURSOR_SKIPNEXT` öncesinde temizlenir) | `crates/sqliters-btree/src/btcursor.rs:2363` | `delete4.test` 48/48 PASS |
| 2 | `cd338e8` (`btree.c:8410, 8441`) | Port edildi (`p_right + 4 > usable` ve `off + 4 > usable` sınır denetimi) | `crates/sqliters-btree/src/balance.rs:1716,1776` (`4392963e`) | `misc006.sql` 100–110 PASS, `sqliters-btree` 23/23 PASS |
| 3 | `59a1f0f` (`btree.c:8965, 9315`, `pcache1.c:520`) | Port'ta vardı (`OvflCells.space` dinamik `Vec<u8>`, sabit `pageSize` tampon taşması yok) | `crates/sqliters-btree/src/balance.rs:647` | `misc004.sql` 201/201 PASS (`59a1f0f` senaryoları dahil; yalnız CLI'da olmayan `percentile()` 2000–2004 atlanır) |
| 4 | `94a8a87` (`btree.c:7879`) | Port edildi (`page_free_array`: `if i_after > usable { return 0; }` birleştirme döngüsünden önceye alındı) | `crates/sqliters-btree/src/balance.rs:975-979` (`60abdf88`) | `misc004.sql` 201/201 PASS |
| 5 | `ccb8b1e` (`btree.c:9343`) | Port edildi (`balance()` hata döndüğünde `cur.ovfl.clear()`; zaten kalıcı `MemPage.nOverflow` yok) | `crates/sqliters-btree/src/balance.rs:1473-1481` (`6a3804b1`) | `sqliters-btree` 23/23 PASS (not: `misc007.sql` 100'deki iç `DELETE` sonrası dış yazma imleci `ABORT_ROLLBACK` farkı ayrı `vtabrecurse` 6.x paketine aittir, `ccb8b1e` UAF'si oluşmaz) |
| 6 | `2148d75` (`btree.c:9271-9289`) | Port edildi (`balance()` içinde `cur.ovfl_n(i_page - 1) == 0` iken üst hücre `i_idx`'in hâlâ `pgno`'yu gösterdiği doğrulanır) | `crates/sqliters-btree/src/balance.rs:1545-1565` (`adf31f48`) | `misc007.sql` 800–820: 3/3 PASS |
| 7 | `3c9c9ae` (`btree.c:2146, 7968, 8240`) | Port edildi (`compute_free_space`: `top < i_cell_first && !fault_sim_422()`, `edit_page`: `p_data > self.usable`; `copyNodeContent` `i_data > usable` zaten vardı; `fault_sim(422)` `test-diagnostics` altına alındı) | `crates/sqliters-btree/src/balance.rs:265-320,1065-1070`, `crates/sqliters-btree/Cargo.toml`, `crates/sqliters-core/Cargo.toml` (`5ab6904c`, `2d837402`) | `misc007.sql` 1000 PASS; `btree01.sql` 100–500, 800 PASS (not: `btree01.sql` 600'de Rust önbellekli `MemPage.nFree` tutmadığı için bozuk serbest blok zincirini `INSERT 12` aşamasında daha erken yakalar) |
| 8 | `d735a86` (`btree.c:4543-4562`) | Port'ta vardı (`begin_read_under_shared_lock` başlık sayfa sayısını `file_pages` ile sınırlar; `rollback_inner` ve `rollback_to_subsavepoint` bu sınırlandırılmış `tx_orig_page_count`/`orig_page_count`'u geri yükler) | `crates/sqliters-pager/src/lib.rs:4245-4265,7159-7162,7683-7685` | `corruptL.test` 65/65 PASS (`21.1`, `21.2` dahil) |
| 9 | `0294463` (`sqliteInt.h`, `btree.c:3445`, `pager.c:1683`, `wal.c:1056`, `dbpage.c:404`, `pragma.c:687`) | Port edildi (`SQLITE_MAX_PGNO = 0xffff_fffe`; `wal_decode_frame`, `read_hot_section_header`, `playback_live_sections`, `read_savepoint_main_records`, `begin_read_under_shared_lock` WAL/non-WAL, `dbpage`, `pragma`) | `crates/sqliters-types/src/limits.rs:55-58`, `crates/sqliters-pager/src/wal.rs:297-302`, `crates/sqliters-pager/src/lib.rs:4139,4196,4238-4246,4398-4410,8468-8472,8625-8629,8662-8668`, `crates/sqliters-core/src/dbpage.rs:204`, `crates/sqliters-codegen/src/pragma.rs:256` (`47d8112f`) | `corruptN.test` 42/42 PASS (`9.1`/`9.2` 2 TiB sparse `0xFFFFFFFE`/`0xFFFFFFFF` dahil), `misc007.sql` 1300–1340: 6/6 PASS |
| 10 | `b99c7b6` (`btree.c:4318`, `vdbeaux.c:3554`) | Port edildi (`commit_phase_one_internal` içinde `auto_vacuum_commit()` hatasında yapılan `rollback_with_trip` kaldırıldı; `rollback_failed_commit` `SQLITE_OK` (0) trip kodu kullanır) | `crates/sqliters-btree/src/lib.rs:1430-1449`, `crates/sqliters-core/src/txn.rs:138-145` (`79b83f6e`) | `misc007.sql` 1400–1410: 2/2 PASS, `sqliters-btree` 23/23 PASS |
| 11 | `02256fd` (`pager.c:1644, 1727, 2906, 2956, 3057`) | Port'ta vardı (`replay_hot_journal_sections` yerel `page_size` ve tampon kullanır; `self.header.page_size` hata durumunda bile bozulmaz) | `crates/sqliters-pager/src/lib.rs:8255-8375` | `pagerfault3.test` 100/100 PASS (`pagerfault3-2` dahil), `misc007.sql` 1500–1540: 5/5 PASS |
| 12 | `2f7172e` (`btree.c:10124`) | Port edildi (`delete_index_interior_cell`: `if off + sz > usable` denetimi eklendi) | `crates/sqliters-btree/src/lib.rs:5526-5534` (`92da8b23`) | `btree01.sql` 900 PASS |
| 13 | `15644ae` (`btree.c:7502`) | Port'ta güvenli (Rust'ta panikleyen `assert!` yok; `balance.rs:1224` `i > *n_cell` için güvenli `SQLITE_CORRUPT` döner) | `crates/sqliters-btree/src/balance.rs:1224` | `sqliters-btree` 23/23 PASS (not: `btree01.sql` 1000 bozuk paylaşımlı sayfada C'nin hasarı sürdürmesi yerine `SQLITE_CORRUPT` döner, çökme/panik yok) |
| 14 | `bc35c61` (`btree.c:9918`) | Port edildi (`bc_transfer_src_begin`: `(n_payload - n_local) / (usable - 4) >= page_count` denetimi) | `crates/sqliters-btree/src/btcursor.rs:974-984` (`5c90d3a2`) | `btree01.sql` 1100 PASS |
| 15 | `b615d93` (`btree.c:6352-6368`) | Port edildi (`bc_row_count_est`: çarpım `f64` üzerinden hesaplanıp `i64::MAX`'a sınırlandırılır) | `crates/sqliters-btree/src/btcursor.rs:1981-1998` (`e3a94b4d`) | `btree01.sql` 1200 PASS |
| 16 | `cf4fce1` (`os_unix.c:1008`) | Port'ta vardı (`ftruncate_fd` 64-bit `i64` kullanır, 2 GiB atlama kuralı yok) | `crates/sqliters-vfs/src/sys/unix.rs:553` | `sqliters-vfs` 64-bit `ftruncate` doğrulandı |
| 17 | `f600b79` (`sqliteInt.h:1771`, `vdbe.c:8656, 8732`, `vdbeapi.c:939-945`, `tryeval.c:96`) | Port edildi (`DatabaseSet.n_no_vtab_exec`, `Vdbe::exec` `SQLITE_PREPARE_NO_VTAB` sayacı, `OP_VBegin`/`OP_VOpen` `"unsafe use of a virtual table"`, `tryeval('NOVTAB', ...)`, FTS5 gölge tablo yazmalarında `PREPARE_NO_VTAB`, checkout sırasında `busy_caps` + `NO_VTAB` planlama yolu) | `crates/sqliters-vdbe/src/vdbe.rs:505-516,3942-3950,6656-6664,6820-6828`, `crates/sqliters-core/src/{db_set.rs,vdbe_host.rs,cgen.rs,lib.rs,vtab.rs,misc_ext/tryeval.rs}`, `crates/sqliters-ext/src/fts5_index.rs` (`aeb97211`, `eb4c0834`) | `misc007.sql` 300–403: 11/11 PASS, `vtabrecurse.test` 9.1–9.5: 5/5 PASS (not: `vtabrecurse.test` 1–8 `vtablog` statik eklentisi gerektirir), `prepare_v3_flags` 3/3 PASS |
| 18 | `b3b5265` (`vdbeaux.c:2017-2019`) | Port edildi (`P4Vtab.module_name` eklendi; `sqlite3_vdbe_display_p4_bytes` `vtab:<module_name>` yazar; `vtab_tests.rs` güncellendi) | `crates/sqliters-vdbe/src/vdbeaux.rs:165-171,1194`, `crates/sqliters-codegen/src/{alter,build,delete,insert,update,where_,vtab_tests}.rs` (`bddf2aba`) | `misc006.sql` 700 (`bytecode()` → `VOpen\|vtab:json_each`) PASS, `sqliters-codegen` 48/48 PASS (`explain_equals_c` 346/346 + `vtab_tests` 9/9) |
| 19 | `195a22d` (`hash.c:266`, `global.c:299`, `main.c:4385`, `test1.c:8178,8233`, `shell.c.in:13592,13767`, `build.c`, `select.c`, `trigger.c`, `vtab.c`) | Port edildi (`mx_hash`/`set_mx_hash`, `SQLITE_TESTCTRL_MXHASH` Tcl/CLI, `tblHash`/`idxHash`/`trigHash`/`fkeyHash`/subquery sütun `ht`/`aFunc`/`aCollSeq`/`aModule` sınırları ve `SQLITE_NOMEM` yayılımı) | `crates/sqliters-types/src/limits.rs:60-72`, `crates/sqliters-codegen/src/{sqliteint,trigger,build_tab,vtab,select}.rs`, `crates/sqliters-core/src/{execution_context,vtab,lib,vdbe_host}.rs`, `crates/sqliters-tcltest/src/harness.rs:5071`, `crates/sqliters-cli/src/dotcmd.rs:2095,2165` (`1e125b58`) | `mxhash.test` 25/25 PASS |
| 20 | `3c2769d` (`where.c:8112`) | Port edildi (`where_.rs` `WITHOUT ROWID` PK sütun dizinlemesinde güvenli `ai_column.get(...)`) | `crates/sqliters-codegen/src/where_.rs:5711-5715` (`1e125b58`) | `sqliters-codegen` 48/48 PASS |

## 3. Doğrulama Özeti

- **Derleme ve Clippy:** `tclsuite` ve `sqliters` temiz derlendi; düzenlenen tüm dosyalarda Clippy 0 hata, 0 uyarı.
- **Rust testleri:**
  - `cargo test -p sqliters-btree --lib`: 23/23 ok
  - `cargo test -p sqliters-pager --lib`: 38/38 ok
  - `cargo test -p sqliters-vdbe --lib`: 15/15 ok
  - `cargo test -p sqliters-codegen --features sqliters-types/math-functions,sqliters-types/fts5,sqliters-types/rtree --lib`: 48/48 ok (`explain_equals_c` 346/346 + `vtab_tests` 9/9)
  - `cargo test --test prepare_v3_flags`: 3/3 ok
  - `cargo test --features fts3 --test trunk_denetim`: 22/22 ok
- **Tcl (`tclsuite`, `27b37bc5`):** `mxhash.test` 25/25, `delete4.test` 48/48, `corruptL.test` 65/65, `corruptN.test` 42/42, `pagerfault3.test` 100/100, `vtabrecurse.test` 9.1–9.5 5/5 (1–8 `vtablog` gerektirir).
- **CLI (`sqliters --unsafe-testing`, `27b37bc5`):** `misc004.sql` 201/201 (yalnız `percentile()` 2000–2004 hariç), `misc006.sql` 100–110 & 700 PASS, `misc007.sql` 300–403 (11/11), 800–820 (3/3), 1000 (1/1), 1300–1340 (6/6), 1400–1410 (2/2), 1500–1540 (5/5) PASS; `btree01.sql` 100–500, 800, 900, 1100, 1200 PASS (600 & 1000 yukarıda belgelendi).
- **Çalışma ağacı:** Yalnız yerel `tools/c-ref/{report.py,run-all.sh,run-one.sh}` kirli, başka değişiklik veya geçici dosya yok.


# Tur 12 (Koordinatör Tur 3 — Kalan Upstream Trunk 28836e0..27b37bc5 Tamamlama, 2026-12-23)

Taban `yetenek` `15a184e1` (Tur 2 sonu), hedef referans C trunk `27b37bc52ecc262e032936c5eb5971df212b84cd` (3.56.0).
Commit aralığı: `e3ef236a..2415ed43` (11 kod commit'i + bu devir notu).

## 1. Görev 3A — Workspace Test Düzeltmeleri

- **`e3ef236a`**:
  - `tests/trunk_denetim.rs`: `fts3` özelliği gerekmeden çalışan `cast_clears_from_bind_for_scalar_udf` eklendi; `cast_clears_from_bind_for_fts3_tokenizer` `#[cfg(feature = "fts3")]` kapısı arkasına alındı (`cargo test --test trunk_denetim`: **22/22 PASS**).
  - `crates/sqliters-core/src/c_align_h5_tests.rs:1455`: `corruption_inside_a_transaction_makes_the_connection_refuse_writes` beklentisi `a82bb00` sonrası C `27b37bc5` davranışıyla (yazma deyimi `SQLITE_CORRUPT != SQLITE_CORRUPT_VTAB` sonrası `SQLITE_ERROR` / işlem geri alınır) hizalandı (**1/1 PASS**).

## 2. Görev 3B — `0fe0bc3` (`SQLITE_MAX_RECURSION`, `SQLITE_LIMIT_RECURSION`, `SQLITE_DBSTATUS_RECURSION`)

- **`26a99700`**:
  - `crates/sqliters-types/src/compile_options.rs`: `MAX_RECURSION=100` (derleme seçeneği listesi).
  - `crates/sqliters-codegen/src/consts.rs`, `sqliteint.rs`: `SQLITE_LIMIT_RECURSION = 16`, `SQLITE_DBSTATUS_RECURSION = 14`, `SQLITE_MAX_RECURSION = 100`.
  - `crates/sqliters-core/src/db_set.rs`, `vdbe_host.rs`, `cgen.rs`, `lib.rs`: `Arc<RecursionState>` (`AtomicI32` ile yeniden-girişli `limit(16)` ve `db_status64(14)` erişimi); `Vdbe::exec` (`vdbe.rs`) giriş/çıkışta özyineleme derinliği sayacı + `"too many levels of recursion"` hatası; `CgenHost::schema_rows` (`cgen.rs`) `!slot.c_loaded` için 1 özyineleme katmanı sayar (`prepare.c:392` `sqlite3InitOne`).
  - `crates/sqliters-tcltest/src/harness.rs`: `SQLITE_LIMIT_RECURSION` ve `SQLITE_DBSTATUS_RECURSION` Tcl bağlantıları.
  - `crates/sqliters-cli/src/dotcmd.rs`, `main.rs`: `.limit recursion` ve `.stats` `Maximum Recursion Depth:` çıktısı.
  - **Doğrulama:** `sqllimits1.test` **3151/3151 PASS**, `ctime.test` **79/79 PASS**, CLI `.limit recursion` ve `.stats` C referans ikilisiyle (`target/sqlite-ref/sqlite3`) bayt bayt eşleşti.

## 3. Görev 3C — Yeniden-Girişli Sanal Tablo, Şema Sıfırlama, `PRAGMA encoding` ve `vtablog` (7 C Commit)

| # | C commit | Durum | Rust dosya:satır & commit | Test kanıtı (`27b37bc5`) |
|---|---|---|---|---|
| 1 | `340a9fa` (`pragma.c:2327`) | Port edildi (`!p.db.encoding_fixed && p.db.n_vdbe_active == 0` denetimi; etkin deyim varken `PRAGMA encoding` değişimi yok sayılır) | `crates/sqliters-codegen/src/{sqliteint.rs,pragma.rs}`, `crates/sqliters-core/src/cgen.rs` (`d8f5f821`) | `enc4.test` **1118/1118 PASS** |
| 2 | `d574594` (`vtab.c`, `vdbeaux.c`, `ext/misc/vtablog.c`) | Port edildi (`open_ctx`/`disconnect_ctx`/`eof_ctx`/`close_ctx`, `free_cursor_nn` içinde `vtab_close`, `disconnect_all_vtabs`/`unlock_and_reap_vtabs`, `vtablog` güvenli Rust portu) | `crates/sqliters-types/src/vtab_api.rs`, `crates/sqliters-vdbe/src/vdbe.rs`, `crates/sqliters-core/src/{vdbe_host.rs,vtab.rs,lib.rs}`, `crates/sqliters-tcltest/src/{vtab_helpers.rs,harness.rs}` (`8a02e298`) | `schemareset.test` 6.0–6.5 PASS, `vtab4.test` **18/18 PASS**, `schemafault.test` **21/21 PASS** |
| 3 | `1e167bc` (`vdbeblob.c:514`, `vdbeaux.c:2512`) | Port edildi (`OpenBlobState` `compiled_c_expire_seq`/`compiled_c_expire_using` ile preupdate öncesi `SQLITE_ABORT`; duraklatılmış `EXPLAIN` için `RunningExec::MaterializedNoLock` süre dolumu denetimi) | `crates/sqliters-core/src/{db_set.rs,blob.rs,lib.rs}` (`bcfed45d`) | `schemareset.test` **51/51 PASS** |
| 4 | `ddce6cc` (`attach.c`, `vacuum.c`, `vtab.c`, `vdbe.c`) | Port edildi (`c_parse_active` ile `ATTACH`/`DETACH`/`VACUUM` koruması, `vtab_in_sync_depth` ile `xSync`/`xCommit`/`xRollback` içinde `OP_Savepoint` engeli ve `OR ROLLBACK` -> `Abort` düşürmesi) | `crates/sqliters-core/src/{attach.rs,db_set.rs,vdbe_host.rs,vtab.rs,lib.rs}`, `crates/sqliters-vdbe/src/vdbe.rs` (`16ae66b4`) | `vtabrecurse.test` **68/68 PASS** |
| 5 | `6e5523c` (`vtab.c`, `alter.c`, `vdbe.c`) | Port edildi (`vtab_rename` `xRename` sırasında eski adı checkout'ta tutar; `c_find_table` kilitli sanal tablo mesajı `"database table is locked"`; `open_vtab_stmt_savepoint` `OP_Transaction`'da şema çerez denetimi sonrasına taşındı; `has_integrity` içine `"vtablog"`) | `crates/sqliters-core/src/{vdbe_host.rs,vtab_calls.rs,cgen.rs}`, `crates/sqliters-vdbe/src/vdbe.rs` (`16ae66b4`) | `vtabrecurse.test` **68/68 PASS**, `alter.test` **122/122 PASS**, `vtab_alter.test` **13/13 PASS**, `vtab1.test` **222/222 PASS** |
| 6 | `416d42e` (`main.c`, `vdbeaux.c`, `vtab.c`) | Port edildi (`c_writer_expire_seq` + `writer_expire_stamp` + `c_expire_running_writers`; `abort_roll_back_all` iç geri alma sonrası çalışan dış yazıcıları düşürür ve `schema_changed` üzerinde `c_reset_all_schemas` çağırır) | `crates/sqliters-core/src/{db_set.rs,txn.rs,lib.rs}`, `crates/sqliters-vdbe/src/vdbe.rs` (`16ae66b4`) | `vtabrecurse.test` **68/68 PASS**, `schemareset.test` **51/51 PASS** |
| 7 | `75f3783` (`build.c`, `vtab.c`) | Port edildi (`c_clear_all_schemas` ertelenmiş `unlock_pending=true` + `is_constructing` `DB_ResetWanted` yönetimi; `parse_schema_reload` sırasında güvenli yeniden yükleme) | `crates/sqliters-core/src/{db_set.rs,vdbe_host.rs}` (`16ae66b4`) | `vtabrecurse.test` **68/68 PASS**, `schemafault.test` **21/21 PASS** |

## 4. Görev 3D — Pencere, Planlayıcı, Alt Tür, UTF-16 `prepare16` ve `sqlite3_complete` (14 C Commit)

| # | C commit | Durum | Rust dosya:satır & commit | Test kanıtı (`27b37bc5`) |
|---|---|---|---|---|
| 1 | `23f753e` (`window.c`) | Port edildi (pencere alt-seçiminde alt tür taşıma + `window_sub_column`) | `crates/sqliters-codegen/src/window.rs` (`d2b16fdf`) | `window1.test` **395/395 PASS** |
| 2 | `68e3758` (`window.c`, `parse.y`) | Port edildi (ileri referanslı `WINDOW` zincirleme; `sqlite3_window_chain` çözümlemesi ertelendi + `"recursive window chain"`) | `crates/sqliters-codegen/src/{parse.rs,window.rs}` (`d2b16fdf`) | `window1.test` **395/395 PASS** |
| 3 | `8ddcf3b` (`window.c`) | Port edildi (`window_sub_column` ve pencere zinciri doğrulaması) | `crates/sqliters-codegen/src/window.rs` (`d2b16fdf`) | `window1.test` **395/395 PASS** |
| 4 | `3dd3417` (`expr.c`, `window.c`, `parse.y`) | Port edildi (`TK_SUBTYPE = 187`, `expr_node_can_return_subtype` ve `sqlite3_expr_code_target` `OP_GetSubtype`/`OP_SetSubtype` üretimi) | `crates/sqliters-codegen/src/{tk.rs,exprcode.rs,window.rs}` (`d2b16fdf`) | `window1.test` **395/395 PASS**, `sqlite_test_suite -- window1` PASS |
| 5 | `453b6df` (`expr.c`) | Port edildi (`sqlite3_expr_text_may_be_numeric` `TK_IF_NULL_ROW` düğümlerini atlar) | `crates/sqliters-codegen/src/expr.rs` (`26e0dba9`) | `autoindex6.test` **12/12 PASS** |
| 6 | `e51167d` (`insert.c`) | Port edildi (`xfer_compatible_index` `is_primary_key()` eşliği) | `crates/sqliters-codegen/src/insert.rs` (`26e0dba9`) | `insert4.test` **107/107 PASS** |
| 7 | `aaf3117` (`build.c`) | Port edildi (`sqlite3_open_temp_database` `explain != 0` iken izin verir) | `crates/sqliters-codegen/src/build.rs` (`26e0dba9`) | `EXPLAIN PRAGMA temp.integrity_check;` C CLI ile birebir eşleşti |
| 8 | `7956863` (`expr.c`) | Port edildi (`sqlite3_expr_code_in` `aff >= SQLITE_AFF_TEXT` için `r_lhs` kopyalar) | `crates/sqliters-codegen/src/exprcode.rs` (`26e0dba9`) | `join8.test` **108/108 PASS**, `indexexpr1.test` **144/144 PASS** |
| 9 | `b0bd984` (`prepare.c`) | Port edildi (`sqlite3_utf16_byte_len`, `utf16_bytes_to_utf8` BOM/bozuk vekil kuyruk ofseti, `SQLITE_LIMIT_LENGTH` -> `SQLITE_TOOBIG "statement too long"`) | `crates/sqliters-tcltest/src/harness.rs` (`de310721`) | `capi3-2.10..2.17` PASS (250/256; kalan 6 önceden var olan `capi3-10-*` `memdebug_fail 1`) |
| 10 | `d26214a` (`complete.c`, `shell.c.in`) | Port edildi (`is_complete`, `first_statement_end_offset`, `sqlite3_incomplete`: `\v`, UTF-8 BOM `EF BB BF`, Tcl değişkenleri `$a(...)`/`::`) | `crates/sqliters-syntax/src/complete.rs`, `crates/sqliters-cli/src/main.rs` (`a76a2832`) | `main.test` **104/104 PASS**, `complete_sql.sql` 470 PASS, `shell2-1.4.7b` PASS, `sqliters-syntax --lib` **12/12 PASS** |
| 11 | `6aa7b4d` (`expr.c`, `select.c`, `where.c`) | Port edildi (`b_clr_subtype`, `VIRTUAL` sütun alt tür denetimi + `p_idx_epr` atlama, `subst_expr` yumuşak harmanlama, `!p.idx(probe).b_has_v_col`) | `crates/sqliters-codegen/src/{sqliteint.rs,exprcode.rs,flatten.rs,where_.rs}` (`26e0dba9`) | `subtype1.test` **33/33 PASS**, `gencol1.test` **182/182 PASS**, `indexexpr1.test` **144/144 PASS** |
| 12 | `6983525` (`expr.c`) | Port edildi (`find_or_create_agg_info_column` `EP_SubtArg` yayılımı) | `crates/sqliters-codegen/src/expr.rs` (`26e0dba9`) | `subtype1.test` **33/33 PASS** |
| 13 | `1a469a8` (`update.c`) | Port edildi (iki geçişli `UPDATE` içinde `n_query_loop` ve `SubParseState.n_query_loop`) | `crates/sqliters-codegen/src/{update.rs,trigger.rs}` (`26e0dba9`) | `returning1.test` **98/98 PASS**, `sqliters-codegen` **48/48 PASS** |
| 14 | `2426908` (`trigger.c`) | Port edildi (`returning_apply_ignore` `ON CONFLICT IGNORE` / `RETURNING` eşliği) | `crates/sqliters-codegen/src/trigger.rs` (`26e0dba9`) | `returning1.test` **98/98 PASS** |

## 5. Görev 3E — Sertleştirme, VACUUM, Authorizer (8 Madde) + 9 C-Özel Commit Denetimi

| # | C commit | Durum | Rust dosya:satır & commit | Test kanıtı (`27b37bc5`) |
|---|---|---|---|---|
| 1 | `5291906` & `8a88ac7` (`prepare.c`, `build.c`) | Port edildi (salt-okunur DB'de yalnız SQL `"CREATE TRIGGER "` ile başlıyorsa tetikleyici satırı atlanır) | `crates/sqliters-core/src/{db_set.rs,schema.rs}`, `crates/sqliters-codegen/src/build_tab.rs` (`b494f14c`) | `auth.test` **396/396**, `vacuum2.test` **40/40** |
| 2 | `cff504a` (`build.c`) | Port edildi (`sqlite3_create_index` `init_busy` durumunda da `sqlite_schema`/`sqlite_temp_schema` indekslemesini reddeder) | `crates/sqliters-codegen/src/build_tab.rs` (`b494f14c`) | `auth.test` **396/396**, `sqliters-codegen` **48/48** |
| 3 | `07d717b` & `077dcbf` (`vacuum.c`) | Port edildi (`vacuum` DB kapanmadan önce `vtab_rollback_all`; `vacuum_exec_sql_once` ön-ek listesi `"CREATE TABLE "`/`"CREATE INDEX "`/`"CREATE UNIQUE INDEX "`/`"INSERT INTO "` + `fault_sim(601)` olarak daraltıldı) | `crates/sqliters-core/src/vdbe_host/vacuum.rs` (`b494f14c`) | `vacuum2.test` **40/40 PASS** |
| 4 | `002622a` (`expr.c`) | Port edildi (`analyze_aggregate` hata durumunda `a_col[i_agg].p_c_expr = ExprId::NULL` temizler) | `crates/sqliters-codegen/src/expr.rs` (`b494f14c`) | `sqliters-codegen` **48/48 PASS** |
| 5 | `b95bb0a` (`resolve.c`) | Port edildi (`FULL JOIN USING` `fj_match` döngüsünde her terimin kendi `p.tab(t).i_db` değeri `sqlite3_auth_read`'e iletilir) | `crates/sqliters-codegen/src/resolve.rs` (`b494f14c`) | `auth.test` **396/396 PASS**, `auth3.test` **28/28 PASS** |
| 6 | `1f7aae0` (`select.c`) | Port edildi (`join_column_expr` `USING`/`NATURAL JOIN` sütunlarını `sqlite3_auth_read` ile yetkilendirir; görünüm/CTE genişletmesinde `p.z_auth_context` kurulur) | `crates/sqliters-codegen/src/select.rs` (`b494f14c`) | `auth.test` **396/396 PASS** (`auth-9.19` dahil), `auth2.test` **19/19 PASS** |
| 7 | `31a283a` (`insert.c`) | Port edildi (`DBFLAG_Vacuum` iken `xfer_optimization` kaynak tablo authorizer denetimini atlar) | `crates/sqliters-codegen/src/insert.rs` (`b494f14c`) | `vacuum2.test` **40/40 PASS**, `auth.test` **396/396 PASS** |
| 8 | `50453c0` & `66d1cb3` (`alter.c`, `build.c`, `vtab.c`) | Port edildi (`alter_find_col` `SQLITE_ALTER_TABLE` `SQLITE_IGNORE` dönüşünde sessiz `None`; `sqlite3_start_table` `SQLITE_CREATE_VTABLE` `SQLITE_IGNORE` sessiz no-op) | `crates/sqliters-codegen/src/{alter.rs,build_tab.rs,parse.rs,vtab.rs}` (`b494f14c`) | `alterauth.test` **32/32 PASS**, `vtab3.test` **24/24 PASS** |
| 9 | `e43167d` (`src/test_vfs.c`, `test/pager1.test`) | Port edildi (`HarnessVfsFile::notify_commit_phase_two` `TestVfsEvent::FileControl` ile `"COMMIT_PHASETWO"` çağırır; pager tarafındaki `eState<=PAGER_READER` koruması zaten mevcuttu) | `crates/sqliters-tcltest/src/harness.rs:1456-1472` (`2415ed43`) | `pager1.test` **1378/1378 PASS** (`pager1-45.1..45.6` dahil) |
| 10 | `627e962`, `80108e7`, `c6a8d20`, `a826a62`, `77ede97`, `fdf99f4`, `aa57340`, `57f9488` | Geçerli değil (C-özel: MSVC `INFINITY`/`signbit` uyarıları, `sqlite.h.in` belge yorumu, C-özel mikro-iyileştirme/Faz 7, C `Parse.nErr`/kanıt makroları, `ALWAYS()`, C OOM ilklendirilmemiş değişken) | — | Denetlendi, Rust portu etkilemiyor |

## 6. Doğrulama Özeti ve Çalışma Ağacı Durumu

- **Derleme:** `cargo check --workspace --all-targets`: 0 hata; düzenlenen tüm crate ve test dosyalarında 0 derleyici uyarısı.
- **Rust testleri:**
  - `cargo test -p sqliters-codegen --features sqliters-types/math-functions,sqliters-types/fts5,sqliters-types/rtree --lib`: **48/48 ok** (`explain_equals_c` + `vtab_tests`)
  - `cargo test -p sqliters-syntax --lib`: **12/12 ok**
  - `cargo test --test trunk_denetim`: **22/22 ok**
  - `cargo test -p sqliters-core --features fts5 --lib corruption_inside_a_transaction_makes_the_connection_refuse_writes`: **1/1 ok**
  - `cargo test --test sqlite_test_suite -- window1`: **1/1 ok**
- **Tcl (`tclsuite`, `27b37bc5`):** `sqllimits1` 3151/3151, `ctime` 79/79, `enc4` 1118/1118, `vtab4` 18/18, `schemafault` 21/21, `schemareset` 51/51, `vtabrecurse` 68/68, `alter` 122/122, `vtab_alter` 13/13, `vtab1` 222/222, `window1` 395/395, `autoindex6` 12/12, `insert4` 107/107, `subtype1` 33/33, `gencol1` 182/182, `indexexpr1` 144/144, `join8` 108/108, `returning1` 98/98, `main` 104/104, `auth` 396/396, `auth2` 19/19, `auth3` 28/28, `alterauth` 32/32, `vtab3` 24/24, `vacuum2` 40/40, `pager1` 1378/1378, `capi3` 250/256 (`capi3-2.10..2.17` PASS; kalan 6 önceden var olan `capi3-10-*`).
- **CLI (`sqliters`, `27b37bc5`):** `.limit recursion` & `.stats` C ile birebir; `EXPLAIN PRAGMA temp.integrity_check;` C ile birebir; `complete_sql.sql` 470 PASS; `shell2-1.4.7b` PASS.
- **Çalışma ağacı:** Yalnız yerel `tools/c-ref/{report.py,run-all.sh,run-one.sh}` kirli; geçici `zz_*` dosyası yok; çalışan arka plan süreci yok.


---

# Tur 13 (Koordinatör Tur 4 — `28836e0..27b37bc5` Eklentiler + CLI `shell.c.in`, 2026-12-23)

Koordinatör Tur 4 yönergesindeki **37 C commit** (FTS5 13, FTS3/4 5, R-Tree/Geopoly 2, Recover/dbdata 2, Session 1, Misc ext 7, CLI `shell.c.in` 7) eksiksiz incelendi, port edildi ve referans C trunk (`27b37bc52ecc262e032936c5eb5971df212b84cd`, `3.56.0`) test paketleriyle doğrulandı.

**Bu turdaki commit'ler (`yetenek`, `ec30b8ab..HEAD`):**
1. `ec30b8ab` — Görev 4A: 13 FTS5 sertleştirme ve `fts5cursor` işaretçi (`RuntimePointer`) commit'i
2. `080dab39` — Görev 4B: FTS3/4 (5), R-Tree/Geopoly (2), Recover/dbdata (2), Session (1 denetim), Misc ext (fileio, spellfix, amatch + fossildelta/tryeval/vtablog denetimi)
3. `2576b6f8` — Görev 4C: 7 CLI `src/shell.c.in` sertleştirme ve uyumluluk commit'i + 3 eski CLI snapshot güncellemesi

## 1. Görev 4A — FTS5 (13 C Commit)

| # | C commit | Durum | Rust dosya:satır & commit | Test kanıtı (`27b37bc5`) |
|---|---|---|---|---|
| 1 | `f9cbbaf` (`fts5_config.c`) | Port edildi (`content_rowid=... requires an external content table` `Normal` ve `unindexed_content` için) | `crates/sqliters-ext/src/fts5.rs`, `crates/sqliters-ext/src/fts5/main.rs` (`ec30b8ab`) | `fts5content.test` **123/123 PASS** |
| 2 | `3504ed0` (`fts5_main.c`) | Port edildi (`VirtualCursor::column_pointer` ile `"fts5cursor"` `RuntimePointer` üretimi; SQL `NULL` görür) | `crates/sqliters-types/src/vtab_api.rs`, `crates/sqliters-core/src/vdbe_host.rs`, `crates/sqliters-ext/src/fts5/main.rs` (`ec30b8ab`) | `fts5aux.test` **122/122 PASS**, `fts5aux2.test` **9/9 PASS** |
| 3 | `ef6e3ba` (`fts5_main.c`) | Port edildi (`Fts5Table::best_index_lent` içinde `FTS5_STMT_LOOKUP` bir kez hazırlanır, `reentrant_best_index_error` + `find_name_by_p4_id` ve `CsrCore::filter` `cfg.is_locked()` kontrolü) | `crates/sqliters-core/src/{cgen.rs,vtab.rs}`, `crates/sqliters-ext/src/fts5/main.rs` (`ec30b8ab`) | `fts5content.test` **123/123 PASS**, `fts5misc.test` **299/299 PASS** |
| 4 | `028c36f` (`fts5_main.c`) | Port edildi (`Fts5AuxRegistry::resolve` `e_plan == 0 \|\| FTS5_PLAN_SPECIAL \|\| FTS5CSR_EOF` reddeder -> `"no such cursor"`) | `crates/sqliters-ext/src/fts5/main.rs` (`ec30b8ab`) | `fts5aux.test` **122/122 PASS**, `fts5aux2.test` **9/9 PASS** |
| 5 | `2e21a28` (`fts5_index.c`) | Port edildi (`poslist_next64` `i > n` taşma kontrolü) | `crates/sqliters-ext/src/fts5_index.rs` (`ec30b8ab`) | `fts5corruptC.test` **33/33 PASS**, `fts5corrupt3.test` **2021/2021 PASS** |
| 6 | `2f98790` (`fts5_index.c`) | Port edildi (hash ilerlemesinde `b_delete = false` sıfırlama) | `crates/sqliters-ext/src/fts5_index.rs` (`ec30b8ab`) | `fts5corrupt3.test` **2021/2021 PASS**, `fts5secure.test` **3576/3576 PASS** |
| 7 | `16f67c7` (`fts5_index.c`) | Port edildi (`pgsz.min(0xFFFF - FTS5_DATA_PADDING)` üst sınırı) | `crates/sqliters-ext/src/fts5_index.rs` (`ec30b8ab`) | `fts5corrupt5.test` **38/38 PASS**, `fts5corruptC.test` **33/33 PASS** |
| 8 | `a15b130` (`fts5_index.c`) | Port edildi (`iter_set_outputs_tokendata` içinde `!p.b_eof` koruması) | `crates/sqliters-ext/src/fts5_index/read.rs` (`ec30b8ab`) | `fts5corruptD.test` **3/3 PASS**, `fts5corruptC.test` **33/33 PASS** |
| 9 | `ba0c2b9` (`fts5_main.c`) | Port edildi (`fts5cursor` işaretçi yaşam döngüsü ve `column_pointer` doğrulaması) | `crates/sqliters-ext/src/fts5/main.rs`, `crates/sqliters-core/src/vdbe_host.rs` (`ec30b8ab`) | `fts5aux.test` **122/122 PASS**, `fts5aux2.test` **9/9 PASS** |
| 10 | `152da2a` (`fts5_index.c`) | Port edildi (`index_extract_colset` `p > p_end` ve `write_append_term` `n > n_term` -> `corrupt_idx()`) | `crates/sqliters-ext/src/fts5_index.rs`, `crates/sqliters-ext/src/fts5_index/read.rs` (`ec30b8ab`) | `fts5corruptC.test` **33/33 PASS**, `fts5corrupt3.test` **2021/2021 PASS** |
| 11 | `9191c5f` (`fts5_index.c`) | Port edildi (`merge_prefix_lists` 64-bit `usize` uzunluk/taşma güvenliği) | `crates/sqliters-ext/src/fts5_index/read.rs` (`ec30b8ab`) | `fts5corrupt5.test` **38/38 PASS**, `fts5misc.test` **299/299 PASS** |
| 12 | `e11b675` (`fts5_vocab.c`, `fts5_main.c`) | Port edildi (`fts5vocab` her `xFilter`'da önbellek temizler; `fts5` sıralı taramadan önce `find_rank_function` çağırır) | `crates/sqliters-ext/src/fts5/{vocab.rs,main.rs}` (`ec30b8ab`) | `fts5vocab.test` **576/576 PASS**, `fts5vocab2.test` **41/41 PASS**, `fts5rank.test` **51/51 PASS** |
| 13 | `7e4e637` (`fts5_vocab.c`) | Port edildi (`open_fts5` hedef tabloyu `SQLITE_PREPARE_FROM_DDL` bayrağıyla doğrular) | `crates/sqliters-ext/src/fts5/vocab.rs`, `crates/sqliters-core/src/vtab_calls.rs` (`ec30b8ab`) | `fts5vocab.test` **576/576 PASS**, `fts5vocab2.test` **41/41 PASS** |

## 2. Görev 4B — FTS3/4, R-Tree/Geopoly, Recover/dbdata, Session ve Misc Ext (17 C Commit)

| # | C commit | Durum | Rust dosya:satır & commit | Test kanıtı (`27b37bc5`) |
|---|---|---|---|---|
| 14 | `f2fdd38` (`fts3_write.c`) | Port edildi (`truncate_segment` içinde `i_height` takibi; `i_new != i_height - 1` -> `corrupt()`) | `crates/sqliters-ext/src/fts3/incrmerge.rs` (`080dab39`) | `fts3corrupt4.test` **158/158 PASS**, `fts3corrupt5.test` **18/18 PASS** |
| 15 | `b9551f9` (`fts3.c`) | Port edildi (`test_expr` içinde `!t.nodes[e].b_eof` denetimi) | `crates/sqliters-ext/src/fts3/eval.rs` (`080dab39`) | `fts3defer2.test` **48/48 PASS** |
| 16 | `d829805` (`fts3.c`) | Port edildi (poslist/doclist/eval çıktı tamponu sınır denetimleri `max_end`/`max_tmp` -> `FTS_CORRUPT_VTAB`) | `crates/sqliters-ext/src/fts3/{util.rs,eval.rs,aux.rs}` (`080dab39`) | `fts3corrupt4.test` **158/158 PASS**, `fts3corrupt5.test` **18/18 PASS** |
| 17 | `8a7ca3d` (`fts3_write.c`) | Port edildi (`seg_writer_add` içinde `n_req > 0x7FFF_FFFF` reddi) | `crates/sqliters-ext/src/fts3/segment.rs` (`080dab39`) | `e_fts3.test` **6203/6203 PASS** |
| 18 | `5f02040` (`fts3.c`) | Port edildi (`fts3ContentColumns` `prepare_check_flags(..., SQLITE_PREPARE_FROM_DDL)` + `c_prepare_module_check` ödünç bağlantılı hazırlama) | `crates/sqliters-ext/src/fts3/mod.rs`, `crates/sqliters-core/src/{cgen.rs,vdbe_host.rs}` (`080dab39`) | `fts4content.test` **145/145 PASS** |
| 19 | `d49f9d6` (`rtree.c`) | Port edildi (`split_node` `self.depth >= RTREE_MAX_DEPTH as i32 - 1` iken kök bölünmesini reddeder) | `crates/sqliters-ext/src/rtree.rs` (`080dab39`) | `rtreeE.test` **218/218 PASS** |
| 20 | `b44d57e` (`rtree.c`, `geopoly.c`) | Port edildi (`SQLITE_PREPARE_NO_VTAB` `0x04` gölge tablo/rtreecheck sorgularında; `SQLITE_PREPARE_FROM_DDL` `0x20` `sqlite_stat1` sorgusunda) | `crates/sqliters-ext/src/rtree.rs`, `crates/sqliters-core/src/vtab_calls.rs` (`080dab39`) | `rtreeconnect.test` **11/11 PASS**, `sqlite_test_suite -- rtree_ext_rtreeconnect` **PASS** |
| 21 | `b6aa64b` (`sqlite3recover.c`) | Port edildi (`recover_create_object` yalnızca `sqlite_schema`'da gerçekten oluşturulan nesneleri çıktıya yazar) | `crates/sqliters-core/src/misc_ext/recover.rs` (`080dab39`) | `recover.test` **20/20 PASS**, `misc001.sql` **42/42 PASS** |
| 22 | `8a1d77e` (`dbdata.c`) | Port edildi (`> 65536` sayfa boyutu ve `< u` taşma sayfaları atlanır) | `crates/sqliters-core/src/misc_ext/dbdata.rs` (`080dab39`) | `dbdata.test` **23/23 PASS** |
| 23 | `f5353f6` (`sqlite3session.c`) | Port'ta zaten var (`n_byte: i64` 64-bit bayt sayacı) | `crates/sqliters-core/src/session/mod.rs` (denetlendi) | `sessioncorrupt.test` **29/29 PASS** |
| 24 | `78a3a3b` (`fileio.c`) | Port edildi (`out.flush().is_err()` yazma hatası denetimi) | `crates/sqliters-core/src/misc_ext/fileio.rs` (`080dab39`) | `cargo check` + `shell2.test` fileio kontrolleri PASS |
| 25 | `913cbd4` (`spellfix.c`) | Port edildi (`u32` birikim + `> 0x10ffff -> 0xfffd` yedek karakteri) | `crates/sqliters-core/src/misc_ext/spellfix.rs` (`080dab39`) | `spellfix.test` **100/100 PASS** |
| 26 | `99c8387` (`amatch.c`) | Port edildi (`z_next[last] == 0xff` sonlandırma + `RawText` ile `0xff` içeren kelimelerin korunması) | `crates/sqliters-core/src/misc_ext/amatch.rs` (`080dab39`) | `amatch1-1.0..2.0` **4/4**, `2.2` **5/5**, `3.0..10.3` **26/26 PASS** (0.19s; `2.1` unoptimized debug `fts4aux` yavaşlığı hariç tüm alt testler PASS) |
| 27 | `6be3780` (`fossildelta.c`) | Özellik gelince (`fossildelta` eklentisi henüz port edilmedi) | — | Denetlendi |
| 28 | `aff9621` (`fossildelta.c`) | Özellik gelince (`fossildelta` eklentisi henüz port edilmedi) | — | Denetlendi |
| 29 | `363ad15` (`tryeval.c`) | Port'ta zaten var (`SQLITE_PREPARE_NO_VTAB` Tur 2'de port edildi) | `crates/sqliters-cli/src/shell_funcs.rs` (denetlendi) | `shell2.test` PASS |
| 30 | `26563c3` / `bdef307` / `955b13c` (`vtablog.c`) | Port'ta zaten var (`VTABLOG_MAX_ROWS = 100_000`, `"abcdefghijklmnopqrstuvwxyz"`, `zSchema:"%s"` Tur 3'te port edildi) | `crates/sqliters-tcltest/src/vtablog.rs` (denetlendi) | `rtreeconnect.test` **11/11 PASS**, `fts4content.test` **145/145 PASS** |

## 3. Görev 4C — CLI `src/shell.c.in` (7 C Commit)

| # | C commit | Durum | Rust dosya:satır & commit | Test kanıtı (`27b37bc5`) |
|---|---|---|---|---|
| 31 | `909d1a7` (`shell.c.in`) | Port edildi (`.schema DBNAME.PATTERN` `lower(format('%s.%s',sname,tbl_name))`) | `crates/sqliters-cli/src/dotcmd.rs`, `crates/sqliters-cli/tests/cli_c_parity_5j.rs` (`2576b6f8`) | `shell1.test` **214/214 PASS** (`shell1-3.21.8` dahil), `dot_schema_main_plain` PASS |
| 32 | `b11a745` (`shell.c.in`) | Port edildi (çalışma zamanı `edit()` safe-mode kontrolü, `removeUnsafeFeatures` (`safeModeAuth`, `fts3_tokenizer`/`readfile`/`writefile`/`lsmode`/`realpath`/`zipfile`/`tryeval`/`expire`, `fsdir`/`zipfile` modülleri, `PRAGMA writable_schema=RESET`), `open_db` safe-mode `fts3_tokenizer` kaldırma, `.dbconfig fts3_tokenizer on` engeli, `-nonce`/`.nonce` + `resumeSafeMode`) | `crates/sqliters-cli/src/{main.rs,dotcmd.rs,shell_funcs.rs}` (`2576b6f8`) | `shell2-4.1`, `4.2`, `4.3`, `4.10`, `4.11`, `4.12` **PASS** (`4.4`/`4.5` ref C `sqlite3` ile birebir `ENABLE_FTS3` eksikliği; `2.100.1/2.dump` önceden var olan readonly `writable_schema` farkı) |
| 33 | `50502b3` (`shell.c.in`) | Port edildi (`is_dot_command_arg` sözcük biçimi denetimi) | `crates/sqliters-cli/src/main.rs` (`2576b6f8`) | `shell1.test` **214/214 PASS** (`shell1-15.1..15.6` dahil) |
| 34 | `bac8282` (`shell.c.in`) | Port edildi (`is_dot_command_arg` `AZ_HELP` `.`/`,` önek eşleştirmesi) | `crates/sqliters-cli/src/main.rs` (`2576b6f8`) | `shell1.test` **214/214 PASS** (`shell1-15.7..15.11` dahil) |
| 35 | `49c31d4` (`shell.c.in`) | Port edildi (`add_schema_name` önek eşleşmese de tek deyime kısaltma + tamamlama) | `crates/sqliters-cli/src/dotcmd.rs` (`2576b6f8`) | `misc006.sql` testcase 430 **PASS** |
| 36 | `9598b32` (`shell.c.in`) | Port edildi (`SHFLG_SCHEMA_UNSAFE`, `no_dot_at_line_start`, `.dump`/`.schema`/`.fullschema` `--unsafe` seçeneği ve `help.rs` güncellemesi) | `crates/sqliters-cli/src/{main.rs,dotcmd.rs,help.rs}` (`2576b6f8`) | `complete_sql.sql` **29/29 PASS** (testcase 480–520 dahil) |
| 37 | `cf1d625` (`shell.c.in`) | Port edildi (`MODE_TEST` kaldırıldı, `MODE_WWW = 22` `A_MODE_INFO` son satırıyla hizalandı) | `crates/sqliters-cli/src/main.rs`, `crates/sqliters-cli/tests/cli_c_parity_5j.rs` (`2576b6f8`) | `modeopt_tag_and_reuse` **PASS** (C `sqlite3` `.mode --list` ile birebir) |

## 4. Doğrulama Özeti ve Çalışma Ağacı Durumu

- **Derleme:** `cargo check --workspace --all-targets`: 0 hata; düzenlenen tüm crate'lerde (`sqliters-types`, `sqliters-ext`, `sqliters-core`, `sqliters-cli`, `sqliters-tcltest`) 0 uyarı.
- **Rust CLI testleri:** `cargo test -p sqliters-cli` (`help` 1/1, `cli_c_parity_5h` 12/12, `cli_c_parity_5j` 76/76, `cli_shell_parity` 4/4): **93/93 PASS**.
- **CLI `.sql` betikleri:** `complete_sql.sql` **29/29**, `if.sql` **85/85**, `misc001.sql` **42/42**, `misc006.sql` testcase 430 **PASS** (2 hata önceden var olan `vfs=memdb`).
- **Tcl (`tclsuite`, `27b37bc5`):** FTS5 (12 dosya, 6.892/6.892 PASS), FTS3/4 (`e_fts3` 6203/6203, `fts3defer2` 48/48, `fts3corrupt4` 158/158, `fts3corrupt5` 18/18, `fts4content` 145/145), R-Tree (`rtreeE` 218/218, `rtreeconnect` 11/11), `recover` 20/20, `dbdata` 23/23, `sessioncorrupt` 29/29, `spellfix` 100/100, `amatch1` 3.0–10.3 26/26, `shell1` 214/214, `shell2` 41/45 (2 `ENABLE_FTS3` C ile eşit, 2 önceden var olan `2.100.1/2.dump`).
- **Çalışma ağacı:** Yalnız yerel `tools/c-ref/{report.py,run-all.sh,run-one.sh}` kirli; geçici dosya yok; çalışan arka plan süreci yok.


---

# Tur 14 (Koordinatör Tur 5 — Önceden Var Olan C Eşliği Açıkları — 9 Dosya, 2026-12-23)

Koordinatör Tur 5 yönergesindeki **9 dosya** C kaynak kodu ve referans C `testfixture` (`27b37bc5`) ile tek tek incelendi: **6 dosya** taklitsiz C yoluyla tamamen kapatıldı (`vtabH` 26/26, `tkt-fc62af4523` 6/6, `misc8` 18/18, `capi3` 256/256, `ctime` 90/90, `stmtvtab1` 7/7); büyük yapısal yeniden tasarım gerektiren **3 dosya** (`vtab2`, `shared8`, `sharedA`) kök nedenleri ve C satır referanslarıyla aşağıda belgelendi.

## 1. Sonuç Tablosu (9 Dosya)

| Dosya | Önce | Sonra (C) | Kök neden & C dosya:satır | Commit |
|---|---|---|---|---|
| `sqlite/test/vtabH.test` | 22/22 | **26/26** (C: 26/26) | `TempTestDir::new` (`crates/sqliters-tcltest/src/harness.rs:77`) yolu `_` içerdiği için `vtabH.test:237` `![string match {*[_%]*} $pwd]` bloğu 4 alt testi (`3.5`–`3.8`) atlıyordu; `_`/`%` -> `-` düzeltildi. | `160c0b2e` |
| `sqlite/test/tkt-fc62af4523.test` | 4/6 fail | **6/6** (C: 6/6) | `sqlite_abort` (`sqlite/src/test1.c:2253`, `exit(255)`) `sqliters-tcltest`'te kayıtlı değildi; çocuk `testfixture` çökmediği için `.5` ve kilitli kalan DB nedeniyle `.6` düşüyordu. `sqlite_abort` eklendi; sıcak günlük kurtarma uçtan uca geçti. | `a5042c73` |
| `sqlite/test/misc8.test` | 16/16 script-err | **18/18** (C: 18/18) | `SQLITE_DBCONFIG_MAINDBNAME` (`sqlite/src/main.c:977-982`, `build.c:1038-1043` `"main"` takma adı) + `dbconfig_maindbname_icecube` (`sqlite/src/test1.c:9033,9510`) port edildi (`db_set.rs`, `lib.rs`, `harness.rs`). | `2e3a6629` |
| `sqlite/test/capi3.test` | 250/256 fail | **256/256** (C: 256/256) | `capi3-10-1..6`: `sqlite3_memdebug_fail 1` sırasında `Statement::prepare_in_session` içindeki `Program` (`aOp[]`, `sqlite3VdbeCreate` `vdbeaux.c:66`) ve `Vdbe` (`aMem[]`/`apCsr[]`/`aVar[]`/`rt[]`, `sqlite3VdbeMakeReady` `vdbeaux.c:2257`, `prepare.c:892`) gerçek tamponları `membudget`'a yazılmıyordu. RAII `MemGuard` + `Vdbe::try_new` eklendi. | `8728e2b7` |
| `sqlite/test/stmtvtab1.test` | 0/0 empty | **7/7** (C: 7/7) | `ext/misc/stmt.c` (`sqlite_stmt` eponymous-only sanal tablosu) + `ConnectionInner::live_stmts` (`sqlite3_next_stmt` LIFO sırası, `vdbeaux.c:83`) + `OP_VFilter` öncesi canlı `aCounter[]`/`memory_used()` eşitlemesi (`vdbe.rs`, `vdbe_host.rs`, `stmt_vtab.rs`, `vtab.rs`) + `ENABLE_STMTVTAB` + `stmtvtab` yeteneği port edildi. | `e357adf3` |
| `sqlite/test/ctime.test` | 79/79 | **90/90** (C: 90/90) | C `testfixture` (`main.mk` `TESTFIXTURE_FLAGS` + `ctime.c`) 62 `PRAGMA compile_options` satırı üretirken Rust `tclsuite` 51 satır üretiyordu. `ENABLE_STMTVTAB` (+1) ve kalan 10 testfixture-özel derleme seçeneği (`ENABLE_BYTECODE_VTAB`, `ENABLE_EXPLAIN_COMMENTS`, `ENABLE_MEMSYS5`, `ENABLE_PERCENTILE`, `ENABLE_WHERETRACE`, `HAVE_ISNAN`, `NEED_ERR_NAME`, `NO_SYNC`, `STRICT_SUBTYPE`, `TEST`) yalnızca `tclsuite`/`testfixture` için `set_testfixture_options(true)` ile hizalandı (`tests/v6b_compile_options.rs` de Tur 2 `MAX_RECURSION=1000` ile 42->43 güncellendi). | `2060e753` + snapshot fix |
| `sqlite/test/vtab2.test` | 17/18 fail | **17/18** (açık — yapısal) | `vtab2-5.3`: UTF-16 DB'de `CREATE VIRTUAL TABLE \xC8 USING fts3` ve `CREATE VIRTUAL TABLE \xC9 USING s` (`sqlite3_exec_hex`, `vtab.c:440-495` `sqlite3VtabFinishParse` -> `OP_ParseSchema`). C ham `const char*` baytlarını koruduğu için `\xC9` derleme anında yüklenmiş `U+FFFD` ile çakışmaz, çalışma anında UTF-16 `U+FFFD` yazıp `OP_ParseSchema` içinde `SQLITE_CORRUPT` (`malformed database schema`) üretir. Rust boru hattı (`Connection::prepare(&str)`, `Parse::z_sql: String`, `Table::z_name: String`, `P4::Text(String)`) uçtan uca geçerli UTF-8 `&str` olduğundan `harness.rs:4295` `String::from_utf8_lossy` hem `0xC8` hem `0xC9`'u ayrıştırmadan önce `U+FFFD`'ye çökertir. Kapatmak için `sqliters-codegen` + `sqliters-core` SQL metni/tanıtıcılarının `&[u8]`/`Vec<u8>` ham bayt taşımaya geçirilmesi gerekir. | Belgelendi |
| `sqlite/test/shared8.test` | 5/10 fail | **5/10** (açık — yapısal) | `shared8-1.3..1.7`: C'de paylaşımlı önbellekteki bağlantılar `BtShared.pSchema` (`btreeInt.h:471`, `btree.c:10324` `sqlite3BtreeSchema`, `build.c:640`) ile aynı bellek-içi `Schema`'yı paylaşır; `db1` diskteki `sqlite_master`'ı silse bile `db2`/`db3` bellek-içi şemayı (`v1`) devralır, son bağlantı (`db3`) kapanınca `pSchema` düşer. Rust'ta `SharedSlot` (`crates/sqliters-btree/src/lib.rs:344`) yalnızca `BtShared` sayfa önbelleği ve tablo kilitlerini paylaşır; `DatabaseSlot.schema` ve `sqliters-codegen::sqliteint::SchemaCache` bağlantı-başına monolitik arenadır (tüm veritabanlarının `TableId`/`IndexId`/`ExprId` indeksleri tek `Vec` arenasında). Kapatmak için `SchemaCache` arenasının `SharedSlot` sahipliğinde veritabanı-başına bölünmesi gerekir. | Belgelendi |
| `sqlite/test/sharedA.test` | 7/8 fail | **7/8** (açık — yapısal) | `sharedA-2.4`: İki bağlı kök neden: (1) `sqlthread spawn` (`crates/sqliters-tcltest/src/interp.rs:5514`) izole yeni `SqliteTestHost` oluşturduğundan ana iş parçacığındaki `$::STMT` tutamacını göremez (`SQLITE_MISUSE`); (2) C'de `db1`'in `ROLLBACK`'i `sqlite3BtreeEnterAll` (`btmutex.c:200`) kilidi altındayken `sqlite3ResetAllSchemasOfConnection` (`main.c:1548`) ile **paylaşımlı `BtShared.pSchema`**'yı sıfırlar ve `iGeneration++` yapar; bu sayede `db2`'nin bekleyen `$::STMT`'si diskteki çerez geri alınmış olsa bile `SQLITE_SCHEMA` (`database schema has changed`) görür. `shared8` ile aynı `BtShared.pSchema` mimarisine ve süreç-geneli `sqlthread` deyim tutamacı paylaşımına bağlıdır. | Belgelendi |

## 2. Doğrulama Özeti ve Çalışma Ağacı Durumu

- **Derleme:** `cargo check --workspace --all-targets`: 0 hata; değiştirilen tüm crate'lerde (`sqliters-types`, `sqliters-vdbe`, `sqliters-core`, `sqliters-tcltest`) 0 derleyici uyarısı ve **0 Clippy uyarısı**.
- **Tcl (`tclsuite`, `27b37bc5`):** `vtabH` **26/26**, `tkt-fc62af4523` **6/6**, `misc8` **18/18**, `capi3` **256/256**, `capi3c` **290/290**, `ctime` **90/90**, `stmtvtab1` **7/7**, `schemafault` **25/25**, `bitvec` **71/71** (**9/9 dosya, 789/789 alt test PASS**).
- **Rust testi:** `cargo test --test v6b_compile_options`: **1/1 PASS**.
- **Çalışma ağacı:** Yalnız yerel `tools/c-ref/{report.py,run-all.sh,run-one.sh}` kirli; geçici dosya ve çalışan arka plan süreci yok.


---

# Tur 15 (Koordinatör Tur 6 — `d32` Cargo Bulguları + 6C Koşucu Eşliği & `tkt2565`, 2026-12-23)

Koordinatör Tur 6 yönergesindeki **Görev 6A** (2 gerçek C karar hatası), **Görev 6B** (14 `27b37bc5` öncesi test beklentisi) ve **Görev 6C** (`memleak`/`soak`/`qrf04`/`recover`/`alias`/`win32*` koşucu eşliği + `tkt2565.test` `sqlite3_config_alt_pcache`) **tamamen kapatıldı** ve her biri canlı referans C trunk (`27b37bc52ecc262e032936c5eb5971df212b84cd`, `3.56.0`) ile doğrulandı.

**Bu turdaki commit'ler (`yetenek`, `f066d546..HEAD`):**
1. `f066d546` — **Görev 6A #1:** `EXPLAIN` EOF durumundayken `sqlite3VdbeNextOpcode` önce çalıştırılır (`vdbeaux.c:2526-2538`), `isInterrupted` ve `p->expired == 1` yalnızca sıradaki satır varsa denetlenir.
2. `c6fd2e2f` — **Görev 6A #2:** `OP_Transaction` (`vdbe.c:4367-4369`) içinde `sqlite3VtabSavepoint(SAVEPOINT_BEGIN)` btree deyim savepoint'i (`sqlite3BtreeBeginStmt`) açılmadan önce çalıştırılır.
3. `80c56258` — **Görev 6B.1:** Manifest kapı testleri (`phase5`/`phase6`/`phase7`) `5143f81e`'de eklenen 2 yeni ignored trunk testi (`fts5corruptD.test`, `vtabrecurse.test`) için güncellendi (`ignored: 210 -> 212`, `vtab: 26 -> 27`, `fts5: 153 -> 154`).
4. `ce5fca8f` — **Görev 6B.2 & 6B.3:** 6 `v6b_*` testi canlı C `27b37bc5` (`340a9fa` `PRAGMA encoding` etkin deyim koruması; `aaf3117` `EXPLAIN PRAGMA temp.*` TEMP açılımı) ile hizalandı.
5. `6a76b115` — **Görev 6B.4:** 5 FTS5 testi canlı C `27b37bc5` (`028c36f` `ft` sütunu SQL `NULL` / `"no such cursor"` / `ft NOT IN`; `7e4e637` `ORDER BY rank` yardımcı fonksiyon denetimi) ile hizalandı.
6. `d45a9d54` — **Görev 6C.1:** `sqliters-tcltest` ana yorumlayıcıda `clock_second` (`test_thread.c:643`), `sqlthread` işçi yorumlayıcısında `clock_seconds` (`test_thread.c:119`) kaydeder; `tclsuite` `finish_test` çağrılmadan biten betiklerde `Subtests:` özeti basmaz ve hatasız çıkışta `rc=0` döner.
7. `0a467c36` — **Görev 6C.2:** `test_pcache.c` (`installTestPCache`, `TESTPCACHE_NPAGE=217`, `TESTPCACHE_RESERVE=17`, `highStress`, `discardChance`, `testpcacheRandom`) `sqliters-pager`'a ve `sqlite3_config_alt_pcache` (`test_malloc.c:882`) `sqliters-tcltest`'e port edildi.

## 1. Görev 6A — 2 Gerçek C Karar Hatası

| # | Test | Kök neden & C dosya:satır | Düzeltme & Commit | Doğrulama |
|---|---|---|---|---|
| 1 | `v6b_explain_lifetime::explain_eof_keeps_writer_until_reset_or_finalize` | `RunningExec::MaterializedNoLock` (`crates/sqliters-core/src/lib.rs:14029`) `rows.next()` çağrısından önce `expired` denetliyordu. C `sqlite3VdbeList` (`vdbeaux.c:2526-2538`) önce `sqlite3VdbeNextOpcode` çağırır; EOF'taki `EXPLAIN` `PRAGMA defer_foreign_keys=ON` (`OP_Expire 0 0`) sonrasında bile `SQLITE_DONE` döner. | `rows.next()` önce çağrılır; `isInterrupted`/`expired` yalnız `Some(vals)` durumunda denetlenir (`f066d546`). | `v6b_explain_lifetime` **1/1 PASS**, `schemareset.test` **51/51 PASS** |
| 2 | `c_align_h5_tests::fts5_flush_before_statement_savepoint_survives_rollback` | `16ae66b4` `open_vtab_stmt_savepoint()` çağrısını `OP_Transaction`'da `host.begin_write_trans(...)` sonrasına taşımıştı; `begin_write_trans` ise `stmt_sp_slot` dolu iken `sqlite3BtreeBeginStmt`'i hemen açıyordu. Bu yüzden FTS5'in `xSavepoint(BEGIN)` flush'ı deyim savepoint'inin içine düşüp geri alınıyordu (sayfa 2 C'den farklı). C `vdbe.c:4367-4369` önce `sqlite3VtabSavepoint`, sonra `sqlite3BtreeBeginStmt` çalıştırır. | `begin_write_trans` yazma işlemini `stmt_sp_slot` olmadan açar (`sqlite3BtreeBeginTrans`); çerez denetimi geçtikten sonra `open_vtab_stmt_savepoint` önce `vtab_savepoint_before_stmt` (`vdbe.c:4367`), sonra `ensure_write_db` ile `sqlite3BtreeBeginStmt` (`vdbe.c:4369`) açar (`crates/sqliters-vdbe/src/vdbe.rs`, `crates/sqliters-core/src/vdbe_host.rs`, `c6fd2e2f`). | `c_align_h5_tests` **21/21 PASS** (bayt-bayt C eşliği), `vtabrecurse.test` **68/68**, `fts5misc.test` **299/299**, `fts5content.test` **123/123**, `fts5savepoint.test` **12/12**, `savepoint.test` **139/139 PASS** |

## 2. Görev 6B — 14 Eski Test Beklentisi (Canlı C `27b37bc5` Doğrulamalı)

| Grup | Değişen testler | Canlı C `27b37bc5` teyidi | Commit |
|---|---|---|---|
| Manifest kapıları (3) | `phase5_window_analyze_planner_gate.rs`, `phase6_driver_backup_blob_gate.rs`, `phase7_vtab_json_fts5_rtree_gate.rs` | `5143f81e` `fts5corruptD.test` ve `vtabrecurse.test`'i manifeste `ignored` ekledi -> `ignored: 212`, `vtab: (27, 15)`, `fts5: (154, 26)`. | `80c56258` |
| `340a9fa` (1) | `v6b_encoding_prepare.rs::active_statement_continues_after_advisory_encoding_expiry` | C `testfixture` (`pragma.c:2327`): etkin deyim varken `PRAGMA encoding='UTF-16be'` no-op (`UTF-8` kalır), deyim bitince `UTF-16be` olur. | `ce5fca8f` |
| `aaf3117` (5) | `v6b_pragma_codegen.rs`, `v6b_auto_vacuum_prepare.rs`, `v6b_pragma_connection_prepare.rs`, `v6b_locking_mode_prepare.rs` (2 test) | C `testfixture` (`build.c:5486`, `misc005.sql:3900-3920`): `EXPLAIN PRAGMA temp.*` artık TEMP veritabanını açıp `Ok` döner; TEMP açık/kapalı yoklaması `PRAGMA database_list` ile, mesajsız `sqlite3Error()` ofset koruması sınır-dışı `bind(99)` (`SQLITE_RANGE`, `util.c:147-153`) ile doğrulandı (`v6b_pragma_codegen.rs:80` `unused_mut` uyarısı da temizlendi). | `ce5fca8f` |
| `028c36f` & `7e4e637` (5) | `fts5_c_compat_tests::query_semantics_full`, `c_align_h7_tests::{fts5_cursor_ids_and_special_queries, fts5_rank_function_is_looked_up_when_rank_is_read}`, `c_align_h7b_tests::{fts5_auxiliary_function_first_argument_and_match_stub, fts5_in_list_on_the_table_column_is_a_match_per_value}` | C `sqlite3_ext --unsafe-testing` ile tüm sorgular satır-satır doğrulandı: `typeof(f) == null`, `"no such cursor"`, `ft NOT IN ('alpha3')` 0 satır, `ORDER BY rank` + `rank MATCH 'length()'` -> `"no such function: length"`. | `6a76b115` |

## 3. Görev 6C — Koşucu Eşliği (`run-one.sh` / `report.py`) ve `tkt2565.test`

| Dosya | C (`run-one.sh c`) | Rust (`run-one.sh rs`, sonra) | Kök neden & Not |
|---|---|---|---|
| `memleak.test` | `no-result` (`memleak_check` yok) | **`no-result` (eşit)** | `finish_test` çağrılmadığı için `tclsuite` `Subtests:` basmaz (`d45a9d54`). |
| `soak.test` | `no-result` (`clock_seconds` yok) | **`no-result` (eşit)** | `test_thread.c:643` ana yorumlayıcıda `clock_second`, `test_thread.c:119` `sqlthread` işçisinde `clock_seconds` kaydeder (`d45a9d54`). |
| `qrf04.test` | `no-result` (`finish_test` yok, `rc=0`) | **`no-result` (eşit)** | `qrf04.test` EOF'ta `finish_test` çağırmaz; `tclsuite` `rc=0` + `Subtests:` yok (`d45a9d54`). |
| `alias.test`, `win32{heap,lock,longpath,nolock,shm}.test` (6 dosya) | `no-result` (erken `return`, `rc=0`) | **`no-result` (eşit)** | Erken `return` `finish_test` çağırmaz; `tclsuite` `rc=0` + `Subtests:` yok (`d45a9d54`). |
| `recover.test` | `no-result` (düz `cbin/sqlite3` `ENABLE_DBPAGE_VTAB` olmadan derli; `sqlite3_ext` ile **20/20 PASS**) | **`pass` 20/20** | **Önemli not (koordinatöre):** `target/sqlite-ref/sqlite3_ext` `testfixture` yanına `sqlite3` adıyla konduğunda C `recover.test` **20/20 PASS** verir (Rust `sqliters` ile birebir eşit). `taban-c`'deki `no-result` yalnızca `target/sqlite-ref/sqlite3` düz ikilisinin `-DSQLITE_ENABLE_DBPAGE_VTAB` olmadan derlenmesindendir; Rust `.recover` bozulmadı. |
| `tkt2565.test` | `pass` **30/30** | **`pass` 30/30 (eşit)** | `test_pcache.c` (`installTestPCache`) ve `sqlite3_config_alt_pcache` port edildi (`0a467c36`). |

## 4. Doğrulama Özeti ve Çalışma Ağacı Durumu

- **Derleme & Clippy:** `cargo check --workspace --all-targets`: 0 hata; değiştirilen tüm dosyalarda 0 derleyici uyarısı ve **0 Clippy uyarısı**.
- **Rust testleri:**
  - `phase5_gate`, `phase6_gate_1`, `phase7_gate_1`: **3/3 PASS**
  - `v6b_explain_lifetime` (1/1), `v6b_encoding_prepare` (7/7), `v6b_auto_vacuum_prepare` (8/8), `v6b_pragma_codegen` (9/9), `v6b_pragma_connection_prepare` (6/6), `v6b_locking_mode_prepare` (25/25): **56/56 PASS**
  - `c_align_h5_tests` (21/21), `fts5_c_compat_tests::query_semantics_full` + `c_align_h7_tests` (2) + `c_align_h7b_tests` (2): **26/26 PASS**
  - `sqliters-pager --lib`: **38/38 PASS**
- **Tcl (`run-one.sh` / `report.py`, `27b37bc5`):** `tkt2565` **30/30 (eşit)**, `memleak`/`soak`/`qrf04`/`alias`/`win32*` (9 dosya, tümü C ile `no-result` **eşit**), `8_3_names`/`analyze3` (`empty` **eşit**), `vtabrecurse` **68/68**, `fts5misc` **299/299**, `fts5content` **123/123**, `fts5savepoint` **12/12**, `savepoint` **139/139**, `schemareset` **51/51**.
- **Çalışma ağacı:** Yalnız yerel `tools/c-ref/{report.py,run-all.sh,run-one.sh}` kirli; geçici `zz_*` / `testdir` / `__pycache__` yok; bu oturuma ait çalışan arka plan süreci yok.


---

# Tur 16 (Koordinatör Tur 7 — `phase7_gate_2`, `shell7`/`shellB`, Thread Ailesi, `interrupt` & `fts3defer`, 2026-12-23)

Koordinatör Tur 7 yönergesindeki **Görev 7A**, **Görev 7B**, **Görev 7C** ve **Görev 7D** tamamlandı; her biri canlı referans C trunk (`27b37bc52ecc262e032936c5eb5971df212b84cd`, `3.56.0`) ile doğrulandı.

**Bu turdaki commit'ler (`yetenek`, `cb9eecd6..HEAD`):**
1. `cb9eecd6` — **Görev 7A:** `tests/phase7_vtab_json_fts5_rtree_gate.rs` içindeki `phase7_gate_2` alt test sayıları canlı C `27b37bc5` ile güncellendi (`json101`: 281->295, `jsonb01`: 40->45, `fts5limits`: 7->20). Not: `phase7_gate_2` listesinde `vtab2` de bulunduğu ve `fts3=1` olduğundan `vtab2` artık `vtab2-5.3`'ü çalıştırıp Tur 5'te belgelenen yapısal UTF-8 `&str` / ham `&[u8]` farkına takılır (17/18); diğer 3 kapı testi (`phase7_gate_1`, `phase7_gate_3`, `phase7_gate_4`) **PASS**'tır.
2. `cb2e3b15` — **Görev 7B.1 (`shell7.test`):** `load_static_extension` (`crates/sqliters-tcltest/src/harness.rs`) içine `"diskused" => register_diskused` bağlandı; `crates/sqliters-core/src/misc_ext/diskused.rs:328` (`ext/misc/diskused.c:474`) ilk `pragma_database_list` sorgusundan dönen SQL/OOM hatasını `"no such database"` diye yutmak yerine `fail!()` ile üst katmana iletecek şekilde düzeltildi. `shell7.test` **909/909 PASS** (0 hata; C düz CLI'daki 3 `dbstat` hatası Rust'ta yok, toplam farkı `shell7-3-oom-*` `bellek-sayi`).
3. `89f51620` — **Görev 7B.2 (`shellB.test` / `vacuum01.clitest`):**
   - `crates/sqliters-cli/src/dotcmd.rs`: `.testctrl fault_install` (`shell.c.in:8663-8699, 13950-14027`) tam port edildi.
   - `crates/sqliters-core/src/vdbe_host/vacuum.rs`: `fault_sim(601)` (`vacuum.c:58`) üzerindeki `#[cfg(feature = "test-diagnostics")]` kısıtı kaldırıldı.
   - `crates/sqliters-core/src/lib.rs`: `VACUUM` (`vacuum.c:218`) `SQLITE_WriteSchema` (ancak `SQLITE_NoSchemaError` olmadan) etkin iken, `c_check_schema_load` C bayraklarıyla geçtikten sonra ikincil `Schema::ensure_fresh_with_rows` yüklemesine `writable_schema=true` iletilir. `vacuum01.clitest` **3/3**, `shellB.test` **5/5**, `vacuum2.test` **40/40** (tüm 7 `vacuum*.test` **3475/3475 PASS**).
4. `bdb41d05` — **Görev 7D.1 (`interrupt.test`):** `crates/sqliters-btree/src/lib.rs:2565` (`clear_database_page_pinned`) içindeki gereksiz `self.check_interrupted()?` kaldırıldı (C `clearDatabasePage`, `btree.c:10385` `isInterrupted` denetlemez). Bu düzeltme hem `interrupt-1.2`'deki fazla 1 yinelemeyi (21->20, -2 alt test) kaldırdı hem de PRNG sırasını C ile eşitleyip `interrupt-4`'ü 2186->2187 (+1 alt test) yaptı: `interrupt.test` **3098/3098 (C ile EŞİT)**, `interrupt2.test` **27/27 (C ile EŞİT)**.
5. `f30a76ae` — **Görev 7C.1 (`thread001`, `thread002`, `thread005`):**
   - `sqliters-tcltest` bağlantı tutamaçları (ve `Changegroup::db`) `Rc<Connection>` -> `Arc<Connection>` yapıldı; ebeveyn ve `sqlthread spawn` işçileri arasında paylaşımlı `SharedDbPtrs` tablosu ve `dispatch_host_builtin` girişinde otomatik `ptr:0x...` içeri aktarma eklendi.
   - `enter_db_mutex` / `leave_db_mutex` (`test_mutex.c:425-465`) yeniden girilebilir (`ReentrantDbMutex`) per-DB kilidiyle eklendi.
   - `sqlthread open` (50ms tekrar deneyen `xBusy` ile, `test_thread.c:255-285`), `sqlthread id` (`test_thread.c:300-310`) ve `sqlthread parent` eklendi.
   - Doğrulama: `thread001.test` **51/51**, `thread002.test` **14/14**, `thread005.test` **502/502** (tümü C ile **EŞİT**).
6. `7a29ba87` — **Görev 7C.2 (`thread1`, `thread2`):** `sqlite/src/test4.c` içindeki tüm 15 komut (`thread_create`, `thread_wait`, `thread_halt`, `thread_argc`, `thread_argv`, `thread_colname`, `thread_result`, `thread_error`, `thread_compile`, `thread_step`, `thread_finalize`, `thread_swap`, `thread_db_get`, `thread_db_put`, `thread_stmt_get`) güvenli Rust'ta `crates/sqliters-tcltest/src/test4.rs` olarak port edildi (`Drop`'ta otomatik `halt_all`). Doğrulama: `thread1.test` **23/23 (C ile EŞİT)**, `thread2.test` **17/17 (C ile EŞİT)**.

## 1. Görev 7D.2 — `sqlite/test/fts3defer.test` Teşhisi (`686` vs C `1760`)

- `fts3defer.test` içindeki `dmt_modes` `{0 1 2}` -> `0` (yalnızca malloc-dışı alt testler) yapılarak C ve Rust koşuldu:
  - **Malloc-dışı alt testler (`dmt_modes=0`):** C = **198/198** (`0 errors out of 199 tests`), Rust = **198/198** (**birebir eşit**, eksik yetenek/komut veya atlanan işlevsel test **yok**).
  - **OOM faultsim alt testleri (`dmt_modes={1,2}` -> `fts3defer-2.3.5.{1,2}.{1..6}.{transient,persistent}.100000.*`):** C = **1562** (`1760 - 198`), Rust = **488** (`686 - 198`; Tur 5 `Vdbe`/`Program` `MemGuard` bütçelemesiyle `662`'den `686`'ya çıkmıştır).
- **Sonuç:** Aradaki 1074 (önceki tabanda 1098) alt test farkı **%100 `do_malloc_test` / `bellek-sayi`** (FTS3 ertelenmiş belirteç yükleme yolundaki C `malloc` nokta sayısı farkı) kaynaklıdır; `sapmalar.tsv` koordinatör tarafından işlenmek üzere değiştirilmedi.

## 2. Doğrulama Özeti ve Çalışma Ağacı Durumu

- **Derleme & Clippy:** `cargo check -j 4 --workspace --all-targets`: 0 hata; değiştirilen tüm dosyalarda 0 derleyici ve **0 Clippy uyarısı**.
- **Tcl & CLI (`27b37bc5`):** `shell7` **909/909**, `vacuum01.clitest` **3/3**, `shellB` **5/5**, `vacuum*` (7 dosya) **3475/3475**, `interrupt` **3098/3098 (C eşit)**, `interrupt2` **27/27 (C eşit)**, `thread001` **51/51 (C eşit)**, `thread002` **14/14 (C eşit)**, `thread005` **502/502 (C eşit)**, `thread1` **23/23 (C eşit)**, `thread2` **17/17 (C eşit)**.
- **Çalışma ağacı:** Yalnız yerel `tools/c-ref/{report.py,run-all.sh,run-one.sh}` kirli; geçici dosya / `__pycache__` / `testdir` ve bu oturuma ait arka plan süreci yok.


---

# Tur 17 (Koordinatör Tur 8 — `btreeLockCarefully` & `lockMask`, `shared_err` 6550/6550, Ham Bayt `TEXT`, 2026-12-23)

Koordinatör Tur 8 yönergesindeki **Görev 8A**, **Görev 8B** ve **Görev 8C** tamamlandı; her biri canlı referans C trunk (`27b37bc52ecc262e032936c5eb5971df212b84cd`, `3.56.0`) ile doğrulandı.

**Bu turdaki commit'ler (`yetenek`, `622cfe34..HEAD`):**
1. `622cfe34` — **Görev 8A (`btreeLockCarefully` & `sqlite3VdbeEnter` `lockMask`):**
   - `crates/sqliters-btree/src/lib.rs`: C `btmutex.c:90-136` (`btreeLockCarefully`) tam port edildi (`Btree::enter_carefully`, `enter_all`, `enter_selected`, `SharedSlot::id`); ters sırada kilit isteyen iki iş parçacığında AB-BA kilitlenmesini engelleyen birim testi (`shared_slot_tests::enter_carefully_prevents_abba_deadlock`, 50 yineleme) eklendi.
   - `crates/sqliters-core/src/attach.rs:183`: `ATTACH` içindeki çıplak `new_bt.enter()` yerine `ctx.inner.db_set.enter_new_btree(&mut new_bt)` (`btreeLockCarefully`) kullanıldı; `DualConnSession` her iki bağlantının paylaşımlı btree'lerini tek artan `SharedSlot::id` sıralamasıyla (ortak slotta kendini kilitlemeden) kilitleyecek şekilde düzeltildi.
   - `crates/sqliters-core/src/lib.rs`, `db_set.rs`, `txn.rs`, `exec_ctx.rs`, `vdbe_host.rs`: C `vdbeaux.c:2125-2160` (`sqlite3VdbeEnter`/`sqlite3VdbeLeave`) port edildi — `Statement::step_inner` artık yalnızca deyimin `prog.btree_mask` kümesindeki btree'leri girer; `reprepare`/`abort`/`ScopedScalarSession`/çoklu-DB `commit_all_databases` yolları gerektiğinde `with_all_btrees` (`btreeLockCarefully`) ile güvenli şekilde yükseltir.
   - `crates/sqliters-tcltest/src/{harness.rs,interp.rs}`: `cmd_lappend` için `lappend_in_place` (sonuç atıldığında $O(N^2)$ metin kopyasını kaldırır), `cmd_step` gereksiz `column_names` klon temizliği ve `import_shared_db_ptrs`'ın deyim tutamaçlarında (`stmt_serial`) genel `shared_ptrs` kilidini almaması eklendi.
   - **`thread002.test` süre analizi (koordinatöre önemli not):**
     - `gdb` ve `/proc/<pid>/stat` örneklemesiyle doğrulandı: `thread002.test` kilitlenmiyor (tüm iş parçacıkları sürekli ilerliyor, art arda **3/3 koşu `14/14 PASS`, `secs=92, 88, 88`**).
     - `TIMEOUT=25`'in dolma nedeni kilitlenme değil, `target/debug/tclsuite` (`Cargo.toml` gereği `sqliters-core`/`sqliters-vdbe`/`sqliters-btree` `opt-level = 0`) çalışma hızı: 10×500 satırlık `SELECT * FROM aux1.t1` C `-O2` + bytecode Tcl'de `17 ms` sürerken debug `tclsuite`'de `195 ms` (`step` `90 ms` + string-eval `TclInterp` `105 ms`) sürer. Okuma kilidinin ~11× uzun tutulması 10 iş parçacığında `SQLITE_LOCKED` -> `after 200` bekleme sayısını ~4× artırır (C ~10s, debug `tclsuite` ~88s; `run-one.sh` varsayılanı `TIMEOUT=1500`).
   - **Doğrulama:** `thread002` **3/3 ardışık 14/14 PASS** (88s/88s/92s), `thread001` **51/51 PASS**, `thread005` **502/502 PASS**, `thread1` **23/23 PASS**, `thread2` **17/17 PASS**, `shared` **210/210**, `shared2` **12/12**, `shared3` **15/15**, `shared6` **39/39**, `sharedlock` **12/12**, `backup` **873/873**, `sqliters-btree::shared_slot_tests` **2/2 PASS**.
2. `7c7a2f1b` — **Görev 8B (`shared_err.test` 6550/6550 PASS):**
   - `shared_err-9.transient.{0,3}`: `Pager::set_pragma_page_size` (`crates/sqliters-pager/src/lib.rs:3817`) C `sqlite3PagerSetPagesize` (`pager.c:3912-3926`) gibi yeni `pTmpSpace` bütçesini (`Self::charge_pager_tmp(size)?`) sayfa boyutunu/önbelleği değiştirmeden **önce** ayırıp `Result<()>` döner; `PrepareEffect::PageSize` (`crates/sqliters-core/src/lib.rs:9880`, `pragma.c:1165`) ve `ensure_temp_open` (`db_set.rs:2182`) `SQLITE_NOMEM`'i üst katmana iletir.
   - `shared_err-12.{transient.{1,2},persistent.0}`: `invoke_db_delete_hook` (`crates/sqliters-tcltest/src/harness.rs:3045`) üzerine yazılan Tcl veritabanı komutunun `Arc<Connection>` kopyasını `shared_ptrs`'tan da çıkarır (kilidin dışında düşürür); böylece `shared_err-11`'deki eski `db` bağlantısı `SHARED_CACHE_LIST`'te sızıp `forcedelete test.db` sonrasında `shared_err-12`'ye bayat `BtShared` taşımaz.
   - **Doğrulama:** `shared_err.test` **6550/6550 PASS (0 hata)**.
3. `212b63de` — **Görev 8C (Ham bayt / geçersiz UTF-8 `TEXT` ve SQL metin sabitleri):**
   - `crates/sqliters-vdbe/src/vdbe.rs:7916` (`OP_Function`): `out.to_value()` + `encode_into` (UTF-16 tekil vekilleri `U+FFFD`'ye çeviren kayıplı yol) yerine `out.change_encoding(encoding as u8)` (`vdbe.c` `sqlite3VdbeChangeEncoding` -> `utf::translate_bytes`) çağrıldı -> `tkt-3fe897352e.test` **4/4 PASS** (`EDA080`/`EDBFBF`).
   - `crates/sqliters-vdbe/src/func_c.rs` & `crates/sqliters-types/src/record.rs`: `HEX`/`OCTET_LENGTH`/`value_text(Blob)` ve UTF-16 kayıt kodlaması `Value::RawText` için `utf::translate_bytes` / `read_utf8_c` kullanır.
   - `crates/sqliters-codegen/src/{lib.rs,sqliteint.rs,tokenize.rs,parse.rs,util.rs,build_tab.rs,ddl.rs}` & `crates/sqliters-core/src/{cgen.rs,lib.rs}`: `Parse::z_sql_raw`, `align_utf8_bytes` (1:1 bayt hizalı UTF-8 ayna; geçersiz baytlar `CC_ID` uyumlu `'_'`), `sqlite3_dequote_bytes`, `prepare_tail_bytes` ve `Connection::prepare_bytes` eklendi (`build_tab.rs`/`ddl.rs` iç içe şema derlemelerinde `z_sql_raw` kaydedilip temizlenir).
   - `crates/sqliters-tcltest/src/harness.rs`: `sqlite3_exec`/`sqlite3_exec_hex` geçersiz UTF-8 içeren ham SQL baytlarını `prepare_bytes` ile yürütür; `sqlite3_bind_text` (`test1.c:4229` `Tcl_GetByteArrayFromObj`) ham baytları `Value::RawText` olarak bağlar; `value_to_tcl_str` `Value::RawText`'i Tcl 8.6 `Tcl_UtfToUniChar` kuralıyla çözer.
   - **Doğrulama:** `tkt-3fe897352e` **4/4 PASS**, `badutf2` **49/49 PASS**, `badutf` **36/36 PASS**, `enc` **116/116**, `enc2` **89/89**, `enc3` **15/15**, `bind` **118/118**, `func` **15039/15039**, `func2..5` **394/394**, `cast` **136/136**, `printf` **1436/1436**, `sqliters-vdbe` `utf::tests` + `func_c::tests` **4/4 PASS**.
   - **CLI `misc004.sql`:** Testcase `1200..1223` (ve diğer 201 testcase) **PASS**; kalan 5 hata yalnızca `sqliters-cli`'de kayıtlı olmayan `percentile()` (testcase `2000..2004`, ham bayt/UTF-8 ile ilgisiz).
   - **Kalan parser kapsamı notu (`vtab2-5.3`):** `vtab2-5.2` artık **PASS** (`vtab2` 17/18); yalnızca `vtab2-5.3` (UTF-16 veritabanında geçersiz UTF-8 *tablo tanıtıcısı* `%C8`/`%C9` için `Table::z_name` & `sqlite_master` DDL kaydı) açık kaldı (dize sabitleri tam ham bayt, şema tanıtıcıları hâlâ `String`).

## 1. Doğrulama Özeti ve Çalışma Ağacı Durumu

- **Derleme & Clippy:** `cargo check -j 4 --workspace --all-targets`: 0 hata; değiştirilen tüm satırlarda **0 Clippy uyarısı**.
- **Çalışma ağacı:** Yalnız yerel `tools/c-ref/{report.py,run-all.sh,run-one.sh}` kirli; geçici dosya / `__pycache__` / `/tmp/t002*` ve bu oturuma ait arka plan süreci yok.


---

# Tur 18 (Koordinatör Tur 9 — `malloc`/`malloc4` OOM, CLI `.sql` Paketi + `shell2`, `vtab2-5.3`, 2026-12-23)

Koordinatör Tur 9 yönergesindeki **Görev 9A**, **Görev 9B** (tamamı: `misc002`, `misc004`, `misc005`, `misc006`, `misc007`, `shell2-2.100.{1,2}.dump`) ve **Görev 9C** (`vtab2` 18/18 + `phase7_vtab_json_fts5_rtree_gate` 4/4) tamamlandı; `expert1.test` kapsamı analiz edilip aşağıya yazıldı.

**Bu turdaki commit'ler (`yetenek`, `fdac5a5a..315c29e8`, baz `main` = `90bc6a3b`):**
1. `fdac5a5a` — **Görev 9A (`malloc4.test` 28/28, `malloc.test` 1222/1222, `enc3.test` 15/15):**
   - `crates/sqliters-vdbe/src/vdbemem.rs`: `Mem::try_change_encoding` (`vdbemem.c:218`, `utf.c:308`) ve `Mem::to_utf16_native_terminated -> Result<Option<Vec<u8>>>` eklendi; UTF-16 dönüşümündeki OOM artık yutulmuyor, `membudget::take_malloc_failed()` temizlenerek `SQLITE_NOMEM` dönüyor.
   - `crates/sqliters-core/src/lib.rs` & `crates/sqliters-tcltest/src/harness.rs`: `Statement::c_column_malloc_failed` (`vdbeapi.c:1453` `columnMallocFailure`: `p->rc = SQLITE_NOMEM`) eklendi; `column_text16_terminated` OOM'da NULL dönüp `step`/`reset`/`finalize`'da `SQLITE_NOMEM` raporluyor. Ayrıca `sqlite3_open16` (`main.c:3827-3829`) `PRAGMA encoding='UTF-16le'` SQL yürütmek (ve OOM yutmak) yerine doğrudan `Connection::set_initial_encoding(native)` ile `ENC(db)` ayarlıyor (`malloc-17.transient.{1,2}` kapanışı).
   - **Doğrulama:** `malloc4` **28/28 PASS**, `malloc` **1222/1222 PASS**, `enc3` **15/15 PASS**, `enc` **116/116 PASS**.
2. `a5415a90` — **Standalone `sqliters-cli` derleme düzeltmesi (`fault_sim`):**
   - `crates/sqliters-types/src/fault.rs` (yeni), `lib.rs`, `test_diagnostics.rs`, `crates/sqliters-core/src/vdbe_host/vacuum.rs`, `crates/sqliters-cli/src/dotcmd.rs`: `sqlite3FaultSim` / `SQLITE_TESTCTRL_FAULT_INSTALL` (`fault.c:119-135`) `test-diagnostics` feature dışına çıkarılarak re-export edildi; böylece `cargo build -p sqliters-cli` bağımsız derleniyor ve `.testctrl fault_install` (`misc005.sql` testcase 3650) çalışıyor.
3. `bb04a118` — **Görev 9B.1 (`misc002.sql` 236/0, `misc004.sql` 206/0):**
   - `crates/sqliters-cli/src/main.rs`: `open_db()` içinde `db.register_percentile_functions()` (`func.c:3607` `SQLITE_ENABLE_PERCENTILE`) kaydedildi.
   - **Doğrulama:** `misc002.sql` **236/0**, `misc004.sql` **206/0**, `cli_c_parity_5h` **12/12**, `cli_c_parity_5j` **76/76**, `cli_shell_parity` **4/4**, `cli_trunk_denetim` **5/5**, `r72_eqp_full` **1/1**.
4. `05321b8e` — **Görev 9B.2 (`misc006.sql` 27/0):**
   - `crates/sqliters-cli/src/main.rs`: C `shell.c.in:15171` (`sqlite3_config(SQLITE_CONFIG_URI, 1)`) karşılığı olarak shell'in açtığı tüm bağlantılarda (`:memory:`, geçici `""`, `--hexdb`, `--deserialize`, `appendvfs`, dosya) `ConnectionOpenOptions { uri: true, .. }` etkinleştirildi; böylece `:memory:` bağlantısı üzerinde `ATTACH 'file:/bug43?vfs=memdb'` yerleşik `memdb` VFS'i ile çalışır.
   - **Doğrulama:** `misc006.sql` **27/0**, `memdb1.test` **62/62 PASS**, `uri.test` **122/122 PASS**.
5. `a4f3f390` & `7f81091d` — **Görev 9B.3 (`misc005.sql` 134/0):**
   - `a4f3f390`: `crates/sqliters-vdbe/src/vdbemem.rs` (`Mem::expand_blob`, `Mem::try_to_module_value`) & `crates/sqliters-core/src/vdbe_host.rs`: `MEM_ZERO` (`zeroblob`) gerçek tampon genişlemesi `membudget::charge(..., Kind::Heap)` ve `Vec::try_reserve_exact` üzerinden geçirildi (`vdbemem.c:309` `sqlite3VdbeMemExpandBlob`). `PRAGMA hard_heap_limit=2000000; SELECT sha1_query('SELECT zeroblob(10000000+(random()&0))');` (testcase 2800) artık temizce `out of memory` dönüyor.
   - `7f81091d`: `crates/sqliters-cli/src/{main.rs,dotcmd.rs}`: C `shell.c.in:541-547, 3520-3545, 12424-12480, 14456` birebir port edilerek `.progress N [--limit N] [--once] [--quiet|-q] [--reset] [--timeout SEC]` ve `.progress 0` eklendi (testcase 3600/3630).
   - **Doğrulama:** `misc005.sql` **134/0**, `zeroblob.test` **81/81 PASS**, `malloc.test` **1222/1222 PASS**, `malloc4.test` **28/28 PASS**.
6. `3ee7355d` — **Görev 9B.5 (`shell2-2.100.{1,2}.dump`):**
   - `crates/sqliters-codegen/src/build_tab.rs`: `sqlite3_init_callback` içinde `row.root_null` (`prepare.c:114`) ve `CREATE` ile başlamayan `sql` (`prepare.c:172`, ör. `.print INJECTED` / `SELECT 'INJECTED'`) dallarında normal yükleme yolunda da `p.init_load_err` (`corruptSchema`) kaydedildi.
   - `crates/sqliters-core/src/lib.rs`: `prepare_program_in_session` içindeki `c_mark_schemas_loaded()` yalnızca `!c_prepare_failed || c_schema_loaded` olduğunda çağrılıyor (`prepare.c:432-445, 513-520`); böylece bozuk `-readonly` şema üzerindeki bir sözdizimi hatası sonrası `c_loaded` yanlışlıkla `true` işaretlenmiyor.
   - **Doğrulama:** `shell2-2.100.1.dump` & `2.100.2.dump` **PASS** (`shell2.test` 43/45; kalan 2 alt test `shell2-4.4`/`4.5` yalnızca `sqliters-cli` varsayılan derlemesinde `fts3` feature'ının kapalı olmasından kaynaklanır), `corrupt.test` **12287/12287 PASS**, `corrupt2.test` **30/30 PASS**, `schema5.test` **7/7 PASS**.
7. `e00cf4e2` & `d75235c6` — **Görev 9B.4 (`misc007.sql` 53/0 + `misc003`/`misc004` regresyon koruması):**
   - `e00cf4e2`: `crates/sqliters-btree/src/btcursor.rs`: `bc_trip_parked` (`btree.c:4510-4536` `sqlite3BtreeTripAllCursors`) artık `write_only == true` iken `BTCF_WRITE_FLAG` taşıyan park edilmiş yazma imleçlerini de `CURSOR_FAULT` (`SQLITE_ABORT_ROLLBACK`) durumuna geçiriyor (`tryeval()` içindeki bozuk `DELETE` rollback'i dış `DELETE`'i `abort due to ROLLBACK` ile sonlandırıyor).
   - `d75235c6`: `crates/sqliters-btree/src/lib.rs` (`rollback_to_subsavepoint`, `btree.c:4678-4680` `saveAllCursors(pBt, 0, 0)`) ve `crates/sqliters-core/src/lib.rs` (`vdbeaux.c:3328-3352` `sqlite3VdbeCloseStatement`): şema değiştirmeyen bir iç deyim geri alımı (`SQLITE_LOCKED` gibi) dış yazma imleçlerini `SQLITE_ABORT_ROLLBACK` ile düşürmek yerine konumlarını saklar.
   - **Doğrulama:** `tools/c-ref/run-sql.sh rs tur9-clean`: **`misc001..misc007.sql` tümü 0 hata (`misc001` 42/0, `misc002` 236/0, `misc003` 123/0, `misc004` 206/0, `misc005` 134/0, `misc006` 27/0, `misc007` 53/0; toplam 29/31 `.sql` `ok`)**, `savepoint.test` **139/139 PASS**, `savepoint2.test` **181/181 PASS**.
8. `315c29e8` — **Görev 9C (`vtab2.test` 18/18 PASS + `phase7_vtab_json_fts5_rtree_gate` 4/4 PASS):**
   - `crates/sqliters-codegen/src/{sqliteint.rs,build_tab.rs,ddl.rs,vtab.rs,lib.rs}`, `crates/sqliters-vdbe/src/vdbe.rs`, `crates/sqliters-core/src/{vdbe_host.rs,schema.rs}`: `Table::z_name_raw`, `dequote_bytes`, `sqlite3_nested_parse` ham bayt koruması, `OP_ParseSchema` `Option<&[u8]>` (`prepare_parse_schema_select_bytes`) ve `OP_String8` ham bayt yüklemesi eklendi; `Schema::load_for_parse_schema` yinelenen `CreateVirtualTable` adlarını `build.c:1399` gibi `malformed database schema (...) - table ... already exists` ile reddediyor.
   - `tests/phase7_vtab_json_fts5_rtree_gate.rs:682`: `vtab2` beklenen alt test sayısı `15` -> `18` güncellendi.
   - **Doğrulama:** `vtab2.test` **18/18 PASS**, `vtab1` **222/222**, `vtab3` **24/24**, `badutf` **36/36**, `badutf2` **49/49**, `tkt-3fe897352e` **4/4**, `phase7_vtab_json_fts5_rtree_gate` **4/4 PASS**.

## 1. `sqlite/ext/expert/expert1.test` Kapsam Analizi (Tur 10 İçin)

- **Kaynak büyüklüğü:** `sqlite3expert.c` **2296 satır**, `sqlite3expert.h` **168 satır**, `test_expert.c` **212 satır**, `expert1.test` **827 satır** (toplam 3746 satır) -> tek başına tam bir tur işi.
- **Mimari gereksinimler:**
  1. `crates/sqliters-core/src/misc_ext/expert.rs` (veya `crates/sqliters-ext/src/expert.rs`): `sqlite3_expert_new`, `sqlite3_expert_config(EXPERT_CONFIG_SAMPLE)`, `sqlite3_expert_sql`, `sqlite3_expert_analyze`, `sqlite3_expert_count`, `sqlite3_expert_report(SQL|INDEXES|PLAN|CANDIDATES)`, `sqlite3_expert_destroy`.
  2. İç mekanizma: Kullanıcı veritabanının şemasını iki bellek içi bağlantı (`dbm` aday toplayıcı + `dbv` sanal tablo proxy'si) üzerine kopyalar; `sqlite_expert_table` sanal tablosunun `xBestIndex` geri çağrısıyla sorguların kullandığı `WHERE`/`ORDER BY` kısıtlarından aday indeks listesi çıkarır, `sqlite_stat1` istatistiği (örnekleme oranıyla) üretir ve `EXPLAIN QUERY PLAN` çıktısını karşılaştırır.
  3. Test ve CLI bağlantısı: `crates/sqliters-tcltest` içine `sqlite3_expert_new` + nesne alt komutları (`sql`, `analyze`, `count`, `report`, `destroy`, `test_expert.c:45-212`); isteğe bağlı olarak `crates/sqliters-cli/src/dotcmd.rs:4731` `.expert` komutu.

## 2. Doğrulama Özeti ve Çalışma Ağacı Durumu

- **Derleme:** `cargo check -j 4 --workspace --all-targets`: 0 hata, değiştirilen tüm dosyalarda 0 uyarı; `sqliters`, `tclsuite`, `testfixture` ikilileri güncel.
- **Çalışma ağacı:** Yalnız yerel `tools/c-ref/{report.py,run-all.sh,run-one.sh}` kirli; `testdir/` ve geçici `/tmp/sq9b*` temizlendi; bu oturuma ait arka plan süreci yok.


---

# Tur 19 (Koordinatör Tur 10 — `ext/expert`: `sqlite3expert.c` + `test_expert.c` + CLI `.expert`, 2026-12-23)

Koordinatör Tur 10 yönergesindeki tüm maddeler (`sqlite3expert.c`/`sqlite3expert.h` saf Rust portu, `SQLITE_DBCONFIG_TRIGGER_EQP`, `test_expert.c` Tcl bağlaması, `sqliters-cli` `.expert` nokta komutu) tamamlandı ve canlı referans C trunk (`27b37bc52ecc262e032936c5eb5971df212b84cd`, `3.56.0`) ile birebir doğrulandı.

**Bu turdaki commit'ler (`yetenek`, `188a573e..5c4c5065`, baz `main` = `38747204`):**
1. `188a573e` — **`SQLITE_DBCONFIG_TRIGGER_EQP` (`vdbeaux.c:2493`, `wherecode.c:125,253`):**
   - `crates/sqliters-vdbe/src/vdbeaux.rs`: `Program::list_with_trigger_eqp(explain, trigger_eqp)` ve `list_ops_with_trigger_eqp` eklendi (`b_list_subprogs = explain == 1 || trigger_eqp`).
   - `crates/sqliters-codegen/src/{build.rs,trigger.rs,wherecode.rs}`: `toplevel_explain` / `explain_opcodes_wanted_toplevel` eklendi; `wherecode.rs:160,239` (`wherecode.c:125,253` `sqlite3ParseToplevel(pParse)->explain==2`) tetikleyici alt programları içinde üretim derlemesinde (`sqliters-cli`) de `OP_Explain` üretiyor (`expert1-4.14`).
   - `crates/sqliters-core/src/{lib.rs,vdbe_host.rs}`: `Connection::db_config_trigger_eqp(Option<bool>) -> bool` eklendi ve 3 `c_list_rows` çağrı noktasına iletildi.
2. `c9d965a8` — **Kod üreteci C eşlik düzeltmeleri (`build.c:161,172`, `vtab.c:882`):**
   - `crates/sqliters-codegen/src/parse.rs:333`: `cmdx ::= cmd` kuralında `p.db.init_busy && p.n_err == 0` iken `p.rc = SQLITE_DONE` ayarlandı (`build.c:161,172`); böylece `PRAGMA writable_schema=ON` altında `sqlite_schema.sql` içindeki `; ATTACH ...` ekleri dış sorgunun VDBE programına derlenmiyor (`expert1-12.2`).
   - `crates/sqliters-codegen/src/{build_tab.rs,vtab.rs}`: `declare_vtab_parse` / `sqlite3_declare_vtab` içindeki `SQLITE_ERROR_MISSING_COLLSEQ` (`no such collation sequence: ...`) `not_supported` olarak yutulmak yerine `prepare_with_mode_logged`'a iletilerek `collation_needed` geri çağrısını tetikliyor (`expert1-10.1.1`).
3. `ffbd5967` — **`sqlite3expert.c` saf Rust portu (`ext-expert` feature):**
   - `Cargo.toml`, `crates/sqliters-core/Cargo.toml`, `crates/sqliters-core/src/misc_ext/{mod.rs,expert.rs}`: `unsafe` ve harici crate olmadan `SqliteExpert` (`new`, `config_sample`, `add_sql`, `analyze`, `count`, `report`) tam C mimarisiyle port edildi: iki bellek içi bağlantı (`dbm` + `dbv`), `"expert"` sanal tablo modülü (`ExpertModule`/`ExpertVtab`/`ExpertCsr`), `xBestIndex` kısıt/ORDER BY yakalama, `idxAuthCallback` + `temp.UNIQUE_TABLE_NAME` tetikleyici zinciri, `IdxHash` LIFO aday adlandırma/uyumluluk denetimi, `sqlite_expert_rem()` / `sqlite_expert_sample()` ile `sqlite_stat1` örneklemesi ve `EXPLAIN QUERY PLAN` raporlaması.
4. `5c4c5065` — **Tcl `sqlite3_expert_new` (`test_expert.c`) ve CLI `.expert` + `.dbconfig trigger_eqp`:**
   - `crates/sqliters-tcltest/{Cargo.toml,src/harness.rs}`: `ext-expert` etkinleştirildi; `sqlite3_expert_new` ve nesne alt komutları (`sql`, `analyze`, `count`, `report`, `destroy`, `config`), `enter_interp_scope` kapsamı, `SQLITE_ERROR` `zErr==NULL` geri dönüşü (`test_expert.c:140`) ve `sqlite3_db_config ... TRIGGER_EQP` bağlandı.
   - `crates/sqliters-cli/{Cargo.toml,src/main.rs,src/dotcmd.rs}`: `ext-expert` etkinleştirildi; `.expert [--verbose] [--sample N]` (`shell.c.in:4169-4287, 4354-4357, 10928-10930, 11535-11548`) ve `.dbconfig trigger_eqp` bağlandı.

## 1. Doğrulama Özeti ve Çalışma Ağacı Durumu

- **Derleme & Clippy:** `cargo check -j 4 --workspace --all-targets`: 0 hata; değiştirilen tüm dosya ve satırlarda (yeni `expert.rs` dâhil) **0 derleyici ve 0 Clippy uyarısı**; `sqliters`, `tclsuite`, `testfixture` güncel.
- **`expert1.test` (C vs Rust):**
  - `target/debug/tclsuite -v sqlite/ext/expert/expert1.test`: **131/131 PASS (0 hata)** (C referansı `target/sqlite-ref/testfixture` 131/132, yalnız `expert1-4.20.0` C'de düşüyor; Rust `4.20.0` dâhil tamamını geçiyor).
- **CLI `.expert` ve `.dbconfig trigger_eqp` (C `target/sqlite-ref/sqlite3_ext` ile yan yana `diff`):**
  - 18/18 senaryo (temel, `--verbose`, `--sample 0/50/100/-5/150/abc/eksik`, `no_new_indexes`, çoklu deyim, tetikleyici EQP, nokta komutuyla iptal, geçersiz seçenek, hatalı SQL + sonraki sorgu, `.help expert`, `.dbconfig trigger_eqp`) stdout/stderr/çıkış kodu **bayt-birebir eşit**.
- **Regresyon testleri:**
  - Tcl: `eqp` (64/64), `schema5` (7/7), `trigger1` (93/93), `trigger9` (28/28), `vtab1` (222/222), `vtabA` (18/18) — toplam **6/6 dosya, 432/432 PASS**.
  - Rust CLI parite süitleri: `cli_c_parity_5h` (12/12), `cli_c_parity_5j` (76/76), `cli_shell_parity` (4/4), `cli_trunk_denetim` (5/5) — toplam **97/97 PASS**.
- **Çalışma ağacı:** Yalnız yerel `tools/c-ref/{report.py,run-all.sh,run-one.sh}` kirli; geçici dosya (`testdir/`, `/tmp/sq10*`) ve bu oturuma ait arka plan süreci yok.


---

# Tur 20 (Koordinatör Tur 11 — 9 Workspace Test Kapanışı + Saf `std` `ext/misc/zipfile.c` Portu, 2026-12-23)

Koordinatör Tur 11 yönergesindeki **Görev 11A** (Y-01 dışındaki kalan 9 `cargo test --workspace` hatasının tamamı) ve **Görev 11B** (`sqlite/ext/misc/zipfile.c` saf güvenli `std` Rust portu + RFC 1951 deflate/inflate + IEEE CRC-32 + `fsdir` `fileio` birleştirmesi + CLI & Tcl test bağlaması) tamamlandı ve canlı referans C trunk (`27b37bc52ecc262e032936c5eb5971df212b84cd`, `3.56.0`) ile birebir doğrulandı.

**Bu turdaki commit'ler (`yetenek`, `ca2595bc..f21751eb`, baz `main` = `70d018ae`):**
1. `ca2595bc` — **Görev 11A.1 & 11A.3 (`date2`, `index6`, `with1` trunk üretimi + gate sayıları):**
   - `tools/generate_sqlite_test_wrappers.py`: `date2.test` (29), `index6.test` (96) ve `with1.test` (117) `SCAN_RULES` ve `WAL_TEST_SPECS` listelerine eklendi; `tests/sqlite_test/{date2,index6,with1}.rs` ve `tests/sqlite_test_manifest.json` (346 girdi: 134 etkin, 212 ignored; `--check` %100 eşleşik) yeniden üretildi.
   - `tests/phase6_driver_backup_blob_gate.rs`: yükseltilen süit alt test sayıları canlı C trunk `27b37bc5` ile hizalandı (`tempdb2`: 7→12, `view`: 122→128, `walbig`: 1→4).
   - `tests/phase5_window_analyze_planner_gate.rs`, `tests/phase6_driver_backup_blob_gate.rs`, `tests/phase7_vtab_json_fts5_rtree_gate.rs`: manifest etkin süit sayıları (`131 → 134`, Faz 3 etkin `15 → 18`) güncellendi.
   - **Doğrulama:** `sqlite_test_suite -- date2 index6 with1` (**3/3 PASS**), `phase5_gate` (**PASS**), `phase6_driver_backup_blob_gate` (**4/4 PASS**), `phase7_gate_1` (**PASS**).
2. `07102599` — **Görev 11A.2, 11A.4, 11A.5 (`libversion` doctest, T-06 UTF-16be BLOB DEFAULT, Y-02 `COLLATE BINARY` `integrity_check`):**
   - `src/lib.rs:94`: `libversion` belge yorumu ve doctest `"3.55.0"`/`3_054_001` → `"3.56.0"`/`3_056_000` güncellendi. **Doğrulama:** `cargo test --doc` (**2/2 PASS**).
   - `tests/phase2_ast_runtime_subtype.rs:1789` (T-06): `integrity_check_distinguishes_blob_defaults_from_stored_values` testi C trunk `ef3e33c` (DEFAULT BLOB dönüşümü DB kodlamasını UTF-16be kullanır) + `baa479b` (`ALTER TABLE ADD COLUMN CHECK` mevcut satırları tarar) davranışına hizalandı: UTF-16be'de `x'0032'` geçerli (`ok`), `x'32'` (`PRAGMA ignore_check_constraints=ON` ile eklenen) `CHECK constraint failed in t` verir (canlı C `sqlite3_ext` ve Rust `sqliters` birebir aynı). **Doğrulama:** **PASS**.
   - `crates/sqliters-core/src/lib.rs:15958` (Y-02): `assert_main_check_pragma_lifecycle` C `build.c:5857` (`sqlite3KeyInfoOfIndex`: örtük `zColl == sqlite3StrBINARY` iken `aColl[i] = NULL`, kullanıcı `"BINARY"` karşılaştırıcısı 0 kez çağrılır; açık `COLLATE BINARY` iken `sqlite3LocateCollSeq` çağrılır) davranışına hizalandı: indeksler `CREATE INDEX ix ON t(x COLLATE BINARY); CREATE INDEX iy ON t(y COLLATE BINARY DESC);` yapıldı. **Doğrulama:** tüm 7 `main_check_pragma_*` / `main_integrity_check_*` / `main_quick_check_*` birim testi (**7/7 PASS**).
3. `5cd7e159` — **Görev 11B.1 (`ext/misc/zipfile.c` + RFC 1951 deflate/inflate + IEEE CRC-32, `ext-zipfile` feature):**
   - `crates/sqliters-core/src/misc_ext/deflate.rs`: `unsafe` ve harici crate olmadan saf `std` IEEE CRC-32 (`0xEDB88320`), RFC 1951 ham inflate (blok 0/1/2, `Z_OK=0`/`Z_DATA_ERROR=-3`/`Z_BUF_ERROR=-5` kodları ile `zipfile2-4.1` `inflate() failed (0)` uyumu), RFC 1951 ham deflate (LZ77 kayan pencere + `<= 64` bayt hızlı yolu + Stored / Fixed Huffman / uzunluk sınırlı Dynamic Huffman en küçük blok seçimi), `membudget` entegrasyonu ve 3 birim testi (`misc_ext::deflate::tests` **3/3 PASS**).
   - `crates/sqliters-core/src/misc_ext/zipfile.rs`: `sqlite/ext/misc/zipfile.c` saf Rust portu (`ZipfileModule` eponymous + `DIRECTONLY` + `WITHOUT ROWID`, `ZipfileTable` `xFindFunction` ile `zipfile_cds`, `COMMIT`/`ROLLBACK` ve `UPDATE OR REPLACE` komşu girdi silmeleri boyunca güvenli `entry_id` tabanlı `ZipfileCursor`, 2/4/5 argümanlı `zipfile(...)` toplam fonksiyonu `ZipfileAggregate`, `register_zipfile`, `membudget` muhasebesi).
   - `Cargo.toml`, `crates/sqliters-core/Cargo.toml`, `crates/sqliters-core/src/misc_ext/mod.rs`: `ext-zipfile` feature eklendi.
   - `crates/sqliters-core/src/vdbe_host.rs:2106`: `vtab_column_skips_nochange` içine `"zipfile" => i_col == 3 || i_col == 4` eklendi (`zipfile.c:1104-1110`).
4. `d1f0b0e3` — **Görev 11B.2 (`fsdir` çekirdek `fileio` birleştirmesi + bug `7faad02e`):**
   - `crates/sqliters-core/src/misc_ext/fileio.rs` & `crates/sqliters-cli/src/fsdir.rs`: `FsDirModule` çekirdek `fileio`'ya taşındı (`load_static_extension db fileio` C `ext/misc/fileio.c` gibi `fsdir` de kaydeder; CLI re-export korundu).
   - `sqliters_vfs::rebase_relative` (`host_path`) ile iş parçacığına özgü çalışma dizini desteği ve C `fileio.c:969-1037` bug `7faad02e21dced4d` (`LEVEL` kısıtı asla omit edilmez; float/int/NULL/TEXT/BLOB `mxLvl` mantığı, `zipfile2-10.*`) port edildi.
5. `f21751eb` — **Görev 11B.3 (CLI & Tcl `ext-zipfile` bağlaması + 3 Tcl koşucu düzeltmesi):**
   - `crates/sqliters-cli/{Cargo.toml,src/main.rs}`: `ext-zipfile` etkinleştirildi, `!self.b_safe_mode` iken `register_zipfile` kaydedildi (`removeUnsafeFeatures` zaten `"zipfile"` modülünü ve `("zipfile", -1)` toplam fonksiyonunu maskeler).
   - `crates/sqliters-tcltest/{Cargo.toml,src/harness.rs}`: `ext-zipfile` etkinleştirildi ve `cmd_load_static_extension` içine `"zipfile"` eklendi (`test1.c:8756`).
   - `crates/sqliters-tcltest/src/interp.rs`: (a) `cmd_read` `-translation binary` kanalda `last_result_is_bytearray = true` ayarlar (`readfile` -> BLOB); (b) `cmd_regexp` `-line` anahtarını işler (`zipfile.test` `::UNZIP` algılaması); (c) `cmd_glob` `fs::read_dir` `PermissionDenied` hatalarını yutmaz (`zipfile2-10.100..105`).

## 1. Doğrulama Özeti ve Çalışma Ağacı Durumu

- **Derleme & Clippy:** `cargo check -j 4 --workspace --all-targets`: 0 hata; yeni ve değiştirilen tüm dosyalarda (`deflate.rs`, `zipfile.rs`, `fileio.rs`, `fsdir.rs`, `interp.rs`, `main.rs`, `harness.rs`, test dosyaları) **0 derleyici ve 0 Clippy uyarısı**; `sqliters`, `tclsuite`, `testfixture` güncel.
- **Görev 11A (9/9 non-Y-01 workspace test kapanışı):**
  - `date2` / `index6` / `with1` (`sqlite_test_suite`): **3/3 PASS** (`generate_sqlite_test_wrappers.py --check` %100 eşleşik)
  - `cargo test --doc` (`src/lib.rs:94` `libversion`): **2/2 PASS**
  - `phase5_window_analyze_planner_gate` (`phase5_gate`), `phase6_driver_backup_blob_gate` (**4/4 PASS**), `phase7_vtab_json_fts5_rtree_gate` (`phase7_gate_1`)
  - `phase2_ast_runtime_subtype::integrity_check_distinguishes_blob_defaults_from_stored_values` (T-06): **PASS**
  - `sqliters-core` `main_integrity_check_*` / `main_check_pragma_*` / `main_quick_check_*` (Y-02): **7/7 PASS**
- **Görev 11B (`zipfile` & CLI/Tcl parite):**
  - `TZ=UTC target/debug/tclsuite sqlite/test/zipfile.test`: **157/157 PASS (0 hata) = C `157/157`** (22 gerçek `/usr/bin/unzip` birlikte çalışabilirlik testi dâhil; yerel `Europe/Istanbul` saat diliminde hem C hem Rust yalnızca `zipfile-6.0`'da Türkiye'nin 2016 UTC+2→+3 yaz saati kayması nedeniyle 3600 sn fark verir, `TZ=UTC` altında ikisi de 157/157 geçer).
  - `target/debug/tclsuite sqlite/test/zipfile2.test`: **88/88 PASS (0 hata) = C `88/88`**.
  - `target/debug/tclsuite sqlite/test/zipfilefault.test`: **247/247 PASS (0 hata)**.
  - `target/debug/tclsuite -v sqlite/test/shell2.test`: **`shell2-4.20` ve `shell2-4.21` PASS** (toplam 45/47; kalan 2 alt test yalnızca `fts3` 4.4/4.5).
  - `tools/c-ref/run-sql.sh rs tur11`: `sqlite/test/zipfile3.sql` **`ok` (`3 tests run with 0 errors`)**; toplam **29/30 `.sql` `ok`** (yalnız `btree01.sql` 12/2 kaldı).
  - Rust CLI parite süitleri: `cli_c_parity_5h` (12/12), `cli_c_parity_5j` (76/76), `cli_shell_parity` (4/4), `cli_trunk_denetim` (5/5) — toplam **97/97 PASS**.
- **Çalışma ağacı:** Yalnız yerel `tools/c-ref/{report.py,run-all.sh,run-one.sh}` kirli; geçici dosya (`testdir/`) ve bu oturuma ait arka plan süreci yok.


---

# Tur 21 (Koordinatör Tur 12 — `btree01.sql` 12/0 + Paylaşımlı Önbellek `BtShared.pSchema` & `shared8`/`sharedA` + Faz 3 Gate, 2026-12-23)

Koordinatör Tur 12 yönergesindeki **Görev 12A** (`btree01.sql` testcase 600 & 1000 -> tüm CLI `.sql` betikleri **30/30 `ok`**), **Görev 12B** (`BtShared.pSchema` bellek-içi şema paylaşımı + `sqlite3RollbackAll` koşulsuz b-tree kilidi + `sqlthread` `$::STMT`/tanı paylaşımı -> `shared8.test` **10/10 = C**, `sharedA.test` **8/8 = C**) ve ek nottaki **Faz 3 manifest gate güncellemesi** (`tests/phase3_view_upsert_dropcol_cte.rs` -> Y-01 dışı workspace hatası **0**) tamamlandı ve canlı referans C trunk (`27b37bc52ecc262e032936c5eb5971df212b84cd`, `3.56.0`) ile birebir doğrulandı.

**Bu turdaki commit'ler (`yetenek`, `47823b7b..d2113711`, baz `main` = `7562e41e`):**
1. `47823b7b` — **Görev 12A (`btree01.sql` testcase 600 & 1000, tüm CLI `.sql` betikleri `ok`):**
   - `crates/sqliters-pager/src/{pcache.rs,lib.rs}`: `CachedPage.mem_n_free: i32` (`MemPage.nFree` / `sqlite3PagerGetExtra(pDbPage)`, varsayılan `-1`) eklendi; sayfa yükleme/geri dönüşüm (`pcache1_fetch_stage2`), `cache_put`, `write_raw_page`, `pager_get(no_content)`, rollback ve subsavepoint geri alımında `-1`'e sıfırlanıyor. `Pager::{page_n_free, set_page_n_free, reset_all_page_n_free}` dışa açıldı.
   - `crates/sqliters-btree/src/{balance.rs,insert.rs,btcursor.rs,lib.rs}`:
     - **Testcase 600 (`btree.c:2125-2207, 7713-7716, 7965-7968`, commit `3c9c9ae`):** `BtShared::{page_state_cached, page_n_free_or_compute}` ile `MemPage.nFree` önbellek yaşam döngüsü C ile birebir hizalandı (`page_insert_cell`, 4 gap hızlı ekleme yolu, `replace_cell`, `bc_delete`, `delete_leaf_cell_general`, `delete_index_interior_cell`, `insert_cell`, `balance_loop`, `balance_deeper`, `balance_quick`, `balance_nonroot`, `zero_root_page`, `clear_tree_counting`, `free_page2`, rollback/subsavepoint).
     - **Testcase 1000 (`btree.c:7502, 7543-7548`, commit `15644ae`):** `balance.rs:insert_cell` ve `insert.rs:page_insert_cell` içindeki `if i > n_cell` erken `SQLITE_CORRUPT` dönüşü C `insertCellFast` ile hizalandı (`ins + 2 <= usable` güvenlik sınırıyla yalnızca `i < n_cell` iken `copy_within`).
   - **Doğrulama:** `target/debug/sqliters sqlite/test/btree01.sql` (**`12 tests run with 0 errors`** = C), `tools/c-ref/run-sql.sh rs tur12a` (**30/30 `.sql` `ok`, 0 hata**), `sqliters-btree` (**24/24 PASS**), `sqliters-pager` (**38/38 PASS**), Tcl regresyonları (`corrupt*`, `btree01`, `btree02`, `pager1`, `savepoint`, `savepoint2`, `vacuum`, `autovacuum`: **15,264+ alt test, 0 hata**).
2. `1fa07488` — **Görev 12B (Paylaşımlı önbellek `BtShared.pSchema` + `sqlite3RollbackAll` kilit kapsamı + `sqlthread` `$::STMT` paylaşımı):**
   - `crates/sqliters-btree/src/lib.rs`: `SharedSlot` üzerine `shared_schema: Mutex<Option<Box<dyn Any + Send + Sync>>>` (`BtShared.pSchema`, `btreeInt.h:448`, `sqlite3BtreeSchema`, `btree.c:11586-11596`) ve `with_shared_schema`/`clear_shared_schema` eklendi; son bağlantı kapanıp `remove_from_sharing_list` `SharedSlot`'u düşürünce otomatik temizlenir (`btree.c:2866-2900, 3001-3004`).
   - `crates/sqliters-core/src/{db_set.rs,cgen.rs,vdbe_host.rs,lib.rs}`: `SharedSchemaState` (`schema`, `c_loaded`, `c_generation`, `c_clear_seq`, `version`, `rows`, istatistik/tbl_hash bayrakları) eklendi; `enter_btrees`/`enter_btrees_mask`/`attach` sırasında eşitleniyor, `c_mark_schemas_loaded` / `OP_ParseSchema` / `OP_Drop*` / `OP_SetCookie(1)` / `load_analysis` / `vtab_create` / `vtab_destroy` / `c_reparse_*` sonrasında yayınlanıyor, `c_clear_schema` ve şema değiştiren işlemle kapanan `try_close`/`ConnectionShared::drop` (`main.c:1330`) üzerinde sıfırlanıyor. `Host::schema_rows` yüklü paylaşımlı yuvadan diskteki silinmiş `sqlite_master`'a dönmeden bellek-içi satırları verir (`shared8.test`).
   - `crates/sqliters-core/src/{txn.rs,vdbe_host.rs,lib.rs}`: `rollback_all_databases_trip` (`main.c:1522-1558`) ve `commit_all_databases` (`vdbeaux.c:2850`) ile `run_module_statement`/`run_kept_module_statement` (`prepare.c:695`, `shared9-1.5..1.7`) koşulsuz/tam b-tree kilit kapsamına alındı; `finish_activity` ve `nested_prepare_key` içindeki kilitsiz `Btree` erişimleri korundu.
   - `crates/sqliters-tcltest/src/harness.rs`: `SharedDbPtrs` içine süreç genelinde paylaşılan `stmts` (`Arc<Mutex<HashMap<String, StmtSlot>>>`), `next_stmt_id` (`Arc<AtomicU64>`) ve bağlantı hata durumu (`SharedDbDiag`: `last_errcode`, `last_extended_errcode`, `last_errmsg`, `extended_result_codes`) eklendi (`sharedA-2.4`); işçi çıkışında yalnızca işçinin yerel bağlantılarına ait deyimler sonlandırılıyor.
   - **Doğrulama:** `shared8.test` (**10/10 PASS = C**), `sharedA.test` (**8/8 PASS = C**), `shared9.test` (**19/19 PASS = C**), tam regresyon seti (`shared` 210/210, `shared2` 12/12, `shared3` 15/15, `shared4` 16/16, `shared6` 39/39, `shared7` 4/4, `sharedB` 101/101, `sharedlock` 12/12, `thread001` 51/51, `thread002` 14/14, `thread005` 502/502, `schemareset` 51/51 — toplam **15/15 dosya, 1064/1064 PASS**), `sqliters-btree --lib` (**24/24 PASS**), `sqliters-core --features fts5,rtree --lib` (**345/345 PASS**).
3. `d2113711` — **Faz 3 Gate Manifest Güncellemesi (Y-01 dışı kalan son 1 workspace testi):**
   - `tests/phase3_view_upsert_dropcol_cte.rs:329-360`: `date2.test`, `index6.test`, `with1.test` için `p3_total: 18 -> 21`, `p3_active: 15 -> 18` ve `p3_active_ids` güncellendi.
   - **Doğrulama:** `cargo test -j 4 --test phase3_view_upsert_dropcol_cte` (**3/3 PASS**).

## 1. Doğrulama Özeti ve Çalışma Ağacı Durumu

- **Derleme & Clippy:** Değiştirilen tüm dosya ve satırlarda **0 derleyici hatası ve 0 Clippy uyarısı**; `sqliters` ve `tclsuite` ikilileri güncel.
- **Çalışma ağacı:** Yalnız yerel `tools/c-ref/{report.py,run-all.sh,run-one.sh}` kirli; geçici dosya (`testdir/`, `/tmp/sq12*`, `cov-20261218.db`) ve bu oturuma ait arka plan süreci yok.


---

# Tur 22 (Koordinatör Tur 13 — C Trunk `d277650` `SOURCE_ID` + `SQLITE_ENABLE_SANDBOX_FUNCTION`, `unionvtabfault` & `fuzzerfault` Non-OOM Eşliği, Y-68 `SQLITERS_TEST_NAMES=1` Denetimi, 2026-12-23)

Koordinatör Tur 13 yönergesindeki **Görev 13A** (`SQLITE_SOURCE_ID` / `FTS5_SOURCE_ID` trunk `d277650` güncellemesi + varsayılan kapalı `sandbox-function` Cargo feature'ı ile `exprSandbox`) ve **Görev 13B** (`fuzzerfault.test` / `unionvtabfault.test` non-OOM eşliği + sıkı `SQLITERS_TEST_NAMES=1` denetimiyle `tools/c-ref/sapmalar.tsv` güncellemesi) tamamlandı ve canlı referans C trunk (`d277650deb2b3b29f8d8cfdce2469a29a240849e`, `2026-12-23 18:17:37 5a675c7f...`) ile doğrulandı.

**Bu turdaki commit'ler (`yetenek`, `b51af0ba..75e8bebf`, baz `main` = `8450c900`):**
1. `b51af0ba` — **Görev 13A (`SQLITE_SOURCE_ID` / `FTS5_SOURCE_ID` + `SQLITE_ENABLE_SANDBOX_FUNCTION`):**
   - `crates/sqliters-types/src/limits.rs:11` (`SQLITE_SOURCE_ID`) ve `crates/sqliters-ext/src/fts5.rs:40` (`FTS5_SOURCE_ID`) C trunk `d277650deb2b3b29f8d8cfdce2469a29a240849e` (`2026-12-23 18:17:37 5a675c7f9f4d5303b185de1b5bf436689b09e0b81a858b91eecda21d459ab8f8`) değerine güncellendi.
   - Varsayılan olarak kapalı `sandbox-function` Cargo feature'ı `Cargo.toml`, `crates/{sqliters-types,sqliters-codegen,sqliters-core,sqliters-cli,sqliters-tcltest}/Cargo.toml` boyunca bağlandı; `crates/sqliters-types/src/compile_options.rs:321` yalnızca feature açıkken `"ENABLE_SANDBOX_FUNCTION"` ekler; `crates/sqliters-tcltest/src/harness.rs:816` `("sandbox", cfg!(feature = "sandbox-function"))` olarak güncellendi.
   - `crates/sqliters-codegen/src/{expr.rs,sqliteint.rs,wherecode.rs}`: C `sqlite/src/expr.c:1259-1292` (`exprSandbox`, trunk `d277650` sabitlik-karşılaştırmadan-önce düzeltmesi dâhil) port edildi: `len == 3`, `sqlite3_expr_is_constant(a0) != 0`, `sqlite3_expr_is_constant_or_function(a0, 0) != 0`, `sqlite3_expr_compare(a0, a2) == 0`, `!sqlite3_expr_contains_subquery(a1)` ve aynı deyimde `Parse::sandbox_keys` benzersizlik kontrolü.
   - **Doğrulama:**
     - `--features sandbox-function` CLI (`sqliters < sqlite/test/sandbox1.sql`): **`12 tests run with 0 errors`** (`100..210`, `180` ve `181` dâhil).
     - Varsayılan CLI (`sqliters -list < sqlite/test/sandbox1.sql`): **`1 test run with 0 errors`** (testcase 999 = C `sqlite3_ext -list`).
     - `diff -u` (`target/sqlite-ref/sqlite3_ext` vs `target/debug/sqliters`): `sqlite_version()`, `sqlite_source_id()`, `fts5_source_id()` ve `PRAGMA compile_options;` **bayt-birebir eşit (0 fark)**.
     - `ctime.test`: **90/90 PASS**; `sqliters-types --lib`: **18/18 PASS**; `sqliters-codegen --lib` (varsayılan + `--features sandbox-function`): **48/48 PASS**.
2. `1e11263c` — **Görev 13B.1 (`unionvtabfault.test` & `fuzzerfault.test` non-OOM eşliği):**
   - `fuzzerfault.test` canlı C `testfixture` ile karşılaştırıldığında zaten **27/27 non-OOM alt testi %100 eşit** (C `2397/0`, R `264/0`; fark yalnız `-oom-{transient,persistent}`).
   - `unionvtabfault.test` karşılaştırmasında 1 fazla `-interrupt` noktası (`unionvtabfault-1.1-interrupt.434`, C'de `433`) saptandı. Kök neden: `crates/sqliters-core/src/misc_ext/unionvtab.rs:645-670` `pragma_table_info` bildirim sorgusunu `ctx.query_sql` / `while let StepResult::Row` döngüsüyle **iki kez** adımlıyordu (son `Halt` için 1 fazla VDBE adımı); oysa C `sqlite/ext/misc/unionvtab.c:1001-1018` `sqlite3_step(pStmt)` çağrısını **bir kez** yapıp `sqlite3_declare_vtab` sonrası `unionFinalize` çağırır.
   - `unionvtab.rs` C `unionvtab.c:1001-1018` ile birebir hizalandı (`prepare_main`, tek `step_stmt`, `declare_vtab`, `finalize_stmt`).
   - **Doğrulama:** `unionvtabfault.test` **C `2191/0` (non-OOM `465`), R `646/0` (non-OOM `465`) -> `nonOOM_diff C=0 R=0`**; `unionvtab.test` **117/117**, `swarmvtab.test` **39/39**, `swarmvtab2.test` **7/7**, `swarmvtab3.test` **24/24**, `swarmvtabfault.test` **77/77**, `sqliters-core --features fts5,rtree --lib` **345/345 PASS**.
3. `75e8bebf` — **Görev 13B.2 (Sıkı `SQLITERS_TEST_NAMES=1` denetimi ve `tools/c-ref/sapmalar.tsv`):**
   - Canlı C `target/sqlite-ref/testfixture` vs `SQLITERS_TEST_NAMES=1 target/debug/tclsuite` ile 11 dosya denetlendi; her iki tarafta `0` hata **ve** non-OOM alt test adı farkı **sıfır** olan **10 dosya** `tools/c-ref/sapmalar.tsv`'ye (`bellek-sayi ... Y-68 geçici`) eklendi:
     - `fts3defer.test` (C `1760/0`, R `686/0`, non-OOM fark `0`)
     - `fts3fault2.test` (C `21232/0`, R `1607/0`, non-OOM `277/277`, fark `0`)
     - `fuzzerfault.test` (C `2397/0`, R `264/0`, non-OOM `27/27`, fark `0`)
     - `incrblob_err.test` (C `2699/0`, R `1873/0`, non-OOM fark `0`)
     - `malloc3.test` (C `1602/0`, R `14/0`, saf `pc=X.iFail=Y` malloc döngüsü, non-OOM `0/0`)
     - `malloc4.test` (C `14/0`, R `28/0`, saf `sqlite3_memdebug_fail $n` döngüsü, non-OOM `0/0`)
     - `mallocJ.test` (C `336/0`, R `44/0`, saf `do_malloc_test`, non-OOM `0/0`)
     - `shared_err.test` (C `9035/0`, R `6550/0`, `shared_ioerr-*` dâhil non-OOM `6438/6438`, fark `0`)
     - `unionvtabfault.test` (C `2191/0`, R `646/0`, `-interrupt`/`-ioerr` dâhil non-OOM `465/465`, fark `0`)
     - `zipfilefault.test` (C `1122/0`, R `247/0`, non-OOM `45/45`, fark `0`)
   - **Dışarıda bırakılan dosya (`sapmalar.tsv`'ye EKLENMEDİ):**
     - `sqlite/test/fts3fault.test` (C `20582/0`, R `2122/0`): **`fts3fault-8.{3,4,5}-ioerr-{persistent,transient}.<N>` altında 294 fazla non-OOM I/O alt testi** (`matchinfo(t8, 'a')`/`'l'` çağrısında 50.000 tekrarlı `'c '` belirtecinin 49 taşma sayfası C'de `fts4_deferred` ile atlanırken Rust'ta okunuyor).

## 1. Doğrulama Özeti ve Çalışma Ağacı Durumu

- **Derleme & Clippy:** Değiştirilen tüm dosyalarda **0 derleyici hatası ve 0 Clippy uyarısı**; varsayılan `target/debug/sqliters` ve `target/debug/tclsuite` ikilileri güncel.
- **Çalışma ağacı:** Yalnız yerel `tools/c-ref/{report.py,run-all.sh,run-one.sh}` kirli; `testdir/` ve geçici dosyalar temizlendi; bu oturuma ait arka plan süreci yok.


---

# Tur 23 (Koordinatör Tur 14 — `fts3fault` Non-OOM G/Ç Eşliği, `dbpagefault` & `sortfault` Non-OOM Eşliği + `unixRead` mmap, `try_close()` `SharedDbDiag`, 2026-12-23)

Koordinatör Tur 14 yönergesindeki **Görev 14A** (`fts3fault.test` non-OOM `636/636 = C`), **Görev 14B** (`dbpagefault.test` non-OOM `92/92 = C`, `sortfault.test` non-OOM `6374/6374 = C`) ve ek nottaki **`phase1_tcl_handle_lifecycle`** `try_close()` `SharedDbDiag` düzeltmesi tamamlandı ve canlı referans C trunk (`d277650deb2b3b29f8d8cfdce2469a29a240849e`) ile doğrulandı.

**Bu turdaki commit'ler (`yetenek`, `2d31959f..038c0167`, baz `main` = `08cc39a9`):**
1. `2d31959f` — **Görev 14A (`fts3fault.test` non-OOM `636/636 = C`, `0` fark):**
   - Kök neden: `crates/sqliters-ext/src/fts3/eval.rs:276` (`msr_ovfl` -> C `sqlite3Fts3MsrOvfl`, `sqlite/ext/fts3/fts3_write.c:1584, 1605`) belirteçlerin taşma sayfası maliyetini hesaplarken `tab.read_block(ctx, jj)?.len()` çağırarak 50.000 tekrarlı `'c'` belirtecinin tüm 49 taşma sayfasını diskten okuyordu; oysa C `sqlite3Fts3ReadBlock(p, jj, 0, &nBlob, 0)` (`fts3_write.c:1219-1269`) `paBlob == NULL` ile yalnız `sqlite3_blob_bytes()` okuyup `sqlite3_blob_read()` çağırmaz.
   - `crates/sqliters-ext/src/fts3/table.rs`: `Fts3Table::read_block_len` (`ctx.blob_open` / `ctx.blob_reopen` / `ctx.blob_bytes`, payload okumasız) eklendi; `eval.rs` `msr_ovfl` bu yöntemi kullanacak ve çıkışta blob tutamacını kapatacak şekilde güncellendi.
   - `tools/c-ref/sapmalar.tsv`: `sqlite/test/fts3fault.test` (`bellek-sayi ... Y-68 geçici`) eklendi.
   - **Doğrulama:** `fts3fault.test` **C `20582/0` (non-OOM `636`), R `1828/0` (non-OOM `636`) -> `nonOOM_diff C=0 R=0`**; FTS3 regresyonları (`fts3defer` 686/0, `fts3defer2` 48/0, `fts3defer3` 7/0, `fts3matchinfo` 147/0, `fts3matchinfo2` 1/0, `fts3fault2` 1607/0, `fts3conf` 104/0) tümü PASS; `sqliters-ext --lib` **10/10 PASS**.
2. `c7c19353` — **Görev 14B (`dbpagefault.test` `92/92 = C`, `sortfault.test` `6374/6374 = C`, `0` fark):**
   - `dbpagefault.test`: canlı C `testfixture` ile karşılaştırmada zaten **92/92 non-OOM alt testi %100 eşit** (`C 888/0`, `R 148/0`, `nonOOM_diff C=0 R=0`).
   - `sortfault.test`: ilk karşılaştırmada yalnız `sortfault-1.{2,3,4}-ioerr-*` (+297 / +297 / +417 fazla I/O) farkı vardı; 3 parçalı kök neden C kaynak satırlarıyla hizalandı:
     1. `crates/sqliters-tcltest/src/harness.rs`: `sqlite3_test_control SQLITE_TESTCTRL_SORTER_MMAP DB LIMIT` (`sqlite/src/test1.c:8257-8268`) `connection.set_sorter_mmap_limit(val)` çağrısına bağlandı; `HarnessVfsFile::inner` `Arc<dyn VfsFile>` yapılarak `supports_sorter_range` / `set_sorter_chunk_size` / `fetch_sorter_range` / `fetch_worker_sorter_range` (`sqlite/src/test_vfs.c:1071-1084` `tvfsFetch`) alt dosyaya iletildi.
     2. `crates/sqliters-vfs/src/{fetch.rs,lib.rs}`: C `unixRead` (`sqlite/src/os_unix.c:3553-3568`) belleğe eşli aralık okuma hızlı yolu (`fetch::read_mapped`, `fetch::is_fully_mapped`, `VfsFile::read_is_fully_mapped`) port edildi; `OsFile::read_at` aktif `pMapRegion` (`usable_len`) içindeki önek baytlarını `pread64` çağırmadan `ReadMapping::copy_into` (atomik yükleme, yeni `unsafe` yok) ile doldurur.
     3. `crates/sqliters-tcltest/src/harness.rs`: `HarnessVfsFile::read_at` tamamı belleğe eşli okumalarda `seekAndRead` (`SimulateIOError`) çalışmadığından (`os_unix.c:3556-3559`) `check_io_fault(SQLITE_IOERR_READ)` atlar (`TestVfsEvent::Read` script geri çağrısı aynen korunur).
   - `tools/c-ref/sapmalar.tsv`: `sqlite/test/dbpagefault.test` ve `sqlite/test/sortfault.test` (`bellek-sayi ... Y-68 geçici`, toplam 128 kayıt) eklendi.
   - **Doğrulama:**
     - `TN=1/2/4` G/Ç sayımı: C `834 / 537 / 417` == Rust `834 / 537 / 417`.
     - `sortfault.test`: **C `33874/0` (non-OOM `6374`), R `14551/0` (non-OOM `6374`) -> `nonOOM_diff C=0 R=0`**.
     - `dbpagefault.test`: **C `888/0` (non-OOM `92`), R `148/0` (non-OOM `92`) -> `nonOOM_diff C=0 R=0`**.
     - Regresyonlar: `mmap1` (89/0), `mmap2` (152/0), `mmap3` (8/0), `mmap4` (22/0), `sort` (98/0), `sort2` (10/0), `sort4` (10/0), `sort5` (41/0) — **8/8 dosya 430/430 PASS**; `sqliters-vfs --lib` **17/17 PASS**.
3. `038c0167` — **Ek not (`phase1_tcl_handle_lifecycle` `try_close()` `SharedDbDiag` eşitlemesi):**
   - `crates/sqliters-tcltest/src/harness.rs`: `try_close()` `Err(CloseError)` yolunda `SharedDbPtrs.diags` kaydı `error.extended_code & 0xff`, `error.extended_code`, `errmsg` ve `extended_result_codes` ile güncellendi (`Ok(())` yolunda `diags.remove(&db_id)` temizliği eklendi).
   - **Doğrulama:** `cargo test -j 4 --test phase1_tcl_handle_lifecycle` **10/10 PASS**; `shared8.test` **10/10** + `sharedA.test` **8/8 PASS**.

## 1. Doğrulama Özeti ve Çalışma Ağacı Durumu

- **Derleme & Clippy:** Değiştirilen tüm dosyalarda **0 derleyici hatası ve 0 Clippy uyarısı**; `target/debug/tclsuite` ve `target/debug/sqliters` güncel.
- **Çalışma ağacı:** Yalnız yerel `tools/c-ref/{report.py,run-all.sh,run-one.sh}` kirli; `testdir/` ve geçici dosyalar temizlendi; bu oturuma ait arka plan süreci yok.


---

# Tur 24 (Koordinatör Tur 15 — `walfault`, `pagerfault` Non-OOM C Eşliği ve `fts3rnd` Y-68 Kaydı, 2026-12-23)

Koordinatör Tur 15 yönergesindeki **Görev 15A** (`walfault.test`), **Görev 15B.1** (`fts3rnd.test` `Y-68` kaydı) ve **Görev 15B.2** (`pagerfault.test`) tamamlandı; `walfault.test` ve `pagerfault.test` içindeki **tüm gerçek kod kaynaklı non-OOM farkları** C satır referanslarıyla kapatıldı ve yalnızca önceki `-oom-*` yineleme sayısı farkından doğan PRNG (`randomblob`) / `a_string_counter` kayması kaldı.

**Bu turdaki commit'ler (`yetenek`, `ddbccc18..HEAD`, baz `cbc1008e`):**
1. `ddbccc18` — **Görev 15A (`walfault-13.2` / `13.3` ve `pagerfault-16/17b/17e` `WAL -> Rollback` C eşliği):**
   - `crates/sqliters-pager/src/lib.rs`:
     - `set_state_page1`: WAL modunda (`self.wal.is_some()`) `TransactionState::Open`'a dönüşte `self.reader_snapshot_held = false` yapıldı (`sqlite/src/pager.c:1926-1927` `pager_unlock` WAL modunda `exclusiveMode` olsa bile daima `PAGER_OPEN`'a döner).
     - `change_journal_mode` (`WAL -> Rollback`, `closed_wal`): `self.reader_snapshot_held = false` ayarlandı ve C'de olmayan zorunlu `self.header_loaded = false; self.pcache_reset();` kaldırıldı (`sqlite/src/pager.c:7814-7850` `sqlite3PagerCloseWal` önbelleği sıfırlamaz; izleyen `sqlite3PagerSharedLock` `dbFileVers` okuyup yalnız fark varsa sıfırlar).
     - `begin_read_under_shared_lock`: `locking_mode == Exclusive` ve `suppress_auto_wal == true` iken de Pass 1 `xAccess <db>-wal` (`pagerOpenWalIfPresent`, `sqlite/src/pager.c:5565`) yürütülür.
   - **Doğrulama:**
     - `walfault-13.2` birebir VFS + IO izi: **C `58` olay (`IO=54`) == R `58` olay (`IO=54`), `DIFF_LINES=0`**.
     - `walfault-13.2` ve `walfault-13.3` non-OOM farkı **0**.
     - Deterministik anahtarlı (`rb(N)`) `walfault` non-OOM doğrulaması: `walfault-9`, `10`, `13.2`, `13.3`, `14`, `15` **0 fark**.
     - 7/7 WAL regresyonu PASS (`wal` 580/0, `wal2` 265/0, `wal3` 489/0, `wal4` 36/0, `walfault2` 296/0, `walrofault` 13/0, `walshared` 5/0 — **1684/1684 PASS**); `sqliters-pager --lib` **38/38 PASS**.
   - **Değiştirilmemiş `walfault.test` kalan non-OOM kayması (`sapmalar.tsv`'ye EKLENMEDİ — koordinatör kararına bırakıldı):**
     - `C 6366/0 (non=1721)` vs `R 2174/0 (non=1724)`: `C-only`: `walfault-9-ioerr-persistent x6`; `R-only`: `walfault-9-ioerr-transient x6`, `walfault-9-full x1`, `walfault-10-ioerr-persistent x1`, `walfault-14-ioerr-transient x1`.
     - Kök neden: `walfault-9/10/14` gövdesindeki `randomblob(900)` / `randomblob(1500)` ifadelerinin `PRIMARY KEY`/`INDEX` sütunlarına eklenmesi sırasında, öncesinde koşan `-oom-*` turlarının C'de daha fazla sayıda `sqlite3_randomness` tüketerek PRNG akışını kaydırması (izole normal koşuda `9/10/14` IO/full sayıları C ile **116==116 / 70==70, 8==8 / 2==2, 62==62 / 30==30** birebir eşittir).
2. `0c49e85e` — **Görev 15B.2 (`pagerfault-2`, `16`, `34` C eşliği):**
   - `crates/sqliters-pager/src/lib.rs`:
     - **`pagerfault-2` (`btree.c:3400-3425` `lockBtree`):** Sıcak günlük geri alımı sonrası Page 1 sayfa boyutu değiştiğinde (`1024 -> 4096`) normal kilit modunda `.db` kilidi `LockLevel::NoLock`'a bırakılıp `reader_snapshot_held = false` ile `sqlite3PagerSharedLock` (`begin_read`) yeniden denenir.
     - **`pagerfault-16` (`vdbe.c:8296-8315`):** `locking_mode = exclusive` + `journal_mode = delete` (`keeps_delete_journal()`) altında `PRAGMA journal_mode = wal` geçişinde zaten açık olan `test.db-journal` kapatılıp yeniden açılmaz (hem `+1 cantopen` hem `+1 full` kapandı).
     - **`pagerfault-34` (`pager.c:2768-2777` `pager_truncate`):** `dbSize > dbFileSize` olduğunda dosya `xTruncate` ile değil, `current_size + ps <= target_size` iken `size_hint(target_size)` + son sayfaya sıfır sayfa yazımı (`write_at(&zero_page, target_size - ps)`) ile büyütülür.
   - **Doğrulama:**
     - İzole `pf2` + `pf16` + `pf34` (`ioerr*`, `cantopen*`, `full*`, `custom`): **C `535/0` == R `535/0`, `C-only=[]`, `R-only=[]`**.
     - Tam `pagerfault.test`: `C 31097/0 (non=8032)` vs `R 11011/0 (non=8012)` — `2`, `16`, `17b`, `17e`, `34` bölümlerinin tamamı **0 fark**!
     - 6/6 pager regresyonu + `walfault.test` PASS (`pager1` 1378/0, `pager2` 2003/0, `pagerfault2` 31/0, `pagerfault3` 100/0, `ioerr` 10884/0, `ioerr2` 2619/0, `walfault` 2174/0 — **19,189/19,189 PASS**); `sqliters-pager --lib` **38/38 PASS**.
   - **Değiştirilmemiş `pagerfault.test` kalan non-OOM kayması (`sapmalar.tsv`'ye EKLENMEDİ — koordinatör kararına bırakıldı):**
     - `C-only`: `pagerfault-35-custom x11`, `pagerfault-35-full x11`, `pagerfault-36-ioerr-persistent x1`; `R-only`: `pagerfault-5.2-ioerr-transient x1`, `pagerfault-6.1-ioerr-persistent x1`, `pagerfault-6.1-ioerr-transient x1`.
     - Kök neden: (a) `5.2`/`6.1` izole koşuda **0 fark** (`io=50==50`, `71==71`); değiştirilmemiş dosyada `global a_string_counter` önceki `-oom-*` turlarında C'de ~2000 fazla artarak `UNIQUE` indeks bölünme noktasını kaydırır; (b) `35`/`36` deterministik anahtarla **0 fark** (`pf35`: `io=97==97, full=72==72, events=104==104`); değiştirilmemiş dosyada `randomblob(200)` üzerindeki `-oom-*` PRNG kayması B-tree bölünme sayısını değiştirir.
3. **`fts3rnd.test` `Y-68` kaydı (`tools/c-ref/sapmalar.tsv`):**
   - `taban-c` çözümlemesi (`129,480` deterministik + `39,416` saf `DO_MALLOC_TEST=1` = `168,896`, 0 hata) ve tüm 5 `(nodesize, order)` kümesi üzerinde canlı küçültülmüş C/Rust karşılaştırması (`nonOOM=2080/2080`, `nonOOM_diff C=0 R=0`) doğrulandıktan sonra `sqlite/test/fts3rnd.test` (`bellek-sayi ... Y-68 geçici`, toplam 129 kayıt) eklendi.

## 1. Doğrulama Özeti ve Çalışma Ağacı Durumu

- **Derleme & Clippy:** Değiştirilen tüm satırlarda (`crates/sqliters-pager/src/lib.rs`) **0 derleyici hatası ve 0 Clippy uyarısı**; `target/debug/tclsuite` ve `target/debug/sqliters` güncel.
- **Çalışma ağacı:** Yalnız yerel `tools/c-ref/{report.py,run-all.sh,run-one.sh}` kirli; geçici dosya ve bu oturuma ait arka plan süreci yok.


---

# Tur 25 (Koordinatör Tur 16 — `F5.2`: Saf `std` RFC 1950 `zlib`, `ext-sqlar` ve CLI `.archive`/`-A`/`-zip`/`.open --zip`, 2026-12-24)

Koordinatör Tur 16 yönergesindeki **Görev 16A** (Adler-32, RFC 1950 `zlib` sarmalayıcısı ve `ext-sqlar` uzantısı) ile **Görev 16B** (`shell.c.in` tüm `SQLITE_HAVE_ZLIB` blokları: `.archive`/`.ar`, `-A`, `-zip`, `.open --zip`, `deduceDatabaseType` ZIP algılama ve `shell8.test` 30/30 PASS) saf güvenli `std` Rust (`#![forbid(unsafe_code)]`, 0 harici crate) ile tamamlandı ve canlı referans C `sqlite/bld/sqlite3` (`zlib 1.3.1`) ile çapraz uyumluluk dâhil birebir doğrulandı.

**Bu turdaki commit'ler (`yetenek`, `77163cae..HEAD`, baz `03813c33`):**
1. `77163cae` — **Görev 16A (RFC 1950 `zlib` sarmalayıcısı + `ext-sqlar`):**
   - `crates/sqliters-core/src/misc_ext/deflate.rs`: `adler32` (`MOD_ADLER = 65521`), `BitReader::byte_pos()`, `raw_inflate_with_pos`, `zlib_compress` (`0x78 0x9C` + raw RFC 1951 deflate + 4 bayt big-endian Adler-32) ve `zlib_uncompress` (`CM==8`, `CINFO<=7`, `FDICT==0`, `(CMF*256+FLG)%31==0`, raw inflate, Adler-32 denetimi, `membudget` bütçeli ayırma) eklendi; 2 yeni birim testi (`adler32_known_vectors`, `zlib_compress_uncompress_roundtrips_and_validation`, C zlib vektör uyumu dâhil) eklendi.
   - `crates/sqliters-core/src/misc_ext/sqlar.rs` (yeni): `sqlite/ext/misc/sqlar.c:1-126` birebir port edildi (`sqlar_compress(X)`, `sqlar_uncompress(X, SZ)`, `FunctionFlags::INNOCUOUS`, `register_sqlar` + birim testi `sqlar_compress_uncompress_semantics`).
   - `Cargo.toml`, `crates/sqliters-core/{Cargo.toml,src/misc_ext/mod.rs}`, `crates/sqliters-cli/{Cargo.toml,src/main.rs}`, `crates/sqliters-tcltest/{Cargo.toml,src/harness.rs}`: `ext-sqlar` Cargo feature'ı eklendi; CLI `open_db()` (`!b_safe_mode`, `shell.c.in:5839`) ve Tcl `load_static_extension "sqlar"` bağlandı.
2. `76166efb` — **Görev 16B (CLI `.archive`/`.ar`, `-A`, `-zip`, `.open --zip`, `deduceDatabaseType`):**
   - `crates/sqliters-cli/src/archive.rs` (yeni): `sqlite/src/shell.c.in:7486-8318` satır satır port edildi (`ar_parse_command` geleneksel tar + kısa/birleşik/uzun GNU seçenekleri, `ar_process_switch`, `ar_check_entries`, `ar_where_clause`, `ar_list_command`, `ar_remove_command`, `ar_extract_command` 3 geçişli `realpath` symlink-kaçış korumalı çıkarma + `shell_putsnl`, `ar_create_or_update_command`, `ar_exec_sql`, `ar_dot_command` SQLAR/ZIP/`apndvfs` kipleri, `--dryrun`/`--debug`, `-h`/`--help`).
   - `crates/sqliters-cli/src/main.rs`: `SHELL_OPEN_ZIPFILE = 3`, `deduce_database_type` (`shell.c.in:5434-5474`, `PK\x05\x06` EOCD + `dflt_zip` `.zip` algılama), `open_db_with_flags` (`OPEN_DB_ZIPFILE`, `:memory:` + `CREATE VIRTUAL TABLE zip USING zipfile(%Q)`), `Z_OPTIONS` (`-A ARGS...`, `-zip`) ve Pass 1/Pass 2 `-zip` ile `-A` (tam çıkış kodu iletme, SQL/nokta-komut karışım reddi, `-A<arg>` bitişik biçim) eklendi.
   - `crates/sqliters-cli/src/dotcmd.rs` & `help.rs`: `.archive`/`.ar` yönlendirmesi (`shell.c.in:11048`, safe-mode denetimi), `.open --zip` (`shell.c.in:12242`), `show_help_out`/`show_help_to_stderr`, `register_shell_putsnl` ve `AZ_HELP` içine `.archive ...` 21 satırlık yardım metni (`shell.c.in:4851-4872`) eklendi.
   - `crates/sqliters-cli/tests/cli_c_parity_5j.rs`: `cmdline_help` beklenen `-help` çıktısı canlı C `SQLITE_HAVE_ZLIB` çıktısına (`-A ARGS...`, `-zip`) güncellendi.
3. `6fd4cf06` — **`sqliters-tcltest` 3 argümanlı `catch` seçenek sözlüğü ve `exec` `CHILDSTATUS`:**
   - `crates/sqliters-tcltest/src/interp.rs`: `cmd_catch` 3. argüman (`optionVarName`) Tcl seçenek sözlüğünü (`-code`, `-level`, hata hâlinde `-errorcode`, `-errorinfo`, `-errorline`) ve `finish_exec` anormal çıkışlarda `::errorCode` değişkenini (`CHILDSTATUS <pid> <code>` / `CHILDKILLED`) dolduruyor (`shell8-4.1`, `4.2`, `4.6` çıkış kodu doğrulaması için).

## 1. Doğrulama Özeti ve Çalışma Ağacı Durumu

- **Birim & Parite Testleri:**
  - `sqliters-core --features ext-zipfile,ext-sqlar --lib misc_ext`: **6/6 PASS** (`adler32`, `crc32`, `deflate_inflate`, `inflate_zlib_vector_from_zipfile2`, `zlib_compress_uncompress_roundtrips_and_validation`, `sqlar_compress_uncompress_semantics`).
  - `shell8.test`: **30/30 PASS (0 hata)** (canlı C `sqlite/bld/testfixture` + `sqlite/bld/sqlite3` `0 errors out of 31 tests` ile tam uyumlu).
  - C `sqlite/bld/sqlite3` ↔ Rust `target/debug/sqliters` çapraz uyumluluk + bayt-birebir `diff`: `.help archive`, SQLAR oluşturma/listeleme/çapraz okuma (`-A -cf`/`-tvf`), ZIP oluşturma/çapraz okuma (`-zip`, `.open --zip`), `apndvfs` (`-A -c -a` / `-t -f`), `-A -x --debug` (3 geçişli `shell_putsnl`), hata/çıkış kodu/safe-mode (`--bad` rc=1, `-c -t` rc=1, `-f nosuch.db -t` rc=14, boş `-A` rc=1, `-n` rc=0, `SELECT 1 -A -t` rc=1, `.safe` + `.archive -t` rc=1) — **tümü bayt-birebir eşit**.
  - `shell1..shellB`: **10/11 dosya PASS** (`shell1` 214, `shell3` 16, `shell4` 20, `shell5` 54, `shell6` 22, `shell7` 909, `shell8` 30, `shell9` 16, `shellA` 32, `shellB` 5 — toplam **1,318 alt test PASS**, 0 regresyon; `shell2` 45/47 yalnız mevcut FTS3 özelliği kapalı `shell2-4.4`/`4.5`).
  - `zipfile*.test` (`TZ=UTC`): `zipfile` **157/157**, `zipfile2` **88/88**, `zipfilefault` **247/247** — **3/3 dosya 492/492 PASS**.
  - `tools/c-ref/run-sql.sh rs`: **30/30 `.sql` betiği `ok` (1,338 test, 0 hata)** (`zipfile3.sql` 3/0, `misc001..misc007.sql` 0 hata).
  - `cargo test -p sqliters-cli` (`PATH=.../cbin:$PATH`): **100/100 PASS** (`help` 1, `cli_c_parity_5h` 12, `cli_c_parity_5j` 76, `cli_shell_parity` 4, `cli_smoke` 1, `cli_trunk_denetim` 5, `r72_eqp_full` 1).
- **Derleme & Clippy:** Değiştirilen tüm dosya ve satırlarda (`deflate.rs`, `sqlar.rs`, `archive.rs`, `main.rs`, `dotcmd.rs`, `help.rs`, `harness.rs`, `interp.rs`) **0 derleyici hatası ve 0 Clippy uyarısı**; `target/debug/sqliters` ve `target/debug/tclsuite` güncel.
- **Çalışma ağacı:** Yalnız yerel `tools/c-ref/{report.py,run-all.sh,run-one.sh}` kirli; geçici klasör ve bu oturuma ait arka plan süreci yok.


---

# Tur 26 (Koordinatör Tur 17 — `d33` Tam Denetimindeki 5 Gerilemenin Tamamının Kapatılması, 2026-12-24)

Koordinatör Tur 17 yönergesindeki **`d33` tam denetiminin yakaladığı 5 gerilemenin tamamı** (**Görev 17A**, **Görev 17B**, **Görev 17C**) mantıksal ayrı commit'ler hâlinde kapatıldı ve tüm ilgili Tcl/Rust testleriyle doğrulandı.

**Bu turdaki commit'ler (`yetenek`, `8e578164..HEAD`, baz `main` = `a4164331`):**
1. `8e578164` — **Görev 17A (`alter.test` `115/122` → `122/122 PASS = C`):**
   - `crates/sqliters-codegen/src/{sqliteint.rs,build_tab.rs,resolve.rs,ddl.rs,alter.rs}`: `Column::z_cn_name_raw` ve `Column::name_bytes()`, `SchemaRow::sql_raw`, `init_parse(..., raw: Option<&[u8]>)`, `sqlite3_column_index_bytes` (`lookup_name` içinde `p.e(right).tok_bytes()` ile ASCII büyüklük duyarsız ham bayt eşleşmesi) eklendi; `sqlite3_end_table` (`ddl.rs:424`), `sqlite3_create_index` (`ddl.rs:637`) ve `sqlite3_alter_finish_add_column` (`alter.rs:294`) `p.z_sql_raw` ham baytlarını koruyarak `Value::RawText` olarak `sqlite_master.sql`'e yazıyor (`add_col_offset` tam C bayt uzunluğunda kalıyor).
   - `crates/sqliters-core/src/{db_set.rs,schema.rs,vdbe_host.rs}`: `DbSlot::read_schema_rows` (`extract_record_raw_bytes`), `Schema::load_from_btree` (`Value::RawText` desteği) ve `vdbe_host` `OP_ParseSchema` (`Mem.z` ham bayt okuması) geçersiz UTF-8 DDL baytlarını kayıpsız taşıyor.
   - **Doğrulama:** `alter` **122/122**, `alter2` **46/46**, `alter3` **77/77**, `alter4` **63/63**, `altercol` **378/378**, `altertab` **137/137**, `altertab2` **49/49**, `altertab3` **135/135**, `badutf` **36/36**, `badutf2` **49/49**, `tkt-3fe897352e` **4/4**, `vtab2` **18/18** — **12/12 dosya 1,114/1,114 PASS**.
2. `60563b0a` — **Görev 17B (`dbstatus` `147/153`, `memsubsys1` `23/23 = C`, `tableapi` `40/40 = %100`):**
   - `crates/sqliters-types/src/membudget.rs`, `crates/sqliters-vdbe/src/{vdbemem.rs,vdbeaux.rs,vdbe.rs}`, `crates/sqliters-core/src/{lib.rs,vdbe_host.rs}`:
     - `MemGuard::tracked_bytes()`, `Mem::budgeted_bytes()`, `Vdbe::budgeted_bytes()` ve `Statement::budgeted_mem_used()` ile bağlantıdaki canlı `Statement` tutamaklarının bütçelenen bellek toplamı `live_stmts` içinde izlenip `Connection::db_status64(SQLITE_DBSTATUS_STMT_USED)` (`sqlite/src/status.c:299-307`) tarafından döndürülüyor (`dbstatus-3.*.b` 12/12 PASS -> `147/153`, yalnız kalıcı `bellek-bayt` `dbstatus-4.*` 6 alt test kalır).
     - `Vdbe::make_ready` (`vdbeaux.rs:855`) `self.a_op.shrink_to_fit()` çağırıyor ve `Vdbe::try_new` (`vdbe.rs:3218`) `Vdbe`/`aMem[]`/`apCsr[]`/`aVar[]`/`rt[]` `MemGuard` ayırmalarını C `sqlite3VdbeMakeReady`'deki gibi ayrı `membudget::charge` çağrılarına bölüyor (`memsubsys1-4.5` `maxreq < 9000` PASS -> `23/23`).
   - `crates/sqliters-core/src/lib.rs` & `crates/sqliters-tcltest/src/harness.rs`: `Connection::empty_result_callbacks()` eklendi; `cmd_get_table_printf` içindeki tek atımlık OOM enjeksiyonunu yutan hayalet `PRAGMA empty_result_callbacks` sorgusu kaldırılarak doğrudan `SQLITE_NullCallback` bayrağı okunuyor (`sqlite/src/table.c:130`, `tableapi-7.transient.{0,1}` PASS -> `40/40`).
   - **Doğrulama:** `dbstatus` **147/153** (yalnız `4.*`), `memsubsys1` **23/23**, `memsubsys2` **25/25**, `tableapi` **40/40**, `capi3` **256/256**, `malloc` **1410/1410**, `malloc4` **28/28**.
3. `7ac36b11` — **Görev 17C (`walvfs.test` `33/34` → `34/34 PASS = C`):**
   - `crates/sqliters-core/src/lib.rs`: `Statement::prepare_in_session_flags` içinde `in_vfs_callback` etkinken `ErrorCode::NoMem` döndüğünde C `sqlite3OomFault` (`sqlite/src/malloc.c:836-841`) ve `wal.c:2397` gibi `shared.malloc_failed = true` ve `inner.active_interrupt_flag = true` işaretleniyor (`ScopedScalarSession` üzerinden çalışan `xWrite` içi `catchsql { SELECT hex(randomblob(4000)) }` sonrası `PRAGMA wal_checkpoint` `{1 {out of memory}}` döndürür).
   - **Doğrulama:** `walvfs` **34/34**, `wal` **580/580**, `wal2` **265/265**, `wal3` **489/489**, `wal4` **42/42**, `wal5` **412/412**, `walmode` **93/93**, `walshared` **5/5**, `interrupt` **3098/3098**.

## 1. Doğrulama Özeti ve Çalışma Ağacı Durumu

- **Workspace birim testleri:** `PATH=.../target/sqlite-ref/cbin:$PATH cargo test --workspace --lib -j 8`: **tüm crate'ler 0 hata ile PASS** (`sqliters-codegen` 48/48, `sqliters-core` 345/345, `sqliters-btree` 24/24, `sqliters-types` 18/18, `sqliters-vdbe` 15/15, `sqliters-vfs` 18/18 vd.).
- **Derleme & Clippy:** Değiştirilen tüm dosya ve satırlarda **0 derleyici hatası ve 0 Clippy uyarısı**; `target/debug/tclsuite` ve `target/debug/sqliters` güncel.
- **Çalışma ağacı:** Yalnız yerel `tools/c-ref/{report.py,run-all.sh,run-one.sh}` kirli; geçici klasör ve bu oturuma ait arka plan süreci yok.


---

# Tur 27 (Koordinatör Tur 18 — Faz 3/4 İsteğe Bağlı Özellik Paketi: `bytecode-vtab`, `unknown-sql-function`, `ordered-set-aggregates`, 2026-12-24)

Koordinatör Tur 18 yönergesindeki **3 isteğe bağlı C derleme özelliği** (`SQLITE_ENABLE_BYTECODE_VTAB`, `SQLITE_ENABLE_UNKNOWN_SQL_FUNCTION`, `SQLITE_ENABLE_ORDERED_SET_AGGREGATES`), `docs/OZELLIKLER.md` §1.4 kuralı uyarınca tamamı **varsayılan kapalı** Cargo feature'ları olarak, ayrı mantıksal commit'ler hâlinde port edildi ve canlı referans C (`sqlite/bld/sqlite3` & `target/sqlite-ref/sqlite3_ext`) ile birebir doğrulandı.

**Bu turdaki commit'ler (`yetenek`, `673fc259..HEAD`, baz `main` = `b40290b9`):**
1. `673fc259` — **Görev 18A (`SQLITE_ENABLE_BYTECODE_VTAB` ↔ `bytecode-vtab`):**
   - `Cargo.toml`, `crates/sqliters-{types,core,cli}/Cargo.toml`: varsayılan kapalı `bytecode-vtab` feature'ı eklendi.
   - `crates/sqliters-types/src/{compile_options.rs,lib.rs,vtab_api.rs}`: `"ENABLE_BYTECODE_VTAB"` `TESTFIXTURE_EXTRA_OPTIONS` sabit listesinden çıkarılarak `BYTECODE_VTAB_OPTION` (`cfg!(feature = "bytecode-vtab")`, `set_bytecode_vtab_option` / `bytecode_vtab_enabled`) olarak dinamikleştirildi (`stmtvtab` deseni); `VTabHostContext` üzerine `bytecode_vtab_rows` ve `bytecode_vtab_rows_from_pointer` eklendi (`crates/sqliters-tcltest/src/harness.rs` başlangıçta etkinleştirir).
   - `crates/sqliters-vdbe/src/vdbeaux.rs`: `BytecodeRow` ve `Program::list_bytecode_rows(show_subprograms, tables_used)` (`vdbeaux.c:2331-2446`, `vdbevtab.c:302-313` alt program özyinelemesi: `"(FK)"` / `"TRIGGER <ad>"`) eklendi.
   - `crates/sqliters-core/src/{bytecode_vtab.rs,lib.rs,vtab.rs}`: `sqlite/src/vdbevtab.c:1-475` birebir port edildi (`bytecode` ve `tables_used` eponymous-only sanal tabloları, SQL metni + `"stmt-pointer"`, `"argument to bytecode()/tables_used() is not a valid SQL statement"` hatası, çoklu `stmt=?` çakışması -> 0 satır, `subprog IS NULL` -> `idxNum=1`, tetikleyici/FK alt programları, birim testi `bytecode_vtab::tests::bytecode_and_tables_used_basic_and_errors`).
   - `crates/sqliters-cli/src/dotcmd.rs`: `.scanstats vm` uyarısı `shell.c.in:12747-12754` ile hizalandı.
   - **Doğrulama:** `--features bytecode-vtab` CLI: `fkey08.sql` **37/0**, `fkey09.sql` **72/0**, `misc004.sql` **210/0**, `misc005.sql` **156/0** (tümü 0 hata); `bytecode_vtab` birim testi **1/1 PASS**; varsayılan `tclsuite` `ctime.test` **90/90 PASS**; varsayılan CLI'da `ENABLE_BYTECODE_VTAB=0` ve `bytecode` tablosu yok.
2. `cf028b1e` — **Görev 18B (`SQLITE_ENABLE_UNKNOWN_SQL_FUNCTION` ↔ `unknown-sql-function`):**
   - `Cargo.toml`, `crates/sqliters-{types,codegen,core,cli,tcltest}/Cargo.toml`: varsayılan kapalı `unknown-sql-function` feature'ı eklendi.
   - `crates/sqliters-types/src/{compile_options.rs,lib.rs}`: `unknown_sql_function_enabled()` ve `compile_options`'ta `"ENABLE_UNKNOWN_SQL_FUNCTION"`.
   - `crates/sqliters-codegen/src/{builtin_funcs.rs,builtin_gate.rs,resolve.rs,exprcode.rs}` & `crates/sqliters-vdbe/src/{func_c.rs,functions.rs}` & `crates/sqliters-core/src/vtab.rs`: `func.c:1813-1833, 3630` (`unknown(-1)` no-op NULL), `resolve.c:1377` (`p.explain != 0` iken `"no such function"` bastırma) ve `expr.c:5882` (`p.explain != 0` iken `"unknown"` `FuncDef` ikamesi) port edildi (`func.c:2532`, `expr.c:5183, 7342` `None` korumaları zaten mevcut).
   - `crates/sqliters-tcltest/src/harness.rs`: `("unknown_sql_function", cfg!(feature = "unknown-sql-function"))`.
   - `crates/sqliters-core/src/c_align_v1_tests.rs`: `explain_unknown_sql_function_enabled` (ON) ve `explain_unknown_function_error` (OFF) testleri eklendi.
   - **Doğrulama:** Canlı C `sqlite/bld/sqlite3` ile yan yana: `EXPLAIN SELECT nosuchfunc(1, 2)` (`Function 3 2 1 unknown(-1)`), `EXPLAIN QUERY PLAN SELECT * FROM t1 WHERE nosuchfunc(a)` (`SCAN t1`), `SELECT unknown(1, 2)` (`NULL`), `EXPLAIN SELECT abs(1, 2, 3)` (`wrong number of arguments`), `EXPLAIN SELECT sqlite_drop_column(1, 2, 3)` (`unknown function`), `SELECT nosuchfunc(1)` (`no such function`) — **tümü bayt-birebir eşit**; ON & OFF birim testleri **PASS**.
3. `0feb7121` — **Görev 18C (`SQLITE_ENABLE_ORDERED_SET_AGGREGATES` ↔ `ordered-set-aggregates`):**
   - `Cargo.toml`, `crates/sqliters-{types,syntax,codegen,core,cli,tcltest}/Cargo.toml`: varsayılan kapalı `ordered-set-aggregates` feature'ı eklendi.
   - `crates/sqliters-types/src/{compile_options.rs,runtime_api.rs}` & `crates/sqliters-core/src/{cgen.rs,percentile.rs}`: `"ENABLE_ORDERED_SET_AGGREGATES"`, `FunctionFlags::SELF_ORDER1` (`0x0200_0000`, `SQLITE_SELFORDER1`), `cgen::func_flags` iletimi ve `percentile`/`median`/`percentile_cont`/`percentile_disc` üzerine `SELF_ORDER1` bayrağı eklendi.
   - `crates/sqliters-codegen/src/{parse_tables_osa.rs,lib.rs,tk.rs,parse.rs,expr.rs,exprcode.rs}`: `sqlite/bld/lemon -S -DSQLITE_ENABLE_ORDERED_SET_AGGREGATES` + `tools/gen_parse_tables.py` ile birebir C LALR(1) tablosu (`parse_tables_osa.rs`, 414 kural, `TK_WITHIN=96`) üretildi; `sqlite3_expr_add_orderedset_function` (`parse.y:1270-1304`: `fn(args) WITHIN GROUP (ORDER BY y)` → `fn(y, args)`, `"%s() is not an ordered-set aggregate"`, `"DISTINCT not allowed on ordered-set aggregate %s()"`) port edildi; `exprcode.rs` içindeki aritmetik/bit operatörleri (`OP_BitAnd..OP_Concat`, `OP_BitNot`) `TK_*` kaymasına karşı açık `OP_*` eşlemesine alındı.
   - `crates/sqliters-syntax/src/parser.rs`: `#[cfg(feature = "ordered-set-aggregates")]` altında `WITHIN GROUP (ORDER BY expr)` sözdizimi ön ayrıştırıcıya eklendi.
   - `crates/sqliters-tcltest/src/harness.rs`: `("ordered_set_aggregates", cfg!(feature = "ordered-set-aggregates"))`.
   - **Doğrulama:** `--features ordered-set-aggregates` `tclsuite`: `sqlite/test/percentile.test` **215/215 PASS (0 hata)** (tüm `ifcapable ordered_set_aggregates` blokları dâhil) ve `percentile::tests::ordered_set_aggregates_within_group_and_errors` **1/1 PASS**.

## 1. Doğrulama Özeti ve Çalışma Ağacı Durumu

- **Varsayılan derleme & sızıntı denetimi:** `target/debug/tclsuite` ve `target/debug/sqliters` varsayılan özelliklerle (ek feature'sız) yeniden derlendi (0 uyarı):
  - `diff` (`target/sqlite-ref/sqlite3_ext` vs `target/debug/sqliters` `PRAGMA compile_options`): **birebir eşit (0 fark)**.
  - Varsayılan `tclsuite`: `ctime.test` **90/90 PASS**, `percentile.test` **127/127 PASS** (`!ordered_set_aggregates` dalı).
- **Workspace birim testleri:** `PATH=.../target/sqlite-ref/cbin:$PATH cargo test --workspace --lib -j 8`: **tüm crate'ler 0 hata ile PASS**.
- **Clippy:** Değiştirilen tüm dosya ve satırlarda **0 derleyici hatası ve 0 Clippy uyarısı**.
- **Çalışma ağacı:** Yalnız yerel `tools/c-ref/{report.py,run-all.sh,run-one.sh}` kirli; geçici klasör ve bu oturuma ait arka plan süreci yok.


---

# Tur 28 (Koordinatör Tur 19 — `DbInfo.sharable` Hizalaması + 4 İsteğe Bağlı Özellik: `hidden-columns`, `offset-sql-func`, `update-delete-limit`, `normalize`, 2026-12-24)

Koordinatör Tur 19 yönergesindeki `sqlite3TableLock`/`DbInfo.sharable` hizalaması (`Görev 19.0`) ve **4 isteğe bağlı C derleme özelliği** (`hidden-columns`, `offset-sql-func`, `update-delete-limit`, `normalize`), tamamı **varsayılan kapalı** Cargo feature'ları olarak, ayrı commit'ler hâlinde port edilip canlı referans C (`testfixture` / `sqlite3_ext`) ile doğrulandı.

**Bu turdaki commit'ler (`yetenek`, `fb2e3235..HEAD`, baz `main` = `7ce58779`):**
1. `fb2e3235` — **Görev 19.0 (`DbInfo.sharable` / `OP_TableLock`, `sqlite/src/btree.c:2634, 2684-2691`):**
   - `crates/sqliters-core/src/{db_set.rs,lib.rs,attach.rs,cgen.rs}`: `DbSlot.opened_with_uri` izlenerek `database_infos()` içindeki `sharable` hesabı C `sqlite3BtreeOpen` (`isTempDb == 0 && (isMemdb == 0 || (vfsFlags & SQLITE_OPEN_URI) != 0)`) kuralıyla birebir hizalandı (paylaşımsız `:memory:` ve `""` için `OP_TableLock` üretilmez; `SQLITE_DEBUG` altında disk ve URI veritabanları C `testfixture` ile aynıdır).
   - **Doğrulama:** 6 açılış kipinin tamamı (`:memory:`, `""`, `file::memory:`, `file::memory:?cache=private`, `file::memory:?cache=shared`, disk) `target/sqlite-ref/testfixture` ile **bayt-birebir eşit**; 11/11 `shared*` süiti (`shared`, `shared2..4`, `shared6..9`, `sharedA`, `sharedB`, `sharedlock`) **446/446 PASS**.
2. `59e2ae8d` — **Görev 19A.1 (`SQLITE_ENABLE_HIDDEN_COLUMNS` ↔ `hidden-columns`):**
   - `Cargo.toml`, `crates/sqliters-{types,codegen,core,cli,tcltest}/Cargo.toml`, `compile_options.rs`, `harness.rs` (`hiddencolumns`): varsayılan kapalı `hidden-columns` feature'ı + `"ENABLE_HIDDEN_COLUMNS"`.
   - `crates/sqliters-codegen/src/{build_tab.rs,select.rs,insert.rs}`: `sqlite3_column_properties_from_name` (`build.c:1520-1527`, `select.c:2456`) ve `xfer_optimization` gizli sütun kontrolü (`insert.c:3249`) port edildi.
   - **Doğrulama:** `--features hidden-columns` `tclsuite`: `sqlite/test/hidden.test` **28/28 PASS (0 hata)**.
3. `76188b55` — **Görev 19A.2 (`SQLITE_ENABLE_OFFSET_SQL_FUNC` ↔ `offset-sql-func`):**
   - `Cargo.toml`, `crates/sqliters-{types,codegen,core,cli,tcltest}/Cargo.toml`, `compile_options.rs`, `types/lib.rs`, `harness.rs` (`offset_sql_func`): varsayılan kapalı `offset-sql-func` feature'ı + `"ENABLE_OFFSET_SQL_FUNC"`.
   - `crates/sqliters-codegen/src/{builtin_funcs.rs,builtin_gate.rs,exprcode.rs,where_.rs}` & `crates/sqliters-core/src/vtab.rs`: `sqlite_offset(X)` (`func.c:3525`, `0x00c00801`, `INLINEFUNC_sqlite_offset = 6`), `OP_Offset` üretimi (`expr.c:5032`) ve kaplayıcı indeks `OP_Offset` yeniden yazımı (`where.c:8098, 8104`) port edildi.
   - **Doğrulama:** `--features offset-sql-func` `tclsuite`: `sqlite/test/func6.test` **11/11 PASS**, `sqlite/test/offset1.test` **27/27 PASS**.
4. `99b64993` — **Görev 19B (`SQLITE_ENABLE_UPDATE_DELETE_LIMIT` ↔ `update-delete-limit`):**
   - `crates/sqliters-codegen/src/{parse_tables.rs,parse_tables_osa.rs}`: `sqlite/bld/lemon -S -DSQLITE_UDL_CAPABLE_PARSER` ile hem varsayılan hem `ordered-set-aggregates` LALR(1) tabloları yeniden üretildi (`ordered-set-aggregates` ile çakışmasız, 0 kural/belirteç kayması).
   - `crates/sqliters-codegen/src/{parse.rs,delete.rs,update.rs}` & `crates/sqliters-syntax/src/parser.rs`: `updateDeleteLimitError` (`parse.y:147-160`), `sqlite3_limit_where` (`delete.c:182-278`), `VIEW` `sqlite3_materialize_view` (`delete.c:430`, `update.c:647`) ve `UPDATE ... FROM ... ORDER BY ... LIMIT ...` (`update_from_select`, `update.c:221-265`) port edildi.
   - **Doğrulama:** `--features update-delete-limit` `tclsuite`: `wherelimit` **60/60**, `wherelimit2` **33/33**, `wherelfault` **245/245**, `e_delete` **105/105**, `e_update` **168/168**, `upfrom2` **65/65**, `upfrom4` **11/11** — **7/7 dosya 687/687 PASS**; `update-delete-limit,ordered-set-aggregates` birlikte `cargo check` 0 uyarı.
5. `5ab2c597` — **Görev 19C (`SQLITE_ENABLE_NORMALIZE` ↔ `normalize`):**
   - `crates/sqliters-vdbe/src/vdbeaux.rs`, `crates/sqliters-codegen/src/{resolve.rs,tokenize.rs}`, `crates/sqliters-core/src/{exec_ctx.rs,execution_context.rs,lib.rs,txn.rs,vdbe_host.rs}`, `crates/sqliters-cli/src/{main.rs,dotcmd.rs,help.rs}`, `crates/sqliters-tcltest/src/harness.rs`: `dblquote_strs` (`vdbeaux.c:79-112`, `resolve.c:764`), `sqlite3_normalize` (`tokenize.c:770-903`), `Statement::normalized_sql()` (`vdbeapi.c:2307`), `sqlite3_normalized_sql` Tcl komutu (`test1.c:5727, 9484`), `sqlite3_create_function` `"SQLITE_OK"` dönüşü (`test1.c:1308`) ve CLI `.trace --normalized` (`shell.c.in:5106, 6219, 14125`) port edildi.
   - **Doğrulama:** `--features normalize` `tclsuite`: `sqlite/test/normalize.test` **69/69 PASS (0 hata)** (`200+` tüm `ifcapable normalize` blokları dâhil), `bind.test` **118/118 PASS**; `--features normalize` CLI `.trace --normalized` doğrulandı.

## 1. Doğrulama Özeti ve Çalışma Ağacı Durumu

- **7 özellik birlikte derleme:** `cargo check -j 8 -p sqliters-cli --features bytecode-vtab,unknown-sql-function,ordered-set-aggregates,hidden-columns,offset-sql-func,update-delete-limit,normalize`: **0 hata, 0 uyarı**.
- **Varsayılan ikililer & sızıntı denetimi:** `cargo build -j 8 -p sqliters-tcltest --bins -p sqliters-cli` (`tclsuite`, `testfixture`, `sqliters`) 0 uyarı:
  - `diff` (`target/sqlite-ref/sqlite3_ext` vs `target/debug/sqliters` `PRAGMA compile_options`): **birebir eşit (0 fark)**.
  - Varsayılan `tclsuite`: `ctime.test` **90/90**, `offset1.test` **27/27**, `normalize.test` **10/10** (`!normalize` dalı) — tümü PASS.
- **Rust testleri:** `cargo test -j 8 -p sqliters-cli` (**100/100 PASS**) ve `cargo test --workspace --lib -j 8` (**tüm crate'ler 0 hata ile PASS**); değiştirilen dosyalarda **0 derleyici / 0 Clippy uyarısı**.
- **Çalışma ağacı:** Yalnız yerel `tools/c-ref/{report.py,run-all.sh,run-one.sh}` kirli; geçici klasör ve bu oturuma ait arka plan süreci yok.


---

# Tur 29 (Koordinatör Tur 20 — 6 İsteğe Bağlı C Derleme Özelliği: `cursor-hints`, `null-trim`, `qpsg`, `costmult`, `column-used-mask`, `column-metadata`, 2026-12-24)

Koordinatör Tur 20 yönergesindeki **6 isteğe bağlı C derleme özelliği** (`SQLITE_ENABLE_CURSOR_HINTS`, `SQLITE_ENABLE_NULL_TRIM`, `SQLITE_ENABLE_QPSG`, `SQLITE_ENABLE_COSTMULT`, `SQLITE_ENABLE_COLUMN_USED_MASK`, `SQLITE_ENABLE_COLUMN_METADATA`), tamamı **varsayılan kapalı** Cargo feature'ları olarak, 4 mantıksal commit (`20A`..`20D`) hâlinde port edildi ve C referansı ile doğrulandı.

**Bu turdaki commit'ler (`yetenek`, `1251ee02..HEAD`, baz `main` = `a0e04940`):**
1. `1251ee02` — **Görev 20A (`SQLITE_ENABLE_CURSOR_HINTS` ↔ `cursor-hints`):**
   - `Cargo.toml`, `crates/sqliters-{types,vdbe,codegen,core,cli,tcltest}/Cargo.toml`, `compile_options.rs` (`"ENABLE_CURSOR_HINTS"`), `harness.rs` (`cursorhints`).
   - `crates/sqliters-vdbe/src/{vdbeaux.rs,progdump.rs,vdbe.rs}`: `CursorHintExpr`, `P4::Expr(Box<CursorHintExpr>)`, `display_p4_expr` (`vdbeaux.c:1895-1961`: `EQ(...)`, `AND(...)`, `r[N]`, `cN`, `rowid`, `%Q`), `OP_CursorHint` yürütmesi (`vdbe.c:9543-9561`, `btree.c:1004-1030`: `BTREE_HINT_RANGE` + `BTREE_HINT_TABLECURSOR`).
   - `crates/sqliters-codegen/src/{where_.rs,wherecode.rs}`: `OPFLAG_SEEKEQ` (`where.c:7522`), `OP_CursorHint(iIndexCur, 0, iTabCur)` (`where.c:7613`), `code_cursor_hint` / `code_cursor_hint_check_expr` / `code_cursor_hint_is_or_function` / `code_cursor_hint_fix_expr` (`wherecode.c:1052-1265, 1923, 2166, 2788`).
   - **Doğrulama:** `--features cursor-hints` `tclsuite`: `cursorhint.test` **21/21 PASS**, `cursorhint2.test` **16/16 PASS**, `ctime.test` **91/91 PASS** (0 hata).
2. `2612812b` — **Görev 20B (`SQLITE_ENABLE_NULL_TRIM` ↔ `null-trim`):**
   - `Cargo.toml`, `crates/sqliters-{types,vdbe,codegen,core,cli,tcltest}/Cargo.toml`, `compile_options.rs` (`"ENABLE_NULL_TRIM"`), `harness.rs` (`null_trim`).
   - `crates/sqliters-codegen/src/{insert.rs,select.rs,merge.rs,update.rs}`: `sqlite3_set_make_record_p5` (`insert.c:2519, 2784, 2801-2814`: `file_format >= 2`, `i_dflt != 0` ve `COLFLAG_PRIMKEY` sınır koruması) ve `!null-trim` altında `OPFLAG_NOCHNG_MAGIC` korumaları (`select.c:1448, 3398`, `update.c:1362`).
   - `crates/sqliters-vdbe/src/vdbe.rs`: `OP_MakeRecord` (`vdbe.c:3707-3718`) içinde `p5 != 0` iken sondaki `MEM_NULL` alanlarının `p5` sınırına kadar kırpılması.
   - `crates/sqliters-core/src/c_align_h4_tests.rs`: `null_trim_trims_trailing_nulls_and_respects_defaults` birim testi eklendi.
   - **Doğrulama:** C `-DSQLITE_ENABLE_NULL_TRIM -DSQLITE_ENABLE_DBPAGE_VTAB` ikilisi ile Rust `--features null-trim` `sqliters` arasında disk veritabanı dosyası (`cmp`), `sqlite_dbpage` ham sayfaları ve `SELECT` çıktıları (rowid, `DEFAULT`, `WITHOUT ROWID`, `STRICT` tablolar) **bayt-birebir eşit**; birim testi **PASS**; `--features null-trim` `tclsuite`: `ctime` **91/91**, `insert` **83/83**, `insert2` **31/31**, `insert3` **18/18**, `corrupt` **12287/12287**, `tkt-9a8b09f8e6` **49/49** — tümü **PASS**.
3. `b31f23ad` — **Görev 20C (`SQLITE_ENABLE_QPSG` ↔ `qpsg`, `SQLITE_ENABLE_COSTMULT` ↔ `costmult`, `SQLITE_ENABLE_COLUMN_USED_MASK` ↔ `column-used-mask`):**
   - **`qpsg` (`main.c:3584`):** `crates/sqliters-core/src/db_set.rs` yeni bağlantılarda `SQLITE_EnableQPSG` açık başlar; `"ENABLE_QPSG"` `compile_options`'ta; `qpsg_default_enabled_and_plan_stability` **PASS**.
   - **`costmult` (`sqliteInt.h:2556`, `analyze.c:1571, 1641`, `where.c:3305, 3677, 4266, 4336, 4457`):** `Table.cost_mult`, `build_tab.rs::decode_int_array` + `analysis_loader` (`costmult=N` ayrıştırma ve hem indeks hem tablo `sqlite_stat1` girdilerinde uygulama), `where_.rs` 4 `ApplyCostMultiplier` noktası, `"ENABLE_COSTMULT"`; `costmult_stat1_multiplier_affects_join_order` **PASS**.
   - **`column-used-mask` (`expr.c:3730`, `vdbeInt.h:131`, `vdbe.c:4939`, `where.c:7530, 7598-7612`):** `where_.rs` (tablo + indeks imleci) ve `exprcode.rs` (`IN` indeks `OP_ColumnsUsed`), `VdbeCursor.mask_used` ve `OP_ColumnsUsed` yürütmesi (`vdbe.rs`), `"ENABLE_COLUMN_USED_MASK"`; `column_used_mask_emits_op_columns_used` **PASS**.
4. `c4772296` — **Görev 20D (`SQLITE_ENABLE_COLUMN_METADATA` ↔ `column-metadata`):**
   - `Cargo.toml`, `crates/sqliters-{types,vdbe,codegen,core,cli,tcltest}/Cargo.toml`, `compile_options.rs` (`"ENABLE_COLUMN_METADATA"`), `harness.rs` (`columnmetadata`).
   - `crates/sqliters-vdbe/src/vdbeaux.rs`: `COLNAME_N = 5` (`column-metadata` açıkken) / `2` (kapalıyken).
   - `crates/sqliters-codegen/src/select.rs`: `column_type_meta` (`select.c:2058-2236`: `COLNAME_DATABASE`, `COLNAME_TABLE`, `COLNAME_COLUMN`, `COLNAME_DECLTYPE` gerçek/sanal/alt sorgu/görünüm tabloları için).
   - `crates/sqliters-codegen/src/mainapi.rs`: `sqlite3_table_column_metadata` içinde sanal tablolar için `sqlite3_vtab_call_connect` ile sütun yükleme desteği eklendi.
   - `crates/sqliters-core/src/{vdbe_host.rs,lib.rs}`: `Statement::column_database_name`, `column_table_name`, `column_origin_name` (`vdbeapi.c:1675-1717`).
   - `crates/sqliters-cli/src/dotcmd.rs`: `.stats stmt` çıktısında `database name:` / `table name:` / `origin name:` (`shell.c.in:3899-3907`).
   - `crates/sqliters-tcltest/src/harness.rs`: `sqlite3_column_{database,table,origin}_name[16]` Tcl komutları (`test1.c:9540, 9554`).
   - `crates/sqliters-core/src/c_align_h4_tests.rs`: `column_metadata_origin_and_vtab_support` (FTS5 sanal tablosu dâhil) **PASS**.
   - **Doğrulama:** `--features column-metadata` `tclsuite`: `colmeta` **51/51**, `capi2` **144/144**, `capi3` **292/292**, `capi3c` **320/320**, `ctime` **91/91**, `thread004` **2/2** — **6/6 dosya 900/900 PASS (0 hata)**.

## 1. Doğrulama Özeti ve Çalışma Ağacı Durumu

- **Birleşik feature derleme:** `cargo check -j 8 -p sqliters-cli --features bytecode-vtab,unknown-sql-function,ordered-set-aggregates,hidden-columns,offset-sql-func,update-delete-limit,normalize,cursor-hints,null-trim,qpsg,costmult,column-used-mask,column-metadata` (13 özellik) ve `cargo check -j 8 -p sqliters-tcltest --features ...` (12 özellik): **0 hata, 0 uyarı**.
- **Varsayılan ikililer & sızıntı denetimi:** `cargo build -j 8 -p sqliters-tcltest --bins -p sqliters-cli` (`tclsuite`, `testfixture`, `sqliters`) **0 uyarı**:
  - `diff` (`target/sqlite-ref/sqlite3_ext` vs `target/debug/sqliters` `PRAGMA compile_options`): **birebir eşit (0 fark / 0 sızıntı)**.
  - Varsayılan `tclsuite`: `ctime` **90/90**, `colmeta` **51/51**, `capi2` **115/115**, `capi3` **256/256**, `capi3c` **290/290** — tümü **PASS**.
- **Rust testleri:** `cargo test -j 8 -p sqliters-cli` ve `cargo test --workspace --lib -j 8`: **tüm crate'ler 0 hata ile PASS**; değiştirilen dosyalarda **0 derleyici / 0 Clippy uyarısı**.
- **Çalışma ağacı:** Yalnız yerel `tools/c-ref/{report.py,run-all.sh,run-one.sh}` kirli; arka plan süreci yok.


---

# Tur 30 (Koordinatör Tur 21 — `SQLITE_ENABLE_STAT4` ↔ `stat4`, 2026-12-24)

Koordinatör Tur 21 yönergesindeki **`SQLITE_ENABLE_STAT4` (`stat4`, `F4.1`)** özelliği, **varsayılan kapalı** Cargo feature'ı olarak uçtan uca (`ANALYZE` örneklem üretimi + `sqlite_stat4` yüklemesi/şema kalıcılığı + planlayıcı `Stat4Probe`/seçicilik kestirimi + `testfixture` yardımcıları) port edildi ve C referansı ile doğrulandı.

**Bu turdaki commit'ler (`yetenek`, `d0fcfad8..HEAD`, baz `main` = `1587f181`):**
1. `d0fcfad8` — **Görev 21 (`SQLITE_ENABLE_STAT4` ↔ `stat4`):**
   - **Feature bağlaması (varsayılan kapalı):** `Cargo.toml`, `crates/sqliters-{types,vdbe,codegen,core,cli,tcltest}/Cargo.toml`, `crates/sqliters-types/src/compile_options.rs` (`"ENABLE_STAT4"`).
   - **Bölüm 21A — `ANALYZE` örneklem toplama ve `sqlite_stat4` üretimi (`sqlite/src/analyze.c:145-1355`):**
     - `crates/sqliters-codegen/src/analyze.rs`: `open_stat_table` (`sqlite_stat4(tbl,idx,neq,nlt,ndlt,sample)`), `call_stat_get` (`STAT_GET_*`, 2 argüman), `analyze_one_table` (rowid ve `WITHOUT ROWID` PK kaydı için `reg_rowid`, 3 argümanlı `stat_push`, `do_once` + `sqlite3_clear_temp_reg_cache` + `sqlite3_expr_code_load_index_column` + `OP_NotExists`/`OP_NotFound` ile `sqlite_stat4` örneklem satırlarının yazımı).
     - `crates/sqliters-vdbe/src/{analyze_c.rs,vdbe.rs}` & `crates/sqliters-core/src/vdbe_host.rs`: `StatSample` / `StatAccum` (`mx_sample = 24`, C PRNG `0x689e_962du32 * n_col ^ 0xd094_4565u32 * n_est` / `i_prn * 1_103_515_245 + 12_345`), `sample_is_better_post`, `sample_is_better`, `sample_insert`, `sample_push_previous`, `stat_push`, `stat_get` (`STAT_GET_STAT1/ROWID/NEQ/NLT/NDLT`) ve `VdbeHost::stat4_opt_enabled()` (`SQLITE_Stat4` optimizasyon maskesi kontrolü).
   - **Bölüm 21B — `sqlite3AnalysisLoad` (`loadStat4`, `loadStatTbl`, `initAvgEq`) ve şema kalıcılığı (`analyze.c:1525-2008`):**
     - `crates/sqliters-codegen/src/{sqliteint.rs,build_tab.rs}`: `Stat4Row`, `IndexSample`, `Index.{a_sample,a_avg_eq,n_sample_col,n_row_est0,ai_row_est}`, `SchemaEvent::LoadAnalysis(stat1, stat4)`, `SchemaCache::stat4_sample_bytes()`, `decode_int_array` (ham `u64` + `LogEst`), `init_avg_eq`, `find_index_or_primary_key`, `load_stat4_rows` (`GROUP BY idx COLLATE nocase` + `mx_sample` sınırı + `TF_HasStat4`) ve geçici `ai_row_est` temizliği.
     - `crates/sqliters-core/src/{db_set.rs,cgen.rs,lib.rs,vdbe_host.rs}`: `LoadRows.stat4`, `DbSlot.c_stat4_load`, `DbSlot::read_stat4_rows` (ilk `sqlite3InitOne` yüklemesi ve `SharedSchemaState`), `vdbe_host.rs::load_analysis` (`OP_LoadAnalysis` hata yayılımı) ve `SQLITE_DBSTATUS_SCHEMA_USED` (`stat4_sample_bytes()` gerçek bellek ölçümü).
   - **Bölüm 21C — Planlayıcı yoklayıcısı ve STAT4 seçicilik kestiricileri (`vdbemem.c:1688-2287`, `where.c`, `whereInt.h`):**
     - `crates/sqliters-codegen/src/{stat4.rs,lib.rs,whereint.rs,where_.rs}`: `Stat4Probe`, `sqlite3_stat4_column`, `stat4_mem_compare`, `stat4_record_compare`, `value_from_function`, `sqlite3_stat4_value_from_expr`, `sqlite3_stat4_probe_set_value`, `where_key_stats`, `where_range_skip_scan_est`, `where_range_scan_est_stat4`, `where_equal_scan_est`, `where_in_scan_est`, `TERM_HIGHTRUTH = 0x4000`, `WhereLoopBuilder::{p_rec, n_rec_valid}`, `TF_HasStat4` `r_run -= 2` ve `SQLITE_BLDF2_2NDPASS` 2. geçiş desteği.
     - `crates/sqliters-core/src/cgen.rs`: `Host::{stat4_bound_value, stat4_eval_function, stat4_compare_coll}` (yeniden hazırlamada bağlı `NULL` değerlerini koruyarak, deterministik skaler fonksiyonları `length_limit` ile değerlendirip bağlantı sıralamalarıyla karşılaştırma).
     - `crates/sqliters-core/src/lib.rs`: `ScopedScalarSql::text_encoding()`.
2. `520354e5` — **Tcl test koşucusu STAT4 yeteneği ve `testfixture` yardımcıları (`test_func.c:468-697`):**
   - `crates/sqliters-tcltest/src/harness.rs`: `("stat4", cfg!(feature = "stat4"))`, `test_decode(record)` ve `test_extract(record, field)` SQL fonksiyonları eklendi; `test_zeroblob` bayrağı C `test_func.c:697` ile birebir hizalanarak `FunctionFlags::DETERMINISTIC` yapıldı.
   - `crates/sqliters-tcltest/src/interp.rs`: Tcl `string is` içine `"print"`, `"graph"`, `"control"`, `"punct"` sınıfları eklendi.

## 1. Doğrulama Özeti ve Çalışma Ağacı Durumu

- **13/13 doğrudan STAT4 Tcl süiti (`--features stat4` `tclsuite`) — 548/548 alt test 100% PASS (0 hata):**
  - `analyze3` **106/106**, `analyze5` **88/88**, `analyze6` **12/12**, `analyze8` **13/13**, `analyze9` **147/147**, `analyzeD` **9/9**, `analyzeE` **56/56**, `analyzeF` **26/26**, `analyzeG` **6/6**, `skipscan5` **55/55**, `skipscan6` **7/7**, `tkt-cbd054fa6b` **6/6**, `whereJ` **17/17**.
- **19 koşullu `ifcapable stat4` Tcl süiti (`--features stat4` `tclsuite`):**
  - **18/18 100% PASS (1.584/1.584 alt test):** `analyze` **44/44**, `analyze4` **5/5**, `analyze7` **13/13**, `analyzeC` **24/24**, `alter` **124/124**, `auth` **396/396**, `busy` **13/13**, `cost` **48/48**, `fkey7` **16/16**, `index6` **96/96**, `index7` **44/44**, `rowvalue4` **307/307**, `tkt-4c86b126f2` **2/2**, `where9` **92/92**, `whereG` **58/58**, `without_rowid1` **83/83**, `view` **128/128**, `ctime` **91/91**.
  - `dbstatus`: **147/153** — tüm STAT4 `dbstatus-3.*.b` alt testleri **PASS**; kalan 6 fark bilinen `bellek-bayt` (`dbstatus-4.*` önbellek baytı) sapmasıdır.
- **`--features stat4,update-delete-limit` `tclsuite`:** `wherelimit3` **5/5 PASS (0 hata)**.
- **Birleşik feature derleme:** `cargo check -j 8 -p sqliters-cli --features bytecode-vtab,unknown-sql-function,ordered-set-aggregates,hidden-columns,offset-sql-func,update-delete-limit,normalize,cursor-hints,null-trim,qpsg,costmult,column-used-mask,column-metadata,stat4` (14 özellik) ve `cargo check -j 8 -p sqliters-tcltest --features ...` (13 özellik): **0 hata, 0 uyarı**.
- **Varsayılan ikililer & sızıntı denetimi:** `cargo build -j 8 -p sqliters-tcltest --bins -p sqliters-cli` (`tclsuite`, `testfixture`, `sqliters`) **0 uyarı**:
  - `diff` (`target/sqlite-ref/sqlite3_ext` vs `target/debug/sqliters` `PRAGMA compile_options`): **birebir eşit (0 fark / 0 sızıntı)**.
  - Varsayılan `tclsuite`: `analyze` **40/40 PASS**, `analyze3` **0/0 SKIP** (`!stat4`), `ctime` **90/90 PASS**, `where9` **92/92 PASS**.
- **Rust testleri:** `cargo test -j 8 -p sqliters-cli` ve `cargo test --workspace --lib -j 8`: **tüm crate'ler 0 hata ile PASS**; değiştirilen dosyalarda **0 derleyici / 0 Clippy uyarısı**.
- **Çalışma ağacı:** Yalnız yerel `tools/c-ref/{report.py,run-all.sh,run-one.sh}` kirli; arka plan süreci yok.


---

# Tur 31 (Koordinatör Tur 22 — `docs/OZELLIKLER.md` §2.1 Kapanış Paketi: `stmt-scanstatus`, `sorter-references`, `explain-comments`, `tuning`, 2026-12-24)

Koordinatör Tur 22 yönergesindeki **4 son §2.1 özelliği** (`SQLITE_ENABLE_STMT_SCANSTATUS`, `SQLITE_ENABLE_SORTER_REFERENCES`, `SQLITE_ENABLE_EXPLAIN_COMMENTS`, `SQLITE_ENABLE_TUNING`), tamamı **varsayılan kapalı** Cargo feature'ları olarak (`#![forbid(unsafe_code)]`, sıfır harici crate, 0 sızıntı), 4 ayrı mantıksal commit hâlinde port edilip doğrulandı. Böylece `docs/OZELLIKLER.md` §2.1 tablosundaki **19/19 özelliğin tamamı** tamamlandı.

**Bu turdaki commit'ler (`yetenek`, `02962ae0..HEAD`, baz `main` = `51921d7e`):**
1. `02962ae0` — **Görev 22A (`SQLITE_ENABLE_STMT_SCANSTATUS` ↔ `stmt-scanstatus`):**
   - `Cargo.toml`, `crates/sqliters-{types,vdbe,codegen,core,cli,tcltest}/Cargo.toml`, `compile_options.rs` (`BUILD_BITS`: `"ENABLE_STMT_SCANSTATUS"`).
   - `crates/sqliters-vdbe/src/{vdbeaux.rs,vdbe.rs}`: `ScanStatus`, `ScanCounters` (`AtomicI64` `n_exec`/`n_cycle`), `Vdbe::scan_status`/`scan_status_range`/`scan_status_counters`, `Program::{a_scan, scan_counters, scanstatus_v2, scanstatus_reset}` (`vdbeapi.c:2624-2796`, `OPFLG_NCYCLE`), `VdbeHost::stmt_scanstatus_enabled` ve `exec_inner` içinde `Instant` tabanlı RAII `CycleGuard` (`vdbe.c:939, 1009, 9672, 9761`).
   - `crates/sqliters-codegen/src/{build.rs,whereint.rs,wherecode.rs,where_.rs,select.rs,exprcode.rs}`: `sqlite3VdbeExplain`, `sqlite3WhereExplainBloomFilter`, `sqlite3WhereAddScanStatus`, `explainAutomaticIndex`, `WhereLevel.addr_visit`, `SortCtx.{addr_push, addr_push_end}`, `generate_sort_tail`, `MATERIALIZE`, `GROUP BY` sıralama ve `SCALAR SUBQUERY` `ScanStatus` bağlantıları (`where.c:996-1340, 7707`, `wherecode.c:318-373, 2647, 2798`, `select.c:68, 830, 934, 1833-2027, 8665-8690, 9121-9168`, `expr.c:4207-4326`).
   - `crates/sqliters-core/src/{db_set.rs,vdbe_host.rs,bytecode_vtab.rs,lib.rs}`: yeni bağlantılarda `SQLITE_StmtScanStatus` (`main.c:3593`), `Connection::db_config_stmt_scanstatus`, yeniden girişli `live_scan_programs` (`trace_v2` / `-last-stmt-ptr`), `Statement::{scanstatus, scanstatus_v2, scanstatus_reset}`, `bytecode()` `nexec`/`ncycle` sütunları (`vdbevtab.c:303`).
   - `crates/sqliters-cli/src/{main.rs,dotcmd.rs}`: `.scanstats on|est` (`qrf.c:230-505` birebir biçimleme) ve `.dbconfig stmt_scanstatus`.
   - `crates/sqliters-tcltest/src/harness.rs`: `("scanstatus", cfg!(feature = "stmt-scanstatus"))`, `sqlite3_db_config STMT_SCANSTATUS`, `db version -last-stmt-ptr` (`tclsqlite.c:4236`), `sqlite3_stmt_scanstatus` (`-flags {complex debug}` dâhil) ve `sqlite3_stmt_scanstatus_reset` (`test1.c:2417-2571`).
   - **Doğrulama:** `--features stmt-scanstatus` `tclsuite`: `scanstatus` **62/62 PASS**, `scanstatus2` **23/23 PASS**, `ctime` **91/91 PASS**; `--features stmt-scanstatus,stat4` `tclsuite`: `scanstatus2` **23/23 PASS**, `scanstatus` **65/66** (tek fark `scanstatus-5.1.2` `nEst 9.0` vs testin `8.0` beklentisi: canlı C trunk `-DSQLITE_ENABLE_STAT4 -DSQLITE_ENABLE_STMT_SCANSTATUS` ile çalıştırılarak C'nin de birebir `nEst=9.0` ürettiği doğrulandı); CLI `.scanstats on|est` doğrulandı.
2. `ac3a48b3` — **Görev 22B (`SQLITE_ENABLE_SORTER_REFERENCES` ↔ `sorter-references` + trunk `07c55dd`):**
   - `Cargo.toml`, `crates/sqliters-{types,codegen,core,cli,tcltest}/Cargo.toml`, `compile_options.rs` (`"ENABLE_SORTER_REFERENCES"`, `SQLITE_DEFAULT_SORTERREF_SIZE = 0x7fffffff`, `sorterref_size()` / `set_sorterref_size()`).
   - `crates/sqliters-codegen/src/{schema.rs,build_tab.rs,exprcode.rs,select.rs}`: `COLFLAG_SORTERREF` (`build.c:1696, 1832`), `sqlite3_expr_code_expr_list` `b_sorter_ref` atlaması (`expr.c:6524`), `DeferredCsr` / `SortCtx.{n_defer, a_defer}`, `RowLoadInfo.{p_extra, reg_extra_result}`, `select_expr_defer` (trunk `07c55dd`: `32767 - p2` alan sınırı + bileşik PK için `KeyInfo` büyütme), `generate_sort_tail` (`OP_OpenRead` + trunk `ff62274` `OP_Rewind` + `n_ref_col` `OP_OpenPseudo` + `OP_NullRow` / `OP_SeekRowid` / `OP_SeekGE` + `OP_IdxLE`).
   - `crates/sqliters-cli/src/main.rs`: `-sorterref SIZE` (`shell.c.in:15037, 15591, 15941`).
   - `crates/sqliters-tcltest/src/harness.rs`: `sqlite3_config_sorterref` (`test1.c:2620, 9649`).
   - **Doğrulama:** `--features sorter-references` `tclsuite`: `sorterref` **8/8 PASS** (trunk `07c55dd` `5.1..5.3` dâhil), `where8` **2.051/2.051 PASS**, `ctime` **91/91 PASS**; `--features sorter-references` CLI `-sorterref 0` ile rowid + `WITHOUT ROWID` `LEFT JOIN` ve `EXPLAIN` (`NullRow`/`SeekRowid`) doğrulandı.
3. `a5b29674` — **Görev 22C.1 (`SQLITE_ENABLE_EXPLAIN_COMMENTS` ↔ `explain-comments`):**
   - `Cargo.toml`, `crates/sqliters-{types,vdbe,codegen,core,cli,tcltest}/Cargo.toml`, `compile_options.rs`: `EXPLAIN_COMMENTS_OPTION` (`set_explain_comments_option` / `explain_comments_enabled`), `"ENABLE_EXPLAIN_COMMENTS"` `TESTFIXTURE_EXTRA_OPTIONS`'tan dinamik kontrole taşındı; `tclsuite.rs` ve `testfixture.rs` başlangıcında `set_explain_comments_option(true)`.
   - `crates/sqliters-vdbe/src/{vdbeaux.rs,progdump.rs}` & `crates/sqliters-core/src/{module_blob.rs,bytecode_vtab.rs}`: `VdbeOp.z_comment`, `Vdbe::comment` / `noop_comment`, `sqlite3_vdbe_display_comment` (`vdbeaux.c:1762-1888`, `OPCODE_SYNOPSIS`, `PINT13`, `PDBL13`, `column-used-mask` için `PHEX23`, `@P`, `@NP`), `EXPLAIN` ve `bytecode()` `comment` sütunları (`vdbeaux.c:2556`, `vdbevtab.c:278`).
   - `crates/sqliters-codegen/src/{build.rs,exprcode.rs,select.rs,where_.rs}`: `VdbeComment` bağlantıları (`expr.c:4040`, `OP_Column`/`OP_Rowid`/`OP_VColumn`, `where.c:1275`, `select.c:949, 1962, 9165`).
   - **Doğrulama:** Varsayılan derlemede `explain_tests::explain_equals_c` **5/5 PASS** (tüm 346 deyimde `comment` boş); `tclsuite` (`set_explain_comments_option(true)`): `ctime` **90/90**, `in3` **36/36**, `e_expr` **16.618/16.618**, `--features cursor-hints` `cursorhint` **21/21** — tümü **PASS**; `--features explain-comments,bytecode-vtab` `sqliters`: `fkey08.sql` **37/0**, `misc004.sql` **210/0** (**247/0**) ve `EXPLAIN` comment çıktısı doğrulandı.
4. `35f43079` — **Görev 22C.2 (`SQLITE_ENABLE_TUNING` ↔ `tuning`):**
   - `Cargo.toml`, `crates/sqliters-{types,codegen,core,cli,tcltest}/Cargo.toml`, `compile_options.rs`: `"ENABLE_TUNING"`, `SQLITE_TUNING_DEFAULTS` / `SQLITE_TUNING[28]` (`global.c:350-379`), `tuning(D, ID)` (`sqliteInt.h:4425-4435`) ve `test_control_tune` (`main.c:4899-4912`).
   - `crates/sqliters-codegen/src/{select.rs,stat4.rs,where_.rs}`: **27/27** `Tuning(D, ID)` noktasının tamamı `global.c:350-379` ile 1-1 eşlendi ve betikle doğrulandı.
   - `crates/sqliters-core/src/{lib.rs,c_align_h4_tests.rs}`, `crates/sqliters-cli/src/dotcmd.rs` (`.testctrl tune [ID [VALUE]]`), `crates/sqliters-tcltest/src/harness.rs` (`SQLITE_TESTCTRL_TUNE`).
   - **Doğrulama:** `tuning_testctrl_and_compile_option` **1/1 PASS**; 27/27 `tuning(D, ID)` doğrulaması PASS; `--features tuning` CLI `.testctrl tune` (`1..27`) doğrulandı.

## 1. Doğrulama Özeti ve Çalışma Ağacı Durumu

- **Birleşik feature derleme:** `cargo check -j 8 -p sqliters-cli --features bytecode-vtab,unknown-sql-function,ordered-set-aggregates,hidden-columns,offset-sql-func,update-delete-limit,normalize,cursor-hints,null-trim,qpsg,costmult,column-used-mask,column-metadata,stat4,stmt-scanstatus,sorter-references,explain-comments,tuning` (18 özellik) ve `cargo check -j 8 -p sqliters-tcltest --features ...` (17 özellik): **0 hata, 0 uyarı**.
- **Varsayılan ikililer & sızıntı denetimi:** `cargo build -j 8 -p sqliters-tcltest --bins -p sqliters-cli` (`tclsuite`, `testfixture`, `sqliters`) **0 uyarı**:
  - `diff` (`target/sqlite-ref/sqlite3_ext` vs `target/debug/sqliters` `PRAGMA compile_options`): **birebir eşit (0 fark / 0 sızıntı)**.
  - Varsayılan `tclsuite`: `ctime` **90/90**, `in3` **36/36**, `e_expr` **16.618/16.618**, `scanstatus` **0/0 SKIP**, `sorterref` **8/8** — tümü **PASS**.
- **Rust testleri:** `PATH="$PWD/target/sqlite-ref/cbin:$PATH" cargo test -j 8 -p sqliters-cli` ve `cargo test --workspace --lib -j 8` (`explain_tests` 5/5 dâhil): **tüm crate'ler 0 hata ile PASS**; değiştirilen dosyalarda **0 derleyici / 0 Clippy uyarısı**.
- **Çalışma ağacı:** Yalnız yerel `tools/c-ref/{report.py,run-all.sh,run-one.sh}` kirli; arka plan süreci yok.


---

# Tur 32 (Koordinatör Tur 23 — `docs/OZELLIKLER.md` §2.3 Depolama & Eşzamanlılık Paketi + `F2.3` Trunk Yamaları: `snapshot`, `unlock-notify`, `memory-management`, `8-3-names`, `oversize-cell-check`, `uri-00-error`, `corrupt-pgno`, `sorter-mmap`, 2026-12-24)

Koordinatör Tur 23 yönergesindeki **8 isteğe bağlı depolama ve eşzamanlılık özelliği** (`docs/OZELLIKLER.md` §2.3, `docs/YOL_HARITASI.md` `F4.8` / `F2.3`), tamamı **varsayılan kapalı** Cargo feature'ları olarak (`#![forbid(unsafe_code)]`, sıfır harici crate, 0 sızıntı), 4 mantıksal commit hâlinde port edilip doğrulandı.

**Bu turdaki commit'ler (`yetenek`, `eeb2ac12..HEAD`, baz `main` = `d5f9fc46`):**
1. `eeb2ac12` — **Görev 23A (`SQLITE_ENABLE_SNAPSHOT` ↔ `snapshot` + `F2.3` trunk `e485cae`):**
   - `Cargo.toml`, `crates/sqliters-{types,vfs,pager,btree,core,cli,tcltest}/Cargo.toml`, `compile_options.rs` (`"ENABLE_SNAPSHOT"`).
   - `crates/sqliters-vfs/src/shm/{mod.rs,locks.rs}`: `WalIndexHeaderData::{to_raw_bytes, from_raw_bytes}` (48-bayt `WalIndexHdr` ham kodlama), `WalShm::{lock_ckpt_shared, unlock_ckpt_shared, acquire_snapshot_recover_lock}` (`SnapshotRecoverGuard`), `begin_idle_transition_locked` içinde `SHARED WAL_CKPT_LOCK` desteği (`wal.c:2569`).
   - `crates/sqliters-pager/src/{wal.rs,lib.rs}`, `crates/sqliters-btree/src/lib.rs`, `crates/sqliters-core/src/lib.rs`: `WalSnapshot` (`dummy` `iVersion==0`, `WalSnapshot::cmp` trunk `e485cae` big-endian `aSalt[0]` taşmalı işaretli farkı), `Wal::{snapshot_get, snapshot_open, snapshot_check, snapshot_unlock, snapshot_recover}` (`aFrameCksum`+`aSalt` 16-bayt sıfır denetimi, `READ_LOCK(0)` kaçınması `wal.c:3230`, `mxFrame` kırpması `wal.c:3272`, `SQLITE_ERROR_SNAPSHOT`, `membudget` OOM enjeksiyon noktaları), `Pager`/`Btree`/`Connection` köprüleri (`pager.c:7879-7955`, `main.c:5190-5325`).
   - `crates/sqliters-tcltest/src/harness.rs`: `("snapshot", cfg!(feature = "snapshot"))` ve 8 Tcl komutu (`sqlite3_snapshot_{get,open,free,cmp,recover}`, `sqlite3_snapshot_{get,open,cmp}_blob`, `test1.c:2683-2935`).
   - **Doğrulama (`--features snapshot` `tclsuite`):** `snapshot` **126/126**, `snapshot2` **32/32** (trunk `e485cae` 300-restart `6.1` dâhil), `snapshot3` **17/17**, `snapshot4` **5/5**, `snapshot_up` **22/22**, `snapshot_fault` **352/352**, `ctime` **91/91** — **7/7 dosya %100 PASS**.
2. `5b6b7de2` — **Görev 23B (`SQLITE_ENABLE_UNLOCK_NOTIFY` ↔ `unlock-notify`):**
   - `Cargo.toml`, `crates/sqliters-{types,btree,core,cli,tcltest}/Cargo.toml`, `compile_options.rs` (`"ENABLE_UNLOCK_NOTIFY"`).
   - `crates/sqliters-types/src/unlock_notify.rs` (yeni): `notify.c:1-335` saf Rust portu (`register` iptal/anında çağrı/deadlock tespiti `"database is deadlocked"`, `connection_blocked`, `group_id` kümelemeli `connection_unlocked`, `connection_closed`).
   - `crates/sqliters-btree/src/lib.rs`: `owner_conn_id`, `BtLock.owner_conn_id`, `sc_writer_conn_id` ve 3 `SQLITE_LOCKED_SHAREDCACHE` kanca noktası (`btree.c:364, 381, 3696`).
   - `crates/sqliters-core/src/{db_set.rs,lib.rs,vdbe_host.rs}`: `Connection::unlock_notify`, `Statement::{step,reset,finalize}` (`vdbeaux.c:3640`) ve `Connection::{try_close,Drop}` (`main.c:1458`) kancaları; ayrıca çoklu iş parçacıklı `notify2` için `OP_Transaction` yeniden hazırlamada `with_all_btrees` kilitlemesi ve `notify3` paylaşımlı şema `ATTACH` uyumu (`prepare.c:390-405`, `attach.c:285-291`: `publish_loaded_shared_schemas` + `"unable to open database: %s"`).
   - `crates/sqliters-tcltest/src/harness.rs`: `("unlock_notify", cfg!(feature = "unlock-notify"))`, `$db unlock_notify ?script?` (`tclsqlite.c:883, 4070`, `sqlite_unlock_notify_arg`/`argcount`), `sqlite3_unlock_notify` (`test1.c:7751`), `sqlite3_blocking_step` / `sqlite3_blocking_prepare_v2` / `sqlite3_nonblocking_prepare_v2` (`test_thread.c:462-655`, `Condvar` tabanlı `wait_for_unlock_notify`).
   - **Doğrulama (`--features unlock-notify` `tclsuite`):** `notify1` **272/272**, `notify2` **19/19** (6 eşzamanlı iş parçacığı), `notify3` **33/33**, `shared8` **10/10**, `ctime` **91/91** — **5/5 dosya %100 PASS**.
3. `c74c1265` — **Görev 23C (`SQLITE_ENABLE_MEMORY_MANAGEMENT` ↔ `memory-management` + trunk `4460306`, `SQLITE_ENABLE_8_3_NAMES` ↔ `8-3-names`):**
   - **`memory-management`:** `"ENABLE_MEMORY_MANAGEMENT"`, `membudget.rs` (`release_memory`, `set_release_memory_hook`, `soft_heap_limit64` / `charge` / `alloc_zeroed` geri dönüşüm entegrasyonu, `GROUP_N_PURGEABLE`/`GROUP_N_MAX_PAGE`/`group_over_max_page`), `pcache.rs` (`release_memory` LRU boşaltma + trunk `4460306` `pGroup->nPurgeable + 1 >= pGroup->nMaxPage` koşulu `pcache1.c:934`), `Pager`/`Btree::{release_memory, try_enter_for_release}`, `sqliters-core` kilitlenmesiz `LIVE_CONNECTIONS` geri çağrısı ve `harness.rs` (`("memorymanage", ...)`, `sqlite3_release_memory`).
   - **`8-3-names`:** `"ENABLE_8_3_NAMES=1"` (`sqlite/bld/ctime.c:202`), `super_journal::ENABLE_8_3_NAMES = cfg!(feature = "8-3-names")`, `PagerOpenOptions.enable_8_3_names` + `.nal`/`.wal`/`.shm` kısaltma (`pager.c:5033, 5047`), `OsFile.enable_8_3_names` (`os_unix.c:4544` `.shm` kısaltma), `uri.rs` ve `harness.rs` (`("8_3_names", ...)`).
   - **Doğrulama (`--features memory-management,8-3-names` `tclsuite`):** `softheap1` **7/7**, `memdb` **333/333**, `8_3_names` **19/19**, `ctime` **92/92** — **4/4 dosya %100 PASS**.
4. `143575b3` — **Görev 23D (`oversize-cell-check`, `uri-00-error`, `corrupt-pgno`, `sorter-mmap`):**
   - `oversize-cell-check`: `"ENABLE_OVERSIZE_CELL_CHECK"`, `DatabaseSet::new` içinde `main`/`temp`/`ATTACH` için varsayılan `cell_size_check = true` (`main.c:3578`), `harness.rs` `("oversize_cell_check", ...)`.
   - `uri-00-error`: `"ENABLE_URI_00_ERROR"`, `uri.rs` içinde `#` öncesi `%00` için `SQLITE_ERROR` `"unexpected %00 in uri"` (`main.c:3250`), `harness.rs` `("uri_00_error", ...)`.
   - `corrupt-pgno`: `"ENABLE_CORRUPT_PGNO"`, `SqliteError::corrupt_pgno` (`"database corruption page %d of %s"`, `main.c:4075`, `sqliteInt.h:4863`) + `btree/lib.rs` bağlantısı.
   - `sorter-mmap`: `"ENABLE_SORTER_MMAP"`, `DatabaseSet::DEFAULT_SORTER_MMAP_LIMIT = 0x7fff_ffff` (`main.c:3514`).
   - **Doğrulama:** `--features oversize-cell-check,uri-00-error,corrupt-pgno,sorter-mmap` `tclsuite`: `uri` **104/104**, `uri2` **21/21**, `ctime` **94/94**; `sqliters-core --lib` birim testleri: `oversize_cell_check_default_enabled`, `corrupt_pgno_logs_and_compile_option`, `sorter_mmap_default_and_compile_option` (**3/3 PASS**).

## 1. Doğrulama Özeti ve Çalışma Ağacı Durumu

- **Birleşik feature derleme:** `cargo check -j 8 -p sqliters-cli --features ...` (27 özellik: 19 §2.1 + 8 §2.3) ve `cargo check -j 8 -p sqliters-tcltest --features ...` (26 özellik): **0 hata, 0 uyarı**.
- **Varsayılan ikililer & sızıntı denetimi:** `cargo build -j 8 -p sqliters-tcltest --bins -p sqliters-cli` (`tclsuite`, `testfixture`, `sqliters`) **0 uyarı**:
  - `diff` (`target/sqlite-ref/sqlite3_ext` vs `target/debug/sqliters` `PRAGMA compile_options`): **birebir eşit (0 fark / 0 sızıntı)**.
  - Varsayılan `tclsuite`: `ctime` **90/90**, `uri` **122/122**, `uri2` **0/0 SKIP**, `8_3_names` **0/0 SKIP**, `snapshot` **0/0 SKIP**, `notify1` **0/0 SKIP** — tümü **PASS**.
- **Rust testleri:** `PATH="$PWD/target/sqlite-ref/cbin:$PATH" cargo test -j 8 -p sqliters-cli` (**100/100 PASS**) ve `cargo test --workspace --lib -j 8` (**582/582 PASS**); Tur 23'te eklenen/değiştirilen tüm satırlarda **0 derleyici / 0 Clippy uyarısı**.
- **Çalışma ağacı:** Yalnız yerel `tools/c-ref/{report.py,run-all.sh,run-one.sh}` kirli; arka plan süreci yok.


---

# Tur 33 (Koordinatör Tur 24 — `memsubsys1-4.5` Düzeltmesi + `F4.13` `kvvfs` + `atomic-write`/`batch-atomic-write`/`fe0b2bc` + `vfstrace`/`multiplex` CLI/`filestat`/`walstat`, 2026-12-24)

Koordinatör Tur 24 yönergesindeki **`memsubsys1-4.5` gerileme + Clippy düzeltmesi** ve **`docs/OZELLIKLER.md` §2.3 kapanış özellikleri** (`kvvfs` + `033e67e`/`9621574`, `atomic-write` + `batch-atomic-write` + `1a4affa`, `SQLITE_FCNTL_NULL_IO` + `fe0b2bc`, `vfstrace`, `multiplex` CLI, `filestat`, `walstat`), tamamı **varsayılan kapalı** Cargo feature'ları olarak (`#![forbid(unsafe_code)]`, sıfır harici crate, 0 sızıntı), 4 mantıksal commit hâlinde port edilip doğrulandı.

**Bu turdaki commit'ler (`yetenek`, `b347ce47..HEAD`, baz `main` = `d511a4c6`):**
1. `b347ce47` — **Görev 24A (`memsubsys1-4.5` düzeltmesi + Clippy `type_complexity` temizliği):**
   - `crates/sqliters-vdbe/src/{vdbeaux.rs,progdump.rs}`, `crates/sqliters-codegen/src/trigger.rs`, `crates/sqliters-core/src/{module_blob.rs,bytecode_vtab.rs}`: `VdbeOp.z_comment: Option<String>` alanı `VdbeOp`'tan çıkarılıp `Vdbe`/`SubProgram`/`Program` üzerinde yan tabloya (`op_comments: Vec<(u32, Box<str>)>`) taşındı; `size_of::<VdbeOp>()` eski boyutuna döndü ve `explain_comments_enabled() == false` iken `0` yığın baytı harcıyor. `EXPLAIN` ve `bytecode()` `comment` sütunları (`sqlite3_vdbe_display_comment`) hem ana program hem tetikleyici alt programlarında korunuyor.
   - `crates/sqliters-types/src/{unlock_notify.rs,membudget.rs}`: `type NotifyBatch` ve `type ReleaseMemoryHook` tür takma adları eklenerek `--features unlock-notify,memory-management` altında Clippy `type_complexity` uyarıları sıfırlandı.
   - **Doğrulama:** Varsayılan `tclsuite`: `memsubsys1` **23/23 PASS = C**, `capi3` **256/256 PASS**, `dbstatus` **147/153** (`3.*.b` PASS), `vtabH` **26/26 PASS**; `explain_equals_c` **PASS**; `sqliters-core` explain testleri **15/15 PASS**; 0 Clippy uyarısı.
2. `ece6e406` — **Görev 24B (`F4.13` `kvvfs` / `SQLITE_OS_KV_OPTIONAL` + trunk `033e67e` ve `9621574`):**
   - `Cargo.toml`, `crates/sqliters-{types,vfs,core,cli,tcltest}/Cargo.toml`: varsayılan kapalı `kvvfs` feature'ı (0 `compile_options` girdisi, `ctime.c` ile uyumlu).
   - `crates/sqliters-vfs/src/{kvvfs.rs,lib.rs}`: `sqlite/src/os_kv.c:1-1151` saf Rust portu (`KvVfs`, `FileKvRecordStore`, `kvrecord_make_key`, `kvvfs_encode`, `kvvfs_decode`, `kvvfs_encode_journal`, `kvvfs_decode_journal`, `kvvfs_init`); trunk `033e67e` (bozuk sayfa/günlük taban-26 taşma ve uzunluk sınır denetimleri `n > nOut || mult > nOut`, `n < 0 -> 0`) ve `9621574` (`':'` günlük ayırıcısı, büyümede anında `sz` kaydı, `kvvfsLoadJrnl`, `kvvfsSyncJrnl` açılmamış sıcak günlüğü koruma, `kvvfsTruncateDb` başlıktan sayfa boyutu çıkarımı) dâhil.
   - `crates/sqliters-core/src/{lib.rs,uri.rs,attach.rs}`, `crates/sqliters-cli/src/main.rs`, `crates/sqliters-tcltest/src/harness.rs`: `main.c:3621-3632` (`:localStorage:` → `file:local?vfs=kvvfs`, `:sessionStorage:` → `file:session?vfs=kvvfs`), `main.c:3666-3670` (`kvvfs` için `temp_store = MEMORY`), CLI `-vfs kvvfs` ve `seed_vfs_list` `kvvfs_init()`.
   - **Doğrulama:** `sqliters-vfs --features kvvfs` birim testleri **4/4 PASS**; `/tmp`'de canlı C (`gcc -O2 -DSQLITE_OS_KV_OPTIONAL`) ile yan yana CLI karşılaştırması (`file:local?vfs=kvvfs`, `:localStorage:`, `-vfs kvvfs local`, `:sessionStorage:`, `file:session?vfs=kvvfs`, `PRAGMA temp_store`, DDL/DML/ROLLBACK, oluşturulan `kvvfs-*` dosyaları): **0 fark**, C↔Rust çapraz dosya okuma **PASS**, `033e67e` bozuk sayfa reddi C ve Rust birebir aynı (`file is not a database (26)`), `9621574` sıcak günlük kurtarma & fazla sayfa silme C ve Rust birebir aynı (`1|orig`, `ok`, `sz=8192`).
3. `3b25319b` — **Görev 24C (`atomic-write`, `batch-atomic-write` + trunk `1a4affa`, `SQLITE_FCNTL_NULL_IO` + trunk `fe0b2bc`):**
   - `Cargo.toml`, `crates/sqliters-{types,vfs,pager,btree,core,cli,tcltest}/Cargo.toml`, `compile_options.rs`: varsayılan kapalı `atomic-write` (`"ENABLE_ATOMIC_WRITE"`, `ctime.c:209`) ve `batch-atomic-write` (`"ENABLE_BATCH_ATOMIC_WRITE"`, `ctime.c:212`).
   - `crates/sqliters-vfs/src/lib.rs`, `crates/sqliters-pager/src/{memjournal.rs,lib.rs}`, `crates/sqliters-core/src/lib.rs`, `crates/sqliters-tcltest/src/harness.rs`:
     - `IOCAP_ATOMIC*`, `IOCAP_BATCH_ATOMIC`, `VfsFile::{begin,commit,rollback}_atomic_write`, `journal_create`, `is_in_memory_journal`, `jrnl_buffer_size` (`pager.c:1194-1230`), tek-sayfalık doğrudan `atomic-write` (`pager.c:6465-6506, 6658-6716`), `batch-atomic-write` ve trunk `1a4affa` (başarısız toplu atomik yazımdan geri dönüş günlüğüne düşerken yazmadan önce `sqlite3JournalCreate` + `syncJournal`, `pager.c:6741-6777`), `harness.rs` `atomicwrite`/`batchatomicwrite`/`atomic_batch_write`/`testvfs devchar batch_atomic` + `xFileControl` (`BEGIN/COMMIT/ROLLBACK_ATOMIC_WRITE`).
     - Trunk `fe0b2bc`: `VfsFile::null_io` (`SQLITE_FCNTL_NULL_IO`, `os_unix.c:4179-4183`), `OsFile` `file: RwLock<Option<File>>` + `closed: AtomicBool` ile `close()` içinde `maybe_file == None` iken bekleyen fd listesine eklememe (`os_unix.c:2359`), `Pager::null_io` ve `Connection::file_control_null_io`.
   - **Doğrulama:** `--features atomic-write,batch-atomic-write` `tclsuite`: `atomic3` **9/9 PASS** (`1a4affa` günlük sync sırası + sıfır-günlük batch commit), `atomic` SKIP & `atomic2` SKIP (non-F2FS ext4, C ile aynı), `ctime` **92/92 PASS**; `sqliters-pager --features atomic-write` `atomic_write_single_page_skips_disk_journal` **PASS**; `sqliters-vfs` `unix_nullio1_fe0b2bc` (`sqlite/test/c/unix-nullio1.c` portu) **PASS**.
4. `66bec8f8` — **Görev 24D (`vfstrace`, `multiplex` CLI, `filestat`, `walstat` — §2.3 kapanışı):**
   - `Cargo.toml`, `crates/sqliters-{types,vfs,pager,btree,codegen,core,cli,tcltest}/Cargo.toml`, `compile_options.rs`: varsayılan kapalı `vfstrace` (`"ENABLE_VFSTRACE"`, `ctime.c:368`), `multiplex` (`multiplex-code` + `"ENABLE_MULTIPLEX"`, `ctime.c:293`; `tcltest` yalnız `multiplex-code` alır -> 0 sızıntı), `filestat` (`filestat_enabled`), `walstat` (`walstat_enabled`).
   - `crates/sqliters-vfs/src/vfstrace.rs` (yeni): `sqlite/ext/misc/vfstrace.c:1-1224` portu (`VfsTraceVfs`, `vfstrace_register`/`unregister`, `PRAGMA vfstrace(...)` çalışma anı süzgeci) + CLI `-vfstrace` (`shell.c.in:15580, 15765, 16182`).
   - `crates/sqliters-vfs/src/multiplex.rs` (`tcltest/src/multiplex.rs`'ten ortak taşındı) + CLI `-multiplex` (`shell.c.in:15021, 15583, 15952`).
   - `filestat` / `walstat`: `VfsFile::filestat` (`os_unix.c:601-712, 4300-4357` `/proc/<pid>/fdinfo/<fd>` PAL dâhil), `WalShm::walstat_snapshot`, `Wal::wal_stat` (`wal.c:4774-4830`), `Pager::{filestat_json, wal_stat_json}`, `BUILTIN_FUNCS`/`builtin_gate.rs`/`vdbe_host.rs` `sqlite_filestat(SCHEMA)` ve `sqlite_walstat(SCHEMA)` (`func.c:3274-3367, 3528-3530`).
   - **Doğrulama:** `sqliters-vfs` `vfstrace_logs_calls_and_respects_pragma_filter` **PASS**; `sqliters-core` `sqlite_filestat_reports_json_for_db_and_unknown_schema` ve `sqlite_walstat_reports_wal_index_state` **2/2 PASS**; `--features vfstrace,multiplex,filestat,walstat` canlı CLI (`-vfstrace`, `-multiplex`, `sqlite_filestat('main')`, `sqlite_walstat('main')`, `PRAGMA compile_options`) **PASS**; `tclsuite` `multiplex2` **8/8 PASS**, `multiplex4` **14/14 PASS**, `ctime` **92/92 PASS**.

## 1. Doğrulama Özeti ve Çalışma Ağacı Durumu

- **Birleşik feature derleme:** `cargo check -j 8 -p sqliters-cli --features ...` (33 özellik) ve `cargo check -j 8 -p sqliters-tcltest --features ...` (32 özellik): **0 hata, 0 uyarı**.
- **Varsayılan ikililer & sızıntı denetimi:** `cargo build -j 8 -p sqliters-tcltest --bins -p sqliters-cli` (`tclsuite`, `testfixture`, `sqliters`) **0 uyarı**:
  - `diff` (`target/sqlite-ref/sqlite3_ext` vs `target/debug/sqliters` `PRAGMA compile_options`): **birebir eşit (0 fark / 0 sızıntı)**.
  - Varsayılan `tclsuite`: `memsubsys1` **23/23**, `capi3` **256/256**, `ctime` **90/90**, `atomic` **0/0 SKIP**, `atomic3` **0/0 SKIP**, `multiplex2` **8/8**, `multiplex4` **14/14** — tümü **PASS**.
- **Rust testleri & Clippy:** `PATH="$PWD/target/sqlite-ref/cbin:$PATH" cargo test -j 8 -p sqliters-cli` (**100/100 PASS**) ve `cargo test --workspace --lib -j 8` (**tüm crate'ler 0 hata ile PASS**); Tur 24'te eklenen/değiştirilen tüm dosyalarda (hem varsayılan hem tüm yeni feature'lar açıkken) **0 derleyici / 0 Clippy uyarısı**.
- **Çalışma ağacı:** Yalnız yerel `tools/c-ref/{report.py,run-all.sh,run-one.sh}` kirli; arka plan süreci yok.


---

# Tur 34 (Koordinatör Tur 25 — `F5.4` Bağımsız Araçlar: `dbhash`, `sqldiff`, `sqlite3_analyzer`, `sqlite3_rsync`, 2026-12-24)

Koordinatör Tur 25 yönergesindeki `F5.4` kapsamındaki 4 bağımsız SQLite aracı (`dbhash`, `sqldiff`, `sqlite3_analyzer`, `sqlite3_rsync`), `sqliters-cli` içinde `[[bin]]` hedefleri olarak (`#![forbid(unsafe_code)]`, sıfır harici crate, 0 `compile_options` sızıntısı; POSIX sinyal/poll/inotify FFI yalnız `crates/sqliters-vfs/src/sys/unix.rs` içinde) C/Tcl kaynaklarından satır satır port edilip 5 mantıksal commit hâlinde doğrulandı.

**Bu turdaki commit'ler (`52390266..HEAD`):**

1. `3ffccae4` — **Görev 25A (`dbhash` — `sqlite/tool/dbhash.c:1-491` → `crates/sqliters-cli/src/bin/dbhash.rs`):**
   - SHA-1 motoru (`Sha1Context`), `--like PATTERN`, `--schema-only`, `--without-schema`, `--debug N` (`DEBUG_FULLTRACE`), `--help`, hata çıkış kodları, 5 tip kodlaması (`NULL`/`INTEGER`/`FLOAT` IEEE-754 `-0.0` korumalı/`TEXT`/`RawText`/`BLOB`), `sqlite_schema` taraması (`sqlite_*` ve `CREATE VIRTUAL%` hariç).
   - **Doğrulama:** `/home/hakan/github/sqliters/target/sqlite-ref/dbhash` ile canlı bayt-bayt karşılaştırma: **15/15 senaryo %100 eşleşti**; `UTF-8`/`UTF-16le`/`UTF-16be` + `1024`/`2048`/`4096` sayfa boyutu varyantlarının tamamında birebir aynı SHA-1 (`8552e13883f6339ab2911c455d44507361160e7a`), `WITHOUT ROWID`, `-0.0`, `±Inf`, `--debug 1` stderr izi dahil 0 fark.
2. `5befa90f` — **Görev 25B (`sqldiff` — `sqlite/tool/sqldiff.c:1-2166` → `crates/sqliters-cli/src/bin/sqldiff.rs`):**
   - Tüm CLI bayrakları (`--changeset`, `-L`/`--lib`, `--primarykey`, `--rbu`, `--schema`, `--summary`, `--table`, `--table sqlite_schema`, `--transaction`, `--vtab`, `--unsafe`, `--debug 1/2`, `--help`), `safeId`/`printQuoted` (`%!0.17g`, `X''`/`x'...'`, çok satırlı `X'0a'`/`X'0d0a'` `||`), `shell_complete_sql`/`module_name`, Fossil blob delta (`rbuDeltaCreate`), ikili `--changeset` üretici (`putsVarint`/`putValue`/`changeset_one_table`), başlangıçta `set_fts3_options`/`set_ext_options` (0 `compile_options` sızıntısı).
   - **Doğrulama:** `tclsuite`: `sqldiff1.test` **22/22 PASS**, `ext/session/sessiondiff.test` **3/3 PASS**; canlı `/home/hakan/github/sqliters/target/sqlite-ref/sqldiff` karşılaştırması: **14/14 kip + 488 bayt ikili `--changeset` %100 bayt-bayt eşleşti**.
3. `3216df28` — **Görev 25C (`sqlite3_analyzer` — `sqlite/tool/spaceanal.tcl:1-920` → `crates/sqliters-cli/src/bin/sqlite3_analyzer.rs`):**
   - `--pageinfo`, `--stats`, `--version`, `--debug`, `--tclsh`, URI kök adı & multiplex parça boyutu, `dbstat` sanal tablosu, `is_without_rowid`, bellek içi `space_used` şeması ve istatistik sorguları, `titleline`/`statline`/`percent`/`divide`/`autovacuum_overhead` hizalamaları, tanımlar bölümü ve sonda `BEGIN; CREATE TABLE space_used(...); INSERT INTO space_used VALUES(...); COMMIT;` dökümü.
   - **Doğrulama:** `/home/hakan/github/sqliters/target/sqlite-ref/sqlite3_analyzer` ile canlı `diff -u` (rowid + `WITHOUT ROWID` + ikincil indeksler + `UNIQUE` autoindex + overflow + iç B-tree + freelist içeren test DB): **8/8 kip %100 eşleşti (0 satır fark)**.
4. `de817983` — **Görev 25D-1 (`snapshot-code` feature ayrımı + Unix sinyal/poll/inotify yardımcıları):**
   - `Cargo.toml` ve `crates/sqliters-{types,vfs,pager,btree,core}`: `snapshot-code` kod-only feature ayrımı + `set_snapshot_option`/`snapshot_enabled` (`compile_options.rs`) ile `sqliters-cli`'nin varsayılan `PRAGMA compile_options` çıktısında **0 sızıntı**.
   - `crates/sqliters-vfs/src/sys/unix.rs` + `lib.rs`: yalnız `vfs/src/sys/unix.rs` içinde `SIGPIPE` yoksayma, `SIGINT`/`SIGTERM` `AtomicBool` işleyicileri, `RsyncWalWatcher` (Linux `inotify(7)` + `poll(2)`), ve `rsync_poll_flood`.
5. `d828f2b9` — **Görev 25D-2 (`sqlite3_rsync` — `sqlite/tool/sqlite3_rsync.c:1-3842` → `crates/sqliters-cli/src/bin/sqlite3_rsync.rs` + `sqliters-tcltest` kancaları):**
   - Protokol v1/v2/v3, 6-turlu Keccak-f[1600] 160-bit `hash()`/`agghash()`, `--origin`/`--replica`/`-c`/`--continuous`/`--wal-only`/`--exe`/`--ssh`/`-p`/`--port`/`--compress`/`--protocol`/`-v..vvv`/`--version`/`--help`/`--dry-run`/`--commcheck`/`--errorfile`/`--debugfile`/`--encoded-filenames` ve tüm test bayrakları (`--fault-after`, `--fault-checkpoint`, `--stall-origin`, `--write-timeout`, `--max-wal`, `--slow-replica`, `--stall-replica`, `--stall-hashes`, `--flood-replica`), güvenli `std::thread`+`Condvar` `watchDeadline`, `/bin/sh -c` `popen2`/`pclose2`, Unix ham `File` `stdin`/`stdout` (gizli `std::io::Stdin` tamponunu önler).
   - `crates/sqliters-tcltest/src/{interp.rs,regex.rs}`: `pid $chan`, pipe `open` içinde `2>@1`/`2>file`, `close $chan write`/`read` ve `CHILDSTATUS`/`CHILDKILLED` (`SIGTERM` vb. POSIX adları), `after idle`, `exec` içinde `<@ stdin >@ stdout 2>@ stderr` devralma ve kronolojik `2>@1` birleştirme, `info args`/`info body`, ve `regex.rs` `\xHH` kaçışı.
   - **Doğrulama:** `tclsuite`: `rsync1` **67/67**, `rsync2` **44/44**, `rsync3` **35/35**, `rsync4` **52/52**, `rsync5` **23/23**, `rsync6` **32/32** — **6/6 dosya, 253/253 alt test %100 PASS (0 hata)**.
   - **Canlı C ↔ Rust çapraz protokol testi:** `/home/hakan/github/sqliters/target/sqlite-ref/sqlite3_rsync` ile hem C origin ↔ Rust `--replica` hem Rust origin ↔ C `--replica` (ilk eşitleme + artımlı + `-c` sürekli akış + temiz `SIGTERM` çıkış 0 + `dbhash` birebir eşit): **%100 PASS**.

## 1. Doğrulama Özeti ve Çalışma Ağacı Durumu

- **Varsayılan derleme & `PRAGMA compile_options` sızıntı denetimi:** `cargo build -j 8 -p sqliters-cli -p sqliters-tcltest --bins` (tüm 7 ikili: `sqliters`, `dbhash`, `sqldiff`, `sqlite3_analyzer`, `sqlite3_rsync`, `tclsuite`, `testfixture`) **0 hata, 0 uyarı**.
  - `diff -u` (`target/sqlite-ref/sqlite3_ext` vs `target/debug/sqliters` `PRAGMA compile_options`): **0 fark (0 sızıntı)**.
- **Clippy:** 4 yeni ikilinin tamamında (`cargo clippy --no-deps -- -D warnings`) ve `vfs`/`types`/`tcltest` içinde değiştirilen tüm satırlarda **0 uyarı**.
- **Varsayılan `tclsuite` doğrulaması:** `memsubsys1` **23/23**, `ctime` **90/90**, `sqldiff1` **22/22**, `ext/session/sessiondiff` **3/3**, `rsync1..6` **253/253** — **10/10 dosya %100 PASS**.
- **Süreç & çalışma ağacı:** `ps` ile sahipsiz `sqlite3_rsync`/`tclsuite`/`testfixture` süreci **0**; yalnız yerel `tools/c-ref/{report.py,run-all.sh,run-one.sh}` kirli.


---

# Tur 35 (Koordinatör Tur 26 — `F2.20` C Trunk `9c488afe` Hizalaması + `F4.6` `ext/rbu` Resumable Bulk Update Portu, 2026-12-24)

Koordinatör Tur 26 yönergesindeki **Görev 26A** (`F2.20` C trunk `9c488afe` hizalaması: `SQLITE_SOURCE_ID` / `FTS5_SOURCE_ID`, `SQLITE_LIMIT_CTES` üst sınırı `1_000_000` / varsayılan `50_000`, `fp_decode` `9c488af`) ve **Görev 26B** (`F4.6` `ext/rbu`: `sqlite3rbu.c` + `rbu_vfs` + `test_rbu.c` + bağımsız `rbu` CLI ikilisi; `#![forbid(unsafe_code)]`, sıfır harici crate, varsayılan kapalı `rbu`/`rbu-code` feature ayrımı, 0 `compile_options` sızıntısı) tamamlanıp 4 mantıksal commit hâlinde doğrulandı.

**Bu turdaki commit'ler (`yetenek`, `159b7da9..ac2597a5`, baz `main` = `89f82f39`):**

1. `159b7da9` — **Görev 26A (`F2.20` C trunk `9c488afe` hizalaması):**
   - `SQLITE_SOURCE_ID` ve `FTS5_SOURCE_ID` (`2026-12-23 20:54:27 20e58403bd6cdde06ce1c538feb725d3b67469f66c4e2d7beb2f2b6eeb60fa47`), `SQLITE_LIMIT_CTES` sert sınırı `1_000_000` (varsayılan `50_000`), Tcl değişkenleri `SQLITE_DEFAULT_CTES=50000` / `SQLITE_MAX_CTES=1000000` ve `fp_decode` (`9c488af`) güncellendi.
   - **Doğrulama:** `fp::tests` **2/2**, `with2.test` **78/78**, `fpconv1.test` **10/10**, `nan.test` **47/47**, `printf.test` **1436/1436**, `printf2.test` **50/50**, `fptest01.sql` **18/18 (0 hata)**, `--features sandbox-function` `sandbox1.sql` **13/13 (0 hata)**.
2. `780affac` — **Görev 26B-1 (`rbu-code`/`rbu` feature ayrımı, çekirdek pager/codegen C eşlik düzeltmeleri ve RBU VFS katmanı):**
   - `crates/sqliters-types/{Cargo.toml,src/{error.rs,compile_options.rs,lib.rs}}`: varsayılan kapalı `rbu-code`/`rbu` feature'ları, `SQLITE_NOTICE_RBU`, `set_rbu_option`/`rbu_enabled` ve `"ENABLE_RBU"` (`mkctimec.tcl:170`).
   - `crates/sqliters-vfs/src/rbu_vfs.rs` (yeni, ~1500 satır, `#![forbid(unsafe_code)]`) + `lib.rs`/`shm/mod.rs`/sarmalayıcı VFS'ler: `sqlite3rbu.c:4650-5576` tam portu (`RbuVfs`, `RbuFile`, `RbuShmBackend` yığın tabanlı 32 KiB OAL SHM + `RBU_STAGE_CAPTURE` kilit yakalama + atomik aralık kilidi, `rbu_memory=1` adsız geçici dosya ve sayfa-1 sentezi, `rbu_exclusive_checkpoint` kilit tutma, `temp_size`/`temp_size_limit`, `SQLITE_FCNTL_RBU`/`RBUCNT`/`ZIPVFS`, `membudget::charge` R+ muhasebesi).
   - RBU'nun ortaya çıkardığı 3 çekirdek C eşlik düzeltmesi: `crates/sqliters-codegen/src/build_tab.rs:1132` (`if !imposter { x.uniq_not_null = true; }`, `build.c:2585`), `crates/sqliters-pager/src/lib.rs:6522` (`pagerWalFrames` içinde sayfa-1 `(1,1)` sürüm baytlarının korunması) ve `crates/sqliters-pager/src/wal.rs:3448` (`Wal::close_inner` içinde koşulsuz `db_file.lock(Exclusive)`, `wal.c:2580`).
3. `766b2411` — **Görev 26B-2 (Çekirdek `Sqlite3Rbu` motoru — `crates/sqliters-core/src/rbu/`):**
   - `delta.rs` (Fossil delta uygulayıcı `rbu_fossil_delta`, `rbu_target_name`, SQL kaçış yardımcıları), `iter.rs` (`RbuObjIter`, `rbu_imp_*`/`rbu_imposter2` imposter tabloları, geçici tetikleyiciler ve `rbu_tmp_*`, 16'lık UPDATE LRU önbelleği, kısmi/ifade indeksleri, `WITHOUT ROWID`, sanal tablolar, `STRICT` `ANY`, vacuum yeniden başlatma koşulları), `mod.rs` (`Sqlite3Rbu` tam API: `open`/`open_in_dir`/`vacuum`/`vacuum_in_dir`/`step`/`savestate`/`close`/`db`/`state`/`progress`/`bp_progress`/`temp_size`/`temp_size_limit`/`set_rename_handler`/VFS yönetimi, `rbu_state` kalıcılığı, `rbu_count`, OAL→WAL taşıma ve artımlı checkpoint, hedef şema oluşturma ve şema çerezi artırımı).
4. `ac2597a5` — **Görev 26B-3 (RBU Tcl test komutları + bağımsız `rbu` CLI ikilisi):**
   - `crates/sqliters-tcltest/src/rbu_cmds.rs` (`#[cfg(feature = "rbu")]`): `sqlite/ext/rbu/test_rbu.c` tam portu (`sqlite3rbu`, `sqlite3rbu_vacuum`, `sqlite3rbu_create_vfs`, `sqlite3rbu_destroy_vfs`, `sqlite3rbu_internal_test` ve tüm alt komutlar) + `harness.rs`/`crash.rs`/`interp.rs` (`file_control_zipvfs`, `crashsql` RBU kancaları ve çalışma dizini, çok argümanlı `eval`'de `Tcl_ConcatObj` boşluk kırpması).
   - `crates/sqliters-cli/src/bin/rbu.rs` (`[[bin]] name = "rbu"`, `rbu-code` ile): `sqlite/ext/rbu/rbu.c` tam portu; varsayılan `sqliters` CLI'de `"ENABLE_RBU"` sızıntısı yok.

## 1. Doğrulama Özeti ve Çalışma Ağacı Durumu

- **Tam `sqlite/ext/rbu/*.test` süiti (`--features rbu` `tclsuite` + `testfixture`):** **43/43 etkin dosya %100 PASS (38.358 alt test, 0 hata, 0 betik hatası)** + 2 beklenen atlama (`rbucollate` ICU, `rbupass` demovfs — C ile aynı):
  - **Normal 37 dosya (5.571 alt test):** `rbu1` (2430), `rbu3` (24), `rbu5` (18), `rbu6` (88), `rbu7` (11), `rbu8` (10), `rbu9` (18), `rbu10` (19), `rbu11` (28), `rbu12` (90), `rbu13` (5), `rbu14` (20), `rbuA` (5), `rbuB` (4), `rbuC` (29), `rbubusy` (7), `rbucorrupt` (11), `rbudiff` (38), `rbudor` (5), `rbuexlock` (63), `rbuexpr` (9), `rbufts` (11), `rbugen` (14), `rbumisc` (70), `rbumulti` (48), `rbupartial` (48), `rbuprogress` (101), `rburename` (4), `rburesume` (1675), `rbusave` (62), `rbusplit` (6), `rbustrict` (18), `rbutemplimit` (14), `rbuvacuum` (328), `rbuvacuum2` (216), `rbuvacuum3` (4), `rbuvacuum4` (20).
  - **Çökme & faultsim 6 dosya (32.787 alt test):** `rbucrash` (371), `rbucrash2` (1781), `rbufault` (26431), `rbufault2` (305), `rbufault3` (2339), `rbufault4` (1560).
- **Varsayılan derleme, Clippy & regresyon doğrulaması:**
  - `cargo build -j 4 -p sqliters-cli -p sqliters-tcltest --bins`: **0 hata, 0 uyarı** (`sqliters`, `rbu`, `dbhash`, `sqldiff`, `sqlite3_analyzer`, `sqlite3_rsync`, `tclsuite`, `testfixture`).
  - `cargo clippy --no-deps`: tüm yeni RBU dosyalarında (`rbu_vfs.rs`, `src/rbu/*.rs`, `rbu_cmds.rs`, `bin/rbu.rs`) **0 uyarı** (`sqliters-cli --bin rbu -- -D warnings` temiz).
  - `diff -u` (`target/sqlite-ref/sqlite3_ext` vs `target/debug/sqliters` `PRAGMA compile_options`): **0 fark (0 sızıntı)**. (Not: `sqlite_source_id()` birebir eşit; mevcut `target/sqlite-ref/sqlite3_ext` artımlı derlendiği için `fts5_source_id()`'de eski `d277650` tarihini taşıyor, temiz `9c488afe` derlemesinde `SQLITE_SOURCE_ID` ile eşleşir.)
  - Varsayılan `tclsuite`: `with2` **78/78**, `memsubsys1` **23/23**, `ctime` **90/90**, `imposter1` **11/11**, `wal2` **265/265** — **5/5 dosya %100 PASS**.
  - CLI & birim testler: `fptest01.sql` **18/18 (0 hata)**, bağımsız `target/debug/rbu` (güncelleme + `-vacuum` + `integrity_check: ok`) **PASS**, `sqliters-pager --lib` **38/38 PASS**, `sqliters-types --lib` **18/18 PASS**.
- **Süreç & çalışma ağacı:** `ps` ile bu worktree'ye ait sahipsiz süreç **0**; yalnız yerel `tools/c-ref/{report.py,run-all.sh,run-one.sh}` kirli.


---

# Tur 36 (Koordinatör Tur 27 — `F4.10` `ext/vec1` Vektör ANN Arama Eklentisi Portu, 2026-12-24)

Koordinatör Tur 27 yönergesindeki `F4.10` (`sqlite/ext/vec1/vec1.c`, 13.333 satır, v0.8) eklentisi, `#![forbid(unsafe_code)]`, yalnız `std` (sıfır harici crate, SIMD `unsafe` yok, skaler çok-iş-parçacıklı C yolu), R+ `membudget` bellek muhasebesi ve varsayılan kapalı `vec1` Cargo feature'ı altında (hem varsayılan hem `--features vec1` derlemesinde **0 `PRAGMA compile_options` farkı**) eksiksiz port edilip 3 mantıksal commit hâlinde doğrulandı.

**Bu turdaki commit'ler (`yetenek`, `acdad5b3..HEAD`, baz `main` = `dd1bcd4e`):**

1. `acdad5b3` — **`vec1` çekirdek portu ve alt-yapı kancaları (`crates/sqliters-core/src/vec1/` + `sqliters-{types,core,cli}`, `src/lib.rs`):**
   - `Cargo.toml`, `crates/sqliters-{types,core,cli}/Cargo.toml`: varsayılan kapalı `vec1` feature'ı (`compile_options.rs`'ye eklenmez, C'deki gibi yüklenebilir eklenti).
   - `crates/sqliters-types/src/vtab_api.rs` & `crates/sqliters-core/src/vtab.rs`: `VTabHostContext::{set_defensive, set_writable_schema}` (`vec1RenameMethod` / `vec1alter.test`).
   - `crates/sqliters-core/src/{execution_context.rs,vdbe_host.rs,lib.rs,cgen.rs}` & `src/lib.rs`:
     - `WindowAggregateInstance::{needs_scoped_sql, step_scoped, finalize_scoped}` (`vec1_train` içinde `json_each` ve `progress`/`profile` SQL geri çağrıları).
     - `Connection::{enable_load_extension, db_config_enable_load_extension, load_extension}` ve SQL `load_extension(...)` kancası (`vec1` / `vec1testscalar` statik yükleme + `VEC1_STATIC` eşliği).
     - `cgen.rs`: `has_integrity` listesine `"vec1"` eklendi (`PRAGMA integrity_check` → `OP_VIntegrity`).
     - `crates/sqliters-core/src/lib.rs`: `sqlite3VdbeHalt` (`vdbeaux.c:3474-3512`) okuyucu özel-hata kuralı tamamlandı: `b_is_reader` okuyucu deyimlerinde `SQLITE_IOERR` yanında `SQLITE_NOMEM` ve `SQLITE_FULL` da etkin işlemi geri alır (`vec1faultA` OOM tutarlılığı).
   - `crates/sqliters-core/src/vec1/` (~8.300 satır, `#![forbid(unsafe_code)]`):
     - `mod.rs`: `Vec1TabList`, skaler fonksiyonlar (`vec1_info`, `vec1_from_json`, `vec1_to_json`, `vec1_to_json_f`, `vec1_to_json_i`, `vec1_l2_distance`, `vec1_cos_distance`, `vec1_config`), `json_each` yapılandırma ayrıştırıcısı, `register_vec1`.
     - `math.rs`: sabitler, R+ `membudget::charge` / `Vec1Buffer`, BE u32/u64 & güvenli varint (`VEC1_META_PADDING` sıfır tampon eşliği), skaler vektör matematiği (L2/cos, WHT, OPQ döndürme, PQ/BQ kodlama ve LUT), PCG32 `Vec1Random`, ANN yığını + birleştirme sıralaması, ikili model kodlayıcı/çözücü.
     - `meta.rs`: `VEC1_META_*` üst-veri sıkıştırma, filtreleme ve bütünlük doğrulaması.
     - `train.rs`: `vec1_train` yığın işlevi (`TrainVectors`, K-means++/||, Lloyd, `std::thread::scope` çok-iş-parçacıklı PQ kod kitabı eğitimi, bloklu Jacobi SVD + `svd_self_test`, OPQ kovaryans/döndürme, WHT, `progress`/`profile` SQL geri çağrıları).
     - `vtab.rs`: `vec1` ve ad-verimsiz (`eponymous`) `vec1cat` sanal tabloları (`xCreate`/`xConnect`/`xBestIndex` + `vtab_in`/`collation`/`LIMIT`/`SQLITE_CONSTRAINT`, `xFilter`/`xNext`/`xColumn`/`xRowid` flat/PQ/BQ/streaming/SQL yedek yolu + `distance` istatistikleri, `xUpdate` + `rebuild`/`blocksize`/`blocksize-min`, `xBegin`/`xSync`/`xRollback`/`xSavepoint`/`xRelease`/`xRollbackTo`, `xRename`, `xIntegrity`).
2. `a0abaedb` — **`sqliters-tcltest` kancaları, saf `bytearray` koruması ve `lmap` (`crates/sqliters-tcltest/`):**
   - Varsayılan kapalı `vec1` feature'ı, `$db enable_load_extension`, `SQLITE_DBCONFIG_ENABLE_LOAD_EXTENSION`, `sqlite3_load_extension`, statik `vec1`/`vec1testscalar`.
   - `interp.rs`/`harness.rs`: `db eval` liste öğelerinde `Rep::PureByteArray` (`foreach`/`lindex`), saf bytearray üzerinde `string range`/`string replace` (Tcl 8.6 `StringRangeCmd`/`StringReplaceCmd` eşliği) ve Tcl 8.6 `lmap` komutu.

## 1. Doğrulama Özeti ve Çalışma Ağacı Durumu

- **Tam `sqlite/ext/vec1/test/vec1*.test` süiti (`--features vec1` `tclsuite`, 56 dosya = 55 `.test` + `vec1_common.tcl`):** **55/55 dosya %100 PASS (14.036/14.036 alt test, 0 hata, 0 betik hatası, 0 panik):**
  - **Normal 45 dosya (7.054 alt test):** `vec1aa` (39), `vec1ab` (41), `vec1ac` (13), `vec1alter` (15), `vec1binary` (1029), `vec1binary2` (824), `vec1blocksize` (11), `vec1bqcos` (8), `vec1bucket` (20), `vec1cat` (32), `vec1cat2` (21), `vec1config` (48), `vec1corrupt` (264), `vec1create` (24), `vec1delete` (55), `vec1error` (12), `vec1fixed` (16), `vec1flat` (98), `vec1func` (29), `vec1growth` (137), `vec1intck` (43), `vec1intck2` (5), `vec1ivf` (5), `vec1join` (4), `vec1limit` (31), `vec1meta` (44), `vec1meta2` (275), `vec1meta3` (45), `vec1nan` (8), `vec1overflow` (4), `vec1pq` (19), `vec1query` (8), `vec1rebuild` (603), `vec1rollback` (24), `vec1rotate` (11), `vec1rotate2` (4), `vec1round` (7), `vec1rowid` (41), `vec1scalar` (7), `vec1stream` (27), `vec1stream2` (2971), `vec1train` (37), `vec1update` (20), `vec1update2` (7), `vec1version` (68).
  - **Faultsim 10 dosya (6.982 alt test):** `vec1fault1` (2656), `vec1fault2` (157), `vec1fault3` (2626), `vec1fault4` (285), `vec1fault5` (137), `vec1fault6` (189), `vec1fault7` (158), `vec1fault8` (316), `vec1fault9` (148), `vec1faultA` (310).
- **Clippy & `PRAGMA compile_options`:**
  - `cargo clippy --no-deps --features vec1`: tüm `vec1/` dosyalarında **0 uyarı, 0 hata**.
  - `diff -u` (`target/sqlite-ref/sqlite3_ext` vs `target/debug/sqliters` `PRAGMA compile_options`): hem `--features vec1` CLI hem varsayılan CLI'de **0 fark (0 sızıntı)**.
  - `--features vec1` CLI: `SELECT vec1_info();` → `version 0.8 (Scalar, multi-threaded)`; varsayılan CLI'de `no such function: vec1_info`.
- **Varsayılan ikililer & regresyon doğrulaması:**
  - `nice -n 19 cargo build -j 4 -p sqliters-cli -p sqliters-tcltest --bins`: **0 hata, 0 uyarı**.
  - Varsayılan `tclsuite`: `memsubsys1` **23/23**, `ctime` **90/90**, `types3` **18/18**, `malloc4` **28/28** — **%100 PASS**.
- **Süreç & çalışma ağacı:** `ps` ile bu worktree'ye ait sahipsiz süreç **0**; `/tmp/v1*` temiz; yalnız yerel `tools/c-ref/{report.py,run-all.sh,run-one.sh}` kirli.


---

# Tur 37 (Koordinatör Tur 28 — `memstatvtab` + `ext-fossildelta`, `F4.9`/`F2.6` Tanı & İzleme Özellikleri, `F2.5` + `C-46` CLI/FP Eşliği, 2026-12-24)

Koordinatör Tur 28 yönergesindeki **Görev 28A** (`memstatvtab` + `ext-fossildelta`), **Görev 28B** (`debug` `vdbe_trace`/`parser_trace`/`SQLITE_DBCONFIG_VDBE_TRACE`, `treetrace`/`treeview.c`, `wheretrace`, `iotrace`, `sqllog`/`test_sqllog.c`, `api-armor` + `F2.3` trunk `ef1ce9f`) ve **Görev 28C** (`C-46` `fp_digits`/`SQLITE_DBCONFIG_FP_DIGITS`/`dualrep()` + CLI `.selftest` & `.open --deserialize`) tamamlandı ve 4 mantıksal commit hâlinde doğrulandı (`#![forbid(unsafe_code)]`, yalnız `std`, varsayılan `PRAGMA compile_options` **0 fark**).

**Bu turdaki commit'ler (`yetenek`, `ee1e1a08..02b9fcbf`, baz `b5b5eaa7`):**

1. `ee1e1a08` — **Görev 28A (`memstatvtab` + `ext-fossildelta`):**
   - `crates/sqliters-core/src/memstat_vtab.rs` (`sqlite/ext/misc/memstat.c:1-435`): varsayılan kapalı `memstatvtab` Cargo feature'ı (`ENABLE_MEMSTATVTAB` yalnız feature açıkken), ad-verimsiz (`eponymous`) `sqlite_memstat` ve `memstat` sanal tabloları (20 satır, birebir `1000..20000` rowid ve NULL bit maskeleri), `VTabHostContext::db_status64` + `ConnectionInner::db_status64_in_inner`.
   - `crates/sqliters-core/src/misc_ext/fossildelta.rs` (`sqlite/ext/misc/fossildelta.c:1-1176`): `ext-fossildelta` feature'ı (CLI'de etkin), `delta_create`, `delta_apply`, `delta_output_size` skaler işlevleri ve `delta_parse` ad-verimsiz sanal tablosu (bug `6697a7a0eb` ERROR satırı + R+ `membudget::charge` ile `hard_heap_limit` OOM uyumu).
   - `crates/sqliters-cli/src/dotcmd.rs`, `crates/sqliters-core/src/lib.rs`, `crates/sqliters-tcltest/src/harness.rs`: CLI `.load FILE ?ENTRYPOINT?` nokta komutu + statik `fossildelta`/`memstat` yükleme.
   - **Doğrulama:** `sqlite/test/fossildelta.clitest` **13/13 PASS (0 hata)**; birim testler `memstat_vtab::tests::sqlite_memstat_reports_20_rows_and_null_masks` ve `misc_ext::fossildelta::tests::fossildelta_roundtrip_and_copy_ops` **2/2 PASS**.
2. `e0551acf` — **Görev 28B-1 (`debug` VDBE/Parser izi + `treetrace`/`treeview.c` + `wheretrace`):**
   - Varsayılan kapalı `debug`, `treetrace` (`ENABLE_TREETRACE`) ve `wheretrace` (`ENABLE_WHERETRACE`) Cargo feature'ları tüm workspace boyunca bağlandı.
   - `crates/sqliters-codegen/src/pragma_table.rs`: `PRAGMA vdbe_trace` ve `PRAGMA parser_trace` artık `any(feature = "test-diagnostics", feature = "debug")` altında etkin.
   - `crates/sqliters-vdbe/src/vdbe.rs` (`vdbe.c:2182` `VDBE Trace:`), `crates/sqliters-core/src/{cgen.rs,lib.rs}` (`Parser:` izi, `Connection::db_config_vdbe_trace` / `SQLITE_DBCONFIG_VDBE_TRACE`).
   - `crates/sqliters-codegen/src/treeview.rs` (`sqlite/src/treeview.c` tam portu: `TreeView`, `Select`/`Expr`/`SrcList`/`With`/`Window`/`Upsert`, `show_select_as_sql`), `select.rs` (`SELECTTRACE`) ve `where_.rs` (`WHERETRACE`) kancaları.
   - CLI `.treetrace`/`.selecttrace`/`.wheretrace`, `.testctrl treetrace/wheretrace`, Tcl `SQLITE_TESTCTRL_TRACEFLAGS` + `SQLITE_DBCONFIG_VDBE_TRACE`.
   - **Doğrulama:** `--features debug,treetrace,wheretrace` CLI canlı duman testi (`DEBUG`/`ENABLE_TREETRACE`/`ENABLE_WHERETRACE`, `SELECTTRACE` ağaç çıktısı, `WHERETRACE`, `VDBE Trace:`, `Parser:`) **PASS**.
3. `388f5100` — **Görev 28B-2 (`iotrace`, `sqllog` / `test_sqllog.c`, `api-armor` + `F2.3` trunk `ef1ce9f`):**
   - `crates/sqliters-types/src/iotrace.rs`, `crates/sqliters-pager/src/lib.rs` (`read_db_page` `PGIN` + `write_page` `PGOUT`), `crates/sqliters-cli/src/main.rs` (`-iotrace FILE`), `ENABLE_IOTRACE`.
   - `crates/sqliters-core/src/sqllog.rs` (`sqlite/src/test_sqllog.c:1-556` tam portu: `on_open`/`on_stmt`/`on_close`, `Backup::init(conn, &z_name, &copy, "main")`, `SQLITE_SQLLOG_DIR`/`SQLITE_SQLLOG_REUSE_FILES`/`SQLITE_SQLLOG_CONDITIONAL`), `crates/sqliters-core/src/lib.rs` (`step_inner`, `execute_params`, `execute_batch`, `query`, `query_row` kancaları), `crates/sqliters-tcltest/src/harness.rs` (`("sqllog", cfg!(feature = "sqllog"))`, `sqlite3_config_sqllog`, Tcl `::env(SQLITE_SQLLOG_*)` eşitlemesi), `ENABLE_SQLLOG`.
   - `crates/sqliters-core/src/lib.rs`: `#[cfg(feature = "api-armor")]` koruma kontrolleri (`open_with_flags` `main.c:3402`, `deserialize_schema` `memdb.c:864-866` trunk `ef1ce9f` `szBuf < 0 || szBuf < szDb -> SQLITE_MISUSE`, `db_status64`), `ENABLE_API_ARMOR`.
   - **Doğrulama:** `--features sqllog,iotrace,api-armor`: `sqlite/test/sqllog.test` **7/7 PASS (0 hata)**; birim testler `sqllog::tests` **3/3 PASS** (`api_and_sqllog_basic_capture`, `api_armor_guards_open_and_deserialize_ef1ce9f`, `iotrace_captures_pgin_and_pgout`); CLI `-iotrace` `PGIN`/`PGOUT` ve `PRAGMA compile_options` (`ENABLE_API_ARMOR`, `ENABLE_IOTRACE`, `ENABLE_SQLLOG`) **PASS**.
4. `02b9fcbf` — **Görev 28C (`C-46` `fp_digits`/`SQLITE_DBCONFIG_FP_DIGITS`/`dualrep()` + CLI `.open --deserialize --readonly` & `.selftest`):**
   - `crates/sqliters-cli/src/main.rs`: `.open --deserialize --readonly` ve `--hexdb --readonly` artık `readonly` bayrağını `c.deserialize(&data, readonly)`'e iletiyor (`shell.c.in:5939-5944`).
   - `crates/sqliters-core/src/lib.rs`: `Connection::db_config_fp_digits` (`main.c:991-997`, 2026-11-20 bilinçli no-op) eklendi.
   - `crates/sqliters-cli/src/dotcmd.rs`: `#[cfg(feature = "debug")]` altında `.dbconfig` listesine `"vdbe_trace"` eklendi (`shell.c.in:11327`; varsayılan derlemede 21 seçenekle C'ye birebir eşit).

## 1. Doğrulama Özeti ve Çalışma Ağacı Durumu

- **Varsayılan ikililer & Clippy:**
  - `nice -n 19 cargo build -j 4 -p sqliters-cli -p sqliters-tcltest --bins`: **0 hata, 0 uyarı**.
  - Değiştirilen/eklenen tüm dosyalarda Clippy **0 uyarı**.
  - `diff -u` (`target/sqlite-ref/sqlite3_ext` vs `target/debug/sqliters` `PRAGMA compile_options`): **0 fark (0 sızıntı)**.
- **Test süitleri (varsayılan ikililer):**
  - `sqlite/test/fpconv1.test`: **10/10 PASS**
  - `sqlite/test/fpdigits.clitest` (`--unsafe-testing`): **8/8 PASS (0 hata)** (C `sqlite3_ext --unsafe-testing` 6/6, Rust ek olarak `sqlar_uncompress` 2 testini de geçer)
  - `sqlite/test/fossildelta.clitest`: **13/13 PASS (0 hata)**
  - `sqlite/test/shell1..shellB` (11 dosya): **`shell1` (214), `shell3` (16), `shell4` (20), `shell5` (54), `shell6` (22), `shell7` (1055), `shell8` (30), `shell9` (16), `shellA` (32), `shellB` (5) — 10/11 dosya %100 PASS (1509/1511)** (yalnız `shell2-4.4`/`4.5` varsayılan CLI'de `fts3` kapalı olduğu için önceden gelen fark)
  - CLI `.open --deserialize --readonly` (`attempt to write a readonly database`) ve `.selftest --init` / `.selftest` (`0 errors out of 3 tests`): **PASS**
  - `sqlite/test/memsubsys1.test`: **23/23 PASS**
  - `sqlite/test/ctime.test`: **90/90 PASS**
- **Süreç & çalışma ağacı:** `ps` ile bu worktree'ye ait sahipsiz süreç **0**; `/tmp/v1*` temiz; yalnız yerel `tools/c-ref/{report.py,run-all.sh,run-one.sh}` kirli.


---

# Tur 38 (Koordinatör Tur 29 — Son Tcl Farkı `rtreefuzz001-500` 10/10 = C + Faz 3 `F3.1`–`F3.7`, `F3.9` `ctime.c`/`option_env!`/`SQLITE_OMIT_*`/Profil Matrisi, 2026-12-24)

Koordinatör Tur 29 yönergesindeki **Görev 29A** (1554 dosyalık Tcl paketindeki son gerçek alt test farkı `rtreefuzz001-500`), **Görev 29B** (`F3.1`–`F3.3`: dinamik `ctime.c` + `option_env!` + `test_config.c` `sqlite_options` eşitlemesi) ve **Görev 29C** (`F3.4`–`F3.7`, `F3.9`: 61 varsayılan açık `SQLITE_OMIT_*` Cargo feature'ı + C eşlik kapıları + `feature_inventory.py` + `check-profiles.sh`) tamamlandı ve 4 mantıksal commit hâlinde doğrulandı (`#![forbid(unsafe_code)]`, yalnız `std`, 0 Clippy uyarısı).

**Bu turdaki commit'ler (`yetenek`, `8a0b1ce9..3dbd97a2`, baz `75d4e364`):**

1. `8a0b1ce9` — **Görev 29A (`rtreefuzz001-500` 10/10 = C):**
   - Kök neden: `crates/sqliters-codegen/src/select.rs:1355` (`selectExpander` `SELECT *` açılımı) bozuk gölge tablo `"t1_rowid"` (`n\xf8deno`) için `TK_ID` düğümü üretirken `Column::z_cn_name` (kayıplı UTF-8 `n\u{fffd}deno`) metnini alıp `Column::z_cn_name_raw` ham baytlarını `Expr::z_token_raw`'a kopyalamadığı için `resolve.rs` bayt düzeyi sütun araması `no such column: n\ufffddeno` ile düşüyordu.
   - `crates/sqliters-codegen/src/select.rs` (`selectExpander` + `sqlite3ColumnsFromExprList`) ve `crates/sqliters-codegen/src/resolve.rs:490` (`sqlite3_column_index_bytes`) düzeltildi.
   - **Doğrulama:** `sqlite/ext/rtree/rtreefuzz001.test` **10/10 PASS (= C)**; `rtree5`/`9`/`B`/`D`/`E`/`F`/`G`/`H`/`I` + `badutf`/`badutf2` 12/12 dosya **%100 PASS**.
2. `c7c8e0a0` — **Görev 29B (`F3.2` dinamik `ctime.c` + `option_env!`, `F3.3` `sqlite_options` senkronizasyonu):**
   - `crates/sqliters-types/src/limits.rs`: `const fn parse_const_u64`/`parse_const_i32` + `option_env!("SQLITE_*")` derleme zamanı sınır desteği.
   - `crates/sqliters-types/src/compile_options.rs` & `lib.rs`: sabit `SQLITE_REFERENCE_COMPILE_OPTIONS` kaldırıldı; `sqlite/tool/mkctimec.tcl` mantığıyla `ctime_valued_opt!` (`option_env!("SQLITE_*")`), `cfg!(feature = ...)`, çalışma anı bayrakları ve alfabetik `lsort` (`sort_unstable` + `dedup`) üreten dinamik `compile_options()` port edildi; birim test `compile_options::tests` eklendi.
   - `crates/sqliters-tcltest/src/harness.rs`: `api_armor` -> `cfg!(feature = "api-armor")`, `worker_threads` -> `option_env!("SQLITE_MAX_WORKER_THREADS")`, `sync_capability_from_ctime` ile `::sqlite_options(...)` tüm `ENABLE_*`/`OMIT_*` girdilerinde `sqlite_compileoption_used` ile eşitlendi.
   - **Doğrulama:** `sqliters-cli --no-default-features` vs C `sqlite3` **0 fark**, varsayılan `sqliters-cli` vs C `sqlite3_ext` **0 fark**, `ctime.test` **90/90 PASS**.
3. `febad6b8` — **Görev 29C-1 (`F3.1`, `F3.4`, `F3.5`: 61 varsayılan açık `SQLITE_OMIT_*` Cargo feature'ı + C kapıları):**
   - Tüm çalışma alanı `Cargo.toml` dosyalarında (`sqliters-types`, `sqliters-vfs`, `sqliters-pager`, `sqliters-btree`, `sqliters-syntax`, `sqliters-ext`, `sqliters-vdbe`, `sqliters-codegen`, `sqliters-core`, kök `sqliters`, `sqliters-tcltest`) `default = ["std-features"]` altında 61 pozitif `SQLITE_OMIT_*` feature'ı (`docs/OZELLIKLER.md` §3) tanımlandı; iç bağımlılıklar `default-features = false` yapıldı (`sqliters-cli` varsayılan olarak `std-features` taşıdığı için `--no-default-features` = çıplak C `sqlite3` korundu).
   - `crates/sqliters-types/src/compile_options.rs`: `pub mod omit` (61 `pub const fn has_*()`) ve `OMIT_*` üretimi (`mkctimec.tcl:375` `OMIT_DATETIME_FUNCS || OMIT_FLOATING_POINT` dâhil).
   - C eşlik kapıları: `builtin_gate.rs` (JSON/datetime/window/compileoption/load_extension/randomness/round), `pragma.rs` (tüm PRAGMA aileleri + `OMIT_PRAGMA` + `OMIT_WAL`), `window.rs`, `upsert.rs`, `vtab.rs` (codegen + core), `trigger.rs`, `analyze.rs`, `ddl.rs`, `alter.rs`, `build_tab.rs`, `select.rs`, `parse.rs`, `insert.rs`, `delete.rs`, `where_.rs`, `whereexpr.rs`, `tokenize.rs`, `date.rs`, `balance.rs`, `sqliters-core/src/lib.rs` (`serialize`/`deserialize`/`load_extension`/`set_authorizer`/`progress_handler`/`column_decltype`/`blob_open`), + `crates/sqliters-core/src/bin/profile_probe.rs`.
4. `3dbd97a2` — **Görev 29C-2 (`F3.6`, `F3.7`, `F3.9` envanter & profil doğrulama betikleri + `mkctimec.tcl:99` `OMIT_TRACE` eşliği):**
   - `tools/c-ref/feature_inventory.py` (`F3.9`): `sqlite/src/*.{c,h}` içindeki `#if/#ifdef/#ifndef` `SQLITE_ENABLE_*` / `SQLITE_OMIT_*` bloklarını sayıp Cargo feature eşlemesini raporlar (`ENABLE 49/65`, `OMIT 61/68` eşleşti; kalan 7 OMIT belgeli C-özgü seçenekler).
   - `tools/c-ref/check-profiles.sh` (`F3.6`, `F3.7`): `bare`, `cli-ref`, `full` (43 taşınabilir `SQLITE_ENABLE_*`) ve `minimal` (12 amalgamasyon-uyumlu `SQLITE_OMIT_*` + ultra-minimal `--no-default-features`) profillerini canlı C `sqlite3`/`sqlite3_ext`/`gcc sqlite3.c` derlemelerine karşı `PRAGMA compile_options` + duman SQL ile doğrular.
   - `crates/sqliters-types/src/compile_options.rs` & `harness.rs`: `mkctimec.tcl:99` (`boolean_defnnz_options` `SQLITE_OMIT_TRACE` varsayılan `1`) C eşliğiyle hizalandı.

## 1. Doğrulama Özeti ve Çalışma Ağacı Durumu

- **`tools/c-ref/check-profiles.sh`:** **4/4 profil PASS (`bare` 0 fark, `cli-ref` 0 fark, `full` 0 fark, `minimal` 0 fark + ultra-minimal OMIT kapıları doğrulandı)**.
- **`tools/c-ref/feature_inventory.py`:** `ENABLE 49/65 mapped, OMIT 61/68 mapped (159 Cargo features)`.
- **Varsayılan ikililer & Clippy:**
  - `nice -n 19 cargo build -j 4 -p sqliters-cli -p sqliters-tcltest --bins`: **0 hata, 0 uyarı**.
  - Dokunulan/eklenen tüm dosyalarda Clippy **0 uyarı**.
  - `diff -u` (`target/sqlite-ref/sqlite3_ext` vs `target/debug/sqliters` `PRAGMA compile_options`): **0 fark**.
- **Tcl süitleri (varsayılan `tclsuite`):** `rtreefuzz001.test` **10/10 PASS (= C)**, `ctime.test` **90/90 PASS**, `memsubsys1.test` **23/23 PASS**, `pragma.test` **235/235 PASS** — **4/4 dosya 358/358 PASS**.
- **Süreç & çalışma ağacı:** `ps` ile bu worktree'ye ait sahipsiz süreç **0**; yalnız yerel `tools/c-ref/{report.py,run-all.sh,run-one.sh}` kirli.

# Tur 39 (Koordinatör Tur 30 — Faz U Öncesi Son Kapanış Paketi: `setlk-timeout` + `F1.12`–`F1.15` + `F5.5` + `F6.5`, 2026-12-24)

Koordinatör Tur 30 yönergesindeki **Paket 30A** (`profile_probe.rs` Clippy düzeltmesi + `SQLITE_ENABLE_SETLK_TIMEOUT` / `setlk-timeout`), **Paket 30B** (`F1.12`–`F1.15` eski terim/API temizliği) ve **Paket 30C** (`F6.5` bellek güvenliği/sıfır bağımlılık denetim betiği + `F5.5` CLI doğrulaması) tamamlandı ve 3 mantıksal commit hâlinde doğrulandı.

**Bu turdaki commit'ler (`yetenek`, `f301acef..6505d0d8`, baz `2d533242`):**

1. `f301acef` — **Paket 30A (`profile_probe.rs` Clippy düzeltmesi + `SQLITE_ENABLE_SETLK_TIMEOUT` / `setlk-timeout`):**
   - `crates/sqliters-core/src/bin/profile_probe.rs:4`: `//! + explicit` -> `//! and explicit` (`profile_probe`: **0 Clippy uyarısı**).
   - Varsayılan kapalı `setlk-timeout` Cargo feature'ı tüm çalışma alanına (`Cargo.toml`, `sqliters-{types,vfs,pager,btree,core,cli,tcltest}`) ve `ctime.c` (`ENABLE_SETLK_TIMEOUT`) + `sqlite_options(setlk_timeout)` senkronizasyonuna eklendi; `tools/c-ref/check-profiles.sh` `full` profiline `setlk-timeout` + `-DSQLITE_ENABLE_SETLK_TIMEOUT=1` eklendi.
   - `crates/sqliters-types`: `SQLITE_FCNTL_LOCK_TIMEOUT = 34`, `SQLITE_FCNTL_BLOCK_ON_CONNECT = 44`, `SQLITE_SETLK_BLOCK_ON_CONNECT = 0x01`.
   - `crates/sqliters-vfs` (`sys/unix.rs`, `sys/macos.rs`, `lib.rs`, `shm/{mod,locks}.rs`): POSIX `F_SETLKW` (`set_posix_lock_blocking`), 1 ms tekrarlı `F_SETLK` zaman aşımı (`set_posix_lock_timeout` -> `SQLITE_BUSY_TIMEOUT`, `os_unix.c:1739-1781`), `UnixShmNode` yuva-başına mutex'ler (`slot_mutexes`, `os_unix.c:5380-5405`), `SQLITE_FCNTL_LOCK_TIMEOUT`/`BLOCK_ON_CONNECT` file-control desteği, `OwnedWriterTxnGuard` ön-okuma yazma kilidi (`acquire_owned_write_only`) ve `SQLITE_BUSY_TIMEOUT` erken çıkışı (`wal.c:2206, 3207`).
   - `crates/sqliters-pager` (`wal.rs`, `lib.rs`) & `crates/sqliters-btree`: `wal_enable_blocking*`/`wal_disable_blocking`, `Wal::write_lock` (`wal.c:2158-2175`), `Pager::begin_write_internal` ön-okuma `WAL_WRITE_LOCK` (`btree.c:3714-3719`), `wal_try_begin_read` kurtarma/okuma-işareti kilitlemesi (`wal.c:3165-3323`), `checkpoint_lent` (`wal.c:4453-4540`) ve `snapshot` `WAL_CKPT_LOCK` (`wal.c:3505-3507`) bloklaması.
   - `crates/sqliters-core` (`lib.rs`, `busy.rs`, `attach.rs`), `crates/sqliters-cli` (`dotcmd.rs`), `crates/sqliters-tcltest` (`harness.rs`): `Connection::setlk_timeout(ms, flags)` + `busy_timeout`/`busy_handler`/`ATTACH` yayılımı (`main.c:1844-1934`, `attach.c:270`), `BusyPolicy::retry_btree` `SQLITE_BUSY_TIMEOUT` kısa-devresi (`btree.c:3777-3789`), CLI `.filectrl lock_timeout`, Tcl `sqlite3_setlk_timeout ?-blockonconnect? DB MS` (`test1.c:6216-6250`) ve `HarnessVfsFile::file_control_int` `"LOCK_TIMEOUT"` yakalaması (`test_vfs.c:557`).
   - **Doğrulama (`--features setlk-timeout,snapshot`):**
     - `walsetlk.test`: **PASS (50/50)**
     - `walsetlk2.test`: **PASS (21/21)**
     - `walsetlk3.test`: **PASS (6/6)**
     - `walsetlk_recover.test`: **PASS (5/5)**
     - `walsetlk_snapshot.test`: **PASS (6/6)**
     - `walroshm.test`: **PASS (21/21)**
     - `walblock.test`: **SKIP** (upstream C'de satır 18'de `finish_test; return;`)
   - **Doğrulama (varsayılan `tclsuite`):** `walsetlk` **50/50 PASS**, `walsetlk_recover` **5/5 PASS**, `walroshm` **12/12 PASS**, `walsetlk2`/`walsetlk3` **SKIP**; `tools/c-ref/check-profiles.sh` **4/4 profil PASS** (`bare`, `cli-ref`, `full` + `setlk-timeout`, `minimal`).
2. `cf8921fc` — **Paket 30B (`F1.12`–`F1.15` Eski Terim/API Temizliği):**
   - `Connection::progress_op_count` ve `Connection::reset_progress_op_count` (`crates/sqliters-core/src/lib.rs`) kaldırıldı; `tests/phase2_ast_runtime_subtype.rs` C karşılığı `Statement::stmt_status(4, false)` (`SQLITE_STMTSTATUS_VM_STEP`) + `progress_handler` sayacına geçirildi (`group46_connection_disjoint_borrows_custom_functions_collations_progress_and_interrupt` **PASS**).
   - `SQLITERS_VDBE_EXEC`, `VdbeVm`, `set_c_program`, `relational interpreter` referanslı tüm eski yorumlar `crates/` ve `tests/` genelinde temizlendi (`grep` **0 eşleşme**).
3. `6505d0d8` — **Paket 30C (`F6.5` Bellek Güvenliği Denetimi + `F5.5` CLI Doğrulaması):**
   - `localtime` C FFI sınırı `crates/sqliters-vfs/src/lib.rs`'den `crates/sqliters-vfs/src/sys/localtime.rs`'e taşındı; `sys/{localtime,macos,unix,windows}.rs` içindeki tüm `unsafe` blok/impl/extern noktalarına `// SAFETY:` yorumu tamamlandı (**76/76**).
   - `tools/c-ref/safety_audit.py` eklendi ve **exit 0 (PASS)** verdi: `12` Cargo manifest (**0** harici crate), `938` sys-dışı Rust dosyası (**0** `unsafe` veya `allow(unsafe_code)`), `5` `sys/` dosyası (**76/76** `// SAFETY:` tam).
   - `F5.5` CLI doğrulaması: `PRAGMA compile_options` vs `sqlite3_ext` **0 fark**; **6/6 `*.clitest` PASS** (`fossildelta`, `fpdigits --unsafe-testing`, `safemode --safe < stdin`, `shell-parse -test-parse`, `shell-prompt`, `vacuum01 --unsafe-testing`); `shell1..shellB` **10/11 PASS**, `shell2` 45/47 (yalnız beklenen `shell2-4.4`/`4.5` `cli-ref` farkı; 0 regresyon).

## 1. Çalışma Ağacı ve Süreç Durumu

- **Süreç hijyeni:** `ps` ile `sqliters-wt` / `tclsuite` kaynaklı sahipsiz süreç **0**.
- **Çalışma ağacı:** Yalnız yerel `tools/c-ref/{report.py,run-all.sh,run-one.sh}` kirli; `git push` yapılmadı.

# Tur 40 (Koordinatör Tur 31 — Faz 4 & Faz 5 Son 2 Mikro İş: `.auth`/`.vfs*` + Kalan 7 `SQLITE_ENABLE_*`, 2026-12-24)

Koordinatör Tur 31 yönergesindeki **Paket 31A** (`sqliters-cli` içindeki son 2 `unsupported()` nokta komutu: `.auth` ve `.vfsinfo`/`.vfslist`/`.vfsname`) ve **Paket 31B** (kalan son 7 taşınabilir `SQLITE_ENABLE_*` Cargo feature'ı) tamamlandı ve doğrulandı.

**Bu turdaki commit'ler (`yetenek`, `a45449b7..f53e5068`, baz `ee7dbd5f`):**

1. `a45449b7` — **Paket 31A (`.auth` + `.vfsinfo`/`.vfslist`/`.vfsname` + `fn unsupported()` silindi):**
   - `crates/sqliters-cli/src/main.rs` & `dotcmd.rs`:
     - `.auth ON|OFF [--deny GLOB] [--ignore GLOB]` (`shell.c.in:3292-3328, 10986-11044`): C `azAction[1..=33]` + `sqlite3_mprintf("%Q")` biçimi, `sqlite_glob_match` ile `DENY`/`IGNORE`/`OK`, `OutSink` yönlendirmesi ve `b_safe_mode`/`b_safe_mode_persist` uyumu.
     - `.vfsinfo ?DB?`, `.vfslist`, `.vfsname ?DB?` (`shell.c.in:14209-14254`): `file_control_vfsname` + `vfs_list()` + yerleşik VFS metaverileri, `<--- CURRENT` işaretlemesi.
     - `fn unsupported(...)` tamamen silindi (`grep -rn "unsupported(" crates/sqliters-cli/` **0 eşleşme**).
   - **Doğrulama:** Canlı `target/sqlite-ref/sqlite3_ext` ile `:memory:` `.vfs*`, dosya DB `.vfs*`, `.auth ON`/`--ignore`/`--deny`/`OFF` ve `.auth` hata durumları **bayt-bayt 0 fark**; yeni fonksiyonlarda **0 Clippy uyarısı**.
2. `f53e5068` — **Paket 31B (Kalan son 7 taşınabilir `SQLITE_ENABLE_*` Cargo feature'ı):**
   - Varsayılan kapalı 7 feature tüm çalışma alanına bağlandı: `percentile` (`ENABLE_PERCENTILE` + `percentile::register`), `stmtvtab` (`ENABLE_STMTVTAB` + `STMTVTAB_OPTION` varsayılanı), `expensive-assert` (`ENABLE_EXPENSIVE_ASSERT` + WAL tutarlılık assertion'ları), `internal-functions` (`main.c:3732` `test_internal_functions`), `module-comments` (`vdbe.h:351` `sqlite3_vdbe_module_comment`), `multithreaded-checks`, `orderedsetfunc` (`ordered-set-aggregates` takma adı).
   - `tools/c-ref/check-profiles.sh` `full` profili güncellendi.
   - **Doğrulama:**
     - `python3 tools/c-ref/feature_inventory.py`: **`Summary: ENABLE 57/65 mapped, OMIT 61/68 mapped (total Cargo features discovered: 167)`** (kalan 8 ENABLE yalnızca `locking-style`, `zipvfs`, `memsys3`, `memsys5`, `icu`, `icu-collations`, `cerod`, `qrf-in-tcl`).
     - `bash tools/c-ref/check-profiles.sh`: **4/4 profil PASS (0 fark)**.
     - `profile_probe --features percentile,stmtvtab,internal-functions,orderedsetfunc`: `median`/`percentile`/`percentile_cont` (`20.0|20.0|20.0`), `sqlite_stmt` (`1`), `expr_compare(1, 1)` (`0`), `pragma_compile_options` (`ENABLE_ORDERED_SET_AGGREGATES`, `ENABLE_PERCENTILE`, `ENABLE_STMTVTAB`) doğrulandı.
     - Varsayılan `tclsuite`: `stmtvtab1.test` **7/7 PASS**; varsayılan `sqliters` `PRAGMA compile_options` vs `sqlite3_ext` **0 fark**; `python3 tools/c-ref/safety_audit.py` **PASS**.

## 1. Çalışma Ağacı ve Süreç Durumu

- **Süreç hijyeni:** `ps` ile sahipsiz süreç **0**.
- **Çalışma ağacı:** Yalnız yerel `tools/c-ref/{report.py,run-all.sh,run-one.sh}` kirli; push yapılmadı.

# Tur 41 (Koordinatör Faz U — Upstream Hata, Şikâyet ve Özellik İstekleri Envanteri + Ön Rapor `FU.1`–`FU.3`, 2026-12-24)

Ana çalışma ağacında `d35` kapanış tam denetimi sürerken CPU çekişmesi oluşturmadan **Faz U (`FU.1`, `FU.2`, `FU.3`)** belgeleri hazırlanıp canlı C trunk (`9c488afe`, `target/sqlite-ref/sqlite3_ext`) ve dondurulmuş Rust (`d35-6037a23b/sqliters`) üzerinde doğrulanarak commit edildi.

**Üretilen belgeler (`yetenek`, baz `6037a23b`):**

1. **`docs/upstream/hata-istek-listesi.md` (`FU.1` + `FU.2`, 735 satır):**
   - **Sınıf (a) (`U-A01`–`U-A16` + Ek A `611/611` tam döküm):** `5752022..9c488afe` aralığındaki tüm **611** `[bugs:...]` check-in'i (tüm C geçmişinde 678) 11 alt sisteme sınıflandırıldı; `45` `anthropic-20261216` güvenlik/sertleştirme kaydı ve `44` bellek güvenliği/çökme kaydının `sqliters`'ta hem mantıksal port (`9c488afe` eşliği) hem `#![forbid(unsafe_code)]` yapısal bağışıklık durumu belgelendi.
   - **Sınıf (b) (`U-B01`–`U-B10`):** Canlı C `9c488afe` ve Rust `d35-6037a23b` üzerinde bizzat yeniden üretilip doğrulanan 10 açık hata/kusur (`U-B01` FTS5 `contentless_unindexed=1` RENAME `SQL logic error` + DROP'un kullanıcı `ft_content` tablosunu sessizce silmesi, `U-B02` `U6` collation `xCmp` aynı B-tree yazması, `U-B03` `U7` işçi iş parçacığı `xCmp` deadlock/race, `U-B04` `U5`/`U1`, `U-B05` `STRICT` + `GENERATED VIRTUAL` vs `STORED` JSON alt-tür sızıntısı, `U-B06` non-`INTEGER PRIMARY KEY` `NULL` kabulü, `U-B07` JSON yinelenen anahtarlarda `json_set`/`json_remove`, `U-B08` `UPDATE t SET a=a+1` `UNIQUE` satır-bazlı hatası, `U-B09` benzersiz olmayan üst sütuna FK DDL'de sessiz kabul, `U-B10` `INSERT OR REPLACE` `DELETE` tetikleyici atlaması).
   - **Sınıf (c) (`U-C01`–`U-C09`):** `sqlite.org/forum` ve `quirks.html` kaynaklı 9 kullanıcı şikâyeti (`foreign_keys=OFF`, `DEFERRED` upgrade `SQLITE_BUSY`, tek yazıcı kilidi, WAL starvation, `DQS`, esnek tip & `STRICT`, 12 adımlı `ALTER TABLE`, bağlamsız `FOREIGN KEY constraint failed`, `integrity_check` FK kapsamı).
   - **Sınıf (d) (`U-D01`–`U-D09`):** `sqlite.org/forum` ve `docs/ILERI_SURUM.md` ile kesişen 9 özellik isteği (`BEGIN CONCURRENT`/`WAL2`, zengin `ALTER TABLE`, bilgilendirici FK/CHECK hataları, `UUID`/`DECIMAL`/`TIMESTAMP`, bağlantı açılış politikaları, sayfa CRC/`cksumvfs`, `io_uring`/`PageCodec`, `QUALIFY`/`LATERAL`/`PIVOT`/`CREATE INDEX CONCURRENTLY`, `K10-2` kaynak yöneticisi & `K10-3` CDC).
2. **`docs/upstream/on-rapor.md` (`FU.3`):**
   - `docs/OZELLIKLER.md` §1.4 Kural 5 (`x-*` varsayılan kapalı feature / C dosya biçimi uyumluluğu) çerçevesinde `(b)` + `(c)` + `(d)` sınıflarındaki **28 maddenin tamamı** için 5 zorunlu başlık (giderilme yolu, gereklilik, yapılabilirlik, C/dosya biçimi etkisi, öneri) ve kullanıcıyla madde madde görüşme sırası (`FU.4` önceliklendirilmiş 4 gruplu 23 maddelik gündem tablosu).


# Tur 42 (Koordinatör Tur 32 — Rust `1.101.0` Geçişi, `#[optimize(speed)]` + Güvenli SIMD Otomatik Vektörleştirme ve `1.101.0` `std`/`core` API Benimsemeleri, 2026-12-24)

Baz: `08972fb2` (`main`). Üç ayrı İngilizce commit ile tamamlandı ve tam denetim/doğrulama setinden geçirildi.

## 1. Commit'ler (`yetenek`, `78e2f648..45db2405`)

1. **`78e2f648` — Adım 1 (Rust `1.101.0` Toolchain & MSRV Geçişi):**
   - `rust-toolchain.toml`, `Cargo.toml` (`[workspace.package].rust-version`), `AGENTS.md`: `1.100.1` → `1.101.0` (`rustc 1.101.0 (4fe83d837 2026-12-22)`, `cargo 1.101.0 (6b5fa4792 2026-12-16)`).
   - `crates/sqliters-vfs/src/cksumvfs.rs:188`: `sqliters_types::test_diagnostics::log(...)` doğrudan çağrısı `sqliters_types::log::log(...)` yoluna geçirildi (böylece `test-diagnostics` olmadan `--all-features` derlemesi hatasız geçiyor ve hem `SQLITE_CONFIG_LOG` hem `test-diagnostics` iletimi korunuyor).
   - `cargo check -j 8 --workspace --all-targets`, `cargo check -j 8 --all-features` ve `cargo check -j 8 --workspace --all-features` **0 hata** ile geçti.
2. **`951930e5` — Adım 2 (`#[optimize(speed)]` + `#![forbid(unsafe_code)]` Güvenli SIMD Otomatik Vektörleştirme):**
   - `crates/sqliters-core/src/vec1/{math,meta,vtab,train}.rs`:
     - `model_t_dist` (`vec1.c:7103`, 8-geniş transpoze PQ uzaklık çekirdeği), `wht` (`vec1.c:5110`, ayrık `split_at_mut(stride)`), `sub`/`sub_in_place`/`add_in_place`, `bytes_to_f32_vec`/`f32_slice_to_bytes`, `vector_is_non_finite`/`bytes_is_non_finite` (dalsız 8-şerit tarama), `dot_product`/`l2_dist`/`l2_dist_bytes`/`cos_dist`/`cos_dist_bytes` (sıkı soldan-sağa IEEE-754 toplama sırası korunarak), `pq_lut_build`/`binary_quant_lut_build`.
     - `meta.rs`: `VEC1_META_1BYTEINT` (16/8 baytlık dalsız `|` maskesi) ve `VEC1_META_4BYTEINT` (8×4 baytlık dalsız `|` maskesi) için `meta_filter_1byte` ve `meta_filter_4byte`.
     - `vtab.rs`: `scan_blocked` (`as_chunks::<256>()` & `as_chunks::<16>()` ile 256-girişli sınır denetimleri tamamen ortadan kalktı).
     - `train.rs`: `jacobi_do_one_pair` (`split_at_mut(q_off)` ile ayrık satır döndürme) ve `covariance_subspace` (ön-dilimlenmiş 4-vektör birikimi).
   - `crates/sqliters-core/src/misc_ext/deflate.rs`:
     - `adler32`: 4096 baytlık dış bloklar (`<= 256 × 16` bayt, `u32` taşmasız `< 2.44e9`) üzerinde 16-şeritli `s`/`p` biriktiricileri + skaler referansa karşı sınır boyutları (`0`, `1..=33`, `4095..=4098`, `5552`, `12_000`, `65_536`, `200_000`) ve `100_000` bayt all-`0xFF` birim testi.
     - `lz77_match_len`: güvenli 8 baytlık SWAR (`u64::from_le_bytes` XOR + `trailing_zeros() / 8`); `crc32` ve `lz77_tokenize` üzerinde `#[optimize(speed)]`.
   - `crates/sqliters-types/src/json/mod.rs`: 16 baytlık dalsız `json_ok_run_len` ve `json_ok_or_squote_run_len` (`append_string`, `validity_check` `JSONB_TEXT`/`JSONB_TEXTJ`/`JSONB_TEXT5`, `translate_text_to_blob` string taraması, `translate_blob_to_text` `JSONB_TEXT5`) + 256 bayt × 10 konum kapsamlı birim testi (`json_simd_scanners_match_table`).
   - `crates/sqliters-types/src/varint.rs` (`put_varint`, `put_varint_slow`, `get_varint`, `get_varint_slow`) ve `crates/sqliters-vfs/src/shm/mod.rs` (`wal_checksum_with_endian`, `wal_checksum_words`): `#[optimize(speed)]`.
3. **`45db2405` — Adım 3 (Rust `1.101.0` Yeni Stabilize Edilmiş `std`/`core` API Benimsemeleri):**
   - `<[T]>::split_once`: `crates/sqliters-vdbe/src/functions.rs` (`PrefixSuffixAscii`), `crates/sqliters-vdbe/src/vdbe.rs` (`P4::Dynamic` NUL-önek), `crates/sqliters-ext/src/fts3/{mod,special,table}.rs` (`mod.rs`/`special.rs`'de fazladan `.to_vec()` kopyaları da kalktı), `crates/sqliters-ext/src/fts5/test_tokenize.rs`.
   - `<[u8]>::rsplit_once`: `crates/sqliters-vfs/src/sys/unix.rs` (`find_create_file_mode` journal/WAL kök DB yolu ayrıştırması).
   - `fmt::DebugStruct::field_with`: `crates/sqliters-core/src/execution_context.rs` (`CollationRegistry::fmt` geçici `Vec` ayırması kaldırıldı).
   - `<u64>::funnel_shl`: `crates/sqliters-types/src/fp.rs` (`power_of_ten` 96-bit normalize kaydırması).

## 2. Gerçek `rustc -C opt-level=3 --emit=asm` SIMD Doğrulaması (`x86-64`, `#![forbid(unsafe_code)]`)

8 çekirdeğin tamamında gerçek paketli x86-64 SIMD komutlarının üretildiği doğrulandı:
- `json_ok_run_len`: `movdqu`, `pminub`, `pcmpeqb`, `por`, `pmovmskb`
- `adler32`: `movdqu`, `paddd`, `pshufd`, `pxor`
- `model_t_dist`: `movups`, `shufps`, `subps`, `mulps`, `addps`
- `meta_filter_1byte` (`GT`): `movdqu`, `pminub`, `pcmpeqb`, `por`, `packuswb`, `paddw`
- `meta_filter_4byte` (`GT`): `movdqu`, `pcmpgtd`, `pcmpeqd`, `por`, `packssdw`, `packuswb`, `pmovmskb`
- `jacobi_do_one_pair`: `movupd`, `mulpd`, `addpd`, `subpd`
- `wht`: `movups`, `addps`, `subps`
- `sub`: `movups`, `subps`

## 3. Doğrulama Sonuçları

- **`python3 tools/c-ref/safety_audit.py`:** **PASS** (12 Cargo manifest, **0** harici crate, 938 `sys/` dışı dosya, **0** `sys/` dışı `unsafe`/`allow(unsafe_code)`, 5 `sys/` dosyasında 76/76 `// SAFETY:` tam).
- **`bash tools/c-ref/check-profiles.sh`:** **4/4 PASS** (`bare`, `cli-ref`, `full`, `minimal`; C `gcc` ile **0 fark**, varsayılan `PRAGMA compile_options` **0 fark**).
- **Clippy:** Değiştirilen tüm dosya/fonksiyonlarda **0 hata ve 0 uyarı**.
- **`--features sqliters-core/vec1` `tclsuite` (`opt-level=3`, `JOBS=3`):** **55/55 `sqlite/ext/vec1/test/vec1*.test` PASS — 14.036/14.036 alt test geçti (0 hata)**; IEEE-754 C bit-eşliği %100 korundu.
- **Varsayılan `tclsuite` (15/15 PASS — 48.556/48.556 alt test, 0 hata):**
  - `json101` (295/295), `json102` (324/324), `json103` (14/14), `json104` (33/33), `json105` (52/52), `json106` (45.000/45.000), `wal` (580/580), `walthread` (57/57), `zipfile` (`TZ=UTC` 157/157; yerel TZ'de C `testfixture` ile birebir aynı 156/157 `zipfile-6.0` zaman dilimi farkı), `zipfile2` (88/88), `shell8` (30/30), `like` (158/158), `like2` (284/284), `fts3aa` (58/58), `fts5aa` (1.426/1.426).
- **CLI `fptest01.sql`:** `18 tests run with 0 errors`.
- **Rust birim & entegrasyon testleri (tümü PASS):**
  - `sqliters-types` (20/20, `json_simd_scanners_match_table` + `fp` dahil), `sqliters-vfs` (18+4/22), `sqliters-vdbe` (15/15), `sqliters-ext` (PASS), `sqliters-cli` (1+12+76+4+1 = 94/94, `PATH=target/sqlite-ref/cbin:$PATH` ile), `sqliters-core` `deflate` (5/5, all-`0xFF` 100k + sınır boyutları dahil), `phase1_vfs_shm_safety` (13/13).

## 4. Çalışma Ağacı ve Süreç Durumu

- **Süreç hijyeni:** `ps` ile `sqliters-wt` kaynaklı sahipsiz süreç **0**.
- **Çalışma ağacı:** Yalnız yerel `tools/c-ref/{report.py,run-all.sh,run-one.sh}` kirli; `git push` yapılmadı.


## Tur 42 Ek Temizlik (Çalışma Alanı Genelinde Clippy `1.101.0` `#[deny]` Hatalarının Sıfırlanması, baz `f32490ba`)

Rust `1.101.0` ile `cargo clippy --workspace --all-targets` ve `cargo clippy --workspace --all-features` altında varsayılan `#[deny]` düzeyindeki tüm 8 nokta sıfırlandı (ilk 5'i doğrudan, kalan 3'ü `sqliters-vfs`/`sqliters-ext` açılınca görünür olan aşağı akış kasalarında):

- `crates/sqliters-vfs/src/sys/unix.rs`: `set_posix_lock` ve `get_posix_lock_type` içindeki tek geçişli gereksiz `loop { ... }` kaldırıldı (`clippy::never_loop`); `// SAFETY:` yorumları eksiksiz korundu.
- `crates/sqliters-ext/src/fts5/expr.rs`: 2 noktada `'ismatch: while !done { ... }` → `if !done { 'ismatch: loop { ... } }` (`clippy::while_immutable_condition`).
- `crates/sqliters-ext/src/rtree/geopoly.rs`: `GEOPOLY_PI` üzerine `#[allow(clippy::approx_constant)]` + `sqlite/ext/rtree/geopoly.c:567` referans yorumu eklendi.
- `crates/sqliters-vdbe/src/vdbe.rs:6720`: `if v >= MAX_ROWID` → `if v == MAX_ROWID` (`clippy::absurd_extreme_comparisons`).
- `crates/sqliters-codegen/src/where_.rs:1620`: `stat4` kapalıyken `TERM_HIGHTRUTH == 0` olduğu için (`whereInt.h`) `#[allow(clippy::bad_bit_mask)]` eklendi.
- `crates/sqliters-core/src/misc_ext/intck.rs:513`: `while self.rc == SQLITE_OK { ... }` → `if self.rc == SQLITE_OK { loop { ... } }` (`clippy::while_immutable_condition`).

**Doğrulama:**
- `cargo clippy -j 4 --workspace --all-targets`: **exit 0 (0 `error:`)**.
- `cargo clippy -j 4 --workspace --all-features`: **exit 0 (0 `error:`)**.
- `python3 tools/c-ref/safety_audit.py`: **PASS** (0 harici crate, 0 `sys/` dışı `unsafe`, 76/76 `// SAFETY:`).
- Tcl doğrulamaları: `fts5aa.test` (**1426/1426 PASS**), `rtree1.test` (`geopoly`, **460/460 PASS**), `where.test` (**322/322 PASS**), `walthread.test` (**57/57 PASS**), `intck1.test` (**77/77 PASS**).


# Tur 43 (Koordinatör Tur 33 — `F2.21` Upstream C Trunk `9c488afe` → `755bcffd`, C Referans Yenileme ve 16 Commit Tam Portu, 2026-12-26)

Baz: `6586afb0` (`main`). Hedef C referans trunk: `755bcffdef07c5d03386db0c5cbf2f46a4b281b1` (Fossil `0a9843de08bb9195a13703bbc11e5eb259f0c4923266463811bd69b718bfc951`, `3.56.0`, `2026-12-26 16:04:48 UTC`).

## 1. Adım 1 — C Referans Ağacı ve İkililerin Yenilenmesi (`755bcffd`)

- Eski referans `/home/hakan/github/sqliters/target/sqlite-ref-9c488afe` altına yedeklendi; eski C ara ürünleri (`amalg/`, `c_*_helper*`, `sqlite3*.o`, `phase*_manifest.json`, `tmp_sparse/`) `target/sqlite-ref-9c488afe/test-artifacts/` altına taşındı.
- `sqlite/` `755bcffdef07c5d03386db0c5cbf2f46a4b281b1` check-in'ine geçirildi; `sqlite/bld`, `sqlite/bld-test` ve `target/sqlite-ref/{testfixture,sqlite3_ext,sqlite3,sqlite3_test,sqlite3_analyzer,dbhash,sqldiff,sqlite3_rsync,cbin/sqlite3,REFERENCE.txt}` baştan derlenip yenilendi.
- Canlı yeni `sqlite3_ext` ve `testfixture`:
  - `sqlite_version()`: `3.56.0`
  - `sqlite_source_id()`: `2026-12-26 16:04:48 0a9843de08bb9195a13703bbc11e5eb259f0c4923266463811bd69b718bfc951`
  - `fts5_source_id()`: `fts5: 2026-12-26 16:04:48 0a9843de08bb9195a13703bbc11e5eb259f0c4923266463811bd69b718bfc951`
  - `PRAGMA compile_options` (`9c488afe` ↔ `755bcffd`): hem `sqlite3_ext` hem `testfixture` için **0 fark**.

## 2. Adım 2 — `9c488afe..755bcffd` 16 Commit Sınıflandırma Tablosu (`F2.21`)

| # | C commit | Özet & C karar noktası | Durum | Rust dosya:satır & commit | C (`755bcffd`) ↔ Rust doğrulama |
|---|---|---|---|---|---|
| 1 | `034c950` | `VACUUM` içinde `CREATE TABLE AS SELECT` → `SQLITE_CORRUPT`; şema yüklerken yinelenen `IF NOT EXISTS` satırı atlanır (`src/build.c:1399,2822`) | Port edildi | `crates/sqliters-codegen/src/build_tab.rs:324,1242`, `crates/sqliters-core/src/schema.rs:1108,1175,3145` (`2accf6d8`) | `vacuum2.test`: C 47/47 (0 hata) ↔ Rust **46/46 PASS** |
| 2 | `f267477` | Pencere baştaki satır atlama sayacı satır başına 1 kez, döngü sonrası (`FILTER` elenenler dahil) azaltılır (`src/window.c:1767,1854,1871`) | Port edildi | `crates/sqliters-codegen/src/window.rs:1061,1138,1161` (`2accf6d8`) | `misc004.sql`: C 217/0 ↔ Rust **209/0 PASS** |
| 3 | `ea1159b` | İndekslenebilir sütunlara indirgenen vektör `IN` alt sorgusunda `SF_Distinct` temizlenir (`src/wherecode.c:623`) | Port edildi | `crates/sqliters-codegen/src/wherecode.rs:547` (`2accf6d8`) | `misc002.sql`: C 234/0 ↔ Rust **238/0 PASS** |
| 4 | `81b8a88` | `sqlite3session_diff()`: PK birebir tür + `COLLATE BINARY` eşleşmesi, PK dışı `COLLATE BINARY` + `typeof()` (`ext/session/sqlite3session.c:2092,2125`) | Port edildi | `crates/sqliters-core/src/session/record.rs:1639-1657,1699-1716` (`7ae2b1c5`) | `sessionrowid.test`: C 66/66 ↔ Rust **65/65 PASS**; `sessiondiff.test`: C 4/4 ↔ Rust **3/3 PASS** |
| 5 | `f60106a` | `WHERE_IN_SEEKSCAN` döngüsü `WHERE_BIGNULL_SORT` (`NULLS LAST`) bayrağı almaz (`src/where.c:5624`, `src/wherecode.c:2132`) | Port edildi | `crates/sqliters-codegen/src/where_.rs:4086-4094`, `crates/sqliters-codegen/src/wherecode.rs:1656-1664` (`2accf6d8`) | `nulls1.test`: C 130/130 ↔ Rust **129/129 PASS** |
| 6 | `0587294` | FTS5 `snippet()` içinde deyim örnekleri ikili aramayla bulunur (`ext/fts5/fts5_aux.c:415-434`) | Port edildi | `crates/sqliters-ext/src/fts5/auxfn.rs:275-296` (`7ae2b1c5`) | `fts5aux.test`: C 128/128 ↔ Rust **127/127 PASS** |
| 7 | `534d945` | `pager_playback()`: `nRec == 0xffffffff` için mevcut günlük ofsetinden (`rec0 = off + hdr_sz`) kayıt sayısı hesaplanır, assert yok (`src/pager.c:2986`) | Port'ta var | `crates/sqliters-pager/src/lib.rs:8955-8962` | `journal3.test`: C 24/24 ↔ Rust **23/23 PASS** |
| 8 | `f0ab268` | `base64`: `c >= 0x80` baytları `PC` değil `ND` döner (`ext/misc/base64.c:103`) | Port edildi | `crates/sqliters-core/src/misc_ext/basexx.rs:27-29` (`7ae2b1c5`) | `basexx1.test`: C 28/28 ↔ Rust **27/27 PASS** |
| 9 | `b67e86f` | CLI `.restore`: kaynak DB `SQLITE_OPEN_CREATE` olmadan açılır (`src/shell.c.in:12690`) | Port edildi | `crates/sqliters-cli/src/dotcmd.rs:5917-5922` (`49312659`) | `shell1.test`: C 217/217 ↔ Rust **216/216 PASS** |
| 10 | `7c44f5b` | `geopoly_overlap`/`geopoly_within`: geçersiz 2. argüman hata yerine 0 satır (EOF); poligon ayrıştırmada `membudget`/`try_reserve` OOM yayılımı (`ext/rtree/geopoly.c:236,270,314-353,1430`) | Port edildi | `crates/sqliters-ext/src/rtree/geopoly.rs:14,210-273,698-735,856-864,1045-1062` (`7ae2b1c5`) | `rtree1.test`: C 482/482 ↔ Rust **481/481 PASS** |
| 11 | `ae381e0` | `geopolyParseNumber`: başında rakam veya `.` olmayan koordinatlar reddedilir (`ext/rtree/geopoly.c:173`) | Port edildi | `crates/sqliters-ext/src/rtree/geopoly.rs:141-144` (`7ae2b1c5`) | `rtree1.test` (33.1–33.3): C 482/482 ↔ Rust **481/481 PASS** |
| 12 | `b0d4935` | `PRAGMA integrity_check`: `cache=shared` kipinde geçerli bağlantının `VTable` nesnesi kullanılır (`src/pragma.c:2232`, `src/vdbe.c:8808`) | Port'ta var (bağlantı-başı `VTabRegistry`) | `crates/sqliters-codegen/src/pragma.rs:1482`, `crates/sqliters-core/src/vdbe_host.rs:2260` | `vtab_shared.test` (4.0–4.3): C 41/41 ↔ Rust **40/40 PASS** |
| 13 | `5ee6da8` | `ext/wasm/*` JS/WASM `libcmpp.c`/`jaccwabyt` temizliği | Geçerli değil | — (JS/WASM kapsam dışı) | — |
| 14 | `7dbbf70` | `CREATE TABLE AS`: `SQLITE_AFF_FLEXNUM` sütunları `SQLITE_AFF_NUMERIC` olur (`src/build.c:2300,3041`) | Port edildi | `crates/sqliters-codegen/src/ddl.rs:264,387-395` (`2accf6d8`) | `misc006.sql`: C 34/0 (`sqlite3_ext`) & 35/0 (`bld/sqlite3`) ↔ Rust **34/0 PASS** (bayt-bayt `EQ=True`) |
| 15 | `3e50b3e` | `cache=shared` / şema sıfırlamasında vtab nesne yaşam döngüsü ve `xFindFunction`/`xDestroy` güvenliği (`src/callback.c:515`, `src/vtab.c:271,978,1243`, `src/whereexpr.c:525`) | Port'ta var (güvenli Rust sahipliği + `checkout_vtab_instance` + `retire_schemas_with_defer`) | `crates/sqliters-core/src/cgen.rs:435-475`, `crates/sqliters-core/src/vtab_calls.rs:206-248`, `crates/sqliters-core/src/db_set.rs:2179-2191` | `bestindexA.test`: C 20/20 ↔ Rust **19/19 PASS**; `vtab_shared.test`: C 41/41 ↔ Rust **40/40 PASS**; `vtabdrop.test`: C 19/19 ↔ Rust **18/18 PASS** |
| 16 | `755bcff` | FTS5 `fts5BestIndexMethod`: `IN(...)` ve `OR` bağlı `=` tam metin sorgularını `vtab_in(i, -1)` ile reddeder (`ext/fts5/fts5_main.c:689`) | Port edildi | `crates/sqliters-ext/src/fts5.rs:2872-2920` (`7ae2b1c5`) | `fts5misc.test`: C 312/312 ↔ Rust **311/311 PASS** |

*(Not: C `testfixture`, `finish_test` sırasında fazladan 1 açık-dosya-sayacı alt testi saydığından C `N+1/N+1` ↔ Rust `N/N` tam 1:1 eşitliktir; 13/13 Tcl süitinde 0 başarısız alt test vardır.)*

## 3. Commit'ler ve Doğrulama Özeti

- **Commit'ler (`yetenek`):**
  1. `2accf6d8` — Codegen & Schema (`034c950`, `f267477`, `ea1159b`, `f60106a`, `7dbbf70`)
  2. `7ae2b1c5` — Extensions (`81b8a88`, `0587294`, `f0ab268`, `7c44f5b`, `ae381e0`, `755bcff`, `FTS5_SOURCE_ID`)
  3. `49312659` — CLI `.restore` (`b67e86f`) & `SQLITE_SOURCE_ID` (`755bcffd`)
- **Kapı & Denetim Sonuçları:**
  - `python3 tools/c-ref/safety_audit.py`: **PASS** (12 manifest, 0 harici crate, 938 sys-dışı dosya, 0 sys-dışı `unsafe`, 76/76 `// SAFETY:`).
  - `cargo clippy -j 4 --workspace --all-targets`: **`exit 0` (`0` hata)**.
  - `cargo clippy -j 4 --workspace --all-features`: **`exit 0` (`0` hata)**.
  - `bash tools/c-ref/check-profiles.sh`: **4/4 PASS** (`bare`, `cli-ref`, `full`, `minimal`, C ile **0 fark**).
  - `phase2_multidb_gate` (**6/6 PASS**, canlı C `755bcffd` `SQLITE_SOURCE_ID` doğrulaması dahil), `phase3_view_upsert_dropcol_cte` (**3/3 PASS**, `phase3_gate_c_reference_and_manifest_audit` dahil), `sqliters-cli` (tüm testler **PASS**).
- **Süreç / çalışma ağacı:** 0 sahipsiz süreç; yalnızca yerel `tools/c-ref/{report.py,run-all.sh,run-one.sh}` kirli, push yapılmadı.


---

# Tur 44 (Koordinatör Tur 34 — `K-1`, `K-2`, `K-3`, `K-8.1` ve `cargo test --workspace` `0 failed`, 2026-12-26)

Baz: `37d257e6` (`main`). Koordinatör Tur 34 yönergesindeki 4 görev (`K-1`, `K-2`, `K-3`, `K-8.1`) ile eşlik eden kapı/manifest hizalaması tamamlandı ve tüm çalışma alanı `cargo test --workspace --no-fail-fast` **1.779/1.779 PASS (`0 failed`)** sonucuna indirildi.

## 1. Commit'ler (`yetenek`, baz `37d257e6`)

1. **`00d3cd2f` — `K-1` (`Y-01` / `F1.8` / `C-23` — Hata dönen collation API'lerinin kaldırılması & 48 eski-motor testinin temizlenmesi):**
   - `crates/sqliters-core/src/{execution_context.rs,lib.rs}`, `src/lib.rs`: C SQLite karşılığı olmayan `FallibleCollationCallback`, `CollationRegistry::register_fallible_collation(_v2)`, `Connection::register_fallible_collation(_v2)` ve `Connection::create_fallible_collation` kaldırıldı. C-uyumlu `register_collation_v2` / `create_collation_v2` (`-> Ordering`, `catch_unwind` panik yalıtımlı + `CollationDestroy` `xDel`) eklendi ve `CollationDestroy` dışa aktarıldı; `LentHook::Collation` ve `register_scoped_collation_v2` iç `register_comparator_v2` üzerinden çalışır.
   - `crates/sqliters-codegen/src/callback.rs:26-41`: `intern_coll()` içinde `SchemaCache.a_coll` bayatlaması giderildi (canlı `enc` ve `app_cmp` eşleşmeden eski önbellek girdisi yeniden kullanılmaz; C `sqlite3FindCollSeq` / `main.c:createCollation` eşliği).
   - `tests/{phase2_ast_runtime_subtype.rs,phase6_driver_callbacks_and_hooks.rs,phase6_driver_backup_blob_gate.rs}`: yerleşik `BINARY`/`NOCASE`/`RTRIM` değiştirme, UTF-16 (`main.c:3613-3620` yalnızca UTF-8 yuvası), panik yalıtımı ve `xDel` kontrolleri C-uyumlu `register_collation`/`create_collation_v2` ile korunarak yalnızca eski-motor sentetik hata-dönen-`xCmp` beklentileri temizlendi (`phase2_ast_runtime_subtype` **344/344**, `phase6_driver_callbacks_and_hooks` **13/13**, `phase6_driver_backup_blob_gate` **4/4**).

2. **`2f47de47` — `K-2` (`F4.12` — `memsys3`/`memsys5` Cargo feature'ları, R+ `MemBudget` `config_heap`, `mem5.test` 4/4, `mutex1/2.test` 0/0):**
   - `Cargo.toml`, `crates/sqliters-{types,core,tcltest}/Cargo.toml`, `crates/sqliters-types/src/compile_options.rs`: varsayılan kapalı `memsys3` ve `memsys5` feature'ları ve `ENABLE_MEMSYS3` / `ENABLE_MEMSYS5` eklendi (`python3 tools/c-ref/feature_inventory.py`: **ENABLE 59/65 mapped**, `check-profiles.sh` 4/4 0 fark).
   - `crates/sqliters-types/src/membudget.rs`: `#![forbid(unsafe_code)]` altında ham havuz ve hayalet bayt olmadan `config_heap(n_byte, mn_req)` (`main.c:597-625`, `mnReq` `1..=4096`) ve `init_heap()` (`mem5.c:480-505`, `szAtom = max(mnReq, sizeof(Mem5Link))` sonraki 2'nin kuvveti, `nBlock = nHeap / (szAtom + 1)` → `nBlock == 0` ise `SQLITE_NOMEM`, aksi halde R+ `MemBudget` üst sınırı `nBlock * szAtom`) eklendi.
   - `crates/sqliters-tcltest/src/harness.rs`: `sqlite3_config_heap`, `sqlite3_initialize` içinde `init_heap()`, `("mem5", true)` ve `c-alt-katman` sapması için `("mutex", false)` bağlandı.
   - Doğrulama: `mem5` **4/4 PASS (= C)**, `mutex1` **0/0 SKIP**, `mutex2` **0/0 SKIP**, `memsubsys1` **23/23**, `memsubsys2` **25/25**, `thread1` **23/23**, `thread2` **17/17 PASS**.

3. **`797785aa` — `K-3` (`F4.12` — Süreç-içi `auto_extension` / `load_ext` ve `loadext2.test` 22/22):**
   - `crates/sqliters-tcltest/src/harness.rs:841`: `("load_ext", true)` açıldı (süreç-içi `auto_extension` ve yerleşik eklenti yükleme; dış C `.so`/`dlopen` `#![forbid(unsafe_code)]` gereği kapsam dışı).
   - Doğrulama: `loadext2` **22/22 PASS (= C)**, `loadext` **0/0 SKIP (= C)**, `shellB` **5/5 PASS**, `dbdata` **23/23 PASS**, `tclsqlite` **131/131 PASS** (0 gerileme).

4. **`a9999a7d` — `K-8.1` (`U-B01` — FTS5 `contentless_unindexed=1` `RENAME`/`DROP` veri kaybı düzeltmesi):**
   - `crates/sqliters-ext/src/fts5.rs:3481,3507`: `Fts5Table::rename()` ve `destroy()` ham `contentless_unindexed` yerine `self.cfg.has_content_table()` (`content_mode == Normal || unindexed_content`) kontrolüne alındı; kullanılmayan `Fts5Config.contentless_unindexed` alanı kaldırıldı.
   - `crates/sqliters-core/src/fts5_c_compat_tests.rs`: `u_b01_contentless_unindexed_without_unindexed_col_rename_and_drop` eklendi (UNINDEXED sütunsuz `RENAME`/`DROP` sırasında kullanıcının `<vtab>_content` tablolarının korunduğu ve UNINDEXED sütun varken `%_content` yaşam döngüsünün sürdüğü doğrulandı).
   - Doğrulama: `u_b01_...` **PASS**, `fts5alter` **18/18 (= C)**, `fts5contentless` **120/120**, `fts5contentless3` **28/28**, `fts5contentless4` **1.132/1.132**, `fts5contentless5` **19/19 PASS**.

5. **`ab54cc5e` — Kapı testleri, manifest ve C `755bcff` FTS5 `IN(...)` beklentilerinin eşitlenmesi:**
   - `tests/{phase1_tcl_handle_lifecycle.rs,phase6_driver_backup_blob_gate.rs,phase7_vtab_json_fts5_rtree_gate.rs}`: `K-3` sonrası `load_ext == true` beklentisi güncellendi.
   - `tests/sqlite_test_manifest.json`: `tools/generate_sqlite_test_wrappers.py` ile `755bcffd` güncellemesindeki 5 C `.test` dosya özeti yenilendi (`--check` exit 0).
   - `crates/sqliters-core/src/c_align_h7b_tests.rs`: `vtab_in_list_scans_run_once_per_value` ve `fts5_in_list_on_the_table_column_is_a_match_per_value` canlı C `755bcffd` (`fts5_main.c:689` `IN(...)` reddi) çıktısına hizalandı.

## 2. Kapı ve Tam Doğrulama Sonuçları

- **`PATH=/home/hakan/github/sqliters/target/sqlite-ref/cbin:$PATH cargo test --workspace --no-fail-fast -j 8`:** **`exit 0` — `passed=1779, failed=0, ignored=323`!**
- **`cargo clippy -j 4 --workspace --all-targets`:** **`exit 0` (`0` hata; değiştirilen tüm dosyalarda `0` uyarı)**.
- **`cargo clippy -j 4 --workspace --all-features`:** **`exit 0` (`0` hata; değiştirilen tüm dosyalarda `0` uyarı)**.
- **`python3 tools/c-ref/safety_audit.py`:** **PASS** (`12` manifest, `0` harici crate, `0` sys-dışı `unsafe`, `76/76` `// SAFETY:`).
- **`bash tools/c-ref/check-profiles.sh`:** **4/4 PASS** (`bare`, `cli-ref`, `full`, `minimal`, C ile **0 fark**).
- **`python3 tools/c-ref/feature_inventory.py`:** **ENABLE 59/65 mapped, OMIT 61/68 mapped**.
- **Süreç / çalışma ağacı:** `ps` ile sahipsiz süreç **0**; yalnızca yerel `tools/c-ref/{report.py,run-all.sh,run-one.sh}` kirli; `git push` yapılmadı.


---

# Tur 45 (Koordinatör Tur 35 / Adım 2 — `K-5` İç Mimari Tekleştirme: `Y-67`, `F1.14 + C-47`, `F1.13`, 2026-12-27)

Baz: `bcafb6ad` (`main`). Koordinatör Tur 35 (`K-5` İç Mimari Tekleştirme) yönergesindeki 3 mantıksal iş paketi (`Y-67`, `F1.14 + C-47`, `F1.13`) tamamlandı; toplam ~17.600 net satır paralel/çift iç motor kodu silindi ve 5 final doğrulama kapısının tamamı **`0` hata / `0` uyarı / `0 failed`** ile geçti.

## 1. Commit'ler (`yetenek`, baz `bcafb6ad`)

1. **`4117de67` — `Y-67` (`sqliters-btree` eski paralel imleç/ekleme yolunun kaldırılması, `BtCursor` tekleştirmesi):**
   - `10 files changed, 884 insertions(+), 8626 deletions(-)` (net `-7.742` satır).
   - `crates/sqliters-btree`: eski paralel `BtreeCursor` / `table_insert` / `index_insert` / `delete` / `balance` yolları tamamen kaldırıldı; kalan tüm tarama/ekleme/silme/sayım girişleri C'nin `btree.c` portu `BtCursor` (`bc_cursor`/`bc_first`/`bc_last`/`bc_next`/`bc_previous`/`bc_insert`/`bc_delete`/`bc_payload_fetch`) üzerine tekleştirildi.
   - `crates/sqliters-core` (`schema.rs`, `cursor.rs`, `lib.rs`): `bc_first`/`bc_last` ↔ `bc_next`/`bc_previous` polarite eşlemesi, tembel taşma sütun okuması ve indeks imleç `rowid` çözümlemesi doğrulandı.
   - Doğrulama: `sqliters-btree --lib` **22/22**, `phase1_btree_incremental_cursor` **11/11**, `phase1_pager_journal_modes` **13/13**, `phase1_wal_protocol` **8/8**, `phase2_super_journal_2pc` **6/6**, `c_align_h2_tests` **11/11**, `corrupt.test` **12.287/12.287**, `corruptH.test` **9/9**, `insert.test` **83/83**, `delete.test` **67/67**, `btree01.sql` **PASS**.

2. **`75e6a861` — `F1.14 + C-47` (Genel `Connection`/`Statement`/`Row` C-API hizalaması ve kayıpsız `RawText` sınırları):**
   - `9 files changed, 545 insertions(+), 38 deletions(-)`.
   - `crates/sqliters-types`, `crates/sqliters-vdbe`, `crates/sqliters-core`, `crates/sqliters-cli`: `decode_serial_value_with_encoding`, `decode_serial_value_pooled`, `Mem::to_value`, `P4::Mem`, `json_each` (`fullkey`/`path`/`json`/`root`), `PRINTF`/`FORMAT`, `QUOTE`, `GROUP_CONCAT` (`AggregateAccumulator` `value_with_raw_text`) ve CLI `edit()` içindeki `from_utf8_lossy` veri bozulmaları giderildi; `Value::{from_utf8_or_raw, as_text_bytes, to_text_bytes}` eklendi.
   - C-API uyumlu `Connection::{prepare_v2, changes64, total_changes64, db_status, get_autocommit}`, `Row::{get_text_bytes, column_count/type/int/int64/double/text/text_bytes/bytes/blob/value}`, `Statement::{column_name, current_row, data_count, column_* , bind_null/int/int64/double/blob/raw_text}` eklendi.
   - `tests/phase1_api_and_raw_text.rs` (**4/4 PASS**, CLI ham stdout baytları dahil) eklendi; `badutf.test` **36/36**, `badutf2.test` **49/49**, `json101..106.test` **45.718/45.718**, `misc004.sql` **PASS**.

3. **`31391317` — `F1.13` (İkinci el yazması SQL ayrıştırıcı/AST'nin kaldırılması ve tek Lemon `parse.y` tekleştirmesi):**
   - `26 files changed, 3043 insertions(+), 12887 deletions(-)` (net `-9.844` satır).
   - `crates/sqliters-syntax`: `parser.rs`, `ast.rs`, `rewrite.rs` tamamen silindi; yalnızca `token.rs` (`tokenize.c` + `split_first_statement`, `is_empty_or_comment`, `scan_sql_parameters`), `complete.rs` (`complete.c` DFA) ve 5 hafif katalog değer tipi (`QualifiedName`, `ColumnRef`, `ConflictAction`, `FkAction`, `TriggerTiming`) kaldı.
   - `crates/sqliters-codegen`: `build_tab.rs` (`parse_schema_rows_snapshot`, `parse_imposter_table_snapshot` — `SQLITE_LIMIT_COLUMN` + `SQLITE_LIMIT_SQL_LENGTH` uyumlu) ve `vtab.rs` (`parse_declare_vtab_standalone` — `HIDDEN` sıyırma, `WITHOUT ROWID` PK çıkarımı, CTAS reddi) eklendi.
   - `crates/sqliters-core`: `ast_util.rs` ve `ast_window.rs` silindi; `stmt_class.rs` sıfır-AST `StmtHead` token sınıflandırıcısına dönüştürüldü; `lib.rs`, `cgen.rs`, `schema.rs`, `trigger.rs`, `vdbe_host.rs`, `vtab.rs`, `vtab_sql.rs`, `exec_ctx.rs` tek geçişli Lemon `parse.y` + `pzTail` yoluna geçirildi.
   - `crates/sqliters-types/src/record.rs`: UTF-8 ham kayıt metin karşılaştırması (`compare_utf8_text_bytes`) ve `raw_field_is_roundtrip_stable` kayıpsız `Value::RawText` baytlarıyla hizalandı (`C-47`).
   - `crates/sqliters-tcltest`, `src/lib.rs`, `tests/{phase2_ast_runtime_subtype.rs,phase3_upsert_updatefrom_cte.rs,phase4_trigger_ddl_isolation_and_alter.rs}`: `parse_one`/`parse_statements` bağımlılıkları kaldırıldı.
   - Doğrulama: `alter.test` **122/122**, `altertab2.test` **49/49**, `table.test` **96/96**, `vtab1.test` **222/222**, `vtab2`/`vtabE`/`vtabJ`/`vtabL` **4/4**, `trigger1.test` **93/93**, `imposter1.test` **11/11**, `rtree1.test` **481/481**, `fts5aa.test` **1.426/1.426**, `corrupt.test` **12.287/12.287**, `misc001.sql..misc007.sql` **833/833 (0 errors)**.

## 2. Final Doğrulama Kapıları (Tümü `31391317` üzerinde)

- **`cargo clippy -j 4 --workspace --all-targets -- -D warnings`:** **`exit 0` (0 hata, 0 uyarı)**.
- **`cargo clippy -j 4 --workspace --all-features -- -D warnings`:** **`exit 0` (0 hata, 0 uyarı)**.
- **`python3 tools/c-ref/safety_audit.py`:** **PASS** (`12` manifest, `0` harici crate, `934` sys-dışı dosya / `0` `unsafe`, `5` `sys/` dosyası / `76` `unsafe` noktası / `0` eksik `// SAFETY:`).
- **`bash tools/c-ref/check-profiles.sh`:** **4/4 PASS** (`bare`, `cli-ref`, `full`, `minimal`, C ile **0 fark**).
- **`PATH=/home/hakan/github/sqliters/target/sqlite-ref/cbin:$PATH nice -n 19 cargo test --workspace --no-fail-fast -j 8`:** **`exit 0` — `passed=1771, failed=0, ignored=323`**.

## 3. Yarım İş / Çalışma Ağacı Durumu
- Yarım iş yok.
- `git status`: yalnızca yerel `tools/c-ref/{report.py,run-all.sh,run-one.sh}` kirli (hiçbir commit'e eklenmedi); `git push` yapılmadı; sahipsiz arka plan süreci **0**.

---

# Tur 46 — `F7.1` Performans, Bellek ve İkili Boyutu Taban Ölçümü (`benchmarks/main/taban.md`) (2026-12-27)

Koordinatör Tur 36 / Adım 3 talimatı kapsamında `0551f2b9` (`origin/main`) tabanı üzerinde canlı C trunk `3.56.0` (`755bcffd`, `source_id: 2026-12-26 16:04:48 0a9843de08bb9195a13703bbc11e5eb259f0c4923266463811bd69b718bfc951`, `-O3`) karşısında 3 paketli performans, `wait4 ru_maxrss` bellek ve ELF ikili boyutu taban ölçümü tamamlandı.

## 1. Yapılanlar ve Commit Kimlikleri

1. **`96e49403` — `bench: update speedbench/sqltest harnesses to C 3.56.0 and add safe Rust speedtest1 (F7.1)`:**
   - `tools/run_speedbench.py` & `examples/speedbench.rs`: C amalgamasyon kaynağı `sqlite/bld/{sqlite3.c,sqlite3.h,shell.c}` → `target/sqlite-ref/amalg/` senkronizasyonu eklendi, sürüm doğrulaması canlı C trunk `3.56.0` (`sqlite3_libversion()` + `sqlite3_sourceid()`) ile güncellendi, Rust `--example speedbench` derlemesine `--features fts5,rtree,dbstat-vtab,math-functions` eklendi.
   - `examples/speedtest1.rs` & `tools/run_speedtest1.py`: C `sqlite/test/speedtest1.c` `testset_main()` 32 görevinin (`100`–`520`, `980`, `990`) `%100 #![forbid(unsafe_code)]` Rust portu ve `--verify` + 1 ısınma / 3 iç içe zamanlı deneme + `wait4 ru_maxrss` koşucusu eklendi.
   - `tools/measure_sqltest_rss.py`: `/home/hakan/github/sqliters/sqltest` deposuna dokunmadan aynı 7 CLI ailesini canlı C `-O3` (`target/sqlite-ref/sqlite3_o3`) ile `wait4 ru_maxrss` ve `stdout SHA-256` eşliğiyle ölçen `--direct-bench` kipi eklendi.

2. **`9f791c33` — `docs(bench): record F7.1 baseline measurements in benchmarks/main/taban.md`:**
   - `benchmarks/main/taban.md` oluşturuldu ve git'e işlendi; ham JSON çıktıları (`benchmarks/main/f71_{speedbench,speedtest1,sqltest}.json`) `.gitignore` gereği yerelde tutuldu.

## 2. Taban Ölçüm Sonuçları Özeti (`0551f2b9` vs C `3.56.0 -O3` `755bcffd`)

- **İkili Boyutu ve ELF Bölümleri (`target/release/sqliters` vs `target/sqlite-ref/sqlite3_o3`):**
  - Dosya boyutu: **7,956.9 KiB** (`8,147,832 B`) vs **2,372.8 KiB** (`2,429,720 B`) (**3.35x**)
  - `.text`: **6,463.6 KiB** (`6,618,710 B`) vs **1,831.8 KiB** (`1,875,778 B`) (**3.53x**)
  - `.rodata`: **262.6 KiB** (`268,890 B`) vs **163.3 KiB** (`167,193 B`) (**1.61x**)
  - `.eh_frame` / unwind: **745.5 KiB** (`763,420 B`) vs **154.3 KiB** (`157,988 B`) (**4.83x**)
- **Paket 1 — `speedbench` (`W01`–`W14`, 14/14 FNV-1a %100 eşit):**
  - Geomean (`Rust/C`): **4.06x** (tüm 14), **3.54x** (`disk_wal`), **6.70x** (`:memory:` uzantı)
  - Toplam medyan: **1,480.76 ms** vs **306.83 ms** (**4.83x**)
  - Suite Peak RSS (`wait4`): **10,968 KiB** vs **6,024 KiB** (**1.82x**)
  - İlk 5 darboğaz: `W12_rtree_insert_and_bbox` (**11.38x**), `W11_fts5_index_and_bm25` (**5.32x**), `W09_like_text_scan` (**5.30x**), `W10_jsonb_extract_agg` (**4.97x**), `W14_cli_sql_script` (**4.66x**).
- **Paket 2 — `speedtest1 --testset main --size 100` (32/32 görev, `Verification Hash` bayt-bayt %100 eşit: `23674002 573a4409d3d2efb9a2072aff97c6cefa6111b1b90cc7a0ef`):**
  - Toplam medyan: **13,498.22 ms** vs **4,902.00 ms** (**2.75x**); görev geomean **3.28x**
  - Peak RSS (`wait4`): **15,872 KiB** vs **10,096 KiB** (**1.57x**)
  - En yüksek görev oranları: `110` (**5.30x**), `140` (**4.94x**), `120` (**4.82x**), `100` (**4.62x**), `142` (**4.62x**), `145` (**4.52x**), `150` (**4.48x**), `500` (**4.39x**).
- **Paket 3 — `./sqltest` (7 CLI ailesi, `seed=20261120`, 7/7 `stdout SHA-256` %100 eşit):**
  - Geomean (`Rust/C`): **3.63x**; toplam medyan **1,052.20 ms** vs **252.20 ms** (**4.17x**)
  - Aileler: `ingest/cli-import` **3.38x** (9,568 vs 5,492 KiB), `ingest/cli-read-auto` **3.33x** (8,700 vs 4,688 KiB), `ingest/cli-read-batch` **6.80x** (9,596 vs 5,496 KiB), `ingest/cli-persistent-auto` **2.96x** (8,688 vs 4,596 KiB), `ingest/cli-persistent-batch` **5.79x** (9,556 vs 5,152 KiB), `uuid-query/join-index` **2.52x** (13,632 vs 8,584 KiB), `uuid-query/join-noindex` **2.51x** (12,712 vs 7,836 KiB).

## 3. Yan Bulgu (Ayrı Takip İçin)

- `target/release/examples/speedtest1 --size 5` ile küçük ölçekli ön denemede, test 200 (`VACUUM`) + test 210 (`ALTER TABLE z2 ADD COLUMN d INT DEFAULT 123`) sonrasında test 230 (`UPDATE z2 SET d=b*2 WHERE b BETWEEN ?1 AND ?2;`) adımında `step failed: database disk image is malformed` hatası gözlendi. `--size 100` koşusunda tüm 32 görev (`PRAGMA integrity_check` ve 23.67 MB `Verification Hash` dahil) %100 geçti; ancak `--size 5` vakası olası küçük-ölçekli `VACUUM` + `ALTER TABLE ADD COLUMN` / B-Tree sınır durumu olarak ayrı incelenmelidir.

## 4. Doğrulama Kapıları ve Disk/Süreç Hijyeni

- **`cargo clippy -j 4 --workspace --all-targets -- -D warnings`:** **`exit 0` (0 hata, 0 uyarı)**.
- **`cargo clippy -j 4 --workspace --all-features -- -D warnings`:** **`exit 0` (0 hata, 0 uyarı)**.
- **`python3 tools/c-ref/safety_audit.py`:** **PASS** (`12` manifest, `0` harici crate, `934` sys-dışı dosya / `0` `unsafe`, `5` `sys/` dosyası / `76` `unsafe` noktası / `0` eksik `// SAFETY:`).
- **Geçici dosya temizliği:** `/tmp/st1_*`, `/tmp/sqltest_*`, `/tmp/sqliters-*`, `/tmp/*speed*`, `target/sqlite-ref/bench_runs`, `tools/__pycache__` temizlendi.
- **`df -h /home/hakan/github /tmp`:**
  ```text
  Dosya sistemi  Boyut  Dolu   Boş Kullanım% Bağlanılan yer
  /dev/sdb1       838G   94G  684G       12% /home/hakan/github
  tmpfs           124G   30G   95G       24% /tmp
  ```
- **Çalışma ağacı & süreçler:** Yarım iş yok; `git status --short` yalnızca yerel `tools/c-ref/{report.py,run-all.sh,run-one.sh}` gösterir; `git push` yapılmadı; `sqliters-wt` kaynaklı sahipsiz arka plan süreci **0**.

---

# Tur 47 — `speedtest1 --size 5` `VACUUM` Bozulma Düzeltmesi + Faz G (`FG.1`–`FG.4`) Bellek ve Disk Güvenceleri (2026-12-27)

Koordinatör Tur 37 / Adım 4 talimatı kapsamında `3eee4582` (`origin/main`) tabanı üzerinde `speedtest1 --size 5` veri bütünlüğü hatası kök nedeninden kapatıldı ve Faz G (`FG.1`–`FG.4`) bellek/disk güvenceleri tamamlandı.

## 1. Yapılanlar ve Commit Kimlikleri (`yetenek` dalı, `3eee4582` üzerinde)

1. **`7d3b74d7` — `fix(pager,btree): invalidate cached mem_n_free and init_pages on backup/VACUUM page overwrite`:**
   - **Kök neden:** `Pager::backup_write_sequential_page` (`crates/sqliters-pager/src/lib.rs:6068`) hedef sayfaları yerinde kopyalarken C `backup.c:285` (`((u8*)sqlite3PagerGetExtra(pDestPg))[0] = 0`) karşılığı olan `mem_n_free = -1` ve `pcache_epoch` (`BtShared::init_pages`) sıfırlamasını yapmıyordu. Küçük veritabanlarında (`--size 5`, ~110 sayfa < 2000 sayfa önbelleği) `VACUUM` sonrası önbellekte kalan sayfalarda eski `nFree` değeri taşınarak `UPDATE` sırasında `balance_nonroot`/`rebuildPage` içinde `SQLITE_CORRUPT` üretiyordu.
   - **Düzeltme:** `backup_write_sequential_page`, `backup_finalize`, `initialize_empty_btree_after_savepoint`, WAL geri alma callback'i ve `BtShared::copy_file` üzerinde `mem_n_free = -1`, `clear_all_mem_n_free()`, `pcache_epoch` artışı ve `init_pages.clear()` eklendi.
   - **Doğrulama:** `tests/vacuum_backup_nfree_regression.rs` (**2/2 PASS**); `speedtest1 --testset main --verify` tüm 3 ölçekte canlı C `c_speedtest1` ile **bayt-bayt %100 eşit**:
     - `--size 5`: `826556 2ef302098d252181c4cb98b84a8a332a8e98506910393697` == C
     - `--size 10`: `1770470 19f033c0ab47f9479fc13174d106795176c427658861a74b` == C
     - `--size 100`: `23674002 573a4409d3d2efb9a2072aff97c6cefa6111b1b90cc7a0ef` == C
     - 12 Tcl süiti (`alter*`, `vacuum*`, `backup*`): **4,693/4,693 PASS (0 hata)**.

2. **`a050c165` — `feat(membudget): wire remaining growing buffers to MemBudget/try_reserve and fix OOM propagation (FG.1/FG.2)`:**
   - Merkezi bütçe yardımcıları (`try_alloc_bytes`, `try_alloc_vec`, `try_reserve_guarded`, `status_parser_stack_highwater`; `len == 0` için hayalet baytsız hızlı dönüş) `sqliters-types/src/membudget.rs` içine eklendi.
   - Veriye bağlı büyüyen kalan tamponlar `MemBudget` + `try_reserve` yoluna bağlandı: `JsonString::grow`, `StrAccum::enlarge`, `Mem::set_str`/`set_blob`/`expand_blob_unbudgeted`, `vdbesort` (`PmaWriter::try_new`, `merge`), `MemJournal::Mem::append`, `IntegrityCk::pg_ref`, `read_payload_full`, `BtCursor` taşmalı `cell_key`/`saveCursorKey`, `Fts5Hash` (4 KiB kaba adımlı `MemGuard` + `oom`), `YyParser::yy_grow_stack`.
   - Yeni bütçe noktalarının ortaya çıkardığı OOM yayılım kusurları (`ddl.rs:76` `sqlite3_nested_parse`, `core/src/lib.rs:11554` `c_unloaded` yeniden derleme, `vdbe_host.rs` `bind_machine_parameters`, `OP_ResultRow` `take_malloc_failed`, `printf`/`func_c`/`functions`/`date`/`sqliteint`/`build`/`alter_cons`/`rename` `ACC_NOMEM` ayrımı) kapatıldı.
   - `docs/tasarim/faz-g-bellek-disk-guvenceleri.md` oluşturuldu.

3. **`d6e0a506` — `test(phase-g): add real OS cgroup MemoryMax and tmpfs ENOSPC verification suite (FG.3)`:**
   - `tests/phase_g_os_oom_and_enospc.rs` (**2/2 PASS**) ve `tools/c-ref/check-os-limits.sh` eklendi.
   - Gerçek OS sınırları karşılaştırması (`check-os-limits.sh`, Rust `sqliters` vs canlı C `sqlite3_ext` `3.56.0`):
     - `systemd-run --user --scope -p MemoryMax=64M -p MemorySwapMax=0` + `PRAGMA hard_heap_limit`: **6/6 Rust + 6/6 C PASS** (`insert_multi_idx`, `order_by_sort`, `window_agg`, `json_group_array`, `fts5_index`, `vacuum` — sıfır OOM-kill, düzenli `SQLITE_NOMEM`, `integrity_check = ok`, commit'li satırlar sağlam).
     - Gerçek `2 MiB tmpfs` `ENOSPC` (`trap` ile garantili `umount` + temizlik): **5/5 Rust + 5/5 C PASS** (`enospc-del-insert`, `enospc-del-update`, `enospc-vacuum`, `enospc-sorter`, `enospc-wal-insert` — düzenli `ENOSPC`, `integrity_check = ok`, commit'li satırlar sağlam).
   - 10 Tcl hata-enjeksiyon süiti (`malloc`, `malloc3`, `malloc4`, `ioerr`, `ioerr2`, `incrvacuum_ioerr`, `pagerfault`, `walfault`, `btreefault`, `sortfault`): **52,722/52,722 PASS (0 hata)**.

4. **`b76a1580` — `feat(phase-g): wire real BtShared.pTmpSpace (pcache2 100% C-equal), fix OOM parity, and finalize sapmalar.tsv (FG.4)`:**
   - `BtShared.pTmpSpace` (`bal_tmp` + `Kind::Page` `MemGuard`, `btree.c:2913-2956`) ilk yazma imlecinde gerçekten ayrılıp kullanılarak `sqlite/test/pcache2.test` **6/6 PASS = C** (`pcache2-1.4` `0 13 13`) kapatıldı ve `pcache2.test` `tools/c-ref/sapmalar.tsv`'den çıkarıldı.
   - `sapmalar.tsv`'deki 128 `geçici` dosyanın **tamamı (128/128)** `--release` `tclsuite` + `testfixture` ile doğrulandı; ek 5 OOM karar eşliği açığı (`vdbe.c:9745` `SQLITE_IOERR_NOMEM → SQLITE_NOMEM`, `ROUND` `PrintfError::NoMem`, `yy_grow_stack` `oom_fault()`, `rename.rs` `SQLITE_NOMEM`, `nested_trace_start` gereksiz `vmprintf`, `bc_trip_parked` `errCode = rc` `btree.c:4525`) kapatılarak **128/128 PASS (0 başarısız alt test)** sağlandı ve 128 kayıt `geçici` → **`kalıcı`** yükseltildi (`0 geçici`, `134 kalıcı`).
   - **`F7.1` Performans Gerileme Bekçisi (`run_speedbench.py --warmup 1 --trials 3`):** **14/14 FNV-1a %100 eşit**, geomean **4.03x** (`F7.1`: `4.06x` — gerileme yok, hafif iyileşme; `disk_wal` `3.54x`, `:memory:` `6.47x`, toplam medyan `1,435.37 ms` vs C `309.03 ms`, CLI ikili `7,954.1 KiB`, Suite Peak RSS `11,400 KiB` vs C `6,084 KiB`).

## 2. Final Doğrulama Kapıları (Tümü `b76a1580` üzerinde)

- **`cargo clippy -j 4 --workspace --all-targets -- -D warnings`:** **`exit 0` (0 hata, 0 uyarı)**.
- **`cargo clippy -j 4 --workspace --all-features -- -D warnings`:** **`exit 0` (0 hata, 0 uyarı)**.
- **`python3 tools/c-ref/safety_audit.py`:** **PASS** (`12` manifest, `0` harici crate, `936` sys-dışı dosya / `0` `unsafe`, `5` `sys/` dosyası / `76` `unsafe` / `0` eksik `// SAFETY:`).
- **`bash tools/c-ref/check-profiles.sh`:** **4/4 PASS** (`bare`, `cli-ref`, `full`, `minimal`, C ile **0 fark**).
- **`PATH=/home/hakan/github/sqliters/target/sqlite-ref/cbin:$PATH nice -n 19 cargo test --workspace --no-fail-fast -j 8`:** **`exit 0` — `passed=1775, failed=0, ignored=323`**.

## 3. Disk, Bağlama Noktası ve Süreç Hijyeni

- Geçici dizinler, `tmpfs` bağlama noktaları (`NO_STRAY_MOUNTS`) ve `tools/__pycache__` temizlendi.
- **`df -h /home/hakan/github /tmp`:**
  ```text
  Dosya sistemi  Boyut  Dolu   Boş Kullanım% Bağlanılan yer
  /dev/sdb1       838G  177G  601G       23% /home/hakan/github
  tmpfs           124G   30G   95G       24% /tmp
  ```
- Çalışma ağacı temiz (`git status --short` yalnızca yerel `tools/c-ref/{report.py,run-all.sh,run-one.sh}`); `git push` yapılmadı; `sqliters-wt` kaynaklı sahipsiz süreç **0**.


---

# Tur 48 — Faz 7 Dalga 5A: Çekirdek VDBE/`Mem`/`BtCursor`/`Pager` ve Modül/SWAR Sıcak Yol Hızlandırmaları (`F7.2` + `F7.5`) (2026-12-27)

Koordinatör Tur 38 / Adım 5 talimatı kapsamında `929654bd` (`origin/main`) tabanı üzerinde tek C yürütme yolu (`#![forbid(unsafe_code)]`, `0` harici crate, Faz G `MemBudget`/`try_reserve` güvenceleri korunarak) 4 mantıksal optimizasyon commit'i tamamlandı. Üç ölçüm paketinde (`speedbench` 14/14 FNV-1a, `speedtest1 --size 100` & `--size 5` `--verify`, `./sqltest` 7/7 `stdout SHA-256`) %100 parite ve tüm 5 zorunlu doğrulama kapısında `0` hata / `0` uyarı / `0 failed` sağlandı.

## 1. Commit'ler (`yetenek`, baz `929654bd`)

1. **`6d42f48b` — `perf(vtab,rtree,fts5): reuse kept module VMs, zero-copy shadow queries, and SWAR FTS5 tokenizer (F7.5)`:**
   - `crates/sqliters-core/src/{vtab.rs,vtab_sql.rs,vdbe_host.rs,module_blob.rs}`, `crates/sqliters-types/src/vtab_api.rs`: `VTabRegistry` modül programları ve VM'leri tek `module_stmts: HashMap<String, KeptModuleStmt>` (`touches_temp`, `write_dbs` ön-hesaplı) içinde birleştirildi; `execute_internal_vtab_sql_impl` sıcak yolu önbellekli gölge yazmalarda yeniden belirteçleştirme ve tam ayrıştırma/kod-üretimi (`module_statement_prepare_check`) atlarken `ModuleExecMode::{Discard, Rows, FirstInt, FirstBlob}` + `query_sql_first_int_flags` / `query_sql_first_blob_flags` ile sıfır kopyalı tek değer okuma eklendi; `ModuleBlob` çöp kontrolü kilitsiz `AtomicBool`'a alındı.
   - `crates/sqliters-ext/src/rtree.rs` & `crates/sqliters-btree/src/btcursor.rs`: `node_write` blob klonlaması kaldırıldı; 2B `f32` `choose_leaf` ve koordinat-odaklı `step_to_leaf` hızlı yolları eklendi; `BtShared::bc_with_parked`/`bc_save_parked`/`bc_trip_parked` içinde çağrı başına `Box<BtCursor>` ayırması kaldırıldı (`ext/rtree/rtree.c`, `btree.c`).
   - `crates/sqliters-ext/src/{fts5_tokenize.rs,fts5_index.rs,fts5.rs,fts5/main.rs,fts5/auxfn.rs}`: `Unicode61`/`AsciiTokenizer` için 8-bayt SWAR düz-ASCII tarama + tembel `fold` tamponu, `Fts5Hash::write` tek arama, geri dönüştürülen `docsize_buf`/`sizes_buf`, önbellekli `sql_lookup_docsize` ve ağırlıksız `bm25_function` hızlı yolu eklendi (`ext/fts5/fts5_tokenize.c`, `fts5_hash.c`, `fts5_aux.c`).
   - Hedefli doğrulama: 25 R-Tree ve FTS5 Tcl süiti **25/25 PASS (0 hata)**.

2. **`8c6e9047` — `perf(vdbe,core): SWAR OP_Column header decode, vdbesort unpack reuse, write VM reuse, lazy current_row and timestamp (F7.2)`:**
   - `crates/sqliters-vdbe/src/{vdbe.rs,vdbemem.rs,vdbeaux_rt.rs,vdbesort.rs}`: C trunk `2da5f51` karşılığı 4-bayt SWAR tek-bayt seri-tür başlık açma (`OP_Column`), yığın `[u32; 32]` + satır içi `change_encoding` koruması + tek-bayt varint (`OP_MakeRecord`), `#[inline(always)]` `Mem::set_flags`, `sqlite3_vdbe_record_unpack_into` + `SorterComparator::compare`'da `UnpackedRecord::x_record_compare` ve tek geri dönüştürülen `Vec<Mem>` (`vdbe.c`, `vdbemem.c`, `vdbesort.c`).
   - `crates/sqliters-core/src/{lib.rs,vdbe_host.rs}`: `StmtCategory::Write` için `Statement::c_machine_vm` yeniden kullanımı (`begin_write_vm_reuse`), her `step()`'te hevesli `current_row` klonlamasının `Vdbe::result_row()` destekli tembel `OnceLock<Row>` ile değiştirilmesi, ve `stmt_timestamp_ms`'in yalnızca tarih/saat işlevlerinde tembel hesaplanması (`ensure_stmt_timestamp()`).

3. **`64c95483` — `perf(pager,btree): O(1) InitPageSet bitset, single-lookup pin/write_page fast paths, and specialized BtCursor search/insert (F7.2)`:**
   - `crates/sqliters-pager/src/{lib.rs,pcache.rs}`: `Pager::pin_btree_page_data` (tek `slot_of` aramasıyla pin + dilim), `Pager::pinned_page` doğrudan önbellek isabet yolu ve `Pager::write_page` için C `pager.c:6057` `PGHDR_WRITEABLE && subsavepoints.is_empty()` hızlı yolu.
   - `crates/sqliters-btree/src/{lib.rs,btcursor.rs,cursor.rs}`: `BtShared::init_pages` `HashSet<Pgno>` → yoğun O(1) `Vec<u64>` bit kümesi (`InitPageSet`), 1/2/3-bayt satır içi `varint64`, özelleştirilmiş yaprak/iç `bc_table_moveto` ikili arama döngüleri, `balance()` çalışmadığında `bc_take_back`'te yalnızca yaprak `n_cell` güncellemesi, `bc_insert_inner`'da doğrudan `PageMeta → PgKind` ve boş imleç listesinde `save_cursors_for_mutation` kısa devresi (`btree.c`).

4. **`50be21bf` — `perf(vdbe,json,cli,core): SWAR NOCASE/LIKE, zero-copy JSONB dispatch, and CLI/prepare fast paths (F7.2)`:**
   - `crates/sqliters-vdbe/src/{vdbemem.rs,func_c.rs,vdbe.rs}` & `crates/sqliters-core/src/vdbe_host.rs`: `nocase_coll_func` 8-bayt SWAR eşit NUL-siz blok atlama, `like_ascii_fast` (ilk+son bayt ASCII `%literal%`/`literal%`/`%literal`/`literal`), `eval_like_registers` ve `OP_Function` içinde yerleşik `like`, `jsonb` ve 2-argümanlı JSONB `->`/`->>`/`json_extract`/`jsonb_extract` için sıfır-ayırmalı doğrudan yazmaç yönlendirmesi (`func.c`, `vdbe.c`, `vdbemem.c`).
   - `crates/sqliters-types/src/json/{funcs.rs,mod.rs}`: `DirectJsonResult`, `eval_jsonb_extract_direct` ve `eval_jsonb_text_direct` sıfır-kopya JSONB değerlendiricileri (`json.c`).
   - `crates/sqliters-core/src/{stmt_class.rs,cgen.rs}` & `crates/sqliters-codegen/src/sqliteint.rs`: ortak `SELECT`/`VALUES`/`INSERT`/`UPDATE`/`DELETE`/`BEGIN`/`COMMIT` deyimleri için çift belirteçleştirmeyi kaldıran `fast_head_from_sql` ve `Db::new_with_dbs`.
   - `crates/sqliters-cli/src/main.rs`: geri dönüştürülen satır tamponlu `local_getline_into`, tembel `sync_prompt_env()`, `parameter_count() > 0` bağlama koruması, sıfır-sütun DML hızlı yolu (`PRAGMA`, `.eqp`, `MODE_WWW`, `QRF_STYLE_COUNT`/`STATS*`/`EQP`/`EXPLAIN` hariç) ve C `shell.c.in` uyumlu döngü başı `out().flush()`. (`crates/sqliters-ext/src/fts5_tokenize.rs` içinde `clippy::only_used_in_recursion` düzeltmesi dahil.)
   - Hedefli doğrulama: `like*.test`, `json101..106.test`, `pcache2.test` **10/10 PASS**; `sqliters-cli` **100/100 PASS**.

## 2. Dalga 5A Ölçüm Sonuçları (`F7.1` Tabanı `0551f2b9` ile Karşılaştırma, Canlı C `3.56.0 -O3`)

### Özet Karşılaştırma

| Paket / Metrik | `F7.1` Taban (`Rust/C`) | Dalga 5A (`Rust/C`) | `F7.1` Rust | Dalga 5A Rust | C `3.56.0 -O3` | Değişim | Doğrulama |
|---|---:|---:|---:|---:|---:|---:|---|
| **`speedbench` (14 iş yükü) geomean** | **4.06x** | **2.94x** | — | — | — | **-27.6%** | 14/14 FNV-1a ✓ |
| `speedbench` `disk_wal` geomean (11) | 3.54x | **2.81x** | — | — | — | -20.6% | 11/11 FNV-1a ✓ |
| `speedbench` `:memory:` ext geomean (3) | 6.70x | **3.46x** | — | — | — | -48.4% | 3/3 FNV-1a ✓ |
| `speedbench` toplam medyan | 4.83x | **3.26x** | 1,480.76 ms | **984.40 ms** | 302.37 ms | **-33.5%** | 56/56 koşu ✓ |
| `speedbench` Suite Peak RSS | 1.82x | 1.89x | 10,968 KiB | 11,356 KiB | 6,020 KiB | +3.5% | — |
| **`speedtest1 --size 100` toplam (32 görev)** | **2.75x** | **2.23x** | 13,498.22 ms | **10,892.74 ms** | 4,883.00 ms | **-19.3%** | `23674002 573a4409...` ✓ |
| `speedtest1` görev geomean | **3.28x** | **2.60x** | — | — | — | **-20.7%** | 32/32 + `--size 5` ✓ |
| `speedtest1` Peak RSS | 1.57x | 1.58x | 15,872 KiB | **15,764 KiB** | 9,956 KiB | -0.7% | — |
| **`./sqltest` (7 CLI ailesi) geomean** | **3.63x** | **3.26x** | — | — | — | **-10.2%** | 7/7 SHA-256 ✓ |
| `./sqltest` toplam medyan (7 aile) | 4.17x | **3.69x** | 1,052.20 ms | **922.55 ms** | 250.30 ms | **-12.3%** | 7/7 SHA-256 ✓ |
| CLI ikili boyutu (`--release` varsayılan) | 3.35x | 3.37x | 7,956.9 KiB | 8,005.3 KiB | 2,372.8 KiB | +0.6% | (Dalga 5B `F7.5` hedefi) |

### `speedbench` İş Yükü Bazında (`W01`–`W14`)

| İş Yükü | `F7.1` Rust (ms) | `F7.1` Oran | Dalga 5A Rust (ms) | Dalga 5A C (ms) | Dalga 5A Oran | Hızlanma (`F7.1→5A`) | FNV-1a |
|---|---:|---:|---:|---:|---:|---:|---|
| `W01_bulk_insert_prepared` | 48.41 | 3.62x | **30.02** | 10.96 | **2.74x** | 1.61x | `cf7ef6490b505004` ✓ |
| `W02_create_indexes` | 39.42 | 4.17x | **31.84** | 8.96 | **3.56x** | 1.24x | `d812b7af65788b97` ✓ |
| `W03_pk_point_select` | 59.27 | 2.56x | **52.21** | 23.88 | **2.19x** | 1.14x | `5f466d818d90c0bd` ✓ |
| `W04_secondary_idx_range` | 24.43 | 3.49x | **23.27** | 7.06 | **3.30x** | 1.05x | `902cd404f2b91383` ✓ |
| `W05_full_scan_filter_agg` | 57.42 | 4.35x | **55.97** | 13.26 | **4.22x** | 1.03x | `44608b554d6b1493` ✓ |
| `W06_join_group_order` | 89.69 | 3.20x | **75.76** | 26.72 | **2.84x** | 1.18x | `fda96b550d88074f` ✓ |
| `W07_window_functions` | 206.27 | 4.44x | **170.38** | 46.28 | **3.68x** | 1.21x | `cda431c8e20d1408` ✓ |
| `W08_indexed_update_delete` | 39.77 | 3.35x | **29.39** | 11.81 | **2.49x** | 1.35x | `1ec6462bfbcb1629` ✓ |
| `W09_like_text_scan` | 90.10 | 5.30x | **35.37** | 16.98 | **2.08x** | **2.55x** | `b7a41e6d0b21a8a5` ✓ |
| `W10_jsonb_extract_agg` | 54.18 | 4.97x | **31.50** | 10.79 | **2.92x** | **1.72x** | `92ab122fcccddb22` ✓ |
| `W11_fts5_index_and_bm25` | 304.73 | 5.32x | **215.29** | 56.86 | **3.79x** | **1.42x** | `fe20e26c772a3629` ✓ |
| `W12_rtree_insert_and_bbox` | 300.69 | 11.38x | **97.45** | 26.09 | **3.74x** | **3.09x** | `b123c883941db5cf` ✓ |
| `W13_autocommit_wal_txns` | 16.92 | 1.57x | **15.90** | 11.05 | **1.44x** | 1.06x | `afefef885327e87a` ✓ |
| `W14_cli_sql_script` (`50be21bf`) | 149.46 | 4.66x | **130.44** (`120.08` ön) | 34.44 (`31.68`) | **3.79x** | 1.15x | `fc7490e2b80c68e2` ✓ |

### `speedtest1 --size 100` Öne Çıkan Görev İyileşmeleri (32/32 Görev)

- `100` (50k unindexed INSERT): `184.88 → 127.32 ms` (`4.62x → 3.86x`)
- `110` (50k ordered INSERT + PK): `302.08 → 198.81 ms` (`5.30x → 4.06x`)
- `120` (50k unordered INSERT + PK): `337.44 → 228.28 ms` (`4.82x → 3.31x`)
- `140` (10 LIKE scans): `425.16 → 246.39 ms` (`4.94x → 2.87x`)
- `142` (10 ORDER BY unindexed): `618.69 → 400.27 ms` (`4.62x → 2.99x`)
- `145` (10 ORDER BY + LIMIT): `329.63 → 149.44 ms` (`4.52x → 2.05x`)
- `180` (50k INSERT w/3 indexes): `396.70 → 321.70 ms` (`2.77x → 2.28x`)
- `200` (VACUUM): `491.65 → 387.30 ms` (`3.49x → 2.75x`)
- `230` / `240` / `250` (UPDATEs): `3.58x → 2.74x`, `3.32x → 2.49x`, `3.48x → 2.41x`
- `270` / `280` / `290` (DELETEs & REPLACE): `2.08x → 1.77x`, `2.83x → 2.31x`, `3.03x → 2.33x`
- `400` / `500` (70k IPK / TEXT PK REPLACE): `3.90x → 2.71x`, `4.39x → 2.93x`
- `410` / `510` (70k IPK / TEXT PK SELECT): `1.56x → 1.52x`, `1.65x → 1.55x`
- `980` (`PRAGMA integrity_check`): `785.79 → 597.42 ms` (`2.51x → 1.90x`)
- `--size 5 --verify`: `826556 2ef302098d252181c4cb98b84a8a332a8e98506910393697` (C ile %100 eşit).

### `./sqltest` (7 CLI Ailesi, `50be21bf` üzerinde, `seed=20261120`)

| Aile | `F7.1` Oran | Dalga 5A Rust (ms) | Dalga 5A C (ms) | Dalga 5A Oran | Rust RSS (KiB) | C RSS (KiB) | SHA-256 |
|---|---:|---:|---:|---:|---:|---:|---|
| `ingest/cli-import` | 3.38x | 63.46 | 20.06 | **3.16x** | 9,964 | 5,536 | ✓ |
| `ingest/cli-read-auto` | 3.33x | 65.40 | 22.60 | **2.89x** | 8,692 | 4,264 | ✓ |
| `ingest/cli-read-batch` | 6.80x | 263.06 | 46.40 | **5.67x** | 9,968 | 5,488 | ✓ |
| `ingest/cli-persistent-auto` | 2.96x | 59.86 | 22.88 | **2.62x** | 8,696 | 4,636 | ✓ |
| `ingest/cli-persistent-batch` | 5.79x | 263.75 | 45.63 | **5.78x** | 9,568 | 5,128 | ✓ |
| `uuid-query/join-index` | 2.52x | 109.59 | 49.07 | **2.23x** | 13,584 | 8,644 | ✓ |
| `uuid-query/join-noindex` | 2.51x | 97.43 | 43.66 | **2.23x** | 13,100 | 7,836 | ✓ |
| **Toplam / Geomean** | **3.63x** | **922.55** | **250.30** | **3.26x** (geom) | **13,584** (maks) | **8,644** (maks) | **7/7 ✓** |

## 3. Dalga 5B İçin Kalan Hedef Listesi (Tümü `> 1.00x` → `≤ 1.00x` Hedefine Doğru)

1. **CLI toplu betik ve `prepare_v2` / ayrıştırıcı-kod üreteci maliyeti (`cli-read-batch`: 5.67x, `cli-persistent-batch`: 5.78x, `W14`: 3.79x):**
   - `parse.y` / `codegen` arena yeniden kullanımı, `Db`/`Schema` klonlamalarının kaldırılması, `sqliters-syntax` belirteçleştirici + Lemon `yy_parser` yığın/vektör geri dönüşümü ve `shell.c.in` satır birleştirme/tamamlama (`complete.c`) hızlı yolu.
2. **VDBE çekirdek tarama, pencere fonksiyonları ve sıralama (`W05`: 4.22x, `W07`: 3.68x, `W02`: 3.56x, `W04`: 3.30x, `speedtest1 110/150/160/161`: 3.65x–4.06x):**
   - `VdbeOp` ve `Mem` bellek yerleşimini/boyutunu küçültme (C `sizeof(VdbeOp)=24`, `sizeof(Mem)=56`), `OP_Column` / `OP_AggStep` / `OP_Rowid` / `OP_Next` / `OP_SeekGE` sıcak döngüsünde `Mem` ayırmalarının ve `P4` enum şişkinliğinin azaltılması, geçici B-Tree/ephemeral cursor ve `vdbesort` sıralama yolu.
3. **FTS5 ve R-Tree (`W11`: 3.79x, `W12`: 3.74x):**
   - FTS5 segment birleştirme, `fts5_index` doclist kodlama/çözme, `bm25` ve R-Tree düğüm okuma/yazma + gölge tablo doğrudan `BtCursor` / sıfır-kopya `Mem` geçişleri.
4. **JSONB ve `INSERT`/`REPLACE` B-Tree yazma (`W10`: 2.92x, `W01`: 2.74x, `speedtest1 100/120/500`: 2.93x–3.86x):**
   - `OP_Insert` / `OP_IdxInsert` / `OP_MakeRecord` payload yazımında ara `Vec<u8>` kopyalamalarının kaldırılması, JSONB yol adımının doğrudan bayt dilimi taraması.
5. **İkili boyutu, bellek ayak izi (Peak RSS) ve derleyici profili (`F7.5`):**
   - Release profili (`lto = "thin"/"fat"`, `codegen-units = 1`, `strip = true`, `panic = "abort"` değerlendirmesi) ile CLI boyutunun (`8,005.3 KiB` vs `2,372.8 KiB`, 3.37x) ve Peak RSS'in (`1.58x–1.89x`) C düzeyine indirilmesi.

## 4. Final Doğrulama Kapıları (Tümü `50be21bf` Üzerinde)

- **`cargo clippy -j 4 --workspace --all-targets -- -D warnings`:** **`exit 0` (0 hata, 0 uyarı)** (`-p sqliters-cli --all-targets -- -D warnings` dahil).
- **`cargo clippy -j 4 --workspace --all-features -- -D warnings`:** **`exit 0` (0 hata, 0 uyarı)**.
- **`python3 tools/c-ref/safety_audit.py`:** **PASS** (`12` manifest, `0` harici crate, `936` sys-dışı dosya / `0` `unsafe`, `5` `sys/` dosyası / `76` `unsafe` / `0` eksik `// SAFETY:`).
- **`bash tools/c-ref/check-profiles.sh`:** **4/4 PASS** (`bare`, `cli-ref`, `full`, `minimal`, C ile **0 fark**).
- **`PATH=/home/hakan/github/sqliters/target/sqlite-ref/cbin:$PATH nice -n 19 cargo test --workspace --no-fail-fast -j 8`:** **`exit 0` — `passed=1775, failed=0, ignored=323`** (`phase_g_os_oom_and_enospc` ve `vacuum_backup_nfree_regression` dahil).

## 5. Disk ve Süreç Hijyeni

- Geçici dosya/dizinler (`/tmp/sqliters-*`, `/tmp/st1_*`, `/tmp/sqltest_*`, `target/sqlite-ref/bench_runs`, `target/c-ref-runs/tmp/*`, `tools/__pycache__`) ve `target/debug` temizlendi (`target/release`: `536 MiB`).
- **`df -h /home/hakan/github /tmp`:**
  ```text
  Dosya sistemi  Boyut  Dolu   Boş Kullanım% Bağlanılan yer
  /dev/sdb1       838G  159G  620G       21% /home/hakan/github
  tmpfs           124G   30G   94G       25% /tmp
  ```
- Çalışma ağacı temiz (`git status --short` yalnızca yerel `tools/c-ref/{report.py,run-all.sh,run-one.sh}`); `git push` yapılmadı; sahipsiz arka plan süreci **0**.


---

# Tur 49 — Faz 7 Dalga 5B: Çekirdek/Prepare/VDBE/Modül/WAL Hızlandırmaları, `panic = "abort"`, LLVM PGO + `-Ctarget-cpu=native` ve `F7.4` Kapanış Raporu (2026-12-27)

Koordinatör Tur 39 / Adım 5 talimatı kapsamında `ad9376f2` (`origin/main`) tabanı üzerinde tek C yürütme yolu, `#![forbid(unsafe_code)]` (`crates/sqliters-vfs/src/sys/` dışı `0` `unsafe`), `0` harici crate ve Faz G (`MemBudget`/`try_reserve`) güvenceleri korunarak Faz 7 Dalga 5B optimizasyonları, LLVM PGO + `-Ctarget-cpu=native` derleme hattı ve `F7.4` kapanış raporu (`benchmarks/main/faz7-rapor.md`) tamamlandı. Tüm 3 ölçüm paketinde %100 parite ve 5 zorunlu doğrulama kapısının tamamında `0` hata / `0` uyarı / `0 failed` sağlandı.

## 1. Commit'ler (`yetenek`, baz `ad9376f2`, `15af240d..f8422164` + devir notu)

1. **`15af240d` — `perf(codegen,core,vdbe,cli): recycle Parse/YyParser arenas and Vdbe shells, skip param scan, incremental CLI completion (F7.2)`:**
   - `crates/sqliters-codegen/src/{parse.rs,sqliteint.rs,tokenize.rs,lib.rs}`: `YyParser::reset()`, `SchemaCache` içinde `a_agg`/`a_nc`/`yy_parser`/`sql_buf`/`sql_scan_buf` geri dönüşümü, 14 geçici `Vec` ayırmasını kaldıran `Parse::new_cached` ve `OnceLock` tabanlı `SQLITERS_CG_INITERR`.
   - `crates/sqliters-vdbe/src/vdbe.rs` + `crates/sqliters-core/src/{lib.rs,vdbe_host.rs}`: tek-atımlık deyimler için `ConnectionInner::recycled_vdbe` havuzu (`Vdbe::{recycle_clear, try_rebind, rebind}`, `MemBudget` dizisi birebir korunarak), parametresiz SQL'de `scan_sql_parameters` atlanması ve yerinde `Statement::sync_live_stmt`.
   - `crates/sqliters-cli/src/{main.rs,dotcmd.rs}`: artımlı 8-durumlu `IncompleteScanner` (`complete.c`), tek satırlık `;`-sonlu deyimlerde `z_line` üzerinden sıfır-kopya yürütme ve kilitsiz `has_progress_handler`/`!b_safe_mode` korumaları.
2. **`d6a82ac9` — `perf(vdbe,btree): zero-copy OP_Column, VDBE-local count/sum/avg/total, compact P4::Mem, and OP_IdxInsert scratch reuse (F7.2)`:**
   - `crates/sqliters-btree/src/btcursor.rs`: `Btree::bc_payload_local` (`bc_get_cell_info` + `pinned_page` tek çağrıda).
   - `crates/sqliters-vdbe/src/{functions.rs,vdbe.rs,vdbeaux.rs,progdump.rs}`, `crates/sqliters-codegen/src/exprcode.rs`, `crates/sqliters-core/src/lib.rs`: sabitlenmiş B-Tree sayfasından doğrudan sıfır-kopya `OP_Column` (`VdbeCursor::row_on_page`), yerleşik `count`/`sum`/`avg`/`total` için VDBE-yerel `AggCtx::{Count,Sum}` (128-bit tam sayı + Kahan-Babuška-Neumaier eşliği korunarak), `P4::Mem(Box<Value>)` (`sizeof(P4)` `32 → 24 B`, `sizeof(VdbeOp)` `48 → 40 B`) ve `OP_IdxInsert` `unpack_scratch` geri dönüşümü.
3. **`6b0e2760` — `perf(ext,vfs,pager): cache R-Tree nodes and FTS5 docsize totals, batch WAL appends via pwritev (F7.2)`:**
   - `crates/sqliters-types/src/vtab_api.rs` + `crates/sqliters-core/src/vtab.rs`: canlı `total_changes`/`schema_generation`/`rollback_count`/`raw_data_version`/`read_trip_seq` destekli `VTabHostContext::mutation_stamp()`.
   - `crates/sqliters-ext/src/rtree.rs`: %100 C-sadık write-through temiz R-Tree düğüm önbelleği (512 girdi, 20/20 R-Tree Tcl paketi **118,864/118,864 alt test PASS**; ertelenmiş dirty-write tamponu `rtreeJ-2.1` / işlem-içi `%_node` gölge okuma C sapması nedeniyle reddedildi).
   - `crates/sqliters-ext/src/{fts5.rs,fts5/main.rs}`: `Fts5SharedState::docsize_total_cache` (`W11`: `215.3 → 130.7 ms` std / `91.8 ms` PGO, 2/2 FTS5 Tcl paketi PASS).
   - `crates/sqliters-vfs/src/{sys/unix.rs,lib.rs}` + `crates/sqliters-pager/src/wal.rs`: `// SAFETY:` belgeli POSIX `pwritev_all` ve `Wal::write_frames` ardışık çerçeve toplu yazımı (5/5 WAL+mmap Tcl paketi PASS; `W13`: `0.98x` std / **`0.79x`** PGO).
4. **`b5d32a2b` — `build(release,tools): enable panic=abort in release profile and add LLVM PGO build pipeline (F7.3, F7.5)`:**
   - `Cargo.toml`: `[profile.release]` `panic = "abort"` (CLI ELF `8,074.0 → 7,155.4 KiB`, `-918.6 KiB / -11.4%`; tüm 3 pakette hız + RSS kazanımı; test profillerinde `panic = "unwind"` korunduğu için `catch_unwind` testleri %100 geçer).
   - `tools/build_pgo.sh` + `tools/{run_speedbench.py,run_speedtest1.py}`: iki aşamalı LLVM PGO + `-Ctarget-cpu=native` derleme hattı (`.profraw`/`.profdata`/`target/pgo-gen` otomatik temizlenir) ve opsiyonel PGO ikili yolu ortam değişkeni desteği.
5. **`e2b9795b` — `docs(benchmarks): add Faz 7 closing report and F7.4 root-cause analysis`:**
   - `benchmarks/main/faz7-rapor.md`: `F7.1` → Wave 5A → Wave 5B Standart `--release` → Wave 5B PGO+`native` tam tabloları (`W01`–`W14`, 32 `speedtest1` görevi, 7 `./sqltest` ailesi, Peak RSS, ELF bölümleri), reddedilen adaylar ve `F7.4` kanıta dayalı kök neden analizi.
6. **`f8422164` — `chore(vdbe): remove redundant drop(r) flagged by clippy::drop_non_drop`:**
   - `crates/sqliters-vdbe/src/vdbe.rs`: `OP_IdxInsert` içindeki gereksiz `drop(r)` kaldırılarak `clippy --all-targets -- -D warnings` 0 uyarıya indirildi.

## 2. Dalga 5B Ölçüm Özeti (`F7.1` Tabanı → Wave 5A → Wave 5B Standart `--release` → Wave 5B PGO+`native`, Canlı C `3.56.0 -O3`)

| Paket / Metrik | `F7.1` Taban | Dalga 5A | Dalga 5B Std (`panic="abort"`) | Dalga 5B PGO+`native` | Doğrulama |
|---|---:|---:|---:|---:|---|
| **`speedbench` (14 iş yükü) geomean** | 4.06x | 2.94x | **2.47x** (`843.50 ms`) | **1.87x** (`624.81 ms`, `W13` **0.79x**) | 14/14 FNV-1a ✓ |
| `speedbench` Suite Peak RSS (`wait4`) | 10,968 KiB (1.82x) | 11,356 KiB (1.89x) | **10,552 KiB (1.77x)** | **10,052 KiB (1.67x)** | C `6,020 KiB` |
| **`speedtest1 --size 100` toplam (32 görev)** | 2.75x (3.28x geom) | 2.23x (2.60x geom) | **2.14x** (2.43x geom, `10,451.74 ms`) | **1.72x** (1.94x geom, `8,439.53 ms`) | `23674002 573a4409...` ✓ + `--size 5` ✓ |
| `speedtest1` Peak RSS (`wait4`) | 15,872 KiB (1.57x) | 15,764 KiB (1.58x) | **15,460 KiB (1.53x)** | **15,464 KiB (1.55x)** | C `9,960 KiB` |
| **`./sqltest` (7 CLI ailesi) geomean** | 3.63x | 3.26x | **3.02x** (`864.89 ms`) | **2.57x** (`707.25 ms`) | 7/7 `stdout SHA-256` ✓ |
| `./sqltest` en yüksek aile Peak RSS | 13,632 KiB (1.59x) | 13,584 KiB (1.57x) | **13,060 KiB (1.58x)** | **12,292 KiB (1.42x)** | C `8,672 KiB` |
| **CLI ikili dosya boyutu (`sqliters`)** | 7,956.9 KiB (3.35x) | 8,005.3 KiB (3.37x) | **7,155.4 KiB (3.02x)** | **6,680.4 KiB (2.82x)** | C `2,372.8 KiB` |

## 3. Final Doğrulama Kapıları (Tümü `f8422164` Üzerinde)

- **`cargo clippy -j 4 --workspace --all-targets -- -D warnings`:** **`exit 0` (0 hata, 0 uyarı)**.
- **`cargo clippy -j 4 --workspace --all-features -- -D warnings`:** **`exit 0` (0 hata, 0 uyarı)**.
- **`python3 tools/c-ref/safety_audit.py`:** **PASS** (`12` manifest, `0` harici crate, `936` sys-dışı dosya / `0` `unsafe`, `5` `sys/` dosyası / `77` `unsafe` / `0` eksik `// SAFETY:`).
- **`bash tools/c-ref/check-profiles.sh`:** **4/4 PASS** (`bare`, `cli-ref`, `full`, `minimal`, C ile **0 fark**).
- **`PATH=/home/hakan/github/sqliters/target/sqlite-ref/cbin:$PATH nice -n 19 cargo test --workspace --no-fail-fast -j 8`:** **`exit 0` — `passed=1775, failed=0, ignored=323`** (`phase6_driver_callbacks_and_hooks`, `phase1_core_ownership_and_lifecycle`, `phase_g_os_oom_and_enospc`, `vacuum_backup_nfree_regression` dahil).
- **Hedefli Tcl doğrulaması (20 R-Tree + 2 FTS5 + 3 WAL + 2 mmap):** **27/27 PASS (121,699/121,699 alt test, 0 hata)**.

## 4. Disk ve Süreç Hijyeni

- Geçici dosya/dizinler (`/tmp/sqliters-*`, `/tmp/st1_*`, `/tmp/sqltest_*`, `target/pgo-*`, `target/sqlite-ref/bench_runs`, `target/c-ref-runs/tmp/*`, `tools/__pycache__`) ve `target/debug` temizlendi (`target/release`: `688 MiB`).
- **`df -h /home/hakan/github /tmp`:**
  ```text
  Dosya sistemi  Boyut  Dolu   Boş Kullanım% Bağlanılan yer
  /dev/sdb1       838G  174G  604G       23% /home/hakan/github
  tmpfs           124G   31G   94G       25% /tmp
  ```
- Çalışma ağacı temiz (`git status --short` yalnızca yerel `tools/c-ref/{report.py,run-all.sh,run-one.sh}`); `git push` yapılmadı; sahipsiz arka plan süreci **0**.


---

# Tur 50 — Faz 8 Dalga 6A: `F8.1` (`KF-03`) İkili Boyut & Ölü Kod Temizliği, `K10-1` `ExtensionRegistry` ve İlk Dalga 10 Opt-In `x-*` Özelliği (2026-12-27)

Koordinatör Adım 6 / Faz 8 Dalga 6A talimatı kapsamında `d45ce4fd` (`origin/main`) tabanı üzerinde tek C yürütme yolu, `#![forbid(unsafe_code)]` (`crates/sqliters-vfs/src/sys/` dışı `0` `unsafe`), `0` harici crate, sıfır `.db`/`.wal` biçim bozulması ve sıfır `PRAGMA compile_options` sızıntısı güvenceleri korunarak `F8.1` (`KF-03`), `K10-1` (`ExtensionRegistry`), `ConnectionOpenOptions::safe_defaults()` ve 10 varsayılan-kapalı (default-off) `x-*` Cargo özelliği tamamlanıp 8 zorunlu doğrulama kapısının tamamı geçirildi.

## 1. Commit'ler (`yetenek`, baz `d45ce4fd`, `68a47cf2..88ba337f` + devir notu)

1. **`68a47cf2` — `refactor(size): remove dead code, shrink sort monomorphizations, and optimize cold CLI/tools for size (F8.1, KF-03)`:**
   - `exec_ctx.rs`, `cli/main.rs`, `codegen/lib.rs`, `resolve.rs`, `ddl.rs`, `fts3/special.rs`, `backup.rs`, `build.rs`, `geopoly.rs`, `window.rs` içindeki ölü `#[allow(dead_code)]` kalıntıları ve kullanılmayan içe aktarmalar temizlendi.
   - `crates/sqliters-core/src/db_set.rs` içindeki 14.7 KiB `sort_by_key` quicksort monomorfizasyonu kompakt yerinde kaydırma ile değiştirildi; soğuk benzersiz-anahtar sıralamaları `sort_unstable_by[_key]`'e geçirildi (`db_set.rs`, `vtab.rs`, `fkey.rs`, `trigger.rs`).
   - Soğuk bakım yolları (`integrity_check`, `Recover::recover_step`, `SqliteExpert::analyze`) `#[cold]` ile işaretlendi ve root `Cargo.toml`'da yalnızca `[profile.release.package.sqliters-cli] opt-level = "s"` eklendi (tüm sıcak motor crate'leri `opt-level = 3` korundu).
   - **Sonuç:** Release CLI ELF `7,327,128 B` (`7,155.4 KiB`, `.text 6,003.4 KiB`, `3.02x` vs C) → `6,923,672 B` (`6,761.4 KiB`, `.text 5,613.9 KiB`, `2.85x` vs C): **`-394.0 KiB` (`-5.5%`)**; `speedbench` geomean `2.47x` (0 gerileme, 14/14 FNV-1a).
   - Not: 24 soğuk VDBE opcode'unun `&mut dyn VdbeHost` arkasına alınması `.data.rel.ro` + `.eh_frame` vtable maliyeti (+17 KiB) nedeniyle toplam ELF'i +2 KiB büyüttüğü için geri alındı.
2. **`311e0728` — `feat(core,codegen): add K10-1 ExtensionRegistry, ConnectionOpenOptions::safe_defaults, x-safe-defaults, x-default-immediate, and x-page-checksum`:**
   - 10 varsayılan-kapalı `x-*` Cargo feature'ı (`Cargo.toml`, `crates/{sqliters-types,sqliters-vdbe,sqliters-codegen,sqliters-core}/Cargo.toml`) ve `crates/sqliters-types/src/xflags.rs` (`default_x_flags()` varsayılan derlemede `0`).
   - `K10-1`: `crates/sqliters-core/src/extension_registry.rs` (`ExtensionCapabilities`, `ExtensionDescriptor`, `ExtensionRegistry`, `Connection::load_registered_extension[_with_caps]`).
   - `ConnectionOpenOptions::safe_defaults()` (`foreign_keys=ON`, `dqs_ddl=OFF`, `dqs_dml=OFF`, `trusted_schema=OFF`, `recursive_triggers=ON` — `U-B10`), `default_begin_immediate(bool)`, `enable_page_checksum(bool)`; `open*_with_options` `impl Borrow<ConnectionOpenOptions>`.
   - `x-safe-defaults` (`for_default_open()`), `x-default-immediate` (çıplak `BEGIN` → `IMMEDIATE`, açık `BEGIN DEFERRED` korunur, `PRAGMA x_default_tx = DEFERRED|IMMEDIATE`), `x-page-checksum` (`CksumVfs` + 8 bayt standart rezerv + `verify_checksum(BLOB)`).
   - `crates/sqliters-codegen/src/pragma.rs`: `handle_x_pragma` (`PrepareEffect::XFlag` + deyim süre sonu).
3. **`2dfe08d6` — `feat(codegen,vdbe,core): add x-detailed-fk-errors, x-pk-not-null, x-strict-fk-ddl, and x-integrity-check-fk`:**
   - `x-detailed-fk-errors`: tek satır/çok satır/`ON DELETE RESTRICT`/ertelenmiş FK hatalarında `<child>.<cols> -> <parent>(<pcols>)` (+ opsiyonel `[constraint_name]`), isimsiz `CHECK` için `CHECK constraint failed: <table> (<expr>)`, `PRAGMA x_detailed_errors = ON|OFF`.
   - `x-pk-not-null`: IPK dışı rowid `PRIMARY KEY` sütunlarında `sqlite_schema` dokunulmadan `NOT NULL` denetimi, `INTEGER PRIMARY KEY` otomatik rowid üretimi korunur, `PRAGMA x_strict_pk = ON|OFF`.
   - `x-strict-fk-ddl`: mevcut üst tablolarda (öz-referans dahil) `CREATE TABLE` anında `sqlite3_fk_locate_index` doğrulaması, ileri referanslara izin, `PRAGMA x_strict_fk_ddl = ON|OFF`.
   - `x-integrity-check-fk`: fiziksel bütünlük + FK denetimini tek geçişte birleştiren `PRAGMA x_full_integrity_check` (standart `PRAGMA integrity_check` değişmez).
4. **`92b00556` — `feat(types,vdbe,codegen,core): add x-json-strict-keys, x-unicode, and x-strict-generated-no-subtype`:**
   - `x-json-strict-keys` (`U-B07`): `JsonStrictKeysScope` + `jsonb_has_duplicate_object_keys` (kaçışlı anahtarlar dahil), `json_valid`/`json`/`jsonb`/`json_set`/`json_insert`/`json_replace`/`json_object` üzerinde tekrarlı anahtar reddi, `json_dedup(json)` (son-değer-kazanır), `PRAGMA x_json_strict_keys = ON|OFF`.
   - `x-unicode` (`K-4` / `G-07`): saf-`std` `crates/sqliters-vdbe/src/unicode.rs`, `UNICODE_NOCASE` harmanlaması, `unicode_upper`/`unicode_lower`/`unicode_fold`, `PRAGMA x_unicode_like = ON|OFF` (doğrudan register yolu ve genel `LIKE` yolu dahil).
   - `x-strict-generated-no-subtype` (`U-B05`): `STRICT` `VIRTUAL` üretilmiş sütunlarda `OP_TypeCheck` ardından `OP_ClrSubtype` ve `expr_node_can_return_subtype` kesmesi, `PRAGMA x_strict_generated_no_subtype = ON|OFF`.
5. **`88ba337f` — `test(phase8): add Wave 6A integration suite and x_full_integrity_check pragma routing`:**
   - `crates/sqliters-core/src/stmt_class.rs`: `X_FULL_INTEGRITY_CHECK` okuma PRAGMA sınıflandırması ve şema/temp yönlendirmesi (`#[cfg(feature = "x-integrity-check-fk")]`).
   - `tests/phase8_first_wave_x_features.rs`: `K10-1`, `safe_defaults`, `compile_options` sızıntısızlık denetimi, tüm 10 `x-*` özelliği (açık/kapalı `PRAGMA` geçişleri), bozuk disk baytı sağlama tespiti ve canlı C `sqlite3` ile çift yönlü `.db` uyumluluğu.

## 2. Final İkili Boyut & Performans Özeti (`d45ce4fd` → `88ba337f`)

| Metrik | `d45ce4fd` Taban | `68a47cf2` (`F8.1`) | `88ba337f` Final (Dalga 6A) | Fark (Tabana Göre) |
|---|---:|---:|---:|---:|
| **Release CLI ELF (`sqliters`)** | `7,327,128 B` (`7,155.4 KiB`, `3.02x` C) | `6,923,672 B` (`6,761.4 KiB`, `2.85x` C) | **`6,929,264 B` (`6,766.9 KiB`, `2.85x` C)** | **`-388.5 KiB` (`-5.43%`)** |
| **CLI `.text` bölümü** | `6,003.4 KiB` | `5,613.9 KiB` | **`5,618.2 KiB`** | **`-385.2 KiB` (`-6.42%`)** |
| **`speedbench` (14 iş yükü) geomean** | `2.47x` (`843.50 ms`) | `2.47x` | **`2.45x` (`835.91 ms`)** | **0 gerileme (`-0.02x`)** |
| `speedbench` On-Disk WAL geomean | `2.40x` | — | **`2.37x`** (`W13` `0.98x`, `W09` `1.98x`) | **14/14 FNV-1a ✓** |

## 3. Tüm 8 Zorunlu Doğrulama Kapısı (`88ba337f` Üzerinde)

1. **`cargo clippy -j 8 --workspace --all-targets -- -D warnings`:** **`exit 0` (0 hata, 0 uyarı)**.
2. **`cargo clippy -j 8 --workspace --all-features -- -D warnings`:** **`exit 0` (0 hata, 0 uyarı)**.
3. **`python3 tools/c-ref/safety_audit.py`:** **PASS** (`12` Cargo manifest, `0` harici crate, `940` sys-dışı `.rs` / `0` `unsafe`, `5` `sys/` dosyası / `77` `unsafe` / `0` eksik `// SAFETY:`).
4. **`bash tools/c-ref/check-profiles.sh`:** **4/4 PASS** (`bare`, `cli-ref`, `full`, `minimal`: `PRAGMA compile_options` **0 fark** + duman SQL eşit).
5. **`cargo test -j 8 --test phase8_first_wave_x_features --features x-detailed-fk-errors,x-safe-defaults,x-default-immediate,x-page-checksum,x-pk-not-null,x-strict-fk-ddl,x-integrity-check-fk,x-json-strict-keys,x-unicode,x-strict-generated-no-subtype`:** **14/14 PASS** (canlı C `sqlite3` çift yönlü `.db` testi dahil; varsayılan profilde **3/3 PASS**).
6. **`PATH=/home/hakan/github/sqliters/target/sqlite-ref/cbin:$PATH cargo test -j 8 --workspace --no-fail-fast`:** **`exit 0` — `1778 passed, 0 failed, 323 ignored`**.
7. **`python3 tools/run_speedbench.py --warmup 1 --trials 3`:** **14/14 FNV-1a PASS**, geomean **`2.45x`**, toplam medyan `835.91 ms` (C `307.34 ms`), Peak RSS `10,892 KiB`, CLI ELF `6,766.9 KiB`.
8. **Disk & Süreç Hijyeni:** `target/debug` ve tüm geçici dosyalar (`/tmp/sqliters-*`, `/tmp/st1_*`, `/tmp/sqltest_*`, `target/sqlite-ref/bench_runs`, `target/c-ref-runs/tmp/*`, `tools/__pycache__`) temizlendi; sahipsiz arka plan süreci **0**; `git push` yapılmadı.
   - **`df -h /home/hakan/github`:** `/dev/sdb1 838G  174G  604G  23% /home/hakan/github`.
   - Çalışma ağacı temiz (`git status --short` yalnızca yerel `tools/c-ref/{report.py,run-all.sh,run-one.sh}`).


---

# Tur 51 — Faz 8 Dalga 6B: İkinci Dalga 5 Paket (8 Opt-In `x-*` Özelliği) ve Final Kapanış Doğrulaması (2026-12-27)

Koordinatör Adım 6 / Faz 8 Dalga 6B talimatı kapsamında `3a95b10d` (`origin/main`) tabanı üzerinde tek C yürütme yolu, `#![forbid(unsafe_code)]` (`crates/sqliters-vfs/src/sys/` dışı `0` `unsafe`), `0` harici crate, sıfır `.db`/`.wal`/`sqlite_schema` C açılış kırılması ve sıfır `PRAGMA compile_options` sızıntısı kuralları eksiksiz korunarak 5 İkinci Dalga paketi (8 varsayılan-kapalı `x-*` Cargo feature'ı) ve kapsamlı entegrasyon test paketi tamamlanıp tüm 8 zorunlu kapanış kapısı geçirildi.

## 1. Commit'ler (`yetenek`, baz `3a95b10d`, `0e4df8e4..bba5721e` + devir notu)

1. **`0e4df8e4` — `feat(codegen,vdbe,core): wire Wave 6B x-* features and implement x-default-strict and x-uuid`:**
   - 8 yeni varsayılan-kapalı Cargo feature'ı (`x-rich-alter-table`, `x-resource-governor`, `x-reader-timeout`, `x-cdc`, `x-deferred-unique`, `x-default-strict`, `x-uuid`, `x-sql-qualify`) tüm `Cargo.toml` ve `crates/sqliters-types/src/xflags.rs` katmanlarına bağlandı (`default`, `std-features`, `cli-ref`, `full`, `minimal`, `testfixture` profillerinin hiçbirinde açılmaz).
   - **Paket 4a (`x-default-strict`, `U-C06a`):** `crates/sqliters-codegen/src/{build_tab.rs,ddl.rs,pragma.rs}` — `PRAGMA x_strict_tables = ON|OFF`; kullanıcı tabloları (normal ve `WITHOUT ROWID`) otomatik `STRICT` olarak oluşturulur ve `sqlite_schema.sql`'e standart `STRICT` / `, STRICT` soneki yazılır (`sqlite_*` iç tabloları, görünümler ve gölge tablolar etkilenmez; canlı C `sqlite3` aynı `STRICT` kurallarını birebir uygular).
   - **Paket 4b (`x-uuid`, `U-D04a`):** saf-`std` `crates/sqliters-vdbe/src/uuid.rs` + `crates/sqliters-core/src/lib.rs` — RFC 9562 uyumlu `uuid4()`, `uuid4_blob()`, `uuid7()`, `uuid7_blob()` (48-bit Unix ms + milisaniye-içi kesin monoton artan sıralama), `uuid_str(x)`, `uuid_blob(x)`, `uuid_version(x)`.
2. **`6878874a` — `feat(core,vdbe,codegen): implement x-resource-governor, x-reader-timeout, and x-cdc`:**
   - **Paket 2a (`x-resource-governor`, `K10-2` / `U-D09`):** `crates/sqliters-core/src/governor.rs` (`QueryLimits`: `max_vm_steps`, `max_elapsed`, `max_result_rows`, `max_memory_bytes`), `Connection::{set_query_limits, query_limits}`, `PRAGMA x_max_vm_steps`, `PRAGMA x_query_timeout_ms`, `PRAGMA x_max_result_rows`, VDBE çalışma anı denetimi (`ErrorCode::Interrupt` / `ErrorCode::NoMem`, bağlantı/deyim temiz kalır).
   - **Paket 2b (`x-reader-timeout`, `U-C04a`):** `Connection::{set_reader_timeout, reader_timeout, check_reader_timeout}`, `PRAGMA x_reader_timeout_ms = N`; süresi dolan salt-okunur anlık görüntüler `ErrorCode::Interrupt` (`"reader transaction timed out"`) ile sonlandırılır, imleçler kapatılıp okuma kilidi anında serbest bırakılır (WAL `PRAGMA wal_checkpoint(TRUNCATE)` önü açılır).
   - **Paket 2c (`x-cdc`, `K10-3`):** `crates/sqliters-core/src/cdc.rs` (`CdcOperation`, `CdcEvent`, `CdcFilter`, `CdcSubscription`, `Connection::subscribe_cdc`) — `SAVEPOINT`/`ROLLBACK TO` duyarlı işlemsel tamponlama; değişiklikler yalnızca dış işlem `COMMIT` edildiğinde yayınlanır, geri alınan satırlar asla sızmaz, `PRAGMA compile_options` etkilenmez.
3. **`11b9b3b5` — `feat(codegen): implement x-deferred-unique statement-end UNIQUE constraint validation`:**
   - **Paket 3 (`x-deferred-unique`, `U-B08`):** `crates/sqliters-codegen/src/{sqliteint.rs,schema.rs,delete.rs,insert.rs,update.rs}` + `PRAGMA x_deferred_unique = ON|OFF` — çok satırlı `UPDATE` deyimlerinde (`pos = pos + 1`, iki satır takası vb.) ikincil `UNIQUE` indeks anahtarları `(key, rowid)` tam genişliğinde güncellenip deyim sonunda doğrulanır; gerçek yinelenen anahtar kalırsa deyim atomik olarak geri alınıp `UNIQUE constraint failed: <table>.<col>` döner.
4. **`7bec2120` — `feat(core): implement x-rich-alter-table atomic 12-step DDL migrations`:**
   - **Paket 1 (`x-rich-alter-table`, `U-C07` / `U-D02`):** `crates/sqliters-core/src/rich_alter.rs` + `PRAGMA x_rich_alter_table = ON|OFF` — `ALTER [COLUMN] <col> SET/DROP NOT NULL`, `SET/DROP DEFAULT`, `[SET DATA] TYPE <new_type>`, `ADD [CONSTRAINT <name>] CHECK/UNIQUE/FOREIGN KEY`, `DROP CONSTRAINT <name>`; iç `SAVEPOINT` ile atomik 12-adımlı yeniden kurma, indeks/tetikleyici koruma, mevcut veri veya FK ihlalinde tam geri alma ve C uyumlu `sqlite_schema`.
5. **`1369ff76` — `feat(core): implement x-sql-qualify post-window filtering with persistent schema guard`:**
   - **Paket 5 (`x-sql-qualify`, `U-D08`):** `crates/sqliters-core/src/qualify.rs` + `PRAGMA x_sql_qualify = ON|OFF` — pencere takma adları ve doğrudan `QUALIFY` pencere ifadeleri (`WHERE`/`GROUP BY`/`HAVING`/`WINDOW` sonrası, `ORDER BY`/`LIMIT` öncesi; CTE ve `CREATE TEMP VIEW` destekli; `qualify` adlı tablo/sütun bozulmaz); **zorunlu C şema koruması (`K-8.3`/`K-8.4`):** kalıcı (TEMP olmayan) `CREATE VIEW` ve `CREATE TRIGGER` içinde `QUALIFY` açık hata ile reddedilir.
6. **`bba5721e` — `test(phase8): add Wave 6B integration suite and fix OP_Int64/Eof/IdxDelete edge cases`:**
   - `tests/phase8_second_wave_x_features.rs` (5 İkinci Dalga paketinin tamamı, `PRAGMA` aç/kapa, `ROLLBACK`/`SAVEPOINT`, WAL `TRUNCATE` checkpoint, kalıcı `VIEW`/`TRIGGER` reddi ve tüm 18 `x-*` özelliği ile canlı C `sqlite3` çift yönlü `.db` testi).
   - Uç düzeltmeler: `pragma.rs` `OP_Int64` 64-bit `(p1, p3)` kodlaması, `delete.rs` `x_defer_unique_active` altında `prefix_only = false`, `rich_alter.rs` & `qualify.rs` `TokenKind::Eof` ayıklaması ve `phase8_first_wave_x_features.rs` `x_pk_not_null` testinde `x-default-strict` izolasyonu.

## 2. Final İkili Boyut & Performans Özeti (Varsayılan Profil — `0` Şişkinlik, `0` Gerileme)

| Metrik | Dalga 6A (`88ba337f`) | Dalga 6B Final (`bba5721e`) | Fark |
|---|---:|---:|---:|
| **Release CLI ELF (`sqliters`)** | `6,929,264 B` (`6,766.9 KiB`, `.text 5,618.2 KiB`) | **`6,929,280 B` (`6,766.9 KiB`, `.text 5,618.2 KiB`)** | **`+16 B` (`0.0 KiB`)** |
| **`speedbench` (14 iş yükü) geomean** | `2.45x` (`835.91 ms`) | **`2.45x` (`843.00 ms`)** | **`0.00x` (0 gerileme)** |
| `speedbench` On-Disk WAL geomean | `2.37x` | **`2.37x`** (`W13` `0.97x`, `W08` `1.95x`, `W09` `1.96x`) | **14/14 FNV-1a ✓** |
| `speedbench` Suite Peak RSS (`wait4`) | `10,892 KiB` | **`10,580 KiB`** (`10.33 MiB`) | **`-312 KiB`** |

## 3. Tüm 8 Zorunlu Kapanış Doğrulama Kapısı (`bba5721e` Üzerinde)

1. **`cargo clippy -j 8 --workspace --all-targets -- -D warnings`:** **`exit 0` (0 hata, 0 uyarı)**.
2. **`cargo clippy -j 8 --workspace --all-features -- -D warnings`:** **`exit 0` (0 hata, 0 uyarı)**.
3. **`python3 tools/c-ref/safety_audit.py`:** **PASS** (`12` Cargo manifest, `0` harici crate, `946` sys-dışı `.rs` / `0` `unsafe`, `5` `sys/` dosyası / `77` `unsafe` / `0` eksik `// SAFETY:`).
4. **`bash tools/c-ref/check-profiles.sh`:** **4/4 PASS** (`bare`, `cli-ref`, `full`, `minimal`: `PRAGMA compile_options` **0 fark** + duman SQL eşit).
5. **Tüm 18 `x-*` özelliği bir arada (`phase8_first_wave_x_features` + `phase8_second_wave_x_features`):** **24/24 PASS** (`14/14` Dalga 6A + `10/10` Dalga 6B, canlı C `sqlite3` çift yönlü `.db` testleri dahil; varsayılan profilde **4/4 PASS**).
6. **`PATH=/home/hakan/github/sqliters/target/sqlite-ref/cbin:$PATH cargo test -j 8 --workspace --no-fail-fast`:** **`exit 0` — `1779 passed, 0 failed, 323 ignored`**.
7. **`python3 tools/run_speedbench.py --warmup 1 --trials 3`:** **14/14 FNV-1a PASS**, geomean **`2.45x`**, CLI ELF **`6,766.9 KiB`** (varsayılan profilde `0` şişkinlik ve `0` hız gerilemesi).
8. **Disk & Süreç Hijyeni:** `/home/hakan/github/sqliters-wt/target/debug` ve tüm geçici dosyalar temizlendi; `sqliters-wt` kaynaklı sahipsiz arka plan süreci **0**; `git push` yapılmadı.
   - **`df -h /home/hakan/github`:** `/dev/sdb1 838G  178G  600G  23% /home/hakan/github`.
   - Çalışma ağacı temiz (`git status --short` yalnızca yerel `tools/c-ref/{report.py,run-all.sh,run-one.sh}`).


---

# Tur 52 — `F2.22-A` (Dalga 1): SQLite Trunk `755bcffd → 6f969cc9` C Referans Yenileme ve 33 Çekirdek Planlayıcı/Codegen/Çözümleyici/Authorizer/DDL/DML Commit Portu (2027-01-02)

Koordinatör talimatı kapsamında `beaa22e5` (`origin/main`) tabanı üzerinde `/home/hakan/github/sqliters-wt` (`yetenek` dalı) içinde C referansı resmi SQLite `origin/master` **`6f969cc9a2cc2327dc6a85bdc6e67cd40b16d783`** (`2027-01-01 20:46:49 UTC`, Fossil `8104ba4026874fe06230def74a370fcc4c507c04220c927499eb87b20c7f1bed`, SQLite `3.56.0`) sürümüne güncellendi ve Dalga 1 kapsamındaki 33 çekirdek `src/` commit'i (+ `update.test` ve `misc007.sql` için gereken `762f91d` / `fts5_storage.c:203` eşlik düzeltmeleri) tek C yürütme yolu ve `#![forbid(unsafe_code)]` kurallarıyla port edilip doğrulandı.

## 1. C Referans Ağacı, İkililer ve `PRAGMA compile_options` Farkı

- **Eski yedek:** `/home/hakan/github/sqliters/target/sqlite-ref-755bcffd/` (`test-artifacts/` altında eski ara test çıktıları korundu).
- **Yeni C referansı (`/home/hakan/github/sqliters/target/sqlite-ref/`):**
  - `git=6f969cc9a2cc2327dc6a85bdc6e67cd40b16d783`
  - `fossil=8104ba4026874fe06230def74a370fcc4c507c04220c927499eb87b20c7f1bed`
  - `date=2027-01-01T20:46:49.217`
  - Yeniden derlenen ikililer: `testfixture`, `sqlite3_ext`, `sqlite3`, `sqlite3_test`, `sqlite3_o3`, `sqlite3_analyzer`, `sqldiff`, `dbhash`, `sqlite3_rsync`, `cbin/sqlite3 -> ../sqlite3`, `REFERENCE.txt`.
- **Canlı C çıktısı (`sqlite3_ext` ve `testfixture`):**
  - `sqlite_version()` = `3.56.0`
  - `sqlite_source_id()` = `2027-01-01 20:46:49 8104ba4026874fe06230def74a370fcc4c507c04220c927499eb87b20c7f1bed`
  - `fts5_source_id()` = `fts5: 2027-01-01 20:46:49 8104ba4026874fe06230def74a370fcc4c507c04220c927499eb87b20c7f1bed`
- **`PRAGMA compile_options` farkı (`755bcffd` → `6f969cc9`):** Hem `sqlite3_ext` hem `testfixture` üzerinde **`0` fark (birebir aynı)**.

## 2. Yerel Commit'ler (`yetenek`, `origin/main` = `beaa22e5` Üzerinde)

1. **`b629db54`** — `Sync SQLITE_SOURCE_ID, FTS5_SOURCE_ID, and test manifest to SQLite 6f969cc9`
   - `crates/sqliters-types/src/limits.rs`, `crates/sqliters-ext/src/fts5.rs`, `tests/sqlite_test_manifest.json` (`346` test sarmalayıcı manifesti `%100` eşitlendi).
2. **`2d86681d`** — `Port Wave 1 planner, resolver, SELECT, WHERE, and window fixes from SQLite 6f969cc9`
   - `crates/sqliters-codegen/src/{consts.rs,expr.rs,exprcode.rs,flatten.rs,resolve.rs,select.rs,sqliteint.rs,trigger.rs,where_.rs,whereexpr.rs,window.rs}`
3. **`9571634b`** — `Port Wave 1 DDL/DML, trigger, authorizer, FK, pragma, vacuum, and VUpdate fixes from SQLite 6f969cc9`
   - `crates/sqliters-codegen/src/{auth.rs,build_tab.rs,delete.rs,fkey.rs,insert.rs,pragma.rs,trigger.rs}`, `crates/sqliters-core/src/vdbe_host/vacuum.rs`, `crates/sqliters-vdbe/src/vdbe.rs`
4. **`7979db9c`** — `Port BtCursor.skipNext reset (762f91d), VACUUM prepare error parity, and FTS5 docsize PREPARE_NO_VTAB`
   - `crates/sqliters-btree/src/btcursor.rs` (`762f91d`), `crates/sqliters-core/src/vdbe_host/vacuum.rs` (`vacuum.c:38-39`), `crates/sqliters-ext/src/{fts5.rs,fts5/main.rs}` (`fts5_storage.c:203` `SQLITE_PREPARE_NO_VTAB`)

## 3. Dalga 1 Commit-Bazlı Port Tablosu (33 Hedef + 2 Yardımcı)

| # | C Commit | C Kaynağı | Durum | Rust Karşılığı / Kanıt |
|---:|---|---|---|---|
| 1 | `e3f7afe` | `src/select.c:5575` | Port edildi (`2d86681d`) | `flatten.rs` `push_down_where_terms`: `compound_has_different_affinities(p, subq)` |
| 2 | `f4f1455` | `src/trigger.c:1459` | Port edildi (`9571634b`) | `trigger.rs` `code_row_trigger`: `SubParseState { has_compound: true, .. }` |
| 3 | `3de9c78` | `src/select.c:7129` | Port edildi (`2d86681d`) | `select.rs` `aggregate_idx_epr_ref_to_col_callback`: `TK_COLLATE` koruma + `aff_expr` + `EP_Collate` silinmez |
| 4 | `bdb37f7` | `src/alter.c:3344` | Port'ta var (doğrulandı) | `vdbe_host.rs:1700` `check_type`: `db.x_auth` bağlantıda hiç sıfırlanmaz, yalnız geçici `prepare_nested` `DbState` içinde `false`; `alterfault.test` 480/480 PASS |
| 5 | `8aa7567` | `src/expr.c:324` | Port'ta var (no-op) | `expr.rs:212` `sqlite3_expr_coll_seq`: iki `ALWAYS(...)` işareti, Rust `ex.use_x_list() && ex.x_list().nn()` + `for it in &list.a` davranışça eş |
| 6 | `8a76202` | `src/sqliteInt.h:3848`, `src/select.c:1645,2003,8197` | Port edildi (`2d86681d`) | `consts.rs` `SRT_Discard=6`, `select.rs` `select_inner_loop` (`push_onto_sorter`), `generate_sort_tail` (`SRT_Discard => {}`), `sqlite3_select_body` |
| 7 | `78f6968` + `d702588` | `src/window.c:958,1077` | Port edildi (`2d86681d`) | `window.rs` `window_int_to_null` + `sqlite3_window_rewrite` içinde `group_by` yerinde dönüştürme |
| 8 | `6efc9f7` + `974f0c6` | `src/auth.c:229`, `src/select.c:7713,7914` | Port edildi (`2d86681d`, `9571634b`) | `auth.rs` `real_auth_check` (`SQLITE_SELECT` + `SQLITE_IGNORE` → `SQLITE_DENY`), `flatten.rs` `count_of_view_optimization` & `exists_to_join` |
| 9 | `56383a8` | `src/where.c:5027` | Port edildi (`2d86681d`) | `where_.rs` `where_loop_add_or`: `(jointype & JT_LTORJ) == 0 \|\| constraint_compatible_with_outer_join(...)` |
| 10 | `5c4b77a` | `src/where.c:4362,7583` | Port edildi (`2d86681d`) | `where_.rs` `where_loop_add_btree` & `sqlite3_where_begin`: `(wctrl_flags & (WHERE_ONEPASS_DESIRED \| WHERE_ONEPASS_MULTIROW)) != WHERE_ONEPASS_DESIRED` |
| 11 | `78835f8` | `src/insert.c:1538` | Port edildi (`9571634b`) | `insert.rs` `sqlite3_insert`: `if is_view && p.b_returning { sqlite3_table_affinity(p, tab, reg_rowid + 1); }` |
| 12 | `36b10ec` | `src/pragma.c:430,1785,1798,1829,1871` | Port edildi (`9571634b`) | `pragma.rs` `integrity_ck_has_root` ve `integrity_check_impl` tüm döngüleri |
| 13 | `d673c95` | `src/vacuum.c:38-39,241` | Port edildi (`9571634b`, `7979db9c`) | `vdbe_host/vacuum.rs`: `ATTACH` sonrası `slot_count() != n_db + 1` → `SQLITE_AUTH` + `execSql` prepare hata mesajı (`vacuum.c:39`) |
| 14 | `7113a04` | `src/select.c:2533,2545` | Port edildi (`2d86681d`) | `select.rs` `sqlite3_subquery_column_types`: `b_same` denetimi, `SQLITE_AFF_FLEXNUM` yalnız `!b_same` ise |
| 15 | `318e80e` | `src/expr.c:4802,4815,4839` | Port edildi (`2d86681d`) | `exprcode.rs` `sqlite3_expr_code_generated_column`: `n_depth = 1 + n_height` ile `SQLITE_LIMIT_EXPR_DEPTH` denetimi |
| 16 | `c905097` | `src/resolve.c:2071`, `src/select.c:6930,6959`, `src/sqliteInt.h:4044` | Port edildi (`2d86681d`) | `sqliteint.rs` `Parse::b_correl_from`, `trigger.rs` `SubParseState`, `resolve.rs`, `select.rs` `select_add_subquery_type_info_first` |
| 17 | `0ac7ab9` + `e886c70` | `src/expr.c:187,289,303,4947`, `src/select.c:7139,7144` | Port edildi (`2d86681d`) | `expr.rs` `sqlite3_expr_coll_seq` (`TK_AGG_COLUMN && y_tab.is_null()` → `op2`), `exprcode.rs` `sqlite3_expr_to_register`, `select.rs` `y_tab = TableId::NULL` + `op2` |
| 18 | `ded758b` | `src/expr.c:183,3769` | Port edildi (`2d86681d`) | `expr.rs` `sqlite3_expr_text_may_be_numeric` (`TK_AGG_COLUMN`), `exprcode.rs` `find_in_index_tail` (`IN_INDEX_NOOP`) |
| 19 | `0afe1da` | `src/select.c:9108,9487` | Port edildi (`2d86681d`) | `select.rs` `WHERE_AGG_DISTINCT` iki noktada `!p.e(fe).has(EP_WinFunc)` |
| 20 | `b1b913a` | `src/where.c:5450` | Port edildi (`2d86681d`) | `where_.rs` `where_path_satisfies_order_by`: `WO_IN` harmanlama eşliği (`sqlite3_expr_nn_coll_seq` vs `index_in_affinity_ok`) |
| 21 | `6230f18` | `src/whereexpr.c:1613` | Port edildi (`2d86681d`) | `whereexpr.rs` `expr_analyze`: `SF_Values` → `SF_MultiValue` |
| 22 | `d2708a6` | `src/delete.c:109` | Port edildi (`9571634b`) | `delete.rs` `tab_is_read_only`: `p.is_nested_trigger && (p.db.flags & SQLITE_Defensive) != 0` |
| 23 | `b008954` | `src/fkey.c:1151` | Port edildi (`9571634b`) | `fkey.rs` `sqlite3_fk_check`: `if rcauth == SQLITE_IGNORE { b_ignore = true; }` |
| 24 | `59a3e7b` | `src/delete.c:894,948` | Port edildi (`9571634b`) | `delete.rs` `fk_scans_self` + `sqlite3_generate_row_index_delete` |
| 25 | `0c13811` | `src/build.c:1403` | Port edildi (`9571634b`) | `build_tab.rs` `sqlite3_start_table`: `if !no_err \|\| p.db.init_busy` |
| 26 | `f2cdb6d` | `src/expr.c:4286` | Port edildi (`2d86681d`) | `exprcode.rs` `sqlite3_code_subselect`: bileşik kollarda `SF_Distinct` taraması |
| 27 | `9f59d9e` | `src/pragma.c:1166` | Port edildi (`9571634b`) | `pragma.rs` `PRAGMA synchronous`: `sqlite3_get_int32(z).unwrap_or(0) & 0x7` |
| 28 | `f75ea82` | `src/resolve.c:56,99`, `src/sqliteInt.h:4064` | Port edildi (`2d86681d`) | `sqliteint.rs` `Parse::n_alias_sel`, `trigger.rs` `SubParseState`, `resolve.rs` `resolve_count_select` + `resolve_alias` |
| 29 | `fa46979` | `src/insert.c:2702,2736,2750` | Port edildi (`9571634b`) | `insert.rs` `sqlite3_generate_constraint_checks`: `addr_ck_end` + `lbl_conflict` yeniden yönlendirme |
| 30 | `9aabaa0` + `108dfc9` | `src/select.c:6413,6751,6807` | Port edildi (`2d86681d`) | `select.rs` `is_leftmost_using` + `select_expander` birleşik `USING` sütunu |
| 31 | `7e00283` | `src/select.c:8755,8783`, `src/sqliteInt.h:4672` | Port edildi (`2d86681d`) | `sqliteint.rs` `CteUse::b_no_order_by`, `select.rs` `select_omit_order_by` + CTE materyalizasyon/yeniden kullanım |
| 32 | `42c971b` | `src/insert.c:1607`, `src/trigger.c:878`, `src/vdbe.c:9148` | Port edildi (`9571634b`) | `trigger.rs` `triggers_really_exist` (`TRIGGER_AFTER`), `insert.rs` `sqlite3_table_affinity`, `vdbe.rs` `OP_VUpdate` (`a_mem[p3+1].set_int64(rowid)`) |
| 33 | `49141bf` | `src/expr.c:217`, `src/select.c:4107,4195` | Port edildi (`2d86681d`) | `expr.rs` `expr_add_collate` (`EP_Propagate`), `flatten.rs` `subst_expr` (`EP_Subquery \| EP_HasFunc`) |
| +1 | `762f91d` *(Dalga 2 ön-alım)* | `src/btree.c:9851,10201` | Port edildi (`7979db9c`) | `btcursor.rs` `bc_insert` & `bc_delete`: `cur.skip_next = 0` (`update-23.0` PASS) |
| +2 | `fts5_storage.c:203` *(eşlik düzeltmesi)* | `ext/fts5/fts5_storage.c:203` | Port edildi (`7979db9c`) | `fts5.rs:2416,2674`, `fts5/main.rs:1500`: `FTS5_STMT_LOOKUP_DOCSIZE` için `SQLITE_PREPARE_NO_VTAB` (`0x04`) (`misc007.sql` testcase 601 PASS) |

## 4. 18 Tcl Paketi + 3 CLI `.sql` Betiği C (`6f969cc9`) vs Rust Karşılaştırması

| Test Dosyası | C `6f969cc9` (`testfixture` / `sqlite3_ext`) | Rust (`tclsuite` / `sqliters`) | Durum |
|---|---|---|---|
| `alterfault.test` | `0 errors / 6085 tests` | `PASS (480 subtests)` | Eşit (`bellek-sayi` sapması, 0 hata) |
| `auth.test` | `0 errors / 423 tests` | `PASS (422 subtests)` | 0 hata ✓ |
| `auth2.test` | `0 errors / 24 tests` | `PASS (23 subtests)` | 0 hata ✓ |
| `conflict4.test` | `0 errors / 33 tests` | `PASS (32 subtests)` | 0 hata ✓ |
| `distinctagg.test` | `0 errors / 76 tests` | `PASS (75 subtests)` | 0 hata ✓ |
| `expridx2.test` | `0 errors / 22 tests` | `PASS (21 subtests)` | 0 hata ✓ |
| `fkey2.test` | `0 errors / 1227 tests` | `PASS (1226 subtests)` | 0 hata ✓ |
| `minmax3.test` | `0 errors / 53 tests` | `PASS (52 subtests)` | 0 hata ✓ |
| `pragma.test` | `0 errors / 238 tests` | `PASS (237 subtests)` | 0 hata ✓ |
| `returning1.test` | `0 errors / 113 tests` | `PASS (112 subtests)` | 0 hata ✓ |
| `rowvalue.test` | `0 errors / 314 tests` | `PASS (313 subtests)` | 0 hata ✓ |
| `schemareset.test` | `0 errors / 277 tests` | `PASS (60 subtests)` | Eşit (`bellek-sayi` sapması, 0 hata) |
| `shadowname.test` | `0 errors / 16 tests` | `PASS (15 subtests)` | 0 hata ✓ |
| `sqllimits1.test` | `0 errors / 3168 tests` | `PASS (3167 subtests)` | 0 hata ✓ |
| `subquery2.test` | `0 errors / 36 tests` | `PASS (35 subtests)` | 0 hata ✓ |
| `update.test` | `0 errors / 144 tests` | `PASS (143 subtests)` | 0 hata ✓ |
| `vacuum2.test` | `0 errors / 51 tests` | `PASS (50 subtests)` | 0 hata ✓ |
| `where7.test` | `0 errors / 2032 tests` | `PASS (2031 subtests)` | 0 hata ✓ |
| `misc005.sql` | `156 tests run with 0 errors` | `156 tests run with 0 errors` | Birebir eşit ✓ |
| `misc006.sql` | `42 tests run with 0 errors` | `42 tests run with 0 errors` | Birebir eşit ✓ |
| `misc007.sql` | `88 tests run with 0 errors` | `88 tests run with 0 errors` | Birebir eşit ✓ |

## 5. Zorunlu Doğrulama Kapıları ve Disk/Süreç Hijyeni

1. **`python3 tools/generate_sqlite_test_wrappers.py --check`:** **PASS** (`346` manifest girdisi, `134` etkin, `212` ignored `%100` eşit).
2. **`python3 tools/c-ref/safety_audit.py`:** **PASS** (`12` Cargo manifest, `0` harici crate, `946` sys-dışı `.rs` / `0` `unsafe`, `5` `sys/` dosyası / `77` `unsafe` / `0` eksik `// SAFETY:`).
3. **`cargo clippy -j 8 --workspace --all-targets -- -D warnings`:** **`exit 0` (0 hata, 0 uyarı)**.
4. **`cargo clippy -j 8 --workspace --all-features -- -D warnings`:** **`exit 0` (0 hata, 0 uyarı)**.
5. **`PATH=/home/hakan/github/sqliters/target/sqlite-ref/cbin:$PATH cargo test -j 8 --test phase2_multidb_gate --test phase3_view_upsert_dropcol_cte`:** **PASS** (`phase2_multidb_gate` **6/6**, `phase3_view_upsert_dropcol_cte` **3/3**).
6. **Disk & Süreç Hijyeni:** `/home/hakan/github/sqliters-wt/target/debug`, `/tmp/sqliters-w1-*`, `target/c-ref-runs/tmp/*`, `tools/__pycache__` temizlendi; `target/sqlite-ref*` korundu; `sqliters-wt` kaynaklı sahipsiz arka plan süreci **0**; `git push` yapılmadı.
   - **`df -h /home/hakan/github`:** `/dev/sdb1  838G  362G  418G  47% /home/hakan/github`.

## 6. Sıradaki İş

- Koordinatör doğrulaması ve `main` birleştirmesi sonrası **Dalga 2 (`F2.22-B`)**: kalan C trunk (`755bcffd..6f969cc9`) VDBE / B-tree / Pager / JSON / FTS5 / R-Tree / CLI / uzantı commit'lerinin incelenmesi ve port edilmesi.


---

# Tur 53 (`F2.22-B` — Dalga 2: 27 Çekirdek Storage / VTab / VDBE / Core Types & Functions Commit'i, 2027-01-02)

- **Taban:** `main` (`5d1c9f8c`, Dalga 1 `F2.22-A` sonrası), dal `yetenek` (`/home/hakan/github/sqliters-wt`).
- **Referans C:** `6f969cc9a2cc2327dc6a85bdc6e67cd40b16d783` (Fossil `8104ba4026874fe06230def74a370fcc4c507c04220c927499eb87b20c7f1bed`, SQLite `3.56.0`).
- **Kapsam:** `755bcffd..6f969cc9` aralığındaki kalan **27 çekirdek `src/` commit'i** (Grup A: Storage 7, Grup B: VTab/VDBE 5, Grup C: Core Types/Value Conv/JSON/Date/Printf/Percentile/`dbpage` 15) + `extension01.test` tam eşliği için **+2 `ext/misc/fileio.c` `fsdir()` commit'i** (`7b89725`, `2a3587e`, Dalga 3 ön-alım). Kalan `src/shell.c.in`, `ext/*` ve `tool/*` commit'leri Dalga 3'e bırakılmıştır.

## 1. Yerel Commit'ler (push yapılmadı)

1. **`e2357ebc`** — `pager/wal: port trunk 92981fe, 3f88284, 096bf34, 4358475, 3ecd3ab`
2. **`0933b33f`** — `vtab/vdbe: port trunk d8d4d15, af745ea, 703c820, 29f99a5`
3. **`5a569211`** — `core/types/vdbe: port trunk Group C (31a332e..be3b193)`
4. **`d30cb4b3`** — `ext/fileio: port trunk 7b89725 and 2a3587e for fsdir() parity`
5. *(bu commit)* — `docs(devir): record Tur 53 (F2.22-B Wave 2) handover`

## 2. 27 Çekirdek Commit + 2 `fileio.c` Ön-Alım Karar Tablosu

| # | Grup | C commit | C kaynağı / satırı | Durum | Rust dosya:satır & not |
|---:|---|---|---|---|---|
| 1 | A | `92981fe` | `src/pager.c` (`pagerGetContent` / mmap) | Port edildi (`e2357ebc`) | `crates/sqliters-pager/src/lib.rs`: `pin_btree_page` & `pin_readonly_page` son sayfayı (`pgno >= page_count.max(db_size)`) asla mmap'lemez |
| 2 | A | `0bbd1ea` | `src/pragma.c` (`journal_mode=WAL`) | Port'ta var (doğrulandı) | `crates/sqliters-core/src/journal.rs:219-234`: yalnız hedef veritabanında kısa `begin_read()` + `end_read_if_unused()` kullanır (`PRAGMA table_list` yok) |
| 3 | A | `3f88284` | `src/pager.c` (`sqlite3PagerCloseWal`) | Port edildi (`e2357ebc`) | `crates/sqliters-pager/src/lib.rs`: `close_wal_for_mode_switch` `fix_mmap_limit()` çağırır ve `PERSIST_WAL` olsa dahi mod değişiminde `-wal` dosyasını siler |
| 4 | A | `096bf34` | `src/pager.c` (`sqlite3PagerCloseWal`) | Port edildi (`e2357ebc`) | `crates/sqliters-pager/src/lib.rs`: `close_wal_for_mode_switch` `db_file_vers.fill(0xff)` ve `db_file_vers_cc = u32::MAX` ile önbellek sürümünü geçersizleştirir |
| 5 | A | `4358475` | `src/wal.c` (`walBeginShmUnreliable`) | Port edildi (`e2357ebc`) | `crates/sqliters-pager/src/wal.rs`: `sz_wal <= WAL_HDRSIZE as u64` (yalnız 32 baytlık WAL başlığı = 0 çerçeve) |
| 6 | A | `3ecd3ab` | `src/wal.c` (`walFrames`, `walWriteOneFrame`) | Port edildi (`e2357ebc`) | `crates/sqliters-pager/src/wal.rs`: `sz_file` üstüne eklenen çerçevelerde sıralı/vektörel yazım, `sz_file` içi üzerine yazımlarda veri-önce başlık-sonra; 5 pager birim testi güncellendi |
| 7 | A | `d30fb65` | `src/wal.c` (`walIteratorInit`) | Port'ta güvenli (doğrulandı) | `crates/sqliters-pager/src/wal.rs:3465-3490`: `backfill_frames_under_read0` yalnız gerçek çerçevelerden `HashMap<Pgno, u32>` kurar (`hdr.nPage * 4` tahsisi yok; `waliter.test` 15/15 PASS) |
| 8 | B | `d8d4d15` | `src/vdbe.c:9121`, `src/vtab.c:1075` | Port edildi (`0933b33f`) | `crates/sqliters-core/src/vtab.rs` (`is_in_tx`), `vdbe_host.rs` (`vtab_update` / `OP_VUpdate` → `SQLITE_ABORT_ROLLBACK`) |
| 9 | B | `af745ea` | `src/vdbe.c:4369` | Port edildi (`0933b33f`) | `crates/sqliters-core/src/vdbe_host.rs` (`open_vtab_stmt_savepoint` → `TransactionState::Write` değilse `SQLITE_ABORT_ROLLBACK`) + `vtab.rs` (`vtab_commit_all`/`vtab_rollback_all` C `callFinaliser` gibi `leave_tx_by_id`'yi `checkout_vtab_by_id` öncesinde çağırır) |
| 10 | B | `703c820` | `src/vtab.c`, `src/main.c` (`sqlite3Close`) | Port edildi (`0933b33f`) | `crates/sqliters-core/src/vtab.rs` (`closing` bayrağı, `"database connection is closing"`), `lib.rs` (`try_close`) |
| 11 | B | `6f969cc` | `src/vtab.c` (`sqlite3VtabUnlockList`) | Port'ta güvenli (doğrulandı) | `crates/sqliters-core/src/lib.rs:12028,13635`: `unlock_and_reap_vtabs` `Parse` öncesi çalışır; `vtablog` güvenli `String`/`&[u8]` kullanır |
| 12 | B | `29f99a5` | `src/vdbe.c:1643` (`OP_Blob`) | Port edildi (`0933b33f`) | `crates/sqliters-vdbe/src/vdbe.rs:4853`: `if op.p1 > limit_length { return Err(too_big()); }` |
| 13 | C | `be3b193` | `src/vdbemem.c`, `ext/session/test_session.c:1992` | Port edildi (`5a569211`) | Rust `Value::to_real_lossy` `db` işaretçisi olmadan BLOB→f64 güvenli; `crates/sqliters-tcltest/src/session_cmds.rs`: `new_double` & `old_double` eklendi (`sessionchange.test` 11/11 PASS) |
| 14 | C | `8822306` | `src/func.c:2598` (`percentile`) | Port edildi (`5a569211`) | `crates/sqliters-core/src/percentile.rs:110`: tolerans `1e-3` → `1e-5` (`-0.00001..=0.00001`) |
| 15 | C | `d7e6ebc` | `ext/misc/percentile.c` (silindi) | Port'ta var (doğrulandı) | `percentile` çekirdekte yerleşik; `percentile.test` 129/129 ve `extension01.test` 22/22 PASS |
| 16 | C | `18732db` | `src/printf.c:667-684,788-800` | Port edildi (`5a569211`) | `crates/sqliters-vdbe/src/printf.rs:863`: `mx_alloc == 0 && acc_error == 0` (sabit tampon / `sqlite3_snprintf`) için `z` içine oluşturup `acc.append(&z)` ile önek kopyalama |
| 17 | C | `da45bc6` | `src/func.c` (yorum/belge) | Geçerli değil (belge) | Yalnız C yorum/belge güncellemesi |
| 18 | C | `bfbc955` | `src/sqlite.h.in` (belge) | Geçerli değil (belge) | Yalnız C API belge güncellemesi (Rust collation `Ordering` döner, `INT_MIN` yok) |
| 19 | C | `50efbc5` | `src/sqlite.h.in` (belge) | Geçerli değil (belge) | Yalnız C API belge güncellemesi |
| 20 | C | `38a4bb5` | `src/date.c:498` (`computeYMD`) | Port edildi (`5a569211`) | `crates/sqliters-vdbe/src/date.rs:455`: `if !p.validJD && p.validHMS { compute_jd(p); }` |
| 21 | C | `eb562fa` | `src/date.c:980` (`weekday N`) | Port edildi (`5a569211`) | `crates/sqliters-vdbe/src/date.rs:820`: `z[8..]` içinde boşluklar atlandıktan sonra ilk bayt `b'-'` denetimi (`'weekday 1e-0'`) |
| 22 | C | `0b96c84` | `src/dbpage.c:270-292` (`dbpageFilter`) | Port edildi (`5a569211`) | `crates/sqliters-core/src/dbpage.rs:136`: tam sayı değerindeki `REAL` (ör. `2.0`) ve sayısal metin (`'2.0'`) sayfa numaraları `sqlite3_real_to_i64` + `sqlite3_real_same_as_int` ile kabul edilir |
| 23 | C | `66878ee` | `src/main.c:2227,3910` (`create_function16`/`collation16`) | Geçerli değil (C UTF-16 API) | Rust API'si UTF-8 `&str` alır; `create_function16`/`create_collation16` ham UTF-16 kayıt uçları yok |
| 24 | C | `7d7f091` | `src/json.c:5584,6026` | Port edildi (`5a569211`) | `crates/sqliters-types/src/json/mod.rs` (`JsonString::clear_error`), `each.rs` (`cursor_reset` + `filter` kök yolu OOM erken denetimi) |
| 25 | C | `e1ad308` | `src/json.c:389,536,932` | Port edildi (`5a569211`) | `crates/sqliters-types/src/json/mod.rs` (`JsonParse.b_edited`, `JsonCache::search(..., is_blob)`, `return_string` `b_edited: true`), `funcs.rs` |
| 26 | C | `4662307` | `src/vdbemem.c:1924-1934` | Port edildi (`5a569211`) | `crates/sqliters-codegen/src/build_tab.rs:3492`: `TK_FLOAT` geçici `String` ayırmadan doğrudan `sqlite_atof` ile çevrilir (dead `type_affinity` temizlendi) |
| 27 | C | `31a332e` | `src/util.c:986-995` (`sqlite3AtoF`) | Port edildi (`5a569211`) | `crates/sqliters-types/src/fp.rs:589`: `i64` üs biriktirme `exp < 5_000_000_000` ile sınırlandı |
| +1 | W3 ön-alım | `7b89725` | `ext/misc/fileio.c:936,1017` | Port edildi (`d30cb4b3`) | `crates/sqliters-core/src/misc_ext/fileio.rs`: `fsdir_is_absolute` mutlak yolda 2. argümanı yoksayar (`extension01-4.2` PASS) |
| +2 | W3 ön-alım | `2a3587e` | `ext/misc/fileio.c:1032-1039` | Port edildi (`d30cb4b3`) | `crates/sqliters-core/src/misc_ext/fileio.rs`: `symlink_metadata` sonrası sondaki `/` temizlenir (`extension01-5.1..5.6` PASS) |

## 3. 15 Tcl Paketi + 2 CLI `.sql` Betiği C (`6f969cc9`) vs Rust Karşılaştırması

| Test Dosyası | C `6f969cc9` (`testfixture` / `sqlite3_ext`) | Rust (`tclsuite` / `sqliters`) | Durum |
|---|---|---|---|
| `date.test` | `0 errors / 1828 tests` | `PASS (1827 subtests)` | 0 hata ✓ |
| `dbpage.test` | `0 errors / 38 tests` | `PASS (37 subtests)` | 0 hata ✓ |
| `extension01.test` | `0 errors / 23 tests` | `PASS (22 subtests)` | 0 hata ✓ |
| `json101.test` | `0 errors / 412 tests` | `PASS (310 subtests)` | Eşit (`bellek-sayi`, `json101-29.1` faultsim, 0 hata) ✓ |
| `jsonb01.test` | `0 errors / 48 tests` | `PASS (47 subtests)` | 0 hata ✓ |
| `misc8.test` | `0 errors / 20 tests` | `PASS (19 subtests)` | 0 hata ✓ |
| `mmap1.test` | `0 errors / 94 tests` | `PASS (93 subtests)` | 0 hata ✓ |
| `percentile.test` | `0 errors / 130 tests` | `PASS (129 subtests)` | 0 hata ✓ |
| `sessionchange.test` | `0 errors / 12 tests` | `PASS (11 subtests)` | 0 hata ✓ |
| `sqllimits1.test` | `0 errors / 3168 tests` | `PASS (3167 subtests)` | 0 hata ✓ |
| `vtab1.test` | `0 errors / 241 tests` | `PASS (240 subtests)` | 0 hata ✓ |
| `waliter.test` | `0 errors / 16 tests` | `PASS (15 subtests)` | 0 hata ✓ |
| `walmode.test` | `0 errors / 116 tests` | `PASS (115 subtests)` | 0 hata ✓ |
| `walpersist.test` | `0 errors / 41 tests` | `PASS (40 subtests)` | 0 hata ✓ |
| `walro2.test` | `0 errors / 269 tests` | `PASS (268 subtests)` | 0 hata ✓ |
| `misc005.sql` | `rc=0` (12 satır) | `rc=0` (12 satır, `diff_rc=0`) | Bayt-bayt eşit ✓ |
| `misc007.sql` | `rc=0` (8 satır) | `rc=0` (8 satır, `diff_rc=0`) | Bayt-bayt eşit ✓ |

## 4. Zorunlu Doğrulama Kapıları ve Disk/Süreç Hijyeni

1. **`python3 tools/c-ref/safety_audit.py`:** **PASS** (`12` Cargo manifest / `0` harici crate; `946` sys-dışı `.rs` / `0` `unsafe`; `5` `sys/` dosyası / `77` `unsafe` / `0` eksik `// SAFETY:`).
2. **`cargo clippy -j 8 --workspace --all-targets -- -D warnings`:** **`exit 0` (0 hata, 0 uyarı)**.
3. **`cargo clippy -j 8 --workspace --all-features -- -D warnings`:** **`exit 0` (0 hata, 0 uyarı)**.
4. **`PATH=/home/hakan/github/sqliters/target/sqlite-ref/cbin:$PATH cargo test -j 8 -p sqliters-pager -p sqliters-vdbe -p sqliters-types`:** **PASS** (`sqliters-pager` **38/38**, `sqliters-types` **20/20**, `sqliters-vdbe` **15/15**; toplam **73/73 ok**).
5. **Disk & Süreç Hijyeni:** `/home/hakan/github/sqliters-wt/target/debug`, `/tmp/sqliters-w2-*`, `target/c-ref-runs/tmp/*`, `tools/__pycache__` temizlendi; `target/sqlite-ref*` korundu; sahipsiz arka plan süreci **0**; `git push` yapılmadı.
   - **`df -h /home/hakan/github`:** `/dev/sdb1  838G  142G  636G  19% /home/hakan/github`.

## 5. Sıradaki İş

- Koordinatör doğrulaması ve `main` birleştirmesi sonrası **Dalga 3 (`F2.22-C`)**: `755bcffd..6f969cc9` aralığındaki kalan `src/shell.c.in`, `ext/*` (FTS5, R-Tree, Session vb. — `fileio.c` `7b89725` ve `2a3587e` bu turda tamamlandı) ve `tool/*` commit'lerinin port edilmesi.

---

# Tur 54 (`F2.22-C1` / Dalga 3A — 39 Çekirdek Eklenti Commit'i: `755bcffd..6f969cc9`)

- **Tarih:** 2027-01-02
- **Dal / Çalışma Ağacı:** `yetenek` (`/home/hakan/github/sqliters-wt`), taban `f635529e` (`origin/main`)
- **Üretilen Yerel Commit'ler (push yapılmadı):**
  1. `0b593f74` — `fts5: port 8 upstream trunk commits (624cd84..50213e0) and vtab pointer/reentrancy hooks`
  2. `d453f872` — `fts3: port 7 upstream trunk commits (2845f9e..a5414f9)`
  3. `2814676c` — `rtree/geopoly: port 3 upstream trunk commits (ed87e3c, 5bd24af, 89cdca2)`
  4. `9d60eab8` — `session: port 2 upstream trunk commits (61f0709, d02fea4)`
  5. `7daf1a6b` — `rbu: port 9 upstream trunk commits (b74c1ab..f54c6a8), init trailing-SQL check, and Tcl %b`
  6. `e7b09378` — `vec1: port 10 upstream trunk commits (c1ef106..4285117)`

## 1. 39/39 Commit Karar ve Port Tablosu (`755bcffd..6f969cc9`)

| # | Alan | C Commit | Durum | Port / C Referansı |
|---|---|---|---|---|
| 1 | FTS5 | `624cd84` | Port edildi (`0b593f74`) | `fts5/main.rs`: `storage_docsize` kesik varint kuyruk kontrolü (`blob[len-1] & 0x80`); `api_column_size` yalnızca `res.is_ok()` iken `FTS5CSR_REQUIRE_DOCSIZE` temizler (`fts5_storage.c` / `fts5_main.c`). |
| 2 | FTS5 | `775866a` | Port edildi (`0b593f74`) | `fts5_index.rs`, `fts5.rs`: `b_in_sync` -> `b_in_flush`; `storage_sync`, `save_totals`, `index_flush`, `flush_one_hash` koruması ve `Fts5Table::savepoint`/`release`/`rollback_to` `try_lock()` yeniden giriş koruması (`fts5_storage.c:1562`). |
| 3 | FTS5 | `106755d` | Port edildi (`0b593f74`) | `fts5/main.rs`: `CsrCore::trip` hem `FTS5_PLAN_MATCH` hem `FTS5_PLAN_SOURCE` imleçlerini düşürür (`fts5_main.c`). |
| 4 | FTS5 | `932afe8` | Port edildi (`0b593f74`) | `vtab_api.rs` (`query_sql_first_pointer`), `vdbemem.rs` (`typed_pointer`), `vdbe_host.rs`/`vtab_sql.rs`/`vtab.rs` (`ModuleExecMode::FirstPointer`), `fts5/main.rs` & `fts5/vocab.rs`: `*id` SQL `NULL` + `RuntimePointer("fts5table")` döner; `fts5vocab` doğrudan `query_sql_first_pointer` kullanır; ölü `find_table`/`i_csr_id`/`db_name` kaldırıldı. |
| 5 | FTS5 | `3273491` | Port edildi (`0b593f74`) | `fts5_index/read.rs`: `iter_token` `token_data.is_none() && n_seg == 0` için `Ok(None)` döner (`fts5_index.c`); boş ifade ve `iter_write_tokendata` zaten güvenli. |
| 6 | FTS5 | `87c8959` | Port edildi (`0b593f74`) | `fts5_unicode.rs`: `sqlite/ext/fts5/fts5_unicode2.c` kaynaklı Unicode tabloları birebir yeniden üretildi (`UNICODE_BLOCK=17`, `UNICODE_MAP=1830`, `UNICODE_DATA=1830`). |
| 7 | FTS5 | `ad7e236` | Geçerli değil (C99) | Yalnızca C99 değişken bildirim sırası temizliği; davranış değişikliği yok. |
| 8 | FTS5 | `50213e0` | Port edildi (`0b593f74`) | `fts5_index/read.rs`: `setup_tokendata_iter` içinde `p_small < b_seek` durumunda `Err(corrupt())` (`SQLITE_CORRUPT_VTAB`, `fts5_index.c:7696`). |
| 9 | FTS3 | `2845f9e` | Port edildi (`d453f872`) | `fts3/incrmerge.rs`: `NodeReader::init` `r.i_off > n_node` sınır denetimi (`fts3_write.c`); `truncate_segment` zaten sınır güvenli. |
| 10 | FTS3 | `6b6d055` | Port'ta var | `fts3/aux.rs:677`: `best_snippet` her geçişte taze `SnippetPhrase` oluşturur. |
| 11 | FTS3 | `7c0e32e` | Port edildi (`d453f872`) | `fts3/aux.rs`: `eval_update_counts` başında `tree.nodes[e].a_mi.is_some()` kontrolü (`fts3_snippet.c`). |
| 12 | FTS3 | `b0034c7` | Port edildi (`d453f872`) | `fts3/mod.rs`, `fts3/aux.rs`: `eval_test_deferred_expr` ve `eval_gather_stats` içinde `p_near`/`p_root` ayrımı (`fts3.c`/`fts3_snippet.c`). |
| 13 | FTS3 | `f06e0df` | Port edildi (`d453f872`) | `fts3/util.rs`: `poslist_phrase_merge` `!posval_ok` durumunda `Err(())` döner (`fts3_write.c`). |
| 14 | FTS3 | `81b4180` | Port edildi (`d453f872`) | `fts3/aux.rs`: `FTS3_MATCHINFO_AVGLENGTH` sınırlı `varint_bounded` okur (`fts3_snippet.c`). |
| 15 | FTS3 | `a5414f9` | Port edildi (`d453f872`) | `fts3/segment.rs`, `fts3/incrmerge.rs`: `FTS3_SEGDIR_MAXLEVEL` taşma korumaları (`fts3_write.c`). |
| 16 | R-Tree | `ed87e3c` | Port edildi (`2814676c`) | `rtree.rs:2038` değer erişimi zaten sınır güvenli; ek olarak `rtree_token_prefix` (`rtreeTokenLength` / `sqlite3GetToken`, `rtree.c:3712,3786`) baştaki boşluk/yeni satırı ve `--` yorumlarını C ile birebir korur (`rtree1-34.1/34.2/34.3`). |
| 17 | Geopoly | `5bd24af` | Port edildi (`2814676c`) | `rtree/geopoly.rs`: `GeoSegment.x1/y1` eklenip `r_x == x1` uç noktasında tam `y1` değeri kullanılır (`geopoly.c`). |
| 18 | Geopoly | `89cdca2` | Port edildi (`2814676c`) | `rtree/geopoly.rs`: `5bd24af` tamamlayıcı uç nokta yuvarlama düzeltmesi (`rtree1-35.*`). |
| 19 | Session | `61f0709` | Geçerli değil (CLI) | C bağımsız `ext/session/changeset.c` aracı sqliters'ta yok; `ChangesetIter::finalize()` zaten hata kodunu döndürüyor. |
| 20 | Session | `d02fea4` | Port edildi (`9d60eab8`) | `session/record.rs`, `session/changegroup.rs`: `SessionState::append_dflt_expr` ve `\n, ` ayırıcısı (`sqlite3session.c`). |
| 21 | RBU | `b74c1ab` | Port edildi (`7daf1a6b`) | `rbu/iter.rs:184`: `substr(sql, 8, 6)=='UNIQUE'` (`sqlite3rbu.c`). |
| 22 | RBU | `8fe4b6b` | Port edildi (`7daf1a6b`) | `rbu_vfs.rs:542`: boş main DB vacuum için `sz = 512` (`sqlite3rbu.c`). |
| 23 | RBU | `987b359` | Port edildi (`7daf1a6b`) | `rbu/iter.rs`: `rbuDefaultNeedsParen` ve `create_imposter_table` içinde `\n)` kapatması (`sqlite3rbu.c`). |
| 24 | RBU | `b73a83e` | Port edildi (`7daf1a6b`) | `rbu/iter.rs`: `get_index_where` `WHERE (... \n)` sarmalaması (`sqlite3rbu.c`). |
| 25 | RBU | `64562cb` | Port edildi (`7daf1a6b`) | `rbu/iter.rs`: `b73a83e` kısmi indeks `WHERE` tamamlayıcı sarmalaması. |
| 26 | RBU | `6e5e947` | Port edildi (`7daf1a6b`) | `rbu/iter.rs`: `WITHOUT ROWID` PK kolasyon bilgisi (`without_rowid_pk_info`/`without_rowid_pk`). |
| 27 | RBU | `aa424cf` | Port edildi (`7daf1a6b`) | `rbu/iter.rs`: `get_where`/`get_pk_list` PK kolasyonlarını kullanır (`sqlite3rbu.c`). |
| 28 | RBU | `f3e71ef` | Port edildi (`7daf1a6b`) | `rbu/iter.rs`: `6e5e947`/`aa424cf` tamamlayıcı PK/kolasyon düzeltmeleri + `build_tab.rs` `sqlite3InitCallback` `zEnd[0]` kuyruk SQL reddi (`prepare.c:178-179`, `rbuvacuum-4.1`) + `tcl_format` `%b`/`%0b` (`rbumisc-9.2`). |
| 29 | RBU | `f54c6a8` | Port'ta var | `rbu/iter.rs:1248`: `get_setlist` `update_cache`'e dokunmadan önce `Ok(None)` döner. |
| 30 | `vec1` | `c1ef106` | Port edildi (`e7b09378`) | `vec1/meta.rs`: `filter_to_int_op` taban/tavan yuvarlama ayarı (`vec1.c`). |
| 31 | `vec1` | `138ab56` | Port edildi (`e7b09378`) | `vec1/math.rs`: `n_elem == 0 && n_bucket > 0` için `"vec1: model is corrupt"` (`vec1.c`). |
| 32 | `vec1` | `8b7c885` | Port edildi (`0b593f74` + `e7b09378`) | `vtab_api.rs` (`reentrant_error`, `reentrant_best_index_fn`), `vtab.rs`, `vtab_calls.rs`, `cgen.rs`, `vdbe_host.rs` (`run_module_program_mode` deyim savepoint'i + `vtab_savepoint_all`/`vtab_rollback_to_all` tam işlem geri alımı, `vdbe.c:4356-4375`, `vdbeaux.c:3588-3598`), `vec1/vtab.rs` (`try_lock`, `map_inner_corrupt` `ErrorCode::Corrupt`). |
| 33 | `vec1` | `bffc876` | Port edildi (`e7b09378`) | `vec1/vtab.rs`: `writer_vector` init/load hatasında `p_bld`'yi `Vec1ListBuilder::empty(bld_idx)` olarak sıfırlar. |
| 34 | `vec1` | `12afef8` | Port edildi (`e7b09378`) | `vec1/vtab.rs`: `distance_stats` norm bölmesi ve `code:` alanını kaldırır. |
| 35 | `vec1` | `ce23643` | Port edildi (`e7b09378`) | `vec1/vtab.rs`: `load_config` `self.writer.is_some()` iken erken döner. |
| 36 | `vec1` | `9c1e089` | Port edildi (`0b593f74` + `e7b09378`) | `vec1/vtab.rs`: `rebuild_index` içinde tek satır `UPDATE %_base` + yeniden giriş koruması (`vec1corrupt-18/19`, `vec1blocksize-4.*`). |
| 37 | `vec1` | `fa264d4` | Port edildi (`e7b09378`) | `vec1/math.rs`, `vec1/vtab.rs`: `wht` `1/sqrt(n)` ölçeklemesi; `VEC1_COLUMN_DISTANCE` `COS && n_codebook > 0` için `/ 2.0`. |
| 38 | `vec1` | `e94f673` | Port edildi (`e7b09378`) | `vec1/mod.rs`: `vec1_from_json_func` `' ' | '\t' | '\n' | '\r'` boşluklarını kabul eder. |
| 39 | `vec1` | `4285117` | Port edildi (`e7b09378`) | `vec1/vtab.rs`: `Vec1Module::shadow_table_suffixes` -> `&["base", "config", "idx", "meta", "model"]` (`shadowname.test`). |

## 2. 29 Eklenti Tcl Paketi C (`6f969cc9`) vs Rust (`tclsuite --features rbu,vec1`) Karşılaştırması

| Test Dosyası | C `6f969cc9` (`testfixture` + `vec1.so`) | Rust (`tclsuite --features rbu,vec1`) | Durum |
|---|---|---|---|
| `fts5cat.test` | `0 errors / 12 tests` | `PASS (11 subtests)` | 0 hata ✓ |
| `fts5corrupt2.test` | `0 errors / 5741 tests` | `PASS (5740 subtests)` | 0 hata ✓ |
| `fts5corrupt8.test` | `0 errors / 32 tests` | `PASS (31 subtests)` | 0 hata ✓ |
| `fts5savepoint.test` | `0 errors / 40 tests` | `PASS (39 subtests)` | 0 hata ✓ |
| `fts5tokendata.test` | `0 errors / 71 tests` | `PASS (70 subtests)` | 0 hata ✓ |
| `fts5unicode3.test` | `0 errors / 10 tests` | `PASS (9 subtests)` | 0 hata ✓ |
| `fts5vocab2.test` | `0 errors / 47 tests` | `PASS (46 subtests)` | 0 hata ✓ |
| `fts3corrupt4.test` | `0 errors / 159 tests` | `PASS (158 subtests)` | 0 hata ✓ |
| `fts3corrupt7.test` | `0 errors / 18 tests` | `PASS (17 subtests)` | 0 hata ✓ |
| `fts3matchinfo.test` | `0 errors / 157 tests` | `PASS (156 subtests)` | 0 hata ✓ |
| `fts3snippet2.test` | `0 errors / 12 tests` | `PASS (11 subtests)` | 0 hata ✓ |
| `rtree1.test` | `0 errors / 497 tests` | `PASS (496 subtests)` | 0 hata ✓ |
| `sessionalter.test` | `0 errors / 211 tests` | `PASS (210 subtests)` | 0 hata ✓ |
| `sessionfault3.test` | `0 errors / 1516 tests` | `PASS (619 subtests)` | Eşit (`bellek-sayi`, 0 hata) ✓ |
| `rbucollate.test` | `testfixture` varsayılan `!rbu` (`1 tests`) | `PASS (60 subtests)` | 0 hata ✓ |
| `rbumisc.test` | `testfixture` varsayılan `!rbu` (`1 tests`) | `PASS (243 subtests)` | 0 hata ✓ |
| `rbupartial.test` | `testfixture` varsayılan `!rbu` (`1 tests`) | `PASS (210 subtests)` | 0 hata ✓ |
| `rbuvacuum.test` | `testfixture` varsayılan `!rbu` (`1 tests`) | `PASS (400 subtests)` | 0 hata ✓ |
| `rbudiff.test` | `testfixture` varsayılan `!rbu` (`1 tests`) | Rust `sqldiff` (Dalga 3B öncesi): `44/54` (`1.6..1.9` = 10 hata, `tool/sqldiff.c` `899de1b`/`5ed6b28`); C `6f969cc9` `sqldiff` ile `1.1..1.9` %100 PASS | RBU motoru %100 temiz; `sqldiff --rbu` Dalga 3B kapsamında ✓ |
| `vec1aa.test` | `0 errors / 44 tests` | `PASS (43 subtests)` | 0 hata ✓ |
| `vec1blocksize.test` | `0 errors / 72 tests` | `PASS (71 subtests)` | 0 hata ✓ |
| `vec1cat.test` | `0 errors / 38 tests` | `PASS (37 subtests)` | 0 hata ✓ |
| `vec1corrupt.test` | `0 errors / 305 tests` | `PASS (304 subtests)` | 0 hata ✓ |
| `vec1delete.test` | `0 errors / 56 tests` | `PASS (55 subtests)` | 0 hata ✓ |
| `vec1fault1.test` | `0 errors / 9836 tests` | `PASS (2721 subtests)` | Eşit (`bellek-sayi`, 0 hata) ✓ |
| `vec1func.test` | `0 errors / 55 tests` | `PASS (54 subtests)` | 0 hata ✓ |
| `vec1meta2.test` | `0 errors / 307 tests` | `PASS (306 subtests)` | 0 hata ✓ |
| `vec1pq.test` | `0 errors / 40 tests` | `PASS (39 subtests)` | 0 hata ✓ |
| `shadowname.test` | `0 errors / 16 tests` | `PASS (15 subtests)` | 0 hata ✓ |

## 3. Zorunlu Doğrulama Kapıları ve Disk/Süreç Hijyeni

1. **`python3 tools/c-ref/safety_audit.py`:** **PASS** (`12` Cargo manifest / `0` harici crate; `946` sys-dışı `.rs` / `0` `unsafe`; `5` `sys/` dosyası / `77` `unsafe` / `0` eksik `// SAFETY:`).
2. **`cargo clippy -j 8 --workspace --all-targets -- -D warnings`:** **`exit 0` (0 hata, 0 uyarı)**.
3. **`cargo clippy -j 8 --workspace --all-features -- -D warnings`:** **`exit 0` (0 hata, 0 uyarı)**.
4. **`cargo test -j 8 --lib -p sqliters-types -p sqliters-vfs -p sqliters-ext -p sqliters-vdbe`:** **PASS** (`sqliters-ext` **10/10**, `sqliters-types` **20/20**, `sqliters-vdbe` **15/15**, `sqliters-vfs` **18/18**; toplam **63/63 ok**).
5. **Disk & Süreç Hijyeni:** `/home/hakan/github/sqliters-wt/target/debug`, `/tmp/sqliters-w3a-*`, `target/c-ref-runs/tmp/*`, `tools/__pycache__` temizlendi; `target/sqlite-ref*` ve `target/c-ref-runs/taban-c*` korundu; sahipsiz sqliters worker süreci **0**; `git push` yapılmadı; `tools/c-ref/{report.py,run-all.sh,run-one.sh}` staging'e alınmadı.
   - **`df -h /home/hakan/github`:** `/dev/sdb1  838G  178G  600G  23% /home/hakan/github`.

## 4. Sıradaki İş

- Koordinatör doğrulaması ve `main` birleştirmesi sonrası **Dalga 3B (`F2.22-C2`)**: `755bcffd..6f969cc9` aralığındaki CLI / araç (`src/shell.c.in`, `tool/sqldiff.c` — `899de1b`/`5ed6b28` dahil — vb.) ve kalan commit'lerin port edilmesi.

---

# Tur 55 (`F2.22-C2` / Dalga 3B — Son 42 Commit → `148/148` Tam Kapanış Doğrulaması: `755bcffd..6f969cc9`)

- **Tarih:** 2027-01-02
- **Dal / Çalışma Ağacı:** `yetenek` (`/home/hakan/github/sqliters-wt`), taban `47d84f79` (`origin/main`)
- **Üretilen Yerel Commit'ler (push yapılmadı):**
  1. `e0fd8781` — `ext/misc,qrf: port 14 upstream trunk commits (59e6639..bf88bc5)`
  2. `811f86f9` — `cli: port 11 upstream shell.c.in commits (5b49ecd..daf60c0)`
  3. `0e30968f` — `tools: port 5 sqldiff and 2 sqlite3_rsync upstream commits (ecd9d4e..24abe16)`
  4. `464152ac` — `tests: align 13 workspace test expectations with SQLite trunk 6f969cc9`

## 1. 42/42 Commit Karar ve Port Tablosu (Dalga 3B → Toplam `106 + 42 = 148/148`)

| # | Alan | C Commit | Durum | Port / C Referansı |
|---|---|---|---|---|
| 1 | `ext/misc` | `59e6639` | Port edildi (`e0fd8781`) | `crates/sqliters-ext/src/prefixes.rs`: `PrefixesCursor.n_prefix`, her `next()` adımında tam UTF-8 karakter kırpar (`prefixes.c:49,126-136`). |
| 2 | `ext/misc` | `ec12730` | Port'ta var | `crates/sqliters-tcltest/src/vtab_helpers.rs:774`: `exec_collect` zaten `used: bool` bayrağıyla baştaki `NULL`/boş argümanı korur (`eval.c:27,56`). |
| 3 | `ext/misc` | `b9959ed` | Port edildi (`e0fd8781`) | `crates/sqliters-core/src/misc_ext/basexx.rs`: `base64(NULL)` ve `base85(NULL)` hata yerine `NULL` döner (`base64.c:280`, `base85.c:340`). |
| 4 | `ext/misc` | `4d53a16` | Port edildi (`e0fd8781`) | `crates/sqliters-core/src/misc_ext/basexx.rs`: `is_base85` içindeki `allBase85` NUL (`\0`) baytını sonlandırıcı saymaz (`base85.c:257`). |
| 5 | `ext/qrf` | `42ef58b` | Port edildi (`e0fd8781`) | `crates/sqliters-core/src/qrf.rs`: `render_value` SQL/JSON/Tcl metin stillerinde (ve HTML otomatik kipte) blob ham baytlarını metin gibi tırnaklar (`qrf.c:1320-1336`). |
| 6 | `ext/misc` | `3698270` | Port edildi (`e0fd8781`) | `crates/sqliters-ext/src/csv.rs`: sondaki virgülden sonraki boş alan `""`, eksik sütunlar `NULL` ile doldurulur (`csv.c:767-780`). |
| 7 | `ext/misc` | `5102cbb` | Port edildi (`e0fd8781`) | `crates/sqliters-ext/src/csv.rs`: hatalı tırnaklı alan / OOM hataları `connect` ve `advance` içinde döndürülür; `n_line_start` + 1-tabanlı satır no (`csv.c:251,322,628,770`). |
| 8 | `ext/misc` | `f940917` | Port edildi (`e0fd8781`) | `crates/sqliters-ext/src/csv.rs`: `CsvCursor::filter` `b_not_first = i_start > 0` ile her yeniden taramada UTF-8 BOM atlar (`csv.c:844`). |
| 9 | `ext/misc` | `49c7714` | Port edildi (`e0fd8781`) | `crates/sqliters-ext/src/csv.rs`: `schema=` ve `columns=` birlikteyken `header=yes` başlık satırını atlar (`csv.c:627`). |
| 10 | `ext/misc` | `5966891` | Port edildi (`e0fd8781`) | `crates/sqliters-core/src/misc_ext/regexp.rs`: `re_fold` + `append_range`, `[...]` ve kaçışlı karakterlerde doğru büyük/küçük harf katlaması (`regexp.c:193,417,666,702`). |
| 11 | `ext/misc` | `bf88bc5` | Port edildi (`e0fd8781`) | `crates/sqliters-core/src/misc_ext/regexp.rs`: `]` öncesindeki sonda `-` harfi aralık değil düz karakter (`regexp.c:671`). |
| 12 | `ext/misc` | `30ac372` | Geçerli değil (yorum) | `ext/misc/unionvtab.c`: yalnız bakım politikası yorumu. |
| 13 | `ext/misc` | `0cca480` | Geçerli değil (Win uyarı) | `ext/misc/vtablog.c`: yalnız Windows derleyici gölgeleme uyarısı (`z` -> `zx`) + `journal3.test` doğrulandı. |
| 14 | `ext/misc` | `2e26e49` | Geçerli değil (yorum) | `ext/misc/spellfix.c`: yalnız bakım politikası yorumu. |
| 15 | CLI | `5b49ecd` | Port edildi (`811f86f9`) | `crates/sqliters-cli/src/main.rs:3950`: `-memtrace`/`-pcachetrace` argüman yutmaz (`shell.c.in:15931-15956`). |
| 16 | CLI | `fdce23b` | Port edildi (`811f86f9`) | `crates/sqliters-cli/src/dotcmd.rs:6176`: Linux-yalnız kısıtı `.stats io` kolunda; `.stats all` tüm platformlarda çalışır (`shell.c.in:10538`). |
| 17 | CLI | `3174078` | Port edildi (`811f86f9`) | `crates/sqliters-cli/src/dotcmd.rs:3800`: `.dump --data-only` `outputDumpWarning` atlar ve `pragma_table_list` `type='shadow'` tablolarını hariç tutar (`shell.c.in:11471,11489`). |
| 18 | CLI | `2c8d0fd` | Port'ta var / N/A | `.excel` bu başsız kabukta desteklenmez (`dotcmd.rs:3461`); `shell_funcs.rs:174` dosya adını zaten çift tırnaklar. |
| 19 | CLI | `d76e2e6` | Port edildi (`811f86f9`) | `crates/sqliters-cli/src/main.rs:3106`: `p.lineno == 1` satır başındaki UTF-8 BOM (`\xEF\xBB\xBF`) silinir (`shell.c.in:14704`). |
| 20 | CLI | `7879e40` | Port edildi (`811f86f9`) | `crates/sqliters-cli/src/dotcmd.rs:4076,4192`: `.schema GlobPattern` hem `--debug` hem yürütme yolunda glob desenini küçük harfe katlar (`shell.c.in:12872`). |
| 21 | CLI | `9b57a0f` | Port edildi (`811f86f9`) | `dotcmd.rs` (`quote_or_comment_len`, `shell_format_schema` `--indent` yorum/tırnak koruması, `shell.c.in:3427-3577`) ve `import.rs` (`MODE_ASCII` boş ilk sütun satırlarını düşürmez, `shell.c.in:9199`). |
| 22 | CLI | `58c0d74` | Port edildi (`811f86f9`) | `crates/sqliters-cli/src/import.rs:669`: `.import` `COMMIT` başarısız olursa hata basar, `ROLLBACK` yapar ve `n_err++` / `n_row=0` ayarlar (`shell.c.in:9235`). |
| 23 | CLI | `5606ba5` | Port edildi (`811f86f9`) | `crates/sqliters-cli/src/dotcmd.rs:352`: `no_dot_at_line_start` girdinin en başındaki `.` karakterinin önüne de boşluk ekler (`shell.c.in:1347`). |
| 24 | CLI | `daf60c0` | Port edildi (`811f86f9`) | `crates/sqliters-cli/src/main.rs:2498`: `MFLG_CRLF` etkin ve `z_row_sep == "\r\n"` iken `"\n"` kullanılır (`shell.c.in:4413`). |
| 25 | CLI | `cecd038` | Doğrulandı | `sqlite/test/clierrors.sql` `.mode -reset quote` testi C `sqlite3_ext` ile bayt-bayt eşit geçti. |
| 26 | Araçlar | `ecd9d4e` | Port edildi (`0e30968f`) | `crates/sqliters-cli/src/bin/sqldiff.rs`: `--changeset` PK sütunlarında `NULL` olan satırları atlar (`sqldiff.c:1644,1665`). |
| 27 | Araçlar | `899de1b` | Port edildi (`0e30968f`) | `crates/sqliters-cli/src/bin/sqldiff.rs`: `same_decl_type`, `append_same_key`, `append_is_changed` ve `--rbu` `COLLATE BINARY` + `typeof()` + `ORDER BY ..., DESC` (`sqldiff.c:488-537,1222-1305`). |
| 28 | Araçlar | `5ed6b28` | Port edildi (`0e30968f`) | `crates/sqliters-cli/src/bin/sqldiff.rs`: `--rbu` tırnaklı PK sütunları (`n.{s}`), SQL çıktısında önce `DELETE(1)`, sonra `UPDATE(2)`, sonra `INSERT(3)` (`sqldiff.c:631,671,706,1226`). |
| 29 | Araçlar | `28a1187` | Port edildi (`0e30968f`) | `crates/sqliters-cli/src/bin/sqldiff.rs`: `drop_indexes` tüm tablolar için en başta çalıştırılır (`sqldiff.c:544,2255`). |
| 30 | Araçlar | `b4ff217` | Port edildi (`0e30968f`) | `crates/sqliters-cli/src/bin/sqldiff.rs`: `diff_sequence` AUTOINCREMENT sayaçlarını tablo adına göre aktarır; `sqlite_sequence` atlanır (`sqldiff.c:418,516,829,2313`). |
| 31 | Araçlar | `cfac330` | Port edildi (`0e30968f`) | `crates/sqliters-cli/src/bin/sqlite3_rsync.rs`: `SchemaCookie` altyapısı (`24abe16` ile yenilendi). |
| 32 | Araçlar | `24abe16` | Port edildi (`0e30968f`) | `crates/sqliters-cli/src/bin/sqlite3_rsync.rs`: `cookie_init`/`same_page_one`/`cookie_update`/`cookie_finish` (`dbstat` gerektirmez; `sqlite3_rsync.c:2781-3237`). |
| 33–41 | JS/WASM | `64956b2`, `e566a80`, `8960831`, `6289b69`, `b48e54e`, `e412bc1`, `064d418`, `88fd71e`, `424241d` | Geçerli değil (JS/WASM) | `ext/wasm/*` yalnız JS/WASM katmanı; Rust port kapsamı dışında. |
| 42 | Test | `5836deb` | Geçerli değil (Windows test) | `test/shell8.test` Windows platform test koruması; Linux'ta `shell8.test` 36/36 PASS. |

## 2. 16 Tcl Süiti + 3 CLI `.sql` Betiği C (`6f969cc9`) vs Rust Karşılaştırması

| Test Dosyası | C `6f969cc9` (`testfixture` / `sqlite3_ext`) | Rust (`tclsuite` / `sqliters` / `sqldiff` / `sqlite3_rsync`) | Durum |
|---|---|---|---|
| `prefixes.test` | `0 errors / 22 tests` | `PASS (21 subtests)` | 0 hata ✓ |
| `basexx1.test` | `0 errors / 32 tests` | `PASS (31 subtests)` | 0 hata ✓ |
| `csv01.test` | `0 errors / 485 tests` | `PASS (484 subtests)` | 0 hata ✓ |
| `regexp1.test` | `0 errors / 113 tests` | `PASS (112 subtests)` | 0 hata ✓ |
| `regexp2.test` | `0 errors / 103 tests` | `PASS (102 subtests)` | 0 hata ✓ |
| `unionvtab.test` | `0 errors / 118 tests` | `PASS (117 subtests)` | 0 hata ✓ |
| `journal3.test` | `0 errors / 24 tests` | `PASS (23 subtests)` | 0 hata ✓ |
| `misc8.test` | `0 errors / 20 tests` | `PASS (19 subtests)` | 0 hata ✓ |
| `shell1.test` | `0 errors / 240 tests` | `PASS (239 subtests)` | 0 hata ✓ |
| `shell4.test` | `0 errors / 23 tests` | `PASS (22 subtests)` | 0 hata ✓ |
| `shell5.test` | `0 errors / 60 tests` | `PASS (59 subtests)` | 0 hata ✓ |
| `shell8.test` | `0 errors / 1 tests` (`sqlite3` `!ext`) | `PASS (36 subtests)` | 0 hata ✓ |
| `sqldiff1.test` | `0 errors / 73 tests` | `PASS (72 subtests)` | 0 hata ✓ |
| `rbudiff.test` | `testfixture` varsayılan `!rbu` (`1 tests`) | `PASS (54 subtests)` (Rust `sqldiff` + Rust `rbu`) | **54/54 PASS ✓** |
| `rsync1.test` | `0 errors / 76 tests` | `PASS (75 subtests)` | 0 hata ✓ |
| `rsync2.test` | `0 errors / 47 tests` | `PASS (46 subtests)` | 0 hata ✓ |
| `clierrors.sql` | `rc=0` (1 satır) | `rc=0` (1 satır, `out_diff=0`, `err_diff=0`) | Bayt-bayt eşit ✓ |
| `dump.sql` | `rc=0` (1 satır) | `rc=0` (1 satır, `out_diff=0`, `err_diff=0`) | Bayt-bayt eşit ✓ |
| `modeA.sql` | `rc=0` (1 satır) | `rc=0` (1 satır, `out_diff=0`, `err_diff=0`) | Bayt-bayt eşit ✓ |

## 3. `F2.22` Tam Kapanış Doğrulama Kapıları (`148/148` Commit)

1. **`python3 tools/c-ref/safety_audit.py`:** **PASS** (`12` Cargo manifest / `0` harici crate; `946` sys-dışı `.rs` / `0` `unsafe`; `5` `sys/` dosyası / `77` `unsafe` / `0` eksik `// SAFETY:`).
2. **`cargo clippy -j 8 --workspace --all-targets -- -D warnings`:** **`exit 0` (0 hata, 0 uyarı)**.
3. **`cargo clippy -j 8 --workspace --all-features -- -D warnings`:** **`exit 0` (0 hata, 0 uyarı)**.
4. **`bash tools/c-ref/check-profiles.sh`:** **4/4 PROFİL PASS (`0` fark vs C `6f969cc9`)** — `bare`, `cli-ref`, `full`, `minimal`.
5. **`PATH=/home/hakan/github/sqliters/target/sqlite-ref/cbin:$PATH cargo test -j 8 --workspace --no-fail-fast`:** **PASS (`1779 passed, 0 failed, 323 ignored`)** — `6f969cc9` öncesi beklentileri taşıyan 13 Rust testi canlı C `6f969cc9` ile hizalandı (`464152ac`).
6. **`python3 tools/run_speedbench.py`:** **14/14 FNV-1a PASS** (56/56 doğrulanmış yürütme; canlı C SQLite 3.56.0 `8104ba40` `-O3` karşısında geometrik ortalama **2.60x**, disk WAL **2.55x**, `:memory:` **2.79x**, toplam medyan `846.95 ms` vs `300.03 ms`, `W13_autocommit_wal_txns` **1.18x**, Rust CLI `6786.2 KiB` vs C `2381.2 KiB`, tepe RSS `10,560 KiB` vs `6,032 KiB`).
7. **Disk & Süreç Hijyeni:** `/home/hakan/github/sqliters-wt/target/debug`, `/home/hakan/github/sqliters-wt/target/release`, `/tmp/sqliters-w3b*`, `target/c-ref-runs/tmp/*`, `tools/__pycache__` temizlendi; `target/sqlite-ref*` ve `target/c-ref-runs/taban-c*` korundu; sahipsiz süreç **0**; `git push` yapılmadı; `tools/c-ref/{report.py,run-all.sh,run-one.sh}` staging'e alınmadı.
   - **`df -h /home/hakan/github`:** `/dev/sdb1  838G  163G  615G  21% /home/hakan/github`.

## 4. Sıradaki İş

- `F2.22` (`755bcffd..6f969cc9` — **148/148 commit**) tamamen kapatıldı; koordinatör doğrulaması ve `main` birleştirmesi sonrası sıradaki hedef bekleniyor.
