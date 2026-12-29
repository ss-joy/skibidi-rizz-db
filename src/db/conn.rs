//! One physical connection to any of the engines.

use super::{
    CANCELLED, CancellationToken, Chunk, ColumnMeta, ConnectionConfig, Engine, Kind, Result,
    SslMode,
    rows::{MAX_HEX_BYTES, write_bytea, write_hex},
    sql,
};
use futures::{StreamExt, future::BoxFuture};
use mysql_async::prelude::Queryable;
use std::{fmt::Write, sync::Arc, time::Duration};
use tokio_postgres::tls::MakeTlsConnect;
use tokio_postgres_rustls::MakeRustlsConnect;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a server may take to confirm a cancel before we hang up on it.
const CANCEL_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a connection from the pool may take to show that it still works.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(3);
/// The first batch is small so that rows show up immediately.
const FIRST_BATCH: usize = 200;
const BATCH: usize = 5000;
/// Rows with long values are passed on earlier, to save memory.
const BATCH_BYTES: usize = 8 << 20;

pub enum Event {
    /// Sent once per statement that returns rows, before any rows.
    Columns(Vec<ColumnMeta>),
    Rows(Chunk),
}

#[derive(Clone, Debug)]
pub struct RunOptions {
    pub max_rows: usize,
    pub max_bytes: usize,
    /// Column types, when the caller knows them already.
    pub types: Option<Vec<ColumnMeta>>,
    /// Longer binary values are abbreviated.
    pub max_binary: usize,
}

impl Default for RunOptions {
    fn default() -> Self {
        Self { max_rows: usize::MAX, max_bytes: 512 << 20, types: None, max_binary: MAX_HEX_BYTES }
    }
}

impl RunOptions {
    /// Skips the extra round trip PostgreSQL needs to look up column types.
    pub fn untyped() -> Self {
        Self { types: Some(Vec::new()), ..Default::default() }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Done {
    pub affected: u64,
    /// More rows were available than the limits allowed.
    pub truncated: bool,
    /// A procedure returned more than one result, and this is the first.
    pub more_results: bool,
}

const NO_ANSWER: &str = "The server did not react to the cancel request, so the connection was \
     closed. The statement may still be running there.";

pub enum Conn {
    Sqlite(rusqlite::Connection),
    Postgres {
        client: tokio_postgres::Client,
        tls: PostgresTls,
        in_transaction: bool,
        /// The server did not answer, so there is no use in asking again.
        lost: bool,
    },
    Mysql {
        conn: mysql_async::Conn,
        opts: mysql_async::Opts,
        in_transaction: bool,
        lost: bool,
    },
}

/// Collects rows into batches and enforces the limits.
struct Batcher<'a> {
    sink: &'a mut (dyn FnMut(Event) + Send),
    chunk: Chunk,
    batch: usize,
    rows: usize,
    bytes: usize,
    options: &'a RunOptions,
}

impl<'a> Batcher<'a> {
    fn new(sink: &'a mut (dyn FnMut(Event) + Send), options: &'a RunOptions) -> Self {
        Self { sink, chunk: Chunk::new(0), batch: FIRST_BATCH, rows: 0, bytes: 0, options }
    }

    fn columns(&mut self, columns: Vec<ColumnMeta>) {
        self.flush();
        self.chunk = Chunk::new(columns.len());
        (self.sink)(Event::Columns(columns));
    }

    fn is_full(&self) -> bool {
        self.rows >= self.options.max_rows
            || self.bytes + self.chunk.bytes() >= self.options.max_bytes
    }

    fn end_row(&mut self) {
        self.chunk.end_row();
        self.rows += 1;
        if self.chunk.len() >= self.batch || self.chunk.bytes() >= BATCH_BYTES {
            self.batch = BATCH;
            self.flush();
        }
    }

    fn flush(&mut self) {
        if self.chunk.len() > 0 {
            self.bytes += self.chunk.bytes();
            let empty = Chunk::new(self.chunk.width());
            (self.sink)(Event::Rows(std::mem::replace(&mut self.chunk, empty)));
        }
    }
}

/// Repeats a server-side cancel request from the moment `stop` fires until
/// the statement has ended.
struct Canceller {
    stop: CancellationToken,
    done: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

impl Canceller {
    fn new(
        cancel: &CancellationToken,
        request: impl Fn() -> BoxFuture<'static, ()> + Send + Sync + 'static,
    ) -> Self {
        let stop = cancel.child_token();
        let done = CancellationToken::new();
        let task = tokio::spawn({
            let (stop, done) = (stop.clone(), done.clone());
            async move {
                tokio::select! {
                    _ = stop.cancelled() => {}
                    _ = done.cancelled() => return,
                }
                loop {
                    // A request can arrive before the statement does.
                    request().await;
                    tokio::select! {
                        _ = done.cancelled() => return,
                        _ = tokio::time::sleep(Duration::from_millis(300)) => {}
                    }
                }
            }
        });
        Self { stop, done, task }
    }

