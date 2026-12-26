# Bilinçli sapmalar

Bu dosya, tasarım kararı gereği C SQLite'tan farklı çıktı veren testleri listeler. Kurallar `AGENTS.md` → "Bilinçli sapmalar ve düşen testlerin incelenmesi" bölümündedir. Koşucunun okuduğu karşılığı `tools/c-ref/sapmalar.tsv`'dir.

Her kaydın bir durumu vardır (`sapmalar.tsv` altıncı sütun): `kalıcı` ya da `geçici`. Kapsam eksikliği sapma değildir (AGENTS.md "Kapsam eksikliği sapma değildir"): C'nin ilgili ayırma noktaları henüz bütçede değilse oluşan sayı farkı açık iştir, kayıt `geçici` tutulur ve koşucu bunu "fark (kapsam eksik)" olarak raporlar, asla "bilinçli sapma" olarak değil. Bir kayıt `kalıcı` ancak dosyanın ilgili bütün C noktaları bütçeye alındıktan sonra, kalan fark Rust'ın ayırma yapısındaki gerçek bir farkla açıklanabiliyorsa olur; açıklama kayda yazılır. Hayalet bayt yasaktır: bütçe yalnız port'un gerçekten tuttuğu tamponları sayar.

Bir fark ancak kalıcı kaydın "izin verilen fark" tanımına tam uyuyorsa bilinçli sapma sayılır. Tanıma uymayan her fark, işaretli dosyada da olsa, kodlama hatası kabul edilir ve incelenir.

## Sapma türleri

| Tür | Neden | İzin verilen fark | Karar |
|---|---|---|---|
| `bellek-sayi` | `do_faultsim_test` her başarısız ayırma için bir alt test üretir; port'un bütçeli ayırma noktası sayısı C'nin malloc sayısıyla her yerde aynı değildir | Her iki tarafta `pass`, başarısız alt test yok; yalnız toplam alt test sayısı farklı | 2026-12-05, R+ |
| `bellek-bayt` | Bütçe gerçek tampon baytlarını sayar, C'nin malloc boyutlarını değil | Yalnız kaydında adı geçen, bayt değeri ya da eşiği karşılaştıran alt testler farklı | 2026-12-05, R+ |
| `limit-uzunluk-ayirici` | `SQLITE_LIMIT_LENGTH` sınırında C'nin `sqlite3StrAccumEnlarge` kararı (printf.c:1221) `nAlloc = sqlite3DbMallocSize(...)` değerine bağlı: lookaside yuvası (varsayılan 1200 bayt) ya da sistem ayırıcının `malloc_usable_size`'ı. Port'ta lookaside ve ayırıcı boyut sınıfı yok; bunları saymak hayalet bayt olur | Yalnız kaydında adı geçen alt testler, yalnız sonuç uzunluğu sınırın ayırıcı payı bandındayken: C geçer, port "string or blob too big" ya da tersi. Başka çıktı ya da hata farkı tanım dışıdır. C kuralının ayırıcıdan bağımsız kısmı port edilir: tek eklemede `N+1>mxAlloc` TOOBIG, `json_group_object`'in sınırda NULL dönmesi (Y-29) | 2026-12-07, kullanıcı |
| `bellek-adres` | Test, C'nin bellek adreslerine bakıyor (ör. harmanlama işlevine verilen metin işaretçisinin tek adresli olması). Güvenli Rust'ta adres kavramı yok; port işleve çözülmüş metin verir | Yalnız kaydında adı geçen, adres ya da hizalama sayan alt testler | 2026-12-07, kullanıcı |
| `c-alt-katman` | `#![forbid(unsafe_code)]` altında C'nin ham `void*` `LOOKASIDE` yuva havuzu (`-DSQLITE_OMIT_LOOKASIDE` eşdeğeri) ve ham C fonksiyon işaretçili `sqlite3_mutex_methods` değişim tablosu (`!mutex`) kapsam dışıdır; hayalet sayaç tutulmaz | Her iki tarafta başarısız alt test yok (`0` hata); Rust alt test geçiş/toplam sayısı kayıttaki `passed/total` değerine tam eşit (`0/0` veya `13/13`) | 2026-12-26, kullanıcı (`K-2`) |

