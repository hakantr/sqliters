//! The code generator over tables (step V2): the expected listings, query plans and planner
//! dumps below were produced by the reference C library (SQLite 3.54.1: `cexplain` /
//! `cexplain_where` of the scratch builds) for the schema
//!
//! ```sql
//! CREATE TABLE t(a INTEGER PRIMARY KEY, b TEXT DEFAULT 'x', c REAL, d);
//! CREATE INDEX t_b ON t(b);
//! CREATE TABLE u(x, y, z, UNIQUE(x,y));
//! CREATE INDEX t_cd ON t(c COLLATE nocase DESC, d) WHERE d IS NOT NULL;
//! CREATE VIEW v1 AS SELECT a, b AS bb, c+d AS s FROM t WHERE d>0;
//! ```
use std::sync::Arc;

use sqliters_vdbe::vdbeaux::FuncDef;

use crate::build_tab::SchemaRow;
use crate::{Db, DbInfo, Host, PrepareResult};

/// The schema above as the core hands it over: the rows of `sqlite_schema`.
#[derive(Default)]
struct TestHost(crate::sqliteint::LentSchemaSlot);

impl Host for TestHost {
    fn lend_schema_cache(&self, cache: Box<crate::sqliteint::SchemaCache>) {
        self.0.lend(cache);
    }
    fn take_lent_schema_cache(&self) -> Option<Box<crate::sqliteint::SchemaCache>> {
        self.0.take()
    }
    fn user_functions(&self, _name: &str) -> Vec<Arc<FuncDef>> {
        Vec::new()
    }
    fn find_collation(&self, _name: &str) -> Option<String> {
        None
    }
    fn schema_rows(&self, i_db: usize) -> Result<Vec<SchemaRow>, crate::build_tab::SchemaReadError> {
        Ok((|| -> Vec<SchemaRow> {
        if i_db != 0 {
            return Vec::new();
        }
        let row = |ty: &str, name: &str, tbl: &str, rootpage: u32, sql: Option<&str>| SchemaRow {
            ty: ty.to_owned(),
            name: name.to_owned(),
            tbl_name: tbl.to_owned(),
            rootpage,
            sql: sql.map(|s| s.to_owned()), ..Default::default() };
        vec![
            row("table", "t", "t", 2, Some("CREATE TABLE t(a INTEGER PRIMARY KEY, b TEXT DEFAULT 'x', c REAL, d)")),
            row("index", "t_b", "t", 3, Some("CREATE INDEX t_b ON t(b)")),
            row("table", "u", "u", 4, Some("CREATE TABLE u(x, y, z, UNIQUE(x,y))")),
            row("index", "sqlite_autoindex_u_1", "u", 5, None),
            row("index", "t_cd", "t", 6, Some("CREATE INDEX t_cd ON t(c COLLATE nocase DESC, d) WHERE d IS NOT NULL")),
            row("view", "v1", "v1", 0, Some("CREATE VIEW v1 AS SELECT a, b AS bb, c+d AS s FROM t WHERE d>0")),
        ]
    })())
    }
}

/// The connection state of the C run: five schema changes (cookie 5), nothing reset.
fn db(host: &TestHost) -> Db<'_> {
    let mut db = Db::new(host);
    db.a_db = vec![
        DbInfo { z_db_s_name: "main".into(), has_bt: true, file_format: 4, schema_cookie: 5, ..DbInfo::default() },
        DbInfo { z_db_s_name: "temp".into(), has_bt: false, file_format: 4, ..DbInfo::default() },
    ];
    db
}

/// The statement compiles to exactly C's listing (`EXPLAIN`: `addr|opcode|p1|p2|p3|p4|p5|`) or
/// query plan (`EXPLAIN QUERY PLAN`: `id|parent|notused|detail`).
fn check(sql: &str, want: &[&str]) {
    let host = TestHost::default();
    let prog = match crate::prepare(db(&host), sql) {
        PrepareResult::Program(prog) => prog,
        other => panic!("not compiled: {sql}: {other:?}"),
    };
    let got: Vec<String> = if prog.explain == 2 {
        prog.list(2)
            .iter()
            .map(|r| {
                r.iter()
                    .map(|v| match v {
                        sqliters_types::Value::Integer(i) => i.to_string(),
                        sqliters_types::Value::Text(s) => s.clone(),
                        _ => String::new(),
                    })
                    .collect::<Vec<_>>()
                    .join("|")
            })
            .collect()
    } else {
        crate::explain_text(&prog)
    };
    assert_eq!(got, want, "{sql}");
}

/// The planner's term / loop / path dump is exactly the dump of the instrumented C library.
fn check_where_dump(sql: &str, want: &[&str]) {
    let host = TestHost::default();
    let (r, _, dump) = crate::prepare_with_where_dump(db(&host), sql);
    assert!(matches!(r, PrepareResult::Program(_)), "{sql}");
    assert_eq!(dump, want, "{sql}");
}

#[test]
fn order_by_with_index_lookup() {
    check(
        "EXPLAIN SELECT b,c FROM t WHERE b='q' ORDER BY d",
        &[
            "0|Init|0|23|0||0|",
            "1|SorterOpen|1|4|0|k(1,B)|0|",
            "2|OpenRead|0|2|0|4|0|",
            "3|OpenRead|2|3|0|k(2,,)|2|",
            "4|String8|0|1|0|q|0|",
            "5|SeekGE|2|15|1|1|0|",
            "6|IdxGT|2|15|1|1|0|",
            "7|DeferredSeek|2|0|0||0|",
            "8|Column|2|0|3|x|0|",
            "9|Column|0|2|4||0|",
            "10|RealAffinity|4|0|0||0|",
            "11|Column|0|3|2||0|",
            "12|MakeRecord|2|3|5||0|",
            "13|SorterInsert|1|5|2|3|0|",
            "14|Next|2|6|1||0|",
            "15|OpenPseudo|3|6|4||0|",
            "16|SorterSort|1|22|0||0|",
            "17|SorterData|1|6|3||0|",
            "18|Column|3|2|4||0|",
            "19|Column|3|1|3||0|",
            "20|ResultRow|3|2|0||0|",
            "21|SorterNext|1|17|0||0|",
            "22|Halt|0|0|0||0|",
            "23|Transaction|0|0|5|0|1|",
            "24|Goto|0|1|0||0|",
        ],
    );
}

