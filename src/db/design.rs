//! Creating tables, and changing the columns of existing ones.
//!
//! Either all changes are made or none of them. PostgreSQL and SQLite do that
//! with a transaction, MySQL by getting everything in a single statement.

use super::{
    CANCELLED, CancellationToken, Conn, Database, Engine, Kind, Result, RunOptions, Table,
    TableKind, explain_lock,
    schema::Column,
    sql::{self, Lexer, Token, ident, literal, table_name},
};
use std::{collections::HashSet, ops::Range, sync::Arc};

/// The way a column should be.
#[derive(Clone, Debug, PartialEq)]
pub struct Draft {
    /// Position in the existing table. `None` for a new column.
    pub origin: Option<usize>,
    pub name: String,
    pub type_name: String,
    /// The way it is typed: `active` stands for the text `'active'`.
    pub default: String,
    pub required: bool,
    /// Part of the primary key. Only new tables can choose.
    pub key: bool,
}

/// What the columns of a table are like now.
#[derive(Clone, Debug)]
pub struct Current {
    pub draft: Draft,
    /// The default the way the database writes it.
    default: Option<String>,
    /// PostgreSQL only, when it is not the usual one of the type.
    collation: Option<String>,
    /// The database hands out the numbers.
    pub numbered: bool,
    /// Its values are computed, so it can only be renamed or deleted.
    pub computed: bool,
    /// Another type would stop the numbering.
    pub fixed_type: bool,
}

/// The table that is being made or changed.
#[derive(Clone, Debug)]
pub struct Design {
    engine: Engine,
    /// PostgreSQL has identity columns since version 10.
    old_postgres: bool,
    pub table: Option<Arc<Table>>,
    pub columns: Vec<Current>,
    /// The `CREATE TABLE` statement in SQLite and MySQL, and a list of the
    /// columns in PostgreSQL.
    source: String,
}

/// What it takes to get there.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Plan {
    pub steps: Vec<String>,
    /// For what SQLite can only do by making the table again.
    rebuild: Option<Rebuild>,
    /// Names of columns that won't exist any more. Only filled for MySQL.
    gone: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
struct Rebuild {
    table: String,
    /// Columns by their new names.
    changes: Vec<(String, Change)>,
    adds: Vec<String>,
}

/// New parts of a column definition.
#[derive(Clone, Debug, Default, PartialEq)]
struct Change {
    type_name: Option<String>,
    required: Option<bool>,
    /// The inner `None` removes the default.
    default: Option<Option<String>>,
}

impl Plan {
    pub fn is_empty(&self) -> bool {
        self.steps.is_empty() && self.rebuild.is_none()
    }

    /// The statements, to be read by people.
    pub fn text(&self) -> String {
        let mut out: Vec<String> = self.steps.iter().map(|step| format!("{step};")).collect();
        if let Some(rebuild) = &self.rebuild {
            let mut names: Vec<&str> = rebuild.changes.iter().map(|(name, _)| &**name).collect();
            names.extend(rebuild.adds.iter().map(|definition| &**definition));
            out.push(format!(
                "-- SQLite can't change this directly: {}\n\
                 -- The table is made again and all rows are copied over,\n\
                 -- with its indexes and triggers.",
                names.join(", ")
            ));
        }
        out.join("\n")
    }
}

/// Types to choose from. Any other one can be typed.
pub fn common_types(engine: Engine) -> &'static [&'static str] {
    match engine {
        Engine::Postgres => &[
            "text", "varchar(255)", "integer", "bigint", "numeric(12,2)", "double precision",
            "boolean", "date", "timestamp", "timestamptz", "time", "uuid", "jsonb", "bytea",
        ],
        Engine::Mysql => &[
            "varchar(255)", "text", "int", "bigint", "decimal(12,2)", "double", "boolean", "date",
            "datetime", "time", "json", "blob",
        ],
        Engine::Sqlite => {
            &["TEXT", "INTEGER", "REAL", "NUMERIC", "BOOLEAN", "DATE", "DATETIME", "BLOB"]
        }
    }
}

/// The type of a new `id` column.
pub fn key_type(engine: Engine) -> &'static str {
    if engine == Engine::Sqlite { "INTEGER" } else { "bigint" }
}

/// Why a table can't be changed here, if so.
pub fn read_only(engine: Engine, table: &Table) -> Option<&'static str> {
    match table.kind {
        TableKind::View => Some("This is a view."),
        TableKind::Table => sql::read_only(engine, table),
    }
}

/// Whether a new type can change values without an error, by rounding them
/// for example.
pub fn converts(engine: Engine, old: &str, new: &str) -> bool {
    let (from, to) = (Kind::from_type_name(old), Kind::from_type_name(new));
    match to {
        _ if old.trim().eq_ignore_ascii_case(new.trim()) => false,
        Kind::Integer if from == Kind::Integer => false,
        // SQLite turns `007` into 7 in a column for dates, too.
        Kind::Integer | Kind::Number | Kind::Temporal | Kind::Bool => true,
        // The others write only the first digits of some numbers.
        _ => engine != Engine::Postgres && from == Kind::Number,
    }
}

// Defaults

fn is_number(text: &str) -> bool {
    text.bytes().all(|b| b.is_ascii_digit() || b"+-.eE".contains(&b)) && text.parse::<f64>().is_ok()
}

/// `now()` and the like, up to the very end of the text.
fn is_call(engine: Engine, text: &str) -> bool {
    let Some(open) = text.find('(') else { return false };
    let name = &text[..open];
    let is_name = name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.');
    is_name && is_group(engine, &text[open..])
}

/// One pair of parentheses around everything.
fn is_group(engine: Engine, text: &str) -> bool {
    text.starts_with('(')
        && matches!(&parts(engine, text)[..], [all] if all.end == text.len())
        && text.ends_with(')')
        && !has_comment(engine, text)
}

/// A comment could hide what comes after the text.
fn has_comment(engine: Engine, text: &str) -> bool {
    Lexer { text, pos: 0, engine }.any(|(token, _)| token == Token::Comment)
}

/// `'open'` or `'open'::text`, and nothing behind it.
fn is_quoted(engine: Engine, text: &str) -> bool {
    let all = parts(engine, text);
    let Some(first) = all.first().map(|part| &text[part.clone()]) else { return false };
    let closed = first.len() > 1 && first.starts_with('\'') && first.ends_with('\'');
    let cast = engine == Engine::Postgres
        && all.len() > 3
        && text[first.len()..].starts_with("::")
        && !has_comment(engine, text)
        && !all.iter().any(|part| matches!(&text[part.clone()], "," | ";" | ")"));
    closed && (first.len() == text.len() || cast)
}

fn is_clock(text: &str) -> bool {
    let word = text.split('(').next().unwrap_or("").to_ascii_lowercase();
    matches!(&*word, "current_timestamp" | "current_date" | "current_time" | "localtimestamp")
}

fn is_expression(engine: Engine, text: &str) -> bool {
    is_quoted(engine, text) || is_group(engine, text) || is_clock(text) || is_call(engine, text)
}

/// Turns what was typed into SQL.
fn default_sql(engine: Engine, type_name: &str, text: &str) -> Option<String> {
    let text = text.trim();
    if text.is_empty() || text.eq_ignore_ascii_case("null") {
        return None;
    }
    let kind = Kind::from_type_name(type_name);
    let lower = type_name.trim().to_ascii_lowercase();
    let is_word = ["true", "false"].iter().any(|word| text.eq_ignore_ascii_case(word));
    let plain = match kind {
        Kind::Text | Kind::Json => false,
        _ => is_number(text) && !(kind == Kind::Bool && engine == Engine::Postgres) || is_word,
    };
    let call = is_call(engine, text);
    let out = match () {
        _ if engine == Engine::Sqlite && text.eq_ignore_ascii_case("now()") => {
            return Some("CURRENT_TIMESTAMP".into());
        }
        _ if plain || is_expression(engine, text) => text.to_string(),
        _ => literal(engine, text),
    };
    let wrap = !out.starts_with('(')
        && match engine {
            Engine::Postgres => false,
            Engine::Sqlite => call,
            Engine::Mysql => {
                // The only function that works without parentheses, and only here.
                let is_time = lower.starts_with("datetime") || lower.starts_with("timestamp");
                let word = text.split('(').next().unwrap_or("").to_ascii_lowercase();
                let now = matches!(&*word, "current_timestamp" | "now" | "localtimestamp");
                let base = lower.split('(').next().unwrap_or("");
                let large = base.ends_with("text") || base.ends_with("blob") || base == "json";
                large || (call || is_clock(text)) && !(is_time && now)
            }
        };
    Some(if wrap { format!("({out})") } else { out })
}