    async fn overdue(stop: CancellationToken) {
        stop.cancelled().await;
        tokio::time::sleep(CANCEL_TIMEOUT).await;
    }

    /// Returns whether a cancel request was sent.
    async fn finish(self) -> bool {
        let sent = self.stop.is_cancelled();
        self.done.cancel();
        let _ = tokio::time::timeout(CANCEL_TIMEOUT, self.task).await;
        sent
    }
}

impl Conn {
    pub async fn open(config: &ConnectionConfig) -> Result<Self> {
        Self::open_with(config, false).await
    }

    /// With `count_matches`, MySQL reports how many rows an update found, not
    /// how many of them it had to change. The others always do that.
    pub async fn open_with(config: &ConnectionConfig, count_matches: bool) -> Result<Self> {
        let open = async {
            match config.engine {
                Engine::Sqlite => {
                    let path = config.path.clone();
                    tokio::task::spawn_blocking(move || open_sqlite(&path))
                        .await
                        .map_err(|e| e.to_string())?
                }
                // Too large for the stack of everything that opens one.
                Engine::Postgres => Box::pin(open_postgres(config)).await,
                Engine::Mysql => Box::pin(open_mysql(config, count_matches)).await,
            }
        };
        tokio::time::timeout(CONNECT_TIMEOUT, open).await.unwrap_or_else(|_| {
            Err(format!(
                "{}:{} did not answer within {} seconds",
                config.host,
                config.port,
                CONNECT_TIMEOUT.as_secs()
            ))
        })
    }

    pub fn is_usable(&self) -> bool {
        match self {
            Conn::Sqlite(_) => true,
            Conn::Postgres { client, lost, .. } => !lost && !client.is_closed(),
            Conn::Mysql { conn, lost, .. } => !lost && !conn.is_disconnected(),
        }
    }

    pub fn in_transaction(&self) -> bool {
        match self {
            Conn::Sqlite(conn) => !conn.is_autocommit(),
            Conn::Postgres { in_transaction, .. } | Conn::Mysql { in_transaction, .. } => {
                *in_transaction
            }
        }
    }

    fn engine(&self) -> Engine {
        match self {
            Conn::Sqlite(_) => Engine::Sqlite,
            Conn::Postgres { .. } => Engine::Postgres,
            Conn::Mysql { .. } => Engine::Mysql,
        }
    }

    /// Whether the server is still there.
    pub async fn answers(&mut self) -> bool {
        let ping = async {
            match self {
                Conn::Sqlite(_) => true,
                Conn::Postgres { client, .. } => client.simple_query("").await.is_ok(),
                Conn::Mysql { conn, .. } => conn.ping().await.is_ok(),
            }
        };
        tokio::time::timeout(ANSWER_TIMEOUT, ping).await.unwrap_or(false)
    }

    pub async fn version(&mut self) -> Result<String> {
        let statement = match self {
            Conn::Sqlite(_) => return Ok(format!("SQLite {}", rusqlite::version())),
            Conn::Postgres { .. } => "SHOW server_version",
            Conn::Mysql { .. } => "SELECT VERSION()",
        };
        let mut version = String::new();
        self.run(statement, &RunOptions::untyped(), &CancellationToken::new(), &mut |event| {
            if let Event::Rows(rows) = event {
                version = rows.get(0, 0).unwrap_or("").to_string();
            }
        })
        .await?;
        let number = version.split([' ', '-']).next().unwrap_or("");
        Ok(match self {
            Conn::Postgres { .. } => format!("PostgreSQL {number}"),
            _ if version.contains("MariaDB") => format!("MariaDB {number}"),
            _ => format!("MySQL {number}"),
        })
    }

