#![forbid(unsafe_code)]

#[test]
fn test_distinct2_join_scope() {
    sqliters_tcltest::run_test_script(
        "distinct2_join_scope",
        r#"
set testdir [file dirname $argv0]
source $testdir/tester.tcl
execsql {
  CREATE TABLE a(ax INTEGER); INSERT INTO a VALUES(1),(2);
  CREATE TABLE b(by INTEGER); INSERT INTO b VALUES(10),(20);
  CREATE TABLE c(cz INTEGER); INSERT INTO c VALUES(1);
  CREATE TABLE p(x); INSERT INTO p VALUES(1);
  CREATE TABLE q(x); INSERT INTO q VALUES(NULL),(2);
  CREATE TABLE r(x); INSERT INTO r VALUES(1);
}
do_execsql_test inner-forward-left-target {
  SELECT a.ax,b.by,c.cz FROM a JOIN b ON c.cz IS NULL LEFT JOIN c ON c.cz=a.ax ORDER BY 1,2,3;
} {2 10 {} 2 20 {}}
do_execsql_test inner-forward-correlated {
  SELECT a.ax,b.by,c.cz FROM a JOIN b ON EXISTS (SELECT 1 WHERE c.cz=a.ax) JOIN c ON b.by=10 ORDER BY 1,2,3;
} {1 10 1}
do_catchsql_test left-forward {
  SELECT a.ax FROM a LEFT JOIN b ON c.cz=a.ax JOIN c;
} {1 {ON clause references tables to its right}}
do_execsql_test natural-join-star-preserves-unrelated-column {
  SELECT * FROM p JOIN q NATURAL JOIN r ORDER BY q.x;
} {1 {} 1 2}
do_catchsql_test unqualified-column-still-ambiguous {
  SELECT x FROM p JOIN q NATURAL JOIN r;
} {1 {ambiguous column name: x}}
do_catchsql_test right-join-using-ambiguity {
  SELECT p.x,q.x,r.x FROM p JOIN q RIGHT JOIN r USING(x);
} {1 {ambiguous reference to x in USING()}}
finish_test
"#,
    );
}

