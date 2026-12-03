//! Port of `ext/misc/optname.c` (SQLite trunk 5af112c8): the mapping between the bits of
//! `SQLITE_TESTCTRL_OPTIMIZATIONS` (`OPT_MASK(N)` = 1<<(N-1)) and their names. The CLI's
//! `.testctrl optimizations` and testfixture's `optimization_control` use it.

/// `aOpt[]` of ext/misc/optname.c: the names of the optimization bits (the preferred name of a
/// bit comes first), then the special names.
pub const OPT_NAMES: [(u64, &str); 38] = [
    (1 << 0, "QueryFlattener"),
    (1 << 0, "Flatten"),
    (1 << 1, "WindowFunc"),
    (1 << 2, "GroupByOrder"),
    (1 << 3, "JoinMiss"),
    (1 << 4, "DistinctOpt"),
    (1 << 5, "CoverIdxScan"),
    (1 << 6, "OrderByIdxJoin"),
    (1 << 7, "Transitive"),
    (1 << 8, "OmitNoopJoin"),
    (1 << 9, "CountOfView"),
    (1 << 10, "CursorHints"),
    (1 << 11, "Stat4"),
    (1 << 12, "PushDown"),
    (1 << 13, "SimplifyJoin"),
    (1 << 14, "SkipScan"),
    (1 << 15, "PropagateConst"),
    (1 << 16, "MinMaxOpt"),
    (1 << 17, "SeekScan"),
    (1 << 18, "OmitOrderBy"),
    (1 << 19, "BloomFilter"),
    (1 << 20, "DevTest"),
    (1 << 21, "BalancedMerge"),
    (1 << 22, "ReleaseReg"),
    (1 << 23, "FlttnUnionAll"),
    (1 << 24, "IndexedExpr"),
    (1 << 25, "Coroutines"),
    (1 << 26, "NullUnusedCols"),
    (1 << 27, "OnePass"),
    (1 << 28, "OrderBySubq"),
    (1 << 28, "OrderBySubquery"),
    (1 << 29, "StarQuery"),
    (1 << 30, "ExistsToJoin"),
    (1 << 31, "UnionLimit"),
    (1 << 32, "HavingToWhere"),
    (1 << 33, "OmitStmtJrnl"),
    (u64::MAX, "All"),
    (0, "None"),
];

/// `sqlite3_optimization_mask()` (ext/misc/optname.c).
pub fn optimization_mask(name: &str) -> Option<u64> {
    OPT_NAMES.iter().find(|(_, n)| n.eq_ignore_ascii_case(name)).map(|(m, _)| *m)
}

/// `sqlite3_optimization_name()` (ext/misc/optname.c).
pub fn optimization_name(mask: u64) -> Option<&'static str> {
    OPT_NAMES.iter().find(|(m, _)| *m == mask).map(|(_, n)| *n)
}
