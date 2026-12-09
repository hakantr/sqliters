# Koordinatör devir notu

Bu not koordinatör oturumunun (ana worktree, dal `tek-c-yolu`) devridir. Kurallar `AGENTS.md`'dedir ("Çalışma düzeni ve kararlar"); burada yalnız anlık durum, yöntem ve sıradaki adımlar var. Yeni koordinatör oturumu önce `AGENTS.md`, `docs/DURUM.md` ve bu notu okur.

## 1. Anlık durum (2026-12-09)

- **Dal:** `tek-c-yolu`. Son kod birleştirmesi `dee94f9` (yetenek R59). Ana ağaç temiz; yalnız izlenmeyen `testdir/` ve `tools/c-ref/__pycache__/` var.
- **C referansı:** trunk `e524460b` (fossil `f7d808fe`, 2026-12-08 20:10:26 UTC).
  - Ana ağacın `sqlite/`'i bu commit'te (detached); `target/sqlite-ref/` bu referansın ikilileri.
  - Eski referans ikilileri `target/sqlite-ref-2da5f515/`'te.
- **Son tam denetim:** d30 (kod `78bc7039`, referans `e524460b`): 1126 dosya C ile tam eşit; sınıflar 1292/2/82/168; `cargo test` 61 hata.
- **Tabanlar** (`target/c-ref-runs/`):

  | Dosya | İçerik |
  |---|---|
  | `taban-c.tsv`, `c-sql.tsv` | C, referans `e524460b` |
  | `koord-t1.tsv`, `koord-t1-sql.tsv` | tek-c-yolu `4855fb9` (d30 + R55/R56 + R58): 1126 tam eşit |
  | `koord-r59.tsv`, `koord-r59-sql.tsv` | tek-c-yolu `dee94f9` (+R59): 1131 tam eşit, sınıflar 1297/2/82/163. **Şu anki taban** |
  | `d30-cargo-fails.txt` | 61 ad; `cargo test` tabanı |

- **d30'dan beri birleşenler:**
  - R55/R56 (`69f78fe`), WAL/pager;
  - R58 (`060e3b2`), referans geçişi;
  - R59 (`dee94f9`), test düzeneği ve üç trunk düzeltmesi.

  Bir sonraki tam denetim d31, 5–9 açık sonra yapılır. Önce referans `origin/master`'a yenilenir (§4).

## 2. Ajanlar

| Worktree | Dal | Tur | Durum |
|---|---|---|---|
| `/home/hakan/github/sqliters-sc` | `paylasim` | R62 (29. tur) | Çalışıyor (2026-12-09 akşam). Bitince sonuç §5'e eklenir |
| `/home/hakan/github/sqliters-ref` | `trunk-denetim` | R61 | Çalışıyor. Bitince sonuç §5'e eklenir |
| `/home/hakan/github/sqliters-wt` | `yetenek` | — | Boş. Son iş R59, birleşti |
| `/home/hakan/github/sqliters-y13` | `y13` | — | Boş |

- **R62 (`paylasim`, başlangıç `c307cf97` = paylasim + tek-c-yolu `19b9f1c8`).** Devir notu `docs/devir/btree-esit.md` "29. tur".
  - İşi, öncelik sırasıyla:
    1. SELECT probe'u ve çoklu prepare sürücüsünü kaldırıp tek `sqlite3Prepare`'a indirmek (prepare.c:690-870);
    2. `Pager::lock_db_file` = `pagerLockDb` (pager.c:1123-1161);
    3. fts3corrupt4 ve e_fts3'te birer alt test;
    4. vakit kalırsa eski yükleyici ve core `schema.rs`.
  - **Birleştirme ölçütü:** hiçbir dosya koord-r59'dan kötü olmamalı. R60 sonunda dört dosya kötüydü: dbstatus2 28/32 (taban 32/32), nolock 14/25 (17/25), fts3corrupt4 147/158 (148), e_fts3 5903 (5904).
  - Ajanın çalışma alanı `scratchpad/ref-b/`: eski oturumun `/tmp/claude-1000/-home-hakan-github-sqliters/4a3a993e-c5d0-42cb-acb5-fe607eed28c6/scratchpad/ref-b/`; etiketler `ref-b-*`. Ana ağacın `tools/c-ref`'ini kullanır.
- **R61 (`trunk-denetim`, başlangıç tek-c-yolu `810de590`).** Devir notu `docs/devir/trunk-denetim.md`; tabloda bir "Sıra" satırı var.
  - **İş (Y-64):** 3.54.1 → `5af112c8` geçişini birinci ebeveyn değişiklik değişiklik denetlemek ve eksikleri port etmek.
  - **Birim listeleri:** `/tmp/claude-1000/-home-hakan-github-sqliters/4a3a993e-c5d0-42cb-acb5-fe607eed28c6/scratchpad/ref-r/y64-{src,ext,shell,testc}.txt`; sırasıyla 326, 155, 88 ve 12 birim. Liste kaybolursa §4'teki `git log` komutlarıyla yeniden üretilir.
  - **Worktree'nin özellikleri:**
    - `sqliters-ref/sqlite`, C deposunun `e524460b`'deki ayrı bir git worktree'si;
    - `sqliters-ref/target/sqlite-ref` kendi C ikilileri;
    - `tools/c-ref/run-one.sh`, `run-all.sh` ve `report.py`'de commit edilmemiş yerel `ROOT=/home/hakan/github/sqliters-ref` değişikliği var. Birleştirmeden önce bu üç dosyanın commit'e girmediği denetlenir.
  - Tabanları kendi `target/c-ref-runs`'ında: koord-t1, taban-c, d30-cargo-fails. Etiketler `ref-r-*`.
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

## 5. Sıradaki adımlar

0. **Kullanıcı talimatı (2026-12-09):** çalışan ajanlar (R61, R62) bitince yeni iş başlatılmaz, beklenir. Kullanıcının bir sonraki talimatıyla buradan devam edilir.
1. **R61 ve R62 sonuçları:** raporlarına göre doğrulanıp birleştirilir (§3). R61, `select.c`/`window.c` ya da çekirdekte paylasim ile çakışabilir; önce hangisi birleşirse öbürünün dalı güncellenir.
2. **Sonraki ajan işleri** (iki ajan sınırı):
   - **`paylasim`:** R62'nin bıraktığı yerden. Probe ve eski yükleyici bitince tek şema deposu birleşir; ardından paylaşımlı önbellek D4–D6 (Y-62, F4.8).
   - **`trunk-denetim`:** Y-64'ün sonraki turu, devir notunun "Sıra" satırından.
   - **Sıradaki açıklar:**
     - Y-65: TEXT değerleri bayt tabanlı (badutf, tkt-3fe897352e, CLI misc004 1210-1223);
     - Y-66: fuzz3 160, swarmvtab, uri ve VFS kayıt defteri, dbpagefault-2, walroshm, mutex, cksumvfs, misc8, dbstatus;
     - Y-63: walfault tam akış, echo vtab okuma işlemi, sqlite_stmt, DEBUG fonksiyonları, VFS kilitleri;
     - Y-60 (fts5/fts3 kalanları), Y-50 (savepoint4), Y-48 (fts3rnd), Y-49, Y-37;
     - expert1, avfs, zipfile;
     - R+ bütçe kapsamı (faultsim sayıları);
     - load_ext ve mem5 (F4.12);
     - CLI misc001, misc004, misc005, zipfile3.
3. **d31:** 5–9 açık sonra; önce referans yenilenir (§4).
