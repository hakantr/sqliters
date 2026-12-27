# Faz G — Bellek ve Disk Güvenceleri Tasarım ve Doğrulama Raporu (`FG.1`–`FG.4`)

Bu belge, `sqliters` çalışma alanında `#![forbid(unsafe_code)]` (işletim sistemi çağrıları yalnızca `crates/sqliters-vfs/src/sys/` altında) ve sıfır harici crate kısıtları altında bellek (`SQLITE_NOMEM`) ve disk (`SQLITE_FULL` / `SQLITE_IOERR_*`) güvencelerinin C SQLite (`3.56.0`, trunk `755bcffd`) düzeyine çıkarılma envanterini, karar eşliğini ve gerçek işletim sistemi sınır kanıtlarını belgeler.

---

## 1. `FG.1` — Veriye Bağlı Büyüyen Ayırmaların Envanteri ve `MemBudget` + `try_reserve` Kapsamı

### 1.1 Tasarım İlkeleri (`AGENTS.md` R+ Kararı)
- **Hayalet bayt yok:** `MemBudget` yalnızca Rust'ın gerçekte ayırıp tuttuğu tampon baytlarını sayar (`MemGuard` RAII; `Drop` anında eksiksiz iade). `len == 0` istekleri sıfır baytla (`MemGuard::none()`) döner.
- **Sıcak döngü sıfır ek yük:** `try_reserve_guarded`, `Mem::set_str`/`set_blob`, `StrAccum::enlarge`, `JsonString::grow`, `YyParser::yy_grow_stack` ve `Fts5Hash::sync_budget` yalnızca kapasite aşıldığında (soğuk büyütme yolu) veya kaba 4 KiB adımlarında atomik sayaçlara dokunur.
- **Önce bütçe + `try_reserve`, sonra kopya:** Büyük büyümelerde ayırma reddi (injected fault, `hard_heap_limit`, `SQLITE_CONFIG_HEAP` veya işletim sistemi `TryReserveError`) panik / `abort` yerine düzenli `SQLITE_NOMEM` döner.

### 1.2 Crate Bazlı Envanter ve C Karar Eşliği

