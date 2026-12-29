//! The statements that were run in query tabs, kept in a file between starts.
//!
//! Every run adds one line of JSON to the end, which is quick no matter how
//! long the history is and lets several windows write to the same file.

use super::{
    ConnectionConfig, Engine, Result,
    config::{Settings, write_private},
    sql::{Lexer, Token},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    io::{Read as _, Seek as _, SeekFrom, Write as _},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

/// Longer statements are mostly pasted data.
const MAX_STATEMENT: usize = 64 * 1024;
/// How many different statements are kept, and how many bytes of them.
const MAX_ENTRIES: usize = 5_000;
const MAX_KEPT: usize = 4 * 1024 * 1024;
/// The file is tidied up when it gets larger than this.
const MAX_FILE: u64 = 8 * 1024 * 1024;

/// Which database a statement ran in, no matter as which user.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Place {
    pub engine: Engine,
    /// Host and port, or the path of a SQLite file.
    pub server: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub database: String,
}

impl Place {
    pub fn of(config: &ConnectionConfig) -> Self {
        let database = match config.engine {
            Engine::Sqlite => {
                let server = config.path.clone();
                return Self { engine: Engine::Sqlite, server, database: String::new() };
            }
            Engine::Postgres if config.database.is_empty() => "postgres".into(),
            _ => config.database.clone(),
        };
        let server = format!("{}:{}", config.host, config.port);
        Self { engine: config.engine, server, database }
    }

    pub fn label(&self) -> String {
        match self.engine {
            Engine::Sqlite => Path::new(&self.server)
                .file_name()
                .map_or_else(|| self.server.clone(), |name| name.to_string_lossy().into_owned()),
            _ if self.database.is_empty() => self.server.clone(),
            _ => format!("{} on {}", self.database, self.server),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    /// Seconds since 1970.
    pub at: u64,
    #[serde(flatten)]
    pub place: Place,
    pub sql: String,
    /// Such as `12 rows`, or the error message.
    pub result: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub failed: bool,
    /// How long it took.
    pub ms: f64,
}

impl Entry {
    fn same_as(&self, other: &Self) -> bool {
        self.sql == other.sql && self.place == other.place
    }
}

pub fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

pub fn path() -> Option<PathBuf> {
    Some(Settings::path()?.with_file_name("history.jsonl"))
}

/// Adds a statement that was run, unless it is not meant to be kept.
pub fn add(path: &Path, entry: &Entry) -> Result<()> {
    if entry.sql.len() > MAX_STATEMENT || has_secret(entry.place.engine, &entry.sql) {
        return Ok(());
    }
    let write = || -> std::io::Result<u64> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut options = std::fs::OpenOptions::new();
        options.read(true).append(true).create(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(path)?;
        let mut line = serde_json::to_string(entry)? + "\n";
        // After a line that was cut off by a crash.
        let mut last = [b'\n'];
        if file.seek(SeekFrom::End(-1)).is_ok() {
            file.read_exact(&mut last)?;
        }
        if last != [b'\n'] {
            line.insert(0, '\n');
        }
        // One that was copied here can be readable by everyone.
        #[cfg(unix)]
        if std::os::unix::fs::PermissionsExt::mode(&file.metadata()?.permissions()) & 0o077 != 0 {
            let private = std::os::unix::fs::PermissionsExt::from_mode(0o600);
            let _ = file.set_permissions(private);
        }
        // In one piece, so that lines of two windows can't mix.
        file.write_all(line.as_bytes())?;
        Ok(file.metadata()?.len())
    };
    let size = write().map_err(|e| failed(path, e))?;
    if size > MAX_FILE { retain(path, |_| true) } else { Ok(()) }
}

/// Every different statement with its last run, the latest first.
pub fn load(path: &Path) -> Result<Vec<Entry>> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(format!("Could not read {}: {error}", path.display())),
    };
    let mut seen = HashSet::new();
    let mut size = 0;
    let mut entries = Vec::new();
    // A line that was cut off by a crash is left out.
    let lines = bytes.rsplit(|b| *b == b'\n');
    for entry in lines.filter_map(|line| serde_json::from_slice::<Entry>(line).ok()) {
        if !seen.insert((entry.place.clone(), entry.sql.clone())) {
            continue;
        }
        size += entry.sql.len();
        if entries.len() == MAX_ENTRIES || size > MAX_KEPT {
            break;
        }
        entries.push(entry);
    }
    Ok(entries)
}

pub fn remove(path: &Path, entry: &Entry) -> Result<()> {
    retain(path, |other| !other.same_as(entry))
}

/// Forgets the statements of one database, or all of them.
pub fn clear(path: &Path, place: Option<&Place>) -> Result<()> {
    retain(path, |entry| place.is_some_and(|place| entry.place != *place))
}

