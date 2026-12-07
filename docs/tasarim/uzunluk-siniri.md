# SQLITE_LIMIT_LENGTH: karar noktaları envanteri, C/Rust ölçümü ve `limit-uzunluk-ayirici` bandı

Durum: 10. tur (`btree-esit`; envanter kapatıldı, bkz. §8). Kullanıcı kararı (2026-12-07, `docs/DURUM.md`): yeni sapma türü `limit-uzunluk-ayirici`; C kuralının ayırıcıdan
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
| 20 | `sqlite3UniqueConstraint` ileti; `sqlite3RowidConstraint`, NOT NULL iletisi (`sqlite3MPrintf "%s.%s"`); OP_Halt iletisi | build.c:5628-5654, 5669-5680; insert.c:2058; vdbe.c:1391-1411 | `errMsg` StrAccum nAlloc=0, mx=L; `sqlite3VMPrintf` zBase[70], mx=L; sığmayan ileti `zErrMsg=NULL` ("constraint failed") | D (ilk Enlarge zBase 70'te belirli; son ekleme tek parça) | **düzeltildi** (10. tur, §8) |
| 21 | sonuç yazma | vdbeapi.c:405-440 (`setResultStrOrError`), 449-467, 691-693 (`result_zeroblob64`), 717-723 | `n>aLimit[LENGTH]` → TOOBIG | D | eşit |
| 22 | bind | vdbeapi.c:1810 (`bindText`), 2038 (`bind_zeroblob64`) | `nData>aLimit[LENGTH]` → TOOBIG | D | eşit (`.parameter set`) |
| 23 | OP_String8 | vdbe.c:1486-1501 | `p1>aLimit[LENGTH]` → too_big | D | eşit |
| 24 | OP_MakeRecord | vdbe.c:3863 | `nByte+nZero>aLimit[LENGTH]` → too_big | D | eşit (insert-* ölçüldü) |
| 25 | OP_Column / `vdbeColumnFromOverflow` | vdbe.c:756, 3352, 3395 | `len>aLimit[LENGTH]` → TOOBIG | D | eşit |
| 26 | OP_RowData | vdbe.c:6347 | `n>(u32)aLimit[LENGTH]` → too_big | D | eşit (10. tur ölçüldü, §8) |
| 27 | `sqlite3_limit` | main.c:3076-3104 | LENGTH alt sınır `SQLITE_MIN_LENGTH`=30 | D | eşit (limit.test) |
| 28 | SQL uzunluğu | prepare.c:808, tokenize.c:649 (`SQLITE_LIMIT_SQL_LENGTH`) | `nBytes>mxSqlLen` → "statement too long" | D | eşit (ölçüldü) |
| 29 | VDBE `halt` TOOBIG | vdbeaux.c:3394-3442 | TOOBIG geri almayı atlar (salt-okunur) | D | `take_length_limit_hit` yolu var |
| 30 | uzantılar | fileio.c:243-262 (`readfile`), base64/base85.c:231/291 (`SQLITE_LIMIT_LENGTH` kullanır), spellfix.c:2495/2809, amatch.c:1327, fts3_expr.c:790/876/1076 | kendi kuralları, `StrAccum` yok | D | eşit (10. tur ölçüldü, §8); spellfix/amatch yok, fts3_expr TOOBIG ifade derinliğidir (uzunluk değil) |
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
2. (açık, düşük) `sqlite3NestedParse` metni parçalı biçimlenerek D kuralının (ilk Enlarge) yazılması: 35 çağrı noktası önceden biçimlenmiş `String` veriyor; parça dizisi API'si gerekir (bkz. §8.4).
3. (kapalı, 10. tur) #20, #26, #30: §8.
4. Skaler JSON işlevlerinde `jsonStringGrow` sınırı (şimdi sonuç denetimiyle eşit; yalnız T∈{L+1,L+2} pencerelerinde C ile hata farkı olmadığı 59 aile taramasıyla doğrulandı).

## 8. 10. tur: kalan noktaların ölçümü ve kapanış

Düzenek (scratch `ref-s/`): `u2.py` (UNIQUE/PRIMARY KEY WITHOUT ROWID/ifade indeksi/NOT NULL; ad uzunluğu 8/20/35, 1/2/4 anahtar sütunu; L=30..329 tek oturumda; lookaside varsayılan ve `0 0`; stdout+stderr birleşik), `r1.py` (OP_RowData), `ext1.py` (uzantılar; C: `sqlite3_ext`).

### 8.1 Bulgular

- **OP_RowData (#26, vdbe.c:6347):** xfer en iyilemesinde BINARY olmayan indeks (`COLLATE NOCASE`) OP_RowData yolunu kullanır (insert.c:3506; OP_RowData ancak PREUPDATE_HOOK derlemesinde tabloda da, insert.c:3444). Payload n ∈ [L-14, L+5], L ∈ {100,300,1000}, lookaside iki ayar: **fark 0** (C ve Rust n=97'den itibaren "string or blob too big").
- **Uzantılar (#30):** base64/base85 (encode/decode, ext/misc/base64.c:231, base85.c:291), `readfile` (fileio.c:243-262), FTS5 `highlight`/`snippet`/sütun okuma (sonuç `sqlite3_result_text`: #21), T ∈ [L-4, L+4], L ∈ {100,200,500,1000}, lookaside iki ayar: **576 durum, fark 0**. R-Tree ve FTS5 kendi `Fts5Buffer`/düğüm tamponlarında `SQLITE_LIMIT_LENGTH` kullanmaz; fts3_expr.c:790/876/1076'daki TOOBIG ifade derinliğidir (uzunluk değil); amatch/spellfix/session Rust'ta yok.
- **İleti uzunluğu (#20):** C'de bağlantı hata iletisi `sqlite3ValueSetStr` ile (vdbemem.c:1331-1358) L altında saklanır; uzun ileti saklanmaz ve `sqlite3_errmsg()` hata kodunun metnini ("constraint failed") verir. Bu kural Rust'ta `ConnectionShared::c_errmsg` olarak vardı ama `Connection::execute_batch/query/query_row` (CLI'nin düz deyim yolu) uygulamıyordu: **düzeltildi** (D). Örnek: UNIQUE iletisi "UNIQUE constraint failed: <3 sütun>" 96 bayt, L=80: C "constraint failed", Rust (eski) tam metin.
- **StrAccum'un D kısmı gerçekte yalnız ilk ektir:** `sqlite3UniqueConstraint`/`sqlite3RowidConstraint`/NOT NULL iletisi/OP_Halt `sqlite3VdbeError("%s")` ilk `append`'de `nChar+N>=nAlloc` ise Enlarge çağırır ve `szNew=N+1>mxAlloc` reddeder (printf.c:1233-1250); sonraki Enlarge'lar `nAlloc=sqlite3DbMallocSize()` (lookaside yuvası 128 B ya da `malloc_usable_size`, printf.c:1256) yüzünden atlanabilir. R18'in `nAlloc=szNew` modeli bu üç yerde varsayılan lookaside'ta C'den **fazla** reddederdi (deneyle görüldü: L=30..41'de C "constraint failed", model "UNIQUE constraint failed"); bu yüzden yalnız ilk-ek kuralı yazıldı (`printf::str_accum_first_append_too_big`).
- `%z` iyileştirmesi (printf.c:858-870): `sqlite3MPrintf("%z: %s", zErrMsg, p4)` zErrMsg'in ayırmasını yeniden kullanır, `nAlloc=sqlite3DbMallocSize(zErrMsg)`: OP_Halt'ın kısıt iletisi (vdbe.c:1405-1409) tümüyle **A** (bant).

### 8.2 Yapılan düzeltmeler (D)

| Nokta | C | Rust |
|---|---|---|
| bağlantı hata iletisi > L saklanmaz | vdbemem.c:1331-1358 | `execute_batch/query/query_row` → `c_errmsg` |
| OP_Halt `"%s"` (p3 ya da p4 iletisi) | vdbe.c:1391-1411, printf.c:1233-1250, zBase 70 | `vm_printf_s` (T ≥ 70 ve T ≥ L → boş ileti) |
| `sqlite3UniqueConstraint` | build.c:5628-5654; printf.c:140 | ilk ek (tablo adı) ≥ L → P4 yok **ve** `sqlite3ErrorToParser(TOOBIG)`: prepare "string or blob too big" |
| `sqlite3RowidConstraint`, NOT NULL iletisi | build.c:5669-5680, insert.c:2058; printf.c:140 | zBase 70'te ilk ek ≥ max(70,L) → P4 yok ve aynı parse hatası |

### 8.3 Bant (değişmedi, yalnız ayırıcı bağımlı)

printf T==L ailesi (§3), OP_Halt kısıt iletisi (`%z` yeniden kullanımı), çok parçalı ileti ekleri (anahtar sütunu sayısı ≥ 2), `-lookaside 0 0` ve lookaside açıkken `nAlloc` farkı. Bu satırlar `u2.py` taramasında kalan farkların tümünü açıklar (bkz. 8.5).

### 8.4 Kapatılamayan: `sqlite3NestedParse` D kısmı

Deterministik kural (zBase 70'te ilk ek ≥ max(70,L) ise TOOBIG) için 35 çağrı noktasının ilk `append` parçasının bilinmesi gerekir; port `ddl.rs:62` önceden biçimlenmiş `String` alıyor. Parça dizisi API'si (`Part::Lit/Str/Q`) ayrı bir iş olarak bırakıldı; L<175 DDL'ine sınırlı etki (§4), Tcl testi etkilenmiyor.

### 8.5 Doğrulama

`u2.py` (16254 durum; L=30..329): düzeltmelerden sonra kalan fark yalnızca band: (a) varsayılan lookaside'ta yalnız ad=35, 4 anahtar sütunu, L=36..155 ve 184 (ileti 158 bayt; ikinci Enlarge lookaside yuvasını (128) aşınca C prepare'da TOOBIG verir, Rust çalışma anında "constraint failed"; `nAlloc` yuva boyutudur); (b) `-lookaside 0 0`'da `malloc_usable_size` yuvarlaması: T==L civarında tek L'lik farklar ve küçük L'de çok parçalı iletiler. Hiçbiri `nAlloc=szNew` varsayımının dışında bir neden taşımaz.

## 9. 11. tur: `StrAccum` portu, kapalı envanter, biçim denetimi

Kullanıcı kararı (2026-12-07): `StrAccum`'un tam portu; yalnız `nAlloc`'ın ayırma sonrası değeri ayırıcı-bağımlıdır. R20'nin "yalnız ilk ek reddedilir"
kuralı (`str_accum_first_append_too_big`) C'nin kuralı değildi (zBase 70'i aşan ilk Enlarge herhangi bir ekte olabilir) ve silindi.

### 9.1 Port (`crates/sqliters-vdbe/src/printf.rs`)

| C | Rust | Satır |
|---|---|---|
| `StrAccum` (`zText/nChar/nAlloc/mxAlloc/accError/printfFlags`) | `StrAccum { z_text, n_alloc, mx_alloc, acc_error, printf_flags }` | sqliteint.h `StrAccum` |
| `sqlite3StrAccumInit(p, db, zBase, n, mx)` | `StrAccum::new(n, mx)` | printf.c:1456 |
| `sqlite3_str_new(db)` | `StrAccum::str_new` | printf.c:1467 |
| `sqlite3VMPrintf`/`sqlite3MPrintf` (zBase[70], `mx=aLimit[LENGTH]`, `SQLITE_PRINTF_INTERNAL`) | `sqlite3_vmprintf`, `StrAccum::for_vmprintf`, `Parse::vmprintf` | printf.c:1479-1498 |
| `sqlite3_mprintf` (zBase[70], `mx=SQLITE_MAX_LENGTH`) | `sqlite3_mprintf`, `StrAccum::for_mprintf` | printf.c:1519-1535 |
| `sqlite3StrAccumSetError` | `StrAccum::set_error` (+ `sqlite3ErrorToParser` çağıranın işi: `Parse::vmprintf` rc=TOOBIG, nErr++) | printf.c:138-143, util.c:280-286 |
| `sqlite3StrAccumEnlarge` (üstel `szNew += nChar`) | `StrAccum::enlarge` | printf.c:1221-1264 |
| `sqlite3_str_append` / `enlargeAndAppend` / `sqlite3_str_appendchar` | `append`, `append_char` | printf.c:1268-1302 |
| `sqlite3StrAccumFinish` (TOOBIG: NULL) | `finish` → `Err(accError)` | printf.c:1354-1365 |
| `printfTempBuf` (`n>nAlloc && n>mxAlloc`) | `temp_buf_too_big` (tamsayı, kayan nokta, **%q/%Q/%w** (yeni), `%z`) | printf.c:163-172, 1040-1046 |
| `%T`, `%#T` | `Et::Token` (yalnız INTERNAL; değilse biçimleme biter) | printf.c:1088-1108 |
| `%z` (ilk dönüşüm, genişlik/duyarlık yok: ayırmayı yeniden kullan) | `Et::DynStr` | printf.c:859-878 |
| `%.Nc` kopyalama döngüsü (`nPrior` ikiye katlanır, her adımda `Enlarge`) | aynen (eskisi tek `room()` idi) | printf.c:723-750 |

**Tek ayırıcı-bağımlı nokta** (`limit-uzunluk-ayirici`): `StrAccum::enlarge` içinde, ayırmadan sonra `n_alloc = sz_new` (C: `sqlite3DbMallocSize()`, printf.c:1256;
lookaside yuvası ya da `malloc_usable_size`). `try_reserve_exact()` başarılıysa tampon en az `sz_new` bayt tutar. İkinci nokta `%z` yeniden kullanımında
`n_alloc = len+1` (C: `sqlite3DbMallocSize(bufpt)`, printf.c:873) — aynı ilke, aynı bant. Başka hiçbir yerde ayırıcıya bakılmaz.
`StrAccum::new` Rust tamponuna küçük bir kapasite verir (48 bayt); bu kapasite `n_alloc`'u etkilemez.

### 9.2 Kapalı envanter: `mxAlloc = LIMIT_LENGTH` kullanan StrAccum çağıranları

Komut: `grep -w <işlev> src/*.c ext/*/*.c` (test*/shell/treeview/tclsqlite hariç); sayılar çağrı + tanım satırlarıdır.

| C işlevi | Satır | Rust karşılığı | Karar |
|---|---|---|---|
| `sqlite3NestedParse` | 39 (tanım dahil; 35 çağrı: build 9, alter 21→20 fiili, analyze 3, trigger 2, vtab 1) | `ddl::sqlite3_nested_parse(p, "<C biçimi>", &pf![...])`: `Parse::vmprintf` + build.c:317-323 TOOBIG | **dönüştürüldü** (35/35; biçimler C'den: `%Q %q %w %d %s %.*Q`) |
| `sqlite3ErrorMsg` | 221 (parse.y dahil) | `Parse::error_msg(&'static str)` (literal = tek ek), `error_msgf(fmt,args)`, `error_msg(pfmsg(..))` → `sqlite3VMPrintf` → TOOBIG'de `zErrMsg=NULL`, `rc=ERROR` (util.c:257-271: kullanıcı "SQL logic error" görür) | **dönüştürüldü**: codegen'deki 190 çağrının tümü (74 doğrudan `error_msgf`, 55 `pfmsg`, geri kalanı literal). Token/`%T`: argüman `%s` ile geçer (aynı ek; `%T` yalnız hata ofsetini kaydeder, bu `error_msgf_tok` ile) |
| `sqlite3MPrintf` | 75 (core-dışı kodgen tarafı) | `Parse::vmprintf` / `mprintf_s` | **dönüştürüldü**: build.c:3069,3075,4255,4632,5669-5673; insert.c:2058; select.c:2312,2427,6623,6722,6735; auth.c:117; pragma.c:1805,1919,2003-2109; trigger.c:431,1200,1365; vtab.c:478,504,625-640; prepare.c:39-51; alter.c:1133,1245,3089. **Dönüştürülmedi**: aşağıdaki "açık" listesi |
| `sqlite3VMPrintf` | 10 | `sqlite3_vmprintf` | vdbeaux.c:63 (`sqlite3VdbeError`) → bkz. VdbeError; util.c:209 (`sqlite3SetString`?) çekirdek hata iletisi yolu: R20 `c_errmsg` kuralı; vdbeaux.c:526 (`sqlite3VdbeExplain`), 1682 (`VdbeComment`): `SQLITE_MAX_LENGTH`/EXPLAIN metni, L'ye bağlı değil (ürün farkı yok); vacuum.c:70, alter.c:1217 çekirdek dışı |
| `sqlite3VdbeError` | 24 (vdbe.c 21, vdbeaux.c 3) | OP_Halt (3 dal) ve vdbe.c:3540 (`cannot store %s value...`), 4091 (`no such savepoint: %s`) `sqlite3_vmprintf` ile | **dönüştürüldü**; kalan 15 satır (sabit metin ≤ 60 bayt ya da işlev/vtab hata iletisi `%s`: vdbe.c:8254,8318,8916,9209 (işlev iletisi), 7397 (vtab), 8599 `database table is locked: %s`): **açık** (çekirdek tarafı, bkz. "Kapsam bulguları") |
| `sqlite3StrAccumInit(...LIMIT_LENGTH)` | build.c:5635 (UNIQUE iletisi), func.c:329 (printf), func.c:1321 (quote), vdbetrace.c:89 (`sqlite3VdbeExpandSql`) | `sqlite3_unique_constraint` (`StrAccum::new(0,mx)` + `index '%q'`), `sqlite_printf_limited`, `quote()`, vdbetrace: Rust'ta ayrı yol (`.expanded` yok) | ilk üçü **dönüştürüldü**; vdbetrace `sqlite3_expanded_sql` çekirdekte (limit uygulanır, ölçülmedi) → bulgu |
| diğer `sqlite3StrAccumInit` (mx 0 ya da MAX_LENGTH / SQL_LENGTH / sabit) | 25 | `LIMIT_LENGTH`'e bağlı değil | karar yok (N/A) |
| `sqlite3_str_new(db)` | 61 (çoğu ext) | `StrAccum::str_new` mevcut; çağıranlar ext'te (`json`, `fts5`, `fts3`, `rtree`, `dbstat`...) kendi Rust tamponlarını kullanır; `LIMIT_LENGTH` sınırı: func.c group_concat/concat (D, ölçüldü §2), json (jsonStringGrow, D) | **D kuralları port edildi** (önceki turlar); kalan ext çağıranlarında `mxAlloc` uygulanmıyor: fts5/rtree/dbstat iletileri L sınırında C ile kesilebilir (bulgu) |
| `sqlite3MAppendf` | 0 | trunk'ta yok | n/a |


Açık (dönüştürülmemiş) çağıranlar, "Kapsam bulguları" olarak devir notuna yazıldı: sqliters-core (txn.rs savepoint iletileri, blob.rs vdbeblob.c iletileri,
attach), vdbe.c işlev/vtab hata iletileri (`%s` ile tek ek), ext (fts5/rtree/dbstat) iletileri ve `sqlite3_expanded_sql`. Hepsi `%s`/`%z`
ile tek ek ya da kısa sabit metindir; L bandında yalnız ileti uzunluğu L'ye yakın olduğunda fark edilir.

### 9.3 `sqlite3ErrorMsg` + TOOBIG: kullanıcının gördüğü

`sqlite3ErrorMsg` (util.c:249-286): `VMPrintf` TOOBIG dönerse `zErrMsg` NULL kalır, `rc = SQLITE_ERROR`. Kullanıcı hata iletisi olarak
`sqlite3ErrStr(SQLITE_ERROR)` = "SQL logic error" görür; bağlantı düzeyindeki R20 kuralı (iletinin tam L bayt olduğu durum) bu yolda yoktur. CLI:
`CREATE TABLE ...` iletisi tam L baytta C "SQL logic error", eski Rust iletiyi basıyordu (`e3.sql`); şimdi aynı.
`sqlite3NestedParse` (build.c:317-323): `VMPrintf` NULL ise `rc=TOOBIG; nErr++` (CLI: "string or blob too big (18)"). `OP_Halt`: NULL ileti
`sqlite3ErrStr(rc)` olur (vdbeaux.c `sqlite3VdbeTransferError`; commit 6e1aa800).

### 9.4 Kapalı denetim: `%q %Q %w %T %S %r %! %.*s %z` (Rust `format!`'a kaybolanlar)

C kaynağındaki dönüşüm sayıları (`grep` src/*.c, test/shell hariç): `%q` 23, `%Q` 64, `%w` 27, `%T` 8, `%S` 8, `%r` 3, `%!` 9, `%.*s` 28, `%z` 54.

| Dönüşüm | Rust'ta | Sonuç |
|---|---|---|
| `%q`, `%w`, `%Q` (35 NestedParse + where-metinleri + ileti) | `printf.rs` (`'`, `"` ikileme; `%Q` tırnaklı/NULL) | NestedParse/where-metinlerinde `format!`+elle ikileme kalmadı (hepsi `pf!`/`vmprintf`). **Düzeltme**: `rtree.c:3684` "undersize RTree blobs in \"%q_node\"" `'` ikilemiyordu. C `-unsafe-testing` ile `r''x_node`, Rust `r'x_node` idi; düzeltildi |
| `%T`, `%S` | `%T` = `Et::Token` (INTERNAL); `%S` çağıranda `%s.%s` parçalarına açılır | 16 yerde `%s` + ayrı `Token`/ofset; kullanıcıya görünür fark yok |
| `%r` | sıra sayıları (`1st/2nd/3rd/Nth`) | `ORDER BY`/`ON CONFLICT`/`RETURNING` iletileri C ile karşılaştırıldı (`ord2.sql`): aynı |
| `%!` | `%!.15g` ve `%!f` biçim bayrağı | sayı çıktıları printf testlerinde C ile aynı |
| `%.*s` | `%.*z` (select.c:2312/6735 sütun adları) | `vmprintf` ile; `format!` kalmadı |
| `%z` | `Et::DynStr` (ilk dönüşüm, genişlik/duyarlık yok: ayırmayı yeniden kullan, printf.c:859-878) | ayrı ayırıcı noktası (len+1) belgelendi (9.1) |

C CLI gösterimleri (`i'q` indeksi, tırnaklı/Unicode adlar, ALTER RENAME/ADD/DROP COLUMN/CONSTRAINT, AUTOINCREMENT): `q1.sql`, C ve Rust çıktısı aynı
(21 satır). `UNIQUE constraint failed: index 'u''x'` ikilemeyi korur.

### 9.5 Bandın yeniden ölçümü (11. tur)

Betikler: `u3.py` (16 senaryo ailesi, ad uzunlukları 20/35/40/60/80, L=30..200, lookaside varsayılan ve `-lookaside 0 0`, ~83 000 durum), `limscan.py` (59 işlev ailesi,
çok-ek durumları dahil: `printf-s2/s3`, `gc-3/many/window`, `quote`), `q1.sql`/`ord2.sql` (biçim denetimi).

**Yöntem.** `printf.rs`'e geçici bir C ayırıcı modeli yamandı (yalnız sınıflandırma için, geri alındı): ilk `Enlarge` lookaside yuvası (`nAlloc` 128, sonra 1200),
sonrası `malloc` yuvarlaması; `-lookaside 0 0` için yalnız yuvarlama. Model açıkken `u3.py` sonucu:

| Aile | Modelsiz fark | Modelli fark |
|---|---|---|
| rowid, rowid2, unique2, notnull, wrowid, nosuchtab/col/fn, dupcol, alter, drop, star | çok L'de (lookaside bandı) | **0** (C ile bire bir; bant yalnız `nAlloc`'ın ayırma sonrası değeri) |
| trig, ddl, idx, view | 3895 durum | CREATE metni `format!` idi (build.c:3026, 4605 `sqlite3MPrintf`); dönüştürüldü: trig/view/dupcol modelsiz **0**; ddl/idx modelsiz 2-3 L (C'nin `nAlloc` payı) |
| `limscan.py` L=100/300/1000 | `printf-pad/-padl/-c`, `gc-3/-many/-window` tek n=L | belgeli §3 band kayıtları (sonuç tam L; C `nAlloc` payı L'yi aşıyor) |

Bu turda kapanan gerçek farklar (band değil): (1) `sqlite3NestedParse`/`ErrorMsg` TOOBIG'de "SQL logic error"; (2) `OP_Halt` NULL ileti; (3) `quote()`/`unistr_quote()`
metni `%Q` + `mxAlloc` ile (eskiden yalnız sonuç uzunluğu bakılıyordu: `quote(hex(zeroblob(49)))` L=100'de C reddeder, Rust geçiyordu); (4) CREATE TABLE/INDEX metni
(build.c:3026, 4605). Deterministik repro (`r20chk/t1.sql`: ayrıştırma hatası "string or blob too big (18)" ve `index 'i''q'`) C ile bayt bayt aynı.
