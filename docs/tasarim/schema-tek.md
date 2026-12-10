# Tek şema deposu: eski yükleyicinin kaldırılması (envanter)

Durum: ENVANTER (Faz 1 işi, adım 1a) ve UYGULAMA İLERLEMESİ (bkz. sonundaki "Uygulama durumu"; 25. ve 26. tur). Bu belge, `crates/sqliters-core/src/schema.rs`
(eski, motor dönemi katalog) ile codegen'in C portundaki şema nesneleri arasındaki ikiliği kapalı bir
listeyle gösterir ve her kullanıcı için C karşılığını ve taşıma yolunu yazar.

## 1. İki depo bugün nasıl var

| | Eski katalog | C portu |
|---|---|---|
| Yer | `sqliters-core/src/schema.rs` (4420 satır): `Schema(Arc<SchemaData>)`, `DbSlot.schema` | `sqliters-codegen`: `Table`/`Index` (sqliteint.rs), `SchemaState` (tblHash/idxHash/trigHash/fkeyHash), `SchemaCache` (nesneler; `DatabaseSet.c_schema_cache`) |
| Nasıl dolar | AST tabanlı: `Schema::load_inner` (1213-1910) `sqlite_schema` satırlarını `sqliters-syntax` ayrıştırıcısıyla çözer, `build_table_schema_from_ast` (2133) ile `TableSchema` kurar | C'nin yolu: `sqlite3_init_one` (build_tab.rs:2245) -> `sqlite3_init_callback` (2106) -> C ayrıştırıcısı (`CREATE` metnini çalıştırır) -> `sqlite3EndTable`/`sqlite3CreateIndex` |
| Satırların kaynağı | doğrudan b-tree tarama | `Host::schema_rows(i_db)` (cgen.rs:797): ESKİ KATALOĞUN `tables/indexes/views/virtual_tables/triggers` alanlarından satır uydurur, `schema_rowid` ile sıralar. Yani C portu, eski katalog yüklenmeden çalışamaz. |
| Senkron | `DbSlot.c_schema_log` (SchemaEvent + parmak izi), `c_clear_seq`, `schema_instance_id` | `SchemaCache.sync` (cgen.rs:897-926 `schema_log_position`/`schema_events_since`): eski katalogdaki her değişiklik olay olarak C portuna tekrar oynatılır |

Sonuç: aynı bilgi iki yerde tutuluyor (kural ihlali), ve iki yerin tutarlılığı olay günlüğü + parmak iziyle
sağlanıyor. C'de tek yer vardır: `Db.pSchema` (`Schema`: tblHash, idxHash, trigHash, fkeyHash, `schema_cookie`,
`iGeneration`, `schemaFlags`), sqliteInt.h; `sqlite3SchemaGet` (callback.c:~410) `sqlite3BtreeSchema`
(btree.c:11488) ile BtShared'e bağlar.