#[test]
fn join_with_rowid_lookup() {
    check(
        "EXPLAIN SELECT t.b, u.z FROM t JOIN u ON u.x=t.a WHERE u.y>3",
        &[
            "0|Init|0|13|0||0|",
            "1|OpenRead|1|4|0|3|0|",
            "2|OpenRead|0|2|0|2|0|",
            "3|Rewind|1|12|0||0|",
            "4|Column|1|1|1||0|",
            "5|Le|2|11|1|BINARY-8|81|",
            "6|Column|1|0|3||0|",
            "7|SeekRowid|0|11|3||0|",
            "8|Column|0|1|4|x|0|",
            "9|Column|1|2|5||0|",
            "10|ResultRow|4|2|0||0|",
            "11|Next|1|4|0||1|",
            "12|Halt|0|0|0||0|",
            "13|Transaction|0|0|5|0|1|",
            "14|Integer|3|2|0||0|",
            "15|Goto|0|1|0||0|",
        ],
    );
}

#[test]
fn count_star_uses_smallest_index() {
    check(
        "EXPLAIN SELECT count(*) FROM t",
        &[
            "0|Init|0|7|0||0|",
            "1|OpenRead|1|3|0|k(2,,)|0|",
            "2|Count|1|1|0||0|",
            "3|Close|1|0|0||0|",
            "4|Copy|1|2|0||0|",
            "5|ResultRow|2|1|0||0|",
            "6|Halt|0|0|0||0|",
            "7|Transaction|0|0|5|0|1|",
            "8|Goto|0|1|0||0|",
        ],
    );
}

#[test]
fn or_optimization() {
    check(
        "EXPLAIN SELECT * FROM t WHERE b IN (1,2,3) OR a=4",
        &[
            "0|Init|0|45|0||0|",
            "1|OpenRead|0|2|0|4|0|",
            "2|Null|0|2|0||0|",
            "3|Integer|36|1|0||0|",
            "4|ReopenIdx|1|3|0|k(2,,)|2|",
            "5|BeginSubrtn|0|5|0||0|",
            "6|Once|0|18|0||0|",
            "7|OpenEphemeral|2|1|0|k(1,B)|0|",
            "8|Integer|1|6|0||0|",
            "9|MakeRecord|6|1|7|B|0|",
            "10|IdxInsert|2|7|6|1|0|",
            "11|Integer|2|6|0||0|",
            "12|MakeRecord|6|1|7|B|0|",
            "13|IdxInsert|2|7|6|1|0|",
            "14|Integer|3|6|0||0|",
            "15|MakeRecord|6|1|7|B|0|",
            "16|IdxInsert|2|7|6|1|0|",
            "17|NullRow|2|0|0||0|",
            "18|Return|5|6|1||0|",
            "19|Rewind|2|31|0||0|",
            "20|Column|2|0|4||0|",
            "21|IsNull|4|30|0||0|",
            "22|Affinity|4|1|0|B|0|",
            "23|SeekGE|1|30|4|1|0|",
            "24|IdxGT|1|30|4|1|0|",
            "25|DeferredSeek|1|0|0|[0,1,0,0]|0|",
            "26|IdxRowid|1|3|0||0|",
            "27|RowSetTest|2|29|3|0|0|",
            "28|Gosub|1|37|0||0|",
            "29|Next|1|24|0||0|",
            "30|Next|2|20|0||0|",
            "31|Integer|4|8|0||0|",
            "32|SeekRowid|0|36|8||0|",
            "33|Rowid|0|3|0||0|",
            "34|RowSetTest|2|36|3|-1|0|",
            "35|Gosub|1|37|0||0|",
            "36|Goto|0|44|0||0|",
            "37|Rowid|0|9|0||0|",
            "38|Column|0|1|10|x|0|",
            "39|Column|0|2|11||0|",
            "40|RealAffinity|11|0|0||0|",
            "41|Column|0|3|12||0|",
            "42|ResultRow|9|4|0||0|",
            "43|Return|1|37|0||0|",
            "44|Halt|0|0|0||0|",
            "45|Transaction|0|0|5|0|1|",
            "46|Goto|0|1|0||0|",
        ],
    );
}

#[test]
fn left_join_of_a_flattened_view() {
    check(
        "EXPLAIN SELECT * FROM u LEFT JOIN v1 ON u.x=v1.a",
        &[
            "0|Init|0|28|0||0|",
            "1|OpenRead|0|4|0|3|0|",
            "2|OpenRead|2|2|0|4|0|",
            "3|Rewind|0|27|0||0|",
            "4|Integer|0|1|0||0|",
            "5|Column|0|0|2||0|",
            "6|SeekRowid|2|23|2||0|",
            "7|Column|2|3|3||0|",
            "8|Integer|0|4|0||0|",
            "9|Le|4|23|3|BINARY-8|81|",
            "10|Integer|1|1|0||0|",
            "11|Column|0|0|5||0|",
            "12|Column|0|1|6||0|",
            "13|Column|0|2|7||0|",
            "14|Rowid|2|8|0||0|",
            "15|Column|2|1|9|x|0|",
            "16|IfNullRow|2|21|10||0|",
            "17|Column|2|2|4||0|",
            "18|RealAffinity|4|0|0||0|",
            "19|Column|2|3|3||0|",
            "20|Add|3|4|10||0|",
            "21|ClrSubtype|10|0|0||0|",
            "22|ResultRow|5|6|0||0|",
            "23|IfPos|1|26|0||0|",
            "24|NullRow|2|0|0||0|",
            "25|Goto|0|10|0||0|",
            "26|Next|0|4|0||1|",
            "27|Halt|0|0|0||0|",
            "28|Transaction|0|0|5|0|1|",
            "29|Goto|0|1|0||0|",
        ],
    );
}

#[test]
fn exists_to_join() {
    check(
        "EXPLAIN SELECT * FROM t WHERE EXISTS (SELECT 1 FROM u WHERE u.x=t.a)",
        &[
            "0|Init|0|19|0||0|",
            "1|IfNot|1|18|1||0|",
            "2|OpenRead|0|2|0|4|0|",
            "3|OpenRead|3|5|0|k(3,,,)|0|",
            "4|Rewind|0|18|0||0|",
            "5|Rewind|3|17|2|0|0|",
            "6|Column|3|0|2||0|",
            "7|Rowid|0|3|0||0|",
            "8|Ne|3|16|2|BINARY-8|83|",
            "9|Rowid|0|4|0||0|",
            "10|Column|0|1|5|x|0|",
            "11|Column|0|2|6||0|",
            "12|RealAffinity|6|0|0||0|",
            "13|Column|0|3|7||0|",
            "14|ResultRow|4|4|0||0|",
            "15|Goto|0|17|0||0|",
            "16|Next|3|6|0||1|",
            "17|Next|0|5|0||1|",
            "18|Halt|0|0|0||0|",
            "19|Transaction|0|0|5|0|1|",
            "20|Integer|1|1|0||0|",
            "21|Goto|0|1|0||0|",
        ],
    );
}

