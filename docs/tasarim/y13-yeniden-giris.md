# Y-13: aynı bağlantıda iç içe deyim (yeniden giriş) — tasarım notu

Durum: tasarım. Bu turda uygulama yok. Karar kullanıcıdadır (`docs/ACIK_MADDELER.md` Y-13, F1.10, C-01).

## 1. C'de hangi durumlar var

C'de bir `sqlite3*` bağlantısı bir `sqlite3_mutex` ile korunur ve bu muteks özyinelemelidir
(`SQLITE_MUTEX_RECURSIVE`, `sqlite3_mutex_enter(db->mutex)`: main.c, vdbeapi.c). Aynı iş parçacığı,
bağlantının çalıştırdığı bir geri çağrının içinden aynı bağlantıya yeniden girebilir. Aşağıdaki
durumlar test paketinde var ya da API belgelerinde tanımlıdır.

| # | Durum | Kanıt (test) | C'de ne olur |
|---|---|---|---|
| 1 | VFS geri çağrısı (testvfs `xWrite`, `xShmMap` ...) bir Tcl betiği çalıştırır; betik `catchsql` ile aynı bağlantıda deyim koşar | walvfs-3.2 (`xWrite` içinde `catchsql { SELECT hex(randomblob(4000)) }`, bu sırada `sqlite3_memdebug_fail`) | Deyim, pager'in `xWrite`'ı çağırdığı noktada, pager durumu yarım iken çalışır. Çalışması geri çağıranın pager'a dokunmamasına bağlıdır: bu test yalnız bellek ayırır. |
| 2 | Uygulama işlevi (xFunc) içinde `db eval` / `sqlite3_exec` | misc8-2.1 (`db func eval`; dış `SELECT` taranırken işlev `DELETE FROM t2 ...` çalıştırır), misc8-1.x (özyinelemeli `eval`) | İç deyim aynı bağlantıda, dış deyimin işlemi içinde çalışır; dış deyimin açık imleçleri görür. Kısıtlar C'nin kendi denetimleridir: açık okuyucu varken `DROP TABLE` "database table is locked", `nVdbeWrite>0` iken `BEGIN`/`COMMIT`/`SAVEPOINT` BUSY ("cannot start a transaction within a transaction", "cannot commit transaction - SQL statements in progress", vdbe.c OP_Transaction/OP_AutoCommit/OP_Savepoint). |
| 3 | Sanal tablo modülü geri çağrısı içinde deyim | returningfault-2 (`xConnect` içinde `db eval { SELECT * FROM sqlite_schema }`), tryeval / schemareset | `xConnect`/`xCreate` içinde bağlantıya girmek serbest (`sqlite3_declare_vtab` zaten bunu bekler). Modül kendi gölge tablolarını `sqlite3_prepare_v2` ile okur/yazar (FTS3/4/5, R-Tree). |
| 4 | Modülün `xSavepoint`/`xRelease`/`xRollbackTo`'su, modül kendi geri çağrısının içindeyken | savepoint6, fts3d / fts4growth (FTS3 `bIgnoreSavepoint`, fts3_write.c:4633, fts3.c:4012) | C yeniden girişle çağırır; FTS3 bayrakla yok sayar. Port bu çağrıyı atlıyor (Oturum 4, `vtab_savepoint_all`). |
| 5 | Karşılaştırma (collation), yetkilendirici, ilerleme, işlem onay (commit/rollback/update/wal) kancaları | belgeler (sqlite3_busy_handler, sqlite3_progress_handler, sqlite3_set_authorizer, sqlite3_commit_hook, sqlite3_update_hook) | **Yasak** (belgede): "geri çağrı, onu çağıran bağlantıyı değiştiren hiçbir şey yapmamalı" (`sqlite3_prepare` ve `sqlite3_step` de değiştiren sayılır). C zorlamaz; ihlal tanımsız davranıştır. Testler (ör. tclsqlite.c `tclSqlCollate`, `db collate`) yalnız saf hesap yapar. Port için gerekli değil. |
| 6 | `sqlite3_interrupt`, `sqlite3_db_status`, `sqlite3_errmsg`, `last_insert_rowid` ... geri çağrıdan | walvfs-3.1 (`sqlite3_interrupt db` `xWrite` içinden) | Bunlar muteks gerektirmeyen ya da okuma amaçlı çağrılardır; port'ta `interrupt_flag` ve yansıtılmış sayaçlar (`publish_mirrors`) üzerinden zaten çalışıyor. |

Özet: gerçek ihtiyaç 1–4. Madde 5 belgeyle yasak; madde 6 çalışıyor.

## 2. Port bugün bunu nasıl engelliyor