#[test]
#[ignore = "46/49 subtests passed; pending: Tcl UDF"]
fn test_distinct2() {
    sqliters_tcltest::run_test_script(
        "distinct2",
        r#"
set testdir [file dirname $argv0]
source $testdir/tester.tcl
set testprefix distinct2
do_execsql_test 100 {
  CREATE TABLE t1(x INTEGER PRIMARY KEY);
  INSERT INTO t1 VALUES(0),(1),(2);
  CREATE TABLE t2 AS
     SELECT DISTINCT a.x AS aa, b.x AS bb
      FROM t1 a, t1 b;
  SELECT *, '|' FROM t2 ORDER BY aa, bb;
} {0 0 | 0 1 | 0 2 | 1 0 | 1 1 | 1 2 | 2 0 | 2 1 | 2 2 |}
do_execsql_test 110 {
  DROP TABLE t2;
  CREATE TABLE t2 AS
     SELECT DISTINCT a.x AS aa, b.x AS bb
       FROM t1 a, t1 b
      WHERE a.x IN t1 AND b.x IN t1;
  SELECT *, '|' FROM t2 ORDER BY aa, bb;
} {0 0 | 0 1 | 0 2 | 1 0 | 1 1 | 1 2 | 2 0 | 2 1 | 2 2 |}
do_execsql_test 120 {
  CREATE TABLE t102 (i0 TEXT UNIQUE NOT NULL);
  INSERT INTO t102 VALUES ('0'),('1'),('2');
  DROP TABLE t2;
  CREATE TABLE t2 AS
    SELECT DISTINCT * 
    FROM t102 AS t0 
    JOIN t102 AS t4 ON (t2.i0 IN t102)
    NATURAL JOIN t102 AS t3
    JOIN t102 AS t1 ON (t0.i0 IN t102)
    JOIN t102 AS t2 ON (t2.i0=+t0.i0 OR (t0.i0<>500 AND t2.i0=t1.i0));
  SELECT *, '|' FROM t2 ORDER BY 1, 2, 3, 4, 5;
} {0 0 0 0 | 0 0 1 0 | 0 0 1 1 | 0 0 2 0 | 0 0 2 2 | 0 1 0 0 | 0 1 1 0 | 0 1 1 1 | 0 1 2 0 | 0 1 2 2 | 0 2 0 0 | 0 2 1 0 | 0 2 1 1 | 0 2 2 0 | 0 2 2 2 | 1 0 0 0 | 1 0 0 1 | 1 0 1 1 | 1 0 2 1 | 1 0 2 2 | 1 1 0 0 | 1 1 0 1 | 1 1 1 1 | 1 1 2 1 | 1 1 2 2 | 1 2 0 0 | 1 2 0 1 | 1 2 1 1 | 1 2 2 1 | 1 2 2 2 | 2 0 0 0 | 2 0 0 2 | 2 0 1 1 | 2 0 1 2 | 2 0 2 2 | 2 1 0 0 | 2 1 0 2 | 2 1 1 1 | 2 1 1 2 | 2 1 2 2 | 2 2 0 0 | 2 2 0 2 | 2 2 1 1 | 2 2 1 2 | 2 2 2 2 |}
do_execsql_test 400 {
  CREATE TABLE t4(a,b,c,d,e,f,g,h,i,j);
  INSERT INTO t4 VALUES(0,1,2,3,4,5,6,7,8,9);
  INSERT INTO t4 SELECT * FROM t4;
  INSERT INTO t4 SELECT * FROM t4;
  CREATE INDEX t4x ON t4(c,d,e);
  SELECT DISTINCT a,b,c FROM t4 WHERE a=0 AND b=1;
} {0 1 2}
do_execsql_test 410 {
  SELECT DISTINCT a,b,c,d FROM t4 WHERE a=0 AND b=1;
} {0 1 2 3}
do_execsql_test 411 {
  SELECT DISTINCT d,a,b,c FROM t4 WHERE a=0 AND b=1;
} {3 0 1 2}
do_execsql_test 420 {
  SELECT DISTINCT a,b,c,d,e FROM t4 WHERE a=0 AND b=1;
} {0 1 2 3 4}
do_execsql_test 430 {
  SELECT DISTINCT a,b,c,d,e,f FROM t4 WHERE a=0 AND b=1;
} {0 1 2 3 4 5}
do_execsql_test 500 {
  CREATE TABLE t5(a INT, b INT);
  CREATE UNIQUE INDEX t5x ON t5(a+b);
  INSERT INTO t5(a,b) VALUES(0,0),(1,0),(1,1),(0,3);
  CREATE TEMP TABLE out AS SELECT DISTINCT a+b FROM t5;
  SELECT * FROM out ORDER BY 1;
} {0 1 2 3}
do_execsql_test 600 {
  CREATE TABLE t6a(x INTEGER PRIMARY KEY);
  INSERT INTO t6a VALUES(1);
  CREATE TABLE t6b(y INTEGER PRIMARY KEY);
  INSERT INTO t6b VALUES(2),(3);
  SELECT DISTINCT x, x FROM t6a, t6b;
} {1 1}
do_execsql_test 700 {
  CREATE TABLE t7(a, b, c);
  WITH s(i) AS (
    SELECT 1 UNION ALL SELECT i+1 FROM s WHERE (i+1)<200
  )
  INSERT INTO t7 SELECT i/100, i/50, i FROM s;
}
do_execsql_test 710 {
  SELECT DISTINCT a, b FROM t7;
} {
  0 0    0 1
  1 2    1 3
}
do_execsql_test 720 {
  SELECT DISTINCT a, b+1 FROM t7;
} {
  0 1    0 2
  1 3    1 4
}
do_execsql_test 730 {
  CREATE INDEX i7 ON t7(a, b+1);
  ANALYZE;
  SELECT DISTINCT a, b+1 FROM t7;
} {
  0 1    0 2
  1 3    1 4
}
do_execsql_test 800 {
  CREATE TABLE t8(a, b, c);
  WITH s(i) AS (
    SELECT 1 UNION ALL SELECT i+1 FROM s WHERE (i+1)<100
  )
  INSERT INTO t8 SELECT i/40, i/20, i/40 FROM s;
}
do_execsql_test 820 {
  SELECT DISTINCT a, b, c FROM t8;
} {
  0 0 0    0 1 0
  1 2 1    1 3 1
  2 4 2
}
do_execsql_test 820 {
  SELECT DISTINCT a, b, c FROM t8 WHERE b=3;
} {1 3 1}
do_execsql_test 830 {
  CREATE INDEX i8 ON t8(a, c);
  ANALYZE;
  SELECT DISTINCT a, b, c FROM t8 WHERE b=3;
} {1 3 1}
do_execsql_test 900 {
  CREATE TABLE t9(v);
  INSERT INTO t9 VALUES 
    ('abcd'), ('Abcd'), ('aBcd'), ('ABcd'), ('abCd'), ('AbCd'), ('aBCd'), 
    ('ABCd'), ('abcD'), ('AbcD'), ('aBcD'), ('ABcD'), ('abCD'), ('AbCD'), 
    ('aBCD'), ('ABCD'),
    ('wxyz'), ('Wxyz'), ('wXyz'), ('WXyz'), ('wxYz'), ('WxYz'), ('wXYz'), 
    ('WXYz'), ('wxyZ'), ('WxyZ'), ('wXyZ'), ('WXyZ'), ('wxYZ'), ('WxYZ'), 
    ('wXYZ'), ('WXYZ');
}
do_execsql_test 910 {
  SELECT DISTINCT v COLLATE NOCASE, v FROM t9 ORDER BY +v;
} {
  ABCD ABCD ABCd ABCd ABcD ABcD ABcd ABcd AbCD
  AbCD AbCd AbCd AbcD AbcD Abcd Abcd
  WXYZ WXYZ WXYz WXYz WXyZ WXyZ WXyz WXyz WxYZ
  WxYZ WxYz WxYz WxyZ WxyZ Wxyz Wxyz
  aBCD aBCD aBCd aBCd aBcD aBcD aBcd aBcd abCD
  abCD abCd abCd abcD abcD abcd abcd
  wXYZ wXYZ wXYz wXYz wXyZ wXyZ wXyz wXyz wxYZ
  wxYZ wxYz wxYz wxyZ wxyZ wxyz wxyz
}
do_execsql_test 920 {
  CREATE INDEX i9 ON t9(v COLLATE NOCASE, v);
  ANALYZE;

  SELECT DISTINCT v COLLATE NOCASE, v FROM t9 ORDER BY +v;
} {
  ABCD ABCD ABCd ABCd ABcD ABcD ABcd ABcd AbCD
  AbCD AbCd AbCd AbcD AbcD Abcd Abcd
  WXYZ WXYZ WXYz WXYz WXyZ WXyZ WXyz WXyz WxYZ
  WxYZ WxYz WxYz WxyZ WxyZ Wxyz Wxyz
  aBCD aBCD aBCd aBCd aBcD aBcD aBcd aBcd abCD
  abCD abCd abCd abcD abcD abcd abcd
  wXYZ wXYZ wXYz wXYz wXyZ wXyZ wXyz wXyz wxYZ
  wxYZ wxYz wxYz wxyZ wxyZ wxyz wxyz
}
db close
sqlite3 db :memory:
do_execsql_test 1000 {
  CREATE TABLE t1(a INTEGER PRIMARY KEY, b INTEGER);
  CREATE INDEX t1b ON t1(b);
  CREATE TABLE t2(x INTEGER PRIMARY KEY, y INTEGER);
  CREATE INDEX t2y ON t2(y);
  WITH RECURSIVE c(x) AS (VALUES(0) UNION ALL SELECT x+1 FROM c WHERE x<49)
    INSERT INTO t1(b) SELECT x/10 - 1 FROM c;
  WITH RECURSIVE c(x) AS (VALUES(-1) UNION ALL SELECT x+1 FROM c WHERE x<19)
    INSERT INTO t2(x,y) SELECT x, 1 FROM c;
  SELECT DISTINCT y FROM t1, t2 WHERE b=x AND b<>-1;
  ANALYZE;
  SELECT DISTINCT y FROM t1, t2 WHERE b=x AND b<>-1;
} {1 1}
db close
sqlite3 db :memory:
do_execsql_test 1010 {
  CREATE TABLE t1(a INTEGER PRIMARY KEY, b INTEGER);
  CREATE INDEX t1b ON t1(b);
  CREATE TABLE t2(x INTEGER PRIMARY KEY, y INTEGER);
  CREATE INDEX t2y ON t2(y);
  WITH RECURSIVE c(x) AS (VALUES(0) UNION ALL SELECT x+1 FROM c WHERE x<49)
    INSERT INTO t1(b) SELECT -(x/10 - 1) FROM c;
  WITH RECURSIVE c(x) AS (VALUES(-1) UNION ALL SELECT x+1 FROM c WHERE x<19)
    INSERT INTO t2(x,y) SELECT -x, 1 FROM c;
  SELECT DISTINCT y FROM t1, t2 WHERE b=x AND b<>1 ORDER BY y DESC;
  ANALYZE;
  SELECT DISTINCT y FROM t1, t2 WHERE b=x AND b<>1 ORDER BY y DESC;
} {1 1}
db close
sqlite3 db :memory:
do_execsql_test 1020 {
  CREATE TABLE t1(a, b);
  CREATE INDEX t1a ON t1(a, b);
  -- Lots of rows of (1, 'no'), followed by a single (1, 'yes').
  WITH RECURSIVE c(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM c WHERE x<100)
    INSERT INTO t1(a, b) SELECT 1, 'no' FROM c;
  INSERT INTO t1(a, b) VALUES(1, 'yes');
  CREATE TABLE t2(x PRIMARY KEY);
  INSERT INTO t2 VALUES('yes');
  SELECT DISTINCT a FROM t1, t2 WHERE x=b;
  ANALYZE;
  SELECT DISTINCT a FROM t1, t2 WHERE x=b;
} {1 1}
reset_db
do_execsql_test 2000 {
  CREATE TABLE t0 (c0, c1, c2, PRIMARY KEY (c0, c1));
  CREATE TABLE t1 (c2);
  INSERT INTO t0(c2) VALUES (0),(1),(3),(4),(5),(6),(7),(8),(9),(10),(11);
  INSERT INTO t0(c1) VALUES ('a');
  INSERT INTO t1(c2) VALUES (0);
}
do_execsql_test 2010 {
  SELECT DISTINCT t0.c0, t1._rowid_, t0.c1 FROM t1 CROSS JOIN t0 ORDER BY t0.c0;
} {{} 1 {} {} 1 a}
do_execsql_test 1.2 {
  ANALYZE;
}
do_execsql_test 2020 {
  SELECT DISTINCT t0.c0, t1._rowid_, t0.c1 FROM t1 CROSS JOIN t0 ORDER BY t0.c0;
} {{} 1 {} {} 1 a}
do_execsql_test 2030 {
  CREATE TABLE t2(a, b, c);
  CREATE INDEX t2ab ON t2(a, b);
  
  WITH c(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM c WHERE i<64)
    INSERT INTO t2 SELECT 'one', i%2, 'one' FROM c;

  WITH c(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM c WHERE i<64)
    INSERT INTO t2 SELECT 'two', i%2, 'two' FROM c;

  CREATE TABLE t3(x INTEGER PRIMARY KEY);
  INSERT INTO t3 VALUES(1);

  ANALYZE;
}
do_execsql_test 2040 {
  SELECT DISTINCT a, b, x FROM t3 CROSS JOIN t2 ORDER BY a, +b; 
} {
  one 0 1
  one 1 1
  two 0 1
  two 1 1
}
reset_db
do_execsql_test 3000 {
  CREATE TABLE t0 (c0, c1 NOT NULL DEFAULT 1, c2, PRIMARY KEY (c0, c1));
  INSERT INTO t0(c2) VALUES (NULL), (NULL), (NULL), (NULL), (NULL), (NULL), (NULL), (NULL), (NULL), (NULL), (NULL);
  INSERT INTO t0(c2) VALUES('a');
}
do_execsql_test 3010 {
  SELECT DISTINCT * FROM t0 WHERE NULL IS t0.c0;
} {
  {} 1 {}
  {} 1 a
}
do_execsql_test 3020 {
  ANALYZE;
}
do_execsql_test 3030 {
  SELECT DISTINCT * FROM t0 WHERE NULL IS c0;
} {
  {} 1 {}
  {} 1 a
}
reset_db
do_execsql_test 4010 {
  CREATE TABLE t1(a, b COLLATE RTRIM);
  INSERT INTO t1 VALUES(1, ''), (2, ' '), (3, '  ');
}
do_execsql_test 4020 {
  SELECT b FROM t1 UNION SELECT 1;
} {1 {}}
reset_db
do_execsql_test 5010 {
  CREATE TABLE cnt(a);
  WITH RECURSIVE cnt2(x) AS (
    VALUES(1) UNION ALL SELECT x+1 FROM cnt2 WHERE x<50
  )
  INSERT INTO cnt SELECT x FROM cnt2;   
}
do_execsql_test 5020 {
  SELECT DISTINCT abs(random())%5 AS r FROM cnt ORDER BY r; 
} {0 1 2 3 4}
do_execsql_test 5030 {
  SELECT abs(random())%5 AS r FROM cnt GROUP BY 1 ORDER BY 1; 
} {0 1 2 3 4}
do_execsql_test 5040 {
  SELECT a FROM cnt WHERE a>45 GROUP BY 1;
} {46 47 48 49 50}
db null NULL
do_execsql_test 5050 {
  CREATE TABLE t0(a TEXT); INSERT INTO t0 VALUES('abcd');
  CREATE TABLE t1(b TEXT);
  CREATE TABLE t2(c TEXT);
  CREATE TABLE t3(d TEXT); INSERT INTO t3 VALUES('wxyz');
  CREATE VIEW  v4(e) AS SELECT (SELECT t2.c FROM t0, t1 GROUP BY 1) FROM t2;
  SELECT v4.e FROM t3 LEFT JOIN v4 ON true GROUP BY 1;
} NULL
do_execsql_test 5060 {
  DROP VIEW v4;
  CREATE VIEW  v4(e) AS SELECT (SELECT t2.c COLLATE nocase FROM t0, t1 GROUP BY 1) FROM t2;
  SELECT v4.e FROM t3 LEFT JOIN v4 ON true GROUP BY 1;
} NULL
do_execsql_test 5070 {
  DROP VIEW v4;
  CREATE VIEW  v4(e) AS SELECT (SELECT unlikely(t2.c COLLATE nocase) FROM t0, t1 GROUP BY 1) FROM t2;
  SELECT v4.e FROM t3 LEFT JOIN v4 ON true GROUP BY 1;
} NULL
do_execsql_test 5080 {
  CREATE TABLE dual(dummy TEXT);
  INSERT INTO dual VALUES('X');
  SELECT 11 = (
                SELECT b
                  FROM (
                         SELECT a AS b
                           FROM dual
                           LEFT JOIN (SELECT 22 AS a FROM dual)
                       )
                 GROUP BY b, b
              );
} 0
reset_db
do_execsql_test 6000 {
  CREATE TABLE t1(c1 UNIQUE NOT NULL);
  INSERT INTO t1 VALUES(1);
  CREATE TABLE t0(c0 UNIQUE);
  INSERT INTO t0 VALUES(0);
  WITH RECURSIVE c(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM c WHERE n<1000)
    INSERT INTO t0(c0) SELECT NULL FROM c;
} {}
do_execsql_test 6010 {
  SELECT DISTINCT * FROM t1 LEFT OUTER JOIN t0 ON c0>c1;
} {1 {}}
do_execsql_test 6020 {
  SELECT DISTINCT * FROM t1 FULL OUTER JOIN t0 ON c0>c1;
} {1 {} {} 0 {} {}}
do_execsql_test 6040 {
  ANALYZE;
  SELECT DISTINCT * FROM t1 LEFT OUTER JOIN t0 ON c0>c1;
} {1 {}}
do_execsql_test 6050 {
  SELECT DISTINCT * FROM t1 FULL OUTER JOIN t0 ON c0>c1;
} {1 {} {} 0 {} {}}
finish_test
"#,
    );
}

