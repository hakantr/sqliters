//! Opt-in transactional Change Data Capture (CDC) subscription stream (`x-cdc`, K10-3).
//!
//! Row mutations are staged during execution with full `SAVEPOINT` / `ROLLBACK TO` awareness
//! and published to subscribers **only when the outer transaction commits**. Rolled-back rows
//! are never visible to any subscriber.
#![forbid(unsafe_code)]

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use sqliters_types::preupdate::{PREUPDATE_DELETE, PREUPDATE_INSERT, PREUPDATE_UPDATE};
use sqliters_types::{PreUpdate, Value};

/// Row mutation operation reported by [`CdcEvent`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CdcOperation {
    Insert,
    Update,
    Delete,
}

/// A single committed row change delivered to [`CdcSubscription`] subscribers.
#[derive(Debug, Clone, PartialEq)]
pub struct CdcEvent {
    pub db_name: String,
    pub table_name: String,
    pub op: CdcOperation,
    pub rowid: i64,
    pub old_values: Option<Vec<Value>>,
    pub new_values: Option<Vec<Value>>,
    pub commit_seq: u64,
}

/// Filter and backpressure configuration for [`crate::Connection::subscribe_cdc`].
#[derive(Debug, Clone)]
pub struct CdcFilter {
    /// `None` matches all tables; `Some(list)` matches listed table names case-insensitively.
    pub tables: Option<Vec<String>>,
    /// Maximum buffered events per subscriber before oldest/new events are dropped and counted.
    pub max_buffer: usize,
}

impl Default for CdcFilter {
    fn default() -> Self {
        Self::all()
    }
}

impl CdcFilter {
    /// Default bounded capacity per subscription.
    pub const DEFAULT_MAX_BUFFER: usize = 4096;

    /// Matches all tables with default backpressure capacity.
    #[must_use]
    pub fn all() -> Self {
        Self {
            tables: None,
            max_buffer: Self::DEFAULT_MAX_BUFFER,
        }
    }

    /// Matches only the given table names (ASCII case-insensitive).
    #[must_use]
    pub fn tables<I, S>(tables: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            tables: Some(tables.into_iter().map(Into::into).collect()),
            max_buffer: Self::DEFAULT_MAX_BUFFER,
        }
    }

    /// Sets the bounded queue capacity (minimum 1).
    #[must_use]
    pub fn with_max_buffer(mut self, max_buffer: usize) -> Self {
        self.max_buffer = max_buffer.max(1);
        self
    }

    fn matches_table(&self, table: &str) -> bool {
        match &self.tables {
            None => true,
            Some(list) => list.iter().any(|t| t.eq_ignore_ascii_case(table)),
        }
    }
}

struct SubscriptionState {
    filter: CdcFilter,
    queue: Mutex<VecDeque<CdcEvent>>,
    condvar: Condvar,
    dropped: AtomicU64,
    active: AtomicBool,
}

impl SubscriptionState {
    fn push_batch(&self, events: &[CdcEvent]) {
        if !self.active.load(Ordering::Acquire) {
            return;
        }
        let mut pushed = false;
        let mut guard = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        let cap = self.filter.max_buffer.max(1);
        for ev in events {
            if !self.filter.matches_table(&ev.table_name) {
                continue;
            }
            if guard.len() >= cap {
                self.dropped.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            guard.push_back(ev.clone());
            pushed = true;
        }
        drop(guard);
        if pushed {
            self.condvar.notify_all();
        }
    }
}

/// Active subscription handle receiving committed [`CdcEvent`] records.
pub struct CdcSubscription {
    state: Arc<SubscriptionState>,
}

impl std::fmt::Debug for CdcSubscription {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CdcSubscription")
            .field("active", &self.state.active.load(Ordering::Relaxed))
            .field("dropped", &self.dropped_count())
            .finish()
    }
}

impl CdcSubscription {
    /// Pops the next committed event if one is immediately available.
    #[must_use]
    pub fn try_recv(&self) -> Option<CdcEvent> {
        let mut guard = self.state.queue.lock().unwrap_or_else(|e| e.into_inner());
        guard.pop_front()
    }

    /// Waits up to `timeout` for the next committed event.
    #[must_use]
    pub fn recv_timeout(&self, timeout: Duration) -> Option<CdcEvent> {
        let deadline = Instant::now() + timeout;
        let mut guard = self.state.queue.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(ev) = guard.pop_front() {
                return Some(ev);
            }
            if !self.state.active.load(Ordering::Acquire) {
                return None;
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            let wait = deadline.saturating_duration_since(now);
            let (next_guard, res) = self
                .state
                .condvar
                .wait_timeout(guard, wait)
                .unwrap_or_else(|e| e.into_inner());
            guard = next_guard;
            if res.timed_out() {
                return guard.pop_front();
            }
        }
    }

