//! Ports of the `ext/misc` extensions the SQLite shell builds in (`open_db()` in shell.c.in)
//! and testfixture loads with `load_static_extension`.

#[cfg(feature = "ext-decimal")]
pub mod decimal;
#[cfg(all(unix, feature = "ext-fileio"))]
pub mod fileio;
#[cfg(feature = "ext-ieee754")]
pub mod ieee754;
#[cfg(feature = "ext-regexp")]
pub mod regexp;
#[cfg(feature = "ext-basexx")]
pub mod basexx;
#[cfg(feature = "ext-sha")]
pub mod sha;
#[cfg(feature = "ext-stmtrand")]
pub mod stmtrand;
#[cfg(feature = "ext-intck")]
pub mod intck;
#[cfg(feature = "ext-diskused")]
pub mod diskused;
#[cfg(feature = "ext-totype")]
pub mod totype;
#[cfg(feature = "ext-optname")]
pub mod optname;
#[cfg(feature = "ext-dbdata")]
pub mod dbdata;
#[cfg(feature = "ext-recover")]
pub mod recover;
#[cfg(feature = "ext-expert")]
pub mod expert;
#[cfg(any(feature = "ext-zipfile", feature = "ext-sqlar"))]
pub(crate) mod deflate;
#[cfg(feature = "ext-zipfile")]
pub mod zipfile;
#[cfg(feature = "ext-sqlar")]
pub mod sqlar;
#[cfg(feature = "ext-unionvtab")]
pub mod unionvtab;
#[cfg(feature = "ext-cksumvfs")]
pub mod cksumvfs;
#[cfg(feature = "ext-amatch")]
pub mod amatch;
#[cfg(feature = "ext-nextchar")]
pub mod nextchar;
#[cfg(feature = "ext-spellfix")]
pub mod spellfix;
#[cfg(feature = "ext-tryeval")]
pub mod tryeval;
#[cfg(feature = "ext-remember")]
pub mod remember;
#[cfg(feature = "ext-fossildelta")]
pub mod fossildelta;
