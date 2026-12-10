# Koordinatör devir notu

Bu not koordinatör oturumunun (ana worktree, dal `tek-c-yolu`) devridir. Kurallar `AGENTS.md`'dedir ("Çalışma düzeni ve kararlar"); burada yalnız anlık durum, yöntem ve sıradaki adımlar var. Yeni koordinatör oturumu önce `AGENTS.md`, `docs/DURUM.md` ve bu notu okur.

## 0. Güncel (2026-12-10 akşam, oturum kapanışı: kullanıcı oturumu tmux'a taşıyor)

- **Kullanıcı kararı (2026-12-10):** oturum SSH altında tmux'suz çalışıyordu; terminal kapanınca bütün ajanlar ve koşular ölür. Ajanlar bitince yeni ajan başlatılmadı; kullanıcı oturumu `tmux new -s sqliters` + `claude --continue` ile taşıyıp devam notu verecek. Yeni oturum buradan başlar (§5).
- **`tek-c-yolu`** = k9 birleştirmesi `64ad2eed` + belgeler (son `90940df5` ve sonrası). **1170 dosya C ile tam eşit** (koord-k9). Son tam denetim d31 (1134).
- **k10** (`yetenek` `56afef91` = `tek-c-yolu` k9 + `paylasim` `d586eeeb` (R81, R83, R85) + `trunk-denetim` `e5cd0bf1` (R82, R84); ikililer `bin/k10-56afef9`):
  - `cargo test` bitti: 63 (`koord-k10-cargo-fails.txt`). koord-k9'a göre düzelen 2 (`interrupted_prepare_…`, `private_temporary_attachment_…`), yeni 4: `c_reference_3_54_1_and_phase1_3_manifest`, `phase6_gate_1_capability_and_manifest_audit`, `phase7_gate_1_capability_crate_dag_and_manifest_audit`, `test_gate2_1_c_sqlite_3541_reference_and_phase2_manifest`. Dördü de R84'ün `sqlite_options` = test_config.c değişikliğinden: eski elle yazılmış tabloyu (`shared_cache` false, `incr_vacuum` satırı) doğruluyorlar; beklenti C testfixture'ın dizisine göre güncellenmeli (C dökümü `target/koord/arac/c-opts.txt`).
  - **Tam Tcl, oturum yeniden başlarken 892/1544 dosyada öldü** (`target/c-ref-runs/koord-k10/` yarım). k10 yeniden koşulmaz: doğrudan k11 kurulur (§5).
