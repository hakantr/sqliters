# Koordinatör devir notu

Bu not koordinatör oturumunun (ana worktree, dal `tek-c-yolu`) devridir. Kurallar `AGENTS.md`'dedir ("Çalışma düzeni ve kararlar"); burada yalnız anlık durum, yöntem ve sıradaki adımlar var. Yeni koordinatör oturumu önce `AGENTS.md`, `docs/DURUM.md` ve bu notu okur.

## 0. Güncel (2026-12-10 04:10, oturum sürüyor)

- **Referans `01d2ef3c`.** **d31 bitti** (`benchmarks/tek-c-yolu/denetim.md`): 1134 tam eşit; kötü 3'ü yeni C testleri (R64 kapatır).
- **Doğrulamalar (taban d31, `target/koord/<etiket>-tcl.log`):**
  - koord-r64: `trunk-denetim` `bebea24d` (R64 + iki reprepare beklentisi). cargo 59 = koord-r61. Tcl sürüyor.
  - koord-r63: `paylasim` `cab9d55e` (R63 + R64). cargo 59. Tcl sürüyor.
  - koord-r65 (`fb4ad891`): cargo 59; Tcl 382 dosyada durduruldu, k2 kapsıyor.
  - k1 (`adebe723`): cargo 62, R66 `c44215aa` sahte CORRUPT; R69 `3fb1cfbe` düzeltti. Tcl koşulmadı.
  - **k2** (`yetenek` `2de82e60` = k1 + trunk-denetim `c2e3e3ca` R69; ikililer `bin/k2-2de82e6`): cargo 59 = koord-r61. Tcl sürüyor (`koord-k2-tcl.log`). Fark çıkarsa dosyayı `bin/r65-fb4ad89` ile tek başına koşup kaynağı ayır.
  - **k3** (`yetenek` `4965f30c` = k2 + paylasim `28cfb5b6` R68; ikililer `bin/k3-4965f30`): cargo 62. R68'in yeni 3 hatası (alter_table_add_column_matches_c: iç içe `pragma_quick_check` "not ported"; group64_strict_without_rowid_pk_scan… 9≠8; invalid_timeout_setter… busy 2≠1) R71'e mesajla verildi. Tcl, r63/r64 bitince koşulacak.
  - **k7** (`yetenek` `41ce291f` = R63–R73; ikililer `bin/k7-41ce291`): cargo 61 = koord-r61 + `cleared_schema_is_loaded_before_snapshot` (R74 `6c7b92f0` düzeltti) + `p1e_identity-1.6` (dalgalı, aşağıda). Tcl sürüyor. Birleştirme bu kesimle; sonra R74 (`d5261618`), R75, R76 ayrı doğrulama (k8).
  - **Dalgalı test:** `tests/phase1_tcl_handle_lifecycle.rs` içindeki testler süreç genelindeki `sqlite_pending_byte`'ı paylaşıyor (p1e_profile-1.3/1.4 1048576'ya çeker); paralel koşuda başka test "lock_geometry conflicts" ya da MISUSE alır (k4 p1e_profile-1.2, k7 p1e_identity-1.6). Kod gerilemesi değil; test yalıtımı sonraki bir tura (dosya içi testleri seri koşmak).
  - **koord-r63/r64/k2 Tcl bitti** (taban d31): r64 iyi 3, r63 iyi 19, k2 iyi 31 (uri 116/116, walroshm, cksumvfs, corruptH, nolock, readonly, fts3ao/misc, fts4unicode, func, fuzz3, regexp2, reprepare …). Kötü görünenler: fts5aj zaman aşımı = yük (tek başına d31 1876 sn, r63 2022 sn, ikisi 52/52), fuzz4 boş = UTC 00-02 kendini atlama (yeniden 9/9), e_fts3 bilinen, dbstatus 2 → 143/145 (iyileşme). **Gerçek gerileme: thread3 1/3** (`sqlthread spawn` içinde MISUSE), R65'ten (`r65-fb4ad89` 1/3, `r63-cab9d55` 3/3); R78'e en öncelikli iş olarak verildi; k7 birleşmesi bunu bekliyor.
  - **k7 Tcl bitti:** d31'e göre iyi 41, kötü 10: altermalloc/mallocH/thread3 (k8'de düzeldi), recoverfault/recoverfault2/temptrigfault yalnız faultsim toplamı (çift hazırlık kalktı, hepsi pass), dbstatus iyileşme, e_fts3 bilinen, walthread-3.t.6 dalgalı, **autoindex1-113** (`sqlite3_log` AUTOINDEX uyarısı yok; k2 90/90, k3 89/90 → R68) R77'ye mesajla verildi. k8 cargo 59 = koord-r61.
  - **k8 birleşti (`0fc4c3a9`):** d31'e göre iyi 43, kötü 5 (açıklı; autoindex1-113 `paylasim` `7d2fcf52`'de). 1155 tam eşit. `paylasim` k8 ile güncellendi (`dc842d9d`), R81 orada. R79 (`trunk-denetim` `875f2505`) ve R77 (`5f200e1a`) k9'da birleşik ölçülecek. Y-68 (kayıt dışı pass/pass toplam farkları, 64 dosya) açıldı; boşalan ilk ajan yerine. pcache2-1.4 kalıcı `bellek-bayt` (SAPMALAR), R80'e bildirildi.
  - **R82 bitti, R84 başladı:** düzenek `sqlite_options` C ile eşlenmemişti (Y-69; `shared_cache` 0 iken port'ta var). Blob G/Ç C'nin imleç yolunda değil (Y-70). Kök 1 (eskimiş deyim ilk adımda SQLITE_SCHEMA) sonraki `paylasim` turuna. k10 = k9 + R81 + R82 + R83 (+ R84).
  - **k9 birleşti (`64ad2eed`):** 1170 tam eşit; kötü 11 yalnız faultsim toplamı. Sıradaki birleşik hal k10 = `tek-c-yolu` + `paylasim` (R81, R83, R85) + `trunk-denetim` (R82, R84); taban koord-k9.
  - Birleştirme sırası: `bebea24d` (koord-r64) → `cab9d55e` (koord-r63) → `2de82e60` (k2; yetenek dalı, R65/R66/R67/R69 içerir). trunk-denetim'in `aa2ea129`'u yalnız belge birleştirmesi; R70 orada sürüyor.
  - e_fts3 5904 → 5903: R67 analizi tamam (OOM dışı 194 alt test C ile aynı, fark 72 OOM döngüsünün sayısı); koşular bitince `sapmalar.tsv`/`SAPMALAR.md`'ye `bellek-sayi` "geçici" kaydı.
- **Ajanlar:** R71 `paylasim` 33. tur (sqliters-sc, `f717c8f3`'ten; önce k3'ün 3 cargo hatası, sonra PRAGMA/VACUUM/ATTACH/vtab/yetkilendirici ve probe'un silinmesi; R68 bitti `28cfb5b6`), R70 FTS3 kuyruğu (sqliters-ref, dal `trunk-denetim`, `aa2ea129`'dan; Y-48 fts3rnd önce). R69 bitti (`c2e3e3ca`). Boş: `yetenek` (k2 orada; sonraki tur swarmvtab, dbpagefault-2, mutex, types3-1.6). R69'un paylasim'e bulduğu üç fark: prepare kuyruğu (eb14d27), `.eqp full` (b895bb3), şema yükleme sarmalı (vtab2-5.3, fkey1-8.3).
- **Kullanıcıya raporlanan:** Y-62 adım 2 R63 ve R67'de başlanmadı (iki tur); R68'de kademeli plan.
- Scratch: `/tmp/claude-1000/s/090254133245/scratchpad/`. Y-64 listeleri: `target/koord/y64/`.

## 1. Anlık durum (2026-12-09 kapanış)

- **Dal:** `tek-c-yolu`. Son kod birleştirmesi `9b8682e` (trunk-denetim R61); ondan önce `dee94f9` (yetenek R59).
  - Ana ağaç temiz; yalnız izlenmeyen `testdir/` ve `tools/c-ref/__pycache__/` var.
  - Bu oturumdan yarım iş, çalışan ajan ya da koşu kalmadı.
- **C referansı:** trunk `e524460b` (fossil `f7d808fe`, 2026-12-08 20:10:26 UTC).
  - Ana ağacın `sqlite/`'i bu commit'te (detached); `target/sqlite-ref/` bu referansın ikilileri.
  - Eski referans ikilileri `target/sqlite-ref-2da5f515/`'te.
- **Son tam denetim:** d30 (kod `78bc7039`): 1126 dosya C ile tam eşit; `cargo test` 61.
- **Son tam koşu (taban):** koord-r61, `9b8682e`'nin birleşik hali: 1137 dosya C ile tam eşit; sınıflar 1303/2/82/157; `cargo test` 59.
- **Tabanlar** (`target/c-ref-runs/`):

  | Dosya | İçerik |
  |---|---|
  | `taban-c.tsv`, `c-sql.tsv` | C, referans `e524460b` |
  | `koord-r61.tsv`, `koord-r61-sql.tsv`, `koord-r61-cargo-fails.txt` | **Şu anki taban** |
  | `koord-r59*`, `koord-t1*` | Öncekiler |
  | `d30-cargo-fails.txt` | 61 ad; d30 tabanı |

  koord-r61 dosyaları `sqliters-wt` ve `sqliters-ref`'in `target/c-ref-runs`'ına da kopyalandı.
- **d30'dan beri birleşenler:**
  - R55/R56 (`69f78fe`);
  - R58 (`060e3b2`), referans geçişi;
  - R59 (`dee94f9`): test düzeneği, bd27afc/fa4cadf/27f8ba8;
  - R61 (`9b8682e`): Y-64 tur 1, 8 trunk değişikliği.

  Açık sayısı d31 eşiğine (5–9) ulaştı. Sonraki oturumda önce referans yenilenip d31 koşulması önerilir (§4).

## 2. Worktree'ler (hepsi boş, ajan yok)

| Worktree | Dal | Hali | Sonraki iş |
|---|---|---|---|
| `/home/hakan/github/sqliters-sc` | `paylasim` | `700edf88` = paylasim `2da873e1` + tek-c-yolu `02940732`. Birleşme derleniyor; tam koşusu yapılmadı | 30. tur: Y-62 (aşağıda) |
| `/home/hakan/github/sqliters-ref` | `trunk-denetim` | = tek-c-yolu `02940732` | Y-64 tur 2 (`docs/YOL_HARITASI.md` F2.16 "Sıra") |
| `/home/hakan/github/sqliters-wt` | `yetenek` | = tek-c-yolu `02940732` | Y-65 ya da Y-66 |
| `/home/hakan/github/sqliters-y13` | `y13` | eski | — |

**Ortak notlar:**
- `sqliters-wt` ve `sqliters-ref`'te `tools/c-ref/run-one.sh`, `run-all.sh` ve `report.py`'de commit edilmemiş yerel `ROOT=<o worktree>` değişikliği var. Ajanlara bu üç dosyayı commit etmemeleri, `git add` ile açık yol vermeleri söylenir. Birleştirmeden önce denetlenir.
- `sqliters-ref/sqlite` C deposunun `e524460b`'deki ayrı bir git worktree'si. `sqliters-ref/target/sqlite-ref` kendi C ikilileri.
- **Ölçüm tuzağı (R62):** `sqliters-sc`'nin `sqlite/`'i ana ağaca sembolik bağ. `cd sqlite/test; ../../target/debug/tclsuite` ana ağacın ikilisini koşar. İkili her zaman mutlak yolla verilir.
- **paylasim (Y-62) iki turda kapanmadı** (R60 kısmen, R62'de 0 satır silindi). Kural gereği kullanıcıya 2026-12-09'da raporlandı.
  - Birleştirmeyi engelleyen dört dosya koord-r59/r61'den kötü: dbstatus2 28/32, nolock 14/25, fts3corrupt4 147/158, e_fts3 5903.
  - Kök: hazırlıkta şema satırları üç kez okunuyor (probe, eski yükleyici, ikinci prefetch).
  - Sıra `docs/devir/btree-esit.md` "29. tur"da:
    1. eski yükleyiciyi `c_checked_rows`'tan beslemek ya da silmek;
    2. probe'u kaldırmak;
    3. `release_schema_cache` erken dönüşleri.
  - Dalda bekleyen kazançlar: `pagerLockDb` (`1e47e4bc`), fuzz3 45002/45002, misc005.sql 3550.
  - Bir sonraki turun ilk adımı: birleşik `700edf88`'in tam koşusunu koord-r61 ile karşılaştırmak.
- **Ajan raporları:** SubagentHandback ile bir kez gelir. Sonrasında yazdıklarını almak için ajana SendMessage ile "SendMessage ile yanıtla" denir.

## 3. Doğrulama ve birleştirme yöntemi

Betikler `target/koord/`'dadır (git dışı, kalıcı):
- `freeze-wt.sh <worktree> <önek>`: derler, ikilileri `target/c-ref-runs/bin/<önek>-<kısa HEAD>/`'e dondurur.
- `verify-tcl.sh <etiket> <ikili dizini> <taban etiketi>`:
  - tam Tcl, JOBS=5, TIMEOUT=3000;
  - backup_ioerr tek başına, TIMEOUT=10800;
  - CLI betikleri;
  - tabanla `cmp.py`, C ile tam eşitlik `eq.py`.
- `verify-cargo.sh <etiket> <worktree>`: `cargo test --workspace`, d30-cargo-fails ile ad karşılaştırması.
- `cmp.py taban.tsv yeni.tsv`: WORSE ve better satırları.
  - Betik hatasından "fail"e geçen dosya geçen sayısı artsa da WORSE görünür. Bu durumda geçen sayısı ve alt testler ayrıca okunur.
- Örnek: `d30tcl.sh`, `d30cargo.sh`, `refbuild.sh`, `refbase.sh`.

**Birleştirme adımları:**
1. Ajanın worktree'sinde `git status`: yerel `ROOT` değişikliği dışında temiz olmalı. Commit'ler okunur; C satır referansı var mı, beklenti dosyası değişiklikleri C çıktısıyla doğru mu (C ikilisiyle bir örnek koşulur).
2. `freeze-wt.sh`, ardından `verify-cargo.sh` ve `verify-tcl.sh`. İkisi ayrı izlenen arka plan görevi olarak (`run_in_background`) başlatılır.
3. Taban koord-r59 (ya da daha yenisi). Kötüleşen dosya varsa önce tek başına yeniden koşulur (disk yükü). Gerçekse ajana geri verilir.
4. `git merge --no-ff <commit>` ile `tek-c-yolu`'na birleştirilir. Mesaj doğrulama sonuçlarını içerir.
5. Belgeler güncellenir:
   - `docs/DURUM.md`: "Son birleştirme" ve ajan tablosu;
   - `benchmarks/tek-c-yolu/denetim.md`;
   - gerekiyorsa `docs/ACIK_MADDELER.md` ve `docs/YOL_HARITASI.md`.
6. Yeni turdan önce ajanın dalı `tek-c-yolu` ile birleştirilir ve derlenir.

**Uyarılar:**
- Makinede aynı anda en fazla iki ajan.
- Disk yükünden zaman aşımı yaygındır: fts3rnd, backup_ioerr, walfault ve fsync'li dosyalar. Tek başına yeniden koşmadan "kötüleşti" denmez.
- fuzz4 00:00–02:00 UTC arası kendini atlar.
- Ana ağacın `sqlite/bld-test/testfixture`'ı `target/sqlite-ref/testfixture`'dan 41. baytta farklı. Araçlar ikincisini kullanıyor; neden incelenmedi, büyük olasılıkla derleme yolu.

## 4. Referans yenileme (d31 öncesi)

1. Hiçbir ajan ya da koşu `sqlite/test` kullanmıyorken `git -C sqlite fetch origin`, ardından `git log e524460b..origin/master`.
2. Yöntem d30'daki gibi: ayrı worktree'de (`sqliters-ref` ya da yenisi) `sqlite/`, C deposunun yeni commit'te bir git worktree'si olur.
   - `target/koord/refbuild.sh`: C ikilileri;
   - `target/koord/refbase.sh`: C tabanı.
   - Aradaki commit'ler tek tek tabloya dökülür (`docs/YOL_HARITASI.md` F2.x) ve port edilir.
   - Rust kaynak kimliği: `crates/sqliters-types/src/limits.rs`, `crates/sqliters-ext/src/fts5.rs`.
   - Test manifesti: `tests/sqlite_test_manifest.json`.
   - **C çıktısını kodlayan beklenti dosyaları** (`crates/sqliters-codegen/src/explain_cases.txt` vb.) yeni C'den yeniden üretilir (Y-64 dersi).
3. Ana ağaç geçişi d30'daki gibi:
   - eski `target/sqlite-ref` → `target/sqlite-ref-<eski>`;
   - `taban-c`/`c-sql` arşivlenir (`taban-c-<eski>`);
   - `sqlite/` yeni commit'e alınır.
4. Y-64 birim listelerini yeniden üretmek için (C deposunda):

   ```
   git log --reverse --first-parent --format='%h %ad %s' --date=short 5752022..5af112c -- src ':!src/shell.c.in' ':!src/treeview.c' ':!src/test*.c' ':!src/os_win*'
   git log --reverse --first-parent --format='%h %ad %s' --date=short 5752022..5af112c -- ext/fts5 ext/fts3 ext/rtree ext/session ext/misc ext/recover ext/rbu ext/intck
   git log --reverse --first-parent --format='%h %ad %s' --date=short 5752022..5af112c -- src/shell.c.in
   git log --reverse --first-parent --format='%h %ad %s' --date=short 5752022..5af112c -- 'src/test*.c'
   ```

## 5. Sıradaki adımlar (yeni oturum buradan başlar)

1. **Referans ve d31:**
   - `git -C sqlite fetch origin` ve `git log e524460b..origin/master`.
   - Yeni commit varsa §4'teki gibi referans yenilenir, commit'ler tabloya dökülüp port edilir, d31 koşulur (`target/koord/d30tcl.sh` ve `d30cargo.sh` örnek).
   - Yoksa d31, `9b8682e` üzerinde koord-r61 ile aynı sayılır; tam denetimin `cargo test` ve CLI kısmı koord-r61'de yapıldı.
2. **İki ajan turu (en fazla iki):**
   - **`paylasim` 30. tur (öncelik):**
     1. `700edf88`'in koord-r61'e göre tam koşusu;
     2. Y-62 sırası: eski yükleyici → probe → erken dönüşler. Hedef, dbstatus2, nolock, fts3corrupt4 ve e_fts3'ün tabana dönmesi.

     Ardından paylaşımlı önbellek D4–D6 (F4.8) ve trunk 8500373/10c4e66 (sanal tablo gölge tablo kilitleri).
   - **`trunk-denetim` tur 2:** F2.16 "Sıra"sı: belirlenmedi 20 → `y64-ext` → `y64-shell` → `y64-testc`. Ayrıca trunk 0a4a0aa (`isInit` sayfa denetimi, corruptH).
     - Birim listeleri `/tmp/claude-1000/-home-hakan-github-sqliters/4a3a993e-c5d0-42cb-acb5-fe607eed28c6/scratchpad/ref-r/y64-*.txt`'te. /tmp temizlenmişse §4'teki komutlarla yeniden üretilir; yeni turda ajana yeni scratch dizini verilir.
3. **Sonra:**
   - Y-65: TEXT bayt tabanlı. Port'ta `Value::RawText` ve `raw_utf8_text()` kısmen var. badutf, tkt-3fe897352e, misc004.sql.
   - Y-66: swarmvtab, uri ve VFS kayıt defteri, dbpagefault-2, walroshm, mutex, cksumvfs, misc8, dbstatus.
   - Y-63; Y-60, Y-50, Y-48, Y-49, Y-37; expert1, avfs, zipfile.
   - R+ bütçe kapsamı; load_ext/mem5 (F4.12); CLI misc001/misc004/misc005/zipfile3.
