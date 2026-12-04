SELECT 1 WHERE 'abc'; SELECT 2 WHERE '1abc'; SELECT 3 WHERE 0.5; SELECT 4 WHERE NULL; SELECT 5 WHERE NOT NULL; SELECT 6 WHERE '0.0';
SELECT NULL AND 0, NULL AND 1, NULL OR 1, NULL OR 0, NOT NULL, 1 AND 1, 0 OR 0, 1 AND NULL, 0 AND NULL, 2 AND 'x', NOT 5, NOT 0;
SELECT 1 IN (2, NULL), 1 NOT IN (2, NULL), 1 IN (), 1 NOT IN (), NULL IN (), NULL IN (1), 1 IN (1, NULL), 2 NOT IN (1, 3), 'a' IN ('A', 'a'), 1 IN (1.0), '1' IN (1);
SELECT 'a' LIKE 'A', 'abc' LIKE 'a%', 'a_c' LIKE 'a\_c' ESCAPE '\', 'abc' LIKE 'a\_c' ESCAPE '\', 10 LIKE '1%', NULL LIKE 'a', 'a' LIKE NULL,
       'abc' NOT LIKE 'b%', 'abc' LIKE '%', '' LIKE '%', '' LIKE '_', 'abc' LIKE '___', 'abc' LIKE 'a%c%', 'ab' LIKE 'a%c', '50%' LIKE '50x%' ESCAPE 'x';
SELECT 1 = NOT 0, NOT 1 = 2, 2 BETWEEN 1 AND 3 = 1, 5 NOT BETWEEN 1 AND 3, NULL BETWEEN 1 AND 3, 2 BETWEEN NULL AND 3, 5 BETWEEN NULL AND 3,
       1 + 2 * 3, (1 + 2) * 3, 2 * 3 % 4, 10 - 2 - 3, 2 = 2 = 1, 1 < 2 < 3, 3 > 2 > 1, - 2 + 5, -(2 + 5), 1 || 2 * 3, 1 + 2 || 3, NOT 1 + 1, 1 ISNULL, 1 NOTNULL, NULL NOT NULL,
       1 IS NOT NULL OR 0, TRUE, FALSE, true AND false, 3 == 3;
SELECT abs(-5), abs(5.5), abs(NULL), abs('abc'), abs('-5'), abs(-0.0), length('héllo'), length(12.50), length(NULL), length(x'0102'), length(123),
       upper('abc é'), lower('ABC É'), upper(1.5), lower(NULL), coalesce(NULL, NULL, 3), coalesce(NULL, 2, 3), ifnull(NULL, 'x'), ifnull(1, 'x'), coalesce(NULL, NULL),
       typeof(abs('1')), LENGTH('a'), Upper('q');
CREATE TABLE n (x INTEGER, y TEXT);
INSERT INTO n VALUES (1, 'one'), (2, NULL), (NULL, 'three'), (4, 'four'), (5, '5');
SELECT x FROM n WHERE y IS NOT NULL AND x > 1;
SELECT x FROM n WHERE x = 1 OR y = 'three';
SELECT x FROM n WHERE NOT (x > 1);
SELECT x FROM n WHERE x IN (1, 4, 99) OR y IS NULL;
SELECT x FROM n WHERE x BETWEEN 2 AND 4;
SELECT x FROM n WHERE x NOT BETWEEN 2 AND 4;
SELECT x FROM n WHERE y LIKE 'o%' OR y LIKE '%e';
SELECT x FROM n WHERE x = y;
SELECT x FROM n WHERE x + 0 = y;
SELECT x, y FROM n WHERE x;
SELECT x * 2 + 1, y || '!' FROM n WHERE x % 2 = 1;
SELECT n.x, n.y, "x", [y], `x` FROM n WHERE n.x = 4;
SELECT m.x FROM n AS m WHERE m.y = 'one';
SELECT z.x, z.* FROM n z WHERE x = 5;
SELECT x, x AS y, y AS x FROM n WHERE x = 1;
SELECT "nope", 'str', "x" FROM n WHERE x = 1;
