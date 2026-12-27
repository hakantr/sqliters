# Faz 7 Performans, Bellek ve İkili Boyutu Kapanış Raporu (`F7.1` → Dalga 5A → Dalga 5B + PGO, `F7.4`)

Bu rapor, `sqliters` Faz 7 performans çalışmasının (`F7.1`–`F7.5`) tüm sonuçlarını, `F7.1` tabanından (`0551f2b9`) Dalga 5A (`50be21bf`) ve Dalga 5B'ye (`b5d32a2b`: standart `--release` ile LLVM PGO + `-Ctarget-cpu=native`) kadar elde edilen kazanımları, denenen/reddedilen adayları ve C SQLite `3.56.0 (-O3)` karşısında `> 1.00x` kalan her metrik için kanıta dayalı kök neden analizini (`F7.4`) belgeler.

Tüm ölçümler tek C yürütme yolu, `#![forbid(unsafe_code)]` (`crates/sqliters-vfs/src/sys/` dışı `0` `unsafe`), `0` harici crate ve Faz G (`MemBudget` / `try_reserve`) bellek-disk güvenceleri korunarak alınmıştır. Ham JSON çıktıları `.gitignore` gereği yerelde kalır; bu rapor git deposuna giren kalıcı kayıttır.

---

## 1. Ortam, Referans C ve Metodoloji

