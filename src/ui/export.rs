//! Writing result sets to CSV or JSON files.

use crate::db::{CancellationToken, Chunk, ColumnMeta, Conn, Database, Event, Kind, RunOptions};
use std::{
    collections::HashSet,
    io::{BufWriter, Write},
    path::{Path, PathBuf},
    sync::Arc,
};

/// What to export: rows in memory, or a query to run and stream to disk.
pub enum Rows {
    Loaded { columns: Vec<ColumnMeta>, chunks: Vec<Arc<Chunk>>, order: Option<Arc<Vec<u32>>> },
    Query { db: Arc<Database>, sql: String, columns: Vec<ColumnMeta> },
}

struct Writer<W: Write> {
    out: W,
    json: bool,
    columns: Vec<ColumnMeta>,
    /// Names of the columns in JSON.
    names: Vec<String>,
    rows: u64,
}

/// The names of the columns, numbered where several have the same one: JSON
/// readers keep only the last of them.
pub fn unique_names<'a>(names: impl Iterator<Item = &'a str>) -> Vec<String> {
    let names: Vec<_> = names.collect();
    let mut taken: HashSet<String> = names.iter().map(|name| name.to_string()).collect();
    let mut seen = HashSet::new();
    let unique = names.iter().map(|name| match seen.insert(*name) {
        true => name.to_string(),
        false => {
            let mut numbered = (2..).map(|n| format!("{name}_{n}"));
            numbered.find(|name| taken.insert(name.clone())).unwrap()
        }
    });
    unique.collect()
}

impl<W: Write> Writer<W> {
    fn new(mut out: W, json: bool, columns: Vec<ColumnMeta>) -> std::io::Result<Self> {
        if json {
            out.write_all(b"[")?;
        } else {
            let names: Vec<_> = columns.iter().map(|c| csv(&c.name)).collect();
            writeln!(out, "{}", names.join(","))?;
        }
        let names = unique_names(columns.iter().map(|c| &*c.name));
        Ok(Self { out, json, columns, names, rows: 0 })
    }

    fn row(&mut self, chunk: &Chunk, row: usize) -> std::io::Result<()> {
        if self.json {
            self.out.write_all(if self.rows == 0 { b"\n  {" } else { b",\n  {" })?;
            for (col, column) in self.columns.iter().enumerate() {
                if col > 0 {
                    self.out.write_all(b", ")?;
                }
                serde_json::to_writer(&mut self.out, &self.names[col])?;
                self.out.write_all(b": ")?;
                match chunk.get(row, col) {
                    None => self.out.write_all(b"null")?,
                    Some(text) => write_json(&mut self.out, column.kind, text)?,
                }
            }
            self.out.write_all(b"}")?;
        } else {
            for col in 0..self.columns.len() {
                if col > 0 {
                    self.out.write_all(b",")?;
                }
                if let Some(text) = chunk.get(row, col) {
                    self.out.write_all(csv(text).as_bytes())?;
                }
            }
            self.out.write_all(b"\n")?;
        }
        self.rows += 1;
        Ok(())
    }

    fn finish(mut self) -> std::io::Result<u64> {
        if self.json {
            self.out.write_all(b"\n]\n")?;
        }
        self.out.flush()?;
        Ok(self.rows)
    }
}

/// Numbers, booleans and JSON are written as is, so that large numbers keep
/// every digit.
pub fn write_json(out: &mut impl Write, kind: Kind, text: &str) -> std::io::Result<()> {
    let plain = matches!(kind, Kind::Integer | Kind::Number | Kind::Bool | Kind::Json);
    if plain && serde_json::from_str::<serde::de::IgnoredAny>(text).is_ok() {
        out.write_all(text.as_bytes())
    } else {
        Ok(serde_json::to_writer(out, text)?)
    }
}

/// NULL becomes an empty field and an empty string becomes `""`. Texts that
/// importers read as NULL are quoted too.
fn csv(text: &str) -> std::borrow::Cow<'_, str> {
    let is_null_word = text == "\\N" || text.eq_ignore_ascii_case("null");
    if text.is_empty() || is_null_word || text.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", text.replace('"', "\"\"")).into()
    } else {
        text.into()
    }
}

/// The name of a file that is not complete yet.
pub fn unfinished(path: &Path, n: u32) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(if n == 1 { ".part".into() } else { format!(".part{n}") });
    name.into()
}