#[test]
fn compound_with_order_by() {
    check(
        "EXPLAIN SELECT a FROM t UNION SELECT x FROM u ORDER BY 1",
        &[
            "0|Init|0|49|0||0|",
            "1|Integer|0|1|0||0|",
            "2|InitCoroutine|3|10|3||0|",
            "3|Noop|2|3|0||0|",
            "4|OpenRead|1|2|0|0|0|",
            "5|Rewind|1|9|0||0|",
            "6|Rowid|1|7|0||0|",
            "7|Yield|3|0|0||0|",
            "8|Next|1|6|0||1|",
            "9|EndCoroutine|3|0|0||0|",
            "10|InitCoroutine|4|44|11||0|",
            "11|Noop|3|3|0||0|",
            "12|OpenRead|4|5|0|k(3,,,)|0|",
            "13|Rewind|4|17|8|0|0|",
            "14|Column|4|0|8||0|",
            "15|Yield|4|0|0||0|",
            "16|Next|4|14|0||1|",
            "17|EndCoroutine|4|0|0||0|",
            "18|IfNot|1|21|0||0|",
            "19|Compare|7|2|1|k(1,B)|0|",
            "20|Jump|21|24|21||0|",
            "21|Copy|7|2|0||0|",
            "22|Integer|1|1|0||0|",
            "23|ResultRow|7|1|0||0|",
            "24|Return|5|0|0||0|",
            "25|IfNot|1|28|0||0|",
            "26|Compare|8|2|1|k(1,B)|0|",
            "27|Jump|28|31|28||0|",
            "28|Copy|8|2|0||0|",
            "29|Integer|1|1|0||0|",
            "30|ResultRow|8|1|0||0|",
            "31|Return|6|0|0||0|",
            "32|Gosub|6|25|0||0|",
            "33|Yield|4|48|0||0|",
            "34|Goto|0|32|0||0|",
            "35|Gosub|5|18|0||0|",
            "36|Yield|3|48|0||0|",
            "37|Goto|0|35|0||0|",
            "38|Gosub|5|18|0||0|",
            "39|Yield|3|32|0||0|",
            "40|Goto|0|46|0||0|",
            "41|Gosub|6|25|0||0|",
            "42|Yield|4|35|0||0|",
            "43|Goto|0|46|0||0|",
            "44|Yield|3|33|0||0|",
            "45|Yield|4|35|0||0|",
            "46|Compare|7|8|1|k(2,B,)|0|",
            "47|Jump|38|39|41||0|",
            "48|Halt|0|0|0||0|",
            "49|Transaction|0|0|5|0|1|",
            "50|Goto|0|1|0||0|",
        ],
    );
}

#[test]
fn partial_index_with_collation() {
    check(
        "EXPLAIN SELECT a FROM t WHERE d IS NOT NULL AND c='abc' COLLATE nocase",
        &[
            "0|Init|0|12|0||0|",
            "1|OpenRead|1|6|0|k(3,-NOCASE,,)|0|",
            "2|String8|0|1|0|abc|0|",
            "3|IsNull|1|11|0||0|",
            "4|Null|0|2|0||0|",
            "5|Affinity|1|1|0|C|0|",
            "6|SeekGT|1|11|1|2|0|",
            "7|IdxGT|1|11|1|1|0|",
            "8|IdxRowid|1|3|0||0|",
            "9|ResultRow|3|1|0||0|",
            "10|Next|1|7|0||0|",
            "11|Halt|0|0|0||0|",
            "12|Transaction|0|0|5|0|1|",
            "13|Goto|0|1|0||0|",
        ],
    );
}

#[test]
fn in_subquery_uses_index_of_rhs() {
    check(
        "EXPLAIN SELECT * FROM t WHERE a IN (SELECT x FROM u)",
        &[
            "0|Init|0|25|0||0|",
            "1|OpenRead|0|2|0|4|0|",
            "2|BeginSubrtn|0|2|0|subrtnsig:1,C|0|",
            "3|Once|0|12|0||0|",
            "4|OpenEphemeral|2|1|0|k(1,B)|0|",
            "5|OpenRead|3|5|0|k(3,,,)|0|",
            "6|Rewind|3|11|3|0|0|",
            "7|Column|3|0|3||0|",
            "8|MakeRecord|3|1|4|C|0|",
            "9|IdxInsert|2|4|3|1|0|",
            "10|Next|3|7|0||1|",
            "11|NullRow|2|0|0||0|",
            "12|Return|2|3|1||0|",
            "13|Rewind|2|24|0||0|",
            "14|Column|2|0|1||0|",
            "15|IsNull|1|23|0||0|",
            "16|SeekRowid|0|23|1||0|",
            "17|Rowid|0|5|0||0|",
            "18|Column|0|1|6|x|0|",
            "19|Column|0|2|7||0|",
            "20|RealAffinity|7|0|0||0|",
            "21|Column|0|3|8||0|",
            "22|ResultRow|5|4|0||0|",
            "23|Next|2|14|0||0|",
            "24|Halt|0|0|0||0|",
            "25|Transaction|0|0|5|0|1|",
            "26|Goto|0|1|0||0|",
        ],
    );
}

#[test]
fn eqp_join() {
    check(
        "EXPLAIN QUERY PLAN SELECT t.b, u.z FROM t JOIN u ON u.x=t.a WHERE u.y>3",
        &[
            "3|0|216|SCAN u",
            "7|0|45|SEARCH t USING INTEGER PRIMARY KEY (rowid=?)",
        ],
    );
}

#[test]
fn eqp_or_optimization() {
    check(
        "EXPLAIN QUERY PLAN SELECT * FROM t WHERE b IN (1,2,3) OR a=4",
        &[
            "4|0|0|MULTI-INDEX OR",
            "5|4|0|INDEX 1",
            "28|5|78|SEARCH t USING INDEX t_b (b=?)",
            "34|4|0|INDEX 2",
            "37|34|45|SEARCH t USING INTEGER PRIMARY KEY (rowid=?)",
        ],
    );
}

