//! Tables, columns, indexes and foreign keys.

use super::{CancellationToken, Chunk, Database, Engine, Kind, Result, RunOptions, sql};
use std::{collections::HashMap, sync::Arc};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TableKind {
    Table,
    View,
}

#[derive(Clone, Debug)]
pub struct Column {
    pub name: String,
    pub type_name: String,
    pub kind: Kind,
    pub nullable: bool,
    pub default: Option<String>,
    /// The database numbers or computes it, so a new row leaves it out.
    pub auto: bool,
    /// Position in the primary key, starting at 1.
    pub primary: Option<u32>,
    /// The only values an enum allows.
    pub choices: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct Table {
    /// `None` when the engine has no schemas or only one is shown.
    pub schema: Option<String>,
    pub name: String,
    pub kind: TableKind,
    pub columns: Vec<Column>,
    /// Row count according to the server's statistics.
    pub estimate: Option<u64>,
    /// The rows have a hidden number: `rowid` in SQLite, `ctid` in PostgreSQL.
    pub has_rowid: bool,
}

impl Table {
    pub fn primary_key(&self) -> Vec<&Column> {
        let mut columns: Vec<_> = self.columns.iter().filter(|c| c.primary.is_some()).collect();
        columns.sort_by_key(|c| c.primary);
        columns
    }

