# SQLITE_LIMIT_LENGTH: karar noktaları envanteri, C/Rust ölçümü ve `limit-uzunluk-ayirici` bandı

Durum: 9. tur (`btree-esit`). Kullanıcı kararı (2026-12-07, `docs/DURUM.md`): yeni sapma türü `limit-uzunluk-ayirici`; C kuralının ayırıcıdan
bağımsız her kısmı port edilir, yalnız ayırıcı-bağımlı bant taklit edilmez (hayalet bayt yasak).

## 1. Mekanik envanter

Komut (kaynak dizini `sqlite/`): `grep -nE 'SQLITE_LIMIT_LENGTH|mxAlloc|SQLITE_TOOBIG|sqlite3DbMallocSize|sqlite3StrAccumEnlarge|setStrAccumError' src/*.c ext/*/*.c`
(test*.c hariç): **134 satır** (`wc -l`), dosya başına (core dosyalar): printf.c 31, vdbemem.c 18, func.c 16, vdbeapi.c 14, vdbe.c 10, vdbeaux.c 6, main.c 4,
json.c 3, build.c 3, prepare.c 2, malloc.c 2, utf.c/tokenize.c/rowset.c/expr.c/vdbetrace.c 1'er; uzantılar: regexp.c 5, fileio.c 4,
fts3_expr.c 3, spellfix.c 2, base64/base85/amatch/vfstrace.c 1'er. Aşağıdaki tablo bunları **karar noktalarına** indirger (yorum/assert/
`szMalloc` muhasebesi satırları çıkarıldı: vdbemem.c:80-81, 264-285, 434, 1053, 1387, 1477, utf.c:407, vdbeaux.c:194, expr.c:1977, rowset.c:133,
malloc.c:359/415 karar vermez).

Sınıflar: **D** = deterministik, tam port edilmeli; **A** = ayırıcı-bağımlı (`nAlloc = sqlite3DbMallocSize`), `limit-uzunluk-ayirici` bandı;
**D+A** = karar iki parçalı (D kısmı port edilir, A kısmı bant).