#[test]
fn eqp_subqueries() {
    check(
        "EXPLAIN QUERY PLAN SELECT (SELECT max(z) FROM u WHERE u.x=t.a), a IN (SELECT y FROM u WHERE z>1) FROM t ORDER BY d",
        &[
            "3|0|216|SCAN t",
            "6|0|0|CORRELATED SCALAR SUBQUERY 1",
            "11|6|216|SEARCH u",
            "29|0|0|LIST SUBQUERY 2",
            "32|29|216|SCAN u",
            "40|29|0|CREATE BLOOM FILTER",
            "62|0|0|USE TEMP B-TREE FOR ORDER BY",
        ],
    );
}

#[test]
fn eqp_compound() {
    check(
        "EXPLAIN QUERY PLAN SELECT a FROM t UNION SELECT x FROM u ORDER BY 1",
        &[
            "2|0|0|MERGE (UNION)",
            "4|2|0|LEFT",
            "7|4|216|SCAN t",
            "14|2|0|RIGHT",
            "17|14|214|SCAN u USING COVERING INDEX sqlite_autoindex_u_1",
        ],
    );
}

#[test]
fn eqp_materialized_subquery() {
    check(
        "EXPLAIN QUERY PLAN SELECT * FROM (SELECT DISTINCT b FROM t) JOIN u ON x=b",
        &[
            "2|0|0|CO-ROUTINE (subquery-1)",
            "5|2|214|SCAN t USING COVERING INDEX t_b",
            "15|0|186|SCAN (subquery-1)",
            "18|0|62|SEARCH u USING INDEX sqlite_autoindex_u_1 (x=?)",
        ],
    );
}

#[test]
fn planner_dump_of_a_join() {
    check_where_dump(
        "EXPLAIN SELECT t.b, u.z FROM t JOIN u ON u.x=t.a WHERE u.y>3",
        &[
            "WC nTerm=3 nBase=2",
            "TERM 0 top=55 op=4 cur=1 col=1 prR=0 prA=2 fl=0 prob=1 parent=-1 nChild=0 iField=0",
            "TERM 1 top=54 op=2 cur=1 col=0 prR=1 prA=3 fl=8 prob=1 parent=-1 nChild=1 iField=0",
            "TERM 2 top=54 op=2 cur=0 col=-1 prR=2 prA=3 fl=3 prob=1 parent=1 nChild=0 iField=0",
            "LOOP add tab=0 idx=- ws=100 nEq=0 nBtm=0 nTop=0 nSkip=0 nLTerm=0 iSortIdx=0 rSetup=0 rRun=216 nOut=200 prereq=0",
            "LOOP add tab=0 idx=- ws=1101 nEq=1 nBtm=0 nTop=0 nSkip=0 nLTerm=1 iSortIdx=0 rSetup=0 rRun=45 nOut=0 prereq=2",
            "LOOP replace tab=0 idx=- ws=100 nEq=0 nBtm=0 nTop=0 nSkip=0 nLTerm=0 iSortIdx=0 rSetup=0 rRun=216 nOut=200 prereq=0",
            "LOOP with tab=0 idx=t_b ws=240 nEq=0 nBtm=0 nTop=0 nSkip=0 nLTerm=0 iSortIdx=0 rSetup=0 rRun=214 nOut=200 prereq=0",
            "LOOP add tab=1 idx=- ws=800100 nEq=0 nBtm=0 nTop=0 nSkip=0 nLTerm=0 iSortIdx=0 rSetup=0 rRun=216 nOut=199 prereq=0",
            "PATH est=0 nRow=199 rCost=246 rUnsort=244 isOrdered=0 rev=0 nOBSat=0 eDistinct=0 loops=[1:-:800100,0:-:1101]",
        ],
    );
}

// ---- step V3: GROUP BY over tables, FILTER, recursive common table expressions ----

/// What is still not ported is reported, never approximated.
#[test]
fn unsupported_in_v3() {
    let host = TestHost::default();
    // (V4b: table-valued functions are ported - see vtab_tests.rs; V5: DML is ported; V6: the
    // DDL statement kinds are ported, PRAGMA is not)
    for sql in ["pragma page_size"] {
        assert!(matches!(crate::prepare(db(&host), sql), PrepareResult::Unsupported(_)), "{sql}");
    }
    assert!(matches!(crate::prepare(db(&host), "insert into t(b) values(1)"), PrepareResult::Program(_)));
    // C 3.54.1 compiles it (EXPLAIN lists a program): port status, not C behaviour
    assert!(matches!(
        crate::prepare(
            db(&host),
            "create trigger tr after insert on t begin select 1; end"
        ),
        PrepareResult::Program(_)
    ));
}
#[test]
fn group_by_in_index_order() {
    check(
        "EXPLAIN SELECT b, count(*) FROM t GROUP BY b",
        &[
            "0|Init|0|33|0||0|",
            "1|Noop|1|1|0||0|",
            "2|Integer|0|2|0||0|",
            "3|Null|0|5|5||0|",
            "4|Gosub|4|29|0||0|",
            "5|OpenRead|2|3|0|k(2,,)|0|",
            "6|Rewind|2|19|7|0|0|",
            "7|Column|2|0|6|x|0|",
            "8|Compare|5|6|1|k(1,B)|0|",
            "9|Jump|10|14|10||0|",
            "10|Gosub|3|23|0||0|",
            "11|Move|6|5|1||0|",
            "12|IfPos|2|32|0||0|",
            "13|Gosub|4|29|0||0|",
            "14|AggStep|0|0|8|count(0)|0|",
            "15|If|1|17|0||0|",
            "16|Column|2|0|7|x|0|",
            "17|Integer|1|1|0||0|",
            "18|Next|2|7|0||1|",
            "19|Gosub|3|23|0||0|",
            "20|Goto|0|32|0||0|",
            "21|Integer|1|2|0||0|",
            "22|Return|3|0|0||0|",
            "23|IfPos|1|25|0||0|",
            "24|Return|3|0|0||0|",
            "25|AggFinal|8|0|0|count(0)|0|",
            "26|Copy|7|9|1||0|",
            "27|ResultRow|9|2|0||0|",
            "28|Return|3|0|0||0|",
            "29|Null|0|7|8||0|",
            "30|Integer|0|1|0||0|",
            "31|Return|4|0|0||0|",
            "32|Halt|0|0|0||0|",
            "33|Transaction|0|0|5|0|1|",
            "34|Null|0|5|5||0|",
            "35|Goto|0|1|0||0|",
        ],
    );
    // the planner and aggregate-info dump of the instrumented C library
    check_where_dump(
        "EXPLAIN SELECT b, count(*) FROM t GROUP BY b",
        &[
            "WC nTerm=0 nBase=0",
            "LOOP add tab=0 idx=- ws=100 nEq=0 nBtm=0 nTop=0 nSkip=0 nLTerm=0 iSortIdx=0 rSetup=0 rRun=216 nOut=200 prereq=0",
            "LOOP add tab=0 idx=t_b ws=240 nEq=0 nBtm=0 nTop=0 nSkip=0 nLTerm=0 iSortIdx=3 rSetup=0 rRun=214 nOut=200 prereq=0",
            "PATH est=0 nRow=200 rCost=214 rUnsort=212 isOrdered=0 rev=0 nOBSat=0 eDistinct=0 loops=[0:t_b:240]",
            "PATH est=201 nRow=200 rCost=214 rUnsort=212 isOrdered=1 rev=0 nOBSat=1 eDistinct=0 loops=[0:t_b:240]",
            "AGG groupby sel=1 nCol=1 nAcc=1 nFunc=1 nSortCol=1 sortIdx=1 sortPTab=0 useSortIdx=0 firstReg=7 x=[0,0,0,0] nWhere=0 nHaving=0 nGroupBy=1",
            "AGGCOL 0 tab=t iTable=0 iColumn=1 iSorter=0 op=170",
            "AGGFUNC 0 name=count nArg=0 iDistinct=-1 iOBTab=-1 bOBPayload=0 bOBUnique=0 bUseSubtype=0 filter=0",
        ],
    );
}

