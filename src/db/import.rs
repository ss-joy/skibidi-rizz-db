//! Loading a CSV file into a table: all of it or nothing.

use super::{
    CANCELLED, CancellationToken, Conn, Database, Engine, Kind, Result, RunOptions, Table,
    TableKind,
    csv::{self, Field, Format, Record, Scan, Type},
    explain_lock,
    schema::Column,
    sql,
};
use std::{
    collections::HashSet,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

/// Rows and bytes that go into one statement. MySQL servers can refuse
/// statements of more than 1 MB.
const BATCH_ROWS: usize = 1000;
const BATCH_BYTES: usize = 512 * 1024;

#[derive(Clone, Debug)]
pub struct Import {
    pub path: PathBuf,
    pub format: Format,
    pub table: Arc<Table>,
    /// The table does not exist yet.
    pub create: bool,
    /// Which column of the table each column of the file goes to.
    pub columns: Vec<Option<usize>>,
    /// The file when it was scanned.
    pub stamp: csv::Stamp,
}

/// Finds the column of a table for each one of the file: by the names, or by
/// the position when the file has none.
pub fn match_columns(table: &Table, scan: &Scan) -> Vec<Option<usize>> {
    let simple = |name: &str| -> String {
        name.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect()
    };
    let can_fill = |ix: &usize| table.columns.get(*ix).is_some_and(|column| !is_computed(column));
    if !scan.format.header {
        return (0..scan.columns.len()).map(|ix| Some(ix).filter(can_fill)).collect();
    }
    let mut free: Vec<bool> = vec![true; table.columns.len()];
    let mut out = vec![None; scan.columns.len()];
    // Exact names come first, so that `a_b` can't take the place of `ab`.
    type Same<'a> = &'a dyn Fn(&str, &str) -> bool;
    let rounds: [Same; 3] = [
        &|a, b| a == b,
        &|a, b| a.eq_ignore_ascii_case(b),
        &|a, b| !simple(a).is_empty() && simple(a) == simple(b),
    ];
    for same in rounds {
        for (column, target) in scan.columns.iter().zip(&mut out) {
            if target.is_some() {
                continue;
            }
            let found = |(ix, c): (usize, &Column)| free[ix] && same(&column.name, &c.name);
            *target = table.columns.iter().enumerate().position(found);
            if let Some(ix) = *target {
                free[ix] = false;
            }
        }
    }
    out.into_iter().map(|target| target.filter(can_fill)).collect()
}

/// No database accepts a value for a computed column. Those with the numbers
/// of the rows can't be empty, or are the key.
fn is_computed(column: &Column) -> bool {
    column.auto
        && match &column.default {
            Some(default) => !default.starts_with("nextval("),
            None => column.nullable && column.primary.is_none(),
        }
}

/// Columns that need a value but don't get one.
pub fn missing<'a>(table: &'a Table, columns: &[Option<usize>]) -> Vec<&'a str> {
    let needed = |(ix, column): &(usize, &Column)| {
        !column.nullable && !column.auto && column.default.is_none() && !columns.contains(&Some(*ix))
    };
    table.columns.iter().enumerate().filter(needed).map(|(_, c)| &*c.name).collect()
}

/// A table for the columns of a file that have a type. `key` is the one that
/// tells the rows apart.
pub fn new_table(
    engine: Engine,
    schema: Option<String>,
    name: String,
    scan: &Scan,
    types: &[Option<Type>],
    key: Option<usize>,
) -> (Table, Vec<Option<usize>>) {
    let mut taken = HashSet::new();
    let mut table = Table {
        schema,
        name,
        kind: TableKind::Table,
        columns: Vec::new(),
        estimate: None,
        has_rowid: engine == Engine::Sqlite,
    };
    let mut targets = Vec::new();
    for (ix, column) in scan.columns.iter().enumerate() {
        // Also for the ones left out, so that names stay the same.
        let name = column_name(&column.name, ix, &mut taken);
        let Some(kind) = types.get(ix).copied().flatten() else {
            targets.push(None);
            continue;
        };
        let type_name = column.guess.sql_type(engine, kind);
        targets.push(Some(table.columns.len()));
        table.columns.push(Column {
            name,
            kind: Kind::from_type_name(&type_name),
            type_name,
            nullable: key != Some(ix),
            default: None,
            auto: false,
            primary: (key == Some(ix)).then_some(1),
            choices: Vec::new(),
        });
    }
    (table, targets)
}

