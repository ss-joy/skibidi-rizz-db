//! Saved connections and connection URLs.

use super::{Result, sql::{Filter, Sort}};
use percent_encoding::percent_decode_str;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock, mpsc},
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Engine {
    #[default]
    Sqlite,
    Postgres,
    Mysql,
}

impl Engine {
    pub const ALL: [Engine; 3] = [Engine::Sqlite, Engine::Postgres, Engine::Mysql];

    pub fn label(self) -> &'static str {
        match self {
            Engine::Sqlite => "SQLite",
            Engine::Postgres => "PostgreSQL",
            Engine::Mysql => "MySQL",
        }
    }

    pub fn default_port(self) -> u16 {
        match self {
            Engine::Sqlite => 0,
            Engine::Postgres => 5432,
            Engine::Mysql => 3306,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SslMode {
    /// Encrypt when the server supports it, like `psql` does.
    #[default]
    Prefer,
    Disable,
    /// Always encrypt, without checking who the server is.
    Require,
    /// Always encrypt and check the certificate and host name.
    Verify,
}

impl SslMode {
    pub const ALL: [SslMode; 4] =
        [SslMode::Prefer, SslMode::Disable, SslMode::Require, SslMode::Verify];

    pub fn label(self) -> &'static str {
        match self {
            SslMode::Prefer => "Prefer",
            SslMode::Disable => "Off",
            SslMode::Require => "Require",
            SslMode::Verify => "Verify",
        }
    }
}

/// Where the password of a saved connection is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Keep {
    /// Nowhere. Older versions had it in the settings file without saying so.
    #[default]
    No,
    /// In the password store of the system.
    Store,
    /// In the settings file, because the user wants it there.
    File,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ConnectionConfig {
    pub id: String,
    pub name: String,
    pub engine: Engine,
    /// SQLite only.
    pub path: String,
    pub host: String,
    pub port: u16,
    pub user: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub password: String,
    #[serde(rename = "password_in", skip_serializing_if = "is_unset")]
    pub keep: Keep,
    pub database: String,
    pub ssl: SslMode,
}

fn is_unset<T: Default + PartialEq>(value: &T) -> bool {
    *value == T::default()
}

impl ConnectionConfig {
    pub fn sqlite(path: impl Into<String>) -> Self {
        Self { path: path.into(), ..Default::default() }
    }

    /// Parses a connection URL or a path to a SQLite file.
    pub fn parse(input: &str) -> Result<Self> {
        let input = input.trim();
        let Some((scheme, rest)) = input.split_once("://") else {
            let path = input.strip_prefix("sqlite:").unwrap_or(input);
            return if path.is_empty() {
                Err("Enter a file path or a connection URL".into())
            } else {
                Ok(Self::sqlite(path))
            };
        };
        let engine = match scheme.to_ascii_lowercase().as_str() {
            "sqlite" | "sqlite3" | "file" => {
                let path = percent_decode_str(rest).decode_utf8_lossy();
                return Ok(Self::sqlite(path));
            }
            "postgres" | "postgresql" => Engine::Postgres,
            "mysql" | "mariadb" => Engine::Mysql,
            other => return Err(format!("“{other}” URLs are not supported")),
        };
        let unescaped = "Special characters in a password have to be written differently in a URL, \
             such as %23 for # and %2F for /";
        let url = url::Url::parse(input).map_err(|error| {
            // Such as in `bob:a/b@host`, where the host seems to be `bob`.
            let address = rest.split(['/', '?', '#']).next().unwrap_or("");
            let cut = !address.contains('@') && rest.contains('@');
            if cut { unescaped.to_string() } else { format!("Invalid URL: {error}") }
        })?;
        if url.fragment().is_some() {
            return Err(unescaped.into());
        }
        let decode = |s: &str| percent_decode_str(s).decode_utf8_lossy().into_owned();
        let mut config = Self {
            engine,
            host: decode(url.host_str().unwrap_or("localhost"))
                .trim_matches(['[', ']'])
                .to_string(),
            port: url.port().unwrap_or(engine.default_port()),
            user: decode(url.username()),
            password: decode(url.password().unwrap_or("")),
            database: decode(url.path().trim_start_matches('/')),
            ..Default::default()
        };
        for (key, value) in url.query_pairs() {
            if matches!(&*key.to_ascii_lowercase(), "sslmode" | "ssl-mode" | "ssl") {
                config.ssl = match value.to_ascii_lowercase().replace('_', "-").as_str() {
                    "disable" | "disabled" | "false" | "0" => SslMode::Disable,
                    "require" | "required" | "true" | "1" => SslMode::Require,
                    "verify-ca" | "verify-full" | "verify-identity" => SslMode::Verify,
                    "allow" | "prefer" | "preferred" => SslMode::Prefer,
                    // A typo must not end in a connection that isn't protected.
                    _ => return Err(format!("“{value}” is not a known value for {key}")),
                };
            }
        }
        Ok(config)
    }

    /// Fills in what the user left empty.
    pub fn normalized(mut self) -> Self {
        self.path = expand_home(self.path.trim());
        // A relative path would point elsewhere at the next start.
        if self.engine == Engine::Sqlite
            && let Ok(path) = std::path::absolute(&self.path)
        {
            self.path = path.to_string_lossy().into_owned();
        }
        self.host = self.host.trim().to_string();
        if self.host.is_empty() {
            self.host = "localhost".into();
        }
        if self.port == 0 {
            self.port = self.engine.default_port();
        }
        if self.user.is_empty() {
            self.user = match self.engine {
                Engine::Postgres => "postgres".into(),
                Engine::Mysql => "root".into(),
                Engine::Sqlite => String::new(),
            };
        }
        self
    }

    pub fn display_name(&self) -> String {
        if !self.name.trim().is_empty() {
            return self.name.trim().to_string();
        }
        match self.engine {
            Engine::Sqlite => Path::new(&self.path)
                .file_name()
                .map_or_else(|| self.path.clone(), |name| name.to_string_lossy().into_owned()),
            _ if self.database.is_empty() => self.host.clone(),
            _ => self.database.clone(),
        }
    }

    /// Where it points, without credentials.
    pub fn summary(&self) -> String {
        match self.engine {
            Engine::Sqlite => match home() {
                Some(home) => self
                    .path
                    .strip_prefix(&*home.to_string_lossy())
                    .map_or_else(|| self.path.clone(), |rest| format!("~{rest}")),
                None => self.path.clone(),
            },
            _ => {
                let database =
                    if self.database.is_empty() { String::new() } else { format!("/{}", self.database) };
                format!("{}@{}:{}{database}", self.user, self.host, self.port)
            }
        }
    }

    /// Fills in what a URL such as `postgres://bob@host/shop` leaves out from
    /// the saved connection to the same database.
    pub fn complete_from(&mut self, saved: Self) {
        // Otherwise it would be less protected than what was chosen for it.
        if self.ssl == SslMode::Prefer {
            self.ssl = saved.ssl;
        }
        if self.password.is_empty() {
            (self.id, self.password, self.keep) = (saved.id, saved.password, saved.keep);
            if self.name.is_empty() {
                self.name = saved.name;
            }
        }
    }

    /// Whether two entries open the same database as the same user.
    pub fn same_target(&self, other: &Self) -> bool {
        self.engine == other.engine
            && match self.engine {
                Engine::Sqlite => self.path == other.path,
                _ => {
                    (&self.host, self.port, &self.user, &self.database)
                        == (&other.host, other.port, &other.user, &other.database)
                }
            }
    }
}

fn home() -> Option<PathBuf> {
    std::env::home_dir().filter(|p| !p.as_os_str().is_empty())
}

fn expand_home(path: &str) -> String {
    match (path.strip_prefix("~/"), home()) {
        (Some(rest), Some(home)) => home.join(rest).to_string_lossy().into_owned(),
        _ => path.to_string(),
    }
}

/// Replaces a file in one step, readable only by the current user because it
/// can hold passwords.
pub fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // The settings can be a link to a file that is kept elsewhere.
    let path = &std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    // Always a new file, because one that is there could belong to another
    // window, be readable by others, or be a link to somewhere else.
    static COUNT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let count = COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(format!(".{}-{count}.tmp", std::process::id()));
    let _ = std::fs::remove_file(&temporary);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(&temporary)?;
    let written = file.write_all(bytes).and_then(|_| file.sync_all());
    let written = written.and_then(|_| std::fs::rename(&temporary, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    written
}

/// Makes other windows wait while this one reads and writes a file. Gives up
/// after some seconds: a window that hangs should not take this one with it.
fn lock(path: &Path) -> Option<std::fs::File> {
    std::fs::create_dir_all(path.parent()?).ok()?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let file = options.open(path.with_extension("lock")).ok()?;
    for _ in 0..500 {
        match file.try_lock() {
            Err(std::fs::TryLockError::WouldBlock) => {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            _ => return Some(file),
        }
    }
    None
}

/// The database that was open last.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LastUsed {
    /// Id of the saved connection.
    pub connection: String,
    /// Can be another one than the connection starts with.
    pub database: String,
}

/// Where a table was left: what was at the top left, and the selected cell.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Position {
    pub top: u64,
    /// Name of the first column on screen.
    pub left: String,
    pub cell: Option<(u64, String)>,
}

/// A table in a tab, and what of it is shown.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TableTab {
    #[serde(skip_serializing_if = "is_unset")]
    pub schema: Option<String>,
    pub name: String,
    #[serde(skip_serializing_if = "is_unset")]
    pub filters: Vec<Filter>,
    /// The text in the filter box.
    #[serde(skip_serializing_if = "is_unset")]
    pub typed: String,
    #[serde(skip_serializing_if = "is_unset")]
    pub sort: Option<Sort>,
    /// Names of the columns that are left out.
    #[serde(skip_serializing_if = "is_unset")]
    pub hidden: Vec<String>,
    /// Shows the structure instead of the rows.
    #[serde(skip_serializing_if = "is_unset")]
    pub structure: bool,
    #[serde(skip_serializing_if = "is_unset")]
    pub preview: bool,
    #[serde(skip_serializing_if = "is_unset")]
    pub related: bool,
    #[serde(skip_serializing_if = "is_unset")]
    pub position: Position,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[allow(clippy::large_enum_variant)]
pub enum SavedTab {
    Table(TableTab),
    /// The next one of the drafts, which belong to all databases of a
    /// connection.
    Query,
}

/// The tabs of a database, in their order.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct OpenTabs {
    pub active: usize,
    pub tabs: Vec<SavedTab>,
}