    /// Runs exactly one statement, streaming rows into `sink`.
    pub async fn run(
        &mut self,
        statement: &str,
        options: &RunOptions,
        cancel: &CancellationToken,
        sink: &mut (dyn FnMut(Event) + Send),
    ) -> Result<Done> {
        if cancel.is_cancelled() {
            return Err(CANCELLED.into());
        }
        let mut batcher = Batcher::new(sink, options);
        let result = match self {
            Conn::Postgres { lost: true, .. } | Conn::Mysql { lost: true, .. } => {
                return Err("The connection was lost".into());
            }
            Conn::Sqlite(conn) => run_sqlite(conn, statement, cancel, &mut batcher),
            Conn::Postgres { client, tls, in_transaction, lost } => {
                let effect = sql::transaction_effect(statement);
                // PostgreSQL takes back a failed transaction without calling
                // it an error.
                let failed =
                    *in_transaction && sql::commits(statement) && has_failed(client).await;
                let mut result =
                    run_postgres(client, tls, *in_transaction, statement, cancel, &mut batcher)
                        .await;
                *lost = result.as_ref().is_err_and(|error| error == NO_ANSWER);
                match (&result, effect) {
                    (Ok(_), Some(open)) => *in_transaction = open,
                    (Err(_), Some(false)) if *in_transaction && !*lost => {
                        *in_transaction = client.is_closed() || has_failed(client).await;
                    }
                    _ => {}
                }
                if failed && result.is_ok() {
                    result = Err("An earlier statement of this transaction had failed, so \
                                  nothing could be committed."
                        .into());
                }
                result
            }
            Conn::Mysql { conn, opts, in_transaction, lost } => {
                let result = run_mysql(conn, opts, statement, cancel, &mut batcher).await;
                *lost = result.as_ref().is_err_and(|error| error == NO_ANSWER);
                // After an error the state is not known. A deadlock ends the
                // transaction, for example.
                if result.is_err() && *in_transaction && !*lost && !conn.is_disconnected() {
                    let ask = conn.query_drop("DO 0");
                    *lost = tokio::time::timeout(CANCEL_TIMEOUT, ask).await.is_err();
                }
                if let Some(ok) = conn.last_ok_packet() {
                    use mysql_async::consts::StatusFlags;
                    *in_transaction = ok.status_flags().contains(StatusFlags::SERVER_STATUS_IN_TRANS);
                }
                result
            }
        };
        if cancel.is_cancelled() {
            // What has been carried out before the request arrived is not
            // called cancelled.
            let cancelled = match &result {
                Ok(_) => sql::only_reads(self.engine(), statement),
                Err(_) => self.is_usable(),
            };
            if cancelled {
                return Err(CANCELLED.into());
            }
        }
        batcher.flush();
        result
    }
}

/// The connection of a query tab. It is kept between runs, so that transactions
/// and settings stay, and is only opened again when nothing gets lost by that.
#[derive(Default)]
pub struct Session {
    conn: Option<Conn>,
    /// There are settings or temporary tables.
    changed: bool,
}

impl Session {
    pub fn in_transaction(&self) -> bool {
        self.conn.as_ref().is_some_and(Conn::in_transaction)
    }

    pub async fn run(
        &mut self,
        config: &ConnectionConfig,
        statement: &str,
        options: &RunOptions,
        cancel: &CancellationToken,
        sink: &mut (dyn FnMut(Event) + Send),
    ) -> Result<Done> {
        if self.conn.as_ref().is_some_and(|conn| !conn.is_usable())
            && let Some(lost) = self.give_up()
        {
            return Err(format!(
                "{lost}\nThis statement was not run. Run it again to go on with a new connection."
            ));
        }
        if self.conn.is_none() {
            self.conn = Some(tokio::select! {
                conn = Conn::open(config) => conn?,
                _ = cancel.cancelled() => return Err(CANCELLED.into()),
            });
        }
        let conn = self.conn.as_mut().expect("just opened");
        let was_open = conn.in_transaction();
        let result = conn.run(statement, options, cancel, sink).await;
        let Err(error) = result else {
            self.changed |= sql::changes_session(statement);
            return result;
        };
        if conn.is_usable() {
            let ended = was_open && !conn.in_transaction();
            let note = if ended { "\nThe transaction was rolled back and is closed." } else { "" };
            return Err(format!("{error}{note}"));
        }
        let unknown = if was_open { sql::commits(statement) } else { !sql::only_reads(config.engine, statement) };
        let mut message = error;
        if unknown {
            self.give_up();
            message += "\nThe connection was lost, so it is not known whether this took effect.";
        } else if let Some(lost) = self.give_up() {
            message = format!("{message}\n{lost}");
        }
        Err(message)
    }

