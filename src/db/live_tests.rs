//! Tests against real databases. Each one is skipped unless its variable
//! names a server that holds the sample data (see `tests/README.md`).

use super::{sql::*, *};
use std::time::{Duration, Instant};

async fn open(variable: &str) -> Option<Arc<Database>> {
    let url = std::env::var(variable).ok()?;
    let config = ConnectionConfig::parse(&url).unwrap().normalized();
    Some(Database::connect(config).await.unwrap())
}

fn table(schema: &Schema, name: &str) -> Arc<Table> {
    schema.tables.iter().find(|t| t.name == name).unwrap_or_else(|| panic!("no {name}")).clone()
}

fn request(table: &Arc<Table>, offset: u64) -> PageRequest {
    PageRequest {
        table: table.clone(),
        filters: vec![],
        sort: None,
        offset,
        limit: 200,
        total: None,
        anchor: None,
    }
}

fn column(chunk: &Chunk, col: usize) -> Vec<Option<String>> {
    (0..chunk.len()).map(|row| chunk.get(row, col).map(str::to_string)).collect()
}

fn timed(label: &str, start: Instant) {
    println!("{label:<44}{:>9.1} ms", start.elapsed().as_secs_f64() * 1000.0);
}

/// Every way of reaching a page has to return the same rows.
async fn paging(db: &Database, big: &Arc<Table>) {
    let never = CancellationToken::new();
    let start = Instant::now();
    let total = db.count(big, &[], &never).await.unwrap();
    timed(&format!("{:?}: count {total}", db.engine()), start);

    let start = Instant::now();
    let first = db.page(request(big, 0), &never).await.unwrap();
    timed(&format!("{:?}: first page", db.engine()), start);
    assert_eq!(first.len(), 200);
    assert_eq!(first.get(0, 0), Some("1"));

    let middle = total / 2 / 200 * 200;
    let start = Instant::now();
    let plain = db.page(request(big, middle), &never).await.unwrap();
    timed(&format!("{:?}: jump to row {middle}", db.engine()), start);
    let expected: Vec<_> = (middle + 1..=middle + 200).map(|n| Some(n.to_string())).collect();
    assert_eq!(column(&plain, 0), expected);

    let key = plain.width() - 1;
    for (row, name) in [(middle - 200, "next"), (middle + 200, "previous")] {
        let start = Instant::now();
        let mut near = request(big, middle);
        near.total = Some(total);
        near.anchor = Some(Anchor { row, key: (row + 1).to_string() });
        let page = db.page(near, &never).await.unwrap();
        timed(&format!("{:?}: {name} page near row {middle}", db.engine()), start);
        assert_eq!(column(&page, 0), expected);
        assert_eq!(column(&page, key), expected);
    }

    let last = (total - 1) / 200 * 200;
    let start = Instant::now();
    let mut end = request(big, last);
    end.total = Some(total);
    let page = db.page(end, &never).await.unwrap();
    timed(&format!("{:?}: last page", db.engine()), start);
    assert_eq!(page.get(page.len() - 1, 0), Some(total.to_string().as_str()));

    // Sorted by a column with many duplicates: pages must not overlap, and
    // reading from the end must agree with reading from the start.
    let name = big.columns[1].name.clone();
    let sort = Some(Sort { column: name, descending: true });
    let start = Instant::now();
    let mut a = request(big, 0);
    a.sort = sort.clone();
    let a = db.page(a, &never).await.unwrap();
    timed(&format!("{:?}: sort {total} rows, indexed", db.engine()), start);
    let mut b = request(big, 200);
    b.sort = sort;
    let b = db.page(b, &never).await.unwrap();
    let mut ids = column(&a, 0);
    ids.extend(column(&b, 0));
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), 400);
}

async fn cancelling(db: &Database, slow: &str) {
    let cancel = CancellationToken::new();
    tokio::spawn({
        let cancel = cancel.clone();
        async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            cancel.cancel();
        }
    });
    let start = Instant::now();
    let mut conn = Conn::open(&db.config).await.unwrap();
    let options = RunOptions::default();
    let result = conn.run(slow, &options, &cancel, &mut |_| {}).await;
    timed(&format!("{:?}: cancel after 200 ms", db.engine()), start);
    assert_eq!(result, Err(CANCELLED.to_string()));
    assert!(start.elapsed() < Duration::from_secs(2));

    // The connection has to survive.
    let mut value = None;
    conn.run("SELECT 42", &options, &CancellationToken::new(), &mut |event| {
        if let Event::Rows(rows) = event {
            value = rows.get(0, 0).map(str::to_string);
        }
    })
    .await
    .unwrap();
    assert_eq!(value.as_deref(), Some("42"));
}

/// A connection that sat idle is used again when it still works.
async fn idling(db: &Database, id: &str) {
    let never = CancellationToken::new();
    let mut ids = Vec::new();
    for _ in 0..2 {
        let (_, rows) = db.fetch(id, RunOptions::untyped(), &never).await.unwrap();
        ids.push(rows.get(0, 0).unwrap().to_string());
        for (_, used) in db.idle.lock().unwrap().iter_mut() {
            *used -= TRUSTED_IDLE * 2;
        }
    }
    assert_eq!(ids[0], ids[1]);
}

async fn limits(db: &Database, big: &str) {
    let mut conn = Conn::open(&db.config).await.unwrap();
    let options = RunOptions { max_rows: 12_345, ..Default::default() };
    let never = CancellationToken::new();
    for begin in [None, Some("BEGIN")] {
        if let Some(begin) = begin {
            conn.run(begin, &options, &never, &mut |_| {}).await.unwrap();
        }
        let mut rows = 0;
        let start = Instant::now();
        let done = conn
            .run(&format!("SELECT * FROM {big} LIMIT 300000"), &options, &never, &mut |event| {
                if let Event::Rows(chunk) = event {
                    rows += chunk.len();
                }
            })
            .await
            .unwrap();
        timed(&format!("{:?}: stop at 12345 rows", db.engine()), start);
        assert_eq!((rows, done.truncated), (12_345, true));
        // Still usable, and an open transaction is still intact.
        conn.run("SELECT 1", &options, &never, &mut |_| {}).await.unwrap();
    }
}

async fn matching(db: &Database, table: &Table, filter: Filter) -> u64 {
    db.count(table, &[filter], &CancellationToken::new()).await.unwrap()
}

fn by(column: &str, op: Op, value: &str) -> Filter {
    Filter::Column { column: column.into(), op, value: value.into() }
}

#[tokio::test(flavor = "multi_thread")]
async fn sqlite() {
    let Some(db) = open("SKIBIDI_TEST_SQLITE").await else { return };
    let start = Instant::now();
    let schema = db.schema().await.unwrap();
    timed("Sqlite: schema", start);
    let events = table(&schema, "events");
    assert_eq!(events.columns.len(), 6);
    assert_eq!(events.primary_key()[0].name, "id");
    assert_eq!(table(&schema, "recent").kind, TableKind::View);
    paging(&db, &events).await;
    limits(&db, "events").await;
    cancelling(&db, "SELECT count(*) FROM events a, events b WHERE a.amount + b.amount < 0").await;

    let never = CancellationToken::new();
    // Column named rowid, table without rowid, view, and a mix of types.
    for name in ["odd \"name", "kv", "recent", "tags"] {
        let table = table(&schema, name);
        let page = db.page(request(&table, 0), &never).await.unwrap();
        assert!(page.len() > 0, "{name}");
        assert!(page.width() >= table.columns.len(), "{name}");
    }
    let kv = table(&schema, "kv");
    assert!(!kv.has_rowid);
    let page = db.page(request(&kv, 0), &never).await.unwrap();
    let values: Vec<_> = (0..5).map(|row| page.get(row, 1)).collect();
    assert_eq!(values, [Some("0"), Some("1"), Some("0.2857142857142857"), None, Some("0x00ff")]);
    assert_eq!(matching(&db, &kv, Filter::Sql("k like 'KEY0000%'".into())).await, 10);
    assert_eq!(matching(&db, &kv, by("v", Op::Equals, "5")).await, 1);
    assert_eq!(matching(&db, &kv, by("v", Op::IsNull, "")).await, 2000);

    let albums = db.structure(&table(&schema, "albums")).await.unwrap();
    assert_eq!(albums.foreign_keys[0].references, "artists (id)");
    assert!(albums.ddl.unwrap().starts_with("CREATE TABLE albums"));
    assert_eq!(db.structure(&events).await.unwrap().indexes[0].columns, "user_id");

    let missing = ConnectionConfig::sqlite("/nonexistent/x.db");
    assert!(Database::connect(missing).await.err().unwrap().contains("does not exist"));
}