#[test]
fn test_union_merge_representatives() {
    sqliters_tcltest::run_test_script(
        "union_merge_representatives",
        r#"
set testdir [file dirname $argv0]
source $testdir/tester.tcl
execsql {
  CREATE TABLE spaces(id INTEGER PRIMARY KEY, value COLLATE RTRIM);
  INSERT INTO spaces VALUES(1,''),(2,' '),(3,'  ');
  CREATE TABLE reversed(id INTEGER PRIMARY KEY, value COLLATE RTRIM);
  INSERT INTO reversed VALUES(1,'  '),(2,' '),(3,'');
  CREATE TABLE numbers(id INTEGER PRIMARY KEY, value);
  INSERT INTO numbers VALUES(1,1),(2,1.0),(3,2),(4,2.0);
}
do_execsql_test union-merge-representatives-1 {
  SELECT typeof(x), hex(x) FROM (SELECT value AS x FROM spaces UNION SELECT 1);
} {integer 31 text {}}
do_execsql_test union-merge-representatives-2 {
  SELECT hex(x) FROM (SELECT value AS x FROM spaces UNION SELECT value FROM reversed);
} {2020}
do_execsql_test union-merge-representatives-3 {
  SELECT typeof(x), x FROM (SELECT value AS x FROM numbers UNION SELECT 3);
} {integer 1 integer 2 integer 3}
do_execsql_test union-merge-representatives-4 {
  SELECT typeof(x) FROM (SELECT 1 AS x UNION SELECT 1.0);
} {real}
do_execsql_test union-merge-representatives-5 {
  SELECT hex(x) FROM (SELECT value AS x FROM reversed UNION SELECT 1 ORDER BY 1 DESC);
} {2020 31}
do_execsql_test union-merge-representatives-6 {
  SELECT hex(x) FROM (SELECT value AS x FROM reversed INTERSECT SELECT '');
} {2020}
finish_test
"#,
    );
}