### `crates/sqliters-codegen/src/schema.rs` nedir (598 satır)
C portudur, ikinci bir kopya değildir: `sqlite3AffinityType` (build.c), `sqlite3AddColumn`, `sqlite3AddPrimaryKey`,
`sqlite3CreateIndex`, `convertToWithoutRowidTable`, `sqlite3EndTable`, `sqlite3DefaultRowEst`,
`estimateTableWidth/IndexWidth`, `sqlite3FindTable/LocateTable/LocateTableItem`, `sqlite3PrimaryKeyIndex`,
`sqlite3TableColumnToStorage`, `sqlite3KeyInfoOfIndex`. Dosyanın başlık yorumu ESKİDİR ("the core hands over
TableDef"): `TableDef` artık yok; başlık düzeltilecek. C portunun şema yolu zaten `sqlite3_init_callback`'tir;
tek kusur satırların eski katalogdan gelmesi (`schema_rows`).

## 2. Kapalı kullanıcı listesi (`crate::schema` ve `DbSlot.schema`)
`grep` sayımı (`.schema`): db_set.rs 90, lib.rs 86, vdbe_host.rs 29, exec_ctx.rs 11, trigger.rs 10, blob.rs 9,
cgen.rs 6, vtab_calls.rs 5, vtab.rs 5, misc_ext/recover.rs 0 (yalnız `recovery.schema` tablo adı; kullanıcı değil),
session/* ve fts5/* (`find_table` başka bir şey: oturum/fts5 kendi tablo kaydı; kullanıcı değil).

Aşağıda her kullanıcı: ne okur/karar verir, C karşılığı, taşıma.

### A. Yaşam döngüsü (yükleme, tazelik, çerez)
| Yer | Ne yapar | C karşılığı | Taşıma |
|---|---|---|---|
| lib.rs:2987, 3033 (`ensure_schemas_loaded_*`), `Schema::load_for_schema` (+`init_callback_ran` 882) | idx'in şemasını yükler, `DBFLAG_EncodingFixed`'i ilk satırda koyar | `sqlite3Init`/`sqlite3InitOne` (prepare.c:~250-520), callback satırında `DBFLAG_EncodingFixed` (prepare.c:~170) | `init_one`'ı çağıran tek yol; `init_callback_ran` C portunun kendi bayrağından |
| exec_ctx.rs:420, lib.rs:7447, attach.rs, backup.rs, txn.rs, vdbe_host/vacuum.rs, vdbe_host.rs:2281 | `schema = Schema::default()` / `load_for_schema` + `rebind_collations` (şema silme ve yeniden yükleme) | `sqlite3ResetOneSchema`/`sqlite3SchemaClear` (callback.c:~340), `sqlite3_collation_needed`... | `SchemaState` temizle + `DB_SchemaLoaded` düşür; rebind gerekmez (C `CollSeq`'i ada göre bağlar: `sqlite3LocateCollSeq`) |
| exec_ctx.rs:`ensure_fresh_in_tx_for_schema`, `schema_cookie` (4), `loaded` (2) | işlem içinde çerez kıyası, SQLITE_SCHEMA | `sqlite3VdbeCheckSchema`/OP_Transaction P5 (vdbe.c:~3500), `schemaIsValid` (prepare.c:~1) | `SchemaState.schema_cookie` + OP_Transaction karşılaştırması zaten codegen'de |
| vdbe_host.rs:2693 `extra_schema_checks`, 2746 `c_schema_limit_error`, lib.rs:2079/6399 `set_schema_sql_length_limit` | `SQLITE_LIMIT_SCHEMA`, sql uzunluk sınırı | `sqlite3InitCallback` "too many schema objects" (prepare.c:~120), `SQLITE_LIMIT_SQL_LENGTH` | `init_callback`te zaten yapılmalı (kod C satırı referanslı) |
| vdbe_host.rs `reload_stat1`, `apply_stat1_rows`, `stat1_rows` (cgen.rs:836) | `sqlite_stat1` | `sqlite3AnalysisLoad` (analyze.c:~1900) | codegen'de var (`analysisLoader`); eski kopya kalkar |
| execution_context.rs:1310 `c_hash_iteration_order` | C `Hash` yineleme sırası | hash.c | codegen `CHash` (trigger.rs) ile tek kopya |

### B. Katalog sorguları (ad -> tablo/görünüm/indeks/tetikleyici)
| Yer | Ne yapar | C karşılığı | Taşıma |
|---|---|---|---|
| db_set.rs: `find_user_table` (13), `find_view` (12), `find_virtual_table`, `find_index`, `find_trigger`, `triggers` (13) | ad çözümleme (CREATE/DROP/ALTER öncesi denetimler, ATTACH, temp tetikleyici bağlama) | `sqlite3FindTable` (build.c:~370), `sqlite3FindIndex`, `sqlite3HashFind(&pSchema->trigHash)` | `SchemaState.tbl_hash/idx_hash/trig_hash`; codegen'de var |
| vtab_calls.rs:104-112, vtab.rs (`virtual_tables`, `find_virtual_table`) | sanal tablo var mı, modül/arg | `Table.u.vtab`, `sqlite3GetVTable` (vtab.c:~380) | `Table.e_tab_type == TABTYP_VTAB` |
| blob.rs (`find_user_table`, `indexes_for_table`, `schema_cookie`) | `sqlite3_blob_open` | `sqlite3FindTable`, `sqlite3LocateTable`, `sqlite3FindIndex` (vdbeblob.c:~120) ve çerez | codegen tablo nesneleri |
| module_blob.rs, cgen.rs `table_imposter` (783), `temp_trigger_detached` (793) | imposter tablo, temp tetikleyici | `Table` imposter ayarı (callback.c), `sqlite3FindTrigger`/ `trigHash` | tablo/tetikleyici nesnesinde alan |
| lib.rs:11085 (`IndexSchema` ile `uses`), 11311 `link_imposter_table` | imposter + sütun-indeks ilişkisi | `sqlite3Init` imposter (prepare.c:~160 `db->init.imposterTable`) | codegen `init_callback` içinde |
| lib.rs:`table_column_metadata_in` (6039-) | `sqlite3_table_column_metadata` | main.c:~4040 `sqlite3_table_column_metadata`: `sqlite3FindTable`, `sqlite3ColumnType`, `sqlite3StrICmp(zColumn, "rowid")`, `pTab->aCol[iCol]`, `sqlite3PrimaryKeyIndex` | C `Table`/`Column`'dan; bildirilen tür `sqlite3ColumnType` |
| trigger.rs (`find_trigger`, `Schema::load`) | tetikleyici derleme (`sqlite3TriggersExist`/`sqlite3GetTriggerStepList`) | trigger.c | `Trigger` nesneleri codegen'de |

### C. Şemayı değiştiren yollar (DDL sonrası)
`insert_schema_entry`, `update_schema_entry`, `delete_schema_entry`, `bump_schema_cookie`, `scan_table_incremental`,
`parse_created_table` (vdbe_host.rs:`OP_ParseSchema` yolu), `build_table_schema_from_ast` (vtab.rs:24 ve
`parse_created_table`), `fix_permanent_view_select`, `validate_*_collations`. C karşılığı: `OP_ParseSchema` (vdbe.c:6xxx
`sqlite3InitCallback` ile `sqlite3_exec`), `OP_Drop*` (`sqlite3UnlinkAndDeleteTable/Index/Trigger`), `sqlite3ChangeCookie`.
Taşıma: eski yol kaldırılınca olay günlüğü (`c_schema_log`) gereksiz olur; codegen zaten bu işlemleri `SchemaState` üstünde yapıyor
(`SchemaEvent` yeniden oynatma yalnız eski kataloğa uyum içindi).

### D. Çift kullanım (round 20 bulgusu)
`schema.rs:4419 init_row_check_name_message` -> `sqlite3_init_row_error` (build_tab.rs:1911): C portu yalnız
`sqlite3CheckObjectName` iletisini (boş ileti) bare Parse üzerinde üretir, geri kalan hata iletileri eski yükleyiciden
gelir (schema.rs:1384 yorumu). Tek yol: hata iletisi `sqlite3_init_callback`'in kendi `sqlite3_prepare` benzeri
çalışmasından (prepare.c:~167 `corruptSchema(pData, argv, sqlite3_errmsg(db))`) gelir.

## 3. Taşıma planı (kendi başına yeterli, sırayla)
1. `schema_rows`'u eski katalogdan değil `sqlite_schema` b-tree'sinden okut (C: `SELECT*FROM"%w".sqlite_master ORDER BY rowid` ile
   `sqlite3_exec`, prepare.c:~400; port: Btree ile satır tarama, callback'e `argv`). Böylece C portu eski katalogdan bağımsız yüklenir.
2. `lib.rs` yaşam döngüsünü C'nin `sqlite3Init` -> `DB_SchemaLoaded` bayrağına bağla; `init_callback_ran`/`EncodingFixed` C portundan.
3. B listesinin kullanıcılarını sırayla `SchemaState`/`Table` aramasına çevir (db_set.rs, blob.rs, vtab*.rs, trigger.rs, cgen.rs).
   Her çevirimde ilgili test dosyaları (alter*, trigger*, view*, vtab*, incrblob*, tableapi*, pragma*) C ile karşılaştırılır.
4. C listesi (DDL sonrası): `OP_ParseSchema` çıktısı yalnız codegen `SchemaState`'e yazılır; `c_schema_log`, `SchemaCache.sync`,
   parmak izi silinir.
5. `schema.rs` (core) silinir; `ColumnSchema`/`TableSchema` ... `lib.rs:139` yeniden dışa aktarımları C `Table` temelli
   küçük bir API ile (declared type, notnull, pk, autoinc) değiştirilir.
6. D (round 20) çift kullanımı kapatılır.

Kapsam: bu, çekirdeğin yaklaşık 270 `.schema` kullanımını ve ~4400 satırlık modülü etkiler; her adım tam paket koşusu ister.


## 4. Uygulama durumu (25. tur)
Doğrulanan C satırları: `sqlite3InitOne` prepare.c:220; `SELECT*FROM"%w".%s %sORDER BY rowid` prepare.c:392-395 (salt okunur veritabanında `WHERE type<>'trigger'`, 395); `sqlite3_exec(db, zSql, sqlite3InitCallback, ..)` prepare.c:404; `initData.mxPage` prepare.c:388; `sqlite3Init` prepare.c:472; `sqlite3ReadSchema` prepare.c:504; `sqlite3InitCallback` prepare.c:83-170; OP_ParseSchema vdbe.c:7425-7500 (P4==0: `sqlite3SchemaClear(iDb)` + `sqlite3InitOne`, yalnız iDb).
- Adım 1 (kısmen): `DbSlot::read_schema_rows` b-tree'den C'nin `SELECT`ini okur; `Host::schema_rows` b-tree satırlarını kullanır (bağlantıyı ödünç alan `Lent` derlemede doğrudan `ConnectionInner::c_read_schema_rows`; yalnız `&ConnectionInner` gören `Refs` yollarında `c_prefetch_schema_rows` ile önceden okunmuş tampon). Okunmuş tampon yoksa eski kataloğun uydurduğu satırlar GEÇİCİ yedek olarak kullanılır (`SQLITERS_SCHEMA_ROWS_CHECK=1` yedek ve fark sayar).
- Adım 4 (kısmen): `SchemaEvent` günlüğü (`c_schema_log`) silindi; OP_ParseSchema/OP_Drop*/OP_LoadAnalysis/OP_Destroy değişiklikleri C'deki gibi o anda kalıcı nesnelere uygulanır (`build_tab::apply_schema_event`). Parmak izi (`catalog_fingerprint`) hâlâ eski kataloğun değişimini algılamak için duruyor: adım 5'te eski katalogla birlikte gider.
- Adım 2/6 (kısmen): düzenli yükleme önce C portunun denetleyen yüklemesinden (`run_init_check`, `c_check_schema_load`) geçer; hata iletisi `sqlite3_init_callback`/`corruptSchema` yolundan gelir. Eski yükleyici kataloğu doldurmak için ve C portunun göstermediği kenar durumlar için ikinci kez çalışır.
- Kalan: B ve C listeleri (eski kataloğu okuyanlar), `schema.rs`nin silinmesi.

## 5. Uygulama durumu (26. tur)
- Adım 1 (büyük ölçüde): `Host::schema_rows` yedeği (`cgen::catalog_rows`) YALNIZ bir sanal tablonun xConnect'i içinde `Connection::prepare` ile hazırlanan iç deyimde (fts5 `integrity_check` ilk deyimken) kullanılır; alter.test'te yedek kullanımı 118 -> 0. Yalnız `&ConnectionInner` gören yollar (nested prepare, alter işlevleri, VACUUM, modül deyimleri) satırları C'nin yükleme noktasında okur: `ConnectionInner::c_read_pending_schema_rows` (prepare.c:392-404). `OP_ParseSchema` P4==0 (vdbe.c:7457-7459): eski katalog önce tazelenir, sonra `sqlite3SchemaClear` (`note_c_schema_reset`) ve denetleyen yükleme; `sqlite3_init_check` başarılı olunca nesneleri KALICI şema olarak bırakır.
  - Kalan yedek kullanımı: `fts5` xConnect -> iç `prepare` sırasında `c_take_schema_rows` boş dönüyor (önceden okunmuş tampon, dıştaki `prepare` kalıcı nesneleri alıp yüklerken `ensure_schemas_loaded_for_prepare` içindeki `c_prefetch_schema_rows`in `!wanted` dalı tarafından siliniyor gibi; kanıtlanmadı). Yedeği silmek denendi: `PRAGMA integrity_check` ("vtable constructor failed: ft_c": iç `SELECT k,v FROM ft_c_config` "no such table") düştü (cargo: `test_wal_jsonb_window_interoperability...`).
- Adım 4 BİTTİ (parmak izi): `catalog_fingerprint`, `SchemaPos.fingerprint`, `check_catalog`/`adopt_event_db` silindi; `SchemaCache.sync`/`Parse.schema_sync` silindi, kalıcı nesnelerin hangi şema olduğu `SchemaState.at` (veritabanı kimliği + `c_clear_seq` üretimi) alanındadır. Her `slot.schema = ...` ataması `DbSlot::replace_schema` ile `note_c_schema_reset`i (C: `sqlite3ResetOneSchema`/`sqlite3SchemaClear`, build.c:652-690) açıkça çağırır; yalnız eski kataloğu C olayından sonra tazeleyen `reload_schema`/`reload_schema_for_parse` çağırmaz.
- corruptL-18.1'in bağlı olduğu karar: sqlite_stat1 satırlarının YÜKLEME ANINDA okunması (analyze.c:1850 sqlite3AnalysisLoad). Karşı-olgusal probe (`select_schema_use_of`) eski katalog yüklenmeden önce koşar ve `stat1_rows` eski kataloğu okuduğundan boş okur: probe'un kendi yüklediği şema kalıcı bırakılmaz (`Db.schema_probe`, `Parse::release_schema_cache`). Kalıcı çözüm: `Host::stat1_rows` b-tree'den okumalı (adım 3/5).
- Kalan: B listesi (adım 3), core schema.rs'nin silinmesi (adım 5), `init_row_check_name_message` (adım 6), `Host::stat1_rows` ve `c_stat_rows` eski katalog bağımlılığı.


## 6. Uygulama durumu (27. tur)
- Satırlar bir yüklemede bir kez okunur (`LoadRows`: sqlite_schema satırları + sqlite_stat1 satırları, aynı okuma işleminde; prepare.c:392, analyze.c:1850). `Host::stat1_rows` eski kataloğu okumaz. `cgen::catalog_rows`, `DbSlot.c_stat_rows`, `Db.schema_probe`, `Parse.schema_loaded_here` silindi.
- Kalan: B listesi (adım 3), core schema.rs (adım 5), `init_row_check_name_message` (adım 6, eski yükleyiciyle birlikte), probe ve eski yükleyicinin fazla okumaları (nolock, dbstatus2).

## 7. Uygulama durumu (28. tur)
- `Host::schema_rows` `Result` döner (`SchemaReadError`): C'de `sqlite3_exec` hatası yüklemenin hatasıdır (prepare.c:392-410); şema yüklenmemiş kalır, prepare `rc` ile (zErrMsg'siz) başarısız olur. `c_read_schema_rows` hatayı yutmaz.
- Gerçek yüklemede (init_check yok) bir satırın C parse hatası artık `corruptSchema` gibi yüklemeyi başarısız yapar (prepare.c:151-158, 410, 432-445; `SQLITE_NoSchemaError` varsa eskisi gibi hoşgörülü). misc005 testcase 3550 C ile aynı. Bu, adım 6'nın (`init_row_check_name_message`) bir parçasını tamamlar: iletiyi C'nin kendi `sqlite3_prepare` benzeri çalışması üretir; eski yükleyicideki kopya henüz silinmedi.
- Kalan: SELECT probe (`select_schema_use_of`, lib.rs prepare sürücüsü: 15+ kullanım), eski yükleyici, B listesi (adım 3), core schema.rs (adım 5).
- walfault-4-ioerr-persistent.29+: şema işlerinden değil, pager rollback'in `readDbPage` hatasını yutmasından (pager.c:2532-2556); dae10dc4 ile kapandı (bkz. `docs/devir/btree-esit.md` 28. tur).

