-- GROUP BY, totals and DISTINCT.
create table sales (id integer primary key, shop text, item text, qty int, price real, sold text);
insert into sales values
  (1, 'north', 'pen', 10, 1.5, '2024-01-03'), (2, 'north', 'ink', 2, 8.25, '2024-01-03'),
  (3, 'south', 'pen', 4, 1.5, '2024-01-04'), (4, 'south', 'pad', 1, 3.0, '2024-01-04'),
  (5, 'north', 'pen', 6, 1.75, '2024-01-05'), (6, 'east', 'pad', null, 3.0, '2024-01-05'),
  (7, 'east', null, 3, null, '2024-01-06'), (8, null, 'ink', 1, 8.0, '2024-01-06'),
  (9, 'south', 'ink', 5, 8.25, '2024-01-07'), (10, 'north', 'pad', 2, 2.75, null);

-- Totals over the whole table.
.headers on
select count(*), count(qty), count(shop), sum(qty), total(qty), avg(qty), min(qty), max(qty) from sales;
.headers off
select sum(qty * price), avg(price), min(item), max(item), min(sold), max(sold) from sales;
select count(*), sum(qty), total(qty), avg(qty), min(qty), max(qty) from sales where id > 100;
select count(*) from sales where shop = 'north';
select typeof(sum(qty)), typeof(sum(price)), typeof(total(qty)), typeof(avg(qty)), typeof(count(*)) from sales;
select count(distinct shop), count(distinct item), sum(distinct qty), count(distinct price) from sales;
select group_concat(item), group_concat(item, '/'), group_concat(distinct shop) from sales;
select group_concat(qty, ''), group_concat(price) from sales where shop = 'north';
select max(qty) - min(qty), count(*) * 2, sum(qty) / count(qty), -sum(qty), abs(min(-qty)) from sales;
select 'total', sum(qty) from sales;
select count(*), 1 + 1;
select sum(1), max(2, 3), min(2, 3), max('a', 'B'), min(1, null);
select count(*) from sales limit 0;
select count(*) from sales limit 5 offset 1;

-- One row for each group, in order of the group.
.headers on
select shop, count(*), sum(qty), avg(price) from sales group by shop;
.headers off
select item, sum(qty * price) from sales group by item;
select shop, item, count(*), sum(qty) from sales group by shop, item;
select shop, item, sum(qty) from sales group by 1, 2 order by 3 desc, 1, 2;
select sold, count(*) from sales group by sold order by sold desc;
select shop, count(*) as n from sales group by shop order by n desc, shop;
select shop, sum(qty) total from sales group by shop order by total;
select upper(shop), sum(qty) from sales group by upper(shop);
select qty > 3, count(*) from sales group by qty > 3;
select length(item) as len, count(*) from sales group by len;
select sold as day, sum(qty) from sales where sold is not null group by day order by day desc;
select shop, count(*) from sales where qty >= 2 group by shop;
select shop, count(*) from sales where id > 100 group by shop;
select shop from sales group by shop;
select shop, item from sales group by shop, item order by 2 desc, 1 desc;
select count(*) from sales group by shop order by 1;
select shop, count(*) from sales group by shop limit 2;
select shop, count(*) from sales group by shop order by 1 desc limit 2 offset 1;
select shop, group_concat(item), group_concat(distinct item) from sales group by shop;

-- HAVING picks whole groups.
select shop, sum(qty) from sales group by shop having sum(qty) > 9;
select shop, sum(qty) from sales group by shop having count(*) >= 3 and shop <> 'south';
select shop from sales group by shop having max(price) > 8 order by shop desc;
select shop, count(*) n from sales group by shop having n = 2;
select item, avg(price) from sales where qty > 1 group by item having avg(price) < 5 order by 2;
select count(*) from sales having count(*) > 5;
select count(*) from sales having count(*) > 50;
select shop, sum(qty) from sales group by shop having shop is null;

-- A plain column next to min() or max() comes from the row that had it.
select item, max(qty) from sales;
select item, min(price), shop from sales;
select shop, item, max(qty) from sales group by shop;
select shop, item, min(qty * price) from sales group by shop;
select shop, item, sold from sales group by shop;

-- Numbers and text in the same sum.
create table mix (g int, v);
insert into mix values (1, 1), (1, 2.5), (1, '3'), (1, 'x'), (1, null), (2, 9223372036854775807), (2, 1),
  (3, 9223372036854775807), (3, 1.0), (4, '12'), (5, 0.1), (5, 0.2), (5, 0.3), (6, null);
select g, sum(v), typeof(sum(v)), total(v), avg(v), count(v), min(v), max(v) from mix where g <> 2 group by g;
select sum(v) from mix where g = 2;
select total(v), avg(v) from mix where g = 2;
select sum(v) from mix;
select g, count(distinct v), group_concat(v, '+') from mix group by g;

-- DISTINCT.
select distinct shop from sales;
select distinct shop, item from sales order by 2, 1;
select distinct shop from sales order by shop desc limit 2;
select distinct qty > 3 from sales;
select distinct item, price from sales where shop = 'north';
select distinct 1 from sales;
select distinct v from mix where g = 1 or g = 3 or g = 5;
select distinct typeof(v) from mix;
select distinct * from mix where g > 4;

-- Groups over a join.
create table shops (shop text primary key, town text);
insert into shops values ('north', 'Oslo'), ('south', 'Oslo'), ('east', 'Bergen'), ('west', 'Bergen');
select town, count(*), sum(qty) from sales join shops using (shop) group by town;
select town, count(sales.id), total(qty) from shops left join sales using (shop) group by town order by town desc;
select shops.shop, count(sales.id) from shops left join sales on sales.shop = shops.shop group by shops.shop;
select town, item, sum(qty) from sales join shops on shops.shop = sales.shop group by town, item having sum(qty) > 2 order by 3 desc, 1, 2;
select count(*), count(distinct town) from sales join shops using (shop);

-- Mistakes.
select shop from sales where count(*) > 1;
select shop from sales group by count(*);
select sum(max(qty)) from sales;
select shop from sales having shop = 'x';
select shop from sales group by 3;
select shop from sales group by 0;
select count(distinct qty, price) from sales;
select sum() from sales;
select sum(qty, 1) from sales;
select count(nope) from sales;
select shop, sum(qty) from sales order by count(*);
select shop from sales order by sum(qty);
select shop from sales group by shop order by sum(qty), shop;
select shop from sales group by shop order by max(price) desc, shop;
select shop from sales where count(*) > 1 group by shop;
select count(*) n from sales where n > 1;
select shop from sales group by 2, 1;
select shop from sales order by 2;
select shop from sales order by -1;
update sales set qty = count(*);
delete from sales where sum(qty) > 1;
insert into sales (id) values (max(1));
insert into sales (id) values (count(*));
