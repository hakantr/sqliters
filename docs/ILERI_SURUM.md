# İleri sürüm: C eşliğinden sonraki işler

Bu belge, C SQLite eşliği tamamlandıktan sonra ele alınacak işleri tek yerde toplar. Üç kaynaktan gelir:

1. `ileriPlanlama/` deposu (yerel, ayrı git; ana depoda `.git/info/exclude` ile dışarıda).
2. `benchmarks/yol_haritasi_ve_plan.md` performans yol haritası (yerel, `.gitignore` kapsamında).
3. Kullanıcının konuşmalarda verdiği fikirler.

## Temel kural

C'de olmayan her yetenek **isteğe bağlı** bir Cargo feature'ıdır ve `x-` önekiyle adlandırılır (bkz. `docs/OZELLIKLER.md` §1.4). Bu feature'lar şu sınırlara uyar:

- Hiçbiri `default` profilinde ya da C eşleşmeli profillerde (`cli-ref`, `configure-cli`, `testfixture`, `full`) açık değildir.
- Feature kapalıyken SQL sonuçları, hata/uyarı metinleri ve veritabanı dosya baytları C ile birebir aynı kalır. Bunun kanıtı, eşleşmeli profillerin C testlerinden geçmesidir.
- Dosya biçimini değiştiren bir yetenek kendi sürüm/biçim kararını taşır. Feature'ı kapatmak, o biçimde yazılmış dosyayı standart SQLite dosyasına dönüştürmez (`ileriPlanlama/mimari.md` §1).
- Harici crate yasağı ve `#![forbid(unsafe_code)]` politikası bu işler için de geçerlidir. FFI gerektiren bir iş ancak ayrı bir katmanda ve kullanıcının açık kararıyla yapılır.

## A. Yayın sonrası ilk öncelik

| Kimlik | İş | Kaynak |
|---|---|---|
| İS-01 | **STAT4 eşliği.** C'nin `SQLITE_ENABLE_STAT4` derlemesiyle ayrı bir profil. `sqlite_stat4` kayıtları, C↔Rust karşılıklı dosya açılışı, dengesiz veri dağılımlarında plan karşılaştırması; STAT4 isteyen upstream testleri. Bu bir C özelliği olduğu için Faz 4'te `stat4` feature'ı olarak yapılır, burada yalnız öncelik kaydı tutulur. | `ileriPlanlama/oncelikler.md` (commit edilmemiş ek), `docs/OZELLIKLER.md` §2.1 |

## B. Modüler gelişmiş özellikler (K10)

Sıra kesin değildir; hedef uygulamanın ihtiyacına göre değişebilir (`ileriPlanlama/oncelikler.md` §13).

| Kimlik | Modül | Özet | Ayrıntı |
|---|---|---|---|
| K10-1 | ExtensionRegistry | **Tamamlandı (`311e0728` / `35444015`):** Statik, yetenek denetimli (`ExtensionCapabilities`) güvenli Rust uzantı kaydı (`sqliters-core::extension_registry`). | `mimari.md` §17, G-04 |
| K10-2 | Bounded Execution | **Tamamlandı (`6878874a` / `5d551783`):** `x-resource-governor` (`QueryLimits`: VM adım, süre, satır ve bellek sınırları) + `x-reader-timeout` (`U-C04a`). | `mimari.md` §12, §16.4, §16.9 |
| K10-3 | CDC | **Tamamlandı (`6878874a` / `5d551783`):** `x-cdc` (`SAVEPOINT`/`COMMIT`-duyarlı, geri basınçlı `CdcSubscription` / `CdcEvent` akışı). | `mimari.md` §13 |
| K10-4 | Derleme zamanı SQL | Derleme anında SQL doğrulama ve statik sorgular; "statik VDBE üretimi" | `mimari.md` §15 |
| K10-5 | Geo | Mekansal uzantılar (C'deki R-Tree/Geopoly'nin ötesi), HES bağlantısı | `mimari.md` §11, G-12 |
| K10-6 | Vector | Benzerlik arama. Önce C trunk'taki `ext/vec1` port edilir (C özelliği, Faz 4); HNSW/DiskANN gibi ileri yapılar burada | `mimari.md` §11 |
| K10-7 | Columnar | Hibrit sütunlu depolama (PAX / sayfa içi sütunsal yaprak); P3 `performans-2` ile ortak | `mimari.md` §9, G-14 |
| K10-8 | PageCodec | Sayfa şifreleme ve sıkıştırma; ayrı güvenlik ve depolama projesi, sıradan feature değil | `mimari.md` §14 |

