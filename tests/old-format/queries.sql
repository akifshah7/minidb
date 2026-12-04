.schema
.indexes
select * from people;
select name from people where city = 'Oslo' order by name;
select city, count(*), sum(age) from people group by city order by city;
select id from people where email = 'p17@example.com';
select * from notes;
select p.name, n.body from people p join notes n on n.person = p.id order by n.id;
select * from counters;
select count(*), min(id), max(id) from big;
select id, pad from big where n between 40 and 42 order by id;