## Kayıtlar

Makine tarafından okunan tam liste `tools/c-ref/sapmalar.tsv`'dedir (dosya başına bir satır). Koşucu: `python3 -I tools/c-ref/report.py classify taban-c <etiket>`.

| Dosyalar | Tür | İzin verilen fark | Gerekçe | Eklendiği commit |
|---|---|---|---|---|
| **geçici** — 112 `*fault*`/`malloc*` ve enjeksiyon kullanan dosya (liste: `sapmalar.tsv`; 2026-12-10'da Y-68 ile 28 dosya eklendi: R84'ün ad karşılaştırmasında enjeksiyon dışı bütün alt test adları C ile aynı, ör. `malloc`, `mallocB..H`, `altermalloc`, `fkey_malloc`, `e_fts3`, `fts3snippet`, `fts3malloc`, `multiplex`, `quota`; dbpagefault ve walfault G/Ç enjeksiyonu adları da farklı olduğu için alınmadı (Y-63); ör. `exprfault`, `indexfault`, `fts5fault1..I`, `recoverfault`, `wherefault`, `windowfault`, `sessionfault*`: session'ın bütün ayırma noktaları bağlı, kalan fark çekirdekte; R35 C çağıran kaydı) | `bellek-sayi` | Her iki tarafta `pass`, başarısız alt test yok; yalnız `do_faultsim_test` alt test toplamı C'den az | Port'un bütçeli ayırma noktaları yalnız sayfa önbelleği sayfaları, pager/btree geçici sayfası ve sıralayıcı kayıtlarıdır (`membudget.rs`). C her `sqlite3Malloc`'ta hata enjekte eder; küçük sabit ayırmalar kararlı güvenli Rust'ta hata dönemez (AGENTS.md "Bilinen sınır", Faz G). Sayı uydurulmaz. | 4fb1f319 |

Bir dosya bu listeye ancak şu üç koşul birlikte sağlanırsa girer: (1) iki tarafta `pass`, (2) başarısız alt test yok, (3) Rust toplamı C'nin altında ve dosya enjeksiyon kullanıyor. Bu koşullardan biri bozulursa dosya "fark" olarak raporlanır ve incelenir.

`limit-uzunluk-ayirici` için henüz kayıt yok: Tcl paketinde bu banda düşen alt test bulunursa adıyla kayda girer. `bellek-bayt` için henüz kayıt yok: `dbstatus` (SCHEMA_USED/STMT_USED/LOOKASIDE, bayt değeri bekleyen alt testler) ve `dbstatus2` şu an `script-error`/`fail` durumunda; bütçe şema ve deyim tamponlarını saymadığı için bu alt testler bütçe genişletilene kadar düşer. Düşen alt testler adlarıyla bildirilip kayda girmeden "sapma" sayılmaz.

## Kalıcı kayıtlar (2026-12-05, 843cef9c)

| Dosya | Tür | İzin verilen fark | Açıklama (Rust'ın ayırma yapısındaki gerçek fark) |
|---|---|---|---|
| `pcache2.test` | `bellek-bayt` | yalnız `pcache2-1.4` | C `BtShared.pTmpSpace` için bir sayfa önbelleği yuvası alır (`btree.c:2912`, `sqlite3PageMalloc`); port hücreleri yerinde kurar, böyle bir tamponu yoktur (hayalet bayt yasak), kullanımdaki yuva 13 yerine 12. Dosyanın öteki C noktaları bütçede. |
| `dbstatus.test` | `bellek-bayt` | yalnız `dbstatus-4.0.1`, `4.1.1`, `4.2.1`-`4.2.4` | `SQLITE_DBSTATUS_CACHE_USED(_SHARED)` `sqlite3MallocSize(pPager)`'ı ekler. Bu, C'de Pager, PCache, dosya nesneleri ve yol adlarını tutan tek ayırmadır (pager.c:4953-4966, 6945). Port, pager'ın gerçekten sahip olduğu baytları sayar: Pager değeri, dosya nesneleri, `PathBuf` kapasiteleri, sayfa tamponu ve önbellekteki sayfalar (R91 `05bc684f`). Ana pager 6440 bayt, C'de 4568. Sayfa başı terim ve paylaşım bölmesi (status.c:264-282) C ile aynı; kalan fark yapı yerleşiminden gelir. Kalıcı (koordinatör, 2026-12-10, `bellek-bayt` tanımı içinde). |
| `utf16align.test` | `bellek-adres` | yalnız `utf16align-1.2` | Test, `SQLITE_UTF16` (hizasız) harmanlama işlevine sayfadaki kaydın tek adresli işaretçisinin verildiğini `unaligned_string_counter` ile sayar (test1.c:3588 `1&PTR`). Port işleve çözülmüş metin verir; adres yok, sayaç 0 kalır. Kullanıcı kararı 2026-12-07. |
| `lookaside.test` | `c-alt-katman` | `0/0` (`ifcapable !lookaside`) | Güvenli Rust'ta C'nin ham `void*` lookaside bellek havuzu yoktur (`-DSQLITE_OMIT_LOOKASIDE` ile aynı davranış); hayalet sayaç uydurulmaz. Kullanıcı kararı 2026-12-26 (`K-2`). |
| `ptrchng.test` | `c-alt-katman` | `13/13` (`ifcapable !lookaside` alt kümesi) | Lookaside dışı 13 işaretçi/değer değişimi alt testinin tamamı C ile eşit geçer; 6 lookaside alt testi C'nin `-DSQLITE_OMIT_LOOKASIDE` derlemesi gibi atlanır. Kullanıcı kararı 2026-12-26 (`K-2`). |
| `mutex1.test` | `c-alt-katman` | `0/0` (`ifcapable !mutex`) | Güvenli Rust `std::sync::Mutex` kullanır; çalışma anında ham C fonksiyon işaretçili `sqlite3_mutex_methods` tablosu değiştirilmez (`sqlite_options(mutex)=0`). Kullanıcı kararı 2026-12-26 (`K-2`). |
| `mutex2.test` | `c-alt-katman` | `0/0` (`ifcapable !mutex`) | `mutex1.test` ile aynı gerekçe (`sqlite_options(mutex)=0`). Kullanıcı kararı 2026-12-26 (`K-2`). |

## Bilinçli veri güvenliği düzeltmeleri (upstream C açık hataları, kullanıcı kararı 2026-12-26 `K-8.1`)

- **`U-B01` (FTS5 `contentless_unindexed=1` + `UNINDEXED` sütunu yokken `RENAME`/`DROP`):** C SQLite trunk (`755bcffd`) `fts5_storage.c` içinde `%_content` gölge tablosu oluşturulmadığı hâlde `RENAME` sırasında olmayan `ft_content` tablosunu yeniden adlandırmaya çalışıp `SQL logic error` verir ve `DROP TABLE ft` sırasında kullanıcının önceden oluşturduğu ilgisiz `ft_content` tablosunu sessizce siler. Kullanıcı kararı (`K-8.1` Seçenek B, 2026-12-26) gereğince `sqliters` gerçek `%_content` gölge tablosu varlık koşulunu denetler (hiçbir C testini bozmaz, `.db` dosya biçimine etkisi `0`'dır; upstream reprosu `docs/upstream/hata-istek-listesi.md` `U-B01`'dedir).
- **`U-B02` (`U6`), `U-B03` (`U7`), `U-B04` (`U5`/`U1`):** C'de indeks bozulması, `SIGABRT` veya sonsuz kilitlenme (*deadlock*) üreten tanımsız iç içe yeniden giriş durumlarında `sqliters` tanımlı hata (`SQLITE_MISUSE` / çakışma hatası) döndürür (`a9bdf73`, `253ae86c`; kullanıcı kararı `K-8.1`, 2026-12-26).

