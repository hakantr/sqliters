//! `sqliters-ext`: built-in virtual table modules and extensions for `sqliters`.
#![forbid(unsafe_code)]

pub mod closure;
pub mod csv;
pub mod explain;
pub mod fts3;
pub mod fts5;
pub mod fuzzer;
mod fts5_index;
mod fts5_tokenize;
mod fts5_unicode;
pub mod generate_series;
pub mod json_vtab;
pub mod prefixes;
pub mod rtree;

pub use fts5::{Fts5AuxRegistry, Fts5AuxTarget, Fts5Module, Fts5VocabModule};
#[doc(hidden)]
#[cfg(feature = "test-diagnostics")]
pub use fts5::{Fts5StructureModule, Fts5TestAuxCallback, Fts5TestAuxContext, Fts5TokenizeModule,
    fts5_decode_for_testing, fts5_expr_for_testing,
    fts5_rowid_for_testing};
#[doc(hidden)]
#[cfg(feature = "test-diagnostics")]
pub use fts5_tokenize::{Fts5TestTokenizer, Fts5TestTokenizerFactory, Fts5TokenSink,
    Fts5TokenizeMode, fts5_tokenize_for_testing};
#[doc(hidden)]
#[cfg(feature = "test-diagnostics")]
pub use fts5_unicode::{fts5_fold_for_testing, fts5_isalnum_for_testing};

/// `FTS5_INSTTOKEN_SUBTYPE`: the subtype `fts5_insttoken()` gives its result.
pub const FTS5_INSTTOKEN_SUBTYPE: u8 = 73;
pub use fts3::{fts3_test_tokenizer_blob, NearPhrase, fts3_near_match_counts, fts3_test_varint, Fts4AuxModule, Fts3TokModule, Fts4TermModule, FTS3_ENABLE_PARENTHESES, Fts3Module, Fts3TokenizerRegistry, fts3_exprtest, fts3_tokenizer_test_tokens};
pub use closure::ClosureModule;
pub use csv::CsvModule;
pub use explain::ExplainModule;
pub use fuzzer::FuzzerModule;
pub use prefixes::PrefixesModule;
pub use generate_series::GenerateSeriesModule;
pub use json_vtab::{JsonEachModule, JsonTreeModule, JsonbEachModule, JsonbTreeModule};
pub use rtree::{RTreeCoordMode, RTreeModule, eval_rtreedepth, eval_rtreenode, run_rtreecheck};
