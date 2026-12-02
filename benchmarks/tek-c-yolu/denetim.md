# Tam denetimler — tek C yolu

Her 5–9 kapanan açıkta bir tam denetim yapılır: 1543 Tcl dosyası C ve Rust ile karşılaştırılır, ardından `cargo test --workspace` koşulur. Ölçüt `taban.md`'dir.

## d1 (`1fb8ca6`, 2026-12-02)

- **Kapsam:** F1.1 ve altı trunk düzeltmesinin portu sonrası. Bu düzeltmeler 935f63e, c788573+34a05a3, 3863fd3, e55553e+c143087, ac429ff ve 0ccc01d.
- **Tcl (1367 test koşan dosya):**
  - C ile tam eşit dosya: 812'den (`f11`) 818'e çıktı.
  - Geçen alt test: 705 910'dan 705 933'e çıktı.
  - Düzeltilmiş sayılar: ilk kayıtta 788 → 794 ve 701 858 → 701 881 yazıyordu. 29 dosya, dondurulmuş dizinde `testfixture` eksik olduğu için yanlışlıkla betik hatası sayılmıştı; ayrıntı `taban.md`'de.
  - Gerileme yok. Değişen dosyalar: `unionall3`, `selectE`, `orderby1`, `in7`, `tkt3922` ve `seekscan1` tam geçiyor; `indexA` 152'den 153'e çıktı.
- **`cargo test`:** 84 başarısızlık.
  - Bilinenler: T-01…T-06, Y-01…Y-05, M-11.
  - Yeni iki başarısızlık, ac429ff'nin trunk davranışıyla eskimiş 3.54.1 beklentileriydi; beklentiler trunk C'nin çıktısına çekildi.
    - `c_align_h1b_tests::real_remainder_blob_arithmetic_and_int64_min_affinity`: trunk CLI `integer|integer` verir.
    - `distinct2::test_group_minmax_representative`: trunk testfixture `-9223372036854775808` tamsayısını verir.
- **Ham sonuçlar:**
  - `target/c-ref-runs/d1/` ve `d1.tsv`;
  - `d1-cargo-test.log`;
  - ikililer `target/c-ref-runs/bin/d1-1fb8ca6/`.
