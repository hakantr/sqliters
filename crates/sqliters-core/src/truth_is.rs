//! Resolve the legacy truth comparison in SQL scopes with known source columns.

use sqliters_syntax::{
    BinaryOp, ColumnRef, CommonTableExpr, Expr, FromClause, FunctionArgs, QualifiedName,
    ResultColumn, SelectCore, Stmt, TableOrSubquery, UnaryOp,
};

use crate::db_set::DatabaseSet;
use crate::schema::TableSchema;


