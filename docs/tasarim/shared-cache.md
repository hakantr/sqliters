# Ortak önbellek (shared cache): envanter ve tasarım

Kaynak: C trunk `sqlite/src` (referans 2da5f515). C, `SQLITE_OMIT_SHARED_CACHE` tanımlı değilken ortak önbelleği derler
(varsayılan). Port'ta bugün hiç yok: `sharable` yalnız `SQLITE_DEBUG` (`sqliters_types::debug_enabled()`) ile
`cgen.rs:1946`'da true; `sqlite3_enable_shared_cache` Tcl'de `noop_zero` (harness.rs:509), `shared_cache` yeteneği `false`
(harness.rs:770). Bu belge kapalı bir envanterdir: C'deki her yer, port'taki karşılığı ya da "YOK".

Kısaltmalar: bt = `crates/sqliters-btree/src/lib.rs`, cg = `crates/sqliters-codegen/src`, core = `crates/sqliters-core/src`.

## A. Envanter

### A1. btree.c / btreeInt.h / btree.h

| # | C yeri | Ne yapar | Port'ta bugün |
|---|---|---|---|
| 1 | btree.c:75-89 `sqlite3SharedCacheList` (SQLITE_WSD, STATIC_MAIN muteksi) | süreç genelinde `BtShared` listesi | YOK |
| 2 | btree.c:91-104 `sqlite3_enable_shared_cache(enable)` | `sqlite3GlobalConfig.sharedCacheEnabled` (sqliteInt.h:4401) | YOK (Tcl `noop_zero`) |
| 3 | btree.c:170-391 BtLock işlevleri: `hasSharedCacheTableLock` (228, yalnız assert), `hasReadConflicts` (319, assert), `querySharedCacheTableLock` (339-389), `setSharedCacheTableLock` (411-466) | tablo kilidi sorgusu/ekleme | YOK |
| 4 | btree.c:477-521 `clearAllSharedCacheTableLocks`, 523-539 `downgradeAllSharedCacheTableLocks` | kilitleri bırak / READ'e indir; `BTS_PENDING`, `BTS_EXCLUSIVE` temizliği | YOK |
| 5 | btree.c:2617-2619 `p->lock.pBtree/iTable=1` | Btree'nin kendi sayfa-1 kilidi | YOK |
| 6 | btree.c:2622-2700 `sqlite3BtreeOpen` ortaklık araması: `isTempDb==0 && (isMemdb==0 \|\| SQLITE_OPEN_URI)`; `SQLITE_OPEN_SHAREDCACHE` ise `p->sharable=1`, tam yol adı (`sqlite3OsFullPathname`, bellek-içi adlıda ad olduğu gibi), `STATIC_OPEN`+`STATIC_MAIN` muteksleri, listede `strcmp(tam yol, sqlite3PagerFilename)` ve `sqlite3PagerVfs()==pVfs`; aynı `db` aynı BtShared'i ikinci kez açarsa `SQLITE_CONSTRAINT` (2672-2678); `pBt->nRef++` | YOK |
| 7 | btree.c:2685-2699 `#ifdef SQLITE_DEBUG else p->sharable=1` | debug'da sharable | VAR (`cgen.rs:1946`) |
| 8 | btree.c:2776-2790 yeni BtShared: `nRef=1`, listeye ekleme (`pBt->pNext`) | | YOK |
| 9 | btree.c:2795-2824 aynı bağlantının sharable Btree'leri `pPrev/pNext` ile `BtShared` adresine göre artan sırada bağlanır (btmutex.c `btreeLockCarefully` buna dayanır; port'ta adres yerine slot kimliği); `pBt->mutex` (SQLITE_MUTEX_FAST) açılışta ayrılır | | YOK |
| 10 | btree.c:2843-2845 `sqlite3BtreeSchema(p,0,0)==0` ise varsayılan önbellek boyutu (ortak önbelleğe katılırken değişmez) | | YOK |
| 11 | btree.c:2866-2900 `removeFromSharingList`: `nRef--`, 0 olunca listeden çıkar | | YOK |
| 12 | btree.c:2984-3010 `sqlite3BtreeClose`: `!p->sharable \|\| removeFromSharingList(pBt)` ise BtShared'i serbest bırak; yoksa yalnız Btree'yi bağlı listeden çıkar | | YOK |
| 13 | btree.c:3664-3695 `sqlite3BtreeBeginTrans`: yazma isteği ve `pBt->inTransaction==TRANS_WRITE` ya da `BTS_PENDING` ise `pBlock=pBt->pWriter->db`; `wrflag>1` iken başka bir Btree'nin kilidi varsa onun `db`'si; engel varsa `sqlite3ConnectionBlocked` + `SQLITE_LOCKED_SHAREDCACHE`; sonra sayfa-1 okuma kilidi sorgusu `querySharedCacheTableLock(p, SCHEMA_ROOT, READ_LOCK)` | YOK |
| 14 | btree.c:3783-3802 `TRANS_NONE` iken `nTransaction++` ve `p->lock`'u `pBt->pLock` başına bağla; yazmada `pBt->pWriter=p`, `BTS_EXCLUSIVE` (`wrflag>1`) | YOK |
| 15 | btree.c:4380-4396 `btreeEndTransaction`: `nVdbeRead>1` ise `downgradeAllSharedCacheTableLocks`, değilse `clearAllSharedCacheTableLocks`; `nTransaction--` | YOK |
| 16 | btree.c:4742,4744, 9524, 9917-9918 asserts (`hasSharedCacheTableLock`, `hasReadConflicts`) | yalnız debug | YOK |
| 17 | btree.c:11488-11499 `sqlite3BtreeSchema`: şema `BtShared`'te (`pBt->pSchema`, `xFreeSchema`), ilk isteyen ayırır | | YOK; port'ta şema bağlantının (`DatabaseSet.c_schema_cache`, `Schema` eski yükleyici) |
| 18 | btree.c:11510-11520 `sqlite3BtreeSchemaLocked` (`querySharedCacheTableLock(p, SCHEMA_ROOT, READ_LOCK)`) | | YOK |
| 19 | btree.c:11526-11560 `sqlite3BtreeLockTable(p,iTab,isWriteLock)`: `p->sharable` ise `querySharedCacheTableLock` + `setSharedCacheTableLock` | | YOK |
| 20 | btree.c:11674-11695 `sqlite3BtreeSharable`, `sqlite3BtreeConnectionCount` (`pBt->nRef`) | | cg `DbInfo.sharable` alanı var (sqliteint.h:1209), sayı YOK |
| 21 | btree.c `saveAllCursors(pBt, iRoot, pExcept)` ve `btreeInvokeBusyHandler`; bir bağlantının yazması öbür bağlantıların imleçlerini kaydeder (`BtShared.pCursor` listesi bağlantılar arası ortaktır) | port'ta `Btree.bcs` (btcursor.rs) bağlantıya ait, tek bağlantı |
| 22 | btreeInt.h:360 `BtLock`, 452 BtShared alanları (`pLock`, `pWriter`, `nRef`, `pNext`, `inTransaction`, `nTransaction`, `BTS_EXCLUSIVE`=0x40, `BTS_PENDING`=0x80, `BTS_PAGESIZE_FIXED`), Btree alanları (`sharable`, `locked`, `hasIncrblobCur`, `wantToLock`, `pNext/pPrev`, `lock`) | | YOK |
| 23 | btree.h:93-94 `sqlite3BtreeSchemaLocked`, `sqlite3BtreeLockTable`; 399-431 `sqlite3BtreeEnter*/Leave*/Holds*Mutex*`, `sqlite3SchemaMutexHeld` | | YOK |