#[test]
fn group_by_with_sorter_filter_and_having() {
    check(
        "EXPLAIN SELECT d, sum(c) FILTER (WHERE a>1) FROM t GROUP BY d HAVING count(*)>1",
        &[
            "0|Init|0|51|0||0|",
            "1|SorterOpen|1|3|0|k(1,B)|0|",
            "2|Integer|0|2|0||0|",
            "3|Null|0|5|5||0|",
            "4|Gosub|4|47|0||0|",
            "5|OpenRead|0|2|0|4|0|",
            "6|Rewind|0|14|0||0|",
            "7|Column|0|3|12||0|",
            "8|Column|0|2|13||0|",
            "9|RealAffinity|13|0|0||0|",
            "10|Rowid|0|14|0||0|",
            "11|MakeRecord|12|3|15||0|",
            "12|SorterInsert|1|15|0||0|",
            "13|Next|0|7|0||1|",
            "14|OpenPseudo|2|15|3||0|",
            "15|SorterSort|1|50|0||0|",
            "16|SorterData|1|15|2||0|",
            "17|Column|2|0|6||0|",
            "18|Compare|5|6|1|k(1,B)|0|",
            "19|Jump|20|24|20||0|",
            "20|Gosub|3|38|0||0|",
            "21|Move|6|5|1||0|",
            "22|IfPos|2|50|0||0|",
            "23|Gosub|4|47|0||0|",
            "24|Column|2|2|16||0|",
            "25|Le|17|29|16||84|",
            "26|Column|2|1|16||0|",
            "27|RealAffinity|16|0|0||0|",
            "28|AggStep|0|16|10|sum(1)|1|",
            "29|AggStep|0|0|11|count(0)|0|",
            "30|If|1|32|0||0|",
            "31|Column|2|0|7||0|",
            "32|Integer|1|1|0||0|",
            "33|SorterNext|1|16|0||0|",
            "34|Gosub|3|38|0||0|",
            "35|Goto|0|50|0||0|",
            "36|Integer|1|2|0||0|",
            "37|Return|3|0|0||0|",
            "38|IfPos|1|40|0||0|",
            "39|Return|3|0|0||0|",
            "40|AggFinal|10|1|0|sum(1)|0|",
            "41|AggFinal|11|0|0|count(0)|0|",
            "42|Le|17|39|11||80|",
            "43|Copy|7|18|0||0|",
            "44|Copy|10|19|0||0|",
            "45|ResultRow|18|2|0||0|",
            "46|Return|3|0|0||0|",
            "47|Null|0|7|11||0|",
            "48|Integer|0|1|0||0|",
            "49|Return|4|0|0||0|",
            "50|Halt|0|0|0||0|",
            "51|Transaction|0|0|5|0|1|",
            "52|Null|0|5|5||0|",
            "53|Integer|1|17|0||0|",
            "54|Goto|0|1|0||0|",
        ],
    );
    // the planner and aggregate-info dump of the instrumented C library
    check_where_dump(
        "EXPLAIN SELECT d, sum(c) FILTER (WHERE a>1) FROM t GROUP BY d HAVING count(*)>1",
        &[
            "WC nTerm=0 nBase=0",
            "LOOP add tab=0 idx=- ws=100 nEq=0 nBtm=0 nTop=0 nSkip=0 nLTerm=0 iSortIdx=0 rSetup=0 rRun=216 nOut=200 prereq=0",
            "PATH est=0 nRow=200 rCost=216 rUnsort=214 isOrdered=0 rev=0 nOBSat=0 eDistinct=0 loops=[0:-:100]",
            "PATH est=201 nRow=200 rCost=258 rUnsort=216 isOrdered=0 rev=0 nOBSat=0 eDistinct=0 loops=[0:-:100]",
            "AGG groupby sel=1 nCol=3 nAcc=1 nFunc=2 nSortCol=3 sortIdx=1 sortPTab=2 useSortIdx=1 firstReg=7 x=[1,0,0,0] nWhere=0 nHaving=1 nGroupBy=1",
            "AGGCOL 0 tab=t iTable=0 iColumn=3 iSorter=0 op=170",
            "AGGCOL 1 tab=t iTable=0 iColumn=2 iSorter=1 op=170",
            "AGGCOL 2 tab=t iTable=0 iColumn=-1 iSorter=2 op=170",
            "AGGFUNC 0 name=sum nArg=1 iDistinct=-1 iOBTab=-1 bOBPayload=0 bOBUnique=0 bUseSubtype=0 filter=1",
            "AGGFUNC 1 name=count nArg=0 iDistinct=-1 iOBTab=-1 bOBPayload=0 bOBUnique=0 bUseSubtype=0 filter=0",
        ],
    );
}