    /// Forgets a connection that is gone. Returns what was lost with it.
    fn give_up(&mut self) -> Option<&'static str> {
        let in_transaction = self.in_transaction();
        self.conn = None;
        let changed = std::mem::take(&mut self.changed);
        if in_transaction {
            Some("The connection was lost, so the open transaction was rolled back.")
        } else if changed {
            Some("The connection was lost, and with it the settings and temporary tables of this tab.")
        } else {
            None
        }
    }
}

// SQLite

fn open_sqlite(path: &str) -> Result<Conn> {
    use rusqlite::OpenFlags;
    if path.is_empty() {
        return Err("Choose a database file".into());
    }
    // Never create a file: a typo in the path should be an error.
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let open = || -> rusqlite::Result<rusqlite::Connection> {
        let conn = rusqlite::Connection::open_with_flags(path, flags)?;
        conn.busy_timeout(Duration::from_secs(5))?;
        // In KiB, for each connection. The system keeps the file in memory as well.
        conn.pragma_update(None, "cache_size", -16384)?;
        // Not mapped into memory: a file that gets shorter while it is read, or
        // a disk that goes away, would end the program instead of the query.
        conn.pragma_update(None, "mmap_size", 0)?;
        conn.pragma_update(None, "foreign_keys", true)?;
        // The first real read; fails when the file is not a database.
        conn.query_row("SELECT count(*) FROM sqlite_schema", [], |_| Ok(()))?;
        Ok(conn)
    };
    open().map(Conn::Sqlite).map_err(|error| {
        // It can also be in a folder that this user may not look into.
        match std::path::Path::new(path).try_exists() {
            Ok(false) => format!("{path} does not exist"),
            _ => sqlite_error(error),
        }
    })
}

fn sqlite_error(error: rusqlite::Error) -> String {
    match error {
        rusqlite::Error::SqliteFailure(_, Some(message)) => message,
        rusqlite::Error::SqlInputError { msg, .. } => msg,
        other => other.to_string(),
    }
}

fn run_sqlite(
    conn: &mut rusqlite::Connection,
    statement: &str,
    cancel: &CancellationToken,
    out: &mut Batcher,
) -> Result<Done> {
    use rusqlite::types::ValueRef;

    // SQLite would stop there, and `DELETE FROM t \0 WHERE …` lose its condition.
    if statement.contains('\0') {
        return Err("The statement contains an invalid character (NUL)".into());
    }
    let interrupt = conn.get_interrupt_handle();
    let watcher = tokio::spawn({
        let cancel = cancel.clone();
        async move {
            cancel.cancelled().await;
            loop {
                interrupt.interrupt();
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    });
    let max_binary = out.options.max_binary;
    let result = tokio::task::block_in_place(|| -> rusqlite::Result<Done> {
        let mut stmt = conn.prepare(statement)?;
        if stmt.column_count() == 0 {
            let affected = stmt.raw_execute()? as u64;
            return Ok(Done { affected, ..Default::default() });
        }
        // Only panics tell about names that are not valid UTF-8.
        let columns = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let columns = stmt.columns();
            columns.map(|c| ColumnMeta::new(c.name(), c.decl_type().unwrap_or(""))).collect()
        }));
        let mut columns: Vec<ColumnMeta> = columns.map_err(|_| {
            let message = "The name or type of a column is not valid UTF-8. Give it another name with AS.";
            rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(1), Some(message.into()))
        })?;
        let width = columns.len();
        let mut done = Done::default();
        let mut started = false;
        let mut rows = stmt.raw_query();
        while let Some(row) = rows.next()? {
            if !started {
                // Expressions have no declared type, and others may not say
                // much; go by the first value.
                for (ix, column) in columns.iter_mut().enumerate() {
                    if column.kind == Kind::Other {
                        column.kind = match row.get_ref(ix)? {
                            ValueRef::Integer(_) => Kind::Integer,
                            ValueRef::Real(_) => Kind::Number,
                            ValueRef::Text(_) => Kind::Text,
                            _ => Kind::Other,
                        };
                    }
                }
                out.columns(std::mem::take(&mut columns));
                started = true;
            }
            if out.is_full() {
                done.truncated = true;
                break;
            }
            for ix in 0..width {
                match row.get_ref(ix)? {
                    ValueRef::Null => out.chunk.push_null(),
                    ValueRef::Integer(n) => out.chunk.push_with(|s| {
                        let _ = write!(s, "{n}");
                    }),
                    ValueRef::Real(n) => out.chunk.push_with(|s| {
                        let _ = write!(s, "{n:?}");
                    }),
                    ValueRef::Text(bytes) => out.chunk.push(&String::from_utf8_lossy(bytes)),
                    ValueRef::Blob(bytes) => out.chunk.push_with(|s| write_hex(s, bytes, max_binary)),
                }
            }
            out.end_row();
        }
        if !started {
            out.columns(columns);
        }
        Ok(done)
    });
    watcher.abort();
    result.map_err(sqlite_error)
}

