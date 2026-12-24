# Upstream Hata, Şikâyet ve Özellik İstekleri Ön Raporu (`FU.3`)

Bu belge, `docs/YOL_HARITASI.md` → **Faz U (`FU.3`)** gereğince [hata-istek-listesi.md](hata-istek-listesi.md) envanterindeki tüm bulguların mühendislik analizini sunar ve kullanıcıyla madde madde yapılacak karar oturumu (**`FU.4`**) için önceliklendirilmiş gündemi belirler.

---

## 1. Yönetici Özeti ve `sqliters` Mimari Çerçevesi

- **C Eşliği Tabanı:** `sqliters`, referans C SQLite trunk **`9c488afe`** (2026-12-23) ile taşınabilir tüm özelliklerde (`ENABLE 57/65`, `OMIT 61/68`, `167` Cargo feature, `4/4` derleme profili `0` fark, `1554` Tcl dosyasında `0` gerçek alt test hatası, `31/31 *.sql` ve `6/6 *.clitest` PASS) tam eşliğe ulaşmıştır.
- **Bağlayıcı Mimari Sınır (`docs/OZELLIKLER.md` §1.4 Kural 5 & `docs/ILERI_SURUM.md`):**
  1. C SQLite'tan davranışça ayrılan **hiçbir** iyileştirme, hata düzeltmesi veya yeni özellik `default` veya C eşleşmeli profillerde (`bare`, `cli-ref`, `configure-cli`, `testfixture`, `full`) açık olamaz.
  2. C-dışı her yetenek yalnızca varsayılan kapalı **`x-<ad>`** Cargo feature'ı ve/veya açıkça etkinleştirilen çalışma anı API/`PRAGMA` bayrağı altında sunulur.
  3. Standart `.db`/`.wal` dosya biçimini değiştiren öneriler **P3 biçim türevi** kabul edilir ve C ile karşılıklı dosya açılışını bozacağı için ayrı açık kullanıcı onayı gerektirir.
  4. `#![forbid(unsafe_code)]` (`crates/sqliters-vfs/src/sys/` dışı 0 `unsafe`) ve sıfır harici crate (`yalnız std`) kuralları her `x-*` modülü için de geçerlidir.
- **Sınıf (a) Özeti (611 `[bugs:...]` Check-in'i):** `5752022..9c488afe` aralığındaki 611 C hata kaydının taşınabilir tüm alt sistemleri (549/549 kod check-in'i; 6 WASM/JS ve 56 test/araç kaydı hariç) `sqliters`'a port edilip doğrulanmıştır. Özellikle 44 bellek güvenliği/çökme kaydı (`anthropic-20261216` UAF/OOB/yığın-işaretçisi kümesi dahil) `#![forbid(unsafe_code)]` sayesinde yapısal olarak ortadan kalkmıştır. Bu nedenle `FU.4` karar görüşmesi yalnızca **Sınıf (b) (10 madde)**, **Sınıf (c) (9 madde)** ve **Sınıf (d) (9 madde)** — toplam **28 madde** — üzerinde yapılacaktır.

---

## 2. Sınıf (b) Değerlendirmesi — C'de Hâlâ Açık Hatalar ve Uç Durum Kusurları (`U-B01`–`U-B10`)

### `U-B01` — FTS5 `contentless_unindexed=1` + `UNINDEXED` sütunu yokken `RENAME` hatası ve `DROP`'un kullanıcı tablosunu silmesi
1. **Giderilip giderilmediği / giderilme yolu:** C birebir kuralı gereği `sqliters`'ta da C gibi davranır (`d35-6037a23b` doğrulandı). Giderilme yolu: `crates/sqliters-ext/src/fts5/storage.rs` içinde `sqlite3Fts5StorageRename` ve `sqlite3Fts5DropAll` karşılıklarında `b_contentless_unindexed` yerine gerçek `%_content` tablosu varlık koşuluna (`e_content != Fts5Content::None` veya `has_content_shadow_table()`) bakmak (~15 satır).
2. **Gereklilik:** **Yüksek (veri kaybı riski).** `ALTER TABLE ... RENAME TO` şaşırtıcı biçimde `SQL logic error` ile kırılır; daha ciddisi, `DROP TABLE ft` komutu kullanıcının önceden oluşturduğu ilgisiz `ft_content` tablosunu sessizce yok edebilir.
3. **Yapılabilirlik:** **Çok Düşük maliyet, Çok Düşük risk** (~15 satır değişiklik, izole FTS5 depolama katmanı).
4. **C uyumuna ve dosya biçimine etkisi:** Dosya biçimine **0 etki** (C SQLite oluşan dosyayı birebir okur/yazar). Varsayılan derlemede C test paketini bozmaz (mevcut hiçbir C testi bu hatayı beklemez); ancak C trunk düzeltene kadar varsayılan C birebirliği adına `x-fix-fts5-contentless` altında tutulabilir veya upstream düzeltmesi gelince varsayılan koda alınabilir.
5. **Öneri:** **Upstream SQLite ekibine somut reprosıyla hata raporu olarak bildir** + `sqliters`'ta varsayılan kapalı `x-fix-fts5-contentless` feature'ı (veya kullanıcı onaylarsa doğrudan düzeltme) olarak uygula.