#[test]
fn recursive_cte_listing() {
    check(
        "EXPLAIN WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM c WHERE n<5) SELECT n FROM c",
        &[
            "0|Init|0|29|0||0|",
            "1|InitCoroutine|1|23|2||0|",
            "2|OpenPseudo|1|2|1||0|",
            "3|OpenEphemeral|2|1|0||0|",
            "4|Integer|1|3|0||0|",
            "5|MakeRecord|3|1|4||0|",
            "6|NewRowid|2|5|0||0|",
            "7|Insert|2|4|5||8|",
            "8|Rewind|2|22|0||0|",
            "9|Stale|1|0|0||0|",
            "10|RowData|2|2|0||0|",
            "11|Delete|2|0|0||0|",
            "12|Column|1|0|6||0|",
            "13|Yield|1|0|0||0|",
            "14|Column|1|0|4||0|",
            "15|Ge|7|21|4|BINARY-8|80|",
            "16|Column|1|0|4||0|",
            "17|Add|8|4|3||0|",
            "18|MakeRecord|3|1|4||0|",
            "19|NewRowid|2|5|0||0|",
            "20|Insert|2|4|5||8|",
            "21|Goto|0|8|0||0|",
            "22|EndCoroutine|1|0|0||0|",
            "23|InitCoroutine|1|0|2||0|",
            "24|Yield|1|28|0||0|",
            "25|Copy|6|9|0||2|",
            "26|ResultRow|9|1|0||0|",
            "27|Goto|0|24|0||0|",
            "28|Halt|0|0|0||0|",
            "29|Integer|5|7|0||0|",
            "30|Integer|1|8|0||0|",
            "31|Goto|0|1|0||0|",
        ],
    );
}

#[test]
fn recursive_cte_query_plan() {
    check(
        "EXPLAIN QUERY PLAN WITH RECURSIVE c(n) AS (SELECT x FROM u UNION SELECT n+1 FROM c, t WHERE t.a=c.n ORDER BY 1) SELECT n FROM c WHERE n IN (SELECT a FROM t)",
        &[
            "2|0|0|CO-ROUTINE c",
            "6|2|0|SETUP",
            "8|6|214|SCAN u USING COVERING INDEX sqlite_autoindex_u_1",
            "25|2|0|RECURSIVE STEP",
            "27|25|216|SCAN c",
            "28|25|45|SEARCH t USING INTEGER PRIMARY KEY (rowid=?)",
            "42|0|186|SCAN c",
            "47|0|0|USING ROWID SEARCH ON TABLE t FOR IN-OPERATOR",
        ],
    );
}

// ---- step V4a: window functions ----

/// An aggregate as a window function over a table: the listing of the C library.
#[test]
fn window_aggregate_listing() {
    check(
        "EXPLAIN SELECT sum(a) OVER () FROM t",
        &[
            "0|Init|0|57|0||0|",
            "1|Null|0|1|0||0|",
            "2|InitCoroutine|3|9|3||0|",
            "3|OpenRead|6|3|0|k(2,,)|0|",
            "4|Rewind|6|8|4|0|0|",
            "5|IdxRowid|6|4|0||0|",
            "6|Yield|3|0|0||0|",
            "7|Next|6|5|0||1|",
            "8|EndCoroutine|3|0|0||0|",
            "9|OpenEphemeral|1|1|0||0|",
            "10|OpenDup|2|1|0||0|",
            "11|OpenDup|3|1|0||0|",
            "12|OpenDup|4|1|0||0|",
            "13|Integer|1|5|0||0|",
            "14|InitCoroutine|3|0|3||0|",
            "15|Yield|3|38|0||0|",
            "16|Copy|4|7|0||2|",
            "17|MakeRecord|7|1|8||0|",
            "18|NewRowid|2|9|0||0|",
            "19|Insert|2|8|9||0|",
            "20|Ne|5|25|9||0|",
            "21|Null|0|1|0||0|",
            "22|Rewind|1|0|0||0|",
            "23|Rewind|4|0|0||0|",
            "24|Goto|0|37|0||0|",
            "25|Goto|0|37|0||0|",
            "26|Column|4|0|10||0|",
            "27|AggStep|0|10|1|sum(1)|1|",
            "28|Next|4|30|0||0|",
            "29|Goto|0|31|0||0|",
            "30|Goto|0|26|0||0|",
            "31|AggValue|1|1|2|sum(1)|0|",
            "32|Gosub|6|53|0||0|",
            "33|Delete|1|0|0||2|",
            "34|Next|1|36|0||0|",
            "35|Goto|0|37|0||0|",
            "36|Goto|0|32|0||0|",
            "37|Goto|0|15|0||0|",
            "38|Rewind|2|51|0||0|",
            "39|Column|4|0|10||0|",
            "40|AggStep|0|10|1|sum(1)|1|",
            "41|Next|4|43|0||0|",
            "42|Goto|0|44|0||0|",
            "43|Goto|0|39|0||0|",
            "44|AggValue|1|1|2|sum(1)|0|",
            "45|Gosub|6|53|0||0|",
            "46|Delete|1|0|0||2|",
            "47|Next|1|49|0||0|",
            "48|Goto|0|51|0||0|",
            "49|Goto|0|45|0||0|",
            "50|Goto|0|44|0||0|",
            "51|ResetSorter|1|0|0||0|",
            "52|Goto|0|56|0||0|",
            "53|Copy|2|11|0||0|",
            "54|ResultRow|11|1|0||0|",
            "55|Return|6|0|0||0|",
            "56|Halt|0|0|0||0|",
            "57|Transaction|0|0|5|0|1|",
            "58|Goto|0|1|0||0|",
        ],
    );
}