impl OpenTabs {
    /// Whether the same is open, wherever it is scrolled to.
    pub fn same_except_positions(&self, other: &Self) -> bool {
        let plain = |open: &Self| {
            let mut open = open.clone();
            for tab in &mut open.tabs {
                if let SavedTab::Table(table) = tab {
                    table.position = Position::default();
                }
            }
            open
        };
        plain(self) == plain(other)
    }
}

/// Everything remembered between runs.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub light: bool,
    /// In percent of the normal size.
    pub text_size: Option<u32>,
    pub connections: Vec<ConnectionConfig>,
    /// Text of open query tabs, by connection id.
    pub drafts: BTreeMap<String, Vec<String>>,
    pub last: Option<LastUsed>,
    /// Open tabs, by connection id and database.
    pub tabs: BTreeMap<String, BTreeMap<String, OpenTabs>>,
}

/// Why the settings are missing, until the start screen has told it.
static PROBLEM: Mutex<Option<String>> = Mutex::new(None);

/// Runs what it is sent, one after the other.
fn writer() -> &'static mpsc::Sender<Box<dyn FnOnce() + Send>> {
    static WRITER: OnceLock<mpsc::Sender<Box<dyn FnOnce() + Send>>> = OnceLock::new();
    WRITER.get_or_init(|| {
        let (sender, receiver) = mpsc::channel::<Box<dyn FnOnce() + Send>>();
        std::thread::spawn(move || receiver.into_iter().for_each(|write| write()));
        sender
    })
}

