-- Transactions: BEGIN, COMMIT (or END) and ROLLBACK.
create table acct(id integer primary key, owner text unique, bal int);
create index acct_bal on acct(bal);
insert into acct values (1, 'ann', 100), (2, 'bob', 50), (3, 'cy', 0);

-- Committed: it all happened.
begin;
update acct set bal = bal - 30 where owner = 'ann';
update acct set bal = bal + 30 where owner = 'bob';
select * from acct;
commit;
select * from acct;

-- Rolled back: none of it happened.
begin transaction;
update acct set bal = 0;
delete from acct where id = 2;
insert into acct values (9, 'dee', 9);
select count(*), sum(bal) from acct;
rollback;
select * from acct;
select owner from acct where bal = 80;
select owner from acct where bal > 0 order by bal;

-- Tables and indexes made or dropped in a transaction go the same way.
begin immediate;
create table extra(a, b unique);
insert into extra values (1, 2);
create index extra_a on extra(a);
drop index acct_bal;
drop table acct;
select * from extra;
select * from acct;
rollback;
select * from extra;
select count(*) from acct;
explain query plan select owner from acct where bal = 80;

-- A statement that fails undoes only itself; the transaction carries on.
begin;
insert into acct values (4, 'eve', 5);
insert into acct values (5, 'fay', 6), (6, 'ann', 7);
update acct set owner = 'bob' where id > 2;
select id, owner from acct;
commit;
select id, owner from acct;

-- DELETE of everything, then more, then back.
begin exclusive;
delete from acct;
select count(*) from acct;
insert into acct(owner, bal) values ('new', 1);
select * from acct;
rollback transaction;
select count(*), max(id) from acct;

-- AUTOINCREMENT numbers given out in a rolled-back transaction come back.
create table seq(id integer primary key autoincrement, v);
insert into seq(v) values ('a'), ('b');
begin;
insert into seq(v) values ('c'), ('d');
delete from seq where id >= 2;
rollback;
insert into seq(v) values ('e');
select * from seq;
begin;
insert into seq(v) values ('f');
delete from seq where v = 'f';
end transaction;
insert into seq(v) values ('g');
select * from seq;

-- Mistakes.
commit;
end;
rollback;
begin;
begin;
begin immediate;
select 'still inside';
commit;
commit;
begin deferred transaction;
end;
begin immediate exclusive;
begin foo;
commit foo;
explain query plan begin;
select count(*) from acct;