/// The other way around, for the text box.
fn shown_default(engine: Engine, raw: &str) -> String {
    let quoted = || {
        let rest = raw.strip_prefix('\'')?;
        let mut text = String::new();
        let mut chars = rest.char_indices().peekable();
        let end = loop {
            match chars.next()? {
                (ix, '\'') => {
                    if chars.next_if(|(_, c)| *c == '\'').is_none() {
                        break ix + 1;
                    }
                    text.push('\'');
                }
                (_, '\\') if engine == Engine::Mysql => return None,
                (_, c) => text.push(c),
            }
        };
        let after = &rest[end..];
        let is_cast = after.starts_with("::") && !after.contains(['(', '\'']) || after.is_empty();
        let clear = !text.is_empty()
            && text.trim() == text
            && !text.eq_ignore_ascii_case("null")
            && !is_expression(engine, &text);
        (is_cast && clear).then_some(text)
    };
    quoted().unwrap_or_else(|| raw.to_string())
}

// Reading `CREATE TABLE`

/// The parts of some SQL: words, quoted names and texts, and everything in a
/// pair of parentheses as one. Comments are left out.
fn parts(engine: Engine, text: &str) -> Vec<Range<usize>> {
    let mut lexer = Lexer { text, pos: 0, engine };
    let mut out: Vec<Range<usize>> = Vec::new();
    let mut depth = 0;
    while let Some((token, range)) = lexer.next() {
        let piece = &text[range.clone()];
        let mut range = range;
        if token == Token::Comment {
            continue;
        }
        if piece == "[" && engine == Engine::Sqlite {
            range.end = text[range.start..].find(']').map_or(text.len(), |ix| range.start + ix + 1);
            lexer.pos = range.end;
        }
        if depth > 0 {
            match piece {
                "(" => depth += 1,
                ")" => depth -= 1,
                _ => {}
            }
            if let Some(last) = out.last_mut() {
                last.end = range.end;
            }
            continue;
        }
        if piece == "(" {
            depth = 1;
        }
        // `'it''s'` arrives in two pieces.
        let quote = piece.as_bytes()[0];
        if matches!(quote, b'\'' | b'"' | b'`')
            && let Some(last) = out.last_mut()
            && last.end == range.start
            && text.as_bytes()[last.start] == quote
        {
            last.end = range.end;
            continue;
        }
        out.push(range);
    }
    out
}

/// A `CREATE TABLE` statement taken apart.
struct Source<'a> {
    engine: Engine,
    text: &'a str,
    name: Range<usize>,
    columns: Vec<Definition>,
}

/// Where the parts of a column definition are.
#[derive(Debug)]
struct Definition {
    name: String,
    type_name: Range<usize>,
    /// `CHARACTER SET` and `COLLATE`, which belong to the type in MySQL.
    charset: Vec<Range<usize>>,
    not_null: Option<Range<usize>>,
    null: Option<Range<usize>>,
    default: Option<Range<usize>>,
    default_value: Option<Range<usize>>,
    on_update: Option<Range<usize>>,
    computed: bool,
    numbered: bool,
    /// Where new parts can go.
    insert: usize,
    end: usize,
}

fn unquoted(name: &str) -> String {
    let inner = || name.get(1..name.len() - 1).unwrap_or("");
    match name.as_bytes().first() {
        Some(b'"') => inner().replace("\"\"", "\""),
        Some(b'`') => inner().replace("``", "`"),
        Some(b'\'') => inner().replace("''", "'"),
        Some(b'[') => inner().to_string(),
        _ => name.to_string(),
    }
}

impl<'a> Source<'a> {
    fn parse(engine: Engine, text: &'a str) -> Option<Self> {
        let all = parts(engine, text);
        let is = |range: &Range<usize>, word: &str| text[range.clone()].eq_ignore_ascii_case(word);
        let body = all.iter().position(|part| text[part.clone()].starts_with('('))?;
        if !is(all.first()?, "CREATE")
            || body < 3
            || all[..body - 1].iter().any(|part| is(part, "VIRTUAL"))
        {
            return None;
        }
        let name = all[body - 1].clone();
        // Without its end it is not from the database.
        let inside = text[all[body].clone()].strip_prefix('(')?.strip_suffix(')')?;
        let inside = all[body].start + 1..all[body].start + 1 + inside.len();
        let inner: Vec<_> = parts(engine, &text[inside.clone()])
            .into_iter()
            .map(|part| part.start + inside.start..part.end + inside.start)
            .collect();
        let mut columns = inner
            .split(|part| &text[part.clone()] == ",")
            .take_while(|item| {
                let rules = ["CONSTRAINT", "PRIMARY", "UNIQUE", "CHECK", "FOREIGN"];
                // In SQLite, `key` can be a column.
                let own = ["KEY", "INDEX", "FULLTEXT", "SPATIAL"];
                item.first().is_some_and(|first| {
                    !rules.iter().any(|word| is(first, word))
                        && !(engine == Engine::Mysql && own.iter().any(|word| is(first, word)))
                })
            })
            .map(|item| Definition::parse(engine, text, item))
            .collect::<Option<Vec<_>>>()?;
        if engine == Engine::Mysql {
            // What looks like a comment at the end can be `INVISIBLE`.
            let commas = inner.iter().filter(|part| &text[(*part).clone()] == ",");
            for (column, comma) in columns.iter_mut().zip(commas.map(|c| c.start).chain([inside.end])) {
                column.end = column.type_name.start + text[column.type_name.start..comma].trim_end().len();
            }
        }
        Some(Self { engine, text, name, columns })
    }

    fn find(&self, name: &str) -> Option<&Definition> {
        self.columns.iter().find(|c| c.name.eq_ignore_ascii_case(name))
    }

    /// The edits that make a column different.
    fn edits(&self, column: &Definition, change: &Change) -> Vec<(Range<usize>, String)> {
        let mut edits = Vec::new();
        let mut insert = String::new();
        if let Some(type_name) = &change.type_name {
            let empty = column.type_name.is_empty();
            let text = if empty { format!(" {type_name}") } else { type_name.clone() };
            edits.push((column.type_name.clone(), text));
            if self.engine == Engine::Mysql {
                let kind = Kind::from_type_name(type_name);
                if !matches!(kind, Kind::Text) {
                    edits.extend(column.charset.iter().map(|part| (part.clone(), String::new())));
                }
                if kind != Kind::Temporal {
                    edits.extend(column.on_update.iter().map(|part| (part.clone(), String::new())));
                }
            }
        }
        if let Some(required) = change.required {
            edits.extend(column.not_null.iter().map(|part| (part.clone(), String::new())));
            edits.extend(column.null.iter().map(|part| (part.clone(), String::new())));
            match required {
                true => insert += " NOT NULL",
                // Older servers treat a `timestamp` as required otherwise.
                false if self.engine == Engine::Mysql => insert += " NULL",
                false => {}
            }
        }
        let is_null = column
            .default_value
            .clone()
            .is_some_and(|value| self.text[value].eq_ignore_ascii_case("null"));
        let clears = change.required == Some(true) && is_null;
        if change.default.is_some() || clears {
            edits.extend(column.default.iter().map(|part| (part.clone(), String::new())));
        }
        if let Some(Some(default)) = &change.default {
            insert += &format!(" DEFAULT {default}");
        }
        if !insert.is_empty() {
            edits.push((column.insert..column.insert, insert));
        }
        edits
    }
}

/// Replaces parts of a text. They must not overlap.
fn apply(text: &str, mut edits: Vec<(Range<usize>, String)>) -> String {
    // What is inserted where another part ends comes after that part.
    edits.sort_by_key(|(range, _)| (range.start, range.end));
    let mut out = String::new();
    let mut at = 0;
    for (range, new) in edits {
        out += &text[at..range.start];
        if new.is_empty() && out.ends_with(' ') && !text[range.end..].starts_with(|c: char| c.is_alphanumeric()) {
            out.pop();
        }
        out += &new;
        at = range.end;
    }
    out + &text[at..]
}