fn retain(path: &Path, keep: impl Fn(&Entry) -> bool) -> Result<()> {
    let mut text = String::new();
    for entry in load(path)?.iter().rev().filter(|entry| keep(entry)) {
        text += &serde_json::to_string(entry).map_err(|e| e.to_string())?;
        text.push('\n');
    }
    write_private(path, text.as_bytes()).map_err(|e| failed(path, e))
}

fn failed(path: &Path, error: std::io::Error) -> String {
    format!("Could not save {}: {error}", path.display())
}

/// Whether a statement contains a password, such as `CREATE USER … PASSWORD 'x'`.
pub(super) fn has_secret(engine: Engine, sql: &str) -> bool {
    contains_secret(engine, sql, false)
}

/// `nested` is for the text of a string, which can be a statement as well.
fn contains_secret(engine: Engine, sql: &str, nested: bool) -> bool {
    /// How many words can be between `IDENTIFIED` and the password.
    const REACH: usize = 6;
    let mut manages = None;
    let mut near = 0;
    let mut identified = false;
    for (token, range) in (Lexer { text: sql, pos: 0, engine }) {
        let text = &sql[range];
        match token {
            Token::Comment => continue,
            Token::Word => {
                let word = text.to_ascii_uppercase();
                let manages = *manages.get_or_insert_with(|| {
                    ["CREATE", "ALTER", "SET", "GRANT", "CHANGE", "START"].contains(&word.as_str())
                });
                let after_identified = std::mem::replace(&mut identified, word == "IDENTIFIED");
                if word.ends_with("PASSWORD") || identified {
                    // The password may be put together from several strings.
                    if manages && nested {
                        return true;
                    }
                    // Right after the word it is one in any statement, also in
                    // the body of `DO` or in one with a typing mistake.
                    near = if manages { REACH } else { 1 };
                    continue;
                }
                if after_identified && ["BY", "WITH", "VIA", "AS"].contains(&word.as_str()) {
                    near = REACH;
                    continue;
                }
                // The hash of a password.
                if near > 0 && word.starts_with("0X") && word.len() > 10 {
                    return true;
                }
            }
            _ if text.len() > 1 => {
                // Such as `CONNECTION 'host=db password=x'`.
                let mut inside = text.to_ascii_lowercase();
                if near > 0 || has_login(&inside) {
                    return true;
                }
                inside.retain(|c| !c.is_whitespace());
                if inside.contains("password=") {
                    return true;
                }
                if (inside.contains("password") || inside.contains("identified"))
                    && contains_secret(engine, &content(text), true)
                {
                    return true;
                }
            }
            _ => {}
        }
        near = near.saturating_sub(1);
    }
    false
}

/// What is between the quotes of a string, or in a comment that MySQL runs.
fn content(text: &str) -> String {
    if let Some(comment) = text.strip_prefix("/*") {
        return comment.trim_start_matches(['M', '!']).trim_end_matches("*/").to_string();
    }
    let Some(start) = text.find(['\'', '"', '`', '[', '$']) else { return String::new() };
    let text = &text[start..];
    if text.starts_with('$') {
        // `$tag$ … $tag$`
        let tag = text[1..].find('$').map_or(1, |len| len + 2);
        return text[tag..].strip_suffix(&text[..tag]).unwrap_or(&text[tag..]).to_string();
    }
    text[1..].trim_end_matches(['\'', '"', '`', ']']).replace("''", "'")
}

