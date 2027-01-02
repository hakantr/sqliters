# C SQLite referansı: kurulum, derleme tarifi ve güncelleme

Bu belge, sqliters'ın 1:1 karşılaştırıldığı C SQLite referansının nereden alındığını, nasıl derlendiğini ve nasıl güncelleneceğini anlatır. Yeni bir ajan referansı bu tariften birebir yeniden kurabilmelidir.

## Geçerli referans

| Alan | Değer |
|---|---|
| Hat | SQLite trunk (`github.com/sqlite/sqlite`, `master` dalı; Fossil deposunun aynası) |
| Git commit | `6f969cc9a2cc2327dc6a85bdc6e67cd40b16d783` |
| Fossil check-in | `8104ba4026874fe06230def74a370fcc4c507c04220c927499eb87b20c7f1bed` |
| Sürüm | `3.56.0` (trunk, 2027-01-01 20:46:49 UTC; VERSION 40ef503'te 3.56'ya çıktı) |
| Kaynak ağacı | `sqlite/` (git'e dahil değil; `.gitignore`) |
| Kayıt | `target/sqlite-ref/REFERENCE.txt` |

Referans geçmişi:
- 2027-01-02 (Tur 42–44 / `F2.22` `[x]`, birleştirmeler `a9a45520`, `52e93eb8`, `a1db02d9`, `789d857c`): `755bcffd` → `6f969cc9` (2027-01-01 20:46:49 UTC, Fossil `8104ba40...`); **148/148** birleştirme dışı (toplam 155) commit eksiksiz sınıflandırılıp port edildi (`docs/YOL_HARITASI.md` `F2.22` `[x]`, `docs/devir/yetenek.md` Tur 52–55). Tüm C referans ikilileri (`testfixture`, `sqlite3_ext`, `sqlite3`, `sqlite3_test`, `sqlite3_o3`, `sqlite3_analyzer`, `dbhash`, `sqldiff`, `sqlite3_rsync`) `target/sqlite-ref/` altında sıfırdan derlendi; eski ikililer ve C ara ürünleri `target/sqlite-ref-755bcffd/` altına arşivlendi. `PRAGMA compile_options` değişmedi (`0` fark), `check-profiles.sh` **4/4 PASS**, `cargo test --workspace` **`1779 passed, 0 failed`**.
- 2026-12-26 (Tur 33 / `F2.21`, birleştirme `5d176b81`): `9c488afe` → `755bcffd` (2026-12-26 16:04:48 UTC, Fossil `0a9843de...`); 16 commit (tablo: `docs/YOL_HARITASI.md` F2.21 `[x]`, `docs/devir/yetenek.md` Tur 43: `034c950` `VACUUM` CTAS `SQLITE_CORRUPT` + yinelenen `IF NOT EXISTS` şema atlama, `f267477` pencere satır atlama sayacı, `ea1159b` vektör `IN` `SF_Distinct`, `81b8a88` `sqlite3session_diff` PK/non-PK `COLLATE BINARY` + `typeof()`, `f60106a` `WHERE_IN_SEEKSCAN` `WHERE_BIGNULL_SORT`, `0587294` FTS5 `snippet()` ikili arama, `534d945` `pager_playback` `0xffffffff`, `f0ab268` `base64` `>=0x80` `ND`, `b67e86f` CLI `.restore` `OPEN_CREATE`'siz, `7c44f5b`+`ae381e0` `geopoly` ayrıştırma/OOM/EOF, `b0d4935`+`3e50b3e` `cache=shared` vtab `integrity_check`/yaşam döngüsü, `5ee6da8` JS/WASM N/A, `7dbbf70` CTAS `FLEXNUM→NUMERIC`, `755bcff` FTS5 `vtab_in(i,-1)`). Tüm C referans ikilileri (`testfixture`, `sqlite3_ext`, `sqlite3`, `sqlite3_test`, `sqlite3_analyzer`, `dbhash`, `sqldiff`, `sqlite3_rsync`) `target/sqlite-ref/` altında yeniden derlendi; eskiler `target/sqlite-ref-9c488afe/`. `PRAGMA compile_options` değişmedi (`0` fark).
- 2026-12-24 (d34 öncesi): `d277650d` → `9c488afe` (2026-12-23 20:54:27 UTC); 2 commit (tablo: `docs/YOL_HARITASI.md` F2.20 `[x]`, Tur 26 `159b7da9`: `5f0981a` `SQLITE_DEFAULT_CTES=50000` / `SQLITE_MAX_CTES=1000000` + `with2.test` 78/78 + `sandbox1.sql` 13/0; `9c488af` `sqlite3FpDecode` yuvarlama duyarlılığı + `fptest01.sql` 18/0). C ikilileri (`testfixture`, `sqlite3_ext`, `sqlite3`, `sqlite3_test`, `sqlite3_analyzer`, `dbhash`, `sqldiff`, `sqlite3_rsync`) `target/sqlite-ref/` altında yeniden derlendi; eski ikililer `target/sqlite-ref-d277650d/`. `PRAGMA compile_options` değişmedi (`0` fark). Yeni C tabanı `taban-c` (1554 Tcl dosyası, 1376 tam geçen = `d277650d` 1368 + 8 yeni araç süiti `sqldiff1` 22/22, `sessiondiff` 3/3, `rsync1..6` 253/253; `with2` 74 → 78; yalnız 5 PRNG dosyası oynadı) ve `c-sql` (31/31 `ok`, `fptest01.sql` 17 → 18); eskiler `taban-c-d277650d*` ve `c-sql-d277650d*`.
- 2026-12-23 (d33 öncesi): `27b37bc5` → `d277650d` (2026-12-23 18:17:37 UTC); 5 commit (tablo: `docs/YOL_HARITASI.md` F2.19; `d277650` `exprSandbox` sabit denetimi sırası + `test/sandbox1.sql` testcase 180/181 Tur 13 `b51af0ba` ile port edildi, kalan 4 commit WASM `/fiddle` `SQLITE_SHELL_FIDDLE` derleme dalı). C ikilileri ve C tabanı `sqliters-ref`'te derlenip ana ağaca kopyalandı; eski ikililer `target/sqlite-ref-27b37bc5/`, eski C tabanı `target/c-ref-runs/taban-c-27b37bc5*` ve `c-sql-27b37bc5*`. `PRAGMA compile_options` değişmedi (`compile_options-SAME`). Yeni C tabanında (1554 Tcl, 31 CLI `.sql`) yalnız C'nin kendi PRNG sayısına bağlı 5 dosya oynadı (`fts5bigtok`, `fts5fault1/2`, `rtree3`, `crash`); CLI tabanı birebir aynı (`C-SQL-SAME`).
- 2026-12-23 (d32 öncesi): `01d2ef3c` → `27b37bc5` (2026-12-23 08:58:10 UTC); 152 commit (ilk 6'sı R99 `28836e0`, kalan 146'sı Koordinatör Tur 1–4 paketlerinde: `docs/devir/yetenek.md` Tur 10–13). C ikilileri ve C tabanı `sqliters-ref`'te derlenip ana ağaca kopyalandı; eski ikililer `target/sqlite-ref-01d2ef3c/`, eski C tabanı `target/c-ref-runs/taban-c-01d2ef3c*` ve `c-sql-01d2ef3c*`. `PRAGMA compile_options` listesine `MAX_RECURSION=1000` eklendi (`0fe0bc3`). C Tcl tabanı 1544 → 1554 dosya (+10 yeni dosya: `fts5corruptD`, `autoindex6`, `mxhash`, `vtabrecurse`, `rsync1..6`), CLI `.sql` tabanı 31 dosya (`btree01.sql`, `json01.sql`, `misc006.sql`, `misc007.sql` dahil).
- 2026-12-10 (d31 öncesi): `e524460b` → `01d2ef3c` (2026-12-09 21:06 UTC); 15 commit. Tablo: `docs/YOL_HARITASI.md` F2.17 (port `trunk-denetim` tur 2'de). C ikilileri `sqliters-ref`'te (`sqlite/` orada C deposunun ayrı worktree'si) derlenip ana ağaca kopyalandı (`target/koord/ref31.sh`, `ref31-main.sh`); ana ağacın `sqlite/bld*`'si de yeniden derlendi. Eski ikililer ve test ara ürünleri `target/sqlite-ref-e524460b/`, eski C tabanı `target/c-ref-runs/taban-c-e524460b*` ve `c-sql-e524460b*`. testfixture'ın `compile_options` listesi değişmedi. C tabanında 28 dosyanın sayısı değişti: değişen test dosyaları (index 120 → 302, reprepare 42 → 56, regexp2 81 → 92, func 15030 → 15033), tkt-9f2eb3abac 220 → 222 ve faultsim toplamları (fts5fault*, fts3fault*, fts4merge2, rtree3, crash); CLI tabanı aynı.
- 2026-12-09 (d30 öncesi): `2da5f515` → `e524460b` (2026-12-08 20:10 UTC); 18 commit. Tablo: `docs/YOL_HARITASI.md` F2.15. Ajanlar eski referansı kullanırken ana ağaç değişmesin diye yeni referans önce ayrı worktree'lerde kuruldu: `/home/hakan/github/sqliters-ref` (dal `ref-e524460`, `sqlite/` C deposunun ayrı bir worktree'si; `tools/c-ref` ROOT'u yerel olarak çevrili). d30 orada koşuldu. `sqlite/test`'i kullanan ajan kalmayınca ana ağacın `sqlite/`'i `e524460b`'ye geçirildi, yeni ikililer kopyalandı. Eski ikililer ve test ara ürünleri `target/sqlite-ref-2da5f515/`, eski C tabanı `target/c-ref-runs/taban-c-2da5f515*` ve `c-sql-2da5f515*`. testfixture'ın `compile_options` listesi değişmedi.
- 2026-12-08 (d28 öncesi): `65ceee7c` → `2da5f515` (2026-12-08 00:19 UTC); 2 commit. Tablo: `docs/YOL_HARITASI.md` F2.14. Eski ikililer ve test ara ürünleri `target/sqlite-ref-65ceee7c/`. testfixture'ın `compile_options` listesi değişmedi.
- 2026-12-07 (d27 öncesi): `b5cfd9aa` → `65ceee7c` (2026-12-07 14:18 UTC, 3.55.0 sürüm check-in'i); 3 commit. Tablo: `docs/YOL_HARITASI.md` F2.13. Eski ikililer ve test ara ürünleri `target/sqlite-ref-b5cfd9aa/`. testfixture'ın `compile_options` listesi değişmedi.
- 2026-12-07 (d26 öncesi): `bb144c77` → `b5cfd9aa` (2026-12-07 00:13 UTC); 33 birleştirme dışı commit. Tablo: `docs/YOL_HARITASI.md` F2.12. Eski ikililer ve test ara ürünleri `target/sqlite-ref-bb144c77/`. testfixture'ın `compile_options` listesi değişmedi.
- 2026-12-05 (d25 öncesi): `9118365b` → `bb144c77` (2026-12-05 14:11 UTC); 6 commit (bb144c7 alt sorgular ifade derinliğine sayılır, 258e9f7 CLI heredoc taşması, 1a9b057 JSON SQLITE_LIMIT_LENGTH, 00f330b ve cd8fdd9 tarih/saat sınır durumları, 033e67e kvvfs). Eski ikililer `target/sqlite-ref-9118365b/`. `compile_options` değişmedi. Testlerin derlediği C ara ürünleri (`amalg/`, `c_*_helper`, `sqlite3.o`, `sqlite3_strict_subtype.o`) referansla birlikte eskir: güncellemede `target/sqlite-ref-<eski>/test-artifacts/` altına taşınır, `cargo test` yeniden derler. `tests/sqlite_test_manifest.json` `tools/generate_sqlite_test_wrappers.py` ile yeniden üretilir.
- 2026-12-05: `5af112c8` (2026-12-01 22:23 UTC) → `9118365b` (2026-12-05 11:40 UTC); 85 birleştirme dışı commit, 112 dosya. Eski ikililer `target/sqlite-ref-5af112c8/` altında. testfixture'ın `compile_options` listesi değişmedi. Fark, iki ajan hattında tabloya dökülüp port ediliyor (`docs/YOL_HARITASI.md` F2.10).
- Önceki referans 3.54.1'di (check-in `555e07ef…`). O kaynak `target/upstream/sqlite-3.54.1/`, eski ikililer `target/sqlite-ref-3.54.1/` altında duruyor. Yalnız fark incelemek için tutulurlar; yeni karşılaştırmalarda kullanılmazlar.

## Dizin düzeni

```
sqlite/                         trunk kaynağı (git klonu; 2026-09-01'den beri geçmiş)
sqlite/bld/                     varsayılan configure derlemesi (CLI, analyzer, amalgamation)
sqlite/bld-test/                testfixture derlemesi (--all --debug --memsys5)
target/sqlite-ref/testfixture   C Tcl test koşucusu (sqlite/test/*.test için referans)
target/sqlite-ref/sqlite3_ext   CLI eşliği referansı (Rust CLI ile aynı derleme seçenekleri)
target/sqlite-ref/sqlite3       düz CLI (ek -D seçeneği yok)
target/sqlite-ref/sqlite3_analyzer
target/sqlite-ref/sqlite3_test  SQLITE_TEST ile derlenmiş düz CLI
target/sqlite-ref/cbin/sqlite3  PATH'e konacak düz CLI bağlantısı
target/sqlite-ref/amalg/        Rust testlerinin kendi kurduğu amalgamation (yoksa testler oluşturur)
```

`target/` altındaki her şey yeniden üretilebilir; silinirse bu tarifle geri kurulur.

## Ön koşullar

- `gcc`, `make`, `tclsh8.6` ve `tcl8.6-dev` gerekir. `tcl8.6-dev` olmadan `configure`, `tclConfig.sh` dosyasını bulamaz ve testfixture derlenmez.
- `sudo` şifresiz çalışır; eksik paket kurulabilir: `sudo apt-get install -y tcl8.6-dev`.
- Kurulu ek paketler: `valgrind` 1:3.26.0 (R26, 2026-12-07; bellek hatası ve ayırma incelemeleri için); `llvm-tools-preview` (`rustup component add llvm-tools-preview`, Rust `1.101.0`, 2026-12-26, kullanıcı kararı `K-7` Faz 7 PGO için).

## Derleme tarifi

```bash
cd /home/hakan/github/sqliters

# 1) Kaynak (ilk kurulum; güncelleme için aşağıdaki bölüme bakın)
git clone --shallow-since=2026-09-01 https://github.com/sqlite/sqlite.git sqlite

# 2) Varsayılan derleme: CLI, analyzer, amalgamation (sqlite3.c, shell.c)
mkdir -p sqlite/bld && cd sqlite/bld && ../configure && make -j8 sqlite3 sqlite3_analyzer sqlite3.c shell.c && cd ../..

# 3) testfixture: eski referansla aynı seçenek kümesi
#    (DEBUG, FTS3/4/5, RTREE, GEOPOLY, SESSION, PREUPDATE_HOOK, MEMSYS5, DBPAGE/DBSTAT/STMT/BYTECODE vtab, CARRAY, PERCENTILE ...)
mkdir -p sqlite/bld-test && cd sqlite/bld-test && ../configure --all --debug --memsys5 && make -j8 testfixture && cd ../..

# 4) Referans ikilileri
B=sqlite/bld; R=target/sqlite-ref; mkdir -p $R/cbin
gcc -O2 -DSQLITE_ENABLE_FTS5 -DSQLITE_ENABLE_RTREE -DSQLITE_ENABLE_DBSTAT_VTAB -DSQLITE_ENABLE_MATH_FUNCTIONS \
    -DSQLITE_ENABLE_DBPAGE_VTAB -I$B $B/shell.c $B/sqlite3.c -lm -o $R/sqlite3_ext
gcc -O2 -I$B $B/shell.c $B/sqlite3.c -lm -o $R/sqlite3
# SQLITE_TEST'li düz CLI: Rust testlerinin derlemesi test-diagnostics'li (C'nin SQLITE_TEST'i);
# onun pragma listesi (lock_status) bununla karşılaştırılır (tests/v6b_pragma_codegen.rs)
gcc -O2 -DSQLITE_TEST -I$B $B/shell.c $B/sqlite3.c -lm -o $R/sqlite3_test
cp sqlite/bld-test/testfixture $R/testfixture
cp $B/sqlite3_analyzer $R/sqlite3_analyzer
ln -sf ../sqlite3 $R/cbin/sqlite3
```

### Doğrulama

```bash
echo 'SELECT sqlite_version(), sqlite_source_id();' | target/sqlite-ref/sqlite3_ext
printf 'sqlite3 db :memory:\nputs [db eval {PRAGMA compile_options}]\n' > /tmp/co.tcl && target/sqlite-ref/testfixture /tmp/co.tcl
```

- testfixture'ın `PRAGMA compile_options` çıktısı 3.54.1 referansıyla aynı. Tek fark `MAX_MMAP_SIZE`'tır: trunk'ta 64 bit varsayılanı `0x1000000000` (64 GiB) oldu.
- `sqlite3_ext`'in seçenekleri Rust CLI'nın bugünkü seçenekleriyle aynıdır. Fark yine yalnız `MAX_MMAP_SIZE`'tır.
- 2026-12-03: `sqlite3_ext`'e `-DSQLITE_ENABLE_DBPAGE_VTAB` eklendi (Rust CLI `dbpage-vtab` feature'ıyla derleniyor; `.recover` bunu ister, SQLITE_SHELL_HAVE_RECOVER). Önceki ikili `target/sqlite-ref/sqlite3_ext.nodbpage-5af112c8` adıyla duruyor.

## Test ortamı (C ve Rust için aynı)

Her iki koşucu da aynı ortamda çalışır:

```bash
ulimit -n 1024        # makinenin 524288 sınırında misc7-6 C'de de bitmiyor
env -i PATH=/home/hakan/github/sqliters/target/sqlite-ref/cbin:/usr/bin:/bin HOME=$HOME LC_ALL=C TZ=UTC \
    TMPDIR=<geçici dizin> CARGO_MANIFEST_DIR=/home/hakan/github/sqliters \
    <testfixture | target/debug/tclsuite> /home/hakan/github/sqliters/sqlite/test/<ad>.test
```

- Her koşu kendi boş geçici dizininde başlar; test dosyaları göreli yollar kullanır.
- C ve Rust aynı `sqlite/test/*.test` dosyasını koşar. Karşılaştırma alt test sayıları ve başarısız alt test adlarıyla yapılır.
- Betikler: `tools/c-ref/run-one.sh`, `run-all.sh`, `report.py` bu ortamı kurar (`docs/YOL_HARITASI.md` F0.4).
- Workspace testleri: `PATH=target/sqlite-ref/cbin:$PATH cargo test --workspace --no-fail-fast -j 8`.

## Referansı güncelleme (yeni trunk noktası)

1. `git -C sqlite fetch origin master`. Yeni commit'i ve Fossil kimliğini (`manifest.uuid`) not edin.
2. Farkı çıkarın: `git -C sqlite diff --stat <eski> <yeni> -- src ext tool test`. Davranışı etkileyen her C değişikliği için Rust karşılığında bir port maddesi açın; dosya eşlemesi `README.tr.md` içindeki tablodadır.
3. `git -C sqlite checkout <yeni>` ile kaynağı ilerletin. Ardından yukarıdaki derleme tarifini baştan uygulayın.
4. Bu belgedeki "Geçerli referans" tablosunu ve `target/sqlite-ref/REFERENCE.txt`'yi güncelleyin.
5. `crates/sqliters-types/src/limits.rs` içindeki `SQLITE_VERSION`/kaynak kimliğini ve `Cargo.toml` açıklamasını yeni sürüme çekin.
6. Taban ölçümünü yenileyin: tüm test dosyaları C'de ve Rust'ta (`docs/DURUM.md` → "Taban ölçüm").

Referans yalnız yukarıdaki adımlarla ve bir commit'le değişir. Ara noktaya geçmek, eski noktada kalmak gibi kararlar `docs/DURUM.md`'ye yazılır.

## 3.54.1 → trunk farkı (ilk geçiş)

`git log 5752022..5af112c` aralığı: 846 commit (784'ü birleştirme dışı). Değişen dosya sayıları:

| Dizin | Değişen dosya |
|---|---|
| `src/` | 60 |
| `ext/` | 165 |
| `test/` | 190 |
| `tool/` | 7 |

`src/` içindeki değişiklik büyüklüğü sırası: `shell.c.in`, `treeview.c`, `alter.c`, `where.c`, `fkey.c`, `select.c`, `expr.c`, `json.c`, `vdbe.c`, `sqliteInt.h`, `wherecode.c`, `vdbeaux.c`, `build.c`, `pragma.c`, `func.c`, `trigger.c`, `main.c`, `btree.c`, `window.c`, `whereexpr.c` ve diğerleri.

Öne çıkan yeni yetenekler:
- `sqlite3_result_str()`
- `OP_NoWriter`
- `SQLITE_DBCONFIG_VDBE_TRACE`
- JSON'da 64 bitten büyük tamsayı kabulü
- pragma sanal tablolarında `schema` gizli sütunu
- CLI: `.safe`, `.check -v`, `dualrep()`, `capable()`, tryeval eklentisi

Bunların dışında ALTER/FK/RETURNING/WAL/secure_delete ve FTS3/FTS5/R-Tree bozuk kayıt sertleştirmeleri gibi çok sayıda hata düzeltmesi var.

Port sırası ve takibi `docs/YOL_HARITASI.md` → Faz 2'dedir.

## Gerçek sınır duman testi (bellek bütçesi, R+)

Ölçüt: süreç ölmez, `out of memory` / `database or disk is full` döner, sınırdan sonra `PRAGMA integrity_check` `ok` verir. `B=target/debug/sqliters` (`cargo build -j 4 -p sqliters-cli`).

```bash
# 1) Sert yığın sınırı: C ile aynı ileti ("out of memory"); C'de de: target/sqlite-ref/cbin/sqlite3
$B t.db "PRAGMA hard_heap_limit=20000000; CREATE TABLE t(a); INSERT INTO t VALUES(1); SELECT length(randomblob(30000000));"
$B t.db "SELECT count(*) FROM t; PRAGMA integrity_check;"      # 1 / ok

# 2) cgroup bellek sınırı (systemd --user kullanılabilir; sudo gerekmez): sınırın altında bir hard_heap_limit
systemd-run --user --scope -q -p MemoryMax=64M $B :memory: \
  "PRAGMA hard_heap_limit=40000000; CREATE TABLE t(a); INSERT INTO t SELECT randomblob(1000000) FROM generate_series(1,100);"
# beklenen: "out of memory", çıkış kodu 0 (süreç OOM-kill edilmez)

# 3) Sayfa önbelleği sınırı: önbellek sınırı tutar, deyim yine de biter (sayfalar diske taşar)
/usr/bin/time -f "maxrss=%MKB" $B t.db < iş.sql   # hard_heap_limit=20000000 + cache_size=-500000: maxrss ~41 MB, 400000 satır eklenir

# 4) Gerçek ENOSPC: küçük tmpfs
sudo mount -t tmpfs -o size=2m tmpfs mnt && sudo chown $USER mnt
$B mnt/f.db "CREATE TABLE t(a,b); INSERT INTO t SELECT value, randomblob(1000) FROM generate_series(1,5000);"   # "No space left on device"
$B mnt/f.db "PRAGMA integrity_check;"                          # ok
sudo umount mnt
```

2026-12-05 sonuçları: 1) NOMEM ve `ok`; 2) NOMEM, süreç canlı; 3) maxrss 41 MB (sınırsız 255 MB); 4) ENOSPC hatası, `integrity_check` `ok`.
