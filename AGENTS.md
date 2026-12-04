# sqliters — ajanlar için giriş

Bu dosya, bu depoda çalışacak her ajanın (Claude, Codex, Gemini …) önce okuyacağı belgedir. İşe başlamadan önce sırayla şunları okuyun:

1. bu dosya
2. `docs/DURUM.md`: nerede kalındı, sıradaki iş ne
3. `docs/YOL_HARITASI.md`: fazlar ve yapılacaklar listesi

Diğer belgelere ihtiyaç oldukça bakılır:
- `docs/OZELLIKLER.md`: C derleme seçenekleri ↔ Cargo feature'ları
- `docs/ACIK_MADDELER.md`: devralınan açıklar
- `docs/REFERANS_C.md`: C referansı, derleme tarifi, test ortamı
- `docs/ILERI_SURUM.md`: C eşliğinden sonraki işler

## Proje hedefi

sqliters, SQLite'ın Rust'a satır satır portudur. Kullanılan bir kütüphane değil, bir proje çalışmasıdır. Hedefler:

1. **Davranış C SQLite ile birebir aynı.** Aynı girdi aynı çıktıyı verir: CLI ve API'de, veride, hata/uyarı/bilgi metinlerinde ve dosya baytlarında. Fark bir kusurdur.
2. **Bellek güvenliği.** `unsafe_code = "forbid"` bütün workspace'te geçerlidir. İşletim sistemi çağrıları yalnız `crates/sqliters-vfs/src/sys/` içindedir. Harici crate kullanılmaz; yalnız `std`.
3. **Performans ≤ C.** Her iş yükünde C'nin süresine eşit ya da daha hızlı. Bellek ve ikili boyutu da ölçülür.
4. **C'nin bütün özellikleri.** C'deki gibi derleme zamanında seçilir: `SQLITE_ENABLE_*`/`SQLITE_OMIT_*` ↔ Cargo feature'ları.

## Bağlayıcı kurallar

- **Tek yol: C'nin yolu.** Yürütme yalnız C'nin boru hattının portudur: `sqliters-syntax`/`sqliters-codegen` (tokenize/parse/resolve/expr/select/where/build…) → `sqliters-vdbe` (vdbe.c) → `sqliters-btree` → `sqliters-pager` → `sqliters-vfs`.
  - İkinci bir yürütücü, "hızlı yol" ya da C kararını başka yoldan taklit eden kod yazılmaz.
  - Eski motor kaldırılmaktadır (Faz 1). Motorun derleyicisi, eski VM'i, `fast_read.rs` ve deyim yürütücüsü silindi (2026-12-04). `engine.rs`/`compiler.rs`'te kalan, henüz C portuna taşınmamış yardımcılardır; onlar da gider.
  - C'nin programı olmayan deyim "not ported: <tür>" hatası verir. Motora ya da başka bir yola düşüş eklenmez: açık bu hatayla görünür olur ve C'den yazılır (kullanıcı kararı, 2026-12-03).
  - Çalışma anı kararı C'nin verdiği yerde verilir. Ör. sıralayıcının iş parçacığı ve dosyaya taşma kararı vdbesort.c'de verilir, programa bayrakla gömülmez. "Program varyantı" ya da yönlendirme kuralıyla C davranışı taklit edilmez.
  - "ON hattı/OFF hattı" ve `SQLITERS_VDBE_EXEC` terimleri ortadan kalkar.
- **C karar eşliği.** Kodun var olması kanıt değildir. C'nin her karar noktasının Rust'ta doğru yerde, aynı koşulla çalışan bir karşılığı olmalı; bu C kaynağına satır referansıyla gösterilir. Düzeltmeler bir test dosyasına değil, testin hedeflediği mantığa yapılır.
- **Referans C trunk'tır.** Geçerli check-in `docs/REFERANS_C.md`'dedir. Referans değişince fark port edilir ve kaydedilir.
- **Commit.**
  - Her açık ya da adım ayrı commit olur. Commit mesajı İngilizce yazılır.
  - Yalnız yerel commit yapılır: push, tag ve yayın yok.
  - `main` dalına doğrudan commit yapılmaz.
- **Doğrulama.**
  - Bir açık kapatılınca yalnız onu ortaya çıkaran testler ve aynı özelliğin test dosyaları koşulur.
  - 5–9 açıkta bir tam denetim yapılır: bütün test dosyaları C ve Rust ile, ayrıca `cargo test --workspace`.
  - İlk denemede kapanmayan açık listenin sonuna gider. İkinci denemede de kapanmazsa kullanıcıya raporlanır.
