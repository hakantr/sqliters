# Özellik matrisi ve Cargo feature tasarımı

Hedef: C SQLite'ın derleme zamanında açılıp kapanan bütün yeteneklerini sqliters'ta aynı biçimde sunmak. C'deki her `#ifdef SQLITE_ENABLE_X` / `#ifndef SQLITE_OMIT_X` bloğunun Rust portunda aynı yerde bir `#[cfg(feature = "...")]` karşılığı olur. Hangi özelliklerin derleneceğini kullanıcı Cargo feature'larıyla seçer.

Bu belge iki şey içerir:

1. Feature tasarımının kuralları.
2. C seçeneklerinin tam listesi; her seçeneğin Cargo adı ve bugünkü durumu.

Durum sütunu taban ölçümle (Faz 0) ve her port adımıyla güncellenir.

## 1. Tasarım kuralları

### 1.1 Ad eşlemesi

| C | Cargo | Varsayılan |
|---|---|---|
| `SQLITE_ENABLE_X` | `x` (küçük harf, `_` → `-`), ör. `SQLITE_ENABLE_STAT4` → `stat4` | kapalı (opt-in) |
| `SQLITE_OMIT_X` | `x` adlı **varsayılan açık** feature, ör. `SQLITE_OMIT_JSON` → `json` | açık; `default-features = false` ile kapanır |

Cargo feature'ları toplamsaldır: bir bağımlı açarsa herkes için açılır. Bu yüzden "omit" seçenekleri feature'ı açmakla değil, kapatmakla temsil edilir. Böylece C'nin "OMIT" anlamı toplamsal kurala uyar.

`SQLITE_DEFAULT_*` ve `SQLITE_MAX_*` gibi değerli seçenekler Cargo feature'ı olamaz. Bunlar:
- `sqliters-types/src/limits.rs` içinde C varsayılanıyla sabit tutulur;
- istenirse derleme zamanı ortam değişkeniyle değiştirilir (`SQLITERS_MAX_MMAP_SIZE=...`). Bu değişkenler `option_env!` ve bir `const` ayrıştırıcıyla okunur. Harici crate kullanılmaz.

### 1.2 Tek gerçek kaynağı

- Etkin seçeneklerin listesi tek yerde üretilir: `sqliters-types/src/compile_options.rs` içinde `ctime.c`'nin dinamik portu (`cfg!(feature = ...)` ve `limits.rs` `const fn` `option_env!("SQLITE_*")`; `c7c8e0a0`, `febad6b8`, `3dbd97a2`). Liste C'nin alfabetik sırasını ve biçimini birebir korur; eski sabit `SQLITE_REFERENCE_COMPILE_OPTIONS` listesi kaldırılmıştır.
- `PRAGMA compile_options`, `sqlite_compileoption_used()`/`_get()` ve Tcl test koşucusunun `sqlite_options` dizisi (`test_config.c` portu) bu dinamik listeden beslenir. Böylece `ifcapable` C'deki gibi çalışır.

### 1.3 Profiller (feature demetleri)

Her profil, aynı `-D` bayraklarıyla derlenmiş bir C referansıyla eşleşir. Testler o profilin C karşılığına karşı koşulur.

| Profil | İçerik | C karşılığı |
|---|---|---|
| `default` | C kütüphanesinin bayraksız varsayılanı: bütün OMIT-feature'ları açık, ENABLE'lar kapalı | `gcc sqlite3.c` (bayraksız) → `target/sqlite-ref/sqlite3` |
| `cli-ref` | `default` + `dbpage-vtab fts5 rtree dbstat-vtab math-functions` (`sqliters-cli`'nin varsayılan feature'ı; `--no-default-features` = `default`) | `target/sqlite-ref/sqlite3_ext` |
| `configure-cli` | `./configure && make sqlite3` seçenekleri (FTS3/4, RTREE, DBPAGE/DBSTAT/STMT/BYTECODE vtab, EXPLAIN_COMMENTS, OFFSET_SQL_FUNC, PERCENTILE, UNKNOWN_SQL_FUNCTION, STRICT_SUBTYPE, DQS=0, HAVE_ZLIB) | `sqlite/bld/sqlite3` |
| `testfixture` | `configure --all --debug --memsys5` seçenekleri | `target/sqlite-ref/testfixture` |
| `full` | Taşınabilir bütün ENABLE'lar | eşleşen `-D` listesiyle elle derlenen C |
| `minimal` | Seçilmiş OMIT'ler kapalı (ör. `json`, `window-func`, `virtual-table`) | eşleşen `-DSQLITE_OMIT_*` ile C |

### 1.4 Uygulama kuralları