| Crate / Modül | Tampon / Yapı | C Referansı | `FG.1` Mekanizması |
|---|---|---|---|
| `sqliters-types/src/membudget.rs` | Merkezi bütçe yardımcıları (`try_alloc_bytes`, `try_alloc_vec`, `try_reserve_guarded`, `alloc_zeroed`, `status_parser_stack_highwater`) | `malloc.c` (`mallocWithAlarm`, `sqlite3Malloc`), `status.c` | `hard_heap_limit`, `soft_heap_limit`, `SQLITE_CONFIG_HEAP`, `SQLITE_CONFIG_PAGECACHE`, `faultsim`, `try_reserve_exact` + `release_memory` yeniden denemesi |
| `sqliters-types/src/json/mod.rs` | `JsonString::buf` (`json()`, `json_array()`, `json_object()`, `json_group_array()`, `json_group_object()`, `json_patch()`, `jsonb()`) | `json.c:586-625` (`jsonStringGrow`) | 100 B statik eşik aşıldığında `membudget::charge` + `buf.try_reserve` + RAII `MemGuard`; redde `JSTRING_OOM` → `SQLITE_NOMEM` |
| `sqliters-pager/src/pcache.rs`, `lib.rs`, `wal.rs` | Sayfa önbelleği (`PgHdr.data`), `Pager::tmp_space`, WAL kurtarma/yazma tamponları | `pcache1.c` (`pcache1AllocPage`), `pager.c`, `wal.c` | Her sayfa `Kind::Page` slot/overflow bütçesinde; WAL çerçeve ve kurtarma tamponları `alloc_zeroed` / `try_reserve_exact` |
| `sqliters-pager/src/memjournal.rs` | Bellek içi / taşmalı geri alma günlüğü yığın parçaları (`Mem::chunks`) | `memjournal.c:278` (`memjrnlWrite` → `sqlite3Malloc`) | Her parça `membudget::alloc_zeroed(chunk_size, Kind::Heap)` + `chunks.try_reserve(1)` + RAII `MemGuard`; `truncate()`/`Drop` anında iade |
| `sqliters-btree/src/integrity.rs` | `PRAGMA integrity_check` sayfa başvuru bit haritası (`IntegrityCk::pg_ref`) | `btree.c:11264` (`sqlite3DbMallocZero`) | `membudget::alloc_zeroed` + RAII `_pg_ref_guard`; OOM'da `SQLITE_NOMEM` |
| `sqliters-btree/src/lib.rs`, `btcursor.rs` | Taşmalı kayıt okuması (`read_payload_full`), taşmalı indeks anahtarı araması (`cell_key`), kaydedilmiş imleç anahtarı (`saveCursorKey`) | `btree.c:6633`, `btree.c:5534` (`sqlite3Malloc`) | `membudget::alloc_zeroed` + `try_reserve_exact`; normal sayfa içi aramalarda sıfır ek maliyet |
| `sqliters-vdbe/src/vdbemem.rs` | VDBE kayıt tamponları (`Mem::z`, `set_str`, `set_blob`, `expand_blob`, `expand_blob_unbudgeted`) | `vdbemem.c:188, 309` (`sqlite3VdbeMemGrow`, `sqlite3VdbeMemExpandBlob`) | Büyüme gereken yolda `charge` + `try_reserve` **kopyalamadan önce** yapılır; yetersizlikte `malloc_failed` + `SQLITE_NOMEM` |
| `sqliters-vdbe/src/printf.rs` | `StrAccum` (`printf()`, `format()`, `group_concat()`, `quote()`, `strftime()`) | `printf.c:1221-1264` (`sqlite3StrAccumEnlarge`) | `enlarge()` içinde `membudget::charge(sz_new)` + `try_reserve_exact` + RAII `MemGuard`; redde `ACC_NOMEM` |
| `sqliters-vdbe/src/vdbesort.rs` | Sıralayıcı bellek havuzu (`aMemory`, `SorterList`), `PmaWriter::buffer`, `PmaReader`, `merge` birleştirme vektörleri | `vdbesort.c` (`vdbeSorterWrite`, `vdbePmaWriterInit`, `vdbeSorterMerge`) | `a_memory_guard`, `list_guards`, `PmaWriter::try_new` (`try_alloc_bytes`), `merge` `try_reserve_exact` |
| `sqliters-codegen/src/parse.rs` | Lemon derin ayrıştırıcı yığını (`YyParser::yystack`, >100 düzey) | `parse.y` (`yyGrowStack`) | `yy_grow_stack` içinde `membudget::charge` + `try_reserve_exact` + `SQLITE_STATUS_PARSER_STACK` tepe kaydı |
| `sqliters-ext/src/fts5_index.rs`, `carray.rs`, `rtree/geopoly.rs` | FTS5 bellek içi belirteç/belge-listesi karma tablosu (`Fts5Hash`), `carray`, `geopoly` | `fts5_hash.c` (`sqlite3Fts5HashWrite`), `carray.c`, `geopoly.c` | `Fts5Hash` 4 KiB kaba adımlı `MemGuard` + `oom` yayılımı (`SQLITE_NOMEM`), `clear()`/`flush` anında iade; `carray` ve `geopoly` `charge` + `try_reserve` |
| `sqliters-core/src/{session,rbu,vec1,misc_ext}` | `session`, `rbu`, `vec1`, `zipfile`, `deflate`, `fossildelta`, `fileio` büyük tamponları | `sqlite3session.c`, `sqlite3rbu.c`, `zipfile.c` | `MemGuard` + `try_reserve_exact` (önceki turlarda bağlandı ve doğrulandı) |

