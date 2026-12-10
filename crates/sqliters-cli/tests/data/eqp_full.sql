create table t(a,b); create index ti on t(b);
.eqp full
select a from t where b=?1;
select 1;
insert into t values(1,2);
select * from t where b=2 order by a;
.eqp on
select * from t where b=2;
.eqp off
select 5;
