//! Ports of the `ext/misc` extensions the SQLite shell builds in (`open_db()` in shell.c.in)
//! and testfixture loads with `load_static_extension`.

pub mod decimal;
#[cfg(unix)]
pub mod fileio;
pub mod ieee754;
pub mod regexp;
pub mod basexx;
pub mod sha;
pub mod stmtrand;
pub mod intck;
pub mod diskused;
pub mod totype;
pub mod optname;
pub mod dbdata;
pub mod recover;
pub mod unionvtab;
pub mod amatch;
pub mod nextchar;
pub mod spellfix;
pub mod tryeval;
pub mod remember;
