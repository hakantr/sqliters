//! Y-35: a second thread entering a connection that another thread is inside WAITS (C: the
//! recursive `db->mutex` of serialized mode, main.c:3416-3463), and the threading modes are
//! recorded as C does.
//!
//! C evidence (docs/tasarim/y13-yeniden-giris.md section 5; scratch program `thr/t.c`, amalgamation
//! of the reference, `-DSQLITE_THREADSAFE=1`): thread A runs a function that sleeps 0.8 s; 0.2 s
//! later thread B calls `sqlite3_exec` on the same handle. Opened with `SQLITE_OPEN_FULLMUTEX`
//! (and by default): B's exec returned rc=0 after waiting 0.60 s; B's `sqlite3_close` returned rc=0
//! once A was done. With `SQLITE_OPEN_NOMUTEX`: B ran at once, concurrently (undefined in C; the
//! port serialises it).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use sqliters::{Connection, OpenFlags, ThreadingMode, Value};

#[test]
fn second_thread_waits_for_the_connection_and_gets_rc_ok() {
    let conn = Arc::new(Connection::open_in_memory().unwrap());
    conn.execute("CREATE TABLE t(x); INSERT INTO t VALUES (1);")
        .unwrap();

    let a_inside = Arc::new(AtomicBool::new(false));
    let a = {
        let conn = Arc::clone(&conn);
        let a_inside = Arc::clone(&a_inside);
        thread::spawn(move || {
            conn.with_active_execution_hook_for_testing(|_| {
                a_inside.store(true, Ordering::SeqCst);
                thread::sleep(Duration::from_millis(800));
            })
            .unwrap();
        })
    };
    while !a_inside.load(Ordering::SeqCst) {
        thread::yield_now();
    }
    thread::sleep(Duration::from_millis(200));

    let t0 = Instant::now();
    let rows = conn.query("SELECT x FROM t;", &[]).unwrap().rows;
    let waited = t0.elapsed();
    assert_eq!(rows[0][0], Value::Integer(1));
    // C: 0.60 s. Not BUSY, and not immediate.
    assert!(
        waited >= Duration::from_millis(450) && waited < Duration::from_millis(2500),
        "waited {waited:?}"
    );
    a.join().unwrap();
}

#[test]
fn threading_modes_are_recorded_like_c() {
    // main.c:3416-3423 (isThreadsafe) with main.c:470-495 (the three sqlite3_config modes).
    let nomutex = OpenFlags::READWRITE | OpenFlags::CREATE | OpenFlags::NOMUTEX;
    let fullmutex = OpenFlags::READWRITE | OpenFlags::CREATE | OpenFlags::FULLMUTEX;
    let plain = OpenFlags::READWRITE | OpenFlags::CREATE;

    assert_eq!(ThreadingMode::global(), ThreadingMode::Serialized);
    assert!(ThreadingMode::is_threadsafe(plain));
    assert!(!ThreadingMode::is_threadsafe(nomutex));
    assert!(ThreadingMode::is_threadsafe(fullmutex));

    ThreadingMode::set_global(ThreadingMode::MultiThread);
    assert!(!ThreadingMode::is_threadsafe(plain));
    assert!(!ThreadingMode::is_threadsafe(nomutex));
    assert!(ThreadingMode::is_threadsafe(fullmutex));

    ThreadingMode::set_global(ThreadingMode::SingleThread);
    assert!(!ThreadingMode::is_threadsafe(plain));
    assert!(!ThreadingMode::is_threadsafe(fullmutex));

    ThreadingMode::set_global(ThreadingMode::Serialized);
    let c = Connection::open_with_flags(":memory:", nomutex).unwrap();
    assert!(!c.is_threadsafe());
    let c = Connection::open_with_flags(":memory:", plain).unwrap();
    assert!(c.is_threadsafe());
}