// TLS

#[derive(Debug)]
struct AcceptAnyCertificate(rustls::crypto::CryptoProvider);

impl rustls::client::danger::ServerCertVerifier for AcceptAnyCertificate {
    fn verify_server_cert(
        &self,
        _: &rustls::pki_types::CertificateDer<'_>,
        _: &[rustls::pki_types::CertificateDer<'_>],
        _: &rustls::pki_types::ServerName<'_>,
        _: &[u8],
        _: rustls::pki_types::UnixTime,
    ) -> std::result::Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

// Ring lacks post-quantum key exchange, but builds without extra tools.
#[allow(deprecated)]
fn crypto_provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}

fn tls_config(mode: SslMode) -> Result<rustls::ClientConfig> {
    let provider = crypto_provider();
    let builder = rustls::ClientConfig::builder_with_provider(Arc::new(provider.clone()))
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?;
    if mode != SslMode::Verify {
        return Ok(builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AcceptAnyCertificate(provider)))
            .with_no_client_auth());
    }
    let mut roots = rustls::RootCertStore::empty();
    roots.add_parsable_certificates(trusted_certificates()?);
    Ok(builder.with_root_certificates(roots).with_no_client_auth())
}

/// The certificates this computer trusts, without those that can't be read.
fn trusted_certificates() -> Result<Vec<rustls::pki_types::CertificateDer<'static>>> {
    let mut certificates = rustls_native_certs::load_native_certs().certs;
    certificates.retain(|c| rustls::RootCertStore::empty().add(c.clone()).is_ok());
    if certificates.is_empty() {
        return Err("No trusted certificates are installed on this computer".into());
    }
    Ok(certificates)
}

// PostgreSQL

/// Prepares encryption for a socket file as well, which has no host name. It
/// is not used there, but has to exist.
#[derive(Clone)]
pub struct PostgresTls(MakeRustlsConnect);

impl<S> MakeTlsConnect<S> for PostgresTls
where
    MakeRustlsConnect: MakeTlsConnect<S>,
{
    type Stream = <MakeRustlsConnect as MakeTlsConnect<S>>::Stream;
    type TlsConnect = <MakeRustlsConnect as MakeTlsConnect<S>>::TlsConnect;
    type Error = <MakeRustlsConnect as MakeTlsConnect<S>>::Error;

    fn make_tls_connect(
        &mut self,
        host: &str,
    ) -> std::result::Result<Self::TlsConnect, Self::Error> {
        self.0.make_tls_connect(if host.is_empty() { "localhost" } else { host })
    }
}

async fn open_postgres(config: &ConnectionConfig) -> Result<Conn> {
    use tokio_postgres::config::SslMode as PgSsl;
    let mut pg = tokio_postgres::Config::new();
    pg.host(&config.host)
        .port(config.port)
        .user(&config.user)
        .dbname(if config.database.is_empty() { "postgres" } else { &config.database })
        .application_name("Skibidi Rizz DB")
        .connect_timeout(CONNECT_TIMEOUT)
        .keepalives_idle(Duration::from_secs(60))
        .ssl_mode(match config.ssl {
            // Nothing leaves the computer through a socket file.
            _ if config.host.starts_with('/') => PgSsl::Disable,
            SslMode::Disable => PgSsl::Disable,
            SslMode::Prefer => PgSsl::Prefer,
            SslMode::Require | SslMode::Verify => PgSsl::Require,
        });
    if !config.password.is_empty() {
        pg.password(&config.password);
    }
    let tls = PostgresTls(MakeRustlsConnect::new(tls_config(config.ssl)?));
    let mut with_options = pg.clone();
    // Table browsing without a primary key relies on a stable scan order.
    with_options.options("-c synchronize_seqscans=off -c standard_conforming_strings=on");
    let mut result = with_options.connect(tls.clone()).await;
    // Poolers such as PgBouncer turn away settings they don't know.
    let refused = |error: &tokio_postgres::Error| {
        error.as_db_error().is_some_and(|e| e.message().contains("unsupported startup parameter"))
    };
    let pooled = result.as_ref().is_err_and(refused);
    if pooled {
        result = pg.connect(tls.clone()).await;
    }
    let (client, connection) = result.map_err(postgres_error)?;
    tokio::spawn(async move {
        let _ = connection.await;
    });
    if pooled {
        let settings = "SET synchronize_seqscans = off; SET standard_conforming_strings = on";
        client.batch_execute(settings).await.map_err(postgres_error)?;
    }
    Ok(Conn::Postgres { client, tls, in_transaction: false, lost: false })
}

