-- Indexes: the answers must be the same with and without them.
create table t (id integer primary key, a int, b text, c real, d);
insert into t values (1, 10, 'x', 1.5, 1), (2, 10, 'y', null, '1'), (3, 20, 'x', 3.0, 2.0), (4, null, 'z', 4.5, 'q'),
  (5, 40, 'y', 7.0, null), (6, 20, 'X', 0.5, 10), (7, 5, '', -1.0, '10'), (8, 40, '10', 2.5, 3), (9, 30, null, 2.5, x'41');
create index t_a on t (a);
create index t_b on t (b);
create index t_ac on t (a, c);
create index t_d on t (d);
.indexes
.indexes t
.indexes nope
.schema t

select id from t where a = 10;
select id from t where a = 20 order by id desc;
select id from t where a = 10 and c = 1.5;
select id from t where a = '10';
select id from t where a = 10.0;
select id from t where a = 10.5;
select id from t where a is null;
select id from t where a = null;
select id from t where a in (10, 40) order by id;
select id from t where a in (40, 10, 40, null, 'x') order by id;
select id from t where a in () order by id;
select id from t where a > 10 order by id;
select id from t where a >= 10 and a < 40 order by id;
select id from t where a between 10 and 20 order by id;
select id from t where a > 10.5 and a <= '30' order by id;
select id from t where a < 'x' order by id;
select id from t where a > 'x' order by id;
select id from t where a > null order by id;
select id from t where a = 20 and c > 1 order by id;
select id from t where a = 40 and c between 2 and 3;
select id from t where 10 = a order by id;
select id from t where 20 < a order by id;
select id from t where a + 0 = 10 order by id;
select id from t where a = 10 or a = 40 order by id;
select id from t where not a = 10 order by id;
select id from t where a <> 10 order by id;
select id from t where b = 'x' order by id;
select id from t where b = 'X';
select id from t where b = 10;
select id from t where b > 'x' order by id;
select id from t where b >= '' and b < 'y' order by id;
select id from t where b like 'x' order by id;
select id from t where b is null;
select id from t where b is not null order by id;
select id from t where d = 1 order by id;
select id from t where d = '1' order by id;
select id from t where d = 2;
select id from t where d = 10 order by id;
select id from t where d > 2 order by id;
select id from t where d > '1' order by id;
select id from t where d >= x'41';
select id from t where d in (1, '10', 2.0) order by id;
select id from t where d between 1 and 3 order by id;

-- Rows by id.
select b from t where id = 3;
select b from t where id = '3';
select b from t where id = 3.0;
select b from t where id = 3.5;
select b from t where id = 'x';
select b from t where id is null;
select b from t where rowid = 4;
select id from t where id in (9, 2, 2, 100, null, 'x', 1.0) order by id;
select id from t where id > 6;
select id from t where id >= 6.5;
select id from t where id > 6.5;
select id from t where id < 2.5;
select id from t where id <= '2';
select id from t where id < 'x' and id > 7;
select id from t where id > 'x';
select id from t where id between 3 and 5;
select id from t where id > 3 and id < 5 and id >= 4 and id <= 4;
select id from t where id > 9223372036854775807;
select id from t where id >= -9223372036854775808 and id <= 2;
select id from t where id > 1e30;
select id from t where id < 1e30 and id > 8;
select id from t where id > 7 order by id desc;
select id from t where id = 3 or id = 5;
select id from t where id = a;

-- Sorting through an index must give the same order as sorting.
select a, id from t order by a;
select a, id from t order by a desc;
select a, c from t order by a, c;
select a, c from t order by a desc, c desc;
select a, c from t order by a, c desc;
select b from t order by b;
select b from t order by b desc limit 3;
select d, typeof(d) from t order by d;
select id from t order by id desc limit 3;
select id from t order by id limit 2 offset 2;
select a from t where a > 5 order by a limit 3;
select a from t where a > 5 order by a desc limit 3;
select a, id from t where a = 20 order by c;
select min(a), max(a), min(b), max(b), min(id), max(id) from t;
select a, count(*) from t group by a;
select distinct a from t;
select distinct b from t order by b desc;

-- Changes keep indexes up to date.
update t set a = 99 where id = 1;
select id from t where a = 99;
select id from t where a = 10;
update t set a = a + 1 where a >= 40;
select a, id from t where a > 30 order by a, id;
update t set id = id + 100 where a = 20;
select id from t where a = 20 order by id;
select b from t where id = 103;
delete from t where a = 41;
select count(*) from t where a > 40;
select id from t where b = 'y';
insert into t values (20, 10, 'new', 0, 0);
select id from t where a = 10 order by id;
delete from t where id > 100;
select id, a from t order by a, id;
update t set b = 'same' where b is not null;
select count(*) from t where b = 'same';
delete from t;
select count(*) from t where a = 10;
insert into t (a, b) values (10, 'again');
select id, a, b from t where a = 10;

-- UNIQUE indexes.
create table u (id integer primary key, email text, n int, m int);
insert into u values (1, 'a@x', 1, 1), (2, 'b@x', 1, 2), (3, null, 2, 1), (4, null, 2, 2);
create unique index u_email on u (email);
create unique index u_n on u (n);
create unique index u_nm on u (n, m);
insert into u values (5, 'a@x', 3, 3);
insert into u values (5, 'c@x', 1, 2);
insert into u values (5, null, 3, null), (6, null, 3, null);
update u set email = 'b@x' where id = 1;
update u set m = 2 where n = 1;
update u set email = 'A@x' where id = 2;
select * from u order by id;
.indexes u
drop index u_nm;
insert into u values (7, 'd@x', 1, 2);
select count(*) from u;

-- Making and dropping.
create index t_a on t (b);
create index if not exists t_a on t (b);
create index u on u (n);
create index i_new on nope (a);
create index i_new on t (nope);
create index i_new on t (a, a);
create index i_new on t (a desc, b asc);
create table t_b (x);
create table i_new (x);
drop index nope;
drop index if exists nope;
drop index i_new;
drop index t;
drop table t_a;
create table w (k text primary key, v unique, z);
.indexes w
drop index sqlite_autoindex_w_1;
create index w_z on w (z);
.schema w
drop table w;
.indexes
create index w_z on t (c);
.indexes t
drop table t;
.indexes

-- An UPDATE that shifts the values of a unique column it is searching by:
-- rows are changed lowest rowid first, which decides whether two of them
-- ever clash on the way.
create table shift(id integer primary key, n int unique, m int);
insert into shift values (1, 5, 0), (2, 4, 0), (3, 3, 0), (4, 9, 0);
update shift set n = n + 1 where n between 3 and 5;
select * from shift;
update shift set n = n - 1 where n > 3;
select * from shift;
update shift set n = n + 1 where n > 0;
select * from shift;
update shift set id = id + 1 where n > 3;
select * from shift;
create unique index shift_m on shift(m, n);
update shift set m = m + 1 where n > 4 and id < 4;
select * from shift;
explain query plan update shift set m = m + 1 where n > 4 and id < 4;
explain query plan update shift set id = id + 1 where n > 4;
explain query plan update shift set id = id + 1 where n = 4;
explain query plan delete from shift where n > 4 and id < 4;
explain query plan delete from shift where m > 4;
explain query plan delete from shift;
explain query plan update shift set n = 1;
explain query plan select n from shift where n > 4 and id < 4;
explain query plan select m from shift where n > 4 and id < 4;