/// Whether there is a URL like `postgres://user:password@host`.
fn has_login(text: &str) -> bool {
    text.match_indices("://").any(|(ix, found)| {
        let rest = &text[ix + found.len()..];
        let end = rest.find(|c: char| c.is_whitespace() || "/?#'\"".contains(c));
        let login = rest[..end.unwrap_or(rest.len())].rsplit_once('@');
        login.is_some_and(|(login, _)| login.contains(':'))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(database: &str, sql: &str, at: u64) -> Entry {
        let config = ConnectionConfig::parse(&format!("postgres://bob:pw@h/{database}")).unwrap();
        let (sql, result) = (sql.into(), "1 row".into());
        Entry { at, place: Place::of(&config), sql, result, failed: false, ms: 1.5 }
    }

    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("skibidi-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            Self(dir)
        }
        fn file(&self) -> PathBuf {
            self.0.join("history.jsonl")
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn list(path: &Path) -> Vec<(String, u64)> {
        load(path).unwrap().into_iter().map(|e| (e.sql, e.at)).collect()
    }

    #[test]
    fn keeps_the_last_run_of_each_statement() {
        let dir = Dir::new("history");
        let path = &dir.file();
        assert_eq!(load(path), Ok(Vec::new()));
        let first = entry("shop", "select 1", 1);
        add(path, &first).unwrap();
        assert_eq!(load(path).unwrap(), [first]);
        add(path, &entry("shop", "select\n '😀'", 2)).unwrap();
        add(path, &entry("other", "select 1", 3)).unwrap();
        add(path, &entry("shop", "select 1", 4)).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(std::fs::metadata(path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        // A crash while writing.
        let mut file = std::fs::OpenOptions::new().append(true).open(path).unwrap();
        file.write_all(b"{\"at\": 5, \"sq").unwrap();
        drop(file);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        add(path, &entry("shop", "select 1", 6)).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(std::fs::metadata(path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        let sql = |sql: &str, at| (sql.to_string(), at);
        let emoji = "select\n '😀'";
        assert_eq!(list(path), [sql("select 1", 6), sql("select 1", 3), sql(emoji, 2)]);

        remove(path, &entry("shop", "select 1", 0)).unwrap();
        assert_eq!(list(path), [sql("select 1", 3), sql(emoji, 2)]);
        clear(path, Some(&entry("shop", "", 0).place)).unwrap();
        assert_eq!(list(path), [sql("select 1", 3)]);
        clear(path, None).unwrap();
        assert_eq!(list(path), []);
    }

    #[test]
    fn does_not_grow_forever() {
        let dir = Dir::new("history-size");
        let path = &dir.file();
        let filler = "x".repeat(60_000);
        for at in 0..300 {
            add(path, &entry("shop", &format!("select {at} -- {filler}"), at)).unwrap();
        }
        assert!(std::fs::metadata(path).unwrap().len() <= MAX_FILE);
        assert_eq!(load(path).unwrap()[0].at, 299);
        let count = load(path).unwrap().len();
        add(path, &entry("shop", &"x".repeat(MAX_STATEMENT + 1), 999)).unwrap();
        assert_eq!(load(path).unwrap().len(), count);
    }

    #[test]
    fn leaves_out_passwords() {
        use Engine::*;
        for (engine, sql) in [
            (Postgres, "CREATE USER bob WITH PASSWORD 'x1'"),
            (Postgres, "alter role bob /* new */ encrypted password E'x1'"),
            (Postgres, "alter role bob password $$x1$$"),
            (Postgres, "create user mapping for bob server s options (user 'b', password 'x1')"),
            (Postgres, "create subscription s connection 'host=h password=x1' publication p"),
            (Postgres, "select * from dblink('host=h password = x1', 'select 1') as t(a int)"),
            (Postgres, "create subscription s connection 'postgres://bob:x1@h/d' publication p"),
            (Postgres, "do $$ begin create role bob password 'x1'; end $$"),
            (Mysql, "CREATE USER 'bob'@'%' IDENTIFIED BY 'x1'"),
            (Mysql, "create user bob identified with caching_sha2_password by \"x1\""),
            (Mysql, "SET PASSWORD FOR bob = 'x1'"),
            (Mysql, "CHANGE REPLICATION SOURCE TO SOURCE_PASSWORD='x1'"),
            (Postgres, "do $$ begin create user bob password 'x1'; end $$"),
            (Postgres, "do $a$ begin execute 'alter user bob password ''x1'''; end $a$"),
            (Postgres, "do $$ begin execute format('alter user bob password %L', 'x1'); end $$"),
            (Postgres, "select dblink_exec('c', 'alter user bob password ''x1''')"),
            (Postgres, "select dblink_connect('host=h\npassword\t= x1')"),
            (Postgres, "select * from dblink('postgresql://bob:x1@h/db', 'select 1') as t(a int)"),
            (Postgres, "alter subscription s connection 'postgres://bob:x1@h'"),
            (Postgres, "craete user bob password 'x1'"),
            (Postgres, "alter user mapping for bob server s options (set password 'x1')"),
            (Mysql, "crate user bob identified by 'x1'"),
            (Mysql, "create user bob identified with 'caching_sha2_password' as 'x1'"),
            (Mysql, "create user bob identified with caching_sha2_password as 0x244124303035"),
            (Mysql, "create user bob /*!50000 identified by 'x1' */"),
            (Mysql, "set @sql = \"alter user bob identified by 'x1'\""),
            (Mysql, "create table t (a int) engine=federated connection='mysql://bob:x1@h/a/t'"),
        ] {
            assert!(has_secret(engine, sql), "{sql}");
        }
        for sql in [
            "select * from users where password = 'x'",
            "select password, 'a' from users",
            "select 'https://example.com:80/a@b', 'mailto:a@b'",
            "create table users (id int, password text, name text not null default 'a')",
            "update users set name = 'a'",
            "select password, identified from users where email = 'a@b:c'",
            "select 'https://example.com:80/a@b'",
            "select 'forgot password' from t where a = 'b'",
        ] {
            assert!(!has_secret(Postgres, sql), "{sql}");
        }
    }

    #[test]
    fn names_places() {
        let of = |url: &str| Place::of(&ConnectionConfig::parse(url).unwrap());
        assert_eq!(of("postgres://a@h/shop"), of("postgres://b:pw@h:5432/shop"));
        assert_eq!(of("postgres://a@h"), of("postgres://a@h/postgres"));
        assert_ne!(of("postgres://a@h/shop"), of("postgres://a@h/other"));
        assert_eq!(of("mysql://a@h/shop").label(), "shop on h:3306");
        assert_eq!(of("/data/shop.db").label(), "shop.db");
    }
}