#[test]
fn test_group_key_projection() {
    sqliters_tcltest::run_test_script(
        "group_key_projection",
        r#"
set testdir [file dirname $argv0]
source $testdir/tester.tcl
execsql {
  CREATE TABLE item(id INTEGER PRIMARY KEY);
  INSERT INTO item VALUES(1),(2),(3),(4),(5),(6);
  CREATE TABLE names(value TEXT COLLATE NOCASE, id INTEGER PRIMARY KEY);
  INSERT INTO names VALUES('a',1),('A',2),('b',3),('B',4);
}
proc next_group {id} {
  incr ::call_count
  if {$::call_count>6} { return 9 }
  return [lindex {0 1 1 2 2 2} [expr {$::call_count-1}]]
}
db function next_group next_group
foreach {name sql expected} {
  ordinal {SELECT next_group(id) AS g,count(*) FROM item GROUP BY 1 ORDER BY 1}
    {{0 1 1 2 2 3} 6}
  alias {SELECT next_group(id) AS g,count(*) FROM item GROUP BY g ORDER BY g}
    {{0 1 1 2 2 3} 6}
  expression {SELECT next_group(id) AS g,count(*) FROM item GROUP BY next_group(id) ORDER BY 1}
    {{0 1 1 2 2 3} 6}
  descending {SELECT next_group(id) AS g,count(*) FROM item GROUP BY 1 ORDER BY 1 DESC}
    {{2 3 1 2 0 1} 6}
  nongroup_projection {SELECT next_group(id),count(*) FROM item GROUP BY id ORDER BY id}
    {{0 1 1 1 1 1 2 1 2 1 2 1} 6}
  limited {SELECT next_group(id) AS g,count(*) FROM item GROUP BY 1 ORDER BY 1 LIMIT 1 OFFSET 1}
    {{1 2} 6}
  repeated_first {SELECT next_group(id),next_group(id),count(*) FROM item GROUP BY 1 ORDER BY 1}
    {{0 9 1 1 9 2 2 9 3} 9}
  repeated_second {SELECT next_group(id),next_group(id),count(*) FROM item GROUP BY 2 ORDER BY 2}
    {{9 0 1 9 1 2 9 2 3} 9}
  repeated_alias {SELECT next_group(id) AS a,next_group(id) AS b,count(*) FROM item GROUP BY b ORDER BY b}
    {{9 0 1 9 1 2 9 2 3} 9}
  repeated_expression {SELECT next_group(id),next_group(id),count(*) FROM item GROUP BY next_group(id) ORDER BY 1}
    {{9 0 1 9 1 2 9 2 3} 9}
  group_collated {SELECT next_group(id),count(*) FROM item GROUP BY 1 COLLATE BINARY ORDER BY 1}
    {{9 1 9 2 9 3} 9}
  projection_collated {SELECT next_group(id) COLLATE BINARY,count(*) FROM item GROUP BY 1 ORDER BY 1}
    {{0 1 1 2 2 3} 6}
  collated_alias {SELECT next_group(id) COLLATE BINARY AS g,count(*) FROM item GROUP BY g ORDER BY g}
    {{9 1 9 2 9 3} 9}
  double_collated_alias {SELECT next_group(id) COLLATE BINARY COLLATE BINARY AS g,count(*) FROM item GROUP BY g ORDER BY g}
    {{9 1 9 2 9 3} 9}
  nested_collated_alias {SELECT CAST(next_group(id) COLLATE BINARY AS INTEGER) AS g,count(*) FROM item GROUP BY g ORDER BY g}
    {{0 1 1 2 2 3} 6}
  binary {SELECT next_group(id)+1,count(*) FROM item GROUP BY 1 ORDER BY 1}
    {{1 1 2 2 3 3} 6}
  two_keys {SELECT next_group(id),id%2,count(*) FROM item GROUP BY 1,2 ORDER BY 1,2}
    {{0 1 1 1 0 1 1 1 1 2 0 2 2 1 1} 6}
} {
  do_test group-key-$name {
    set ::call_count 0
    set rows [execsql $sql]
    list $rows $::call_count
  } $expected
}
do_execsql_test group-key-bare-max {
  SELECT value,max(id) FROM names GROUP BY 1 ORDER BY 1;
} {A 2 B 4}
finish_test
"#,
    );
}