impl Definition {
    fn parse(engine: Engine, text: &str, item: &[Range<usize>]) -> Option<Self> {
        let is = |ix: usize, word: &str| {
            item.get(ix).is_some_and(|part| text[part.clone()].eq_ignore_ascii_case(word))
        };
        let name = item.first()?;
        let mysql = engine == Engine::Mysql;
        let starts = |ix: usize| {
            let common = [
                "NOT", "NULL", "DEFAULT", "COLLATE", "GENERATED", "AS", "CHECK", "PRIMARY",
                "UNIQUE", "REFERENCES", "CONSTRAINT",
            ];
            let own = ["CHARACTER", "CHARSET", "AUTO_INCREMENT", "COMMENT", "ON", "INVISIBLE"];
            common.iter().any(|word| is(ix, word)) || mysql && own.iter().any(|word| is(ix, word))
        };
        let last = (1..item.len()).find(|ix| starts(*ix)).unwrap_or(item.len());
        let type_name = match last {
            1 => name.end..name.end,
            _ => item[1].start..item[last - 1].end,
        };
        let mut out = Self {
            name: unquoted(&text[name.clone()]),
            insert: type_name.end,
            type_name,
            charset: Vec::new(),
            not_null: None,
            null: None,
            default: None,
            default_value: None,
            on_update: None,
            computed: false,
            numbered: false,
            end: item.last()?.end,
        };
        // A rule can have a name, which goes with it.
        let from = |ix: usize| {
            if ix >= 3 && is(ix - 2, "CONSTRAINT") { item[ix - 2].start } else { item[ix].start }
        };
        let mut ix = last;
        while ix < item.len() {
            if is(ix, "NOT") && is(ix + 1, "NULL") {
                let mut end = ix + 1;
                if is(ix + 2, "ON") && is(ix + 3, "CONFLICT") {
                    end = (ix + 4).min(item.len() - 1);
                }
                out.not_null = Some(from(ix)..item[end].end);
                ix = end;
            } else if is(ix, "NULL") {
                out.null = Some(from(ix)..item[ix].end);
            } else if is(ix, "DEFAULT") {
                let mut end = ix + 1;
                let first = item.get(end)?;
                if matches!(&text[first.clone()], "+" | "-") {
                    end += 1;
                }
                // `1.5` and `now(6)` are several parts without space. A text can
                // have the next rule right behind it.
                while !text[item.get(end)?.clone()].starts_with(['(', '\'', '"', '`', '['])
                    && item.get(end + 1).is_some_and(|next| next.start == item[end].end)
                {
                    end += 1;
                }
                out.default = Some(from(ix)..item[end].end);
                out.default_value = Some(first.start..item[end].end);
                ix = end;
            } else if is(ix, "CHARACTER") && is(ix + 1, "SET") {
                out.charset.push(item[ix].start..item.get(ix + 2)?.end);
                out.insert = item[ix + 2].end;
                ix += 2;
            } else if is(ix, "COLLATE") {
                let end = item.get(ix + 1)?.end;
                if mysql {
                    out.charset.push(item[ix].start..end);
                    out.insert = out.insert.max(end);
                }
                ix += 1;
            } else if is(ix, "ON") && is(ix + 1, "UPDATE") && mysql {
                let mut end = ix + 2;
                while item.get(end + 1).is_some_and(|next| next.start == item[end].end) {
                    end += 1;
                }
                out.on_update = Some(item[ix].start..item.get(end)?.end);
                ix = end;
            } else if is(ix, "COMMENT") && mysql {
                ix += 1;
            } else if is(ix, "ON") && (is(ix + 1, "DELETE") || is(ix + 1, "UPDATE")) {
                // `ON DELETE SET NULL` has nothing to do with this column.
                ix += if is(ix + 2, "SET") || is(ix + 2, "NO") { 3 } else { 2 };
            } else if is(ix, "GENERATED") || is(ix, "AS") {
                out.computed = true;
            } else if is(ix, "AUTO_INCREMENT") {
                out.numbered = true;
            }
            ix += 1;
        }
        Some(out)
    }
}

// Planning

impl Design {
    pub fn new(db: &Database) -> Self {
        let major: u32 =
            db.version.split([' ', '.']).nth(1).and_then(|n| n.parse().ok()).unwrap_or(0);
        Self {
            engine: db.engine(),
            old_postgres: db.engine() == Engine::Postgres && major < 10,
            table: None,
            columns: Vec::new(),
            source: String::new(),
        }
    }

    /// Reads what there is to know about a table.
    pub async fn load(db: &Database, table: Arc<Table>) -> Result<Self> {
        let source = source(db, &table).await?;
        let mut design = Self { source, table: Some(table.clone()), ..Self::new(db) };
        design.columns = read_columns(design.engine, &table, &design.source).ok_or(
            "This table can't be changed here. If something else has just changed it, \
             refresh the list of tables and try again. Otherwise use a query.",
        )?;
        Ok(design)
    }

    fn same_name(&self, a: &str, b: &str) -> bool {
        // Only PostgreSQL tells `a` and `A` apart.
        if self.engine == Engine::Postgres { a == b } else { a.to_lowercase() == b.to_lowercase() }
    }

    /// What is wrong with the draft, if it can be told without the database.
    pub fn check(&self, name: &str, drafts: &[Draft]) -> Result<()> {
        sql::check_database_name(self.engine, name).map_err(|error| match name.is_empty() {
            true => "Enter a name for the table".into(),
            false => error,
        })?;
        if drafts.is_empty() {
            return Err("A table needs at least one column".into());
        }
        for (ix, draft) in drafts.iter().enumerate() {
            if draft.name.is_empty() {
                return Err("Every column needs a name".into());
            }
            sql::check_database_name(self.engine, &draft.name)?;
            if drafts[..ix].iter().any(|other| self.same_name(&other.name, &draft.name)) {
                return Err(format!("There are two columns called “{}”", draft.name));
            }
            let text = &draft.type_name;
            let balanced = {
                let all = parts(self.engine, text);
                let bad = |part: &Range<usize>| matches!(&text[part.clone()], "," | ";" | ")");
                let open = |part: &Range<usize>| {
                    text[part.clone()].starts_with('(') && !text[part.clone()].ends_with(')')
                };
                !all.iter().any(|part| bad(part) || open(part)) && !text.contains("--")
            };
            if text.is_empty() && self.engine != Engine::Sqlite {
                return Err(format!("Choose a type for “{}”", draft.name));
            }
            if !balanced {
                return Err(format!("The type of “{}” is not complete", draft.name));
            }
        }
        Ok(())
    }

    /// Whether the database will number the rows with this column. That is so
    /// for a new table with one whole number as its key.
    pub fn is_numbered(&self, drafts: &[Draft], ix: usize) -> bool {
        self.table.is_none()
            && drafts[ix].key
            && drafts.iter().filter(|draft| draft.key).count() == 1
            && Kind::from_type_name(&drafts[ix].type_name) == Kind::Integer
            && drafts[ix].default.trim().is_empty()
    }

    /// The statements that turn the table into this. Expects a draft that
    /// passed [`Self::check`].
    pub fn plan(&self, schema: Option<&str>, name: &str, drafts: &[Draft]) -> Plan {
        match &self.table {
            None => Plan { steps: vec![self.create(schema, name, drafts)], ..Plan::default() },
            Some(table) if self.engine == Engine::Mysql => self.alter_mysql(table, name, drafts),
            Some(table) => self.alter(table, name, drafts),
        }
    }

    fn create(&self, schema: Option<&str>, name: &str, drafts: &[Draft]) -> String {
        let engine = self.engine;
        let keys: Vec<_> = drafts.iter().filter(|draft| draft.key).collect();
        let mut lines: Vec<String> = Vec::new();
        for (ix, draft) in drafts.iter().enumerate() {
            let alone = draft.key && keys.len() == 1;
            let mut line = self.definition(draft);
            if self.is_numbered(drafts, ix) {
                let quoted = ident(engine, &draft.name);
                let kind = draft.type_name.trim();
                let serial = kind.to_ascii_lowercase().contains("serial");
                line = match engine {
                    // Only this very type makes SQLite number the rows.
                    Engine::Sqlite => format!("{quoted} INTEGER"),
                    Engine::Mysql => format!("{quoted} {kind} NOT NULL AUTO_INCREMENT"),
                    Engine::Postgres if serial => format!("{quoted} {kind}"),
                    Engine::Postgres if self.old_postgres => {
                        let small = matches!(&*kind.to_ascii_lowercase(), "smallint" | "int2");
                        let large = matches!(&*kind.to_ascii_lowercase(), "bigint" | "int8");
                        let kind = if small { "smallserial" } else if large { "bigserial" } else { "serial" };
                        format!("{quoted} {kind}")
                    }
                    Engine::Postgres => format!("{quoted} {kind} GENERATED BY DEFAULT AS IDENTITY"),
                };
            }
            if alone {
                line += " PRIMARY KEY";
            }
            lines.push(line);
        }
        if keys.len() > 1 {
            let keys: Vec<_> = keys.iter().map(|draft| ident(engine, &draft.name)).collect();
            lines.push(format!("PRIMARY KEY ({})", keys.join(", ")));
        }
        let table = qualified(engine, schema, name);
        format!("CREATE TABLE {table} (\n  {}\n)", lines.join(",\n  "))
    }

