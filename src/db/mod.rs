//! Database engine layer. Nothing in here knows about the UI.
//!
//! Every engine is reduced to one primitive, [`Conn::run`]: execute one
//! statement and stream its rows as compact text chunks. Paging, counting,
//! schema loading and the SQL editor are all built on top of it.

pub mod complete;
pub mod config;
pub mod conn;
pub mod csv;
pub mod design;
pub mod history;
pub mod import;
pub mod rows;
pub mod schema;
pub mod sql;

use std::{
    collections::HashMap,
    future::Future,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, SystemTime},
};

pub use config::{ConnectionConfig, Engine, SslMode};
pub use conn::{Conn, Done, Event, RunOptions, Session};
pub use rows::{Chunk, ColumnMeta, Kind};
pub use schema::{Schema, Structure, Table, TableKind};
pub use tokio_util::sync::CancellationToken;

pub type Result<T> = std::result::Result<T, String>;

/// Message returned by operations that were cancelled on purpose.
pub const CANCELLED: &str = "Cancelled";

/// How many connections browsing may use at the same time. The SQL editor
/// opens its own on top of these, so transactions stay isolated per tab.
const MAX_BROWSE_CONNECTIONS: usize = 4;

/// A connection that was not used for longer is tried out first. After the
/// computer slept or changed networks, its server would never answer.
const TRUSTED_IDLE: Duration = Duration::from_secs(30);

pub fn runtime() -> &'static tokio::runtime::Runtime {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .thread_name("skibidi-io")
            .enable_all()
            .build()
            .expect("failed to start the I/O runtime")
    })
}

/// Runs `future` on the I/O runtime and returns a handle any executor can await.
pub fn spawn<T: Send + 'static>(
    future: impl Future<Output = Result<T>> + Send + 'static,
) -> impl Future<Output = Result<T>> + Send + 'static {
    let task = runtime().spawn(future);
    async move {
        match task.await {
            Ok(result) => result,
            Err(error) => Err(format!("Internal error: {error}")),
        }
    }
}

/// An open database: its configuration plus a small pool of connections.
pub struct Database {
    pub config: ConnectionConfig,
    pub version: String,
    /// With the time they were last used. That is the time of day, because
    /// other clocks stand still while the computer sleeps.
    idle: Mutex<Vec<(Conn, SystemTime)>>,
    slots: tokio::sync::Semaphore,
}

/// Position hint for fetching a page without a large `OFFSET`.
#[derive(Clone, Debug, PartialEq)]
pub struct Anchor {
    /// Row number of the anchor row.
    pub row: u64,
    /// Value of the key column in that row.
    pub key: String,
}

#[derive(Clone, Debug)]
pub struct PageRequest {
    pub table: Arc<Table>,
    pub filters: Vec<sql::Filter>,
    pub sort: Option<sql::Sort>,
    pub offset: u64,
    pub limit: u64,
    /// Exact number of matching rows, when known.
    pub total: Option<u64>,
    /// The closest already loaded row, when there is one.
    pub anchor: Option<Anchor>,
}

impl Database {
    pub async fn connect(config: ConnectionConfig) -> Result<Arc<Self>> {
        let mut conn = Conn::open(&config).await?;
        let version = conn.version().await?;
        Ok(Arc::new(Self {
            config,
            version,
            idle: Mutex::new(vec![(conn, SystemTime::now())]),
            slots: tokio::sync::Semaphore::new(MAX_BROWSE_CONNECTIONS),
        }))
    }

    /// The same connections under a changed name or id.
    pub fn with_config(&self, config: ConnectionConfig) -> Arc<Self> {
        Arc::new(Self {
            config,
            version: self.version.clone(),
            idle: Mutex::new(std::mem::take(&mut *self.idle.lock().unwrap())),
            slots: tokio::sync::Semaphore::new(MAX_BROWSE_CONNECTIONS),
        })
    }

    pub fn engine(&self) -> Engine {
        self.config.engine
    }

