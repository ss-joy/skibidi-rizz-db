import sqlite3,sys,os
p=sys.argv[1]
if os.path.exists(p): os.remove(p)
c=sqlite3.connect(p); c.executescript("pragma journal_mode=off; pragma synchronous=off;")
c.executescript("""create table events(id integer primary key, user_id int, kind text, amount real, payload json, created_at datetime);
create table artists(id integer primary key, name text not null, country text);
create table albums(id integer primary key, artist_id integer references artists(id), title text, year int, cover blob);
create table tags(name text primary key, uses int);
create table kv(k text primary key, v) without rowid;
create view recent as select * from events where id>9999000;
create table "odd ""name"(rowid text, "a b" int);
insert into "odd ""name" values('x',1),('y',null);
create trigger trg after insert on tags begin update tags set uses=1 where name=new.name; end;
""")
c.execute("""with recursive s(i) as (select 1 union all select i+1 from s where i<10000000)
insert into events select i, i*7919%100000, case i%4 when 0 then 'click' when 1 then 'view' when 2 then 'purchase' else 'signup' end, (i*37%100000)/100.0, '{"n":'||i||'}', datetime(1500000000+i*20,'unixepoch') from s""")
c.executemany("insert into artists values(?,?,?)",[(i,f"Artist {i}",["US","UK",None][i%3]) for i in range(1,501)])
c.executemany("insert into albums values(?,?,?,?,?)",[(i,1+i%500,f"Album {i}",1960+i%60,os.urandom(20)) for i in range(1,5001)])
c.executemany("insert into kv values(?,?)",[(f"key{i:05}",[i,str(i),i/7,None,b'\x00\xff'][i%5]) for i in range(10000)])
c.executemany("insert into tags values(?,?)",[(f"tag{i*7919%10000}",i) for i in range(10000)])
c.execute("create index ev_user on events(user_id)"); c.commit()
