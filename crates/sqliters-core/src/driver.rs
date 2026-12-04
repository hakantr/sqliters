//! Idiomatic Rust driver callback & hook layer (`sqlite3_set_authorizer`, `sqlite3_update_hook`,
//! `sqlite3_commit_hook`, `sqlite3_rollback_hook`, `sqlite3_trace_v2`, `sqlite3_busy_handler`,
//! `sqlite3_progress_handler`, scalar/aggregate/window UDFs, and custom collations) with
//! `std::panic::catch_unwind` isolation and reentrancy protection (`sqlite/src/auth.c`, `main.c`).
#![forbid(unsafe_code)]

use std::{cell::Cell, collections::HashMap, rc::Rc};

use sqliters_syntax::{
    AlterTableAction, BinaryOp, ColumnRef, CommonTableExpr, CreateIndexStmt, CreateTableStmt,
    CreateTriggerStmt, CreateViewStmt, DeleteStmt, Expr, FkAction, FromClause,
    InsertSource, InsertStmt, JoinConstraint, LikeOp, PragmaValue, QualifiedName, ResultColumn,
    SelectCore, SelectStmt, SetAssignment, Stmt, TableOrSubquery, TriggerEvent, TriggerStep,
    UpdateStmt, UpsertAction, WindowFrameBound, WindowRef, WindowSpec,
};
use sqliters_types::{DatabaseId, ErrorCode, Result, SqliteError};

use crate::db_set::{DatabaseSet, ResolvedRelation};
use crate::execution_context::{FunctionRegistry, catch_infallible_callback_panic};
use crate::schema::{ForeignKeySchema, Schema, TableSchema};
use crate::trigger::TriggerEventKind;

/// Action code passed as the first parameter to an [`AuthorizerCallback`] (`sqlite3_set_authorizer`
/// in `sqlite.h.in:3113-3148`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(i32)]
pub enum AuthorizerAction {
    Copy = 0,
    CreateIndex = 1,
    CreateTable = 2,
    CreateTempIndex = 3,
    CreateTempTable = 4,
    CreateTempTrigger = 5,
    CreateTempView = 6,
    CreateTrigger = 7,
    CreateView = 8,
    Delete = 9,
    DropIndex = 10,
    DropTable = 11,
    DropTempIndex = 12,
    DropTempTable = 13,
    DropTempTrigger = 14,
    DropTempView = 15,
    DropTrigger = 16,
    DropView = 17,
    Insert = 18,
    Pragma = 19,
    Read = 20,
    Select = 21,
    Transaction = 22,
    Update = 23,
    Attach = 24,
    Detach = 25,
    AlterTable = 26,
    Reindex = 27,
    Analyze = 28,
    CreateVtable = 29,
    DropVtable = 30,
    Function = 31,
    Savepoint = 32,
    Recursive = 33,
}

impl AuthorizerAction {
    /// Returns the integer action code matching `SQLITE_CREATE_INDEX..=SQLITE_RECURSIVE`.
    #[inline]
    pub const fn code(self) -> i32 {
        self as i32
    }

    /// Converts a raw integer code (`0..=33`) into an [`AuthorizerAction`].
    #[inline]
    pub const fn from_code(code: i32) -> Option<Self> {
        match code {
            0 => Some(Self::Copy),
            1 => Some(Self::CreateIndex),
            2 => Some(Self::CreateTable),
            3 => Some(Self::CreateTempIndex),
            4 => Some(Self::CreateTempTable),
            5 => Some(Self::CreateTempTrigger),
            6 => Some(Self::CreateTempView),
            7 => Some(Self::CreateTrigger),
            8 => Some(Self::CreateView),
            9 => Some(Self::Delete),
            10 => Some(Self::DropIndex),
            11 => Some(Self::DropTable),
            12 => Some(Self::DropTempIndex),
            13 => Some(Self::DropTempTable),
            14 => Some(Self::DropTempTrigger),
            15 => Some(Self::DropTempView),
            16 => Some(Self::DropTrigger),
            17 => Some(Self::DropView),
            18 => Some(Self::Insert),
            19 => Some(Self::Pragma),
            20 => Some(Self::Read),
            21 => Some(Self::Select),
            22 => Some(Self::Transaction),
            23 => Some(Self::Update),
            24 => Some(Self::Attach),
            25 => Some(Self::Detach),
            26 => Some(Self::AlterTable),
            27 => Some(Self::Reindex),
            28 => Some(Self::Analyze),
            29 => Some(Self::CreateVtable),
            30 => Some(Self::DropVtable),
            31 => Some(Self::Function),
            32 => Some(Self::Savepoint),
            33 => Some(Self::Recursive),
            _ => None,
        }
    }

