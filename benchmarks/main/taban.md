# F7.1 Performans, Bellek ve İkili Boyutu Taban Ölçümü (`main` / `0551f2b9`)

Bu rapor, Faz 7 (`F7.1`) taban ölçümünü kaydeder. Ölçümler Faz G bellek/disk güvencesi iyileştirmeleri için regresyon sınırı ve Faz 7 (`F7.2`–`F7.5`) optimizasyon aşaması için başlangıç referansı olarak kullanılır. Ham JSON çıktıları `.gitignore` gereği yerelde kalır (`benchmarks/main/f71_{speedbench,speedtest1,sqltest}.json`).

## 1. Ortam ve Referans C Derlemesi

| Parametre | Değer |
|---|---|
| Tarih | 2026-12-27 |
| Rust dal / taban commit | `main` (`0551f2b9`, `yetenek` çalışma dalı üzerinde ölçüldü) |
| Rust araç zinciri | `rustc 1.101.0 (4fe83d837 2026-12-22)`, `--release` |
| Referans C SQLite | `3.56.0` (git trunk `755bcffd`, `source_id: 2026-12-26 16:04:48 0a9843de08bb9195a13703bbc11e5eb259f0c4923266463811bd69b718bfc951`) |
| C derleyici ve bayraklar | `cc (Ubuntu 15.2.0-16ubuntu1) 15.2.0`, `-O3 -DNDEBUG -DSQLITE_THREADSAFE=1 -DSQLITE_ENABLE_FTS5 -DSQLITE_ENABLE_RTREE -DSQLITE_ENABLE_DBSTAT_VTAB -DSQLITE_ENABLE_MATH_FUNCTIONS` |
| İşletim sistemi | `Linux 7.0.0-56-generic (x86_64)` |
| CPU | `Intel(R) Xeon(R) CPU E5-2680 v4 @ 2.40GHz` (56 mantıksal çekirdek) |
| Metodoloji | Her pakette 1 ısınma (`warmup=1`) + 3 iç içe geçmiş zamanlı deneme (`trials=3`, medyan); tüm çıktı/hash doğrulamaları zorunlu |

---

## 2. Özet Tablo (Üç Paket + Bellek + İkili Boyutu)

| Paket / Metrik | Rust (`sqliters`) | C (`3.56.0 -O3`) | Oran (`Rust / C`) | Doğrulama |
|---|---:|---:|---:|---|
| **`speedbench` (`W01`–`W14`) geomean** | — | — | **4.06x** | 14/14 FNV-1a birebir eşit |
| `speedbench` `disk_wal` geomean (`W01`–`W09`, `W13`–`W14`) | — | — | **3.54x** | 11/11 FNV-1a birebir eşit |
| `speedbench` `:memory:` uzantı geomean (`W10`–`W12`) | — | — | **6.70x** | 3/3 FNV-1a birebir eşit |
| `speedbench` toplam medyan süre | 1,480.76 ms | 306.83 ms | **4.83x** | — |
| `speedbench` suite Peak RSS (`wait4`) | 10,968 KiB | 6,024 KiB | **1.82x** | — |
| **`speedtest1 --testset main --size 100`** toplam medyan (32 görev) | 13,498.22 ms | 4,902.00 ms | **2.75x** | 23,674,002 B `Verification Hash` birebir eşit |
| `speedtest1` görev bazlı geomean | — | — | **3.28x** | 32/32 görev tamamlandı |
| `speedtest1` Peak RSS (`wait4`) | 15,872 KiB | 10,096 KiB | **1.57x** | — |
| **`./sqltest` (7 CLI ailesi)** geomean | — | — | **3.63x** | 7/7 `stdout SHA-256` birebir eşit |
| `./sqltest` toplam medyan (7 aile) | 1,052.20 ms | 252.20 ms | **4.17x** | — |
| `./sqltest` en yüksek aile Peak RSS (`uuid-query/join-index`) | 13,632 KiB | 8,584 KiB | **1.59x** | — |
| **CLI ikili dosya boyutu** (`sqliters` vs `sqlite3_o3`) | 7,956.9 KiB | 2,372.8 KiB | **3.35x** | Release stripped değil (varsayılan `--release`) |