    pub fn same_as(&self, other: &Table) -> bool {
        self.schema == other.schema && self.name == other.name
    }
}

/// A foreign key, with columns by their position in the tables.
#[derive(Clone, Debug)]
pub struct Link {
    pub from: Arc<Table>,
    pub columns: Vec<usize>,
    pub to: Arc<Table>,
    pub to_columns: Vec<usize>,
}

#[derive(Clone, Debug, Default)]
pub struct Schema {
    /// Sorted by schema, then name. Internal schemas come last.
    pub tables: Vec<Arc<Table>>,
    /// Every schema in the order of `tables`, also those without tables.
    /// Empty when tables aren't grouped by schema.
    pub schemas: Vec<String>,
    /// Databases on the same server, the server's own ones last.
    pub databases: Vec<String>,
    /// Databases that don't accept connections, like `template0`.
    pub closed: Vec<String>,
    pub links: Vec<Link>,
}

#[derive(Clone, Debug)]
pub struct Index {
    pub name: String,
    pub unique: bool,
    pub columns: String,
}

#[derive(Clone, Debug)]
pub struct ForeignKey {
    pub columns: String,
    pub references: String,
}

#[derive(Clone, Debug, Default)]
pub struct Structure {
    pub indexes: Vec<Index>,
    pub foreign_keys: Vec<ForeignKey>,
    /// `CREATE` statement, for engines that can return it.
    pub ddl: Option<String>,
}

// In PostgreSQL, the owner of a database can put functions and operators into
// it that are found instead of the ones of the server, and that then run with
// the rights of whoever connects. So nothing is left to the search path here.
pub(super) const EQ: &str = "OPERATOR(pg_catalog.=)";
pub(super) const NOT_EQ: &str = "OPERATOR(pg_catalog.<>)";
/// The toast and temp schemas only hold the inner parts of other tables.
const IS_SHOWN: &str = "OPERATOR(pg_catalog.!~) '^pg_(toast|temp)'";

async fn rows(db: &Database, statement: &str) -> Result<Chunk> {
    let (_, rows) = db.fetch(statement, RunOptions::untyped(), &CancellationToken::new()).await?;
    Ok(rows)
}

fn text(rows: &Chunk, row: usize, col: usize) -> String {
    rows.get(row, col).unwrap_or_default().to_string()
}

fn is_true(rows: &Chunk, row: usize, col: usize) -> bool {
    matches!(rows.get(row, col), Some("1" | "t" | "true" | "YES"))
}

/// The columns of a SQLite table, in the shape that `load` expects. `table` is
/// an expression for its name.
fn sqlite_column(table: &str) -> String {
    // Only a key that is the row number has no index and can't be NULL.
    format!(
        "c.name, c.type, NOT (c.\"notnull\" OR (c.pk AND upper(c.type) = 'INTEGER' AND NOT EXISTS \
         (SELECT 1 FROM pragma_index_list({table}) WHERE origin = 'pk'))), \
         c.dflt_value, nullif(c.pk, 0), c.hidden IN (2, 3)"
    )
}

/// SQLite refuses to describe a view whose table is gone, or a table of an
/// unknown extension. That must not hide the others, so this asks for each one
/// and leaves those out.
async fn sqlite_columns(db: &Database, tables: &str) -> Result<Chunk> {
    let tables = rows(db, tables).await?;
    let mut out = Chunk::new(8);
    for row in 0..tables.len() {
        let name = sql::literal(Engine::Sqlite, tables.get(row, 1).unwrap_or(""));
        let statement = format!(
            "SELECT NULL, {name}, {} FROM pragma_table_xinfo({name}) c \
             WHERE c.hidden <> 1 ORDER BY c.cid",
            sqlite_column(&name)
        );
        if let Ok(columns) = rows(db, &statement).await {
            out.append(&columns);
        }
    }
    Ok(out)
}

pub async fn load(db: &Database) -> Result<Schema> {
    // Both queries return the same shape for every engine:
    //   tables:  schema, name, is_view, estimate, has_rowid
    //   columns: schema, table, name, type, nullable, default, key position, auto,
    //            and in PostgreSQL the type that a domain is made of
    let mysql_scope = match db.config.database.as_str() {
        "" => "IS NOT NULL".to_string(),
        name => format!("= {}", sql::literal(Engine::Mysql, name)),
    };
    // Both columns of the catalog are newer than what is supported otherwise.
    let major = db.version.split([' ', '.']).nth(1).and_then(|n| n.parse().ok()).unwrap_or(0);
    let postgres_auto = match major {
        ..10 => "false".to_string(),
        10..12 => format!("a.attidentity {NOT_EQ} ''"),
        _ => format!("a.attidentity {NOT_EQ} '' OR a.attgenerated {NOT_EQ} ''"),
    };
    // The index of a key can hold more columns, added with INCLUDE.
    let postgres_key = if major >= 11 {
        format!("a.attnum {EQ} ANY (i.indkey[0:i.indnkeyatts OPERATOR(pg_catalog.-) 1])")
    } else {
        "true".to_string()
    };
    let (tables, columns, databases) = match db.engine() {
        Engine::Sqlite => (
            "SELECT NULL, name, type = 'view', NULL, type <> 'view' AND NOT wr \
             FROM pragma_table_list \
             WHERE schema = 'main' AND type IN ('table', 'view', 'virtual') \
             AND name NOT LIKE 'sqlite!_%' ESCAPE '!'"
                .to_string(),
            format!(
                "SELECT NULL, t.name, {} \
                 FROM pragma_table_list t JOIN pragma_table_xinfo(t.name) c \
                 WHERE t.schema = 'main' AND c.hidden <> 1 \
                 AND t.name NOT LIKE 'sqlite!_%' ESCAPE '!' ORDER BY t.name, c.cid",
                sqlite_column("t.name")
            ),
            None,
        ),
        Engine::Postgres => (
            format!(
                "SELECT n.nspname, c.relname, c.relkind {EQ} ANY ('{{v,m}}'), \
                 CASE WHEN c.reltuples OPERATOR(pg_catalog.>=) 0 THEN c.reltuples::bigint END, \
                 c.relkind {EQ} ANY ('{{r,m}}') \
                 FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid {EQ} c.relnamespace \
                 WHERE c.relkind {EQ} ANY ('{{r,p,v,m,f}}') AND n.nspname {IS_SHOWN}"
            ),
            format!(
                "SELECT n.nspname, c.relname, a.attname, \
                 pg_catalog.format_type(a.atttypid, a.atttypmod), \
                 NOT a.attnotnull, pg_catalog.pg_get_expr(d.adbin, d.adrelid), \
                 CASE WHEN {postgres_key} THEN \
                 pg_catalog.array_position(i.indkey::smallint[], a.attnum) OPERATOR(pg_catalog.+) 1 END, \
                 {postgres_auto}, \
                 CASE WHEN t.typtype {EQ} 'd' THEN \
                 pg_catalog.format_type(t.typbasetype, t.typtypmod) END \
                 FROM pg_catalog.pg_attribute a \
                 JOIN pg_catalog.pg_type t ON t.oid {EQ} a.atttypid \
                 JOIN pg_catalog.pg_class c ON c.oid {EQ} a.attrelid \
                 JOIN pg_catalog.pg_namespace n ON n.oid {EQ} c.relnamespace \
                 LEFT JOIN pg_catalog.pg_attrdef d ON d.adrelid {EQ} a.attrelid AND d.adnum {EQ} a.attnum \
                 LEFT JOIN pg_catalog.pg_index i ON i.indrelid {EQ} c.oid AND i.indisprimary \
                 WHERE a.attnum OPERATOR(pg_catalog.>) 0 AND NOT a.attisdropped \
                 AND c.relkind {EQ} ANY ('{{r,p,v,m,f}}') AND n.nspname {IS_SHOWN} \
                 ORDER BY c.oid, a.attnum"
            ),
            Some(
                "SELECT datname, datallowconn FROM pg_catalog.pg_database ORDER BY datname",
            ),
        ),
        Engine::Mysql => (
            format!(
                "SELECT TABLE_SCHEMA, TABLE_NAME, TABLE_TYPE LIKE '%VIEW', TABLE_ROWS, 0 \
                 FROM information_schema.TABLES WHERE TABLE_SCHEMA {mysql_scope}"
            ),
            format!(
                "SELECT c.TABLE_SCHEMA, c.TABLE_NAME, c.COLUMN_NAME, c.COLUMN_TYPE, \
                 c.IS_NULLABLE = 'YES', c.COLUMN_DEFAULT, k.ORDINAL_POSITION, \
                 c.EXTRA REGEXP 'auto_increment|(VIRTUAL|STORED|PERSISTENT) GENERATED' \
                 FROM information_schema.COLUMNS c \
                 LEFT JOIN information_schema.KEY_COLUMN_USAGE k \
                 ON k.CONSTRAINT_NAME = 'PRIMARY' AND k.TABLE_SCHEMA = c.TABLE_SCHEMA \
                 AND k.TABLE_NAME = c.TABLE_NAME AND k.COLUMN_NAME = c.COLUMN_NAME \
                 WHERE c.TABLE_SCHEMA {mysql_scope} \
                 ORDER BY c.TABLE_SCHEMA, c.TABLE_NAME, c.ORDINAL_POSITION"
            ),
            Some("SHOW DATABASES"),
        ),
    };
    let columns = async {
        match rows(db, &columns).await {
            Err(_) if db.engine() == Engine::Sqlite => sqlite_columns(db, &tables).await,
            result => result,
        }
    };
    let databases = async {
        match databases {
            Some(statement) => rows(db, statement).await,
            None => Ok(Chunk::new(1)),
        }
    };
    let schemas = async {
        match db.engine() {
            Engine::Postgres => {
                let statement =
                    format!("SELECT nspname FROM pg_catalog.pg_namespace WHERE nspname {IS_SHOWN}");
                rows(db, &statement).await
            }
            _ => Ok(Chunk::new(1)),
        }
    };
    let enums = async {
        match db.engine() {
            Engine::Postgres => {
                let statement = "SELECT pg_catalog.format_type(enumtypid, NULL), enumlabel \
                                 FROM pg_catalog.pg_enum ORDER BY enumtypid, enumsortorder";
                rows(db, statement).await
            }
            _ => Ok(Chunk::new(2)),
        }
    };
    // schema, table, key, column, other schema, other table, other column
    let links = match db.engine() {
        Engine::Sqlite => "SELECT NULL, t.name, f.id, f.\"from\", NULL, f.\"table\", f.\"to\" \
             FROM pragma_table_list t JOIN pragma_foreign_key_list(t.name) f \
             WHERE t.schema = 'main' AND t.type = 'table' ORDER BY t.name, f.id, f.seq"
            .to_string(),
        Engine::Postgres => {
            // Partitions repeat the keys of the whole table.
            let whole = if major >= 11 { format!("AND k.conparentid {EQ} 0") } else { String::new() };
            format!(
                "SELECT n.nspname, c.relname, k.oid, a.attname, tn.nspname, t.relname, ta.attname \
                 FROM (SELECT *, pg_catalog.generate_subscripts(conkey, 1) AS part \
                 FROM pg_catalog.pg_constraint WHERE contype {EQ} 'f') k \
                 JOIN pg_catalog.pg_class c ON c.oid {EQ} k.conrelid \
                 JOIN pg_catalog.pg_namespace n ON n.oid {EQ} c.relnamespace \
                 JOIN pg_catalog.pg_class t ON t.oid {EQ} k.confrelid \
                 JOIN pg_catalog.pg_namespace tn ON tn.oid {EQ} t.relnamespace \
                 JOIN pg_catalog.pg_attribute a ON a.attrelid {EQ} c.oid AND a.attnum {EQ} k.conkey[k.part] \
                 JOIN pg_catalog.pg_attribute ta ON ta.attrelid {EQ} t.oid AND ta.attnum {EQ} k.confkey[k.part] \
                 WHERE true {whole} ORDER BY n.nspname, c.relname, k.conname, k.oid, k.part"
            )
        }
        Engine::Mysql => format!(
            "SELECT TABLE_SCHEMA, TABLE_NAME, CONSTRAINT_NAME, COLUMN_NAME, \
             REFERENCED_TABLE_SCHEMA, REFERENCED_TABLE_NAME, REFERENCED_COLUMN_NAME \
             FROM information_schema.KEY_COLUMN_USAGE \
             WHERE REFERENCED_TABLE_NAME IS NOT NULL AND TABLE_SCHEMA {mysql_scope} \
             ORDER BY TABLE_SCHEMA, TABLE_NAME, CONSTRAINT_NAME, ORDINAL_POSITION"
        ),
    };
    // Everything else works without them.
    let links = async { Ok(rows(db, &links).await.unwrap_or_else(|_| Chunk::new(7))) };
    let (tables, columns, databases, schemas, enums, links) =
        tokio::try_join!(rows(db, &tables), columns, databases, schemas, enums, links)?;
    let mut choices: HashMap<String, Vec<String>> = HashMap::new();
    for row in 0..enums.len() {
        choices.entry(text(&enums, row, 0)).or_default().push(text(&enums, row, 1));
    }

    let mut by_table: HashMap<(&str, &str), Vec<Column>> = HashMap::new();
    for row in 0..columns.len() {
        let type_name = text(&columns, row, 3);
        let key = (columns.get(row, 0).unwrap_or(""), columns.get(row, 1).unwrap_or(""));
        by_table.entry(key).or_default().push(Column {
            name: text(&columns, row, 2),
            kind: Kind::of(db.engine(), columns.get(row, 8).unwrap_or(&type_name)),
            choices: match db.engine() {
                Engine::Mysql => sql::enum_values(&type_name),
                _ => choices.get(&type_name).cloned().unwrap_or_default(),
            },
            type_name,
            nullable: is_true(&columns, row, 4),
            auto: is_true(&columns, row, 7)
                || columns.get(row, 5).is_some_and(|d| d.starts_with("nextval(")),
            default: columns.get(row, 5).map(str::to_string),
            primary: columns.get(row, 6).and_then(|n| n.parse().ok()),
        });
    }
    let mut out: Vec<Table> = (0..tables.len())
        .map(|row| {
            let key = (tables.get(row, 0).unwrap_or(""), tables.get(row, 1).unwrap_or(""));
            Table {
                schema: tables.get(row, 0).map(str::to_string),
                name: key.1.to_string(),
                kind: if is_true(&tables, row, 2) { TableKind::View } else { TableKind::Table },
                columns: by_table.remove(&key).unwrap_or_default(),
                estimate: tables.get(row, 3).and_then(|n| n.parse().ok()),
                has_rowid: is_true(&tables, row, 4),
            }
        })
        .collect();
    let engine = db.engine();
    for table in &mut out {
        if sql::has_rowid_alias(engine, table) {
            table.columns.iter_mut().for_each(|c| c.auto |= c.primary.is_some());
        }
    }
    let internal = |name: &str| sql::is_internal_schema(engine, name);
    out.sort_by_cached_key(|t| {
        (t.schema.as_deref().is_some_and(internal), t.schema.clone(), t.name.to_lowercase())
    });

    let closed = (0..databases.len())
        .filter(|row| engine == Engine::Postgres && !is_true(&databases, *row, 1))
        .map(|row| text(&databases, row, 0))
        .collect();
    let mut databases: Vec<_> = (0..databases.len()).map(|row| text(&databases, row, 0)).collect();
    databases.sort_by_key(|name| sql::is_internal_database(engine, name));
    let mut schemas: Vec<_> = match engine {
        Engine::Postgres => (0..schemas.len()).map(|row| text(&schemas, row, 0)).collect(),
        Engine::Mysql if db.config.database.is_empty() => databases.clone(),
        _ => Vec::new(),
    };
    if !schemas.is_empty() {
        // One may have been created between the queries.
        schemas.extend(out.iter().filter_map(|t| t.schema.clone()));
        schemas.sort_by_cached_key(|name| (internal(name), name.clone()));
        schemas.dedup();
    }
    let tables: Vec<_> = out.into_iter().map(Arc::new).collect();
    let links = find_links(engine, &tables, &links);
    Ok(Schema { tables, schemas, databases, closed, links })
}

/// Puts together the columns of each foreign key.
fn find_links(engine: Engine, tables: &[Arc<Table>], rows: &Chunk) -> Vec<Link> {
    // SQLite and MySQL keep a name the way it was typed in the foreign key.
    let same = |name: &str| match engine {
        Engine::Postgres => name.to_string(),
        _ => name.to_lowercase(),
    };
    let exact: HashMap<_, _> =
        tables.iter().map(|table| ((table.schema.as_deref(), &*table.name), table)).collect();
    let by_name: HashMap<_, _> = tables
        .iter()
        .map(|table| ((table.schema.as_deref().map(same), same(&table.name)), table))
        .collect();
    let mut links = Vec::new();
    let mut start = 0;
    while start < rows.len() {
        let key = |row: usize| (0..3).map(move |col| rows.get(row, col));
        let end = (start..rows.len()).find(|row| !key(*row).eq(key(start))).unwrap_or(rows.len());
        let table = |col: usize| {
            let (schema, name) = (rows.get(start, col), rows.get(start, col + 1)?);
            // Two tables in MySQL can differ in nothing but case.
            let found = exact.get(&(schema, name));
            found.or_else(|| by_name.get(&(schema.map(same), same(name)))).copied()
        };
        let columns = |table: &Table, col: usize| -> Option<Vec<usize>> {
            let position = |row| {
                let name = same(rows.get(row, col)?);
                table.columns.iter().position(|c| same(&c.name) == name)
            };
            (start..end).map(position).collect()
        };
        if let (Some(from), Some(to)) = (table(0), table(4))
            && let Some(own) = columns(from, 3)
        {
            // In SQLite, a key without columns means the primary key.
            let primary = || -> Vec<usize> {
                let names = to.primary_key().into_iter().map(|c| c.name.as_str());
                names.filter_map(|name| to.columns.iter().position(|c| c.name == name)).collect()
            };
            let others = columns(to, 6).unwrap_or_else(primary);
            if others.len() == own.len() {
                let (from, to) = (from.clone(), to.clone());
                links.push(Link { from, columns: own, to, to_columns: others });
            }
        }
        start = end;
    }
    links
}

pub async fn structure(db: &Database, table: &Table) -> Result<Structure> {
    let engine = db.engine();
    let name = sql::literal(engine, &table.name);
    let schema = sql::literal(engine, table.schema.as_deref().unwrap_or(""));
    // indexes: name, unique, columns; foreign keys: columns, target
    let (indexes, keys, ddl) = match engine {
        Engine::Sqlite => (
            format!(
                "SELECT l.name, l.\"unique\", (SELECT group_concat(coalesce(name, '(expression)'), ', ') \
                 FROM pragma_index_info(l.name)) FROM pragma_index_list({name}) l"
            ),
            format!(
                "SELECT group_concat(\"from\", ', '), \"table\" || coalesce(' (' || group_concat(\"to\", ', ') || ')', '') \
                 FROM pragma_foreign_key_list({name}) GROUP BY id"
            ),
            Some(format!(
                "SELECT group_concat(sql, ';' || char(10) || char(10)) FROM \
                 (SELECT sql FROM sqlite_schema WHERE tbl_name = {name} AND sql IS NOT NULL \
                 ORDER BY type <> 'table', name)"
            )),
        ),
        Engine::Postgres => {
            let relation = format!(
                "(SELECT c.oid FROM pg_catalog.pg_class c \
                 JOIN pg_catalog.pg_namespace n ON n.oid {EQ} c.relnamespace \
                 WHERE n.nspname {EQ} {schema} AND c.relname {EQ} {name})"
            );
            (
                format!(
                    "SELECT c.relname, i.indisunique, \
                     (SELECT pg_catalog.string_agg(pg_catalog.pg_get_indexdef(i.indexrelid, k, true), ', ' ORDER BY k) \
                     FROM pg_catalog.generate_series(1, i.indnkeyatts) k) \
                     OPERATOR(pg_catalog.||) coalesce(' WHERE ' OPERATOR(pg_catalog.||) pg_catalog.pg_get_expr(i.indpred, i.indrelid), '') \
                     FROM pg_catalog.pg_index i JOIN pg_catalog.pg_class c ON c.oid {EQ} i.indexrelid \
                     WHERE i.indrelid {EQ} {relation} ORDER BY NOT i.indisprimary, c.relname"
                ),
                format!(
                    "SELECT substring(pg_catalog.pg_get_constraintdef(oid) from '^FOREIGN KEY \\((.*?)\\) REFERENCES'), \
                     substring(pg_catalog.pg_get_constraintdef(oid) from ' REFERENCES (.*)$') \
                     FROM pg_catalog.pg_constraint WHERE contype {EQ} 'f' AND conrelid {EQ} {relation} ORDER BY conname"
                ),
                (table.kind == TableKind::View)
                    .then(|| format!("SELECT pg_catalog.pg_get_viewdef({relation}, true)")),
            )
        }
        Engine::Mysql => (
            format!(
                "SELECT INDEX_NAME, MIN(NON_UNIQUE) = 0, \
                 GROUP_CONCAT(COALESCE(COLUMN_NAME, '(expression)') ORDER BY SEQ_IN_INDEX SEPARATOR ', ') \
                 FROM information_schema.STATISTICS \
                 WHERE TABLE_SCHEMA = {schema} AND TABLE_NAME = {name} \
                 GROUP BY INDEX_NAME ORDER BY INDEX_NAME <> 'PRIMARY', INDEX_NAME"
            ),
            format!(
                "SELECT GROUP_CONCAT(COLUMN_NAME ORDER BY ORDINAL_POSITION SEPARATOR ', '), \
                 CONCAT(MIN(REFERENCED_TABLE_NAME), ' (', \
                 GROUP_CONCAT(REFERENCED_COLUMN_NAME ORDER BY ORDINAL_POSITION SEPARATOR ', '), ')') \
                 FROM information_schema.KEY_COLUMN_USAGE \
                 WHERE TABLE_SCHEMA = {schema} AND TABLE_NAME = {name} \
                 AND REFERENCED_TABLE_NAME IS NOT NULL GROUP BY CONSTRAINT_NAME"
            ),
            Some(format!("SHOW CREATE TABLE {}", sql::table_name(engine, table))),
        ),
    };
    let ddl = async {
        let Some(statement) = ddl else { return Ok(None) };
        let rows = rows(db, &statement).await?;
        // `SHOW CREATE TABLE` puts the name first.
        let column = usize::from(engine == Engine::Mysql);
        Ok(rows.get(0, column).map(str::to_string))
    };
    let (indexes, keys, ddl) = tokio::try_join!(rows(db, &indexes), rows(db, &keys), ddl)?;
    Ok(Structure {
        indexes: (0..indexes.len())
            .map(|row| Index {
                name: text(&indexes, row, 0),
                unique: is_true(&indexes, row, 1),
                columns: text(&indexes, row, 2),
            })
            .collect(),
        foreign_keys: (0..keys.len())
            .map(|row| ForeignKey { columns: text(&keys, row, 0), references: text(&keys, row, 1) })
            .collect(),
        ddl,
    })
}