fn postgres_error(error: tokio_postgres::Error) -> String {
    if let Some(db) = error.as_db_error() {
        let mut message = db.message().to_string();
        for (label, extra) in [("", db.detail()), ("Hint: ", db.hint())] {
            if let Some(extra) = extra {
                let _ = write!(message, "\n{label}{extra}");
            }
        }
        return message;
    }
    match with_source(&error) {
        text if text.ends_with("password missing") => "The server asks for a password".into(),
        text => text,
    }
}

fn with_source(error: &dyn std::error::Error) -> String {
    let mut message = error.to_string();
    let mut source = error.source();
    while let Some(error) = source {
        let text = error.to_string();
        if !message.contains(&text) {
            let _ = write!(message, ": {text}");
        }
        source = error.source();
    }
    message
}

/// Whether an error has made the open transaction useless.
async fn has_failed(client: &tokio_postgres::Client) -> bool {
    use tokio_postgres::error::SqlState;
    let asked = tokio::time::timeout(CANCEL_TIMEOUT, client.simple_query("SELECT 1")).await;
    asked.is_ok_and(|result| {
        result.is_err_and(|error| error.code() == Some(&SqlState::IN_FAILED_SQL_TRANSACTION))
    })
}

async fn run_postgres(
    client: &tokio_postgres::Client,
    tls: &PostgresTls,
    in_transaction: bool,
    statement: &str,
    cancel: &CancellationToken,
    out: &mut Batcher<'_>,
) -> Result<Done> {
    use tokio_postgres::SimpleQueryMessage::*;

    if sql::copies_through_client(statement) {
        return Err("COPY … FROM STDIN and TO STDOUT only work in programs like psql. \
                    Use Import CSV or an export instead."
            .into());
    }
    // Cancelling takes back what the statement does, also in an open
    // transaction. There the remaining rows are read and dropped.
    let may_stop = !in_transaction && sql::only_reads(Engine::Postgres, statement);
    let canceller = Canceller::new(cancel, {
        let (token, tls) = (client.cancel_token(), tls.clone());
        move || {
            let (token, tls) = (token.clone(), tls.clone());
            Box::pin(async move {
                let _ = token.cancel_query(tls).await;
            })
        }
    });
    let stop = canceller.stop.clone();
    let body = async {
        // The simple protocol returns every type as text, but without saying
        // what the types are.
        let types = match &out.options.types {
            Some(types) => types.clone(),
            None if sql::returns_rows(statement) => client
                .prepare(statement)
                .await
                .map_err(postgres_error)?
                .columns()
                .iter()
                .map(|c| {
                    let type_name = c.type_().name();
                    let kind = Kind::of(Engine::Postgres, type_name);
                    ColumnMeta { name: c.name().into(), type_name: type_name.into(), kind }
                })
                .collect(),
            None => Vec::new(),
        };
        let mut bools: Vec<bool> = Vec::new();
        let mut binary: Vec<bool> = Vec::new();
        let max_binary = out.options.max_binary;
        let mut done = Done::default();
        let stream = client.simple_query_raw(statement).await.map_err(postgres_error)?;
        let mut stream = std::pin::pin!(stream);
        while let Some(message) = stream.next().await {
            match message {
                Ok(RowDescription(names)) => {
                    let columns: Vec<_> = if types.len() == names.len() {
                        types.clone()
                    } else {
                        names.iter().map(|c| ColumnMeta::new(c.name(), "")).collect()
                    };
                    bools = columns.iter().map(|c| c.kind == Kind::Bool).collect();
                    binary = columns.iter().map(|c| c.type_name == "bytea").collect();
                    out.columns(columns);
                }
                Ok(Row(row)) => {
                    if done.truncated {
                        continue;
                    }
                    if out.is_full() {
                        done.truncated = true;
                        if may_stop {
                            stop.cancel();
                        }
                        continue;
                    }
                    for (ix, is_bool) in bools.iter().enumerate() {
                        match row.try_get(ix).map_err(postgres_error)? {
                            None => out.chunk.push_null(),
                            Some("t") if *is_bool => out.chunk.push("true"),
                            Some("f") if *is_bool => out.chunk.push("false"),
                            Some(text) if binary[ix] => {
                                out.chunk.push_with(|s| write_bytea(s, text, max_binary))
                            }
                            Some(text) => out.chunk.push(text),
                        }
                    }
                    out.end_row();
                }
                Ok(CommandComplete(rows)) => done.affected = rows,
                Ok(_) => {}
                Err(_) if done.truncated && may_stop => break,
                Err(error) => return Err(postgres_error(error)),
            }
        }
        Ok(done)
    };
    let result = tokio::select! {
        result = body => result,
        _ = Canceller::overdue(canceller.stop.clone()) => Err(NO_ANSWER.into()),
    };
    if result.as_ref().is_err_and(|error| error == NO_ANSWER) {
        canceller.task.abort();
        return result;
    }
    if canceller.finish().await {
        // Absorbs a cancel request that arrived too late for its statement.
        let absorb = client.simple_query("SELECT 1");
        if tokio::time::timeout(CANCEL_TIMEOUT, absorb).await.is_err() {
            return Err(NO_ANSWER.into());
        }
    }
    result
}

