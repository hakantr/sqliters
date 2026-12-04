# Devir notu: bellek-butce (bellek bütçesi, R+)

Dal: `bellek-butce` (774d7103'ten). Tasarım: `AGENTS.md` → "Bellek ve kaynak güvenceleri … (R+)" ve "Bilinçli sapmalar". Bu belge kendi başına yeterlidir.

## Yapılanlar

| Commit | İş | Etki |
|---|---|---|
| 70b916ea | `tools/c-ref/report.py`: `classify <c-etiketi> <etiket>` ("C ile eşit" / "bilinçli sapma (tanıma uyuyor)" / "fark"), `summary <etiket> [<c-etiketi>]` yeni sütunlar (7: eşit/sapma/fark, 8: sapma türü); `tools/c-ref/sapmalar.tsv` (başlık satırı, kayıt yok) | araç |
| 4fb1f319 | `sqliters-types/src/membudget.rs`: süreç düzeyi sayaçlar (MEMORY_USED, MALLOC_SIZE, MALLOC_COUNT, PAGECACHE_USED/OVERFLOW/SIZE), RAII `MemGuard`, soft/hard sınır (malloc.c mallocWithAlarm sırası), `SQLITE_CONFIG_PAGECACHE` yuvaları + `pcache1UnderMemoryPressure` (pcache1FetchStage2 adım 3/4'te), `sqlite3_config_memstatus`, hata enjeksiyonu (`test_malloc.c` MemFault: delay/repeat/benign). Bütçe noktaları: pcache1AllocPage (createFlag==1'de benign; başarısız → `Stage2::Refused` → fetch stress → NOMEM), `Pager.pTmpSpace` (pager.c:3872), `BtShared.pTmpSpace` (ilk yazma imleci, btree.c:2903), sıralayıcı kaydı (`vdbeSorterWrite`). `cache_put` (backup/VACUUM sayfa kopyası) artık sessizce sayfa atmıyor, NOMEM dönüyor. Tcl: `sqlite3_memory_used/highwater`, `sqlite3_status`, `sqlite3_soft_heap_limit(64)`, `sqlite3_hard_heap_limit64`, `sqlite3_config_pagecache`, `sqlite3_config_memstatus`, `sqlite3_memdebug_fail/pending/malloc_count`, `sqlite3_malloc/realloc/free`, `sqlite3_db_release_memory`, `sqlite3_release_memory`, `test_set_config_pagecache`/`test_restore_config_pagecache` (tester.tcl:2496), `MEMDEBUG` ve `FAULTSIM(oom-transient/oom-persistent)` (malloc_common.tcl) | memsubsys1 23/23, memsubsys2 25/25, pcache2 6/6, shrink 3/3 C ile eşit; pagerfault 1367/1367 (C 31079: bellek-sayi) |
| (bu commit) | `SqliteError::new(NoMem, _)` iletisi her zaman "out of memory" (sqlite3_errmsg: `db->mallocFailed` → `sqlite3ErrStr(SQLITE_NOMEM)`); `sapmalar.tsv` 81 `bellek-sayi` kaydı; `docs/SAPMALAR.md` | fts5fault8 vb. "vtable constructor failed" iletisi düzeldi |

## Doğrulama (etiket `bellek-2`, 201 dosya: malloc/fault/status/pcache/shrink/memsubsys/capi3 …; ikili `target/c-ref-runs/bin/bellek2/tclsuite`)
`report.py classify taban-c bellek-2`: C ile eşit 54, bilinçli sapma (tanıma uyuyor) 81, fark 66. rd2'ye göre geçen alt test sayısı hiçbir dosyada düşmedi; "daha kötü" görünen dosyaların nedeni (aşağıda) bütçeden bağımsız ya da önceden gizli kalan açıklardır:

- Ortam: `lock2`, `pragma3`, `wal`, `pager1`, `walvfs` (script-error "No such file or directory"): koşucunun PATH'inde `testfixture` yok (`cbin` yalnız `sqlite3` içeriyor); rd2'de var olan bir ortam farkı. Aynı dosyalar ana dizinden doğrudan koşulunca geçiyor (lock2 11/11, pragma3 23/23, wal 580/580).
- Önceden gizli kalanlar: `do_faultsim_test` artık oom turlarını gerçekten koşuyor, `-prep` ve `-body` ilk kez çalışıyor: `dbpagefault` (`no such vfs: memdb`), `swarmvtabfault`/`unionvtabfault` (`unionvtab` statik uzantısı yok), `fts5fault6` (`sqlite_orig` komutu yok), `returningfault-2` (Tcl vtab "reentrant call into active Connection", nfail=0: bellek değil), `walvfs` (`db` yok). Bunlar bellek hattının işi değil, ama dosyalar artık gerçek durumlarını gösteriyor.
- **Gerçek NOMEM hatası (kodlama hatası, kapanmadı): `walfault-9-oom-*`** (6 alt test). `BEGIN; INSERT; SAVEPOINT s; …; ROLLBACK TO s` sırasında sayfa ayırma NOMEM verirse `ROLLBACK TO` "out of memory" döner ama işlem açık kalır (C: `sqlite3VdbeHalt` NOMEM, `usesStmtJournal` yok → `sqlite3RollbackAll`); ardından COMMIT kısmen geri alınmış sayfaları yazar → "database disk image is malformed". Neden: `Stmt::Savepoint/Release/Begin/Commit/Rollback` hâlâ eski motor yolunda (`vdbe_host.rs:590` `WriteRoute::Engine`); `lib.rs:3083` NOMEM kuralı bu yolda `OP_Savepoint` hatasına uygulanmıyor. Eski motor kaldırılınca (f25 ajanı) savepoint'ler VDBE yolundan geçecek; o zaman `walfault-9` yeniden koşulmalı. Yineleme: /tmp betiği yerine `sqlite3_memdebug_fail 28 -repeat 1` ile yukarıdaki deyim dizisi.
- Düzeltilen gerçek hata: `Pager::cache_put` (backup/VACUUM başka sayfa boyutu) tampon ayrılamayınca sayfayı sessizce atıyordu; artık NOMEM dönüyor (pagerfault-26 bozuk veritabanı üretiyordu).

## Yarım iş
Yok; her şey commit'li. Çalışan arka plan koşusu yok.

## Sıradaki adımlar (öncelik sırasıyla)
1. **Vdbe `Mem` tamponları (`sqlite3VdbeMemGrow`)**: `Mem` değer tipi, klonlanıyor; RAII payı klonda yeniden alınmalı (klon sığmazsa NOMEM yayılmalı). Önce `vdbemem.rs` çağrı noktalarını (set_str/set_blob/expand_blob/zeroblob) C'nin `sqlite3VdbeMemGrow`/`sqlite3VdbeMemClearAndResize` çağrılarıyla eşle; `vdbe.rs` çok değişiyor, küçük ve yerel tutun.
2. Geçici tablolar (OP_OpenEphemeral): `Btree::open_private_temporary` zaten pager yolundan bütçeye giriyor (pTmpSpace + sayfalar); `sqlite3VdbeSorter*` kayıtları bütçeli. Kalan: `VdbeSorter.out`/PMA okuyucu tamponları (`PmaReader::next` record) ve `vdbeSorterWrite` aMemory kipi.
3. `sqlite3_db_status(CACHE_USED)`: `cache_memory_used()` hâlâ `size_of::<CachedPage>`+`PgIdent` ekliyor; C `sqlite3PcacheMemUsed()` gerçek sayfa tamponlarını sayar. dbstatus-1.x için `bellek-bayt` kaydı ya da C formülü (nPage*(szPage+szExtra+PgHdr1)) gerekir. `dbstatus` ayrıca SCHEMA_USED/STMT_USED/LOOKASIDE bekliyor (bayt, `bellek-bayt` adayı: Tcl `foreach ::var` ile ilgili bir script-error de var: "can't use non-numeric string").
4. Bağlantı düzeyi sayaç: `MemGuard` bugün yalnız süreç düzeyinde sayıyor; `sqlite3_db_status` ve `sqlite3_db_release_memory` için bağlantı payı gerekirse `Pager` başına sayaç ekleyin (`db_release_memory` bugün tüm pager'lara `shrink` uyguluyor, C ile aynı).
5. `sqlite3_release_memory(N)` ve soft sınır alarmı: referans C `SQLITE_ENABLE_MEMORY_MANAGEMENT` ile derlenmemiş (`sqlite_options(memorymanage)=0`), bu yüzden bugün 0 dönüyor; bu seçenek eklenirse süreç düzeyi bir LRU kayıt defteri gerekir (önbellekler bağlantılarına ait).
6. `cache_put` ve kabukta kalan "sessiz" tampon yolları (`Shadow` yan kopyası) bütçesiz.
7. Gerçek sınır duman testi (madde 6 iş emri): cgroup `MemoryMax` (`systemd-run --user --scope -p MemoryMax=…`) ve küçük tmpfs'te `ENOSPC`; ölçüt: süreç ölmez, NOMEM/FULL döner, `integrity_check` temiz. Yapılmadı; `docs/REFERANS_C.md`'ye çalıştırma tarifi yazılmadı.
8. Performans: sıcak yolda yalnız sayfa **ayırma**sında bir `Mutex` + birkaç atomik işlem var (isabetlerde yok). Kaba ölçüm: select4/index dosya süreleri rd2 ile aynı (1 sn çözünürlük). Kesin ölçüm `benchmarks/` altında yapılmadı (bu ajanın yazma izni yok).

## Kullanıcı kararı gereken
- `SqliteError::new(NoMem, mesaj)` iletiyi her zaman "out of memory" yapıyor (sqlite3_errmsg davranışı). `ErrorCode::IoErr`'in uzantılı `IOERR_NOMEM` kodu bu kurala girmiyor; C'de de ayrı ileti. Onay istenir.
- `Pager.pTmpSpace` ve `BtShared.pTmpSpace` yalnız bütçe payı olarak tutuluyor (gerçek tampon yok); "gerçek bayt sayılır" ilkesinden küçük bir sapma. Ayrıca sayfa boyutu değişince pager tmp yeniden ayrılamazsa eski pay korunuyor (C: NOMEM döner).
- `bellek-sayi` kaydı koşulu "Rust toplamı < C toplamı + enjeksiyon kullanan dosya": 81 dosyanın hepsinde alt testler yine de gerçek NOMEM tepkisini sınıyor mu (ör. fts5fault dosyalarında yalnız 314/33673)? Sapma kapsamı kullanıcı onayına sunuldu.
