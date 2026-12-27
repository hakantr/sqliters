//! Runtime control flags for Phase 8 opt-in `x-*` extensions.
//!
//! When all `x-*` Cargo features are disabled (every C-parity profile), [`default_x_flags`]
//! returns `0` so C SQLite behavior is preserved identically.
#![forbid(unsafe_code)]

/// `x-detailed-fk-errors` (`PRAGMA x_detailed_errors = ON|OFF`).
pub const XFLAG_DETAILED_ERRORS: u32 = 1 << 0;
/// `x-default-immediate` (`PRAGMA x_default_tx = IMMEDIATE|DEFERRED`, or `ConnectionOpenOptions`).
pub const XFLAG_DEFAULT_IMMEDIATE: u32 = 1 << 1;
/// `x-pk-not-null` (`PRAGMA x_strict_pk = ON|OFF`).
pub const XFLAG_STRICT_PK: u32 = 1 << 2;
/// `x-strict-fk-ddl` (`PRAGMA x_strict_fk_ddl = ON|OFF`).
pub const XFLAG_STRICT_FK_DDL: u32 = 1 << 3;
/// `x-json-strict-keys` (`PRAGMA x_json_strict_keys = ON|OFF`).
pub const XFLAG_JSON_STRICT_KEYS: u32 = 1 << 4;
/// `x-unicode` (`PRAGMA x_unicode_like = ON|OFF`).
pub const XFLAG_UNICODE_LIKE: u32 = 1 << 5;
/// `x-strict-generated-no-subtype` (`STRICT` virtual generated columns clear subtypes).
pub const XFLAG_STRICT_GEN_NO_SUBTYPE: u32 = 1 << 6;
/// `x-rich-alter-table` (`PRAGMA x_rich_alter_table = ON|OFF`).
pub const XFLAG_RICH_ALTER_TABLE: u32 = 1 << 7;
/// `x-deferred-unique` (`PRAGMA x_deferred_unique = ON|OFF`).
pub const XFLAG_DEFERRED_UNIQUE: u32 = 1 << 8;
/// `x-default-strict` (`PRAGMA x_strict_tables = ON|OFF`).
pub const XFLAG_DEFAULT_STRICT: u32 = 1 << 9;
/// `x-sql-qualify` (`PRAGMA x_sql_qualify = ON|OFF`).
pub const XFLAG_SQL_QUALIFY: u32 = 1 << 10;

/// Returns the initial per-connection `x_flags` bitmask derived from the enabled `x-*` Cargo
/// features. Always returns `0` in default/C-parity builds.
#[inline]
#[must_use]
pub const fn default_x_flags() -> u32 {
    let mut flags = 0u32;
    if cfg!(feature = "x-detailed-fk-errors") {
        flags |= XFLAG_DETAILED_ERRORS;
    }
    if cfg!(feature = "x-default-immediate") {
        flags |= XFLAG_DEFAULT_IMMEDIATE;
    }
    if cfg!(feature = "x-pk-not-null") {
        flags |= XFLAG_STRICT_PK;
    }
    if cfg!(feature = "x-strict-fk-ddl") {
        flags |= XFLAG_STRICT_FK_DDL;
    }
    if cfg!(feature = "x-json-strict-keys") {
        flags |= XFLAG_JSON_STRICT_KEYS;
    }
    if cfg!(feature = "x-unicode") {
        flags |= XFLAG_UNICODE_LIKE;
    }
    if cfg!(feature = "x-strict-generated-no-subtype") {
        flags |= XFLAG_STRICT_GEN_NO_SUBTYPE;
    }
    if cfg!(feature = "x-rich-alter-table") {
        flags |= XFLAG_RICH_ALTER_TABLE;
    }
    if cfg!(feature = "x-deferred-unique") {
        flags |= XFLAG_DEFERRED_UNIQUE;
    }
    if cfg!(feature = "x-default-strict") {
        flags |= XFLAG_DEFAULT_STRICT;
    }
    if cfg!(feature = "x-sql-qualify") {
        flags |= XFLAG_SQL_QUALIFY;
    }
    flags
}
