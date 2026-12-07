# Adrese bağlı test kontrolleri: envanter

Durum: R18 (btree-esit 9. tur, 2026-12-07) envanteri. Ajanın yazma araçları sınıflandırıcı hatasıyla düştüğü için belgeyi koordinatör, ajanın raporundaki metinden yazdı. Karar: `bellek-adres` sapma türü (kullanıcı, 2026-12-07; `docs/SAPMALAR.md`).

## Tarama

`grep` ile tarananlar: `src/test*.c`, `ext/**/test*.c`, `tclsqlite.c`. Aranan desenler:
- `SQLITE_PTR_TO_INT`;
- `%p`;
- Tcl'e dönen işaretçi→tamsayı dönüşümleri;
- hizalama denetimleri, `unaligned`;
- adres karşılaştırmaları.

Ardından bu komutları ya da değişkenleri kullanan `.test` dosyaları tarandı.

## Sonuç

Adresin kendisine bakan tek test `utf16align.test`.

| Test | C | Rust (koord-m7) | Ne ölçüyor | Sınıf |
|---|---|---|---|---|
| utf16align-1.2 | geçer | düşer (`got 0`) | `unaligned_string_counter`: `SQLITE_UTF16` harmanlama işlevine verilen işaretçinin tek adresli olması (test1.c:3580-3589) | `bellek-adres` (kalıcı kayıt) |
| utf16align-1.1, 1.3 | geçer | geçer | sayacın 0 kalması; port'ta sayaç hiç artmadığı için geçiş anlamsız, ama gözlenebilir sonuç C ile aynı | eşit |

İşaretçiyi yalnız kimlik olarak kullanan aileler adres gözlemez. Bunlar `bellek-adres` kapsamına girmez:
- mutex (test_mutex.c:321);
- rtreedoc (284 + 43 alt test geçiyor);
- `ptr:%p` adları (test1.c:84);
- trace_v2 (tclsqlite.c:754-795);
- thread.

## `SQLITE_UTF16_ALIGNED`: adres dışı davranış

- **`db collate` yolu:** C ile eşit.
  - Etkin deyim varken yeniden kayıt BUSY veriyor.
  - Yeni ad ile ve boşta yeniden kayıt başarılı (main.c:2930-2933 eşleme, 2957-2967).
- **Adres dışı fark (açık iş):** `add_alignment_test_collations` etkin deyim varken reddedilirse bağlantının hata durumu yazılmıyor.

  | | `errmsg` | `errcode` |
  |---|---|---|
  | C | "unable to delete/modify collation sequence due to active statements" | BUSY |
  | Rust | "another row available" | ROW |

  - Ret `crates/sqliters-tcltest` `harness.rs` ~4213'te `let _ =` ile yutuluyor.
  - Çekirdekteki `create_collation_for_encoding` (`lib.rs`) hata durumunu C'deki gibi yazmalı (main.c `createCollation` → `sqlite3Error`).
  - Hiçbir C testi bu birleşimi sınamıyor; yine de C davranışıdır ve port edilir.