### `U-B02` — Uygulama collation `xCmp` içinden aynı B-tree indeksine iç içe yazma (`U6`)
1. **Giderilip giderilmediği / giderilme yolu:** **`sqliters`'ta şimdiden giderildi (`a9bdf73`).** `crates/sqliters-core/src/vdbe_host.rs` (`index_search_conflict`) ve `DatabaseSet::index_searches`, etkin indeks aramasının üzerinde konumlandığı B-tree köküne iç içe `OP_OpenWrite`/`OP_Clear`/`OP_Destroy` girişimini tanımlı hata ile durdurur.
2. **Gereklilik:** **Kritik (veri/indeks bozulması ve DEBUG C'de `SIGABRT`).**
3. **Yapılabilirlik:** Tamamlanmış ve testli (ek maliyet **0**).
4. **C uyumuna ve dosya biçimine etkisi:** Dosya biçimine **0 etki**; C'de sonuç zaten tanımsız olduğundan (indeks bozulması / SIGABRT) hiçbir geçerli C testi etkilenmez.
5. **Öneri:** **Mevcut güvenli `sqliters` davranışını kalıcı olarak koru**; istenirse upstream SQLite'a bozulma raporu (`xc.tcl` / `u6.tcl`) ilet.

### `U-B03` — Sıralayıcı işçi iş parçacığından (`PRAGMA threads > 0`) `xCmp` içinden iç içe SQL (`U7`)
1. **Giderilip giderilmediği / giderilme yolu:** **`sqliters`'ta şimdiden giderildi (`a9bdf73`).** `find_worker_sort_collation` içindeki `ActiveConnStackGuard`, işçi iş parçacığından iç içe SQL çağrısını `SQLITE_MISUSE` ile durdurur; ana iş parçacığı payı C ile aynı çalışır.
2. **Gereklilik:** **Kritik (C `FULLMUTEX`'te deadlock, `NOMUTEX`'te veri yarışı).**
3. **Yapılabilirlik:** Tamamlanmış ve testli (ek maliyet **0**).
4. **C uyumuna ve dosya biçimine etkisi:** Dosya biçimine **0 etki**; C'de deadlock/yarış olan tanımsız durum güvenli hataya çevrilmiştir.
5. **Öneri:** **Mevcut güvenli `sqliters` davranışını kalıcı olarak koru.**

### `U-B04` — Çalışan `sqlite3_stmt`'ı kendi geri çağrısından yeniden adımlama (`U5`) ve `preupdate` kancasından iç içe DML (`U1`)
1. **Giderilip giderilmediği / giderilme yolu:** **`sqliters`'ta şimdiden giderildi (`253ae86c`).** `ConnectionShared` ve `StatementLifecycle` aktif deyimin yeniden adımlanmasını ve `preupdate` içinden iç içe DML'i `SQLITE_MISUSE` ile engeller.
2. **Gereklilik:** **Yüksek (C'de VM durumu bozulması / `SIGABRT`).**
3. **Yapılabilirlik:** Tamamlanmış ve testli (ek maliyet **0**).
4. **C uyumuna ve dosya biçimine etkisi:** Dosya biçimine **0 etki**; tüm `hook*`, `preupdate*`, `session*` testleri C ile eşit.
5. **Öneri:** **Mevcut güvenli `sqliters` davranışını kalıcı olarak koru.**

### `U-B05` — `STRICT` tabloda `GENERATED VIRTUAL` ile `STORED` arasında JSON alt-tür (`subtype`) tutarsızlığı
1. **Giderilip giderilmediği / giderilme yolu:** Henüz C ile aynı (sızıntı korunuyor). Giderilme yolu: `crates/sqliters-codegen/src/expr.rs` içinde `VIRTUAL` üretilmiş sütun okunurken `STORED` sütun gibi `OP_Affinity` / alt-tür temizleme (`OP_Cast` / `subtype=0`) adımı uygulamak (~20 satır).
2. **Gereklilik:** **Orta.** Aynı ifadenin `VIRTUAL` ve `STORED` sürümlerinin `json_array(col)` çıktısında farklı sonuç vermesi şaşırtıcı bir anlamsal tutarsızlıktır.
3. **Yapılabilirlik:** **Düşük maliyet, Düşük risk** (`expr.rs`'te tek karar noktası).
4. **C uyumuna ve dosya biçimine etkisi:** Dosya biçimine **0 etki** (`VIRTUAL` sütun diske yazılmaz). Varsayılan derlemede C testlerini etkileyebileceğinden (JSON/gencol subtype testleri) yalnız `x-` feature altında değiştirilmelidir.
5. **Öneri:** **Upstream SQLite forumuna tutarsızlık olarak bildir**; `sqliters`'ta yalnızca upstream düzeltirse varsayılana al, aksi hâlde düşük öncelikli `x-strict-generated-no-subtype` olarak tut.

### `U-B06` — `PRIMARY KEY` sütunlarının (non-`INTEGER PRIMARY KEY`, non-`WITHOUT ROWID`) `NULL` kabul etmesi
1. **Giderilip giderilmediği / giderilme yolu:** C ile aynı. Giderilme yolu: `crates/sqliters-codegen/src/build_tab.rs` (`sqlite3AddPrimaryKey`) içinde `x-pk-not-null` açıkken her `PRIMARY KEY` sütununa `NOT NULL` bayrağını otomatik eklemek (~10 satır).
2. **Gereklilik:** **Yüksek (en yaygın SQL standardı sapmalarından biri).** `INT PRIMARY KEY` yazan geliştiricilerin `INTEGER PRIMARY KEY` ile karıştırıp `NULL` birincil anahtarlar üretmesi üretim hatalarına yol açar.
3. **Yapılabilirlik:** **Çok Düşük maliyet, Düşük risk.**
4. **C uyumuna ve dosya biçimine etkisi:** Dosya biçimine **0 etki** (üretilen tablolar C SQLite tarafından tamamen okunup yazılır; şemaya `NOT NULL` eklenmese bile çalışma zamanı denetimi mevcut şemayla uyumludur). Varsayılan derlemede C testlerini kıracağı için **kesinlikle varsayılan kapalı** olmalıdır.
5. **Öneri:** **Faz 8'de varsayılan kapalı `x-pk-not-null` (veya `PRAGMA x_strict_pk = ON`) olarak uygula.**

### `U-B07` — JSON yinelenen anahtarlarda (`{"a":1,"a":2}`) `json_set` / `json_remove` tutarsızlığı
1. **Giderilip giderilmediği / giderilme yolu:** C ile aynı. Giderilme yolu: `crates/sqliters-types/src/json/` içinde isteğe bağlı `x-json-unique-keys` kipiyle `json_valid` reddi veya `json_set`/`json_remove`'un tüm eşleşen yinelenen anahtarları işlemesi (~80 satır).
2. **Gereklilik:** **Orta.** RFC 8259 yinelenen anahtarları önermez; güvenlik açısından JSON ayrıştırıcı tutarsızlıkları (HTTP/API doğrulama atlatmaları) risk doğurabilir.
3. **Yapılabilirlik:** **Düşük maliyet, Düşük risk** (`json/` modülü izole).
4. **C uyumuna ve dosya biçimine etkisi:** Dosya biçimine **0 etki** (yalnız JSON fonksiyon çıktısı). C'nin `json*.test` testleri yinelenen anahtar davranışını doğrudan sınadığı için varsayılan derlemede kapalı kalmalıdır.
5. **Öneri:** **Varsayılan kapalı `x-json-strict-keys` feature'ı veya `json_dedup()` yardımcı fonksiyonu olarak Faz 8'e al.**

### `U-B08` — `UNIQUE` sütunda toplu `UPDATE t SET a = a + 1` satır-bazlı çakışma hatası
1. **Giderilip giderilmediği / giderilme yolu:** C ile aynı. Giderilme yolu: `crates/sqliters-codegen/src/update.rs` içinde `UNIQUE` indeks güncellemelerini önce geçici belleğe/ephemeral tabloya tamponlayıp deyim sonunda doğrulayan iki aşamalı yol (~200–350 satır).
2. **Gereklilik:** **Orta–Yüksek.** Sıra numarası kaydırma (`UPDATE items SET pos = pos + 1`) SQL'de çok sık kullanılan ve SQLite kullanıcılarını şaşırtan bir kalıptır.
3. **Yapılabilirlik:** **Orta maliyet, Orta risk** (tetikleyiciler, `ON CONFLICT` kuralları, `RETURNING` ve bellek bütçesiyle dikkatli etkileşim gerekir).
4. **C uyumuna ve dosya biçimine etkisi:** Dosya biçimine **0 etki**. Ancak C test paketinde `UPDATE ... UNIQUE` satır-bazlı hatasını bekleyen testler olduğundan yalnız `x-deferred-unique` feature/pragma altında açılabilir.
5. **Öneri:** **Faz 8'de varsayılan kapalı `x-deferred-unique` (veya `PRAGMA x_deferred_unique = ON`) olarak değerlendir.**

### `U-B09` — Benzersiz olmayan üst sütuna verilen FK'nın DDL anında kabul edilip DML'de `foreign key mismatch` vermesi
1. **Giderilip giderilmediği / giderilme yolu:** C ile aynı. Giderilme yolu: `crates/sqliters-codegen/src/build_tab.rs` (`sqlite3EndTable`) içinde üst tablo mevcutsa ve `x-strict-fk-ddl` açıksa üst sütunlarda `UNIQUE`/`PK` indeks varlığını `CREATE TABLE` anında denetlemek (~40 satır).
2. **Gereklilik:** **Orta.** Hatalı şema göçlerinin üretimde ilk `INSERT` anında patlaması yerine migrasyon anında yakalanmasını sağlar.
3. **Yapılabilirlik:** **Düşük maliyet, Düşük risk** (döngüsel/ileri referans tablolar için yalnızca üst tablo zaten varsa denetim yapılır).
4. **C uyumuna ve dosya biçimine etkisi:** Dosya biçimine **0 etki**. C `fkey*.test` süitleri ileri referans ve kasıtlı `foreign key mismatch` testleri içerdiğinden yalnız varsayılan kapalı `x-strict-fk-ddl` altında sunulabilir.
5. **Öneri:** **Faz 8'de `x-strict-fk-ddl` (veya `x-strict-mode` şemsiye özelliği) içine al.**

### `U-B10` — `INSERT OR REPLACE`'in varsayılan `recursive_triggers=OFF` altında `DELETE` tetikleyicilerini atlaması
1. **Giderilip giderilmediği / giderilme yolu:** C ile aynı. Giderilme yolu: `crates/sqliters-codegen/src/insert.rs` içinde `ON CONFLICT REPLACE` silme adımında tetikleyici ateşleme koşulunu `recursive_triggers` yerine açık bir bayrağa bağlamak veya yeni bağlantılarda `recursive_triggers=ON` varsayılanı sunmak (~10 satır).
2. **Gereklilik:** **Orta.** Denetim (audit) ve önbellek geçersizleştirme tetikleyicilerinin sessizce atlanması zor bulunan veri tutarsızlıklarına yol açar.
3. **Yapılabilirlik:** **Çok Düşük maliyet, Düşük risk.**
4. **C uyumuna ve dosya biçimine etkisi:** Dosya biçimine **0 etki**. C'nin `trigger*.test` süitleri varsayılan `OFF` davranışını test ettiğinden yalnız bağlantı politikası / `x-` feature altında etkinleştirilebilir.
5. **Öneri:** **`U-C01` ve `U-D05` ile birlikte bağlantı politikası (`ConnectionOpenOptions` / `x-safe-defaults`) çatısında ele al.**

---

## 3. Sınıf (c) Değerlendirmesi — Kullanıcı Şikâyetleri (`U-C01`–`U-C09`)

### `U-C01` — `PRAGMA foreign_keys = OFF` varsayılanı ve kalıcı olmaması
1. **Giderilip giderilmediği / giderilme yolu:** Bugün `SQLITE_DEFAULT_FOREIGN_KEYS=1` derleme zamanı ortam değişkeniyle açılabiliyor (`limits.rs`). Rust API düzeyinde `ConnectionOpenOptions::foreign_keys(true)` veya varsayılan kapalı `x-safe-defaults` feature'ı ile tek satırda standartlaştırılabilir (`crates/sqliters-core/src/lib.rs`).
2. **Gereklilik:** **Çok Yüksek** (SQLite ekosistemindeki 1 numaralı şikâyet).
3. **Yapılabilirlik:** **Çok Düşük maliyet, Çok Düşük risk** (API/feature katmanı ~20 satır).
4. **C uyumuna ve dosya biçimine etkisi:** Dosya biçimine **0 etki** (API/feature yaklaşımı). Dosya başlığına yazmak C ile dosya uyumunu bozacağından (bkz. `U-D05`) bağlantı politikası yolu tercih edilmelidir.
5. **Öneri:** **Faz 8'de `ConnectionOpenOptions` (güvenli önayar profili) + `x-safe-defaults` Cargo feature'ı ile sun.**

### `U-C02` — `DEFERRED` okuma→yazma yükseltmesinde `SQLITE_BUSY` anında dönmesi (`busy_timeout` atlanması)
1. **Giderilip giderilmediği / giderilme yolu:** C ile aynı (`crates/sqliters-core/src/busy.rs:76`). Giderilme yolu: `BEGIN` deyiminin `DEFERRED` yerine `IMMEDIATE` olarak çalışmasını sağlayan bağlantı politikası (`PRAGMA x_default_tx = IMMEDIATE` / `ConnectionOpenOptions`) — `crates/sqliters-codegen/src/build.rs` `sqlite3BeginTransaction` (~15 satır).
2. **Gereklilik:** **Çok Yüksek** (çok iş parçacıklı web/backend uygulamalarında en yaygın `SQLITE_BUSY` kaynağı).
3. **Yapılabilirlik:** **Çok Düşük maliyet, Düşük risk** (salt-okunur işlemlerde `BEGIN DEFERRED` açıkça yazılabilir; yalnızca çıplak `BEGIN` etkilenir).
4. **C uyumuna ve dosya biçimine etkisi:** Dosya biçimine **0 etki**; C SQLite ile aynı veritabanını eşzamanlı paylaşabilir. Varsayılan C uyumu için varsayılan kapalı olmalıdır.
5. **Öneri:** **Faz 8'de `x-default-immediate` / `ConnectionOpenOptions::default_begin_immediate(true)` olarak uygula.**

### `U-C03` — Tek yazıcı kilidi (`WAL_WRITE_LOCK`) çekişmesi
1. **Giderilip giderilmediği / giderilme yolu:** `setlk-timeout` (`f301acef`) ile kuyruk bekleme verimliliği C düzeyine çıkarıldı; ancak çoklu eşzamanlı yazıcı yok. Gerçek giderme yolu **`U-D01` (`BEGIN CONCURRENT`)** iyimser eşzamanlılık motorudur (`sqliters-pager`/`sqliters-btree`/`sqliters-vfs`).
2. **Gereklilik:** **Yüksek** (yüksek yazma trafikli sunucu iş yükleri için).
3. **Yapılabilirlik:** **Yüksek maliyet, Yüksek risk** (sayfa düzeyi okuma/yazma kümesi takibi, commit anında çakışma tespiti, B-tree bölünme çakışmaları).
4. **C uyumuna ve dosya biçimine etkisi:** Standart WAL üzerinde yalnızca commit sırasını düzenleyerek dosya biçimi korunabilir (`begin-concurrent` modeli), ancak kurtarma ve kilitleme protokolü ciddi karmaşıklık getirir.
5. **Öneri:** **`U-D01` ile birlikte Faz 8 ileri mimari (`x-begin-concurrent`) adayı olarak kullanıcı kararına sun (Faz 7 performans ölçümünden sonra değerlendir).**

### `U-C04` — Uzun okuyucu varken WAL dosyasının sınırsız büyümesi (WAL starvation)
1. **Giderilip giderilmediği / giderilme yolu:** İki yol var: (a) **Düşük riskli yol:** bağlantı/okuma işlemi zaman aşımı (`x-reader-timeout` / `K10-2` Bounded Execution) ile belirli süreyi aşan okuyucuyu keserek checkpoint önünü açmak; (b) **Tam mimari yol:** `U-D01` `WAL2` çift-WAL dosyası (`-wal` ve `-wal2` arasında geçiş).
2. **Gereklilik:** **Yüksek** (uzun süren analitik sorgularla yazma iş yükünün bir arada çalıştığı sistemlerde kritik).
3. **Yapılabilirlik:** (a) **Düşük maliyet, Düşük risk**; (b) `WAL2` **Yüksek maliyet, Yüksek risk**.
4. **C uyumuna ve dosya biçimine etkisi:** (a) dosya biçimine **0 etki**; (b) `WAL2` dosya biçimini ve `-wal2` protokolünü değiştirir (standart C SQLite açamaz → **P3 biçim türevi**).
5. **Öneri:** Kısa vadede **(a) `x-reader-timeout` / `K10-2` Bounded Execution** uygula; `WAL2`'yi yalnızca `P3` biçim türevi olarak ayrı değerlendir.

### `U-C05` — Çift tırnaklı dizgi (`DQS`) varsayılanının yazım hatalarını gizlemesi
1. **Giderilip giderilmediği / giderilme yolu:** Derleme zamanı `SQLITE_DQS=0` env ve çalışma anı `SQLITE_DBCONFIG_DQS_DDL/DML` şimdiden mevcut (`crates/sqliters-types/src/limits.rs`, `crates/sqliters-core/src/lib.rs`). `x-safe-defaults` altında varsayılan `0` yapılabilir.
2. **Gereklilik:** **Yüksek** (C SQLite ekibi de `DQS=0`'ı resmi olarak öneriyor).
3. **Yapılabilirlik:** **Çok Düşük maliyet, Çok Düşük risk** (~5 satır).
4. **C uyumuna ve dosya biçimine etkisi:** Dosya biçimine **0 etki**.
5. **Öneri:** **`U-C01` ile birlikte `x-safe-defaults` profiline dahil et.**

### `U-C06` — Esnek tip sürprizleri ve `STRICT` tablolarda zengin tip eksikliği
1. **Giderilip giderilmediği / giderilme yolu:** `STRICT` tablolar tam portlu; ancak `PRAGMA x_strict_tables = ON` (tüm yeni tablolarda varsayılan `STRICT`) ve `DATETIME`/`DECIMAL`/`BOOLEAN`/`UUID` tip adları yok (`crates/sqliters-codegen/src/build_tab.rs`, `vdbe.c` `OP_TypeCheck`).
2. **Gereklilik:** **Yüksek.** Modern uygulama geliştiricilerinin en sık talep ettiği geliştirici ergonomisi.
3. **Yapılabilirlik:** Varsayılan `STRICT` pragma'sı **Düşük maliyet**; genişletilmiş `STRICT` tipleri (`U-D04`) **Orta maliyet**.
4. **C uyumuna ve dosya biçimine etkisi:** `PRAGMA x_strict_tables = ON` dosya biçimine **0 etki** (`CREATE TABLE ... STRICT` standart SQLite sözdizimidir). Yeni `STRICT` tip adları (`UUID`, `DECIMAL`, `BOOLEAN`) şema metnine girerse standart C SQLite o tabloyu `STRICT` altında açarken *"unknown datatype"* hatası verir (**C şema uyumunu kırar!**).
5. **Öneri:** `PRAGMA x_strict_tables = ON` / `x-default-strict` (**C ile %100 uyumlu**) Faz 8'de uygula; yeni `STRICT` tip adlarını (`U-D04`) C uyum etkisi yüzünden açık kullanıcı kararına bırak.

### `U-C07` — `ALTER TABLE` kısıtları (12 adımlı tablo yeniden kurma)
1. **Giderilip giderilmediği / giderilme yolu:** Bkz. **`U-D02`** (`x-rich-alter-table`).
2. **Gereklilik:** **Çok Yüksek** (şema göç araçları ve uygulama geliştiricileri için en büyük sürtünme noktası).
3. **Yapılabilirlik:** **Orta maliyet, Orta risk** (`sqliters-codegen/src/alter.rs` + iç `OP_SqlExec` ile güvenli transaksiyonel 12-adımlı otomasyon).
4. **C uyumuna ve dosya biçimine etkisi:** Dosya biçimine **0 etki**! Sonuçtaki tablo, indeks, tetikleyici ve görünümler standart SQLite şemasıdır; C SQLite dosyayı kusursuz okur/yazar.
5. **Öneri:** **Faz 8'de varsayılan kapalı `x-rich-alter-table` olarak uygula (yüksek değer, sıfır dosya biçimi riski).**

### `U-C08` — `FOREIGN KEY constraint failed` iletisinin hangi kısıtın/sütunun başarısız olduğunu belirtmemesi
1. **Giderilip giderilmediği / giderilme yolu:** Bkz. **`U-D03`** (`x-detailed-fk-errors`). `crates/sqliters-codegen/src/fkey.rs` içinde `OP_Halt` hata iletisine `"{child_table}.{cols} -> {parent_table}({parent_cols})"` (ve varsa `CONSTRAINT` adı) eklenir (~40 satır).
2. **Gereklilik:** **Çok Yüksek** (hata ayıklama süresini dramatik biçimde azaltır).
3. **Yapılabilirlik:** **Çok Düşük maliyet, Çok Düşük risk.**
4. **C uyumuna ve dosya biçimine etkisi:** Dosya biçimine **0 etki**. Yalnız hata metnini değiştirdiği için varsayılan derlemede kapalı kalmalı (`fkey*.test` tam metin eşleştirir).
5. **Öneri:** **Faz 8'de ilk uygulanan `x-*` özelliklerinden biri olsun (`x-detailed-fk-errors` + `PRAGMA x_detailed_errors = ON`).**

### `U-C09` — `PRAGMA integrity_check`'in yabancı anahtarları denetlememesi
1. **Giderilip giderilmediği / giderilme yolu:** `crates/sqliters-codegen/src/pragma.rs` içinde `PRAGMA x_full_integrity_check` veya `x-integrity-check-fk` altında `integrity_check` + `foreign_key_check` birleşik raporlaması (~30 satır).
2. **Gereklilik:** **Orta.**
3. **Yapılabilirlik:** **Çok Düşük maliyet, Çok Düşük risk.**
4. **C uyumuna ve dosya biçimine etkisi:** Dosya biçimine **0 etki**; varsayılan `PRAGMA integrity_check` çıktısı değişmez.
5. **Öneri:** **Düşük maliyetli; istenirse `x-safe-defaults` veya ayrı `PRAGMA` eklentisi olarak Faz 8'de sun.**

---

## 4. Sınıf (d) Değerlendirmesi — Upstream Özellik İstekleri (`U-D01`–`U-D09`)

### `U-D01` — Çoklu eşzamanlı yazıcı (`BEGIN CONCURRENT`) ve çift-WAL (`WAL2`)
1. **Giderilip giderilmediği / giderilme yolu:** Yok. `BEGIN CONCURRENT` için `sqliters-pager` + `sqliters-btree` üzerinde işlem başına okunan/yazılan sayfa kümesi takibi ve commit anında sayfa sürümü doğrulaması gerekir; `WAL2` için `sqliters-pager/src/wal.rs` + `sqliters-vfs/src/shm/` içinde ikili `-wal`/`-wal2` döngüsü gerekir.
2. **Gereklilik:** **Yüksek** (çok çekirdekli sunucu kullanım senaryoları).
3. **Yapılabilirlik:** **Yüksek maliyet, Yüksek risk** (yeni eşzamanlılık kanıtları, çökme kurtarma ve deterministik simülasyon testi `DST` gerektirir).
4. **C uyumuna ve dosya biçimine etkisi:** `BEGIN CONCURRENT` standart WAL biçimini koruyabilir; ancak `WAL2` yeni `-wal2` dosya protokolüyle **C uyumsuz (P3 biçim türevi)** olur.
5. **Öneri:** **Faz 7 performans tabanından sonra ayrı mimari proje olarak değerlendir**; önce `BEGIN CONCURRENT` (biçim uyumlu) fizibilitesi çıkarılsın, `WAL2` `P3` sınıfında kalsın.

### `U-D02` — Zengin `ALTER TABLE` (`ALTER COLUMN`, `ADD/DROP CONSTRAINT`)
1. **Giderilip giderilmediği / giderilme yolu:** Yok. `crates/sqliters-syntax` + `crates/sqliters-codegen/src/alter.rs` içine `ALTER COLUMN SET/DROP NOT NULL`, `SET/DROP DEFAULT`, `TYPE`, `ADD/DROP CONSTRAINT` sözdizimi eklenip arka planda atomik olarak SQLite'ın önerdiği 12 adımlı göç (savepoint + `legacy_alter_table=OFF` + `foreign_key_check` + tetikleyici/indeks/görünüm yeniden kurulumu) otomatik yürütülür.
2. **Gereklilik:** **Çok Yüksek.**
3. **Yapılabilirlik:** **Orta maliyet, Orta risk** (mevcut `alter.rs` yeniden yazım motoru ve `OP_SqlExec` üzerine oturur).
4. **C uyumuna ve dosya biçimine etkisi:** Dosya biçimine **0 etki**; oluşan şema %100 standart C SQLite uyumludur.
5. **Öneri:** **Faz 8'de yüksek öncelikli `x-rich-alter-table` Cargo feature'ı olarak uygula.**

### `U-D03` — Bilgilendirici `FOREIGN KEY` ve `CHECK` hata iletileri
1. **Giderilip giderilmediği / giderilme yolu:** Yok. `crates/sqliters-codegen/src/fkey.rs` (`fkScanChildren`/`sqlite3FkCheck`) ve `insert.rs`/`update.rs` (`CHECK` adı yoksa ifade metni + sütun/tablo adı) içinde `OP_Halt` iletisini zenginleştirmek (~60 satır).
2. **Gereklilik:** **Çok Yüksek.**
3. **Yapılabilirlik:** **Çok Düşük maliyet, Çok Düşük risk.**
4. **C uyumuna ve dosya biçimine etkisi:** Dosya biçimine **0 etki**; varsayılan derlemede kapalı.
5. **Öneri:** **Faz 8'de hemen uygula (`x-detailed-fk-errors`).**

### `U-D04` — Yerleşik `UUID` (v4/v7), sabit noktalı `DECIMAL` ve zaman dilimli `TIMESTAMP`/`INTERVAL`
1. **Giderilip giderilmediği / giderilme yolu:** `ext-decimal` şimdiden portlu; `uuid_v4()`/`uuid_v7()`/`uuid_str()`/`uuid_blob()` saf Rust (`std`, `prng` + sistem saati) ile eklenebilir. Ancak `STRICT` tablo şemasında yeni birinci sınıf tip adı tanımlamak ayrı karardır.
2. **Gereklilik:** **Orta–Yüksek.**
3. **Yapılabilirlik:** Fonksiyon uzantısı (`ext-uuid` / `x-uuid`, `x-interval`) **Düşük maliyet, Çok Düşük risk**; `STRICT` şema tipi olarak eklemek **Orta maliyet, Orta risk**.
4. **C uyumuna ve dosya biçimine etkisi:** Saf SQL fonksiyonları (`uuid4()`, `uuid7()`, `decimal_*`) **dosya biçimine 0 etki** (`BLOB(16)` / `TEXT` olarak saklanır, C ile %100 uyumlu). `STRICT` şemasına yeni tip adı eklemek **C SQLite ile şema açılışını bozar**.
5. **Öneri:** **Fonksiyon katmanını (`x-uuid`, `ext-decimal`) Faz 8'de uygula; C'yi bozacak yeni `STRICT` tip adlarını varsayılan şema uyumu adına reddet (veya yalnız P3 türevine bırak).**

### `U-D05` — Kalıcı veritabanı politikası / bağlantı açılış bayrakları
1. **Giderilip giderilmediği / giderilme yolu:** İki tasarım: (a) **API düzeyi:** `ConnectionOpenOptions::safe_defaults()` (`foreign_keys=ON`, `DQS=0`, `trusted_schema=OFF`, `recursive_triggers=ON`, `default_begin_immediate=true`); (b) **Dosya düzeyi:** 100-baytlık DB başlığında kullanılmayan rezerv baytlarına politika yazmak.
2. **Gereklilik:** **Yüksek.**
3. **Yapılabilirlik:** (a) **Çok Düşük maliyet, Çok Düşük risk**; (b) **Düşük maliyet, Yüksek uyum riski**.
4. **C uyumuna ve dosya biçimine etkisi:** (a) dosya biçimine **0 etki**; (b) C SQLite başlık rezerv baytlarını 0 beklediği için (`btree.c` / gelecekteki C sürümleriyle çakışma) **C dosya biçimiyle çelişir**.
5. **Öneri:** **(a) `ConnectionOpenOptions::safe_defaults()` + `x-safe-defaults` feature'ını uygula; (b) dosya başlığına özel bayt yazmayı reddet.**

### `U-D06` — Sayfa düzeyi yerleşik sağlama toplamı (`cksumvfs` / CRC)
1. **Giderilip giderilmediği / giderilme yolu:** `crates/sqliters-vfs/src/cksumvfs.rs` şimdiden tam portlu ve C `cksumvfs` ile %100 uyumlu (`cksumvfs.test` 14/14 = C). Kullanıcı dostu `ConnectionOpenOptions::enable_page_checksum(true)` + `x-page-checksum` feature'ı ile tek bayrakla açılabilir (~30 satır).
2. **Gereklilik:** **Yüksek** (sessiz disk bozulması koruması, özellikle gömülü ve sunucu ortamlarında).
3. **Yapılabilirlik:** **Çok Düşük maliyet, Çok Düşük risk** (çekirdek zaten hazır!).
4. **C uyumuna ve dosya biçimine etkisi:** **Standart C `cksumvfs` dosya biçimiyle %100 uyumlu** (standart 8 bayt reserve alanı); C SQLite `cksumvfs` ile açabilir.
5. **Öneri:** **Faz 8'de `x-page-checksum` / `ConnectionOpenOptions` kolaylaştırıcısı olarak uygula (`KF-02` ile uyumlu).**

### `U-D07` — Eşzamansız / `io_uring` VFS, bulut/nesne depolama VFS kancaları ve `PageCodec` (`K10-8`)
1. **Giderilip giderilmediği / giderilme yolu:** `sqliters-vfs::Vfs` trait'i zaten özel VFS yazımına izin verir; ancak `io_uring` yeni Linux syscall FFI (`crates/sqliters-vfs/src/sys/` içinde `unsafe`), `PageCodec` (şifreleme/sıkıştırma) ise `sqliters-pager` sayfa I/O kancası gerektirir (`docs/ILERI_SURUM.md` `K10-8`).
2. **Gereklilik:** **Orta–Yüksek** (bulut/şifreli veritabanı kullanım senaryoları).
3. **Yapılabilirlik:** **Yüksek maliyet, Yüksek risk** (`io_uring` çekirdek/FFI karmaşıklığı; şifreleme ayrı güvenlik denetimi ister).
4. **C uyumuna ve dosya biçimine etkisi:** `io_uring` VFS dosya biçimini **değiştirmez**; şifreli/sıkıştırılmış `PageCodec` ise **kendi dosya biçimini** oluşturur (C SQLite doğrudan açamaz).
5. **Öneri:** **`docs/ILERI_SURUM.md` `K10-8` kapsamında Faz 8 sonrasına / ayrı güvenlik-depolama projesine bırak.**

### `U-D08` — Analitik SQL ergonomisi (`QUALIFY`, `LATERAL`, `PIVOT`) ve `CREATE INDEX CONCURRENTLY`
1. **Giderilip giderilmediği / giderilme yolu:** `QUALIFY` (pencere sonrası filtre, alt sorgu sarmalamasına eşdeğer) ve `LATERAL` (`crates/sqliters-syntax` + `sqliters-codegen/src/select.rs`) sözdizimi genişletmesiyle uygulanabilir; `CREATE INDEX CONCURRENTLY` ise çok fazlı çevrimiçi indeks kurulumu gerektirir.
2. **Gereklilik:** **Orta** (`QUALIFY` ve `LATERAL` geliştirici ergonomisi yüksek; `CREATE INDEX CONCURRENTLY` büyük veritabanlarında yararlı).
3. **Yapılabilirlik:** `QUALIFY` **Düşük maliyet**; `LATERAL`/`PIVOT` **Orta maliyet**; `CREATE INDEX CONCURRENTLY` **Yüksek maliyet, Yüksek risk**.
4. **C uyumuna ve dosya biçimine etkisi:** Dosya biçimine **0 etki** (salt sorgu sözdizimi / standart B-tree indeksi). Ancak `VIEW` veya `TRIGGER` içine yazıldığında C SQLite bu sözdizimini ayrıştıramaz!
5. **Öneri:** **`QUALIFY` için `x-sql-qualify` değerlendirilebilir; `LATERAL`/`PIVOT`/`CREATE INDEX CONCURRENTLY` düşük öncelikli ileri sürüm adayı olarak bırakılsın.**

### `U-D09` — Kaynak yöneticisi (Bounded Execution, `K10-2`) ve reaktif değişiklik akışı (CDC, `K10-3`)
1. **Giderilip giderilmediği / giderilme yolu:** `MemBudget` (R+), `InterruptHandle`, `progress_handler`, `preupdate-hook` ve `session` altyapılarının tamamı `sqliters`'ta hazır. Sorgu başına süre/satır/bellek sınırı (`QueryLimits`) ve `preupdate`/`session` üzerine akışlı CDC abonelik kanalı (`K10-2`, `K10-3`) doğrudan saf Rust'ta inşa edilebilir.
2. **Gereklilik:** **Yüksek** (çok kiracılı uygulamalar, GPUI/RGİK entegrasyonu `G-03`, reaktif UI ve çoğaltma).
3. **Yapılabilirlik:** **Orta maliyet, Düşük risk** (mevcut yapı taşları hazır, çekirdek yürütme semantiği değişmez).
4. **C uyumuna ve dosya biçimine etkisi:** Dosya biçimine **0 etki**, C davranışına **0 etki** (varsayılan kapalı `x-resource-governor` ve `x-cdc`).
5. **Öneri:** **Faz 8'de yüksek öncelikli `x-resource-governor` (`K10-2`) ve `x-cdc` (`K10-3`) modülleri olarak uygula.**

---

## 5. Kullanıcıyla Tek Tek Görüşme Sırası (`FU.4` Önceliklendirilmiş Gündem Tablosu)

Aşağıdaki tablo, 28 maddenin tamamını **en düşük risk / en yüksek değer** sırasıyla kullanıcıyla tek tek karara bağlamak (`FU.4`) üzere gruplar:

| Sıra | Grup | Kimlik | Konu | Maliyet | Dosya Biçimi Etkisi | Önerilen Karar |
|---:|---|---|---|---|---|---|
| 1 | **Grup 1 — Açık C Hataları (Hemen Karar)** | `U-B01` | FTS5 `contentless_unindexed=1` `RENAME` hatası & `DROP`'un kullanıcı `ft_content` tablosunu silmesi | Çok Düşük | Yok | Upstream'e bildir + `x-fix-fts5-contentless` (veya doğrudan düzeltme) |
| 2 | Grup 1 | `U-B02` | `U6`: `xCmp` aynı B-tree'ye iç içe yazma (C'de indeks bozulması/SIGABRT) | 0 (hazır) | Yok | Mevcut güvenli `sqliters` davranışını onayla |
| 3 | Grup 1 | `U-B03` | `U7`: işçi iş parçacığı `xCmp` iç içe SQL (C'de deadlock/race) | 0 (hazır) | Yok | Mevcut güvenli `sqliters` davranışını onayla |
| 4 | Grup 1 | `U-B04` | `U5`/`U1`: aktif stmt yeniden adımlama & `preupdate` iç içe DML | 0 (hazır) | Yok | Mevcut güvenli `sqliters` davranışını onayla |
| 5 | Grup 1 | `U-B05` | `STRICT` + `GENERATED VIRTUAL` vs `STORED` JSON alt-tür sızıntısı | Düşük | Yok | Upstream'e bildir; varsayılan C uyumlu kalsın |
| 6 | **Grup 2 — Yüksek Değerli, Sıfır Riskli `x-*` Özellikleri** | `U-C08` / `U-D03` | Bilgilendirici `FOREIGN KEY` ve `CHECK` hata iletileri (`x-detailed-fk-errors`) | Çok Düşük | Yok | Faz 8'de ilk uygulanan `x-*` olsun |
| 7 | Grup 2 | `U-C01` / `U-C05` / `U-B10` / `U-D05` | Güvenli bağlantı önayarları (`x-safe-defaults` / `ConnectionOpenOptions`: `foreign_keys=ON`, `DQS=0`, `recursive_triggers=ON`) | Çok Düşük | Yok | Faz 8'de API + `x-safe-defaults` olarak uygula (dosya başlığına yazma yok) |
| 8 | Grup 2 | `U-C02` | Çıplak `BEGIN` için varsayılan `IMMEDIATE` seçeneği (`x-default-immediate`) | Çok Düşük | Yok | Faz 8'de uygula |
| 9 | Grup 2 | `U-D06` | Sayfa düzeyi yerleşik sağlama toplamı kolaylaştırıcısı (`x-page-checksum`, `cksumvfs` uyumlu) | Çok Düşük | Yok (C `cksumvfs` uyumlu) | Faz 8'de uygula |
| 10 | Grup 2 | `U-B06` | `PRIMARY KEY` sütunlarında otomatik `NOT NULL` (`x-pk-not-null`) | Çok Düşük | Yok | Faz 8'de varsayılan kapalı `x-*` olarak uygula |
| 11 | Grup 2 | `U-B09` | Benzersiz olmayan üst sütuna FK'yı DDL anında reddetme (`x-strict-fk-ddl`) | Düşük | Yok | Faz 8'de varsayılan kapalı `x-*` olarak uygula |
| 12 | Grup 2 | `U-C09` | `integrity_check` + `foreign_key_check` birleşik denetim | Çok Düşük | Yok | Faz 8'de opsiyonel pragma olarak ekle |
| 13 | Grup 2 | `U-B07` | JSON yinelenen anahtar sıkılaştırması (`x-json-strict-keys`) | Düşük | Yok | Faz 8'de varsayılan kapalı `x-*` olarak değerlendir |
| 14 | **Grup 3 — Orta Ölçekli, Dosya Biçimi Uyumlu `x-*` Geliştirmeleri** | `U-C07` / `U-D02` | Zengin `ALTER TABLE` (`ALTER COLUMN`, `ADD/DROP CONSTRAINT`, atomik 12-adımlı otomasyon) | Orta | Yok | Faz 8'de yüksek öncelikli `x-rich-alter-table` |
| 15 | Grup 3 | `U-D09` | Kaynak yöneticisi (`K10-2` Bounded Execution) & reaktif CDC (`K10-3`) | Orta | Yok | Faz 8'de `x-resource-governor` & `x-cdc` |
| 16 | Grup 3 | `U-C04` (a) | Uzun okuyucu zaman aşımı (`x-reader-timeout`, WAL büyüme koruması) | Düşük | Yok | `K10-2` kapsamında Faz 8'de uygula |
| 17 | Grup 3 | `U-B08` | Deyim sonu / ertelenebilir `UNIQUE` denetimi (`UPDATE t SET a = a + 1`) | Orta | Yok | Faz 8'de varsayılan kapalı `x-deferred-unique` |
| 18 | Grup 3 | `U-C06` (a) / `U-D04` (a) | Varsayılan `STRICT` pragma'sı (`x-default-strict`) + `UUID` v4/v7 & `DECIMAL` fonksiyonları | Düşük | Yok | Fonksiyonlar + `x-default-strict` Faz 8'de uygula |
| 19 | Grup 3 | `U-D08` | `QUALIFY` / `LATERAL` / `PIVOT` & `CREATE INDEX CONCURRENTLY` | Düşük–Yüksek | Yok (DDL şemasında C ayrıştıramaz) | `x-sql-qualify` değerlendir, diğerlerini ertele |
| 20 | **Grup 4 — Büyük Mimari / Dosya Biçimi Değiştiren Kararlar (P3)** | `U-C03` / `U-D01` (a) | `BEGIN CONCURRENT` (çoklu iyimser yazıcı, standart WAL uyumlu) | Yüksek | Yok (kilitleme uzantısı) | Faz 7 sonrası ayrı mimari fizibilite |
| 21 | Grup 4 | `U-C04` (b) / `U-D01` (b) | `WAL2` çift-WAL dosya döngüsü | Yüksek | **Değiştirir (P3)** | Yalnız P3 biçim türevi olarak ayrı karar |
| 22 | Grup 4 | `U-C06` (b) / `U-D04` (b) | `STRICT` tablolarda yeni birinci sınıf tip adları (`UUID`/`DECIMAL`/`BOOLEAN`/`TIMESTAMP`) | Orta | **Şema C uyumsuz** | C şema uyumu adına önerilmez (fonksiyon/CHECK kullan) |
| 23 | Grup 4 | `U-D07` | `io_uring` VFS & `PageCodec` (sayfa şifreleme/sıkıştırma, `K10-8`) | Yüksek | `io_uring`: Yok; `PageCodec`: **Değiştirir (P3)** | `K10-8` ayrı güvenlik/depolama projesi olarak ertele |