    /// Runs a read-only statement on a pooled connection and collects it.
    pub async fn fetch(
        &self,
        statement: &str,
        options: RunOptions,
        cancel: &CancellationToken,
    ) -> Result<(Vec<ColumnMeta>, Chunk)> {
        let _slot = tokio::select! {
            slot = self.slots.acquire() => slot.map_err(|e| e.to_string())?,
            _ = cancel.cancelled() => return Err(CANCELLED.into()),
        };
        loop {
            let pooled = self.idle.lock().unwrap().pop();
            let reused = pooled.is_some();
            let mut conn = match pooled {
                Some((mut conn, used)) => {
                    if used.elapsed().map_or(true, |idle| idle > TRUSTED_IDLE)
                        && !conn.answers().await
                    {
                        // The others are older still.
                        self.idle.lock().unwrap().clear();
                        continue;
                    }
                    conn
                }
                None => Conn::open(&self.config).await?,
            };
            let mut columns = Vec::new();
            let mut rows: Option<Chunk> = None;
            let result = conn
                .run(statement, &options, cancel, &mut |event| match event {
                    Event::Columns(c) => columns = c,
                    Event::Rows(chunk) => match &mut rows {
                        // A server can send more results than were asked for.
                        Some(rows) if rows.width() != chunk.width() => {}
                        Some(rows) => rows.append(&chunk),
                        None => rows = Some(chunk),
                    },
                })
                .await;
            if cancel.is_cancelled() {
                // A late cancel request could hit the next query, so this
                // connection is not reused.
                return Err(CANCELLED.into());
            }
            if conn.is_usable() {
                self.idle.lock().unwrap().push((conn, SystemTime::now()));
            } else if reused && result.is_err() {
                // The server dropped this connection while it sat idle.
                continue;
            }
            if result?.truncated {
                return Err("These rows are too large to show: more than 512 MB. \
                            Use a query that selects fewer columns."
                    .into());
            }
            let rows = rows.unwrap_or_else(|| Chunk::new(columns.len()));
            return Ok((columns, rows));
        }
    }

    /// Runs one statement that returns no rows.
    async fn execute(&self, statement: &str) -> Result<()> {
        let never = CancellationToken::new();
        let pooled = self.idle.lock().unwrap().pop();
        let mut conn = None;
        if let Some((mut pooled, _)) = pooled
            && pooled.answers().await
        {
            conn = Some(pooled);
        }
        let mut conn = match conn {
            Some(conn) => conn,
            None => Conn::open(&self.config).await?,
        };
        // Unlike in `fetch`, never a second time: the first one could have
        // been carried out before the connection broke.
        let result = conn.run(statement, &RunOptions::untyped(), &never, &mut |_| {}).await;
        if conn.is_usable() {
            self.idle.lock().unwrap().push((conn, SystemTime::now()));
        }
        result.map(drop)
    }

    pub async fn create_database(&self, name: &str) -> Result<()> {
        // PostgreSQL copies `template1`, which nobody else may have open then.
        self.idle.lock().unwrap().truncate(1);
        self.execute(&sql::create_database(self.engine(), name)).await
    }

    /// PostgreSQL cannot delete the database this connection has open.
    pub async fn drop_database(&self, name: &str, disconnect: bool) -> Result<()> {
        let statement = sql::drop_database(self.engine(), name, disconnect);
        if self.engine() != Engine::Mysql {
            return self.execute(&statement).await;
        }
        // Waiting for a lock would otherwise never end. The setting must not
        // leak into the pool.
        let mut conn = Conn::open(&self.config).await?;
        let never = CancellationToken::new();
        for statement in ["SET SESSION lock_wait_timeout = 10", &statement] {
            let result = conn.run(statement, &RunOptions::untyped(), &never, &mut |_| {}).await;
            result.map_err(explain_lock)?;
        }
        Ok(())
    }

    /// The partitions of these tables that are not among them. PostgreSQL
    /// deletes them with their table, without a word.
    async fn other_partitions(&self, tables: &[Arc<Table>]) -> Result<Vec<String>> {
        use schema::EQ;
        let engine = self.engine();
        let names = tables.iter().map(|table| {
            format!("{}::pg_catalog.regclass", sql::literal(engine, &sql::table_name(engine, table)))
        });
        let statement = format!(
            "WITH RECURSIVE part AS (SELECT oid FROM pg_catalog.pg_class WHERE oid {EQ} ANY (ARRAY[{}]) \
             UNION SELECT i.inhrelid FROM pg_catalog.pg_inherits i JOIN part ON part.oid {EQ} i.inhparent \
             JOIN pg_catalog.pg_class p ON p.oid {EQ} i.inhparent WHERE p.relkind {EQ} 'p') \
             SELECT n.nspname, c.relname FROM part JOIN pg_catalog.pg_class c ON c.oid {EQ} part.oid \
             JOIN pg_catalog.pg_namespace n ON n.oid {EQ} c.relnamespace ORDER BY 1, 2",
            names.collect::<Vec<_>>().join(", ")
        );
        let never = CancellationToken::new();
        let (_, rows) = self.fetch(&statement, RunOptions::untyped(), &never).await?;
        let found = (0..rows.len()).filter_map(|row| Some((rows.get(row, 0)?, rows.get(row, 1)?)));
        let chosen: std::collections::HashSet<_> =
            tables.iter().map(|t| (t.schema.as_deref().unwrap_or(""), &*t.name)).collect();
        let others = found.filter(|table| !chosen.contains(table));
        Ok(others.map(|(schema, name)| format!("{schema}.{name}")).collect())
    }

