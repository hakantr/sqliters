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
- **Referans C trunk'tır: GitHub `master`'ın son yamalar dahil son hâli** (kullanıcı, 2026-12-05). Geçerli check-in `docs/REFERANS_C.md`'dedir.
  - Referans her tam denetimden (`d<N>`) önce `origin/master`'a güncellenir: C ikilileri yeniden derlenir, C tabanı yeniden koşulur.
  - Aradaki C commit'leri tek tek tabloya dökülür (port'ta var / port edildi / özellik gelince / geçerli değil / kaldı) ve eksikler port edilir.
  - Güncelleme, `sqlite/test`'i kullanan koşu ya da ajan çalışırken yapılmaz.
- **Commit.**
  - Her açık ya da adım ayrı commit olur. Commit mesajı İngilizce yazılır.
  - Yalnız yerel commit yapılır: push, tag ve yayın yok.
  - Ana birleştirme dalı `main`'dir (`tek-c-yolu` kullanımdan kaldırıldı, kullanıcı kararı 2026-12-23). Alt ajanların doğrulanmamış ara işleri kendi worktree dallarında yapılır, koordinatör doğruladıktan sonra `main` dalına birleştirilir.
- **Doğrulama.**
  - Bir açık kapatılınca yalnız onu ortaya çıkaran testler ve aynı özelliğin test dosyaları koşulur.
  - 5–9 açıkta bir tam denetim yapılır: bütün test dosyaları C ve Rust ile, ayrıca `cargo test --workspace`.
  - İlk denemede kapanmayan açık listenin sonuna gider. İkinci denemede de kapanmazsa kullanıcıya raporlanır.
