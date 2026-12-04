# Bilinçli sapmalar

Bu dosya, tasarım kararı gereği C SQLite'tan farklı çıktı veren testleri listeler. Kurallar `AGENTS.md` → "Bilinçli sapmalar ve düşen testlerin incelenmesi" bölümündedir. Koşucunun okuduğu karşılığı `tools/c-ref/sapmalar.tsv`'dir.

Bir fark ancak kaydın "izin verilen fark" tanımına tam uyuyorsa bilinçli sapma sayılır. Tanıma uymayan her fark, işaretli dosyada da olsa, kodlama hatası kabul edilir ve incelenir.

## Sapma türleri

| Tür | Neden | İzin verilen fark | Karar |
|---|---|---|---|
| `bellek-sayi` | `do_faultsim_test` her başarısız ayırma için bir alt test üretir; port'un bütçeli ayırma noktası sayısı C'nin malloc sayısıyla her yerde aynı değildir | Her iki tarafta `pass`, başarısız alt test yok; yalnız toplam alt test sayısı farklı | 2026-12-05, R+ |
| `bellek-bayt` | Bütçe gerçek tampon baytlarını sayar, C'nin malloc boyutlarını değil | Yalnız kaydında adı geçen, bayt değeri ya da eşiği karşılaştıran alt testler farklı | 2026-12-05, R+ |

## Kayıtlar

Henüz kayıt yok. Bellek bütçesi hattı ilerledikçe, her kayıt gerekçesiyle eklenir.

| Dosya | Tür | İzin verilen fark | Gerekçe | Eklendiği commit |
|---|---|---|---|---|