    /// A new column. Leaves out the key.
    fn definition(&self, draft: &Draft) -> String {
        let mut out = format!("{} {}", ident(self.engine, &draft.name), draft.type_name.trim());
        out.truncate(out.trim_end().len());
        if draft.required || draft.key {
            out += " NOT NULL";
        }
        if let Some(default) = default_sql(self.engine, &draft.type_name, &draft.default) {
            out += &format!(" DEFAULT {default}");
        }
        out
    }

    fn change(&self, draft: &Draft) -> Change {
        let Some(old) = draft.origin.map(|ix| &self.columns[ix]) else { return Change::default() };
        if old.computed {
            return Change::default();
        }
        let retyped = !old.fixed_type
            && !draft.type_name.trim().eq_ignore_ascii_case(old.draft.type_name.trim());
        let mut default = (draft.default.trim() != old.draft.default.trim())
            .then(|| default_sql(self.engine, &draft.type_name, &draft.default));
        if retyped && default.is_none() && old.draft.default != old.default.as_deref().unwrap_or("") {
            // A plain value may be written differently for the new type.
            let new = default_sql(self.engine, &draft.type_name, &draft.default);
            default = (new != old.default).then_some(new);
        }
        Change {
            type_name: retyped.then(|| draft.type_name.trim().to_string()),
            required: (draft.required != old.draft.required && !old.draft.key)
                .then_some(draft.required),
            default: default.filter(|_| !old.numbered),
        }
    }

    fn dropped(&self, drafts: &[Draft]) -> Vec<&str> {
        let kept: HashSet<_> = drafts.iter().filter_map(|draft| draft.origin).collect();
        let columns = self.columns.iter().enumerate().filter(|(ix, _)| !kept.contains(ix));
        columns.map(|(_, column)| &*column.draft.name).collect()
    }

    /// Old and new names in an order that never has one twice.
    fn renames(&self, drafts: &[Draft]) -> Vec<(String, String)> {
        let mut now: Vec<(String, String)> = drafts
            .iter()
            .filter_map(|draft| {
                Some((self.columns[draft.origin?].draft.name.clone(), draft.name.clone()))
            })
            .collect();
        let mut out = Vec::new();
        let mut n = 0;
        while let Some(todo) = now.iter().position(|(from, to)| from != to) {
            let is_free = |ix: usize| {
                let to = &now[ix].1;
                !now.iter().enumerate().any(|(i, (from, _))| i != ix && self.same_name(from, to))
            };
            let ready = (0..now.len()).find(|ix| now[*ix].0 != now[*ix].1 && is_free(*ix));
            let (ix, to) = match ready {
                Some(ix) => (ix, now[ix].1.clone()),
                // Two columns trade their names.
                None => {
                    n += 1;
                    (todo, format!("skibidi_renamed_{n}"))
                }
            };
            out.push((std::mem::replace(&mut now[ix].0, to.clone()), to));
        }
        out
    }

    fn alter(&self, table: &Table, name: &str, drafts: &[Draft]) -> Plan {
        let engine = self.engine;
        let alter = format!("ALTER TABLE {}", table_name(engine, table));
        let mut plan = Plan::default();
        let steps = &mut plan.steps;
        for column in self.dropped(drafts) {
            steps.push(format!("{alter} DROP COLUMN {}", ident(engine, column)));
        }
        for (from, to) in self.renames(drafts) {
            let (from, to) = (ident(engine, &from), ident(engine, &to));
            steps.push(format!("{alter} RENAME COLUMN {from} TO {to}"));
        }
        let mut rebuild = Rebuild { table: name.to_string(), ..Rebuild::default() };
        for draft in drafts {
            let change = self.change(draft);
            if change == Change::default() {
                continue;
            }
            if engine == Engine::Sqlite {
                rebuild.changes.push((draft.name.clone(), change));
            } else if let Some(old) = draft.origin.map(|ix| &self.columns[ix]) {
                let column = format!("{alter} ALTER COLUMN {}", ident(engine, &draft.name));
                steps.extend(alter_postgres(&change, old, draft).iter().map(|s| format!("{column} {s}")));
            }
        }
        let adds: Vec<_> = drafts.iter().filter(|draft| draft.origin.is_none()).collect();
        // SQLite only adds columns when it needn't compute anything. All of
        // them go the same way, so that they stay in order.
        let computes = |draft: &&Draft| {
            let default = default_sql(engine, &draft.type_name, &draft.default);
            default.is_some_and(|text| text.starts_with('(') || is_clock(&text))
        };
        if engine == Engine::Sqlite && adds.iter().any(computes) {
            rebuild.adds = adds.iter().map(|draft| self.definition(draft)).collect();
        } else {
            let adds = adds.iter().map(|draft| self.definition(draft));
            steps.extend(adds.map(|add| format!("{alter} ADD COLUMN {add}")));
        }
        if name != table.name {
            let mut alter = alter;
            if engine == Engine::Sqlite && self.same_name(name, &table.name) {
                // SQLite takes `a` and `A` for two tables with the same name.
                let between = ident(engine, "skibidi_renamed_table");
                steps.push(format!("{alter} RENAME TO {between}"));
                alter = format!("ALTER TABLE {between}");
            }
            steps.push(format!("{alter} RENAME TO {}", ident(engine, name)));
        }
        if !rebuild.changes.is_empty() || !rebuild.adds.is_empty() {
            plan.rebuild = Some(rebuild);
        }
        plan
    }

    /// One statement, because MySQL can't take back several.
    fn alter_mysql(&self, table: &Table, name: &str, drafts: &[Draft]) -> Plan {
        let engine = self.engine;
        let Some(source) = Source::parse(engine, &self.source) else { return Plan::default() };
        let quoted = |name: &str| ident(engine, name);
        let mut clauses: Vec<String> =
            self.dropped(drafts).iter().map(|name| format!("DROP COLUMN {}", quoted(name))).collect();
        for draft in drafts {
            let Some(old) = draft.origin.map(|ix| &self.columns[ix].draft) else {
                clauses.push(format!("ADD COLUMN {}", self.definition(draft)));
                continue;
            };
            let change = self.change(draft);
            let renamed = old.name != draft.name;
            let Some(column) = source.find(&old.name) else { continue };
            if !renamed && change == Change::default() {
                continue;
            }
            // MySQL forgets everything about a column that isn't repeated.
            let start = column.type_name.start;
            let edits = source.edits(column, &change).into_iter();
            let edits = edits.map(|(range, new)| (range.start - start..range.end - start, new));
            let definition = apply(&source.text[start..column.end], edits.collect());
            clauses.push(match renamed {
                true => format!("CHANGE COLUMN {} {} {definition}", quoted(&old.name), quoted(&draft.name)),
                false => format!("MODIFY COLUMN {} {definition}", quoted(&old.name)),
            });
        }
        if name != table.name {
            clauses.push(format!("RENAME TO {}", qualified(engine, table.schema.as_deref(), name)));
        }
        let is_gone = |name: &&str| !drafts.iter().any(|draft| self.same_name(&draft.name, name));
        let names = self.columns.iter().map(|column| &*column.draft.name);
        let gone = names.filter(is_gone).map(str::to_string).collect();
        let mut plan = Plan { gone, ..Plan::default() };
        if !clauses.is_empty() {
            let table = table_name(engine, table);
            plan.steps.push(format!("ALTER TABLE {table}\n  {}", clauses.join(",\n  ")));
        }
        plan
    }
}

fn qualified(engine: Engine, schema: Option<&str>, name: &str) -> String {
    match schema {
        Some(schema) => format!("{}.{}", ident(engine, schema), ident(engine, name)),
        None => ident(engine, name),
    }
}

fn alter_postgres(change: &Change, old: &Current, draft: &Draft) -> Vec<String> {
    let mut out = Vec::new();
    let mut default = change.default.clone();
    if let Some(type_name) = &change.type_name {
        // The default can keep the type from being changed.
        if old.default.is_some() {
            out.push("DROP DEFAULT".into());
            default = Some(default.unwrap_or_else(|| old.default.clone())).filter(Option::is_some);
        }
        let column = ident(Engine::Postgres, &draft.name);
        // PostgreSQL goes back to the usual one if it isn't repeated.
        let is_text = Kind::from_type_name(type_name.trim_end_matches("[]")) == Kind::Text;
        let collation = match old.collation.as_ref().filter(|_| is_text) {
            Some(collation) => format!(" COLLATE {collation}"),
            None => String::new(),
        };
        out.push(match conversion(type_name) {
            Some(target) => format!("TYPE {type_name}{collation} USING {column}::{target}"),
            None => format!("TYPE {type_name}"),
        });
    }
    match default {
        Some(Some(default)) => out.push(format!("SET DEFAULT {default}")),
        Some(None) => out.push("DROP DEFAULT".into()),
        None => {}
    }
    match change.required {
        Some(true) => out.push("SET NOT NULL".into()),
        Some(false) => out.push("DROP NOT NULL".into()),
        None => {}
    }
    out
}