- `ConnectionShared::enter` (`crates/sqliters-core/src/lib.rs` ~1567): iş parçacığı yerel `ACTIVE_CONN_*` yığınında bağlantı
  kimliği varsa `SQLITE_MISUSE` "reentrant call into active Connection on the same thread" döner. `enter_dual` aynı kuralı iki
  bağlantı için uygular. Nedeni: `ConnSession` `MutexGuard<ConnectionInner>` tutar; iç içe `enter` ya kilitlenir ya da aynı
  `&mut ConnectionInner`'ı ikinci kez verirdi.
- Çağıran yığın çerçeveleri `&mut ConnectionInner` (ve onun içinden `&mut DatabaseSet`, `&mut Pager`, `&mut Btree`) tutar. Pager'in
  `xWrite` çağrısı sırasında bu ödünç alınmış durum geri çağrıya verilemez: Rust'ta aynı nesneye ikinci `&mut` güvenli değildir.
- **Çalışan kısmi çözüm: bağlamı parametre olarak geçirmek.** Modül ana bilgisayarı (`CoreVTabHostContext` / `ExecContext`,
  `vtab_sql.rs`) ve kapsamlı skaler işlevler (`ScopedScalarSql`, `ScopedScalarSession` lib.rs ~465-590, `NestedScopedSql`) çağıran
  çerçevenin elindeki `&mut ExecContext` / `&mut ConnectionInner`'ı geri çağrıya ödünç verir. Geri çağrı deyimini bu ödünçle
  çalıştırır. Bu, madde 2 ve 3'ü (SELECT için) karşılar; Tcl tarafında `ScopedScalarDb::invoke` (harness.rs ~9000) yalnız
  `eval`/`exec` benzeri biçimleri ve birkaç salt-okunur yöntemi kabul eder, gerisinde aynı MISUSE metnini üretir.
- Karşılanmayanlar: VFS geri çağrıları (madde 1; pager -> VFS çağrı zincirinde bağlam yok), kendi geri çağrısındaki modülün
  `xSavepoint`'i (madde 4), işlevin içinden `DELETE`/`DROP` gibi dış deyimin imleçlerini bozan deyimler (misc8-2.1'in bir kısmı).

## 3. Tasarım seçenekleri (güvenli Rust, `unsafe` yok)

### A. Bağlamı pager -> btree -> vdbe zincirinde aşağı geçirmek (genişletilmiş "ödünç verme")

Her çağrı noktası, geri çağrıyı çağırmadan önce elindeki durumu tutarlı bırakır ve geri çağrıya bir `&mut dyn Reenter` verir.
`Reenter`, bağlantının *o an ödünç verilmemiş* kısmına erişim sağlar. VFS çağrıları `Vfs::xWrite(&mut self, ..., cx: &mut dyn
Reenter)` biçimine geçer; pager bu `cx`'i kendisini çağıran btree/vdbe çerçevesinden alır.

- Maliyet: pager, btree, vdbe ve VFS arayüzlerinin hepsinin imzası değişir (yüzlerce çağrı noktası). Derleyici yönlendirir,
  kontrol akışı değişmez. Çalışma zamanı maliyeti ihmal edilebilir (bir ek işaretçi).
- Risk: asıl sorun, geri çağrının içindeki deyimin *aynı pager'a* dokunmasıdır (walvfs-3.2'de dokunmaz; C'de dokunsa tanımsız
  durum olurdu). `Reenter` pager'ı ödünç verirse, güvenli Rust yarım kalmış çağrıya ikinci `&mut` veremez. Bu yüzden `Reenter`
  pager/btree'yi *kapsam dışı* bırakır ve onlara dokunan deyim `SQLITE_MISUSE`/`SQLITE_LOCKED` ile reddedilir: C'den farklı
  yalnız "pager'ı kendi geri çağrısı sırasında kullanan deyim" durumunda (C'de de güvenilir değil).

### B. `ConnectionInner`'ı bağımsız ödünç alınabilir parçalara bölmek

`db_set`, `functions`, `collations`, `runtime`, `activity`, `savepoints`, `hooks` ... ayrı alanlar olarak geçirilir
(`struct Conn<'a> { dbs: &'a mut DatabaseSet, rt: &'a mut VmRuntimeContext, ... }`). Geri çağrı, çağıranın tutmadığı alanları alır.

- Maliyet: `ConnectionInner`'ı alan işlevlerin çoğunun imzası değişir (`ExecContext` zaten bu yönde bir bölünme: ~60 alanlı
  bir ödünç demeti). Orta büyüklükte, mekanik iş; A ile birleştirilebilir (A "kim bağlamı taşır", B "bağlam nelerden oluşur").
- Risk: bölünme yanlış çizilirse geri çağrının ihtiyaç duyduğu alan çağıranda kalır. `DatabaseSet` içinde pager'lar olduğu
  için asıl sınır `DatabaseSet`'in içinde (slot başına) çizilmeli: geri çağrıyı çağıran slotun btree'si çıkarılır, diğer slotlar verilir.