---

## 3. İkili Boyutu ve ELF Bölüm Dağılımı (`F7.5` Tabanı)

| Metrik | Rust (`target/release/sqliters`) | C (`target/sqlite-ref/sqlite3_o3`) | Oran (`Rust / C`) |
|---|---:|---:|---:|
| Toplam dosya boyutu | 8,147,832 B (**7,956.9 KiB**) | 2,429,720 B (**2,372.8 KiB**) | **3.35x** |
| `.text` | 6,618,710 B (**6,463.6 KiB**) | 1,875,778 B (**1,831.8 KiB**) | **3.53x** |
| `.rodata` | 268,890 B (**262.6 KiB**) | 167,193 B (**163.3 KiB**) | **1.61x** |
| `.eh_frame` / unwind tabloları | 763,420 B (**745.5 KiB**) | 157,988 B (**154.3 KiB**) | **4.83x** |

---

## 4. Paket 1: `speedbench` (`W01`–`W14`)

Komut: `python3 tools/run_speedbench.py --warmup 1 --trials 3 --output-json benchmarks/main/f71_speedbench.json`  
Ayarlar: `page_size=4096`, disk iş yükleri `WAL` + `synchronous=NORMAL`, PRNG tabanı `0x53514C4954453335`. Tüm 14 iş yükünde ve tüm 4 koşuda (56 çalıştırma) FNV-1a 64-bit doğrulama özeti birebir eşleşti.

| İş Yükü | Depolama | İşlem | Rust Medyan (ms) | C Medyan (ms) | Oran (`Rust/C`) | Rust ops/s | C ops/s | Rust RSS (KiB) | C RSS (KiB) | C Heap Peak (KiB) | FNV-1a |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|
| `W01_bulk_insert_prepared` | `disk_wal` | 10,000 inserts | 48.405 | 13.357 | **3.62x** | 206,589.6 | 748,687.5 | 9,076 | 4,932 | 755 | `cf7ef6490b505004` ✓ |
| `W02_create_indexes` | `disk_wal` | 2 indexes | 39.416 | 9.463 | **4.17x** | 50.7 | 211.3 | 10,244 | 5,596 | 1,473 | `d812b7af65788b97` ✓ |
| `W03_pk_point_select` | `disk_wal` | 10,000 queries | 59.268 | 23.117 | **2.56x** | 168,725.2 | 432,579.5 | 10,244 | 5,596 | 945 | `5f466d818d90c0bd` ✓ |
| `W04_secondary_idx_range` | `disk_wal` | 2,000 queries | 24.426 | 7.007 | **3.49x** | 81,881.1 | 285,424.5 | 10,244 | 5,596 | 945 | `902cd404f2b91383` ✓ |
| `W05_full_scan_filter_agg` | `disk_wal` | 20 scans | 57.416 | 13.191 | **4.35x** | 348.3 | 1,516.2 | 10,244 | 5,596 | 946 | `44608b554d6b1493` ✓ |
| `W06_join_group_order` | `disk_wal` | 10 queries | 89.694 | 28.015 | **3.20x** | 111.5 | 356.9 | 10,328 | 5,596 | 1,129 | `fda96b550d88074f` ✓ |
| `W07_window_functions` | `disk_wal` | 3 queries | 206.273 | 46.423 | **4.44x** | 14.5 | 64.6 | 10,548 | 5,880 | 2,323 | `cda431c8e20d1408` ✓ |
| `W08_indexed_update_delete` | `disk_wal` | 4,000 dml_ops | 39.774 | 11.888 | **3.35x** | 100,569.0 | 336,461.3 | 10,548 | 5,880 | 1,033 | `1ec6462bfbcb1629` ✓ |
| `W09_like_text_scan` | `disk_wal` | 20 scans | 90.099 | 17.000 | **5.30x** | 222.0 | 1,176.5 | 10,548 | 5,880 | 1,014 | `b7a41e6d0b21a8a5` ✓ |
| `W10_jsonb_extract_agg` | `memory` | 5,026 ops | 54.175 | 10.901 | **4.97x** | 92,772.9 | 461,047.3 | 10,152 | 5,860 | 1,015 | `92ab122fcccddb22` ✓ |
| `W11_fts5_index_and_bm25` | `memory` | 3,200 ops | 304.734 | 57.234 | **5.32x** | 10,500.9 | 55,910.7 | 11,332 | 6,152 | 976 | `fe20e26c772a3629` ✓ |
| `W12_rtree_insert_and_bbox` | `memory` | 5,500 ops | 300.690 | 26.429 | **11.38x** | 18,291.3 | 208,105.6 | 10,836 | 6,152 | 678 | `b123c883941db5cf` ✓ |
| `W13_autocommit_wal_txns` | `disk_wal` | 300 txns | 16.922 | 10.746 | **1.57x** | 17,728.3 | 27,917.0 | 10,868 | 6,184 | 369 | `afefef885327e87a` ✓ |
| `W14_cli_sql_script` | `disk_wal_cli` | 2,260 sql_stmts | 149.464 | 32.055 | **4.66x** | 15,120.7 | 70,504.6 | 9,172 | 5,092 | 152 | `fc7490e2b80c68e2` ✓ |
| **Toplam / Geomean** | **14 iş yükü** | — | **1,480.756** | **306.826** | **4.06x** (geom) / **4.83x** (toplam) | — | — | **10,968** (suite peak) | **6,024** (suite peak) | — | **14/14 ✓** |