Bu modüller, eski yol haritasında (`ileriPlanlama/yol_haritasi.md`) M9-A…M9-H olarak geçer. Aynı belgenin M9-I…M9-Q maddeleri §C'deki YS kimlikleridir. M8 (çekirdek performans: varint SWAR, kayıt çözme, WAL sağlama toplamı, B-Tree, sayfa önbelleği, VDBE, SIMD taşınabilirliği) Faz 7'ye girer.

### M10 — İleri performans ve özel mimari

| Kimlik | İş | Not |
|---|---|---|
| M10-A | Paralel sorgu motoru | C'de yok; tek iş parçacıklı C sonucu referans kalır |
| M10-B | GPU hızlandırma | Ayrı fizibilite |
| M10-C | Kalıcı vektör indeksleri (HNSW/DiskANN benzeri) | `vec1` portundan (Faz 4) sonra; kendi biçim ve kurtarma kuralı olur |
| M10-D | Uyarlamalı sorgu yürütme | `mimari.md` §16.1 |
| M10-E | Özel fiziksel sütunlu depolama | K10-7 ve P3 `performans-2` ile birlikte |
| M10-F | Statik VDBE ve küçük çalışma zamanı | K10-4 ile ilişkili |

Diğer yeni teknik yetenek adayları (`mimari.md` §16):
- uyarlamalı sorgu yürütme
- uyarlamalı sayfa önbelleği (2Q/ARC)
- öngörülü prefetch
- çevrimiçi backup/snapshot
- gözlemlenebilirlik ve profilleme
- gelişmiş veri doğrulama
- güvenli uzantı çalıştırma

Bu adayların hiçbiri C davranışını değiştirmemelidir. Değiştirenler `x-` feature'ıdır.

## C. Projeler arası entegrasyon (GPUI ve RGİK)

Ayrıntılar `ileriPlanlama/2026-11-17-*.md` dosyalarındadır. Kimlikler:

- **G-01…G-15**, geliştirme listesi:
  - G-01: sağlayıcı sözleşmesi
  - G-02: SQLite dosya sağlayıcısı
  - G-03: kaynak/iptal/bütçe köprüsü
  - G-04: özellik/kayıt izolasyonu
  - G-05: kayıpsız değer köprüsü
  - G-06: artımlı sorgu oturumu
  - G-07: locale/Unicode adaptörü
  - G-08: form/commit sağlayıcısı
  - G-09: görüntü metadata/validation
  - G-10: önizleme/dönüşüm işi
  - G-11: MBTiles/GPKG profil tüketimi
  - G-12: Geo/HES
  - G-13: raster ve dış tablo batch'i
  - G-14: sütunlu blok adaptörü
  - G-15: ayrı C ABI uzantı fizibilitesi (`.load` için de gerekli)
- **YS-01…YS-09**: karşı projelerin istekleri (YS-06 yok).
- **SD-01…SD-07**: SQLiters'ın sağlayacağı destekler.

Öncelik sırası P1 → P3'tür. P1 olanlar: G-01…G-05 ve YS-05.

## D. Performans yolu (`benchmarks/yol_haritasi_ve_plan.md`)

Eski performans dalları (P1-A/B/C, `performans-*`) motor (OFF) hattına göre ölçülmüştü. Örneğin `fast_read.rs` motorun hızlı okuma yoludur. Tek C yolunda bu ölçümler geçersizdir.

Yeni taban şöyle kurulur: tek yol tamamlanınca (Faz 1) C'ye karşı `speedtest1` + `speedbench` (W01–W14) + `./sqltest` ölçülür (Faz 7).

Eski dallar, tek yol üzerine yeniden kurulacak deney izleri olarak korunur. Her biri yalnız C ile aynı çıktıyı koruyarak hız kazandırırsa kabul edilir:

