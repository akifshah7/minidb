create table "naïve café" ("prix €" real, "名前" text);
insert into "naïve café" values (1.5, '日本語'), (2.25, 'ünïcödé');
select * from "naïve café" where "名前" like '%本%';
select length("名前"), upper("名前") from "naïve café";
select 'ééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééé' || nope || 'ééééééééééééééééééééééééééééééééééééééééééé';
select 'a very long statement that pushes the error far to the right of the visible window ......', nope_column, 'and then some more text after the error so that the window gets cut on the right as well', 2;
select 1 as "a;b", 'x;y' ; select 'two
lines; here';
select 1 /* comment; with semicolon */ + 1;
select 1 -- trailing comment; here
 + 5;
create table kw (key, value, "select", [from], `where`, text, int, first, last, offset, desc, asc, nulls, left, replace, "primary");
insert into kw (key, value, "select", [from], `where`, text, int) values (1, 2, 3, 4, 5, 6, 7);
select key, value, "select", [from], `where`, text, int, first, kw.left, replace from kw order by desc, asc, key desc;
select KEY, Value, kw.KEY, KW.key from kw;
.headers on
select key k, value as v, "select" "s s", text 'tt' from kw;
select 1 x, 2 "y", 3 as 'z', 4 as [w w];
.headers off
SELECT 1 WHERE 1 IS TRUE; SELECT 5 IS TRUE, 0 IS TRUE, NULL IS TRUE, NULL IS NOT TRUE, 'abc' IS FALSE, 2 IS NOT FALSE, NULL IS FALSE, true IS 1, 2 IS 1, true + true;
select x'', x'41', typeof(x''), length(x'0001'), x'4100' || 'b', 'a' || x'00' || 'b', length('a' || x'00' || 'b');
select 0x7fffffffffffffff, 0x8000000000000000, 1e, 2;
select 0x;
select 1.e5, .5e1, 1e+2, 1E-2, 5 . 5;
select 9223372036854775808, -9223372036854775809, 9223372036854775807, - 9223372036854775808;
select 1 where;
select 1 2;
select 1 from;
insert into kw values;
update kw set;
delete kw;
create table (a);
create table z;
create table z ();
create table z (a,);
drop z;
select * from kw where key = ;
select * frm kw;
select 'unterminated