/// Never touches a `new` folder that is already there.
fn move_folder(old: &Path, new: &Path) -> Result<()> {
    if new.exists() || !old.join("settings.json").is_file() {
        return Ok(());
    }
    match std::fs::rename(old, new) {
        // Another window that starts right now was faster.
        Err(_) if new.exists() => Ok(()),
        result => result.map_err(|e| {
            format!("Could not rename {} to {}: {e}", old.display(), new.display())
        }),
    }
}

impl Settings {
    pub fn take_problem() -> Option<String> {
        PROBLEM.lock().unwrap().take()
    }

    /// `SKIBIDI_CONFIG_DIR`, or the platform's configuration directory.
    pub fn path() -> Option<PathBuf> {
        let dir = std::env::var_os("SKIBIDI_CONFIG_DIR").filter(|dir| !dir.is_empty());
        let dir = dir.map(PathBuf::from).or_else(|| Some(Self::parent()?.join("skibidi-rizz-db")))?;
        Some(dir.join("settings.json"))
    }

    /// Where programs keep their folders with settings.
    fn parent() -> Option<PathBuf> {
        if cfg!(windows) {
            std::env::var_os("APPDATA").map(PathBuf::from)
        } else if cfg!(target_os = "macos") {
            home().map(|dir| dir.join("Library/Application Support"))
        } else {
            std::env::var_os("XDG_CONFIG_HOME")
                .filter(|dir| !dir.is_empty())
                .map(PathBuf::from)
                .or_else(|| home().map(|dir| dir.join(".config")))
        }
    }