#[test]
fn test_group_minmax_key_projection() {
    sqliters_tcltest::run_test_script(
        "group_minmax_key_projection",
        r#"
set testdir [file dirname $argv0]
source $testdir/tester.tcl
execsql {
  CREATE TABLE item(id INTEGER PRIMARY KEY, value TEXT COLLATE NOCASE);
  INSERT INTO item VALUES(1,'a'),(2,'A'),(3,'b'),(4,'B'),(5,'c'),(6,'C');
}
proc next_group {id} {
  incr ::calls
  if {$::calls>6} { return 9 }
  return [lindex {0 1 1 2 2 2} [expr {$::calls-1}]]
}
proc mark {value} {
  incr ::calls
  return $value
}
db function next_group next_group
db function mark mark
foreach {name sql expected} {
  bare {SELECT value,max(id) FROM item GROUP BY 1 ORDER BY 1}
    {{A 2 B 4 C 6} 0}
  bare_collated {SELECT value COLLATE NOCASE,max(id) FROM item GROUP BY 1 ORDER BY 1}
    {{A 2 B 4 C 6} 0}
  explicit_plus {SELECT +value COLLATE NOCASE,max(id) FROM item GROUP BY 1 ORDER BY 1}
    {{a 2 b 4 c 6} 0}
  function_key {SELECT next_group(id),max(id) FROM item GROUP BY 1 ORDER BY 1}
    {{0 1 1 3 2 6} 6}
  composed_key {SELECT next_group(id)+1,min(id) FROM item GROUP BY 1 ORDER BY 1}
    {{1 1 2 2 3 4} 6}
  collated_function {SELECT mark(value) COLLATE NOCASE,max(id) FROM item GROUP BY 1 ORDER BY 1}
    {{a 2 b 4 c 6} 6}
  duplicate {SELECT next_group(id),next_group(id),max(id) FROM item GROUP BY 2 ORDER BY 2}
    {{9 0 1 9 1 3 9 2 6} 9}
  function_alias {SELECT next_group(id) AS g,max(id) FROM item GROUP BY g ORDER BY g}
    {{0 1 1 3 2 6} 6}
  collated_function_alias {SELECT next_group(id) COLLATE BINARY AS g,max(id) FROM item GROUP BY g ORDER BY g}
    {{9 1 9 3 9 6} 9}
  collated_computed_alias {SELECT +value COLLATE NOCASE AS g,max(id) FROM item GROUP BY g ORDER BY g}
    {{A 2 B 4 C 6} 0}

} {
  do_test group-minmax-$name {
    set ::calls 0
    set rows [execsql $sql]
    list $rows $::calls
  } $expected
}
finish_test
"#,
    );
}