---

## 5. Paket 2: `speedtest1 --testset main --size 100`

Komut: `python3 tools/run_speedtest1.py --size 100 --warmup 1 --trials 3 --output-json benchmarks/main/f71_speedtest1.json`  
Uygulama: C `sqlite/test/speedtest1.c` `testset_main()` (32 görev: `100`–`520`, `980`, `990`) ile `#![forbid(unsafe_code)]` Rust portu (`examples/speedtest1.rs`).  
Doğrulama (`--verify`): `23674002 573a4409d3d2efb9a2072aff97c6cefa6111b1b90cc7a0ef` (C ile bayt-bayt %100 eşit).  
Peak RSS (`wait4 ru_maxrss`): Rust **15,872 KiB** (15.50 MiB) vs C **10,096 KiB** (9.86 MiB) (**1.57x**).

| ID | Görev | Rust Medyan (ms) | C Medyan (ms) | Oran (`Rust/C`) |
|---:|---|---:|---:|---:|
| 100 | 50000 INSERTs into table with no index | 184.878 | 40.0 | **4.62x** |
| 110 | 50000 ordered INSERTS with one index/PK | 302.075 | 57.0 | **5.30x** |
| 120 | 50000 unordered INSERTS with one index/PK | 337.442 | 70.0 | **4.82x** |
| 130 | 25 SELECTS, numeric BETWEEN, unindexed | 161.561 | 66.0 | **2.45x** |
| 140 | 10 SELECTS, LIKE, unindexed | 425.158 | 86.0 | **4.94x** |
| 142 | 10 SELECTS w/ORDER BY, unindexed | 618.690 | 134.0 | **4.62x** |
| 145 | 10 SELECTS w/ORDER BY and LIMIT, unindexed | 329.633 | 73.0 | **4.52x** |
| 150 | CREATE INDEX five times | 488.288 | 109.0 | **4.48x** |
| 160 | 10000 SELECTS, numeric BETWEEN, indexed | 191.179 | 51.0 | **3.75x** |
| 161 | 10000 SELECTS, numeric BETWEEN, PK | 191.270 | 52.0 | **3.68x** |
| 170 | 10000 SELECTS, text BETWEEN, indexed | 356.237 | 154.0 | **2.31x** |
| 180 | 50000 INSERTS with three indexes | 396.695 | 143.0 | **2.77x** |
| 190 | DELETE and REFILL one table | 394.177 | 141.0 | **2.80x** |
| 200 | VACUUM | 491.645 | 141.0 | **3.49x** |
| 210 | ALTER TABLE ADD COLUMN, and query | 12.296 | 3.0 | **4.10x** |
| 230 | 10000 UPDATES, numeric BETWEEN, indexed | 222.115 | 62.0 | **3.58x** |
| 240 | 50000 UPDATES of individual rows | 438.456 | 132.0 | **3.32x** |
| 250 | One big UPDATE of the whole 50000-row table | 48.675 | 14.0 | **3.48x** |
| 260 | Query added column after filling | 11.163 | 3.0 | **3.72x** |
| 270 | 10000 DELETEs, numeric BETWEEN, indexed | 538.545 | 259.0 | **2.08x** |
| 280 | 50000 DELETEs of individual rows | 492.870 | 174.0 | **2.83x** |
| 290 | Refill two 50000-row tables using REPLACE | 943.822 | 312.0 | **3.03x** |
| 300 | Refill a 50000-row table using `(b&1)==(a&1)` | 399.757 | 130.0 | **3.08x** |
| 310 | 10000 four-ways joins | 817.710 | 386.0 | **2.12x** |
| 320 | subquery in result set | 940.264 | 333.0 | **2.82x** |
| 400 | 70000 REPLACE ops on an IPK | 311.883 | 80.0 | **3.90x** |
| 410 | 70000 SELECTS on an IPK | 908.215 | 584.0 | **1.56x** |
| 500 | 70000 REPLACE on TEXT PK (`WITHOUT ROWID`) | 403.439 | 92.0 | **4.39x** |
| 510 | 70000 SELECTS on a TEXT PK (`WITHOUT ROWID`) | 1,027.049 | 621.0 | **1.65x** |
| 520 | 70000 SELECT DISTINCT | 187.138 | 53.0 | **3.53x** |
| 980 | PRAGMA integrity_check | 785.788 | 313.0 | **2.51x** |
| 990 | ANALYZE | 105.419 | 31.0 | **3.40x** |
| **Toplam** | **32 görev (`--testset main --size 100`)** | **13,498.224** | **4,902.0** | **2.75x** (toplam) / **3.28x** (geom) |

