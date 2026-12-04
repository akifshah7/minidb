# How the databases in this directory were made. They are in the form minidb
# wrote before its file was laid out for finding rows without reading it all
# ("minidb format 1"), and the .txt files hold what that minidb answered to
# queries.sql. tests/persistence.rs checks that they still open and still
# give those answers.
#
# To make them again, run this here with the path of a minidb built from
# before that change.
import subprocess, os, sys
OLD=sys.argv[1]
for f in os.listdir('.'):
    if f.endswith(('.db','.txt','.sql')): os.remove(f)
def run(db, sql):
    r=subprocess.run([OLD,db],input=sql,capture_output=True,text=True); assert r.returncode==0 and r.stderr=='', r.stderr; return r.stdout
QUERIES=""".schema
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
"""
open('queries.sql','w').write(QUERIES)
common=["""create table people(id integer primary key, name text not null, city text, age int, email text unique);
create index people_city on people(city, name);
create table notes(id integer primary key autoincrement, person int, body, weight real, raw blob);
create table counters(name text primary key, n int default 0);
create table big(id integer primary key, n int, pad text);
create index big_n on big(n);""",
"begin;\n"+''.join("insert into people values (%d,'person %d',%s,%d,'p%d@example.com');\n"%(i,i,["'Oslo'","'Lima'","'Pune'","null"][i%4],20+i%50,i) for i in range(1,41))+"commit;",
"insert into notes(person, body, weight, raw) values (1,'first',1.5,x'00ff10'), (2,null,-0.25,null), (3,'third',1e300,x''), (40,'héllo wörld',0.0,x'61');",
"delete from notes where id = 4;\ninsert into counters(name) values ('a'),('b');\nupdate counters set n = n + 5 where name = 'a';",
"update people set city = 'Rome', age = age + 1 where id % 5 = 0;\ndelete from people where id in (7, 8, 9);",
"begin;\n"+''.join("insert into big values (%d,%d,'%s');\n"%(i,i%97,'pad %d '%i*3) for i in range(1,301))+"commit;",
"begin; insert into people values (99,'never','Nowhere',1,'never@example.com'); rollback;",
]
# 1. several sessions: indexes, a unique column, reals, blobs, NULLs, an AUTOINCREMENT table whose highest row was deleted
for s in common: run('several-sessions.db', s)
open('several-sessions.txt','w').write(run('several-sessions.db',QUERIES))
# 2. one the old minidb had itself written afresh (after enough changes), with more changes after that
for s in common: run('rewritten.db', s)
run('rewritten.db', ''.join("update big set n = n + 1 where id = %d;\n"%(i%300+1) for i in range(1500))+"update counters set n = n + 1;\n")
run('rewritten.db', "insert into notes(person, body) values (5,'after the rewrite');\ndelete from big where id > 280;\ndrop index big_n;\ncreate index big_n2 on big(n, id);")
open('rewritten.txt','w').write(run('rewritten.db',QUERIES))
# 3. one whose last statement was cut off by a crash: it ends in half a frame
for s in common: run('cut-off.db', s)
open('cut-off.txt','w').write(run('cut-off.db',QUERIES))
before=os.path.getsize('cut-off.db')
run('cut-off.db', "update people set name = 'LOST' where id < 20;")
data=open('cut-off.db','rb').read(); assert len(data) > before + 100
cut=data[:before+(len(data)-before)//2]
open('cut-off.db','wb').write(cut)
assert run('cut-off.db',QUERIES)==open('cut-off.txt').read()
open('cut-off.db','wb').write(cut)      # reading it tidied the end away: put the half frame back
print({f:os.path.getsize(f) for f in sorted(os.listdir('.'))})
for f in sorted(os.listdir('.')):
    if f.endswith('.db'): print(f, open(f,'rb').read(15))