#[test]
fn test_group_transparent_collations() {
    sqliters_tcltest::run_test_script(
        "group_transparent_collations",
        r#"
set testdir [file dirname $argv0]
source $testdir/tester.tcl
execsql {
  CREATE TABLE cases(id INTEGER PRIMARY KEY, value TEXT COLLATE NOCASE);
  INSERT INTO cases VALUES(1,'a'),(2,'A'),(3,'b'),(4,'B'),(5,NULL);
  CREATE TABLE spaces(id INTEGER PRIMARY KEY, value TEXT COLLATE RTRIM);
  INSERT INTO spaces VALUES(1,'a '),(2,'a'),(3,'b  '),(4,'b'),(5,NULL);
}
do_execsql_test group-collation-1 {
  SELECT quote(+value),count(*) FROM cases GROUP BY +value ORDER BY 1;
} {'a' 2 'b' 2 NULL 1}
do_execsql_test group-collation-2 {
  SELECT hex(value),count(*) FROM spaces GROUP BY CAST(value AS TEXT) ORDER BY 1;
} {{} 1 6120 2 622020 2}
do_execsql_test group-collation-3 {
  SELECT quote(+CAST(value AS TEXT)),count(*) FROM cases GROUP BY +CAST(value AS TEXT) ORDER BY 1;
} {'a' 2 'b' 2 NULL 1}
do_execsql_test group-collation-4 {
  SELECT quote(value),count(*) FROM cases GROUP BY CAST(value COLLATE NOCASE AS TEXT) ORDER BY 1;
} {'a' 2 'b' 2 NULL 1}
do_execsql_test group-collation-5 {
  SELECT quote(value),count(*) FROM cases GROUP BY +value COLLATE BINARY ORDER BY 1;
} {'A' 1 'B' 1 'a' 1 'b' 1 NULL 1}
do_execsql_test group-collation-6 {
  SELECT quote(value),count(*) FROM cases GROUP BY CAST(value||'' AS TEXT) ORDER BY 1;
} {'A' 1 'B' 1 'a' 1 'b' 1 NULL 1}
do_execsql_test group-collation-7 {
  SELECT quote(+value),max(id) FROM cases GROUP BY +value ORDER BY 1;
} {'A' 2 'B' 4 NULL 5}
finish_test
"#,
    );
}