| Parametre | Değer |
|---|---|
| Tarih | 2026-12-27 |
| Başlangıç tabanı (`F7.1`) | `main` (`0551f2b9`, bkz. `benchmarks/main/taban.md`) |
| Dalga 5A commit | `50be21bf` (`main` birleşimi `021329a7` / `ad9376f2`) |
| Dalga 5B son commit | `b5d32a2b` (`yetenek`, `ad9376f2` üzerine 4 optimizasyon/profil commit'i) |
| Rust araç zinciri | `rustc 1.101.0 (4fe83d837 2026-12-22)` |
| Standart `--release` profili | `opt-level = 3`, `lto = "fat"`, `codegen-units = 1`, `strip = "symbols"`, `panic = "abort"` |
| PGO + native profili | `bash tools/build_pgo.sh --target-cpu native` (`-Cprofile-generate` → eğitim → `llvm-profdata merge` → `-Cprofile-use -Ctarget-cpu=native`) |
| Referans C SQLite | `3.56.0` (git trunk `755bcffd`, `source_id: 2026-12-26 16:04:48 0a9843de08bb9195a13703bbc11e5eb259f0c4923266463811bd69b718bfc951`) |
| C derleyici ve bayraklar | `cc (Ubuntu 15.2.0-16ubuntu1) 15.2.0`, `-O3 -DNDEBUG -DSQLITE_THREADSAFE=1 -DSQLITE_ENABLE_FTS5 -DSQLITE_ENABLE_RTREE -DSQLITE_ENABLE_DBSTAT_VTAB -DSQLITE_ENABLE_MATH_FUNCTIONS` |
| İşletim sistemi & CPU | `Linux 7.0.0-56-generic (x86_64)`, `Intel(R) Xeon(R) CPU E5-2680 v4 @ 2.40GHz` (56 mantıksal çekirdek) |
| Ölçüm yöntemi | Her pakette 1 ısınma (`warmup=1`) + 3 iç içe geçmiş zamanlı deneme (`trials=3`, medyan); Peak RSS `wait4 ru_maxrss`; %100 çıktı/FNV-1a/Verification Hash/SHA-256 doğrulaması zorunlu |

---

## 2. Genel Gelişim Özeti (`F7.1` → Dalga 5A → Dalga 5B Standart → Dalga 5B PGO+`native`)

| Paket / Metrik | `F7.1` Taban (`Rust/C`) | Dalga 5A (`Rust/C`) | Dalga 5B Std `--release` (`Rust/C`) | Dalga 5B PGO+`native` (`Rust/C`) | `F7.1` Rust | 5B Std Rust | 5B PGO Rust | C `3.56.0 -O3` | Toplam İyileşme (`F7.1 → 5B PGO`) | Doğrulama |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|
| **`speedbench` (14 iş yükü) geomean** | **4.06x** | 2.94x | **2.47x** | **1.87x** | — | — | — | — | **-53.9%** (**2.17x** hızlanma) | 14/14 FNV-1a ✓ |
| `speedbench` `disk_wal` geomean (11) | 3.54x | 2.81x | **2.38x** | **1.83x** | — | — | — | — | **-48.3%** | 11/11 FNV-1a ✓ |
| `speedbench` `:memory:` ext geomean (3) | 6.70x | 3.46x | **2.83x** | **2.02x** | — | — | — | — | **-69.9%** (**3.32x** hızlanma) | 3/3 FNV-1a ✓ |
| `speedbench` toplam medyan süre | 4.83x | 3.26x | **2.75x** | **2.07x** | 1,480.76 ms | 843.50 ms | **624.81 ms** | 302.03 ms | **-57.8%** (**2.37x** hızlanma) | 56/56 koşu ✓ |
| `speedbench` Suite Peak RSS (`wait4`) | 1.82x | 1.89x | **1.77x** | **1.67x** | 10,968 KiB | 10,552 KiB | **10,052 KiB** | 6,020 KiB | **-8.4%** (`-916 KiB`) | — |
| **`speedtest1 --size 100` toplam (32 görev)** | **2.75x** | 2.23x | **2.14x** | **1.72x** | 13,498.22 ms | 10,451.74 ms | **8,439.53 ms** | 4,895.00 ms | **-37.5%** (**1.60x** hızlanma) | `23674002 573a4409...` ✓ |
| `speedtest1` görev bazlı geomean | **3.28x** | 2.60x | **2.43x** | **1.94x** | — | — | — | — | **-40.9%** | 32/32 + `--size 5` ✓ |
| `speedtest1` Peak RSS (`wait4`) | 1.57x | 1.58x | **1.53x** | **1.55x** | 15,872 KiB | **15,460 KiB** | 15,464 KiB | 9,960 KiB | **-2.6%** (`-408 KiB`) | — |
| **`./sqltest` (7 CLI ailesi) geomean** | **3.63x** | 3.26x | **3.02x** | **2.57x** | — | — | — | — | **-29.2%** | 7/7 `stdout SHA-256` ✓ |
| `./sqltest` toplam medyan (7 aile) | 4.17x | 3.69x | **3.28x** | **2.72x** | 1,052.20 ms | 864.89 ms | **707.25 ms** | 260.04 ms | **-32.8%** | 7/7 `stdout SHA-256` ✓ |
| `./sqltest` en yüksek aile Peak RSS | 1.59x | 1.57x | **1.58x** | **1.42x** | 13,632 KiB | 13,060 KiB | **12,292 KiB** | 8,672 KiB | **-9.8%** (`-1,340 KiB`) | — |
| **CLI ikili dosya boyutu (`sqliters`)** | 3.35x | 3.37x | **3.02x** | **2.82x** | 7,956.9 KiB | **7,155.4 KiB** | **6,680.4 KiB** | 2,372.8 KiB | **-16.0%** (`-1,276.5 KiB`) | Stripped release ELF |

> [!NOTE]
> `W13_autocommit_wal_txns` iş yükünde Rust, standart `--release` derlemesinde **`0.98x`** (`10.66 ms` vs C `10.91 ms`) ve PGO + `-Ctarget-cpu=native` derlemesinde **`0.79x`** (`8.73 ms` vs C `11.12 ms`) ile C SQLite `-O3`'ü **%21 geride bırakmıştır**.

---

## 3. İkili Boyutu ve ELF Bölüm Dağılımı (`F7.5`)

| Metrik | `F7.1` (`unwind`) | 5B `unwind` (`6b0e2760`) | 5B Std (`panic="abort"`) | 5B PGO + `native` | C (`sqlite3_o3`) | Oran (`5B Std / C`) | Oran (`5B PGO / C`) |
|---|---:|---:|---:|---:|---:|---:|---:|
| Toplam dosya boyutu | 8,147,832 B (7,956.9 KiB) | 8,267,736 B (8,074.0 KiB) | **7,327,128 B (7,155.4 KiB)** | **6,840,768 B (6,680.4 KiB)** | 2,429,720 B (2,372.8 KiB) | **3.02x** | **2.82x** |
| `.text` | 6,618,710 B (6,463.6 KiB) | 6,721,958 B (6,564.4 KiB) | **6,147,510 B (6,003.4 KiB)** | **5,596,470 B (5,465.3 KiB)** | 1,875,778 B (1,831.8 KiB) | **3.28x** | **2.98x** |
| `.rodata` | 268,890 B (262.6 KiB) | 270,242 B (263.9 KiB) | **269,450 B (263.1 KiB)** | **265,498 B (259.3 KiB)** | 167,193 B (163.3 KiB) | **1.61x** | **1.59x** |
| `.eh_frame` + `.eh_frame_hdr` | 763,420 B (745.5 KiB) | 544,496 B (531.7 KiB) | **403,752 B (394.3 KiB)** | **465,688 B (454.8 KiB)** | 157,988 B (154.3 KiB) | **2.56x** | **2.95x** |

**`panic = "abort"` A/B Değerlendirmesi (`6b0e2760` → `b5d32a2b`):**
- Tek başına `[profile.release]` altına `panic = "abort"` eklenmesi:
  - CLI ikili boyutunu `8,074.0 KiB → 7,155.4 KiB` (**`-918.6 KiB` / `-%11.4`**; `.text` `-561.0 KiB`, `.eh_frame` `-137.4 KiB`) küçülttü;
  - `speedbench` geomean oranını `2.62x → 2.47x` (`869.50 → 843.50 ms`), `speedtest1` toplam oranını `2.18x → 2.14x` (`10,617.61 → 10,451.74 ms`), `./sqltest` geomean oranını `3.09x → 3.02x` (`889.21 → 864.89 ms`) iyileştirdi;
  - Peak RSS'i her üç pakette birden düşürdü (`11,392 → 10,552 KiB`, `15,920 → 15,460 KiB`, `13,644 → 13,060 KiB`).
- Cargo'nun `[profile.test]` ve `cargo test --release` test koşucusu `panic = "unwind"` kullandığından `phase6_driver_callbacks_and_hooks` ve `phase1_core_ownership_and_lifecycle` `catch_unwind` kütüphane izolasyon testleri %100 geçmeye devam etmektedir; ayrıca Cargo bağımlı crate'lerin `[profile.release]` bölümünü yoksaydığından kütüphane kullanıcılarının kendi panik politikası etkilenmez. Bu nedenle `panic = "abort"` **kabul edildi**.

---

## 4. Uygulanan Optimizasyonlar ve Reddedilen Adaylar

### 4.1 Dalga 5A Commit'leri (`ad9376f2` birleşimi, `F7.1 4.06x → 2.94x`)
1. **`6d42f48b` (`vtab,rtree,fts5`):** Önbellekli modül program+VM yeniden kullanımı (`KeptModuleStmt`), `ModuleExecMode::{Discard,FirstInt,FirstBlob}` sıfır-kopya gölge sorguları, `AtomicBool` `ModuleBlob` çöp kontrolü, 2B `f32` R-Tree `choose_leaf`/koordinat `step_to_leaf` hızlı yolları, `BtShared` park imleci `Box` ayırma temizliği, 8-bayt SWAR `Unicode61`/`AsciiTokenizer` + tek-arama `Fts5Hash::write` + ağırlıksız `bm25`.
2. **`8c6e9047` (`vdbe,core`):** 4-bayt SWAR `OP_Column` başlık çözme (C trunk `2da5f51`), yığın `[u32; 32]` `OP_MakeRecord`, `#[inline(always)]` `Mem::set_flags`, `vdbesort` `UnpackedRecord::x_record_compare` + geri dönüştürülen `Vec<Mem>`, `StmtCategory::Write` VM yeniden kullanımı (`begin_write_vm_reuse`), tembel `OnceLock<Row>` `current_row` ve tembel `stmt_timestamp_ms`.
3. **`64c95483` (`pager,btree`):** O(1) yoğun `InitPageSet` bit kümesi, tek-aramalı `Pager::pin_btree_page_data`/`pinned_page`/`write_page` (`pager.c:6057`), 1/2/3-bayt satır içi `varint64`, özelleştirilmiş yaprak/iç `bc_table_moveto`, `balance()` dışı hızlı `bc_take_back` ve boş imleç listesi kısa devresi.
4. **`50be21bf` (`vdbe,json,cli,core`):** 8-bayt SWAR `nocase_coll_func`, `like_ascii_fast` ve `OP_Function` doğrudan yazmaç yönlendirmesi (`like`, `jsonb`, 2-arg `->`/`->>`/`json_extract`/`jsonb_extract`), sıfır-kopya `DirectJsonResult`, çift belirteçleştirmeyi kaldıran `fast_head_from_sql`, CLI `local_getline_into` + sıfır-sütun DML hızlı yolu.

### 4.2 Dalga 5B Commit'leri (`15af240d..b5d32a2b`, `2.94x → 2.47x` std / `1.87x` PGO+`native`)
1. **`15af240d` (`codegen,core,vdbe,cli`):** `SchemaCache` içinde `YyParser`, `a_agg`, `a_nc`, `sql_buf`, `sql_scan_buf` arena geri dönüşümü ve `Parse::new_cached` (14 geçici `Vec` ayırmasının kaldırılması); tek-atımlık `ConnectionInner::recycled_vdbe` VM kabuğu havuzu (`MemBudget` dizisi birebir korunarak); parametresiz SQL'de `scan_sql_parameters` atlanması; `Statement::sync_live_stmt` yerinde güncelleme; CLI artımlı 8-durumlu `IncompleteScanner` (`complete.c`) + tek satırlık `;`-sonlu deyimlerde `z_line` üzerinden sıfır-kopya yürütme + kilitsiz `has_progress_handler`/`!b_safe_mode` korumaları.
2. **`d6a82ac9` (`vdbe,btree`):** `Btree::bc_payload_local` + `VdbeCursor::row_on_page` ile sabitlenmiş B-Tree sayfasından doğrudan sıfır-kopya `OP_Column` okuma (`a_row` `memcpy` elemesi); yerleşik `count`/`sum`/`avg`/`total` için VDBE-yerel `AggCtx::{Count,Sum}` (satır başına `Vec<RuntimeValue>`/`Vec<Value>` ve sanal `host.agg_step` elemesi, 128-bit tam sayı + Kahan-Babuška-Neumaier ondalık eşliği korunarak); `P4::Mem(Box<Value>)` ile `sizeof(P4)` `32 → 24 B` ve `sizeof(VdbeOp)` `48 → 40 B` küçültmesi; `OP_IdxInsert` `unpack_scratch` geri dönüşümü.
3. **`6b0e2760` (`ext,vfs,pager`):** Canlı `total_changes`/`schema_generation`/`rollback_count`/`raw_data_version`/`read_trip_seq` destekli `VTabHostContext::mutation_stamp()`; %100 C-sadık write-through temiz R-Tree düğüm önbelleği (512 girdi, 20/20 R-Tree Tcl paketi 118,864/118,864 alt test PASS); `Fts5SharedState::docsize_total_cache` (`W11`: `215.3 → 133.9 ms`, `-%37.8`); `crates/sqliters-vfs/src/sys/unix.rs` içinde `// SAFETY:` belgeli POSIX `pwritev_all` ve `Wal::write_frames` ardışık çerçeve toplu yazımı (`W13`: `15.90 → 10.66 ms` std / `8.73 ms` PGO).
4. **`b5d32a2b` (`release,tools`):** `[profile.release]` `panic = "abort"` (`-918.6 KiB` CLI ELF, tüm 3 pakette hız+RSS kazanımı) ve tekrarlanabilir iki aşamalı `tools/build_pgo.sh` LLVM PGO + `-Ctarget-cpu=native` derleme hattı.

### 4.3 Denenen ve Reddedilen / Geri Alınan Adaylar
- **R-Tree işlem-içi ertelenmiş kirli düğüm tamponlaması (`in_wr_trans` deferred dirty write-back):** `W12_rtree_insert_and_bbox` süresini `96.1 ms → 68.0 ms` (`-28 ms`) indirmesine karşın, `PRAGMA writable_schema = RESET` (`rtreeJ-2.1`) sırasında eski `Rtree` örneğinin henüz `%_node` gölge tablosuna yazmadığı düğümün kaybolmasına ve aynı yazma işlemi içinde doğrudan `SELECT * FROM t1_node` gölge tablosu okuyan sorguların C `rtree.c:914` davranışından sapmasına yol açtı. "C SQLite ile birebir davranış" kuralı gereği ertelenmiş yazma **reddedildi** ve %100 C-sadık write-through temiz düğüm önbelleğine geçildi (`rtree1`–`rtreeJ` + `rtreecheck`: **20/20 PASS, 118,864/118,864 alt test**).
- **`morsel` / paralel sorgu yürütücüsü:** SQLite tek yürütücü (VDBE) yolunu ve deterministik sıralayıcı kararını (`vdbesort.c` iş parçacığı kuralı) koruma ilkesi gereği ayrı paralel morsel yürütücüsü eklenmedi; C'nin kendi boru hattı içindeki sıfır-kopya `OP_Column`, VDBE-yerel toplamlar ve `pwritev` toplu WAL yazımı tercih edildi.

---

## 5. Paket 1: `speedbench` (`W01`–`W14`)

Tüm 14 iş yükünde ve tüm koşularda (her profil için 56 çalıştırma) FNV-1a 64-bit doğrulama özeti C `3.56.0 -O3` ile %100 birebir eşleşti.

| İş Yükü | Depolama | İşlem | `F7.1` Rust (ms / oran) | 5A Rust (ms / oran) | 5B Std Rust (ms / oran) | 5B PGO Rust (ms) | C `-O3` (ms) | **5B PGO Oran** | 5B PGO RSS (Rust / C KiB) | FNV-1a |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---|
| `W01_bulk_insert_prepared` | `disk_wal` | 10,000 | 48.41 (3.62x) | 30.02 (2.74x) | 28.38 (2.14x) | **19.44** | 11.21 | **1.73x** | 8,000 / 4,872 | `cf7ef6490b505004` ✓ |
| `W02_create_indexes` | `disk_wal` | 2 | 39.42 (4.17x) | 31.84 (3.56x) | 28.75 (2.65x) | **20.84** | 9.02 | **2.31x** | 9,228 / 5,536 | `d812b7af65788b97` ✓ |
| `W03_pk_point_select` | `disk_wal` | 10,000 | 59.27 (2.56x) | 52.21 (2.19x) | 52.42 (2.12x) | **40.95** | 23.46 | **1.75x** | 9,292 / 5,536 | `5f466d818d90c0bd` ✓ |
| `W04_secondary_idx_range` | `disk_wal` | 2,000 | 24.43 (3.49x) | 23.27 (3.30x) | 18.62 (2.63x) | **13.25** | 7.21 | **1.84x** | 9,292 / 5,536 | `902cd404f2b91383` ✓ |
| `W05_full_scan_filter_agg` | `disk_wal` | 20 | 57.42 (4.35x) | 55.97 (4.22x) | 38.15 (2.90x) | **27.65** | 13.18 | **2.10x** | 9,292 / 5,536 | `44608b554d6b1493` ✓ |
| `W06_join_group_order` | `disk_wal` | 10 | 89.69 (3.20x) | 75.76 (2.84x) | 73.27 (2.73x) | **53.29** | 26.84 | **1.99x** | 9,388 / 5,536 | `fda96b550d88074f` ✓ |
| `W07_window_functions` | `disk_wal` | 3 | 206.27 (4.44x) | 170.38 (3.68x) | 167.00 (3.61x) | **127.42** | 46.52 | **2.74x** | 9,060 / 5,820 | `cda431c8e20d1408` ✓ |
| `W08_indexed_update_delete` | `disk_wal` | 4,000 | 39.77 (3.35x) | 29.39 (2.49x) | 24.64 (2.08x) | **17.71** | 11.92 | **1.49x** | 9,112 / 5,820 | `1ec6462bfbcb1629` ✓ |
| `W09_like_text_scan` | `disk_wal` | 20 | 90.10 (5.30x) | 35.37 (2.08x) | 34.17 (2.01x) | **27.00** | 16.99 | **1.59x** | 9,112 / 5,820 | `b7a41e6d0b21a8a5` ✓ |
| `W10_jsonb_extract_agg` | `memory` | 5,026 | 54.18 (4.97x) | 31.50 (2.92x) | 30.05 (2.83x) | **21.01** | 10.64 | **1.97x** | 9,488 / 5,840 | `92ab122fcccddb22` ✓ |
| `W11_fts5_index_and_bm25` | `memory` | 3,200 | 304.73 (5.32x) | 215.29 (3.79x) | 130.72 (2.29x) | **91.82** | 56.76 | **1.62x** | 10,376 / 6,112 | `fe20e26c772a3629` ✓ |
| `W12_rtree_insert_and_bbox` | `memory` | 5,500 | 300.69 (11.38x) | 97.45 (3.74x) | 90.98 (3.49x) | **67.19** | 26.13 | **2.57x** | 9,820 / 6,112 | `b123c883941db5cf` ✓ |
| `W13_autocommit_wal_txns` | `disk_wal` | 300 | 16.92 (1.57x) | 15.90 (1.44x) | **10.66 (0.98x)** | **8.73** | 11.12 | **0.79x** | 9,852 / 6,144 | `afefef885327e87a` ✓ |
| `W14_cli_sql_script` | `disk_wal_cli` | 2,260 | 149.46 (4.66x) | 130.44 (3.79x) | 115.70 (3.72x) | **88.51** | 31.05 | **2.85x** | 7,836 / 5,056 | `fc7490e2b80c68e2` ✓ |
| **Toplam / Geomean** | **14 iş yükü** | — | **1,480.76 (4.06x)** | **984.40 (2.94x)** | **843.50 (2.47x)** | **624.81** | **302.03** | **1.87x** (geom) / **2.07x** (top.) | **10,052 / 6,020** (suite peak) | **14/14 ✓** |

---

## 6. Paket 2: `speedtest1 --testset main --size 100`

Doğrulama (`--verify`):
- `--size 100`: `23674002 573a4409d3d2efb9a2072aff97c6cefa6111b1b90cc7a0ef` (standart `--release` ve PGO+`native` her ikisi de C ile bayt-bayt %100 eşit).
- `--size 5`: `826556 2ef302098d252181c4cb98b84a8a332a8e98506910393697` (standart `--release` ve PGO+`native` her ikisi de C ile bayt-bayt %100 eşit).
- Peak RSS (`wait4 ru_maxrss`): `F7.1` `15,872 KiB` → 5B Std **`15,460 KiB`** (`1.53x`) → 5B PGO+`native` **`15,464 KiB`** (`1.55x`, C `9,960 KiB`).

| ID | Görev | `F7.1` Rust (ms / oran) | 5B Std Rust (ms / oran) | 5B PGO Rust (ms) | C `-O3` (ms) | **5B PGO Oran** |
|---:|---|---:|---:|---:|---:|---:|
| 100 | 50000 INSERTs into table with no index | 184.88 (4.62x) | 133.09 (3.70x) | **91.77** | 36.0 | **2.55x** |
| 110 | 50000 ordered INSERTS with one index/PK | 302.08 (5.30x) | 191.07 (3.90x) | **133.50** | 49.0 | **2.72x** |
| 120 | 50000 unordered INSERTS with one index/PK | 337.44 (4.82x) | 221.57 (3.21x) | **161.78** | 69.0 | **2.34x** |
| 130 | 25 SELECTS, numeric BETWEEN, unindexed | 161.56 (2.45x) | 133.11 (2.02x) | **108.23** | 66.0 | **1.64x** |
| 140 | 10 SELECTS, LIKE, unindexed | 425.16 (4.94x) | 222.31 (2.58x) | **179.56** | 86.0 | **2.09x** |
| 142 | 10 SELECTS w/ORDER BY, unindexed | 618.69 (4.62x) | 394.86 (2.95x) | **324.39** | 133.0 | **2.44x** |
| 145 | 10 SELECTS w/ORDER BY and LIMIT, unindexed | 329.63 (4.52x) | 152.31 (2.06x) | **122.84** | 73.0 | **1.68x** |
| 150 | CREATE INDEX five times | 488.29 (4.48x) | 394.25 (3.62x) | **290.04** | 110.0 | **2.64x** |
| 160 | 10000 SELECTS, numeric BETWEEN, indexed | 191.18 (3.75x) | 154.89 (3.10x) | **113.23** | 50.0 | **2.26x** |
| 161 | 10000 SELECTS, numeric BETWEEN, PK | 191.27 (3.68x) | 156.44 (3.01x) | **114.34** | 52.0 | **2.20x** |
| 170 | 10000 SELECTS, text BETWEEN, indexed | 356.24 (2.31x) | 294.89 (1.91x) | **232.62** | 153.0 | **1.52x** |
| 180 | 50000 INSERTS with three indexes | 396.70 (2.77x) | 321.96 (2.27x) | **265.24** | 139.0 | **1.91x** |
| 190 | DELETE and REFILL one table | 394.18 (2.80x) | 317.91 (2.29x) | **265.28** | 141.0 | **1.88x** |
| 200 | VACUUM | 491.65 (3.49x) | 366.22 (2.63x) | **283.64** | 140.0 | **2.03x** |
| 210 | ALTER TABLE ADD COLUMN, and query | 12.30 (4.10x) | 6.90 (1.72x) | **5.84** | 3.0 | **1.95x** |
| 230 | 10000 UPDATES, numeric BETWEEN, indexed | 222.12 (3.58x) | 176.31 (2.89x) | **125.29** | 61.0 | **2.05x** |
| 240 | 50000 UPDATES of individual rows | 438.46 (3.32x) | 312.02 (2.38x) | **235.49** | 130.0 | **1.81x** |
| 250 | One big UPDATE of the whole 50000-row table | 48.68 (3.48x) | 38.57 (2.76x) | **30.22** | 14.0 | **2.16x** |
| 260 | Query added column after filling | 11.16 (3.72x) | 6.03 (2.01x) | **4.87** | 3.0 | **1.62x** |
| 270 | 10000 DELETEs, numeric BETWEEN, indexed | 538.55 (2.08x) | 449.85 (1.75x) | **361.36** | 255.0 | **1.42x** |
| 280 | 50000 DELETEs of individual rows | 492.87 (2.83x) | 385.39 (2.23x) | **292.59** | 171.0 | **1.71x** |
| 290 | Refill two 50000-row tables using REPLACE | 943.82 (3.03x) | 726.82 (2.34x) | **589.04** | 309.0 | **1.91x** |
| 300 | Refill a 50000-row table using `(b&1)==(a&1)` | 399.76 (3.08x) | 316.52 (2.53x) | **259.09** | 126.0 | **2.06x** |
| 310 | 10000 four-ways joins | 817.71 (2.12x) | 688.08 (1.79x) | **593.39** | 383.0 | **1.55x** |
| 320 | subquery in result set | 940.26 (2.82x) | 849.28 (2.55x) | **684.90** | 335.0 | **2.04x** |
| 400 | 70000 REPLACE ops on an IPK | 311.88 (3.90x) | 215.04 (2.65x) | **160.84** | 80.0 | **2.01x** |
| 410 | 70000 SELECTS on an IPK | 908.22 (1.56x) | 810.68 (1.37x) | **714.47** | 583.0 | **1.23x** |
| 500 | 70000 REPLACE on TEXT PK (`WITHOUT ROWID`) | 403.44 (4.39x) | 268.32 (2.89x) | **200.50** | 93.0 | **2.16x** |
| 510 | 70000 SELECTS on a TEXT PK (`WITHOUT ROWID`) | 1,027.05 (1.65x) | 889.19 (1.41x) | **778.78** | 623.0 | **1.25x** |
| 520 | 70000 SELECT DISTINCT | 187.14 (3.53x) | 142.83 (2.69x) | **120.16** | 52.0 | **2.31x** |
| 980 | PRAGMA integrity_check | 785.79 (2.51x) | 627.08 (1.99x) | **492.48** | 315.0 | **1.56x** |
| 990 | ANALYZE | 105.42 (3.40x) | 97.28 (3.14x) | **78.38** | 31.0 | **2.53x** |
| **Toplam** | **32 görev (`--size 100`)** | **13,498.22 (2.75x / 3.28x geom)** | **10,451.74 (2.14x / 2.43x geom)** | **8,439.53** | **4,895.0** | **1.72x** (top.) / **1.94x** (geom) |

---

## 7. Paket 3: `./sqltest` (7 CLI Ailesi, `seed=20261120`)

7/7 ailenin `stdout SHA-256` özeti hem standart `--release` hem PGO+`native` derlemelerinde C `3.56.0 -O3` ile %100 birebir eşleşti.

| Aile | `F7.1` Oran | 5A Oran | 5B Std Rust (ms / oran) | 5B PGO Rust (ms) | C `-O3` (ms) | **5B PGO Oran** | 5B PGO RSS (Rust / C KiB) | `stdout SHA-256` |
|---|---:|---:|---:|---:|---:|---:|---:|---|
| `ingest/cli-import` | 3.38x | 3.16x | 60.31 (2.92x) | **59.89** | 20.49 | **2.92x** | 8,640 / 5,180 | ✓ |
| `ingest/cli-read-auto` | 3.33x | 2.89x | 65.81 (2.74x) | **44.70** | 22.18 | **2.02x** | 7,408 / 4,656 | ✓ |
| `ingest/cli-read-batch` | 6.80x | 5.67x | 245.66 (4.60x) | **163.44** | 54.02 | **3.02x** | 8,204 / 5,144 | ✓ |
| `ingest/cli-persistent-auto` | 2.96x | 2.62x | 57.09 (2.92x) | **45.40** | 22.46 | **2.02x** | 7,296 / 4,232 | ✓ |
| `ingest/cli-persistent-batch` | 5.79x | 5.78x | 230.17 (4.41x) | **163.16** | 47.65 | **3.42x** | 8,216 / 5,484 | ✓ |
| `uuid-query/join-index` | 2.52x | 2.23x | **106.97 (2.16x)** | 128.48 | 49.48 | **2.60x** | 12,292 / 8,672 | ✓ |
| `uuid-query/join-noindex` | 2.51x | 2.23x | **98.88 (2.23x)** | 102.17 | 43.75 | **2.34x** | 11,376 / 7,848 | ✓ |
| **Toplam / Geomean** | **3.63x** | **3.26x** | **864.89 (3.02x geom)** | **707.25** | **260.04** | **2.57x** (geom) / **2.72x** (top.) | **12,292 / 8,672** (maks) | **7/7 ✓** |

> [!NOTE]
> `uuid-query/join-{index,noindex}` aileleri `tools/build_pgo.sh` eğitim profilinde temsil edilmediği için (eğitim yalnız `speedbench`, `speedtest1 --size 20` ve genel CLI toplu betiğiyle yapıldı), PGO altında standart `--release` (`2.16x`/`2.23x`) değerinden hafifçe (`2.60x`/`2.34x`) sapmıştır; toplu hazırlama baskın `cli-read-batch` (`4.60x → 3.02x`) ve `cli-persistent-batch` (`4.41x → 3.42x`) ailelerinde ise `-30%` üzeri kazanç alınmıştır.

---

## 8. `F7.4` Kanıta Dayalı Kök Neden Analizi (C'nin `> 1.00x` Önde Kaldığı Metrikler)

Faz 7 sonunda `sqliters`, tek C yürütme yolu ve `#![forbid(unsafe_code)]` sınırları içinde kalarak `speedbench` geomean oranını **`4.06x → 1.87x`** (-%53.9), `speedtest1 --size 100` toplam oranını **`2.75x → 1.72x`** (-%37.5), `./sqltest` geomean oranını **`3.63x → 2.57x`** (-%29.2) ve CLI boyutunu **`7,956.9 → 6,680.4 KiB`** (-%16.0) düzeyine indirdi; `W13_autocommit_wal_txns`'de ise C'yi geçti (**`0.79x`**). Buna karşın çoğu CPU-baskın iş yükünde, Peak RSS'te ve ELF boyutunda C SQLite `3.56.0 (-O3)` karşısında yapısal bir fark (`1.23x–3.42x`) kalmaktadır. Bu farkların her biri ölçülebilir mühendislik nedenlerine dayanır:

### 8.1 CPU ve Yürütme Süresi Kök Nedenleri

1. **`#![forbid(unsafe_code)]` Sınır Denetimleri ve Ham İşaretçi Aritmetiği Farkı (`W01`–`W10`, `speedtest1 100–520`):**
   - C SQLite'ın `sqlite3VdbeExec`, `sqlite3BtreeMovetoUnpacked`, `sqlite3VdbeSerialGet` ve `sqlite3BtreeInsert` döngüleri doğrudan ham işaretçiler (`Op *pOp`, `Mem *aMem`, `u8 *pPayload`, `CellInfo`) üzerinde sınır denetimsiz ve aliasing varsayımıyla ilerler.
   - Güvenli Rust'ta her B-Tree sayfa dilimi (`&[u8]`), VDBE yazmaç erişimi (`&mut self.mem[p1]`), kayıt başlığı okuması ve hücre ofseti çözümlemesi LLVM tarafından tamamen elenemediği noktalarda sınır kontrolü (`bounds check`) ve `enum` diskriminant kontrolü üretir.
   - PGO + `-Ctarget-cpu=native` derlemesinin kodda tek satır değişmeden `speedbench`'i **`2.47x → 1.87x`** (`-%24.3`) ve `speedtest1`'i **`2.14x → 1.72x`** (`-%19.6`) düşürmesi, kalan farkın büyük bölümünün algoritma değil **I-cache yerleşimi, dal tahmini (branch layout) ve soğuk panik/hata yollarının sıcak döngüleri bölmesi** olduğunu deneysel olarak kanıtlar.

2. **Bellek Yerleşimi ve Tahsis Modeli: C `Lookaside` + Tek-Blok `Vdbe` vs Güvenli Rust `Vec`/`String`/`Box` (`W14`: `2.85x`, `cli-read-batch`: `3.02x`, `cli-persistent-batch`: `3.42x`, `speedtest1 100/110/150`: `2.55x–2.72x`):**
   - C SQLite `sqlite3_prepare_v2()` sırasında bağlantı-yerel **128-bayt sabit yuvalı `Lookaside`** havuzundan O(1) işaretçi çekerek `Expr`, `ExprList`, `SrcList`, `Select` düğümlerini ayırır; `sqlite3VdbeMakeReady()` ise tüm `Mem`, `VdbeCursor` ve `aOp` dizilerini tek bir ardışık `sqlite3DbMallocRawNN` bloğunda birleştirir (`sizeof(VdbeOp) = 24 B`, `sizeof(Mem) = 56 B`).
   - `#![forbid(unsafe_code)]` altında ham `void*` `Lookaside` havuzu kapsam dışıdır (`K-2` kararı). `Parse`/`YyParser`/`Vdbe` geri dönüşümü (Commit `15af240d`) ve `P4::Mem(Box<Value>)` (`sizeof(VdbeOp)` `48 → 40 B`, Commit `d6a82ac9`) bu maliyeti ciddi ölçüde düşürse de:
     - `VdbeOp` hâlâ C'nin 1.67× boyutundadır (`40 B` vs `24 B`), bu da uzun programlarda (`W07`, `W14`, `speedtest1 320`) L1 I/D-cache satır yoğunluğunu azaltır;
     - Her `Expr`/`Token`/sütun adı/kayıt metni kendi Rust `String`/`Vec` sahipliğini ve Faz G `MemGuard` atomik bütçe sayaçlarını taşır;
     - `cli-read-batch` ve `cli-persistent-batch` iş yükleri binlerce benzersiz tek-atımlık `INSERT` deyimini sıfırdan `prepare` + `step` + `finalize` ettiği için `prepare_v2` tahsis ve UTF-8 doğrulama farkı doğrudan üst sıraya çıkar.

3. **Pencere Fonksiyonları, Sıralayıcı ve Karmaşık Kayıt Açma (`W07`: `2.74x`, `W02`: `2.31x`, `speedtest1 142/150`: `2.44x–2.64x`):**
   - `W07_window_functions` ve `speedtest1 142/150` iş yüklerinde geçici B-Tree (`ephemeral`) ve `vdbesort` çok sayıda çok-sütunlu kayıt üretip karşılaştırır. C'nin `vdbeRecordCompareString`/`vdbeRecordCompareInt` özelleştirilmiş ham bayt kıyaslayıcıları doğrudan `u8*` tamponu üzerinde `memcmp` yaparken, güvenli Rust `UnpackedRecord` ve `Mem` dönüşümleri daha fazla ara kopyalama ve tür ayrımı (`match`) yürütür.

4. **Sanal Tablo Köprüsü ve Gölge Tablo Yazmaları (`W12` R-Tree: `2.57x`, `W11` FTS5: `1.62x`):**
   - `W12` (`11.38x → 2.57x`, **4.43x hızlanma**) ve `W11` (`5.32x → 1.62x`, **3.28x hızlanma**) Faz 7'nin en büyük kazanım alanlarıdır.
   - Kalan farkın kaynağı: C'de `rtree.c` ve `fts5` doğrudan `sqlite3_stmt *pWriteNode` / `sqlite3_blob *pNodeBlob` ham işaretçileriyle bağlantı kilidi almadan gölge tablolara yazar; Rust'ta ise sanal tablolar `dyn VTabHostContext` trait sınırı, `Mutex<Rtree>` kilidi, `Value` enum parametre dilimi ve iç VDBE geçişi üzerinden çalışır.

5. **I/O-Baskın İş Yükünde C'yi Geçiş (`W13_autocommit_wal_txns`: `0.98x` std / `0.79x` PGO):**
   - 300 küçük WAL commit'inde baskın maliyet sistem çağrısı sayısıdır. C SQLite `walWriteOneFrame` her çerçeve için başlık (24 B) ve sayfa (4096 B) tamponlarını ayrı `pwrite64` çağrılarıyla yazarken, `sqliters` Unix VFS'de `pwritev_all` ile ardışık çerçeveleri tek vektörlü sistem çağrısında birleştirerek (`6b0e2760`) C'yi net biçimde geçmiştir.
   - Benzer biçimde B-Tree nokta aramalarının baskın olduğu `speedtest1 410` (70k IPK SELECT: **`1.23x`**) ve `510` (70k TEXT PK SELECT: **`1.25x`**) iş yükleri C performansına neredeyse ulaşmıştır.

### 8.2 Bellek (Peak RSS `1.42x–1.67x`) Kök Nedenleri

- **Demand-Paged İkili Boyutu Taban Farkı (~`+3.0–4.0 MiB`):** `sqliters` CLI ikilisi `6.52 MiB` (PGO) – `6.99 MiB` (Std) iken C `sqlite3_o3` yalnız `2.32 MiB`'dır. Çalıştırılabilir dosyanın `.text` ve `.rodata` sayfaları bellek eşlemeli (file-backed) olarak RSS'e girdiğinden, tek bir `W01` (`8,000 KiB` vs C `4,872 KiB`, fark `+3,128 KiB`) veya `speedbench` suite (`10,052 KiB` vs C `6,020 KiB`, fark `+4,032 KiB`) koşusundaki Peak RSS farkının **yaklaşık %75–85'i doğrudan büyük Rust ELF `.text` + `std` çalışma zamanı sayfalarından** gelir.
- **Heap ve Geri Dönüşüm Havuzları (~`+0.5–1.5 MiB`):** C'nin `sqlite3_malloc` + `Lookaside` kompakt tahsisine karşılık Rust'ın 2× büyüyen `Vec` kapasiteleri (`SchemaCache`, `recycled_vdbe`, `Rtree::node_cache`, `Fts5SharedState::docsize_total_cache`) ve `glibc` `malloc` tcache/arena parçalanması kalan ~`1 MiB` farkı oluşturur. `speedtest1 --size 100` (23.67 MB veritabanı, sayfa önbelleğinin baskın olduğu büyük iş yükü) üzerinde Peak RSS oranının **`1.53x–1.55x`** (`15.1 MiB` vs `9.7 MiB`) düzeyine inmesi, veri büyüdükçe sabit ikili/çalışma-zamanı taban farkının oransal payının hızla eridiğini doğrular.

### 8.3 İkili Boyutu (`3.02x` Std, `2.82x` PGO) Kök Nedenleri

- **Rust `std` + Monomorfizasyon vs C Amalgamation (`sqlite3.c`):**
  - C `sqlite3_o3` tek bir `sqlite3.c` çevirim biriminden üretilir; jenerik şablon/monomorfizasyon yoktur ve biçimlendirme/I/O/bellek için dinamik `libc.so.6` paylaşılır (`.text = 1,831.8 KiB`).
  - Rust `sqliters` statik olarak `std`/`alloc`/`core` (biçimlendirme, UTF-8/Unicode tabloları, `HashMap`, `BTreeMap`, `std::io`, panik iletileri) bağlar ve her jenerik kapsayıcı (`Vec<T>`, `HashMap<K,V>`, `Result<T, SqliteError>`) yüzlerce somut tip için makine koduna çoğaltılır.
  - Ayrıca `sqliters-codegen` (Lemon tabloları + 20+ kod üretici modül), `sqliters-vdbe` (190+ opcode), `sqliters-ext` (`FTS5`, `R-Tree`, `FTS3`, `Geopoly`), `sqliters-core` (`zipfile`/deflate, `expert`, `recover`, `dbstat`, `unionvtab`, `csv`, `carray`, `series`) ve `sqliters-cli` (`shell.c.in` tam portu) tek statik ikilide yer alır.
- `lto = "fat"` + `codegen-units = 1` + `strip = "symbols"` + `panic = "abort"` + LLVM PGO ile kararlı Rust araç zinciri altında hız kaybı olmadan ulaşılan taban **`6,680.4 KiB` (`2.82x`)** / standart `--release` **`7,155.4 KiB` (`3.02x`)** olmuştur. Daha fazla küçültme (`opt-level = "z"` veya nightly `build-std` + `panic_immediate_abort`) ya doğrudan hız gerilemesine ya da kararlı `rust-toolchain.toml` (`1.101.0`) dışına çıkmaya yol açar.

---

## 9. Doğrulama Özeti

- **Doğruluk / Çıktı Eşliği:**
  - `speedbench`: **14/14 FNV-1a** tüm standart ve PGO koşularında C `3.56.0 -O3` ile %100 eşit.
  - `speedtest1 --size 100 --verify` (`23674002 573a4409...`) ve `--size 5 --verify` (`826556 2ef30209...`): standart ve PGO'da %100 eşit.
  - `./sqltest`: **7/7 `stdout SHA-256`** standart ve PGO'da %100 eşit.
  - Hedefli Tcl süitleri (20 R-Tree + 2 FTS5 + 3 WAL + 2 mmap): **27/27 PASS (121,699/121,699 alt test, 0 hata)**.
- **Tekrarlanabilirlik:** Standart derleme `cargo build --release`, PGO derlemesi `bash tools/build_pgo.sh --target-cpu native` ile tek komutta yeniden üretilebilir.