/// The Window objects at sqlite3WindowCodeStep() (one SELECT per window list after the
/// rewrite: four nested sub-queries) are exactly those of the instrumented C library.
#[test]
fn window_objects_dump() {
    let host = TestHost::default();
    let sql = "EXPLAIN SELECT b, rank() OVER (PARTITION BY c ORDER BY b ROWS BETWEEN 1 PRECEDING AND 2 FOLLOWING EXCLUDE TIES), max(a) OVER (PARTITION BY c ORDER BY b ROWS BETWEEN 1 PRECEDING AND 2 FOLLOWING EXCLUDE TIES), lag(d, 2) OVER win, nth_value(d, 2) OVER win FROM t WINDOW win AS (ORDER BY a RANGE BETWEEN 2 PRECEDING AND 1 FOLLOWING)";
    let (r, _, dump) = crate::prepare_with_where_dump(db(&host), sql);
    assert!(matches!(r, PrepareResult::Program(_)), "{sql}");
    let win: Vec<&str> = dump.iter().map(|s| s.as_str()).filter(|s| s.starts_with("WIN ")).collect();
    assert_eq!(
        win,
        [
            "WIN 0 sel=4 func=nth_value/2 flags=810001 frm=90 start=89 end=87 excl=0 implicit=0 pStart=1 pEnd=1 part=-1 ob=1 filter=0 eph=16 accum=10 result=11 csrApp=22 regApp=21 regPart=0 nBuf=4 argCol=5 regOne=20 rs=0 re=0 exprArgs=0 eDelete=2 regArg=39",
            "WIN 0 sel=3 func=lag/2 flags=810001 frm=77 start=91 end=86 excl=0 implicit=0 pStart=0 pEnd=0 part=-1 ob=1 filter=0 eph=11 accum=7 result=8 csrApp=24 regApp=0 regPart=0 nBuf=4 argCol=5 regOne=55 rs=0 re=0 exprArgs=0 eDelete=0 regArg=66",
            "WIN 0 sel=2 func=max/1 flags=8801021 frm=77 start=89 end=87 excl=95 implicit=0 pStart=1 pEnd=1 part=1 ob=1 filter=0 eph=6 accum=4 result=5 csrApp=26 regApp=0 regPart=81 nBuf=4 argCol=6 regOne=82 rs=83 re=84 exprArgs=0 eDelete=2 regArg=98",
            "WIN 0 sel=1 func=rank/0 flags=810001 frm=90 start=91 end=86 excl=0 implicit=0 pStart=0 pEnd=0 part=1 ob=1 filter=0 eph=1 accum=1 result=2 csrApp=0 regApp=0 regPart=109 nBuf=4 argCol=6 regOne=110 rs=0 re=0 exprArgs=0 eDelete=1 regArg=125",
        ],
        "{sql}"
    );
}

// ---- step V6: schema statements ----

/// C 3.54.1 (`$S/bin/sqlite3`, the schema of [`TestHost`] created by five statements, `.mode list`):
/// `EXPLAIN DROP TABLE u`.
#[test]
fn v6_drop_table_with_autoindex() {
    check(
        "EXPLAIN DROP TABLE u",
        &[
            "0|Init|0|60|0||0|",
            "1|Null|0|1|0||0|",
            "2|OpenWrite|0|1|0|5|0|",
            "3|Rewind|0|11|0||0|",
            "4|Column|0|2|2||0|",
            "5|Ne|3|10|2|BINARY-8|82|",
            "6|Column|0|0|2||0|",
            "7|Eq|4|10|2|BINARY-8|82|",
            "8|Rowid|0|5|0||0|",
            "9|Delete|0|0|0||2|",
            "10|Next|0|4|0||1|",
            "11|Destroy|5|2|0||0|",
            "12|Null|0|6|7||0|",
            "13|OpenEphemeral|2|0|6||0|",
            "14|IfNot|2|22|1||0|",
            "15|OpenRead|1|1|0|4|0|",
            "16|Rewind|1|22|0||0|",
            "17|Column|1|3|13||0|",
            "18|Ne|2|21|13|BINARY-8|84|",
            "19|Rowid|1|7|0||0|",
            "20|Insert|2|6|7||0|",
            "21|Next|1|17|0||1|",
            "22|OpenWrite|1|1|0|5|0|",
            "23|Rewind|2|34|0||0|",
            "24|Rowid|2|7|0||0|",
            "25|NotExists|1|33|7||0|",
            "26|Column|1|0|8||0|",
            "27|Column|1|1|9||0|",
            "28|Column|1|2|10||0|",
            "29|Integer|5|11|0||0|",
            "30|Column|1|4|12||0|",
            "31|MakeRecord|8|5|15|BBBDB|0|",
            "32|Insert|1|15|7||0|",
            "33|Next|2|24|0||0|",
            "34|Destroy|4|2|0||0|",
            "35|Null|0|16|17||0|",
            "36|OpenEphemeral|4|0|16||0|",
            "37|IfNot|2|45|1||0|",
            "38|OpenRead|3|1|0|4|0|",
            "39|Rewind|3|45|0||0|",
            "40|Column|3|3|13||0|",
            "41|Ne|2|44|13|BINARY-8|84|",
            "42|Rowid|3|17|0||0|",
            "43|Insert|4|16|17||0|",
            "44|Next|3|40|0||1|",
            "45|OpenWrite|3|1|0|5|0|",
            "46|Rewind|4|57|0||0|",
            "47|Rowid|4|17|0||0|",
            "48|NotExists|3|56|17||0|",
            "49|Column|3|0|18||0|",
            "50|Column|3|1|19||0|",
            "51|Column|3|2|20||0|",
            "52|Integer|4|21|0||0|",
            "53|Column|3|4|22||0|",
            "54|MakeRecord|18|5|23|BBBDB|0|",
            "55|Insert|3|23|17||0|",
            "56|Next|4|47|0||0|",
            "57|DropTable|0|0|0|u|0|",
            "58|SetCookie|0|1|6||0|",
            "59|Halt|0|0|0||0|",
            "60|Transaction|0|1|5|0|1|",
            "61|String8|0|3|0|u|0|",
            "62|String8|0|4|0|trigger|0|",
            "63|Goto|0|1|0||0|",
        ],
    );
}

