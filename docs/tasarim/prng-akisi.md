# sqlite3_randomness akışı: C çağrı yerleri ↔ port (Y-46)

C'de tek bir ChaCha20 üreteci vardır (random.c). Test derlemesinde (`SQLITE_TEST`, testfixture) tohum
`unixRandomness`'ten (os_unix.c:7136-7138) sıfırlar olarak gelir; bu yüzden akış her koşuda aynıdır ve
bir testin sonucu, akıştan çekilen **bayt sayısına ve sırasına** bağlıdır. Port'ta üreteç
`sqliters_types::prng` (random.c portu); testfixture/tclsuite başta `set_zero_entropy(true)` der
(`harness.rs:1897`).

Kapalı envanter: `grep -n sqlite3_randomness sqlite/src/*.c` (os_win.c hariç, test*.c ayrı), ayrıca
`sqlite/ext/**` ve `shell.c.in`. Doğrulama: C testfixture (gdb ile `sqlite3_randomness` kesme noktası) ve
port (geçici iz) aynı betiklerde karşılaştırıldı; betik ve çıktılar bu belgenin sonunda.

## 1. Çekirdek (src/*.c)

| C yeri | koşul, bayt | port karşılığı | durum |
|---|---|---|---|
| select.c:2430 `sqlite3ColumnsFromExprList` | aynı ad üçüncü çakışmadan sonra (`cnt>3`), 4 bayt, `cnt` ezilir | `sqliters-codegen/src/select.rs` (`cnt>3` bloğu, `++cnt` `wrapping_add`) | **eksikti, eklendi** |
| os_unix.c:6331 `unixGetTempname` | her aday ad için 8 bayt (`%llx`), en çok 12 deneme | `sqliters-vfs/src/sys/unix.rs` `named_temp_path`; `OsVfs::open` artık `make_temp_file_path` -> `sys::unix::unix_get_tempname` | **ikinci yol (`/dev/urandom`, 10 bayt hex) kaldırıldı** |
| os_unix.c:6622 `fillInUnixFile`/`unixOpen` | `randomnessPid!=getpid()` ise `sqlite3_randomness(0,0)` | yok (port süreç çatallamaz; `randomnessPid` yalnız `unixRandomness` çağrılınca yazılır). Gözlenebilir yalnız `prng_seed` (iPrngSeed!=0) ile tohumlanmışken ilk dosya açılışında üreteci sıfırlaması | kapsam bulgusu |
| main.c:4343 `SQLITE_TESTCTRL_PRNG_SEED` | `iPrngSeed=x; sqlite3_randomness(0,0)` | `prng::set_seed` (var; çağıran yok: CLI `.testctrl prng_seed` "not supported") | kapsam bulgusu |
| main.c `PRNG_SAVE/RESTORE/RESET` | durum kopyası | `prng::save_state/restore_state/reset`, Tcl `save_prng_state` ... (harness.rs:4078) | eşit |
| random.c:59 | N<=0 sıfırlar; ilk çağrıda `sqlite3OsRandomness(vfs_find(0), 44)` | `prng::randomness`, `os_randomness` (seed!=0 -> sıfırlar + 4 bayt tohum; test -> sıfır; yoksa /dev/urandom) | eşit. Varsayılan VFS'nin `xRandomness`'i port'ta **çağrılmıyor** (`Vfs::randomness` hiçbir yerde çağrılmıyor; yalnız sarmalayıcılar iletir). Test VFS'leri (test6/testvfs/quota) altındakine devreder, yani gözlenebilir fark yok |
| func.c:604 `randomFunc` | `random()`, 8 bayt | `sqliters-vdbe/src/functions.rs` "RANDOM" | eşit |
| func.c:638 `randomBlob` | `randomblob(n)`, n<1 ise 1, n bayt | "RANDOMBLOB" | eşit |
| vdbe.c:5902 `OP_NewRowid` | `useRandomRowid`, döngüde 8 bayt, en çok 100 | `vdbe.rs:6261` `host.randomness()` -> `vdbe_host.rs:1766` | eşit |
| (karşılığı VDBE dışı) | aynı karar | `sqliters-btree/src/lib.rs:3311` `next_rowid` (yalnız `schema.rs:3134,3264`: sqlite_schema'ya ekleme; en büyük rowid i64::MAX olmadıkça çekmez) | kapsam bulgusu: C'de sqlite_schema ekleri de OP_NewRowid'dir; yardımcı yol aynı baytı çeker |
| vdbeaux.c:3104 `sqlite3VdbeMakeSuperJournal` (super journal adı) | her deneme 4 bayt (`%06X9%02X`) | `sqliters-pager/src/super_journal.rs:212` | eşit |
| vacuum.c:228 `sqlite3RunVacuum` | 8 bayt (`vacuum_%016llx`) | `vdbe_host/vacuum.rs:180` | eşit (ama aşağıya bakın: geçici veritabanı günlüğü) |
| pager.c:1553 `writeJournalHdr` | `journalMode!=MEMORY`, 4 bayt | `sqliters-pager/src/lib.rs:2672` | eşit |
| wal.c:2453 `walCheckpoint` | `eMode>=RESTART` (RESTART **ve** TRUNCATE), 4 bayt, kilitlemeden önce | `wal.rs` `checkpoint` (kilitten önce) ve `checkpoint_heap_memory` | **yalnız TRUNCATE çekiyordu; RESTART da çeker** |
| wal.c:3990 `walRestartLog` | `readLock==0 && nBackfill>0`, 4 bayt | `wal.rs` `wal_restart_log` (iki yol) | eşit |
| wal.c:4215 `walWriteToLog`/`sqlite3WalFrames` | `iFrame==0 && nCkpt==0`, 8 bayt | `wal.rs` (salt) | eşit |
| bitvec.c:451 `sqlite3BitvecBuiltinTest` | test işlevi (`.testctrl bitvec_test`), 4 bayt | port'ta işlev yok (Tcl `bitvec_test` listede, bitvec.test kullanmıyor) | kapsam bulgusu |
| loadext.c:330 | API tablosu | — | — |

## 2. Test düzeneği (src/test*.c)

| C yeri | port |
|---|---|
| test_func.c:63,68 `randstr(min,max)`: aralık varsa 4 bayt, sonra **n bayt** (n==0 iken `sqlite3_randomness(0,..)` **üreteci sıfırlar**) | `functions.rs` "RANDSTR" ve `harness.rs:1741/1745`; n==0 sıfırlama korumayla atlanıyordu, kaldırıldı |
| test1.c:7611 `reset_prng_state` | harness.rs:4086 |
| test6.c:211 (`iFinal`, 4 bayt), :239 (1 bayt), :324 (sektör boyu) | `sqliters-tcltest/src/crash.rs:156,180,229` (R28) |
| test_quota.c:1309 `tclQuotaCallback` (4 bayt, değişken adı) | `quota.rs` `tcl_quota_callback`: sayaç kullanıyordu (akıştan çekmiyordu), akıştan çeker hâle getirildi |

## 3. Eklentiler ve kabuk

| C yeri | port |
|---|---|
| fts5_main.c:3866 (bağlantı açılışında 16 bayt, `aLocaleHdr`) | `sqliters-ext/src/fts5/main.rs:1963` (eşit; her bağlantıda) |
| diskused.c:480 (16 bayt) | `misc_ext/diskused.rs:329` |
| sqlite3recover.c:2434 (`nByte==16` okumasında 16 bayt) | `misc_ext/recover.rs:675` (eşit) |
| shell.c.in:2827 (`edit()` geçici ad, `FCNTL_TEMPFILENAME` -> unixGetTempname 8 bayt), 6879 (`newTempFile`, 12 karakterde bir 8 bayt), 7898 (`.ar` zip tablo adı), 13563 (`.testctrl prng_seed random`) | `sqliters-cli/src/shell_funcs.rs:157`, `dotcmd.rs:445` (6879); 7898 (`.ar` zip) ve 13563 (`.testctrl prng_*`) port'ta yok (kapsam bulgusu) |
| uuid.c:173, sqlite3expert.c:1019/1601, sqlite3rbu.c:4023, tmstmpvfs.c:961, vec1.c:2069 | port'ta ilgili eklenti yok |

## 4. Fazla tüketici ve ayrılık taraması

- `sqliters-vfs/src/lib.rs` `make_temp_file_path` (yedek ad, `/dev/urandom` 10 bayt): C'de karşılığı yok; kaldırıldı,
  tek yol `unixGetTempname`.
- `Vfs::randomness` varsayılanı `/dev/urandom` okur; hiçbir şey çağırmıyor (üreteç `prng::os_randomness`'ı kullanır).
- `vacuum.rs`: geçici (`pOut==0`) vacuum veritabanını zorla `journal_mode=memory` yapıyordu; C'de bu yok
  (vacuum.c, journalMode atanmaz): geçici sayfalayıcı DELETE kipinde `writeJournalHdr` ile 4 bayt çeker ve
  `sqlite3BtreeCopyFile` -> `backupOnePage` ana veritabanında 4 bayt daha. Zorlama kaldırıldı.

## 5. Kanıt: tüketim sonrası `select random()` (C testfixture ile port)

`/tmp/.../scratchpad/prngchk/p.tcl`: her parçada `reset_prng_state`, tüketici, sonra `select random()`. 22 parça
(açılış, sütun adları 7 ve 11 çakışma, geçici dosya, günlük, WAL, WAL restart/truncate/boş, exclusive WAL, super journal,
vacuum, NewRowid rastgele, random/randomblob/randstr/randstr(0,0), fts5, yeni bağlantı, geçici ad, deyim günlüğü,
sıralayıcı). Önce: yalnız `vacuum` ayrılıyordu (select.c ve WAL restart parçalarında gdb ile bayt sayıları da
doğrulandı); sonra 22/22 aynı. `w.tcl`: WAL başlığı salt baytları (4 ardışık WAL, restart/truncate sonrası), günlük
başlığı nonce'ı, `create table as select` sütun adları (`a,a:1,..,a:3841800735,...`) ve sonraki `random()` C ile
bayt bayt aynı.