/// What to convert the values to. With a length, PostgreSQL would cut off
/// longer values in silence; without it, they are an error.
fn conversion(type_name: &str) -> Option<String> {
    let lower = type_name.to_ascii_lowercase();
    if let Some(end) = lower.ends_with(']').then(|| lower.find('[')).flatten() {
        let item = conversion(&type_name[..end])?;
        return Some(format!("{item}{}", &type_name[end..]));
    }
    let words = ["character", "varchar", "char", "bpchar", "nchar"];
    if words.contains(&lower.split(['(', ' ']).next().unwrap_or("")) {
        return Some("text".into());
    }
    if lower.starts_with("bit") {
        return None;
    }
    let mut out = String::new();
    let mut depth = 0;
    for c in type_name.chars() {
        match c {
            '(' => depth += 1,
            ')' => depth -= 1,
            c if depth == 0 => out.push(c),
            _ => {}
        }
    }
    Some(out.trim().into())
}

fn read_columns(engine: Engine, table: &Table, source: &str) -> Option<Vec<Current>> {
    let parsed = match engine {
        Engine::Postgres => None,
        _ => Some(Source::parse(engine, source)?),
    };
    if let Some(parsed) = &parsed {
        let names = parsed.columns.iter().map(|column| column.name.to_lowercase());
        if !names.eq(table.columns.iter().map(|column| column.name.to_lowercase())) {
            return None;
        }
    }
    // Name, type, whether it is required, default and collation.
    let listed: Vec<Vec<&str>> = match engine {
        Engine::Postgres => source.split('\x1e').map(|line| line.split('\x1f').collect()).collect(),
        _ => Vec::new(),
    };
    if engine == Engine::Postgres {
        let is_known = |(column, line): (&Column, &Vec<&str>)| {
            let required = if column.nullable { "f" } else { "t" };
            let default = column.default.as_deref().unwrap_or("");
            line.starts_with(&[&*column.name, &*column.type_name, required, default])
        };
        if listed.len() != table.columns.len() || !table.columns.iter().zip(&listed).all(is_known) {
            return None;
        }
    }
    let alias = sql::has_rowid_alias(engine, table);
    let columns = table.columns.iter().enumerate().map(|(ix, column): (usize, &Column)| {
        let definition = parsed.as_ref().map(|parsed| &parsed.columns[ix]);
        let nextval = column.default.as_deref().is_some_and(|d| d.starts_with("nextval("));
        let (computed, numbered) = match definition {
            Some(definition) => {
                (definition.computed, definition.numbered || alias && column.primary.is_some())
            }
            None => {
                let computed = column.auto && column.default.is_some() && !nextval;
                (computed, column.auto && !computed)
            }
        };
        let default = match definition {
            Some(definition) => definition.default_value.clone().map(|v| source[v].to_string()),
            None => column.default.clone(),
        };
        let is_null = |text: &String| {
            let text = text.to_ascii_lowercase();
            text == "null" || text.starts_with("null::")
        };
        let default = default.filter(|text| !is_null(text));
        let shown = default.as_deref().filter(|_| !numbered && !computed);
        Current {
            draft: Draft {
                origin: Some(ix),
                name: column.name.clone(),
                type_name: column.type_name.clone(),
                default: shown.map(|raw| shown_default(engine, raw)).unwrap_or_default(),
                required: !column.nullable || column.primary.is_some(),
                key: column.primary.is_some(),
            },
            default,
            collation: listed
                .get(ix)
                .and_then(|line| line.get(4))
                .filter(|text| !text.is_empty())
                .map(|text| text.to_string()),
            numbered,
            computed,
            fixed_type: computed || alias && column.primary.is_some(),
        }
    });
    Some(columns.collect())
}

// Making the changes

async fn source(db: &Database, table: &Table) -> Result<String> {
    let engine = db.engine();
    let (statement, column) = match engine {
        Engine::Postgres => (postgres_source(table), 0),
        Engine::Mysql => (format!("SHOW CREATE TABLE {}", table_name(engine, table)), 1),
        Engine::Sqlite => (sqlite_source(&table.name), 0),
    };
    let (_, rows) = db.fetch(&statement, RunOptions::untyped(), &CancellationToken::new()).await?;
    let text = rows.get(0, column).map(str::to_string);
    text.ok_or_else(|| "This table no longer exists".into())
}

fn postgres_source(table: &Table) -> String {
    use super::schema::{EQ, NOT_EQ};
    let text = |text: &str| literal(Engine::Postgres, text);
    // With their schema, for the reason given in `schema.rs`.
    format!(
        "SELECT pg_catalog.string_agg(pg_catalog.concat_ws(E'\\x1f', a.attname, \
         pg_catalog.format_type(a.atttypid, a.atttypmod), \
         CASE WHEN a.attnotnull THEN 't' ELSE 'f' END, \
         coalesce(pg_catalog.pg_get_expr(d.adbin, d.adrelid), ''), \
         CASE WHEN o.oid {NOT_EQ} t.typcollation THEN \
         pg_catalog.concat(pg_catalog.quote_ident(s.nspname), '.', pg_catalog.quote_ident(o.collname)) \
         ELSE '' END), E'\\x1e' ORDER BY a.attnum) \
         FROM pg_catalog.pg_attribute a JOIN pg_catalog.pg_class c ON c.oid {EQ} a.attrelid \
         JOIN pg_catalog.pg_namespace n ON n.oid {EQ} c.relnamespace \
         JOIN pg_catalog.pg_type t ON t.oid {EQ} a.atttypid \
         LEFT JOIN pg_catalog.pg_attrdef d ON d.adrelid {EQ} a.attrelid AND d.adnum {EQ} a.attnum \
         LEFT JOIN pg_catalog.pg_collation o ON o.oid {EQ} a.attcollation \
         LEFT JOIN pg_catalog.pg_namespace s ON s.oid {EQ} o.collnamespace \
         WHERE n.nspname {EQ} {} AND c.relname {EQ} {} \
         AND a.attnum OPERATOR(pg_catalog.>) 0 AND NOT a.attisdropped",
        text(table.schema.as_deref().unwrap_or("public")),
        text(&table.name)
    )
}

fn sqlite_source(name: &str) -> String {
    let name = literal(Engine::Sqlite, name);
    format!("SELECT sql FROM sqlite_schema WHERE type = 'table' AND name = {name}")
}

struct Runner<'a> {
    conn: &'a mut Conn,
    cancel: &'a CancellationToken,
}

