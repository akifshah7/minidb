.headers on
CREATE TABLE t (a TEXT, b INT, c REAL, d, e NUMERIC, f VARCHAR(10), g DOUBLE PRECISION, h BLOB, i DECIMAL(5,2));
INSERT INTO t VALUES (1, '2', '3', '4', '5.0', 6.5, 7, 8, '9.50');
INSERT INTO t VALUES ('x', 'y', 'z', x'6869', '1e3', NULL, '7.5abc', 'eight', 12345678901234567890);
INSERT INTO t VALUES (1.0, 2.0, 3, 4.0, 5.5, 10, '  7  ', 1.0, ' 3 ');
SELECT typeof(a), typeof(b), typeof(c), typeof(d), typeof(e), typeof(f), typeof(g), typeof(h), typeof(i) FROM t;
SELECT * FROM t;
SELECT a = 1, b = '2', c = '3.0', d = 4, d = '4', e = '5', +b = '2', a IN (1), b IN ('2'), d IN (4), 1 IN (a), b = c, a = b, a = d FROM t;
SELECT b < 'a', c > '2.5', a < 5, a BETWEEN 0 AND 2, b BETWEEN '1' AND '3' FROM t;
SELECT 1.0, 0.1, 1e20, 1.5e-7, 3.141592653589793, 1e15, 1e16, 123456789012345678.0, 2/3, 2.0/3,
       9223372036854775807 + 1, -1e-5, 1e999, -1e999, 0.0, -0.0, 100000000000000.0, 1e14 + 0.5,
       5e-324, 1.7976931348623157e308, .5, 5., 1e2, 0x10, 0xFFFFFFFFFFFFFFFF, 12345.6789e-2;
SELECT '1e2' + 0, '12abc' + 1, 'abc' + 1, '  7 ' * 2, '1.5' + 1, 5.5 % 2, -7 / 2, -7 % 3, 7 / 0, 7 % 0, 1 / 0.0,
       9223372036854775807 * 2, -9223372036854775808, typeof(-9223372036854775808), - -9223372036854775807 - 1,
       9223372036854775807 + 1 - 1, -(-9223372036854775808), 3 - 5, 2 * 3.5, 10 % 3.9, x'31' + 1, -'5x', +'5x', -'abc';
SELECT 1 == 1.0, 'a' < 'b', 1 < 'a', x'01' > 'z', 'A' < 'a', 9007199254740993 = 9007199254740992.0,
       9007199254740993 > 9007199254740992.0, 1 <> 2, 1 != 1, 2 >= 2, 'abc' <= 'abd', NULL = NULL, NULL IS NULL,
       1 IS 1, 1 IS NOT 2, NULL IS NOT NULL, '1' = 1, '' IS NULL;
SELECT typeof(1), typeof(1.5), typeof('a'), typeof(NULL), typeof(x'00'), typeof(1 + 1.0), typeof('1' + 1), typeof(1 || 2), typeof(7 / 2);
SELECT 1 || 2, 1.0 || 'x', NULL || 'x', 1e20 || '', -0.0 || '', 'a' || x'6263';