// MySQL

async fn open_mysql(config: &ConnectionConfig, count_matches: bool) -> Result<Conn> {
    let _ = crypto_provider().install_default();
    // The same as for PostgreSQL, not the list that is built into the driver.
    let roots = match config.ssl {
        SslMode::Verify => trusted_certificates()?,
        _ => Vec::new(),
    };
    let build = |tls: bool| -> mysql_async::Opts {
        let ssl = tls.then(|| {
            let lax = config.ssl != SslMode::Verify;
            mysql_async::SslOpts::default()
                .with_disable_built_in_roots(!lax)
                .with_root_certs(roots.iter().map(|root| root.to_vec().into()).collect())
                .with_danger_accept_invalid_certs(lax)
                .with_danger_skip_domain_validation(lax)
        });
        let mut opts = mysql_async::OptsBuilder::default()
            .tcp_port(config.port)
            .user(Some(config.user.clone()))
            .pass((!config.password.is_empty()).then(|| config.password.clone()))
            .db_name((!config.database.is_empty()).then(|| config.database.clone()))
            .prefer_socket(false)
            .client_found_rows(count_matches)
            .tcp_keepalive(Some(Duration::from_secs(60)))
            .ssl_opts(ssl);
        if config.host.starts_with('/') {
            opts = opts.socket(Some(config.host.clone()));
        } else {
            opts = opts.ip_or_hostname(config.host.clone());
        }
        opts.into()
    };
    let tls = config.ssl != SslMode::Disable && !config.host.starts_with('/');
    let mut opts = build(tls);
    let mut result = mysql_async::Conn::new(opts.clone()).await;
    if let (Err(error), SslMode::Prefer, true) = (&result, config.ssl, tls) {
        // Wrong credentials would fail the same way without encryption.
        if !matches!(error, mysql_async::Error::Server(_)) {
            opts = build(false);
            result = mysql_async::Conn::new(opts.clone()).await;
        }
    }
    let conn = result.map_err(mysql_error)?;
    Ok(Conn::Mysql { conn, opts, in_transaction: false, lost: false })
}

fn mysql_error(error: mysql_async::Error) -> String {
    match &error {
        mysql_async::Error::Server(server) => server.message.clone(),
        // The driver says this twice.
        _ => with_source(&error).trim_start_matches("Input/output error: ").to_string(),
    }
}

fn mysql_column(column: &mysql_async::Column) -> ColumnMeta {
    use mysql_async::consts::ColumnType::*;
    const BINARY_CHARSET: u16 = 63;
    let binary = column.character_set() == BINARY_CHARSET;
    let (type_name, kind) = match column.column_type() {
        MYSQL_TYPE_TINY => ("tinyint", Kind::Integer),
        MYSQL_TYPE_SHORT => ("smallint", Kind::Integer),
        MYSQL_TYPE_INT24 => ("mediumint", Kind::Integer),
        MYSQL_TYPE_LONG => ("int", Kind::Integer),
        MYSQL_TYPE_LONGLONG => ("bigint", Kind::Integer),
        MYSQL_TYPE_YEAR => ("year", Kind::Integer),
        MYSQL_TYPE_BIT => ("bit", Kind::Integer),
        MYSQL_TYPE_FLOAT => ("float", Kind::Number),
        MYSQL_TYPE_DOUBLE => ("double", Kind::Number),
        MYSQL_TYPE_DECIMAL | MYSQL_TYPE_NEWDECIMAL => ("decimal", Kind::Number),
        MYSQL_TYPE_DATE | MYSQL_TYPE_NEWDATE => ("date", Kind::Temporal),
        MYSQL_TYPE_TIME | MYSQL_TYPE_TIME2 => ("time", Kind::Temporal),
        MYSQL_TYPE_DATETIME | MYSQL_TYPE_DATETIME2 => ("datetime", Kind::Temporal),
        MYSQL_TYPE_TIMESTAMP | MYSQL_TYPE_TIMESTAMP2 => ("timestamp", Kind::Temporal),
        MYSQL_TYPE_JSON => ("json", Kind::Json),
        MYSQL_TYPE_GEOMETRY => ("geometry", Kind::Binary),
        MYSQL_TYPE_VECTOR => ("vector", Kind::Binary),
        MYSQL_TYPE_TINY_BLOB | MYSQL_TYPE_MEDIUM_BLOB | MYSQL_TYPE_LONG_BLOB | MYSQL_TYPE_BLOB => {
            if binary { ("blob", Kind::Binary) } else { ("text", Kind::Text) }
        }
        _ if binary => ("varbinary", Kind::Binary),
        _ => ("varchar", Kind::Text),
    };
    ColumnMeta { name: column.name_str().into_owned(), type_name: type_name.into(), kind }
}

