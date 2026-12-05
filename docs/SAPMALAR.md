# Bilinçli sapmalar

Bu dosya, tasarım kararı gereği C SQLite'tan farklı çıktı veren testleri listeler. Kurallar `AGENTS.md` → "Bilinçli sapmalar ve düşen testlerin incelenmesi" bölümündedir. Koşucunun okuduğu karşılığı `tools/c-ref/sapmalar.tsv`'dir.

Her kaydın bir durumu vardır (`sapmalar.tsv` altıncı sütun): `kalıcı` ya da `geçici`. Kapsam eksikliği sapma değildir (AGENTS.md "Kapsam eksikliği sapma değildir"): C'nin ilgili ayırma noktaları henüz bütçede değilse oluşan sayı farkı açık iştir, kayıt `geçici` tutulur ve koşucu bunu "fark (kapsam eksik)" olarak raporlar, asla "bilinçli sapma" olarak değil. Bir kayıt `kalıcı` ancak dosyanın ilgili bütün C noktaları bütçeye alındıktan sonra, kalan fark Rust'ın ayırma yapısındaki gerçek bir farkla açıklanabiliyorsa olur; açıklama kayda yazılır. Hayalet bayt yasaktır: bütçe yalnız port'un gerçekten tuttuğu tamponları sayar.

Bir fark ancak kalıcı kaydın "izin verilen fark" tanımına tam uyuyorsa bilinçli sapma sayılır. Tanıma uymayan her fark, işaretli dosyada da olsa, kodlama hatası kabul edilir ve incelenir.

## Sapma türleri

| Tür | Neden | İzin verilen fark | Karar |
|---|---|---|---|
| `bellek-sayi` | `do_faultsim_test` her başarısız ayırma için bir alt test üretir; port'un bütçeli ayırma noktası sayısı C'nin malloc sayısıyla her yerde aynı değildir | Her iki tarafta `pass`, başarısız alt test yok; yalnız toplam alt test sayısı farklı | 2026-12-05, R+ |
| `bellek-bayt` | Bütçe gerçek tampon baytlarını sayar, C'nin malloc boyutlarını değil | Yalnız kaydında adı geçen, bayt değeri ya da eşiği karşılaştıran alt testler farklı | 2026-12-05, R+ |

## Kayıtlar

Makine tarafından okunan tam liste `tools/c-ref/sapmalar.tsv`'dedir (dosya başına bir satır). Koşucu: `python3 -I tools/c-ref/report.py classify taban-c <etiket>`.

| Dosyalar | Tür | İzin verilen fark | Gerekçe | Eklendiği commit |
|---|---|---|---|---|
| **geçici** — 81 `*fault*`/`malloc*` dosyası (liste: `sapmalar.tsv`; ör. `exprfault`, `indexfault`, `fts5fault1..I`, `recoverfault`, `wherefault`, `windowfault`) | `bellek-sayi` | Her iki tarafta `pass`, başarısız alt test yok; yalnız `do_faultsim_test` alt test toplamı C'den az | Port'un bütçeli ayırma noktaları yalnız sayfa önbelleği sayfaları, pager/btree geçici sayfası ve sıralayıcı kayıtlarıdır (`membudget.rs`). C her `sqlite3Malloc`'ta hata enjekte eder; küçük sabit ayırmalar kararlı güvenli Rust'ta hata dönemez (AGENTS.md "Bilinen sınır", Faz G). Sayı uydurulmaz. | 4fb1f319 |

Bir dosya bu listeye ancak şu üç koşul birlikte sağlanırsa girer: (1) iki tarafta `pass`, (2) başarısız alt test yok, (3) Rust toplamı C'nin altında ve dosya enjeksiyon kullanıyor. Bu koşullardan biri bozulursa dosya "fark" olarak raporlanır ve incelenir.

`bellek-bayt` için henüz kayıt yok: `dbstatus` (SCHEMA_USED/STMT_USED/LOOKASIDE, bayt değeri bekleyen alt testler) ve `dbstatus2` şu an `script-error`/`fail` durumunda; bütçe şema ve deyim tamponlarını saymadığı için bu alt testler bütçe genişletilene kadar düşer. Düşen alt testler adlarıyla bildirilip kayda girmeden "sapma" sayılmaz.

## Kalıcı kayıtlar (2026-12-05, 843cef9c)

| Dosya | Tür | İzin verilen fark | Açıklama (Rust'ın ayırma yapısındaki gerçek fark) |
|---|---|---|---|
| `pcache2.test` | `bellek-bayt` | yalnız `pcache2-1.4` | C `BtShared.pTmpSpace` için bir sayfa önbelleği yuvası alır (`btree.c:2912`, `sqlite3PageMalloc`); port hücreleri yerinde kurar, böyle bir tamponu yoktur (hayalet bayt yasak), kullanımdaki yuva 13 yerine 12. Dosyanın öteki C noktaları bütçede. |
| `zeroblob.test` | `bellek-bayt` | yalnız `zeroblob-7.5` | `sqlite3_bind_zeroblob`: ana makine bağlı parametreleri açılmış `Value` olarak tutar; yazmaçtaki kopya, C'nin hiç ayırmadığı 450000 baytlık sıfır kuyruğunu tutar. Dosyanın öteki başarısızlıkları bellekle ilgili değil, dosya bu yüzden "fark" kalır. |