### A2. btmutex.c (satır 19-315, `#ifndef SQLITE_OMIT_SHARED_CACHE`)

`sqlite3BtreeEnter` (btreeLockCarefully, `p->locked`, `wantToLock`, kilitleme sırası), `sqlite3BtreeLeave`, `sqlite3BtreeEnterCursor/LeaveCursor`
(305-312), `sqlite3BtreeEnterAll/LeaveAll` (200-222, 280-300), `sqlite3BtreeHoldsMutex` (161), `HoldsAllMutexes` (223), `sqlite3SchemaMutexHeld`
(252), `sqlite3BtreeLeaveAll`. Port'ta YOK: bağlantı başına tek "kapı" (`ConnectionShared.gate_busy`, lib.rs:1844) var, her kip
serileştiriyor (lib.rs:1830).

### A3. Bağlantı ve açılış

| C yeri | Ne | Port |
|---|---|---|
| main.c:3291-3296 URI `cache=shared`/`cache=private` → `SQLITE_OPEN_SHAREDCACHE`/`PRIVATECACHE` | `core/uri.rs:216-221` `cache=` değerini doğrular (`no such cache mode: %s`), ama bayrağı sonuca taşımaz; bayrak sabitleri tanımlı (vfs lib.rs:176-177) | bayrak YOK |
| main.c:3426-3430 `PRIVATECACHE` → `SHAREDCACHE` silinir; yoksa `sharedCacheEnabled` ise eklenir | | YOK |
| main.c:3437- `flags` izinli bitler | | kısmen |
| main.c ATTACH: attach.c:80-130 `sqlite3BtreeOpen(..., db->openFlags)` (aynı bayraklar) | | `attach.rs:84` bayrakları geçirir; sharing yok |
| attach.c:260-273 `sqlite3BtreeEnterAll` | | YOK |
| main.c:921-959, 1247-1264, 1533-1552, 1915-1923, 4117-4173 `BtreeEnterAll/LeaveAll` (close, rollback, wal_checkpoint, ...) | | YOK |
| main.c:1589 `SQLITE_LOCKED_SHAREDCACHE` ad dizgisi (`sqlite3ErrName`) | | harness/`errName` denetlenecek |