    /// Deletes tables and views: all of them or, except in MySQL, none.
    /// `force` ignores whatever else depends on them.
    pub async fn drop_tables(&self, tables: &[Arc<Table>], force: bool) -> Result<()> {
        let engine = self.engine();
        let mut kinds: Vec<&str> = tables
            .iter()
            .map(|table| if table.kind == TableKind::View { "VIEW" } else { "TABLE" })
            .collect();
        if engine == Engine::Postgres {
            if !force {
                let mut others = self.other_partitions(tables).await?;
                let count = others.len();
                others.truncate(20);
                if count > others.len() {
                    others.push(format!("and {} more", count - others.len()));
                }
                if count > 0 {
                    return Err(format!(
                        "Nothing was deleted, because these partitions would go as well: {}.\n\
                         Tick the box above to delete those too.",
                        others.join(", ")
                    ));
                }
            }
            let never = CancellationToken::new();
            for (table, kind) in tables.iter().zip(&mut kinds) {
                let name = sql::literal(engine, &sql::table_name(engine, table));
                let statement = format!(
                    "SELECT relkind FROM pg_catalog.pg_class \
                     WHERE oid OPERATOR(pg_catalog.=) {name}::pg_catalog.regclass"
                );
                let (_, rows) = self.fetch(&statement, RunOptions::untyped(), &never).await?;
                *kind = match rows.get(0, 0) {
                    Some("v") => "VIEW",
                    Some("m") => "MATERIALIZED VIEW",
                    Some("f") => "FOREIGN TABLE",
                    _ => "TABLE",
                };
            }
        }
        let tables: Vec<_> = tables.iter().map(|table| &**table).zip(kinds).collect();
        // Settings and a failed transaction must not leak into the pool.
        let mut conn = Conn::open(&self.config).await?;
        let never = CancellationToken::new();
        for statement in sql::drop_tables(engine, &tables, force) {
            let result = conn.run(&statement, &RunOptions::untyped(), &never, &mut |_| {}).await;
            let Err(error) = result else { continue };
            if engine != Engine::Mysql {
                // Fails when no transaction was started, which is fine.
                let _ = conn.run("ROLLBACK", &RunOptions::untyped(), &never, &mut |_| {}).await;
            }
            return Err(explain_lock(error));
        }
        Ok(())
    }

    /// Deletes, changes and adds rows: all of it or nothing. Every update and
    /// delete has to find exactly the row it is meant for. `sort` is the order
    /// the rows are shown in.
    pub async fn save_rows(
        &self,
        table: &Table,
        rows: &[sql::RowUpdate],
        added: &[sql::NewRow],
        sort: Option<&sql::Sort>,
    ) -> Result<Saved> {
        // Settings and a failed transaction must not leak into the pool.
        let mut conn = Conn::open_with(&self.config, true).await?;
        let engine = self.engine();
        let undoes = rows.len() + added.len() < 2 || can_undo(&mut conn, engine, table).await;
        let mut batch = if undoes { sql::DELETE_BATCH } else { 1 };
        loop {
            let never = CancellationToken::new();
            let (after, done) = (vec![None; rows.len()], vec![false; rows.len()]);
            let mut saved = Saved { rows: after, done, ..Default::default() };
            let result = save_rows(&mut conn, engine, table, rows, added, sort, batch, &mut saved).await;
            let Err(failure) = result else { return Ok(saved) };
            if !undoes && (saved.done.contains(&true) || !saved.added.is_empty()) {
                saved.failed = Some(explain_lock(failure.error));
                return Ok(saved);
            }
            let _ = conn.run("ROLLBACK", &RunOptions::untyped(), &never, &mut |_| {}).await;
            let explained = explain_lock(failure.error.clone());
            if failure.in_batch && explained == failure.error && conn.is_usable() {
                // One row at a time, to find out which one is the problem.
                batch = 1;
                continue;
            }
            return Err(explained);
        }
    }