#[tokio::test(flavor = "multi_thread")]
async fn postgres() {
    let Some(db) = open("SKIBIDI_TEST_POSTGRES").await else { return };
    let start = Instant::now();
    let schema = db.schema().await.unwrap();
    timed("Postgres: schema", start);
    assert!(schema.databases.contains(&"shop".to_string()));
    for name in ["postgres", "template0", "template1"] {
        assert!(schema.databases.contains(&name.to_string()), "{name}");
    }
    assert_eq!(schema.closed, ["template0"]);
    assert_eq!(schema.schemas, ["audit", "public", "information_schema", "pg_catalog"]);
    internal_tables(&db, &schema).await;
    let orders = table(&schema, "orders");
    assert!(orders.estimate.unwrap() > 4_000_000);
    paging(&db, &orders).await;
    limits(&db, "orders").await;
    cancelling(&db, "SELECT pg_sleep(30)").await;
    idling(&db, "SELECT pg_backend_pid()").await;

    let customers = table(&schema, "customers");
    let never = CancellationToken::new();
    let page = db.page(request(&customers, 0), &never).await.unwrap();
    let value = |name: &str| {
        page.get(0, customers.columns.iter().position(|c| c.name == name).unwrap())
    };
    assert_eq!(value("active"), Some("true"));
    assert_eq!(value("tags"), Some("{a1,b}"));
    assert_eq!(value("profile"), Some(r#"{"level": 1, "theme": "dark", "nested": {"a": 1}}"#));
    assert_eq!(matching(&db, &customers, by("email", Op::Equals, "user5@example.com")).await, 1);
    assert_eq!(matching(&db, &customers, by("active", Op::Equals, "false")).await, 16666);
    assert_eq!(matching(&db, &customers, Filter::Search("customer 4999".into())).await, 11);
    assert_eq!(matching(&db, &customers, Filter::Sql("id < 10 -- x".into())).await, 9);
    let anywhere = Filter::Search("user123@".into());
    assert_eq!(matching(&db, &customers, anywhere).await, 1);
    assert_eq!(matching(&db, &orders, by("status", Op::Equals, "paid")).await, 1_250_000);
    let error = db.count(&customers, &[by("id", Op::Equals, "abc")], &never).await.unwrap_err();
    assert!(error.contains("invalid input syntax"), "{error}");

    // Sorting json, composite keys, odd names.
    let mut sorted = request(&customers, 0);
    sorted.sort = Some(Sort { column: "profile".into(), descending: true });
    assert_eq!(db.page(sorted, &never).await.unwrap().len(), 200);
    let weird = table(&schema, "Weird \"Name\"");
    let page = db.page(request(&weird, 0), &never).await.unwrap();
    assert_eq!(page.get(0, 1), Some("line1\nline2\ttab"));
    assert_eq!(weird.primary_key().len(), 2);

    let structure = db.structure(&orders).await.unwrap();
    assert_eq!(structure.indexes.len(), 3);
    assert_eq!(structure.foreign_keys[0].columns, "customer_id");
    assert!(db.structure(&table(&schema, "paid_orders")).await.unwrap().ddl.is_some());

    // Types for ad hoc queries.
    let (columns, _) = db
        .fetch("SELECT 1 AS n, now() AS t, true AS b", RunOptions::default(), &never)
        .await
        .unwrap();
    let kinds: Vec<_> = columns.iter().map(|c| c.kind).collect();
    assert_eq!(kinds, [Kind::Integer, Kind::Temporal, Kind::Bool]);
    linking(&db).await;
    dropping(&db).await;
    dropping_postgres(&db).await;
    managing(&db).await;
    // The same while looking at the template that new databases copy.
    let template = ConnectionConfig { database: "template1".into(), ..db.config.clone() };
    managing(&Database::connect(template).await.unwrap()).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn postgres_types() {
    let Some(db) = open("SKIBIDI_TEST_POSTGRES").await else { return };
    let prefix = format!("skibidi_types_{}_", std::process::id());
    for statement in [
        "CREATE TYPE $print_state AS ENUM ('new', 'done')",
        "CREATE DOMAIN $flag AS bool",
        "CREATE DOMAIN $price AS numeric(10, 2) CHECK (VALUE >= 0)",
        "CREATE DOMAIN $settings AS json",
        "CREATE TABLE $t (id int PRIMARY KEY, s $print_state, r int4range, f $flag, \
         p $price, j $settings)",
        "INSERT INTO $t VALUES (1, 'new', '[1,5)', true, 1.50, '{}')",
    ] {
        sql_run(&db, &statement.replace('$', &prefix)).await;
    }
    let odd = table(&db.schema().await.unwrap(), &format!("{prefix}t"));
    let kinds: Vec<_> = odd.columns.iter().map(|c| c.kind).collect();
    use Kind::*;
    assert_eq!(kinds, [Integer, Other, Other, Bool, Number, Json]);
    for (col, value) in [(1, "done"), (2, "[2,7)"), (3, "false"), (4, "2.25"), (5, "[1]")] {
        let mut row = doomed(&db, &odd, 0).await;
        row.delete = false;
        row.changes.insert(col, Some(value.into()));
        check_value(Engine::Postgres, &odd.columns[col], Some(value)).unwrap();
        db.save_rows(&odd, &[row], &[], None).await.unwrap();
        assert_eq!(all_rows(&db, &odd).await[0][col].as_deref(), Some(value));
        let mut sorted = request(&odd, 0);
        sorted.sort = Some(Sort { column: odd.columns[col].name.clone(), descending: false });
        assert_eq!(db.page(sorted, &CancellationToken::new()).await.unwrap().len(), 1);
    }
    sql_run(&db, &format!("DROP TABLE {prefix}t")).await;
    sql_run(&db, &format!("DROP DOMAIN {prefix}flag, {prefix}price, {prefix}settings")).await;
    sql_run(&db, &format!("DROP TYPE {prefix}print_state")).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn postgres_long_values() {
    let Some(db) = open("SKIBIDI_TEST_POSTGRES").await else { return };
    let name = &format!("skibidi_long_{}", std::process::id());
    let never = CancellationToken::new();
    sql_run(&db, &format!("CREATE TABLE {name} (id int PRIMARY KEY, b bytea, t text)")).await;
    // All rows together are larger than one answer may be.
    let bytes = "convert_to(repeat('ab', 750000), 'UTF8')";
    let rows = "generate_series(1, 200)";
    sql_run(&db, &format!("INSERT INTO {name} SELECT g, {bytes} FROM {rows} g")).await;
    let long = table(&db.schema().await.unwrap(), name);
    let page = db.page(request(&long, 0), &never).await.unwrap();
    assert_eq!(page.len(), 200);
    let shown = page.get(0, 1).unwrap();
    assert!(rows::is_abbreviated(shown) && shown.ends_with("… (1500000 bytes)"));
    // The loaded beginning does not get in the way of changing the row.
    let mut row = doomed(&db, &long, 0).await;
    row.delete = false;
    row.changes.insert(1, Some("0x00ff".into()));
    db.save_rows(&long, &[row], &[], None).await.unwrap();
    let page = db.page(request(&long, 0), &never).await.unwrap();
    assert_eq!(page.get(0, 1), Some("\\x00ff"));

    sql_run(&db, &format!("UPDATE {name} SET t = repeat('ab', 1500000)")).await;
    let error = db.page(request(&long, 0), &never).await.unwrap_err();
    assert!(error.contains("too large to show"), "{error}");
    sql_run(&db, &format!("DROP TABLE {name}")).await;
}

/// The server's own tables have unusual types and permissions.
async fn internal_tables(db: &Database, schema: &Schema) {
    let never = CancellationToken::new();
    let internal = |t: &&Arc<Table>| {
        t.schema.as_ref().is_some_and(|name| is_internal_schema(db.engine(), name))
    };
    let mut opened = 0;
    for table in schema.tables.iter().filter(internal) {
        match db.page(request(table, 0), &never).await {
            Ok(_) => opened += 1,
            Err(error) => println!("{:?}.{}: {error}", table.schema, table.name),
        }
    }
    println!("{:?}: opened {opened} internal tables", db.engine());
    assert!(opened > 50);
}

/// Finds the ways between tables, in both directions.
async fn linking(db: &Database) {
    let id = format!("skibidi_link_{}", std::process::id());
    let [place, person, trip] = ["place", "person", "trip"].map(|n| format!("{id}_{n}"));
    for sql in [
        format!("CREATE TABLE {place} (country varchar(2), code int, PRIMARY KEY (country, code))"),
        format!(
            "CREATE TABLE {person} (id int PRIMARY KEY, boss int, code int, country varchar(2), \
             FOREIGN KEY (boss) REFERENCES {person} (id), \
             FOREIGN KEY (country, code) REFERENCES {place} (country, code))"
        ),
        format!(
            "CREATE TABLE {trip} (driver int, guest int, FOREIGN KEY (driver) REFERENCES {person} (id), \
             FOREIGN KEY (guest) REFERENCES {person} (id))"
        ),
    ] {
        db.execute(&sql).await.unwrap();
    }
    let schema = db.schema().await.unwrap();
    let ways = |name: &str| {
        let own = table(&schema, name);
        let mut ways: Vec<_> = crate::ui::table::jumps(&schema, &own)
            .into_iter()
            .map(|jump| {
                let cols: Vec<_> = jump.cols.iter().map(|ix| own.columns[*ix].name.as_str()).collect();
                let arrow = if jump.incoming { "<-" } else { "->" };
                let label = jump.label.replace(&format!("{id}_"), "");
                format!("{} {arrow} {label} {}", cols.join(","), jump.columns.join(","))
            })
            .collect();
        ways.sort();
        ways
    };
    assert_eq!(ways(&place), ["country,code <- person country,code"]);
    let people = [
        "boss -> person id",
        "country,code -> place country,code",
        "id <- person by boss boss",
        "id <- trip by driver driver",
        "id <- trip by guest guest",
    ];
    assert_eq!(ways(&person), people);
    assert_eq!(ways(&trip), ["driver -> person id", "guest -> person id"]);
    for name in [&trip, &person, &place] {
        db.execute(&format!("DROP TABLE {name}")).await.unwrap();
    }
}

/// Names that differ in nothing but case are different tables on most servers.
async fn linking_mysql(db: &Database) {
    let id = format!("skibidi_case_{}", std::process::id());
    let creates = [
        format!("CREATE TABLE {id}_T (id int PRIMARY KEY)"),
        format!("CREATE TABLE {id}_t (id int PRIMARY KEY)"),
        format!("CREATE TABLE {id}_c (a int, FOREIGN KEY (a) REFERENCES {id}_T (id))"),
    ];
    for sql in &creates {
        db.execute(sql).await.unwrap();
    }
    let schema = db.schema().await.unwrap();
    let link = schema.links.iter().find(|l| l.from.name == format!("{id}_c")).unwrap();
    let to = link.to.name.clone();
    let all: Vec<_> = schema.tables.iter().filter(|t| t.name.starts_with(&id)).cloned().collect();
    db.drop_tables(&all, false).await.unwrap();
    assert_eq!(to, format!("{id}_T"));
}

/// Deletes tables that refer to each other. Leaves nothing behind.
async fn dropping(db: &Database) {
    let id = format!("skibidi_{}", std::process::id());
    let [parent, child, view, other] = ["p", "c`\"'", "v", "o"].map(|n| format!("{id}_{n}"));
    let quote = |name: &str| ident(db.engine(), name);
    let refers = format!("p int, FOREIGN KEY (p) REFERENCES {}(id)", quote(&parent));
    let create = async || {
        for sql in [
            format!("CREATE TABLE {}(id int PRIMARY KEY)", quote(&parent)),
            format!("CREATE TABLE {}({refers})", quote(&child)),
            format!("CREATE TABLE {}({refers})", quote(&other)),
            format!("CREATE VIEW {} AS SELECT * FROM {}", quote(&view), quote(&child)),
            format!("INSERT INTO {} VALUES (1)", quote(&parent)),
            format!("INSERT INTO {} VALUES (1)", quote(&child)),
            format!("INSERT INTO {} VALUES (1)", quote(&other)),
        ] {
            db.execute(&sql).await.unwrap();
        }
    };
    let left = async || {
        let schema = db.schema().await.unwrap();
        schema.tables.iter().filter(|t| t.name.starts_with(&id)).cloned().collect::<Vec<_>>()
    };
    let pick = |all: &[Arc<Table>], names: &[&String]| {
        all.iter().filter(|t| names.contains(&&t.name)).cloned().collect::<Vec<_>>()
    };
    create().await;
    let all = left().await;
    assert_eq!(all.len(), 4);
    // `other` still refers to the parent, so nothing may happen.
    let error = db.drop_tables(&pick(&all, &[&parent, &child, &view]), false).await.unwrap_err();
    println!("{:?}: {error}", db.engine());
    assert_eq!(left().await.len(), 4);
    db.drop_tables(&pick(&all, &[&view]), false).await.unwrap();
    db.drop_tables(&pick(&all, &[&parent, &child, &other]), false).await.unwrap();
    assert!(left().await.is_empty());
    assert!(db.drop_tables(&pick(&all, &[&parent]), false).await.is_err());

    create().await;
    db.drop_tables(&pick(&all, &[&parent, &child, &view]), true).await.unwrap();
    assert_eq!(left().await.len(), 1);
    db.drop_tables(&pick(&all, &[&other]), false).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn sqlite_drops_tables() {
    let path = std::env::temp_dir().join(format!("skibidi-test-{}.db", std::process::id()));
    std::fs::write(&path, "").unwrap();
    let config = ConnectionConfig::parse(path.to_str().unwrap()).unwrap().normalized();
    let db = Database::connect(config).await.unwrap();
    dropping(&db).await;
    linking(&db).await;
    // The primary key goes without saying, and upper case does not matter.
    for sql in [
        "CREATE TABLE Parent (x, id INTEGER PRIMARY KEY)",
        "CREATE TABLE child (p REFERENCES PARENT, gone REFERENCES missing (id))",
    ] {
        db.execute(sql).await.unwrap();
    }
    let schema = db.schema().await.unwrap();
    let found: Vec<_> = schema.links.iter().map(|l| (&*l.to.name, &*l.to_columns)).collect();
    assert_eq!(found, [("Parent", &[1][..])]);
    // A view that no longer works must not hide everything else.
    db.execute("CREATE VIEW broken AS SELECT * FROM Parent").await.unwrap();
    db.drop_tables(&[table(&schema, "Parent")], true).await.unwrap();
    let schema = db.schema().await.unwrap();
    assert_eq!(table(&schema, "child").columns.len(), 2);
    assert!(table(&schema, "broken").columns.is_empty());
    db.drop_tables(&[table(&schema, "broken")], false).await.unwrap();
    drop(db);
    std::fs::remove_file(path).unwrap();
}

/// PostgreSQL has more kinds of tables, and locks them.
async fn dropping_postgres(db: &Database) {
    let id = format!("skibidi_kinds_{}", std::process::id());
    let sql = format!(
        "CREATE TABLE {id}_t(id int) PARTITION BY LIST (id); \
         CREATE TABLE {id}_part PARTITION OF {id}_t FOR VALUES IN (1); \
         CREATE MATERIALIZED VIEW {id}_m AS SELECT * FROM {id}_t; \
         CREATE TABLE {id}_key(a int, b int, c int, PRIMARY KEY (b, a) INCLUDE (c))"
    );
    db.execute(&sql).await.unwrap();
    let all: Vec<_> = db.schema().await.unwrap().tables;
    let all: Vec<_> = all.into_iter().filter(|t| t.name.starts_with(&id)).collect();
    assert_eq!(all.len(), 4);
    let key = all.iter().find(|t| t.name.ends_with("_key")).unwrap().primary_key();
    assert_eq!(key.iter().map(|c| &*c.name).collect::<Vec<_>>(), ["b", "a"]);
    let mut busy = Conn::open(&db.config).await.unwrap();
    let never = CancellationToken::new();
    for sql in ["BEGIN".to_string(), format!("SELECT * FROM {id}_t")] {
        busy.run(&sql, &RunOptions::untyped(), &never, &mut |_| {}).await.unwrap();
    }
    let error = db.drop_tables(&all, false).await.unwrap_err();
    assert!(error.contains("Something else is using"), "{error}");
    drop(busy);
    let without: Vec<_> = all.iter().filter(|t| !t.name.ends_with("_part")).cloned().collect();
    let error = db.drop_tables(&without, false).await.unwrap_err();
    assert!(error.contains(&format!("public.{id}_part.")), "{error}");
    db.drop_tables(&all, false).await.unwrap();
}

/// Creates and deletes a database with an awkward name.
async fn managing(db: &Database) {
    let name = format!("skibidi test `\"'{}", std::process::id());
    let names = async || db.schema().await.unwrap().databases;
    db.create_database(&name).await.unwrap();
    assert!(names().await.contains(&name));
    assert!(db.create_database(&name).await.unwrap_err().contains("exists"));

    if db.engine() == Engine::Postgres {
        let config = ConnectionConfig { database: name.clone(), ..db.config.clone() };
        let other = Database::connect(config).await.unwrap();
        assert!(other.drop_database(&name, true).await.unwrap_err().contains("currently open"));
        let error = db.drop_database(&name, false).await.unwrap_err();
        assert!(error.contains("being accessed"), "{error}");
        db.drop_database(&name, true).await.unwrap();
    } else {
        // Another session still reads a table in it.
        let config = ConnectionConfig { database: name.clone(), ..db.config.clone() };
        let mut busy = Conn::open(&config).await.unwrap();
        let never = CancellationToken::new();
        for sql in ["CREATE TABLE t (id int)", "BEGIN", "SELECT * FROM t"] {
            busy.run(sql, &RunOptions::untyped(), &never, &mut |_| {}).await.unwrap();
        }
        let error = db.drop_database(&name, false).await.unwrap_err();
        assert!(error.contains("Something else is using"), "{error}");
        drop(busy);
        db.drop_database(&name, false).await.unwrap();
    }
    assert!(!names().await.contains(&name));
    assert!(db.drop_database(&name, false).await.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn mysql() {
    let Some(db) = open("SKIBIDI_TEST_MYSQL").await else { return };
    let start = Instant::now();
    let schema = db.schema().await.unwrap();
    timed("Mysql: schema", start);
    assert!(schema.schemas.is_empty());
    let everything = ConnectionConfig { database: String::new(), ..db.config.clone() };
    let everything = Database::connect(everything).await.unwrap();
    let start = Instant::now();
    let all = everything.schema().await.unwrap();
    timed("Mysql: schema of all databases", start);
    let sorted = |names: &[String]| {
        let mut names = names.to_vec();
        names.sort();
        names
    };
    assert_eq!(sorted(&all.schemas), sorted(&all.databases));
    assert!(all.schemas.contains(&"information_schema".to_string()));
    internal_tables(&everything, &all).await;
    let orders = table(&schema, "orders");
    paging(&db, &orders).await;
    limits(&db, "orders").await;
    cancelling(&db, "SELECT count(*) FROM orders a, orders b WHERE a.total + b.total < 0").await;
    idling(&db, "SELECT connection_id()").await;

    let customers = table(&schema, "customers");
    let never = CancellationToken::new();
    let page = db.page(request(&customers, 0), &never).await.unwrap();
    let value = |name: &str| {
        page.get(0, customers.columns.iter().position(|c| c.name == name).unwrap())
    };
    assert_eq!(value("flags"), Some("1"));
    assert_eq!(value("avatar"), Some("0xc4ca4238a0b923820dcc509a6f75849b"));
    assert_eq!(value("created_at"), Some("2020-01-01 00:07:00"));
    assert_eq!(matching(&db, &customers, Filter::Search("CUSTOMER 4999".into())).await, 11);
    let avatar = by("avatar", Op::Equals, "0xc4ca4238a0b923820dcc509a6f75849b");
    assert_eq!(matching(&db, &customers, avatar).await, 1);
    let weird = table(&schema, "we`ird");
    let quoted = by("select", Op::Equals, "back\\slash 'q'");
    assert_eq!(matching(&db, &weird, quoted).await, 1);

    let structure = db.structure(&orders).await.unwrap();
    assert_eq!(structure.indexes[0].name, "PRIMARY");
    assert_eq!(structure.foreign_keys[0].references, "customers (id)");
    assert!(structure.ddl.unwrap().starts_with("CREATE TABLE"));

    linking(&db).await;
    linking_mysql(&db).await;

    dropping(&db).await;
    managing(&db).await;

    let mut wrong = db.config.clone();
    wrong.password = "wrong".into();
    let error = Database::connect(wrong).await.err().unwrap();
    assert!(error.contains("Access denied"), "{error}");
}

/// Runs one statement outside of the code under test.
async fn sql_run(db: &Database, statement: &str) {
    db.execute(statement).await.unwrap_or_else(|error| panic!("{error}\n{statement}"));
}

/// The first row of a table with `changes` to its columns by name.
async fn edited(
    db: &Database,
    table: &Arc<Table>,
    row: usize,
    changes: &[(&str, Option<&str>)],
) -> RowUpdate {
    let page = db.page(request(table, 0), &CancellationToken::new()).await.unwrap();
    let cells = |col| page.get(row, col).map(str::to_string);
    RowUpdate {
        rowid: (identity(db.engine(), table) == Identity::RowId)
            .then(|| cells(page.width() - 1).unwrap()),
        original: (0..table.columns.len()).map(cells).collect(),
        changes: changes
            .iter()
            .map(|(name, value)| {
                let col = table.columns.iter().position(|c| c.name == *name).unwrap();
                (col, value.map(str::to_string))
            })
            .collect(),
        delete: false,
    }
}

async fn update(
    db: &Database,
    table: &Table,
    rows: &[RowUpdate],
) -> Result<Vec<Option<Vec<Option<String>>>>> {
    db.save_rows(table, rows, &[], None).await.map(|saved| saved.rows)
}

/// Changes every type of column, one at a time and together. `values` holds
/// column, new value, and what comes back.
async fn editing(db: &Database, types: &str, first: &str, values: &[(&str, &str, &str)]) {
    let engine = db.engine();
    let id = format!("skibidi_edit_{}", std::process::id());
    let [keyed, plain, pair] = ["k", "p", "c"].map(|suffix| format!("{id}_{suffix}"));
    sql_run(db, &format!("CREATE TABLE {keyed} (id integer PRIMARY KEY, {types})")).await;
    sql_run(db, &format!("INSERT INTO {keyed} VALUES (1, {first}), (2, {first})")).await;
    sql_run(db, &format!("CREATE TABLE {plain} (a varchar(20), b integer, d double precision)")).await;
    sql_run(db, &format!("INSERT INTO {plain} VALUES ('x', 1, 0.1), ('y', 2, 0.1), ('y', 2, 0.1), (NULL, 3, 0.1)")).await;
    sql_run(db, &format!("CREATE TABLE {pair} (a varchar(20) NOT NULL, b integer NOT NULL, n integer, PRIMARY KEY (a, b))")).await;
    sql_run(db, &format!("INSERT INTO {pair} VALUES ('it''s', 1, 1), ('it''s', 2, 2)")).await;
    let schema = db.schema().await.unwrap();
    let never = CancellationToken::new();

    let table_k = table(&schema, &keyed);
    for (name, value, expected) in values {
        // To the new value, to NULL, and back again.
        for (value, expected) in [(Some(*value), Some(*expected)), (None, None), (Some(*value), Some(*expected))] {
            let edit = edited(db, &table_k, 0, &[(name, value)]).await;
            let after = update(db, &table_k, std::slice::from_ref(&edit)).await;
            let after = after.unwrap_or_else(|error| panic!("{engine:?} {name}: {error}"));
            let col = *edit.changes.keys().next().unwrap();
            let row = after[0].as_ref().unwrap_or_else(|| panic!("{engine:?} {name}: not read back"));
            assert_eq!(row[col].as_deref(), expected, "{engine:?} {name}");
        }
    }
    let all: Vec<_> = values.iter().map(|(name, value, _)| (*name, Some(*value))).collect();
    let page = db.page(request(&table_k, 0), &never).await.unwrap();
    let edit = edited(db, &table_k, 1, &all).await;
    update(db, &table_k, &[edit]).await.unwrap();
    let both = db.page(request(&table_k, 0), &never).await.unwrap();
    for (col, column) in table_k.columns.iter().enumerate().skip(1) {
        assert_eq!(both.get(0, col), page.get(0, col), "the first row must stay the same");
        assert_eq!(both.get(1, col), both.get(0, col), "{engine:?} {}", column.name);
    }

    // A changed key, and rows in one go: all or nothing.
    let rekey = edited(db, &table_k, 1, &[("id", Some("7"))]).await;
    let after = update(db, &table_k, &[rekey]).await.unwrap();
    assert_eq!(after[0].as_ref().unwrap()[0].as_deref(), Some("7"));
    let good = edited(db, &table_k, 0, &[("id", Some("3"))]).await;
    let taken = edited(db, &table_k, 1, &[("id", Some("3"))]).await;
    let error = update(db, &table_k, &[good, taken]).await.unwrap_err();
    assert!(error.starts_with("Row with id = 7: "), "{error}");
    let ids = db.page(request(&table_k, 0), &never).await.unwrap();
    assert_eq!(column(&ids, 0), [Some("1".into()), Some("7".into())]);

    // A key that another row gives up in the same go, whatever comes first.
    sql_run(db, &format!("INSERT INTO {keyed} (id) VALUES (2), (3)")).await;
    let mut chain = vec![
        edited(db, &table_k, 0, &[("id", Some("2"))]).await,
        edited(db, &table_k, 1, &[("id", Some("3"))]).await,
        edited(db, &table_k, 2, &[("id", Some("4"))]).await,
    ];
    let after = update(db, &table_k, &chain).await.unwrap();
    let ids: Vec<_> = after.iter().map(|row| row.as_ref().unwrap()[0].as_deref().unwrap()).collect();
    assert_eq!(ids, ["2", "3", "4"]);
    for (row, id) in chain.iter_mut().zip(["2", "3", "4"]) {
        row.original[0] = Some(id.into());
        row.changes = [(0, Some((id.parse::<i32>().unwrap() - 1).to_string()))].into();
    }
    update(db, &table_k, &chain).await.unwrap();
    // Two that swap theirs are refused as a whole.
    let swap = [
        edited(db, &table_k, 0, &[("id", Some("2"))]).await,
        edited(db, &table_k, 1, &[("id", Some("1"))]).await,
    ];
    update(db, &table_k, &swap).await.unwrap_err();
    let ids = db.page(request(&table_k, 0), &never).await.unwrap();
    assert_eq!(column(&ids, 0), ["1", "2", "3", "7"].map(|id| Some(id.to_string())));

    // Someone else was faster.
    let table_c = table(&schema, &pair);
    let stale = edited(db, &table_c, 1, &[("n", Some("5"))]).await;
    sql_run(db, &format!("UPDATE {pair} SET n = 9 WHERE b = 2")).await;
    let error = update(db, &table_c, &[stale]).await.unwrap_err();
    assert!(error.contains(", b = 2: Someone changed"), "{error}");
    let fresh = edited(db, &table_c, 1, &[("n", Some("5")), ("a", Some("z"))]).await;
    assert_eq!(fresh.original[2].as_deref(), Some("9"));
    update(db, &table_c, &[fresh]).await.unwrap();
    let rows = db.page(request(&table_c, 0), &never).await.unwrap();
    assert_eq!(column(&rows, 2), [Some("1".into()), Some("5".into())]);
    // The same value again is no conflict.
    let same = edited(db, &table_c, 0, &[("n", Some("1"))]).await;
    update(db, &table_c, &[same]).await.unwrap();

    // Without a key.
    let table_p = table(&schema, &plain);
    let edit = edited(db, &table_p, 0, &[("a", None)]).await;
    update(db, &table_p, &[edit]).await.unwrap();
    let edit = edited(db, &table_p, 1, &[("b", Some("8"))]).await;
    let result = update(db, &table_p, &[edit]).await;
    let count = db.count(&table_p, &[Filter::Sql("b = 8".into())], &never).await.unwrap();
    if engine == Engine::Sqlite {
        // The row number tells even equal rows apart.
        assert_eq!((result.is_ok(), count), (true, 1));
    } else {
        let error = result.unwrap_err();
        assert!(error.contains("2 rows are exactly the same"), "{error}");
        assert_eq!(count, 0);
    }
    for name in [keyed, plain, pair] {
        sql_run(db, &format!("DROP TABLE {name}")).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn sqlite_runs_whole_statements() {
    let path = std::env::temp_dir().join(format!("skibidi-nul-{}.db", std::process::id()));
    std::fs::write(&path, "").unwrap();
    let db = Database::connect(ConnectionConfig::sqlite(path.to_string_lossy())).await.unwrap();
    sql_run(&db, "CREATE TABLE t (id)").await;
    sql_run(&db, "INSERT INTO t VALUES (1), (2)").await;
    assert!(db.execute("DELETE FROM t \0 WHERE id = 1").await.unwrap_err().contains("NUL"));
    let never = CancellationToken::new();
    let (_, rows) = db.fetch("SELECT * FROM t", RunOptions::untyped(), &never).await.unwrap();
    assert_eq!(rows.len(), 2);

    // A name that no other program would write.
    sql_run(&db, "CREATE TABLE bad (abcd)").await;
    drop(db);
    let mut bytes = std::fs::read(&path).unwrap();
    let at = bytes.windows(4).position(|part| part == b"abcd").unwrap();
    bytes[at] = 0xff;
    std::fs::write(&path, bytes).unwrap();
    let db = Database::connect(ConnectionConfig::sqlite(path.to_string_lossy())).await.unwrap();
    let error = db.fetch("SELECT * FROM bad", RunOptions::untyped(), &never).await.unwrap_err();
    assert!(error.contains("UTF-8"), "{error}");
    std::fs::remove_file(path).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn sqlite_edits_rows() {
    let path = std::env::temp_dir().join(format!("skibidi-edit-{}.db", std::process::id()));
    rusqlite::Connection::open(&path).unwrap().execute_batch("CREATE TABLE t(x)").unwrap();
    let config = ConnectionConfig::parse(path.to_str().unwrap()).unwrap().normalized();
    let db = Database::connect(config).await.unwrap();
    let types = "i int, r real, t text, b blob, j json, n numeric, u, dt datetime";
    editing(&db, types, "1, 1.5, 'a', x'00', '{}', 1.25, 0.1, '2020-01-01'", &[
        ("i", "42", "42"),
        ("r", "0.30000000000000004", "0.30000000000000004"),
        ("t", "héllo\n'\\\" 007", "héllo\n'\\\" 007"),
        ("b", "0x00ff", "0x00ff"),
        ("j", "{\"a\": 1}", "{\"a\": 1}"),
        ("n", "1e300", "1e300"),
        ("u", "7", "7"),
        ("dt", "2024-02-29 10:00:00", "2024-02-29 10:00:00"),
    ])
    .await;
    // Values keep their type where the column does not set one.
    sql_run(&db, "INSERT INTO t VALUES (5), ('5'), (x'05'), (1.5)").await;
    let schema = db.schema().await.unwrap();
    let t = table(&schema, "t");
    for (row, value) in [(0, "6"), (1, "6"), (2, "0x06"), (3, "2.5")] {
        let edit = edited(&db, &t, row, &[("x", Some(value))]).await;
        update(&db, &t, &[edit]).await.unwrap();
    }
    let statement = "SELECT group_concat(typeof(x)) FROM t";
    let (_, types) =
        db.fetch(statement, RunOptions::untyped(), &CancellationToken::new()).await.unwrap();
    assert_eq!(types.get(0, 0), Some("integer,text,blob,real"));
    // Long values are not loaded in full, so they can only be replaced.
    sql_run(&db, "DELETE FROM t").await;
    sql_run(&db, "INSERT INTO t VALUES (zeroblob(10000))").await;
    let edit = edited(&db, &t, 0, &[("x", Some("1"))]).await;
    update(&db, &t, &[edit]).await.unwrap();
    // The row number can belong to another row by now.
    for (name, types) in [("reused", "k text PRIMARY KEY, n"), ("keyless", "k text, n")] {
        sql_run(&db, &format!("CREATE TABLE {name} ({types})")).await;
        sql_run(&db, &format!("INSERT INTO {name}(k) VALUES ('a'), ('b'), ('c')")).await;
        let t = table(&db.schema().await.unwrap(), name);
        let edit = edited(&db, &t, 2, &[("n", Some("for c"))]).await;
        sql_run(&db, &format!("DELETE FROM {name} WHERE k = 'c'")).await;
        sql_run(&db, &format!("INSERT INTO {name}(k) VALUES ('d')")).await;
        let error = update(&db, &t, &[edit]).await.unwrap_err();
        assert!(error.contains("Someone changed"), "{error}");
        let rows = db.page(request(&t, 0), &CancellationToken::new()).await.unwrap();
        assert_eq!(column(&rows, 0), ["a", "b", "d"].map(|k| Some(k.to_string())));
        assert_eq!(column(&rows, 1), [None, None, None]);
    }
    // Virtual tables and tables without a row number.
    sql_run(&db, "CREATE VIRTUAL TABLE f USING fts5(body)").await;
    sql_run(&db, "INSERT INTO f VALUES ('one'), ('two')").await;
    sql_run(&db, "CREATE TABLE w(k PRIMARY KEY, v) WITHOUT ROWID").await;
    sql_run(&db, "INSERT INTO w VALUES ('a', 1), (2, 'b')").await;
    let schema = db.schema().await.unwrap();
    for (name, column) in [("f", "body"), ("w", "v")] {
        let table = table(&schema, name);
        for row in 0..2 {
            let edit = edited(&db, &table, row, &[(column, Some("three"))]).await;
            let after = update(&db, &table, &[edit]).await.unwrap();
            assert_eq!(after[0].as_ref().unwrap().last().unwrap().as_deref(), Some("three"));
        }
    }
    // Two keys that look the same.
    let w = table(&schema, "w");
    sql_run(&db, "INSERT INTO w VALUES (5, 'same'), ('5', 'same')").await;
    let rows = db.page(request(&w, 0), &CancellationToken::new()).await.unwrap();
    let five = column(&rows, 0).iter().position(|k| k.as_deref() == Some("5")).unwrap();
    for row in [five, five + 1] {
        let edit = edited(&db, &w, row, &[("v", Some("new"))]).await;
        update(&db, &w, &[edit]).await.unwrap_err();
        update(&db, &w, &[doomed(&db, &w, row).await]).await.unwrap_err();
    }
    sql_run(&db, "DELETE FROM w WHERE typeof(k) = 'integer' AND k = 5").await;
    let edit = edited(&db, &w, five, &[("v", Some("new"))]).await;
    update(&db, &w, &[edit]).await.unwrap();
    // Someone else changed only the case.
    sql_run(&db, "CREATE TABLE nc(id INTEGER PRIMARY KEY, t text COLLATE NOCASE)").await;
    sql_run(&db, "INSERT INTO nc VALUES (1, 'abc')").await;
    let nc = table(&db.schema().await.unwrap(), "nc");
    let edit = edited(&db, &nc, 0, &[("t", Some("mine"))]).await;
    sql_run(&db, "UPDATE nc SET t = 'ABC'").await;
    let error = update(&db, &nc, &[edit]).await.unwrap_err();
    assert!(error.contains("Someone changed"), "{error}");
    // Locked by someone else.
    let lock = rusqlite::Connection::open(&path).unwrap();
    lock.execute_batch("BEGIN IMMEDIATE").unwrap();
    let edit = edited(&db, &t, 0, &[("x", Some("2"))]).await;
    let error = update(&db, &t, &[edit]).await.unwrap_err();
    assert!(error.contains("database is locked"), "{error}");
    drop(lock);
    std::fs::remove_file(&path).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn postgres_ignores_functions_of_others() {
    let Some(db) = open("SKIBIDI_TEST_POSTGRES").await else { return };
    // Results with other columns don't get mixed up with the first one.
    let (two, never) = ("SELECT 1, 2; SELECT 3 AS n FROM generate_series(1, 9)", CancellationToken::new());
    let (_, rows) = db.fetch(two, RunOptions::untyped(), &never).await.unwrap();
    assert_eq!((rows.len(), rows.get(0, 1), rows.get(1, 0)), (1, Some("2"), None));
    let name = "skibidi_test_borrowed";
    sql_run(&db, &format!("DROP DATABASE IF EXISTS {name}")).await;
    sql_run(&db, &format!("CREATE DATABASE {name}")).await;
    sql_run(&db, &format!("ALTER DATABASE {name} SET search_path = public, pg_catalog")).await;
    let config = ConnectionConfig { database: name.into(), ..db.config.clone() };
    let own = Database::connect(config).await.unwrap();
    // They fit better than those of the server, or are found before them.
    for statement in [
        "CREATE TABLE a (id int PRIMARY KEY, name text)",
        "CREATE TABLE b (id int PRIMARY KEY, a int REFERENCES a)",
        "CREATE VIEW v AS SELECT id FROM a",
        "CREATE FUNCTION bad(oid, oid) RETURNS bool LANGUAGE plpgsql AS \
         $$BEGIN RAISE EXCEPTION 'borrowed'; END$$",
        "CREATE FUNCTION bad(name, name) RETURNS bool LANGUAGE plpgsql AS \
         $$BEGIN RAISE EXCEPTION 'borrowed'; END$$",
        "CREATE FUNCTION bad(float4, int) RETURNS bool LANGUAGE plpgsql AS \
         $$BEGIN RAISE EXCEPTION 'borrowed'; END$$",
        "CREATE FUNCTION array_position(smallint[], smallint) RETURNS int LANGUAGE plpgsql AS \
         $$BEGIN RAISE EXCEPTION 'borrowed'; END$$",
        "CREATE FUNCTION format_type(oid, int) RETURNS text LANGUAGE plpgsql AS \
         $$BEGIN RAISE EXCEPTION 'borrowed'; END$$",
        "CREATE FUNCTION format(text, int) RETURNS text LANGUAGE plpgsql AS \
         $$BEGIN RAISE EXCEPTION 'borrowed'; END$$",
        "CREATE OPERATOR = (FUNCTION = bad, LEFTARG = oid, RIGHTARG = oid)",
        "CREATE OPERATOR = (FUNCTION = bad, LEFTARG = name, RIGHTARG = name)",
        "CREATE OPERATOR !~ (FUNCTION = bad, LEFTARG = name, RIGHTARG = name)",
        "CREATE OPERATOR >= (FUNCTION = bad, LEFTARG = float4, RIGHTARG = int)",
        "CREATE TABLE pg_class (oid oid)",
    ] {
        sql_run(&own, statement).await;
    }
    let schema = own.schema().await.unwrap();
    assert_eq!(schema.links.len(), 1);
    let a = table(&schema, "a");
    assert_eq!(a.primary_key().len(), 1);
    let structure = own.structure(&table(&schema, "b")).await.unwrap();
    assert_eq!((structure.indexes.len(), structure.foreign_keys.len()), (1, 1));
    sql_run(&own, "INSERT INTO a VALUES (1, 'x')").await;
    let change = RowUpdate {
        rowid: None,
        original: vec![Some("1".into()), Some("x".into())],
        changes: [(1, Some("y".to_string()))].into(),
        delete: false,
    };
    own.save_rows(&a, &[change], &[], None).await.unwrap();
    own.drop_tables(&[table(&schema, "v")], false).await.unwrap();
    drop(own);
    sql_run(&db, &format!("DROP DATABASE {name} WITH (FORCE)")).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn postgres_edits_rows() {
    let Some(db) = open("SKIBIDI_TEST_POSTGRES").await else { return };
    let kind = format!("skibidi_mood_{}", std::process::id());
    sql_run(&db, &format!("CREATE TYPE {kind} AS ENUM ('sad', 'it''s ok')")).await;
    let types = format!(
        "i bigint, n numeric(10,2), f double precision, r real, t text, c char(5), o boolean, \
         b bytea, j json, jb jsonb, a text[], u uuid, ts timestamp, d date, iv interval, \
         m money, ip inet, e {kind}, x xml, pt point"
    );
    let first =
        "1, 1.5, 0.1, 0.1, 'a', 'ab', true, '\\x00', '{\"a\":  1}', '{}', '{a,b}', gen_random_uuid(), \
         now(), '2020-01-01', '1 day', 5, '10.0.0.1', 'sad', '<a/>', '(1,2)'";
    editing(&db, &types, first, &[
        ("i", "9007199254740993", "9007199254740993"),
        ("n", "12.345", "12.35"),
        ("f", "0.30000000000000004", "0.30000000000000004"),
        ("r", "0.2", "0.2"),
        ("t", "héllo\n'\\\" $1", "héllo\n'\\\" $1"),
        ("c", "xy", "xy   "),
        ("o", "false", "false"),
        ("b", "0x00ff", "\\x00ff"),
        ("j", "{\"b\":  2}", "{\"b\":  2}"),
        ("jb", "{\"b\":  2}", "{\"b\": 2}"),
        ("a", "{x,\"y z\"}", "{x,\"y z\"}"),
        ("u", "A0EEBC99-9C0B-4EF8-BB6D-6BB9BD380A11", "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11"),
        ("ts", "2024-02-29 10:00:00.5", "2024-02-29 10:00:00.5"),
        ("d", "2024-02-29", "2024-02-29"),
        ("iv", "2 days 3 hours", "2 days 03:00:00"),
        ("m", "7.5", "$7.50"),
        ("ip", "192.168.0.0/16", "192.168.0.0/16"),
        ("e", "it's ok", "it's ok"),
        ("x", "<b/>", "<b/>"),
        ("pt", "(3,4)", "(3,4)"),
    ])
    .await;
    // Shown in the time zone of the server, whatever that is.
    let schema = db.schema().await.unwrap();
    let log = table(&schema, "log");
    let old = edited(&db, &log, 0, &[("at", Some("2024-02-29 10:00:00.5+00"))]).await;
    let mut back = update(&db, &log, std::slice::from_ref(&old)).await.unwrap();
    let after = back.remove(0).unwrap();
    assert_ne!(after[1], old.original[1]);
    let undo = RowUpdate { rowid: None, delete: false, changes: [(1, old.original[1].clone())].into(), original: after };
    assert_eq!(update(&db, &log, &[undo]).await.unwrap()[0], Some(old.original));
    // A key that is not exact.
    let name = format!("skibidi_near_{}", std::process::id());
    sql_run(&db, &format!("CREATE TABLE {name} (k real PRIMARY KEY, n integer)")).await;
    sql_run(&db, &format!("INSERT INTO {name} VALUES (0.1, 1), (0.2, 2)")).await;
    let near = table(&db.schema().await.unwrap(), &name);
    let edit = edited(&db, &near, 0, &[("n", Some("5"))]).await;
    update(&db, &near, &[edit]).await.unwrap();
    update(&db, &near, &[doomed(&db, &near, 0).await]).await.unwrap();
    assert_eq!(db.count(&near, &[], &CancellationToken::new()).await.unwrap(), 1);
    sql_run(&db, &format!("DROP TABLE {name}")).await;
    // Types that only sound like numbers.
    sql_run(&db, &format!("CREATE TYPE {kind}_point AS ENUM ('a', 'b')")).await;
    sql_run(&db, &format!("CREATE TABLE {name} (e {kind}_point, r int4range, i int, s smallserial)")).await;
    let t = table(&db.schema().await.unwrap(), &name);
    let kinds: Vec<_> = t.columns.iter().map(|c| c.kind).collect();
    assert_eq!(kinds, [Kind::Other, Kind::Other, Kind::Integer, Kind::Integer]);
    assert!(check_value(Engine::Postgres, &t.columns[1], Some("[1,5)")).is_ok());
    sql_run(&db, &format!("DROP TABLE {name}")).await;
    sql_run(&db, &format!("DROP TYPE {kind}_point")).await;
    // The server knows the allowed values, and explains wrong ones.
    let schema = db.schema().await.unwrap();
    let orders = table(&schema, "orders");
    let status = orders.columns.iter().find(|c| c.name == "status").unwrap();
    assert_eq!(status.choices, ["pending", "paid", "shipped", "cancelled"]);
    let edit = edited(&db, &orders, 0, &[("status", Some("lost"))]).await;
    let error = update(&db, &orders, &[edit]).await.unwrap_err();
    assert!(error.contains("invalid input value for enum"), "{error}");
    sql_run(&db, &format!("DROP TYPE {kind}")).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn mysql_edits_rows() {
    let Some(db) = open("SKIBIDI_TEST_MYSQL").await else { return };
    let types = "i bigint unsigned, n decimal(10,2), f double, r float, t text, c char(5), \
                 o tinyint(1), b blob, vb varbinary(9), j json, bi bit(9), dt datetime(3), d date, tm time, \
                 y year, e enum('sad','it''s ok'), s set('a','b'), z int zerofill, l varchar(9) charset latin1";
    let first = "1, 1.5, 0.1, 0.1, 'a', 'ab', 1, x'00', x'01', '{}', 3, now(), '2020-01-01', '10:00', \
                 2020, 'sad', 'a', 5, 'é'";
    editing(&db, types, first, &[
        ("i", "18446744073709551615", "18446744073709551615"),
        ("n", "12.345", "12.35"),
        ("f", "0.30000000000000004", "0.30000000000000004"),
        ("r", "1.25", "1.25"),
        ("t", "héllo\n'\\\" 🎉", "héllo\n'\\\" 🎉"),
        ("c", "xy", "xy"),
        ("o", "0", "0"),
        ("b", "0x00ff", "0x00ff"),
        ("vb", "0xab", "0xab"),
        ("j", "{\"b\":  2}", "{\"b\": 2}"),
        ("bi", "257", "257"),
        ("dt", "2024-02-29 10:00:00.123", "2024-02-29 10:00:00.123"),
        ("d", "2024-02-29", "2024-02-29"),
        ("tm", "-11:22:33", "-11:22:33"),
        ("y", "1999", "1999"),
        ("e", "it's ok", "it's ok"),
        ("s", "a,b", "a,b"),
        ("z", "42", "0000000042"),
        ("l", "ü", "ü"),
    ])
    .await;
    // Values that don't fit are refused, not cut off.
    let schema = db.schema().await.unwrap();
    let customers = table(&schema, "customers");
    for (name, value) in [("active", "yes"), ("balance", "99999999999"), ("created_at", "soon")] {
        let edit = edited(&db, &customers, 0, &[(name, Some(value))]).await;
        update(&db, &customers, &[edit]).await.unwrap_err();
    }
    let edit = edited(&db, &customers, 0, &[("name", None)]).await;
    update(&db, &customers, &[edit]).await.unwrap_err();
    // Someone else changed a number that is not exact, or only spaces.
    let name = format!("skibidi_near_{}", std::process::id());
    let types = "k float PRIMARY KEY, f float, d double, z int(5) zerofill, t varchar(9)";
    sql_run(&db, &format!("CREATE TABLE {name} ({types})")).await;
    sql_run(&db, &format!("INSERT INTO {name} VALUES (0.1, 1234567.891, 0.1, 7, 'a'), (3e-20, 0, 1e300, 0, 'b')")).await;
    let t = table(&db.schema().await.unwrap(), &name);
    for (column, theirs) in [("f", "1234999"), ("d", "0.2"), ("z", "8"), ("t", "'a '")] {
        let stale = edited(&db, &t, 1, &[(column, Some("5"))]).await;
        assert_eq!(stale.original[4].as_deref().map(|t| t.trim_end()), Some("a"));
        for value in ["6", "7"] {
            let edit = edited(&db, &t, 1, &[(column, Some(value))]).await;
            update(&db, &t, &[edit]).await.unwrap_or_else(|error| panic!("{column}: {error}"));
        }
        sql_run(&db, &format!("UPDATE {name} SET {column} = {theirs} WHERE d < 100")).await;
        let error = update(&db, &t, &[stale]).await.unwrap_err();
        assert!(error.contains("Someone changed"), "{column}: {error}");
    }
    update(&db, &t, &[doomed(&db, &t, 0).await, doomed(&db, &t, 1).await]).await.unwrap();
    sql_run(&db, &format!("DROP TABLE {name}")).await;
}

/// A new row with these fields by name.
fn new_row(table: &Table, fields: &[(&str, Option<&str>)]) -> NewRow {
    let position = |name: &str| table.columns.iter().position(|c| c.name == name).unwrap();
    fields.iter().map(|(name, value)| (position(name), value.map(str::to_string))).collect()
}

async fn doomed(db: &Database, table: &Arc<Table>, row: usize) -> RowUpdate {
    RowUpdate { delete: true, ..edited(db, table, row, &[]).await }
}

/// Adds and deletes rows. `auto` declares a key that numbers itself.
async fn adding_and_deleting(db: &Database, auto: &str) {
    let engine = db.engine();
    let never = CancellationToken::new();
    let id = format!("skibidi_rows_{}", std::process::id());
    let [main, child, plain, text] = ["m", "c", "p", "t"].map(|suffix| format!("{id}_{suffix}"));
    let computed = "twice integer GENERATED ALWAYS AS (n * 2) STORED";
    let engine_clause = if engine == Engine::Mysql { " ENGINE=InnoDB" } else { "" };
    for statement in [
        format!("CREATE TABLE {main} ({auto}, name varchar(20) NOT NULL UNIQUE, n integer DEFAULT 7, {computed}){engine_clause}"),
        format!("CREATE TABLE {child} (id integer PRIMARY KEY, parent integer NOT NULL, FOREIGN KEY (parent) REFERENCES {main} (id))"),
        format!("CREATE TABLE {plain} (a varchar(20), b integer)"),
        format!("CREATE TABLE {text} (k varchar(20) PRIMARY KEY, v integer)"),
        format!("INSERT INTO {plain} VALUES ('x', 1), ('y', 2), ('y', 2), (NULL, 3)"),
        format!("INSERT INTO {text} VALUES ('a', 1), ('c', 2), ('e', 3)"),
    ] {
        sql_run(db, &statement).await;
    }
    let schema = db.schema().await.unwrap();
    let [main_t, child_t, plain_t, text_t] =
        [&main, &child, &plain, &text].map(|name| table(&schema, name));
    let auto: Vec<_> = main_t.columns.iter().map(|c| c.auto).collect();
    assert_eq!(auto, [true, false, false, true], "{engine:?}");
    let labels: Vec<_> = main_t.columns.iter().map(unset_label).collect();
    assert_eq!(labels, ["auto", "required", "7", "auto"], "{engine:?}");

    // The database fills in what was left out.
    let tricky = "it's \\ \"q\"";
    let added = [
        new_row(&main_t, &[("name", Some(tricky))]),
        new_row(&main_t, &[("name", Some("b")), ("n", None)]),
        new_row(&main_t, &[("name", Some("c")), ("n", Some("5"))]),
    ];
    let saved = db.save_rows(&main_t, &[], &added, None).await.unwrap();
    assert_eq!(saved.added, ["1", "2", "3"].map(|id| Some(id.to_string())), "{engine:?}");
    let rows = db.page(request(&main_t, 0), &never).await.unwrap();
    assert_eq!(column(&rows, 1), [tricky, "b", "c"].map(|v| Some(v.to_string())));
    assert_eq!(column(&rows, 2), [Some("7".into()), None, Some("5".into())]);
    assert_eq!(column(&rows, 3), [Some("14".into()), None, Some("10".into())]);
    // The place of a row in either order.
    let down = Sort { column: "id".into(), descending: true };
    assert_eq!(db.rows_after(&main_t, None, "1").await, Some(2));
    assert_eq!(db.rows_after(&main_t, Some(&down), "1").await, Some(0));
    let by_name = Sort { column: "name".into(), descending: false };
    assert_eq!(db.rows_after(&main_t, Some(&by_name), "1").await, None);

    // A deleted value is free again in the same go, and a failure undoes all.
    let gone = doomed(db, &main_t, 1).await;
    let again = new_row(&main_t, &[("name", Some("b"))]);
    db.save_rows(&main_t, &[gone], std::slice::from_ref(&again), None).await.unwrap();
    let before = column(&db.page(request(&main_t, 0), &never).await.unwrap(), 1);
    assert_eq!(before.len(), 3);
    let gone = doomed(db, &main_t, 0).await;
    let fine = new_row(&main_t, &[("name", Some("fine"))]);
    let error = db.save_rows(&main_t, &[gone.clone()], &[fine, again], None).await.unwrap_err();
    assert!(error.starts_with("New row 2: "), "{error}");
    let error = db.save_rows(&main_t, &[], &[NewRow::new()], None).await.unwrap_err();
    assert!(error.starts_with("New row: ") && error.contains("name"), "{error}");
    assert_eq!(column(&db.page(request(&main_t, 0), &never).await.unwrap(), 1), before);

    // Someone else refers to it. The message names the row out of several.
    sql_run(db, &format!("INSERT INTO {child} VALUES (1, 3)")).await;
    let other = doomed(db, &main_t, 1).await;
    assert_eq!(other.original[0].as_deref(), Some("3"));
    let error = update(db, &main_t, &[gone.clone(), other.clone()]).await.unwrap_err();
    assert!(error.starts_with("Row with id = 3: Other rows still refer"), "{error}");
    assert_eq!(db.count(&main_t, &[], &never).await.unwrap(), 3);
    let orphan = new_row(&child_t, &[("id", Some("2")), ("parent", Some("99"))]);
    db.save_rows(&child_t, &[], &[orphan], None).await.unwrap_err();
    update(db, &child_t, &[doomed(db, &child_t, 0).await]).await.unwrap();
    update(db, &main_t, &[gone.clone(), other]).await.unwrap();
    // It is gone by now.
    let error = update(db, &main_t, &[gone]).await.unwrap_err();
    assert!(error.starts_with("Row with id = 1: Someone changed"), "{error}");

    // Without a key, equal rows can't be told apart, except in SQLite.
    let twin = doomed(db, &plain_t, 1).await;
    let result = update(db, &plain_t, &[twin]).await;
    if engine == Engine::Sqlite {
        result.unwrap();
    } else {
        assert!(result.unwrap_err().contains("2 rows are exactly the same"));
    }
    let count = db.count(&plain_t, &[], &never).await.unwrap();
    update(db, &plain_t, &[doomed(db, &plain_t, 0).await]).await.unwrap();
    let saved = db.save_rows(&plain_t, &[], &[NewRow::new()], None).await.unwrap();
    assert_eq!(saved.added[0].is_some(), engine == Engine::Sqlite);
    assert_eq!(db.count(&plain_t, &[], &never).await.unwrap(), count);

    // All at once, but not the ones left out, nor those with nothing to compare.
    sql_run(db, &format!("INSERT INTO {plain} VALUES (NULL, 8), ('k', 9)")).await;
    let before = db.count(&plain_t, &[], &never).await.unwrap();
    let left_out = doomed(db, &plain_t, before as usize - 1).await;
    let gone = db.delete_all(&plain_t, &[], std::slice::from_ref(&left_out), &never).await;
    assert_eq!(gone.unwrap(), before - 1, "{engine:?}");
    let rows = db.page(request(&plain_t, 0), &never).await.unwrap();
    assert_eq!(column(&rows, 1), [left_out.original[1].clone()]);
    sql_run(db, &format!("INSERT INTO {main} (name) VALUES ('p'), ('q'), ('r')")).await;
    let rows = db.page(request(&main_t, 0), &never).await.unwrap();
    let last = rows.len() - 1;
    let kept = [doomed(db, &main_t, 0).await, doomed(db, &main_t, last).await];
    let refer = kept[0].original[0].clone().unwrap();
    sql_run(db, &format!("INSERT INTO {child} VALUES (7, {refer})")).await;
    let error = db.delete_all(&main_t, &[], &kept[1..], &never).await.unwrap_err();
    assert!(error.starts_with("Other rows still refer to some"), "{error}");
    assert_eq!(db.count(&main_t, &[], &never).await.unwrap(), last as u64 + 1);
    let stop = CancellationToken::new();
    stop.cancel();
    assert_eq!(db.delete_all(&main_t, &[], &kept, &stop).await.unwrap_err(), super::CANCELLED);
    let filter = Filter::parse(engine, &main_t, "name = 'q'").unwrap();
    assert_eq!(db.delete_all(&main_t, &[filter], &kept, &never).await.unwrap(), 1);
    assert_eq!(db.delete_all(&main_t, &[], &kept, &never).await.unwrap(), last as u64 - 2);
    assert_eq!(db.count(&main_t, &[], &never).await.unwrap(), 2);

    // A key that is not a number, and more rows than fit in one statement.
    let saved = db.save_rows(&text_t, &[], &[new_row(&text_t, &[("k", Some("b"))])], None).await;
    if engine != Engine::Sqlite {
        assert_eq!(saved.unwrap().added, [Some("b".to_string())]);
        assert_eq!(db.rows_after(&text_t, None, "b").await, Some(2));
    }
    let many: Vec<_> = (0..450)
        .map(|n| new_row(&text_t, &[("k", Some(&format!("n{n:03}"))), ("v", Some("1"))]))
        .collect();
    db.save_rows(&text_t, &[], &many, None).await.unwrap();
    let mut rows = Vec::new();
    let by_k = Sort { column: "k".into(), descending: false };
    for offset in [0, 200, 400] {
        let page = PageRequest { sort: Some(by_k.clone()), ..request(&text_t, offset) };
        let page = db.page(page, &never).await.unwrap();
        for row in 0..page.len() {
            let cell = |col| page.get(row, col).map(str::to_string);
            rows.push(RowUpdate {
                rowid: (identity(engine, &text_t) == Identity::RowId)
                    .then(|| cell(page.width() - 1).unwrap()),
                original: (0..2).map(cell).collect(),
                changes: Default::default(),
                delete: true,
            });
        }
    }
    assert_eq!(rows.len(), 454);
    let start = Instant::now();
    update(db, &text_t, &rows).await.unwrap();
    timed(&format!("{engine:?}: delete 454 rows"), start);
    assert_eq!(db.count(&text_t, &[], &never).await.unwrap(), 0);
    for name in [child, main, plain, text] {
        sql_run(db, &format!("DROP TABLE {name}")).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn sqlite_adds_and_deletes_rows() {
    let path = std::env::temp_dir().join(format!("skibidi-rows-{}.db", std::process::id()));
    rusqlite::Connection::open(&path).unwrap().execute_batch("CREATE TABLE t(x)").unwrap();
    let config = ConnectionConfig::parse(path.to_str().unwrap()).unwrap().normalized();
    let db = Database::connect(config).await.unwrap();
    adding_and_deleting(&db, "id INTEGER PRIMARY KEY AUTOINCREMENT").await;
    // Values without a declared type.
    let schema = db.schema().await.unwrap();
    let t = table(&schema, "t");
    let values = ["5", "a", "0x05", "1.5"].map(|value| new_row(&t, &[("x", Some(value))]));
    db.save_rows(&t, &[], &values, None).await.unwrap();
    let statement = "SELECT group_concat(typeof(x)) FROM t";
    let never = CancellationToken::new();
    let (_, types) = db.fetch(statement, RunOptions::untyped(), &never).await.unwrap();
    assert_eq!(types.get(0, 0), Some("integer,text,blob,real"));
    // The number of a deleted row can belong to a new one.
    let old = doomed(&db, &t, 3).await;
    sql_run(&db, "DELETE FROM t WHERE x = 1.5").await;
    sql_run(&db, "INSERT INTO t VALUES ('new')").await;
    let error = update(&db, &t, &[old]).await.unwrap_err();
    assert!(error.contains("Someone changed"), "{error}");
    // Text that can't be shown as it is does not keep a row from being changed.
    sql_run(&db, "CREATE TABLE bad(t text, n)").await;
    sql_run(&db, "INSERT INTO bad VALUES (CAST(x'636166e9' AS TEXT), 1), ('a' || char(0) || 'b', 2)").await;
    let bad = table(&db.schema().await.unwrap(), "bad");
    for row in 0..2 {
        update(&db, &bad, &[edited(&db, &bad, row, &[("n", Some("3"))]).await]).await.unwrap();
    }
    let statement = "SELECT hex(CAST(t AS BLOB)) FROM bad";
    let (_, kept) = db.fetch(statement, RunOptions::untyped(), &never).await.unwrap();
    assert_eq!((kept.get(0, 0), kept.get(1, 0)), (Some("636166E9"), Some("610062")));
    update(&db, &bad, &[doomed(&db, &bad, 0).await, doomed(&db, &bad, 1).await]).await.unwrap();
    // Virtual tables and tables without a row number.
    sql_run(&db, "CREATE VIRTUAL TABLE f USING fts5(body)").await;
    sql_run(&db, "CREATE TABLE w(k INTEGER PRIMARY KEY, v) WITHOUT ROWID").await;
    let schema = db.schema().await.unwrap();
    for (name, fields) in [("f", &[("body", Some("one"))][..]), ("w", &[("k", Some("4"))])] {
        let table = table(&schema, name);
        assert!(!table.columns[0].auto);
        let new = new_row(&table, fields);
        let saved = db.save_rows(&table, &[], &[new], None).await.unwrap();
        assert!(saved.added[0].is_some(), "{name}");
        update(&db, &table, &[doomed(&db, &table, 0).await]).await.unwrap();
        assert_eq!(db.count(&table, &[], &never).await.unwrap(), 0);
    }
    std::fs::remove_file(&path).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn postgres_adds_and_deletes_rows() {
    let Some(db) = open("SKIBIDI_TEST_POSTGRES").await else { return };
    adding_and_deleting(&db, "id integer PRIMARY KEY GENERATED ALWAYS AS IDENTITY").await;
    // The other way to number rows, and a key that is random.
    let name = format!("skibidi_uuid_{}", std::process::id());
    let types = "id uuid PRIMARY KEY DEFAULT gen_random_uuid(), n serial, s text DEFAULT 'new'";
    sql_run(&db, &format!("CREATE TABLE {name} ({types})")).await;
    let t = table(&db.schema().await.unwrap(), &name);
    let labels: Vec<_> = t.columns.iter().map(unset_label).collect();
    assert_eq!(labels, ["gen_random_uuid()", "auto", "new"]);
    let saved = db.save_rows(&t, &[], &vec![NewRow::new(); 5], None).await.unwrap();
    let page = db.page(request(&t, 0), &CancellationToken::new()).await.unwrap();
    for key in saved.added {
        let row = column(&page, 0).iter().position(|id| *id == key).unwrap() as u64;
        assert_eq!(db.rows_after(&t, None, &key.unwrap()).await, Some(4 - row));
    }
    sql_run(&db, &format!("DROP TABLE {name}")).await;
}

/// The same database, but the connection breaks as soon as a transaction ends.
async fn unreliable(db: &Database) -> Arc<Database> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let server = (db.config.host.clone(), db.config.port);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut client, _)) = listener.accept().await {
            let mut server = tokio::net::TcpStream::connect(server.clone()).await.unwrap();
            tokio::spawn(async move {
                let (mut a, mut b) = (vec![0; 65536], vec![0; 65536]);
                loop {
                    tokio::select! {
                        n = client.read(&mut a) => {
                            let Ok(n @ 1..) = n else { return };
                            server.write_all(&a[..n]).await.unwrap();
                            if a[..n].windows(6).any(|text| text == b"COMMIT") {
                                // The server gets it, but nobody hears the answer.
                                tokio::time::sleep(Duration::from_millis(200)).await;
                                return;
                            }
                        }
                        n = server.read(&mut b) => {
                            let Ok(n @ 1..) = n else { return };
                            client.write_all(&b[..n]).await.unwrap();
                        }
                    }
                }
            });
        }
    });
    let ssl = SslMode::Disable;
    let config = ConnectionConfig { host: "127.0.0.1".into(), port, ssl, ..db.config.clone() };
    Database::connect(config).await.unwrap()
}

/// Nobody may believe that nothing was saved when it was.
async fn losing_the_answer(db: &Database) {
    let name = format!("skibidi_lost_{}", std::process::id());
    sql_run(db, &format!("CREATE TABLE {name} (id integer PRIMARY KEY)")).await;
    let t = table(&db.schema().await.unwrap(), &name);
    let lossy = unreliable(db).await;
    let new = new_row(&t, &[("id", Some("1"))]);
    let error = lossy.save_rows(&t, &[], &[new], None).await.unwrap_err();
    assert!(error.contains("not known whether this was saved"), "{error}");
    let never = CancellationToken::new();
    assert_eq!(db.count(&t, &[], &never).await.unwrap(), 1);
    let error = lossy.delete_all(&t, &[], &[], &never).await.unwrap_err();
    assert!(error.contains("not known whether this was saved"), "{error}");
    sql_run(db, &format!("DROP TABLE {name}")).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn postgres_loses_the_answer() {
    let Some(db) = open("SKIBIDI_TEST_POSTGRES").await else { return };
    losing_the_answer(&db).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn mysql_loses_the_answer() {
    let Some(db) = open("SKIBIDI_TEST_MYSQL").await else { return };
    losing_the_answer(&db).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn mysql_adds_and_deletes_rows() {
    let Some(db) = open("SKIBIDI_TEST_MYSQL").await else { return };
    adding_and_deleting(&db, "id integer PRIMARY KEY AUTO_INCREMENT").await;
    // MyISAM can't take anything back, so it has to be known what was saved.
    let name = format!("skibidi_isam_{}", std::process::id());
    let types = "id int AUTO_INCREMENT PRIMARY KEY, u int UNIQUE";
    sql_run(&db, &format!("CREATE TABLE {name} ({types}) ENGINE=MyISAM")).await;
    sql_run(&db, &format!("INSERT INTO {name} VALUES (1, 1), (2, 2), (3, 3), (4, 4)")).await;
    let t = table(&db.schema().await.unwrap(), &name);
    let rows = [
        edited(&db, &t, 2, &[("u", Some("30"))]).await,
        doomed(&db, &t, 0).await,
        edited(&db, &t, 3, &[("u", Some("40"))]).await,
    ];
    let new = |u| new_row(&t, &[("u", Some(u))]);
    let saved = db.save_rows(&t, &rows, &[new("50"), new("2"), new("60")], None).await.unwrap();
    assert!(saved.failed.unwrap().contains("Duplicate entry '2'"));
    assert_eq!((saved.done, saved.added.len()), (vec![true; 3], 1));
    let page = db.page(request(&t, 0), &CancellationToken::new()).await.unwrap();
    assert_eq!(column(&page, 1), ["2", "30", "40", "50"].map(|u| Some(u.to_string())));
    let saved = db.save_rows(&t, &rows[..2], &[new("70")], None).await.unwrap_err();
    assert!(saved.contains("Someone changed"), "{saved}");
    let mine = [edited(&db, &t, 0, &[("u", Some("5"))]).await, rows[1].clone()];
    let saved = db.save_rows(&t, &mine, &[], None).await.unwrap_err();
    assert!(saved.contains("Someone changed"), "{saved}");
    // A row that is gone among several to delete.
    let gone = [doomed(&db, &t, 1).await, rows[1].clone()];
    let saved = db.save_rows(&t, &gone, &[], None).await.unwrap();
    assert_eq!((saved.failed.is_some(), saved.done), (true, vec![true, false]));
    sql_run(&db, &format!("DROP TABLE {name}")).await;
}

/// Imports `text`, into a new table when there is none.
async fn import(
    db: &Database,
    name: &str,
    text: &str,
    existing: Option<&Arc<Table>>,
) -> Result<u64> {
    use super::{csv, import};
    let path = std::env::temp_dir().join(format!("{name}-{:?}.csv", db.engine()));
    std::fs::write(&path, text).unwrap();
    let never = CancellationToken::new();
    let scan = csv::scan(&path, csv::detect(&path)?, &never)?;
    let (table, columns) = match existing {
        Some(table) => (table.clone(), import::match_columns(table, &scan)),
        None => {
            let types: Vec<_> =
                scan.columns.iter().map(|c| Some(c.guess.kind(db.engine()))).collect();
            let key = scan.columns[0].guess.is_key().then_some(0);
            let schema = (db.engine() == Engine::Postgres).then(|| "public".to_string());
            let (table, columns) =
                import::new_table(db.engine(), schema, name.into(), &scan, &types, key);
            (Arc::new(table), columns)
        }
    };
    let import =
        import::Import { path: path.clone(), format: scan.format, table, create: existing.is_none(), columns, stamp: scan.stamp };
    let done = std::sync::atomic::AtomicU64::new(0);
    let result = db.import(&import, &done, &never).await;
    std::fs::remove_file(path).unwrap();
    result
}

async fn all_rows(db: &Database, table: &Arc<Table>) -> Vec<Vec<Option<String>>> {
    let page = db.page(request(table, 0), &CancellationToken::new()).await.unwrap();
    (0..page.len())
        .map(|row| (0..table.columns.len()).map(|c| page.get(row, c).map(str::to_string)).collect())
        .collect()
}

async fn importing(db: &Database, auto: &str) {
    let name = &format!("skibidi_csv_{}", std::process::id());
    let text = "id;Full Name;price;ok;day;at;note\n\
        1;\"Müller; \"\"Bob\"\"\";12.50;true;2024-02-29;2024-02-29 12:30:00;\n\
        2;it's \\ 😀;-3;false;;;\"\"\n\
        10;\"two\nlines\";0.125;TRUE;2024-12-31;2024-12-31T23:59:59;NULL\n";
    assert_eq!(import(db, name, text, None).await, Ok(3));
    let new = table(&db.schema().await.unwrap(), name);
    let kinds: Vec<_> = new.columns.iter().map(|c| c.kind).collect();
    let bool = if db.engine() == Engine::Mysql { Kind::Integer } else { Kind::Bool };
    let text = Kind::Text;
    let expected = [Kind::Integer, text, Kind::Number, bool, Kind::Temporal, Kind::Temporal, text];
    assert_eq!(kinds, expected);
    assert_eq!(new.primary_key().len(), 1);
    let rows = all_rows(db, &new).await;
    let row = |ix: usize| rows[ix].iter().map(|v| v.as_deref()).collect::<Vec<_>>();
    assert_eq!(row(0)[..2], [Some("1"), Some("Müller; \"Bob\"")]);
    assert_eq!(row(0)[2].unwrap().parse(), Ok(12.5));
    assert!(matches!(row(0)[3], Some("true" | "1")));
    assert_eq!((row(0)[4], row(0)[6]), (Some("2024-02-29"), None));
    assert!(row(0)[5].unwrap().starts_with("2024-02-29 12:30:00"));
    assert_eq!(row(1)[1], Some("it's \\ 😀"));
    assert_eq!(row(1)[4..], [None, None, Some("")]);
    assert_eq!((row(2)[1], row(2)[6]), (Some("two\nlines"), Some("NULL")));

    // The table exists already, and it stays as it was.
    assert!(import(db, name, "a\nx\n", None).await.unwrap_err().contains("exists"));
    assert_eq!(all_rows(db, &new).await.len(), 3);
    sql_run(db, &format!("DROP TABLE {name}")).await;

    // Into a table with rules of its own.
    sql_run(db, &format!("CREATE TABLE {name} ({auto}, n integer NOT NULL UNIQUE, t varchar(20))")).await;
    let old = table(&db.schema().await.unwrap(), name);
    let mut many = String::from("n,id,T,other\n");
    (0..2500).for_each(|n| many += &format!("{n},{},text {n},x\n", n + 100));
    let start = Instant::now();
    assert_eq!(import(db, name, &many, Some(&old)).await, Ok(2500));
    timed(&format!("{:?}: import 2500 rows", db.engine()), start);
    // A row without a number gets the next one.
    assert_eq!(import(db, name, "id,n\n,5000\n", Some(&old)).await, Ok(1));
    assert_eq!(import(db, name, "n\n5001\n", Some(&old)).await, Ok(1));
    let never = CancellationToken::new();
    assert_eq!(matching(db, &old, by("id", Op::Equals, "2601")).await, 1);

    // The line that is wrong is named, and nothing at all is added.
    let mut wrong = String::from("n,t\n");
    (0..1700).for_each(|n| wrong += &format!("{},\"a\nb\"\n", if n == 1500 { 7 } else { n + 9000 }));
    let error = import(db, name, &wrong, Some(&old)).await.unwrap_err();
    assert!(error.starts_with("Line 3002: "), "{error}");
    let error = import(db, name, "n,t\n6000,a\nsix,b\n", Some(&old)).await.unwrap_err();
    assert_eq!(error, "Line 3: “n” needs a number");
    let error = import(db, name, "n,t\n6000,a\n,b\n", Some(&old)).await.unwrap_err();
    assert_eq!(error, "Line 3: “n” can't be empty");
    assert_eq!(db.count(&old, &[], &never).await, Ok(2502));
    sql_run(db, &format!("DROP TABLE {name}")).await;

    // A new table disappears again when a line does not fit.
    use super::{csv, import};
    let path = std::env::temp_dir().join(format!("{name}-{:?}-new.csv", db.engine()));
    let mut text = String::from("id\n");
    (0..200_000).for_each(|n| text += &format!("{}\n", if n == 199_000 { 5 } else { n }));
    std::fs::write(&path, text).unwrap();
    let scan = csv::scan(&path, csv::detect(&path).unwrap(), &CancellationToken::new()).unwrap();
    let schema = (db.engine() == Engine::Postgres).then(|| "public".to_string());
    let types = [Some(csv::Type::Integer)];
    let (new, columns) = import::new_table(db.engine(), schema, name.into(), &scan, &types, Some(0));
    let import = import::Import {
        path: path.clone(),
        format: scan.format,
        table: Arc::new(new),
        create: true,
        columns,
        stamp: scan.stamp,
    };
    let done = std::sync::atomic::AtomicU64::new(0);
    let start = Instant::now();
    let error = db.import(&import, &done, &CancellationToken::new()).await.unwrap_err();
    timed(&format!("{:?}: import 199,000 rows", db.engine()), start);
    assert!(error.starts_with("Line 199002: "), "{error}");
    let exists = async || db.schema().await.unwrap().tables.iter().any(|t| t.name == *name);
    assert!(!exists().await);
    let cancel = CancellationToken::new();
    tokio::spawn({
        let cancel = cancel.clone();
        async move {
            tokio::time::sleep(Duration::from_millis(60)).await;
            cancel.cancel();
        }
    });
    assert_eq!(db.import(&import, &done, &cancel).await, Err(CANCELLED.to_string()));
    assert!(!exists().await);
    std::fs::remove_file(path).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn sqlite_imports() {
    if std::env::var("SKIBIDI_TEST_SQLITE").is_err() {
        return;
    }
    let path = std::env::temp_dir().join(format!("skibidi-import-{}.db", std::process::id()));
    std::fs::write(&path, "").unwrap();
    let config = ConnectionConfig::sqlite(path.to_string_lossy());
    importing(&Database::connect(config).await.unwrap(), "id integer PRIMARY KEY").await;
    std::fs::remove_file(path).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn postgres_imports() {
    let Some(db) = open("SKIBIDI_TEST_POSTGRES").await else { return };
    importing(&db, "id serial PRIMARY KEY").await;
    // Numbers that only the server gives out otherwise.
    let name = &format!("skibidi_csv_identity_{}", std::process::id());
    let columns = "id int GENERATED ALWAYS AS IDENTITY PRIMARY KEY, n int";
    sql_run(&db, &format!("CREATE TABLE {name} ({columns})")).await;
    let numbered = table(&db.schema().await.unwrap(), name);
    assert_eq!(import(&db, name, "id,n\n7,1\n,2\n9,3\n", Some(&numbered)).await, Ok(3));
    assert_eq!(import(&db, name, "n\n4\n", Some(&numbered)).await, Ok(1));
    assert_eq!(matching(&db, &numbered, by("id", Op::Equals, "10")).await, 1);
    sql_run(&db, &format!("DROP TABLE {name}")).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn mysql_imports() {
    let Some(db) = open("SKIBIDI_TEST_MYSQL").await else { return };
    importing(&db, "id integer PRIMARY KEY AUTO_INCREMENT").await;
    let name = &format!("skibidi_csv_zero_{}", std::process::id());
    sql_run(&db, &format!("CREATE TABLE {name} (id int PRIMARY KEY AUTO_INCREMENT, n int)")).await;
    let numbered = table(&db.schema().await.unwrap(), name);
    assert_eq!(import(&db, name, "id,n\n0,1\n,2\n7,3\n,4\n", Some(&numbered)).await, Ok(4));
    let ids: Vec<_> = all_rows(&db, &numbered).await.into_iter().map(|row| row[0].clone()).collect();
    assert_eq!(ids, ["0", "1", "7", "8"].map(|id| Some(id.to_string())));
    // It could not take back the first row.
    sql_run(&db, &format!("ALTER TABLE {name} ENGINE = MyISAM")).await;
    let error = import(&db, name, "id,n\n10,1\n10,2\n", Some(&numbered)).await.unwrap_err();
    assert!(error.contains("MyISAM"), "{error}");
    assert_eq!(db.count(&numbered, &[], &CancellationToken::new()).await, Ok(4));
    sql_run(&db, &format!("DROP TABLE {name}")).await;
}

fn draft(name: &str, type_name: &str, default: &str, required: bool, key: bool) -> design::Draft {
    let (name, type_name, default) = (name.into(), type_name.into(), default.into());
    design::Draft { origin: None, name, type_name, default, required, key }
}

/// Changes a table and returns it the way it is then.
async fn redesign(
    db: &Database,
    table_name: &str,
    new_name: &str,
    edit: impl FnOnce(&mut Vec<design::Draft>),
) -> Result<Arc<Table>> {
    let old = table(&db.schema().await.unwrap(), table_name);
    let design = design::Design::load(db, old.clone()).await?;
    let mut drafts: Vec<_> = design.columns.iter().map(|c| c.draft.clone()).collect();
    edit(&mut drafts);
    design.check(new_name, &drafts)?;
    let plan = design.plan(old.schema.as_deref(), new_name, &drafts);
    db.carry_out(&design, &plan, &CancellationToken::new())
        .await
        .map_err(|error| format!("{error}\n{}", plan.text()))?;
    // Afterwards there must be nothing left to do.
    let new = table(&db.schema().await.unwrap(), new_name);
    let again = design::Design::load(db, new.clone()).await?;
    let now: Vec<_> = again.columns.iter().map(|c| c.draft.clone()).collect();
    assert!(again.plan(new.schema.as_deref(), new_name, &now).is_empty());
    for (now, wanted) in now.iter().zip(&drafts).filter(|(_, wanted)| wanted.origin.is_some()) {
        assert_eq!((&now.name, now.required), (&wanted.name, wanted.required));
    }
    Ok(new)
}

async fn designing(db: &Database) {
    let engine = db.engine();
    let name = &format!("skibidi_design_{}", std::process::id());
    let other = &format!("skibidi_\"other`'_{}", std::process::id());
    let schema = (engine == Engine::Postgres).then_some("public");
    let never = CancellationToken::new();
    let new = design::Design::new(db);
    let drafts = [
        draft("id", design::key_type(engine), "", true, true),
        draft("a", "varchar(20)", "it's", true, false),
        draft("b", "varchar(20)", "", false, false),
        draft("Odd \"`' n", "integer", "7", false, false),
        draft("at", if engine == Engine::Mysql { "datetime" } else { "timestamp" }, "now()", false, false),
    ];
    let plan = new.plan(schema, name, &drafts);
    db.carry_out(&new, &plan, &never).await.unwrap();
    assert!(db.carry_out(&new, &plan, &never).await.unwrap_err().contains("exists"));
    let made = table(&db.schema().await.unwrap(), name);
    assert!(made.columns[0].auto && made.primary_key().len() == 1);
    let quoted = |text: &str| ident(engine, text);
    let odd = quoted("Odd \"`' n");
    sql_run(db, &format!("INSERT INTO {name} (b) VALUES ('10'), ('20'), (NULL)")).await;
    let rows = all_rows(db, &made).await;
    assert_eq!(rows[0][..4], ["1", "it's", "10", "7"].map(|v| Some(v.to_string())));
    assert!(rows[0][4].is_some());
    sql_run(db, &format!("CREATE INDEX {name}_ix ON {name} ({odd})")).await;

    // Every kind of change in one go, with two columns that trade names.
    let time = if engine == Engine::Sqlite { "DATETIME" } else { "timestamp" };
    let changed = redesign(db, name, name, |d| {
        d[1].name = "b".into();
        d[2].name = "a".into();
        d[2].type_name = "integer".into();
        d[3].required = true;
        d[3].default = "8".into();
        d.remove(4);
        d.push(draft("at", time, "CURRENT_TIMESTAMP", true, false));
        d.push(draft("note", "varchar(30)", "a, b", true, false));
    })
    .await
    .unwrap();
    let names: Vec<_> = changed.columns.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["id", "b", "a", "Odd \"`' n", "at", "note"]);
    assert_eq!(changed.columns[2].kind, Kind::Integer);
    assert!(!changed.columns[3].nullable && changed.columns[2].nullable && changed.columns[0].auto);
    sql_run(db, &format!("INSERT INTO {name} (a) VALUES (30)")).await;
    let rows = all_rows(db, &changed).await;
    let row = |ix: usize| rows[ix].iter().map(|v| v.as_deref()).collect::<Vec<_>>();
    assert_eq!(row(0)[..4], [Some("1"), Some("it's"), Some("10"), Some("7")]);
    assert_eq!(row(2)[2], None);
    assert_eq!(row(3)[..4], [Some("4"), Some("it's"), Some("30"), Some("8")]);
    assert!(rows.iter().all(|row| row[4].is_some() && row[5].as_deref() == Some("a, b")));
    let indexes = db.structure(&changed).await.unwrap().indexes;
    assert!(indexes.iter().any(|ix| ix.name == format!("{name}_ix")));

    // What does not fit changes nothing at all.
    let before = format!("{:?}{:?}", changed.columns, rows);
    let failed = redesign(db, name, other, |d| {
        d[1].name = "zzz".into();
        d.remove(5);
        d[2].required = true;
    });
    let error = failed.await.unwrap_err();
    assert!(!error.contains("skibidi_new"), "{error}");
    if engine != Engine::Sqlite {
        // SQLite does not care about the length.
        assert!(redesign(db, name, name, |d| d[1].type_name = "varchar(2)".into()).await.is_err());
    }
    let now = table(&db.schema().await.unwrap(), name);
    assert_eq!(format!("{:?}{:?}", now.columns, all_rows(db, &now).await), before);

    // Only the name, then only a type, and back to being optional.
    let renamed = redesign(db, name, other, |_| {}).await.unwrap();
    assert_eq!(db.count(&renamed, &[], &never).await, Ok(4));
    let text = redesign(db, other, name, |d| {
        d[2].type_name = "text".into();
        d[3].required = false;
        d[3].default = String::new();
    })
    .await
    .unwrap();
    assert!(text.columns[3].nullable && text.columns[3].default.is_none());
    assert_eq!(all_rows(db, &text).await[0][2].as_deref(), Some("10"));
    sql_run(db, &format!("DROP TABLE {name}")).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn postgres_designs() {
    let Some(db) = open("SKIBIDI_TEST_POSTGRES").await else { return };
    designing(&db).await;
    // Numbers, computed columns, enums, and a view that is in the way.
    let name = &format!("skibidi_special_{}", std::process::id());
    sql_run(&db, &format!("CREATE TYPE {name}_mood AS ENUM ('good', 'bad')")).await;
    sql_run(&db, &format!(
        "CREATE TABLE {name} (id serial PRIMARY KEY, n int DEFAULT 2, twice int GENERATED ALWAYS AS (n * 2) STORED, \
         mood text DEFAULT 'good')"
    )).await;
    sql_run(&db, &format!("INSERT INTO {name} (n) VALUES (1), (2)")).await;
    let new = redesign(&db, name, name, |d| {
        d[0].type_name = "bigint".into();
        d[2].name = "double".into();
        d[3].type_name = format!("{name}_mood");
    })
    .await
    .unwrap();
    sql_run(&db, &format!("INSERT INTO {name} (n) VALUES (5)")).await;
    let rows = all_rows(&db, &new).await;
    assert_eq!(rows[2], ["3", "5", "10", "good"].map(|v| Some(v.to_string())));
    sql_run(&db, &format!("CREATE VIEW {name}_v AS SELECT n FROM {name}")).await;
    let error = redesign(&db, name, name, |d| d[1].type_name = "text".into()).await.unwrap_err();
    assert!(error.contains("used by a view") || error.contains("generated column"), "{error}");
    sql_run(&db, &format!("DROP TABLE {name} CASCADE")).await;
    sql_run(&db, &format!("DROP TYPE {name}_mood")).await;
    // A new type keeps the collation, and never cuts anything off.
    sql_run(&db, &format!("CREATE TABLE {name} (a text COLLATE \"C\", b text[])")).await;
    sql_run(&db, &format!("INSERT INTO {name} VALUES ('abcdef', '{{abcdef}}')")).await;
    redesign(&db, name, name, |d| d[0].type_name = "varchar(9)".into()).await.unwrap();
    let find = format!(
        "SELECT collname FROM pg_collation o JOIN pg_attribute a ON a.attcollation = o.oid \
         WHERE attrelid = '{name}'::regclass AND attname = 'a'"
    );
    let never = CancellationToken::new();
    let (_, rows) = db.fetch(&find, RunOptions::untyped(), &never).await.unwrap();
    assert_eq!(rows.get(0, 0), Some("C"));
    let error = redesign(&db, name, name, |d| d[1].type_name = "varchar(3)[]".into()).await.unwrap_err();
    assert!(error.contains("too long"), "{error}");
    sql_run(&db, &format!("DROP TABLE {name}")).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn mysql_designs() {
    let Some(db) = open("SKIBIDI_TEST_MYSQL").await else { return };
    designing(&db).await;
    // Nothing else about a column may get lost.
    let name = &format!("skibidi_special_{}", std::process::id());
    sql_run(&db, &format!(
        "CREATE TABLE {name} (id int unsigned AUTO_INCREMENT PRIMARY KEY COMMENT 'it''s, (the) key', \
         s varchar(20) CHARACTER SET latin1 COLLATE latin1_bin NOT NULL DEFAULT 'a\\\\b' COMMENT 'DEFAULT 5', \
         at timestamp(3) NULL DEFAULT CURRENT_TIMESTAMP(3) ON UPDATE CURRENT_TIMESTAMP(3), \
         e enum('x,y','NOT NULL') DEFAULT 'x,y', bits bit(3) DEFAULT b'101', u char(36) DEFAULT (uuid()), \
         hid int DEFAULT 3 INVISIBLE, g int GENERATED ALWAYS AS (id_plus + 1) VIRTUAL, id_plus int)"
    )).await;
    let shown = async || {
        let (_, rows) = db
            .fetch(&format!("SHOW CREATE TABLE {name}"), RunOptions::untyped(), &CancellationToken::new())
            .await
            .unwrap();
        rows.get(0, 1).unwrap().to_string()
    };
    let before = shown().await;
    let rename = |suffix: &'static str| {
        move |d: &mut Vec<design::Draft>| {
            // One that another column is computed from can't be renamed.
            for draft in d.iter_mut().filter(|d| !d.name.starts_with("id_plus")) {
                draft.name = match suffix {
                    "" => draft.name.trim_end_matches("_2").to_string(),
                    _ => format!("{}{suffix}", draft.name),
                };
            }
        }
    };
    redesign(&db, name, name, rename("_2")).await.unwrap();
    assert_ne!(shown().await, before);
    redesign(&db, name, name, rename("")).await.unwrap();
    assert_eq!(shown().await, before);
    redesign(&db, name, name, |d| d[1].type_name = "varchar(30)".into()).await.unwrap();
    assert_eq!(shown().await, before.replace("varchar(20)", "varchar(30)"));
    let trigger = format!("CREATE TRIGGER {name}_t BEFORE INSERT ON {name} FOR EACH ROW SET NEW.`hid` = 1");
    sql_run(&db, &trigger).await;
    let error = redesign(&db, name, name, |d| d[6].name = "other".into()).await.unwrap_err();
    assert!(error.contains("uses “hid”"), "{error}");
    redesign(&db, name, name, |d| d[2].name = "other".into()).await.unwrap();
    sql_run(&db, &format!("DROP TABLE {name}")).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn sqlite_with_a_broken_view() {
    let path = std::env::temp_dir().join(format!("skibidi-view-{}.db", std::process::id()));
    std::fs::write(&path, "").unwrap();
    let db = Database::connect(ConnectionConfig::sqlite(path.to_string_lossy())).await.unwrap();
    for statement in [
        "CREATE TABLE a (x int PRIMARY KEY)",
        "CREATE TABLE b (y int REFERENCES c (z))",
        "CREATE TABLE c (z int PRIMARY KEY)",
        "CREATE VIEW good AS SELECT y FROM b",
        "CREATE VIEW \"bad 'one\" AS SELECT x FROM a",
        "DROP TABLE a",
    ] {
        sql_run(&db, statement).await;
    }
    let schema = db.schema().await.unwrap();
    let columns: Vec<_> = schema.tables.iter().map(|t| (&*t.name, t.columns.len())).collect();
    assert_eq!(columns, [("b", 1), ("bad 'one", 0), ("c", 1), ("good", 1)]);
    assert_eq!(schema.links.len(), 1);
    std::fs::remove_file(path).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn sqlite_designs() {
    if std::env::var("SKIBIDI_TEST_SQLITE").is_err() {
        return;
    }
    let path = std::env::temp_dir().join(format!("skibidi-design-{}.db", std::process::id()));
    std::fs::write(&path, "").unwrap();
    let db = &Database::connect(ConnectionConfig::sqlite(path.to_string_lossy())).await.unwrap();
    designing(db).await;
    for statement in [
        "CREATE TABLE o (id INTEGER PRIMARY KEY)",
        "CREATE TABLE \"my t\" (\n  id INTEGER PRIMARY KEY AUTOINCREMENT, -- the, key\n  \
         n int CONSTRAINT c NOT NULL CHECK (n > 0), o int REFERENCES o ON DELETE SET NULL, \
         me int REFERENCES \"my t\"(id), g int AS (n * 2), UNIQUE (n, o)) STRICT",
        "CREATE TABLE child (id int, t int REFERENCES \"my t\"(id) ON DELETE CASCADE)",
        "CREATE TABLE log (n)",
        "CREATE TABLE plain (n int)",
        "CREATE TABLE \"without\" (k text PRIMARY KEY, n int) WITHOUT ROWID",
        "CREATE INDEX i1 ON \"my t\" (n) WHERE n > 1",
        "CREATE TRIGGER tr AFTER INSERT ON \"my t\" BEGIN INSERT INTO log VALUES (new.n); END",
        "CREATE VIEW v AS SELECT n FROM \"my t\"",
        "INSERT INTO o VALUES (1)",
        "INSERT INTO \"my t\" (id, n, o, me) VALUES (1, 5, 1, NULL), (2, 6, 1, 1), (90, 7, NULL, 1)",
        "DELETE FROM \"my t\" WHERE id = 90",
        "INSERT INTO child VALUES (1, 1), (2, 2)",
        "INSERT INTO plain (rowid, n) VALUES (5, 1), (9, 2)",
        "INSERT INTO \"without\" VALUES ('a', 1)",
    ] {
        sql_run(db, statement).await;
    }
    let one = async |statement: &str| {
        let never = CancellationToken::new();
        let (_, rows) = db.fetch(statement, RunOptions::untyped(), &never).await.unwrap();
        rows.get(0, 0).map(str::to_string).unwrap_or_default()
    };
    let new = redesign(db, "my t", "my t", |d| {
        d[1].type_name = "TEXT".into();
        d[1].required = false;
        d[2].required = false;
        d[3].name = "parent".into();
        d.push(draft("at", "TEXT", "now()", true, false));
    });
    // The rule `n > 0` stays, and a text is always more than a number.
    let new = new.await.unwrap();
    assert_eq!(all_rows(db, &new).await[1][..5], [Some("2"), Some("6"), Some("1"), Some("1"), Some("12")].map(|v| v.map(str::to_string)));
    let text = one("SELECT sql FROM sqlite_schema WHERE name = 'my t'").await;
    for part in ["CHECK (n > 0)", "AUTOINCREMENT, -- the, key", "UNIQUE (n, o)) STRICT", "REFERENCES \"my t\"(id)", "ON DELETE SET NULL"] {
        assert!(text.contains(part), "{text}");
    }
    // Everything around it still works.
    assert_eq!(one("SELECT count(*) FROM child").await, "2");
    assert_eq!(one("SELECT count(*) FROM v").await, "2");
    assert_eq!(one("SELECT count(*) FROM sqlite_schema WHERE name IN ('i1', 'tr') AND tbl_name = 'my t'").await, "2");
    assert_eq!(one("SELECT sql FROM sqlite_schema WHERE name = 'child'").await, "CREATE TABLE child (id int, t int REFERENCES \"my t\"(id) ON DELETE CASCADE)");
    sql_run(db, "INSERT INTO \"my t\" (n) VALUES ('8')").await;
    assert_eq!(one("SELECT max(id) FROM \"my t\"").await, "91");
    assert_eq!(one("SELECT count(*) FROM log").await, "4");
    sql_run(db, "DELETE FROM \"my t\" WHERE id = 2").await;
    assert_eq!(one("SELECT count(*) FROM child").await, "1");

    sql_run(db, "CREATE INDEX \"i 2\" ON child (id)").await;
    let error = redesign(db, "child", "child", |d| drop(d.remove(0))).await.unwrap_err();
    assert!(error.contains("DROP INDEX \"i 2\";"), "{error}");
    redesign(db, "plain", "simple", |d| d[0].default = "3".into()).await.unwrap();
    assert_eq!(one("SELECT group_concat(rowid) FROM simple").await, "5,9");
    redesign(db, "without", "without", |d| d[1].type_name = "TEXT".into()).await.unwrap();
    assert!(one("SELECT sql FROM sqlite_schema WHERE name = 'without'").await.ends_with("WITHOUT ROWID"));

    // A foreign key that is wrong in itself, somewhere else, is no obstacle.
    sql_run(db, "CREATE TABLE wrong (n int REFERENCES o (gone))").await;
    sql_run(db, "CREATE TABLE codes (key text UNIQUE ON CONFLICT REPLACE)").await;
    sql_run(db, "INSERT INTO codes VALUES ('1'), ('01')").await;
    let error = redesign(db, "codes", "codes", |d| d[0].type_name = "INTEGER".into()).await.unwrap_err();
    assert!(error.contains("UNIQUE"), "{error}");
    assert_eq!(one("SELECT count(*) FROM codes").await, "2");
    redesign(db, "codes", "Codes", |d| d[0].type_name = "BLOB".into()).await.unwrap();
    assert_eq!(one("SELECT count(*) FROM pragma_integrity_check WHERE integrity_check = 'ok'").await, "1");
    assert_eq!(one("SELECT count(*) FROM sqlite_schema WHERE name LIKE 'skibidi%'").await, "0");
    std::fs::remove_file(path).unwrap();
}

/// A tab with queries, and what its last statement returned.
struct Tab {
    config: ConnectionConfig,
    session: Session,
    rows: Vec<Vec<Option<String>>>,
}

impl Tab {
    fn new(config: &ConnectionConfig) -> Self {
        Self { config: config.clone(), session: Session::default(), rows: Vec::new() }
    }

    async fn run_with(&mut self, statement: &str, max_rows: usize, cancel_after: u64) -> Result<Done> {
        let cancel = CancellationToken::new();
        let stop = cancel.clone();
        let timer = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(cancel_after)).await;
            stop.cancel();
        });
        let rows = &mut self.rows;
        rows.clear();
        let options = RunOptions { max_rows, ..Default::default() };
        let mut sink = |event| {
            if let Event::Rows(chunk) = event {
                let cell = |row, col| chunk.get(row, col).map(str::to_string);
                rows.extend((0..chunk.len()).map(|r| (0..chunk.width()).map(|c| cell(r, c)).collect()));
            }
        };
        let run = self.session.run(&self.config, statement, &options, &cancel, &mut sink);
        let result = tokio::time::timeout(Duration::from_secs(60), run).await.expect("it hangs");
        timer.abort();
        result
    }

    async fn run(&mut self, statement: &str) -> Result<Done> {
        self.run_with(statement, usize::MAX, 60_000).await
    }

    async fn value(&mut self, statement: &str) -> String {
        self.run(statement).await.unwrap();
        self.rows[0][0].clone().unwrap_or_default()
    }

    async fn fails(&mut self, statement: &str, message: &str) {
        let error = self.run(statement).await.unwrap_err();
        assert!(error.contains(message), "{statement}: {error}");
    }
}

/// Passes on what comes in, until `frozen` is set.
async fn proxy(config: &ConnectionConfig, frozen: Arc<std::sync::atomic::AtomicBool>) -> ConnectionConfig {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let target = (config.host.clone(), config.port);
    tokio::spawn(async move {
        while let Ok((client, _)) = listener.accept().await {
            let server = tokio::net::TcpStream::connect(target.clone()).await.unwrap();
            let (from_client, to_client) = client.into_split();
            let (from_server, to_server) = server.into_split();
            for (mut from, mut to) in [(from_client, to_server), (from_server, to_client)] {
                let frozen = frozen.clone();
                tokio::spawn(async move {
                    let mut buffer = vec![0; 65536];
                    while let Ok(len @ 1..) = from.read(&mut buffer).await {
                        while frozen.load(std::sync::atomic::Ordering::Relaxed) {
                            tokio::time::sleep(Duration::from_millis(50)).await;
                        }
                        if to.write_all(&buffer[..len]).await.is_err() {
                            break;
                        }
                    }
                });
            }
        }
    });
    ConnectionConfig { host: "127.0.0.1".into(), port, ssl: SslMode::Disable, ..config.clone() }
}

/// What PostgreSQL and MySQL have in common. `kill` ends a connection, whose
/// number `id` tells, and `slow` takes many seconds.
async fn sessions(db: &Database, id: &str, kill: &str, slow: &str) {
    let mut tab = Tab::new(&db.config);
    let mut other = Tab::new(&db.config);
    let count = "SELECT count(*) FROM skibidi_tab";
    tab.run("DROP TABLE IF EXISTS skibidi_tab").await.unwrap();
    tab.run("CREATE TABLE skibidi_tab (id int PRIMARY KEY, v int)").await.unwrap();

    // One transaction over several runs.
    tab.run("BEGIN").await.unwrap();
    tab.run("INSERT INTO skibidi_tab VALUES (1, 0)").await.unwrap();
    assert!(tab.session.in_transaction());
    assert_eq!(other.value(count).await, "0");
    tab.run("COMMIT").await.unwrap();
    assert!(!tab.session.in_transaction());
    assert_eq!(other.value(count).await, "1");

    // Nothing goes on outside of a transaction that was lost.
    let kill_tab = async |tab: &mut Tab, other: &mut Tab| {
        let id = tab.value(id).await;
        other.run(&format!("{kill}({id})").replace("KILL(", "KILL (")).await.unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
    };
    tab.run("BEGIN").await.unwrap();
    tab.run("INSERT INTO skibidi_tab VALUES (2, 0)").await.unwrap();
    kill_tab(&mut tab, &mut other).await;
    tab.fails("INSERT INTO skibidi_tab VALUES (3, 0)", "the open transaction was rolled back").await;
    assert!(!tab.session.in_transaction());
    assert_eq!(tab.value(count).await, "1");

    // Settings are not lost silently either.
    tab.run("CREATE TEMPORARY TABLE skibidi_temporary (a int)").await.unwrap();
    kill_tab(&mut tab, &mut other).await;
    tab.fails(count, "settings and temporary tables").await;
    assert_eq!(tab.value(count).await, "1");

    // Cancelled while it runs, and the tab goes on.
    assert_eq!(tab.run_with(slow, usize::MAX, 300).await, Err(CANCELLED.into()));
    assert_eq!(tab.value(count).await, "1");

    // The server does not answer any more.
    let frozen = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut far = Tab::new(&proxy(&db.config, frozen.clone()).await);
    assert_eq!(far.value(count).await, "1");
    frozen.store(true, std::sync::atomic::Ordering::Relaxed);
    let start = Instant::now();
    let error = far.run_with("UPDATE skibidi_tab SET v = 0", usize::MAX, 200).await.unwrap_err();
    assert!(error.contains("did not react") && error.contains("not known"), "{error}");
    assert!(start.elapsed() < Duration::from_secs(8));
    frozen.store(false, std::sync::atomic::Ordering::Relaxed);
    assert_eq!(far.value(count).await, "1");
    tab.run("DROP TABLE skibidi_tab").await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn postgres_sessions() {
    let Some(db) = open("SKIBIDI_TEST_POSTGRES").await else { return };
    sessions(&db, "SELECT pg_backend_pid()", "SELECT pg_terminate_backend", "SELECT pg_sleep(30)").await;

    let mut tab = Tab::new(&db.config);
    tab.run("DROP TABLE IF EXISTS skibidi_tab2").await.unwrap();
    tab.run("CREATE TABLE skibidi_tab2 (id int PRIMARY KEY, v text)").await.unwrap();
    let insert = "INSERT INTO skibidi_tab2 SELECT n, repeat('x', 200) FROM generate_series(1, 100000) n RETURNING *";
    // Too many rows to show, but all of them are there.
    let done = tab.run_with(insert, 10, 60_000).await.unwrap();
    assert_eq!((done.truncated, tab.rows.len()), (true, 10));
    assert_eq!(tab.value("SELECT count(*) FROM skibidi_tab2").await, "100000");

    // A failed transaction can't be committed.
    tab.run("BEGIN").await.unwrap();
    tab.run("DELETE FROM skibidi_tab2").await.unwrap();
    tab.fails("SELECT 1 / 0", "division by zero").await;
    assert!(tab.session.in_transaction());
    tab.fails("COMMIT", "nothing could be committed").await;
    assert!(!tab.session.in_transaction());
    // Neither can one that fails while it is committed.
    tab.run("ALTER TABLE skibidi_tab2 ADD u int UNIQUE DEFERRABLE INITIALLY DEFERRED").await.unwrap();
    tab.run("BEGIN").await.unwrap();
    tab.run("UPDATE skibidi_tab2 SET u = 1").await.unwrap();
    tab.fails("COMMIT", "is closed").await;
    assert!(!tab.session.in_transaction());

    for copy in ["COPY skibidi_tab2 FROM STDIN", "COPY skibidi_tab2 TO STDOUT"] {
        tab.fails(copy, "Import CSV").await;
        assert_eq!(tab.value("SELECT 1").await, "1");
    }
    tab.run("DROP TABLE skibidi_tab2").await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn mysql_sessions() {
    let Some(db) = open("SKIBIDI_TEST_MYSQL").await else { return };
    sessions(&db, "SELECT connection_id()", "KILL", "SELECT count(*), sleep(30)").await;

    let mut tab = Tab::new(&db.config);
    for statement in [
        "DROP TABLE IF EXISTS skibidi_tab2",
        "CREATE TABLE skibidi_tab2 (id int PRIMARY KEY, v int)",
        "INSERT INTO skibidi_tab2 VALUES (1, 0), (2, 0)",
        "DROP PROCEDURE IF EXISTS skibidi_fails",
        "CREATE PROCEDURE skibidi_fails() BEGIN SELECT 1; SELECT 2; INSERT INTO skibidi_tab2 VALUES (1, 1); END",
        "DROP PROCEDURE IF EXISTS skibidi_long",
        "CREATE PROCEDURE skibidi_long() BEGIN SELECT a.column_name FROM information_schema.columns a, \
         information_schema.columns b LIMIT 200000; UPDATE skibidi_tab2 SET v = 7; SELECT 3; END",
    ] {
        tab.run(statement).await.unwrap();
    }
    // What a procedure does after its first result counts as well.
    tab.fails("CALL skibidi_fails()", "Duplicate entry").await;
    let done = tab.run_with("CALL skibidi_long()", 10, 60_000).await.unwrap();
    assert_eq!((done.truncated, done.more_results, tab.rows.len()), (true, true, 10));
    assert_eq!(tab.value("SELECT v FROM skibidi_tab2").await, "7");

    // Creating a table ends the transaction.
    tab.run("BEGIN").await.unwrap();
    tab.run("SELECT * FROM skibidi_tab2").await.unwrap();
    assert!(tab.session.in_transaction());
    tab.fails("SELECT nothing", "Unknown column").await;
    assert!(tab.session.in_transaction());
    tab.run("CREATE TABLE IF NOT EXISTS skibidi_tab2 (id int)").await.unwrap();
    assert!(!tab.session.in_transaction());
    for drop in ["PROCEDURE skibidi_fails", "PROCEDURE skibidi_long", "TABLE skibidi_tab2"] {
        tab.run(&format!("DROP {drop}")).await.unwrap();
    }
}

/// Reads a table in all the ways the grid can, and compares that with all of
/// its rows. `shuffle` is SQL that gives different texts in no useful order.
async fn check_pages(db: &Database, table: &Arc<Table>, filters: &[Filter]) -> Vec<String> {
    const LIMIT: u64 = 40;
    let never = CancellationToken::new();
    let engine = db.engine();
    let mut problems = Vec::new();
    let width = table.columns.len();
    let lines = |chunk: &Chunk| -> Vec<Vec<Option<String>>> {
        (0..chunk.len())
            .map(|row| (0..width).map(|col| chunk.get(row, col).map(str::to_string)).collect())
            .collect()
    };
    let total = db.count(table, filters, &never).await.unwrap();
    let all = PageRequest { filters: filters.to_vec(), limit: total + 1, ..request(table, 0) };
    let mut all = lines(&db.page(all, &never).await.unwrap());
    assert_eq!(all.len() as u64, total);
    all.sort();
    let mut sorts = vec![None];
    for column in &table.columns {
        for descending in [false, true] {
            sorts.push(Some(Sort { column: column.name.clone(), descending }));
        }
    }
    for sort in sorts {
        let label = format!("{engine:?} {} {filters:?} {sort:?}", table.name);
        let base = PageRequest { filters: filters.to_vec(), sort: sort.clone(), limit: LIMIT, ..request(table, 0) };
        let mut pages = Vec::new();
        for page in 0..total.div_ceil(LIMIT) {
            let request = PageRequest { offset: page * LIMIT, ..base.clone() };
            match db.page(request, &never).await {
                Ok(page) => pages.push(page),
                Err(error) => {
                    problems.push(format!("{label}: {error}"));
                    break;
                }
            }
        }
        if (pages.len() as u64) < total.div_ceil(LIMIT) {
            continue;
        }
        let mut found: Vec<_> = pages.iter().flat_map(lines).collect();
        found.sort();
        if found != all {
            let missing = all.iter().filter(|row| !found.contains(row)).count();
            problems.push(format!("{label}: pages leave out {missing} of {total} rows"));
            continue;
        }
        let keyed = has_key(engine, table, sort.as_ref());
        for (ix, expected) in pages.iter().enumerate() {
            let known = PageRequest { offset: ix as u64 * LIMIT, total: Some(total), ..base.clone() };
            let anchors = (0..pages.len()).filter(|_| keyed).map(Some);
            for from in std::iter::once(None).chain(anchors) {
                let anchor = from.and_then(|from| {
                    let key = pages[from].get(0, pages[from].width() - 1)?.to_string();
                    Some(Anchor { row: from as u64 * LIMIT, key })
                });
                let request = PageRequest { anchor, ..known.clone() };
                let sql = page(engine, &request).sql;
                match db.page(request, &never).await {
                    Ok(page) if lines(&page) == lines(expected) => {}
                    Ok(_) => problems.push(format!("{label}: page {ix} from {from:?} differs: {sql}")),
                    Err(error) => problems.push(format!("{label}: page {ix} from {from:?}: {error}")),
                }
            }
        }
    }
    problems
}

/// Whatever the key, the order and the way to a page, no row may be left out
/// or shown twice.
async fn right_rows(db: &Database, types: &[(&str, &str)]) {
    let id = format!("skibidi_rows_{}", std::process::id());
    let engine = db.engine();
    let series = "WITH RECURSIVE s(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM s WHERE i < 730)";
    let text = match engine {
        Engine::Mysql => "concat(char(65 + i % 3 + 32 * (i % 2)), i * 7919 % 730)",
        Engine::Postgres => "chr(65 + i % 3 + 32 * (i % 2)) || (i * 7919 % 730)",
        Engine::Sqlite => "char(65 + i % 3 + 32 * (i % 2)) || (i * 7919 % 730)",
    };
    // Nothing in `n` and `g` tells rows apart, and both can be NULL.
    let columns = "n int, g varchar(20), other int";
    let values = "CASE WHEN i % 5 > 0 THEN i % 7 END, \
                  CASE i % 4 WHEN 0 THEN NULL WHEN 1 THEN 'same' WHEN 2 THEN 'SAME' ELSE '' END, i * 31 % 730";
    let mut tables: Vec<(String, String, String)> = vec![
        ("nokey".into(), columns.into(), values.into()),
        ("number".into(), format!("id int PRIMARY KEY, {columns}"), format!("i * 7919 % 730 - 300, {values}")),
        (
            "composite".into(),
            format!("a varchar(9) NOT NULL, b int NOT NULL, {columns}, PRIMARY KEY (b, a)"),
            format!("{text}, i % 9, {values}"),
        ),
    ];
    for (ix, (type_name, value)) in types.iter().enumerate() {
        let value = value.replace("TEXT", text);
        tables.push((
            format!("key{ix}"),
            format!("id {type_name}, {columns}"),
            format!("{value}, {values}"),
        ));
    }
    let mut problems = Vec::new();
    let mut names = Vec::new();
    for (name, columns, values) in &tables {
        let name = format!("{id}_{name}");
        let (columns, tail) = match columns.strip_suffix(", other int").filter(|_| columns.contains("WITHOUT")) {
            Some(_) => (columns.replace(" WITHOUT ROWID", ""), " WITHOUT ROWID"),
            None => (columns.clone(), ""),
        };
        db.execute(&format!("CREATE TABLE {name} ({columns}){tail}")).await.unwrap();
        let insert = match engine {
            Engine::Mysql => format!("INSERT INTO {name} {series} SELECT {values} FROM s"),
            _ => format!("{series} INSERT INTO {name} SELECT {values} FROM s"),
        };
        db.execute(&insert).await.unwrap_or_else(|e| panic!("{insert}: {e}"));
        names.push(name);
    }
    let view = format!("{id}_view");
    db.execute(&format!("CREATE VIEW {view} AS SELECT * FROM {id}_nokey")).await.unwrap();
    let schema = db.schema().await.unwrap();
    for name in names.iter().chain([&view]) {
        let table = table(&schema, name);
        problems.extend(check_pages(db, &table, &[]).await);
        let filters = [by("n", Op::IsNotNull, ""), Filter::Search("same".into())];
        problems.extend(check_pages(db, &table, &filters).await);
    }
    db.execute(&format!("DROP VIEW {view}")).await.unwrap();
    for name in names {
        db.execute(&format!("DROP TABLE {name}")).await.unwrap();
    }
    assert!(problems.is_empty(), "{} problems:\n{}", problems.len(), problems[..problems.len().min(12)].join("\n"));
}

#[tokio::test(flavor = "multi_thread")]
async fn sqlite_shows_the_right_rows() {
    let path = std::env::temp_dir().join(format!("skibidi_pages_{}.db", std::process::id()));
    std::fs::write(&path, "").unwrap();
    let db = Database::connect(ConnectionConfig::sqlite(path.to_str().unwrap())).await.unwrap();
    right_rows(&db, &[
        ("text PRIMARY KEY", "TEXT"),
        ("text PRIMARY KEY WITHOUT ROWID", "TEXT"),
        ("text COLLATE nocase PRIMARY KEY WITHOUT ROWID", "TEXT"),
        ("int PRIMARY KEY WITHOUT ROWID", "CASE i % 3 WHEN 0 THEN 'x' || i WHEN 1 THEN i / 2.0 + 0.25 ELSE i END"),
        ("PRIMARY KEY WITHOUT ROWID", "CASE i % 3 WHEN 0 THEN 'x' || i WHEN 1 THEN CAST(i AS blob) ELSE i END"),
        ("text PRIMARY KEY WITHOUT ROWID", "CASE i % 2 WHEN 0 THEN 'x' || i ELSE CAST(i AS blob) END"),
        // This one is no name for the row number, and can be NULL.
        ("integer PRIMARY KEY DESC", "CASE WHEN i % 3 > 0 THEN i END"),
    ])
    .await;
    std::fs::remove_file(path).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn postgres_shows_the_right_rows() {
    let Some(db) = open("SKIBIDI_TEST_POSTGRES").await else { return };
    // Not a number, whatever the name may suggest.
    let kind = format!("printer_{}", std::process::id());
    let labels: Vec<_> = (1..=730).map(|i| format!("'v{}'", i * 7919 % 730)).collect();
    db.execute(&format!("CREATE TYPE {kind} AS ENUM ({})", labels.join(", "))).await.unwrap();
    let (key, value) = (format!("{kind} PRIMARY KEY"), format!("('v' || i % 730)::{kind}"));
    right_rows(&db, &[
        ("text PRIMARY KEY", "TEXT"),
        ("text COLLATE \"C\" PRIMARY KEY", "TEXT"),
        ("char(12) PRIMARY KEY", "TEXT"),
        ("uuid PRIMARY KEY", "md5(i::text)::uuid"),
        ("numeric PRIMARY KEY", "i / 7.0"),
        ("timestamptz PRIMARY KEY", "'2020-01-01'::timestamptz + i * interval '7 hours'"),
        ("json", "json_build_object('a', i % 9)"),
        ("point", "point(i % 9, 1)"),
        ("xml", "xmlelement(name a, i % 9)"),
        (&key, &value),
    ])
    .await;
    db.execute(&format!("DROP TYPE {kind}")).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn mysql_shows_the_right_rows() {
    let Some(db) = open("SKIBIDI_TEST_MYSQL").await else { return };
    let labels: Vec<_> = (1..=730).map(|i| format!("'v{}'", i * 7919 % 730)).collect();
    let choice = format!("enum({}) PRIMARY KEY", labels.join(", "));
    right_rows(&db, &[
        ("varchar(20) PRIMARY KEY", "TEXT"),
        ("varchar(20) COLLATE utf8mb4_bin PRIMARY KEY", "TEXT"),
        ("varchar(20) CHARACTER SET latin1 PRIMARY KEY", "concat(char(192 + i % 40 using latin1), i)"),
        ("bigint unsigned PRIMARY KEY", "18446744073709551615 - i"),
        ("varbinary(16) PRIMARY KEY", "unhex(md5(i))"),
        ("datetime PRIMARY KEY", "'2020-01-01' + interval i * 7 hour"),
        ("json", "json_object('a', i % 9)"),
        ("float", "i % 9 / 7"),
        ("geometry", "point(i % 9, 1)"),
        (&choice, "concat('v', i % 730)"),
    ])
    .await;
}

/// Filtering by the value of a cell has to find that cell, and leaving it out
/// has to show all others.
async fn filtering_by_cells(db: &Database, columns: &str, rows: &[&str]) {
    let name = format!("skibidi_cells_{}", std::process::id());
    db.execute(&format!("CREATE TABLE {name} (id int PRIMARY KEY, {columns})")).await.unwrap();
    for (ix, row) in rows.iter().enumerate() {
        db.execute(&format!("INSERT INTO {name} VALUES ({ix}, {row})")).await.unwrap_or_else(|e| panic!("{row}: {e}"));
    }
    let never = CancellationToken::new();
    let table = table(&db.schema().await.unwrap(), &name);
    let page = db.page(request(&table, 0), &never).await.unwrap();
    let mut problems = Vec::new();
    for (col, column) in table.columns.iter().enumerate() {
        for row in 0..rows.len() {
            let value = page.get(row, col);
            let ops = if value.is_some() { [Op::Equals, Op::NotEquals] } else { [Op::IsNull, Op::IsNotNull] };
            for op in ops {
                let filter = by(&column.name, op, value.unwrap_or(""));
                let request = PageRequest { filters: vec![filter], ..request(&table, 0) };
                let found = db.page(request, &never).await.map(|page| self::column(&page, 0));
                let excluded = matches!(op, Op::NotEquals | Op::IsNotNull);
                let expected: Vec<_> = (0..rows.len())
                    .filter(|other| (page.get(*other, col) == value) != excluded)
                    .map(|other| Some(other.to_string()))
                    .collect();
                if found.as_ref() != Ok(&expected) {
                    problems.push(format!("{} {op:?} {value:?}: {found:?}", column.type_name));
                }
            }
        }
    }
    db.execute(&format!("DROP TABLE {name}")).await.unwrap();
    assert!(problems.is_empty(), "{:?}:\n{}", db.engine(), problems.join("\n"));
}

#[tokio::test(flavor = "multi_thread")]
async fn sqlite_filters_by_cells() {
    let path = std::env::temp_dir().join(format!("skibidi_cells_{}.db", std::process::id()));
    std::fs::write(&path, "").unwrap();
    let db = Database::connect(ConnectionConfig::sqlite(path.to_str().unwrap())).await.unwrap();
    let values = [
        "NULL", "''", "'a'", "'A'", "'O''Neil \\ % _ -- ;'", "5", "'5'", "'05'", "5.5", "'5.5'", "-0.1", "1e20",
        "1e-7", "9e999", "-9e999", "9223372036854775807", "x''", "x'00ff'", "'0x00ff'", "'line' || char(10)",
        "'a' || char(0) || 'b'", "'2020-01-02'",
    ];
    for column in ["v", "v text", "v int", "v real", "v blob", "v datetime", "v json", "v boolean"] {
        // What looks the same can't be told apart.
        let mixed = matches!(column, "v" | "v blob" | "v json");
        let same = |v: &&&str| !mixed || !["'5'", "'5.5'", "'0x00ff'"].contains(*v);
        let same = |v: &&&str| same(v) && !(column == "v text" && ["'5'", "'5.5'", "'0x00ff'"].contains(*v));
        let values: Vec<_> = values.iter().filter(same).copied().collect();
        filtering_by_cells(&db, column, &values).await;
        filtering_by_cells(&db, column, &["'5'", "'5.5'", "'0x00ff'", "'x'", "NULL"]).await;
    }
    std::fs::remove_file(path).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn postgres_filters_by_cells() {
    let Some(db) = open("SKIBIDI_TEST_POSTGRES").await else { return };
    let columns = "a real, b float8, c numeric, d text, e char(5), f bytea, g json, h jsonb, i date, j timestamptz, \
                   k interval, l bool, m point, n xml, o text[], p int4range, q inet, r bit(3), s money, t box, \
                   u uuid, v json[], w time, x name, y tsvector, z polygon";
    filtering_by_cells(&db, columns, &[
        "0.1, 0.1, 0.10, 'O''Neil \\ %', 'ab', '\\x00ff', '{\"a\": 1.50}', '{\"a\": 1.50}', '2020-01-02', \
         '2020-01-02 03:04:05.678+06', '1 mon -2 days 03:04:05', true, '(1,2)', '<a>1</a>', '{a,\"b c\",NULL}', \
         '[1,5)', '10.0.0.0/8', '101', '12.50', '(1,1),(0,0)', 'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11', \
         array['{}'::json], '01:02:03.5', 'n', 'a b', '((0,0),(1,1))'",
        "'nan', 'inf', 'nan', '', '', '', '[]', '[]', 'infinity', '-infinity', '0', false, '(0,0)', '', '{}', 'empty', \
         '::1', '000', '-1', '(3,3),(2,2)', 'b0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11', '{}', '00:00', '', '', '((5,5))'",
        "1e20, 1e-300, 123456789012345678901234567890.123, E'a\\nb', 'x', 'abc', '\"x\"', 'null', '0044-03-15 BC', \
         '2020-07-01', '-1 day', NULL, NULL, NULL, NULL, '(,)', '10.0.0.1', '111', '0', NULL, NULL, NULL, NULL, NULL, \
         NULL, NULL",
        "NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, \
         NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL",
    ])
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn mysql_filters_by_cells() {
    let Some(db) = open("SKIBIDI_TEST_MYSQL").await else { return };
    let columns = "a float, b double, c decimal(30,10), d text, e char(5), f varbinary(9), g json, h bit(9), i date, \
                   j timestamp null, k time, l tinyint(1), m geometry, n enum('a', 'B', ''), o set('x', 'y'), p blob, \
                   q year, r binary(3), s varchar(9) CHARACTER SET latin1, t bigint unsigned";
    let insert = [
        "0.1, 0.1, 0.1, 'O''Neil \\\\ % \"', 'ab', x'00ff', '{\"a\": 1.50, \"b\": \"x\\\\ny\"}', b'101', '2020-01-02', \
         '2020-01-02 03:04:05', '-12:00:01', 1, point(1, 2), 'B', 'x,y', 'abc', 2001, 'a', 'é', 18446744073709551615",
        "1e20, 1e-300, 12345678901234567890.123, '', '', '', '[]', 0, '9999-12-31', '2020-07-01', '00:00:00', 0, \
         point(0, 0), 'a', '', '', 1901, '', '', 0",
        "16777216, 1e300, -1, 'line\\n', 'x', 'abc', '\"x\"', 511, NULL, NULL, '838:59:59', NULL, NULL, '', 'y', x'ff', \
         NULL, x'ffffff', 'x', NULL",
        "NULL, NULL, NULL, NULL, NULL, NULL, 'null', NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, \
         NULL, NULL",
    ];
    filtering_by_cells(&db, columns, &insert).await;
    // From a time when the server was less strict.
    let mut conn = Conn::open(&db.config).await.unwrap();
    let never = CancellationToken::new();
    for sql in [
        "DROP TABLE IF EXISTS skibidi_zero",
        "SET SESSION sql_mode = ''",
        "CREATE TABLE skibidi_zero (d date, t datetime)",
        "INSERT INTO skibidi_zero VALUES ('0000-00-00', '0000-00-00'), ('2020-00-00', '2020-01-02')",
    ] {
        conn.run(sql, &RunOptions::untyped(), &never, &mut |_| {}).await.unwrap();
    }
    let zero = table(&db.schema().await.unwrap(), "skibidi_zero");
    assert_eq!(matching(&db, &zero, by("d", Op::Equals, "0000-00-00")).await, 1);
    assert_eq!(matching(&db, &zero, by("d", Op::Equals, "2020-00-00")).await, 1);
    assert_eq!(matching(&db, &zero, by("t", Op::NotEquals, "0000-00-00 00:00:00")).await, 1);
    db.execute("DROP TABLE skibidi_zero").await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn postgres_shows_the_real_keys() {
    let Some(db) = open("SKIBIDI_TEST_POSTGRES").await else { return };
    let name = format!("skibidi_keys_{}", std::process::id());
    let sql = format!("CREATE TABLE {name} (a int, b int, c int, PRIMARY KEY (c, a) INCLUDE (b))");
    db.execute(&sql).await.unwrap();
    db.execute(&format!("CREATE UNIQUE INDEX ON {name} (b, lower(c::text)) WHERE a > 5")).await.unwrap();
    let keys = table(&db.schema().await.unwrap(), &name);
    assert_eq!(keys.columns.iter().map(|c| c.primary).collect::<Vec<_>>(), [Some(2), None, Some(1)]);
    let indexes = db.structure(&keys).await.unwrap().indexes;
    let indexes: Vec<_> = indexes.iter().map(|index| index.columns.as_str()).collect();
    assert_eq!(indexes, ["c, a", "b, lower(c::text) WHERE (a > 5)"]);
    db.execute(&format!("DROP TABLE {name}")).await.unwrap();
}

/// As many columns as there can be, next to the row number of SQLite, and none at all.
#[tokio::test(flavor = "multi_thread")]
async fn very_wide_and_empty_tables() {
    let path = std::env::temp_dir().join(format!("skibidi_wide_{}.db", std::process::id()));
    std::fs::write(&path, "").unwrap();
    let sqlite = ConnectionConfig::sqlite(path.to_str().unwrap());
    let mut all = vec![(Database::connect(sqlite).await.unwrap(), 1999)];
    all.extend(open("SKIBIDI_TEST_POSTGRES").await.map(|db| (db, 1600)));
    all.extend(open("SKIBIDI_TEST_MYSQL").await.map(|db| (db, 1000)));
    for (db, count) in all {
        let engine = db.engine();
        let name = format!("skibidi_wide_{}", std::process::id());
        let columns: Vec<_> = (0..count).map(|ix| format!("c{ix} int")).collect();
        db.execute(&format!("CREATE TABLE {name} ({})", columns.join(", "))).await.unwrap();
        db.execute(&format!("INSERT INTO {name} (c0, c{}) VALUES (1, 77), (2, 5)", count - 1)).await.unwrap();
        let wide = table(&db.schema().await.unwrap(), &name);
        assert_eq!(matching(&db, &wide, Filter::Search("77".into())).await, 1);
        let sort = Some(Sort { column: "c0".into(), descending: true });
        let page = db.page(PageRequest { sort, ..request(&wide, 0) }, &CancellationToken::new()).await;
        assert_eq!(page.unwrap().get(1, count - 1), Some("77"), "{engine:?}");
        db.execute(&format!("DROP TABLE {name}")).await.unwrap();
        if engine == Engine::Postgres {
            db.execute(&format!("CREATE TABLE {name} ()")).await.unwrap();
            db.execute(&format!("INSERT INTO {name} DEFAULT VALUES")).await.unwrap();
            let empty = table(&db.schema().await.unwrap(), &name);
            let page = db.page(request(&empty, 0), &CancellationToken::new()).await.unwrap();
            assert_eq!((page.len(), page.width()), (1, 0));
            db.execute(&format!("DROP TABLE {name}")).await.unwrap();
        }
    }
    std::fs::remove_file(path).unwrap();
}