/// A name that all databases accept and that no other column has.
fn column_name(name: &str, ix: usize, taken: &mut HashSet<String>) -> String {
    const LONGEST: usize = 60;
    let clean: String = name.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    let cut = |text: &str, most: usize| -> String {
        let end = text.char_indices().map(|(ix, c)| ix + c.len_utf8()).take_while(|e| *e <= most);
        text[..end.last().unwrap_or(0)].trim().to_string()
    };
    let mut base = cut(clean.trim(), LONGEST);
    if base.is_empty() {
        base = format!("column_{}", ix + 1);
    }
    let mut name = base.clone();
    let mut n = 1;
    while !taken.insert(name.to_lowercase()) {
        n += 1;
        let suffix = format!("_{n}");
        name = cut(&base, LONGEST - suffix.len()) + &suffix;
    }
    name
}

fn create_table(engine: Engine, table: &Table) -> String {
    let columns = table.columns.iter().map(|column| {
        let key = if column.primary.is_some() { " PRIMARY KEY" } else { "" };
        format!("{} {}{key}", sql::ident(engine, &column.name), column.type_name)
    });
    let columns: Vec<_> = columns.collect();
    format!("CREATE TABLE {} (\n  {}\n)", sql::table_name(engine, table), columns.join(",\n  "))
}

/// How a field is written in SQL.
fn value(engine: Engine, column: &Column, field: Field) -> Result<String> {
    let name = &column.name;
    let is_text = matches!(column.kind, Kind::Text | Kind::Other);
    let text = if is_text { field.text } else { field.text.trim() };
    let is_missing = if is_text {
        !field.quoted && (text.is_empty() || text == "\\N")
    } else {
        text.is_empty() || csv::is_null_word(field)
    };
    if is_missing {
        let sqlite = engine == Engine::Sqlite;
        return match () {
            // `DEFAULT` would be 0 in MySQL.
            _ if column.auto && engine == Engine::Mysql && !is_computed(column) => Ok("NULL".into()),
            _ if column.auto && !sqlite => Ok("DEFAULT".into()),
            // SQLite gives the row the next number.
            _ if column.nullable || column.auto => Ok("NULL".into()),
            _ if column.default.is_some() && !sqlite => Ok("DEFAULT".into()),
            _ if is_text => Ok("''".into()),
            _ => Err(format!("“{name}” can't be empty")),
        };
    }
    let type_name = column.type_name.to_ascii_lowercase();
    let is_bool = column.kind == Kind::Bool || type_name.starts_with("tinyint(1)");
    if is_bool && engine != Engine::Postgres {
        for (word, number) in [("true", "1"), ("false", "0")] {
            if text.eq_ignore_ascii_case(word) {
                return Ok(number.into());
            }
        }
    }
    if column.kind == Kind::Temporal && engine != Engine::Sqlite && is_ambiguous_date(text) {
        return Err(format!(
            "“{name}” needs a date like 2024-12-31. \
             With “{text}” it can't be told for sure which one is the month."
        ));
    }
    sql::check_value(engine, column, Some(text))?;
    // What the servers would round, cut off or take for something else in silence.
    if engine == Engine::Mysql {
        let is_decimal = || text.parse::<f64>().is_ok_and(|n| n.fract() != 0.0);
        if column.kind == Kind::Integer && is_decimal() {
            return Err(format!("“{name}” needs a whole number"));
        }
        let is_list = type_name.starts_with("enum(") || type_name.starts_with("set(");
        let is_position = !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
        if is_list && is_position && !type_name.contains(&format!("'{text}'")) {
            return Err(format!("“{text}” is not one of the values that “{name}” can have"));
        }
    }
    if type_name == "date" && engine != Engine::Sqlite && has_time(text) {
        return Err(format!("“{name}” only holds a date, and “{text}” has a time as well"));
    }
    Ok(sql::new_value(engine, column, Some(text), true))
}

