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
  - Eski motor (`engine.rs`, `compiler.rs`, `fast_read.rs`) kaldırılmaktadır (Faz 1).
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
- **Alt ajanlar.** Kullanıcının kuralı: aynı anda en fazla bir alt ajan çalışır, ajanlar alt ajan açmaz. Paralel derleme gerekiyorsa ayrı git worktree kullanılır. Ajanın işi bitince sonucu bizzat doğrulanır.
- **Sistem paketleri.** `sudo` şifresiz çalışır; gereken paketler kurulabilir. Kurulan paket `docs/REFERANS_C.md`'ye yazılır.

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

1. `git status` ve `git log --oneline -10`. Çalışma ağacı temiz değilse önce `docs/DURUM.md`'deki "yarım iş" notuna bakın.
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