async fn run_mysql(
    conn: &mut mysql_async::Conn,
    opts: &mysql_async::Opts,
    statement: &str,
    cancel: &CancellationToken,
    out: &mut Batcher<'_>,
) -> Result<Done> {
    use mysql_async::{Value, consts::ColumnType};

    // A procedure can go on to change something after it has returned rows.
    let may_stop = sql::only_reads(Engine::Mysql, statement);

    let canceller = Canceller::new(cancel, {
        let (id, opts) = (conn.id(), opts.clone());
        move || {
            let opts = opts.clone();
            Box::pin(async move {
                if let Ok(mut killer) = mysql_async::Conn::new(opts).await {
                    let _ = killer.query_drop(format!("KILL QUERY {id}")).await;
                    let _ = killer.disconnect().await;
                }
            })
        }
    });
    let stop = canceller.stop.clone();
    let body = async {
        let mut done = Done::default();
        let mut result = conn.query_iter(statement).await.map_err(mysql_error)?;
        let columns: Vec<_> = result.columns_ref().to_vec();
        if columns.is_empty() {
            done.affected = result.affected_rows();
            result.drop_result().await.map_err(mysql_error)?;
            return Ok(done);
        }
        let metas: Vec<_> = columns.iter().map(mysql_column).collect();
        let binary: Vec<bool> = metas.iter().map(|m| m.kind == Kind::Binary).collect();
        out.columns(metas);
        let max_binary = out.options.max_binary;
        loop {
            let row = match result.next().await {
                Ok(Some(row)) => row,
                Ok(None) => break,
                Err(_) if done.truncated && may_stop => return Ok(done),
                Err(error) => return Err(mysql_error(error)),
            };
            if done.truncated {
                continue;
            }
            if out.is_full() {
                done.truncated = true;
                if may_stop {
                    stop.cancel();
                }
                continue;
            }
            for (ix, column) in columns.iter().enumerate() {
                match row.as_ref(ix) {
                    None | Some(Value::NULL) => out.chunk.push_null(),
                    Some(Value::Bytes(bytes)) if column.column_type() == ColumnType::MYSQL_TYPE_BIT => {
                        let number = bytes.iter().fold(0u64, |n, b| (n << 8) | u64::from(*b));
                        out.chunk.push(&number.to_string());
                    }
                    Some(Value::Bytes(bytes)) if binary[ix] => {
                        out.chunk.push_with(|s| write_hex(s, bytes, max_binary));
                    }
                    Some(Value::Bytes(bytes)) => match std::str::from_utf8(bytes) {
                        Ok(text) => out.chunk.push(text),
                        Err(_) => out.chunk.push_with(|s| write_hex(s, bytes, max_binary)),
                    },
                    Some(other) => out.chunk.push(other.as_sql(true).trim_matches('\'')),
                }
            }
            out.end_row();
        }
        // A procedure can return more results. Only the first one is shown, but
        // it can still fail.
        while !result.is_empty() {
            done.more_results |= !result.columns_ref().is_empty();
            while result.next().await.map_err(mysql_error)?.is_some() {}
        }
        // Returns the error of a later one.
        result.drop_result().await.map_err(mysql_error)?;
        Ok(done)
    };
    let result = tokio::select! {
        result = body => result,
        _ = Canceller::overdue(canceller.stop.clone()) => Err(NO_ANSWER.into()),
    };
    if result.as_ref().is_err_and(|error| error == NO_ANSWER) {
        canceller.task.abort();
        return result;
    }
    if canceller.finish().await {
        let absorb = conn.query_drop("DO 0");
        if tokio::time::timeout(CANCEL_TIMEOUT, absorb).await.is_err() {
            return Err(NO_ANSWER.into());
        }
    }
    result
}
