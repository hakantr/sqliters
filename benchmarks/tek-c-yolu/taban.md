# Taban ölçüm — tek C yolu başlangıcı (2026-12-02)

Bu tablo, Faz 1'in "gerileme yok" ölçütüdür. Her dosya için ölçüt, iki eski hattan iyi olanıdır (`docs/YOL_HARITASI.md` F1.15).

## Koşu

| | |
|---|---|
| Rust kaynağı | `775194a` (ikililer `target/c-ref-runs/bin/taban-775194a/`) |
| C referansı | trunk `5af112c8`, 3.55.0; testfixture `--all --debug --memsys5` |
| Koşucu | `tools/c-ref/run-all.sh` (`dadbaed`); 1543 dosya: `sqlite/test` + `sqlite/ext` |
| Süre | C 8 dk (10 iş); Rust varsayılan yol 61 dk, `SQLITERS_VDBE_EXEC=1` 52 dk (10–12 iş, debug derleme) |
| Ham sonuç | `target/c-ref-runs/taban-{c,rs,rsv}/` ve `.tsv` özetleri |

C'nin `tester.tcl` `finalize_testing`'i kendini de bir test sayar (`set nTest [incr_ntest]`). Bu fazlalık C toplamından düşülmüştür (`report.py`).

## C'nin kendi durumu

1543 dosyadan:
- 1367'si en az bir test koşuyor (1 819 802 alt test). 1363'ü tam geçiyor.
- 166'sı C'de de test koşmuyor: Windows'a özgü, derlemede olmayan özellikler, sürücü dosyaları.
- 10'u sonuç satırı üretmiyor: `alias`, `memleak`, `soak`, `qrf04`, `recover`, `win32*`.
- C'de başarısız olan 4 dosya:
  - `shell7` (12/15) ve `shellB` (63/66): C testfixture PATH'teki düz CLI'yı kullanıyor.
  - `expert1` (124/125).
  - `fts5corrupt3` (2015/2021).

Rust karşılaştırması bu 1367 dosya üzerinden yapılır.

## Rust, C'ye göre

| Sınıf | `rs` (motor) dosya | `rsv` (C yolu) dosya | C alt testi (`rsv` sınıfında) |
|---|---|---|---|
| C ile tam eşit | 779 | 812 | 505 790 |
| Geçiyor ama C'den az alt test koşuyor | 95 | 98 | 353 244 |
| Geçiyor, C'den fazla alt test | 6 | 6 | 10 675 |
| Başarısız alt test var | 175 | 140 | 168 369 |
| Betik hatası (dosya yarıda kesiliyor) | 85 | 85 | 214 853 |
| Zaman aşımı (1500 s) | 7 | 6 | 119 669 |
| Hiç test koşmuyor (SKIP) | 218 | 218 | 446 717 |
| Sonuç yok | 2 | 2 | 485 |
| **Geçen alt test toplamı** | **592 371** | **705 910** | C: 1 819 802 |

> **Düzeltme (2026-12-02):** İlk sürümde dondurulmuş ikili dizininde (`target/c-ref-runs/bin/<etiket>/`) `testfixture` yoktu. tclsuite, çok süreçli ve kabuk testlerinde bu ikiliyi kendi dizininden başlatıyor; bu yüzden 29 dosya (`savepoint`, `pragma3`, `wal*`, `lock*`, `schema3`, `busy2`, `fts5multiclient`…) yanlışlıkla "betik hatası" sayıldı. Eksik ikili eklenip bu dosyalar yeniden koşuldu ve yukarıdaki sayılar düzeltildi. Eski sayılar: C ile tam eşit 755/788, geçen 588 319/701 858. Dondurma artık `tools/c-ref/freeze.sh` ile yapılıyor.

Başlıca bulgular:
- **Tam eşit dosyalar.** En az bir hatta C ile tam eşit olan 818 dosya var. Yalnız motor hattında eşit olan 6 dosya: `in7`, `orderby1`, `seekscan1`, `selectE`, `tkt3922`, `unionall3`. Bunlar Faz 1'de C yolunun kapatacağı ilk farklar.
- **Hiç koşmayan dosyalar** özellik eksikliğidir ve `docs/OZELLIKLER.md` ile örtüşür:
  - `test/` altında 220 dosya. İlk sıradakiler: fts3/fts4 (95), shared cache (9), crash (8), thread (6), snapshot (6), analyze/skipscan (STAT4), walsetlk, notify (unlock_notify), ioerr, atomic, zipfile, wherelimit (UPDATE_DELETE_LIMIT), scanstatus, cursorhint, loadext.
  - `ext/vec1` (54), `ext/rbu` (45), `ext/session` (44), `ext/recover` (14).
- **Betik hatası ve zaman aşımı.** Bu iki sınıf 340 bin C alt testini tutuyor. Nedenleri çoğunlukla eksik koşucu komutları ve hata enjeksiyonu (`docs/ACIK_MADDELER.md` H-01/H-02).

Dosya dosya liste: `taban-dosyalar.md`. İki hatta da C ile tam eşit olmayan 620 dosyayı içerir.