> [!NOTE]
> **Yan bulgu (`speedtest1 --size 5`):** `--size 100` tüm 32 görevde (`PRAGMA integrity_check` ve 23.67 MB `Verification Hash` dahil) %100 geçerken, daha küçük ölçekli `--size 5` denemesinde test 200 (`VACUUM`) + test 210 (`ALTER TABLE z2 ADD COLUMN d INT DEFAULT 123`) sonrasında test 230 (`UPDATE z2 SET d=b*2 WHERE b BETWEEN ?1 AND ?2;`) adımında `database disk image is malformed` hatası gözlendi. Ayrı inceleme maddesi olarak devir notuna işlendi.

---

## 6. Paket 3: `./sqltest` (7 CLI Ailesi + `wait4` Peak RSS)

Komut: `python3 tools/measure_sqltest_rss.py --direct-bench --candidate target/release/sqliters --c-ref /home/hakan/github/sqliters/target/sqlite-ref/sqlite3_o3 --warmup 1 --trials 3 --seed 20261120 --output-json benchmarks/main/f71_sqltest.json`  
`/home/hakan/github/sqliters/sqltest` deposuna dokunulmadan, birebir aynı 7 CLI iş yükü ve tohum (`seed=20261120`) canlı C trunk `3.56.0 -O3` (`755bcffd`) ile iç içe geçmiş 3 denemede ölçüldü; 7/7 ailenin `stdout SHA-256` özeti birebir eşleşti.

