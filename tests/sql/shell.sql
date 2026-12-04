.tables
create table t2(a int, b text);create table t1(x);
CREATE TABLE "My Table" (
  id INTEGER PRIMARY KEY, -- the key
  "full name" TEXT /* with a comment */
);
.tables
.schema
.schema t1
.sch t_
.tables t%
.foo
insert into t2 values (1, 'semi;colon'), (2, 'multi
line');
select * from t2;
-- a comment line; with a semicolon

/* block
   comment; */
select a,
       b
  from t2
 where a = 1;
.headers on
select a, b as "B!", a + 1, a+1, t2.b, 'lit', NULL, * from t2 where a = 1;
select  A  ,  b from t2 where 0;
select (a), +a, "zzz", a x from t2 where a = 2;
.header off
select 1; select 2; select * from nope; select 3;
select 4;
insert into "My Table" ("full name") values ('Ada L');
select * from [My Table];
.quit
select 'not reached';
