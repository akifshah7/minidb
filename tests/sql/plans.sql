-- EXPLAIN QUERY PLAN: how a query will be run.
create table t (id integer primary key, a int, b text, c);
create table u (id integer primary key, t_id int, x text);
create index t_a on t (a);
create index t_ab on t (a, b);
create unique index u_x on u (x);

explain query plan select * from t;
explain query plan select * from t where id = 5;
explain query plan select * from t where rowid = 5;
explain query plan select * from t where id > 5;
explain query plan select * from t where id < 5;
explain query plan select * from t where id > 5 and id < 9;
explain query plan select * from t where id between 5 and 9;
explain query plan select * from t where c = 5;
explain query plan select * from t where a = 5 and b = 'x';
explain query plan select * from t where a = 5 and b > 'x';
explain query plan select * from t where a = 5 and b > 'x' and b < 'z';
explain query plan select * from u where x = 'k';
explain query plan select * from u where x > 'k';
explain query plan select * from t where id = 5 and a = 5;
explain query plan select * from t order by id;
explain query plan select * from t order by id desc;
explain query plan select * from t order by c;
explain query plan select * from t where id > 5 order by c;
explain query plan select * from t where c > 5 order by id;
explain query plan select * from t where c > 5 order by id desc limit 3;
explain query plan select * from u order by x;
explain query plan select count(*) from t where c = 1;
explain query plan select c, count(*) from t group by c;
explain query plan select distinct c from t;
explain query plan select c, count(*) from t group by c order by 2;
explain query plan select 1;
explain query plan select 1 + 1 as two order by two;

-- Joins: the table that can be looked up is read second.
explain query plan select * from t join u on u.id = t.c;
explain query plan select * from u join t on u.id = t.c;
explain query plan select * from t join u on u.x = t.b;
explain query plan select * from t, u where t.id = u.t_id and u.x = 'k';
explain query plan select * from t left join u on u.id = t.c;
explain query plan select * from t left join u on u.x = t.b where t.id = 3;
explain query plan select * from t cross join u;
explain query plan select * from t x join t y on y.id = x.c join u on u.id = y.c;

-- Changes to data use the same lookups.
explain query plan update t set c = 1 where id = 5;
explain query plan delete from t where id > 5;
explain query plan delete from t where c = 5;

-- Nothing to show for these, and mistakes are still reported.
explain query plan insert into t values (1, 2, 3, 4);
explain query plan create table z (a);
explain query plan select * from nope;
explain query plan select nope from t;
select count(*) from t;

.eqp on
select * from t where id = 5;
select count(*) from u where x = 'k';
insert into t values (1, 2, 'b', 4);
.eqp off
select * from t where id = 1;