- **Birleşmeyi bekleyen ajan işleri:**
  - `paylasim` `386bf45c` (R87, `56afef91` üstüne): iç içe hazırlık dış hazırlığın şema nesnelerini görüyor (R77'nin üç engeli kapandı; Y-62), `sqlite_stat1` ayrı okuma işleminde. G/Ç 10 senaryonun 9'unda = C. 419 hedefli dosyada kötüleşen yok.
  - `trunk-denetim` `20298cc5` (R86, `e5cd0bf1` üstüne): paylaşımlı btree'de başarısız ikinci aşama commit'i (incrvacuum_ioerr betik hatası kapandı), blob G/Ç C'nin imleç yolunda (Y-70), düzenek `malloc_common.tcl`'yi yüklüyor (~36 dosyada ioerr/full/cantopen enjeksiyonu ilk kez). Görünür olan açıklar: fuzzerfault 224/238, unionvtabfault 590/606 (modül önekli G/Ç iletisi).
- **Bu oturumda birleşenler:** k8 (`0fc4c3a9`, 1155), k9 (`64ad2eed`, 1170). Ajan turları R79-R87 (ayrıntı `docs/DURUM.md` ajan tablosu, `docs/devir/btree-esit.md` 37-41. tur, `docs/devir/trunk-denetim.md` Tur 7-11).
- **Kullanıcıya raporlananlar:** Y-67 ikinci denemede kapanmadı (DURUM "Karar bekleyen konular"; öneri: iki dar tura bölmek).
- **Sapma kayıtları:** Y-68 ile 28 dosya `bellek-sayi` geçici (R84 ad karşılaştırması + koordinatörün sıkı denetimi; dbpagefault/walfault G/Ç farkı yüzünden alınmadı). R86'nın `malloc_common` düzeltmesinden sonra bu dosyaların bir kısmı bellek dışı enjeksiyon da koşuyor: k11'den sonra yeniden denetlenmeli.
- **Kalıcı araçlar `target/koord/arac/`** (eski scratch `/tmp/claude-1000/s/090254133245/` artık bu oturumun değil, silinebilir):
  - `kilit/nl.sh 3|5|7 c|rs OUTDIR` (BIN=tclsuite dizini): kilit sırası günlükleri; nl3 ve nl5 C ile aynı olmalı, nl7 farkı ≤ 22 satır (k10 tabanı).
  - `cmp-r84.py`, `cmpall-r82.py`: alt test adı karşılaştırması (Rust tarafı `RS_ENV="SQLITERS_TEST_NAMES=1"` ile koşulur; betiklerdeki yollar düzenlenmeli).
  - `c-opts.txt`/`rs-opts.txt`/`zz_opts.test`: `sqlite_options` dökümü.

## 0a. Yeni oturum (2026-12-10 akşam, tmux içinde)

- **Oturum tmux'a taşındı.** Önceki oturumun k10 Tcl koşusu sahipsiz kalmıştı; süreç grubu ve `timeout` çocukları PID ile durduruldu. k10 yerine k11 (`yetenek` `0c896954` = k10 + R87 + R86) ölçülüyor.
- **k11:** cargo 72, yani k10'a göre +9. Hepsi codegen birim testlerinde `vtab_tests::*` paniği: `sqliteint.rs:2309` `lend_schema_back` expect (R87). Düzeltme R90'da. Tam Tcl koşusu sürüyor (taban koord-k9).
- **Ajan turları:** R88 (trunk-denetim `d22edc6f`) ve R89 (paylasim `eb197727`) bitti, birleşmediler. R90 (paylasim: eski katalog ve yükleyicinin kaldırılması, ardından shared8) ile R91 (trunk-denetim: WAL exclusive shm kilitleri, dbstatus pager baytları) çalışıyor.
- **Sıradaki birleşik hal:** k12 = k11 + R88 + R89, sonra R90/R91.
- **Disk temizliği (kullanıcı isteği):** `/home/hakan/github` ayrı bir 838G btrfs disk; %97 doluydu, %40'a indi.
  - Silinenler:
    - 124 eski dondurulmuş ikili. `bin/`'de yalnız `k11-0c89695`, `d31-df2a503` ve `r90a/b/c` kaldı; eski koşuların `.tsv` ve ham çıktıları duruyor.
    - `sqliters-y13` worktree'si. `btree-esit` birleşmişti, dal duruyor.
    - `sqliters-wt`'de `cargo clean` ve ana ağacın `target/debug`'ı.
    - `target/perf-work/f2a7b86…` altındaki `target/` ve `bin/`. KAYIT.md ve `res/` duruyor.
    - Eski `c-ref-runs/tmp/run-*`.
  - Ajanlar bitince `sqliters-sc` ve `sqliters-ref`'te de `cargo clean` yapılacak.
  - `sqltest/artifacts` (7G, harici Python paketi, inceleme bekliyor) bırakıldı.
  - **Kapsam yalnız sqliters.** Öbür projelere dokunulmaz (kullanıcı).

## 0b. k13 birleşti, d32 planı (2026-12-10 gece)

- **`tek-c-yolu` = k13 birleştirmesi `1102db8f`:** 1204 dosya C ile tam eşit, cargo 59. dbstatus 4.x `bellek-bayt` kalıcı.
- **Çalışanlar:**
  - R97 (`trunk-denetim`, taban `285de3ba` = R95): önbellek taşma sırası, ioerr2-3 okuma sırası.
  - R98 (`paylasim`, taban `e27f1608` = R96): ATTACH sonrası şema önbelleği, tek C bayrağı, eski katalog.
  - R95 ve R96 bitti, k13'e girmedi.
- **Değişiklik (R97 bitince):** yenileme hazırlığı ana ağaca dokunmadan trunk-denetim worktree'sinde yapılabildiği için R99 hemen başlatıldı. R99 sırasıyla:
  - `target/koord/ref32.sh` ile C ikililerini ve C tabanını `sqliters-ref`'te üretir;
  - F2.18 tablosunu çıkarıp eksikleri port eder;
  - PRNG tüketim noktalarını eşler.
  Ana ağaç geçişi (ref31-main.sh gibi bir `ref32-main.sh`) k14 koşusu bittikten sonra, paylasim ajanının koşusu yokken yapılır. paylasim'in koşuları ana ağacın `sqlite/test`'ini kullanır.
- **d32 planı (ilk hali):** R97 ve R98 bitince yeni ajan başlatma.
  1. k14 = k13 + trunk-denetim (R95, R97) + paylasim (R96, R98).
  2. Referansı yenile. `origin/master` 6 commit önde (`28836e0` 2026-12-10):
     - `13c5b82`: sum() 128 bit tamsayı;
     - `bb8de29`: reverse_unordered_selects ve SF_OrderByReqd;
     - `dba2ea5`: CLI `.parameter`;
     - `51bbafa`: CLI `.help` metni;
     - `28836e0`: vec1 assert;
     - `a736bec`: MSVC uyarıları.
     C ikililerini yeniden derle, C tabanını yeniden koş (§4), commit tablosunu çıkar.
  3. Eksikleri trunk-denetim ajanına port ettir.
  4. d32'yi koş (k14 + port).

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

## 2. Worktree'ler (ajan yok)

| Worktree | Dal | Hali | Sonraki iş |
|---|---|---|---|
| `/home/hakan/github/sqliters-wt` | `yetenek` | `56afef91` (k10 birleşik hal) | k11 birleştirmesi burada |
| `/home/hakan/github/sqliters-sc` | `paylasim` | `386bf45c` = k10 + R87 | 42. tur (§5) |
| `/home/hakan/github/sqliters-ref` | `trunk-denetim` | `20298cc5` = `e5cd0bf1` + R86 | Tur 12 (§5) |
| `/home/hakan/github/sqliters-y13` | `y13` | eski | — |

**Ortak notlar:**
- `sqliters-wt` ve `sqliters-ref`'te `tools/c-ref/run-one.sh`, `run-all.sh`, `report.py`'de commit edilmemiş yerel `ROOT=<o worktree>` değişikliği var; ajanlar commit etmez, `git add`'e açık yol verir.
- `sqliters-sc`'nin `sqlite/`'i ana ağaca sembolik bağ; ikili her zaman mutlak yolla verilir.
- Ajan brieflerine eklenen kurallar: dalı yeniden yazma yok (R83 `filter-branch` kullandı); test beklentisi yalnız C testfixture gösterimiyle değişir; sonuçları görmeden rapor yok.
- **Ajan raporları:** SubagentHandback ile bir kez gelir.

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

0. **Kullanıcının devam notunu bekle.** Oturum tmux içinde değilse uzun koşu başlatma (`echo $TMUX`).
1. **k11:** `sqliters-wt`'de `yetenek` `56afef91` üstüne `paylasim` `386bf45c` ve `trunk-denetim` `20298cc5` birleştirilir (`--no-ff`, `grep -iE 'ÇAKIŞMA|CONFLICT'`, `git status` UU denetimi), `cargo check --workspace --tests`, sonra arka planda `freeze-wt.sh … k11`, `verify-cargo.sh koord-k11`, `verify-tcl.sh koord-k11 <bin> koord-k9`. Beklenen: cargo'da 4 manifest testi (yukarıda) dışında koord-k9'a göre yeni ad yok; Tcl'de fuzzerfault/unionvtabfault (R86'nın görünür kıldığı açık) ve faultsim toplam değişimleri dışında kötüleşme yok. Temizse `tek-c-yolu`'na birleştirilir; Y-68 kayıtları yeniden denetlenir (`report.py classify taban-c koord-k11`).
2. **Ajan turları (en fazla iki; önce dallar k11 ile güncellenir):**
   - **`trunk-denetim` Tur 12:** 4 manifest/capability testinin beklentisi C testfixture'a göre (R84 kaynaklı); fuzzerfault/unionvtabfault modül önekli G/Ç iletisi; sysfault fstat sayısı; pagerfault/dbpagefault/walfault enjeksiyon sayılarının yeniden ölçümü; dbstatus 147/153 (shared cache ile ortaya çıktı); sharedA-2.4 (`sqlthread spawn`); `stmtvtab` (önce core'da bağlantının deyim kayıt defteri, sonra ext/misc/stmt.c).
   - **`paylasim` 42. tur:** `integrity_check` G/Ç farkı (`check_pragma_runs_once` işlemi önceden açıyor), `authorize`/`progress` geri çağrılarında ödünç verme, `Source::Refs`, 12 `c_prepare_diagnostic` ön denemesi, B listesi (`schema-tek.md` §11, `.schema` metriği 171), shared8 (şema BtShared'a ait olmalı), ioerr yineleme kayması (ioerr-6, ioerr-16; R85), savepoint4 3728 (C 3402).
3. **Sonra:** Y-63 (sayfa önbelleği çıkarma sırası: incrvacuum_ioerr-2, ioerr2-4.3; crash, interrupt), Y-67 üçüncü deneme (iki dar tur, kullanıcı kararı bekleniyor), Y-65 (bayt tabanlı TEXT), mutex katmanı/alternatif pcache (karar bekliyor), Y-60, Y-50, Y-49, Y-37.
4. **d32:** 5-9 kapanan açıkta bir; öncesinde `git -C sqlite fetch origin` ve `git log 01d2ef3c..origin/master`, yeni commit varsa §4'teki gibi referans yenilenir.