- **Derleme.**
  - `-j 8` kullanılır. Araç zinciri `rust-toolchain.toml`'dadır: en son kararlı X.Y.Z, şu an 1.100.1.
  - Derleme sürerken çalışma ağacı değiştirilmez.
  - Geçici `zz_*` testleri iş bitince silinir.
- **Kayıtlar.**
  - Ölçümler `benchmarks/<dal>/` altına yazılır. Markdown git'e girer, JSON yerelde kalır.
  - Ham test çıktıları `target/` altında kalır.
  - Eski ham girdiler yeniden üretilmez.
- **Kullanıcıyla dil.** Kullanıcıya Türkçe yazılır. Kod, kod yorumları ve commit mesajları İngilizcedir.
- **Alt ajanlar ve koordinasyon.** Ayrıntı aşağıda, "Çalışma düzeni ve kararlar" bölümünde.
  - Her iş bir alt ajana yaptırılır.
  - Aynı anda en fazla 2 ajan çalışır, her biri kendi git worktree'sinde ve dalında.
  - Ajanlar alt ajan açmaz.
  - Koordinatör ajanların işini bizzat doğrular ve birleştirir.
- **Sistem paketleri.** `sudo` şifresiz çalışır; gereken paketler kurulabilir. Kurulan paket `docs/REFERANS_C.md`'ye yazılır.

## Çalışma düzeni ve kararlar

Bu bölüm kullanıcıyla alınan çalışma kararlarını tutar. Oturum hafızası kaybolsa da geçerlidir.

