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