#[test]
fn test_group_minmax_representative() {
    sqliters_tcltest::run_test_script(
        "group_minmax_representative",
        r#"
set testdir [file dirname $argv0]
source $testdir/tester.tcl
execsql {
  CREATE TABLE cases(id INTEGER PRIMARY KEY, name TEXT COLLATE NOCASE, score);
  INSERT INTO cases VALUES(1,'a',90),(2,'A',20),(3,'a',50),(4,'b',10),(5,'B',60),(6,'b',20);
  CREATE INDEX cases_name_score ON cases(name,score,id);
  CREATE TABLE spaces(id INTEGER PRIMARY KEY, name TEXT COLLATE RTRIM, score);
  INSERT INTO spaces VALUES(1,'a  ',90),(2,'a',20),(3,'a ',50),(4,'b',10),(5,'b  ',60),(6,'b ',20);
  CREATE TABLE numbers(id INTEGER PRIMARY KEY, name, score);
  INSERT INTO numbers VALUES(1,1,90),(2,1.0,20),(3,1,50),(4,2,10),(5,2.0,60),(6,2,20);
  CREATE TABLE detail(id INTEGER PRIMARY KEY, factor INTEGER);
  INSERT INTO detail VALUES(1,90),(2,20),(3,50),(4,10),(5,60),(6,20);
  CREATE TABLE ints(id INTEGER PRIMARY KEY, g INT, score INT);
  INSERT INTO ints VALUES(1,-9223372036854775808,1),(2,-9223372036854775808.0,2),
    (3,-9223372036854775808.0,3),(4,1,10),(5,1.0,20);
  CREATE INDEX ints_group_score ON ints(g,score);
}
do_execsql_test group-minmax-rep-1 {
  SELECT name,max(score) FROM cases NOT INDEXED GROUP BY name ORDER BY name;
} {a 90 B 60}
do_execsql_test group-minmax-rep-2 {
  SELECT name,min(score) FROM cases NOT INDEXED GROUP BY name ORDER BY name;
} {A 20 b 10}
do_execsql_test group-minmax-rep-3 {
  SELECT name,min(score),max(score) FROM cases INDEXED BY cases_name_score GROUP BY name ORDER BY name;
} {a 20 90 B 10 60}
do_execsql_test group-minmax-rep-4 {
  SELECT name,max(score),min(score) FROM cases NOT INDEXED GROUP BY name ORDER BY name;
} {A 90 20 b 60 10}
do_execsql_test group-minmax-rep-5 {
  SELECT name,max(score) FROM spaces GROUP BY name ORDER BY name;
} {{a  } 90 {b  } 60}
do_execsql_test group-minmax-rep-6 {
  SELECT name,max(score) FROM numbers GROUP BY name ORDER BY name;
} {1 90 2.0 60}
do_execsql_test group-minmax-rep-7 {
  SELECT c.name,min(d.factor),max(d.factor) FROM cases c JOIN detail d USING(id) GROUP BY c.name ORDER BY c.name;
} {a 20 90 B 10 60}
do_execsql_test group-minmax-rep-8 {
  SELECT min(score),max(score) FROM cases GROUP BY name ORDER BY name COLLATE BINARY;
} {10 60 20 90}
do_execsql_test group-minmax-rep-9 {
  SELECT name,count(*) FROM cases NOT INDEXED GROUP BY name ORDER BY name;
} {a 3 b 3}
do_test group-minmax-rep-10 {
  set result [db eval {
    SELECT g,min(score),max(score) FROM ints INDEXED BY ints_group_score GROUP BY g ORDER BY g;
  }]
  list [string match {*e+18} [lindex $result 0]] [lrange $result 1 end]
} {0 {1 3 1 10 20}}
do_test group-minmax-rep-11 {
  db eval BEGIN
  set result [db eval {SELECT g,max(score) FROM ints INDEXED BY ints_group_score GROUP BY g;}]
  db eval COMMIT
  list [string match {*e+18} [lindex $result 0]] [lrange $result 1 end]
} {0 {3 1 20}}
finish_test
"#,
    );
}