    /// How many rows follow the one with this key, when the whole table is
    /// shown in this order. `None` when that is not known quickly.
    pub async fn rows_after(
        &self,
        table: &Table,
        sort: Option<&sql::Sort>,
        key: &str,
    ) -> Option<u64> {
        let statement = sql::rows_after(self.engine(), table, sort, key)?;
        let cancel = CancellationToken::new();
        let timer = cancel.clone();
        let timer = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(1)).await;
            timer.cancel();
        });
        let result = self.fetch(&statement, RunOptions::untyped(), &cancel).await;
        timer.abort();
        result.ok()?.1.get(0, 0)?.parse().ok()
    }

    pub async fn schema(&self) -> Result<Schema> {
        schema::load(self).await
    }

    /// Deletes all rows that match the filters at once, apart from those in
    /// `except`. Returns how many there were. Nothing is deleted on a failure.
    pub async fn delete_all(
        &self,
        table: &Table,
        filters: &[sql::Filter],
        except: &[sql::RowUpdate],
        cancel: &CancellationToken,
    ) -> Result<u64> {
        sql::check_filters(self.engine(), filters)?;
        // Settings and a failed transaction must not leak into the pool.
        let mut conn = Conn::open_with(&self.config, true).await?;
        let (never, untyped) = (CancellationToken::new(), RunOptions::untyped());
        for statement in sql::begin_update(self.engine()) {
            conn.run(statement, &untyped, &never, &mut |_| {}).await?;
        }
        let undoes = can_undo(&mut conn, self.engine(), table).await;
        let delete = sql::delete_all(self.engine(), table, filters, except);
        let result = conn.run(&delete, &untyped, cancel, &mut |_| {}).await;
        let error = match result {
            Ok(_) if cancel.is_cancelled() => CANCELLED.into(),
            Ok(done) => {
                commit(&mut conn).await?;
                return Ok(done.affected);
            }
            Err(error) => error,
        };
        let _ = conn.run("ROLLBACK", &untyped, &never, &mut |_| {}).await;
        if !undoes {
            return Err(format!(
                "Tables of this kind can't take back what was done, so some of the rows may be \
                 deleted already.\n{error}"
            ));
        }
        if error.to_lowercase().contains("foreign key") {
            return Err(format!(
                "Other rows still refer to some of these, so nothing was deleted.\n{error}"
            ));
        }
        Err(explain_lock(error))
    }

    pub async fn structure(&self, table: &Table) -> Result<Structure> {
        schema::structure(self, table).await
    }

    /// Fetches one page. If [`Table::key`] applies, the chunk carries the key
    /// as one extra trailing column.
    pub async fn page(&self, request: PageRequest, cancel: &CancellationToken) -> Result<Chunk> {
        sql::check_filters(self.engine(), &request.filters)?;
        let page = sql::page(self.engine(), &request);
        let types = sql::page_columns(self.engine(), &request);
        let options = RunOptions { types: Some(types), ..Default::default() };
        let (_, mut chunk) = self.fetch(&page.sql, options, cancel).await?;
        if page.reversed {
            chunk.reverse();
        }
        Ok(chunk)
    }

    pub async fn count(
        &self,
        table: &Table,
        filters: &[sql::Filter],
        cancel: &CancellationToken,
    ) -> Result<u64> {
        sql::check_filters(self.engine(), filters)?;
        let statement = sql::count(self.engine(), table, filters);
        let (_, rows) = self.fetch(&statement, RunOptions::untyped(), cancel).await?;
        rows.get(0, 0)
            .and_then(|n| n.parse().ok())
            .ok_or_else(|| "The server did not return a row count".into())
    }
}

fn explain_lock(error: String) -> String {
    let locked = ["lock timeout", "Lock wait timeout", "database is locked"];
    if locked.iter().any(|text| error.contains(text)) {
        format!("Something else is using this data right now. Try again later.\n{error}")
    } else {
        error
    }
}

/// What the database made of the changes that were saved.
#[derive(Debug, Default)]
pub struct Saved {
    /// The changed rows as they are now, where that can be told.
    pub rows: Vec<Option<Vec<Option<String>>>>,
    /// The new rows by the key that gives the order, if there is one.
    pub added: Vec<Option<String>>,
    /// Which of the changed and deleted rows were saved.
    pub done: Vec<bool>,
    /// Why the rest was not saved. Only in tables that can't take back a part.
    pub failed: Option<String>,
}

