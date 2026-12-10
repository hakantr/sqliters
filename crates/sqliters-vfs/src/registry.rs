//! The process-wide list of registered VFSes (os.c `vfsList`).
//!
//! C keeps one linked list of `sqlite3_vfs` objects for the whole process: `sqlite3_vfs_register`
//! (os.c:417-440) unlinks the object if it is already on the list and then puts it at the head
//! (`makeDflt`, or an empty list) or right behind the head, `sqlite3_vfs_unregister`
//! (os.c:445-456) unlinks it, and `sqlite3_vfs_find` (os.c:373-399) returns the head for a NULL
//! name or the first entry with that name. `sqlite3ParseUri` (main.c:3337) and `sqlite3_open_v2`
//! (main.c:3340) look up `vfs=` / the `zVfs` argument there. The port has no `sqlite3_vfs`
//! pointer identity, so entries are told apart by [`Vfs::name`]: registering a VFS whose name is
//! already listed replaces that entry.

use std::sync::{Arc, Mutex, MutexGuard};

use crate::Vfs;

static VFS_LIST: Mutex<Vec<Arc<dyn Vfs>>> = Mutex::new(Vec::new());

fn list() -> MutexGuard<'static, Vec<Arc<dyn Vfs>>> {
    VFS_LIST.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// `sqlite3_vfs_register(pVfs, makeDflt)` (os.c:417-440).
pub fn vfs_register(vfs: Arc<dyn Vfs>, make_default: bool) {
    let mut list = list();
    list.retain(|v| v.name() != vfs.name());
    if make_default || list.is_empty() {
        list.insert(0, vfs);
    } else {
        list.insert(1, vfs);
    }
}

/// `sqlite3_vfs_unregister(pVfs)` (os.c:445-456) for the VFS of that name.
pub fn vfs_unregister(name: &str) {
    list().retain(|v| v.name() != name);
}

/// `sqlite3_vfs_find(zVfs)` (os.c:373-399): the default (first) VFS for `None`, else the first
/// entry with that name.
#[must_use]
pub fn vfs_find(name: Option<&str>) -> Option<Arc<dyn Vfs>> {
    let list = list();
    match name {
        None => list.first().cloned(),
        Some(n) => list.iter().find(|v| v.name() == n).cloned(),
    }
}

/// The registered VFSes in list order (the default first).
#[must_use]
pub fn vfs_list() -> Vec<Arc<dyn Vfs>> {
    list().clone()
}

/// Swaps the object of the entry with that name in place, keeping its list position; `false`
/// when no entry has that name. (C has no such call: a VFS there is one object whose settings
/// change under it, e.g. `sqlite3PendingByte`; the port's VFS objects carry their lock geometry
/// and are rebuilt when it changes.)
pub fn vfs_replace(vfs: Arc<dyn Vfs>) -> bool {
    let mut list = list();
    match list.iter_mut().find(|v| v.name() == vfs.name()) {
        Some(slot) => {
            *slot = vfs;
            true
        }
        None => false,
    }
}