| İz | İçerik | Kısıt |
|---|---|---|
| swar | Yazmaç içi bit paralelliği: JSON tarama, kayıt başlığı, NOCASE, LIKE, WAL sağlama toplamı | `forbid(unsafe)` |
| simd | Çalışma zamanı CPU tespitli AVX2 çekirdekleri | Yalnız yaprak `sqliters-simd` crate'inde `core::arch`; kullanıcı kararı gerekir |
| asm | Satır içi `asm!` | Önceki ölçümde kazanç yoktu; önerilmez |
| morsel | Sıfır tahsisli satır, kısa metin SSO, yaprak içi aralık toplama | |
| io-mmap | `mmap` okuma penceresi, `pwritev` WAL yazımı, tek sahip oturum kapısı | `PRAGMA mmap_size` C semantiğiyle |
| pgo | LLVM PGO, `target-cpu`, `panic=abort`, ikili/RAM küçültme | `llvm-tools` kurulumu gerekir |
| hibrit | Kanıtlanmış kazananların birleşimi | |

> **Rust `1.101.0` SIMD durumu (2026-12-24, `951930e5` / `8e4dff3a`):**
> - **1. Katman (`#![forbid(unsafe_code)]` altında devrede):** Rust `1.101.0` ile kararlılaşan fonksiyon-bazlı `#[optimize(speed)]` özniteliği ve dallanmasız sabit-şeritli dilimler (`as_chunks`, `split_at_mut`) kullanılarak `vec1` (`model_t_dist`, WHT, Jacobi SVD, kovaryans, 1/4-bayt metadata bitmask filtreleme, `scan_blocked`), `deflate` (16-şeritli Adler-32, 8-bayt SWAR LZ77 eşleşme taraması, CRC-32), `json` (16-bayt `json_ok_run_len`), `varint` ve `wal_checksum` çekirdekleri sıfır `unsafe` ile paketli donanım SIMD (`movdqu`/`pminub`/`pcmpeqb`/`pmovmskb`, `subps`/`mulps`/`addps`, `mulpd`/`addpd`, `paddd`) üretecek biçimde devreye alındı.
> - **2. Katman (`simd` izi — kullanıcı kararı bekler):** Rust `1.101.0` ayrıca `#[target_feature(enable = "...")]` fonksiyonlarında `#[inline(always)]` kullanımını (`rust-lang/rust#162460`) ve LoongArch64 `core::arch::loongarch64::{lsx_*, lasx_*}` intrinsic'lerini kararlılaştırdı. Gövde içi değer tabanlı `core::arch` çağrıları güvenli olsa da, `#[target_feature]` taşımayan çağıran fonksiyondan (`is_x86_feature_detected!("avx2")` sonrası) giriş kapısı hâlâ tek satırlık `unsafe` blok (`E0133`) gerektirdiğinden, çalışma zamanı CPU tespitli 256-bit AVX2/NEON dinamik dağıtımı yalnızca kullanıcı onayıyla açılacak yaprak `sqliters-simd` crate'i kapsamında tutulmaktadır.

P3 biçim türevleri `x-` feature'ı ya da ayrı daldır. C dosya biçimiyle uyumsuz oldukları için C eşleşmeli profillere giremezler:
- `performans-1`: O(1) sabit ofsetli kayıt başlığı ve yaprak parmak izi.
- `performans-2`: PAX / sütunsal yaprak.

Kapanış raporu: C'nin CPU ve RAM'de önde kaldığı her nokta için donanım ve bellek düzeyinde kanıtlı açıklama.

## E. Kullanıcı fikirleri (konuşma kayıtlarından)