    /// Drains all currently buffered committed events.
    #[must_use]
    pub fn drain(&self) -> Vec<CdcEvent> {
        let mut guard = self.state.queue.lock().unwrap_or_else(|e| e.into_inner());
        guard.drain(..).collect()
    }

    /// Number of committed events dropped due to `max_buffer` backpressure.
    #[must_use]
    pub fn dropped_count(&self) -> u64 {
        self.state.dropped.load(Ordering::Relaxed)
    }

    /// Deactivates this subscription and wakes any waiter.
    pub fn unsubscribe(&self) {
        self.state.active.store(false, Ordering::Release);
        self.state.condvar.notify_all();
    }
}

impl Drop for CdcSubscription {
    fn drop(&mut self) {
        self.unsubscribe();
    }
}

#[derive(Debug, Clone)]
struct StagedEvent {
    db_name: String,
    table_name: String,
    op: CdcOperation,
    rowid: i64,
    old_values: Option<Vec<Value>>,
    new_values: Option<Vec<Value>>,
}

/// Per-connection CDC coordinator holding active subscribers and uncommitted staged events.
#[derive(Default)]
pub(crate) struct CdcHub {
    subscribers: Vec<Arc<SubscriptionState>>,
    staged: Vec<StagedEvent>,
    commit_seq: u64,
}

impl CdcHub {
    pub(crate) fn subscribe(&mut self, filter: CdcFilter) -> CdcSubscription {
        self.prune_inactive();
        let state = Arc::new(SubscriptionState {
            filter,
            queue: Mutex::new(VecDeque::new()),
            condvar: Condvar::new(),
            dropped: AtomicU64::new(0),
            active: AtomicBool::new(true),
        });
        self.subscribers.push(Arc::clone(&state));
        CdcSubscription { state }
    }

    pub(crate) fn prune_inactive(&mut self) {
        self.subscribers
            .retain(|s| s.active.load(Ordering::Acquire));
    }

    pub(crate) fn has_subscribers(&self) -> bool {
        self.subscribers
            .iter()
            .any(|s| s.active.load(Ordering::Acquire))
    }

    pub(crate) fn staged_len(&self) -> usize {
        self.staged.len()
    }

    pub(crate) fn truncate_staged(&mut self, len: usize) {
        self.staged.truncate(len);
    }

    pub(crate) fn clear_staged(&mut self) {
        self.staged.clear();
    }

    /// Captures a row mutation from a VDBE `PreUpdate` event into the uncommitted staging buffer.
    pub(crate) fn record_preupdate(&mut self, db_name: &str, table_name: &str, pu: &PreUpdate) {
        if !self.has_subscribers() {
            return;
        }
        let n_col = pu.count().max(0);
        let (op, rowid, old_values, new_values) = match pu.op {
            PREUPDATE_INSERT => {
                let mut new_vals = Vec::with_capacity(n_col as usize);
                for i in 0..n_col {
                    new_vals.push(pu.new_value(i).unwrap_or(Value::Null));
                }
                (CdcOperation::Insert, pu.key2, None, Some(new_vals))
            }
            PREUPDATE_UPDATE => {
                let mut old_vals = Vec::with_capacity(n_col as usize);
                let mut new_vals = Vec::with_capacity(n_col as usize);
                for i in 0..n_col {
                    old_vals.push(pu.old(i).unwrap_or(Value::Null));
                    new_vals.push(pu.new_value(i).unwrap_or(Value::Null));
                }
                (CdcOperation::Update, pu.key2, Some(old_vals), Some(new_vals))
            }
            PREUPDATE_DELETE => {
                let mut old_vals = Vec::with_capacity(n_col as usize);
                for i in 0..n_col {
                    old_vals.push(pu.old(i).unwrap_or(Value::Null));
                }
                (CdcOperation::Delete, pu.key1, Some(old_vals), None)
            }
            _ => return,
        };
        self.staged.push(StagedEvent {
            db_name: db_name.to_owned(),
            table_name: table_name.to_owned(),
            op,
            rowid,
            old_values,
            new_values,
        });
    }

    /// Publishes all staged events to active subscribers on transaction commit.
    pub(crate) fn flush_commit(&mut self) {
        if self.staged.is_empty() {
            return;
        }
        self.prune_inactive();
        let staged = std::mem::take(&mut self.staged);
        if self.subscribers.is_empty() {
            return;
        }
        self.commit_seq = self.commit_seq.saturating_add(1);
        let seq = self.commit_seq;
        let events: Vec<CdcEvent> = staged
            .into_iter()
            .map(|s| CdcEvent {
                db_name: s.db_name,
                table_name: s.table_name,
                op: s.op,
                rowid: s.rowid,
                old_values: s.old_values,
                new_values: s.new_values,
                commit_seq: seq,
            })
            .collect();
        for sub in &self.subscribers {
            sub.push_batch(&events);
        }
    }
}