/// trunk C (`$S/bin/sqlite3`, the schema of [`TestHost`] created by five statements, `.mode list`):
/// `EXPLAIN CREATE UNIQUE INDEX u_z ON u(z DESC) WHERE z>0`.
#[test]
fn v6_create_unique_partial_index() {
    check(
        "EXPLAIN CREATE UNIQUE INDEX u_z ON u(z DESC) WHERE z>0",
        &[
            "0|Init|0|39|0||0|",
            "1|NoWriter|4|0|0||0|",
            "2|Noop|0|38|0||0|",
            "3|CreateBtree|0|1|2||0|",
            "4|OpenWrite|0|1|0|5|0|",
            "5|String8|0|3|0|index|0|",
            "6|String8|0|4|0|u_z|0|",
            "7|String8|0|5|0|u|0|",
            "8|SCopy|1|6|0||0|",
            "9|String8|0|7|0|CREATE UNIQUE INDEX u_z ON u(z DESC) WHERE z>0|0|",
            "10|NewRowid|0|2|0||0|",
            "11|MakeRecord|3|5|8|BBBDB|0|",
            "12|Insert|0|8|2||24|",
            "13|SorterOpen|3|0|1|k(2,-,)|0|",
            "14|OpenRead|1|4|0|3|0|",
            "15|Rewind|1|23|0||0|",
            "16|Column|1|2|10||0|",
            "17|Le|11|22|10|BINARY-8|81|",
            "18|Column|1|2|12||0|",
            "19|Rowid|1|13|0||0|",
            "20|MakeRecord|12|2|9||0|",
            "21|SorterInsert|3|9|0||0|",
            "22|Next|1|16|0||0|",
            "23|OpenWrite|2|1|0|k(2,-,)|17|",
            "24|SorterSort|3|32|0||0|",
            "25|Goto|0|28|0||0|",
            "26|SorterCompare|3|25|9|1|0|",
            "27|Halt|2067|2|0|u.z|2|",
            "28|SorterData|3|9|2||0|",
            "29|SeekEnd|2|0|0||0|",
            "30|IdxInsert|2|9|0||16|",
            "31|SorterNext|3|26|0||0|",
            "32|Close|1|0|0||0|",
            "33|Close|2|0|0||0|",
            "34|Close|3|0|0||0|",
            "35|SetCookie|0|1|6||0|",
            "36|ParseSchema|0|0|0|name='u_z' AND type='index'|0|",
            "37|Expire|0|1|0||0|",
            "38|Halt|0|0|0||0|",
            "39|Transaction|0|1|5|0|1|",
            "40|Integer|0|11|0||0|",
            "41|Goto|0|1|0||0|",
        ],
    );
}

/// C 3.54.1 (`$S/bin/sqlite3`, the schema of [`TestHost`] created by five statements, `.mode list`):
/// `EXPLAIN ANALYZE t`.
#[test]
fn v6_analyze_one_table() {
    check(
        "EXPLAIN ANALYZE t",
        &[
            "0|Init|0|81|0||0|",
            "1|ReadCookie|0|3|2||0|",
            "2|If|3|5|0||0|",
            "3|SetCookie|0|2|4||0|",
            "4|SetCookie|0|5|1||0|",
            "5|CreateBtree|0|2|1||0|",
            "6|OpenWrite|0|1|0|5|0|",
            "7|NewRowid|0|1|0||0|",
            "8|Blob|6|3|0|\u{6}|0|",
            "9|Insert|0|3|1||8|",
            "10|Close|0|0|0||0|",
            "11|Close|0|0|0||0|",
            "12|Null|0|4|5||0|",
            "13|Noop|4|0|4||0|",
            "14|OpenWrite|3|1|0|5|0|",
            "15|SeekRowid|3|17|1||0|",
            "16|Rowid|3|5|0||0|",
            "17|IsNull|5|25|0||0|",
            "18|String8|0|6|0|table|0|",
            "19|String8|0|7|0|sqlite_stat1|0|",
            "20|String8|0|8|0|sqlite_stat1|0|",
            "21|Copy|2|9|0||0|",
            "22|String8|0|10|0|CREATE TABLE sqlite_stat1(tbl,idx,stat)|0|",
            "23|MakeRecord|6|5|4|BBBDB|0|",
            "24|Insert|3|4|5||0|",
            "25|SetCookie|0|1|6||0|",
            "26|ParseSchema|0|0|0|tbl_name='sqlite_stat1' AND type!='trigger'|0|",
            "27|OpenWrite|0|2|0|3|16|",
            "28|OpenRead|5|2|0|4|0|",
            "29|String8|0|18|0|t|0|",
            "30|String8|0|19|0|t_cd|0|",
            "31|OpenRead|6|6|0|k(3,-NOCASE,,)|0|",
            "32|Integer|0|17|0||0|",
            "33|Integer|3|14|0||0|",
            "34|Integer|2|15|0||0|",
            "35|Count|6|16|0||0|",
            "36|Function|0|14|13|stat_init(4)|0|",
            "37|Rewind|6|52|0||0|",
            "38|Integer|0|14|0||0|",
            "39|Goto|0|48|0||0|",
            "40|Integer|0|14|0||0|",
            "41|Column|6|0|16||0|",
            "42|Ne|16|48|21|NOCASE-8|128|",
            "43|Integer|1|14|0||0|",
            "44|Column|6|1|16||0|",
            "45|Ne|16|49|22|BINARY-8|128|",
            "46|Integer|2|14|0||0|",
            "47|Goto|0|50|0||0|",
            "48|Column|6|0|21||0|",
            "49|Column|6|1|22||0|",
            "50|Function|1|13|16|stat_push(2)|0|",
            "51|Next|6|40|0||0|",
            "52|Function|0|13|20|stat_get(1)|0|",
            "53|MakeRecord|18|3|16|BBB|0|",
            "54|NewRowid|0|12|0||0|",
            "55|Insert|0|16|12||8|",
            "56|String8|0|19|0|t_b|0|",
            "57|OpenRead|6|3|0|k(2,,)|0|",
            "58|Integer|0|17|0||0|",
            "59|Integer|2|14|0||0|",
            "60|Integer|1|15|0||0|",
            "61|Count|6|16|0||0|",
            "62|Function|0|14|13|stat_init(4)|0|",
            "63|Rewind|6|78|0||0|",
            "64|Integer|0|14|0||0|",
            "65|Goto|0|71|0||0|",
            "66|Integer|0|14|0||0|",
            "67|Column|6|0|16||0|",
            "68|Ne|16|71|21|BINARY-8|128|",
            "69|Integer|1|14|0||0|",
            "70|Goto|0|72|0||0|",
            "71|Column|6|0|21||0|",
            "72|Function|1|13|16|stat_push(2)|0|",
            "73|Next|6|66|0||0|",
            "74|Function|0|13|20|stat_get(1)|0|",
            "75|MakeRecord|18|3|16|BBB|0|",
            "76|NewRowid|0|12|0||0|",
            "77|Insert|0|16|12||8|",
            "78|LoadAnalysis|0|0|0||0|",
            "79|Expire|0|0|0||0|",
            "80|Halt|0|0|0||0|",
            "81|Transaction|0|1|5|0|1|",
            "82|Goto|0|1|0||0|",
        ],
    );
}