---

## 2. `FG.2` — Kararlı Güvenli Rust (`#![forbid(unsafe_code)]`) OOM Dayanıklılık Modeli

### 2.1 İki Çalışma Kipinde Elde Edilen Güvenceler

1. **Bütçe Ayarlı Kip (`PRAGMA hard_heap_limit`, `PRAGMA soft_heap_limit`, `SQLITE_CONFIG_HEAP`, `SQLITE_CONFIG_PAGECACHE`):**
   - **Güvence:** Bütçe sınırı işletim sistemi fiziksel/cgroup belleğinin altında makul bir payla ayarlandığında (`hard_heap_limit < MemoryMax`), tüm veriye bağlı büyük büyümeler (sayfa önbelleği, kayıtlar/`Mem`, `StrAccum`, `JsonString`, `vdbesort`, `MemJournal`, `integrity_check`, taşmalı B-Tree anahtarları, FTS5 dizinleme, derin SQL ayrıştırıcı yığını) sistem belleği tükenmeden önce `MemBudget` kapısında yakalanır.
   - **Sonuç:** Süreç **paniklemez / OOM-kill yemez**, düzenli `SQLITE_NOMEM` (`out of memory`) döner; `sqlite3VdbeHalt` etkin deyim/işlemi geri alır; önceki commit'li veritabanı içeriği bozulmadan kalır ve `PRAGMA integrity_check` `ok` verir.

2. **Bütçe Ayarsız Kip (Saf İşletim Sistemi Bellek Sınırı / `cgroup MemoryMax`):**
   - **Büyük büyümeler:** `try_reserve` / `try_reserve_exact` kullanan tüm büyük tamponlar işletim sistemi `ENOMEM` döndürdüğünde panik yerine `SQLITE_NOMEM` üretir.
   - **Kararlı güvenli Rust'ın bilinen sınırı (`AGENTS.md` R+):** Rust `std` içinde küçük sabit ayırmalar (`Box::new`, `HashMap` küçük düğüm eklemeleri, küçük `String`/`Vec` büyümeleri, `Arc::new`) kararlı güvenli API'de hata dönemez (`alloc::alloc::handle_alloc_error` → `abort`). Ayrıca Linux çekirdeği aşırı bellek tahsisinde (`overcommit`) `malloc` başarısızlığı döndürmek yerine cgroup `MemoryMax` eşiğinde doğrudan `SIGKILL` (OOM-killer) uygulayabilir — bu durum C SQLite için de (varsayılan `glibc malloc` ile, `hard_heap_limit`/`SQLITE_CONFIG_HEAP` olmadan) aynıdır.
   - **Önerilen üretim yapılandırması:** Bellek kısıtlı ortamlarda (`cgroup MemoryMax`) C SQLite'ta olduğu gibi `PRAGMA hard_heap_limit` (ve isteğe bağlı `soft_heap_limit` + `memory-management` feature'ı) ayarlanmalıdır; bu yapılandırmada `sqliters` ile C SQLite aynı güvenlik özelliklerini sağlar.

### 2.2 C `sqlite3VdbeHalt` ve Pager/Journal Hata Kurtarma Karar Eşliği (`FG.3` Özeti)
- **`SQLITE_NOMEM` / `SQLITE_FULL` / `SQLITE_IOERR_*` geri alma (`vdbeaux.c:2950-3030`):** Yazma işlemi sırasında bu kodlardan biri oluştuğunda deyim geri alma günlüğü / etkin işlem geri alınır, açık imleçler kapatılır/trip edilir ve bir sonraki sorgu temiz committed anlık görüntüyü görür.
- **Disk dolması (`ENOSPC`):** `DELETE` rollback journal kipinde günlük yazımı veya commit faz-1 sayfa yazımı `ENOSPC` döndüğünde `Pager` hata durumuna geçer, `rollback` eski veritabanı imajını korur ve hata durumunu temizler (`pager_end_transaction`). `WAL` kipinde yarım kalan çerçeveler commit işaretçisine (`db_size > 0`) ulaşmadığından okuyucular tarafından yok sayılır; rollback + `PRAGMA integrity_check` `ok` döner.
- **Sıralayıcı geçici dosya `ENOSPC`:** `vdbesort.rs` (`PmaWriter::flush`) VFS `SQLITE_FULL` / `SQLITE_IOERR_WRITE` hatasını yakalayıp deyimi sonlandırır ve geçici dosyayı serbest bırakır.