### C. C'nin ayrıntı düzeyinde içsel değişkenlik (interior mutability)

`Pager`, `Btree`, `DatabaseSet` alanları `RefCell`/`Mutex` ile korunur, yöntemler `&self` alır; yeniden girişte çakışan alan
`try_borrow_mut` ile `SQLITE_MISUSE`/`SQLITE_LOCKED`'a çevrilir.

- Maliyet: pager ve btree'nin tüm yöntemleri yeniden yazılır; sıcak yolda her alan erişiminde denetim (performans hedefi
  "≤ C" ile çelişir); `Rc<RefCell<>>` ağacı Send/Sync tasarımını etkiler (Connection `Send+Sync` isteniyor, lib.rs ~361).
- Risk: en yüksek. Kısmi güncellenmiş durumda ikinci erişim "çalışır gibi" görünüp tutarsız veri üretebilir; güvenli Rust'ın
  verdiği "çakışma derleme zamanında" güvencesi yerine çalışma zamanı güvencesi kalır.

### D. (Reddedilen) Ertelenmiş yürütme

Geri çağrıdaki deyimi çağrı bitince çalıştırmak. C'den sıra farkı doğurur (walvfs-3.2: deyim `sqlite3_interrupt`'tan önce
çalışmalı ve sonucu `xwrite_stmt_res`'e yazılmalı). Kuralımız "C'nin yolu" ile bağdaşmaz.

## 4. Öneri

**A + B birlikte, C'siz.** Yani bağlamı açık parametre olarak taşımak (modül ana bilgisayarında zaten çalışan model) ve
`ConnectionInner`/`DatabaseSet`'i çağıranın tuttuğu parça ile geri çağrıya verilebilecek parça olarak ayırmak. Güvenli Rust'ın
ödünç alma kuralı korunur, performans değişmez, ve C'nin zaten güvenilir olmadığı durum (geri çağrının kendi çağıranının
pager'ına dokunması) tanımlı bir hata olur. Madde 5'teki kancalar belgede yasak olduğu için kapsam dışı kalır.

### Adım planı

1. **Envanter ve ölçüt** (küçük): Y-13'e bağlı testleri ve beklenen çıktılarını listele (walvfs-3.2/3.2.2, misc8-2.1..,
   returningfault-2, tryeval, schemareset; FTS3 xSavepoint yeniden girişi). Her biri için C'de geri çağrının hangi pager/btree
   durumunda olduğunu kaydet (geri çağrı noktasında pager durumu "tutarlı" mı?).
2. **`Reenter` özelliği ve `ConnectionInner` bölünmesi** (orta): `ExecContext`'in parçalarını üç gruba ayır: *her zaman verilebilir*
   (`functions`, `collations`, `runtime`, `hooks`, `interrupt`), *deyim sırasında verilebilir* (`activity`, `savepoints`,
   `stmt_tx`), *çağıranda kalır* (çalışan slotun `Btree`/`Pager`'ı). Yalnız yeniden yapılandırma, davranış aynı.
3. **VFS geri çağrısı kancası** (orta): `Vfs`/`VfsFile` arayüzüne isteğe bağlı bir "geri çağrı bağlamı" ekle (yalnız
   testvfs gibi betik çalıştıran VFS'ler için; `unix`/`memory` VFS'ler yok sayar). Pager, `xWrite`/`xSync`/`xShmMap`
   çağrısından önce kendi durumunu tutarlı bırakıp bağlamı verir. İlk hedef walvfs-3.2.
4. **`ScopedScalarDb` kısıtlarının kaldırılması** (küçük): `eval`/`exec` dışı yöntemleri ve DML'yi `Reenter` üzerinden aç;
   C'nin kendi hata metinleri (database table is locked, cannot start a transaction ...) deyim makinesinden gelir (OP_Transaction,
   OP_AutoCommit, OP_Savepoint portu bunları zaten üretir).
5. **Modül `xSavepoint` yeniden girişi** (küçük): modül kendi geri çağrısındayken `xSavepoint`'i atlamak yerine, modül çağrı
   çerçevesini `Reenter` ile bağla; FTS3'ün `bIgnoreSavepoint`'ı C'deki gibi çalışsın.
6. **`ConnectionShared::enter` kuralının daraltılması** (küçük): MISUSE yalnız bağlam verilmemiş girişte; verilmiş girişte yeniden
   giriş açık. Her adımdan sonra ilgili test dosyaları ve `cargo test --workspace` (Y-13 dışındaki yeniden giriş güvenceleri
   korunmalı: `enter_dual` testleri, başka iş parçacığından girişte BUSY).

Tahmini büyüklük: 2. adım en büyüğü; tek ajan için 1–2 tur. İlk iki adım kullanıcı kararından önce başlayabilir (davranış değiştirmez).