/// `2024-12-31 10:00`, but not if it is midnight.
fn has_time(text: &str) -> bool {
    let time = text.split_once([' ', 'T']).map_or("", |(_, time)| time);
    time.contains(':')
        && time.split(['+', '-', 'Z']).next().is_some_and(|t| t.contains(|c| matches!(c, '1'..='9')))
}

/// `03/04/2024` is a day in March for some and in April for others.
fn is_ambiguous_date(text: &str) -> bool {
    let date = text.split([' ', 'T']).next().unwrap_or("");
    let parts: Vec<_> = date.split(['/', '.', '-']).collect();
    parts.len() == 3
        && parts.iter().all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
        && parts[0].len() < 4
}

/// Rows that are waiting to be sent together.
#[derive(Default)]
struct Batch {
    /// Where each row is in the file, and its values.
    rows: Vec<(u64, String)>,
    bytes: usize,
}

struct Loader<'a> {
    conn: &'a mut Conn,
    engine: Engine,
    insert: String,
    cancel: &'a CancellationToken,
    done: &'a AtomicU64,
}

impl Loader<'_> {
    async fn run(&mut self, statement: &str) -> Result<u64> {
        let done = self.conn.run(statement, &RunOptions::untyped(), self.cancel, &mut |_| {}).await?;
        Ok(done.affected)
    }

    async fn send(&mut self, batch: &mut Batch) -> Result<()> {
        if batch.rows.is_empty() {
            return Ok(());
        }
        let mut statement = String::with_capacity(self.insert.len() + batch.bytes);
        statement += &self.insert;
        for (ix, (_, values)) in batch.rows.iter().enumerate() {
            statement += if ix == 0 { "" } else { "," };
            statement += values;
        }
        self.run("SAVEPOINT skibidi_import").await?;
        if let Err(error) = self.run(&statement).await {
            return Err(self.explain(batch, error).await);
        }
        self.run("RELEASE SAVEPOINT skibidi_import").await?;
        self.done.fetch_add(batch.rows.len() as u64, Ordering::Relaxed);
        *batch = Batch::default();
        Ok(())
    }

    /// Finds out which line is the problem, by adding them one at a time.
    async fn explain(&mut self, batch: &Batch, error: String) -> String {
        if self.cancel.is_cancelled()
            || !self.conn.is_usable()
            || self.run("ROLLBACK TO SAVEPOINT skibidi_import").await.is_err()
        {
            // The connection is gone after this one.
            return match &batch.rows[..] {
                [(line, _)] if error.contains("max_allowed_packet") => {
                    format!("Line {line} is too large for the server:\n{error}")
                }
                _ => error,
            };
        }
        for (line, values) in &batch.rows {
            let statement = format!("{}{values}", self.insert);
            if let Err(error) = self.run(&statement).await {
                return format!("Line {line}: {error}");
            }
        }
        error
    }
}