### A4. Şema paylaşımı ve hazırlama

| C yeri | Ne | Port |
|---|---|---|
| prepare.c:238, 477-490, 556 `sqlite3InitOne`/`sqlite3Init`: şema BtShared'te; `DB_SchemaLoaded` Schema üzerinde, ilk bağlantı yükler, ötekiler hazır bulur (`pDb->pSchema = sqlite3SchemaGet(db, pBt)`, build.c) | | YOK (her bağlantı kendi şemasını yükler) |
| prepare.c:772-795 `sqlite3Prepare`: `!db->noSharedCache` iken her `aDb[i].pBt` için `sqlite3BtreeSchemaLocked` → `"database schema is locked: %s"` (`SQLITE_LOCKED_SHAREDCACHE`), `READ_UNCOMMITTED` bunu delmez | | YOK |
| prepare.c:611 `if( pParse->nTableLock ) sqlite3DbNNFreeNN(db, pParse->aTableLock)` | | n/a |
| prepare.c:891-902 `sqlite3LockAndPrepare`: `sqlite3BtreeEnterAll`/`LeaveAll` | | YOK |
| build.c:27-116 `TableLock`, `sqlite3TableLock` (`!sqlite3BtreeSharable(pBt)` ise çık, aynı tablo için en yüksek kilit), `codeTableLocks` → `OP_TableLock` (build.c:245 `sqlite3FinishCoding`) | | VAR: `cg/schema.rs:455-470`, `cg/build.rs:93-96`; yalnız `sharable` false iken hiç eklenmez |
| sqliteInt.h:3937-4032 `Parse.nTableLock/aTableLock` | | VAR (`p.a_table_lock`) |
| `sqlite3TableLock` çağıranlar: build.c:1005 (CREATE), 3927 (DROP/`sqlite3CodeDropTable`), insert.c:39, 2978, 3461-3462 (xfer), delete.c:480, select.c:9309, pragma.c:1592, 1601 (foreign_key_check), analyze.c:227, 1052, vtab.c:1253 (`vtabLockShadowTables`) | | cg'de hepsi çağrılıyor mu denetlenecek (ddl.rs:143,488, fkey.rs:663, insert.rs:2061-2063 görüldü) |
| vdbeaux.c:2080-2085 `sqlite3VdbeUsesBtree`; vdbeaux.c:2124-2160 `sqlite3VdbeEnter/Leave` (`lockMask`, `btreeMask`) | | `vdbeaux.rs:774` var; `Enter/Leave` YOK |
| vdbe.c:8576-8610 `OP_TableLock`: `isWriteLock \|\| 0==(db->flags&SQLITE_ReadUncommit)` ise `sqlite3BtreeLockTable`; `SQLITE_LOCKED_SHAREDCACHE` ise `sqlite3VdbeError("database table is locked: %s", p4)` (8604) | | opcode `vdbe.rs:2692, 7822`'de NO-OP |
| vdbe.c:8408 `sqlite3BtreeHoldsMutex` (OP_Transaction, OP_Savepoint ...) | | n/a |
| vdbeInt.h:727-733 `Vdbe.lockMask`, `aMutex` | | YOK |
| vdbeblob.c:176-357 `sqlite3_blob_open`: `sqlite3BtreeEnterAll`, `OP_TableLock` programı (296, 319); 436-540 `BtreeEnterCursor/LeaveCursor`; vdbeblob.c:320 `#ifdef OMIT_SHARED_CACHE` (lockTable) | | blob_open port'u var (modul-sql); `TableLock` satırı `module_blob.rs:181` |
| vdbeapi.c `sqlite3_step`: `sqlite3_mutex_enter(db->mutex)` | | n/a (kapı) |
| vtab.c:1232-1276 `vtabLockShadowTables` (sharable ise gölge tablolara yazma kilidi) | | cg/vtab.rs:639 VAR |
| vtab.c:278, 315 `sqlite3BtreeHoldsAllMutexes` assert | | n/a |
| alter.c:141, 403, 583, 1757-1893, 2002-2246, 2483, 3038, analyze.c:198..., trigger.c:226.., insert.c:501..: `BtreeEnterAll`/`SchemaMutexHeld` (şema muteksi) | | n/a (bağlantı kapısı) |