struct Failure {
    error: String,
    /// It is not known which one of several rows caused it.
    in_batch: bool,
}

impl From<String> for Failure {
    fn from(error: String) -> Self {
        Self { error, in_batch: false }
    }
}

const CHANGED_ELSEWHERE: &str = "Someone changed or deleted this row after it was loaded, \
     so nothing was saved. Discard your changes to see the current values.";

fn name_row(table: &Table, row: &sql::RowUpdate, error: String) -> String {
    let row = sql::describe_row(table, row);
    format!("{}{error}", row.map_or(String::new(), |row| format!("Row with {row}: ")))
}

/// Runs a query and returns its first value.
async fn first_value(conn: &mut Conn, statement: &str) -> Result<Option<String>> {
    let mut value = None;
    let never = CancellationToken::new();
    conn.run(statement, &RunOptions::untyped(), &never, &mut |event| {
        if let Event::Rows(rows) = event {
            value = rows.get(0, 0).map(str::to_string);
        }
    })
    .await?;
    Ok(value)
}

/// The rows in an order in which one gives up its key before another takes it.
fn update_order(table: &Table, rows: &[sql::RowUpdate]) -> Vec<usize> {
    let key: Vec<_> = (0..table.columns.len()).filter(|ix| table.columns[*ix].primary.is_some()).collect();
    let old = |ix: usize| key.iter().map(|col| &rows[ix].original[*col]).collect::<Vec<_>>();
    let new = |ix: usize| -> Vec<_> {
        key.iter().map(|col| rows[ix].changes.get(col).unwrap_or(&rows[ix].original[*col])).collect()
    };
    let moves = |ix: &usize| !rows[*ix].delete && key.iter().any(|col| rows[*ix].changes.contains_key(col));
    let moved: HashMap<_, _> = (0..rows.len()).filter(moves).map(|ix| (old(ix), ix)).collect();
    let mut placed = vec![false; rows.len()];
    let mut order = Vec::new();
    for start in 0..rows.len() {
        let mut chain = Vec::new();
        let mut next = Some(start);
        while let Some(ix) = next.filter(|ix| !placed[*ix]) {
            placed[ix] = true;
            chain.push(ix);
            next = moved.get(&new(ix)).copied().filter(|_| moves(&ix));
        }
        order.extend(chain.into_iter().rev());
    }
    order
}

/// Whether a transaction covers this table. MyISAM and a few others of MySQL
/// keep every change at once.
async fn can_undo(conn: &mut Conn, engine: Engine, table: &Table) -> bool {
    if engine != Engine::Mysql {
        return true;
    }
    let schema = table.schema.as_deref().map(|name| sql::literal(engine, name));
    let statement = format!(
        "SELECT e.TRANSACTIONS FROM information_schema.TABLES t \
         JOIN information_schema.ENGINES e ON e.ENGINE = t.ENGINE \
         WHERE t.TABLE_SCHEMA = {} AND t.TABLE_NAME = {}",
        schema.unwrap_or("DATABASE()".into()),
        sql::literal(engine, &table.name)
    );
    !matches!(first_value(conn, &statement).await, Ok(Some(text)) if text == "NO")
}

#[allow(clippy::too_many_arguments)]
async fn save_rows(
    conn: &mut Conn,
    engine: Engine,
    table: &Table,
    rows: &[sql::RowUpdate],
    added: &[sql::NewRow],
    sort: Option<&sql::Sort>,
    batch: usize,
    saved: &mut Saved,
) -> std::result::Result<(), Failure> {
    let (never, untyped) = (CancellationToken::new(), RunOptions::untyped());
    for statement in sql::begin_update(engine) {
        conn.run(statement, &untyped, &never, &mut |_| {}).await?;
    }
    // Deleting comes first, because that can free a value for another row.
    let places: Vec<_> = (0..rows.len()).filter(|ix| rows[*ix].delete).collect();
    let by_values = sql::identity(engine, table) == sql::Identity::Values;
    for places in places.chunks(if by_values { 1 } else { batch }) {
        let batch: Vec<_> = places.iter().map(|ix| &rows[*ix]).collect();
        delete_rows(conn, engine, table, &batch).await.map_err(|error| Failure {
            error: if batch.len() == 1 { name_row(table, batch[0], error) } else { error },
            in_batch: batch.len() > 1,
        })?;
        places.iter().for_each(|ix| saved.done[*ix] = true);
    }
    for ix in update_order(table, rows) {
        let row = &rows[ix];
        if !row.delete {
            let after = update_row(conn, engine, table, row).await;
            saved.rows[ix] = after.map_err(|error| name_row(table, row, error))?;
            saved.done[ix] = true;
        }
    }
    for (ix, row) in added.iter().enumerate() {
        let key = insert_row(conn, engine, table, row, sort).await.map_err(|error| {
            let number = if added.len() > 1 { format!(" {}", ix + 1) } else { String::new() };
            format!("New row{number}: {error}")
        })?;
        saved.added.push(key);
    }
    Ok(commit(conn).await?)
}