impl Runner<'_> {
    async fn run(&mut self, statement: &str) -> Result<()> {
        let (options, cancel) = (RunOptions::untyped(), self.cancel);
        self.conn.run(statement, &options, cancel, &mut |_| {}).await.map(drop)
    }

    /// All rows with one line each, and the fields with something between
    /// them that is not in the values.
    async fn read(&mut self, statement: &str) -> Result<Vec<Vec<Option<String>>>> {
        let mut out = Vec::new();
        let options = RunOptions::untyped();
        let mut sink = |event| {
            if let super::Event::Rows(rows) = event {
                for row in 0..rows.len() {
                    let fields = (0..rows.width()).map(|col| rows.get(row, col).map(str::to_string));
                    out.push(fields.collect());
                }
            }
        };
        self.conn.run(statement, &options, self.cancel, &mut sink).await?;
        Ok(out)
    }

    async fn first(&mut self, statement: &str) -> Result<String> {
        let rows = self.read(statement).await?;
        Ok(rows.into_iter().flatten().next().flatten().unwrap_or_default())
    }

    /// How many rows of each table refer to something that is not there.
    async fn broken_links(&mut self) -> Result<Vec<String>> {
        let tables = "SELECT name FROM sqlite_schema WHERE type = 'table' ORDER BY name";
        let mut out = Vec::new();
        for table in self.read(tables).await?.into_iter().flatten().flatten() {
            let table = literal(Engine::Sqlite, &table);
            let count = format!("SELECT count(*) FROM pragma_foreign_key_check({table})");
            match self.first(&count).await {
                Err(error) if error == CANCELLED => return Err(error),
                // A foreign key can be wrong in itself, which is not a reason
                // to refuse other changes.
                Ok(text) | Err(text) => out.push(text),
            }
        }
        Ok(out)
    }

    /// The way SQLite recommends for changes that `ALTER TABLE` can't make.
    async fn rebuild(&mut self, rebuild: &Rebuild) -> Result<()> {
        const GONE: &str = "SQLite describes this table in a way that is not understood here";
        let engine = Engine::Sqlite;
        let name = &rebuild.table;
        let text = self.first(&sqlite_source(name)).await?;
        let source = Source::parse(engine, &text).ok_or(GONE)?;
        let mut taken = HashSet::new();
        for row in self.read("SELECT lower(name) FROM sqlite_schema").await? {
            taken.extend(row.into_iter().flatten());
        }
        let mut temporary = "skibidi_new_table".to_string();
        while taken.contains(&temporary) {
            temporary.push('_');
        }

        let mut edits = vec![(source.name.clone(), ident(engine, &temporary))];
        for (column, change) in &rebuild.changes {
            let definition = source.find(column).ok_or(GONE)?;
            edits.extend(source.edits(definition, change));
        }
        let end = source.columns.last().ok_or(GONE)?.end;
        if !rebuild.adds.is_empty() {
            let adds: String = rebuild.adds.iter().map(|add| format!(", {add}")).collect();
            edits.push((end..end, adds));
        }

        let columns = |table: &str| {
            format!(
                "SELECT name, type, \"notnull\", dflt_value, pk, hidden FROM pragma_table_xinfo({})",
                literal(engine, table)
            )
        };
        let before = self.read(&columns(name)).await?;
        let kept = format!(
            "SELECT sql FROM sqlite_schema WHERE tbl_name = {} COLLATE NOCASE \
             AND type IN ('index', 'trigger') AND sql IS NOT NULL ORDER BY type, rowid",
            literal(engine, name)
        );
        let kept = self.read(&kept).await?;
        let (old, new) = (ident(engine, name), ident(engine, &temporary));
        self.run(&apply(&text, edits)).await?;

        // Makes sure that nothing else is different.
        let after = self.read(&columns(&temporary)).await?;
        let mut expected = before.clone();
        for (column, change) in &rebuild.changes {
            let row = expected
                .iter_mut()
                .find(|row| row[0].as_ref().is_some_and(|name| name.eq_ignore_ascii_case(column)))
                .ok_or(GONE)?;
            if let Some(type_name) = &change.type_name {
                row[1] = Some(type_name.clone());
            }
            if let Some(required) = change.required {
                row[2] = Some(u8::from(required).to_string());
            }
        }
        let fits = after.len() == before.len() + rebuild.adds.len()
            && expected.iter().zip(&after).all(|(a, b)| {
                let changed = rebuild.changes.iter().find(|(name, _)| Some(name) == a[0].as_ref());
                let new_default = changed.is_some_and(|(_, change)| change.default.is_some());
                let same_type = simple(a[1].as_deref()) == simple(b[1].as_deref());
                a[0] == b[0] && same_type && a[2] == b[2] && a[4..] == b[4..]
                    && (new_default || a[3] == b[3] || changed.is_some() && b[3].is_none())
            });
        if !fits {
            return Err(GONE.into());
        }

        let mut names: Vec<String> = Vec::new();
        for row in &before {
            // Computed columns can't be filled.
            if row[5].as_deref() == Some("0") {
                names.push(ident(engine, row[0].as_deref().unwrap_or("")));
            }
        }
        // Keeps the hidden row numbers, which other things may refer to.
        let without = format!("SELECT wr FROM pragma_table_list({}) WHERE schema = 'main'", literal(engine, name));
        let is_free = |n: &&str| !before.iter().any(|row| row[0].as_deref().is_some_and(|c| c.eq_ignore_ascii_case(n)));
        if self.first(&without).await? != "1"
            && let Some(rowid) = ["rowid", "_rowid_", "oid"].iter().find(|n| is_free(n))
        {
            names.insert(0, rowid.to_string());
        }
        let names = names.join(", ");
        // `UNIQUE ON CONFLICT REPLACE` or `IGNORE` would lose rows in silence
        // when their values become the same in the new type.
        let copy = format!("INSERT OR ABORT INTO {new} ({names}) SELECT {names} FROM {old}");
        self.run(&copy).await.map_err(|error| error.replace(&temporary, name))?;

        // Only there when a table uses AUTOINCREMENT.
        if taken.contains("sqlite_sequence") {
            let (old, new) = (literal(engine, name), literal(engine, &temporary));
            self.run(&format!("DELETE FROM sqlite_sequence WHERE name = {new}")).await?;
            self.run(&format!(
                "INSERT INTO sqlite_sequence SELECT {new}, seq FROM sqlite_sequence WHERE name = {old}"
            ))
            .await?;
        }
        self.run(&format!("DROP TABLE {old}")).await?;
        // Keeps views and foreign keys the way they are.
        self.run("PRAGMA legacy_alter_table = ON").await?;
        self.run(&format!("ALTER TABLE {new} RENAME TO {old}")).await?;
        self.run("PRAGMA legacy_alter_table = OFF").await?;
        for statement in kept.into_iter().flatten().flatten() {
            self.run(&statement).await?;
        }
        Ok(())
    }
}

/// SQLite changes the spaces in types.
fn simple(type_name: Option<&str>) -> String {
    let text = type_name.unwrap_or("").to_lowercase();
    text.chars().filter(|c| !c.is_whitespace()).collect()
}

impl Database {
    /// Creates or changes the table.
    pub async fn carry_out(
        &self,
        design: &Design,
        plan: &Plan,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let engine = self.engine();
        if let Some(table) = &design.table
            && source(self, table).await? != design.source
        {
            return Err("The table was changed by something else in the meantime. \
                        Close this window and start again."
                .into());
        }
        // Settings and a failed transaction must not leak into the pool.
        let mut conn = Conn::open_with(&self.config, true).await?;
        if let Some(table) = design.table.as_ref().filter(|_| engine == Engine::Mysql) {
            broken_trigger(&mut conn, table, &plan.gone).await?;
        }
        let mut runner = Runner { conn: &mut conn, cancel };
        let result = change(&mut runner, engine, plan).await;
        let Err(error) = result else { return Ok(()) };
        // MySQL can be done with it by the time it hears about the cancelling.
        if error == CANCELLED
            && engine == Engine::Mysql
            && let Some(table) = &design.table
        {
            let made = match source(self, table).await {
                Ok(now) => now != design.source,
                Err(error) => error.contains("doesn't exist"),
            };
            if made {
                return Ok(());
            }
        }
        let never = CancellationToken::new();
        let _ = conn.run("ROLLBACK", &RunOptions::untyped(), &never, &mut |_| {}).await;
        Err(if error == CANCELLED { error } else { explain_lock(explain_index(error)) })
    }
}

/// MySQL does not say that a trigger uses a column that is renamed or deleted.
/// Afterwards no row can be added or changed any more.
async fn broken_trigger(conn: &mut Conn, table: &Table, gone: &[String]) -> Result<()> {
    let text = |text: &str| literal(Engine::Mysql, text);
    let triggers = format!(
        "SELECT TRIGGER_NAME, ACTION_STATEMENT FROM information_schema.TRIGGERS \
         WHERE EVENT_OBJECT_SCHEMA = {} AND EVENT_OBJECT_TABLE = {}",
        text(table.schema.as_deref().unwrap_or("")),
        text(&table.name)
    );
    if gone.is_empty() {
        return Ok(());
    }
    let mut runner = Runner { conn, cancel: &CancellationToken::new() };
    for row in runner.read(&triggers).await? {
        let [Some(name), Some(body)] = &row[..] else { continue };
        let lexer = Lexer { text: body, pos: 0, engine: Engine::Mysql };
        let words: Vec<_> = lexer
            .filter(|(token, _)| *token != Token::Comment)
            .map(|(_, range)| unquoted(&body[range]).to_lowercase())
            .collect();
        let uses = |column: &&String| {
            words.windows(3).any(|w| {
                matches!(&*w[0], "new" | "old") && w[1] == "." && w[2] == column.to_lowercase()
            })
        };
        if let Some(column) = gone.iter().find(uses) {
            return Err(format!(
                "The trigger “{name}” uses “{column}” and would stop working. \
                 Delete it first, and create it again afterwards."
            ));
        }
    }
    Ok(())
}

/// SQLite does not delete an index together with its column.
fn explain_index(error: String) -> String {
    let name = error.strip_prefix("error in index ").and_then(|e| e.split_once(" after drop column"));
    match name {
        Some((name, _)) => {
            let name = ident(Engine::Sqlite, name);
            format!("An index still uses this column. Delete it first with a query:\nDROP INDEX {name};")
        }
        None => error,
    }
}

