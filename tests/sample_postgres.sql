create database shop;
\c shop
create type status as enum ('pending','paid','shipped','cancelled');
create table customers(id bigint primary key generated always as identity, name text not null, email text unique, country char(2), active boolean default true, balance numeric(12,2), profile jsonb, tags text[], avatar bytea, uid uuid default gen_random_uuid(), created_at timestamptz default now());
insert into customers(name,email,country,active,balance,profile,tags,avatar,created_at) select 'Customer '||i, case when i%17=0 then null else 'user'||i||'@example.com' end, (array['US','DE','BD','JP','BR'])[1+i%5], i%3<>0, (i*7919%100000)/100.0, jsonb_build_object('level',i%10,'theme','dark','nested',jsonb_build_object('a',i)), array['a'||i%3,'b'], decode(md5(i::text),'hex'), timestamptz '2020-01-01' + i*interval '7 minutes' from generate_series(1,50000) i;
create table orders(id bigint primary key, customer_id bigint not null references customers(id), status status not null, total numeric(10,2), note text, created_at timestamp not null);
insert into orders select i, 1+i%50000, (array['pending','paid','shipped','cancelled'])[1+i%4]::status, (i*37%50000)/100.0, case when i%5=0 then null else 'Order note '||i end, timestamp '2015-01-01'+i*interval '30 seconds' from generate_series(1,5000000) i;
create index on orders(customer_id); create index on orders(created_at);
create schema audit; create table audit.log(event text, at timestamptz default now()); insert into audit.log(event) select 'e'||i from generate_series(1,1000) i;
create view paid_orders as select o.id, c.name, o.total from orders o join customers c on c.id=o.customer_id where o.status='paid';
create table "Weird ""Name"""("Select" int, "a b" text, primary key("Select","a b")); insert into "Weird ""Name""" values (1,E'line1\nline2\ttab'),(2,'<b>''quote''</b>'),(3,'ünïcödé 你好 🎉');
create table empty_table(id int primary key, x text);
analyze;