/// Without an answer nobody knows whether the server still got it.
async fn commit(conn: &mut Conn) -> Result<()> {
    let (never, untyped) = (CancellationToken::new(), RunOptions::untyped());
    let Err(error) = conn.run("COMMIT", &untyped, &never, &mut |_| {}).await else { return Ok(()) };
    if conn.run("SELECT 1", &untyped, &never, &mut |_| {}).await.is_ok() {
        return Err(error);
    }
    Err(format!(
        "The connection was lost at the very end, so it is not known whether this was saved. \
         Discard your changes to see what is in the database now, before you save them again.\n{error}"
    ))
}

async fn delete_rows(
    conn: &mut Conn,
    engine: Engine,
    table: &Table,
    rows: &[&sql::RowUpdate],
) -> Result<()> {
    let (count, delete) = sql::delete(engine, table, rows);
    if let Some(count) = count {
        let matches = first_value(conn, &count).await?.and_then(|n| n.parse().ok()).unwrap_or(0);
        check_matches(matches)?;
    }
    let never = CancellationToken::new();
    let done = conn.run(&delete, &RunOptions::untyped(), &never, &mut |_| {}).await;
    let done = done.map_err(|error| {
        if error.to_lowercase().contains("foreign key") {
            format!("Other rows still refer to this one, so it can't be deleted.\n{error}")
        } else {
            error
        }
    })?;
    if done.affected == rows.len() as u64 { Ok(()) } else { Err(CHANGED_ELSEWHERE.into()) }
}

/// Returns the key of the new row, if one column gives the order of the rows.
async fn insert_row(
    conn: &mut Conn,
    engine: Engine,
    table: &Table,
    row: &sql::NewRow,
    sort: Option<&sql::Sort>,
) -> Result<Option<String>> {
    let (insert, find) = sql::insert(engine, table, row, sort);
    let key = first_value(conn, &insert).await?;
    match find {
        // The row itself is there, so a failure here does not matter.
        Some(find) => Ok(first_value(conn, &find).await.ok().flatten()),
        None => Ok(key),
    }
}

/// Exactly one row has to be the one that is meant.
fn check_matches(matches: u64) -> Result<()> {
    match matches {
        0 => Err(CHANGED_ELSEWHERE.into()),
        1 => Ok(()),
        n => Err(format!(
            "This table has no primary key, and {n} rows are exactly the same as this one. \
             Nothing was saved, because it can't be told which of them you mean."
        )),
    }
}

async fn update_row(
    conn: &mut Conn,
    engine: Engine,
    table: &Table,
    row: &sql::RowUpdate,
) -> Result<Option<Vec<Option<String>>>> {
    let never = CancellationToken::new();
    let types = table.columns.iter().map(|c| ColumnMeta {
        name: c.name.clone(),
        type_name: c.type_name.clone(),
        kind: c.kind,
    });
    let typed = RunOptions { types: Some(types.collect()), ..Default::default() };
    let statements = sql::update(engine, table, row);
    let mut matches = 1;
    if let Some(count) = &statements.count {
        matches = first_value(conn, count).await?.and_then(|n| n.parse().ok()).unwrap_or(0);
    }
    let mut after = Chunk::default();
    if matches == 1 {
        let done = conn
            .run(&statements.update, &typed, &never, &mut |event| {
                if let Event::Rows(rows) = event {
                    after = rows;
                }
            })
            .await?;
        matches = done.affected;
    }
    check_matches(matches)?;
    if let Some(reload) = &statements.reload {
        // The change itself worked, so a failure here does not matter.
        let _ = conn
            .run(reload, &typed, &never, &mut |event| {
                if let Event::Rows(rows) = event {
                    after = rows;
                }
            })
            .await;
    }
    Ok((after.len() == 1).then(|| {
        (0..table.columns.len()).map(|col| after.get(0, col).map(str::to_string)).collect()
    }))
}

#[cfg(test)]
mod live_tests;