- **Derleme.**
  - `-j 8` kullanılır. Araç zinciri `rust-toolchain.toml`'dadır: en son kararlı X.Y.Z, şu an 1.101.0.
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
2. **Tam eşlikten sonra Faz U ve Faz G.** Faz G, uygulama tam çalıştıktan sonra bellek ve disk güvencelerinin C düzeyine çıkarılmasıdır (`docs/YOL_HARITASI.md`). Faz U: SQLite hata kayıtları, şikâyetler ve istekler toplanır (sqlite.org forum ve hata takibi, trunk check-in'lerindeki `[bugs:…]` bağlantıları). Liste `docs/upstream/hata-istek-listesi.md`'ye, ön rapor `docs/upstream/on-rapor.md`'ye yazılır; kullanıcıyla tek tek görüşmeye sıraya konur. Faz U erken başlatılmaz.
3. **Sonra Faz 7, performans.** Hedef, her iş yükünde C'ye eşit ya da C'den hızlı olmak.
4. **Kullanıcı kararı gereken konular** `docs/DURUM.md` → "Karar bekleyen konular"a yazılır. Çalışma bu yüzden durdurulmaz.

### Koordinasyon (kullanıcı kararı, 2026-12-04; dal kararı güncellendi: 2026-12-23)
- **Koordinatör:** ana oturumdaki ajan. İş yapmaz, işleri alt ajanlara verir. Ajanların sonuçlarını bizzat doğrular, dallarını birleştirme dalı `main`'e birleştirir (`tek-c-yolu` artık kullanılmaz). Tam denetimleri (`d<N>`) ana worktree'de (`main`) koşar. Ortak belgeleri (`docs/DURUM.md`, `docs/YOL_HARITASI.md`, `docs/ACIK_MADDELER.md`, `benchmarks/`) günceller.
- **Alt ajanlar:**
  - Aynı anda en fazla 2 ajan çalışır. Her biri ayrı bir git worktree'de, kendi dalında çalışır; worktree'ler ve dallar `docs/DURUM.md` → "Etkin ajanlar"da listelenir.
  - Ajanlar alt ajan açmaz.
  - İki ajan birbirinin dosyalarıyla çakışmayacak alanlara verilir.
  - Ajanlar ortak belgeleri düzenlemez; paralel düzenleme çakışma doğurur. İlerlemelerini kendi devir notlarına yazarlar.
  - Ajanlar yalnız kendi başlattıkları süreçleri durdurur. Desenle süreç öldürülmez (`pkill`, `killall`, `kill $(pgrep …)`): aynı makinede koordinatörün denetimi ve öbür ajanın koşuları çalışır (2026-12-05'te bir ajan bunu denedi, izin sistemi engelledi).
- **Devir notu:** `docs/devir/<dal>.md`.
  - **Ne zaman:** ajan bağlamı dolmaya yaklaşınca, 6–8 commit'te bir ya da doğal bir duraklama noktasında. Önce bütün işini commit eder, sonra notu yazıp commit eder ve durur.
  - **İçerik:** (1) yapılanlar, commit kimlikleri ve C ile eşitlenen dosyalar; (2) şu anki durum; (3) yarım iş: değişen dosyalar ve sonraki adım; (4) öncelik sırasıyla kalan işler ve atlanan konuların değerlendirmesi.
  - Not kendi başına yeterli olmalı. Koordinatör yeni bir ajanı yalnız bu notla başlatır, ajan kaldığı yerden devam eder.
- **Birleştirme:** koordinatör ajanın dalını kendisi doğrular (ilgili testler, gerekirse tam denetim). Sonra `main`'e birleştirir ve ortak belgelere işler. Yeni ajandan önce worktree dalı `main` ile güncellenir.
- **Tek başına çalışırken:** tek ajan ya da koordinatör kendisi çalışıyorsa aşağıdaki "Bir oturuma nasıl başlanır" adımları olduğu gibi geçerlidir.

### Uzun koşular (kullanıcı kararı, 2026-12-04)
- 10 dakikayı aşan koşular araç zincirinin izlediği arka plan göreviyle başlatılır (Claude Code: Bash `run_in_background`). Böylece görünür olurlar ve bitince bildirim gelir. Tam Tcl koşusu ~70 dk, `cargo test --workspace` ~15 dk sürer.
- İş `&`, `nohup` ya da `disown` ile koparılmaz. Sahipsiz arka plan işi bırakılmaz.
- Bekleme döngüsü yazılmaz (`until …; do sleep …; done`, `while pgrep …`). Bitiş, izlenen arka plan görevinin bildirimiyle beklenir. 2026-12-05'te ajanların bıraktığı dokuz döngü 13 saate kadar açık kaldı; bazıları başka oturumların `cargo test`'ini bekliyordu. Koordinatör her ajan bitince `ps` ile ajandan süreç kalmadığını denetler.
- Uzun koşudan önce ikililer dondurulur (`tools/c-ref/freeze.sh <etiket>` ya da `target/c-ref-runs/bin/<etiket>/`'e kopya). Koşu, derlediği ağacı kullanıyorsa o ağaç koşu bitene kadar değiştirilmez.
- Paralel çalışmada derleme `nice -n 19 -j 4`, Tcl koşuları `JOBS=3` ile yapılır.

### Motorun kaldırılması ve C karşılığı olmayan API'ler
- **Faz 1 kararı (kullanıcı, 2026-12-03):** eski motor tamamen kaldırılır. Böylece C portunun her eksiği hata olarak ortaya çıkar ve o adım C'den yazılır. Ölçüm anahtarı `SQLITERS_NO_ENGINE` bu geçiş için eklendi.
- **C karşılığı olmayan, motora özgü API'ler kaldırılır.** Motorun mutasyon izi (`set_mutation_trace_enabled`) silindi.
- **Hata dönen collation** (`register_fallible_collation`): C'de `xCmp` hata dönemez. Karar bekliyor (`docs/ACIK_MADDELER.md` Y-01, F1.14).
- Test düzeneğinin fonksiyonları, C'nin testfixture'ı gibi bağlantıya `sqlite3_create_function` karşılığıyla kaydedilir.
- **Bellek ve kaynak güvenceleri: Rust'a özgü bellek bütçesi, C'ye hizalı noktalar (kullanıcı kararı, 2026-12-05: "R+").** Önceki "C'nin mantıksal ayırmalarını say" kararının (b) yerine geçer.
  - **Bütçe (`MemBudget`):** bağlantı ve süreç düzeyinde atomik sayaç; soft/hard sınır, C'deki anlamıyla (soft: önbelleği boşalt, hard: `SQLITE_NOMEM`). Sayılan, SQLite verisini tutan gerçek tampon baytlarıdır.
  - **Hata dönebilen ayırma:** veriye bağlı büyüyen her tampon (sayfa önbelleği, kayıt/`Mem` tamponları, sıralayıcı, geçici tablolar, büyük metin/blob) kararlı Rust'ın `try_reserve` ailesiyle ayrılır. Ayrılamazsa süreç durmaz, `SQLITE_NOMEM` döner. Her tampon bütçe payını RAII ile taşır ve Drop'ta iade eder.
  - `unsafe` yok, global ayırıcıya dokunulmaz.
  - **Noktalar C'ye hizalı:** bütçeli ayırma noktaları port'ta C'nin karşılık gelen ayırma yerlerine konur (sayfa ayırma, `sqlite3VdbeMemGrow`, sıralayıcı tamponu, Vdbe …). Böylece `do_faultsim_test` sayıları tuttuğu yerde C ile tutar. Tutmayan yerde C'nin sayısı uydurulmaz; fark bilinçli sapma olarak işaretlenir.
  - **Doğrulama, taklit değil gerçek:**
    1. Kendi bütçeli noktalarımızda "N'inci ayırma başarısız" enjeksiyonu.
    2. Gerçek işletim sistemi sınırlarıyla test: cgroup `MemoryMax` ile bellek; küçük tmpfs ya da loop diskte gerçek `ENOSPC` ile disk dolması. Ölçüt: süreç ölmez, `SQLITE_NOMEM`/`SQLITE_FULL` döner, ardından `integrity_check` temiz.
    3. Aynı senaryolarda C ile güvenlik özelliklerinin karşılaştırılması (hata veriyor mu, veri bozulmadan kalıyor mu), sayıların değil.
  - **Bilinen sınır:** kararlı ve güvenli Rust'ta küçük, sabit ayırmalar (`Box::new`, küçük `Vec`/`String` büyümeleri) hata dönemez. Bellek bulunamazsa süreç durur. Bu yüzden bütçe sınırı gerçek belleğin altında, pay bırakılarak ayarlanır. Verilen güvence: "bütçe ayarlıysa SQLite, sistem belleği tükenmeden önce düzenli `SQLITE_NOMEM` verir; çökmez, veri bozulmaz." Bu, C'nin "her malloc hatası işlenir" güvencesinden zayıftır.
  - **Güvenceleri C düzeyine çıkarma** (küçük ayırmaların da hata dönebilir olması, gerçek OOM'da hiç durmama, kapsamlı OOM/disk hatası incelemesi) uygulama tam çalıştıktan sonraki aşamaya bırakılmıştır: `docs/YOL_HARITASI.md` → Faz G.

### Bilinçli sapmalar ve düşen testlerin incelenmesi (kullanıcı kararı, 2026-12-05)
- Tasarım gereği C'den farklı çıktı veren testler bilinçli sapma listesinde işaretlenir: `docs/SAPMALAR.md` (gerekçeli, insan okur) ve `tools/c-ref/sapmalar.tsv` (koşucu okur). Bir kaydın alanları: dosya, sapma türü, izin verilen fark, gerekçe, karar.
- Sapma türleri:
  - `bellek-sayi`: `do_faultsim_test` alt test sayısı, port'un bütçeli ayırma noktası sayısına bağlı.
  - `bellek-bayt`: bayt değeri ya da eşiği bekleyen kontroller; gerçek bayt sayılır.
  - `limit-uzunluk-ayirici` (kullanıcı kararı, 2026-12-07): `SQLITE_LIMIT_LENGTH` sınırında C'nin kararı ayırıcının gerçek blok boyutuna bağlı (`sqlite3StrAccumEnlarge`'da `nAlloc = sqlite3DbMallocSize`: lookaside yuvası ya da `malloc_usable_size`). Fark yalnız bu ayırıcı payı bandında olabilir: C geçer, port "string or blob too big" ya da tersi. C kuralının ayırıcıdan bağımsız kısmı port edilir; ör. tek eklemede `N+1>mxAlloc` ve `json_group_object`'in sınırda NULL dönmesi.
  - `bellek-adres` (kullanıcı kararı, 2026-12-07): C'nin bellek adresine bakan test kontrolleri, ör. utf16align'da hizasız işaretçi sayacı. Güvenli Rust'ta adres kavramı yok; sayaç taklit edilmez.
  - `c-alt-katman` (kullanıcı kararı, 2026-12-26, `K-2`): `#![forbid(unsafe_code)]` altında C'nin ham `void*` `LOOKASIDE` yuva havuzu (`-DSQLITE_OMIT_LOOKASIDE` eşdeğeri: `lookaside.test` `0/0`, `ptrchng.test` `13/13`) ve ham fonksiyon işaretçili `sqlite3_mutex_methods` değişim tablosu (`!mutex`: `mutex1.test` `0/0`, `mutex2.test` `0/0`) kapsam dışıdır; başarısız alt test yok, uydurma sayaç tutulmaz.
  - Yeni tür ancak kullanıcı kararıyla eklenir.
- Karşılaştırma araçları (`report.py`) işaretli dosyayı ayrı gösterir. **Bir fark yalnız şu koşulda "bilinçli sapma" sayılır:** dosyanın durumu ve başarısız alt testleri izin verilen farkın tanımına tam uyuyor. Örnek: `bellek-sayi` için her iki tarafta da `pass`, başarısız alt test yok, yalnız toplam farklı.
- Tanıma uymayan her fark, işaretli dosyada da olsa, **kodlama hatası kabul edilir ve incelenir**. Örnekler: bir alt test düşüyor, hata metni farklı, veritabanı tutarsız. İnceleme sırası:
  1. Fark sapmanın tanımındaki nedene mi bağlı (ayırma noktası sayısı, gerçek bayt), yoksa başka bir yere mi?
  2. Neden belirlenmeden "sapma" denmez. Sapmanın kapsamı genişletilecekse gerekçesi ve kararı kayda girer.
- Sapma listesi tam eşlik ölçütünden ayrı raporlanır: "C ile eşit", "bilinçli sapma (tanıma uyuyor)", "fark".
- **Kapsam eksikliği sapma değildir (koordinatör kararı, 2026-12-05, kullanıcı kuralının uygulaması):** C'nin ayırma noktalarının henüz bütçeye bağlanmamış olmasından gelen fark tasarım gereği değil, açık iştir. Bu dosyaların kaydı "geçici (kapsam eksik)" durumunda tutulur ve raporda "fark" sayılır. `bellek-sayi` kaydı, ilgili C noktalarının hepsi bağlandıktan sonra kalan fark için kalıcı olur.
- **Hayalet bayt yasak:** bütçe yalnız port'ta gerçekten var olan tamponu sayar. C'de olup port'ta karşılığı olmayan bir tampon için pay tutulmaz. Ya port C'deki gibi gerçek tamponu tutar ve bütçeye bağlar (ör. `BtShared.pTmpSpace`), ya da sayılmaz.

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
