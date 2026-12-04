-- Joins: every way of writing them, and what happens to rows without a match.
create table people (id integer primary key, name text, city_id int, boss int);
create table cities (id integer primary key, city text, country text);
create table pets (owner int, pet text, age real);
insert into cities values (1, 'Oslo', 'NO'), (2, 'Bergen', 'NO'), (3, 'Lund', 'SE'), (4, 'Turku', 'FI');
insert into people values (1, 'Ada', 1, null), (2, 'Bo', 2, 1), (3, 'Cy', 1, 1), (4, 'Di', null, 2),
  (5, 'Ed', 9, 2), (6, 'Flo', 3, 5);
insert into pets values (1, 'cat', 3.5), (1, 'dog', 7), (3, 'fish', 0.5), (6, 'cat', 12), (7, 'owl', 2), (null, 'stray', null);

.headers on
select name, city from people join cities on cities.id = people.city_id order by name;
.headers off
select name, city from people, cities where cities.id = people.city_id order by name;
select name, city from people inner join cities on cities.id = city_id where country = 'NO' order by 1;
select p.name, c.city from people as p join cities c on c.id = p.city_id order by p.id desc;

-- LEFT JOIN keeps people without a city; the city columns are NULL.
select name, city from people left join cities on cities.id = people.city_id order by name;
select name, city from people left outer join cities on cities.id = people.city_id where city is null order by name;
select name from people left join cities on cities.id = people.city_id and country = 'SE' where city is null order by 1;
select name, city from people left join cities on cities.id = people.city_id where country = 'SE' order by 1;
select name, coalesce(city, 'nowhere') from people left join cities on cities.id = city_id order by people.id;
select c.city, count(p.id) from cities c left join people p on p.city_id = c.id group by c.id order by 1;

-- Without a condition every row meets every row.
select count(*) from people, cities;
select count(*) from people cross join cities;
select count(*) from people join cities;
select p.id, c.id from people p cross join cities c where p.id <= 2 and c.id >= 3 order by 1, 2;

-- A table joined to itself, and three tables at once.
select a.name, b.name from people a join people b on b.id = a.boss order by a.id;
select a.name, b.name from people a left join people b on b.id = a.boss order by a.id;
select a.name, count(b.id) from people a left join people b on b.boss = a.id group by a.id order by a.id;
select people.name, city, pet from people join cities on cities.id = city_id join pets on owner = people.id order by 1, 3;
select people.name, city, pet from people left join cities on cities.id = city_id left join pets on owner = people.id order by 1, 3;
select people.name, city, pet from pets, cities, people where owner = people.id and cities.id = city_id order by 1, 3;
select name, pet from people join pets on pets.owner = people.id where age > 3 order by 1, 2;
select name, pet from pets left join people on pets.owner = people.id order by pet, name;

-- Conditions other than equality.
select a.id, b.id from people a join people b on a.id < b.id where b.id <= 3 order by 1, 2;
select a.id, b.id from people a join people b on b.id between a.id + 1 and a.id + 2 order by 1, 2;
select p.name, c.city from people p join cities c on c.id = p.city_id or c.id = p.boss order by 1, 2;
select p.name, pet from people p join pets on owner = p.id and age >= 7 or pet = 'owl' and p.id = 2 order by 1, 2;

-- USING and NATURAL: the shared column is shown once.
create table a (k int, x text);
create table b (k int, y text);
create table c (k int, y text, z text);
insert into a values (1, 'a1'), (2, 'a2'), (3, 'a3'), (null, 'an');
insert into b values (1, 'b1'), (3, 'b3'), (3, 'b3b'), (4, 'b4'), (null, 'bn');
insert into c values (1, 'b1', 'c1'), (3, 'nope', 'c3'), (3, 'b3b', 'c3b');
.headers on
select * from a join b using (k) order by 1, 3;
select * from a left join b using (k) order by 1, 3;
select * from a natural join b order by 1, 3;
select * from b natural join c order by 1;
select * from b join c using (k, y) order by 1;
select * from b join c using (k) order by 1, 2, 4;
select k, a.k, b.k from a left join b using (k) order by 2;
select a.*, b.y from a join b using (k) order by 1, 3;
select b.*, '|', a.* from a join b on a.k = b.k order by 1, 2;
.headers off

-- Mistakes.
select * from a join b using (x);
select * from a join b using (nope);
select k from a join b on a.k = b.k;
select * from a join nope on 1;
select * from a join b on nope = 1;
select a.k from a join b on a.k = c.k;
select * from a, a;
select x.k from a x, a y where x.k = y.k and x.k is not null order by 1;
select nope.* from a join b using (k);

-- Types are compared the way the columns say.
create table nums (n int);
create table words (w text);
create table plain (v);
insert into nums values (1), (2), (10), (3.5);
insert into words values ('1'), ('2'), ('10'), ('3.5'), ('02'), ('x');
insert into plain values (1), ('1'), (2.0), ('2'), (10), (null);
select n, w from nums join words on n = w order by 1, 2;
select n, typeof(v), v from nums join plain on n = v order by 1, 2;
select w, typeof(v), v from words join plain on w = v order by 1, 2;
select a.v, typeof(a.v), typeof(b.v) from plain a join plain b on a.v = b.v order by 1, 2, 3;
select n, w from nums left join words on w = n + 0 order by 1, 2;