### Hedef ve sıra
1. **Tam C eşliğine kadar durmadan çalışılır** ("bu adıma kadar hiç durma"). Açıklar tur tur kapatılır; kullanıcıdan turlar arasında onay beklenmez. Önceden var olan açık da kapatılır.
2. **Tam eşlikten sonra Faz U.** SQLite hata kayıtları, şikâyetler ve istekler toplanır (sqlite.org forum ve hata takibi, trunk check-in'lerindeki `[bugs:…]` bağlantıları). Liste `docs/upstream/hata-istek-listesi.md`'ye, ön rapor `docs/upstream/on-rapor.md`'ye yazılır; kullanıcıyla tek tek görüşmeye sıraya konur. Faz U erken başlatılmaz.
3. **Sonra Faz 7, performans.** Hedef, her iş yükünde C'ye eşit ya da C'den hızlı olmak.
4. **Kullanıcı kararı gereken konular** `docs/DURUM.md` → "Karar bekleyen konular"a yazılır. Çalışma bu yüzden durdurulmaz.

### Koordinasyon (kullanıcı kararı, 2026-12-04)
- **Koordinatör:** ana oturumdaki ajan. İş yapmaz, işleri alt ajanlara verir. Ajanların sonuçlarını bizzat doğrular, dallarını birleştirme dalı `tek-c-yolu`'na birleştirir. Tam denetimleri (`d<N>`) ana worktree'de koşar. Ortak belgeleri (`docs/DURUM.md`, `docs/YOL_HARITASI.md`, `docs/ACIK_MADDELER.md`, `benchmarks/`) günceller.
- **Alt ajanlar:**
  - Aynı anda en fazla 2 ajan çalışır. Her biri ayrı bir git worktree'de, kendi dalında çalışır; worktree'ler ve dallar `docs/DURUM.md` → "Etkin ajanlar"da listelenir.
  - Ajanlar alt ajan açmaz.
  - İki ajan birbirinin dosyalarıyla çakışmayacak alanlara verilir.
  - Ajanlar ortak belgeleri düzenlemez; paralel düzenleme çakışma doğurur. İlerlemelerini kendi devir notlarına yazarlar.
- **Devir notu:** `docs/devir/<dal>.md`.
  - **Ne zaman:** ajan bağlamı dolmaya yaklaşınca, 6–8 commit'te bir ya da doğal bir duraklama noktasında. Önce bütün işini commit eder, sonra notu yazıp commit eder ve durur.
  - **İçerik:** (1) yapılanlar, commit kimlikleri ve C ile eşitlenen dosyalar; (2) şu anki durum; (3) yarım iş: değişen dosyalar ve sonraki adım; (4) öncelik sırasıyla kalan işler ve atlanan konuların değerlendirmesi.
  - Not kendi başına yeterli olmalı. Koordinatör yeni bir ajanı yalnız bu notla başlatır, ajan kaldığı yerden devam eder.
- **Birleştirme:** koordinatör ajanın dalını kendisi doğrular (ilgili testler, gerekirse tam denetim). Sonra `tek-c-yolu`'na birleştirir ve ortak belgelere işler. Yeni ajandan önce worktree dalı `tek-c-yolu` ile güncellenir.
- **Tek başına çalışırken:** tek ajan ya da koordinatör kendisi çalışıyorsa aşağıdaki "Bir oturuma nasıl başlanır" adımları olduğu gibi geçerlidir.

### Uzun koşular (kullanıcı kararı, 2026-12-04)
- 10 dakikayı aşan koşular araç zincirinin izlediği arka plan göreviyle başlatılır (Claude Code: Bash `run_in_background`). Böylece görünür olurlar ve bitince bildirim gelir. Tam Tcl koşusu ~70 dk, `cargo test --workspace` ~15 dk sürer.
- İş `&`, `nohup` ya da `disown` ile koparılmaz. Sahipsiz arka plan işi bırakılmaz.
- Uzun koşudan önce ikililer dondurulur (`tools/c-ref/freeze.sh <etiket>` ya da `target/c-ref-runs/bin/<etiket>/`'e kopya). Koşu, derlediği ağacı kullanıyorsa o ağaç koşu bitene kadar değiştirilmez.
- Paralel çalışmada derleme `nice -n 19 -j 4`, Tcl koşuları `JOBS=3` ile yapılır.

### Motorun kaldırılması ve C karşılığı olmayan API'ler
- **Faz 1 kararı (kullanıcı, 2026-12-03):** eski motor tamamen kaldırılır. Böylece C portunun her eksiği hata olarak ortaya çıkar ve o adım C'den yazılır. Ölçüm anahtarı `SQLITERS_NO_ENGINE` bu geçiş için eklendi.
- **C karşılığı olmayan, motora özgü API'ler kaldırılır.** Motorun mutasyon izi (`set_mutation_trace_enabled`) silindi.
- **Hata dönen collation** (`register_fallible_collation`): C'de `xCmp` hata dönemez. Karar bekliyor (`docs/ACIK_MADDELER.md` Y-01, F1.14).
- Test düzeneğinin fonksiyonları, C'nin testfixture'ı gibi bağlantıya `sqlite3_create_function` karşılığıyla kaydedilir.
- **Bellek muhasebesi ve malloc hata benzetimi (kullanıcı kararı, 2026-12-05: seçenek b).**
  - C'nin malloc.c katmanı port edilir: `sqlite3_memory_used/highwater`, `sqlite3_status`, `sqlite3_db_status`, soft/hard heap limit, `SQLITE_CONFIG_PAGECACHE/LOOKASIDE/HEAP` (memsys5) ve `sqlite3_memdebug_fail` hata enjeksiyonu.
  - Global ayırıcı sarılmaz; `unsafe` yasağı sürer. Rust'ın gerçek heap'i de sayılmaz.
  - Sayılan, C'nin mantıksal ayırmalarıdır: C'nin her `sqlite3Malloc`/`sqlite3DbMalloc*` çağrısına port'ta aynı yerde, C'nin boyut formülüyle bir muhasebe çağrısı konur (64 bit C yapı boyutları ve C ayırıcısının yuvarlaması). Her çağrı bir hata enjeksiyon noktasıdır; hata C'nin `mallocFailed`/`sqlite3OomFault` yollarıyla yayılır.
  - Sıra: malloc.c katmanı ve durum API'leri → pager/pcache çağrı noktaları → diğer modüller → OOM hata yolları.
  - Sayılar ve "N'inci ayırma" ancak port C'yi satır satır izlediği ölçüde C ile tutar. Tutmayan yer açık madde olarak kaydedilir.
  - Ne doğrulanır? Hata enjeksiyonu C'de de kasıtlıdır. Sınanan, enjekte edilen hataya verilen gerçek tepkidir: hata yolları, geri alma, veritabanı tutarlılığı (`integrity_check`, içerik, hata kodu). Alt test sayısı, port'un C ile aynı ayırma adımlarından geçtiğini ölçer.
  - Ne doğrulanmaz? Gerçek bellek tükenmesi (Rust'ta süreç durur), gerçek bellek kullanımı ve gerçek sızıntılar. `sqlite3_memory_used` port'ta C'nin mantıksal kullanımıdır; bu API belgesine yazılır. Gerçek ölçüm Faz 7'de, gerçek sızıntı denetimi valgrind/heaptrack gibi araçlarla yapılır.
  - Sahte hata yolu yasak:
    - Hata noktası yalnız C'nin ayırma yaptığı yere konur; teste özel nokta konmaz.
    - Hata C'nin yollarıyla yayılır (`mallocFailed`, `sqlite3OomFault`, deyim iptali, geri alma).
    - Her OOM yolu için C'nin karar tablosu çıkarılır. Gerekirse "N'inci ayırma hangi fonksiyonda ve hangi durumdaydı" izi C ile karşılaştırılır.

### Açık kapatma döngüsü
- Her açık için C'nin karar tablosu çıkarılır: koşul, eşik, sonuç, kaynak satırı. Rust karşılığının doğru yerde çalıştığı gösterilir.
- Gerekirse karar izi farkı alınır. Bunun için `./sqlite` değiştirilmez; scratch'te enstrümanlı bir C derlemesi kullanılır.
- İlk denemede kapanmayan açık sıranın sonuna gider. İkinci denemede de kapanmazsa "denendi, kapanmadı" diye raporlanır.

## Depo haritası

| Yol | İçerik |
|---|---|
| `crates/sqliters-types` | Değerler, hata kodları, sınırlar, varint, kayıt biçimi, `compile_options` |
| `crates/sqliters-vfs` | VFS (unix/win32/memory), kilitler, WAL-index; FFI yalnız `src/sys/` |
| `crates/sqliters-pager` | pager.c, pcache, journal, wal.c |
| `crates/sqliters-btree` | btree.c, integrity_check |
| `crates/sqliters-syntax` | Sözcük çözümleyici ve AST. Faz 1'de codegen'in parse.y portuyla birleşmesi değerlendirilir. |
| `crates/sqliters-codegen` | C kod üretecinin portu: build/expr/select/where*/insert/update/delete/trigger/pragma/alter/analyze/window/… |
| `crates/sqliters-vdbe` | vdbe.c, vdbeaux/mem/sort/blob, yerleşik fonksiyonlar |
| `crates/sqliters-ext` | FTS5, R-Tree, generate_series, json_each/tree … |
| `crates/sqliters-core` | Bağlantı/deyim yaşam döngüsü (main.c/vdbeapi.c/prepare.c karşılığı), sanal tablolar, şema. Bugün eski motoru da içeriyor (Faz 1'de ayrılacak). |
| `crates/sqliters-cli` | `shell.c.in` portu |
| `crates/sqliters-tcltest` | Tcl alt kümesi ve `tclsqlite.c`/`test*.c` komutlarının portu (`tclsuite` ikilisi) |
| `tests/` | Rust entegrasyon testleri, C alt süreç uyumluluk testleri |
| `sqlite/` | C trunk kaynağı ve test paketi (git'e dahil değil) |
| `ileriPlanlama/` | Yayın sonrası planlama notları (ayrı yerel depo; git'e dahil değil) |
| `target/sqlite-ref/` | C referans ikilileri |
| `target/perf-work/` | Eski denetim düzeneği ve ham sonuçlar |

## Bir oturuma nasıl başlanır

1. `git status` ve `git log --oneline -10`. Çalışma ağacı temiz değilse önce `docs/DURUM.md`'deki "yarım iş" notuna bakın. Alt ajan olarak başlatıldıysanız size verilen devir notunu (`docs/devir/<dal>.md`) okuyun. Koordinatörseniz `docs/DURUM.md` → "Etkin ajanlar" bölümünü okuyun.
2. `docs/DURUM.md` → "Sıradaki iş" maddesini alın.
3. İşi yapın; C kaynağına satır referansı verin; ilgili testleri C ve Rust ile karşılaştırın.
4. Commit edin. Aynı commit'te ya da hemen ardından:
   - `docs/YOL_HARITASI.md`'de maddeyi `[x]` yapıp commit kimliğini yazın;
   - `docs/DURUM.md`'de "Son durum" ve "Sıradaki iş" bölümlerini güncelleyin.
5. Oturum yarıda kalacaksa `docs/DURUM.md` → "Yarım iş" bölümüne neyin yarım kaldığını, hangi dosyaların değiştiğini ve bir sonraki adımı yazın.

## Sık kullanılan komutlar

```bash
cargo build -j 8 -p sqliters-tcltest --bin tclsuite        # Tcl test koşucusu
cargo build -j 8 -p sqliters-cli                           # CLI (target/debug/sqliters)
PATH=target/sqlite-ref/cbin:$PATH cargo test --workspace --no-fail-fast -j 8
# Tek test dosyası, C ve Rust (ortam ayrıntısı: docs/REFERANS_C.md → "Test ortamı")
target/sqlite-ref/testfixture sqlite/test/<ad>.test
target/debug/tclsuite      sqlite/test/<ad>.test
```