| Aile | Rust Medyan (ms) | C Medyan (ms) | Oran (`Rust/C`) | Rust Peak RSS (KiB) | C Peak RSS (KiB) | RSS Oranı | `stdout SHA-256` |
|---|---:|---:|---:|---:|---:|---:|---|
| `ingest/cli-import` | 73.760 | 21.827 | **3.38x** | 9,568 | 5,492 | 1.74x | ✓ |
| `ingest/cli-read-auto` | 73.990 | 22.200 | **3.33x** | 8,700 | 4,688 | 1.86x | ✓ |
| `ingest/cli-read-batch` | 312.372 | 45.944 | **6.80x** | 9,596 | 5,496 | 1.75x | ✓ |
| `ingest/cli-persistent-auto` | 64.035 | 21.655 | **2.96x** | 8,688 | 4,596 | 1.89x | ✓ |
| `ingest/cli-persistent-batch` | 308.600 | 53.262 | **5.79x** | 9,556 | 5,152 | 1.85x | ✓ |
| `uuid-query/join-index` | 117.087 | 46.549 | **2.52x** | 13,632 | 8,584 | 1.59x | ✓ |
| `uuid-query/join-noindex` | 102.355 | 40.763 | **2.51x** | 12,712 | 7,836 | 1.62x | ✓ |
| **Toplam / Geomean** | **1,052.199** | **252.200** | **3.63x** (geom) / **4.17x** (toplam) | **13,632** (maks) | **8,584** (maks) | — | **7/7 ✓** |

---

## 7. Faz 7 (`F7.2`–`F7.5`) Öncelikli Darboğaz Sıralaması

Taban ölçümünün işaret ettiği en yüksek kaldıraçlı alanlar:

1. **R-Tree sanal tablo yolu (`W12_rtree_insert_and_bbox`: 11.38x, 300.69 vs 26.43 ms):** R-Tree düğüm okuma/yazma iç SQL hazırlık/yürütme ve ayırma maliyeti.
2. **CLI toplu betik ve deyim hazırlama yolu (`ingest/cli-read-batch`: 6.80x, `ingest/cli-persistent-batch`: 5.79x, `W14_cli_sql_script`: 4.66x):** Satır-satır SQL ayırma (`complete.c` / `split_first_statement`), `prepare_v2` başına ayrıştırma/derleme ve toplu çalıştırma döngüsü.
3. **FTS5 dizinleme ve `bm25()` puanlama (`W11_fts5_index_and_bm25`: 5.32x, 304.73 vs 57.23 ms):** Segment birleştirme, belirteçleştirici ve yardımcı sanal tablo erişimi.
4. **Metin tarama (`LIKE`), sıralayıcı ve pencere fonksiyonları (`W09`: 5.30x, `speedtest1 140/142/145`: 4.52x–4.94x, `W07`: 4.44x, `W05`: 4.35x):** VDBE iç döngüsü (`OP_Column`/`OP_Function`/kayıt açma), UTF-8 `LIKE` eşleştirme ve `vdbesort` bellek kopyalamaları.
5. **JSONB ayrıştırma ve toplama (`W10_jsonb_extract_agg`: 4.97x, 54.18 vs 10.90 ms):** JSONB yol değerlendirme ve ara `Mem`/vektör ayırmaları.
6. **Hazırlanmış `INSERT`/`REPLACE` ve B-Tree/kayıt yazma yolu (`speedtest1 100/110/120/150/500`: 4.39x–5.30x, `W01`/`W02`: 3.62x–4.17x):** `BtCursor` anahtar arama/karşılaştırma, `encode_record` ve sayfa hücresi yazımı (`OP_MakeRecord`/`OP_Insert`/`OP_IdxInsert`).
7. **İkili boyutu ve bellek ayak izi (`F7.5`):** CLI ikili boyutu 3.35x (`7,956.9 KiB` vs `2,372.8 KiB`; `.text` 3.53x, `.eh_frame` 4.83x) ve Peak RSS 1.57x–1.89x; profil ayarları (`lto`, `codegen-units`, `panic`, `strip`) ve sıcak yapı boyutları (`Mem`, `VdbeOp`, `PgHdr`) hedeflenecek.