| # | Karar noktası | C kaynağı | Kural | Sınıf | Rust durumu |
|---|---|---|---|---|---|
| 1 | `StrAccum` büyütme | printf.c:1221-1256 | `szNew=nChar+N+1`; `szNew+nChar<=mx` ise `szNew+=nChar`; `szNew>mx` → TOOBIG; sonra `nAlloc=DbMallocSize(zNew)` | **D+A**: ret kuralı D; `nAlloc` A (1256) | `printf.rs` `Acc::room` (bu tur: D kısmı birebir; `nAlloc=szNew`) |
| 2 | `append`/`appendchar`/`EnlargeIfNeeded` | printf.c:1268-1302, 839 | `nChar+N>=nAlloc` ise Enlarge | D+A (nAlloc'a göre çağrılıp çağrılmadığı A) | aynı |
| 3 | printf geçici tampon | printf.c:163-172 (`printfTempBuf`) | `n>nAlloc && n>mxAlloc` → TOOBIG; tamsayı `n=precision+10(+precision/3)` (508-514) | D (`nAlloc=0` ilk dönüşüm) / A (önceki metin büyütme blokları) | **düzeltildi** (bu tur) |
| 4 | printf kayan nokta tamponu | printf.c:659-669 | `szBufNeeded=max(e2,0)+prec+width+10`; `+nChar>=nAlloc` ise Enlarge | D+A | **düzeltildi** |
| 5 | `%z` genişletme | printf.c:863-873 | `nAlloc=DbMallocSize(bufpt)` | A | yalnız C-içi (`%z` SQL'den kullanılamaz) |
| 6 | `sqlite3_str_new` / `sqlite3VMPrintf` / `sqlite3MPrintf` | printf.c:1460-1488 | `mx = db ? aLimit[LENGTH] : SQLITE_MAX_LENGTH`; VMPrintf `zBase[70]`, `mx=aLimit[LENGTH]` | D+A | `sqlite_printf` `MX_ALLOC`=1e9 (db'siz); bkz. #19 |
| 7 | `printf()`/`format()` SQL | func.c:329 | `StrAccumInit(&str, db, 0, 0, aLimit[LENGTH])` (nAlloc=0) | D+A | **düzeltildi** (`sqlite_printf_limited`) |
| 8 | `contextMalloc` | func.c:522-535 | `nByte>aLimit[LENGTH]` → `sqlite3_result_error_toobig` (`randomblob`, `char`, `unhex`...) | D | eşit (ölçüldü) |
| 9 | `quote()` | func.c:1174, 1321 | blob: tek `Enlarge(nBlob*2+4)`, `nChar=0` → `2n+5>mx` → TOOBIG | D | **düzeltildi** |
| 10 | `replace()` | func.c:1584-1586 | `nOut-1>aLimit[LENGTH]` → TOOBIG | D | eşit |
| 11 | `zeroblob()` | func.c:1730-1732 | `n>aLimit[LENGTH]` → TOOBIG | D | eşit |
| 12 | `group_concat`/`string_agg` | func.c:2303-2304, 2397 | `mxAlloc=aLimit[LENGTH]` her adımda, boşalınca 0; birleştirme StrAccum üzerinden | D+A | band (bkz. §3) |
| 13 | `hex()` | func.c hexFunc (`n*2+1`) | `sqlite3_result_text64` büyüklük denetimi | D | eşit |
| 14 | `concat`/`concat_ws`/`\|\|` | vdbe.c:1899 (OP_Concat `nByte>L` → too_big); `concat()` func.c (StrAccum) | OP_Concat D; `concat()` D+A | D / D+A | eşit (ölçüldü) |
| 15 | JSON metin büyütme | json.c:586-604 (`jsonStringGrow`) | `nUsed+N>mx+1` → `sqlite3_result_error_toobig(p->pCtx)`, JSTRING_ERR; `nTotal` kırpılır; JSONB muaf | D | **düzeltildi** (toplu işlevler); skaler JSON işlevleri sonuç denetimiyle eşit |
| 16 | `json_group_object/array` bitirme | json.c:5144-5145, 5278-5286 | `}`/`]` **2 bayt** (`,2`) eklenir; nesnede `pCtx` henüz eski adım bağlamı → hata eski bağlama gider, sonuç NULL | D | **düzeltildi** (L+1, L+2 NULL) |
| 17 | `sqlite3VdbeMemSetStr`/`SetText` | vdbemem.c:1331-1358, 1442-1451 | `nByte>aLimit[LENGTH]` → TOOBIG | D | eşit |
| 18 | `sqlite3VdbeMemTooBig` | vdbemem.c:1168-1174 | `n(+nZero)>aLimit[LENGTH]` | D | eşit |
| 19 | `sqlite3NestedParse` metni | build.c:312-323 | `sqlite3VMPrintf` (zBase 70, mx=L) sıfır dönerse `rc=TOOBIG` | **A** (kanıt §4) | **bant**; Rust metni hiç sınırlamıyor |
| 20 | `sqlite3UniqueConstraint` ileti | build.c:5636 | `errMsg` StrAccum mx=L | D+A | uygulanmadı: ileti uzunluğu L'den küçük kalmadıkça görünmez (ölçülmedi) |
| 21 | sonuç yazma | vdbeapi.c:405-440 (`setResultStrOrError`), 449-467, 691-693 (`result_zeroblob64`), 717-723 | `n>aLimit[LENGTH]` → TOOBIG | D | eşit |
| 22 | bind | vdbeapi.c:1810 (`bindText`), 2038 (`bind_zeroblob64`) | `nData>aLimit[LENGTH]` → TOOBIG | D | eşit (`.parameter set`) |
| 23 | OP_String8 | vdbe.c:1486-1501 | `p1>aLimit[LENGTH]` → too_big | D | eşit |
| 24 | OP_MakeRecord | vdbe.c:3863 | `nByte+nZero>aLimit[LENGTH]` → too_big | D | eşit (insert-* ölçüldü) |
| 25 | OP_Column / `vdbeColumnFromOverflow` | vdbe.c:756, 3352, 3395 | `len>aLimit[LENGTH]` → TOOBIG | D | eşit |
| 26 | OP_Rowid? (`n>aLimit`) | vdbe.c:6347 | `n>(u32)aLimit[LENGTH]` | D | ölçülmedi |
| 27 | `sqlite3_limit` | main.c:3076-3104 | LENGTH alt sınır `SQLITE_MIN_LENGTH`=30 | D | eşit (limit.test) |
| 28 | SQL uzunluğu | prepare.c:808, tokenize.c:649 (`SQLITE_LIMIT_SQL_LENGTH`) | `nBytes>mxSqlLen` → "statement too long" | D | eşit (ölçüldü) |
| 29 | VDBE `halt` TOOBIG | vdbeaux.c:3394-3442 | TOOBIG geri almayı atlar (salt-okunur) | D | `take_length_limit_hit` yolu var |
| 30 | uzantılar | fileio.c:243-262 (`readfile`), base64/base85.c:231/291 (`SQLITE_LIMIT_LENGTH` kullanır), spellfix.c:2495/2809, amatch.c:1327, fts3_expr.c:790/876/1076 | kendi kuralları, `StrAccum` yok | D | ölçülmedi (uzantı betikleri gerekir) |
| 31 | `sqlite3_str_*` C API | printf.c:1471 (`sqlite3_str_new`), vdbeapi.c:783-789 | yalnız C'den erişilir (CLI'dan değil) | D+A | CLI'dan sınanamaz; kural #1-2 ile aynı kod |
| 32 | CLI | shell.c.in | `StrAccum` kullanmaz; `ShellText` kendi kuralı | - | n/a |

Toplam: 32 karar noktası (tablodaki satır sayısı); sınıflar yaklaşık: D 20, D+A 8, A 2 (#5, #19), n/a 1 (#32); #14 ve #30 karışık.

## 2. Ölçüm düzeneği

Betikler (scratch): `/tmp/claude-1000/-home-hakan-github-sqliters/4a3a993e-c5d0-42cb-acb5-fe607eed28c6/scratchpad/ref-r/limgen.py` (168 durum),
`limrun.py`, `limscan.py` (59 işlev ailesi × `limit-9 … limit+3`). C: `target/sqlite-ref/cbin/sqlite3`; Rust: `target/debug/sqliters`.
Her durum: `.limit length N` + tek `SELECT length(<ifade>)`; işlev aileleri: printf (`%s`, 2/3 parça, genişlik, `%.Nc`, `%0Nd`, `%N.1f`,
`%0Nx`, `%q/%Q/%w`, sabit biçim), `format`, `||`, `concat`, `concat_ws`, `replace` (eşit/büyüyen), `hex`, `quote` (metin/blob), `zeroblob`,
`randomblob`, `char`, `substr`, `lower/upper`, `CAST`, `group_concat/string_agg` (1/2/3 satır, ayırıcı, çok satır, pencere), `json_quote/array/object/set/insert/
pretty/patch/remove/replace/each`, `jsonb_array`, `json_group_array/object` (tek/çok satır/pencere/jsonb), `.parameter set` (bind), `INSERT`
(metin/blob/iki sütun), `UPDATE ... ||`, DDL asgari-L taraması.

### 2.1 İlk durum (düzeltmeden önce), L = 200/500/1000/1500/3000, `-lookaside` varsayılan ve `0 0`

| Aile | L-9…L+3'te fark | Sınıf |
|---|---|---|
| `printf('%0Nd')`, `%N.1f`, `%0Nx` | n ∈ [L-9, L-1]: C TOOBIG, Rust sonuç (L=1000: 991…999) | **D** (printf.c:171, 508-514, 659-669) |
| `quote(zeroblob)` (2n+3 ∈ {L-1, L}) | C TOOBIG, Rust sonuç | **D** (func.c:1174) |
| `json_group_object` T=L+1, L+2 | C NULL, Rust hata | **D** (json.c:5278-5286) |
| `printf('%Ns','x')` N=L, `printf('%.Nc')` N=L | C sonuç, Rust TOOBIG | **A** (T==L, ≥2 ekleme) |
| `group_concat` 3 satır / çok satır / pencere T=L | C sonuç (L=500, 1500), Rust TOOBIG | **A** |
| `.parameter set` (L=200) | C "no such table: temp.sqlite_parameters" | **A** (#19) |
| DDL asgari-L (`CREATE TABLE`: C 121, Rust 31; `ALTER RENAME`: 142 vs 33 …) | bkz. §4 | **A** |

Diğer 50+ aile (printf %s tek/çok parça, `||`, `concat`, `replace`, `hex`, `zeroblob`, `randomblob`, `char`, `substr`, `CAST`, JSON skaler,
`json_group_array`, bind, insert/update, SQL uzunluğu, sınır doğrulaması) **bütün L ve lookaside ayarlarında eşit**.

### 2.2 Düzeltmelerden sonra (aynı 168 + 59 aile × 6 L × 2 lookaside)

Kalan fark yalnız band kayıtlarıdır (§3): `printf-pad`, `printf-c`, `gc-3`, `gc-many`, `gc-window` T==L; DDL asgari-L (§4).
`json_group_*` için ek tarama: 8 aile × L ∈ {100,500,1000,3000} × T ∈ [L-26, L+7] = **1088 durum, fark 0**.

## 3. Bandın kesin tanımı (`report.py` adlandırılmış alt test kuralı için)

`nAlloc` yalnız **bir sonraki** `sqlite3StrAccumEnlarge` çağrısının yapılıp yapılmadığını belirler (printf.c:1280-1302: `nChar+N>=nAlloc`).
Red kararı her zaman `szNew>mx` ile verilir (D). Ayırıcının verdiği fazla blok (`nAlloc>szNew`: lookaside yuvası 1200/128 B ya da
`malloc_usable_size` yuvarlaması) bazı Enlarge çağrılarını **atlatır**; böylece D'nin reddedeceği durum geçer.

Band, aşağıdakilerin hepsi doğruyken ve yalnız o zaman:

1. Sonuç **StrAccum ile üretilen** bir değerdir (printf/format, group_concat/string_agg, concat/concat_ws, `sqlite3VMPrintf` kullanan iç metinler, `quote`, `char`...), JSON/OP_Concat/zeroblob/replace/bind **değil** (onlar D).
2. Sonuç uzunluğu T, `T == SQLITE_LIMIT_LENGTH` (sonuç denetimi `n>L` TOOBIG yalnız T>L'yi reddettiği için T>L her iki tarafta da hata; kuralın görünür etkisi T==L'dir).
3. Metin **en az iki eklemeyle** oluşur ya da tek eklemede önceki büyütme fazla blok bıraktı (tek eklemede `N+1>mx` D'dir: `printf('%s', 'x'*L)` her iki tarafta TOOBIG).
4. Ayırıcı `szNew` ≥ `L+1` blok verdi: ilk `Enlarge`'in `szNew ≤ L` istediği durumda blok boyutu `≥ L+1`: lookaside açıkken `L+1 ≤ 1200` (varsayılan; L<1200) ya da `malloc_usable_size(szNew) ≥ L+1` (glibc: yuvarlama 8/16 B; ölçülen L=1500, `-lookaside 0 0`: 1504).

Ölçülen: C, L=1000 varsayılan lookaside'ta `printf('%1000s','x')` → 1000; `-lookaside 0 0` ve L=1000'de TOOBIG (glibc 1000 → 1000 kullanılabilir); L=1500'de her iki ayarda
1500 (glibc 1504). `group_concat` 3 satır T=L: L=500 ve L=1500'de geçer, L=1000'de reddeder (blok boyutu sınıfı).

Rust'ın davranışı (`nAlloc=szNew`): **T==L her zaman reddedilir**; C'nin bandında geçer. Sapma türünün izin verdiği fark: C geçer / Rust "string or blob too big"
(ya da ters), yalnız yukarıdaki 4 koşul tutarken ve **başka çıktı farkı yokken**.

Etkilenen işlevler: `printf`, `format`, `group_concat`, `string_agg` (pencere dahil), `concat`, `concat_ws`, `quote` (blob dışı), `char`, `sqlite3_mprintf`
kullanan iç iletiler (#20), `sqlite3NestedParse` (#19). Uzunluk: yalnız T == `SQLITE_LIMIT_LENGTH` (#19 hariç).

## 4. İstisna: `sqlite3NestedParse` metni (#19) ve çok küçük L

C `CREATE TABLE t(a)` için iç `INSERT INTO sqlite_master …` metnini `sqlite3VMPrintf` ile üretir (build.c:312-323). Enstrümanlı C derlemesi (amalgamation kopyası,
`NPTRACE`): iç metin uzunlukları `CREATE TABLE t(a)` 121; `ALTER … ADD COLUMN b` 147; `ALTER … RENAME` 722/276/188/186; `CREATE VIRTUAL TABLE … fts5` 139,173,92,193,…
C'nin asgari kabul L'si (`.limit length` ile): CREATE TABLE 121, CREATE INDEX 121, CREATE VIEW 129, CREATE TRIGGER 121, ALTER RENAME 142, ALTER ADD 145, vtable 139, ANALYZE 165, AUTOINCREMENT 171.
Yani `T=121` için asgari L=121 (T==L geçer) ama `ALTER RENAME` metni 722 iken L=142 yeterli: karar, **ilk Enlarge** anındaki ön ek uzunluğuna (zBase 70'i aşan ilk ek) ve lookaside yuvasının büyüklüğüne bağlıdır.
Ekleme parçalarının dizisi bilinmeden (port yalnız biçimlenmiş `String` alır, `ddl.rs:62`) tek eşik yazılamaz: ilk deneme ("T ≥ max(L,70) reddet") C'nin asgari L'sini 31…37'den 122…194'e çekti ama
C'ye eşit olmadı (create-table 121/122, alter-rename ∞, vtable 194/139); **geri alındı**. Sınıf: **A** (ayırıcı + ekleme dizisi). Etki: yalnız L < ~175; hiçbir test bunu kullanmıyor
(koord-m7: sqllimits1 3122/3122, limit 122/122, limit2 24/24 geçer; sqllimits1 `LIMIT_LENGTH`'i 30'a indiren satırlar 89-101'dedir ve geçiyor. Küçük L'de DDL çalıştıran bir C testi aranmadı: DOĞRULANMADI). Kayıt önerisi: `limit-uzunluk-ayirici` kapsamı "DDL, L<175" notuyla; port
`sqlite3_nested_parse`'a parça dizisini aktarırsa (printf biçimleri `ddl.rs`'de zaten parçalı) D kısmı yazılabilir (bir sonraki iş, düşük öncelik).

## 5. Tcl dosyalarında sınıflandırma (koord-m7 ↔ taban-c)

Dosyalar: sqllimits1, limit, limit2, printf, printf2, func, func2-9, quote, json101-109/501/502/jsonb01, misc1, e_expr, e_select, insert2, capi3*, bind*, substr, window*.
koord-m7'de **uzunluk sınırıyla ilgili başarısız alt test yok**:

| Dosya (koord-m7) | Başarısız | Sınıf |
|---|---|---|
| sqllimits1 3122/3122, limit 122/122, limit2 24/24, printf 1436/1436, printf2 50/50, quote 29/29, func 15029/15029, func2-5/8/9, json101-109 (45000), json501/502, jsonb01 | yok | - |
| substr (substr-7.1-3) | boş BLOB → NULL | ilgisiz (substr NULL/BLOB; C 2026-11-04 yaması) |
| func7-220 | `sum`/`avg` yazım | ilgisiz |
| e_expr-22.1.1, e_select-7.12.2a, fkey1-8.3 | ilgisiz | ilgisiz |
| capi3-10-x, capi3c-10-x/14.1 | "out of memory" beklenen | ilgisiz (bellek enjeksiyonu) |
| lookaside.test | boş (0 alt test) | Rust'ta lookaside yok: **band gerçek lookaside davranışını sınayamaz** |

Yani: Y-29'un bildirdiği iki fark (printf T==L; json_group_object) Tcl'de görünmez; yalnız CLI deneyi gösterir. Bu turun düzeltmeleri Tcl sonuçlarını değiştirmemelidir (§6 doğrulama).

## 6. Bu turda yapılan düzeltmeler (C satır referanslı)

| Commit | Aile | C | Doğrulama |
|---|---|---|---|
| f40a68ba | printf/format StrAccum modeli, `quote(blob)` | printf.c:171, 508-514, 659-669, 1221-1256, 1280-1302; func.c:329, 1174 | 59 aile × 6 L × 2 lookaside: D farkı 0 |
| (sonraki) | json aggregates `jsonStringGrow` sınırı + `}`/`]` 2 bayt + nesne NULL | json.c:586-604, 5144-5145, 5278-5286 | 1088 durum fark 0; json* Tcl dosyaları (bkz. devir notu) |
| geri alındı | `sqlite3_nested_parse` TOOBIG | build.c:312-323 | C eşliği sağlanamadı (§4) |

## 7. Y-29 iş kalemleri (bu turdan sonra)

1. (kapalı) printf T≥L / `%0Nd` / `%N.1f` D kuralları, `quote(blob)`, `json_group_object` NULL penceresi.
2. (açık, düşük) `sqlite3NestedParse` metni parçalı biçimlenerek D kuralının (ilk Enlarge ön eki ≥ L) yazılması; ardından #20 (`sqlite3UniqueConstraint` iletisi, `build.c:5636`).
3. (açık, ölçüm) vdbe.c:6347 (#26), uzantılar (#30) için betik taraması.
4. Skaler JSON işlevlerinde `jsonStringGrow` sınırı (şimdi sonuç denetimiyle eşit; yalnız T∈{L+1,L+2} pencerelerinde C ile hata farkı olmadığı 59 aile taramasıyla doğrulandı).