| Kimlik | Fikir | Durum / öneri |
|---|---|---|
| KF-01 | R-Tree düğüm yazımını başka bir çekirdeğe vermek; anında yazım (C) ile ertelenmiş yazım arasında seçim. Çalışma zamanı ile derleme zamanı seçimi karşılaştırılacak (2026-11-12). | R-Tree C'ye port edildi (anında yazım). Ertelenmiş yazım `x-rtree-deferred-write` adayıdır. O günkü öneri çalışma zamanı seçimiydi; ölçüm W12 ile yapılacak. |
| KF-02 | Sayfalardaki kullanılmayan baytlar başka bir yerde değerlendiriliyor mu, kurtarma için kullanılabilir mi (2026-11-13)? | Sayfa ortası boş baytlar C'de de rastgele kalır; kurtarma (`.recover`) bunları okur. Sayfa sonu "reserve" baytlarını C'de `cksumvfs` kullanır (sağlama toplamı). Kurtarma amaçlı ileri kullanım, `cksumvfs` portundan sonra `x-` feature'ı olarak araştırılır. |
| KF-03 | Uyum ve performans bittikten sonra, davranışı değiştirmeden ikili boyutunu düşürmek; kullanılmayan kod ve tanımları temizlemek (2026-11-13). | **Tamamlandı (`F8.1`, `68a47cf2` / `35444015`):** CLI ELF `7,155.4 → 6,766.9 KiB` (`-388.5 KiB`, `F7.1`'e göre `-1,190.0 KiB`), `speedbench` `2.45x` (`0` gerileme). |
| KF-04 | UTF-16 gibi kapsam dışı bırakılmış konuları açmak (2026-11-27). | UTF-16 açıldı. Kalan kapsam dışı konular (FTS3/4, shared cache, deserialize ayrıntıları, deprecated API'ler, `load_extension`, testvfs ve hata enjeksiyonu altyapısı, sarmalayıcısı olmayan test dosyaları) Faz 4 ve Faz 6'ya alındı. |

## F. İleri stres ve doğrulama sistemi

`ileriPlanlama/SQLiteIleriSeviyeStresHata.md` (32 bölüm) uzun vadeli test sistemini tanımlar:
- fiziksel biçim/B-tree/pager, WAL/wal-index testleri
- deterministik zamanlayıcıyla eşzamanlılık
- akıllı SQL üreteci ve bağımsız doğrulama yöntemleri
- planlayıcı karmaşıklık testleri
- hata enjeksiyonu VFS'i ve güç kesintisi modeli
- yapısal fuzzing ve durum bağımlı fuzzing
- test gücü ölçümü (mutasyon)
- otomatik kök neden analizi ve test küçültme
- platform/derleme matrisi
- performans regresyon politikası

Bunlardan C test paketinin gerektirdikleri (hata enjeksiyonu, testvfs, crash testleri) Faz 6'dadır. Geri kalanı burada sıra bekler. `mimari.md` §10'daki deterministik simülasyon testi (`dst`) de bu kapsamdadır.

## G. Faz U (`FU.4`) Kullanıcı Kararları — Onaylı Faz 8 `x-*` Yol Haritası (2026-12-26, `K-8.1`..`K-8.4`)

[hata-istek-listesi.md](upstream/hata-istek-listesi.md) ve [on-rapor.md](upstream/on-rapor.md) kapsamındaki 28 maddenin tamamı 2026-12-26 tarihinde kullanıcıyla madde madde görüşülerek karara bağlanmıştır:

1. **Grup 1 — Açık C Hataları ve Güvenlik Korumaları (`K-8.1`: Seçenek B onaylı):**
   - **`U-B01` (Doğrudan Çekirdek Düzeltmesi — Tur 34):** FTS5 `contentless_unindexed=1` (`UNINDEXED` sütunu yokken) `RENAME` hatası ve `DROP TABLE`'ın ilgisiz kullanıcı `ft_content` tablosunu sessizce silmesi hatası doğrudan `crates/sqliters-ext/src/fts5/storage.rs` içinde düzeltilir (`docs/SAPMALAR.md` + upstream repro kaydı).
   - **`U-B02` (`U6`), `U-B03` (`U7`), `U-B04` (`U5`/`U1`):** C'de indeks bozulması, `SIGABRT` veya deadlock üreten iç içe yeniden giriş durumlarındaki mevcut tanımlı hata korumaları çekirdekte **kalıcı** olarak korunur.
   - **`U-B05` (Tamamlandı — `92b00556` / `35444015`):** Varsayılan derlemede C birebirliği korunur; varsayılan kapalı `x-strict-generated-no-subtype` (`PRAGMA x_strict_generated_no_subtype`) uygulandı ve doğrulandı.
2. **Grup 2 — Faz 8 İlk Dalga (`K-8.2`: Seçenek A onaylı; `.db`/`.wal` dosya biçimine `0` etki, varsayılan kapalı — TAMAMLANDI `311e0728..88ba337f` / `35444015`):**
   - `K10-1` `ExtensionRegistry` (`ExtensionCapabilities` yetenek denetimli), `x-detailed-fk-errors` (`U-C08`/`U-D03`), `x-safe-defaults` / `ConnectionOpenOptions::safe_defaults()` (`U-C01`/`U-C05`/`U-B10`/`U-D05`; **`.db` başlığı rezerv baytlarına özel bayt yazılmaz**), `x-default-immediate` (`U-C02`), `x-page-checksum` (`U-D06`, C `cksumvfs` uyumlu), `x-pk-not-null` (`U-B06`), `x-strict-fk-ddl` (`U-B09`), `x-integrity-check-fk` (`U-C09`), `x-json-strict-keys` + `json_dedup` (`U-B07`) ve `x-unicode` (`K-4` / `G-07`, saf `std` `UNICODE_NOCASE` + Unicode `LIKE`) uygulandı ve canlı C `sqlite3` çift yönlü `.db` uyumluluk testiyle doğrulandı (`tests/phase8_first_wave_x_features.rs` **14/14 PASS**).
3. **Grup 3 — Faz 8 İkinci Dalga (`K-8.3`: Seçenek A onaylı; `.db`/`.wal` dosya biçimine `0` etki, varsayılan kapalı — TAMAMLANDI `0e4df8e4..bba5721e` / `5d551783`):**
   - `x-rich-alter-table` (`U-C07`/`U-D02`: atomik 12-adımlı `ALTER COLUMN` ve `ADD/DROP CONSTRAINT`), `x-resource-governor` + `x-reader-timeout` + `x-cdc` (`U-D09` `K10-2`, `U-C04a`, `K10-3`), `x-deferred-unique` (`U-B08`), `x-default-strict` + `x-uuid` (`U-C06a`/`U-D04a`, saf `std` RFC 9562 UUID v4/monoton v7) ve anlık sorgularda `x-sql-qualify` (`U-D08`; C şema uyumunu bozmamak için kalıcı `CREATE VIEW`/`TRIGGER` metinlerinde kısıtlı) uygulandı ve canlı C `sqlite3` çift yönlü `.db` uyumluluk testleriyle doğrulandı (`tests/phase8_second_wave_x_features.rs` **10/10 PASS**, 18 `x-*` birleşik **24/24 PASS**). `LATERAL`, `PIVOT` ve `CREATE INDEX CONCURRENTLY` Faz 8 dışına ertelendi.
4. **Grup 4 — C Dosya/Şema Uyumu Sınırı ve Faz 8 Sonrası Mimari Konular (`K-8.4`: Seçenek A onaylı):**
   - **`STRICT` yeni tip anahtar sözcükleri (`UUID`/`DECIMAL`/`BOOLEAN`/`TIMESTAMP`, `U-C06b`/`U-D04b`):** `sqlite_schema`'da C SQLite açılışını `SQLITE_CORRUPT` ile kırdığı için **reddedildi** (C uyumlu `x-uuid`/`ext-decimal` fonksiyonları + standart `STRICT` + `CHECK` kullanılır).
   - **`BEGIN CONCURRENT` (`U-C03`/`U-D01a`):** Dosya biçimini bozmadığı için **Faz 7 performans hedefleri tamamlandıktan sonra**, Faz 8 sonunda ayrı mimari fizibilite (`x-begin-concurrent`) olarak değerlendirilir.
   - **`WAL2` (`U-C04b`/`U-D01b`) ve `PageCodec` / `io_uring` (`U-D07` / `K10-8`):** C-uyumlu ana hattın **dışında** tutulur; Faz 8 sonrasına ayrı `P3` biçim türevi / `K10-8` güvenlik-depolama araştırma projeleri olarak ayrılır.