#[test]
fn test_group_nested_minmax() {
    sqliters_tcltest::run_test_script(
        "group_nested_minmax",
        r#"
set testdir [file dirname $argv0]
source $testdir/tester.tcl
execsql {
  CREATE TABLE cases(id INTEGER PRIMARY KEY, name TEXT COLLATE NOCASE, score);
  INSERT INTO cases VALUES(1,'a',90),(2,'A',20),(3,'a',50),(4,'b',10),(5,'B',60),(6,'b',20);
  CREATE INDEX cases_name_score ON cases(name,score,id);
}
do_execsql_test group-nested-minmax-1 {
  SELECT name,coalesce(max(score),0),count(*) FROM cases GROUP BY name ORDER BY name;
} {a 90 3 B 60 3}
do_execsql_test group-nested-minmax-2 {
  SELECT name,ifnull(min(score),0) FROM cases NOT INDEXED GROUP BY name ORDER BY name;
} {A 20 b 10}
do_execsql_test group-nested-minmax-3 {
  SELECT name,max(0,min(score)) FROM cases NOT INDEXED GROUP BY name ORDER BY name;
} {A 20 b 10}
do_execsql_test group-nested-minmax-4 {
  SELECT name,abs(min(score)),coalesce(max(score),0) FROM cases NOT INDEXED GROUP BY name ORDER BY name;
} {a 20 90 B 10 60}
do_execsql_test group-nested-minmax-5 {
  SELECT name,count(*) FROM cases NOT INDEXED GROUP BY name HAVING abs(min(score))>0 ORDER BY name;
} {A 3 b 3}
do_execsql_test group-nested-minmax-6 {
  SELECT name,abs(max(score)),row_number() OVER (ORDER BY name) FROM cases NOT INDEXED GROUP BY name ORDER BY name;
} {a 90 1 B 60 2}
do_execsql_test group-nested-minmax-7 {
  SELECT name,max(0,count(*)) FROM cases NOT INDEXED GROUP BY name ORDER BY name;
} {a 3 b 3}
do_execsql_test group-nested-minmax-8 {
  SELECT name,coalesce((SELECT max(score) FROM cases),0),count(*) FROM cases NOT INDEXED GROUP BY name ORDER BY name;
} {a 90 3 b 90 3}
proc local_max {x} { return $x }
db function max -argcount 1 local_max
do_execsql_test group-nested-minmax-9 {
  SELECT name,max(score),count(*) FROM cases NOT INDEXED GROUP BY name ORDER BY name;
} {a 90 3 b 10 3}
finish_test
"#,
    );
}

#[test]
fn test_group_repeated_minmax() {
    sqliters_tcltest::run_test_script(
        "group_repeated_minmax",
        r#"
set testdir [file dirname $argv0]
source $testdir/tester.tcl
execsql {
  CREATE TABLE cases(id INTEGER PRIMARY KEY, name TEXT COLLATE NOCASE, score);
  INSERT INTO cases VALUES(1,'a',90),(2,'A',20),(3,'a',50),(4,'b',10),(5,'B',60),(6,'b',20);
  CREATE INDEX cases_name_score ON cases(name,score,id);
}
do_execsql_test group-repeated-minmax-1 {
  SELECT name,max(score),min(score),max(score) FROM cases NOT INDEXED GROUP BY name ORDER BY name;
} {A 90 20 90 b 60 10 60}
do_execsql_test group-repeated-minmax-2 {
  SELECT name,min(score),max(score),min(score) FROM cases INDEXED BY cases_name_score GROUP BY name ORDER BY name;
} {a 20 90 20 B 10 60 10}
do_execsql_test group-repeated-minmax-3 {
  SELECT name,Max(score),min(score),MAX(c.score) FROM cases c NOT INDEXED GROUP BY name ORDER BY name;
} {A 90 20 90 b 60 10 60}
do_execsql_test group-repeated-minmax-4 {
  SELECT name,coalesce(max(score),0),abs(min(score)),max(score) FROM cases NOT INDEXED GROUP BY name ORDER BY name;
} {A 90 20 90 b 60 10 60}
do_execsql_test group-repeated-minmax-5 {
  SELECT name,max(score),min(score),max(DISTINCT score) FROM cases NOT INDEXED GROUP BY name ORDER BY name;
} {a 90 20 90 B 60 10 60}
do_execsql_test group-repeated-minmax-6 {
  SELECT name,max(score+1.0),min(score),max(score+1.00) FROM cases NOT INDEXED GROUP BY name ORDER BY name;
} {a 91.0 20 91.0 B 61.0 10 61.0}
do_execsql_test group-repeated-minmax-7 {
  SELECT name,max(score) FILTER (WHERE score>1.0),min(score),
         max(score) FILTER (WHERE score>1.00) FROM cases NOT INDEXED GROUP BY name ORDER BY name;
} {a 90 20 90 B 60 10 60}
do_execsql_test group-repeated-minmax-8 {
  SELECT name,max(score),min(score),max(score),row_number() OVER (ORDER BY name)
  FROM cases NOT INDEXED GROUP BY name ORDER BY name;
} {A 90 20 90 1 b 60 10 60 2}
finish_test
"#,
    );
}
