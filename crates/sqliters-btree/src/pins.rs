//! C's page reference timeline (`sqlite3PagerGet` / `sqlite3PagerUnref` as `btree.c` calls them).
//!
//! Used by [`BtCursor`](crate::btcursor::BtCursor) writes (`bc_insert`, `bc_delete`) and
//! [`Btree::balance`](crate::balance) to lend a `BtCursor`'s page stack during page balancing
//! (`vc_lend` / `vc_take_back`, `vc_adopt_child`, `vc_move_to_parent`, `vc_renumber`,
//! `vc_move_to_child_at`) and to pin/unpin transient pages (`pin` / `unpin`).

use sqliters_pager::PageSource;
use sqliters_types::{Pgno, Result};

use crate::BtShared;

/// `BTCURSOR_MAX_DEPTH`.
const VC_MAX_DEPTH: usize = 20;

/// Lent page stack of a `BtCursor` during a write/balance operation.
#[derive(Clone, Debug)]
pub(crate) struct VCursor {
    pub(crate) root: Pgno,
    pages: [Pgno; VC_MAX_DEPTH],
    sources: [PageSource; VC_MAX_DEPTH],
    ai: [u16; VC_MAX_DEPTH],
    n: u8,
    epoch: u32,
    pub(crate) valid: bool,
}

impl BtShared {
    /// Takes a reference on page `pgno` (`sqlite3PagerGet` / `getAndInitPage`).
    #[inline]
    pub(crate) fn pin(&mut self, pgno: Pgno) -> Result<()> {
        self.pager.page_ref(pgno)
    }

    /// Gives a reference on page `pgno` back (`releasePage`).
    #[inline]
    pub(crate) fn unpin(&mut self, pgno: Pgno) {
        if pgno != 0 {
            self.pager.page_unref(pgno);
        }
    }

    /// A `BtCursor` lends its page stack for the duration of a write: a new `VCursor` holding
    /// `pages` (root first) with child slots `ai`. No extra pager reference is taken.
    pub(crate) fn vc_lend(&mut self, root: Pgno, pages: &[Pgno], ai: &[u16]) -> usize {
        let n = pages.len().min(VC_MAX_DEPTH);
        let mut c = VCursor {
            root,
            pages: [0; VC_MAX_DEPTH],
            sources: [PageSource::CACHE; VC_MAX_DEPTH],
            ai: [0; VC_MAX_DEPTH],
            n: n as u8,
            epoch: self.pager.pcache_epoch(),
            valid: true,
        };
        c.pages[..n].copy_from_slice(&pages[..n]);
        c.ai[..n].copy_from_slice(&ai[..n]);
        self.vcursors.push(c);
        self.vcursors.len() - 1
    }

    /// Returns the page stack to its `BtCursor` after a write/balance (`valid` becomes `false`
    /// once `balance()` runs). Removes the lent `VCursor` without dropping its page references.
    pub(crate) fn vc_take_back(&mut self, vc: usize) -> ([Pgno; VC_MAX_DEPTH], usize, bool) {
        self.vc_live(vc);
        let c = &mut self.vcursors[vc];
        let out = (c.pages, c.n as usize, c.valid);
        c.n = 0;
        c.root = 0;
        while self.vcursors.last().is_some_and(|c| c.root == 0) {
            self.vcursors.pop();
        }
        out
    }

    /// Releases any leftover lent `VCursor` stacks (e.g., on close/rollback).
    pub fn vc_close_all(&mut self) {
        for vc in 0..self.vcursors.len() {
            if self.vcursors[vc].root != 0 {
                self.vc_release_all(vc);
                self.vcursors[vc].root = 0;
            }
        }
        self.vcursors.clear();
    }

    /// Checks whether the references of `vc` still belong to the current page-cache epoch.
    #[inline]
    fn vc_live(&mut self, vc: usize) -> bool {
        let e = self.pager.pcache_epoch();
        let c = &mut self.vcursors[vc];
        if c.epoch != e {
            c.epoch = e;
            c.n = 0;
            c.valid = false;
            return false;
        }
        true
    }

    /// `btreeReleaseAllCursorPages`.
    pub(crate) fn vc_release_all(&mut self, vc: usize) {
        self.vcursors[vc].valid = false;
        if !self.vc_live(vc) {
            return;
        }
        let n = self.vcursors[vc].n as usize;
        for i in 0..n {
            let pg = self.vcursors[vc].pages[i];
            self.pager.unpin_page(pg, self.vcursors[vc].sources[i]);
        }
        self.vcursors[vc].n = 0;
    }

    /// `balance_nonroot` rekeyed pages (`sqlite3PagerRekey`): update numbers on lent stacks.
    pub(crate) fn vc_renumber(&mut self, swaps: &[(Pgno, Pgno)]) {
        if swaps.is_empty() {
            return;
        }
        for c in &mut self.vcursors {
            let n = c.n as usize;
            for &(a, b) in swaps {
                for (p, source) in c.pages[..n].iter_mut().zip(&c.sources[..n]) {
                    if *source != PageSource::CACHE {
                        continue;
                    }
                    if *p == a {
                        *p = b;
                    } else if *p == b {
                        *p = a;
                    }
                }
            }
        }
    }

    /// `moveToChild` through child slot `idx` of the page the lent cursor is on.
    pub(crate) fn vc_move_to_child_at(&mut self, vc: usize, child: Pgno, idx: usize) -> Result<()> {
        let n = self.vcursors[vc].n as usize;
        if n > 0 && n <= VC_MAX_DEPTH {
            self.vcursors[vc].ai[n - 1] = idx as u16;
        }
        if n >= VC_MAX_DEPTH {
            return Ok(());
        }
        let source = self.pager.pin_btree_page(child, false)?;
        let c = &mut self.vcursors[vc];
        c.pages[c.n as usize] = child;
        c.sources[c.n as usize] = source;
        c.n += 1;
        Ok(())
    }

    /// `balance_deeper`: adopt the newly allocated child page as `apPage[1]`.
    pub(crate) fn vc_adopt_child(&mut self, vc: usize, child: Pgno) {
        let c = &mut self.vcursors[vc];
        if (c.n as usize) < VC_MAX_DEPTH {
            c.pages[c.n as usize] = child;
            c.sources[c.n as usize] = PageSource::CACHE;
            c.n += 1;
        }
    }

    /// Number of pages currently pinned on the lent stack `vc`.
    #[inline]
    pub(crate) fn vc_depth(&self, vc: usize) -> usize {
        self.vcursors[vc].n as usize
    }

    /// `moveToParent`: release the deepest page on the lent stack.
    pub(crate) fn vc_move_to_parent(&mut self, vc: usize) {
        if !self.vc_live(vc) {
            return;
        }
        let c = &mut self.vcursors[vc];
        if c.n > 1 {
            c.n -= 1;
            let pg = c.pages[c.n as usize];
            self.pager.unpin_page(pg, c.sources[c.n as usize]);
        }
    }
}
