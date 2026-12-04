-- Create, insert, read back, change, delete.
CREATE TABLE users (
  id INTEGER PRIMARY KEY,
  name TEXT NOT NULL,
  age INTEGER,
  email TEXT UNIQUE
);
INSERT INTO users (name, age, email) VALUES ('Ada', 36, 'ada@example.com');
INSERT INTO users (name, age, email) VALUES ('Grace', 45, 'grace@example.com'), ('Linus', 28, NULL);
INSERT INTO users VALUES (10, 'Ken', 52, 'ken@example.com');
INSERT INTO users (name) VALUES ('Dennis');
SELECT * FROM users;
SELECT name, age FROM users WHERE age > 30 ORDER BY age DESC;
SELECT name FROM users WHERE age IS NULL;
SELECT id, name FROM users WHERE name LIKE '%n%' ORDER BY name;
UPDATE users SET age = age + 1 WHERE name = 'Ada';
UPDATE users SET age = 30, email = 'dmr@example.com' WHERE id = 11;
SELECT * FROM users ORDER BY id;
DELETE FROM users WHERE age < 31;
SELECT id, name, age FROM users;
UPDATE users SET name = upper(name);
SELECT name FROM users ORDER BY name DESC;
DELETE FROM users;
SELECT * FROM users;
INSERT INTO users (name) VALUES ('first again');
SELECT id, name FROM users;
DROP TABLE users;
CREATE TABLE IF NOT EXISTS users (a, b);
CREATE TABLE IF NOT EXISTS users (zzz);
INSERT INTO users DEFAULT VALUES;
INSERT INTO users VALUES (1, 'x');
SELECT a, b, rowid FROM users;
SELECT 1 + 1, 'hello' || ' ' || 'world', 7 / 2, 7 / 2.0;
select 3
