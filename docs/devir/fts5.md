# Devir notu: dal `fts5` (worktree sqliters-wt), d27 FTS5 farkları

Başlangıç: dc4af13a (= tek-c-yolu).

## 1. Yapılanlar (commit, C dosyası:satır)

| Commit | Kök neden | Dosyalar |
|---|---|---|
| 7ccb8214 | Dış içerik tablosu tarama/arama ve rank argüman deyimleri FROM_DDL ile hazırlanır (fts5_storage.c:202, fts5_main.c:1221; select.c:6477) | fts5content 91/91 |
| c94895e7 | ConfigLoad rank/secure-delete/insttoken'ı sıfırlar (fts5_config.c:1065-1082); bInsttoken ile bInsttokenQuery ayrıldı (fts5_main.c:1532,1674; fts5_index.c:6997) | fts5config 86/86 |
| d791be0a | secure-delete contentless_delete=1'de reddedilir (fts5_config.c:1030); DeleteAll cookie okur/artırır (fts5_storage.c:877,904) | fts5secure9 24/24 |
| 074a34d3 | fts5AuxResultError (fts5_aux.c:111) ve integrity taramasının prepare mesajı (fts5_storage.c:210) | fts5error 8/8 |
| 63468cbe | Eşleşmeyen NEAR düğümü tüm cümle poslist'lerini temizler (fts5ExprNearTest sonu) | fts5near 31/31 |
| d88df915 | xBestIndex: rowid '=' omit edilmez (fts5_main.c:75), LIKE/GLOB abUnindexed denetimi (66) | fts5simple 89/89, fts5trigram 173/173 |
| 4fa103dc | core: CREATE VIRTUAL TABLE'dan sonra xSavepoint(iSvpt-1) (vtab.c:806-821) | fts5savepoint 12/12 |
| 8053d852 | fts5SegIterSeekInit `bDlidx && iPg==iTermLeafPgno` (fts5_index.c:2791); TokendataIterNext -> fts5MultiIterNextFrom (7515) | fts5tokendata 53/53 |
| 5a9adeb6 | bTokenizeError (fts5_main.c:151,1328,1499,1987,2142,2157,2199; fts5_storage.c:604,648,967,1164) + contentless_unindexed locale content tablosu (fts5_storage.c:168,387,1142) | fts5tokfail 1296 geçer, fts5unindexed2 53/53 |
| 1a5f24fc | tcltest: `sqlite_orig` komutu (tester.tcl:114) | fts5fault6 sonuna kadar koşar |

## 2. Kapsam bulguları

- **fts5interrupt (379 vs C 438):** betik `progress 1` ile i. VDBE adımında keser; INSERT için C 232, Rust 200 adım; COMMIT için C 202, Rust 175. Tek tek deyim tick sayıları (progress 1, pgsz=40, 4 satır bekleyen): BEGIN 3/3; INSERT#1 C 62, Rust 50; INSERT#2 C 49, Rust 44; INSERT#3 C 148, Rust 138; COMMIT C 87, Rust 80 (betik scratch'te pc.tcl). Fark, fts5'in iç deyimlerinin (%_content/%_docsize/%_data yazımları) Rust'ta `shadow_insert_row`/`shadow_replace_blob` gibi doğrudan host çağrılarıyla VDBE adımı üretmeden çalışmasından geliyor. Interrupt denetimi kendisi doğru yerde; eksik olan adım sayısı. Çözüm core/vdbe tarafında (bu host yardımcılarının C'nin program adımı sayısını ilerletmesi ya da gerçek hazır deyim) ve bu dalın kapsamı dışında. Karar gerekir.
- **fts5fault6 (289 vs 15947), fts5tokfail (1296 vs 5824):** hata dönmeyen/ bütçeye bağlı olmayan ayırma noktalarının sayısı; tüm alt testler geçiyor, yalnız faultsim sayısı farklı ("kapsam eksik"). C'nin ek ayırma noktaları için enstrümanlı testfixture çıkarılmadı (bağlam bütçesi).
- **fts5bigtok (300 vs C 286):** hata değil. Betik `rnd` ile rastgele terim üretir, alt test sayısı koşudan koşuya değişir (terim sayısı kadar).
- C'de yeni olup portta bilinçli taşınmayanlar: `sqlite3Fts5IndexSync` bInSync özyineleme koruması (fts5_index.c:7110) ve fts5SavepointMethod'daki `pzErrmsg` erken dönüşü (fts5_main.c:3131); core iç içe xSavepoint'i Locked ile atladığı için gerekmedi, doğrulanmadı.

## 3. Doğrulama

Etiketler (target/c-ref-runs): ref-f-1..8 hedef dosyalar; ref-f-9 + ref-f-9b = geniş liste (88 dosya bitti, kalan ~450 dosya süre yetmediği için DURDURULDU; liste scratch'te l9.txt); ref-f-10 fts3/fts4 (değişmedi); ref-f-sql CLI betikleri (27/27 d27-sql ile aynı). 88 dosyada d27'ye göre gerileme yok. fts5fault1/3/7/8/A/E/I sayıları d27'den düşük görünür ama koordinatörün 23:15 ikilisi de aynı sayıyı verir (benim değişikliğim değil). Tam cargo test --workspace: 62 başarısız ad, d27'nin 63'ünün alt kümesi + 1 yeni (fts5_query_plans_..., test eski C davranışını kodluyordu, düzeltildi); iki ad (fts5_rebuild_delete_all_external_content_512, fts5_locale_tables_write_the_file_c_writes) artık geçiyor.

## 4. Kalan işler
1. fts5interrupt adım sayısı (yukarı).
2. fts5fault6/tokfail faultsim sayıları, fts5 ayırma noktalarının R+ bütçesine bağlanması.
3. fts3/fts4 farkları (bu dalın görevi değildi): fts3ao, fts3corrupt4, fts3misc, fts4content, fts4unicode.