impl Database {
    /// Returns the number of rows. `done` counts them on the way.
    pub async fn import(
        &self,
        import: &Import,
        done: &AtomicU64,
        cancel: &CancellationToken,
    ) -> Result<u64> {
        let engine = self.engine();
        // Settings and a failed transaction must not leak into the pool.
        let mut conn = Conn::open_with(&self.config, true).await?;
        let (never, untyped) = (CancellationToken::new(), RunOptions::untyped());
        if engine == Engine::Mysql && !import.create {
            check_engine(&mut conn, &import.table).await?;
        }
        // In MySQL, creating a table ends the transaction.
        let create = import.create.then(|| create_table(engine, &import.table));
        let (before, inside) =
            if engine == Engine::Mysql { (create, None) } else { (None, create) };
        for statement in sql::begin_update(engine) {
            if *statement == "START TRANSACTION"
                && let Some(create) = &before
            {
                conn.run(create, &untyped, &never, &mut |_| {}).await?;
            }
            conn.run(statement, &untyped, &never, &mut |_| {}).await?;
        }
        if engine == Engine::Mysql {
            // Otherwise a 0 gets the next number.
            let mode = "SET SESSION sql_mode = CONCAT(@@sql_mode, ',NO_AUTO_VALUE_ON_ZERO')";
            conn.run(mode, &untyped, &never, &mut |_| {}).await?;
        }
        let mut result = match &inside {
            Some(create) => conn.run(create, &untyped, &never, &mut |_| {}).await.map(drop),
            None => Ok(()),
        };
        if result.is_ok() {
            result = load(&mut conn, engine, import, done, cancel).await;
        }
        if result.is_ok() && cancel.is_cancelled() {
            result = Err(CANCELLED.into());
        }
        if result.is_ok() {
            if engine == Engine::Postgres && !import.create {
                advance_sequences(&mut conn, import).await;
            }
            result = conn.run("COMMIT", &untyped, &never, &mut |_| {}).await.map(drop);
        }
        let Err(error) = result else { return Ok(done.load(Ordering::Relaxed)) };
        let _ = conn.run("ROLLBACK", &untyped, &never, &mut |_| {}).await;
        if before.is_some() {
            // Only gets here when this import has created the table.
            let drop = format!("DROP TABLE {}", sql::table_name(engine, &import.table));
            if !conn.is_usable() {
                conn = Conn::open(&self.config).await?;
                // The server may not know yet that the old connection is gone.
                let limit = "SET SESSION lock_wait_timeout = 10";
                let _ = conn.run(limit, &untyped, &never, &mut |_| {}).await;
            }
            let _ = conn.run(&drop, &untyped, &never, &mut |_| {}).await;
        }
        Err(if error == CANCELLED { error } else { explain_lock(error) })
    }
}

/// Not every kind of table in MySQL can take back rows.
async fn check_engine(conn: &mut Conn, table: &Table) -> Result<()> {
    let text = |text: &str| sql::literal(Engine::Mysql, text);
    let statement = format!(
        "SELECT e.ENGINE FROM information_schema.TABLES t \
         JOIN information_schema.ENGINES e ON e.ENGINE = t.ENGINE \
         WHERE t.TABLE_SCHEMA = {} AND t.TABLE_NAME = {} AND e.TRANSACTIONS <> 'YES'",
        text(table.schema.as_deref().unwrap_or("")),
        text(&table.name)
    );
    let mut found = None;
    let mut sink = |event| {
        if let super::Event::Rows(rows) = event {
            found = rows.get(0, 0).map(str::to_string);
        }
    };
    conn.run(&statement, &RunOptions::untyped(), &CancellationToken::new(), &mut sink).await?;
    match found {
        Some(found) => Err(format!(
            "This table uses {found}, which can't take back the rows of an import that fails. \
             Change that first with a query:\nALTER TABLE {} ENGINE = InnoDB;",
            sql::table_name(Engine::Mysql, table)
        )),
        None => Ok(()),
    }
}

