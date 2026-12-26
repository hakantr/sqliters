//! Trigger catalog descriptors (`sqlite/src/trigger.c` and `sqlite/src/attach.c`).
#![forbid(unsafe_code)]

use sqliters_syntax::TriggerTiming;

use crate::db_set::SchemaInstanceId;

/// Default `SQLITE_LIMIT_TRIGGER_STEPS` (`SQLITE_MAX_TRIGGER_STEPS` in `sqliteLimit.h`).
pub const SQLITE_MAX_TRIGGER_STEPS: usize = 65_000;

/// Default `SQLITE_LIMIT_TRIGGER_DEPTH` (`SQLITE_MAX_TRIGGER_DEPTH` in `sqliteLimit.h`).
pub const SQLITE_MAX_TRIGGER_DEPTH: usize = 1_000;

/// DML event handled by a trigger (`INSERT`, `DELETE`, `UPDATE [OF col, ...]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TriggerEvent {
    Insert,
    Delete,
    Update(Vec<String>),
}

/// Trigger catalog entry loaded from `sqlite_schema` / `sqlite_temp_schema` (`type = 'trigger'`).
#[derive(Debug, Clone)]
pub struct TriggerSchema {
    pub schema_rowid: i64,
    pub name: String,
    pub tbl_name: String,
    /// Explicit schema qualifier written on `ON <schema>.<table>`, if any (used when resolving `TEMP` triggers).
    pub on_table_schema: Option<String>,
    /// Resolved target schema instance for `TEMP` triggers (`Trigger::pTabSchema` in `sqliteInt.h`).
    pub target_schema_instance_id: Option<SchemaInstanceId>,
    /// `true` when `detach_temp_triggers` redirected this `TEMP` trigger away from a detached database.
    pub detached_to_temp: bool,
    /// `true` when loading `TEMP` schema found this trigger's target missing or incompatible (`db->init.orphanTrigger`).
    pub is_orphan: bool,
    pub timing: TriggerTiming,
    pub event: TriggerEvent,
    pub raw_sql: String,
}

/// Coarse DML event category used when matching candidate triggers (`TK_INSERT`, `TK_UPDATE`, `TK_DELETE`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TriggerEventKind {
    Insert,
    Update,
    Delete,
}

impl TriggerSchema {
    /// Returns `true` when this trigger is installed in the active trigger namespace (`!self.is_orphan`).
    #[inline]
    pub const fn is_active(&self) -> bool {
        !self.is_orphan
    }
}

#[inline]
pub(crate) fn is_reserved_trigger_or_system_name(name: &str) -> bool {
    name.len() >= 7 && name.as_bytes()[..7].eq_ignore_ascii_case(b"sqlite_")
}