---

## 3. `FG.3` — Gerçek İşletim Sistemi Sınır Testleri (`cgroup MemoryMax` & `tmpfs ENOSPC`) ve Hata Enjeksiyon Kanıtları

### 3.1 Otomatik Entegrasyon Testi (`tests/phase_g_os_oom_and_enospc.rs`)
- `hard_heap_limit_recovers_cleanly_across_insert_sort_window_json_fts5_and_vacuum`: 6 iş yükünün tamamında (`INSERT` + çoklu indeks, `ORDER BY` sıralama, pencere toplama, `json_group_array`, FTS5 dizinleme, `VACUUM`) düzenli `SQLITE_NOMEM`, geri alma, `PRAGMA integrity_check = ok` ve commit'li satırların %100 korunması (**PASS**).
- `max_page_count_full_recovers_in_delete_and_wal_modes`: `DELETE` ve `WAL` kiplerinde `SQLITE_FULL` kurtarması + `PRAGMA integrity_check = ok` + alan açıldıktan sonra normal yazımın sürmesi (**PASS**).

### 3.2 Gerçek OS Sınır Karşılaştırması (`tools/c-ref/check-os-limits.sh`: Rust `sqliters` vs C `sqlite3_ext` `3.56.0`)
- **Süit A — Gerçek `cgroup` (`systemd-run --user --scope -q -p MemoryMax=64M -p MemorySwapMax=0`) + `PRAGMA hard_heap_limit`:**
  - 6/6 senaryo (`insert_multi_idx`, `order_by_sort`, `window_agg`, `json_group_array`, `fts5_index`, `vacuum`) hem Rust hem canlı C `sqlite3_ext` üzerinde **PASS**: sıfır OOM-kill / sinyal, düzenli `out of memory` (`rc=1`), `PRAGMA integrity_check = ok`, commit'li satırlar %100 sağlam.
- **Süit B — Gerçek `2 MiB tmpfs` `ENOSPC` (`sudo mount -t tmpfs -o size=2M`, `trap` ile garantili `umount` + temizlik):**
  - 5/5 senaryo (`enospc-del-insert`, `enospc-del-update`, `enospc-vacuum`, `enospc-sorter`, `enospc-wal-insert`) hem Rust hem canlı C `sqlite3_ext` üzerinde **PASS**: sıfır çökme, düzenli `database or disk is full` / I/O hatası (`rc=1`), `PRAGMA integrity_check = ok`, commit'li satırlar %100 sağlam.

### 3.3 Tcl Hata Enjeksiyon Süitleri (10/10 PASS — 52,722 / 52,722 alt test, 0 hata)

| Süit | Sonuç |
|---|---|
| `malloc.test` | **1,550 / 1,550 PASS** |
| `malloc3.test` | **1,034 / 1,034 PASS** |
| `malloc4.test` | **28 / 28 PASS** |
| `ioerr.test` | **10,884 / 10,884 PASS** |
| `ioerr2.test` | **2,619 / 2,619 PASS** |
| `incrvacuum_ioerr.test` | **4,393 / 4,393 PASS** |
| `pagerfault.test` | **12,910 / 12,910 PASS** |
| `walfault.test` | **2,393 / 2,393 PASS** |
| `btreefault.test` | **281 / 281 PASS** |
| `sortfault.test` | **16,630 / 16,630 PASS** |