async fn change(runner: &mut Runner<'_>, engine: Engine, plan: &Plan) -> Result<()> {
    if engine == Engine::Sqlite && plan.rebuild.is_some() {
        // Deleting the old table would otherwise delete rows in others. Has
        // no effect inside of a transaction.
        runner.run("PRAGMA foreign_keys = OFF").await?;
    }
    for statement in sql::begin_update(engine) {
        runner.run(statement).await?;
    }
    for step in &plan.steps {
        runner.run(step).await?;
    }
    if let Some(rebuild) = &plan.rebuild {
        let broken = runner.broken_links().await?;
        runner.rebuild(rebuild).await?;
        if runner.broken_links().await? != broken {
            return Err("Rows that belong together in different tables would no longer match".into());
        }
    }
    if runner.cancel.is_cancelled() {
        return Err(CANCELLED.into());
    }
    // From here on there is no way back that could be reported.
    let never = CancellationToken::new();
    Runner { conn: &mut *runner.conn, cancel: &never }.run("COMMIT").await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn column(name: &str, type_name: &str, default: Option<&str>, primary: Option<u32>) -> Column {
        Column {
            name: name.into(),
            type_name: type_name.into(),
            kind: Kind::from_type_name(type_name),
            nullable: primary.is_none(),
            default: default.map(str::to_string),
            auto: default.is_some_and(|d| d.starts_with("nextval(")),
            primary,
            choices: Vec::new(),
        }
    }

    fn design(engine: Engine, columns: Vec<Column>, source: &str) -> Design {
        let table = Table {
            schema: (engine != Engine::Sqlite).then(|| "public".to_string()),
            name: "t".into(),
            kind: TableKind::Table,
            columns,
            estimate: None,
            has_rowid: engine == Engine::Sqlite,
        };
        Design {
            engine,
            old_postgres: false,
            columns: read_columns(engine, &table, source).unwrap(),
            table: Some(Arc::new(table)),
            source: source.into(),
        }
    }

    fn drafts(design: &Design) -> Vec<Draft> {
        design.columns.iter().map(|column| column.draft.clone()).collect()
    }

    fn new(name: &str, type_name: &str, default: &str, required: bool, key: bool) -> Draft {
        let (name, type_name, default) = (name.into(), type_name.into(), default.into());
        Draft { origin: None, name, type_name, default, required, key }
    }

    #[test]
    fn writes_defaults() {
        use Engine::*;
        let cases = [
            (Postgres, "text", "active", Some("'active'")),
            (Postgres, "text", "5", Some("'5'")),
            (Postgres, "text", "it's", Some("'it''s'")),
            (Postgres, "text", "'x'", Some("'x'")),
            (Postgres, "text", "''", Some("''")),
            (Postgres, "text", "smile (now)", Some("'smile (now)'")),
            (Postgres, "integer", "5", Some("5")),
            (Postgres, "integer", " ", None),
            (Postgres, "integer", "NULL", None),
            (Postgres, "boolean", "true", Some("true")),
            (Postgres, "boolean", "1", Some("'1'")),
            (Postgres, "timestamptz", "now()", Some("now()")),
            (Postgres, "date", "2024-12-31", Some("'2024-12-31'")),
            (Postgres, "text[]", "{}", Some("'{}'")),
            (Postgres, "text", "now(); DROP TABLE x", Some("'now(); DROP TABLE x'")),
            (Postgres, "text", "(1); DROP TABLE x --)", Some("'(1); DROP TABLE x --)'")),
            (Postgres, "text", "'x'; DROP TABLE x; SELECT 'y'", Some("'''x''; DROP TABLE x; SELECT ''y'''")),
            (Postgres, "text", "'x'::text; DROP TABLE x", Some("'''x''::text; DROP TABLE x'")),
            (Postgres, "text", "'x'::character varying(5)", Some("'x'::character varying(5)")),
            (Postgres, "text", "'x'::text[]", Some("'x'::text[]")),
            (Postgres, "text", "'Tom' and 'Jerry'", Some("'''Tom'' and ''Jerry'''")),
            (Postgres, "text", "'it''s'", Some("'it''s'")),
            (Postgres, "text", "'", Some("''''")),
            (Postgres, "text", "f(x", Some("'f(x'")),
            (Postgres, "text", "f('--')", Some("f('--')")),
            (Postgres, "text", "(1 --)", Some("'(1 --)'")),
            (Mysql, "text", "'a', ADD b int DEFAULT 'c'", Some("('''a'', ADD b int DEFAULT ''c''')")),
            (Mysql, "datetime(6)", "now(6)", Some("now(6)")),
            (Mysql, "datetime", "CURRENT_TIMESTAMP", Some("CURRENT_TIMESTAMP")),
            (Mysql, "date", "CURRENT_DATE", Some("(CURRENT_DATE)")),
            (Mysql, "varchar(36)", "uuid()", Some("(uuid())")),
            (Mysql, "text", "a\\b", Some("('a\\\\b')")),
            (Mysql, "boolean", "true", Some("true")),
            (Sqlite, "TEXT", "now()", Some("CURRENT_TIMESTAMP")),
            (Sqlite, "TEXT", "date('now')", Some("(date('now'))")),
            (Sqlite, "REAL", "-1.5", Some("-1.5")),
        ];
        for (engine, type_name, text, expected) in cases {
            assert_eq!(default_sql(engine, type_name, text).as_deref(), expected, "{engine:?} {text}");
        }
        let shown = [
            (Postgres, "'active'::character varying", "active"),
            (Postgres, "'it''s'::text", "it's"),
            (Postgres, "''::text", "''::text"),
            (Postgres, "'now()'::text", "'now()'::text"),
            (Postgres, "now()", "now()"),
            (Postgres, "('a'::text || 'b'::text)", "('a'::text || 'b'::text)"),
            (Mysql, "'0'", "0"),
            (Mysql, "'a\\\\b'", "'a\\\\b'"),
            (Sqlite, "5", "5"),
        ];
        for (engine, raw, expected) in shown {
            assert_eq!(shown_default(engine, raw), expected);
        }
    }

    #[test]
    fn knows_what_converts() {
        use Engine::*;
        assert!(converts(Postgres, "timestamp without time zone", "date"));
        assert!(converts(Postgres, "numeric(10,4)", "numeric(10,2)"));
        assert!(converts(Sqlite, "TEXT", "DATE") && converts(Sqlite, "TEXT", "BOOLEAN"));
        assert!(converts(Mysql, "float", "varchar(20)") && !converts(Postgres, "real", "text"));
        assert!(!converts(Mysql, "int", "bigint") && !converts(Mysql, "int", "varchar(20)"));
        assert!(!converts(Postgres, "date", "DATE") && !converts(Postgres, "text", "varchar(5)"));
    }

    #[test]
    fn creates_tables() {
        let columns = [
            new("id", "bigint", "", true, true),
            new("na\"me", "text", "", true, false),
            new("state", "varchar(20)", "new", false, false),
        ];
        let create = |engine| {
            let design = Design {
                engine,
                old_postgres: false,
                table: None,
                columns: Vec::new(),
                source: String::new(),
            };
            design.plan(None, "t", &columns).text()
        };
        assert_eq!(
            create(Engine::Postgres),
            "CREATE TABLE \"t\" (\n  \"id\" bigint GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY,\n  \
             \"na\"\"me\" text NOT NULL,\n  \"state\" varchar(20) DEFAULT 'new'\n);"
        );
        assert!(create(Engine::Mysql).contains("`id` bigint NOT NULL AUTO_INCREMENT PRIMARY KEY,"));
        assert!(create(Engine::Sqlite).contains("\"id\" INTEGER PRIMARY KEY,"));
        let mut two = columns.to_vec();
        two[1].key = true;
        let design = Design { engine: Engine::Sqlite, old_postgres: false, table: None, columns: Vec::new(), source: String::new() };
        let text = design.plan(None, "t", &two).text();
        assert!(text.contains("\"id\" bigint NOT NULL,") && text.ends_with("PRIMARY KEY (\"id\", \"na\"\"me\")\n);"), "{text}");
    }

    #[test]
    fn checks_drafts() {
        let design = Design { engine: Engine::Mysql, old_postgres: false, table: None, columns: Vec::new(), source: String::new() };
        let check = |name: &str, type_name: &str| {
            design.check("t", &[new("a", "int", "", false, false), new(name, type_name, "", false, false)])
        };
        assert!(check("b", "enum('a,b','c')").is_ok());
        assert!(check("b", "decimal(10, 2) unsigned").is_ok());
        assert!(check("A", "int").is_err());
        assert!(check("", "int").is_err());
        assert!(check("b", "").is_err());
        assert!(check("b", "decimal(10").is_err());
        assert!(check("b", "int, c int").is_err());
        assert!(check("b", "int; drop table t").is_err());
        assert!(design.check("", &[new("a", "int", "", false, false)]).is_err());
        assert!(design.check("t", &[]).is_err());
    }

    #[test]
    fn alters_postgres() {
        let columns = vec![
            column("id", "integer", Some("nextval('t_id_seq'::regclass)"), Some(1)),
            column("a", "text", Some("'5'::text"), None),
            column("b", "text", None, None),
            column("c", "text", None, None),
        ];
        let source = "id\x1finteger\x1ft\x1fnextval('t_id_seq'::regclass)\x1f\x1e\
                      a\x1ftext\x1ff\x1f'5'::text\x1f\x1eb\x1ftext\x1ff\x1f\x1f\x1e\
                      c\x1ftext\x1ff\x1f\x1fpg_catalog.\"C\"";
        let design = design(Engine::Postgres, columns, source);
        let mut new_ones = drafts(&design);
        assert!(design.plan(None, "t", &new_ones).is_empty());
        new_ones[0].type_name = "bigint".into();
        new_ones[1].type_name = "integer".into();
        new_ones[2].name = "c".into();
        new_ones[2].required = true;
        new_ones[3].name = "b".into();
        new_ones[3].type_name = "varchar(5)".into();
        let steps = design.plan(None, "u", &new_ones).steps;
        let steps: Vec<_> =
            steps.iter().map(|s| s.strip_prefix("ALTER TABLE \"public\".\"t\" ").unwrap()).collect();
        assert_eq!(
            steps,
            [
                "RENAME COLUMN \"b\" TO \"skibidi_renamed_1\"",
                "RENAME COLUMN \"c\" TO \"b\"",
                "RENAME COLUMN \"skibidi_renamed_1\" TO \"c\"",
                "ALTER COLUMN \"id\" DROP DEFAULT",
                "ALTER COLUMN \"id\" TYPE bigint USING \"id\"::bigint",
                "ALTER COLUMN \"id\" SET DEFAULT nextval('t_id_seq'::regclass)",
                "ALTER COLUMN \"a\" DROP DEFAULT",
                "ALTER COLUMN \"a\" TYPE integer USING \"a\"::integer",
                "ALTER COLUMN \"a\" SET DEFAULT 5",
                "ALTER COLUMN \"c\" SET NOT NULL",
                "ALTER COLUMN \"b\" TYPE varchar(5) COLLATE pg_catalog.\"C\" USING \"b\"::text",
                "RENAME TO \"u\"",
            ]
        );
        assert_eq!(conversion("timestamp(3) with time zone").unwrap(), "timestamp with time zone");
        assert_eq!(conversion("varchar(3)[]").unwrap(), "text[]");
        assert_eq!(conversion("numeric(5,2)[][]").unwrap(), "numeric[][]");
    }

    #[test]
    fn alters_mysql() {
        let source = "CREATE TABLE `t` (\n  `id` int NOT NULL AUTO_INCREMENT COMMENT 'the, (key',\n  \
             `s` varchar(20) CHARACTER SET latin1 COLLATE latin1_bin NOT NULL DEFAULT 'it''s' COMMENT 'NOT NULL DEFAULT 3',\n  \
             `at` timestamp NULL DEFAULT CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP,\n  \
             `n` decimal(10,2) unsigned DEFAULT NULL /*!80023 INVISIBLE */,\n  \
             `g` int GENERATED ALWAYS AS ((`id` + 1)) VIRTUAL,\n  \
             PRIMARY KEY (`id`),\n  KEY `s` (`s`)\n) ENGINE=InnoDB";
        let columns = vec![
            column("id", "int", None, Some(1)),
            column("s", "varchar(20)", None, None),
            column("at", "timestamp", None, None),
            column("n", "decimal(10,2) unsigned", None, None),
            column("g", "int", None, None),
        ];
        let design = design(Engine::Mysql, columns, source);
        let old = drafts(&design);
        assert_eq!(design.columns.iter().map(|c| c.computed).collect::<Vec<_>>(), [false, false, false, false, true]);
        assert!(design.columns[0].numbered);
        assert_eq!((&*old[1].default, &*old[2].default, &*old[3].default), ("it's", "CURRENT_TIMESTAMP", ""));
        let one = |change: &dyn Fn(&mut Vec<Draft>)| {
            let mut drafts = old.clone();
            // The test table does not say that `s` is required.
            drafts[1].required = false;
            change(&mut drafts);
            let steps = design.plan(None, "t", &drafts).steps;
            assert_eq!(steps.len(), 1);
            steps[0].strip_prefix("ALTER TABLE `public`.`t`\n  ").unwrap().to_string()
        };
        assert_eq!(one(&|d| d[0].name = "key".into()), "CHANGE COLUMN `id` `key` int NOT NULL AUTO_INCREMENT COMMENT 'the, (key'");
        assert_eq!(
            one(&|d| d[1].type_name = "varchar(50)".into()),
            "MODIFY COLUMN `s` varchar(50) CHARACTER SET latin1 COLLATE latin1_bin NOT NULL DEFAULT 'it''s' COMMENT 'NOT NULL DEFAULT 3'"
        );
        let text = one(&|d| {
            d[1].type_name = "int".into();
            d[1].default = "7".into();
        });
        assert_eq!(text.split_whitespace().collect::<Vec<_>>().join(" "), "MODIFY COLUMN `s` int DEFAULT 7 NOT NULL COMMENT 'NOT NULL DEFAULT 3'");
        let text = one(&|d| d[3].required = true);
        assert_eq!(text.split_whitespace().collect::<Vec<_>>().join(" "), "MODIFY COLUMN `n` decimal(10,2) unsigned NOT NULL /*!80023 INVISIBLE */");
        let text = one(&|d| {
            d.remove(1);
            d.push(new("s", "text", "x", true, false));
        });
        assert_eq!(text, "DROP COLUMN `s`,\n  ADD COLUMN `s` text NOT NULL DEFAULT ('x')");
    }

    #[test]
    fn reads_sqlite() {
        let source = "CREATE TABLE [odd (name] ( -- first, second\n  a INTEGER PRIMARY KEY AUTOINCREMENT,\n  \
             \"b \"\"x\"\"\" varchar (10, 2) CONSTRAINT nn NOT NULL ON CONFLICT IGNORE DEFAULT - 1.5 CHECK (a > 0, b),\n  \
             'c' REFERENCES o(id) ON DELETE SET NULL, `d` DEFAULT(1)NOT NULL, -- last\n  \
             e text COLLATE nocase default 'x''y' UNIQUE -- end\n, UNIQUE(a, `d`)) STRICT";
        let parsed = Source::parse(Engine::Sqlite, source).unwrap();
        assert_eq!(&source[parsed.name.clone()], "[odd (name]");
        let names: Vec<_> = parsed.columns.iter().map(|c| &*c.name).collect();
        assert_eq!(names, ["a", "b \"x\"", "c", "d", "e"]);
        let defaults: Vec<_> =
            parsed.columns.iter().map(|c| c.default_value.clone().map(|v| &source[v])).collect();
        assert_eq!(defaults, [None, Some("- 1.5"), None, Some("(1)"), Some("'x''y'")]);
        let edit = |name: &str, change: Change| {
            let column = parsed.find(name).unwrap();
            let text = apply(source, parsed.edits(column, &change));
            let start = column.type_name.start;
            text[start..].split(['\n', '`']).next().unwrap().to_string()
        };
        let change = Change { type_name: Some("int".into()), required: Some(false), default: Some(None) };
        assert_eq!(edit("b \"x\"", change).replace("  ", " "), "int CHECK (a > 0, b),");
        let change = Change { type_name: Some("text".into()), required: Some(true), default: Some(Some("7".into())) };
        assert_eq!(edit("c", change.clone()), " text NOT NULL DEFAULT 7 REFERENCES o(id) ON DELETE SET NULL, ");
        assert_eq!(edit("d", change), " text NOT NULL DEFAULT 7, -- last");
        let source = "CREATE TABLE t (a text DEFAULT 'x'CHECK (a <> 'q')NOT NULL, b blob DEFAULT x'00'UNIQUE)";
        let parsed = Source::parse(Engine::Sqlite, source).unwrap();
        let defaults = parsed.columns.iter().map(|c| &source[c.default_value.clone().unwrap()]);
        assert_eq!(defaults.collect::<Vec<_>>(), ["'x'", "x'00'"]);
        assert!(parsed.columns[0].not_null.is_some());
        let source = "CREATE TABLE kv (key text PRIMARY KEY, value text, UNIQUE (value))";
        assert_eq!(Source::parse(Engine::Sqlite, source).unwrap().columns.len(), 2);
        assert!(Source::parse(Engine::Sqlite, "CREATE VIRTUAL TABLE x USING fts5(a, b)").is_none());
        for broken in ["CREATE TABLE x (", "CREATE TABLE x (é", "CREATE TABLE x (a int"] {
            assert!(Source::parse(Engine::Mysql, broken).is_none(), "{broken}");
        }
    }
}