async fn load(
    conn: &mut Conn,
    engine: Engine,
    import: &Import,
    done: &AtomicU64,
    cancel: &CancellationToken,
) -> Result<()> {
    let columns: Vec<(usize, &Column)> = (import.columns.iter().enumerate())
        .filter_map(|(ix, target)| Some((ix, import.table.columns.get((*target)?)?)))
        .collect();
    if columns.is_empty() {
        return Err("Choose at least one column".into());
    }
    let names: Vec<_> = columns.iter().map(|(_, c)| sql::ident(engine, &c.name)).collect();
    let name = sql::table_name(engine, &import.table);
    // `GENERATED ALWAYS AS IDENTITY` would refuse the numbers in the file.
    let numbered = |(_, c): &(usize, &Column)| c.auto && c.default.is_none();
    let overriding = match engine {
        Engine::Postgres if columns.iter().any(numbered) => " OVERRIDING SYSTEM VALUE",
        _ => "",
    };
    let insert = format!("INSERT INTO {name} ({}){overriding} VALUES ", names.join(", "));
    let mut loader = Loader { conn, engine, insert, cancel, done };

    // The columns could be others now, and end up in the wrong place.
    let check = || match csv::stamp(&import.path) == import.stamp {
        true => Ok(()),
        false => Err("The file was changed by something else in the meantime. \
                      Close this window and choose it again."),
    };
    check()?;
    let mut reader = csv::reader(&import.path, import.format)?;
    let mut record = Record::default();
    let width = import.columns.len();
    if import.format.header {
        csv::next_row(&mut reader, &mut record, 0)?;
    }
    let mut batch = Batch::default();
    while csv::next_row(&mut reader, &mut record, width)? {
        if record.fields().skip(width).any(|field| !field.text.is_empty()) {
            return Err(format!("Line {} has more fields than there are columns", record.line));
        }
        let mut values = String::from("(");
        for (ix, (field, column)) in columns.iter().enumerate() {
            let field = record.get(*field).unwrap_or(Field { text: "", quoted: false });
            let value = value(loader.engine, column, field)
                .map_err(|error| format!("Line {}: {error}", record.line))?;
            values += if ix == 0 { "" } else { "," };
            values += &value;
        }
        values.push(')');
        if batch.rows.len() == BATCH_ROWS
            || !batch.rows.is_empty() && batch.bytes + values.len() > BATCH_BYTES
        {
            loader.send(&mut batch).await?;
        }
        batch.bytes += values.len() + 1;
        batch.rows.push((record.line, values));
    }
    loader.send(&mut batch).await?;
    Ok(check()?)
}