---

## 4. `FG.4` — `pcache2.test` Kapanışı, `sapmalar.tsv` Değerlendirmesi ve `F7.1` Performans Gerileme Bekçisi

### 4.1 `pcache2-1.4` (`BtShared.pTmpSpace`) Tam C Eşitliği
- `crates/sqliters-btree/src/lib.rs` ve `btcursor.rs`: `BtShared`'ın sayfa boyutundaki gerçek geçici tamponu (`bal_tmp`, `defragment_page`/`rebuild_page`/`allocate_space` tarafından kullanılan) ilk yazma imlecinde (`bc_cursor(..., wr_flag=true)`) `allocate_temp_space()` (`btree.c:2913-2945`) ile `Kind::Page` bütçesinden ayrıldı ve `close_with_wal_checkpoint()` / `Drop` anında `free_temp_space()` (`btree.c:2950`) ile iade edildi (**hayalet bayt yok**).
- Doğrulama: `sqlite/test/pcache2.test` **6/6 PASS = C** (`pcache2-1.4` sonucu birebir `0 13 13`), `dbstatus.test` yalnızca mevcut 6 kalıcı `bellek-bayt` alt testi dışında 0 gerileme, `btreefault.test` **282/282 PASS**.
- `sqlite/test/pcache2.test` kaydı `tools/c-ref/sapmalar.tsv`'den çıkarıldı (`C ile eşit`).

### 4.2 `tools/c-ref/sapmalar.tsv` 128 `geçici` `bellek-sayi` Kaydının Kapanış Değerlendirmesi
- 128 `geçici` dosyanın **tamamı** (`128/128`) `--release` `tclsuite` + `testfixture` ile doğrulandı; OOM yayılımında ortaya çıkan son 5 karar eşliği açığı (`SQLITE_IOERR_NOMEM → SQLITE_NOMEM` `vdbe.c:9745`, `ROUND` `PrintfError::NoMem`, `yy_grow_stack` `oom_fault()`, `rename.rs` `SQLITE_NOMEM` önceliği, `nested_trace_start` gereksiz `vmprintf` ve `bc_trip_parked` `errCode = rc` `btree.c:4525`) kapatılarak **128/128 PASS (0 başarısız alt test)** sağlandı.
- C `taban-c.tsv` karşılaştırması: `0` dosya tam alt test sayısında C ile çakıştı (kalan fark yalnızca C'nin `Expr`/`Select`/`SrcList`/`VdbeOp`/`HashElem` sabit `struct` `malloc`'larından geliyor); tüm büyüyen veri tamponları `FG.1`'de bütçelendiği için **128/128 kayıt `geçici` → `kalıcı`** durumuna yükseltildi (`sapmalar.tsv`: `0 geçici`, `134 kalıcı`).

### 4.3 `F7.1` Performans Gerileme Bekçisi (`K-6` Kuralı)
`python3 tools/run_speedbench.py --warmup 1 --trials 3` (`yetenek` Faz G sonrası vs C `3.56.0 -O3`):
- **FNV-1a eşliği:** **14/14 %100 eşit** (56/56 doğrulandı).
- **Geomean (`Rust/C`):** **4.03x** (`F7.1` tabanı: `4.06x` — **gerileme yok, hafif iyileşme**; `disk_wal`: `3.54x` vs `3.54x`, `:memory:` uzantı: `6.47x` vs `6.70x`).
- **Toplam medyan:** **1,435.37 ms** vs C `309.03 ms` (`4.64x`, `F7.1`: `1,480.76 ms` / `4.83x`).
- **CLI ikili boyutu:** `7,954.1 KiB` (`F7.1`: `7,956.9 KiB`); **Suite Peak RSS:** `11,400 KiB` vs C `6,084 KiB` (`F7.1`: `10,968 KiB` vs `6,024 KiB`).