## 8. Uygulama durumu (30. tur)
- Bir yükleme şema tablosunu ve `sqlite_stat1`i bir okuma işleminde bir kez okur; `LoadRows` ham kayıtları da taşır, eski katalog (`Schema::load_rows(.., pre)`) bu kayıtlardan kurulur (ensure ve ATTACH yolları). Probe satırları tüketmeden okur (`c_peek_schema_rows`); bir prepare'ın yüklemeleri için okunan satırlar prepare bitene kadar tutulur (`c_schema_rows_used`).
- Kilit çiftleri C ile aynı (testvfs günlüğü, 50 deyim türü). Kalan: probe (`select_schema_use_of`), kalan `load_for_schema` çağrıları, B/C listeleri, `schema.rs`nin silinmesi. Ayrıntı: `docs/devir/btree-esit.md` 30. tur.

## 9. Uygulama durumu (37. tur, R77)

### Sahiplik biçimi (karar ve neden)
- Şema nesneleri (`SchemaCache`: `a_tab`, `a_idx`, `a_trigger`, `a_schema` ve onların gösterdiği ifade/liste/select arenaları) bağlantıya aittir: `DatabaseSet.c_schema_cache` (C: `Db.pSchema`'ların toplamı). `Parse` onları hazırlık süresince **taşıma ile ödünç alır** (`adopt_schema_cache`: `Option::take`; `release_schema_cache`: geri koyar; `Drop` de geri koyar). `Rc<RefCell<..>>` seçilmedi: arenalara `&Table`/`&Expr` döndüren yüzlerce erişimci (`p.tab(id)`, `p.e(id)`) bir `RefCell` korumasının ömrünü aşamaz; taşıma modeli `unsafe`siz ve erişimcileri değiştirmez.
- Hazırlık dışı kullanıcılar da aynı yoldan borç alır, C'deki gibi kendi `Parse`ıyla: `sqlite3_blob_open` (vdbeblob.c:156 `Parse sParse`) ve `sqlite3_table_column_metadata` (main.c:4118 `sqlite3Init`, 4124 `sqlite3FindTable`). Çekirdek tarafı `cgen::c_generator_scope(&mut ConnectionInner, |Db| ..)`: bağlantıyı ödünç veren (`Source::Lent`) bir `Db` kurar; yükleme (`sqlite3ReadSchema`), TEMP açma (`sqlite3OpenTempDatabase`) ve kodlama sabitlenmesi (`DBFLAG_EncodingFixed`) bağlantının kendi işi olur. Codegen tarafı: `vdbeblob::sqlite3_blob_open_locate`, `mainapi::sqlite3_table_column_metadata`, `mainapi::sqlite3_find_table_info`. Önbellek yüklü değilse adopt yükler, bitince `Parse` düşerken geri konur: sonraki hazırlık ve sonraki çağrı aynı nesneleri görür.
- **İç içe hazırlık (bitmedi).** Dış `Parse` nesneleri aldığı için iç hazırlık `None` görür ve şemayı yeniden yükler (C'de `Db.pSchema` paylaşılır). Denenen ve vazgeçilen yol: dış `Parse`ın `host.vtab_connect` çağrısı etrafında önbelleği bağlantıya geri verip dönüşte almak. Engeller: (1) iç `release_schema_cache` her şema yüklü değilse nesneleri bırakır (önbellek `None` kalır), dış arenalarını kaybeder; (2) iç `adopt` bütün tabloların `vtab`/`view_busy`/`n_tab_ref` alanlarını sıfırlar (dış hazırlığın yarım işini bozar); (3) iç deyim şemayı değiştirirse (OP_ParseSchema) dış `Parse`ın arena uzunlukları (`schema_arena_lens`) kayar. Gerekenler: iç yolun "ödünç alınmış" bayrağıyla bırakmaması, geçici alanların kaydedilip geri konması ve uzunlukların birlikte taşınması. Bunlar yapılınca `Source::Refs` ve `c_prepare_while_interrupted` kalkar.

### B listesi (bu turda çevrilenler)
- blob.rs `sqlite3_blob_open`: `find_relation_in_set`, `find_virtual_table`, `indexes_for_table`, `find_user_table`, `tbl.foreign_keys` -> `sqlite3_blob_open_locate` (vdbeblob.c:162-273). Blob yazmasının pre-update tablosu `pBlob->pTab` gibi açılışta alınan `PreUpdateTable`dır (`schema::preupdate_table_of`; `TableSchema::preupdate_table` silindi).
- module_blob.rs (fts5/rtree blob'ları): aynı arama, ikinci kopya silindi.
- `table_column_metadata_in`: main.c:4086-4187 portu.
- Sanal tablo katalog okumaları (`vtab_call_create`, `ensure_vtab_connected`, rtreecheck): `Table.eTabType`/`vtab_args` (`mainapi::sqlite3_find_table_info`).
- Kalan: `db_set` `find_*` zinciri `find_relation_in_set` (lib.rs 9113, 11522, 12131, 15371; stmt_class.rs:232) ve `target_write_db_for_stmt`; hepsi yazma ön kilidinin (aşağıda) ve deyim sınıflandırmasının parçası. Ön kilit kalkmadan çevrilemez.

### Yazma ön kilidi (madde 5), değerlendirme
`StmtCategory::Write` dalı (lib.rs ~14295-14530) yalnız "hangi veritabanı" kararını değil, `begin_write_with_savepoint_depth`, `ensure_subsavepoints`, deyim günlüğü yuvası (`stmt_journal_slot`), `refresh_open_tx_schemas`, `needs_reprepare`/`reprepare_in_open_tx` ve başarısızlıkta geri alma (`cleanup_unstarted_write`) işlerini de yapıyor. C'de bunların hepsi `OP_Transaction`'dadır (vdbe.c:3500-3600: `sqlite3BtreeBeginTrans`, `sqlite3BtreeBeginStmt`, çerez karşılaştırma ve `SQLITE_SCHEMA`). Silmek için VDBE tarafındaki `OP_Transaction`'ın bu üçünü (sp_depth ile yazma başlatma, deyim günlüğü, çerez/yeniden hazırlama) kendi başına yapması ve çekirdeğin `prelocked_write`/`prelock_sp` sonrası kullanımlarının (`stmt_sp_slot`, `StmtTxTracker`) o yola bağlanması gerekir. Tek başına bir tur işidir; hedef veritabanı kararı programdan okunabilir (`OP_Transaction` P2!=0), ama yalnız o değişiklik prelock'u silmez.

## 10. Yazma ön kilidinin kaldırılması (38. tur, R81)

### C'nin karar tablosu (vdbe.c `OP_Transaction`, 4305-4412)
| Koşul | Sonuç | Satır |
|---|---|---|
| `p2 && (flags & (QueryOnly\|CorruptRdOnly))` | `SQLITE_READONLY` / `SQLITE_CORRUPT` | 4318-4327 |
| `pBt` var | `sqlite3BtreeBeginTrans(pBt, p2, &iMeta)`; `rc!=OK` -> abort (BUSY ise `pc` korunur, yeniden denenir) | 4332-4339 |
| `usesStmtJournal && p2 && (autoCommit==0 \|\| nVdbeRead>1)` | `iStatement = nSavepoint + (++nStatement)`, `sqlite3VtabSavepoint`, `sqlite3BtreeBeginStmt(pBt, iStatement)`, `nStmtDefCons` saklanır | 4341-4360 |
| `p5 && (iMeta!=p3 \|\| iGeneration!=p4)` | "database schema has changed"; çerez farklıysa `sqlite3ResetOneSchema`; `expired=1`, `SQLITE_SCHEMA` | 4366-4398 |
| `rc` | `abort_due_to_error` -> `sqlite3VdbeHalt`: deyim günlüğü geri alınır (`sqlite3VdbeCloseStatement`), otomatik işlemde işlem geri alınır | 4400 |
| `SQLITE_SCHEMA` sonucu | `sqlite3_step` döngüsü: `sqlite3Reprepare` + yeniden çalıştırma, en çok `SQLITE_MAX_SCHEMA_RETRY` (vdbeapi.c `sqlite3Step`/`sqlite3_step`) | vdbeapi.c ~820-870, 978-1010 |

Kilit sırası da C'nin: bir programda `OP_Transaction`lar veritabanı sırasıyla (`sqlite3FinishCoding`, btreeMask) yürür; ön kilit yalnız "hedef" veritabanını önce alıyordu.

### Port'un `OP_Transaction`ı (sqliters-vdbe `vdbe.rs` 5469 ve çekirdek `vdbe_host.rs` `begin_write_trans`)
Zaten yapıyordu: QueryOnly/CorruptRdOnly, `begin_write_trans` -> `ExecContext::ensure_write_db` (`begin_write_with_savepoint_depth(required_depth)` ya da var olan işlemde `ensure_subsavepoints`; deyim günlüğü yuvası `stmt_tx.stmt_sp_slot`), BUSY'de `pc` korunumu, çerez/oluşum (`p5`, `p3`, `p4`) karşılaştırması ve `schema_mismatch`; `SQLITE_SCHEMA` sonrası yeniden hazırlama (`machine_start_inner` okuma yolu, `run_write` sonrası V2 yolu `c_write_schema_retries`); başarısızlıkta geri alma `abort_write_statement` (`touched_write_mask`).
Ön kilide bırakılanlar (hepsi yinelenen iş): hedef veritabanını eski katalogla bulup önce işlemi başlatmak, deyim günlüğünü önce açmak (`prelock_sp`), `refresh_open_tx_schemas`/`needs_reprepare` ile yazmadan sonra bir kez daha çerez karşılaştırmak, `cleanup_unstarted_write`.

### Yapılan
Ön kilit (`target_write_db_for_stmt` + `prelocked_write`/`prelock_sp`/`cleanup_unstarted_write` ve `else if !skip_prelock` yedek dalı) silindi. `stmt_sp_slot` doğrudan `stmt_journal_slot()` (OP_Transaction: `p->iStatement = db->nSavepoint + db->nStatement`). Program, kendi `OP_Transaction`larıyla işlemi başlatır; `initial_insts` boş başlar, işlem `stmt_tx.touched_write_mask` ile izlenir. Deyim başlamadan önceki tek çerez/yeniden hazırlama geçişi `start_execution_in_session` başındaki ortak geçiştir (okuma ve yazma aynı).

### Bulgu: ön kilit iki C davranışını gizliyordu (38. tur)
1. `BEGIN DEFERRED` içinde bir deyim `OP_Transaction`da yazma kilidini alır ve çerez uyuşmazlığıyla başarısız olursa, işlem kilidi (RESERVED) tutar (C testfixture ile doğrulandı). Ön kilit `cleanup_unstarted_write` ile kilidi bırakıyordu; `test_audit2_begin_deferred_cleanup...` bu sapmayı kodluyordu, C'ye göre düzeltildi.
2. Bir deyimin çerez uyuşmazlığı `sqlite3ResetOneSchema` ile şemayı kullanan öbür deyimleri süresi dolmuş yapar (build.c:650-668 `DB_ResetWanted` + `sqlite3ExpireStmtsUsingSchema`); veritabanını çalışan bir deyim kullanıyorsa sıfırlama ertelenir (`sqlite3VdbeSchemaInUse`, `bPendingSchemaReset`). Port'ta bu yoktu; `DatabaseSet::c_note_reset_wanted`/`c_expire_reset_wanted` ve `Statement.compiled_c_expire_using` (program `btreeMask`ı) eklendi. Çalışan yazma deyiminin kirası artık programın `btreeMask`ı ve `OP_Transaction P2!=0` veritabanlarıdır (eskiden ön kilidin hedefi).
Kalan fark: ertelenen sıfırlama, çalışan deyim bitince (`sqlite3VdbeHalt` -> `sqlite3ResetOneSchema(db,-1)`, vdbeaux.c:3605) yeniden denenmez; bir sonraki `OP_Transaction` uyuşmazlığı bulana kadar bekler.

## 11. Uygulama durumu (39. tur, R83)

### Gerileme: `interrupted_prepare_invokes_virtual_table_constructor_once`
Kaynak `41a57e47` (R77): `ensure_vtab_connected` bağlı bir tablo için ve bağlanmamış tablo için `c_find_table` ile (iç içe `c_generator_scope`) şemada tabloyu arıyordu. Kesilmiş bir hazırlıkta dış `Parse` şema nesnelerini tutar (bölüm 9, "iç içe hazırlık"); iç kapsam `None` görür ve `sqlite_schema`yı yeniden okur, okuma bekleyen kesintiye çarpar. Bisect: `dfa554f9` geçer, `41a57e47` düşer. C'de `vtabCallConstructor`a (vtab.c:559) `sqlite3VtabCallConnect` (vtab.c:698) ve `sqlite3VtabEponymousTableInit` (vtab.c:1302) elindeki `pTab`'ı verir; yeniden aramaz. Düzeltme: `connect_vtab_misses` generator'ın `Table`ını (`azArg[0]`, `azArg[3..]`; eponymous ise şemada yok) taşır, `ensure_vtab_connected_found` aramayı atlar. Diğer çağıranlar (`OP_VCreate`, rtreecheck, `OP_VBegin`...) aramayı eskisi gibi yapar: hazırlığın dışındadırlar.
Not: bu, iç içe şema paylaşımının (bölüm 9) eksikliğinin bir belirtisidir; başka bir `c_find_table` çağrısı hazırlık içinden gelirse aynı şekilde düşer. Kalıcı çözüm `Source::Refs` ve `c_prepare_while_interrupted`'in kalkması ile gelir.

### Ertelenen şema sıfırlaması
| C | Port |
|---|---|
| `sqlite3ResetOneSchema(db,iDb>=0)`: `DB_ResetWanted`, `bPendingSchemaReset=1` (build.c:641-649) | `c_note_reset_wanted` (OP_Transaction çerez uyuşmazlığı) |
| döngü: istenmeyen -> yok; `DbMaskTest(m,i)` (sqlite3VdbeSchemaInUse) -> `bPendingSchemaReset=1`; yoksa `sqlite3ExpireStmtsUsingSchema` + `sqlite3SchemaClear` (build.c:651-668) | `c_expire_reset_wanted(in_use)` |
| `sqlite3VdbeHalt`: `bPendingSchemaReset && nVdbeActive==0` -> `sqlite3ResetOneSchema(db,-1,0)` (vdbeaux.c:3604) | `finish_activity` ve `abort_write_statement_inner` içinde son etkin deyim bitince `c_expire_reset_wanted(0)` |
Port şemayı hemen yeniden yüklediği için `sqlite3SchemaClear` karşılığı yok; yalnız süresi doldurma ertelenir/yeniden denenir.

### `PRAGMA incremental_vacuum`
`StmtCategory::IncrementalVacuum` (ikinci bir yürütücü: kendi yazma ön kilidi, `RunningExec::IncrementalVacuum`, `parse_incremental_vacuum_limit`) silindi; deyim programdır (pragma.c:873 `sqlite3BeginWriteOperation`, `OP_IncrVacuum` vdbe.c:8512 + `OP_ResultRow`), Write kategorisinde çalışır. Yaklaşık 340 satır.

### B listesi: `find_relation_in_set` kullanıcıları, taklit ettikleri C kararı
| Yer | Ne yapıyor | C karşılığı | Durum |
|---|---|---|---|
| `compute_op_transaction_db_mask` (lib.rs) sonu | program yokken INSERT'in veritabanını tahmin | `p->btreeMask` (`sqlite3VdbeUsesBtree`, vdbeaux.c:2074) | silindi |
| `check_c_prepare_error` (~8851) | görünüm yazma hedefinde eksik collation hatasını öne al | insert.c/`sqlite3Insert` görünümde `sqlite3ViewGetColumnNames`, hata hazırlık sırası | kaldı: tanı sırası taklidi; `c_prepare_diagnostic` sonuçlarıyla birleşince gider |
| `PreparedReadSchema::prepare_join/prepare_read` (~9006, 9125, 9137) | okuma deyimi için şema çerezinin kapsamlı `OP_Transaction` ön denetimi | `OP_Transaction P3/P4` (vdbe.c:4366-4398) | kaldı: programın kendi denetiminin tekrarı; programdan okunur (`btree_mask`) ama `snapshot` kaynakları eski katalogda |
| `refine_prepare_error` (~9973) | `cannot UPSERT a view` ileti sırası | insert.c: görünüm denetimi UPSERT'ten önce | kaldı: tanı sırası |
| `compile_in_session` (~11382) | `sqlite_stat1` yazılırken kirlenen veritabanını bul | analyze.c `sqlite3AnalysisLoad`/`DBFLAG` yok; C stat'ı `OP_ParseSchema`/`sqlite3ResetAllSchemasOfConnection` ile yeniden yükler | kaldı: `c_mark_stat_dirty` C'de karşılığı olmayan bir önbellek bayrağı; C tabanlı yeniden yükleme gelince gider |
| `column_decltype` (~12029) | `SELECT *` sütun tür adları | select.c `generateColumnTypes` (programın `OP_ColumnType` yok; `sqlite3_column_decltype` Vdbe `aColName` COLNAME_DECLTYPE) | kaldı: programın `aColName`ından okunmalı |
| `check_pragma_runs_once` (~13171) | integrity_check hedef tablosu var mı | pragma.c integrity_check: `sqlite3LocateTable`/`sqlite3FindTable(zRight)` | kaldı: `&ConnectionInner` ile `c_generator_scope` (`&mut`) uyuşmaz |
| `vdbe_host.rs:187`, `stmt_class.rs:216` | WITHOUT ROWID seek eşleştirmesi, dtrace | yok (hızlı yol artığı) / yalnız dtrace | kaldı |
| `vtab.rs:1667` | modül deyimi sanal tabloya yazıyorsa `SQLITE_LOCKED` | vtab.c `sqlite3VtabLock`/`sqlite3_declare_vtab` kilidi (`VTable` kullanımda) | kaldı |

## 12. Uygulama durumu (40. tur, R85)

### Eskimiş deyim: C'nin karar tablosu
| Koşul | Sonuç | C satırı | Port |
|---|---|---|---|
| deyim `p->expired` (OP_Expire, ExpirePreparedStatements) | `SQLITE_SCHEMA`, program koşmaz | vdbeapi.c:795-810 | `is_advisory_expired` / `c_expire_seq` / `c_expire_using` (adım başı) |
| `OP_Transaction`: dosya çerezi != P3 ya da oluşum != P4 | "database schema has changed", yalnız iç bellek çerezi de farklıysa `sqlite3ResetOneSchema`, `expired=1`, `SQLITE_SCHEMA` | vdbe.c:4366-4398 | `OP_Transaction` (vdbe.rs), `schema_mismatch` |
| `SQLITE_SCHEMA` ve sqlite3_prepare_v2 | `sqlite3VdbeHalt` (işlem biter), `sqlite3Reprepare`, yeniden çalıştır; en çok `SQLITE_MAX_SCHEMA_RETRY` | vdbeapi.c sqlite3Step ~820-870, 978-1010 | `machine_start_inner` SQLITE_SCHEMA kolu |
| legacy prepare | yeniden hazırlanmaz, `SQLITE_SCHEMA` döner | vdbeapi.c:848-870 | V1 kolu |
Adımdan önce çerez karşılaştıran her şey (`needs_reprepare`nin geri kalanı, `PreparedReadSchema`, `compiled_slot_cookies`) C'de yoktu; silindi. Eskiden bulan işlem içinde yeniden hazırlama yapılıyordu, bu yüzden tek okuma işlemi vardı (C: iki).

### Modül deyimi işlemleri
C'de xConnect/xBestIndex içindeki her `sqlite3_prepare/step/finalize` kendi işlemini açar ve `sqlite3VdbeHalt` ile kapatır (başka çalışan deyim yoksa; `btreeEndTransaction`, nVdbeRead>1). Port'un `run_module_program`ı işlemi dış `ExecContext`e bırakıyordu; şimdi kendi başlattığı okuma işlemlerini halt'ta bitirir.

### Echo test modülü (test8.c)
`getColumnNames` (`SELECT * FROM %Q` hazırlanır, adımlanmaz), `getIndexArray` (`PRAGMA index_list` açıkken `index_info` adımlanır: tek işlem), `echoBestIndex` (`SELECT count(*) FROM %Q`, `echo_module_cost` yoksa, lent bağlantıda). Önbellekli satır sayısı ve `sqlite_temp_schema` yedek araması C'de yoktu; silindi.

### İç içe hazırlıkta şema paylaşımı: çözümleme (yapılmadı)
Kalan `Source::Refs` kullanıcıları (`prepare_nested`, `c_prepare_shared`, `c_prepare_while_interrupted`) çalışan bir deyimin içinden hazırlar ve dış `Parse` yokken şemayı `db_set.c_schema_cache`ten alır; sorun yalnız dış `Parse`ın şemayı tuttuğu durumda (vtab xConnect/`LentSql` hazırlıkları, kesilmiş hazırlık). Üç engel (§9) hâlâ geçerli: (1) iç `release_schema_cache` şema yüklü değilse nesneleri bırakır, (2) iç `adopt` `vtab`/`view_busy`/`n_tab_ref` sıfırlar, (3) iç deyim şemayı değiştirirse dış `schema_arena_lens` kayar. Önerilen sıra: `Parse`a "ödünç alınmış önbellek" bayrağı (iç adopt dış önbelleği `Rc`-benzeri değil, `SchemaCache`i bağlantıya geri verip dönüşte alan bir `with_shared_cache` ile); önce (1)+(2), sonra (3).

## 13. Uygulama durumu (41. tur, R87)

### C'nin kuralı ve port'un karşılığı
C'de `db->aDb[i].pSchema` bağlantının tek nesnesidir: hazırlık içinden başlayan `sqlite3_prepare` (vtab.c:698 `sqlite3VtabCallConnect` -> xConnect, where.c:1775 `vtabBestIndex` -> xBestIndex, vtab.c:1241 xFindFunction) dış `sqlite3RunParser`ın kullandığı tabloları olduğu gibi görür; şemayı yeniden yüklemez. Port'ta nesneler dış `Parse`ın arenalarındadır (§9). Çözüm "ödünç verme": `Parse::with_schema_lent` (`lend_schema_out` + `lend_schema_back`) arenaları çağrı süresince `DatabaseSet.c_schema_lent`e koyar; iç `adopt_schema_cache` önce oradan alır, iç `release_schema_cache` oraya geri koyar.

### Üç engelin çözümü
1. **İç `release` dış arenaları bırakıyordu** (şema yüklü değilse `None` bırakılıyordu): ödünç alınmış nesneler (`Parse.schema_lent_in`) yüklü olsun olmasın, her koşulda geri verilir; `sqlite3_init_check`in `schema_cache_key=None` yolu da buna dokunmaz.
2. **İç `adopt` `vtab`/`view_busy`/`n_tab_ref` ve `a_schema` konum denetimini sıfırlıyordu**: ödünç nesnelerde yapılmaz (ödünç veren konumu kendisi denetledi; tablo durumu dış hazırlığın yarım işidir).
3. **İç deyim şemayı büyütürse (yükleme, OP_ParseSchema olayı) dış `schema_arena_lens` kayar**: dış nesneler ve iç şema nesneleri arenada iç içe geçer, ayrılamaz. `SchemaCache.grew` iç çalışmanın `schema_arena_lens`inin adopt andakinden farklı bittiğini taşır; dış hazırlık o durumda nesnelerini kendinden sonrasına bırakmaz (C'de karşılığı yok; sonraki hazırlık yeniden yükler). Bu tur ölçülen hiçbir senaryoda tetiklenmedi.
xBestIndex'in dış hazırlığa geri çağrıları (`sqlite3_vtab_rhs_value`, `sqlite3_vtab_collation`) `HiddenCalls` içinde arenaları o an geri alıp tekrar verir.

### Envanter: hazırlık içinden iç içe hazırlık ya da şema araması
| Yer (port) | C karşılığı | Durum |
|---|---|---|
| `vtab_call_constructor` -> `Host::vtab_connect` -> `connect_vtab_misses` -> xConnect | vtab.c:559 `vtabCallConstructor`, :698 `sqlite3VtabCallConnect`, :1302 `sqlite3VtabEponymousTableInit` | ödünç veriyor |
| `vtab_best_index` -> xBestIndex (echo: `SELECT count(*) FROM %Q`) | where.c:1775 | ödünç veriyor; geri çağrılar arenaları geri alıyor |
| `call_vtab_find_scalar` -> xFindFunction | vtab.c:1241 `sqlite3VtabOverloadFunction` | ödünç veriyor |
| `sqlite3_declare_vtab` | vtab.c:`sqlite3_declare_vtab` (aynı `Parse` içinde `sParse`) | dış `Parse`ı kullanıyor, iç hazırlık yok |
| `ensure_vtab_connected` -> `c_find_table` (xConnect içinde, `sqlite3FindTable`) | vtab.c:698 pTab'ı verir | artık ödünç şemayı görüyor; R83'ün `ensure_vtab_connected_found` yolu silindi |
| `prepare_nested` (OP_SqlExec, modül deyimi, ALTER/VACUUM `execSql`, `run_alter_function`) | vdbe.c OP_SqlExec, alter.c `renameEditSql`, vacuum.c | **çalışma anı**, dış `Parse` yok: `c_schema_cache`ten alıyor (zaten paylaşımlı) |
| `sqlite3AnalysisLoad` | prepare.c:411, analyze.c:1979 | aynı `Parse` içinde; C'de ayrı okuma işlemi (aşağıda) |
| `c_prepare_diagnostic` (lib.rs, 12 yer) | yok | hazırlık dışı ön deneme (kendi `Parse`ı); C'de karşılığı yok, bu tur kapsamı dışı |
| `authorize` / `progress_invoke` geri çağrıları | auth.c, util.c | **ödünç verilmiyor**: bu geri çağrılarda kullanıcı SQL hazırlarsa iç hazırlık yeniden yükler (C paylaşır). Her sütun okumasında ödünç verme maliyeti ve kullanım yok. |

### Silinen yamalar
- `ensure_vtab_connected_found` ve `connect_vtab_misses`in `found` parametresi, `VirtualTableRef` taşıması (R83, `5510116d` geri alındı): -37/+12 satır (`vtab.rs`), `lib.rs`/`cgen.rs`te kapanış.
- `c_prepare_while_interrupted`, `CgenHost.deferred_vtab_connect`, `prepare_program_in_session`teki kesinti ön hazırlığı (prob): `cgen.rs` -50, `lib.rs` -20. Kesinti artık `Host::prepare_interrupt_pending` ile bağlantının bayrağını okur (tokenize.c:616: her belirteçte `AtomicLoad(&db->u1.isInterrupted)`); boş/yorum deyimi için (`Stmt` yok) üreteci çağırır.
- **`Source::Refs` silinemedi.** Çalışan bir deyimin içinden hazırlayanlar (`prepare_nested`, `run_alter_function`, `prepare_nested_pragma_program_with`, `c_prepare_diagnostic`) `&ConnectionInner` ister ve yürütme sırasında bağlantı `&mut` verilemez; bu şema paylaşımıyla ilgisiz bir ödünç (borrow) sorunudur. Şema paylaşımı yalnız dış `Parse` tutuyorken gerekliydi (`Source::Lent` tarafı); `Refs` kullanıcılarının dış `Parse`ı yoktu.

### sqlite_stat1 ayrı işlemde (R85'in kalan 3. maddesi)
prepare.c:392 şema tablosunu `sqlite3_exec` ile okur, deyim halt'ında işlem biter (vdbeaux.c `sqlite3VdbeHalt`, başka etkin deyim yoksa); prepare.c:411 `sqlite3AnalysisLoad` -> analyze.c:1979 sqlite_stat1'i ayrı `sqlite3_exec` ile, yeni bir okuma işleminde okur. Port tek işlemde okuyordu: ANALYZE verisi olan bir veritabanında taze bağlantıda `SELECT` hazırlığı C'den 4 G/Ç eksikti. Düzeltme `c_read_schema_rows`ta (iş yoksa ve kullanıcı işlemi açık değilse bölünür).

### G/Ç kanıtı
`sqlite_io_error_pending` sayısı, taze bağlantıda ilk deyim (ANALYZE'lı veritabanı, echo sanal tablosu, görünüm, eponim `pragma_table_info`):
| deyim | C | k10 (taban) | R87 |
|---|---|---|---|
| prepare+step+finalize `SELECT * FROM e1` (echo, ANALYZE'sız) | 21 | 21 | 21 |
| `db eval {SELECT * FROM e1}` | 27 | 23 | 27 |
| `db eval {SELECT * FROM v1}` (görünüm -> echo) | 27 | 23 | 27 |
| `db eval {SELECT * FROM pragma_table_info('t1')}` | 13 | 9 | 13 |
| `db eval {SELECT * FROM t1}` | 14 | 10 | 14 |
| `ALTER TABLE .. RENAME TO` / `ADD COLUMN` / `RENAME COLUMN` | 25 | 21 | 25 |
| `VACUUM` | 45 | 45 | 45 |
| `INSERT INTO t3` (tetikleyicili) | 35 | 31 | 35 |
| `ANALYZE` / `DROP TABLE e1` / `CREATE VIRTUAL TABLE e2` | 32 / 33 / 25 | 28 / 29 / 21 | 32 / 33 / 25 |
| `PRAGMA integrity_check` | 25 | 21 | 21 (kalan: pragma yolu işlemi önceden açıyor, `opened=false`) |
Önceki 4 eksik, tamamen sqlite_stat1'in tek işlemde okunmasındandı (echo senaryosunda iç içe yeniden yükleme G/Ç doğurmuyordu; çünkü iç yükleme tutulan satırlardan okurdu). Paylaşımın kendisinin kanıtı: iç içe `Parse` artık yeniden yükleme yapmıyor (`adopt` ödünç nesneleri `loaded=[true,true]` ile alıyor) ve xBestIndex içinde yükleme yoktu; paylaşım eksik kalan bir ilk denemede (xBestIndex ödünç vermeden) echo `SELECT` +4 G/Ç yaptı.

## 14. Uygulama durumu (42. tur, R89)

### Hazırlık dışı ön denemeler (`c_prepare_diagnostic` ve akrabaları)
Her ön denemenin neyi taklit ettiği ve ne yapıldığı. Ortak neden: çekirdeğin eski doğrulayıcısı bir deyimi reddederdi, ön deneme C'nin iletisini/konumunu "iyileştirirdi". Doğrulayıcı kalktığı için (`statement_not_prepared`) çekirdekten çıkan hata yalnız "not ported: ..." ve C'nin kendi hazırlık hatalarıdır; iyileştirme dalları ulaşılamazdı.
| Yer | Taklit ettiği | Karar |
|---|---|---|
| `refine_prepare_error` (7 `c_prepare_diagnostic` çağrısı: row value misused, BY term out of range, misuse of aggregate, unknown database, ALTER ADD CHECK konumu, `create_name`/`view_upsert` yeniden hazırlığı) | C'nin ileti ve konumu; ileti eşleşmesi çekirdeğin eski iletilerine bağlıydı | silindi (kimlik işlemiydi) |
| `prepare_name_error_offset`, `returning_qualified_column_offset`, `vdbe_host::scalar_when_row_subquery_error` | aynı | silindi |
| `c_rejects_aggregate_order_by` | sqlite3ExprCodeTarget TK_AGG_FUNCTION "misuse of aggregate" | silindi; hata deyimin tek hazırlığından gelir |
| `apply_select_column_names` yedeği | generateColumnNames | silindi; program zaten `c_machine` |
| `Statement::column_decltype` yedeği + AST ile tür çıkarımı (~150 satır) | generateColumnTypes | silindi; yalnız programın `COLNAME_DECLTYPE`ı |
| `prepare_constant_pragma` "unknown database" | sqlite3TwoPartName | yedek silindi; ilk hazırlığın hatası kullanılır |
| `check_create_generated_column_errors` (`c_prepare_quiet`) | CREATE TABLE'ın C hatası (generated column, CHECK parametre/alt sorgu) | silindi; `c_write_of` aynı hatayı deyimin tek hazırlığından verir |
| `prepare_integer_collation_select` (ikinci `c_prepare_quiet`) | sabit tamsayı SELECT'in COLLATE ile "veri yok" yolu | silindi |
| `read_machine_program` quick_check(x) dalı | ikinci hazırlık | `precompiled` (ilk hazırlık) kullanılır |
| `c_integrity_check_collation_error` | pragma.c integrity_check: `sqlite3OpenTableAndIndices` -> `sqlite3KeyInfoOfIndex` -> `sqlite3LocateCollSeq` | silindi; hazırlığın kendisi verir |
`c_prepare_diagnostic`, `c_prepare_shared`, `PrepInner::Shared`, `without_authorizer` ve `ast_walk` modülü ölü kaldı, silindi. Yeni ön deneme eklenmedi.

### `PRAGMA integrity_check` G/Ç (C 25, port 21 -> 25)
Neden pragma yolunun "işlemi önceden açması" değildi: `compile_in_session`ın `c_integrity_check_collation_error` ön denemesi `ensure_schemas_loaded_for_prepare`ı C'nin hazırlığından ÖNCE çağırıyor, çekirdeğin eski şema yükleyicisi sqlite_stat1'i şema satırlarıyla aynı işlemde okuyordu (C: ayrı işlem, prepare.c:392 / :411). Ön deneme silinince hazırlıktaki `c_read_schema_rows` bölünmüş işlemleri kurdu. Ölçüm: `PRAGMA integrity_check`, `quick_check`, `integrity_check(t1)`, `integrity_check(5)`, `main.integrity_check` hepsi C ile aynı (25/25/15/25/25 echo'lu; 17 echo'suz, strace izi aynı sırada).
Yan etki: corruptL-14.1. C'nin hazırlığı başarılı (`extra_schema_checks 0`); çekirdeğin eski yükleyicisi (`ensure_schemas_loaded_for_prepare`) `DBFLAG_EncodingFixed` C'nin yüklemesinde kurulduktan sonra aynı şemayı yeniden yükleyip kodlama denetimini ikinci kez yapıyordu ("attached databases must use the same text encoding"; C yalnız bir kez, prepare.c:327-345). Denetim, C'nin kendi `sqlite3InitOne`ının zaten yüklediği şema için (`DbSlot.c_loaded`) çekirdek yükleyicisinde atlanır. Bir deneme (kontrol pragmaları için ikinci yüklemeyi atlamak) fazladan okuma işlemi doğurdu (nl5: integrity_check 3 xLock çifti), bırakıldı. Kilit günlükleri: nl3 0, nl5 0, nl7 14 satır fark.

### Yapılmayanlar
- Paylaşımlı önbellekte şema `BtShared`a ait (shared8, C 10/10, port 5/10): ölçülmedi/uygulanmadı. Port'ta iki ayrı şema yapısı bağlantıya ait: C'nin nesneleri (`DatabaseSet.c_schema_cache`, arenalar `Parse`a taşınır) ve çekirdeğin eski kataloğu (`DbSlot.schema`). Paylaşım için ikisinin de bağlantılar arası paylaşılan, `Arc` altında bir yapıya (BtShared'da) taşınması ve taşıma (move) modelinin kilitlere dönüşmesi gerekir; arena erişimcileri `&Table` döndürdüğü için (bkz. §9) tasarım kararı gerektirir.
- Bağlantının açık deyim listesi (`sqlite3_next_stmt`, stmt vtab): yapılmadı.

## 15. Uygulama durumu (43. tur, R90)

### Kalan ikinci hazırlıklar
| Yer | Taklit ettiği | Karar |
|---|---|---|
| `c_reindex_collation_error` (compile_in_session, REINDEX'ten önce eski yükleyici) | build.c:5762 `sqlite3FindCollSeq(create=0)` + sqlite3RefillIndex'in `sqlite3LocateCollSeq`ı | silindi. C'nin kararı için `Host::note_collation_entry`/`has_collation_entry`: callback.c:262 (`db->init.busy` iken `findCollSeqEntry(create=1)`) şema yüklenirken kaydı yapar, `sqlite3_reindex` (`coll_seq_exists`) onu görür. Kayıt bağlantının `CollationRegistry.c_entries`inde kalır (aCollSeq). |
| `check_c_prepare_error` ikinci `c_prepare_quiet` | deyimi ikinci kez hazırlamak | silindi; `r90-trace` koşusu (566 dosya: R89'un 540'ı, reindex*, collate*, shell*) hiçbir ikinci hazırlığa uğramadı |
| `prepare_pragma_program` / `prepare_machine_pragma_program` / quick_check yedekleri | aynı | silindi (`c_prepare_quiet`, `c_prepare_with_file_control` ile) |

G/Ç (`sqlite_io_error_pending`, taze bağlantıda ilk deyim, doğrudan ve prepare/step; ANALYZE'lı veritabanı; 27 deyim: REINDEX [yok/t1/i1/collation/yok-ad], SELECT [4 tür], PRAGMA [12 tür], VACUUM, EXPLAIN, INSERT, DROP INDEX, CREATE TABLE, görünüme INSERT): taban 5 deyim farklıydı (REINDEX 32/27/27/27/5, C 36/31/31/31/9: sqlite_stat1 şema işleminde okunuyordu), son: hepsi C ile aynı.

### Eski katalog (`DbSlot.schema`) envanteri
Okuyan/yazan 165 yer (metrik, başlangıç 170). Gruplar ve C karşılığı:
| Grup | Yer (adet) | C karşılığı | Durum |
|---|---|---|---|
| Ad aramaları (`find_relation_in_set`, `find_view_in_set`, `find_user_table_in_set`, `find_virtual_table_in_set`, `resolve_catalog_table`) | db_set.rs ~2200-2480 (~40) | `sqlite3FindTable`/`sqlite3LocateTable` (build.c:370, 421) | açık; kullanıcıları: deyim sınıflaması (lib.rs 9145-9403), stmt_class.rs:169, vdbe_host.rs:191, vtab.rs:1667, lib.rs:12358. `cgen::c_find_table` yalnız tür/sütun sayısı/modül verir: sınıflama için yetmez. |
| Çalışma anı tablo bilgisi (`Host::table_info` STRICT, `index_expr_mask`, without_rowid) | vdbe_host.rs 901-945, 2036, 2334 (~8) | C bu bilgiyi programın P4'ünde taşır (OP_TypeCheck `Table*`, OP_IdxInsert `KeyInfo`) | açık; gerekli iş: programa P4 olarak tablo bilgisi |
| Sıralayıcı iş parçacığı kararı (`has_declared_unique_sort_key`, `binary_without_rowid_sort_table`) | vdbe_host.rs 90-150, 1074 | vdbesort.c'nin kararı, katalogla taklit | açık (AGENTS: karar C'nin yerinde) |
| Şema çerezi/`loaded` | lib.rs 3294-3323, vdbe_host.rs 1119-1123, 1499-1504, 3086, db_set.rs 1387, 1521, 2086 (~15) | `DB_SchemaLoaded`, `pSchema->schema_cookie` | açık; C şemasının `schema_cookie`si `SchemaCache`te var, okuyucular oraya çevrilecek |
| Yükleyici ve "taze" tutma (`ensure_fresh_in_tx_for_schema`, `ensure_fresh_with_rows`, `reload_schema*`, `rebind_collations`) | exec_ctx.rs 399-504, lib.rs 3005-3165, db_set.rs 432-451, 2883 | `sqlite3Init` | açık; `Schema::load_for_schema` kalan çağrıları: `DbSlot::reload_schema` (vtab_calls.rs:254 xCreate sonrası, db_set.rs:2861 TEMP), `Connection::reload_schema` (lib.rs:6098, genel API), `ensure_*` yolları |
| Geçici (TEMP) tetikleyici bağları | db_set.rs 2610-2863 (~15) | `sqlite3FixTriggerStep`/ `pSchema` ayrımı | açık |
| `c_collation_entries` yeniden oynatımı | attach.rs:254, lib.rs 3165/3323/12733, vdbe_host.rs:3695 | aCollSeq (callback.c:262) | C yolu artık Lent kaynakta kaydı kendisi yapıyor; `Source::Refs` için hâlâ yükleyiciden |
| Geri yükleme/sıfırlama | lib.rs `restore_schemas_snapshot`, vdbe_host.rs `savepoint_schema_reset` | `sqlite3ResetAllSchemasOfConnection`, `sqlite3ResetOneSchema` | **bu tur**: eski yükleyiciyi eager çağıran 6 yer kalktı (aşağıda); anlık görüntüyle geri yükleme (`schemas_before`, `schemas_at_open`) duruyor |
| recover.rs, amatch.rs, dbpage.rs, trigger.rs, blob.rs, module_blob.rs | ~25 | çoğu başka `.schema` (ad alanı); `module_blob.rs`, `blob.rs`: tablo adı/kök sayfa | açık |

### Silinen çağrı ailesi: sıfırlamalarda eager eski yükleyici
`Schema::load_for_schema` çağıranları 9 -> 4 (kalkanlar: backup.rs, lib.rs `restore_schemas_snapshot`, `abort_write_statement` `reset_on_fault`, geri alma sonrası döngü, `savepoint_schema_reset`; kalanlar: `DbSlot::reload_schema`, `Connection::reload_schema`, `ensure_*` yolları ve `vacuum.rs`). C sıfırlamada (backup.c:454, main.c:1548-1550, vdbe.c:9656, vacuum.c) şemayı okumaz; sonraki hazırlık okur. Yuvaya `Schema::default()` (yüklenmemiş) konur, sonraki hazırlık yükler. **VACUUM'daki eager okuma (vacuum.rs, yeni dosyanın katalogu) geri kondu:** kaldırınca interrupt.test 3090 -> 3083 (C 3099): eski yükleyicinin okuması `sqlite3_interrupt_count`u azaltan işlemler yapıyor ve C'nin VACUUM'da yaptığı, port'ta karşılığı olmayan VDBE adımlarını (ATTACH'in `sqlite3Init`i, vacuum.c execSql'ler) kazara kısmen taklit ediyor. Asıl fark: VACUUM'da C 9 interrupt kontrolü daha fazla yapıyor; kök bulunmadan bu okuma silinemez.
Hedefli koşular: vacuum/vacuum2/backup/backup2/savepoint/savepoint2/rollback/schema/schema2/trans/trans2/alter/alter3/attach/attach3 hepsi k9 ile aynı sayıda.

### Yapılmayanlar
- Tek C şemasının `BtShared` düzeyine taşınması (shared8) ve açık deyim listesi: yapılmadı. Ön koşul: yukarıdaki tablodaki "açık" gruplar, özellikle ad aramaları ve çerez okuyucuları.
- Bu turun başında k11 gerilemesi: codegen birim testi host'ları `lend_schema_cache`ı düşürüyordu; sözleşme (iki yöntem zorunlu, `LentSchemaSlot`) `b44fab4b`.

## 16. 44. tur (R93)

### checkSchema (Y-71)
| C karar noktası | Port |
|---|---|
| `Parse.checkSchema` koyan yerler (build.c:1334-1335, 1484-1485 begin_table_error; sqlite3LocateTable "no such table"; ...) | codegen zaten koyuyor (`Parse.check_schema`); `sqliters_codegen::take_check_schema()` hazırlığın sonunda `check_schema && !init_busy` bayrağını verir (prepare.c:818) |
| `sqlite3Prepare`: `if( pParse->checkSchema && db->init.busy==0 ) schemaIsValid(pParse)` (prepare.c:818-820) | `prepare_program_in_session`: bayrak varsa `c_schema_valid_check` |
| `sqlite3LockAndPrepare`: yalnız `rc==SQLITE_SCHEMA` ise yeniden hazırlık (prepare.c:860-875) | `c_schema_valid_check()` true (şema sıfırlandı) ise ikinci `compile_in_session` |
Silinenler: `c_sets_check_schema` (ileti metnine bakan), `c_schema_is_valid_probe` (deyim türüne bakan), "açık işlem var" koşulu (lib.rs ~10999). İç içe hazırlıklar (`prepare_nested`) kendi bayrağını tutar, dışarıdakini bozmaz.

### VACUUM kesme sayısı
Kök: (1) ATTACH'in `sqlite3Init` -> `sqlite3InitOne` şema SELECT'i (prepare.c:392) C'de ayrı bir VDBE programı; adımları `sqlite_interrupt_count`u azaltır (vdbe.c:1025). Port'ta eski yükleyici okuyordu, adım yoktu (8 adım). VACUUM'un ATTACH''i için (özel geçici dosya, kilit almaz) artık `read_schema_table` ile çalışıyor; sonunda C gibi okuma işlemi bitiriliyor. (2) C testfixture hata ayıklama derlemesi: `OP_Goto` P5 != 0 iken önceki `OP_ReleaseReg`e döner (vdbe.c:1125-1135); INSERT...SELECT'in her satırında fazladan bir adım. gdb ile (`sqlite3.c:99103` kesme noktası) C'nin VACUUM'u 350 adım, port şimdi 350. interrupt.test 3099 = C. Eski yükleyicinin eager okuması silindi.
Kalan engel: adlı bir dosyanın ATTACH'inde (boş ya da dolu) C'nin şema SELECT adımları hâlâ yok (attach_func eski yükleyiciyle okuyor; ikinci okuma sysfault-2.x'e bir yineleme, nl5'e fazladan xLock/xUnlock çifti ekliyor). Çözüm: attach_func'ın okumasını VM okumasıyla değiştirmek (yuva önce bağlanır, satırlar `read_schema_table`dan gelir).

### Eski katalog
Denendi, kapanmadı: dört `ReadSchema` yerinde `slot.schema.loaded` yerine `slot.c_loaded` (C `DB_SchemaLoaded` aynası) okumak alter2, corrupt2, dbstatus2, e_uri, lock, schema3, shared, temptable dosyalarını k11'e göre düşürdü (iki aynanın anlamı henüz aynı değil: `c_loaded` C yüklemesiyle, `schema.loaded` eski yükleyiciyle işaretleniyor); geri alındı. Kalan `schema.loaded`/`schema_cookie` okuyucuları: lib.rs ensure_*/refresh_open_tx_schemas, exec_ctx.rs ensure_read_db/ensure_write_db, vdbe_host.rs meta_and_generation/cookie yazma, cgen.rs 1440/2136 (veritabanı bilgisi), db_set.rs TEMP/çerez. Engel: C şemasının `schema_cookie`si `SchemaCache`te ama codegen `DatabaseInfo` ve `OP_Transaction` karşılaştırması hâlâ eski çerezi kullanıyor; ad aramaları (`find_relation_*`) için deyim sınıflaması C şemasından tür/sütun/modül dışında bilgi gerektiriyor.

### Ek bulgular (R93)
- `schemaIsValid` yalnız yüklü şemanın çerezi değişmişse SQLITE_SCHEMA verir (prepare.c:556-558); `c_schema_valid_check` buna göre (`c_schema_cookie_changed`).
- InitOne kodlama denetimi (prepare.c:336-344) codegen `init_one`'da, host yöntemi `file_text_encoding`; R89'un `!c_loaded_before` koşulu yüzünden çekirdekteki tek kopya hiç çalışmıyordu.
- RETURNING geçici tetikleyicisi: `sqlite_returning_<indeks>` adı Parse başınadır (build.c:1555), her iki bırakma dalında silinir.
- OP_Transaction SQLITE_SCHEMA: `changeCntOn=0` (vdbe.c:4392-4395) => `changes()` korunur.
- C'nin testfixture'ı SQLITE_DEBUG: `OP_Goto` P5 fazladan `OP_ReleaseReg` adımı (vdbe.c:1125-1135) `sqlite_interrupt_count`u etkiler. gdb ile adım izi: `sqlite3.c:99103` kesme noktası (`target/koord/r93/gdb2`).
- Eski katalog metriği 165 (değişmedi). `c_loaded` aynasını `schema.loaded` okuyucularının yerine koymak (4 yer) alter2/corrupt2/dbstatus2/e_uri/lock/schema3/shared/temptable'ı düşürdü; iki bayrağın kurulduğu anlar eşitlenmeden denenmemeli.

## 17. 45. tur (R96)

### ATTACH şema yüklemesi (Y-72)
| C karar noktası | Port |
|---|---|
| attach.c:213-220 yuva bağlanır (`db->nDb++`), sonra `sqlite3Init` (attach.c:271) | `attach_func` yalnız dosyayı açar ve yuvayı `Schema::default()` ile bağlar; yükleme `WriteHost::init_attached_schema` |
| prepare.c:360-368 `sqlite3BtreeBeginTrans` (`openedTransaction`) | `retry_btree(begin_read)` |
| prepare.c:327-345 kodlama denetimi | okuma işleminden sonra, SELECT'ten önce (`attached databases must use the same text encoding...`) |
| prepare.c:392 `sqlite3_exec` şema SELECT'i ayrı program | `read_schema_table` (adımları `sqlite_interrupt_count`a girer); eski katalog aynı okuma işleminde b-tree satırlarından kurulur |
| prepare.c:410-417 `sqlite3BtreeCommit` | `end_read_if_unused` |
| attach.c:276-290 hata: kapat, `sqlite3ResetAllSchemasOfConnection`, `nDb=iDb` | `detach_slot` + `c_reset_all_schemas` |
Silinen: `attach_func`'ın eski okuması ve `z_file.is_empty()` ayrımı. adlı dosya için nl3/nl5 C ile aynı, nl7 14 = k13, sysfault 1380 = C, interrupt 3099, attach* = C, ioerr.test k13 ile aynı.

Açık: ioerr-5'te C 43, port 47 G/Ç işlemi (CREATE TABLE ATTACH'tan sonraki ilk deyimde C 5, port 9). Fazla 4 işlem (kilit/oku/kilit aç döngüsü) CREATE hazırlığında `CgenHost::schema_rows(i_db=0)`ın ana şemayı yeniden okumasından: üreteç şema önbelleği (`adopt_schema_cache`) o hazırlıkta bulunamıyor (`take_schema_cache` None), ATTACH çalıştıktan sonraki ilk hazırlıkta. ATTACH'tan önce SELECT yapılınca aynı. k13'te de böyle (ATTACH'a bağlı değil, nDb değişince önbellek kaybı). Sonraki adım: önbelleğin nerede düştüğünü bul (`keep_schema_cache` çağrıları).

### enc-11.2
Kök: UTF-16 için kayıtlı harmanlama, UTF-8 değerle çağrılınca C değeri UTF-16'ya çevirir (vdbeCompareMemString -> sqlite3VdbeMemTranslate, READ_UTF8: taşkın dizi bitlerinin verdiği karakter). Port `String::from_utf8_lossy` kullanıyor, geçersiz UTF-8 U+FFFD olarak gidiyordu. `c_utf8_text` (types/value.rs) üç girişte (vdbemem.rs from_custom, lib.rs call_scoped_collation_in_session, decode_bytes). Uyarı: C'de aynı harmanlamanın UTF-8 kaydı varsa baytlar çevrilmeden gider; port `&str` aldığı için orada yaklaşık.

### Eski katalog: `c_loaded` / `schema.loaded`
Kök (R93'ün 8 dosyası): iki bayrak farklı anlarda kuruluyor. (1) `c_mark_schemas_loaded` hazırlığın başında, eski yükleyiciden önce çağrılıyor (lib.rs "c_reads_schema" bloğu); (2) eski katalog çerez değişince yerinde tazeleniyor (`refresh_open_tx_schemas`, `ensure_fresh_in_tx_for_schema`), C şeması değil; (3) yükleme hatasında (`unsupported file format`) C şeması yüklenmemiş kalmalı (prepare.c initone_error_out), port `c_loaded`ı işaretli bırakıyordu.
Yapılan: `ensure_schemas_loaded_for_prepare` `already_loaded`/`prev_loaded` = `c_loaded && schema.loaded` (ikisi birden); hata yolunda `c_clear_schema`; ReadSchema "yüklü mü" denetimleri (lib.rs, module_blob.rs) `c_loaded`; denetim hazırlık başında alınır (`c_unloaded_bt`, işaretlemeden önce). R93'ün düşen 8 dosyası = k12. `WriteHost` modül deyimi (`run_module_statement_once`) hâlâ `schema.loaded`: `c_loaded` yapınca rtreeconnect (cargo) kırılıyor (iç içe vtab connect). `replace_schema`da `c_clear_schema` denendi: group65 (cargo) kırıldı, geri alındı.
Okuyucular silinmedi: bayrak okuyucuları yalnız C bayrağına çevrilemedi (AND hâlinde); metrik 165 -> 162.

## 18. 46. tur (R98)

### ATTACH sonrası şema önbelleği kaybı (Y-72, ioerr-5)
| C karar noktası | Port |
|---|---|
| attach.c:271 `sqlite3Init` ATTACH'ta yeni yuvanın şemasını yükler; main'in şeması sıfırlanmaz | ATTACH sonrası ilk hazırlıkta üretecin `a_schema[2]`si yüklenmemiş (şema satırları çekirdekte, yük yok) |
| attach.c:276-290 yalnız hata yolunda `sqlite3ResetAllSchemasOfConnection` | `Parse::release_schema_cache` `any(!loaded)` ile önbelleğin tamamını (main dahil) düşürüyordu |
Kök: ATTACH'tan sonra şemaya ihtiyaç duymayan ilk hazırlık (SELECT 'x' gibi) yeni yuvayı yüklemeden bitiyor, `release_schema_cache` hepsini bırakıyor; sonraki CREATE main'i yeniden okuyor (+4 G/Ç). Düzeltme: yüklenmemiş ve hiç dokunulmamış (`at == None`) yuva önbelleği düşürmez; yarım kalmış yük (`init_read_err`, `at` dolu) düşürür. ioerr-5: C 219 ad, port 235 -> 219. ioerr.test C ile fark 24 -> 0.

### Bayrak çifti (denendi, kapanmadı)
`ensure_schemas_loaded_for_prepare`'in üç `c_loaded && schema.loaded` denetimi ve `run_module_statement_once` `c_loaded`a çevrildi: cargo'da 13 yeni ad düştü (taban 59): rtree_ext_rtreeconnect (sqliteint.rs adopt `a_tab[id.ix()]` sınır dışı: iç içe vtab connect'te lent önbelleğin a_tab'ı kısa), vtab6, v6b_schema_init_order (2), v6b_codegen_snapshot (OP_Transaction P2 cookie), group64_strict_without_rowid (2), schema_cookie_and_generation_follow_c, deferred_flag..., eliminated_subquery..., scalar_prepare..., temp_schema_is_checked..., values_coroutine.... Birim testler `schema.loaded`ı tek başına kurar; C bayrağı kurulmadan yüklü sayılıyor. Geri alındı. Sonraki adım: önce rtreeconnect kökü (iç içe connect'te `c_loaded` iken lent önbellek yok -> a_tab uyumsuz), sonra testlerin kurulumları `c_loaded`a çevrilir.