/// PostgreSQL would give the next new row a number that the file has used.
async fn advance_sequences(conn: &mut Conn, import: &Import) {
    let engine = Engine::Postgres;
    let (never, untyped) = (CancellationToken::new(), RunOptions::untyped());
    let name = sql::table_name(engine, &import.table);
    for column in import.columns.iter().flatten().filter_map(|ix| import.table.columns.get(*ix)) {
        if !column.auto || column.kind != Kind::Integer {
            continue;
        }
        let advance = format!(
            "SELECT pg_catalog.setval(s, greatest(n, coalesce(pg_catalog.pg_sequence_last_value(s), 0))) FROM (\
             SELECT pg_catalog.pg_get_serial_sequence({}, {})::regclass AS s, pg_catalog.max({}) AS n FROM {name}\
             ) AS used WHERE s IS NOT NULL AND n > 0",
            sql::literal(engine, &name),
            sql::literal(engine, &column.name),
            sql::ident(engine, &column.name),
        );
        // The rows are fine without it, and the user may not be allowed to.
        let undo = match conn.run("SAVEPOINT sequence", &untyped, &never, &mut |_| {}).await {
            Ok(_) => conn.run(&advance, &untyped, &never, &mut |_| {}).await.is_err(),
            Err(_) => return,
        };
        if undo {
            let _ = conn.run("ROLLBACK TO SAVEPOINT sequence", &untyped, &never, &mut |_| {}).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn column(name: &str, type_name: &str, nullable: bool) -> Column {
        Column {
            name: name.into(),
            type_name: type_name.into(),
            kind: Kind::from_type_name(type_name),
            nullable,
            default: None,
            auto: false,
            primary: None,
            choices: Vec::new(),
        }
    }

    fn scan(names: &[&str], header: bool) -> Scan {
        let columns = names.iter().map(|name| csv::Profile {
            name: name.to_string(),
            sample: Vec::new(),
            guess: Default::default(),
        });
        let format = Format { encoding: encoding_rs::UTF_8, separator: b',', header };
        Scan { format, stamp: None, columns: columns.collect(), rows: 0, short: 0 }
    }

    fn table(columns: Vec<Column>) -> Table {
        Table {
            schema: None,
            name: "t".into(),
            kind: TableKind::Table,
            columns,
            estimate: None,
            has_rowid: true,
        }
    }

    #[test]
    fn matches_names() {
        let columns = ["id", "ab", "a_b", "First Name"].map(|name| column(name, "text", false));
        let table = table(columns.to_vec());
        let found = match_columns(&table, &scan(&["A_B", "first_name", "ID", "ab", "x", "id"], true));
        assert_eq!(found, [Some(2), Some(3), None, Some(1), None, Some(0)]);
        assert_eq!(missing(&table, &found[..2]), ["id", "ab"]);
        let found = match_columns(&table, &scan(&[""; 5], false));
        assert_eq!(found, [Some(0), Some(1), Some(2), Some(3), None]);
        let mut computed = table.clone();
        (computed.columns[1].auto, computed.columns[1].nullable) = (true, true);
        assert_eq!(match_columns(&computed, &scan(&["id", "ab"], true)), [Some(0), None]);
        assert_eq!(match_columns(&computed, &scan(&["", ""], false)), [Some(0), None]);
    }

    #[test]
    fn names_new_columns() {
        let long = "ä".repeat(50);
        let scan = scan(&["id", "", "ID", "a\nb", &long, &long], true);
        let types = [Some(Type::Integer), Some(Type::Text), None, Some(Type::Bool), Some(Type::Text), Some(Type::Date)];
        let (table, targets) =
            new_table(Engine::Postgres, Some("public".into()), "t".into(), &scan, &types, Some(0));
        let names: Vec<_> = table.columns.iter().map(|c| &*c.name).collect();
        let (cut, second) = ("ä".repeat(30), format!("{}_2", "ä".repeat(29)));
        assert_eq!(names, ["id", "column_2", "a b", &cut, &second]);
        assert_eq!(targets, [Some(0), Some(1), None, Some(2), Some(3), Some(4)]);
        let sql = create_table(Engine::Postgres, &table);
        assert!(sql.starts_with("CREATE TABLE \"public\".\"t\" (\n  \"id\" bigint PRIMARY KEY,\n"), "{sql}");
    }

    #[test]
    fn writes_values() {
        use Engine::*;
        let plain = |text| Field { text, quoted: false };
        let quoted = |text| Field { text, quoted: true };
        let text = column("a", "text", true);
        let number = column("a", "integer", true);
        assert_eq!(value(Postgres, &text, plain("")), Ok("NULL".into()));
        assert_eq!(value(Postgres, &text, quoted("")), Ok("''".into()));
        assert_eq!(value(Postgres, &text, plain("NULL")), Ok("'NULL'".into()));
        assert_eq!(value(Postgres, &text, plain(" it's ")), Ok("' it''s '".into()));
        assert_eq!(value(Postgres, &number, quoted("")), Ok("NULL".into()));
        assert_eq!(value(Postgres, &number, plain("null")), Ok("NULL".into()));
        assert_eq!(value(Postgres, &number, plain(" 5 ")), Ok("'5'".into()));
        assert!(value(Postgres, &number, plain("1,234")).is_err());
        assert!(value(Sqlite, &number, plain("x")).is_err());
        assert_eq!(value(Mysql, &column("a", "text", false), plain("")), Ok("''".into()));
        assert!(value(Mysql, &column("a", "int", false), plain("")).is_err());
        assert_eq!(value(Mysql, &column("a", "tinyint(1)", false), plain("TRUE")), Ok("1".into()));
        assert_eq!(value(Postgres, &column("a", "boolean", false), plain("TRUE")), Ok("'TRUE'".into()));
        let date = column("a", "date", false);
        assert!(value(Postgres, &date, plain("03/04/2024")).unwrap_err().contains("2024-12-31"));
        assert_eq!(value(Postgres, &date, plain("2024-04-03")), Ok("'2024-04-03'".into()));
        assert!(value(Postgres, &date, plain("2024-04-03 10:00")).is_err());
        assert!(value(Mysql, &date, plain("2024-04-03T00:00:00Z")).is_ok());
        let number = column("a", "int", true);
        assert!(value(Mysql, &number, plain("5.7")).is_err() && value(Mysql, &number, plain("5.0")).is_ok());
        let choice = column("a", "enum('x','10')", true);
        assert!(value(Mysql, &choice, plain("2")).is_err() && value(Mysql, &choice, plain("10")).is_ok());
        let id = Column { auto: true, ..column("id", "integer", false) };
        assert_eq!(value(Sqlite, &id, plain("")), Ok("NULL".into()));
        assert_eq!(value(Postgres, &id, plain("")), Ok("DEFAULT".into()));
    }
}