    /// Returns the canonical constant name (`"SQLITE_SELECT"`, `"SQLITE_READ"`, etc.).
    #[inline]
    pub const fn as_tcl_str(self) -> &'static str {
        match self {
            Self::Copy => "SQLITE_COPY",
            Self::CreateIndex => "SQLITE_CREATE_INDEX",
            Self::CreateTable => "SQLITE_CREATE_TABLE",
            Self::CreateTempIndex => "SQLITE_CREATE_TEMP_INDEX",
            Self::CreateTempTable => "SQLITE_CREATE_TEMP_TABLE",
            Self::CreateTempTrigger => "SQLITE_CREATE_TEMP_TRIGGER",
            Self::CreateTempView => "SQLITE_CREATE_TEMP_VIEW",
            Self::CreateTrigger => "SQLITE_CREATE_TRIGGER",
            Self::CreateView => "SQLITE_CREATE_VIEW",
            Self::Delete => "SQLITE_DELETE",
            Self::DropIndex => "SQLITE_DROP_INDEX",
            Self::DropTable => "SQLITE_DROP_TABLE",
            Self::DropTempIndex => "SQLITE_DROP_TEMP_INDEX",
            Self::DropTempTable => "SQLITE_DROP_TEMP_TABLE",
            Self::DropTempTrigger => "SQLITE_DROP_TEMP_TRIGGER",
            Self::DropTempView => "SQLITE_DROP_TEMP_VIEW",
            Self::DropTrigger => "SQLITE_DROP_TRIGGER",
            Self::DropView => "SQLITE_DROP_VIEW",
            Self::Insert => "SQLITE_INSERT",
            Self::Pragma => "SQLITE_PRAGMA",
            Self::Read => "SQLITE_READ",
            Self::Select => "SQLITE_SELECT",
            Self::Transaction => "SQLITE_TRANSACTION",
            Self::Update => "SQLITE_UPDATE",
            Self::Attach => "SQLITE_ATTACH",
            Self::Detach => "SQLITE_DETACH",
            Self::AlterTable => "SQLITE_ALTER_TABLE",
            Self::Reindex => "SQLITE_REINDEX",
            Self::Analyze => "SQLITE_ANALYZE",
            Self::CreateVtable => "SQLITE_CREATE_VTABLE",
            Self::DropVtable => "SQLITE_DROP_VTABLE",
            Self::Function => "SQLITE_FUNCTION",
            Self::Savepoint => "SQLITE_SAVEPOINT",
            Self::Recursive => "SQLITE_RECURSIVE",
        }
    }
}

/// Return value of an [`AuthorizerCallback`] (`SQLITE_OK = 0`, `SQLITE_DENY = 1`, `SQLITE_IGNORE = 2`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub enum AuthorizerResult {
    /// Allow the operation normally (`SQLITE_OK`).
    Ok = 0,
    /// Abort statement compilation with [`ErrorCode::Auth`] (`SQLITE_DENY`).
    Deny = 1,
    /// Mask the specific column read (`NULL`), column update, function call (`NULL`),
    /// `DELETE` truncate fast-path, or statement (`SQLITE_IGNORE`).
    Ignore = 2,
}

/// Connection-level compile-time authorization callback (`sqlite3_set_authorizer`).
///
/// Arguments are `(action, arg1, arg2, db_name, inner_most_trigger_or_view)`.
pub type AuthorizerCallback = Box<
    dyn FnMut(
            AuthorizerAction,
            Option<&str>,
            Option<&str>,
            Option<&str>,
            Option<&str>,
        ) -> AuthorizerResult
        + Send,
>;

/// Connection-owned slot holding an optional [`AuthorizerCallback`]. The callback sits behind
/// a lock so that the code generator, which sees the connection read-only, can call it
/// (`db->xAuth`).
#[derive(Default)]
pub struct AuthorizerSlot {
    callback: std::sync::Mutex<Option<AuthorizerCallback>>,
    /// The error of a callback that panicked during [`Self::call`] (other than with "authorizer
    /// malfunction"): the prepare fails with it.
    panicked: std::sync::Mutex<Option<SqliteError>>,
}

impl std::fmt::Debug for AuthorizerSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthorizerSlot")
            .field("has_callback", &self.is_some())
            .finish()
    }
}

impl AuthorizerSlot {
    /// Returns `true` if an authorizer callback is currently registered.
    #[inline]
    pub fn is_some(&self) -> bool {
        self.callback.lock().unwrap_or_else(std::sync::PoisonError::into_inner).is_some()
    }

    /// Installs or clears the authorizer callback.
    #[inline]
    pub fn set(&mut self, callback: Option<AuthorizerCallback>) {
        *self.callback.get_mut().unwrap_or_else(std::sync::PoisonError::into_inner) = callback;
    }