/// Writes to `path` and returns the number of rows. The format follows the
/// extension, and `format` if that is neither `csv` nor `json`. An existing
/// file is only replaced once everything is written.
pub async fn write(
    rows: Rows,
    path: PathBuf,
    format: &str,
    cancel: CancellationToken,
) -> Result<u64, String> {
    let is = |format: &str| path.extension().is_some_and(|e| e.eq_ignore_ascii_case(format));
    let json = is("json") || format == "json" && !is("csv");
    // Replaces what a link points to, not the link.
    let path = std::fs::canonicalize(&path).unwrap_or(path);
    let mut n = 1;
    let (temporary, file) = loop {
        let temporary = unfinished(&path, n);
        // Never writes into a file of somebody else, or of another export.
        match std::fs::File::create_new(&temporary) {
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && n < 100 => n += 1,
            Err(e) => return Err(format!("Could not write {}: {e}", temporary.display())),
            Ok(file) => break (temporary, file),
        }
    };
    if let Ok(existing) = std::fs::metadata(&path) {
        // The new file can be read by the same people.
        let _ = file.set_permissions(existing.permissions());
    }
    let result = write_to(rows, file, &temporary, json, cancel).await.and_then(|count| {
        std::fs::rename(&temporary, &path)
            .map_err(|e| format!("Could not write {}: {e}", path.display()))?;
        Ok(count)
    });
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

async fn write_to(
    rows: Rows,
    file: std::fs::File,
    path: &Path,
    json: bool,
    cancel: CancellationToken,
) -> Result<u64, String> {
    let io = |e: std::io::Error| format!("Could not write {}: {e}", path.display());
    let file = BufWriter::with_capacity(1 << 20, file);
    match rows {
        Rows::Loaded { columns, chunks, order } => {
            let mut writer = Writer::new(file, json, columns).map_err(io)?;
            match order {
                None => {
                    for chunk in &chunks {
                        for row in 0..chunk.len() {
                            writer.row(chunk, row).map_err(io)?;
                        }
                    }
                }
                Some(order) => {
                    let starts = starts(&chunks);
                    for row in order.iter() {
                        let (chunk, row) = locate(&starts, *row as usize);
                        writer.row(&chunks[chunk], row).map_err(io)?;
                    }
                }
            }
            writer.finish().map_err(io)
        }
        Rows::Query { db, sql, columns } => {
            let mut conn = Conn::open(&db.config).await?;
            let mut writer = Writer::new(file, json, columns.clone()).map_err(io)?;
            let mut failure = None;
            let stop = cancel.child_token();
            let options = RunOptions {
                max_bytes: usize::MAX,
                types: Some(columns),
                max_binary: usize::MAX,
                ..Default::default()
            };
            let result = conn
                .run(&sql, &options, &stop, &mut |event| {
                    let chunk = match event {
                        Event::Rows(chunk) => chunk,
                        // Only the values say what is in a column without a type.
                        Event::Columns(found) => {
                            for (column, found) in writer.columns.iter_mut().zip(found) {
                                if column.kind == Kind::Other {
                                    column.kind = found.kind;
                                }
                            }
                            return;
                        }
                    };
                    for row in 0..chunk.len() {
                        if failure.is_some() {
                            return;
                        }
                        if let Err(error) = writer.row(&chunk, row) {
                            failure = Some(io(error));
                            stop.cancel();
                        }
                    }
                })
                .await;
            if let Some(failure) = failure {
                return Err(failure);
            }
            result?;
            writer.finish().map_err(io)
        }
    }
}

/// First row number of every chunk.
pub fn starts(chunks: &[Arc<Chunk>]) -> Vec<usize> {
    let mut next = 0;
    chunks
        .iter()
        .map(|chunk| {
            let start = next;
            next += chunk.len();
            start
        })
        .collect()
}

/// Chunk index and row within that chunk.
pub fn locate(starts: &[usize], row: usize) -> (usize, usize) {
    let chunk = starts.partition_point(|start| *start <= row).saturating_sub(1);
    (chunk, row - starts.get(chunk).copied().unwrap_or(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows() -> Rows {
        let mut a = Chunk::new(2);
        for (n, text) in [("1", Some("a,\"b\"")), ("12345678901234567890", None)] {
            a.push(n);
            match text {
                Some(text) => a.push(text),
                None => a.push_null(),
            }
            a.end_row();
        }
        let mut b = Chunk::new(2);
        b.push("3");
        b.push("");
        b.end_row();
        Rows::Loaded {
            columns: vec![ColumnMeta::new("id", "integer"), ColumnMeta::new("te xt", "text")],
            chunks: vec![Arc::new(a), Arc::new(b)],
            order: Some(Arc::new(vec![2, 0, 1])),
        }
    }

    #[tokio::test]
    async fn writes_csv_and_json() {
        let dir = std::env::temp_dir().join(format!("skibidi-export-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let csv = dir.join("a.csv");
        assert_eq!(write(rows(), csv.clone(), "csv", CancellationToken::new()).await, Ok(3));
        assert_eq!(
            std::fs::read_to_string(&csv).unwrap(),
            "id,te xt\n3,\"\"\n1,\"a,\"\"b\"\"\"\n12345678901234567890,\n"
        );
        let json = dir.join("a.json");
        write(rows(), json.clone(), "json", CancellationToken::new()).await.unwrap();
        let text = std::fs::read_to_string(&json).unwrap();
        assert!(text.contains("\"id\": 12345678901234567890, \"te xt\": null"), "{text}");
        serde_json::from_str::<serde_json::Value>(&text).unwrap();
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);

        // Another name keeps the format, and nothing else is touched.
        let other = dir.join("a.txt");
        let part = unfinished(&other, 1);
        std::fs::write(&part, "mine").unwrap();
        write(rows(), other.clone(), "json", CancellationToken::new()).await.unwrap();
        assert_eq!(std::fs::read_to_string(&other).unwrap(), text);
        assert_eq!(std::fs::read_to_string(&part).unwrap(), "mine");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 4);
        // A failure leaves the old file as it was.
        let error = write(rows(), dir.join("none/a.csv"), "csv", CancellationToken::new()).await;
        assert!(error.unwrap_err().contains("Could not write"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let link = dir.join("link.csv");
            std::os::unix::fs::symlink(&other, &link).unwrap();
            std::fs::set_permissions(&other, std::fs::Permissions::from_mode(0o600)).unwrap();
            write(rows(), link.clone(), "csv", CancellationToken::new()).await.unwrap();
            assert!(link.is_symlink());
            assert!(std::fs::read_to_string(&other).unwrap().starts_with("id,te xt"));
            assert_eq!(other.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn names_are_unique() {
        let names = ["id", "a", "id", "id_2", "id"];
        assert_eq!(unique_names(names.into_iter()), ["id", "a", "id_3", "id_2", "id_4"]);
    }

    /// Exports a table of a new SQLite database to a file with this extension.
    async fn exported(setup: &str, table: &str, extension: &str) -> String {
        static COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let count = COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("skibidi-table-{}-{count}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.db");
        std::fs::write(&path, "").unwrap();
        let config = crate::db::ConnectionConfig::sqlite(path.to_string_lossy());
        let mut conn = Conn::open(&config).await.unwrap();
        let never = CancellationToken::new();
        for statement in setup.split(';') {
            conn.run(statement, &RunOptions::default(), &never, &mut |_| {}).await.unwrap();
        }
        let db = Database::connect(config).await.unwrap();
        let schema = db.schema().await.unwrap();
        let table = schema.tables.iter().find(|t| t.name == table).unwrap();
        let columns: Vec<_> =
            table.columns.iter().map(|c| ColumnMeta::new(&c.name, &c.type_name)).collect();
        let sql = crate::db::sql::export(db.engine(), table, &columns, &[], None);
        let path = dir.join(format!("a.{extension}"));
        write(Rows::Query { db, sql, columns }, path.clone(), extension, never).await.unwrap();
        let text = std::fs::read_to_string(path).unwrap();
        // Windows refuses while the database is still being closed.
        let result = std::fs::remove_dir_all(dir);
        assert!(cfg!(windows) || result.is_ok(), "{result:?}");
        text
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn null_differs_from_texts() {
        let setup = "CREATE TABLE t (a text); \
                     INSERT INTO t VALUES (NULL), (''), ('\\N'), ('null'), ('x')";
        assert_eq!(exported(setup, "t", "csv").await, "a\n\n\"\"\n\"\\N\"\n\"null\"\nx\n");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn numbers_without_a_type_are_numbers() {
        let setup = "CREATE TABLE t (a, b); INSERT INTO t VALUES (1.5, 'x'), ('007', 2); \
                     CREATE VIEW v AS SELECT count(*) AS n FROM t";
        assert_eq!(exported(setup, "v", "json").await, "[\n  {\"n\": 2}\n]\n");
        let table = "[\n  {\"a\": 1.5, \"b\": \"x\"},\n  {\"a\": \"007\", \"b\": \"2\"}\n]\n";
        assert_eq!(exported(setup, "t", "json").await, table);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn long_binary_values_are_complete() {
        let setup = "CREATE TABLE t (b blob); INSERT INTO t VALUES (zeroblob(100000))";
        let text = exported(setup, "t", "csv").await;
        assert_eq!(text, format!("b\n0x{}\n", "00".repeat(100_000)));
    }
}