1. `cfg` kapısı C'deki `#if` bloğunun karşılığı olan yerde durur. Kapsamı da aynıdır. "Kolay olsun" diye başka bir yere taşınmaz.
2. Bir feature'ın kapalı olması diğer davranışları değiştirmez. Kanıtı, o profilin C karşılığıyla 1:1 test geçişidir.
3. Her feature `Cargo.toml`'da tek yerde tanımlanır (kök `sqliters` crate'i) ve ilgili alt crate'lere iletilir (`sqliters-codegen/fts5` gibi).
4. Yeni bir C yeteneği port edilirken önce feature'ı ve `ctime` kaydı eklenir. Ardından kod, sonra testler gelir. Feature kapalı derleme de CI matrisinde kalır.
5. C'de olmayan yetenekler (bkz. `docs/ILERI_SURUM.md`) ayrı bir ad alanındadır: `x-` önekiyle (`x-rtree-deferred-write` gibi). Hiçbiri varsayılan ya da C eşleşmeli profillerde açık değildir.
6. **Kod özelliği / kullanıcı özelliği ayrımı (Y-31).** Cargo özellikleri çalışma alanında birleşir: Tcl ikilileri (`tclsuite`) kodu derlemek için bir özelliği açınca aynı özellik her crate'te ve `cargo test --workspace` altında açık olur. C'nin `-DSQLITE_ENABLE_*` seçeneği bu birleşmeyle varsayılan açılmamalıdır. Bu yüzden çalışma anı seçeneği taşıyan özellik ikiye ayrılır: `<ad>-code` yalnız modülü derler (seçenek biti `sqliters-types`te çalışma anında `set_*_option` ile, fts3/fts5 gibi, açılır; `tclsuite` bunu kullanır), `<ad>` = `<ad>-code` + `sqliters-types/<ad>` (seçenek bitinin varsayılanı açık: kütüphane kullanıcısının C'deki `-DSQLITE_ENABLE_<AD>` karşılığı). Şu an böyle ayrılanlar: `geopoly`, `carray` (`sqliters-core`). `ext-*` özellikleri (Y-30) zaten yalnız koddur: hiçbiri bağlantıya kendiliğinden kaydolmaz, kaydı kabuk ya da test düzeneği yapar, bu yüzden ayrıma gerek yoktur. fts3/fts4/fts5/rtree/dbstat/math/dbpage/preupdate/session `tclsuite` tarafından özellik olarak açılmaz, yalnız çalışma anında `set_*` ile açılır.

## 2. ENABLE seçenekleri

"C blok" sütunu, trunk `src/` + `ext/` içindeki `#if…SQLITE_ENABLE_X` satır sayısıdır; port işinin kabaca büyüklüğünü gösterir.

Durum değerleri:
- **var**: port edilmiş ve testli
- **kısmi**: bir kısmı port edilmiş
- **yok**: port edilmemiş
- **doğrulanacak**: kodda iz var ama C'ye karşı ölçülmedi
- **kapsam dışı**: gerekçesiyle birlikte

Codegen/VDBE portu, eski referans derlemenin seçenekleriyle yapıldı. Bu yüzden o derlemede kapalı olan blokların çoğu **atlandı**. Örneğin `crates/sqliters-codegen/src/analyze.rs` STAT4'süz port edilmiştir.

### 2.1 SQL, planlayıcı ve çekirdek

| C seçeneği | Cargo | C blok | Durum | Not |
|---|---|---|---|---|
| `STAT4` | `stat4` | 68 | var (Cargo feature; varsayılan kapalı) | `sqlite_stat4` örnekleme (`analyze.c`), yükleme (`loadStat4`/`initAvgEq`), probe çıkarımı (`vdbemem.c`) ve `whereKeyStats`/range/skip-scan/eq/IN kestirimcileri (`where.c` + `SQLITE_BLDF2_2NDPASS`); 13/13 doğrudan STAT4 süiti (`analyze3/5/6/8/9/D/E/F/G`, `skipscan5/6`, `tkt-cbd054fa6b`, `whereJ`) 548/548 PASS ve C `-DSQLITE_ENABLE_STAT4` ile bayt-bayt eşit (`d0fcfad8`, `520354e5`) |
| `UPDATE_DELETE_LIMIT` | `update-delete-limit` | 14 | var (Cargo feature; varsayılan kapalı) | `UPDATE/DELETE … ORDER BY … LIMIT` (`SQLITE_UDL_CAPABLE_PARSER`, `wherelimit`/`wherelimit2`/`wherelfault` 338/338 PASS, `99b64993`) |
| `ORDERED_SET_AGGREGATES` | `ordered-set-aggregates` | 2 | var (Cargo feature; varsayılan kapalı) | `WITHIN GROUP (ORDER BY ...)` (`parse.y`, `percentile`/`median`/`percentile_cont`/`percentile_disc`; `percentile.test` 215/215 PASS, `0feb7121`) |
| `NULL_TRIM` | `null-trim` | 9 | var (Cargo feature; varsayılan kapalı) | Kayıt sonundaki NULL'ların kırpılması (`insert.c:2801`, `vdbe.c:3707`; C `-DSQLITE_ENABLE_NULL_TRIM` ile disk baytları birebir eşit, `2612812b`) |
| `SORTER_REFERENCES` | `sorter-references` | 16 | var (Cargo feature; varsayılan kapalı) | Sıralayıcıda büyük sütunlar yerine ertelenmiş rowid/PK referansı (`build.c:1696`, `select.c:1318`, trunk `07c55dd` & `ff62274`, CLI `-sorterref SIZE`; `sorterref.test` 8/8 PASS, `ac3a48b3`) |
| `CURSOR_HINTS` | `cursor-hints` | 16 | var (Cargo feature; varsayılan kapalı) | `OP_CursorHint` + `P4_EXPR` (`wherecode.c:1052`, `vdbeaux.c:1895`; `cursorhint`/`cursorhint2` 37/37 PASS, `1251ee02`) |
| `COSTMULT` | `costmult` | 4 | var (Cargo feature; varsayılan kapalı) | `sqlite_stat1` `costmult=N` tablo maliyet çarpanı (`analyze.c:1571`, `where.c:3305`, `b31f23ad`) |
| `QPSG` | `qpsg` | 1 | var (Cargo feature; varsayılan kapalı) | Sorgu planlayıcı kararlılık garantisi yeni bağlantılarda varsayılan açık (`main.c:3584`, `b31f23ad`) |
| `COLUMN_USED_MASK` | `column-used-mask` | 6 | var (Cargo feature; varsayılan kapalı) | `OP_ColumnsUsed` ve `VdbeCursor.mask_used` (`expr.c:3730`, `where.c:7530, 7598`, `vdbe.c:4939`, `b31f23ad`) |
| `HIDDEN_COLUMNS` | `hidden-columns` | 5 | var (Cargo feature; varsayılan kapalı) | `__hidden__` sütunları (`hidden.test` 28/28 PASS, `59e2ae8d`) |
| `OFFSET_SQL_FUNC` | `offset-sql-func` | 6 | var (Cargo feature; varsayılan kapalı) | `sqlite_offset(X)` (`func6.test` 11/11, `offset1.test` 27/27 PASS, `76188b55`) |
| `UNKNOWN_SQL_FUNCTION` | `unknown-sql-function` | 8 | var (Cargo feature; varsayılan kapalı) | `EXPLAIN` sırasında tanımsız fonksiyonlara `unknown(-1)` bağlama (`cf028b1e`) |
| `SANDBOX_FUNCTION` | `sandbox-function` | 1 | var (Cargo feature; varsayılan kapalı) | `exprSandbox` (`expr.c:1259`, `d277650`, `sandbox1.sql` 12/0, `b51af0ba`) |
| `NORMALIZE` | `normalize` | 14 | var (Cargo feature; varsayılan kapalı) | `sqlite3_normalized_sql` + CLI `.trace --normalized` (`normalize.test` 69/69 PASS, `5ab2c597`) |
| `MATH_FUNCTIONS` | `math-functions` | 5 | var (Cargo feature; `default` kapalı, `cli-ref` açık) | `ceil`…`pi` (func.c:3587): kapalıyken `BUILTIN_FUNCS` girdileri `sqliters-codegen/src/builtin_gate.rs` ile elenir (bağlama, `pragma_function_list`, `no such function`). `PRAGMA compile_options`'ta `ENABLE_MATH_FUNCTIONS` yalnız açıkken |
| `PERCENTILE` | `percentile` | 4 | var (Cargo feature; varsayılan kapalı, CLI/tclsuite `ext-percentile` açık) | `ENABLE_PERCENTILE` (`ctime.c:310`), yerleşik `percentile`/`median`/`percentile_cont`/`percentile_disc` (`f53e5068`, `percentile.test` 127/127 PASS) |
| `COLUMN_METADATA` | `column-metadata` | 13 | var (Cargo feature; varsayılan kapalı) | `COLNAME_N=5`, `sqlite3_column_{database,table,origin}_name[16]`, sanal tablo `sqlite3_table_column_metadata`, CLI `.stats stmt` (`colmeta`/`capi2`/`capi3`/`capi3c`/`thread004` 809/809 PASS, `c4772296`) |
| `EXPLAIN_COMMENTS` | `explain-comments` | 18 | var (Cargo feature + `set_explain_comments_option`; varsayılan kapalı, testfixture açık) | Seyrek `op_comments` yan tablosu (`b347ce47`), `OPCODE_SYNOPSIS`, `displayComment` (`vdbeaux.c:1762`), `EXPLAIN` ve `bytecode()` `comment` sütunu (`a5b29674`; `explain_tests` 5/5, `memsubsys1` 23/23 PASS) |
| `STMT_SCANSTATUS` | `stmt-scanstatus` | 32 | var (Cargo feature; varsayılan kapalı) | `sqlite3_stmt_scanstatus[_v2|_reset]`, `DBCONFIG_STMT_SCANSTATUS`, `bytecode()` `nexec`/`ncycle`, CLI `.scanstats on|est` (`scanstatus` 62/62, `scanstatus2` 23/23 PASS, `02962ae0`) |
| `TUNING` | `tuning` | 3 | var (Cargo feature; varsayılan kapalı) | `sqlite3Tuning[28]` (27/27 `Tuning(D,ID)` noktası), `SQLITE_TESTCTRL_TUNE`, CLI `.testctrl tune` (`35f43079`) |

### 2.2 Sanal tablolar ve uzantılar

| C seçeneği / modül | Cargo | C blok | Durum | Not |
|---|---|---|---|---|
| `FTS5` (`ext/fts5`) | `fts5` | 6 | var (Cargo feature; `default` kapalı, `cli-ref` açık) | yazma/okuma yolu portları (H5/H7). Kapalıyken `fts5`/`fts5vocab` modülleri ve `fts5`, `fts5_source_id`, `fts5_locale`, `fts5_insttoken`, `fts5_get_locale`, `highlight`, `bm25` (`snippet` FTS3 açıksa yine) kaydedilmez (`sqlite3BuiltinExtensions`, main.c:50) |
| `RTREE` (`ext/rtree`) | `rtree` | 8 | var (Cargo feature; `default` kapalı, `cli-ref` açık) | H4 portu. Kapalıyken `rtree`/`rtree_i32` modülleri ve `rtreenode`/`rtreedepth`/`rtreecheck` kaydedilmez |
| `GEOPOLY` (`ext/rtree/geopoly.c`) | `geopoly` | 5 | var (Cargo feature `geopoly` = kod + varsayılan açık seçenek, `rtree` ister; `default` ve `cli-ref` kapalı; Tcl ikilileri yalnız kod özelliğini `geopoly-code` ile derler, seçeneği çalışma anında açar) | `geopoly_*` işlevleri, `geopoly` modülü, `geopoly_group_bbox`; `compile_options` ENABLE_GEOPOLY |
| `FTS3`, `FTS4` (+`FTS3_PARENTHESIS`, `FTS3_TOKENIZER`; `fts3tokenize`, `fts4aux`) | `fts3`, `fts4`, `fts3-parenthesis`, `fts3-tokenizer` | 31 | var (Cargo feature; `default` ve `cli-ref` kapalı) | ext/fts3 portu (`sqliters-ext/src/fts3`): modül, segment yazıcı/okuyucu, ifade çözümleyici, matchinfo/snippet/offsets/optimize, fts3tokenize, fts4aux, ertelenmiş token'lar. `sqliters-types` özellikleri `PRAGMA compile_options`'a `ENABLE_FTS3`, `ENABLE_FTS3_PARENTHESIS`, `ENABLE_FTS3_TOKENIZER`, `ENABLE_FTS4` olarak yazar; modüller ve fonksiyonlar yalnız açıkken kaydedilir. Test ikilileri (tclsuite) testfixture gibi FTS3+FTS4 ile başlar (çalışma anında, `dbpage-vtab` gibi; böylece `cargo test --workspace` özellik birleşmesi kütüphaneyi değiştirmez). CLI: `cargo build -p sqliters-cli --features fts3,fts4` |
| `SESSION` (`ext/session`) | `session` | 6 | kısmi (Cargo feature; `default` ve `cli-ref` kapalı) | `sqliters-core/src/session/`: değişiklik kümesi yineleyicisi (`sqlite3changeset_start/next/op/pk/old/new`), `sqlite3changeset_invert[_strm]`. Kayıt (session nesnesi, changeset/patchset üretimi), apply, changegroup, concat, rebaser henüz yok. `PRAGMA compile_options`'a `ENABLE_SESSION`; test ikilileri açık başlar (`ifcapable session`) |
| `PREUPDATE_HOOK` | `preupdate-hook` | 35 | var (Cargo feature; `default` ve `cli-ref` kapalı) | vdbe.c OP_Insert/OP_Delete, `sqlite3VdbePreUpdateHook`, `sqlite3_preupdate_hook/old/new/count/depth/blobwrite`, incrblob yazması (vdbeblob.c). Kod üretimi açıkken C'nin `#ifdef` bloklarını izler: `OP_Delete` ISNOOP/ISUPDATE (insert.c REPLACE, update.c), `codeWithoutRowidPreupdate`, WITHOUT ROWID çakışma atlamasının kapanması, xfer'de `OP_RowData`, delete.c ve analyze.c'de satır satır silme, `sqlite_stat1` P4. `ENABLE_PREUPDATE_HOOK` `PRAGMA compile_options`'ta yalnız açıkken; test ikilileri açık başlar. Tcl: `db preupdate hook/old/new/count/depth`, `sqlite3_bind_value_from_preupdate` |
| `RBU` (`ext/rbu`) | `rbu` | 3 | var (Cargo feature `rbu` / `rbu-code`; varsayılan kapalı) | `sqlite3rbu.c` (`sqliters-vfs/src/rbu_vfs.rs` + `sqliters-core/src/rbu/`), `test_rbu.c` (`rbu_cmds.rs`) ve bağımsız `rbu` CLI aracı (`bin/rbu.rs`); **43/43 etkin `ext/rbu/*.test` süiti = 38.358/38.358 PASS** (`780affac`, `766b2411`, `ac2597a5`) |
| `ICU`, `ICU_COLLATIONS` (`ext/icu`) | `icu` | 12 | kapsam dışı (`K-4`, 2026-12-26) | Kullanıcı kararı (`K-4`): harici C/C++ `libicu` FFI bağımlılığı alınmaz (`0` harici bağımlılık ve `#![forbid(unsafe_code)]` korunur; C referansta da `icu.test` `0/0`). Saf `std` tabanlı Unicode büyük/küçük harf, `LIKE` ve yerel harmanlama adaptörü Faz 8'de varsayılan kapalı `x-unicode` (`G-07`) altında sunulur |
| `DBSTAT_VTAB` | `dbstat-vtab` | 3 | var (Cargo feature; `default` kapalı, `cli-ref` açık) | statNext/statDecodePage portu. Test ikilileri `SQLITE_TEST` gereği açık başlar (dbstat.c:25) |
| `DBPAGE_VTAB` | `dbpage-vtab` | 3 | var (Cargo feature; CLI açık) | `sqlite_dbpage`; `.recover` (ext/recover, `misc_ext/recover.rs`) bunu ister |
| `STMTVTAB` (`sqlite_stmt`) | `stmtvtab` | 4 | var (Cargo feature + `set_stmtvtab_option`; varsayılan kapalı, testfixture açık) | `ENABLE_STMTVTAB` (`ctime.c:346`), `stmtvtab1.test` 7/7 PASS (`f53e5068`) |
| `BYTECODE_VTAB` (`bytecode`, `tables_used`) | `bytecode-vtab` | 7 | var (Cargo feature + `set_bytecode_vtab_option`; varsayılan kapalı, testfixture açık) | `vdbevtab.c` portu (`673fc259`; `fkey08/09.sql`, `misc004/005.sql` 0 hata) |
| `CARRAY` (`src/carray.c`) | `carray` | 5 | var (Cargo feature `carray` = kod + varsayılan açık seçenek; `default` ve `cli-ref` kapalı; Tcl ikilileri `carray-code` ile derler, seçeneği çalışma anında açar) | eponim `carray` modülü, `"carray-bind"` ve `"carray"` işaretçileri, `Statement::bind_pointer`; Tcl: `sqlite3_carray_bind`, `bind_carray_intptr`, `*array_addr`, `inttoptr()` |
| `ext/vec1` (vektör arama) | `vec1` | – | var (Cargo feature; varsayılan kapalı) | `ext/vec1/vec1.c` v0.8 skaler portu (`sqliters-core/src/vec1/`); `vec1` & `vec1cat` modülleri, `vec1_train` (IVF/PQ/OPQ/BQ), **55/55 `vec1*.test` süiti = 14.036/14.036 PASS** (`acdad5b3`, `a0abaedb`) |
| `MEMSTATVTAB` | `memstatvtab` | 1 | var (Cargo feature; varsayılan kapalı) | `ext/misc/memstat.c` `sqlite_memstat`/`memstat` eponim sanal tablosu (`ee1e1a08`) |

#### `ext/misc` ve `ext/recover` uzantıları (Y-30)

C'de bunlar kütüphanenin (`sqlite3.c`) parçası değildir; kabuk (`shell.c.in` INCLUDE listesi, `open_db()`) ve testfixture (`load_static_extension`) kaydeder. Port'ta her biri C dosyasının adıyla bir `ext-<ad>` feature'ıdır; `sqliters-core` (`misc_ext/`) ve `sqliters-ext` modülleri yalnız açıkken derlenir, `sqliters` kökü feature'ı iletir. Varsayılan kütüphane (`cargo build -p sqliters`) hiçbirini içermez. Kabuk ve test ikilileri açar:

| Feature | C dosyası | CLI (`shell.c.in`) | tclsuite (testfixture) |
|---|---|---|---|
| `ext-sha` | `shathree.c`, `sha1.c` | açık | açık |
| `ext-stmtrand`, `ext-diskused`, `ext-decimal`, `ext-ieee754`, `ext-regexp`, `ext-basexx` (`base64.c`, `base85.c`), `ext-tryeval`, `ext-fileio`, `ext-series` (`series.c`, `GenerateSeriesModule`), `ext-appendvfs` (`appendvfs.c`, `AppendVfs` kabuğu: `sqliters_vfs::appendvfs`) | aynı adlı dosya | açık | açık |
| `ext-optname`, `ext-intck` (`ext/intck`), `ext-dbdata`, `ext-recover` (`ext/recover`), `ext-fossildelta` | `optname.c`, `sqlite3_intck.c`, `dbdata.c`, `sqlite3recover.c`, `fossildelta.c` | açık (`.recover` `dbpage-vtab` ister; `.load ./fossildelta`, `fossildelta.clitest` 13/13 PASS) | açık |
| `ext-unionvtab`, `ext-amatch`, `ext-nextchar`, `ext-spellfix`, `ext-remember`, `ext-totype`, `ext-csv`, `ext-closure`, `ext-explain`, `ext-fuzzer`, `ext-prefixes` | aynı adlı dosya | kapalı (kabukta yok) | açık |

`uint` (kabuk harmanı) kabuğun kendisindedir. `json_each/json_tree` ve `carray` `ext/misc` değildir (çekirdek). C'nin derlemesinde `generate_series` kabuk dışında yalnız testfixture'dadır; kütüphane kullanıcısı `ext-series` açmadan `GenerateSeriesModule`'ü göremez.

### 2.3 Depolama, VFS ve eşzamanlılık

| C seçeneği | Cargo | C blok | Durum | Not |
|---|---|---|---|---|
| `SNAPSHOT` | `snapshot` | 23 | var (Cargo feature; varsayılan kapalı) | `sqlite3_snapshot_{get,open,cmp,recover,free}` + trunk `e485cae` (`snapshot`, `snapshot2/3/4/up/fault` 554/554 PASS, `eeb2ac12`) |
| `UNLOCK_NOTIFY` | `unlock-notify` | 15 | var (Cargo feature; varsayılan kapalı) | `notify.c` `sqlite3_unlock_notify` + paylaşımlı önbellek engelleme/kilit açma kancaları (`notify1/2/3` 324/324 PASS, `5b6b7de2`) |
| `SETLK_TIMEOUT` | `setlk-timeout` | 57 | var (Cargo feature; varsayılan kapalı) | `SQLITE_ENABLE_SETLK_TIMEOUT=1`, `SQLITE_FCNTL_LOCK_TIMEOUT`/`BLOCK_ON_CONNECT`, POSIX `F_SETLKW`/ms-zaman aşımlı `F_SETLK` (`SQLITE_BUSY_TIMEOUT`), `UnixShmNode` yuva-başına mutex'ler, `sqlite3_setlk_timeout` + CLI `.filectrl lock_timeout` (`walsetlk`/`2`/`3`/`recover`/`snapshot`/`walroshm` 6/6 = 109/109 PASS, `f301acef`) |
| `LOCKING_STYLE` | `locking-style` | 42 | yok | macOS/AFP kilit stilleri |
| `8_3_NAMES` | `8-3-names` | 11 | var (Cargo feature; varsayılan kapalı) | `ENABLE_8_3_NAMES=1`, `.nal`/`.wal`/`.shm`/super-journal 8.3 sonek dönüşümü (`8_3_names.test` 19/19 PASS, `c74c1265`) |
| `ATOMIC_WRITE`, `BATCH_ATOMIC_WRITE` | `atomic-write`, `batch-atomic-write` | 21 | var (Cargo feature; varsayılan kapalı) | Tek sayfa atomik yazma ve F2FS toplu atomik yazma (`BEGIN/COMMIT/ROLLBACK_ATOMIC_WRITE` + trunk `1a4affa`; `atomic3.test` 9/9 PASS, `3b25319b`) |
| `MEMORY_MANAGEMENT` | `memory-management` | 13 | var (Cargo feature; varsayılan kapalı) | `sqlite3_release_memory` + `pcache` LRU boşaltma + trunk `4460306` (`softheap1` 7/7, `memdb` 333/333 PASS, `c74c1265`) |
| `OVERSIZE_CELL_CHECK` | `oversize-cell-check` | 2 | var (Cargo feature; varsayılan kapalı) | Yeni bağlantılarda `cell_size_check` varsayılan açık (`main.c:3578`, `143575b3`) |
| `URI_00_ERROR` | `uri-00-error` | 2 | var (Cargo feature; varsayılan kapalı) | URI `%00` hata kontrolü (`main.c:3250`, `uri` 104/104, `uri2` 21/21 PASS, `143575b3`) |
| `MULTIPLEX` (test VFS) | `multiplex` | – | var (Cargo feature; varsayılan kapalı) | `test_multiplex.c` VFS sarmalayıcısı (`sqliters-vfs/src/multiplex.rs`), CLI `-multiplex` (`multiplex2` 8/8, `multiplex4` 14/14 PASS, `66bec8f8`) |
| `VFSTRACE` | `vfstrace` | – | var (Cargo feature; varsayılan kapalı) | `ext/misc/vfstrace.c` VFS izleme sarmalayıcısı (`sqliters-vfs/src/vfstrace.rs`), `PRAGMA vfstrace`, CLI `-vfstrace` (`66bec8f8`) |
| `os_kv.c` (kvvfs, `SQLITE_OS_KV_OPTIONAL`) | `kvvfs` | – | var (Cargo feature; varsayılan kapalı) | `os_kv.c:1-1151` + `:localStorage:`/`:sessionStorage:` + CLI `-vfs kvvfs` + trunk `033e67e` & `9621574` (`ece6e406`; canlı C `-DSQLITE_OS_KV_OPTIONAL` ile çift yönlü %100 eşit) |
| `FILESTAT`, `WALSTAT` | `filestat`, `walstat` | 13 | var (Cargo feature; varsayılan kapalı) | `sqlite_filestat(?schema?)` (`os_unix.c:4533`) ve `sqlite_walstat(?schema?)` (`wal.c:4425`) JSON tanı fonksiyonları (`66bec8f8`) |
| `SORTER_MMAP` | `sorter-mmap` | 1 | var (Cargo feature; varsayılan kapalı) | Sıralayıcı mmap sınırı varsayılan `0x7fffffff` (`main.c:3514`, `143575b3`) |
| `CORRUPT_PGNO` | `corrupt-pgno` | 2 | var (Cargo feature; varsayılan kapalı) | `"database corruption page %d of %s"` tanı kaydı (`main.c:4075`, `143575b3`) |

### 2.4 Bellek, tanı ve hata ayıklama

| C seçeneği | Cargo | C blok | Durum | Not |
|---|---|---|---|---|
| `DEBUG` | `debug` | – | var (Cargo feature + `set_debug_option`; varsayılan kapalı, testfixture açık) | `OP_Explain`, `OP_Abortable`, `OP_ReleaseReg`, `OP_Noop` yorumları (`DEBUG` `EXPLAIN_COMMENTS`'i açar), `OPFLAG_NOCHNG_MAGIC`, `PRAGMA vdbe_trace`/`parser_trace` ve `SQLITE_DBCONFIG_VDBE_TRACE` (`e0551acf`) |
| `API_ARMOR` | `api-armor` | 139 | var (Cargo feature; varsayılan kapalı) | `ENABLE_API_ARMOR`, kamu API MISUSE sınır zırhı + trunk `ef1ce9f` (`388f5100`) |
| `EXPENSIVE_ASSERT`, `TREETRACE`, `WHERETRACE` | `expensive-assert`, `treetrace`, `wheretrace` | 10 | var (Cargo feature; varsayılan kapalı) | `ENABLE_EXPENSIVE_ASSERT` + WAL tutarlılık doğrulamaları (`f53e5068`); `treeview.c` (`sqliters-codegen/src/treeview.rs`), `SELECTTRACE`/`WHERETRACE`, CLI `.treetrace`/`.wheretrace`/`.testctrl treetrace|wheretrace` (`e0551acf`) |
| `IOTRACE`, `SQLLOG` | `iotrace`, `sqllog` | 15 | var (Cargo feature; varsayılan kapalı) | Pager `PGIN`/`PGOUT` + CLI `-iotrace FILE`; `test_sqllog.c` `SQLITE_CONFIG_SQLLOG` (`sqllog.test` 7/7 PASS, `388f5100`) |
| `MEMSYS3`, `MEMSYS5` | `memsys3`, `memsys5` | 13 | var (`2f47de47`, Cargo feature; varsayılan kapalı) | Kullanıcı kararı (`K-2` Seçenek A): `ENABLE_MEMSYS3`/`ENABLE_MEMSYS5` + `#![forbid(unsafe_code)]` altında R+ `MemBudget::config_heap`/`init_heap` (`main.c:597`, `mem5.c:480`, hayalet bayt `0`); **`mem5.test` 4/4 PASS (= C)** |
| `LOAD_EXTENSION` | `load-extension` | 28 | kapsam sınırı onaylı (`K-3`, 2026-12-26) | Kullanıcı kararı (`K-3` Seçenek A): çekirdek `%100 #![forbid(unsafe_code)]` kalır; dış C `.so`/`.dll` (`dlopen` + C ABI tablosu) kalıcı kapsam dışıdır. Süreç içi güvenli Rust `auto_extension`, yerleşik `load_extension`/`.load` ve Faz 8 statik `ExtensionRegistry` (`K10-1`) desteklenir (`loadext2.test` 22/22 = C) |
| `MODULE_COMMENTS`, `MULTITHREADED_CHECKS`, `INTERNAL_FUNCTIONS`, `ORDEREDSETFUNC` | `module-comments`, `multithreaded-checks`, `internal-functions`, `orderedsetfunc` | 4 | var (Cargo feature; varsayılan kapalı) | `VdbeModuleComment` no-op yorumları (`vdbe.h:351`), iş parçacığı denetimi (`sqliteInt.h:5011`), yeni bağlantılarda `SQLITE_InternalFunc` (`main.c:3732`) ve `ordered-set-aggregates` takma adı (`f53e5068`) |
| `ZIPVFS`, `CEROD` | – | 9 | kapsam dışı | Hwaci'nin kapalı kaynaklı ürünleri |

## 3. OMIT seçenekleri (varsayılan açık feature'lar)

61 taşınabilir `SQLITE_OMIT_*` seçeneğinin tamamı `std-features` demeti altında **varsayılan açık Cargo feature'ı** olarak tanımlanmıştır (`febad6b8`, `3dbd97a2`, birleştirme `660aeb7a`). `--no-default-features` ile kapatıldığında `OMIT_*` `compile_options` satırı üretilir ve ilgili derleme/yürütme kapıları C'nin `-DSQLITE_OMIT_X` derlemesiyle birebir aynı davranır (`tools/c-ref/check-profiles.sh`: `bare`, `cli-ref`, `full`, `minimal` 4/4 profil canlı `gcc` C derlemesine karşı `0` fark).

| C seçeneği (C blok) | Cargo |
|---|---|
| `VIRTUALTABLE` (121), `WINDOWFUNC` (80), `WAL` (71), `UTF16` (66), `AUTHORIZATION` (52), `SUBQUERY` (47), `AUTOVACUUM` (47), `SHARED_CACHE` (42), `TRIGGER` (39), `VIEW` (36), `DEPRECATED` (34), `FLOATING_POINT` (33), `GENERATED_COLUMNS` (28), `LOAD_EXTENSION` (27), `TRACE` (25), `EXPLAIN` (23), `INCRBLOB` (20), `FOREIGN_KEY` (17), `CTE` (15), `PROGRESS_CALLBACK` (14), `PAGER_PRAGMAS` (12), `DISKIO` (12), `DESERIALIZE` (12), `AUTOINCREMENT` (11), `CAST` (10), `ALTERTABLE` (10), `UPSERT` (9), `DECLTYPE` (8), `COMPILEOPTION_DIAGS` (8), `INTEGRITY_CHECK` (7), `DATETIME_FUNCS` (7), `BLOB_LITERAL` (7), `LOCALTIME` (6), `JSON` (6), `COMPLETE` (6), `CHECK` (6), `AUTOMATIC_INDEX` (6), `ANALYZE` (6), `VACUUM` (5), `GET_TABLE` (5), `COMPOUND_SELECT` (5), `ATTACH` (5), `OR_OPTIMIZATION` (4), `MEMORYDB` (4), `LIKE_OPTIMIZATION` (4), `HEX_INTEGER` (4), `XFER_OPT` (3), `TEMPDB` (3), `REINDEX` (3), `RANDOMNESS` (3), `PRAGMA` (3), `TRUNCATE_OPTIMIZATION` (2), `TCL_VARIABLE` (2), `SCHEMA_VERSION_PRAGMAS` (2), `SCHEMA_PRAGMAS` (2), `QUICKBALANCE` (2), `FLAG_PRAGMAS` (2), `BETWEEN_OPTIMIZATION` (2), `AUTORESET` (2), `INTROSPECTION_PRAGMAS` (1), `CASE_SENSITIVE_LIKE_PRAGMA` (1) | adın küçük harf-tire hali: `virtual-table`, `window-func`, `wal`, `utf16`, `authorization`, … |

C'ye özgü ve Rust'ta karşılığı olmayan OMIT'ler: `WSD`, `SEH`, `AUTOINIT`, `LOOKASIDE`/`TWOSIZE_LOOKASIDE`, `SHUTDOWN_DIRECTORIES`, `AUXILIARY_SAFETY_CHECKS`. Kullanıcı kararı (`K-2`, 2026-12-26): C'nin ham `void*` `LOOKASIDE` havuzu ve ham `sqlite3_mutex_methods` değişim tablosu güvenli Rust'ta taklit edilmez ve hayalet sayaç tutulmaz (`-DSQLITE_OMIT_LOOKASIDE` eşdeğeri; `lookaside`, `ptrchng`, `mutex1`, `mutex2` kalıcı `c-alt-katman` sapma kaydındadır).

## 4. CLI'ya gömülü uzantılar (`shell.c.in` INCLUDE listesi)

Bu uzantılar `sqliters-cli` (ve gerekirse `sqliters-ext`) içinde ayrı feature'larla gelir. CLI'nın varsayılan profili C kabuğunun içerdiklerinin tamamıdır.

| Uzantı | Durum | Uzantı | Durum |
|---|---|---|---|
| `qrf` (çıktı biçimleme) | var | `shathree`, `sha1` | var |
| `uint`, `decimal`, `ieee754`, `base64`, `base85` | var (doğrulanacak) | `regexp`, `series`, `fileio`, `completion` | var |
| `appendvfs` | var (`sqliters-vfs/appendvfs` = kök `ext-appendvfs`; CLI ve `tclsuite` açar: `-append`, `.open --append`, `file:...?vfs=apndvfs`; CLI dosyayı sonundaki işaretle tanır, deduceDatabaseType) | `zipfile`, `sqlar` (`.archive`) | var (saf `std` RFC 1951/1950 `deflate`/`zlib`, `ext-zipfile` + `ext-sqlar` + CLI `.archive`/`-A`/`-zip`; `zipfile*.test` ve `shell8.test` 30/30 PASS) |
| `expert` (`.expert`) | var (`ext-expert` + CLI `.expert`, `expert1.test` 131/131 PASS) | `intck` (`.intck`) | var |
| `stmtrand`, `diskused` | var | `vfstrace`, `memtrace`, `pcachetrace` | kısmi (`vfstrace` var: `66bec8f8`; `memtrace`/`pcachetrace` yok) |
| `recover`, `dbdata` (`.recover`) | var (`ext-recover`, `ext-dbdata`, CLI `.recover`; `recover*.test` 20/20 PASS) | `tryeval` (trunk'ta yeni) | var (`ext-tryeval`) |
| `optname`, `strdup`, `sqlite3_stdio` | C'ye özgü yardımcılar | | |

`ext/misc` altındaki diğer yüklenebilir uzantılar (`csv`, `uuid`, `spellfix`, `closure`, `amatch`, `fuzzer`, `unionvtab`, `cksumvfs`, `vtablog`, `zorder`, `totype`, `nextchar`, `rot13`, `wholenumber`, `prefixes`, `qpvtab`, `randomjson`, `remember`, `urifuncs`, `vfsstat`, `vfslog`, `tmstmpvfs`, `btreeinfo`, `memstat`, `mmapwarm`, `explain`, `eval`, `noop`, `anycollseq`, `compress`, `fossildelta`, `normalize`, `templatevtab`) testfixture'a gömülüdür ve testlerde kullanılır. Her biri `ext-<ad>` feature'ıdır (yukarıdaki Y-30 tablosu; henüz port edilmeyenler gelince aynı kuralla). Port sırasını, onları kullanan test dosyalarının sayısı belirler (Faz 4).

## 5. Araçlar

| C aracı | Durum |
|---|---|
| `sqlite3` CLI (`shell.c.in`) | var (**0 desteklenmeyen nokta komutu** — `dotcmd.rs` `fn unsupported` silindi `a45449b7`, `shell_exec` tek-yol `9ac71ace`; `d34-sql`: tüm CLI `.sql` betikleri `%100 ok`, `0` hata; `.auth`, `.vfsinfo`/`.vfslist`/`.vfsname`, `.archive`, `.recover`, `.expert`, `.filectrl`, `.scanstats`, `.testctrl tune|treetrace|wheretrace|fp_digits`, `dualrep()`, `.selftest`, `.open --deserialize --readonly`, `-vfstrace`, `-multiplex`, `-sorterref`, `-iotrace` tamamı C ile birebir) |
| `sqlite3_analyzer` | var (`crates/sqliters-cli/src/bin/sqlite3_analyzer.rs`, `3216df28`; C `sqlite3_analyzer` ile 0 satır fark) |
| `sqldiff` | var (`crates/sqliters-cli/src/bin/sqldiff.rs`, `5befa90f`; `sqldiff1.test` 22/22, `sessiondiff.test` 3/3 PASS) |
| `dbhash` | var (`crates/sqliters-cli/src/bin/dbhash.rs`, `3ffccae4`; C `dbhash` ile bayt-bayt aynı SHA-1) |
| `sqlite3_rsync` | var (`crates/sqliters-cli/src/bin/sqlite3_rsync.rs`, `d828f2b9`; `rsync1..6.test` 6/6 = 253/253 PASS) |
| `speedtest1` | performans ölçümü için C'de koşulur; Rust karşılığı Faz 7'de |