### A5. `read_uncommitted`

| C yeri | Ne | Port |
|---|---|---|
| sqliteInt.h:1915 `SQLITE_ReadUncommit` | bayrak | VAR (consts.rs:56, pragma_table.rs:115) |
| pragma.c (`PragTyp_FLAG`) `read_uncommitted` | PRAGMA ile açma/kapama | VAR (ortak bayrak yolu) |
| btree.c:243, 324, 346, 426 (`hasSharedCacheTableLock`/`hasReadConflicts`/`querySharedCacheTableLock`/`setSharedCacheTableLock` assert'leri) | okuma kilidi atlanır | YOK |
| vdbe.c:8594 `OP_TableLock` | okuma kilidi atlanır | YOK |
| prepare.c:791 | şema kilidi delinmez | YOK |
| btree.c `sqlite3BtreeCursor`/`btreeCursor`: `BTCF`/sayfa 1'i okuma kilidi (`querySharedCacheTableLock` çağrıları `sqlite3BtreeCursor` içinde) | | YOK |

### A6. Diğer

| C yeri | Ne | Port |
|---|---|---|
| status.c:264-280 `SQLITE_DBSTATUS_CACHE_USED_SHARED` (`nByte / sqlite3BtreeConnectionCount(pBt)`), `CACHE_USED` (tam) | | `dbstatus.test`'in ortak parçası atlanıyor |
| backup.c:317 ve `sqlite3BtreeEnter`/`Leave` kullanımı (backup_step içinde `sqlite3BtreeEnter(p->pSrc)`) | | n/a |
| vacuum.c (VACUUM, kaynak ve hedef Btree'ler `sqlite3BtreeEnter`) | | n/a |
| notify.c (`sqlite3ConnectionBlocked/Unlocked/Closed`, `sqlite3_unlock_notify`): btree.c:3689, 4440... `sqlite3ConnectionBlocked`; ortak önbellek kilidi (`SQLITE_LOCKED`) açılınca bildirim | | YOK (kapsam dışı: `unlock_notify` yeteneği C'nin testfixture'ında 0; `notify*.test`, `thread00*` dışı) |
| loadext.c:90 `sqlite3_enable_shared_cache` API tablosu | | API yok |
| os_setup.h:70 `SQLITE_OMIT_SHARED_CACHE` | | n/a |
| test1.c:1750-1790 `sqlite3_enable_shared_cache ?BOOLEAN?` Tcl komutu, 9581-9583 komut tablosu; test_btree.c:20-45 `sqlite3_shared_cache_report` (liste: dosya adı + `nRef` çiftleri); test3.c:220- `btree_*` komutları (`btree_open`, `btree_begin_transaction`, ... `#ifndef SQLITE_OMIT_SHARED_CACHE` parçası: `btree_...` kilit tabloları) ; test_config.c:656-659 `sqlite_options(shared_cache)` | | harness.rs:509, 770, 15127 |
| `sqlite3_db_config`/`PRAGMA` yok; `SQLITE_OPEN_SHAREDCACHE=0x20000`, `PRIVATECACHE=0x40000` | | tanımlı |

## B. Port mimarisi: neden iş büyük

- `sqliters_btree::Btree` C'nin `Btree` + `BtShared` + sayfa önbelleğinin birleşimidir: `pager: Pager` alanı doğrudan içindedir (bt lib.rs:329-330);
  imleç tabloları, `bcs` (btcursor.rs), `vcursors` (pins.rs) bağlantıya aittir. `Btree` değeri `DatabaseSet.slots[i]`'de (db_set.rs:350-354) bağlantıya özel sahiplikte.
- Şema iki yerde: eski yükleyici (`schema.rs` `Schema`) ve C portunun `SchemaCache` (`DatabaseSet.c_schema_cache`, db_set.rs:353), ikisi de bağlantıya özel.
- `Connection` = `Arc<ConnectionShared>` + iç kilit (kapı); iş parçacıkları arasında bir bağlantı serileşir (lib.rs:1830).
- `core`'da `DbSlot.btree: Option<Btree>` (db_set.rs:111) genel alanı ~313 yerde doğrudan kullanılıyor (grep `.btree`); `sqliters-btree` içinde `self.pager` 550 yerde (yalnızca `Btree` içi).
  Yani C2'nin "ödünç alma" tasarımı btree kodunu değiştirmez; asıl iş `DbSlot.btree` erişimlerini enter/leave'e bağlamak ve bağlantıya özel durumu (bağlantının `inTrans`, kilit listesi, imleç sahipliği) `Btree`'den ayırmaktır.

## C. Tasarım (C'nin yerlerine dayalı)

**C1. İki katman: `BtShared` (paylaşılan) ve `Btree` (bağlantıya ait).**
`Btree` bugünkü birleşik yapı, C'deki `BtShared` karşılığı olarak kalır (pager, sayfa önbelleği, imleç tabloları, `inTransaction`, `nTransaction`,
`BtLock` listesi `pLock`, `pWriter`, `btsFlags`, şema), süreç genelindeki kayıt `static SHARED_CACHE_LIST: Mutex<Vec<Arc<SharedSlot>>>`
(= `sqlite3SharedCacheList`, btree.c:85, STATIC_MAIN muteksinin karşılığı) içinde `Arc<SharedSlot>` olarak durur:

```text
struct SharedSlot { key: (String /*tam yol*/, vfs kimliği), n_ref: AtomicUsize, state: Mutex<Option<BtShared>>, cv: Condvar }
struct BtreeHandle { slot: Arc<SharedSlot>, sharable: bool, in_trans: TransState, lock: BtLock{iTable=1,eLock}, ...bağlantıya özel }
```

Açılışta (btree.c:2622-2700): `sharable` ise tam yol adı (bellek-içi adlıda ad) ve VFS ile listede aranır; aynı `db` ikinci kez bulursa `SQLITE_CONSTRAINT`
(2672-2678); bulunursa `n_ref++` ve yeni bir `BtreeHandle` aynı `SharedSlot`'a bağlanır; bulunmazsa yeni slot listeye eklenir (2776-2790).
Kapanışta (2984-3010, `removeFromSharingList` 2866-2900) `n_ref--`; 0 olunca slot listeden çıkar ve `BtShared` düşer.

**C2. Muteks noktaları.** C'deki `sqlite3BtreeEnter/Leave` (btmutex.c) çağrı noktaları, `Btree`'ye girişte `slot.state` kilidinin alınması ve çıkışta bırakılması
olur. Rust'ta `MutexGuard` yaşam süresi sorunu için tasarım "ödünç alma" (check-out): `state: Mutex<Option<BtShared>>`; `enter` değeri `take()` eder
(başkası tutuyorsa `Condvar` ile bekler, C'deki `sqlite3_mutex_enter` karşılığı), `leave` geri koyar. Böylece `BtShared` sahipliği geçici olarak çağıran bağlantıdadır
ve `Btree`/`Pager` kodu bugünkü gibi `&mut self` ile değişmeden çalışır. `sqlite3BtreeEnterAll` (btmutex.c:280-300) bağlantının bütün sharable Btree'lerini
`db->aDb` sırasında girer; kilitleme sırası `btreeLockCarefully`'in sırasıdır (deadlock yok). `sqlite3_step`, `sqlite3Prepare`, `sqlite3_blob_*`, `close`, `rollback`,
`wal_checkpoint` giriş noktaları C'nin `EnterAll` çağrı yerleridir (A3-A4 tabloları).

**C3. Tablo kilitleri.** `BtLock { table: Pgno, lock: u8, owner: BtreeId }` listesi `BtShared.p_lock`'ta; `querySharedCacheTableLock`, `setSharedCacheTableLock`,
`clearAllSharedCacheTableLocks`, `downgradeAllSharedCacheTableLocks` btree.c:339-539'un birebir portu, `BTS_EXCLUSIVE/PENDING` `btsFlags`'te.
`OP_TableLock` (vdbe.c:8592-8609) `sqlite3BtreeLockTable`'ı çağırır (`isWriteLock || !ReadUncommit`), `SQLITE_LOCKED_SHAREDCACHE` ise
`"database table is locked: %s"`. `BeginTrans` (3664-3695, 3783-3802) ve `btreeEndTransaction` (4380-4396) kilit/yazar bakımını yapar. Kayıtlı `OP_TableLock` zaten
üretiliyor (cg/build.rs:93-96); VDBE tarafı kancası eklenir.

**C4. Şema paylaşımı (btree.c:11488-11499).** `BtShared.p_schema` (xFreeSchema ile): `Arc<SchemaState>` ya da `Mutex`'li `SchemaCache`; hem eski `Schema` hem
`c_schema_cache` bağlantıdan `BtShared`'e taşınır (aynı dosyaya bağlı bütün bağlantılar tek şemayı görür, ilk yükleyen `DB_SchemaLoaded` kurar).
`prepare.c:772-795` şema kilidi denetimi `sqlite3BtreeSchemaLocked` ile.

**C5. Okunmamış okuma (`read_uncommitted`).** Yalnız `querySharedCacheTableLock`/`setSharedCacheTableLock`/`OP_TableLock`/`hasReadConflicts` yollarında
(`btree.c:243, 324, 346, 426`, vdbe.c:8594); `SQLITE_ReadUncommit` bayrağı zaten var. Pager düzeyinde "kirli okuma" C'de yok; yalnız kilit atlanır.

**C6. İmleçler.** `saveAllCursors(pBt, iRoot, pExcept)` ortak imleç listesi gerektirir: `BtShared.pCursor` ortak, her imleç hangi `BtreeHandle`'a ait olduğunu bilir.
Port'ta `bcs` (btcursor.rs) ve `vcursors` (pins.rs) bağlantıya aitti; ortak `BtShared`'e taşınmalı, imleç sahibi alanı eklenmeli.

## D. Adım planı (her adım ayrı commit, aralarda `shared*`, `attach*`, `backup*`, `pager*`, tam denetim)

1. Önkoşul yeniden yapılandırma: `Btree` → `BtShared` + `BtreeHandle` ayrımı (C1) ve `enter/leave` (C2). Tek bağlantıda davranış değişmeden (bütün test aileleri eşit).
2. Kayıt + açılışta paylaşım (btree.c:2622-2790, 2866-2900, 2984-3010), `sqlite3_enable_shared_cache`, `cache=shared|private`, `SQLITE_OPEN_SHAREDCACHE/PRIVATECACHE`
   (main.c:3291-3296, 3426-3430), `sqlite3_shared_cache_report`.
3. Tablo kilitleri + `OP_TableLock` + BeginTrans/EndTrans bakımı (C3).
4. Şema paylaşımı (C4) + prepare.c:772-795.
5. `read_uncommitted` (C5), `saveAllCursors` bağlantılar arası (C6).
6. `shared_cache` yeteneğini aç (`harness.rs:770` + komutlar), liste dosyalarını koştur.

## E. Durum

### D1 (22. tur): tür ayrımı YAPILDI, enter/leave noktaları D2'de

Tasarım koda karşı yeniden denetlendi; değişiklik: ayrım "alanları iki yapıya taşıma" değil, C'nin kendi ayrımıdır.
C'de `BtShared` zaten pager, sayfa önbelleği, imleç listesi (`pCursor`), `inTransaction`, `pLock`, `pWriter`, `btsFlags`,
şema ve `pTmpSpace`'i taşır; `Btree` yalnız `sharable`, `locked`, `wantToLock`, `pNext/pPrev`, `lock`, `inTrans`, `hasIncrblobCur`
tutar. Bu yüzden port'taki imleç tabloları (`bcs`, `vcursors`, `cursor_slots`) `BtShared`'te KALIR (C'de de öyle; `BtCursor.pBtree` sahibi gösterir,
sahip alanı C6'da eklenir) ve eski "bağlantıya özel durumu ayır" işi yalnızca şu kadardır:
- `sqliters_btree::BtShared` = eski `Btree` yapısı, yöntemleri değişmedi (btree.c/btreeInt.h `BtShared`);
- `sqliters_btree::Btree` = C `Btree` tutamacı: `shared: Option<BtShared>` (ödünç alınmış), `slot: Option<Arc<SharedSlot>>`, `sharable`, `locked`, `want_to_lock`;
  `Deref/DerefMut` ile `BtShared`'e açılır, böylece bağlantı tarafındaki ~313 `.btree` kullanımı değişmedi (özel tutamaç `BtShared`'e sahiptir, `enter/leave` işlemsizdir: btmutex.c:118);
- `SharedSlot` = kayıt girdisi (`BtShared` + `nRef`, `Mutex<Option<BtShared>>` + `Condvar`), `lock/try_lock/unlock` = `lockBtreeMutex/btreeLockCarefully/unlockBtreeMutex` (btmutex.c:27-120);
  `Btree::enter/leave/holds_mutex` = `sqlite3BtreeEnter/Leave/HoldsMutex` (btmutex.c:105-182), birim testi `shared_slot_tests`.
Tek bağlantıda hiçbir tutamaç `sharable` değildir; davranış değişmedi.

D2'nin ilk işi: `Btree::enter/leave` çağrı noktalarını C'nin `EnterAll/LeaveAll/EnterCursor` yerlerine koymak. Bir sharable tutamaç
`leave` ettiğinde `Deref` çağrısı panikler (C'de `sqlite3BtreeHoldsMutex` assert'i); bu yüzden her bağlantı API girişi (step, prepare, close, rollback,
checkpoint, blob_open) `enter_all`/`leave_all` ile çevrelenmeli ve `enter_all` btmutex.c:200-222'deki sırayla (`db->aDb` sırası, `BtShared`
kimliğine göre artan) kilitlemelidir (deadlock önleme: `btreeLockCarefully`'nin "büyük adresli olanları bırak, bekle, yeniden al" adımı).

### D4 önkoşulu: şema iki yerde

Eski yükleyici (`crates/sqliters-core/src/schema.rs`, `Schema`) hâlâ codegen'in `init_parse`i/`SchemaCache`i (`DatabaseSet.c_schema_cache`) ile yan yana
yaşıyor; şema iki yerde tutuluyor. C4 (`BtShared.pSchema`, btree.c:11488) tek bir şema nesnesini paylaştırır. Bu yüzden D4, `schema.rs` yükleyicisinin
kaldırılmasına bağlıdır (codegen/core işi; bu turda YAPILMADI): şema tek yerde (C'nin `Schema`sı) olmadan iki ayrı kopyayı `BtShared`'e taşımak
"durum iki yerde" kuralını bozar. D4'ten önce `schema.rs`'in kalan çağıranları (`Schema::load*`, `parse_created_table`, `reload_stat1`, `insert_schema_*`) kaldırılmalıdır.
