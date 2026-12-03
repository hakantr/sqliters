# `sqlite/test/*.sql` CLI test betikleri: ilk ölçüm (2026-12-03)

C'nin `testrunner.tcl`'i (`add_sql_jobs`) bu 25 dosyayı CLI ile koşar: `sqlite3 DOSYA`. Her dosya `.testcase`/`.check` kullanır ve sonunda "N tests run with M errors" yazar. Bu dosyalar `tools/c-ref/run-all.sh` listesinde yoktu; d1–d7 denetimleri bunları kapsamıyordu.

Ölçüm: `target/sqlite-ref/cbin/sqlite3` ile `target/debug/sqliters` (commit `ace35cc`). Her ikisi de boş bir geçici dizinde çalıştırıldı, dosya yolu argüman olarak verildi.

| Dosya | C | Rust |
|---|---|---|
| clierrors.sql | 9 / 0 hata | 9 / 0 hata |
| complete_sql.sql | 23 / 0 | 23 / 4 |
| dblwidth-a.sql | 4 / 0 | 4 / 0 |
| dotcmd01.sql | 55 / 0 | özet yok |
| dump.sql | 1 / 0 | 1 / 0 |
| fkey08.sql | 33 / 0 | özet yok |
| fkey09.sql | 1 / 0 | özet yok |
| fptest01.sql | 17 / 0 | 13 / 0 |
| havingtowhere.sql | 50 / 0 | 45 / 19 |
| if.sql | 73 / 0 | 8 / 7 |
| import01.sql | 16 / 0 | 1 / 0 |
| imposter1.sql | 1 / 0 | 1 / 0 |
| intck01.sql | 2 / 0 | 2 / 0 |
| misc001.sql | 40 / 3 | 38 / 22 |
| misc002.sql | 226 / 18 | özet yok |
| misc003.sql | 108 / 0 | özet yok |
| misc004.sql | 185 / 6 | 149 / 101 |
| misc005.sql | 16 / 3 | 28 / 13 |
| modeA.sql | 135 / 4 | özet yok |
| negzero.sql | özet yok | 4 / 3 |
| overflow1.sql | 6 / 0 | 4 / 1 |
| regexp1.sql | 3 / 0 | 3 / 0 |
| sha1.sql | 16 / 0 | 16 / 5 |
| vt100-a.sql | 3 / 0 | 3 / 0 |
| zipfile3.sql | özet yok | özet yok |

C'nin kendi hataları (misc001/002/004/005, modeA) ve özetsiz dosyaları (negzero, zipfile3) büyük olasılıkla referans CLI'ın derleme seçeneklerinden gelir: testrunner CLI'ı kendi yapılandırmasıyla derler (`--unsafe-testing`, `dualrep()` gibi test fonksiyonları). Önce bu doğrulanmalıdır (F5.6).