    /// The program was called dbdb at first. Takes over the folder from then.
    pub fn move_old_folder() {
        let Some(parent) = Self::parent() else { return };
        if let Err(error) = move_folder(&parent.join("dbdb"), &parent.join("skibidi-rizz-db")) {
            eprintln!("skibidi-rizz-db: {error}");
            *PROBLEM.lock().unwrap() = Some(error);
        }
    }

    pub fn load() -> Self {
        let Some(path) = Self::path() else { return Self::default() };
        Self::flush();
        Self::read(&path).unwrap_or_else(|error| {
            eprintln!("skibidi-rizz-db: {error}");
            *PROBLEM.lock().unwrap() = Some(error);
            Self::default()
        })
    }

    /// Fails when there is a file that must not be overwritten.
    fn read(path: &Path) -> Result<Self> {
        let failed = |error: &dyn std::fmt::Display| {
            format!("Could not read {}: {error}", path.display())
        };
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(error) => return Err(failed(&error)),
        };
        // Some editors put this mark in front.
        let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes);
        serde_json::from_slice(bytes).or_else(|error| {
            // Keep the damaged file: the next save would overwrite it.
            let names = (1..).map(|n| match n {
                1 => path.with_extension("json.broken"),
                n => path.with_extension(format!("json.broken{n}")),
            });
            let kept = names.into_iter().find(|name| !name.exists()).unwrap_or_default();
            let (settings, how) = match serde_json::from_slice(bytes) {
                Ok(value) => {
                    let settings = Self::salvage(value);
                    std::fs::copy(path, &kept).map_err(|_| failed(&error))?;
                    write_private(path, settings.text()?.as_bytes()).map_err(|_| failed(&error))?;
                    (settings, "The rest was kept, and the old file copied")
                }
                Err(_) => {
                    std::fs::rename(path, &kept).map_err(|_| failed(&error))?;
                    (Self::default(), "It was renamed")
                }
            };
            let problem = format!("{}\n{how} to {}", failed(&error), kept.display());
            eprintln!("skibidi-rizz-db: {problem}");
            *PROBLEM.lock().unwrap() = Some(problem);
            Ok(settings)
        })
    }

    /// Takes over what can be read, so that one bad entry does not cost the
    /// others.
    fn salvage(mut value: Value) -> Self {
        fn list<T>(value: Value, read: impl Fn(Value) -> Option<T>) -> Vec<T> {
            let Value::Array(items) = value else { return Vec::new() };
            items.into_iter().filter_map(read).collect()
        }
        fn map<T>(value: Value, read: impl Fn(Value) -> T) -> BTreeMap<String, T> {
            let Value::Object(fields) = value else { return BTreeMap::new() };
            fields.into_iter().map(|(name, value)| (name, read(value))).collect()
        }
        /// The fields of a struct that are right. The others get their default.
        fn fields<T: DeserializeOwned>(value: Value) -> Option<T> {
            let Value::Object(fields) = value else { return None };
            let mut right = serde_json::Map::new();
            for (name, value) in fields {
                right.insert(name.clone(), value);
                if T::deserialize(&Value::Object(right.clone())).is_err() {
                    right.remove(&name);
                }
            }
            serde_json::from_value(Value::Object(right)).ok()
        }
        fn right<T: DeserializeOwned>(value: Value) -> Option<T> {
            serde_json::from_value(value).ok()
        }
        let mut take = |name| value.get_mut(name).map(Value::take).unwrap_or_default();
        let connections = list(take("connections"), fields);
        let drafts = map(take("drafts"), |texts| list(texts, right));
        let tabs = map(take("tabs"), |databases| {
            map(databases, |mut open| OpenTabs {
                active: open.get_mut("active").and_then(|ix| right(ix.take())).unwrap_or_default(),
                tabs: open.get_mut("tabs").map(|tabs| list(tabs.take(), right)).unwrap_or_default(),
            })
        });
        // Only simple ones are left.
        Self { connections, drafts, tabs, ..fields(value).unwrap_or_default() }
    }

    /// Changes the settings on disk. Reading them first keeps what another
    /// window has saved in the meantime.
    pub fn update(change: impl FnOnce(&mut Self)) -> Result<()> {
        Self::flush();
        Self::write(change)
    }

    /// Like [`Self::update`], but without waiting for the disk, which can take
    /// seconds when that is busy.
    pub fn update_later(change: impl FnOnce(&mut Self) + Send + 'static) {
        let write = move || {
            if let Err(error) = Self::write(change) {
                eprintln!("skibidi-rizz-db: {error}");
            }
        };
        let _ = writer().send(Box::new(write));
    }

    /// Waits until everything is on the disk.
    pub fn flush() {
        let (sender, receiver) = mpsc::channel();
        let _ = writer().send(Box::new(move || {
            let _ = sender.send(());
        }));
        let _ = receiver.recv();
    }

    fn write(change: impl FnOnce(&mut Self)) -> Result<()> {
        Self::update_file(&Self::path().ok_or("No configuration directory")?, change)
    }

    fn update_file(path: &Path, change: impl FnOnce(&mut Self)) -> Result<()> {
        let _lock = lock(path);
        let mut settings = Self::read(path)?;
        let before = settings.text()?;
        change(&mut settings);
        let text = settings.text()?;
        // Opening the same database again changes nothing.
        if text == before {
            return Ok(());
        }
        write_private(path, text.as_bytes())
            .map_err(|e| format!("Could not save {}: {e}", path.display()))
    }

    /// Never contains a password that is in the password store.
    fn text(&self) -> Result<String> {
        let mut settings = self.clone();
        for connection in &mut settings.connections {
            if connection.keep == Keep::Store {
                connection.password.clear();
            }
        }
        serde_json::to_string_pretty(&settings).map_err(|e| e.to_string())
    }

    /// The saved connection that was used last, with the database that was open.
    pub fn last_used(&self) -> Option<(ConnectionConfig, String)> {
        let last = self.last.as_ref()?;
        let config = self.connections.iter().find(|c| c.id == last.connection)?;
        Some((config.clone(), last.database.clone()))
    }

    /// Replaces the queries of a window, `old`, by what they are now. Those of
    /// other windows stay, behind them.
    pub fn set_drafts(&mut self, connection: &str, old: &[String], new: Vec<String>) {
        let mut others = self.drafts.remove(connection).unwrap_or_default();
        for text in old {
            if let Some(ix) = others.iter().position(|other| other == text) {
                others.remove(ix);
            }
        }
        others.retain(|other| !new.contains(other));
        let drafts = [new, others].concat();
        if !drafts.is_empty() {
            self.drafts.insert(connection.to_string(), drafts);
        }
    }

    pub fn open_tabs(&self, connection: &str, database: &str) -> OpenTabs {
        let tabs = self.tabs.get(connection).and_then(|databases| databases.get(database));
        tabs.cloned().unwrap_or_default()
    }

    pub fn set_open_tabs(&mut self, connection: &str, database: &str, open: OpenTabs) {
        let databases = self.tabs.entry(connection.to_string()).or_default();
        if open.tabs.is_empty() {
            databases.remove(database);
        } else {
            databases.insert(database.to_string(), open);
        }
        self.tabs.retain(|_, databases| !databases.is_empty());
    }

    /// Takes over the encryption of the saved connection to the same database
    /// unless `config` asks for one. URLs mostly don't say anything about it.
    pub fn keep_encryption(&self, config: &mut ConnectionConfig) {
        let target = config.clone().normalized();
        let same = self.connections.iter().find(|c| c.same_target(&target));
        if let (SslMode::Prefer, Some(same)) = (config.ssl, same) {
            config.ssl = same.ssl;
        }
    }

    /// Adds `config`, or replaces the entry with the same id.
    pub fn remember(&mut self, mut config: ConnectionConfig) -> String {
        if config.id.is_empty() {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            config.id = format!("{now:x}");
        }
        let id = config.id.clone();
        match self.connections.iter_mut().find(|c| c.id == id) {
            Some(existing) => *existing = config,
            None => self.connections.push(config),
        }
        id
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_urls() {
        let c = ConnectionConfig::parse("postgres://bob:p%40ss@db.example.com/shop?sslmode=require")
            .unwrap();
        assert_eq!(c.engine, Engine::Postgres);
        assert_eq!((c.host.as_str(), c.port), ("db.example.com", 5432));
        assert_eq!((c.user.as_str(), c.password.as_str()), ("bob", "p@ss"));
        assert_eq!((c.database.as_str(), c.ssl), ("shop", SslMode::Require));

        let c = ConnectionConfig::parse("mysql://root@127.0.0.1:3307").unwrap();
        assert_eq!((c.engine, c.port, c.database.as_str()), (Engine::Mysql, 3307, ""));

        assert_eq!(ConnectionConfig::parse("sqlite:///tmp/a.db").unwrap().path, "/tmp/a.db");
        assert_eq!(ConnectionConfig::parse("./x y.db").unwrap().path, "./x y.db");
        let c = ConnectionConfig::parse("mysql://a%2Fb@[::1]:3307/%C3%A4?ssl-mode=VERIFY_IDENTITY");
        let c = c.unwrap();
        assert_eq!((c.host.as_str(), c.port, c.user.as_str()), ("::1", 3307, "a/b"));
        assert_eq!((c.database.as_str(), c.ssl), ("ä", SslMode::Verify));
        for url in ["postgres://h/db?sslmode=verfy-full", "postgres://h:99999/db"] {
            assert!(ConnectionConfig::parse(url).is_err(), "{url}");
        }
        // Nothing may be sent to a server called `bob`.
        for url in ["postgres://bob:12#x@h/db", "postgres://bob:a#x@h/db", "mysql://bob:a/x@h/db"] {
            let error = ConnectionConfig::parse(url).unwrap_err();
            assert!(error.starts_with("Special characters"), "{error}");
        }
        let path = ConnectionConfig::parse("x.db").unwrap().normalized().path;
        assert_eq!(Path::new(&path), std::env::current_dir().unwrap().join("x.db"));
        assert_eq!(ConnectionConfig::sqlite(" ").normalized().path, "");
        assert!(ConnectionConfig::parse("oracle://x").is_err());
        let ssl = |text: &str| ConnectionConfig::parse(&format!("mysql://h/d?{text}")).map(|c| c.ssl);
        assert_eq!(ssl("ssl-mode=VERIFY_IDENTITY"), Ok(SslMode::Verify));
        assert_eq!(ssl("sslMode=PREFERRED&x=y"), Ok(SslMode::Prefer));
        assert!(ssl("sslmode=verify_ful").is_err());
        assert!(ConnectionConfig::parse("").is_err());
    }

    #[test]
    fn urls_keep_the_encryption_of_the_saved_connection() {
        let saved = ConnectionConfig {
            id: "a".into(),
            name: "Shop".into(),
            ..ConnectionConfig::parse("postgres://bob:x@h/shop?sslmode=verify-full").unwrap()
        };
        let complete = |url: &str| {
            let mut config = ConnectionConfig::parse(url).unwrap();
            assert!(config.same_target(&saved));
            config.complete_from(saved.clone());
            (config.id, config.password, config.ssl)
        };
        let id = "a".to_string();
        assert_eq!(complete("postgres://bob@h/shop"), (id.clone(), "x".into(), SslMode::Verify));
        assert_eq!(complete("postgres://bob:y@h/shop"), (String::new(), "y".into(), SslMode::Verify));
        assert_eq!(complete("postgres://bob@h/shop?sslmode=disable"), (id, "x".into(), SslMode::Disable));
    }

    #[test]
    fn finds_the_last_database() {
        // Settings from before this was remembered.
        let mut settings: Settings = serde_json::from_str(r#"{"light": true}"#).unwrap();
        assert_eq!(settings.last_used(), None);
        let id = settings.remember(ConnectionConfig::parse("mysql://root@h/a").unwrap());
        settings.last = Some(LastUsed { connection: id, database: "b".into() });
        let text = serde_json::to_string(&settings).unwrap();
        let mut settings: Settings = serde_json::from_str(&text).unwrap();
        let (config, database) = settings.last_used().unwrap();
        assert_eq!((config.database.as_str(), database.as_str()), ("a", "b"));
        settings.connections.clear();
        assert_eq!(settings.last_used(), None);
    }

    #[test]
    fn remembers_open_tabs() {
        use crate::db::sql::Op;
        let table = TableTab {
            schema: Some("public".into()),
            name: "orders".into(),
            filters: vec![
                Filter::Column { column: "id".into(), op: Op::Equals, value: "7".into() },
                Filter::Search("x".into()),
            ],
            typed: "total > 5".into(),
            sort: Some(Sort { column: "id".into(), descending: true }),
            hidden: vec!["note".into()],
            structure: true,
            position: Position { top: 9, left: "id".into(), cell: Some((12, "id".into())) },
            ..Default::default()
        };
        let plain = SavedTab::Table(TableTab { name: "a".into(), ..Default::default() });
        let open =
            OpenTabs { active: 1, tabs: vec![SavedTab::Query, SavedTab::Table(table), plain] };
        let mut settings = Settings::default();
        settings.set_open_tabs("c", "shop", open.clone());
        let mut again: Settings = serde_json::from_str(&settings.text().unwrap()).unwrap();
        assert_eq!(again.open_tabs("c", "shop"), open);
        assert_eq!(again.open_tabs("c", "other"), OpenTabs::default());

        let mut scrolled = open.clone();
        let SavedTab::Table(table) = &mut scrolled.tabs[1] else { panic!() };
        table.position.top = 100;
        assert!(scrolled != open && scrolled.same_except_positions(&open));
        scrolled.active = 0;
        assert!(!scrolled.same_except_positions(&open));

        again.set_open_tabs("c", "shop", OpenTabs::default());
        assert!(again.tabs.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn private_files_stay_private() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};
        let dir = std::env::temp_dir().join(format!("skibidi-private-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (path, other) = (dir.join("settings.json"), dir.join("other"));
        std::fs::write(&other, "mine").unwrap();
        // What an older version left behind, or someone else put there.
        symlink(&other, dir.join("settings.json.tmp")).unwrap();
        std::fs::write(&path, "old").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        write_private(&path, b"new").unwrap();
        assert_eq!(std::fs::read_to_string(&other).unwrap(), "mine");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 3);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn takes_over_the_old_folder() {
        let dir = std::env::temp_dir().join(format!("skibidi-move-{}", std::process::id()));
        let (old, new) = (dir.join("old"), dir.join("new"));
        std::fs::create_dir_all(&old).unwrap();
        // Nothing of ours in it.
        move_folder(&old, &new).unwrap();
        assert!(!new.exists());
        std::fs::write(old.join("settings.json"), "1").unwrap();
        std::fs::write(old.join("history.jsonl"), "h").unwrap();
        move_folder(&old, &new).unwrap();
        assert!(!old.exists());
        assert_eq!(std::fs::read(new.join("history.jsonl")).unwrap(), b"h");
        // Never replaces newer settings.
        std::fs::create_dir(&old).unwrap();
        std::fs::write(old.join("settings.json"), "2").unwrap();
        move_folder(&old, &new).unwrap();
        assert_eq!(std::fs::read(new.join("settings.json")).unwrap(), b"1");
        assert!(old.exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn settings_are_never_lost() {
        let dir = std::env::temp_dir().join(format!("skibidi-settings-{}", std::process::id()));
        let path = dir.join("settings.json");
        let add = |path: &Path, id: &str| {
            let config = ConnectionConfig { id: id.into(), ..ConnectionConfig::sqlite("/x") };
            Settings::update_file(path, |settings| {
                settings.remember(config);
            })
        };
        // Several windows at once.
        std::thread::scope(|scope| {
            for window in 0..4 {
                let (add, path) = (&add, &path);
                scope.spawn(move || {
                    for n in 0..5 {
                        add(path, &format!("{window}-{n}")).unwrap();
                    }
                });
            }
        });
        assert_eq!(Settings::read(&path).unwrap().connections.len(), 20);

        // Damaged files are put aside, all of them.
        for damaged in [&b"{\"connections\": [{\"name\": \"Pr\xe9\"}]}"[..], b"{"] {
            std::fs::write(&path, damaged).unwrap();
            add(&path, "a").unwrap();
            assert_eq!(Settings::read(&path).unwrap().connections.len(), 1);
        }
        assert!(std::fs::read(dir.join("settings.json.broken")).unwrap().contains(&0xe9));
        assert_eq!(std::fs::read(dir.join("settings.json.broken2")).unwrap(), b"{");

        // Something that can't be read is left alone.
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(add(&path, "a").is_err());
        assert!(path.is_dir());
        let left = std::fs::read_dir(&dir).unwrap().flatten().map(|f| f.file_name());
        assert!(!left.into_iter().any(|name| name.to_string_lossy().ends_with(".tmp")));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn urls_keep_the_encryption() {
        let mut settings = Settings::default();
        settings.remember(ConnectionConfig::parse("mysql://root@h/a?ssl=verify-full").unwrap());
        for (url, ssl) in [
            ("mysql://h/a", SslMode::Verify),
            ("mysql://root:x@h:3306/a?ssl=require", SslMode::Require),
            ("mysql://h/b", SslMode::Prefer),
        ] {
            let mut config = ConnectionConfig::parse(url).unwrap();
            settings.keep_encryption(&mut config);
            assert_eq!(config.ssl, ssl, "{url}");
        }
    }

    #[test]
    fn one_bad_entry_does_not_cost_the_others() {
        let value = serde_json::json!({
            "light": true,
            "text_size": "large",
            "connections": [
                {"id": "a", "engine": "mysql", "host": "h", "port": 99999, "user": "u"},
                7,
                {"id": "b", "path": "/x.db"},
            ],
            "drafts": {"a": ["select 1", null, "select 2"], "b": 1},
            "last": {"connection": "a", "database": "d"},
            "tabs": {"a": {"d": {"active": -1, "tabs": [
                {"table": {"name": "t", "sort": {"column": 1}}},
                {"table": {"name": "u", "filters": [{"Column": {"column": "x", "op": "Equals", "value": "1"}}]}},
                {"diagram": {}},
                "query",
            ]}, "e": []}},
        });
        assert!(serde_json::from_value::<Settings>(value.clone()).is_err());
        let settings = Settings::salvage(value);
        let [a, b] = &settings.connections[..] else { panic!("{settings:?}") };
        assert_eq!((a.engine, &*a.host, a.port, &*a.user), (Engine::Mysql, "h", 0, "u"));
        assert_eq!((&*b.id, &*b.path), ("b", "/x.db"));
        assert_eq!(settings.drafts["a"], ["select 1", "select 2"]);
        assert_eq!((settings.light, settings.text_size), (true, None));
        assert_eq!(settings.last_used().unwrap().1, "d");
        let open = settings.open_tabs("a", "d");
        let [SavedTab::Table(table), SavedTab::Query] = &open.tabs[..] else { panic!("{open:?}") };
        assert_eq!((&*table.name, table.filters.len(), open.active), ("u", 1, 0));
    }

    #[test]
    fn windows_keep_the_queries_of_each_other() {
        let texts = |texts: &[&str]| texts.iter().map(|t| t.to_string()).collect::<Vec<_>>();
        let mut settings = Settings::default();
        settings.set_drafts("c", &[], texts(&["one"]));
        // Another window, opened before that.
        settings.set_drafts("c", &[], texts(&["two"]));
        assert_eq!(settings.drafts["c"], ["two", "one"]);
        settings.set_drafts("c", &texts(&["one"]), texts(&["one more"]));
        assert_eq!(settings.drafts["c"], ["one more", "two"]);
        settings.set_drafts("c", &texts(&["one more"]), Vec::new());
        settings.set_drafts("c", &texts(&["two"]), Vec::new());
        assert!(settings.drafts.is_empty());
    }

    #[test]
    fn stored_passwords_are_not_in_the_file() {
        let mut settings = Settings::default();
        let mut config = ConnectionConfig::parse("mysql://root:s3cret@h/db").unwrap();
        config.keep = Keep::Store;
        settings.remember(config.clone());
        let text = settings.text().unwrap();
        assert!(!text.contains("s3cret") && text.contains(r#""password_in": "store""#), "{text}");
        settings.connections[0].keep = Keep::File;
        let again: Settings = serde_json::from_str(&settings.text().unwrap()).unwrap();
        assert_eq!((again.connections[0].keep, &*again.connections[0].password), (Keep::File, "s3cret"));
        // Written by an older version.
        let old: ConnectionConfig = serde_json::from_str(r#"{"password": "x"}"#).unwrap();
        assert_eq!((old.keep, &*old.password), (Keep::No, "x"));
    }

    #[test]
    fn password_is_not_in_summary() {
        let c = ConnectionConfig::parse("mysql://root:secret@h/db").unwrap();
        assert!(!c.summary().contains("secret"));
    }
}