    /// `db->xAuth(db->pAuthArg, code, zArg1, zArg2, zArg3, zAuthContext)` as the code generator
    /// calls it (auth.c): the callback's answer as a C return code - SQLITE_OK (0), SQLITE_DENY
    /// (1), SQLITE_IGNORE (2) - or, for an answer C would not accept (the callback reports
    /// "authorizer malfunction" by panicking with that message, or panics otherwise), a value
    /// that is none of them.
    pub fn call(
        &self,
        code: i32,
        arg1: Option<&str>,
        arg2: Option<&str>,
        arg3: Option<&str>,
        auth_context: Option<&str>,
    ) -> i32 {
        const BAD_RETURN_CODE: i32 = -1;
        let Some(action) = AuthorizerAction::from_code(code) else {
            return BAD_RETURN_CODE;
        };
        let mut guard = self.callback.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(cb) = guard.as_mut() else {
            return 0;
        };
        match catch_infallible_callback_panic("authorizer", || cb(action, arg1, arg2, arg3, auth_context)) {
            Ok(r) => r as i32,
            Err(e) => {
                if e.message != "authorizer malfunction" {
                    *self.panicked.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(e);
                }
                BAD_RETURN_CODE
            }
        }
    }

    /// The error of a callback that panicked in [`Self::call`] since [`Self::clear_panic`].
    pub(crate) fn panic_error(&self) -> Option<SqliteError> {
        self.panicked.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
    }

    /// Forget the panic of an earlier prepare.
    pub(crate) fn clear_panic(&self) {
        *self.panicked.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    /// Invokes the authorizer callback with panic isolation (`sqlite3AuthCheck` in `auth.c:199-250`).
    pub fn check(
        &mut self,
        action: AuthorizerAction,
        arg1: Option<&str>,
        arg2: Option<&str>,
        db_name: Option<&str>,
        auth_context: Option<&str>,
    ) -> Result<AuthorizerResult> {
        let mut guard = self.callback.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(cb) = guard.as_mut() else {
            return Ok(AuthorizerResult::Ok);
        };
        let res = catch_infallible_callback_panic("authorizer", || {
            cb(action, arg1, arg2, db_name, auth_context)
        })?;
        if res == AuthorizerResult::Deny {
            return Err(SqliteError::new(ErrorCode::Auth, "not authorized"));
        }
        Ok(res)
    }

    /// Invokes the authorizer callback for a column read (`sqlite3AuthReadCol` in `auth.c:104-125`).
    pub fn check_read(
        &mut self,
        table_name: &str,
        column_name: &str,
        db_name: &str,
        has_attached_or_non_main: bool,
        auth_context: Option<&str>,
    ) -> Result<AuthorizerResult> {
        let mut guard = self.callback.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(cb) = guard.as_mut() else {
            return Ok(AuthorizerResult::Ok);
        };
        let res = catch_infallible_callback_panic("authorizer", || {
            cb(
                AuthorizerAction::Read,
                Some(table_name),
                Some(column_name),
                Some(db_name),
                auth_context,
            )
        })?;
        if res == AuthorizerResult::Deny {
            let target = if has_attached_or_non_main {
                format!("{db_name}.{table_name}.{column_name}")
            } else {
                format!("{table_name}.{column_name}")
            };
            return Err(SqliteError::new(
                ErrorCode::Auth,
                format!("access to {target} is prohibited"),
            ));
        }
        Ok(res)
    }
}



thread_local! {
    /// Whether the last authorization changed the statement (an ignored read became NULL,
    /// an ignored function call or subquery was dropped).
    static LAST_AUTH_REWROTE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

thread_local! {
    /// The statement before the last authorization that changed it.
    static LAST_AUTH_ORIGINAL: std::cell::RefCell<Option<Stmt>> = const { std::cell::RefCell::new(None) };
}

/// See [`LAST_AUTH_REWROTE`].
pub(crate) fn last_authorization_rewrote() -> bool {
    LAST_AUTH_REWROTE.with(std::cell::Cell::get)
}

/// For each result column of the last authorized SELECT, whether authorization changed its
/// expression (`None` when it changed nothing, or the columns cannot be paired).
pub(crate) fn last_authorization_changed_columns(rewritten: &Stmt) -> Option<Vec<bool>> {
    use sqliters_syntax::{ResultColumn, SelectCore};
    LAST_AUTH_ORIGINAL.with(|c| {
        let orig = c.borrow();
        let (Some(Stmt::Select(o)), Stmt::Select(r)) = (orig.as_ref(), rewritten) else {
            return None;
        };
        let (SelectCore::Select { projection: po, .. }, SelectCore::Select { projection: pr, .. }) =
            (&o.body.head, &r.body.head)
        else {
            return None;
        };
        if po.len() != pr.len() {
            return None;
        }
        po.iter()
            .zip(pr)
            .map(|(a, b)| match (a, b) {
                (ResultColumn::Expr { expr: ea, .. }, ResultColumn::Expr { expr: eb, .. }) => Some(ea != eb),
                _ => None,
            })
            .collect()
    })
}

